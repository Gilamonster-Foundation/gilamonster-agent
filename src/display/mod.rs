//! Monitoring screens described by a data file (#110).
//!
//! A [`Display`] says what to draw and where. It names readings, never values,
//! so one file keeps showing live data, and a program that writes one can't put
//! numbers on the screen that nothing measured. [`data`] holds the readings and
//! [`render`] draws them. `docs/DISPLAYS.md` describes the format.

pub mod data;
pub mod render;
pub mod script;
pub mod server;
pub mod store;

use std::fmt;

use anyhow::{bail, ensure, Result};
use serde::{de, Deserialize, Deserializer};

use data::Metric;

/// The largest file accepted.
const MAX_BYTES: usize = 256 * 1024;
/// The most nodes in one display.
const MAX_NODES: usize = 1000;
/// Monty's Summary screen.
pub const SUMMARY: &str = include_str!("summary.json");

/// One screen.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Display {
    pub format: Format,
    pub title: String,
    pub show: Node,
}

/// The version of the format a file is written in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum Format {
    #[serde(rename = "gila-display/1")]
    V1,
}

/// Something to draw, or a way to arrange other nodes.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Node {
    /// Top to bottom, sharing the height.
    Rows(Vec<Node>),
    /// Left to right, sharing the width.
    Columns(Vec<Node>),
    /// Exactly `size` lines in `rows`, or columns in `columns`.
    Fixed {
        size: u16,
        show: Box<Node>,
    },
    /// The first choice the space is large enough for.
    Fit(Vec<Choice>),
    /// One copy for each host, top to bottom.
    EachHost {
        height: u16,
        show: Box<Node>,
    },
    /// Show one named host's readings.
    Host {
        name: String,
        show: Box<Node>,
    },
    /// Takes no space unless the host has this reading.
    When {
        has: Metric,
        show: Box<Node>,
    },
    Box {
        title: Template,
        #[serde(default)]
        color: Color,
        show: Box<Node>,
    },
    Text(Template),
    /// A reading over time.
    Graph {
        data: Metric,
        #[serde(default)]
        max: Option<Limit>,
    },
    /// Two readings over time, growing up and down from the middle.
    Mirror {
        up: Metric,
        down: Metric,
        #[serde(default)]
        max: Option<Limit>,
    },
    /// The latest reading as a bar.
    Meter {
        label: String,
        data: Metric,
        #[serde(default)]
        max: Option<Limit>,
    },
    /// One short graph for each CPU core.
    Cores {},
    /// Processes, busiest first.
    Processes {},
    /// Monty.
    Portrait {},
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Choice {
    #[serde(default)]
    pub min_width: u16,
    /// Lines needed for each host, or in all when there is no `each_host`.
    #[serde(default)]
    pub min_height: u16,
    #[serde(default)]
    pub min_height_per_host: u16,
    pub show: Node,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Color {
    #[default]
    Gray,
    Cyan,
    Yellow,
    Green,
    Magenta,
    Blue,
    Red,
}

/// The value at the top of a graph.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Limit(pub f64);

impl<'de> Deserialize<'de> for Limit {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = f64::deserialize(deserializer)?;
        if value.is_finite() && value > 0.0 {
            Ok(Self(value))
        } else {
            Err(de::Error::custom("must be a number above 0"))
        }
    }
}

/// Text with readings in braces, such as `CPU {cpu.percent}`.
#[derive(Debug, Clone, PartialEq)]
pub struct Template(pub Vec<Piece>);

#[derive(Debug, Clone, PartialEq)]
pub enum Piece {
    Text(String),
    Host,
    Clock,
    State,
    Value(Metric),
}

impl<'de> Deserialize<'de> for Template {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::parse(&String::deserialize(deserializer)?).map_err(de::Error::custom)
    }
}

