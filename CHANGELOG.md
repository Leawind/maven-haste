# Changelog

All notable changes to this project are documented in this file.

## [Unreleased]

## [0.3.5]

### Added

- `maven-haste config client gradle` and `maven-haste config client maven` print the client-side hook with the endpoint the loaded configuration serves, so no example file has to be copied out of the source tree. `--install` writes it to the Gradle init directory or to `~/.m2/settings.xml` and refuses to overwrite an existing file, and `--url` points the hook at another address.
- Configuration files can be written in JSONC (`.jsonc`), which accepts `//` and `/* */` comments and trailing commas alongside JSON syntax. It is discovered, created by `config init --format jsonc`, validated, and hot-reloaded like the other formats.
- `[upstream].proxy_strategy` chooses how requests use the proxy list: `failover` (the default) tries the proxies in the listed order, and `round_robin` starts each request at the next proxy so concurrent downloads spread across the available proxies. An unreachable proxy still hands the request to the next one, and proxies with an open circuit are skipped.

### Fixed

- The start-up summary reports only repositories that really serve no paths, such as one whose rules exclude everything, as origin-only. A repository whose rules exclude a single namespace keeps answering every other path and is no longer described that way.
- Configuration hot reload looks up the configuration file the same way as at start-up, so replacing it with another supported format (for example renaming `maven-haste.toml` to `maven-haste.yaml`) switches to the new file without a restart. When no single configuration file can be found, the previous settings stay active.

## [0.3.4]

### Added

- `maven-haste diagnose` summarizes the recent log files without stopping the service: failures are grouped by kind and repository with the first and last occurrence, an example artifact path, and a suggested fix, and the paths that answered with a server error are listed. `--since` picks the window (one day by default) and `--json` prints the report as JSON.
- The console prints a start-up summary of the active configuration: endpoint, storage root, repository count, proxy, and the settings that differ from the defaults, such as repositories that only register their origin, checksum policies other than `fail`, repositories that do not write to the cache, and offline mode.
- A failure that deserves attention prints the kind of failure, the repository, the artifact path, the details, and what to change. The same failure is counted instead of printed again for the next five minutes, and every five minutes a summary reports the requests served, the cache hit rate, the server errors, and the failures still occurring.
- Log files record every failure with a stable kind, the repository, the artifact path, and the details, so the reason for a failing artifact outlives the request that ran into it.

### Changed

- The console no longer prints one line per request; `--verbose` shows them again. Log files still record every request with the same fields.

## [0.3.3]

### Added

- Repositories accept `checksum_policy` with the values `fail` (the default), `warn`, and `ignore`. `warn` serves content whose published checksum does not match the downloaded bytes and logs the mismatch, so a repository that publishes stale checksums stays usable; `ignore` skips checksum verification for that repository entirely.

### Changed

- A checksum mismatch now reports the mismatch itself: the `502` response body names the checksum file, the checksum it declares, and the hash of the downloaded bytes, instead of the generic upstream failure message.
- A checksum mismatch no longer counts toward the repository's circuit breaker, so one artifact with a stale published checksum cannot stop the repository from serving its other artifacts.

## [0.3.2]

### Changed

- Cache maintenance no longer pauses cache hits while it checks stored content objects, and each pass now reads only the objects that are actually present. A large cache with many legacy files therefore stays responsive, and a pass takes time proportional to the stored objects rather than the number of cached files.
- Cached artifacts are streamed from disk in larger chunks, substantially shortening the time to serve a large cached file.

## [0.3.1]

### Added

