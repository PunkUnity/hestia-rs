//! Keeps recent log lines in memory so a stream report can include them.
//!
//! [`install`] wraps the platform logger (env_logger, android_logger…): every
//! record still goes there, and records at Info and above, plus Debug from
//! Hestia's own crates (from every crate with [`set_verbose`]), are also
//! kept in a bounded ring buffer. A report takes a [`mark`] when a session
//! starts and collects [`lines_since`] it.
//!
//! Other crates' log lines that repeat from one place in their code (a
//! decoder warning about every frame of a stream, say) are limited: the
//! first few, then one at most every few seconds saying how many were left
//! out, so they can't push everything else out of the buffer. Hestia's own
//! lines, and everything with [`set_verbose`], are never limited.

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::hash::{Hash, Hasher};
use std::io::{self, Write};
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use log::{LevelFilter, Log, Metadata, Record};

use crate::redact::redact_host_names;

/// Lines kept in memory (about 2–3 MB at most).
pub const CAPACITY: usize = 20_000;

#[derive(Debug, Default)]
pub struct LineBuffer {
    lines: VecDeque<String>,
    /// Sequence number of the next line.
    next: u64,
    capacity: usize,
}

impl LineBuffer {
    pub fn new(capacity: usize) -> Self {
        Self {
            lines: VecDeque::new(),
            next: 0,
            capacity: capacity.max(1),
        }
    }

    pub fn push(&mut self, line: String) {
        if self.lines.len() == self.capacity {
            self.lines.pop_front();
        }
        self.lines.push_back(line);
        self.next += 1;
    }

    pub fn mark(&self) -> u64 {
        self.next
    }

    /// Lines pushed since `mark`; if some were already dropped, the first
    /// line says how many.
    pub fn since(&self, mark: u64) -> Vec<String> {
        let first = self.next - self.lines.len() as u64;
        let mut out = Vec::new();
        if mark < first {
            out.push(format!(
                "[… {} earlier lines dropped from the log buffer]",
                first - mark
            ));
        }
        let skip = mark.saturating_sub(first) as usize;
        out.extend(self.lines.iter().skip(skip).cloned());
        out
    }
}

static BUFFER: Mutex<LineBuffer> = Mutex::new(LineBuffer {
    lines: VecDeque::new(),
    next: 0,
    capacity: CAPACITY,
});

fn buffer() -> std::sync::MutexGuard<'static, LineBuffer> {
    BUFFER.lock().unwrap_or_else(|p| p.into_inner())
}

pub fn mark() -> u64 {
    buffer().mark()
}

pub fn lines_since(mark: u64) -> Vec<String> {
    buffer().since(mark)
}

/// Adds a line directly (for code that wants something in the report
/// without going through `log`).
pub fn note(line: impl Into<String>) {
    push_line(line.into());
}

/// This run's log on disk, and the one before it.
pub const CURRENT_LOG: &str = "app-current.log";
pub const PREVIOUS_LOG: &str = "app-previous.log";
/// The file stops growing past this (the in-memory buffer goes on).
const MAX_FILE_BYTES: u64 = 16 << 20;

struct LogFile {
    file: File,
    written: u64,
}

static FILE: Mutex<Option<LogFile>> = Mutex::new(None);

fn push_line(line: String) {
    if let Some(log) = FILE.lock().unwrap_or_else(|p| p.into_inner()).as_mut()
        && log.written < MAX_FILE_BYTES
    {
        let text = if log.written + line.len() as u64 + 1 >= MAX_FILE_BYTES {
            "[log file full; later lines are only in the app]\n".to_owned()
        } else {
            format!("{}\n", redact_host_names(&line))
        };
        if log.file.write_all(text.as_bytes()).is_ok() {
            log.written += text.len() as u64;
        }
    }
    buffer().push(line);
}

/// Mirrors the log into `dir/app-current.log` as it is written, so it
/// survives the app being killed; the previous run's file is kept as
/// `app-previous.log`. Lines logged before this call are written first.
pub fn persist(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let current = dir.join(CURRENT_LOG);
    if current.exists() {
        fs::rename(&current, dir.join(PREVIOUS_LOG))?;
    }
    let mut file = File::create(&current)?;
    let mut written = 0;
    for line in lines_since(0) {
        let line = redact_host_names(&line);
        file.write_all(line.as_bytes())?;
        file.write_all(b"\n")?;
        written += line.len() as u64 + 1;
    }
    *FILE.lock().unwrap_or_else(|p| p.into_inner()) = Some(LogFile { file, written });
    Ok(())
}

