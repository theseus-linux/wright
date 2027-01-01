use figment::{
    Figment,
    providers::{Env, Format, Toml},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub mod error;
pub use error::{ConfigError, Result};

/// The release clock is part of the build environment and cache identity.
pub const SOURCE_DATE_EPOCH: &str = "SOURCE_DATE_EPOCH";

/// SquashFS stores unsigned 32-bit Unix seconds. Reject values that would
/// otherwise change the clock between the build and the final image.
pub fn parse_source_date_epoch(value: &str) -> Result<u32> {
    value
        .parse::<u32>()
        .ok()
        .filter(|_| value.bytes().all(|b| b.is_ascii_digit()))
        .ok_or_else(|| {
            ConfigError::Message("SOURCE_DATE_EPOCH must be an integer from 0 to 4294967295".into())
        })
}

/// Prefix of configuration environment variables.
const ENV_PREFIX: &str = "WRIGHT_";

/// Separator between section and key in a configuration environment
/// variable: `WRIGHT_GENERAL__PLANS_DIR` sets `general.plans_dir`. A double
/// underscore keeps keys that contain `_` intact, and variables without it
/// (`WRIGHT_LOG`, `WRIGHT_ROOT`, ...) are not configuration.
const ENV_NESTING: &str = "__";

#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct GlobalConfig {
    #[serde(default = "default_general")]
    pub general: GeneralConfig,
    #[serde(default)]
    pub build: BuildConfig,
    #[serde(default)]
    pub network: NetworkConfig,
    /// Opt-in prebuilt package source, pinned independently of plan sync.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary: Option<BinaryRepository>,
    /// Ordered declarative plan repositories (ADR-0070). When non-empty,
    /// takes precedence over `general.plans_dir` and `general.extra_plans_dirs`.
    #[serde(default)]
    pub repos: Vec<RepoConfig>,
}

/// Binary package repository source (ADR-0084, ADR-0088).
///
/// Supports two mutually exclusive selection modes:
/// - **Pinned mode**: `release = "<64-hex>"` locks to one immutable release ID.
/// - **Channel mode**: `channel = "stable"` + `trust_root = "/path/to/root.json"`
///   enables signed TUF-v1 discovery via `wright sync --binary` with root rotation,
///   revocation, expiry (anti-freeze), and monotonic sequence (anti-rollback) checks.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BinaryRepository {
    pub repo: String,
    pub base: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust_root: Option<PathBuf>,
    /// A distribution can require its base package to be present on the target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub require_plan: Option<String>,
}

/// A declarative plan repository entry (`[[repos]]`, ADR-0070).
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RepoConfig {
    /// Unique repository identifier (`^[a-z0-9][a-z0-9._-]*$`).
    pub name: String,
    /// Local filesystem directory holding this repository's plans and folios.
    pub path: PathBuf,
    /// Optional remote synchronization configuration. When omitted, the
    /// repository is purely local and skipped by `wright sync`.
    #[serde(default)]
    pub sync: Option<RepoSyncConfig>,
}

/// Remote synchronization settings for a `[[repos]]` entry (ADR-0070, ADR-0087).
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RepoSyncConfig {
    /// Synchronization backend (`"git"`).
    #[serde(rename = "type", default = "default_sync_kind")]
    pub kind: RepoSyncKind,
    /// Remote repository URL (`https://`, `ssh://`, `file://`, or local path; plaintext
    /// `http://` and `git://` require `allow_insecure_transport = true`).
    pub url: String,
    /// Branch, tag, or commit hash to track. Defaults to `"main"`.
    #[serde(rename = "ref", default = "default_sync_ref")]
    pub git_ref: String,
    /// Shallow fetch depth. Defaults to `1`; set `0` for full history.
    #[serde(default = "default_sync_depth")]
    pub depth: u32,
    /// Require `https://` transport exclusively (rejects `ssh://`, `file://`, local paths, etc.).
    #[serde(default)]
    pub require_https: bool,
    /// Explicitly allow plaintext network transports (`http://`, `git://`).
    #[serde(default)]
    pub allow_insecure_transport: bool,
    /// Require an OpenSSH `SSHSIG` Ed25519 commit signature from an authorized signer.
    /// Automatically implied when `allowed_signers` or `allowed_signers_file` is configured.
    #[serde(default)]
    pub verify_signatures: bool,
    /// Authorized Ed25519 public keys (`ssh-ed25519 AAAA...` or `ed25519:<64-hex>`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_signers: Vec<String>,
    /// Optional path to a file listing authorized Ed25519 signers (OpenSSH allowed_signers format).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_signers_file: Option<PathBuf>,
    /// Refuse non-fast-forward updates on managed checkouts (prevents remote rollback).
    #[serde(default)]
    pub require_fast_forward: bool,
}

impl Default for RepoSyncConfig {
    fn default() -> Self {
        Self {
            kind: default_sync_kind(),
            url: String::new(),
            git_ref: default_sync_ref(),
            depth: default_sync_depth(),
            require_https: false,
            allow_insecure_transport: false,
            verify_signatures: false,
            allowed_signers: Vec::new(),
            allowed_signers_file: None,
            require_fast_forward: false,
        }
    }
}

impl RepoSyncConfig {
    /// Whether this repository must verify cryptographic commit signatures before activation.
    pub fn requires_signature_verification(&self) -> bool {
        self.verify_signatures
            || !self.allowed_signers.is_empty()
            || self.allowed_signers_file.is_some()
    }
}

