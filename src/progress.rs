//! Periodic progress lines for long hashing runs.
//!
//! Plain lines (not a `\r`-updated line) because the local and remote sides
//! hash at the same time on one terminal, and remote output arrives over ssh.

use crate::util::human_size;
use std::{
    io::Write,
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

/// Shared counters the workers bump while hashing.
#[derive(Debug, Default)]
pub struct Counter {
    pub bytes: AtomicU64,
    pub files: AtomicU64,
}

impl Counter {
    pub fn add_bytes(&self, n: u64) {
        self.bytes.fetch_add(n, Ordering::Relaxed);
    }
    pub fn file_done(&self) {
        self.files.fetch_add(1, Ordering::Relaxed);
    }
}

/// Run `work`, printing progress to stderr under `label` if it is Some.
pub fn run<R>(
    label: Option<&str>,
    total_bytes: u64,
    total_files: u64,
    work: impl FnOnce(&Counter) -> R,
) -> R {
    match label {
        None => work(&Counter::default()),
        Some(l) => run_with(
            l,
            total_bytes,
            total_files,
            Duration::from_secs(2),
            Duration::from_secs(10),
            std::io::stderr(),
            work,
        ),
    }
}

/// The reporter waits `first` before its first line (so quick runs stay
/// silent), then reports every `every`.
pub fn run_with<R, W: Write + Send>(
    label: &str,
    total_bytes: u64,
    total_files: u64,
    first: Duration,
    every: Duration,
    mut out: W,
    work: impl FnOnce(&Counter) -> R,
) -> R {
    let counter = Counter::default();
    let start = Instant::now();
    let (done_tx, done_rx) = mpsc::channel::<()>();
    std::thread::scope(|s| {
        let counter = &counter;
        let reporter = s.spawn(move || {
            let mut wait = first;
            let mut printed = false;
            // recv_timeout returns Err(Timeout) while work runs, and
            // Err(Disconnected) once the sender is dropped.
            while let Err(mpsc::RecvTimeoutError::Timeout) = done_rx.recv_timeout(wait) {
                let line = status_line(
                    label,
                    counter.bytes.load(Ordering::Relaxed),
                    total_bytes,
                    counter.files.load(Ordering::Relaxed),
                    total_files,
                    start.elapsed(),
                );
                let _ = writeln!(out, "{line}");
                printed = true;
                wait = every;
            }
            if printed {
                let _ = writeln!(
                    out,
                    "{label}: hashed {} file(s), {} in {}",
                    counter.files.load(Ordering::Relaxed),
                    human_size(counter.bytes.load(Ordering::Relaxed)),
                    duration(start.elapsed())
                );
            }
        });
        let result = work(counter);
        drop(done_tx);
        let _ = reporter.join();
        result
    })
}

pub fn status_line(
    label: &str,
    bytes: u64,
    total_bytes: u64,
    files: u64,
    total_files: u64,
    elapsed: Duration,
) -> String {
    let pct = if total_bytes > 0 {
        bytes as f64 * 100.0 / total_bytes as f64
    } else {
        0.0
    };
    let secs = elapsed.as_secs_f64().max(0.001);
    let rate = bytes as f64 / secs;
    let eta = if rate > 0.0 && total_bytes > bytes {
        format!(
            ", ~{} left",
            duration(Duration::from_secs_f64((total_bytes - bytes) as f64 / rate))
        )
    } else {
        String::new()
    };
    format!(
        "{label}: hashing {} / {} ({pct:.0}%), {files} / {total_files} files, {}/s{eta}",
        human_size(bytes),
        human_size(total_bytes),
        human_size(rate as u64),
    )
}

/// `45s`, `3m12s`, `2h05m`.
pub fn duration(d: Duration) -> String {
    let s = d.as_secs();
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m{:02}s", s / 60, s % 60)
    } else {
        format!("{}h{:02}m", s / 3600, s % 3600 / 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(duration(Duration::from_secs(45)), "45s");
        assert_eq!(duration(Duration::from_secs(192)), "3m12s");
        assert_eq!(duration(Duration::from_secs(7500)), "2h05m");
    }

    #[test]
    fn line() {
        let l = status_line("remote", 1 << 30, 4 << 30, 10, 40, Duration::from_secs(10));
        assert_eq!(
            l,
            "remote: hashing 1.0 GiB / 4.0 GiB (25%), 10 / 40 files, 102.4 MiB/s, ~30s left"
        );
    }

    #[test]
    fn quiet_when_fast_reports_when_slow() {
        let mut buf = Vec::new();
        let r = run_with(
            "x",
            10,
            1,
            Duration::from_millis(500),
            Duration::from_millis(500),
            &mut buf,
            |c| {
                c.add_bytes(10);
                7
            },
        );
        assert_eq!(r, 7);
        assert!(buf.is_empty(), "fast work prints nothing");

        let mut buf = Vec::new();
        run_with(
            "local",
            100,
            2,
            Duration::from_millis(10),
            Duration::from_millis(20),
            &mut buf,
            |c| {
                c.add_bytes(50);
                c.file_done();
                std::thread::sleep(Duration::from_millis(80));
            },
        );
        let text = String::from_utf8(buf).unwrap();
        assert!(
            text.starts_with("local: hashing 50 B / 100 B (50%), 1 / 2 files"),
            "{text}"
        );
        assert!(
            text.lines()
                .last()
                .unwrap()
                .starts_with("local: hashed 1 file(s), 50 B in"),
            "{text}"
        );
    }
}
