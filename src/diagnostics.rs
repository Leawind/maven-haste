//! Failure classification, console alerting, and periodic summaries.
//!
//! Every classified failure reaches the log file as one structured audit
//! event. The console shows at most one alert per subject and window, plus a
//! periodic summary, so an operator sees the shape of a problem instead of
//! thousands of identical lines. `maven-haste diagnose` reads the same audit
//! events back from the log files.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use serde::Serialize;

/// The interval between console summaries and the window in which a repeated
/// failure is counted instead of printed.
pub const SUMMARY_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// Target of the file-only audit events that carry every classified failure.
pub const AUDIT_TARGET: &str = "maven_haste::audit";
/// Target of the console-only alerts, emitted at most once per window.
pub const ALERT_TARGET: &str = "maven_haste::alert";
/// Target of the periodic and start-up summaries.
pub const SUMMARY_TARGET: &str = "maven_haste::summary";

/// Stable identifiers for the failures worth telling an operator about.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum FailureKind {
    /// An upstream redirected to an origin that is not configured.
    RedirectBlocked,
    /// An upstream published a checksum that does not match its content.
    ChecksumMismatch,
    /// A configured proxy could not be reached.
    ProxyUnreachable,
    /// An upstream could not be reached at all (DNS, TLS, connection).
    UpstreamUnreachable,
    /// An upstream answered with a server error.
    UpstreamStatus,
    /// An upstream rejected the request credentials.
    UpstreamAuth,
    /// An upstream answered with a status the proxy does not handle.
    UpstreamUnexpectedStatus,
    /// A download body broke before it was complete.
    DownloadInterrupted,
}

impl FailureKind {
    /// Every kind, in report order.
    pub const ALL: [Self; 8] = [
        Self::RedirectBlocked,
        Self::ChecksumMismatch,
        Self::ProxyUnreachable,
        Self::UpstreamUnreachable,
        Self::UpstreamStatus,
        Self::UpstreamAuth,
        Self::UpstreamUnexpectedStatus,
        Self::DownloadInterrupted,
    ];

    /// The stable identifier written to logs and reports.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RedirectBlocked => "redirect-blocked",
            Self::ChecksumMismatch => "checksum-mismatch",
            Self::ProxyUnreachable => "proxy-unreachable",
            Self::UpstreamUnreachable => "upstream-unreachable",
            Self::UpstreamStatus => "upstream-status",
            Self::UpstreamAuth => "upstream-auth",
            Self::UpstreamUnexpectedStatus => "upstream-unexpected-status",
            Self::DownloadInterrupted => "download-interrupted",
        }
    }

    /// The identifier used by the audit event message.
    pub const fn summary(self) -> &'static str {
        match self {
            Self::RedirectBlocked => "upstream redirect target is not configured",
            Self::ChecksumMismatch => "upstream checksum does not match the downloaded content",
            Self::ProxyUnreachable => "upstream proxy is unreachable",
            Self::UpstreamUnreachable => "upstream could not be reached",
            Self::UpstreamStatus => "upstream answered with a server error",
            Self::UpstreamAuth => "upstream rejected the request credentials",
            Self::UpstreamUnexpectedStatus => "upstream answered with an unexpected status",
            Self::DownloadInterrupted => "upstream download was interrupted",
        }
    }

    /// What an operator can do about it.
    pub const fn advice(self) -> &'static str {
        match self {
            Self::RedirectBlocked => {
                "the redirect target must be a configured origin; register it as a repository that serves no paths (rules = [\"!**\"])"
            }
            Self::ChecksumMismatch => {
                "the repository publishes a stale checksum; set checksum_policy = \"warn\" for it, or fix the checksums upstream"
            }
            Self::ProxyUnreachable => {
                "check the proxy, or remove it from [upstream].proxy; requests fall back to a direct connection"
            }
            Self::UpstreamUnreachable => {
                "check that the upstream URL is reachable; the circuit breaker skips it until it recovers"
            }
            Self::UpstreamStatus => {
                "the upstream is failing; previously cached content is still served"
            }
            Self::UpstreamAuth => "check username, password, or bearer_token for this repository",
            Self::UpstreamUnexpectedStatus => {
                "check the repository URL and whether the upstream still serves Maven layout"
            }
            Self::DownloadInterrupted => {
                "the transfer broke mid-body; check the network path or proxy stability"
            }
        }
    }

    /// Parses the identifier written by an audit event.
    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == value)
    }
}