#[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum RepoSyncKind {
    Git,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct GeneralConfig {
    #[serde(default = "default_arch")]
    pub arch: String,
    /// Primary plan repository root: `repo.toml`, `plans/`, and `folios/`
    /// (ADR-0066, ADR-0067).
    #[serde(default = "default_plans_dir")]
    pub plans_dir: PathBuf,
    /// Additional plan repository roots consulted after `plans_dir`, in
    /// order. Relative paths are resolved against the working directory at
    /// runtime.
    #[serde(default)]
    pub extra_plans_dirs: Vec<PathBuf>,
    #[serde(default = "default_packages_dir")]
    pub packages_dir: PathBuf,
    #[serde(default = "default_store_dir")]
    pub store_dir: PathBuf,
    #[serde(default = "default_source_dir")]
    pub source_dir: PathBuf,
    #[serde(default = "default_db_path")]
    pub db_path: PathBuf,
    #[serde(default = "default_logs_dir")]
    pub logs_dir: PathBuf,
    /// Machine-local audit ledger: per-plan build-cost records
    /// (`<plan>/builds.jsonl`) and plan-source snapshots
    /// (`<plan>/snapshots/`). Deliberately NOT under `plans_dir`: the ledger
    /// records facts about this machine, while plans are portable source.
    /// Writes are best-effort and never fail a build or deploy.
    #[serde(default = "default_ledger_dir")]
    pub ledger_dir: PathBuf,
    #[serde(default = "default_executors_dir")]
    pub executors_dir: PathBuf,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct BuildConfig {
    #[serde(default = "default_work_dir")]
    pub work_dir: PathBuf,
    #[serde(default = "default_isolation")]
    pub default_isolation: String,
    #[serde(default)]
    pub ccache: bool,
    #[serde(default)]
    pub memory_limit: Option<u64>,
    #[serde(default)]
    pub cpu_time_limit: Option<u64>,
    #[serde(default)]
    pub timeout: Option<u64>,
    /// Static per-isolation compiler thread budget. When set, overrides the
    /// dynamic `total_cpus / active_isolations` calculation in the scheduler.
    /// When unset, the scheduler divides CPUs evenly across active isolations.
    #[serde(default)]
    pub nproc_per_isolation: Option<u32>,
    /// Hard cap on the number of CPU cores wright will use in total.
    /// Limits both the parallel isolation count and the dynamic NPROC budget.
    /// Unset = use all available CPUs.
    #[serde(default)]
    pub max_cpus: Option<usize>,
    /// Plans exempted from cascade-rebuild expansion when using `--rdeps`.
    /// These are treated as stable base toolchain parts whose reverse-dependents
    /// should not be rebuilt automatically. Override in `config.toml` if your
    /// distribution uses different package names.
    #[serde(default = "default_stable_toolchain")]
    pub stable_toolchain: Vec<String>,
    /// Inhibit reverse-dependency rebuilds when the updated package's physical
    /// ABI probe proves backward compatibility. Defaults to true.
    #[serde(default = "default_true")]
    pub inhibit_abi_rebuild: bool,
    /// Optional isolated build sysroot used as the OverlayFS lower layer instead
    /// of the host `/`. Enables clean self-hosted builds without host `/etc/ld.so.cache`
    /// or `/usr` bleed. Mutually exclusive with `target_sysroot`.
    #[serde(default)]
    pub sysroot: Option<PathBuf>,
    /// Optional read-only target sysroot mounted at `/sysroot` inside host-tool
    /// isolation (`WRIGHT_SYSROOT=/sysroot`), enabling cross-libc bootstrapping
    /// with host compilers while targeting a separate root. Mutually exclusive
    /// with `sysroot`.
    #[serde(default)]
    pub target_sysroot: Option<PathBuf>,
    /// Declarative build environment injected into every pipeline stage (e.g.
    /// `CC = "clang"`, `LD = "ld.lld"`, `CFLAGS = "-O2 -flto=thin"`).
    /// Precedence: stage `[pipeline.<stage>.env]` > plan `[options.env]` > `[build.env]`.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct NetworkConfig {
    #[serde(default = "default_timeout")]
    pub download_timeout: u64,
    #[serde(default = "default_retry")]
    pub retry_count: u32,
    /// Maximum number of concurrent source downloads across the whole
    /// process. Prevents thundering-herd on mirror servers when a batch
    /// triggers many parallel fetches.
    #[serde(default = "default_max_concurrent_downloads")]
    pub max_concurrent_downloads: usize,
}

fn default_general() -> GeneralConfig {
    GeneralConfig {
        arch: default_arch(),
        plans_dir: default_plans_dir(),
        extra_plans_dirs: Vec::new(),
        packages_dir: default_packages_dir(),
        store_dir: default_store_dir(),
        source_dir: default_source_dir(),
        db_path: default_db_path(),
        logs_dir: default_logs_dir(),
        ledger_dir: default_ledger_dir(),
        executors_dir: default_executors_dir(),
    }
}

/// System-wide configuration directory.
pub const SYSTEM_CONFIG_DIR: &str = "/etc/wright";

/// Main configuration filename inside [`SYSTEM_CONFIG_DIR`]
/// (`/etc/wright/config.toml`).
pub const CONFIG_FILENAME: &str = "config.toml";

/// Drop-in directory name for configuration fragments (`*.toml`).
pub const CONF_D_DIRNAME: &str = "conf.d";

/// Drop-in directory name for declarative plan repositories (`*.toml`).
pub const REPOS_D_DIRNAME: &str = "repos.d";

/// Check whether a config file path is present without swallowing broken
/// symlinks or permission errors.
fn config_file_present(path: &Path) -> Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(ConfigError::Message(format!(
            "failed to stat config file {}: {err}",
            path.display()
        ))),
    }
}

/// Top-level validator for `conf.d/*.toml` fragments: only `[general]`,
/// `[build]`, `[binary]`, and `[network]` are permitted so drop-in config fragments cannot
/// silently clobber `[[repos]]` arrays. Repositories belong in `repos.d/*.toml`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct ConfDropInSchema {
    general: Option<serde::de::IgnoredAny>,
    build: Option<serde::de::IgnoredAny>,
    network: Option<serde::de::IgnoredAny>,
    binary: Option<serde::de::IgnoredAny>,
}

/// List sorted `*.toml` regular files (following symlinks) in `dir`.
/// Returns an empty list if `dir` does not exist.
fn sorted_toml_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(ConfigError::Message(format!(
                "failed to read config directory {}: {err}",
                dir.display()
            )));
        }
    };

    let mut files = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|err| {
            ConfigError::Message(format!("failed to read entry in {}: {err}", dir.display()))
        })?;
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("toml") {
            continue;
        }
        let meta = std::fs::metadata(&path).map_err(|err| {
            ConfigError::Message(format!(
                "failed to stat config file {}: {err}",
                path.display()
            ))
        })?;
        if meta.is_file() {
            files.push(path);
        }
    }
    files.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
    Ok(files)
}

/// Merge a directory-based configuration layer (`config.toml`, `conf.d/*.toml`,
/// `repos.d/*.toml`) into `figment`.
fn merge_config_dir(mut figment: Figment, dir: &Path) -> Result<Figment> {
    use figment::providers::Serialized;

    let main_file = dir.join(CONFIG_FILENAME);
    let mut layer_repos: Vec<RepoConfig> = Vec::new();

    if config_file_present(&main_file)? {
        figment = figment.merge(Toml::file_exact(&main_file));
        match Figment::new()
            .merge(Toml::file_exact(&main_file))
            .extract_inner::<Vec<RepoConfig>>("repos")
        {
            Ok(repos) => layer_repos.extend(repos),
            Err(err) if matches!(err.kind, figment::error::Kind::MissingField(_)) => {}
            Err(err) => return Err(ConfigError::Figment(Box::new(err))),
        }
    }

    for fragment in sorted_toml_files(&dir.join(CONF_D_DIRNAME))? {
        Figment::new()
            .merge(Toml::file_exact(&fragment))
            .extract::<ConfDropInSchema>()
            .map_err(|err| {
                ConfigError::Message(format!(
                    "invalid drop-in config {} (declare repositories in {}/, not {}/): {err}",
                    fragment.display(),
                    REPOS_D_DIRNAME,
                    CONF_D_DIRNAME
                ))
            })?;
        figment = figment.merge(Toml::file_exact(&fragment));
    }

    for repo_file in sorted_toml_files(&dir.join(REPOS_D_DIRNAME))? {
        let repo: RepoConfig = Figment::new()
            .merge(Toml::file_exact(&repo_file))
            .extract()
            .map_err(|err| {
                ConfigError::Message(format!(
                    "invalid repository config {}: {err}",
                    repo_file.display()
                ))
            })?;
        layer_repos.push(repo);
    }

    if !layer_repos.is_empty() {
        figment = figment.merge(Serialized::default("repos", layer_repos));
    }

    Ok(figment)
}