- Repositories can list several upstream URLs: set either `url` or `urls`, and requests try the listed URLs in order, moving to the next one when a URL is unreachable, rejects the request, or reports the artifact missing. Each URL has its own circuit breaker, and confirmed 404s are remembered per URL.
- `GET /api/v1/config/reload` reports the configuration hot reloads since start-up as JSON, with success and failure counters, the last successful reload, and the last failure including its error.
- Metrics now count cache hits and misses per repository and report one upstream request latency histogram per repository URL.
- `maven-haste run` hot-reloads the configuration file it started with, for YAML, YML, TOML, and JSON. Cache, upstream, circuit breaker, and repository settings apply within about a second; invalid reloads keep the previous configuration, and active downloads are not interrupted.
- `[upstream].proxy` now accepts an ordered list of proxy URLs (a single URL still works). Requests try the proxies in the listed order and hand the request to the next one when a proxy cannot be reached; each proxy has its own circuit breaker and is skipped for `circuit_breaker.recovery_timeout` after `circuit_breaker.failure_threshold` consecutive failures, then probed again.
- Added `upstream.proxy_fallback` (default `true`): when every configured proxy cannot be reached, requests retry directly instead of failing. Repositories with `use_proxy = true` and `proxy_fallback = false` keep requiring the proxies.
- `config init` and `config example` accept `--format json|yaml|toml`. Init defaults to YAML (`./maven-haste.yaml`) when neither a path nor a format is given; a path still decides its format by extension, and a `--format` that conflicts with the path's extension is rejected.
- Repositories can send custom headers, HTTP Basic credentials, or a bearer token. Values support `${ENV_VAR}` expansion, and `[upstream].ca_bundle` adds root certificates for private certificate authorities.
- `[upstream].offline` serves only cached content and fails uncached requests without contacting an upstream.
- `cache warm` prefetches Maven paths from a manifest, `cache stats --json` prints machine-readable statistics, and `cache repair` recovers from a corrupt database.
- `cache.negative_cache_permanent` optionally applies the negative TTL to immutable artifacts as well.
- Missing `.md5` checksums are generated from verified cached bytes.

### Changed

- Log output reports the client-facing endpoint at start-up, prints each request with the cache status, status code, method, duration, and size in fixed columns before the artifact path, records JSON access events as fields without a duplicated message, and names the configuration sections a reload applied.
- Default configuration discovery now rejects files of different formats across the working directory and the user configuration directory; pass `--config <PATH>` to choose one. Files of the same format still prefer the working directory.
- The upstream request latency histogram is now labeled per repository URL instead of being reported as one process-wide series; aggregate queries are unaffected.
- Store new cache bundles as SHA-256 content objects and publish all records in one SQLite transaction. Existing Maven-layout caches remain readable without a migration; maintenance collects retired objects and replaced legacy files.
- Require Rust 1.95 or later.
- Reject persistent checksum mismatches and checksum-fetch failures instead of accepting repeated content or a failed validation retry.
- Keep GitHub Actions manually triggered while checking Deno formatting in both workflows and linting all Cargo targets before publication.
- Cache hits verify only the strongest stored digest, and access counters are written in batches instead of one database write per request.
- Capacity enforcement reads least-recently-used candidates in bounded batches.
- `HEAD` requests for uncached artifacts probe upstreams with `HEAD` instead of downloading the body.
- Unreferenced content objects are collected after a grace period, and incomplete downloads are swept only after 24 hours so concurrent commands cannot interrupt active downloads.
- The container image builds from the lockfile, runs as a non-root user, exposes a health check, and is published for amd64 and arm64. Release archives now cover Linux and macOS on arm64 and publish SHA-256 checksums.

### Fixed

- Verify cached bytes before GET, HEAD, and conditional responses, including equal-length corruption; keep the verified file handle for streaming.
- Preserve old cache bundles and validators after failed refresh publication, and finish publication if the initiating request is canceled.
- Pin resumed downloads with strong ETags and If-Range; restart changed representations and reject inconsistent Content-Range responses.
- Limit upstream redirects to explicitly configured repository origins.
- Refresh generated checksums together with their source artifact, and prevent regeneration from publishing a checksum for an obsolete source.
- Refuse to overwrite release tags pointing at different commits; retries may reuse lightweight or annotated tags already pointing at the current commit.
- Log the full transport error chain for failed upstream requests instead of only reqwest's `error sending request` headline, so proxy, DNS, and TLS failures are identifiable.
- Redact proxy credentials from `config show` and proxy log messages.
- Emit one `HELP` and one `TYPE` line per Prometheus metric family and declare counters correctly.
- Evaluate `If-Modified-Since` and `If-Range` dates as HTTP dates, and require a strong validator for `If-Range`.
- Record the checksum refresh attempt even when the source returns `304 Not Modified` or fails, preventing repeated conditional requests.
- Create the internal storage directory before taking the object lock, so external temporary and database paths work on the first download.
- A single artifact larger than the configured cache limit is served without evicting the rest of the cache.
- Do not let CLI commands delete partial downloads that another process is still writing.

## [0.3.0]

### Added

