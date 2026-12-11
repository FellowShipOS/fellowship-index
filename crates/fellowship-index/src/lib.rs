//! The file index behind FellowshipOS's file search (fellowship-desktop's
//! `docs/file-index-plan.md`). One per person, run as that person: it lists
//! their files in an SQLite database and keeps the list current.
//!
//! Two lanes feed one writer. The burst lane takes what inotify reports and
//! goes first; the background lane scans and catches up, at the lowest
//! priority. A search says which folders under it the index doesn't cover,
//! so the caller can look through those itself: search never quietly misses
//! a file.
//!
//! Nothing here writes a file's name, a folder or a search to a log.

pub mod battery;
pub mod config;
pub mod db;
pub mod engine;
pub mod mounts;
mod sys;
pub mod words;

pub use config::Settings;
pub use db::Hit;
pub use engine::{Answer, Index, Phase, Status, Uncovered};