/// One problem aggregated over the reporting window.
#[derive(Clone, Debug, Serialize)]
pub struct ProblemSummary {
    pub kind: FailureKind,
    pub subject: String,
    pub count: u64,
}

/// What happened since the previous summary.
#[derive(Clone, Debug, Serialize)]
pub struct Summary {
    pub window_seconds: u64,
    pub requests: u64,
    pub hits: u64,
    pub misses: u64,
    pub stale: u64,
    pub server_errors: u64,
    pub problems: Vec<ProblemSummary>,
}

impl Summary {
    /// The one-line console form.
    pub fn render(&self) -> String {
        let mut line = format!(
            "{}: {} requests, {}",
            humantime::format_duration(Duration::from_secs(self.window_seconds)),
            self.requests,
            self.render_hit_rate()
        );
        if self.stale > 0 {
            line.push_str(&format!(", {} stale", self.stale));
        }
        if self.server_errors > 0 {
            line.push_str(&format!(", {}x5xx", self.server_errors));
        }
        let problems = self
            .problems
            .iter()
            .take(4)
            .map(|problem| {
                if problem.subject.is_empty() {
                    format!("{} {}", problem.kind.as_str(), problem.count)
                } else {
                    format!(
                        "{} {} ({})",
                        problem.kind.as_str(),
                        problem.count,
                        problem.subject
                    )
                }
            })
            .collect::<Vec<_>>();
        if problems.is_empty() {
            line.push_str(" | no problems");
        } else {
            line.push_str(&format!(" | {}", problems.join(", ")));
        }
        line
    }

    fn render_hit_rate(&self) -> String {
        let served = self.hits + self.misses + self.stale;
        if served == 0 {
            return "no cache samples".to_owned();
        }
        format!(
            "{:.1}% cache hits",
            self.hits as f64 * 100.0 / served as f64
        )
    }
}

struct Window {
    started: Instant,
    requests: u64,
    hits: u64,
    misses: u64,
    stale: u64,
    server_errors: u64,
    problems: BTreeMap<(FailureKind, String), u64>,
    alerted: BTreeMap<(FailureKind, String), Instant>,
}

impl Window {
    fn new(now: Instant) -> Self {
        Self {
            started: now,
            requests: 0,
            hits: 0,
            misses: 0,
            stale: 0,
            server_errors: 0,
            problems: BTreeMap::new(),
            alerted: BTreeMap::new(),
        }
    }

    fn reset(&mut self, now: Instant) {
        self.started = now;
        self.requests = 0;
        self.hits = 0;
        self.misses = 0;
        self.stale = 0;
        self.server_errors = 0;
        self.problems.clear();
    }

    fn record_request(&mut self, status: u16, cache: &str) {
        self.requests += 1;
        if status >= 500 {
            self.server_errors += 1;
        }
        match cache {
            "hit" => self.hits += 1,
            "stale" => self.stale += 1,
            "miss" | "none" => self.misses += 1,
            _ => {}
        }
    }

    fn take_summary(&mut self, now: Instant) -> Option<Summary> {
        if self.requests == 0 && self.problems.is_empty() {
            self.started = now;
            return None;
        }
        let mut problems = self
            .problems
            .iter()
            .map(|((kind, subject), count)| ProblemSummary {
                kind: *kind,
                subject: subject.clone(),
                count: *count,
            })
            .collect::<Vec<_>>();
        problems.sort_by(|left, right| {
            right
                .count
                .cmp(&left.count)
                .then_with(|| left.kind.cmp(&right.kind))
                .then_with(|| left.subject.cmp(&right.subject))
        });
        let summary = Summary {
            window_seconds: now.duration_since(self.started).as_secs().max(1),
            requests: self.requests,
            hits: self.hits,
            misses: self.misses,
            stale: self.stale,
            server_errors: self.server_errors,
            problems,
        };
        self.reset(now);
        Some(summary)
    }
}

