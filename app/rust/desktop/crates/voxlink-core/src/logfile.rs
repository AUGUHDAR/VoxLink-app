//! 日志落盘与滚动。
//! 对照 logfile.go，写入前统一消敏。

use regex::Regex;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

pub const LOG_ROLL_MAX: usize = 7;
pub const LOG_FILE_THREAD: &str = "VoxLink";
pub const LOG_FILE_LATEST: &str = "latest.log";
pub const LOG_FILE_DEBUG: &str = "debug.log";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Debug,
    Info,
    Warn,
    Error,
}

impl LogLevel {
    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "debug" | "trace" => Self::Debug,
            "warn" | "warning" => Self::Warn,
            "error" | "err" | "fatal" => Self::Error,
            _ => Self::Info,
        }
    }
    pub const fn name(self) -> &'static str {
        match self {
            Self::Debug => "DEBUG",
            Self::Info => "INFO",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
        }
    }
}

pub fn log_file_level_name(level: &str) -> &'static str {
    LogLevel::parse(level).name()
}
pub fn log_file_in_latest(level: &str) -> bool {
    LogLevel::parse(level) != LogLevel::Debug
}

fn pattern(source: &str) -> &'static Regex {
    static IPV4: OnceLock<Regex> = OnceLock::new();
    static HOST_PORT: OnceLock<Regex> = OnceLock::new();
    static ANY_PORT: OnceLock<Regex> = OnceLock::new();
    match source {
        "ipv4" => IPV4.get_or_init(|| Regex::new(r"\b(?:\d{1,3}\.){3}\d{1,3}\b").unwrap()),
        "host_port" => {
            HOST_PORT.get_or_init(|| Regex::new(r"(?:\[?[0-9a-fA-F:]+\]?:\d{1,5})").unwrap())
        }
        _ => ANY_PORT.get_or_init(|| Regex::new(r":\d{2,5}\b").unwrap()),
    }
}

/// 与 app.go 的消敏规则一致。
pub fn sanitize_net_log_message(message: &str) -> String {
    let message = pattern("ipv4").replace_all(message, "*").into_owned();
    let message = pattern("host_port")
        .replace_all(&message, "*:*")
        .into_owned();
    pattern("any_port").replace_all(&message, ":*").into_owned()
}

#[derive(Debug, Clone, Copy)]
pub struct LogTimestamp {
    pub day: u32,
    pub month: u32,
    pub year: i32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
}

impl LogTimestamp {
    pub fn from_system_time(value: SystemTime) -> Self {
        use chrono::{Datelike, Timelike};
        let datetime = chrono::DateTime::<chrono::Local>::from(value);
        Self {
            day: datetime.day(),
            month: datetime.month(),
            year: datetime.year(),
            hour: datetime.hour(),
            minute: datetime.minute(),
            second: datetime.second(),
        }
    }
    fn date_key(self) -> String {
        format!("{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
    fn roll_name(self) -> String {
        format!(
            "{:04}-{:02}-{:02}_{:02}-{:02}-{:02}",
            self.year, self.month, self.day, self.hour, self.minute, self.second
        )
    }
    fn line(self, level: LogLevel, message: &str) -> String {
        format!(
            "[{:02}:{:02}:{:04} {:02}:{:02}:{:02}] [{}/{}]: {}\n",
            self.day,
            self.month,
            self.year,
            self.hour,
            self.minute,
            self.second,
            LOG_FILE_THREAD,
            level.name(),
            message.trim_end_matches(['\r', '\n'])
        )
    }
}

type Clock = dyn Fn() -> SystemTime + Send + Sync;

#[derive(Debug)]
struct State {
    started: bool,
    failed: bool,
    day: String,
}

#[derive(Clone)]
pub struct LogFiles {
    dir: PathBuf,
    truncate_latest: bool,
    clock: Arc<Clock>,
    state: Arc<Mutex<State>>,
}

impl std::fmt::Debug for LogFiles {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LogFiles")
            .field("dir", &self.dir)
            .field("truncate_latest", &self.truncate_latest)
            .finish()
    }
}

impl LogFiles {
    pub fn new(dir: impl Into<PathBuf>, truncate_latest: bool) -> Self {
        Self::with_clock(dir, truncate_latest, SystemTime::now)
    }
    pub fn with_clock(
        dir: impl Into<PathBuf>,
        truncate_latest: bool,
        clock: impl Fn() -> SystemTime + Send + Sync + 'static,
    ) -> Self {
        Self {
            dir: dir.into(),
            truncate_latest,
            clock: Arc::new(clock),
            state: Arc::new(Mutex::new(State {
                started: false,
                failed: false,
                day: String::new(),
            })),
        }
    }
    pub fn dir(&self) -> &Path {
        &self.dir
    }
    pub fn truncate_latest(&self) -> bool {
        self.truncate_latest
    }

