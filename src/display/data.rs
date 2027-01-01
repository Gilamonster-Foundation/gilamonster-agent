//! The readings a display can show, and where they come from.
//!
//! A reading that wasn't measured is `None`, and stays distinct from a measured
//! zero all the way to the screen.

use std::collections::{BTreeMap, VecDeque};
use std::str::FromStr;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use sysinfo::{Disks, Networks, ProcessRefreshKind, ProcessesToUpdate, RefreshKind, System};

/// Readings kept for each graph.
const HISTORY: usize = 240;
/// Processes kept for each host.
const PROCESSES: usize = 200;
/// Readings older than this, in seconds, are marked stale.
const STALE_AFTER: u64 = 10;

/// Everything a display can refer to by name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
pub enum Metric {
    #[serde(rename = "cpu.percent")]
    CpuPercent,
    #[serde(rename = "cpu.celsius")]
    CpuCelsius,
    #[serde(rename = "memory.percent")]
    MemoryPercent,
    #[serde(rename = "memory.used")]
    MemoryUsed,
    #[serde(rename = "memory.total")]
    MemoryTotal,
    #[serde(rename = "disk.percent")]
    DiskPercent,
    #[serde(rename = "network.sent")]
    NetworkSent,
    #[serde(rename = "network.received")]
    NetworkReceived,
    #[serde(rename = "gpu.percent")]
    GpuPercent,
    #[serde(rename = "gpu.memory_percent")]
    GpuMemoryPercent,
    #[serde(rename = "gpu.celsius")]
    GpuCelsius,
    #[serde(rename = "processes.count")]
    ProcessCount,
}

impl FromStr for Metric {
    type Err = ();

    fn from_str(name: &str) -> Result<Self, ()> {
        Self::ALL
            .into_iter()
            .find(|metric| metric.name() == name)
            .ok_or(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unit {
    Percent,
    Celsius,
    Bytes,
    BytesPerSecond,
    Count,
}

impl Metric {
    pub const ALL: [Self; 12] = [
        Self::CpuPercent,
        Self::CpuCelsius,
        Self::MemoryPercent,
        Self::MemoryUsed,
        Self::MemoryTotal,
        Self::DiskPercent,
        Self::NetworkSent,
        Self::NetworkReceived,
        Self::GpuPercent,
        Self::GpuMemoryPercent,
        Self::GpuCelsius,
        Self::ProcessCount,
    ];

    /// The name displays use.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::CpuPercent => "cpu.percent",
            Self::CpuCelsius => "cpu.celsius",
            Self::MemoryPercent => "memory.percent",
            Self::MemoryUsed => "memory.used",
            Self::MemoryTotal => "memory.total",
            Self::DiskPercent => "disk.percent",
            Self::NetworkSent => "network.sent",
            Self::NetworkReceived => "network.received",
            Self::GpuPercent => "gpu.percent",
            Self::GpuMemoryPercent => "gpu.memory_percent",
            Self::GpuCelsius => "gpu.celsius",
            Self::ProcessCount => "processes.count",
        }
    }

    #[must_use]
    pub fn unit(self) -> Unit {
        match self {
            Self::CpuPercent
            | Self::MemoryPercent
            | Self::DiskPercent
            | Self::GpuPercent
            | Self::GpuMemoryPercent => Unit::Percent,
            Self::CpuCelsius | Self::GpuCelsius => Unit::Celsius,
            Self::MemoryUsed | Self::MemoryTotal => Unit::Bytes,
            Self::NetworkSent | Self::NetworkReceived => Unit::BytesPerSecond,
            Self::ProcessCount => Unit::Count,
        }
    }

    /// The reading as text. Something that wasn't measured is `--`.
    #[must_use]
    pub fn show(self, value: Option<f64>) -> String {
        let Some(value) = value.filter(|value| value.is_finite()) else {
            return "--".into();
        };
        match self.unit() {
            Unit::Percent => format!("{value:.0}%"),
            Unit::Celsius => format!("{value:.0}C"),
            Unit::Bytes => scaled(value, 1024.0),
            Unit::BytesPerSecond => format!("{}/s", scaled(value, 1000.0)),
            Unit::Count => format!("{value:.0}"),
        }
    }
}

fn scaled(mut value: f64, step: f64) -> String {
    let mut unit = "B";
    for next in ["K", "M", "G", "T"] {
        if value.abs() < step {
            break;
        }
        (value, unit) = (value / step, next);
    }
    let digits = usize::from(value.abs() < 100.0 && value != value.round());
    format!("{value:.digits$}{unit}")
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Process {
    pub name: String,
    pub cpu: Option<f64>,
    pub memory: Option<f64>,
}

/// One set of readings, all taken at `time`.
#[derive(Debug, Clone, Default)]
pub struct Sample {
    /// Seconds since 1970.
    pub time: u64,
    pub values: BTreeMap<Metric, f64>,
    /// Percent, one for each core. Empty when not measured.
    pub cores: Vec<f64>,
    /// Busiest first. `None` when not measured.
    pub processes: Option<Vec<Process>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Waiting,
    Live,
    Stale,
    Replay,
}

/// A machine and its recent readings.
#[derive(Debug, Clone)]
pub struct Host {
    pub name: String,
    replay: bool,
    latest: Option<Sample>,
    history: BTreeMap<Metric, VecDeque<f64>>,
    cores: Vec<VecDeque<f64>>,
}

impl Host {
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            replay: false,
            latest: None,
            history: BTreeMap::new(),
            cores: Vec::new(),
        }
    }

