//! The unified session format of unihistory, its write-once store, and the logic that keeps unified sessions in sync with the native sessions of coding agents.
//!
//! A unified session is a tree of [`Event`]s in compressed segments, described by immutable records and loaded as [`SessionMeta`], with images kept as [`Blobs`]. Everything specific to one agent lives behind the [`Source`] and [`Adapter`] traits, which the `unihistory-adapters` crate implements; [`UniHistory`] imports native sessions through sources and exports unified sessions back through adapters.

#![forbid(unsafe_code)]

mod adapter;
mod agent;
mod cache;
mod hash;
pub mod journal;
mod model;
pub mod project;
pub mod replay;
mod storage;
mod sync;
pub mod time;

pub use self::adapter::{
    Adapter, Cursor, Export, Info, NativeRead, NativeSession, Progress, Source, Stamp,
};
pub use self::agent::{Agent, ParseAgentError};
pub use self::cache::{Index, SessionSummary};
pub use self::model::{
    Assistant, Body, Compaction, Direction, Draft, Event, ForkPoint, Image, Link, NativeRef,
    Origin, Session, SessionMeta, Thinking, ToolCall, ToolResult, User, portable_call_id,
};
pub use self::project::Project;
pub use self::storage::{Blobs, Store};
pub use self::sync::{
    Exported, ImportOutcome, Materialized, Migrated, UniHistory, VerifiedBatch, materialization_cwd,
};
