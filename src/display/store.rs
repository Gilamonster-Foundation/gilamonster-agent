//! The displays a model has written, and the one on screen (#112).
//!
//! Everything lives in `displays` under `GILA_HOME`. The cache keeps scripts,
//! never readings: showing a cached display runs its script again, so it always
//! fits the machines that are there now.

use std::collections::BTreeSet;
use std::fs::File;
use std::path::{Path, PathBuf};

use anyhow::{bail, ensure, Context, Result};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::data::Metric;
use super::script::Built;
use super::{Display, Node};

/// Displays kept. The one unused for longest goes first.
const MAX_CACHED: usize = 100;
/// Displays `back` can return to.
const MAX_BACK: usize = 20;
/// Seconds a display stays up before a model can replace it.
pub const MIN_SECONDS: u64 = 10;
/// Part of every id, so a new format version starts a new set of ids.
const FORMAT: &str = "gila-display/1";

/// A display that worked, and why it was written.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cached {
    pub title: String,
    pub situation: String,
    pub script: String,
    /// Readings it can't do without.
    pub needs: Vec<String>,
    /// Seconds since 1970.
    pub last_worked: u64,
}

/// What is on screen.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Screen {
    /// The display, in the file format.
    pub json: String,
    /// Which cached display it is.
    pub id: String,
    pub since: u64,
    /// The operator wants this one to stay.
    #[serde(default)]
    pub pinned: bool,
    /// Ids shown before, latest last.
    #[serde(default)]
    pub before: Vec<String>,
}

/// Who is changing the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum By {
    Operator,
    Model,
}

pub struct Store {
    dir: PathBuf,
}

impl Store {
    /// The store in `displays` under `gila_home`.
    ///
    /// # Errors
    /// When the folder can't be created.
    pub fn open(gila_home: &Path) -> Result<Self> {
        let dir = gila_home.join("displays");
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder
            .create(dir.join("cache"))
            .with_context(|| format!("failed to create {}", dir.display()))?;
        Ok(Self { dir })
    }

    /// Keep a display that worked. Returns its id.
    ///
    /// # Errors
    /// When the cache can't be written.
    pub fn save(&self, script: &str, situation: &str, built: &Built, now: u64) -> Result<String> {
        let _lock = self.lock()?;
        let id = id(script);
        let cached = Cached {
            title: built.display.title.clone(),
            situation: situation.to_string(),
            script: script.to_string(),
            needs: needs(&built.display),
            last_worked: now,
        };
        write(&self.cached(&id), &cached)?;
        let mut all = self.list()?;
        // `list` has the latest first.
        for (old, _) in all.split_off(all.len().min(MAX_CACHED)) {
            std::fs::remove_file(self.cached(&old))?;
        }
        Ok(id)
    }

    /// Every cached display, the one used last first.
    ///
    /// # Errors
    /// When the cache can't be read. A damaged entry is left out.
    pub fn list(&self) -> Result<Vec<(String, Cached)>> {
        let mut all = Vec::new();
        for entry in std::fs::read_dir(self.dir.join("cache"))? {
            let path = entry?.path();
            let id = path.file_stem().and_then(|name| name.to_str());
            if let (Some(id), Ok(cached)) = (id, read::<Cached>(&path)) {
                all.push((id.to_string(), cached));
            }
        }
        all.sort_by(|(a_id, a), (b_id, b)| (b.last_worked, b_id).cmp(&(a.last_worked, a_id)));
        Ok(all)
    }

    /// # Errors
    /// When there is no display `id`.
    pub fn get(&self, id: &str) -> Result<Cached> {
        ensure!(
            !id.is_empty() && id.bytes().all(|b| b.is_ascii_hexdigit()),
            "there is no display {id:?}"
        );
        read(&self.cached(id)).with_context(|| format!("there is no display {id:?}"))
    }

    /// # Errors
    /// When there is no display `id`.
    pub fn rename(&self, id: &str, title: &str) -> Result<()> {
        let _lock = self.lock()?;
        let mut cached = self.get(id)?;
        cached.title = title.to_string();
        write(&self.cached(id), &cached)
    }

