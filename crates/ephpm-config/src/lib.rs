use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::process;

use figment::Figment;
use figment::providers::{Env, Format, Toml};
use serde::Deserialize;

#[cfg(test)]
mod test_env;

pub mod rewrite;

pub mod cron_schedule;

pub use cron_schedule::{CronSchedule, parse_timezone};
pub use rewrite::{CompiledRewrite, RewriteOutcome, RewriteRule, RewriteSet};

/// Top-level config sections — the only first segments an `EPHPM_*`
/// environment variable can map to. Keep in sync with the fields of
/// [`Config`] (pinned by `config_top_level_sections_match_struct`).
const TOP_LEVEL_SECTIONS: [&str; 8] =
    ["server", "php", "db", "kv", "cluster", "middleware", "opcache", "cron"];

/// `EPHPM_*` variables that are deliberately **not** configuration, so they
/// must never trigger the "maps to no config key" startup warning. The names
/// are without the `EPHPM_` prefix.
///
/// Built from every `EPHPM_*` environment read in the repository; the test
/// `every_non_config_env_read_in_the_repo_is_exempt` scans the sources and
/// fails when a new direct read is added without an entry here.
///
/// - Read by ePHPm itself: `SERVICE_LOG_FILE` (set by the Windows service
///   wrapper), `FATAL_HANDLER`, `KV_PASSWORD` (`ephpm kv`/`deploy`/`cache`),
///   `MIDDLEWARE_DIR` (middleware library search path), `PHP_CLI` (the
///   marker `ephpm php`/`ephpm composer` export so a child re-invoked through
///   `PHP_BINARY` runs as php-cli; an `ephpm serve` started from a PHP
///   script inherits it).
/// - Read at **build** time by `crates/ephpm/build.rs`: `RELEASE_VERSION`.
///   The release workflows export it into the job environment, so binaries
///   started later in the same job inherit it.
/// - Secret names the docs recommend for `env:NAME` references
///   (`SESSION_SECRET`, `PREVIEW_SESSION_SECRET`). Any other name referenced
///   as `env:NAME` from a `[[middleware]]` config is exempted at runtime via
///   [`Config::env_references`].
/// - Read by PHP code via `getenv()` in the org's worker/app packages, which
///   the docs tell operators to export before `ephpm serve`: `APP_BASE`
///   (`ephpm/octane-driver`), `WORKER_BOOTSTRAP` (`ephpm/psr15-worker`),
///   `WP_PATH` (`ephpm/wordpress-worker`), `SEED_TOKEN`
///   (`ephpm/wordpress-sample`). These live in other repos, so the scan test
///   cannot see them; it does scan this repo's docs for `EPHPM_X=` exports.
/// - Experiment knobs read directly by the PHP thread pools at startup
///   (`ephpm_php::handoff::SpinPolicy`): `DISPATCH_SPIN_US`,
///   `DISPATCH_SPIN_PURE`, `DISPATCH_SPIN_ADAPTIVE`, `FPM_DISPATCH_SPIN_US`.
/// - Set by the e2e / integration harnesses, whose spawned servers inherit
///   them: the rest.
const NON_CONFIG_ENV_VARS: &[&str] = &[
    "DISPATCH_SPIN_US",
    "DISPATCH_SPIN_PURE",
    "DISPATCH_SPIN_ADAPTIVE",
    "FPM_DISPATCH_SPIN_US",
    "SERVICE_LOG_FILE",
    "FATAL_HANDLER",
    "KV_PASSWORD",
    "MIDDLEWARE_DIR",
    "PHP_CLI",
    "RELEASE_VERSION",
    "SESSION_SECRET",
    "PREVIEW_SESSION_SECRET",
    "APP_BASE",
    "WORKER_BOOTSTRAP",
    "WP_PATH",
    "SEED_TOKEN",
    "URL",
    "BINARY",
    "CLI_BINARY",
    "DOCROOT",
    "SITES_DIR",
    "MIDDLEWARE_LIB",
    "WORKER_URL",
    "WORKER_STREAM_URL",
    "PREVIEW_URL",
    "EXT_URL",
    "EXT_BINARY",
    "EXT_DIR",
    "HRANA_URL",
    "WP_URL",
    "WP_ADMIN_USER",
    "WP_ADMIN_PASS",
    "CLUSTER_SIZE",
    "CLUSTER_INTEG",
    "CLUSTER_FAILOVER",
    "E2E_CLUSTER",
    "E2E_CONTAINER_RUNTIME",
    "E2E_CONTAINER_HOST",
    "E2E_S3_IMAGE",
    "REQUIRE_CONTAINER_TESTS",
    "ELEVATED_E2E",
    "KV_HOST",
    "KV_PORT",
    "REQUIRE_DB_TESTS",
    "REQUIRE_UNIX_FENCE_TESTS",
    "MYSQL_PROXY_TEST_URL",
    "GITHUB_AUTH_CDYLIB",
];

/// Name prefixes (after `EPHPM_`) of non-configuration variable families —
/// see [`NON_CONFIG_ENV_VARS`].
const NON_CONFIG_ENV_PREFIXES: &[&str] = &["CLUSTER_URL_", "TEST_"];

/// The default `[php] env_allowlist` — the four safe variable families a
/// tenant's PHP may see once the process environment has been scrubbed
/// (multi-tenant breakout audit finding **F1**).
///
/// `PATH`, `TZ`, `LANG` and every `LC_*` locale variable: none of them can
/// carry a secret, name a credential, or change how the dynamic loader or an
/// interpreter behaves. This is the same posture `ephpm exec` applies to the
/// children it spawns (`is_passthrough_var` in `crates/ephpm/src/exec_sandbox.rs`),
/// expressed here as config so an operator can widen it per deployment.
///
/// A `*` suffix is a prefix glob (`LC_*` matches `LC_ALL`, `LC_TIME`, ...);
/// everything else is an exact, case-sensitive name. See [`env_allowlist_matches`].
pub const DEFAULT_ENV_ALLOWLIST: &[&str] = &["PATH", "TZ", "LANG", "LC_*"];

/// Environment variables ePHPm itself reads **after** the environment is
/// scrubbed (so they must survive the scrub regardless of the operator's
/// `[php] env_allowlist`), none of which is a secret PHP must not see.
///
/// The `EPHPM_*` entries are the operational, non-config knobs enumerated in
/// [`NON_CONFIG_ENV_VARS`] that `serve`/`dev` consult once the server is
/// running — the PHP-pool spin tuning (`ephpm_php::handoff::SpinPolicy`), the
/// middleware search path and the `github-auth` cdylib override, plus the
/// Windows service-log route and the crash-handler hook. The worker-mode
/// bootstrap paths (`EPHPM_APP_BASE`, `EPHPM_WORKER_BOOTSTRAP`, `EPHPM_WP_PATH`)
/// the org's PHP worker packages read with `getenv()` are kept too — they are
/// paths, not secrets, and scrubbing them would break worker mode. The unprefixed
/// entries are the Rust/tokio runtime and host-discovery variables the process
/// (and its dependencies) read while standing up the tokio runtime and the
/// cluster identity. The `OTEL_` prefix keeps OpenTelemetry export working.
///
/// Config **secrets** (`EPHPM_KV__SECRET`, `EPHPM_CLUSTER__SECRET`, every other
/// `EPHPM_*` that maps to a config key) are deliberately **absent**: figment
/// has already read them into [`Config`] by the time the scrub runs, so
/// dropping them from the live environment costs ePHPm nothing and is exactly
/// what closes F1. Cloud credentials (`AWS_*`) are likewise absent — the server
/// caches them into a process-global before the scrub (see
/// `ephpm_server::cache_aws_credentials`).
pub const SCRUB_RESERVED_ENV_VARS: &[&str] = &[
    // PHP-pool dispatch spin tuning, read at pool startup (after the scrub).
    "EPHPM_DISPATCH_SPIN_US",
    "EPHPM_DISPATCH_SPIN_PURE",
    "EPHPM_DISPATCH_SPIN_ADAPTIVE",
    "EPHPM_FPM_DISPATCH_SPIN_US",
    // Native-middleware loading (search path + github-auth cdylib override).
    "EPHPM_MIDDLEWARE_DIR",
    "EPHPM_GITHUB_AUTH_CDYLIB",
    // Service / crash plumbing.
    "EPHPM_SERVICE_LOG_FILE",
    "EPHPM_FATAL_HANDLER",
    // Worker-mode bootstrap paths the org's PHP worker packages read via
    // getenv() (the docs tell operators to export these before `ephpm serve`):
    // EPHPM_APP_BASE (ephpm/octane-driver), EPHPM_WORKER_BOOTSTRAP
    // (ephpm/psr15-worker), EPHPM_WP_PATH (ephpm/wordpress-worker). They are
    // filesystem paths, not secrets, and scrubbing them would silently break
    // worker mode — so they survive the scrub regardless of the allowlist. The
    // wordpress-sample EPHPM_SEED_TOKEN is deliberately absent (it is a token;
    // an operator who needs it names it in [php] env_allowlist).
    "EPHPM_APP_BASE",
    "EPHPM_WORKER_BOOTSTRAP",
    "EPHPM_WP_PATH",
    // Rust / tokio runtime, built after the scrub.
    "RUST_LOG",
    "RUST_BACKTRACE",
    "TOKIO_WORKER_THREADS",
    // Host identity + temp/runtime dirs the runtime and middleware loader use.
    "HOSTNAME",
    "XDG_RUNTIME_DIR",
    "ProgramData",
    // `ephpm dev --xdebug`.
    "XDEBUG_MODE",
];

/// Name prefixes of [`SCRUB_RESERVED_ENV_VARS`] families kept across a scrub.
const SCRUB_RESERVED_ENV_PREFIXES: &[&str] = &["OTEL_"];

/// Core Windows environment variables kept across a scrub regardless of the
/// operator's `[php] env_allowlist`.
///
/// Unlike Linux — where a server process needs almost nothing from the
/// environment — core Windows behaviour reads it directly: `SystemRoot` /
/// `windir` locate `ws2_32.dll` and the DNS resolver (dropping `SystemRoot`
/// breaks Winsock and name resolution outright), `COMSPEC` / `PATHEXT` are the
/// shell-out contract, and `TEMP` / `TMP` locate the temp directory that
/// [`std::env::temp_dir`] (vhost state root, snapshot/backup staging) resolves
/// after the scrub — losing them relocates those files to `C:\WINDOWS`.
/// `COMPUTERNAME` is this node's snapshot identity on Windows
/// (`ephpm_server::kv_snapshot::host_name`, which has no `gethostname` path
/// there), so scrubbing it silently orphans the pre-upgrade KV snapshot. The
/// user-profile dirs (`USERPROFILE`, `APPDATA`, `LOCALAPPDATA`) are where
/// libraries put per-user state. None of these is a secret.
#[cfg(windows)]
pub const SCRUB_RESERVED_ENV_VARS_PLATFORM: &[&str] = &[
    "SystemRoot",
    "windir",
    "SystemDrive",
    "TEMP",
    "TMP",
    "COMPUTERNAME",
    "COMSPEC",
    "PATHEXT",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
];

/// Core non-Windows environment variables kept across a scrub regardless of the
/// operator's `[php] env_allowlist`.
///
/// `TMPDIR` (and the `TMP` / `TEMP` fallbacks some libraries honour) is what
/// [`std::env::temp_dir`] resolves, and several things run it *after* the scrub
/// (the per-vhost state root, snapshot/backup staging). Dropping `TMPDIR` would
/// silently relocate those under `/tmp` instead of the operator's chosen temp
/// directory. These are paths, not secrets.
#[cfg(not(windows))]
pub const SCRUB_RESERVED_ENV_VARS_PLATFORM: &[&str] = &["TMPDIR", "TMP", "TEMP"];

/// Compare two environment variable names with the platform's case rule.
///
/// Windows environment names are case-insensitive (`Path`, `SystemRoot`,
/// `systemroot` all name the same variable), so a keep-set / allowlist that
/// matched case-sensitively would miss a differently-cased spelling and scrub a
/// variable it meant to keep — breaking the runtime. Linux names are
/// case-sensitive, so the comparison stays exact there.
#[must_use]
fn env_name_eq(a: &str, b: &str) -> bool {
    if cfg!(windows) { a.eq_ignore_ascii_case(b) } else { a == b }
}

/// Whether `name` begins with `prefix`, under the platform's case rule (see
/// [`env_name_eq`]). Used for the `LC_*` / `OTEL_` style prefix globs.
#[must_use]
fn env_name_has_prefix(name: &str, prefix: &str) -> bool {
    if cfg!(windows) {
        name.len() >= prefix.len()
            && name.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
    } else {
        name.starts_with(prefix)
    }
}

/// Whether `name` is permitted by `allowlist` (the `[php] env_allowlist`).
///
/// Each entry is either an exact variable name or — when it ends in `*` — a
/// prefix glob (`LC_*` matches `LC_ALL`, `LC_TIME`, ...). A bare `*` matches
/// everything (an operator's explicit "keep it all", the allowlist spelling of
/// disabling the scrub). Empty entries never match. Matching is case-sensitive
/// on Linux and case-insensitive on Windows (see [`env_name_eq`]), tracking the
/// OS's own rule for environment names.
#[must_use]
pub fn env_allowlist_matches(allowlist: &[String], name: &str) -> bool {
    allowlist.iter().any(|entry| match entry.strip_suffix('*') {
        Some(prefix) => env_name_has_prefix(name, prefix),
        None => !entry.is_empty() && env_name_eq(entry, name),
    })
}

/// Whether `name` is a variable ePHPm itself (or the OS) still needs after the
/// scrub (see [`SCRUB_RESERVED_ENV_VARS`] and
/// [`SCRUB_RESERVED_ENV_VARS_PLATFORM`]), so the scrubber keeps it regardless of
/// the operator's allowlist. Case-insensitive on Windows (see [`env_name_eq`]).
#[must_use]
pub fn env_scrub_reserved(name: &str) -> bool {
    SCRUB_RESERVED_ENV_VARS.iter().any(|r| env_name_eq(r, name))
        || SCRUB_RESERVED_ENV_VARS_PLATFORM.iter().any(|r| env_name_eq(r, name))
        || SCRUB_RESERVED_ENV_PREFIXES.iter().any(|p| env_name_has_prefix(name, p))
}

/// An `EPHPM_*` environment variable that maps to no configuration key, so
/// figment drops it on the floor (the root [`Config`] is deliberately
/// lenient — see its docs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnmappedEnvVar {
    /// The variable name as found in the environment.
    pub name: String,
    /// The double-underscore spelling the operator most likely meant, when
    /// the name looks like a single-underscore attempt at a nested key
    /// (`EPHPM_SERVER_LISTEN` → `EPHPM_SERVER__LISTEN`).
    pub suggestion: Option<String>,
}

/// Find the `EPHPM_*` variables among `names` that map to no configuration
/// key and are not a known non-config variable.
///
/// figment's `Env::prefixed("EPHPM_").split("__")` nests on a **double**
/// underscore, so `EPHPM_SERVER_LISTEN` becomes a top-level key
/// `server_listen`, which the lenient root silently ignores — the server
/// starts on the default listener with nothing in the logs. Startup calls
/// this and warns once per hit. It never errors: the root has to stay
/// lenient for `EPHPM_SERVICE_LOG_FILE` and the harness variables.
///
/// A name with `__` whose first segment is a real section is considered
/// mapped — anything wrong *below* the section is already a hard error from
/// that section's `deny_unknown_fields`.
#[must_use]
pub fn unmapped_env_vars<I, S>(names: I) -> Vec<UnmappedEnvVar>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut out = Vec::new();
    for name in names {
        let name = name.as_ref();
        // figment matches the prefix case-insensitively.
        let Some(rest) =
            name.get(..6).filter(|p| p.eq_ignore_ascii_case("EPHPM_")).map(|_| &name[6..])
        else {
            continue;
        };
        if rest.is_empty() {
            continue;
        }
        let upper = rest.to_ascii_uppercase();
        if NON_CONFIG_ENV_VARS.contains(&upper.as_str())
            || NON_CONFIG_ENV_PREFIXES.iter().any(|p| upper.starts_with(p))
        {
            continue;
        }
        let lower = rest.to_ascii_lowercase();
        let first = lower.split("__").next().unwrap_or_default();
        if TOP_LEVEL_SECTIONS.contains(&first) {
            continue;
        }
        // Single-underscore attempt at a nested key: `<section>_<key>`.
        let suggestion = TOP_LEVEL_SECTIONS.iter().find_map(|section| {
            let tail = lower.strip_prefix(section)?.strip_prefix('_')?;
            (!tail.is_empty() && !lower.contains("__")).then(|| {
                format!(
                    "{}{}__{}",
                    &name[..6],
                    section.to_ascii_uppercase(),
                    &rest[section.len() + 1..]
                )
            })
        });
        out.push(UnmappedEnvVar { name: name.to_string(), suggestion });
    }
    out
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("failed to load configuration: {0}")]
    Load(#[from] Box<figment::Error>),

    /// A loaded config is internally inconsistent (e.g. worker mode without a
    /// resolvable `[php.worker] script`). Surfaced by [`Config::validate`].
    #[error("invalid configuration: {0}")]
    Validation(String),
}

/// Top-level ePHPm configuration.
///
/// `Default` delegates to each section's own `Default` impl (all of
/// `ServerConfig`/`PhpConfig`/... define one), so `Config::default()` yields
/// the same values as loading an empty TOML file.
///
/// # Unknown keys are rejected — per section, not at the root
///
/// **Every section struct is `#[serde(deny_unknown_fields)]`**, so an
/// unrecognized key under `[server]`, `[php]`, `[db.*]`, `[kv]`, `[cluster]`,
/// `[opcache]` or `[[middleware]]` fails startup with an error naming the key.
/// A key this binary does not declare is far more likely to be a typo, or a
/// knob from a newer version, than something safe to ignore — and ignoring it
/// silently turns an operator's explicit instruction into a no-op that every
/// health check reports green. That is the defect #429 hit with
/// `[db.sqlite.replication] per_site`; this generalizes the fix.
///
/// Knobs that were **removed** stay *declared* (see [`DeprecatedSqldConfig`]
/// and `ReplicationConfig::cdc_experimental`) so upgrading configs keep
/// parsing and get a warning or a migration message, not a bare "unknown
/// field".
///
/// ## Two deliberate exceptions
///
/// 1. **This struct — the root — is lenient.** `Config::load` merges
///    `Env::prefixed("EPHPM_")`, which is unfiltered: *every* `EPHPM_*`
///    variable in the environment becomes a top-level key, including ones that
///    are not configuration. ePHPm sets one itself — the Windows service
///    wrapper exports `EPHPM_SERVICE_LOG_FILE` before the server starts, which
///    figment turns into a top-level `service_log_file` — and the e2e harness
///    sets `EPHPM_URL` / `EPHPM_BINARY`. A strict root would make ePHPm refuse
///    to start as a Windows service. Nested sections have no such exposure:
///    nothing sets an `EPHPM_*` variable containing the `__` nesting
///    separator, so every key that reaches a section came from an operator
///    asking for something. The cost of the lenient root: an operator
///    variable mis-spelled with a single underscore at the first boundary
///    (`EPHPM_SERVER_LISTEN` instead of `EPHPM_SERVER__LISTEN`) lands here as
///    an unknown top-level key and is silently ignored. Pinned by
///    `config_root_stays_lenient_so_non_config_env_vars_cannot_block_startup`.
/// 2. **[`DeprecatedSqldConfig`] is lenient**, because tolerating keys this
///    binary no longer declares is its entire purpose.
///
/// Adding a section means adding a case to
/// `unknown_keys_are_rejected_in_every_strict_section`.
#[derive(Debug, Default, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub php: PhpConfig,
    #[serde(default)]
    pub db: DbConfig,
    #[serde(default)]
    pub kv: KvConfig,
    #[serde(default)]
    pub cluster: ClusterConfig,

    /// Native middleware chain (`[[middleware]]` blocks). Each mount resolves
    /// at startup to a builtin compiled into the binary, a `php:` script, or a
    /// shared library (`.so`/`.dylib`/`.dll`) — see the loader in
    /// `ephpm-server`. The native request phase runs on PHP-bound **and**
    /// static-file requests (and on `/_ephpm/auth/…`), before the request
    /// body is read unless `[server.request] middleware_body_limit > 0`.
    /// Mounts run in ascending `order`.
    ///
    /// Default: empty (no middleware loaded).
    #[serde(default)]
    pub middleware: Vec<MiddlewareMount>,

    /// OPcache clustering settings (`[opcache]`).
    ///
    /// Governs cluster-wide OPcache invalidation. See [`OpcacheConfig`].
    #[serde(default)]
    pub opcache: OpcacheConfig,

    /// Distributed scheduled jobs (`[cron]` + `[[cron.jobs]]`).
    ///
    /// Declarative cron that runs exactly once across a cluster. See
    /// [`CronConfig`].
    #[serde(default)]
    pub cron: CronConfig,

    /// The config file this was loaded from, if any.
    ///
    /// Set by [`Config::load`]; `None` for [`Config::default_config`] (dev
    /// mode) and any programmatically-built config. The distributed cron
    /// scheduler needs it to spawn `ephpm exec --config <path>` /
    /// `ephpm php --config <path>` children that see the same configuration
    /// this server did. Not a deserialized key (`#[serde(skip)]`), so it never
    /// appears in TOML or the `EPHPM_*` env lane.
    #[serde(skip)]
    pub source_path: Option<PathBuf>,
}

impl Config {
    /// Environment variable names this config references as `env:NAME`
    /// string values inside a `[[middleware]]` mount's `config` table (e.g.
    /// the `github-auth` module's `client_secret = "env:GH_CLIENT_SECRET"`).
    ///
    /// Startup uses this to keep the unmapped-`EPHPM_*` warning
    /// ([`unmapped_env_vars`]) quiet for an operator who names such a secret
    /// `EPHPM_SOMETHING`: the variable *is* read, just not as a config key.
    #[must_use]
    pub fn env_references(&self) -> Vec<String> {
        fn walk(value: &serde_json::Value, out: &mut Vec<String>) {
            match value {
                serde_json::Value::String(s) => {
                    if let Some(name) = s.trim().strip_prefix("env:")
                        && !name.is_empty()
                        && !out.iter().any(|n| n == name)
                    {
                        out.push(name.to_string());
                    }
                }
                serde_json::Value::Array(items) => items.iter().for_each(|v| walk(v, out)),
                serde_json::Value::Object(map) => map.values().for_each(|v| walk(v, out)),
                _ => {}
            }
        }
        let mut out = Vec::new();
        for mount in &self.middleware {
            if let Some(config) = &mount.config {
                walk(config, &mut out);
            }
        }
        out
    }
}

/// One middleware mount (`[[middleware]]`).
///
/// ```toml
/// [[middleware]]
/// library = "rate-limit"
/// match = "/api/*"
/// order = 20
/// config = { per_ip_rps = 50, burst = 100 }
///
/// # EXPERIMENTAL: plain-PHP middleware, no compiler and no shared library.
/// [[middleware]]
/// library = "php:middleware.php"
/// match = "/api/*"
/// order = 30
/// ```
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MiddlewareMount {
    /// Module to run. Resolved in three steps:
    ///
    /// 1. A `php:` prefix selects the **PHP middleware lane** (EXPERIMENTAL) —
    ///    the rest of the value is a path to a `.php` file, relative to the
    ///    request's document root. See [`MiddlewareMount::php_script`].
    /// 2. Otherwise the value is checked against the builtin registry — the
    ///    twelve modules compiled into every binary, no dlopen: `jwt`,
    ///    `session-cookie`, `cors`, `ratelimit`/`rate-limit`,
    ///    `security-headers`, `api-key`, `ip-allowlist`, `maintenance-mode`,
    ///    `redirect`, `request-id`, `header-transform` and `preview-gate`,
    ///    plus their `ephpm-middleware-*` long forms (`-`/`_`
    ///    interchangeable).
    /// 3. Anything else is a shared library: either a bare name (resolved
    ///    through the middleware search path with a platform suffix, e.g.
    ///    `auth-jwt` → `auth-jwt.linux-x86_64.so`) or an explicit path — a
    ///    value containing a path separator or a file extension is used as-is.
    ///
    /// Must not be empty (enforced by [`Config::validate`]).
    pub library: String,

    /// Glob the request path must match for this mount to run. `*` matches
    /// any character sequence (including `/`); everything else is literal.
    ///
    /// Default: unset (the middleware runs on every request that reaches the
    /// chain — PHP-bound and static-file alike; a `php:` mount runs only on
    /// PHP requests).
    #[serde(rename = "match", default)]
    pub match_pattern: Option<String>,

    /// Position in the middleware chain. Lower values run first; mounts with
    /// equal `order` keep their declaration order. Required — no default.
    pub order: u32,

    /// Configuration table for the module, serialised to JSON and passed to
    /// its `init`. On a `php:` mount the same JSON is what
    /// `ephpm_middleware_config()` returns to the script.
    ///
    /// The table's *shape* belongs to the module, so it is not validated here.
    /// It is not unchecked, though: every in-tree builtin declares the keys it
    /// reads (`ephpm_middleware::Middleware::CONFIG_KEYS`) and a mount naming
    /// a key its module does not read fails startup, rather than running the
    /// module's defaults with no diagnostic (issue #473). A third-party
    /// `dlopen`ed module is checked only if it made the same declaration; a
    /// `php:` mount's payload is the script's own business.
    ///
    /// Default: unset (the module's `init` receives NULL; a `php:` mount's
    /// `ephpm_middleware_config()` returns `null`).
    #[serde(default)]
    pub config: Option<serde_json::Value>,
}

/// Prefix that selects the PHP middleware lane in `library`.
pub const PHP_MIDDLEWARE_PREFIX: &str = "php:";

/// Maximum PHP middleware mounts that may run for one request.
///
/// Matches `MAX_REQUEST_MIDDLEWARE` in `crates/ephpm-php/ephpm_wrapper.c`;
/// [`Config::validate`] refuses a config that declares more so the C-side cap
/// can never silently drop a mount.
pub const MAX_PHP_MIDDLEWARE: usize = 16;

impl MiddlewareMount {
    /// The document-root-relative script path when this is a `php:` mount.
    ///
    /// `None` for builtin and shared-library mounts. The returned path is the
    /// raw configured value; [`Config::validate`] has already rejected the
    /// unsafe shapes (empty, absolute, `..`, backslash, Windows drive prefix),
    /// so a value that survives validation can be joined onto a document root
    /// without escaping it.
    #[must_use]
    pub fn php_script(&self) -> Option<&str> {
        self.library.strip_prefix(PHP_MIDDLEWARE_PREFIX)
    }
}

/// HTTP server configuration.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    /// Address to listen on (e.g. "0.0.0.0:8080").
    #[serde(default = "default_listen")]
    pub listen: String,

    /// Document root directory for serving files.
    #[serde(default = "default_document_root")]
    pub document_root: PathBuf,

    /// Virtual host directory. Each subdirectory is named after a domain.
    ///
    /// When set, the `Host` header is matched against subdirectory names.
    /// Matched sites use the subdirectory as their document root.
    /// Unmatched hosts fall back to `document_root`.
    ///
    /// The `Host` value is normalized (port/trailing-dot stripped, lowercased)
    /// and validated against a strict DNS-label allowlist before it is joined
    /// onto this directory, so a crafted header cannot escape it via `..` or a
    /// path separator (see the router's `is_valid_site_key`). Malformed hosts
    /// are rejected with 404 independently of `[server.request] trusted_hosts`.
    ///
    /// Omit to disable vhosting (single-site mode).
    #[serde(default)]
    pub sites_dir: Option<PathBuf>,

    /// **Multi-tenant only.** Directory of **operator-supplied per-site
    /// overrides**, one file per virtual host.
    ///
    /// A vhost directory under [`sites_dir`](Self::sites_dir) is the site
    /// **container** — the whole checkout, including the parts that must not be
    /// reachable over HTTP. Modern PHP frameworks keep their front controller in
    /// a subdirectory (`public/`, `web/`, `htdocs/`, `public_html/`) precisely so
    /// that `composer.json`, `vendor/`, `config/` and `storage/logs/` sit *above*
    /// the web root; serving the container itself publishes all of them. An
    /// override file is how the *operator* (or the provisioning daemon that laid
    /// out the checkout) tells ePHPm a site's real web root — and hands that one
    /// site a PHP file to run before every request:
    ///
    /// ```toml
    /// # <site_overrides_dir>/<site-key>.toml
    /// document_root     = "web"                  # relative to the site container
    /// auto_prepend_file = ".preview-env.php"     # also relative to the container
    /// ```
    ///
    /// Those two keys, plus a `[preview_auth]` section that turns the
    /// per-site preview access gate on (parsed in `ephpm-server`'s
    /// `site_overrides` module), are the **whole** schema, and the boundary
    /// is deliberate:
    /// in the deployment this exists for, the daemon derives the file from a
    /// manifest committed inside the *tenant's* repository, so every value is
    /// transitively tenant-influenced. A free-form `ini` table would therefore
    /// hand a tenant `open_basedir`, `include_path`, `sys_temp_dir`,
    /// `upload_tmp_dir` and `session.save_path` — the very directives derived
    /// per vhost to keep tenants apart. `auto_prepend_file` is safe under the
    /// opposite argument: it can only ever name a file **inside** the tenant's
    /// own container, so it has exactly the reach that tenant's `index.php`
    /// already has. It is honoured in per-request mode only; worker mode owns
    /// the request loop and warns that the key is inert.
    ///
    /// A key ePHPm *implements* whose value it cannot honour — an unreadable or
    /// malformed file, a path that escapes the container, a missing directory —
    /// takes **that one site** out of service (503) rather than falling back to
    /// serving its container. `document_root` is a *narrowing* instruction, so
    /// the old fallback resolved wider than the operator asked for and
    /// published the files the override existed to hide.
    ///
    /// A key ePHPm does **not** implement at all is ignored with a `WARN`
    /// naming the file, the site, the keys and a "did you mean" hint. That is
    /// the one lenient surface outside `ephpm.toml`, and it is deliberate: this
    /// file is written by a separately-released provisioning daemon, so strict
    /// parsing would let one of its routine deploys take every site it manages
    /// off its web root at once.
    ///
    /// A site with no override file behaves **exactly** as it always has: the
    /// container is the document root and nothing is prepended. Nothing about an
    /// existing deployment changes until an override is written.
    ///
    /// # This directory is operator-owned and MUST NOT be tenant-writable
    ///
    /// That is the entire security property, so it is worth stating bluntly:
    ///
    /// * **This is not the application manifest.** It is not `ephpm.yaml`, and
    ///   ePHPm never reads anything from inside a tenant's checkout to decide
    ///   routing. A provisioning daemon that consumes an application manifest is
    ///   welcome to *derive* these files from it; ePHPm only ever reads the
    ///   derived, operator-owned artifact.
    /// * **It must live outside `sites_dir`.** A file inside a site container is
    ///   inside that tenant's `open_basedir` by construction, so the tenant's own
    ///   PHP can rewrite it. Startup fails closed if this path is inside
    ///   `sites_dir`.
    /// * Ordinary filesystem permissions are what keep it operator-owned; ePHPm
    ///   cannot verify that for you beyond the containment check above.
    ///
    /// # It can never widen `open_basedir`
    ///
    /// An override may only *narrow* which files are served. `open_basedir`
    /// stays the site container, and is structurally unreachable from these
    /// files. All tenants share one process and one uid (see
    /// [`run_as_user`](Self::run_as_user)), so `open_basedir` is the primary
    /// cross-tenant boundary and is not per-site configurable.
    ///
    /// Both declared paths are validated as if hostile — relative, no `..`, no
    /// backslash, canonicalized and required to resolve inside the site
    /// container (a directory for `document_root`, a regular file for
    /// `auto_prepend_file`). "The daemon validated it" is a claim about another
    /// codebase's current behaviour, not an invariant ePHPm can enforce. A
    /// rejected or malformed override logs a warning and takes that site out of
    /// service — never a silent fallback to the wider root.
    ///
    /// For `auto_prepend_file` that containment check is the first of two
    /// independent boundaries: PHP opens the file through its stream layer,
    /// which re-checks the **realpath** against `open_basedir`. A tenant that
    /// swaps a validated prepend for a symlink out of its container after the
    /// check has run gets a fatal at include time, not a read.
    ///
    /// # File naming
    ///
    /// `<site_overrides_dir>/<site-key>.toml`, where `<site-key>` is the
    /// **canonical site key** — the same validated `[a-z0-9._-]` string that
    /// names the vhost directory under `sites_dir`, selects `<dir>/<key>.db`, and
    /// derives the `pdo_mysql` credential. A file whose name does not match a
    /// site key is simply never read: the site serves its container, silently.
    ///
    /// Unset (the default) disables the mechanism entirely. Ignored in
    /// single-site mode (`sites_dir` unset), where `document_root` already *is*
    /// the web root and there are no tenants to distinguish.
    ///
    /// Default: unset. Env: `EPHPM_SERVER__SITE_OVERRIDES_DIR`.
    #[serde(default)]
    pub site_overrides_dir: Option<PathBuf>,

    /// Directory a per-site override's `file:` indirection may read a secret
    /// from — the allowlist root for both `[env]` values spelled
    /// `file:<path>` (e.g. `SECURITY_SALT = "file:/etc/ephpm/secrets/security_salt"`)
    /// and `[preview_auth] session_secret = "file:<path>"`.
    ///
    /// Override files are **tenant-influenced** (a provisioning daemon derives
    /// them from tenant input), so an unconstrained `file:` read would let one
    /// tenant's override disclose any file the server can read — a cross-tenant
    /// disclosure primitive. Every `file:` target is therefore confined to this
    /// directory: the path must be **absolute**, its canonical form (after `..`
    /// and symlinks are resolved) must sit **inside** this directory, it must be
    /// a **regular file**, and it is read with a 64 KiB cap. A target that fails
    /// any of these is skipped (for `[env]`) or fails the preview closed (for
    /// `session_secret`), with a warning that never logs the file's contents.
    ///
    /// Must be a path no tenant can write. Consulted only in multi-tenant mode
    /// (where per-site overrides apply at all).
    ///
    /// Default: `/etc/ephpm/secrets`. Env: `EPHPM_SERVER__SITE_SECRETS_DIR`.
    #[serde(default = "default_site_secrets_dir")]
    pub site_secrets_dir: PathBuf,

    /// Unprivileged user to drop to after binding privileged ports and
    /// opening root-owned files (Unix only).
    ///
    /// Accepts a numeric uid (e.g. `"1000"`) or a username resolved via
    /// `getpwnam` (e.g. `"www-data"`). When set and the process starts as
    /// root, ePHPm binds every listener, starts the DB proxies, and opens the
    /// generated php.ini **as root**, then permanently drops to this uid
    /// (and [`run_as_group`](Self::run_as_group)) with `setgroups` +
    /// `setgid` + `setuid` before it begins serving. The drop is
    /// process-wide (glibc broadcasts it to every thread) and irreversible —
    /// startup fails closed if the effective uid is still 0 afterwards.
    ///
    /// **This is a single non-root uid for the whole process, not a
    /// per-tenant uid.** It removes the root-escalation blast radius (a
    /// PHP/FFI compromise no longer runs as root), but every tenant still
    /// shares this one uid, so cross-tenant isolation still rests on
    /// `open_basedir` + the `disable_functions` denylist, not on kernel
    /// permissions. See the multi-tenant guide.
    ///
    /// Before dropping, ePHPm `chown`s the directories it must keep writing
    /// after the drop to the target uid/gid: `[db.sqlite] dir` (per-site
    /// database files), the per-vhost temp/session base
    /// (`<tmpdir>/ephpm-vhosts`), and the ACME cache directory when TLS-ACME
    /// is configured.
    ///
    /// Default: unset (no privilege drop — the process keeps whatever uid it
    /// was started with). Ignored with a startup warning on Windows and when
    /// the process is not running as root.
    #[serde(default)]
    pub run_as_user: Option<String>,

    /// Unprivileged group to drop to alongside
    /// [`run_as_user`](Self::run_as_user) (Unix only).
    ///
    /// Accepts a numeric gid or a group name resolved via `getgrnam`. Only
    /// consulted when `run_as_user` is set. When omitted, the target group
    /// is the user's primary group (for a named user) or the same numeric id
    /// as the uid (for a numeric user). Supplementary groups are dropped.
    ///
    /// Default: unset.
    #[serde(default)]
    pub run_as_group: Option<String>,

    /// **Fail closed on a dangerous privilege posture** (Unix).
    ///
    /// Multi-tenant breakout audit finding **F3**: nothing forces ePHPm off
    /// root. When the process runs as `euid == 0` with no
    /// [`run_as_user`](Self::run_as_user) to drop to, every tenant's PHP — and
    /// anything that breaks out of the in-process engine — executes as **host
    /// root**. [`run_as_user`](Self::run_as_user) is a *no-op* when unset, so
    /// that posture used to come up silently with every health check green.
    ///
    /// When this resolves to `true` and the process is root with no
    /// `run_as_user`, startup **fails closed** with an explanatory error
    /// (mirroring the existing exposed-DB-listener warnings) instead of serving
    /// as root. The remedy is to set `run_as_user` (recommended) or, if running
    /// as root with no drop is genuinely intended (e.g. an external sandbox
    /// already confines the process), set this to `false` to acknowledge it.
    ///
    /// Regardless of this flag, a root process with no `run_as_user` always
    /// emits a loud `WARN` at startup — this flag only controls whether the
    /// dangerous posture is *fatal*.
    ///
    /// Default (absent): **`true` in multi-tenant mode** (`sites_dir` set),
    /// `false` otherwise. Single-tenant deployments are unchanged unless they
    /// opt in explicitly. Ignored on non-Unix and in `ephpm dev` (a developer
    /// iterating locally is downgraded to a WARN, never blocked).
    ///
    /// Env: `EPHPM_SERVER__REQUIRE_PRIVILEGE_DROP`.
    #[serde(default)]
    pub require_privilege_drop: Option<bool>,

    /// **Self-applied Landlock filesystem sandbox** on the PHP execution engine
    /// (Linux only). Multi-tenant breakout audit finding **F3**.
    ///
    /// Even after a privilege drop, the in-process PHP engine can open any file
    /// the process uid can — cross-tenant isolation rests entirely on
    /// `open_basedir` + `disable_functions`, with no kernel backstop. This knob
    /// arms a **Landlock** ruleset on every thread that executes tenant PHP (the
    /// per-request pool, the worker pool, the Xdebug debug lane), restricting
    /// that thread to the paths ePHPm legitimately needs — the site trees, the
    /// per-vhost state root, the embedded-database directory, and the standard
    /// read-only system directories a program needs to run. Everything else —
    /// `/etc/ephpm` (the cluster secret), `/etc/ssl/private` (TLS keys),
    /// `/etc/shadow`, `/root`, other tenants' home directories — becomes
    /// unreachable, enforced by the kernel even against root. It reuses the same
    /// mechanism as the out-of-process `ephpm exec` sandbox.
    ///
    /// Accepted values (fail closed on a typo — a silently-ignored security
    /// knob is worse than none):
    ///
    /// * `"auto"` (default) — **secure by default in multi-tenant mode**: enable
    ///   when multi-tenant (`sites_dir` set) and the kernel enforces Landlock
    ///   (≥ 5.13, ABI 1), and **fail startup closed** if the kernel does not —
    ///   the same posture [`require_privilege_drop`](Self::require_privilege_drop)
    ///   takes, because a node that isolates tenants must not run the shared-uid
    ///   PHP engine without the kernel backstop. Single-tenant: left off (opt in
    ///   with `"enforce"`). There is deliberately no "warn and serve unsandboxed"
    ///   tier — use `"off"` to accept that explicitly.
    /// * `"enforce"` — require it regardless of tenancy: startup **fails closed**
    ///   if the kernel does not enforce Landlock, and a thread that cannot arm
    ///   the sandbox refuses to serve. Use this to sandbox a single-tenant node.
    /// * `"off"` — disabled. The explicit escape hatch; startup logs a loud
    ///   `WARN` in multi-tenant mode so opting out of the secure default is never
    ///   silent.
    ///
    /// Landlock governs filesystem access only; it does not restrict the
    /// network, and already-open file descriptors (listeners, the loaded config,
    /// the generated `php.ini`, TLS keys) keep working. Ignored on non-Linux
    /// (Windows/macOS unaffected) and in `ephpm dev`.
    ///
    /// Env: `EPHPM_SERVER__SELF_SANDBOX`.
    #[serde(default = "default_self_sandbox")]
    pub self_sandbox: String,

    /// Optional domain suffix to strip from incoming `Host` headers when
    /// resolving vhosts. When set (e.g. `.localhost`), a directory named
    /// `~/sites/blog/` matches `Host: blog.localhost` — the suffix is
    /// stripped before the registry lookup and the on-disk lazy fallback.
    ///
    /// **Must begin with a dot.** `Config::validate` rejects a dotless suffix at
    /// startup (issue #397): the leading dot is what makes only a genuine
    /// subdomain match. A dotless suffix would let the apex host `Host: <suffix>`
    /// strip to the empty vhost key, which resolves the whole `sites_dir` as one
    /// virtual host — collapsing every tenant into a single `open_basedir`.
    ///
    /// Primarily used by `ephpm dev --sites` so developers can keep short
    /// directory names while testing with `*.localhost` URLs. Production
    /// deployments typically leave this unset and name directories with
    /// the full FQDN (`~/sites/blog.example.com/`).
    ///
    /// The stripped name is the tenant's **whole** identity, not just its
    /// document-root lookup key: `Host: blog.localhost` and `Host: blog` are
    /// one tenant and therefore share one database, one private temp/session
    /// directory, one KV keyspace and one set of `DB_*` credentials. (Before
    /// issue #290 the database key was derived without stripping the suffix, so
    /// the same tenant silently used two database files depending on how it was
    /// addressed.)
    #[serde(default)]
    pub sites_domain_suffix: Option<String>,

    /// Exact-host **aliases**: extra hostnames a virtual host answers to, as a
    /// map from hostname to the canonical site key (the directory name under
    /// [`sites_dir`](Self::sites_dir)).
    ///
    /// ```toml
    /// [server.host_map]
    /// "api.whatsupnails.com" = "admin"
    /// "www.whatsupnails.com" = "whatsupnails.com"
    /// ```
    ///
    /// Consulted **first** by the router, on the normalized `Host` (port and
    /// trailing dot stripped, lowercased) and *before*
    /// [`sites_domain_suffix`](Self::sites_domain_suffix) is stripped: an exact
    /// hit is authoritative for that host, every other host takes the existing
    /// suffix-strip → directory-name path, so the two coexist. The resolved
    /// **site key stays canonical** — the per-site database, `pdo_mysql`
    /// credential, KV keyspace and temp/session root all derive from the mapped
    /// key, never from the alias — while PHP still sees the real request host
    /// in `$_SERVER['HTTP_HOST']`. Alias hosts remain subject to
    /// `[server.request] trusted_hosts`.
    ///
    /// Fail closed at startup (`Config::validate`): requires `sites_dir`; each
    /// alias must be a port-free DNS name that is itself a valid vhost key
    /// (it is lowercased and a trailing dot removed, and two aliases that
    /// normalize to the same host are refused); each target must be a valid
    /// canonical site key. Whether the target directory *exists* can only be
    /// known once `sites_dir` is read (sites are discovered lazily), so a target
    /// with no directory is a startup `WARN` naming the alias, and that alias
    /// then resolves like an unknown host — the default document root with
    /// **no** tenant identity — never a `sites_dir` join on the alias.
    ///
    /// Default: empty (byte-identical routing to a build without the knob).
    /// Env: not settable (a table).
    #[serde(default)]
    pub host_map: BTreeMap<String, String>,

    /// Index file names to try when a directory is requested.
    #[serde(default = "default_index_files")]
    pub index_files: Vec<String>,

    /// Entrypoint script names to try, in order, when a WebSocket upgrade
    /// request arrives — the `index_files` of the WebSocket path.
    ///
    /// Resolved against the **vhost's** document root, so each virtual host has
    /// its own WebSocket handler (or none). The first name that exists on disk
    /// wins and receives every event for connections upgraded on that vhost:
    /// `connect`, `message` and `disconnect`, distinguished by
    /// `$_SERVER['WS_EVENT']`.
    ///
    /// If **no** name in this list exists in the resolved document root, the
    /// upgrade request is answered `404` — it never falls through to static
    /// files, `index.php`, or the `[server] fallback` chain. A vhost that has
    /// not opted into WebSockets therefore cannot accidentally serve one.
    ///
    /// Only consulted when `[server.websocket] enabled = true`; with the
    /// feature off, upgrade requests are routed exactly as any other GET.
    ///
    /// Default: `["websocket.php"]`. Env override:
    /// `EPHPM_SERVER__WEBSOCKET_FILES`.
    #[serde(default = "default_websocket_files")]
    pub websocket_files: Vec<String>,

    /// Fallback chain for URL resolution. Checked in order for each request.
    ///
    /// Supported variables:
    /// - `$uri` — the request path (e.g. `/blog/hello`)
    /// - `$query_string` — the raw query string
    ///
    /// Entries ending with `/` are treated as directories (index files checked).
    /// The last entry is the fallback — if it starts with `=` it's a status code
    /// (e.g. `=404`), otherwise it's an internal rewrite target.
    ///
    /// Default: `["$uri", "$uri/", "/index.php?$query_string"]`
    #[serde(default = "default_fallback")]
    pub fallback: Vec<String>,

    /// Ordered **rewrite rules** evaluated at routing time, *before* the
    /// [`fallback`](Self::fallback) chain. Each rule is a `regex` matched
    /// against the request's (percent-decoded) path and a `to` target with
    /// capture substitution (`${1}`..`${9}`) and optional query output:
    ///
    /// ```toml
    /// [[rewrite]]
    /// regex = "^/l/([a-zA-Z0-9/]+)$"
    /// to    = "/l.php?i=${1}"
    /// ```
    ///
    /// First-match-wins (Apache `[L]`); the rewrite is internal (never a `3xx`)
    /// and the script is re-resolved from the new path. If `to` contains `?`,
    /// everything after it *replaces* the query string and reaches PHP as
    /// `QUERY_STRING` / `$_GET` with slashes preserved. This is the mechanism
    /// for hosting a legacy `.htaccess` app (e.g. Sendy) with multiple
    /// top-level scripts; see [`crate::rewrite`] and the reference docs.
    ///
    /// Here under `[server]` the rules apply in **single-site** mode. In
    /// multi-tenant mode (`sites_dir`) a vhost's rules live in its operator-
    /// owned override file (`<site_overrides_dir>/<site-key>.toml`) instead, and
    /// a site that declares any uses those in place of this list.
    ///
    /// A malformed `regex`, or a `to` whose static path escapes the document
    /// root, is a hard startup error naming the rule. Empty (the default) =
    /// routing is byte-identical to a build without the feature.
    #[serde(default)]
    pub rewrite: Vec<RewriteRule>,

    /// Preview-host preset (`[server] preview = true`).
    ///
    /// One switch that makes an instance sane to run as a **not-production**
    /// PR-preview host. When `true`:
    ///
    /// - Every `[server.limits]` knob that the operator did NOT set explicitly
    ///   resolves to a preview default instead of "off":
    ///   `max_connections = 256`, `per_ip_max_connections = 32`,
    ///   `per_ip_rate = 10.0`, `per_ip_burst = 50`, `per_site_rate = 5.0`,
    ///   `per_site_burst = 20`. An explicitly set value always wins — including
    ///   an explicit `0`/`0.0`, which disables that limit even under preview.
    ///   See [`ServerConfig::effective_limits`].
    /// - Every HTTP response carries `X-Ephpm-Preview: 1`, so a preview
    ///   instance can never be mistaken for production by tooling or humans.
    ///
    /// Startup logs exactly which limits the preset supplied and which were
    /// operator-set (never silent). Env override: `EPHPM_SERVER__PREVIEW=true`.
    ///
    /// Default: `false` (no preset, no marker header; `[server.limits]`
    /// resolves to its regular all-off defaults).
    #[serde(default)]
    pub preview: bool,

    /// Number of async I/O threads — the tokio runtime's worker threads, which
    /// accept connections, parse HTTP, run middleware and serve static files.
    ///
    /// This does **not** size PHP execution: PHP runs on ePHPm's own dedicated
    /// pool sized by `[php] concurrency`, and blocking work (file I/O) runs on
    /// tokio's separate blocking pool, which this knob leaves alone. Lowering
    /// it trades HTTP-side parallelism for fewer runnable threads competing
    /// with PHP for CPU.
    ///
    /// `0` (**default**) keeps tokio's own choice: the `TOKIO_WORKER_THREADS`
    /// environment variable when set, otherwise the host's available
    /// parallelism (logical CPUs, cgroup- and affinity-aware). A non-zero value
    /// is used as-is and takes precedence over `TOKIO_WORKER_THREADS`. Startup
    /// logs the effective value and its source at INFO.
    ///
    /// Env override: `EPHPM_SERVER__IO_THREADS=8`.
    ///
    /// Default: `0` (tokio default).
    #[serde(default)]
    pub io_threads: usize,

    /// Request limits.
    #[serde(default)]
    pub request: RequestConfig,

    /// Connection timeouts.
    #[serde(default)]
    pub timeouts: TimeoutsConfig,

    /// Response settings.
    #[serde(default)]
    pub response: ResponseConfig,

    /// Static file serving settings.
    #[serde(default, rename = "static")]
    pub static_files: StaticConfig,

    /// PHP `ETag` cache settings.
    #[serde(default, rename = "php_etag_cache")]
    pub php_etag_cache: PhpETagCacheConfig,

    /// Security settings.
    ///
    /// `None` when the `[server.security]` section is absent from the TOML
    /// (and no `EPHPM_SERVER__SECURITY__*` env var is set). Presence of the
    /// section — including one created only by such an env var — feeds into
    /// the resolved defaults for `open_basedir`, `disable_shell_exec` and
    /// `multi_tenant_hardening` — see [`ServerConfig::effective_open_basedir`],
    /// [`ServerConfig::effective_disable_shell_exec`] and
    /// [`ServerConfig::effective_multi_tenant_hardening`].
    #[serde(default)]
    pub security: Option<SecurityConfig>,

    /// Per-vhost kernel network policy (Linux-only). See
    /// [`TenantNetworkConfig`]. Default: disabled — zero cost, no BPF loaded.
    #[serde(default)]
    pub tenant_network: TenantNetworkConfig,

    /// Logging settings.
    #[serde(default)]
    pub logging: LoggingConfig,

    /// Metrics / observability settings.
    #[serde(default)]
    pub metrics: MetricsConfig,

    /// Per-request diagnostics settings.
    #[serde(default)]
    pub diagnostics: DiagnosticsConfig,

    /// Rate limiting and connection limiting.
    #[serde(default)]
    pub limits: LimitsConfig,

    /// Open file cache for static file serving.
    #[serde(default)]
    pub file_cache: FileCacheConfig,

    /// TLS configuration. When present, enables HTTPS.
    #[serde(default)]
    pub tls: Option<TlsConfig>,

    /// HTTP/3 (QUIC) settings.
    #[serde(default)]
    pub http3: Http3Config,

    /// Native WebSocket support (experimental, off by default).
    #[serde(default)]
    pub websocket: WebSocketConfig,

    /// Built-in reverse-proxy rules (`[[server.proxy]]`), evaluated in order.
    ///
    /// Each rule matches on host and path and forwards a matched request to a
    /// single upstream (a single-hop forwarder, **not** an edge load balancer).
    /// Rules are tried top-to-bottom and the **first match wins**; a matched
    /// rule short-circuits all local serving (static files, PHP, native
    /// WebSocket termination). An empty list (the default) disables the feature
    /// entirely — the request path pays one `slice::is_empty()`.
    ///
    /// See [`ProxyRuleConfig`] for the per-rule fields and their validation.
    #[serde(default)]
    pub proxy: Vec<ProxyRuleConfig>,
}

/// One reverse-proxy rule (`[[server.proxy]]`).
///
/// A rule matches on **host** and **path** and forwards the request to one
/// **upstream**. Matching, precedence and the "single-hop forwarder, not a load
/// balancer" scope are described on [`ServerConfig::proxy`].
///
/// # Host matcher (`host`)
///
/// One string, whose syntax selects the match kind (unambiguous on sight):
///
/// | `host` value            | matches                                            |
/// |-------------------------|----------------------------------------------------|
/// | `"app.example.com"`     | exact (case-insensitive; port/trailing-dot ignored)|
/// | `"*.example.com"`       | wildcard — exactly one leftmost label              |
/// | `".example.com"`        | suffix — the apex and any subdomain                |
/// | `"*"` or omitted        | any host                                           |
///
/// # Path matcher (`path` + `path_exact`)
///
/// `path` is a **prefix** by default (`/api` matches `/api`, `/api/v1`, …); the
/// default `"/"` matches every path. Set `path_exact = true` to require the
/// request path to equal `path` exactly. Two explicit fields — never a marker
/// smuggled into the string.
///
/// # Upstream (`upstream`)
///
/// A `http://host[:port]` URL — **scheme + authority only**. Validated at
/// startup (fail-closed, so a mistake never becomes a silent no-op):
///
/// * `https://` upstreams are a **hard error in v1** — TLS to the upstream
///   (client cert stores, SNI) is out of scope; v1 targets loopback plaintext
///   backends. Terminate TLS at this instance and proxy plaintext.
/// * A **path/query/fragment** in the URL is a **hard error in v1** — v1
///   forwards the original request path unchanged and does **no** request-path
///   rewriting (prefix strip/prepend). Give host+port only.
///
/// # Timeouts
///
/// `connect_timeout_secs` bounds the TCP connect to the upstream; a rule that
/// matches an unreachable upstream returns `502 Bad Gateway` within this bound
/// rather than hanging. `read_timeout_secs` bounds the time to receive the
/// upstream **response head** (time-to-first-byte); it deliberately does **not**
/// bound the streamed response body, so Server-Sent Events and long downloads
/// are not cut off. The outer `[server.timeouts] request` ceiling still applies
/// to the whole request exactly as it does to every handler.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProxyRuleConfig {
    /// Host matcher. `None` (omitted) or `"*"` matches any host. See the type
    /// docs for the exact/wildcard/suffix syntax.
    #[serde(default)]
    pub host: Option<String>,

    /// Path matcher. A prefix by default (see [`path_exact`](Self::path_exact)).
    ///
    /// Default: `"/"` (every path). Must begin with `/`.
    #[serde(default = "default_proxy_path")]
    pub path: String,

    /// When `true`, [`path`](Self::path) must equal the request path exactly
    /// rather than being a prefix.
    ///
    /// Default: `false` (prefix match).
    #[serde(default)]
    pub path_exact: bool,

    /// Upstream URL — `http://host[:port]`, scheme + authority only.
    ///
    /// Required. `https://` and any path/query/fragment are startup errors in
    /// v1 (see the type docs).
    pub upstream: String,

    /// TCP connect timeout to the upstream, in seconds.
    ///
    /// A matched-but-unreachable upstream returns `502` within this bound. `0`
    /// means no explicit connect deadline (the OS default applies).
    ///
    /// Default: 5 seconds.
    #[serde(default = "default_proxy_connect_timeout")]
    pub connect_timeout_secs: u64,

    /// Time-to-first-byte timeout for the upstream response head, in seconds.
    ///
    /// Bounds how long ePHPm waits for the upstream to begin responding; it does
    /// **not** bound the streamed body (so SSE/long downloads are unaffected).
    /// `0` disables the head-read deadline (the outer `[server.timeouts] request`
    /// ceiling still applies).
    ///
    /// Default: 60 seconds.
    #[serde(default = "default_proxy_read_timeout")]
    pub read_timeout_secs: u64,
}

impl ProxyRuleConfig {
    /// Validate and normalize the [`upstream`](Self::upstream) URL, returning
    /// the bare `host[:port]` authority ePHPm forwards to.
    ///
    /// This is the single source of truth for the v1 upstream rules; both
    /// [`Config::validate`] (fail-closed at startup) and the server's rule
    /// compiler call it, so they can never disagree about what a valid upstream
    /// is.
    ///
    /// # Errors
    ///
    /// Returns a human-readable message when the URL is not `http://`, uses
    /// `https://`, carries a path/query/fragment or userinfo, or has an empty
    /// or malformed authority — all of which are v1 scope errors, not no-ops.
    pub fn upstream_authority(&self) -> Result<String, String> {
        let raw = self.upstream.trim();
        if raw.strip_prefix("https://").is_some() {
            return Err(format!(
                "upstream {raw:?} uses https:// — TLS to the upstream is not supported in v1 \
                 (v1 targets loopback plaintext backends). Terminate TLS at this instance and \
                 use an http:// upstream."
            ));
        }
        let authority = raw.strip_prefix("http://").ok_or_else(|| {
            format!(
                "upstream {raw:?} must be an absolute http:// URL \
                 (e.g. \"http://127.0.0.1:9000\")"
            )
        })?;
        if authority.is_empty() {
            return Err(format!("upstream {raw:?} has no host"));
        }
        if let Some(pos) = authority.find(['/', '?', '#']) {
            return Err(format!(
                "upstream {raw:?} has a path/query/fragment ({rest:?}) — request-path \
                 rewriting (prefix strip/prepend) is not supported in v1; the original request \
                 path is forwarded unchanged. Give scheme + host + port only.",
                rest = &authority[pos..],
            ));
        }
        if authority.contains('@') {
            return Err(format!(
                "upstream {raw:?} contains userinfo ('@'), which is not supported"
            ));
        }
        // A lightweight authority sanity check (ephpm-config deliberately has no
        // `http` dependency): non-empty host, and if a port is present it must be
        // a valid `u16`. The server re-parses with `http::uri::Authority` as a
        // strict second gate.
        let host_part = if let Some(rest) = authority.strip_prefix('[') {
            // IPv6 literal: `[::1]` or `[::1]:9000`.
            let (inside, after) = rest
                .split_once(']')
                .ok_or_else(|| format!("upstream {raw:?} has an unterminated IPv6 literal"))?;
            if inside.is_empty() {
                return Err(format!("upstream {raw:?} has an empty IPv6 literal"));
            }
            if let Some(port) = after.strip_prefix(':') {
                validate_proxy_port(raw, port)?;
            } else if !after.is_empty() {
                return Err(format!("upstream {raw:?} has trailing junk after the IPv6 literal"));
            }
            inside
        } else if let Some((host, port)) = authority.rsplit_once(':') {
            validate_proxy_port(raw, port)?;
            host
        } else {
            authority
        };
        if host_part.is_empty() {
            return Err(format!("upstream {raw:?} has an empty host"));
        }
        Ok(authority.to_string())
    }

    /// Validate the [`host`](Self::host) matcher syntax.
    ///
    /// # Errors
    ///
    /// Returns a message when a wildcard host is not a single leftmost `*.`
    /// label, or when the host is otherwise empty.
    pub fn validate_host(&self) -> Result<(), String> {
        let Some(host) = self.host.as_deref() else { return Ok(()) };
        let host = host.trim();
        if host.is_empty() {
            return Err("host is empty — omit the key or use \"*\" to match any host".to_string());
        }
        if host == "*" || host.starts_with('.') {
            return Ok(());
        }
        if let Some(rest) = host.strip_prefix("*.") {
            if rest.is_empty() || rest.contains('*') {
                return Err(format!(
                    "host {host:?} is not a valid wildcard — a wildcard matches exactly one \
                     leftmost label, so it must look like \"*.example.com\""
                ));
            }
            return Ok(());
        }
        if host.contains('*') {
            return Err(format!(
                "host {host:?} contains a '*' that is not a leftmost \"*.\" label — the only \
                 wildcard form is a single leftmost label (\"*.example.com\")"
            ));
        }
        Ok(())
    }
}

/// Validate a proxy upstream port component.
fn validate_proxy_port(raw: &str, port: &str) -> Result<(), String> {
    if port.is_empty() {
        return Err(format!("upstream {raw:?} has an empty port after ':'"));
    }
    port.parse::<u16>()
        .map(|_| ())
        .map_err(|_| format!("upstream {raw:?} has an invalid port {port:?} (must be 0-65535)"))
}

/// Request limits configuration (`[server.request]`).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestConfig {
    /// Maximum request body size in bytes. Requests exceeding this limit
    /// receive a 413 Payload Too Large response.
    ///
    /// Default: 10 MiB (`10_485_760`). Set to 0 for unlimited.
    #[serde(default = "default_max_body_size")]
    pub max_body_size: u64,

    /// Maximum total size of request headers in bytes.
    ///
    /// Default: 8192 (8 KiB).
    #[serde(default = "default_max_header_size")]
    pub max_header_size: usize,

    /// Allowed `Host` header values. When non-empty, requests with
    /// a `Host` header not in this list receive a 421 Misdirected Request.
    ///
    /// Prevents host header injection attacks. Matching is
    /// case-insensitive. A bare entry (`"example.com"`) matches that host on
    /// **any** port (`example.com`, `example.com:8080`); an entry that
    /// includes a port (`"example.com:8080"`) matches only that exact
    /// `host:port`. A trailing dot is not stripped, so `example.com.` does
    /// not match `"example.com"`.
    ///
    /// Default: `[]` (all hosts allowed).
    #[serde(default)]
    pub trusted_hosts: Vec<String>,

    /// Maximum number of request-body bytes buffered and exposed to
    /// **request-phase** native middleware through the `request_body` ABI
    /// accessor.
    ///
    /// `0` (the default) **disables** body buffering: the middleware chain runs
    /// before any body byte is read — so a `RESPOND` verdict (auth deny, rate
    /// limit) never pays for the body transfer — and `request_body` returns
    /// empty. This preserves the reject-before-transfer property by default.
    ///
    /// When `> 0` **and** a `[[middleware]]` chain is mounted, the request body
    /// is buffered before the chain so middleware can inspect up to this many
    /// bytes (a longer body is truncated to this limit *for the middleware
    /// view only* — the complete body, subject to `max_body_size`, still
    /// reaches PHP unchanged). Enables webhook/HMAC signature verification,
    /// CSRF-with-body, and payload validation. Note: buffering the body up
    /// front bypasses worker-mode request streaming for such requests.
    ///
    /// Independent of `max_body_size`, which remains the hard cap that 413s an
    /// oversized body. Env override: `EPHPM_SERVER__REQUEST__MIDDLEWARE_BODY_LIMIT`.
    #[serde(default = "default_middleware_body_limit")]
    pub middleware_body_limit: u64,
}

/// Connection timeout configuration (`[server.timeouts]`).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TimeoutsConfig {
    /// Time in seconds to receive the complete request headers after
    /// connection is established.
    ///
    /// Default: 30 seconds.
    #[serde(default = "default_header_read")]
    pub header_read: u64,

    /// Idle connection timeout in seconds. Connections with no read or
    /// write activity for this duration are shut down gracefully.
    ///
    /// Set to `0` to disable the idle timeout.
    ///
    /// Default: 60 seconds.
    #[serde(default = "default_idle")]
    pub idle: u64,

    /// Total request processing timeout in seconds. Covers the entire
    /// request lifecycle including PHP execution.
    ///
    /// Set to `0` to disable the per-request deadline entirely - the router
    /// then runs each request without arming a tokio timer, which removes a
    /// small but measurable per-request overhead on very hot, short-request
    /// workloads. With the deadline off, a wedged request relies on the idle
    /// and header-read timeouts (and, in worker mode, the worker's own
    /// liveness handling) rather than a hard request cutoff.
    ///
    /// Default: 300 seconds (5 minutes).
    #[serde(default = "default_request_timeout")]
    pub request: u64,

    /// Grace period in seconds for the whole shutdown drain: in-flight
    /// requests finish (keep-alive connections close after their current
    /// request) and the PHP pool threads retire, all inside this one budget.
    /// After it, remaining connections are force-closed.
    ///
    /// Default: 30 seconds.
    #[serde(default = "default_shutdown_timeout")]
    pub shutdown: u64,
}

/// Response configuration (`[server.response]`).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResponseConfig {
    /// Enable compression for text responses: brotli when the client's
    /// `Accept-Encoding` allows it, gzip otherwise.
    ///
    /// Default: true.
    #[serde(default = "default_compression")]
    pub compression: bool,

    /// Compression level (1–9). 1 is fastest, 9 is best compression. Used
    /// as the gzip level, and passed through unchanged (capped at 9) as the
    /// brotli quality when brotli is negotiated — it is not rescaled onto
    /// brotli's 0–11 range.
    ///
    /// Default: 1.
    #[serde(default = "default_compression_level")]
    pub compression_level: u32,

    /// Minimum response size in bytes before compression is applied.
    ///
    /// Default: 1024 (1 KiB).
    #[serde(default = "default_compression_min_size")]
    pub compression_min_size: usize,

    /// Streaming (worker-mode `send_response_stream`) response compression.
    ///
    /// Values: `"off"`, `"sse"`, `"all"`.
    ///
    /// - `"off"` — streamed responses go out identity-encoded; the code
    ///   path is byte-for-byte identical to releases without this knob.
    /// - `"sse"` — streamed responses with Content-Type
    ///   `text/event-stream` are brotli-compressed with one encoder whose
    ///   window persists for the stream's lifetime, flushed per chunk so
    ///   each SSE event is decodable the moment it arrives. Repeated
    ///   re-renders of similar markup compress to tiny wire deltas.
    /// - `"all"` — every streamed worker response is compressed this way
    ///   (including binary downloads — usually wasteful; prefer `"sse"`).
    ///
    /// Only applies when `compression = true` and the client sent
    /// `Accept-Encoding: br`; otherwise the stream passes through
    /// untouched. Unknown values log a startup warning and behave as
    /// `"off"`. Buffered (fpm and worker `send_response`) responses are
    /// unaffected — they keep the existing whole-body compression.
    ///
    /// Default: `"off"`.
    #[serde(default = "default_compression_streaming")]
    pub compression_streaming: String,

    /// Custom headers added to every response (both PHP and static).
    ///
    /// Useful for security headers like HSTS, CSP, X-Frame-Options, CORS.
    ///
    /// An array of `[name, value]` pairs (not a table), e.g.
    /// `headers = [["Strict-Transport-Security", "max-age=31536000"], ["X-Frame-Options", "DENY"]]`.
    ///
    /// Default: `[]` (none).
    #[serde(default)]
    pub headers: Vec<[String; 2]>,
}

/// Static file serving configuration (`[server.static]`).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StaticConfig {
    /// Cache-Control header value for static file responses.
    /// Empty string means no Cache-Control header is added.
    ///
    /// Default: `""` (none).
    #[serde(default)]
    pub cache_control: String,

    /// How to handle requests for hidden files (paths with dot-prefixed
    /// segments like `.env`, `.git`, `.htaccess`).
    ///
    /// Values: `"deny"` (403), `"ignore"` (404), `"allow"`.
    ///
    /// Default: `"deny"`.
    #[serde(default = "default_hidden_files")]
    pub hidden_files: String,

    /// How to handle requests for ePHPm **deploy manifests** — a request whose
    /// path contains a segment named `ephpm.yaml`, `ephpm.yml` or `ephpm.json`.
    ///
    /// A deploy manifest describes how an application is built and seeded
    /// (build commands, enabled services, the seed sequence). It is deployment
    /// metadata, never web content, and an application checked out with its
    /// document root at the repository root would otherwise serve it verbatim.
    ///
    /// Values: `"deny"` (403), `"ignore"` (404), `"allow"`. Any other value is
    /// treated as `"deny"` and logs a startup warning.
    ///
    /// Deliberately **independent** of [`Self::hidden_files`]: a manifest is
    /// not a dotfile, and `hidden_files = "allow"` must not re-open it.
    ///
    /// Default: `"deny"`.
    #[serde(default = "default_deploy_manifests")]
    pub deploy_manifests: String,

    /// Enable `ETag` headers for static files and `304 Not Modified` responses.
    ///
    /// When enabled, static file responses include an `ETag` header based on
    /// a hash of the file content. Requests with a matching `If-None-Match`
    /// header receive a `304 Not Modified` response instead of the full body.
    ///
    /// Default: `true`.
    #[serde(default = "default_etag")]
    pub etag: bool,
}

/// PHP response `ETag` cache configuration (`[server.php_etag_cache]`).
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PhpETagCacheConfig {
    /// Enable `ETag` caching for PHP responses.
    ///
    /// When enabled, `ETags` from PHP response headers are cached in the KV store.
    /// Subsequent requests with matching `If-None-Match` headers receive
    /// `304 Not Modified` responses without executing PHP.
    ///
    /// Only applies to cacheable methods (GET, HEAD).
    ///
    /// Default: `false`.
    #[serde(default = "default_php_etag_cache_enabled")]
    pub enabled: bool,

    /// TTL (Time To Live) for cached `ETags` in seconds.
    ///
    /// - Positive number: Cache expires after N seconds. PHP executes again after expiry.
    /// - Zero or negative (e.g. `-1`): Cache indefinitely. User must manually clear via k/v API.
    ///
    /// To clear cached `ETags` manually (when using indefinite TTL):
    /// ```bash
    /// # Via RESP CLI (if redis_compat enabled):
    /// redis-cli DEL "etag:*"
    ///
    /// # Via native PHP function (single-site — note the empty site component):
    /// ephpm_kv_del("etag::GET:/api/endpoint");
    ///
    /// # Multi-tenant (`sites_dir`): the vhost's canonical site key is in the key.
    /// ephpm_kv_del("etag:blog:GET:/api/endpoint");
    /// ```
    ///
    /// Default: `300` (5 minutes).
    #[serde(default = "default_php_etag_cache_ttl")]
    pub ttl_secs: i64,

    /// Key prefix for `ETag` entries in the KV store.
    ///
    /// `ETag`s are stored with keys like `{prefix}{site}:{method}:{path}?{query}`.
    /// This allows organizing `ETag` data separately from other KV entries.
    ///
    /// `{site}` is the request's **canonical site key** — the vhost directory
    /// name [`crate`]'s router resolved, the same identity that selects the
    /// per-site database and KV keyspace. It is **empty** for a request that
    /// matched no virtual host, which is every request on a single-site node
    /// (so the key reads `etag::GET:/index.php` there). The site component
    /// exists because this cache lives in the process-wide store: without it,
    /// two vhosts serving the same path shared one entry and one tenant's
    /// content hash could answer another tenant's `If-None-Match` with a
    /// `304` (issue #366).
    ///
    /// Default: `"etag:"`.
    #[serde(default = "default_php_etag_cache_prefix")]
    pub key_prefix: String,
}

impl Default for PhpETagCacheConfig {
    fn default() -> Self {
        Self {
            enabled: default_php_etag_cache_enabled(),
            ttl_secs: default_php_etag_cache_ttl(),
            key_prefix: default_php_etag_cache_prefix(),
        }
    }
}

/// Security configuration (`[server.security]`).
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecurityConfig {
    /// Trusted reverse proxy addresses (CIDR notation).
    ///
    /// When a request comes from a trusted proxy, `X-Forwarded-For` is used
    /// for `REMOTE_ADDR` (the rightmost address that is not itself a trusted
    /// proxy) and `X-Forwarded-Proto` for HTTPS detection — any value other
    /// than `https` from a trusted peer turns `HTTPS` off, even on a
    /// TLS-terminated connection. `X-Forwarded-Host`, `X-Forwarded-Port` and
    /// RFC 7239 `Forwarded` are not read.
    ///
    /// The resolved address drives `per_ip_rate`, but
    /// `[server.limits] per_ip_max_connections` is counted at accept time
    /// against the raw TCP peer, so behind a load balancer it caps the
    /// balancer's connections, not each client's.
    ///
    /// Setting this (in TOML or via `EPHPM_SERVER__SECURITY__TRUSTED_PROXIES`)
    /// makes the `[server.security]` section present, which resolves the
    /// unset isolation flags below to `true`; in single-site mode they are
    /// inert and each logs a startup warning.
    ///
    /// Default: `[]` (trust no proxies).
    #[serde(default)]
    pub trusted_proxies: Vec<String>,

    /// Path patterns blocked from all access (returns 403).
    ///
    /// Supports glob-style patterns: `*` matches any sequence within a segment,
    /// `**` is not supported (use prefix matching instead).
    ///
    /// Examples: `["/wp-config.php", "/vendor/*", "/.env"]`
    ///
    /// Default: `[]` (nothing blocked beyond `hidden_files`).
    #[serde(default)]
    pub blocked_paths: Vec<String>,

    /// Glob patterns for PHP files allowed to execute. When non-empty,
    /// only matching PHP paths run; all others get 403.
    ///
    /// Patterns are matched against the URI path (e.g. `/index.php`,
    /// `/wp-admin/admin.php`). Use `*` for single-segment wildcards.
    ///
    /// Examples: `["/index.php", "/wp-login.php", "/wp-admin/*.php",
    ///            "/wp-cron.php", "/wp-comments-post.php",
    ///            "/xmlrpc.php", "/wp-trackback.php"]`
    ///
    /// Default: `[]` (all PHP files allowed).
    #[serde(default)]
    pub allowed_php_paths: Vec<String>,

    /// Restrict PHP filesystem access to each site's container directory.
    ///
    /// **Multi-tenant only.** The restriction is applied on the vhost
    /// request path in `ephpm-server`, which runs only when `sites_dir` is
    /// set: PHP's `open_basedir` is set per-request to the site container
    /// (`sites_dir/<site-key>`) plus that site's own private temp/session
    /// state root — never the shared system temp dir — so a site cannot read
    /// or write outside them.
    ///
    /// **In single-site mode (`sites_dir` unset) this flag does nothing** —
    /// no `open_basedir` is applied, whatever it resolves to. The
    /// multi-tenant value is the *site container* directory
    /// (`sites_dir/<host>`), which holds the whole application; a
    /// single-site `document_root` is the *web root*, and confining PHP to
    /// it would break every framework that keeps its code above the web
    /// root (Laravel/Symfony `require __DIR__.'/../vendor/autoload.php'`).
    /// So the mechanism is not transferable as-is, and enabling this knob
    /// in single-site mode logs a warning at startup instead of silently
    /// doing nothing. To sandbox a single-site deployment today, set PHP's
    /// own directive through `[php] ini_overrides` (it is written into the
    /// generated php.ini and read at MINIT):
    /// `ini_overrides = [["open_basedir", "/app:/tmp"]]`.
    ///
    /// An explicitly set value always wins. When unset, resolves to `true`
    /// if the `[server.security]` section is present OR `server.sites_dir`
    /// is set (multi-tenant mode); otherwise `false`. Use
    /// [`ServerConfig::effective_open_basedir`] to read the resolved value
    /// and [`ServerConfig::inert_security_flags`] to detect the
    /// enabled-but-inert case.
    #[serde(default)]
    pub open_basedir: Option<bool>,

    /// Disable dangerous PHP functions in multi-tenant mode.
    ///
    /// **Multi-tenant only.** When `true` *and* `sites_dir` is set,
    /// `exec`, `shell_exec`, `system`, `passthru`, `proc_open`, `popen`,
    /// and `pcntl_exec` are disabled via a `disable_functions` line in the
    /// php.ini ePHPm generates at startup. Prevents shell escape from
    /// `open_basedir`.
    ///
    /// **In single-site mode (`sites_dir` unset) this flag does nothing** —
    /// the `disable_functions` line is not emitted and the functions stay
    /// callable. Enabling it there logs a warning at startup. The
    /// equivalent single-site setting is
    /// `[php] ini_overrides = [["disable_functions", "exec,shell_exec,…"]]`,
    /// which lands in the same generated php.ini and takes effect at MINIT.
    ///
    /// An explicitly set value always wins. When unset, resolves to `true`
    /// if the `[server.security]` section is present OR `server.sites_dir`
    /// is set (multi-tenant mode); otherwise `false`. Use
    /// [`ServerConfig::effective_disable_shell_exec`] to read the resolved
    /// value and [`ServerConfig::inert_security_flags`] to detect the
    /// enabled-but-inert case.
    #[serde(default)]
    pub disable_shell_exec: Option<bool>,

    /// Apply the multi-tenant confidentiality/integrity hardening preset.
    ///
    /// **Multi-tenant only.** When `true` *and* `sites_dir` is set, ePHPm
    /// extends the generated php.ini with the denylist a hostile-tenant
    /// pentest proved closes every cross-tenant read/write channel that the
    /// shell-exec baseline alone leaves open:
    ///
    /// - `disable_functions` gains, on top of the shell-exec family:
    ///   `pcntl_*`, `posix_kill`/`posix_setuid`/`posix_setgid`/
    ///   `posix_seteuid`/`posix_setegid`, `pfsockopen`/`fsockopen`
    ///   (persistent-socket inheritance), the SysV IPC family
    ///   `shm_*`/`sem_*`/`msg_*`, `opcache_reset`/`opcache_compile_file`,
    ///   `dl`, and `mail`. The list is composed as a **union** with any
    ///   operator-supplied `disable_functions` (from `[php] ini_overrides`),
    ///   never clobbering it.
    /// - `mysqli.allow_persistent = 0` (persistent mysqli handles are keyed
    ///   without a tenant component, so one tenant could inherit another's).
    /// - `opcache.restrict_api` is pointed at an unreachable sentinel path so
    ///   userland cannot call the remaining OPcache API — **but only when
    ///   `[opcache] cluster_invalidation` is off**, because ePHPm's own
    ///   cluster invalidator calls `opcache_get_status`/`opcache_invalidate`
    ///   through the function table and `restrict_api` would block it too.
    ///   With cluster invalidation on, those two functions stay callable by
    ///   tenants (a metadata/per-file-invalidation residual, logged at
    ///   startup); the DoS-grade `opcache_reset` is disabled either way.
    ///
    /// **Cost:** persistent database/socket connections are disabled — Redis
    /// `pconnect`, mysqli `p:` hosts, and `pfsockopen`/`fsockopen` stop
    /// working. Non-persistent connections (PDO, `stream_socket_client`,
    /// curl) are unaffected. See the multi-tenant guide.
    ///
    /// **In single-site mode (`sites_dir` unset) this flag does nothing** and
    /// enabling it logs a warning at startup, exactly like the two flags
    /// above.
    ///
    /// An explicitly set value always wins. When unset, resolves to `true`
    /// if the `[server.security]` section is present OR `server.sites_dir`
    /// is set (multi-tenant mode); otherwise `false`. Set it to `false` to
    /// opt out and keep persistent connections. Use
    /// [`ServerConfig::effective_multi_tenant_hardening`] to read the
    /// resolved value.
    #[serde(default)]
    pub multi_tenant_hardening: Option<bool>,

    /// Assert that network egress is enforced *below* PHP — at the
    /// network/kernel layer (nftables, eBPF cgroup hooks, systemd
    /// `IPAddressDeny`, or a cloud security group) — so ePHPm may drop the
    /// **reachability-only** function blocks from the multi-tenant hardening
    /// preset.
    ///
    /// When `true` **and** the hardening preset is active (`sites_dir` set and
    /// `multi_tenant_hardening` on), ePHPm stops adding `fsockopen` to
    /// `disable_functions`. `fsockopen` opens a *non-persistent* raw socket;
    /// blocking it was only ever a reachability control, and it is redundant
    /// once the kernel decides which destinations a tenant can reach —
    /// especially since `stream_socket_client`/`curl` remain open and reach
    /// the same destinations anyway. Lifting it makes the "the network layer
    /// owns egress" posture consistent instead of blocking one raw-socket API
    /// while leaving the equivalent ones open.
    ///
    /// **What this does NOT lift.** `pfsockopen` stays disabled, and
    /// `mysqli.allow_persistent`/`pgsql.allow_persistent` stay `0`. Those close
    /// a *persistence* leak, not a reachability one: in the shared ZTS worker
    /// pool a persistent connection opened for one tenant survives in the
    /// thread's `EG(persistent_list)` and can be handed to the next tenant that
    /// thread serves. The network layer does nothing about that, so persistence
    /// stays off regardless of this flag. Nor does it touch the process-control,
    /// SysV-IPC, `dl`, `mail`, or OPcache blocks — none of those are about
    /// reachability.
    ///
    /// **Default `false`** (safe): ePHPm cannot verify that an external egress
    /// control actually exists, so the reachability block stays on unless the
    /// operator explicitly asserts otherwise. Setting it `true` where no such
    /// control exists re-opens `fsockopen` as an egress path. Only meaningful
    /// on the multi-tenant hardening path; setting it elsewhere logs a warning
    /// at startup (it has no effect). Use
    /// [`ServerConfig::effective_network_egress_externally_managed`] to read the
    /// resolved value.
    #[serde(default)]
    pub network_egress_externally_managed: Option<bool>,
}

/// `[server.tenant_network]` — per-vhost kernel network policy (Linux-only).
///
/// Off by default: when `ebpf_policy = false` ePHPm loads no BPF programs,
/// attaches nothing, and the request path writes no tag — literally zero cost,
/// the byte-identical hot path that shipped before this feature existed.
///
/// When enabled (Linux only, multi-tenant mode), ePHPm attaches
/// `cgroup/bind4+6` and `cgroup/connect4+6` programs to its own cgroup and
/// tags each serving thread with the canonical site key of the request it is
/// running, so the kernel can enforce per-vhost loopback authorization and
/// give each vhost a private view of a shared loopback port (transparent
/// sidecar port-rewrite). See `crates/ephpm-server/src/tenant_ebpf.rs` and the
/// roadmap doc.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TenantNetworkConfig {
    /// Enable the eBPF per-vhost network policy: per-thread vhost tagging,
    /// `cgroup/bind4+6` transparent sidecar port-rewrite, and
    /// `cgroup/connect4+6` per-vhost loopback authorization.
    ///
    /// **Linux-only.** On any other platform, setting this `true` is a hard
    /// startup error (see [`Config::validate`]) — never a silent no-op.
    ///
    /// **Loopback handoff:** when `true`, the eBPF `connect4/6` policy becomes
    /// the sole arbiter of loopback for tagged (per-vhost) traffic, so a static
    /// nftables floor that blanket-drops loopback for the ePHPm cgroup MUST hand
    /// that off to BPF (the two ship together — see the egress-hardening guide).
    #[serde(default)]
    pub ebpf_policy: bool,

    /// Cgroup path ePHPm attaches the programs to. Defaults (when `None`) to the
    /// process's own cgroup, read from `/proc/self/cgroup`, so the policy covers
    /// exactly ePHPm's threads and any sidecars it spawns. Override only for
    /// unusual systemd slice layouts.
    #[serde(default)]
    pub cgroup_path: Option<String>,

    /// Dedicated range of **real** sidecar ports ePHPm hands out (inclusive,
    /// `"low-high"`). `bind4` pops a free port from this range when a vhost binds
    /// a virtual loopback port. Ports are **not** returned on socket close
    /// (close-time reclaim via `sock_release` is not implemented); they come
    /// back only on an ePHPm restart, and a vhost re-binding the same virtual
    /// port reuses its existing real port. Range size is the box-wide sidecar
    /// concurrency cap.
    ///
    /// **HARD CONSTRAINT — must NOT overlap the kernel ephemeral range**
    /// (`net.ipv4.ip_local_port_range`, default `32768-60999`): otherwise a
    /// tenant's outbound `connect()` could be auto-assigned a *source* port that
    /// ePHPm also wants to hand out as a sidecar *real* port. The sidecar range
    /// therefore sits BELOW the ephemeral floor; ePHPm reads `ip_local_port_range`
    /// at load time and refuses to start on overlap (`serve()`, fail-closed).
    #[serde(default = "default_sidecar_port_range")]
    pub sidecar_port_range: String,

    /// Anti-port-bomb: maximum concurrent sidecar real ports a single vhost may
    /// hold. Enforced IN-KERNEL at the allocation point (`bind4`) against the
    /// un-forgeable, ePHPm-set vhost tag, so a tenant cannot bypass it and one
    /// tenant cannot starve siblings out of the shared pool. Small default (`8`).
    #[serde(default = "default_max_sidecar_ports_per_vhost")]
    pub max_sidecar_ports_per_vhost: u32,

    /// AF_UNIX connect fence for tenant PHP (multi-tenant breakout audit
    /// finding F2): `"auto"` (default, **on**), `"off"`, `"required"`, or
    /// `"warn"`.
    ///
    /// ePHPm is one process and one uid, so tenant PHP can `connect()` to any
    /// unix socket the service uid can reach — `docker.sock`, a database's
    /// auth socket, D-Bus — and `open_basedir` gates none of the ways to do it
    /// (`unix://` streams, PDO `unix_socket=`, curl `CURLOPT_UNIX_SOCKET_PATH`).
    /// When on, ePHPm attaches `cgroup/connect_unix` + `cgroup/sendmsg_unix`
    /// programs (**Linux ≥ 6.7** with BTF) to its cgroup; a tagged tenant
    /// thread may then reach only the destinations listed for its site in
    /// [`unix_socket_allow`](Self::unix_socket_allow) — **an unlisted site may
    /// reach no unix socket at all**. ePHPm's own threads are never fenced.
    /// Complements the TCP/loopback policy of `ebpf_policy`; the two are
    /// independent switches over the same per-thread tag.
    ///
    /// * `"auto"` (default) — **secure by default**: behaves as `"warn"` on a
    ///   node where the fence can run (Linux, multi-tenant, per-request mode,
    ///   not `ephpm dev`) and is otherwise inert, so single-tenant / dev /
    ///   non-Linux / worker nodes are never broken by the default. Resolved by
    ///   [`UnixSocketPolicy::resolve`] at startup.
    /// * `"required"` — the fence must load and attach; if it cannot (kernel
    ///   older than 6.7, no BTF, missing `CAP_BPF`/`CAP_NET_ADMIN`) startup is
    ///   **refused**. The hard-guarantee posture for a multi-tenant node.
    /// * `"warn"` — try; on failure log an ERROR and start anyway, with tenant
    ///   unix connects unfenced. For hosts that cannot yet meet the kernel floor.
    /// * `"off"` — nothing loaded (the explicit opt-out). On a node where the
    ///   fence would otherwise run, startup logs a WARN naming the exposure.
    ///
    /// `"auto"` is valid on every platform (it self-disables where the fence
    /// cannot run). An explicit `"required"`/`"warn"` off Linux, without
    /// `[server] sites_dir`, or in worker mode is a hard startup error, as is
    /// any unrecognised value.
    #[serde(default = "default_unix_socket_policy")]
    pub unix_socket_policy: String,

    /// Per-site allowlist of unix-socket destinations tenant PHP may connect
    /// to while [`unix_socket_policy`](Self::unix_socket_policy) is on, keyed
    /// by **canonical site key** (the vhost directory name). Each entry is an
    /// absolute pathname socket (`"/run/foo/app.sock"`) or an abstract-namespace
    /// socket written `"@name"`. A site that is absent (or lists nothing) may
    /// connect to **no** unix socket — the default is deny-all.
    ///
    /// The match is on the literal destination the client passes, before the
    /// kernel resolves it: allowlist only paths in directories the tenant
    /// cannot write, or a tenant can swap the socket for a symlink to
    /// something else. Setting this while `unix_socket_policy = "off"` is a
    /// hard startup error (never a silent no-op).
    #[serde(default)]
    pub unix_socket_allow: BTreeMap<String, Vec<String>>,

    /// TCP egress fence for tenant PHP (multi-tenant breakout audit finding
    /// **F-SSRF-1**): `"auto"` (default, **on** where it can run), `"off"`,
    /// `"required"`, or `"warn"`.
    ///
    /// ePHPm is one process and one uid, so by default tenant PHP had
    /// unrestricted TCP egress and could reach `169.254.169.254` (cloud instance
    /// metadata → instance-role credentials → the S3 KV-snapshot bucket), the
    /// loopback diagnostics/metrics/snapshot control ports, and internal
    /// RFC-1918 services — classic SSRF. When on, ePHPm's `cgroup/connect4+6`
    /// programs deny, for a tagged tenant thread:
    ///
    /// * **link-local `169.254.0.0/16`** (cloud IMDS) — always, the critical fix;
    /// * **loopback `127.0.0.0/8` + `::1`** except ePHPm's own service ports
    ///   (the stock `pdo_mysql` wire listener and the KV RESP listener, which
    ///   `pdo_mysql`/phpredis legitimately use);
    /// * **RFC-1918 `10/8`, `172.16/12`, `192.168/16`** — by default (closes
    ///   internal-network SSRF + cluster-peer reach). A tenant that must reach a
    ///   specific internal API is permitted via
    ///   [`tcp_egress_allow`](Self::tcp_egress_allow).
    ///
    /// **Public-internet egress stays allowed** — this is an SSRF fence, not a
    /// deny-all egress firewall. ePHPm's own threads are never fenced.
    ///
    /// Shares the per-thread tenant tag and the `cgroup/connect4+6` programs
    /// with [`ebpf_policy`](Self::ebpf_policy) (the sidecar port feature); the
    /// two are independent switches and either one turns the connect programs on.
    ///
    /// **Requires `CAP_BPF` + `CAP_NET_ADMIN` and a raised `RLIMIT_MEMLOCK`.**
    /// Under an unprivileged service user BPF map creation returns `EPERM`, so
    /// the fence cannot attach. The posture mirrors
    /// [`unix_socket_policy`](Self::unix_socket_policy):
    ///
    /// * `"auto"` (default) — **secure by default**: behaves as `"warn"` on a
    ///   node where the fence can run (Linux, multi-tenant, per-request mode, not
    ///   `ephpm dev`) and is otherwise inert, so single-tenant / dev / non-Linux /
    ///   worker nodes are never broken by the default. Resolved by
    ///   [`TcpEgressPolicy::resolve`] at startup.
    /// * `"required"` — the fence must load and attach; if it cannot (missing
    ///   caps, kernel too old, no BTF) startup is **refused**. The hard-guarantee
    ///   posture for a multi-tenant node that must never leak IMDS.
    /// * `"warn"` — try; on failure log an ERROR naming the IMDS exposure and
    ///   start anyway, with tenant TCP egress unfenced.
    /// * `"off"` — nothing loaded (the explicit opt-out). On a node where the
    ///   fence would otherwise run, startup logs a WARN naming the exposure.
    ///
    /// `"auto"` is valid on every platform (it self-disables where the fence
    /// cannot run). An explicit `"required"`/`"warn"` off Linux, without
    /// `[server] sites_dir`, or in worker mode is a hard startup error, as is
    /// any unrecognised value.
    #[serde(default = "default_tcp_egress_policy")]
    pub tcp_egress_policy: String,

    /// Whether [`tcp_egress_policy`](Self::tcp_egress_policy), when on, also
    /// denies **RFC-1918** (`10/8`, `172.16/12`, `192.168/16`). Default `true`
    /// (secure by default — closes internal-network SSRF and cluster-peer
    /// reach). This is the deny tier most likely to block a legitimate tenant
    /// that calls an internal API directly: set it `false` to keep the IMDS +
    /// loopback-except-infra fence while leaving private-network egress open, or
    /// leave it `true` and permit the specific destinations a site needs via
    /// [`tcp_egress_allow`](Self::tcp_egress_allow). IMDS (`169.254.0.0/16`) is
    /// denied regardless of this knob. Only applies while the fence is on; inert
    /// (but harmless) when `tcp_egress_policy = "off"`.
    #[serde(default = "default_true")]
    pub tcp_egress_deny_rfc1918: bool,

    /// Per-site allowlist of TCP destinations tenant PHP may reach even while
    /// [`tcp_egress_policy`](Self::tcp_egress_policy) would otherwise deny them,
    /// keyed by **canonical site key** (the vhost directory name). Each entry is
    /// an IPv4 address (`"10.1.2.3"`, treated as `/32`), an IPv4 CIDR
    /// (`"10.0.0.0/8"`), or an `ip:port` (`"10.1.2.3:8080"`, that exact port
    /// only). A matching entry overrides the loopback-floor and RFC-1918 denies
    /// — an explicit per-site allow is a deliberate operator decision — so grant
    /// narrowly. **IMDS (`169.254.0.0/16`) is the one exception: it cannot be
    /// allowlisted** (there is no legitimate tenant reason to reach cloud
    /// metadata); the only way to reach it is `tcp_egress_policy = "off"`.
    ///
    /// IPv6 egress allowlisting is not supported: native-IPv6 metadata/
    /// link-local (`fe80::/10`, `fd00:ec2::254`) is denied unconditionally and
    /// `fc00::/7` ULA under `tcp_egress_deny_rfc1918`, but neither can be
    /// allowlisted. The fence is TCP-only (UDP, including DNS, is never
    /// touched). Setting this while `tcp_egress_policy = "off"` is a hard
    /// startup error (never a silent no-op).
    #[serde(default)]
    pub tcp_egress_allow: BTreeMap<String, Vec<String>>,
}

fn default_sidecar_port_range() -> String {
    // Below the default ephemeral floor (32768). ~12.7k ports box-wide.
    "20000-32767".to_string()
}

fn default_max_sidecar_ports_per_vhost() -> u32 {
    8
}

fn default_unix_socket_policy() -> String {
    // Secure by default: `"auto"` fences tenant unix connects (deny-all) on a
    // Linux ≥ 6.7 multi-tenant per-request node, and is inert on every other
    // deployment. See `UnixSocketPolicy::resolve`. `"off"` is the explicit
    // opt-out.
    "auto".to_string()
}

fn default_tcp_egress_policy() -> String {
    // Secure by default: `"auto"` fences tenant TCP egress (deny IMDS /
    // loopback-except-infra / RFC-1918) on a Linux multi-tenant per-request
    // node, and is inert on every other deployment. See
    // `TcpEgressPolicy::resolve`. `"off"` is the explicit opt-out.
    "auto".to_string()
}

impl Default for TenantNetworkConfig {
    fn default() -> Self {
        Self {
            ebpf_policy: false,
            cgroup_path: None,
            sidecar_port_range: default_sidecar_port_range(),
            max_sidecar_ports_per_vhost: default_max_sidecar_ports_per_vhost(),
            unix_socket_policy: default_unix_socket_policy(),
            unix_socket_allow: BTreeMap::new(),
            tcp_egress_policy: default_tcp_egress_policy(),
            tcp_egress_deny_rfc1918: default_true(),
            tcp_egress_allow: BTreeMap::new(),
        }
    }
}

/// Parsed `[server.tenant_network] unix_socket_policy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnixSocketPolicy {
    /// The context-sensitive **secure default**: a deny-all fence (empty
    /// allowlist) on a node where it can meaningfully run — Linux ≥ 6.7,
    /// multi-tenant (`sites_dir` set), per-request mode, not `ephpm dev` — and
    /// inert everywhere else, so single-tenant, dev, non-Linux and worker nodes
    /// are never broken by the default. See [`Self::resolve`]; this value never
    /// survives resolution.
    Auto,
    /// No fence loaded.
    Off,
    /// Load and attach the fence; refuse startup if that fails.
    Required,
    /// Load and attach the fence; log an ERROR and run unfenced if that fails.
    Warn,
}

impl UnixSocketPolicy {
    /// `true` for every mode that loads the fence.
    ///
    /// Call this only on a value returned by [`resolve`](Self::resolve):
    /// [`Auto`](Self::Auto) is context-sensitive and reports `true` here
    /// (it intends to fence where applicable), but its real effect is only
    /// known once resolved against the deployment.
    #[must_use]
    pub fn is_enabled(self) -> bool {
        self != Self::Off
    }

    /// Resolve the secure default [`Auto`](Self::Auto) into a concrete posture
    /// for this deployment. Every explicit value passes through unchanged.
    ///
    /// `fenceable` must be `true` only where the fence can meaningfully run:
    /// Linux, multi-tenant (`sites_dir` set), per-request PHP mode, and not
    /// `ephpm dev`. In a fenceable context `Auto` becomes [`Warn`](Self::Warn)
    /// — a deny-all fence that logs an ERROR and continues unfenced if the
    /// kernel cannot host it (the same best-effort posture an operator gets
    /// from an explicit `"warn"`, and the posture `[server] self_sandbox =
    /// "auto"` takes for its Landlock sandbox). Elsewhere `Auto` becomes
    /// [`Off`](Self::Off). An operator who needs a hard guarantee sets
    /// `"required"` (fail-closed); one who wants to opt out sets `"off"`.
    #[must_use]
    pub fn resolve(self, fenceable: bool) -> Self {
        match self {
            Self::Auto if fenceable => Self::Warn,
            Self::Auto => Self::Off,
            other => other,
        }
    }
}

/// Parsed `[server.tenant_network] tcp_egress_policy` (audit finding
/// F-SSRF-1). Same four-posture shape as [`UnixSocketPolicy`], applied to the
/// `cgroup/connect4+6` TCP egress fence instead of the AF_UNIX fence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TcpEgressPolicy {
    /// The context-sensitive **secure default**: a deny fence (IMDS,
    /// loopback-except-infra, RFC-1918) on a node where it can meaningfully run
    /// — Linux, multi-tenant (`sites_dir` set), per-request mode, not `ephpm
    /// dev` — and inert everywhere else, so single-tenant, dev, non-Linux and
    /// worker nodes are never broken by the default. See [`Self::resolve`]; this
    /// value never survives resolution.
    Auto,
    /// No fence loaded (explicit opt-out).
    Off,
    /// Load and attach the fence; refuse startup if that fails.
    Required,
    /// Load and attach the fence; log an ERROR and run unfenced if that fails.
    Warn,
}

impl TcpEgressPolicy {
    /// `true` for every mode that intends to load the fence. Call only on a
    /// value returned by [`resolve`](Self::resolve) ([`Auto`](Self::Auto) is
    /// context-sensitive).
    #[must_use]
    pub fn is_enabled(self) -> bool {
        self != Self::Off
    }

    /// Resolve the secure default [`Auto`](Self::Auto) into a concrete posture
    /// for this deployment. Every explicit value passes through unchanged.
    ///
    /// `fenceable` must be `true` only where the fence can meaningfully run:
    /// Linux, multi-tenant (`sites_dir` set), per-request PHP mode, and not
    /// `ephpm dev`. In a fenceable context `Auto` becomes [`Warn`](Self::Warn)
    /// (best-effort; logs an ERROR and continues unfenced if the kernel/caps
    /// cannot host it — the same posture `unix_socket_policy = "auto"` takes).
    /// Elsewhere `Auto` becomes [`Off`](Self::Off). An operator who needs a hard
    /// guarantee sets `"required"` (fail-closed); one who opts out sets `"off"`.
    #[must_use]
    pub fn resolve(self, fenceable: bool) -> Self {
        match self {
            Self::Auto if fenceable => Self::Warn,
            Self::Auto => Self::Off,
            other => other,
        }
    }
}

/// One validated `tcp_egress_allow` destination (IPv4 only — the deny ranges
/// the fence enforces are IPv4 concepts). A matching entry overrides the
/// loopback-floor and RFC-1918 denies, but **not** IMDS (`169.254.0.0/16`),
/// which is un-allowlistable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TcpEgressTarget {
    /// An IPv4 network (`"10.0.0.0/8"`) or a bare address (treated as `/32`).
    /// Matches any destination port. `addr` is already masked to `prefix` bits.
    Cidr {
        /// Network address, masked to `prefix` significant bits.
        addr: std::net::Ipv4Addr,
        /// Prefix length in bits (`0..=32`).
        prefix: u8,
    },
    /// An exact `ip:port` destination.
    HostPort {
        /// The permitted IPv4 address.
        addr: std::net::Ipv4Addr,
        /// The permitted destination port.
        port: u16,
    },
}

impl TcpEgressTarget {
    /// Parse one allowlist entry: an IPv4 address, an IPv4 CIDR, or `ip:port`.
    ///
    /// # Errors
    ///
    /// Returns a human-readable message for an empty entry, a bad CIDR prefix,
    /// an IPv6 entry, or anything that is none of the three accepted forms.
    pub fn parse(spec: &str) -> Result<Self, String> {
        let spec = spec.trim();
        if spec.is_empty() {
            return Err("empty entry".to_string());
        }
        if let Some((net, bits)) = spec.split_once('/') {
            let addr: std::net::Ipv4Addr = net.parse().map_err(|_| {
                format!("{spec:?}: CIDR network must be an IPv4 address (IPv6 is not supported)")
            })?;
            let prefix: u8 =
                bits.parse().map_err(|_| format!("{spec:?}: CIDR prefix must be a number 0-32"))?;
            if prefix > 32 {
                return Err(format!("{spec:?}: CIDR prefix must be 0-32, got {prefix}"));
            }
            return Ok(Self::Cidr { addr: mask_ipv4(addr, prefix), prefix });
        }
        if let Ok(sa) = spec.parse::<std::net::SocketAddrV4>() {
            return Ok(Self::HostPort { addr: *sa.ip(), port: sa.port() });
        }
        if let Ok(addr) = spec.parse::<std::net::Ipv4Addr>() {
            return Ok(Self::Cidr { addr, prefix: 32 });
        }
        Err(format!(
            "{spec:?}: must be an IPv4 address (\"10.1.2.3\"), an IPv4 CIDR (\"10.0.0.0/8\"), or \
             \"ip:port\" (\"10.1.2.3:8080\"). IPv6 egress allowlisting is not supported."
        ))
    }
}

/// Mask an IPv4 address to its first `prefix` bits (`prefix <= 32`).
#[must_use]
fn mask_ipv4(addr: std::net::Ipv4Addr, prefix: u8) -> std::net::Ipv4Addr {
    if prefix == 0 {
        return std::net::Ipv4Addr::UNSPECIFIED;
    }
    let bits = u32::from(addr);
    // `prefix` is 1..=32 here, so the shift is well-defined.
    let mask = u32::MAX << (32 - u32::from(prefix));
    std::net::Ipv4Addr::from(bits & mask)
}

/// `sizeof(sockaddr_un.sun_path)` — the kernel's `UNIX_PATH_MAX`.
pub const UNIX_PATH_MAX: usize = 108;

/// One validated `unix_socket_allow` destination.
///
/// [`sun_path`](Self::sun_path) renders it exactly the way the kernel-side
/// fence normalises a connect destination (`crates/ephpm-server/bpf/
/// unixsock.bpf.c`): a pathname is its bytes without a terminating NUL, an
/// abstract name is a leading NUL followed by the name, and `len` counts the
/// significant bytes. Both sides must agree byte for byte or nothing matches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnixSocketTarget {
    /// A filesystem socket, by absolute path.
    Pathname(String),
    /// An abstract-namespace socket (`"@name"` in config), by name.
    Abstract(String),
}

impl UnixSocketTarget {
    /// Parse one allowlist entry: an absolute path, or `@name` for an abstract
    /// socket.
    ///
    /// # Errors
    ///
    /// Returns a human-readable message for an empty entry, a relative path, a
    /// path or name longer than the kernel accepts, or an embedded NUL.
    pub fn parse(spec: &str) -> Result<Self, String> {
        if spec.is_empty() {
            return Err("empty entry".to_string());
        }
        if spec.contains('\0') {
            return Err(format!("{spec:?}: embedded NUL byte"));
        }
        if let Some(name) = spec.strip_prefix('@') {
            if name.is_empty() {
                return Err("\"@\": abstract socket name is empty".to_string());
            }
            // The leading NUL occupies one of the 108 bytes.
            if name.len() > UNIX_PATH_MAX - 1 {
                return Err(format!(
                    "{spec:?}: abstract socket name is {} bytes; the kernel allows at most {}",
                    name.len(),
                    UNIX_PATH_MAX - 1
                ));
            }
            return Ok(Self::Abstract(name.to_string()));
        }
        if !spec.starts_with('/') {
            return Err(format!(
                "{spec:?}: must be an absolute path (\"/run/app.sock\") or an abstract socket \
                 (\"@name\") — the kernel resolves a relative path against the server's working \
                 directory, which is not a stable identity"
            ));
        }
        if spec.len() > UNIX_PATH_MAX {
            return Err(format!(
                "{spec:?}: path is {} bytes; a unix socket path is at most {UNIX_PATH_MAX}",
                spec.len()
            ));
        }
        Ok(Self::Pathname(spec.to_string()))
    }

    /// The normalised `sun_path` bytes and their significant length — the
    /// kernel-map key the fence compares against. See the type docs.
    #[must_use]
    pub fn sun_path(&self) -> ([u8; UNIX_PATH_MAX], u32) {
        let mut path = [0u8; UNIX_PATH_MAX];
        let len = match self {
            Self::Pathname(p) => {
                let b = p.as_bytes();
                path[..b.len()].copy_from_slice(b);
                b.len()
            }
            Self::Abstract(name) => {
                let b = name.as_bytes();
                path[1..=b.len()].copy_from_slice(b);
                1 + b.len()
            }
        };
        // `len <= 108` by construction in `parse`, so this never truncates.
        (path, u32::try_from(len).unwrap_or(u32::MAX))
    }
}

impl TenantNetworkConfig {
    /// Parse `unix_socket_policy`.
    ///
    /// # Errors
    /// Returns a human-readable message naming the accepted values for
    /// anything but `"off"`, `"required"` or `"warn"`.
    pub fn parse_unix_socket_policy(&self) -> Result<UnixSocketPolicy, String> {
        match self.unix_socket_policy.as_str() {
            "auto" => Ok(UnixSocketPolicy::Auto),
            "off" => Ok(UnixSocketPolicy::Off),
            "required" => Ok(UnixSocketPolicy::Required),
            "warn" => Ok(UnixSocketPolicy::Warn),
            other => Err(format!(
                "unix_socket_policy must be \"auto\", \"off\", \"required\" or \"warn\", got \
                 {other:?}"
            )),
        }
    }

    /// Parse and validate every `unix_socket_allow` entry, keyed by site.
    ///
    /// # Errors
    /// Returns a message naming the site and the offending entry for an empty
    /// site key or any entry [`UnixSocketTarget::parse`] rejects.
    pub fn parse_unix_socket_allow(
        &self,
    ) -> Result<BTreeMap<String, Vec<UnixSocketTarget>>, String> {
        let mut out = BTreeMap::new();
        for (site, entries) in &self.unix_socket_allow {
            if site.trim().is_empty() {
                return Err("unix_socket_allow: empty site key".to_string());
            }
            let mut targets = Vec::with_capacity(entries.len());
            for entry in entries {
                let target = UnixSocketTarget::parse(entry)
                    .map_err(|e| format!("unix_socket_allow.{site:?}: {e}"))?;
                targets.push(target);
            }
            out.insert(site.clone(), targets);
        }
        Ok(out)
    }

    /// Parse `tcp_egress_policy`.
    ///
    /// # Errors
    /// Returns a human-readable message naming the accepted values for
    /// anything but `"auto"`, `"off"`, `"required"` or `"warn"`.
    pub fn parse_tcp_egress_policy(&self) -> Result<TcpEgressPolicy, String> {
        match self.tcp_egress_policy.as_str() {
            "auto" => Ok(TcpEgressPolicy::Auto),
            "off" => Ok(TcpEgressPolicy::Off),
            "required" => Ok(TcpEgressPolicy::Required),
            "warn" => Ok(TcpEgressPolicy::Warn),
            other => Err(format!(
                "tcp_egress_policy must be \"auto\", \"off\", \"required\" or \"warn\", got \
                 {other:?}"
            )),
        }
    }

    /// Parse and validate every `tcp_egress_allow` entry, keyed by site.
    ///
    /// # Errors
    /// Returns a message naming the site and the offending entry for an empty
    /// site key or any entry [`TcpEgressTarget::parse`] rejects.
    pub fn parse_tcp_egress_allow(&self) -> Result<BTreeMap<String, Vec<TcpEgressTarget>>, String> {
        let mut out = BTreeMap::new();
        for (site, entries) in &self.tcp_egress_allow {
            if site.trim().is_empty() {
                return Err("tcp_egress_allow: empty site key".to_string());
            }
            let mut targets = Vec::with_capacity(entries.len());
            for entry in entries {
                let target = TcpEgressTarget::parse(entry)
                    .map_err(|e| format!("tcp_egress_allow.{site:?}: {e}"))?;
                targets.push(target);
            }
            out.insert(site.clone(), targets);
        }
        Ok(out)
    }

    /// Parse `sidecar_port_range` into an inclusive `(low, high)`.
    ///
    /// # Errors
    /// Returns a human-readable message when the string is not `"low-high"`,
    /// a bound is unparseable, `low` is `0`, or `low > high`.
    pub fn parse_range(&self) -> Result<(u16, u16), String> {
        let (lo, hi) = self.sidecar_port_range.split_once('-').ok_or_else(|| {
            format!("sidecar_port_range must be \"low-high\", got {:?}", self.sidecar_port_range)
        })?;
        let lo: u16 =
            lo.trim().parse().map_err(|_| "sidecar_port_range: bad low port".to_string())?;
        let hi: u16 =
            hi.trim().parse().map_err(|_| "sidecar_port_range: bad high port".to_string())?;
        if lo == 0 || lo > hi {
            return Err(format!("sidecar_port_range invalid: {lo}-{hi} (need 1 <= low <= high)"));
        }
        Ok((lo, hi))
    }
}

impl ServerConfig {
    /// Whether a root process with no [`run_as_user`](Self::run_as_user) should
    /// **fail startup** rather than serve (multi-tenant breakout audit F3).
    ///
    /// Resolves [`require_privilege_drop`](Self::require_privilege_drop): an
    /// explicit value wins; absent, it defaults to `true` in multi-tenant mode
    /// (`sites_dir` set) and `false` otherwise. This only decides whether the
    /// dangerous posture is *fatal* — the WARN is emitted regardless — and the
    /// caller (`privdrop::enforce_posture`) still gates on `euid == 0` and an
    /// unset `run_as_user`, so a single-tenant deployment that never runs as
    /// root is unaffected.
    #[must_use]
    pub fn require_privilege_drop_enforced(&self) -> bool {
        self.require_privilege_drop.unwrap_or_else(|| self.sites_dir.is_some())
    }

    /// Resolved [`self_sandbox`](Self::self_sandbox) mode.
    ///
    /// [`Config::validate`] has already rejected any value outside
    /// [`SELF_SANDBOX_MODES`], so this maps the validated string onto
    /// [`SelfSandboxMode`]; an unexpected value falls back to the safe default
    /// (`Auto`) rather than panicking.
    #[must_use]
    pub fn self_sandbox_mode(&self) -> SelfSandboxMode {
        match self.self_sandbox.trim().to_ascii_lowercase().as_str() {
            "enforce" => SelfSandboxMode::Enforce,
            "off" => SelfSandboxMode::Off,
            _ => SelfSandboxMode::Auto,
        }
    }

    /// The directory of operator-supplied per-site overrides, or `None` when the
    /// mechanism is switched off.
    ///
    /// `None` when `site_overrides_dir` is unset and in single-site mode, where
    /// there are no tenants to distinguish and `document_root` is already the
    /// web root. Callers that get `None` must treat the vhost directory itself
    /// as the document root — the behaviour that predates this mechanism.
    ///
    /// [`Config::validate`] has already refused to start if this path is inside
    /// `sites_dir`, so a `Some` here is a directory no tenant can write.
    #[must_use]
    pub fn effective_site_overrides_dir(&self) -> Option<&Path> {
        self.sites_dir.as_ref()?;
        self.site_overrides_dir.as_deref()
    }

    /// The directory a per-site override's `file:` indirection may read a secret
    /// from ([`site_secrets_dir`](Self::site_secrets_dir)).
    ///
    /// Always set (defaults to `/etc/ephpm/secrets`): the override resolver
    /// confines every `[env]` / `session_secret` `file:` target to inside it,
    /// so it is the one allowlist root for tenant-influenced secret reads.
    #[must_use]
    pub fn effective_site_secrets_dir(&self) -> &Path {
        &self.site_secrets_dir
    }

    /// Resolved value of `security.open_basedir`.
    ///
    /// An explicitly set value always wins. When unset, resolves to `true`
    /// if the `[server.security]` section is present (preserves the
    /// historical present-section default) OR `sites_dir` is set (so a
    /// multi-tenant deployment never silently runs without filesystem
    /// isolation); otherwise `false`.
    ///
    /// Resolving to `true` does **not** mean the restriction is applied:
    /// only the multi-tenant path acts on it. See
    /// [`Self::inert_security_flags`].
    #[must_use]
    pub fn effective_open_basedir(&self) -> bool {
        self.resolve_security_flag(|s| s.open_basedir)
    }

    /// Resolved value of `security.disable_shell_exec`.
    ///
    /// Same resolution rules as [`Self::effective_open_basedir`]: explicit
    /// value wins; unset resolves to `true` when the `[server.security]`
    /// section is present or `sites_dir` is set, `false` otherwise. Same
    /// caveat too — a `true` here is only acted upon in multi-tenant mode.
    #[must_use]
    pub fn effective_disable_shell_exec(&self) -> bool {
        self.resolve_security_flag(|s| s.disable_shell_exec)
    }

    /// Resolved value of `security.multi_tenant_hardening`.
    ///
    /// Same resolution rules as [`Self::effective_open_basedir`]: an explicit
    /// value wins; unset resolves to `true` when the `[server.security]`
    /// section is present or `sites_dir` is set, `false` otherwise. Same
    /// caveat — a `true` here is only acted upon in multi-tenant mode
    /// (`sites_dir` set), where it extends the generated php.ini denylist.
    #[must_use]
    pub fn effective_multi_tenant_hardening(&self) -> bool {
        self.resolve_security_flag(|s| s.multi_tenant_hardening)
    }

    /// Resolved value of `security.network_egress_externally_managed`.
    ///
    /// Unlike the isolation flags above, this **defaults to `false`** whether
    /// or not the `[server.security]` section is present: it asserts an
    /// external property (kernel/network egress control) that ePHPm cannot
    /// verify, so it must be opted into explicitly and never inferred from
    /// multi-tenant mode. When `true`, the hardening preset omits the
    /// reachability-only `fsockopen` block; see
    /// [`SecurityConfig::network_egress_externally_managed`].
    #[must_use]
    pub fn effective_network_egress_externally_managed(&self) -> bool {
        self.security.as_ref().and_then(|s| s.network_egress_externally_managed).unwrap_or(false)
    }

    /// The `[server.security]` isolation flags that resolve to `true` but
    /// have no effect, because all three are implemented only on the
    /// multi-tenant path and `sites_dir` is unset.
    ///
    /// Returns the config key names, in declaration order. Empty in
    /// multi-tenant mode, and empty in single-site mode when no flag
    /// resolves to `true` — so a config that never mentions
    /// `[server.security]` stays quiet. `ephpm` warns once at startup for
    /// each name returned here (the no-silent-knob rule): an operator who
    /// asked for sandboxing must never be left believing they got it.
    #[must_use]
    pub fn inert_security_flags(&self) -> Vec<&'static str> {
        if self.sites_dir.is_some() {
            return Vec::new();
        }
        let mut inert = Vec::new();
        if self.effective_open_basedir() {
            inert.push("open_basedir");
        }
        if self.effective_disable_shell_exec() {
            inert.push("disable_shell_exec");
        }
        if self.effective_multi_tenant_hardening() {
            inert.push("multi_tenant_hardening");
        }
        inert
    }

    /// Shared resolution for the three isolation flags.
    fn resolve_security_flag(&self, field: impl Fn(&SecurityConfig) -> Option<bool>) -> bool {
        match &self.security {
            // Section present: unset fields default to true (compat with
            // the previous `#[serde(default = "true")]` behavior).
            Some(security) => field(security).unwrap_or(true),
            // Section absent: default on only in multi-tenant mode.
            None => self.sites_dir.is_some(),
        }
    }

    /// Resolve `[server.limits]` to the values enforcement runs on.
    ///
    /// Each field the operator set explicitly is taken verbatim — including
    /// explicit `0`/`0.0`, which disables that limit. Each unset field takes
    /// the preview preset value when `[server] preview = true`
    /// ([`ResolvedLimits::preview_preset`]), and the regular all-off default
    /// ([`ResolvedLimits::default`]) otherwise. Section-absent and
    /// section-present-but-empty behave identically (all fields unset).
    #[must_use]
    pub fn effective_limits(&self) -> ResolvedLimits {
        let base =
            if self.preview { ResolvedLimits::preview_preset() } else { ResolvedLimits::default() };
        let l = &self.limits;
        ResolvedLimits {
            max_connections: l.max_connections.unwrap_or(base.max_connections),
            per_ip_max_connections: l.per_ip_max_connections.unwrap_or(base.per_ip_max_connections),
            per_ip_rate: l.per_ip_rate.unwrap_or(base.per_ip_rate),
            per_ip_burst: l.per_ip_burst.unwrap_or(base.per_ip_burst),
            per_site_rate: l.per_site_rate.unwrap_or(base.per_site_rate),
            per_site_burst: l.per_site_burst.unwrap_or(base.per_site_burst),
        }
    }

    /// Which `[server.limits]` fields the preview preset supplied, as
    /// `(key, resolved_value)` pairs in declaration order — i.e. the fields
    /// the operator left unset while `[server] preview = true`.
    ///
    /// Empty when `preview` is off, and empty when the operator explicitly
    /// set every limit. Startup logs this so the preset is never silent
    /// (the no-silent-knob rule); the complement — explicitly set fields —
    /// is exactly what the log reports as operator-chosen.
    #[must_use]
    pub fn preview_preset_applied(&self) -> Vec<(&'static str, String)> {
        if !self.preview {
            return Vec::new();
        }
        let preset = ResolvedLimits::preview_preset();
        let l = &self.limits;
        let mut applied = Vec::new();
        if l.max_connections.is_none() {
            applied.push(("max_connections", preset.max_connections.to_string()));
        }
        if l.per_ip_max_connections.is_none() {
            applied.push(("per_ip_max_connections", preset.per_ip_max_connections.to_string()));
        }
        if l.per_ip_rate.is_none() {
            applied.push(("per_ip_rate", preset.per_ip_rate.to_string()));
        }
        if l.per_ip_burst.is_none() {
            applied.push(("per_ip_burst", preset.per_ip_burst.to_string()));
        }
        if l.per_site_rate.is_none() {
            applied.push(("per_site_rate", preset.per_site_rate.to_string()));
        }
        if l.per_site_burst.is_none() {
            applied.push(("per_site_burst", preset.per_site_burst.to_string()));
        }
        applied
    }
}

/// Logging configuration (`[server.logging]`).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoggingConfig {
    /// Path to the access log file. Empty string disables access logging.
    ///
    /// When set, the server writes one structured-JSON record per served
    /// request to this file, with fields: `method`, `path` (request path
    /// only — never the query string), `status`, `duration_ms`, `bytes`
    /// (omitted for streaming responses of unknown size), `client_ip` (the
    /// effective client after trusted-proxy resolution), and `version`.
    ///
    /// For safety the log deliberately carries **no** request headers
    /// (`Authorization`/`Cookie`), no query string, and no `$_SERVER` value
    /// (`DB_PASSWORD`, `DATABASE_URL`, `PHP_AUTH_PW`), so it cannot leak a
    /// credential. Records are written only to this file, not echoed to
    /// stdout or the service log.
    ///
    /// Default: `""` (disabled).
    #[serde(default)]
    pub access: String,

    /// Log level for server output. Overridden by `RUST_LOG` env var.
    ///
    /// Values: `"trace"`, `"debug"`, `"info"`, `"warn"`, `"error"`.
    ///
    /// Default: `"info"`.
    #[serde(default = "default_log_level")]
    pub level: String,
}

/// Metrics / observability configuration (`[server.metrics]`).
///
/// Access control for the metrics endpoint (and, on the separate listener,
/// the request timeline) has two independent halves:
///
/// * **Network exposure** — [`Self::allow`] / [`Self::deny`] (a makeshift IP
///   firewall, open by default) and [`Self::listen`] (serve it on its own
///   address instead of the public one).
/// * **Tenant isolation** — on a multi-site node every tenant's PHP can reach
///   loopback, internal ports and unix sockets, so only a credential separates
///   tenants from the scraper: [`Self::token`] or an mTLS
///   [`Self::listen`] with [`Self::client_ca`]. Without one, a multi-site node
///   answers the endpoint with `403`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetricsConfig {
    /// Enable the `/metrics` Prometheus endpoint.
    ///
    /// When `false`, all `metrics` facade calls are zero-cost no-ops.
    ///
    /// Default: `false`.
    #[serde(default)]
    pub enabled: bool,

    /// URL path for the metrics endpoint.
    ///
    /// Default: `"/metrics"`.
    #[serde(default = "default_metrics_path")]
    pub path: String,

    /// IP ACL allowlist: client addresses (CIDR, or a bare IP for one host)
    /// allowed to read the metrics endpoint. Matched against the TCP peer,
    /// resolved through `[server.security] trusted_proxies` the same way
    /// `REMOTE_ADDR` is. Empty means every address is allowed (subject to
    /// [`Self::deny`]). An invalid entry is a startup error.
    ///
    /// This limits **network exposure only**; it cannot separate tenants on a
    /// multi-site node (their PHP is on the same host).
    ///
    /// Default: `[]` (allow all).
    #[serde(default)]
    pub allow: Vec<String>,

    /// IP ACL denylist (CIDR or bare IP). A match is refused with `403` even
    /// when [`Self::allow`] also matches — deny wins. An invalid entry is a
    /// startup error.
    ///
    /// Default: `[]`.
    #[serde(default)]
    pub deny: Vec<String>,

    /// Bearer token. When set, a request must send
    /// `Authorization: Bearer <token>` or get `401`. On a multi-site node a
    /// token (or an mTLS [`Self::listen`] with [`Self::client_ca`]) is
    /// **required** for the endpoint to be served at all. Must not be empty.
    ///
    /// Env override: `EPHPM_SERVER__METRICS__TOKEN`.
    ///
    /// Default: unset (no token).
    #[serde(default)]
    pub token: Option<String>,

    /// Serve the metrics endpoint — and `/_ephpm/requests` and the KV
    /// snapshot controls `/_ephpm/kv/snapshot[/load]` — on this separate
    /// address (e.g. `"127.0.0.1:9100"`) instead of the main listener. When
    /// set, none is answered on the main listener (the metrics path falls
    /// through to the application there; the `/_ephpm/` ones answer `404`
    /// naming this knob). Health, readiness and primary probes stay on the
    /// main listener. The ACL and token still apply on this listener.
    ///
    /// Default: unset (served on the main listener).
    #[serde(default)]
    pub listen: Option<String>,

    /// PEM certificate chain for [`Self::listen`]. Set together with
    /// [`Self::tls_key`] to serve the metrics listener over HTTPS. Requires
    /// `listen`.
    ///
    /// Default: unset (plain HTTP).
    #[serde(default)]
    pub tls_cert: Option<PathBuf>,

    /// PEM private key for [`Self::tls_cert`].
    ///
    /// Default: unset.
    #[serde(default)]
    pub tls_key: Option<PathBuf>,

    /// PEM CA bundle for **mutual TLS** on [`Self::listen`]: every client
    /// must present a certificate signed by one of these CAs, or the TLS
    /// handshake fails. Requires `tls_cert`/`tls_key`. A verified client
    /// certificate counts as the credential a multi-site node requires.
    ///
    /// Default: unset (no client certificates requested).
    #[serde(default)]
    pub client_ca: Option<PathBuf>,
}

impl std::fmt::Debug for MetricsConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MetricsConfig")
            .field("enabled", &self.enabled)
            .field("path", &self.path)
            .field("allow", &self.allow)
            .field("deny", &self.deny)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("listen", &self.listen)
            .field("tls_cert", &self.tls_cert)
            .field("tls_key", &self.tls_key)
            .field("client_ca", &self.client_ca)
            .finish()
    }
}

impl Default for MetricsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            path: default_metrics_path(),
            allow: Vec::new(),
            deny: Vec::new(),
            token: None,
            listen: None,
            tls_cert: None,
            tls_key: None,
            client_ca: None,
        }
    }
}

fn default_metrics_path() -> String {
    "/metrics".to_string()
}

/// Per-request diagnostics configuration (`[server.diagnostics]`).
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiagnosticsConfig {
    /// IP ACL allowlist for `/_ephpm/requests` (and for the DB upstream
    /// detail in a `503` `/_ephpm/ready` body). Same semantics as
    /// [`MetricsConfig::allow`]: empty allows every address. Never restricts
    /// the probe status itself.
    ///
    /// Default: `[]` (allow all).
    #[serde(default)]
    pub allow: Vec<String>,

    /// IP ACL denylist for `/_ephpm/requests`; deny wins over allow. Same
    /// semantics as [`MetricsConfig::deny`].
    ///
    /// Default: `[]`.
    #[serde(default)]
    pub deny: Vec<String>,

    /// Bearer token for `/_ephpm/requests` and the KV snapshot controls
    /// (`/_ephpm/kv/snapshot[/load]`). Same semantics as
    /// [`MetricsConfig::token`], including the multi-site requirement. Not
    /// required for the probes.
    ///
    /// The state-changing snapshot calls (`POST /_ephpm/kv/snapshot`,
    /// `POST /_ephpm/kv/snapshot/load`) need a credential on **every** node,
    /// single-site included: with this unset (and no mTLS metrics listener)
    /// they are refused with `403`.
    ///
    /// Env override: `EPHPM_SERVER__DIAGNOSTICS__TOKEN`.
    ///
    /// Default: unset (no token).
    #[serde(default)]
    pub token: Option<String>,

    /// Enable the in-memory request timeline and its `/_ephpm/requests`
    /// endpoint. The server keeps the last 256 completed requests (method,
    /// path, status, total duration, worker-queue wait, PHP execution time,
    /// response size, timestamp) in a fixed-size ring buffer and serves them
    /// as JSON, newest first.
    ///
    /// Unset resolves per mode (see
    /// [`DiagnosticsConfig::effective_request_log`]): **on** under
    /// `ephpm dev` / bare `ephpm`, **off** under `ephpm serve`. Set `true` /
    /// `false` to force a value in either mode. When off, `GET
    /// /_ephpm/requests` answers 404 naming this knob — the path is never
    /// routed to the application, because the whole `/_ephpm/` namespace is
    /// reserved by the server (issue #444; it used to fall through, which in
    /// worker mode meant the framework answered for a diagnostics endpoint).
    ///
    /// Env override: `EPHPM_SERVER__DIAGNOSTICS__REQUEST_LOG`.
    ///
    /// Default: unset (dev: on, serve: off).
    #[serde(default)]
    pub request_log: Option<bool>,

    /// OTLP trace exporter endpoint, e.g. `"http://127.0.0.1:4318"`
    /// (OTLP/HTTP with protobuf payloads; `/v1/traces` is appended when the
    /// value does not already end with it). Only acted upon in binaries built
    /// with the `otlp` cargo feature; without that feature a set value logs a
    /// startup warning and exports nothing.
    ///
    /// The standard `OTEL_EXPORTER_OTLP_ENDPOINT` /
    /// `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` environment variables take
    /// precedence over this knob. When neither the env vars nor this knob are
    /// set, no exporter task is started and no background threads are
    /// spawned.
    ///
    /// Default: unset (no trace export).
    #[serde(default)]
    pub otlp_endpoint: Option<String>,

    /// OTLP wire protocol for [`Self::otlp_endpoint`]: `"grpc"` or
    /// `"http/protobuf"`.
    ///
    /// The two differ in more than encoding, so this must match what the
    /// collector expects: `http/protobuf` takes a *signal* URL and gets
    /// `/v1/traces` appended when missing (conventional port 4318), while
    /// `grpc` takes a *base* URL used verbatim (conventional port 4317).
    /// Pointing one at the other's port is the usual cause of "no traces
    /// arrive"; ePHPm logs a startup warning when it detects that.
    ///
    /// `"http/json"` is a real OTLP protocol that ePHPm does **not**
    /// implement, and is rejected at startup rather than silently falling
    /// back to another one.
    ///
    /// The standard `OTEL_EXPORTER_OTLP_TRACES_PROTOCOL` /
    /// `OTEL_EXPORTER_OTLP_PROTOCOL` environment variables take precedence
    /// over this knob, mirroring how the endpoint variables behave.
    ///
    /// Env override: `EPHPM_SERVER__DIAGNOSTICS__OTLP_PROTOCOL`.
    ///
    /// Default: unset, meaning `http/protobuf` — the OTel default, and what
    /// ePHPm used before gRPC was supported.
    #[serde(default)]
    pub otlp_protocol: Option<String>,
}

impl std::fmt::Debug for DiagnosticsConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiagnosticsConfig")
            .field("allow", &self.allow)
            .field("deny", &self.deny)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("request_log", &self.request_log)
            .field("otlp_endpoint", &self.otlp_endpoint)
            .field("otlp_protocol", &self.otlp_protocol)
            .finish()
    }
}

/// Validate an internal-endpoint IP ACL and `token` (shared by
/// `[server.metrics]` and `[server.diagnostics]`). Each `allow`/`deny` entry
/// must be a CIDR or a bare IP address; a `token`, when set, must not be empty.
fn validate_internal_access(
    section: &str,
    allow: &[String],
    deny: &[String],
    token: Option<&str>,
) -> Result<(), ConfigError> {
    for (key, list) in [("allow", allow), ("deny", deny)] {
        for entry in list {
            let e = entry.trim();
            let net = e
                .parse::<ipnet::IpNet>()
                .ok()
                .or_else(|| e.parse::<std::net::IpAddr>().ok().map(ipnet::IpNet::from));
            let Some(net) = net else {
                return Err(ConfigError::Validation(format!(
                    "{section} {key}: {entry:?} is not a CIDR (e.g. \"10.0.0.0/8\") or IP address"
                )));
            };
            // An IPv4-mapped entry is matched as the IPv4 net it denotes, which
            // only exists for a prefix of at least /96.
            if let ipnet::IpNet::V6(v6) = net
                && v6.addr().to_ipv4_mapped().is_some()
                && v6.prefix_len() < 96
            {
                return Err(ConfigError::Validation(format!(
                    "{section} {key}: {entry:?} is an IPv4-mapped range wider than /96; write \
                     the IPv4 CIDR instead"
                )));
            }
        }
    }
    if token.is_some_and(|t| t.trim().is_empty()) {
        return Err(ConfigError::Validation(format!(
            "{section} token is set but empty — remove it, or set a real token"
        )));
    }
    Ok(())
}

/// Validate the separate metrics listener's address and TLS/mTLS settings:
/// every TLS knob requires `listen`, cert and key come as a pair, and
/// `client_ca` requires TLS. Anything else would be a silently ignored knob.
fn validate_metrics_listener(m: &MetricsConfig) -> Result<(), ConfigError> {
    let err = |msg: String| Err(ConfigError::Validation(format!("[server.metrics] {msg}")));
    if let Some(listen) = &m.listen
        && listen.parse::<std::net::SocketAddr>().is_err()
    {
        return err(format!("listen = {listen:?} is not an IP:port address"));
    }
    let tls_set = m.tls_cert.is_some() || m.tls_key.is_some() || m.client_ca.is_some();
    if tls_set && m.listen.is_none() {
        return err(
            "tls_cert / tls_key / client_ca apply only to the separate metrics listener — set \
             listen too"
                .to_string(),
        );
    }
    if m.tls_cert.is_some() != m.tls_key.is_some() {
        return err("tls_cert and tls_key must be set together".to_string());
    }
    if m.client_ca.is_some() && m.tls_cert.is_none() {
        return err("client_ca (mutual TLS) requires tls_cert and tls_key".to_string());
    }
    Ok(())
}

impl DiagnosticsConfig {
    /// Resolve the effective request-timeline setting for the given mode.
    ///
    /// `dev_mode` is `true` under `ephpm dev` / bare `ephpm` and `false`
    /// under `ephpm serve`. An explicit `request_log` value wins either way;
    /// unset means "on in dev, off in serve".
    #[must_use]
    pub fn effective_request_log(&self, dev_mode: bool) -> bool {
        self.request_log.unwrap_or(dev_mode)
    }
}

/// Rate limiting and connection limiting (`[server.limits]`).
///
/// Every field is optional so that "the operator set this" is distinguishable
/// from "left at the default" — the `[server] preview` preset only fills in
/// fields the operator did NOT set (see [`ServerConfig::effective_limits`]).
/// Enforcement reads the **resolved** values ([`ResolvedLimits`]), never these
/// raw options; the effective defaults documented per field below are what an
/// absent field resolves to without the preview preset.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LimitsConfig {
    /// Maximum total concurrent connections. New connections are rejected
    /// with a raw 503 at accept time (before TLS) when at capacity.
    /// `0` means unlimited.
    ///
    /// Default: `0` (unlimited). Preview preset: `256`.
    #[serde(default)]
    pub max_connections: Option<usize>,

    /// Maximum concurrent connections per client IP. `0` means unlimited.
    ///
    /// Default: `0` (unlimited). Preview preset: `32`.
    #[serde(default)]
    pub per_ip_max_connections: Option<usize>,

    /// Maximum requests per second per client IP (token bucket rate).
    /// Over-limit requests get 429. `0` means unlimited.
    ///
    /// Default: `0.0` (unlimited). Preview preset: `10.0`.
    #[serde(default)]
    pub per_ip_rate: Option<f64>,

    /// Burst size for per-IP rate limiting. Allows this many requests
    /// to be made instantly before the rate limit kicks in. Only meaningful
    /// when `per_ip_rate` resolves to a non-zero value.
    ///
    /// Default: `50` (also the preview preset value).
    #[serde(default)]
    pub per_ip_burst: Option<u32>,

    /// Maximum PHP executions per second **per virtual host** (token bucket
    /// rate), keyed by the canonical site key `Router::resolve_site` derives
    /// (never re-derived from the `Host` header). Caps each tenant so one
    /// preview going viral cannot starve the whole node. Over-limit requests
    /// get 429 with a `Retry-After` header, before PHP runs.
    ///
    /// Scope: PHP dispatch only — static files and PHP-`ETag`-cache 304s are
    /// not counted (they are not what eats the box). Requests whose host
    /// matches no site (key = `None`) are not per-site-capped; in multi-site
    /// mode they get no per-site database or credentials anyway. In
    /// single-site mode every request has key = `None`, so this knob only
    /// acts when `[server] sites_dir` is set. `0` means unlimited.
    ///
    /// Default: `0.0` (unlimited). Preview preset: `5.0`.
    #[serde(default)]
    pub per_site_rate: Option<f64>,

    /// Burst size for the per-site rate limit: this many PHP executions may
    /// happen instantly per site before `per_site_rate` kicks in. Only
    /// meaningful when `per_site_rate` resolves to a non-zero value.
    ///
    /// Default: `20` (also the preview preset value).
    #[serde(default)]
    pub per_site_burst: Option<u32>,
}

/// The `[server.limits]` values enforcement actually runs on, after resolving
/// each optional field against the base defaults or — under
/// `[server] preview = true` — the preview preset. Built by
/// [`ServerConfig::effective_limits`]; an explicitly configured value always
/// wins over either default set.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedLimits {
    /// See [`LimitsConfig::max_connections`]. `0` = unlimited.
    pub max_connections: usize,
    /// See [`LimitsConfig::per_ip_max_connections`]. `0` = unlimited.
    pub per_ip_max_connections: usize,
    /// See [`LimitsConfig::per_ip_rate`]. `0.0` = unlimited.
    pub per_ip_rate: f64,
    /// See [`LimitsConfig::per_ip_burst`].
    pub per_ip_burst: u32,
    /// See [`LimitsConfig::per_site_rate`]. `0.0` = unlimited.
    pub per_site_rate: f64,
    /// See [`LimitsConfig::per_site_burst`].
    pub per_site_burst: u32,
}

impl Default for ResolvedLimits {
    /// The no-preset resolution: everything off, standard burst sizes.
    fn default() -> Self {
        Self {
            max_connections: 0,
            per_ip_max_connections: 0,
            per_ip_rate: 0.0,
            per_ip_burst: 50,
            per_site_rate: 0.0,
            per_site_burst: 20,
        }
    }
}

impl ResolvedLimits {
    /// The preview preset: what an unset field resolves to under
    /// `[server] preview = true`. Sized for a small PR-preview box — a
    /// 1-vCPU node renders roughly 10 real-WordPress pages/s, so the
    /// per-site cap (5/s, burst 20) keeps any single tenant at about half
    /// the node while still absorbing a page-load burst.
    #[must_use]
    pub fn preview_preset() -> Self {
        Self {
            max_connections: 256,
            per_ip_max_connections: 32,
            per_ip_rate: 10.0,
            per_ip_burst: 50,
            per_site_rate: 5.0,
            per_site_burst: 20,
        }
    }
}

/// Open file cache configuration (`[server.file_cache]`).
///
/// Caches file metadata (size, mtime, MIME type, `ETag`) and optionally
/// small file content in memory. Avoids repeated filesystem `stat` and
/// `read` calls for frequently accessed static files.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileCacheConfig {
    /// Enable the open file cache.
    ///
    /// Default: `false`.
    #[serde(default)]
    pub enabled: bool,

    /// Maximum number of cached entries. Oldest entries are evicted
    /// when this limit is reached.
    ///
    /// Default: `10000`.
    #[serde(default = "default_file_cache_max_entries")]
    pub max_entries: usize,

    /// Re-stat interval in seconds. Cached entries are re-validated
    /// against the filesystem at most this often.
    ///
    /// Default: `30`.
    #[serde(default = "default_file_cache_valid_secs")]
    pub valid_secs: u64,

    /// Evict entries not accessed within this many seconds.
    ///
    /// Default: `60`.
    #[serde(default = "default_file_cache_inactive_secs")]
    pub inactive_secs: u64,

    /// Cache file content below this size in bytes. Larger files
    /// only have metadata cached (size, mtime, `ETag`, MIME type).
    ///
    /// Default: `1048576` (1 MiB).
    #[serde(default = "default_file_cache_inline_threshold")]
    pub inline_threshold: usize,

    /// Pre-compute and cache gzip-compressed variants for small
    /// compressible files.
    ///
    /// Default: `true`.
    #[serde(default = "default_file_cache_precompress")]
    pub precompress: bool,
}

impl Default for FileCacheConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_entries: default_file_cache_max_entries(),
            valid_secs: default_file_cache_valid_secs(),
            inactive_secs: default_file_cache_inactive_secs(),
            inline_threshold: default_file_cache_inline_threshold(),
            precompress: default_file_cache_precompress(),
        }
    }
}

fn default_file_cache_max_entries() -> usize {
    10_000
}

fn default_file_cache_valid_secs() -> u64 {
    30
}

fn default_file_cache_inactive_secs() -> u64 {
    60
}

fn default_file_cache_inline_threshold() -> usize {
    1_048_576
}

fn default_file_cache_precompress() -> bool {
    true
}

/// TLS configuration (`[server.tls]`).
///
/// Supports two mutually exclusive modes:
///
/// - **Manual**: Provide `cert` and `key` paths to PEM files.
/// - **Automatic (ACME)**: Provide `domains` for zero-config Let's Encrypt.
///
/// If both `cert`/`key` and `domains` are set, manual mode takes precedence.
#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct TlsConfig {
    // --- Manual mode ---
    /// Path to the PEM-encoded certificate chain file.
    #[serde(default)]
    pub cert: Option<PathBuf>,

    /// Path to the PEM-encoded private key file.
    #[serde(default)]
    pub key: Option<PathBuf>,

    // --- ACME mode ---
    /// Domain names for automatic certificate provisioning via ACME.
    ///
    /// When set (and `cert`/`key` are not), the server automatically
    /// obtains and renews TLS certificates from Let's Encrypt.
    ///
    /// Example: `["example.com", "www.example.com"]`
    #[serde(default)]
    pub domains: Vec<String>,

    /// Contact email for ACME account registration.
    ///
    /// Let's Encrypt uses this to send certificate expiry warnings.
    /// Format: `"admin@example.com"` (the `mailto:` prefix is added automatically).
    #[serde(default)]
    pub email: Option<String>,

    /// Directory to cache ACME certificates and account keys.
    ///
    /// Strongly recommended for production — without caching, every restart
    /// requests a new certificate, which can hit Let's Encrypt rate limits
    /// (50 certificates per domain per week).
    ///
    /// Default: `"certs"` (relative to working directory).
    #[serde(default = "default_cache_dir")]
    pub cache_dir: PathBuf,

    /// Use Let's Encrypt staging environment for testing.
    ///
    /// Staging issues untrusted certificates but has relaxed rate limits.
    /// Use this during development to avoid hitting production rate limits.
    ///
    /// Default: `false` (use production Let's Encrypt).
    #[serde(default)]
    pub staging: bool,

    // --- ACME challenge selection ---
    /// ACME challenge type: `"tls-alpn-01"` (default) or `"dns-01"`.
    ///
    /// - `"tls-alpn-01"` — the zero-config default. The server answers the
    ///   challenge inline on the TLS listener (via `rustls-acme`); no DNS
    ///   credentials are needed, but **wildcard certificates are impossible**
    ///   (the CA cannot prove wildcard control over a single hostname).
    /// - `"dns-01"` — provisions the challenge as a `_acme-challenge` TXT
    ///   record through a [`Self::dns_provider`]. This is the **only** way to
    ///   obtain a wildcard certificate (`*.example.com`), and it works for
    ///   hosts that never accept inbound TLS. Requires `dns_provider` and a
    ///   provider credential (see [`Self::cloudflare_api_token_file`]).
    ///
    /// Default: `"tls-alpn-01"` (preserves the previous behaviour exactly).
    /// Any other value is rejected at startup by `Config::validate`.
    #[serde(default = "default_tls_challenge")]
    pub challenge: String,

    /// DNS provider used to satisfy `dns-01` challenges.
    ///
    /// One of `"cloudflare"`, `"linode"`, `"digitalocean"`, `"route53"`, or
    /// `"google"` (Google Cloud DNS). Ignored unless `challenge = "dns-01"`.
    /// `Config::validate` requires it in that mode, requires the selected
    /// provider's credential(s) (see the `*_api_token*` / `route53_*` /
    /// `google_*` fields below), and rejects unknown providers rather than
    /// silently doing nothing.
    #[serde(default)]
    pub dns_provider: Option<String>,

    /// Path to a file containing the Cloudflare API token (preferred).
    ///
    /// The token must be **zone-scoped** with the `Zone.DNS:Edit` permission on
    /// the zone(s) that hold the challenge records. Keeping the secret in a
    /// `0600` file (or a mounted secret) keeps it out of `ephpm.toml`.
    ///
    /// Precedence when both are present: this file wins over
    /// [`Self::cloudflare_api_token`]. The token may instead be supplied
    /// entirely via the environment as
    /// `EPHPM_SERVER__TLS__CLOUDFLARE_API_TOKEN` (which populates
    /// `cloudflare_api_token`). Only read when `dns_provider = "cloudflare"`.
    #[serde(default)]
    pub cloudflare_api_token_file: Option<PathBuf>,

    /// Cloudflare API token supplied inline (discouraged).
    ///
    /// Prefer [`Self::cloudflare_api_token_file`] or the
    /// `EPHPM_SERVER__TLS__CLOUDFLARE_API_TOKEN` environment variable so the
    /// secret does not live in the config file. This field exists primarily as
    /// the landing spot for that env var. Only read when
    /// `dns_provider = "cloudflare"`; the token file takes precedence.
    #[serde(default)]
    pub cloudflare_api_token: Option<String>,

    /// Explicit Cloudflare zone id for the challenge records.
    ///
    /// Optional. When absent, the zone is resolved from the challenge FQDN by
    /// walking its parent domains against the Cloudflare `zones` API. Set it to
    /// skip that lookup (one fewer API round-trip, and it removes the
    /// `Zone:Read` requirement from the token). Only used when
    /// `dns_provider = "cloudflare"`.
    #[serde(default)]
    pub cloudflare_zone_id: Option<String>,

    // --- Linode DNS provider (dns_provider = "linode") ---
    /// Path to a file holding a Linode API v4 token (scope `domains:read_write`).
    /// File wins over the inline value. Only used when `dns_provider = "linode"`.
    #[serde(default)]
    pub linode_api_token_file: Option<PathBuf>,
    /// Linode API token — prefer the file or the
    /// `EPHPM_SERVER__TLS__LINODE_API_TOKEN` environment variable.
    #[serde(default)]
    pub linode_api_token: Option<String>,

    // --- DigitalOcean DNS provider (dns_provider = "digitalocean") ---
    /// Path to a file holding a DigitalOcean API token (write scope).
    #[serde(default)]
    pub digitalocean_api_token_file: Option<PathBuf>,
    /// DigitalOcean API token — prefer the file or the
    /// `EPHPM_SERVER__TLS__DIGITALOCEAN_API_TOKEN` environment variable.
    #[serde(default)]
    pub digitalocean_api_token: Option<String>,

    // --- AWS Route 53 DNS provider (dns_provider = "route53") ---
    /// AWS access key id. Required when `dns_provider = "route53"`.
    #[serde(default)]
    pub route53_access_key_id: Option<String>,
    /// Path to a file holding the AWS secret access key. File wins over inline.
    #[serde(default)]
    pub route53_secret_access_key_file: Option<PathBuf>,
    /// AWS secret access key — prefer the file or the
    /// `EPHPM_SERVER__TLS__ROUTE53_SECRET_ACCESS_KEY` environment variable.
    #[serde(default)]
    pub route53_secret_access_key: Option<String>,
    /// Optional explicit Route 53 hosted zone id. When absent, resolved from the
    /// challenge FQDN via `ListHostedZonesByName` (which does not paginate — set
    /// this explicitly on an account with more than ~100 zones).
    #[serde(default)]
    pub route53_hosted_zone_id: Option<String>,

    // --- Google Cloud DNS provider (dns_provider = "google") ---
    /// Path to the service-account JSON key file. File wins over inline.
    #[serde(default)]
    pub google_service_account_json_file: Option<PathBuf>,
    /// Service-account JSON key **contents** — prefer the file or the
    /// `EPHPM_SERVER__TLS__GOOGLE_SERVICE_ACCOUNT_JSON` environment variable.
    #[serde(default)]
    pub google_service_account_json: Option<String>,
    /// GCP project id owning the Cloud DNS zone. Required for `google`.
    #[serde(default)]
    pub google_project: Option<String>,
    /// Optional Cloud DNS managed-zone name. When absent, resolved from the
    /// challenge FQDN by listing the project's managed zones.
    #[serde(default)]
    pub google_managed_zone: Option<String>,

    // --- Shared ---
    /// Optional separate listen address for HTTPS (e.g. `"0.0.0.0:443"`).
    ///
    /// When set, `server.listen` serves HTTP and this address serves HTTPS.
    /// When omitted, `server.listen` serves HTTPS directly (no HTTP listener).
    ///
    /// "`server.listen` serves HTTP" holds unconditionally — it does not
    /// depend on [`redirect_http`](Self::redirect_http). Setting this address
    /// is what splits the two protocols across two ports; TLS is never
    /// negotiated on `server.listen` while this is set.
    #[serde(default)]
    pub listen: Option<String>,

    /// When `true` and `listen` is set, the HTTP listener redirects
    /// all requests to HTTPS with a 301 Moved Permanently response.
    ///
    /// This chooses only what the plain-HTTP listener *says*. When `false`
    /// that listener still serves plain HTTP — it answers requests normally
    /// instead of redirecting. It never turns the HTTP listener into a
    /// second HTTPS listener.
    ///
    /// Default: `false`.
    #[serde(default)]
    pub redirect_http: bool,
}

impl TlsConfig {
    /// Returns `true` if manual TLS mode is configured (cert + key provided).
    #[must_use]
    pub fn is_manual(&self) -> bool {
        self.cert.is_some() && self.key.is_some()
    }

    /// Returns `true` if ACME auto-provisioning is configured.
    #[must_use]
    pub fn is_acme(&self) -> bool {
        !self.domains.is_empty() && !self.is_manual()
    }

    /// Returns `true` if ACME is configured to use the `dns-01` challenge.
    ///
    /// This selects the [`crate::TlsConfig::dns_provider`]-driven wildcard lane
    /// instead of the default TLS-ALPN-01 path. Only meaningful when
    /// [`Self::is_acme`] is also `true`.
    #[must_use]
    pub fn is_dns01(&self) -> bool {
        self.is_acme() && self.challenge.eq_ignore_ascii_case("dns-01")
    }

    /// Returns `true` if any configured domain is a wildcard (`*.example.com`).
    #[must_use]
    pub fn has_wildcard_domain(&self) -> bool {
        self.domains.iter().any(|d| d.starts_with("*."))
    }
}

/// HTTP/3 (QUIC) configuration (`[server.http3]`).
///
/// HTTP/3 runs over **UDP**, alongside — never instead of — the TCP
/// listeners that serve HTTP/1.1 and HTTP/2. Enabling it therefore binds an
/// additional UDP socket; nothing about the TCP side changes.
///
/// QUIC mandates TLS 1.3, so HTTP/3 only starts when TLS is configured with a
/// static certificate (`[server.tls] cert` + `key`). ACME-provisioned
/// certificates are **not** wired into the QUIC endpoint yet — see
/// [`Http3Config::enabled`].
#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Http3Config {
    /// Enable the HTTP/3 (QUIC) listener.
    ///
    /// Default: `false`. HTTP/3 is opt-in because it binds an extra UDP
    /// socket and requires a static TLS certificate.
    ///
    /// When `true` but TLS is absent, is in ACME mode, or lacks either
    /// `cert` or `key`, startup **fails** with an error naming the problem —
    /// ePHPm never silently continues without the HTTP/3 listener an
    /// operator asked for.
    #[serde(default)]
    pub enabled: bool,

    /// UDP address for the QUIC listener (e.g. `"0.0.0.0:443"`).
    ///
    /// Absent (the default) means "derive from the HTTPS listener": the UDP
    /// socket binds the same address and port that serves HTTPS over TCP
    /// (`[server.tls] listen` when set, otherwise `[server] listen`). That
    /// matches how browsers expect to find HTTP/3 — same authority, same
    /// port number, different transport.
    ///
    /// Set explicitly only to move QUIC to a different port; the port used
    /// here is what gets advertised in `Alt-Svc`.
    #[serde(default)]
    pub listen: Option<String>,

    /// `max-age` in seconds for the `Alt-Svc` response header advertised on
    /// HTTPS responses (`Alt-Svc: h3=":443"; ma=86400`).
    ///
    /// Browsers do not attempt HTTP/3 until they have seen this header over
    /// TCP, so it is the discovery mechanism, not a hint. It caps how long a
    /// client may keep using the advertised HTTP/3 endpoint without
    /// re-confirming it.
    ///
    /// Default: `86400` (24 hours). Set to `0` to suppress the header
    /// entirely — HTTP/3 then only serves clients that were told about it
    /// some other way (e.g. `curl --http3-only`, `HTTPS`/`SVCB` DNS records).
    #[serde(default = "default_alt_svc_max_age")]
    pub alt_svc_max_age: u64,
}

impl Default for Http3Config {
    fn default() -> Self {
        Self { enabled: false, listen: None, alt_svc_max_age: default_alt_svc_max_age() }
    }
}

/// Native WebSocket configuration (`[server.websocket]`) — **experimental**.
///
/// ePHPm terminates WebSockets in Rust and invokes PHP **per event**, never
/// per connection: a `connect` / `message` / `disconnect` event runs the
/// vhost's `[server] websocket_files` entrypoint through the ordinary PHP
/// request path and then returns. Idle connections cost reactor memory and a
/// registry entry — no PHP thread, no worker, no process.
///
/// The whole feature is off unless [`WebSocketConfig::enabled`] is `true`. With
/// it off, an upgrade request is routed exactly like any other GET (which is
/// what ePHPm did before this section existed), so turning the section on is
/// the only behaviour change.
///
/// WebSockets are negotiated over **HTTP/1.1** only. An upgrade cannot be
/// expressed on the HTTP/2 or HTTP/3 request paths ePHPm serves (RFC 8441
/// extended CONNECT is not implemented), and browsers open a dedicated
/// HTTP/1.1 connection for `ws:`/`wss:` regardless — so this is not a
/// limitation clients encounter in practice.
#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct WebSocketConfig {
    /// Enable native WebSocket support.
    ///
    /// Default: `false`. Experimental and opt-in: it changes how upgrade
    /// requests route (they resolve `[server] websocket_files` and 404 when no
    /// entrypoint exists) and it admits long-lived connections that outlive
    /// their HTTP request, so it is never on implicitly.
    ///
    /// Env override: `EPHPM_SERVER__WEBSOCKET__ENABLED`.
    #[serde(default)]
    pub enabled: bool,

    /// Maximum concurrent WebSocket connections across every virtual host.
    ///
    /// Default: `10000`. `0` = unlimited. An upgrade beyond the cap is refused
    /// with `503`, before the handshake completes.
    ///
    /// This is a **separate** budget from `[server.limits] max_connections`: an
    /// upgraded socket is handed off to its own task and stops occupying an
    /// HTTP connection slot, so the HTTP cap cannot bound it.
    #[serde(default = "default_ws_max_connections")]
    pub max_connections: usize,

    /// Maximum concurrent WebSocket connections for any single virtual host.
    ///
    /// Default: `1000`. `0` = unlimited. Enforced in addition to
    /// [`WebSocketConfig::max_connections`] so one tenant on a shared
    /// deployment cannot consume the whole budget. Refused upgrades get `503`.
    #[serde(default = "default_ws_max_connections_per_site")]
    pub max_connections_per_site: usize,

    /// Maximum size, in bytes, of a single inbound WebSocket **message**
    /// (after reassembling continuation frames).
    ///
    /// Default: `1048576` (1 MiB). A message larger than this closes the
    /// connection rather than allocating for it. This is the value PHP could be
    /// asked to read as a request body, so it is deliberately independent of
    /// `[server.request] max_body_size`.
    #[serde(default = "default_ws_max_message_size")]
    pub max_message_size: usize,

    /// Maximum size, in bytes, of a single inbound WebSocket **frame**.
    ///
    /// Default: `1048576` (1 MiB). Bounds one read; `max_message_size` bounds
    /// the reassembled total.
    #[serde(default = "default_ws_max_frame_size")]
    pub max_frame_size: usize,

    /// Depth, in frames, of each connection's outbound queue.
    ///
    /// Default: `64`. When a connection's queue is full, the frame is **not**
    /// buffered: `ephpm_ws_send` / `ephpm_ws_broadcast` return failure for that
    /// connection and the socket is closed with WebSocket status `1013`. A slow
    /// reader costs one connection, never the server's memory.
    ///
    /// `0` is not a valid depth and is normalized to `1` with a warning.
    #[serde(default = "default_ws_send_queue")]
    pub send_queue: usize,

    /// Seconds between server-initiated WebSocket pings.
    ///
    /// Default: `30`. `0` disables keepalive pings. Pings are what keep an
    /// otherwise-idle connection's [`WebSocketConfig::idle_timeout_secs`] from
    /// expiring, so disabling them means idle connections are dropped.
    #[serde(default = "default_ws_ping_interval_secs")]
    pub ping_interval_secs: u64,

    /// Seconds a connection may go without receiving **any** frame (including a
    /// pong) before it is closed.
    ///
    /// Default: `120`. `0` disables the check. Keep this comfortably larger
    /// than [`WebSocketConfig::ping_interval_secs`] — a client that answers
    /// pings refreshes the timer, so the timeout only fires for a peer that has
    /// genuinely gone away without a TCP reset.
    #[serde(default = "default_ws_idle_timeout_secs")]
    pub idle_timeout_secs: u64,
}

impl Default for WebSocketConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_connections: default_ws_max_connections(),
            max_connections_per_site: default_ws_max_connections_per_site(),
            max_message_size: default_ws_max_message_size(),
            max_frame_size: default_ws_max_frame_size(),
            send_queue: default_ws_send_queue(),
            ping_interval_secs: default_ws_ping_interval_secs(),
            idle_timeout_secs: default_ws_idle_timeout_secs(),
        }
    }
}

/// Top-level database proxy configuration (`[db]`).
///
/// When present, ePHPm starts a transparent SQL proxy between PHP and the
/// real database. PHP connects to `127.0.0.1:3306` (or the configured
/// `listen` address) — it never talks to the database directly.
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct DbConfig {
    /// `MySQL` proxy configuration.
    #[serde(default)]
    pub mysql: Option<DbBackendConfig>,

    /// `PostgreSQL` proxy configuration.
    #[serde(default)]
    pub postgres: Option<DbBackendConfig>,

    /// TDS (`SQL Server`) proxy configuration.
    #[serde(default)]
    pub tds: Option<DbBackendConfig>,

    /// Embedded `SQLite` configuration (via litewire).

    ///
    /// When enabled, starts an in-process `SQLite` database with `MySQL`/Hrana
    /// wire protocol frontends. PHP connects via `pdo_mysql` — no external
    /// database server needed.
    #[serde(default)]
    pub sqlite: Option<SqliteConfig>,

    /// Read/write splitting settings (requires replicas on at least one backend).
    #[serde(default)]
    pub read_write_split: ReadWriteSplitConfig,

    /// Query analysis and optimization settings.
    #[serde(default)]
    pub analysis: DbAnalysisConfig,

    /// Baseline authentication for the **shared** SQL wire listeners
    /// (`[db.mysql]` proxy, and single-node / whole-database clustered
    /// `[db.sqlite]`).
    #[serde(default)]
    pub wire_auth: WireAuthConfig,
}

/// Baseline authentication for the shared SQL wire listeners
/// (`[db.wire_auth]`).
///
/// # What this gates
///
/// Three listeners historically authenticated **nobody** — anything that could
/// reach the loopback port (including a tenant's own PHP) connected
/// credential-free and got full read/write access to the database:
///
/// * the `[db.mysql]` / (unaffected: `[db.postgres]`) forwarding proxy, which
///   read and discarded the client handshake;
/// * single-node `[db.sqlite]` (one litewire `MySQL` frontend over the embedded
///   Turso engine);
/// * whole-database clustered `[db.sqlite]` (the same frontend, CDC-replicated).
///
/// The per-site (multi-tenant) MySQL listener is **not** gated here: it already
/// authenticates each virtual host with its own `HMAC-SHA256(secret, site_key)`
/// credential (see `site_wire_auth`), and this section does not change it.
///
/// # The default is secure (a behavior change)
///
/// Authentication is **required by default** ([`allow_insecure_no_auth`] is
/// `false`). PHP keeps working transparently: the server injects the shared
/// credential into each request's `$_SERVER` (`DB_USER` / `DB_PASSWORD` / …) the
/// same way per-site mode injects per-site credentials, so stock `pdo_mysql`
/// auto-discovers it. An external client with no credential — anything that is
/// not this process's own PHP — is now refused at the handshake.
///
/// [`allow_insecure_no_auth`]: Self::allow_insecure_no_auth
///
/// # Where the credential comes from
///
/// In order of precedence:
///
/// 1. [`password`](Self::password) when set — an explicit shared password;
/// 2. otherwise `HMAC-SHA256([kv] secret, "EPHPM:db-wire")`, hex-encoded — the
///    same style `site_wire_auth` derives per-site passwords with, stable across
///    restarts, which is what lets a co-located CLI authenticate;
/// 3. otherwise a fresh per-process random credential — the listener is still
///    authenticated and the in-process PHP still connects (the credential is
///    injected into `$_SERVER`), but external clients and the CLI wire path
///    cannot authenticate across restarts (the credential rotates on restart).
///
/// The credential is never written to the process environment (so `getenv()`
/// cannot read it) and never logged; only per-request `$_SERVER` derivations
/// reach PHP.
///
/// # Security note (config-read ⇒ impersonation)
///
/// With a configured `password` or a stable `[kv] secret`, anyone who can read
/// the config file can connect to the shared listener. That is the same trust
/// boundary `ephpm exec` and the per-site wire credential already document.
#[derive(Debug, Deserialize, Clone, Default)]
#[serde(deny_unknown_fields)]
pub struct WireAuthConfig {
    /// Opt out of authentication, restoring the pre-hardening credential-free
    /// behavior on the shared SQL wire listeners.
    ///
    /// Default: `false` (authentication required). Setting `true` makes the
    /// listeners accept any client with no credential again — intended only for
    /// deployments where the ports are firewalled from untrusted networks and
    /// the operator explicitly wants open loopback access (for example an
    /// external tool that cannot carry the injected credential). Startup logs a
    /// loud `WARN` when it is enabled.
    #[serde(default)]
    pub allow_insecure_no_auth: bool,

    /// Explicit shared password for the wire listeners.
    ///
    /// When set, it is the credential PHP and external clients must present
    /// (and the one injected into `$_SERVER`). When unset, the credential is
    /// derived from `[kv] secret`, or — if that is also unset — generated
    /// per-process. Never logged. Default: `None`.
    #[serde(default)]
    pub password: Option<String>,
}

/// Embedded `SQLite` database configuration (`[db.sqlite]`).
///
/// Uses litewire to expose `SQLite` via `MySQL` wire protocol, so PHP apps
/// can use their existing `pdo_mysql` drivers transparently.
/// Unknown keys are rejected at startup for the same reason as
/// [`ReplicationConfig`]: `[db.sqlite]` selects the embedded-database mode, and
/// a key this binary does not know is far more likely to be a typo or a knob
/// from a newer version than something safe to ignore. The v0.7.0 removals
/// (`sqld`, `engine = "rusqlite"`) are still *declared* — as
/// [`sqld`](Self::sqld) and a validated [`engine`](Self::engine) — so upgrading
/// configs keep parsing and get a warning or a migration message instead of a
/// bare "unknown field".
#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct SqliteConfig {
    /// Path to the `SQLite` database file.
    ///
    /// Used in **single-site** mode (no `[server] sites_dir`). In multi-site
    /// mode this is ignored in favour of [`dir`](Self::dir) — see below.
    ///
    /// Default: `"ephpm.db"` in the current working directory.
    #[serde(default = "default_sqlite_path")]
    pub path: String,

    /// Directory holding **per-site** database files (multi-site mode only).
    ///
    /// When `[server] sites_dir` is set (multi-site / multi-tenant mode) each
    /// virtual host gets its **own** database file at `<dir>/<site-key>.db`,
    /// opened lazily on that site's first query and cached (bounded by
    /// [`max_open_dbs`](Self::max_open_dbs)). This is the isolation unit for
    /// secure multi-tenancy: Turso has no per-schema ACL, so the database file
    /// is the only tenant boundary — one file per site means one tenant's SQL
    /// cannot name, read, or write another tenant's data.
    ///
    /// The filename component is the **canonical site key**: the same validated
    /// `[a-z0-9._-]` key that selected the document root — `Host` normalized
    /// (port and trailing dot stripped, lowercased) with
    /// [`sites_domain_suffix`](ServerConfig::sites_domain_suffix) removed. A
    /// database path is never derived from a raw `Host` header, and a tenant
    /// reached by two of its names still has exactly one database (issue #290).
    ///
    /// A well-formed but **unknown** host has no site key, so it gets no
    /// database at all rather than minting one named after the header
    /// (issue #291).
    ///
    /// **Required in multi-site mode** — startup fails closed if `sites_dir` is
    /// set, `[db.sqlite]` is present (single-node), and `dir` is unset, rather
    /// than silently scattering per-site files or falling back to one shared
    /// database (which would defeat tenant isolation). Ignored (with a startup
    /// warning) in single-site mode. Also required (and used) in per-site
    /// clustered mode (`[db.sqlite.replication] per_site = true`); unused in
    /// whole-database clustered mode (`per_site = false`).
    ///
    /// Default: `None`.
    #[serde(default)]
    pub dir: Option<String>,

    /// Maximum number of per-site databases held open at once (multi-site
    /// mode only).
    ///
    /// Turso keeps a file open per `Database` factory (roughly `db` + `-wal`,
    /// so budget ~3 fds each). This bounds the number of simultaneously-open
    /// site databases: when the cache is full, the least-recently-used **idle**
    /// site (one with no in-flight request or live bridge session) is closed to
    /// make room; a later request for it re-opens transparently. A site with a
    /// live session is never evicted, so this is a *soft* bound on file
    /// descriptors — size it with headroom under the process `RLIMIT_NOFILE`
    /// (`max_open_dbs × ~3 + server sockets`).
    ///
    /// Default: `256`.
    #[serde(default = "default_sqlite_max_open_dbs")]
    pub max_open_dbs: usize,

    /// Database engine. As of v0.7.0 the only value is `"turso"` (the
    /// default) — the Turso Database engine, a ground-up Rust rewrite of
    /// `SQLite`.
    ///
    /// The legacy `"sqlite"` / `"rusqlite"` in-process C engine and the
    /// `sqld` clustered sidecar were removed in v0.7.0. Setting `engine` to
    /// either of those legacy values is a hard startup error (with a
    /// migration message) rather than a silent fallback to a now-absent
    /// backend. Any other value is likewise rejected at startup.
    #[serde(default = "default_sqlite_engine")]
    pub engine: String,

    /// Wire protocol proxy settings.
    #[serde(default)]
    pub proxy: SqliteProxyConfig,

    /// DEPRECATED (removed in v0.7.0): the `[db.sqlite.sqld]` block.
    ///
    /// sqld and the rusqlite backend were removed in v0.7.0. Clustered
    /// SQLite now replicates through the in-process Turso CDC path (no sqld
    /// sidecar), so this section no longer controls anything. It is still
    /// parsed so upgrading configs do not hard-fail; startup logs a warning
    /// when it is present. Delete it.
    #[serde(default)]
    pub sqld: Option<DeprecatedSqldConfig>,

    /// Replication settings (clustered mode only).
    #[serde(default)]
    pub replication: ReplicationConfig,

    /// Scheduled backups of every embedded database to S3-compatible object
    /// storage (`[db.sqlite.backup]`). Off by default.
    #[serde(default)]
    pub backup: DbBackupConfig,
}

/// Scheduled embedded-database backups to object storage
/// (`[db.sqlite.backup]`).
///
/// Every `interval`, each embedded database (the one `[db.sqlite] path` in
/// single-node mode; every `<dir>/<site-key>.db` in per-site mode, open or
/// not) is snapshotted with `VACUUM INTO` through an in-process engine handle
/// (memory-bounded in the engine as of the pinned Turso `v0.8.3-ephpm.3`) —
/// never a second process on the file — gzipped and uploaded as
/// `<s3_path>/<site-key>/<YYYYMMDDTHHMMSSZ>.db.gz`. **RPO = `interval`.**
/// Objects older than `retention` are deleted after each successful upload
/// for that site, always keeping the newest. Restore with `ephpm db restore`.
///
/// # Memory headroom
///
/// Budget **roughly ~100 MB of extra resident memory per database being
/// snapshotted** when you turn this on. The snapshot's peak does **not** grow
/// with the database's total size (stock Turso 0.8.3 needed ~2× the file and
/// OOM-killed large backups; the pinned engine fixed that): it is bounded by
/// about `66 MiB + 2× the largest single index` in that database. A database
/// whose largest index is small stays near the ~66 MiB floor — a 328 MiB
/// TEXT-indexed database measured ~62 MB peak; a database carrying one very
/// large index needs more, sized by that index, not the file.
///
/// Within a tick **up to four databases are snapshotted at once**
/// (`BACKUP_CONCURRENCY` in `db_backup.rs`), so a **single-node** server pays
/// the per-database figure once (~100 MB), while a **multi-tenant** server
/// pays up to **4×** it at peak (≈400 MB for typical small-index sites, more
/// if several large-index sites happen to tick together). Measure your own
/// shape with `cargo run -p ephpm-server --example db_backup_memtest`.
///
/// The object is a plain gzip of a standard SQLite file, **not** encrypted
/// by ePHPm (unlike `[kv.snapshot]`, so that anything can open it when ePHPm
/// is gone and no `[kv] secret` is needed): the bucket must carry server-side
/// encryption and a tight policy.
///
/// The destination is **either** an S3-compatible bucket ([`s3_bucket`]) **or**
/// a local filesystem directory ([`dir`]); set exactly one when `enabled`.
/// With `dir`, objects are written under `<dir>/<s3_path>/<site-key>/…`
/// atomically, no AWS credentials are needed, and the S3 addressing knobs are
/// ignored — handy for on-disk backups and local blue-green / failover
/// testing.
///
/// [`s3_bucket`]: Self::s3_bucket
/// [`dir`]: Self::dir
///
/// Credentials (S3 only) come from `AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY`
/// (+ optional `AWS_SESSION_TOKEN`) in the environment only — never from this
/// file, never logged; startup fails with `enabled = true`, an `s3_bucket`
/// destination and none set.
///
/// Works in every embedded mode. In clustered modes each database is
/// snapshotted by exactly one node — its write node by default
/// (`source = "primary"`), or a non-write holder with `source = "replica"` —
/// gated on election/HRW ownership so no database is shipped twice per
/// interval, and `ephpm db restore` strips the CDC replication bookkeeping a
/// physical snapshot carries so the installed file is clean origin data.
/// Restoring INTO a running cluster is experimental and manual — replicas do
/// not auto-converge, so every node is stopped and every other node's copy
/// wiped (see `ephpm db restore`). Clustered mode is itself experimental (Turso
/// is Beta upstream), so clustered backup is too.
///
/// Unknown keys are a startup error, as in every section.
#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct DbBackupConfig {
    /// Turn scheduled backups on. Default: `false`. With `true`,
    /// [`s3_bucket`](Self::s3_bucket) is required.
    #[serde(default)]
    pub enabled: bool,

    /// Destination bucket (a lowercase S3 bucket name). Set **exactly one**
    /// of this or [`dir`](Self::dir) when `enabled = true`. Default: `None`.
    #[serde(default)]
    pub s3_bucket: Option<String>,

    /// Local-filesystem destination directory, as an alternative to
    /// [`s3_bucket`](Self::s3_bucket). When set, every backup object is
    /// written under this directory at
    /// `<dir>/<s3_path>/<site-key>/<YYYYMMDDTHHMMSSZ>.db.gz` (the same key
    /// shape S3 uses), atomically (temp file → fsync → rename). Needs **no**
    /// AWS credentials, and the `endpoint` / `region` / `path_style` S3
    /// addressing knobs do not apply (setting `endpoint` alongside `dir` is a
    /// startup error). Useful for simple on-disk backups and for local
    /// blue-green / failover testing. Set **exactly one** of this or
    /// `s3_bucket` when `enabled = true`. Default: `None`.
    #[serde(default)]
    pub dir: Option<String>,

    /// Key prefix inside the bucket; objects land at
    /// `<s3_path>/<site-key>/<YYYYMMDDTHHMMSSZ>.db.gz`. Leading and trailing
    /// slashes are ignored; empty puts the site directories at the bucket
    /// root. Default: `"ephpm/db"`.
    #[serde(default = "default_db_backup_s3_path")]
    pub s3_path: String,

    /// Snapshot cadence — the recovery point objective. Integer with `ms`,
    /// `s`, `m`, `h` or `d`. `"0"` is an error here (`enabled` is the
    /// switch). The first backup runs one interval after startup; a tick
    /// that overruns the interval is logged and the next starts when it
    /// finishes (ticks never overlap). Default: `"15m"`.
    #[serde(default = "default_db_backup_interval")]
    pub interval: String,

    /// Objects older than this are deleted after each successful upload for
    /// the site, **always keeping the newest object** regardless of age (a
    /// site that stopped changing keeps a restorable backup). Same format as
    /// `interval`; `"0"` is an error. Default: `"14d"`.
    #[serde(default = "default_db_backup_retention")]
    pub retention: String,

    /// S3-compatible endpoint origin (`http://minio:9000`,
    /// `https://<account>.r2.cloudflarestorage.com`). Default: AWS S3 for
    /// `region` (`https://s3.<region>.amazonaws.com`). Must carry a scheme.
    #[serde(default)]
    pub endpoint: Option<String>,

    /// SigV4 signing region (`auto` for Cloudflare R2). Default: `"us-east-1"`.
    #[serde(default = "default_kv_snapshot_region")]
    pub region: String,

    /// Path-style addressing (`endpoint/bucket/key`) rather than
    /// virtual-hosted (`bucket.endpoint/key`). Default: `true` when
    /// `endpoint` is set, `false` for AWS S3.
    #[serde(default)]
    pub path_style: Option<bool>,

    /// **Which node snapshots each clustered database.** `"primary"`
    /// (default) backs a database up from its write node — the elected
    /// primary in whole-database clustered mode, the site's HRW owner in
    /// per-site clustered mode — for the freshest recovery point; the
    /// `VACUUM INTO` read and its WAL pin land on that write-critical node.
    /// `"replica"` backs it up from a non-write holder instead (a
    /// non-primary node, or a non-owner node that holds a current copy of
    /// the site), sparing the write path the I/O and the WAL pin at the
    /// cost of `interval + replication lag` as the recovery point. A typo
    /// is a startup error naming the accepted values. **Only meaningful in
    /// clustered mode** — single-node and per-site-single servers have one
    /// holder, so this is ignored there (there is nowhere else to run it).
    /// Default: `"primary"`.
    #[serde(default = "default_db_backup_source")]
    pub source: String,
}

impl Default for DbBackupConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            s3_bucket: None,
            dir: None,
            s3_path: default_db_backup_s3_path(),
            interval: default_db_backup_interval(),
            retention: default_db_backup_retention(),
            endpoint: None,
            region: default_kv_snapshot_region(),
            path_style: None,
            source: default_db_backup_source(),
        }
    }
}

/// Which node runs a clustered database's scheduled backup.
///
/// The typed form of [`DbBackupConfig::source`], resolved by
/// [`DbBackupConfig::backup_source`]. Ignored outside clustered mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupSource {
    /// Back up from the write node — the whole-database primary, or a
    /// site's HRW owner. Freshest recovery point.
    Primary,
    /// Back up from a non-write holder — a non-primary node, or a non-owner
    /// node that holds a current copy of the site. Recovery point lags by
    /// replication lag; the write path is spared the `VACUUM` I/O.
    Replica,
}

impl DbBackupConfig {
    /// The key prefix with surrounding slashes removed (`""` or `"a/b"`).
    #[must_use]
    pub fn prefix(&self) -> String {
        self.s3_path.trim().trim_matches('/').to_string()
    }

    /// Path-style addressing as configured, or the default for the
    /// endpoint (`true` with a custom endpoint, `false` for AWS S3).
    #[must_use]
    pub fn effective_path_style(&self) -> bool {
        self.path_style.unwrap_or(self.endpoint.is_some())
    }

    /// The snapshot cadence.
    ///
    /// # Errors
    ///
    /// An unparsable or zero `interval`.
    pub fn interval(&self) -> Result<std::time::Duration, ConfigError> {
        let d = parse_duration_knob("[db.sqlite.backup] interval", &self.interval)?;
        if d.is_zero() {
            return Err(ConfigError::Validation(
                "[db.sqlite.backup] interval must be greater than zero (set enabled = false to \
                 turn backups off)"
                    .to_string(),
            ));
        }
        Ok(d)
    }

    /// The [`BackupSource`] this config selects, mapped lossily: anything
    /// other than a case-insensitive `"replica"` is [`BackupSource::Primary`]
    /// (the default). `Config::validate` rejects an unrecognized value up
    /// front, so by the time this is called the string is already known-good;
    /// defaulting to `Primary` here is the fail-safe direction (back up from
    /// the write node, never silently skip a database).
    #[must_use]
    pub fn backup_source(&self) -> BackupSource {
        if self.source.trim().eq_ignore_ascii_case("replica") {
            BackupSource::Replica
        } else {
            BackupSource::Primary
        }
    }

    /// How long objects are kept.
    ///
    /// # Errors
    ///
    /// An unparsable or zero `retention`.
    pub fn retention(&self) -> Result<std::time::Duration, ConfigError> {
        let d = parse_duration_knob("[db.sqlite.backup] retention", &self.retention)?;
        if d.is_zero() {
            return Err(ConfigError::Validation(
                "[db.sqlite.backup] retention must be greater than zero (the newest object is \
                 always kept; retention bounds how long older ones live)"
                    .to_string(),
            ));
        }
        Ok(d)
    }
}

fn default_db_backup_s3_path() -> String {
    "ephpm/db".to_string()
}

fn default_db_backup_source() -> String {
    "primary".to_string()
}

/// Every accepted `[db.sqlite.backup] source` value.
const DB_BACKUP_SOURCES: [&str; 2] = ["primary", "replica"];

fn default_db_backup_interval() -> String {
    "15m".to_string()
}

fn default_db_backup_retention() -> String {
    "14d".to_string()
}

// ── Distributed cron (`[cron]` + `[[cron.jobs]]`) ───────────────────────────

/// A job's overlap policy — the direct analogue of a Kubernetes
/// `CronJob`'s `.spec.concurrencyPolicy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConcurrencyPolicy {
    /// Skip the new run while the job's previous run is still active (default).
    Forbid,
    /// Start the new run regardless of a still-running previous one.
    Allow,
    /// Terminate the running instance (SIGTERM → grace → SIGKILL) then start.
    Replace,
}

const CRON_CONCURRENCY_POLICIES: [&str; 3] = ["forbid", "allow", "replace"];

/// `[cron]` — the distributed scheduler master switch and global guardrails.
///
/// When `enabled = true` the server runs an embedded scheduler that fires each
/// `[[cron.jobs]]` entry (and, for opted-in sites, the per-site
/// `.ephpm/cron/` directory tier) **exactly once across the cluster** per tick,
/// modelled on Kubernetes `CronJob`. A job with a `site` runs on that site's
/// HRW owner; a siteless job runs on the elected cluster leader; single-node
/// runs everything here. See `site/content/roadmap/distributed-cron.md`.
///
/// Unknown keys are a startup error, as in every section.
#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct CronConfig {
    /// Master switch. `false` (default) ⇒ no scheduler runs at all.
    #[serde(default)]
    pub enabled: bool,

    /// Default IANA timezone for jobs that omit their own `timezone`.
    /// Default: `"UTC"`. Coordination is always resolved to UTC instants, so
    /// this is a convenience for writing wall-clock schedules, never used for
    /// cross-node coordination directly.
    #[serde(default = "default_cron_timezone")]
    pub timezone: String,

    /// Node-wide cap on simultaneously-running cron jobs. Must be `>= 1`.
    /// When at the cap a due job is skipped (not queued) for this tick, like
    /// a traditional cron under load. Default: `4`.
    #[serde(default = "default_cron_max_concurrent")]
    pub max_concurrent: u32,

    /// Enable the per-site `.ephpm/cron/` directory tier for **every** site
    /// (operator opt-in; a tenant can never self-enable). Default: `false`.
    /// `directory_cron_sites` enables it for specific sites instead.
    #[serde(default)]
    pub directory_cron: bool,

    /// Site keys for which the `.ephpm/cron/` directory tier is enabled,
    /// unioned with `directory_cron`. Ignored when `directory_cron = true`.
    /// Default: empty.
    #[serde(default)]
    pub directory_cron_sites: Vec<String>,

    /// Cap on directory-tier jobs discovered per site; files beyond this are
    /// ignored with a WARN. Default: `20`.
    #[serde(default = "default_cron_max_jobs_per_site")]
    pub max_jobs_per_site: u32,

    /// Override the fixed clock for the directory `hourly/` cadence (default
    /// `"0 * * * *"`, i.e. on the hour). A five-field cron expression.
    #[serde(default)]
    pub directory_hourly: Option<String>,

    /// Override the fixed clock for the directory `daily/` cadence (default
    /// `"0 0 * * *"`, i.e. midnight).
    #[serde(default)]
    pub directory_daily: Option<String>,

    /// Override the fixed clock for the directory `weekly/` cadence (default
    /// `"0 0 * * 0"`, i.e. Sunday midnight).
    #[serde(default)]
    pub directory_weekly: Option<String>,

    /// Override the fixed clock for the directory `monthly/` cadence (default
    /// `"0 0 1 * *"`, i.e. the 1st at midnight).
    #[serde(default)]
    pub directory_monthly: Option<String>,

    /// Default memory ceiling for a cron job that does not set its own
    /// `memory_max`. A byte count or a number with `K`/`M`/`G` (1024-based,
    /// PHP-style), or `"0"`/`"unlimited"`/`"none"` for no ceiling. **Unset
    /// (default) ⇒ ≈ 33 % of the memory budget** ePHPm detects for itself (its
    /// own cgroup `memory.max`, else host RAM; nothing on a platform with no
    /// probe, e.g. macOS). This is **availability** (DoS) hardening, not
    /// confidentiality: it stops a tenant cron script from exhausting host
    /// memory. On a forked binary (`ephpm exec`) cron child it is an OS
    /// `RLIMIT_AS` address-space cap; on a PHP (`ephpm php --site`) cron child
    /// it is the PHP `memory_limit` ceiling (a tenant `ini_set('memory_limit',
    /// '-1')` can no longer lift it — the `g_cli_mode` skip is not taken for a
    /// tenant site). Env: `EPHPM_CRON__MEMORY_MAX`.
    #[serde(default)]
    pub memory_max: Option<String>,

    /// Default CPU ceiling for a cron job that does not set its own `cpu_max`,
    /// in CPU **cores** (e.g. `0.5`, `2.0`). `0` ⇒ no ceiling. **Unset
    /// (default) ⇒ half the CPU** ePHPm detects for itself (its own cgroup
    /// `cpu.max` quota, else host parallelism), floored at `1.0`. Enforced on
    /// every forked per-site cron child (binary and PHP) as an `RLIMIT_CPU`
    /// CPU-time ceiling of `ceil(cpu_max × timeout)` seconds — a runaway loop
    /// is SIGKILLed once it has burned that much CPU time, independently of the
    /// wall-clock `timeout`. Env: `EPHPM_CRON__CPU_MAX`.
    #[serde(default)]
    pub cpu_max: Option<f64>,

    /// Operator-defined jobs (`[[cron.jobs]]`).
    #[serde(default)]
    pub jobs: Vec<CronJob>,
}

impl Default for CronConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            timezone: default_cron_timezone(),
            max_concurrent: default_cron_max_concurrent(),
            directory_cron: false,
            directory_cron_sites: Vec::new(),
            max_jobs_per_site: default_cron_max_jobs_per_site(),
            directory_hourly: None,
            directory_daily: None,
            directory_weekly: None,
            directory_monthly: None,
            memory_max: None,
            cpu_max: None,
            jobs: Vec::new(),
        }
    }
}

/// One operator-defined scheduled job (`[[cron.jobs]]`).
#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct CronJob {
    /// Unique identifier — the lease key, metric label, and log key.
    pub name: String,

    /// The virtual host this job runs as. Present ⇒ it runs as that vhost on
    /// the site's HRW owner with that tenant's `DB_*`/KV credentials. Absent ⇒
    /// a "siteless" job that runs on the elected cluster leader only, with no
    /// tenant credentials.
    #[serde(default)]
    pub site: Option<String>,

    /// Five-field cron expression (minute hour day-of-month month day-of-week),
    /// one-minute granularity.
    pub schedule: String,

    /// Per-job IANA timezone override of `[cron] timezone`.
    #[serde(default)]
    pub timezone: Option<String>,

    /// The command and its arguments as an argv array (never a shell string).
    /// A first element ending in `.php` runs through `ephpm php --site`
    /// (DB bridge bound); any other first element runs through
    /// `ephpm exec [--site]`. A `.php` command with no `site` is a config
    /// error.
    pub command: Vec<String>,

    /// Wall-clock cap; the child is killed (SIGTERM → grace → SIGKILL) when it
    /// is exceeded. Integer with a unit (`ms`, `s`, `m`, `h`, `d`). Must be
    /// greater than zero. Default: `"1h"`.
    #[serde(default = "default_cron_timeout")]
    pub timeout: String,

    /// Overlap policy: `forbid` (default), `allow`, or `replace`.
    #[serde(default = "default_cron_concurrency_policy")]
    pub concurrency_policy: String,

    /// Kubernetes `startingDeadlineSeconds` analogue. **Unset (default) ⇒ no
    /// catch-up**: only a tick that is current (within this minute) fires; a
    /// missed tick is skipped. When set, the single most-recent missed
    /// schedule within the deadline window fires; older ones are skipped.
    #[serde(default)]
    pub starting_deadline: Option<String>,

    /// Kubernetes `suspend`: when `true` the job is never evaluated or fired
    /// (but remains validated/listed). Default: `false`.
    #[serde(default)]
    pub suspend: bool,

    /// Per-job override of `[cron] memory_max` (same syntax and semantics). A
    /// byte count or a number with `K`/`M`/`G`, or `"0"`/`"unlimited"`/`"none"`
    /// for no ceiling. Unset ⇒ the `[cron] memory_max` default.
    #[serde(default)]
    pub memory_max: Option<String>,

    /// Per-job override of `[cron] cpu_max`, in CPU cores (`0` = no ceiling).
    /// Unset ⇒ the `[cron] cpu_max` default.
    #[serde(default)]
    pub cpu_max: Option<f64>,
}

fn default_cron_timezone() -> String {
    "UTC".to_string()
}

fn default_cron_max_concurrent() -> u32 {
    4
}

fn default_cron_max_jobs_per_site() -> u32 {
    20
}

fn default_cron_timeout() -> String {
    "1h".to_string()
}

fn default_cron_concurrency_policy() -> String {
    "forbid".to_string()
}

impl CronJob {
    /// The parsed schedule.
    ///
    /// # Errors
    ///
    /// An invalid five-field cron expression.
    pub fn schedule_parsed(&self) -> Result<CronSchedule, ConfigError> {
        CronSchedule::parse(&self.schedule).map_err(|e| {
            ConfigError::Validation(format!("[[cron.jobs]] {:?} schedule: {e}", self.name))
        })
    }

    /// The resolved IANA timezone (the job's override, else the supplied
    /// default).
    ///
    /// # Errors
    ///
    /// An invalid IANA timezone name.
    pub fn timezone_resolved(&self, default_tz: &str) -> Result<chrono_tz::Tz, ConfigError> {
        let name = self.timezone.as_deref().unwrap_or(default_tz);
        parse_timezone(name).map_err(|e| {
            ConfigError::Validation(format!("[[cron.jobs]] {:?} timezone: {e}", self.name))
        })
    }

    /// The wall-clock timeout (always greater than zero).
    ///
    /// # Errors
    ///
    /// An unparsable or zero `timeout`.
    pub fn timeout_duration(&self) -> Result<std::time::Duration, ConfigError> {
        let label = format!("[[cron.jobs]] {:?} timeout", self.name);
        let d = parse_duration_knob(&label, &self.timeout)?;
        if d.is_zero() {
            return Err(ConfigError::Validation(format!(
                "{label} must be greater than zero (a cron run always has a wall-clock cap)"
            )));
        }
        Ok(d)
    }

    /// The catch-up deadline, when set.
    ///
    /// # Errors
    ///
    /// An unparsable `starting_deadline`.
    pub fn starting_deadline_duration(&self) -> Result<Option<std::time::Duration>, ConfigError> {
        match &self.starting_deadline {
            None => Ok(None),
            Some(raw) => {
                let label = format!("[[cron.jobs]] {:?} starting_deadline", self.name);
                Ok(Some(parse_duration_knob(&label, raw)?))
            }
        }
    }

    /// The overlap policy.
    ///
    /// # Errors
    ///
    /// A `concurrency_policy` outside `forbid`/`allow`/`replace`.
    pub fn concurrency_policy_parsed(&self) -> Result<ConcurrencyPolicy, ConfigError> {
        match self.concurrency_policy.as_str() {
            "forbid" => Ok(ConcurrencyPolicy::Forbid),
            "allow" => Ok(ConcurrencyPolicy::Allow),
            "replace" => Ok(ConcurrencyPolicy::Replace),
            other => Err(ConfigError::Validation(format!(
                "[[cron.jobs]] {:?} concurrency_policy must be one of {}, got {other:?}",
                self.name,
                CRON_CONCURRENCY_POLICIES.join(", "),
            ))),
        }
    }

    /// Does the command run PHP (first argv element ends in `.php`)?
    #[must_use]
    pub fn is_php_command(&self) -> bool {
        self.command.first().is_some_and(|c| c.to_ascii_lowercase().ends_with(".php"))
    }
}

impl CronConfig {
    /// Validate the whole `[cron]` section against the server config.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::Validation`] naming the offending job/field on
    /// any problem: a duplicate or empty `name`, invalid schedule/timezone,
    /// empty `command`, a zero/invalid `timeout`, an unknown
    /// `concurrency_policy`, `max_concurrent < 1`, a `.php` command without a
    /// `site`, or a `site`/directory tier used without `[server] sites_dir`.
    pub fn validate(&self, server: &ServerConfig) -> Result<(), ConfigError> {
        if self.max_concurrent < 1 {
            return Err(ConfigError::Validation(
                "[cron] max_concurrent must be at least 1".to_string(),
            ));
        }

        // The default timezone and any directory-cadence overrides must parse.
        parse_timezone(&self.timezone)
            .map_err(|e| ConfigError::Validation(format!("[cron] timezone: {e}")))?;
        for (knob, value) in [
            ("directory_hourly", &self.directory_hourly),
            ("directory_daily", &self.directory_daily),
            ("directory_weekly", &self.directory_weekly),
            ("directory_monthly", &self.directory_monthly),
        ] {
            if let Some(expr) = value {
                CronSchedule::parse(expr)
                    .map_err(|e| ConfigError::Validation(format!("[cron] {knob}: {e}")))?;
            }
        }

        // Section-level resource ceilings must parse (bytes / cores). The
        // derived defaults are never invalid, so this only guards an explicit
        // operator value.
        let default_mem = default_cron_memory_bytes();
        let default_cpu = default_cron_cpu_cores();
        parse_cron_memory_limit("[cron] memory_max", self.memory_max.as_deref(), default_mem)?;
        parse_cron_cpu_limit("[cron] cpu_max", self.cpu_max, default_cpu)?;

        // The directory tier is per-site, so it needs a sites directory.
        if (self.directory_cron || !self.directory_cron_sites.is_empty())
            && server.sites_dir.is_none()
        {
            return Err(ConfigError::Validation(
                "[cron] directory_cron / directory_cron_sites require [server] sites_dir \
                 (the per-site document roots whose .ephpm/cron/ directories are scanned)"
                    .to_string(),
            ));
        }

        let mut seen = std::collections::HashSet::new();
        for job in &self.jobs {
            if job.name.trim().is_empty() {
                return Err(ConfigError::Validation(
                    "[[cron.jobs]] name must not be empty".to_string(),
                ));
            }
            if !seen.insert(job.name.as_str()) {
                return Err(ConfigError::Validation(format!(
                    "[[cron.jobs]] duplicate job name {:?}",
                    job.name
                )));
            }
            if job.command.is_empty() {
                return Err(ConfigError::Validation(format!(
                    "[[cron.jobs]] {:?} command must be a non-empty argv array",
                    job.name
                )));
            }

            // Parse-validate every lossily-typed field (errors name the job).
            let schedule = job.schedule_parsed()?;
            let tz = job.timezone_resolved(&self.timezone)?;
            job.timeout_duration()?;
            job.starting_deadline_duration()?;
            job.concurrency_policy_parsed()?;
            parse_cron_memory_limit(
                &format!("[[cron.jobs]] {:?} memory_max", job.name),
                job.memory_max.as_deref(),
                default_mem,
            )?;
            parse_cron_cpu_limit(
                &format!("[[cron.jobs]] {:?} cpu_max", job.name),
                job.cpu_max,
                default_cpu,
            )?;

            // Reject a syntactically valid but never-matching schedule (e.g.
            // `0 0 31 2 *` — 31 February). It parses fine, but would never fire
            // and would burn the full ~4-year `next_after` search on every tick,
            // forever. Catch it once at startup instead.
            if schedule.next_after(chrono::Utc::now(), tz).is_none() {
                return Err(ConfigError::Validation(format!(
                    "[[cron.jobs]] {:?} schedule {:?} never fires (no matching time within four \
                     years) — check the day-of-month / month combination",
                    job.name, job.schedule
                )));
            }

            match &job.site {
                Some(site) => {
                    let Some(sites_dir) = &server.sites_dir else {
                        return Err(ConfigError::Validation(format!(
                            "[[cron.jobs]] {:?} sets site = {:?} but [server] sites_dir is not \
                             set — a per-site job needs the per-site document roots",
                            job.name, site
                        )));
                    };
                    // Fail closed: a per-site job must name a vhost that exists
                    // under sites_dir (the vhost directory name is the key).
                    if !sites_dir.join(site).is_dir() {
                        return Err(ConfigError::Validation(format!(
                            "[[cron.jobs]] {:?} site {:?} does not resolve to a virtual host \
                             directory under {} (create the site before scheduling for it)",
                            job.name,
                            site,
                            sites_dir.display(),
                        )));
                    }
                }
                None => {
                    if job.is_php_command() {
                        return Err(ConfigError::Validation(format!(
                            "[[cron.jobs]] {:?} runs a .php command ({:?}) but has no site; a \
                             siteless job runs a plain binary on the cluster leader — set a \
                             site to run PHP as that tenant",
                            job.name,
                            job.command.first().map_or("", String::as_str),
                        )));
                    }
                }
            }
        }
        Ok(())
    }
}

/// Wire protocol frontend addresses for the `SQLite` proxy (`[db.sqlite.proxy]`).
///
/// Unknown keys are rejected — see [`ReplicationConfig`]. A mis-typed listen
/// address key here would silently leave a frontend unbound (or bound to the
/// default address), which surfaces only as every client getting connection
/// refused at runtime.
#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct SqliteProxyConfig {
    /// `MySQL` wire protocol listen address.
    ///
    /// PHP connects here with `pdo_mysql`. Default: `"127.0.0.1:3306"`.
    #[serde(default = "default_sqlite_mysql_listen")]
    pub mysql_listen: String,

    /// Hrana HTTP API listen address (optional).
    ///
    /// Useful for CI tooling, health checks, and direct HTTP access.
    #[serde(default)]
    pub hrana_listen: Option<String>,

    /// `PostgreSQL` wire protocol listen address (optional).
    ///
    /// When set, PHP can connect via `pdo_pgsql` as if talking to a real
    /// `PostgreSQL` server. Default: disabled.
    #[serde(default)]
    pub postgres_listen: Option<String>,

    /// `TDS` wire protocol listen address (optional).
    ///
    /// When set, clients can connect via the `TDS` protocol (SQL Server).
    /// Default: disabled.
    #[serde(default)]
    pub tds_listen: Option<String>,

    /// Maximum concurrent wire connections across the `MySQL`, `PostgreSQL`
    /// and `TDS` frontends combined. `0` means unlimited.
    ///
    /// Connections beyond the cap are refused at accept time (`MySQL`
    /// clients receive error 1040 "Too many connections"; other protocols
    /// get a clean close) — never queued. Each accepted wire session holds
    /// one OS thread in litewire's session-worker model, so this cap also
    /// bounds those threads. The Hrana HTTP frontend is stateless and is
    /// not counted.
    ///
    /// Default: `0` (unlimited). Not the same knob as the `[db.mysql]`
    /// `max_connections`, which sizes the proxy's *backend* pool (default
    /// 20) and makes callers wait `pool_timeout` rather than refusing them.
    #[serde(default)]
    pub max_connections: usize,

    /// Whether to start the `MySQL` wire listener at all.
    ///
    /// Default: `true` (the listener is bound — current behavior preserved).
    ///
    /// Set to `false` for **bridge-only** multi-tenant deployments where every
    /// app talks to its per-site database exclusively through the in-process
    /// native `ephpm_db_*` SAPI bridge and nothing uses stock `pdo_mysql`. When
    /// `false`, ePHPm does **not** bind `mysql_listen` (no `:3306` frontend) and
    /// injects no `DB_HOST`/`DB_PORT`/`DB_USER`/`DB_PASSWORD` into requests — one
    /// fewer local attack surface on a hardened preview host. The per-site
    /// database registry and the `ephpm_db_*` bridge are still wired up, so
    /// in-process database access is unaffected; only the wire *frontend* is
    /// skipped. Applies to the per-site (multi-tenant) MySQL listener only.
    #[serde(default = "default_mysql_wire_enabled")]
    pub mysql_wire_enabled: bool,
}

impl Default for SqliteProxyConfig {
    fn default() -> Self {
        Self {
            mysql_listen: default_sqlite_mysql_listen(),
            hrana_listen: None,
            postgres_listen: None,
            tds_listen: None,
            max_connections: 0,
            mysql_wire_enabled: default_mysql_wire_enabled(),
        }
    }
}

/// DEPRECATED (removed in v0.7.0): `[db.sqlite.sqld]`.
///
/// The sqld child process and its Hrana/gRPC listeners were removed in
/// v0.7.0 along with the rusqlite backend. Clustered SQLite now replicates
/// through the in-process Turso CDC path — there is no sqld process to
/// configure. Every field here is parsed-but-ignored purely so an existing
/// config does not hard-fail on upgrade; startup logs a warning when the
/// section (or `write_permits`) is present. Delete the section.
///
/// # Deliberately NOT `deny_unknown_fields`
///
/// Every other section rejects unknown keys (see [`Config`]). This one must
/// not: it exists *only* so a config written for v0.6.x still parses, and its
/// knobs were deleted in v0.7.0. Rejecting a key we no longer declare would
/// break exactly the upgrade path the block was kept for — the three fields
/// below are the ones worth warning about, not an exhaustive record of what
/// sqld once accepted. Pinned by
/// `deprecated_sqld_block_tolerates_its_own_removed_keys`.
#[derive(Debug, Deserialize, Clone, Default)]
pub struct DeprecatedSqldConfig {
    /// Removed: sqld's Hrana HTTP listen address. Ignored.
    #[serde(default)]
    pub http_listen: Option<String>,

    /// Removed: sqld's gRPC replication listen address. Ignored.
    #[serde(default)]
    pub grpc_listen: Option<String>,

    /// Removed: sqld's single-writer admission semaphore. Turso is MVCC
    /// (concurrent writers), so there is no single writer to gate — the
    /// c>=8 write collapse this mitigated (issue #217) cannot occur.
    /// Ignored.
    #[serde(default)]
    pub write_permits: Option<usize>,
}

/// Replication configuration (`[db.sqlite.replication]`).
///
/// Selects this node's clustered-replication role and, via
/// [`per_site`](Self::per_site), the *tenancy* of the replicated database.
///
/// # Unknown keys are a hard startup error
///
/// This struct is `deny_unknown_fields` because every knob in it selects a
/// **mode**, and a mis-typed or not-yet-supported mode knob is the one kind of
/// config error that passes every health check while running the wrong thing.
/// The motivating case: `per_site = true` on a binary that predates the knob
/// parsed happily, was ignored, and the node came up in whole-database
/// clustered mode — every tenant sharing one database — with nothing in the
/// logs to say so. Serde's default (silently drop unknown fields) turns an
/// operator's explicit instruction into a no-op, which is exactly what the
/// "no silent no-op config knobs" rule in `CLAUDE.md` forbids.
///
/// The forward-compatibility cost is intended: a config naming a knob this
/// binary does not implement must fail loudly rather than run a different mode
/// than the operator asked for. Removed-but-still-honoured knobs
/// ([`cdc_experimental`](Self::cdc_experimental)) stay declared here precisely
/// so upgrading configs keep parsing — they warn at startup instead.
#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct ReplicationConfig {
    /// Replication role: `"auto"`, `"primary"`, `"replica"`, or `"single"`.
    ///
    /// - `"auto"`: elected via gossip (the alive node whose `node_id` sorts
    ///   lowest wins) when `[cluster] enabled = true`; single-node otherwise
    /// - `"primary"`: force this node as primary
    /// - `"replica"`: force this node as replica
    /// - `"single"` (alias `"none"`): force single-node (no replication) even
    ///   with `[cluster] enabled = true`
    ///
    /// The match is exact and case-sensitive. Any other value (including a
    /// different case, e.g. `"Primary"`) is rejected by [`Config::validate`]
    /// at startup. It used to fall through to single-node silently, so a
    /// typo'd `role = "primay"` came up unreplicated with every health check
    /// green. The `embedded SQLite mode selected` startup log line shows the
    /// mode actually chosen.
    #[serde(default = "default_replication_role")]
    pub role: String,

    /// gRPC URL of the primary node (for replicas).
    ///
    /// Set automatically when `role = "auto"`. Required when `role = "replica"`.
    #[serde(default)]
    pub primary_grpc_url: String,

    /// DEPRECATED (removed in v0.7.0): the CDC-native replication opt-in.
    ///
    /// Default: `false`. In v0.6.x this gated the experimental Turso CDC
    /// clustered path against the sqld sidecar. As of v0.7.0 sqld is gone
    /// and CDC is the *only* clustered SQLite replication path, always
    /// active in clustered mode — so this flag no longer selects anything.
    /// It is still parsed so upgrading configs do not hard-fail; startup
    /// logs a warning when it is set. Delete it.
    #[serde(default)]
    pub cdc_experimental: bool,

    /// Maximum snapshot-bootstrap payload a cold replica will accept
    /// from the primary, in bytes. Default: 1 GiB.
    ///
    /// Consulted on the clustered Turso CDC path, where a joining replica
    /// pulls a logical dump of the primary's database over the cluster
    /// channel.
    /// The advertised length in the snapshot header is checked against
    /// this before any buffer is reserved, and the running total is
    /// checked as chunks arrive — so a peer that streams forever, or
    /// claims an absurd length, is cut off instead of exhausting
    /// memory.
    ///
    /// Raise it if a legitimate database dump is larger than the
    /// default; bootstrap fails with a message naming this knob when it
    /// is too low.
    #[serde(default = "default_max_snapshot_bytes")]
    pub max_snapshot_bytes: u64,

    /// Replicate **per-site** databases across the cluster (multi-tenant
    /// clustered mode). Default: `false`.
    ///
    /// Only meaningful when clustered mode is active (`[cluster] enabled`
    /// with `replication.role` = `auto`/`primary`/`replica`) **and**
    /// `[server] sites_dir` is set (multi-tenant, one Turso database per
    /// virtual host at `[db.sqlite] dir`/`<site-key>.db`). When `true`,
    /// each site's database replicates across every node so any node can
    /// serve any site's reads, and ownership of a site's writes is chosen
    /// by rendezvous hashing (HRW) over the alive nodes — on a node death
    /// only that node's sites move, each to a node already holding a warm
    /// replica.
    ///
    /// When `false` (the default), a clustered + multi-site config gets
    /// **no** per-site isolation: all virtual hosts share the single
    /// clustered database (the pre-existing behaviour, with a startup
    /// warning). Setting this to `true` turns on the per-site clustered
    /// replication path instead.
    ///
    /// Ignored (no effect) outside clustered multi-site mode: a
    /// single-node multi-site deployment already isolates per site, and a
    /// single-database clustered deployment has no per-site dimension.
    ///
    /// **Writes are owner-served.** A request for a site this node does not
    /// own has its `ephpm_db_*` statements forwarded to the site's HRW owner
    /// over the (authenticated, encrypted) cluster channel, which executes
    /// them against its local database so the write is captured into CDC and
    /// replicates everywhere. Reads and writes therefore both work on any
    /// node, and read-your-writes holds because one node serves both.
    ///
    /// Forwarding covers **both** tenant routes: the `ephpm_db_*` bridge and
    /// stock `pdo_mysql` on the multi-tenant wire listener (`SiteWireRoute`,
    /// backed by the same `ClusteredSiteResolver`). A connection is routed
    /// once, when it opens; if ownership moves while it is open, the old
    /// owner refuses and the client sees an error until it reconnects.
    ///
    /// **Experimental.** The Turso engine is Beta upstream and this mode
    /// layers per-site CDC on top of it.
    #[serde(default = "default_replication_per_site")]
    pub per_site: bool,
}

impl Default for ReplicationConfig {
    fn default() -> Self {
        Self {
            role: default_replication_role(),
            primary_grpc_url: String::new(),
            cdc_experimental: false,
            max_snapshot_bytes: default_max_snapshot_bytes(),
            per_site: default_replication_per_site(),
        }
    }
}

/// Default for [`ReplicationConfig::per_site`]: off. Per-site clustered
/// replication is experimental and opt-in — a clustered multi-site config
/// keeps its pre-existing shared-database behaviour unless this is set.
fn default_replication_per_site() -> bool {
    false
}

fn default_max_snapshot_bytes() -> u64 {
    1024 * 1024 * 1024
}

/// Configuration for a single database backend (`MySQL` or `PostgreSQL`).
#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct DbBackendConfig {
    /// Primary database URL.
    ///
    /// Format: `mysql://user:pass@host:port/dbname` or
    /// `postgres://user:pass@host:port/dbname`.
    pub url: String,

    /// TCP address for the proxy to listen on.
    ///
    /// PHP connects here. Default: `"127.0.0.1:3306"` for `MySQL`,
    /// `"127.0.0.1:5432"` for `PostgreSQL`.
    #[serde(default)]
    pub listen: Option<String>,

    /// Planned: not yet implemented. Unix socket path for the proxy listener
    /// (faster than TCP for local PHP). Currently parsed but not acted upon —
    /// only the TCP `listen` address is active, and a warning is logged at
    /// startup when this is set.
    #[serde(default)]
    pub socket: Option<std::path::PathBuf>,

    /// Minimum number of backend connections to keep open (warm pool).
    ///
    /// Default: `2`.
    #[serde(default = "default_min_connections")]
    pub min_connections: u32,

    /// Maximum total backend connections (in-use + idle).
    ///
    /// PHP requests that arrive when all connections are busy will wait up
    /// to `pool_timeout` before receiving a connection error.
    ///
    /// Default: `20`.
    #[serde(default = "default_max_connections")]
    pub max_connections: u32,

    /// Duration string for closing idle backend connections.
    ///
    /// Default: `"300s"`.
    #[serde(default = "default_idle_timeout")]
    pub idle_timeout: String,

    /// Duration string for maximum backend connection lifetime.
    ///
    /// Connections older than this are closed and replaced to prevent stale
    /// state from accumulating on the database server.
    ///
    /// Default: `"1800s"`.
    #[serde(default = "default_max_lifetime")]
    pub max_lifetime: String,

    /// Duration string to wait for an available connection before failing.
    ///
    /// Default: `"5s"`.
    #[serde(default = "default_pool_timeout")]
    pub pool_timeout: String,

    /// Duration string between backend connection health checks.
    ///
    /// Default: `"30s"`.
    #[serde(default = "default_health_check_interval")]
    pub health_check_interval: String,

    /// When `true`, inject `DB_HOST`, `DB_PORT`, `DB_NAME`, `DB_USER`,
    /// `DB_PASSWORD`, and `DATABASE_URL` environment variables into PHP
    /// pointing at the proxy listener. Framework auto-detection
    /// (Laravel, Symfony, `WordPress`) picks these up automatically.
    ///
    /// Default: `true`.
    #[serde(default = "default_inject_env")]
    pub inject_env: bool,

    /// Connection reset strategy when returning a connection to the pool.
    ///
    /// - `"smart"` — reset only after non-SELECT statements (`MySQL`:
    ///   `COM_RESET_CONNECTION`; `PostgreSQL`: `DISCARD ALL`). Best balance.
    /// - `"always"` — always reset on return. Safest, slight overhead.
    /// - `"never"` — skip reset. Fastest, but session state leaks between
    ///   PHP requests. Use only in trusted environments.
    ///
    /// Default: `"smart"`.
    #[serde(default = "default_reset_strategy")]
    pub reset_strategy: String,

    /// Read replica configuration.
    #[serde(default)]
    pub replicas: Option<ReplicasConfig>,
}

/// Hand-written so a Rust-constructed `DbBackendConfig` lands on exactly
/// the values an empty TOML table would produce. A derived `Default` would
/// give `min_connections = 0` and empty duration strings — values no
/// TOML-loaded config can ever hold, which is a trap for tests.
impl Default for DbBackendConfig {
    fn default() -> Self {
        Self {
            url: String::new(),
            listen: None,
            socket: None,
            min_connections: default_min_connections(),
            max_connections: default_max_connections(),
            idle_timeout: default_idle_timeout(),
            max_lifetime: default_max_lifetime(),
            pool_timeout: default_pool_timeout(),
            health_check_interval: default_health_check_interval(),
            inject_env: default_inject_env(),
            reset_strategy: default_reset_strategy(),
            replicas: None,
        }
    }
}

/// Read replica configuration for a database backend.
#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct ReplicasConfig {
    /// Replica database URLs. Reads are distributed across these;
    /// writes always go to the primary.
    pub urls: Vec<String>,
}

/// Read/write splitting configuration (`[db.read_write_split]`).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadWriteSplitConfig {
    /// Enable read/write splitting. Requires at least one backend with replicas.
    ///
    /// Default: `false`.
    #[serde(default)]
    pub enabled: bool,

    /// Load balancing strategy for reads.
    ///
    /// - `"sticky-after-write"` — after a write, reads stay on the primary
    ///   for `sticky_duration` to avoid read-your-writes inconsistency.
    /// - `"lag-aware"` — (planned: not yet implemented) skip replicas whose
    ///   replication lag exceeds `max_replica_lag`.
    ///
    /// Default: `"sticky-after-write"`.
    #[serde(default = "default_rw_strategy")]
    pub strategy: String,

    /// Duration string: after a write, how long reads stick to the primary.
    ///
    /// Default: `"2s"`.
    #[serde(default = "default_sticky_duration")]
    pub sticky_duration: String,

    /// Planned: not yet implemented. Duration string for maximum acceptable
    /// replication lag (lag-aware strategy). Currently parsed but not acted upon.
    ///
    /// Default: `"500ms"`.
    #[serde(default = "default_max_replica_lag")]
    pub max_replica_lag: String,
}

impl Default for ReadWriteSplitConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            strategy: default_rw_strategy(),
            sticky_duration: default_sticky_duration(),
            max_replica_lag: default_max_replica_lag(),
        }
    }
}

/// Query analysis and optimization configuration (`[db.analysis]`).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DbAnalysisConfig {
    /// Enable query digest tracking and Prometheus metrics.
    ///
    /// When enabled, every SQL query is normalized, hashed, and tracked
    /// with timing, throughput, and error metrics. Disable to eliminate
    /// the per-query overhead on high-throughput workloads.
    ///
    /// Default: `true`.
    #[serde(default = "default_query_stats_enabled")]
    pub query_stats: bool,

    /// Log the raw SQL of statements that fail at the embedded-SQLite wire
    /// frontend (litewire), at WARN.
    ///
    /// When enabled, a statement that errors while being served by the
    /// embedded Turso MySQL/PostgreSQL/Hrana/TDS frontends is logged with its
    /// failing SQL text (truncated by litewire). This covers the single-node,
    /// per-site, and clustered embedded-SQLite modes; it does not affect the
    /// `[db.mysql]` / `[db.postgres]` proxies, which forward to a real server.
    ///
    /// **Off by default, and a data-exposure risk when on:** the logged SQL is
    /// the raw statement, so literal values embedded in it — which may be
    /// tenant data — land in the logs. Enable only for debugging, and only
    /// where the logs are an acceptable place for that data.
    ///
    /// Default: `false`.
    #[serde(default)]
    pub log_failed_sql: bool,

    /// Duration threshold for logging slow queries.
    ///
    /// Queries exceeding this time are logged at WARN and counted in
    /// `ephpm_query_slow_total`. No `EXPLAIN` is run (see `auto_explain`).
    ///
    /// Default: `"1s"`.
    #[serde(default = "default_slow_query_threshold")]
    pub slow_query_threshold: String,

    /// Planned: not yet implemented. Enable automatic `EXPLAIN` on slow queries.
    ///
    /// When enabled, the proxy will automatically run `EXPLAIN` on queries that
    /// exceed the slow query threshold. Currently parsed but not acted upon.
    ///
    /// Default: `false`.
    #[serde(default)]
    pub auto_explain: bool,

    /// Planned: not yet implemented. Output target for `EXPLAIN` analysis results.
    ///
    /// Values: `"stderr"`, `"stdout"`. Currently parsed but not acted upon.
    ///
    /// Default: `"stderr"`.
    #[serde(default = "default_auto_explain_target")]
    pub auto_explain_target: String,

    /// Maximum number of query digest entries to store in memory.
    ///
    /// Older entries are evicted when the limit is reached.
    ///
    /// Default: `100000`.
    #[serde(default = "default_digest_max_entries")]
    pub digest_store_max_entries: usize,

    /// Maximum number of distinct `digest` label values emitted to
    /// Prometheus. Digests beyond the cap fold into `digest="__other__"`,
    /// bounding metric cardinality. There is no unlimited setting: admission
    /// is `len() < metric_label_series_max`, so `0` admits no digest and
    /// folds every one into `__other__`. Use a large value for a high cap.
    ///
    /// Default: `1000`.
    #[serde(default = "default_metric_label_series_max")]
    pub metric_label_series_max: usize,
}

impl Default for DbAnalysisConfig {
    fn default() -> Self {
        Self {
            query_stats: default_query_stats_enabled(),
            log_failed_sql: false,
            slow_query_threshold: default_slow_query_threshold(),
            auto_explain: false,
            auto_explain_target: default_auto_explain_target(),
            digest_store_max_entries: default_digest_max_entries(),
            metric_label_series_max: default_metric_label_series_max(),
        }
    }
}

fn default_metric_label_series_max() -> usize {
    1000
}

fn default_query_stats_enabled() -> bool {
    true
}

/// KV store configuration (`[kv]`).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KvConfig {
    /// Maximum memory in bytes for the KV store. Supports suffixes:
    /// plain number (bytes), or human-readable like `"256MB"`.
    ///
    /// Default: `"256MB"`.
    #[serde(default = "default_kv_memory_limit")]
    pub memory_limit: String,

    /// Eviction policy when the memory limit is reached.
    ///
    /// Values: `"noeviction"`, `"allkeys-lru"`, `"volatile-lru"`, `"allkeys-random"`.
    /// Anything else is rejected by [`Config::validate`] at startup — an
    /// unrecognised value used to fall back to `"allkeys-lru"` silently.
    ///
    /// Default: `"allkeys-lru"`.
    #[serde(default = "default_kv_eviction_policy")]
    pub eviction_policy: String,

    /// Compression algorithm for stored values.
    ///
    /// Values: `"none"`, `"gzip"`, `"brotli"` (alias `"br"`), `"zstd"`
    /// (case-insensitive). Anything else is rejected by [`Config::validate`]
    /// at startup — an unrecognised value used to fall back to `"none"`
    /// silently.
    ///
    /// Default: `"none"` (no compression).
    #[serde(default = "default_kv_compression")]
    pub compression: String,

    /// Compression level, passed unchanged to the selected algorithm, so its
    /// range and meaning depend on `compression`: gzip 0-9, brotli quality
    /// 0-11, zstd 1-22. Lower is faster, higher compresses more.
    ///
    /// Default: `6`.
    #[serde(default = "default_kv_compression_level")]
    pub compression_level: u32,

    /// Minimum value size in bytes before compression is applied.
    ///
    /// Values smaller than this threshold are stored uncompressed.
    /// Default: `1024` (1 KB).
    #[serde(default = "default_kv_compression_min_size")]
    pub compression_min_size: usize,

    /// Master secret for per-site RESP authentication. When set, per-site
    /// passwords are derived as `HMAC-SHA256(secret, hostname)`. ePHPm injects
    /// the derived password into PHP's `$_SERVER` superglobal as
    /// `EPHPM_REDIS_PASSWORD` for each request. (It is a `$_SERVER` variable,
    /// registered through the SAPI's `register_server_variables` hook — not a
    /// process environment variable, so `$_ENV` and `getenv()` do not see it.)
    ///
    /// This secret is **required** to run the RESP listener in multi-tenant
    /// (`sites_dir`) mode: with `[kv.redis_compat] enabled = true` and
    /// `sites_dir` set but no secret, per-site AUTH cannot be derived and the
    /// listener would serve one shared global store to every tenant — so
    /// [`Config::validate`] **refuses to start** (fail closed). In this mode the
    /// per-site `AUTH` scopes every connection to one vhost; the process-global
    /// store (what native middleware reads) is reachable over RESP only via the
    /// operator path — a one-argument `AUTH <password>` matching
    /// `[kv.redis_compat] password` (#384). In single-site
    /// (no `sites_dir`) mode the shared store is the intended behavior and a
    /// secret is not required. Note that in single-site mode a set secret
    /// does **not** protect the RESP listener: it makes the listener demand
    /// `AUTH` (clients get `NOAUTH` first), but with no
    /// `[kv.redis_compat] password` any `AUTH` argument is accepted. Only
    /// `[kv.redis_compat] password` authenticates a single-site listener.
    ///
    /// The secret does **not** authenticate a single-site RESP listener —
    /// there are no per-site passwords to derive. A single-site config with
    /// `[kv.redis_compat] enabled = true`, a `[kv] secret`, and no (or an
    /// empty) `[kv.redis_compat] password` is therefore **refused at startup**:
    /// such a listener used to demand AUTH and then accept any password. Set
    /// `[kv.redis_compat] password` to protect a single-site listener.
    ///
    /// **Also seeds the per-site MySQL wire-auth secret (#471).** When set, the
    /// multi-tenant MySQL listener (`site_wire_auth.rs`) derives each vhost's
    /// `pdo_mysql` password from *this* secret rather than a per-process random
    /// one, so the per-site credentials are stable across restarts and a
    /// co-located `ephpm php --site` / `ephpm exec` process can authenticate as
    /// the site. Trade-off, stated plainly: with this set, **read access to the
    /// config file grants the ability to impersonate any tenant's database
    /// connection** (every password is `HMAC-SHA256(secret, site_key)` over a
    /// public site name). Leave it unset to keep the random-per-restart wire
    /// credentials — the CLI wire path is then unavailable (it fails closed).
    ///
    /// Default: `None`.
    #[serde(default)]
    pub secret: Option<String>,

    /// Redis-compatible RESP protocol listener.
    #[serde(default)]
    pub redis_compat: KvRedisCompatConfig,

    /// Warm-restart snapshots (`[kv.snapshot]`).
    #[serde(default)]
    pub snapshot: KvSnapshotConfig,
}

impl Default for KvConfig {
    fn default() -> Self {
        Self {
            memory_limit: default_kv_memory_limit(),
            eviction_policy: default_kv_eviction_policy(),
            compression: default_kv_compression(),
            compression_level: default_kv_compression_level(),
            compression_min_size: default_kv_compression_min_size(),
            secret: None,
            redis_compat: KvRedisCompatConfig::default(),
            snapshot: KvSnapshotConfig::default(),
        }
    }
}

/// Warm-restart snapshots of the KV store (`[kv.snapshot]`).
///
/// A snapshot is an encrypted copy of every live key (default store and
/// every per-site store) written at graceful shutdown and loaded at the next
/// start, so a restarted node serves warm instead of cold. It is a **cache
/// warm-up, not durability**: nothing is written between snapshots, and a
/// snapshot that cannot be verified is ignored (the node starts cold).
///
/// Every snapshot is sealed with a key derived from `[kv] secret`
/// (HKDF-SHA256; the secret itself is never written). There is no
/// unencrypted mode: a snapshot holds every tenant's keys and sessions, so
/// `mode != "off"` without `[kv] secret` is a startup error.
#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct KvSnapshotConfig {
    /// `"off"` (default) or `"local"` (a file under `path`). Anything else is
    /// rejected by [`Config::validate`] at startup.
    #[serde(default = "default_kv_snapshot_mode")]
    pub mode: String,

    /// Directory the snapshot file lives in. **Required** for `mode =
    /// "local"`; created at startup if missing. The file is
    /// `<path>/<identity>.kvsnap`, written beside it as a temporary file and
    /// renamed into place, so a reader only ever sees a complete snapshot.
    #[serde(default)]
    pub path: Option<String>,

    /// Name of this instance's snapshot (the file stem). Defaults to
    /// `[cluster] node_id` when that is set, otherwise the host name — stable
    /// for a VM, a systemd unit, or a Kubernetes StatefulSet pod. A
    /// Deployment pod has a random host name, so set this explicitly (every
    /// replica may share one identity; the last writer's snapshot wins).
    #[serde(default)]
    pub identity: Option<String>,

    /// Write a snapshot during graceful shutdown (after request draining).
    ///
    /// Default: `true`.
    #[serde(default = "default_true")]
    pub on_shutdown: bool,

    /// Load the snapshot at startup, before the listeners open.
    ///
    /// Default: `true`.
    #[serde(default = "default_true")]
    pub load_on_start: bool,

    /// Also write a snapshot periodically while running, e.g. `"15m"`. `"0"`
    /// (default) disables periodic snapshots. A periodic snapshot is what
    /// survives a crash or `SIGKILL`, at the cost of a CPU and disk burst
    /// each time. Format: an integer with `ms`, `s`, `m`, `h` or `d`.
    #[serde(default = "default_kv_snapshot_interval")]
    pub interval: String,

    /// Give up loading after this long and start with whatever was restored
    /// so far. Format as `interval`.
    ///
    /// Default: `"30s"`.
    #[serde(default = "default_kv_snapshot_load_timeout")]
    pub load_timeout: String,

    /// Largest snapshot to write or load. A write that would exceed it is
    /// abandoned (the previous snapshot is kept); a file over it is not
    /// loaded. Bytes, or `KB` / `MB` / `GB` (1024-based).
    ///
    /// Default: `"1GB"`.
    #[serde(default = "default_kv_snapshot_max_size")]
    pub max_size: String,

    /// `mode = "object"`: where the snapshot object lives, as
    /// `s3://<bucket>[/<prefix>]`. The object key is
    /// `<prefix>/<identity>.kvsnap`. **Required** in object mode. Credentials
    /// come from the standard `AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY`
    /// (and optional `AWS_SESSION_TOKEN`) environment variables, never from
    /// this file; startup fails when they are unset.
    #[serde(default)]
    pub url: Option<String>,

    /// `mode = "object"`: the S3-compatible endpoint origin, e.g.
    /// `https://<account>.r2.cloudflarestorage.com`, `http://minio:9000`,
    /// `https://storage.googleapis.com`. Default: AWS S3 for `region`
    /// (`https://s3.<region>.amazonaws.com`).
    #[serde(default)]
    pub endpoint: Option<String>,

    /// `mode = "object"`: the SigV4 signing region. `"auto"` for Cloudflare
    /// R2; MinIO accepts anything.
    ///
    /// Default: `"us-east-1"`.
    #[serde(default = "default_kv_snapshot_region")]
    pub region: String,

    /// `mode = "object"`: path-style addressing (`endpoint/bucket/key`)
    /// rather than virtual-hosted (`bucket.endpoint/key`). Default: `true`
    /// when `endpoint` is set (MinIO, R2 and GCS all accept it), `false`
    /// for AWS S3.
    #[serde(default)]
    pub path_style: Option<bool>,

    /// Clustered nodes only (`[cluster] enabled = true`): on graceful
    /// shutdown, push the large KV values this node holds to the nodes
    /// that take over their replica slots; on startup, pull this node's
    /// share of large values from its peers before serving. Independent of
    /// `mode` — a cluster node warms from its peers with no file or bucket
    /// at all. Small values need nothing: the gossip tier re-sends them.
    /// Bounded by `load_timeout` on startup. Has no effect on a
    /// non-clustered node.
    ///
    /// Default: `true`.
    #[serde(default = "default_true")]
    pub peer_handoff: bool,
}

impl Default for KvSnapshotConfig {
    fn default() -> Self {
        Self {
            mode: default_kv_snapshot_mode(),
            path: None,
            identity: None,
            on_shutdown: true,
            load_on_start: true,
            interval: default_kv_snapshot_interval(),
            load_timeout: default_kv_snapshot_load_timeout(),
            max_size: default_kv_snapshot_max_size(),
            url: None,
            endpoint: None,
            region: default_kv_snapshot_region(),
            path_style: None,
            peer_handoff: true,
        }
    }
}

impl KvSnapshotConfig {
    /// Whether snapshots are on at all (`mode != "off"`).
    #[must_use]
    pub fn enabled(&self) -> bool {
        self.mode != "off"
    }

    /// Whether the snapshot lives in object storage (`mode = "object"`).
    #[must_use]
    pub fn is_object(&self) -> bool {
        self.mode == "object"
    }

    /// Path-style addressing as configured, or the default for the
    /// endpoint (`true` with a custom endpoint, `false` for AWS S3).
    #[must_use]
    pub fn effective_path_style(&self) -> bool {
        self.path_style.unwrap_or(self.endpoint.is_some())
    }

    /// The periodic interval, or `None` when disabled.
    ///
    /// # Errors
    ///
    /// An unparsable `interval`.
    pub fn interval(&self) -> Result<Option<std::time::Duration>, ConfigError> {
        let d = parse_duration_knob("[kv.snapshot] interval", &self.interval)?;
        Ok((!d.is_zero()).then_some(d))
    }

    /// The load deadline.
    ///
    /// # Errors
    ///
    /// An unparsable `load_timeout`.
    pub fn load_timeout(&self) -> Result<std::time::Duration, ConfigError> {
        parse_duration_knob("[kv.snapshot] load_timeout", &self.load_timeout)
    }

    /// `max_size` in bytes.
    ///
    /// # Errors
    ///
    /// An unparsable `max_size`.
    pub fn max_size_bytes(&self) -> Result<u64, ConfigError> {
        parse_size_knob("[kv.snapshot] max_size", &self.max_size)
    }
}

/// Parse a duration knob: an integer followed by `ms`, `s`, `m`, `h` or
/// `d`; a bare `0` means zero.
fn parse_duration_knob(knob: &str, value: &str) -> Result<std::time::Duration, ConfigError> {
    let s = value.trim();
    let bad = || {
        ConfigError::Validation(format!(
            "{knob} must be an integer with a unit (ms, s, m, h, d) such as \"30s\", or \"0\", got {value:?}"
        ))
    };
    if s == "0" {
        return Ok(std::time::Duration::ZERO);
    }
    let split = s.find(|c: char| !c.is_ascii_digit()).ok_or_else(bad)?;
    let (num, unit) = s.split_at(split);
    let n: u64 = num.parse().map_err(|_| bad())?;
    let mult_ms: u64 = match unit {
        "ms" => 1,
        "s" => 1_000,
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        _ => return Err(bad()),
    };
    n.checked_mul(mult_ms).map(std::time::Duration::from_millis).ok_or_else(bad)
}

/// Parse a byte-size knob: bytes, or a number with `KB` / `MB` / `GB`
/// (case-insensitive, 1024-based).
fn parse_size_knob(knob: &str, value: &str) -> Result<u64, ConfigError> {
    let s = value.trim();
    let bad = || {
        ConfigError::Validation(format!(
            "{knob} must be a byte count or a number with KB, MB or GB such as \"1GB\", got {value:?}"
        ))
    };
    let split = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let n: u64 = num.parse().map_err(|_| bad())?;
    let mult: u64 = match unit.trim().to_ascii_uppercase().as_str() {
        "" | "B" => 1,
        "KB" | "K" => 1 << 10,
        "MB" | "M" => 1 << 20,
        "GB" | "G" => 1 << 30,
        _ => return Err(bad()),
    };
    n.checked_mul(mult).ok_or_else(bad)
}

/// Resolve a cron memory-limit knob (`[cron] memory_max` / `[[cron.jobs]]
/// memory_max`) to a concrete byte ceiling.
///
/// * `raw = None` ⇒ `fallback` (the derived default).
/// * `raw = Some("0" | "unlimited" | "none" | "-1")` ⇒ `None` (no ceiling — an
///   explicit operator opt-out).
/// * `raw = Some("512M")` ⇒ `Some(bytes)`, parsed like [`parse_size_knob`].
///
/// # Errors
///
/// [`ConfigError::Validation`] naming `knob` when `raw` is neither an opt-out
/// keyword nor a valid byte quantity.
pub fn parse_cron_memory_limit(
    knob: &str,
    raw: Option<&str>,
    fallback: Option<u64>,
) -> Result<Option<u64>, ConfigError> {
    let Some(value) = raw else { return Ok(fallback) };
    let t = value.trim();
    if matches!(t.to_ascii_lowercase().as_str(), "0" | "unlimited" | "none" | "-1") {
        return Ok(None);
    }
    parse_size_knob(knob, t).map(Some)
}

/// Resolve a cron CPU-limit knob (`[cron] cpu_max` / `[[cron.jobs]] cpu_max`)
/// to a concrete core ceiling.
///
/// * `raw = None` ⇒ `fallback` (the derived default).
/// * `raw = Some(0.0)` ⇒ `None` (no ceiling — an explicit opt-out).
/// * `raw = Some(positive)` ⇒ `Some(cores)`.
///
/// # Errors
///
/// [`ConfigError::Validation`] naming `knob` when `raw` is negative or not
/// finite.
pub fn parse_cron_cpu_limit(
    knob: &str,
    raw: Option<f64>,
    fallback: Option<f64>,
) -> Result<Option<f64>, ConfigError> {
    let Some(cores) = raw else { return Ok(fallback) };
    if !cores.is_finite() || cores < 0.0 {
        return Err(ConfigError::Validation(format!(
            "{knob} must be a non-negative number of CPU cores (0 = no limit), got {cores}"
        )));
    }
    Ok(if cores == 0.0 { None } else { Some(cores) })
}

/// The CPU ePHPm has available to itself, in cores: its own cgroup `cpu.max`
/// quota when running under one, else host parallelism. Always returns a
/// positive value (host parallelism is the universal fallback).
#[must_use]
pub fn detect_cpu_available() -> f64 {
    #[allow(clippy::cast_precision_loss)]
    read_cgroup_cpu_quota().unwrap_or_else(|| {
        std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get) as f64
    })
}

/// The default cron memory ceiling: ≈ 33 % of the memory budget ePHPm detects
/// for itself. `None` when no budget could be detected (e.g. macOS), in which
/// case a binary cron child gets no `RLIMIT_AS` and a PHP cron child falls back
/// to the configured `[php] memory_limit` as its ceiling.
///
/// This is the single-job view used by [`Config::validate`] only (to check the
/// knob parses). The scheduler derives its *runtime* default from
/// [`default_cron_memory_bytes_per_slot`] so the aggregate of all concurrent
/// jobs stays within one node's budget.
#[must_use]
pub fn default_cron_memory_bytes() -> Option<u64> {
    detect_memory_budget().0.map(|budget| budget / 3)
}

/// The default cron memory ceiling when `[cron] memory_max` is unset, aware of
/// `[cron] max_concurrent`: the detected memory budget divided by the number of
/// concurrent slots, so that all `max_concurrent` jobs running at once stay
/// within one node's budget rather than each getting ≈ 33 % (which, at the
/// default `max_concurrent = 4`, would let cron commit ≈ 132 % of the budget).
/// Hardening F5/M6.
///
/// `None` when no budget could be detected (same fallback as
/// [`default_cron_memory_bytes`]). Floored to a positive byte count so a large
/// `max_concurrent` still yields a usable ceiling. The ceiling bounds only
/// ZendMM allocations for a PHP child (and `RLIMIT_AS` for a binary child), not
/// the whole process image.
#[must_use]
pub fn default_cron_memory_bytes_per_slot(max_concurrent: u32) -> Option<u64> {
    let slots = u64::from(max_concurrent.max(1));
    detect_memory_budget().0.map(|budget| (budget / slots).max(1))
}

/// The default cron CPU ceiling in cores: half the CPU ePHPm detects for
/// itself, floored at `1.0`. Always `Some` (CPU detection always succeeds).
#[must_use]
pub fn default_cron_cpu_cores() -> Option<f64> {
    Some((detect_cpu_available() * 0.5).max(1.0))
}

fn default_true() -> bool {
    true
}

/// The default `[php] env_allowlist` as an owned `Vec` (see
/// [`DEFAULT_ENV_ALLOWLIST`]).
fn default_env_allowlist() -> Vec<String> {
    DEFAULT_ENV_ALLOWLIST.iter().map(|s| (*s).to_string()).collect()
}

fn default_kv_snapshot_mode() -> String {
    "off".to_string()
}

fn default_kv_snapshot_interval() -> String {
    "0".to_string()
}

fn default_kv_snapshot_load_timeout() -> String {
    "30s".to_string()
}

fn default_kv_snapshot_max_size() -> String {
    "1GB".to_string()
}

fn default_kv_snapshot_region() -> String {
    "us-east-1".to_string()
}

/// Every accepted `[kv.snapshot] mode` value.
const KV_SNAPSHOT_MODES: [&str; 3] = ["off", "local", "object"];

impl KvConfig {
    /// Why a single-site RESP listener must refuse to start, if it must.
    ///
    /// Returns `Some(reason)` when the RESP listener is enabled on a
    /// single-site server (`multi_tenant == false`) with a `[kv] secret`
    /// present (any value, blank included — the operator asked for
    /// protection) but no non-empty `[kv.redis_compat] password`. In that
    /// state nothing could authenticate a client: the secret only derives
    /// per-site passwords, which need `[server] sites_dir`. Shared by
    /// [`Config::validate`] and the server's own startup guard so the two
    /// can never disagree.
    #[must_use]
    pub fn single_site_resp_secret_without_password(&self, multi_tenant: bool) -> Option<String> {
        let password_set = self.redis_compat.password.as_deref().is_some_and(|p| !p.is_empty());
        if multi_tenant || !self.redis_compat.enabled || self.secret.is_none() || password_set {
            return None;
        }
        Some(
            "[kv.redis_compat] enabled = true with [kv] secret set but no \
             [kv.redis_compat] password on a single-site server (no [server] \
             sites_dir): [kv] secret only derives per-site RESP passwords for \
             multi-tenant vhosting, so it cannot authenticate clients here — \
             the listener would demand AUTH with no credential to check it \
             against. Set [kv.redis_compat] password to protect the listener, \
             or remove [kv] secret to run it without authentication (keep \
             [kv.redis_compat] listen on loopback if you do)."
                .to_string(),
        )
    }

    /// Whether a usable `[kv] secret` is configured.
    ///
    /// A secret that is absent, empty, or whitespace-only cannot derive
    /// per-site RESP AUTH passwords (`HMAC-SHA256(secret, hostname)`), so it is
    /// treated as unset. This is the fail-closed signal used to decide whether
    /// a multi-tenant RESP listener may start — see [`Config::validate`].
    #[must_use]
    pub fn secret_is_set(&self) -> bool {
        self.secret.as_deref().is_some_and(|s| !s.trim().is_empty())
    }
}

/// RESP protocol listener configuration (`[kv.redis_compat]`).
///
/// **Security note for virtual hosting:** whether the RESP endpoint is
/// per-tenant scoped depends entirely on `[kv] secret`.
///
/// - **`secret` set, in multi-tenant mode** (`[server] sites_dir` set, which
///   is what wires the `MultiTenantStore`): a client must send
///   `AUTH <hostname> <HMAC-SHA256(secret, hostname)>`, and the connection is
///   then bound to that hostname's own `Store` for its lifetime. That is real
///   per-tenant isolation — separate stores, not a key-prefix convention — and
///   it is the same store the site's `ephpm_kv_*` SAPI calls use. The
///   **process-global** store (what native middleware reads) is reachable only
///   through the operator path: a one-argument `AUTH <password>` matching
///   `[kv.redis_compat] password` (#384). A tenant never holds that password, so
///   no per-site credential can reach the global store; with no `password` set
///   there is no RESP path to it at all.
/// - **`secret` unset:** there is no per-tenant scoping. Every connection
///   dispatches against the process-wide default store, so any client that can
///   reach the listener sees every key, including other tenants'. The optional
///   `password` below gates access but does not scope it. In multi-tenant
///   deployments, either set `[kv] secret` or leave `enabled = false` and let
///   PHP use the `ephpm_kv_*` SAPI functions, which are namespaced per vhost
///   regardless of this listener.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KvRedisCompatConfig {
    /// Enable the RESP protocol listener. When `false`, the KV store is
    /// only accessible via the `ephpm_kv_*` PHP functions (recommended
    /// for multi-tenant deployments).
    ///
    /// Default: `false`.
    #[serde(default)]
    pub enabled: bool,

    /// TCP listen address for the RESP listener.
    ///
    /// Default: `"127.0.0.1:6379"`.
    #[serde(default = "default_kv_listen")]
    pub listen: String,

    /// Planned: not yet implemented. Unix socket path for the RESP listener
    /// (faster than TCP for local connections). Currently parsed but not acted upon.
    #[serde(default)]
    pub socket: Option<String>,

    /// Optional password for RESP AUTH. Its meaning depends on the deployment:
    ///
    /// - **Single-site** (no `[server] sites_dir`): the classic Redis
    ///   `requirepass` — clients must send `AUTH <password>` before any command.
    /// - **Multi-tenant** (`[server] sites_dir` + `[kv] secret`): the
    ///   **operator** credential (#384). Per-site clients authenticate with
    ///   `AUTH <hostname> <HMAC-SHA256(secret, hostname)>` and are scoped to that
    ///   vhost's store; a **one-argument** `AUTH <password>` that matches *this*
    ///   value instead binds the connection to the **process-global** KV store —
    ///   the keyspace native middleware reads and writes
    ///   (`ephpm_middleware::host`), which per-site AUTH cannot reach. This is
    ///   the only RESP path to the global store in multi-tenant mode; leave it
    ///   unset to offer no global path at all. A tenant never holds this password
    ///   (it is injected with only its own per-site HMAC), so no tenant
    ///   credential can reach the global store. **Security:** knowing this
    ///   password is an operator-level capability on par with `[kv] secret` —
    ///   anyone who can read the config can use it.
    ///
    /// Default: `None` (no authentication; in multi-tenant mode, no global path).
    #[serde(default)]
    pub password: Option<String>,

    /// Maximum concurrent RESP connections. Excess clients are refused
    /// with `ERR max number of clients reached` (like Redis `maxclients`).
    /// `0` = unlimited.
    ///
    /// Default: `1000`.
    #[serde(default = "default_kv_max_connections")]
    pub max_connections: usize,

    /// Maximum RESP input buffer per connection, in bytes (like Redis'
    /// `client-query-buffer-limit`). This memory is per connection and is
    /// NOT counted against `[kv] memory_limit`.
    ///
    /// Default: `1048576` (1 MiB).
    #[serde(default = "default_kv_max_input_buffer")]
    pub max_input_buffer: usize,

    /// Idle timeout in seconds for RESP connections; silent connections
    /// are closed and their buffers freed. `0` = no timeout.
    ///
    /// Default: `300`.
    #[serde(default = "default_kv_idle_timeout_secs")]
    pub idle_timeout_secs: u64,
}

fn default_kv_max_connections() -> usize {
    1000
}

fn default_kv_max_input_buffer() -> usize {
    1024 * 1024
}

fn default_kv_idle_timeout_secs() -> u64 {
    300
}

impl Default for KvRedisCompatConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            listen: default_kv_listen(),
            socket: None,
            password: None,
            max_connections: default_kv_max_connections(),
            max_input_buffer: default_kv_max_input_buffer(),
            idle_timeout_secs: default_kv_idle_timeout_secs(),
        }
    }
}

/// Request-execution model (`[php] mode`).
///
/// An enum, not a free-form string: a typo is a **startup error naming the
/// key** (serde rejects the value), never a silent fallback to the default —
/// the same strictness every other mode-selecting knob has.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PhpMode {
    /// **Default.** php-fpm-shaped execution: each HTTP request runs a full
    /// `php_request_startup`/`shutdown` cycle on ePHPm's own fixed pool of
    /// dedicated OS threads (`crates/ephpm-server/src/fpm_pool.rs`), so
    /// framework state never leaks across requests. The pool size — resolved
    /// by [`PhpConfig::effective_concurrency`] — IS the concurrency cap: a
    /// full dispatch queue applies backpressure → 504 via the request
    /// timeout; a draining/empty pool → 503. Bounded by construction:
    /// concurrency, memory, and thread count are all capped, and
    /// `overload = "shed"` always has a queue to reject from. Owning the
    /// threads is also what makes `crash_containment` (Unix) and clean
    /// load-shedding possible.
    PerRequest,

    /// Persistent worker mode (Octane/RoadRunner model): a fixed pool of OS
    /// threads each boot the framework **once** via `[php.worker] script`,
    /// then loop over requests without re-bootstrapping. 5-20x throughput for
    /// heavy frameworks. Requires `[php.worker] script`; the worker-only
    /// knobs live in [`WorkerConfig`] (`[php.worker]`).
    Worker,
}

impl PhpMode {
    /// The config-file spelling of this mode (for startup logging).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PerRequest => "per_request",
            Self::Worker => "worker",
        }
    }
}

/// What a PHP-bound request does when there is no execution slot for it
/// (`[php] overload`).
///
/// Overload has to end *somewhere*. Before this knob existed the only two
/// endings were "wait until a slot frees up" and "the client gives up" — an
/// overloaded ePHPm returned no error status of any kind, just 200s and client
/// timeouts (issue #301, measured under open-loop flood at 1.5-3x capacity).
/// [`Self::Shed`] adds the third, honest ending: an immediate `503` with
/// `Retry-After`, cheap enough to answer at any arrival rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverloadPolicy {
    /// **Default.** Queue and wait for an execution slot. Historical behaviour,
    /// unchanged: the bounded dispatch queue (`[php] queue_depth`) applies
    /// backpressure and requests line up, with the outer `[server.timeouts]
    /// request` deadline as the only bound.
    Wait,

    /// Reject with `503 Service Unavailable` + `Retry-After` once a request has
    /// waited `[php] shed_after_ms` for an execution slot, instead of waiting
    /// further. Turns overload into fast, countable errors rather than client
    /// timeouts — the load-shedding behaviour a proxy or load balancer expects
    /// to see from a saturated backend. Per-request mode only: worker mode
    /// ignores it (startup WARNs) and keeps waiting.
    Shed,
}

/// Dispatch-admission policy for the queues in front of PHP execution
/// (`[php] admission`).
///
/// Applies to both bounded queues ePHPm owns in front of PHP: the per-request
/// thread pool (`mode = "per_request"`) and the persistent worker pool
/// (`mode = "worker"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdmissionPolicy {
    /// **Default.** Strict arrival-order admission through a FIFO-fair
    /// semaphore (issue #442). Bounded waiting: the longest-waiting request is
    /// always admitted first, which removed the multi-lap starvation tail
    /// (worker-mode P99 280 ms → 58 ms at unchanged throughput — see
    /// `docs/architecture/worker-dispatch-fairness.md`).
    Fifo,

    /// The pre-#443 racing admission: wait in the bounded dispatch channel's
    /// own `send().await`, whose try/listen/retry loop lets a fresh dispatcher
    /// steal a just-freed slot ahead of parked waiters and re-queues a
    /// raced-out waiter at the back. Work-conserving (a freed slot is always
    /// taken instantly) but unfair: under saturation an unlucky request is
    /// lapped by the entire waiter queue every time it loses the race.
    /// Operator escape hatch for workloads where raw slot-refill latency is
    /// worth the tail.
    Barge,
}

impl AdmissionPolicy {
    /// The config-file spelling of this policy (for startup logging).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fifo => "fifo",
            Self::Barge => "barge",
        }
    }
}

/// PHP runtime configuration.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PhpConfig {
    /// Maximum PHP script execution time, in seconds (`0` = unlimited).
    ///
    /// Natively enforced on Linux ZTS builds whose libphp was compiled with
    /// per-thread execution timers (`--enable-zend-max-execution-timers`, the
    /// default for the shipped Linux SDK). ePHPm writes this value into the
    /// generated php.ini and PHP arms its own **per-thread POSIX timer**
    /// (`timer_create` + `SIGRTMIN`, delivered only to the owning PHP
    /// execution thread, never an unrelated one). The limit is **wall-clock**
    /// (CLOCK_BOOTTIME, so `sleep()` counts), **catchable**, and overridable at
    /// runtime with `set_time_limit()`. Exceeding it raises the standard PHP
    /// fatal ("Maximum execution time exceeded"), runs registered shutdown
    /// functions, and flushes buffered output — an ordinary HTTP 500, not a
    /// hard worker kill.
    ///
    /// `[server.timeouts] request` remains the OUTER hard ceiling, enforced at
    /// the HTTP layer: it still fires (504) for a request wedged in a C
    /// extension or syscall that never returns to the VM to observe the timer.
    /// Keep `max_execution_time` below the request timeout, or the outer
    /// deadline preempts it (startup warns when it does not).
    ///
    /// On builds without per-thread timers (macOS, Windows — ZTS but its SDK
    /// lacks `ZEND_MAX_EXECUTION_TIMERS` — or a Linux SDK built without the
    /// flag) PHP's only native mechanism is the process-wide
    /// setitimer/SIGPROF timer, which is unsafe on tokio worker threads and
    /// stays disabled — there this value is not natively enforced and the
    /// request-layer deadline is the only ceiling (startup warns).
    ///
    /// Default: `30`.
    #[serde(default = "default_max_execution_time")]
    pub max_execution_time: u32,

    /// Per-request PHP `memory_limit` (e.g. `"256M"`), honoured in every mode.
    ///
    /// When set it is the limit each request starts with, in `ephpm serve` as
    /// well as `ephpm dev`: an explicit value wins over the serve-mode
    /// derivation (see [`Self::php_memory_limit`], which is the same setting
    /// under its older name and wins if both are set). Unset: serve mode
    /// derives a per-request limit from the memory budget (see
    /// [`derive_tuning`]); dev mode uses `128M`.
    ///
    /// Before v0.13.1 an explicit `memory_limit` was silently replaced by the
    /// derived value in serve mode on any host with a detectable memory
    /// budget (Linux and Windows), so it only ever took effect in dev mode.
    ///
    /// Scripts can still lower it at runtime and raise it back up to
    /// [`Self::memory_limit_max`]; a raise above that ceiling is refused.
    ///
    /// Default: `None` (derived in serve, `128M` in dev).
    #[serde(default)]
    pub memory_limit: Option<String>,

    /// Ceiling on a runtime raise of `memory_limit` (e.g. `"512M"`), or `"-1"`
    /// for no ceiling.
    ///
    /// A script (`ini_set('memory_limit', …)`) may lower its own limit and
    /// raise it again up to this value. A raise above it, including `-1`
    /// (unlimited), is refused: `ini_set()` returns `false`, the value stays
    /// as it was, and ePHPm logs the refusal. The ceiling also bounds the
    /// per-request INI channel ePHPm uses for per-site settings. Values set
    /// at startup (the generated php.ini, `[php] ini_file`,
    /// `[php] ini_overrides`) are the operator's and are not bounded, but a
    /// startup `memory_limit` above an explicit ceiling is a startup error.
    ///
    /// This is what keeps PHP's hard memory limit
    /// (`memory_hard_limit_percent`, derived from `memory_limit`) meaningful in
    /// a multi-tenant server: without it a tenant script could
    /// `ini_set('memory_limit', '-1')` and allocate without bound.
    ///
    /// Accepts PHP's quantity syntax: an integer with an optional `K`, `M` or
    /// `G` suffix, or `-1`. Not applied by `ephpm php` (the CLI runs the
    /// operator's own script, like `php-cli`). PHP 8.5's own
    /// `max_memory_limit` directive is independent: it clamps a raise (with a
    /// warning) instead of refusing it, and is unset (`-1`) by default.
    ///
    /// Default: `None` — the ceiling is the `memory_limit` PHP started with
    /// (explicit, derived, or from `ini_overrides`/`ini_file`), so scripts can
    /// lower it but never raise it above what the operator configured. Set a
    /// larger value to give applications headroom (WordPress raises admin
    /// requests to `256M`, for example).
    ///
    /// Env override: `EPHPM_PHP__MEMORY_LIMIT_MAX`.
    #[serde(default)]
    pub memory_limit_max: Option<String>,

    /// Override OPcache timestamp validation (`opcache.validate_timestamps`).
    ///
    /// When PHP has OPcache loaded, `validate_timestamps` controls whether the
    /// engine `stat()`s each cached script on (re)use to detect edits. ePHPm
    /// picks a mode-appropriate default when this knob is left unset:
    ///
    /// - `ephpm serve` (production): **`false`** — trust the cache. Code changes
    ///   go live via `ephpm deploy` / `ephpm cache reset`, which invalidate
    ///   OPcache through the RESP listener (deploys-are-events). This avoids a
    ///   `stat()` per cached file every `revalidate_freq` seconds and yields a
    ///   deterministic "code changes only on a deploy" contract.
    /// - `ephpm dev` (bare `ephpm` / `ephpm dev`): **`true`** — instant
    ///   edit-refresh so the dev loop stays tight. Never overridden by the
    ///   serve-mode default.
    ///
    /// Set explicitly to force a value in *either* mode: `true` re-enables
    /// stat-on-use under `serve` (e.g. a bind-mounted docroot that changes
    /// without a deploy), `false` freezes the cache under `dev`.
    ///
    /// **Serve mode + `false` requires an invalidation lever.** If the RESP
    /// listener is disabled (`[kv.redis_compat] enabled = false`) there is no
    /// way for `ephpm deploy` / `ephpm cache reset` to reach the running
    /// server, so cached code can never be refreshed without a restart. Startup
    /// logs a WARN in that case.
    ///
    /// Only takes effect when OPcache is actually loaded (it is in the release
    /// build). With no OPcache extension, the directive is inert.
    ///
    /// Default: `None` (mode-appropriate: off under `serve`, on under `dev`).
    #[serde(default)]
    pub opcache_validate_timestamps: Option<bool>,

    /// Override OPcache revalidation frequency in seconds
    /// (`opcache.revalidate_freq`).
    ///
    /// Only meaningful when timestamp validation is on (see
    /// `opcache_validate_timestamps`). Bounds how often the engine re-`stat()`s
    /// a given cached script: at most once per this many seconds. PHP's own
    /// default is `2`. Raising it (e.g. `60`) cuts `stat()` traffic on
    /// container/overlay/network filesystems at the cost of picking up edits
    /// more slowly.
    ///
    /// Ignored when validation is off (nothing is re-stat'd).
    ///
    /// Default: `None` (PHP's built-in default of `2` applies).
    #[serde(default)]
    pub opcache_revalidate_freq: Option<u32>,

    /// Override `opcache.memory_consumption` (MB of shared opcode cache).
    ///
    /// When unset, ePHPm **auto-derives** this from the detected memory budget
    /// (container cgroup limit or Windows job-object limit, else total physical
    /// RAM — `MemTotal` / `GlobalMemoryStatusEx`): ~18% of memory, clamped
    /// to `[64, 512]` MB on Unix and `[64, 256]` MB on Windows, where the
    /// segment is pagefile-backed and commit-charged in full at startup (see
    /// [`opcache_shm_ceiling_mb`]). Set explicitly to pin the SHM size
    /// regardless of the detected budget — an explicit value is honoured on
    /// every platform, though on Windows one above the ceiling also warns at
    /// startup ([`AutoTune::shm_warning`]). Only takes effect in serve mode
    /// (dev keeps PHP's default of 128 MB unless you set this).
    ///
    /// Default: `None` (auto-derived in serve, PHP default in dev).
    #[serde(default)]
    pub opcache_memory_consumption: Option<u32>,

    /// Override `opcache.interned_strings_buffer` (MB for interned strings).
    ///
    /// When unset, ePHPm auto-derives it to scale with the opcache SHM size:
    /// ~1 MB per 16 MB of `opcache.memory_consumption`, clamped to `[8, 64]`
    /// MB. Set explicitly to pin it. Serve mode only (dev keeps the PHP
    /// default).
    ///
    /// Default: `None` (auto-derived in serve, PHP default in dev).
    #[serde(default)]
    pub opcache_interned_strings_buffer: Option<u32>,

    /// Override `opcache.jit_buffer_size` (MB reserved for the JIT).
    ///
    /// When unset, ePHPm auto-derives a buffer size (~1/64 of the memory
    /// budget, clamped `[32, 64]` MB) and emits it in serve mode. This sizes
    /// the buffer only — whether the JIT *uses* it is governed by
    /// [`Self::opcache_jit`] (shaped default: `disable` in every mode, on
    /// every platform). When the JIT is on and no size was derived (dev
    /// mode), the same derivation is forced so an enabled JIT is never
    /// silently bufferless. An explicit `0` is respected but makes the JIT
    /// inert — startup warns.
    ///
    /// Default: `None` (auto-derived buffer in serve; JIT state is governed
    /// by [`Self::opcache_jit`]).
    #[serde(default)]
    pub opcache_jit_buffer_size: Option<u32>,

    /// OPcache JIT mode (`opcache.jit`): `"tracing"`, `"function"`, or
    /// `"disable"`.
    ///
    /// When set explicitly it wins in **every** mode (dev, serve, worker,
    /// multi-tenant) and is written into the generated php.ini as
    /// `opcache.jit=<value>`; a non-`disable` value also guarantees a
    /// non-zero `opcache.jit_buffer_size` (the autotune-derived size, see
    /// [`Self::opcache_jit_buffer_size`]).
    ///
    /// When **absent**, ePHPm picks a shaped default:
    ///
    /// - **Single-site `ephpm serve`** (no `[server] sites_dir`, `[php] mode`
    ///   not `"worker"`): **`disable`** — PHP's tracing JIT dereferences a
    ///   freed `op_array` when it compiles a **side trace** in a *later*
    ///   request than the one that compiled the parent trace, and kills the
    ///   process: `0xC0000005` on Windows, `SIGSEGV` on Unix, with no PHP
    ///   error and nothing in the ePHPm log. This is an upstream php-src
    ///   defect, not an ePHPm one — it reproduces on **stock `php -S`** with
    ///   no ePHPm involved, on Windows *and* Linux. Tracked at php-src PR
    ///   <https://github.com/php/php-src/pull/21710> (open); introduced by
    ///   php-src PR 21368, first released in PHP 8.4.24 / 8.5.5. Was
    ///   Windows-only in #372 and extended to every platform once the Linux
    ///   reproduction landed; revisit when the fix ships and the pinned SDK is
    ///   bumped past it. See [`JitReason::TracingJitBug`] for the mechanism
    ///   and the measured request counts.
    /// - **Multi-tenant serve** (`[server] sites_dir` set): **`disable`** —
    ///   per-vhost deploys invalidate OPcache via `opcache_invalidate`, and
    ///   invalidation **never reclaims JIT buffer** (measured: `buffer_free`
    ///   is untouched; only a full `opcache_reset` reclaims, and that is
    ///   disabled by the multi-tenant hardening preset). Deploy churn would
    ///   silently fill the buffer until the JIT stops compiling with no
    ///   error. Set the knob explicitly to accept that cost.
    /// - **Worker mode** (`[php] mode = "worker"`): **`disable`** — the JIT
    ///   has not been positively verified against the persistent-worker
    ///   request lifecycle (one long-lived PHP request per worker). Opt in
    ///   explicitly if your workload benefits.
    /// - **Dev mode**: **`disable`** via PHP's own defaults (no
    ///   `opcache.jit` line is emitted).
    ///
    /// Escape hatch: a suspected JIT miscompile is turned off with
    /// `opcache_jit = "disable"` — no other change required. Watch the
    /// `ephpm_opcache_jit_buffer_free_bytes` gauge for buffer exhaustion.
    /// `"function"` is the middle setting for anyone who still wants a JIT: it
    /// compiles whole hot functions and never builds traces, so it cannot hit
    /// the side-trace defect above (verified clean on Windows over 150
    /// requests and on Linux over 300 where `"tracing"` dies at 2–3).
    ///
    /// Env override: `EPHPM_PHP__OPCACHE_JIT`.
    ///
    /// Default: `None` (shaped: `disable` in every mode — see above for the
    /// per-mode reason).
    #[serde(default)]
    pub opcache_jit: Option<JitMode>,

    /// Override `opcache.max_accelerated_files` (cap on cached script slots).
    ///
    /// When unset, ePHPm uses a generous **fixed** default of `20000` in serve
    /// mode. This is deliberately NOT derived from memory: the right value is
    /// shaped by how many `.php` files the *application* has, not by the
    /// machine size. 20000 comfortably covers large frameworks (Laravel /
    /// WordPress + plugins) while PHP rounds it up to the next prime internally.
    ///
    /// Default: `None` (fixed 20000 in serve, PHP default in dev).
    #[serde(default)]
    pub opcache_max_accelerated_files: Option<u32>,

    /// Override the derived per-request `memory_limit` (e.g. `"192M"`).
    ///
    /// The same setting as [`Self::memory_limit`] (kept for existing
    /// configs); when both are set this one wins. Either one takes precedence
    /// over the auto-derived value, in every mode. When neither is set, ePHPm
    /// derives a per-request limit in serve mode from `(memory_budget −
    /// opcache_shm − ~64 MB overhead) / concurrency`, clamped to `[128 MB,
    /// 1024 MB]` (and to an explicit [`Self::memory_limit_max`]); with no
    /// detectable memory budget it uses `128M`. Dev mode uses `128M`.
    ///
    /// Default: `None` (auto-derived in serve, `128M` in dev).
    #[serde(default)]
    pub php_memory_limit: Option<String>,

    /// Override `realpath_cache_size` (e.g. `"16M"`).
    ///
    /// When unset, serve mode uses `16M` (up from PHP's stingy `256K`) to cut
    /// `realpath()`/`stat()` traffic on deep framework autoload trees; dev mode
    /// keeps the PHP default so freshly-created files resolve immediately. Set
    /// explicitly to pin it in either mode.
    ///
    /// Default: `None` (`16M` in serve, PHP default in dev).
    #[serde(default)]
    pub realpath_cache_size: Option<String>,

    /// Override `realpath_cache_ttl` in seconds.
    ///
    /// When unset, serve mode uses `600` (vs PHP's `120`) so realpath entries
    /// live longer between deploys; dev mode keeps the PHP default. Set
    /// explicitly to pin it.
    ///
    /// Default: `None` (`600` in serve, PHP default in dev).
    #[serde(default)]
    pub realpath_cache_ttl: Option<u32>,

    /// Override `zend.assertions`.
    ///
    /// When unset, serve mode uses `-1` (assertions compiled out — zero
    /// runtime cost, the production-recommended value) and dev mode uses `1`
    /// (assertions active). Set explicitly (`-1`, `0`, or `1`) to pin it.
    ///
    /// Default: `None` (`-1` in serve, `1` in dev).
    #[serde(default)]
    pub zend_assertions: Option<i8>,

    /// Optional path to a custom php.ini file.
    ///
    /// When set, ePHPm reads this file for PHP configuration before applying
    /// `ini_overrides`. This allows reusing an existing php.ini from your
    /// PHP installation or custom configuration.
    ///
    /// The file's contents are inlined into the php.ini ePHPm generates at
    /// startup, which is the php.ini PHP loads — PHP does not search its own
    /// default php.ini locations when the server runs.
    ///
    /// Default: `None` (no custom ini file).
    #[serde(default)]
    pub ini_file: Option<PathBuf>,

    /// INI directive overrides as `[key, value]` pairs.
    ///
    /// Applied after `ini_file` is loaded (if specified), so these take
    /// precedence over `ini_file` settings.
    ///
    /// ePHPm seeds mode-dependent error defaults *before* these lines
    /// (`display_errors=Off`, `display_startup_errors=Off`, `log_errors=On`
    /// under `ephpm serve`; display on under `ephpm dev`), so an entry here
    /// such as `[["display_errors", "On"]]` overrides them.
    #[serde(default)]
    pub ini_overrides: Vec<[String; 2]>,

    /// Shared PHP extensions to load at startup.
    ///
    /// Each entry is either a bare extension name (`"redis"`, `"imagick"`)
    /// or an absolute/relative path to a shared object. Bare names are
    /// emitted as `extension=<name>` so PHP's own `extension_dir` search
    /// resolves them; paths are emitted as `extension=<path>` verbatim
    /// (double-quoted, with `\`, `"` and `$` escaped, so PHP reads the path
    /// back literally). The lines are written into the generated php.ini
    /// *before* `ini_file` and `ini_overrides`, so those can still tune the
    /// extension's own ini settings.
    ///
    /// **Zend extensions** (Xdebug, OPcache-style libraries that export
    /// `zend_extension_entry` and `extension_version_info`) are detected by
    /// inspecting the shared object
    /// and emitted as `zend_extension=` instead of `extension=`; a relative
    /// path is made absolute against the working directory, because PHP
    /// resolves a relative `zend_extension` against `extension_dir`. A bare
    /// name is inspected only when `extension_dir` is known (an
    /// `ini_overrides` entry, else the compiled-in default); otherwise it is
    /// emitted as `extension=`.
    ///
    /// The extension binary must match the embedded PHP's ABI: same PHP
    /// minor version, ZTS thread-safety mode (every ePHPm platform is ZTS,
    /// Windows included — #326), and — on Linux — glibc (the release binary
    /// is glibc-dynamic). PHP verifies this at startup and rejects a
    /// mismatch with a clear "Unable to load dynamic library" error instead
    /// of crashing (verified: an NTS build fails with `undefined symbol:
    /// compiler_globals`). Note that Debian/Sury `php8.5-<ext>` packages
    /// are NTS-only (no `-zts` variants exist as of 2026-07), so on Linux a
    /// shared extension must currently be compiled for ZTS — e.g. `phpize`
    /// against a ZTS PHP of the same minor, or `gcc -shared` against the
    /// matching php-sdk headers. macOS (ZTS `.dylib`) works the same way;
    /// on Windows only the shared-engine build (`cargo xtask release --target
    /// windows --variant shared`, `php8ts.dll` beside `ephpm.exe`) can load a
    /// `.dll` at all — a ZTS x64 build for the same PHP minor and VS toolset as
    /// windows.php.net; a bare name resolves to `ext\php_<name>.dll` beside the
    /// executable. The default static Windows build cannot load extension DLLs
    /// and refuses a non-empty `extensions` at startup (loading one while a
    /// `php8ts.dll` is reachable would crash the process).
    ///
    /// Empty entries fail validation (`validate()`): PHP would silently
    /// ignore a bare `extension=` line, which would make the knob a silent
    /// no-op.
    ///
    /// Default: empty (only the ~45 statically linked extensions).
    #[serde(default)]
    pub extensions: Vec<String>,

    /// Request-execution model. See [`PhpMode`].
    ///
    /// - `"per_request"` (**default**) — php-fpm-shaped: each HTTP request
    ///   runs a full `php_request_startup`/`shutdown` cycle on ePHPm's
    ///   dedicated PHP thread pool, so framework state never leaks across
    ///   requests.
    /// - `"worker"` — persistent worker mode (Octane/RoadRunner model): a
    ///   fixed pool of OS threads each boot the framework **once** via
    ///   `[php.worker] script`, then loop over requests without
    ///   re-bootstrapping. 5-20x throughput for heavy frameworks.
    ///
    /// Whole-server switch (not per-path). Worker-only knobs live in the
    /// `[php.worker]` subsection ([`WorkerConfig`]). An unrecognised value is
    /// a **startup error naming the key** (serde enum), never a silent
    /// fallback.
    ///
    /// Env override: `EPHPM_PHP__MODE=worker`.
    ///
    /// Default: `"per_request"`.
    #[serde(default = "default_php_mode")]
    pub mode: PhpMode,

    /// Maximum number of PHP requests executing concurrently — the size of
    /// the execution pool in **both** modes: the dedicated per-request PHP
    /// thread pool (`mode = "per_request"`) or the persistent worker pool
    /// (`mode = "worker"`).
    ///
    /// Named for what it bounds, not how: it is deliberately not `threads`
    /// (an implementation detail) and not `max_children` (php-fpm's `pm.*`
    /// semantics — dynamic process management — do not apply here).
    ///
    /// The pool is separate from tokio's blocking pool by construction, so
    /// capping PHP execution never caps static-file serving or other
    /// blocking work — slow PHP scripts cannot starve static responses.
    ///
    /// `0` (**default**) derives the value at startup: from the cgroup CPU
    /// quota when running under one (`cpu.max` on cgroup v2,
    /// `cpu.cfs_quota_us`/`cpu.cfs_period_us` on v1; Linux only), otherwise
    /// from host parallelism — clamped to `[2, 32]` on **both** paths. The
    /// floor is 2, never 1: a 1-thread pool deadlocks a PHP loopback
    /// subrequest (a script that HTTP-requests its own server holds the only
    /// thread while waiting for a response that needs that thread — issue
    /// #461), and `--cpus 1` is a common container shape. An explicit value
    /// is used as-is, including `1` — set it only if nothing on the box
    /// performs loopback subrequests. Startup logs the effective value and
    /// its source at INFO.
    ///
    /// Env override: `EPHPM_PHP__CONCURRENCY=8`.
    ///
    /// Default: `0` (derived).
    #[serde(default)]
    pub concurrency: usize,

    /// Dispatch-queue depth in front of the execution pool (both modes).
    ///
    /// When the queue is full, admission applies backpressure
    /// (`overload = "wait"`, the default) or answers `503` + `Retry-After`
    /// (`overload = "shed"`, per-request mode only — ignored in worker mode),
    /// still bounded by the request timeout (504).
    ///
    /// Named `queue_depth` rather than `backlog` on purpose: `backlog`
    /// collides with the TCP listen backlog an operator may be tuning at the
    /// same time.
    ///
    /// `0` derives the depth from the effective concurrency (one queued job
    /// per execution slot).
    ///
    /// Env override: `EPHPM_PHP__QUEUE_DEPTH=64`.
    ///
    /// Default: `0` (= effective concurrency).
    #[serde(default)]
    pub queue_depth: usize,

    /// **EXPERIMENTAL.** Contain a PHP C-stack overflow instead of letting it
    /// abort the whole process (`mode = "per_request"` only).
    ///
    /// A deep object-graph free (`zend_object_std_dtor` ↔
    /// `zend_objects_store_del` C recursion) overflows the executing thread's
    /// stack and the resulting `SIGSEGV` kills the **entire** server — every
    /// other tenant with it. With this on, that specific fault class is caught
    /// at the signal handler, the offending request is answered `500`, and the
    /// thread that ran it is retired and replaced.
    ///
    /// **Only stack-overflow faults are contained.** Heap corruption and wild
    /// writes produce the same `SIGSEGV` but may already have damaged another
    /// thread's or a shared allocator's memory, so they are deliberately **not**
    /// caught — the process still dies with the usual fatal-signal diagnostic.
    /// The two are told apart by the faulting address.
    ///
    /// Costs, so it is off by default: each contained crash abandons the
    /// poisoned thread's Zend context, and once any crash has been contained the
    /// process **skips** PHP module shutdown at exit (walking an abandoned TSRM
    /// entry is a certain `SIGABRT`). The abandoned contexts leak, but the leak
    /// plateaus — measured on a 4-thread pool, RSS rose ~90 MiB over the first
    /// ~1000 contained crashes and then stopped growing.
    ///
    /// Requires `mode = "per_request"`: containment is only safe when ePHPm
    /// owns the executing thread and can genuinely retire it. Worker mode's
    /// persistent threads hold a booted framework whose state cannot be
    /// abandoned mid-flight, so setting this in worker mode logs a WARN at
    /// startup and changes nothing.
    ///
    /// Env override: `EPHPM_PHP__CRASH_CONTAINMENT=true`.
    ///
    /// Default: `false`.
    #[serde(default = "default_crash_containment")]
    pub crash_containment: bool,

    /// What to do with a PHP-bound request that cannot get an execution slot.
    /// See [`OverloadPolicy`].
    ///
    /// - `"wait"` (**default**) — queue and wait. Historical behaviour.
    /// - `"shed"` — answer `503` + `Retry-After` after `shed_after_ms` of
    ///   waiting.
    ///
    /// **Unset is not the same as `"wait"`**: an unset value takes the preview
    /// preset (`"shed"`) under `[server] preview = true`, and `"wait"`
    /// otherwise — resolved by [`Config::effective_overload`], the same
    /// explicit-wins rule `[server.limits]` uses. Startup logs which one is in
    /// force. What `"shed"` bounds is the dispatch queue (`queue_depth`,
    /// default = effective concurrency): full queue → shed.
    ///
    /// **Per-request mode only.** In worker mode (`mode = "worker"`) `"shed"`
    /// is ignored — startup logs a WARN — and the worker pool keeps waiting
    /// in its own queue, answering `504` on a starved queue.
    ///
    /// Env override: `EPHPM_PHP__OVERLOAD=shed`.
    ///
    /// Default: unset (`"wait"`, or `"shed"` under `[server] preview`).
    #[serde(default)]
    pub overload: Option<OverloadPolicy>,

    /// How long, in milliseconds, a request may wait for a PHP execution slot
    /// before `overload = "shed"` answers `503`. Ignored when the policy is
    /// `"wait"`.
    ///
    /// `0` (the default) means "do not wait at all": take a slot if one is
    /// immediately available, otherwise shed. That is the natural reading of
    /// #301's ask — the `queue_depth` queue is *already* the buffer, so a full
    /// queue means saturated. Raise it to buy a grace window that absorbs
    /// bursts before shedding.
    ///
    /// Env override: `EPHPM_PHP__SHED_AFTER_MS=250`.
    ///
    /// Default: `0` (shed as soon as there is no free slot).
    #[serde(default = "default_shed_after_ms")]
    pub shed_after_ms: u64,

    /// Dispatch-admission policy for the bounded queues in front of PHP
    /// execution — the per-request thread pool (`mode = "per_request"`) and
    /// the persistent worker pool (`mode = "worker"`). See
    /// [`AdmissionPolicy`].
    ///
    /// - `"fifo"` (**default**) — strict arrival-order admission via a
    ///   FIFO-fair semaphore. Removes the multi-lap starvation tail (#442) at
    ///   unchanged throughput; the shipped behaviour since PR #443.
    /// - `"barge"` — the pre-#443 racing admission (wait in the bounded
    ///   channel's `send().await`, where fresh dispatchers can steal freed
    ///   slots ahead of parked waiters). Operator escape hatch.
    ///
    /// An unknown value is a startup error.
    ///
    /// Env override: `EPHPM_PHP__ADMISSION=barge`.
    ///
    /// Default: `"fifo"`.
    #[serde(default = "default_admission")]
    pub admission: AdmissionPolicy,

    /// Default **per-site** PHP concurrency *ceiling* in multi-tenant mode — the
    /// most in-flight pool requests any one virtual host may hold at once
    /// (red-team finding **F-DoS-1**). The safety lever: without it one tenant
    /// can park every pool thread with slow requests (`sleep()`, a slow upstream)
    /// and starve every other tenant.
    ///
    /// Enforced by a per-site admission gate in front of the execution pool
    /// (`crates/ephpm-server/src/site_admission.rs`), **per-request mode, multi-
    /// tenant only**: a single-site deployment and a request to an unmatched host
    /// bypass it. The cap is *work-conserving* — a site may borrow idle capacity
    /// and exceed this value when nothing else is running, and is held back to it
    /// only when the box is saturated, so a lone busy site still uses the whole
    /// box while a contended one converges to its ceiling.
    ///
    /// `0` (**default**) derives the ceiling by dividing the pool equally among
    /// the configured vhosts — `ceil(effective_concurrency / known_sites)`,
    /// floored at `2` and capped at the pool. Equal division (rather than a flat
    /// fraction) keeps the *sum* of default ceilings near the pool size, so a
    /// tenant controlling several vhosts cannot default its way to the whole box;
    /// for one or two vhosts it is half the pool. A non-zero value is used as-is,
    /// clamped to the pool size. A per-site `[limits] max_concurrency` in the
    /// site-overrides file overrides this for that one vhost (raise it for a VIP,
    /// tighten it for a cheap/untrusted tenant).
    ///
    /// Keep it `>= 2` where PHP loopback subrequests are used (a script that
    /// HTTP-requests its own server), for the same reason the pool floors its
    /// thread count at 2 (issue #461).
    ///
    /// Env override: `EPHPM_PHP__PER_SITE_MAX_CONCURRENCY=8`.
    ///
    /// Default: `0` (derived = pool size split evenly across the vhosts, floored
    /// at 2).
    #[serde(default)]
    pub per_site_max_concurrency: usize,

    /// Default **per-site** PHP concurrency *reservation* in multi-tenant mode —
    /// idle execution slots other tenants may **not** borrow, held available for
    /// a site (**F-DoS-1**).
    ///
    /// **What it does and does not guarantee (honest):** a site's within-ceiling
    /// requests are always admitted, and this additionally stops *other* tenants
    /// from *borrowing* into the last `reserved` idle slots, so those slots stay
    /// free for this site's requests to land on promptly rather than queue behind
    /// borrowed work. It does **not** guarantee a thread when the sum of all
    /// sites' ceilings already exceeds the pool — two tenants filling their
    /// within-ceiling shares can saturate the box with no borrowing, and this
    /// admission-time gate never blocks a within-ceiling request. A strict
    /// per-site thread guarantee needs pool-side priority (per-site queues +
    /// weighted dispatch), which is planned, not implemented. Clamped to the
    /// site's `max_concurrency`.
    ///
    /// The default (`0`) reserves nothing. Setting it **globally** reserves slots
    /// for *every* tenant, which is rarely wanted and oversubscribes a busy box;
    /// the normal use is a per-site `[limits] reserved_concurrency` override on a
    /// specific VIP vhost, leaving this `0`.
    ///
    /// Env override: `EPHPM_PHP__PER_SITE_RESERVED=2`.
    ///
    /// Default: `0`.
    #[serde(default)]
    pub per_site_reserved: usize,

    /// Whether to scrub the process environment before PHP starts
    /// (multi-tenant breakout audit finding **F1**).
    ///
    /// A PHP request reads the *process* environment through `getenv()`,
    /// `$_ENV` and `phpinfo()`. In a multi-tenant deployment that environment
    /// holds the operator's secrets — `[kv] secret` / `[cluster] secret` (as
    /// `EPHPM_KV__SECRET` / `EPHPM_CLUSTER__SECRET`), `AWS_*` credentials, API
    /// tokens — so any tenant's PHP could read them and, with `[kv] secret`,
    /// derive every other tenant's database/KV password. When this is `true`
    /// (the default) ePHPm clears every variable not on [`Self::env_allowlist`]
    /// (and not on the small internal keep-set ePHPm itself needs,
    /// [`env_scrub_reserved`]) once, on the single-threaded startup path,
    /// *before* `php_embed_init()` and before any PHP pool thread exists — so
    /// `getenv()`, `$_ENV` and `phpinfo()` are clean at the source. Secrets
    /// ePHPm consumes from the environment are already cached (figment read the
    /// `EPHPM_*` config at load; `AWS_*` are cached just before the scrub), so
    /// the scrub never breaks the server.
    ///
    /// Scrubbing **cannot** be disabled under `[server] sites_dir` (multi-tenant
    /// vhosting): `Config::validate` refuses to start, because disabling it
    /// reopens F1 for every tenant. In a single-site deployment it may be set to
    /// `false` as an opt-out for an app that reads its own secrets from
    /// `getenv()`; prefer widening [`Self::env_allowlist`] to naming the exact
    /// variables that app needs.
    ///
    /// Env override: `EPHPM_PHP__SCRUB_ENVIRONMENT=false`.
    ///
    /// Default: `true`.
    #[serde(default = "default_true")]
    pub scrub_environment: bool,

    /// Environment variable names a tenant's PHP is permitted to see after the
    /// scrub (multi-tenant breakout audit finding **F1**; see
    /// [`Self::scrub_environment`]).
    ///
    /// Each entry is an exact, case-sensitive variable name, or — when it ends
    /// in `*` — a prefix glob (`LC_*` matches `LC_ALL`, `LC_TIME`, ...). The
    /// default is the four safe families [`DEFAULT_ENV_ALLOWLIST`]: `PATH`,
    /// `TZ`, `LANG` and `LC_*`. Widen it to the exact variables an app legitimately
    /// reads from `getenv()` / `$_ENV`; never add a secret here. A small internal
    /// keep-set that ePHPm needs to keep running ([`env_scrub_reserved`]) is
    /// preserved regardless and need not be listed.
    ///
    /// Ignored when [`Self::scrub_environment`] is `false`.
    ///
    /// Env override: `EPHPM_PHP__ENV_ALLOWLIST` is not expressible (a list), so
    /// set this in the TOML config.
    ///
    /// Default: [`DEFAULT_ENV_ALLOWLIST`].
    #[serde(default = "default_env_allowlist")]
    pub env_allowlist: Vec<String>,

    /// Worker-mode configuration (`[php.worker]`). See [`WorkerConfig`].
    ///
    /// Only meaningful when `mode = "worker"` — the subsection is structurally
    /// scoped so per-request deployments never see (or set) worker-only knobs.
    #[serde(default)]
    pub worker: WorkerConfig,
}

/// Worker-mode configuration (`[php.worker]`).
///
/// Every knob here applies only when `[php] mode = "worker"`; the shared
/// scheduling knobs (`concurrency`, `queue_depth`, `admission`, `overload`,
/// `shed_after_ms`) stay on `[php]` because they bound both modes.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerConfig {
    /// Worker entrypoint script, relative to `document_root`.
    ///
    /// The script is a loop that calls `\Ephpm\Worker\take_request()` /
    /// `\Ephpm\Worker\send_response()`. Real framework adapters (Octane,
    /// PSR-15) ship this; `examples/worker/worker.php` is the reference.
    ///
    /// **Required** when `mode = "worker"` — config load hard-errors if it is
    /// absent or does not resolve to a file under `document_root`.
    ///
    /// Env override: `EPHPM_PHP__WORKER__SCRIPT=worker.php`.
    ///
    /// Default: `None`.
    #[serde(default)]
    pub script: Option<PathBuf>,

    /// Recycle a worker after it has handled this many requests. The worker's
    /// `take_request()` returns null on the next call, the framework loop
    /// exits, and the pool respawns a fresh worker with a clean boot —
    /// reclaiming any slow memory growth in the framework's own state
    /// (php-fpm `pm.max_requests` semantics).
    ///
    /// `0` disables recycling (never recycle on request count).
    ///
    /// Default: `10000`. A pure leak guard — for a leak-free framework loop,
    /// recycling adds overhead (framework reboot) without any benefit. Raised
    /// from `500` (2026-07-09 roadmap): at 2,000 rps the old default recycled
    /// every ~0.25 s. Each recycle is logged at debug (worker id, requests
    /// served, uptime) so its frequency is visible.
    #[serde(default = "default_worker_max_requests")]
    pub max_requests: u64,

    /// Seconds a worker gets to boot the framework and reach its first
    /// `take_request()`. A worker still booting when this window expires is
    /// logged as an error and counted in `ephpm_worker_boot_timeouts_total`.
    /// The thread is NOT killed — a PHP thread cannot be terminated safely —
    /// and it still becomes ready if the boot eventually completes. A worker
    /// whose boot *fails* (the script exits before its first `take_request()`)
    /// is counted as a boot failure and respawned with exponential backoff,
    /// independent of this timeout.
    ///
    /// Default: `30`.
    #[serde(default = "default_worker_boot_timeout")]
    pub boot_timeout: u64,

    /// Populate native PHP superglobals (`$_GET`/`$_COOKIE`/`$_SERVER`) per
    /// request in worker mode. `$_POST`/`$_FILES` are not populated: PHP's
    /// form/multipart parser runs only at request startup, which a worker
    /// iteration never goes through, so adapters parse `Envelope::rawBody()`.
    ///
    /// Off by default: Octane/PSR-15 adapters build their own request object
    /// from the `Envelope` and never touch superglobals. Turn this on for the
    /// WordPress adapter, which assumes real superglobals.
    ///
    /// (Per-request mode always builds superglobals natively.)
    ///
    /// Default: `false`.
    #[serde(default)]
    pub populate_superglobals: bool,

    /// Request-body size (bytes) at or above which the body is *streamed* into
    /// the worker in fixed-size chunks instead of buffered whole (Phase 3).
    /// Requests with a `Content-Length` at or above this — or with no
    /// `Content-Length` (chunked) — flow through `Envelope::bodyStream()`
    /// without ePHPm holding the whole body in memory,
    /// keeping worker RSS flat for multi-GB uploads.
    ///
    /// Smaller requests stay on the buffered Phase-1 path (one copy each way),
    /// which is cheaper for the common small-body case. Over HTTP/1.1 and
    /// HTTP/2 a request with no body at all (a GET with neither
    /// `Content-Length` nor `Transfer-Encoding`) is buffered, as an empty
    /// body. HTTP/3 request bodies carry no length hint, so there a request
    /// without `Content-Length` follows the unknown-length (streaming) rule.
    ///
    /// (The per-request path always buffers the body today.)
    ///
    /// Default: `1048576` (1 MiB).
    #[serde(default = "default_worker_stream_threshold")]
    pub stream_threshold: u64,

    /// Cap on concurrent **Xdebug step-debugging requests** in worker mode
    /// (the "debug lane"). `0` disables the lane.
    ///
    /// In worker mode a worker's whole life is one PHP request, so Xdebug —
    /// which opens its debug session at request startup and closes it at
    /// request shutdown — cannot debug individual HTTP requests on a warm
    /// worker. When the xdebug extension is loaded with `xdebug.mode`
    /// including `debug`, a request that Xdebug would start a session for
    /// (an `XDEBUG_TRIGGER` / `XDEBUG_SESSION` query parameter, cookie or
    /// urlencoded POST field matching `xdebug.trigger_value` if set, or
    /// `XDEBUG_SESSION_START`) is instead run on a *fresh* worker thread
    /// whose request startup sees that request: the framework boots inside
    /// the debug session, the one request is served, and the thread retires —
    /// ending the session cleanly. Untriggered requests keep using the warm
    /// pool. Each debugged request pays one framework boot.
    ///
    /// The cap is separate from `[php] concurrency`. A triggered request
    /// beyond it **waits** for a slot (bounded by `[server.timeouts]
    /// request`; at most `16 × debug_workers` may wait, further ones get a
    /// 503). A request that is abandoned (504 or client disconnect)
    /// releases its slot at once; its thread stays paused in the debugger
    /// until the IDE resumes it. At most `2 × debug_workers` debug threads
    /// may be alive; past that a triggered request gets a 503.
    ///
    /// Inert unless Xdebug is loaded with step debugging on (the decision is
    /// logged at startup). Linux only today — see the Xdebug guide.
    ///
    /// Default: `1`.
    #[serde(default = "default_worker_debug_workers")]
    pub debug_workers: usize,
}

impl Default for WorkerConfig {
    fn default() -> Self {
        Self {
            script: None,
            max_requests: default_worker_max_requests(),
            boot_timeout: default_worker_boot_timeout(),
            populate_superglobals: false,
            stream_threshold: default_worker_stream_threshold(),
            debug_workers: default_worker_debug_workers(),
        }
    }
}

impl WorkerConfig {
    /// Whether any `[php.worker]` knob differs from its default.
    ///
    /// Startup uses this to log, once at INFO, that a configured
    /// `[php.worker]` section is not in force under `mode = "per_request"`.
    /// The structural scoping already makes the knobs impossible to mistake
    /// for per-request knobs, but an operator who set them still deserves one
    /// line saying they are inert (the no-silent-no-op rule).
    #[must_use]
    pub fn is_customized(&self) -> bool {
        self.script.is_some()
            || self.max_requests != default_worker_max_requests()
            || self.boot_timeout != default_worker_boot_timeout()
            || self.populate_superglobals
            || self.stream_threshold != default_worker_stream_threshold()
            || self.debug_workers != default_worker_debug_workers()
    }
}

/// Discover the `*.toml` fragments of a `conf.d` directory sitting next to the
/// main config file (`<config-dir>/conf.d`), returned sorted by file name.
///
/// Returns an empty vector — never an error — when the config path has no
/// parent, or when the `conf.d` directory does not exist: an absent `conf.d`
/// is a no-op, not a misconfiguration. A `conf.d` that *is* present but cannot
/// be read (permissions, not-a-directory) is a real problem the operator must
/// see, so it surfaces as a [`ConfigError::Load`] rather than being silently
/// skipped.
///
/// Only regular `*.toml` files are included; subdirectories and dotfiles
/// (names starting with `.`) are skipped. Ordering is lexical by file name, so
/// operators can sequence fragments with `10-`, `20-` prefixes the way nginx
/// and apache `conf.d` directories work.
fn conf_d_fragments(path: &Path) -> Result<Vec<PathBuf>, ConfigError> {
    let Some(parent) = path.parent() else {
        return Ok(Vec::new());
    };
    let conf_d = parent.join("conf.d");
    let entries = match std::fs::read_dir(&conf_d) {
        Ok(entries) => entries,
        // Absent directory is the common case and must be a clean no-op.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(ConfigError::Load(Box::new(figment::Error::from(format!(
                "failed to read config includes directory {}: {e}",
                conf_d.display()
            )))));
        }
    };

    let mut fragments = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| {
            ConfigError::Load(Box::new(figment::Error::from(format!(
                "failed to read config includes directory {}: {e}",
                conf_d.display()
            ))))
        })?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        // Skip dotfiles (editor backups, `.`/`..`-style hidden files) and
        // anything that is not a `*.toml` fragment.
        let is_toml =
            Path::new(name).extension().is_some_and(|ext| ext.eq_ignore_ascii_case("toml"));
        if name.starts_with('.') || !is_toml {
            continue;
        }
        // Skip anything that is not a regular file (notably subdirectories).
        match entry.file_type() {
            Ok(ft) if ft.is_dir() => continue,
            Ok(_) => {}
            // A fragment whose type cannot be stat'd is suspicious enough to
            // report rather than quietly drop.
            Err(e) => {
                return Err(ConfigError::Load(Box::new(figment::Error::from(format!(
                    "failed to inspect config include {}: {e}",
                    entry.path().display()
                )))));
            }
        }
        fragments.push(entry.path());
    }
    // Lexical order by the full path is lexical order by file name here, since
    // every fragment shares the same `conf.d` parent.
    fragments.sort();
    Ok(fragments)
}

impl Config {
    /// Load configuration from a TOML file with environment variable overrides.
    ///
    /// Precedence (highest to lowest):
    /// 1. Environment variables prefixed with `EPHPM_`, with `__` (double
    ///    underscore) separating nesting levels (e.g. `EPHPM_SERVER__LISTEN`
    ///    for `[server] listen`). A single-underscore name such as
    ///    `EPHPM_SERVER_LISTEN` maps to no key and is ignored — startup warns
    ///    about it, see [`unmapped_env_vars`].
    /// 2. `conf.d/*.toml` fragments sitting next to the config file, applied in
    ///    lexical file-name order (so `20-*.toml` overrides `10-*.toml`), each
    ///    overriding the base file. See [`conf_d_fragments`]. An absent `conf.d`
    ///    directory is a no-op.
    /// 3. TOML config file
    /// 4. Built-in defaults
    ///
    /// A variable that uses a single underscore at a section boundary
    /// (`EPHPM_SERVER_LISTEN`, `EPHPM_PHP_MODE`) does not reach any section:
    /// it becomes the unknown top-level key `server_listen`, which the
    /// deliberately lenient root ([`Config`]) ignores without a warning.
    ///
    /// # Errors
    ///
    /// Returns `ConfigError::Load` if the TOML file cannot be parsed, or if any
    /// `conf.d` fragment cannot be read or parsed (unlike the base file, a
    /// discovered fragment is never optional).
    pub fn load(path: &PathBuf) -> Result<Self, ConfigError> {
        // Reading the `EPHPM_*` environment is a read of process-global state.
        // Under `cfg(test)` that read is serialised against the tests that
        // override those variables — see `crate::test_env` for the full story.
        // Compiled out entirely in real builds.
        #[cfg(test)]
        let _env_guard = test_env::read_guard();

        let mut figment = Figment::new().merge(Toml::file(path));
        // Fold a `conf.d` directory sitting next to the main config file into the
        // chain between the base file and the environment, nginx/apache style: a
        // large config can be split into `conf.d/10-foo.toml`, `20-bar.toml`
        // fragments that each `.merge` (override, last-wins) over the base. The
        // fragments are applied in lexical file-name order, so numeric prefixes
        // give operators explicit ordering. Env stays highest and unchanged.
        //
        // `file_exact`, not `file`: the base file above is optional (lenient
        // `Toml::file` yields nothing for a path that is not a readable file),
        // but every fragment here was just enumerated from the directory, so one
        // that cannot be read or parsed is a real problem and must surface as a
        // `ConfigError`, never silently contribute nothing.
        for fragment in conf_d_fragments(path)? {
            figment = figment.merge(Toml::file_exact(fragment));
        }
        let mut config: Self =
            figment.merge(Env::prefixed("EPHPM_").split("__")).extract().map_err(Box::new)?;
        config.source_path = Some(path.clone());
        Ok(config)
    }

    /// Make `[server] document_root` and `[server] sites_dir` absolute by
    /// joining a relative value onto `cwd` — the working directory the server
    /// was started from, which is what every other relative path in the
    /// config (`[db.sqlite] path`, TLS files, ...) is already resolved against
    /// by the OS.
    ///
    /// These two are different because the paths built from them are handed
    /// to PHP, which resolves a relative script path against its OWN
    /// per-thread working directory (PHP moves it to each executed script's
    /// directory), not the directory ePHPm was started from. A relative
    /// `document_root = "app"` (or `"./app"`) therefore made every PHP request
    /// 500 with "Failed opening required 'app/index.php'". Absolute roots also keep
    /// `open_basedir`, `$_SERVER['DOCUMENT_ROOT']`/`SCRIPT_FILENAME` and the
    /// worker-script containment check unambiguous.
    ///
    /// Lexical only: `.` components are dropped, nothing is canonicalized, so a
    /// root that does not exist yet still resolves (and fails later, where it
    /// always did). Call after CLI overrides are applied.
    pub fn resolve_relative_roots(&mut self, cwd: &std::path::Path) {
        fn absolutize(path: &std::path::Path, cwd: &std::path::Path) -> PathBuf {
            if path.is_absolute() {
                return path.to_path_buf();
            }
            let mut out = cwd.to_path_buf();
            for component in path.components() {
                if component != std::path::Component::CurDir {
                    out.push(component);
                }
            }
            out
        }
        self.server.document_root = absolutize(&self.server.document_root, cwd);
        if let Some(sites_dir) = &self.server.sites_dir {
            self.server.sites_dir = Some(absolutize(sites_dir, cwd));
        }
    }

    /// Load configuration with defaults only (no file).
    ///
    /// # Errors
    ///
    /// Returns `ConfigError::Load` if environment variables contain invalid values.
    pub fn default_config() -> Result<Self, ConfigError> {
        // See the note in `load` — same process-global read, same guard.
        #[cfg(test)]
        let _env_guard = test_env::read_guard();

        let config = Figment::new()
            .merge(Env::prefixed("EPHPM_").split("__"))
            .extract()
            .map_err(Box::new)?;
        Ok(config)
    }

    /// Resolve `[php] overload` against the `[server] preview` preset.
    ///
    /// An explicit value always wins — including an explicit `"wait"` under
    /// preview, which is how an operator opts *out* of the preset. An unset
    /// value is [`OverloadPolicy::Shed`] under `[server] preview = true` and
    /// [`OverloadPolicy::Wait`] otherwise: a preview box is exactly the place
    /// where a fast, honest `503` beats a request that quietly eats the node
    /// for the client's whole timeout.
    ///
    /// Cross-section on purpose (`[php]` knob, `[server]` preset), which is why
    /// it lives here and not on [`PhpConfig`] — there is one resolution and one
    /// place to find it, mirroring [`ServerConfig::effective_limits`].
    #[must_use]
    pub fn effective_overload(&self) -> OverloadPolicy {
        self.php.overload.unwrap_or(if self.server.preview {
            OverloadPolicy::Shed
        } else {
            OverloadPolicy::Wait
        })
    }

    /// Whether [`Self::effective_overload`] came from the preview preset
    /// rather than from an operator-set value. Startup logging uses it to name
    /// the source, so the preset is never silent.
    #[must_use]
    pub fn overload_from_preview_preset(&self) -> bool {
        self.server.preview && self.php.overload.is_none()
    }

    /// Validate cross-field invariants that serde cannot express.
    ///
    /// Called after CLI overrides are applied (so `document_root` is final)
    /// and before the runtime starts, so misconfiguration fails fast with a
    /// clear message rather than a confusing runtime error.
    ///
    /// (`[php] mode` itself needs no check here: it is an enum, so an unknown
    /// value is already a load-time serde error naming the key.)
    ///
    /// Worker-mode rules (see `worker-mode-design.md` §4.3):
    /// - `mode = "worker"` requires a `[php.worker] script` that resolves to a
    ///   file under `document_root`.
    /// - `mode = "worker"` with `sites_dir` set is a Phase-1-unsupported
    ///   combination (per-host worker pools are a later phase) — hard error.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::Validation`] if any invariant is violated.
    pub fn validate(&self) -> Result<(), ConfigError> {
        // Internal-endpoint access lists: a typo must fail startup, never
        // silently shrink or (worse) be skipped into the default.
        validate_internal_access(
            "[server.metrics]",
            &self.server.metrics.allow,
            &self.server.metrics.deny,
            self.server.metrics.token.as_deref(),
        )?;
        validate_internal_access(
            "[server.diagnostics]",
            &self.server.diagnostics.allow,
            &self.server.diagnostics.deny,
            self.server.diagnostics.token.as_deref(),
        )?;
        validate_metrics_listener(&self.server.metrics)?;

        // [server] rewrite: compile every rule now so a bad regex or a `to`
        // target that escapes the document root is a hard startup error naming
        // the rule, never a silent skip on the request path. (Per-site override
        // files carry their own `[[rewrite]]` rules and fail that one site
        // closed instead — see `ephpm-server`'s `site_overrides`.)
        rewrite::compile_rules(&self.server.rewrite).map_err(|e| {
            ConfigError::Validation(format!("[server] rewrite rule is invalid: {e}"))
        })?;

        // [php] per-site concurrency fairness (F-DoS-1). A reservation above the
        // ceiling is meaningless; reject it loudly rather than silently clamp, so
        // a mistyped VIP policy fails startup instead of quietly capping the
        // reservation. Only checkable here when both are explicit (a `0` ceiling
        // is derived from the pool at runtime, where the reservation is clamped).
        if self.php.per_site_max_concurrency > 0
            && self.php.per_site_reserved > self.php.per_site_max_concurrency
        {
            return Err(ConfigError::Validation(format!(
                "[php] per_site_reserved ({}) must not exceed per_site_max_concurrency ({}) \
                 — a reservation cannot be larger than the ceiling it sits under",
                self.php.per_site_reserved, self.php.per_site_max_concurrency
            )));
        }

        // [server.tenant_network] ebpf_policy: fail closed, never a silent
        // no-op. The runtime-capability gate (kernel too old / no BTF / missing
        // CAP_BPF) can't be decided from config alone — that is a hard startup
        // error in serve() at load time. Here we catch the statically-decidable
        // misconfigurations.
        if self.server.tenant_network.ebpf_policy {
            // (1) Platform gate — the BPF hooks are Linux-only.
            if !cfg!(target_os = "linux") {
                return Err(ConfigError::Validation(
                    "[server.tenant_network] ebpf_policy = true is Linux-only \
                     (cgroup/bind4 + connect4 BPF hooks). Remove it on this \
                     platform, or run ePHPm on Linux >= 5.10 with CONFIG_CGROUP_BPF \
                     and BTF."
                        .to_string(),
                ));
            }
            // (2) Per-vhost tagging is keyed by the canonical site key, which
            //     only exists in multi-tenant mode (sites_dir set).
            if self.server.sites_dir.is_none() {
                return Err(ConfigError::Validation(
                    "[server.tenant_network] ebpf_policy = true requires \
                     [server] sites_dir (multi-tenant mode) — there are no \
                     vhosts to isolate in single-site mode."
                        .to_string(),
                ));
            }
            // (3) Current scope: the tag is written on the fpm per-request path
            //     (run_php). Worker mode's persistent loop would need per-event
            //     tagging inside the PSR-7 envelope — deferred.
            //
            //     Today this is belt-and-suspenders: `mode = "worker"` + sites_dir
            //     is itself a hard error (per-host worker pools are a later
            //     phase — see the worker-mode rule below), and ebpf_policy
            //     requires sites_dir via (2), so worker+ebpf can't reach the
            //     runtime anyway. Kept as an explicit, feature-scoped message so
            //     that if per-host worker pools ever land, the eBPF feature still
            //     correctly declares itself fpm-only until per-event tagging is
            //     added.
            if self.php.is_worker_mode() {
                return Err(ConfigError::Validation(
                    "[server.tenant_network] ebpf_policy = true is not yet \
                     supported with [php] mode = \"worker\" (fpm mode only)."
                        .to_string(),
                ));
            }
            // (4) A malformed sidecar_port_range is a fail-closed startup error,
            //     not a silent fallback to the default. The kernel-ephemeral
            //     OVERLAP check is a /proc read done in serve() at load time.
            self.server
                .tenant_network
                .parse_range()
                .map_err(|e| ConfigError::Validation(format!("[server.tenant_network] {e}")))?;
        }

        // [server.tenant_network] unix_socket_policy — the AF_UNIX connect
        // fence (audit finding F2). The mode string is parsed fail-closed and
        // the allowlist entries are always validated. The default is the
        // context-sensitive `"auto"` (secure by default), which self-disables
        // on a node where the fence cannot run and so is valid on every
        // platform; only an operator who EXPLICITLY asked for the fence
        // (`"required"`/`"warn"`) hard-errors on an inapplicable deployment
        // (off Linux, no `sites_dir`, worker mode) — otherwise the secure
        // default would break single-tenant / dev / non-Linux / worker nodes.
        // An allowlist with the fence explicitly `"off"` is an error rather
        // than a knob that silently does nothing. Whether the running kernel
        // can host the hooks (>= 6.7, BTF, CAP_BPF) is decided in serve() at
        // load time, where `"required"` refuses startup and `"auto"`/`"warn"`
        // continue unfenced with a loud log.
        {
            let tn = &self.server.tenant_network;
            let policy = tn
                .parse_unix_socket_policy()
                .map_err(|e| ConfigError::Validation(format!("[server.tenant_network] {e}")))?;
            let explicitly_required =
                matches!(policy, UnixSocketPolicy::Required | UnixSocketPolicy::Warn);
            if explicitly_required {
                if !cfg!(target_os = "linux") {
                    return Err(ConfigError::Validation(format!(
                        "[server.tenant_network] unix_socket_policy = {:?} is Linux-only \
                         (cgroup/connect_unix + sendmsg_unix BPF hooks, Linux >= 6.7). Remove \
                         it on this platform.",
                        tn.unix_socket_policy
                    )));
                }
                if self.server.sites_dir.is_none() {
                    return Err(ConfigError::Validation(format!(
                        "[server.tenant_network] unix_socket_policy = {:?} requires [server] \
                         sites_dir (multi-tenant mode) — there are no tenant threads to fence \
                         in single-site mode.",
                        tn.unix_socket_policy
                    )));
                }
                if self.php.is_worker_mode() {
                    return Err(ConfigError::Validation(format!(
                        "[server.tenant_network] unix_socket_policy = {:?} is not supported \
                         with [php] mode = \"worker\" (per-request mode only: the per-thread \
                         tenant tag is written on the per-request path).",
                        tn.unix_socket_policy
                    )));
                }
            } else if policy == UnixSocketPolicy::Off && !tn.unix_socket_allow.is_empty() {
                return Err(ConfigError::Validation(
                    "[server.tenant_network] unix_socket_allow is set but unix_socket_policy = \
                     \"off\": the allowlist would never be enforced. Set unix_socket_policy = \
                     \"required\" (or leave it unset for the secure default), or remove the \
                     allowlist."
                        .to_string(),
                ));
            }
            tn.parse_unix_socket_allow()
                .map_err(|e| ConfigError::Validation(format!("[server.tenant_network] {e}")))?;
        }

        // [server.tenant_network] tcp_egress_policy — the TCP egress fence
        // (audit finding F-SSRF-1). Same shape as unix_socket_policy above: the
        // mode string is parsed fail-closed, the allowlist entries are always
        // validated, and the context-sensitive `"auto"` default self-disables
        // where the fence cannot run so it is valid on every platform. Only an
        // operator who EXPLICITLY asked for the fence (`"required"`/`"warn"`)
        // hard-errors on an inapplicable deployment; an allowlist with the
        // fence explicitly `"off"` is an error rather than a silent no-op.
        // Whether the running kernel/caps can host the hooks is decided in
        // serve() at load time.
        {
            let tn = &self.server.tenant_network;
            let policy = tn
                .parse_tcp_egress_policy()
                .map_err(|e| ConfigError::Validation(format!("[server.tenant_network] {e}")))?;
            let explicitly_required =
                matches!(policy, TcpEgressPolicy::Required | TcpEgressPolicy::Warn);
            if explicitly_required {
                if !cfg!(target_os = "linux") {
                    return Err(ConfigError::Validation(format!(
                        "[server.tenant_network] tcp_egress_policy = {:?} is Linux-only \
                         (cgroup/connect4+6 BPF hooks). Remove it on this platform.",
                        tn.tcp_egress_policy
                    )));
                }
                if self.server.sites_dir.is_none() {
                    return Err(ConfigError::Validation(format!(
                        "[server.tenant_network] tcp_egress_policy = {:?} requires [server] \
                         sites_dir (multi-tenant mode) — there are no tenant threads to fence \
                         in single-site mode.",
                        tn.tcp_egress_policy
                    )));
                }
                if self.php.is_worker_mode() {
                    return Err(ConfigError::Validation(format!(
                        "[server.tenant_network] tcp_egress_policy = {:?} is not supported \
                         with [php] mode = \"worker\" (per-request mode only: the per-thread \
                         tenant tag is written on the per-request path).",
                        tn.tcp_egress_policy
                    )));
                }
            } else if policy == TcpEgressPolicy::Off && !tn.tcp_egress_allow.is_empty() {
                return Err(ConfigError::Validation(
                    "[server.tenant_network] tcp_egress_allow is set but tcp_egress_policy = \
                     \"off\": the allowlist would never be enforced. Set tcp_egress_policy = \
                     \"required\" (or leave it unset for the secure default), or remove the \
                     allowlist."
                        .to_string(),
                ));
            }
            tn.parse_tcp_egress_allow()
                .map_err(|e| ConfigError::Validation(format!("[server.tenant_network] {e}")))?;
        }

        // Native WebSockets dispatch each event through the fpm per-request
        // path (a fresh entrypoint execution per event). Worker mode routes
        // every request into the persistent worker's PSR-7 envelope loop
        // instead, so the entrypoint would never run. Hard error rather than a
        // warning: ePHPm does not come up quietly without the WebSocket support
        // an operator asked for (the `[server.http3]` precedent).
        //
        // Checked BEFORE the worker-mode block below so the incompatibility is
        // what the operator is told about, rather than a downstream complaint
        // about the worker script.
        if self.server.websocket.enabled && self.php.is_worker_mode() {
            return Err(ConfigError::Validation(
                "[server.websocket] enabled = true is not supported together with \
                 [php] mode = \"worker\". WebSocket events are dispatched through \
                 the fpm per-request path; in worker mode every request is served \
                 by the persistent worker loop, so the `websocket_files` \
                 entrypoint would never execute. Use fpm mode (the default) for \
                 WebSockets."
                    .to_string(),
            ));
        }

        // An entrypoint name is what makes a vhost WebSocket-capable at all —
        // an empty list means every upgrade request 404s, which is a silently
        // disabled feature rather than a configuration.
        if self.server.websocket.enabled && self.server.websocket_files.is_empty() {
            return Err(ConfigError::Validation(
                "[server] websocket_files is empty but [server.websocket] enabled = \
                 true — every upgrade request would 404. Name at least one \
                 entrypoint (default: [\"websocket.php\"])."
                    .to_string(),
            ));
        }

        // TLS / ACME challenge validation. All fail-closed: a wildcard cert
        // that cannot be issued, or a dns-01 lane with no credential, must stop
        // startup rather than come up serving no certificate.
        if let Some(tls) = self.server.tls.as_ref() {
            let challenge = tls.challenge.to_ascii_lowercase();
            if challenge != "tls-alpn-01" && challenge != "dns-01" {
                return Err(ConfigError::Validation(format!(
                    "[server.tls] challenge must be \"tls-alpn-01\" or \"dns-01\", got \
                     \"{}\". (tls-alpn-01 is the default; dns-01 is required for wildcard \
                     certificates.)",
                    tls.challenge,
                )));
            }

            // A wildcard identifier can only be validated over DNS-01: the CA
            // has no single host to answer a TLS-ALPN-01 or HTTP-01 challenge
            // for `*.example.com`. Reject the combination loudly rather than
            // let ACME fail opaquely at order time.
            if tls.has_wildcard_domain() && challenge != "dns-01" {
                return Err(ConfigError::Validation(
                    "[server.tls] a wildcard domain (\"*.example.com\") requires \
                     challenge = \"dns-01\". TLS-ALPN-01 cannot prove control of a \
                     wildcard. Set challenge = \"dns-01\" and configure a dns_provider."
                        .to_string(),
                ));
            }

            // dns-01 needs somewhere to put the TXT record and something to
            // request it for. Enforce the full triple: domains, a known
            // provider, and a credential source.
            if challenge == "dns-01" {
                if tls.is_manual() {
                    return Err(ConfigError::Validation(
                        "[server.tls] challenge = \"dns-01\" is an ACME (automatic) mode \
                         but cert/key were also provided. Remove cert/key to use ACME, or \
                         drop the challenge setting to serve the static certificate."
                            .to_string(),
                    ));
                }
                if tls.domains.is_empty() {
                    return Err(ConfigError::Validation(
                        "[server.tls] challenge = \"dns-01\" requires at least one entry in \
                         `domains` (e.g. [\"*.preview.example.com\"])."
                            .to_string(),
                    ));
                }
                // A credential is "present" if a `*_file` path is set or an
                // inline/env value is non-empty.
                let has_cred = |file: &Option<PathBuf>, inline: &Option<String>| -> bool {
                    file.is_some() || inline.as_deref().is_some_and(|t| !t.trim().is_empty())
                };
                let nonempty =
                    |v: &Option<String>| v.as_deref().is_some_and(|s| !s.trim().is_empty());
                match tls.dns_provider.as_deref() {
                    Some(p) if p.eq_ignore_ascii_case("cloudflare") => {
                        if !has_cred(&tls.cloudflare_api_token_file, &tls.cloudflare_api_token) {
                            return Err(ConfigError::Validation(
                                "[server.tls] dns_provider = \"cloudflare\" requires an API \
                                 token: set `cloudflare_api_token_file` (a zone-scoped \
                                 Zone.DNS:Edit token) or the \
                                 EPHPM_SERVER__TLS__CLOUDFLARE_API_TOKEN environment variable."
                                    .to_string(),
                            ));
                        }
                    }
                    Some(p) if p.eq_ignore_ascii_case("linode") => {
                        if !has_cred(&tls.linode_api_token_file, &tls.linode_api_token) {
                            return Err(ConfigError::Validation(
                                "[server.tls] dns_provider = \"linode\" requires a token: set \
                                 `linode_api_token_file` or the \
                                 EPHPM_SERVER__TLS__LINODE_API_TOKEN environment variable."
                                    .to_string(),
                            ));
                        }
                    }
                    Some(p) if p.eq_ignore_ascii_case("digitalocean") => {
                        if !has_cred(&tls.digitalocean_api_token_file, &tls.digitalocean_api_token)
                        {
                            return Err(ConfigError::Validation(
                                "[server.tls] dns_provider = \"digitalocean\" requires a token: \
                                 set `digitalocean_api_token_file` or the \
                                 EPHPM_SERVER__TLS__DIGITALOCEAN_API_TOKEN environment variable."
                                    .to_string(),
                            ));
                        }
                    }
                    Some(p) if p.eq_ignore_ascii_case("route53") => {
                        if !nonempty(&tls.route53_access_key_id) {
                            return Err(ConfigError::Validation(
                                "[server.tls] dns_provider = \"route53\" requires \
                                 `route53_access_key_id`."
                                    .to_string(),
                            ));
                        }
                        if !has_cred(
                            &tls.route53_secret_access_key_file,
                            &tls.route53_secret_access_key,
                        ) {
                            return Err(ConfigError::Validation(
                                "[server.tls] dns_provider = \"route53\" requires a secret key: \
                                 set `route53_secret_access_key_file` or the \
                                 EPHPM_SERVER__TLS__ROUTE53_SECRET_ACCESS_KEY environment variable."
                                    .to_string(),
                            ));
                        }
                    }
                    Some(p) if p.eq_ignore_ascii_case("google") => {
                        if !has_cred(
                            &tls.google_service_account_json_file,
                            &tls.google_service_account_json,
                        ) {
                            return Err(ConfigError::Validation(
                                "[server.tls] dns_provider = \"google\" requires a \
                                 service-account key: set `google_service_account_json_file` or \
                                 the EPHPM_SERVER__TLS__GOOGLE_SERVICE_ACCOUNT_JSON environment \
                                 variable."
                                    .to_string(),
                            ));
                        }
                        if !nonempty(&tls.google_project) {
                            return Err(ConfigError::Validation(
                                "[server.tls] dns_provider = \"google\" requires `google_project`."
                                    .to_string(),
                            ));
                        }
                    }
                    Some(other) => {
                        return Err(ConfigError::Validation(format!(
                            "[server.tls] dns_provider = \"{other}\" is not supported; \
                             implemented providers: cloudflare, linode, digitalocean, route53, \
                             google.",
                        )));
                    }
                    None => {
                        return Err(ConfigError::Validation(
                            "[server.tls] challenge = \"dns-01\" requires `dns_provider` \
                             (cloudflare, linode, digitalocean, route53, or google)."
                                .to_string(),
                        ));
                    }
                }
            }
        }

        // Fail closed (issue #397): a `sites_domain_suffix` without a leading
        // dot is an operator error with a critical consequence. The suffix is
        // stripped off the incoming `Host` to derive the vhost key, so a dotless
        // suffix lets `Host: <suffix>` strip to the EMPTY key — and an empty key
        // joined onto `sites_dir` is `sites_dir` itself, i.e. one vhost whose
        // document root and `open_basedir` become the entire tenant fleet
        // (cross-tenant read AND write). A legitimate suffix always begins with
        // `.` (`.localhost`, `.preview.ephpm.dev`) so that only a genuine
        // subdomain — never the apex — matches. There is no legitimate dotless
        // suffix, so reject rather than silently normalize: normalizing would
        // hide the mistake, and the operator should see it at startup. (The
        // router re-validates the stripped key as a second, load-bearing layer;
        // this check surfaces the misconfiguration before it can matter.)
        if let Some(suffix) = self.server.sites_domain_suffix.as_deref()
            && !suffix.starts_with('.')
        {
            return Err(ConfigError::Validation(format!(
                "[server] sites_domain_suffix ({suffix:?}) must begin with a dot \
                 (e.g. \".localhost\" or \".preview.ephpm.dev\"). Without the leading \
                 dot the apex host `Host: {suffix}` strips to the empty vhost key, \
                 which resolves the entire sites_dir as a single virtual host — every \
                 tenant's files would share one open_basedir. Prefix the suffix with \
                 a dot so only subdomains match, or remove the setting to name \
                 directories with their full host.",
            )));
        }

        // Fail closed: `[server] self_sandbox` selects a security feature, so a
        // typo must not silently leave the PHP engine unsandboxed (the same rule
        // as `[kv] compression` / `[php] mode`). Matched case-insensitively like
        // `self_sandbox_mode`.
        if !SELF_SANDBOX_MODES
            .iter()
            .any(|m| m.eq_ignore_ascii_case(self.server.self_sandbox.trim()))
        {
            return Err(ConfigError::Validation(format!(
                "[server] self_sandbox must be one of {}, got {:?}",
                SELF_SANDBOX_MODES.join(", "),
                self.server.self_sandbox,
            )));
        }

        // Fail closed: `[server.host_map]` is a routing instruction, so a
        // malformed entry must stop startup rather than quietly route nowhere.
        // The alias is matched against the normalized `Host` and must be a
        // valid vhost key in its own right (the router's `is_valid_site_key`
        // gate rejects malformed hosts before resolution, so an alias that
        // fails it could never match); the target is joined onto `sites_dir`
        // and must be a canonical site key. Existence of the target directory
        // is a router-startup WARN — sites are discovered lazily.
        validate_host_map(&self.server.host_map, self.server.sites_dir.is_some())?;

        // Fail closed: per-site overrides are trusted because they live where no
        // tenant can write. A `site_overrides_dir` inside `sites_dir` is inside
        // some tenant's container, hence inside that tenant's `open_basedir`,
        // hence rewritable by that tenant's own PHP — at which point ePHPm would
        // be taking routing instructions from the code it is sandboxing. Refuse
        // to start rather than serve with the property quietly absent.
        if let (Some(overrides), Some(sites)) =
            (self.server.site_overrides_dir.as_deref(), self.server.sites_dir.as_deref())
            && overrides_dir_is_inside_sites_dir(overrides, sites)
        {
            return Err(ConfigError::Validation(format!(
                "[server] site_overrides_dir ({}) is inside [server] sites_dir ({}). \
                 Per-site overrides are trusted precisely because tenants cannot write \
                 them; a directory inside sites_dir is inside a tenant's own \
                 open_basedir, so its PHP could rewrite its own routing. Put the \
                 override directory somewhere no tenant checkout lives, e.g. \
                 /var/lib/ephpm/site-overrides.",
                overrides.display(),
                sites.display(),
            )));
        }

        // Never a silent no-op: `site_overrides_dir` only acts in multi-tenant
        // mode. `ephpm-config` has no `tracing` dependency (config returns data;
        // the binary and the server log), so the inert case is surfaced by
        // `Router::new` at startup — the same shape as the inert
        // `[server.security]` flags.

        if self.php.is_worker_mode() {
            if self.server.sites_dir.is_some() {
                return Err(ConfigError::Validation(
                    "[php] mode = \"worker\" is not supported together with \
                     [server] sites_dir (multi-tenant vhosting). Worker mode \
                     boots one framework per worker; per-host worker pools are \
                     a future phase. Use fpm mode for multi-tenant deployments."
                        .to_string(),
                ));
            }

            // worker_script is required and must resolve under document_root.
            self.resolve_worker_script()?;
        }

        // [php] memory_limit_max narrows what scripts may do, so a value that
        // does not parse must fail startup rather than fall back to "no
        // ceiling"; and an explicit memory_limit above it would start every
        // request beyond the operator's own ceiling.
        if let Some(raw) = self.php.memory_limit_max.as_deref() {
            let ceiling = parse_php_memory_quantity(raw)
                .map_err(|e| ConfigError::Validation(format!("[php] memory_limit_max: {e}")))?;
            if let (Some(ceiling), Some(limit_raw)) = (ceiling, self.php.explicit_memory_limit())
                && let Ok(limit) = parse_php_memory_quantity(limit_raw)
                && limit.is_none_or(|bytes| bytes > ceiling)
            {
                return Err(ConfigError::Validation(format!(
                    "[php] memory_limit ({limit_raw}) is above [php] memory_limit_max ({raw}). \
                     Lower memory_limit, or raise memory_limit_max (\"-1\" = no ceiling)"
                )));
            }
        }

        // [php] extensions: an empty entry can never load anything, and PHP
        // silently ignores a bare `extension=` line — rejecting it here
        // keeps the knob from being a silent no-op.
        for (i, ext) in self.php.extensions.iter().enumerate() {
            if ext.trim().is_empty() {
                return Err(ConfigError::Validation(format!(
                    "[php] extensions entry {i} is empty — use a bare extension \
                     name (e.g. \"redis\") or a path to a shared object",
                )));
            }
            // The generated php.ini writes `extension={ext}` verbatim, so a
            // newline, carriage return, or NUL in an entry would inject a
            // second arbitrary ini directive. Reject them outright.
            if ext.contains(['\n', '\r', '\0']) {
                return Err(ConfigError::Validation(format!(
                    "[php] extensions entry {i} contains a newline, carriage \
                     return, or NUL — such an entry could inject an arbitrary \
                     ini directive into the generated php.ini",
                )));
            }
        }

        // Native middleware: an empty `library` can never resolve, and
        // silently skipping the mount would be a silent no-op config knob.
        let mut php_mounts = 0usize;
        for (i, mount) in self.middleware.iter().enumerate() {
            if mount.library.is_empty() {
                return Err(ConfigError::Validation(format!(
                    "[[middleware]] entry {i} (order = {}): library must not be empty",
                    mount.order,
                )));
            }

            let Some(script) = mount.php_script() else { continue };
            php_mounts += 1;
            let bad = |why: &str| {
                Err(ConfigError::Validation(format!(
                    "[[middleware]] entry {i} (library = \"{}\"): {why}",
                    mount.library,
                )))
            };

            if script.is_empty() {
                return bad("\"php:\" must be followed by a script path");
            }
            // A `php:` path is joined onto the REQUEST's document root, which
            // in multi-tenant mode is the tenant's own directory. Every shape
            // that could make that join land somewhere else is refused here,
            // at startup, rather than being re-checked per request:
            //
            //   - absolute paths and Windows drive prefixes escape the join
            //     entirely, and would additionally sit outside every vhost's
            //     `open_basedir`, so PHP could not load them anyway;
            //   - `..` walks out of the document root;
            //   - a backslash is a separator on Windows but an ordinary
            //     filename character on Unix, so allowing it would make the
            //     same config mean two different things.
            if script.starts_with('/') || script.starts_with('\\') {
                return bad(
                    "the script path must be relative to the document root, not absolute — \
                     an operator-owned file shared by every tenant would need a hole in each \
                     vhost's open_basedir, which this lane deliberately does not create",
                );
            }
            if script.contains('\\') {
                return bad("the script path must use `/` as its separator, not `\\`");
            }
            if script.len() >= 2 && script.as_bytes()[1] == b':' {
                return bad(
                    "the script path must be relative to the document root, not a drive path",
                );
            }
            if script.split('/').any(|seg| seg == "..") {
                return bad("the script path must not contain `..`");
            }
            // Worker mode boots the framework once and owns the request loop;
            // there is no per-request `php_request_startup` to prepend into, so
            // the mount would never run. Refuse rather than mount a policy
            // layer that silently does nothing.
            if self.php.is_worker_mode() {
                return bad(
                    "PHP middleware is not supported in worker mode (`[php] mode = \"worker\"`) — \
                     the worker script owns the request loop; use the framework's own middleware \
                     (PSR-15 / Octane) there",
                );
            }
        }
        if php_mounts > MAX_PHP_MIDDLEWARE {
            return Err(ConfigError::Validation(format!(
                "{php_mounts} `php:` [[middleware]] mounts declared, but at most \
                 {MAX_PHP_MIDDLEWARE} can run per request",
            )));
        }

        // Fail closed: a multi-tenant RESP listener with no `[kv] secret` would
        // serve ONE shared global KV store to every tenant with no per-site
        // authentication. The RESP AUTH scoping that isolates tenants
        // (`AUTH <hostname> <derived-password>` → that vhost's store) can only
        // be derived from `[kv] secret`; without it every client reaching the
        // listener talks to the shared default store and can read and write
        // every site's KV. Refuse to start rather than expose it silently.
        if self.server.sites_dir.is_some()
            && self.kv.redis_compat.enabled
            && !self.kv.secret_is_set()
        {
            return Err(ConfigError::Validation(
                "[kv.redis_compat] enabled = true with [server] sites_dir \
                 (multi-tenant vhosting) but no [kv] secret: the RESP listener \
                 would serve a single shared KV store to every tenant with no \
                 authentication, exposing every site's keys to every other \
                 site. Set [kv] secret (e.g. `openssl rand -base64 32`) so \
                 per-site RESP AUTH (`AUTH <hostname> <derived-password>`) \
                 scopes each connection to its own site store, or disable the \
                 listener with [kv.redis_compat] enabled = false. Single-site \
                 deployments (no [server] sites_dir) are unaffected."
                    .to_string(),
            ));
        }

        // Fail closed, single-site counterpart: `[kv] secret` only derives
        // *per-site* RESP passwords, which need `sites_dir`. On a single-site
        // server it authenticates nobody, yet its presence makes the listener
        // demand AUTH — so an operator who set it reasonably believes the
        // listener is protected. It used to accept any AUTH; the listener now
        // rejects every AUTH in that state, which would leave it unusable.
        // Refuse to start and say which knob does protect it.
        if let Some(reason) =
            self.kv.single_site_resp_secret_without_password(self.server.sites_dir.is_some())
        {
            return Err(ConfigError::Validation(reason));
        }

        // Fail closed (multi-tenant breakout audit finding F1): the process
        // environment holds the operator's secrets, and a PHP request reads it
        // through `getenv()` / `$_ENV` / `phpinfo()`. Under `[server] sites_dir`
        // one process serves every tenant, so disabling the environment scrub
        // would let any tenant's PHP read `[kv] secret` / `[cluster] secret`
        // (and thus mint every other tenant's password), `AWS_*` and any other
        // secret in the environment. The scrub is therefore mandatory in
        // multi-tenant mode — refuse to start rather than reopen the breakout.
        if self.server.sites_dir.is_some() && !self.php.scrub_environment {
            return Err(ConfigError::Validation(
                "[php] scrub_environment = false with [server] sites_dir \
                 (multi-tenant vhosting): a tenant's PHP would read the whole \
                 process environment via getenv()/$_ENV/phpinfo(), exposing \
                 [kv] secret, [cluster] secret, AWS_* credentials and every \
                 other secret to every tenant (audit finding F1). The \
                 environment scrub cannot be disabled in multi-tenant mode. \
                 Remove the setting (it defaults to true), and name the \
                 variables a tenant legitimately needs in [php] env_allowlist, \
                 or inject them per-site via the override file's [env] table."
                    .to_string(),
            ));
        }

        // [kv] eviction_policy: `EvictionPolicy::from_str_lossy` maps every
        // unrecognised string to `allkeys-lru`, so a typo like
        // "allkey-lru" would silently turn `noeviction` into eviction —
        // data loss under memory pressure that the operator explicitly
        // asked not to happen. Reject it here, the same way `[php] mode`
        // rejects a typo'd mode (the no-silent-knob rule).
        if !KV_EVICTION_POLICIES.contains(&self.kv.eviction_policy.as_str()) {
            return Err(ConfigError::Validation(format!(
                "[kv] eviction_policy must be one of {}, got \"{}\"",
                KV_EVICTION_POLICIES.join(", "),
                self.kv.eviction_policy,
            )));
        }

        // [kv] compression: `CompressionAlgo::from_str_lossy` (ephpm-kv) maps
        // every unrecognised string to "none", so `compression = "gz"` stored
        // every value uncompressed with nothing in the logs. Same rule as
        // eviction_policy; matching is case-insensitive like the parser.
        if !KV_COMPRESSION_ALGOS.iter().any(|a| a.eq_ignore_ascii_case(&self.kv.compression)) {
            return Err(ConfigError::Validation(format!(
                "[kv] compression must be one of {}, got \"{}\"",
                KV_COMPRESSION_ALGOS.join(", "),
                self.kv.compression,
            )));
        }

        // [kv.snapshot]: the mode selects a feature, so a typo must not come
        // up as "off" with every health check green. A snapshot holds every
        // tenant's keys, so it is never written unencrypted — the secret it
        // is sealed with is required up front rather than failing at the
        // first shutdown, when it is too late to fix.
        {
            let snap = &self.kv.snapshot;
            if !KV_SNAPSHOT_MODES.contains(&snap.mode.as_str()) {
                return Err(ConfigError::Validation(format!(
                    "[kv.snapshot] mode must be one of {}, got \"{}\"",
                    KV_SNAPSHOT_MODES.join(", "),
                    snap.mode,
                )));
            }
            if snap.enabled() {
                if !self.kv.secret_is_set() {
                    return Err(ConfigError::Validation(format!(
                        "[kv.snapshot] mode = \"{}\" requires [kv] secret: snapshots are always \
                         encrypted with a key derived from it (there is no plaintext mode, since a \
                         snapshot holds every site's keys and sessions). Set [kv] secret (e.g. \
                         `openssl rand -base64 32`) or set [kv.snapshot] mode = \"off\".",
                        snap.mode,
                    )));
                }
                if !snap.is_object() && snap.path.as_deref().is_none_or(|p| p.trim().is_empty()) {
                    return Err(ConfigError::Validation(format!(
                        "[kv.snapshot] mode = \"{}\" requires [kv.snapshot] path (the directory the \
                         snapshot file is written to)",
                        snap.mode,
                    )));
                }
                if snap.is_object() {
                    let url = snap.url.as_deref().map(str::trim).unwrap_or_default();
                    let rest = url.strip_prefix("s3://").unwrap_or_default();
                    let bucket = rest.split('/').next().unwrap_or_default();
                    let bucket_ok = !bucket.is_empty()
                        && bucket.chars().all(|c| {
                            c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '.'
                        });
                    if !bucket_ok {
                        return Err(ConfigError::Validation(format!(
                            "[kv.snapshot] mode = \"object\" requires [kv.snapshot] url = \
                             \"s3://<bucket>[/<prefix>]\" (a lowercase bucket name), got {url:?}"
                        )));
                    }
                    if let Some(endpoint) = snap.endpoint.as_deref()
                        && !(endpoint.starts_with("https://") || endpoint.starts_with("http://"))
                    {
                        return Err(ConfigError::Validation(format!(
                            "[kv.snapshot] endpoint must be an origin such as \
                             \"https://minio.internal:9000\", got {endpoint:?}"
                        )));
                    }
                    if snap.region.trim().is_empty() {
                        return Err(ConfigError::Validation(
                            "[kv.snapshot] region must not be empty".to_string(),
                        ));
                    }
                } else if snap.url.is_some() || snap.endpoint.is_some() || snap.path_style.is_some()
                {
                    return Err(ConfigError::Validation(format!(
                        "[kv.snapshot] url / endpoint / path_style only apply to mode = \"object\" \
                         (mode is \"{}\")",
                        snap.mode,
                    )));
                }
                if let Some(id) = snap.identity.as_deref()
                    && (id.trim().is_empty()
                        || id.contains(['/', '\\', '\0'])
                        || id == "."
                        || id == "..")
                {
                    return Err(ConfigError::Validation(format!(
                        "[kv.snapshot] identity must be a plain file-name stem (no path separators), \
                         got {id:?}"
                    )));
                }
            }
            snap.interval()?;
            snap.load_timeout()?;
            snap.max_size_bytes()?;
        }

        // [cluster.kv] replication_mode: the cluster parser treats anything
        // but "sync" as "async", so a typo silently downgraded the durability
        // the operator asked for. Case-insensitive like the parser.
        if !CLUSTER_KV_REPLICATION_MODES
            .iter()
            .any(|m| m.eq_ignore_ascii_case(&self.cluster.kv.replication_mode))
        {
            return Err(ConfigError::Validation(format!(
                "[cluster.kv] replication_mode must be one of {}, got \"{}\"",
                CLUSTER_KV_REPLICATION_MODES.join(", "),
                self.cluster.kv.replication_mode,
            )));
        }

        // [cluster.kv] anti_entropy_interval_secs: `0` disables anti-entropy;
        // any other value is the gap between full large-tier reconcile scans.
        // A sub-floor value (e.g. `1`) runs back-to-back scans that walk every
        // large value and probe its replica set each time, so it is refused —
        // fail closed like the other mode knobs, rather than silently pinning a
        // node to a reconcile hot loop.
        let interval = self.cluster.kv.anti_entropy_interval_secs;
        if interval != 0 && interval < MIN_ANTI_ENTROPY_INTERVAL_SECS {
            return Err(ConfigError::Validation(format!(
                "[cluster.kv] anti_entropy_interval_secs must be 0 (disabled) or at least {} \
                 seconds, got {}",
                MIN_ANTI_ENTROPY_INTERVAL_SECS, interval,
            )));
        }

        // [db.sqlite.replication] role selects the database *mode*
        // (`is_clustered_sqlite` in ephpm-server matches the exact strings
        // "primary" / "replica" / "auto"); anything else used to mean
        // single-node, so a typo like "primay" came up unreplicated with
        // every health check green. "single"/"none" remain the explicit way
        // to force single-node with clustering on. Case-sensitive, because
        // the mode check is.
        if let Some(sqlite) = self.db.sqlite.as_ref()
            && !SQLITE_REPLICATION_ROLES.contains(&sqlite.replication.role.as_str())
        {
            return Err(ConfigError::Validation(format!(
                "[db.sqlite.replication] role must be one of {}, got \"{}\" \
                 (use \"single\" to force single-node with [cluster] enabled)",
                SQLITE_REPLICATION_ROLES.join(", "),
                sqlite.replication.role,
            )));
        }

        // [db.sqlite.backup]: `enabled` is the switch, so everything it needs
        // is checked up front — a bucket, parsable non-zero cadence and
        // retention, a well-formed endpoint, a recognized `source` — rather
        // than at the first tick, fifteen minutes after a start that logged
        // "backup enabled". Clustered modes are allowed (see the note below the
        // checks): the scheduler gates each database on this node's ownership so
        // it is shipped by exactly one node.
        if let Some(sqlite) = self.db.sqlite.as_ref()
            && sqlite.backup.enabled
        {
            let backup = &sqlite.backup;
            let bucket = backup.s3_bucket.as_deref().map(str::trim).unwrap_or_default();
            let dir = backup.dir.as_deref().map(str::trim).unwrap_or_default();
            // Exactly one destination: an S3 bucket or a local directory. Both
            // or neither is a fail-closed error (a dropped-or-defaulted choice
            // is the silent-no-op trap every mode knob in this file avoids).
            match (!bucket.is_empty(), !dir.is_empty()) {
                (true, true) => {
                    return Err(ConfigError::Validation(
                        "[db.sqlite.backup] set exactly one destination: s3_bucket OR dir, not \
                         both"
                            .to_string(),
                    ));
                }
                (false, false) => {
                    return Err(ConfigError::Validation(
                        "[db.sqlite.backup] enabled = true requires a destination: set s3_bucket \
                         (an S3-compatible bucket) or dir (a local directory)"
                            .to_string(),
                    ));
                }
                (true, false) => {
                    let bucket_ok = bucket.chars().all(|c| {
                        c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '.'
                    });
                    if !bucket_ok {
                        return Err(ConfigError::Validation(format!(
                            "[db.sqlite.backup] s3_bucket must be a lowercase S3 bucket name, got \
                             {bucket:?}"
                        )));
                    }
                    if let Some(endpoint) = backup.endpoint.as_deref()
                        && !(endpoint.starts_with("https://") || endpoint.starts_with("http://"))
                    {
                        return Err(ConfigError::Validation(format!(
                            "[db.sqlite.backup] endpoint must be an origin such as \
                             \"https://minio.internal:9000\", got {endpoint:?}"
                        )));
                    }
                    if backup.region.trim().is_empty() {
                        return Err(ConfigError::Validation(
                            "[db.sqlite.backup] region must not be empty".to_string(),
                        ));
                    }
                }
                (false, true) => {
                    // A local directory needs no credentials and no S3
                    // addressing. `endpoint` set alongside `dir` is almost
                    // certainly a mistake (two destinations crossed), so reject
                    // it rather than silently ignore it. `region`/`path_style`
                    // keep their defaults and are simply unused.
                    if backup.endpoint.is_some() {
                        return Err(ConfigError::Validation(
                            "[db.sqlite.backup] endpoint does not apply to a local dir \
                             destination; remove endpoint, or use s3_bucket instead of dir"
                                .to_string(),
                        ));
                    }
                }
            }
            backup.interval()?;
            backup.retention()?;
            // `source` selects which node snapshots each clustered database.
            // Fail closed on a typo (a silently-dropped value would run the
            // default, which is the lossily-parsed-mode-string trap). In
            // single-node / per-site-single mode there is one holder, so the
            // value has no effect — but it is still validated so a config
            // written for a cluster does not surprise an operator who later
            // turns clustering on.
            if !DB_BACKUP_SOURCES.iter().any(|s| s.eq_ignore_ascii_case(backup.source.trim())) {
                return Err(ConfigError::Validation(format!(
                    "[db.sqlite.backup] source must be one of {}, got {:?}",
                    DB_BACKUP_SOURCES.join(", "),
                    backup.source,
                )));
            }
            // Clustered backup is allowed (v0.16.1): the scheduler gates each
            // database on this node's election/HRW ownership so it is
            // snapshotted by exactly one node, and `ephpm db restore` strips
            // the CDC replication bookkeeping a physical snapshot carries so the
            // installed file is clean origin data. Restoring INTO a cluster is
            // experimental and manual (replicas do not auto-converge; see the
            // restore prompt / design note). Clustered mode is itself
            // experimental (Turso is Beta upstream), so clustered backup is too.
        }

        // [[server.proxy]]: validate every rule at startup so a bad upstream,
        // an out-of-scope-for-v1 URL (https/path), or a malformed host matcher
        // fails closed rather than being silently dropped from the rule list.
        for (i, rule) in self.server.proxy.iter().enumerate() {
            if !rule.path.starts_with('/') {
                return Err(ConfigError::Validation(format!(
                    "[[server.proxy]] rule {i}: path {:?} must begin with '/'",
                    rule.path,
                )));
            }
            rule.validate_host()
                .map_err(|e| ConfigError::Validation(format!("[[server.proxy]] rule {i}: {e}")))?;
            rule.upstream_authority()
                .map_err(|e| ConfigError::Validation(format!("[[server.proxy]] rule {i}: {e}")))?;
        }

        // [cron] / [[cron.jobs]]: every schedule, timezone, duration, policy
        // and site reference is validated up front (fail-closed), whether or
        // not the scheduler is enabled, so a typo in a job that is currently
        // suspended still fails startup rather than silently never firing.
        self.cron.validate(&self.server)?;

        self.validate_wire_auth()?;

        Ok(())
    }

    /// Validate `[db.wire_auth]` against the shared-listener configuration
    /// (findings M2 and L2 of the F4 review).
    ///
    /// * **L2** — an *empty* `password` is a hard error. An operator who writes
    ///   `password = ""` meant something; silently falling through to the
    ///   `[kv] secret` / random credential is a no-op knob, which the repo's
    ///   fail-closed rule forbids.
    /// * **M2** — a `[db.mysql]` proxy with `inject_env = false` does **not**
    ///   inject the shared `DB_*` into PHP, so the only way anything can reach the
    ///   authenticated proxy is a credential the operator can read. With no
    ///   explicit `password` and no `[kv] secret`, the credential is a per-process
    ///   random value that exists nowhere an operator can read — the proxy is
    ///   unreachable with no error. Refuse rather than come up silently broken.
    fn validate_wire_auth(&self) -> Result<(), ConfigError> {
        let wa = &self.db.wire_auth;

        // L2: `password = ""` is never a valid credential.
        if wa.password.as_deref().is_some_and(str::is_empty) {
            return Err(ConfigError::Validation(
                "[db.wire_auth] password is set to an empty string, which is not a usable \
                 credential. Remove the key to accept the [kv] secret-derived (or per-process \
                 random) credential, or set it to a real password."
                    .to_string(),
            ));
        }

        // M2: a [db.mysql] proxy with inject_env = false and an unreadable
        // (random-fallback) credential is unreachable. `inject_env` only exists
        // for the [db.mysql] proxy; the [db.sqlite] shared paths always inject.
        if let Some(mysql) = self.db.mysql.as_ref()
            && !mysql.inject_env
            && !wa.allow_insecure_no_auth
            && wa.password.is_none()
            && self.kv.secret.as_deref().is_none_or(str::is_empty)
        {
            return Err(ConfigError::Validation(
                "[db.mysql] inject_env = false requires an operator-readable wire credential: the \
                 shared DB_* are not injected into PHP, and with no [db.wire_auth] password and no \
                 [kv] secret the listener's credential is a per-process random value that exists \
                 nowhere you can read — the proxy would be unreachable. Set [db.wire_auth] password \
                 (or [kv] secret) so clients can authenticate, or [db.wire_auth] \
                 allow_insecure_no_auth = true to run the proxy credential-free."
                    .to_string(),
            ));
        }

        Ok(())
    }

    /// Resolve the worker entrypoint to an absolute path under
    /// `document_root`, validating that it exists and does not escape the root.
    ///
    /// The script may be given as a path relative to `document_root`
    /// (`"worker.php"`) or as an absolute path that still lies under the root.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::Validation`] when `[php.worker] script` is
    /// absent, does not resolve to an existing file, or resolves outside
    /// `document_root`.
    pub fn resolve_worker_script(&self) -> Result<PathBuf, ConfigError> {
        let Some(script) = self.php.worker.script.as_ref() else {
            return Err(ConfigError::Validation(
                "[php] mode = \"worker\" requires [php.worker] script (the \
                 entrypoint loop, relative to document_root)"
                    .to_string(),
            ));
        };

        let doc_root = &self.server.document_root;
        let candidate = if script.is_absolute() { script.clone() } else { doc_root.join(script) };

        // Canonicalize both so `..` segments and symlinks can't be used to
        // escape the document root. If canonicalization fails the file almost
        // certainly does not exist — surface a clear "not found" error.
        let canon_script = candidate.canonicalize().map_err(|e| {
            ConfigError::Validation(format!(
                "[php.worker] script {} does not resolve to an existing file \
                 (looked under document_root {}): {e}",
                script.display(),
                doc_root.display(),
            ))
        })?;

        if !canon_script.is_file() {
            return Err(ConfigError::Validation(format!(
                "[php.worker] script {} is not a regular file",
                canon_script.display(),
            )));
        }

        // Enforce containment under document_root when the root itself exists.
        if let Ok(canon_root) = doc_root.canonicalize()
            && !canon_script.starts_with(&canon_root)
        {
            return Err(ConfigError::Validation(format!(
                "[php.worker] script {} resolves outside document_root {}",
                canon_script.display(),
                canon_root.display(),
            )));
        }

        // On Windows, `canonicalize()` returns an extended-length *verbatim*
        // path (`\\?\C:\...`). PHP's stream layer cannot open verbatim paths —
        // the worker boot's `require` fails with "Failed to open stream: No
        // such file or directory", so every worker dies before reaching
        // take_request() and worker mode never comes up on Windows. Simplify
        // back to a normal path before handing it to PHP. The containment
        // check above already ran on the verbatim forms (both sides
        // canonicalized, so their prefixes agree).
        Ok(strip_verbatim_prefix(canon_script))
    }
}

/// Strip Windows' verbatim (extended-length) `\\?\` prefix from a
/// canonicalized path so it can be consumed by PHP's stream layer, which
/// cannot open verbatim paths.
///
/// `\\?\C:\dir\file` becomes `C:\dir\file`, and `\\?\UNC\server\share\p`
/// becomes `\\server\share\p`. Non-verbatim paths — and every path on
/// non-Windows targets — are returned unchanged.
///
/// Public because **every** path that reaches PHP after a `canonicalize()` needs
/// this, not just the worker script: the per-site document-root override
/// (`ephpm-server`'s `site_overrides`) canonicalizes to prove containment and
/// then hands the result to PHP as `DOCUMENT_ROOT`/`SCRIPT_FILENAME`. Two copies
/// of this would be two places to forget the `UNC` case.
#[must_use]
pub fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let s = path.as_os_str().to_string_lossy();
        if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            return PathBuf::from(rest.to_string());
        }
    }
    path
}

/// PHP functions the multi-tenant hardening preset disables that an operator
/// may grant back to a **single** virtual host through a per-site
/// `[security] capabilities` override (see `ephpm-server`'s `site_overrides`).
///
/// Experimental, opt-in, and deliberately narrow. The list is the subset of the
/// hardening denylist a legacy app realistically needs and that can be gated
/// per request without handing one tenant a channel into another's data:
///
/// * `mail` — `mail()` relay from the shared identity.
/// * `fsockopen` — a *non-persistent* raw socket (dies at request end), so it
///   carries only a reachability concern, which a grant scopes to one site.
/// * `pfsockopen` — a *persistent* raw socket. Grantable because a legacy SMTP
///   client wants one, but with a documented residual: the persistent handle
///   lives in the shared per-thread `EG(persistent_list)` keyed `host:port`, so
///   granting it to **two** sites lets them inherit each other's live sockets on
///   a reused ZTS worker thread. Safe only while at most one site holds it.
///
/// The shell-execution family (`exec`, `system`, `proc_open`, `popen`,
/// `shell_exec`, `passthru`, `pcntl_exec`) is **never** grantable — it stays
/// hard-off in every mode. Anything not in this list cannot be granted.
pub const GRANTABLE_CAPABILITIES: &[&str] = &["mail", "fsockopen", "pfsockopen"];

/// Canonicalize a requested capability name against [`GRANTABLE_CAPABILITIES`].
///
/// Returns the canonical (lower-case, `'static`) spelling when `name`
/// (case-insensitively, trimmed) is a grantable capability, or `None` when it is
/// not — the single source of truth every caller uses to reject an unknown
/// capability name fail-closed.
#[must_use]
pub fn normalize_capability(name: &str) -> Option<&'static str> {
    let lower = name.trim().to_ascii_lowercase();
    GRANTABLE_CAPABILITIES.iter().copied().find(|c| *c == lower)
}

/// Every accepted `[server] self_sandbox` value (compared case-insensitively).
///
/// Fail-closed: [`Config::validate`] rejects anything else, so a typo like
/// `"enforce"` cannot silently leave the PHP engine unsandboxed. See
/// [`ServerConfig::self_sandbox`].
pub const SELF_SANDBOX_MODES: &[&str] = &["auto", "enforce", "off"];

/// Resolved [`ServerConfig::self_sandbox`] mode (via
/// [`ServerConfig::self_sandbox_mode`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelfSandboxMode {
    /// Secure by default: enable in multi-tenant mode and **fail startup closed**
    /// if the kernel does not enforce Landlock (no "warn and serve unsandboxed"
    /// tier). Off in single-tenant mode (opt in with [`Enforce`](Self::Enforce)).
    Auto,
    /// Require the sandbox: fail startup if the kernel does not enforce
    /// Landlock, and a thread that cannot arm it refuses to serve.
    Enforce,
    /// Disabled.
    Off,
}

/// Default for [`ServerConfig::self_sandbox`] — `"auto"` (on in multi-tenant
/// when the kernel supports Landlock, off otherwise).
fn default_self_sandbox() -> String {
    "auto".to_string()
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            listen: default_listen(),
            document_root: default_document_root(),
            sites_dir: None,
            site_overrides_dir: None,
            site_secrets_dir: default_site_secrets_dir(),
            run_as_user: None,
            run_as_group: None,
            require_privilege_drop: None,
            self_sandbox: default_self_sandbox(),
            sites_domain_suffix: None,
            host_map: BTreeMap::new(),
            index_files: default_index_files(),
            websocket_files: default_websocket_files(),
            fallback: default_fallback(),
            rewrite: Vec::new(),
            preview: false,
            io_threads: 0,
            request: RequestConfig::default(),
            timeouts: TimeoutsConfig::default(),
            response: ResponseConfig::default(),
            static_files: StaticConfig::default(),
            php_etag_cache: PhpETagCacheConfig::default(),
            security: None,
            tenant_network: TenantNetworkConfig::default(),
            logging: LoggingConfig::default(),
            metrics: MetricsConfig::default(),
            diagnostics: DiagnosticsConfig::default(),
            limits: LimitsConfig::default(),
            file_cache: FileCacheConfig::default(),
            tls: None,
            http3: Http3Config::default(),
            websocket: WebSocketConfig::default(),
            proxy: Vec::new(),
        }
    }
}

impl Default for RequestConfig {
    fn default() -> Self {
        Self {
            max_body_size: default_max_body_size(),
            max_header_size: default_max_header_size(),
            trusted_hosts: Vec::new(),
            middleware_body_limit: default_middleware_body_limit(),
        }
    }
}

impl Default for TimeoutsConfig {
    fn default() -> Self {
        Self {
            header_read: default_header_read(),
            idle: default_idle(),
            request: default_request_timeout(),
            shutdown: default_shutdown_timeout(),
        }
    }
}

impl Default for ResponseConfig {
    fn default() -> Self {
        Self {
            compression: default_compression(),
            compression_level: default_compression_level(),
            compression_min_size: default_compression_min_size(),
            compression_streaming: default_compression_streaming(),
            headers: Vec::new(),
        }
    }
}

impl Default for StaticConfig {
    fn default() -> Self {
        Self {
            cache_control: String::new(),
            hidden_files: default_hidden_files(),
            deploy_manifests: default_deploy_manifests(),
            etag: default_etag(),
        }
    }
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self { access: String::new(), level: default_log_level() }
    }
}

impl Default for PhpConfig {
    fn default() -> Self {
        Self {
            max_execution_time: default_max_execution_time(),
            memory_limit: None,
            memory_limit_max: None,
            opcache_validate_timestamps: None,
            opcache_revalidate_freq: None,
            opcache_memory_consumption: None,
            opcache_interned_strings_buffer: None,
            opcache_jit_buffer_size: None,
            opcache_jit: None,
            opcache_max_accelerated_files: None,
            php_memory_limit: None,
            realpath_cache_size: None,
            realpath_cache_ttl: None,
            zend_assertions: None,
            ini_file: None,
            ini_overrides: Vec::new(),
            extensions: Vec::new(),
            mode: default_php_mode(),
            concurrency: 0,
            queue_depth: 0,
            crash_containment: default_crash_containment(),
            overload: None,
            shed_after_ms: default_shed_after_ms(),
            admission: default_admission(),
            per_site_max_concurrency: 0,
            per_site_reserved: 0,
            scrub_environment: default_true(),
            env_allowlist: default_env_allowlist(),
            worker: WorkerConfig::default(),
        }
    }
}

impl PhpConfig {
    /// Whether persistent worker mode is requested (`mode = "worker"`).
    #[must_use]
    pub fn is_worker_mode(&self) -> bool {
        self.mode == PhpMode::Worker
    }

    /// Whether stack-overflow crash containment is requested **and applicable**
    /// — i.e. `crash_containment = true` in per-request mode.
    ///
    /// Containment is deliberately gated on per-request mode: recovering from
    /// the fault leaves the executing thread's Zend context poisoned, so the
    /// *only* safe follow-up is to retire that OS thread and spawn a
    /// replacement. The per-request pool can do that between requests; a
    /// worker-mode thread holds a booted framework whose in-memory state
    /// cannot be abandoned mid-flight.
    ///
    /// Startup warns when `crash_containment` is set but this returns `false`,
    /// so the no-op is never silent.
    #[must_use]
    pub fn is_crash_containment_active(&self) -> bool {
        self.crash_containment && !self.is_worker_mode()
    }

    /// Resolve the effective concurrency — the execution-pool size in both
    /// modes (per-request PHP thread pool / persistent worker pool).
    ///
    /// Returns the configured `concurrency`, or — when it is `0` — a value
    /// derived from the cgroup CPU quota (Linux, when present) or otherwise
    /// from host parallelism, clamped to `[2, 32]` on both derivation paths.
    /// Never derives `0` or `1` (issue #461: a 1-thread pool deadlocks a PHP
    /// loopback subrequest). See
    /// [`Self::effective_concurrency_with_source`] to also learn *why* a given
    /// value was picked (for logging at pool startup).
    #[must_use]
    pub fn effective_concurrency(&self) -> usize {
        self.effective_concurrency_with_source().0
    }

    /// Same as [`Self::effective_concurrency`] but also reports the source of
    /// the derivation so pool startup can log why it picked N threads.
    #[must_use]
    pub fn effective_concurrency_with_source(&self) -> (usize, ConcurrencySource) {
        let host_cpus = std::thread::available_parallelism().map_or(2, std::num::NonZeroUsize::get);
        derive_concurrency(self.concurrency, read_cgroup_cpu_quota(), host_cpus)
    }

    /// Resolve the effective dispatch-queue depth.
    ///
    /// Returns `queue_depth`, or the effective concurrency when it is `0`.
    /// Always at least `1`.
    #[must_use]
    pub fn effective_queue_depth(&self) -> usize {
        if self.queue_depth > 0 { self.queue_depth } else { self.effective_concurrency() }
    }

    /// Resolve the effective `opcache.validate_timestamps` value for a run.
    ///
    /// `dev_mode` is `true` under `ephpm dev` / bare `ephpm` and `false` under
    /// `ephpm serve`. When `opcache_validate_timestamps` is set explicitly it
    /// wins in either mode; otherwise the mode default applies: `true` (on) for
    /// dev, `false` (off) for serve.
    #[must_use]
    pub fn effective_validate_timestamps(&self, dev_mode: bool) -> bool {
        self.opcache_validate_timestamps.unwrap_or(dev_mode)
    }

    /// Resolve the effective per-request PHP `memory_limit` string.
    ///
    /// Precedence: explicit [`Self::php_memory_limit`] → explicit
    /// [`Self::memory_limit`] → derived (serve only, when a memory budget is
    /// detectable) → `128M`. A derived or default value is clamped to an
    /// explicit [`Self::memory_limit_max`]. See [`derive_tuning`] for the
    /// derivation.
    #[must_use]
    pub fn effective_memory_limit(&self, dev_mode: bool) -> String {
        // memory_limit does not depend on the tenancy shape, so the
        // multi-tenant flag is irrelevant here.
        self.autotune(dev_mode, false).memory_limit.value
    }

    /// The operator's explicit per-request `memory_limit`, if any:
    /// [`Self::php_memory_limit`] when set, else [`Self::memory_limit`].
    #[must_use]
    pub fn explicit_memory_limit(&self) -> Option<&str> {
        self.php_memory_limit.as_deref().or(self.memory_limit.as_deref())
    }

    /// The explicit [`Self::memory_limit_max`] in bytes: `None` when the knob
    /// is unset, set to `-1` (no ceiling), or unparseable (which
    /// [`Config::validate`] rejects before anything reads this).
    #[must_use]
    pub fn memory_limit_ceiling_bytes(&self) -> Option<u64> {
        self.memory_limit_max
            .as_deref()
            .and_then(|raw| parse_php_memory_quantity(raw).ok().flatten())
    }

    /// Compute the full resource-aware tuning profile for this run.
    ///
    /// Detects the CPU quota and memory budget (cgroup-aware, falling back to
    /// host totals), then resolves every tunable through the three-tier
    /// precedence: **explicit `[php]` config → auto-derived → PHP stock
    /// default**. The returned [`AutoTune`] records each value *and* where it
    /// came from so the caller can both emit ini lines and log a transparent
    /// summary.
    ///
    /// `dev_mode` selects the profile family: serve mode derives production
    /// values from the detected resources; dev mode keeps PHP-friendly defaults
    /// (timestamp validation on, assertions on, loose realpath) so the
    /// edit-refresh loop stays tight. Explicit config still wins in either mode.
    ///
    /// `multi_tenant` is `true` when `[server] sites_dir` is set. The
    /// `opcache.jit` default is off in every mode; `multi_tenant` only selects
    /// the reported reason and whether an explicitly enabled JIT is warned
    /// about (per-vhost invalidation never reclaims JIT buffer; see
    /// [`Self::opcache_jit`]).
    #[must_use]
    pub fn autotune(&self, dev_mode: bool, multi_tenant: bool) -> AutoTune {
        let (mem_budget, mem_source) = detect_memory_budget();
        let cpu_quota = read_cgroup_cpu_quota();
        let (concurrency, concurrency_source) = self.effective_concurrency_with_source();
        let derived = derive_tuning(cpu_quota, mem_budget, concurrency, dev_mode);

        // Three-tier resolution helper: explicit config wins, then the derived
        // value (if serve mode produced one), then the PHP stock default.
        fn resolve<T: Clone>(explicit: Option<T>, derived: Option<T>, default: T) -> TunedValue<T> {
            match (explicit, derived) {
                (Some(v), _) => TunedValue { value: v, origin: Origin::Explicit },
                (None, Some(v)) => TunedValue { value: v, origin: Origin::Derived },
                (None, None) => TunedValue { value: default, origin: Origin::Default },
            }
        }

        // validate_timestamps is a bool that always resolves (mode default),
        // so its "default" is the mode-appropriate value and any explicit knob
        // wins — track origin accordingly.
        let validate = TunedValue {
            value: self.effective_validate_timestamps(dev_mode),
            origin: if self.opcache_validate_timestamps.is_some() {
                Origin::Explicit
            } else {
                Origin::Derived
            },
        };

        // opcache.jit: explicit knob wins everywhere; otherwise the shaped
        // default is `disable` in every mode, for a different reason in each —
        // multi-tenant (invalidation never reclaims JIT buffer), worker mode
        // (not positively verified against the persistent-worker lifecycle),
        // dev (line omitted, PHP defaults keep the JIT off), and single-site
        // serve (upstream tracing-JIT use-after-free, #365 — see
        // `JitReason::TracingJitBug`). The order of these arms is the order
        // the reasons are reported in, not a precedence over behaviour: they
        // all resolve to the same mode.
        let worker_mode = self.is_worker_mode();
        let (jit_mode, jit_reason) = match self.opcache_jit {
            Some(mode) => {
                (TunedValue { value: mode, origin: Origin::Explicit }, JitReason::Explicit)
            }
            None if dev_mode => {
                (TunedValue { value: JitMode::Disable, origin: Origin::Default }, JitReason::Dev)
            }
            None if multi_tenant => (
                TunedValue { value: JitMode::Disable, origin: Origin::Derived },
                JitReason::MultiTenant,
            ),
            None if worker_mode => (
                TunedValue { value: JitMode::Disable, origin: Origin::Derived },
                JitReason::WorkerMode,
            ),
            None => (
                TunedValue { value: JitMode::Disable, origin: Origin::Derived },
                JitReason::TracingJitBug,
            ),
        };

        // A JIT that is on needs a non-zero buffer. Serve mode always derives
        // one; the remaining case is an explicit `opcache_jit` in dev mode,
        // where no derivation ran and the bottom tier is 0 (PHP ≤8.3's stock
        // default) — force the same memory-shaped derivation so an explicit
        // "tracing" can never be silently bufferless.
        let mut jit_buffer_size =
            resolve(self.opcache_jit_buffer_size, derived.opcache_jit_buffer_size, 0);
        if jit_mode.value.is_on() && jit_buffer_size.origin == Origin::Default {
            jit_buffer_size =
                TunedValue { value: derive_jit_buffer_mb(mem_budget), origin: Origin::Derived };
        }

        AutoTune {
            cpu_quota,
            mem_budget,
            mem_source,
            concurrency,
            concurrency_source,
            dev_mode,
            multi_tenant,
            validate_timestamps: validate,
            revalidate_freq: self
                .opcache_revalidate_freq
                .map(|f| TunedValue { value: f, origin: Origin::Explicit }),
            memory_consumption: resolve(
                self.opcache_memory_consumption,
                derived.opcache_memory_consumption,
                // PHP stock opcache.memory_consumption default is 128 MB.
                128,
            ),
            interned_strings_buffer: resolve(
                self.opcache_interned_strings_buffer,
                derived.opcache_interned_strings_buffer,
                8,
            ),
            jit: jit_mode,
            jit_reason,
            jit_buffer_size,
            max_accelerated_files: resolve(
                self.opcache_max_accelerated_files,
                derived.opcache_max_accelerated_files,
                10_000,
            ),
            memory_limit: {
                // An explicit limit is the operator's and is used as written
                // (`Config::validate` rejects one above an explicit ceiling).
                // A derived or default one never exceeds an explicit
                // `memory_limit_max`: the narrower operator setting wins.
                let mut limit = resolve(
                    self.explicit_memory_limit().map(str::to_string),
                    derived.memory_limit.clone(),
                    default_memory_limit(),
                );
                if limit.origin != Origin::Explicit {
                    limit.value =
                        clamp_memory_limit(limit.value, self.memory_limit_ceiling_bytes());
                }
                limit
            },
            realpath_cache_size: resolve(
                self.realpath_cache_size.clone(),
                derived.realpath_cache_size.clone(),
                "256K".to_string(),
            ),
            realpath_cache_ttl: resolve(self.realpath_cache_ttl, derived.realpath_cache_ttl, 120),
            zend_assertions: resolve(self.zend_assertions, derived.zend_assertions, 1),
        }
    }

    /// OPcache/engine ini directives to write into the generated php.ini.
    ///
    /// Layers the full resource-aware autotuning profile (see
    /// [`Self::autotune`]): `opcache.validate_timestamps` and `memory_limit`
    /// (both always), plus every tunable whose value came from explicit config
    /// **or** a serve-mode derivation. Values that resolved to the PHP stock
    /// default are omitted so the engine's own default applies (keeping dev
    /// mode's php.ini minimal).
    /// All lines are emitted *before* user `ini_overrides`, so an operator can
    /// still override any of them through `ini_overrides` as the final lever.
    #[must_use]
    pub fn opcache_ini_lines(&self, dev_mode: bool, multi_tenant: bool) -> Vec<(String, String)> {
        self.autotune(dev_mode, multi_tenant).ini_lines()
    }
}

/// OPcache JIT mode (`[php] opcache_jit` / `opcache.jit`).
///
/// Deliberately restricted to the three named modes — PHP's raw CRTO digit
/// syntax is not accepted (an operator who needs it can still set
/// `opcache.jit` through `ini_overrides`, which is applied after these
/// lines and therefore wins).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JitMode {
    /// Tracing JIT (`opcache.jit=tracing`) — traces hot loops/calls. **Not**
    /// a default in any mode: an unfixed upstream tracing-JIT defect crashes
    /// the process (see [`JitReason::TracingJitBug`]), so it is opt-in only.
    Tracing,
    /// Function JIT (`opcache.jit=function`) — compiles whole hot functions;
    /// usually slower than tracing, offered for A/B comparison.
    Function,
    /// JIT off (`opcache.jit=disable`).
    Disable,
}

impl JitMode {
    /// The literal `opcache.jit` ini value.
    #[must_use]
    pub fn as_ini(self) -> &'static str {
        match self {
            Self::Tracing => "tracing",
            Self::Function => "function",
            Self::Disable => "disable",
        }
    }

    /// Whether this mode actually compiles code (anything but `disable`).
    #[must_use]
    pub fn is_on(self) -> bool {
        !matches!(self, Self::Disable)
    }
}

/// Why the resolved JIT mode is what it is — feeds the dedicated startup log
/// line so the JIT state is never silent (see [`AutoTune::jit_line`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JitReason {
    /// `[php] opcache_jit` was set explicitly — operator's choice, any mode.
    Explicit,
    /// Shaped default: multi-tenant serve (`sites_dir` set) → `disable`,
    /// because per-vhost `opcache_invalidate` never reclaims JIT buffer.
    MultiTenant,
    /// Shaped default: `[php] mode = "worker"` → `disable` (not positively
    /// verified against the persistent-worker lifecycle).
    WorkerMode,
    /// Shaped default on **every platform**: single-site serve → `disable`,
    /// because PHP's tracing JIT kills a long-lived multi-request process
    /// (issue #365).
    ///
    /// `zend_jit_escape_if_undef()` resolves the original VM handler through
    /// `ZEND_FUNC_INFO(exit_info->op_array)` at side-trace compile time. That
    /// `op_array` can be a **heap** op_array — a method of a linked class that
    /// the inheritance cache could not persist back into SHM, so it is copied
    /// to the heap during linking and never written back, yet is still
    /// JIT-instrumented. It is freed at request shutdown while the parent
    /// trace's `exit_info` lives on in shared memory, so compiling a side
    /// trace for that exit in a *later* request reads a dangling pointer:
    /// `0xC0000005` on Windows, `SIGSEGV` on Unix, no PHP error, process gone.
    /// Upstream: php-src PR <https://github.com/php/php-src/pull/21710>
    /// (open), regression from php-src PR 21368, first released in PHP 8.5.5.
    ///
    /// **Not Windows-only.** Windows is hit harder — a *stock* Laravel app
    /// dies there after three requests, because class linking misses the
    /// inheritance cache more often on that platform — but the defect is
    /// engine-level and reproduces on Linux just as hard once any class in the
    /// app links against a parent that is not in SHM. Measured on Linux
    /// x86_64 with the pinned SDKs, ePHPm serve + Laravel 13, default config:
    /// **SIGSEGV at request 2, 5/5 runs**, in the identical faulting frames
    /// (`zend_jit_trace_hot_side` → `zend_jit_compile_side_trace` →
    /// `zend_jit_trace` → `zend_jit_trace_deoptimization` →
    /// `zend_jit_escape_if_undef`). It reproduces the same way on stock
    /// `php -S` with no ePHPm involved, on both 8.4.23 and 8.5.7. Keeping a
    /// parent out of SHM needs nothing exotic — an `eval()`-defined parent
    /// (PHPUnit/Mockery mocks, proxy generators) and an OPcache-blacklisted
    /// parent file both do it, and a full or restarting OPcache has the same
    /// effect. PHP 8.3 predates the regression and is unaffected.
    ///
    /// `"function"` is the JIT mode that stays available: it never builds
    /// traces, so it cannot reach this path (verified clean where `"tracing"`
    /// dies at request 2). Revisit this default when php-src PR 21710 merges
    /// and the pinned SDK is bumped past it.
    TracingJitBug,
    /// Shaped default: dev mode → off (no line emitted; PHP defaults apply).
    Dev,
}

/// Where a resolved tunable's value came from — surfaced in the autotune log
/// so operators can see which values they pinned vs which ePHPm derived.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// The operator set the `[php]` field explicitly — it wins over derivation.
    Explicit,
    /// ePHPm derived the value from detected CPU/memory (serve mode).
    Derived,
    /// Neither explicit nor derived — PHP's stock default applies (the line is
    /// omitted from the generated ini so the engine's own default takes hold).
    Default,
}

impl Origin {
    /// Single-char marker for the compact autotune log line
    /// (`*` = explicit/pinned, otherwise blank).
    #[must_use]
    fn marker(self) -> &'static str {
        match self {
            Self::Explicit => "*",
            Self::Derived | Self::Default => "",
        }
    }
}

/// A resolved tunable: its effective value plus where that value came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TunedValue<T> {
    /// The effective value used for this run.
    pub value: T,
    /// Whether it was pinned by config, derived, or left at the PHP default.
    pub origin: Origin,
}

/// The raw derived values (serve mode only). Every field is `None` in dev mode
/// or when the required resource (memory budget) could not be detected — the
/// three-tier resolver then falls through to the PHP stock default.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DerivedTuning {
    /// Derived `opcache.memory_consumption` (MB).
    pub opcache_memory_consumption: Option<u32>,
    /// Derived `opcache.interned_strings_buffer` (MB).
    pub opcache_interned_strings_buffer: Option<u32>,
    /// Derived `opcache.jit_buffer_size` (MB). The JIT mode itself is
    /// resolved in [`PhpConfig::autotune`] (`opcache_jit` / shaped default).
    pub opcache_jit_buffer_size: Option<u32>,
    /// Derived `opcache.max_accelerated_files` (fixed, not resource-shaped).
    pub opcache_max_accelerated_files: Option<u32>,
    /// Derived per-request `memory_limit` (e.g. `"192M"`).
    pub memory_limit: Option<String>,
    /// Derived `realpath_cache_size` (e.g. `"16M"`).
    pub realpath_cache_size: Option<String>,
    /// Derived `realpath_cache_ttl` (seconds).
    pub realpath_cache_ttl: Option<u32>,
    /// Derived `zend.assertions` (`-1` in serve).
    pub zend_assertions: Option<i8>,
}

/// One mebibyte in bytes.
const MIB: u64 = 1024 * 1024;

/// Upper bound (MB) on the **derived** per-request `memory_limit`.
///
/// The derivation splits the whole memory budget across the execution slots,
/// which on a large host hands each request several GB — a limit nothing
/// legitimate needs, and one that turns PHP's hard limit (2 × `memory_limit`,
/// or `memory_limit` + 1 GB) into no bound at all. 1 GB covers WordPress,
/// Laravel, Drupal and Magento storefront requests with room to spare. An
/// explicit `[php] memory_limit` is not capped.
pub const DERIVED_MEMORY_LIMIT_CAP_MB: u64 = 1024;

/// Ceiling on the **derived** `opcache.memory_consumption` (MB) on Windows.
///
/// Lower than [`UNIX_OPCACHE_SHM_CEILING_MB`] because the two platforms charge
/// the OPcache shared segment very differently — see
/// [`opcache_shm_ceiling_mb`]. 256 MB still holds tens of thousands of cached
/// scripts, comfortably more than WordPress-plus-plugins or a large Laravel
/// app compiles, so the lower ceiling costs no realistic cache capacity.
pub const WINDOWS_OPCACHE_SHM_CEILING_MB: u32 = 256;

/// Ceiling on the **derived** `opcache.memory_consumption` (MB) on Unix.
pub const UNIX_OPCACHE_SHM_CEILING_MB: u32 = 512;

/// The derived-`opcache.memory_consumption` ceiling for the current target.
///
/// The two platforms differ because their shared-memory backends differ:
///
/// - **Unix** (`ext/opcache/shared_alloc_mmap.c`) maps an anonymous
///   `MAP_SHARED` region. Pages are committed lazily as the cache fills, so a
///   generous ceiling costs address space rather than memory.
/// - **Windows** (`ext/opcache/shared_alloc_win32.c`) creates a pagefile-backed
///   section with `CreateFileMapping(INVALID_HANDLE_VALUE, …)`. Windows charges
///   the **entire** segment against the system commit limit the moment it is
///   created, before a single script has been cached. A failure there is not a
///   degradation: PHP calls `zend_accel_error(ACCEL_LOG_FATAL, …)`, which
///   `exit(-2)`s the process from inside `php_module_startup`.
///
/// This ceiling bounds the **derived** value only. An explicit
/// `[php] opcache_memory_consumption` is always honoured as written; on Windows
/// an explicit value above the ceiling additionally warns (see
/// [`AutoTune::shm_warning`]).
#[must_use]
pub const fn opcache_shm_ceiling_mb() -> u32 {
    if cfg!(windows) { WINDOWS_OPCACHE_SHM_CEILING_MB } else { UNIX_OPCACHE_SHM_CEILING_MB }
}

/// Derive `opcache.jit_buffer_size` (MB) from the memory budget: ~1/64 of the
/// budget, clamped `[32, 64]` MB; the 32 MB floor also covers an undetectable
/// budget. Shared by the serve-mode derivation and the "explicit JIT in dev
/// mode" forcing path so both produce the same size.
#[must_use]
pub fn derive_jit_buffer_mb(mem_bytes: Option<u64>) -> u32 {
    let by_ratio = mem_bytes.map_or(32, |b| (b / 64) / MIB) as u32;
    by_ratio.clamp(32, 64)
}

/// Derive the resource-aware serve-mode tuning profile from the detected CPU
/// quota, memory budget, and effective concurrency.
///
/// Returns an all-`None` [`DerivedTuning`] in **dev mode** (dev keeps
/// PHP-friendly defaults so edits refresh instantly and assertions stay on).
/// In serve mode:
///
/// - `opcache.memory_consumption` = ~18% of the memory budget, clamped
///   `[64, opcache_shm_ceiling_mb()]` MB — 512 on Unix, 256 on Windows (see
///   [`opcache_shm_ceiling_mb`]). (Always derived in serve, even with no memory
///   budget: the floor gives a sane 64 MB.)
/// - `opcache.interned_strings_buffer` = ~1 MB per 16 MB of opcache SHM,
///   clamped `[8, 64]` MB.
/// - `opcache.jit_buffer_size` = ~1/64 of the memory budget, clamped
///   `[32, 64]` MB (buffer sizing only — the JIT mode is resolved in
///   [`PhpConfig::autotune`]).
/// - `opcache.max_accelerated_files` = a generous fixed `20000` (app-file-count
///   shaped, not resource-shaped — see the field doc).
/// - `memory_limit` = `(budget − opcache_shm − 64 MB overhead) / concurrency`,
///   clamped to `[128, DERIVED_MEMORY_LIMIT_CAP_MB]` MB. With no detectable memory budget it stays `None`
///   (keep PHP's `128M`) rather than inventing a huge number.
/// - `realpath_cache_size` = `16M`; `realpath_cache_ttl` = `600`.
/// - `zend.assertions` = `-1` (compiled out).
#[must_use]
pub fn derive_tuning(
    cpu_quota: Option<f64>,
    mem_bytes: Option<u64>,
    concurrency: usize,
    dev_mode: bool,
) -> DerivedTuning {
    // CPU quota is detected and logged, but no serve tunable is CPU-shaped
    // today (the JIT default is tenancy-shaped, not CPU-shaped, and the
    // concurrency derivation already consumes the quota). Bind
    // it so the signature documents the input and a future CPU-shaped knob has
    // it to hand.
    let _ = cpu_quota;

    if dev_mode {
        // Dev keeps PHP-friendly defaults across the board.
        return DerivedTuning::default();
    }

    // opcache.memory_consumption: ~18% of the budget, clamped to
    // [64, opcache_shm_ceiling_mb()] MB — 512 on Unix, 256 on Windows, where
    // the segment is pagefile-backed and fully commit-charged up front.
    // With no detectable budget, the floor (64 MB) still gives a sane serve
    // value — opcache SHM is fixed-size and cheap relative to a modern host.
    let opcache_mb: u32 = {
        let by_ratio = mem_bytes.map_or(64, |b| (b * 18 / 100) / MIB) as u32;
        by_ratio.clamp(64, opcache_shm_ceiling_mb())
    };

    // interned_strings_buffer: ~1 MB per 16 MB of opcache SHM, clamped [8, 64].
    let interned_mb: u32 = (opcache_mb / 16).clamp(8, 64);

    // jit_buffer_size: ~1/64 of the budget, clamped [32, 64] MB. Whether the
    // JIT actually uses it is governed by the `opcache.jit` resolution in
    // `PhpConfig::autotune` (shaped default / `[php] opcache_jit`).
    let jit_mb: u32 = derive_jit_buffer_mb(mem_bytes);

    // Per-request memory_limit: only derived when we actually know the budget —
    // otherwise keep PHP's 128M (returned as None). Reserve the opcache SHM and
    // a ~64 MB engine/server overhead, then split across the execution slots,
    // capped at DERIVED_MEMORY_LIMIT_CAP_MB: on a large host the split alone
    // gave every request many GB (15.9 GB at concurrency 4 on 64 GB), which
    // made memory_limit and the hard limit derived from it bound nothing.
    let memory_limit: Option<String> = mem_bytes.map(|budget| {
        let overhead = 64 * MIB + u64::from(opcache_mb) * MIB;
        let per_request_bytes = budget.saturating_sub(overhead) / (concurrency.max(1) as u64);
        let per_request_mb = (per_request_bytes / MIB).clamp(128, DERIVED_MEMORY_LIMIT_CAP_MB);
        // Cap the string at a u32-safe MB count for tidy formatting; budgets
        // this large are unrealistic but keep the cast honest.
        let mb = u32::try_from(per_request_mb).unwrap_or(u32::MAX);
        format!("{mb}M")
    });

    DerivedTuning {
        opcache_memory_consumption: Some(opcache_mb),
        opcache_interned_strings_buffer: Some(interned_mb),
        opcache_jit_buffer_size: Some(jit_mb),
        // Fixed, generous — deliberately NOT memory-shaped.
        opcache_max_accelerated_files: Some(20_000),
        memory_limit,
        realpath_cache_size: Some("16M".to_string()),
        realpath_cache_ttl: Some(600),
        zend_assertions: Some(-1),
    }
}

/// The fully-resolved resource-aware tuning profile for a run: the detected
/// inputs (CPU quota, memory budget + source, concurrency + source) plus every
/// tunable resolved through the explicit → derived → default precedence.
///
/// Produced by [`PhpConfig::autotune`]. Feeds both the generated php.ini (via
/// [`Self::ini_lines`]) and the startup autotune log (via
/// [`Self::summary_line`]).
#[derive(Debug, Clone)]
pub struct AutoTune {
    /// Detected cgroup CPU quota in CPU units (`None` = unlimited/not-cgrouped).
    pub cpu_quota: Option<f64>,
    /// Detected memory budget in bytes (`None` = nothing detectable).
    pub mem_budget: Option<u64>,
    /// Where the memory figure came from.
    pub mem_source: MemorySource,
    /// Effective concurrency driving the per-request `memory_limit` split.
    pub concurrency: usize,
    /// Where the concurrency came from.
    pub concurrency_source: ConcurrencySource,
    /// Whether this is the dev-mode profile (vs serve).
    pub dev_mode: bool,
    /// Whether `[server] sites_dir` is set (multi-tenant vhosting) — shapes
    /// the `opcache.jit` default and its startup log line.
    pub multi_tenant: bool,
    /// Resolved `opcache.validate_timestamps`.
    pub validate_timestamps: TunedValue<bool>,
    /// Resolved `opcache.revalidate_freq` (only present when explicitly set).
    pub revalidate_freq: Option<TunedValue<u32>>,
    /// Resolved `opcache.memory_consumption` (MB).
    pub memory_consumption: TunedValue<u32>,
    /// Resolved `opcache.interned_strings_buffer` (MB).
    pub interned_strings_buffer: TunedValue<u32>,
    /// Resolved `opcache.jit` mode (see [`PhpConfig::opcache_jit`] for the
    /// shaped default). [`Origin::Default`] means no line is emitted (dev
    /// mode with the knob absent) and PHP's own defaults keep the JIT off.
    pub jit: TunedValue<JitMode>,
    /// Why [`Self::jit`] resolved the way it did — drives the dedicated
    /// startup log line ([`Self::jit_line`]).
    pub jit_reason: JitReason,
    /// Resolved `opcache.jit_buffer_size` (MB). Guaranteed non-zero-capable
    /// (derived) whenever [`Self::jit`] is on, unless the operator explicitly
    /// pinned `opcache_jit_buffer_size = 0` (see [`Self::jit_warning`]).
    pub jit_buffer_size: TunedValue<u32>,
    /// Resolved `opcache.max_accelerated_files`.
    pub max_accelerated_files: TunedValue<u32>,
    /// Resolved per-request `memory_limit` string.
    pub memory_limit: TunedValue<String>,
    /// Resolved `realpath_cache_size` string.
    pub realpath_cache_size: TunedValue<String>,
    /// Resolved `realpath_cache_ttl` (seconds).
    pub realpath_cache_ttl: TunedValue<u32>,
    /// Resolved `zend.assertions`.
    pub zend_assertions: TunedValue<i8>,
}

impl AutoTune {
    /// The ini `(key, value)` pairs to write, before user `ini_overrides`.
    ///
    /// `opcache.validate_timestamps` is always emitted (its default is
    /// mode-dependent, not a PHP stock value), and so is `memory_limit` (its
    /// bottom tier is the `[php] memory_limit` field, not a PHP stock value).
    /// Every other tunable is emitted only when its origin is
    /// [`Origin::Explicit`] or [`Origin::Derived`]; values left at the PHP
    /// stock default are omitted so the engine default applies and dev-mode
    /// php.ini stays minimal.
    #[must_use]
    pub fn ini_lines(&self) -> Vec<(String, String)> {
        let mut lines: Vec<(String, String)> = Vec::new();

        // Always emit: the "default" here is the mode-appropriate value.
        lines.push((
            "opcache.validate_timestamps".to_string(),
            if self.validate_timestamps.value { "1" } else { "0" }.to_string(),
        ));
        if let Some(freq) = &self.revalidate_freq {
            lines.push(("opcache.revalidate_freq".to_string(), freq.value.to_string()));
        }

        // Windows only: give this process a PRIVATE OPcache shared-memory
        // namespace, so ePHPm always takes the segment-*create* path and never
        // the cross-process *reattach* path.
        //
        // PHP's Windows SHM backend names its section object
        //   ZendOPcache.SharedMemoryArea@<md5(user + opcache.cache_id)>
        //                               @<sapi_name>@<zend_system_id><size_hex>
        // (`shared_alloc_win32.c`, `create_name_with_username`) in the
        // per-session object namespace. Any second process computing the same
        // name therefore *reattaches* to the first one's segment instead of
        // creating its own. Reattach then demands that `execute_ex` sit at the
        // identical address in both images — cached op_arrays store absolute
        // opcode-handler pointers into the loaded image — and refuses when it
        // has moved:
        //
        //     execute_ex_moved = (void *)execute_ex != execute_ex_base;
        //
        // Two ePHPm images at different paths get different ASLR bases, so the
        // second one fails that check and PHP calls `zend_accel_error(
        // ACCEL_LOG_FATAL, "Opcode handlers are unusable due to ASLR…")`, which
        // `exit(-2)`s the process from inside `php_module_startup` — the server
        // dies at launch having served nothing (issue #362). Because the size is
        // part of the object name, this presented as a size lottery: whichever
        // `opcache.memory_consumption` collided with an already-running
        // instance was fatal while every other size worked.
        //
        // A per-process `cache_id` makes the name unique, so the collision
        // cannot occur. Nothing is lost: ePHPm is a single multi-threaded (ZTS)
        // process that never forks workers, so it had no use for a shared
        // segment, and this is exactly how it already behaves on Unix, where
        // cross-process reattachment does not exist at all
        // (`ZEND_OPCACHE_SHM_REATTACHMENT` is Windows-only).
        //
        // Emitted before `ini_overrides`, so an operator who genuinely wants a
        // shared segment can still pin their own `opcache.cache_id`.
        if cfg!(windows) {
            lines.push(("opcache.cache_id".to_string(), format!("ephpm-{}", process::id())));
        }

        // Emit a `<key>=<value>` line only when the value is pinned or derived.
        let mut push_if_set = |key: &str, tv_origin: Origin, value: String| {
            if tv_origin != Origin::Default {
                lines.push((key.to_string(), value));
            }
        };

        push_if_set(
            "opcache.memory_consumption",
            self.memory_consumption.origin,
            format!("{}", self.memory_consumption.value),
        );
        push_if_set(
            "opcache.interned_strings_buffer",
            self.interned_strings_buffer.origin,
            format!("{}", self.interned_strings_buffer.value),
        );
        // `opcache.jit` — emitted whenever resolved (explicit or shaped).
        // Emitting the `disable` default explicitly is load-bearing: PHP
        // ≤8.3's stock `opcache.jit` is `tracing`, so once a jit_buffer_size
        // line is present (it always is in serve mode), omitting this line
        // would silently ENABLE the JIT on those versions.
        push_if_set("opcache.jit", self.jit.origin, self.jit.value.as_ini().to_string());
        push_if_set(
            "opcache.jit_buffer_size",
            self.jit_buffer_size.origin,
            // PHP accepts a bare MB integer for jit_buffer_size as bytes, so
            // append the M suffix explicitly.
            format!("{}M", self.jit_buffer_size.value),
        );
        push_if_set(
            "opcache.max_accelerated_files",
            self.max_accelerated_files.origin,
            format!("{}", self.max_accelerated_files.value),
        );
        // `memory_limit` is emitted unconditionally, unlike every other
        // tunable above. Its bottom resolution tier is the `[php] memory_limit`
        // field, which serde always populates (defaulting to `128M`) and which
        // an operator may have pinned — it is *not* a PHP stock value the
        // engine would apply on its own. Routing it through `push_if_set`
        // dropped the line whenever the origin came out `Origin::Default`,
        // which is exactly the case where the operator's own value lives
        // there: dev mode (no derivation at all) and serve mode on
        // macOS/Windows (no detectable memory budget). PHP then fell back to
        // its own compiled default and the configured value vanished.
        // Passing a non-`Default` origin is what forces emission; a bare
        // `lines.push` here cannot compile, because `push_if_set` holds a
        // mutable borrow of `lines` that is still live for the calls below.
        push_if_set("memory_limit", Origin::Explicit, self.memory_limit.value.clone());
        push_if_set(
            "realpath_cache_size",
            self.realpath_cache_size.origin,
            self.realpath_cache_size.value.clone(),
        );
        push_if_set(
            "realpath_cache_ttl",
            self.realpath_cache_ttl.origin,
            format!("{}", self.realpath_cache_ttl.value),
        );
        push_if_set(
            "zend.assertions",
            self.zend_assertions.origin,
            format!("{}", self.zend_assertions.value),
        );

        lines
    }

    /// A single compact, human-readable summary line for the startup INFO log.
    ///
    /// A `*` after a value marks it as explicitly pinned by config (vs derived
    /// or defaulted), so operators can see at a glance what they overrode.
    #[must_use]
    pub fn summary_line(&self) -> String {
        let mode = if self.dev_mode { "dev" } else { "serve" };
        let cpu = self.cpu_quota.map_or_else(|| "unlimited".to_string(), |q| format!("{q:.2}"));
        let mem =
            self.mem_budget.map_or_else(|| "unknown".to_string(), |b| format!("{}MiB", b / MIB));
        // `off (php default)` = no opcache.jit line emitted at all (dev mode,
        // knob absent) — PHP's own defaults keep the JIT off.
        let jit_state = if self.jit.origin == Origin::Default {
            "jit=off (php default)".to_string()
        } else {
            format!("jit={}{}", self.jit.value.as_ini(), self.jit.origin.marker())
        };
        format!(
            "autotune ({mode}): cpu_quota={cpu} mem={mem} ({}) -> concurrency={}[{}] \
             opcache.memory_consumption={}MB{} memory_limit={}{} interned={}MB{} \
             jit_buffer={}MB{} ({jit_state}) max_files={}{} realpath={}{}/ttl={}{} \
             validate_timestamps={}{} assertions={}{}",
            self.mem_source.label(),
            self.concurrency,
            self.concurrency_source.label(),
            self.memory_consumption.value,
            self.memory_consumption.origin.marker(),
            self.memory_limit.value,
            self.memory_limit.origin.marker(),
            self.interned_strings_buffer.value,
            self.interned_strings_buffer.origin.marker(),
            self.jit_buffer_size.value,
            self.jit_buffer_size.origin.marker(),
            self.max_accelerated_files.value,
            self.max_accelerated_files.origin.marker(),
            self.realpath_cache_size.value,
            self.realpath_cache_size.origin.marker(),
            self.realpath_cache_ttl.value,
            self.realpath_cache_ttl.origin.marker(),
            u8::from(self.validate_timestamps.value),
            self.validate_timestamps.origin.marker(),
            self.zend_assertions.value,
            self.zend_assertions.origin.marker(),
        )
    }

    /// The dedicated startup INFO line stating the JIT state **and why** —
    /// the JIT default is shaped (mode-dependent), so it must never be
    /// silent. Companion to [`Self::summary_line`], same pattern as the
    /// timestamp-validation contract lines in the CLI.
    #[must_use]
    pub fn jit_line(&self) -> String {
        match self.jit_reason {
            JitReason::Explicit => format!(
                "opcache JIT {} ([php] opcache_jit set explicitly)",
                if self.jit.value.is_on() {
                    format!("ON ({})", self.jit.value.as_ini())
                } else {
                    "OFF".to_string()
                }
            ),
            JitReason::MultiTenant => "opcache JIT OFF — multi-tenant default (sites_dir set): \
                 per-vhost OPcache invalidation never reclaims JIT buffer, so deploy churn \
                 would silently exhaust it; set [php] opcache_jit = \"tracing\" to override"
                .to_string(),
            JitReason::WorkerMode => "opcache JIT OFF — worker-mode default ([php] mode = \
                 \"worker\"); set [php] opcache_jit = \"tracing\" to opt in"
                .to_string(),
            JitReason::TracingJitBug => "opcache JIT OFF — default since #365: PHP's tracing \
                 JIT (8.5.5+, and 8.4.24+) reads a freed op_array when it compiles a side \
                 trace in a later request and kills the process — no PHP error, no log line \
                 (php-src PR 21710, still open; reproduces on stock php too, on Linux and \
                 Windows alike). Set [php] opcache_jit = \"function\" for the unaffected JIT \
                 mode, or \"tracing\" to accept the risk"
                .to_string(),
            JitReason::Dev => {
                "opcache JIT OFF (dev mode default; PHP's own defaults apply)".to_string()
            }
        }
    }

    /// A startup WARN for JIT configurations that work but carry a documented
    /// operational hazard. `None` when there is nothing to warn about.
    ///
    /// - JIT explicitly enabled in multi-tenant mode: per-vhost
    ///   `opcache_invalidate` never reclaims JIT buffer (measured), so every
    ///   deploy leaks buffer until the JIT silently stops compiling; only a
    ///   full `opcache_reset` (disabled by the hardening preset) reclaims it.
    /// - JIT enabled with an explicitly pinned `opcache_jit_buffer_size = 0`:
    ///   the JIT will never compile anything.
    #[must_use]
    pub fn jit_warning(&self) -> Option<String> {
        if !self.jit.value.is_on() || self.jit.origin != Origin::Explicit {
            return None;
        }
        if self.jit_buffer_size.value == 0 {
            return Some(
                "[php] opcache_jit is on but opcache_jit_buffer_size = 0 — the JIT has no \
                 buffer and will never compile anything"
                    .to_string(),
            );
        }
        if self.jit.value == JitMode::Tracing {
            return Some(
                "[php] opcache_jit = \"tracing\": PHP's tracing JIT (8.4.24+ / 8.5.5+) \
                 dereferences a freed op_array when it compiles a side trace in a later \
                 request, killing the process with no PHP error and nothing in the ePHPm \
                 log. A stock Laravel app dies after 3 requests on Windows; on Linux it \
                 takes 2 requests once any class links against a parent that is not in \
                 OPcache SHM (an eval()-defined or non-cached parent — mock/proxy \
                 generators and a full OPcache both do it). Upstream php-src PR 21710 is \
                 open. Use opcache_jit = \"function\" (never builds traces, unaffected) \
                 unless you have measured that your workload survives"
                    .to_string(),
            );
        }
        if self.multi_tenant {
            return Some(format!(
                "[php] opcache_jit = \"{}\" with sites_dir set: per-vhost OPcache \
                 invalidation does NOT reclaim JIT buffer, so each deploy permanently \
                 consumes some of the {}MB jit_buffer_size until the JIT silently stops \
                 compiling new code; only a restart (or full opcache_reset) reclaims it. \
                 Watch ephpm_opcache_jit_buffer_free_bytes — note the multi-tenant \
                 hardening preset removes the OPcache status API the gauge samples \
                 unless [opcache] cluster_invalidation keeps it open",
                self.jit.value.as_ini(),
                self.jit_buffer_size.value
            ));
        }
        None
    }

    /// A startup WARN when an operator has explicitly pinned an
    /// `opcache.memory_consumption` above the platform ceiling on Windows.
    ///
    /// The explicit value is still honoured verbatim — [`opcache_shm_ceiling_mb`]
    /// bounds only the *derived* value. This warns because the Windows failure
    /// mode is unusually harsh: the segment is pagefile-backed and charged
    /// against the system commit limit in full at startup, and if PHP cannot
    /// create it the engine calls `zend_accel_error(ACCEL_LOG_FATAL, …)`, which
    /// `exit(-2)`s the process from inside `php_module_startup`. There is no
    /// return value to inspect and no way to fall back to a smaller size in
    /// process, so the only useful thing ePHPm can do is say so in advance.
    ///
    /// Returns `None` on Unix, where the mapping is anonymous and lazily
    /// committed and a large explicit value is unremarkable.
    #[must_use]
    pub fn shm_warning(&self) -> Option<String> {
        if !cfg!(windows) || self.memory_consumption.origin != Origin::Explicit {
            return None;
        }
        let ceiling = opcache_shm_ceiling_mb();
        if self.memory_consumption.value <= ceiling {
            return None;
        }
        Some(format!(
            "[php] opcache_memory_consumption = {} exceeds the {}MB ePHPm derives on Windows. \
             The Windows OPcache segment is pagefile-backed and its full size is charged against \
             the system commit limit at startup; if that reservation fails, PHP aborts the \
             process (exit -2) from module startup rather than starting without OPcache. Lower \
             it if ePHPm fails to start.",
            self.memory_consumption.value, ceiling
        ))
    }
}

fn default_sqlite_path() -> String {
    "ephpm.db".to_string()
}

fn default_sqlite_engine() -> String {
    "turso".to_string()
}

fn default_sqlite_max_open_dbs() -> usize {
    256
}

fn default_sqlite_mysql_listen() -> String {
    "127.0.0.1:3306".to_string()
}

fn default_mysql_wire_enabled() -> bool {
    true
}

fn default_replication_role() -> String {
    "auto".to_string()
}

/// Clustering configuration (`[cluster]`).
///
/// Enables gossip-based peer discovery using the SWIM protocol.
#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct ClusterConfig {
    /// Enable gossip-based clustering.
    #[serde(default)]
    pub enabled: bool,

    /// Gossip UDP listen address.
    #[serde(default = "default_cluster_bind")]
    pub bind: String,

    /// Seed node addresses for initial cluster join.
    #[serde(default)]
    pub join: Vec<String>,

    /// Shared secret for cluster transport security.
    ///
    /// When set, all inter-node traffic (gossip UDP and the KV TCP data
    /// plane) is authenticated and encrypted with ChaCha20-Poly1305
    /// keys derived from this secret via HKDF-SHA256. Nodes without the
    /// matching secret cannot join, read, or inject traffic.
    ///
    /// Any high-entropy string works (e.g. `openssl rand -base64 32`).
    ///
    /// When empty, clustering refuses to start unless
    /// [`allow_insecure_no_auth`](Self::allow_insecure_no_auth) is set to
    /// `true`. This is a fail-closed guard: an empty secret means the
    /// gossip transport and the KV TCP data plane run in unauthenticated
    /// plaintext, letting any host on the cluster network forge KV writes
    /// (sessions, rate-limit counters, ACME/OPcache keys).
    #[serde(default)]
    pub secret: String,

    /// Explicitly permit running the cluster without an authenticating
    /// [`secret`](Self::secret).
    ///
    /// Default `false`. When `false` and clustering is enabled with an
    /// empty `secret`, startup fails closed with an actionable error. Set
    /// this to `true` only on a fully trusted private network (VPC,
    /// WireGuard, Tailscale) where every host with access to the gossip
    /// and KV data-plane ports is trusted; a loud warning is still logged.
    /// Not recommended.
    #[serde(default)]
    pub allow_insecure_no_auth: bool,

    /// Unique node identifier. Auto-generated if empty.
    #[serde(default)]
    pub node_id: String,

    /// Cluster identifier. Nodes with different cluster IDs ignore each other.
    #[serde(default = "default_cluster_id")]
    pub cluster_id: String,

    /// KV clustering settings.
    #[serde(default)]
    pub kv: ClusterKvConfig,

    /// Cluster channel settings — the multiplexed, authenticated
    /// data-plane listener used by opt-in cluster features (Turso CDC
    /// replication today; snapshot bootstrap and watermark sync in
    /// future phases).
    ///
    /// The channel listener is **only bound when at least one feature
    /// asks for it** — a config that ships no channel-using feature
    /// produces zero new sockets, zero task spawns, and zero startup
    /// log lines above `debug!`. This is the "opt-in transport"
    /// contract; adding this block to your config is not itself an
    /// opt-in.
    #[serde(default)]
    pub channel: ClusterChannelConfig,
}

impl Default for ClusterConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bind: default_cluster_bind(),
            join: Vec::new(),
            secret: String::new(),
            allow_insecure_no_auth: false,
            node_id: String::new(),
            cluster_id: default_cluster_id(),
            kv: ClusterKvConfig::default(),
            channel: ClusterChannelConfig::default(),
        }
    }
}

/// Cluster channel configuration (`[cluster.channel]`).
///
/// The cluster channel is a single, authenticated, `yamux`-multiplexed
/// TCP listener that opt-in cluster features share (Turso CDC
/// replication today; snapshot bootstrap and watermark sync reserved).
///
/// **Lazy bind contract:** the listener is only started when at least
/// one registered channel feature is enabled on this node. A config
/// that ships no such feature produces zero new sockets and zero
/// startup log noise above `debug!`. Adding this block to your config
/// is not itself an opt-in — a feature elsewhere must ask for it.
#[derive(Debug, Deserialize, Clone, Default)]
#[serde(deny_unknown_fields)]
pub struct ClusterChannelConfig {
    /// Listen address for the cluster channel TCP listener.
    ///
    /// When unset (the default) the address is derived at runtime as
    /// `<cluster.bind IP>:<cluster.bind port + 2>` — `+ 2` and not
    /// `+ 1` because the KV data plane already claims `gossip + 1`
    /// (7947 with default ports). With defaults the channel lands on
    /// 7948, so operators who exposed the gossip port only have to
    /// remember one small port range. Set this explicitly to override.
    ///
    /// Ignored (parsed but not acted upon) when no channel feature is
    /// enabled — see the [`ClusterChannelConfig`] type docs.
    #[serde(default)]
    pub listen: Option<String>,

    /// Shared secret for the cluster channel handshake and stream
    /// framing.
    ///
    /// When unset (the default), the channel falls back to
    /// `[cluster] secret` (the same secret used to authenticate gossip
    /// and the KV data plane). A distinct HKDF domain
    /// (`ephpm-cluster-channel-v1`) is used to derive the channel key
    /// so ciphertexts are never valid across planes.
    ///
    /// The channel refuses to bind when no secret is available (fail
    /// closed): setting `[cluster] secret` — or explicitly setting
    /// this field — is a prerequisite for any channel feature.
    #[serde(default)]
    pub secret: Option<String>,
}

impl ClusterConfig {
    /// Whether clustering may start given the current security settings.
    ///
    /// Returns an error (fail closed) when clustering is enabled with an
    /// empty [`secret`](Self::secret) and
    /// [`allow_insecure_no_auth`](Self::allow_insecure_no_auth) is
    /// `false`. An empty secret means the gossip transport and the KV TCP
    /// data plane run unauthenticated, so any host on the cluster network
    /// can forge KV writes. The error message tells the operator how to
    /// fix it.
    ///
    /// This is a no-op (returns `Ok(())`) when clustering is disabled, so
    /// single-node deployments are never affected.
    ///
    /// # Errors
    ///
    /// Returns an error if `enabled` is `true`, `secret` is empty, and
    /// `allow_insecure_no_auth` is `false`.
    pub fn ensure_secure(&self) -> Result<(), String> {
        if self.enabled && self.secret.is_empty() && !self.allow_insecure_no_auth {
            return Err(
                "[cluster] enabled = true but no [cluster] secret is set: gossip and the KV \
                 data plane would run as unauthenticated plaintext, letting any host on the \
                 cluster network forge KV writes (sessions, rate limits, ACME/OPcache keys). \
                 Set [cluster] secret (e.g. `openssl rand -base64 32`), or explicitly set \
                 [cluster] allow_insecure_no_auth = true to run clustering without \
                 authentication -- NOT recommended."
                    .to_string(),
            );
        }
        Ok(())
    }
}

/// KV clustering configuration (`[cluster.kv]`).
#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct ClusterKvConfig {
    /// Maximum value size (bytes) for the gossip tier.
    #[serde(default = "default_small_key_threshold")]
    pub small_key_threshold: usize,

    /// Number of copies kept for each large (data-plane) key.
    ///
    /// A large key lives on its primary owner (`hash(key) % alive_nodes`)
    /// plus the next `replication_factor - 1` distinct nodes on the
    /// sorted alive-node ring. The factor is clamped to the number of
    /// alive nodes, so a value larger than the cluster size simply keeps
    /// one copy per node (never an error). `1` disables replication
    /// (single owner copy). Default `2`.
    ///
    /// Replication is write-time only: a node that was down during a
    /// write does not receive the key until it is rewritten or
    /// fetched-through. Small (gossip-tier) values ignore this setting —
    /// they are always replicated to every node.
    #[serde(default = "default_replication_factor")]
    pub replication_factor: usize,

    /// How large-key replica writes propagate (`"async"` or `"sync"`).
    ///
    /// - `"async"` (default): the client write returns as soon as the
    ///   primary copy is written; the remaining replicas are updated in
    ///   the background (fire-and-forget, failures logged).
    /// - `"sync"`: the write also awaits every *reachable* replica
    ///   before returning (best-effort, read-your-writes durability
    ///   against live peers). A replica that is down is logged but does
    ///   not fail the write — this is not a quorum/consensus protocol.
    ///
    /// Case-insensitive. Any other value is rejected by [`Config::validate`]
    /// at startup — it used to be treated as `"async"` silently, so a typo'd
    /// `"synch"` quietly dropped the durability the operator asked for.
    #[serde(default = "default_replication_mode")]
    pub replication_mode: String,

    /// Enable hot key local caching.
    #[serde(default = "default_hot_key_cache")]
    pub hot_key_cache: bool,

    /// Remote fetches before promoting to cache.
    #[serde(default = "default_hot_key_threshold")]
    pub hot_key_threshold: u32,

    /// Time window (seconds) for counting remote fetches.
    #[serde(default = "default_hot_key_window_secs")]
    pub hot_key_window_secs: u64,

    /// Max age (seconds) of cached hot-key values.
    #[serde(default = "default_hot_key_local_ttl_secs")]
    pub hot_key_local_ttl_secs: u64,

    /// Memory budget for hot-key cache (e.g. `"64MB"`).
    #[serde(default = "default_hot_key_max_memory")]
    pub hot_key_max_memory: String,

    /// TCP listen port for the KV data plane.
    ///
    /// Used to fetch large values from the owner node when they exceed
    /// the gossip tier threshold. Binds on `<[cluster] bind IP>:{port}` and
    /// is advertised to peers over gossip, so each node may use its own
    /// port.
    ///
    /// Default: `7947`.
    #[serde(default = "default_kv_data_port")]
    pub data_port: u16,

    /// How often (seconds) a node reconciles its large (data-plane) tier
    /// copies against the current replica set — the large-tier anti-entropy
    /// pass (#632). `0` disables it.
    ///
    /// Large values are replicated to their replica set at write time only,
    /// and nothing rebalances them afterwards. Two kinds of local copy drift
    /// stale as a result: an **origin** copy (the writing node keeps its own
    /// copy whether or not it is a replica) and an **ex-replica** copy (a
    /// node that was a replica under an older membership). Both keep serving
    /// a superseded value until a gossip delete marker arrives — seconds on a
    /// long-running node, minutes on a freshly restarted one.
    ///
    /// Each pass walks this node's local large values and, for every one,
    /// acts only on proof. A copy this node no longer owns is **dropped** only
    /// when a reachable replica reports a *real* stamp strictly newer than it
    /// (readers then fetch through), or — for a snapshot-restored copy of
    /// unknown order — when a replica holds it with any real stamp; a copy
    /// strictly newer than the replica set is **pushed** to it to repair the
    /// divergence. A copy this node *does* own is **refreshed** from a
    /// co-replica holding a strictly newer stamp (newest-stamp-wins). Small
    /// (gossip-tier) values are unaffected — chitchat already converges them.
    ///
    /// # Interaction with the applied-map horizon
    ///
    /// Ordering stamps are pruned after `APPLIED_HORIZON` (10 minutes), so a
    /// large value not written in that window has no local stamp and a replica
    /// reports it with none. Anti-entropy treats an absent/zero stamp as "cannot
    /// order" and **keeps** the copy — it never drops a copy it cannot prove is
    /// superseded by a real newer stamp (nor a broadcast value, which carries
    /// the same stamp on every node). The practical effect is that anti-entropy
    /// reclaims copies that drifted within the last ~10 minutes; older stale
    /// copies are left for the gossip delete marker, never dropped on a guess.
    ///
    /// `0` disables the pass. A non-zero value must be at least
    /// [`MIN_ANTI_ENTROPY_INTERVAL_SECS`] seconds (a smaller interval would run
    /// back-to-back full scans); [`Config::validate`] rejects anything between.
    ///
    /// Default: `300` (5 minutes).
    #[serde(default = "default_anti_entropy_interval_secs")]
    pub anti_entropy_interval_secs: u64,
}

impl Default for ClusterKvConfig {
    fn default() -> Self {
        Self {
            small_key_threshold: default_small_key_threshold(),
            replication_factor: default_replication_factor(),
            replication_mode: default_replication_mode(),
            hot_key_cache: default_hot_key_cache(),
            hot_key_threshold: default_hot_key_threshold(),
            hot_key_window_secs: default_hot_key_window_secs(),
            hot_key_local_ttl_secs: default_hot_key_local_ttl_secs(),
            hot_key_max_memory: default_hot_key_max_memory(),
            data_port: default_kv_data_port(),
            anti_entropy_interval_secs: default_anti_entropy_interval_secs(),
        }
    }
}

/// OPcache clustering configuration (`[opcache]`).
///
/// Governs the cluster-wide invalidation watcher that fires when the KV key
/// `opcache:version:<vhost>` changes. See
/// `site/content/roadmap/opcache-clustering.md` for the design.
#[derive(Debug, Default, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct OpcacheConfig {
    /// Watch the KV store for cluster-wide invalidation events.
    ///
    /// When enabled, every PHP request checks `opcache:version:<vhost>` before
    /// executing. If the version has advanced since the last invalidation on
    /// this node, `opcache_invalidate()` is called for every cached script
    /// under the vhost's document root before the request runs.
    ///
    /// The KV lookup is an in-process `DashMap::get` — sub-microsecond — so the
    /// per-request overhead is negligible.
    ///
    /// Default resolution (see [`OpcacheConfig::effective_cluster_invalidation`]):
    /// - `Some(true)` / `Some(false)` — explicit value from TOML
    /// - `None` — defaults to `true` when `[cluster] enabled = true`,
    ///   `false` otherwise (single-node: `ephpm cache reset` is the right
    ///   interface).
    ///
    /// **Applies to fpm mode only.** In worker mode
    /// (`[php] mode = "worker"`), the watcher is not currently invoked — the
    /// framework holds compiled bytecode in the booted process and cluster
    /// invalidation of a worker's OPcache is a future phase. Startup emits a
    /// WARN when `cluster_invalidation` resolves to true under worker mode so
    /// the no-op is never silent.
    #[serde(default)]
    pub cluster_invalidation: Option<bool>,
}

impl OpcacheConfig {
    /// Resolve the effective `cluster_invalidation` setting.
    ///
    /// `None` means "auto": on when clustering is enabled, off otherwise.
    #[must_use]
    pub fn effective_cluster_invalidation(&self, cluster_enabled: bool) -> bool {
        self.cluster_invalidation.unwrap_or(cluster_enabled)
    }
}

fn default_shed_after_ms() -> u64 {
    // No grace window. The admission queue a shed decision looks at
    // (`queue_depth`) is already a buffer, so "full" already means saturated —
    // waiting on top of it is the backpressure-into-client-timeout behaviour
    // issue #301 is about. Operators who want a burst absorber set this
    // explicitly.
    0
}

fn default_php_mode() -> PhpMode {
    PhpMode::PerRequest
}

fn default_admission() -> AdmissionPolicy {
    // FIFO-fair is the shipped behaviour since PR #443: strict arrival order,
    // no multi-lap starvation tail, throughput measured unchanged.
    AdmissionPolicy::Fifo
}

fn default_crash_containment() -> bool {
    // OFF. Recovering from a SIGSEGV is only defensible for one narrow fault
    // class, and it is not free: the recovered thread's Zend context is
    // abandoned (a bounded leak) and PHP module shutdown must be skipped at
    // process exit. An operator opts into that trade knowingly, per deployment
    // — it is never the default.
    false
}

/// Lower clamp bound for a *derived* `[php] concurrency`.
///
/// Never 1: a 1-thread pool deadlocks a PHP loopback subrequest — the caller
/// holds the only execution slot while waiting for a response that needs that
/// same slot (issue #461). `--cpus 1` containers are common, so the quota
/// derivation must not silently produce the deadlock-capable value. An
/// *explicit* `concurrency = 1` is honoured (the operator has asserted no
/// loopback subrequests happen).
pub const MIN_DERIVED_CONCURRENCY: usize = 2;

/// Upper clamp bound for a *derived* `[php] concurrency`. Beyond ~32 PHP
/// threads the marginal thread costs more in memory and contention than it
/// returns; hosts with more cores opt in explicitly.
pub const MAX_DERIVED_CONCURRENCY: usize = 32;

/// Where the effective `[php] concurrency` came from — surfaced for structured
/// logging at pool startup so operators can see why N threads were chosen.
#[derive(Debug, Clone, Copy)]
pub enum ConcurrencySource {
    /// The user set `concurrency = N` explicitly.
    Explicit,
    /// Derived from a container/cgroup CPU quota, clamped `[2, 32]`.
    CgroupQuota {
        /// Raw quota in CPU units (0.25 for a 25%-of-one-core limit).
        quota_cpus: f64,
        /// `ceil(quota_cpus)` before the `[2, 32]` clamp. When this is below
        /// the effective value the clamp raised it — logged at INFO so an
        /// operator on a 1-CPU box understands why they got 2 threads (#461).
        unclamped: usize,
    },
    /// Derived from host parallelism, clamped `[2, 32]`.
    HostParallelism {
        /// Detected host parallelism before clamping.
        cpus: usize,
    },
}

impl ConcurrencySource {
    /// A short label suitable for a `tracing` field.
    #[must_use]
    pub fn label(&self) -> &'static str {
        match self {
            Self::Explicit => "explicit",
            Self::CgroupQuota { .. } => "cgroup_quota",
            Self::HostParallelism { .. } => "host_parallelism",
        }
    }
}

/// Pure concurrency derivation — the single resolution used by both execution
/// modes. Separated from [`PhpConfig::effective_concurrency_with_source`] (its
/// only production caller, which feeds in the real cgroup quota and host
/// parallelism) so the derivation is unit-testable with injected values on
/// every platform, including the Linux-only cgroup path.
///
/// Order: an explicit value wins as-is (even `1` — see
/// [`MIN_DERIVED_CONCURRENCY`]); else `ceil(cgroup quota)` clamped `[2, 32]`;
/// else host parallelism clamped `[2, 32]`. Never returns `0`, and never
/// *derives* `1` (#461).
fn derive_concurrency(
    explicit: usize,
    cgroup_quota: Option<f64>,
    host_cpus: usize,
) -> (usize, ConcurrencySource) {
    if explicit > 0 {
        return (explicit, ConcurrencySource::Explicit);
    }
    if let Some(quota_cpus) = cgroup_quota {
        // Round up so a 1.5 quota gives 2. ceil().max(1.0) is always >= 1.0
        // and bounded by the small quotas real containers use, so the cast is
        // sign- and range-safe. The clamp then enforces the deadlock-safe
        // floor of 2 (#461) and the 32-thread ceiling.
        #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
        let unclamped = quota_cpus.ceil().max(1.0) as usize;
        return (
            unclamped.clamp(MIN_DERIVED_CONCURRENCY, MAX_DERIVED_CONCURRENCY),
            ConcurrencySource::CgroupQuota { quota_cpus, unclamped },
        );
    }
    (
        host_cpus.clamp(MIN_DERIVED_CONCURRENCY, MAX_DERIVED_CONCURRENCY),
        ConcurrencySource::HostParallelism { cpus: host_cpus },
    )
}

/// Read the cgroup CPU quota (v2 preferred, v1 fallback). Returns the quota in
/// CPU units — `Some(0.25)` for a 25%-of-one-core limit, `None` when no quota
/// is set (`cpu.max = "max"`), when not running under a cgroup, or on
/// non-Linux platforms.
#[cfg(target_os = "linux")]
fn read_cgroup_cpu_quota() -> Option<f64> {
    // cgroup v2: /sys/fs/cgroup/cpu.max = "<quota> <period>" or "max <period>".
    if let Ok(s) = std::fs::read_to_string("/sys/fs/cgroup/cpu.max") {
        return parse_cgroup_v2_cpu_max(&s);
    }
    // cgroup v1: quota_us == -1 means unlimited.
    let quota = std::fs::read_to_string("/sys/fs/cgroup/cpu/cpu.cfs_quota_us").ok()?;
    let period = std::fs::read_to_string("/sys/fs/cgroup/cpu/cpu.cfs_period_us").ok()?;
    parse_cgroup_v1_cpu(&quota, &period)
}

/// Non-Linux: no cgroup CPU quota concept — always fall back to host cores.
#[cfg(not(target_os = "linux"))]
fn read_cgroup_cpu_quota() -> Option<f64> {
    None
}

/// Parse the two-word cgroup v2 `cpu.max` contents, e.g. `"25000 100000"` or
/// `"max 100000"`. Returns `Some(quota / period)` in CPU units, or `None` if
/// unlimited / malformed / period == 0.
///
/// Compiled everywhere so the unit tests (which run on Windows/macOS CI) can
/// exercise it against literal strings without touching a real cgroupfs.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn parse_cgroup_v2_cpu_max(contents: &str) -> Option<f64> {
    let line = contents.lines().next()?.trim();
    let mut parts = line.split_ascii_whitespace();
    let quota_str = parts.next()?;
    let period_str = parts.next()?;
    if quota_str.eq_ignore_ascii_case("max") {
        return None;
    }
    let quota: u64 = quota_str.parse().ok()?;
    let period: u64 = period_str.parse().ok()?;
    if period == 0 {
        return None;
    }
    #[allow(clippy::cast_precision_loss)]
    Some(quota as f64 / period as f64)
}

/// Parse the cgroup v1 quota/period pair. `-1` in `cpu.cfs_quota_us` means
/// unlimited (returns `None`).
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn parse_cgroup_v1_cpu(quota_raw: &str, period_raw: &str) -> Option<f64> {
    let quota: i64 = quota_raw.trim().parse().ok()?;
    let period: u64 = period_raw.trim().parse().ok()?;
    if quota <= 0 || period == 0 {
        return None;
    }
    #[allow(clippy::cast_precision_loss, clippy::cast_sign_loss)]
    Some(quota as u64 as f64 / period as f64)
}

/// Where the memory figure used for autotuning came from — surfaced in the
/// startup log so operators can see whether ePHPm read a real container limit
/// or fell back to total host memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemorySource {
    /// A cgroup **v2** `memory.max` limit (bytes).
    CgroupV2,
    /// A cgroup **v1** `memory.limit_in_bytes` limit (bytes).
    CgroupV1,
    /// A **Windows job-object** memory limit (`JOB_OBJECT_LIMIT_JOB_MEMORY` /
    /// `JOB_OBJECT_LIMIT_PROCESS_MEMORY`) — the closest Windows analogue of a
    /// cgroup limit. Only reported when it is strictly below physical RAM.
    JobObject,
    /// No container limit — total physical system memory is used instead
    /// (`/proc/meminfo` `MemTotal` on Linux, `GlobalMemoryStatusEx`'s
    /// `ullTotalPhys` on Windows).
    SystemTotal,
    /// Neither a container limit nor a readable system total — nothing to
    /// derive from, so memory-shaped tunables keep their PHP-stock defaults.
    /// This is the only outcome on platforms with no probe (macOS today).
    Unknown,
}

impl MemorySource {
    /// A short label suitable for a `tracing` field / the autotune summary.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::CgroupV2 => "cgroup v2",
            Self::CgroupV1 => "cgroup v1",
            Self::JobObject => "job-object",
            Self::SystemTotal => "system-total",
            Self::Unknown => "unknown",
        }
    }
}

/// Detect the memory budget (in bytes) to size PHP/OPcache against, plus where
/// the figure came from.
///
/// Resolution order (Linux):
/// 1. cgroup **v2** `/sys/fs/cgroup/memory.max` (a real container limit).
/// 2. cgroup **v1** `/sys/fs/cgroup/memory/memory.limit_in_bytes`.
/// 3. `/proc/meminfo` `MemTotal` (total host memory — no container limit).
///
/// Resolution order (Windows):
/// 1. The calling process's **job object** memory limit
///    (`QueryInformationJobObject` / `JOBOBJECT_EXTENDED_LIMIT_INFORMATION`) —
///    used only when it is strictly below physical RAM.
/// 2. Physical RAM (`GlobalMemoryStatusEx`'s `ullTotalPhys`).
///
/// A cgroup limit of `"max"` (v2) or an absurdly-large sentinel (v1) means "no
/// limit set" and is skipped so we fall through to the system total. On
/// platforms with no probe at all (macOS today) this returns
/// `(None, MemorySource::Unknown)` and callers keep PHP defaults.
#[must_use]
pub fn detect_memory_budget() -> (Option<u64>, MemorySource) {
    if let Some(bytes) = read_cgroup_memory_limit() {
        // Distinguish v2 vs v1 purely for the log label; the value is the same
        // shape either way. read_cgroup_memory_limit already prefers v2.
        let source = if std::path::Path::new("/sys/fs/cgroup/memory.max").exists() {
            MemorySource::CgroupV2
        } else {
            MemorySource::CgroupV1
        };
        return (Some(bytes), source);
    }
    // Off Windows `read_job_object_memory_limit()` is a `None` stub, so this
    // reduces to exactly the previous "system total, else unknown" behaviour.
    select_memory_budget(read_job_object_memory_limit(), read_total_system_memory())
}

/// Pick between a job-object (container-ish) limit and physical RAM.
///
/// A job limit only wins when it is a **real restriction** — strictly below
/// physical RAM, or physical RAM is unknown. A job limit at or above physical
/// RAM caps nothing that the hardware doesn't already cap, so reporting it
/// would overstate the budget; physical RAM is the honest figure there.
///
/// Split out as a pure function so it is unit-testable on every platform
/// without a real job object.
fn select_memory_budget(
    job_limit: Option<u64>,
    physical: Option<u64>,
) -> (Option<u64>, MemorySource) {
    match (job_limit, physical) {
        (Some(job), Some(phys)) if job < phys => (Some(job), MemorySource::JobObject),
        (Some(job), None) => (Some(job), MemorySource::JobObject),
        (_, Some(phys)) => (Some(phys), MemorySource::SystemTotal),
        (None, None) => (None, MemorySource::Unknown),
    }
}

/// Read the cgroup memory limit in bytes (v2 preferred, v1 fallback).
///
/// Returns `None` when no limit is set (`memory.max = "max"` on v2, or a
/// near-`u64::MAX` sentinel on v1), when not running under a cgroup, or on
/// non-Linux platforms — the caller then falls back to total system memory.
#[cfg(target_os = "linux")]
fn read_cgroup_memory_limit() -> Option<u64> {
    // cgroup v2: /sys/fs/cgroup/memory.max = "<bytes>" or "max".
    if let Ok(s) = std::fs::read_to_string("/sys/fs/cgroup/memory.max") {
        return parse_cgroup_v2_memory_max(&s);
    }
    // cgroup v1: memory.limit_in_bytes. Unlimited is represented by a huge
    // page-aligned sentinel close to i64::MAX / u64::MAX.
    let raw = std::fs::read_to_string("/sys/fs/cgroup/memory/memory.limit_in_bytes").ok()?;
    parse_cgroup_v1_memory_limit(&raw)
}

/// Non-Linux: no cgroup memory concept — always fall back to system total.
#[cfg(not(target_os = "linux"))]
fn read_cgroup_memory_limit() -> Option<u64> {
    None
}

/// Parse the cgroup v2 `memory.max` contents: a byte count, or the literal
/// `"max"` meaning "no limit" (returns `None`).
///
/// Compiled everywhere so the unit tests (which run on Windows/macOS CI) can
/// exercise it against literal strings without a real cgroupfs.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn parse_cgroup_v2_memory_max(contents: &str) -> Option<u64> {
    let line = contents.lines().next()?.trim();
    if line.eq_ignore_ascii_case("max") {
        return None;
    }
    let bytes: u64 = line.parse().ok()?;
    if bytes == 0 { None } else { Some(bytes) }
}

/// Parse the cgroup v1 `memory.limit_in_bytes` value. The kernel represents
/// "unlimited" as a huge page-aligned sentinel (typically
/// `0x7FFF_FFFF_FFFF_F000` — `i64::MAX` rounded down to a page boundary, or a
/// near-`u64::MAX` value on 64-bit). Any value at or above a conservative
/// threshold (half of `u64::MAX`, far larger than any real machine's RAM) is
/// treated as "no limit" and returns `None`.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn parse_cgroup_v1_memory_limit(raw: &str) -> Option<u64> {
    let bytes: u64 = raw.trim().parse().ok()?;
    // No physical machine has ~4 EiB of RAM; anything this large is the
    // "unlimited" sentinel, not a real cap. The classic v1 sentinel is
    // `i64::MAX` page-aligned (`0x7FFF_FFFF_FFFF_F000` ≈ 9.22 EiB), so the
    // threshold sits comfortably below it (`1 << 62` ≈ 4.6 EiB) yet far above
    // any real host's RAM.
    const UNLIMITED_THRESHOLD: u64 = 1 << 62;
    if bytes == 0 || bytes >= UNLIMITED_THRESHOLD { None } else { Some(bytes) }
}

/// Read total system memory in bytes from `/proc/meminfo` (`MemTotal`, which
/// is reported in kibibytes). Returns `None` if the field is missing or
/// unparseable — callers then keep PHP-stock defaults.
#[cfg(target_os = "linux")]
fn read_total_system_memory() -> Option<u64> {
    let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
    parse_meminfo_memtotal(&meminfo)
}

/// Read total physical RAM in bytes via `GlobalMemoryStatusEx` (`ullTotalPhys`).
///
/// This is the Windows counterpart of `/proc/meminfo`'s `MemTotal`: the amount
/// of physical memory the OS reports for this machine (or, inside a Windows
/// container, whatever the silo reports to it). Returns `None` if the call
/// fails or reports zero, so the caller falls back to `MemorySource::Unknown`
/// and PHP-stock defaults rather than inventing a number.
#[cfg(windows)]
#[allow(unsafe_code)] // One Win32 call; every unsafe block carries a SAFETY note.
fn read_total_system_memory() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

    // SAFETY: `MEMORYSTATUSEX` is a plain-old-data struct of integers with no
    // padding invariants, pointers, or niches, so an all-zero bit pattern is a
    // valid value. The only field the API reads on input (`dwLength`) is
    // assigned immediately below, before the struct is handed to the kernel.
    let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    status.dwLength = u32::try_from(std::mem::size_of::<MEMORYSTATUSEX>()).ok()?;

    // SAFETY: `status` is a live, correctly-aligned `MEMORYSTATUSEX` owned by
    // this frame, and `dwLength` tells the kernel exactly how many bytes it may
    // write, so the write stays inside the buffer. `GlobalMemoryStatusEx` has
    // no other preconditions and cannot fail in a way that leaves `status`
    // partially-initialized in an invalid state (it is POD either way).
    let ok = unsafe { GlobalMemoryStatusEx(&raw mut status) };
    if ok == 0 {
        return None;
    }
    if status.ullTotalPhys == 0 { None } else { Some(status.ullTotalPhys) }
}

/// Platforms with no implemented probe (macOS today): report nothing rather
/// than guess. We keep the dependency footprint minimal (no `sysinfo` crate)
/// rather than pull a platform abstraction, so memory-shaped tunables keep PHP
/// defaults there.
#[cfg(not(any(target_os = "linux", windows)))]
fn read_total_system_memory() -> Option<u64> {
    None
}

/// `JOB_OBJECT_LIMIT_PROCESS_MEMORY` — a per-process committed-memory cap is
/// in force, so `ProcessMemoryLimit` is meaningful.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
const JOB_OBJECT_LIMIT_PROCESS_MEMORY_FLAG: u32 = 0x0000_0100;
/// `JOB_OBJECT_LIMIT_JOB_MEMORY` — a job-wide committed-memory cap is in force,
/// so `JobMemoryLimit` is meaningful.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
const JOB_OBJECT_LIMIT_JOB_MEMORY_FLAG: u32 = 0x0000_0200;

// The two constants above are re-declared (rather than imported) so the pure
// selection logic below compiles — and is unit-tested — on every platform.
// Pin them to the real Win32 values at compile time on Windows so they can
// never drift from the header.
#[cfg(windows)]
const _: () = {
    use windows_sys::Win32::System::JobObjects::{
        JOB_OBJECT_LIMIT_JOB_MEMORY, JOB_OBJECT_LIMIT_PROCESS_MEMORY,
    };
    assert!(JOB_OBJECT_LIMIT_PROCESS_MEMORY_FLAG == JOB_OBJECT_LIMIT_PROCESS_MEMORY);
    assert!(JOB_OBJECT_LIMIT_JOB_MEMORY_FLAG == JOB_OBJECT_LIMIT_JOB_MEMORY);
};

/// Read the memory limit of the job object the current process belongs to.
///
/// Windows has no cgroups; the equivalent restriction is a **job object**, which
/// is what Windows containers and job-based sandboxes use. A `NULL` job handle
/// asks about the job the *calling process* is in; when the process is not in a
/// job (the normal desktop/service case) the call fails and we return `None`.
///
/// Only the limits whose `LimitFlags` bit is set are meaningful — an unset
/// limit leaves its field at zero, which is emphatically *not* "0 bytes".
#[cfg(windows)]
#[allow(unsafe_code)] // One Win32 call; every unsafe block carries a SAFETY note.
fn read_job_object_memory_limit() -> Option<u64> {
    use windows_sys::Win32::System::JobObjects::{
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        QueryInformationJobObject,
    };

    // SAFETY: `JOBOBJECT_EXTENDED_LIMIT_INFORMATION` is a plain-old-data struct
    // of integers and nested POD structs; an all-zero bit pattern is valid. It
    // is a pure out-parameter — the kernel overwrites it on success and we
    // ignore its contents on failure.
    let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    let size = u32::try_from(std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>()).ok()?;

    // SAFETY: a NULL `hJob` is documented as "the job associated with the
    // calling process"; if there is none the call simply returns FALSE (it does
    // not write through the pointer). The buffer is a live, correctly-aligned
    // `JOBOBJECT_EXTENDED_LIMIT_INFORMATION` owned by this frame and `size` is
    // its exact size, so the kernel's write stays in bounds. The optional
    // return-length out-parameter is allowed to be NULL.
    let ok = unsafe {
        QueryInformationJobObject(
            std::ptr::null_mut(),
            JobObjectExtendedLimitInformation,
            (&raw mut info).cast(),
            size,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return None;
    }
    select_job_memory_limit(
        info.BasicLimitInformation.LimitFlags,
        u64::try_from(info.ProcessMemoryLimit).unwrap_or(u64::MAX),
        u64::try_from(info.JobMemoryLimit).unwrap_or(u64::MAX),
    )
}

/// Non-Windows: no job objects. The cgroup path covers Linux; everything else
/// falls through to the system total.
#[cfg(not(windows))]
fn read_job_object_memory_limit() -> Option<u64> {
    None
}

/// Pick the effective job-object memory cap from the queried limit block.
///
/// Both `JOB_OBJECT_LIMIT_PROCESS_MEMORY` (per process) and
/// `JOB_OBJECT_LIMIT_JOB_MEMORY` (whole job) can be set; the smaller of the
/// enabled ones is the ceiling this process actually lives under. Fields whose
/// flag is clear are ignored, and a zero value is treated as "not set" rather
/// than a literal zero-byte cap.
///
/// Compiled everywhere so the unit tests exercise it without a real job object.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn select_job_memory_limit(
    limit_flags: u32,
    process_memory_limit: u64,
    job_memory_limit: u64,
) -> Option<u64> {
    let mut limit: Option<u64> = None;
    let mut consider = |bytes: u64| {
        if bytes > 0 {
            limit = Some(limit.map_or(bytes, |cur: u64| cur.min(bytes)));
        }
    };
    if limit_flags & JOB_OBJECT_LIMIT_PROCESS_MEMORY_FLAG != 0 {
        consider(process_memory_limit);
    }
    if limit_flags & JOB_OBJECT_LIMIT_JOB_MEMORY_FLAG != 0 {
        consider(job_memory_limit);
    }
    limit
}

/// Parse `MemTotal:` (kibibytes) out of `/proc/meminfo` contents and convert to
/// bytes. Format: `MemTotal:        4028860 kB`.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn parse_meminfo_memtotal(contents: &str) -> Option<u64> {
    for line in contents.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            let kib: u64 = rest.split_ascii_whitespace().next()?.parse().ok()?;
            return Some(kib.saturating_mul(1024));
        }
    }
    None
}

fn default_worker_max_requests() -> u64 {
    // Pure leak guard, not a churn trigger: for a leak-free framework loop
    // recycling is pure overhead. Raised from 500 (2026-07-09 roadmap): at
    // 2,000 rps, the old default recycled every ~0.25 s.
    10_000
}

fn default_worker_stream_threshold() -> u64 {
    // 1 MiB: bodies at/above this stream; smaller ones buffer (cheaper).
    1024 * 1024
}

fn default_worker_boot_timeout() -> u64 {
    30
}

fn default_worker_debug_workers() -> usize {
    // One debugger at a time; a second triggered request queues behind it.
    // Only in force when the xdebug extension is loaded.
    1
}

fn default_cluster_bind() -> String {
    "0.0.0.0:7946".to_string()
}

fn default_cluster_id() -> String {
    "ephpm".to_string()
}

fn default_small_key_threshold() -> usize {
    512
}

fn default_replication_factor() -> usize {
    2
}

fn default_replication_mode() -> String {
    "async".to_string()
}

fn default_hot_key_cache() -> bool {
    true
}

fn default_hot_key_threshold() -> u32 {
    5
}

fn default_hot_key_window_secs() -> u64 {
    10
}

fn default_hot_key_local_ttl_secs() -> u64 {
    30
}

fn default_hot_key_max_memory() -> String {
    "64MB".to_string()
}

fn default_kv_data_port() -> u16 {
    7947
}

fn default_anti_entropy_interval_secs() -> u64 {
    300
}

/// Floor for a non-zero `[cluster.kv] anti_entropy_interval_secs`. Below this a
/// node would run back-to-back full large-tier reconcile scans; `0` (disabled)
/// is still accepted. Enforced in [`Config::validate`].
pub const MIN_ANTI_ENTROPY_INTERVAL_SECS: u64 = 10;

fn default_listen() -> String {
    "0.0.0.0:8080".to_string()
}

fn default_document_root() -> PathBuf {
    PathBuf::from(".")
}

fn default_site_secrets_dir() -> PathBuf {
    PathBuf::from("/etc/ephpm/secrets")
}

fn default_index_files() -> Vec<String> {
    vec!["index.php".to_string(), "index.html".to_string()]
}

/// Whether `overrides` is lexically inside `sites`.
///
/// Used to fail startup closed when `[server] site_overrides_dir` points inside
/// `[server] sites_dir`: an override file inside a site container sits inside
/// that tenant's own `open_basedir`, so the tenant's PHP can rewrite it and the
/// "operator-owned" property — the entire basis for trusting these files — is
/// gone.
///
/// Deliberately **lexical**: neither directory is required to exist at config
/// load time, so `canonicalize` is not available. It catches the realistic
/// mistake (`sites_dir = "/var/www/sites"`, `site_overrides_dir =
/// "/var/www/sites/_overrides"`), not a determined operator using symlinks to
/// defeat their own guard rail.
/// Whether a **normalized** host key (port and trailing dot stripped,
/// lowercased) is safe to join onto `[server] sites_dir` as a virtual-host
/// directory name — the one allowlist every site-key consumer shares.
///
/// A key is valid only if it is a non-empty sequence of DNS-style labels drawn
/// from `[a-z0-9._-]` with no empty label (which rejects `.`, `..`, `a..b` and
/// leading/trailing dots in one test); `/`, `\`, NUL, `:` and every other
/// separator or control byte are simply outside the charset. Length is capped
/// at 255 (DNS names max 253, with slack). This closes the `Host`-header path
/// traversal of issue #275 lexically: no `..` segment and no separator can
/// survive, so `sites_dir.join(key)` only ever names a direct child.
///
/// The router (`ephpm-server`) applies this to every request's `Host`; config
/// validation applies it to `[server.host_map]` aliases and targets so a
/// malformed entry is a startup error rather than one that can never match.
#[must_use]
pub fn is_valid_site_key(key: &str) -> bool {
    if key.is_empty() || key.len() > 255 {
        return false;
    }
    if !key
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.'))
    {
        return false;
    }
    !key.split('.').any(str::is_empty)
}

/// Normalize a `[server.host_map]` alias the way the router normalizes a
/// request `Host` *minus* port stripping: lowercased, trailing dot removed. A
/// port is deliberately not stripped here — an alias with a port is refused by
/// [`is_valid_site_key`] (`:` is outside the charset), because the router
/// matches on the port-free host and the entry would otherwise never fire.
#[must_use]
pub fn normalize_host_alias(alias: &str) -> String {
    alias.trim_end_matches('.').to_ascii_lowercase()
}

/// Validate `[server.host_map]`: every alias must normalize to a valid vhost
/// key, two aliases must not collapse onto one host, every target must be a
/// canonical site key, and the map is meaningless without `sites_dir`.
fn validate_host_map(
    host_map: &BTreeMap<String, String>,
    has_sites_dir: bool,
) -> Result<(), ConfigError> {
    if host_map.is_empty() {
        return Ok(());
    }
    if !has_sites_dir {
        return Err(ConfigError::Validation(
            "[server.host_map] is set but [server] sites_dir is not. Host aliases map a \
             hostname onto a virtual-host directory under sites_dir, so without it every \
             entry would be a silent no-op. Set [server] sites_dir, or remove the map."
                .to_string(),
        ));
    }
    let mut seen: BTreeMap<String, &str> = BTreeMap::new();
    for (alias, target) in host_map {
        let normalized = normalize_host_alias(alias);
        if !is_valid_site_key(&normalized) {
            return Err(ConfigError::Validation(format!(
                "[server.host_map] alias {alias:?} is not a valid hostname for virtual-host \
                 routing. An alias is matched against the request Host with the port and any \
                 trailing dot removed, so write it as a bare DNS name of labels drawn from \
                 [a-z0-9._-] with no empty label and no port (e.g. \"api.example.com\"). \
                 Malformed hosts are rejected before routing, so this entry could never match."
            )));
        }
        if let Some(first) = seen.insert(normalized.clone(), alias.as_str()) {
            return Err(ConfigError::Validation(format!(
                "[server.host_map] aliases {first:?} and {alias:?} both normalize to \
                 {normalized:?} (hosts are matched case-insensitively, without a trailing \
                 dot). Keep one of them."
            )));
        }
        if !is_valid_site_key(target) {
            return Err(ConfigError::Validation(format!(
                "[server.host_map] alias {alias:?} maps to {target:?}, which is not a valid \
                 site key. The target is the canonical site key — the directory name under \
                 [server] sites_dir, exactly as spelled on disk: lowercase labels drawn from \
                 [a-z0-9._-] with no empty label (e.g. \"admin\" or \"shop.example.com\")."
            )));
        }
    }
    Ok(())
}

fn overrides_dir_is_inside_sites_dir(overrides: &Path, sites: &Path) -> bool {
    let normalize = |p: &Path| -> PathBuf {
        // Drop `.` segments so `./sites` and `sites` compare equal; keep
        // everything else verbatim.
        p.components().filter(|c| !matches!(c, Component::CurDir)).collect()
    };
    normalize(overrides).starts_with(normalize(sites))
}

/// Default WebSocket entrypoint names — one, mirroring `index.php`'s role on
/// the HTTP path.
fn default_websocket_files() -> Vec<String> {
    vec!["websocket.php".to_string()]
}

/// Global WebSocket connection ceiling. Chosen to be large enough that no
/// ordinary deployment meets it, but finite: the whole point of terminating
/// sockets in Rust is cheap idle connections, and "cheap" is not "free".
fn default_ws_max_connections() -> usize {
    10_000
}

/// Per-vhost WebSocket ceiling — a tenth of the global default, so a
/// multi-tenant node needs ten busy tenants before the global cap is the
/// binding constraint.
fn default_ws_max_connections_per_site() -> usize {
    1_000
}

fn default_ws_max_message_size() -> usize {
    1024 * 1024 // 1 MiB
}

fn default_ws_max_frame_size() -> usize {
    1024 * 1024 // 1 MiB
}

/// Outbound queue depth per connection. Deep enough to absorb a burst from one
/// broadcast, shallow enough that a stalled reader is detected in frames rather
/// than megabytes.
fn default_ws_send_queue() -> usize {
    64
}

fn default_ws_ping_interval_secs() -> u64 {
    30
}

fn default_ws_idle_timeout_secs() -> u64 {
    120
}

fn default_fallback() -> Vec<String> {
    vec!["$uri".to_string(), "$uri/".to_string(), "/index.php?$query_string".to_string()]
}

fn default_max_body_size() -> u64 {
    10 * 1024 * 1024 // 10 MiB
}

/// Request-body buffering for middleware is opt-in: `0` disables it, preserving
/// the reject-before-body-transfer property. Operators that need `request_body`
/// (webhook/HMAC, CSRF-with-body) set an explicit byte cap.
fn default_middleware_body_limit() -> u64 {
    0
}

/// Default `Alt-Svc` max-age: 24 hours, the value nginx and Caddy advertise.
fn default_alt_svc_max_age() -> u64 {
    86400
}

fn default_header_read() -> u64 {
    30
}

fn default_idle() -> u64 {
    60
}

fn default_request_timeout() -> u64 {
    300
}

fn default_proxy_path() -> String {
    "/".to_string()
}

fn default_proxy_connect_timeout() -> u64 {
    5
}

fn default_proxy_read_timeout() -> u64 {
    60
}

fn default_shutdown_timeout() -> u64 {
    30
}

fn default_max_header_size() -> usize {
    8192
}

fn default_compression() -> bool {
    true
}

fn default_compression_level() -> u32 {
    1
}

fn default_compression_min_size() -> usize {
    1024
}

fn default_compression_streaming() -> String {
    "off".to_string()
}

fn default_hidden_files() -> String {
    "deny".to_string()
}

/// Fail closed: a deploy manifest is never web content, so the default refuses
/// to serve one from any site regardless of how the site was laid down.
fn default_deploy_manifests() -> String {
    "deny".to_string()
}

fn default_etag() -> bool {
    true
}

fn default_php_etag_cache_enabled() -> bool {
    false
}

fn default_php_etag_cache_ttl() -> i64 {
    300
}

fn default_php_etag_cache_prefix() -> String {
    "etag:".to_string()
}

fn default_log_level() -> String {
    "info".to_string()
}

fn default_cache_dir() -> PathBuf {
    PathBuf::from("certs")
}

/// Default ACME challenge type — TLS-ALPN-01, the zero-config path that
/// predates the DNS-01 lane. Chosen so an existing `[server.tls]` with
/// `domains` behaves exactly as before this knob existed.
fn default_tls_challenge() -> String {
    "tls-alpn-01".to_string()
}

fn default_max_execution_time() -> u32 {
    30
}

/// The per-request `memory_limit` when neither config nor the serve-mode
/// derivation supplies one (PHP's own stock default).
fn default_memory_limit() -> String {
    "128M".to_string()
}

/// Parse a PHP memory quantity the way `memory_limit` reads one: a
/// non-negative decimal integer with an optional `K`, `M` or `G` suffix (case
/// insensitive), or `-1` for unlimited.
///
/// Returns `Ok(None)` for `-1`, `Ok(Some(bytes))` otherwise. Deliberately
/// stricter than PHP (no hex/octal/binary prefixes, no other negatives, no
/// silently-ignored trailing garbage such as the `B` in `"128MB"`, which PHP
/// reads as 128 *bytes*), so a mistyped ceiling fails startup instead of
/// meaning something else.
///
/// # Errors
///
/// A description of what is wrong with `raw`.
pub fn parse_php_memory_quantity(raw: &str) -> Result<Option<u64>, String> {
    let s = raw.trim();
    if s == "-1" {
        return Ok(None);
    }
    let (digits, multiplier) = match s.as_bytes().last() {
        Some(b'k' | b'K') => (&s[..s.len() - 1], 1024),
        Some(b'm' | b'M') => (&s[..s.len() - 1], MIB),
        Some(b'g' | b'G') => (&s[..s.len() - 1], 1024 * MIB),
        _ => (s, 1),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!(
            "{raw:?} is not a PHP memory quantity (expected a whole number with an optional \
             K, M or G suffix, e.g. \"512M\", or -1 for no limit)"
        ));
    }
    digits
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(multiplier))
        .map(Some)
        .ok_or_else(|| format!("{raw:?} is too large"))
}

/// Format a byte count as a PHP memory quantity, in the largest unit that
/// represents it exactly.
#[must_use]
pub fn format_php_memory_quantity(bytes: u64) -> String {
    for (unit, suffix) in [(1024 * MIB, 'G'), (MIB, 'M'), (1024, 'K')] {
        if bytes != 0 && bytes.is_multiple_of(unit) {
            return format!("{}{suffix}", bytes / unit);
        }
    }
    bytes.to_string()
}

/// Lower a (derived or default) `memory_limit` to `ceiling` bytes when it is
/// above it or unlimited. A value this parser cannot read is returned as is;
/// the engine-side check at startup still compares it with the ceiling.
fn clamp_memory_limit(value: String, ceiling: Option<u64>) -> String {
    let Some(max) = ceiling else {
        return value;
    };
    match parse_php_memory_quantity(&value) {
        Ok(Some(bytes)) if bytes <= max => value,
        Ok(_) => format_php_memory_quantity(max),
        Err(_) => value,
    }
}

fn default_kv_memory_limit() -> String {
    "256MB".to_string()
}

/// Every accepted `[kv] eviction_policy` value.
///
/// Must stay in sync with `ephpm_kv::store::EvictionPolicy::from_str_lossy`,
/// which is the parser the server actually calls. That parser is lossy by
/// design (it has no error channel), so [`Config::validate`] is what turns a
/// typo into a startup failure instead of a silent switch to `allkeys-lru`.
const KV_EVICTION_POLICIES: [&str; 4] =
    ["noeviction", "allkeys-lru", "volatile-lru", "allkeys-random"];

/// Every accepted `[kv] compression` value (compared case-insensitively).
///
/// Must stay in sync with `ephpm_kv::store::CompressionAlgo::from_str_lossy`,
/// which maps anything it does not know to `None`.
const KV_COMPRESSION_ALGOS: [&str; 5] = ["none", "gzip", "brotli", "br", "zstd"];

/// Every accepted `[cluster.kv] replication_mode` value (compared
/// case-insensitively, like `ReplicationMode::from_config` in ephpm-cluster).
const CLUSTER_KV_REPLICATION_MODES: [&str; 2] = ["async", "sync"];

/// Every accepted `[db.sqlite.replication] role` value (case-sensitive).
///
/// `primary` / `replica` / `auto` are the clustered roles matched by
/// `is_clustered_sqlite` in ephpm-server; `single` and `none` are the explicit
/// "force single-node even with `[cluster] enabled`" values.
const SQLITE_REPLICATION_ROLES: [&str; 5] = ["auto", "primary", "replica", "single", "none"];

fn default_kv_eviction_policy() -> String {
    "allkeys-lru".to_string()
}

fn default_kv_compression() -> String {
    "none".to_string()
}

fn default_kv_compression_level() -> u32 {
    6
}

fn default_kv_compression_min_size() -> usize {
    1024
}

fn default_kv_listen() -> String {
    "127.0.0.1:6379".to_string()
}

fn default_min_connections() -> u32 {
    2
}

fn default_max_connections() -> u32 {
    20
}

fn default_idle_timeout() -> String {
    "300s".to_string()
}

fn default_max_lifetime() -> String {
    "1800s".to_string()
}

fn default_pool_timeout() -> String {
    "5s".to_string()
}

fn default_health_check_interval() -> String {
    "30s".to_string()
}

fn default_inject_env() -> bool {
    true
}

fn default_reset_strategy() -> String {
    "smart".to_string()
}

fn default_rw_strategy() -> String {
    "sticky-after-write".to_string()
}

fn default_sticky_duration() -> String {
    "2s".to_string()
}

fn default_max_replica_lag() -> String {
    "500ms".to_string()
}

fn default_slow_query_threshold() -> String {
    "1s".to_string()
}

fn default_auto_explain_target() -> String {
    "stderr".to_string()
}

fn default_digest_max_entries() -> usize {
    100_000
}

#[cfg(test)]
mod tests {
    use super::*;
    // Every test here reads the `EPHPM_*` process environment through
    // `Config::load` / `Config::default_config`. Tests that need an override
    // must install it with `EnvVars` — see `crate::test_env`; nothing else in
    // this module may touch `std::env` directly.
    use crate::test_env::EnvVars;

    // ── relative [server] document_root / sites_dir ──────────────────
    // (`load_toml` is the shared helper defined with the unknown-key tests.)

    #[test]
    fn relative_document_root_and_sites_dir_resolve_against_cwd() {
        let cwd = std::env::temp_dir().join("ephpm-cwd");
        let mut config = load_toml("[server]\ndocument_root = \"app\"\nsites_dir = \"./sites\"\n");
        config.resolve_relative_roots(&cwd);
        assert_eq!(config.server.document_root, cwd.join("app"));
        assert_eq!(config.server.sites_dir, Some(cwd.join("sites")), "`./` is dropped");
        assert!(config.server.document_root.is_absolute());
    }

    #[test]
    fn default_document_root_resolves_to_cwd_itself() {
        let cwd = std::env::temp_dir().join("ephpm-cwd");
        let mut config = load_toml("");
        assert_eq!(config.server.document_root, PathBuf::from("."), "the default is relative");
        config.resolve_relative_roots(&cwd);
        assert_eq!(config.server.document_root, cwd);
        assert_eq!(config.server.sites_dir, None, "an unset sites_dir stays unset");
    }

    #[test]
    fn absolute_roots_are_left_alone() {
        let abs = std::env::temp_dir().join("www");
        let mut config = Config::default_config().unwrap();
        config.server.document_root.clone_from(&abs);
        config.server.sites_dir = Some(abs.join("sites"));
        config.resolve_relative_roots(&std::env::temp_dir().join("elsewhere"));
        assert_eq!(config.server.document_root, abs);
        assert_eq!(config.server.sites_dir, Some(abs.join("sites")));
    }

    // ── [[middleware]] library = "php:<path>" ────────────────────────

    /// Load a config from TOML and run `validate`, returning the message.
    fn validation_error(toml: &str) -> String {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(&file, toml).unwrap();
        match Config::load(&file).unwrap().validate() {
            Ok(()) => panic!("expected a validation error for:\n{toml}"),
            Err(e) => e.to_string(),
        }
    }

    /// A single `php:` mount. Uses a TOML *literal* string so a backslash in
    /// `library` reaches validation verbatim instead of being an escape.
    fn php_mount_toml(library: &str) -> String {
        format!("[[middleware]]\nlibrary = '{library}'\norder = 10\n")
    }

    #[test]
    fn php_mount_is_recognised_and_yields_its_script_path() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(&file, php_mount_toml("php:auth/middleware.php")).unwrap();

        let config = Config::load(&file).unwrap();
        config.validate().expect("a plain relative path is valid");
        assert_eq!(config.middleware[0].php_script(), Some("auth/middleware.php"));
        // Non-`php:` mounts are untouched by the new lane.
        assert_eq!(
            MiddlewareMount { library: "jwt".into(), match_pattern: None, order: 0, config: None }
                .php_script(),
            None
        );
    }

    // ── [server.tls] DNS-01 challenge validation ────────────────────────

    /// Load a config from TOML and validate, expecting success. Returns it.
    fn load_ok(toml: &str) -> Config {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(&file, toml).unwrap();
        let config = Config::load(&file).unwrap();
        config.validate().unwrap_or_else(|e| panic!("expected valid config, got: {e}\n{toml}"));
        config
    }

    #[test]
    fn tls_challenge_defaults_to_tls_alpn_01() {
        let config = load_ok("[server.tls]\ndomains = [\"example.com\"]\n");
        let tls = config.server.tls.expect("tls section present");
        assert_eq!(tls.challenge, "tls-alpn-01");
        assert!(tls.is_acme());
        assert!(!tls.is_dns01(), "the default must not select the dns-01 lane");
    }

    #[test]
    fn dns01_without_token_is_rejected() {
        let err = validation_error(
            "[server.tls]\n\
             domains = [\"*.preview.example.com\"]\n\
             challenge = \"dns-01\"\n\
             dns_provider = \"cloudflare\"\n",
        );
        assert!(err.contains("requires an API token"), "unexpected: {err}");
    }

    #[test]
    fn dns01_without_provider_is_rejected() {
        let err =
            validation_error("[server.tls]\ndomains = [\"example.com\"]\nchallenge = \"dns-01\"\n");
        assert!(err.contains("requires `dns_provider`"), "unexpected: {err}");
    }

    #[test]
    fn dns01_unknown_provider_is_rejected() {
        let err = validation_error(
            "[server.tls]\n\
             domains = [\"example.com\"]\n\
             challenge = \"dns-01\"\n\
             dns_provider = \"gandi\"\n\
             cloudflare_api_token = \"x\"\n",
        );
        assert!(err.contains("not supported"), "unexpected: {err}");
    }

    #[test]
    fn dns01_new_providers_accepted_with_credentials() {
        // Each non-Cloudflare provider validates when its credential(s) are set.
        let base = "[server.tls]\ndomains = [\"*.p.example.com\"]\nchallenge = \"dns-01\"\n";
        for (provider, creds) in [
            ("linode", "linode_api_token = \"tok\"\n"),
            ("digitalocean", "digitalocean_api_token = \"tok\"\n"),
            ("route53", "route53_access_key_id = \"AKIA\"\nroute53_secret_access_key = \"s\"\n"),
            ("google", "google_service_account_json = \"{}\"\ngoogle_project = \"proj\"\n"),
        ] {
            let toml = format!("{base}dns_provider = \"{provider}\"\n{creds}");
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("ephpm.toml");
            std::fs::write(&file, &toml).unwrap();
            Config::load(&file).unwrap().validate().unwrap_or_else(|e| {
                panic!("provider {provider} should validate with its credentials, got: {e}")
            });
        }
    }

    #[test]
    fn dns01_new_providers_require_credentials() {
        let base = "[server.tls]\ndomains = [\"*.p.example.com\"]\nchallenge = \"dns-01\"\n";
        for provider in ["linode", "digitalocean", "route53", "google"] {
            let err = validation_error(&format!("{base}dns_provider = \"{provider}\"\n"));
            assert!(
                err.contains(provider) && err.contains("requires"),
                "provider {provider} with no creds should be rejected: {err}"
            );
        }
    }

    #[test]
    fn unknown_challenge_is_rejected() {
        let err = validation_error(
            "[server.tls]\ndomains = [\"example.com\"]\nchallenge = \"http-01\"\n",
        );
        assert!(err.contains("challenge must be"), "unexpected: {err}");
    }

    #[test]
    fn wildcard_under_tls_alpn_01_is_rejected() {
        let err = validation_error("[server.tls]\ndomains = [\"*.preview.example.com\"]\n");
        assert!(err.contains("requires challenge = \"dns-01\""), "unexpected: {err}");
    }

    #[test]
    fn dns01_wildcard_with_inline_token_validates() {
        let config = load_ok(
            "[server.tls]\n\
             domains = [\"*.preview.example.com\", \"preview.example.com\"]\n\
             challenge = \"dns-01\"\n\
             dns_provider = \"cloudflare\"\n\
             cloudflare_api_token = \"tok\"\n",
        );
        let tls = config.server.tls.expect("tls present");
        assert!(tls.is_dns01());
        assert!(tls.has_wildcard_domain());
    }

    #[test]
    fn dns01_with_token_file_validates() {
        // The file need not exist at validate() time — its readability is a
        // runtime (fail-closed at startup) concern; presence of the path is
        // what validate() checks.
        let config = load_ok(
            "[server.tls]\n\
             domains = [\"example.com\"]\n\
             challenge = \"dns-01\"\n\
             dns_provider = \"cloudflare\"\n\
             cloudflare_api_token_file = \"/run/secrets/cf-token\"\n",
        );
        assert!(config.server.tls.expect("tls present").is_dns01());
    }

    #[test]
    fn dns01_token_via_env_satisfies_validation() {
        // The env var lands in `cloudflare_api_token`, so no file/inline token
        // is needed in the TOML.
        let _env = EnvVars::set("EPHPM_SERVER__TLS__CLOUDFLARE_API_TOKEN", "env-token");
        let config = load_ok(
            "[server.tls]\n\
             domains = [\"example.com\"]\n\
             challenge = \"dns-01\"\n\
             dns_provider = \"cloudflare\"\n",
        );
        let tls = config.server.tls.expect("tls present");
        assert_eq!(tls.cloudflare_api_token.as_deref(), Some("env-token"));
        assert!(tls.is_dns01());
    }

    /// The whole tenant-isolation story rests on the path being joined onto the
    /// REQUEST's document root. Every shape that could escape that join is
    /// refused at startup rather than re-checked per request.
    #[test]
    fn php_mount_rejects_paths_that_escape_the_document_root() {
        for (library, expect) in [
            ("php:", "must be followed by a script path"),
            ("php:/etc/ephpm/mw.php", "not absolute"),
            ("php:\\etc\\mw.php", "not absolute"),
            ("php:C:/mw.php", "not a drive path"),
            ("php:../../etc/mw.php", "must not contain `..`"),
            ("php:app/../../mw.php", "must not contain `..`"),
            ("php:app\\mw.php", "must use `/` as its separator"),
        ] {
            let err = validation_error(&php_mount_toml(library));
            assert!(
                err.contains(expect),
                "\"{library}\" should be rejected with {expect:?}: {err}"
            );
            assert!(err.contains(library), "the error must name the mount: {err}");
        }
    }

    /// A dot-segment that merely *starts* with `..` is a legal filename and
    /// must not be caught by the traversal check.
    #[test]
    fn php_mount_allows_filenames_that_start_with_dots() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(&file, php_mount_toml("php:..hidden/..mw.php")).unwrap();
        Config::load(&file).unwrap().validate().expect("`..hidden` is a filename, not a traversal");
    }

    /// Worker mode owns the request loop, so there is no per-request
    /// `php_request_startup` to prepend into. Refuse rather than mount a policy
    /// layer that silently never runs.
    #[test]
    fn php_mount_is_rejected_in_worker_mode() {
        let dir = tempfile::tempdir().unwrap();
        let docroot = dir.path().join("public");
        std::fs::create_dir_all(&docroot).unwrap();
        std::fs::write(docroot.join("worker.php"), "<?php\n").unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            format!(
                "[server]\ndocument_root = {docroot:?}\n\
                 [php]\nmode = \"worker\"\n[php.worker]\nscript = \"worker.php\"\n\
                 {}",
                php_mount_toml("php:middleware.php"),
            ),
        )
        .unwrap();

        let err = match Config::load(&file).unwrap().validate() {
            Ok(()) => panic!("a php: mount under worker mode must be rejected"),
            Err(e) => e.to_string(),
        };
        assert!(err.contains("worker mode"), "{err}");
        assert!(err.contains("PSR-15"), "the error should point at the alternative: {err}");
    }

    /// The Rust-side cap must match the C wrapper's `MAX_REQUEST_MIDDLEWARE`,
    /// so a mount can never be silently dropped at request time.
    #[test]
    fn php_mounts_beyond_the_per_request_cap_are_rejected() {
        let mut toml = String::new();
        for i in 0..=MAX_PHP_MIDDLEWARE {
            use std::fmt::Write as _;
            let _ = writeln!(toml, "[[middleware]]\nlibrary = 'php:mw{i}.php'\norder = {i}");
        }
        let err = validation_error(&toml);
        assert!(err.contains(&MAX_PHP_MIDDLEWARE.to_string()), "{err}");
    }

    // ── [server.http3] ───────────────────────────────────────────────

    /// Section absent: HTTP/3 must be off, with the documented Alt-Svc
    /// max-age. `ServerConfig` has a hand-written `Default`, so this also
    /// guards against that impl and the serde field defaults drifting apart.
    #[test]
    fn http3_section_absent_defaults_to_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(&file, "[server]\nlisten = \"0.0.0.0:8080\"\n").unwrap();

        let config = Config::load(&file).unwrap();
        assert!(!config.server.http3.enabled, "HTTP/3 must be opt-in");
        assert_eq!(config.server.http3.listen, None);
        assert_eq!(config.server.http3.alt_svc_max_age, 86400);

        // ...and the struct default agrees with what TOML parsing produced.
        let direct = ServerConfig::default();
        assert!(!direct.http3.enabled);
        assert_eq!(direct.http3.alt_svc_max_age, 86400);
    }

    /// Section present but partial: the unset fields must fall back to their
    /// field-level defaults, not to zero/None-by-derive.
    #[test]
    fn http3_section_present_keeps_field_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(&file, "[server.http3]\nenabled = true\n").unwrap();

        let config = Config::load(&file).unwrap();
        assert!(config.server.http3.enabled);
        assert_eq!(config.server.http3.listen, None, "listen derives from the HTTPS address");
        assert_eq!(
            config.server.http3.alt_svc_max_age, 86400,
            "a partial [server.http3] section must not zero the Alt-Svc max-age"
        );
    }

    #[test]
    fn http3_section_parses_every_field() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r#"
[server.http3]
enabled = true
listen = "0.0.0.0:8443"
alt_svc_max_age = 3600
"#,
        )
        .unwrap();

        let config = Config::load(&file).unwrap();
        assert!(config.server.http3.enabled);
        assert_eq!(config.server.http3.listen.as_deref(), Some("0.0.0.0:8443"));
        assert_eq!(config.server.http3.alt_svc_max_age, 3600);
    }

    // ── [[server.proxy]] ─────────────────────────────────────────────

    /// No `[[server.proxy]]` section: the rule list is empty (feature off).
    #[test]
    fn proxy_absent_defaults_to_empty() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(&file, "[server]\nlisten = \"0.0.0.0:8080\"\n").unwrap();

        let config = Config::load(&file).unwrap();
        assert!(config.server.proxy.is_empty(), "no proxy section means no rules");
        assert!(ServerConfig::default().proxy.is_empty(), "the hand-written Default agrees");
    }

    /// A full rule parses every field; the per-rule field defaults hold for a
    /// partial rule.
    #[test]
    fn proxy_rule_parses_fields_and_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r#"
[[server.proxy]]
host = "pr-a.example.com"
path = "/api"
path_exact = true
upstream = "http://127.0.0.1:9084"
connect_timeout_secs = 3
read_timeout_secs = 45

[[server.proxy]]
upstream = "http://127.0.0.1:9085"
"#,
        )
        .unwrap();

        let config = Config::load(&file).unwrap();
        config.validate().expect("valid proxy rules must pass validate()");
        assert_eq!(config.server.proxy.len(), 2, "array-of-tables order preserved");

        let first = &config.server.proxy[0];
        assert_eq!(first.host.as_deref(), Some("pr-a.example.com"));
        assert_eq!(first.path, "/api");
        assert!(first.path_exact);
        assert_eq!(first.connect_timeout_secs, 3);
        assert_eq!(first.read_timeout_secs, 45);

        // Partial rule: host/path/timeouts fall back to their field defaults.
        let second = &config.server.proxy[1];
        assert_eq!(second.host, None, "omitted host matches any");
        assert_eq!(second.path, "/", "default path is the catch-all prefix");
        assert!(!second.path_exact);
        assert_eq!(second.connect_timeout_secs, 5);
        assert_eq!(second.read_timeout_secs, 60);
    }

    #[test]
    fn proxy_https_upstream_is_a_v1_startup_error() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(&file, "[[server.proxy]]\nupstream = \"https://backend.example.com\"\n")
            .unwrap();

        let config = Config::load(&file).unwrap();
        let err = config.validate().expect_err("https upstream must be rejected in v1");
        assert!(err.to_string().contains("https"), "{err}");
    }

    #[test]
    fn proxy_upstream_with_path_is_a_v1_startup_error() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(&file, "[[server.proxy]]\nupstream = \"http://127.0.0.1:9000/api\"\n")
            .unwrap();

        let config = Config::load(&file).unwrap();
        let err = config.validate().expect_err("a path in the upstream must be rejected in v1");
        assert!(err.to_string().contains("rewriting"), "{err}");
    }

    #[test]
    fn proxy_bad_host_wildcard_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            "[[server.proxy]]\nhost = \"a.*.example.com\"\nupstream = \"http://127.0.0.1:9000\"\n",
        )
        .unwrap();

        let config = Config::load(&file).unwrap();
        let err = config.validate().expect_err("a non-leftmost wildcard must be rejected");
        assert!(err.to_string().contains("wildcard"), "{err}");
    }

    #[test]
    fn proxy_relative_path_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            "[[server.proxy]]\npath = \"api\"\nupstream = \"http://127.0.0.1:9000\"\n",
        )
        .unwrap();

        let config = Config::load(&file).unwrap();
        let err = config.validate().expect_err("a path not starting with / must be rejected");
        assert!(err.to_string().contains("must begin with '/'"), "{err}");
    }

    #[test]
    fn proxy_upstream_authority_forms() {
        let ok = |u: &str| {
            ProxyRuleConfig {
                host: None,
                path: "/".to_string(),
                path_exact: false,
                upstream: u.to_string(),
                connect_timeout_secs: 5,
                read_timeout_secs: 60,
            }
            .upstream_authority()
        };

        assert_eq!(ok("http://127.0.0.1:9000").unwrap(), "127.0.0.1:9000");
        assert_eq!(ok("http://backend").unwrap(), "backend");
        assert_eq!(ok("http://[::1]:9000").unwrap(), "[::1]:9000");
        assert!(ok("ftp://x").is_err(), "non-http scheme");
        assert!(ok("http://host:70000").is_err(), "port out of range");
        assert!(ok("http://host:").is_err(), "empty port");
        assert!(ok("http://").is_err(), "no host");
    }

    #[test]
    fn test_env_var_overrides_http3_enabled() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(&file, "[server.http3]\nenabled = false\n").unwrap();

        let _env = EnvVars::set("EPHPM_SERVER__HTTP3__ENABLED", "true");
        let config = Config::load(&file).unwrap();
        assert!(config.server.http3.enabled);
    }

    #[test]
    fn test_env_var_overrides_http3_alt_svc_max_age() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(&file, "[server]\nlisten = \"0.0.0.0:8080\"\n").unwrap();

        let _env = EnvVars::set("EPHPM_SERVER__HTTP3__ALT_SVC_MAX_AGE", "120");
        let config = Config::load(&file).unwrap();
        assert_eq!(config.server.http3.alt_svc_max_age, 120);
    }

    // ── [server.websocket] + [server] websocket_files ────────────────

    /// Section absent: the feature is off and every bound resolves to its
    /// documented default. Also guards against the `[server.security]` lesson —
    /// a missing section must not zero the carefully chosen field defaults.
    #[test]
    fn websocket_section_absent_is_off_with_documented_bounds() {
        let config = Config::default_config().expect("default config should load");
        let ws = &config.server.websocket;
        assert!(!ws.enabled, "native websockets must be opt-in");
        assert_eq!(ws.max_connections, 10_000);
        assert_eq!(ws.max_connections_per_site, 1_000);
        assert_eq!(ws.max_message_size, 1024 * 1024);
        assert_eq!(ws.max_frame_size, 1024 * 1024);
        assert_eq!(ws.send_queue, 64);
        assert_eq!(ws.ping_interval_secs, 30);
        assert_eq!(ws.idle_timeout_secs, 120);
        // The hand-written Default must not drift from the serde defaults.
        let hand_written = WebSocketConfig::default();
        assert_eq!(hand_written.max_connections, ws.max_connections);
        assert_eq!(hand_written.send_queue, ws.send_queue);
        assert_eq!(hand_written.idle_timeout_secs, ws.idle_timeout_secs);
    }

    /// `websocket_files` mirrors `index_files`: absent means one documented
    /// name, and setting it replaces the list wholesale.
    #[test]
    fn websocket_files_defaults_to_one_entrypoint() {
        let config = Config::default_config().expect("default config should load");
        assert_eq!(config.server.websocket_files, vec!["websocket.php"]);
    }

    #[test]
    fn websocket_files_is_configurable_as_an_ordered_list() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(&file, "[server]\nwebsocket_files = [\"ws.php\", \"public/ws.php\"]\n")
            .unwrap();

        let config = Config::load(&file).unwrap();
        assert_eq!(config.server.websocket_files, vec!["ws.php", "public/ws.php"]);
    }

    /// Section present but partial: the one named field takes effect and every
    /// other bound keeps its default rather than collapsing to zero.
    #[test]
    fn websocket_section_partial_keeps_other_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(&file, "[server.websocket]\nenabled = true\n").unwrap();

        let config = Config::load(&file).unwrap();
        assert!(config.server.websocket.enabled);
        assert_eq!(config.server.websocket.send_queue, 64);
        assert_eq!(config.server.websocket.max_connections, 10_000);
        assert_eq!(config.server.websocket.idle_timeout_secs, 120);
    }

    #[test]
    fn websocket_bounds_are_configurable() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r"
[server.websocket]
enabled = true
max_connections = 50
max_connections_per_site = 5
max_message_size = 4096
max_frame_size = 2048
send_queue = 8
ping_interval_secs = 5
idle_timeout_secs = 15
",
        )
        .unwrap();

        let config = Config::load(&file).unwrap();
        let ws = &config.server.websocket;
        assert!(ws.enabled);
        assert_eq!(ws.max_connections, 50);
        assert_eq!(ws.max_connections_per_site, 5);
        assert_eq!(ws.max_message_size, 4096);
        assert_eq!(ws.max_frame_size, 2048);
        assert_eq!(ws.send_queue, 8);
        assert_eq!(ws.ping_interval_secs, 5);
        assert_eq!(ws.idle_timeout_secs, 15);
    }

    /// Worker mode never runs the entrypoint, so the combination must fail at
    /// startup rather than serving upgrades that silently do nothing.
    #[test]
    fn websockets_with_worker_mode_is_a_startup_error() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            "[server.websocket]\nenabled = true\n\n[php]\nmode = \"worker\"\n[php.worker]\nscript = \"w.php\"\n",
        )
        .unwrap();

        let config = Config::load(&file).unwrap();
        let err = config.validate().expect_err("worker + websocket must not validate");
        let msg = err.to_string();
        assert!(msg.contains("websocket"), "unhelpful error: {msg}");
        assert!(msg.contains("worker"), "unhelpful error: {msg}");
    }

    /// An enabled feature with no entrypoint name would 404 every upgrade —
    /// a silently disabled feature, which is exactly what the no-silent-no-op
    /// rule forbids.
    #[test]
    fn websockets_enabled_with_no_entrypoint_names_is_a_startup_error() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            "[server]\nwebsocket_files = []\n\n[server.websocket]\nenabled = true\n",
        )
        .unwrap();

        let config = Config::load(&file).unwrap();
        let err = config.validate().expect_err("empty websocket_files must not validate");
        assert!(err.to_string().contains("websocket_files"), "unhelpful error: {err}");
    }

    /// The feature being off must not make an empty list an error, and must
    /// not make worker mode an error.
    #[test]
    fn websocket_validation_is_inert_when_the_feature_is_off() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        let script = dir.path().join("w.php");
        std::fs::write(&script, "<?php\n").unwrap();
        std::fs::write(
            &file,
            format!(
                "[server]\ndocument_root = {:?}\nwebsocket_files = []\n\n[php]\nmode = \"worker\"\n[php.worker]\nscript = \"w.php\"\n",
                dir.path().to_string_lossy(),
            ),
        )
        .unwrap();

        let config = Config::load(&file).unwrap();
        assert!(!config.server.websocket.enabled);
        config.validate().expect("websocket checks must not fire when the feature is off");
    }

    #[test]
    fn test_env_var_overrides_websocket_enabled() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(&file, "[server.websocket]\nenabled = false\n").unwrap();

        let _env = EnvVars::set("EPHPM_SERVER__WEBSOCKET__ENABLED", "true");
        let config = Config::load(&file).unwrap();
        assert!(config.server.websocket.enabled);
    }

    #[test]
    fn test_env_var_overrides_websocket_send_queue() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(&file, "[server]\nlisten = \"0.0.0.0:8080\"\n").unwrap();

        let _env = EnvVars::set("EPHPM_SERVER__WEBSOCKET__SEND_QUEUE", "4");
        let config = Config::load(&file).unwrap();
        assert_eq!(config.server.websocket.send_queue, 4);
    }

    // ── [server.diagnostics] ─────────────────────────────────────────

    /// Section absent: both knobs must be unset, and the mode-dependent
    /// resolution must give dev "on" and serve "off". Also guards the
    /// hand-written `ServerConfig::default()` against drifting from the
    /// serde defaults.
    #[test]
    fn diagnostics_section_absent_defaults_unset() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(&file, "[server]\nlisten = \"0.0.0.0:8080\"\n").unwrap();

        let config = Config::load(&file).unwrap();
        assert_eq!(config.server.diagnostics.request_log, None);
        assert_eq!(config.server.diagnostics.otlp_endpoint, None);
        assert_eq!(config.server.diagnostics.otlp_protocol, None);
        assert!(
            config.server.diagnostics.effective_request_log(true),
            "unset request_log must resolve ON in dev mode"
        );
        assert!(
            !config.server.diagnostics.effective_request_log(false),
            "unset request_log must resolve OFF in serve mode"
        );

        // ...and the struct default agrees with what TOML parsing produced.
        let direct = ServerConfig::default();
        assert_eq!(direct.diagnostics.request_log, None);
        assert_eq!(direct.diagnostics.otlp_endpoint, None);
        assert_eq!(direct.diagnostics.otlp_protocol, None);
    }

    /// An explicit value wins over the mode default in both directions.
    #[test]
    fn diagnostics_explicit_request_log_beats_mode_default() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(&file, "[server.diagnostics]\nrequest_log = true\n").unwrap();

        let config = Config::load(&file).unwrap();
        assert_eq!(config.server.diagnostics.request_log, Some(true));
        assert!(config.server.diagnostics.effective_request_log(false));

        std::fs::write(&file, "[server.diagnostics]\nrequest_log = false\n").unwrap();
        let config = Config::load(&file).unwrap();
        assert!(!config.server.diagnostics.effective_request_log(true));
    }

    /// Internal-endpoint access lists load, and a malformed entry or empty
    /// token is a startup error rather than a silently different policy.
    #[test]
    fn internal_endpoint_access_knobs_load_and_validate() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        let load = |toml: &str| {
            std::fs::write(&file, toml).unwrap();
            Config::load(&file).unwrap()
        };

        let config = load(
            "[server.metrics]\nenabled = true\nallow = [\"10.0.0.0/8\", \"192.0.2.7\"]\n\
             deny = [\"10.9.0.0/16\"]\ntoken = \"t0k3n\"\nlisten = \"127.0.0.1:9100\"\n\
             tls_cert = \"/c.pem\"\ntls_key = \"/k.pem\"\nclient_ca = \"/ca.pem\"\n\
             [server.diagnostics]\nallow = [\"::1\"]\ndeny = [\"::2\"]\ntoken = \"d1ag\"\n",
        );
        assert_eq!(
            config.server.metrics.allow,
            vec!["10.0.0.0/8".to_string(), "192.0.2.7".to_string()]
        );
        assert_eq!(config.server.metrics.deny, vec!["10.9.0.0/16".to_string()]);
        assert_eq!(config.server.metrics.token.as_deref(), Some("t0k3n"));
        assert_eq!(config.server.metrics.listen.as_deref(), Some("127.0.0.1:9100"));
        assert_eq!(config.server.metrics.client_ca.as_deref(), Some(Path::new("/ca.pem")));
        assert_eq!(config.server.diagnostics.token.as_deref(), Some("d1ag"));
        assert_eq!(config.server.diagnostics.deny, vec!["::2".to_string()]);
        config.validate().expect("valid access settings pass");
        // Debug never prints the tokens.
        let dbg = format!("{:?} {:?}", config.server.metrics, config.server.diagnostics);
        assert!(!dbg.contains("t0k3n") && !dbg.contains("d1ag"), "{dbg}");

        // Section absent: open ACL, no token, no separate listener.
        let defaults = load("");
        assert_eq!(defaults.server.metrics.allow, Vec::<String>::new());
        assert_eq!(defaults.server.metrics.deny, Vec::<String>::new());
        assert!(defaults.server.metrics.token.is_none());
        assert!(defaults.server.metrics.listen.is_none());
        assert_eq!(defaults.server.diagnostics.allow, Vec::<String>::new());
        // Section present but empty: same defaults.
        let present = load("[server.metrics]\nenabled = true\n[server.diagnostics]\n");
        assert!(present.server.metrics.allow.is_empty() && present.server.metrics.deny.is_empty());
        assert!(present.server.diagnostics.token.is_none());

        let expect_err = |toml: &str, needle: &str| {
            let err = load(toml).validate().unwrap_err().to_string();
            assert!(err.contains(needle), "{toml:?} → {err}");
        };
        expect_err("[server.metrics]\nallow = [\"10.0.0.0/33\"]\n", "[server.metrics] allow");
        expect_err("[server.metrics]\ndeny = [\"nope\"]\n", "[server.metrics] deny");
        expect_err("[server.diagnostics]\nallow = [\"localhost\"]\n", "[server.diagnostics] allow");
        expect_err("[server.metrics]\ndeny = [\"::ffff:0.0.0.0/64\"]\n", "wider than /96");
        assert!(
            load("[server.metrics]\ndeny = [\"::ffff:203.0.113.0/120\"]\n").validate().is_ok(),
            "a mapped range within /96 is accepted (matched as 203.0.113.0/24)"
        );
        expect_err("[server.metrics]\ntoken = \"  \"\n", "token");
        expect_err("[server.metrics]\nlisten = \"not-an-addr\"\n", "listen");
        expect_err("[server.metrics]\ntls_cert = \"/c\"\ntls_key = \"/k\"\n", "set listen too");
        expect_err(
            "[server.metrics]\nlisten = \"127.0.0.1:9100\"\ntls_cert = \"/c\"\n",
            "set together",
        );
        expect_err(
            "[server.metrics]\nlisten = \"127.0.0.1:9100\"\nclient_ca = \"/ca\"\n",
            "requires tls_cert",
        );
    }

    #[test]
    fn diagnostics_section_parses_every_field() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            "[server.diagnostics]\nrequest_log = true\notlp_endpoint = \"http://127.0.0.1:4318\"\n\
             otlp_protocol = \"grpc\"\n",
        )
        .unwrap();

        let config = Config::load(&file).unwrap();
        assert_eq!(config.server.diagnostics.request_log, Some(true));
        assert_eq!(
            config.server.diagnostics.otlp_endpoint.as_deref(),
            Some("http://127.0.0.1:4318")
        );
        assert_eq!(config.server.diagnostics.otlp_protocol.as_deref(), Some("grpc"));
    }

    #[test]
    fn test_env_var_overrides_diagnostics_otlp_protocol() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(&file, "[server.diagnostics]\notlp_protocol = \"http/protobuf\"\n").unwrap();

        let _env = EnvVars::set("EPHPM_SERVER__DIAGNOSTICS__OTLP_PROTOCOL", "grpc");
        let config = Config::load(&file).unwrap();
        assert_eq!(config.server.diagnostics.otlp_protocol.as_deref(), Some("grpc"));
    }

    #[test]
    fn test_env_var_overrides_diagnostics_request_log() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(&file, "[server.diagnostics]\nrequest_log = false\n").unwrap();

        let _env = EnvVars::set("EPHPM_SERVER__DIAGNOSTICS__REQUEST_LOG", "true");
        let config = Config::load(&file).unwrap();
        assert_eq!(config.server.diagnostics.request_log, Some(true));
    }

    #[test]
    fn test_env_var_overrides_diagnostics_otlp_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(&file, "[server]\nlisten = \"0.0.0.0:8080\"\n").unwrap();

        let _env = EnvVars::set("EPHPM_SERVER__DIAGNOSTICS__OTLP_ENDPOINT", "http://otel:4318");
        let config = Config::load(&file).unwrap();
        assert_eq!(config.server.diagnostics.otlp_endpoint.as_deref(), Some("http://otel:4318"));
    }

    #[test]
    fn cluster_disabled_empty_secret_is_ok() {
        // Single-node (clustering off) is never affected by the gate.
        let cfg = ClusterConfig::default();
        assert!(!cfg.enabled);
        assert_eq!(cfg.secret, "");
        assert!(cfg.ensure_secure().is_ok());
    }

    #[test]
    fn cluster_enabled_empty_secret_fails_closed() {
        let cfg = ClusterConfig { enabled: true, ..ClusterConfig::default() };
        let err = cfg.ensure_secure().expect_err("empty secret + enabled must fail closed");
        assert!(err.contains("secret"), "error should mention the secret: {err}");
        assert!(err.contains("allow_insecure_no_auth"), "error should point at the opt-in: {err}");
    }

    #[test]
    fn cluster_enabled_with_secret_is_ok() {
        let cfg = ClusterConfig {
            enabled: true,
            secret: "s3cret-value".to_string(),
            ..ClusterConfig::default()
        };
        assert!(cfg.ensure_secure().is_ok());
    }

    #[test]
    fn cluster_enabled_empty_secret_opt_in_bypasses_gate() {
        let cfg = ClusterConfig {
            enabled: true,
            allow_insecure_no_auth: true,
            ..ClusterConfig::default()
        };
        assert!(
            cfg.ensure_secure().is_ok(),
            "explicit allow_insecure_no_auth must bypass the gate"
        );
    }

    #[test]
    fn test_default_config() {
        let config = Config::default_config().expect("default config should load");
        assert_eq!(config.server.listen, "0.0.0.0:8080");
        assert_eq!(config.php.max_execution_time, 30);
        assert_eq!(config.php.memory_limit, None);
        assert_eq!(config.php.memory_limit_max, None);
        assert_eq!(config.server.index_files, vec!["index.php", "index.html"]);
    }

    // ── [php] mode ───────────────────────────────────────────────────────

    /// The struct default is per-request mode.
    #[test]
    fn mode_defaults_to_per_request() {
        assert_eq!(PhpConfig::default().mode, PhpMode::PerRequest);
        assert!(!PhpConfig::default().is_worker_mode());
        let config = Config::default_config().expect("default config should load");
        assert_eq!(config.php.mode, PhpMode::PerRequest);
    }

    /// `[php]` section present but `mode` absent must resolve to the default,
    /// not be zeroed by a section-level derive.
    #[test]
    fn mode_section_present_absent_field_is_per_request() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(&file, "[php]\nmax_execution_time = 60\n").unwrap();

        let config = Config::load(&file).unwrap();
        assert_eq!(
            config.php.mode,
            PhpMode::PerRequest,
            "a partial [php] section must not change the mode default"
        );
    }

    /// Both spellings parse; anything else — including the pre-rename `"fpm"`
    /// and case variants (the enum is exact-match, unlike the old
    /// case-insensitive string) — is a load error naming the value.
    #[test]
    fn mode_parses_exactly_and_rejects_unknown_values() {
        let dir = tempfile::tempdir().unwrap();

        let per_request = dir.path().join("per_request.toml");
        std::fs::write(&per_request, "[php]\nmode = \"per_request\"\n").unwrap();
        assert_eq!(Config::load(&per_request).unwrap().php.mode, PhpMode::PerRequest);

        let worker = dir.path().join("worker.toml");
        std::fs::write(&worker, "[php]\nmode = \"worker\"\n").unwrap();
        let config = Config::load(&worker).unwrap();
        assert_eq!(config.php.mode, PhpMode::Worker);
        assert!(config.php.is_worker_mode());

        for bad in ["fpm", "workr", "Worker", "WORKER", "spawn_blocking"] {
            let file = dir.path().join(format!("bad-{bad}.toml"));
            std::fs::write(&file, format!("[php]\nmode = \"{bad}\"\n")).unwrap();
            assert!(
                Config::load(&file).is_err(),
                "mode = {bad:?} must fail to load, not silently fall back"
            );
        }
    }

    /// The mode flips via env with no code change.
    #[test]
    fn mode_env_override_parses() {
        let _env = EnvVars::set("EPHPM_PHP__MODE", "worker");
        let config = Config::default_config().unwrap();
        assert_eq!(config.php.mode, PhpMode::Worker);
    }

    // ── removed keys (pre-v0.9 concurrency config) ───────────────────────

    /// Every pre-rename `[php]` key is a **load error naming the key** — an
    /// old config must fail fast with an actionable message, never silently
    /// drop an operator's concurrency cap or worker settings. The new-name
    /// hints live in the migration table (site/content/reference/config.md);
    /// serde's unknown-field error names the rejected key and the accepted
    /// ones.
    #[test]
    fn removed_php_keys_are_load_errors_naming_the_key() {
        let dir = tempfile::tempdir().unwrap();
        for (key, line) in [
            ("workers", "workers = 8"),
            ("fpm_engine", "fpm_engine = \"pool\""),
            ("worker_count", "worker_count = 4"),
            ("worker_backlog", "worker_backlog = 16"),
            ("overload_policy", "overload_policy = \"shed\""),
            ("worker_script", "worker_script = \"worker.php\""),
            ("worker_max_requests", "worker_max_requests = 100"),
            ("worker_boot_timeout", "worker_boot_timeout = 10"),
            ("worker_populate_superglobals", "worker_populate_superglobals = true"),
            ("worker_stream_threshold", "worker_stream_threshold = 4096"),
        ] {
            let file = dir.path().join(format!("removed-{key}.toml"));
            std::fs::write(&file, format!("[php]\n{line}\n")).unwrap();
            let err = Config::load(&file).expect_err(&format!("[php] {key} must be rejected"));
            let msg = err.to_string();
            assert!(msg.contains(key), "the error must name the rejected key {key}: {msg}");
        }
    }

    /// The `[php.worker]` subsection is strict too: an unknown key under it —
    /// e.g. an old top-level name pasted in — fails to load naming the key.
    #[test]
    fn php_worker_subsection_rejects_unknown_keys() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(&file, "[php.worker]\nworker_count = 4\n").unwrap();
        let err = Config::load(&file).expect_err("[php.worker] worker_count must be rejected");
        assert!(err.to_string().contains("worker_count"), "unhelpful error: {err}");
    }

    // ── [php] per-site concurrency fairness (F-DoS-1) ────────────────────

    /// Both knobs default to `0` — from the struct default, an empty file, and a
    /// `[php]` section that omits them (the serde section-default trap).
    #[test]
    fn per_site_concurrency_knobs_default_to_zero() {
        assert_eq!(PhpConfig::default().per_site_max_concurrency, 0);
        assert_eq!(PhpConfig::default().per_site_reserved, 0);
        let config = Config::default_config().expect("default config should load");
        assert_eq!(config.php.per_site_max_concurrency, 0);
        assert_eq!(config.php.per_site_reserved, 0);

        let dir = tempfile::tempdir().unwrap();
        let partial = dir.path().join("partial.toml");
        std::fs::write(&partial, "[php]\nmax_execution_time = 60\n").unwrap();
        let loaded = Config::load(&partial).unwrap();
        assert_eq!(loaded.php.per_site_max_concurrency, 0);
        assert_eq!(loaded.php.per_site_reserved, 0);
    }

    /// The knobs parse and the `EPHPM_PHP__*` overrides reach them.
    #[test]
    fn per_site_concurrency_knobs_parse() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(&file, "[php]\nper_site_max_concurrency = 8\nper_site_reserved = 2\n")
            .unwrap();
        let config = Config::load(&file).unwrap();
        assert_eq!(config.php.per_site_max_concurrency, 8);
        assert_eq!(config.php.per_site_reserved, 2);
        config.validate().expect("reserved <= max is valid");
    }

    /// A reservation above the explicit ceiling is a hard startup error, not a
    /// silent clamp.
    #[test]
    fn per_site_reserved_above_max_is_a_validation_error() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(&file, "[php]\nper_site_max_concurrency = 4\nper_site_reserved = 9\n")
            .unwrap();
        let config = Config::load(&file).unwrap();
        let err = config.validate().expect_err("reserved > max must be rejected");
        assert!(err.to_string().contains("per_site_reserved"), "unhelpful error: {err}");
    }

    // ── [php] admission (issue #442 / PR #443 escape hatch) ──────────────

    /// The default is the shipped FIFO-fair behaviour — from the struct
    /// default, from an empty file, and from a `[php]` section that exists but
    /// omits the field (the serde section-default trap).
    #[test]
    fn admission_defaults_to_fifo() {
        assert_eq!(PhpConfig::default().admission, AdmissionPolicy::Fifo);
        let config = Config::default_config().expect("default config should load");
        assert_eq!(config.php.admission, AdmissionPolicy::Fifo);

        let dir = tempfile::tempdir().unwrap();
        let partial = dir.path().join("partial.toml");
        std::fs::write(&partial, "[php]\nmax_execution_time = 60\n").unwrap();
        assert_eq!(
            Config::load(&partial).unwrap().php.admission,
            AdmissionPolicy::Fifo,
            "a partial [php] section must not flip the admission policy"
        );
    }

    /// Explicit `barge` parses — the operator escape hatch is reachable.
    #[test]
    fn admission_barge_parses() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(&file, "[php]\nadmission = \"barge\"\n").unwrap();
        assert_eq!(Config::load(&file).unwrap().php.admission, AdmissionPolicy::Barge);
    }

    /// An unrecognised value is a hard startup error naming the key, never a
    /// silent fallback to either policy.
    #[test]
    fn admission_invalid_value_errors() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(&file, "[php]\nadmission = \"lifo\"\n").unwrap();
        let err = Config::load(&file).expect_err("an unknown admission policy must fail");
        let msg = err.to_string();
        assert!(msg.contains("admission"), "the error must name the key: {msg}");
    }

    /// The bench harness flips the policy via env with no config-file change:
    /// `EPHPM_PHP__ADMISSION=barge` must parse.
    #[test]
    fn admission_env_override_parses() {
        let _env = EnvVars::set("EPHPM_PHP__ADMISSION", "barge");
        let config = Config::default_config().unwrap();
        assert_eq!(config.php.admission, AdmissionPolicy::Barge);
    }

    // ── [php] overload / shed_after_ms (issue #301) ──────────────────────

    /// Shedding is OFF unless asked for — from the struct default, from an
    /// empty file, and from a `[php]` section that exists but omits the field
    /// (the serde section-default trap). Behaviour must be byte-identical to
    /// releases before the knob existed.
    #[test]
    fn overload_defaults_to_wait() {
        assert_eq!(PhpConfig::default().overload, None);
        assert_eq!(PhpConfig::default().shed_after_ms, 0);

        let dir = tempfile::tempdir().unwrap();

        let empty = dir.path().join("empty.toml");
        std::fs::write(&empty, "").unwrap();
        let config = Config::load(&empty).unwrap();
        assert_eq!(config.effective_overload(), OverloadPolicy::Wait);
        assert!(!config.overload_from_preview_preset());

        // `[php]` present, field absent.
        let partial = dir.path().join("partial.toml");
        std::fs::write(&partial, "[php]\nmemory_limit = \"128M\"\n").unwrap();
        assert_eq!(Config::load(&partial).unwrap().effective_overload(), OverloadPolicy::Wait);

        // `[server]` present without `preview` must not flip it either.
        let server_only = dir.path().join("server.toml");
        std::fs::write(&server_only, "[server]\nlisten = \"0.0.0.0:8080\"\n").unwrap();
        assert_eq!(Config::load(&server_only).unwrap().effective_overload(), OverloadPolicy::Wait);
    }

    /// Explicit values parse, and an unknown one is a hard startup error rather
    /// than a silent fallback to `wait` (which would look like working config
    /// while shedding nothing).
    #[test]
    fn overload_parses_and_rejects_unknown_values() {
        let dir = tempfile::tempdir().unwrap();

        let shed = dir.path().join("shed.toml");
        std::fs::write(&shed, "[php]\noverload = \"shed\"\nshed_after_ms = 250\n").unwrap();
        let config = Config::load(&shed).unwrap();
        assert_eq!(config.php.overload, Some(OverloadPolicy::Shed));
        assert_eq!(config.php.shed_after_ms, 250);
        assert_eq!(config.effective_overload(), OverloadPolicy::Shed);

        let bad = dir.path().join("bad.toml");
        std::fs::write(&bad, "[php]\noverload = \"drop\"\n").unwrap();
        assert!(Config::load(&bad).is_err(), "an unknown overload value must fail to load");
    }

    /// `[server] preview = true` supplies `shed` for an unset policy — a
    /// preview box should answer a saturating client rather than absorb it —
    /// and an explicit value still wins, including an explicit `"wait"` (the
    /// documented way to opt out of the preset).
    #[test]
    fn preview_preset_supplies_shed_but_explicit_wins() {
        let dir = tempfile::tempdir().unwrap();

        let preview = dir.path().join("preview.toml");
        std::fs::write(&preview, "[server]\npreview = true\n").unwrap();
        let config = Config::load(&preview).unwrap();
        assert_eq!(config.effective_overload(), OverloadPolicy::Shed);
        assert!(config.overload_from_preview_preset(), "startup must name the preset");

        let opted_out = dir.path().join("opted-out.toml");
        std::fs::write(&opted_out, "[server]\npreview = true\n\n[php]\noverload = \"wait\"\n")
            .unwrap();
        let config = Config::load(&opted_out).unwrap();
        assert_eq!(
            config.effective_overload(),
            OverloadPolicy::Wait,
            "an explicit value must beat the preview preset"
        );
        assert!(!config.overload_from_preview_preset());
    }

    /// Both knobs are reachable from the environment, which is how the overload
    /// lab and container deployments set them.
    #[test]
    fn overload_env_override_parses() {
        let _policy = EnvVars::set("EPHPM_PHP__OVERLOAD", "shed");
        let _after = EnvVars::set("EPHPM_PHP__SHED_AFTER_MS", "150");
        let config = Config::default_config().unwrap();
        assert_eq!(config.php.overload, Some(OverloadPolicy::Shed));
        assert_eq!(config.php.shed_after_ms, 150);
        assert_eq!(config.effective_overload(), OverloadPolicy::Shed);
    }

    // ── [php] crash_containment ──────────────────────────────────────────

    /// Containment is OFF unless explicitly requested — from the struct
    /// default, from an empty file, and from a `[php]` section that exists but
    /// omits the field (the serde section-default trap).
    #[test]
    fn crash_containment_defaults_to_off() {
        assert!(!PhpConfig::default().crash_containment);
        assert!(!PhpConfig::default().is_crash_containment_active());

        let dir = tempfile::tempdir().unwrap();

        let empty = dir.path().join("empty.toml");
        std::fs::write(&empty, "").unwrap();
        assert!(!Config::load(&empty).unwrap().php.crash_containment);

        // `[php]` present, field absent — must still be off.
        let partial = dir.path().join("partial.toml");
        std::fs::write(&partial, "[php]\nmemory_limit = \"128M\"\n").unwrap();
        let config = Config::load(&partial).unwrap();
        assert!(
            !config.php.crash_containment,
            "a present [php] section without the field must not enable containment"
        );
        assert!(!config.php.is_crash_containment_active());
    }

    /// Requested in per-request mode (the default) → active. A bare
    /// `crash_containment = true` arms with no other config: the per-request
    /// pool is the only engine, and its threads are ePHPm-owned and retirable.
    #[test]
    fn crash_containment_arms_in_per_request_mode() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(&file, "[php]\ncrash_containment = true\n").unwrap();

        let config = Config::load(&file).unwrap();
        assert!(config.php.crash_containment);
        assert!(
            config.php.is_crash_containment_active(),
            "containment arms in per-request mode with no further config"
        );
    }

    /// Requested in worker mode → parsed but inert. Containment needs a thread
    /// ePHPm can retire between requests; a worker thread holds a booted
    /// framework whose state cannot be abandoned mid-flight. Startup warns
    /// (see `crates/ephpm/src/main.rs`).
    #[test]
    fn crash_containment_is_inert_in_worker_mode() {
        let dir = tempfile::tempdir().unwrap();
        let worker = dir.path().join("worker.toml");
        std::fs::write(&worker, "[php]\nmode = \"worker\"\ncrash_containment = true\n").unwrap();
        let config = Config::load(&worker).unwrap();
        assert!(config.php.crash_containment, "the field still parses");
        assert!(
            !config.php.is_crash_containment_active(),
            "containment must not arm in worker mode"
        );
    }

    /// The e2e harness and the lab flip it via env with no config edit.
    #[test]
    fn crash_containment_env_override_parses() {
        let _env = EnvVars::set("EPHPM_PHP__CRASH_CONTAINMENT", "true");
        let config = Config::default_config().unwrap();
        assert!(config.php.crash_containment);
        assert!(config.php.is_crash_containment_active());
    }

    #[test]
    fn test_load_valid_toml() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r#"
[server]
listen = "127.0.0.1:3000"
document_root = "/srv/app"
index_files = ["app.php"]

[php]
max_execution_time = 60
memory_limit = "256M"
ini_overrides = [["display_errors", "On"]]
"#,
        )
        .unwrap();

        let config = Config::load(&file).unwrap();
        assert_eq!(config.server.listen, "127.0.0.1:3000");
        assert_eq!(config.server.document_root, PathBuf::from("/srv/app"));
        assert_eq!(config.server.index_files, vec!["app.php"]);
        assert_eq!(config.php.max_execution_time, 60);
        assert_eq!(config.php.memory_limit.as_deref(), Some("256M"));
        assert_eq!(config.php.ini_overrides.len(), 1);
        assert_eq!(config.php.ini_overrides[0], ["display_errors", "On"]);
    }

    #[test]
    fn test_load_partial_toml_fills_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r#"
[server]
listen = "127.0.0.1:3000"
"#,
        )
        .unwrap();

        let config = Config::load(&file).unwrap();
        assert_eq!(config.server.listen, "127.0.0.1:3000");
        // Unspecified fields use defaults
        assert_eq!(config.server.document_root, PathBuf::from("."));
        assert_eq!(config.php.max_execution_time, 30);
        assert_eq!(config.php.memory_limit, None);
        assert_eq!(config.php.memory_limit_max, None);
    }

    #[test]
    fn test_load_missing_file_uses_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("nonexistent.toml");

        // figment Toml::file is non-strict — missing file falls through to defaults
        let config = Config::load(&file).unwrap();
        assert_eq!(config.server.listen, "0.0.0.0:8080");
        assert_eq!(config.php.max_execution_time, 30);
    }

    #[test]
    fn test_env_var_overrides_toml() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r#"
[server]
listen = "0.0.0.0:8080"
"#,
        )
        .unwrap();

        let _env = EnvVars::set("EPHPM_SERVER__LISTEN", "127.0.0.1:9090");
        let config = Config::load(&file).unwrap();
        assert_eq!(config.server.listen, "127.0.0.1:9090");
    }

    #[test]
    fn test_env_var_override_without_file() {
        let _env = EnvVars::set("EPHPM_PHP__MEMORY_LIMIT", "256M");
        let config = Config::default_config().unwrap();
        assert_eq!(config.php.memory_limit.as_deref(), Some("256M"));
    }

    // ── `conf.d` config includes ────────────────────────────────────────
    //
    // A `conf.d` directory next to the main config file is folded into the
    // figment chain between the base file and the environment: base
    // `config.toml` → `conf.d/*.toml` (sorted, last-wins) → `EPHPM_*` env.

    /// Write `config.toml` plus an optional set of `conf.d/<name>` fragments in
    /// a fresh tempdir, returning the dir (keep it alive) and the config path.
    fn write_conf_d_layout(base: &str, fragments: &[(&str, &str)]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.toml");
        std::fs::write(&file, base).unwrap();
        if !fragments.is_empty() {
            let conf_d = dir.path().join("conf.d");
            std::fs::create_dir(&conf_d).unwrap();
            for (name, body) in fragments {
                std::fs::write(conf_d.join(name), body).unwrap();
            }
        }
        (dir, file)
    }

    /// A single fragment overrides a scalar from the base file; fields the
    /// fragment does not touch are preserved.
    #[test]
    fn conf_d_fragment_overrides_base_scalar() {
        let (_dir, file) = write_conf_d_layout(
            "[server]\nlisten = \"0.0.0.0:8080\"\ndocument_root = \"/srv/base\"\n",
            &[("10-listen.toml", "[server]\nlisten = \"127.0.0.1:9000\"\n")],
        );
        let config = Config::load(&file).unwrap();
        // Fragment wins over the base value.
        assert_eq!(config.server.listen, "127.0.0.1:9000");
        // A base field the fragment never mentions survives untouched.
        assert_eq!(config.server.document_root, PathBuf::from("/srv/base"));
    }

    /// Fragments apply in lexical file-name order, so `20-*.toml` overrides
    /// `10-*.toml` regardless of the order `read_dir` happened to yield them.
    #[test]
    fn conf_d_fragments_apply_in_sorted_order() {
        let (_dir, file) = write_conf_d_layout(
            "[server]\nlisten = \"0.0.0.0:8080\"\n",
            &[
                ("20-late.toml", "[server]\nlisten = \"127.0.0.1:2222\"\n"),
                ("10-early.toml", "[server]\nlisten = \"127.0.0.1:1111\"\n"),
            ],
        );
        let config = Config::load(&file).unwrap();
        assert_eq!(
            config.server.listen, "127.0.0.1:2222",
            "the lexically last fragment (20-) must win over 10-"
        );
    }

    /// No `conf.d` directory loads exactly as a plain base file would — no
    /// error, base values intact.
    #[test]
    fn conf_d_absent_is_a_no_op() {
        let (_dir, file) = write_conf_d_layout("[server]\nlisten = \"0.0.0.0:8080\"\n", &[]);
        assert!(!file.parent().unwrap().join("conf.d").exists());
        let config = Config::load(&file).unwrap();
        assert_eq!(config.server.listen, "0.0.0.0:8080");
    }

    /// Env still wins over a value a fragment set — env precedence is unchanged.
    #[test]
    fn conf_d_fragment_is_overridden_by_env() {
        let (_dir, file) = write_conf_d_layout(
            "[server]\nlisten = \"0.0.0.0:8080\"\n",
            &[("10-listen.toml", "[server]\nlisten = \"127.0.0.1:9000\"\n")],
        );
        let _env = EnvVars::set("EPHPM_SERVER__LISTEN", "127.0.0.1:7777");
        let config = Config::load(&file).unwrap();
        assert_eq!(
            config.server.listen, "127.0.0.1:7777",
            "EPHPM_* env must still override a fragment value"
        );
    }

    /// Non-`.toml` files and dotfiles in `conf.d` are ignored, so an editor
    /// backup or a stray note cannot silently change the config.
    #[test]
    fn conf_d_ignores_non_toml_and_dotfiles() {
        let (_dir, file) = write_conf_d_layout(
            "[server]\nlisten = \"0.0.0.0:8080\"\n",
            &[
                ("notes.txt", "[server]\nlisten = \"127.0.0.1:1\"\n"),
                (".10-listen.toml", "[server]\nlisten = \"127.0.0.1:2\"\n"),
            ],
        );
        let config = Config::load(&file).unwrap();
        assert_eq!(config.server.listen, "0.0.0.0:8080");
    }

    /// A fragment that re-specifies an array-valued key REPLACES the array —
    /// figment `.merge` semantics, not `.admerge` append. The base elements
    /// are gone; only the fragment's remain.
    #[test]
    fn conf_d_fragment_replaces_array_rather_than_appending() {
        let (_dir, file) = write_conf_d_layout(
            "[cluster]\njoin = [\"base-a:7946\", \"base-b:7946\"]\n",
            &[("10-join.toml", "[cluster]\njoin = [\"frag:7946\"]\n")],
        );
        let config = Config::load(&file).unwrap();
        assert_eq!(
            config.cluster.join,
            vec!["frag:7946".to_string()],
            "a fragment array must replace the base array wholesale, not append to it"
        );
    }

    /// A fragment that exists but does not parse is a `ConfigError::Load`,
    /// never silently skipped — a typo in `conf.d/20-php.toml` must not boot
    /// the server with `10-*` applied and `20-*` quietly missing.
    #[test]
    fn conf_d_malformed_fragment_is_a_load_error() {
        let (_dir, file) = write_conf_d_layout(
            "[server]\nlisten = \"0.0.0.0:8080\"\n",
            &[("10-broken.toml", "[server\nlisten = \"127.0.0.1:9000\"\n")],
        );
        let err = Config::load(&file).unwrap_err();
        assert!(
            matches!(err, ConfigError::Load(_)),
            "malformed fragment must surface as ConfigError::Load, got: {err}"
        );
    }

    /// A fragment that was enumerated but cannot be read (here: a dangling
    /// symlink, which `read_dir` yields and `file_type()` reports as a
    /// non-directory) is a `ConfigError::Load`. This is what `Toml::file_exact`
    /// buys over the lenient `Toml::file`, which checks `is_file()` first and
    /// would have contributed nothing for the same path.
    #[cfg(unix)]
    #[test]
    fn conf_d_unreadable_fragment_is_a_load_error() {
        let (dir, file) = write_conf_d_layout(
            "[server]\nlisten = \"0.0.0.0:8080\"\n",
            &[("10-ok.toml", "[server]\nlisten = \"127.0.0.1:9000\"\n")],
        );
        let conf_d = dir.path().join("conf.d");
        std::os::unix::fs::symlink(
            dir.path().join("does-not-exist.toml"),
            conf_d.join("20-dangling.toml"),
        )
        .unwrap();
        let err = Config::load(&file).unwrap_err();
        assert!(
            matches!(err, ConfigError::Load(_)),
            "unreadable fragment must surface as ConfigError::Load, got: {err}"
        );
    }

    // ── [db.sqlite] strict-key parsing ──────────────────────────────────
    //
    // The `[db.sqlite]` structs are `deny_unknown_fields` because their knobs
    // select a *mode*. The defect these pin: `per_site = true` on a binary that
    // predated the knob parsed fine, was dropped on the floor, and the node
    // came up in whole-database clustered mode — all tenants sharing one
    // database — with every health check green.

    /// Load a config from TOML, expecting the load to succeed. Deliberately
    /// does **not** call `validate()`: these tests are about which *keys*
    /// deserialize, not about whether the resulting combination is a coherent
    /// deployment.
    fn load_toml(toml: &str) -> Config {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(&file, toml).unwrap();
        Config::load(&file).unwrap_or_else(|e| panic!("expected a valid config, got: {e}\n{toml}"))
    }

    /// Load a config from TOML expecting the **load** (deserialize) step to
    /// fail, returning the error text.
    fn load_error(toml: &str) -> String {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(&file, toml).unwrap();
        match Config::load(&file) {
            Ok(_) => panic!("expected a load error for:\n{toml}"),
            Err(e) => e.to_string(),
        }
    }

    /// A misspelled mode knob must name the offending key and refuse to start,
    /// never parse-and-ignore.
    #[test]
    fn unknown_key_under_sqlite_replication_is_rejected() {
        let err = load_error(
            "[db.sqlite]\n\
             dir = \"/var/lib/ephpm/sites\"\n\
             \n\
             [db.sqlite.replication]\n\
             role = \"auto\"\n\
             per_sites = true\n",
        );
        assert!(
            err.contains("per_sites"),
            "the error must name the unknown key so an operator can find the typo, got: {err}"
        );
    }

    /// The same strictness one level up, and on the proxy block.
    #[test]
    fn unknown_key_under_sqlite_and_proxy_is_rejected() {
        let err = load_error("[db.sqlite]\nmax_open_db = 32\n");
        assert!(err.contains("max_open_db"), "unexpected: {err}");

        let err = load_error("[db.sqlite.proxy]\nmysql_listens = \"127.0.0.1:3306\"\n");
        assert!(err.contains("mysql_listens"), "unexpected: {err}");
    }

    /// Strictness must not cost the documented upgrade path: every knob that is
    /// declared — including the v0.7.0 removals kept purely so old configs keep
    /// parsing — still loads.
    #[test]
    fn known_and_deprecated_sqlite_keys_still_parse() {
        let config = load_toml(
            "[db.sqlite]\n\
             dir = \"/var/lib/ephpm/sites\"\n\
             engine = \"turso\"\n\
             max_open_dbs = 32\n\
             \n\
             [db.sqlite.sqld]\n\
             write_permits = 4\n\
             \n\
             [db.sqlite.replication]\n\
             role = \"auto\"\n\
             per_site = true\n\
             cdc_experimental = true\n\
             max_snapshot_bytes = 2048\n",
        );
        let sqlite = config.db.sqlite.expect("sqlite section present");
        assert!(sqlite.replication.per_site);
        assert_eq!(sqlite.replication.max_snapshot_bytes, 2048);
        // Removed-but-declared knobs parse (and warn at startup) rather than
        // hard-failing an upgrading config with "unknown field".
        assert!(sqlite.replication.cdc_experimental);
        assert_eq!(sqlite.sqld.and_then(|s| s.write_permits), Some(4));
    }

    /// `deny_unknown_fields` must not break the `EPHPM_` env-var override lane:
    /// figment's `Env::prefixed("EPHPM_").split("__")` feeds the same structs,
    /// so a strict struct that rejected its own env keys would be a regression.
    #[test]
    fn env_var_override_still_reaches_strict_sqlite_replication() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(&file, "[db.sqlite]\ndir = \"/var/lib/ephpm/sites\"\n").unwrap();

        let _env = EnvVars::set("EPHPM_DB__SQLITE__REPLICATION__PER_SITE", "true");
        let config = Config::load(&file).unwrap();
        let sqlite = config.db.sqlite.expect("sqlite section present");
        assert!(
            sqlite.replication.per_site,
            "an EPHPM_ env override must still reach a deny_unknown_fields struct"
        );
    }

    // ── strict-key parsing, every section ───────────────────────────────
    //
    // Extends the `[db.sqlite]` strictness above to the rest of the config.
    // Same defect, same reasoning: a key this binary does not know is far more
    // likely to be a typo — or a knob from a newer version — than something
    // safe to drop on the floor, and dropping it silently turns an operator's
    // explicit instruction into a no-op that every health check reports green.
    //
    // Two structs are deliberately NOT strict; see `config_root_stays_lenient`
    // and `deprecated_sqld_block_tolerates_its_own_removed_keys` for why.

    /// Every section that is `deny_unknown_fields`, with a minimal valid block
    /// plus one unknown key. Each case must fail the load *and* name the key.
    ///
    /// Table-driven so adding a section to the config means adding one line
    /// here, rather than quietly shipping a section that still swallows typos.
    #[test]
    fn unknown_keys_are_rejected_in_every_strict_section() {
        // (description, toml, the key the error must name)
        let cases: &[(&str, &str, &str)] = &[
            ("[server]", "[server]\nlistens = \"0.0.0.0:8080\"\n", "listens"),
            // `[server.host_map]` is a free-form alias → site-key table, so
            // its *entries* are never unknown keys; the strict surface is the
            // table's own name under `[server]`.
            (
                "[server.host_maps]",
                "[server]\n[server.host_maps]\n\"api.example.com\" = \"admin\"\n",
                "host_maps",
            ),
            ("[server.request]", "[server.request]\nmax_body_sizes = 1024\n", "max_body_sizes"),
            ("[server.timeouts]", "[server.timeouts]\nrequests = 30\n", "requests"),
            ("[server.response]", "[server.response]\nbogus_key = 1\n", "bogus_key"),
            ("[server.static]", "[server.static]\nbogus_key = 1\n", "bogus_key"),
            ("[server.php_etag_cache]", "[server.php_etag_cache]\nbogus_key = 1\n", "bogus_key"),
            ("[server.security]", "[server.security]\nbogus_key = 1\n", "bogus_key"),
            ("[server.logging]", "[server.logging]\nbogus_key = 1\n", "bogus_key"),
            ("[server.metrics]", "[server.metrics]\nbogus_key = 1\n", "bogus_key"),
            ("[server.diagnostics]", "[server.diagnostics]\nbogus_key = 1\n", "bogus_key"),
            ("[server.limits]", "[server.limits]\nbogus_key = 1\n", "bogus_key"),
            ("[server.file_cache]", "[server.file_cache]\nbogus_key = 1\n", "bogus_key"),
            ("[server.tls]", "[server.tls]\nbogus_key = 1\n", "bogus_key"),
            ("[server.http3]", "[server.http3]\nbogus_key = 1\n", "bogus_key"),
            ("[server.websocket]", "[server.websocket]\nbogus_key = 1\n", "bogus_key"),
            ("[server.tenant_network]", "[server.tenant_network]\nbogus_key = 1\n", "bogus_key"),
            (
                "[[server.proxy]]",
                "[[server.proxy]]\nupstream = \"http://127.0.0.1:9000\"\nbogus_key = 1\n",
                "bogus_key",
            ),
            ("[db]", "[db]\nbogus_key = 1\n", "bogus_key"),
            (
                "[db.mysql]",
                "[db.mysql]\nurl = \"mysql://u:p@127.0.0.1:3306/d\"\nbogus_key = 1\n",
                "bogus_key",
            ),
            (
                "[db.postgres]",
                "[db.postgres]\nurl = \"postgres://u:p@127.0.0.1:5432/d\"\nbogus_key = 1\n",
                "bogus_key",
            ),
            (
                "[db.mysql.replicas]",
                "[db.mysql]\nurl = \"mysql://u:p@127.0.0.1:3306/d\"\n\
                 \n[db.mysql.replicas]\nurls = []\nbogus_key = 1\n",
                "bogus_key",
            ),
            // A misspelt `retention` must not silently keep every backup
            // forever (or a misspelt `enabled` leave backups off).
            (
                "[db.sqlite.backup]",
                "[db.sqlite]\n[db.sqlite.backup]\nretention_days = 14\n",
                "retention_days",
            ),
            ("[db.read_write_split]", "[db.read_write_split]\nbogus_key = 1\n", "bogus_key"),
            ("[db.analysis]", "[db.analysis]\nbogus_key = 1\n", "bogus_key"),
            // A misspelt `allow_insecure_no_auth` must not silently leave the
            // shared SQL wire listeners unauthenticated.
            (
                "[db.wire_auth]",
                "[db.wire_auth]\nallow_insecure_no_auths = true\n",
                "allow_insecure_no_auths",
            ),
            ("[kv]", "[kv]\nbogus_key = 1\n", "bogus_key"),
            ("[kv.redis_compat]", "[kv.redis_compat]\nbogus_key = 1\n", "bogus_key"),
            // A misspelt `on_shutdown` must not silently leave snapshots on
            // their default.
            ("[kv.snapshot]", "[kv.snapshot]\non_shutdwon = false\n", "on_shutdwon"),
            ("[php]", "[php]\nmemory_limits = \"256M\"\n", "memory_limits"),
            // A misspelt ceiling must not silently leave tenants unbounded.
            ("[php]", "[php]\nmax_memory_limit = \"256M\"\n", "max_memory_limit"),
            // A misspelt `debug_workers` must not silently leave the Xdebug
            // debug lane at its default.
            ("[php.worker]", "[php.worker]\ndebug_worker_cap = 2\n", "debug_worker_cap"),
            ("[cluster]", "[cluster]\nenabled_typo = true\n", "enabled_typo"),
            ("[cluster.channel]", "[cluster.channel]\nbogus_key = 1\n", "bogus_key"),
            ("[cluster.kv]", "[cluster.kv]\nbogus_key = 1\n", "bogus_key"),
            ("[opcache]", "[opcache]\nbogus_key = 1\n", "bogus_key"),
            (
                "[[middleware]]",
                "[[middleware]]\nlibrary = \"jwt\"\norder = 10\nbogus_key = 1\n",
                "bogus_key",
            ),
            (
                "[[server.rewrite]]",
                "[[server.rewrite]]\nregex = \"^/l/(.*)$\"\nto = \"/l.php?i=${1}\"\nbogus_key = 1\n",
                "bogus_key",
            ),
            // A misspelt `[cron]` knob must not silently disable the scheduler.
            ("[cron]", "[cron]\nenabledd = true\n", "enabledd"),
            (
                "[[cron.jobs]]",
                "[[cron.jobs]]\nname = \"j\"\nschedule = \"* * * * *\"\n\
                 command = [\"true\"]\nbogus_key = 1\n",
                "bogus_key",
            ),
        ];

        for (section, toml, key) in cases {
            let err = load_error(toml);
            assert!(
                err.contains(key),
                "{section}: the error must name the unknown key {key:?} so an operator can \
                 find the typo, got: {err}"
            );
        }
    }

    // ── [cron] / [[cron.jobs]] ───────────────────────────────────────────

    /// Absent `[cron]` is the off default: no scheduler, UTC, cap 4.
    #[test]
    fn cron_defaults_are_off() {
        let cfg = load_toml("");
        assert!(!cfg.cron.enabled);
        assert_eq!(cfg.cron.timezone, "UTC");
        assert_eq!(cfg.cron.max_concurrent, 4);
        assert_eq!(cfg.cron.max_jobs_per_site, 20);
        assert!(cfg.cron.jobs.is_empty());
        cfg.validate().unwrap();
    }

    /// A well-formed siteless job and its parsed accessors.
    #[test]
    fn cron_siteless_job_parses_and_validates() {
        let cfg = load_toml(
            "[cron]\nenabled = true\n\n[[cron.jobs]]\nname = \"cleanup\"\n\
             schedule = \"*/15 * * * *\"\ncommand = [\"maintenance\", \"--sweep\"]\n",
        );
        cfg.validate().unwrap();
        let job = &cfg.cron.jobs[0];
        assert_eq!(job.name, "cleanup");
        assert!(job.site.is_none());
        assert!(!job.is_php_command());
        assert_eq!(job.timeout_duration().unwrap(), std::time::Duration::from_secs(3600));
        assert_eq!(job.concurrency_policy_parsed().unwrap(), ConcurrencyPolicy::Forbid);
        assert!(job.starting_deadline_duration().unwrap().is_none());
    }

    /// A syntactically valid but never-matching schedule (31 February) is
    /// rejected at startup, not left to burn the full search every tick.
    #[test]
    fn cron_never_matching_schedule_rejected() {
        let cfg = load_toml(
            "[[cron.jobs]]\nname = \"never\"\nschedule = \"0 0 31 2 *\"\ncommand = [\"a\"]\n",
        );
        let err = cfg.validate().expect_err("a never-firing schedule must fail").to_string();
        assert!(err.contains("never fires"), "{err}");
        assert!(err.contains("\"never\""), "{err}");
    }

    /// Duplicate job names fail closed, naming the collision.
    #[test]
    fn cron_duplicate_names_rejected() {
        let cfg = load_toml(
            "[[cron.jobs]]\nname = \"j\"\nschedule = \"* * * * *\"\ncommand = [\"a\"]\n\
             [[cron.jobs]]\nname = \"j\"\nschedule = \"* * * * *\"\ncommand = [\"b\"]\n",
        );
        let err = cfg.validate().expect_err("duplicate names must fail").to_string();
        assert!(err.contains("duplicate"), "{err}");
        assert!(err.contains("\"j\""), "{err}");
    }

    /// A `.php` command with no site is a config error (siteless runs a plain
    /// binary on the leader; PHP needs a tenant).
    #[test]
    fn cron_php_without_site_rejected() {
        let cfg = load_toml(
            "[[cron.jobs]]\nname = \"j\"\nschedule = \"* * * * *\"\n\
             command = [\"artisan.php\", \"queue:work\"]\n",
        );
        let err = cfg.validate().expect_err("php without site must fail").to_string();
        assert!(err.contains("no site"), "{err}");
    }

    /// Bad schedule / timezone / timeout / policy each fail closed, and the
    /// error names the job and the field so the operator can find it (G2/G3).
    #[test]
    fn cron_bad_fields_rejected() {
        let bad_sched =
            load_toml("[[cron.jobs]]\nname = \"j\"\nschedule = \"nope\"\ncommand = [\"a\"]\n");
        let err = bad_sched.validate().expect_err("bad schedule").to_string();
        assert!(err.contains("\"j\" schedule"), "{err}");

        let bad_tz = load_toml(
            "[[cron.jobs]]\nname = \"j\"\nschedule = \"* * * * *\"\n\
             timezone = \"Mars/Olympus\"\ncommand = [\"a\"]\n",
        );
        let err = bad_tz.validate().expect_err("bad timezone").to_string();
        assert!(err.contains("\"j\" timezone") && err.contains("Mars/Olympus"), "{err}");

        let bad_default_tz = load_toml(
            "[cron]\ntimezone = \"Nowhere/Land\"\n\n[[cron.jobs]]\nname = \"j\"\nschedule = \"* * * * *\"\ncommand = [\"a\"]\n",
        );
        let err = bad_default_tz.validate().expect_err("bad [cron] timezone").to_string();
        assert!(err.contains("[cron] timezone"), "{err}");

        let zero_timeout = load_toml(
            "[[cron.jobs]]\nname = \"j\"\nschedule = \"* * * * *\"\n\
             timeout = \"0\"\ncommand = [\"a\"]\n",
        );
        let err = zero_timeout.validate().expect_err("zero timeout").to_string();
        assert!(err.contains("\"j\" timeout"), "{err}");

        let bad_policy = load_toml(
            "[[cron.jobs]]\nname = \"j\"\nschedule = \"* * * * *\"\n\
             concurrency_policy = \"queue\"\ncommand = [\"a\"]\n",
        );
        let err = bad_policy.validate().expect_err("bad policy").to_string();
        assert!(err.contains("concurrency_policy") && err.contains("queue"), "{err}");

        let zero_concurrency = load_toml("[cron]\nmax_concurrent = 0\n");
        assert!(zero_concurrency.validate().is_err());

        let empty_command =
            load_toml("[[cron.jobs]]\nname = \"j\"\nschedule = \"* * * * *\"\ncommand = []\n");
        let err = empty_command.validate().expect_err("empty argv").to_string();
        assert!(err.contains("non-empty argv"), "{err}");
    }

    /// A1 — one-minute granularity: a six-field (seconds) expression is
    /// rejected at validation, naming the job and the field count.
    #[test]
    fn cron_seconds_field_is_rejected() {
        let cfg = load_toml(
            "[[cron.jobs]]\nname = \"fast\"\nschedule = \"*/30 * * * * *\"\ncommand = [\"a\"]\n",
        );
        let err = cfg.validate().expect_err("six fields must fail").to_string();
        assert!(err.contains("\"fast\" schedule"), "{err}");
        assert!(err.contains("exactly 5 fields") && err.contains("got 6"), "{err}");
        // A directory-cadence override is held to the same grammar.
        let cadence = load_toml("[cron]\ndirectory_hourly = \"0 * * * * *\"\n");
        let err = cadence.validate().expect_err("six-field cadence").to_string();
        assert!(err.contains("directory_hourly"), "{err}");
    }

    /// A5/A6 — a job that omits `timezone` resolves to `[cron] timezone`
    /// (itself defaulting to UTC); a per-job `timezone` overrides it.
    #[test]
    fn cron_job_timezone_defaults_to_the_section_and_a_job_can_override_it() {
        let cfg = load_toml(
            "[cron]\ntimezone = \"Europe/Berlin\"\n\n\
             [[cron.jobs]]\nname = \"inherits\"\nschedule = \"0 3 * * *\"\ncommand = [\"a\"]\n\n\
             [[cron.jobs]]\nname = \"overrides\"\nschedule = \"0 3 * * *\"\n\
             timezone = \"America/Chicago\"\ncommand = [\"a\"]\n",
        );
        cfg.validate().unwrap();
        let default_tz = &cfg.cron.timezone;
        assert_eq!(cfg.cron.jobs[0].timezone, None);
        assert_eq!(
            cfg.cron.jobs[0].timezone_resolved(default_tz).unwrap(),
            chrono_tz::Europe::Berlin
        );
        assert_eq!(
            cfg.cron.jobs[1].timezone_resolved(default_tz).unwrap(),
            chrono_tz::America::Chicago
        );
        // No `[cron] timezone` at all → UTC.
        let utc =
            load_toml("[[cron.jobs]]\nname = \"j\"\nschedule = \"* * * * *\"\ncommand = [\"a\"]\n");
        assert_eq!(utc.cron.jobs[0].timezone_resolved(&utc.cron.timezone).unwrap(), chrono_tz::UTC);
    }

    /// G7 — `command` is an argv array, never a shell string: a string value
    /// is a load (type) error naming the key; `.php` detection is on the first
    /// element only and case-insensitive.
    #[test]
    fn cron_command_is_argv_not_a_shell_string() {
        let err = load_error(
            "[[cron.jobs]]\nname = \"j\"\nschedule = \"* * * * *\"\ncommand = \"sh -c 'wp cron'\"\n",
        );
        assert!(err.contains("command"), "{err}");

        let dir = tempfile::tempdir().unwrap();
        let sites = dir.path().join("sites");
        std::fs::create_dir_all(sites.join("shop")).unwrap();
        let cfg = load_toml(&format!(
            "[server]\nsites_dir = {:?}\n\n\
             [[cron.jobs]]\nname = \"php\"\nsite = \"shop\"\nschedule = \"* * * * *\"\n\
             command = [\"Artisan.PHP\", \"schedule:run\"]\n\n\
             [[cron.jobs]]\nname = \"bin\"\nsite = \"shop\"\nschedule = \"* * * * *\"\n\
             command = [\"wp\", \"eval-file\", \"x.php\"]\n",
            sites.to_string_lossy(),
        ));
        cfg.validate().unwrap();
        assert!(cfg.cron.jobs[0].is_php_command(), "first element ends in .php (any case)");
        assert!(!cfg.cron.jobs[1].is_php_command(), "a .php later in argv does not make it PHP");
    }

    /// `suspend` and `starting_deadline` parse to the documented types.
    #[test]
    fn cron_suspend_and_starting_deadline_parse() {
        let cfg = load_toml(
            "[[cron.jobs]]\nname = \"j\"\nschedule = \"* * * * *\"\ncommand = [\"a\"]\n\
             suspend = true\nstarting_deadline = \"10m\"\ntimeout = \"90s\"\n",
        );
        cfg.validate().unwrap();
        let job = &cfg.cron.jobs[0];
        assert!(job.suspend);
        assert_eq!(
            job.starting_deadline_duration().unwrap(),
            Some(std::time::Duration::from_secs(600))
        );
        assert_eq!(job.timeout_duration().unwrap(), std::time::Duration::from_secs(90));
        let bad = load_toml(
            "[[cron.jobs]]\nname = \"j\"\nschedule = \"* * * * *\"\ncommand = [\"a\"]\n\
             starting_deadline = \"soon\"\n",
        );
        let err = bad.validate().expect_err("unparsable deadline").to_string();
        assert!(err.contains("starting_deadline"), "{err}");
    }

    /// A per-site job requires `[server] sites_dir`, and the named vhost must
    /// exist under it (fail-closed).
    #[test]
    fn cron_site_requires_sites_dir_and_existing_vhost() {
        // No sites_dir → error.
        let no_dir = load_toml(
            "[[cron.jobs]]\nname = \"j\"\nsite = \"shop\"\nschedule = \"0 3 * * *\"\n\
             command = [\"bin/cake.php\"]\n",
        );
        let err = no_dir.validate().expect_err("site needs sites_dir").to_string();
        assert!(err.contains("sites_dir"), "{err}");

        // sites_dir set but the vhost directory is missing → error naming it.
        let dir = tempfile::tempdir().unwrap();
        let sites = dir.path().join("sites");
        std::fs::create_dir_all(&sites).unwrap();
        let toml = format!(
            "[server]\nsites_dir = {:?}\n\n[[cron.jobs]]\nname = \"j\"\nsite = \"shop\"\n\
             schedule = \"0 3 * * *\"\ncommand = [\"bin/cake.php\"]\n",
            sites.to_string_lossy(),
        );
        let missing = load_toml(&toml);
        let err = missing.validate().expect_err("missing vhost").to_string();
        assert!(err.contains("shop"), "{err}");

        // Create the vhost dir → validates, and a .php command with a site is
        // allowed (runs via `ephpm php --site`).
        std::fs::create_dir_all(sites.join("shop")).unwrap();
        let ok = load_toml(&toml);
        ok.validate().unwrap();
        assert!(ok.cron.jobs[0].is_php_command());
    }

    /// The directory tier requires sites_dir.
    #[test]
    fn cron_directory_tier_requires_sites_dir() {
        let cfg = load_toml("[cron]\ndirectory_cron = true\n");
        let err = cfg.validate().expect_err("directory_cron needs sites_dir").to_string();
        assert!(err.contains("sites_dir"), "{err}");
    }

    /// F5 — the per-cron resource ceilings default to unset (the scheduler then
    /// derives them), and both section and per-job values parse.
    #[test]
    fn cron_resource_limits_default_unset_and_parse() {
        let def = load_toml("[cron]\n");
        assert_eq!(def.cron.memory_max, None);
        assert_eq!(def.cron.cpu_max, None);

        let cfg = load_toml(
            "[cron]\nmemory_max = \"512M\"\ncpu_max = 1.5\n\n\
             [[cron.jobs]]\nname = \"j\"\nschedule = \"* * * * *\"\ncommand = [\"a\"]\n\
             memory_max = \"0\"\ncpu_max = 0.0\n",
        );
        cfg.validate().unwrap();
        assert_eq!(cfg.cron.memory_max.as_deref(), Some("512M"));
        assert_eq!(cfg.cron.cpu_max, Some(1.5));
        assert_eq!(cfg.cron.jobs[0].memory_max.as_deref(), Some("0"));
        assert_eq!(cfg.cron.jobs[0].cpu_max, Some(0.0));
    }

    /// F5 — `parse_cron_memory_limit` resolves the three states: unset ⇒
    /// fallback, opt-out keyword ⇒ no ceiling, quantity ⇒ bytes (1024-based).
    #[test]
    fn cron_memory_limit_resolution() {
        let fb = Some(1024);
        assert_eq!(parse_cron_memory_limit("m", None, fb).unwrap(), Some(1024));
        for opt_out in ["0", "unlimited", "none", "-1", "NONE", " Unlimited "] {
            assert_eq!(
                parse_cron_memory_limit("m", Some(opt_out), fb).unwrap(),
                None,
                "{opt_out:?} is an opt-out"
            );
        }
        assert_eq!(parse_cron_memory_limit("m", Some("512M"), fb).unwrap(), Some(512 << 20));
        assert_eq!(parse_cron_memory_limit("m", Some("2G"), fb).unwrap(), Some(2 << 30));
        assert_eq!(parse_cron_memory_limit("m", Some("1048576"), fb).unwrap(), Some(1_048_576));
        assert!(parse_cron_memory_limit("[cron] memory_max", Some("lots"), fb).is_err());
    }

    /// F5 — `parse_cron_cpu_limit`: unset ⇒ fallback, `0` ⇒ no ceiling, a
    /// positive value ⇒ cores, negative/NaN ⇒ error.
    #[test]
    fn cron_cpu_limit_resolution() {
        let fb = Some(2.0);
        assert_eq!(parse_cron_cpu_limit("c", None, fb).unwrap(), Some(2.0));
        assert_eq!(parse_cron_cpu_limit("c", Some(0.0), fb).unwrap(), None);
        assert_eq!(parse_cron_cpu_limit("c", Some(1.5), fb).unwrap(), Some(1.5));
        assert!(parse_cron_cpu_limit("[cron] cpu_max", Some(-1.0), fb).is_err());
        assert!(parse_cron_cpu_limit("[cron] cpu_max", Some(f64::NAN), fb).is_err());
    }

    /// F5 — the derived defaults are sane: the CPU default is always present and
    /// at least one core; the memory default (when a budget is detectable) is
    /// strictly below that budget (≈ 33 %).
    #[test]
    fn cron_derived_defaults_are_sane() {
        let cpu = default_cron_cpu_cores().expect("cpu default is always present");
        assert!(cpu >= 1.0, "cpu default floored at 1.0, got {cpu}");
        if let Some(mem) = default_cron_memory_bytes() {
            let budget = detect_memory_budget().0.expect("budget present if default is");
            assert!(mem > 0 && mem < budget, "33% default {mem} must be below budget {budget}");
        }
    }

    /// M6 — the per-slot cron memory default divides the budget by
    /// `max_concurrent`, so the aggregate of all concurrent jobs stays within
    /// one node's budget (rather than each slot getting ≈ 33 %). Asserted as a
    /// ratio so it holds regardless of the host's absolute budget, and skipped
    /// where no budget is detectable (macOS/Windows).
    #[test]
    fn cron_memory_default_divides_budget_by_max_concurrent() {
        let Some(budget) = detect_memory_budget().0 else {
            return; // No budget probe on this platform; nothing to assert.
        };
        assert_eq!(default_cron_memory_bytes_per_slot(1), Some(budget));
        assert_eq!(default_cron_memory_bytes_per_slot(4), Some(budget / 4));
        // 0 is treated as 1 (never divides by zero).
        assert_eq!(default_cron_memory_bytes_per_slot(0), Some(budget));
        // The aggregate at the default max_concurrent=4 stays within budget,
        // unlike the ≈ 33 % single-job default (4 × budget/3 > budget).
        let per_slot = default_cron_memory_bytes_per_slot(4).unwrap();
        assert!(per_slot * 4 <= budget, "4 concurrent slots must fit the budget");
    }

    /// `[db.sqlite.backup]` absent (and present but off) is a usable default:
    /// off, 15 m cadence, 14 d retention, AWS addressing.
    #[test]
    fn db_backup_defaults_are_off_with_documented_cadence() {
        let cfg = load_toml("[db.sqlite]\n");
        let backup = &cfg.db.sqlite.as_ref().unwrap().backup;
        assert!(!backup.enabled);
        assert_eq!(backup.s3_bucket, None);
        assert_eq!(backup.s3_path, "ephpm/db");
        assert_eq!(backup.prefix(), "ephpm/db");
        assert_eq!(backup.interval().unwrap(), std::time::Duration::from_secs(15 * 60));
        assert_eq!(backup.retention().unwrap(), std::time::Duration::from_secs(14 * 86_400));
        assert_eq!(backup.region, "us-east-1");
        assert!(!backup.effective_path_style());
        cfg.validate().expect("the default is valid");

        let cfg = load_toml(
            "[db.sqlite]\n[db.sqlite.backup]\nendpoint = \"http://minio:9000\"\ns3_path = \
             \"/a/b/\"\n",
        );
        let backup = &cfg.db.sqlite.as_ref().unwrap().backup;
        assert!(backup.effective_path_style(), "a custom endpoint defaults to path style");
        assert_eq!(backup.prefix(), "a/b");
        // Disabled: nothing else is checked, so a half-written section is
        // not a startup error until it is switched on.
        cfg.validate().expect("disabled backups validate");
    }

    /// `enabled = true` needs a bucket, non-zero cadence and retention, a
    /// scheme on `endpoint`, and single-node or per-site mode.
    #[test]
    fn db_backup_enabled_is_validated_up_front() {
        let validate = |body: &str| -> Result<(), String> {
            let cfg = load_toml(&format!("[db.sqlite]\n[db.sqlite.backup]\n{body}"));
            cfg.validate().map_err(|e| e.to_string())
        };
        let err = validate("enabled = true\n").unwrap_err();
        assert!(err.contains("s3_bucket"), "{err}");
        let err = validate("enabled = true\ns3_bucket = \"Bad_Bucket\"\n").unwrap_err();
        assert!(err.contains("s3_bucket"), "{err}");
        let err = validate("enabled = true\ns3_bucket = \"b\"\ninterval = \"0\"\n").unwrap_err();
        assert!(err.contains("interval"), "{err}");
        let err = validate("enabled = true\ns3_bucket = \"b\"\ninterval = \"15\"\n").unwrap_err();
        assert!(err.contains("interval"), "{err}");
        let err = validate("enabled = true\ns3_bucket = \"b\"\nretention = \"0\"\n").unwrap_err();
        assert!(err.contains("retention"), "{err}");
        let err =
            validate("enabled = true\ns3_bucket = \"b\"\nendpoint = \"minio:9000\"\n").unwrap_err();
        assert!(err.contains("endpoint"), "{err}");
        let err = validate("enabled = true\ns3_bucket = \"b\"\nregion = \" \"\n").unwrap_err();
        assert!(err.contains("region"), "{err}");
        validate("enabled = true\ns3_bucket = \"ephpm-backups\"\nretention = \"30d\"\n")
            .expect("a complete single-node section validates");

        // Clustered backup is now allowed (v0.16.0: owner/primary-gated
        // scheduling + strip-on-restore reconciliation), every way clustering
        // can be selected.
        let clustered = |extra: &str| {
            let cfg = load_toml(&format!(
                "[db.sqlite]\n[db.sqlite.backup]\nenabled = true\ns3_bucket = \"b\"\n{extra}"
            ));
            cfg.validate()
        };
        clustered("[cluster]\nenabled = true\nsecret = \"s\"\n")
            .expect("clustered auto now allowed");
        clustered("[cluster]\nenabled = true\nsecret = \"s\"\n[db.sqlite.replication]\nrole = \"primary\"\n")
            .expect("clustered primary now allowed");
        clustered("[cluster]\nenabled = true\nsecret = \"s\"\n[db.sqlite.replication]\nrole = \"replica\"\n")
            .expect("clustered replica now allowed");
        // `role = "single"` forces single-node even with clustering on; still
        // allowed, as before.
        clustered("[cluster]\nenabled = true\nsecret = \"s\"\n[db.sqlite.replication]\nrole = \"single\"\n")
            .expect("role = single is unclustered");

        // `source`: parsed, default primary, rejected on a typo, accepted
        // case-insensitively.
        validate("enabled = true\ns3_bucket = \"b\"\nsource = \"replica\"\n")
            .expect("source = replica is accepted");
        validate("enabled = true\ns3_bucket = \"b\"\nsource = \"PRIMARY\"\n")
            .expect("source is case-insensitive");
        let err = validate("enabled = true\ns3_bucket = \"b\"\nsource = \"leader\"\n").unwrap_err();
        assert!(err.contains("source"), "{err}");
        assert!(err.contains("primary, replica"), "{err}");
    }

    /// A local-directory destination (`dir`) is an alternative to `s3_bucket`:
    /// exactly one is required, both is an error, neither is an error, and the
    /// S3 addressing knobs (`endpoint`) do not apply to `dir`.
    #[test]
    fn db_backup_local_dir_destination_is_validated() {
        let validate = |body: &str| -> Result<(), String> {
            let cfg = load_toml(&format!("[db.sqlite]\n[db.sqlite.backup]\n{body}"));
            cfg.validate().map_err(|e| e.to_string())
        };
        // dir only → ok (no bucket, no credentials needed).
        validate("enabled = true\ndir = \"/var/backups/ephpm\"\n")
            .expect("a local dir destination validates");
        // s3_bucket only → ok (unchanged).
        validate("enabled = true\ns3_bucket = \"b\"\n")
            .expect("an s3 bucket destination validates");
        // Both → error naming the exclusivity.
        let err = validate("enabled = true\ns3_bucket = \"b\"\ndir = \"/tmp/x\"\n").unwrap_err();
        assert!(err.contains("exactly one"), "{err}");
        // Neither → error naming both options.
        let err = validate("enabled = true\n").unwrap_err();
        assert!(err.contains("s3_bucket") && err.contains("dir"), "{err}");
        // dir + endpoint → error (crossed destinations).
        let err = validate("enabled = true\ndir = \"/tmp/x\"\nendpoint = \"http://minio:9000\"\n")
            .unwrap_err();
        assert!(err.contains("endpoint") && err.contains("local dir"), "{err}");
        // dir with interval/retention still validated the same way.
        let err = validate("enabled = true\ndir = \"/tmp/x\"\ninterval = \"0\"\n").unwrap_err();
        assert!(err.contains("interval"), "{err}");
        // The default (no dir) is None.
        assert_eq!(DbBackupConfig::default().dir, None);
    }

    /// The default `source` is `primary`, and the typed accessor maps the
    /// strings (and anything unrecognized, fail-safe) correctly.
    #[test]
    fn db_backup_source_defaults_to_primary_and_maps() {
        let dflt = DbBackupConfig::default();
        assert_eq!(dflt.source, "primary");
        assert_eq!(dflt.backup_source(), BackupSource::Primary);
        let replica = DbBackupConfig { source: "replica".into(), ..DbBackupConfig::default() };
        assert_eq!(replica.backup_source(), BackupSource::Replica);
        let caps = DbBackupConfig { source: "Replica".into(), ..DbBackupConfig::default() };
        assert_eq!(caps.backup_source(), BackupSource::Replica);
        // Unrecognized is fail-safe (validate() would have rejected it first).
        let junk = DbBackupConfig { source: "leader".into(), ..DbBackupConfig::default() };
        assert_eq!(junk.backup_source(), BackupSource::Primary);
    }

    /// `d` is a duration unit (`retention = "14d"`), alongside the others.
    #[test]
    fn duration_knob_accepts_days() {
        assert_eq!(
            parse_duration_knob("k", "2d").unwrap(),
            std::time::Duration::from_secs(2 * 86_400)
        );
        assert_eq!(parse_duration_knob("k", "90m").unwrap(), std::time::Duration::from_secs(5400));
        assert!(parse_duration_knob("k", "2w").is_err());
    }

    /// A malformed `[[rewrite]]` regex must be a hard startup error from
    /// `validate()` naming the rule — never a silent skip on the request path.
    #[test]
    fn server_rewrite_bad_regex_fails_validate() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            "[[server.rewrite]]\nregex = \"^/l/([a-z\"\nto = \"/l.php?i=${1}\"\n",
        )
        .unwrap();
        let err = Config::load(&file).unwrap().validate().expect_err("bad regex must fail");
        let msg = err.to_string();
        assert!(msg.contains("rewrite"), "error must mention rewrite: {msg}");
        assert!(msg.contains("regex does not compile"), "error must say why: {msg}");
    }

    /// A `to` target whose static path escapes the document root must be a hard
    /// startup error, not a traversal primitive discovered at request time.
    #[test]
    fn server_rewrite_escaping_target_fails_validate() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            "[[server.rewrite]]\nregex = \"^/x/(.*)$\"\nto = \"/../etc/p.php?i=${1}\"\n",
        )
        .unwrap();
        let err = Config::load(&file).unwrap().validate().expect_err("escaping `to` must fail");
        assert!(err.to_string().contains("rewrite"), "error must mention rewrite: {err}");
    }

    /// The five Sendy rules under `[server]` must load and validate cleanly.
    #[test]
    fn server_rewrite_sendy_rules_validate() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            "[[server.rewrite]]\nregex = \"^/l/([a-zA-Z0-9/]+)$\"\nto = \"/l.php?i=${1}\"\n\
             \n[[server.rewrite]]\nregex = \"^/unsubscribe/(.*)$\"\n\
             to = \"/unsubscribe.php?i=${1}\"\n",
        )
        .unwrap();
        let config = Config::load(&file).unwrap();
        assert_eq!(config.server.rewrite.len(), 2);
        config.validate().expect("the Sendy rules must validate");
    }

    /// Strictness must not cost the `EPHPM_` env-var override lane. Figment's
    /// `Env::prefixed("EPHPM_").split("__")` feeds the *same* structs as the
    /// TOML provider, so a strict struct that rejected its own env keys would
    /// break every containerized deployment.
    ///
    /// The `[db.sqlite]` lane is covered above; this pins a nested struct under
    /// `[server]` and one under `[cluster]`, the two deepest env paths in
    /// common use.
    #[test]
    fn env_var_overrides_still_reach_strict_nested_structs() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(&file, "[server]\nlisten = \"0.0.0.0:8080\"\n").unwrap();

        let _env = EnvVars::many([
            ("EPHPM_SERVER__TIMEOUTS__REQUEST", Some("600")),
            ("EPHPM_CLUSTER__ENABLED", Some("true")),
        ]);
        let config = Config::load(&file).unwrap();
        assert_eq!(
            config.server.timeouts.request, 600,
            "an EPHPM_ env override must still reach a deny_unknown_fields struct"
        );
        assert!(config.cluster.enabled);
    }

    /// **The top-level `Config` must stay lenient**, and this is the reason.
    ///
    /// `Env::prefixed("EPHPM_")` is unfiltered, so *every* `EPHPM_*` variable in
    /// the environment becomes a top-level key — including ones that are not
    /// config at all. ePHPm sets one itself: the Windows service wrapper exports
    /// `EPHPM_SERVICE_LOG_FILE` before the server starts
    /// (`crates/ephpm/src/service/windows.rs`), which figment turns into a
    /// top-level `service_log_file`. Making the root strict would make ePHPm
    /// refuse to start as a Windows service. The e2e harness vars (`EPHPM_URL`,
    /// `EPHPM_BINARY`, …) are the same class.
    ///
    /// The nested sections have no such problem: nothing sets an `EPHPM_*`
    /// variable containing `__`, so every key that reaches a section came from
    /// an operator asking for something.
    #[test]
    fn config_root_stays_lenient_so_non_config_env_vars_cannot_block_startup() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(&file, "[server]\nlisten = \"0.0.0.0:8080\"\n").unwrap();

        let _env = EnvVars::set("EPHPM_SERVICE_LOG_FILE", "C:/ProgramData/ephpm/ephpm.log");
        let config = Config::load(&file)
            .expect("a non-config EPHPM_* variable must not stop the server from starting");
        assert_eq!(config.server.listen, "0.0.0.0:8080");

        // Same via the TOML provider: an unknown *top-level* key is tolerated.
        let config = load_toml("bogus_root_key = 1\n[server]\nlisten = \"0.0.0.0:8080\"\n");
        assert_eq!(config.server.listen, "0.0.0.0:8080");
    }

    /// `[db.sqlite.sqld]` is the one section that must keep swallowing unknown
    /// keys. It exists *only* so configs written for v0.6.x still parse; its
    /// own knobs were deleted in v0.7.0, so rejecting a key we no longer
    /// declare would break exactly the upgrade path the block was kept for.
    #[test]
    fn deprecated_sqld_block_tolerates_its_own_removed_keys() {
        let config = load_toml(
            "[db.sqlite]\n\
             dir = \"/var/lib/ephpm/sites\"\n\
             \n\
             [db.sqlite.sqld]\n\
             write_permits = 4\n\
             some_forgotten_sqld_knob = \"whatever\"\n",
        );
        let sqlite = config.db.sqlite.expect("sqlite section present");
        assert_eq!(sqlite.sqld.and_then(|s| s.write_permits), Some(4));
    }

    /// Every config shipped in this repo must load under the strict structs.
    ///
    /// Strictness is only safe if what we hand people actually parses. This
    /// catches the embarrassing failure mode directly: an example config, a
    /// smoke-test config, or the reference `ephpm.toml` carrying a key no
    /// struct declares.
    #[test]
    fn every_config_shipped_in_this_repo_loads() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let shipped = [
            "ephpm.toml",
            "docker/default/ephpm.toml",
            "examples/php-middleware/demo/ephpm.toml",
            "examples/rust-middleware/demo/ephpm.toml",
            "examples/wordpress-compose/ephpm.toml",
            "examples/cron/ephpm.toml",
            "examples/db-backup-minio/ephpm.toml",
            "examples/config/multitenant-hardened.toml",
            "examples/config/per-site-clustered.toml",
            "examples/config/kv-snapshots.toml",
            "tests/ephpm-test.toml",
            "tests/smoke/ephpm-laravel.toml",
            "tests/smoke/ephpm-symfony.toml",
            "tests/smoke/ephpm-wordpress.toml",
        ];
        for rel in shipped {
            let path = root.join(rel);
            assert!(path.exists(), "{rel} is listed here but missing from the repo");
            Config::load(&path).unwrap_or_else(|e| {
                panic!(
                    "{rel} does not load. If this is an unknown-field error, either the config \
                     has a typo or a knob was removed without keeping a declared shim: {e}"
                )
            });
        }
    }

    /// The config baked into the published `ephpm/ephpm` image must stay a
    /// minimal production default. Releases up to v0.11.3 shipped the E2E test
    /// config there instead: `display_errors = On` and the Hrana SQL endpoint
    /// bound on `0.0.0.0:8081`, both live for anyone who ran the image without
    /// mounting a config of their own.
    #[test]
    fn published_docker_config_is_minimal() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../docker/default/ephpm.toml");
        let config = Config::load(&path).expect("docker/default/ephpm.toml loads");

        assert_eq!(config.server.listen, "0.0.0.0:8080");
        assert_eq!(config.server.document_root, std::path::Path::new("/var/www/html"));

        // No listener beyond the HTTP port.
        assert!(config.db.sqlite.is_none(), "no embedded DB, so no MySQL/Hrana/PG/TDS listener");
        assert!(
            config.db.mysql.is_none() && config.db.postgres.is_none() && config.db.tds.is_none()
        );
        assert!(!config.kv.redis_compat.enabled, "no KV RESP listener");
        assert!(!config.cluster.enabled, "no gossip listener");
        assert!(!config.server.http3.enabled, "no QUIC listener");
        assert!(config.server.tls.is_none());
        assert!(!config.server.metrics.enabled, "no /metrics endpoint");
        assert!(config.middleware.is_empty());

        // PHP errors are logged, never rendered into the response body.
        let ini = |key: &str| {
            config.php.ini_overrides.iter().find(|[k, _]| k == key).map(|[_, v]| v.as_str())
        };
        assert_eq!(ini("display_errors"), Some("Off"));
        assert_eq!(ini("display_startup_errors"), Some("Off"));
        assert_eq!(ini("log_errors"), Some("On"));
    }

    #[test]
    fn test_ini_overrides_from_toml() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r#"
[php]
ini_overrides = [
    ["display_errors", "Off"],
    ["error_reporting", "E_ALL"],
]
"#,
        )
        .unwrap();

        let config = Config::load(&file).unwrap();
        assert_eq!(config.php.ini_overrides.len(), 2);
        assert_eq!(config.php.ini_overrides[0], ["display_errors", "Off"]);
        assert_eq!(config.php.ini_overrides[1], ["error_reporting", "E_ALL"]);
    }

    #[test]
    fn test_php_extensions_from_toml() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r#"
[php]
extensions = ["redis", "/usr/lib/php/20240924/imagick.so"]
"#,
        )
        .unwrap();

        let config = Config::load(&file).unwrap();
        assert_eq!(config.php.extensions, vec!["redis", "/usr/lib/php/20240924/imagick.so"]);
        config.validate().expect("non-empty extension entries should validate");
    }

    #[test]
    fn test_php_extensions_default_empty() {
        let config = Config::default_config().unwrap();
        assert_eq!(config.php.extensions, Vec::<String>::new());
        config.validate().expect("empty extension list should validate");
    }

    #[test]
    fn test_php_extensions_empty_entry_fails_validation() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r#"
[php]
extensions = ["redis", ""]
"#,
        )
        .unwrap();

        let config = Config::load(&file).unwrap();
        let err = config.validate().expect_err("empty extension entry must be rejected");
        assert!(err.to_string().contains("extensions entry 1"), "unexpected error: {err}");
    }

    #[test]
    fn test_php_extensions_ini_injection_rejected() {
        // A newline/CR/NUL in an extension entry would inject a second ini
        // directive into the generated php.ini. Build the config directly so
        // the control characters survive verbatim.
        for bad in ["redis\nmemory_limit=999G", "redis\rfoo=bar", "redis\0evil"] {
            let mut config = Config::default();
            config.php.extensions = vec![bad.to_string()];
            let err = config
                .validate()
                .expect_err("extension entry with a control char must be rejected");
            assert!(matches!(err, ConfigError::Validation(_)));
            assert!(err.to_string().contains("extensions entry 0"), "unexpected error: {err}");
        }
    }

    #[test]
    fn test_middleware_mounts_from_toml() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r#"
[[middleware]]
library = "auth-jwt"
match = "/api/*"
order = 10

[[middleware]]
library = "rate-limit"
order = 20
config = { per_ip_rps = 50, burst = 100 }
"#,
        )
        .unwrap();

        let config = Config::load(&file).unwrap();
        config.validate().unwrap();
        assert_eq!(config.middleware.len(), 2);

        assert_eq!(config.middleware[0].library, "auth-jwt");
        assert_eq!(config.middleware[0].match_pattern.as_deref(), Some("/api/*"));
        assert_eq!(config.middleware[0].order, 10);
        assert!(config.middleware[0].config.is_none());

        assert_eq!(config.middleware[1].library, "rate-limit");
        assert!(config.middleware[1].match_pattern.is_none());
        assert_eq!(config.middleware[1].order, 20);
        let mount_config = config.middleware[1].config.as_ref().expect("inline config table");
        assert_eq!(mount_config["per_ip_rps"], serde_json::json!(50));
        assert_eq!(mount_config["burst"], serde_json::json!(100));
        // The loader serialises this value back to JSON for the module's init.
        let json = serde_json::to_string(mount_config).unwrap();
        assert!(json.contains("per_ip_rps"));
    }

    #[test]
    fn test_middleware_body_limit_defaults_to_disabled() {
        // Opt-in by design: 0 preserves the reject-before-body-transfer
        // property. Both the field default and the whole-section-absent path
        // (RequestConfig::default) must land on 0.
        assert_eq!(default_middleware_body_limit(), 0);
        assert_eq!(RequestConfig::default().middleware_body_limit, 0);
    }

    #[test]
    fn test_middleware_body_limit_parses_from_toml() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r"
[server.request]
middleware_body_limit = 1048576
",
        )
        .unwrap();

        let config = Config::load(&file).unwrap();
        config.validate().unwrap();
        assert_eq!(config.server.request.middleware_body_limit, 1_048_576);
    }

    #[test]
    fn test_middleware_missing_order_fails() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r#"
[[middleware]]
library = "auth-jwt"
"#,
        )
        .unwrap();

        assert!(Config::load(&file).is_err(), "order is required — no default");
    }

    #[test]
    fn test_middleware_empty_library_fails_validation() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r#"
[[middleware]]
library = ""
order = 10
"#,
        )
        .unwrap();

        let config = Config::load(&file).unwrap();
        let err = config.validate().unwrap_err();
        assert!(err.to_string().contains("library must not be empty"), "{err}");
    }

    #[test]
    fn test_php_etag_cache_defaults() {
        let config = Config::default_config().unwrap();
        assert!(!config.server.php_etag_cache.enabled);
        assert_eq!(config.server.php_etag_cache.ttl_secs, 300);
        assert_eq!(config.server.php_etag_cache.key_prefix, "etag:");
    }

    #[test]
    fn test_php_etag_cache_from_toml() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r#"
[server.php_etag_cache]
enabled = true
ttl_secs = 600
key_prefix = "cache:etag:"
"#,
        )
        .unwrap();

        let config = Config::load(&file).unwrap();
        assert!(config.server.php_etag_cache.enabled);
        assert_eq!(config.server.php_etag_cache.ttl_secs, 600);
        assert_eq!(config.server.php_etag_cache.key_prefix, "cache:etag:");
    }

    #[test]
    fn test_php_etag_cache_indefinite_ttl() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r"
[server.php_etag_cache]
enabled = true
ttl_secs = -1
",
        )
        .unwrap();

        let config = Config::load(&file).unwrap();
        assert!(config.server.php_etag_cache.enabled);
        assert_eq!(config.server.php_etag_cache.ttl_secs, -1);
    }

    #[test]
    fn test_compression_streaming_defaults_off() {
        let config = Config::default_config().unwrap();
        assert_eq!(config.server.response.compression_streaming, "off");
    }

    #[test]
    fn test_compression_streaming_from_toml() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r#"
[server.response]
compression_streaming = "sse"
"#,
        )
        .unwrap();

        let config = Config::load(&file).unwrap();
        assert_eq!(config.server.response.compression_streaming, "sse");
    }

    #[test]
    fn test_env_var_overrides_compression_streaming() {
        let _env = EnvVars::set("EPHPM_SERVER__RESPONSE__COMPRESSION_STREAMING", "all");
        let config = Config::default_config().unwrap();
        assert_eq!(config.server.response.compression_streaming, "all");
    }

    /// A deploy manifest is deployment metadata, never web content, so the
    /// shipped default refuses to serve one (issue #464). If this ever flips,
    /// every install silently re-opens the exposure.
    #[test]
    fn deploy_manifests_defaults_to_deny() {
        let config = Config::default_config().unwrap();
        assert_eq!(config.server.static_files.deploy_manifests, "deny");
        assert_eq!(StaticConfig::default().deploy_manifests, "deny");
    }

    #[test]
    fn deploy_manifests_is_configurable_from_toml_and_env() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r#"
[server.static]
deploy_manifests = "allow"
"#,
        )
        .unwrap();
        let config = Config::load(&file).unwrap();
        assert_eq!(config.server.static_files.deploy_manifests, "allow");

        let _env = EnvVars::set("EPHPM_SERVER__STATIC__DEPLOY_MANIFESTS", "ignore");
        let config = Config::default_config().unwrap();
        assert_eq!(config.server.static_files.deploy_manifests, "ignore");
    }

    #[test]
    fn test_kv_compression_defaults() {
        let config = Config::default_config().unwrap();
        assert_eq!(config.kv.compression, "none");
        assert_eq!(config.kv.compression_level, 6);
        assert_eq!(config.kv.compression_min_size, 1024);
    }

    #[test]
    fn test_kv_compression_gzip_from_toml() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r#"
[kv]
compression = "gzip"
compression_level = 9
compression_min_size = 512
"#,
        )
        .unwrap();

        let config = Config::load(&file).unwrap();
        assert_eq!(config.kv.compression, "gzip");
        assert_eq!(config.kv.compression_level, 9);
        assert_eq!(config.kv.compression_min_size, 512);
    }

    #[test]
    fn test_kv_compression_zstd_from_toml() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r#"
[kv]
compression = "zstd"
compression_level = 3
compression_min_size = 2048
"#,
        )
        .unwrap();

        let config = Config::load(&file).unwrap();
        assert_eq!(config.kv.compression, "zstd");
        assert_eq!(config.kv.compression_level, 3);
        assert_eq!(config.kv.compression_min_size, 2048);
    }

    #[test]
    fn test_kv_compression_brotli_from_toml() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r#"
[kv]
compression = "brotli"
compression_level = 5
"#,
        )
        .unwrap();

        let config = Config::load(&file).unwrap();
        assert_eq!(config.kv.compression, "brotli");
        assert_eq!(config.kv.compression_level, 5);
    }

    #[test]
    fn test_env_var_overrides_php_etag_cache() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r"
[server.php_etag_cache]
enabled = false
",
        )
        .unwrap();

        let _env = EnvVars::set("EPHPM_SERVER__PHP_ETAG_CACHE__ENABLED", "true");
        let config = Config::load(&file).unwrap();
        assert!(config.server.php_etag_cache.enabled);
    }

    #[test]
    fn test_env_var_overrides_kv_compression() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r#"
[kv]
compression = "none"
"#,
        )
        .unwrap();

        let _env = EnvVars::set("EPHPM_KV__COMPRESSION", "gzip");
        let config = Config::load(&file).unwrap();
        assert_eq!(config.kv.compression, "gzip");
    }

    #[test]
    fn test_env_var_overrides_compression_level() {
        let _env = EnvVars::set("EPHPM_KV__COMPRESSION_LEVEL", "8");
        let config = Config::default_config().unwrap();
        assert_eq!(config.kv.compression_level, 8);
    }

    #[test]
    fn test_env_var_overrides_compression_min_size() {
        let _env = EnvVars::set("EPHPM_KV__COMPRESSION_MIN_SIZE", "4096");
        let config = Config::default_config().unwrap();
        assert_eq!(config.kv.compression_min_size, 4096);
    }

    #[test]
    fn test_env_var_overrides_vec_string() {
        let _env = EnvVars::set("EPHPM_CLUSTER__JOIN", r#"["10.0.0.1:7946","10.0.0.2:7946"]"#);
        let config = Config::default_config().unwrap();
        assert_eq!(
            config.cluster.join,
            vec!["10.0.0.1:7946".to_string(), "10.0.0.2:7946".to_string()]
        );
    }

    #[test]
    fn test_env_var_overrides_vec_pair_string() {
        let _env = EnvVars::set(
            "EPHPM_PHP__INI_OVERRIDES",
            r#"[["display_errors","Off"],["error_reporting","E_ALL"]]"#,
        );
        let config = Config::default_config().unwrap();
        assert_eq!(
            config.php.ini_overrides,
            vec![
                ["display_errors".to_string(), "Off".to_string()],
                ["error_reporting".to_string(), "E_ALL".to_string()],
            ]
        );
    }

    #[test]
    fn test_combined_php_etag_and_compression_config() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r#"
[server.php_etag_cache]
enabled = true
ttl_secs = 3600
key_prefix = "etag:"

[kv]
compression = "zstd"
compression_level = 6
compression_min_size = 1024
"#,
        )
        .unwrap();

        let config = Config::load(&file).unwrap();

        // Verify ETag config
        assert!(config.server.php_etag_cache.enabled);
        assert_eq!(config.server.php_etag_cache.ttl_secs, 3600);
        assert_eq!(config.server.php_etag_cache.key_prefix, "etag:");

        // Verify compression config
        assert_eq!(config.kv.compression, "zstd");
        assert_eq!(config.kv.compression_level, 6);
        assert_eq!(config.kv.compression_min_size, 1024);
    }

    #[test]
    fn test_sqlite_defaults_when_enabled() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r#"
[db.sqlite]
path = "app.db"
"#,
        )
        .unwrap();

        let config = Config::load(&file).unwrap();
        let sqlite = config.db.sqlite.expect("sqlite should be present");
        assert_eq!(sqlite.path, "app.db");
        assert_eq!(sqlite.proxy.mysql_listen, "127.0.0.1:3306");
        assert!(sqlite.proxy.hrana_listen.is_none());
        assert_eq!(
            sqlite.proxy.max_connections, 0,
            "max_connections must default to 0 (unlimited) when [db.sqlite.proxy] is absent — \
             a surprise cap would refuse connections on upgrade"
        );
        assert!(
            sqlite.proxy.mysql_wire_enabled,
            "mysql_wire_enabled must default to true (the wire listener is bound) — the toggle \
             only turns the frontend OFF for bridge-only deployments"
        );
        assert!(
            sqlite.sqld.is_none(),
            "the [db.sqlite.sqld] block is removed in v0.7.0 and absent by default"
        );
        assert_eq!(sqlite.replication.role, "auto");
        assert_eq!(sqlite.replication.primary_grpc_url, "");
        assert_eq!(sqlite.engine, "turso", "engine must default to \"turso\" (the only engine)");
        assert!(sqlite.dir.is_none(), "per-site `dir` must be absent by default (single-site)");
        assert_eq!(
            sqlite.max_open_dbs, 256,
            "max_open_dbs must default to 256 open per-site databases"
        );
    }

    /// The WAL checkpoint gate is internal and always on (hardcoded in
    /// `ephpm-server/src/wal_gate.rs`); there is no `[db.sqlite.wal_checkpoint]`
    /// section. It never shipped in a release, so a config naming it fails
    /// startup like any other unknown key rather than being silently ignored.
    #[test]
    fn wal_checkpoint_section_is_not_a_config_knob() {
        let err = load_error("[db.sqlite]\n[db.sqlite.wal_checkpoint]\nenabled = false\n");
        assert!(err.contains("wal_checkpoint"), "error must name the key: {err}");
    }

    #[test]
    fn test_sqlite_per_site_knobs_parse() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r#"
[db.sqlite]
dir = "/var/lib/ephpm/dbs"
max_open_dbs = 32
"#,
        )
        .unwrap();

        let config = Config::load(&file).unwrap();
        let sqlite = config.db.sqlite.expect("sqlite should be present");
        assert_eq!(sqlite.dir.as_deref(), Some("/var/lib/ephpm/dbs"));
        assert_eq!(sqlite.max_open_dbs, 32);
    }

    #[test]
    fn test_replication_per_site_defaults_off_and_parses() {
        // Absent: the knob defaults off, and its sibling replication
        // defaults are undisturbed (section-level serde defaults do not
        // silently zero a field default).
        assert!(!ReplicationConfig::default().per_site);

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r#"
[db.sqlite]
dir = "/var/lib/ephpm/dbs"

[db.sqlite.replication]
per_site = true
"#,
        )
        .unwrap();

        let config = Config::load(&file).unwrap();
        let sqlite = config.db.sqlite.expect("sqlite should be present");
        assert!(sqlite.replication.per_site, "per_site = true must parse");
        // Present-section sibling defaults still hold.
        assert_eq!(sqlite.replication.role, "auto");
        assert_eq!(sqlite.replication.max_snapshot_bytes, default_max_snapshot_bytes());
    }

    #[test]
    fn test_sqlite_proxy_max_connections_parses() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r#"
[db.sqlite]
path = "app.db"

[db.sqlite.proxy]
max_connections = 64
"#,
        )
        .unwrap();

        let config = Config::load(&file).unwrap();
        let sqlite = config.db.sqlite.expect("sqlite should be present");
        assert_eq!(sqlite.proxy.max_connections, 64);
        // Setting max_connections alone must not disturb sibling defaults
        // (the section is now present, so serde section-level defaults no
        // longer apply — each field default must hold on its own).
        assert_eq!(sqlite.proxy.mysql_listen, "127.0.0.1:3306");
    }

    #[test]
    fn test_sqlite_engine_turso_from_toml() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r#"
[db.sqlite]
path = "app.db"
engine = "turso"
"#,
        )
        .unwrap();

        let config = Config::load(&file).unwrap();
        let sqlite = config.db.sqlite.expect("sqlite should be present");
        assert_eq!(sqlite.engine, "turso");
    }

    #[test]
    fn test_sqlite_full_config_from_toml() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r#"
[db.sqlite]
path = "/var/lib/ephpm/app.db"

[db.sqlite.proxy]
mysql_listen = "0.0.0.0:3307"
hrana_listen = "0.0.0.0:8080"

[db.sqlite.replication]
role = "replica"
primary_grpc_url = "http://10.0.1.2:5001"
"#,
        )
        .unwrap();

        let config = Config::load(&file).unwrap();
        let sqlite = config.db.sqlite.expect("sqlite should be present");
        assert_eq!(sqlite.path, "/var/lib/ephpm/app.db");
        assert_eq!(sqlite.proxy.mysql_listen, "0.0.0.0:3307");
        assert_eq!(sqlite.proxy.hrana_listen.as_deref(), Some("0.0.0.0:8080"));
        assert!(sqlite.sqld.is_none(), "no [db.sqlite.sqld] block was set");
        assert_eq!(sqlite.replication.role, "replica");
        assert_eq!(sqlite.replication.primary_grpc_url, "http://10.0.1.2:5001");
    }

    /// `mysql_wire_enabled` defaults true (via the section-level `Default`)
    /// even when `[db.sqlite.proxy]` is present but omits the key, and can be
    /// turned off explicitly for bridge-only deployments.
    #[test]
    fn test_mysql_wire_enabled_toggle() {
        // Section-level default: present proxy block, key omitted → true.
        assert!(
            SqliteProxyConfig::default().mysql_wire_enabled,
            "SqliteProxyConfig::default() must have the wire listener enabled"
        );

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r#"
[db.sqlite]
path = "app.db"

[db.sqlite.proxy]
mysql_wire_enabled = false
"#,
        )
        .unwrap();

        let config = Config::load(&file).unwrap();
        let sqlite = config.db.sqlite.expect("sqlite should be present");
        assert!(
            !sqlite.proxy.mysql_wire_enabled,
            "mysql_wire_enabled = false must disable the wire listener"
        );
        // The listen address still parses/defaults — the frontend is skipped
        // by the server, not unset in config.
        assert_eq!(sqlite.proxy.mysql_listen, "127.0.0.1:3306");
    }

    /// The shared SQL wire listeners authenticate by default: `[db.wire_auth]`
    /// defaults to `allow_insecure_no_auth = false` with no password, whether
    /// the section is present-but-empty or omitted entirely. A regression that
    /// flipped this default back to open access is a silent security hole.
    #[test]
    fn wire_auth_is_required_by_default() {
        // Section-level default.
        let d = WireAuthConfig::default();
        assert!(!d.allow_insecure_no_auth, "auth must be required by default");
        assert!(d.password.is_none(), "no shared password by default");

        // Omitted entirely.
        let cfg = load_toml("");
        assert!(!cfg.db.wire_auth.allow_insecure_no_auth);
        assert!(cfg.db.wire_auth.password.is_none());

        // The opt-out and an explicit password both round-trip.
        let cfg =
            load_toml("[db.wire_auth]\nallow_insecure_no_auth = true\npassword = \"s3cret\"\n");
        assert!(cfg.db.wire_auth.allow_insecure_no_auth);
        assert_eq!(cfg.db.wire_auth.password.as_deref(), Some("s3cret"));
    }

    /// L2: an empty `[db.wire_auth] password` must fail startup rather than
    /// silently fall through to the derived/random credential (no-op knob).
    #[test]
    fn empty_wire_auth_password_is_a_startup_error() {
        let err = load_toml("[db.wire_auth]\npassword = \"\"\n")
            .validate()
            .expect_err("an empty password must be rejected")
            .to_string();
        assert!(err.contains("[db.wire_auth] password"), "error should name the key: {err}");
        assert!(err.contains("empty"), "error should explain the emptiness: {err}");
    }

    /// M2: `[db.mysql] inject_env = false` with no operator-readable credential
    /// (no password, no `[kv] secret`) makes the authenticated proxy unreachable
    /// — a hard startup error, not a silent come-up.
    #[test]
    fn mysql_inject_env_false_without_readable_credential_is_rejected() {
        let err =
            load_toml("[db.mysql]\nurl = \"mysql://u:p@127.0.0.1:3306/d\"\ninject_env = false\n")
                .validate()
                .expect_err("an unreachable proxy must be rejected")
                .to_string();
        assert!(err.contains("inject_env = false"), "error should name the trigger: {err}");
        assert!(err.contains("[db.wire_auth] password"), "error should name the fix: {err}");
    }

    /// M2: any operator-readable credential (explicit password, `[kv] secret`) —
    /// or the explicit opt-out — makes `inject_env = false` acceptable. Default
    /// `inject_env = true` is fine regardless (PHP gets the shared `DB_*`).
    #[test]
    fn mysql_inject_env_false_with_a_readable_credential_is_accepted() {
        const URL: &str = "[db.mysql]\nurl = \"mysql://u:p@127.0.0.1:3306/d\"\n";

        // Explicit password.
        load_toml(&format!("{URL}inject_env = false\n[db.wire_auth]\npassword = \"shared-pw\"\n"))
            .validate()
            .expect("an explicit password satisfies M2");

        // A stable [kv] secret (the credential is derivable).
        load_toml(&format!("[kv]\nsecret = \"s\"\n{URL}inject_env = false\n"))
            .validate()
            .expect("a [kv] secret satisfies M2");

        // The explicit opt-out (credential-free is a deliberate choice).
        load_toml(&format!(
            "{URL}inject_env = false\n[db.wire_auth]\nallow_insecure_no_auth = true\n"
        ))
        .validate()
        .expect("the opt-out satisfies M2");

        // Default inject_env = true injects DB_* into PHP, so it is always fine.
        load_toml(URL).validate().expect("inject_env defaults to true and is reachable");
    }

    /// A stale `[db.sqlite.sqld]` block from a pre-v0.7.0 config must still
    /// parse (into the deprecated, ignored shim) so upgrading users do not
    /// hit a hard TOML error; startup warns about it separately.
    #[test]
    fn test_deprecated_sqld_block_still_parses() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r#"
[db.sqlite]
path = "/var/lib/ephpm/app.db"

[db.sqlite.sqld]
write_permits = 4
http_listen = "127.0.0.1:9081"
"#,
        )
        .unwrap();

        let config = Config::load(&file).unwrap();
        let sqlite = config.db.sqlite.expect("sqlite should be present");
        let sqld = sqlite.sqld.expect("deprecated [db.sqlite.sqld] block should parse");
        assert_eq!(sqld.write_permits, Some(4));
        assert_eq!(sqld.http_listen.as_deref(), Some("127.0.0.1:9081"));
    }

    #[test]
    fn test_sqlite_not_present_by_default() {
        let config = Config::default_config().unwrap();
        assert!(config.db.sqlite.is_none());
    }

    #[test]
    fn test_sqlite_env_var_override() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r#"
[db.sqlite]
path = "test.db"
"#,
        )
        .unwrap();

        let _env = EnvVars::set("EPHPM_DB__SQLITE__REPLICATION__ROLE", "primary");
        let config = Config::load(&file).unwrap();
        let sqlite = config.db.sqlite.expect("sqlite should be present");
        assert_eq!(sqlite.replication.role, "primary");
    }

    // ── [server] site_overrides_dir (operator per-site overrides) ──────

    /// The `[server]` section is ABSENT entirely — the case where a
    /// `#[derive(Default)]` on the parent could zero a carefully chosen field
    /// default. Unset is the intended default here, and it must stay unset.
    #[test]
    fn test_site_overrides_dir_defaults_unset_with_section_absent() {
        let config = Config::default_config().unwrap();
        assert_eq!(config.server.site_overrides_dir, None);
        assert_eq!(config.server.effective_site_overrides_dir(), None);
    }

    /// The `[server]` section is PRESENT but does not mention the field.
    #[test]
    fn test_site_overrides_dir_defaults_unset_with_section_present() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(&file, "[server]\nsites_dir = \"/var/www/sites\"\n").unwrap();

        let config = Config::load(&file).unwrap();
        config.validate().unwrap();
        assert_eq!(config.server.effective_site_overrides_dir(), None);
    }

    #[test]
    fn test_site_overrides_dir_set_alongside_sites_dir() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            "[server]\nsites_dir = \"/var/www/sites\"\n\
             site_overrides_dir = \"/var/lib/ephpm/site-overrides\"\n",
        )
        .unwrap();

        let config = Config::load(&file).unwrap();
        config.validate().unwrap();
        assert_eq!(
            config.server.effective_site_overrides_dir(),
            Some(Path::new("/var/lib/ephpm/site-overrides"))
        );
    }

    /// Per-site overrides only act in multi-tenant mode. Without `sites_dir` the
    /// knob resolves inert (and `Router::new` warns) rather than silently
    /// pretending to work.
    #[test]
    fn test_site_overrides_dir_is_inert_without_sites_dir() {
        let mut cfg = Config::default_config().unwrap();
        cfg.server.site_overrides_dir = Some(PathBuf::from("/var/lib/ephpm/site-overrides"));
        assert!(cfg.server.sites_dir.is_none());
        cfg.validate().unwrap();
        assert_eq!(cfg.server.effective_site_overrides_dir(), None);
    }

    /// Fail closed: an override directory inside `sites_dir` is inside some
    /// tenant's `open_basedir`, so that tenant's PHP could rewrite its own
    /// routing. This is the security property the whole design rests on.
    #[test]
    fn test_site_overrides_dir_inside_sites_dir_is_rejected() {
        for (sites, overrides) in [
            ("/var/www/sites", "/var/www/sites/_overrides"),
            ("/var/www/sites", "/var/www/sites"),
            ("/var/www/sites", "/var/www/sites/blog.example.com/conf"),
            ("./sites", "sites/_overrides"),
        ] {
            let mut cfg = Config::default_config().unwrap();
            cfg.server.sites_dir = Some(PathBuf::from(sites));
            cfg.server.site_overrides_dir = Some(PathBuf::from(overrides));
            let err = cfg.validate().expect_err("must reject overrides inside sites_dir");
            let msg = format!("{err}");
            assert!(
                msg.contains("site_overrides_dir"),
                "error should name the knob for {overrides}: {msg}"
            );
        }
    }

    /// Issue #397: a `sites_domain_suffix` without a leading dot is rejected at
    /// startup — it is the operator error that lets `Host: <suffix>` strip to
    /// the empty vhost key and collapse the whole `sites_dir` into one
    /// `open_basedir`.
    #[test]
    fn test_dotless_sites_domain_suffix_is_rejected() {
        for suffix in ["localhost", "example.com", "preview.ephpm.dev", ""] {
            let mut cfg = Config::default_config().unwrap();
            cfg.server.sites_domain_suffix = Some(suffix.to_string());
            let err = cfg.validate().expect_err("a dotless sites_domain_suffix must be rejected");
            let msg = format!("{err}");
            assert!(
                msg.contains("sites_domain_suffix"),
                "error should name the knob for {suffix:?}: {msg}"
            );
        }
    }

    /// The good path: a correctly *dotted* suffix passes validation, and an
    /// unset suffix is fine too.
    #[test]
    fn test_dotted_sites_domain_suffix_is_accepted() {
        for suffix in [Some(".localhost"), Some(".preview.ephpm.dev"), None] {
            let mut cfg = Config::default_config().unwrap();
            cfg.server.sites_domain_suffix = suffix.map(str::to_owned);
            cfg.validate()
                .unwrap_or_else(|e| panic!("dotted/unset suffix {suffix:?} must validate: {e}"));
        }
    }

    /// `[server.host_map]` defaults to empty — routing is byte-identical to a
    /// build without the knob — and a well-formed map loads and validates.
    #[test]
    fn host_map_default_is_empty_and_valid_map_loads() {
        assert!(Config::default_config().unwrap().server.host_map.is_empty());

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            "[server]\nsites_dir = \"/var/www/sites\"\n\
             [server.host_map]\n\
             \"api.whatsupnails.com\" = \"admin\"\n\
             \"www.whatsupnails.com\" = \"whatsupnails.com\"\n",
        )
        .unwrap();
        let cfg = Config::load(&file).unwrap();
        cfg.validate().expect("a well-formed host_map must validate");
        assert_eq!(
            cfg.server.host_map.get("api.whatsupnails.com").map(String::as_str),
            Some("admin")
        );
        assert_eq!(cfg.server.host_map.len(), 2);
    }

    /// Issue #688: a `host_map` that cannot route is a startup error naming
    /// the offending entry — never a silent no-op discovered as a 404.
    #[test]
    fn host_map_rejects_entries_that_could_never_route() {
        let with_map = |entries: &[(&str, &str)], sites_dir: bool| {
            let mut cfg = Config::default_config().unwrap();
            cfg.server.sites_dir = sites_dir.then(|| PathBuf::from("/var/www/sites"));
            cfg.server.host_map =
                entries.iter().map(|(a, t)| ((*a).to_string(), (*t).to_string())).collect();
            cfg
        };

        // Without sites_dir the whole map is a no-op: refuse.
        let err = with_map(&[("api.example.com", "admin")], false)
            .validate()
            .expect_err("host_map without sites_dir must be rejected");
        assert!(err.to_string().contains("sites_dir"), "must name sites_dir: {err}");

        // A target that is not a canonical site key can never be joined onto
        // sites_dir — traversal, uppercase, empty label, empty string.
        for target in ["../etc", "Admin", "a..b", "", "admin/", "shop:8080"] {
            let err = with_map(&[("api.example.com", target)], true)
                .validate()
                .expect_err("invalid host_map target must be rejected");
            let msg = err.to_string();
            assert!(
                msg.contains("host_map") && msg.contains(target),
                "error should name the knob and the target {target:?}: {msg}"
            );
        }

        // An alias the router's malformed-host gate would 404 could never
        // match — a port, a scheme, a path, an empty label.
        for alias in ["api.example.com:8080", "http://api.example.com", "api/x", "a..b", ""] {
            let err = with_map(&[(alias, "admin")], true)
                .validate()
                .expect_err("malformed host_map alias must be rejected");
            let msg = err.to_string();
            assert!(
                msg.contains("host_map") && msg.contains(alias),
                "error should name the knob and the alias {alias:?}: {msg}"
            );
        }

        // Two spellings of one host (case, trailing dot) would silently shadow
        // each other after normalization.
        let err = with_map(&[("API.example.com", "admin"), ("api.example.com.", "shop")], true)
            .validate()
            .expect_err("aliases that normalize to one host must be rejected");
        assert!(err.to_string().contains("normalize"), "must explain the collision: {err}");

        // Case-insensitive aliases are accepted (normalized at the router).
        with_map(&[("API.Example.COM.", "admin")], true)
            .validate()
            .expect("a mixed-case alias normalizes to a valid host");
    }

    /// A sibling directory whose path merely *starts with the same characters*
    /// is not inside `sites_dir` — the check is component-wise, not textual.
    #[test]
    fn test_site_overrides_dir_sibling_path_is_accepted() {
        let mut cfg = Config::default_config().unwrap();
        cfg.server.sites_dir = Some(PathBuf::from("/var/www/sites"));
        cfg.server.site_overrides_dir = Some(PathBuf::from("/var/www/sites-overrides"));
        cfg.validate().expect("a sibling directory is not inside sites_dir");
    }

    #[test]
    fn test_site_overrides_dir_env_override() {
        let _env = EnvVars::set("EPHPM_SERVER__SITE_OVERRIDES_DIR", "/srv/overrides");
        let config = Config::default_config().unwrap();
        assert_eq!(config.server.site_overrides_dir, Some(PathBuf::from("/srv/overrides")));
    }

    // ── Security isolation default resolution ──────────────────────────
    //
    // `open_basedir` / `disable_shell_exec` resolve to `true` when the
    // `[server.security]` section is present OR `sites_dir` is set;
    // an explicitly set value always wins.

    #[test]
    fn test_security_section_absent_no_sites_dir_defaults_off() {
        let config = Config::default_config().unwrap();
        assert!(config.server.security.is_none());
        assert!(!config.server.effective_open_basedir());
        assert!(!config.server.effective_disable_shell_exec());
    }

    #[test]
    fn test_security_section_absent_sites_dir_defaults_on() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r#"
[server]
sites_dir = "/var/www/sites"
"#,
        )
        .unwrap();

        let config = Config::load(&file).unwrap();
        assert!(config.server.security.is_none(), "no [server.security] section in this config");
        assert!(config.server.effective_open_basedir());
        assert!(config.server.effective_disable_shell_exec());
    }

    #[test]
    fn test_security_explicit_false_wins_over_sites_dir() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r#"
[server]
sites_dir = "/var/www/sites"

[server.security]
open_basedir = false
disable_shell_exec = false
"#,
        )
        .unwrap();

        let config = Config::load(&file).unwrap();
        assert!(!config.server.effective_open_basedir());
        assert!(!config.server.effective_disable_shell_exec());
    }

    #[test]
    fn test_security_section_present_field_unset_no_sites_dir_defaults_on() {
        // Compat: existing configs that declare [server.security] (for e.g.
        // trusted_proxies) keep the historical "present section ⇒ true"
        // defaults even without sites_dir.
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r#"
[server.security]
trusted_proxies = ["10.0.0.0/8"]
"#,
        )
        .unwrap();

        let config = Config::load(&file).unwrap();
        assert!(config.server.security.is_some());
        assert!(config.server.effective_open_basedir());
        assert!(config.server.effective_disable_shell_exec());
    }

    #[test]
    fn test_security_explicit_true_without_sites_dir() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r"
[server.security]
open_basedir = true
",
        )
        .unwrap();

        let config = Config::load(&file).unwrap();
        assert!(config.server.effective_open_basedir());
        // Unset sibling also resolves true because the section is present.
        assert!(config.server.effective_disable_shell_exec());
    }

    #[test]
    fn test_security_env_var_override_counts_as_explicit() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r#"
[server]
sites_dir = "/var/www/sites"
"#,
        )
        .unwrap();

        let _env = EnvVars::set("EPHPM_SERVER__SECURITY__OPEN_BASEDIR", "false");
        let config = Config::load(&file).unwrap();
        assert!(!config.server.effective_open_basedir());
        // The env var materializes the section, so the unset sibling
        // still resolves true (and sites_dir is set anyway).
        assert!(config.server.effective_disable_shell_exec());
    }

    // ── Enabled-but-inert isolation flags (single-site mode) ───────────
    //
    // Both flags are implemented only on the multi-tenant path. Resolving
    // to `true` without `sites_dir` therefore buys nothing, and `ephpm`
    // warns at startup for every name `inert_security_flags` returns.

    #[test]
    fn test_inert_security_flags_quiet_when_nothing_enabled() {
        let config = Config::default_config().unwrap();
        assert!(
            config.server.inert_security_flags().is_empty(),
            "a config that never mentions [server.security] must not warn"
        );
    }

    #[test]
    fn test_inert_security_flags_empty_in_multi_tenant_mode() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r#"
[server]
sites_dir = "/var/www/sites"

[server.security]
open_basedir = true
disable_shell_exec = true
"#,
        )
        .unwrap();

        let config = Config::load(&file).unwrap();
        assert!(
            config.server.inert_security_flags().is_empty(),
            "with sites_dir set, both flags are actually applied"
        );
    }

    #[test]
    fn test_inert_security_flags_lists_both_in_single_site_mode() {
        // The audit case: a single-site operator adds [server.security]
        // for trusted_proxies, both isolation flags silently resolve to
        // `true`, and nothing sandboxes anything.
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r#"
[server.security]
trusted_proxies = ["10.0.0.0/8"]
"#,
        )
        .unwrap();

        let config = Config::load(&file).unwrap();
        assert!(config.server.sites_dir.is_none());
        assert_eq!(
            config.server.inert_security_flags(),
            vec!["open_basedir", "disable_shell_exec", "multi_tenant_hardening"],
        );
    }

    #[test]
    fn test_inert_security_flags_reports_only_the_enabled_one() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r"
[server.security]
open_basedir = true
disable_shell_exec = false
multi_tenant_hardening = false
",
        )
        .unwrap();

        let config = Config::load(&file).unwrap();
        assert_eq!(config.server.inert_security_flags(), vec!["open_basedir"]);
    }

    #[test]
    fn test_inert_security_flags_quiet_when_explicitly_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r"
[server.security]
open_basedir = false
disable_shell_exec = false
multi_tenant_hardening = false
",
        )
        .unwrap();

        let config = Config::load(&file).unwrap();
        assert!(
            config.server.inert_security_flags().is_empty(),
            "nothing was asked for, so there is nothing to warn about"
        );
    }

    #[test]
    fn test_multi_tenant_hardening_resolution() {
        // Section absent + sites_dir set → on (multi-tenant secure default).
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(&file, "[server]\nsites_dir = \"/var/www/sites\"\n").unwrap();
        let config = Config::load(&file).unwrap();
        assert!(config.server.effective_multi_tenant_hardening());

        // Section absent + no sites_dir → off (single-site).
        let file2 = dir.path().join("ephpm2.toml");
        std::fs::write(&file2, "[server]\nlisten = \"0.0.0.0:8080\"\n").unwrap();
        let config2 = Config::load(&file2).unwrap();
        assert!(!config2.server.effective_multi_tenant_hardening());

        // Explicit false wins even with sites_dir set.
        let file3 = dir.path().join("ephpm3.toml");
        std::fs::write(
            &file3,
            "[server]\nsites_dir = \"/var/www/sites\"\n\n[server.security]\nmulti_tenant_hardening = false\n",
        )
        .unwrap();
        let config3 = Config::load(&file3).unwrap();
        assert!(!config3.server.effective_multi_tenant_hardening());
    }

    #[test]
    fn test_network_egress_externally_managed_resolution() {
        let dir = tempfile::tempdir().unwrap();

        // Absent everywhere → false (safe: never inferred from multi-tenant
        // mode, because ePHPm cannot verify an external egress control exists).
        let file = dir.path().join("ephpm.toml");
        std::fs::write(&file, "[server]\nsites_dir = \"/var/www/sites\"\n").unwrap();
        let config = Config::load(&file).unwrap();
        assert!(!config.server.effective_network_egress_externally_managed());

        // Section present but field unset → still false (does NOT inherit the
        // "section present ⇒ true" default the isolation flags use).
        let file2 = dir.path().join("ephpm2.toml");
        std::fs::write(
            &file2,
            "[server]\nsites_dir = \"/var/www/sites\"\n\n[server.security]\nopen_basedir = true\n",
        )
        .unwrap();
        let config2 = Config::load(&file2).unwrap();
        assert!(!config2.server.effective_network_egress_externally_managed());

        // Explicit true wins.
        let file3 = dir.path().join("ephpm3.toml");
        std::fs::write(
            &file3,
            "[server]\nsites_dir = \"/var/www/sites\"\n\n[server.security]\nnetwork_egress_externally_managed = true\n",
        )
        .unwrap();
        let config3 = Config::load(&file3).unwrap();
        assert!(config3.server.effective_network_egress_externally_managed());
    }

    // ── [server] preview preset + [server.limits] resolution ───────────

    // Exact float equality is intended in these tests: the values either come
    // verbatim from TOML/env parsing or from `unwrap_or` of a literal — no
    // arithmetic happens, so bit-exact comparison is the correct assertion.
    #[test]
    #[allow(clippy::float_cmp)]
    fn test_preview_defaults_off_and_limits_resolve_all_off() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(&file, "[server]\nlisten = \"0.0.0.0:8080\"\n").unwrap();

        let config = Config::load(&file).unwrap();
        assert!(!config.server.preview, "preview must default to off");
        assert_eq!(
            config.server.effective_limits(),
            ResolvedLimits::default(),
            "without preview, absent [server.limits] must resolve to all-off \
             (max_connections=0, per_ip*=0, per_site_rate=0, bursts 50/20)"
        );
        assert_eq!(config.server.preview_preset_applied(), Vec::<(&str, String)>::new());

        // The worst-case default check the knob checklist requires: the
        // no-preset resolution must not impose any limit.
        let limits = config.server.effective_limits();
        assert_eq!(limits.max_connections, 0);
        assert_eq!(limits.per_ip_max_connections, 0);
        assert_eq!(limits.per_ip_rate, 0.0);
        assert_eq!(limits.per_ip_burst, 50);
        assert_eq!(limits.per_site_rate, 0.0);
        assert_eq!(limits.per_site_burst, 20);
    }

    /// The serde section-default footgun: `[server.limits]` present-but-empty
    /// must behave exactly like the section being absent.
    #[test]
    fn test_limits_section_present_but_empty_equals_absent() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(&file, "[server.limits]\n").unwrap();
        let present = Config::load(&file).unwrap();

        let file2 = dir.path().join("ephpm2.toml");
        std::fs::write(&file2, "[server]\nlisten = \"0.0.0.0:8080\"\n").unwrap();
        let absent = Config::load(&file2).unwrap();

        assert_eq!(present.server.effective_limits(), absent.server.effective_limits());

        // And the same equivalence under the preview preset.
        let file3 = dir.path().join("ephpm3.toml");
        std::fs::write(&file3, "[server]\npreview = true\n\n[server.limits]\n").unwrap();
        let preview_present = Config::load(&file3).unwrap();
        let file4 = dir.path().join("ephpm4.toml");
        std::fs::write(&file4, "[server]\npreview = true\n").unwrap();
        let preview_absent = Config::load(&file4).unwrap();
        assert_eq!(
            preview_present.server.effective_limits(),
            preview_absent.server.effective_limits()
        );
    }

    #[test]
    #[allow(clippy::float_cmp)]
    fn test_preview_preset_fills_unset_limits() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(&file, "[server]\npreview = true\n").unwrap();

        let config = Config::load(&file).unwrap();
        assert!(config.server.preview);
        assert_eq!(
            config.server.effective_limits(),
            ResolvedLimits::preview_preset(),
            "preview with no explicit limits must resolve to the full preset"
        );

        // The startup log's source of truth: every field was preset-supplied.
        let applied = config.server.preview_preset_applied();
        assert_eq!(
            applied.iter().map(|(k, _)| *k).collect::<Vec<_>>(),
            vec![
                "max_connections",
                "per_ip_max_connections",
                "per_ip_rate",
                "per_ip_burst",
                "per_site_rate",
                "per_site_burst"
            ],
        );
        assert_eq!(ResolvedLimits::preview_preset().max_connections, 256);
        assert_eq!(ResolvedLimits::preview_preset().per_site_rate, 5.0);
        assert_eq!(ResolvedLimits::preview_preset().per_site_burst, 20);
    }

    /// Explicit operator values always beat the preview preset — including
    /// explicit `0`, which disables that limit even under preview.
    #[test]
    #[allow(clippy::float_cmp)]
    fn test_preview_explicit_limits_win_over_preset() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            "[server]\npreview = true\n\n[server.limits]\n\
             max_connections = 0\nper_site_rate = 2.5\n",
        )
        .unwrap();

        let config = Config::load(&file).unwrap();
        let limits = config.server.effective_limits();
        assert_eq!(limits.max_connections, 0, "explicit 0 must disable, even under preview");
        assert_eq!(limits.per_site_rate, 2.5, "explicit value must win over the preset 5.0");
        // Unset fields still take the preset.
        assert_eq!(limits.per_ip_max_connections, 32);
        assert_eq!(limits.per_ip_rate, 10.0);
        assert_eq!(limits.per_site_burst, 20);

        // The applied list reports only the preset-supplied fields.
        let applied = config.server.preview_preset_applied();
        let keys: Vec<_> = applied.iter().map(|(k, _)| *k).collect();
        assert!(!keys.contains(&"max_connections"));
        assert!(!keys.contains(&"per_site_rate"));
        assert!(keys.contains(&"per_ip_rate"));
    }

    /// Without preview, explicitly set limits are enforced verbatim and the
    /// new per-site knobs parse.
    #[test]
    #[allow(clippy::float_cmp)]
    fn test_per_site_limits_parse_without_preview() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(&file, "[server.limits]\nper_site_rate = 7.0\nper_site_burst = 3\n")
            .unwrap();

        let config = Config::load(&file).unwrap();
        let limits = config.server.effective_limits();
        assert_eq!(limits.per_site_rate, 7.0);
        assert_eq!(limits.per_site_burst, 3);
        // Setting the per-site pair alone must not disturb sibling defaults.
        assert_eq!(limits.max_connections, 0);
        assert_eq!(limits.per_ip_burst, 50);
        assert!(config.server.preview_preset_applied().is_empty(), "no preview → nothing applied");
    }

    #[test]
    fn test_env_var_overrides_preview() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(&file, "[server]\nlisten = \"0.0.0.0:8080\"\n").unwrap();

        let _env = EnvVars::set("EPHPM_SERVER__PREVIEW", "true");
        let config = Config::load(&file).unwrap();
        assert!(config.server.preview, "EPHPM_SERVER__PREVIEW=true must enable preview mode");
        assert_eq!(config.server.effective_limits(), ResolvedLimits::preview_preset());
    }

    #[test]
    #[allow(clippy::float_cmp)]
    fn test_env_var_overrides_per_site_rate() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(&file, "[server]\npreview = true\n").unwrap();

        let _env = EnvVars::set("EPHPM_SERVER__LIMITS__PER_SITE_RATE", "1.5");
        let config = Config::load(&file).unwrap();
        assert_eq!(
            config.server.effective_limits().per_site_rate,
            1.5,
            "env override is an explicit value and must beat the preview preset"
        );
    }

    // ── [kv] eviction_policy validation ────────────────────────────────
    //
    // `EvictionPolicy::from_str_lossy` folds every unknown string into
    // `allkeys-lru`, so validation is the only thing standing between a
    // typo and a silent change of eviction behaviour.

    #[test]
    fn test_kv_eviction_policy_accepts_every_documented_value() {
        for policy in KV_EVICTION_POLICIES {
            let mut cfg = Config::default_config().unwrap();
            cfg.kv.eviction_policy = policy.to_string();
            cfg.validate().unwrap_or_else(|e| panic!("{policy} must validate, got: {e}"));
        }
    }

    #[test]
    fn test_kv_eviction_policy_default_validates() {
        let cfg = Config::default_config().unwrap();
        assert_eq!(cfg.kv.eviction_policy, "allkeys-lru");
        cfg.validate().expect("the default must validate");
    }

    #[test]
    fn test_kv_eviction_policy_typo_is_rejected() {
        let mut cfg = Config::default_config().unwrap();
        cfg.kv.eviction_policy = "allkey-lru".to_string();
        let err = cfg.validate().expect_err("a typo must not silently mean allkeys-lru");
        assert!(matches!(err, ConfigError::Validation(_)));
        let msg = err.to_string();
        assert!(msg.contains("allkey-lru"), "the error must name the bad value: {msg}");
        for policy in KV_EVICTION_POLICIES {
            assert!(msg.contains(policy), "the error must list {policy}: {msg}");
        }
    }

    // `[kv.snapshot]` selects a feature by mode string and seals every file
    // with `[kv] secret`; both have to fail closed at validation time.

    #[test]
    fn kv_snapshot_defaults_are_off_and_validate() {
        let cfg = Config::default_config().unwrap();
        assert_eq!(cfg.kv.snapshot.mode, "off");
        assert!(!cfg.kv.snapshot.enabled());
        assert_eq!(cfg.kv.snapshot.interval().unwrap(), None);
        assert_eq!(cfg.kv.snapshot.load_timeout().unwrap(), std::time::Duration::from_secs(30));
        assert_eq!(cfg.kv.snapshot.max_size_bytes().unwrap(), 1 << 30);
        cfg.validate().expect("defaults validate");
    }

    #[test]
    fn kv_snapshot_mode_typo_is_rejected_naming_the_values() {
        let mut cfg = Config::default_config().unwrap();
        cfg.kv.snapshot.mode = "locl".to_string();
        let err = cfg.validate().expect_err("a typo must not mean off").to_string();
        assert!(err.contains("locl") && err.contains("off") && err.contains("local"), "{err}");
    }

    #[test]
    fn kv_snapshot_local_requires_secret_and_path() {
        let mut cfg = Config::default_config().unwrap();
        cfg.kv.snapshot.mode = "local".to_string();
        cfg.kv.snapshot.path = Some("/var/lib/ephpm/kv".to_string());
        let err = cfg.validate().expect_err("no secret → refuse").to_string();
        assert!(err.contains("[kv] secret"), "{err}");

        cfg.kv.secret = Some("s3cret".to_string());
        cfg.kv.snapshot.path = None;
        let err = cfg.validate().expect_err("no path → refuse").to_string();
        assert!(err.contains("[kv.snapshot] path"), "{err}");

        cfg.kv.snapshot.path = Some("/var/lib/ephpm/kv".to_string());
        cfg.validate().expect("secret + path validate");

        cfg.kv.snapshot.identity = Some("../other".to_string());
        let err = cfg.validate().expect_err("identity with a separator → refuse").to_string();
        assert!(err.contains("identity"), "{err}");
    }

    #[test]
    fn kv_snapshot_object_mode_requires_a_bucket_url_and_rejects_stray_keys() {
        let mut cfg = Config::default_config().unwrap();
        cfg.kv.secret = Some("s3cret".to_string());
        cfg.kv.snapshot.mode = "object".to_string();
        let err = cfg.validate().expect_err("no url → refuse").to_string();
        assert!(err.contains("s3://<bucket>"), "{err}");

        cfg.kv.snapshot.url = Some("s3://My_Bucket/x".to_string());
        assert!(cfg.validate().is_err(), "uppercase/underscore bucket");
        cfg.kv.snapshot.url = Some("s3://kv-snapshots/prod/web".to_string());
        cfg.validate().expect("object mode needs no path");
        assert!(!cfg.kv.snapshot.effective_path_style(), "AWS default is virtual-hosted");

        cfg.kv.snapshot.endpoint = Some("minio:9000".to_string());
        let err = cfg.validate().expect_err("endpoint without a scheme").to_string();
        assert!(err.contains("endpoint"), "{err}");
        cfg.kv.snapshot.endpoint = Some("http://minio:9000".to_string());
        cfg.validate().expect("endpoint with a scheme");
        assert!(cfg.kv.snapshot.effective_path_style(), "custom endpoint defaults to path style");
        cfg.kv.snapshot.path_style = Some(false);
        assert!(!cfg.kv.snapshot.effective_path_style());

        // Object keys on a local-mode config are a mistake, not a no-op.
        let mut local = Config::default_config().unwrap();
        local.kv.secret = Some("s3cret".to_string());
        local.kv.snapshot.mode = "local".to_string();
        local.kv.snapshot.path = Some("/var/lib/ephpm/kv".to_string());
        local.kv.snapshot.url = Some("s3://b".to_string());
        let err = local.validate().expect_err("url under local → refuse").to_string();
        assert!(err.contains("only apply to mode = \"object\""), "{err}");
    }

    #[test]
    fn kv_snapshot_duration_and_size_knobs_parse_or_fail_loudly() {
        let mut cfg = Config::default_config().unwrap();
        cfg.kv.snapshot.interval = "15m".to_string();
        cfg.kv.snapshot.load_timeout = "1500ms".to_string();
        cfg.kv.snapshot.max_size = "512mb".to_string();
        cfg.validate().expect("valid units");
        assert_eq!(cfg.kv.snapshot.interval().unwrap(), Some(std::time::Duration::from_secs(900)));
        assert_eq!(cfg.kv.snapshot.load_timeout().unwrap(), std::time::Duration::from_millis(1500));
        assert_eq!(cfg.kv.snapshot.max_size_bytes().unwrap(), 512 << 20);

        for (field, bad) in
            [("interval", "15"), ("interval", "1w"), ("load_timeout", "soon"), ("max_size", "1TB")]
        {
            let mut cfg = Config::default_config().unwrap();
            match field {
                "interval" => cfg.kv.snapshot.interval = bad.to_string(),
                "load_timeout" => cfg.kv.snapshot.load_timeout = bad.to_string(),
                _ => cfg.kv.snapshot.max_size = bad.to_string(),
            }
            let err = cfg.validate().expect_err("bad unit → refuse").to_string();
            assert!(err.contains(field) && err.contains(bad), "{field}={bad}: {err}");
        }
    }

    #[test]
    fn test_kv_eviction_policy_is_case_sensitive() {
        // `from_str_lossy` matches the exact lowercase spellings, so
        // "AllKeys-LRU" would have fallen through to the default.
        let mut cfg = Config::default_config().unwrap();
        cfg.kv.eviction_policy = "AllKeys-LRU".to_string();
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn test_kv_eviction_policy_rejected_from_toml() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r#"
[kv]
eviction_policy = "lru"
"#,
        )
        .unwrap();

        // Parsing still succeeds — the field is a plain String; it is
        // `validate()` (called by `ephpm` before startup) that rejects it.
        let config = Config::load(&file).unwrap();
        assert!(config.validate().is_err());
    }

    // ── Mode-selecting string knobs: no silent fallback ──────────────────
    //
    // `[kv] compression`, `[cluster.kv] replication_mode` and
    // `[db.sqlite.replication] role` are each parsed lossily downstream (an
    // unknown value silently became "none" / "async" / single-node). These
    // pin that `validate()` rejects a typo and names the accepted values.

    fn validate_toml(body: &str) -> Result<(), ConfigError> {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(&file, body).unwrap();
        Config::load(&file).unwrap().validate()
    }

    #[test]
    fn test_kv_compression_accepts_every_documented_value() {
        for algo in KV_COMPRESSION_ALGOS.iter().copied().chain(["GZIP", "Zstd"]) {
            validate_toml(&format!("[kv]\ncompression = \"{algo}\"\n"))
                .unwrap_or_else(|e| panic!("{algo} must validate, got: {e}"));
        }
    }

    #[test]
    fn test_kv_compression_typo_is_rejected() {
        let err = validate_toml("[kv]\ncompression = \"gz\"\n")
            .expect_err("a typo must not silently mean \"none\"");
        let msg = err.to_string();
        assert!(msg.contains("\"gz\""), "the error must name the bad value: {msg}");
        for algo in KV_COMPRESSION_ALGOS {
            assert!(msg.contains(algo), "the error must list {algo}: {msg}");
        }
    }

    #[test]
    fn self_sandbox_accepts_every_documented_value_case_insensitively() {
        for mode in SELF_SANDBOX_MODES.iter().copied().chain(["AUTO", "Enforce", "OFF"]) {
            validate_toml(&format!("[server]\nself_sandbox = \"{mode}\"\n"))
                .unwrap_or_else(|e| panic!("{mode} must validate, got: {e}"));
        }
    }

    #[test]
    fn self_sandbox_typo_is_rejected() {
        let err = validate_toml("[server]\nself_sandbox = \"enfore\"\n")
            .expect_err("a typo must not silently leave the engine unsandboxed");
        let msg = err.to_string();
        assert!(msg.contains("\"enfore\""), "the error must name the bad value: {msg}");
        for mode in SELF_SANDBOX_MODES {
            assert!(msg.contains(mode), "the error must list {mode}: {msg}");
        }
    }

    #[test]
    fn self_sandbox_default_is_auto() {
        let config = Config::default_config().expect("default config");
        assert_eq!(config.server.self_sandbox, "auto");
        assert_eq!(config.server.self_sandbox_mode(), SelfSandboxMode::Auto);
    }

    #[test]
    fn self_sandbox_mode_maps_every_value() {
        let mode = |s: &str| {
            ServerConfig { self_sandbox: s.to_string(), ..Default::default() }.self_sandbox_mode()
        };
        assert_eq!(mode("auto"), SelfSandboxMode::Auto);
        assert_eq!(mode("enforce"), SelfSandboxMode::Enforce);
        assert_eq!(mode("off"), SelfSandboxMode::Off);
        assert_eq!(mode("  ENFORCE  "), SelfSandboxMode::Enforce);
    }

    #[test]
    fn require_privilege_drop_defaults_true_in_multi_tenant_only() {
        // Single-tenant: not enforced unless opted in.
        let single = ServerConfig::default();
        assert!(single.sites_dir.is_none());
        assert!(!single.require_privilege_drop_enforced());

        // Multi-tenant: enforced by default (the F3 fail-closed posture).
        let multi = ServerConfig {
            sites_dir: Some(std::path::PathBuf::from("/srv/sites")),
            ..Default::default()
        };
        assert!(multi.require_privilege_drop_enforced());

        // Explicit values always win over the tenancy-derived default.
        let forced_off = ServerConfig {
            sites_dir: Some(std::path::PathBuf::from("/srv/sites")),
            require_privilege_drop: Some(false),
            ..Default::default()
        };
        assert!(!forced_off.require_privilege_drop_enforced());
        let forced_on = ServerConfig { require_privilege_drop: Some(true), ..Default::default() };
        assert!(forced_on.require_privilege_drop_enforced());
    }

    #[test]
    fn test_cluster_kv_replication_mode_values() {
        for mode in ["async", "sync", "SYNC"] {
            validate_toml(&format!("[cluster.kv]\nreplication_mode = \"{mode}\"\n"))
                .unwrap_or_else(|e| panic!("{mode} must validate, got: {e}"));
        }
        let err = validate_toml("[cluster.kv]\nreplication_mode = \"synch\"\n")
            .expect_err("a typo must not silently mean async");
        let msg = err.to_string();
        assert!(
            msg.contains("\"synch\"") && msg.contains("async") && msg.contains("sync"),
            "{msg}"
        );
    }

    #[test]
    fn test_anti_entropy_interval_floor() {
        // `0` (disabled) and any value at or above the floor validate.
        for secs in [0, MIN_ANTI_ENTROPY_INTERVAL_SECS, 300] {
            validate_toml(&format!("[cluster.kv]\nanti_entropy_interval_secs = {secs}\n"))
                .unwrap_or_else(|e| panic!("{secs}s must validate, got: {e}"));
        }
        // A non-zero sub-floor value is refused, naming the value and the floor.
        for bad in [1, MIN_ANTI_ENTROPY_INTERVAL_SECS - 1] {
            let err = validate_toml(&format!("[cluster.kv]\nanti_entropy_interval_secs = {bad}\n"))
                .expect_err("a sub-floor interval must fail startup");
            let msg = err.to_string();
            assert!(msg.contains("anti_entropy_interval_secs"), "{msg}");
            assert!(msg.contains(&bad.to_string()), "must name the bad value: {msg}");
            assert!(
                msg.contains(&MIN_ANTI_ENTROPY_INTERVAL_SECS.to_string()),
                "must name floor: {msg}"
            );
        }
    }

    #[test]
    fn test_sqlite_replication_role_values() {
        for role in SQLITE_REPLICATION_ROLES {
            validate_toml(&format!("[db.sqlite]\n[db.sqlite.replication]\nrole = \"{role}\"\n"))
                .unwrap_or_else(|e| panic!("{role} must validate, got: {e}"));
        }
        // Omitting the section keeps the "auto" default and validates.
        validate_toml("[db.sqlite]\n").expect("default role must validate");
    }

    #[test]
    fn test_sqlite_replication_role_typo_is_rejected() {
        // Both a misspelling and a wrong case used to fall through to
        // single-node silently (`is_clustered_sqlite` matches exact strings).
        for bad in ["primay", "Primary", "standalone", ""] {
            let err =
                validate_toml(&format!("[db.sqlite]\n[db.sqlite.replication]\nrole = \"{bad}\"\n"))
                    .expect_err("a typo'd role must fail startup");
            let msg = err.to_string();
            assert!(msg.contains(&format!("\"{bad}\"")), "must name the bad value: {msg}");
            for role in SQLITE_REPLICATION_ROLES {
                assert!(msg.contains(role), "must list {role}: {msg}");
            }
        }
    }

    // ── Unmapped EPHPM_* environment variables ───────────────────────────

    #[test]
    fn unmapped_env_vars_flags_single_underscore_nesting() {
        let hits = unmapped_env_vars([
            "EPHPM_SERVER_LISTEN",
            "EPHPM_DB_SQLITE_PATH",
            "EPHPM_SERVER__LISTEN",
            "PATH",
        ]);
        assert_eq!(
            hits,
            vec![
                UnmappedEnvVar {
                    name: "EPHPM_SERVER_LISTEN".into(),
                    suggestion: Some("EPHPM_SERVER__LISTEN".into()),
                },
                UnmappedEnvVar {
                    name: "EPHPM_DB_SQLITE_PATH".into(),
                    suggestion: Some("EPHPM_DB__SQLITE_PATH".into()),
                },
            ]
        );
    }

    #[test]
    fn unmapped_env_vars_flags_unknown_sections_without_suggestion() {
        let hits = unmapped_env_vars(["EPHPM_SEVER__LISTEN", "EPHPM_LISTEN"]);
        assert_eq!(hits.len(), 2);
        assert!(hits.iter().all(|h| h.suggestion.is_none()), "{hits:?}");
    }

    #[test]
    fn unmapped_env_vars_stays_silent_for_non_config_vars() {
        // The reasons the root config is lenient must not produce warnings.
        let hits = unmapped_env_vars([
            "EPHPM_SERVICE_LOG_FILE",
            "EPHPM_URL",
            "EPHPM_BINARY",
            "EPHPM_KV_PASSWORD",
            "EPHPM_MIDDLEWARE_DIR",
            "EPHPM_FATAL_HANDLER",
            "EPHPM_CLUSTER_URL_0",
            "EPHPM_PHP__MEMORY_LIMIT",
            "EPHPM_KV__SECRET",
            "EPHPM_RELEASE_VERSION",
            "EPHPM_SESSION_SECRET",
            "EPHPM_PREVIEW_SESSION_SECRET",
        ]);
        assert_eq!(hits, []);
    }

    #[test]
    fn env_references_collects_middleware_env_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            "[[middleware]]\nlibrary = \"github-auth\"\norder = 1\n\
             config = { client_secret = \"env:EPHPM_GH_SECRET\", nested = { list = \
             [\"env:OTHER\", \"literal\", \"env:\"] } }\n\
             [[middleware]]\nlibrary = \"cors\"\norder = 2\n\
             config = { again = \"env:EPHPM_GH_SECRET\" }\n",
        )
        .unwrap();
        let config = Config::load(&file).unwrap();
        assert_eq!(config.env_references(), ["EPHPM_GH_SECRET", "OTHER"]);
        assert_eq!(Config::default().env_references(), Vec::<String>::new());
    }

    /// Every `EPHPM_*` variable the repository reads or sets directly (not
    /// through the `EPHPM_<SECTION>__<KEY>` config mapping) must be exempt
    /// from the unmapped-variable startup warning — otherwise ePHPm warns
    /// about its own variables. Scans Rust env reads/sets (`var`, `var_os`,
    /// `Command::env`, `set_var`, …), `NAME=` / `NAME:` / `name: NAME`
    /// assignments in workflow, k8s, Docker and shell files, and `NAME=`
    /// exports in the Markdown docs.
    #[test]
    fn every_non_config_env_read_in_the_repo_is_exempt() {
        // Read only by commands that never run the startup check (`ephpm
        // exec` / `ephpm php` tests), so exempting them would be noise.
        // Docs: `EPHPM_PHP_MODE=worker` is the deliberate wrong-spelling example
        // in environment-variables.md, and `EPHPM_PID=$!` is a shell-local
        // variable in a k8s snippet, never exported.
        const SCAN_IGNORE: &[&str] =
            &["EPHPM_EXEC_LEAK_CANARY", "EPHPM_CLI_TEST_VAR", "EPHPM_PHP_MODE", "EPHPM_PID"];
        const RUST_CALLS: &[&str] =
            &["var", "var_os", "env", "set_var", "remove_var", "env_remove"];

        fn name_at(text: &str, start: usize) -> &str {
            let end = text[start..]
                .find(|c: char| !(c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'))
                .map_or(text.len(), |i| start + i);
            text[start..end].trim_end_matches('_')
        }

        fn scan(path: &Path, found: &mut Vec<(String, String)>) {
            let Ok(entries) = std::fs::read_dir(path) else { return };
            for entry in entries.flatten() {
                let p = entry.path();
                let fname = entry.file_name().to_string_lossy().into_owned();
                if p.is_dir() {
                    if !matches!(fname.as_str(), "target" | ".claude" | "node_modules" | "vendor") {
                        scan(&p, found);
                    }
                    continue;
                }
                let ext = p.extension().and_then(|e| e.to_str()).unwrap_or_default();
                let is_rust = ext == "rs";
                let is_md = ext == "md";
                let is_other = matches!(ext, "yml" | "yaml" | "sh" | "ps1")
                    || fname.starts_with("Dockerfile")
                    || fname == "Tiltfile";
                if !is_rust && !is_md && !is_other {
                    continue;
                }
                let Ok(text) = std::fs::read_to_string(&p) else { continue };
                let mut from = 0;
                while let Some(off) = text[from..].find("EPHPM_") {
                    let at = from + off;
                    from = at + 6;
                    let name = name_at(&text, at);
                    if name.len() <= 6 || name.contains("__") {
                        continue;
                    }
                    let before = &text[..at];
                    let after = &text[at + name.len()..];
                    let hit = if is_rust {
                        // `<call>(` + optional whitespace + `"EPHPM_…`
                        before.strip_suffix('"').is_some_and(|b| {
                            b.trim_end().strip_suffix('(').is_some_and(|b| {
                                let ident_start = b
                                    .rfind(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                                    .map_or(0, |i| i + 1);
                                RUST_CALLS.contains(&&b[ident_start..])
                            })
                        })
                    } else if is_md {
                        // Docs telling the operator to export a variable.
                        after.starts_with('=')
                    } else {
                        after.starts_with('=')
                            || after.starts_with(':')
                            || before.trim_end().ends_with("name:")
                    };
                    if hit {
                        found.push((name.to_string(), p.display().to_string()));
                    }
                }
            }
        }

        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut found = Vec::new();
        for dir in [
            "crates", "xtask", "examples", "docker", "k8s", ".github", "scripts", "tests", "site",
            "docs",
        ] {
            scan(&root.join(dir), &mut found);
        }
        let names: Vec<&str> = found.iter().map(|(n, _)| n.as_str()).collect();
        // Sanity: the scan really sees the known direct reads.
        for must in
            ["EPHPM_SERVICE_LOG_FILE", "EPHPM_KV_PASSWORD", "EPHPM_MIDDLEWARE_DIR", "EPHPM_URL"]
        {
            assert!(names.contains(&must), "scan did not find {must}; scanner is broken");
        }
        let unexempt: Vec<&(String, String)> = found
            .iter()
            .filter(|(n, _)| !SCAN_IGNORE.contains(&n.as_str()))
            .filter(|(n, _)| !unmapped_env_vars([n.as_str()]).is_empty())
            .collect();
        assert!(
            unexempt.is_empty(),
            "these EPHPM_* variables are read/set directly but would trigger the \
             unmapped-variable warning; add them to NON_CONFIG_ENV_VARS: {unexempt:#?}"
        );
    }

    #[test]
    fn config_top_level_sections_match_struct() {
        // Every section name must be a real top-level key: setting it to an
        // invalid scalar must be a load error, not silently ignored.
        for section in TOP_LEVEL_SECTIONS {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("ephpm.toml");
            std::fs::write(&file, format!("{section} = 1\n")).unwrap();
            assert!(Config::load(&file).is_err(), "{section} is not a Config field");
        }
    }

    // ── OPcache timestamp validation ────────────────────────────────────

    #[test]
    fn test_opcache_validate_timestamps_defaults_to_none() {
        let cfg = PhpConfig::default();
        assert_eq!(cfg.opcache_validate_timestamps, None);
        assert_eq!(cfg.opcache_revalidate_freq, None);
    }

    #[test]
    fn test_opcache_mode_defaults_serve_off_dev_on() {
        let cfg = PhpConfig::default();
        // Unset → mode default: serve off, dev on.
        assert!(!cfg.effective_validate_timestamps(false), "serve default must be off");
        assert!(cfg.effective_validate_timestamps(true), "dev default must be on");
    }

    #[test]
    fn test_opcache_explicit_override_wins_in_both_modes() {
        let on = PhpConfig { opcache_validate_timestamps: Some(true), ..PhpConfig::default() };
        assert!(on.effective_validate_timestamps(false), "explicit true forces on under serve");
        assert!(on.effective_validate_timestamps(true));

        let off = PhpConfig { opcache_validate_timestamps: Some(false), ..PhpConfig::default() };
        assert!(!off.effective_validate_timestamps(true), "explicit false forces off under dev");
        assert!(!off.effective_validate_timestamps(false));
    }

    #[test]
    fn test_opcache_ini_lines_serve_default() {
        // Serve mode now emits the derived autotuning profile in addition to
        // validate_timestamps. The exact opcache/memory byte values depend on
        // the host's detected memory budget, so assert on the *keys* present
        // and the environment-independent ones (assertions, realpath, files).
        let cfg = PhpConfig::default();
        let lines = cfg.opcache_ini_lines(false, false);
        let keys: Vec<&str> = lines.iter().map(|(k, _)| k.as_str()).collect();
        assert!(keys.contains(&"opcache.validate_timestamps"));
        assert!(keys.contains(&"opcache.memory_consumption"));
        assert!(keys.contains(&"opcache.interned_strings_buffer"));
        assert!(keys.contains(&"opcache.jit_buffer_size"));
        assert!(keys.contains(&"opcache.max_accelerated_files"));
        assert!(keys.contains(&"realpath_cache_size"));
        assert!(keys.contains(&"realpath_cache_ttl"));
        assert!(keys.contains(&"zend.assertions"));
        // Environment-independent derived values.
        let get = |k: &str| lines.iter().find(|(key, _)| key == k).map(|(_, v)| v.as_str());
        assert_eq!(get("opcache.validate_timestamps"), Some("0"));
        assert_eq!(get("opcache.max_accelerated_files"), Some("20000"));
        assert_eq!(get("realpath_cache_size"), Some("16M"));
        assert_eq!(get("realpath_cache_ttl"), Some("600"));
        assert_eq!(get("zend.assertions"), Some("-1"));
    }

    /// The Windows-only per-process `opcache.cache_id` line, in the position
    /// [`AutoTune::ini_lines`] emits it — after `validate_timestamps` /
    /// `revalidate_freq`, before every derived tunable. Empty on Unix, where
    /// the directive does not exist in PHP at all.
    fn cache_id_lines() -> Vec<(String, String)> {
        if cfg!(windows) {
            vec![("opcache.cache_id".to_string(), format!("ephpm-{}", process::id()))]
        } else {
            Vec::new()
        }
    }

    #[test]
    fn test_opcache_ini_lines_dev_default() {
        // Dev mode derives nothing — only the mode-appropriate
        // validate_timestamps line plus the always-emitted memory_limit,
        // keeping the dev php.ini minimal. (On Windows the per-process
        // opcache.cache_id rides along: the ASLR reattach collision kills
        // `ephpm dev` just as dead as `ephpm serve`.)
        let cfg = PhpConfig::default();
        let lines = cfg.opcache_ini_lines(true, false);
        let mut expected = vec![("opcache.validate_timestamps".to_string(), "1".to_string())];
        expected.extend(cache_id_lines());
        expected.push(("memory_limit".to_string(), "128M".to_string()));
        assert_eq!(lines, expected);
    }

    #[test]
    fn test_opcache_ini_lines_include_revalidate_freq_when_set() {
        // Dev mode so no derived lines interfere — assert exact output.
        let cfg = PhpConfig {
            opcache_validate_timestamps: Some(true),
            opcache_revalidate_freq: Some(60),
            ..PhpConfig::default()
        };
        let lines = cfg.opcache_ini_lines(true, false);
        let mut expected = vec![
            ("opcache.validate_timestamps".to_string(), "1".to_string()),
            ("opcache.revalidate_freq".to_string(), "60".to_string()),
        ];
        expected.extend(cache_id_lines());
        expected.push(("memory_limit".to_string(), "128M".to_string()));
        assert_eq!(lines, expected);
    }

    #[test]
    fn test_memory_limit_emitted_in_dev_mode() {
        // Regression: `[php] memory_limit` resolves through the bottom
        // ("stock default") tier of the three-tier resolver, so it used to be
        // filtered out of the generated php.ini as `Origin::Default`. Dev mode
        // derives nothing, so this is where the drop always bit.
        let cfg = PhpConfig { memory_limit: Some("512M".to_string()), ..PhpConfig::default() };
        let lines = cfg.opcache_ini_lines(true, false);
        assert!(
            lines.contains(&("memory_limit".to_string(), "512M".to_string())),
            "dev-mode php.ini must carry [php] memory_limit, got: {lines:?}"
        );
    }

    #[test]
    fn test_memory_limit_emitted_when_origin_is_default() {
        // Platform-independent form of the same regression: whatever the host
        // detects, a memory_limit that resolved to the bottom tier must still
        // reach the generated ini. This is the serve-mode path on macOS, where
        // `read_total_system_memory()` returns `None` so `derive_tuning`
        // produces no `memory_limit`.
        let mut at = PhpConfig::default().autotune(true, false);
        at.memory_limit = TunedValue { value: "384M".to_string(), origin: Origin::Default };
        let lines = at.ini_lines();
        assert!(
            lines.contains(&("memory_limit".to_string(), "384M".to_string())),
            "Origin::Default memory_limit must still be emitted, got: {lines:?}"
        );
    }

    #[test]
    fn test_explicit_memory_limit_wins_in_serve_mode() {
        // Regression (v0.13.0 RC stress, W2): an explicit `[php] memory_limit`
        // used to sit in the bottom tier, under the derived value, so on every
        // host with a detectable memory budget (Linux, Windows) serve mode
        // silently replaced it — 15.9 GB per request on a 64 GB host.
        let cfg = PhpConfig { memory_limit: Some("512M".to_string()), ..PhpConfig::default() };
        let at = cfg.autotune(false, false);
        assert_eq!(at.memory_limit.value, "512M");
        assert_eq!(at.memory_limit.origin, Origin::Explicit);
        let lines = at.ini_lines();
        assert!(
            lines.contains(&("memory_limit".to_string(), "512M".to_string())),
            "serve-mode php.ini must carry [php] memory_limit, got: {lines:?}"
        );
        // php_memory_limit is the same setting and wins when both are set.
        let both = PhpConfig {
            memory_limit: Some("512M".to_string()),
            php_memory_limit: Some("300M".to_string()),
            ..PhpConfig::default()
        };
        assert_eq!(both.autotune(false, false).memory_limit.value, "300M");
    }

    #[test]
    fn test_derived_memory_limit_never_exceeds_an_explicit_ceiling() {
        // Whatever this host derives (>= 128M) or defaults to (128M), an
        // explicit memory_limit_max below it wins — the narrower setting.
        for dev in [false, true] {
            let cfg =
                PhpConfig { memory_limit_max: Some("64M".to_string()), ..PhpConfig::default() };
            let at = cfg.autotune(dev, false);
            assert_eq!(at.memory_limit.value, "64M", "dev={dev}");
            assert_ne!(at.memory_limit.origin, Origin::Explicit);
        }
        // A ceiling above the derived/default value leaves it alone.
        let cfg = PhpConfig { memory_limit_max: Some("-1".to_string()), ..PhpConfig::default() };
        assert_eq!(cfg.autotune(true, false).memory_limit.value, "128M");
    }

    #[test]
    fn test_parse_php_memory_quantity() {
        assert_eq!(parse_php_memory_quantity("-1"), Ok(None));
        assert_eq!(parse_php_memory_quantity(" -1 "), Ok(None));
        assert_eq!(parse_php_memory_quantity("0"), Ok(Some(0)));
        assert_eq!(parse_php_memory_quantity("1048576"), Ok(Some(MIB)));
        assert_eq!(parse_php_memory_quantity("512k"), Ok(Some(512 * 1024)));
        assert_eq!(parse_php_memory_quantity("256M"), Ok(Some(256 * MIB)));
        assert_eq!(parse_php_memory_quantity("2g"), Ok(Some(2048 * MIB)));
        for bad in
            ["", "M", "-2", "-1M", "128MB", "1.5G", "0x10M", "12 M", "abc", "99999999999999G"]
        {
            assert!(parse_php_memory_quantity(bad).is_err(), "{bad:?} must be rejected");
        }
    }

    #[test]
    fn test_format_and_clamp_memory_limit() {
        assert_eq!(format_php_memory_quantity(2048 * MIB), "2G");
        assert_eq!(format_php_memory_quantity(768 * MIB), "768M");
        assert_eq!(format_php_memory_quantity(1536), "1536");
        assert_eq!(format_php_memory_quantity(3 * 1024), "3K");
        assert_eq!(clamp_memory_limit("1024M".into(), Some(256 * MIB)), "256M");
        assert_eq!(clamp_memory_limit("-1".into(), Some(256 * MIB)), "256M");
        assert_eq!(clamp_memory_limit("128M".into(), Some(256 * MIB)), "128M");
        assert_eq!(clamp_memory_limit("1024M".into(), None), "1024M");
    }

    #[test]
    fn test_memory_limit_max_validation() {
        let validate = |php: &str| {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("ephpm.toml");
            std::fs::write(&file, format!("[php]\n{php}")).unwrap();
            Config::load(&file).and_then(|c| c.validate().map(|()| c))
        };
        let ok = validate("memory_limit_max = \"512M\"\n").expect("valid ceiling");
        assert_eq!(ok.php.memory_limit_max.as_deref(), Some("512M"));
        assert_eq!(ok.php.memory_limit_ceiling_bytes(), Some(512 * MIB));
        validate("memory_limit_max = \"-1\"\nmemory_limit = \"-1\"\n").expect("no ceiling");
        validate("memory_limit_max = \"256M\"\nmemory_limit = \"256M\"\n").expect("at ceiling");
        validate("memory_limit_max = \"256M\"\nmemory_limit = \"128M\"\n").expect("below");

        for (body, needle) in [
            ("memory_limit_max = \"512MB\"\n", "memory_limit_max"),
            ("memory_limit_max = \"lots\"\n", "memory_limit_max"),
            ("memory_limit_max = \"256M\"\nmemory_limit = \"512M\"\n", "above"),
            ("memory_limit_max = \"256M\"\nmemory_limit = \"-1\"\n", "above"),
            ("memory_limit_max = \"256M\"\nphp_memory_limit = \"1G\"\n", "above"),
        ] {
            let err = validate(body).expect_err(body).to_string();
            assert!(err.contains(needle), "{body}: {err}");
        }
    }

    #[test]
    fn test_derive_tuning_memory_limit_is_capped() {
        // RC stress W2: 64 GB host, concurrency 4 derived 15,921M per request.
        let d = derive_tuning(Some(32.0), Some(64 * 1024 * MIB), 4, false);
        assert_eq!(d.memory_limit.as_deref(), Some("1024M"));
    }

    // --- Resource-aware autotuning: cgroup memory parsing ---

    #[test]
    fn test_parse_cgroup_v2_memory_max_real_limit() {
        // 320 MiB limit.
        let bytes = 320 * 1024 * 1024;
        assert_eq!(parse_cgroup_v2_memory_max(&format!("{bytes}\n")), Some(bytes));
    }

    #[test]
    fn test_parse_cgroup_v2_memory_max_unlimited() {
        assert_eq!(parse_cgroup_v2_memory_max("max\n"), None);
        assert_eq!(parse_cgroup_v2_memory_max("MAX"), None);
        // Zero is treated as no usable limit.
        assert_eq!(parse_cgroup_v2_memory_max("0"), None);
    }

    #[test]
    fn test_parse_cgroup_v1_memory_limit_real_limit() {
        let bytes = 4u64 * 1024 * 1024 * 1024; // 4 GiB
        assert_eq!(parse_cgroup_v1_memory_limit(&format!("{bytes}\n")), Some(bytes));
    }

    #[test]
    fn test_parse_cgroup_v1_memory_limit_unlimited_sentinel() {
        // The classic cgroup v1 "unlimited" sentinel (i64::MAX page-aligned).
        assert_eq!(parse_cgroup_v1_memory_limit("9223372036854771712"), None);
        // Near-u64::MAX also counts as unlimited.
        assert_eq!(parse_cgroup_v1_memory_limit(&u64::MAX.to_string()), None);
        // Zero => no limit.
        assert_eq!(parse_cgroup_v1_memory_limit("0"), None);
    }

    #[test]
    fn test_parse_meminfo_memtotal() {
        let sample = "MemTotal:        4028860 kB\nMemFree:  100000 kB\n";
        // 4028860 KiB -> bytes.
        assert_eq!(parse_meminfo_memtotal(sample), Some(4_028_860 * 1024));
        assert_eq!(parse_meminfo_memtotal("MemFree: 1 kB"), None);
    }

    // --- Resource-aware autotuning: job-object / physical-RAM selection ---

    #[test]
    fn test_select_memory_budget_prefers_a_restricting_job_limit() {
        let gib = 1024 * MIB;
        // A 2 GiB job limit on a 128 GiB box is a real restriction.
        assert_eq!(
            select_memory_budget(Some(2 * gib), Some(128 * gib)),
            (Some(2 * gib), MemorySource::JobObject)
        );
    }

    #[test]
    fn test_select_memory_budget_ignores_a_non_restricting_job_limit() {
        let gib = 1024 * MIB;
        // A job limit at or above physical RAM caps nothing the hardware does
        // not already cap — report the honest physical figure instead.
        assert_eq!(
            select_memory_budget(Some(256 * gib), Some(128 * gib)),
            (Some(128 * gib), MemorySource::SystemTotal)
        );
        assert_eq!(
            select_memory_budget(Some(128 * gib), Some(128 * gib)),
            (Some(128 * gib), MemorySource::SystemTotal)
        );
    }

    #[test]
    fn test_select_memory_budget_without_a_job_limit() {
        let gib = 1024 * MIB;
        assert_eq!(
            select_memory_budget(None, Some(64 * gib)),
            (Some(64 * gib), MemorySource::SystemTotal)
        );
    }

    #[test]
    fn test_select_memory_budget_job_limit_only() {
        let gib = 1024 * MIB;
        // Physical RAM unreadable but a job limit is known: still better than
        // nothing, and labelled as what it is.
        assert_eq!(
            select_memory_budget(Some(4 * gib), None),
            (Some(4 * gib), MemorySource::JobObject)
        );
    }

    #[test]
    fn test_select_memory_budget_nothing_detectable_stays_unknown() {
        // The fallback must remain "unknown" + PHP-stock floors, never a guess.
        assert_eq!(select_memory_budget(None, None), (None, MemorySource::Unknown));
        assert_eq!(MemorySource::Unknown.label(), "unknown");
        assert_eq!(MemorySource::JobObject.label(), "job-object");
        assert_eq!(MemorySource::SystemTotal.label(), "system-total");
    }

    #[test]
    fn test_select_job_memory_limit_requires_the_flag() {
        let gib = 1024 * MIB;
        // Fields are only meaningful when their LimitFlags bit is set; a stale
        // non-zero value with no flag must not be read as a limit.
        assert_eq!(select_job_memory_limit(0, 2 * gib, 4 * gib), None);
        // Flag set but the value is zero => not a 0-byte cap, just unset.
        assert_eq!(select_job_memory_limit(JOB_OBJECT_LIMIT_JOB_MEMORY_FLAG, 0, 0), None);
    }

    #[test]
    fn test_select_job_memory_limit_picks_the_smaller_enabled_cap() {
        let gib = 1024 * MIB;
        assert_eq!(
            select_job_memory_limit(JOB_OBJECT_LIMIT_PROCESS_MEMORY_FLAG, 2 * gib, 4 * gib),
            Some(2 * gib)
        );
        assert_eq!(
            select_job_memory_limit(JOB_OBJECT_LIMIT_JOB_MEMORY_FLAG, 2 * gib, 4 * gib),
            Some(4 * gib)
        );
        // Both set => the process actually lives under the smaller of the two.
        assert_eq!(
            select_job_memory_limit(
                JOB_OBJECT_LIMIT_PROCESS_MEMORY_FLAG | JOB_OBJECT_LIMIT_JOB_MEMORY_FLAG,
                6 * gib,
                4 * gib,
            ),
            Some(4 * gib)
        );
        // Other job limits (e.g. JOB_OBJECT_LIMIT_ACTIVE_PROCESS = 0x8) must
        // not be mistaken for memory limits.
        assert_eq!(select_job_memory_limit(0x0000_0008, 2 * gib, 4 * gib), None);
    }

    /// Behavioural: on a real Windows host the physical-RAM probe must return a
    /// plausible figure, not `None` — this is the bug this coverage exists for
    /// (`mem=unknown` on Windows regardless of installed RAM).
    #[cfg(windows)]
    #[test]
    fn test_windows_physical_memory_probe_reports_a_real_figure() {
        let phys = read_total_system_memory().expect("GlobalMemoryStatusEx must report total RAM");
        // Any machine that can run ePHPm has >= 256 MiB; nothing has 1 PiB.
        assert!(phys >= 256 * MIB, "implausibly small physical RAM: {phys} bytes");
        assert!(phys < 1024 * 1024 * MIB, "implausibly large physical RAM: {phys} bytes");
    }

    /// Behavioural: the whole detection chain must produce a budget on Windows,
    /// with a source label that matches which probe won.
    #[cfg(windows)]
    #[test]
    fn test_windows_detect_memory_budget_is_never_unknown() {
        let (budget, source) = detect_memory_budget();
        assert!(budget.is_some(), "Windows memory budget must be detectable, got {source:?}");
        assert!(
            matches!(source, MemorySource::SystemTotal | MemorySource::JobObject),
            "unexpected Windows memory source: {source:?}"
        );
    }

    /// Behavioural: with a budget in hand, serve mode must derive the
    /// memory-shaped knobs instead of falling back to the PHP-stock floors.
    #[cfg(windows)]
    #[test]
    fn test_windows_serve_autotune_derives_memory_shaped_knobs() {
        let at = PhpConfig::default().autotune(false, false);
        assert_eq!(at.memory_consumption.origin, Origin::Derived);
        assert_eq!(at.memory_limit.origin, Origin::Derived);
        assert_ne!(at.mem_source, MemorySource::Unknown);
    }

    // --- Resource-aware autotuning: derivation formulas ---

    #[test]
    fn test_derive_tuning_dev_mode_is_empty() {
        // Dev keeps PHP-friendly defaults regardless of resources.
        let d = derive_tuning(Some(4.0), Some(4 * 1024 * 1024 * 1024), 4, true);
        assert_eq!(d, DerivedTuning::default());
    }

    #[test]
    fn test_derive_tuning_small_pod_320mi_quarter_cpu() {
        // 320 MiB / 0.25 CPU => 1 worker.
        let mem = 320 * 1024 * 1024;
        let d = derive_tuning(Some(0.25), Some(mem), 1, false);
        // 18% of 320 MiB = 57.6 MiB -> clamps up to the 64 MB floor.
        assert_eq!(d.opcache_memory_consumption, Some(64));
        // interned: 64/16 = 4 -> clamps up to 8.
        assert_eq!(d.opcache_interned_strings_buffer, Some(8));
        // jit: 320MiB/64 = 5 MB -> clamps up to 32.
        assert_eq!(d.opcache_jit_buffer_size, Some(32));
        assert_eq!(d.opcache_max_accelerated_files, Some(20_000));
        // memory_limit: (320 - 64 opcache - 64 overhead)/1 = 192 MiB.
        assert_eq!(d.memory_limit.as_deref(), Some("192M"));
        assert_eq!(d.realpath_cache_size.as_deref(), Some("16M"));
        assert_eq!(d.realpath_cache_ttl, Some(600));
        assert_eq!(d.zend_assertions, Some(-1));
    }

    #[test]
    fn test_derive_tuning_large_4gi_4cpu() {
        let mem = 4u64 * 1024 * 1024 * 1024; // 4 GiB
        let d = derive_tuning(Some(4.0), Some(mem), 4, false);
        // 18% of 4096 MiB = 737 MiB -> clamps down to the platform ceiling:
        // 512 MB on Unix, 256 MB on Windows (pagefile-backed, commit-charged
        // in full at startup).
        let ceiling = opcache_shm_ceiling_mb();
        assert_eq!(d.opcache_memory_consumption, Some(ceiling));
        // interned: ceiling/16 -> 32 on Unix, 16 on Windows (both within [8,64]).
        assert_eq!(d.opcache_interned_strings_buffer, Some(ceiling / 16));
        // jit: 4096/64 = 64 MB (at the ceiling) — not platform-shaped.
        assert_eq!(d.opcache_jit_buffer_size, Some(64));
        // memory_limit: (4096 - ceiling - 64)/4 -> 880M on Unix, 944M on Windows.
        let expected_limit = format!("{}M", (4096 - u64::from(ceiling) - 64) / 4);
        assert_eq!(d.memory_limit.as_deref(), Some(expected_limit.as_str()));
    }

    // --- Windows OPcache SHM: ASLR reattach collision (issue #362) ---

    #[test]
    fn test_windows_opcache_shm_ceiling_is_pinned() {
        // The Windows ceiling is load-bearing, not cosmetic: PHP's Windows SHM
        // segment is pagefile-backed and commit-charged in full at startup, and
        // a create failure is a hard exit(-2) inside php_module_startup. Pin
        // both constants so a future tuning sweep cannot quietly raise them.
        assert_eq!(WINDOWS_OPCACHE_SHM_CEILING_MB, 256);
        assert_eq!(UNIX_OPCACHE_SHM_CEILING_MB, 512);
        if cfg!(windows) {
            assert_eq!(opcache_shm_ceiling_mb(), 256);
        } else {
            assert_eq!(opcache_shm_ceiling_mb(), 512);
        }
    }

    #[test]
    fn test_derived_opcache_shm_never_exceeds_platform_ceiling() {
        // Sweep budgets from tiny to absurd; the derived value must always stay
        // inside [64, ceiling] on whatever platform this is compiled for.
        let ceiling = opcache_shm_ceiling_mb();
        for gib in [0u64, 1, 2, 4, 8, 16, 64, 128, 512] {
            let mem = if gib == 0 { None } else { Some(gib * 1024 * MIB) };
            let d = derive_tuning(Some(4.0), mem, 4, false);
            let mb = d.opcache_memory_consumption.expect("serve mode always derives a value");
            assert!(
                (64..=ceiling).contains(&mb),
                "budget {gib}GiB derived {mb}MB, outside [64, {ceiling}]"
            );
        }
    }

    #[test]
    fn test_explicit_opcache_shm_is_honoured_above_the_ceiling() {
        // The ceiling bounds the DERIVED value only — an operator who pins a
        // larger size still gets exactly what they asked for on every platform.
        let cfg = PhpConfig { opcache_memory_consumption: Some(1024), ..PhpConfig::default() };
        let at = cfg.autotune(false, false);
        assert_eq!(at.memory_consumption.value, 1024);
        assert_eq!(at.memory_consumption.origin, Origin::Explicit);
        assert!(
            at.ini_lines()
                .contains(&("opcache.memory_consumption".to_string(), "1024".to_string()))
        );
    }

    #[test]
    fn test_shm_warning_only_fires_for_explicit_over_ceiling_on_windows() {
        // Derived values never warn (they are already capped).
        assert_eq!(PhpConfig::default().autotune(false, false).shm_warning(), None);

        // An explicit value at or below the ceiling never warns.
        let at_low = PhpConfig {
            opcache_memory_consumption: Some(opcache_shm_ceiling_mb()),
            ..PhpConfig::default()
        }
        .autotune(false, false);
        assert_eq!(at_low.shm_warning(), None);

        // An explicit value above it warns on Windows, and stays silent on
        // Unix where the mapping is anonymous and lazily committed.
        let at_high = PhpConfig { opcache_memory_consumption: Some(2048), ..PhpConfig::default() }
            .autotune(false, false);
        if cfg!(windows) {
            let w = at_high.shm_warning().expect("windows warns above the ceiling");
            assert!(w.contains("2048"), "warning should name the value: {w}");
        } else {
            assert_eq!(at_high.shm_warning(), None);
        }
    }

    #[test]
    fn test_windows_emits_private_opcache_cache_id() {
        // The real fix for the "Opcode handlers are unusable due to ASLR"
        // startup abort: a per-process `opcache.cache_id` puts this process in
        // its own SHM namespace, so PHP always takes the segment-create path
        // and never the cross-process reattach path that performs the
        // execute_ex address check. `opcache.cache_id` is a Windows-only PHP
        // directive (the struct field does not exist on POSIX), so it must
        // NOT be emitted elsewhere.
        for (dev, multi) in [(false, false), (true, false), (false, true)] {
            let lines = PhpConfig::default().opcache_ini_lines(dev, multi);
            let found: Vec<&String> =
                lines.iter().filter(|(k, _)| k == "opcache.cache_id").map(|(_, v)| v).collect();
            if cfg!(windows) {
                assert_eq!(found.len(), 1, "dev={dev} multi={multi}: expected one cache_id");
                assert_eq!(found[0], &format!("ephpm-{}", process::id()));
            } else {
                assert!(found.is_empty(), "dev={dev} multi={multi}: cache_id is Windows-only");
            }
        }
    }

    #[test]
    fn test_derive_tuning_unlimited_memory_keeps_php_default() {
        // No detectable memory budget: opcache SHM still gets the sane 64 MB
        // floor, but per-request memory_limit stays None (keep PHP's 128M)
        // rather than inventing a huge number.
        let d = derive_tuning(None, None, 4, false);
        assert_eq!(d.opcache_memory_consumption, Some(64));
        assert_eq!(d.opcache_jit_buffer_size, Some(32));
        assert_eq!(d.memory_limit, None);
    }

    #[test]
    fn test_derive_tuning_memory_limit_floors_at_128() {
        // A tiny 128 MiB pod: (128 - 64 opcache - 64 overhead)/1 = 0 -> floor 128.
        let mem = 128 * 1024 * 1024;
        let d = derive_tuning(Some(0.25), Some(mem), 1, false);
        assert_eq!(d.memory_limit.as_deref(), Some("128M"));
    }

    // --- Three-tier override precedence ---

    #[test]
    fn test_autotune_explicit_beats_derived_beats_default() {
        // Explicit config value wins over any derivation.
        let cfg = PhpConfig {
            opcache_memory_consumption: Some(256),
            php_memory_limit: Some("777M".to_string()),
            zend_assertions: Some(0),
            ..PhpConfig::default()
        };
        let at = cfg.autotune(false, false);
        assert_eq!(at.memory_consumption.value, 256);
        assert_eq!(at.memory_consumption.origin, Origin::Explicit);
        assert_eq!(at.memory_limit.value, "777M");
        assert_eq!(at.memory_limit.origin, Origin::Explicit);
        assert_eq!(at.zend_assertions.value, 0);
        assert_eq!(at.zend_assertions.origin, Origin::Explicit);

        // Unset fields are derived (serve mode).
        assert_eq!(at.max_accelerated_files.origin, Origin::Derived);
        assert_eq!(at.max_accelerated_files.value, 20_000);
        assert_eq!(at.realpath_cache_size.origin, Origin::Derived);
        assert_eq!(at.realpath_cache_size.value, "16M");
    }

    #[test]
    fn test_autotune_dev_mode_leaves_values_at_php_default() {
        // Dev mode derives nothing, so unset knobs resolve to the PHP default
        // and are omitted from the ini (Origin::Default).
        let cfg = PhpConfig::default();
        let at = cfg.autotune(true, false);
        assert_eq!(at.memory_consumption.origin, Origin::Default);
        assert_eq!(at.max_accelerated_files.origin, Origin::Default);
        assert_eq!(at.zend_assertions.origin, Origin::Default);
        // But an explicit knob still wins in dev.
        let cfg2 = PhpConfig { zend_assertions: Some(-1), ..PhpConfig::default() };
        let at2 = cfg2.autotune(true, false);
        assert_eq!(at2.zend_assertions.value, -1);
        assert_eq!(at2.zend_assertions.origin, Origin::Explicit);
    }

    #[test]
    fn test_autotune_summary_line_marks_explicit() {
        let cfg = PhpConfig { opcache_memory_consumption: Some(200), ..PhpConfig::default() };
        let line = cfg.autotune(false, false).summary_line();
        assert!(line.contains("autotune (serve)"));
        // Explicit memory_consumption is marked with a `*` (after the MB unit).
        assert!(line.contains("opcache.memory_consumption=200MB*"), "got: {line}");
    }

    #[test]
    fn test_new_autotune_knobs_load_from_toml() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r#"
[php]
opcache_memory_consumption = 256
opcache_interned_strings_buffer = 24
opcache_jit_buffer_size = 48
opcache_max_accelerated_files = 30000
php_memory_limit = "256M"
realpath_cache_size = "32M"
realpath_cache_ttl = 900
zend_assertions = 0
"#,
        )
        .unwrap();
        let config = Config::load(&file).unwrap();
        assert_eq!(config.php.opcache_memory_consumption, Some(256));
        assert_eq!(config.php.opcache_interned_strings_buffer, Some(24));
        assert_eq!(config.php.opcache_jit_buffer_size, Some(48));
        assert_eq!(config.php.opcache_max_accelerated_files, Some(30000));
        assert_eq!(config.php.php_memory_limit.as_deref(), Some("256M"));
        assert_eq!(config.php.realpath_cache_size.as_deref(), Some("32M"));
        assert_eq!(config.php.realpath_cache_ttl, Some(900));
        assert_eq!(config.php.zend_assertions, Some(0));
    }

    #[test]
    fn test_opcache_config_loads_from_toml() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r"
[php]
opcache_validate_timestamps = true
opcache_revalidate_freq = 60
",
        )
        .unwrap();

        let config = Config::load(&file).unwrap();
        assert_eq!(config.php.opcache_validate_timestamps, Some(true));
        assert_eq!(config.php.opcache_revalidate_freq, Some(60));
    }

    // ── OPcache JIT: shaped default + `[php] opcache_jit` ──────────────

    #[test]
    fn test_opcache_jit_defaults_to_none() {
        assert_eq!(PhpConfig::default().opcache_jit, None);
    }

    #[test]
    fn test_jit_shaped_default_single_site_serve() {
        let at = PhpConfig::default().autotune(false, false);
        assert_eq!(at.jit.origin, Origin::Derived);
        assert!(at.jit_warning().is_none(), "the shaped default must not warn");

        // Issue #365: PHP's tracing JIT (8.4.24+ / 8.5.5+) kills the process
        // when a side trace compiles in a later request than its parent. A
        // stock Laravel app dies after 3 requests on Windows; on Linux it dies
        // at request 2 once any class links against a parent that is not in
        // OPcache SHM. Same faulting frames on both, and on stock `php -S`
        // with no ePHPm involved — so the default is off on every platform.
        //
        // The `disable` line must be emitted, not omitted: PHP <=8.3's stock
        // opcache.jit is `tracing` and serve mode always emits a non-zero
        // jit_buffer_size, so omitting it would leave the JIT on.
        assert_eq!(at.jit.value, JitMode::Disable);
        assert_eq!(at.jit_reason, JitReason::TracingJitBug);
        let lines = at.ini_lines();
        assert!(
            lines.contains(&("opcache.jit".to_string(), "disable".to_string())),
            "single-site serve must emit opcache.jit=disable, got: {lines:?}"
        );
    }

    #[test]
    fn test_jit_default_off_and_explicit_tracing_warns() {
        // The shaped default and its warning are a matched pair: the default
        // protects an operator who never touches the knob, and the warning
        // tells one who overrides it exactly what they are buying.
        let at = PhpConfig::default().autotune(false, false);
        assert_eq!(at.jit.value, JitMode::Disable);
        assert!(at.jit_line().contains("21710"), "got: {}", at.jit_line());

        let explicit = PhpConfig { opcache_jit: Some(JitMode::Tracing), ..PhpConfig::default() }
            .autotune(false, false);
        assert_eq!(explicit.jit.value, JitMode::Tracing, "an explicit knob must always win");
        assert_eq!(explicit.jit_reason, JitReason::Explicit);
        let warning =
            explicit.jit_warning().expect("explicit tracing JIT must warn about php-src PR 21710");
        assert!(warning.contains("21710"), "got: {warning}");

        // `function` never builds traces, so it cannot reach the side-trace
        // path and must never carry the tracing warning.
        let func = PhpConfig { opcache_jit: Some(JitMode::Function), ..PhpConfig::default() }
            .autotune(false, false);
        assert_eq!(func.jit.value, JitMode::Function);
        assert!(func.jit_warning().is_none());
    }

    #[test]
    fn test_jit_shaped_default_multi_tenant_is_disable() {
        let at = PhpConfig::default().autotune(false, true);
        assert_eq!(at.jit.value, JitMode::Disable);
        assert_eq!(at.jit.origin, Origin::Derived);
        assert_eq!(at.jit_reason, JitReason::MultiTenant);
        assert!(at.jit_warning().is_none());
        // Emitting `disable` explicitly is load-bearing: PHP <=8.3's stock
        // opcache.jit is `tracing`, and serve mode always emits a non-zero
        // jit_buffer_size — omitting the line would enable the JIT there.
        let lines = at.ini_lines();
        assert!(
            lines.contains(&("opcache.jit".to_string(), "disable".to_string())),
            "multi-tenant serve must emit opcache.jit=disable, got: {lines:?}"
        );
    }

    #[test]
    fn test_jit_shaped_default_worker_mode_is_disable() {
        let cfg = PhpConfig { mode: PhpMode::Worker, ..PhpConfig::default() };
        let at = cfg.autotune(false, false);
        assert_eq!(at.jit.value, JitMode::Disable);
        assert_eq!(at.jit_reason, JitReason::WorkerMode);
        assert!(
            at.ini_lines().contains(&("opcache.jit".to_string(), "disable".to_string())),
            "worker mode must emit opcache.jit=disable"
        );
    }

    #[test]
    fn test_jit_shaped_default_dev_mode_emits_nothing() {
        // Dev keeps the generated ini minimal: no opcache.jit line at all —
        // PHP's own defaults keep the JIT off (8.3: buffer 0; 8.4+: disable).
        let at = PhpConfig::default().autotune(true, false);
        assert_eq!(at.jit.value, JitMode::Disable);
        assert_eq!(at.jit.origin, Origin::Default);
        assert_eq!(at.jit_reason, JitReason::Dev);
        let lines = at.ini_lines();
        let keys: Vec<&str> = lines.iter().map(|(k, _)| k.as_str()).collect();
        assert!(!keys.contains(&"opcache.jit"), "dev mode must not emit opcache.jit");
        assert!(!keys.contains(&"opcache.jit_buffer_size"));
    }

    #[test]
    fn test_jit_explicit_overrides_shaped_default() {
        // Explicit disable in single-site serve (the "JIT miscompile" escape
        // hatch — must always win).
        let off = PhpConfig { opcache_jit: Some(JitMode::Disable), ..PhpConfig::default() };
        let at = off.autotune(false, false);
        assert_eq!(at.jit.value, JitMode::Disable);
        assert_eq!(at.jit.origin, Origin::Explicit);
        assert_eq!(at.jit_reason, JitReason::Explicit);
        assert!(at.ini_lines().contains(&("opcache.jit".to_string(), "disable".to_string())));

        // Explicit tracing in multi-tenant: operator's documented-cost choice —
        // applied, but warned about. The tracing-JIT crash (#365) is the louder
        // hazard and is reported first on **every** platform — a dead process
        // beats a leaking buffer. Not platform-shaped: `jit_warning` checks the
        // tracing hazard before the multi-tenant one with no `cfg!` involved.
        let on = PhpConfig { opcache_jit: Some(JitMode::Tracing), ..PhpConfig::default() };
        let at = on.autotune(false, true);
        assert_eq!(at.jit.value, JitMode::Tracing);
        assert_eq!(at.jit.origin, Origin::Explicit);
        assert!(at.ini_lines().contains(&("opcache.jit".to_string(), "tracing".to_string())));
        let warning = at.jit_warning().expect("explicit JIT in multi-tenant mode must warn");
        assert!(warning.contains("21710"), "got: {warning}");

        // Explicit *function* mode in multi-tenant: never builds traces, so the
        // crash hazard does not apply and the buffer-exhaustion warning is the
        // one that surfaces. This keeps that branch covered — it used to be
        // reachable only through the non-Windows half of a `cfg!(windows)`.
        let on_fn = PhpConfig { opcache_jit: Some(JitMode::Function), ..PhpConfig::default() };
        let at = on_fn.autotune(false, true);
        assert_eq!(at.jit.value, JitMode::Function);
        let warning = at.jit_warning().expect("explicit JIT in multi-tenant mode must warn");
        assert!(warning.contains("reclaim"), "got: {warning}");

        // Explicit function mode in worker mode: applied, no warning.
        let func = PhpConfig {
            opcache_jit: Some(JitMode::Function),
            mode: PhpMode::Worker,
            ..PhpConfig::default()
        };
        let at = func.autotune(false, false);
        assert_eq!(at.jit.value, JitMode::Function);
        assert!(at.jit_warning().is_none());
        assert!(at.ini_lines().contains(&("opcache.jit".to_string(), "function".to_string())));
    }

    #[test]
    fn test_jit_explicit_in_dev_mode_forces_a_buffer() {
        // Dev derives no jit_buffer_size and the bottom tier is 0 (PHP <=8.3's
        // stock default) — an explicit "tracing" must still get a buffer or it
        // silently does nothing on 8.3.
        let cfg = PhpConfig { opcache_jit: Some(JitMode::Tracing), ..PhpConfig::default() };
        let at = cfg.autotune(true, false);
        assert_eq!(at.jit.value, JitMode::Tracing);
        assert_eq!(at.jit_buffer_size.origin, Origin::Derived);
        assert!(at.jit_buffer_size.value >= 32);
        let lines = at.ini_lines();
        assert!(lines.contains(&("opcache.jit".to_string(), "tracing".to_string())));
        assert!(
            lines.iter().any(|(k, _)| k == "opcache.jit_buffer_size"),
            "explicit JIT in dev must emit a jit_buffer_size, got: {lines:?}"
        );
    }

    #[test]
    fn test_jit_warns_on_explicitly_zero_buffer() {
        let cfg = PhpConfig {
            opcache_jit: Some(JitMode::Tracing),
            opcache_jit_buffer_size: Some(0),
            ..PhpConfig::default()
        };
        let at = cfg.autotune(false, false);
        // Explicit 0 is respected (never overridden)…
        assert_eq!(at.jit_buffer_size.value, 0);
        assert_eq!(at.jit_buffer_size.origin, Origin::Explicit);
        // …but it means the JIT can never compile, which must warn.
        let warning = at.jit_warning().expect("jit on + zero buffer must warn");
        assert!(warning.contains("buffer"), "got: {warning}");
    }

    #[test]
    fn test_jit_line_states_the_why() {
        let single = PhpConfig::default().autotune(false, false);
        assert!(single.jit_line().contains("default since #365"), "{}", single.jit_line());

        let multi = PhpConfig::default().autotune(false, true);
        assert!(multi.jit_line().contains("multi-tenant default"), "{}", multi.jit_line());

        let worker =
            PhpConfig { mode: PhpMode::Worker, ..PhpConfig::default() }.autotune(false, false);
        assert!(worker.jit_line().contains("worker-mode default"), "{}", worker.jit_line());

        let dev = PhpConfig::default().autotune(true, false);
        assert!(dev.jit_line().contains("dev mode default"), "{}", dev.jit_line());

        let explicit = PhpConfig { opcache_jit: Some(JitMode::Tracing), ..PhpConfig::default() }
            .autotune(false, false);
        assert!(explicit.jit_line().contains("explicitly"), "{}", explicit.jit_line());
    }

    #[test]
    fn test_jit_summary_line_shows_mode() {
        // Single-site serve: `disable` on every platform (#365).
        let line = PhpConfig::default().autotune(false, false).summary_line();
        assert!(line.contains("(jit=disable)"), "got: {line}");
        let line = PhpConfig::default().autotune(false, true).summary_line();
        assert!(line.contains("(jit=disable)"), "got: {line}");
        // Explicit values carry the `*` pin marker like every other tunable.
        let line = PhpConfig { opcache_jit: Some(JitMode::Disable), ..PhpConfig::default() }
            .autotune(false, false)
            .summary_line();
        assert!(line.contains("(jit=disable*)"), "got: {line}");
        // Dev, knob absent: no line emitted — PHP defaults.
        let line = PhpConfig::default().autotune(true, false).summary_line();
        assert!(line.contains("(jit=off (php default))"), "got: {line}");
    }

    #[test]
    fn test_jit_loads_from_toml_and_rejects_unknown_values() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(&file, "[php]\nopcache_jit = \"tracing\"\n").unwrap();
        let config = Config::load(&file).unwrap();
        assert_eq!(config.php.opcache_jit, Some(JitMode::Tracing));

        std::fs::write(&file, "[php]\nopcache_jit = \"function\"\n").unwrap();
        assert_eq!(Config::load(&file).unwrap().php.opcache_jit, Some(JitMode::Function));

        std::fs::write(&file, "[php]\nopcache_jit = \"disable\"\n").unwrap();
        assert_eq!(Config::load(&file).unwrap().php.opcache_jit, Some(JitMode::Disable));

        // PHP's raw CRTO syntax (and typos) are a hard config error, not a
        // silent fallback.
        std::fs::write(&file, "[php]\nopcache_jit = \"1254\"\n").unwrap();
        assert!(Config::load(&file).is_err(), "unknown opcache_jit value must be rejected");
    }

    #[test]
    fn test_jit_env_override() {
        let _env = test_env::EnvVars::set("EPHPM_PHP__OPCACHE_JIT", "disable");
        let config = Config::default_config().unwrap();
        assert_eq!(config.php.opcache_jit, Some(JitMode::Disable));
    }

    #[test]
    fn test_jit_default_survives_section_absent_and_present() {
        // The `[server.security]` lesson: a section-level serde default must
        // not zero the field default. Absent `[php]` section…
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(&file, "[server]\nlisten = \"127.0.0.1:0\"\n").unwrap();
        let absent = Config::load(&file).unwrap();
        assert_eq!(absent.php.opcache_jit, None);

        // …and `[php]` present without the knob must resolve identically.
        std::fs::write(&file, "[server]\nlisten = \"127.0.0.1:0\"\n[php]\nconcurrency = 2\n")
            .unwrap();
        let present = Config::load(&file).unwrap();
        assert_eq!(present.php.opcache_jit, None);

        // Same shaped default either way, and it is no longer platform-shaped:
        // `disable` everywhere (issue #365 — the upstream tracing-JIT
        // side-trace defect reproduces on Linux too, see
        // `JitReason::TracingJitBug`). What this test pins is that the
        // section's presence cannot change it.
        let shaped = JitMode::Disable;
        assert_eq!(absent.php.autotune(false, false).jit.value, shaped);
        assert_eq!(present.php.autotune(false, false).jit.value, shaped);
    }

    // ── Worker mode config ──────────────────────────────────────────────

    #[test]
    fn test_php_mode_defaults_to_per_request() {
        let cfg = PhpConfig::default();
        assert_eq!(cfg.mode, PhpMode::PerRequest);
        assert!(!cfg.is_worker_mode());
        assert_eq!(cfg.concurrency, 0);
        assert_eq!(cfg.queue_depth, 0);
        assert_eq!(cfg.worker.max_requests, 10_000);
        assert_eq!(cfg.worker.boot_timeout, 30);
        assert!(!cfg.worker.populate_superglobals);
        assert_eq!(cfg.worker.stream_threshold, 1024 * 1024);
        assert!(cfg.worker.script.is_none());
    }

    #[test]
    fn test_effective_concurrency_derives_and_clamps() {
        // Explicit value passes through.
        let mut cfg = PhpConfig { concurrency: 7, ..PhpConfig::default() };
        assert_eq!(cfg.effective_concurrency(), 7);
        assert!(matches!(cfg.effective_concurrency_with_source().1, ConcurrencySource::Explicit));
        // Derived value is clamped [2, 32] on every path (#461: never 1).
        cfg.concurrency = 0;
        let derived = cfg.effective_concurrency();
        assert!((2..=32).contains(&derived), "derived concurrency out of range: {derived}");
    }

    /// The pure derivation, with injected inputs — exercisable on every
    /// platform, including the Linux-only cgroup path (#461).
    #[test]
    fn test_derive_concurrency_clamps_both_paths() {
        // Explicit wins as-is, even 1 (the operator's assertion) and even
        // above the derived ceiling.
        assert!(matches!(derive_concurrency(1, Some(8.0), 64), (1, ConcurrencySource::Explicit)));
        assert!(matches!(derive_concurrency(48, None, 4), (48, ConcurrencySource::Explicit)));

        // Cgroup quotas at or below 1.0 CPU used to derive 1 — the value that
        // deadlocks a loopback subrequest (#461). They must clamp up to 2,
        // and the source must expose the pre-clamp value for the INFO log.
        for quota in [0.25, 0.5, 1.0] {
            let (n, source) = derive_concurrency(0, Some(quota), 64);
            assert_eq!(n, 2, "quota {quota} must clamp up to 2, got {n}");
            match source {
                ConcurrencySource::CgroupQuota { quota_cpus, unclamped } => {
                    assert!((quota_cpus - quota).abs() < 1e-9);
                    assert_eq!(unclamped, 1, "pre-clamp ceil of {quota} is 1");
                }
                other => panic!("expected CgroupQuota source, got {other:?}"),
            }
        }

        // A fractional quota above 1 ceils, unclamped: 1.5 -> 2, 2.5 -> 3.
        let (n, source) = derive_concurrency(0, Some(1.5), 64);
        assert_eq!(n, 2);
        assert!(
            matches!(source, ConcurrencySource::CgroupQuota { unclamped: 2, .. }),
            "ceil(1.5) needs no clamp"
        );
        assert_eq!(derive_concurrency(0, Some(2.5), 64).0, 3);

        // The upper bound holds on the quota path too.
        assert_eq!(derive_concurrency(0, Some(64.0), 128).0, 32);

        // Host-parallelism path: clamped [2, 32] at both ends.
        assert!(matches!(
            derive_concurrency(0, None, 1),
            (2, ConcurrencySource::HostParallelism { cpus: 1 })
        ));
        assert_eq!(derive_concurrency(0, None, 8).0, 8);
        assert_eq!(derive_concurrency(0, None, 128).0, 32);
    }

    #[test]
    fn test_parse_cgroup_v2_cpu_max() {
        // 25% of one core: 0.25 CPU units, ceil() -> 1 worker.
        assert!((parse_cgroup_v2_cpu_max("25000 100000").unwrap() - 0.25).abs() < 1e-9);
        // Exactly one core.
        assert!((parse_cgroup_v2_cpu_max("100000 100000").unwrap() - 1.0).abs() < 1e-9);
        // 2.5 cores.
        assert!((parse_cgroup_v2_cpu_max("250000 100000").unwrap() - 2.5).abs() < 1e-9);
        // Unlimited.
        assert_eq!(parse_cgroup_v2_cpu_max("max 100000"), None);
        assert_eq!(parse_cgroup_v2_cpu_max("MAX 100000"), None);
        // Trailing newline (real cgroupfs writes always include one).
        assert!((parse_cgroup_v2_cpu_max("25000 100000\n").unwrap() - 0.25).abs() < 1e-9);
        // Malformed / degenerate.
        assert_eq!(parse_cgroup_v2_cpu_max(""), None);
        assert_eq!(parse_cgroup_v2_cpu_max("only-one-word"), None);
        assert_eq!(parse_cgroup_v2_cpu_max("abc def"), None);
        assert_eq!(parse_cgroup_v2_cpu_max("100000 0"), None);
    }

    #[test]
    fn test_parse_cgroup_v1_cpu() {
        assert!((parse_cgroup_v1_cpu("25000", "100000").unwrap() - 0.25).abs() < 1e-9);
        assert!((parse_cgroup_v1_cpu("100000\n", "100000\n").unwrap() - 1.0).abs() < 1e-9);
        // -1 = unlimited (v1 sentinel).
        assert_eq!(parse_cgroup_v1_cpu("-1", "100000"), None);
        // Period 0 -> would divide by zero.
        assert_eq!(parse_cgroup_v1_cpu("100000", "0"), None);
        assert_eq!(parse_cgroup_v1_cpu("junk", "100000"), None);
    }

    /// `is_customized` is what keeps a configured-but-inert `[php.worker]`
    /// from being a silent no-op in per-request mode: it must be false for
    /// the pristine default and true the moment any knob moves.
    #[test]
    fn test_worker_config_is_customized() {
        assert!(!WorkerConfig::default().is_customized());
        assert!(
            WorkerConfig { script: Some(PathBuf::from("w.php")), ..WorkerConfig::default() }
                .is_customized()
        );
        assert!(WorkerConfig { max_requests: 1, ..WorkerConfig::default() }.is_customized());
        assert!(WorkerConfig { boot_timeout: 5, ..WorkerConfig::default() }.is_customized());
        assert!(
            WorkerConfig { populate_superglobals: true, ..WorkerConfig::default() }.is_customized()
        );
        assert!(WorkerConfig { stream_threshold: 1, ..WorkerConfig::default() }.is_customized());
        assert!(WorkerConfig { debug_workers: 0, ..WorkerConfig::default() }.is_customized());
        assert!(WorkerConfig { debug_workers: 4, ..WorkerConfig::default() }.is_customized());
    }

    #[test]
    fn test_effective_queue_depth() {
        let mut cfg = PhpConfig { concurrency: 4, queue_depth: 0, ..PhpConfig::default() };
        assert_eq!(cfg.effective_queue_depth(), 4);
        cfg.queue_depth = 16;
        assert_eq!(cfg.effective_queue_depth(), 16);
    }

    #[test]
    fn test_worker_fields_parse_from_toml() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r#"
[php]
mode = "worker"
concurrency = 8
queue_depth = 12

[php.worker]
script = "worker.php"
max_requests = 1000
boot_timeout = 45
populate_superglobals = true
stream_threshold = 262144
debug_workers = 3
"#,
        )
        .unwrap();

        let config = Config::load(&file).unwrap();
        assert!(config.php.is_worker_mode());
        assert_eq!(config.php.concurrency, 8);
        assert_eq!(config.php.queue_depth, 12);
        assert_eq!(config.php.worker.script, Some(PathBuf::from("worker.php")));
        assert_eq!(config.php.worker.max_requests, 1000);
        assert_eq!(config.php.worker.boot_timeout, 45);
        assert!(config.php.worker.populate_superglobals);
        assert_eq!(config.php.worker.stream_threshold, 262_144);
        assert_eq!(config.php.worker.debug_workers, 3);
    }

    #[test]
    fn server_io_threads_defaults_to_zero_and_parses() {
        // 0 = keep tokio's own default; absent section and absent key agree.
        assert_eq!(Config::default().server.io_threads, 0);
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(&file, "[server]\nlisten = \"127.0.0.1:8080\"\n").unwrap();
        assert_eq!(Config::load(&file).unwrap().server.io_threads, 0);
        std::fs::write(&file, "[server]\nio_threads = 6\n").unwrap();
        assert_eq!(Config::load(&file).unwrap().server.io_threads, 6);
    }

    #[test]
    fn worker_debug_workers_defaults_to_one() {
        assert_eq!(Config::default().php.worker.debug_workers, 1);
    }

    #[test]
    fn test_validate_per_request_mode_always_ok() {
        let cfg = Config::default();
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_validate_worker_mode_missing_script_errors() {
        let mut cfg = Config::default();
        cfg.php.mode = PhpMode::Worker;
        cfg.php.worker.script = None;
        let err = cfg.validate().unwrap_err();
        assert!(matches!(err, ConfigError::Validation(_)));
        assert!(format!("{err}").contains("[php.worker] script"));
    }

    #[test]
    fn test_validate_worker_mode_nonexistent_script_errors() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.server.document_root = dir.path().to_path_buf();
        cfg.php.mode = PhpMode::Worker;
        cfg.php.worker.script = Some(PathBuf::from("does-not-exist.php"));
        let err = cfg.validate().unwrap_err();
        assert!(matches!(err, ConfigError::Validation(_)));
    }

    #[test]
    fn test_validate_worker_mode_valid_script_ok() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("worker.php");
        std::fs::write(&script, "<?php // loop").unwrap();

        let mut cfg = Config::default();
        cfg.server.document_root = dir.path().to_path_buf();
        cfg.php.mode = PhpMode::Worker;
        cfg.php.worker.script = Some(PathBuf::from("worker.php"));

        cfg.validate().expect("valid worker config");
        let resolved = cfg.resolve_worker_script().unwrap();
        assert!(resolved.is_file());
        assert!(resolved.ends_with("worker.php"));
    }

    #[test]
    fn test_validate_worker_mode_script_outside_docroot_errors() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let script = outside.path().join("worker.php");
        std::fs::write(&script, "<?php // loop").unwrap();

        let mut cfg = Config::default();
        cfg.server.document_root = root.path().to_path_buf();
        cfg.php.mode = PhpMode::Worker;
        // Absolute path pointing outside document_root.
        cfg.php.worker.script = Some(script.clone());
        let err = cfg.validate().unwrap_err();
        assert!(matches!(err, ConfigError::Validation(_)));
        assert!(format!("{err}").contains("outside document_root"));
    }

    #[test]
    fn test_validate_worker_mode_sites_dir_conflict_errors() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("worker.php");
        std::fs::write(&script, "<?php // loop").unwrap();

        let mut cfg = Config::default();
        cfg.server.document_root = dir.path().to_path_buf();
        cfg.server.sites_dir = Some(PathBuf::from("/var/www/sites"));
        cfg.php.mode = PhpMode::Worker;
        cfg.php.worker.script = Some(PathBuf::from("worker.php"));
        let err = cfg.validate().unwrap_err();
        assert!(matches!(err, ConfigError::Validation(_)));
        assert!(format!("{err}").contains("sites_dir"));
    }

    // ── KV RESP listener fail-closed (multi-tenant needs [kv] secret) ──
    //
    // Trigger: sites_dir set (multi-tenant) AND [kv.redis_compat] enabled
    // AND no usable [kv] secret. Only that exact combination must refuse to
    // start — every other combination keeps working.

    /// Build a `Config` for the KV fail-closed matrix.
    fn kv_matrix_config(multi_tenant: bool, resp_enabled: bool, secret: Option<&str>) -> Config {
        let mut cfg = Config::default();
        if multi_tenant {
            cfg.server.sites_dir = Some(PathBuf::from("/var/www/sites"));
        }
        cfg.kv.redis_compat.enabled = resp_enabled;
        cfg.kv.secret = secret.map(str::to_string);
        cfg
    }

    #[test]
    fn kv_multi_tenant_resp_without_secret_fails_closed() {
        // The vuln: multi-tenant + RESP listener + no secret would serve a
        // shared global store to all tenants. Must refuse to start.
        let cfg = kv_matrix_config(true, true, None);
        let err = cfg.validate().expect_err("must fail closed");
        assert!(matches!(err, ConfigError::Validation(_)));
        let msg = err.to_string();
        assert!(msg.contains("secret"), "error should point at [kv] secret: {msg}");
        assert!(msg.contains("sites_dir"), "error should mention multi-tenant: {msg}");
    }

    #[test]
    fn kv_multi_tenant_resp_empty_secret_fails_closed() {
        // An empty / whitespace-only secret cannot derive per-site AUTH and
        // must be treated as unset (fail closed), not accepted.
        for secret in ["", "   ", "\t"] {
            let cfg = kv_matrix_config(true, true, Some(secret));
            let err = cfg.validate().expect_err("empty secret must fail closed like an unset one");
            assert!(matches!(err, ConfigError::Validation(_)));
        }
    }

    #[test]
    fn kv_multi_tenant_resp_with_secret_starts() {
        // The secure config: per-site AUTH scoping is derivable — must start.
        let cfg = kv_matrix_config(true, true, Some("s3cret-value"));
        assert!(cfg.validate().is_ok(), "multi-tenant + secret is the secure mode");
    }

    #[test]
    fn kv_single_tenant_resp_without_secret_starts() {
        // Single-site: the shared store IS the correct behavior. Unaffected.
        let cfg = kv_matrix_config(false, true, None);
        assert!(cfg.validate().is_ok(), "single-tenant RESP must keep working");
    }

    #[test]
    fn kv_multi_tenant_resp_disabled_without_secret_starts() {
        // Multi-tenant but the RESP listener is off — no exposure, no secret
        // needed (PHP uses the per-vhost ephpm_kv_* functions).
        let cfg = kv_matrix_config(true, false, None);
        assert!(cfg.validate().is_ok(), "no RESP listener means no shared-store exposure");
    }

    #[test]
    fn kv_fail_closed_survives_absent_kv_section() {
        // Section-absent guard (the [server.security] serde-default lesson):
        // sites_dir + [kv.redis_compat] enabled with NO [kv] secret key and no
        // explicit secret must still fail closed — the serde default (None)
        // must not mask the exposure.
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r#"
[server]
sites_dir = "/var/www/sites"

[kv.redis_compat]
enabled = true
"#,
        )
        .unwrap();
        let cfg = Config::load(&file).unwrap();
        assert!(cfg.kv.secret.is_none(), "no secret key present");
        let err = cfg.validate().expect_err("absent [kv] secret must still fail closed");
        assert!(matches!(err, ConfigError::Validation(_)));
    }

    #[test]
    fn kv_fail_closed_secret_present_in_toml_starts() {
        // Section-present counterpart: same multi-tenant + RESP config but with
        // the secret set in TOML must validate.
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r#"
[server]
sites_dir = "/var/www/sites"

[kv]
secret = "openssl-rand-base64-32-here"

[kv.redis_compat]
enabled = true
"#,
        )
        .unwrap();
        let cfg = Config::load(&file).unwrap();
        assert!(cfg.kv.secret_is_set());
        cfg.validate().expect("multi-tenant + RESP + secret is the secure config");
    }

    #[test]
    fn kv_single_site_resp_secret_without_password_fails_closed() {
        // Regression: single-site + RESP + secret + no password used to
        // demand AUTH and accept any password. Must refuse to start — for a
        // blank secret too (the operator asked for protection) and for an
        // empty password (it protects nothing).
        for secret in ["s3cret-value", ""] {
            for password in [None, Some("")] {
                let mut cfg = kv_matrix_config(false, true, Some(secret));
                cfg.kv.redis_compat.password = password.map(str::to_string);
                let err = cfg.validate().expect_err("must fail closed");
                assert!(matches!(err, ConfigError::Validation(_)));
                let msg = err.to_string();
                assert!(msg.contains("[kv.redis_compat] password"), "should name the fix: {msg}");
            }
        }
    }

    // ── [php] environment scrub (finding F1) ──────────────────────────────

    #[test]
    fn env_allowlist_default_is_the_four_safe_families() {
        let php = PhpConfig::default();
        assert!(php.scrub_environment, "scrub must default on");
        assert_eq!(php.env_allowlist, ["PATH", "TZ", "LANG", "LC_*"]);
    }

    #[test]
    fn env_allowlist_matches_exact_and_prefix() {
        let allow = vec!["PATH".to_string(), "LC_*".to_string()];
        assert!(env_allowlist_matches(&allow, "PATH"));
        assert!(env_allowlist_matches(&allow, "LC_ALL"));
        assert!(env_allowlist_matches(&allow, "LC_TIME"));
        assert!(!env_allowlist_matches(&allow, "PATHOLOGICAL"), "exact match, not prefix");
        assert!(!env_allowlist_matches(&allow, "LC"), "prefix needs the LC_ stem");
        assert!(!env_allowlist_matches(&allow, "EPHPM_KV__SECRET"));
        // A bare `*` keeps everything (the allowlist spelling of "no scrub").
        assert!(env_allowlist_matches(&["*".to_string()], "ANYTHING"));
        // An empty entry never matches.
        assert!(!env_allowlist_matches(&[String::new()], ""));
    }

    #[test]
    fn env_scrub_reserved_keeps_operational_not_secrets() {
        assert!(env_scrub_reserved("EPHPM_MIDDLEWARE_DIR"));
        assert!(env_scrub_reserved("EPHPM_DISPATCH_SPIN_US"));
        assert!(env_scrub_reserved("OTEL_EXPORTER_OTLP_ENDPOINT"), "OTEL_ prefix kept");
        assert!(!env_scrub_reserved("EPHPM_KV__SECRET"), "config secrets are never reserved");
        assert!(!env_scrub_reserved("AWS_ACCESS_KEY_ID"), "cloud creds are cached, not reserved");
    }

    #[test]
    fn env_scrub_reserved_keeps_worker_bootstrap_vars() {
        // The org's PHP worker packages read these with getenv() after the
        // scrub; dropping them would silently break worker mode (fold-in b).
        assert!(env_scrub_reserved("EPHPM_APP_BASE"), "octane-driver app base kept");
        assert!(env_scrub_reserved("EPHPM_WORKER_BOOTSTRAP"), "psr15-worker bootstrap kept");
        assert!(env_scrub_reserved("EPHPM_WP_PATH"), "wordpress-worker path kept");
        // The wordpress-sample seed token is a token, not a worker path, so it
        // is not auto-kept — an operator names it in [php] env_allowlist.
        assert!(!env_scrub_reserved("EPHPM_SEED_TOKEN"), "token is not auto-reserved");
    }

    #[test]
    fn env_scrub_reserved_keeps_the_temp_dir_vars() {
        // std::env::temp_dir() runs after the scrub (vhost state root,
        // snapshot/backup staging); losing its variable relocates those files.
        #[cfg(not(windows))]
        assert!(env_scrub_reserved("TMPDIR"), "TMPDIR drives temp_dir() on unix");
        #[cfg(windows)]
        {
            assert!(env_scrub_reserved("TEMP"), "TEMP drives temp_dir() on Windows");
            assert!(env_scrub_reserved("TMP"), "TMP is the Windows temp fallback");
        }
    }

    /// The Windows keep-set covers the variables that core Windows behaviour
    /// (Winsock/DNS, the temp dir, the snapshot identity) reads directly. These
    /// assertions run on Linux too — the constant is platform-gated, so the set
    /// under test is whichever one this target compiled.
    #[cfg(windows)]
    #[test]
    fn env_scrub_reserved_keeps_core_windows_vars() {
        for v in ["SystemRoot", "windir", "COMSPEC", "PATHEXT", "COMPUTERNAME"] {
            assert!(env_scrub_reserved(v), "{v} must survive the scrub on Windows");
        }
    }

    /// Windows environment names are case-insensitive, so the keep-set and the
    /// allowlist must match regardless of spelling or a reader scrubs a variable
    /// the OS needs. (On Linux the comparison stays exact — this test only
    /// asserts the Windows rule where it applies.)
    #[cfg(windows)]
    #[test]
    fn env_matching_is_case_insensitive_on_windows() {
        assert!(env_scrub_reserved("systemroot"), "reserved keep-set is case-insensitive");
        assert!(env_scrub_reserved("SYSTEMROOT"));
        let allow = vec!["Path".to_string(), "lc_*".to_string()];
        assert!(env_allowlist_matches(&allow, "PATH"), "allowlist exact is case-insensitive");
        assert!(env_allowlist_matches(&allow, "LC_ALL"), "allowlist glob is case-insensitive");
    }

    /// On Linux the comparison must stay case-sensitive — `path` is not `PATH`.
    #[cfg(not(windows))]
    #[test]
    fn env_matching_is_case_sensitive_on_linux() {
        assert!(!env_scrub_reserved("rust_log"), "lower-cased reserved name must not match");
        let allow = vec!["PATH".to_string()];
        assert!(!env_allowlist_matches(&allow, "path"), "allowlist is case-sensitive on linux");
    }

    #[test]
    fn multi_tenant_scrub_disabled_fails_closed() {
        // Multi-tenant may not disable the scrub: it would expose every secret
        // in the environment to every tenant (F1).
        let mut cfg = kv_matrix_config(true, true, Some("s3cret-value"));
        cfg.php.scrub_environment = false;
        let err = cfg.validate().expect_err("multi-tenant + scrub off must fail closed");
        assert!(matches!(err, ConfigError::Validation(_)));
        let msg = err.to_string();
        assert!(msg.contains("scrub_environment"), "error should name the knob: {msg}");
        assert!(msg.contains("sites_dir"), "error should mention multi-tenant: {msg}");
        assert!(msg.contains("F1"), "error should cite the finding: {msg}");
    }

    #[test]
    fn multi_tenant_scrub_enabled_starts() {
        // The default (scrub on) is the secure multi-tenant config.
        let cfg = kv_matrix_config(true, true, Some("s3cret-value"));
        assert!(cfg.php.scrub_environment, "scrub defaults on");
        assert!(cfg.validate().is_ok(), "multi-tenant + scrub on is the secure mode");
    }

    #[test]
    fn single_site_scrub_disabled_is_allowed() {
        // Single-site (no sites_dir) may opt out — there is no cross-tenant
        // exposure, and an app may read its own secrets from getenv().
        let mut cfg = Config::default();
        cfg.php.scrub_environment = false;
        assert!(cfg.validate().is_ok(), "single-site opt-out is permitted");
    }

    #[test]
    fn kv_single_site_resp_secret_with_password_starts() {
        let mut cfg = kv_matrix_config(false, true, Some("s3cret-value"));
        cfg.kv.redis_compat.password = Some("pw".to_string());
        assert!(cfg.validate().is_ok(), "a configured password protects the listener");
    }

    #[test]
    fn kv_single_site_secret_with_resp_disabled_starts() {
        // No listener, nothing to protect.
        let cfg = kv_matrix_config(false, false, Some("s3cret-value"));
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn kv_secret_is_set_treats_blank_as_unset() {
        let mut kv = KvConfig::default();
        assert!(!kv.secret_is_set(), "None is unset");
        kv.secret = Some(String::new());
        assert!(!kv.secret_is_set(), "empty string is unset");
        kv.secret = Some("   ".to_string());
        assert!(!kv.secret_is_set(), "whitespace is unset");
        kv.secret = Some("real".to_string());
        assert!(kv.secret_is_set(), "non-blank is set");
    }

    // ── [db.analysis] metric_label_series_max ─────────────────────────
    //
    // Wired into StatsConfig::metric_label_series_max at
    // ephpm-server/src/lib.rs so a change to the config actually bounds
    // Prometheus digest-label cardinality. Both the default and an
    // explicit override must parse; 0 = unlimited.

    #[test]
    fn test_db_analysis_metric_label_series_max_default() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        // No [db.analysis] block at all — the default must land at 1000.
        std::fs::write(&file, "").unwrap();
        let config = Config::load(&file).unwrap();
        assert_eq!(config.db.analysis.metric_label_series_max, 1000);
    }

    #[test]
    fn test_db_analysis_metric_label_series_max_override_from_toml() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r"
[db.analysis]
metric_label_series_max = 250
",
        )
        .unwrap();
        let config = Config::load(&file).unwrap();
        assert_eq!(config.db.analysis.metric_label_series_max, 250);
    }

    #[test]
    fn test_db_analysis_metric_label_series_max_zero_parses() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r"
[db.analysis]
metric_label_series_max = 0
",
        )
        .unwrap();
        let config = Config::load(&file).unwrap();
        // 0 parses as 0. It is NOT an "unlimited" sentinel: the query-stats
        // crate admits a digest label while `len() < max`, so 0 admits none
        // and folds every digest into `digest="__other__"`.
        assert_eq!(config.db.analysis.metric_label_series_max, 0);
    }

    #[test]
    fn test_db_analysis_metric_label_series_max_env_var_override() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(&file, "").unwrap();

        let _env = EnvVars::set("EPHPM_DB__ANALYSIS__METRIC_LABEL_SERIES_MAX", "5000");
        let config = Config::load(&file).unwrap();
        assert_eq!(config.db.analysis.metric_label_series_max, 5000);
    }

    #[test]
    fn test_db_analysis_log_failed_sql_defaults_off() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        // No [db.analysis] block at all — the knob must default to false so a
        // fresh deployment never logs raw (possibly tenant) SQL by accident.
        std::fs::write(&file, "").unwrap();
        let config = Config::load(&file).unwrap();
        assert!(!config.db.analysis.log_failed_sql, "log_failed_sql must default to false");
        // And the struct default agrees with the serde default.
        assert!(!DbAnalysisConfig::default().log_failed_sql);
    }

    #[test]
    fn test_db_analysis_log_failed_sql_override_from_toml() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            r"
[db.analysis]
log_failed_sql = true
",
        )
        .unwrap();
        let config = Config::load(&file).unwrap();
        assert!(config.db.analysis.log_failed_sql);
    }

    // ── [server.tenant_network] eBPF per-vhost network policy ──────────

    #[test]
    fn test_tenant_network_defaults() {
        let config = Config::default_config().unwrap();
        let tn = &config.server.tenant_network;
        assert!(!tn.ebpf_policy, "eBPF policy must be OFF by default (zero cost)");
        assert_eq!(tn.sidecar_port_range, "20000-32767");
        assert_eq!(tn.max_sidecar_ports_per_vhost, 8);
        assert_eq!(tn.parse_range().unwrap(), (20000, 32767));
        // Default sidecar range sits BELOW the default kernel ephemeral floor
        // (32768) — the non-overlap invariant serve() enforces against /proc.
        assert!(tn.parse_range().unwrap().1 < 32768);
    }

    #[test]
    fn test_tenant_network_parse_range() {
        let mk = |s: &str| TenantNetworkConfig {
            sidecar_port_range: s.to_string(),
            ..Default::default()
        };
        assert_eq!(mk("20000-32767").parse_range().unwrap(), (20000, 32767));
        assert_eq!(mk(" 1000 - 2000 ").parse_range().unwrap(), (1000, 2000));
        assert!(mk("20000").parse_range().is_err(), "missing dash");
        assert!(mk("0-100").parse_range().is_err(), "low port 0 is invalid");
        assert!(mk("3000-2000").parse_range().is_err(), "low > high");
        assert!(mk("abc-2000").parse_range().is_err(), "non-numeric low");
        assert!(mk("1000-zzz").parse_range().is_err(), "non-numeric high");
        assert!(mk("1000-99999").parse_range().is_err(), "high exceeds u16::MAX");
    }

    // On a non-Linux host the platform gate fires first and unconditionally,
    // so ebpf_policy = true is always a hard error here (never a silent no-op).
    #[cfg(not(target_os = "linux"))]
    #[test]
    fn test_ebpf_policy_rejected_off_linux() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            "[server]\nsites_dir = \"/var/www/sites\"\n\n[server.tenant_network]\nebpf_policy = true\n",
        )
        .unwrap();
        let err = Config::load(&file).unwrap().validate().expect_err("ebpf is Linux-only");
        assert!(matches!(err, ConfigError::Validation(m) if m.contains("Linux-only")));
    }

    // On Linux the platform gate passes, so the fail-closed misconfiguration
    // checks become reachable.
    #[cfg(target_os = "linux")]
    #[test]
    fn test_ebpf_policy_requires_sites_dir() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            "[server]\nlisten = \"0.0.0.0:8080\"\n\n[server.tenant_network]\nebpf_policy = true\n",
        )
        .unwrap();
        let err = Config::load(&file).unwrap().validate().expect_err("ebpf needs sites_dir");
        assert!(matches!(err, ConfigError::Validation(m) if m.contains("sites_dir")));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_ebpf_policy_rejects_worker_mode() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            "[server]\nsites_dir = \"/var/www/sites\"\n\n[php]\nmode = \"worker\"\n\n[server.tenant_network]\nebpf_policy = true\n",
        )
        .unwrap();
        let err =
            Config::load(&file).unwrap().validate().expect_err("worker unsupported in v0.8.1");
        assert!(matches!(err, ConfigError::Validation(m) if m.contains("worker")));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_ebpf_policy_rejects_bad_range() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(
            &file,
            "[server]\nsites_dir = \"/var/www/sites\"\n\n[server.tenant_network]\nebpf_policy = true\nsidecar_port_range = \"nope\"\n",
        )
        .unwrap();
        let err = Config::load(&file).unwrap().validate().expect_err("malformed range");
        assert!(matches!(err, ConfigError::Validation(m) if m.contains("sidecar_port_range")));
    }

    // ── [server.tenant_network] unix_socket_policy (AF_UNIX fence, F2) ──

    fn validate_unix_toml(toml: &str) -> Result<(), ConfigError> {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ephpm.toml");
        std::fs::write(&file, toml).unwrap();
        Config::load(&file).unwrap().validate()
    }

    #[test]
    fn test_unix_socket_policy_defaults_to_secure_auto_with_empty_allowlist() {
        // Secure by default: the policy is `"auto"` (not `"off"`) and the empty
        // allowlist means deny-all once the fence is active.
        let config = Config::default_config().unwrap();
        let tn = &config.server.tenant_network;
        assert_eq!(tn.unix_socket_policy, "auto", "default must be the secure `auto`, not `off`");
        assert_eq!(tn.parse_unix_socket_policy().unwrap(), UnixSocketPolicy::Auto);
        assert!(tn.unix_socket_allow.is_empty(), "default allowlist is empty = deny all");
    }

    #[test]
    fn test_unix_socket_policy_auto_resolution() {
        use UnixSocketPolicy::{Auto, Off, Required, Warn};
        // `auto` fences (best-effort) where the fence can run, and is inert
        // (off) on single-tenant / dev / non-Linux / worker nodes — so the
        // secure default never breaks them.
        assert_eq!(Auto.resolve(true), Warn, "auto on a fenceable node loads the deny-all fence");
        assert_eq!(Auto.resolve(false), Off, "auto is inert where the fence cannot run");
        // Explicit values pass through unchanged regardless of context.
        for p in [Off, Required, Warn] {
            assert_eq!(p.resolve(true), p);
            assert_eq!(p.resolve(false), p);
        }
        assert!(!Off.is_enabled());
        assert!(Required.is_enabled() && Warn.is_enabled());
    }

    #[test]
    fn test_unix_socket_policy_rejects_unknown_mode() {
        let err = validate_unix_toml(
            "[server]\nsites_dir = \"/var/www/sites\"\n\n[server.tenant_network]\nunix_socket_policy = \"on\"\n",
        )
        .expect_err("typo'd mode must not fall through to a silent posture");
        assert!(matches!(err, ConfigError::Validation(m) if m.contains("unix_socket_policy")));
    }

    #[test]
    fn test_unix_socket_allow_with_explicit_off_is_an_error() {
        // An allowlist alongside an EXPLICIT `off` is a contradiction (the
        // allowlist would never be enforced) — still a hard error.
        let err = validate_unix_toml(
            "[server]\nsites_dir = \"/var/www/sites\"\n\n[server.tenant_network]\nunix_socket_policy = \"off\"\n\n[server.tenant_network.unix_socket_allow]\n\"a.test\" = [\"/run/a.sock\"]\n",
        )
        .expect_err("allowlist with the fence explicitly off is a silent no-op");
        assert!(matches!(err, ConfigError::Validation(m) if m.contains("unix_socket_allow")));
    }

    #[test]
    fn test_unix_socket_allow_under_default_auto_is_accepted() {
        // Under the secure default (`auto`, policy unset) an allowlist is NOT a
        // contradiction — auto enables the fence where applicable — so it must
        // validate rather than error as an explicit `off` does.
        validate_unix_toml(
            "[server]\nsites_dir = \"/var/www/sites\"\n\n[server.tenant_network.unix_socket_allow]\n\"a.test\" = [\"/run/a.sock\"]\n",
        )
        .expect("allowlist under the default auto policy is valid");
    }

    #[test]
    fn test_unix_socket_policy_auto_is_valid_on_single_site() {
        // The secure default must never break a single-tenant node: `auto`
        // (policy unset) validates with no `sites_dir`, where it resolves to
        // off. An explicit `required` here is still a hard error (below).
        validate_unix_toml("[server]\nlisten = \"127.0.0.1:8080\"\n")
            .expect("default auto policy must validate on a single-site node");
    }

    #[test]
    fn test_unix_socket_policy_auto_validates_everywhere() {
        // `auto` is tolerant: it validates with `sites_dir` on every platform
        // (self-disabling off Linux at resolve time), where an explicit
        // `required`/`warn` would hard-error. Pins that the secure default
        // never turns an inapplicable deployment into a startup failure.
        validate_unix_toml(
            "[server]\nsites_dir = \"/var/www/sites\"\n\n[server.tenant_network]\nunix_socket_policy = \"auto\"\n",
        )
        .expect("explicit auto must validate on any platform");
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn test_unix_socket_policy_rejected_off_linux() {
        let err = validate_unix_toml(
            "[server]\nsites_dir = \"/var/www/sites\"\n\n[server.tenant_network]\nunix_socket_policy = \"required\"\n",
        )
        .expect_err("fence is Linux-only");
        assert!(matches!(err, ConfigError::Validation(m) if m.contains("Linux-only")));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_unix_socket_policy_requires_sites_dir() {
        let err = validate_unix_toml(
            "[server]\nlisten = \"0.0.0.0:8080\"\n\n[server.tenant_network]\nunix_socket_policy = \"required\"\n",
        )
        .expect_err("fence needs tenants");
        assert!(matches!(err, ConfigError::Validation(m) if m.contains("sites_dir")));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_unix_socket_policy_accepts_valid_allowlist() {
        validate_unix_toml(
            "[server]\nsites_dir = \"/var/www/sites\"\n\n[server.tenant_network]\nunix_socket_policy = \"warn\"\n\n[server.tenant_network.unix_socket_allow]\n\"a.test\" = [\"/run/a/app.sock\", \"@a-bus\"]\n\"b.test\" = []\n",
        )
        .expect("valid config");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_unix_socket_allow_rejects_relative_path() {
        let err = validate_unix_toml(
            "[server]\nsites_dir = \"/var/www/sites\"\n\n[server.tenant_network]\nunix_socket_policy = \"required\"\n\n[server.tenant_network.unix_socket_allow]\n\"a.test\" = [\"run/a.sock\"]\n",
        )
        .expect_err("relative path");
        assert!(matches!(err, ConfigError::Validation(m) if m.contains("absolute path")));
    }

    #[test]
    fn test_unix_socket_target_parse_and_key_encoding() {
        // Pathname: bytes verbatim, no NUL, len = strlen.
        let t = UnixSocketTarget::parse("/run/a.sock").unwrap();
        assert_eq!(t, UnixSocketTarget::Pathname("/run/a.sock".into()));
        let (path, len) = t.sun_path();
        assert_eq!(len, 11);
        assert_eq!(&path[..11], b"/run/a.sock");
        assert!(path[11..].iter().all(|&b| b == 0));

        // Abstract: leading NUL, then the name; len counts the NUL.
        let t = UnixSocketTarget::parse("@bus").unwrap();
        assert_eq!(t, UnixSocketTarget::Abstract("bus".into()));
        let (path, len) = t.sun_path();
        assert_eq!(len, 4);
        assert_eq!(&path[..4], b"\0bus");

        // Limits mirror the kernel's: 108 bytes of sun_path, the abstract
        // name's leading NUL counts.
        assert!(UnixSocketTarget::parse(&format!("/{}", "x".repeat(107))).is_ok());
        assert!(UnixSocketTarget::parse(&format!("/{}", "x".repeat(108))).is_err());
        assert!(UnixSocketTarget::parse(&format!("@{}", "x".repeat(107))).is_ok());
        assert!(UnixSocketTarget::parse(&format!("@{}", "x".repeat(108))).is_err());

        assert!(UnixSocketTarget::parse("").is_err());
        assert!(UnixSocketTarget::parse("@").is_err());
        assert!(UnixSocketTarget::parse("relative.sock").is_err());
        assert!(UnixSocketTarget::parse("/has\0nul").is_err());
    }

    // ── [server.tenant_network] tcp_egress_policy (TCP egress fence, F-SSRF-1) ──

    #[test]
    fn test_tcp_egress_policy_defaults_to_secure_auto_with_empty_allowlist() {
        // Secure by default: the policy is `"auto"` (not `"off"`) so tenant TCP
        // egress to IMDS / loopback-except-infra / RFC-1918 is denied once the
        // fence is active, and the empty allowlist grants no exceptions.
        let config = Config::default_config().unwrap();
        let tn = &config.server.tenant_network;
        assert_eq!(tn.tcp_egress_policy, "auto", "default must be the secure `auto`, not `off`");
        assert_eq!(tn.parse_tcp_egress_policy().unwrap(), TcpEgressPolicy::Auto);
        assert!(tn.tcp_egress_allow.is_empty(), "default allowlist is empty");
        assert!(tn.tcp_egress_deny_rfc1918, "RFC-1918 is denied by default (secure)");
    }

    #[test]
    fn test_tcp_egress_policy_auto_resolution() {
        use TcpEgressPolicy::{Auto, Off, Required, Warn};
        assert_eq!(Auto.resolve(true), Warn, "auto on a fenceable node loads the deny fence");
        assert_eq!(Auto.resolve(false), Off, "auto is inert where the fence cannot run");
        for p in [Off, Required, Warn] {
            assert_eq!(p.resolve(true), p);
            assert_eq!(p.resolve(false), p);
        }
        assert!(!Off.is_enabled());
        assert!(Required.is_enabled() && Warn.is_enabled());
    }

    #[test]
    fn test_tcp_egress_policy_rejects_unknown_mode() {
        let err = validate_unix_toml(
            "[server]\nsites_dir = \"/var/www/sites\"\n\n[server.tenant_network]\ntcp_egress_policy = \"on\"\n",
        )
        .expect_err("typo'd mode must not fall through to a silent posture");
        assert!(matches!(err, ConfigError::Validation(m) if m.contains("tcp_egress_policy")));
    }

    #[test]
    fn test_tcp_egress_allow_with_explicit_off_is_an_error() {
        let err = validate_unix_toml(
            "[server]\nsites_dir = \"/var/www/sites\"\n\n[server.tenant_network]\ntcp_egress_policy = \"off\"\n\n[server.tenant_network.tcp_egress_allow]\n\"a.test\" = [\"10.0.0.0/8\"]\n",
        )
        .expect_err("allowlist with the fence explicitly off is a silent no-op");
        assert!(matches!(err, ConfigError::Validation(m) if m.contains("tcp_egress_allow")));
    }

    #[test]
    fn test_tcp_egress_allow_under_default_auto_is_accepted() {
        validate_unix_toml(
            "[server]\nsites_dir = \"/var/www/sites\"\n\n[server.tenant_network.tcp_egress_allow]\n\"a.test\" = [\"10.0.0.0/8\"]\n",
        )
        .expect("allowlist under the default auto policy is valid");
    }

    #[test]
    fn test_tcp_egress_policy_auto_is_valid_on_single_site() {
        // The secure default must never break a single-tenant node.
        validate_unix_toml("[server]\nlisten = \"127.0.0.1:8080\"\n")
            .expect("default auto policy must validate on a single-site node");
    }

    #[test]
    fn test_tcp_egress_policy_auto_validates_everywhere() {
        validate_unix_toml(
            "[server]\nsites_dir = \"/var/www/sites\"\n\n[server.tenant_network]\ntcp_egress_policy = \"auto\"\n",
        )
        .expect("explicit auto must validate on any platform");
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn test_tcp_egress_policy_rejected_off_linux() {
        let err = validate_unix_toml(
            "[server]\nsites_dir = \"/var/www/sites\"\n\n[server.tenant_network]\ntcp_egress_policy = \"required\"\n",
        )
        .expect_err("fence is Linux-only");
        assert!(matches!(err, ConfigError::Validation(m) if m.contains("Linux-only")));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_tcp_egress_policy_requires_sites_dir() {
        let err = validate_unix_toml(
            "[server]\nlisten = \"0.0.0.0:8080\"\n\n[server.tenant_network]\ntcp_egress_policy = \"required\"\n",
        )
        .expect_err("fence needs tenants");
        assert!(matches!(err, ConfigError::Validation(m) if m.contains("sites_dir")));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_tcp_egress_policy_rejects_worker_mode() {
        let err = validate_unix_toml(
            "[server]\nsites_dir = \"/var/www/sites\"\n\n[php]\nmode = \"worker\"\n\n[server.tenant_network]\ntcp_egress_policy = \"required\"\n",
        )
        .expect_err("worker mode has no per-request tag");
        assert!(matches!(err, ConfigError::Validation(m) if m.contains("worker")));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_tcp_egress_policy_accepts_valid_allowlist() {
        validate_unix_toml(
            "[server]\nsites_dir = \"/var/www/sites\"\n\n[server.tenant_network]\ntcp_egress_policy = \"warn\"\n\n[server.tenant_network.tcp_egress_allow]\n\"a.test\" = [\"10.0.0.0/8\", \"192.168.1.5:6379\", \"172.16.3.4\"]\n\"b.test\" = []\n",
        )
        .expect("valid config");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_tcp_egress_allow_rejects_ipv6_and_bad_cidr() {
        let err = validate_unix_toml(
            "[server]\nsites_dir = \"/var/www/sites\"\n\n[server.tenant_network]\ntcp_egress_policy = \"required\"\n\n[server.tenant_network.tcp_egress_allow]\n\"a.test\" = [\"fd00::1\"]\n",
        )
        .expect_err("ipv6 unsupported");
        assert!(matches!(err, ConfigError::Validation(m) if m.contains("tcp_egress_allow")));
        let err = validate_unix_toml(
            "[server]\nsites_dir = \"/var/www/sites\"\n\n[server.tenant_network]\ntcp_egress_policy = \"required\"\n\n[server.tenant_network.tcp_egress_allow]\n\"a.test\" = [\"10.0.0.0/40\"]\n",
        )
        .expect_err("prefix > 32");
        assert!(matches!(err, ConfigError::Validation(m) if m.contains("tcp_egress_allow")));
    }

    #[test]
    fn test_tcp_egress_target_parse() {
        use std::net::Ipv4Addr;
        // Bare IP = /32.
        assert_eq!(
            TcpEgressTarget::parse("10.1.2.3").unwrap(),
            TcpEgressTarget::Cidr { addr: Ipv4Addr::new(10, 1, 2, 3), prefix: 32 }
        );
        // CIDR is masked to the network address.
        assert_eq!(
            TcpEgressTarget::parse("10.5.6.7/8").unwrap(),
            TcpEgressTarget::Cidr { addr: Ipv4Addr::new(10, 0, 0, 0), prefix: 8 }
        );
        assert_eq!(
            TcpEgressTarget::parse("169.254.0.0/16").unwrap(),
            TcpEgressTarget::Cidr { addr: Ipv4Addr::new(169, 254, 0, 0), prefix: 16 }
        );
        // ip:port.
        assert_eq!(
            TcpEgressTarget::parse("192.168.1.5:6379").unwrap(),
            TcpEgressTarget::HostPort { addr: Ipv4Addr::new(192, 168, 1, 5), port: 6379 }
        );
        // 0.0.0.0/0 masks to the unspecified address.
        assert_eq!(
            TcpEgressTarget::parse("10.1.2.3/0").unwrap(),
            TcpEgressTarget::Cidr { addr: Ipv4Addr::UNSPECIFIED, prefix: 0 }
        );
        // Rejections.
        assert!(TcpEgressTarget::parse("").is_err());
        assert!(TcpEgressTarget::parse("fd00::1").is_err(), "ipv6");
        assert!(TcpEgressTarget::parse("[::1]:80").is_err(), "ipv6 host:port");
        assert!(TcpEgressTarget::parse("10.0.0.0/33").is_err(), "prefix > 32");
        assert!(TcpEgressTarget::parse("notanip").is_err());
    }
}
