use std::collections::HashMap;
use std::net::IpAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use http::{Method, StatusCode, header};
use netune::{Client, HttpProtocol, Limits, Proxy, RequestHead, Target};
use tokio::io::{AsyncWriteExt, BufWriter};

use crate::error::{Diagnostic, Result, WrightError};
use crate::util::progress;
use wright_package::compression as compress;

const DEFAULT_MAX_ATTEMPTS: u32 = 3;
const MAX_REDIRECTS: u8 = 10;
const MAX_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_BASE_RETRY_DELAY: Duration = Duration::from_millis(250);
const MAX_BACKOFF_DELAY: Duration = Duration::from_secs(5);
const MAX_RETRY_AFTER_DELAY: Duration = Duration::from_secs(30);
const WRITE_BUFFER_CAPACITY: usize = 64 * 1024;

/// Reusable, proxy-aware asynchronous HTTP(S) downloader backed by `netune`.
///
/// Shares connection pools (including HTTP/2 multiplexing over TLS) across
/// downloads within a [`crate::builder::fetch::Fetcher`] session while
/// respecting standard `HTTP_PROXY` / `HTTPS_PROXY` / `ALL_PROXY` / `NO_PROXY`
/// environment variables, `network.retry_count`, exponential backoff with
/// `Retry-After` support, and cooperative cancellation.
#[derive(Clone)]
pub struct Downloader {
    inner: Arc<DownloaderInner>,
}

struct DownloaderInner {
    timeout: Duration,
    max_attempts: u32,
    base_retry_delay: Duration,
    direct_client: Client,
    proxy_clients: Mutex<HashMap<String, Client>>,
    proxy_env: ProxyEnv,
}

impl Downloader {
    /// Construct a downloader using the process proxy environment variables
    /// and the default attempt budget.
    pub fn new(timeout_secs: u64) -> Self {
        Self::with_retries(timeout_secs, DEFAULT_MAX_ATTEMPTS)
    }

    /// Construct a downloader with explicit timeout and attempt count
    /// (`network.retry_count`).
    pub fn with_retries(timeout_secs: u64, retry_count: u32) -> Self {
        Self::with_proxy_env(timeout_secs, retry_count, ProxyEnv::from_env())
    }

    fn with_proxy_env(timeout_secs: u64, retry_count: u32, proxy_env: ProxyEnv) -> Self {
        let timeout = Duration::from_secs(timeout_secs.max(1));
        let direct_client = build_client(timeout, None, MAX_REDIRECTS, u64::MAX);
        Self::with_clients(timeout, retry_count, proxy_env, direct_client)
    }

    /// One HTTPS repository object. Resolve its proxy here so every route
    /// uses the same byte ceiling and never follows a redirect.
    pub(crate) fn for_repository(
        network: &crate::config::NetworkConfig,
        url: &str,
        limit: u64,
    ) -> Result<Self> {
        let timeout = Duration::from_secs(network.download_timeout.max(1));
        let proxy = ProxyEnv::from_env()
            .proxy_for_url(url)
            .map(Proxy::parse)
            .transpose()
            .map_err(|e| WrightError::context("invalid repository proxy", e))?;
        let client = build_client(timeout, proxy, 0, limit);
        Ok(Self::with_clients(
            timeout,
            network.retry_count,
            ProxyEnv::default(),
            client,
        ))
    }

