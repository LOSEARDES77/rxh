//! Access log sink: text or JSON lines on stdout, stderr or an appended file.
//! And the other lines of the daemon, written with [`info!`], [`warn!`] and
//! [`error!`], which take the arguments of `println!`.

use std::cell::RefCell;
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rxh_core::config::{Log, LogFormat};
use rxh_core::status::StatusMatcher;
use serde_json::Value;

use crate::tracer;

/// Whether the lines of the daemon are JSON. Process wide, like stdout: the
/// `[log] format` of the running configuration.
static JSON: AtomicBool = AtomicBool::new(false);

/// How much a line of the daemon matters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum LogLevel {
    /// The daemon at work.
    Info,

    /// Something was refused, given up or left out, often because of a client.
    Warn,

    /// Something failed that should work.
    Error,
}

impl LogLevel {
    fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }
}

/// Logs what the daemon does. Text lines go to stdout.
macro_rules! info {
    ($($argument:tt)*) => {
        $crate::log::log_line($crate::log::LogLevel::Info, format_args!($($argument)*))
    };
}

/// Logs what was refused or left out. Text lines go to stderr.
macro_rules! warn {
    ($($argument:tt)*) => {
        $crate::log::log_line($crate::log::LogLevel::Warn, format_args!($($argument)*))
    };
}

/// Logs what failed. Text lines go to stderr.
macro_rules! error {
    ($($argument:tt)*) => {
        $crate::log::log_line($crate::log::LogLevel::Error, format_args!($($argument)*))
    };
}

/// Writes the lines of the daemon in the `[log] format` of `config` from now
/// on. [`crate::Daemon`] does it for every configuration it runs.
pub fn use_log_format(config: &Log) {
    JSON.store(config.format == LogFormat::Json, Ordering::Relaxed);
}

/// Whether [`log_line`] writes JSON.
pub(crate) fn is_json() -> bool {
    JSON.load(Ordering::Relaxed)
}

/// Writes `message` as a line of the daemon, on stdout for
/// [`LogLevel::Info`] and on stderr for the others: as it is, or as a JSON
/// object with `ts`, `level` and `msg` (see [`use_log_format`]).
pub fn log_line(level: LogLevel, message: fmt::Arguments<'_>) {
    if is_json() {
        print(
            level,
            format_args!("{}", json_line(level, None, &message.to_string())),
        );
    } else {
        print(level, message);
    }
}

// The one place that prints, see the lints in `lib.rs`.
#[allow(clippy::print_stdout, clippy::print_stderr)]
fn print(level: LogLevel, line: fmt::Arguments<'_>) {
    match level {
        LogLevel::Info => println!("{line}"),
        LogLevel::Warn | LogLevel::Error => eprintln!("{line}"),
    }
}

/// One JSON object without line breaks: those of `message` are escaped.
fn json_line(level: LogLevel, event: Option<&str>, message: &str) -> String {
    let event = event.map_or_else(String::new, |event| format!("\"event\":\"{event}\","));
    format!(
        "{{\"ts\":\"{}\",\"level\":\"{}\",{event}\"msg\":{}}}",
        now(),
        level.as_str(),
        Value::String(message.to_owned())
    )
}

/// Capacity the line buffer of a thread may keep between lines.
const MAX_KEPT_LINE: usize = 4096;

thread_local! {
    /// Buffer text access lines are built in, so that a line does not
    /// allocate once the buffer has grown.
    static LINE: RefCell<String> = const { RefCell::new(String::new()) };
}

/// Appends formatted text to an access line.
pub(crate) fn push(line: &mut String, arguments: fmt::Arguments<'_>) {
    fmt::Write::write_fmt(line, arguments).expect("writing to a String cannot fail");
}

/// How often the log file is looked for under its name.
const LOOK_INTERVAL: Duration = Duration::from_secs(1);

enum Sink {
    Stdout,
    Stderr,
    File(Mutex<LogFile>),
}

/// A log file, opened again once its name leads to another file, or to none:
/// `logrotate` moved it.
struct LogFile {
    path: PathBuf,
    file: File,
    looked_at: Instant,
}

impl LogFile {
    fn open(path: PathBuf) -> io::Result<Self> {
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        Ok(Self {
            path,
            file,
            looked_at: Instant::now(),
        })
    }

    /// Whether the name still leads to the open file.
    #[cfg(unix)]
    fn is_in_place(&self) -> bool {
        use std::os::unix::fs::MetadataExt;

        let id = |metadata: std::fs::Metadata| (metadata.dev(), metadata.ino());
        match (std::fs::metadata(&self.path), self.file.metadata()) {
            (Ok(named), Ok(open)) => id(named) == id(open),
            _ => false,
        }
    }

