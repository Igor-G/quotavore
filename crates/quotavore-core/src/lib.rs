//! quotavore core: parsing Claude Code's local data, cost model, storage.
//!
//! Design rule: be tolerant. Claude Code's transcript format is internal and
//! changes between versions, so every field is optional and an unparseable
//! line is skipped, never fatal.

pub mod actions;
pub mod brand;
pub mod advise;
pub mod calib;
pub mod code;
pub mod coldtrim;
pub mod config;
pub mod dash;
pub mod filter;
pub mod guard;
pub mod keep;
pub mod doctor;
pub mod connect;
pub mod enroll;
pub mod db;
pub mod ingest;
pub mod limits;
pub mod meter;
pub mod net;
pub mod offers;
pub mod paths;
pub mod prefs;
pub mod pricing;
pub mod relay;
pub mod rename;
pub mod route;
pub mod service;
pub mod smarttrim;
pub mod storage;
pub mod taskmodel;
pub mod subagents;
pub mod summary;
pub mod sync;
pub mod tips;
pub mod track;
pub mod transcript;
pub mod trim;
pub mod update;
pub mod wire;

pub use rusqlite;
