use anyhow::{Context, Result};
use clap::Parser;
use env_logger::Env;
use log::{error, info, warn, Level as LogSeverity};
use sentry::protocol::{Event, Level as SentryLevel};
use serde::Deserialize;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

/// A CLI tool to scan JSON log files and send WARN/ERROR/CRITICAL entries to Sentry
#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
struct Args {
    /// Path to the directory containing log files
    #[arg(short, long)]
    path: PathBuf,

    /// Sentry DSN for sending events
    #[arg(short, long, env = "SENTRY_DSN")]
    dsn: String,

    /// Dry run mode - don't actually send to Sentry
    #[arg(long, default_value_t = false)]
    dry_run: bool,
}

/// Represents the log level in the JSON log entry
#[derive(Debug, Deserialize)]
struct LogLevel {
    name: String,
    #[allow(dead_code)]
    no: i32,
}

/// Represents the time information in the JSON log entry
#[derive(Debug, Deserialize)]
struct TimeInfo {
    repr: String,
    #[allow(dead_code)]
    timestamp: f64,
}

/// Represents a file reference in the JSON log entry
#[derive(Debug, Deserialize)]
struct FileInfo {
    name: String,
    path: String,
}

/// Represents the record portion of a JSON log entry
#[derive(Debug, Deserialize)]
struct LogRecord {
    level: LogLevel,
    message: String,
    time: TimeInfo,
    file: FileInfo,
    function: String,
    line: i32,
    module: String,
}

/// Represents a complete JSON log entry
#[derive(Debug, Deserialize)]
struct LogEntry {
    text: String,
    record: LogRecord,
}

/// Converts our log level name to Sentry Level
fn to_sentry_level(level_name: &str) -> Option<SentryLevel> {
    match level_name.to_uppercase().as_str() {
        "WARNING" => Some(SentryLevel::Warning),
        "ERROR" => Some(SentryLevel::Error),
        "CRITICAL" => Some(SentryLevel::Fatal),
        _ => None,
    }
}

/// Converts our log level name to log crate Level for local logging
fn to_log_level(level_name: &str) -> Option<LogSeverity> {
    match level_name.to_uppercase().as_str() {
        "WARNING" => Some(LogSeverity::Warn),
        "ERROR" | "CRITICAL" => Some(LogSeverity::Error),
        _ => None,
    }
}

/// Scans a single JSON log file and returns matching log entries
fn scan_json_file(path: &PathBuf) -> Result<Vec<LogEntry>> {
    let file = File::open(path).with_context(|| format!("Failed to open file: {:?}", path))?;
    let reader = BufReader::new(file);
    let mut matching_entries = Vec::new();

    for (line_num, line_result) in reader.lines().enumerate() {
        let line = match line_result {
            Ok(l) => l,
            Err(e) => {
                warn!("Failed to read line {} in {:?}: {}", line_num + 1, path, e);
                continue;
            }
        };

        if line.trim().is_empty() {
            continue;
        }

        match serde_json::from_str::<LogEntry>(&line) {
            Ok(entry) => {
                let level_name = entry.record.level.name.to_uppercase();
                if level_name == "WARNING" || level_name == "ERROR" || level_name == "CRITICAL" {
                    matching_entries.push(entry);
                }
            }
            Err(e) => {
                warn!(
                    "Failed to parse JSON at line {} in {:?}: {}",
                    line_num + 1,
                    path,
                    e
                );
            }
        }
    }

    Ok(matching_entries)
}

/// Sends a log entry to Sentry
fn send_to_sentry(entry: &LogEntry, source_file: &Path) {
    let level = match to_sentry_level(&entry.record.level.name) {
        Some(l) => l,
        None => return,
    };

    let mut event = Event::new();
    event.level = level;
    event.message = Some(entry.record.message.clone());
    event.logger = Some(entry.record.module.clone());

    // Add extra context
    event.extra.insert(
        "source_file".to_string(),
        serde_json::Value::String(source_file.to_string_lossy().to_string()),
    );
    event.extra.insert(
        "original_file".to_string(),
        serde_json::Value::String(entry.record.file.path.clone()),
    );
    event.extra.insert(
        "function".to_string(),
        serde_json::Value::String(entry.record.function.clone()),
    );
    event.extra.insert(
        "line".to_string(),
        serde_json::Value::Number(entry.record.line.into()),
    );
    event.extra.insert(
        "log_text".to_string(),
        serde_json::Value::String(entry.text.clone()),
    );
    event.extra.insert(
        "original_timestamp".to_string(),
        serde_json::Value::String(entry.record.time.repr.clone()),
    );

    sentry::capture_event(event);
}

fn main() -> Result<()> {
    let args = Args::parse();

    env_logger::Builder::from_env(Env::default().default_filter_or("info")).init();

    // Validate that the path exists
    if !args.path.exists() {
        anyhow::bail!("Path does not exist: {:?}", args.path);
    }

    info!("Scanning directory: {:?}", args.path);
    info!("Sentry DSN: {}...", &args.dsn[..args.dsn.len().min(20)]);
    info!("Dry run: {}", args.dry_run);

    // Initialize Sentry if not in dry run mode
    let _guard = if !args.dry_run {
        Some(sentry::init((
            args.dsn.as_str(),
            sentry::ClientOptions {
                release: sentry::release_name!(),
                ..Default::default()
            },
        )))
    } else {
        None
    };

    let mut total_files = 0;
    let mut total_entries = 0;
    let mut total_sent = 0;

    // Walk through all files in the directory
    for entry in WalkDir::new(&args.path).into_iter().filter_map(|e| e.ok()) {
        let path = entry.path();

        // Only process .json files
        if path.is_file() && path.extension().is_some_and(|ext| ext == "json") {
            total_files += 1;
            let path_buf = path.to_path_buf();

            match scan_json_file(&path_buf) {
                Ok(entries) => {
                    total_entries += entries.len();

                    for log_entry in &entries {
                        if let Some(log_level) = to_log_level(&log_entry.record.level.name) {
                            log::log!(
                                log_level,
                                "[{}] {} - {} ({}:{})",
                                log_entry.record.level.name,
                                log_entry.record.time.repr,
                                log_entry.record.message,
                                log_entry.record.file.name,
                                log_entry.record.line
                            );
                        }

                        if !args.dry_run {
                            send_to_sentry(log_entry, &path_buf);
                            total_sent += 1;
                        }
                    }
                }
                Err(e) => {
                    error!("Error processing file {:?}: {}", path, e);
                }
            }
        }
    }

    info!("--- Summary ---");
    info!("Files scanned: {}", total_files);
    info!("WARN/ERROR/CRITICAL entries found: {}", total_entries);

    if args.dry_run {
        info!("Events sent to Sentry: 0 (dry run mode)");
    } else {
        info!("Events sent to Sentry: {}", total_sent);
    }

    Ok(())
}
