//! Durable-write helper for callers that cannot use `unsafe`.

use std::fs::File;
use std::os::fd::AsRawFd;

/// Plain `fsync(2)`, retried on `EINTR`. std's `File::sync_all` is `F_FULLFSYNC` on macOS, a
/// drive-cache flush that costs tens of milliseconds per call.
pub fn fsync(file: &File) -> std::io::Result<()> {
    loop {
        // SAFETY: `file` owns a valid open descriptor for the duration of the call.
        if unsafe { libc::fsync(file.as_raw_fd()) } == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}
