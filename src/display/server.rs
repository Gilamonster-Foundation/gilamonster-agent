//! `gila display-server`: the tools a model uses to build and reuse displays
//! (#111, #112).

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

use super::data::{self, now, Host, Local};
use super::render::to_text;
use super::script::{self, Limits};
use super::store::{By, Store};
use super::Display;
use crate::mcp_server::Tools;
use newt_mcp_config::McpServerEntry;

/// The name the model sees in front of each tool.
pub const SERVER_NAME: &str = "display";
/// The size `display_screen` uses unless asked for another.
const SIZE: (u16, u16) = (120, 40);

/// The entry that mounts this server in a session.
///
/// # Errors
/// When there is no Monty to run scripts, or gila's own program can't be found.
pub fn mcp_entry() -> Result<McpServerEntry> {
    script::find_monty()?;
    let gila = std::env::current_exe().context("failed to find gila's own program")?;
    let gila = gila
        .to_str()
        .with_context(|| format!("{} is not valid text", gila.display()))?;
    Ok(crate::capabilities::stdio_entry(
        SERVER_NAME,
        gila.to_string(),
        vec!["display-server".into()],
    ))
}

/// The made-up machines `display-server --replay` can serve.
#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Replay {
    /// Nothing is wrong.
    Calm,
    /// One machine's disk is filling.
    Incident,
}

impl From<Replay> for Source {
    fn from(replay: Replay) -> Self {
        Self::Fixed(match replay {
            Replay::Calm => data::replay(),
            Replay::Incident => data::incident(),
        })
    }
}

/// Where a server gets its readings.
pub enum Source {
    Local { local: Box<Local>, host: Host },
    Fixed(Vec<Host>),
}

impl Source {
    /// This machine.
    #[must_use]
    pub fn local() -> Self {
        let mut local = Box::<Local>::default();
        let mut host = Host::new(Local::name());
        host.push(local.sample());
        Self::Local { local, host }
    }

    fn hosts(&mut self) -> Vec<Host> {
        match self {
            Self::Local { local, host } => {
                // CPU and network use are measured between two readings.
                std::thread::sleep(Duration::from_millis(250));
                host.push(local.sample());
                vec![host.clone()]
            }
            Self::Fixed(hosts) => hosts.clone(),
        }
    }
}

/// The display tools of one session.
pub struct Displays {
    pub store: Store,
    pub monty: Result<PathBuf>,
    pub source: Source,
}

impl Displays {
    /// Run `script`, keep it, and put it on screen.
    ///
    /// # Errors
    /// When the script fails, or the screen can't change now.
    pub fn show(&mut self, script: &str, situation: &str, by: By) -> Result<Value> {
        let monty = match &self.monty {
            Ok(monty) => monty.clone(),
            Err(error) => bail!("{error:#}"),
        };
        let hosts = self.source.hosts();
        let built = script::run(&monty, script, &hosts, Limits::default())?;
        let id = self.store.save(script, situation, &built, now())?;
        self.store.show(&id, &built.json, by, now())?;
        let (width, height) = SIZE;
        Ok(json!({
            "id": id,
            "title": built.display.title,
            "printed": built.printed,
            "screen": to_text(&built.display, &hosts, now(), width, height),
        }))
    }

    /// Show a cached display again, with current readings.
    ///
    /// # Errors
    /// When there is no display `id`, it needs a reading nothing here has, or it
    /// no longer works.
    pub fn reuse(&mut self, id: &str, by: By) -> Result<Value> {
        let cached = self.store.get(id)?;
        let missing = missing(&cached.needs, &self.source.hosts());
        if !missing.is_empty() {
            bail!(
                "{id} needs readings that aren't measured here: {}",
                missing.join(", ")
            );
        }
        self.show(&cached.script, &cached.situation, by)
    }

    fn find(&mut self) -> Result<Value> {
        let hosts = self.source.hosts();
        let all = self.store.list()?.into_iter().map(|(id, cached)| {
            json!({
                "id": id,
                "title": cached.title,
                "situation": cached.situation,
                "missing": missing(&cached.needs, &hosts),
            })
        });
        Ok(json!({"displays": all.collect::<Vec<_>>()}))
    }

    fn screen(&mut self, arguments: &Value) -> Result<Value> {
        let screen = self.store.screen().context("nothing is on screen yet")?;
        let display = Display::parse(&screen.json)?;
        let size = |name: &str, default: u16| {
            arguments[name]
                .as_u64()
                .and_then(|size| u16::try_from(size.clamp(1, 300)).ok())
                .unwrap_or(default)
        };
        let (width, height) = (size("columns", SIZE.0), size("rows", SIZE.1));
        Ok(json!({
            "id": screen.id,
            "pinned": screen.pinned,
            "screen": to_text(&display, &self.source.hosts(), now(), width, height),
        }))
    }
}

/// The readings in `needs` that no host has.
fn missing(needs: &[String], hosts: &[Host]) -> Vec<String> {
    needs
        .iter()
        .filter(|name| {
            !name
                .parse()
                .is_ok_and(|metric| hosts.iter().any(|host| host.value(metric).is_some()))
        })
        .cloned()
        .collect()
}

