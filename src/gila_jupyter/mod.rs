//! Jupyter notebook execution + server management tool — gila-native port of
//! newt-agent's `newt-tools/src/jupyter.rs` (newt-agent PR #1730).
//!
//! The extension point is a separate binary, not a plugin slot, so the jupyter
//! surface lives HERE in gila's own tree rather than behind a newt rev bump.
//! The whole module is compiled only when the `jupyter` cargo feature is on
//! (the `pub mod gila_jupyter;` declaration in `lib.rs` is feature-gated), so
//! none of the `nbformat` / `reqwest` / `rand` / `argon2` deps reach a default
//! build.
//!
//! ## Server model
//!
//! `start_server` spawns `jupyter notebook` (through Pixi if available) bound
//! to a typed loopback address only, scrubs the child environment of gila's
//! whole control plane (`env_clear` + a minimal allowlist), and redirects both
//! output streams to a private durable log. A startup guard owns the complete
//! process tree until an authenticated readiness probe succeeds and the
//! versioned registry transaction commits. After that commit the server owns
//! its own lifetime across CLI invocations.
//!
//! `stop_server` / `get_server_status` / `list_servers` resolve opaque handles
//! through that durable registry, validate the stored loopback endpoint before
//! every request, and never treat the informational PID as authority. Stop uses
//! authenticated POST `/api/shutdown`, confirms definite listener refusal, and
//! CAS-deletes the exact registered instance. No bare-PID kill, `kill`, or
//! `taskkill` subprocess is used.
//!
//! Each server receives a random instance identity before spawn. Gila forces
//! that identity into an exact private base path and accepts the endpoint only
//! from Jupyter's bounded runtime metadata file; console URLs are diagnostics,
//! never identity evidence. The locked registry supports concurrent starts,
//! compare-and-swap stops, stale-rebind defense, and bounded concurrent list
//! probes across separate CLI processes.
//!
//! ## Pixi Integration
//!
//! When a project has `pixi.toml`, startup invokes the real executable with
//! `pixi run --executable jupyter notebook ...`. It deliberately does not
//! select a named Pixi task, so a project task called `jupyter` cannot replace
//! the executable. Pixi resolves the environment while Gila still scrubs
//! sensitive variables and appends its final controlled server options.

mod cli;
mod notebook;
mod process;
mod registry;
mod serde_compat;
mod server;
#[cfg(windows)]
mod windows;

pub use cli::*;
pub use notebook::*;
pub use process::*;
pub use registry::*;
pub use server::*;
