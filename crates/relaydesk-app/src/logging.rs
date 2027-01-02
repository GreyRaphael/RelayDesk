//! Daily rotating file logger with fixed-day retention (zero extra dependencies).

use anyhow::{Context, Result};
use clap::ValueEnum;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
#[cfg(not(target_os = "windows"))]
use std::time::{SystemTime, UNIX_EPOCH};
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::prelude::*;
use tracing_subscriber::{EnvFilter, Registry, fmt, reload};

pub const LOG_RETENTION_DAYS: usize = 7;
pub const LOG_FILE_PREFIX: &str = "relaydesk-";
pub const APP_LOG_TARGETS: &[&str] = &["relaydesk_app", "relaydesk_core", "relaydesk_ui"];

static LOG_RELOAD: OnceLock<reload::Handle<EnvFilter, Registry>> = OnceLock::new();

pub fn build_log_filter(log_level: Option<&str>, default_targets: &[&str]) -> Result<EnvFilter> {
    let format_targets = |level: &str| -> String {
        default_targets
            .iter()
            .map(|target| format!("{target}={level}"))
            .collect::<Vec<_>>()
            .join(",")
    };

    if let Some(raw) = log_level {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            anyhow::bail!("--log-level cannot be empty");
        }
        let directive = if !trimmed.contains('=') && !trimmed.contains(',') {
            let lower = trimmed.to_ascii_lowercase();
            match lower.as_str() {
                "off" | "error" | "warn" | "info" | "debug" | "trace" => format_targets(&lower),
                _ => anyhow::bail!(
                    "invalid --log-level '{raw}': expected off, error, warn, info, debug, trace, or a RUST_LOG filter expression (e.g. 'relaydesk_core=debug,info')"
                ),
            }
        } else {
            trimmed.to_owned()
        };
        return EnvFilter::try_new(&directive)
            .map_err(|e| anyhow::anyhow!("invalid --log-level '{raw}': {e}"));
    }

    Ok(EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(format_targets("info"))))
}

/// Resolve startup log filter with priority: CLI `--log-level` > `RUST_LOG` > `config.json` > `info`.
/// Invalid CLI values return an error; invalid `RUST_LOG` or `config.json` values warn to stderr
/// and fall back cleanly so a typo never prevents startup.
pub fn resolve_startup_log_filter(
    cli_level: Option<&str>,
    env_rust_log: Option<&str>,
    config_level: &str,
    targets: &[&str],
) -> Result<EnvFilter> {
    if let Some(raw) = cli_level {
        return build_log_filter(Some(raw), targets);
    }
    if let Some(raw) = env_rust_log.map(str::trim).filter(|s| !s.is_empty()) {
        match EnvFilter::try_new(raw) {
            Ok(f) => return Ok(f),
            Err(e) => eprintln!(
                "relaydesk-app: invalid RUST_LOG '{raw}' ({e}); falling back to config.json log_level"
            ),
        }
    }
    let cfg_trimmed = config_level.trim();
    if !cfg_trimmed.is_empty() {
        match build_log_filter(Some(cfg_trimmed), targets) {
            Ok(f) => return Ok(f),
            Err(e) => eprintln!(
                "relaydesk-app: invalid config.json log_level '{cfg_trimmed}' ({e}); falling back to info"
            ),
        }
    }
    build_log_filter(Some("info"), targets)
}