    fn with_clients(
        timeout: Duration,
        retry_count: u32,
        proxy_env: ProxyEnv,
        direct_client: Client,
    ) -> Self {
        Self {
            inner: Arc::new(DownloaderInner {
                timeout,
                max_attempts: retry_count.max(1),
                base_retry_delay: DEFAULT_BASE_RETRY_DELAY,
                direct_client,
                proxy_clients: Mutex::new(HashMap::new()),
                proxy_env,
            }),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_mock_transport(&self, mock: netune::mock::Mock) -> Self {
        let config = self.inner.direct_client.config().clone();
        Self::with_client(5, 1, Client::with_transport(mock, config))
    }

    #[cfg(test)]
    fn with_client(timeout_secs: u64, retry_count: u32, client: Client) -> Self {
        Self {
            inner: Arc::new(DownloaderInner {
                timeout: Duration::from_secs(timeout_secs.max(1)),
                max_attempts: retry_count.max(1),
                base_retry_delay: Duration::ZERO,
                direct_client: client,
                proxy_clients: Mutex::new(HashMap::new()),
                proxy_env: ProxyEnv::default(),
            }),
        }
    }

    /// Download `url` into `dest` atomically.
    ///
    /// For HTTP(S) downloads, data is streamed into a temporary file in `dest`'s
    /// parent directory and atomically renamed into place on completion, so
    /// interrupted transfers never leave partial files in the source cache.
    /// Transient transport errors, 5xx, 408, and 429 responses are retried up to
    /// `max_attempts` times with exponential backoff (honouring numeric
    /// `Retry-After` headers); configuration errors, TLS verification failures,
    /// permanent 4xx responses, and HTML mirror-selection pages fail immediately.
    pub async fn download_file(&self, url: &str, dest: &Path, scope: &str) -> Result<()> {
        if crate::cancellation::is_cancelled() {
            return Err(WrightError::Cancelled);
        }

        let label = progress::source_label(url);
        // Announce the fetch before any network or filesystem operation so a
        // failed attempt still records a fetch span in the ledger/live deck.
        let span = crate::cli_span!("Fetching", "{} ({})", label, scope);

        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(|error| {
                WrightError::diagnostic_with_source(
                    fetch_diagnostic(&label)
                        .note("could not create the source cache directory")
                        .help("check cache-directory permissions"),
                    error,
                )
            })?;
        }

        if let Some(path_str) = url.strip_prefix("file://") {
            let src_path = Path::new(path_str).to_path_buf();
            let dest_owned = dest.to_path_buf();
            let label_owned = label.clone();
            return tokio::task::spawn_blocking(move || {
                copy_local_file_source(&src_path, &dest_owned, &label_owned)
            })
            .await
            .map_err(|e| WrightError::context("local file copy join", e))?;
        }

        let (parsed_target, path) = Target::from_url(url).map_err(|error| {
            WrightError::diagnostic_with_source(
                fetch_diagnostic(&label)
                    .note(format!("invalid source URL `{url}`"))
                    .help("use a valid http://, https://, or file:// URL"),
                error,
            )
        })?;
        let target = parsed_target.with_protocol(HttpProtocol::Auto);
        let client = self.client_for_url(url, &label)?;

        let max_attempts = self.inner.max_attempts;
        let mut last_err: Option<WrightError> = None;
        for attempt in 1..=max_attempts {
            if crate::cancellation::is_cancelled() {
                return Err(WrightError::Cancelled);
            }
            match try_download_http(&client, &target, &path, url, dest, &span).await {
                Ok(()) => return Ok(()),
                Err(Attempt::Fatal(e)) => return Err(e),
                Err(Attempt::Transient { error, retry_after }) => {
                    if attempt < max_attempts {
                        let delay =
                            compute_retry_delay(self.inner.base_retry_delay, attempt, retry_after);
                        tracing::warn!(
                            "{} ({}/{}); retrying in {}ms…",
                            crate::util::diagnostic::flatten_error_causes(&error),
                            attempt,
                            max_attempts,
                            delay.as_millis()
                        );
                        sleep_cancellable(delay).await?;
                    }
                    last_err = Some(error);
                }
            }
        }
        Err(last_err.expect("max_attempts >= 1"))
    }

    /// Fetch a small bounded HTTPS resource into memory without following redirects.
    /// Returns `Ok(None)` strictly on HTTP 404 when `allow_not_found` is true.
    pub(crate) async fn fetch_optional_bytes(
        &self,
        url: &str,
        max_bytes: u64,
        allow_not_found: bool,
    ) -> Result<Option<Vec<u8>>> {
        if crate::cancellation::is_cancelled() {
            return Err(WrightError::Cancelled);
        }
        let label = progress::source_label(url);
        let (parsed_target, path) = Target::from_url(url).map_err(|error| {
            WrightError::diagnostic_with_source(
                fetch_diagnostic(&label).note(format!("invalid URL `{url}`")),
                error,
            )
        })?;
        let target = parsed_target.with_protocol(HttpProtocol::Auto);
        let client = self.client_for_url(url, &label)?;

        let max_attempts = self.inner.max_attempts;
        let mut last_err: Option<WrightError> = None;
        for attempt in 1..=max_attempts {
            if crate::cancellation::is_cancelled() {
                return Err(WrightError::Cancelled);
            }
            match try_fetch_bytes(&client, &target, &path, url, max_bytes, allow_not_found).await {
                Ok(data) => return Ok(data),
                Err(Attempt::Fatal(e)) => return Err(e),
                Err(Attempt::Transient { error, retry_after }) => {
                    if attempt < max_attempts {
                        let delay =
                            compute_retry_delay(self.inner.base_retry_delay, attempt, retry_after);
                        sleep_cancellable(delay).await?;
                    }
                    last_err = Some(error);
                }
            }
        }
        Err(last_err.expect("max_attempts >= 1"))
    }

    fn client_for_url(&self, url: &str, label: &str) -> Result<Client> {
        let Some(proxy_url) = self.inner.proxy_env.proxy_for_url(url) else {
            return Ok(self.inner.direct_client.clone());
        };

        let mut cache = self
            .inner
            .proxy_clients
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(client) = cache.get(proxy_url) {
            return Ok(client.clone());
        }

        let proxy = Proxy::parse(proxy_url).map_err(|error| {
            WrightError::diagnostic_with_source(
                fetch_diagnostic(label)
                    .note(format!("invalid or unsupported proxy URL `{proxy_url}`"))
                    .help(
                        "check HTTP_PROXY, HTTPS_PROXY, and ALL_PROXY (http:// and socks5:// are supported)",
                    ),
                error,
            )
        })?;
        let client = build_client(self.inner.timeout, Some(proxy), MAX_REDIRECTS, u64::MAX);
        cache.insert(proxy_url.to_string(), client.clone());
        Ok(client)
    }
}

fn build_client(timeout: Duration, proxy: Option<Proxy>, redirects: u8, max_bytes: u64) -> Client {
    let connect_timeout = timeout.min(MAX_CONNECT_TIMEOUT);
    // Source archives (Linux kernel, GCC, LLVM, etc.) routinely exceed netune's
    // 256 MiB default body limit. Data is streamed straight to disk so removing
    // the decoded-body cap does not bound-break memory.
    // `accept_encoding_gzip` stays disabled (netune default) so compressed
    // tarballs are never transparently decoded before sha256 verification.
    let limits = Limits::default().with_max_body_bytes(max_bytes);
    let mut builder = Client::builder()
        .user_agent(format!(
            "wright/{} (Linux; {})",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::ARCH
        ))
        .http2(true)
        .max_redirects(redirects)
        .limits(limits)
        .connect_timeout(Some(connect_timeout))
        .response_head_timeout(Some(timeout))
        .body_idle_timeout(Some(timeout))
        // Do not impose a fixed total-transfer wall-clock cap on actively
        // streaming large source archives; stalled connections are caught by
        // `connect_timeout`, `response_head_timeout`, and `body_idle_timeout`.
        .request_timeout(None);

    if let Some(proxy) = proxy {
        builder = builder.proxy(proxy);
    }

    builder.build()
}

fn copy_local_file_source(src_path: &Path, dest: &Path, label: &str) -> Result<()> {
    if !src_path.exists() {
        return Err(WrightError::diagnostic(
            fetch_diagnostic(label)
                .location(src_path)
                .note("the local source path does not exist")
                .help("fix the source path in plan.toml"),
        ));
    }

    if src_path.is_dir() {
        compress::create_tar_zst(src_path, dest).map_err(|error| {
            WrightError::diagnostic_with_source(
                fetch_diagnostic(label)
                    .location(src_path)
                    .note("could not archive the local source directory"),
                error,
            )
        })?;
    } else {
        std::fs::copy(src_path, dest).map_err(|error| {
            WrightError::diagnostic_with_source(
                fetch_diagnostic(label)
                    .location(src_path)
                    .note("could not copy the local source into the cache"),
                error,
            )
        })?;
    }
    Ok(())
}

/// Outcome of a single download attempt that failed.
enum Attempt {
    /// Transient (connection drop, timeout, 5xx, rate-limit) — worth a retry.
    Transient {
        error: WrightError,
        retry_after: Option<Duration>,
    },
    /// Permanent (4xx, redirect page, TLS/config error, cancellation, local disk error) — retrying cannot help.
    Fatal(WrightError),
}

async fn try_fetch_bytes(
    client: &Client,
    target: &Target,
    path: &str,
    url: &str,
    max_bytes: u64,
    allow_not_found: bool,
) -> std::result::Result<Option<Vec<u8>>, Attempt> {
    let label = progress::source_label(url);
    let head = RequestHead::new(Method::GET, path);
    let mut response = match client.request(target, head, None).await {
        Ok(resp) => resp,
        Err(error) => {
            let retryable = error.is_retryable();
            let wrapped = WrightError::diagnostic_with_source(
                fetch_diagnostic(&label).note(format!("cannot reach {url}")),
                error,
            );
            return Err(if retryable {
                Attempt::Transient {
                    error: wrapped,
                    retry_after: None,
                }
            } else {
                Attempt::Fatal(wrapped)
            });
        }
    };
    let status = response.head.status;
    if allow_not_found && status == StatusCode::NOT_FOUND {
        response.body.abandon();
        return Ok(None);
    }
    if status != StatusCode::OK {
        let retry_after = parse_retry_after(response.head.headers.get(header::RETRY_AFTER));
        response.body.abandon();
        let message = WrightError::diagnostic(
            fetch_diagnostic(&label).note(format!("HTTP {status} for {url}")),
        );
        return Err(
            if status.is_server_error()
                || status == StatusCode::REQUEST_TIMEOUT
                || status == StatusCode::TOO_MANY_REQUESTS
            {
                Attempt::Transient {
                    error: message,
                    retry_after,
                }
            } else {
                Attempt::Fatal(message)
            },
        );
    }
    if let Some(len) = response
        .head
        .headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        && len > max_bytes
    {
        response.body.abandon();
        return Err(Attempt::Fatal(WrightError::ValidationError(format!(
            "response for {url} exceeds {max_bytes} bytes"
        ))));
    }
    let mut buf = Vec::new();
    loop {
        if crate::cancellation::is_cancelled() {
            response.body.abandon();
            return Err(Attempt::Fatal(WrightError::Cancelled));
        }
        match response.body.next_chunk().await {
            Ok(Some(chunk)) => {
                if (buf.len() as u64).saturating_add(chunk.len() as u64) > max_bytes {
                    response.body.abandon();
                    return Err(Attempt::Fatal(WrightError::ValidationError(format!(
                        "response for {url} exceeds {max_bytes} bytes"
                    ))));
                }
                buf.extend_from_slice(&chunk);
            }
            Ok(None) => return Ok(Some(buf)),
            Err(error) => {
                let retryable = error.is_retryable();
                let wrapped = WrightError::diagnostic_with_source(
                    fetch_diagnostic(&label).note(format!("stream interrupted for {url}")),
                    error,
                );
                return Err(if retryable {
                    Attempt::Transient {
                        error: wrapped,
                        retry_after: None,
                    }
                } else {
                    Attempt::Fatal(wrapped)
                });
            }
        }
    }
}

async fn try_download_http(
    client: &Client,
    target: &Target,
    path: &str,
    url: &str,
    dest: &Path,
    span: &tracing::Span,
) -> std::result::Result<(), Attempt> {
    let label = progress::source_label(url);
    let head = RequestHead::new(Method::GET, path);
    let mut response = match client.request(target, head, None).await {
        Ok(resp) => resp,
        Err(error) => {
            let retryable = error.is_retryable();
            let code = error.diagnostic().code;
            tracing::debug!(
                event = "download.request_failed",
                url = %url,
                diagnostic_code = %code,
                retryable,
                "HTTP request failed"
            );
            let wrapped = WrightError::diagnostic_with_source(
                fetch_diagnostic(&label).note(format!("cannot reach {url}")),
                error,
            );
            return Err(if retryable {
                Attempt::Transient {
                    error: wrapped,
                    retry_after: None,
                }
            } else {
                Attempt::Fatal(wrapped)
            });
        }
    };

    let status = response.head.status;
    if !status.is_success() {
        let retry_after = parse_retry_after(response.head.headers.get(header::RETRY_AFTER));
        response.body.abandon();
        let message = WrightError::diagnostic(
            fetch_diagnostic(&label)
                .note(format!("HTTP {status} for {url}"))
                .help("check that the source URL exists and is reachable"),
        );
        // Retry only on server errors and rate-limiting; 4xx is permanent.
        return Err(
            if status.is_server_error()
                || status == StatusCode::REQUEST_TIMEOUT
                || status == StatusCode::TOO_MANY_REQUESTS
            {
                Attempt::Transient {
                    error: message,
                    retry_after,
                }
            } else {
                Attempt::Fatal(message)
            },
        );
    }

    // Reject HTML responses — this usually means the server returned a
    // redirect/mirror-selection page instead of the actual file (common
    // with SourceForge prdownloads URLs). This won't change on retry.
    if let Some(content_type) = response.head.headers.get(header::CONTENT_TYPE)
        && let Ok(content_type) = content_type.to_str()
        && content_type.to_ascii_lowercase().contains("text/html")
    {
        response.body.abandon();
        return Err(Attempt::Fatal(WrightError::diagnostic(
            fetch_diagnostic(&label)
                .note(format!("{url} returned an HTML page, not a file"))
                .help("use a direct download URL, not a mirror-selection page"),
        )));
    }

    let total_size = response
        .head
        .headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0);
    progress::record_bytes(span, 0, total_size);

