//! Storage layer for ms
//!
//! Implements dual persistence: `SQLite` for queries, Git for audit/versioning.

pub mod conn;
pub mod git;
pub mod migrations;
pub(crate) mod release_source;
pub mod sqlite;
pub mod sqlite_compat;
pub mod tombstone;
pub mod tx;

pub use conn::{Connection, ConnectionExt};
pub use git::GitArchive;
pub use sqlite::{Database, SkillOriginRecord, SkillRecord};
pub use tombstone::{PurgeResult, RestoreResult, TombstoneManager, TombstoneRecord};
pub use tx::{GlobalLock, RecoveryReport, TxManager, TxPhase, TxRecord};
