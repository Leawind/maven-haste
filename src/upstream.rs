use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use reqwest::header::{
    HeaderMap, HeaderName, HeaderValue, IF_MODIFIED_SINCE, IF_NONE_MATCH, IF_RANGE, RANGE,
};
use reqwest::{Client, StatusCode, Url};
use serde::Serialize;
use sha2::{Digest as _, Sha256};
use tokio::sync::oneshot;

use crate::cache::io::to_hex;
use crate::circuit::CircuitBreaker;
use crate::config::{
    ChecksumPolicy, CircuitBreakerConfig, ProxyStrategy, RepositoryConfig, UpstreamConfig,
};
use crate::diagnostics::{FailureKind, report};
use crate::error::AppError;
use crate::routing::RouteEngine;

const MAX_ATTEMPTS: usize = 3;

/// Circuit-breaker key used inside each per-proxy circuit breaker. The
/// leading `$` is outside the repository id alphabet, so it can never collide
/// with one.
const PROXY_CIRCUIT: &str = "$proxy";

/// One configured upstream proxy with its own connection path, circuit
/// breaker, and reachability flag.
struct ProxyEgress {
    url: Url,
    client: Client,
    circuit: CircuitBreaker,
    unreachable: AtomicBool,
}

#[derive(Clone)]
pub struct UpstreamClient {
    /// Configured proxies in the listed order.
    proxies: Arc<[ProxyEgress]>,
    proxy_strategy: ProxyStrategy,
    /// Proxy that round-robin starts the next request at.
    next_proxy: Arc<AtomicUsize>,
    direct_client: Client,
    proxy_fallback: bool,
    offline: bool,
    routes: RouteEngine,
    circuits: Arc<CircuitBreaker>,
    scheduler: RequestScheduler,
    repository_headers: Arc<HashMap<String, HeaderMap>>,
}

/// Connection path for one upstream request. `Proxy(index)` selects an entry
/// from the configured proxy list.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Egress {
    Proxy(usize),
    Direct,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProxyChoice {
    Proxy,
    Direct,
}