    // Write to a temporary file in the same directory, then rename on success.
    // Local filesystem failures are fatal — a retry of the network won't help.
    let dest_dir = dest.parent().unwrap_or(Path::new("."));
    let tmp_file = tempfile::NamedTempFile::new_in(dest_dir).map_err(|error| {
        response.body.abandon();
        Attempt::Fatal(WrightError::diagnostic_with_source(
            fetch_diagnostic(&label)
                .note("could not create a temporary file in the cache directory")
                .help("check cache-directory permissions"),
            error,
        ))
    })?;
    let std_file = tmp_file.as_file().try_clone().map_err(|error| {
        response.body.abandon();
        Attempt::Fatal(WrightError::diagnostic_with_source(
            fetch_diagnostic(&label).note("could not open the temporary download file"),
            error,
        ))
    })?;
    let mut writer =
        BufWriter::with_capacity(WRITE_BUFFER_CAPACITY, tokio::fs::File::from_std(std_file));

    let mut downloaded: u64 = 0;
    loop {
        if crate::cancellation::is_cancelled() {
            response.body.abandon();
            return Err(Attempt::Fatal(WrightError::Cancelled));
        }
        let chunk = match response.body.next_chunk().await {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break,
            Err(error) => {
                let retryable = error.is_retryable();
                tracing::debug!(
                    event = "download.body_failed",
                    url = %url,
                    downloaded,
                    retryable,
                    diagnostic_code = %error.diagnostic().code,
                    "HTTP response stream interrupted"
                );
                let wrapped = WrightError::diagnostic_with_source(
                    fetch_diagnostic(&label)
                        .note(format!("connection interrupted while fetching {url}")),
                    error,
                );
                return Err(if retryable {
                    Attempt::Transient {
                        error: wrapped,
                        retry_after: None,
                    }
                } else {
                    Attempt::Fatal(wrapped)
                });
            }
        };

        writer.write_all(&chunk).await.map_err(|error| {
            response.body.abandon();
            Attempt::Fatal(WrightError::diagnostic_with_source(
                fetch_diagnostic(&label).note("could not write the downloaded file to the cache"),
                error,
            ))
        })?;

        downloaded += chunk.len() as u64;
        progress::record_bytes(span, downloaded, total_size);
    }