impl Template {
    fn parse(text: &str) -> Result<Self, String> {
        let mut pieces = Vec::new();
        let mut rest = text;
        while let Some(open) = rest.find('{') {
            if open > 0 {
                pieces.push(Piece::Text(rest[..open].to_string()));
            }
            let after = &rest[open + 1..];
            let close = after.find('}').ok_or("a { has no matching }")?;
            pieces.push(match &after[..close] {
                "host" => Piece::Host,
                "clock" => Piece::Clock,
                "state" => Piece::State,
                name => {
                    Piece::Value(name.parse().map_err(|()| {
                        format!("{{{name}}} is not host, clock, state or a reading")
                    })?)
                }
            });
            rest = &after[close + 1..];
        }
        if !rest.is_empty() {
            pieces.push(Piece::Text(rest.to_string()));
        }
        Ok(Self(pieces))
    }
}

impl Display {
    /// Read a display from JSON.
    ///
    /// # Errors
    /// With the place in the file that is wrong, such as
    /// `show.rows[1].graph.data`, and why.
    pub fn parse(text: &str) -> Result<Self> {
        ensure!(
            text.len() <= MAX_BYTES,
            "a display can be at most {MAX_BYTES} bytes, this is {}",
            text.len()
        );
        let mut json = serde_json::Deserializer::from_str(text);
        let display: Self = match serde_path_to_error::deserialize(&mut json) {
            Ok(display) => display,
            Err(error) => bail!("{}: {}", error.path(), error.inner()),
        };
        json.end()?;
        let mut nodes = 0;
        check(&display.show, &Path(None, "show".into()), false, &mut nodes)?;
        Ok(display)
    }
}

/// Read a screen size such as `180x50`.
///
/// # Errors
/// When `text` isn't two numbers from 1 to 1000 with an `x` between them.
pub fn parse_size(text: &str) -> Result<(u16, u16), String> {
    let number = |text: &str| text.parse().ok().filter(|n| (1..=1000).contains(n));
    text.split_once('x')
        .and_then(|(width, height)| Some((number(width)?, number(height)?)))
        .ok_or_else(|| "expected a size such as 180x50, at most 1000x1000".into())
}

/// Where a node is, written the way `serde_path_to_error` does.
struct Path<'a>(Option<&'a Path<'a>>, String);

impl Path<'_> {
    fn then(&self, step: impl Into<String>) -> Path<'_> {
        Path(Some(self), step.into())
    }
}

impl fmt::Display for Path<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(parent) = self.0 {
            write!(f, "{parent}.")?;
        }
        f.write_str(&self.1)
    }
}