/// The previous run's log, if one was kept.
pub fn previous_run(dir: &Path) -> Option<String> {
    fs::read_to_string(dir.join(PREVIOUS_LOG)).ok()
}

static VERBOSE: AtomicBool = AtomicBool::new(false);

/// Keeps Debug lines from every crate (decoders, the UI toolkit, the
/// network stack…), not only Hestia's. Settings → Debug → Verbose log.
pub fn set_verbose(on: bool) {
    VERBOSE.store(on, Ordering::Relaxed);
}

fn captured(meta: &Metadata<'_>) -> bool {
    // Timing logs are enabled by the console's timing filter.
    if meta.target() == hestia_nvhttp::TIMING_LOG_TARGET {
        return false;
    }
    meta.level() <= log::Level::Info
        || (meta.level() <= log::Level::Debug
            && (meta.target().starts_with("hestia") || VERBOSE.load(Ordering::Relaxed)))
}

/// Lines from one place in another crate's code shown before limiting.
const REPEAT_BURST: u64 = 5;
/// After the burst, at most one line from that place per this interval.
const REPEAT_INTERVAL: Duration = Duration::from_secs(10);

#[derive(Default)]
struct RepeatLimit {
    sites: HashMap<u64, Site>,
}

struct Site {
    shown: u64,
    left_out: u64,
    last_shown: Instant,
}

impl RepeatLimit {
    /// Whether a line from `site` is shown at `now`, and if so how many from
    /// it were left out since the last one shown.
    fn admit(&mut self, site: u64, now: Instant) -> Option<u64> {
        let s = self.sites.entry(site).or_insert(Site {
            shown: 0,
            left_out: 0,
            last_shown: now,
        });
        if s.shown < REPEAT_BURST || now.saturating_duration_since(s.last_shown) >= REPEAT_INTERVAL {
            s.shown += 1;
            s.last_shown = now;
            Some(std::mem::take(&mut s.left_out))
        } else {
            s.left_out += 1;
            None
        }
    }
}

static REPEATS: Mutex<Option<RepeatLimit>> = Mutex::new(None);

/// Whether `record` is limited at all: another crate's line, without the
/// verbose log.
fn limited(record: &Record<'_>) -> bool {
    !record.target().starts_with("hestia") && !VERBOSE.load(Ordering::Relaxed)
}

/// `Some(left out)` when `record` is shown.
fn admit(record: &Record<'_>) -> Option<u64> {
    if !limited(record) {
        return Some(0);
    }
    let mut hasher = DefaultHasher::new();
    (record.target(), record.file(), record.line(), record.level()).hash(&mut hasher);
    let mut repeats = REPEATS.lock().unwrap_or_else(|p| p.into_inner());
    repeats
        .get_or_insert_with(RepeatLimit::default)
        .admit(hasher.finish(), Instant::now())
}

struct Tee {
    inner: Box<dyn Log>,
}

impl Log for Tee {
    fn enabled(&self, meta: &Metadata<'_>) -> bool {
        self.inner.enabled(meta) || captured(meta)
    }

    fn log(&self, record: &Record<'_>) {
        let to_inner = self.inner.enabled(record.metadata());
        let to_buffer = captured(record.metadata());
        if !to_inner && !to_buffer {
            return;
        }
        let Some(left_out) = admit(record) else { return };
        let note = if left_out > 0 {
            format!(" [{left_out} more like this left out]")
        } else {
            String::new()
        };
        if to_inner {
            self.inner.log(
                &Record::builder()
                    .args(format_args!("{}{note}", record.args()))
                    .metadata(record.metadata().clone())
                    .module_path(record.module_path())
                    .file(record.file())
                    .line(record.line())
                    .build(),
            );
        }
        if to_buffer {
            let line = format!(
                "{} {:<5} {}: {}{note}",
                crate::report::clock(SystemTime::now()),
                record.level(),
                record.target(),
                record.args()
            );
            push_line(line);
        }
    }

    fn flush(&self) {
        self.inner.flush();
    }
}