struct Reporter {
    window: Mutex<Window>,
}

impl Reporter {
    fn new(now: Instant) -> Self {
        Self {
            window: Mutex::new(Window::new(now)),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Window> {
        self.window
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Records one failure and returns the console alert to print, if this
    /// subject has not been alerted within the current window.
    fn report(
        &self,
        kind: FailureKind,
        subject: &str,
        path: &str,
        detail: &str,
        now: Instant,
    ) -> Option<String> {
        let mut window = self.lock();
        let key = (kind, subject.to_owned());
        *window.problems.entry(key.clone()).or_default() += 1;
        match window.alerted.get(&key) {
            Some(last) if now.duration_since(*last) < SUMMARY_INTERVAL => None,
            _ => {
                window.alerted.insert(key, now);
                Some(render_alert(kind, subject, path, detail))
            }
        }
    }

    fn record_request(&self, status: u16, cache: &str) {
        self.lock().record_request(status, cache);
    }

    fn take_summary(&self, now: Instant) -> Option<Summary> {
        self.lock().take_summary(now)
    }
}

fn render_alert(kind: FailureKind, subject: &str, path: &str, detail: &str) -> String {
    let mut line = String::new();
    line.push_str(kind.as_str());
    if !subject.is_empty() {
        line.push(' ');
        line.push_str(subject);
    }
    if !path.is_empty() {
        line.push(' ');
        line.push_str(path);
    }
    if !detail.is_empty() {
        line.push_str(": ");
        line.push_str(detail);
    }
    line.push_str("\n    fix: ");
    line.push_str(kind.advice());
    line
}

static REPORTER: OnceLock<Reporter> = OnceLock::new();

fn reporter() -> &'static Reporter {
    REPORTER.get_or_init(|| Reporter::new(Instant::now()))
}

/// Records one classified failure: the full record goes to the log file, and
/// the console shows at most one alert per subject and window.
pub fn report(kind: FailureKind, subject: &str, path: &str, detail: &str) {
    tracing::warn!(
        target: AUDIT_TARGET,
        kind = kind.as_str(),
        subject = %subject,
        path = %path,
        detail = %detail,
        "{}",
        kind.summary()
    );
    if let Some(alert) = reporter().report(kind, subject, path, detail, Instant::now()) {
        tracing::warn!(target: ALERT_TARGET, "{alert}");
    }
}

/// Records the outcome of one served request for the next summary.
pub fn record_request(status: u16, cache: &str) {
    reporter().record_request(status, cache);
}

/// Takes the accumulated window and prints it if anything happened.
pub fn take_summary() -> Option<Summary> {
    reporter().take_summary(Instant::now())
}

/// Prints the periodic summary until the task is cancelled.
pub async fn summarize_periodically() {
    let mut ticker = tokio::time::interval(SUMMARY_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticker.tick().await;
    loop {
        ticker.tick().await;
        if let Some(summary) = take_summary() {
            tracing::info!(target: SUMMARY_TARGET, "{}", summary.render());
        }
    }
}

/// Prints whatever is left when the server stops.
pub fn summarize_on_shutdown() {
    if let Some(summary) = take_summary() {
        tracing::info!(target: SUMMARY_TARGET, "{} (final)", summary.render());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reporter() -> Reporter {
        Reporter::new(Instant::now())
    }

    #[test]
    fn counts_requests_and_server_errors() {
        let reporter = reporter();
        reporter.record_request(200, "hit");
        reporter.record_request(200, "miss");
        reporter.record_request(404, "none");
        reporter.record_request(502, "none");
        let summary = reporter
            .take_summary(Instant::now() + Duration::from_secs(60))
            .unwrap();
        assert_eq!(summary.requests, 4);
        assert_eq!(summary.hits, 1);
        assert_eq!(summary.misses, 3);
        assert_eq!(summary.server_errors, 1);
        assert!(
            summary.render().contains("25.0% cache hits"),
            "{}",
            summary.render()
        );
    }

    #[test]
    fn an_empty_window_produces_no_summary() {
        let reporter = reporter();
        assert!(
            reporter
                .take_summary(Instant::now() + Duration::from_secs(60))
                .is_none()
        );
    }

    #[test]
    fn alerts_once_per_subject_and_window() {
        let reporter = reporter();
        let now = Instant::now();
        assert!(
            reporter
                .report(
                    FailureKind::ChecksumMismatch,
                    "kff",
                    "a.pom",
                    "mismatch",
                    now
                )
                .is_some()
        );
        assert!(
            reporter
                .report(
                    FailureKind::ChecksumMismatch,
                    "kff",
                    "b.pom",
                    "mismatch",
                    now + Duration::from_secs(30)
                )
                .is_none(),
            "the second failure in the window is counted, not printed"
        );
        assert!(
            reporter
                .report(
                    FailureKind::ChecksumMismatch,
                    "kff",
                    "c.pom",
                    "mismatch",
                    now + SUMMARY_INTERVAL + Duration::from_secs(1)
                )
                .is_some(),
            "a new window alerts again"
        );
    }

    #[test]
    fn different_kinds_alert_independently() {
        let reporter = reporter();
        let now = Instant::now();
        assert!(
            reporter
                .report(FailureKind::ChecksumMismatch, "kff", "a.pom", "", now)
                .is_some()
        );
        assert!(
            reporter
                .report(FailureKind::RedirectBlocked, "kff", "a.pom", "", now)
                .is_some()
        );
    }

    #[test]
    fn summary_lists_problems_by_count() {
        let reporter = reporter();
        let now = Instant::now();
        reporter.report(FailureKind::ChecksumMismatch, "kff", "a.pom", "", now);
        reporter.report(FailureKind::ChecksumMismatch, "kff", "b.pom", "", now);
        reporter.report(FailureKind::RedirectBlocked, "modrinth", "c.jar", "", now);
        let summary = reporter
            .take_summary(now + Duration::from_secs(300))
            .unwrap();
        assert_eq!(summary.problems.len(), 2);
        assert_eq!(summary.problems[0].kind, FailureKind::ChecksumMismatch);
        assert_eq!(summary.problems[0].count, 2);
        let rendered = summary.render();
        assert!(rendered.starts_with("5m: 0 requests"), "{rendered}");
        assert!(rendered.contains("checksum-mismatch 2 (kff)"), "{rendered}");
        assert!(
            rendered.contains("redirect-blocked 1 (modrinth)"),
            "{rendered}"
        );
    }

    #[test]
    fn summary_resets_the_window() {
        let reporter = reporter();
        let now = Instant::now();
        reporter.record_request(200, "hit");
        assert!(
            reporter
                .take_summary(now + Duration::from_secs(10))
                .is_some()
        );
        assert!(
            reporter
                .take_summary(now + Duration::from_secs(20))
                .is_none(),
            "a taken summary leaves nothing behind"
        );
    }

    #[test]
    fn renders_an_alert_with_advice() {
        let line = render_alert(
            FailureKind::RedirectBlocked,
            "modrinth",
            "maven/modrinth/luau-0.2.0.jar",
            "https://cdn.modrinth.com is not configured",
        );
        assert!(
            line.starts_with("redirect-blocked modrinth maven/modrinth/luau-0.2.0.jar"),
            "{line}"
        );
        assert!(
            line.contains("\n    fix: the redirect target must be a configured origin"),
            "{line}"
        );
    }

    #[test]
    fn failure_kind_round_trips_through_its_identifier() {
        for kind in FailureKind::ALL {
            assert_eq!(FailureKind::parse(kind.as_str()), Some(kind));
        }
        assert_eq!(FailureKind::parse("unknown"), None);
    }
}
