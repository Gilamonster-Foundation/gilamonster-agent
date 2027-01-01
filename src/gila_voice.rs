//! `gila voice`: speak, listen and list audio devices.
//!
//! Compiled only with the `voice` feature. Everything runs on this machine
//! through the agent-voice crate: Piper speaks, Whisper transcribes and Silero
//! finds the end of an utterance. The microphone opens only for `listen`.
//!
//! Each command builds only the parts it uses, so `devices` works before any
//! model is installed.

use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use agent_voice::{
    AudioDevice, AudioIO, AudioIOService, ListenResult, Stt, TranscribeService, Tts, TtsService,
    VadService, VoiceSettings,
};
use anyhow::{bail, Context, Result};

/// The longest recording `listen --duration` accepts, in seconds.
const MAX_LISTEN_SECONDS: u64 = 300;

/// How to install the models `say` and `listen` need.
const MODELS_HELP: &str = "https://github.com/Gilamonster-Foundation/agent-voice#models";

/// `gila voice` subcommands.
#[derive(clap::Subcommand, Debug, PartialEq, Eq)]
pub enum VoiceCmd {
    /// Speak text through the default output device.
    Say {
        /// The text to speak. Without it, reads standard input.
        text: Option<String>,
    },
    /// Record from the microphone and print what was said.
    Listen {
        /// Record for this many seconds instead of stopping at silence.
        #[arg(long, value_name = "SECONDS", value_parser = clap::value_parser!(u64).range(1..=MAX_LISTEN_SECONDS))]
        duration: Option<u64>,
    },
    /// List audio input and output devices.
    Devices,
}

/// `voice.toml` under `GILA_HOME`, or under `~/.gila` when that is unset.
fn settings_path(gila_home: Option<OsString>, home: Option<PathBuf>) -> Result<PathBuf> {
    let root = match gila_home {
        Some(value) if value.is_empty() => bail!("GILA_HOME must not be empty"),
        Some(value) => PathBuf::from(value),
        None => home
            .context("failed to determine the home directory for voice.toml")?
            .join(".gila"),
    };
    Ok(root.join("voice.toml"))
}

