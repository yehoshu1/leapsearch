//! Filesystem change monitoring.
//!
//! Recursive inotify prototype: one inotify instance per
//! root, a watch table mapping watch descriptors to paths, event decoding,
//! rename-cookie pairing and dirty-set coalescing.

pub mod coalesce;
pub mod event;
pub mod inotify;
pub mod watch_table;