/// Hot-reload the active global tracing filter at runtime without restarting the app.
pub fn reload_log_level(raw: &str) -> Result<()> {
    let filter = build_log_filter(Some(raw), APP_LOG_TARGETS)?;
    if let Some(handle) = LOG_RELOAD.get() {
        handle
            .reload(filter)
            .map_err(|e| anyhow::anyhow!("failed to reload tracing filter: {e}"))?;
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum LogOutput {
    /// Write logs to daily rotating files (`<config_dir>/logs/relaydesk-YYYY-MM-DD.log`, 7-day retention).
    File,
    /// Write logs to stdout/console only.
    Console,
    /// Write logs to both daily rotating files and stdout/console.
    Both,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct LocalDate {
    pub year: i32,
    pub month: u32,
    pub day: u32,
}

impl LocalDate {
    pub fn today() -> Self {
        #[cfg(target_os = "windows")]
        {
            #[repr(C)]
            struct SystemTimeWin {
                year: u16,
                month: u16,
                day_of_week: u16,
                day: u16,
                hour: u16,
                minute: u16,
                second: u16,
                milliseconds: u16,
            }

            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn GetLocalTime(lp_system_time: *mut SystemTimeWin);
            }

            let mut st = SystemTimeWin {
                year: 0,
                month: 0,
                day_of_week: 0,
                day: 0,
                hour: 0,
                minute: 0,
                second: 0,
                milliseconds: 0,
            };
            unsafe { GetLocalTime(&mut st) };
            Self {
                year: st.year as i32,
                month: st.month as u32,
                day: st.day as u32,
            }
        }
        #[cfg(unix)]
        {
            #[repr(C)]
            struct Tm {
                tm_sec: i32,
                tm_min: i32,
                tm_hour: i32,
                tm_mday: i32,
                tm_mon: i32,
                tm_year: i32,
                tm_wday: i32,
                tm_yday: i32,
                tm_isdst: i32,
                tm_gmtoff: isize,
                tm_zone: *const i8,
            }

            unsafe extern "C" {
                fn time(tloc: *mut i64) -> i64;
                fn localtime_r(timep: *const i64, result: *mut Tm) -> *mut Tm;
            }

            let now = unsafe { time(std::ptr::null_mut()) };
            let mut tm: Tm = unsafe { std::mem::zeroed() };
            let ptr = unsafe { localtime_r(&now, &mut tm) };
            if !ptr.is_null() {
                Self {
                    year: tm.tm_year + 1900,
                    month: (tm.tm_mon + 1) as u32,
                    day: tm.tm_mday as u32,
                }
            } else {
                utc_today_fallback()
            }
        }
        #[cfg(not(any(target_os = "windows", unix)))]
        {
            utc_today_fallback()
        }
    }

    pub const fn days(self) -> i64 {
        days_from_civil(self.year, self.month, self.day)
    }

    pub fn format_filename(self, prefix: &str) -> String {
        format!("{prefix}{:04}-{:02}-{:02}.log", self.year, self.month, self.day)
    }
}

/// Howard Hinnant's exact civil date to days-since-Unix-epoch conversion.
pub const fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let y = year as i64 - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = month as u64;
    let d = day as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

#[cfg(not(target_os = "windows"))]
fn utc_today_fallback() -> LocalDate {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let z = secs.div_euclid(86_400) + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let year = (y + if month <= 2 { 1 } else { 0 }) as i32;
    LocalDate { year, month, day }
}

/// Strictly parse `{prefix}YYYY-MM-DD.log`.
pub fn parse_dated_log_filename(name: &str, prefix: &str) -> Option<LocalDate> {
    let rest = name.strip_prefix(prefix)?.strip_suffix(".log")?;
    if rest.len() != 10 {
        return None;
    }
    let bytes = rest.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let year: i32 = rest[0..4].parse().ok()?;
    let month: u32 = rest[5..7].parse().ok()?;
    let day: u32 = rest[8..10].parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || rest[0..4].starts_with('+') {
        return None;
    }
    Some(LocalDate { year, month, day })
}

/// Remove dated log files older than `max_days` (keeping today + up to `max_days - 1` prior days,
/// and never more than `max_days` files total). Unrelated files in `dir` are ignored.
pub fn cleanup_old_logs(dir: &Path, prefix: &str, max_days: usize, today: LocalDate) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut dated: Vec<(LocalDate, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if let Some(date) = parse_dated_log_filename(name, prefix) {
            dated.push((date, path));
        }
    }
    dated.sort_by_key(|a| std::cmp::Reverse(a.0));
    let today_days = today.days();
    for (idx, (date, path)) in dated.into_iter().enumerate() {
        let expired = today_days - date.days() >= max_days as i64;
        if idx >= max_days || expired {
            let _ = fs::remove_file(path);
        }
    }
}

/// Store logs in `<config_dir>/logs`, falling back to `<temp>/relaydesk/logs`.
pub fn resolve_log_dir(config_path: &Path) -> PathBuf {
    if let Some(parent) = config_path.parent()
        && !parent.as_os_str().is_empty()
    {
        return parent.join("logs");
    }
    std::env::temp_dir().join("relaydesk").join("logs")
}

struct DailyWriterInner {
    dir: PathBuf,
    max_days: usize,
    current_date: LocalDate,
    file: Option<File>,
    date_fn: fn() -> LocalDate,
}

impl DailyWriterInner {
    fn open_for_date(dir: &Path, date: LocalDate) -> io::Result<(File, PathBuf)> {
        let path = dir.join(date.format_filename(LOG_FILE_PREFIX));
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        Ok((file, path))
    }

    fn ensure_current_file(&mut self) -> Option<&mut File> {
        let today = (self.date_fn)();
        if (self.file.is_none() || self.current_date != today)
            && let Ok((file, _)) = Self::open_for_date(&self.dir, today)
        {
            self.file = Some(file);
            self.current_date = today;
            cleanup_old_logs(&self.dir, LOG_FILE_PREFIX, self.max_days, today);
        }
        self.file.as_mut()
    }
}

#[derive(Clone)]
pub struct DailyFileWriter {
    inner: Arc<Mutex<DailyWriterInner>>,
}

impl DailyFileWriter {
    pub fn new(log_dir: PathBuf, max_days: usize) -> Result<(Self, PathBuf)> {
        Self::with_date_fn(log_dir, max_days, LocalDate::today)
    }

    fn with_date_fn(
        log_dir: PathBuf,
        max_days: usize,
        date_fn: fn() -> LocalDate,
    ) -> Result<(Self, PathBuf)> {
        let today = date_fn();
        let try_open = |dir: &Path| -> Result<(File, PathBuf)> {
            fs::create_dir_all(dir)
                .with_context(|| format!("failed to create log dir {}", dir.display()))?;
            let (file, path) = DailyWriterInner::open_for_date(dir, today)
                .with_context(|| format!("failed to open log file in {}", dir.display()))?;
            Ok((file, path))
        };

        let (chosen_dir, file, file_path) = match try_open(&log_dir) {
            Ok((f, p)) => (log_dir, f, p),
            Err(primary_err) => {
                let fallback_dir = std::env::temp_dir().join("relaydesk").join("logs");
                if fallback_dir == log_dir {
                    return Err(primary_err);
                }
                let (f, p) = try_open(&fallback_dir)?;
                (fallback_dir, f, p)
            }
        };

        cleanup_old_logs(&chosen_dir, LOG_FILE_PREFIX, max_days, today);

        let writer = Self {
            inner: Arc::new(Mutex::new(DailyWriterInner {
                dir: chosen_dir,
                max_days,
                current_date: today,
                file: Some(file),
                date_fn,
            })),
        };
        Ok((writer, file_path))
    }
}

pub struct DailyLogGuard(Arc<Mutex<DailyWriterInner>>);

impl Write for DailyLogGuard {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(file) = guard.ensure_current_file() {
            file.write(buf)
        } else {
            Ok(buf.len())
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(file) = guard.file.as_mut() {
            file.flush()
        } else {
            Ok(())
        }
    }
}

impl<'a> MakeWriter<'a> for DailyFileWriter {
    type Writer = DailyLogGuard;

    fn make_writer(&'a self) -> Self::Writer {
        DailyLogGuard(Arc::clone(&self.inner))
    }
}

/// Initialize the global reloadable tracing subscriber for `output` and return the active log
/// file path when file logging is enabled.
pub fn init_logging(
    output: LogOutput,
    filter: EnvFilter,
    config_path: &Path,
) -> Option<PathBuf> {
    let (filter_layer, reload_handle) = reload::Layer::new(filter);
    let _ = LOG_RELOAD.set(reload_handle);

    let init_console = |layer: reload::Layer<EnvFilter, Registry>| {
        tracing_subscriber::registry()
            .with(layer)
            .with(fmt::layer())
            .init();
    };

    match output {
        LogOutput::Console => {
            init_console(filter_layer);
            None
        }
        LogOutput::File => {
            match DailyFileWriter::new(resolve_log_dir(config_path), LOG_RETENTION_DAYS) {
                Ok((writer, path)) => {
                    tracing_subscriber::registry()
                        .with(filter_layer)
                        .with(fmt::layer().with_ansi(false).with_writer(writer))
                        .init();
                    Some(path)
                }
                Err(e) => {
                    eprintln!(
                        "relaydesk-app: failed to initialize daily log file ({e}); falling back to console"
                    );
                    init_console(filter_layer);
                    None
                }
            }
        }
        LogOutput::Both => {
            match DailyFileWriter::new(resolve_log_dir(config_path), LOG_RETENTION_DAYS) {
                Ok((writer, path)) => {
                    use tracing_subscriber::fmt::writer::MakeWriterExt;
                    let combined = writer.and(io::stdout);
                    tracing_subscriber::registry()
                        .with(filter_layer)
                        .with(fmt::layer().with_ansi(false).with_writer(combined))
                        .init();
                    Some(path)
                }
                Err(e) => {
                    eprintln!(
                        "relaydesk-app: failed to initialize daily log file ({e}); falling back to console"
                    );
                    init_console(filter_layer);
                    None
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn temp_test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "relaydesk-log-test-{tag}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp log dir");
        dir
    }

    #[test]
    fn days_from_civil_handles_epoch_leap_year_and_rollover() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2024, 3, 1) - days_from_civil(2024, 2, 28), 2);
        assert_eq!(days_from_civil(2027, 1, 1) - days_from_civil(2026, 12, 31), 1);
        assert_eq!(days_from_civil(2027, 1, 2) - days_from_civil(2026, 12, 26), 7);
    }

    #[test]
    fn parse_dated_log_filename_validates_strict_format() {
        assert_eq!(
            parse_dated_log_filename("relaydesk-2027-01-02.log", LOG_FILE_PREFIX),
            Some(LocalDate {
                year: 2027,
                month: 1,
                day: 2
            })
        );
        assert_eq!(
            parse_dated_log_filename("relaydesk-2027-13-01.log", LOG_FILE_PREFIX),
            None
        );
        assert_eq!(
            parse_dated_log_filename("relaydesk-2027-01-00.log", LOG_FILE_PREFIX),
            None
        );
        assert_eq!(
            parse_dated_log_filename("relaydesk.log", LOG_FILE_PREFIX),
            None
        );
        assert_eq!(
            parse_dated_log_filename("notes.txt", LOG_FILE_PREFIX),
            None
        );
    }

    #[test]
    fn cleanup_old_logs_keeps_seven_days_and_ignores_unrelated_files() {
        let dir = temp_test_dir("cleanup");
        let today = LocalDate {
            year: 2027,
            month: 1,
            day: 2,
        };
        let keep_names = [
            "relaydesk-2027-01-02.log",
            "relaydesk-2027-01-01.log",
            "relaydesk-2026-12-31.log",
            "relaydesk-2026-12-30.log",
            "relaydesk-2026-12-29.log",
            "relaydesk-2026-12-28.log",
            "relaydesk-2026-12-27.log",
        ];
        let drop_names = [
            "relaydesk-2026-12-26.log",
            "relaydesk-2026-12-20.log",
        ];
        for name in keep_names.iter().chain(drop_names.iter()) {
            fs::write(dir.join(name), "x").unwrap();
        }
        fs::write(dir.join("relaydesk.log"), "legacy").unwrap();
        fs::write(dir.join("notes.txt"), "keep").unwrap();

        cleanup_old_logs(&dir, LOG_FILE_PREFIX, LOG_RETENTION_DAYS, today);

        for name in keep_names {
            assert!(dir.join(name).exists(), "expected kept file {name}");
        }
        for name in drop_names {
            assert!(!dir.join(name).exists(), "expected deleted file {name}");
        }
        assert!(dir.join("relaydesk.log").exists());
        assert!(dir.join("notes.txt").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn daily_file_writer_rotates_and_prunes_across_dates() {
        static STEP: AtomicUsize = AtomicUsize::new(0);
        fn fake_date() -> LocalDate {
            match STEP.load(Ordering::Acquire) {
                0 => LocalDate {
                    year: 2027,
                    month: 1,
                    day: 1,
                },
                _ => LocalDate {
                    year: 2027,
                    month: 1,
                    day: 2,
                },
            }
        }

        let dir = temp_test_dir("rotate");
        STEP.store(0, Ordering::Release);
        fs::write(dir.join("relaydesk-2026-12-25.log"), "old").unwrap();
        fs::write(dir.join("relaydesk-2026-12-26.log"), "borderline").unwrap();

        let (writer, first_path) =
            DailyFileWriter::with_date_fn(dir.clone(), LOG_RETENTION_DAYS, fake_date).unwrap();
        assert_eq!(
            first_path.file_name().and_then(|s| s.to_str()),
            Some("relaydesk-2027-01-01.log")
        );
        // On 2027-01-01, 2026-12-25 (age 7) is pruned, 2026-12-26 (age 6) is kept.
        assert!(!dir.join("relaydesk-2026-12-25.log").exists());
        assert!(dir.join("relaydesk-2026-12-26.log").exists());

        let mut g = writer.make_writer();
        writeln!(g, "day1").unwrap();
        g.flush().unwrap();

        // Advance to 2027-01-02 -> rotates to new file and prunes 2026-12-26 (now age 7).
        STEP.store(1, Ordering::Release);
        writeln!(g, "day2").unwrap();
        g.flush().unwrap();

        assert_eq!(
            fs::read_to_string(dir.join("relaydesk-2027-01-01.log")).unwrap(),
            "day1\n"
        );
        assert_eq!(
            fs::read_to_string(dir.join("relaydesk-2027-01-02.log")).unwrap(),
            "day2\n"
        );
        assert!(!dir.join("relaydesk-2026-12-26.log").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_log_dir_uses_logs_subdir_next_to_config() {
        assert_eq!(
            resolve_log_dir(Path::new("D:/Soft/relaydesk/config.json")),
            PathBuf::from("D:/Soft/relaydesk/logs")
        );
    }

    #[test]
    fn build_log_filter_expands_bare_levels_and_accepts_env_filter_expressions() {
        let debug = build_log_filter(Some("DEBUG"), APP_LOG_TARGETS)
            .expect("bare level should expand cleanly")
            .to_string();
        assert!(debug.contains("relaydesk_app=debug"), "got: {debug}");
        assert!(debug.contains("relaydesk_core=debug"), "got: {debug}");
        assert!(debug.contains("relaydesk_ui=debug"), "got: {debug}");

        let off = build_log_filter(Some("off"), APP_LOG_TARGETS)
            .expect("off level should expand cleanly")
            .to_string();
        assert!(off.contains("relaydesk_core=off"), "got: {off}");

        let custom = build_log_filter(Some("relaydesk_core::codec=trace,info"), APP_LOG_TARGETS)
            .expect("custom EnvFilter expression should parse")
            .to_string();
        assert!(
            custom.contains("relaydesk_core::codec=trace"),
            "got: {custom}"
        );
        assert!(build_log_filter(Some(""), APP_LOG_TARGETS).is_err());
        assert!(build_log_filter(Some("   "), APP_LOG_TARGETS).is_err());
        assert!(build_log_filter(Some("debg"), APP_LOG_TARGETS).is_err());
    }

    #[test]
    fn resolve_startup_log_filter_respects_cli_env_config_default_priority() {
        let from_cli = resolve_startup_log_filter(
            Some("trace"),
            Some("warn"),
            "debug",
            APP_LOG_TARGETS,
        )
        .unwrap()
        .to_string();
        assert!(from_cli.contains("relaydesk_core=trace"), "got: {from_cli}");

        let from_env = resolve_startup_log_filter(None, Some("warn"), "debug", APP_LOG_TARGETS)
            .unwrap()
            .to_string();
        assert_eq!(from_env, "warn");

        let from_cfg = resolve_startup_log_filter(None, None, "debug", APP_LOG_TARGETS)
            .unwrap()
            .to_string();
        assert!(from_cfg.contains("relaydesk_core=debug"), "got: {from_cfg}");

        let from_cfg_custom = resolve_startup_log_filter(
            None,
            Some("   "),
            "relaydesk_core=trace,warn",
            APP_LOG_TARGETS,
        )
        .unwrap()
        .to_string();
        assert!(
            from_cfg_custom.contains("relaydesk_core=trace"),
            "got: {from_cfg_custom}"
        );

        let fallback_bad_cfg = resolve_startup_log_filter(None, None, "debg", APP_LOG_TARGETS)
            .unwrap()
            .to_string();
        assert!(
            fallback_bad_cfg.contains("relaydesk_core=info"),
            "got: {fallback_bad_cfg}"
        );

        let default_info = resolve_startup_log_filter(None, None, "", APP_LOG_TARGETS)
            .unwrap()
            .to_string();
        assert!(
            default_info.contains("relaydesk_core=info"),
            "got: {default_info}"
        );

        assert!(resolve_startup_log_filter(Some("debg"), None, "info", APP_LOG_TARGETS).is_err());
    }
}
