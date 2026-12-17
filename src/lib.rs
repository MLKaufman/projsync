//! projsync: mirror git-ignored project data between a local clone and an
//! HPC clone of the same git repository. Never touches `.git` or tracked files.

pub mod archive;
pub mod config;
pub mod diff;
pub mod git;
pub mod ignore;
pub mod lock;
pub mod manifest;
pub mod oplog;
pub mod partial;
pub mod progress;
pub mod remote;
pub mod scope;
pub mod state;
pub mod status;
pub mod sync;
pub mod trash;
pub mod util;
pub mod verify;