impl Tools for Displays {
    fn name(&self) -> &'static str {
        "gila-display"
    }

    fn list(&self) -> Value {
        let text = |description: &str| json!({"type": "string", "description": description});
        let size = |description: &str| json!({"type": "integer", "minimum": 1, "maximum": 300, "description": description});
        let tool = |name: &str, description: &str, properties: Value, required: Value| {
            json!({
                "name": name,
                "description": description,
                "inputSchema": {
                    "type": "object", "properties": properties, "required": required,
                    "additionalProperties": false
                }
            })
        };
        json!([
            tool(
                "display_find",
                "List the monitoring displays you can reuse, and the situation each was written \
                 for. Call this before writing a new one.",
                json!({}),
                json!([])
            ),
            tool(
                "display_reuse",
                "Show a display from display_find again, with current readings.",
                json!({"id": text("The display's id.")}),
                json!(["id"])
            ),
            tool(
                "display_guide",
                "How to write a display. Read it before the first display_show.",
                json!({}),
                json!([])
            ),
            tool(
                "display_show",
                "Run a Python script that builds a monitoring display, and show it to the \
                 operator. Returns what the screen looks like, or what went wrong. A display that \
                 works is kept for reuse.",
                json!({
                    "script": text("Python that calls dashboard(). See display_guide."),
                    "situation": text("What is being watched and why, for example: disk filling \
                        on one host. Used to find this display again.")
                }),
                json!(["script", "situation"])
            ),
            tool(
                "display_screen",
                "See what is on the operator's screen now, as text.",
                json!({"columns": size("Width. Default: 120."), "rows": size("Height. Default: 40.")}),
                json!([])
            )
        ])
    }

    fn call(&mut self, name: &str, arguments: Value) -> Result<Value> {
        let text = |name: &str| {
            arguments[name]
                .as_str()
                .with_context(|| format!("`{name}` is required"))
        };
        match name {
            "display_guide" => Ok(script::GUIDE.into()),
            "display_find" => self.find(),
            "display_reuse" => self.reuse(text("id")?, By::Model),
            "display_show" => self.show(text("script")?, text("situation")?, By::Model),
            "display_screen" => self.screen(&arguments),
            other => bail!("unknown tool {other:?}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::data::replay;
    use super::*;

    /// See `script::tests::build` for why these can be skipped.
    fn displays(dir: &std::path::Path) -> Option<Displays> {
        let monty = script::find_monty();
        if let Err(error) = &monty {
            assert!(
                std::env::var_os("GILA_REQUIRE_MONTY").is_none(),
                "{error:#}"
            );
            eprintln!("skipped: {error:#}");
            return None;
        }
        Some(Displays {
            store: Store::open(dir).unwrap(),
            monty,
            source: Source::Fixed(replay()),
        })
    }

    const OVERVIEW: &str = "dashboard('All', each_host(1, text('{host} {cpu.percent}')))";

    #[test]
    fn a_display_is_written_once_and_reused() {
        let dir = tempfile::tempdir().unwrap();
        let Some(mut displays) = displays(dir.path()) else {
            return;
        };
        let shown = displays
            .call(
                "display_show",
                json!({"script": OVERVIEW, "situation": "a look around"}),
            )
            .unwrap();
        assert!(
            shown["screen"].as_str().unwrap().contains("desk 16%"),
            "{shown:#}"
        );

        let found = displays.call("display_find", json!({})).unwrap();
        assert_eq!(found["displays"][0]["situation"], "a look around");
        assert_eq!(found["displays"][0]["id"], shown["id"]);
        let again = displays
            .call("display_reuse", json!({"id": shown["id"]}))
            .unwrap();
        assert_eq!(again["screen"], shown["screen"]);
        let screen = displays
            .call("display_screen", json!({"columns": 20, "rows": 2}))
            .unwrap();
        assert_eq!(screen["screen"], "desk 16%\nbuild 11%\n");
    }

    #[test]
    fn a_bad_display_leaves_the_last_good_one_up() {
        let dir = tempfile::tempdir().unwrap();
        let Some(mut displays) = displays(dir.path()) else {
            return;
        };
        displays.show(OVERVIEW, "", By::Model).unwrap();
        let before = displays.store.screen();
        for bad in ["1 / 0", "dashboard('t', graph('cpu.percent'))"] {
            assert!(displays.show(bad, "", By::Operator).is_err());
        }
        assert_eq!(displays.store.screen(), before);
        assert_eq!(
            displays.store.list().unwrap().len(),
            1,
            "only what worked is kept"
        );
    }

    #[test]
    fn a_display_without_its_data_says_what_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let Some(mut displays) = displays(dir.path()) else {
            return;
        };
        let shown = displays
            .show(
                "dashboard('GPU', each_host(3, graph('gpu.percent')))",
                "gpu busy",
                By::Operator,
            )
            .unwrap();
        // Without the two machines that have a GPU.
        let hosts = replay()
            .into_iter()
            .filter(|h| !["desk", "gpu"].contains(&h.name.as_str()));
        displays.source = Source::Fixed(hosts.collect());
        let found = displays.call("display_find", json!({})).unwrap();
        assert_eq!(found["displays"][0]["missing"], json!(["gpu.percent"]));
        let error = displays
            .reuse(shown["id"].as_str().unwrap(), By::Operator)
            .unwrap_err();
        assert!(error.to_string().contains("gpu.percent"), "{error}");
    }

    #[test]
    fn a_missing_monty_is_explained() {
        let dir = tempfile::tempdir().unwrap();
        let mut displays = Displays {
            store: Store::open(dir.path()).unwrap(),
            monty: Err(anyhow::anyhow!(script::INSTALL_HELP)),
            source: Source::Fixed(replay()),
        };
        let error = displays.show(OVERVIEW, "", By::Model).unwrap_err();
        assert!(error.to_string().contains("GILA_MONTY"), "{error}");
    }
}
