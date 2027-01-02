<p align="center">
  <img src="docs/logos/gilly-256.png" alt="Gilly, the Gilamonster mascot" width="256" height="256">
</p>

# gilamonster-agent

> Experimental Rust agent cockpit built on [newt-agent](https://github.com/Gilamonster-Foundation/newt-agent).

`gila` embeds pinned Newt crates; it is not a Newt plugin. It adds a
human-owned PTY, read-only observation, capability packages, confined helper
agents, sessions shared between machines, monitoring displays the model can
write, and optional speech. Every `gila` surface runs with the operator's
own host filesystem, network, and command authority on the native shell.
There is no OCAP mode: Gila trades confinement for pragmatism; Newt remains
the confined airframe. See the
[authority policy](docs/decisions/ambient_native_shell_default.md).

## Install

Builds require Rust 1.98+ and Python 3. The Unix recipe also requires
[`just`](https://github.com/casey/just).

```bash
git clone https://github.com/Gilamonster-Foundation/gilamonster-agent
cd gilamonster-agent
PYO3_PYTHON="$(command -v python3)" just install "$HOME/.local/bin"
export PATH="$HOME/.local/bin:$PATH"
gila --help
```

On Windows, set `PYO3_PYTHON` to `python.exe` and run `cargo install --path .`.

### Prebuilt binaries

Each release on the [Releases page](https://github.com/Gilamonster-Foundation/gilamonster-agent/releases)
carries `gila` and `gila-headless` for Linux x86_64 (tar.gz, .deb, .rpm),
macOS arm64 (tar.gz, Homebrew formula `gila.rb`) and Windows x86_64 (zip,
Chocolatey `.nupkg`). These are **bridge-less** builds: the in-process Python
bridge cannot be prebuilt portably, so the Python-backed command groups
delegate to a `gila` from the Python gilabot package if one is on PATH. Build
from source with `just install` for the in-process bridge.

### Long sessions

gila shortens a long session with a small model on your machine's CPU, so the
session's own model isn't interrupted. Get it once (about 500 MB):

```bash
newt models pull
```

Without it gila uses the session's model and says so.

### Speech

`gila voice` speaks text, transcribes the microphone and lists audio devices.
Everything runs on your machine. It is an optional part of a source build:

```bash
CARGO_TARGET_DIR="$PWD/target" cargo install --path . --features voice
gila voice devices
gila voice say "The build passed."
gila voice listen
```

The build needs CMake and a C++ compiler, and on Linux the ALSA headers
(`libasound2-dev`). The target directory must be named `target`. `say` and
`listen` need the [agent-voice models](https://github.com/Gilamonster-Foundation/agent-voice#models).
Settings are in `~/.gila/voice.toml`.

In the chat panes of `gila cowork` and `gila cockpit`:

| Key | What it does |
|---|---|
| F8 | Listens until you stop talking, then adds what it heard to your draft. Enter sends it. F8 again cancels. |
| F10 | Turns spoken replies on or off. They start off. |
| Esc | Stops listening or speaking. |

The microphone opens only when you press F8. `gila code` doesn't have these keys yet.

## Use

```bash
gila                       # ambient coder in the current directory
gila code ./project        # ambient coder in a project
gila cowork ./project      # agent chat above a PTY shell
gila follow session.log    # read-only shell observer
gila cap --help            # optional capability packages
gila cockpit               # multiplexer preview
gila matrix                # your helper agents, live
gila monitor               # this machine at a glance
gila dock list             # devices that may join your sessions
```

See `gila --help` for all commands.

### The model's `bash`

Release packages carry [Brush](https://github.com/reubeno/brush) as `bash`, so
the model has the same shell on Windows, macOS and Linux, even where Bash isn't
installed. `gila code` and `gila hotseat` put it first on the `PATH` of the
commands they run. Inside it, common commands such as `ls`, `grep` and `sort`
are carried too. Your own shell and system Bash stay as they are.

- Brush isn't fully compatible with GNU Bash. Set `GILA_BASH=system` to use the
  `bash` you already have.
- On macOS and Linux, a script starting with `#!/bin/bash` still runs in the
  system Bash.
- A build from source has no carried `bash` and uses yours.

## Develop

```bash
cargo build
just check                 # format, clippy, tests
just cov-ci                # coverage gate
just install-hooks
```

For local Newt changes, run `just overlay-on`, edit the generated
`.cargo/config.toml`, then run `just overlay-off` to restore the pinned build.

## Documents

| Document | Covers |
|---|---|
| [ROADMAP.md](ROADMAP.md) | Release line, milestones, links to the cockpit/authority design docs |
| [CHANGELOG.md](CHANGELOG.md) | What shipped in each version |
| [docs/decisions/ambient_native_shell_default.md](docs/decisions/ambient_native_shell_default.md) | The ambient-authority policy summarized above |
| [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) | How the hybrid Rust/Python command dispatch works |
| [docs/COMMANDS.md](docs/COMMANDS.md) | Per-command routing: Rust-native, in-process Python, or shell-delegate |
| [docs/HELPERS.md](docs/HELPERS.md) | Helper agents and what confines them |
| [docs/SHARING.md](docs/SHARING.md) | Share a `gila code` session, join one, or watch several machines |
| [docs/DISPLAYS.md](docs/DISPLAYS.md) | `gila monitor` and the display file format |
| [docs/HELPERS.md](docs/HELPERS.md) | Confined newt agents that `gila code` can hand tasks to |
| [docs/MIGRATION.md](docs/MIGRATION.md) | Switching a Python gilabot daily driver to `gila` |
| [docs/BENCHMARKS.md](docs/BENCHMARKS.md) | Python gilabot vs Rust `gila` startup speed |
| [docs/terminal-bench.md](docs/terminal-bench.md) | Newt's Terminal-Bench scoreboard (gila has no published result yet) |

## License

[Apache-2.0](LICENSE).
