//! Draws a [`Display`] with the readings of some [`Host`]s.

use chrono::{DateTime, Local};
use newtui::{core_grid, sparkline, CoreSeries, SparkDirection, Tone, WidgetOutput};
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color as TermColor, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph, Widget};

use super::data::{Host, Metric, State, Unit};
use super::{Color, Display, Limit, Node, Piece, Template};

const PORTRAIT: [&str; 4] = [r" ( •ᴗ• )", r" /|   |\", r"\ |   | \", "   d   b"];

/// Draw `display` in `area`. `now` is seconds since 1970.
pub fn render(display: &Display, hosts: &[Host], now: u64, area: Rect, buffer: &mut Buffer) {
    Canvas { hosts, now, buffer }.node(&display.show, None, area);
}

/// Draw `display` as plain text, one line for each row.
#[must_use]
pub fn to_text(display: &Display, hosts: &[Host], now: u64, width: u16, height: u16) -> String {
    let area = Rect::new(0, 0, width, height);
    let mut buffer = Buffer::empty(area);
    render(display, hosts, now, area, &mut buffer);
    let rows = buffer.content.chunks(usize::from(width.max(1)));
    let mut text = String::new();
    for row in rows {
        let row: String = row.iter().map(|cell| cell.symbol()).collect();
        text.push_str(row.trim_end());
        text.push('\n');
    }
    text
}

struct Canvas<'a> {
    hosts: &'a [Host],
    now: u64,
    buffer: &'a mut Buffer,
}

