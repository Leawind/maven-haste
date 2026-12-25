//! Reads the audit and access events back from the JSON Lines log files, so a
//! problem can be identified without reading thousands of lines by hand.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::diagnostics::FailureKind;
use crate::error::AppError;

const ACCESS_TARGET: &str = "maven_haste::access";
const MAX_EXAMPLES: usize = 2;
const MAX_TOP_ERRORS: usize = 5;

/// One line of a JSON Lines log file. Only the fields the report needs are
/// inspected, so the format can grow without breaking the report.
#[derive(Debug, Deserialize)]
struct LogLine {
    timestamp: String,
    target: String,
    #[serde(default)]
    fields: serde_json::Map<String, serde_json::Value>,
}

impl LogLine {
    fn string(&self, name: &str) -> &str {
        self.fields
            .get(name)
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
    }

    fn number(&self, name: &str) -> Option<u64> {
        self.fields.get(name).and_then(serde_json::Value::as_u64)
    }
}

/// One response status and path that appeared repeatedly.
#[derive(Clone, Debug, Serialize)]
pub struct StatusCount {
    pub status: u16,
    pub path: String,
    pub count: u64,
}

/// Request outcome totals over the reporting window.
#[derive(Clone, Debug, Default, Serialize)]
pub struct AccessStats {
    pub requests: u64,
    pub hits: u64,
    pub misses: u64,
    pub stale: u64,
    pub server_errors: u64,
    pub top_errors: Vec<StatusCount>,
}

impl AccessStats {
    /// Share of cache hits among served responses, if any response recorded a
    /// cache outcome.
    pub fn hit_rate(&self) -> Option<f64> {
        let served = self.hits + self.misses + self.stale;
        (served > 0).then_some(self.hits as f64 * 100.0 / served as f64)
    }
}

/// One class of failure, aggregated over its subject.
#[derive(Clone, Debug, Serialize)]
pub struct Problem {
    pub kind: FailureKind,
    pub subject: String,
    pub count: u64,
    /// Unix seconds of the first and last occurrence.
    pub first_seen: i64,
    pub last_seen: i64,
    pub examples: Vec<String>,
    pub advice: String,
}

/// Everything one `diagnose` run found.
#[derive(Clone, Debug, Serialize)]
pub struct Report {
    pub directory: String,
    pub files: usize,
    pub since: i64,
    pub until: i64,
    pub access: AccessStats,
    pub problems: Vec<Problem>,
}

impl Report {
    /// The human-readable report.
    pub fn render(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("directory {}\n", self.directory));
        out.push_str(&format!(
            "since {} · {} log files · {} requests",
            format_local(self.since),
            self.files,
            self.access.requests
        ));
        if let Some(rate) = self.access.hit_rate() {
            out.push_str(&format!(" · {rate:.1}% cache hits"));
        }
        if self.access.stale > 0 {
            out.push_str(&format!(" · {} stale", self.access.stale));
        }
        if self.access.server_errors > 0 {
            out.push_str(&format!(" · {}x5xx", self.access.server_errors));
        }
        out.push('\n');

        if self.problems.is_empty() {
            out.push_str("\nno classified problems in this window\n");
        } else {
            out.push_str("\nproblems\n");
            for problem in &self.problems {
                out.push_str(&format!(
                    "  {} {} {}x  {} -> {}\n",
                    problem.kind.as_str(),
                    problem.subject,
                    problem.count,
                    format_local(problem.first_seen),
                    format_local(problem.last_seen)
                ));
                for example in &problem.examples {
                    out.push_str(&format!("    example  {example}\n"));
                }
                out.push_str(&format!("    fix      {}\n", problem.advice));
            }
        }

        if !self.access.top_errors.is_empty() {
            out.push_str("\ntop 5xx\n");
            for error in &self.access.top_errors {
                out.push_str(&format!(
                    "  {}  {}x  {}\n",
                    error.status, error.count, error.path
                ));
            }
        }
        out
    }
}

