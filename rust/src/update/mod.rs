//! Self-update: the `update` command, the hourly background check and the
//! minimum-version policy. Ported from `src/update.ts`,
//! `src/commands/update.ts`, `src/github/api-wrapper.ts` and
//! `src/min-version-policy.ts`.
//!
//! Two changes from 1.x (docs/rust-port-plan.md §4, "Update source and
//! integrity"): GitHub is addressed by repo ID instead of name, and a
//! download must match the release's `checksums.txt` before it is installed.

pub mod auto;
pub mod command;
pub mod github;
pub mod install;
pub mod policy;
pub mod state;
pub mod version;
