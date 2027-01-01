//! gila's name, version and artwork for the screens it inherits from newt.
//!
//! newt reads them from the environment, and the artwork from files. The program
//! carries the files, because a packaged gila has no source folder to read.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// Every setting newt reads. A newt helper must not inherit gila's.
pub const SETTINGS: [&str; 6] = [
    LOGO_DIR,
    "NEWT_BRAND_LOGO_PREFIX",
    "NEWT_BRAND_NAME",
    "NEWT_BRAND_TAGLINE",
    "NEWT_BRAND_VERSION",
    "NEWT_BRAND_PLUGINS",
];
const LOGO_DIR: &str = "NEWT_BRAND_LOGO_DIR";

macro_rules! logos {
    ($($name:literal),* $(,)?) => {
        [$(($name, include_str!(concat!("../docs/logos/", $name)))),*]
    };
}

/// One file for each size newt asks for.
const LOGOS: [(&str, &str); 8] = logos![
    "gilly-ansi-1.txt",
    "gilly-ansi-10.txt",
    "gilly-ansi-20.txt",
    "gilly-ansi-40.txt",
    "gilly-ansi-full.txt",
    "gilly-ansi-120.txt",
    "gilly-ansi-160.txt",
    "gilly-ascii-40.txt",
];

/// Name this process gila. Settings the operator made already win.
///
/// Call it before starting any thread: it changes the environment.
pub fn use_gilas_name() {
    for (name, value) in [
        ("NEWT_BRAND_LOGO_PREFIX", "gilly"),
        ("NEWT_BRAND_NAME", "gilamonster"),
        ("NEWT_BRAND_TAGLINE", "the agent matrix"),
        ("NEWT_BRAND_VERSION", crate::build_info::VERSION_WITH_COMMIT),
    ] {
        set_default(name, value.into());
    }
}

/// Give newt's screens gila's artwork. Without it they show newt's.
///
/// Call it before starting any thread: it changes the environment.
pub fn use_gilas_artwork() {
    if std::env::var_os(LOGO_DIR).is_some() {
        return;
    }
    match crate::gila_home().and_then(|home| write_logos(&home)) {
        Ok(dir) => set_default(LOGO_DIR, dir.into()),
        Err(reason) => eprintln!("→ gila: showing newt's logo: {reason:#}"),
    }
}

fn set_default(name: &str, value: OsString) {
    if std::env::var_os(name).is_none() {
        std::env::set_var(name, value);
    }
}

/// Put the artwork in `cache/logos` under `gila_home`, and return that folder.
fn write_logos(gila_home: &Path) -> Result<PathBuf> {
    let dir = gila_home.join("cache").join("logos");
    std::fs::create_dir_all(&dir).with_context(|| format!("failed to create {}", dir.display()))?;
    for (name, art) in LOGOS {
        let path = dir.join(name);
        if std::fs::read(&path).is_ok_and(|now| now == art.as_bytes()) {
            continue;
        }
        // Another gila may be reading the old file.
        let mut file = tempfile::NamedTempFile::new_in(&dir)?;
        std::io::Write::write_all(&mut file, art.as_bytes())?;
        file.persist(&path)
            .with_context(|| format!("failed to write {}", path.display()))?;
    }
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_artwork_is_written_once_and_repaired() {
        let home = tempfile::tempdir().unwrap();
        let dir = write_logos(home.path()).unwrap();
        let path = dir.join("gilly-ansi-20.txt");
        let written = std::fs::metadata(&path).unwrap().modified().unwrap();
        write_logos(home.path()).unwrap();
        let again = std::fs::metadata(&path).unwrap().modified().unwrap();
        assert_eq!(written, again, "an up-to-date file is left alone");

        std::fs::write(&path, "old").unwrap();
        write_logos(home.path()).unwrap();
        for (name, art) in LOGOS {
            assert_eq!(std::fs::read_to_string(dir.join(name)).unwrap(), art);
        }
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), LOGOS.len());
    }

    #[test]
    fn a_folder_that_cannot_be_made_is_an_error() {
        let home = tempfile::NamedTempFile::new().unwrap();
        let error = write_logos(home.path()).unwrap_err();
        assert!(error.to_string().contains("logos"), "{error:#}");
    }
}