    writer.flush().await.map_err(|error| {
        Attempt::Fatal(WrightError::diagnostic_with_source(
            fetch_diagnostic(&label).note("could not flush the downloaded file to the cache"),
            error,
        ))
    })?;
    drop(writer);

    // Atomically move the completed download into place.
    tmp_file.persist(dest).map_err(|error| {
        Attempt::Fatal(WrightError::diagnostic_with_source(
            fetch_diagnostic(&label).note("could not move the downloaded file into place"),
            error.error,
        ))
    })?;

    tracing::debug!(
        event = "download.complete",
        url = %url,
        status = status.as_u16(),
        bytes = downloaded,
        "HTTP download finished"
    );

    Ok(())
}

fn fetch_diagnostic(label: &str) -> Diagnostic {
    Diagnostic::new(format!("failed to fetch `{label}`"))
        .help("check the source URL, network connectivity, and cache-directory permissions")
}

/// Parse a numeric `Retry-After` header (delta-seconds, RFC 9110 §10.2.3),
/// clamped to `MAX_RETRY_AFTER_DELAY`.
fn parse_retry_after(value: Option<&http::HeaderValue>) -> Option<Duration> {
    let raw = value?.to_str().ok()?.trim();
    let secs = raw.parse::<u64>().ok()?;
    Some(Duration::from_secs(secs).min(MAX_RETRY_AFTER_DELAY))
}

/// Compute retry delay: honour server `Retry-After` when present (bounded),
/// otherwise exponential backoff `base * 2^(attempt - 1)` capped at `MAX_BACKOFF_DELAY`.
fn compute_retry_delay(base: Duration, attempt: u32, retry_after: Option<Duration>) -> Duration {
    if base.is_zero() {
        return Duration::ZERO;
    }
    if let Some(server_delay) = retry_after {
        return server_delay.min(MAX_RETRY_AFTER_DELAY);
    }
    let shift = attempt.saturating_sub(1).min(10);
    let factor = 1u32 << shift;
    base.saturating_mul(factor).min(MAX_BACKOFF_DELAY)
}

async fn sleep_cancellable(delay: Duration) -> Result<()> {
    if delay.is_zero() {
        return Ok(());
    }
    let deadline = tokio::time::Instant::now() + delay;
    let poll_step = Duration::from_millis(50);
    loop {
        if crate::cancellation::is_cancelled() {
            return Err(WrightError::Cancelled);
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Ok(());
        }
        tokio::time::sleep((deadline - now).min(poll_step)).await;
    }
}

// ------------------------------------------------------------------
// Environment proxy & NO_PROXY resolution
// ------------------------------------------------------------------