/// A missing file means defaults. A file that doesn't parse is an error, so a
/// mistake in it is never silently ignored.
fn load_settings(path: &Path) -> Result<VoiceSettings> {
    match std::fs::read_to_string(path) {
        Ok(text) => toml::from_str(&text).with_context(|| format!("parsing {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(VoiceSettings::default()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Run one `gila voice` command.
pub async fn run(cmd: VoiceCmd) -> Result<()> {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    let settings = load_settings(&settings_path(std::env::var_os("GILA_HOME"), home)?)?;
    let audio = AudioIOService::new(settings.audio).context("opening the audio system")?;
    match cmd {
        VoiceCmd::Say { text } => {
            let text = match text {
                Some(text) => text,
                None => std::io::read_to_string(std::io::stdin())?,
            };
            if text.trim().is_empty() {
                bail!("nothing to say: the text is empty");
            }
            let tts = TtsService::new(settings.tts).context("loading the Piper voice")?;
            let said = tts.speak(&text, &audio).await;
            if !said.success {
                bail!(
                    "speech failed: {}\nIf the voice is missing, install it: {MODELS_HELP}",
                    reason(said.message)
                );
            }
            Ok(())
        }
        VoiceCmd::Listen { duration } => {
            // Load the models first, so a missing one is reported before the
            // microphone opens.
            let stt = TranscribeService::new(settings.stt).context("loading Whisper")?;
            let vad = VadService::new(settings.vad).context("loading voice detection")?;
            eprintln!("{}", crate::speech::LISTENING);
            let recorded = match duration {
                Some(seconds) => {
                    audio
                        .record(Duration::from_secs(seconds).as_secs_f32())
                        .await
                }
                None => audio.record_until_silence(&vad).await,
            };
            let heard = stt.transcribe(recorded.context("recording failed")?).await;
            writeln!(std::io::stdout(), "{}", transcript(heard)?)?;
            Ok(())
        }
        VoiceCmd::Devices => {
            let listing = audio.list_devices().await;
            if !listing.success {
                bail!("listing audio devices failed: {}", reason(listing.message));
            }
            write!(std::io::stdout(), "{}", render_devices(&listing.devices))?;
            Ok(())
        }
    }
}

fn reason(message: Option<String>) -> String {
    message.unwrap_or_else(|| "no reason given".to_string())
}

fn transcript(heard: ListenResult) -> Result<String> {
    if !heard.success {
        bail!("transcription failed: {}", reason(heard.message));
    }
    Ok(heard.transcript.trim().to_string())
}

fn render_devices(devices: &[AudioDevice]) -> String {
    let mut out = String::new();
    let inputs: Vec<_> = devices
        .iter()
        .filter(|d| d.supports_input())
        .map(|d| (d, d.max_input_channels))
        .collect();
    let outputs: Vec<_> = devices
        .iter()
        .filter(|d| d.supports_output())
        .map(|d| (d, d.max_output_channels))
        .collect();
    for (title, side) in [("Input devices:", inputs), ("Output devices:", outputs)] {
        out.push_str(title);
        out.push('\n');
        if side.is_empty() {
            out.push_str("  none\n");
        }
        for (device, channels) in side {
            out.push_str(&format!(
                "  {:>3}  {} ({channels} ch)\n",
                device.index, device.name
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Harness {
        #[command(subcommand)]
        cmd: VoiceCmd,
    }

    fn parse(args: &[&str]) -> Result<VoiceCmd, clap::Error> {
        Harness::try_parse_from(std::iter::once("voice").chain(args.iter().copied())).map(|h| h.cmd)
    }

    fn device(name: &str, inputs: u32, outputs: u32) -> AudioDevice {
        AudioDevice {
            index: 3,
            name: name.to_string(),
            max_input_channels: inputs,
            max_output_channels: outputs,
            default_samplerate: 48_000.0,
            hostapi: "test".to_string(),
        }
    }

    #[test]
    fn listen_accepts_only_a_bounded_duration() {
        assert_eq!(
            parse(&["listen"]).unwrap(),
            VoiceCmd::Listen { duration: None }
        );
        assert_eq!(
            parse(&["listen", "--duration", "5"]).unwrap(),
            VoiceCmd::Listen { duration: Some(5) }
        );
        for refused in ["0", "301", "-1", "soon"] {
            assert!(
                parse(&["listen", "--duration", refused]).is_err(),
                "{refused}"
            );
        }
    }

    #[test]
    fn settings_follow_gila_home_and_refuse_an_empty_one() {
        let home = Some(PathBuf::from("home"));
        assert_eq!(
            settings_path(Some("elsewhere".into()), home.clone()).unwrap(),
            Path::new("elsewhere").join("voice.toml")
        );
        assert_eq!(
            settings_path(None, home.clone()).unwrap(),
            Path::new("home").join(".gila").join("voice.toml")
        );
        assert!(settings_path(Some("".into()), home).is_err());
        assert!(settings_path(None, None).is_err());
    }

    #[test]
    fn a_missing_file_gives_defaults_and_a_broken_one_names_itself() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("voice.toml");
        let defaults = load_settings(&path).unwrap();
        assert_eq!(
            defaults.stt.model_size,
            VoiceSettings::default().stt.model_size
        );

        std::fs::write(&path, "[stt]\nmodel_size = \"small\"\n").unwrap();
        let partial = load_settings(&path).unwrap();
        assert_eq!(partial.stt.model_size, "small");
        assert_eq!(partial.tts.voice, VoiceSettings::default().tts.voice);

        std::fs::write(&path, "[stt\n").unwrap();
        let error = load_settings(&path).unwrap_err();
        assert!(error.to_string().contains("voice.toml"), "{error:#}");
    }

    #[test]
    fn devices_are_listed_by_what_they_support() {
        let listed = render_devices(&[device("Mic", 1, 0), device("Headset", 1, 2)]);
        assert_eq!(
            listed,
            "Input devices:\n    3  Mic (1 ch)\n    3  Headset (1 ch)\n\
             Output devices:\n    3  Headset (2 ch)\n"
        );
        assert_eq!(
            render_devices(&[]),
            "Input devices:\n  none\nOutput devices:\n  none\n"
        );
    }

    #[test]
    fn a_failed_transcription_is_an_error_with_its_reason() {
        let text = transcript(ListenResult::ok(" hello \n".to_string(), 1.0)).unwrap();
        assert_eq!(text, "hello");
        let error = transcript(ListenResult::err("no model".to_string(), 0.0)).unwrap_err();
        assert!(error.to_string().contains("no model"), "{error:#}");
    }
}