    #[cfg(not(unix))]
    fn is_in_place(&self) -> bool {
        true
    }

    fn write_all(&mut self, line: &[u8]) -> io::Result<()> {
        if self.looked_at.elapsed() >= LOOK_INTERVAL {
            self.looked_at = Instant::now();
            // Without its directory or the right to write in it, the lines
            // keep going to the file that was moved.
            if !self.is_in_place()
                && let Ok(file) = Self::open(self.path.clone())
            {
                *self = file;
            }
        }
        self.file.write_all(line)
    }
}

/// Writes access lines according to the `[log]` table.
pub(crate) struct Logger {
    format: LogFormat,
    access: bool,
    status: Vec<StatusMatcher>,
    min_duration: Option<Duration>,
    sample_ratio: f64,
    sink: Sink,
    write_failed: AtomicBool,
}

impl fmt::Debug for Logger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Logger")
            .field("format", &self.format)
            .field("access", &self.access)
            .finish_non_exhaustive()
    }
}

impl Logger {
    /// Opens the output of `config`, creating the file if needed.
    pub(crate) fn new(config: &Log) -> io::Result<Self> {
        let sink = match config.output.as_str() {
            "stdout" => Sink::Stdout,
            "stderr" => Sink::Stderr,
            path => {
                let file = LogFile::open(PathBuf::from(path))
                    .map_err(|err| io::Error::new(err.kind(), format!("log file {path}: {err}")))?;
                Sink::File(Mutex::new(file))
            }
        };
        Ok(Self {
            format: config.format,
            access: config.access,
            status: config.status.clone(),
            min_duration: config.min_duration,
            sample_ratio: config.sample_ratio(),
            sink,
            write_failed: AtomicBool::new(false),
        })
    }

    /// Writes an access line: the one `text` appends to its argument in text
    /// format, `json` in JSON format.
    pub(crate) fn access(&self, text: impl FnOnce(&mut String), json: impl FnOnce() -> Value) {
        match self.format {
            LogFormat::Text => self.access_text(text),
            LogFormat::Json => self.access_json(json),
        }
    }

    /// Writes the access line `text` appends to its argument, in text format
    /// only.
    pub(crate) fn access_text(&self, text: impl FnOnce(&mut String)) {
        if self.access && self.format == LogFormat::Text {
            LINE.with_borrow_mut(|line| {
                line.clear();
                text(line);
                line.push('\n');
                self.write(line);
                // One huge URI must not pin its memory to the thread.
                line.shrink_to(MAX_KEPT_LINE);
            });
        }
    }

    /// Writes an access line in JSON format only.
    pub(crate) fn access_json(&self, json: impl FnOnce() -> Value) {
        if self.access && self.format == LogFormat::Json {
            let mut line = json().to_string();
            line.push('\n');
            self.write(&line);
        }
    }

    /// True when access lines are written at all.
    pub(crate) fn is_enabled(&self) -> bool {
        self.access
    }

    /// True when access lines are written as JSON.
    pub(crate) fn is_json(&self) -> bool {
        self.access && self.format == LogFormat::Json
    }

    /// Writes a line with an `event`, for programs that follow the daemon, in
    /// JSON format only. Text format has the lines of the macros.
    pub(crate) fn event(&self, level: LogLevel, event: &str, message: &str) {
        if self.format == LogFormat::Json {
            let line = json_line(level, Some(event), message);
            print(level, format_args!("{line}"));
        }
    }

    /// True when access lines are written in text format.
    pub(crate) fn is_text(&self) -> bool {
        self.format == LogFormat::Text
    }

    /// Whether the line of a request or connection with this `status` (none
    /// for layer 4) that took `elapsed` is written: always when it matches a
    /// filter, with probability `sample_ratio` otherwise.
    pub(crate) fn keeps(&self, status: Option<u16>, elapsed: Duration) -> bool {
        let matched = status
            .is_some_and(|status| self.status.iter().any(|matcher| matcher.matches(status)))
            || self.min_duration.is_some_and(|min| elapsed >= min);
        matched
            || self.sample_ratio >= 1.0
            || (self.sample_ratio > 0.0
                && (tracer::random() as f64) < self.sample_ratio * 2_f64.powi(64))
    }