#[derive(Debug, Default)]
struct Accumulator {
    count: u64,
    first_seen: i64,
    last_seen: i64,
    examples: Vec<String>,
}

/// Aggregates the log files under `directory` for the trailing `window`.
/// Access events record the request path with the configured base path, which
/// is stripped so every path in the report can be pasted into a POM.
pub fn collect(directory: &Path, window: Duration, base_path: &str) -> Result<Report, AppError> {
    let now = OffsetDateTime::now_utc();
    let cutoff = now - window;
    let mut report = Report {
        directory: directory.display().to_string(),
        files: 0,
        since: cutoff.unix_timestamp(),
        until: now.unix_timestamp(),
        access: AccessStats::default(),
        problems: Vec::new(),
    };
    let mut problems: BTreeMap<(FailureKind, String), Accumulator> = BTreeMap::new();
    let mut errors: BTreeMap<(u16, String), u64> = BTreeMap::new();

    for path in log_files(directory)? {
        let file = match fs::File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(AppError::Runtime(format!(
                    "failed to read log file {}: {error}",
                    path.display()
                )));
            }
        };
        report.files += 1;
        for line in BufReader::new(file).lines() {
            let Ok(line) = line else { continue };
            let Ok(line) = serde_json::from_str::<LogLine>(&line) else {
                continue;
            };
            let Ok(at) = OffsetDateTime::parse(&line.timestamp, &Rfc3339) else {
                continue;
            };
            if at < cutoff {
                continue;
            }
            if line.target == ACCESS_TARGET {
                count_access(&mut report.access, &mut errors, &line, base_path);
            } else if line.target == crate::diagnostics::AUDIT_TARGET {
                count_problem(&mut problems, at, &line);
            }
        }
    }

    report.access.top_errors = errors
        .into_iter()
        .map(|((status, path), count)| StatusCount {
            status,
            path,
            count,
        })
        .collect();
    report.access.top_errors.sort_by(|left, right| {
        right
            .count
            .cmp(&left.count)
            .then_with(|| left.status.cmp(&right.status))
            .then_with(|| left.path.cmp(&right.path))
    });
    report.access.top_errors.truncate(MAX_TOP_ERRORS);

    report.problems = problems
        .into_iter()
        .map(|((kind, subject), accumulated)| Problem {
            kind,
            subject,
            count: accumulated.count,
            first_seen: accumulated.first_seen,
            last_seen: accumulated.last_seen,
            examples: accumulated.examples,
            advice: kind.advice().to_owned(),
        })
        .collect();
    report.problems.sort_by(|left, right| {
        right
            .count
            .cmp(&left.count)
            .then_with(|| left.kind.cmp(&right.kind))
            .then_with(|| left.subject.cmp(&right.subject))
    });
    Ok(report)
}

fn count_access(
    stats: &mut AccessStats,
    errors: &mut BTreeMap<(u16, String), u64>,
    line: &LogLine,
    base_path: &str,
) {
    stats.requests += 1;
    match line.string("cache") {
        "hit" => stats.hits += 1,
        "stale" => stats.stale += 1,
        "miss" | "none" => stats.misses += 1,
        _ => {}
    }
    let status = line.number("status").unwrap_or_default();
    if status >= 500 {
        stats.server_errors += 1;
        if let Ok(status) = u16::try_from(status) {
            let path = strip_base_path(line.string("path"), base_path).to_owned();
            *errors.entry((status, path)).or_default() += 1;
        }
    }
}