    /// # Errors
    /// When there is no display `id`.
    pub fn delete(&self, id: &str) -> Result<()> {
        let _lock = self.lock()?;
        self.get(id)?;
        Ok(std::fs::remove_file(self.cached(id))?)
    }

    /// What is on screen, if anything was ever shown.
    #[must_use]
    pub fn screen(&self) -> Option<Screen> {
        read(&self.dir.join("screen.json")).ok()
    }

    /// Put a display on screen.
    ///
    /// # Errors
    /// For a model, when the operator pinned a display or the last one has been
    /// up for less than [`MIN_SECONDS`].
    pub fn show(&self, id: &str, json: &str, by: By, now: u64) -> Result<()> {
        let _lock = self.lock()?;
        let old = self.screen().unwrap_or_default();
        if by == By::Model && old.id != id {
            ensure!(
                !old.pinned,
                "the operator pinned the display on screen, so it stays. \
                 This one is saved as {id}"
            );
            let up = now.saturating_sub(old.since);
            ensure!(
                up >= MIN_SECONDS,
                "the screen changed {up} seconds ago. Leave it up for at least {MIN_SECONDS}. \
                 This one is saved as {id}"
            );
        }
        let mut before = old.before;
        if old.id != id && !old.id.is_empty() {
            before.push(old.id);
            before.drain(..before.len().saturating_sub(MAX_BACK));
        }
        self.put(&Screen {
            json: json.to_string(),
            id: id.to_string(),
            since: now,
            pinned: old.pinned,
            before,
        })
    }

    /// Keep the display on screen until it is unpinned, or let it go.
    ///
    /// # Errors
    /// When nothing is on screen.
    pub fn pin(&self, pinned: bool) -> Result<()> {
        let _lock = self.lock()?;
        let mut screen = self.screen().context("nothing is on screen yet")?;
        screen.pinned = pinned;
        self.put(&screen)
    }

    /// Take the display before this one off the list and return its id, for the
    /// caller to show.
    ///
    /// # Errors
    /// When there is no earlier display.
    pub fn back(&self) -> Result<String> {
        let _lock = self.lock()?;
        let mut screen = self.screen().context("nothing is on screen yet")?;
        while let Some(id) = screen.before.pop() {
            if self.get(&id).is_ok() {
                // Showing it must not put the one being left on the list.
                screen.id.clear();
                self.put(&screen)?;
                return Ok(id);
            }
        }
        bail!("there is no earlier display")
    }

    fn put(&self, screen: &Screen) -> Result<()> {
        write(&self.dir.join("screen.json"), screen)
    }

    fn cached(&self, id: &str) -> PathBuf {
        self.dir.join("cache").join(format!("{id}.json"))
    }

    /// Two gila sessions share one store.
    fn lock(&self) -> Result<File> {
        let file = File::create(self.dir.join("lock"))?;
        file.lock()?;
        Ok(file)
    }
}