/// `WRIGHT_<SECTION>__<KEY>` environment overrides.
fn env_overrides() -> Env {
    Env::prefixed(ENV_PREFIX)
        .filter(|key| key.as_str().contains(ENV_NESTING))
        .split(ENV_NESTING)
}

fn default_arch() -> String {
    std::env::consts::ARCH.to_owned()
}
fn default_plans_dir() -> PathBuf {
    PathBuf::from("/var/lib/wright/repo")
}
fn default_packages_dir() -> PathBuf {
    PathBuf::from("/var/lib/wright/packages")
}
fn default_store_dir() -> PathBuf {
    PathBuf::from("/var/lib/wright/store")
}
fn default_source_dir() -> PathBuf {
    PathBuf::from("/var/lib/wright/sources")
}
fn default_db_path() -> PathBuf {
    PathBuf::from("/var/lib/wright/wright.db")
}
fn default_logs_dir() -> PathBuf {
    PathBuf::from("/var/log/wright")
}
fn default_ledger_dir() -> PathBuf {
    PathBuf::from("/var/lib/wright/ledger")
}
fn default_executors_dir() -> PathBuf {
    PathBuf::from("/etc/wright/executors")
}
fn default_work_dir() -> PathBuf {
    PathBuf::from("/var/tmp/wright/work")
}
fn default_true() -> bool {
    true
}
fn default_isolation() -> String {
    "strict".to_string()
}
fn default_stable_toolchain() -> Vec<String> {
    [
        "gcc",
        "glibc",
        "binutils",
        "llvm",
        "clang",
        "lld",
        "musl",
        "mimalloc",
        "compiler-rt",
        "libcxx",
        "libunwind",
        "make",
        "bison",
        "flex",
        "perl",
        "python",
        "texinfo",
        "m4",
        "sed",
        "gawk",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}
fn default_timeout() -> u64 {
    300
}
fn default_retry() -> u32 {
    3
}
fn default_max_concurrent_downloads() -> usize {
    8
}
fn default_sync_kind() -> RepoSyncKind {
    RepoSyncKind::Git
}
fn default_sync_ref() -> String {
    "main".to_string()
}
fn default_sync_depth() -> u32 {
    1
}

impl Default for GlobalConfig {
    fn default() -> Self {
        Self {
            general: default_general(),
            build: BuildConfig::default(),
            network: NetworkConfig::default(),
            binary: None,
            repos: Vec::new(),
        }
    }
}

impl BuildConfig {
    pub fn source_date_epoch(&self) -> Result<Option<u32>> {
        self.env
            .get(SOURCE_DATE_EPOCH)
            .map(|s| parse_source_date_epoch(s))
            .transpose()
    }

    fn resolve_epoch(&mut self, process: Option<std::ffi::OsString>) -> Result<()> {
        let declared = self.source_date_epoch()?;
        let inherited = process
            .as_deref()
            .map(|value| {
                let value = value.to_str().ok_or_else(|| {
                    ConfigError::Message("SOURCE_DATE_EPOCH must be valid UTF-8".into())
                })?;
                parse_source_date_epoch(value)
            })
            .transpose()?;
        if declared.is_some() && inherited.is_some() && declared != inherited {
            return Err(ConfigError::Message(
                "SOURCE_DATE_EPOCH conflicts with [build.env].SOURCE_DATE_EPOCH".into(),
            ));
        }
        if let Some(seconds) = declared.or(inherited) {
            self.env
                .insert(SOURCE_DATE_EPOCH.into(), seconds.to_string());
        }
        Ok(())
    }
}

impl Default for BuildConfig {
    fn default() -> Self {
        Self {
            work_dir: default_work_dir(),
            default_isolation: default_isolation(),
            ccache: false,
            memory_limit: None,
            cpu_time_limit: None,
            timeout: None,
            nproc_per_isolation: None,
            max_cpus: None,
            stable_toolchain: default_stable_toolchain(),
            inhibit_abi_rebuild: true,
            sysroot: None,
            target_sysroot: None,
            env: BTreeMap::new(),
        }
    }
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            download_timeout: default_timeout(),
            retry_count: default_retry(),
            max_concurrent_downloads: default_max_concurrent_downloads(),
        }
    }
}

impl GlobalConfig {
    /// Load configuration.
    ///
    /// When an explicit `path` is supplied (via `--config`), that single file
    /// is loaded on top of built-in defaults (skipping `/etc/wright/`), plus
    /// `WRIGHT_<SECTION>__<KEY>` environment overrides.
    ///
    /// Otherwise Wright loads strictly from the system configuration directory
    /// regardless of UID (no per-user XDG layer and no implicit `./wright.toml`
    /// discovery):
    ///
    ///   1. Built-in defaults
    ///   2. `/etc/wright/config.toml`
    ///   3. `/etc/wright/conf.d/*.toml` (lexicographical order)
    ///   4. `/etc/wright/repos.d/*.toml` (lexicographical order; appended after inline `[[repos]]`)
    ///   5. `WRIGHT_<SECTION>__<KEY>` environment variables
    pub fn load(path: Option<&Path>) -> Result<Self> {
        if let Some(p) = path {
            use figment::providers::Serialized;
            let figment = Figment::from(Serialized::defaults(GlobalConfig::default()))
                .merge(Toml::file_exact(p))
                .merge(env_overrides());
            return Self::finalize_figment(figment);
        }

        Self::load_from_dir(Path::new(SYSTEM_CONFIG_DIR))
    }

    /// Load configuration from an explicit configuration directory (used by
    /// [`Self::load`] and hermetic tests).
    fn load_from_dir(system_dir: &Path) -> Result<Self> {
        use figment::providers::Serialized;
        let mut figment = Figment::from(Serialized::defaults(GlobalConfig::default()));

        figment = merge_config_dir(figment, system_dir)?;
        figment = figment.merge(env_overrides());

        Self::finalize_figment(figment)
    }

    fn finalize_figment(figment: Figment) -> Result<Self> {
        let mut config: Self = figment
            .extract()
            .map_err(|e| ConfigError::Figment(Box::new(e)))?;
        config
            .build
            .default_isolation
            .parse::<wright_model::isolation::IsolationLevel>()
            .map_err(|error| {
                ConfigError::Message(format!(
                    "invalid build.default_isolation '{}': {error}",
                    config.build.default_isolation
                ))
            })?;
        if let Some(sysroot) = &config.build.sysroot
            && (sysroot.as_os_str().is_empty() || !sysroot.is_absolute())
        {
            return Err(ConfigError::Message(format!(
                "build.sysroot must be an absolute path: {}",
                sysroot.display()
            )));
        }
        if let Some(target_sysroot) = &config.build.target_sysroot
            && (target_sysroot.as_os_str().is_empty() || !target_sysroot.is_absolute())
        {
            return Err(ConfigError::Message(format!(
                "build.target_sysroot must be an absolute path: {}",
                target_sysroot.display()
            )));
        }
        if config.build.sysroot.is_some() && config.build.target_sysroot.is_some() {
            return Err(ConfigError::Message(
                "cannot combine build.sysroot with build.target_sysroot".to_string(),
            ));
        }
        config
            .build
            .resolve_epoch(std::env::var_os(SOURCE_DATE_EPOCH))?;
        config.validate_repos()?;
        config.validate_storage_layout(&config.general.db_path)?;
        Ok(config)
    }