    pub fn write(&self, level: impl AsRef<str>, message: impl AsRef<str>) {
        if self.dir.as_os_str().is_empty() {
            return;
        }
        let level = LogLevel::parse(level.as_ref());
        let message = sanitize_net_log_message(message.as_ref());
        let timestamp = LogTimestamp::from_system_time((self.clock)());
        let line = timestamp.line(level, &message);
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        if state.failed {
            return;
        }
        if !state.started {
            if self.prepare(&mut state, timestamp).is_err() {
                state.failed = true;
                return;
            }
        } else if timestamp.date_key() != state.day {
            state.day = timestamp.date_key();
            self.roll(timestamp);
        }
        append(&self.dir.join(LOG_FILE_DEBUG), line.as_bytes());
        if level != LogLevel::Debug {
            append(&self.dir.join(LOG_FILE_LATEST), line.as_bytes());
        }
    }

    fn prepare(&self, state: &mut State, now: LogTimestamp) -> io::Result<()> {
        fs::create_dir_all(&self.dir)?;
        state.started = true;
        state.day = now.date_key();
        let _ = roll_file(&self.dir, LOG_FILE_DEBUG, "debug", now);
        if self.truncate_latest {
            File::create(self.dir.join(LOG_FILE_LATEST))?;
        } else {
            let _ = roll_file(&self.dir, LOG_FILE_LATEST, "latest", now);
        }
        Ok(())
    }
    fn roll(&self, now: LogTimestamp) {
        if !self.truncate_latest {
            let _ = roll_file(&self.dir, LOG_FILE_LATEST, "latest", now);
        }
        let _ = roll_file(&self.dir, LOG_FILE_DEBUG, "debug", now);
    }
}

fn append(path: &Path, bytes: &[u8]) {
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = file.write_all(bytes);
    }
}

fn roll_file(dir: &Path, name: &str, prefix: &str, now: LogTimestamp) -> io::Result<()> {
    let current = dir.join(name);
    let metadata = match fs::metadata(&current) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let modified =
        LogTimestamp::from_system_time(metadata.modified().unwrap_or_else(|_| SystemTime::now()));
    if modified.date_key() == now.date_key() {
        return Ok(());
    }
    fs::rename(
        current,
        dir.join(format!("{prefix}-{}.log", modified.roll_name())),
    )?;
    prune(dir, prefix);
    Ok(())
}