fn proxy_choice(use_proxy: Option<bool>, has_global_proxy: bool) -> ProxyChoice {
    match use_proxy {
        Some(true) => ProxyChoice::Proxy,
        Some(false) => ProxyChoice::Direct,
        None if has_global_proxy => ProxyChoice::Proxy,
        None => ProxyChoice::Direct,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RequestPriority {
    Foreground,
    Background,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RequestMethod {
    Get,
    Head,
}

pub struct UpstreamResponse {
    response: reqwest::Response,
    permit: RequestPermit,
}

impl UpstreamResponse {
    pub(crate) fn status(&self) -> StatusCode {
        self.response.status()
    }

    pub fn headers(&self) -> &reqwest::header::HeaderMap {
        self.response.headers()
    }

    pub(crate) fn into_parts(self) -> (reqwest::Response, RequestPermit) {
        (self.response, self.permit)
    }
}

pub enum FetchResult {
    Found {
        origin: UpstreamOrigin,
        response: UpstreamResponse,
    },
    NotModified {
        origin: UpstreamOrigin,
    },
    NotFound,
    GatewayFailure,
}

/// The upstream that answered one fetch: its repository, the circuit-breaker
/// key of the URL that served, and the URL's negative-cache identity.
#[derive(Clone)]
pub struct UpstreamOrigin {
    pub repository: String,
    pub circuit: String,
    pub identity: String,
}

pub struct FetchOutcome {
    pub result: FetchResult,
    pub not_found: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct UpstreamStatus {
    pub id: String,
    pub circuit: String,
    pub failures: u32,
}

/// The URL one request is sent to, plus the artifact path it stands for.
struct FetchTarget<'a> {
    url: Url,
    relative_path: &'a str,
}

/// Extra request headers applied to a single upstream fetch: client
/// validators for a conditional refresh, or a byte offset to resume an
/// interrupted download from.
#[derive(Clone, Default)]
struct RequestExtras {
    etag: Option<String>,
    last_modified: Option<String>,
    range_from: Option<u64>,
    if_range: Option<String>,
}

#[derive(Clone)]
struct RequestScheduler {
    inner: Arc<SchedulerInner>,
}

struct SchedulerInner {
    state: Mutex<SchedulerState>,
    global_limit: usize,
    repository_limits: HashMap<String, usize>,
    foreground_priority_burst: usize,
}

#[derive(Default)]
struct SchedulerState {
    global_in_use: usize,
    repository_in_use: HashMap<String, usize>,
    foreground: VecDeque<Waiter>,
    background: VecDeque<Waiter>,
    consecutive_foreground: usize,
}

struct Waiter {
    repository: String,
    ready: oneshot::Sender<RequestPermit>,
}

pub(crate) struct RequestPermit {
    scheduler: RequestScheduler,
    repository: String,
    active: bool,
}

impl RequestScheduler {
    fn new(repositories: &[RepositoryConfig], config: &UpstreamConfig) -> Self {
        let repository_limits = repositories
            .iter()
            .map(|repository| {
                (
                    repository.id.clone(),
                    repository
                        .max_concurrency
                        .unwrap_or(config.default_repository_max_concurrency),
                )
            })
            .collect();
        Self {
            inner: Arc::new(SchedulerInner {
                state: Mutex::new(SchedulerState::default()),
                global_limit: config.max_concurrency,
                repository_limits,
                foreground_priority_burst: config.foreground_priority_burst,
            }),
        }
    }

    async fn acquire(&self, repository: &str, priority: RequestPriority) -> RequestPermit {
        let (ready, waiting) = oneshot::channel();
        {
            let mut state = self.lock_state();
            let waiter = Waiter {
                repository: repository.to_owned(),
                ready,
            };
            match priority {
                RequestPriority::Foreground => state.foreground.push_back(waiter),
                RequestPriority::Background => state.background.push_back(waiter),
            }
            self.schedule(&mut state);
        }
        waiting
            .await
            .expect("request scheduler always retains a sender for queued waiters")
    }

    fn release(&self, repository: &str) {
        let mut state = self.lock_state();
        state.global_in_use = state
            .global_in_use
            .checked_sub(1)
            .expect("global request permit count is balanced");
        let repository_in_use = state
            .repository_in_use
            .get_mut(repository)
            .expect("repository request permit count exists");
        *repository_in_use = repository_in_use
            .checked_sub(1)
            .expect("repository request permit count is balanced");
        self.schedule(&mut state);
    }

    fn schedule(&self, state: &mut SchedulerState) {
        while state.global_in_use < self.inner.global_limit {
            let foreground = self.eligible_index(&state.foreground, state);
            let background = self.eligible_index(&state.background, state);
            let selection = match (foreground, background) {
                (Some(_), Some(background_index))
                    if state.consecutive_foreground >= self.inner.foreground_priority_burst =>
                {
                    (RequestPriority::Background, background_index)
                }
                (Some(index), _) => (RequestPriority::Foreground, index),
                (None, Some(index)) => (RequestPriority::Background, index),
                (None, None) => break,
            };
            let waiter = match selection.0 {
                RequestPriority::Foreground => state.foreground.remove(selection.1),
                RequestPriority::Background => state.background.remove(selection.1),
            }
            .expect("eligible waiter index exists");

            state.global_in_use += 1;
            *state
                .repository_in_use
                .entry(waiter.repository.clone())
                .or_default() += 1;
            let permit = RequestPermit {
                scheduler: self.clone(),
                repository: waiter.repository,
                active: true,
            };
            if let Err(mut permit) = waiter.ready.send(permit) {
                permit.active = false;
                state.global_in_use -= 1;
                *state
                    .repository_in_use
                    .get_mut(&permit.repository)
                    .expect("repository request permit count exists") -= 1;
                continue;
            }
            match selection.0 {
                RequestPriority::Foreground if background.is_some() => {
                    state.consecutive_foreground += 1;
                }
                RequestPriority::Foreground | RequestPriority::Background => {
                    state.consecutive_foreground = 0;
                }
            }
        }
    }

    fn eligible_index(&self, queue: &VecDeque<Waiter>, state: &SchedulerState) -> Option<usize> {
        queue.iter().position(|waiter| {
            let limit = self
                .inner
                .repository_limits
                .get(&waiter.repository)
                .expect("configured repository has a request limit");
            state
                .repository_in_use
                .get(&waiter.repository)
                .copied()
                .unwrap_or_default()
                < *limit
        })
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, SchedulerState> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Drop for RequestPermit {
    fn drop(&mut self) {
        if self.active {
            self.scheduler.release(&self.repository);
        }
    }
}

impl UpstreamClient {
    pub fn new(
        repositories: Vec<RepositoryConfig>,
        config: &UpstreamConfig,
        circuit: &CircuitBreakerConfig,
    ) -> Result<Self, AppError> {
        let allowed_origins: Vec<_> = repositories
            .iter()
            .flat_map(|repository| repository.urls().iter().map(|url| url.origin()))
            .collect();
        let certificates = config
            .ca_bundle
            .as_deref()
            .map(load_root_certificates)
            .transpose()?
            .unwrap_or_default();
        let proxies = config
            .proxy
            .iter()
            .map(|proxy| {
                Ok(ProxyEgress {
                    url: proxy.clone(),
                    client: build_http_client(
                        config,
                        Some(proxy),
                        &allowed_origins,
                        &certificates,
                    )?,
                    circuit: CircuitBreaker::new(
                        circuit.failure_threshold,
                        circuit.recovery_timeout,
                    ),
                    unreachable: AtomicBool::new(false),
                })
            })
            .collect::<Result<Vec<_>, AppError>>()?;
        let direct_client = build_http_client(config, None, &allowed_origins, &certificates)?;
        let scheduler = RequestScheduler::new(&repositories, config);
        let repository_headers = build_repository_headers(&repositories)?;
        Ok(Self {
            proxies: proxies.into(),
            proxy_strategy: config.proxy_strategy,
            next_proxy: Arc::new(AtomicUsize::new(0)),
            direct_client,
            proxy_fallback: config.proxy_fallback,
            offline: config.offline,
            routes: RouteEngine::new(repositories),
            circuits: Arc::new(CircuitBreaker::new(
                circuit.failure_threshold,
                circuit.recovery_timeout,
            )),
            scheduler,
            repository_headers: Arc::new(repository_headers),
        })
    }

    fn client(&self, egress: Egress) -> &Client {
        match egress {
            Egress::Proxy(index) => &self.proxies[index].client,
            Egress::Direct => &self.direct_client,
        }
    }

    /// Connection paths to try for one upstream request, in order: the
    /// proxies in this request's order, then a direct connection when the
    /// fallback is enabled and the repository does not require a proxy.
    /// Proxies with an open circuit are skipped; when every proxy is skipped,
    /// only the direct connection is offered.
    fn egresses(&self, repository: &RepositoryConfig) -> Vec<Egress> {
        let order = self.proxy_order();
        match proxy_choice(repository.use_proxy, !self.proxies.is_empty()) {
            ProxyChoice::Direct => vec![Egress::Direct],
            ProxyChoice::Proxy if repository.use_proxy == Some(true) || !self.proxy_fallback => {
                order.into_iter().map(Egress::Proxy).collect()
            }
            ProxyChoice::Proxy => {
                let mut egresses: Vec<_> = order
                    .into_iter()
                    .filter(|index| self.proxies[*index].circuit.allow(PROXY_CIRCUIT))
                    .map(Egress::Proxy)
                    .collect();
                egresses.push(Egress::Direct);
                egresses
            }
        }
    }

    /// The proxy indexes in the order this request tries them. Failover keeps
    /// the configured order; round robin rotates the starting point so
    /// concurrent requests spread across the proxies.
    fn proxy_order(&self) -> Vec<usize> {
        let count = self.proxies.len();
        match self.proxy_strategy {
            ProxyStrategy::Failover => (0..count).collect(),
            ProxyStrategy::RoundRobin => {
                if count == 0 {
                    return Vec::new();
                }
                let start = self.next_proxy.fetch_add(1, Ordering::Relaxed) % count;
                (0..count).map(|offset| (start + offset) % count).collect()
            }
        }
    }

    /// Sends one upstream request through the ordered connection paths. An
    /// unreachable proxy hands the request to the next path; any other error
    /// fails immediately.
    async fn send_request(
        &self,
        repository: &RepositoryConfig,
        url: &Url,
        extras: Option<&RequestExtras>,
        method: RequestMethod,
    ) -> Result<reqwest::Response, reqwest::Error> {
        let mut last_error = None;
        for egress in self.egresses(repository) {
            let failure = match self.send_via(repository, egress, url, extras, method).await {
                Ok(response) => return Ok(response),
                Err(error) => error,
            };
            let Egress::Proxy(index) = egress else {
                return Err(failure);
            };
            if !proxy_unreachable(&failure) {
                return Err(failure);
            }
            self.note_proxy_failure(index, &failure);
            last_error = Some(failure);
        }
        Err(last_error.expect("the connection path chain is never empty"))
    }

    async fn send_via(
        &self,
        repository: &RepositoryConfig,
        egress: Egress,
        url: &Url,
        extras: Option<&RequestExtras>,
        method: RequestMethod,
    ) -> Result<reqwest::Response, reqwest::Error> {
        let client = self.client(egress);
        let mut request = match method {
            RequestMethod::Get => client.get(url.clone()),
            RequestMethod::Head => client.head(url.clone()),
        };
        if let Some(headers) = self.repository_headers.get(&repository.id) {
            request = request.headers(headers.clone());
        }
        if let Some(username) = &repository.username {
            request = request.basic_auth(username, repository.password.as_deref());
        }
        if let Some(token) = &repository.bearer_token {
            request = request.bearer_auth(token);
        }
        if let Some(extras) = extras {
            if let Some(etag) = &extras.etag {
                request = request.header(IF_NONE_MATCH, etag);
            }
            if let Some(last_modified) = &extras.last_modified {
                request = request.header(IF_MODIFIED_SINCE, last_modified);
            }
            if let Some(offset) = extras.range_from {
                request = request.header(RANGE, format!("bytes={offset}-"));
            }
            if let Some(validator) = &extras.if_range {
                request = request.header(IF_RANGE, validator);
            }
        }
        match request.send().await {
            Ok(response) => {
                if let Egress::Proxy(index) = egress {
                    self.note_proxy_success(index);
                }
                Ok(response)
            }
            Err(error) => Err(error),
        }
    }

    /// Records a proxy connection failure. After
    /// `circuit_breaker.failure_threshold` consecutive failures that proxy's
    /// circuit opens and it is skipped until
    /// `circuit_breaker.recovery_timeout` has elapsed and a probe succeeds.
    fn note_proxy_failure(&self, index: usize, error: &reqwest::Error) {
        let proxy = &self.proxies[index];
        proxy.circuit.record_failure(PROXY_CIRCUIT);
        if !proxy.circuit.is_open(PROXY_CIRCUIT) {
            tracing::debug!(
                proxy = %crate::config::redact_url(&proxy.url),
                error = %describe_error(error),
                "upstream proxy request failed; trying the next connection path"
            );
            return;
        }
        if !proxy.unreachable.swap(true, Ordering::Relaxed) {
            report(
                FailureKind::ProxyUnreachable,
                &crate::config::redact_url(&proxy.url),
                "",
                &describe_error(error),
            );
        }
    }

    fn note_proxy_success(&self, index: usize) {
        let proxy = &self.proxies[index];
        proxy.circuit.record_success(PROXY_CIRCUIT);
        if proxy.unreachable.swap(false, Ordering::Relaxed) {
            tracing::info!(
                proxy = %crate::config::redact_url(&proxy.url),
                "upstream proxy is reachable again; routing requests through it"
            );
        }
    }

    pub async fn fetch(
        &self,
        relative_path: &str,
        excluded: &HashSet<String>,
        negative: &HashSet<String>,
    ) -> FetchOutcome {
        let repositories = self
            .routes
            .candidates(relative_path)
            .into_iter()
            .filter(|repository| !excluded.contains(&repository.id))
            .cloned()
            .map(|repository| (repository, None))
            .collect();
        self.fetch_ordered(
            relative_path,
            repositories,
            RequestPriority::Foreground,
            RequestMethod::Get,
            negative,
        )
        .await
    }

    /// Probes repositories with HEAD requests, used to answer a cache miss for
    /// a client HEAD without downloading the artifact body.
    pub async fn head(
        &self,
        relative_path: &str,
        excluded: &HashSet<String>,
        negative: &HashSet<String>,
    ) -> FetchOutcome {
        let repositories = self
            .routes
            .candidates(relative_path)
            .into_iter()
            .filter(|repository| !excluded.contains(&repository.id))
            .cloned()
            .map(|repository| (repository, None))
            .collect();
        self.fetch_ordered(
            relative_path,
            repositories,
            RequestPriority::Foreground,
            RequestMethod::Head,
            negative,
        )
        .await
    }

    pub async fn refresh(
        &self,
        relative_path: &str,
        preferred: &str,
        etag: Option<&str>,
        last_modified: Option<&str>,
        excluded: &HashSet<String>,
        negative: &HashSet<String>,
    ) -> FetchOutcome {
        let mut repositories = Vec::new();
        if !excluded.contains(preferred)
            && let Some(repository) = self.routes.repository(preferred)
        {
            repositories.push((
                repository.clone(),
                Some(RequestExtras {
                    etag: etag.map(str::to_owned),
                    last_modified: last_modified.map(str::to_owned),
                    range_from: None,
                    if_range: None,
                }),
            ));
        }
        repositories.extend(
            self.routes
                .candidates(relative_path)
                .into_iter()
                .filter(|repository| {
                    repository.id != preferred && !excluded.contains(&repository.id)
                })
                .cloned()
                .map(|repository| (repository, None)),
        );
        self.fetch_ordered(
            relative_path,
            repositories,
            RequestPriority::Background,
            RequestMethod::Get,
            negative,
        )
        .await
    }

    pub async fn fetch_from(
        &self,
        repository: &str,
        relative_path: &str,
        priority: RequestPriority,
    ) -> FetchResult {
        let Some(repository) = self.routes.repository(repository).cloned() else {
            return FetchResult::GatewayFailure;
        };
        self.fetch_ordered(
            relative_path,
            vec![(repository, None)],
            priority,
            RequestMethod::Get,
            &HashSet::new(),
        )
        .await
        .result
    }

    /// Fetches `relative_path` from one repository starting at `offset`, to
    /// resume an interrupted download.
    pub async fn fetch_range(
        &self,
        repository: &str,
        relative_path: &str,
        offset: u64,
        validator: &str,
        priority: RequestPriority,
    ) -> FetchResult {
        let Some(repository) = self.routes.repository(repository).cloned() else {
            return FetchResult::GatewayFailure;
        };
        let extras = RequestExtras {
            range_from: Some(offset),
            if_range: Some(validator.to_owned()),
            ..RequestExtras::default()
        };
        self.fetch_ordered(
            relative_path,
            vec![(repository, Some(extras))],
            priority,
            RequestMethod::Get,
            &HashSet::new(),
        )
        .await
        .result
    }

    pub fn offline(&self) -> bool {
        self.offline
    }

    pub fn record_body_success(&self, repository: &str) {
        self.circuits.record_success(repository);
    }

    pub fn record_body_failure(&self, repository: &str) {
        self.circuits.record_failure(repository);
    }

    /// The checksum policy configured for one repository id; unknown ids
    /// follow the default policy.
    pub fn checksum_policy(&self, repository: &str) -> ChecksumPolicy {
        self.routes
            .repository(repository)
            .map(|repository| repository.checksum_policy)
            .unwrap_or_default()
    }

    pub fn statuses(&self) -> Vec<UpstreamStatus> {
        self.routes
            .repositories()
            .iter()
            .flat_map(|repository| {
                let url_count = repository.urls().len();
                (0..url_count).map(move |index| {
                    let key = circuit_key(&repository.id, url_count, index);
                    let status = self.circuits.status(&key);
                    UpstreamStatus {
                        id: key,
                        circuit: status.state.into(),
                        failures: status.failures,
                    }
                })
            })
            .collect()
    }

    pub fn all_candidates_negative(&self, relative_path: &str, negative: &HashSet<String>) -> bool {
        let candidates = self.routes.candidates(relative_path);
        !candidates.is_empty()
            && candidates.into_iter().all(|repository| {
                repository
                    .urls()
                    .iter()
                    .all(|url| negative.contains(&repository_identity(url)))
            })
    }

    async fn fetch_ordered(
        &self,
        relative_path: &str,
        repositories: Vec<(RepositoryConfig, Option<RequestExtras>)>,
        priority: RequestPriority,
        method: RequestMethod,
        negative: &HashSet<String>,
    ) -> FetchOutcome {
        let mut gateway_failure = false;
        let mut not_found = Vec::new();

        for (repository, extras) in repositories {
            let url_count = repository.urls().len();
            let mut answered_not_found = false;
            let mut failed = false;
            for (index, base) in repository.urls().iter().enumerate() {
                let identity = repository_identity(base);
                if negative.contains(&identity) {
                    continue;
                }
                let key = circuit_key(&repository.id, url_count, index);
                if !self.circuits.allow(&key) {
                    tracing::debug!(upstream = %key, path = relative_path, "skipping open circuit");
                    failed = true;
                    continue;
                }
                let url = match build_url(base, relative_path) {
                    Ok(url) => url,
                    Err(error) => {
                        tracing::error!(upstream = %key, %error, "failed to build upstream URL");
                        failed = true;
                        continue;
                    }
                };

                match self
                    .fetch_repository(
                        &repository,
                        &key,
                        FetchTarget { url, relative_path },
                        extras.as_ref(),
                        priority,
                        method,
                    )
                    .await
                {
                    RepositoryResult::Found(response) => {
                        return FetchOutcome {
                            result: FetchResult::Found {
                                origin: UpstreamOrigin {
                                    repository: repository.id.clone(),
                                    circuit: key,
                                    identity,
                                },
                                response,
                            },
                            not_found,
                        };
                    }
                    RepositoryResult::NotModified => {
                        self.circuits.record_success(&key);
                        return FetchOutcome {
                            result: FetchResult::NotModified {
                                origin: UpstreamOrigin {
                                    repository: repository.id.clone(),
                                    circuit: key,
                                    identity,
                                },
                            },
                            not_found,
                        };
                    }
                    RepositoryResult::NotFound => {
                        tracing::trace!(upstream = %key, path = relative_path, "upstream artifact was not found");
                        self.circuits.record_success(&key);
                        if repository.cache_writes {
                            not_found.push(identity);
                        }
                        answered_not_found = true;
                    }
                    RepositoryResult::GatewayFailure { breaker_failure } => {
                        failed = true;
                        if breaker_failure {
                            self.circuits.record_failure(&key);
                        } else {
                            self.circuits.record_success(&key);
                        }
                    }
                }
            }
            // The URLs of one repository mirror each other, so a URL that
            // answered with a 404 settles the repository's answer; only a
            // repository where every URL failed or was skipped leaves the
            // possibility that it might still serve the artifact.
            if failed && !answered_not_found {
                gateway_failure = true;
            }
        }

        let result = if gateway_failure {
            FetchResult::GatewayFailure
        } else {
            FetchResult::NotFound
        };
        FetchOutcome { result, not_found }
    }

    async fn fetch_repository(
        &self,
        repository: &RepositoryConfig,
        circuit: &str,
        target: FetchTarget<'_>,
        extras: Option<&RequestExtras>,
        priority: RequestPriority,
        method: RequestMethod,
    ) -> RepositoryResult {
        let FetchTarget { url, relative_path } = target;
        for attempt in 0..MAX_ATTEMPTS {
            let permit = self.scheduler.acquire(&repository.id, priority).await;
            let started = Instant::now();
            let response = self.send_request(repository, &url, extras, method).await;
            crate::metrics::UPSTREAM_DURATION.observe(circuit, started.elapsed());
            match response {
                Ok(response)
                    if response.status() == StatusCode::OK
                        || response.status() == StatusCode::PARTIAL_CONTENT =>
                {
                    return RepositoryResult::Found(UpstreamResponse { response, permit });
                }
                Ok(response) if response.status() == StatusCode::NOT_MODIFIED => {
                    return RepositoryResult::NotModified;
                }
                Ok(response) if response.status() == StatusCode::NOT_FOUND => {
                    return RepositoryResult::NotFound;
                }
                Ok(response)
                    if matches!(
                        response.status(),
                        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
                    ) =>
                {
                    report(
                        FailureKind::UpstreamAuth,
                        &repository.id,
                        relative_path,
                        &format!("{} from {circuit}", response.status()),
                    );
                    return RepositoryResult::GatewayFailure {
                        breaker_failure: false,
                    };
                }
                Ok(response) if response.status().is_server_error() => {
                    if attempt + 1 < MAX_ATTEMPTS {
                        tracing::debug!(upstream = %circuit, status = %response.status(), attempt = attempt + 1, "retryable upstream server error");
                    } else {
                        report(
                            FailureKind::UpstreamStatus,
                            &repository.id,
                            relative_path,
                            &format!("{} after {} attempts", response.status(), attempt + 1),
                        );
                    }
                }
                Ok(response) => {
                    report(
                        FailureKind::UpstreamUnexpectedStatus,
                        &repository.id,
                        relative_path,
                        &format!("{} from {circuit}", response.status()),
                    );
                    return RepositoryResult::GatewayFailure {
                        breaker_failure: false,
                    };
                }
                Err(error) => {
                    let error = describe_error(&error);
                    if attempt + 1 < MAX_ATTEMPTS {
                        tracing::debug!(upstream = %circuit, attempt = attempt + 1, %error, "retryable upstream request failure");
                    } else {
                        let kind = if error.contains("upstream redirect target is not configured") {
                            FailureKind::RedirectBlocked
                        } else {
                            FailureKind::UpstreamUnreachable
                        };
                        report(kind, &repository.id, relative_path, &error);
                    }
                }
            }

            drop(permit);
            if attempt + 1 < MAX_ATTEMPTS {
                tokio::time::sleep(retry_delay(attempt)).await;
            }
        }
        RepositoryResult::GatewayFailure {
            breaker_failure: true,
        }
    }
}

fn build_http_client(
    config: &UpstreamConfig,
    proxy: Option<&Url>,
    allowed_origins: &[url::Origin],
    certificates: &[reqwest::Certificate],
) -> Result<Client, AppError> {
    let allowed_origins = allowed_origins.to_vec();
    let mut builder = Client::builder()
        .connect_timeout(config.connect_timeout)
        .read_timeout(config.read_timeout)
        .redirect(reqwest::redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() >= 5 {
                attempt.error("too many upstream redirects")
            } else if allowed_origins.contains(&attempt.url().origin()) {
                attempt.follow()
            } else {
                attempt.error("upstream redirect target is not configured")
            }
        }))
        .user_agent(concat!("maven-haste/", env!("CARGO_PKG_VERSION")))
        .no_proxy();
    for certificate in certificates {
        builder = builder.add_root_certificate(certificate.clone());
    }
    if let Some(proxy) = proxy {
        let proxy = reqwest::Proxy::all(proxy.as_str()).map_err(|error| {
            AppError::Runtime(format!("failed to initialize upstream proxy: {error}"))
        })?;
        builder = builder.proxy(proxy);
    }
    builder.build().map_err(|error| {
        AppError::Runtime(format!(
            "failed to initialize upstream HTTP client: {error}"
        ))
    })
}

fn load_root_certificates(path: &Path) -> Result<Vec<reqwest::Certificate>, AppError> {
    let bytes = std::fs::read(path).map_err(|error| {
        AppError::Runtime(format!(
            "failed to read upstream CA bundle {}: {error}",
            path.display()
        ))
    })?;
    match reqwest::Certificate::from_pem_bundle(&bytes) {
        Ok(certificates) if !certificates.is_empty() => Ok(certificates),
        Ok(_) => Err(AppError::Runtime(format!(
            "upstream CA bundle {} contains no certificates",
            path.display()
        ))),
        Err(pem_error) => reqwest::Certificate::from_der(&bytes)
            .map(|certificate| vec![certificate])
            .map_err(|der_error| {
                AppError::Runtime(format!(
                    "failed to parse upstream CA bundle {}: {pem_error}; DER: {der_error}",
                    path.display()
                ))
            }),
    }
}

fn build_repository_headers(
    repositories: &[RepositoryConfig],
) -> Result<HashMap<String, HeaderMap>, AppError> {
    repositories
        .iter()
        .map(|repository| {
            let mut headers = HeaderMap::new();
            for (name, value) in &repository.headers {
                let name = HeaderName::from_bytes(name.as_bytes()).map_err(|error| {
                    AppError::Runtime(format!(
                        "repository {:?} has an invalid header name {name:?}: {error}",
                        repository.id
                    ))
                })?;
                let value = HeaderValue::from_str(value).map_err(|error| {
                    AppError::Runtime(format!(
                        "repository {:?} has an invalid value for header {name}: {error}",
                        repository.id
                    ))
                })?;
                headers.insert(name, value);
            }
            Ok((repository.id.clone(), headers))
        })
        .collect()
}

fn repository_identity(url: &Url) -> String {
    to_hex(&Sha256::digest(url.as_str().as_bytes()))
}

/// Circuit-breaker key of one upstream URL: the repository id while the
/// repository has a single URL, indexed when it has several.
fn circuit_key(repository: &str, url_count: usize, index: usize) -> String {
    if url_count == 1 {
        repository.to_owned()
    } else {
        format!("{repository}[{index}]")
    }
}

enum RepositoryResult {
    Found(UpstreamResponse),
    NotModified,
    NotFound,
    GatewayFailure { breaker_failure: bool },
}

fn build_url(base: &Url, relative_path: &str) -> Result<Url, &'static str> {
    let mut url = base.clone();
    let mut segments = url
        .path_segments_mut()
        .map_err(|_| "repository URL cannot contain path segments")?;
    segments.pop_if_empty();
    segments.extend(relative_path.split('/'));
    drop(segments);
    Ok(url)
}

fn retry_delay(attempt: usize) -> Duration {
    match attempt {
        0 => Duration::from_millis(100),
        _ => Duration::from_millis(250),
    }
}

/// Whether an error means the proxy itself could not be reached: refused,
/// unresolved, or timed out before a response arrived.
fn proxy_unreachable(error: &reqwest::Error) -> bool {
    error.is_connect() || error.is_timeout()
}

/// Renders an error with its source chain. `reqwest::Error` displays only
/// "error sending request for url (...)", which hides the transport cause
/// (refused connection, DNS failure, TLS error) that is actually actionable.
fn describe_error(error: &(dyn std::error::Error + 'static)) -> String {
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        message.push_str(": ");
        message.push_str(&cause.to_string());
        source = cause.source();
    }
    message
}

#[cfg(test)]
mod tests {
    use tokio::time::{Duration, timeout};

    use super::*;

    fn scheduler(global: usize, repository: usize, burst: usize) -> RequestScheduler {
        let repositories = vec![
            RepositoryConfig {
                id: "a".into(),
                url: Some(Url::parse("https://a.example/").unwrap()),
                urls: Vec::new(),
                use_proxy: None,
                max_concurrency: None,
                rules: Vec::new(),
                cache_writes: true,
                checksum_policy: ChecksumPolicy::default(),
                headers: Default::default(),
                username: None,
                password: None,
                bearer_token: None,
            },
            RepositoryConfig {
                id: "b".into(),
                url: Some(Url::parse("https://b.example/").unwrap()),
                urls: Vec::new(),
                use_proxy: None,
                max_concurrency: None,
                rules: Vec::new(),
                cache_writes: true,
                checksum_policy: ChecksumPolicy::default(),
                headers: Default::default(),
                username: None,
                password: None,
                bearer_token: None,
            },
        ];
        RequestScheduler::new(
            &repositories,
            &UpstreamConfig {
                max_concurrency: global,
                default_repository_max_concurrency: repository,
                foreground_priority_burst: burst,
                ..UpstreamConfig::default()
            },
        )
    }

    async fn wait_for_queues(scheduler: &RequestScheduler, foreground: usize, background: usize) {
        timeout(Duration::from_secs(1), async {
            loop {
                let matches = {
                    let state = scheduler.lock_state();
                    state.foreground.len() == foreground && state.background.len() == background
                };
                if matches {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    fn proxied_repository(use_proxy: Option<bool>) -> RepositoryConfig {
        RepositoryConfig {
            id: "a".into(),
            url: Some(Url::parse("https://a.example/").unwrap()),
            urls: Vec::new(),
            use_proxy,
            max_concurrency: None,
            rules: Vec::new(),
            cache_writes: true,
            checksum_policy: ChecksumPolicy::default(),
            headers: Default::default(),
            username: None,
            password: None,
            bearer_token: None,
        }
    }

    fn multi_url_repository() -> RepositoryConfig {
        RepositoryConfig {
            id: "central".into(),
            url: None,
            urls: vec![
                Url::parse("https://first.example/maven2/").unwrap(),
                Url::parse("https://second.example/maven2/").unwrap(),
            ],
            use_proxy: None,
            max_concurrency: None,
            rules: Vec::new(),
            cache_writes: true,
            checksum_policy: ChecksumPolicy::default(),
            headers: Default::default(),
            username: None,
            password: None,
            bearer_token: None,
        }
    }

    fn client_with(repositories: Vec<RepositoryConfig>) -> UpstreamClient {
        UpstreamClient::new(
            repositories,
            &UpstreamConfig::default(),
            &CircuitBreakerConfig::default(),
        )
        .unwrap()
    }

    #[test]
    fn names_single_url_circuits_after_the_repository() {
        assert_eq!(circuit_key("central", 1, 0), "central");
        assert_eq!(circuit_key("central", 2, 0), "central[0]");
        assert_eq!(circuit_key("central", 2, 1), "central[1]");
    }

    #[test]
    fn reports_one_circuit_per_repository_url() {
        let client = client_with(vec![multi_url_repository()]);
        let ids = client
            .statuses()
            .into_iter()
            .map(|status| status.id)
            .collect::<Vec<_>>();
        assert_eq!(ids, vec!["central[0]", "central[1]"]);
    }

    #[test]
    fn skips_urls_recorded_as_negative_and_keeps_the_rest() {
        let client = client_with(vec![multi_url_repository()]);
        let second = Url::parse("https://second.example/maven2/").unwrap();
        let negative = HashSet::from([repository_identity(&second)]);
        assert!(!client.all_candidates_negative("com/example/a.jar", &negative));

        let first = Url::parse("https://first.example/maven2/").unwrap();
        let negative = HashSet::from([repository_identity(&first), repository_identity(&second)]);
        assert!(client.all_candidates_negative("com/example/a.jar", &negative));
    }

    fn proxied_client(proxies: &[&str], proxy_fallback: bool) -> UpstreamClient {
        proxied_client_with_strategy(proxies, proxy_fallback, ProxyStrategy::Failover)
    }

    fn proxied_client_with_strategy(
        proxies: &[&str],
        proxy_fallback: bool,
        proxy_strategy: ProxyStrategy,
    ) -> UpstreamClient {
        UpstreamClient::new(
            vec![proxied_repository(None)],
            &UpstreamConfig {
                proxy: proxies
                    .iter()
                    .map(|proxy| Url::parse(proxy).unwrap())
                    .collect(),
                proxy_fallback,
                proxy_strategy,
                ..UpstreamConfig::default()
            },
            &CircuitBreakerConfig::default(),
        )
        .unwrap()
    }

    #[test]
    fn connects_directly_without_a_configured_proxy() {
        let client = proxied_client(&[], true);
        assert_eq!(
            client.egresses(&proxied_repository(None)),
            vec![Egress::Direct]
        );
    }

    #[test]
    fn offers_a_direct_fallback_when_proxies_are_configured() {
        let client = proxied_client(&["http://127.0.0.1:9/"], true);
        assert_eq!(
            client.egresses(&proxied_repository(None)),
            vec![Egress::Proxy(0), Egress::Direct]
        );
    }

    #[test]
    fn tries_proxies_in_the_configured_order() {
        let client = proxied_client(&["http://127.0.0.1:8/", "http://127.0.0.1:9/"], true);
        assert_eq!(
            client.egresses(&proxied_repository(None)),
            vec![Egress::Proxy(0), Egress::Proxy(1), Egress::Direct]
        );
    }

    #[test]
    fn tries_the_next_proxy_while_one_circuit_is_open() {
        let client = proxied_client(&["http://127.0.0.1:8/", "http://127.0.0.1:9/"], true);
        for _ in 0..CircuitBreakerConfig::default().failure_threshold {
            client.proxies[0].circuit.record_failure(PROXY_CIRCUIT);
        }
        assert_eq!(
            client.egresses(&proxied_repository(None)),
            vec![Egress::Proxy(1), Egress::Direct],
            "an open proxy circuit must be skipped while later proxies are still tried"
        );
    }

    #[test]
    fn round_robin_rotates_the_starting_proxy() {
        let client = proxied_client_with_strategy(
            &[
                "http://127.0.0.1:8/",
                "http://127.0.0.1:9/",
                "http://127.0.0.1:10/",
            ],
            true,
            ProxyStrategy::RoundRobin,
        );
        let repository = proxied_repository(None);
        assert_eq!(
            client.egresses(&repository),
            vec![
                Egress::Proxy(0),
                Egress::Proxy(1),
                Egress::Proxy(2),
                Egress::Direct
            ]
        );
        assert_eq!(
            client.egresses(&repository),
            vec![
                Egress::Proxy(1),
                Egress::Proxy(2),
                Egress::Proxy(0),
                Egress::Direct
            ]
        );
        assert_eq!(
            client.egresses(&repository),
            vec![
                Egress::Proxy(2),
                Egress::Proxy(0),
                Egress::Proxy(1),
                Egress::Direct
            ]
        );
        assert_eq!(
            client.egresses(&repository),
            vec![
                Egress::Proxy(0),
                Egress::Proxy(1),
                Egress::Proxy(2),
                Egress::Direct
            ],
            "the rotation wraps around"
        );
    }

    #[test]
    fn round_robin_skips_proxies_with_an_open_circuit() {
        let client = proxied_client_with_strategy(
            &[
                "http://127.0.0.1:8/",
                "http://127.0.0.1:9/",
                "http://127.0.0.1:10/",
            ],
            true,
            ProxyStrategy::RoundRobin,
        );
        let repository = proxied_repository(None);
        for _ in 0..CircuitBreakerConfig::default().failure_threshold {
            client.proxies[1].circuit.record_failure(PROXY_CIRCUIT);
        }
        assert_eq!(
            client.egresses(&repository),
            vec![Egress::Proxy(0), Egress::Proxy(2), Egress::Direct]
        );
        assert_eq!(
            client.egresses(&repository),
            vec![Egress::Proxy(2), Egress::Proxy(0), Egress::Direct],
            "the rotation keeps going around the open proxy"
        );
    }

    #[test]
    fn round_robin_keeps_the_proxies_when_the_fallback_is_disabled() {
        let client = proxied_client_with_strategy(
            &["http://127.0.0.1:8/", "http://127.0.0.1:9/"],
            false,
            ProxyStrategy::RoundRobin,
        );
        let repository = proxied_repository(None);
        assert_eq!(
            client.egresses(&repository),
            vec![Egress::Proxy(0), Egress::Proxy(1)]
        );
        assert_eq!(
            client.egresses(&repository),
            vec![Egress::Proxy(1), Egress::Proxy(0)]
        );
    }

    #[test]
    fn goes_direct_when_every_proxy_circuit_is_open() {
        let client = proxied_client(&["http://127.0.0.1:8/", "http://127.0.0.1:9/"], true);
        for proxy in client.proxies.iter() {
            for _ in 0..CircuitBreakerConfig::default().failure_threshold {
                proxy.circuit.record_failure(PROXY_CIRCUIT);
            }
        }
        assert_eq!(
            client.egresses(&proxied_repository(None)),
            vec![Egress::Direct],
            "open proxy circuits must not be tried again before they recover"
        );
    }

    #[test]
    fn keeps_requiring_the_proxy_when_the_fallback_is_disabled() {
        let client = proxied_client(&["http://127.0.0.1:9/"], false);
        assert_eq!(
            client.egresses(&proxied_repository(None)),
            vec![Egress::Proxy(0)]
        );
    }

    #[test]
    fn keeps_trying_every_proxy_when_the_repository_demands_it() {
        let client = proxied_client(&["http://127.0.0.1:8/", "http://127.0.0.1:9/"], true);
        for _ in 0..CircuitBreakerConfig::default().failure_threshold {
            client.proxies[0].circuit.record_failure(PROXY_CIRCUIT);
        }
        assert_eq!(
            client.egresses(&proxied_repository(Some(true))),
            vec![Egress::Proxy(0), Egress::Proxy(1)],
            "a repository that requires the proxy must try every proxy without a direct fallback"
        );
    }

    #[test]
    fn connects_directly_when_the_repository_disables_the_proxy() {
        let client = proxied_client(&["http://127.0.0.1:9/"], true);
        assert_eq!(
            client.egresses(&proxied_repository(Some(false))),
            vec![Egress::Direct]
        );
    }

    #[test]
    fn skips_the_proxy_while_its_circuit_is_open() {
        let client = proxied_client(&["http://127.0.0.1:9/"], true);
        let repository = proxied_repository(None);
        for _ in 0..CircuitBreakerConfig::default().failure_threshold {
            client.proxies[0].circuit.record_failure(PROXY_CIRCUIT);
        }
        assert_eq!(
            client.egresses(&repository),
            vec![Egress::Direct],
            "an open proxy circuit must not be tried again before it recovers"
        );
    }

    #[tokio::test]
    async fn describes_the_transport_cause_hidden_by_reqwest() {
        let error = reqwest::Client::new()
            .get("http://127.0.0.1:1/")
            .send()
            .await
            .expect_err("port 1 has no listener to answer the request");
        let described = describe_error(&error);
        assert!(
            described.starts_with("error sending request"),
            "unexpected rendering: {described}"
        );
        assert!(
            described.to_lowercase().contains("connect"),
            "the transport cause is missing from the message: {described}"
        );
    }

    #[test]
    fn rejects_an_invalid_ca_bundle() {
        let directory = tempfile::TempDir::new().unwrap();
        let path = directory.path().join("ca.pem");
        std::fs::write(&path, b"not a certificate").unwrap();
        let error = match UpstreamClient::new(
            vec![proxied_repository(None)],
            &UpstreamConfig {
                ca_bundle: Some(path),
                ..UpstreamConfig::default()
            },
            &CircuitBreakerConfig::default(),
        ) {
            Ok(_) => panic!("an invalid CA bundle must be rejected"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("CA bundle"));
    }

    #[test]
    fn resolves_proxy_choice() {
        assert_eq!(proxy_choice(Some(true), true), ProxyChoice::Proxy);
        assert_eq!(proxy_choice(Some(true), false), ProxyChoice::Proxy);
        assert_eq!(proxy_choice(Some(false), true), ProxyChoice::Direct);
        assert_eq!(proxy_choice(Some(false), false), ProxyChoice::Direct);
        assert_eq!(proxy_choice(None, true), ProxyChoice::Proxy);
        assert_eq!(proxy_choice(None, false), ProxyChoice::Direct);
    }

    #[test]
    fn appends_and_encodes_artifact_path() {
        let base = Url::parse("https://repo.example/maven2/").unwrap();
        let url = build_url(&base, "com/example/a b/1.0/a b-1.0.jar").unwrap();
        assert_eq!(
            url.as_str(),
            "https://repo.example/maven2/com/example/a%20b/1.0/a%20b-1.0.jar"
        );
    }

    #[tokio::test]
    async fn prioritizes_foreground_without_starving_background() {
        let scheduler = scheduler(1, 1, 2);
        let held = scheduler.acquire("a", RequestPriority::Foreground).await;

        let background = {
            let scheduler = scheduler.clone();
            tokio::spawn(async move { scheduler.acquire("a", RequestPriority::Background).await })
        };
        wait_for_queues(&scheduler, 0, 1).await;
        let first = {
            let scheduler = scheduler.clone();
            tokio::spawn(async move { scheduler.acquire("a", RequestPriority::Foreground).await })
        };
        wait_for_queues(&scheduler, 1, 1).await;
        let second = {
            let scheduler = scheduler.clone();
            tokio::spawn(async move { scheduler.acquire("a", RequestPriority::Foreground).await })
        };
        wait_for_queues(&scheduler, 2, 1).await;
        let third = {
            let scheduler = scheduler.clone();
            tokio::spawn(async move { scheduler.acquire("a", RequestPriority::Foreground).await })
        };
        wait_for_queues(&scheduler, 3, 1).await;

        drop(held);
        let first = timeout(Duration::from_secs(1), first)
            .await
            .unwrap()
            .unwrap();
        assert!(!background.is_finished());
        drop(first);
        let second = timeout(Duration::from_secs(1), second)
            .await
            .unwrap()
            .unwrap();
        assert!(!background.is_finished());
        drop(second);
        let background = timeout(Duration::from_secs(1), background)
            .await
            .unwrap()
            .unwrap();
        assert!(!third.is_finished());
        drop(background);
        drop(
            timeout(Duration::from_secs(1), third)
                .await
                .unwrap()
                .unwrap(),
        );
    }

    #[tokio::test]
    async fn canceled_waiter_does_not_leak_capacity() {
        let scheduler = scheduler(1, 1, 2);
        let held = scheduler.acquire("a", RequestPriority::Foreground).await;
        let waiting = {
            let scheduler = scheduler.clone();
            tokio::spawn(async move { scheduler.acquire("a", RequestPriority::Foreground).await })
        };
        wait_for_queues(&scheduler, 1, 0).await;
        waiting.abort();
        assert!(waiting.await.is_err());
        drop(held);

        let permit = timeout(
            Duration::from_secs(1),
            scheduler.acquire("a", RequestPriority::Foreground),
        )
        .await
        .unwrap();
        drop(permit);
    }

    #[tokio::test]
    async fn skips_blocked_repository_without_head_of_line_blocking() {
        let scheduler = scheduler(2, 1, 2);
        let held = scheduler.acquire("a", RequestPriority::Foreground).await;
        let blocked = {
            let scheduler = scheduler.clone();
            tokio::spawn(async move { scheduler.acquire("a", RequestPriority::Foreground).await })
        };
        wait_for_queues(&scheduler, 1, 0).await;

        let other = timeout(
            Duration::from_secs(1),
            scheduler.acquire("b", RequestPriority::Foreground),
        )
        .await
        .unwrap();
        assert!(!blocked.is_finished());
        drop(other);
        drop(held);
        drop(blocked.await.unwrap());
    }
}