    pub fn push(&mut self, sample: Sample) {
        // A missing reading keeps its place, so graphs stay lined up in time.
        let before = self.history.values().map(VecDeque::len).max().unwrap_or(0);
        for (metric, history) in &mut self.history {
            if !sample.values.contains_key(metric) {
                push(history, f64::NAN);
            }
        }
        for (metric, value) in &sample.values {
            let history = self
                .history
                .entry(*metric)
                .or_insert_with(|| VecDeque::from(vec![f64::NAN; before]));
            push(history, *value);
        }
        self.cores.resize(sample.cores.len(), VecDeque::new());
        for (history, value) in self.cores.iter_mut().zip(&sample.cores) {
            push(history, *value);
        }
        self.latest = Some(sample);
    }

    #[must_use]
    pub fn value(&self, metric: Metric) -> Option<f64> {
        self.latest.as_ref()?.values.get(&metric).copied()
    }

    /// Oldest first. A gap is `NaN`.
    #[must_use]
    pub fn history(&self, metric: Metric) -> Vec<f64> {
        self.history
            .get(&metric)
            .map(|history| history.iter().copied().collect())
            .unwrap_or_default()
    }

    /// Each core's recent readings, oldest first.
    pub fn cores(&self) -> impl Iterator<Item = Vec<f64>> + '_ {
        self.cores.iter().map(|core| core.iter().copied().collect())
    }

    #[must_use]
    pub fn processes(&self) -> Option<&[Process]> {
        self.latest.as_ref()?.processes.as_deref()
    }

    /// Seconds since 1970 of the latest readings.
    #[must_use]
    pub fn time(&self) -> Option<u64> {
        self.latest.as_ref().map(|sample| sample.time)
    }

    #[must_use]
    pub fn state(&self, now: u64) -> State {
        match self.time() {
            _ if self.replay => State::Replay,
            None => State::Waiting,
            Some(time) if now.saturating_sub(time) > STALE_AFTER => State::Stale,
            Some(_) => State::Live,
        }
    }
}

fn push(history: &mut VecDeque<f64>, value: f64) {
    if history.len() == HISTORY {
        history.pop_front();
    }
    history.push_back(value);
}

/// Seconds since 1970.
#[must_use]
pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// Reads the machine gila runs on, as the current user. What the system won't
/// report stays out of the readings.
pub struct Local {
    system: Option<System>,
    networks: Option<Networks>,
    disks: Option<Disks>,
    previous: Option<Instant>,
}

impl Default for Local {
    fn default() -> Self {
        Self {
            system: System::new_with_specifics(RefreshKind::nothing()).ok(),
            networks: Networks::new_with_refreshed_list().ok(),
            disks: Disks::new_with_refreshed_list().ok(),
            previous: None,
        }
    }
}

impl Local {
    /// This machine's name.
    #[must_use]
    pub fn name() -> String {
        System::host_name().unwrap_or_else(|_| "this machine".into())
    }