fn prune(dir: &Path, prefix: &str) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let prefix = format!("{prefix}-");
    let mut history = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .filter_map(|entry| {
            let modified = entry.metadata().ok()?.modified().ok()?;
            Some((modified, entry.path(), entry.file_name()))
        })
        .collect::<Vec<_>>();
    if history.len() <= LOG_ROLL_MAX {
        return;
    }
    history.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.2.cmp(&b.2))
            .then_with(|| a.1.cmp(&b.1))
    });
    for (_, path, _) in history.iter().take(history.len() - LOG_ROLL_MAX) {
        let _ = fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    struct Temp(PathBuf);
    impl Temp {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("voxlink-log-{}", uuid::Uuid::new_v4()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn time(year: i32, month: u32, day: u32, hour: u32, minute: u32, second: u32) -> SystemTime {
        use chrono::{Local, TimeZone};
        Local
            .with_ymd_and_hms(year, month, day, hour, minute, second)
            .unwrap()
            .into()
    }
    fn count(dir: &Path, prefix: &str) -> usize {
        fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(&format!("{prefix}-"))
            })
            .count()
    }
    fn latest(dir: &Path) -> String {
        fs::read_to_string(dir.join(LOG_FILE_LATEST)).unwrap()
    }
    fn debug(dir: &Path) -> String {
        fs::read_to_string(dir.join(LOG_FILE_DEBUG)).unwrap()
    }

    #[test]
    fn levels_format_and_sanitization_match_go() {
        let dir = Temp::new();
        let files = LogFiles::with_clock(&dir.0, true, || time(2026, 10, 10, 12, 30, 45));
        files.write("info", "mapped=203.0.113.9:46012\n");
        files.write("trace", "candidate=192.168.1.5:25565\r\n");
        files.write("warning", "relay timeout");
        files.write("fatal", "TURN failed");
        let latest = latest(&dir.0);
        assert!(latest.starts_with("[10:10:2026 12:30:45] [VoxLink/INFO]: mapped=*:*\n"));
        assert!(!latest.contains("candidate"));
        assert!(!latest.contains("203.0.113.9"));
        assert!(debug(&dir.0).contains("candidate=*:*"));
        assert!(!debug(&dir.0).contains("192.168.1.5"));
        for (input, expected) in [
            ("trace", "DEBUG"),
            (" WaRn ", "WARN"),
            ("err", "ERROR"),
            ("other", "INFO"),
        ] {
            assert_eq!(log_file_level_name(input), expected);
        }
        for (input, expected) in [
            ("plain 中文状态消息", "plain 中文状态消息"),
            (
                "dial tcp 192.168.1.5:25565: timeout",
                "dial tcp *:*: timeout",
            ),
            ("bind 0.0.0.0:8080 ok", "bind *:* ok"),
            ("host 8.8.8.8 unreachable", "host * unreachable"),
            ("local 127.0.0.1:5354 fine", "local *:* fine"),
            ("ws://example.com/ws", "ws://example.com/ws"),
        ] {
            assert_eq!(sanitize_net_log_message(input), expected);
        }
    }

    #[test]
    fn ui_truncates_and_cli_appends() {
        let dir = Temp::new();
        let now = SystemTime::now();
        let first = LogFiles::with_clock(&dir.0, true, move || now);
        first.write("info", "上一场");
        let second = LogFiles::with_clock(&dir.0, true, move || now);
        second.write("info", "这一场");
        assert!(!latest(&dir.0).contains("上一场"));
        assert!(debug(&dir.0).contains("上一场"));
        let cli = LogFiles::with_clock(&dir.0, false, move || now);
        cli.write("info", "CLI");
        assert!(latest(&dir.0).contains("这一场"));
        assert!(latest(&dir.0).contains("CLI"));
    }

    #[test]
    fn day_roll_and_seven_history() {
        for truncate in [false, true] {
            let dir = Temp::new();
            let now = SystemTime::now();
            let yesterday = SystemTime::now() - Duration::from_secs(86_400);
            for name in [LOG_FILE_LATEST, LOG_FILE_DEBUG] {
                let path = dir.0.join(name);
                fs::write(&path, "昨天\n").unwrap();
                File::options()
                    .write(true)
                    .open(path)
                    .unwrap()
                    .set_times(fs::FileTimes::new().set_modified(yesterday))
                    .unwrap();
            }
            let files = LogFiles::with_clock(&dir.0, truncate, move || now);
            files.write("info", "今天");
            assert_eq!(count(&dir.0, "debug"), 1);
            assert_eq!(count(&dir.0, "latest"), usize::from(!truncate));
            assert!(latest(&dir.0).contains("今天"));
            if truncate {
                assert!(!latest(&dir.0).contains("昨天"));
            } else {
                assert!(latest(&dir.0).contains("今天"));
                assert_eq!(count(&dir.0, "latest"), 1);
            }
        }
        let dir = Temp::new();
        for index in 0..9 {
            let path = dir.0.join(format!("debug-day{index}.log"));
            fs::write(&path, "old").unwrap();
            File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_times(
                    fs::FileTimes::new().set_modified(
                        SystemTime::now() - Duration::from_secs((20 + index) * 86_400),
                    ),
                )
                .unwrap();
        }
        let now = SystemTime::now();
        let files = LogFiles::with_clock(&dir.0, false, move || now);
        fs::write(dir.0.join(LOG_FILE_DEBUG), "昨天\n").unwrap();
        File::options()
            .write(true)
            .open(dir.0.join(LOG_FILE_DEBUG))
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(now - Duration::from_secs(86_400)))
            .unwrap();
        files.write("info", "今天");
        assert_eq!(count(&dir.0, "debug"), LOG_ROLL_MAX);
    }

    #[test]
    fn clock_roll_and_open_failure_are_safe() {
        let dir = Temp::new();
        let day = Arc::new(std::sync::atomic::AtomicI64::new(1));
        let clock_day = day.clone();
        let files = LogFiles::with_clock(&dir.0, false, move || {
            time(
                2026,
                10,
                clock_day.load(std::sync::atomic::Ordering::SeqCst) as u32,
                12,
                0,
                0,
            )
        });
        files.write("info", "one");
        day.store(2, std::sync::atomic::Ordering::SeqCst);
        files.write("info", "two");
        assert!(!latest(&dir.0).contains("one"));
        assert!(latest(&dir.0).contains("two"));
        let blocker = dir.0.join("blocker");
        fs::write(&blocker, "not a dir").unwrap();
        let files = LogFiles::new(blocker.join("logs"), true);
        files.write("info", "safe");
        files.write("info", "safe again");
        assert!(!blocker.join("logs").exists());
    }

    #[test]
    fn concurrent_writes_are_complete() {
        let dir = Temp::new();
        let files = LogFiles::new(&dir.0, true);
        let threads = (0..8)
            .map(|thread| {
                let files = files.clone();
                std::thread::spawn(move || {
                    for line in 0..50 {
                        files.write("info", format!("thread={thread} line={line}"));
                    }
                })
            })
            .collect::<Vec<_>>();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(latest(&dir.0).lines().count(), 400);
        assert_eq!(debug(&dir.0).lines().count(), 400);
    }
}