- Checksum files are now fetched concurrently with the main artifact download instead of sequentially afterwards, shortening first-download latency.
- Interrupted upstream downloads now resume from the bytes already written using byte-range requests (up to three attempts per file) before the repository is skipped; upstreams that ignore ranges restart the download from scratch.
- Added `maven-haste cache stats` to print the cached file count, total size, negative entry count, and the configured size limit.
- Added a periodic background maintenance pass (`cache.maintenance_interval`, default 1m) that enforces the cache size limit even when nothing new is written and purges expired negative entries.
- Added a Prometheus metrics endpoint at `GET /api/v1/metrics` exposing cache totals, request and hit counters, bytes served, interrupted responses, and per-repository circuit breaker states in text format 0.0.4.
- CI now runs formatting, linting, and tests on Linux, Windows, and macOS.
- Each release publishes a container image to `ghcr.io/leawind/maven-haste` (tagged with the version and `latest`).

## [0.2.0]

### Added

- Added `maven-haste cache verify` to re-check every cached artifact's size and checksums, and `maven-haste cache remove-prefix` to delete all artifacts, checksums, and negative entries under a path prefix.
- Added a validation error when two repositories share one upstream URL.
- `.yml` configuration files are now discovered by default alongside `.json`, `.toml`, and `.yaml`.

### Changed

- Configuration files with unknown fields now start with a warning naming each unknown path (for example `repositories[0].telemetry`) instead of being rejected; `run`, `config check`, and `config show` report the warnings. The JSON schema keeps flagging unknown keys for editors and AI tools.
- Cache installation writes database records before renaming files into place, so an interrupted install is repaired by the next request instead of leaving untracked files. Temporary files are synced to disk before the atomic rename.
- Each cache hit now issues a single database write that updates the request counter and the access timestamp together.
- Prefix removal matches paths case-sensitively, symmetric with install-time case-conflict handling.

### Fixed

- Fixed a circuit breaker state where a canceled half-open probe request wedged the repository in half-open state until restart. A success observed while the circuit is open no longer closes it or resets its failures.
- Fixed concurrent passthrough responses on repositories with `cache_writes = false` sharing one temporary file that the first finishing response deleted.
- Fixed capacity eviction removing cached files while a response was still serving them. A cached file whose size no longer matches its record is fetched again instead of served under the record's Content-Length.
- `config check` now prepares and probes the storage layout, as promised by its help text.
- Fixed SIGTERM not triggering graceful shutdown.
- Fixed an invalid `Range` header with an inverted byte range answering 416; it is now ignored with a full 200 response, as RFC 9110 requires.

### Removed

- Removed the unused `cache.serve_stale_on_error` option; serving stale content while a refresh fails remains the unconditional behavior.

## [0.1.2]

### Added

- Enforced a repository id naming rule (lowercase ASCII letters, digits, underscores, and hyphens).
- Added per-repository `cache_writes` to stop writing new artifacts, checksums, and negative entries from a repository while previously cached content keeps being served.
- Added a per-artifact request counter to the cache database; every client request increments it for the requested path, and it is recorded but not used yet.
- Added JSON, TOML, and YAML configuration support; without `--config`, maven-haste discovers `maven-haste.json`, `maven-haste.toml`, or `maven-haste.yaml` and fails when several formats exist instead of choosing one. The parser is selected by the file extension (`json`, `yaml`, `yml`, or `toml`); unsupported or missing extensions are rejected instead of falling back to TOML.
- Added a JSON schema for the configuration; editors and AI tools can use `maven-haste.schema.json` for hints and validation, `maven-haste config schema` prints or writes it, and the `$schema` key is accepted in any format.
- `config init` and `config example` now generate a minimal, comment-free configuration (only the `$schema` key and the required keys) in the format of the target path's extension, defaulting to TOML; the in-repo example template file was removed. The generated `$schema` reference is pinned to the current release version, so editors and AI tools pick up the schema with zero setup; the version is injected instead of being hard-coded.

## [0.1.1]

### Added

- Added conditional and byte-range responses for cached artifacts.
- Added generated SHA-512 checksums and upstream SHA-512 validation.
- Added optional cache size limits with least-recently-used eviction.
- Added cache statistics, prefix removal, and integrity verification commands.
- Added manual build-tool configurations and Java and Minecraft compatibility projects.
- Added one shared Gradle Wrapper for building compatibility projects.

## [0.1.0]

### Added

- Initial release.