    /// Take one set of readings. CPU and network use need two, so the first
    /// sample leaves them out.
    #[must_use]
    pub fn sample(&mut self) -> Sample {
        let elapsed = self
            .previous
            .replace(Instant::now())
            .map(|at| at.elapsed().as_secs_f64())
            .filter(|seconds| *seconds > 0.0);
        let mut sample = Sample {
            time: now(),
            values: BTreeMap::new(),
            cores: Vec::new(),
            processes: None,
        };
        if let Some(system) = &mut self.system {
            read_system(system, elapsed.is_some(), &mut sample);
        }
        if let Some(networks) = &mut self.networks {
            networks.refresh(true);
            if let Some(seconds) = elapsed {
                let mut sent = 0;
                let mut received = 0;
                for network in networks.values() {
                    sent += network.transmitted();
                    received += network.received();
                }
                let rate = |bytes| bytes as f64 / seconds;
                sample.values.insert(Metric::NetworkSent, rate(sent));
                sample
                    .values
                    .insert(Metric::NetworkReceived, rate(received));
            }
        }
        if let Some(disks) = &mut self.disks {
            disks.refresh(true);
            let fullest = disks
                .iter()
                .filter(|disk| disk.total_space() > 0)
                .map(|disk| {
                    100.0 * (1.0 - disk.available_space() as f64 / disk.total_space() as f64)
                })
                .max_by(f64::total_cmp);
            let fullest = fullest.map(|percent| (Metric::DiskPercent, percent));
            sample.values.extend(fullest);
        }
        sample
    }
}