fn count_problem(
    problems: &mut BTreeMap<(FailureKind, String), Accumulator>,
    at: OffsetDateTime,
    line: &LogLine,
) {
    let Some(kind) = FailureKind::parse(line.string("kind")) else {
        return;
    };
    let subject = line.string("subject").to_owned();
    let path = line.string("path").to_owned();
    let seconds = at.unix_timestamp();
    let accumulated = problems
        .entry((kind, subject))
        .or_insert_with(|| Accumulator {
            count: 0,
            first_seen: seconds,
            last_seen: seconds,
            examples: Vec::new(),
        });
    accumulated.count += 1;
    accumulated.first_seen = accumulated.first_seen.min(seconds);
    accumulated.last_seen = accumulated.last_seen.max(seconds);
    if !path.is_empty()
        && accumulated.examples.len() < MAX_EXAMPLES
        && !accumulated.examples.iter().any(|example| example == &path)
    {
        accumulated.examples.push(path);
    }
}

fn log_files(directory: &Path) -> Result<Vec<PathBuf>, AppError> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(AppError::Runtime(format!(
                "failed to read the log directory {}: {error}",
                directory.display()
            )));
        }
    };
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| {
            AppError::Runtime(format!(
                "failed to read the log directory {}: {error}",
                directory.display()
            ))
        })?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.starts_with("maven-haste.") && name.ends_with(".jsonl") {
            files.push(entry.path());
        }
    }
    files.sort();
    Ok(files)
}

fn strip_base_path<'a>(path: &'a str, base_path: &str) -> &'a str {
    let base = base_path.trim_end_matches('/');
    if base.is_empty() {
        return path;
    }
    path.strip_prefix(base)
        .and_then(|rest| rest.strip_prefix('/'))
        .unwrap_or(path)
}

