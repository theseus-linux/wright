---
id: ADR-0074
title: "HTTP Source Downloads via netune"
status: accepted
date: 2026-12-23
scope: core/network
superseded_by: null
negative_knowledge: true
---

# 0074. HTTP Source Downloads via netune

- Status: Accepted
- Date: 2026-12-23
- Deciders: Wright maintainers
- Consulted: netune maintainers
- Informed: Wright contributors

---

## Context and Problem Statement

Wright's source preparation pipeline (`wright-actions`) previously downloaded
HTTP(S) sources through `reqwest 0.12` (`blocking` + `rustls-tls`) wrapped in
`tokio::task::spawn_blocking`, creating a fresh `reqwest::blocking::Client` on
every call to `download_file`.

After Wright upgraded `gix` to `0.77`, `gix-transport 0.52.1` pulled in
`reqwest 0.13` (backed by `aws-lc-rs` and `rustls-platform-verifier`), leaving
two independent `reqwest` major versions (`0.12` and `0.13`) and two TLS
cryptography backends (`ring` and `aws-lc-rs`) in `Cargo.lock`. Meanwhile, the
blocking download path could not share HTTP/2 connections across concurrent
fetches, could not distinguish stalled streams from legitimately long large
tarball transfers, and lacked deterministic in-process mocking for retry and
mid-stream truncation tests.

## Decision Drivers

- **Owned, observable transport**: Move HTTP source downloads onto `netune`
  (`v0.1.4`, Stable tier GA) with zero-overhead L0 counters and typed
  retryability classification.
- **Native async streaming & connection reuse**: Eliminate `spawn_blocking` on
  HTTP transfers and reuse pooled HTTP/1.1 and HTTP/2 connections across a
  `Charge` session.
- **Dependency hygiene (ADR-0052)**: Remove duplicate `reqwest 0.12` + `ring`
  from the dependency graph and compile `netune` with
  `default-features = false, features = ["http2"]` so WebSocket/QUIC/HTTP/3
  parsers are excluded.
- **Zero regression for package-manager workloads**: Preserve standard
  `HTTP_PROXY` / `HTTPS_PROXY` / `ALL_PROXY` / `NO_PROXY` behavior, large
  archive downloads (>256 MiB), atomic cache writes, redirect following,
  HTML mirror-page rejection, and transient-only retries.

## Considered Options

- **Option 1: Replace HTTP downloads with `netune` (keep `gix` HTTP transport as-is)**
- **Option 2: Upgrade `wright-actions`'s direct `reqwest` dependency from `0.12` to `0.13`**
- **Option 3: Replace both HTTP downloads and `gix`'s internal HTTP transport with `netune`**

## Decision Outcome

Chosen option: **Option 1**, replacing `crates/wright-actions/src/util/download.rs`
with an async, pooled `Downloader` backed by `netune` (`v0.1.4`,
`default-features = false, features = ["http2"]`) while keeping `gix`'s built-in
HTTP transport untouched for Git operations.

Key implementation invariants:

1. **Reusable `Downloader` on `Charge`**: Shares a direct `netune::Client` and
   caches per-proxy `netune::Client` instances keyed by proxy URL.
2. **Explicit proxy & `NO_PROXY` resolution**: Implements lowercase-preferred
   `http_proxy`/`HTTP_PROXY`, `https_proxy`/`HTTPS_PROXY`,
   `all_proxy`/`ALL_PROXY`, and `no_proxy`/`NO_PROXY` (wildcard `*`, exact
   host, domain suffix without false prefix matches, `host:port`, IPv4/IPv6
   literals, and CIDR ranges). Unsupported `https://` proxy URLs fail fast with
   an actionable diagnostic rather than silently downgrading.
3. **Unbounded streaming body size & raw bytes**: Configures
   `Limits::default().with_max_body_bytes(u64::MAX)` so large source archives
   (Linux kernel, GCC, LLVM) are never truncated by `netune`'s 256 MiB default,
   and keeps `accept_encoding_gzip = false` so compressed tarballs are never
   transparently decoded before SHA-256 verification.
4. **Phase-scoped timeouts, retries, and cancellation**: Maps
   `network.download_timeout` to `connect_timeout` (capped at 30 s),
   `response_head_timeout`, and `body_idle_timeout` with `request_timeout = None`,
   catching silent stalls without aborting actively streaming large downloads.
   Wires `network.retry_count` into the downloader with bounded exponential
   backoff, numeric `Retry-After` handling, and cooperative cancellation checks
   across retry sleeps and streaming reads.
5. **Workspace MSRV & supply-chain policy**: Bumps workspace `rust-version` to
   `1.95` (matching `netune`'s MSRV) and explicitly allows
   `https://github.com/ming2k/netune` in `deny.toml`.

### Positive Consequences

- Removes `reqwest 0.12` from `Cargo.lock` and removes `ring` from the compiled
  dependency graph (`cargo tree -i ring` is empty), unifying active TLS
  cryptography on `aws-lc-rs`.
- Eliminates `spawn_blocking` overhead on HTTP downloads and enables HTTP/2
  multiplexing and keep-alive reuse across sources in a `Charge` session.
- Enables deterministic, socket-free unit tests for redirects, 5xx/mid-stream
  retries, 4xx fail-fast, and HTML mirror rejection via `netune::mock::Mock`.
- Uses `netune`'s typed `AttemptError::is_retryable()` so configuration and TLS
  certificate failures fail immediately instead of wasting retries.

### Negative Consequences

- `reqwest 0.13` remains in the transitive dependency graph via `gix-transport`
  until Git HTTP transport is decoupled.
- `rustls-platform-verifier` currently appears at two minor versions (`0.6` from
  `netune` and `0.7` from `reqwest 0.13` via `gix`).
- Workspace MSRV rises from Rust `1.89` to `1.95`.
- Note on [ADR-0035](0035-git-fetch-via-gitoxide.md): ADR-0035's original
  `gix 0.76` pin to avoid `aws-lc-rs` and `rustls-platform-verifier` was already
  superseded in practice when `gix` moved to `0.77`; adopting `netune` aligns
  with the current `aws-lc-rs` + platform-verifier posture.

## Rejected Alternatives & Negative Knowledge

### Why Upgrading Direct `reqwest` to `0.13` (Option 2) Was Discarded

Upgrading `reqwest` from `0.12` to `0.13` would deduplicate the `reqwest`/`ring`
versions with minimal diff, but it would keep Wright tied to an opaque
third-party HTTP stack without typed per-phase diagnostics, without request-level
`Mock` transport testing, and without aligning Wright onto the owned `netune`
network stack.

### Why Replacing `gix`'s Internal HTTP Transport Now (Option 3) Was Discarded

`gix` is pre-1.0 and its `gix-transport` HTTP trait surface churns across minor
releases. Writing and maintaining a custom `gix-transport` adapter around
`netune` solely to eliminate the transitive `reqwest 0.13` dependency carries
disproportionate maintenance risk for minimal immediate user-facing benefit.
Revisit only if zero-`reqwest` builds become a hard requirement or `gix`
stabilizes its custom HTTP transport extension point.