/// Add memory and processes, and CPU use when there is an earlier reading to
/// compare with.
fn read_system(system: &mut System, compare: bool, sample: &mut Sample) {
    system.refresh_cpu_usage();
    system.refresh_memory();
    system.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing().with_cpu().with_memory(),
    );
    let values = &mut sample.values;
    let total = system.total_memory() as f64;
    if total > 0.0 {
        let used = system.used_memory() as f64;
        values.insert(Metric::MemoryTotal, total);
        values.insert(Metric::MemoryUsed, used);
        values.insert(Metric::MemoryPercent, 100.0 * used / total);
    }
    if compare {
        values.insert(Metric::CpuPercent, f64::from(system.global_cpu_usage()));
        let cores = system.cpus().iter();
        sample.cores = cores.map(|cpu| f64::from(cpu.usage())).collect();
    }
    let processes = system.processes();
    values.insert(Metric::ProcessCount, processes.len() as f64);
    let mut processes: Vec<_> = processes
        .values()
        .map(|process| Process {
            name: process.name().to_string_lossy().into_owned(),
            cpu: compare.then(|| f64::from(process.cpu_usage())),
            memory: (total > 0.0).then(|| 100.0 * process.memory() as f64 / total),
        })
        .collect();
    let busy = |p: &Process| (p.cpu.unwrap_or(0.0), p.memory.unwrap_or(0.0));
    processes.sort_by(|a, b| {
        busy(b)
            .partial_cmp(&busy(a))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    processes.truncate(PROCESSES);
    sample.processes = Some(processes);
}

/// Five made-up machines with fixed readings, for demonstrations and tests. The
/// figures follow monitor-agent's reference replay.
#[must_use]
pub fn replay() -> Vec<Host> {
    made_up(false)
}

/// The same machines, with one program on `store` filling its disk and keeping
/// its CPU busy.
#[must_use]
pub fn incident() -> Vec<Host> {
    made_up(true)
}

#[allow(clippy::cast_precision_loss)]
fn made_up(incident: bool) -> Vec<Host> {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    // Name, CPU, memory, memory size, sent, received, disk, processes, GPU.
    #[rustfmt::skip]
    let machines = [
        ("desk",   16.0, 27.0,  31.0,     5_000.0,     2_000.0, 76.0, 30.0, true),
        ("build",  11.0, 44.0,  63.0, 6_600_000.0, 6_600_000.0, 45.0, 58.0, false),
        ("store",  10.0, 18.0,  31.0, 8_800_000.0, 7_200_000.0, 53.0, 36.0, false),
        ("gpu",     0.0, 65.0, 122.0,     2_000.0,     3_000.0, 81.0,  5.0, true),
        ("laptop",  4.0, 13.0,   6.0, 12_200_000.0, 12_100_000.0, 48.0, 4.0, false),
    ];
    let names = ["newt", "prometheus", "node-exporter", "tmux"];
    machines
        .into_iter()
        .enumerate()
        .map(
            |(index, (name, cpu, memory, total, sent, received, disk, count, gpu))| {
                let mut host = Host::new(name);
                host.replay = true;
                for tick in 0..60_usize {
                    let wave = match tick {
                        59 => 0.0,
                        _ => (((tick * 7 + index * 3) % 11) as f64 - 5.0) / 4.0,
                    };
                    let fault = match incident && name == "store" {
                        true => tick.min(45) as f64 / 45.0,
                        false => 0.0,
                    };
                    let cpu = (cpu + wave).max(0.0) + 84.0 * fault;
                    let mut values = BTreeMap::from([
                        (Metric::CpuPercent, cpu),
                        (Metric::MemoryPercent, memory),
                        (Metric::MemoryTotal, total * GIB),
                        (Metric::MemoryUsed, total * GIB * memory / 100.0),
                        (Metric::NetworkSent, sent * (1.0 - wave / 20.0)),
                        (Metric::NetworkReceived, received * (1.0 + wave / 20.0)),
                        (Metric::DiskPercent, disk + 46.0 * fault),
                        (Metric::ProcessCount, count),
                    ]);
                    if gpu {
                        values.extend([
                            (Metric::GpuPercent, 0.0),
                            (Metric::GpuMemoryPercent, 0.0),
                            (Metric::GpuCelsius, if index == 0 { 46.0 } else { 38.0 }),
                        ]);
                    }
                    if index == 0 {
                        values.insert(Metric::CpuCelsius, 60.0);
                    }
                    let writer = (fault > 0.0).then(|| Process {
                        name: "log-writer".into(),
                        cpu: Some(90.0 * fault),
                        memory: Some(4.0),
                    });
                    host.push(Sample {
                        // 13:25:29 to 13:26:28 UTC.
                        time: 48_329 + tick as u64,
                        values,
                        cores: (0..8).map(|core| cpu + f64::from(core) / 3.0).collect(),
                        processes: Some(
                            writer
                                .into_iter()
                                .chain(names.iter().enumerate().map(|(i, name)| Process {
                                    name: (*name).into(),
                                    cpu: Some((2 - i.min(2)) as f64),
                                    memory: Some(0.3),
                                }))
                                .collect(),
                        ),
                    });
                }
                host
            },
        )
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_incident_is_a_full_disk_on_one_host() {
        let full = |host: &Host| host.value(Metric::DiskPercent) > Some(95.0);
        let hosts = incident();
        let failing: Vec<_> = hosts.iter().filter(|h| full(h)).map(|h| &h.name).collect();
        assert_eq!(failing, ["store"]);
        assert!(!replay().iter().any(full));
    }

    #[test]
    fn a_metric_has_one_name_everywhere() {
        for metric in Metric::ALL {
            let parsed: Metric = serde_json::from_value(metric.name().into()).unwrap();
            assert_eq!(parsed, metric);
            assert!(super::super::script::GUIDE.contains(metric.name()));
        }
    }

    #[test]
    fn missing_and_zero_read_differently() {
        assert_eq!(Metric::GpuPercent.show(None), "--");
        assert_eq!(Metric::GpuPercent.show(Some(f64::NAN)), "--");
        assert_eq!(Metric::GpuPercent.show(Some(0.0)), "0%");
        assert_eq!(Metric::MemoryUsed.show(Some(1536.0)), "1.5K");
        assert_eq!(Metric::NetworkSent.show(Some(12_200_000.0)), "12.2M/s");
    }

    #[test]
    fn a_reading_that_stops_or_starts_late_leaves_a_gap() {
        let mut host = Host::new("a");
        assert_eq!(host.state(100), State::Waiting);
        let sample = |time, metrics: &[Metric]| Sample {
            time,
            values: metrics.iter().map(|metric| (*metric, 1.0)).collect(),
            ..Sample::default()
        };
        host.push(sample(100, &[Metric::CpuPercent]));
        host.push(sample(101, &[Metric::CpuPercent, Metric::GpuPercent]));
        host.push(sample(102, &[Metric::GpuPercent]));
        let gaps =
            |metric| -> Vec<bool> { host.history(metric).iter().map(|v| v.is_nan()).collect() };
        assert_eq!(gaps(Metric::CpuPercent), [false, false, true]);
        assert_eq!(gaps(Metric::GpuPercent), [true, false, false]);
        assert_eq!(host.value(Metric::CpuPercent), None);
        assert_eq!(host.state(103), State::Live);
        assert_eq!(host.state(200), State::Stale);
    }

    #[test]
    fn history_is_bounded() {
        let mut host = Host::new("a");
        for time in 0..HISTORY as u64 * 2 {
            host.push(Sample {
                time,
                values: BTreeMap::from([(Metric::CpuPercent, 1.0)]),
                cores: vec![1.0],
                processes: None,
            });
        }
        assert_eq!(host.history(Metric::CpuPercent).len(), HISTORY);
        assert_eq!(host.cores().next().unwrap().len(), HISTORY);
    }

    #[test]
    fn this_machine_can_be_read() {
        let mut local = Local::default();
        let first = local.sample();
        assert!(first.values[&Metric::MemoryTotal] > 0.0);
        assert!(!first.values.contains_key(&Metric::CpuPercent));
        std::thread::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL);
        let second = local.sample();
        assert!((0.0..=100.0).contains(&second.values[&Metric::CpuPercent]));
        assert!(!second.cores.is_empty());
        assert!(!second.processes.unwrap().is_empty());
    }
}
