//! The assistant-command family: named handlers (`handlers`) plus the
//! `gila_*` state modules they operate on, grouped under one directory.
//!
//! Pure file motion from the flat `src/` layout; every historical path
//! (`gilamonster_agent::gila_daily`, `crate::gila_todos`, ...) is preserved
//! by the re-exports in the crate root.

pub mod gila_board;
pub mod gila_commit_msg;
pub mod gila_daily;
pub mod gila_ideas;
pub mod gila_logs;
pub mod gila_meeting;
pub mod gila_projects;
pub mod gila_prompt;
pub mod gila_status;
pub mod gila_todos;
pub mod gila_update;
pub mod gila_version;
pub mod handlers;