fn id(script: &str) -> String {
    let digest = Sha256::new()
        .chain_update(FORMAT)
        .chain_update([0])
        .chain_update(script)
        .finalize();
    digest[..6]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn read<T: DeserializeOwned>(path: &Path) -> Result<T> {
    Ok(serde_json::from_slice(&std::fs::read(path)?)?)
}

/// Replaced in one step, so a reader never sees half a file.
fn write(path: &Path, value: &impl Serialize) -> Result<()> {
    let dir = path.parent().context("a file needs a folder")?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(&mut file, value)?;
    file.persist(path)?;
    Ok(())
}

/// The readings `display` graphs without checking for them first with `when`.
/// Text shows `--` for a missing reading, which is no reason to skip a display.
fn needs(display: &Display) -> Vec<String> {
    fn walk(node: &Node, found: &mut BTreeSet<Metric>) {
        match node {
            Node::Rows(items) | Node::Columns(items) => {
                items.iter().for_each(|item| walk(item, found));
            }
            Node::Fit(choices) => choices.iter().for_each(|choice| walk(&choice.show, found)),
            Node::Fixed { show, .. }
            | Node::EachHost { show, .. }
            | Node::Host { show, .. }
            | Node::Box { show, .. } => walk(show, found),
            Node::Graph { data, .. } | Node::Meter { data, .. } => {
                found.insert(*data);
            }
            Node::Mirror { up, down, .. } => {
                found.insert(*up);
                found.insert(*down);
            }
            Node::Text(_)
            | Node::When { .. }
            | Node::Cores {}
            | Node::Processes {}
            | Node::Portrait {} => {}
        }
    }
    let mut found = BTreeSet::new();
    walk(&display.show, &mut found);
    found.iter().map(|metric| metric.name().into()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn built(title: &str) -> Built {
        let json = format!(
            r#"{{"format": "gila-display/1", "title": "{title}", "show": {{"each_host": {{"height": 3, "show": {{"rows": [
                {{"text": "{{disk.percent}}"}},
                {{"graph": {{"data": "cpu.percent"}}}},
                {{"when": {{"has": "gpu.percent", "show": {{"graph": {{"data": "gpu.percent"}}}}}}}}
            ]}}}}}}}}"#
        );
        Built {
            display: Display::parse(&json).unwrap(),
            json,
            printed: String::new(),
        }
    }

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        (dir, store)
    }

    #[test]
    fn a_display_survives_a_restart() {
        let (dir, store) = store();
        let id = store
            .save("script", "disk filling", &built("Disks"), 5)
            .unwrap();
        assert_eq!(
            store
                .save("script", "disk filling", &built("Disks"), 9)
                .unwrap(),
            id
        );
        drop(store);
        let store = Store::open(dir.path()).unwrap();
        let all = store.list().unwrap();
        assert_eq!(all.len(), 1, "the same script is the same display");
        assert_eq!(all[0].0, id);
        assert_eq!(all[0].1.last_worked, 9);
        assert_eq!(all[0].1.needs, ["cpu.percent"]);

        store.rename(&id, "Full disks").unwrap();
        assert_eq!(store.get(&id).unwrap().title, "Full disks");
        store.delete(&id).unwrap();
        for id in [id.as_str(), "", "../screen", "zz"] {
            assert!(store
                .get(id)
                .unwrap_err()
                .to_string()
                .contains("no display"));
        }
    }

    #[test]
    fn the_cache_drops_what_was_unused_longest() {
        let (_dir, store) = store();
        for n in 0..MAX_CACHED as u64 + 3 {
            store
                .save(&format!("script {n}"), "", &built("t"), n)
                .unwrap();
        }
        let all = store.list().unwrap();
        assert_eq!(all.len(), MAX_CACHED);
        assert_eq!(all.last().unwrap().1.last_worked, 3);
    }

    #[test]
    fn a_damaged_entry_is_left_out() {
        let (dir, store) = store();
        store.save("script", "", &built("t"), 1).unwrap();
        std::fs::write(dir.path().join("displays/cache/abc.json"), "{").unwrap();
        assert_eq!(store.list().unwrap().len(), 1);
    }

    #[test]
    fn the_operator_has_the_last_word_on_the_screen() {
        let (_dir, store) = store();
        assert!(store.screen().is_none());
        assert!(store.pin(true).is_err());
        let ids: Vec<String> = ["a", "b", "c"]
            .iter()
            .map(|script| store.save(script, "", &built(script), 1).unwrap())
            .collect();
        let on_screen = || store.screen().unwrap().id;
        store.show(&ids[0], "{}", By::Model, 100).unwrap();

        // Too soon for a model, but not for the operator.
        let error = store.show(&ids[1], "{}", By::Model, 105).unwrap_err();
        assert!(error.to_string().contains("5 seconds ago"), "{error}");
        store.show(&ids[0], "{}", By::Model, 105).unwrap();
        store.show(&ids[1], "{}", By::Operator, 106).unwrap();
        assert_eq!(on_screen(), ids[1]);

        store.pin(true).unwrap();
        let error = store.show(&ids[2], "{}", By::Model, 500).unwrap_err();
        assert!(error.to_string().contains("pinned"), "{error}");
        assert_eq!(on_screen(), ids[1]);
        store.pin(false).unwrap();
        store.show(&ids[2], "{}", By::Model, 500).unwrap();

        for expected in [&ids[1], &ids[0]] {
            let id = store.back().unwrap();
            store.show(&id, "{}", By::Operator, 501).unwrap();
            assert_eq!(on_screen(), *expected);
        }
        assert!(store.back().is_err());
    }
}