    /// Return ordered plan repository roots (highest precedence first).
    ///
    /// When `[[repos]]` is configured, its `path` entries are returned in
    /// declaration order; otherwise falls back to `[general.plans_dir, ..general.extra_plans_dirs]`.
    pub fn plan_dirs(&self) -> Vec<PathBuf> {
        if !self.repos.is_empty() {
            return self.repos.iter().map(|r| r.path.clone()).collect();
        }
        let mut dirs = Vec::with_capacity(1 + self.general.extra_plans_dirs.len());
        dirs.push(self.general.plans_dir.clone());
        dirs.extend(self.general.extra_plans_dirs.iter().cloned());
        dirs
    }

    /// Validate declarative `[[repos]]` entries (ADR-0070).
    pub fn validate_repos(&self) -> Result<()> {
        if !wright_model::is_target_arch(&self.general.arch) {
            return Err(ConfigError::Message(format!(
                "invalid target architecture in general.arch: {:?}",
                self.general.arch
            )));
        }
        if let Some(source) = &self.binary {
            if !is_valid_repo_name(&source.repo) {
                return Err(ConfigError::Message(
                    "[binary] requires a valid repository name".into(),
                ));
            }
            match (&source.release, &source.channel) {
                (Some(release), None) => {
                    if release.len() != 64
                        || !release
                            .bytes()
                            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
                    {
                        return Err(ConfigError::Message(
                            "[binary].release must be a lowercase 64-character SHA-256 digest"
                                .into(),
                        ));
                    }
                }
                (None, Some(channel)) => {
                    if channel.is_empty()
                        || channel.len() > 32
                        || !channel.as_bytes()[0].is_ascii_lowercase()
                            && !channel.as_bytes()[0].is_ascii_digit()
                        || !channel.bytes().all(|c| {
                            c.is_ascii_lowercase() || c.is_ascii_digit() || b"._-".contains(&c)
                        })
                    {
                        return Err(ConfigError::Message(
                            "[binary].channel must match ^[a-z0-9][a-z0-9._-]{0,31}$".into(),
                        ));
                    }
                    if source
                        .trust_root
                        .as_ref()
                        .is_none_or(|p| p.as_os_str().is_empty())
                    {
                        return Err(ConfigError::Message(
                            "[binary].channel requires [binary].trust_root".into(),
                        ));
                    }
                }
                (Some(_), Some(_)) => {
                    return Err(ConfigError::Message(
                        "[binary] cannot set both `release` and `channel`".into(),
                    ));
                }
                (None, None) => {
                    return Err(ConfigError::Message(
                        "[binary] requires either `release` (pinned) or `channel` + `trust_root`"
                            .into(),
                    ));
                }
            }
            if let Some(root) = &source.trust_root
                && root.as_os_str().is_empty()
            {
                return Err(ConfigError::Message(
                    "[binary].trust_root must not be empty".into(),
                ));
            }
            if !Path::new(&source.base).is_absolute()
                && !source
                    .base
                    .strip_prefix("https://")
                    .is_some_and(|host| !host.is_empty())
            {
                return Err(ConfigError::Message(
                    "binary.base must be an HTTPS URL or an absolute local mirror directory".into(),
                ));
            }
        }
        if !self.repos.is_empty() && !self.general.extra_plans_dirs.is_empty() {
            return Err(ConfigError::Message(
                "cannot combine [[repos]] with general.extra_plans_dirs; \
                 declare every plan repository inside [[repos]] instead"
                    .to_string(),
            ));
        }

        let mut seen_names = std::collections::HashSet::new();
        let mut normalized_paths: Vec<(String, PathBuf)> = Vec::with_capacity(self.repos.len());

        for (idx, repo) in self.repos.iter().enumerate() {
            if !is_valid_repo_name(&repo.name) {
                return Err(ConfigError::Message(format!(
                    "invalid repos[{idx}].name '{}': must match ^[a-z0-9][a-z0-9._-]*$",
                    repo.name
                )));
            }
            if !seen_names.insert(repo.name.as_str()) {
                return Err(ConfigError::Message(format!(
                    "duplicate repository name '{}' in [[repos]]",
                    repo.name
                )));
            }
            if repo.path.as_os_str().is_empty() {
                return Err(ConfigError::Message(format!(
                    "repos[{}].path must not be empty",
                    repo.name
                )));
            }
            let norm = normalize_path(&repo.path);
            for (prev_name, prev_path) in &normalized_paths {
                if paths_overlap(prev_path, &norm) {
                    return Err(ConfigError::Message(format!(
                        "repository paths overlap: repos['{prev_name}'] ({}) and repos['{}'] ({})",
                        prev_path.display(),
                        repo.name,
                        norm.display()
                    )));
                }
            }
            normalized_paths.push((repo.name.clone(), norm));

            if let Some(sync) = &repo.sync {
                let url = sync.url.trim();
                if url.is_empty() {
                    return Err(ConfigError::Message(format!(
                        "repos['{}'].sync.url must not be empty",
                        repo.name
                    )));
                }
                if sync.git_ref.trim().is_empty() {
                    return Err(ConfigError::Message(format!(
                        "repos['{}'].sync.ref must not be empty",
                        repo.name
                    )));
                }
                if sync.require_https && sync.allow_insecure_transport {
                    return Err(ConfigError::Message(format!(
                        "repos['{}'].sync cannot set both require_https and allow_insecure_transport",
                        repo.name
                    )));
                }
                if sync.require_https && !url.starts_with("https://") {
                    return Err(ConfigError::Message(format!(
                        "repos['{}'].sync.url must use https:// when require_https is enabled",
                        repo.name
                    )));
                }
                if (url.starts_with("http://") || url.starts_with("git://"))
                    && !sync.allow_insecure_transport
                {
                    return Err(ConfigError::Message(format!(
                        "repos['{}'].sync.url uses insecure plaintext transport; use https:// or ssh:// (or set allow_insecure_transport = true)",
                        repo.name
                    )));
                }
                if sync.verify_signatures
                    && sync.allowed_signers.is_empty()
                    && sync.allowed_signers_file.is_none()
                {
                    return Err(ConfigError::Message(format!(
                        "repos['{}'].sync.verify_signatures requires allowed_signers or allowed_signers_file",
                        repo.name
                    )));
                }
                if let Some(file) = &sync.allowed_signers_file
                    && file.as_os_str().is_empty()
                {
                    return Err(ConfigError::Message(format!(
                        "repos['{}'].sync.allowed_signers_file must not be empty",
                        repo.name
                    )));
                }
            }
        }
        Ok(())
    }

