//! Warptail Media worker: the conversion helper for a Warptail Media server.
//!
//! - [`worker_core`]: builds the ffmpeg runs for a job, takes jobs from the server and sends
//!   the results back. Uses only std and serde_json, so any program can embed a worker with
//!   its own [`worker_core::Net`].
//! - [`worker_cmd`]: the `warptail-media-worker` command line program.

pub mod worker_cmd;
pub mod worker_core;