impl Canvas<'_> {
    fn node(&mut self, node: &Node, host: Option<&Host>, area: Rect) {
        if area.is_empty() {
            return;
        }
        match node {
            Node::Rows(items) => self.split(items, host, area, Direction::Vertical),
            Node::Columns(items) => self.split(items, host, area, Direction::Horizontal),
            Node::Fixed { show, .. } | Node::When { show, .. } => self.node(show, host, area),
            Node::Fit(choices) => {
                let hosts = u16::try_from(self.hosts.len()).unwrap_or(u16::MAX);
                let choice = choices.iter().find(|choice| {
                    area.width >= choice.min_width
                        && area.height >= choice.min_height
                        && area.height >= choice.min_height_per_host.saturating_mul(hosts)
                });
                if let Some(choice) = choice {
                    self.node(&choice.show, host, area);
                }
            }
            Node::EachHost { height, show } => {
                for (index, host) in self.hosts.iter().enumerate() {
                    let top = index * usize::from(*height);
                    if top >= usize::from(area.height) {
                        break;
                    }
                    #[allow(clippy::cast_possible_truncation)]
                    let top = top as u16;
                    let area = Rect {
                        y: area.y + top,
                        height: (*height).min(area.height - top),
                        ..area
                    };
                    self.node(show, Some(host), area);
                }
            }
            Node::Host { name, show } => match self.hosts.iter().find(|h| h.name == *name) {
                Some(host) => self.node(show, Some(host), area),
                None => self.line(
                    Line::styled(format!("no readings from {name}"), muted()),
                    area,
                ),
            },
            Node::Box { title, color, show } => {
                let style = Style::new().fg(term_color(*color));
                let title = Span::styled(
                    format!(" {} ", self.fill(title, host)),
                    style.add_modifier(Modifier::BOLD),
                );
                let block = Block::bordered().border_style(style).title(title);
                let inside = block.inner(area);
                block.render(area, self.buffer);
                self.node(show, host, inside);
            }
            Node::Text(text) => self.line(Line::raw(self.fill(text, host)), area),
            Node::Portrait {} => {
                let face: Vec<Line> = PORTRAIT.iter().map(|line| Line::raw(*line)).collect();
                Paragraph::new(face)
                    .style(Style::new().fg(TermColor::Green))
                    .render(area, self.buffer);
            }
            Node::Graph { .. }
            | Node::Mirror { .. }
            | Node::Meter { .. }
            | Node::Cores {}
            | Node::Processes {} => {
                // `Display::parse` refuses these outside a host.
                if let Some(host) = host {
                    self.readings(node, host, area);
                }
            }
        }
    }

    fn split(&mut self, items: &[Node], host: Option<&Host>, area: Rect, direction: Direction) {
        let shown: Vec<&Node> = items
            .iter()
            .filter(|item| match item {
                Node::When { has, .. } => host.is_some_and(|host| host.value(*has).is_some()),
                _ => true,
            })
            .collect();
        let sizes = shown.iter().map(|item| match item {
            Node::Fixed { size, .. } => Constraint::Length(*size),
            _ => Constraint::Fill(1),
        });
        let areas = Layout::new(direction, sizes).split(area);
        for (item, area) in shown.into_iter().zip(areas.iter()) {
            self.node(item, host, *area);
        }
    }

    fn readings(&mut self, node: &Node, host: &Host, area: Rect) {
        let (width, height) = (usize::from(area.width), usize::from(area.height));
        match node {
            Node::Graph { data, max } => {
                let history = host.history(*data);
                let max = limit(*max, *data, &history);
                self.graph(&history, max, SparkDirection::Up, area);
            }
            Node::Mirror { up, down, max } => {
                let (above, below) = (host.history(*up), host.history(*down));
                let peak = [above.as_slice(), below.as_slice()].concat();
                let max = limit(*max, *up, &peak);
                let top = Rect {
                    height: area.height.div_ceil(2),
                    ..area
                };
                let bottom = Rect {
                    y: area.y + top.height,
                    height: area.height - top.height,
                    ..area
                };
                self.graph(&above, max, SparkDirection::Up, top);
                self.graph(&below, max, SparkDirection::Down, bottom);
            }
            Node::Meter { label, data, max } => {
                let Some(value) = host.value(*data) else {
                    return self.line(Line::styled(format!("{label} n/a"), muted()), area);
                };
                let max = limit(*max, *data, &host.history(*data));
                let text = data.show(Some(value));
                self.widget(&newtui::bar(label, value, max, &text, width, height), area);
            }
            Node::Cores {} => {
                let histories: Vec<_> = host.cores().collect();
                let labels: Vec<_> = (0..histories.len()).map(|n| n.to_string()).collect();
                let cores: Vec<_> = histories
                    .iter()
                    .zip(&labels)
                    .map(|(history, label)| CoreSeries {
                        label,
                        current: history.last().copied().unwrap_or(f64::NAN),
                        history,
                        maximum: 100.0,
                    })
                    .collect();
                if cores.is_empty() {
                    self.line(Line::styled("n/a", muted()), area);
                } else {
                    self.widget(&core_grid(&cores, width, height), area);
                }
            }
            Node::Processes {} => {
                let Some(processes) = host.processes() else {
                    return self.line(Line::styled("n/a", muted()), area);
                };
                let lines: Vec<Line> = processes
                    .iter()
                    .take(height)
                    .map(|process| {
                        let percent = |value: Option<f64>| match value {
                            Some(value) => format!("{value:.1}%"),
                            None => "--".into(),
                        };
                        let (cpu, memory) = (percent(process.cpu), percent(process.memory));
                        Line::raw(format!("{cpu:>6} {memory:>5} {}", printable(&process.name)))
                    })
                    .collect();
                Paragraph::new(lines).render(area, self.buffer);
            }
            _ => {}
        }
    }

    /// A graph with nothing measured says so instead of looking like zero.
    fn graph(&mut self, history: &[f64], max: f64, direction: SparkDirection, area: Rect) {
        if history.iter().any(|value| value.is_finite()) {
            let (width, height) = (usize::from(area.width), usize::from(area.height));
            self.widget(&sparkline(history, max, width, height, direction), area);
        } else {
            self.line(Line::styled("n/a", muted()), area);
        }
    }

    fn widget(&mut self, output: &WidgetOutput, area: Rect) {
        let lines: Vec<Line> = output
            .lines
            .iter()
            .map(|line| {
                line.runs
                    .iter()
                    .map(|run| Span::styled(run.text.clone(), tone(run.tone)))
                    .collect()
            })
            .collect();
        Paragraph::new(lines).render(area, self.buffer);
    }

    fn line(&mut self, line: Line<'_>, area: Rect) {
        line.render(area, self.buffer);
    }

    fn fill(&self, template: &Template, host: Option<&Host>) -> String {
        let mut text = String::new();
        for piece in &template.0 {
            match (piece, host) {
                (Piece::Text(piece), _) => text.push_str(piece),
                (_, None) => {}
                (Piece::Host, Some(host)) => text.push_str(&host.name),
                (Piece::Clock, Some(host)) => text.push_str(&clock(host, self.now)),
                (Piece::State, Some(host)) => text.push_str(match host.state(self.now) {
                    State::Waiting => "WAITING",
                    State::Live => "LIVE",
                    State::Stale => "STALE",
                    State::Replay => "REPLAY",
                }),
                (Piece::Value(metric), Some(host)) => {
                    text.push_str(&metric.show(host.value(*metric)));
                }
            }
        }
        printable(&text)
    }
}

/// The top of a graph: what the display asks for, 100 for a percentage, or the
/// highest reading on the graph.
fn limit(max: Option<Limit>, data: Metric, history: &[f64]) -> f64 {
    match max {
        Some(Limit(max)) => max,
        None if data.unit() == Unit::Percent => 100.0,
        None => history
            .iter()
            .copied()
            .filter(|value| value.is_finite())
            .fold(1.0, f64::max),
    }
}

fn clock(host: &Host, now: u64) -> String {
    let Some(at) = host
        .time()
        .and_then(|time| i64::try_from(time).ok())
        .and_then(|time| DateTime::from_timestamp(time, 0))
    else {
        return "--:--:--".into();
    };
    // A replay shows the same clock everywhere.
    if host.state(now) == State::Replay {
        at.format("%H:%M:%S").to_string()
    } else {
        at.with_timezone(&Local).format("%H:%M:%S").to_string()
    }
}