    /// Reject storage layouts where a cache purge could delete something that
    /// is not a cache.
    ///
    /// `source_dir` and `store_dir` are the only directories a cold build may
    /// purge. If either is equal to, contains, or is contained by the part
    /// inventory, the database, the ledger, logs, or the forge workspace, a
    /// purge would destroy durable state. Plan roots and `executors_dir` are
    /// protected in one direction: a cache root must not
    /// contain them, but a cache nested inside them is harmless (the purge only
    /// walks the cache itself).
    ///
    /// Paths that exist are canonicalised first, so a symlink cannot disguise
    /// an overlap. Paths that do not exist yet are compared lexically.
    pub fn validate_storage_layout(&self, db_path: &Path) -> Result<()> {
        #[derive(Clone, Copy)]
        enum Overlap {
            /// Reject both containment directions.
            Symmetric,
            /// Reject only "cache contains protected".
            ContainedOnly,
        }

        let cache_roots = [
            ("general.source_dir", self.general.source_dir.clone()),
            ("general.store_dir", self.general.store_dir.clone()),
        ];

        let mut protected: Vec<(String, PathBuf, Overlap)> = vec![
            (
                "general.packages_dir".to_string(),
                self.general.packages_dir.clone(),
                Overlap::Symmetric,
            ),
            (
                "db_path".to_string(),
                db_path.to_path_buf(),
                Overlap::Symmetric,
            ),
            (
                "general.ledger_dir".to_string(),
                self.general.ledger_dir.clone(),
                Overlap::Symmetric,
            ),
            (
                "general.logs_dir".to_string(),
                self.general.logs_dir.clone(),
                Overlap::Symmetric,
            ),
            (
                "build.work_dir".to_string(),
                self.build.work_dir.clone(),
                Overlap::Symmetric,
            ),
            (
                "general.plans_dir".to_string(),
                self.general.plans_dir.clone(),
                Overlap::ContainedOnly,
            ),
            (
                "general.executors_dir".to_string(),
                self.general.executors_dir.clone(),
                Overlap::ContainedOnly,
            ),
        ];
        for (idx, dir) in self.general.extra_plans_dirs.iter().enumerate() {
            protected.push((
                format!("general.extra_plans_dirs[{idx}]"),
                dir.clone(),
                Overlap::ContainedOnly,
            ));
        }
        for repo in &self.repos {
            protected.push((
                format!("repos['{}'].path", repo.name),
                repo.path.clone(),
                Overlap::ContainedOnly,
            ));
        }
        if let Some(sysroot) = &self.build.sysroot {
            protected.push((
                "build.sysroot".to_string(),
                sysroot.clone(),
                Overlap::ContainedOnly,
            ));
        }
        if let Some(target_sysroot) = &self.build.target_sysroot {
            protected.push((
                "build.target_sysroot".to_string(),
                target_sysroot.clone(),
                Overlap::ContainedOnly,
            ));
        }

        // The two cache roots must not overlap each other.
        let (source_key, source) = &cache_roots[0];
        let (store_key, store) = &cache_roots[1];
        if paths_overlap(source, store) {
            return Err(storage_conflict(source_key, store_key, source, store));
        }

        for (cache_key, cache_root) in &cache_roots {
            let cache = normalize_path(cache_root);
            for (protected_key, protected_path, mode) in &protected {
                let protected = normalize_path(protected_path);
                let overlaps = match mode {
                    Overlap::Symmetric => paths_overlap(&cache, &protected),
                    Overlap::ContainedOnly => is_ancestor_or_equal(&cache, &protected),
                };
                if overlaps {
                    return Err(storage_conflict(
                        cache_key,
                        protected_key,
                        &cache,
                        &protected,
                    ));
                }
            }
        }
        Ok(())
    }
}

impl GlobalConfig {
    /// Copy this configuration with an explicit database path.
    pub fn with_db_path(&self, db_path: &Path) -> Self {
        let mut out = self.clone();
        out.general.db_path = db_path.to_path_buf();
        out
    }

    /// Rebase every path that belongs to a target system under `root`.
    ///
    /// This is the configuration a command must use when it operates on a
    /// mounted target root: the plan repository, executors, caches, logs, the forge
    /// workspace, and the registry all come from the target itself. A launched
    /// system is self-contained, so reading host paths here would mix two
    /// systems.
    pub fn rooted_for_target(&self, root: &Path) -> Self {
        let mut out = self.clone();
        out.general.plans_dir = root.join("var/lib/wright/repo");
        out.general.packages_dir = root.join("var/lib/wright/packages");
        out.general.store_dir = root.join("var/lib/wright/store");
        out.general.source_dir = root.join("var/lib/wright/sources");
        out.general.db_path = root.join("var/lib/wright/wright.db");
        out.general.logs_dir = root.join("var/log/wright");
        out.general.ledger_dir = root.join("var/lib/wright/ledger");
        out.general.executors_dir = root.join("etc/wright/executors");
        out.general.extra_plans_dirs.clear();
        out.repos.clear();
        out.build.work_dir = root.join("var/tmp/wright/work");
        out
    }

    /// Rebase build artifacts and the registry under `root`, while keeping
    /// plan, folio, and executor sources on the host.
    ///
    /// `wright provision` consumes host plan sources and mirrors them into the
    /// target. Its build must therefore read plans from the host but write every
    /// artifact, the build workspace, logs, the ledger, and the database into
    /// the target. Using [`Self::rooted_for_target`] here would make provision read
    /// the target's empty plan tree instead of the source of truth.
    pub fn rooted_for_provision(&self, root: &Path) -> Self {
        let mut out = self.clone();
        out.general.packages_dir = root.join("var/lib/wright/packages");
        out.general.store_dir = root.join("var/lib/wright/store");
        out.general.source_dir = root.join("var/lib/wright/sources");
        out.general.db_path = root.join("var/lib/wright/wright.db");
        out.general.logs_dir = root.join("var/log/wright");
        out.general.ledger_dir = root.join("var/lib/wright/ledger");
        out.build.work_dir = root.join("var/tmp/wright/work");
        out
    }
}

fn is_valid_repo_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'))
}

fn storage_conflict(cache_key: &str, other_key: &str, a: &Path, b: &Path) -> ConfigError {
    ConfigError::Message(format!(
        "storage layout conflict: `{cache_key}` ({}) and `{other_key}` ({}) overlap; \
         a cold cache purge would delete non-cache data. Make these paths disjoint.",
        a.display(),
        b.display()
    ))
}

fn paths_overlap(a: &Path, b: &Path) -> bool {
    let a = normalize_path(a);
    let b = normalize_path(b);
    is_ancestor_or_equal(&a, &b) || is_ancestor_or_equal(&b, &a)
}

fn is_ancestor_or_equal(a: &Path, b: &Path) -> bool {
    b == a || b.starts_with(a)
}

/// Canonicalise existing paths; for paths that do not exist yet, canonicalise
/// the nearest existing ancestor and append the remainder. This makes a
/// symlinked parent impossible to use as a disguise for an overlap.
fn normalize_path(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    };
    if let Ok(canonical) = std::fs::canonicalize(&absolute) {
        return canonical;
    }

    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    let mut cursor = absolute.as_path();
    while let Some(name) = cursor.file_name() {
        suffix.push(name.to_os_string());
        let Some(parent) = cursor.parent() else {
            break;
        };
        if let Ok(mut canonical) = std::fs::canonicalize(parent) {
            for component in suffix.iter().rev() {
                canonical.push(component);
            }
            return lexical_normalize(&canonical);
        }
        cursor = parent;
    }
    lexical_normalize(&absolute)
}