/// Parsed snapshot of standard proxy environment variables.
#[derive(Debug, Default, Clone)]
struct ProxyEnv {
    http_proxy: Option<String>,
    https_proxy: Option<String>,
    all_proxy: Option<String>,
    no_proxy: Vec<NoProxyRule>,
}

impl ProxyEnv {
    fn from_env() -> Self {
        Self::from_vars(
            read_non_empty_env(&["http_proxy", "HTTP_PROXY"]),
            read_non_empty_env(&["https_proxy", "HTTPS_PROXY"]),
            read_non_empty_env(&["all_proxy", "ALL_PROXY"]),
            read_non_empty_env(&["no_proxy", "NO_PROXY"]).as_deref(),
        )
    }

    fn from_vars(
        http_proxy: Option<String>,
        https_proxy: Option<String>,
        all_proxy: Option<String>,
        no_proxy: Option<&str>,
    ) -> Self {
        let no_proxy = no_proxy.map(parse_no_proxy).unwrap_or_default();
        Self {
            http_proxy,
            https_proxy,
            all_proxy,
            no_proxy,
        }
    }

    fn proxy_for_url(&self, url: &str) -> Option<&str> {
        let (scheme, host, port) = split_url_host_port(url)?;
        if self.is_bypassed(&host, port) {
            return None;
        }
        match scheme {
            "http" => self.http_proxy.as_deref().or(self.all_proxy.as_deref()),
            "https" => self.https_proxy.as_deref().or(self.all_proxy.as_deref()),
            _ => None,
        }
    }

    fn is_bypassed(&self, host: &str, port: u16) -> bool {
        let host_lower = host.trim_end_matches('.').to_ascii_lowercase();
        let host_ip = host_lower.parse::<IpAddr>().ok();
        self.no_proxy
            .iter()
            .any(|rule| rule.matches(&host_lower, host_ip, port))
    }
}