/// Renders a Unix timestamp in the local time zone.
fn format_local(timestamp: i64) -> String {
    let utc = OffsetDateTime::from_unix_timestamp(timestamp).unwrap_or(OffsetDateTime::UNIX_EPOCH);
    let local = match OffsetDateTime::now_local() {
        Ok(now) => utc.to_offset(now.offset()),
        Err(_) => utc,
    };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        local.year(),
        local.month() as u8,
        local.day(),
        local.hour(),
        local.minute()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn write_lines(directory: &Path, name: &str, lines: &[String]) {
        fs::create_dir_all(directory).unwrap();
        let mut file = fs::File::create(directory.join(name)).unwrap();
        for line in lines {
            writeln!(file, "{line}").unwrap();
        }
    }

    fn audit(at: OffsetDateTime, kind: &str, subject: &str, path: &str) -> String {
        let timestamp = at.format(&Rfc3339).unwrap();
        format!(
            r#"{{"timestamp":"{timestamp}","level":"WARN","fields":{{"message":"m","kind":"{kind}","subject":"{subject}","path":"{path}","detail":"d"}},"target":"maven_haste::audit"}}"#
        )
    }

    fn access(at: OffsetDateTime, status: u16, cache: &str, path: &str) -> String {
        let timestamp = at.format(&Rfc3339).unwrap();
        format!(
            r#"{{"timestamp":"{timestamp}","level":"INFO","fields":{{"cache":"{cache}","method":"GET","path":"{path}","status":{status}}},"target":"maven_haste::access"}}"#
        )
    }

    #[test]
    fn aggregates_audit_events_by_kind_and_subject() {
        let directory = tempfile::TempDir::new().unwrap();
        let now = OffsetDateTime::now_utc();
        write_lines(
            directory.path(),
            "maven-haste.2026-12-03.jsonl",
            &[
                audit(
                    now - time::Duration::minutes(30),
                    "checksum-mismatch",
                    "kff",
                    "a.pom",
                ),
                audit(
                    now - time::Duration::minutes(20),
                    "checksum-mismatch",
                    "kff",
                    "b.pom",
                ),
                audit(
                    now - time::Duration::minutes(10),
                    "redirect-blocked",
                    "modrinth",
                    "c.jar",
                ),
            ],
        );

        let report = collect(directory.path(), Duration::from_secs(3600), "/maven").unwrap();
        assert_eq!(report.files, 1);
        assert_eq!(report.problems.len(), 2);
        assert_eq!(report.problems[0].kind, FailureKind::ChecksumMismatch);
        assert_eq!(report.problems[0].count, 2);
        assert_eq!(report.problems[0].examples, vec!["a.pom", "b.pom"]);
        assert!(report.problems[0].last_seen >= report.problems[0].first_seen);
        assert_eq!(report.problems[1].kind, FailureKind::RedirectBlocked);
    }

    #[test]
    fn keeps_only_events_inside_the_window() {
        let directory = tempfile::TempDir::new().unwrap();
        let now = OffsetDateTime::now_utc();
        write_lines(
            directory.path(),
            "maven-haste.2026-12-03.jsonl",
            &[
                audit(
                    now - time::Duration::hours(30),
                    "checksum-mismatch",
                    "kff",
                    "old.pom",
                ),
                audit(
                    now - time::Duration::minutes(5),
                    "checksum-mismatch",
                    "kff",
                    "new.pom",
                ),
            ],
        );

        let report = collect(directory.path(), Duration::from_secs(24 * 3600), "/maven").unwrap();
        assert_eq!(report.problems.len(), 1);
        assert_eq!(report.problems[0].count, 1);
        assert_eq!(report.problems[0].examples, vec!["new.pom"]);
    }

    #[test]
    fn counts_access_outcomes_and_failing_paths() {
        let directory = tempfile::TempDir::new().unwrap();
        let now = OffsetDateTime::now_utc();
        write_lines(
            directory.path(),
            "maven-haste.2026-12-03.jsonl",
            &[
                access(now - time::Duration::minutes(3), 200, "hit", "a.jar"),
                access(now - time::Duration::minutes(3), 200, "miss", "b.jar"),
                access(now - time::Duration::minutes(2), 502, "none", "c.jar"),
                access(now - time::Duration::minutes(1), 502, "none", "c.jar"),
            ],
        );

        let report = collect(directory.path(), Duration::from_secs(3600), "/maven").unwrap();
        assert_eq!(report.access.requests, 4);
        assert_eq!(report.access.hits, 1);
        assert_eq!(report.access.misses, 3);
        assert_eq!(report.access.server_errors, 2);
        assert_eq!(report.access.top_errors[0].status, 502);
        assert_eq!(report.access.top_errors[0].path, "c.jar");
        assert_eq!(report.access.top_errors[0].count, 2);
        assert!((report.access.hit_rate().unwrap() - 25.0).abs() < 0.01);
    }

    #[test]
    fn renders_a_readable_report() {
        let directory = tempfile::TempDir::new().unwrap();
        let now = OffsetDateTime::now_utc();
        write_lines(
            directory.path(),
            "maven-haste.2026-12-03.jsonl",
            &[
                audit(
                    now - time::Duration::minutes(30),
                    "redirect-blocked",
                    "modrinth",
                    "c.jar",
                ),
                access(now - time::Duration::minutes(20), 200, "hit", "a.jar"),
                access(now - time::Duration::minutes(10), 502, "none", "c.jar"),
            ],
        );

        let report = collect(directory.path(), Duration::from_secs(3600), "/maven").unwrap();
        let rendered = report.render();
        assert!(rendered.contains("1 log files"), "{rendered}");
        assert!(
            rendered.contains("redirect-blocked modrinth 1x"),
            "{rendered}"
        );
        assert!(
            rendered.contains("fix      the redirect target must be a configured origin"),
            "{rendered}"
        );
        assert!(rendered.contains("502  1x  c.jar"), "{rendered}");
    }

    #[test]
    fn reports_an_empty_window_without_failing() {
        let directory = tempfile::TempDir::new().unwrap();
        let report = collect(directory.path(), Duration::from_secs(3600), "/maven").unwrap();
        assert_eq!(report.files, 0);
        assert!(report.problems.is_empty());
        assert!(report.render().contains("no classified problems"));
    }
}