fn lexical_normalize(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[cfg(test)]
// `figment::Jail` closures return figment's own (large) error type.
#[allow(clippy::result_large_err)]
mod tests {
    use std::path::PathBuf;

    use super::{BuildConfig, GlobalConfig, Result, SOURCE_DATE_EPOCH, default_db_path};
    use std::path::Path;

    #[test]
    fn new_default_db_path() {
        assert_eq!(
            default_db_path(),
            PathBuf::from("/var/lib/wright/wright.db")
        );
    }

    #[test]
    fn release_epoch_is_validated_and_canonicalized_once() {
        let mut build = BuildConfig::default();
        build.resolve_epoch(None).unwrap();
        assert_eq!(build.source_date_epoch().unwrap(), None);
        build.resolve_epoch(Some("000000".into())).unwrap();
        assert_eq!(build.env[SOURCE_DATE_EPOCH], "0");
        build.resolve_epoch(Some("0".into())).unwrap();
        assert!(build.resolve_epoch(Some("1".into())).is_err());
        build
            .env
            .insert(SOURCE_DATE_EPOCH.into(), "4294967295".into());
        build.resolve_epoch(None).unwrap();
        assert_eq!(build.source_date_epoch().unwrap(), Some(u32::MAX));
        for raw in ["", "+1", " 1", "1.5", "-1", "4294967296"] {
            build.env.insert(SOURCE_DATE_EPOCH.into(), raw.into());
            assert!(build.resolve_epoch(None).is_err(), "{raw:?}");
        }
    }

    #[test]
    fn rejects_invalid_default_isolation_during_load() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "wright.toml",
                "[build]\ndefault_isolation = \"container\"\n",
            )?;
            let error = load_jailed().unwrap_err().to_string();
            assert!(error.contains("invalid build.default_isolation"));
            Ok(())
        });
    }

    /// Load an explicit config file inside a [`figment::Jail`]. Every test that
    /// loads configuration runs jailed: `load` reads the process environment,
    /// and only jailed tests are serialized against env mutations.
    fn load_jailed() -> Result<GlobalConfig> {
        GlobalConfig::load(Some(Path::new("wright.toml")))
    }

    #[test]
    fn rejects_a_cache_root_that_contains_the_part_inventory() {
        let root = tempfile::tempdir().unwrap();
        let mut config = GlobalConfig::default();
        config.general.source_dir = root.path().join("cache");
        config.general.store_dir = root.path().join("store");
        config.general.packages_dir = root.path().join("cache/parts");

        let error = config
            .validate_storage_layout(&root.path().join("wright.db"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("storage layout conflict"));
        assert!(error.contains("general.source_dir"));
        assert!(error.contains("general.packages_dir"));
    }

    #[test]
    fn rejects_equal_cache_roots() {
        let root = tempfile::tempdir().unwrap();
        let mut config = GlobalConfig::default();
        config.general.source_dir = root.path().join("cache");
        config.general.store_dir = root.path().join("cache");
        config.general.packages_dir = root.path().join("parts");

        let error = config
            .validate_storage_layout(&root.path().join("wright.db"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("general.source_dir"));
        assert!(error.contains("general.store_dir"));
    }

    #[test]
    fn rejects_a_cache_root_that_contains_the_database() {
        let root = tempfile::tempdir().unwrap();
        let mut config = GlobalConfig::default();
        config.general.source_dir = root.path().join("sources");
        config.general.store_dir = root.path().join("store");
        config.general.packages_dir = root.path().join("parts");

        let error = config
            .validate_storage_layout(&root.path().join("sources/wright.db"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("db_path"));
    }

    #[test]
    fn rejects_a_cache_root_that_contains_the_plan_tree() {
        let root = tempfile::tempdir().unwrap();
        let mut config = GlobalConfig::default();
        config.general.source_dir = root.path().join("cache");
        config.general.store_dir = root.path().join("store");
        config.general.packages_dir = root.path().join("parts");
        config.general.plans_dir = root.path().join("cache/plans");

        let error = config
            .validate_storage_layout(&root.path().join("wright.db"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("general.plans_dir"));
    }

    #[test]
    fn allows_sibling_paths_and_a_cache_nested_under_the_plan_tree() {
        let root = tempfile::tempdir().unwrap();
        let mut config = GlobalConfig::default();
        config.general.plans_dir = root.path().join("plans");
        config.general.packages_dir = root.path().join("parts");
        config.general.store_dir = root.path().join("store");
        config.general.source_dir = root.path().join("plans/.wright/sources");
        config.general.logs_dir = root.path().join("logs");
        config.general.ledger_dir = root.path().join("ledger");
        config.general.executors_dir = root.path().join("executors");
        config.build.work_dir = root.path().join("forge");

        config
            .validate_storage_layout(&root.path().join("wright.db"))
            .expect("sibling storage roots and a cache under plans_dir are safe");
    }

    #[cfg(unix)]
    #[test]
    fn resolves_symlinks_before_comparing_layouts() {
        let root = tempfile::tempdir().unwrap();
        let real_parts = root.path().join("parts");
        std::fs::create_dir_all(&real_parts).unwrap();
        let source_link = root.path().join("sources");
        std::os::unix::fs::symlink(&real_parts, &source_link).unwrap();

        let mut config = GlobalConfig::default();
        config.general.source_dir = source_link;
        config.general.store_dir = root.path().join("store");
        config.general.packages_dir = real_parts;

        let error = config
            .validate_storage_layout(&root.path().join("wright.db"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("storage layout conflict"));
    }

    #[cfg(unix)]
    #[test]
    fn resolves_a_symlinked_ancestor_of_a_nonexistent_cache_root() {
        let root = tempfile::tempdir().unwrap();
        let real = root.path().join("real");
        std::fs::create_dir_all(&real).unwrap();
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let mut config = GlobalConfig::default();
        // Neither path exists, but the symlinked parent makes them the same
        // tree; the purge must not be allowed to walk it.
        config.general.source_dir = link.join("sources");
        config.general.store_dir = root.path().join("store");
        config.general.packages_dir = real.join("sources/parts");

        let error = config
            .validate_storage_layout(&root.path().join("wright.db"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("storage layout conflict"));
    }

    #[test]
    fn load_rejects_an_overlapping_layout() {
        figment::Jail::expect_with(|jail| {
            let root = jail.directory().to_path_buf();
            let parts = root.join("parts");
            jail.create_file(
                "wright.toml",
                &format!(
                    "[general]\nsource_dir = \"{}\"\npackages_dir = \"{}\"\nstore_dir = \"{}\"\ndb_path = \"{}\"\n",
                    parts.display(),
                    parts.display(),
                    root.join("store").display(),
                    root.join("wright.db").display(),
                ),
            )?;
            let error = load_jailed().unwrap_err().to_string();
            assert!(error.contains("storage layout conflict"));
            Ok(())
        });
    }

    #[test]
    fn shipped_example_config_is_valid() {
        // `scripts/install.sh --with-config` installs this file verbatim as
        // `/etc/wright/config.toml`.
        let example = include_str!("../../../config.toml.example");
        figment::Jail::expect_with(|jail| {
            jail.create_file("config.toml", example)?;
            let config =
                GlobalConfig::load(Some(Path::new("config.toml"))).map_err(|e| e.to_string())?;
            assert_eq!(config.general.plans_dir, Path::new("/var/lib/wright/repo"));
            Ok(())
        });
    }

    #[test]
    fn unknown_and_removed_keys_are_rejected() {
        for (section, key) in [
            ("general", "folios_dir"),
            ("general", "components_dir"),
            ("general", "parts_dir"),
            ("build", "forge_dir"),
            ("network", "proxy"),
            ("bogus", "x"),
        ] {
            figment::Jail::expect_with(|jail| {
                jail.create_file("wright.toml", &format!("[{section}]\n{key} = \"/x\"\n"))?;
                let error = load_jailed().unwrap_err().to_string();
                assert!(error.contains("unknown field"), "{section}.{key}: {error}");
                Ok(())
            });
        }
    }

    #[test]
    fn env_overrides_use_double_underscore_nesting() {
        figment::Jail::expect_with(|jail| {
            jail.create_file("wright.toml", "")?;
            jail.set_env("WRIGHT_GENERAL__PLANS_DIR", "/env/repo");
            jail.set_env("WRIGHT_BUILD__WORK_DIR", "/env/forge");
            jail.set_env("WRIGHT_NETWORK__RETRY_COUNT", "7");
            // Not configuration: no section separator.
            jail.set_env("WRIGHT_LOG", "debug");
            jail.set_env("WRIGHT_ROOT", "/mnt/target");
            jail.set_env("WRIGHT_BUILD_PHASE", "mvp");
            let config = load_jailed().unwrap();
            assert_eq!(config.general.plans_dir, Path::new("/env/repo"));
            assert_eq!(config.build.work_dir, Path::new("/env/forge"));
            assert_eq!(config.network.retry_count, 7);
            Ok(())
        });
    }

    #[test]
    fn env_override_typos_fail_loudly() {
        figment::Jail::expect_with(|jail| {
            jail.create_file("wright.toml", "")?;
            jail.set_env("WRIGHT_GENERAL__PLANS_DIRR", "/env/repo");
            let error = load_jailed().unwrap_err().to_string();
            assert!(error.contains("unknown field"), "{error}");
            Ok(())
        });
    }

    #[test]
    fn rooted_target_rebases_every_system_path() {
        let root = std::path::Path::new("/mnt/target");
        let config = GlobalConfig::default().rooted_for_target(root);
        assert_eq!(config.general.plans_dir, root.join("var/lib/wright/repo"));
        assert_eq!(
            config.general.packages_dir,
            root.join("var/lib/wright/packages")
        );
        assert_eq!(config.general.store_dir, root.join("var/lib/wright/store"));
        assert_eq!(
            config.general.source_dir,
            root.join("var/lib/wright/sources")
        );
        assert_eq!(
            config.general.db_path,
            root.join("var/lib/wright/wright.db")
        );
        assert_eq!(config.general.logs_dir, root.join("var/log/wright"));
        assert_eq!(
            config.general.ledger_dir,
            root.join("var/lib/wright/ledger")
        );
        assert_eq!(
            config.general.executors_dir,
            root.join("etc/wright/executors")
        );
        assert_eq!(config.build.work_dir, root.join("var/tmp/wright/work"));
        assert!(config.general.extra_plans_dirs.is_empty());
    }

    #[test]
    fn rooted_provision_keeps_plan_sources_on_the_host() {
        let root = std::path::Path::new("/mnt/target");
        let host = GlobalConfig::default();
        let config = host.rooted_for_provision(root);
        assert_eq!(config.general.plans_dir, host.general.plans_dir);
        assert_eq!(config.general.executors_dir, host.general.executors_dir);
        assert_eq!(
            config.general.packages_dir,
            root.join("var/lib/wright/packages")
        );
        assert_eq!(
            config.general.db_path,
            root.join("var/lib/wright/wright.db")
        );
    }

    #[test]
    fn repos_config_parses_local_and_remote_and_overrides_plan_dirs() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "wright.toml",
                r#"
[[repos]]
name = "local"
path = "/data/projects/theseus-repo"

[[repos]]
name = "official"
path = "/var/lib/wright/repos/official"
[repos.sync]
type = "git"
url = "https://github.com/theseus-linux/theseus-repo.git"
ref = "main"
depth = 1
"#,
            )?;
            let config = load_jailed().unwrap();
            assert_eq!(config.repos.len(), 2);
            assert!(config.repos[0].sync.is_none());
            let sync = config.repos[1].sync.as_ref().unwrap();
            assert_eq!(sync.kind, super::RepoSyncKind::Git);
            assert_eq!(sync.git_ref, "main");
            assert_eq!(sync.depth, 1);
            assert_eq!(
                config.plan_dirs(),
                vec![
                    PathBuf::from("/data/projects/theseus-repo"),
                    PathBuf::from("/var/lib/wright/repos/official"),
                ]
            );
            let target = config.rooted_for_target(Path::new("/mnt/target"));
            assert!(target.repos.is_empty());
            Ok(())
        });
    }

    #[test]
    fn repos_config_rejects_duplicate_names_invalid_names_and_overlapping_paths() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "wright.toml",
                r#"
[[repos]]
name = "BadName"
path = "/tmp/r1"
"#,
            )?;
            let err = load_jailed().unwrap_err().to_string();
            assert!(err.contains("invalid repos[0].name"), "{err}");
            Ok(())
        });

        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "wright.toml",
                r#"