fn read_non_empty_env(names: &[&str]) -> Option<String> {
    for name in names {
        if let Ok(val) = std::env::var(name) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

#[derive(Debug, Clone)]
enum NoProxyRule {
    Wildcard,
    Cidr { network: IpAddr, prefix_len: u8 },
    Host { pattern: String, port: Option<u16> },
}

impl NoProxyRule {
    fn matches(&self, host_lower: &str, host_ip: Option<IpAddr>, port: u16) -> bool {
        match self {
            Self::Wildcard => true,
            Self::Cidr {
                network,
                prefix_len,
            } => host_ip.is_some_and(|ip| ip_in_cidr(ip, *network, *prefix_len)),
            Self::Host {
                pattern,
                port: rule_port,
            } => {
                if let Some(expected_port) = rule_port
                    && *expected_port != port
                {
                    return false;
                }
                if host_lower == pattern {
                    return true;
                }
                // Domain suffix match: `example.com`, `.example.com`, and `*.example.com`
                // all match `sub.example.com` without matching `notexample.com`.
                host_ip.is_none()
                    && host_lower
                        .strip_suffix(pattern.as_str())
                        .is_some_and(|prefix| prefix.ends_with('.'))
            }
        }
    }
}

fn parse_no_proxy(raw: &str) -> Vec<NoProxyRule> {
    let mut rules = Vec::new();
    for entry in raw.split(',') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        if entry == "*" {
            rules.push(NoProxyRule::Wildcard);
            continue;
        }
        if let Some((ip_str, prefix_str)) = entry.split_once('/')
            && let (Ok(network), Ok(prefix_len)) =
                (ip_str.parse::<IpAddr>(), prefix_str.parse::<u8>())
        {
            let max_prefix = match network {
                IpAddr::V4(_) => 32,
                IpAddr::V6(_) => 128,
            };
            if prefix_len <= max_prefix {
                rules.push(NoProxyRule::Cidr {
                    network,
                    prefix_len,
                });
                continue;
            }
        }
        let (host_part, port) = split_host_and_optional_port(entry);
        let pattern = host_part
            .strip_prefix("*.")
            .unwrap_or(host_part)
            .trim_start_matches('.')
            .trim_end_matches('.')
            .to_ascii_lowercase();
        if !pattern.is_empty() {
            rules.push(NoProxyRule::Host { pattern, port });
        }
    }
    rules
}

fn split_url_host_port(url: &str) -> Option<(&str, String, u16)> {
    let (scheme, rest) = url.split_once("://")?;
    let authority = match rest.find(['/', '?', '#']) {
        Some(idx) => &rest[..idx],
        None => rest,
    };
    let authority = match authority.rsplit_once('@') {
        Some((_, hostport)) => hostport,
        None => authority,
    };
    if authority.is_empty() {
        return None;
    }
    let default_port = match scheme {
        "https" => 443,
        "http" => 80,
        _ => return None,
    };
    let (host, port) = split_host_and_optional_port(authority);
    if host.is_empty() {
        return None;
    }
    Some((scheme, host.to_string(), port.unwrap_or(default_port)))
}

fn split_host_and_optional_port(raw: &str) -> (&str, Option<u16>) {
    if let Some(after_bracket) = raw.strip_prefix('[')
        && let Some((ipv6, rest)) = after_bracket.split_once(']')
    {
        let port = rest.strip_prefix(':').and_then(|p| p.parse::<u16>().ok());
        return (ipv6, port);
    }
    // Bare IPv6 literal without brackets has multiple colons.
    if raw.matches(':').count() > 1 {
        return (raw, None);
    }
    if let Some((host, port_str)) = raw.rsplit_once(':')
        && let Ok(port) = port_str.parse::<u16>()
    {
        return (host, Some(port));
    }
    (raw, None)
}

fn ip_in_cidr(ip: IpAddr, network: IpAddr, prefix_len: u8) -> bool {
    match (ip, network) {
        (IpAddr::V4(ip), IpAddr::V4(net)) => {
            if prefix_len == 0 {
                return true;
            }
            let mask = u32::MAX
                .checked_shl(32 - u32::from(prefix_len))
                .unwrap_or(0);
            (u32::from(ip) & mask) == (u32::from(net) & mask)
        }
        (IpAddr::V6(ip), IpAddr::V6(net)) => {
            if prefix_len == 0 {
                return true;
            }
            let mask = u128::MAX
                .checked_shl(128 - u32::from(prefix_len))
                .unwrap_or(0);
            (u128::from(ip) & mask) == (u128::from(net) & mask)
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use netune::ClientConfig;
    use netune::mock::{Matcher, Mock, MockResponse};

    fn mock_downloader(mock: &Mock) -> Downloader {
        mock_downloader_with_retries(mock, DEFAULT_MAX_ATTEMPTS)
    }

    fn mock_downloader_with_retries(mock: &Mock, retries: u32) -> Downloader {
        let config = ClientConfig::default()
            .with_user_agent("wright/test")
            .with_max_redirects(MAX_REDIRECTS)
            .with_limits(Limits::default().with_max_body_bytes(u64::MAX))
            .with_request_timeout(None);
        let client = Client::with_transport(mock.clone(), config);
        Downloader::with_client(5, retries, client)
    }

    fn diagnostic_notes(err: &WrightError) -> String {
        match err {
            WrightError::Diagnostic(diag) => diag.diagnostic.notes.join("\n"),
            other => other.to_string(),
        }
    }

    #[test]
    fn proxy_env_respects_scheme_fallback_and_no_proxy_rules() {
        let env = ProxyEnv::from_vars(
            Some("http://http-proxy.local:8080".into()),
            Some("http://https-proxy.local:8443".into()),
            Some("socks5://fallback.local:1080".into()),
            Some(
                "localhost, .internal.example, *.wildcard.example, corp.test:8443, 127.0.0.0/8, 10.20.0.0/16, [::1]:9000, fd00::/8",
            ),
        );

        assert_eq!(
            env.proxy_for_url("http://mirror.example.org/pkg.tar.gz"),
            Some("http://http-proxy.local:8080")
        );
        assert_eq!(
            env.proxy_for_url("https://mirror.example.org/pkg.tar.gz"),
            Some("http://https-proxy.local:8443")
        );
        // Query/fragment without trailing slash must not corrupt authority parsing.
        assert_eq!(
            env.proxy_for_url("https://internal.example?token=abc"),
            None
        );
        assert_eq!(env.proxy_for_url("https://internal.example#frag"), None);

        // Exact, suffix, wildcard-prefix, port-scoped, IPv4/IPv6 CIDR bypasses.
        assert_eq!(env.proxy_for_url("http://localhost:8080/a"), None);
        assert_eq!(env.proxy_for_url("https://internal.example/a"), None);
        assert_eq!(env.proxy_for_url("https://sub.internal.example/a"), None);
        assert_eq!(env.proxy_for_url("https://a.wildcard.example/a"), None);
        assert_eq!(env.proxy_for_url("https://wildcard.example/a"), None);
        // Must not false-match a different registrable domain sharing a suffix.
        assert_eq!(
            env.proxy_for_url("https://notinternal.example/a"),
            Some("http://https-proxy.local:8443")
        );
        assert_eq!(
            env.proxy_for_url("https://notwildcard.example/a"),
            Some("http://https-proxy.local:8443")
        );
        assert_eq!(env.proxy_for_url("https://corp.test:8443/a"), None);
        assert_eq!(
            env.proxy_for_url("https://corp.test/a"),
            Some("http://https-proxy.local:8443")
        );
        assert_eq!(env.proxy_for_url("http://127.0.0.1:9999/a"), None);
        assert_eq!(env.proxy_for_url("http://10.20.5.4/a"), None);
        assert_eq!(
            env.proxy_for_url("http://10.21.5.4/a"),
            Some("http://http-proxy.local:8080")
        );
        assert_eq!(env.proxy_for_url("http://[::1]:9000/a"), None);
        assert_eq!(
            env.proxy_for_url("http://[::1]:9001/a"),
            Some("http://http-proxy.local:8080")
        );
        assert_eq!(env.proxy_for_url("http://[fd12::1]/a"), None);

        // ALL_PROXY fallback when scheme-specific proxy is absent.
        let fallback_only = ProxyEnv::from_vars(
            None,
            None,
            Some("socks5://fallback.local:1080".into()),
            None,
        );
        assert_eq!(
            fallback_only.proxy_for_url("https://mirror.example.org/a"),
            Some("socks5://fallback.local:1080")
        );

        // Wildcard bypasses everything.
        let wildcard = ProxyEnv::from_vars(
            Some("http://proxy.local:8080".into()),
            None,
            None,
            Some("*"),
        );
        assert_eq!(wildcard.proxy_for_url("http://example.org/a"), None);
    }

    #[test]
    fn retry_backoff_and_retry_after_are_bounded() {
        let base = Duration::from_millis(250);
        assert_eq!(
            compute_retry_delay(base, 1, None),
            Duration::from_millis(250)
        );
        assert_eq!(
            compute_retry_delay(base, 2, None),
            Duration::from_millis(500)
        );
        assert_eq!(
            compute_retry_delay(base, 3, None),
            Duration::from_millis(1000)
        );
        assert_eq!(compute_retry_delay(base, 10, None), MAX_BACKOFF_DELAY);

        // Numeric Retry-After overrides exponential backoff and is clamped.
        assert_eq!(
            parse_retry_after(Some(&http::HeaderValue::from_static("7"))),
            Some(Duration::from_secs(7))
        );
        assert_eq!(
            parse_retry_after(Some(&http::HeaderValue::from_static("999"))),
            Some(MAX_RETRY_AFTER_DELAY)
        );
        assert_eq!(
            parse_retry_after(Some(&http::HeaderValue::from_static(
                "Wed, 21 Oct 2015 07:28:00 GMT"
            ))),
            None
        );
        assert_eq!(
            compute_retry_delay(base, 1, Some(Duration::from_secs(4))),
            Duration::from_secs(4)
        );
    }

    #[tokio::test]
    async fn https_proxy_url_fails_fast_with_diagnostic() {
        let env = ProxyEnv::from_vars(
            None,
            Some("https://tls-proxy.local:8443".into()),
            None,
            None,
        );
        let downloader = Downloader::with_proxy_env(5, DEFAULT_MAX_ATTEMPTS, env);
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("archive.tar.xz");

        let err = downloader
            .download_file("https://mirror.example.org/archive.tar.xz", &dest, "demo")
            .await
            .expect_err("https proxy URL must be rejected loudly");
        let notes = diagnostic_notes(&err);
        assert!(
            notes.contains("invalid or unsupported proxy URL"),
            "unexpected diagnostic notes: {notes}"
        );
        assert!(!dest.exists());
    }

    #[tokio::test]
    async fn mock_streams_chunks_and_persists_atomically() {
        let mock = Mock::new();
        mock.on(Matcher::get("/pkg-1.0.tar.zst")).reply(
            MockResponse::new(StatusCode::OK)
                .header("content-length", "16")
                .chunks(["hello", "-", "streaming", "!"]),
        );

        let downloader = mock_downloader(&mock);
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("pkg-1.0.tar.zst");

        downloader
            .download_file("http://mirror.test/pkg-1.0.tar.zst", &dest, "demo")
            .await
            .unwrap();

        assert_eq!(std::fs::read(&dest).unwrap(), b"hello-streaming!");
        let calls = mock.calls();
        assert_eq!(calls.len(), 1);
        let ua = calls[0]
            .headers
            .get(header::USER_AGENT)
            .and_then(|v| v.to_str().ok());
        assert_eq!(ua, Some("wright/test"));
        // Only the final destination file should remain in the cache directory.
        let entries: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries.len(), 1);
    }

    #[tokio::test]
    async fn mock_follows_redirects_and_preserves_bytes() {
        let mock = Mock::new();
        mock.on(Matcher::get("/latest.tar.gz"))
            .reply(MockResponse::redirect(
                StatusCode::FOUND,
                "http://cdn.test/files/pkg-2.0.tar.gz",
            ));
        mock.on(Matcher::get("/files/pkg-2.0.tar.gz"))
            .reply(MockResponse::ok("redirected-payload"));

        let downloader = mock_downloader(&mock);
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("pkg-2.0.tar.gz");

        downloader
            .download_file("http://mirror.test/latest.tar.gz", &dest, "demo")
            .await
            .unwrap();

        assert_eq!(std::fs::read(&dest).unwrap(), b"redirected-payload");
        assert_eq!(mock.calls().len(), 2);
    }

    #[tokio::test]
    async fn mock_respects_configured_retry_count() {
        let mock = Mock::new();
        mock.on(Matcher::get("/flaky.tar.gz"))
            .reply(MockResponse::new(StatusCode::SERVICE_UNAVAILABLE));

        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("flaky.tar.gz");

        let single = mock_downloader_with_retries(&mock, 1);
        assert!(
            single
                .download_file("http://mirror.test/flaky.tar.gz", &dest, "demo")
                .await
                .is_err()
        );
        assert_eq!(mock.calls().len(), 1);

        let mock2 = Mock::new();
        mock2
            .on(Matcher::get("/flaky.tar.gz"))
            .reply_once(MockResponse::new(StatusCode::TOO_MANY_REQUESTS).header("retry-after", "0"))
            .reply_once(MockResponse::new(StatusCode::SERVICE_UNAVAILABLE))
            .reply_once(MockResponse::new(StatusCode::GATEWAY_TIMEOUT))
            .reply(MockResponse::ok("fourth-attempt-ok"));
        let four = mock_downloader_with_retries(&mock2, 4);
        four.download_file("http://mirror.test/flaky.tar.gz", &dest, "demo")
            .await
            .unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"fourth-attempt-ok");
        assert_eq!(mock2.calls().len(), 4);
    }

    #[tokio::test]
    async fn mock_retries_mid_stream_drop_and_leaves_no_partial_file() {
        let mock = Mock::new();
        mock.on(Matcher::get("/cut.tar.gz"))
            .reply_once(
                MockResponse::new(StatusCode::OK)
                    .chunks(["part1", "part2"])
                    .fail_after_chunks(1, std::io::ErrorKind::ConnectionReset),
            )
            .reply(MockResponse::ok("complete-body"));

        let downloader = mock_downloader(&mock);
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("cut.tar.gz");

        downloader
            .download_file("http://mirror.test/cut.tar.gz", &dest, "demo")
            .await
            .unwrap();

        assert_eq!(std::fs::read(&dest).unwrap(), b"complete-body");
        assert_eq!(mock.calls().len(), 2);

        // When all retries fail mid-stream, destination must not be created.
        let failing_mock = Mock::new();
        failing_mock.on(Matcher::get("/always-cut.tar.gz")).reply(
            MockResponse::new(StatusCode::OK)
                .chunks(["partial"])
                .fail_after_chunks(1, std::io::ErrorKind::ConnectionReset),
        );
        let failing = mock_downloader(&failing_mock);
        let dest2 = tmp.path().join("always-cut.tar.gz");
        assert!(
            failing
                .download_file("http://mirror.test/always-cut.tar.gz", &dest2, "demo")
                .await
                .is_err()
        );
        assert!(!dest2.exists());
        assert_eq!(failing_mock.calls().len(), DEFAULT_MAX_ATTEMPTS as usize);
    }

    #[tokio::test]
    async fn mock_fails_fast_on_404_without_retrying() {
        let mock = Mock::new();
        mock.on(Matcher::get("/missing.tar.gz"))
            .reply(MockResponse::new(StatusCode::NOT_FOUND));

        let downloader = mock_downloader(&mock);
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("missing.tar.gz");

        let err = downloader
            .download_file("http://mirror.test/missing.tar.gz", &dest, "demo")
            .await
            .expect_err("404 must fail");
        let notes = diagnostic_notes(&err);
        assert!(
            notes.contains("404"),
            "unexpected diagnostic notes: {notes}"
        );
        assert!(!dest.exists());
        assert_eq!(mock.calls().len(), 1, "404 must not be retried");
    }

    #[tokio::test]
    async fn mock_rejects_html_mirror_page_case_insensitively_without_retrying() {
        let mock = Mock::new();
        mock.on(Matcher::get("/mirror.tar.gz")).reply(
            MockResponse::ok("<html><body>Select mirror</body></html>")
                .header("content-type", "TEXT/HTML; charset=UTF-8"),
        );

        let downloader = mock_downloader(&mock);
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("mirror.tar.gz");

        let err = downloader
            .download_file("http://mirror.test/mirror.tar.gz", &dest, "demo")
            .await
            .expect_err("HTML response must be rejected");
        let notes = diagnostic_notes(&err);
        assert!(
            notes.contains("HTML page"),
            "unexpected diagnostic notes: {notes}"
        );
        assert!(!dest.exists());
        assert_eq!(mock.calls().len(), 1, "HTML page must not be retried");
    }

    #[tokio::test]
    async fn mock_enforces_response_head_and_body_idle_timeouts() {
        // Response head timeout triggers and retries.
        let head_mock = Mock::new();
        head_mock
            .on(Matcher::get("/slow-head.bin"))
            .reply_once(MockResponse::ok("late").delay_head(Duration::from_millis(120)))
            .reply(MockResponse::ok("fast-head"));

        let head_cfg = ClientConfig::default()
            .with_response_head_timeout(Some(Duration::from_millis(30)))
            .with_body_idle_timeout(Some(Duration::from_secs(5)))
            .with_request_timeout(None);
        let head_dl =
            Downloader::with_client(1, 2, Client::with_transport(head_mock.clone(), head_cfg));
        let tmp = tempfile::tempdir().unwrap();
        let dest1 = tmp.path().join("slow-head.bin");
        head_dl
            .download_file("http://mirror.test/slow-head.bin", &dest1, "demo")
            .await
            .unwrap();
        assert_eq!(std::fs::read(&dest1).unwrap(), b"fast-head");
        assert_eq!(head_mock.calls().len(), 2);

        // Body idle timeout triggers mid-stream and retries cleanly.
        let body_mock = Mock::new();
        body_mock
            .on(Matcher::get("/slow-body.bin"))
            .reply_once(
                MockResponse::new(StatusCode::OK)
                    .chunks(["a", "b"])
                    .delay_chunks(Duration::from_millis(120)),
            )
            .reply(MockResponse::ok("fast-body"));

        let body_cfg = ClientConfig::default()
            .with_response_head_timeout(Some(Duration::from_secs(5)))
            .with_body_idle_timeout(Some(Duration::from_millis(30)))
            .with_request_timeout(None);
        let body_dl =
            Downloader::with_client(1, 2, Client::with_transport(body_mock.clone(), body_cfg));
        let dest2 = tmp.path().join("slow-body.bin");
        body_dl
            .download_file("http://mirror.test/slow-body.bin", &dest2, "demo")
            .await
            .unwrap();
        assert_eq!(std::fs::read(&dest2).unwrap(), b"fast-body");
        assert_eq!(body_mock.calls().len(), 2);
    }

    #[tokio::test]
    async fn loopback_truncated_content_length_retries_and_never_persists_partial() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();

        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let n = counter.fetch_add(1, Ordering::SeqCst);
                let mut req_buf = [0u8; 1024];
                let _ = stream.read(&mut req_buf);
                if n == 0 {
                    // Claim 100 bytes, send only 5, then close socket.
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\nshort",
                    );
                } else {
                    let body = b"full-valid-payload";
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(body);
                }
            }
        });

        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("truncated.bin");
        let downloader = Downloader::with_proxy_env(5, 2, ProxyEnv::default());
        downloader
            .download_file(
                &format!("http://127.0.0.1:{port}/truncated.bin"),
                &dest,
                "demo",
            )
            .await
            .unwrap();

        assert_eq!(std::fs::read(&dest).unwrap(), b"full-valid-payload");
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn file_url_copies_file_and_archives_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let src_file = tmp.path().join("src.bin");
        std::fs::write(&src_file, b"local-bytes").unwrap();
        let dest_file = tmp.path().join("out/copied.bin");

        let downloader = Downloader::new(5);
        downloader
            .download_file(
                &format!("file://{}", src_file.display()),
                &dest_file,
                "demo",
            )
            .await
            .unwrap();
        assert_eq!(std::fs::read(&dest_file).unwrap(), b"local-bytes");

        let src_dir = tmp.path().join("src-dir");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::write(src_dir.join("hello.txt"), b"hi").unwrap();
        let dest_archive = tmp.path().join("out/dir.tar.zst");

        downloader
            .download_file(
                &format!("file://{}", src_dir.display()),
                &dest_archive,
                "demo",
            )
            .await
            .unwrap();
        assert!(dest_archive.exists());
        assert!(std::fs::metadata(&dest_archive).unwrap().len() > 0);
    }
}
