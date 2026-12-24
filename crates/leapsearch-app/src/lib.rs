//! Application runtime: configuration, engine workers, update coordination,
//! reconciliation, status and local IPC.

pub mod config;
pub mod coordinator;
pub mod instance;
pub mod ipc;
pub mod platform;
pub mod reconcile;
pub mod runtime;
pub mod status;
pub mod system;
pub mod updates;
pub mod userdata;
pub mod workers;