[[repos]]
name = "official"
path = "/tmp/r1"

[[repos]]
name = "official"
path = "/tmp/r2"
"#,
            )?;
            let err = load_jailed().unwrap_err().to_string();
            assert!(err.contains("duplicate repository name"), "{err}");
            Ok(())
        });

        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "wright.toml",
                r#"
[[repos]]
name = "parent"
path = "/tmp/repos"

[[repos]]
name = "child"
path = "/tmp/repos/official"
"#,
            )?;
            let err = load_jailed().unwrap_err().to_string();
            assert!(err.contains("repository paths overlap"), "{err}");
            Ok(())
        });

        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "wright.toml",
                r#"
[general]
extra_plans_dirs = ["/tmp/extra"]

[[repos]]
name = "local"
path = "/tmp/r1"
"#,
            )?;
            let err = load_jailed().unwrap_err().to_string();
            assert!(err.contains("cannot combine [[repos]]"), "{err}");
            Ok(())
        });
    }

    #[test]
    fn defaults_use_uniform_system_paths_regardless_of_uid() {
        let cfg = GlobalConfig::default();
        assert_eq!(cfg.general.plans_dir, PathBuf::from("/var/lib/wright/repo"));
        assert_eq!(
            cfg.general.packages_dir,
            PathBuf::from("/var/lib/wright/packages")
        );
        assert_eq!(
            cfg.general.store_dir,
            PathBuf::from("/var/lib/wright/store")
        );
        assert_eq!(
            cfg.general.source_dir,
            PathBuf::from("/var/lib/wright/sources")
        );
        assert_eq!(
            cfg.general.db_path,
            PathBuf::from("/var/lib/wright/wright.db")
        );
        assert_eq!(cfg.general.logs_dir, PathBuf::from("/var/log/wright"));
        assert_eq!(
            cfg.general.ledger_dir,
            PathBuf::from("/var/lib/wright/ledger")
        );
        assert_eq!(
            cfg.general.executors_dir,
            PathBuf::from("/etc/wright/executors")
        );
    }

    #[test]
    fn system_dir_merges_config_conf_d_repos_d_and_env() {
        figment::Jail::expect_with(|jail| {
            let root = jail.directory().to_path_buf();
            let sys = root.join("etc-wright");

            std::fs::create_dir_all(sys.join("conf.d")).unwrap();
            std::fs::create_dir_all(sys.join("repos.d")).unwrap();

            // System config.toml
            std::fs::write(
                sys.join("config.toml"),
                "[build]\nccache = false\nmax_cpus = 4\n[network]\nretry_count = 2\n",
            )
            .unwrap();

            // System conf.d/*.toml in lexicographical order + ignored non-.toml
            std::fs::write(
                sys.join("conf.d/10-build.toml"),
                "[build]\nccache = true\nmax_cpus = 8\n",
            )
            .unwrap();
            std::fs::write(sys.join("conf.d/20-cpus.toml"), "[build]\nmax_cpus = 12\n").unwrap();
            std::fs::write(
                sys.join("conf.d/99-ignored.toml.disabled"),
                "[build]\nmax_cpus = 999\n",
            )
            .unwrap();

            // System repos.d/*.toml in lexicographical order + ignored non-.toml
            std::fs::write(
                sys.join("repos.d/10-local.toml"),
                "name = \"local\"\npath = \"/tmp/r-local\"\n",
            )
            .unwrap();
            std::fs::write(
                sys.join("repos.d/50-official.toml"),
                "name = \"official\"\npath = \"/tmp/r-official\"\n[sync]\ntype = \"git\"\nurl = \"https://example.invalid/repo.git\"\n",
            )
            .unwrap();
            std::fs::write(
                sys.join("repos.d/99-off.toml.disabled"),
                "name = \"disabled\"\npath = \"/tmp/r-disabled\"\n",
            )
            .unwrap();

            // Stray ./wright.toml in CWD must NOT be loaded implicitly
            jail.create_file("wright.toml", "[network]\nretry_count = 99\n")?;

            // Explicit environment override wins
            jail.set_env("WRIGHT_NETWORK__RETRY_COUNT", "7");

            let cfg = GlobalConfig::load_from_dir(&sys).unwrap();
            assert!(cfg.build.ccache);
            assert_eq!(cfg.build.max_cpus, Some(12));
            assert_eq!(cfg.network.retry_count, 7);
            assert_eq!(cfg.repos.len(), 2);
            assert_eq!(cfg.repos[0].name, "local");
            assert_eq!(cfg.repos[1].name, "official");
            assert!(cfg.repos[1].sync.is_some());
            Ok(())
        });
    }

    #[test]
    fn inline_repos_precede_repos_d_entries() {
        figment::Jail::expect_with(|jail| {
            let root = jail.directory().to_path_buf();
            let sys = root.join("etc-wright");

            std::fs::create_dir_all(sys.join("repos.d")).unwrap();

            std::fs::write(
                sys.join("config.toml"),
                "[[repos]]\nname = \"inline\"\npath = \"/tmp/r-inline\"\n",
            )
            .unwrap();
            std::fs::write(
                sys.join("repos.d/10-drop.toml"),
                "name = \"drop\"\npath = \"/tmp/r-drop\"\n",
            )
            .unwrap();

            let cfg = GlobalConfig::load_from_dir(&sys).unwrap();
            let names: Vec<&str> = cfg.repos.iter().map(|r| r.name.as_str()).collect();
            assert_eq!(names, vec!["inline", "drop"]);
            Ok(())
        });
    }

    #[test]
    fn conf_d_rejects_repos_and_repos_d_rejects_build_section() {
        figment::Jail::expect_with(|jail| {
            let root = jail.directory().to_path_buf();
            let sys = root.join("etc-wright");
            std::fs::create_dir_all(sys.join("conf.d")).unwrap();
            std::fs::write(
                sys.join("conf.d/10-bad.toml"),
                "[[repos]]\nname = \"bad\"\npath = \"/tmp/r-bad\"\n",
            )
            .unwrap();

            let err = GlobalConfig::load_from_dir(&sys).unwrap_err().to_string();
            assert!(err.contains("repos.d/"), "{err}");
            Ok(())
        });

        figment::Jail::expect_with(|jail| {
            let root = jail.directory().to_path_buf();
            let sys = root.join("etc-wright");
            std::fs::create_dir_all(sys.join("repos.d")).unwrap();
            std::fs::write(sys.join("repos.d/10-bad.toml"), "[build]\nccache = true\n").unwrap();

            let err = GlobalConfig::load_from_dir(&sys).unwrap_err().to_string();
            assert!(err.contains("invalid repository config"), "{err}");
            Ok(())
        });
    }

    #[test]
    fn explicit_missing_config_path_fails_loudly() {
        figment::Jail::expect_with(|jail| {
            let missing = jail.directory().join("does-not-exist.toml");
            let err = GlobalConfig::load(Some(&missing)).unwrap_err().to_string();
            assert!(
                err.contains("does-not-exist.toml") || err.contains("not found"),
                "{err}"
            );
            Ok(())
        });
    }

    #[cfg(unix)]
    #[test]
    fn broken_symlink_config_fails_loudly() {
        figment::Jail::expect_with(|jail| {
            let root = jail.directory().to_path_buf();
            let sys = root.join("etc-wright");
            std::fs::create_dir_all(&sys).unwrap();
            std::os::unix::fs::symlink(root.join("missing.toml"), sys.join("config.toml")).unwrap();

            assert!(GlobalConfig::load_from_dir(&sys).is_err());
            Ok(())
        });
    }

    #[test]
    fn parses_build_sysroot_and_env_and_rejects_relative_sysroot() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "wright.toml",
                "[build]\nsysroot = \"/srv/theseus-sysroot\"\n[build.env]\nCC = \"clang\"\nLDFLAGS = \"-fuse-ld=lld -flto=thin\"\n",
            )?;
            let cfg = load_jailed().unwrap();
            assert_eq!(
                cfg.build.sysroot,
                Some(PathBuf::from("/srv/theseus-sysroot"))
            );
            assert_eq!(cfg.build.env.get("CC").map(String::as_str), Some("clang"));
            assert_eq!(
                cfg.build.env.get("LDFLAGS").map(String::as_str),
                Some("-fuse-ld=lld -flto=thin")
            );
            Ok(())
        });

        figment::Jail::expect_with(|jail| {
            jail.create_file("wright.toml", "[build]\nsysroot = \"relative/sysroot\"\n")?;
            let err = load_jailed().unwrap_err().to_string();
            assert!(
                err.contains("build.sysroot must be an absolute path"),
                "{err}"
            );
            Ok(())
        });
    }

    #[test]
    fn rejects_cache_containing_build_sysroot() {
        let root = tempfile::tempdir().unwrap();
        let mut config = GlobalConfig::default();
        config.general.source_dir = root.path().join("cache");
        config.general.store_dir = root.path().join("store");
        config.general.packages_dir = root.path().join("parts");
        config.build.sysroot = Some(root.path().join("cache/sysroot"));

        let err = config
            .validate_storage_layout(&root.path().join("wright.db"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("build.sysroot"), "{err}");
    }
}
