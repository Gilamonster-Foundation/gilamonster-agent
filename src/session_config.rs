//! The per-session newt config that `gila hotseat` and `gila code` hand to the
//! inherited TUI.
//!
//! newt reads it through `$NEWT_CONFIG`, and then looks for model cards in a
//! `models` directory beside that file instead of in the operator's own. So the
//! operator's cards are copied next to the session config (#118).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use newt_core::Config;

/// A session config in its own private directory, removed on drop.
#[derive(Debug)]
pub struct SessionConfig {
    dir: tempfile::TempDir,
}

impl SessionConfig {
    /// Write `config`, with the model cards found in `cards`.
    ///
    /// # Errors
    /// When the config cannot be serialized, or the directory, the config or a
    /// card cannot be written.
    pub fn write(config: &Config, cards: Option<&Path>) -> Result<Self> {
        let text = toml::to_string(config).context("failed to serialize the session config")?;
        let mut builder = tempfile::Builder::new();
        builder.prefix("gila-session-");
        // The config can hold an API key. Windows keeps its temporary directory
        // per user.
        #[cfg(unix)]
        builder.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700));
        let dir = builder
            .tempdir()
            .context("failed to create the session config directory")?;
        let session = Self { dir };
        std::fs::write(session.path(), text).context("failed to write the session config")?;
        if let Some(cards) = cards.filter(|dir| dir.is_dir()) {
            copy_cards(cards, &session.dir.path().join("models"))
                .with_context(|| format!("failed to copy model cards from {}", cards.display()))?;
        }
        Ok(session)
    }

    /// The file to point `$NEWT_CONFIG` at.
    #[must_use]
    pub fn path(&self) -> PathBuf {
        self.dir.path().join("config.toml")
    }
}

/// Where newt looks for the operator's model cards before gila changes
/// `$NEWT_CONFIG`.
#[must_use]
pub fn operator_cards_dir() -> Option<PathBuf> {
    cards_dir(Config::pinned_config_path(), Config::user_config_dir())
}

fn cards_dir(pinned: Option<PathBuf>, user_dir: Option<PathBuf>) -> Option<PathBuf> {
    pinned
        .and_then(|config| config.parent().map(Path::to_path_buf))
        .or(user_dir)
        .map(|dir| dir.join("models"))
}

/// Copy the files newt reads as cards: `*.toml`, `*.yaml` and `*.yml`.
fn copy_cards(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir(to)?;
    for entry in std::fs::read_dir(from)? {
        let path = entry?.path();
        let is_card = path
            .extension()
            .is_some_and(|ext| ext == "toml" || ext == "yaml" || ext == "yml");
        if let (true, true, Some(name)) = (is_card, path.is_file(), path.file_name()) {
            std::fs::copy(&path, to.join(name))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use newt_core::card_catalog::ModelCardCatalog;

    const CARD: &str = "test-card";

    fn operator_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let models = dir.path().join("models");
        std::fs::create_dir(&models).unwrap();
        std::fs::write(
            models.join(format!("{CARD}.toml")),
            "name = \"test-card\"\nbackend = \"ollama\"\n\n[ollama]\ntag = \"test\"\n",
        )
        .unwrap();
        std::fs::write(models.join("notes.txt"), "not a card").unwrap();
        dir
    }

    fn find_card(config: &Path) -> Result<(), String> {
        ModelCardCatalog::load(Some(&config.parent().unwrap().join("models")))
            .resolve_exact(CARD)
            .map(drop)
            .map_err(|error| error.to_string())
    }

    #[test]
    fn newt_finds_the_operators_cards_beside_the_session_config() {
        let operator = operator_dir();
        let models = operator.path().join("models");

        let without = SessionConfig::write(&Config::default(), None).unwrap();
        let missing = find_card(&without.path()).unwrap_err();
        assert!(missing.contains("no card named"), "control: {missing}");

        let session = SessionConfig::write(&Config::default(), Some(&models)).unwrap();
        find_card(&session.path()).unwrap();
        assert!(!session
            .path()
            .with_file_name("models")
            .join("notes.txt")
            .exists());
        let text = std::fs::read_to_string(session.path()).unwrap();
        toml::from_str::<Config>(&text).expect("newt can read the session config");
    }

    #[test]
    fn a_missing_cards_directory_is_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        SessionConfig::write(&Config::default(), Some(&dir.path().join("models"))).unwrap();
    }

    #[test]
    fn the_session_directory_is_private_and_removed_on_drop() {
        let session = SessionConfig::write(&Config::default(), None).unwrap();
        let dir = session.path().parent().unwrap().to_path_buf();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
        }
        drop(session);
        assert!(!dir.exists());
    }

    #[test]
    fn a_pinned_config_wins_over_the_user_directory() {
        let user = Some(PathBuf::from("/home/op/.newt"));
        assert_eq!(
            cards_dir(Some(PathBuf::from("/work/team.toml")), user.clone()),
            Some(PathBuf::from("/work/models"))
        );
        assert_eq!(
            cards_dir(None, user),
            Some(PathBuf::from("/home/op/.newt/models"))
        );
        assert_eq!(cards_dir(None, None), None);
    }
}
