use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::{Duration, Instant};

use crate::cli::Cli;
use crate::config::{ChecksumPolicy, Config};
use crate::error::AppError;
use crate::{cache, db, logging, reload, server, storage, upstream};
use clap::Subcommand;
use config::ConfigCommand;

mod cache_command;
mod config;

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Start the server; the configuration file is hot-reloaded when it changes
    Run,

    /// Verify and maintain the local artifact cache
    Cache {
        #[command(subcommand)]
        command: cache_command::CacheCommand,
    },

    /// Create, print, validate, or inspect configuration
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },

    /// Summarize recent failures from the log files
    Diagnose {
        /// How far back to read; accepts durations such as 1h, 24h, or 7d
        #[arg(long, value_name = "DURATION", default_value = "24h")]
        since: String,

        /// Print the report as JSON
        #[arg(long)]
        json: bool,
    },
}

impl Command {
    pub async fn execute(&self, cli: &Cli) -> Result<(), AppError> {
        match self {
            Command::Run => {
                let path = Config::resolve_path(cli)?;
                let observed = reload::signature(&path).await;
                let loaded = Config::load_path(&path, cli.bind)?;
                let storage = storage::prepare(&loaded.config.storage).await?;

                let _logging_guard = logging::init(cli.verbose, &loaded.config.logging)?;
                for warning in &loaded.warnings {
                    tracing::warn!("{warning}");
                }
                tracing::info!(
                    config = %loaded.path.display(),
                    version = env!("CARGO_PKG_VERSION"),
                    root = %loaded.config.storage.root.display(),
                    repositories = loaded.config.repositories.len(),
                    offline = loaded.config.upstream.offline,
                    "loaded configuration"
                );
                tracing::debug!(case_sensitive = storage.case_sensitive, "storage inspected");
                let database = db::Database::open(loaded.config.storage.db_path()).await?;
                let upstream = upstream::UpstreamClient::new(
                    loaded.config.repositories.clone(),
                    &loaded.config.upstream,
                    &loaded.config.circuit_breaker,
                )?;
                let caching_disabled = loaded
                    .config
                    .repositories
                    .iter()
                    .filter(|repository| !repository.cache_writes)
                    .map(|repository| repository.id.clone())
                    .collect::<HashSet<_>>();
                let cache = cache::CacheManager::new(
                    loaded.config.storage.clone(),
                    loaded.config.cache.clone(),
                    database,
                    upstream,
                    storage.case_sensitive,
                    caching_disabled,
                );
                let listener = server::bind(loaded.config.server.bind).await?;
                let bind = listener.local_addr().map_err(|error| {
                    AppError::Runtime(format!("failed to inspect HTTP listener: {error}"))
                })?;
                tracing::info!(
                    endpoint = %endpoint_url(bind, &loaded.config.server.base_path),
                    "Maven proxy is ready"
                );
                tracing::info!(
                    target: crate::diagnostics::SUMMARY_TARGET,
                    "{}",
                    startup_report(
                        &loaded.config,
                        &endpoint_url(bind, &loaded.config.server.base_path),
                    )
                );
                let reload_tracker = reload::ReloadTracker::default();
                let reload = reload::spawn(
                    cli.config.clone(),
                    cli.bind,
                    cache.clone(),
                    loaded.config.clone(),
                    loaded.path.clone(),
                    observed,
                    reload_tracker.clone(),
                );
                let maintenance = tokio::spawn(run_maintenance(cache.clone()));
                let summaries = tokio::spawn(crate::diagnostics::summarize_periodically());
                let result = server::serve(
                    listener,
                    loaded.config.server.base_path,
                    cache.clone(),
                    reload_tracker,
                )
                .await;
                maintenance.abort();
                summaries.abort();
                reload.abort();
                crate::diagnostics::summarize_on_shutdown();
                result
            }
            Command::Cache { command } => command.execute(cli).await,
            Command::Config { command } => command.execute(cli).await,
            Command::Diagnose { since, json } => {
                let loaded = Config::load(cli)?;
                if !loaded.config.logging.enabled {
                    return Err(AppError::Runtime(format!(
                        "file logging is disabled in {}; enable [logging] to collect what diagnose reads",
                        loaded.path.display()
                    )));
                }
                let window = humantime::parse_duration(since).map_err(|error| {
                    AppError::Runtime(format!("invalid --since duration {since:?}: {error}"))
                })?;
                let report = crate::diagnose::collect(
                    loaded.config.logging.directory(),
                    window,
                    &loaded.config.server.base_path,
                )?;
                if *json {
                    let rendered = serde_json::to_string_pretty(&report).map_err(|error| {
                        AppError::Runtime(format!("failed to render the report: {error}"))
                    })?;
                    println!("{rendered}");
                } else {
                    print!("{}", report.render());
                }
                Ok(())
            }
        }
    }
}