/// Installs the capturing logger around `inner`. `inner_level` is the most
/// verbose level `inner` wants (the capture itself needs Debug).
pub fn install(inner: Box<dyn Log>, inner_level: LevelFilter) -> Result<(), log::SetLoggerError> {
    log::set_boxed_logger(Box::new(Tee { inner }))?;
    log::set_max_level(inner_level.max(LevelFilter::Debug));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_buffer_marks_and_drops() {
        let mut b = LineBuffer::new(3);
        b.push("a".into());
        let m = b.mark();
        b.push("b".into());
        b.push("c".into());
        assert_eq!(b.since(m), ["b", "c"]);
        b.push("d".into());
        b.push("e".into());
        // "b" fell out of the buffer.
        assert_eq!(
            b.since(m),
            ["[… 1 earlier lines dropped from the log buffer]", "c", "d", "e"]
        );
        assert!(b.since(b.mark()).is_empty());
    }

    #[test]
    fn repeats_from_one_place_are_limited() {
        let mut limit = RepeatLimit::default();
        let t0 = Instant::now();
        for _ in 0..REPEAT_BURST {
            assert_eq!(limit.admit(1, t0), Some(0));
        }
        // Past the burst: left out, and counted.
        for _ in 0..7 {
            assert_eq!(limit.admit(1, t0 + Duration::from_secs(1)), None);
        }
        // Another place has its own burst.
        assert_eq!(limit.admit(2, t0 + Duration::from_secs(1)), Some(0));
        // One per interval, saying how many were left out.
        assert_eq!(limit.admit(1, t0 + REPEAT_INTERVAL), Some(7));
        assert_eq!(limit.admit(1, t0 + REPEAT_INTERVAL), None);
        assert_eq!(limit.admit(1, t0 + REPEAT_INTERVAL * 2), Some(1));
    }

    /// Tests that switch the global verbose flag take turns.
    static VERBOSE_FLAG: Mutex<()> = Mutex::new(());

    #[test]
    fn own_lines_and_verbose_are_never_limited() {
        let _flag = VERBOSE_FLAG.lock().unwrap_or_else(|p| p.into_inner());
        let record = |target: &'static str| Record::builder().level(log::Level::Warn).target(target).build();
        assert!(!limited(&record("hestia_media::vaapi")));
        assert!(limited(&record("cros_codecs::decoder")));
        set_verbose(true);
        let verbose = limited(&record("cros_codecs::decoder"));
        set_verbose(false);
        assert!(!verbose);
    }

    #[test]
    fn capture_does_not_enable_timing_logs() {
        let timing = Metadata::builder()
            .level(log::Level::Debug)
            .target(hestia_nvhttp::TIMING_LOG_TARGET)
            .build();
        assert!(!captured(&timing));
    }

    #[test]
    fn verbose_keeps_debug_from_every_crate() {
        let _flag = VERBOSE_FLAG.lock().unwrap_or_else(|p| p.into_inner());
        let at = |level, target| Metadata::builder().level(level).target(target).build();
        assert!(captured(&at(log::Level::Debug, "hestia_stream::video")));
        assert!(captured(&at(log::Level::Info, "cros_codecs")));
        assert!(!captured(&at(log::Level::Trace, "hestia_core")));
        set_verbose(true);
        let debug_elsewhere = captured(&at(log::Level::Debug, "cros_codecs"));
        let trace_elsewhere = captured(&at(log::Level::Trace, "cros_codecs"));
        set_verbose(false);
        assert!(debug_elsewhere);
        assert!(!trace_elsewhere);
        assert!(!captured(&at(log::Level::Debug, "cros_codecs")));
    }

    #[test]
    fn persists_and_keeps_the_previous_run() {
        let dir = std::env::temp_dir().join(format!("hestia-logfile-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        crate::redact::note_host_names(["log-test.example.net".to_owned()]);
        note("first run line about log-test.example.net");
        persist(&dir).unwrap();
        note("written live");
        note("log-test.example.net did not answer");
        let current = fs::read_to_string(dir.join(CURRENT_LOG)).unwrap();
        assert!(
            current.contains("first run line") && current.contains("written live"),
            "{current}"
        );
        persist(&dir).unwrap();
        let previous = previous_run(&dir).unwrap();
        assert!(previous.contains("written live"));
        // The next run may not know this host any more.
        assert!(!previous.contains("log-test.example.net"), "{previous}");
        assert!(lines_since(0).iter().any(|line| line.contains("log-test.example.net")));
        *FILE.lock().unwrap() = None;
        let _ = fs::remove_dir_all(&dir);
    }
}