/// The rules serde can't express.
fn check(node: &Node, at: &Path<'_>, has_host: bool, nodes: &mut usize) -> Result<()> {
    *nodes += 1;
    ensure!(
        *nodes <= MAX_NODES,
        "{at}: a display can have at most {MAX_NODES} nodes"
    );
    let needs_host = |what: &str| -> Result<()> {
        ensure!(
            has_host,
            "{at}.{what}: needs a host. Put it inside each_host or host"
        );
        Ok(())
    };
    let template = |template: &Template, what: &str| -> Result<()> {
        if template.0.iter().any(|p| !matches!(p, Piece::Text(_))) {
            needs_host(what)?;
        }
        Ok(())
    };
    match node {
        Node::Rows(items) | Node::Columns(items) => {
            let name = if matches!(node, Node::Rows(_)) {
                "rows"
            } else {
                "columns"
            };
            ensure!(!items.is_empty(), "{at}.{name}: is empty");
            for (index, item) in items.iter().enumerate() {
                check(item, &at.then(format!("{name}[{index}]")), has_host, nodes)?;
            }
        }
        Node::Fit(choices) => {
            let Some(last) = choices.last() else {
                bail!("{at}.fit: is empty");
            };
            ensure!(
                last.min_width == 0 && last.min_height == 0 && last.min_height_per_host == 0,
                "{at}.fit[{}]: the last choice must fit any size, so it can't have a minimum",
                choices.len() - 1
            );
            for (index, choice) in choices.iter().enumerate() {
                let at = at.then(format!("fit[{index}].show"));
                check(&choice.show, &at, has_host, nodes)?;
            }
        }
        Node::Fixed { size, show } => {
            ensure!(*size > 0, "{at}.fixed.size: must be above 0");
            check(show, &at.then("fixed.show"), has_host, nodes)?;
        }
        Node::EachHost { height, show } => {
            ensure!(*height > 0, "{at}.each_host.height: must be above 0");
            check(show, &at.then("each_host.show"), true, nodes)?;
        }
        Node::Host { show, .. } => check(show, &at.then("host.show"), true, nodes)?,
        Node::When { show, .. } => {
            needs_host("when")?;
            check(show, &at.then("when.show"), has_host, nodes)?;
        }
        Node::Box { title, show, .. } => {
            template(title, "box.title")?;
            check(show, &at.then("box.show"), has_host, nodes)?;
        }
        Node::Text(text) => template(text, "text")?,
        Node::Graph { .. } => needs_host("graph")?,
        Node::Mirror { .. } => needs_host("mirror")?,
        Node::Meter { .. } => needs_host("meter")?,
        Node::Cores {} => needs_host("cores")?,
        Node::Processes {} => needs_host("processes")?,
        Node::Portrait {} => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn error(show: &str) -> String {
        let text = format!(r#"{{"format": "gila-display/1", "title": "t", "show": {show}}}"#);
        format!("{:#}", Display::parse(&text).unwrap_err())
    }

    #[test]
    fn the_summary_is_a_valid_display() {
        Display::parse(SUMMARY).unwrap();
    }

    #[test]
    fn an_error_names_the_field_that_is_wrong() {
        for (show, field, why) in [
            (
                r#"{"each_host": {"height": 3, "show": {"rows": [{"text": "a"}, {"graph": {"data": "cpu.pct"}}]}}}"#,
                "show.each_host.show.rows[1].graph.data",
                "unknown variant `cpu.pct`",
            ),
            (r#"{"grpah": {}}"#, "show", "unknown variant `grpah`"),
            (
                r#"{"host": {"name": "a", "show": {"graph": {"data": "cpu.percent", "maximum": 5}}}}"#,
                "show.host.show.graph.maximum",
                "unknown field `maximum`",
            ),
            (
                r#"{"host": {"name": "a", "show": {"graph": {"data": "cpu.percent", "max": 0}}}}"#,
                "show.host.show.graph.max",
                "above 0",
            ),
            (r#"{"text": "CPU {cpu}"}"#, "show.text", "{cpu} is not"),
            (r#"{"text": "CPU {cpu"}"#, "show.text", "no matching }"),
            (
                r#"{"rows": [{"cores": {}}]}"#,
                "show.rows[0].cores",
                "needs a host",
            ),
            (r#"{"text": "on {host}"}"#, "show.text", "needs a host"),
            (r#"{"rows": []}"#, "show.rows", "is empty"),
            (
                r#"{"fit": [{"min_width": 9, "show": {"portrait": {}}}]}"#,
                "show.fit[0]",
                "must fit any size",
            ),
        ] {
            let error = error(show);
            assert!(error.starts_with(field), "{field} in {error}");
            assert!(error.contains(why), "{why} in {error}");
        }
    }

    #[test]
    fn a_size_is_two_numbers() {
        assert_eq!(parse_size("180x50"), Ok((180, 50)));
        for bad in ["180", "0x5", "5x", "5x2000", "-1x5"] {
            assert!(parse_size(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn another_format_or_an_oversized_display_is_refused() {
        let newer = r#"{"format": "gila-display/2", "title": "t", "show": {"portrait": {}}}"#;
        let error = Display::parse(newer).unwrap_err().to_string();
        assert!(error.starts_with("format: "), "{error}");

        let many = vec![r#"{"portrait": {}}"#; MAX_NODES + 1].join(",");
        assert!(super::tests::error(&format!(r#"{{"rows": [{many}]}}"#)).contains("at most"));
        assert!(Display::parse(&" ".repeat(MAX_BYTES + 1)).is_err());
        // Deep nesting is an error, never a crash.
        let deep = format!(
            "{}{}{}",
            r#"{"rows":["#.repeat(5000),
            "1",
            "]}".repeat(5000)
        );
        assert!(super::tests::error(&deep).contains("recursion limit"));
    }
}