/// Names come from programs and other machines. Control characters in them must
/// not reach the terminal.
fn printable(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

fn muted() -> Style {
    Style::new().fg(TermColor::DarkGray)
}

fn tone(tone: Tone) -> Style {
    match tone {
        Tone::Muted => muted(),
        Tone::Label => Style::new().add_modifier(Modifier::BOLD),
        Tone::Accent => Style::new().fg(TermColor::Cyan),
        Tone::Healthy => Style::new().fg(TermColor::LightGreen),
        Tone::Caution => Style::new().fg(TermColor::Yellow),
        Tone::Critical => Style::new().fg(TermColor::LightRed),
        _ => Style::new(),
    }
}

fn term_color(color: Color) -> TermColor {
    match color {
        Color::Gray => TermColor::Gray,
        Color::Cyan => TermColor::Cyan,
        Color::Yellow => TermColor::Yellow,
        Color::Green => TermColor::Green,
        Color::Magenta => TermColor::Magenta,
        Color::Blue => TermColor::Blue,
        Color::Red => TermColor::Red,
    }
}

#[cfg(test)]
mod tests {
    use super::super::data::{replay, Sample};
    use super::super::SUMMARY;
    use super::*;

    fn summary(width: u16, height: u16) -> String {
        to_text(
            &Display::parse(SUMMARY).unwrap(),
            &replay(),
            0,
            width,
            height,
        )
    }

    fn show(node: &str, hosts: &[Host], width: u16, height: u16) -> String {
        let text = format!(r#"{{"format": "gila-display/1", "title": "t", "show": {node}}}"#);
        to_text(&Display::parse(&text).unwrap(), hosts, 0, width, height)
    }

    /// The reference at 180x50: five bordered rows, a GPU box only where there
    /// is a GPU.
    #[test]
    fn a_large_screen_shows_every_host_with_graphs() {
        let text = summary(180, 50);
        for host in ["desk", "build", "store", "gpu", "laptop"] {
            assert!(
                text.contains(&format!("┌ {host} 13:26:28 REPLAY | CPU:")),
                "{text}"
            );
        }
        assert_eq!(text.matches(" GPU 0% ").count(), 2, "{text}");
        assert!(text.contains(" CPU 16% 60C "), "{text}");
        assert!(text.contains(" MEM 27% 8.4G/31G "), "{text}");
        assert!(text.contains(" NET TX:12.2M/s RX:12.1M/s "), "{text}");
        assert!(text.contains(" 58 processes "), "{text}");
        assert!(text.contains(PORTRAIT[0].trim()), "{text}");
        // Hosts come before the portrait when there is no room for both.
        let text = summary(180, 30);
        assert!(text.contains("┌ laptop ") && !text.contains(PORTRAIT[0].trim()));
    }

    /// The reference at 80x24: a compact table with every host.
    #[test]
    fn a_small_screen_shows_a_compact_table() {
        let text = summary(80, 24);
        assert!(!text.contains('┌'), "{text}");
        assert!(
            text.contains("desk  13:26:28  REPLAY  CPU 16%  MEM 27%  Disk 76%"),
            "{text}"
        );
        assert!(text.contains("TX 12.2M/s  RX 12.1M/s  GPU --"), "{text}");
        assert!(summary(40, 24).contains("laptop REPLAY CPU 4% MEM 13%"));
    }

    #[test]
    fn any_size_can_be_drawn() {
        for width in [0, 1, 2, 5, 58, 96, 300] {
            for height in [0, 1, 2, 7, 30, 120] {
                summary(width, height);
            }
        }
    }

    #[test]
    fn missing_data_looks_different_from_zero() {
        let mut host = Host::new("a");
        host.push(Sample::default());
        let missing = std::slice::from_ref(&host).to_vec();
        host.push(Sample {
            values: [(Metric::CpuPercent, 0.0)].into(),
            cores: vec![0.0],
            processes: Some(vec![]),
            ..Sample::default()
        });
        for node in [
            r#"{"graph": {"data": "cpu.percent"}}"#,
            r#"{"meter": {"label": "CPU", "data": "cpu.percent"}}"#,
            r#"{"cores": {}}"#,
            r#"{"processes": {}}"#,
            r#"{"text": "CPU {cpu.percent}"}"#,
        ] {
            let node = format!(r#"{{"each_host": {{"height": 2, "show": {node}}}}}"#);
            let (missing, zero) = (
                show(&node, &missing, 30, 2),
                show(&node, &[host.clone()], 30, 2),
            );
            assert!(
                missing.contains("n/a") || missing.contains("--"),
                "{node}: {missing}"
            );
            assert!(
                !zero.contains("n/a") && !zero.contains("--"),
                "{node}: {zero}"
            );
        }
    }

    #[test]
    fn a_name_cannot_control_the_terminal() {
        let host = Host::new("a\u{1b}]0;title\u{7}b");
        let text = show(
            r#"{"each_host": {"height": 1, "show": {"text": "{host}"}}}"#,
            &[host],
            30,
            1,
        );
        assert!(
            !text.contains('\u{1b}') && !text.contains('\u{7}'),
            "{text:?}"
        );
    }

    #[test]
    fn a_host_that_is_not_there_is_named() {
        let text = show(
            r#"{"host": {"name": "db", "show": {"cores": {}}}}"#,
            &replay(),
            30,
            1,
        );
        assert_eq!(text, "no readings from db\n");
    }
}
