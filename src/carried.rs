//! The `bash` shipped with gila (#107).
//!
//! It is Brush, built from newt's carried tools, so a model has the same `bash`
//! on Windows, macOS and Linux. It lives in `tools/shell` beside gila's own
//! program. That folder holds nothing else, so putting it first on `PATH`
//! changes only `bash`. Brush itself then adds the carried `ls`, `grep` and so on
//! for the scripts it runs.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Set to `system` to use the `bash` already on `PATH`.
pub const CHOICE: &str = "GILA_BASH";

/// Put the carried `bash` first on this process's `PATH`, which the model's
/// commands inherit. Does nothing in a build without it, such as `cargo install`.
///
/// Call it before starting any thread: it changes the environment.
pub fn use_carried_bash() {
    if std::env::var_os(CHOICE).is_some_and(|choice| choice == "system") {
        return;
    }
    // Packages install gila as a link, and the tools beside the real file.
    let gila = std::env::current_exe().and_then(|gila| gila.canonicalize());
    let path = gila
        .ok()
        .and_then(|gila| shell_dir(&gila))
        .and_then(|dir| with_first(&dir, std::env::var_os("PATH")));
    if let Some(path) = path {
        std::env::set_var("PATH", path);
    }
}

fn shell_dir(gila: &Path) -> Option<PathBuf> {
    let dir = gila.parent()?.join("tools").join("shell");
    let bash = format!("bash{}", std::env::consts::EXE_SUFFIX);
    dir.join(bash).is_file().then_some(dir)
}

/// `path` with `dir` at the front, once.
fn with_first(dir: &Path, path: Option<OsString>) -> Option<OsString> {
    let path = path.unwrap_or_default();
    let others =
        std::env::split_paths(&path).filter(|other| other != dir && *other != PathBuf::new());
    std::env::join_paths(std::iter::once(dir.to_path_buf()).chain(others)).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_carried_bash_is_used_only_when_it_is_there() {
        let dir = tempfile::tempdir().unwrap();
        let gila = dir.path().join("gila");
        assert_eq!(shell_dir(&gila), None);
        let shell = dir.path().join("tools").join("shell");
        std::fs::create_dir_all(&shell).unwrap();
        assert_eq!(shell_dir(&gila), None, "an empty folder isn't enough");
        let bash = format!("bash{}", std::env::consts::EXE_SUFFIX);
        std::fs::write(shell.join(bash), "").unwrap();
        assert_eq!(shell_dir(&gila), Some(shell));
    }

    #[test]
    fn it_goes_first_and_the_rest_keeps_its_order() {
        let join = |dirs: &[&str]| std::env::join_paths(dirs).unwrap();
        let first = |path| with_first(Path::new("/gila/tools/shell"), path);
        assert_eq!(first(None), Some(join(&["/gila/tools/shell"])));
        let once = first(Some(join(&["/usr/bin", "/bin"]))).unwrap();
        assert_eq!(once, join(&["/gila/tools/shell", "/usr/bin", "/bin"]));
        assert_eq!(
            first(Some(once.clone())),
            Some(once),
            "a nested gila adds nothing"
        );
    }
}
