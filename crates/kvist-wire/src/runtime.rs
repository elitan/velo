//! The Tokio runtime for servers.

use std::io;

use tokio::runtime::{Builder, Runtime};

/// Threads for other blocking work: what Tokio allows by default.
const OTHER_BLOCKING_THREADS: usize = 512;

/// A runtime on which every connection can wait for a lock at the same time.
///
/// A waiting statement keeps its thread, and Tokio starts another one for the rest of the work. If
/// it may not start any more, nobody reads the `COMMIT` that would end the wait: the server freezes.
/// Threads are only started when they are needed.
pub fn server_runtime(max_connections: usize) -> io::Result<Runtime> {
    // Tokio adds its workers to this, so leave room for them.
    let waiting = max_connections.min(u32::MAX as usize);
    Builder::new_multi_thread()
        .enable_all()
        .max_blocking_threads(waiting + OTHER_BLOCKING_THREADS)
        .build()
}