/// One block describing what is running and how it is configured, so an
/// operator does not have to open the configuration file to notice the
/// settings that matter for the next incident.
fn startup_report(config: &Config, endpoint: &str) -> String {
    let proxy = if config.upstream.proxy.is_empty() {
        "direct".to_owned()
    } else {
        config
            .upstream
            .proxy
            .iter()
            .map(crate::config::redact_url)
            .collect::<Vec<_>>()
            .join(", ")
    };
    let cache = match config.cache.max_size {
        Some(max_size) => format!("limit {}", crate::logging::human_bytes(max_size)),
        None => "unlimited".to_owned(),
    };
    let logs = if config.logging.enabled {
        format!("logs {}", config.logging.directory().display())
    } else {
        "file logging disabled".to_owned()
    };
    let mut report = format!(
        "maven-haste {} on {endpoint}\nstorage {} · {} repositories · cache {cache} · proxy {proxy} · offline {}\n{logs} · summaries every {} · request lines hidden unless -v",
        env!("CARGO_PKG_VERSION"),
        config.storage.root.display(),
        config.repositories.len(),
        config.upstream.offline,
        humantime::format_duration(crate::diagnostics::SUMMARY_INTERVAL),
    );
    let attention = attention_items(config);
    if !attention.is_empty() {
        report.push_str("\nattention: ");
        report.push_str(&attention.join("; "));
    }
    report
}

/// Settings that differ from the defaults in a way an operator should notice
/// before the next incident.
fn attention_items(config: &Config) -> Vec<String> {
    let mut items = Vec::new();
    for repository in &config.repositories {
        // A leading `!**` excludes every path, so the repository only
        // registers its origin; rules that exclude one namespace still leave
        // the rest of the path space to that repository.
        if repository
            .rules
            .first()
            .is_some_and(|rule| rule.trim() == "!**")
        {
            items.push(format!(
                "`{}` serves no paths and only registers its origin",
                repository.id
            ));
        }
        if repository.checksum_policy != ChecksumPolicy::Fail {
            items.push(format!(
                "`{}` uses checksum_policy = {}",
                repository.id,
                repository.checksum_policy.as_str()
            ));
        }
        if !repository.cache_writes {
            items.push(format!("`{}` does not write to the cache", repository.id));
        }
    }
    if config.upstream.offline {
        items.push("offline mode: only cached artifacts are served".to_owned());
    }
    items
}

/// Client-facing URL of the Maven endpoint. An unspecified bind address is
/// replaced with the matching loopback address, so the printed URL can be
/// pasted into build-tool settings as is.
fn endpoint_url(bind: SocketAddr, base_path: &str) -> String {
    let address = if bind.ip().is_unspecified() {
        match bind {
            SocketAddr::V4(address) => {
                SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), address.port())
            }
            SocketAddr::V6(address) => {
                SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), address.port())
            }
        }
    } else {
        bind
    };
    format!("http://{address}{base_path}")
}

/// Runs maintenance on the interval from the current configuration. A short
/// poll lets a reload change the interval without waiting for the previous
/// (possibly much longer) one to elapse.
async fn run_maintenance(cache: cache::CacheManager) {
    let mut last_run: Option<Instant> = None;
    loop {
        let interval = cache.maintenance_interval();
        let wait = match last_run {
            Some(last) => interval.saturating_sub(last.elapsed()),
            None => Duration::ZERO,
        };
        if wait.is_zero() {
            if let Err(error) = cache.run_maintenance().await {
                tracing::warn!(%error, "cache maintenance pass failed");
            }
            last_run = Some(Instant::now());
        } else {
            tokio::time::sleep(wait.min(Duration::from_secs(1))).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prints_a_usable_endpoint_for_unspecified_bind_addresses() {
        let bind = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 8080);
        assert_eq!(endpoint_url(bind, "/maven"), "http://127.0.0.1:8080/maven");

        let bind = SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 8080);
        assert_eq!(endpoint_url(bind, "/maven"), "http://[::1]:8080/maven");
    }

    fn parse(toml: &str) -> Config {
        toml::from_str(toml).expect("test configuration parses")
    }

    const PLAIN: &str = r#"
[storage]
root = '/tmp/maven-haste-test'

[[repositories]]
id = 'central'
url = 'https://repo1.maven.org/maven2/'
"#;

    #[test]
    fn a_plain_configuration_needs_no_attention() {
        let config = parse(PLAIN);
        assert!(attention_items(&config).is_empty());
        let report = startup_report(&config, "http://127.0.0.1:8080/maven");
        assert!(
            report.contains("on http://127.0.0.1:8080/maven"),
            "{report}"
        );
        assert!(report.contains("1 repositories"), "{report}");
        assert!(report.contains("proxy direct"), "{report}");
        assert!(!report.contains("attention"), "{report}");
    }

    #[test]
    fn calls_out_settings_that_change_behavior() {
        let config = parse(
            r#"
[storage]
root = '/tmp/maven-haste-test'

[upstream]
offline = true

[[repositories]]
id = 'origin'
url = 'https://cdn.example/'
rules = ['!**']

[[repositories]]
id = 'lenient'
url = 'https://lenient.example/'
checksum_policy = 'warn'
cache_writes = false

[[repositories]]
id = 'narrow'
url = 'https://narrow.example/'
rules = ['!only/this/**']
"#,
        );
        let joined = attention_items(&config).join("; ");
        assert!(joined.contains("serves no paths"), "{joined}");
        assert!(joined.contains("uses checksum_policy = warn"), "{joined}");
        assert!(joined.contains("does not write to the cache"), "{joined}");
        assert!(joined.contains("offline mode"), "{joined}");
        assert!(
            !joined.contains("narrow"),
            "a rule that excludes one namespace still serves the rest: {joined}"
        );
    }

    #[test]
    fn keeps_an_explicit_bind_address_in_the_endpoint() {
        let bind = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10)), 8080);
        assert_eq!(
            endpoint_url(bind, "/maven"),
            "http://192.168.1.10:8080/maven"
        );
    }
}
