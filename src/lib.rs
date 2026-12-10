//! jenkins-cli. `main.rs` only starts the runtime; everything else lives here
//! so integration tests can call it.
//!
//! Comments that cite a `src/*.ts` or `tests/*.test.ts` file mean the
//! TypeScript 1.x CLI this crate was ported from; read it at tag `v1.1.1`.

pub mod auth;
pub mod cli;
pub mod commands;
pub mod config;
pub mod context;
pub mod error;
pub mod flows;
pub mod format;
pub mod interrupt;
pub mod jenkins;
pub mod jobs;
pub mod log_filters;
pub mod logger;
pub mod notify;
pub mod output;
pub mod pipeline_logs;
pub mod process;
pub mod prompts;
pub mod secret;
pub mod session;
pub mod targets;
pub mod update;
pub mod util;
