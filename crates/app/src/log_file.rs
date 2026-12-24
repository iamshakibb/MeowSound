//! Logging to stdout and to `~/Library/Logs/MeowSound`, because macOS discards the output of an
//! app opened from Finder.

use std::env;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::OpenOptionsExt as _;
use std::panic;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use tracing::level_filters::LevelFilter;
use tracing_subscriber::filter::Targets;
use tracing_subscriber::fmt::writer::OptionalWriter;
use tracing_subscriber::fmt::{self, MakeWriter};
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;

/// A full log becomes the previous log, so the two together stay near twice this size.
const MAX_LOG_BYTES: u64 = 1024 * 1024;

pub fn init_logging() {
    let filter = env::var("RUST_LOG")
        .ok()
        .and_then(|directives| directives.parse().ok())
        .unwrap_or_else(|| Targets::new().with_default(LevelFilter::INFO));
    let log_file = env::home_dir().map(|home| LogFile::new(&home.join("Library/Logs/MeowSound")));
    tracing_subscriber::registry()
        .with(filter)
        .with(fmt::layer())
        .with(log_file.map(|file| fmt::layer().with_ansi(false).with_writer(file)))
        .init();
    let default_hook = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        tracing::error!("{info}");
        default_hook(info);
    }));
}

/// Opens the log again for each event, so a second launch or the user can move or delete the
/// files at any time.
#[derive(Debug)]
struct LogFile {
    current: PathBuf,
    previous: PathBuf,
    /// Keeps two threads from both rotating a full log, which would drop the previous one.
    rotation: Mutex<()>,
}

impl LogFile {
    fn new(dir: &Path) -> Self {
        Self {
            current: dir.join("MeowSound.log"),
            previous: dir.join("MeowSound.previous.log"),
            rotation: Mutex::new(()),
        }
    }

    fn open(&self) -> io::Result<File> {
        let _rotating = self.rotation.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(dir) = self.current.parent() {
            fs::create_dir_all(dir)?;
        }
        if fs::metadata(&self.current).is_ok_and(|m| m.len() >= MAX_LOG_BYTES)
            && fs::rename(&self.current, &self.previous).is_err()
        {
            fs::remove_file(&self.current)?;
        }
        OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&self.current)
    }
}

impl<'a> MakeWriter<'a> for LogFile {
    type Writer = OptionalWriter<File>;

    /// Drops the event when the file cannot be opened; stdout still gets it.
    fn make_writer(&'a self) -> Self::Writer {
        self.open()
            .map_or_else(|_| OptionalWriter::none(), OptionalWriter::some)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::*;

    struct ScratchDir(PathBuf);

    impl ScratchDir {
        fn new(label: &str) -> Self {
            let dir = env::temp_dir().join(format!("meowsound-{label}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            Self(dir)
        }
    }

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write(log: &LogFile, text: &[u8]) {
        log.make_writer().write_all(text).unwrap();
    }

    #[test]
    fn log_keeps_earlier_lines_and_stays_bounded_when_full() {
        let dir = ScratchDir::new("log-rotation");
        let log = LogFile::new(&dir.0.join("not/created/yet"));
        write(&log, b"first\n");
        write(&log, b"second\n");
        assert_eq!(fs::read(&log.current).unwrap(), b"first\nsecond\n");
        assert!(!log.previous.exists());

        for _ in 0..3 {
            write(&log, &vec![b'x'; MAX_LOG_BYTES as usize]);
        }
        write(&log, b"newest\n");
        assert_eq!(fs::read(&log.current).unwrap(), b"newest\n");
        assert_eq!(fs::read(&log.previous).unwrap().len(), 1024 * 1024);
        assert_eq!(
            fs::read_dir(log.current.parent().unwrap()).unwrap().count(),
            2
        );
    }

    #[test]
    fn full_log_starts_again_when_it_cannot_become_the_previous_log() {
        let dir = ScratchDir::new("log-stuck");
        let log = LogFile::new(&dir.0);
        fs::create_dir_all(log.previous.join("in the way")).unwrap();
        write(&log, &vec![b'x'; MAX_LOG_BYTES as usize]);
        write(&log, b"newest\n");
        assert_eq!(fs::read(&log.current).unwrap(), b"newest\n");
    }

    #[test]
    fn unwritable_log_drops_events_and_recovers_after_deletion() {
        let dir = ScratchDir::new("log-unwritable");
        fs::write(&dir.0, b"a file where the folder should be").unwrap();
        let log = LogFile::new(&dir.0);
        write(&log, b"dropped\n");

        fs::remove_file(&dir.0).unwrap();
        write(&log, b"kept\n");
        fs::remove_dir_all(&dir.0).unwrap();
        write(&log, b"after the user deleted the folder\n");
        assert_eq!(
            fs::read(&log.current).unwrap(),
            b"after the user deleted the folder\n"
        );
    }
}