    /// Writes `line`, which ends with its newline.
    fn write(&self, line: &str) {
        // A broken log output must not take requests down: report the first
        // failure and keep going.
        let result = match &self.sink {
            Sink::Stdout => io::stdout().lock().write_all(line.as_bytes()),
            Sink::Stderr => io::stderr().lock().write_all(line.as_bytes()),
            Sink::File(file) => file
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .write_all(line.as_bytes()),
        };
        if let Err(err) = result
            && !self.write_failed.swap(true, Ordering::Relaxed)
        {
            error!("Log => writing access log failed: {err}");
        }
    }
}

/// What a layer 4 listener needs to report its connections.
#[derive(Debug, Clone)]
pub(crate) struct ListenerLog {
    /// Name used in operational messages, like `127.0.0.1:80 (web)`.
    pub(crate) log_name: Arc<str>,

    /// Server name or listen address, for metrics and JSON lines.
    pub(crate) server: Arc<str>,

    pub(crate) logger: Arc<Logger>,
}

/// Formats `time` as RFC 3339 in UTC with milliseconds, like
/// `2024-02-29T13:05:09.042Z`.
pub(crate) fn rfc3339(time: SystemTime) -> String {
    let since_epoch = time.duration_since(UNIX_EPOCH).unwrap_or(Duration::ZERO);
    let seconds = since_epoch.as_secs();
    let (days, rest) = (seconds / 86_400, seconds % 86_400);

    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let shifted = days as i64 + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);

    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rest / 3_600,
        rest % 3_600 / 60,
        rest % 60,
        since_epoch.subsec_millis()
    )
}

/// Current time as RFC 3339.
pub(crate) fn now() -> String {
    rfc3339(SystemTime::now())
}

/// Milliseconds with microsecond precision, for `duration_ms`.
pub(crate) fn millis(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1_000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(seconds: u64, millis: u64) -> String {
        rfc3339(UNIX_EPOCH + Duration::from_millis(seconds * 1_000 + millis))
    }

    fn logger(toml: &str) -> Logger {
        let config = rxh_core::config::Config::from_toml(toml).expect("valid");
        Logger::new(&config.log).expect("stdout opens")
    }

    #[test]
    fn json_lines_hold_any_message_in_one_line() {
        let message = "Main => \"a\"\nb\u{1b}[31m \u{f1}";
        for (event, keys) in [(None, 3), (Some("started"), 4)] {
            let line = json_line(LogLevel::Warn, event, message);
            assert!(!line.contains('\n') && !line.contains('\u{1b}'), "{line}");
            let value: Value = serde_json::from_str(&line).expect("JSON");
            assert_eq!(value["msg"], message);
            assert_eq!(value["level"], "warn");
            assert_eq!(value["event"].as_str(), event);
            assert!(value["ts"].is_string());
            assert_eq!(value.as_object().expect("an object").len(), keys);
        }
    }

    #[test]
    fn keeps_lines_matching_a_filter() {
        let logger = logger("[log]\nstatus = [\"5xx\", 404]\nmin_duration = \"1s\"");
        let short = Duration::from_millis(10);
        assert!(logger.keeps(Some(503), short));
        assert!(logger.keeps(Some(404), short));
        assert!(logger.keeps(Some(200), Duration::from_secs(1)));
        assert!(logger.keeps(None, Duration::from_secs(2)));
        assert!(!logger.keeps(Some(200), short));
        assert!(!logger.keeps(Some(400), short));
        assert!(!logger.keeps(None, short));
    }

    #[test]
    fn samples_the_other_lines() {
        let all = logger("");
        assert!(all.keeps(Some(200), Duration::ZERO));
        let none = logger("[log]\nsample_ratio = 0");
        assert!(!none.keeps(Some(200), Duration::ZERO));

        let half = logger("[log]\nsample_ratio = 0.5");
        let kept = (0..10_000)
            .filter(|_| half.keeps(Some(200), Duration::ZERO))
            .count();
        assert!((4_000..6_000).contains(&kept), "kept {kept} of 10000");
    }

    #[test]
    fn formats_known_timestamps() {
        assert_eq!(at(0, 0), "1970-01-01T00:00:00.000Z");
        assert_eq!(at(951_782_400, 0), "2000-02-29T00:00:00.000Z");
        assert_eq!(at(1_700_000_000, 123), "2023-11-14T22:13:20.123Z");
        assert_eq!(at(1_709_211_909, 42), "2024-02-29T13:05:09.042Z");
        assert_eq!(at(4_102_444_799, 999), "2099-12-31T23:59:59.999Z");
    }
}
