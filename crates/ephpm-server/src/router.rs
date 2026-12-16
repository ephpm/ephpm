//! Request router.
//!
//! Routes incoming HTTP requests using configurable `fallback` resolution:
//! each entry is checked in order, and the first match that exists on disk
//! is served. The last entry is the fallback (an internal rewrite or status
//! code like `=404`).

use std::collections::HashMap;
use std::io::Write;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

#[allow(unused_imports)]
use ::metrics::{counter, gauge, histogram};
use ephpm_config::{Config, MiddlewareMount};
use ephpm_kv::store::Store;
use ephpm_php::PhpRuntime;
use ephpm_php::request::PhpRequest;
use flate2::Compression;
use flate2::write::GzEncoder;
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::{Request, Response, StatusCode};
use ipnet::IpNet;

use crate::body::{self, ServerBody};
use crate::{metrics, static_files};

/// Outcome of running the middleware **request** phase ahead of a static-file
/// response (issue #395, security half): either short-circuit with a module
/// response, or continue serving the file with any appended response headers.
enum StaticGate {
    /// A request-phase module answered (e.g. a 401/403 auth denial); serve
    /// this instead of the file — the file is never read.
    Respond(Response<ServerBody>),
    /// Serve the file; append these `CONTINUE`/`REWRITE` response headers.
    Continue(Vec<(String, String)>),
}

/// Result of resolving a request through `fallback`.
enum Resolved {
    /// A file on disk (static or PHP).
    File(PathBuf),
    /// A status code fallback (e.g. `=404`).
    Status(u16),
}

/// A matched `[[rewrite]]` rule's result, threaded into [`Router::handle_php`]
/// so the PHP request's `REQUEST_URI` / `QUERY_STRING` / `SCRIPT_NAME` reflect
/// the rewritten target instead of the original client URI.
///
/// Built in [`Router::handle_inner`] before script resolution — which is why a
/// rewrite re-resolves the script (unlike the native-middleware `REWRITE`
/// verdict, which rewrites `REQUEST_URI` *after* resolution). `None` at the
/// call sites means no rule matched, the overwhelmingly common case, and PHP's
/// `$_SERVER` is derived from the request exactly as before.
#[derive(Clone)]
struct AppliedRewrite {
    /// Rewritten path, e.g. `/l.php`. Already containment-checked.
    path: String,
    /// Rewritten query string, e.g. `i=AAA/BBB/CCC`. May be empty (a `to` with
    /// no `?` clears the query). Delivered to PHP verbatim — slashes preserved.
    query: String,
}

/// Compression settings extracted from config.
#[derive(Clone, Copy)]
pub struct CompressionSettings {
    /// Whether compression is enabled.
    pub enabled: bool,
    /// Gzip compression level (1–9).
    pub level: u32,
    /// Minimum response size in bytes to compress.
    pub min_size: usize,
    /// Streamed worker-response compression mode.
    pub streaming: StreamingCompression,
}

/// Streamed worker-response compression mode
/// (`[server.response] compression_streaming`).
///
/// Applies only to worker-mode `send_response_stream` bodies. Buffered
/// responses keep the whole-body brotli/gzip path regardless of this
/// setting.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum StreamingCompression {
    /// Streamed responses pass through identity-encoded. The code path is
    /// identical to releases before this knob existed: no encoder, task,
    /// or extra channel is created.
    #[default]
    Off,
    /// Brotli-compress streamed responses whose Content-Type is
    /// `text/event-stream`, flushing per chunk so every SSE event decodes
    /// as it arrives (see [`crate::stream_compress`]).
    Sse,
    /// Brotli-compress every streamed worker response.
    All,
}

impl StreamingCompression {
    /// Parse the config string (`"off"` / `"sse"` / `"all"`,
    /// case-insensitive). Returns `None` for unknown values so the caller
    /// can warn — a typo must never become a silent no-op.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "off" => Some(Self::Off),
            "sse" => Some(Self::Sse),
            "all" => Some(Self::All),
            _ => None,
        }
    }
}

/// How long a "no site directory for this host" answer is cached
/// before we retry the on-disk lookup. Short enough that lazy vhost
/// discovery stays near-immediate for legitimate deploys — 60s here
/// shipped in 0.4.0 and made freshly created site directories 404 for
/// up to a minute after any prior probe (caught by the vhosts e2e once
/// the suite was un-broken). 2s still collapses bot-probe bursts for
/// the same `Host: <random>` into one stat per window, which is all
/// the cache is for; a stat every 2s per unique host is noise.
const UNKNOWN_SITE_TTL: Duration = Duration::from_secs(2);

/// The path namespace ePHPm reserves for its own endpoints.
///
/// Everything at or under this prefix is answered by
/// [`Router::handle_internal`] — in **every** execution mode (per-request,
/// worker) — and is never dispatched to PHP or the
/// static-file path. That is the whole point of the reservation: an
/// application must not be able to observe, shadow, or answer for a server
/// endpoint, and an operator probing one must get ePHPm's answer rather than
/// whatever the app happens to say (issue #444).
///
/// The exact path `/_ephpm` (no trailing slash) is reserved too, so the
/// namespace has no unreserved edge.
pub(crate) const INTERNAL_PREFIX: &str = "/_ephpm/";

/// Every endpoint ePHPm serves under [`INTERNAL_PREFIX`].
///
/// This is the authoritative list — [`Router::handle_internal`] matches
/// against exactly these paths, the unknown-endpoint 404 body is built from
/// it, and `internal_namespace_is_reserved_in_{worker,fpm,pool}_mode` walk it
/// once per execution mode. Adding an endpoint means adding it here and
/// pinning what it answers, which is what stops a new one from silently
/// regressing into an app-shadowable path.
///
/// Not in the list: the Prometheus endpoint. Its path is operator-configurable
/// (`[server.metrics] path`, default `/metrics`) and lives *outside* this
/// namespace by default, so it cannot be reserved unconditionally — an app is
/// entitled to own `/metrics` when `[server.metrics] enabled = false`. When
/// metrics ARE enabled the path is served ahead of everything, including a
/// path the operator pointed into this namespace.
pub(crate) const INTERNAL_ROUTES: &[&str] = &[
    "/_ephpm/health",
    "/_ephpm/ready",
    "/_ephpm/primary",
    "/_ephpm/requests",
    KV_SNAPSHOT_ROUTE,
    KV_SNAPSHOT_LOAD_ROUTE,
    DB_BACKUP_ROUTE,
    CRON_ROUTE,
];

/// Scheduled embedded-database backup status (`[db.sqlite.backup]`): `GET`
/// = status JSON (last object and last error per site, last tick), gated
/// like `/_ephpm/requests`. Read-only — there is no "run now" `POST` in
/// Tier 0. `404` naming the knob when backups are off. Moves to the metrics
/// listener with `[server.metrics] listen`.
pub(crate) const DB_BACKUP_ROUTE: &str = "/_ephpm/db/backup";

/// Distributed cron status (`[cron]`): `GET` = JSON of every operator job
/// (schedule, timezone, next fire, last run/outcome, `lastScheduleTime`, skip
/// counts), gated like `/_ephpm/requests`. Read-only. `404` naming the knob
/// when cron is off. Moves to the metrics listener with `[server.metrics]
/// listen`.
pub(crate) const CRON_ROUTE: &str = "/_ephpm/cron";

/// `POST /_ephpm/cron/run/<name>[?force=true]`: trigger a job now (honouring
/// the per-tick lease unless `force`). A credential is required on every node
/// (it runs a command). Answered in [`Router::handle_cron_run`].
pub(crate) const CRON_RUN_PREFIX: &str = "/_ephpm/cron/run/";

/// Warm-restart KV snapshot control: `GET` = status (gated like
/// `/_ephpm/requests`), `POST` = write a snapshot now (a credential —
/// `[server.diagnostics] token` or mTLS — is required on every node).
/// Answered in [`Router::handle_kv_snapshot`], the one internal endpoint that
/// accepts `POST` and the one that awaits (the write runs on a blocking
/// thread). Moves to the metrics listener with `[server.metrics] listen`.
pub(crate) const KV_SNAPSHOT_ROUTE: &str = "/_ephpm/kv/snapshot";

/// `POST` = load the configured snapshot into the live store now. A
/// credential is required on every node, as for `POST` [`KV_SNAPSHOT_ROUTE`].
pub(crate) const KV_SNAPSHOT_LOAD_ROUTE: &str = "/_ephpm/kv/snapshot/load";

/// Sub-namespace of [`INTERNAL_PREFIX`] carved out to reach the **request-phase
/// middleware chain** instead of the reserved-namespace 404, so a mounted
/// `github-auth` issuer (and any auth module) can serve its login and
/// OAuth-callback endpoints here — their defaults
/// (`github-auth`'s `/_ephpm/auth/github/{login,callback}`) live under this
/// prefix, and the whole preview access gate is pointless if the callback is
/// unreachable (issue #487). Everything else under `/_ephpm/` stays reserved and
/// still 404s. Auth is kept inside the reserved namespace deliberately: a
/// non-`/_ephpm/` default (e.g. `/auth/...`) risks colliding with an app's own
/// routes. See [`Router::handle_auth_namespace`].
pub(crate) const AUTH_NAMESPACE_PREFIX: &str = "/_ephpm/auth/";

/// A virtual host's two roots, which are **not** the same directory once an
/// operator-supplied override declares a `document_root`
/// (`[server] site_overrides_dir`, see [`crate::site_overrides`]).
///
/// # Why two
///
/// A vhost directory under `sites_dir` is the site *container*: the whole
/// checkout, including `vendor/`, `composer.json`, `config/` and
/// `storage/logs/`. Modern PHP frameworks put their front controller in a
/// subdirectory (`public/`, `web/`, `htdocs/`) exactly so those files sit above
/// the web root. Before this struct existed the two collapsed into one
/// `document_root`, and a Laravel vhost served its own logs — which routinely
/// carry stack traces containing env values and database credentials — over HTTP.
///
/// # The invariant
///
/// * `document_root` is the **web root**: what URLs resolve against, what static
///   files and PHP entrypoints are contained within, and `$_SERVER['DOCUMENT_ROOT']`.
/// * `container` is the **`open_basedir` boundary** and the identity the
///   per-vhost temp/session state root is derived from.
///
/// `container` must never follow `document_root` into the web root, for two
/// separate reasons:
///
/// 1. **It would break every framework.** PHP served from `public/index.php`
///    does `require __DIR__.'/../vendor/autoload.php'` on its first line; a
///    sandbox narrowed to the web root fails on request one.
/// 2. **It would make the sandbox override-controlled.** `open_basedir` is the
///    primary cross-tenant boundary in a model where all tenants share one
///    process and one uid, so it is derived solely from the container ePHPm
///    placed the tenant in. An override may narrow what is *served*; it can
///    never widen what PHP may *read*.
///
/// Pinned by [`tests::site_override_open_basedir_stays_the_container`] and
/// [`tests::site_override_cannot_widen_open_basedir`].
///
/// When no declaration applies — no override file, a rejected declaration, the
/// mechanism disabled, an unmatched host, or single-site mode — both fields hold
/// the same path and behaviour is byte-identical to before.
#[derive(Clone, Debug)]
pub(crate) struct SiteRoots {
    /// The web root: URL resolution, static-file and PHP-script containment,
    /// and `$_SERVER['DOCUMENT_ROOT']`.
    pub(crate) document_root: PathBuf,
    /// The site container: the `open_basedir` entry, the OPcache invalidation
    /// scope, and the input to [`vhost_state_root`]. Equal to `document_root`
    /// whenever no per-site declaration applies. **Never override-controlled.**
    pub(crate) container: PathBuf,
    /// This vhost's `auto_prepend_file`, if its override declared one: an
    /// absolute path to a regular file **inside `container`**, already
    /// containment-checked by [`crate::site_overrides`].
    ///
    /// Applied as a per-request INI directive next to `open_basedir` (see
    /// [`Router::handle_php`]), so it runs inside this tenant's sandbox with
    /// exactly the reach the tenant's own `index.php` has. It cannot widen that
    /// sandbox — it lives inside it, and PHP re-checks the realpath against
    /// `open_basedir` when it opens the file.
    ///
    /// `None` for every site without a declaration, in worker mode, and in
    /// single-site mode.
    pub(crate) auto_prepend_file: Option<PathBuf>,
    /// Set when this site's override file exists but could not be honoured, in
    /// which case the site **refuses to serve** (503) instead of falling back
    /// to its container.
    ///
    /// `document_root` is a *narrowing* instruction, so the old "every failure
    /// serves the container" fallback resolved **wider** than the operator
    /// asked for — a half-written override published the `vendor/` and
    /// `storage/logs/` it existed to hide. Refusing one site is contained
    /// (other tenants are untouched), loud, and visible to a health check.
    /// Enforced at the single gate in [`Router::handle`], so it covers the
    /// static, PHP and WebSocket paths at once.
    pub(crate) unusable: Option<&'static str>,
    /// This vhost's preview **access gate**, built when its override declared a
    /// valid `[preview_auth]` section (issue #487). Invoked in the request phase
    /// on BOTH the static and PHP paths, ahead of serving, so an unauthenticated
    /// request to a gated preview is redirected to login (or `403`) and the
    /// content — a script *or* a file — is never served. Fail-closed.
    ///
    /// Built once per [`SITE_CONFIG_TTL`] and shared by `Arc`, so the
    /// per-request clone of this struct is a refcount bump, not a rebuild.
    /// `None` for the overwhelming majority of sites (no gate).
    pub(crate) preview_gate: Option<std::sync::Arc<ephpm_middleware::builtin::BuiltinModule>>,
    /// This vhost's preview access-gate **repository** (`[preview_auth] repo`,
    /// `owner/name`), when its override declared one (issue #487, per-preview
    /// gate). Carried onto the request via `RequestCtx::with_gate_repo` so the
    /// OAuth *issuer* (a global `[[middleware]]`) can seal it into the signed
    /// OAuth state at login — the callback lands on the apex host, where the
    /// router can no longer resolve it.
    ///
    /// Deliberately **separate** from [`preview_gate`](Self::preview_gate): the
    /// per-site verifier that field builds must never see the repo. `None` for
    /// the overwhelming majority of sites; travels on the trusted router channel
    /// only, never a request header.
    pub(crate) preview_gate_repo: Option<String>,
    /// Keys in this site's override file that ePHPm did not understand, sorted.
    ///
    /// **Diagnostic only** — nothing routes on it. It rides the resolution so
    /// [`Router::site_roots`] can warn about a *transition* rather than on
    /// every [`SITE_CONFIG_TTL`] re-read; an unchanged file would otherwise
    /// emit the same line every two seconds for the life of the process. Empty
    /// for the overwhelming majority of sites, so the per-request clone of this
    /// struct allocates nothing new.
    pub(crate) unknown_keys: Vec<String>,
    /// This vhost's compiled [`[[rewrite]]`](ephpm_config::RewriteRule) rules,
    /// from its override file. Evaluated at routing time before the fallback
    /// chain (see [`Router::handle`]). Empty for a site that declares none, in
    /// which case the server-level `[server] rewrite` set applies instead.
    ///
    /// Compiled once per [`SITE_CONFIG_TTL`] in [`resolve_site_roots`]; a
    /// compile failure (bad regex, escaping `to`) sets
    /// [`unusable`](Self::unusable) so the one site fails closed. Cheap to clone
    /// per request — the compiled regexes sit behind the `RewriteSet`'s `Vec`,
    /// and an empty set clones nothing.
    pub(crate) rewrites: ephpm_config::RewriteSet,
    /// This vhost's declared environment (`[env]` in its override file), as
    /// `(name, value)` pairs, from [`crate::site_overrides::SiteOverride::env`].
    /// Injected into this vhost's `$_SERVER` per request, thread-local — never
    /// into the process `environ` (multi-tenant breakout audit finding **F1**,
    /// half b). Empty for the overwhelming majority of sites, so the per-request
    /// clone allocates nothing new.
    pub(crate) env: Vec<(String, String)>,
    /// This vhost's per-site PHP concurrency overrides (`[limits]` in its
    /// override file), each `None` falling through to the global `[php]`
    /// default. Consumed by the per-site admission gate (**F-DoS-1**,
    /// [`crate::site_admission`]); `Copy`, so the per-request clone of this
    /// struct allocates nothing new. The default (`None`/`None`) is the common
    /// case — a site that declares no `[limits]`.
    pub(crate) limits: crate::site_overrides::SiteConcurrencyLimits,
}

impl SiteRoots {
    /// Both roots are the same directory and nothing is prepended — the shape
    /// that predates per-site overrides, used for the default document root and
    /// wherever no container is distinguishable.
    fn flat(root: PathBuf) -> Self {
        Self {
            container: root.clone(),
            document_root: root,
            auto_prepend_file: None,
            unusable: None,
            preview_gate: None,
            preview_gate_repo: None,
            unknown_keys: Vec::new(),
            rewrites: ephpm_config::RewriteSet::default(),
            env: Vec::new(),
            limits: crate::site_overrides::SiteConcurrencyLimits::default(),
        }
    }

    /// `true` when a per-site override actually moved this site's web root.
    fn declared(&self) -> bool {
        self.document_root != self.container
    }
}

/// Per-site configuration resolved at startup from `sites_dir`.
struct SiteConfig {
    /// The vhost directory itself. Always the `open_basedir` boundary.
    container: PathBuf,
    index_files: Vec<String>,
    /// WebSocket entrypoint names for this vhost, in try-order — the
    /// `index_files` of the upgrade path. Carried per-site for exactly the same
    /// reason `index_files` is: the resolution has to happen against the
    /// vhost's own document root.
    websocket_files: Vec<String>,
    fallback: Vec<String>,
}

/// The per-request identities derived from a [`ResolvedSite`]'s key: which
/// database this request may reach, which KV keyspace it sees, and which OPcache
/// vhost it invalidates against.
///
/// One struct, one derivation site ([`Router::site_identities`]), consumed by
/// both PHP dispatch paths — so "the database, the credential and the keyspace
/// name the same tenant as the document root" is a property of one function
/// rather than of four call sites that happen to agree today.
struct SiteIdentities {
    /// Site key for the per-site database and the `pdo_mysql` credential.
    /// `None` outside per-site mode **and** for any host that matched no known
    /// vhost — such a request gets no database context rather than a fresh
    /// `<host>.db` (issue #291).
    db: Option<String>,
    /// Key for this request's per-site KV keyspace and its RESP credential:
    /// the canonical site key, or `None` for a host that matched no vhost.
    ///
    /// It used to fall back to the normalized `Host` so a catch-all document
    /// root got per-hostname keyspaces — but every PHP request then created a
    /// never-freed site store (plus a RESP credential) for whatever `Host` the
    /// client sent: 30,000 requests with unique hosts took one node from 90 MB
    /// to 2 GB, unauthenticated. An unmatched host now gets no keyspace and no
    /// credential; on a multi-tenant node `ephpm_kv_*` fails with "no per-site
    /// KV context", like `ephpm_db_*`. (Single-site mode has no per-site
    /// stores at all and is unaffected: it always uses the global store.)
    kv: Option<String>,
    /// Key for cluster-wide OPcache invalidation (`opcache:version:<key>`).
    opcache: String,
    /// Scope for this request's WebSocket capability — which connections and
    /// channels `ephpm_ws_*` may reach.
    ///
    /// `None` on a multi-tenant node for a host that matched no vhost: such a
    /// request gets no WebSocket capability at all, the same way it gets no
    /// database context (issue #291). On a single-site node it is the
    /// [`ephpm_php::ws_bridge::SINGLE_SITE_SCOPE`] sentinel, because there is
    /// exactly one tenant and nothing to isolate it from.
    ws: Option<String>,
}

/// A request's virtual host, resolved once: the tenant's **canonical site key**
/// together with everything that key selects.
///
/// # Why the key is carried rather than re-derived
///
/// ePHPm derives four separate per-tenant things from the `Host` header, and
/// they must name the *same* tenant:
///
/// 1. the **document root** (which code runs),
/// 2. the **per-site database** file, `<[db.sqlite] dir>/<key>.db`,
/// 3. the **per-vhost state root** — this tenant's private `tmp/` and
///    `sessions/` (derived from the document root, so it follows 1), and
/// 4. the **per-site wire credential** (`DB_USER` / `DB_PASSWORD` for the
///    multi-tenant MySQL listener), plus this vhost's KV keyspace and RESP
///    credential.
///
/// Each of those used to normalize the `Host` header for itself, and a pentest
/// (issue #290) found the seam: with `[server] sites_domain_suffix = ".local"`,
/// `Host: shop.local` and `Host: shop` selected the *same* document root and the
/// *same* session directory but *different* databases (`shop.local.db` vs
/// `shop.db`) — one tenant, bifurcated data. A disagreement between any two of
/// these is an isolation or integrity bug; that instance happened to be
/// integrity.
///
/// So there is now exactly one derivation — [`Router::resolve_site`] — and it
/// hands back the key it actually matched. Everything downstream consumes this
/// value instead of looking at the `Host` header again.
///
/// `key` is `None` when the host matched no known virtual host (see
/// [`Router::default_site`]): the request still gets the default document root,
/// but it has no tenant identity, so no per-tenant resource may be minted from
/// it.
struct ResolvedSite<'a> {
    /// The canonical site key — suffix-stripped, port-stripped, lowercased,
    /// trailing-dot-stripped, and [`is_valid_site_key`]-clean — or `None` when
    /// no known site matched.
    key: Option<String>,
    /// This request's web root and site container. The web root is what the
    /// request resolves against; the container is the `open_basedir` boundary
    /// and stays the vhost directory even when the web root moved into
    /// `public/`. See [`SiteRoots`].
    roots: SiteRoots,
    /// Index files for this site.
    index_files: &'a [String],
    /// WebSocket entrypoint names for this site, in try-order. Travels with the
    /// resolved site so the upgrade path never re-reads config or re-derives a
    /// document root.
    websocket_files: &'a [String],
    /// Fallback chain for this site.
    fallback: &'a [String],
}

/// A URI-path glob pattern pre-split into segments at Router
/// construction. The router's hot path evaluates blocked-path and
/// allowed-PHP-path lists on every request; the old `glob_match`
/// re-split every pattern into `Vec<&str>` per request, allocating a
/// short-lived Vec per pattern-check pair (2 patterns × N requests ×
/// M segments). Pre-splitting turns that back into borrows.
///
/// The `raw` field is kept because the exact/prefix short-circuit
/// still uses the whole-pattern string comparison.
#[derive(Clone)]
struct CompiledGlob {
    /// Original pattern string, used for exact and prefix matches
    /// (`ends_with('/')` and non-wildcard patterns).
    raw: String,
    /// Pattern split by `/` at Router construction; each segment may
    /// itself contain `*` wildcards (handled by [`segment_match`]).
    segments: Vec<String>,
    /// `true` if this pattern is `<prefix>/*` — matches the prefix
    /// directory and every child path underneath.
    prefix_wildcard: bool,
    /// `true` if the pattern contains any `*`; when `false` we can
    /// take the exact-match / prefix-match short-circuit without
    /// scanning segments.
    has_wildcard: bool,
}

impl CompiledGlob {
    /// Pre-split a raw pattern string.
    fn compile(raw: &str) -> Self {
        Self {
            raw: raw.to_string(),
            segments: raw.split('/').map(str::to_string).collect(),
            prefix_wildcard: raw.ends_with("/*"),
            has_wildcard: raw.contains('*'),
        }
    }

    /// Match a URI path against the pre-split pattern. Semantics are
    /// identical to the previous per-request `glob_match(raw, path)`.
    fn matches(&self, path: &str) -> bool {
        if !self.has_wildcard {
            // Exact match, or directory-prefix match if the pattern
            // ends in `/`.
            return path == self.raw || (self.raw.ends_with('/') && path.starts_with(&self.raw));
        }

        // Fast-path split of `path` into segments; the pattern
        // segments are already split. Both are short slices of `&str`
        // (borrowed from the input `path` and from `self.segments`).
        // No Vec allocation per call.
        let uri_segs: Vec<&str> = path.split('/').collect();

        // `<prefix>/*` matches the directory and everything below it.
        if self.prefix_wildcard {
            let prefix = &self.segments[..self.segments.len() - 1];
            let uri_prefix = &uri_segs[..prefix.len().min(uri_segs.len())];
            if prefix.len() <= uri_segs.len()
                && prefix.iter().zip(uri_prefix.iter()).all(|(p, s)| segment_match(p, s))
            {
                return true;
            }
        }

        if self.segments.len() != uri_segs.len() {
            return false;
        }

        self.segments.iter().zip(uri_segs.iter()).all(|(p, s)| segment_match(p, s))
    }
}

/// What the request pipeline needs from a request body, whatever transport
/// produced it.
///
/// The TCP path supplies hyper's [`hyper::body::Incoming`]; HTTP/3 supplies
/// [`crate::http3::H3RequestBody`]. Naming the bounds once — rather than
/// hard-coding `Incoming` — is what lets HTTP/3 reuse [`Router::handle`]
/// instead of growing a second request pipeline. The TCP path monomorphizes
/// to exactly the code it had before, so this costs nothing at runtime.
pub trait RequestBody:
    hyper::body::Body<Data = Bytes, Error = Self::BodyError> + Send + Unpin + 'static
{
    /// The body's error type, re-stated so it can carry the bounds the
    /// pipeline needs: `Display` for logging and the blanket
    /// `Into<Box<dyn Error>>` that `http_body_util::Limited` requires.
    type BodyError: std::error::Error + Send + Sync + 'static;
}

impl<B, E> RequestBody for B
where
    B: hyper::body::Body<Data = Bytes, Error = E> + Send + Unpin + 'static,
    E: std::error::Error + Send + Sync + 'static,
{
    type BodyError = E;
}

pub struct Router {
    document_root: PathBuf,
    sites: HashMap<String, SiteConfig>,
    /// Optional path to the sites directory for lazy vhost discovery.
    /// When set, unknown hosts are checked against the filesystem.
    sites_dir: Option<PathBuf>,
    /// Directory of operator-supplied per-site overrides
    /// (`[server] site_overrides_dir`), or `None` when the mechanism is off or
    /// this is single-site mode.
    ///
    /// Applied on **both** discovery paths — the startup scan and the lazy
    /// unknown-host lookup — because they share one resolver
    /// ([`Router::site_roots`]). Fixing only one would present as "works after a
    /// restart, ignores the override when the preview is created", which is
    /// precisely the provisioning flow this exists for.
    site_overrides_dir: Option<PathBuf>,
    /// Allowlist root (`[server] site_secrets_dir`, default `/etc/ephpm/secrets`)
    /// every per-site override `file:` indirection is confined to. Carried here
    /// so the lazy unknown-host resolution path ([`Router::site_roots`]) applies
    /// the SAME confinement the startup scan does — tenant-influenced override
    /// files must not read a secret outside this directory on either path.
    site_secrets_dir: PathBuf,
    /// Whether this server can honour a per-site `auto_prepend_file`.
    ///
    /// [`crate::site_overrides::PrependSupport::NoWorkerMode`] in worker mode,
    /// where the worker script owns the request loop and there is no
    /// per-request prepend position — the same limitation that makes
    /// `[[middleware]] library = "php:…"` a startup error there. Resolved once
    /// in [`Router::new`] and carried into every override read so the warning
    /// naming the inert key is emitted per site, at startup.
    prepend_support: crate::site_overrides::PrependSupport,
    /// Resolved per-site roots, keyed by **canonical site key**, expiring after
    /// [`SITE_CONFIG_TTL`].
    ///
    /// Keyed by site key rather than container path because the key *is* the
    /// tenant identity — the same string that names the override file, the vhost
    /// directory and `<dir>/<key>.db`. This is what makes an override take
    /// effect without a restart on an *already-discovered* site, and what keeps
    /// the file from being re-read and re-canonicalized on every request. Seeded
    /// at startup by [`Router::seed_site_roots`].
    site_roots_cache: dashmap::DashMap<String, CachedSiteRoots>,
    /// Lowercased domain suffix (e.g. `.localhost`) stripped from incoming
    /// `Host` headers before vhost resolution. Lets dev-mode users keep
    /// short directory names while their browser uses `*.localhost`.
    sites_domain_suffix: Option<String>,
    /// `[server.host_map]` (issue #688): normalized alias host → canonical
    /// site key. Consulted first in [`Router::resolve_site`], before the suffix
    /// strip; a hit is authoritative for that host. Aliases are lowercased and
    /// trailing-dot-stripped at construction so the lookup is one `HashMap`
    /// probe on the already-normalized request host. Empty unless configured.
    host_map: HashMap<String, String>,
    index_files: Vec<String>,
    /// Default WebSocket entrypoint names (`[server] websocket_files`), used
    /// for the default document root and for lazily-discovered vhosts.
    websocket_files: Vec<String>,
    /// Whether this node serves more than one tenant — `sites_dir` is set, or
    /// static vhosts were configured.
    ///
    /// Decides the WebSocket registry scope: multi-tenant nodes scope by the
    /// canonical site key (and a host that matched no vhost gets **no** scope),
    /// single-site nodes share one sentinel scope because there is exactly one
    /// tenant to isolate.
    multi_site: bool,
    /// Native WebSocket runtime, or `None` when `[server.websocket]` is
    /// disabled — in which case an upgrade request is routed like any other
    /// GET, exactly as before the feature existed.
    websocket: Option<Arc<crate::websocket::WsRuntime>>,
    /// Built-in reverse-proxy engine (`[[server.proxy]]`), or `None` when no
    /// rules are configured — in which case the proxy check on the request path
    /// is one `Option::is_none()`. A matched rule short-circuits all local
    /// serving.
    proxy: Option<crate::proxy::ProxyEngine>,
    /// Weak self-reference, installed by [`Router::share`].
    ///
    /// A WebSocket session outlives the request that created it, and every
    /// event it dispatches goes back through this router. `Weak` rather than a
    /// clone of the `Arc` so the router is still dropped at shutdown even with
    /// sessions live, and `Arc::new_cyclic` rather than a post-construction
    /// setter so it cannot be forgotten. A `Router` that was never shared (unit
    /// tests build one on the stack) simply cannot serve an upgrade — see
    /// [`Router::handle_websocket_upgrade`].
    self_weak: std::sync::Weak<Router>,
    fallback: Vec<String>,
    /// Compiled `[server] rewrite` rules — the **single-site** rewrite set,
    /// applied to every request whose resolved site declares no per-site
    /// `[[rewrite]]` of its own. Compiled once here from config already
    /// validated by [`ephpm_config::Config::validate`], so an error at this
    /// point is unreachable in a normally-started server; it is logged and
    /// treated as "no rules" (a passthrough, never a routing hole). Empty for
    /// the overwhelming majority of deployments.
    server_rewrites: ephpm_config::RewriteSet,
    server_port: u16,
    max_body_size: u64,
    /// `[server.request] middleware_body_limit` — max body bytes buffered and
    /// exposed to request-phase middleware via `request_body`. `0` = disabled
    /// (the chain runs before the body is read).
    middleware_body_limit: u64,
    compression: CompressionSettings,
    hidden_files: String,
    /// `[server.static] deploy_manifests` — how a request naming an ePHPm
    /// deploy manifest is answered. Parsed once at construction so the
    /// per-request check is an integer compare, not a string compare.
    deploy_manifests: DeployManifestMode,
    cache_control: String,
    etag: bool,
    request_timeout: Duration,
    trusted_proxies: Vec<IpNet>,
    /// Blocked-path patterns, pre-split at Router construction so the
    /// per-request path check is allocation-free.
    blocked_paths: Vec<CompiledGlob>,
    /// PHP-allowlist patterns, pre-split at Router construction so
    /// [`Router::is_php_allowed`] avoids per-request splitting.
    allowed_php_paths: Vec<CompiledGlob>,
    /// Trusted `Host` values, pre-lowercased at construction so
    /// [`Router::check_trusted_host`] lowercases the incoming host once and
    /// does a single-pass ASCII compare per entry — no per-request
    /// `eq_ignore_ascii_case` (which re-lowercases both sides every call).
    trusted_hosts: Box<[Box<str>]>,
    /// Config response headers precomputed as valid
    /// (HeaderName, HeaderValue) at Router construction. Entries with
    /// invalid names or values are dropped at startup with a warning
    /// so we don't repeat the parse per response.
    response_headers: Vec<(hyper::header::HeaderName, hyper::header::HeaderValue)>,
    /// Precomputed `Alt-Svc` value advertising the HTTP/3 endpoint, e.g.
    /// `h3=":443"; ma=86400`.
    ///
    /// `None` when HTTP/3 is disabled or `alt_svc_max_age = 0`. This header is
    /// the *only* way a browser learns HTTP/3 exists, so it goes on every
    /// TLS-terminated response — see [`Router::apply_alt_svc`].
    alt_svc: Option<hyper::header::HeaderValue>,
    store: Arc<Store>,
    /// Per-vhost KV stores. Cloned from the single instance `start_kv_service`
    /// builds and shares with the RESP listener, so a vhost's keyspace is the
    /// same `Arc<Store>` whether it is reached from PHP or over RESP.
    /// `None` outside multi-tenant mode.
    multi_tenant_kv: Option<ephpm_kv::multi_tenant::MultiTenantStore>,
    open_basedir: bool,
    /// Whether per-site database isolation is active (multi-site + embedded
    /// Turso, single-node). When true, the request's validated site key is
    /// pushed to the `ephpm_db_*` bridge before PHP runs, so each tenant's
    /// queries hit its own database. Derived from config in [`Router::new`] —
    /// the same condition ephpm-server's `is_per_site_sqlite` uses to register
    /// the resolver, so the two never disagree.
    per_site_db: bool,
    php_etag_cache_config: ephpm_config::PhpETagCacheConfig,
    metrics_handle: Option<metrics_exporter_prometheus::PrometheusHandle>,
    metrics_path: String,
    /// Who may read the metrics endpoint (`[server.metrics]` ACL / token /
    /// multi-site credential requirement).
    metrics_access: crate::internal_access::InternalAccess,
    /// Who may read `/_ephpm/requests`, and whose IP ACL gates
    /// `/_ephpm/ready`'s upstream detail (`[server.diagnostics]`).
    diagnostics_access: crate::internal_access::InternalAccess,
    /// Who may call the state-changing KV snapshot controls (`POST
    /// /_ephpm/kv/snapshot`, `POST /_ephpm/kv/snapshot/load`): the
    /// `[server.diagnostics]` ACL and token, with a credential required on
    /// **every** node (see [`crate::internal_access::InternalAccess::credential_always`]).
    /// Never lifted by `ephpm dev`.
    kv_snapshot_control_access: crate::internal_access::InternalAccess,
    /// Gate for `POST /_ephpm/cron/run/<name>` (trigger a job now): same ACL
    /// and token as the KV snapshot control, credential required on every node.
    cron_control_access: crate::internal_access::InternalAccess,
    /// `false` when `[server.metrics] listen` moves the metrics endpoint and
    /// `/_ephpm/requests` to their own listener: the main listener then does
    /// not answer them (see [`Router::handle_metrics_listener`]).
    internal_on_main: bool,
    limiter: Option<Arc<crate::rate_limit::Limiter>>,
    /// Preview-host mode (`[server] preview = true`). When set, every
    /// response — success, error, timeout, rate-limited — carries
    /// `X-Ephpm-Preview: 1` so a preview instance can never be mistaken for
    /// production. The limit side of the preset is resolved into the
    /// [`Router::limiter`] config before the router is built
    /// (`ServerConfig::effective_limits`); this flag only drives the marker
    /// header.
    preview: bool,
    file_cache: Option<Arc<crate::file_cache::FileCache>>,
    /// KV secret for deriving per-site RESP passwords. When set alongside
    /// `multi_tenant_kv`, `EPHPM_REDIS_*` env vars are injected into PHP.
    kv_secret: Option<String>,
    /// RESP listen address (used for `EPHPM_REDIS_HOST` / `EPHPM_REDIS_PORT`).
    kv_listen: String,
    /// Whether the RESP protocol listener is enabled.
    kv_redis_compat_enabled: bool,
    /// Database environment variables to inject into PHP `$_SERVER`.
    /// Populated from `[db.mysql]` or `[db.postgres]` when `inject_env = true`.
    ///
    /// Config-derived and process-global. In per-site mode the DB vars are
    /// per-request instead — see [`Router::per_site_db_wire`].
    db_env_vars: Vec<(String, String)>,
    /// Per-site `pdo_mysql` credentials, when the multi-tenant wire listener is
    /// running (`[server] sites_dir` + `[db.sqlite]`, single-node).
    ///
    /// Unlike [`Router::db_env_vars`] this cannot be computed once: each
    /// virtual host gets its **own** MySQL account, so the DB vars are built
    /// per request from the site key. Holds the same [`SiteWireAuth`] the
    /// listener verifies against, so what the router injects and what the
    /// listener accepts cannot drift.
    per_site_db_wire: Option<PerSiteDbWire>,
    /// This node's stable cluster identity, injected into PHP `$_SERVER` as
    /// `EPHPM_NODE_ID`. Set from the running gossip node's id (or the
    /// configured `[cluster] node_id` in single-node mode). `None` when no
    /// identity is available; PHP then sees no `EPHPM_NODE_ID` key.
    ///
    /// Environment-agnostic on purpose: it is a distinct value per node in
    /// BOTH the bare-process harness (config sets `node_id = "cluster-node-N"`)
    /// and the Kind StatefulSet (auto-derived `<pod-name>-<rand>` per pod),
    /// so cluster e2e tests can assert on it instead of the OS hostname (which
    /// collapses to one value when every node is a process on the same host).
    node_id: Option<String>,
    /// Persistent worker pool when `[php] mode = "worker"`. `None` in
    /// per-request mode. When set, PHP requests are dispatched to the pool
    /// instead of the per-request execution pool.
    worker_pool: Option<Arc<crate::worker_pool::WorkerPool>>,
    /// Worker-mode Xdebug debug lane (`[php.worker] debug_workers > 0`, the
    /// xdebug extension loaded with step debugging on). A request Xdebug
    /// would start a session for is dispatched here — a fresh one-request
    /// worker thread — instead of the warm pool, so it gets its own DBGp
    /// session. `None` otherwise, which leaves routing untouched.
    debug_lane: Option<Arc<crate::debug_lane::DebugLane>>,
    /// The dedicated per-request PHP execution pool (`mode = "per_request"`).
    /// `None` in worker mode. Its size ([`PhpConfig::effective_concurrency`])
    /// is the concurrency cap; capping it deliberately does NOT cap tokio's
    /// blocking pool — static file I/O and other blocking work must never be
    /// starved by slow PHP scripts. Built in [`Router::new`]; drained on
    /// shutdown via [`Router::fpm_pool`].
    ///
    /// [`PhpConfig::effective_concurrency`]: ephpm_config::PhpConfig::effective_concurrency
    fpm_pool: Option<Arc<crate::fpm_pool::FpmPool>>,
    /// Per-tenant PHP concurrency fairness controller (**F-DoS-1**). `Some` only
    /// in per-request **multi-tenant** mode (an `fpm_pool` exists and a
    /// `sites_dir` / vhosts are configured); `None` for single-site and worker
    /// deployments, where the gate is a no-op and the uncontended path pays
    /// nothing. Consulted in [`Router::handle_php`] before the pool dispatch, so
    /// one tenant's slow requests can never park every pool thread. See
    /// [`crate::site_admission`].
    site_admission: Option<Arc<crate::site_admission::SiteAdmission>>,
    /// Unit-test builds only: retires `fpm_pool`'s threads when the router is
    /// dropped. See [`TestPoolReaper`].
    #[cfg(test)]
    _pool_reaper: Option<TestPoolReaper>,
    /// Per-vhost eBPF network policy handle. `None` unless
    /// `[server.tenant_network] ebpf_policy = true`. When `None`, no tag is
    /// written on the request path and the whole feature is zero-cost. When
    /// `Some`, the top of `run_php` tags the executing thread with the request's
    /// vhost id (cleared on the same thread when the closure returns) so the
    /// kernel `bind`/`connect` hooks can scope the tenant's loopback network.
    tenant_ebpf: Option<Arc<crate::tenant_ebpf::TenantEbpf>>,
    /// The configured `[server.tenant_network] unix_socket_policy` string
    /// (`auto`/`required`/`warn`/`off`), surfaced in `/_ephpm/health` next to
    /// the live `unix_fence_active` flag so a fleet can assert the on-by-default
    /// AF_UNIX fence actually took (policy `auto` + `active:false` == degraded).
    unix_fence_policy: String,
    /// What a PHP-bound request does when no execution slot is available
    /// (`[php] overload`, resolved against the `[server] preview`
    /// preset). [`OverloadPolicy::Wait`] is the historical behaviour — queue and
    /// wait; [`OverloadPolicy::Shed`] answers 503 + `Retry-After` instead
    /// (issue #301).
    overload_policy: ephpm_config::OverloadPolicy,
    /// Grace window a request may spend waiting for an execution slot before
    /// [`OverloadPolicy::Shed`] rejects it (`[php] shed_after_ms`). Zero = do not
    /// wait at all. Inert under [`OverloadPolicy::Wait`].
    shed_after: Duration,
    /// Request-body size (bytes) at/above which worker mode streams the body
    /// instead of buffering it (Phase 3). See `[php.worker] stream_threshold`.
    worker_stream_threshold: u64,
    /// Native middleware chain (`[[middleware]]`), evaluated on the PHP-bound
    /// path before the request body is read. `None` = no middleware mounted.
    middleware_chain: Option<Arc<crate::middleware::MiddlewareChain>>,
    /// Cluster-wide OPcache invalidation watcher (Phase 1). Consulted on
    /// every PHP request in fpm mode. Currently not wired into the worker-mode
    /// dispatch path (see `[opcache].cluster_invalidation` docs).
    opcache_watcher: crate::opcache::OpcacheWatcher,
    /// Negative-lookup cache for [`resolve_site`]: hosts that neither
    /// match a scanned site nor an on-disk site directory. Bot probes
    /// hit unknown Host headers constantly; without this cache each
    /// probe triggers a `sites_dir.join(host).is_dir()` syscall and
    /// (previously) a `tracing::info!` line per unknown hostname.
    ///
    /// Entries expire so lazy vhost discovery still works — a site
    /// deployed after the first probe becomes visible within
    /// [`UNKNOWN_SITE_TTL`].
    unknown_site_cache: dashmap::DashMap<String, std::time::Instant>,
    /// Set of per-vhost private state roots whose `tmp/` and `sessions/`
    /// subdirectories have already been created on disk. Populated by
    /// [`Router::ensure_vhost_private_dirs`] so the filesystem work
    /// (`create_dir_all` + permission tightening) happens once per site
    /// rather than on every request. Membership is keyed by the state root
    /// [`vhost_state_root`] derives from the resolved document root, so two
    /// requests to the same vhost coalesce onto one entry.
    ensured_vhost_dirs: dashmap::DashSet<PathBuf>,
    /// Cache of per-hostname derived KV site passwords (HMAC-SHA256 of
    /// `secret + hostname`). The HMAC is deterministic — computed once
    /// per host per process, then served from the DashMap for the rest
    /// of that process's lifetime.
    ///
    /// Keyed by the request's canonical site key when one matched, and by the
    /// normalized host otherwise (an unknown host keeps its own keyspace on the
    /// default document root). The second case is client-controlled, so the map
    /// is capped at [`SITE_PASSWORD_CACHE_MAX`] and past that point the HMAC is
    /// recomputed per request rather than stored.
    kv_site_password_cache: dashmap::DashMap<String, String>,
    /// Cache of per-site derived MySQL passwords, same shape and rationale as
    /// [`Router::kv_site_password_cache`].
    ///
    /// Bounded by the number of *validated* site keys, not by anything a client
    /// can invent: entries are only inserted for a request that resolved to a
    /// served vhost (an unknown host gets no per-site database identity at all —
    /// issue #291), so a flood of junk `Host` headers cannot grow this map.
    per_site_db_password_cache: dashmap::DashMap<String, String>,
    /// Canonicalized document roots, keyed by the as-configured root path,
    /// with the instant they were resolved. Caching removes a
    /// `canonicalize()` syscall from every static-file hit (issue #132),
    /// but entries are revalidated after a short TTL: `canonicalize()`
    /// resolves symlinks, and atomic-deploy layouts flip a symlinked
    /// docroot to a new release directory — an immortal cache would pin
    /// the OLD release forever.
    canonical_roots: dashmap::DashMap<PathBuf, (PathBuf, Instant)>,
    /// Canonicalized PHP *script* paths, keyed by the joined-but-unresolved
    /// path [`Router::resolve_fallback`] produced, with the instant they were
    /// resolved. Same shape and same reasoning as [`Router::canonical_roots`],
    /// applied to the other half of [`Router::php_script_contained`] so a PHP
    /// request no longer pays an O(path-depth) `realpath()` walk per hit.
    ///
    /// Only the canonicalized path is cached — never the containment verdict.
    /// The `starts_with(canonical_root)` test is recomputed on every request
    /// against the root resolved for *that* request, so one vhost's cached
    /// entry can never authorize another's, and a docroot that moves inside
    /// [`CANONICAL_ROOT_TTL`] re-decides immediately.
    ///
    /// Bounded by [`CANONICAL_SCRIPT_CACHE_MAX`]; see
    /// [`Router::remember_canonical_script`] for the behavior at the cap.
    canonical_scripts: dashmap::DashMap<PathBuf, (PathBuf, Instant)>,
    /// When [`Router::canonical_scripts`] was last swept of expired entries.
    /// The sweep is O(cache size), so it is throttled to at most once per
    /// [`CANONICAL_SCRIPT_TTL`] — otherwise a scanner that keeps the cache at
    /// its cap would turn every miss into a full scan, which is worse than the
    /// syscall this cache exists to remove.
    canonical_scripts_swept: std::sync::Mutex<Instant>,
    /// Inbound request-header names (lowercased) stripped UNCONDITIONALLY at
    /// ingest, before the middleware chain runs and before any header crosses
    /// to PHP. This closes two spoofing vectors:
    ///
    /// * `proxy` (httpoxy) — a forged `Proxy:` request header must never
    ///   surface as `$_SERVER['HTTP_PROXY']`.
    /// * every configured JWT `claims_header` — the `jwt` middleware only
    ///   `override_header`-sanitizes its claims header when it actually runs,
    ///   and in fpm mode it only runs when the request path matches the
    ///   module's `match` glob. A request to a non-matching path would
    ///   otherwise pass a client-forged claims header straight through to PHP.
    ///   Stripping at ingest makes a `match`-skipped (or bypassed) module
    ///   unable to leave a forged value behind.
    ///
    /// Always contains `"proxy"`; JWT claims-header names are appended at
    /// construction from `[[middleware]]` config (see
    /// [`ingest_strip_headers`]).
    ingest_strip_headers: Vec<String>,
    /// Upstream health of the configured SQL proxies, consulted by
    /// [`Router::readiness_check`]. `None` when the router was built without
    /// one (tests); readiness then ignores the database entirely.
    db_health: Option<Arc<crate::db_health::DbProxyHealth>>,
    /// Per-request timeline ring buffer served at `/_ephpm/requests`.
    /// `None` = disabled: nothing is recorded and the endpoint path falls
    /// through to normal routing like any other unknown `/_ephpm/` path.
    /// Enabled by default in dev mode, opt-in via
    /// `[server.diagnostics] request_log` in serve mode.
    request_log: Option<Arc<crate::timeline::RequestLog>>,
    /// Emit one access-log record per served request on the dedicated
    /// `access_log` tracing target. `false` (the default) skips the capture
    /// entirely — the shared serve-mode hot path allocates nothing. Enabled
    /// when `[server.logging] access` names a file; the file layer that
    /// consumes the target is wired up in the `ephpm` binary's `main`.
    access_log_enabled: bool,
    /// Whether this node is currently the writable SQLite target, exposed at
    /// `/_ephpm/primary` so an external load balancer can route
    /// active-passive to the elected cluster primary.
    ///
    /// `true` means this node accepts writes: it is the elected
    /// clustered-SQLite primary, a non-clustered/standalone node (trivially
    /// writable), or **any node in per-site clustered mode** (ownership there
    /// is per tenant, and a non-owner forwards its writes to the site's owner,
    /// so every healthy node accepts writes for every site — see
    /// [`turso_cdc::start_clustered_per_site_turso`](crate::turso_cdc::start_clustered_per_site_turso)).
    /// `false` means this node is a **single-database** clustered-SQLite
    /// replica, whose writes would silently diverge — the LB must steer writes
    /// away from it.
    ///
    /// A lock-free `AtomicBool` so the `/_ephpm/primary` handler is a single
    /// relaxed load with no lock and no await on the request hot path. Defaults
    /// to a constant `true` (`Router::new`); in clustered-SQLite mode the CDC
    /// election path (`turso_cdc::start_clustered_turso_cdc`) shares this exact
    /// `Arc` and flips it on every role change (issue: primary-aware health
    /// endpoint).
    primary_view: Arc<AtomicBool>,
    /// Warm-restart KV snapshots (`[kv.snapshot]`), for the
    /// `/_ephpm/kv/snapshot` control endpoint. `None` = snapshots are off.
    kv_snapshot: Option<Arc<crate::kv_snapshot::KvSnapshotService>>,
    /// Scheduled database backups (`[db.sqlite.backup]`), for the
    /// `/_ephpm/db/backup` status endpoint. `None` = backups are off.
    db_backup: Option<Arc<crate::db_backup::DbBackupService>>,
    /// Distributed cron scheduler (`[cron]`), for the `/_ephpm/cron` status
    /// endpoint. `None` = cron is off.
    cron: Option<Arc<crate::cron_scheduler::CronScheduler>>,
}

/// Header names always stripped from inbound requests at ingest, in addition
/// to any configured JWT `claims_header`. `proxy` defends against httpoxy
/// (CVE-2016-5385 and friends): a forged `Proxy:` request header must never
/// become PHP's `HTTP_PROXY`.
const ALWAYS_STRIPPED_INGEST_HEADERS: &[&str] = &["proxy"];

/// Build the lowercased list of inbound headers to strip at ingest.
///
/// Combines [`ALWAYS_STRIPPED_INGEST_HEADERS`] with the `claims_header` of
/// every configured `jwt` and `session-cookie` middleware mount. Because the
/// claims header is only sanitized by those modules when they actually run
/// (and in fpm mode they only run on `match`-glob paths), stripping it
/// up-front guarantees a client can never forge it on a path the module skips.
/// Names are deduplicated and lowercased for the case-insensitive compare in
/// [`extract_headers`].
fn build_ingest_strip_headers(mounts: &[MiddlewareMount]) -> Vec<String> {
    let mut names: Vec<String> =
        ALWAYS_STRIPPED_INGEST_HEADERS.iter().map(|s| (*s).to_owned()).collect();
    for mount in mounts {
        // Only the builtin `jwt` and `session-cookie` modules (and their
        // long-form spellings) forward a claims header; match the same
        // canonicalization the middleware registry uses.
        let canonical = mount.library.replace('_', "-");
        if !matches!(
            canonical.as_str(),
            "jwt" | "ephpm-middleware-jwt" | "session-cookie" | "ephpm-middleware-session-cookie"
        ) {
            continue;
        }
        if let Some(name) = mount
            .config
            .as_ref()
            .and_then(|c| c.get("claims_header"))
            .and_then(serde_json::Value::as_str)
            && !name.is_empty()
        {
            names.push(name.to_ascii_lowercase());
        }
    }
    names.sort_unstable();
    names.dedup();
    names
}

/// How long a cached canonicalized docroot stays valid before the next
/// request re-resolves it. Long enough to amortize the syscall away at any
/// realistic request rate, short enough that a symlink-flip deploy is
/// picked up almost immediately.
const CANONICAL_ROOT_TTL: Duration = Duration::from_secs(2);

/// How long a cached canonicalized PHP script path stays valid.
///
/// Deliberately *derived from* [`CANONICAL_ROOT_TTL`] rather than written as
/// its own number: both halves of [`Router::php_script_contained`] are cached,
/// and the containment guarantee is only as fresh as the staler of the two, so
/// the two windows must not be allowed to drift apart.
///
/// What the window costs, stated plainly: the check exists to stop a PHP file
/// that resolves outside its document root from executing. If a path is
/// resolved while contained, then swapped for a symlink pointing out of the
/// docroot, requests keep executing against the cached (contained) resolution
/// for up to this long. Doing that requires write access inside the document
/// root — the same capability that `[server] allowed_php_paths` exists to
/// contain — and two seconds is the same exposure the docroot side has shipped
/// with since the canonical-root cache landed. It is bounded and small; before
/// the containment check existed at all the window was unbounded.
const CANONICAL_SCRIPT_TTL: Duration = CANONICAL_ROOT_TTL;

/// Hard cap on [`Router::canonical_scripts`] entries.
///
/// The key is a filesystem path built from the request path, so its growth is
/// client-driven. `..` segments are rejected at ingest by
/// [`percent_decode_path`], which keeps the worst case from being arbitrary —
/// but it does not make the key space small. Every `.php` file under a
/// document root is a distinct key (thousands per WordPress install, times the
/// vhost count), and on the case-insensitive filesystems ePHPm also targets
/// (macOS, Windows) `Path` compares case-sensitively while the filesystem does
/// not, so `/InDeX.php` and `/index.php` are two keys for one file and the key
/// space is genuinely unbounded. An unbounded map on a client-controlled key
/// is a memory-exhaustion vector; a cap is not optional.
///
/// 4096 entries is far more than any real site's set of PHP entry points and
/// costs on the order of a megabyte of paths.
const CANONICAL_SCRIPT_CACHE_MAX: usize = 4096;

/// Hard cap on [`Router::kv_site_password_cache`] entries.
///
/// The derived-password caches are keyed by site identity. For a request that
/// resolved to a known vhost that is the canonical site key, so the map is
/// bounded by the fleet; but the KV cache is also consulted for hosts that
/// matched no site (they keep their own keyspace on the default document root),
/// and that key is whatever the client sent. Past the cap the HMAC is recomputed
/// per request instead of cached — cheap, and it keeps an unauthenticated
/// caller from growing the map by varying `Host`.
const SITE_PASSWORD_CACHE_MAX: usize = 4096;

/// How long a resolved per-site override is cached before the file is read again.
///
/// # Why a TTL rather than an mtime check or a watcher
///
/// The requirement is that an override takes effect without a server restart, on
/// an *already-discovered* site as well as a new one, and without a filesystem
/// watcher.
///
/// An mtime check does not actually cover it: it still costs a stat per request,
/// and it only detects changes to the *file*. The expensive and
/// security-relevant half of resolution is the canonicalization that proves
/// containment, and a symlink swap under the declared directory changes nothing
/// about the override file's mtime. A TTL re-does both, uniformly.
///
/// Deliberately **derived from** [`CANONICAL_ROOT_TTL`] rather than written as
/// its own number, for the same reason [`CANONICAL_SCRIPT_TTL`] is: this window
/// and the canonical-docroot window bound the same containment guarantee from
/// two sides, and letting them drift apart would make the weaker one invisible.
///
/// What the window costs, stated plainly: an operator who writes or fixes an
/// override sees it take effect within two seconds, not instantly. Requests in
/// that window use the previous (already validated, already contained)
/// resolution. Nothing unvalidated is ever served.
const SITE_CONFIG_TTL: Duration = CANONICAL_ROOT_TTL;

/// Hard cap on [`Router::site_roots_cache`] entries.
///
/// Unlike [`CANONICAL_SCRIPT_CACHE_MAX`], the key here is not client-driven: an
/// entry is only ever created for a canonical site key that resolved to a real
/// directory under `sites_dir`, so the map is bounded by the fleet the operator
/// deployed. The cap is defence in depth against a `sites_dir` with a pathological
/// number of entries; past it, resolution simply happens per request.
const SITE_ROOTS_CACHE_MAX: usize = 4096;

thread_local! {
    /// Whether *this* PHP execution thread has written a per-site
    /// `auto_prepend_file` INI directive that it has not since cleared.
    ///
    /// Set and read only on an execution-pool thread, inside the same closure
    /// that calls `PhpRuntime::set_request_ini` — so it tracks exactly the
    /// thread whose PHP context the directive lives in. See the clearing logic
    /// in [`Router::handle_php`] for why the clear is conditional rather than
    /// unconditional.
    static WROTE_SITE_PREPEND: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A resolved [`SiteRoots`] plus when it was resolved, for [`SITE_CONFIG_TTL`].
struct CachedSiteRoots {
    roots: SiteRoots,
    resolved_at: Instant,
}

/// Resolve one vhost's [`SiteRoots`] from its operator-supplied override file.
///
/// `overrides_dir` is `[server] site_overrides_dir` — a directory outside
/// `sites_dir`, so no tenant can write it (see [`crate::site_overrides`] for why
/// that placement is the whole design).
///
/// An **absent** file resolves to "serve the container", the behaviour that
/// predates this mechanism. A file that exists but cannot be honoured —
/// unreadable, malformed, or declaring a `document_root` that escapes its
/// container — does **not**: it sets [`SiteRoots::unusable`] and the site
/// refuses to serve. Collapsing that case to "serve the container" resolved
/// *wider* than the operator asked for, which is the containment bug the
/// `unusable` field exists to fix.
///
/// Note what this function structurally cannot do: it returns a [`SiteRoots`]
/// whose `container` is the argument it was given. There is no path by which an
/// override file influences the container, and therefore none by which it
/// influences `open_basedir` — including via `auto_prepend_file`, which is
/// validated *against* the container and can only ever name a file inside it.
fn resolve_site_roots(
    container: PathBuf,
    overrides_dir: &Path,
    site_key: &str,
    prepend: crate::site_overrides::PrependSupport,
    secrets_dir: &Path,
) -> SiteRoots {
    let over =
        crate::site_overrides::load(overrides_dir, site_key, &container, prepend, secrets_dir);
    // Build the per-site access gate from the resolved `[preview_auth]` config.
    // `site_overrides` already validated the section (secret resolved, min
    // length, login_url present), so a build failure here is a belt-and-braces
    // path — and it is fail-closed: the site refuses to serve (503) rather than
    // serve the preview ungated, exactly as a broken `document_root` does.
    let (preview_gate, gate_unusable) = match &over.preview_gate {
        Some(config) => match ephpm_middleware::builtin::BuiltinModule::init::<
            ephpm_middleware_builtins::preview_gate::PreviewGate,
        >(config)
        {
            Ok(module) => (Some(std::sync::Arc::new(module)), None),
            Err(err) => {
                tracing::error!(
                    site = site_key,
                    error = %err,
                    "[preview_auth] resolved but the access gate refused to build — this site \
                     will REFUSE TO SERVE (503) rather than serve the preview ungated"
                );
                (None, Some("preview access gate could not be built"))
            }
        },
        None => (None, None),
    };
    // Compile this site's `[[rewrite]]` rules. Like `document_root`, a rule the
    // operator wrote and we cannot honour (bad regex, escaping `to`) fails this
    // ONE site closed (503) rather than silently routing without it — the same
    // fail-closed-per-site contract the rest of the override file follows. The
    // error names the offending rule in the WARN.
    let (rewrites, rewrite_unusable) = if over.rewrites.is_empty() {
        (ephpm_config::RewriteSet::default(), None)
    } else {
        match ephpm_config::rewrite::compile_rules(&over.rewrites) {
            Ok(set) => (set, None),
            Err(err) => {
                tracing::warn!(
                    site = site_key,
                    error = %err,
                    "per-site override has an invalid [[rewrite]] rule — this site will REFUSE \
                     TO SERVE (503) rather than route without a rewrite the operator declared"
                );
                (ephpm_config::RewriteSet::default(), Some("invalid [[rewrite]] rule"))
            }
        }
    };
    SiteRoots {
        document_root: over.document_root.unwrap_or_else(|| container.clone()),
        container,
        auto_prepend_file: over.auto_prepend_file,
        unusable: over.unusable.or(gate_unusable).or(rewrite_unusable),
        preview_gate,
        preview_gate_repo: over.preview_gate_repo,
        unknown_keys: over.unknown_keys,
        rewrites,
        env: over.env,
        limits: over.limits,
    }
}

/// Scan `sites_dir` for virtual host subdirectories.
///
/// Each subdirectory becomes a virtual host keyed by its name (lowercased).
/// Returns an empty map if `sites_dir` is `None`.
///
/// Per-site overrides are **not** read here — [`Router::site_roots`] owns that,
/// so the startup path and the lazy path share one implementation and one
/// freshness window. `Router::new` seeds the cache immediately afterwards, which
/// is also what produces the startup log naming every site serving from an
/// overridden root.
fn scan_sites_dir(
    sites_dir: Option<&Path>,
    default_index_files: &[String],
    default_websocket_files: &[String],
    default_fallback: &[String],
) -> HashMap<String, SiteConfig> {
    let Some(dir) = sites_dir else {
        return HashMap::new();
    };

    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) => {
            tracing::warn!(path = %dir.display(), %e, "failed to read sites_dir");
            return HashMap::new();
        }
    };

    let mut sites = HashMap::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let host = name.to_ascii_lowercase();
        tracing::info!(host = %host, path = %path.display(), "discovered virtual host");
        sites.insert(
            host,
            SiteConfig {
                container: path,
                index_files: default_index_files.to_vec(),
                websocket_files: default_websocket_files.to_vec(),
                fallback: default_fallback.to_vec(),
            },
        );
    }

    if sites.is_empty() {
        tracing::warn!(path = %dir.display(), "sites_dir is empty — no virtual hosts configured");
    } else {
        tracing::info!(count = sites.len(), "virtual hosts loaded");
    }

    sites
}

/// Unit-test teardown for a router's execution pool: drains it and waits for
/// every pool thread to retire when the owning [`Router`] is dropped.
///
/// `serve()` drains the pool and waits for every thread to release its TSRM
/// slot before PHP teardown; a test router never runs `serve()`, so without
/// this its pool threads outlive the test. In a PHP-linked build they are real
/// PHP threads, and a short test returns while they are still inside
/// `ts_resource()` / `php_request_startup()`. The test binary's `exit()` then
/// runs libphp's and OpenSSL's atexit teardown under them, and the process
/// died with SIGSEGV after the test had already reported `ok` (~30 router
/// tests, every linked run). A field rather than `impl Drop for Router`
/// because `Router::share` moves fields out with struct-update syntax.
#[cfg(test)]
struct TestPoolReaper(Arc<crate::fpm_pool::FpmPool>);

#[cfg(test)]
impl Drop for TestPoolReaper {
    fn drop(&mut self) {
        self.0.drain();
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.0.live_count() != 0 {
            if Instant::now() >= deadline {
                // Bounded so a wedged thread fails loudly instead of hanging
                // the test binary; never panic while already unwinding.
                assert!(std::thread::panicking(), "test router's fpm pool threads never retired");
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

impl Router {
    /// Build the router.
    ///
    /// `multi_tenant_kv` must be the process-wide instance created by
    /// `start_kv_service` — the same handle the RESP listener is given. The
    /// router does **not** create its own: a `MultiTenantStore` owns the
    /// hostname → `Arc<Store>` map that defines a vhost's keyspace, so a
    /// second instance would give the PHP path a different set of stores than
    /// RESP clients get for the same hostnames. Pass `None` when
    /// `[server] sites_dir` is unset (single-site mode, where every request
    /// uses `store` directly) or in tests that never exercise per-vhost KV.
    #[must_use]
    pub fn new(
        config: &Config,
        store: Arc<Store>,
        multi_tenant_kv: Option<ephpm_kv::multi_tenant::MultiTenantStore>,
        metrics_handle: Option<metrics_exporter_prometheus::PrometheusHandle>,
        limiter: Option<Arc<crate::rate_limit::Limiter>>,
        file_cache: Option<Arc<crate::file_cache::FileCache>>,
        worker_pool: Option<Arc<crate::worker_pool::WorkerPool>>,
    ) -> Self {
        let port =
            config.server.listen.rsplit_once(':').and_then(|(_, p)| p.parse().ok()).unwrap_or(8080);

        let security = config.server.security.as_ref();

        let trusted_proxies: Vec<IpNet> = security
            .map(|s| s.trusted_proxies.as_slice())
            .unwrap_or_default()
            .iter()
            .filter_map(|cidr| {
                cidr.parse::<IpNet>()
                    .map_err(|e| tracing::warn!(cidr, %e, "ignoring invalid trusted_proxy"))
                    .ok()
            })
            .collect();

        let open_basedir = config.server.effective_open_basedir();
        if config.server.sites_dir.is_some() {
            // Multi-tenant deployments get isolation by default; surface the
            // resolved values so an explicit opt-out is never silent.
            tracing::info!(
                open_basedir,
                disable_shell_exec = config.server.effective_disable_shell_exec(),
                "multi-tenant security defaults resolved"
            );
            if !open_basedir {
                tracing::warn!(
                    "open_basedir explicitly disabled in multi-tenant mode — \
                     sites can read each other's files"
                );
            }
        }

        // Operator-supplied per-site overrides. `None` in single-site mode and
        // when `site_overrides_dir` is unset.
        let site_overrides_dir =
            config.server.effective_site_overrides_dir().map(Path::to_path_buf);
        // The allowlist root every per-site override `file:` target is confined
        // to. Always set (defaults to `/etc/ephpm/secrets`); only consulted when
        // an override declares a `file:` indirection.
        let site_secrets_dir = config.server.effective_site_secrets_dir().to_path_buf();
        // Never a silent no-op: the knob only acts in multi-tenant mode, and
        // `ephpm-config` has no `tracing` dependency to say so itself.
        if config.server.site_overrides_dir.is_some() && config.server.sites_dir.is_none() {
            tracing::warn!(
                "[server] site_overrides_dir is set but [server] sites_dir is not — per-site \
                 overrides only apply to virtual hosts, so this is ignored. In single-site \
                 mode point [server] document_root at the web root directly."
            );
        }

        // Scan sites_dir for virtual host directories.
        let sites = scan_sites_dir(
            config.server.sites_dir.as_deref(),
            &config.server.index_files,
            &config.server.websocket_files,
            &config.server.fallback,
        );

        // `[server.host_map]` (issue #688). `Config::validate` already refused
        // a malformed alias or target and a map without `sites_dir`; what it
        // could not know is whether each target *directory* exists, because
        // sites are discovered lazily. Say so now, per alias, so an operator
        // sees "alias → missing site" at startup instead of a 404 later. Not a
        // hard error: a provisioning daemon may create the directory after the
        // server starts, and until then the alias resolves like any unknown
        // host — the default document root with no tenant identity.
        let host_map: HashMap<String, String> = config
            .server
            .host_map
            .iter()
            .map(|(alias, target)| (ephpm_config::normalize_host_alias(alias), target.clone()))
            // Load-bearing backstop, same shape as the #397 suffix rule: the
            // target is joined onto `sites_dir`, so it must pass the allowlist
            // here too, not only in `validate()` (a Router can be built
            // without it). Cannot fire in a real server; if it does, log and
            // drop the entry rather than route a traversal.
            .filter(|(alias, target)| {
                let ok = is_valid_site_key(target) && is_valid_site_key(alias);
                if !ok {
                    tracing::error!(
                        alias,
                        site = %target,
                        "[server.host_map] entry is not a valid alias/site-key pair after \
                         validate() passed — dropping it (this is a bug)"
                    );
                }
                ok
            })
            .collect();
        for (alias, target) in &host_map {
            let known = sites.contains_key(target)
                || config.server.sites_dir.as_deref().is_some_and(|d| d.join(target).is_dir());
            if known {
                tracing::info!(alias, site = %target, "[server.host_map] host alias active");
            } else {
                tracing::warn!(
                    alias,
                    site = %target,
                    sites_dir = ?config.server.sites_dir,
                    "[server.host_map] alias maps to a site with no directory under sites_dir \
                     — until that directory exists the alias serves the default document root \
                     with no tenant identity (no per-site database, credentials or KV keyspace)"
                );
            }
        }

        // The dedicated per-request PHP thread pool (`mode = "per_request"`).
        // The pool size IS the concurrency cap — capping PHP execution here
        // never caps tokio's blocking pool, so static-file serving and other
        // blocking work cannot be starved by slow PHP scripts. `None` in
        // worker mode, where the persistent worker pool (spawned in `serve()`)
        // owns concurrency instead — the two pools can never both be active.
        let fpm_pool = if config.php.is_worker_mode() {
            None
        } else {
            let (thread_count, source) = config.php.effective_concurrency_with_source();
            let queue_depth = config.php.effective_queue_depth();
            crate::log_concurrency_source(thread_count, source);
            Some(crate::fpm_pool::FpmPool::spawn(thread_count, queue_depth, config.php.admission))
        };

        // Multi-tenant iff a sites_dir is configured or vhost directories were
        // found. Resolved once here so the WebSocket scope derivation in
        // `site_identities` is a field read, not a re-scan.
        let multi_site = config.server.sites_dir.is_some() || !sites.is_empty();

        // Whether a per-site `auto_prepend_file` can run (per-request mode only);
        // also the mode the per-site override loader needs. Computed once and
        // reused by the `prepend_support` field below.
        let prepend_support = if config.php.is_worker_mode() {
            crate::site_overrides::PrependSupport::NoWorkerMode
        } else {
            crate::site_overrides::PrependSupport::Yes
        };

        // Per-tenant PHP concurrency fairness (F-DoS-1). Only meaningful in
        // per-request multi-tenant mode: it needs the per-request pool to gate
        // pool admission AND a resolved per-request site key so there are
        // distinct tenants to be fair between. Single-site and worker
        // deployments get `None`, so the gate is skipped and the uncontended
        // path is byte-for-byte unchanged.
        let site_admission = if let Some(pool) = fpm_pool.clone().filter(|_| multi_site) {
            let capacity = config.php.effective_concurrency();
            // Divide the default ceiling among the configured vhosts so a tenant
            // controlling several of them cannot default its way to the whole box.
            let known_sites = sites.len().max(1);
            // Bound each site's parked-waiter set at the pool's queue depth, so a
            // tenant cannot grow an unbounded wait queue at the gate.
            let max_waiters = config.php.effective_queue_depth();
            // The borrow decision reads live serving capacity, not the static
            // size, so a hung-thread storm cannot admit a borrow into a thread
            // that cannot serve it.
            let serving: crate::site_admission::ServingFn = {
                let pool = Arc::clone(&pool);
                Arc::new(move || pool.serving_threads())
            };
            let controller = crate::site_admission::SiteAdmission::new_with_serving(
                capacity,
                known_sites,
                serving,
                config.php.per_site_max_concurrency,
                config.php.per_site_reserved,
                max_waiters,
            );
            // Pre-register every known vhost's resolved limits so a reservation is
            // honoured from the FIRST request, not only after the site is first
            // seen (findings F-DoS-1 / review P3). Reads each override once at
            // startup; sites without one take the global defaults.
            if let Some(dir) = site_overrides_dir.as_deref() {
                for (key, site) in &sites {
                    let over = crate::site_overrides::load(
                        dir,
                        key,
                        &site.container,
                        prepend_support,
                        config.server.effective_site_secrets_dir(),
                    );
                    let requested =
                        over.limits.reserved_concurrency.unwrap_or(config.php.per_site_reserved);
                    let limits = controller.resolve_limits(
                        over.limits.max_concurrency,
                        over.limits.reserved_concurrency,
                    );
                    if controller.register_site(key, requested, limits) {
                        tracing::warn!(
                            site = %key,
                            requested_reserved = requested,
                            effective_reserved = limits.reserved,
                            ceiling = limits.max,
                            "per-site [limits] reserved_concurrency exceeds the site's ceiling and \
                             was clamped down to it (F-DoS-1)"
                        );
                    }
                }
            } else {
                for key in sites.keys() {
                    let limits = controller.resolve_limits(None, None);
                    controller.register_site(key, config.php.per_site_reserved, limits);
                }
            }
            tracing::info!(
                capacity,
                known_sites,
                default_max = controller.default_max(),
                default_reserved = config.php.per_site_reserved.min(controller.default_max()),
                max_waiters,
                "per-site PHP concurrency fairness enabled (F-DoS-1)"
            );
            Some(controller)
        } else {
            if config.php.per_site_max_concurrency != 0 || config.php.per_site_reserved != 0 {
                tracing::warn!(
                    "[php] per_site_max_concurrency / per_site_reserved are set but INERT here: \
                     per-site concurrency fairness applies only to per-request multi-tenant mode \
                     (requires [server] sites_dir and [php] mode = \"per_request\")"
                );
            }
            None
        };

        let router = Self {
            document_root: config.server.document_root.clone(),
            sites,
            multi_site,
            websocket: None,
            proxy: crate::proxy::ProxyEngine::new(&config.server.proxy),
            self_weak: std::sync::Weak::new(),
            websocket_files: config.server.websocket_files.clone(),
            sites_dir: config.server.sites_dir.clone(),
            site_overrides_dir,
            site_secrets_dir,
            prepend_support,
            site_roots_cache: dashmap::DashMap::new(),
            sites_domain_suffix: config
                .server
                .sites_domain_suffix
                .as_ref()
                .map(|s| s.to_ascii_lowercase()),
            host_map,
            index_files: config.server.index_files.clone(),
            fallback: config.server.fallback.clone(),
            // `Config::validate` already compiled these and refused startup on a
            // bad rule, so this re-compile cannot fail in a real server. If it
            // somehow does (a Router built in a test without validate()), log
            // and fall back to no rules rather than route — an empty set is a
            // safe passthrough.
            server_rewrites: ephpm_config::rewrite::compile_rules(&config.server.rewrite)
                .unwrap_or_else(|e| {
                    tracing::error!(error = %e, "[server] rewrite rules failed to compile after \
                         validate() passed — routing without them (this is a bug)");
                    ephpm_config::RewriteSet::default()
                }),
            server_port: port,
            max_body_size: config.server.request.max_body_size,
            middleware_body_limit: config.server.request.middleware_body_limit,
            compression: CompressionSettings {
                enabled: config.server.response.compression,
                level: config.server.response.compression_level,
                min_size: config.server.response.compression_min_size,
                streaming: StreamingCompression::parse(
                    &config.server.response.compression_streaming,
                )
                .unwrap_or_else(|| {
                    tracing::warn!(
                        value = %config.server.response.compression_streaming,
                        "unknown [server.response] compression_streaming value \
                         (expected \"off\", \"sse\", or \"all\") — falling back to \"off\""
                    );
                    StreamingCompression::Off
                }),
            },
            hidden_files: config.server.static_files.hidden_files.clone(),
            deploy_manifests: DeployManifestMode::parse(
                &config.server.static_files.deploy_manifests,
            )
            .unwrap_or_else(|| {
                tracing::warn!(
                    value = %config.server.static_files.deploy_manifests,
                    "unknown [server.static] deploy_manifests value (expected \"deny\", \
                     \"ignore\", or \"allow\") — falling back to \"deny\""
                );
                DeployManifestMode::Deny
            }),
            cache_control: config.server.static_files.cache_control.clone(),
            etag: config.server.static_files.etag,
            request_timeout: Duration::from_secs(config.server.timeouts.request),
            trusted_proxies,
            blocked_paths: security
                .map(|s| s.blocked_paths.as_slice())
                .unwrap_or_default()
                .iter()
                .map(|p| CompiledGlob::compile(p))
                .collect(),
            allowed_php_paths: security
                .map(|s| s.allowed_php_paths.as_slice())
                .unwrap_or_default()
                .iter()
                .map(|p| CompiledGlob::compile(p))
                .collect(),
            trusted_hosts: config
                .server
                .request
                .trusted_hosts
                .iter()
                .map(|h| h.to_ascii_lowercase().into_boxed_str())
                .collect(),
            response_headers: config
                .server
                .response
                .headers
                .iter()
                .filter_map(|[k, v]| {
                    match (
                        hyper::header::HeaderName::from_bytes(k.as_bytes()),
                        hyper::header::HeaderValue::from_str(v),
                    ) {
                        (Ok(name), Ok(value)) => Some((name, value)),
                        _ => {
                            tracing::warn!(
                                header = %k,
                                "[server.response] headers entry is not a valid HTTP header — skipped at startup"
                            );
                            None
                        }
                    }
                })
                .collect(),
            // Filled in by `with_alt_svc` once the QUIC endpoint has bound.
            alt_svc: None,
            open_basedir,
            // Per-request tenant-key gate must be true whenever a per-site DB
            // context exists — the single-node per-site path OR the per-site
            // *clustered* path (`is_per_site_sqlite` excludes clustered configs
            // by construction, so it alone would leave every clustered request
            // with `db = None` → "no per-site database context").
            per_site_db: crate::is_per_site_sqlite(config, config.cluster.enabled)
                || crate::is_per_site_clustered(config, config.cluster.enabled),
            multi_tenant_kv,
            store,
            php_etag_cache_config: config.server.php_etag_cache.clone(),
            metrics_handle,
            metrics_path: config.server.metrics.path.clone(),
            // Multi-site requires a credential by default (fail closed);
            // `serve` lifts it for `ephpm dev` via `with_dev_mode_access`.
            metrics_access: crate::internal_access::InternalAccess::new(
                "[server.metrics]",
                &config.server.metrics.allow,
                &config.server.metrics.deny,
                config.server.metrics.token.as_deref(),
                config.server.sites_dir.is_some(),
            ),
            diagnostics_access: crate::internal_access::InternalAccess::new(
                "[server.diagnostics]",
                &config.server.diagnostics.allow,
                &config.server.diagnostics.deny,
                config.server.diagnostics.token.as_deref(),
                config.server.sites_dir.is_some(),
            ),
            kv_snapshot_control_access: crate::internal_access::InternalAccess::credential_always(
                "[server.diagnostics]",
                &config.server.diagnostics.allow,
                &config.server.diagnostics.deny,
                config.server.diagnostics.token.as_deref(),
                "this endpoint changes the live KV store (a snapshot save or load), so it is \
                 served only with a credential, on every node.",
            ),
            cron_control_access: crate::internal_access::InternalAccess::credential_always(
                "[server.diagnostics]",
                &config.server.diagnostics.allow,
                &config.server.diagnostics.deny,
                config.server.diagnostics.token.as_deref(),
                "this endpoint runs a command (triggers a cron job), so it is served only with \
                 a credential, on every node.",
            ),
            internal_on_main: config.server.metrics.listen.is_none(),
            limiter,
            preview: config.server.preview,
            file_cache,
            kv_secret: config.kv.secret.clone(),
            kv_listen: config.kv.redis_compat.listen.clone(),
            kv_redis_compat_enabled: config.kv.redis_compat.enabled,
            db_env_vars: build_db_env_vars(config),
            // Wired by `serve()` via `with_per_site_db_wire` only if the
            // multi-tenant wire listener actually starts. Left `None` here so
            // a router built without it injects no DB credentials at all
            // rather than credentials nothing is listening for.
            per_site_db_wire: None,
            // Prefer the explicit `[cluster] node_id`; `serve()` overrides this
            // via `with_node_id` with the effective gossip id once clustering
            // is up (that id is auto-derived per node when config leaves it
            // empty). Empty config value => None so PHP sees no key here.
            node_id: {
                let id = config.cluster.node_id.trim();
                if id.is_empty() { None } else { Some(id.to_string()) }
            },
            worker_pool,
            // Wired by `serve()` via `with_debug_lane` (worker mode + xdebug).
            debug_lane: None,
            #[cfg(test)]
            _pool_reaper: fpm_pool.clone().map(TestPoolReaper),
            fpm_pool,
            site_admission,
            // Wired by `serve()` via `with_tenant_ebpf` only when
            // `[server.tenant_network] ebpf_policy = true` (Linux multi-tenant).
            // `None` here => no per-request tagging, zero cost.
            tenant_ebpf: None,
            unix_fence_policy: config.server.tenant_network.unix_socket_policy.clone(),
            overload_policy: config.effective_overload(),
            shed_after: Duration::from_millis(config.php.shed_after_ms),
            worker_stream_threshold: config.php.worker.stream_threshold,
            middleware_chain: None,
            opcache_watcher: {
                let enabled = config.opcache.effective_cluster_invalidation(config.cluster.enabled);
                if enabled && config.php.is_worker_mode() {
                    // Never a silent no-op: worker-mode wiring is a future
                    // phase, so surface it at startup instead.
                    tracing::warn!(
                        "[opcache] cluster_invalidation is enabled but [php] mode = \
                         \"worker\" — Phase 1 of OPcache clustering wires the watcher on \
                         the fpm dispatch path only. Worker-mode invalidation is planned; \
                         see site/content/roadmap/opcache-clustering.md."
                    );
                } else if enabled {
                    tracing::info!(
                        cluster_enabled = config.cluster.enabled,
                        "[opcache] cluster_invalidation enabled — watching opcache:version:<vhost>"
                    );
                }
                crate::opcache::OpcacheWatcher::new(enabled)
            },
            unknown_site_cache: dashmap::DashMap::new(),
            ensured_vhost_dirs: dashmap::DashSet::new(),
            kv_site_password_cache: dashmap::DashMap::new(),
            per_site_db_password_cache: dashmap::DashMap::new(),
            canonical_roots: dashmap::DashMap::new(),
            canonical_scripts: dashmap::DashMap::new(),
            canonical_scripts_swept: std::sync::Mutex::new(Instant::now()),
            ingest_strip_headers: build_ingest_strip_headers(&config.middleware),
            db_health: None,
            request_log: None,
            access_log_enabled: false,
            // Default: this node is a writable SQLite target (standalone /
            // non-clustered). Clustered-SQLite mode replaces this with the
            // election's shared view via `with_primary_view`.
            primary_view: Arc::new(AtomicBool::new(true)),
            kv_snapshot: None,
            db_backup: None,
            cron: None,
        };

        // Read every known site's override once, now: it seeds the cache (so the
        // first request to each vhost does not pay the read) and it produces the
        // startup log naming the sites that serve from an overridden root.
        // Lazily discovered sites log the same line on first resolution.
        router.seed_site_roots();
        router
    }

    /// Resolve and cache the override for every startup-scanned site, then name
    /// the ones that moved in a single log line.
    ///
    /// Operators need to see, without making a request, which overrides are in
    /// effect and where they point. An override that names a directory which
    /// does not exist presents as a 404 with no other symptom, and "check
    /// whether the provisioning daemon wrote the override" is not an obvious
    /// first hypothesis.
    fn seed_site_roots(&self) {
        if self.site_overrides_dir.is_none() || self.sites.is_empty() {
            return;
        }
        let mut declared: Vec<String> = Vec::new();
        let mut prepends: Vec<String> = Vec::new();
        let mut unusable: Vec<String> = Vec::new();
        // Collect keys first: `site_roots` takes its own map guards, and holding
        // an iteration guard over `self.sites` across that is fine (different
        // map), but the borrow of `site.container` is not — clone the pairs.
        let scanned: Vec<(String, PathBuf)> =
            self.sites.iter().map(|(host, site)| (host.clone(), site.container.clone())).collect();
        for (host, container) in scanned {
            let roots = self.site_roots(&host, container);
            if roots.declared() {
                declared.push(format!("{host} -> {}", roots.document_root.display()));
            }
            if let Some(prepend) = &roots.auto_prepend_file {
                prepends.push(format!("{host} -> {}", prepend.display()));
            }
            if let Some(reason) = roots.unusable {
                unusable.push(format!("{host} ({reason})"));
            }
        }
        // The last fail-open case, and the only one that cannot be fixed by
        // failing closed: an override file named for no known vhost is never
        // read at all, so the site it was meant for serves its whole container
        // with no error anywhere. ePHPm cannot 503 a site whose file it never
        // opens — "no file" is the legitimate default — but it can say the
        // file is there and being ignored, which is the actionable half.
        //
        // Startup only, and a *name* mismatch is the whole signal: a daemon
        // that derives the filename from a different identifier than the vhost
        // directory produces a fleet that silently ignores every override it
        // writes. Lazily-discovered vhosts are not known yet at this point, so
        // the message says so rather than claiming the file is garbage.
        self.warn_about_orphaned_overrides();

        // Loudest of the three, and at startup: a site in this state serves
        // nothing at all, and the operator should find out from the boot log
        // rather than from a 503.
        if !unusable.is_empty() {
            unusable.sort_unstable();
            tracing::error!(
                overrides_dir = %self.site_overrides_dir.as_deref().unwrap_or(Path::new("")).display(),
                count = unusable.len(),
                sites = %unusable.join("; "),
                "per-site overrides that cannot be honoured — these vhosts REFUSE TO SERVE (503) \
                 rather than fall back to serving their whole container, which would publish the \
                 files the override exists to hide. Fix or remove the file"
            );
        }
        if !declared.is_empty() {
            declared.sort_unstable();
            tracing::info!(
                overrides_dir = %self.site_overrides_dir.as_deref().unwrap_or(Path::new("")).display(),
                count = declared.len(),
                sites = %declared.join("; "),
                "per-site document root overrides applied — these vhosts serve from a \
                 subdirectory of their site container; open_basedir still resolves to the \
                 container, so PHP can require from above the web root"
            );
        }
        // Named separately and at INFO for the same reason the roots are: a
        // prepend that silently did not run presents only as "the app behaves
        // as if the deployment injected nothing", with no other symptom.
        if !prepends.is_empty() {
            prepends.sort_unstable();
            tracing::info!(
                overrides_dir = %self.site_overrides_dir.as_deref().unwrap_or(Path::new("")).display(),
                count = prepends.len(),
                sites = %prepends.join("; "),
                "per-site auto_prepend_file overrides applied — these vhosts execute the named \
                 file before every PHP request; each file is inside its own site container, so \
                 it has exactly the reach that tenant's own index.php has"
            );
        }
    }

    /// Name any `<key>.toml` in the overrides directory that matches no vhost
    /// discovered at startup.
    ///
    /// The filename must be the **canonical site key** — the same string that
    /// names the vhost directory. A daemon that derives it from a different
    /// identifier writes files ePHPm never opens, and the symptom is a site
    /// quietly serving its whole checkout with nothing in any log. That is the
    /// one override failure that cannot be made to fail closed (a site with no
    /// file is legitimately serving its container), so naming the stray file is
    /// the only thing left to do about it.
    ///
    /// Runs once, at startup. A directory that cannot be listed is not an
    /// error — this is a diagnostic, not a gate.
    fn warn_about_orphaned_overrides(&self) {
        let orphans = self.orphaned_override_stems();
        if orphans.is_empty() {
            return;
        }
        let dir = self.site_overrides_dir.as_deref().unwrap_or(Path::new(""));
        tracing::warn!(
            overrides_dir = %dir.display(),
            count = orphans.len(),
            files = %orphans.join(", "),
            "per-site override files that match no virtual host discovered at startup — these \
             are NOT being read, and any site they were meant for is serving its whole \
             container. The filename must be the canonical site key (the vhost directory name). \
             Harmless if the vhost is created later and discovered lazily, or if these are \
             leftovers from torn-down sites"
        );
    }

    /// The `<stem>` of every `*.toml` in the overrides directory that matches no
    /// vhost known at startup, sorted.
    ///
    /// Split out from [`Router::warn_about_orphaned_overrides`] so the
    /// classification — which files count as orphaned — is assertable rather
    /// than only observable in a log line. Empty when the mechanism is off or
    /// the directory cannot be listed.
    fn orphaned_override_stems(&self) -> Vec<String> {
        let Some(dir) = self.site_overrides_dir.as_deref() else {
            return Vec::new();
        };
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut orphans: Vec<String> = entries
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|ext| ext.eq_ignore_ascii_case("toml")))
            .filter_map(|e| e.path().file_stem()?.to_str().map(str::to_ascii_lowercase))
            .filter(|stem| !self.sites.contains_key(stem))
            .collect();
        orphans.sort_unstable();
        orphans
    }

    /// This vhost's [`SiteRoots`], reading its override file at most once per
    /// [`SITE_CONFIG_TTL`].
    ///
    /// The single resolution point for both discovery paths. `container` is
    /// always a directory ePHPm chose (a child of `sites_dir`); an override can
    /// only narrow `document_root` within it, never touch `container`.
    fn site_roots(&self, site_key: &str, container: PathBuf) -> SiteRoots {
        let Some(overrides_dir) = self.site_overrides_dir.as_deref() else {
            return SiteRoots::flat(container);
        };

        if let Some(hit) = self.site_roots_cache.get(site_key)
            && hit.resolved_at.elapsed() < SITE_CONFIG_TTL
            // Guard against a container that changed under a stable key (a
            // reconfigured `sites_dir`): the cached roots must still describe
            // the directory we were asked about.
            && hit.roots.container == container
        {
            return hit.roots.clone();
        }

        let roots = resolve_site_roots(
            container,
            overrides_dir,
            site_key,
            self.prepend_support,
            &self.site_secrets_dir,
        );

        // Everything below logs a *transition* rather than every re-read: once
        // when a site first resolves to something, and again whenever it
        // changes. A 2s TTL means the unconditional version would emit a line
        // every two seconds per site, forever.

        // An override naming keys this build does not implement is an operator
        // instruction that is not happening, so it is reported at WARN. #463's
        // complaint was the `debug` line nobody reads — but a WARN every two
        // seconds per site, forever, would be the same failure with extra
        // steps, so it is gated on the key set actually changing.
        let previously_unknown =
            self.site_roots_cache.get(site_key).map(|hit| hit.roots.unknown_keys.clone());
        if previously_unknown.as_ref() != Some(&roots.unknown_keys)
            && !roots.unknown_keys.is_empty()
        {
            tracing::warn!(
                path = %overrides_dir.join(format!("{site_key}.toml")).display(),
                site = site_key,
                keys = %roots.unknown_keys.join(", "),
                did_you_mean = %crate::site_overrides::did_you_mean(&roots.unknown_keys)
                    .unwrap_or_else(|| "-".to_string()),
                understood = %crate::site_overrides::understood_keys(),
                "per-site override declares keys this ePHPm does not understand — they are \
                 IGNORED, so whatever behaviour they were meant to produce is not happening"
            );
        }

        let previous_prepend =
            self.site_roots_cache.get(site_key).map(|hit| hit.roots.auto_prepend_file.clone());
        if let Some(previous_prepend) = previous_prepend
            && previous_prepend != roots.auto_prepend_file
        {
            match &roots.auto_prepend_file {
                Some(script) => tracing::info!(
                    site = site_key,
                    auto_prepend_file = %script.display(),
                    "per-site auto_prepend_file override changed — this file now runs before \
                     every PHP request for this vhost"
                ),
                None => tracing::info!(
                    site = site_key,
                    "per-site auto_prepend_file override removed — no file is prepended"
                ),
            }
        }

        let previous =
            self.site_roots_cache.get(site_key).map(|hit| hit.roots.document_root.clone());
        if previous.as_ref() != Some(&roots.document_root) {
            if roots.declared() {
                tracing::info!(
                    site = site_key,
                    container = %roots.container.display(),
                    document_root = %roots.document_root.display(),
                    "site serves from an overridden document root"
                );
            } else if previous.is_some() {
                tracing::info!(
                    site = site_key,
                    container = %roots.container.display(),
                    "per-site document root override removed — serving the site container"
                );
            }
        }

        // Only grow the map up to the cap; past it, resolve per request rather
        // than let a pathological `sites_dir` grow it without bound. Existing
        // keys are always refreshed so a cached entry cannot go stale forever.
        if self.site_roots_cache.len() < SITE_ROOTS_CACHE_MAX
            || self.site_roots_cache.contains_key(site_key)
        {
            self.site_roots_cache.insert(
                site_key.to_string(),
                CachedSiteRoots { roots: roots.clone(), resolved_at: Instant::now() },
            );
        }
        roots
    }

    /// Attach (or leave off) the request-timeline ring buffer resolved in
    /// `serve()`. Kept out of `new()`'s signature so its existing call sites
    /// stay unchanged; `None` keeps the timeline disabled.
    #[must_use]
    pub(crate) fn with_request_log(
        mut self,
        request_log: Option<Arc<crate::timeline::RequestLog>>,
    ) -> Self {
        self.request_log = request_log;
        self
    }

    /// Enable per-request access logging when `[server.logging] access` names
    /// a file. Kept out of `new()`'s signature so existing call sites stay
    /// unchanged; `false` (the default) leaves the capture off.
    #[must_use]
    pub(crate) fn with_access_log(mut self, enabled: bool) -> Self {
        self.access_log_enabled = enabled;
        self
    }

    /// Canonicalized form of a site's document root, cached with a short
    /// TTL ([`CANONICAL_ROOT_TTL`]). The TTL matters: `canonicalize()`
    /// resolves symlinks, and atomic-deploy layouts (docroot → symlink →
    /// `releases/N`) flip that symlink on deploy — a permanent cache would
    /// keep serving the old release. Returns `None` when the root does not
    /// exist — the caller treats that as 404, matching the previous
    /// per-request `canonicalize()` behavior.
    fn canonical_root(&self, root: &Path) -> Option<PathBuf> {
        if let Some(hit) = self.canonical_roots.get(root) {
            let (canon, resolved_at) = hit.value();
            if resolved_at.elapsed() < CANONICAL_ROOT_TTL {
                return Some(canon.clone());
            }
        }
        let canon = root.canonicalize().ok()?;
        self.canonical_roots.insert(root.to_path_buf(), (canon.clone(), Instant::now()));
        Some(canon)
    }

    /// Canonicalize a site's document root and re-assert, on **every** resolve,
    /// that it still lies within the site container.
    ///
    /// This is the containment re-check for #394. [`crate::site_overrides`]'s
    /// `validate_declared_root` checks `starts_with(container)` exactly once,
    /// when the override file is read, but the resolved `document_root` is
    /// dereferenced live and cached by value: a tenant can pass validation with
    /// a real `web/` directory and then, post-boot, replace it with a symlink
    /// out of its container (`rmdir web; symlink('/', 'web')` — PHP's
    /// `symlink()` only `open_basedir`-checks the link, never its target). The
    /// next `canonicalize()` follows the symlink out, and the **static path has
    /// no `open_basedir` backstop** — [`static_files::serve_file`]'s only
    /// boundary is the root this returns. So containment is recomputed here,
    /// against the container (which is never override-controlled), every time —
    /// not trusted from load time and not cached as a verdict.
    ///
    /// Fails **closed**: returns `None` when the document root cannot be
    /// resolved, or when it has escaped its container. The static caller turns
    /// `None` into a 404 and the PHP caller into a 403 — the escaped path is
    /// never served. When no override moved the web root
    /// (`document_root == container`) containment holds by construction and the
    /// second `canonicalize` is skipped, so every non-override site and
    /// single-site mode pays nothing new.
    ///
    /// Both sides come from [`Router::canonical_root`], i.e. both from
    /// `canonicalize()`, so on Windows they share the same `\\?\` verbatim form
    /// and `starts_with` compares like with like — a verbatim/non-verbatim
    /// mismatch would itself be a bypass.
    fn contained_canonical_root(&self, roots: &SiteRoots) -> Option<PathBuf> {
        let canonical_root = self.canonical_root(&roots.document_root)?;

        // No override in effect: the document root IS the container, so
        // containment is definitional. The hot path — every site without an
        // override file, and single-site mode.
        if roots.document_root == roots.container {
            return Some(canonical_root);
        }

        // An override moved the web root. The container is operator-chosen and
        // cannot be swapped by the tenant, so its canonical form is the
        // trustworthy boundary to re-check against.
        let Some(canonical_container) = self.canonical_root(&roots.container) else {
            tracing::warn!(
                document_root = %roots.document_root.display(),
                container = %roots.container.display(),
                "per-site container did not resolve — refusing the overridden document root"
            );
            return None;
        };
        if !canonical_root.starts_with(&canonical_container) {
            tracing::warn!(
                document_root = %roots.document_root.display(),
                resolved = %canonical_root.display(),
                container = %canonical_container.display(),
                "per-site document root escaped its container after validation \
                 (symlink swap) — refusing (404/403), not serving the escaped path"
            );
            return None;
        }
        Some(canonical_root)
    }

    /// Require a resolved PHP script to live inside its site's document root.
    ///
    /// The static branch gets this for free from `static_files::serve_file`,
    /// which canonicalizes the file and checks
    /// `starts_with(canonical_root)`. The PHP branch had only
    /// [`Router::is_php_allowed`], a URI *prefix* test that cannot see
    /// symlinks or dot segments — so a script reachable through a symlink
    /// pointing out of the docroot executed anyway, which under `sites_dir`
    /// vhosting is cross-tenant code execution.
    ///
    /// Both sides are cached: the root through
    /// [`Router::contained_canonical_root`], the script through
    /// [`Router::canonical_scripts`]. `canonicalize()` is a `realpath()` walk —
    /// one `lstat` per path component, so an O(path-depth) burst of syscalls —
    /// and paying it uncached on every PHP request would undo the same syscall
    /// the docroot cache was added to remove. What is *not* cached is the
    /// decision: `contained_canonical_root` re-asserts the root is inside the
    /// container (fix for #394), and the `starts_with(canonical_root)`
    /// comparison below runs on every request against the root resolved for
    /// that request, so a cache entry can only ever save work, never grant
    /// reach.
    fn php_script_contained(&self, fs_path: &Path, roots: &SiteRoots) -> bool {
        let Some(canonical_root) = self.contained_canonical_root(roots) else {
            return false;
        };

        if let Some(cached) = self.cached_script_contained(fs_path, &canonical_root) {
            if !cached {
                Self::warn_traversal(fs_path, &canonical_root);
            }
            return cached;
        }

        let Ok(canonical_script) = fs_path.canonicalize() else {
            return false;
        };
        if !canonical_script.starts_with(&canonical_root) {
            Self::warn_traversal(fs_path, &canonical_root);
            return false;
        }
        // Only in-docroot resolutions are worth remembering. A script that
        // resolved outside is an attack or a misconfiguration: it gets a 403
        // either way, it does not need to be fast, and keeping it out means
        // attacker-shaped paths cannot crowd real entry points out of a
        // bounded cache quite as easily.
        self.remember_canonical_script(fs_path, canonical_script);
        true
    }

    /// Test helper: containment against a flat site (`document_root ==
    /// container`, the no-override shape), so the script-containment suite reads
    /// `(script, root)` without constructing a [`SiteRoots`] each time.
    #[cfg(test)]
    fn php_script_contained_flat(&self, fs_path: &Path, root: &Path) -> bool {
        self.php_script_contained(fs_path, &SiteRoots::flat(root.to_path_buf()))
    }

    /// Single place the containment failure is logged, so the cached and
    /// uncached branches of [`Router::php_script_contained`] cannot drift.
    fn warn_traversal(fs_path: &Path, canonical_root: &Path) {
        tracing::warn!(
            path = %fs_path.display(),
            root = %canonical_root.display(),
            "PHP path traversal attempt blocked"
        );
    }

    /// Containment answer from [`Router::canonical_scripts`] alone, or `None`
    /// when there is no entry or the entry is older than
    /// [`CANONICAL_SCRIPT_TTL`].
    ///
    /// The comparison happens here, under the map guard, for two reasons: it
    /// avoids cloning the cached `PathBuf` onto the hot path, and it makes it
    /// structurally impossible to cache the verdict — `canonical_root` is an
    /// argument, so the answer is always recomputed for the caller's root.
    fn cached_script_contained(&self, fs_path: &Path, canonical_root: &Path) -> Option<bool> {
        let hit = self.canonical_scripts.get(fs_path)?;
        let (canonical_script, resolved_at) = hit.value();
        if resolved_at.elapsed() >= CANONICAL_SCRIPT_TTL {
            return None;
        }
        Some(canonical_script.starts_with(canonical_root))
    }

    /// Record a freshly resolved script path, keeping the cache under
    /// [`CANONICAL_SCRIPT_CACHE_MAX`].
    ///
    /// At the cap the cache first drops everything already past its TTL (at
    /// most once per [`CANONICAL_SCRIPT_TTL`], since that sweep is O(cache
    /// size)); if it is still full of live entries the new path is simply not
    /// remembered and the request pays the `canonicalize()` it already paid.
    /// That is deliberate: the degraded state is exactly the pre-cache
    /// behavior, so a client that floods the cache can cost the server back
    /// the optimization but can never cost it correctness or unbounded memory.
    /// No LRU, no eviction bookkeeping on the hot path.
    fn remember_canonical_script(&self, fs_path: &Path, canonical_script: PathBuf) {
        if self.canonical_scripts.len() >= CANONICAL_SCRIPT_CACHE_MAX {
            // `try_lock` rather than `lock`: if another thread is already
            // sweeping there is nothing useful to wait for, and a request
            // thread must never block here.
            let Ok(mut last_sweep) = self.canonical_scripts_swept.try_lock() else {
                return;
            };
            if last_sweep.elapsed() < CANONICAL_SCRIPT_TTL {
                return;
            }
            self.canonical_scripts.retain(|_, entry| entry.1.elapsed() < CANONICAL_SCRIPT_TTL);
            *last_sweep = Instant::now();
            if self.canonical_scripts.len() >= CANONICAL_SCRIPT_CACHE_MAX {
                return;
            }
        }
        self.canonical_scripts.insert(fs_path.to_path_buf(), (canonical_script, Instant::now()));
    }

    /// Attach the native middleware chain loaded in `serve()` at startup.
    /// Kept out of `new()`'s signature so its many existing call sites (all
    /// middleware-free) stay unchanged.
    #[must_use]
    pub fn with_middleware_chain(
        mut self,
        chain: Option<Arc<crate::middleware::MiddlewareChain>>,
    ) -> Self {
        self.middleware_chain = chain;
        self
    }

    /// The dedicated per-request execution pool, when per-request mode built
    /// one. `serve()` uses this to drain the pool on shutdown (close dispatch,
    /// wait for threads to release their TSRM slots) before PHP teardown, the
    /// same way it drains the worker pool. `None` only in worker mode.
    #[must_use]
    pub fn fpm_pool(&self) -> Option<Arc<crate::fpm_pool::FpmPool>> {
        self.fpm_pool.clone()
    }

    /// The worker-mode Xdebug debug lane, when armed. `serve()` drains it on
    /// shutdown alongside the worker pool.
    #[must_use]
    pub fn debug_lane(&self) -> Option<Arc<crate::debug_lane::DebugLane>> {
        self.debug_lane.clone()
    }

    /// Advertise an HTTP/3 endpoint via `Alt-Svc` on TLS responses.
    ///
    /// Called by `serve()` **after** the QUIC endpoint has actually bound, so
    /// ePHPm never advertises an HTTP/3 port that isn't listening — a stale
    /// `Alt-Svc` costs clients a failed connection attempt and a fallback on
    /// every request until `ma` expires.
    ///
    /// `port` is the UDP port the QUIC endpoint bound; `max_age` of 0
    /// suppresses the header (see `[server.http3] alt_svc_max_age`).
    #[must_use]
    pub fn with_alt_svc(mut self, port: u16, max_age: u64) -> Self {
        self.alt_svc = crate::http3::alt_svc_value(port, max_age).and_then(|value| {
            match hyper::header::HeaderValue::from_str(&value) {
                Ok(header) => Some(header),
                Err(err) => {
                    tracing::warn!(%err, %value, "computed Alt-Svc value is not a valid header");
                    None
                }
            }
        });
        self
    }

    /// Add the `Alt-Svc` HTTP/3 advertisement to a response.
    ///
    /// Only TLS-terminated responses get it: an `http://` origin cannot
    /// upgrade to HTTP/3 (QUIC mandates TLS), so advertising there would just
    /// be noise. Responses served *over* HTTP/3 carry it too, matching nginx
    /// and Caddy — it keeps the advertisement fresh for clients that later
    /// fall back to TCP.
    fn apply_alt_svc(&self, response: &mut Response<ServerBody>, is_tls: bool) {
        if !is_tls {
            return;
        }
        if let Some(value) = &self.alt_svc {
            response.headers_mut().insert(hyper::header::ALT_SVC, value.clone());
        }
    }

    /// Add the `X-Ephpm-Preview: 1` marker when `[server] preview = true`.
    ///
    /// Applied to EVERY response the router produces — success, 4xx/5xx,
    /// timeout 504, and both rate-limit 429s — so no path out of a preview
    /// instance can be mistaken for production. (The accept-time raw 503
    /// shed in `lib.rs` is the one exception: it is written before HTTP
    /// parsing exists.)
    fn apply_preview_marker(&self, response: &mut Response<ServerBody>) {
        if self.preview {
            response.headers_mut().insert(
                hyper::header::HeaderName::from_static("x-ephpm-preview"),
                hyper::header::HeaderValue::from_static("1"),
            );
        }
    }

    /// Wrap the finished router in the `Arc` the server shares across
    /// connections, recording the weak self-reference WebSocket sessions need.
    ///
    /// Use this instead of `Arc::new(router)`: a session task keeps dispatching
    /// PHP events long after the request that created it returned, so it needs
    /// a handle on the router that does not borrow from a request.
    /// `Arc::new_cyclic` makes that handle a construction-time guarantee rather
    /// than a step someone can forget.
    #[must_use]
    pub fn share(self) -> Arc<Self> {
        Arc::new_cyclic(|weak| Self { self_weak: weak.clone(), ..self })
    }

    /// Attach the native WebSocket runtime.
    ///
    /// `None` (the default) leaves the feature off: an upgrade request is then
    /// routed exactly like any other GET, so enabling `[server.websocket]` is
    /// the only thing that changes upgrade routing.
    #[must_use]
    pub fn with_websocket(mut self, websocket: Option<Arc<crate::websocket::WsRuntime>>) -> Self {
        self.websocket = websocket;
        self
    }

    /// Attach the per-vhost eBPF network policy handle
    /// (`[server.tenant_network] ebpf_policy`). `None` (the default) leaves the
    /// feature off and the request path untagged. `serve()` loads and attaches
    /// the programs before calling this, so a `Some` here means the kernel hooks
    /// are already live.
    #[must_use]
    pub fn with_tenant_ebpf(
        mut self,
        tenant_ebpf: Option<Arc<crate::tenant_ebpf::TenantEbpf>>,
    ) -> Self {
        self.tenant_ebpf = tenant_ebpf;
        self
    }

    /// Attach the worker-mode Xdebug debug lane. Only meaningful alongside a
    /// worker pool; a `None` leaves triggered requests on the warm pool.
    #[must_use]
    pub fn with_debug_lane(mut self, lane: Option<Arc<crate::debug_lane::DebugLane>>) -> Self {
        self.debug_lane = lane;
        self
    }

    /// Override this node's `EPHPM_NODE_ID` (injected into PHP `$_SERVER`)
    /// with the effective runtime cluster identity.
    ///
    /// `serve()` passes the running gossip node's id here so PHP sees the same
    /// distinct-per-node value the cluster uses internally -- including the
    /// auto-derived id when `[cluster] node_id` is left empty (e.g. the Kind
    /// StatefulSet, where each pod gets `<pod-name>-<rand>`). A `None` or empty
    /// argument leaves whatever `new()` derived from config untouched.
    #[must_use]
    pub fn with_node_id(mut self, node_id: Option<String>) -> Self {
        if let Some(id) = node_id {
            let id = id.trim();
            if !id.is_empty() {
                self.node_id = Some(id.to_string());
            }
        }
        self
    }

    /// Attach the SQL proxies' upstream health to the readiness probe.
    ///
    /// `serve()` builds one [`DbProxyHealth`](crate::db_health::DbProxyHealth)
    /// from config before the listeners are bound and hands the same handle
    /// to proxy startup, so `/_ephpm/ready` reports 503 until every
    /// configured proxy has reached its upstream once.
    #[must_use]
    pub fn with_db_health(mut self, db_health: Arc<crate::db_health::DbProxyHealth>) -> Self {
        self.db_health = Some(db_health);
        self
    }

    /// Share the clustered-SQLite election's "am I the primary?" view, exposed
    /// at `/_ephpm/primary` for active-passive load-balancer routing.
    ///
    /// `serve()` passes the *same* `Arc<AtomicBool>` that
    /// [`turso_cdc::start_clustered_turso_cdc`](crate::turso_cdc::start_clustered_turso_cdc)
    /// flips on every election role change, so `/_ephpm/primary` tracks the
    /// live role with a single relaxed atomic load — no lock, no await on the
    /// request path. Left unset (single-node / non-clustered), the router keeps
    /// the constant-`true` view `new()` installed, and `/_ephpm/primary`
    /// reports 200 because a standalone node is trivially writable.
    #[must_use]
    pub fn with_primary_view(mut self, primary_view: Arc<AtomicBool>) -> Self {
        self.primary_view = primary_view;
        self
    }

    /// Attach the warm-restart snapshot service so `/_ephpm/kv/snapshot` can
    /// report on it and trigger a save or load. `None` (snapshots off) makes
    /// the endpoint answer 404 naming the knob.
    #[must_use]
    pub fn with_kv_snapshot(
        mut self,
        service: Option<Arc<crate::kv_snapshot::KvSnapshotService>>,
    ) -> Self {
        self.kv_snapshot = service;
        self
    }

    /// Attach the scheduled database backup service, for the
    /// `GET /_ephpm/db/backup` status endpoint.
    #[must_use]
    pub fn with_db_backup(
        mut self,
        service: Option<Arc<crate::db_backup::DbBackupService>>,
    ) -> Self {
        self.db_backup = service;
        self
    }

    /// Attach the distributed cron scheduler, for the `GET /_ephpm/cron`
    /// status endpoint.
    #[must_use]
    pub fn with_cron(
        mut self,
        scheduler: Option<Arc<crate::cron_scheduler::CronScheduler>>,
    ) -> Self {
        self.cron = scheduler;
        self
    }

    /// `GET /_ephpm/cron` (see [`CRON_ROUTE`]): the cron status JSON, gated
    /// like `/_ephpm/requests`; `404` naming the knob when cron is off.
    fn handle_cron_status(
        &self,
        client: &crate::internal_access::Client<'_>,
    ) -> Response<ServerBody> {
        let Some(svc) = &self.cron else {
            return error_response(
                StatusCode::NOT_FOUND,
                "404 Not Found: the distributed cron scheduler is off. Enable it with \
                 [cron] enabled = true.",
            );
        };
        match self.diagnostics_access.check(client) {
            crate::internal_access::Verdict::Allow => {
                json_response_owned(StatusCode::OK, svc.status_json())
            }
            denied => self.diagnostics_access.deny_response(denied),
        }
    }

    /// `GET /_ephpm/db/backup` (see [`DB_BACKUP_ROUTE`]): the backup status
    /// JSON, gated like `/_ephpm/requests`; `404` naming the knob when
    /// backups are off.
    fn handle_db_backup_status(
        &self,
        client: &crate::internal_access::Client<'_>,
    ) -> Response<ServerBody> {
        let Some(svc) = &self.db_backup else {
            return error_response(
                StatusCode::NOT_FOUND,
                "404 Not Found: scheduled database backups are off. Enable them with \
                 [db.sqlite.backup] enabled = true (and an s3_bucket).",
            );
        };
        match self.diagnostics_access.check(client) {
            crate::internal_access::Verdict::Allow => {
                json_response_owned(StatusCode::OK, svc.status_json())
            }
            denied => self.diagnostics_access.deny_response(denied),
        }
    }

    /// `POST /_ephpm/cron/run/<name>` (see [`CRON_RUN_PREFIX`]): trigger a job
    /// now, honouring the per-tick lease unless `force`. Credential required on
    /// every node; `405` for a non-POST; `404` naming the knob when cron is off.
    async fn handle_cron_run(
        &self,
        name: &str,
        method: &hyper::Method,
        client: &crate::internal_access::Client<'_>,
        force: bool,
    ) -> Response<ServerBody> {
        let Some(svc) = &self.cron else {
            return error_response(
                StatusCode::NOT_FOUND,
                "404 Not Found: the distributed cron scheduler is off. Enable it with \
                 [cron] enabled = true.",
            );
        };
        if method != hyper::Method::POST {
            return error_response(
                StatusCode::METHOD_NOT_ALLOWED,
                "405 Method Not Allowed: trigger a job with POST /_ephpm/cron/run/<name>.",
            );
        }
        match self.cron_control_access.check(client) {
            crate::internal_access::Verdict::Allow => {
                let nodes = svc.membership().await;
                let (fired, msg) = svc.trigger_now(name, force, &nodes).await;
                json_response_owned(
                    StatusCode::OK,
                    serde_json::json!({ "fired": fired, "result": msg }).to_string(),
                )
            }
            denied => self.cron_control_access.deny_response(denied),
        }
    }

    /// Inject per-site `pdo_mysql` credentials for the multi-tenant wire
    /// listener.
    ///
    /// `serve()` calls this **only after** `start_per_site_wire` has validated
    /// and bound that address, and it passes the *same*
    /// [`SiteWireAuth`](crate::site_wire_auth::SiteWireAuth) instance the
    /// listener verifies against. That ordering is what keeps the two halves
    /// honest: the router never advertises a `DB_HOST`/`DB_PASSWORD` for an
    /// endpoint that could not be bound (that case is a fatal startup error),
    /// and the listener never sees a credential the router did not mint.
    ///
    /// Left unset, a tenant's requests carry no `DB_*` at all — a visibly
    /// absent database config, never one silently pointed at something shared.
    ///
    /// `listen` is the bound MySQL address (`host:port`) tenants connect to.
    #[must_use]
    pub fn with_per_site_db_wire(
        mut self,
        auth: crate::site_wire_auth::SiteWireAuth,
        listen: String,
    ) -> Self {
        self.per_site_db_wire = Some(PerSiteDbWire { auth, listen });
        self
    }

    /// Replace the static `DB_*` injection with one carrying the shared wire
    /// credential (finding F4).
    ///
    /// `serve()` calls this only for the shared-listener modes ([db.mysql]
    /// proxy, single-node / whole-database clustered [db.sqlite]) when
    /// authentication is required, with the credential the listener verifies
    /// against — so stock `pdo_mysql` authenticates transparently. Left unset,
    /// the router keeps whatever [`build_db_env_vars`] derived from config
    /// (the opt-out / `[db.postgres]` / per-site paths).
    #[must_use]
    pub(crate) fn with_shared_db_wire(mut self, env_vars: Vec<(String, String)>) -> Self {
        self.db_env_vars = env_vars;
        self
    }

    /// Resolve the site configuration from the `Host` header.
    ///
    /// Returns the document root, index files, and fallback chain for the
    /// matched site. Falls back to global defaults if no site matches or
    /// vhosting is disabled.
    ///
    /// Uses lazy discovery: if a host isn't in the startup-scanned registry
    /// but a matching directory exists in `sites_dir`, it is served immediately.
    /// This means new sites can be deployed without restarting ephpm.
    /// Build the per-site `DB_*` variables that point this request's PHP at
    /// its **own** database over `pdo_mysql`.
    ///
    /// # Why these are per request and not per process
    ///
    /// Single-site mode has one database and one account, so `DB_*` is
    /// config-derived once ([`build_db_env_vars`]). Multi-tenant mode gives
    /// every virtual host its own database, and therefore its own MySQL
    /// account: `DB_USER` is the site key and `DB_PASSWORD` is that site's
    /// derived password. The listener resolves a connection's database from
    /// the credential it authenticates, so injecting the wrong site's password
    /// would not cross tenants — it would simply be refused.
    ///
    /// # Why this does not leak across tenants
    ///
    /// These land in `$_SERVER`, which ePHPm rebuilds per request from a
    /// thread-local table (`ephpm_request_clear` zeroes it at the top of every
    /// request). There is no process-global `setenv`, so site B's PHP never
    /// observes the credential injected for site A.
    ///
    /// Note `getenv()` does **not** see these — ePHPm installs no
    /// `sapi_module.getenv`, deliberately: a process-global environment is
    /// shared by every worker thread and would be exactly the cross-tenant leak
    /// this design avoids. Tenants must read `$_SERVER['DB_PASSWORD']`.
    ///
    /// # One map, two deliveries
    ///
    /// The variable set comes from
    /// [`per_site_db_env_vars`](crate::site_wire_auth::per_site_db_env_vars),
    /// which `ephpm php --site` also exports into its process environment
    /// (issue #689). This method only adds the per-request pieces: the
    /// fail-closed key check and the cached password. Pinned by
    /// `site_key_agreement::request_injection_is_the_shared_db_env_map`.
    fn build_per_site_db_env_vars(&self, site_key: &str) -> Vec<(String, String)> {
        let Some(wire) = &self.per_site_db_wire else {
            return Vec::new();
        };
        // Fail closed: no key means no credential. A site that cannot be named
        // gets no DB_* variables rather than some default account.
        if site_key.is_empty() {
            return Vec::new();
        }

        // Deterministic per site, so cache it exactly as the KV path does
        // rather than recomputing an HMAC on every request.
        let password = if let Some(cached) = self.per_site_db_password_cache.get(site_key) {
            cached.clone()
        } else {
            let derived = wire.auth.password_for(site_key);
            self.per_site_db_password_cache.insert(site_key.to_string(), derived.clone());
            derived
        };

        // The map itself is shared with `ephpm php --site` (issue #689): one
        // definition, so a cron script sees exactly what a request sees.
        crate::site_wire_auth::per_site_db_env_vars(&wire.listen, site_key, &password)
    }

    /// Build `EPHPM_REDIS_*` environment variables for PHP injection.
    ///
    /// Only produces variables when all conditions are met:
    /// - `kv.redis_compat.enabled` is true
    /// - `kv.secret` is set
    /// - Multi-tenant mode is active and the request matched a vhost
    ///   (`site_key` is its canonical key; `None` for an unmatched `Host`,
    ///   which gets no credential — it has no keyspace to authenticate to)
    fn build_kv_env_vars(&self, site_key: Option<&str>) -> Vec<(String, String)> {
        let is_multi_tenant = self.multi_tenant_kv.is_some();
        let Some(ref secret) = self.kv_secret else {
            return Vec::new();
        };
        let Some(hostname) = site_key.filter(|k| !k.is_empty()) else {
            return Vec::new();
        };
        if !self.kv_redis_compat_enabled || !is_multi_tenant {
            return Vec::new();
        }

        // Per-site HMAC-SHA256 password is deterministic — cache it in a
        // DashMap keyed by site so we compute the HMAC exactly once per site
        // per process instead of on every request.
        //
        // Keys are canonical site keys, so the map is bounded by the site
        // fleet. The cap stays as defence in depth (it predates unmatched
        // hosts losing their credential, when this key was client-controlled
        // — the memory-growth half of #291): past it the HMAC is simply
        // recomputed per request, a few microseconds.
        let password = if let Some(cached) = self.kv_site_password_cache.get(hostname) {
            cached.clone()
        } else {
            let derived = ephpm_kv::auth::derive_site_password(secret, hostname);
            if self.kv_site_password_cache.len() < SITE_PASSWORD_CACHE_MAX {
                self.kv_site_password_cache.insert(hostname.to_string(), derived.clone());
            }
            derived
        };

        // Parse host:port from the listen address.
        let (host, port) = self.kv_listen.rsplit_once(':').unwrap_or(("127.0.0.1", "6379"));

        vec![
            ("EPHPM_REDIS_HOST".into(), host.into()),
            ("EPHPM_REDIS_PORT".into(), port.into()),
            ("EPHPM_REDIS_USERNAME".into(), hostname.into()),
            ("EPHPM_REDIS_PASSWORD".into(), password),
        ]
    }

    /// Resolve a request's `Host` to its virtual host: the canonical site key
    /// and everything that key selects.
    ///
    /// This is **the** host→tenant derivation. Every other per-tenant value is
    /// taken from the [`ResolvedSite`] it returns rather than re-derived from
    /// the `Host` header — see the [`ResolvedSite`] docs for why.
    fn resolve_site(&self, host: &str) -> ResolvedSite<'_> {
        if self.sites_dir.is_none() && self.sites.is_empty() {
            return self.default_site();
        }

        // Strip port and trailing dot, lowercase (shared normalization).
        let clean = normalize_host_key(host);

        // Defense-in-depth: never join a host that isn't a valid vhost key
        // onto `sites_dir`. `handle` already rejects malformed hosts with 404
        // before routing (see `reject_malformed_host`), but resolving to the
        // default document root here guarantees the traversal join cannot
        // happen even if this method is ever reached by another path.
        if !is_valid_site_key(&clean) {
            return self.default_site();
        }

        // Negative-lookup fast path: a host we've already determined
        // has no site directory does not need to re-syscall the
        // filesystem. Bot probes against `Host: <random>.example.com`
        // hit this constantly; every one used to trigger an `is_dir`
        // syscall and (worse) an `info!` line per unknown hostname.
        //
        // Entries TTL out (`UNKNOWN_SITE_TTL`) so lazy vhost
        // discovery — the feature that lets an operator drop a new
        // directory into `sites_dir` without restart — still works
        // within about a minute of the site coming online.
        if let Some(cached_at) = self.unknown_site_cache.get(&clean) {
            if cached_at.elapsed() < UNKNOWN_SITE_TTL {
                return self.default_site();
            }
            // Cache entry is stale — drop it and fall through to the
            // real lookup so a freshly-deployed site is found.
            drop(cached_at);
            self.unknown_site_cache.remove(&clean);
        }

        // `[server.host_map]` first (issue #688): an exact hit on the normalized
        // host is authoritative — the mapped canonical key is the ONLY lookup
        // candidate, so `api.example.com → admin` can never fall through to a
        // literal `api.example.com/` directory or a suffix-stripped `api/`.
        // Everything per-tenant downstream derives from the key returned here,
        // so the alias host names the `admin` database, credential and
        // keyspace — exactly as `Host: admin` would (the #290 invariant, which
        // `site_key_agreement::alias_host_derives_the_canonical_tenant` pins).
        // `validate()` guaranteed the target is a valid site key, so the join
        // below is as safe as for a request host that passed the gate above.
        let mapped = self.host_map.get(&clean);

        // Otherwise, if a domain suffix is configured (e.g. `.localhost`), peel
        // it off so `blog.localhost` looks up the `blog/` directory. Falls
        // back to the literal name if the host doesn't end with the suffix.
        //
        // Security (issue #397): the stripped result is a fresh candidate vhost
        // key and MUST pass `is_valid_site_key` in its own right — the check at
        // the top of this function validated `clean`, NOT what remains after the
        // suffix is removed. A misconfigured (dotless) `sites_domain_suffix`
        // lets `Host: <suffix>` strip to the empty string, and `sites_dir.join("")`
        // is `sites_dir` itself — one vhost whose document root and `open_basedir`
        // become the entire fleet (cross-tenant read AND write). Dropping any
        // stripped candidate that fails the allowlist closes that: the empty (or
        // otherwise invalid) key is discarded and the request falls through to
        // the literal `clean` lookup, then to `default_site()` — never to a
        // `sites_dir`-rooted document root. `sites_domain_suffix` is additionally
        // rejected at config load when it lacks a leading dot, but this is the
        // load-bearing backstop and holds for any suffix shape.
        let stripped = if mapped.is_some() {
            None
        } else {
            self.sites_domain_suffix
                .as_deref()
                .and_then(|suffix| clean.strip_suffix(suffix))
                .filter(|s| is_valid_site_key(s))
                .map(str::to_owned)
        };
        let lookup_keys: &[&str] = match (mapped, stripped.as_deref()) {
            (Some(target), _) => &[target.as_str()][..],
            (None, Some(s)) => &[s, clean.as_str()][..],
            (None, None) => &[clean.as_str()][..],
        };

        // Check the startup-scanned registry first for each candidate key.
        // Verify the directory still exists — it may have been removed (teardown).
        for key in lookup_keys {
            if let Some(site) = self.sites.get(*key)
                && site.container.is_dir()
            {
                return ResolvedSite {
                    key: Some((*key).to_string()),
                    // Through the same TTL-cached resolver the lazy path uses,
                    // so a newly written override is picked up without a restart
                    // on an already-scanned site too.
                    roots: self.site_roots(key, site.container.clone()),
                    index_files: &site.index_files,
                    websocket_files: &site.websocket_files,
                    fallback: &site.fallback,
                };
            }
        }

        // Lazy filesystem check: if sites_dir is set and the directory exists,
        // serve from it. No restart needed — new sites are discovered on demand.
        if let Some(ref sites_dir) = self.sites_dir {
            for key in lookup_keys {
                let candidate = sites_dir.join(key);
                if candidate.is_dir() {
                    // The override applies here too, and it must: a preview
                    // created while the server is running never goes through
                    // `scan_sites_dir`. Same resolver, same TTL as the registry
                    // path above.
                    let roots = self.site_roots(key, candidate);
                    // Discovery of a real vhost is worth an info line
                    // (once per host). Bot-probe misses go to `debug`
                    // via the fall-through below.
                    tracing::debug!(
                        host = %clean,
                        key = %key,
                        path = %roots.container.display(),
                        document_root = %roots.document_root.display(),
                        "discovered new virtual host (lazy)"
                    );
                    return ResolvedSite {
                        key: Some((*key).to_string()),
                        roots,
                        index_files: &self.index_files,
                        websocket_files: &self.websocket_files,
                        fallback: &self.fallback,
                    };
                }
            }
        }

        // Nothing matched. An operator-configured alias whose site has no
        // directory is worth a WARN (once per `UNKNOWN_SITE_TTL`, since the
        // negative cache short-circuits this path in between) — it is a
        // configuration gap, not a bot probe, and the alias is now serving the
        // default document root with no tenant identity.
        if let Some(target) = mapped {
            tracing::warn!(
                host = %clean,
                site = %target,
                "[server.host_map] alias maps to a site with no directory under sites_dir — \
                 serving the default document root with no tenant identity"
            );
        }

        // Remember this host so we don't re-syscall
        // for the next probe from the same bot. Cap at a
        // configuration-agnostic ceiling to avoid unbounded growth
        // under a very determined attacker; 10_000 covers realistic
        // long-tail probing without becoming a memory concern.
        if self.unknown_site_cache.len() < 10_000 {
            self.unknown_site_cache.insert(clean, std::time::Instant::now());
        }

        self.default_site()
    }

    /// The "no known site matched" outcome: the default document root, and —
    /// deliberately — **no** site key.
    ///
    /// A well-formed but unknown `Host` lands here (as does every request in
    /// single-site mode). It gets the default document root, exactly as before,
    /// but it names no tenant: nothing per-tenant may be minted from it. That
    /// is what stops an unauthenticated caller from creating an arbitrary
    /// `<key>.db` by varying the `Host` header (issue #291).
    fn default_site(&self) -> ResolvedSite<'_> {
        ResolvedSite {
            key: None,
            // The default document root is a web root, not a site container —
            // there is no directory above it that ePHPm owns — so the two roots
            // are the same path and the web-root convention does not apply. Its
            // `open_basedir` (when `sites_dir` is set and a host matched no
            // vhost) is unchanged from before this convention existed.
            roots: SiteRoots::flat(self.document_root.clone()),
            index_files: &self.index_files,
            websocket_files: &self.websocket_files,
            fallback: &self.fallback,
        }
    }

    /// The canonical site key for `host`, or `None` when it names no known
    /// virtual host.
    ///
    /// Thin wrapper over [`Router::resolve_site`] — the point is that there is
    /// exactly one derivation, so anything that needs "which tenant is this?"
    /// without needing the document root asks the same function that picked the
    /// document root.
    #[cfg(test)]
    fn canonical_site_key(&self, host: &str) -> Option<String> {
        self.resolve_site(host).key
    }

    /// The per-request tenant identities, all derived from the one canonical
    /// site key [`Router::resolve_site`] matched.
    ///
    /// Both PHP dispatch paths (fpm and worker) go through this, so they cannot
    /// disagree with each other and neither can re-derive a tenant from the
    /// `Host` header behind the other's back. See [`ResolvedSite`].
    fn site_identities(&self, site_key: Option<&str>) -> SiteIdentities {
        SiteIdentities {
            // Fail closed twice over: no per-site mode, or no known site, means
            // no database identity at all (issues #290, #291).
            db: if self.per_site_db { site_key.map(str::to_owned) } else { None },
            // The canonical key or nothing — never the raw `Host` (KV stress
            // report F-2: a per-`Host` fallback minted a site store per header
            // value).
            kv: site_key.map(str::to_owned),
            opcache: opcache_vhost_key(site_key),
            // Like `kv`, this does NOT fall back to the request host. A
            // client-controlled scope would let anyone mint a fresh WebSocket
            // namespace by varying `Host`, and — worse — two requests that
            // *should* be one tenant could end up in different scopes and lose
            // sight of each other's connections. Multi-tenant: the canonical
            // key or nothing. Single-site: one sentinel scope for everything.
            ws: if self.multi_site {
                site_key.map(str::to_owned)
            } else {
                Some(ephpm_php::ws_bridge::SINGLE_SITE_SCOPE.to_string())
            },
        }
    }

    /// The KV store the native-middleware chain should see for this request
    /// (issue #376).
    ///
    /// Scoped to the **canonical site key** on a multi-tenant node, so a
    /// module's `kv_get`/`kv_incr_ttl` reaches the same physically separate
    /// store this vhost's PHP reaches through `ephpm_kv_*` — a rate limiter is
    /// per-tenant by default, and a module can read a key PHP wrote.
    ///
    /// `None` (the process-global store) in two cases, both deliberate:
    ///
    /// * single-site mode, where there is one store and nothing to isolate;
    /// * a request that matched **no** vhost, which has no tenant identity to
    ///   scope to. Site stores are created lazily and never evicted, so minting
    ///   one per `Host` value would be a cheap way to grow the site map without
    ///   bound. (PHP's [`SiteIdentities::kv`] used to do exactly that — KV
    ///   stress report F-2 — and now gets no store at all for an unmatched
    ///   host; the middleware lane differs only in falling back to the global
    ///   store, where operator state already lives, instead of to nothing,
    ///   because modules are operator code, not tenant code.) A module that
    ///   wants to bucket unmatched requests has
    ///   [`ephpm_middleware::UNMATCHED_VHOST`] for the key, in the global
    ///   store where operator state already lives.
    fn middleware_kv_store(
        &self,
        site_key: Option<&str>,
    ) -> Option<std::sync::Arc<ephpm_kv::store::Store>> {
        let key = site_key?;
        // `get_site_store` treats the empty string as "the default store", but
        // `site_key` is `Some` here so the key is a real, validated vhost name.
        Some(self.multi_tenant_kv.as_ref()?.get_site_store(key))
    }

    /// Resolve, and lazily create, this vhost's private temp + session
    /// directories, returning the paths to inject into the per-request PHP
    /// sandbox.
    ///
    /// Each tenant gets `<state_root>/tmp` and `<state_root>/sessions` where
    /// `state_root` is [`vhost_state_root`] of the resolved document root.
    /// The directories are created once per site (guarded by
    /// [`Router::ensured_vhost_dirs`]) and, on Unix, tightened to `0700` so
    /// they are not group/other-readable. Even without OS-level per-tenant
    /// uids, the security boundary is `open_basedir`: `state_root` is the only
    /// temp entry in this vhost's basedir, and no other vhost's basedir
    /// contains it, so cross-tenant temp/session access is denied by PHP.
    ///
    /// Creation failures are logged and swallowed — the paths are returned
    /// regardless so the caller still narrows `open_basedir` away from the
    /// shared system temp. A missing session/temp dir degrades that tenant's
    /// own temp/session writes; it never widens another tenant's access.
    fn ensure_vhost_private_dirs(&self, document_root: &Path) -> VhostPrivateDirs {
        let state_root = vhost_state_root(document_root);
        // Already ensured this process: return the paths without touching the
        // filesystem again. The creation itself lives in the Router-free
        // `ensure_vhost_private_dirs_at`, shared with the out-of-request
        // `--site` CLI path so both derive the same dirs (issue #698).
        if self.ensured_vhost_dirs.contains(&state_root) {
            return VhostPrivateDirs {
                temp: state_root.join("tmp"),
                sessions: state_root.join("sessions"),
                state_root,
            };
        }
        let dirs = ensure_vhost_private_dirs_at(document_root);
        self.ensured_vhost_dirs.insert(dirs.state_root.clone());
        dirs
    }

    /// Handle an incoming HTTP request.
    ///
    /// # Errors
    ///
    /// Returns `hyper::Error` if the response cannot be constructed.
    ///
    /// # Panics
    ///
    /// Panics if a static HTTP response builder fails (should never happen).
    pub async fn handle<B>(
        &self,
        req: Request<B>,
        remote_addr: SocketAddr,
        is_tls: bool,
    ) -> Result<Response<ServerBody>, hyper::Error>
    where
        B: RequestBody,
    {
        // HTTP/2 and HTTP/3 carry the host in the `:authority` pseudo-header,
        // NOT a `Host` header (hyper surfaces it as the request-URI authority).
        // Synthesize a `Host` header from that authority when the client sent
        // none, so every downstream host consumer sees one consistent value:
        // vhost/document-root resolution (`extract_server_name`), the
        // trusted-host gate, and — critically — the `HTTP_HOST` `$_SERVER`
        // variable handed to PHP. Without this, an HTTP/2 browser request
        // reached the right document root (via `extract_server_name`'s own
        // authority fallback) but PHP saw an empty `HTTP_HOST`, so apps like
        // WordPress computed `localhost` URLs and 404'd every page over HTTPS
        // while HTTP/1.1 worked.
        let mut req = req;
        ensure_host_header(&mut req);

        // Metrics label for the request method. Standard HTTP methods map to
        // a `&'static str` so the two metric sites below allocate nothing per
        // request (issue #136); non-standard methods collapse to `"OTHER"`,
        // which also caps `method` label cardinality (an attacker sending
        // random verbs can't explode the Prometheus series count).
        let method_label: &'static str = method_metric_label(req.method());

        // Per-IP rate limiting (uses effective IP after proxy resolution).
        if let Some(ref limiter) = self.limiter {
            let (effective_addr, _) = self.resolve_proxy_info(&req, remote_addr, is_tls);
            if !limiter.check_rate(effective_addr.ip()) {
                counter!("ephpm_rate_limited_total").increment(1);
                let mut resp =
                    error_response(StatusCode::TOO_MANY_REQUESTS, "429 Too Many Requests");
                // This early return bypasses the marker application below.
                self.apply_preview_marker(&mut resp);
                return Ok(resp);
            }
        }

        // Held across every await below and released by Drop, so the gauge
        // also comes back down when hyper drops this future mid-request
        // (client disconnect) — a bare increment/decrement pair leaked there.
        let in_flight = crate::metrics::GaugeGuard::enter("ephpm_http_requests_in_flight");
        let start = std::time::Instant::now();

        // Timeline capture (dev mode / [server.diagnostics] request_log):
        // method + path have to be cloned out before `req` is consumed below.
        // Internal endpoints (`/_ephpm/*`, the metrics path) are excluded so
        // a dashboard polling `/_ephpm/requests` doesn't fill the buffer with
        // its own polls. `None` when the timeline is disabled — the shared
        // (serve-mode) hot path allocates nothing here.
        let timeline_capture = self.request_log.as_ref().and_then(|_| {
            let path = req.uri().path();
            if path.starts_with(INTERNAL_PREFIX) || path == self.metrics_path {
                None
            } else {
                Some((req.method().as_str().to_owned(), path.to_owned()))
            }
        });

        // Access-log capture (`[server.logging] access`). The record is
        // emitted once the response status is known, but the request fields
        // have to be taken before `req` is consumed below. `None` — and zero
        // allocation on the shared serve-mode hot path — when access logging
        // is disabled.
        //
        // Deliberately NOT captured: request headers (`Authorization`,
        // `Cookie`), the query string (`uri().path()` excludes it by
        // construction, and it routinely carries tokens), and every `$_SERVER`
        // value (`DB_PASSWORD`, `DATABASE_URL`, `PHP_AUTH_PW`). The access
        // logger reads only this struct, so — unlike a logger that reaches
        // into `PhpRequest`/`$_SERVER` — it cannot dump a credential. That is
        // the same posture the `/_ephpm/requests` timeline holds (it logs no
        // headers) and that #482's redacting `Debug` impls enforce for the
        // request types.
        let access_capture = if self.access_log_enabled {
            let (client, _) = self.resolve_proxy_info(&req, remote_addr, is_tls);
            Some(AccessLogCapture {
                method: req.method().as_str().to_owned(),
                path: req.uri().path().to_owned(),
                version: http_version_label(req.version()),
                client_ip: client.ip(),
            })
        } else {
            None
        };

        // Request span for OTLP export. DEBUG level under a dedicated target
        // (`crate::OTEL_TRACE_TARGET`) so the default info-level stack leaves
        // the callsite disabled — the span only materializes when a layer
        // opts in (the OTLP layer's Targets filter, or RUST_LOG=debug).
        // Timing-wise it brackets the same region as `start`/`elapsed`.
        //
        // Field names follow the OpenTelemetry HTTP semantic conventions (HTTP
        // spans, stable since semconv v1.23.0): `http.request.method`,
        // `url.path`, `http.response.status_code`, `error.type`. The three
        // `otel.*` names are not attributes — `tracing-opentelemetry` consumes
        // them to set the span's *kind* and *status* (see `SPAN_KIND_FIELD` /
        // `SPAN_STATUS_CODE_FIELD` in that crate's `layer.rs`).
        //
        // Deliberately absent (issue #380): the raw `Host` header, under
        // `server.address` or any other name. It is attacker-controlled and
        // arrives before any tenancy decision; `ephpm.site` below carries the
        // *resolved* tenant instead. Also absent: the query string, which
        // routinely carries tokens (`url.path` excludes it by construction).
        let span = tracing::debug_span!(
            target: crate::OTEL_TRACE_TARGET,
            "http.request",
            // An inbound HTTP request is a SERVER span. Backends key service
            // graphs and RED metrics off this (issue #379); as INTERNAL, ePHPm
            // never appeared as a trace's entry point.
            otel.kind = "server",
            http.request.method = %req.method(),
            url.path = req.uri().path(),
            http.response.status_code = tracing::field::Empty,
            // Recorded below once the response status is known — see
            // `server_span_status_is_error`.
            otel.status_code = tracing::field::Empty,
            error.type = tracing::field::Empty,
            // Recorded by `handle_inner` once `resolve_site` has run, and only
            // when a known vhost matched (issue #380).
            ephpm.site = tracing::field::Empty,
        );
        // W3C trace-context propagation: parent the request span to an
        // incoming `traceparent` header. Only compiled with the `otlp`
        // feature (the propagator lives in the opentelemetry crates) and
        // only paid when the span is enabled and the header is present.
        #[cfg(feature = "otlp")]
        if !span.is_disabled() {
            crate::otlp::set_span_parent_from_headers(&span, req.headers());
        }

        // A `request` timeout of 0 disables the per-request deadline
        // (`[server.timeouts] request = 0`). In that mode we run the inner
        // handler directly rather than paying to arm and disarm a tokio
        // timer on every request (issue #135) - the timer registration is
        // ~0.02ms of pure overhead when the deadline never fires.
        //
        // Otherwise the request gets ONE absolute deadline, published to the
        // PHP dispatch paths through `php_wait::REQUEST_DEADLINE`. They wait
        // on PHP until exactly this instant and answer the 504 themselves —
        // which is where a wedged thread is noted hung and replaced. This
        // outer guard fires `OUTER_GRACE` later, so it only ever catches a
        // request stuck somewhere else (routing, middleware, a starved
        // dispatch queue). See `php_wait` for why the two must not race.
        let deadline = (!self.request_timeout.is_zero())
            .then(|| tokio::time::Instant::now() + self.request_timeout);
        let inner = crate::php_wait::REQUEST_DEADLINE.scope(
            deadline,
            tracing::Instrument::instrument(
                self.handle_inner(req, remote_addr, is_tls),
                span.clone(),
            ),
        );
        let outcome = match deadline {
            None => Ok(inner.await),
            Some(deadline) => {
                tokio::time::timeout_at(deadline + crate::php_wait::OUTER_GRACE, inner).await
            }
        };
        let (result, handler) = if let Ok(result) = outcome {
            let handler = result.as_ref().map_or("error", |(_, h)| *h);
            (result.map(|(resp, _)| resp), handler)
        } else {
            counter!("ephpm_http_timeouts_total", "stage" => "request").increment(1);
            (Ok(error_response(StatusCode::GATEWAY_TIMEOUT, "504 Gateway Timeout")), "error")
        };

        let elapsed = start.elapsed().as_secs_f64();
        drop(in_flight);

        // Advertise HTTP/3 on every TLS response, including error and timeout
        // paths — a client that only ever sees 404s should still discover h3.
        let mut result = result;
        if let Ok(ref mut resp) = result {
            self.apply_alt_svc(resp, is_tls);
            self.apply_preview_marker(resp);

            let status = resp.status();
            span.record("http.response.status_code", status.as_u16());
            // OTel HTTP semconv, span status: on a SERVER span a 5xx (or any
            // code the server could not interpret) is an Error and a 4xx is
            // deliberately left Unset — a 404 is a normal outcome of serving,
            // not a fault of the server. `error.type` is Conditionally
            // Required when the span status is Error, and the status code is
            // its canonical value when the failure is fully described by that
            // code. No status *description* is set: semconv says not to
            // duplicate what the status code already conveys. Issue #379.
            if server_span_status_is_error(status) {
                span.record("otel.status_code", "error");
                span.record("error.type", status.as_str());
            }

            // Timeline entry: reuse the values already measured — `elapsed`
            // (the histogram measurement below) plus the PHP-path timings the
            // dispatch paths stashed in the response extensions. Nothing is
            // re-measured here.
            if let (Some(log), Some((method, path))) =
                (self.request_log.as_deref(), timeline_capture)
            {
                let timings = resp.extensions_mut().remove::<crate::timeline::PhpTimings>();
                let response_bytes = hyper::body::Body::size_hint(resp.body()).exact();
                log.record(crate::timeline::TimelineEntry {
                    timestamp_ms: crate::timeline::unix_now_ms(),
                    method,
                    path,
                    status: resp.status().as_u16(),
                    total_ms: elapsed * 1000.0,
                    queue_wait_ms: timings
                        .and_then(|t| t.queue_wait)
                        .map(|d| d.as_secs_f64() * 1000.0),
                    php_ms: timings.and_then(|t| t.execute).map(|d| d.as_secs_f64() * 1000.0),
                    response_bytes,
                });
            }

            // Access log (`[server.logging] access`): reuse `elapsed` and the
            // response's own body-size hint — nothing is re-measured.
            if let Some(cap) = access_capture {
                let response_bytes = hyper::body::Body::size_hint(resp.body()).exact();
                emit_access_log(&cap, resp.status().as_u16(), elapsed * 1000.0, response_bytes);
            }
        }

        if let Ok(ref resp) = result {
            // Map the status to a `&'static str` label. The `metrics` macros
            // require label values to be `'static` (they intern into
            // `Cow<'static, str>`); the previous code satisfied that by
            // allocating `status.as_u16().to_string()` per request. The
            // helper returns a static literal for the codes this server emits
            // and collapses anything else to "other", so the hot path
            // allocates nothing and status-label cardinality stays bounded
            // (issue #136).
            let status_label = status_metric_label(resp.status());
            counter!("ephpm_http_requests_total",
                "method" => method_label,
                "status" => status_label,
                "handler" => handler
            )
            .increment(1);
            histogram!("ephpm_http_request_duration_seconds",
                "method" => method_label,
                "handler" => handler
            )
            .record(elapsed);
        }

        result
    }

    /// Inner request handler (wrapped by timeout in `handle`).
    ///
    /// Returns the response paired with a handler label for metrics.
    #[allow(clippy::too_many_lines)]
    async fn handle_inner<B>(
        &self,
        req: Request<B>,
        remote_addr: SocketAddr,
        is_tls: bool,
    ) -> Result<(Response<ServerBody>, &'static str), hyper::Error>
    where
        B: RequestBody,
    {
        // Use the percent-decoded path for routing and static-file lookup.
        // hyper hands us the raw URI, so `/test%2Ehtml` would otherwise be
        // looked up as the literal name `test%2Ehtml`. percent_decode_path
        // also rejects encoded slashes so the decoding can't be used to
        // sneak past path-traversal or prefix-block checks.
        let uri_path = match percent_decode_path(req.uri().path()) {
            Some(path) => path,
            None => {
                return Ok((error_response(StatusCode::BAD_REQUEST, "400 Bad Request"), "error"));
            }
        };
        let query_string = req.uri().query().unwrap_or("").to_string();
        // hyper's `Method::as_str()` returns the canonical uppercase
        // form for standard methods (`GET`, `POST`, ...); no
        // `to_ascii_uppercase` alloc needed. For custom methods it
        // returns the client-supplied bytes verbatim (already
        // uppercase-normalised by hyper's parser). We use `method_ref`
        // for the fast-path equality comparisons and hand the
        // downstream PHP path a `String` only where the signature
        // still requires one.
        let method_ref = req.method().clone();
        let method = method_ref.as_str();

        // Internal ePHPm endpoints — served before the trusted-host check
        // (and every other security check) since they are not user-supplied
        // content. Kubernetes probes and Prometheus scrapes address pods by
        // raw IP, so a `Host`-gated probe would 421 and the pod would never
        // become ready.
        //
        // The Prometheus path is checked first because it is the one internal
        // endpoint whose path the operator chooses: pointing
        // `[server.metrics] path` into the reserved namespace must serve
        // metrics, not the namespace's 404.
        //
        // Ahead of every security check also means ahead of every *access*
        // check, so the data-bearing endpoints carry their own: the
        // `[server.metrics]` / `[server.diagnostics]` allowlist + optional
        // bearer token (`crate::internal_access`). Without it anyone who can
        // reach the listener reads every tenant's SQL digests here.
        //
        // With `[server.metrics] listen` set, the metrics path is not
        // intercepted here at all: it is served on that listener only, and on
        // this one it is an ordinary application path.
        if self.internal_on_main
            && method_ref == hyper::Method::GET
            && let Some(ref handle) = self.metrics_handle
            && uri_path == self.metrics_path
        {
            let client = self.internal_client(&req, remote_addr, is_tls, false);
            return Ok(match self.metrics_access.check(&client) {
                crate::internal_access::Verdict::Allow => (metrics::render(handle), "metrics"),
                denied => (self.metrics_access.deny_response(denied), "metrics"),
            });
        }

        // The reserved `/_ephpm/` namespace. One pre-dispatch check, ahead of
        // every mode-specific path below, so the routing decision cannot
        // differ between fpm, pool and worker mode — see `INTERNAL_PREFIX`.
        // `/_ephpm/auth/…` is carved out (see `AUTH_NAMESPACE_PREFIX`): it must
        // reach the request-phase middleware chain (the `github-auth` issuer),
        // not the reserved-namespace 404. It is dispatched below, *after*
        // `resolve_site`, so the issuer sees the request's canonical site key.
        if (uri_path.starts_with(INTERNAL_PREFIX)
            || uri_path == INTERNAL_PREFIX.trim_end_matches('/'))
            && !uri_path.starts_with(AUTH_NAMESPACE_PREFIX)
        {
            let client = self.internal_client(&req, remote_addr, is_tls, false);
            if uri_path == KV_SNAPSHOT_ROUTE || uri_path == KV_SNAPSHOT_LOAD_ROUTE {
                // The one internal endpoint that is async (a save or load
                // runs on a blocking thread and is awaited here) and that
                // accepts POST.
                return Ok(self.handle_kv_snapshot(&uri_path, &method_ref, &client, false).await);
            }
            if let Some(name) = uri_path.strip_prefix(CRON_RUN_PREFIX) {
                // Trigger a job now (async: queries membership, may run). The
                // `force` query bypasses the per-tick lease.
                let force = req.uri().query().is_some_and(|q| q.contains("force=true"));
                return Ok((
                    self.handle_cron_run(name, &method_ref, &client, force).await,
                    "diagnostics",
                ));
            }
            return Ok(self.handle_internal(&uri_path, &method_ref, &client));
        }

        // Validate Host header against trusted hosts list.
        if let Some(resp) = self.check_trusted_host(&req) {
            return Ok((resp, "error"));
        }

        // Reject a Host that cannot be a safe `sites_dir` vhost key (path
        // traversal, separators, NUL, non-DNS characters) before it is used to
        // resolve a document root. Independent of `trusted_hosts`. See #275.
        if let Some(resp) = self.reject_malformed_host(&req) {
            return Ok((resp, "error"));
        }

        // ACME HTTP-01 challenge responder — serves challenge tokens from the
        // KV store so any cluster node can respond to Let's Encrypt challenges.
        if let Some(token) = uri_path.strip_prefix("/.well-known/acme-challenge/") {
            if let Some(authorization) = crate::acme::get_acme_challenge(&self.store, token) {
                let resp = Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "text/plain")
                    .body(body::buffered(Full::new(Bytes::from(authorization))))
                    .expect("acme challenge response");
                return Ok((resp, "acme"));
            }
            return Ok((error_response(StatusCode::NOT_FOUND, ""), "acme"));
        }

        // Block hidden files (dot-prefixed path segments like .env, .git)
        if let Some(resp) = self.check_hidden_file(&uri_path) {
            return Ok((resp, "error"));
        }

        // Block deploy manifests (ephpm.yaml/.yml/.json in any segment).
        // Placed with the hidden-file gate on purpose: everything below —
        // static files, PHP, the reverse proxy, and every `sites_dir` virtual
        // host — is downstream of this point, so the deny cannot cover fewer
        // routes than the gate it is modelled on. Deliberately a SEPARATE knob
        // from `hidden_files`: a manifest is not a dotfile, and
        // `hidden_files = "allow"` must not re-open it (issue #464).
        if let Some(resp) = self.check_deploy_manifest(&uri_path) {
            return Ok((resp, "error"));
        }

        // Block explicitly forbidden paths (patterns pre-split at
        // Router construction — no per-request Vec<&str> allocation).
        if self.blocked_paths.iter().any(|p| p.matches(&uri_path)) {
            return Ok((error_response(StatusCode::FORBIDDEN, "403 Forbidden"), "error"));
        }

        // Resolve real client IP and HTTPS status from trusted proxy headers
        let (effective_addr, is_https) = self.resolve_proxy_info(&req, remote_addr, is_tls);

        // Built-in reverse proxy (`[[server.proxy]]`). Positioned deliberately:
        //
        // * AFTER the host-validation gates (trusted host, malformed host) and
        //   the hidden-file / blocked-path gates above — an operator's global
        //   blocks still apply to proxied paths, so a proxy rule can never be a
        //   way around them (documented precedence: gates outrank proxy).
        // * AFTER `resolve_proxy_info`, so the `X-Forwarded-*` headers carry the
        //   resolved client identity.
        // * BEFORE `resolve_site` and the native WebSocket block, so a matched
        //   rule short-circuits ALL local serving (static, PHP, native WS
        //   termination) — a proxied host/path belongs to the backend.
        //
        // With no rules configured this is one `Option::is_none()`.
        if let Some(ref proxy) = self.proxy {
            let proxy_host = extract_server_name(&req).trim_end_matches('.').to_ascii_lowercase();
            if let Some(idx) = proxy.match_index(&proxy_host, &uri_path) {
                let original_host = req
                    .headers()
                    .get(http::header::HOST)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                let mut resp =
                    proxy.forward(idx, req, &original_host, effective_addr, is_https).await;
                // Configured response headers belong on error/normal responses
                // but not on a 101 — that hands the socket to the WS tunnel and
                // anything appended would be read as frame bytes.
                if resp.status() != StatusCode::SWITCHING_PROTOCOLS {
                    self.apply_response_headers(&mut resp);
                }
                return Ok((resp, "proxy"));
            }
        }

        let accepts_br = self.compression.enabled && accepts_encoding(&req, "br");
        let accepts_gzip = self.compression.enabled && accepts_encoding(&req, "gzip");

        // Resolve virtual host — determines the canonical site key, document
        // root, index files and fallback. This is the ONLY host→tenant
        // derivation; the key travels with the request from here (see
        // `ResolvedSite`).
        let host = extract_server_name(&req);
        let ResolvedSite {
            key: site_key,
            roots: site_roots,
            index_files: site_index,
            fallback: site_fallback,
            websocket_files: site_websocket_files,
        } = self.resolve_site(&host);

        // Tenant attribution on the request span (issue #380).
        //
        // The value is the canonical key `resolve_site` just returned, never
        // the `Host` header — the same rule the database filename, the KV
        // keyspace and the wire credential follow, so a span names the same
        // tenant as the data it touched (see `ResolvedSite`). Reading the
        // header here instead would export an attacker-controlled string and
        // reintroduce exactly the class of bug the one-canonical-key invariant
        // exists to prevent.
        //
        // A host that matched no known vhost has no key and therefore gets no
        // attribute: an absent value is the honest representation of "no
        // tenant", and it keeps unknown hosts off the wire entirely.
        //
        // `ephpm.site` is a deliberately ePHPm-owned name. OTel semconv has no
        // multi-tenant attribute, and no reserved namespace (`service.*`,
        // `server.*`, `host.*`) means "which of this process's vhosts served
        // this", so squatting on one would be wrong.
        //
        // Cost: `None` in single-site mode (`resolve_site` returns
        // `default_site()` for every request), so this is one `Option` check
        // and nothing else unless multi-site is actually configured.
        if let Some(key) = site_key.as_deref() {
            tracing::Span::current().record("ephpm.site", key);
        }

        // This site's override file exists but could not be honoured, so the
        // site refuses to serve rather than fall back to serving its whole
        // container (issue #463).
        //
        // `document_root` is a NARROWING instruction. The previous behaviour —
        // every override failure degrades to "serve the container" — was safe
        // for availability and the wrong direction for containment: a
        // provisioning daemon interrupted mid-write, or a typo'd path, put the
        // tenant's `vendor/`, `.git` and `storage/logs/laravel.log` on the web,
        // which is precisely what the operator wrote the override to prevent.
        // Laravel logs routinely carry stack traces with database credentials.
        //
        // Refusing is scoped to this ONE site on purpose: refusing to start
        // would let a single bad tenant file kill every tenant, and serving the
        // container is the exposure being fixed. It is also the only outcome a
        // health check notices, which was the half of #429 that actually
        // mattered — the silent version had a green health check.
        //
        // The gate sits here, immediately after the single host->tenant
        // derivation and before any routing decision, so it covers the static,
        // PHP and WebSocket-upgrade paths from one place. `Retry-After` is the
        // override re-read window: a half-written file resolves itself within
        // it, with no restart.
        if let Some(reason) = site_roots.unusable {
            counter!("ephpm_site_override_unusable_total").increment(1);
            tracing::warn!(
                site = site_key.as_deref().unwrap_or("-"),
                reason,
                "refusing to serve: this site's override file cannot be honoured, and serving \
                 its container instead would publish files the override exists to hide"
            );
            let mut resp = error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "503 Service Unavailable: this site's configuration could not be applied",
            );
            resp.headers_mut()
                .insert(hyper::header::RETRY_AFTER, hyper::header::HeaderValue::from_static("2"));
            self.apply_response_headers(&mut resp);
            return Ok((resp, "site_override_unusable"));
        }

        // Everything below routes against the WEB root: index files, the
        // fallback chain, static-file containment and PHP-script containment.
        // The container travels separately inside `site_roots` and is what
        // `handle_php` turns into `open_basedir` — see `SiteRoots`.
        let site_root = site_roots.document_root.clone();

        // Snapshot the request headers for the middleware phases before `req`
        // is consumed downstream: the static-path request phase (issue #395,
        // security half) and the response phase (the choke point below) both
        // build a `RequestCtx` from this. Only taken when a chain exists.
        // Taken when a global chain exists OR this site has a per-site access
        // gate — both build a `RequestCtx` from it on the static path, and the
        // gate needs the request's `Cookie` (its session/share credential lives
        // there). Without the per-site condition a gated preview with no
        // `[[middleware]]` mounted would hand the gate a header-less request and
        // reject every valid credential.
        let mw_req_headers: Option<Vec<(String, String)>> = (self.middleware_chain.is_some()
            || site_roots.preview_gate.is_some())
        .then(|| extract_headers(req.headers(), &self.ingest_strip_headers));

        // Auth sub-namespace (`/_ephpm/auth/…`, issue #487). Dispatched HERE so
        // the issuer sees the canonical site key (`resolve_site` has run) and is
        // subject to the same host-validation gates as every other request, but
        // BEFORE `resolve_fallback` — the issuer's endpoints have no file on
        // disk, so they would otherwise 404. Runs the GLOBAL chain only, never
        // the per-site preview gate: the login/callback endpoints MUST be
        // reachable to an unauthenticated visitor, or the OAuth flow could never
        // start. A chain that does not claim the path 404s.
        if uri_path.starts_with(AUTH_NAMESPACE_PREFIX) {
            return Ok(self.handle_auth_namespace(
                mw_req_headers.as_deref(),
                method,
                &uri_path,
                &query_string,
                effective_addr,
                site_key.as_deref(),
                &host,
                is_https,
                site_roots.preview_gate_repo.as_deref(),
            ));
        }

        // WebSocket upgrade. Positioned deliberately:
        //
        // * AFTER the security gates above (trusted host, malformed host,
        //   hidden files, blocked paths) — an upgrade is not a way around them.
        // * AFTER `resolve_site`, because the entrypoint is resolved against
        //   THIS vhost's document root and the connection's tenant identity is
        //   the canonical key that resolution produced.
        // * BEFORE `resolve_fallback`, because an upgrade request must never
        //   fall through to a static file, `index.php`, or the fallback chain.
        //   A vhost with no entrypoint gets a 404, full stop.
        //
        // With `[server.websocket]` disabled this is one `Option::is_none()`
        // and an upgrade request routes exactly as it did before the feature
        // existed.
        if let Some(ref runtime) = self.websocket
            && crate::websocket::is_upgrade_request(&req)
        {
            // Preview access gate (#487) also guards the WS **upgrade**: a
            // native WebSocket runs the same per-site PHP with the same per-site
            // database and KV keyspace, so an ungated upgrade to a gated preview
            // would stream that tenant's data (e.g. `wordpress-sample`'s
            // per-site activity ticker) to an unauthenticated visitor. Enforced
            // at the same request-phase point, fail-closed: a `Respond` verdict
            // (redirect/`403`) refuses the upgrade with a non-101 response, so no
            // socket is ever handed over. An authenticated upgrade (valid
            // session/share credential in the `Cookie`) continues to the normal
            // handshake below.
            if let Some(gate) = site_roots.preview_gate.as_ref() {
                let ctx = ephpm_middleware::host::RequestCtx::new(
                    method,
                    &uri_path,
                    &query_string,
                    &effective_addr.ip().to_string(),
                    site_key.as_deref().unwrap_or(""),
                    mw_req_headers.as_deref().unwrap_or(&[]),
                )
                .with_scheme(is_https)
                .with_host(&normalize_host_key(&host))
                // Harmless here (the WS gate is the per-site verifier, which does
                // not read the repo), set for consistency with the other phases.
                .with_gate_repo(site_roots.preview_gate_repo.as_deref().unwrap_or(""));
                let verdict = {
                    let _kv_scope = ephpm_middleware::host::enter_site_kv(
                        self.middleware_kv_store(site_key.as_deref()),
                    );
                    gate.invoke(&ctx)
                };
                if let ephpm_middleware::builtin::Verdict::Respond { status, body, headers } =
                    verdict
                {
                    let mut resp = middleware_response(status, body, &headers);
                    self.apply_response_headers(&mut resp);
                    return Ok((resp, "websocket"));
                }
            }
            let mut resp = self
                .handle_websocket_upgrade(
                    req,
                    runtime,
                    effective_addr,
                    is_https,
                    &site_roots,
                    site_websocket_files,
                    site_key,
                )
                .await;
            // Configured response headers belong on the error paths (404 /
            // 400 / 503) but not on a 101 — a Switching Protocols response
            // hands the socket over, and anything appended to it is bytes
            // the client will read as WebSocket framing.
            if resp.status() != StatusCode::SWITCHING_PROTOCOLS {
                self.apply_response_headers(&mut resp);
            }
            return Ok((resp, "websocket"));
        }

        // Extract If-None-Match before consuming the request. It feeds two
        // independent features, each behind its own switch: static-file 304s
        // (`[server.static] etag`, applied in `serve_file`) and the PHP ETag
        // cache (`[server.php_etag_cache] enabled`). It used to be read only
        // when the static switch was on, so `etag = false` silently disabled
        // the PHP cache's 304s too. Only GET/HEAD are evaluated: RFC 9110
        // answers a failed If-None-Match on any other method with 412, never
        // 304, and the PHP application is the one to decide that.
        let if_none_match = if method_ref == hyper::Method::GET || method_ref == hyper::Method::HEAD
        {
            req.headers().get("if-none-match").and_then(|v| v.to_str().ok()).map(String::from)
        } else {
            None
        };
        // The cache answers its 304 ahead of `handle_php`, i.e. before the
        // request phase (preview gate, `[[middleware]]` chain) runs. It must
        // never answer where a gate would decide, so it is off for a site
        // with a preview gate and whenever a middleware chain is mounted:
        // request-phase middleware fails closed on both paths.
        let php_etag_cacheable = self.php_etag_cache_config.enabled
            && (method_ref == hyper::Method::GET || method_ref == hyper::Method::HEAD)
            && site_roots.preview_gate.is_none()
            && self.middleware_chain.is_none();

        // Per-site rewrite rules (`[[rewrite]]`), evaluated HERE — before
        // static-file / index / fallback resolution — so a matched rule's
        // target path drives script resolution (`SCRIPT_NAME` /
        // `SCRIPT_FILENAME`), not just `REQUEST_URI`. This is the deliberate
        // difference from the native-middleware `REWRITE` verdict, which runs
        // after resolution and so cannot change which script executes in
        // per-request mode.
        //
        // First-match-wins (Apache `[L]`); the rewrite is internal (never a
        // 3xx). A site's own rules win; otherwise the server-level `[server]
        // rewrite` set applies (single-site mode). When nothing matches, the
        // original path/query flow on unchanged — byte-identical to a build
        // without the feature.
        let effective_rewrites = if site_roots.rewrites.is_empty() {
            &self.server_rewrites
        } else {
            &site_roots.rewrites
        };
        let rewrite: Option<AppliedRewrite> = if effective_rewrites.is_empty() {
            None
        } else {
            match effective_rewrites.apply(&uri_path) {
                ephpm_config::RewriteOutcome::NoMatch => None,
                ephpm_config::RewriteOutcome::Rewrite { path, query } => {
                    counter!("ephpm_rewrite_applied_total").increment(1);
                    Some(AppliedRewrite { path, query })
                }
                // A rule matched but its substituted path escaped the document
                // root (a capture produced a `..` segment / NUL / backslash).
                // `[L]` means no later rule is tried: refuse, fail-closed.
                ephpm_config::RewriteOutcome::Unsafe => {
                    counter!("ephpm_rewrite_rejected_total").increment(1);
                    tracing::warn!(
                        site = site_key.as_deref().unwrap_or("-"),
                        path = %uri_path,
                        "a [[rewrite]] rule matched but its target path escaped the document \
                         root — refusing the request (403) rather than routing it"
                    );
                    let mut resp = error_response(StatusCode::FORBIDDEN, "403 Forbidden");
                    self.apply_response_headers(&mut resp);
                    return Ok((resp, "error"));
                }
            }
        };
        // From here down, routing and the PHP request env see the rewritten
        // target. When `rewrite` is `None` the originals move through unchanged.
        let (uri_path, query_string) = match &rewrite {
            Some(rw) => (rw.path.clone(), rw.query.clone()),
            None => (uri_path, query_string),
        };

        let (mut response, handler) = match self.resolve_fallback(
            &uri_path,
            &query_string,
            &site_root,
            site_index,
            site_fallback,
        ) {
            Resolved::File(fs_path) => {
                if is_php_file(&fs_path) {
                    if self.is_php_allowed(&uri_path)
                        && self.php_script_contained(&fs_path, &site_roots)
                    {
                        // Pre-check: bypass PHP if client's ETag matches stored value.
                        if php_etag_cacheable
                            && let Some(not_modified) = self.php_etag_cache_hit(
                                site_key.as_deref(),
                                method,
                                &uri_path,
                                &query_string,
                                if_none_match.as_deref(),
                            )
                        {
                            return Ok((not_modified, "php"));
                        }

                        // Execute PHP
                        let resp = self
                            .handle_php(
                                req,
                                effective_addr,
                                is_https,
                                fs_path,
                                accepts_gzip,
                                accepts_br,
                                site_roots.clone(),
                                site_key.clone(),
                                None,
                                rewrite.clone(),
                            )
                            .await;

                        // Post-store: record (or forget) the ETag PHP sent.
                        if php_etag_cacheable {
                            self.php_etag_cache_update(
                                site_key.as_deref(),
                                method,
                                &uri_path,
                                &query_string,
                                &resp,
                            );
                        }

                        (resp, "php")
                    } else {
                        (error_response(StatusCode::FORBIDDEN, "403 Forbidden"), "error")
                    }
                } else if let Some(canonical_root) = self.contained_canonical_root(&site_roots) {
                    // #395 (security half): run the request phase (fail-closed)
                    // BEFORE the file is read, so an auth/gate module can deny a
                    // static asset — the sensitive bytes never leave disk. On
                    // the PHP path this happens inside `handle_php`; the static
                    // path had no request phase at all before this. A REWRITE's
                    // path/header overrides are ignored here (the file is
                    // already resolved and no PHP runs); only RESPOND and
                    // appended response headers apply.
                    match self.static_request_phase(
                        mw_req_headers.as_deref(),
                        method,
                        &uri_path,
                        &query_string,
                        effective_addr,
                        site_key.as_deref(),
                        &host,
                        is_https,
                        site_roots.preview_gate.as_ref(),
                        site_roots.preview_gate_repo.as_deref(),
                    ) {
                        StaticGate::Respond(resp) => (resp, "middleware"),
                        StaticGate::Continue(extra_headers) => {
                            let resp = static_files::serve_file(
                                &canonical_root,
                                &fs_path,
                                accepts_gzip,
                                accepts_br,
                                &self.cache_control,
                                self.compression,
                                self.etag,
                                if_none_match.as_deref(),
                                self.file_cache.as_deref(),
                            )
                            .await;
                            (apply_response_headers(resp, &extra_headers), "static")
                        }
                    }
                } else {
                    (error_response(StatusCode::NOT_FOUND, "404 Not Found"), "error")
                }
            }
            Resolved::Status(code) => {
                // Worker mode: the booted framework owns routing (Octane/
                // RoadRunner model), so every request that isn't a static asset
                // goes to the worker entrypoint rather than 404ing on a missing
                // file. The framework decides the real status (incl. its own
                // 404). fpm mode keeps the literal fallback status.
                if self.worker_pool.is_some() {
                    // SCRIPT_FILENAME is nominal in worker mode (the worker
                    // script is the entrypoint); use the conventional front
                    // controller path so $_SERVER looks familiar to frameworks.
                    let script = site_root.join("index.php");
                    // The PHP ETag cache applies to front-controller routes
                    // exactly as to a request for an existing `.php` file —
                    // in worker mode most dynamic pages arrive here.
                    if php_etag_cacheable
                        && let Some(not_modified) = self.php_etag_cache_hit(
                            site_key.as_deref(),
                            method,
                            &uri_path,
                            &query_string,
                            if_none_match.as_deref(),
                        )
                    {
                        return Ok((not_modified, "php"));
                    }
                    let resp = self
                        .handle_php(
                            req,
                            effective_addr,
                            is_https,
                            script,
                            accepts_gzip,
                            accepts_br,
                            site_roots.clone(),
                            site_key.clone(),
                            None,
                            rewrite.clone(),
                        )
                        .await;
                    if php_etag_cacheable {
                        self.php_etag_cache_update(
                            site_key.as_deref(),
                            method,
                            &uri_path,
                            &query_string,
                            &resp,
                        );
                    }
                    (resp, "php")
                } else {
                    let status = StatusCode::from_u16(code).unwrap_or(StatusCode::NOT_FOUND);
                    (
                        error_response_owned(
                            status,
                            format!("{code} {}", status.canonical_reason().unwrap_or("Error")),
                        ),
                        "error",
                    )
                }
            }
        };

        // Apply custom response headers to all responses.
        self.apply_response_headers(&mut response);

        // Response phase: let response-capable middleware transform the
        // generated response (compression, ETag, header injection) in reverse
        // chain order. Runs on PHP, static, worker-buffered, and error
        // responses alike — this is what makes those transforms (and #395's
        // transform half) apply to static files, not just PHP. Buffered
        // responses only; a streamed body bypasses it (see the method).
        // Applied AFTER the server's configured headers so a module can see
        // and override them.
        if self.middleware_chain.as_ref().is_some_and(|c| c.has_response_phase()) {
            response = self
                .run_response_phase(
                    response,
                    mw_req_headers.as_deref(),
                    method,
                    &uri_path,
                    &query_string,
                    effective_addr,
                    site_key.as_deref(),
                    &host,
                    is_https,
                    site_roots.preview_gate_repo.as_deref(),
                )
                .await;
        }

        Ok((response, handler))
    }

    /// Resolve a request through the `fallback` chain.
    ///
    /// Each entry except the last is tested against the filesystem.
    /// The last entry is the fallback — either a rewrite target or `=NNN`
    /// status code.
    fn resolve_fallback(
        &self,
        uri_path: &str,
        query_string: &str,
        doc_root: &Path,
        index_files: &[String],
        fallback_chain: &[String],
    ) -> Resolved {
        // One resolution often asks about the same path more than once: with
        // the default chain, `/` probes the document root and its index files
        // for `$uri` and again for `$uri/` (which expands to `//`, the same
        // directory), then the rewrite target `/index.php` that was already
        // probed as an index file. Each lookup is a `statx` (through overlayfs
        // and the LSM in a container), so they are memoised for the duration
        // of this call only — never across requests, so a file that appears
        // or disappears is seen by the very next request.
        Self::resolve_fallback_in(
            &mut FsKindMemo::default(),
            uri_path,
            query_string,
            doc_root,
            index_files,
            fallback_chain,
        )
    }

    /// [`Router::resolve_fallback`] against a caller-owned lookup memo.
    fn resolve_fallback_in(
        memo: &mut FsKindMemo,
        uri_path: &str,
        query_string: &str,
        doc_root: &Path,
        index_files: &[String],
        fallback_chain: &[String],
    ) -> Resolved {
        if fallback_chain.is_empty() {
            return Resolved::Status(404);
        }

        let (probes, fallback) = fallback_chain.split_at(fallback_chain.len() - 1);

        for entry in probes {
            let expanded = expand_variables(entry, uri_path, query_string);
            if let Some(path) = Self::probe_path(memo, &expanded, doc_root, index_files) {
                return Resolved::File(path);
            }
        }

        let last = &fallback[0];
        if let Some(code) = last.strip_prefix('=') {
            let code = code.parse().unwrap_or(404);
            Resolved::Status(code)
        } else {
            let expanded = expand_variables(last, uri_path, query_string);
            let (rewrite_path, _) = split_path_query(&expanded);
            let fs_path = doc_root.join(rewrite_path.trim_start_matches('/'));
            if memo.is_file(&fs_path) { Resolved::File(fs_path) } else { Resolved::Status(404) }
        }
    }

    /// Probe a single `fallback` entry against the filesystem.
    fn probe_path(
        memo: &mut FsKindMemo,
        expanded: &str,
        doc_root: &Path,
        index_files: &[String],
    ) -> Option<PathBuf> {
        let (path_part, _) = split_path_query(expanded);

        if path_part.ends_with('/') {
            let dir = doc_root.join(path_part.trim_start_matches('/'));
            if memo.is_dir(&dir) {
                for index in index_files {
                    let candidate = dir.join(index);
                    if memo.is_file(&candidate) {
                        return Some(candidate);
                    }
                }
            }
            None
        } else {
            let fs_path = doc_root.join(path_part.trim_start_matches('/'));
            if memo.is_file(&fs_path) { Some(fs_path) } else { None }
        }
    }

    /// Handle a PHP request by executing it in a blocking task.
    ///
    /// `site_key` is the canonical site key [`Router::resolve_site`] matched for
    /// this request (`None` when the host names no known vhost). Every
    /// per-tenant value below is derived from it rather than from the `Host`
    /// header, so the database, the wire credential, the KV keyspace and the
    /// document root cannot name different tenants — see [`ResolvedSite`].
    /// Resolve this vhost's WebSocket entrypoint — `index_files` semantics for
    /// the upgrade path.
    ///
    /// Tries `[server] websocket_files` in order against the **resolved**
    /// document root and returns the first that exists. `None` means this vhost
    /// has not opted into WebSockets, which the caller turns into a 404.
    ///
    /// Each candidate is containment-checked even though the names are
    /// operator-supplied rather than client-supplied: an entry may legitimately
    /// contain a separator (`"public/ws.php"`), so `..` or an absolute path
    /// must not be able to escape the vhost. A name that resolves outside the
    /// document root is skipped with a warning rather than silently served.
    fn resolve_websocket_script(&self, roots: &SiteRoots, names: &[String]) -> Option<PathBuf> {
        let site_root = roots.document_root.as_path();
        for name in names {
            let candidate = site_root.join(name);
            if !candidate.is_file() {
                continue;
            }
            if !self.php_script_contained(&candidate, roots) {
                tracing::warn!(
                    entry = %name,
                    root = %site_root.display(),
                    "ignoring a [server] websocket_files entry that resolves outside the \
                     document root"
                );
                continue;
            }
            return Some(candidate);
        }
        None
    }

    /// Answer a WebSocket upgrade request.
    ///
    /// Order matters, and every step before the handshake is a refusal that
    /// costs no socket:
    ///
    /// 1. **Entrypoint** — no `websocket_files` entry on disk ⇒ `404`, never a
    ///    fallthrough.
    /// 2. **Handshake** — a missing key or a `Sec-WebSocket-Version` other than
    ///    13 ⇒ `400` advertising version 13.
    /// 3. **Transport** — no `OnUpgrade` extension (HTTP/2, HTTP/3) ⇒ `400`.
    /// 4. **Tenant** — no canonical site key on a multi-vhost node ⇒ `404`. A
    ///    connection with no tenant identity would have no registry scope, so
    ///    it is refused rather than created unreachable.
    /// 5. **Capacity** — registry caps ⇒ `503`.
    /// 6. **`connect`** — the entrypoint runs with the real request. Non-2xx is
    ///    returned to the client verbatim and the reserved connection is
    ///    released. This is the only point at which an upgrade can be refused
    ///    by application code, which is why authentication belongs here.
    /// 7. **`101`** — the socket is handed to a session task.
    #[allow(clippy::too_many_arguments)]
    async fn handle_websocket_upgrade<B>(
        &self,
        mut req: Request<B>,
        runtime: &Arc<crate::websocket::WsRuntime>,
        remote_addr: SocketAddr,
        is_https: bool,
        site_roots: &SiteRoots,
        websocket_files: &[String],
        site_key: Option<String>,
    ) -> Response<ServerBody>
    where
        B: RequestBody,
    {
        // The entrypoint is resolved against the WEB root, same as an HTTP
        // request's index files — a `websocket.php` above the web root is not
        // publicly routable and must not become one over an upgrade.
        let site_root = site_roots.document_root.as_path();
        let Some(script) = self.resolve_websocket_script(site_roots, websocket_files) else {
            tracing::debug!(
                root = %site_root.display(),
                "websocket upgrade refused: this vhost has no [server] websocket_files entrypoint"
            );
            return error_response(StatusCode::NOT_FOUND, "404 Not Found");
        };

        let Some(handshake_key) = crate::websocket::handshake_key(req.headers()) else {
            return crate::websocket::bad_handshake("handshake");
        };

        // Only the HTTP/1.1 path carries an upgrade handle. HTTP/2 and HTTP/3
        // requests never reach here (`is_upgrade_request` requires HTTP/1.1),
        // but the check is what makes that a fact rather than an assumption.
        let Some(upgrade) = crate::websocket::take_upgrade(&mut req) else {
            return crate::websocket::bad_handshake("transport");
        };

        // The router must be shared (`Router::share`) for a session to outlive
        // this request. Unreachable in a real server; a stack-allocated router
        // in a unit test would land here.
        let Some(router) = self.self_weak.upgrade() else {
            tracing::error!(
                "websocket upgrade refused: this router was not created with Router::share()"
            );
            return error_response(StatusCode::SERVICE_UNAVAILABLE, "503 Service Unavailable");
        };

        let server_name = extract_server_name(&req);
        // The registry scope comes from the SAME derivation as the database,
        // KV and OPcache identities — one canonical site key (issue #293),
        // pinned here and carried by the connection for its whole life.
        let Some(site_scope) = self.site_identities(site_key.as_deref()).ws else {
            tracing::debug!(
                host = %server_name,
                "websocket upgrade refused: host matched no virtual host, so the connection \
                 would have no tenant identity"
            );
            return error_response(StatusCode::NOT_FOUND, "404 Not Found");
        };

        let registered = match runtime.registry.register(&site_scope) {
            Ok(registered) => registered,
            Err(e) => {
                tracing::warn!(site = %site_scope, %e, "websocket upgrade refused");
                return crate::websocket::registry_full(e);
            }
        };

        // Captured before `handle_php` consumes the request, and replayed on
        // every later event so `$_SERVER` stays stable for the connection.
        let uri = req.uri().clone();
        let headers = req.headers().clone();

        let session = crate::websocket::WsSession {
            router,
            site_key: site_key.clone(),
            connection_id: registered.id.clone(),
            script: script.clone(),
            roots: site_roots.clone(),
            remote_addr,
            is_https,
            uri,
            headers,
        };

        // `connect` runs BEFORE the handshake completes, on the real request —
        // so it sees the cookies, query string and headers that authentication
        // needs. Compression is off: this response is either a refusal (small)
        // or discarded.
        let connect = self
            .handle_php(
                req,
                remote_addr,
                is_https,
                script,
                false,
                false,
                site_roots.clone(),
                site_key,
                Some(crate::websocket::WsEvent {
                    kind: crate::websocket::WsEventKind::Connect,
                    connection_id: registered.id.clone(),
                    opcode: None,
                }),
                // WebSocket upgrades are resolved before the rewrite stage, so
                // no `[[rewrite]]` rule applies to them.
                None,
            )
            .await;
        counter!("ephpm_ws_events_total", "event" => "connect").increment(1);

        if !connect.status().is_success() {
            // Application-level refusal (API-Gateway `$connect` semantics).
            // Release the reservation and hand the script's own response back
            // to the client — status, headers and body — so a 401 with a
            // WWW-Authenticate header works exactly as it does over HTTP.
            runtime.registry.unregister(&registered.id);
            counter!("ephpm_ws_connect_rejected_total").increment(1);
            tracing::debug!(
                status = connect.status().as_u16(),
                "websocket upgrade refused by the connect handler"
            );
            return connect;
        }

        tracing::debug!(conn = %registered.id, "websocket connection established");
        tokio::spawn(crate::websocket::run_session(
            session,
            upgrade,
            Arc::clone(runtime),
            registered.rx,
            registered.control,
            self.request_timeout,
        ));

        crate::websocket::switching_protocols(&handshake_key)
    }

    /// Dispatch one WebSocket lifecycle event through the ordinary PHP path.
    ///
    /// The entry point session tasks use. Compression is disabled (nothing
    /// reads the response body) and the event's `$_SERVER` context rides along
    /// in `ws_event`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn handle_php_event(
        &self,
        req: Request<http_body_util::Full<Bytes>>,
        remote_addr: SocketAddr,
        is_https: bool,
        script: PathBuf,
        roots: SiteRoots,
        site_key: Option<String>,
        event: crate::websocket::WsEvent,
    ) -> Response<ServerBody> {
        self.handle_php(
            req,
            remote_addr,
            is_https,
            script,
            false,
            false,
            roots,
            site_key,
            Some(event),
            // A WebSocket event's script is already resolved; rewrites do not
            // apply on this lane.
            None,
        )
        .await
    }

    ///
    /// `ws_event` marks this execution as a WebSocket lifecycle event rather
    /// than an HTTP request. It changes exactly two things and nothing else —
    /// the `$_SERVER` entries it contributes (`WS_EVENT`, `WS_CONNECTION_ID`,
    /// `WS_OPCODE`) and which limit bounds the body — so a WebSocket event and
    /// an HTTP request are the same execution in every way that affects
    /// isolation: same per-site database session, same KV keyspace, same
    /// `open_basedir` / temp / session sandbox, same OPcache vhost, same crash
    /// guard, same engine.
    #[allow(clippy::too_many_arguments)]
    async fn handle_php<B>(
        &self,
        req: Request<B>,
        remote_addr: SocketAddr,
        is_https: bool,
        script_filename: PathBuf,
        accepts_gzip: bool,
        accepts_br: bool,
        roots: SiteRoots,
        site_key: Option<String>,
        ws_event: Option<crate::websocket::WsEvent>,
        rewrite: Option<AppliedRewrite>,
    ) -> Response<ServerBody>
    where
        B: RequestBody,
    {
        // Split the two roots apart exactly once. `document_root` is what PHP
        // sees as `$_SERVER['DOCUMENT_ROOT']` (the web root — frameworks resolve
        // asset URLs against it); `site_container` is the isolation boundary. The
        // two are the same path unless the per-site web-root convention moved
        // this vhost's root — see `SiteRoots`.
        let SiteRoots {
            document_root,
            container: site_container,
            auto_prepend_file,
            preview_gate,
            preview_gate_repo,
            // Both diagnostic; `unusable` was already turned into a 503 at the
            // single gate in `handle`, so a request that reaches PHP has an
            // override that was fully honoured.
            unusable: _,
            unknown_keys: _,
            // Rewrites are evaluated in `handle_inner` before script
            // resolution, not here — by the time a request reaches `handle_php`
            // the path/query already reflect any match (see the `rewrite` arg).
            rewrites: _,
            // This vhost's operator-declared environment, injected into its
            // own request's `$_SERVER` below (finding F1, half b).
            env: site_env,
            // This vhost's per-site concurrency overrides (F-DoS-1), resolved
            // against the global defaults at the admission gate below.
            limits: site_limits,
        } = roots;
        // Per-site PHP rate cap (`[server.limits] per_site_rate`, enabled by
        // default under `[server] preview`). Enforced HERE — the single point
        // every PHP dispatch converges on (the per-request pool and
        // worker mode via `handle_php_worker`) — so it runs before any PHP
        // work but after the cheap non-PHP exits (static files, PHP-ETag-cache
        // 304s), which are deliberately not counted: PHP CPU is what a viral
        // preview eats, not sendfile.
        //
        // Keyed by the canonical site key `resolve_site` returned, NEVER
        // re-derived from the Host header (issues #290/#291). No key
        // (unmatched host, or single-site mode) = no per-site cap.
        if let (Some(limiter), Some(key)) = (self.limiter.as_deref(), site_key.as_deref())
            && !limiter.check_site_rate(key)
        {
            counter!("ephpm_site_rate_limited_total").increment(1);
            let retry_after = limiter.site_retry_after_secs();
            let mut resp = error_response(StatusCode::TOO_MANY_REQUESTS, "429 Too Many Requests");
            if let Ok(value) = hyper::header::HeaderValue::from_str(&retry_after.to_string()) {
                resp.headers_mut().insert(hyper::header::RETRY_AFTER, value);
            }
            return resp;
        }

        let method = req.method().to_string();
        // `method` is the client's raw verb and belongs in PHP's `$_SERVER`,
        // never in a Prometheus label — that is exactly what
        // `method_metric_label` exists to prevent (see `handle`): standard
        // verbs map to a `&'static str`, everything else collapses to
        // `"OTHER"`, so random verbs can't explode the series count or cost
        // a `String` allocation per request on the hot path.
        let method_label: &'static str = method_metric_label(req.method());
        // REQUEST_URI / path / QUERY_STRING come from a matched `[[rewrite]]`
        // rule when one applies, so the executing script sees the rewritten
        // target (`/l.php`, `i=AAA/BBB/CCC`) rather than the original client
        // URI — the query reaches PHP as `$_SERVER['QUERY_STRING']` and `$_GET`
        // with slashes preserved. With no rewrite (the common case) they are
        // derived from the request exactly as before. The method and body are
        // always taken from `req`, so a rewritten POST still delivers its body.
        let (mut uri, mut path, query_string) = match &rewrite {
            Some(rw) => {
                let uri = if rw.query.is_empty() {
                    rw.path.clone()
                } else {
                    format!("{}?{}", rw.path, rw.query)
                };
                (uri, rw.path.clone(), rw.query.clone())
            }
            None => (
                request_uri_origin_form(&req),
                req.uri().path().to_string(),
                req.uri().query().unwrap_or("").to_string(),
            ),
        };
        let protocol = format!("{:?}", req.version());
        let mut headers = extract_headers(req.headers(), &self.ingest_strip_headers);
        // Lossy, not `to_str().ok()`: a `Content-Type` with a non-ASCII
        // parameter (e.g. a UTF-8 multipart `name=`) must not vanish — see the
        // obs-text handling in `extract_headers`.
        let content_type = req
            .headers()
            .get("content-type")
            .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned());
        let server_name = extract_server_name(&req);

        // Reject oversized request bodies before reading.
        //
        // Skipped for WebSocket events: their payload is a frame the codec
        // already bounded by `[server.websocket] max_message_size`, and it is
        // in an in-memory body we built ourselves. Applying
        // `[server.request] max_body_size` on top would silently cap WebSocket
        // messages at the HTTP body limit — two unrelated knobs, one of which
        // the operator did not think they were setting.
        if ws_event.is_none()
            && let Some(resp) = self.check_body_size(&req)
        {
            return resp;
        }

        let server_port = self.server_port;

        // Content-Length (if declared) drives the worker-mode buffer-vs-stream
        // decision below. Read here — before the body may be consumed for
        // middleware buffering.
        let content_length: Option<u64> = req
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok());
        // Shapes the 400 for a body that fails to read (`Connection: close`
        // on HTTP/1.x only).
        let req_version = req.version();
        // The body's own exact length, when the transport knows it without a
        // Content-Length header — notably `0` for a request that carries no
        // body at all (an HTTP/1 GET with neither Content-Length nor
        // Transfer-Encoding). Read before the body may be consumed.
        let body_exact_len: Option<u64> = hyper::body::Body::size_hint(req.body()).exact();

        // Optional request-body buffering for middleware (`[server.request]
        // middleware_body_limit`). When enabled AND a chain is mounted, buffer
        // the body up front so the chain's `request_body` accessor can inspect
        // it (webhook/HMAC, CSRF-with-body); the SAME bytes are then handed to
        // PHP, so the body still arrives intact. When disabled (the default)
        // the chain runs before the body is read — a RESPOND never pays for the
        // transfer — and `req` flows unbuffered to the dispatch below.
        //
        // `req` becomes an `Option` so it can be consumed conditionally: taken
        // for buffering, or left intact for the streaming/buffered dispatch.
        // WebSocket events (synthetic, codec-bounded bodies) skip this.
        let mut req = Some(req);
        let buffer_body =
            self.middleware_body_limit > 0 && self.middleware_chain.is_some() && ws_event.is_none();
        let mut prebuffered: Option<Vec<u8>> = if buffer_body {
            let taken = req.take().expect("request present before body buffering");
            match self.collect_body_capped(taken).await {
                Ok(bytes) => {
                    #[allow(clippy::cast_precision_loss)]
                    histogram!("ephpm_http_request_body_bytes", "method" => method_label)
                        .record(bytes.len() as f64);
                    Some(bytes)
                }
                Err(rejected) => return *rejected,
            }
        } else {
            None
        };

        // Native middleware chain. v1: every module sees the original request;
        // accumulated REWRITE overrides are applied here, after the chain.
        // CONTINUE/REWRITE response headers are appended to whatever response
        // this request ultimately produces (PHP output or an error page). The
        // `request_body` accessor exposes up to `middleware_body_limit` bytes of
        // the buffered body (empty when buffering is off).
        // Per-site access gate (#487): runs BEFORE the global chain and BEFORE
        // PHP, fail-closed. It denies an unauthenticated request to a gated
        // preview (redirect to login / 403) exactly as `static_request_phase`
        // denies a static asset, so a gated preview's PHP is as unreachable as
        // its files. Only a `Respond` matters — the gate admits (`Continue`) or
        // denies (`Respond`); it never rewrites the request.
        if let Some(gate) = preview_gate.as_ref() {
            let ctx = ephpm_middleware::host::RequestCtx::new(
                &method,
                &path,
                &query_string,
                &remote_addr.ip().to_string(),
                site_key.as_deref().unwrap_or(""),
                &headers,
            )
            .with_scheme(is_https)
            .with_host(&normalize_host_key(&server_name))
            // Harmless here (this is the per-site verifier, not the issuer), set
            // for consistency with the global-chain ctx below.
            .with_gate_repo(preview_gate_repo.as_deref().unwrap_or(""));
            let verdict = {
                let _kv_scope = ephpm_middleware::host::enter_site_kv(
                    self.middleware_kv_store(site_key.as_deref()),
                );
                gate.invoke(&ctx)
            };
            if let ephpm_middleware::builtin::Verdict::Respond { status, body, headers } = verdict {
                return middleware_response(status, body, &headers);
            }
        }

        let mut mw_response_headers: Vec<(String, String)> = Vec::new();
        if let Some(ref chain) = self.middleware_chain {
            let body_view: &[u8] = prebuffered.as_deref().map_or(&[], |b| {
                let cap = usize::try_from(self.middleware_body_limit).unwrap_or(usize::MAX);
                &b[..b.len().min(cap)]
            });
            // The vhost identity handed to modules is the CANONICAL site key
            // (`""` = matched no vhost, which the accessor turns into NULL) —
            // never the raw `Host`. Modules use it as a tenant identity in
            // authorization decisions, so it has to be the same derivation the
            // database file and KV keyspace use (issue #390).
            let ctx = ephpm_middleware::host::RequestCtx::new(
                &method,
                &path,
                &query_string,
                &remote_addr.ip().to_string(),
                site_key.as_deref().unwrap_or(""),
                &headers,
            )
            .with_scheme(is_https)
            .with_host(&normalize_host_key(&server_name))
            // Load-bearing: the OAuth issuer (github-auth) runs on this global
            // chain, and its `start_login` seals this preview's repo into the
            // signed OAuth state. Router-populated only — never a request header.
            .with_gate_repo(preview_gate_repo.as_deref().unwrap_or(""))
            .with_body(body_view);
            // Scope the chain's KV callbacks to this request's vhost keyspace
            // (issue #376) — the same store PHP gets below. The guard is held
            // across the synchronous `evaluate` only and dropped before any
            // `.await`: it is thread-local state, and a suspended task can
            // resume on a different tokio worker.
            let verdict = {
                let _kv_scope = ephpm_middleware::host::enter_site_kv(
                    self.middleware_kv_store(site_key.as_deref()),
                );
                chain.evaluate(&ctx, &path)
            };
            match verdict {
                crate::middleware::ChainVerdict::Respond { status, body, headers } => {
                    return middleware_response(status, body, &headers);
                }
                crate::middleware::ChainVerdict::Continue {
                    rewrite_path,
                    header_overrides,
                    response_headers,
                } => {
                    mw_response_headers = response_headers;
                    for (name, value) in header_overrides {
                        override_header(&mut headers, name, value);
                    }
                    if let Some(new_path) = rewrite_path {
                        // A path rewrite affects REQUEST_URI (and PATH) only —
                        // documented v1 behavior. Script resolution already
                        // happened in handle_inner, so the fpm path keeps
                        // executing the originally resolved script. Worker
                        // mode is fully rewritten: the booted framework routes
                        // on REQUEST_URI, which we rebuild here.
                        uri = if query_string.is_empty() {
                            new_path.clone()
                        } else {
                            format!("{new_path}?{query_string}")
                        };
                        path = new_path;
                    }
                }
            }
        }

        // Worker mode: dispatch to the persistent worker pool instead of the
        // per-request pool. The whole handler is already wrapped in the
        // outer request timeout, so a starved queue becomes a 504.
        //
        // Large / unknown-length bodies STREAM into the worker (Phase 3): the
        // hyper `Incoming` body is read frame-by-frame by a task feeding a
        // bounded channel the worker drains, so ePHPm never holds the whole
        // body in memory. Small bodies keep the cheaper buffered path. A body
        // already buffered for middleware skips streaming and is handed over
        // directly (its histogram was recorded when it was buffered).
        if let Some(pool) = self.worker_pool.clone() {
            let (worker_body, body_overflow) = if let Some(bytes) = prebuffered.take() {
                (ephpm_php::worker_bridge::WorkerBody::Buffered(bytes), None)
            } else if worker_body_should_stream(
                self.worker_stream_threshold,
                content_length,
                body_exact_len,
            ) {
                let (body, overflow) = stream_request_body(
                    req.take().expect("request present for streaming"),
                    content_length,
                    self.max_body_size,
                );
                (body, Some(overflow))
            } else {
                // The Content-Length pre-check already 413'd declared-large
                // bodies; `Limited` catches chunked / lying clients on the
                // buffered path (`Err` on exceeding the cap).
                let bytes = if self.max_body_size > 0 {
                    let cap = usize::try_from(self.max_body_size).unwrap_or(usize::MAX);
                    let taken = req.take().expect("request present for buffered worker body");
                    match http_body_util::Limited::new(taken, cap).collect().await {
                        Ok(collected) => collected.to_bytes().to_vec(),
                        Err(err) => {
                            return apply_response_headers(
                                body_read_failure(&*err, req_version),
                                &mw_response_headers,
                            );
                        }
                    }
                } else {
                    let taken = req.take().expect("request present for buffered worker body");
                    match taken.collect().await {
                        Ok(collected) => collected.to_bytes().to_vec(),
                        Err(err) => {
                            return apply_response_headers(
                                body_read_failure(&err, req_version),
                                &mw_response_headers,
                            );
                        }
                    }
                };
                #[allow(clippy::cast_precision_loss)]
                histogram!("ephpm_http_request_body_bytes", "method" => method_label)
                    .record(bytes.len() as f64);
                (ephpm_php::worker_bridge::WorkerBody::Buffered(bytes), None)
            };

            let resp = self
                .handle_php_worker(
                    &pool,
                    method,
                    uri,
                    path,
                    query_string,
                    &script_filename,
                    document_root,
                    headers,
                    worker_body,
                    content_type,
                    remote_addr,
                    server_name,
                    site_key.as_deref(),
                    server_port,
                    is_https,
                    protocol,
                    accepts_gzip,
                    accepts_br,
                )
                .await;

            // The streaming cap tripped mid-body: whatever the worker made of
            // the truncated body, the request as sent was over the limit — the
            // client gets a 413, exactly as the Content-Length pre-check would
            // have produced. A body that failed to *read* (malformed chunked
            // framing, a reset stream) reached the worker as a short body
            // ending in a clean EOF; the request as sent was malformed, so the
            // client gets a 400 rather than whatever PHP made of the fragment.
            if let Some(outcome) = body_overflow {
                match outcome.load(std::sync::atomic::Ordering::Acquire) {
                    STREAM_BODY_OVERFLOW => {
                        return apply_response_headers(
                            error_response(StatusCode::PAYLOAD_TOO_LARGE, "413 Payload Too Large"),
                            &mw_response_headers,
                        );
                    }
                    STREAM_BODY_FAILED => {
                        return apply_response_headers(
                            crate::framing::bad_request(req_version),
                            &mw_response_headers,
                        );
                    }
                    _ => {}
                }
            }
            return apply_response_headers(resp, &mw_response_headers);
        }

        // fpm path buffers the whole body; cap chunked / lying clients the same
        // way the Content-Length pre-check caps declared bodies. A WebSocket
        // event's body was bounded by the codec, not by this knob (see the
        // `check_body_size` skip above), so it takes the uncapped branch. A body
        // already buffered for middleware is reused as-is (its histogram was
        // recorded when it was buffered).
        let body = if let Some(bytes) = prebuffered.take() {
            bytes
        } else {
            let bytes = if self.max_body_size > 0 && ws_event.is_none() {
                let cap = usize::try_from(self.max_body_size).unwrap_or(usize::MAX);
                let taken = req.take().expect("request present for fpm body");
                match http_body_util::Limited::new(taken, cap).collect().await {
                    Ok(collected) => collected.to_bytes().to_vec(),
                    Err(err) => {
                        return apply_response_headers(
                            body_read_failure(&*err, req_version),
                            &mw_response_headers,
                        );
                    }
                }
            } else {
                let taken = req.take().expect("request present for fpm body");
                match taken.collect().await {
                    Ok(collected) => collected.to_bytes().to_vec(),
                    // A body that failed to read (malformed chunked framing, an
                    // HTTP/3 body disagreeing with its Content-Length, a reset
                    // stream) used to run PHP with an empty body.
                    Err(err) => {
                        return apply_response_headers(
                            body_read_failure(&err, req_version),
                            &mw_response_headers,
                        );
                    }
                }
            };
            #[allow(clippy::cast_precision_loss)]
            histogram!("ephpm_http_request_body_bytes", "method" => method_label)
                .record(bytes.len() as f64);
            bytes
        };

        let multi_tenant_kv = self.multi_tenant_kv.clone();
        let vhost_open_basedir = self.sites_dir.is_some() && self.open_basedir;
        // Per-request tenant identities, all from the one canonical site key
        // that also selected `document_root` — so `<dir>/<key>.db`, the injected
        // `pdo_mysql` credential and the KV keyspace all belong to the vhost
        // whose code is about to run (issue #290). `db` is `None` for a host
        // that matched no vhost, so `ephpm_db_*` reports "no per-site database
        // context" instead of minting `<that host>.db` (issue #291).
        let SiteIdentities {
            db: db_site_key,
            kv: kv_site_key,
            opcache: vhost_name,
            ws: ws_site_scope,
        } = self.site_identities(site_key.as_deref());

        // Per-vhost eBPF tag input: `Some` only when the feature is on AND this
        // request matched a vhost (site_key is `None` for an unmatched Host,
        // which gets no tag — exactly like it gets no per-site DB/KV identity).
        // Cloned before the closure alongside the other `*_site_key` captures so
        // the `move` closure owns it. Consumed inside `run_php`, where a guard
        // tags the executing thread and clears it on that same thread on return.
        let ebpf_tag: Option<(Arc<crate::tenant_ebpf::TenantEbpf>, String)> =
            match (self.tenant_ebpf.as_ref(), site_key.as_deref()) {
                (Some(e), Some(k)) => Some((Arc::clone(e), k.to_owned())),
                _ => None,
            };

        // The canonical site key for the per-site function-capability gate.
        // Cloned for the `move` closure and set on the executing thread before
        // any tenant code runs. This is the one authoritative per-request site
        // identity — NOT re-derived from `Host`, and distinct from the DB key
        // (which is `None` outside per-site-database mode): a capability grant
        // must work in any multi-tenant deployment. `None` (unmatched Host)
        // clears it so a reused thread carries no previous request's identity
        // into a gated call.
        let cap_site_key: Option<String> = site_key.clone();

        // In multi-tenant mode, give this vhost its OWN temp + session
        // directories (issue #276). Resolved and created here, in the async
        // context, off the resolved (traversal-safe) document root; the paths
        // are moved into the blocking closure and applied as per-request INI
        // (open_basedir temp component, sys_temp_dir, upload_tmp_dir,
        // session.save_path) so no two tenants share `/tmp`.
        //
        // Derived from the site **container**, not the web root: the state root
        // must name the tenant, and it must keep naming the same tenant when a
        // site gains or loses a `public/` directory — otherwise adding a web
        // root would silently orphan that site's existing sessions and uploads.
        let vhost_dirs = if vhost_open_basedir {
            Some(self.ensure_vhost_private_dirs(&site_container))
        } else {
            None
        };
        // This vhost's `auto_prepend_file`, rendered once here rather than per
        // execution: the path is already absolute, containment-checked and
        // verbatim-stripped by `site_overrides`, so all that remains is the
        // `OsStr` -> `str` conversion the FFI needs. `None` for every site that
        // declared none, in single-site mode, and in worker mode.
        let site_prepend: Option<String> =
            auto_prepend_file.as_deref().map(|p| p.to_string_lossy().into_owned());

        // disable_shell_exec is applied globally via the generated php.ini
        // (zend_disable_functions runs once at MINIT and removes the
        // functions from the function table; runtime ini changes don't
        // re-disable them). Wiring lives in `crates/ephpm/src/main.rs`.

        // Per-site declared environment (finding F1, half b). These are the
        // tenant's `[env]` entries, which reach the tenant's `$_SERVER` per
        // request and thread-local, never the process `environ`, so one tenant's
        // declared env is invisible to another's PHP. `site_overrides::resolve_env`
        // has already rejected every name ePHPm injects itself — DB_*/WS_*/
        // EPHPM_*/HTTP_*/PHP_AUTH_*/DATABASE_URL and the core CGI vars
        // (REMOTE_ADDR, HTTPS, SCRIPT_FILENAME, DOCUMENT_ROOT, …) — so an `[env]`
        // entry can never shadow the request's own values, which matters because
        // env vars are appended to `$_SERVER` *after* the core CGI vars and
        // `php_register_variable` is last-wins. The server's own DB/KV additions
        // below sit after `site_env` in this vector, so ePHPm's value still wins
        // for those regardless.
        let mut env_vars: Vec<(String, String)> = site_env;
        // Build EPHPM_REDIS_* env vars for multi-tenant RESP auth injection,
        // plus DB_* env vars for framework auto-discovery.
        env_vars.extend(self.build_kv_env_vars(kv_site_key.as_deref()));
        env_vars.extend_from_slice(&self.db_env_vars);
        // Per-site DB credentials, when the multi-tenant wire listener is up.
        // Reuses the site key already derived for the bridge, so `pdo_mysql`
        // and `ephpm_db_*` are guaranteed to name the same tenant.
        if let Some(key) = db_site_key.as_deref() {
            env_vars.extend(self.build_per_site_db_env_vars(key));
        }
        if let Some(ref id) = self.node_id {
            env_vars.push(("EPHPM_NODE_ID".to_string(), id.clone()));
        }
        // WebSocket lifecycle context. Present only for a WebSocket event, so
        // an ordinary request can distinguish the two with
        // `isset($_SERVER['WS_EVENT'])`.
        if let Some(ref event) = ws_event {
            env_vars.extend(event.server_vars());
        }
        // The connection the implicit `ephpm_ws_send($payload)` form acts on.
        // `None` for an ordinary HTTP request — and it is set either way, so
        // an event's id can never survive onto the next request that lands on
        // this blocking thread.
        let ws_connection_id = ws_event.as_ref().map(|event| event.connection_id.clone());

        // Phase-1 OPcache clustered invalidation: fast-path check outside the
        // execution-pool hop so a no-op costs one atomic load + one KV get and
        // never touches the blocking pool. When Decision::Invalidate fires, we
        // pass the version + vhost name down so the blocking closure can call
        // the FFI invalidator inside the PHP request lifecycle (must run on a
        // TSRM-registered thread with an active request).
        let invalidate_version = match self.opcache_watcher.check(&self.store, &vhost_name) {
            crate::opcache::Decision::NoOp => None,
            crate::opcache::Decision::Invalidate { version } => Some(version),
        };
        let opcache_watcher = invalidate_version.map(|_| self.opcache_watcher.clone());

        // PHP middleware lane (`library = "php:<path>"`, EXPERIMENTAL).
        //
        // Resolved against THIS request's `document_root` — the one
        // `resolve_site` returned — so in multi-tenant mode the mount names the
        // tenant's own file, executes in the tenant's own PHP context, and has
        // exactly the reach the tenant's `index.php` already has. There is no
        // path here by which a mount could read or run another tenant's code.
        //
        // The glob is matched against the post-native-chain `path`: PHP mounts
        // are the later phase, so they see the request as the native modules
        // left it.
        // Walked ONCE: `php_mounts` allocates, and the metric labels ride along
        // in the same pass so the closure can name a mount without reaching
        // back into the router. The `has_php_mounts` guard keeps all of it off
        // the hot path for every server that mounts no PHP middleware — the
        // default, and for now the overwhelming majority.
        let (php_middleware, php_middleware_names): (
            Vec<ephpm_php::request::PhpMiddleware>,
            Vec<String>,
        ) = match self.middleware_chain.as_ref() {
            Some(chain) if chain.has_php_mounts() => chain
                .php_mounts(&path)
                .into_iter()
                .map(|mount| {
                    (
                        ephpm_php::request::PhpMiddleware {
                            script: document_root.join(&mount.script),
                            config_json: mount.config_json.clone(),
                        },
                        mount.name.clone(),
                    )
                })
                .unzip(),
            _ => (Vec::new(), Vec::new()),
        };

        // The per-request execution body, run on a dedicated pool thread.
        // Every per-request dispatch runs this
        // exact closure, so per-request parity (per-site DB session, KV
        // keyspace, `open_basedir`/temp/session INI, OPcache invalidation, and
        // the `PhpRuntime::execute` bailout crash guard) is guaranteed by
        // construction — the same code runs; only the thread it lands on
        // differs.
        let run_php = move || -> Result<ephpm_php::response::PhpResponse, ephpm_php::PhpError> {
            // Tag this thread with its vhost id for the kernel bind/connect
            // hooks, BEFORE any tenant code runs. The guard clears tag[tid] when
            // it drops — on THIS pool thread, before it is reused. It is parked
            // with `hold_until_finished` rather than dropped when this closure
            // returns, because the request's PHP teardown (destructors,
            // RSHUTDOWN — this tenant's code) runs AFTER the closure, once the
            // pool has sent the response; the pool releases it after that
            // teardown on every exit path. The Drop is a pure bpf `delete_elem`
            // syscall, not a PHP call, so it never crosses PHP's setjmp/longjmp
            // boundary. A stale tag on a reused ZTS thread would be a
            // cross-tenant leak — this guard is the one hard invariant. `None`
            // (feature off, or a host that matched no vhost) writes nothing, so
            // there is nothing to clear. The shed / 503 / hung-thread paths
            // return before `run_php` runs at all, so they never write a tag.
            if let Some(guard) = ebpf_tag.as_ref().map(|(e, key)| e.tag_current_thread(key)) {
                crate::fpm_pool::hold_until_finished(guard);
            }

            // Scope KV store to this virtual host for multi-tenant isolation.
            // Keyed on the same identity the injected `EPHPM_REDIS_USERNAME`
            // names, so the in-process bridge and a RESP client reach one
            // keyspace.
            ephpm_php::kv_bridge::set_site_scope(kv_scope(
                multi_tenant_kv.as_ref(),
                kv_site_key.as_deref(),
            ));

            // Scope the embedded database to this virtual host: the bridge
            // resolves the tenant's own database from this key (per-site DB
            // isolation). `None` leaves the bridge on its single global
            // backend (single-site) — and clears any stale key so per-site
            // mode never silently reuses a previous request's tenant.
            ephpm_php::db_bridge::set_current_site(db_site_key.as_deref());

            // Scope per-site function capabilities to this vhost: the gate over
            // a granted builtin (e.g. `mail`) consults this to decide whether
            // the current request's site may call it. Set from the canonical
            // site key, independent of the database key above, and cleared
            // (`None`) for an unmatched Host so the gate fails closed.
            ephpm_php::capabilities::set_current_site(cap_site_key.as_deref());

            // Scope `ephpm_ws_*` to this virtual host. Derived from the SAME
            // canonical site key as the database and KV identities above, so a
            // script cannot reach a socket belonging to a tenant whose code it
            // is not running. `None` — a host that matched no vhost — clears
            // the scope, leaving this thread with no WebSocket capability at
            // all rather than the previous request's.
            ephpm_php::ws_bridge::set_current_site(ws_site_scope.as_deref());

            // And which connection the implicit `ephpm_ws_*` forms mean.
            // Cleared (`None`) for every non-WebSocket execution, so a
            // reused blocking thread cannot carry a previous event's
            // connection into an unrelated request.
            ephpm_php::ws_bridge::set_current_connection(ws_connection_id.as_deref());

            // Apply per-request PHP sandbox for multi-tenant isolation.
            // open_basedir varies per vhost (each site only sees its own
            // directory), so it has to be set per request. The C wrapper
            // uses STAGE_ACTIVATE to bypass OnUpdateBaseDir's
            // "must-be-tighter-than-current" check, since each site's path
            // is a peer rather than a subset of the previous one.
            //
            // Alongside open_basedir we point PHP's temp + session storage at
            // this vhost's OWN directories (issue #276). open_basedir is the
            // enforcement boundary: its only temp entry is this vhost's
            // state_root, so a tenant cannot read or write another tenant's
            // temp/session files even by absolute path. sys_temp_dir /
            // upload_tmp_dir / session.save_path then make PHP's own temp
            // writes (uploads, session files, tmpfile fallbacks) land inside
            // that permitted directory rather than tripping the basedir check.
            // session.save_path and upload_tmp_dir are re-read per request, so
            // each tenant's sessions/uploads are physically separated; the
            // files session handler keeps working, just per-site.
            //
            // THE invariant of the per-site web-root convention: the basedir
            // entry is the site **container**, never the web root. A Laravel
            // front controller's first statement is
            // `require __DIR__.'/../vendor/autoload.php'`; a sandbox narrowed to
            // `public/` fails it on request one. What the convention moves is the
            // HTTP surface (`document_root`, above) — not the sandbox.
            if let Some(dirs) = &vhost_dirs {
                let basedir = vhost_open_basedir_value(&site_container, &dirs.state_root);
                PhpRuntime::set_request_ini("open_basedir", &basedir);
                PhpRuntime::set_request_ini("sys_temp_dir", &dirs.temp.to_string_lossy());
                PhpRuntime::set_request_ini("upload_tmp_dir", &dirs.temp.to_string_lossy());
                PhpRuntime::set_request_ini("session.save_path", &dirs.sessions.to_string_lossy());
            }

            // Per-site `auto_prepend_file` (issue #463): the one channel by
            // which an operator's override file can hand a single vhost a PHP
            // file to run before its script. `php_execute_script` opens it with
            // ZEND_REQUIRE inside the very request configured above, so it
            // inherits this tenant's `open_basedir`, temp/session dirs, OPcache
            // vhost, database session and KV keyspace — the same argument that
            // makes the `php:` middleware lane multi-tenant-safe.
            //
            // The path is absolute and was containment-checked against the site
            // container when the override was read; PHP re-checks its realpath
            // against `open_basedir` when it opens it, so a post-validation
            // symlink swap fatals rather than reads.
            //
            // # Why the clear is explicit, and why it is conditional
            //
            // A directive naming *executable code* must not survive onto the
            // next request this thread serves — a neighbouring tenant running
            // another site's prepend would be the worst failure this file can
            // have. PHP already unwinds `set_request_ini` entries
            // (`zend_ini_deactivate()` runs before the next request's set is
            // applied), and driving real HTTP through a **one-thread** pool
            // confirms it: alternating tenants on the single shared PHP context,
            // the neighbour neither executes the prepend nor sees it in
            // `ini_get`. That is the same property per-vhost `open_basedir`
            // already rests on. The write below re-asserts it rather than
            // relying on it, because this directive is the one that names code.
            //
            // Conditional on having written one, rather than unconditional:
            // writing `""` on every request would clobber a global
            // `[php] ini_overrides` prepend for every site that declares none,
            // turning a documented setting off as a side effect. A thread that
            // has never written a per-site prepend leaves the directive
            // untouched; once it has, it takes responsibility for clearing it.
            // A replacement thread (wedged-thread recovery) starts `false` with
            // a fresh PHP context, which is the correct initial state.
            //
            // Known wrinkle, verified by probe and documented in the guide:
            // after a site's prepend is withdrawn, `ini_get('auto_prepend_file')`
            // on a thread that had run it can still *report* the old path even
            // though `php_execute_script` no longer runs anything — the value
            // PHP executes from is cleared, the string `ini_get` reports lags.
            // It is confined to the site that had the prepend (a different
            // vhost reads empty) and affects reporting only.
            if let Some(prepend) = &site_prepend {
                PhpRuntime::set_request_ini("auto_prepend_file", prepend);
                WROTE_SITE_PREPEND.with(|w| w.set(true));
            } else if WROTE_SITE_PREPEND.with(std::cell::Cell::get) {
                PhpRuntime::set_request_ini("auto_prepend_file", "");
                WROTE_SITE_PREPEND.with(|w| w.set(false));
            }

            // OPcache clustered invalidation (Phase 1): if the watcher told us
            // to invalidate, drop bytecode under this vhost's docroot BEFORE
            // executing the script. The OPcache calls need a live PHP request,
            // and between requests this pool thread has none (the previous one
            // was finished right after its response), so the walk is queued to
            // run inside THIS request, right after `php_request_startup()` and
            // before the script. mark_invalidated deduplicates so concurrent
            // requests coalesce on the per-vhost mutex.
            if let (Some(watcher), Some(version)) = (opcache_watcher, invalidate_version) {
                // Scoped to the container, not the web root: a framework's
                // compiled bytecode overwhelmingly lives in `vendor/` and `app/`
                // *above* `public/`, so invalidating only under the web root
                // would leave the stale code cached and defeat the purpose.
                let vhost_name = vhost_name.clone();
                let site_container = site_container.clone();
                PhpRuntime::at_request_start(move || {
                    watcher.mark_invalidated(
                        &vhost_name,
                        &site_container,
                        version,
                        crate::opcache::InvalidationTrigger::Kv,
                        PhpRuntime::opcache_invalidate_under,
                    );
                });
            }

            // JIT buffer gauges: piggyback on the request path (queued into the
            // request for the same live-executor reason as the invalidator
            // above). One relaxed atomic load per request; the FFI status call
            // runs at most once per sampling interval process-wide. No-op in
            // stub mode.
            PhpRuntime::at_request_start(ephpm_php::jit_metrics::maybe_sample);

            let had_php_middleware = !php_middleware.is_empty();
            let result = PhpRuntime::execute(PhpRequest {
                method,
                uri,
                path,
                query_string,
                script_filename,
                document_root,
                headers,
                body,
                content_type,
                remote_addr,
                server_name,
                server_port,
                is_https,
                protocol,
                env_vars,
                middleware: php_middleware,
            });

            // The chain outcome lives in a `__thread` int in the C wrapper, so
            // it has to be read here — on the blocking thread that just ran the
            // request — not back in the async handler.
            //
            // Mounts that ran and fell through are counted `continue`; the one
            // that ended the chain gets `respond` (it called `exit()`) or
            // `error` (it fataled); mounts that never ran are not counted at
            // all. There is deliberately no `rewrite` action for this lane —
            // PHP expresses a rewrite by assigning to `$_SERVER`, and detecting
            // that would mean diffing the superglobal on the hot path, so a
            // `rewrite` label here would be invented rather than observed.
            if had_php_middleware {
                let (outcome, ran) = PhpRuntime::middleware_outcome();
                for (i, name) in php_middleware_names.iter().take(ran).enumerate() {
                    let terminal = i + 1 == ran;
                    let action = if terminal {
                        outcome.label()
                    } else {
                        ephpm_php::request::MiddlewareOutcome::Continue.label()
                    };
                    counter!(
                        "ephpm_middleware_invocations_total",
                        "module" => name.clone(),
                        "action" => action
                    )
                    .increment(1);
                }
            }
            result
        };

        // `php.execute` span: brackets exactly the region `php_start` /
        // `php_elapsed` measure (execution plus, on the pool engine, the
        // dispatch-queue wait). Created inside the `http.request`-instrumented
        // future so it parents correctly; dropped right after the timer is read.
        let php_span = tracing::debug_span!(target: crate::OTEL_TRACE_TARGET, "php.execute");
        let php_start = std::time::Instant::now();

        // Dispatch to the dedicated per-request execution pool, whose size is
        // the concurrency cap. Backpressure → 504 via the outer timeout; a
        // closed pool → 503; a wedged thread → 504 + a replacement, mirroring
        // the worker-mode dispatch path. `fpm_pool` is `None` only in worker
        // mode, whose requests never reach this method — the guard below is a
        // defensive 500, not a reachable path.
        let Some(pool) = self.fpm_pool.clone() else {
            drop(php_span);
            tracing::error!(
                "per-request PHP dispatch reached with no execution pool (worker mode?)"
            );
            return apply_response_headers(
                error_response(StatusCode::INTERNAL_SERVER_ERROR, "500 Internal Server Error"),
                &mw_response_headers,
            );
        };

        // Per-site concurrency fairness gate (F-DoS-1). Before the request may
        // occupy a pool thread, it must get an admission slot for its tenant: a
        // site over its ceiling that cannot borrow idle capacity waits (or sheds)
        // HERE, holding no pool thread and no pool queue slot, so one noisy
        // tenant can never park the whole pool and starve its neighbours.
        //
        // CRITICAL: the permit is NOT held for the lifetime of this handler
        // future. It is moved into the job below and parked with
        // `fpm_pool::hold_until_finished`, so it is charged to the PHP THREAD and
        // released only when the thread has finished the request (execution AND
        // teardown), on every exit path. Releasing it when this future returns
        // would be broken against the attack itself: a `sleep(3600)` request 504s
        // at the deadline, this future returns, and the slot would be freed while
        // the thread runs on for an hour — never "over ceiling". See the module
        // docs.
        //
        // `None` for single-site deployments and unmatched hosts (no tenant to be
        // fair between) — the uncontended path then pays nothing. A within-share
        // request is admitted immediately and never parks here; only an
        // over-ceiling request under contention reaches the wait/shed arms.
        let site_permit: Option<crate::site_admission::SitePermit> =
            if let (Some(admission), Some(key)) =
                (self.site_admission.as_ref(), site_key.as_deref())
            {
                let limits = admission
                    .resolve_limits(site_limits.max_concurrency, site_limits.reserved_concurrency);
                match self.overload_policy {
                    ephpm_config::OverloadPolicy::Wait => {
                        // Wait for a per-site slot, bounded by the request deadline so
                        // a starved tenant 504s on the same ceiling a starved pool
                        // queue does. A `request` timeout of 0 disables the deadline.
                        let admitted: Option<crate::site_admission::SitePermit> =
                            match crate::php_wait::current_deadline(self.request_timeout) {
                                Some(deadline) => tokio::time::timeout_at(
                                    deadline,
                                    admission.acquire(key, limits),
                                )
                                .await
                                .ok()
                                .flatten(),
                                None => admission.acquire(key, limits).await,
                            };
                        match admitted {
                            Some(permit) => Some(permit),
                            None => {
                                drop(php_span);
                                counter!("ephpm_http_timeouts_total", "stage" => "site_admission")
                                    .increment(1);
                                let mut resp = apply_response_headers(
                                    error_response(
                                        StatusCode::GATEWAY_TIMEOUT,
                                        "504 Gateway Timeout",
                                    ),
                                    &mw_response_headers,
                                );
                                resp.extensions_mut().insert(crate::timeline::PhpTimings {
                                    queue_wait: Some(php_start.elapsed()),
                                    execute: None,
                                });
                                return resp;
                            }
                        }
                    }
                    ephpm_config::OverloadPolicy::Shed => {
                        // Take a slot now if one is free, else wait up to `shed_after`,
                        // else shed (503 + Retry-After) — the pool's shed budget,
                        // applied per tenant.
                        let admitted: Option<crate::site_admission::SitePermit> =
                            if let Some(permit) = admission.try_acquire(key, limits) {
                                Some(permit)
                            } else if self.shed_after.is_zero() {
                                None
                            } else {
                                tokio::time::timeout(
                                    self.shed_after,
                                    admission.acquire(key, limits),
                                )
                                .await
                                .ok()
                                .flatten()
                            };
                        match admitted {
                            Some(permit) => Some(permit),
                            None => {
                                admission.note_shed(key, limits);
                                drop(php_span);
                                let mut resp = apply_response_headers(
                                    shed_response(ShedReason::Overloaded, "site"),
                                    &mw_response_headers,
                                );
                                resp.extensions_mut().insert(crate::timeline::PhpTimings {
                                    queue_wait: Some(php_start.elapsed()),
                                    execute: None,
                                });
                                return resp;
                            }
                        }
                    }
                }
            } else {
                None
            };

        // `wait` (default) queues behind a full dispatch queue; `shed` refuses
        // to, after an optional `shed_after` grace, so overload becomes a fast
        // 503 instead of a client timeout (issue #301). Both share every
        // downstream arm — only admission differs.
        //
        // `started` is raised by the pool thread when it begins the job, so a
        // request that times out while still queued is not mistaken for a
        // hung thread (see `php_wait`).
        let started = crate::php_wait::StartFlag::default();
        // Charge the per-site permit to the PHP THREAD, not this future: park it
        // with `hold_until_finished` at the top of the job so it is released only
        // after the request's teardown, on every exit path (normal, contained
        // crash, `_exit(137)`, panic). While the job is still QUEUED the permit
        // rides this closure, so a drain or cancel that drops the job unqueued
        // releases the tenant's slot too. `site_permit` is `None` outside
        // multi-tenant per-request mode, where this is a no-op.
        let task_fn = move || {
            if let Some(permit) = site_permit {
                crate::fpm_pool::hold_until_finished(permit);
            }
            run_php()
        };
        let task = crate::php_wait::track_start(Box::new(task_fn), &started);
        let recv = match self.overload_policy {
            ephpm_config::OverloadPolicy::Wait => {
                pool.dispatch(task).await.map_err(ShedReason::from)
            }
            ephpm_config::OverloadPolicy::Shed => {
                pool.try_dispatch(task, self.shed_after).await.map_err(ShedReason::from)
            }
        };
        let queue_wait = php_start.elapsed();
        let rx = match recv {
            Ok(rx) => rx,
            // Dispatch queue full (shed) or pool draining / all threads gone.
            // Both answer 503; only the shed arm advertises Retry-After and
            // counts as shedding.
            Err(reason) => {
                drop(php_span);
                let mut resp =
                    apply_response_headers(shed_response(reason, "pool"), &mw_response_headers);
                resp.extensions_mut().insert(crate::timeline::PhpTimings {
                    queue_wait: Some(queue_wait),
                    execute: None,
                });
                return resp;
            }
        };
        // Bound the wait by the request deadline (the same instant the outer
        // guard in `handle` derives its own from, minus its grace), so a
        // wedged thread becomes a 504 here AND — if it had started the job —
        // is noted hung and replaced. A `request` timeout of 0 disables the
        // deadline (issue #135).
        let deadline = crate::php_wait::current_deadline(self.request_timeout);
        let awaited = crate::php_wait::PendingReply::new(rx, started, deadline, Arc::clone(&pool))
            .wait()
            .await;
        let result: Result<ephpm_php::response::PhpResponse, ephpm_php::PhpError> = match awaited {
            crate::php_wait::ReplyOutcome::Reply(Ok(exec_output)) => exec_output,
            // Thread dropped its sender (retired without replying) — 500,
            // via the same `build_php_response` error arm as a bailout.
            crate::php_wait::ReplyOutcome::Reply(Err(_)) => {
                Err(ephpm_php::PhpError::ExecutionFailed("fpm pool thread dropped response".into()))
            }
            // No reply by the deadline — 504. The thread was already noted
            // hung (and replaced) if it had started the job.
            crate::php_wait::ReplyOutcome::TimedOut { hung } => {
                tracing::debug!(hung, "per-request PHP reply missed the request deadline");
                counter!("ephpm_http_timeouts_total", "stage" => "fpm_pool").increment(1);
                drop(php_span);
                let mut resp = apply_response_headers(
                    error_response(StatusCode::GATEWAY_TIMEOUT, "504 Gateway Timeout"),
                    &mw_response_headers,
                );
                resp.extensions_mut().insert(crate::timeline::PhpTimings {
                    queue_wait: Some(queue_wait),
                    execute: None,
                });
                return resp;
            }
        };
        let queue_wait = Some(queue_wait);

        let php_elapsed = php_start.elapsed();
        drop(php_span);

        histogram!("ephpm_php_execution_duration_seconds").record(php_elapsed.as_secs_f64());
        let exec_status = match &result {
            Ok(_) => "ok",
            Err(_) => "error",
        };
        counter!("ephpm_php_executions_total", "status" => exec_status).increment(1);

        let mut response = apply_response_headers(
            build_php_response(result, accepts_gzip, accepts_br, self.compression),
            &mw_response_headers,
        );
        // Hand the measurement up to `handle` for the request timeline:
        // `queue_wait` holds the dispatch-queue wait, `execute` the PHP
        // execution time.
        response
            .extensions_mut()
            .insert(crate::timeline::PhpTimings { queue_wait, execute: Some(php_elapsed) });
        response
    }

    /// Dispatch a PHP request to the persistent worker pool (worker mode).
    ///
    /// Builds an owned request from the same `$_SERVER`/cookie derivation the
    /// fpm path uses, hands it to the pool, and awaits the `oneshot`. The outer
    /// request timeout (in `handle`) turns a starved queue into a 504; a
    /// dropped sender (worker bailout with no stashed sender) becomes a 500.
    /// The response reuses `build_php_response` unchanged.
    #[allow(clippy::too_many_arguments)]
    async fn handle_php_worker(
        &self,
        pool: &Arc<crate::worker_pool::WorkerPool>,
        method: String,
        uri: String,
        path: String,
        query_string: String,
        script_filename: &Path,
        document_root: PathBuf,
        headers: Vec<(String, String)>,
        body: ephpm_php::worker_bridge::WorkerBody,
        content_type: Option<String>,
        remote_addr: SocketAddr,
        server_name: String,
        site_key: Option<&str>,
        server_port: u16,
        is_https: bool,
        protocol: String,
        accepts_gzip: bool,
        accepts_br: bool,
    ) -> Response<ServerBody> {
        // Build $_SERVER and the cookie string with the *same* derivation the
        // fpm path uses (via the shared free functions in ephpm_php::request),
        // so worker mode and fpm mode present PHP with byte-identical request
        // metadata. We build directly from the owned/borrowed locals here
        // rather than constructing a throwaway `PhpRequest` — that intermediate
        // built $_SERVER a second time and cloned method/uri/query/headers/
        // content_type on the hot path for no reason.
        // Same identity derivation as the fpm path — one function, so the two
        // dispatch modes cannot name different tenants for one request.
        let identities = self.site_identities(site_key);
        let mut env_vars = self.build_kv_env_vars(identities.kv.as_deref());
        env_vars.extend_from_slice(&self.db_env_vars);
        // Per-site DB credentials. Worth noting these work here even though the
        // `ephpm_db_*` bridge does not: the bridge needs a thread-local site key
        // that only the fpm path sets, whereas a wire connection carries its
        // tenant in its own credential and needs nothing from the request
        // thread.
        if let Some(key) = identities.db.as_deref() {
            env_vars.extend(self.build_per_site_db_env_vars(key));
        }
        if let Some(ref id) = self.node_id {
            env_vars.push(("EPHPM_NODE_ID".to_string(), id.clone()));
        }

        let cookie_data = ephpm_php::request::cookie_string_from_headers(&headers);
        // Built directly in FFI-ready form (issue #133): the worker bridge
        // borrows these pointers as-is instead of converting every pair to
        // CString a second time.
        let server_vars = ephpm_php::request::build_server_variables_c(
            &method,
            &uri,
            &query_string,
            script_filename,
            &document_root,
            &path,
            &server_name,
            server_port,
            &protocol,
            remote_addr,
            is_https,
            &headers,
            &env_vars,
        );

        // `method`, `uri`, `query_string`, and `headers` are owned locals that
        // are no longer read below — move them into the owned request instead
        // of cloning.
        let owned = ephpm_php::worker_bridge::WorkerRequestOwned {
            method,
            uri,
            query_string,
            cookie_data,
            content_type,
            body,
            server_vars,
            headers,
        };

        // Debug lane (worker mode + Xdebug loaded, see `debug_lane`): a
        // request Xdebug would start a step-debugging session for runs on a
        // fresh one-request worker thread whose request startup sees it.
        // Decided here, on exactly the query string / cookie string / buffered
        // body PHP will see. Without Xdebug the lane is `None` and this is a
        // single branch.
        let target = match &self.debug_lane {
            Some(lane) if lane.routes(&owned) => {
                // Path only: the query string can carry the
                // xdebug.trigger_value secret.
                tracing::info!(
                    path = %path,
                    "Xdebug trigger — running this request on a fresh debug worker"
                );
                crate::debug_lane::WorkerTarget::Debug(lane)
            }
            _ => crate::debug_lane::WorkerTarget::Pool(pool),
        };

        // `worker.queue_wait` and `php.execute` spans, siblings under
        // `http.request`. Both open at dispatch time — the same instant the
        // existing timers start. queue_wait closes when the pool hands back
        // its oneshot receiver; php.execute closes when the response arrives
        // (or on the early error returns), mirroring the two histograms —
        // note the worker-mode execution timer deliberately includes the
        // queue wait, exactly like `ephpm_php_execution_duration_seconds`.
        let queue_span =
            tracing::debug_span!(target: crate::OTEL_TRACE_TARGET, "worker.queue_wait");
        let php_span = tracing::debug_span!(target: crate::OTEL_TRACE_TARGET, "php.execute");
        let php_start = std::time::Instant::now();
        let queue_wait_start = php_start;
        // Raised by the worker when it pulls the job: a request that times
        // out while still queued is overload, not a hung worker.
        let started = crate::php_wait::StartFlag::default();
        let recv = target.dispatch_tracked(owned, &started).await;
        let queue_wait = queue_wait_start.elapsed();
        drop(queue_span);
        #[allow(clippy::cast_precision_loss)]
        histogram!("ephpm_worker_request_wait_seconds").record(queue_wait.as_secs_f64());

        // Timings handed up to `handle` for the request timeline. The queue
        // wait is known from here on; `execute` is filled in only once the
        // worker actually delivers a response.
        let queued_only =
            crate::timeline::PhpTimings { queue_wait: Some(queue_wait), execute: None };

        // Dispatch channel closed (pool draining / all workers gone; debug
        // lane draining or full of abandoned sessions) — 503.
        let Ok(dispatched) = recv else {
            return with_php_timings(
                error_response(StatusCode::SERVICE_UNAVAILABLE, "503 Service Unavailable"),
                queued_only,
            );
        };

        // Held for the await below and released by Drop, so the gauge also
        // comes back down when this future is dropped mid-await (client
        // disconnect, or the outer request guard) — which the debug lane
        // makes routine, since its slot wait runs before the reply wait.
        let busy = crate::metrics::GaugeGuard::enter("ephpm_worker_busy");
        // Bound the wait by the request deadline so a wedged worker becomes a
        // 504 AND — if it had pulled the job — signals the pool to replace it
        // (design §5.4). The outer guard in `handle` fires only after this
        // deadline, so this arm is the one that answers.
        //
        // NOTE: for a streaming response this awaits only the HEADERS (the
        // `send_response_stream` -> response_begin delivers status+headers
        // immediately, before the body is produced), so a long streamed
        // download is NOT cut off by this timeout — the body flows afterward.
        //
        // A `request` timeout of 0 disables the deadline (issue #135).
        //
        // `slot` lives until this function returns: on the debug lane it
        // holds the request's debug slot, released when it drops — answered,
        // timed out, or (handler future dropped) abandoned.
        let deadline = crate::php_wait::current_deadline(self.request_timeout);
        let (rx, mut slot) = dispatched.into_parts();
        let awaited = match target {
            crate::debug_lane::WorkerTarget::Pool(pool) => {
                crate::php_wait::PendingReply::new(rx, started, deadline, Arc::clone(pool))
                    .wait()
                    .await
            }
            crate::debug_lane::WorkerTarget::Debug(lane) => {
                crate::php_wait::PendingReply::new(rx, started, deadline, Arc::clone(lane))
                    .wait()
                    .await
            }
        };
        if matches!(awaited, crate::php_wait::ReplyOutcome::Reply(_)) {
            slot.mark_answered();
        }
        drop(busy);

        let worker_resp = match awaited {
            crate::php_wait::ReplyOutcome::Reply(Ok(resp)) => resp,
            // Sender dropped (worker unwound with no stashed sender) — 500.
            crate::php_wait::ReplyOutcome::Reply(Err(_)) => {
                counter!("ephpm_php_executions_total", "status" => "error").increment(1);
                return with_php_timings(
                    build_php_response(
                        Err(ephpm_php::PhpError::ExecutionFailed(
                            "worker dropped response (bailout)".into(),
                        )),
                        accepts_gzip,
                        accepts_br,
                        self.compression,
                    ),
                    queued_only,
                );
            }
            // No reply by the deadline — 504. A pool worker that had pulled
            // the job was already noted hung (and replaced); a debug-lane
            // thread is only logged (it was never part of the serving set).
            crate::php_wait::ReplyOutcome::TimedOut { hung } => {
                tracing::debug!(hung, "worker reply missed the request deadline");
                counter!("ephpm_http_timeouts_total", "stage" => "worker").increment(1);
                return with_php_timings(
                    error_response(StatusCode::GATEWAY_TIMEOUT, "504 Gateway Timeout"),
                    queued_only,
                );
            }
        };

        let php_elapsed = php_start.elapsed();
        drop(php_span);
        histogram!("ephpm_php_execution_duration_seconds").record(php_elapsed.as_secs_f64());
        counter!("ephpm_php_executions_total", "status" => "ok").increment(1);

        let timings = crate::timeline::PhpTimings {
            queue_wait: Some(queue_wait),
            execute: Some(php_elapsed),
        };
        match worker_resp {
            ephpm_php::worker_bridge::WorkerResponse::Buffered { status, headers, body } => {
                with_php_timings(
                    build_php_response(
                        Ok(ephpm_php::response::PhpResponse { status, headers, body }),
                        accepts_gzip,
                        accepts_br,
                        self.compression,
                    ),
                    timings,
                )
            }
            // Streamed response (Phase 3): flush chunks to the client as PHP
            // produces them. No content-length (unknown up front) — chunked
            // transfer. Optionally wrapped in a flush-per-chunk brotli
            // encoder when `[server.response] compression_streaming` says so.
            ephpm_php::worker_bridge::WorkerResponse::Streaming {
                status,
                headers,
                body_rx,
                aborted,
            } => with_php_timings(
                build_streamed_worker_response(
                    status,
                    headers,
                    body_rx,
                    aborted,
                    accepts_br,
                    self.compression,
                ),
                timings,
            ),
        }
    }

    /// Collect the full request body into a `Vec<u8>`, enforcing
    /// `max_body_size` (the same cap the fpm/worker buffered paths apply):
    /// `Err` carries the response to send instead: a 413 when the cap is
    /// exceeded, a 400 when the body fails to read (see
    /// [`body_read_failure`]). Used to buffer the body up front for middleware
    /// (`[server.request] middleware_body_limit`); the same bytes are then
    /// handed to PHP, so the body still arrives intact.
    async fn collect_body_capped<B>(
        &self,
        req: Request<B>,
    ) -> Result<Vec<u8>, Box<Response<ServerBody>>>
    where
        B: RequestBody,
    {
        let version = req.version();
        if self.max_body_size > 0 {
            let cap = usize::try_from(self.max_body_size).unwrap_or(usize::MAX);
            http_body_util::Limited::new(req, cap)
                .collect()
                .await
                .map(|c| c.to_bytes().to_vec())
                .map_err(|err| Box::new(body_read_failure(&*err, version)))
        } else {
            req.collect()
                .await
                .map(|c| c.to_bytes().to_vec())
                .map_err(|err| Box::new(body_read_failure(&err, version)))
        }
    }

    /// Return 413 if Content-Length exceeds the limit.
    fn check_body_size<B>(&self, req: &Request<B>) -> Option<Response<ServerBody>> {
        if self.max_body_size == 0 {
            return None;
        }
        let len: u64 = req
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        if len > self.max_body_size {
            Some(error_response(StatusCode::PAYLOAD_TOO_LARGE, "413 Payload Too Large"))
        } else {
            None
        }
    }

    /// Block requests for hidden files (dot-prefixed path segments).
    fn check_hidden_file(&self, uri_path: &str) -> Option<Response<ServerBody>> {
        if self.hidden_files == "allow" {
            return None;
        }
        if has_hidden_segment(uri_path) {
            let status = if self.hidden_files == "ignore" {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::FORBIDDEN
            };
            // Two-outcome dispatch: hidden-file blocking is either
            // "deny" (403) or "ignore" (404). Handing back a canned
            // `&'static` body keeps [`error_response`] on the
            // no-alloc fast path.
            let body: &'static str =
                if status == StatusCode::NOT_FOUND { "404 Not Found" } else { "403 Forbidden" };
            Some(error_response(status, body))
        } else {
            None
        }
    }

    /// Block requests naming an ePHPm **deploy manifest** (`ephpm.yaml`,
    /// `ephpm.yml`, `ephpm.json` in any path segment).
    ///
    /// Defence in depth for the class of exposure where an application is
    /// deployed with its document root at the repository root: the manifest
    /// then sits directly under the docroot and is served verbatim, publishing
    /// the app's build commands, enabled services and seed sequence. Deploy
    /// tooling is expected to keep the manifest out of a served directory in
    /// the first place; this is the independent guarantee that a manifest is
    /// **not servable** no matter how the site was laid down (issue #464).
    ///
    /// The refusal is content-independent — it runs before any filesystem
    /// lookup, so the response is identical whether or not the file exists and
    /// no existence information leaks. That is why `deny` answers 403 rather
    /// than 404: it is honest about the server refusing, and it costs nothing.
    fn check_deploy_manifest(&self, uri_path: &str) -> Option<Response<ServerBody>> {
        let status = match self.deploy_manifests {
            DeployManifestMode::Allow => return None,
            DeployManifestMode::Deny => StatusCode::FORBIDDEN,
            DeployManifestMode::Ignore => StatusCode::NOT_FOUND,
        };
        if !has_deploy_manifest_segment(uri_path) {
            return None;
        }
        tracing::debug!(
            path = uri_path,
            "refused a deploy-manifest path ([server.static] deploy_manifests)"
        );
        // Same canned bodies the hidden-file gate uses, deliberately: an
        // attacker learns nothing about *which* rule refused, and
        // `error_response` stays on its no-alloc `&'static str` fast path.
        let body: &'static str =
            if status == StatusCode::NOT_FOUND { "404 Not Found" } else { "403 Forbidden" };
        Some(error_response(status, body))
    }

    /// Check if a PHP path is allowed to execute.
    ///
    /// When `allowed_php_paths` is empty, all PHP files are allowed.
    /// Otherwise the URI path must match at least one pattern.
    fn is_php_allowed(&self, uri_path: &str) -> bool {
        if self.allowed_php_paths.is_empty() {
            return true;
        }
        // Patterns are pre-split at Router construction — the per-
        // request check does not split into `Vec<&str>`.
        self.allowed_php_paths.iter().any(|p| p.matches(uri_path))
    }

    /// Resolve real client address and HTTPS status from proxy headers.
    ///
    /// When the request comes from a trusted proxy, reads `X-Forwarded-For`
    /// (rightmost untrusted IP) and `X-Forwarded-Proto` for HTTPS detection.
    fn resolve_proxy_info<B>(
        &self,
        req: &Request<B>,
        remote_addr: SocketAddr,
        is_tls: bool,
    ) -> (SocketAddr, bool) {
        if self.trusted_proxies.is_empty() || !self.is_trusted_proxy(remote_addr.ip()) {
            return (remote_addr, is_tls);
        }

        let real_ip = self.forwarded_client_ip(req).unwrap_or(remote_addr.ip());

        // `X-Forwarded-Proto` may carry a chained list (`https, http`) when the
        // request crossed several proxies; the de-facto convention (nginx,
        // Envoy) is that the FIRST element is the scheme the client used. Match
        // on that element, trimming OWS, rather than the whole value — else a
        // chained `https, http` read as not-HTTPS and PHP saw `HTTPS` unset on a
        // genuinely secure request.
        let is_https = req
            .headers()
            .get("x-forwarded-proto")
            .and_then(|v| v.to_str().ok())
            .map_or(is_tls, |proto| {
                proto.split(',').next().unwrap_or(proto).trim().eq_ignore_ascii_case("https")
            });

        (SocketAddr::new(real_ip, remote_addr.port()), is_https)
    }

    /// The facts [`crate::internal_access`] decides on: the client address
    /// after `trusted_proxies` resolution (the same `REMOTE_ADDR` PHP sees),
    /// whether the TCP peer is itself a trusted proxy, whether the connection
    /// was mTLS-verified, and the headers.
    fn internal_client<'r, B>(
        &self,
        req: &'r Request<B>,
        remote_addr: SocketAddr,
        is_tls: bool,
        mtls_verified: bool,
    ) -> crate::internal_access::Client<'r> {
        let (effective, _) = self.resolve_proxy_info(req, remote_addr, is_tls);
        let peer_is_trusted_proxy =
            !self.trusted_proxies.is_empty() && self.is_trusted_proxy(remote_addr.ip());
        // A trusted proxy that relays a request but whose `X-Forwarded-For`
        // does not name a client (absent, because it only sent `X-Real-IP` or
        // `Forwarded`; or unparseable) leaves `effective` as the proxy's own
        // address. That would launder every client behind it through the
        // proxy's (often allowlisted) address, so the ACL treats it as an
        // unknown origin.
        let forwarded_unresolved = peer_is_trusted_proxy
            && crate::internal_access::has_forwarding_headers(req.headers())
            && self.forwarded_client_ip(req).is_none();
        crate::internal_access::Client {
            ip: effective.ip(),
            peer_is_trusted_proxy,
            forwarded_unresolved,
            mtls_verified,
            headers: req.headers(),
        }
    }

    /// The client address a trusted proxy reports in `X-Forwarded-For`, or
    /// `None` when there is no such header or its chain cannot be resolved.
    ///
    /// Every `X-Forwarded-For` header line is read, in order, as one
    /// comma-joined list (RFC 7230 §3.2.2). Some proxies (HAProxy
    /// `option forwardfor`, some Envoy setups) append a new line instead of
    /// extending the existing one; reading only the first line would hand the
    /// decision to the client-supplied entry that came in ahead of it.
    fn forwarded_client_ip<B>(&self, req: &Request<B>) -> Option<IpAddr> {
        let mut lines = req.headers().get_all("x-forwarded-for").iter();
        let first = lines.next()?.to_str().ok()?;
        let Some(second) = lines.next() else {
            return self.resolve_xff(first);
        };
        let mut joined = String::from(first);
        for line in std::iter::once(second).chain(lines) {
            joined.push(',');
            joined.push_str(line.to_str().ok()?);
        }
        self.resolve_xff(&joined)
    }

    /// Lift the multi-site credential requirement for `ephpm dev`.
    ///
    /// Under `ephpm dev --sites` every "tenant" is a site on the developer's
    /// own machine, and the request timeline is on by default there; requiring
    /// a token would only break the dev dashboard. `ephpm serve` never calls
    /// this, so a multi-site production node keeps the requirement.
    #[must_use]
    pub fn with_dev_mode_access(mut self, dev_mode: bool) -> Self {
        if dev_mode {
            self.metrics_access.set_require_credential(false);
            self.diagnostics_access.set_require_credential(false);
        }
        self
    }

    /// Serve one request on the separate metrics listener
    /// (`[server.metrics] listen`).
    ///
    /// That listener answers the metrics path, `/_ephpm/requests` and the KV
    /// snapshot controls (`/_ephpm/kv/snapshot`, `/_ephpm/kv/snapshot/load`)
    /// under the same access policies as on the main listener, plus the
    /// connection's mTLS status (`mtls_verified`, a client certificate
    /// verified against `client_ca`), which counts as the credential a
    /// multi-site node — and every snapshot `POST` — requires. Everything
    /// else is `404`: no application, no static files, no probes (those stay
    /// on the main listener, where load balancers expect them).
    ///
    /// # Panics
    ///
    /// Never in practice: the only builder call assembles a fixed `405` from
    /// constant, valid header values.
    pub async fn handle_metrics_listener<B: Send>(
        &self,
        req: Request<B>,
        remote_addr: SocketAddr,
        is_tls: bool,
        mtls_verified: bool,
    ) -> Response<ServerBody> {
        use crate::internal_access::Verdict;

        let path = req.uri().path();
        if path == KV_SNAPSHOT_ROUTE || path == KV_SNAPSHOT_LOAD_ROUTE {
            let client = self.internal_client(&req, remote_addr, is_tls, mtls_verified);
            return self.handle_kv_snapshot(path, req.method(), &client, true).await.0;
        }
        if let Some(name) = path.strip_prefix(CRON_RUN_PREFIX) {
            // `POST /_ephpm/cron/run/<name>` lives here too, so `ephpm cron
            // run-now` works when `[server.metrics] listen` is set — the CLI
            // targets this listener for *every* `/_ephpm/cron` endpoint, and the
            // status GET (below) already moved here. A POST, so it is carved out
            // before the GET-only 405, mirroring the KV-snapshot block above and
            // the main listener's dispatch; `handle_cron_run` applies the same
            // ACL gate.
            let name = name.to_string();
            let force = req.uri().query().is_some_and(|q| q.contains("force=true"));
            let client = self.internal_client(&req, remote_addr, is_tls, mtls_verified);
            return self.handle_cron_run(&name, req.method(), &client, force).await;
        }
        if req.method() != hyper::Method::GET {
            return Response::builder()
                .status(StatusCode::METHOD_NOT_ALLOWED)
                .header("content-type", "text/plain")
                .header("allow", "GET")
                .body(body::buffered(Full::new(Bytes::from_static(b"405 Method Not Allowed"))))
                .expect("static 405 response");
        }
        let client = self.internal_client(&req, remote_addr, is_tls, mtls_verified);
        if path == self.metrics_path
            && let Some(ref handle) = self.metrics_handle
        {
            return match self.metrics_access.check(&client) {
                Verdict::Allow => metrics::render(handle),
                denied => self.metrics_access.deny_response(denied),
            };
        }
        if path == "/_ephpm/requests" {
            return match self.request_log {
                Some(ref log) => match self.diagnostics_access.check(&client) {
                    Verdict::Allow => json_response_owned(StatusCode::OK, log.to_json()),
                    denied => self.diagnostics_access.deny_response(denied),
                },
                None => error_response(
                    StatusCode::NOT_FOUND,
                    "404 Not Found: the request timeline is disabled. Enable it with \
                     [server.diagnostics] request_log = true.",
                ),
            };
        }
        if path == DB_BACKUP_ROUTE {
            return self.handle_db_backup_status(&client);
        }
        if path == CRON_ROUTE {
            return self.handle_cron_status(&client);
        }
        error_response(
            StatusCode::NOT_FOUND,
            "404 Not Found: this is the ePHPm metrics listener; it serves only the metrics \
             path, /_ephpm/requests, /_ephpm/db/backup, /_ephpm/cron and \
             /_ephpm/kv/snapshot[/load].",
        )
    }

    /// Validate the `Host` header against the trusted hosts list.
    ///
    /// Returns a 421 Misdirected Request if the host is not trusted.
    fn check_trusted_host<B>(&self, req: &Request<B>) -> Option<Response<ServerBody>> {
        if self.trusted_hosts.is_empty() {
            return None;
        }
        let host = req.headers().get("host").and_then(|v| v.to_str().ok()).unwrap_or("");
        // Lowercase the incoming host ONCE; the trusted list is already
        // lowercased at construction, so each entry compare is a plain byte
        // equality rather than a per-entry `eq_ignore_ascii_case`.
        let host_lc = host.to_ascii_lowercase();
        let host_no_port = split_host_port(&host_lc).0;
        let is_trusted = self
            .trusted_hosts
            .iter()
            .any(|trusted| host_lc == **trusted || host_no_port == &**trusted);
        if is_trusted {
            None
        } else {
            tracing::debug!(host, "rejected untrusted host");
            Some(error_response(StatusCode::MISDIRECTED_REQUEST, "421 Misdirected Request"))
        }
    }

    /// Reject a `Host` header that cannot be a valid virtual-host directory
    /// name **before** it is ever joined onto `sites_dir`.
    ///
    /// This closes the unauthenticated Host-header path traversal (issue
    /// #275). It runs independently of `trusted_hosts` (empty by default), so a
    /// multi-site deployment is protected out of the box: `Host:
    /// ../../../../../etc`, `Host: ../single`, encoded/backslash variants, and
    /// any other non-DNS host resolve to a 404 rather than escaping the sites
    /// directory. Well-formed but unknown hosts (`random.example.com`) are
    /// *not* rejected here — they fall through to the normal registry/lazy
    /// lookup and its `document_root` fallback, preserving existing behavior.
    ///
    /// Single-site mode (`sites_dir` unset and no scanned sites) never joins
    /// the host onto the filesystem, so the header is left untouched.
    fn reject_malformed_host<B>(&self, req: &Request<B>) -> Option<Response<ServerBody>> {
        if self.sites_dir.is_none() && self.sites.is_empty() {
            return None;
        }
        // Use the exact value `resolve_site` will normalize, so the gate and
        // the join can never disagree about what the key is.
        let host = extract_server_name(req);
        let key = normalize_host_key(&host);
        if is_valid_site_key(&key) {
            None
        } else {
            tracing::warn!(host = %host, "rejected malformed Host header — invalid vhost key");
            Some(error_response(StatusCode::NOT_FOUND, "404 Not Found"))
        }
    }

    /// Check server readiness for the `/ready` probe.
    ///
    /// Returns 200 if PHP is initialized. Returns 503 with a reason
    /// string otherwise. `detail` controls whether a DB-proxy reason names the
    /// upstream `host:port` — granted only to clients on the
    /// `[server.diagnostics] allow` list (see [`crate::internal_access`]); the
    /// status code is the same for everyone.
    fn readiness_check(&self, detail: bool) -> Response<ServerBody> {
        if !PhpRuntime::is_ready() {
            return json_response(
                StatusCode::SERVICE_UNAVAILABLE,
                r#"{"status":"not_ready","reason":"PHP runtime not initialized"}"#,
            );
        }
        // Worker mode: not ready until at least one worker has booted its
        // framework and reached take_request() — prevents load balancers from
        // routing before the framework is up (design §4.5).
        if let Some(pool) = &self.worker_pool
            && pool.ready_count() == 0
        {
            return json_response(
                StatusCode::SERVICE_UNAVAILABLE,
                r#"{"status":"not_ready","reason":"no worker has finished booting"}"#,
            );
        }
        // A configured SQL proxy that has never reached its upstream cannot
        // serve a single query — the process must stay out of rotation and a
        // rollout containing it must stall. Deliberately a *first-connect*
        // gate, not a live database probe: see `crate::db_health` for why a
        // post-startup outage must not evict every replica at once.
        if let Some(resp) = Self::db_not_ready(self.db_health.as_ref(), detail) {
            return resp;
        }
        json_response(StatusCode::OK, r#"{"status":"ready"}"#)
    }

    /// Primary probe served at `/_ephpm/primary` — the active-passive
    /// load-balancer target for the writable clustered-SQLite node.
    ///
    /// `200 {"primary":true}` when this node accepts writes: the elected
    /// clustered-SQLite primary, or any non-clustered/standalone node (whose
    /// `primary_view` stays the constant `true` from `new()`). `503
    /// {"primary":false}` when this node is a clustered-SQLite replica —
    /// steering a write here would silently diverge and be lost, so the LB
    /// must route it away until it wins an election.
    ///
    /// One relaxed atomic load: no lock and no await on the request path.
    fn primary_check(&self) -> Response<ServerBody> {
        if self.primary_view.load(std::sync::atomic::Ordering::Relaxed) {
            json_response(StatusCode::OK, r#"{"primary":true}"#)
        } else {
            json_response(StatusCode::SERVICE_UNAVAILABLE, r#"{"primary":false}"#)
        }
    }

    /// Whether the AF_UNIX tenant connect fence (audit finding F2) is attached
    /// and enforcing on this node right now.
    ///
    /// `false` whenever no fence handle is held — the fence is off by config, is
    /// not applicable (single-tenant / worker / non-Linux / `ephpm dev`), or was
    /// intended but degraded to unfenced at startup (the handle is dropped on
    /// the fence-only degrade path). Paired with [`Self::unix_fence_policy`] in
    /// `/_ephpm/health`, that distinguishes "took" from "degraded": policy
    /// `auto`/`required`/`warn` with `active:false` means the fence is NOT
    /// enforcing.
    fn unix_fence_active(&self) -> bool {
        self.tenant_ebpf.as_ref().is_some_and(|e| e.unix_fence_active())
    }

    /// Body of the `/_ephpm/health` liveness probe.
    ///
    /// Always `status:"ok"` (a 200 means the server is up), plus the AF_UNIX
    /// tenant-fence state so a fleet can machine-assert the on-by-default fence
    /// took: `unix_fence_policy` is the configured `[server.tenant_network]
    /// unix_socket_policy` and `unix_fence_active` is the live enforcing flag.
    fn health_json(&self) -> String {
        serde_json::json!({
            "status": "ok",
            "unix_fence_policy": self.unix_fence_policy,
            "unix_fence_active": self.unix_fence_active(),
        })
        .to_string()
    }

    /// Serve a request in the reserved [`INTERNAL_PREFIX`] namespace.
    ///
    /// Every path at or under `/_ephpm/` lands here, so the answer is the same
    /// in fpm, pool and worker mode. Nothing below this function reaches PHP,
    /// a static file, the vhost resolver or the fallback chain — an
    /// application cannot serve, shadow, or even see a request for a server
    /// endpoint.
    ///
    /// The failure this closes (issue #444): the timeline endpoint used to
    /// *fall through* when the timeline was disabled. In fpm mode that produced
    /// ePHPm's own 404, which reads like "off". In worker mode the framework
    /// owns every non-static path, so the same fall-through handed
    /// `/_ephpm/requests` to the app and the operator got the app's 404 — a
    /// diagnostics endpoint answered by the thing it was meant to diagnose. The
    /// disabled case now says so, in ePHPm's voice.
    ///
    /// Method policy: `GET` only. Anything else is `405` with `Allow: GET`
    /// rather than a fall-through, so a health checker configured with `HEAD`
    /// or `OPTIONS` (HAProxy's `option httpchk` default) gets an answer from
    /// the server instead of a verdict computed by the application.
    ///
    /// Access: the probes (`health`, `ready`, `primary`) answer everyone — a
    /// load balancer or kubelet sends no credentials, and a status code is all
    /// they reveal. `/_ephpm/requests` (every vhost's request paths) is gated
    /// by `[server.diagnostics] allow`/`token`, and `/_ephpm/ready`'s DB
    /// upstream detail by the same allowlist. See [`crate::internal_access`].
    fn handle_internal(
        &self,
        uri_path: &str,
        method: &hyper::Method,
        client: &crate::internal_access::Client<'_>,
    ) -> (Response<ServerBody>, &'static str) {
        if method != hyper::Method::GET {
            let resp = Response::builder()
                .status(StatusCode::METHOD_NOT_ALLOWED)
                .header("content-type", "text/plain")
                .header("allow", "GET")
                .body(body::buffered(Full::new(Bytes::from_static(b"405 Method Not Allowed"))))
                .expect("static 405 response");
            return (resp, "error");
        }

        match uri_path {
            // Liveness probe — always 200 if the server is running. Carries the
            // AF_UNIX tenant-fence state so a fleet can assert the on-by-default
            // fence took (see `health_json`).
            "/_ephpm/health" => (json_response_owned(StatusCode::OK, self.health_json()), "health"),

            // Readiness probe — checks PHP initialization and DB proxy.
            "/_ephpm/ready" => {
                (self.readiness_check(self.diagnostics_access.ip_allowed(client)), "health")
            }

            // Primary probe — the load-balancer target for active-passive
            // routing to the writable SQLite node. 200 when this node accepts
            // writes (the elected clustered-SQLite primary, any
            // non-clustered/standalone node, or any node in per-site clustered
            // mode, where ownership is per tenant and writes are forwarded to
            // the owner), 503 when it is a single-database clustered replica
            // whose writes would silently diverge. Safe to health-check in any
            // topology, so it never 404s. A single relaxed atomic load — no
            // lock, no await.
            "/_ephpm/primary" => (self.primary_check(), "health"),

            // Request timeline (dev mode / [server.diagnostics] request_log):
            // the ring buffer as JSON, newest first. Disabled is answered here,
            // naming the knob — never handed to the application.
            "/_ephpm/requests" if !self.internal_on_main => (
                error_response(
                    StatusCode::NOT_FOUND,
                    "404 Not Found: the request timeline is served on the separate metrics \
                     listener ([server.metrics] listen), not on this one.",
                ),
                "diagnostics",
            ),
            // Scheduled database backup status: lives with the diagnostics,
            // so it follows `[server.metrics] listen` the same way.
            DB_BACKUP_ROUTE if !self.internal_on_main => (
                error_response(
                    StatusCode::NOT_FOUND,
                    "404 Not Found: the database backup status is served on the separate \
                     metrics listener ([server.metrics] listen), not on this one.",
                ),
                "diagnostics",
            ),
            DB_BACKUP_ROUTE => (self.handle_db_backup_status(client), "diagnostics"),

            // Distributed cron status: with the diagnostics, follows
            // `[server.metrics] listen` the same way.
            CRON_ROUTE if !self.internal_on_main => (
                error_response(
                    StatusCode::NOT_FOUND,
                    "404 Not Found: the cron status is served on the separate metrics \
                     listener ([server.metrics] listen), not on this one.",
                ),
                "diagnostics",
            ),
            CRON_ROUTE => (self.handle_cron_status(client), "diagnostics"),

            "/_ephpm/requests" => match self.request_log {
                Some(ref log) => match self.diagnostics_access.check(client) {
                    crate::internal_access::Verdict::Allow => {
                        (json_response_owned(StatusCode::OK, log.to_json()), "diagnostics")
                    }
                    denied => (self.diagnostics_access.deny_response(denied), "diagnostics"),
                },
                None => (
                    error_response(
                        StatusCode::NOT_FOUND,
                        "404 Not Found: the request timeline is disabled. Enable it with \
                         [server.diagnostics] request_log = true (on by default under \
                         `ephpm dev`).",
                    ),
                    "diagnostics",
                ),
            },

            // Naming the known endpoints costs one allocation on a path that is
            // never hot, and it makes the reservation self-documenting the
            // first time an operator typos one.
            _ => (
                error_response_owned(
                    StatusCode::NOT_FOUND,
                    format!(
                        "404 Not Found: no such ePHPm endpoint. The /_ephpm/ path namespace is \
                         reserved by the server and is never routed to the application. Known \
                         endpoints: {}.",
                        INTERNAL_ROUTES.join(", ")
                    ),
                ),
                "error",
            ),
        }
    }

    /// `/_ephpm/kv/snapshot` and `/_ephpm/kv/snapshot/load` (see
    /// [`KV_SNAPSHOT_ROUTE`]).
    ///
    /// * `GET /_ephpm/kv/snapshot` — status JSON (file, last save, last load).
    /// * `POST /_ephpm/kv/snapshot` — write a snapshot now; `200` with the
    ///   report, `409` when one is already being written, `500` when the
    ///   write failed (the previous snapshot is kept).
    /// * `POST /_ephpm/kv/snapshot/load` — load the configured snapshot into
    ///   the live store now; `200` with the report (whose `outcome` may be
    ///   `cold`).
    ///
    /// With snapshots off, every method answers `404` naming the knob. Like
    /// `/_ephpm/requests`, the endpoints live where the diagnostics live:
    /// with `[server.metrics] listen` set they are answered only on that
    /// listener (`via_metrics_listener`), and the main listener answers `404`
    /// naming the knob — an operator who moved diagnostics onto a private
    /// (possibly mTLS) port does not keep a public write path.
    ///
    /// Access:
    /// * `GET /_ephpm/kv/snapshot` (status, read-only) — the
    ///   `/_ephpm/requests` gate: `[server.diagnostics] allow`/`deny`/`token`,
    ///   a credential mandatory on a multi-site node.
    /// * every other method, on both paths — the state-changing gate
    ///   (`kv_snapshot_control_access`): the same ACL and token, but a
    ///   credential (the token, or a verified mTLS client certificate on the
    ///   metrics listener) is mandatory on **every** node. Without one
    ///   configured the call is refused `403` (fail closed).
    ///
    /// The gate is checked before the method, so an unauthorised caller
    /// learns nothing from a `405`.
    async fn handle_kv_snapshot(
        &self,
        uri_path: &str,
        method: &hyper::Method,
        client: &crate::internal_access::Client<'_>,
        via_metrics_listener: bool,
    ) -> (Response<ServerBody>, &'static str) {
        let Some(svc) = &self.kv_snapshot else {
            return (
                error_response(
                    StatusCode::NOT_FOUND,
                    "404 Not Found: KV snapshots are off. Enable them with [kv.snapshot] mode = \
                     \"local\" (and a [kv] secret).",
                ),
                "diagnostics",
            );
        };
        if !self.internal_on_main && !via_metrics_listener {
            return (
                error_response(
                    StatusCode::NOT_FOUND,
                    "404 Not Found: the KV snapshot controls are served on the separate metrics \
                     listener ([server.metrics] listen), not on this one.",
                ),
                "diagnostics",
            );
        }
        let is_load = uri_path == KV_SNAPSHOT_LOAD_ROUTE;
        let access = if !is_load && method == hyper::Method::GET {
            &self.diagnostics_access
        } else {
            &self.kv_snapshot_control_access
        };
        match access.check(client) {
            crate::internal_access::Verdict::Allow => {}
            denied => return (access.deny_response(denied), "diagnostics"),
        }
        match (is_load, method) {
            (false, &hyper::Method::GET) => {
                (json_response_owned(StatusCode::OK, svc.status_json()), "diagnostics")
            }
            (false, &hyper::Method::POST) => {
                match svc.try_save(crate::kv_snapshot::SaveTrigger::Request).await {
                    Ok(Some(report)) => (
                        json_response_owned(
                            StatusCode::OK,
                            serde_json::json!({
                                "ok": true,
                                "file": svc.file().display().to_string(),
                                "bytes": report.bytes,
                                "keys": report.keys(),
                                "sites": report.sites,
                                "blocks": report.blocks,
                                "elapsed_ms": report.elapsed.as_millis() as u64,
                            })
                            .to_string(),
                        ),
                        "diagnostics",
                    ),
                    Ok(None) => (
                        json_response(
                            StatusCode::CONFLICT,
                            r#"{"ok":false,"error":"a snapshot is already being written"}"#,
                        ),
                        "diagnostics",
                    ),
                    Err(e) => (
                        json_response_owned(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            serde_json::json!({ "ok": false, "error": e.to_string() }).to_string(),
                        ),
                        "diagnostics",
                    ),
                }
            }
            (true, &hyper::Method::POST) => {
                let report = svc.load_now().await;
                (
                    json_response_owned(
                        StatusCode::OK,
                        serde_json::json!({
                            "ok": !matches!(report.outcome, ephpm_kv::snapshot::LoadOutcome::Cold(_)),
                            "outcome": report.outcome.label(),
                            "reason": report.outcome.reason(),
                            "keys": report.restored,
                            "expired_skipped": report.expired,
                            "refused": report.refused,
                            "unknown_site": report.unknown_site,
                            "blocks": report.blocks,
                            "bad_blocks": report.bad_blocks,
                            "unreached_blocks": report.unreached_blocks,
                            "elapsed_ms": report.elapsed.as_millis() as u64,
                        })
                        .to_string(),
                    ),
                    "diagnostics",
                )
            }
            _ => {
                let allow = if is_load { "POST" } else { "GET, POST" };
                let resp = Response::builder()
                    .status(StatusCode::METHOD_NOT_ALLOWED)
                    .header("content-type", "text/plain")
                    .header("allow", allow)
                    .body(body::buffered(Full::new(Bytes::from_static(b"405 Method Not Allowed"))))
                    .expect("static 405 response");
                (resp, "error")
            }
        }
    }

    /// The database half of [`Router::readiness_check`]: `Some(503)` when a
    /// configured SQL proxy has never reached its upstream, `None` otherwise.
    ///
    /// Split out so the behavior can be tested without a live PHP runtime.
    ///
    /// With `detail = false` the reason omits the proxy's listen and upstream
    /// addresses (internal topology) and names only its kind.
    fn db_not_ready(
        db_health: Option<&Arc<crate::db_health::DbProxyHealth>>,
        detail: bool,
    ) -> Option<Response<ServerBody>> {
        let pending = db_health?.first_never_connected()?;
        let what = if detail { pending.describe() } else { format!("{} proxy", pending.kind()) };
        Some(json_response_owned(
            StatusCode::SERVICE_UNAVAILABLE,
            format!(
                r#"{{"status":"not_ready","reason":"database proxy has not reached its upstream: {}"}}"#,
                json_escape(&what)
            ),
        ))
    }

    /// PHP ETag cache, read side: answer a conditional GET/HEAD with `304`
    /// from the stored tag, without running PHP. `None` = run PHP.
    ///
    /// The caller has already checked the cache is enabled and the method is
    /// GET/HEAD. Matching is RFC 9110 weak comparison, the same rule the
    /// static-file path applies.
    fn php_etag_cache_hit(
        &self,
        site_key: Option<&str>,
        method: &str,
        path: &str,
        query: &str,
        if_none_match: Option<&str>,
    ) -> Option<Response<ServerBody>> {
        let client_tags = if_none_match?;
        let key = php_etag_cache_key(
            &self.php_etag_cache_config.key_prefix,
            site_key,
            method,
            path,
            query,
        );
        let stored = self.store.get(&key)?;
        let stored_etag = String::from_utf8_lossy(&stored);
        if !etag_matches_value(&stored_etag, client_tags) {
            return None;
        }
        Some(
            Response::builder()
                .status(StatusCode::NOT_MODIFIED)
                .header("etag", stored_etag.as_ref())
                .body(body::buffered(Full::new(Bytes::new())))
                .expect("304 builder"),
        )
    }

    /// PHP ETag cache, write side: remember the tag of a fresh PHP response,
    /// or forget a stale one.
    ///
    /// Only a `200` that carries an `ETag` and is safe to revalidate on the
    /// client's word alone is stored — not one with `Set-Cookie` (per-visitor
    /// state the 304 would skip re-issuing) or `Cache-Control: no-store` /
    /// `private` (the application said not to cache it). Any other response
    /// to the same URL drops the stored tag: otherwise a page that stopped
    /// sending an `ETag`, or started answering differently, would keep being
    /// served `304`s from the old tag until the TTL ran out.
    fn php_etag_cache_update(
        &self,
        site_key: Option<&str>,
        method: &str,
        path: &str,
        query: &str,
        resp: &Response<ServerBody>,
    ) {
        let key = php_etag_cache_key(
            &self.php_etag_cache_config.key_prefix,
            site_key,
            method,
            path,
            query,
        );
        let Some(etag) = php_etag_storable(resp) else {
            // A 304 from PHP itself confirms the client's copy without
            // saying anything new about the tag; leave the entry alone.
            if resp.status() != StatusCode::NOT_MODIFIED {
                self.store.remove(&key);
            }
            return;
        };
        let ttl = u64::try_from(self.php_etag_cache_config.ttl_secs)
            .ok()
            .filter(|secs| *secs > 0)
            .map(Duration::from_secs);
        self.store.set(key, etag.as_bytes().to_vec(), ttl);
    }

    /// Apply custom response headers from config.
    ///
    /// The header pairs are already validated to `(HeaderName,
    /// HeaderValue)` at Router construction time, so this hot-path
    /// method is one clone per pair — no per-response
    /// `HeaderName::from_bytes` / `HeaderValue::from_str` parse.
    fn apply_response_headers(&self, response: &mut Response<ServerBody>) {
        let headers = response.headers_mut();
        for (name, value) in &self.response_headers {
            headers.insert(name.clone(), value.clone());
        }
    }

    /// Run the middleware **request** phase for a static-file request, before
    /// the file is read (issue #395, security half). Fail-closed, exactly like
    /// the PHP path's request phase: a `RESPOND` verdict (e.g. an auth denial)
    /// short-circuits and the file is never served. A `REWRITE`'s path/header
    /// overrides are ignored on this branch (the file is already resolved and
    /// no PHP runs); only its appended response headers are carried through.
    #[allow(clippy::too_many_arguments)]
    /// Serve a request in the [`AUTH_NAMESPACE_PREFIX`] (`/_ephpm/auth/…`)
    /// sub-namespace by running the **global** request-phase middleware chain
    /// and returning its verdict (issue #487).
    ///
    /// This is how the `github-auth` issuer's login and OAuth-callback endpoints
    /// become reachable: those paths have no file on disk, so without this they
    /// would 404 at `resolve_fallback`. The chain's `RESPOND` (a GitHub redirect
    /// at login, a `Set-Cookie` + redirect at callback) is returned to the
    /// client; a `CONTINUE` (no mounted module claimed the path) is a `404` —
    /// the namespace is reserved, nothing else serves here.
    ///
    /// The **per-site preview gate is deliberately NOT run here.** The issuer's
    /// own endpoints must answer an unauthenticated visitor (that is what starts
    /// the login), so gating them would be a redirect loop. The gate protects
    /// everything else (static, PHP, WebSocket) — the paths that carry content.
    fn handle_auth_namespace(
        &self,
        req_headers: Option<&[(String, String)]>,
        method: &str,
        path: &str,
        query: &str,
        remote_addr: SocketAddr,
        site_key: Option<&str>,
        server_name: &str,
        is_https: bool,
        gate_repo: Option<&str>,
    ) -> (Response<ServerBody>, &'static str) {
        let Some(chain) = self.middleware_chain.as_ref() else {
            // No middleware at all → nothing can serve auth → 404 (reserved).
            return (error_response(StatusCode::NOT_FOUND, "404 Not Found"), "auth");
        };
        let ctx = ephpm_middleware::host::RequestCtx::new(
            method,
            path,
            query,
            &remote_addr.ip().to_string(),
            site_key.unwrap_or(""),
            req_headers.unwrap_or(&[]),
        )
        .with_scheme(is_https)
        .with_host(&normalize_host_key(server_name))
        // Load-bearing on the apex-less flow: the login path
        // (`/_ephpm/auth/github/login`) is dispatched here, and the issuer's
        // `start_login` reads this to seal the preview's repo into the state.
        .with_gate_repo(gate_repo.unwrap_or(""));
        // Per-vhost KV scope, exactly as the static/PHP request phases use — an
        // auth module may read this tenant's keyspace. Synchronous, so the guard
        // never spans an await.
        let verdict = {
            let _kv_scope =
                ephpm_middleware::host::enter_site_kv(self.middleware_kv_store(site_key));
            chain.evaluate(&ctx, path)
        };
        match verdict {
            crate::middleware::ChainVerdict::Respond { status, body, headers } => {
                (middleware_response(status, body, &headers), "auth")
            }
            crate::middleware::ChainVerdict::Continue { .. } => {
                (error_response(StatusCode::NOT_FOUND, "404 Not Found"), "auth")
            }
        }
    }

    fn static_request_phase(
        &self,
        req_headers: Option<&[(String, String)]>,
        method: &str,
        path: &str,
        query: &str,
        remote_addr: SocketAddr,
        site_key: Option<&str>,
        server_name: &str,
        is_https: bool,
        preview_gate: Option<&std::sync::Arc<ephpm_middleware::builtin::BuiltinModule>>,
        gate_repo: Option<&str>,
    ) -> StaticGate {
        // Nothing to run: no global chain AND no per-site gate. (The gate is
        // per-site, so a node with no `[[middleware]]` can still gate a preview.)
        if self.middleware_chain.is_none() && preview_gate.is_none() {
            return StaticGate::Continue(Vec::new());
        }
        // Static requests carry no buffered body, but scheme/host are still
        // authoritative from the connection (a `force_https` gate on static
        // assets needs the real scheme). The vhost identity is the canonical
        // site key, exactly as on the PHP path (issue #390).
        let ctx = ephpm_middleware::host::RequestCtx::new(
            method,
            path,
            query,
            &remote_addr.ip().to_string(),
            site_key.unwrap_or(""),
            req_headers.unwrap_or(&[]),
        )
        .with_scheme(is_https)
        .with_host(&normalize_host_key(server_name))
        // Set for consistency and for the global chain, which runs here too and
        // could start a login from a static path (issue #487, per-preview gate).
        .with_gate_repo(gate_repo.unwrap_or(""));
        // Per-vhost KV scope, exactly as on the PHP path (issue #376). This
        // method is synchronous throughout, so the guard never spans an await —
        // and it wraps BOTH the gate (whose share-token revocation reads this
        // vhost's KV) and the global chain.
        let _kv_scope = ephpm_middleware::host::enter_site_kv(self.middleware_kv_store(site_key));

        // The per-site access gate runs FIRST and fail-closed: a `Respond`
        // (redirect to login / 403) short-circuits before the file is read, so
        // an unauthenticated request to a gated preview never leaks a static
        // asset's bytes off disk (issue #487). The gate only ever CONTINUEs
        // (admit) or RESPONDs; it does not rewrite.
        if let Some(gate) = preview_gate
            && let ephpm_middleware::builtin::Verdict::Respond { status, body, headers } =
                gate.invoke(&ctx)
        {
            return StaticGate::Respond(middleware_response(status, body, &headers));
        }

        let Some(chain) = self.middleware_chain.as_ref() else {
            return StaticGate::Continue(Vec::new());
        };
        match chain.evaluate(&ctx, path) {
            crate::middleware::ChainVerdict::Respond { status, body, headers } => {
                StaticGate::Respond(middleware_response(status, body, &headers))
            }
            crate::middleware::ChainVerdict::Continue { response_headers, .. } => {
                StaticGate::Continue(response_headers)
            }
        }
    }

    /// Run the middleware **response** phase over a generated response, letting
    /// response-capable modules transform it (compression, ETag, header
    /// injection) in reverse chain order.
    ///
    /// Only **buffered** responses are transformed: a streamed body
    /// (worker-mode `send_response_stream`, large files streamed from disk)
    /// has no exact `size_hint` — only a fully-in-memory `Full<Bytes>` reports
    /// one — and bypasses the phase untouched, so a stream is never buffered
    /// or corrupted. Header values that are not valid UTF-8 are invisible to
    /// modules and pass through unchanged. When a module replaced the body,
    /// `Content-Length` is recomputed here.
    #[allow(clippy::too_many_arguments)]
    async fn run_response_phase(
        &self,
        response: Response<ServerBody>,
        req_headers: Option<&[(String, String)]>,
        method: &str,
        path: &str,
        query: &str,
        remote_addr: SocketAddr,
        site_key: Option<&str>,
        server_name: &str,
        is_https: bool,
        gate_repo: Option<&str>,
    ) -> Response<ServerBody> {
        use hyper::body::Body as _;

        let Some(chain) = self.middleware_chain.as_ref() else {
            return response;
        };
        let (mut parts, body) = response.into_parts();

        // Buffered-only: a streamed body has no exact size_hint. Bypass rather
        // than risk buffering (or corrupting) a stream.
        if body.size_hint().exact().is_none() {
            static STREAM_BYPASS_LOG: std::sync::Once = std::sync::Once::new();
            STREAM_BYPASS_LOG.call_once(|| {
                tracing::debug!(
                    "response-phase middleware skipped for streamed responses (v1: buffered only)"
                );
            });
            return Response::from_parts(parts, body);
        }

        // The body's exact size_hint guarantees it is already in memory, so
        // this collect resolves immediately without blocking.
        let collected = match body.collect().await {
            Ok(buf) => buf.to_bytes(),
            Err(err) => {
                // Unreachable for a buffered `Full<Bytes>` (uninhabited error
                // type); handle defensively rather than panic.
                tracing::error!(%err, "response-phase body collect failed; returning 500");
                return error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "500 Internal Server Error",
                );
            }
        };

        // Split headers: UTF-8-decodable ones are visible to (and mutable by)
        // modules; any non-decodable value passes through untouched so a rare
        // binary header is never lost in the round-trip.
        let mut decodable: Vec<(String, String)> = Vec::new();
        let mut opaque: Vec<(hyper::header::HeaderName, hyper::header::HeaderValue)> = Vec::new();
        for (name, value) in &parts.headers {
            match value.to_str() {
                Ok(text) => decodable.push((name.as_str().to_owned(), text.to_owned())),
                Err(_) => opaque.push((name.clone(), value.clone())),
            }
        }

        let ctx = ephpm_middleware::host::RequestCtx::new(
            method,
            path,
            query,
            &remote_addr.ip().to_string(),
            site_key.unwrap_or(""),
            req_headers.unwrap_or(&[]),
        )
        .with_scheme(is_https)
        .with_host(&normalize_host_key(server_name))
        // Harmless in the response phase (no issuer runs here), set for
        // consistency with the request phases.
        .with_gate_repo(gate_repo.unwrap_or(""));
        // Per-vhost KV scope for the response phase too (issue #376). Scoped
        // to the synchronous call: the body `.collect().await` above is
        // already done, and nothing awaits between here and the drop.
        let outcome = {
            let _kv_scope =
                ephpm_middleware::host::enter_site_kv(self.middleware_kv_store(site_key));
            chain.run_response_phase(
                &ctx,
                path,
                parts.status.as_u16(),
                decodable,
                collected.to_vec(),
            )
        };

        parts.status = StatusCode::from_u16(outcome.status).unwrap_or(parts.status);
        parts.headers.clear();
        for (name, value) in &outcome.headers {
            match (
                hyper::header::HeaderName::from_bytes(name.as_bytes()),
                hyper::header::HeaderValue::from_str(value),
            ) {
                (Ok(name), Ok(value)) => {
                    parts.headers.append(name, value);
                }
                _ => tracing::warn!(
                    header = %name,
                    "response-phase header is not valid HTTP — skipped"
                ),
            }
        }
        for (name, value) in opaque {
            parts.headers.append(name, value);
        }
        if outcome.body_replaced {
            // The body changed — make Content-Length authoritative so a
            // transform (compression, rewrite) can't desync framing.
            parts.headers.remove(hyper::header::CONTENT_LENGTH);
            if let Ok(value) = hyper::header::HeaderValue::from_str(&outcome.body.len().to_string())
            {
                parts.headers.insert(hyper::header::CONTENT_LENGTH, value);
            }
        }

        Response::from_parts(parts, body::buffered(Full::new(Bytes::from(outcome.body))))
    }

    /// Check if an IP address matches any trusted proxy CIDR.
    fn is_trusted_proxy(&self, ip: IpAddr) -> bool {
        // An IPv4 peer on a dual-stack listener arrives as `::ffff:a.b.c.d`;
        // match it against IPv4 `trusted_proxies` entries.
        let ip = ip.to_canonical();
        self.trusted_proxies.iter().any(|net| net.contains(&ip))
    }

    /// Walk X-Forwarded-For from right to left, return the first untrusted IP.
    ///
    /// An entry that does not parse as an IP address stops the walk with
    /// `None`: everything to its left was supplied by someone the trusted hops
    /// do not vouch for, so skipping past it would let the client pick its own
    /// address.
    ///
    /// Uses `rsplit` to scan right-to-left in place — no `Vec` allocation for
    /// the (typically 1-3 element) proxy chain on this per-request path.
    fn resolve_xff(&self, xff: &str) -> Option<IpAddr> {
        for ip_str in xff.rsplit(',') {
            let ip = ip_str.trim().parse::<IpAddr>().ok()?;
            if !self.is_trusted_proxy(ip) {
                return Some(ip);
            }
        }
        // All IPs in the chain are trusted — use the leftmost.
        xff.split(',').next().and_then(|s| s.trim().parse().ok())
    }
}

/// Check if a URI path contains a hidden (dot-prefixed) segment.
///
/// Splits on `\` as well as `/`, for the reason [`has_dot_dot_segment`] and
/// [`has_deploy_manifest_segment`] do: Windows treats the backslash as a real
/// separator once the path is joined onto a document root, so
/// `/wp-content\.htaccess` opens the dotfile while presenting here as a single
/// segment beginning with `w` (issue #466). [`percent_decode_path`] now
/// refuses such a path outright, so in the shipped request path this is the
/// second line rather than the first — it stays because a gate that is only
/// correct given its caller is a gate that drifts.
///
/// The NTFS trailing-`.`/space and `::$DATA` shapes
/// [`normalize_segment_filename`] strips for the manifest matcher are
/// deliberately **not** applied here, and the asymmetry is not an oversight:
/// both quirks alter the *end* of a name, while this rule keys off its *first*
/// character. `.htaccess.` and `.htaccess::$DATA` still begin with a dot and
/// are already refused, and no suffix trick can turn a name that does not
/// start with `.` into one that does. Confirmed against a live Windows server
/// (both shapes answered 403 unchanged) before deciding to leave them out.
fn has_hidden_segment(uri_path: &str) -> bool {
    uri_path.split(['/', '\\']).any(|segment| {
        segment.starts_with('.') && !segment.is_empty() && segment != "." && segment != ".."
    })
}

/// How a request naming an ePHPm deploy manifest is answered
/// (`[server.static] deploy_manifests`). Parsed once at Router construction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DeployManifestMode {
    /// Refuse with `403 Forbidden` — the default (fail closed).
    Deny,
    /// Refuse with `404 Not Found`.
    Ignore,
    /// Serve the path like any other file.
    Allow,
}

impl DeployManifestMode {
    /// Parse the config string. `None` for an unrecognised value — the caller
    /// warns and falls back to [`Self::Deny`].
    fn parse(value: &str) -> Option<Self> {
        match value {
            "deny" => Some(Self::Deny),
            "ignore" => Some(Self::Ignore),
            "allow" => Some(Self::Allow),
            _ => None,
        }
    }
}

/// Filenames ePHPm's deploy tooling uses for an application's deploy manifest.
///
/// `ephpm.json` is included even though a tenant could plausibly own a file by
/// that name: leaving it out would leave the hole open for whichever pipeline
/// emits JSON, and an application that genuinely needs to publish its own
/// `/ephpm.json` has the `[server.static] deploy_manifests` escape hatch.
const DEPLOY_MANIFEST_NAMES: [&str; 3] = ["ephpm.yaml", "ephpm.yml", "ephpm.json"];

/// Reduce a URI path segment to the filename the operating system would
/// actually open.
///
/// Two Windows quirks make a byte-exact comparison unsafe as a security check:
///
/// * NTFS strips trailing `.` and space from a name, so `ephpm.yaml.` opens
///   `ephpm.yaml`.
/// * An alternate-data-stream suffix (`ephpm.yaml::$DATA`) addresses the
///   file's default stream. `:` is legal in a URI path segment (RFC 3986) and
///   `%3A` decodes to it, so it reaches the filesystem.
///
/// Applied on **every** platform, not `cfg(windows)`-gated: a deny rule an
/// operator verifies on Linux must behave identically on Windows, and the only
/// cost elsewhere is over-refusing a file literally named `ephpm.yaml.`.
fn normalize_segment_filename(segment: &str) -> &str {
    segment.split(':').next().unwrap_or(segment).trim_end_matches(['.', ' '])
}

/// Check whether any segment of `uri_path` names a deploy manifest.
///
/// Every segment, not just the last, mirroring [`has_hidden_segment`]: a
/// checkout copied under the document root puts the manifest at
/// `/some-app/ephpm.yaml`, which is exactly as sensitive as `/ephpm.yaml`.
/// Case-insensitive, because macOS and Windows filesystems are.
///
/// Splits on `\` as well as `/`, for the reason [`has_dot_dot_segment`] does:
/// once the URI path is joined onto a document root, Windows treats the
/// backslash as a real separator, so `/app\ephpm.yaml` opens the same file a
/// `/`-separated path would while presenting as a single URI segment.
fn has_deploy_manifest_segment(uri_path: &str) -> bool {
    uri_path.split(['/', '\\']).any(|segment| {
        let name = normalize_segment_filename(segment);
        DEPLOY_MANIFEST_NAMES.iter().any(|manifest| name.eq_ignore_ascii_case(manifest))
    })
}

/// Returns `true` if any segment of `path` is exactly `..`.
///
/// Both `/` and `\` count as separators: once the URI path is joined onto a
/// document root, Windows treats the backslash as a real separator, so
/// `/a\..\b` traverses exactly like `/a/../b`.
fn has_dot_dot_segment(path: &str) -> bool {
    path.split(['/', '\\']).any(|segment| segment == "..")
}

/// Percent-decode a URI path so static-file lookup and routing work
/// against the literal characters the client meant.
///
/// Returns `None` if the input is malformed (truncated `%`, non-hex
/// digits), contains a `/` or `\` in **any** form (encoded or literal), or
/// contains a `..` path segment — all three would let the request address a
/// file the URI-level checks never saw. Nothing downstream normalizes dot
/// segments: the joined path goes straight to the filesystem, so
/// `/../b/index.php` on a raw socket (browsers normalize it away, `curl
/// --path-as-is` does not) would otherwise escape the document root and
/// bypass prefix-based blocks like `/vendor/*`. Callers should treat `None`
/// as a 400.
///
/// # Why a literal `\` is refused, on every platform
///
/// Windows treats `\` as a path separator, so once a URI path is joined onto
/// a document root, `/wp-content\.htaccess` opens the same file
/// `/wp-content/.htaccess` does — while presenting to every URI-level gate as
/// a *single* segment that starts with `w`, not `.`. Measured on Windows
/// before this check existed (issue #466): `GET /wp-content/.htaccess` → 403,
/// `GET /wp-content\.htaccess` → 200 with the file's contents, and
/// `GET /vendor\x.txt` → 200 through a `blocked_paths = ["/vendor/*"]` rule.
///
/// Refusing here rather than teaching each gate to split on `\` is deliberate:
/// this is the one place every request path passes through, so
/// `hidden_files`, `deploy_manifests`, `blocked_paths`, the PHP-execution
/// allowlist and any gate added later are all covered at once, instead of one
/// gate at a time as each is noticed. The individual matchers still split on
/// `\` as well — belt and braces, so a future caller that reaches a gate by
/// another route is not silently wrong.
///
/// Not `cfg(windows)`-gated, for the reason
/// [`normalize_segment_filename`] is not: a deny rule an operator verifies on
/// Linux must behave identically on Windows. The cost elsewhere is refusing a
/// request for a file whose name literally contains a backslash (legal on
/// Unix, and unreachable in practice already — `\` is not a valid URI path
/// character under RFC 3986, so a conforming client sends `%5C`, which this
/// function has always refused).
///
/// The output is validated as UTF-8; an invalid sequence also yields
/// `None`. ASCII paths (the overwhelming majority) round-trip exactly.
fn percent_decode_path(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    // Checked ahead of the `%` fast path so both the literal and the encoded
    // form are refused by one rule. `%5C` is caught by the decode loop below.
    if bytes.contains(&b'\\') {
        return None;
    }
    // Fast path: the overwhelming majority of request paths contain no `%`.
    // `raw` is already a valid `&str` (UTF-8), so with nothing to decode we
    // can hand back an owned copy without the byte-by-byte scan, the
    // `Vec<u8>` build, or the trailing `from_utf8` re-validation.
    if !bytes.contains(&b'%') {
        return if has_dot_dot_segment(raw) { None } else { Some(raw.to_owned()) };
    }
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = hex_nibble(bytes[i + 1])?;
            let lo = hex_nibble(bytes[i + 2])?;
            let byte = (hi << 4) | lo;
            if byte == b'/' || byte == b'\\' {
                return None;
            }
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    let decoded = String::from_utf8(out).ok()?;
    // `%2e%2e` decodes to `..`, so the dot-segment check has to run on the
    // decoded form, not the raw one.
    if has_dot_dot_segment(&decoded) {
        return None;
    }
    Some(decoded)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Test-only reference implementation kept for the legacy glob unit
/// tests; production routing uses [`CompiledGlob::matches`] which is
/// pre-split at Router construction.
#[cfg(test)]
fn is_path_blocked(uri_path: &str, blocked: &[String]) -> bool {
    blocked.iter().any(|pattern| glob_match(pattern, uri_path))
}

/// Simple glob matching for URI paths.
///
/// Kept for the unit-test corpus that pins the historical match
/// semantics; production paths go through [`CompiledGlob::matches`],
/// which uses this same segment-matching logic but on pre-split
/// segments so the hot path is allocation-free.
#[cfg_attr(not(test), allow(dead_code))]
///
/// Supports `*` as a wildcard matching any sequence of characters within
/// a single path segment (no `/`), and exact prefix matching for patterns
/// ending with `/*` (matches the directory and all children).
fn glob_match(pattern: &str, path: &str) -> bool {
    if !pattern.contains('*') {
        // Exact match or prefix match for directories
        return path == pattern || (pattern.ends_with('/') && path.starts_with(pattern));
    }

    // Split into segments and match segment-by-segment
    let pat_segs: Vec<&str> = pattern.split('/').collect();
    let uri_segs: Vec<&str> = path.split('/').collect();

    // Pattern ending with /* matches directory and all children
    if pattern.ends_with("/*") && pat_segs.len() == uri_segs.len().min(pat_segs.len()) {
        let prefix = &pat_segs[..pat_segs.len() - 1];
        let uri_prefix = &uri_segs[..prefix.len().min(uri_segs.len())];
        if prefix.len() <= uri_segs.len()
            && prefix.iter().zip(uri_prefix.iter()).all(|(p, s)| segment_match(p, s))
        {
            return true;
        }
    }

    if pat_segs.len() != uri_segs.len() {
        return false;
    }

    pat_segs.iter().zip(uri_segs.iter()).all(|(p, s)| segment_match(p, s))
}

/// Match a single path segment against a pattern segment.
/// `*` matches any non-empty sequence of characters.
fn segment_match(pattern: &str, segment: &str) -> bool {
    if pattern == "*" {
        return !segment.is_empty();
    }
    if !pattern.contains('*') {
        return pattern == segment;
    }
    // Simple *.ext or prefix* matching
    if let Some(suffix) = pattern.strip_prefix('*') {
        return segment.ends_with(suffix);
    }
    if let Some(prefix) = pattern.strip_suffix('*') {
        return segment.starts_with(prefix);
    }
    // prefix*suffix
    if let Some((prefix, suffix)) = pattern.split_once('*') {
        return segment.starts_with(prefix)
            && segment.ends_with(suffix)
            && segment.len() >= prefix.len() + suffix.len();
    }
    pattern == segment
}

/// Collect inbound request headers into owned `(name, value)` pairs, dropping
/// any header whose name (case-insensitively) appears in `strip` before it can
/// reach the middleware chain or PHP.
///
/// `strip` is the router's [`Router::ingest_strip_headers`] list — always
/// `proxy` (httpoxy) plus every configured JWT `claims_header`. Stripping here,
/// at the single ingest point shared by the fpm and worker dispatch paths,
/// guarantees a client-forged value can never surface as `$_SERVER['HTTP_*']`
/// even when the JWT middleware is skipped by its `match` glob (or absent).
///
/// **Multiple `Cookie` fields are folded into one, joined with `"; "`.** An
/// HTTP/2 or HTTP/3 client MAY split its cookies across several `cookie` header
/// fields for better HPACK/QPACK compression (RFC 9113 §8.2.3, RFC 9114 §4.2.1,
/// RFC 7540 §8.1.2.5), and a recipient handing the request to a non-HTTP/2
/// context — here the PHP SAPI — MUST concatenate them with the two-octet
/// `"; "` delimiter first. Browsers do this routinely over h2/h3, so without
/// the fold `$_COOKIE` and the middleware `Cookie` accessor would see only the
/// first field (and `$_SERVER['HTTP_COOKIE']`, registered per occurrence, only
/// the last) — dropping cookies and breaking session auth for real browsers
/// while single-header clients (curl, HTTP/1.1, a re-folding proxy) worked.
/// Folding at this one shared point fixes every consumer consistently. The
/// fold is transport-agnostic: an HTTP/1.1 client that sent two `Cookie` lines
/// would be handled identically (browsers simply never do).
fn extract_headers(headers: &hyper::HeaderMap, strip: &[String]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::with_capacity(headers.len());
    // Index in `out` of the single folded `cookie` entry, once seen.
    let mut cookie_idx: Option<usize> = None;
    for (name, value) in headers {
        if strip.iter().any(|s| name.as_str().eq_ignore_ascii_case(s)) {
            continue;
        }
        // Decode the value lossily rather than discarding it. `to_str()` errs on
        // any byte outside printable ASCII (RFC 9110 §5.5 obs-text), so a header
        // carrying a raw UTF-8 byte — a `Cookie` whose value holds an unencoded
        // UTF-8 char, a `Referer` with a non-ASCII path, a `User-Agent` — would
        // otherwise be emptied to `""` and the whole field lost (on the `cookie`
        // path, every cookie in that field). `from_utf8_lossy` keeps valid UTF-8
        // (the real-world case) byte-for-byte and maps stray bytes to U+FFFD,
        // never dropping the field. RFC 3875 §4.1.18 requires the value pass
        // through to the CGI/SAPI environment.
        let value = String::from_utf8_lossy(value.as_bytes()).into_owned();
        if name.as_str().eq_ignore_ascii_case("cookie") {
            if let Some(i) = cookie_idx {
                // A later `cookie` field: append to the first one with "; ",
                // skipping empties so the result never has a dangling delimiter.
                if !value.is_empty() {
                    let folded = &mut out[i].1;
                    if folded.is_empty() {
                        *folded = value;
                    } else {
                        folded.push_str("; ");
                        folded.push_str(&value);
                    }
                }
                continue;
            }
            // First `cookie` field: push it normally and remember where it
            // landed so later fields fold into it, in received order.
            cookie_idx = Some(out.len());
        }
        out.push((name.to_string(), value));
    }
    out
}

/// Map an HTTP method to a `&'static str` metrics label.
///
/// Standard methods return their canonical spelling as a `&'static str`
/// (no allocation on the metrics hot path, issue #136). Any non-standard
/// verb collapses to `"OTHER"` so a client sending random custom methods
/// cannot explode Prometheus `method`-label cardinality.
fn method_metric_label(method: &hyper::Method) -> &'static str {
    match *method {
        hyper::Method::GET => "GET",
        hyper::Method::POST => "POST",
        hyper::Method::PUT => "PUT",
        hyper::Method::DELETE => "DELETE",
        hyper::Method::HEAD => "HEAD",
        hyper::Method::OPTIONS => "OPTIONS",
        hyper::Method::PATCH => "PATCH",
        hyper::Method::TRACE => "TRACE",
        hyper::Method::CONNECT => "CONNECT",
        _ => "OTHER",
    }
}

/// Whether a response status makes the request's **server** span an OTel
/// `Error`.
///
/// From the OpenTelemetry HTTP semantic conventions (HTTP spans; stable since
/// semconv v1.23.0 and unchanged through the current 1.3x line):
///
/// > For HTTP status codes in the 5xx range, as well as any other code the
/// > client failed to interpret, span status MUST be set to `Error`. For HTTP
/// > status codes in the 4xx range span status MUST be left unset in case of
/// > `SpanKind.SERVER` and MUST be set to `Error` in case of `SpanKind.CLIENT`.
///
/// ePHPm's `http.request` span is a SERVER span, so this is a pure
/// status-class check and not a judgement call: a 404 or a 401 is a normal
/// outcome of serving and must NOT paint the trace red, while a 500 from PHP
/// or a 504 from the request deadline must.
///
/// Kept as a named function rather than an inline `is_server_error()` so the
/// rule — and specifically the 4xx exclusion, which is the part people get
/// wrong — is unit-testable and has somewhere to cite the spec.
fn server_span_status_is_error(status: StatusCode) -> bool {
    status.is_server_error()
}

/// The tracing target the access log travels on. A file-only fmt layer in the
/// `ephpm` binary's `main` subscribes to exactly this target, and the main
/// (stdout / service-log) layer silences it, so an enabled access log is
/// written only to `[server.logging] access` — never echoed to the console.
const ACCESS_LOG_TARGET: &str = "access_log";

/// Safe, owned request envelope captured before dispatch for the access log.
///
/// Carries only fields that cannot leak a credential: no request headers
/// (`Authorization`/`Cookie`), no query string, no `$_SERVER` value. See the
/// capture site in [`Router::handle`] for the full rationale.
struct AccessLogCapture {
    method: String,
    /// Request path only — never the query string (it can carry tokens).
    path: String,
    version: &'static str,
    client_ip: IpAddr,
}

/// Map an HTTP version to a stable `&'static str` for the access log.
fn http_version_label(version: http::Version) -> &'static str {
    match version {
        http::Version::HTTP_09 => "HTTP/0.9",
        http::Version::HTTP_10 => "HTTP/1.0",
        http::Version::HTTP_11 => "HTTP/1.1",
        http::Version::HTTP_2 => "HTTP/2",
        http::Version::HTTP_3 => "HTTP/3",
        _ => "HTTP/?",
    }
}

/// Emit one access-log record on the [`ACCESS_LOG_TARGET`] tracing target.
///
/// Only the safe request/response envelope in [`AccessLogCapture`] plus the
/// response status, duration, and body size are logged — never a header,
/// query string, or `$_SERVER` credential. `bytes` is `None` for a streaming
/// response whose size is unknown at header time, in which case the field is
/// simply omitted rather than logged as a misleading zero.
fn emit_access_log(cap: &AccessLogCapture, status: u16, duration_ms: f64, bytes: Option<u64>) {
    match bytes {
        Some(bytes) => tracing::info!(
            target: ACCESS_LOG_TARGET,
            method = %cap.method,
            path = %cap.path,
            version = cap.version,
            status,
            duration_ms,
            bytes,
            client_ip = %cap.client_ip,
            "access"
        ),
        None => tracing::info!(
            target: ACCESS_LOG_TARGET,
            method = %cap.method,
            path = %cap.path,
            version = cap.version,
            status,
            duration_ms,
            client_ip = %cap.client_ip,
            "access"
        ),
    }
}

/// Map an HTTP status code to a `&'static str` metrics label.
///
/// The `metrics` macros require label values to be `'static`; returning a
/// static literal keeps the metrics hot path allocation-free (issue #136)
/// where the previous code allocated `status.as_u16().to_string()` per
/// request. Covers the status codes this server and typical PHP
/// applications emit; anything outside the set collapses to `"other"` so
/// an app returning arbitrary codes cannot explode `status`-label
/// cardinality.
fn status_metric_label(status: StatusCode) -> &'static str {
    match status.as_u16() {
        200 => "200",
        201 => "201",
        202 => "202",
        204 => "204",
        206 => "206",
        301 => "301",
        302 => "302",
        303 => "303",
        304 => "304",
        307 => "307",
        308 => "308",
        400 => "400",
        401 => "401",
        403 => "403",
        404 => "404",
        405 => "405",
        406 => "406",
        409 => "409",
        410 => "410",
        413 => "413",
        415 => "415",
        421 => "421",
        422 => "422",
        429 => "429",
        500 => "500",
        501 => "501",
        502 => "502",
        503 => "503",
        504 => "504",
        _ => "other",
    }
}

/// Synthesize a `Host` header from the URI `:authority` when the request has
/// none.
///
/// HTTP/2 and HTTP/3 carry the host in the `:authority` pseudo-header, which
/// hyper exposes as the request-URI authority rather than a `Host` header. So
/// that every downstream host consumer agrees — vhost/document-root resolution
/// (`extract_server_name`), the trusted-host gate, and the `HTTP_HOST`
/// `$_SERVER` variable PHP receives (built from the `Host` header) — this copies
/// the authority into a real `Host` header at ingress. Idempotent: a request
/// that already carries a `Host` header (HTTP/1.1) is left untouched.
fn ensure_host_header<B>(req: &mut Request<B>) {
    if !req.headers().contains_key(http::header::HOST)
        && let Some(authority) = req.uri().authority().cloned()
        && let Ok(value) = hyper::header::HeaderValue::from_str(authority.as_str())
    {
        req.headers_mut().insert(http::header::HOST, value);
    }
}

/// Build the CGI `REQUEST_URI` as the origin-form target: the path plus an
/// optional `?query`, never a scheme or authority.
///
/// Over HTTP/1.1 hyper's request URI is already origin-form (`/path?q`), but
/// over HTTP/2 and HTTP/3 it is the absolute form (`https://host/path?q`).
/// Handing that absolute form to PHP as `REQUEST_URI` makes apps build
/// canonical redirects to a mangled URL — e.g. WordPress redirected `/` to
/// `https://demo.preview.ephpm.devhttps/demo.preview.ephpm.dev/`. Taking
/// `path_and_query` yields the identical `/path?q` for every protocol version.
fn request_uri_origin_form<B>(req: &Request<B>) -> String {
    req.uri()
        .path_and_query()
        .map_or_else(|| req.uri().path().to_string(), |pq| pq.as_str().to_string())
}

fn extract_server_name<B>(req: &Request<B>) -> String {
    // HTTP/1.1 carries the host in the `Host` header; HTTP/2 and HTTP/3 carry it
    // in the `:authority` pseudo-header, which hyper exposes as the request-URI
    // authority, NOT as a synthesized `Host` header. Reading only `Host` made
    // every browser request over TLS (which negotiates HTTP/2 via ALPN) resolve
    // to `localhost` — the default document root — so multi-tenant vhosts 404'd
    // over HTTPS while working over HTTP/1.1. Prefer `Host`, then fall back to
    // the URI authority, and only then to `localhost`.
    if let Some(host) = req
        .headers()
        .get("host")
        .and_then(|v| v.to_str().ok())
        .map(|h| split_host_port(h).0)
        .filter(|h| !h.is_empty())
    {
        return host.to_string();
    }
    if let Some(authority) = req.uri().authority() {
        // `Authority::host()` already excludes any userinfo and port.
        return authority.host().to_string();
    }
    "localhost".to_string()
}

/// Normalize a raw `Host` value into the canonical vhost-lookup key: strip the
/// port, strip a single trailing FQDN-root dot, and lowercase.
///
/// This is the one normalization shared by every host-keyed lookup —
/// [`Router::resolve_site`] (which turns it into the canonical site key), the
/// [`is_valid_site_key`] gate that guards the `sites_dir` join, and
/// [`crate::site_wire_auth::SiteWireAuth`] (which applies it to a client-
/// asserted MySQL username). Keeping them on a single function is what stops the
/// normalizations from drifting apart (a pentest found `resolve_site` and the
/// SERVER_NAME path lowercasing/suffix-stripping differently).
///
/// Note this is only *half* of a tenant's identity: it does not strip
/// `[server] sites_domain_suffix`, so it is not on its own a site key. The
/// canonical key is what [`Router::resolve_site`] returns — a fixed point of
/// this function, by construction (already lowercase, port-free, and with no
/// trailing dot), which is what lets the wire path apply this to a username and
/// land on the same key the router injected.
pub(crate) fn normalize_host_key(host: &str) -> String {
    split_host_port(host).0.trim_end_matches('.').to_ascii_lowercase()
}

/// Split a `Host`/authority value into `(host, port)`, honouring IPv6 literals.
///
/// `Host = uri-host [ ":" port ]` and `uri-host` may be a bracketed `IP-literal`
/// (RFC 9110 §7.2, RFC 3986 §3.2.2), so a bare `split(':')` turns `[::1]:8080`
/// into `"["` — breaking `SERVER_NAME`, the vhost key, and `trusted_hosts`
/// matching for every IPv6-literal client. A bracketed literal is returned WITH
/// its brackets (`[::1]`), the form `trusted_hosts` is written in and a vhost
/// dir is named by. For an unbracketed host the trailing `":port"` is split off
/// only when the host part has no other colon — otherwise it is itself a bare
/// IPv6 literal (which cannot carry a port) and is kept whole.
fn split_host_port(host: &str) -> (&str, Option<&str>) {
    if host.starts_with('[') {
        // IP-literal: the host runs through the closing ']'.
        if let Some(close) = host.find(']') {
            let host_part = &host[..=close];
            let port = host[close + 1..].strip_prefix(':').filter(|p| !p.is_empty());
            return (host_part, port);
        }
        return (host, None); // malformed: no closing bracket
    }
    match host.rsplit_once(':') {
        Some((h, p)) if !h.contains(':') => (h, Some(p)),
        _ => (host, None),
    }
}

/// The KV scope `ephpm_kv_*` gets for one PHP request.
///
/// * No multi-tenant store (single-site mode): the global store.
/// * A matched vhost: that site's store, keyed by its **canonical** site key
///   ([`SiteIdentities::kv`]) — the only path that creates a site store.
/// * A multi-tenant node and a `Host` that matched no vhost: no store at all.
///   Every `ephpm_kv_*` call fails ("no per-site KV context"). Creating a store
///   here, keyed by the raw `Host`, was KV stress report F-2: each unique header
///   value minted a never-freed `Store` (30,000 requests: 90 MB → 2 GB).
fn kv_scope(
    multi_tenant: Option<&ephpm_kv::multi_tenant::MultiTenantStore>,
    site_key: Option<&str>,
) -> ephpm_php::kv_bridge::KvSiteScope {
    use ephpm_php::kv_bridge::KvSiteScope;
    match (multi_tenant, site_key) {
        (None, _) => KvSiteScope::Global,
        (Some(mt), Some(key)) if !key.is_empty() => KvSiteScope::Site(mt.get_site_store(key)),
        (Some(_), _) => KvSiteScope::Unmatched,
    }
}

/// Vhost key used for OPcache clustered invalidation (`opcache:version:<key>`).
///
/// Takes the request's already-resolved canonical site key (see
/// [`ResolvedSite`]) rather than re-normalizing the `Host` header, so a request
/// served from `<sites_dir>/blog/` invalidates against `opcache:version:blog` —
/// matching exactly what `ephpm deploy --site blog` writes — no matter which of
/// that vhost's names (`blog`, `blog.localhost`, `BLOG.`) the client used.
///
/// A host that names no known site has no deployable identity, so it maps to
/// [`crate::opcache::DEFAULT_VHOST`] (the default document root) rather than to
/// a key invented from the header. That also keeps the invalidation key space
/// bounded by the site fleet instead of by what a client can type.
///
/// That sentinel is **uppercase**, which is what stops it from colliding with a
/// real tenant (issue #450) — the same "unspellable bucket" property the PHP
/// ETag cache key gets from its empty site component, in the form this key
/// needs. Empty would work for a key the operator never sees; this one is a
/// Prometheus label, a log field, and the value `ephpm deploy` writes with no
/// `--site`, so it has to stay readable. [`is_valid_site_key`] rejects
/// uppercase and the router lowercases every `Host`, so no `sites_dir`
/// directory can produce it.
fn opcache_vhost_key(site_key: Option<&str>) -> String {
    site_key.map_or_else(|| crate::opcache::DEFAULT_VHOST.to_string(), str::to_owned)
}

/// Whether a **normalized** host key (see [`normalize_host_key`]) is safe to
/// join onto `sites_dir` as a virtual-host directory name.
///
/// This is the fix for the unauthenticated `Host`-header path traversal
/// (issue #275): `sites_dir.join(host)` with an unsanitized `Host` let
/// `Host: ../../../../../etc` + `GET /passwd` escape `sites_dir` and serve
/// `/etc/passwd`, and `Host: ../single` point the document root — and PHP
/// execution — at an arbitrary directory. The downstream containment checks
/// (`serve_file`'s `starts_with(canonical_root)` and `php_script_contained`)
/// could not catch it because they are anchored to *this* attacker-chosen
/// root, which canonicalizes to the escaped directory.
///
/// The rule is a strict allowlist rather than a `..` denylist: a key is valid
/// only if it is a non-empty sequence of DNS-style labels drawn from
/// `[a-z0-9._-]`, with no empty label. That single "no empty label" test
/// rejects every dangerous dot combination at once — a bare `.`/`..`, an
/// embedded `a..b`, and a leading/trailing dot — while `/`, `\`, NUL, and any
/// other separator or control byte are simply outside the charset. Because no
/// `..` segment and no path separator can survive, `sites_dir.join(key)` can
/// only ever name a direct child of `sites_dir` — the escape is closed
/// lexically, independent of `trusted_hosts` (empty by default).
///
/// Note this is a *lexical* guarantee, deliberately not a
/// `canonicalize().starts_with(sites_dir)` check: the router intentionally
/// supports a site directory that is a symlink to a release tree outside
/// `sites_dir` (atomic-deploy layout — see [`Router::canonical_root`]), and a
/// canonical-containment gate would break that supported pattern. Confining
/// the join to a direct child is enough, since the label can no longer contain
/// traversal primitives.
///
/// The rule itself lives in [`ephpm_config::is_valid_site_key`] so that
/// `Config::validate` applies the *same* allowlist to `[server.host_map]`
/// aliases and targets (issue #688) — one function, no drift between what the
/// config accepts and what the router will join.
pub(crate) fn is_valid_site_key(key: &str) -> bool {
    ephpm_config::is_valid_site_key(key)
}

/// Build a JSON response with the given status and body.
///
/// Takes a `&'static str` and constructs the body with
/// [`Bytes::from_static`], so canned responses (`/_ephpm/health`,
/// `/_ephpm/ready`) do not allocate a `Vec<u8>` per request.
fn json_response(status: StatusCode, body: &'static str) -> Response<ServerBody> {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(body::buffered(Full::new(Bytes::from_static(body.as_bytes()))))
        .expect("static json response")
}

/// Stash PHP-path timings in the response extensions so `Router::handle`
/// can hand the already-taken measurements to the request timeline without
/// re-measuring anything.
fn with_php_timings(
    mut resp: Response<ServerBody>,
    timings: crate::timeline::PhpTimings,
) -> Response<ServerBody> {
    resp.extensions_mut().insert(timings);
    resp
}

/// A JSON response whose body is built at runtime.
///
/// Only used off the hot path (the readiness probe, which needs to name the
/// proxy that is holding the pod down).
fn json_response_owned(status: StatusCode, body: String) -> Response<ServerBody> {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(body::buffered(Full::new(Bytes::from(body))))
        .expect("owned json response")
}

/// Escape a string for embedding in a JSON string literal.
///
/// The readiness reason interpolates config-derived text (a listen address
/// and an upstream `host:port`). Those are operator-controlled rather than
/// attacker-controlled, but a stray quote would still emit a body that no
/// probe could parse, so escape rather than trust.
fn json_escape(s: &str) -> String {
    use std::fmt::Write as _;

    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                // Writing to a String is infallible.
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

/// What the router needs to hand each tenant its own `pdo_mysql` credentials.
///
/// Cheap to hold: [`SiteWireAuth`](crate::site_wire_auth::SiteWireAuth) is an
/// `Arc` shared with the listener, so this is a pointer plus an address string.
struct PerSiteDbWire {
    /// Mints each site's password. The *same* instance the listener verifies
    /// against — sharing it, rather than deriving twice from a copied secret,
    /// is what makes "the router injects what the listener accepts" a
    /// structural property instead of a convention.
    auth: crate::site_wire_auth::SiteWireAuth,
    /// The bound MySQL address (`host:port`) tenants connect to.
    listen: String,
}

/// Build database environment variables from config for PHP injection.
///
/// When a DB backend has `inject_env = true`, produces `DB_HOST`, `DB_PORT`,
/// `DB_NAME`, `DB_USER`, `DB_PASSWORD`, `DB_CONNECTION`, and `DATABASE_URL`
/// pointing at the proxy listener. PHP frameworks auto-discover these.
fn build_db_env_vars(config: &Config) -> Vec<(String, String)> {
    // MySQL takes precedence (most common for PHP).
    if let Some(ref mysql) = config.db.mysql
        && mysql.inject_env
    {
        let listen = mysql.listen.as_deref().unwrap_or("127.0.0.1:3306");
        return db_env_from_url(listen, &mysql.url, "mysql");
    }
    if let Some(ref pg) = config.db.postgres
        && pg.inject_env
    {
        let listen = pg.listen.as_deref().unwrap_or("127.0.0.1:5432");
        return db_env_from_url(listen, &pg.url, "pgsql");
    }
    Vec::new()
}

/// Parse a database URL and proxy listen address into env var pairs.
fn db_env_from_url(listen: &str, backend_url: &str, driver: &str) -> Vec<(String, String)> {
    // Parse: scheme://user:password@host:port/dbname
    let rest = backend_url.find("://").map_or(backend_url, |i| &backend_url[i + 3..]);
    let (creds, _host_db) = rest.split_once('@').unwrap_or(("", rest));
    let (user, password) = creds.split_once(':').unwrap_or((creds, ""));
    let db_name = db_name_from_url(backend_url);
    wire_db_env_vars(listen, user, password, &db_name, driver)
}

/// Extract the database name from a backend URL (`scheme://…/dbname?params`).
///
/// Empty when the URL carries no path component.
#[must_use]
pub(crate) fn db_name_from_url(backend_url: &str) -> String {
    let rest = backend_url.find("://").map_or(backend_url, |i| &backend_url[i + 3..]);
    let host_db = rest.split_once('@').map_or(rest, |(_, hd)| hd);
    host_db.split_once('/').map_or("", |(_, db)| db).split('?').next().unwrap_or("").to_string()
}

/// Build the `DB_*` env-var pairs PHP's frameworks auto-discover, for a given
/// proxy `listen` address and explicit credentials.
///
/// Shared by the config-derived `[db.mysql]` / `[db.postgres]` injection
/// ([`db_env_from_url`]) and the shared-wire-credential injection
/// ([`crate::build_shared_db_env_vars`]), so the two cannot drift. `listen`'s
/// host is passed through verbatim (a DNS name stays a DNS name).
#[must_use]
pub(crate) fn wire_db_env_vars(
    listen: &str,
    user: &str,
    password: &str,
    db_name: &str,
    driver: &str,
) -> Vec<(String, String)> {
    let (host, port) = listen.rsplit_once(':').unwrap_or((listen, "3306"));
    vec![
        ("DB_HOST".into(), host.into()),
        ("DB_PORT".into(), port.into()),
        ("DB_NAME".into(), db_name.into()),
        ("DB_USER".into(), user.into()),
        ("DB_PASSWORD".into(), password.into()),
        ("DB_CONNECTION".into(), driver.into()),
        ("DATABASE_URL".into(), format!("{driver}://{user}:{password}@{host}:{port}/{db_name}")),
    ]
}

/// Build the HTTP response for a middleware `RESPOND` verdict.
///
/// Defaults `content-type` to `text/plain` when the module set none, and
/// degrades to a plain 500 if the module produced an invalid status code or
/// header (a native module is trusted but not infallible).
fn middleware_response(
    status: u16,
    body: Vec<u8>,
    headers: &[(String, String)],
) -> Response<ServerBody> {
    let Ok(status) = StatusCode::from_u16(status) else {
        tracing::error!(status, "middleware RESPOND returned an invalid status — returning 500");
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, "500 Internal Server Error");
    };
    let mut builder = Response::builder().status(status);
    let mut has_content_type = false;
    for (name, value) in headers {
        has_content_type |= name.eq_ignore_ascii_case("content-type");
        builder = builder.header(name.as_str(), value.as_str());
    }
    if !has_content_type {
        builder = builder.header("content-type", "text/plain");
    }
    builder.body(body::buffered(Full::new(Bytes::from(body)))).unwrap_or_else(|e| {
        tracing::error!(%e, "middleware RESPOND produced an invalid response — returning 500");
        error_response(StatusCode::INTERNAL_SERVER_ERROR, "500 Internal Server Error")
    })
}

/// Append middleware-supplied response headers (`ChainVerdict::Continue`) to
/// the response this request produced. Appends rather than replaces so
/// duplicates like `Set-Cookie` survive; entries that are not valid HTTP
/// header names/values are skipped with a warning.
fn apply_response_headers(
    mut resp: Response<ServerBody>,
    headers: &[(String, String)],
) -> Response<ServerBody> {
    for (name, value) in headers {
        if let (Ok(name), Ok(value)) = (
            hyper::header::HeaderName::from_bytes(name.as_bytes()),
            hyper::header::HeaderValue::from_str(value),
        ) {
            resp.headers_mut().append(name, value);
        } else {
            tracing::warn!(header = %name, "middleware response header is not valid HTTP — skipped");
        }
    }
    resp
}

/// Apply one middleware request-header override: replace the value
/// case-insensitively when the header exists (removing any duplicate
/// occurrences so the override wins outright), append otherwise.
fn override_header(headers: &mut Vec<(String, String)>, name: String, value: String) {
    let mut replaced = false;
    headers.retain_mut(|(n, v)| {
        if n.eq_ignore_ascii_case(&name) {
            if replaced {
                return false;
            }
            replaced = true;
            v.clone_from(&value);
        }
        true
    });
    if !replaced {
        headers.push((name, value));
    }
}

/// Build a simple error response with a text body.
///
/// Takes a `&'static str` and constructs the body with
/// [`Bytes::from_static`]; every call site passes a compile-time
/// string literal (`"400 Bad Request"`, `"403 Forbidden"`, ...), so
/// error responses do not allocate a body `Vec<u8>` per request.
fn error_response(status: StatusCode, body: &'static str) -> Response<ServerBody> {
    Response::builder()
        .status(status)
        .header("content-type", "text/plain")
        .body(body::buffered(Full::new(Bytes::from_static(body.as_bytes()))))
        .expect("static error response")
}

/// The response for a request body that could not be read in full.
///
/// Only an [`http_body_util::LengthLimitError`] — the body really exceeded
/// `max_body_size` — is a `413`. Every other read error means the request as
/// sent was malformed (invalid chunked framing such as a bad or overflowing
/// chunk size, an HTTP/3 body that disagrees with its `Content-Length`) or was
/// cut off; that is a `400` with `Connection: close` on HTTP/1.x, since the
/// connection's framing can no longer be trusted. Before this, every such
/// error was reported as `413 Payload Too Large`, and on an uncapped path the
/// request ran PHP with an empty body.
fn body_read_failure(
    err: &(dyn std::error::Error + Send + Sync + 'static),
    version: http::Version,
) -> Response<ServerBody> {
    if err.downcast_ref::<http_body_util::LengthLimitError>().is_some() {
        counter!("ephpm_http_body_overflow_total").increment(1);
        return error_response(StatusCode::PAYLOAD_TOO_LARGE, "413 Payload Too Large");
    }
    tracing::debug!(%err, "request body read failed; answering 400");
    crate::framing::bad_request(version)
}

/// Why a PHP-bound request was answered 503 without ever running PHP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShedReason {
    /// No execution slot within the shed budget (`[php] overload =
    /// "shed"`). The server is up and healthy — it is *saturated*, and saying so
    /// immediately is the point.
    Overloaded,
    /// The execution pool is draining or has no live threads. Pre-existing
    /// behaviour, unchanged; kept distinct so an overload 503 and a
    /// shutting-down 503 are not conflated in metrics or logs.
    Closed,
}

impl From<crate::fpm_pool::DispatchClosed> for ShedReason {
    fn from(_: crate::fpm_pool::DispatchClosed) -> Self {
        Self::Closed
    }
}

impl From<crate::fpm_pool::DispatchRejected> for ShedReason {
    fn from(rejected: crate::fpm_pool::DispatchRejected) -> Self {
        match rejected {
            crate::fpm_pool::DispatchRejected::Full => Self::Overloaded,
            crate::fpm_pool::DispatchRejected::Closed => Self::Closed,
        }
    }
}

/// The 503 for a request that never reached PHP.
///
/// Built and returned through the ordinary response path — the response hyper
/// is already waiting on for this request — never a bare `try_write` on the
/// socket. That distinction is the #299 lesson: a 503 written behind hyper's
/// back races the connection state machine and can be dropped, so the shed
/// would be invisible to the client it was meant to protect.
///
/// An overload shed carries `Retry-After: 1`: the condition is transient by
/// construction (a slot frees up as soon as an in-flight request finishes), and
/// a concrete value is what makes a proxy or client back off instead of
/// hot-looping the retry.
fn shed_response(reason: ShedReason, engine: &'static str) -> Response<ServerBody> {
    match reason {
        ShedReason::Overloaded => {
            counter!("ephpm_php_shed_total", "engine" => engine).increment(1);
            let mut resp = error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "503 Service Unavailable (overloaded)",
            );
            resp.headers_mut()
                .insert(hyper::header::RETRY_AFTER, hyper::header::HeaderValue::from_static("1"));
            resp
        }
        ShedReason::Closed => {
            error_response(StatusCode::SERVICE_UNAVAILABLE, "503 Service Unavailable")
        }
    }
}

/// Build a simple error response with a dynamically-owned text body.
///
/// Companion to [`error_response`] for the (few) cold paths that
/// need to embed a runtime-formatted body (fallback status codes,
/// PHP execution error messages). The hot path uses `error_response`
/// with a `&'static str` and pays no allocation.
fn error_response_owned(status: StatusCode, body: String) -> Response<ServerBody> {
    Response::builder()
        .status(status)
        .header("content-type", "text/plain")
        .body(body::buffered(Full::new(Bytes::from(body))))
        .expect("owned-body error response")
}

/// What one filesystem lookup found, as `Path::is_file` / `Path::is_dir` see
/// it (symlinks followed; any error counts as "not there").
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum FsKind {
    File,
    Dir,
    Other,
}

/// Memo of filesystem lookups for ONE `fallback` resolution.
///
/// Each distinct path is `stat`ed at most once per resolution, answering
/// `is_file` and `is_dir` exactly as the uncached `Path` methods would. It
/// lives on the stack of `resolve_fallback` and is dropped with it — it is
/// never shared between requests, so nothing about a file's existence is ever
/// served stale.
#[derive(Default)]
struct FsKindMemo {
    /// Linear: a resolution touches a handful of paths at most.
    entries: Vec<(PathBuf, FsKind)>,
    /// Lookups that reached the filesystem (test observability).
    #[cfg(test)]
    stats: usize,
}

impl FsKindMemo {
    /// What the path names, with any trailing separator ignored. `Path`
    /// equality already ignores one (`"x/" == "x"`), so entries are keyed and
    /// stat'ed on the stripped form; [`FsKindMemo::is_file`] re-applies the
    /// trailing-separator rule itself.
    fn kind(&mut self, path: &Path) -> FsKind {
        if let Some((_, kind)) = self.entries.iter().find(|(p, _)| p == path) {
            return *kind;
        }
        #[cfg(test)]
        {
            self.stats += 1;
        }
        let stripped: PathBuf = path.components().collect();
        let kind = match std::fs::metadata(&stripped) {
            Ok(m) if m.is_file() => FsKind::File,
            Ok(m) if m.is_dir() => FsKind::Dir,
            _ => FsKind::Other,
        };
        self.entries.push((stripped, kind));
        kind
    }

    /// `Path::is_file`. A path spelled with a trailing separator is never a
    /// file — `stat("x/")` on a regular file fails with `ENOTDIR` — so that
    /// answer must not come from (or poison) the shared entry for `x`.
    fn is_file(&mut self, path: &Path) -> bool {
        !has_trailing_separator(path) && self.kind(path) == FsKind::File
    }

    /// `Path::is_dir`; a trailing separator does not change the answer.
    fn is_dir(&mut self, path: &Path) -> bool {
        self.kind(path) == FsKind::Dir
    }
}

/// Whether `path` is spelled so that it can only name a directory: a trailing
/// separator (`"dir/"`) or a final `.` segment (`"dir/."`). `stat` fails with
/// `ENOTDIR` for either spelling of a regular file, but `Path` equality and
/// `components()` drop both, so the memo has to re-apply the rule itself.
fn has_trailing_separator(path: &Path) -> bool {
    let bytes = path.as_os_str().as_encoded_bytes();
    let is_sep = |b: u8| std::path::is_separator(char::from(b));
    match bytes {
        [.., last] if is_sep(*last) => true,
        [.., sep, b'.'] => is_sep(*sep),
        _ => false,
    }
}

/// Whether a worker-mode request body is streamed into the worker
/// ([`stream_request_body`]) rather than buffered up front.
///
/// Bodies at or above `threshold` (`[php.worker] stream_threshold`; `0`
/// disables streaming) stream, and so do bodies of unknown length (chunked
/// uploads), because their size cannot be bounded before reading them. The
/// length is the declared `Content-Length` or, when there is none, the body's
/// own exact size hint.
///
/// That second source is what keeps a request **without a body** off the
/// streaming path. A GET carries no `Content-Length`, but over HTTP/1.1 and
/// HTTP/2 the transport knows its body is empty (`exact == 0`). (HTTP/3's
/// request body reports no size hint, so a bodiless HTTP/3 request without
/// `Content-Length` still takes the streaming path — correct, just not
/// optimised.) Treating it as unknown-length used to spawn
/// a body-forwarding task and a channel for every bodiless request, and the
/// worker thread then blocked in `Envelope::rawBody()` until that task had run
/// on a tokio thread just to learn the body was empty: a cross-thread round
/// trip on the PHP thread's critical path for the most common request shape.
fn worker_body_should_stream(
    threshold: u64,
    content_length: Option<u64>,
    body_exact_len: Option<u64>,
) -> bool {
    threshold > 0 && content_length.or(body_exact_len).is_none_or(|len| len >= threshold)
}

/// [`stream_request_body`] outcome: the body streamed (or is still streaming)
/// normally.
const STREAM_BODY_OK: u8 = 0;
/// [`stream_request_body`] outcome: the body exceeded `max_body_size` (413).
const STREAM_BODY_OVERFLOW: u8 = 1;
/// [`stream_request_body`] outcome: the body failed to read — malformed
/// chunked framing, a reset stream (400).
const STREAM_BODY_FAILED: u8 = 2;

/// Stream a hyper request body into a [`WorkerBody::Streaming`] (Phase 3).
///
/// Spawns a task that reads the `Incoming` body frame-by-frame and forwards
/// each data frame into a bounded channel the worker drains via `body_read`.
/// The bounded channel is the backpressure point: a slow PHP reader stalls the
/// hyper read, so ePHPm never buffers more than a few chunks regardless of the
/// upload size. The task ends (closing the channel = EOF) on the last frame, a
/// read error, or when the worker drops the receiver (request done early).
fn stream_request_body<B: RequestBody>(
    req: Request<B>,
    content_length: Option<u64>,
    max_body_size: u64,
) -> (ephpm_php::worker_bridge::WorkerBody, Arc<std::sync::atomic::AtomicU8>) {
    use http_body_util::BodyExt;

    let (tx, rx) =
        tokio::sync::mpsc::channel::<Bytes>(ephpm_php::worker_bridge::BODY_CHANNEL_DEPTH);
    let mut body = req.into_body();

    // Set when the cumulative body size exceeds `max_body_size`. The
    // Content-Length pre-check can't see chunked / lying clients, so the cap
    // is enforced on the actual bytes; the router turns the flag into a 413
    // regardless of what the worker produced from the truncated body.
    let overflow = Arc::new(std::sync::atomic::AtomicU8::new(STREAM_BODY_OK));
    let overflow_task = Arc::clone(&overflow);

    tokio::spawn(async move {
        let mut total: u64 = 0;
        loop {
            match body.frame().await {
                Some(Ok(frame)) => {
                    if let Ok(data) = frame.into_data() {
                        if data.is_empty() {
                            continue;
                        }
                        total = total.saturating_add(data.len() as u64);
                        if max_body_size > 0 && total > max_body_size {
                            overflow_task
                                .store(STREAM_BODY_OVERFLOW, std::sync::atomic::Ordering::Release);
                            counter!("ephpm_http_body_overflow_total").increment(1);
                            tracing::warn!(
                                total,
                                max_body_size,
                                "request body exceeded max_body_size mid-stream — \
                                 truncating body and answering 413"
                            );
                            break;
                        }
                        // send().await suspends when the channel is full,
                        // applying backpressure without blocking a thread. Err
                        // means the worker finished/dropped the receiver.
                        if tx.send(data).await.is_err() {
                            break;
                        }
                    }
                    // Non-data frames (trailers) are ignored for the body.
                }
                Some(Err(e)) => {
                    // Recorded before `tx` drops, so the worker's EOF is
                    // ordered after it and the router answers 400 instead of
                    // passing off a truncated body as complete.
                    overflow_task.store(STREAM_BODY_FAILED, std::sync::atomic::Ordering::Release);
                    tracing::debug!(%e, "request body stream error — ending body, answering 400");
                    break;
                }
                None => break, // clean EOF
            }
        }
        // Dropping `tx` here closes the channel => worker sees EOF.
    });

    // `content_length` is advisory (declared length); 0 for chunked/unknown.
    let declared_len = usize::try_from(content_length.unwrap_or(0)).unwrap_or(usize::MAX);
    (ephpm_php::worker_bridge::WorkerBody::Streaming { rx, declared_len }, overflow)
}

/// Build a chunked, streamed HTTP response from a worker-mode streaming
/// response (Phase 3). Status + headers are known now; the body flows from the
/// channel as PHP produces it. No content-length (the length is unknown up
/// front) — hyper uses chunked transfer encoding.
///
/// Compression: gated by `[server.response] compression_streaming`. With the
/// default `Off` (or a client without `Accept-Encoding: br`, or a body PHP
/// already encoded) the body channel is passed to hyper untouched — the exact
/// pre-knob code path, no wrapper allocated. Otherwise the channel is wrapped
/// in a flush-per-chunk brotli encoder task ([`crate::stream_compress`]) and
/// `Content-Encoding: br` + `Vary: Accept-Encoding` are added.
///
/// `aborted` travels with the body all the way to hyper: if the worker dies
/// before finishing, the body ends in an error rather than a clean EOF, so the
/// client cannot read the truncation as a successful `200`. It is threaded past
/// the brotli wrapper unchanged — the wrapper's own channel closes only after
/// the worker's does, so the flag is already set by the time the outer stream
/// observes the end.
fn build_streamed_worker_response(
    status: u16,
    headers: Vec<(String, String)>,
    body_rx: tokio::sync::mpsc::Receiver<Bytes>,
    aborted: ephpm_php::worker_bridge::StreamAbortFlag,
    accepts_br: bool,
    compression: CompressionSettings,
) -> Response<ServerBody> {
    let compress = streamed_response_wants_brotli(&headers, accepts_br, compression.streaming);

    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::OK);
    let mut resp = Response::builder().status(status);
    for (name, value) in &headers {
        // Skip content-length: the streamed length is not known in advance, and
        // a stale/incorrect one would corrupt framing.
        if name.eq_ignore_ascii_case("content-length") {
            continue;
        }
        resp = resp.header(name.as_str(), value.as_str());
    }

    let body = if compress {
        resp = resp.header("content-encoding", "br").header("vary", "Accept-Encoding");
        body::channel_body(crate::stream_compress::brotli_stream_body(body_rx), aborted)
    } else {
        body::channel_body(body_rx, aborted)
    };
    resp.body(body).unwrap_or_else(|_| {
        error_response(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error")
    })
}

/// Decide whether a streamed worker response gets the brotli wrapper.
///
/// Requires all of:
/// - mode != `Off`;
/// - the client advertised brotli support (`accepts_br` — which already
///   folds in the master `[server.response] compression` switch);
/// - PHP did not set its own `Content-Encoding` (never double-encode);
/// - for `Sse` mode, a `text/event-stream` Content-Type.
fn streamed_response_wants_brotli(
    headers: &[(String, String)],
    accepts_br: bool,
    mode: StreamingCompression,
) -> bool {
    if mode == StreamingCompression::Off || !accepts_br {
        return false;
    }
    if headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("content-encoding")) {
        return false;
    }
    match mode {
        StreamingCompression::Off => false,
        StreamingCompression::All => true,
        StreamingCompression::Sse => headers.iter().any(|(k, v)| {
            k.eq_ignore_ascii_case("content-type")
                && v.trim_start().to_ascii_lowercase().starts_with("text/event-stream")
        }),
    }
}

fn build_php_response(
    result: Result<ephpm_php::response::PhpResponse, ephpm_php::PhpError>,
    accepts_gzip: bool,
    accepts_br: bool,
    compression: CompressionSettings,
) -> Response<ServerBody> {
    match result {
        Ok(php_response) => {
            let status = StatusCode::from_u16(php_response.status).unwrap_or(StatusCode::OK);
            let ct = php_response
                .headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
                .map_or("", |(_, v)| v.as_str());

            let original_len = php_response.body.len();
            #[allow(clippy::cast_precision_loss)]
            {
                histogram!("ephpm_http_response_body_bytes", "handler" => "php")
                    .record(original_len as f64);
                histogram!("ephpm_php_output_bytes").record(original_len as f64);
            }

            // Try Brotli first (better ratio), then fall back to gzip.
            let (body_bytes, encoding) = if accepts_br {
                brotli_compress(&php_response.body, ct, compression)
                    .map_or_else(|| (php_response.body, None), |c| (c, Some("br")))
            } else if accepts_gzip {
                gzip_compress(&php_response.body, ct, compression)
                    .map_or_else(|| (php_response.body, None), |c| (c, Some("gzip")))
            } else {
                (php_response.body, None)
            };

            if encoding.is_some() && original_len > 0 {
                #[allow(clippy::cast_precision_loss)]
                histogram!("ephpm_http_compression_ratio")
                    .record(body_bytes.len() as f64 / original_len as f64);
            }

            let mut resp = Response::builder().status(status);
            for (name, value) in &php_response.headers {
                resp = resp.header(name.as_str(), value.as_str());
            }
            if let Some(enc) = encoding {
                resp = resp.header("content-encoding", enc).header("vary", "Accept-Encoding");
            }
            resp = resp.header("content-length", body_bytes.len());

            resp.body(body::buffered(Full::new(Bytes::from(body_bytes)))).unwrap_or_else(|_| {
                error_response(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error")
            })
        }
        Err(err) => {
            tracing::error!(%err, "PHP execution failed");
            error_response_owned(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("PHP execution error: {err}"),
            )
        }
    }
}

/// Build the per-vhost `open_basedir` value: the site's document root plus
/// that vhost's **private** state root (`state_root`).
///
/// Historically the second entry was the shared `std::env::temp_dir()`, which
/// put the *same* `/tmp` inside every tenant's `open_basedir` — so one tenant
/// could read and overwrite another tenant's temp files and PHP session files
/// (issue #276, pentest finding C3: cross-tenant temp read/write and session
/// hijack). Each vhost now gets its own [`vhost_state_root`] instead, so a
/// tenant's basedir never overlaps another tenant's temp/session storage.
///
/// PHP splits `open_basedir` on the platform's `PATH_SEPARATOR` — `:` on
/// Unix, `;` on Windows. Hardcoding `:` produced a single bogus Windows
/// entry (`C:\sites\blog:/tmp`) that matches no path, so every file access
/// under a vhost was denied. Deriving the separator from the platform keeps
/// the value valid on both.
///
/// `ServerConfig::effective_open_basedir` defaults to `true` whenever
/// `sites_dir` is set, so this value is what a default vhost deployment runs
/// with.
fn vhost_open_basedir_value(document_root: &Path, state_root: &Path) -> String {
    let separator = if cfg!(windows) { ';' } else { ':' };
    format!("{}{separator}{}", document_root.display(), state_root.display())
}

/// A virtual host's filesystem sandbox profile, resolved for an out-of-request
/// caller such as `ephpm exec --site <key>`.
///
/// This is the **same** derivation a request goes through
/// ([`Router::resolve_site`] → [`Router::site_roots`] →
/// [`vhost_state_root`]), exposed as a one-shot so a CLI can reconstruct a
/// tenant's on-disk boundary without standing up a full [`Router`] or, worse,
/// re-deriving it from a `Host` header (the exact divergence issues #290/#291
/// exist to prevent). The `key` passed in is treated as an already-canonical
/// site key (the vhost directory name), normalized and allowlist-checked here
/// the same way `resolve_site` treats a stripped host.
pub struct SandboxSite {
    /// The canonical, normalized, allowlist-clean site key.
    pub key: String,
    /// The site **container** — the vhost directory. This is the
    /// `open_basedir` boundary and the input to [`vhost_state_root`], exactly
    /// as on the request path (never the `public/` web root).
    pub container: PathBuf,
    /// The web root — the container, or its override-declared `public/`-style
    /// subdirectory. Where an exec'd command should `chdir` and what
    /// `DOCUMENT_ROOT` would be. Equal to `container` when no override applies.
    pub document_root: PathBuf,
    /// This tenant's private temp/session root under `ephpm-vhosts/`.
    pub state_root: PathBuf,
    /// The `open_basedir`-shaped path list (`container:state_root`) — the two
    /// filesystem locations a sandbox should grant read/write, and the string
    /// a `--no-sandbox` PHP path would still set as the PHP directive.
    pub open_basedir: String,
}

/// Resolve `--site <key>` to its filesystem sandbox profile against a loaded
/// [`Config`], reusing the request-path derivation verbatim.
///
/// Fails closed the same way a request does: an invalid key, a config without
/// `[server] sites_dir` (single-site mode has no tenant to name), or a key with
/// no matching directory under `sites_dir` all error rather than falling back
/// to a wider default document root.
///
/// # Errors
///
/// Returns an error if `key` is not a valid site key, if `[server] sites_dir`
/// is unset, or if `sites_dir/<key>` is not an existing directory.
pub fn resolve_sandbox_site(config: &Config, key: &str) -> anyhow::Result<SandboxSite> {
    let clean = normalize_host_key(key);
    if !is_valid_site_key(&clean) {
        anyhow::bail!("invalid site key {key:?} (must be a bare vhost name, no slashes or dots)");
    }

    let sites_dir = config.server.sites_dir.as_deref().ok_or_else(|| {
        anyhow::anyhow!(
            "[server] sites_dir is not configured — `--site` requires \
             multi-tenant (vhost) mode; there is no per-site sandbox to enter in \
             single-site mode"
        )
    })?;

    let container = sites_dir.join(&clean);
    if !container.is_dir() {
        anyhow::bail!("no virtual host {clean:?}: {} is not a directory", container.display());
    }

    // Reuse the override-aware web-root resolution the router uses. Without a
    // configured overrides dir the roots are flat (document_root == container).
    let roots = match config.server.effective_site_overrides_dir() {
        Some(overrides_dir) => {
            let prepend = if config.php.is_worker_mode() {
                crate::site_overrides::PrependSupport::NoWorkerMode
            } else {
                crate::site_overrides::PrependSupport::Yes
            };
            resolve_site_roots(
                container.clone(),
                overrides_dir,
                &clean,
                prepend,
                config.server.effective_site_secrets_dir(),
            )
        }
        None => SiteRoots::flat(container.clone()),
    };

    // The state root and open_basedir key on the CONTAINER, not the web root —
    // matching `Router::handle` (which passes `site_container` to
    // `ensure_vhost_private_dirs` and `vhost_open_basedir_value`) so a site that
    // gains or loses a `public/` never re-homes its sessions/temp.
    let state_root = vhost_state_root(&roots.container);
    let open_basedir = vhost_open_basedir_value(&roots.container, &state_root);

    Ok(SandboxSite {
        key: clean,
        container: roots.container,
        document_root: roots.document_root,
        state_root,
        open_basedir,
    })
}

/// Create (idempotently, `0700` on Unix) a vhost's private `tmp/` and
/// `sessions/` directories under its state root and return their paths —
/// the Router-free core of [`Router::ensure_vhost_private_dirs`].
///
/// The request path caches which state roots it has already ensured; an
/// out-of-request caller (`ephpm php --site`) has no such cache and calls this
/// directly. Creation failures are logged and swallowed exactly as on the
/// request path: the paths are returned regardless so the caller still narrows
/// `open_basedir` away from the shared system temp.
fn ensure_vhost_private_dirs_at(container: &Path) -> VhostPrivateDirs {
    let state_root = vhost_state_root(container);
    let temp = state_root.join("tmp");
    let sessions = state_root.join("sessions");
    for dir in [&temp, &sessions] {
        if let Err(e) = create_private_dir(dir) {
            tracing::warn!(
                path = %dir.display(),
                error = %e,
                "failed to create per-vhost private directory; \
                 this tenant's temp/session writes may fail"
            );
        }
    }
    write_vhost_marker(&state_root, container);
    VhostPrivateDirs { state_root, temp, sessions }
}

/// The PHP filesystem-sandbox INI directives an out-of-request `--site` caller
/// must apply to reproduce the request path's per-tenant isolation.
///
/// These mirror exactly the four `set_request_ini` calls `Router::handle`
/// makes for a vhost request — `open_basedir`, `sys_temp_dir`, `upload_tmp_dir`
/// and `session.save_path`. An `ephpm php --site` one-shot has no per-request
/// hook, so it passes them as `-d` defines instead; the values are
/// byte-identical because both go through [`resolve_sandbox_site`] /
/// [`ensure_vhost_private_dirs_at`].
pub struct SandboxIniDefines {
    /// `open_basedir` — the `container:state_root` filesystem boundary.
    pub open_basedir: String,
    /// `sys_temp_dir` — this tenant's private temp directory.
    pub sys_temp_dir: String,
    /// `upload_tmp_dir` — the same private temp directory.
    pub upload_tmp_dir: String,
    /// `session.save_path` — this tenant's private session directory.
    pub session_save_path: String,
}

/// Resolve the filesystem-sandbox INI directives for `--site <key>`, creating
/// the tenant's private temp/session directories the same way a request does.
///
/// This is the filesystem half of the `--site` sandbox; the caller composes
/// `disable_functions` separately (it owns the operator/hardening config).
///
/// # Errors
///
/// Propagates [`resolve_sandbox_site`]'s fail-closed errors: an invalid key, a
/// single-site config (no tenant to sandbox), or a key with no matching vhost
/// directory.
pub fn site_sandbox_ini_defines(config: &Config, key: &str) -> anyhow::Result<SandboxIniDefines> {
    let site = resolve_sandbox_site(config, key)?;
    let dirs = ensure_vhost_private_dirs_at(&site.container);
    let temp = dirs.temp.to_string_lossy().into_owned();
    Ok(SandboxIniDefines {
        open_basedir: site.open_basedir,
        sys_temp_dir: temp.clone(),
        upload_tmp_dir: temp,
        session_save_path: dirs.sessions.to_string_lossy().into_owned(),
    })
}

/// Per-vhost private state root — the parent directory that holds this
/// tenant's `tmp/` and `sessions/` subdirectories.
///
/// Derived from the already-resolved, traversal-safe `document_root` (issue
/// #280 hardened `resolve_site` so the root can never point outside
/// `sites_dir`), NOT from the raw `Host` header — so it inherits that
/// safety and needs no separate sanitization. The name combines a readable
/// label (the document root's final component) with a deterministic 64-bit
/// digest of the full canonical-ish path, so:
///   * two sites that happen to share a leaf directory name never collide, and
///   * the same site maps to the same directory across restarts, so its
///     sessions and temp files persist (the digest uses fixed hasher keys).
///
/// The base lives under the system temp dir (honouring `TMPDIR`) — the same
/// writable location the shared temp used to point at — but namespaced under
/// `ephpm-vhosts/` and split per site, so no two tenants share a parent that
/// would appear in each other's `open_basedir`.
fn vhost_state_root(document_root: &Path) -> PathBuf {
    use std::hash::{Hash, Hasher};

    // DefaultHasher uses fixed keys, so the digest is stable across processes
    // and restarts (unlike a randomly-seeded HashMap hasher). This is a
    // uniqueness/dedup key, not a security primitive, so SipHash's collision
    // resistance is more than sufficient.
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    document_root.hash(&mut hasher);
    let digest = hasher.finish();

    let label = document_root
        .file_name()
        .and_then(|s| s.to_str())
        .map_or_else(|| "site".to_string(), sanitize_path_label);

    std::env::temp_dir().join("ephpm-vhosts").join(format!("{label}-{digest:016x}"))
}

/// Reduce a directory-name label to a conservative `[A-Za-z0-9._-]` set so it
/// is always a single, benign path component. The digest suffix in
/// [`vhost_state_root`] guarantees uniqueness, so this only needs to keep the
/// human-readable prefix from introducing separators or other surprises.
fn sanitize_path_label(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '_' })
        .take(64)
        .collect();
    if cleaned.is_empty() { "site".to_string() } else { cleaned }
}

/// Create `dir` (and any missing parents), then, on Unix, tighten it to
/// `0700` so a tenant's temp/session files are not readable by other OS
/// users. On Windows the default ACLs are left in place (there is no cheap
/// portable equivalent, and the tenant boundary is `open_basedir`, not OS
/// permissions).
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// File inside a vhost state root recording the site container it belongs to,
/// so a later start can tell that the site has been deleted.
const VHOST_MARKER: &str = ".ephpm-site";

/// Record `container` in `state_root` (best effort; a missing marker only means
/// the directory is never reaped).
fn write_vhost_marker(state_root: &Path, container: &Path) {
    let marker = state_root.join(VHOST_MARKER);
    if marker.exists() {
        return;
    }
    if let Err(e) = std::fs::write(&marker, container.to_string_lossy().as_bytes()) {
        tracing::debug!(path = %marker.display(), error = %e, "could not write vhost marker");
    }
}

/// Default grace period before an orphaned vhost state root is reaped.
pub const VHOST_REAP_MIN_AGE: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

/// Remove per-vhost state roots whose site no longer exists.
///
/// The state root (`<tmpdir>/ephpm-vhosts/<label>-<digest>`) is deliberately
/// stable across restarts so a live site keeps its sessions, so it is NOT
/// removed on shutdown. What accumulates is the roots of sites that were
/// deleted (or were one-off, e.g. in a stress run). Each root carries a marker
/// naming its site container; a root is reaped when that container is gone, the
/// marker is older than `min_age`, and `sites_dir` itself is present (so an
/// unmounted sites volume never wipes live sessions). Roots without a marker
/// are left alone. Returns the number of roots removed.
#[must_use]
pub fn reap_orphaned_vhost_state(
    base: &Path,
    sites_dir: &Path,
    min_age: std::time::Duration,
) -> usize {
    if !sites_dir.is_dir() {
        return 0;
    }
    let Ok(entries) = std::fs::read_dir(base) else { return 0 };
    let mut removed = 0;
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        if !ft.is_dir() {
            continue;
        }
        let root = entry.path();
        let marker = root.join(VHOST_MARKER);
        let Ok(container) = std::fs::read_to_string(&marker) else { continue };
        if Path::new(container.trim()).exists() {
            continue;
        }
        let old_enough = std::fs::metadata(&marker)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age >= min_age);
        if old_enough && std::fs::remove_dir_all(&root).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// The three per-vhost private paths injected into a request's PHP sandbox.
#[derive(Clone, Debug)]
struct VhostPrivateDirs {
    /// Parent of `temp`/`sessions`; the entry added to `open_basedir`.
    state_root: PathBuf,
    /// `sys_temp_dir` / `upload_tmp_dir` target for this vhost.
    temp: PathBuf,
    /// `session.save_path` target for this vhost (files handler).
    sessions: PathBuf,
}

/// Check if a filesystem path is a PHP file.
fn is_php_file(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("php"))
}

/// Expand `$uri` and `$query_string` variables in a `fallback` entry.
///
/// Borrows when the entry has no `$` placeholders — the common case for
/// literal fallback entries, probed on every request.
fn expand_variables<'a>(
    entry: &'a str,
    uri_path: &str,
    query_string: &str,
) -> std::borrow::Cow<'a, str> {
    if !entry.contains('$') {
        return std::borrow::Cow::Borrowed(entry);
    }
    std::borrow::Cow::Owned(entry.replace("$uri", uri_path).replace("$query_string", query_string))
}

/// Split an expanded path into the path component and optional query string.
fn split_path_query(expanded: &str) -> (&str, &str) {
    expanded.split_once('?').unwrap_or((expanded, ""))
}

/// Check if the request's Accept-Encoding header contains the given encoding.
fn accepts_encoding<B>(req: &Request<B>, encoding: &str) -> bool {
    req.headers()
        .get("accept-encoding")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains(encoding))
}

/// Content types eligible for gzip compression.
fn is_compressible(content_type: &str) -> bool {
    content_type.starts_with("text/")
        || content_type.contains("javascript")
        || content_type.contains("json")
        || content_type.contains("xml")
        || content_type.contains("svg")
}

/// Try to gzip-compress a body. Returns `None` if not worth compressing.
#[must_use]
pub fn gzip_compress(
    data: &[u8],
    content_type: &str,
    settings: CompressionSettings,
) -> Option<Vec<u8>> {
    if data.len() < settings.min_size || !is_compressible(content_type) {
        return None;
    }
    let level = Compression::new(settings.level);
    let mut encoder = GzEncoder::new(Vec::new(), level);
    encoder.write_all(data).ok()?;
    let compressed = encoder.finish().ok()?;
    if compressed.len() < data.len() { Some(compressed) } else { None }
}

/// Try to Brotli-compress a body. Returns `None` if not worth compressing.
///
/// Brotli typically achieves 15-25% better compression than gzip on text
/// content, making it the preferred choice when the client supports it.
#[must_use]
pub fn brotli_compress(
    data: &[u8],
    content_type: &str,
    settings: CompressionSettings,
) -> Option<Vec<u8>> {
    if data.len() < settings.min_size || !is_compressible(content_type) {
        return None;
    }
    // Map gzip level (1-9) to Brotli quality (0-11). Brotli 4-6 is a
    // good balance of speed and ratio for on-the-fly compression.
    let quality = settings.level.min(9);
    let mut compressed = Vec::new();
    {
        let mut encoder = brotli::CompressorWriter::new(
            &mut compressed,
            4096, // buffer size
            quality,
            22, // lgwin (default window size)
        );
        encoder.write_all(data).ok()?;
        // CompressorWriter flushes on drop, but we need to handle errors.
        // Drop triggers the final flush.
    }
    if compressed.len() < data.len() { Some(compressed) } else { None }
}

/// Build the KV store key for caching a PHP response's `ETag`.
///
/// Format: `{prefix}{site}:{method}:{path}`, with `?{query}` appended when a
/// query string is present.
///
/// # Why the site key is in there (issue #366)
///
/// The cache lives in the process-wide [`Store`], so on a multi-tenant node
/// every vhost shares one keyspace. Without a site component
/// `tenant-a.example/index.php` and `tenant-b.example/index.php` normalize to
/// the *same* key, and one tenant's content hash decides whether the other
/// tenant gets a `304 Not Modified` — a cross-tenant boundary crossing, not
/// merely a stale cache. The site key is the same canonical value
/// [`Router::resolve_site`] produced for this request (never re-derived from
/// the `Host` header), so it names the same tenant as the database file, the
/// KV keyspace and the OPcache vhost. Same model as
/// [`opcache_vhost_key`]: global store, tenant baked into the key.
///
/// `site_key` is `None` for a host that matched no known vhost, which renders
/// as the **empty** site component (`etag::GET:/x`). Empty is deliberately not
/// a spellable site key — [`is_valid_site_key`] rejects it outright — so the
/// unmatched-host bucket can never be reached by naming a site, and no named
/// site can land in it. (`_default`, the sentinel OPcache uses, would be
/// collidable here: it is a legal `sites_dir` directory name.)
fn php_etag_cache_key(
    prefix: &str,
    site_key: Option<&str>,
    method: &str,
    path: &str,
    query: &str,
) -> String {
    let site = site_key.unwrap_or("");
    if query.is_empty() {
        format!("{prefix}{site}:{method}:{path}")
    } else {
        format!("{prefix}{site}:{method}:{path}?{query}")
    }
}

/// Check if a stored `ETag` value matches the client's `If-None-Match` header.
///
/// The same RFC 9110 rule the static-file path applies — see
/// [`static_files::if_none_match_matches`].
fn etag_matches_value(etag: &str, if_none_match: &str) -> bool {
    static_files::if_none_match_matches(etag, if_none_match)
}

/// The `ETag` of a PHP response the PHP ETag cache may store, if any: a
/// `200` with an `ETag`, no `Set-Cookie`, and no `Cache-Control: no-store` /
/// `private`. See `Router::php_etag_cache_update`.
fn php_etag_storable(resp: &Response<ServerBody>) -> Option<&str> {
    if resp.status() != StatusCode::OK {
        return None;
    }
    let headers = resp.headers();
    if headers.contains_key(hyper::header::SET_COOKIE) {
        return None;
    }
    let forbids_storing = headers.get_all(hyper::header::CACHE_CONTROL).iter().any(|value| {
        value.to_str().map_or(true, |v| {
            v.split(',').any(|directive| {
                let name = directive.split('=').next().unwrap_or("").trim();
                name.eq_ignore_ascii_case("no-store") || name.eq_ignore_ascii_case("private")
            })
        })
    });
    if forbids_storing {
        return None;
    }
    headers.get(hyper::header::ETAG)?.to_str().ok().filter(|tag| !tag.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use ephpm_config::{ClusterConfig, Config, DbConfig, KvConfig, PhpConfig, ServerConfig};
    use ephpm_kv::store::StoreConfig;
    use http_body_util::Empty;

    use super::*;

    fn test_store() -> Arc<Store> {
        Store::new(StoreConfig::default())
    }

    /// PHP config for routing-logic tests. Pins a small, deterministic pool
    /// size (`concurrency = 2`) so each test router spins two dedicated pool
    /// threads rather than a host-derived count. `test_router` runs the stub
    /// `PhpRuntime::init()` first so those threads register instead of
    /// looping through boot-failure backoff.
    fn test_php_config() -> PhpConfig {
        // Stub-mode init is idempotent and cheap; without it, the pool threads
        // every test router now spawns fail TSRM registration and respawn on a
        // backoff loop. Doing it here covers every helper that builds a
        // router from this config.
        ephpm_php::PhpRuntime::init().expect("stub runtime init");
        PhpConfig { concurrency: 2, ..PhpConfig::default() }
    }

    fn test_router(dir: &Path) -> Router {
        let config = Config {
            server: ServerConfig {
                listen: "0.0.0.0:8080".to_string(),
                document_root: dir.to_path_buf(),
                index_files: vec!["index.php".to_string(), "index.html".to_string()],
                fallback: vec![
                    "$uri".to_string(),
                    "$uri/".to_string(),
                    "/index.php?$query_string".to_string(),
                ],
                ..ServerConfig::default()
            },
            php: test_php_config(),
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };
        Router::new(&config, test_store(), None, None, None, None, None)
    }

    /// The `/_ephpm/health` body carries the AF_UNIX tenant-fence state (audit
    /// finding F2) so a fleet can machine-assert the on-by-default fence took.
    /// A test router attaches no real fence, so `unix_fence_active` is false;
    /// the policy string mirrors `[server.tenant_network] unix_socket_policy`
    /// (default `auto`). The attached-vs-degraded gauge value itself needs real
    /// kernel capabilities (CAP_BPF/CAP_NET_ADMIN, BTF, Linux >= 6.7) and is
    /// covered only by the `#[ignore]`d fence tests CI cannot run.
    #[test]
    fn health_json_reports_unix_fence_state() {
        let dir = tempfile::tempdir().unwrap();
        let router = test_router(dir.path());
        assert!(!router.unix_fence_active());
        let doc: serde_json::Value =
            serde_json::from_str(&router.health_json()).expect("health serves JSON");
        assert_eq!(doc["status"], "ok");
        assert_eq!(doc["unix_fence_active"], serde_json::Value::Bool(false));
        assert_eq!(doc["unix_fence_policy"], "auto");
    }

    /// A browser over TLS negotiates HTTP/2, which carries the host in the
    /// `:authority` pseudo-header (surfaced as the request-URI authority), not a
    /// `Host` header. `extract_server_name` must read it, or every HTTPS request
    /// resolves to `localhost` — the default document root — and multi-tenant
    /// vhosts 404 while HTTP/1.1 works. Regression guard for that.
    #[test]
    fn extract_server_name_prefers_host_then_authority() {
        // HTTP/1.1: `Host` header, port stripped.
        let req = Request::builder()
            .method("GET")
            .uri("/x")
            .header("host", "demo.preview.ephpm.dev:443")
            .body(Empty::<Bytes>::new())
            .unwrap();
        assert_eq!(extract_server_name(&req), "demo.preview.ephpm.dev");

        // HTTP/2: no `Host` header; host is in the URI `:authority`.
        let req = Request::builder()
            .method("GET")
            .uri("https://demo.preview.ephpm.dev/x")
            .body(Empty::<Bytes>::new())
            .unwrap();
        assert!(req.headers().get("host").is_none());
        assert_eq!(extract_server_name(&req), "demo.preview.ephpm.dev");

        // `:authority` with an explicit port is stripped by `Authority::host()`.
        let req = Request::builder()
            .method("GET")
            .uri("https://demo.preview.ephpm.dev:8443/x")
            .body(Empty::<Bytes>::new())
            .unwrap();
        assert_eq!(extract_server_name(&req), "demo.preview.ephpm.dev");

        // Neither present → `localhost` fallback (unchanged behaviour).
        let req = Request::builder().method("GET").uri("/x").body(Empty::<Bytes>::new()).unwrap();
        assert_eq!(extract_server_name(&req), "localhost");
    }

    /// `ensure_host_header` must copy the HTTP/2 `:authority` into a real `Host`
    /// header, because PHP's `HTTP_HOST` `$_SERVER` var is built from the `Host`
    /// header. Without it an HTTP/2 request reaches the right document root but
    /// PHP sees an empty `HTTP_HOST` — WordPress then computes `localhost` URLs
    /// and 404s. Regression guard for the `$_SERVER['HTTP_HOST']` half of the
    /// HTTP/2 vhost fix.
    #[test]
    fn ensure_host_header_synthesizes_from_authority() {
        // HTTP/2: no `Host` header; authority present → header synthesized.
        let mut req = Request::builder()
            .method("GET")
            .uri("https://demo.preview.ephpm.dev/x")
            .body(Empty::<Bytes>::new())
            .unwrap();
        assert!(req.headers().get("host").is_none());
        ensure_host_header(&mut req);
        assert_eq!(
            req.headers().get("host").and_then(|v| v.to_str().ok()),
            Some("demo.preview.ephpm.dev")
        );

        // `:authority` with an explicit port is preserved verbatim (a real
        // `Host` header keeps the port too).
        let mut req = Request::builder()
            .method("GET")
            .uri("https://demo.preview.ephpm.dev:8443/x")
            .body(Empty::<Bytes>::new())
            .unwrap();
        ensure_host_header(&mut req);
        assert_eq!(
            req.headers().get("host").and_then(|v| v.to_str().ok()),
            Some("demo.preview.ephpm.dev:8443")
        );

        // HTTP/1.1: an existing `Host` header is left untouched (idempotent).
        let mut req = Request::builder()
            .method("GET")
            .uri("/x")
            .header("host", "explicit.example.com")
            .body(Empty::<Bytes>::new())
            .unwrap();
        ensure_host_header(&mut req);
        assert_eq!(
            req.headers().get("host").and_then(|v| v.to_str().ok()),
            Some("explicit.example.com")
        );

        // Neither present → nothing to synthesize; no `Host` header added.
        let mut req =
            Request::builder().method("GET").uri("/x").body(Empty::<Bytes>::new()).unwrap();
        ensure_host_header(&mut req);
        assert!(req.headers().get("host").is_none());
    }

    /// `REQUEST_URI` must be origin-form for every protocol. Over HTTP/2 the
    /// request URI is absolute (`https://host/path?q`); emitted verbatim it
    /// makes WordPress build canonical redirects to a mangled URL. Regression
    /// guard for the `REQUEST_URI` third of the HTTP/2 vhost fix.
    #[test]
    fn request_uri_origin_form_strips_scheme_and_authority() {
        // HTTP/2 absolute form → path + query only.
        let req = Request::builder()
            .method("GET")
            .uri("https://demo.preview.ephpm.dev/wp-admin/?foo=bar")
            .body(Empty::<Bytes>::new())
            .unwrap();
        assert_eq!(request_uri_origin_form(&req), "/wp-admin/?foo=bar");

        // HTTP/2 absolute form, root path.
        let req = Request::builder()
            .method("GET")
            .uri("https://demo.preview.ephpm.dev/")
            .body(Empty::<Bytes>::new())
            .unwrap();
        assert_eq!(request_uri_origin_form(&req), "/");

        // HTTP/1.1 origin form is already correct and unchanged.
        let req = Request::builder()
            .method("GET")
            .uri("/wp-admin/?foo=bar")
            .body(Empty::<Bytes>::new())
            .unwrap();
        assert_eq!(request_uri_origin_form(&req), "/wp-admin/?foo=bar");
    }

    // ── Middleware response phase + static-path request phase (#395) ──────

    fn chain_with(mounts: Vec<MiddlewareMount>) -> Arc<crate::middleware::MiddlewareChain> {
        Arc::new(crate::middleware::MiddlewareChain::load(&mounts).expect("chain loads"))
    }

    /// The response phase MUST run on the **static-file** path, not just PHP —
    /// that is half of #395's value. A header-injection module mounted on a
    /// static site stamps its header onto a served `.html` file.
    ///
    /// The module is the compiled-in `header-transform` **builtin**, not the
    /// `mw_response_header` cdylib example this test used to `dlopen`. Nothing
    /// in a test build puts that example on disk — `cargo test` and `cargo
    /// nextest` do not emit example artifacts (which is why CI runs an explicit
    /// `cargo build --workspace --lib --examples` first, see `ci.yml`) — so the
    /// artifact assertion turned a bare `cargo test` on a clean checkout into a
    /// hard failure on every platform (issue #435, reported from Windows). What
    /// this test is *about* is the router calling the response phase on the
    /// static path; which lane the module was loaded through is irrelevant
    /// here, and the dlopen lane keeps its own coverage in
    /// `tests/middleware_dlopen.rs` and `tests/middleware_response_phase.rs`.
    #[tokio::test]
    async fn response_phase_runs_on_static_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("page.html"), b"<h1>hi</h1>").unwrap();
        let mount = MiddlewareMount {
            library: "header-transform".to_string(),
            match_pattern: None,
            order: 10,
            config: Some(serde_json::json!({
                "response": { "set": { "X-Resp-Phase": "static" } }
            })),
        };
        let router = test_router(dir.path()).with_middleware_chain(Some(chain_with(vec![mount])));
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();

        let req =
            Request::builder().method("GET").uri("/page.html").body(Empty::<Bytes>::new()).unwrap();
        let resp = router.handle(req, addr, false).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get("x-resp-phase").and_then(|v| v.to_str().ok()),
            Some("static"),
            "the response phase must run on the static-file path (#395 transform half)"
        );
    }

    /// The **request** phase (fail-closed) MUST run on the static path too, so
    /// an auth module can deny a static asset *before the file is read* — the
    /// security half of #395. A gated file is answered 401 and its bytes never
    /// reach the client; an ungated sibling is served normally.
    #[tokio::test]
    async fn request_phase_gates_static_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("secret.txt"), b"TOPSECRET").unwrap();
        std::fs::write(dir.path().join("public.txt"), b"public").unwrap();
        // jwt (builtin) scoped to the secret asset; no response phase.
        let jwt = MiddlewareMount {
            library: "jwt".to_string(),
            match_pattern: Some("/secret.txt".to_string()),
            order: 10,
            config: Some(serde_json::json!({ "secret": "s3cret" })),
        };
        let router = test_router(dir.path()).with_middleware_chain(Some(chain_with(vec![jwt])));
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();

        // Gated asset, no bearer token -> denied; the file is never served.
        let req = Request::builder()
            .method("GET")
            .uri("/secret.txt")
            .body(Empty::<Bytes>::new())
            .unwrap();
        let resp = router.handle(req, addr, false).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        assert_ne!(&body[..], b"TOPSECRET", "the gated file's bytes must never leave disk");

        // Ungated sibling: served normally (glob does not match it).
        let req = Request::builder()
            .method("GET")
            .uri("/public.txt")
            .body(Empty::<Bytes>::new())
            .unwrap();
        let resp = router.handle(req, addr, false).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&body[..], b"public");
    }

    // ── Ingest header hygiene (Finding 3) ────────────────────────────────

    /// A JWT middleware mount scoped to `/api/*` with an explicit claims
    /// header. On a non-API path this module never runs, so the strip at
    /// ingest is the only thing standing between a forged claims header and
    /// PHP's `$_SERVER`.
    fn jwt_mount(claims_header: &str) -> MiddlewareMount {
        MiddlewareMount {
            library: "jwt".to_string(),
            match_pattern: Some("/api/*".to_string()),
            order: 10,
            config: Some(serde_json::json!({
                "secret": "s3cret",
                "claims_header": claims_header,
            })),
        }
    }

    #[test]
    fn ingest_strip_list_always_contains_proxy() {
        let strip = build_ingest_strip_headers(&[]);
        assert!(
            strip.iter().any(|h| h == "proxy"),
            "Proxy (httpoxy) must always be stripped even with no middleware: {strip:?}"
        );
    }

    // ── Alt-Svc (HTTP/3 discovery) ───────────────────────────────────

    /// Browsers only try HTTP/3 after seeing `Alt-Svc` on a TCP response, so
    /// this asserts it lands on the ordinary HTTP/1.1+2 path — not just on
    /// HTTP/3 responses, where it would be useless for discovery.
    #[tokio::test]
    async fn alt_svc_is_emitted_on_tls_responses() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), b"x").unwrap();
        let router = test_router(dir.path()).with_alt_svc(443, 86400);
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();

        let req =
            Request::builder().method("GET").uri("/a.txt").body(Empty::<Bytes>::new()).unwrap();
        let resp = router.handle(req, addr, true).await.unwrap();

        assert_eq!(
            resp.headers().get(hyper::header::ALT_SVC).and_then(|v| v.to_str().ok()),
            Some("h3=\":443\"; ma=86400")
        );
    }

    /// An `http://` origin cannot upgrade to HTTP/3 (QUIC mandates TLS), so
    /// advertising there would only cost bytes.
    #[tokio::test]
    async fn alt_svc_is_absent_on_plaintext_responses() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), b"x").unwrap();
        let router = test_router(dir.path()).with_alt_svc(443, 86400);
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();

        let req =
            Request::builder().method("GET").uri("/a.txt").body(Empty::<Bytes>::new()).unwrap();
        let resp = router.handle(req, addr, false).await.unwrap();

        assert!(resp.headers().get(hyper::header::ALT_SVC).is_none());
    }

    /// `alt_svc_max_age = 0` must suppress the header outright.
    #[tokio::test]
    async fn alt_svc_absent_when_max_age_is_zero() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), b"x").unwrap();
        let router = test_router(dir.path()).with_alt_svc(443, 0);
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();

        let req =
            Request::builder().method("GET").uri("/a.txt").body(Empty::<Bytes>::new()).unwrap();
        let resp = router.handle(req, addr, true).await.unwrap();

        assert!(resp.headers().get(hyper::header::ALT_SVC).is_none());
    }

    /// A router that was never told about an HTTP/3 endpoint must not
    /// advertise one — this is what keeps `Alt-Svc` from pointing at a port
    /// that never bound.
    #[tokio::test]
    async fn alt_svc_absent_when_http3_is_off() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), b"x").unwrap();
        let router = test_router(dir.path());
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();

        let req =
            Request::builder().method("GET").uri("/a.txt").body(Empty::<Bytes>::new()).unwrap();
        let resp = router.handle(req, addr, true).await.unwrap();

        assert!(resp.headers().get(hyper::header::ALT_SVC).is_none());
    }

    // ── Preview marker + per-site rate cap ───────────────────────────

    fn preview_router(dir: &Path, limiter: Option<Arc<crate::rate_limit::Limiter>>) -> Router {
        let config = Config {
            server: ServerConfig {
                listen: "0.0.0.0:8080".to_string(),
                document_root: dir.to_path_buf(),
                preview: true,
                ..ServerConfig::default()
            },
            php: test_php_config(),
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };
        Router::new(&config, test_store(), None, None, limiter, None, None)
    }

    /// A multi-site router with a per-site limiter: `sites_dir` holds the
    /// given site directories (each with an `index.php`), the default docroot
    /// gets one too, and `.localhost` is the domain suffix so one tenant is
    /// addressable under two hosts.
    fn per_site_router(
        root: &Path,
        sites: &[&str],
        limits: ephpm_config::ResolvedLimits,
    ) -> Router {
        let sites_dir = root.join("sites");
        fs::create_dir_all(&sites_dir).unwrap();
        for site in sites {
            let dir = sites_dir.join(site);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("index.php"), "<?php echo 'hi';").unwrap();
        }
        let docroot = root.join("docroot");
        fs::create_dir_all(&docroot).unwrap();
        fs::write(docroot.join("index.php"), "<?php echo 'default';").unwrap();

        let config = Config {
            server: ServerConfig {
                listen: "0.0.0.0:8080".to_string(),
                document_root: docroot,
                sites_dir: Some(sites_dir),
                sites_domain_suffix: Some(".localhost".to_string()),
                ..ServerConfig::default()
            },
            php: test_php_config(),
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };
        let limiter = Some(Arc::new(crate::rate_limit::Limiter::new(limits)));
        Router::new(&config, test_store(), None, None, limiter, None, None)
    }

    /// The per-site concurrency gate (F-DoS-1) is built only in multi-tenant
    /// per-request mode — it needs the per-request pool to gate and distinct
    /// tenants to be fair between. It is `None` for single-site and for worker
    /// mode (where `fpm_pool` is `None`). Review finding P6.
    #[test]
    fn site_admission_is_enabled_only_in_multi_tenant_per_request_mode() {
        let tmp = tempfile::tempdir().unwrap();

        // Multi-site, per-request (default): the gate is active, sized to the pool.
        let multi =
            per_site_router(tmp.path(), &["a", "b"], ephpm_config::ResolvedLimits::default());
        let gate =
            multi.site_admission.as_ref().expect("multi-tenant per-request enables the gate");
        assert_eq!(gate.pool_size(), 2, "gate capacity is the pool size");
        // pool 2 / 2 vhosts = 1, floored at PER_SITE_MAX_FLOOR (2).
        assert_eq!(gate.default_max(), 2, "default ceiling divides the pool, floored at 2");

        // Single-site: no tenants to be fair between → no gate.
        let single = preview_router(tmp.path(), None);
        assert!(single.site_admission.is_none(), "single-site must not enable the gate");

        // Worker mode, multi-site: fpm_pool is None, so the gate is off too.
        let wsites = tmp.path().join("wsites");
        fs::create_dir_all(wsites.join("a")).unwrap();
        fs::write(wsites.join("a").join("index.php"), "<?php echo 'hi';").unwrap();
        let wconfig = Config {
            server: ServerConfig {
                listen: "0.0.0.0:8080".to_string(),
                document_root: tmp.path().to_path_buf(),
                sites_dir: Some(wsites),
                ..ServerConfig::default()
            },
            php: PhpConfig {
                concurrency: 2,
                mode: ephpm_config::PhpMode::Worker,
                ..PhpConfig::default()
            },
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };
        let worker = Router::new(&wconfig, test_store(), None, None, None, None, None);
        assert!(worker.site_admission.is_none(), "worker mode must not enable the gate");
    }

    fn get_with_host(uri: &str, host: &str) -> Request<Empty<Bytes>> {
        Request::builder()
            .method("GET")
            .uri(uri)
            .header("host", host)
            .body(Empty::<Bytes>::new())
            .unwrap()
    }

    /// `resolve_sandbox_site` (the `ephpm exec` site derivation) must agree with
    /// the request path — state root and `open_basedir` key on the CONTAINER —
    /// and fail closed for an unknown site, an invalid key, and single-site mode.
    #[test]
    fn resolve_sandbox_site_matches_request_derivation_and_fails_closed() {
        let root = tempfile::tempdir().unwrap();
        let sites_dir = root.path().join("sites");
        fs::create_dir_all(sites_dir.join("shop")).unwrap();

        let config = Config {
            server: ServerConfig {
                document_root: root.path().join("docroot"),
                sites_dir: Some(sites_dir.clone()),
                ..ServerConfig::default()
            },
            php: test_php_config(),
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };

        let site = super::resolve_sandbox_site(&config, "shop").unwrap();
        assert_eq!(site.key, "shop");
        assert_eq!(site.container, sites_dir.join("shop"));
        // No overrides dir configured, so the web root is the container itself.
        assert_eq!(site.document_root, sites_dir.join("shop"));
        // The state root and open_basedir are derived from the CONTAINER,
        // byte-identical to what `Router::handle` builds per request.
        assert_eq!(site.state_root, super::vhost_state_root(&site.container));
        assert_eq!(
            site.open_basedir,
            super::vhost_open_basedir_value(&site.container, &site.state_root)
        );

        // A host key normalizes the same way a request host does.
        assert_eq!(super::resolve_sandbox_site(&config, "SHOP").unwrap().key, "shop");

        // Fail closed: unknown site, traversal-shaped key, and single-site mode.
        assert!(super::resolve_sandbox_site(&config, "does-not-exist").is_err());
        assert!(super::resolve_sandbox_site(&config, "../etc").is_err());

        let mut single = config;
        single.server.sites_dir = None;
        assert!(super::resolve_sandbox_site(&single, "shop").is_err());
    }

    /// `site_sandbox_ini_defines` (the `ephpm php --site` sandbox, issue #698)
    /// returns the same `open_basedir` a request gets and private temp/session
    /// dirs under the state root, and creates them — so a `--site` CLI/cron run
    /// is confined exactly as the site's HTTP PHP is.
    #[test]
    fn site_sandbox_ini_defines_matches_request_and_creates_private_dirs() {
        let root = tempfile::tempdir().unwrap();
        let sites_dir = root.path().join("sites");
        fs::create_dir_all(sites_dir.join("shop")).unwrap();

        let config = Config {
            server: ServerConfig {
                document_root: root.path().join("docroot"),
                sites_dir: Some(sites_dir.clone()),
                ..ServerConfig::default()
            },
            php: test_php_config(),
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };

        let site = super::resolve_sandbox_site(&config, "shop").unwrap();
        let defines = super::site_sandbox_ini_defines(&config, "shop").unwrap();

        // open_basedir is byte-identical to the request path's value.
        assert_eq!(defines.open_basedir, site.open_basedir);
        // The container is in the basedir; the system temp is NOT (that is the
        // whole point — a tenant cron script cannot read outside its vhost).
        assert!(defines.open_basedir.contains(&site.container.display().to_string()));
        // temp/session targets live under the tenant's state root, so they fall
        // inside open_basedir, and they were created (0700 on Unix).
        assert!(Path::new(&defines.sys_temp_dir).starts_with(&site.state_root));
        assert_eq!(defines.sys_temp_dir, defines.upload_tmp_dir);
        assert!(Path::new(&defines.session_save_path).starts_with(&site.state_root));
        assert!(Path::new(&defines.sys_temp_dir).is_dir(), "temp dir created");
        assert!(Path::new(&defines.session_save_path).is_dir(), "sessions dir created");

        // Fails closed for an unknown/invalid site, same as resolve_sandbox_site.
        assert!(super::site_sandbox_ini_defines(&config, "ghost").is_err());
        assert!(super::site_sandbox_ini_defines(&config, "../etc").is_err());
    }

    /// `[server] preview = true` stamps `X-Ephpm-Preview: 1` on every
    /// response — success, 404, and the per-IP 429 early-return path.
    #[tokio::test]
    async fn preview_marker_on_every_response_path() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), b"x").unwrap();
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();

        // Success and 404, no limiter involved.
        let router = preview_router(dir.path(), None);
        for (uri, expect_status) in
            [("/a.txt", StatusCode::OK), ("/nope.txt", StatusCode::NOT_FOUND)]
        {
            let req =
                Request::builder().method("GET").uri(uri).body(Empty::<Bytes>::new()).unwrap();
            let resp = router.handle(req, addr, false).await.unwrap();
            assert_eq!(resp.status(), expect_status);
            assert_eq!(
                resp.headers().get("x-ephpm-preview").and_then(|v| v.to_str().ok()),
                Some("1"),
                "marker missing on {uri} ({expect_status})"
            );
        }

        // The per-IP 429 early return bypasses the main marker application
        // and must carry the marker via its own path.
        let limiter = Arc::new(crate::rate_limit::Limiter::new(ephpm_config::ResolvedLimits {
            per_ip_rate: 0.001,
            per_ip_burst: 1,
            ..ephpm_config::ResolvedLimits::default()
        }));
        let router = preview_router(dir.path(), Some(limiter));
        let req =
            Request::builder().method("GET").uri("/a.txt").body(Empty::<Bytes>::new()).unwrap();
        let first = router.handle(req, addr, false).await.unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        let req =
            Request::builder().method("GET").uri("/a.txt").body(Empty::<Bytes>::new()).unwrap();
        let denied = router.handle(req, addr, false).await.unwrap();
        assert_eq!(denied.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            denied.headers().get("x-ephpm-preview").and_then(|v| v.to_str().ok()),
            Some("1"),
            "marker missing on the per-IP 429 early return"
        );
    }

    /// Without `[server] preview` no marker is emitted anywhere.
    #[tokio::test]
    async fn no_preview_marker_when_preview_off() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), b"x").unwrap();
        let router = test_router(dir.path());
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();

        let req =
            Request::builder().method("GET").uri("/a.txt").body(Empty::<Bytes>::new()).unwrap();
        let resp = router.handle(req, addr, false).await.unwrap();
        assert!(resp.headers().get("x-ephpm-preview").is_none());
    }

    /// The per-site cap is keyed by the CANONICAL site key from
    /// `resolve_site`, so one tenant addressed two ways (`blog.localhost`
    /// and `blog` under the domain suffix) drains ONE bucket — the
    /// #290/#291 invariant applied to rate limiting. A sibling site keeps
    /// its own budget, and the 429 carries `Retry-After`.
    #[tokio::test]
    async fn per_site_cap_uses_canonical_key_and_sets_retry_after() {
        let root = tempfile::tempdir().unwrap();
        // rate 0.5/s: no refill on a test timescale; Retry-After = 2s.
        let limits = ephpm_config::ResolvedLimits {
            per_site_rate: 0.5,
            per_site_burst: 2,
            ..ephpm_config::ResolvedLimits::default()
        };
        let router = per_site_router(root.path(), &["blog", "other"], limits);
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();

        // Two PHP requests within the burst — not rate-limited (stub mode has
        // no PHP engine, so "allowed" is any status but 429).
        for host in ["blog.localhost", "blog"] {
            let resp = router.handle(get_with_host("/index.php", host), addr, false).await.unwrap();
            assert_ne!(
                resp.status(),
                StatusCode::TOO_MANY_REQUESTS,
                "burst request via {host} must not be limited"
            );
        }

        // Third hit on the SAME tenant — via either host form — is over
        // budget: both forms drained the one canonical bucket.
        let resp = router
            .handle(get_with_host("/index.php", "blog.localhost"), addr, false)
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            resp.headers().get(hyper::header::RETRY_AFTER).and_then(|v| v.to_str().ok()),
            Some("2"),
            "429 must tell the client when a token refills (1/0.5 = 2s)"
        );

        // A different tenant still has its own full budget.
        let resp = router
            .handle(get_with_host("/index.php", "other.localhost"), addr, false)
            .await
            .unwrap();
        assert_ne!(resp.status(), StatusCode::TOO_MANY_REQUESTS, "sibling site must be unaffected");
    }

    /// A host that names no site (key = `None`) is never per-site-capped —
    /// nothing per-tenant may be minted from an unmatched host (issue #291),
    /// and that includes a rate-limit bucket.
    #[tokio::test]
    async fn unmatched_host_is_not_per_site_capped() {
        let root = tempfile::tempdir().unwrap();
        let limits = ephpm_config::ResolvedLimits {
            per_site_rate: 0.5,
            per_site_burst: 1,
            ..ephpm_config::ResolvedLimits::default()
        };
        let router = per_site_router(root.path(), &["blog"], limits);
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();

        for _ in 0..5 {
            let resp = router
                .handle(get_with_host("/index.php", "unknown.example.com"), addr, false)
                .await
                .unwrap();
            assert_ne!(
                resp.status(),
                StatusCode::TOO_MANY_REQUESTS,
                "unmatched host has no site key and must not be per-site-capped"
            );
        }
    }

    /// Static files are not counted against the per-site PHP cap: the cap
    /// protects PHP CPU, and a page's asset fan-out must not eat the budget.
    #[tokio::test]
    async fn static_files_do_not_consume_per_site_budget() {
        let root = tempfile::tempdir().unwrap();
        let limits = ephpm_config::ResolvedLimits {
            per_site_rate: 0.5,
            per_site_burst: 1,
            ..ephpm_config::ResolvedLimits::default()
        };
        let router = per_site_router(root.path(), &["blog"], limits);
        std::fs::write(root.path().join("sites").join("blog").join("style.css"), b"body{}")
            .unwrap();
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();

        // Many static hits — none consume the (burst = 1) PHP budget.
        for _ in 0..5 {
            let resp = router
                .handle(get_with_host("/style.css", "blog.localhost"), addr, false)
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
        }

        // The single PHP token is still available.
        let resp = router
            .handle(get_with_host("/index.php", "blog.localhost"), addr, false)
            .await
            .unwrap();
        assert_ne!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        // ... and now it is spent.
        let resp = router
            .handle(get_with_host("/index.php", "blog.localhost"), addr, false)
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    }

    #[test]
    fn ingest_strip_list_includes_configured_jwt_claims_header() {
        let strip = build_ingest_strip_headers(&[jwt_mount("X-Jwt-Claims")]);
        // Lowercased for the case-insensitive ingest compare.
        assert!(strip.iter().any(|h| h == "x-jwt-claims"), "{strip:?}");
        assert!(strip.iter().any(|h| h == "proxy"), "{strip:?}");
    }

    #[test]
    fn ingest_strip_list_includes_configured_session_cookie_claims_header() {
        // `session-cookie` forwards verified claims exactly like `jwt` does,
        // so its claims header needs the same ingest strip — otherwise a
        // client can forge it on a path the mount's `match` glob skips.
        let mount = MiddlewareMount {
            library: "session_cookie".to_string(),
            match_pattern: Some("/app/*".to_owned()),
            order: 10,
            config: Some(serde_json::json!({
                "secret": "s",
                "login_url": "https://login.example/start",
                "claims_header": "X-Session-Claims",
            })),
        };
        let strip = build_ingest_strip_headers(&[mount]);
        assert!(strip.iter().any(|h| h == "x-session-claims"), "{strip:?}");
    }

    #[test]
    fn ingest_strip_list_ignores_non_claims_forwarding_mounts() {
        // A cors mount carrying an incidental `claims_header` key must not
        // contribute — only the claims-forwarding modules (jwt, session-cookie)
        // do.
        let cors = MiddlewareMount {
            library: "cors".to_string(),
            match_pattern: None,
            order: 10,
            config: Some(serde_json::json!({ "claims_header": "X-Not-Jwt" })),
        };
        let strip = build_ingest_strip_headers(&[cors]);
        assert!(!strip.iter().any(|h| h == "x-not-jwt"), "{strip:?}");
    }

    /// The core Finding 3 proof: with a `/api/*`-scoped jwt module, a request
    /// to a NON-matching path (`/index.php`) carrying a client-forged
    /// `Proxy` and a forged claims header must have BOTH stripped before the
    /// header list is handed to PHP — even though the middleware never ran.
    #[test]
    fn forged_proxy_and_claims_headers_absent_from_php_on_non_matching_path() {
        let strip = build_ingest_strip_headers(&[jwt_mount("X-Jwt-Claims")]);

        let mut incoming = hyper::HeaderMap::new();
        incoming.insert("Proxy", "http://evil.example:8080".parse().unwrap());
        incoming.insert("X-Jwt-Claims", "{\"sub\":\"admin\"}".parse().unwrap());
        incoming.insert("Host", "victim.example".parse().unwrap());
        incoming.insert("User-Agent", "curl/8".parse().unwrap());

        let handed_to_php = extract_headers(&incoming, &strip);

        assert!(
            !handed_to_php.iter().any(|(n, _)| n.eq_ignore_ascii_case("proxy")),
            "forged Proxy must not reach PHP: {handed_to_php:?}"
        );
        assert!(
            !handed_to_php.iter().any(|(n, _)| n.eq_ignore_ascii_case("x-jwt-claims")),
            "forged claims header must not reach PHP on a match-skipped path: {handed_to_php:?}"
        );
        // Legitimate headers are preserved untouched.
        assert!(handed_to_php.iter().any(|(n, _)| n.eq_ignore_ascii_case("host")));
        assert!(handed_to_php.iter().any(|(n, _)| n.eq_ignore_ascii_case("user-agent")));
    }

    /// Collect every `cookie` value from an extracted header list.
    fn cookie_values(headers: &[(String, String)]) -> Vec<&str> {
        headers
            .iter()
            .filter(|(n, _)| n.eq_ignore_ascii_case("cookie"))
            .map(|(_, v)| v.as_str())
            .collect()
    }

    /// RFC 9113 §8.2.3 / RFC 9114 §4.2.1: an h2/h3 client may split its cookies
    /// across several `cookie` fields; ingest must fold them into ONE entry,
    /// joined with "; ", so `$_COOKIE` and `$_SERVER['HTTP_COOKIE']` (registered
    /// per occurrence) both see every cookie. This is the browser-over-h2 login
    /// bug.
    #[test]
    fn multiple_cookie_fields_fold_with_semicolon_space() {
        let mut incoming = hyper::HeaderMap::new();
        incoming.append("cookie", "PHPSESSID=aaa".parse().unwrap());
        incoming.append("cookie", "logged_in=X".parse().unwrap());
        incoming.insert("Host", "app.example".parse().unwrap());

        let folded = extract_headers(&incoming, &[]);

        // Exactly one cookie entry, holding both cookies in received order —
        // so no downstream consumer can pick a different single field.
        assert_eq!(cookie_values(&folded), vec!["PHPSESSID=aaa; logged_in=X"], "{folded:?}");
        assert!(folded.iter().any(|(n, _)| n.eq_ignore_ascii_case("host")));
    }

    /// A single `cookie` field (curl default, HTTP/1.1, a re-folding proxy) is
    /// passed through byte-identical — the fix must not regress the common case.
    #[test]
    fn single_cookie_field_is_unchanged() {
        let mut incoming = hyper::HeaderMap::new();
        incoming.insert("cookie", "PHPSESSID=aaa; logged_in=X".parse().unwrap());

        let folded = extract_headers(&incoming, &[]);

        assert_eq!(cookie_values(&folded), vec!["PHPSESSID=aaa; logged_in=X"]);
    }

    /// Empty `cookie` fields never produce a dangling `"; "` delimiter.
    #[test]
    fn empty_cookie_fields_do_not_produce_dangling_delimiters() {
        let mut incoming = hyper::HeaderMap::new();
        incoming.append("cookie", "".parse().unwrap());
        incoming.append("cookie", "a=1".parse().unwrap());
        incoming.append("cookie", "".parse().unwrap());
        incoming.append("cookie", "b=2".parse().unwrap());

        let folded = extract_headers(&incoming, &[]);

        assert_eq!(cookie_values(&folded), vec!["a=1; b=2"]);
    }

    /// RFC 9110 §5.5 obs-text: a header value carrying raw UTF-8 bytes must not
    /// be emptied at ingest. `to_str()` rejects any byte > 0x7E, so a `Cookie`
    /// with an unencoded UTF-8 value used to be dropped whole (logging the user
    /// out); `from_utf8_lossy` keeps valid UTF-8 intact.
    #[test]
    fn non_ascii_header_values_survive_ingest_as_utf8() {
        let mut incoming = hyper::HeaderMap::new();
        incoming.insert(
            "cookie",
            hyper::header::HeaderValue::from_bytes("a=café; PHPSESSID=x".as_bytes()).unwrap(),
        );
        incoming.insert(
            "referer",
            hyper::header::HeaderValue::from_bytes("http://h/café".as_bytes()).unwrap(),
        );

        let out = extract_headers(&incoming, &[]);

        assert_eq!(cookie_values(&out), vec!["a=café; PHPSESSID=x"]);
        assert_eq!(
            out.iter().find(|(n, _)| n.eq_ignore_ascii_case("referer")).map(|(_, v)| v.as_str()),
            Some("http://h/café"),
        );
    }

    /// RFC 9110 §7.2 / RFC 3986 §3.2.2: a `Host` may be a bracketed IPv6 literal
    /// with an optional port; a bare `split(':')` mangled it to `"["`.
    #[test]
    fn split_host_port_handles_ipv6_and_ports() {
        assert_eq!(split_host_port("[::1]:8080"), ("[::1]", Some("8080")));
        assert_eq!(split_host_port("[::1]"), ("[::1]", None));
        assert_eq!(split_host_port("[2001:db8::1]:443"), ("[2001:db8::1]", Some("443")));
        assert_eq!(split_host_port("example.com:80"), ("example.com", Some("80")));
        assert_eq!(split_host_port("example.com"), ("example.com", None));
        // A bare (unbracketed) IPv6 literal cannot carry a port — kept whole.
        assert_eq!(split_host_port("::1"), ("::1", None));
        // The shared vhost-key normalization must preserve the literal.
        assert_eq!(normalize_host_key("[::1]:8080"), "[::1]");
        assert_eq!(normalize_host_key("Example.COM:80."), "example.com");
    }

    // ── Request timeline (/_ephpm/requests) ──────────────────────────

    use tracing_subscriber::layer::SubscriberExt as _;

    /// `(span name, parent span name)` as collected by [`SpanTree`].
    type SpanRecord = (String, Option<String>);

    /// Test layer collecting `(span name, parent span name)` pairs for the
    /// router's request spans (target [`crate::OTEL_TRACE_TARGET`]).
    #[derive(Clone, Default)]
    struct SpanTree(Arc<std::sync::Mutex<Vec<SpanRecord>>>);

    impl SpanTree {
        fn snapshot(&self) -> Vec<SpanRecord> {
            self.0.lock().unwrap().clone()
        }
    }

    /// Makes the router's span callsites enabled **process-wide**, so a span
    /// test's thread-local collector can actually see them.
    ///
    /// Without this, the span tests are order-dependent flakes. `tracing`
    /// caches each callsite's `Interest` **globally and once**, at the callsite's
    /// first hit: `DefaultCallsite::register` asks `DISPATCHERS.rebuilder()`,
    /// which — with no global dispatcher installed — takes the `JustOne` path
    /// and consults `dispatcher::get_default`, i.e. *whatever subscriber was
    /// current on the thread that happened to hit the callsite first*. In this
    /// crate's test binary that is almost always a plain router test with no
    /// subscriber at all, whose `NoSubscriber` answers `Interest::never()` — and
    /// that verdict is then cached for every thread, forever. A span test that
    /// later installs a collector with `set_default` records nothing, and its
    /// `spans` snapshot comes back empty.
    ///
    /// `set_default` alone does not fix it. It does trigger a full interest
    /// rebuild (via `Dispatch::new` → `callsite::register_dispatch`), which
    /// repairs callsites already registered by then — which is why the common
    /// `http.request` callsite usually survives. But `php.execute` and
    /// `worker.queue_wait` are hit by only a handful of tests, so they are
    /// frequently *still unregistered* at that moment, and a concurrent
    /// no-subscriber thread can register them — latching `never` — in the window
    /// between the rebuild and the span test's own request.
    ///
    /// Installing a global default closes the window from both ends: the
    /// `set_global_default` call rebuilds the cache (repairing anything already
    /// latched `never`), and from then on the `JustOne` path resolves to this
    /// `Registry` — which enables everything — no matter which thread registers
    /// a callsite first. Collection stays per-test and thread-local; this
    /// subscriber only exists to keep the callsites alive.
    fn enable_span_callsites() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            // A plain `Registry` enables every callsite and collects nothing.
            // The error case (a global default already set) is not reachable
            // here, and would be harmless anyway.
            let _ = tracing::subscriber::set_global_default(tracing_subscriber::registry());
        });
    }

    impl<S> tracing_subscriber::Layer<S> for SpanTree
    where
        S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
    {
        fn on_new_span(
            &self,
            attrs: &tracing::span::Attributes<'_>,
            _id: &tracing::span::Id,
            ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            if attrs.metadata().target() != crate::OTEL_TRACE_TARGET {
                return;
            }
            let parent = attrs
                .parent()
                .cloned()
                .or_else(|| {
                    if attrs.is_contextual() { ctx.current_span().id().cloned() } else { None }
                })
                .and_then(|pid| ctx.span(&pid).map(|s| s.name().to_string()));
            self.0.lock().unwrap().push((attrs.metadata().name().to_string(), parent));
        }
    }

    /// One `http.request` span's attributes, as a collector would receive them.
    type SpanAttrs = std::collections::BTreeMap<String, String>;

    /// Test layer capturing the **attributes** of the router's `http.request`
    /// spans — creation-time fields and values recorded later (the status code,
    /// the span status, the site key) alike.
    ///
    /// [`SpanTree`] answers "what shape is the trace?". This answers "what does
    /// a collector actually receive?", which is what issues #379 and #380 are
    /// about. Everything is stringified because that is how these values reach
    /// the wire anyway, and it keeps the assertions readable.
    #[derive(Clone, Default)]
    struct SpanAttrCollector(Arc<std::sync::Mutex<Vec<(u64, SpanAttrs)>>>);

    impl SpanAttrCollector {
        /// Attributes of every captured `http.request` span, in creation order.
        fn snapshot(&self) -> Vec<SpanAttrs> {
            self.0.lock().unwrap().iter().map(|(_, attrs)| attrs.clone()).collect()
        }

        /// The single captured span, when a test drove exactly one request.
        fn only(&self) -> SpanAttrs {
            let spans = self.snapshot();
            assert_eq!(spans.len(), 1, "expected exactly one http.request span: {spans:?}");
            spans.into_iter().next().unwrap()
        }
    }

    /// Flattens any `tracing` field value into a `String`.
    struct AttrVisitor<'a>(&'a mut SpanAttrs);

    impl tracing::field::Visit for AttrVisitor<'_> {
        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            self.0.insert(field.name().to_string(), value.to_string());
        }

        fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
            self.0.insert(field.name().to_string(), value.to_string());
        }

        fn record_i64(&mut self, field: &tracing::field::Field, value: i64) {
            self.0.insert(field.name().to_string(), value.to_string());
        }

        /// Covers the `%`-sigil (`Display`) fields — `tracing` wraps those in a
        /// `DisplayValue` whose `Debug` forwards to `Display`, so
        /// `http.request.method` lands here as `GET`, not `"GET"`.
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            self.0.insert(field.name().to_string(), format!("{value:?}"));
        }
    }

    impl<S> tracing_subscriber::Layer<S> for SpanAttrCollector
    where
        S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
    {
        fn on_new_span(
            &self,
            attrs: &tracing::span::Attributes<'_>,
            id: &tracing::span::Id,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            if attrs.metadata().target() != crate::OTEL_TRACE_TARGET
                || attrs.metadata().name() != "http.request"
            {
                return;
            }
            let mut fields = SpanAttrs::new();
            attrs.record(&mut AttrVisitor(&mut fields));
            self.0.lock().unwrap().push((id.into_u64(), fields));
        }

        fn on_record(
            &self,
            id: &tracing::span::Id,
            values: &tracing::span::Record<'_>,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            let mut spans = self.0.lock().unwrap();
            if let Some((_, fields)) = spans.iter_mut().find(|(sid, _)| *sid == id.into_u64()) {
                values.record(&mut AttrVisitor(fields));
            }
        }
    }

    /// Install a `SpanAttrCollector` collector for the duration of a test.
    fn collect_span_attrs() -> (SpanAttrCollector, tracing::subscriber::DefaultGuard) {
        enable_span_callsites();
        let attrs = SpanAttrCollector::default();
        let subscriber = tracing_subscriber::registry().with(attrs.clone());
        let guard = tracing::subscriber::set_default(subscriber);
        (attrs, guard)
    }

    /// Test layer capturing the router's `access_log`-target **events** — the
    /// per-request record the access logger emits. It sees exactly the fields
    /// that reach the file layer in `main`, so the no-leak assertions below
    /// are checking the real record, not a proxy for it.
    #[derive(Clone, Default)]
    struct AccessLogCollector(Arc<std::sync::Mutex<Vec<SpanAttrs>>>);

    impl AccessLogCollector {
        fn snapshot(&self) -> Vec<SpanAttrs> {
            self.0.lock().unwrap().clone()
        }

        /// The single captured record, when a test drove exactly one request.
        fn only(&self) -> SpanAttrs {
            let events = self.snapshot();
            assert_eq!(events.len(), 1, "expected exactly one access_log event: {events:?}");
            events.into_iter().next().unwrap()
        }
    }

    impl<S> tracing_subscriber::Layer<S> for AccessLogCollector
    where
        S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
    {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            if event.metadata().target() != ACCESS_LOG_TARGET {
                return;
            }
            let mut fields = SpanAttrs::new();
            event.record(&mut AttrVisitor(&mut fields));
            self.0.lock().unwrap().push(fields);
        }
    }

    /// Install an `AccessLogCollector` for the duration of a test.
    fn collect_access_log() -> (AccessLogCollector, tracing::subscriber::DefaultGuard) {
        enable_span_callsites();
        let collector = AccessLogCollector::default();
        let subscriber = tracing_subscriber::registry().with(collector.clone());
        let guard = tracing::subscriber::set_default(subscriber);
        (collector, guard)
    }

    /// A served request emits exactly one access record with the safe
    /// request/response envelope — method, request path, status, duration,
    /// body size, client IP, and HTTP version.
    #[tokio::test]
    async fn access_log_records_a_served_request() {
        let (log, _guard) = collect_access_log();

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("page.html"), b"<h1>hi</h1>").unwrap();
        let router = test_router(dir.path()).with_access_log(true);
        let addr: SocketAddr = "203.0.113.7:52100".parse().unwrap();

        let req =
            Request::builder().method("GET").uri("/page.html").body(Empty::<Bytes>::new()).unwrap();
        let resp = router.handle(req, addr, false).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let rec = log.only();
        assert_eq!(rec.get("method").map(String::as_str), Some("GET"), "{rec:?}");
        assert_eq!(rec.get("path").map(String::as_str), Some("/page.html"), "{rec:?}");
        assert_eq!(rec.get("status").map(String::as_str), Some("200"), "{rec:?}");
        assert_eq!(rec.get("client_ip").map(String::as_str), Some("203.0.113.7"), "{rec:?}");
        assert_eq!(rec.get("version").map(String::as_str), Some("HTTP/1.1"), "{rec:?}");
        // A known-size static body records `bytes`; the value is the served
        // length, not asserted exactly here (compression/headers may vary).
        assert!(rec.contains_key("bytes"), "a fixed-size response records bytes: {rec:?}");
        assert!(rec.contains_key("duration_ms"), "{rec:?}");
    }

    /// With access logging off (the default), a served request emits **no**
    /// access record — the capture and the emit are both gated.
    #[tokio::test]
    async fn access_log_off_emits_nothing() {
        let (log, _guard) = collect_access_log();

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("page.html"), b"<h1>hi</h1>").unwrap();
        let router = test_router(dir.path()); // no with_access_log
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();

        let req =
            Request::builder().method("GET").uri("/page.html").body(Empty::<Bytes>::new()).unwrap();
        let resp = router.handle(req, addr, false).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        assert!(log.snapshot().is_empty(), "access logging is off: {:?}", log.snapshot());
    }

    /// The property the whole feature turns on: an access log must never leak
    /// a credential. A request carrying a bearer token, a session cookie, and
    /// secrets in the query string is served, and no field of the emitted
    /// record contains any of them — the logger reads only the safe envelope
    /// (method / path-without-query / status / timing / bytes / client IP),
    /// never a header, the query string, or a `$_SERVER` value.
    #[tokio::test]
    async fn access_log_never_leaks_credentials() {
        let (log, _guard) = collect_access_log();

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("page.html"), b"<h1>hi</h1>").unwrap();
        let router = test_router(dir.path()).with_access_log(true);
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();

        // Secrets in three places an access logger is tempted to reach for:
        // the query string (tokens), the `Authorization` header, and a cookie.
        // `DB_PASSWORD=` in the query stands in for the `$_SERVER` credential
        // family (#482) — a bulk field dump would surface it.
        let req = Request::builder()
            .method("GET")
            .uri("/page.html?token=SUPERSECRETTOKEN&DB_PASSWORD=leakedpw")
            .header("authorization", "Bearer AUTHSECRETVALUE")
            .header("cookie", "session=COOKIESECRETVALUE")
            .body(Empty::<Bytes>::new())
            .unwrap();
        let resp = router.handle(req, addr, false).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let rec = log.only();
        // The path is logged without its query string.
        assert_eq!(rec.get("path").map(String::as_str), Some("/page.html"), "{rec:?}");

        // No header/query fields are recorded at all.
        for banned in ["authorization", "cookie", "query", "url.query", "headers"] {
            assert!(!rec.contains_key(banned), "field `{banned}` must not be logged: {rec:?}");
        }

        // And no secret value appears in ANY field, however named.
        for secret in
            ["SUPERSECRETTOKEN", "leakedpw", "DB_PASSWORD", "AUTHSECRETVALUE", "COOKIESECRETVALUE"]
        {
            for (name, value) in &rec {
                assert!(
                    !value.contains(secret),
                    "secret `{secret}` leaked into access field `{name}` = `{value}`: {rec:?}"
                );
            }
        }
    }

    /// A spoofed `X-Forwarded-For` from an untrusted peer is ignored: with no
    /// `[server] trusted_proxies`, the access record logs the real socket peer,
    /// not the attacker-supplied header — so `client_ip` cannot be forged into
    /// the log.
    #[tokio::test]
    async fn access_log_client_ip_ignores_untrusted_xff() {
        let (log, _guard) = collect_access_log();

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("page.html"), b"<h1>hi</h1>").unwrap();
        let router = test_router(dir.path()).with_access_log(true);
        let addr: SocketAddr = "198.51.100.9:4444".parse().unwrap();

        let req = Request::builder()
            .method("GET")
            .uri("/page.html")
            .header("x-forwarded-for", "1.2.3.4")
            .body(Empty::<Bytes>::new())
            .unwrap();
        let resp = router.handle(req, addr, false).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let rec = log.only();
        assert_eq!(
            rec.get("client_ip").map(String::as_str),
            Some("198.51.100.9"),
            "untrusted XFF must not override the real peer: {rec:?}"
        );
    }

    /// The OTel HTTP semconv span-status rule for a **server** span, pinned as
    /// a table: 5xx is an error, 4xx explicitly is not, 2xx/3xx are not.
    ///
    /// The 4xx row is the one worth a test — treating a 404 as an error is the
    /// intuitive-but-wrong reading, and it would paint every bot probe red.
    #[test]
    fn only_5xx_makes_a_server_span_an_error() {
        for code in [200u16, 201, 204, 301, 304, 400, 401, 403, 404, 429, 499] {
            let status = StatusCode::from_u16(code).unwrap();
            assert!(
                !server_span_status_is_error(status),
                "{code} must leave the server span status unset"
            );
        }
        for code in [500u16, 502, 503, 504] {
            let status = StatusCode::from_u16(code).unwrap();
            assert!(server_span_status_is_error(status), "{code} must mark the server span Error");
        }
    }

    /// Issue #379: `http.request` exports as a SERVER span carrying the current
    /// OTel HTTP semantic-convention attributes, and a successful response
    /// leaves the span status unset.
    #[tokio::test]
    async fn request_span_is_a_server_span_with_semconv_attributes() {
        let (attrs, _guard) = collect_span_attrs();

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), b"hello").unwrap();
        let router = test_router(dir.path());
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();

        let req =
            Request::builder().method("GET").uri("/a.txt").body(Empty::<Bytes>::new()).unwrap();
        let resp = router.handle(req, addr, false).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let span = attrs.only();
        // The whole point of #379: an inbound request is a SERVER span, so
        // service graphs and RED-metric connectors see ePHPm as a trace's
        // entry point instead of an orphan internal span.
        assert_eq!(span.get("otel.kind").map(String::as_str), Some("server"), "{span:?}");

        // Current semconv names. The deprecated `http.method` / `http.url`
        // spellings must not appear.
        assert_eq!(span.get("http.request.method").map(String::as_str), Some("GET"), "{span:?}");
        assert_eq!(span.get("url.path").map(String::as_str), Some("/a.txt"), "{span:?}");
        assert_eq!(span.get("http.response.status_code").map(String::as_str), Some("200"));
        assert!(!span.contains_key("http.method"), "deprecated name leaked: {span:?}");
        assert!(!span.contains_key("http.url"), "deprecated name leaked: {span:?}");

        // A 200 is not an error, and single-site mode names no tenant.
        assert!(!span.contains_key("otel.status_code"), "a 200 must leave status unset: {span:?}");
        assert!(!span.contains_key("error.type"), "{span:?}");
        assert!(!span.contains_key("ephpm.site"), "single-site mode has no tenant: {span:?}");

        // The `Host` header and the query string stay off the wire.
        assert!(!span.contains_key("server.address"), "{span:?}");
        assert!(!span.contains_key("url.query"), "{span:?}");
        assert!(!span.contains_key("url.full"), "{span:?}");
    }

    /// Issue #379, the 4xx half: semconv says a 4xx on a SERVER span is NOT an
    /// error. A 404 must leave the span status unset — otherwise every bot
    /// probe shows up red and error-rate dashboards are useless.
    #[tokio::test]
    async fn four_xx_leaves_the_server_span_status_unset() {
        let (attrs, _guard) = collect_span_attrs();

        let dir = tempfile::tempdir().unwrap();
        let router = test_router_with_404(dir.path());
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();

        let req =
            Request::builder().method("GET").uri("/nope.txt").body(Empty::<Bytes>::new()).unwrap();
        let resp = router.handle(req, addr, false).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        let span = attrs.only();
        assert_eq!(span.get("http.response.status_code").map(String::as_str), Some("404"));
        assert!(
            !span.contains_key("otel.status_code"),
            "a 4xx must not mark a server span as an error: {span:?}"
        );
        assert!(!span.contains_key("error.type"), "{span:?}");
    }

    /// Issue #379, the 5xx half: a server error sets the span status to ERROR
    /// and records `error.type`, so a failed request is distinguishable from a
    /// healthy one in the UI and in span-derived metrics.
    ///
    /// The 504 from the request deadline is the deterministic 5xx available in
    /// stub mode: a zero-worker pool accepts the dispatch and never answers.
    #[tokio::test(start_paused = true)]
    async fn five_xx_marks_the_server_span_as_an_error() {
        let (attrs, _guard) = collect_span_attrs();

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.php"), b"<?php echo 1;").unwrap();
        let mut config = Config {
            server: ServerConfig {
                listen: "0.0.0.0:8080".to_string(),
                document_root: dir.path().to_path_buf(),
                index_files: vec!["index.php".to_string()],
                fallback: vec!["$uri".to_string(), "=404".to_string()],
                ..ServerConfig::default()
            },
            php: test_php_config(),
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };
        config.server.timeouts.request = 1;
        let pool = crate::worker_pool::WorkerPool::spawn(
            dir.path().join("worker.php"),
            0, // zero workers: dispatch queues, nobody answers
            500,
            4,
            Duration::from_secs(30),
            Duration::from_secs(60),
            ephpm_config::AdmissionPolicy::Fifo,
        );
        let router = Router::new(&config, test_store(), None, None, None, None, Some(pool));
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();

        let req =
            Request::builder().method("GET").uri("/index.php").body(Empty::<Bytes>::new()).unwrap();
        let resp = router.handle(req, addr, false).await.unwrap();
        assert_eq!(resp.status(), StatusCode::GATEWAY_TIMEOUT);

        let span = attrs.only();
        assert_eq!(span.get("http.response.status_code").map(String::as_str), Some("504"));
        // `tracing-opentelemetry` turns this field into the OTel span status;
        // it is not exported as an attribute of its own.
        assert_eq!(
            span.get("otel.status_code").map(String::as_str),
            Some("error"),
            "a 5xx must set the span status to ERROR: {span:?}"
        );
        // Conditionally required by semconv when the status is Error; the
        // status code is its canonical value for an HTTP failure.
        assert_eq!(span.get("error.type").map(String::as_str), Some("504"), "{span:?}");
    }

    /// Worker-mode debug lane routing, end to end through `Router::handle`.
    ///
    /// The warm pool here has zero workers, so anything routed to it times out
    /// (504); the lane runs a fake debug thread (no PHP in stub mode) that
    /// answers 200 with the body it was handed. That makes the routing
    /// decision observable per request:
    /// - no lane (Xdebug not loaded) → a triggered request stays on the pool;
    /// - with a lane → a triggered request (query, cookie, urlencoded POST
    ///   field) runs on the lane and the application still receives the full,
    ///   unconsumed body; an untriggered one stays on the pool.
    #[tokio::test]
    async fn worker_mode_routes_only_triggered_requests_to_the_debug_lane() {
        use ephpm_php::worker_bridge::{WorkerBody, WorkerResponse};

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.php"), b"<?php echo 1;").unwrap();
        let mut config = Config {
            server: ServerConfig {
                listen: "0.0.0.0:8080".to_string(),
                document_root: dir.path().to_path_buf(),
                index_files: vec!["index.php".to_string()],
                fallback: vec!["$uri".to_string(), "=404".to_string()],
                ..ServerConfig::default()
            },
            php: test_php_config(),
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };
        config.server.timeouts.request = 1;
        let zero_worker_pool = || {
            crate::worker_pool::WorkerPool::spawn(
                dir.path().join("worker.php"),
                0, // nobody answers: the pool path is a 504
                500,
                4,
                Duration::from_secs(30),
                Duration::from_secs(60),
                ephpm_config::AdmissionPolicy::Fifo,
            )
        };
        let policy =
            crate::xdebug_trigger::TriggerPolicy::from_ini(&ephpm_php::xdebug::XdebugIni {
                mode: "debug".into(),
                start_with_request: "trigger".into(),
                ..ephpm_php::xdebug::XdebugIni::default()
            })
            .unwrap();
        // Fake debug thread: pull the one job, answer with its body.
        let runner: crate::debug_lane::Runner = Arc::new(|_id, _seed, rx| {
            let job = rx.recv_blocking().expect("job queued for the debug thread");
            let body = match job.request.body {
                WorkerBody::Buffered(bytes) => bytes,
                WorkerBody::Streaming { .. } => b"streaming".to_vec(),
            };
            let mut out = b"debug-lane:".to_vec();
            out.extend_from_slice(&body);
            let _ = job.respond_to.send(WorkerResponse::Buffered {
                status: 200,
                headers: Vec::new(),
                body: out,
            });
        });
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();
        let get = |uri: &str, cookie: Option<&str>| {
            let mut b = Request::builder().method("GET").uri(uri);
            if let Some(c) = cookie {
                b = b.header("cookie", c);
            }
            b.body(Full::new(Bytes::new())).unwrap()
        };

        // Xdebug not loaded: no lane, a trigger changes nothing.
        let router =
            Router::new(&config, test_store(), None, None, None, None, Some(zero_worker_pool()));
        let resp = router.handle(get("/index.php?XDEBUG_TRIGGER=1", None), addr, false).await;
        assert_eq!(resp.unwrap().status(), StatusCode::GATEWAY_TIMEOUT, "stays on the pool");

        // Lane armed.
        let lane = crate::debug_lane::DebugLane::with_runner(1, policy, runner);
        let router =
            Router::new(&config, test_store(), None, None, None, None, Some(zero_worker_pool()))
                .with_debug_lane(Some(Arc::clone(&lane)));

        let resp =
            router.handle(get("/index.php?XDEBUG_TRIGGER=1", None), addr, false).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "query trigger → debug lane");

        let resp = router
            .handle(get("/index.php", Some("a=b; XDEBUG_SESSION=PHPSTORM")), addr, false)
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "cookie trigger → debug lane");

        let form = b"name=x&XDEBUG_TRIGGER=1&tail=y".to_vec();
        let req = Request::builder()
            .method("POST")
            .uri("/index.php")
            .header("content-type", "application/x-www-form-urlencoded")
            .header("content-length", form.len().to_string())
            .body(Full::new(Bytes::from(form.clone())))
            .unwrap();
        let resp = router.handle(req, addr, false).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "POST-body trigger → debug lane");
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let mut expected = b"debug-lane:".to_vec();
        expected.extend_from_slice(&form);
        assert_eq!(body.as_ref(), expected.as_slice(), "the app still gets the whole body");

        let resp = router.handle(get("/index.php?page=2", None), addr, false).await.unwrap();
        assert_eq!(resp.status(), StatusCode::GATEWAY_TIMEOUT, "untriggered → warm pool");

        // Every lane thread retires once it has answered.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while lane.live_count() != 0 {
            assert!(std::time::Instant::now() < deadline, "debug threads never retired");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// The worker-mode buffer-vs-stream decision for request bodies.
    #[test]
    fn worker_body_stream_decision() {
        const T: u64 = 1024 * 1024;
        // A bodiless request (GET: no Content-Length, transport knows it is
        // empty) is buffered. It used to stream, which cost every GET a body
        // task plus a cross-thread wait inside `Envelope::rawBody()`.
        assert!(!worker_body_should_stream(T, None, Some(0)));
        // Declared lengths decide on their own, below and at the threshold.
        assert!(!worker_body_should_stream(T, Some(10), None));
        assert!(worker_body_should_stream(T, Some(T), None));
        // Content-Length wins over the transport's hint when both exist.
        assert!(worker_body_should_stream(T, Some(T), Some(0)));
        // A small exact hint without a header (e.g. an in-memory body) buffers.
        assert!(!worker_body_should_stream(T, None, Some(10)));
        // Unknown length (chunked upload) cannot be bounded up front: stream.
        assert!(worker_body_should_stream(T, None, None));
        // threshold 0 turns streaming off entirely.
        assert!(!worker_body_should_stream(0, None, None));
        assert!(!worker_body_should_stream(0, Some(u64::MAX), None));
    }

    /// End to end through `Router::handle`: which body shape a worker receives.
    /// A bodiless GET arrives `Buffered` (empty), a chunked upload of unknown
    /// length still arrives `Streaming`. Uses the debug lane's fake worker
    /// thread (no PHP in stub mode) to observe the dispatched job.
    #[tokio::test]
    async fn worker_mode_bodiless_get_is_buffered_and_chunked_upload_streams() {
        use ephpm_php::worker_bridge::{WorkerBody, WorkerResponse};
        use hyper::body::Frame;

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.php"), b"<?php echo 1;").unwrap();
        let mut config = Config {
            server: ServerConfig {
                listen: "0.0.0.0:8080".to_string(),
                document_root: dir.path().to_path_buf(),
                index_files: vec!["index.php".to_string()],
                fallback: vec!["$uri".to_string(), "=404".to_string()],
                ..ServerConfig::default()
            },
            php: test_php_config(),
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };
        config.server.timeouts.request = 5;
        assert!(config.php.worker.stream_threshold > 0, "streaming must be enabled for this test");
        let pool = crate::worker_pool::WorkerPool::spawn(
            dir.path().join("worker.php"),
            0,
            500,
            4,
            Duration::from_secs(30),
            Duration::from_secs(60),
            ephpm_config::AdmissionPolicy::Fifo,
        );
        let policy =
            crate::xdebug_trigger::TriggerPolicy::from_ini(&ephpm_php::xdebug::XdebugIni {
                mode: "debug".into(),
                start_with_request: "trigger".into(),
                ..ephpm_php::xdebug::XdebugIni::default()
            })
            .unwrap();
        // Fake worker: answer with the body shape it was handed.
        let runner: crate::debug_lane::Runner = Arc::new(|_id, _seed, rx| {
            let job = rx.recv_blocking().expect("job queued for the debug thread");
            let shape: &[u8] = match job.request.body {
                WorkerBody::Buffered(ref b) if b.is_empty() => b"buffered-empty",
                WorkerBody::Buffered(_) => b"buffered",
                WorkerBody::Streaming { .. } => b"streaming",
            };
            let _ = job.respond_to.send(WorkerResponse::Buffered {
                status: 200,
                headers: Vec::new(),
                body: shape.to_vec(),
            });
        });
        let lane = crate::debug_lane::DebugLane::with_runner(1, policy, runner);
        let router = Router::new(&config, test_store(), None, None, None, None, Some(pool))
            .with_debug_lane(Some(Arc::clone(&lane)));
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();

        // GET with no body: the transport's size hint is exactly 0.
        let req = Request::builder()
            .method("GET")
            .uri("/index.php?XDEBUG_TRIGGER=1")
            .body(Full::new(Bytes::new()))
            .unwrap();
        let resp = router.handle(req, addr, false).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(body.as_ref(), b"buffered-empty", "a bodiless GET must not stream");

        // Chunked upload: no Content-Length and no exact size hint.
        let chunks = futures::stream::iter(vec![Ok::<_, std::io::Error>(Frame::data(
            Bytes::from_static(b"chunk"),
        ))]);
        let req = Request::builder()
            .method("POST")
            .uri("/index.php?XDEBUG_TRIGGER=1")
            .header("content-type", "application/octet-stream")
            .body(http_body_util::StreamBody::new(chunks))
            .unwrap();
        let resp = router.handle(req, addr, false).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(body.as_ref(), b"streaming", "an unknown-length upload still streams");

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while lane.live_count() != 0 {
            assert!(std::time::Instant::now() < deadline, "debug threads never retired");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    // ── Request deadline vs. PHP reply wait; in-flight gauges ───────────

    /// A worker-mode router with no worker threads: dispatched jobs sit in
    /// the queue until a test pulls them (`pull_job_for_test`).
    fn worker_mode_router(
        dir: &Path,
        timeout_secs: u64,
    ) -> (Router, Arc<crate::worker_pool::WorkerPool>) {
        std::fs::write(dir.join("index.php"), b"<?php echo 1;").unwrap();
        let mut config = Config {
            server: ServerConfig {
                listen: "0.0.0.0:8080".to_string(),
                document_root: dir.to_path_buf(),
                index_files: vec!["index.php".to_string()],
                fallback: vec!["$uri".to_string(), "=404".to_string()],
                ..ServerConfig::default()
            },
            php: test_php_config(),
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };
        config.server.timeouts.request = timeout_secs;
        let pool = crate::worker_pool::WorkerPool::spawn(
            dir.join("worker.php"),
            0,
            500,
            4,
            Duration::from_secs(30),
            Duration::from_secs(60),
            ephpm_config::AdmissionPolicy::Fifo,
        );
        let router =
            Router::new(&config, test_store(), None, None, None, None, Some(Arc::clone(&pool)));
        (router, pool)
    }

    fn php_get() -> Request<Empty<Bytes>> {
        Request::builder().method("GET").uri("/index.php").body(Empty::<Bytes>::new()).unwrap()
    }

    /// B5: the PHP reply wait and the outer request timeout used the same
    /// duration with the inner timer starting later, so the outer always won
    /// and `stage="worker"` was unreachable. Now the PHP-aware arm answers.
    /// A job still queued at the deadline is overload, not a hung worker.
    #[test]
    fn a_queued_worker_request_times_out_on_the_worker_stage_without_a_hung_recycle() {
        let dir = tempfile::tempdir().unwrap();
        let (status, payload) = crate::metrics::record_locally(|| async {
            let (router, _pool) = worker_mode_router(dir.path(), 1);
            let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();
            router.handle(php_get(), addr, false).await.unwrap().status()
        });
        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
        let value = |series| crate::metrics::rendered_value(&payload, series);
        assert_eq!(value("ephpm_http_timeouts_total{stage=\"worker\"}"), Some(1.0), "{payload}");
        assert_eq!(value("ephpm_http_timeouts_total{stage=\"request\"}"), None, "{payload}");
        assert_eq!(value("ephpm_worker_recycles_total{reason=\"hung\"}"), None, "{payload}");
        assert_eq!(value("ephpm_http_requests_in_flight"), Some(0.0), "{payload}");
        assert_eq!(value("ephpm_worker_busy"), Some(0.0), "{payload}");
    }

    /// A worker that pulled the request and never answered is hung: 504 on
    /// the worker stage, and the pool records a `hung` recycle (replacement).
    #[test]
    fn a_started_worker_request_past_the_deadline_marks_the_worker_hung() {
        let dir = tempfile::tempdir().unwrap();
        let (status, payload) = crate::metrics::record_locally(|| async {
            let (router, pool) = worker_mode_router(dir.path(), 1);
            // Play a worker that takes the request and wedges.
            let wedged = tokio::spawn(async move {
                loop {
                    if let Some(job) = pool.pull_job_for_test() {
                        return job;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            });
            let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();
            let status = router.handle(php_get(), addr, false).await.unwrap().status();
            // Let the wedged worker answer late; the pool hears it recovered.
            drop(wedged.await.unwrap());
            tokio::task::yield_now().await;
            status
        });
        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
        let value = |series| crate::metrics::rendered_value(&payload, series);
        assert_eq!(value("ephpm_http_timeouts_total{stage=\"worker\"}"), Some(1.0), "{payload}");
        assert_eq!(value("ephpm_worker_recycles_total{reason=\"hung\"}"), Some(1.0), "{payload}");
        assert_eq!(value("ephpm_http_timeouts_total{stage=\"request\"}"), None, "{payload}");
    }

    /// B6: a request future dropped mid-PHP-wait (client disconnect) must not
    /// leave `ephpm_http_requests_in_flight` / `ephpm_worker_busy` raised.
    #[test]
    fn a_dropped_request_future_releases_the_in_flight_gauges() {
        let dir = tempfile::tempdir().unwrap();
        let ((), payload) = crate::metrics::record_locally(|| async {
            let (router, _pool) = worker_mode_router(dir.path(), 30);
            let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();
            let request = router.handle(php_get(), addr, false);
            // Get it parked on the worker reply, then drop it — what hyper
            // does when the client goes away.
            assert!(tokio::time::timeout(Duration::from_millis(100), request).await.is_err());
        });
        let value = |series| crate::metrics::rendered_value(&payload, series);
        assert_eq!(value("ephpm_http_requests_in_flight"), Some(0.0), "{payload}");
        assert_eq!(value("ephpm_worker_busy"), Some(0.0), "{payload}");
    }

    /// A started debug-lane request that misses its deadline is a 504 on the
    /// worker stage, but it must not mark a *pool* worker hung: the debug
    /// thread was never part of the serving set, so nothing is replaced.
    #[test]
    fn a_timed_out_debug_lane_request_does_not_replace_a_pool_worker() {
        let dir = tempfile::tempdir().unwrap();
        let policy =
            crate::xdebug_trigger::TriggerPolicy::from_ini(&ephpm_php::xdebug::XdebugIni {
                mode: "debug".into(),
                start_with_request: "trigger".into(),
                ..ephpm_php::xdebug::XdebugIni::default()
            })
            .unwrap();
        // Fake debug thread: take the job, mark it started, then sit on it
        // (paused in the debugger) until the test releases it.
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = std::sync::Mutex::new(release_rx);
        let runner: crate::debug_lane::Runner = Arc::new(move |_id, _seed, rx| {
            let job = rx.recv_blocking().expect("job queued for the debug thread");
            if let Some(started) = &job.started {
                started.store(true, std::sync::atomic::Ordering::Release);
            }
            let _ = release_rx.lock().unwrap().recv_timeout(Duration::from_secs(10));
            drop(job);
        });
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let status = ::metrics::with_local_recorder(&recorder, || {
            tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(
                async {
                    let (router, _pool) = worker_mode_router(dir.path(), 1);
                    let lane = crate::debug_lane::DebugLane::with_runner(1, policy, runner);
                    let router = router.with_debug_lane(Some(lane));
                    let req = Request::builder()
                        .uri("/index.php?XDEBUG_TRIGGER=1")
                        .body(Empty::<Bytes>::new())
                        .unwrap();
                    let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();
                    router.handle(req, addr, false).await.unwrap().status()
                },
            )
        });
        let _ = release_tx.send(());
        let payload = handle.render();
        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
        let value = |series| crate::metrics::rendered_value(&payload, series);
        assert_eq!(value("ephpm_http_timeouts_total{stage=\"worker\"}"), Some(1.0), "{payload}");
        assert_eq!(value("ephpm_worker_recycles_total{reason=\"hung\"}"), None, "{payload}");
        assert_eq!(value("ephpm_worker_busy"), Some(0.0), "{payload}");
    }

    /// Issue #380: in multi-site mode the span carries the **resolved**
    /// canonical site key, and a host that matched no vhost carries nothing.
    ///
    /// The second half is the security-relevant one. `ephpm.site` must never be
    /// a re-spelling of the `Host` header — an unknown host has no tenant, and
    /// an absent attribute is the honest representation of that. Recording the
    /// header instead would put an attacker-controlled string on the wire and
    /// re-open the #290/#291 class of bug from the trace side.
    #[tokio::test]
    async fn span_carries_the_resolved_site_key_and_nothing_for_an_unknown_host() {
        let (attrs, _guard) = collect_span_attrs();

        let dir = tempfile::tempdir().unwrap();
        let sites = dir.path().join("sites");
        fs::create_dir_all(sites.join("alpha")).unwrap();
        std::fs::write(sites.join("alpha").join("index.html"), b"alpha").unwrap();

        let config = Config {
            server: ServerConfig {
                listen: "0.0.0.0:8080".to_string(),
                document_root: dir.path().to_path_buf(),
                sites_dir: Some(sites),
                index_files: vec!["index.html".to_string()],
                fallback: vec!["$uri".to_string(), "$uri/".to_string(), "=404".to_string()],
                ..ServerConfig::default()
            },
            php: test_php_config(),
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };
        let router = Router::new(&config, test_store(), None, None, None, None, None);
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();

        let req = Request::builder()
            .method("GET")
            .uri("/")
            .header("host", "alpha")
            .body(Empty::<Bytes>::new())
            .unwrap();
        let resp = router.handle(req, addr, false).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "the alpha vhost must serve its index");

        let req = Request::builder()
            .method("GET")
            .uri("/")
            .header("host", "evil.example.com")
            .body(Empty::<Bytes>::new())
            .unwrap();
        let resp = router.handle(req, addr, false).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "an unknown host matches no vhost");

        let spans = attrs.snapshot();
        assert_eq!(spans.len(), 2, "{spans:?}");
        assert_eq!(
            spans[0].get("ephpm.site").map(String::as_str),
            Some("alpha"),
            "the span must carry the canonical key resolve_site returned: {spans:?}"
        );
        assert!(
            !spans[1].contains_key("ephpm.site"),
            "an unknown host has no tenant, so no attribute — and certainly not \
             the raw Host header: {spans:?}"
        );
        // Belt and braces: the attacker-supplied host must not appear under
        // ANY attribute name on that span.
        assert!(
            !spans[1].values().any(|v| v.contains("evil.example.com")),
            "the Host header must not reach the wire under any name: {spans:?}"
        );
    }

    async fn fetch_timeline(router: &Router) -> Vec<serde_json::Value> {
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();
        let req = Request::builder()
            .method("GET")
            .uri("/_ephpm/requests")
            .body(Empty::<Bytes>::new())
            .unwrap();
        let resp = router.handle(req, addr, false).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get("content-type").and_then(|v| v.to_str().ok()),
            Some("application/json")
        );
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&body).unwrap()
    }

    /// A completed request lands in `/_ephpm/requests` with the shared
    /// measurements filled in — and the endpoint's own polls (and other
    /// `/_ephpm/` internals) are excluded from the buffer.
    #[tokio::test]
    async fn requests_endpoint_returns_entries_after_request() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), b"hello").unwrap();
        let router = test_router(dir.path())
            .with_request_log(Some(Arc::new(crate::timeline::RequestLog::new(8))));
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();

        // One health poll (must NOT be recorded) and one static hit (must be).
        let req = Request::builder()
            .method("GET")
            .uri("/_ephpm/health")
            .body(Empty::<Bytes>::new())
            .unwrap();
        router.handle(req, addr, false).await.unwrap();
        let req =
            Request::builder().method("GET").uri("/a.txt").body(Empty::<Bytes>::new()).unwrap();
        let resp = router.handle(req, addr, false).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let entries = fetch_timeline(&router).await;
        assert_eq!(entries.len(), 1, "only /a.txt should be recorded: {entries:?}");
        assert_eq!(entries[0]["method"], "GET");
        assert_eq!(entries[0]["path"], "/a.txt");
        assert_eq!(entries[0]["status"], 200);
        assert!(entries[0]["total_ms"].as_f64().unwrap() >= 0.0);
        assert!(entries[0]["timestamp_ms"].as_u64().unwrap() > 0);
        assert!(entries[0]["queue_wait_ms"].is_null(), "static file has no queue wait");
        assert!(entries[0]["php_ms"].is_null(), "static file has no PHP time");
        assert_eq!(entries[0]["response_bytes"], 5);
    }

    /// With the timeline disabled (the serve-mode default), the endpoint
    /// must behave like any other unknown `/_ephpm/` path — here a plain
    /// 404 via the static fallback chain.
    #[tokio::test]
    async fn requests_endpoint_is_404_when_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let router = test_router_with_404(dir.path());
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();

        let req = Request::builder()
            .method("GET")
            .uri("/_ephpm/requests")
            .body(Empty::<Bytes>::new())
            .unwrap();
        let resp = router.handle(req, addr, false).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    /// Worker-mode PHP dispatch: the timeline entry carries the queue wait
    /// (from the existing `ephpm_worker_request_wait_seconds` measurement)
    /// with no PHP execution value when the worker never responds, and the
    /// request produces the 3-span tree `http.request` →
    /// {`worker.queue_wait`, `php.execute`}.
    ///
    /// A zero-worker pool (stub-mode-safe: spawns no PHP threads) accepts
    /// the dispatch but never answers, so the inner worker timeout fires.
    #[tokio::test(start_paused = true)]
    async fn worker_mode_records_queue_wait_and_emits_span_tree() {
        enable_span_callsites();
        let tree = SpanTree::default();
        let subscriber = tracing_subscriber::registry().with(tree.clone());
        let _guard = tracing::subscriber::set_default(subscriber);

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.php"), b"<?php echo 1;").unwrap();
        let mut config = Config {
            server: ServerConfig {
                listen: "0.0.0.0:8080".to_string(),
                document_root: dir.path().to_path_buf(),
                index_files: vec!["index.php".to_string()],
                fallback: vec!["$uri".to_string(), "=404".to_string()],
                ..ServerConfig::default()
            },
            php: test_php_config(),
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };
        // Short request deadline so the never-answering pool becomes a 504
        // without waiting out the 300s default (paused clock auto-advances).
        config.server.timeouts.request = 1;
        let pool = crate::worker_pool::WorkerPool::spawn(
            dir.path().join("worker.php"),
            0, // zero workers: dispatch queues, nobody answers
            500,
            4,
            Duration::from_secs(30),
            Duration::from_secs(60),
            ephpm_config::AdmissionPolicy::Fifo,
        );
        let router = Router::new(&config, test_store(), None, None, None, None, Some(pool))
            .with_request_log(Some(Arc::new(crate::timeline::RequestLog::new(8))));
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();

        let req =
            Request::builder().method("GET").uri("/index.php").body(Empty::<Bytes>::new()).unwrap();
        let resp = router.handle(req, addr, false).await.unwrap();
        assert_eq!(resp.status(), StatusCode::GATEWAY_TIMEOUT);

        let entries = fetch_timeline(&router).await;
        assert_eq!(entries.len(), 1, "{entries:?}");
        assert_eq!(entries[0]["path"], "/index.php");
        assert_eq!(entries[0]["status"], 504);
        assert!(
            entries[0]["queue_wait_ms"].as_f64().unwrap() >= 0.0,
            "worker mode must record the dispatch-queue wait: {entries:?}"
        );
        assert!(
            entries[0]["php_ms"].is_null(),
            "a worker that never responded produced no execution measurement: {entries:?}"
        );

        let spans = tree.snapshot();
        let find = |name: &str| spans.iter().find(|(n, _)| n == name);
        let http = find("http.request").expect("http.request span must exist");
        assert_eq!(http.1, None, "http.request is the root span");
        assert_eq!(
            find("worker.queue_wait").expect("worker.queue_wait span must exist").1.as_deref(),
            Some("http.request")
        );
        assert_eq!(
            find("php.execute").expect("php.execute span must exist").1.as_deref(),
            Some("http.request")
        );
    }

    /// Per-request PHP dispatch goes through ePHPm's dedicated thread pool and
    /// returns its response — the stub 200 — proving the dispatch → execute →
    /// oneshot round-trip and the router wiring. Runs in stub mode:
    /// `PhpRuntime::init()` sets the stub-runtime flag so pool threads
    /// register and `execute()` returns the stub page. The timeline entry
    /// records both the (>= 0) dispatch-queue wait and the execution time,
    /// and the spans nest `php.execute` under `http.request`.
    #[tokio::test]
    async fn per_request_pool_dispatches_php_request() {
        enable_span_callsites();
        let tree = SpanTree::default();
        let subscriber = tracing_subscriber::registry().with(tree.clone());
        let _guard = tracing::subscriber::set_default(subscriber);

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.php"), b"<?php echo 1;").unwrap();
        let router = test_router(dir.path())
            .with_request_log(Some(Arc::new(crate::timeline::RequestLog::new(8))));
        assert!(router.fpm_pool().is_some(), "per-request mode must build the execution pool");

        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();
        let req =
            Request::builder().method("GET").uri("/index.php").body(Empty::<Bytes>::new()).unwrap();
        let resp = router.handle(req, addr, false).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "pool must return the stub PHP response");

        let entries = fetch_timeline(&router).await;
        assert_eq!(entries.len(), 1, "{entries:?}");
        assert_eq!(entries[0]["status"], 200);
        assert!(
            entries[0]["queue_wait_ms"].as_f64().unwrap() >= 0.0,
            "per-request mode records the dispatch-queue wait: {entries:?}"
        );
        assert!(
            entries[0]["php_ms"].as_f64().unwrap() >= 0.0,
            "per-request mode records the execution time: {entries:?}"
        );

        let spans = tree.snapshot();
        assert!(spans.iter().any(|(n, p)| n == "http.request" && p.is_none()), "{spans:?}");
        assert!(
            spans.iter().any(|(n, p)| n == "php.execute" && p.as_deref() == Some("http.request")),
            "{spans:?}"
        );

        // Drain retires the pool threads so the test leaves no live PHP context.
        if let Some(pool) = router.fpm_pool() {
            pool.drain();
        }
    }

    // ── Reserved /_ephpm/ namespace (issue #444) ─────────────────────────

    /// Drive one request through the full router and return `(status, body)`.
    async fn probe(router: &Router, method: &str, path: &str) -> (StatusCode, String) {
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();
        let req = Request::builder().method(method).uri(path).body(Empty::<Bytes>::new()).unwrap();
        let resp = router.handle(req, addr, false).await.unwrap();
        let status = resp.status();
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    /// The reservation, asserted against a router whose fallback chain sends
    /// every unmatched path to PHP (which is what worker mode *always* does and
    /// what `fallback = [..., "/index.php"]` does in fpm mode).
    ///
    /// Every endpoint in [`INTERNAL_ROUTES`] must be answered by the server,
    /// an unknown path in the namespace must get the server's own 404, and a
    /// non-GET must get 405 — none of them reaching the application. Callers
    /// pair this with a control request proving the catch-all really does reach
    /// PHP on this router, so "the app never saw it" means something.
    ///
    /// `expect_timeline` picks which of the two legal answers
    /// `/_ephpm/requests` must give.
    async fn assert_namespace_reserved(router: &Router, expect_timeline: bool) {
        for path in INTERNAL_ROUTES {
            let (status, body) = probe(router, "GET", path).await;
            assert!(
                !body.contains("no such ePHPm endpoint"),
                "{path} is listed in INTERNAL_ROUTES but nothing handles it"
            );
            match *path {
                "/_ephpm/health" => {
                    assert_eq!(status, StatusCode::OK, "{path}");
                    let doc: serde_json::Value =
                        serde_json::from_str(&body).expect("health serves JSON");
                    assert_eq!(doc["status"], "ok", "{path}: {body}");
                    // The AF_UNIX tenant-fence state is always present so a
                    // fleet can assert the on-by-default fence took.
                    assert!(
                        doc.get("unix_fence_active").is_some_and(serde_json::Value::is_boolean),
                        "{path}: {body}"
                    );
                    assert!(
                        doc.get("unix_fence_policy").is_some_and(serde_json::Value::is_string),
                        "{path}: {body}"
                    );
                }
                // 200 or 503 depending on whether a sibling test already
                // initialized the process-global stub runtime, and on whether
                // this router has a booted worker. Either way the answer is
                // ePHPm's readiness JSON, not the application's.
                "/_ephpm/ready" => {
                    assert!(body.starts_with(r#"{"status":"#), "{path}: {body}");
                }
                "/_ephpm/primary" => {
                    assert!(body.contains(r#""primary""#), "{path}: {body}");
                }
                "/_ephpm/requests" => {
                    if expect_timeline {
                        assert_eq!(status, StatusCode::OK, "{path}: {body}");
                        serde_json::from_str::<Vec<serde_json::Value>>(&body)
                            .expect("the timeline endpoint serves a JSON array");
                    } else {
                        // Issue #444: the disabled timeline must answer in
                        // ePHPm's voice, naming the knob. Falling through here
                        // is what handed a diagnostics endpoint to Laravel.
                        assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {body}");
                        assert!(body.contains("request_log"), "{path}: {body}");
                    }
                }
                // Snapshots are off on these routers: the server's own 404
                // naming the knob, for GET and POST alike (the method is only
                // judged once the feature is on and the caller authorised).
                KV_SNAPSHOT_ROUTE | KV_SNAPSHOT_LOAD_ROUTE => {
                    assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {body}");
                    assert!(body.contains("[kv.snapshot]"), "{path}: {body}");
                    let (status, body) = probe(router, "POST", path).await;
                    assert_eq!(status, StatusCode::NOT_FOUND, "POST {path}: {body}");
                    assert!(body.contains("[kv.snapshot]"), "POST {path}: {body}");
                }
                // Backups are off on these routers: the server's own 404
                // naming the knob; a POST is a plain 405 (read-only endpoint).
                DB_BACKUP_ROUTE => {
                    assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {body}");
                    assert!(body.contains("[db.sqlite.backup]"), "{path}: {body}");
                    let (status, _) = probe(router, "POST", path).await;
                    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "POST {path}");
                }
                // Cron is off on these routers: the server's own 404 naming the
                // knob; a POST is a plain 405 (read-only endpoint).
                CRON_ROUTE => {
                    assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {body}");
                    assert!(body.contains("[cron]"), "{path}: {body}");
                    let (status, _) = probe(router, "POST", path).await;
                    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "POST {path}");
                }
                other => panic!(
                    "INTERNAL_ROUTES gained {other} with no assertion here — pin what it must \
                     answer, in every mode, before shipping it"
                ),
            }
        }

        // Unknown paths in the namespace — including the bare prefix and a
        // suffix on a real endpoint — are the server's 404, not the app's.
        for path in ["/_ephpm/", "/_ephpm", "/_ephpm/nope", "/_ephpm/requests/x"] {
            let (status, body) = probe(router, "GET", path).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {body}");
            assert!(body.contains("no such ePHPm endpoint"), "{path}: {body}");
        }

        // The `/_ephpm/auth/…` carve-out (#487) reaches the middleware chain, but
        // with no auth module mounted (these routers have none) it must still NOT
        // fall through to the application — a `404`, never the worker/PHP
        // catch-all (which the control request proves reaches PHP as a `504`
        // here). The #444 reservation holds for the carve-out too.
        let (status, _) = probe(router, "GET", "/_ephpm/auth/github/callback").await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "/_ephpm/auth/* with no auth module mounted must 404, never reach the application"
        );

        // A health checker using HEAD/OPTIONS (HAProxy's `option httpchk`
        // default) gets the server's 405, never a verdict computed by the app.
        for method in ["HEAD", "POST", "OPTIONS"] {
            let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();
            let req = Request::builder()
                .method(method)
                .uri("/_ephpm/health")
                .body(Empty::<Bytes>::new())
                .unwrap();
            let resp = router.handle(req, addr, false).await.unwrap();
            assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED, "{method} /_ephpm/health");
            assert_eq!(
                resp.headers().get("allow").and_then(|v| v.to_str().ok()),
                Some("GET"),
                "{method} /_ephpm/health must advertise the allowed method"
            );
        }
    }

    /// Issue #487: the `/_ephpm/auth/…` carve-out delivers the request to the
    /// **request-phase middleware chain**, so the `github-auth` issuer's login
    /// and OAuth-callback endpoints (which default to this prefix) are
    /// reachable. Proven with a mounted builtin (`jwt`) standing in for the
    /// issuer: a tokenless `GET` to the callback path is answered by the
    /// middleware (`401 "missing bearer token"`), not the reserved-namespace
    /// `404`. Without the carve-out this path 404s before any middleware runs.
    /// (`github-auth`'s own callback handling is tested in its crate.)
    #[tokio::test]
    async fn auth_namespace_reaches_the_middleware_chain() {
        let dir = tempfile::tempdir().unwrap();
        let jwt = MiddlewareMount {
            library: "jwt".to_string(),
            match_pattern: None,
            order: 10,
            config: Some(serde_json::json!({ "secret": "s3cret" })),
        };
        let router = test_router(dir.path()).with_middleware_chain(Some(chain_with(vec![jwt])));
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();

        let req = Request::builder()
            .method("GET")
            .uri("/_ephpm/auth/github/callback?code=abc&state=xyz")
            .header("host", "example.test")
            .body(Empty::<Bytes>::new())
            .unwrap();
        let resp = router.handle(req, addr, false).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "the OAuth callback path must reach the middleware chain, not the reserved 404"
        );
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(
            &body[..],
            b"missing bearer token",
            "the answer is the middleware's, not the router's"
        );
    }

    /// **Worker mode** — the mode issue #444 was reported against. The
    /// framework owns every non-static path there, so a fall-through goes
    /// straight into the application; the reservation must hold anyway.
    ///
    /// A zero-worker pool (stub-mode-safe: spawns no PHP threads) accepts the
    /// dispatch but never answers, so anything that *did* reach PHP shows up
    /// unmistakably as the 504 the control request asserts.
    #[tokio::test(start_paused = true)]
    async fn internal_namespace_is_reserved_in_worker_mode() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.php"), b"<?php echo 1;").unwrap();
        let mut config = Config {
            server: ServerConfig {
                listen: "0.0.0.0:8080".to_string(),
                document_root: dir.path().to_path_buf(),
                index_files: vec!["index.php".to_string()],
                fallback: vec!["$uri".to_string(), "=404".to_string()],
                ..ServerConfig::default()
            },
            php: test_php_config(),
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };
        config.server.timeouts.request = 1;
        let pool = crate::worker_pool::WorkerPool::spawn(
            dir.path().join("worker.php"),
            0, // zero workers: dispatch queues, nobody answers
            500,
            4,
            Duration::from_secs(30),
            Duration::from_secs(60),
            ephpm_config::AdmissionPolicy::Fifo,
        );
        let router = Router::new(&config, test_store(), None, None, None, None, Some(pool))
            .with_request_log(Some(Arc::new(crate::timeline::RequestLog::new(8))));

        // Control: worker mode really does hand every unmatched path to the
        // app, so "the app never saw /_ephpm/*" is a claim with teeth.
        let (status, _) = probe(&router, "GET", "/nothing/here").await;
        assert_eq!(
            status,
            StatusCode::GATEWAY_TIMEOUT,
            "worker mode must dispatch an unmatched path to the app"
        );

        assert_namespace_reserved(&router, true).await;
    }

    /// Worker mode with the timeline **off** — the exact shape of the #444
    /// report. `/_ephpm/requests` must answer 404 in ePHPm's voice rather than
    /// fall through and let the framework produce a 404 of its own, which is
    /// indistinguishable from "the endpoint does not exist".
    #[tokio::test(start_paused = true)]
    async fn disabled_timeline_endpoint_is_not_handed_to_the_app_in_worker_mode() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.php"), b"<?php echo 1;").unwrap();
        let mut config = Config {
            server: ServerConfig {
                listen: "0.0.0.0:8080".to_string(),
                document_root: dir.path().to_path_buf(),
                index_files: vec!["index.php".to_string()],
                fallback: vec!["$uri".to_string(), "=404".to_string()],
                ..ServerConfig::default()
            },
            php: test_php_config(),
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };
        config.server.timeouts.request = 1;
        let pool = crate::worker_pool::WorkerPool::spawn(
            dir.path().join("worker.php"),
            0,
            500,
            4,
            Duration::from_secs(30),
            Duration::from_secs(60),
            ephpm_config::AdmissionPolicy::Fifo,
        );
        // No `with_request_log`: the serve-mode default, timeline disabled.
        let router = Router::new(&config, test_store(), None, None, None, None, Some(pool));

        let (status, body) = probe(&router, "GET", "/_ephpm/requests").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_ne!(
            status,
            StatusCode::GATEWAY_TIMEOUT,
            "the disabled timeline endpoint must not be dispatched to the worker"
        );
        assert!(
            body.contains("request timeline is disabled") && body.contains("request_log"),
            "the 404 must name the knob that turns it on: {body}"
        );

        assert_namespace_reserved(&router, false).await;
    }

    /// **Per-request mode** with a catch-all fallback: `test_router`'s chain
    /// ends in `/index.php`, so an unmatched path runs PHP through the
    /// dedicated execution pool here exactly as it would in a
    /// WordPress/Laravel deploy — and the reservation still holds.
    #[tokio::test]
    async fn internal_namespace_is_reserved_in_per_request_mode() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.php"), b"<?php echo 1;").unwrap();
        let router = test_router(dir.path())
            .with_request_log(Some(Arc::new(crate::timeline::RequestLog::new(8))));
        assert!(router.fpm_pool().is_some(), "per-request mode must build the execution pool");

        // Control: the catch-all fallback dispatches through the pool (stub
        // runtime, so a deterministic 200).
        let (status, _) = probe(&router, "GET", "/nothing/here").await;
        assert_eq!(status, StatusCode::OK, "the pool must return the stub PHP response");

        assert_namespace_reserved(&router, true).await;

        // Drain retires the pool threads so the test leaves no live PHP context.
        if let Some(pool) = router.fpm_pool() {
            pool.drain();
        }
    }

    /// The Prometheus endpoint is deliberately *not* in the reserved namespace:
    /// its path is operator-chosen and defaults outside it. Two things must
    /// hold — an operator who points it INTO the namespace still gets metrics
    /// (the metrics check runs first), and the reservation does not quietly
    /// claim `/metrics` for the server when metrics are off.
    #[tokio::test]
    async fn metrics_path_inside_the_namespace_still_serves_metrics() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.php"), b"<?php echo 1;").unwrap();
        let mut config = Config {
            server: ServerConfig {
                listen: "0.0.0.0:8080".to_string(),
                document_root: dir.path().to_path_buf(),
                index_files: vec!["index.php".to_string()],
                fallback: vec!["$uri".to_string(), "=404".to_string()],
                ..ServerConfig::default()
            },
            php: test_php_config(),
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };
        config.server.metrics.enabled = true;
        config.server.metrics.path = "/_ephpm/metrics".to_string();

        // A local recorder handle — `metrics::init()` installs a *global*
        // recorder and would fight whichever sibling test got there first.
        let handle =
            metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder().handle();
        let router = Router::new(&config, test_store(), None, Some(handle), None, None, None);

        let (status, body) = probe(&router, "GET", "/_ephpm/metrics").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            !body.contains("no such ePHPm endpoint"),
            "the namespace 404 must not shadow an operator-configured metrics path: {body}"
        );
        assert!(
            !INTERNAL_ROUTES.contains(&"/metrics"),
            "the default metrics path stays outside the reserved list — an app may own it"
        );
    }

    // ── Internal-endpoint access policy (crate::internal_access) ─────────

    /// A metrics-enabled router over an empty docroot, with `tweak` applied
    /// to the config first.
    fn access_router(tweak: impl FnOnce(&mut Config)) -> (tempfile::TempDir, Router) {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config {
            server: ServerConfig {
                listen: "0.0.0.0:8080".to_string(),
                document_root: dir.path().to_path_buf(),
                index_files: vec!["index.php".to_string()],
                fallback: vec!["$uri".to_string(), "=404".to_string()],
                ..ServerConfig::default()
            },
            php: test_php_config(),
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };
        config.server.metrics.enabled = true;
        tweak(&mut config);
        // Local recorder handle: `metrics::init()` would install a global one.
        let handle =
            metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder().handle();
        let router = Router::new(&config, test_store(), None, Some(handle), None, None, None)
            .with_request_log(Some(Arc::new(crate::timeline::RequestLog::new(8))));
        (dir, router)
    }

    /// GET `path` from the TCP peer `peer` with extra request headers.
    async fn probe_from(
        router: &Router,
        path: &str,
        peer: &str,
        headers: &[(&str, &str)],
    ) -> (StatusCode, String) {
        let addr: SocketAddr = format!("{peer}:4321").parse().unwrap();
        let mut builder = Request::builder().method("GET").uri(path);
        for (k, v) in headers {
            builder = builder.header(*k, *v);
        }
        let resp = router.handle(builder.body(Empty::<Bytes>::new()).unwrap(), addr, false).await;
        let resp = resp.unwrap();
        let status = resp.status();
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    /// The upgrade guarantee: with no access config, `/metrics` answers every
    /// client on a single-site node, exactly as before the ACL existed.
    #[tokio::test]
    async fn metrics_is_open_by_default_on_a_single_site_node() {
        let (_dir, router) = access_router(|_| {});
        for peer in ["127.0.0.1", "10.0.0.5", "203.0.113.9"] {
            let (status, body) = probe_from(&router, "/metrics", peer, &[]).await;
            assert_eq!(status, StatusCode::OK, "{peer}: {body}");
        }
        let (status, _) =
            probe_from(&router, "/metrics", "127.0.0.1", &[("x-forwarded-for", "198.51.100.4")])
                .await;
        assert_eq!(status, StatusCode::OK, "no ACL configured: forwarded requests are served");
    }

    /// The IP ACL: allow restricts, deny wins, and with an ACL configured a
    /// same-host reverse proxy (loopback peer, not trusted) cannot launder an
    /// internet client.
    #[tokio::test]
    async fn metrics_acl_allow_deny_and_forwarded_laundering() {
        let (_dir, router) = access_router(|c| {
            c.server.metrics.allow = vec!["127.0.0.0/8".to_string(), "10.0.0.0/8".to_string()];
            c.server.metrics.deny = vec!["10.9.0.0/16".to_string()];
        });
        let (status, body) = probe_from(&router, "/metrics", "203.0.113.9", &[]).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert!(body.contains("[server.metrics]"), "the denial names the knob: {body}");
        let (status, _) = probe_from(&router, "/metrics", "10.0.0.5", &[]).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = probe_from(&router, "/metrics", "10.9.0.5", &[]).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "deny wins over allow");
        let (status, _) =
            probe_from(&router, "/metrics", "127.0.0.1", &[("x-forwarded-for", "198.51.100.4")])
                .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "untrusted forwarder must not launder");
    }

    /// With `trusted_proxies`, the resolved client address decides — the
    /// same address PHP sees as `REMOTE_ADDR`.
    #[tokio::test]
    async fn metrics_access_uses_the_trusted_proxy_resolved_address() {
        let (_dir, router) = access_router(|c| {
            c.server.security.get_or_insert_default().trusted_proxies =
                vec!["127.0.0.1/32".to_string()];
            c.server.metrics.allow = vec!["10.0.0.0/8".to_string()];
        });
        let (status, _) =
            probe_from(&router, "/metrics", "127.0.0.1", &[("x-forwarded-for", "198.51.100.4")])
                .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "public client behind a trusted proxy");
        let (status, _) =
            probe_from(&router, "/metrics", "127.0.0.1", &[("x-forwarded-for", "10.1.1.1")]).await;
        assert_eq!(status, StatusCode::OK, "allowed client behind a trusted proxy");

        // A proxy that appends its own `X-Forwarded-For` line (HAProxy
        // `option forwardfor`) after the client's spoofed one: every line is
        // read in order, so the proxy-appended real client decides.
        let (status, _) = probe_from(
            &router,
            "/metrics",
            "127.0.0.1",
            &[("x-forwarded-for", "10.0.0.1"), ("x-forwarded-for", "198.51.100.4")],
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "a spoofed first XFF line must not decide");
    }

    /// Under an ACL that admits the trusted proxy's own address, a relayed
    /// request whose client cannot be resolved from `X-Forwarded-For` must
    /// not fall back to that address.
    #[tokio::test]
    async fn metrics_acl_refuses_unresolvable_forwarding_from_a_trusted_proxy() {
        let (_dir, router) = access_router(|c| {
            c.server.security.get_or_insert_default().trusted_proxies =
                vec!["127.0.0.1/32".to_string()];
            c.server.metrics.allow = vec!["127.0.0.0/8".to_string(), "10.0.0.0/8".to_string()];
        });
        let (status, _) = probe_from(&router, "/metrics", "127.0.0.1", &[]).await;
        assert_eq!(status, StatusCode::OK, "control: the proxy host itself, not relaying");
        let (status, _) =
            probe_from(&router, "/metrics", "127.0.0.1", &[("x-forwarded-for", "10.1.1.1")]).await;
        assert_eq!(status, StatusCode::OK, "control: resolvable allowed client");

        // A trusted proxy that names the client only in `X-Real-IP` or
        // `Forwarded` (which ePHPm does not resolve) would otherwise leave the
        // proxy's own address to decide: unknown origin, refused.
        for name in ["x-real-ip", "forwarded"] {
            let (status, _) =
                probe_from(&router, "/metrics", "127.0.0.1", &[(name, "198.51.100.4")]).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{name} from a trusted proxy");
        }

        // An unparseable rightmost entry (`ip:port`) stops the walk instead of
        // skipping to the client-supplied entries on its left.
        let (status, _) = probe_from(
            &router,
            "/metrics",
            "127.0.0.1",
            &[("x-forwarded-for", "10.0.0.1, 198.51.100.4:5678")],
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "unparseable XFF entry");
    }

    #[tokio::test]
    async fn metrics_token() {
        let (_dir, router) = access_router(|c| {
            c.server.metrics.token = Some("scrape-token-123".to_string());
        });
        let (status, _) = probe_from(&router, "/metrics", "203.0.113.9", &[]).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) =
            probe_from(&router, "/metrics", "203.0.113.9", &[("authorization", "Bearer wrong")])
                .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, body) = probe_from(
            &router,
            "/metrics",
            "203.0.113.9",
            &[("authorization", "Bearer scrape-token-123")],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    /// Multi-site: every tenant's PHP is on loopback, so without a credential
    /// both data endpoints are refused for everyone — loopback included — and
    /// the 403 names the setting. A token restores access. `ephpm dev` lifts
    /// the requirement. Probes are never affected.
    #[tokio::test]
    async fn multi_site_requires_a_token_for_metrics_and_the_timeline() {
        let sites = tempfile::tempdir().unwrap();
        let sites_path = sites.path().to_path_buf();
        let (_dir, router) = access_router(|c| c.server.sites_dir = Some(sites_path.clone()));
        for path in ["/metrics", "/_ephpm/requests"] {
            let (status, body) = probe_from(&router, path, "127.0.0.1", &[]).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {body}");
            assert!(body.contains("token"), "{path}: names the setting: {body}");
        }
        for path in ["/_ephpm/health", "/_ephpm/primary"] {
            let (status, _) = probe_from(&router, path, "203.0.113.9", &[]).await;
            assert_eq!(status, StatusCode::OK, "{path} stays open on multi-site");
        }

        let (_dir, router) = access_router(|c| {
            c.server.sites_dir = Some(sites_path.clone());
            c.server.metrics.token = Some("m-token".to_string());
            c.server.diagnostics.token = Some("d-token".to_string());
        });
        let (status, _) =
            probe_from(&router, "/metrics", "127.0.0.1", &[("authorization", "Bearer m-token")])
                .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = probe_from(
            &router,
            "/_ephpm/requests",
            "127.0.0.1",
            &[("authorization", "Bearer d-token")],
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let (_dir, router) = access_router(|c| c.server.sites_dir = Some(sites_path.clone()));
        let router = router.with_dev_mode_access(true);
        let (status, _) = probe_from(&router, "/_ephpm/requests", "127.0.0.1", &[]).await;
        assert_eq!(status, StatusCode::OK, "ephpm dev keeps the dashboard working");
    }

    /// `/_ephpm/requests` follows its own ACL/token; the probes a load
    /// balancer or kubelet hits with no credentials stay open.
    #[tokio::test]
    async fn request_timeline_is_gated_but_probes_stay_open() {
        let (_dir, router) =
            access_router(|c| c.server.diagnostics.allow = vec!["10.0.0.0/8".to_string()]);
        let (status, body) = probe_from(&router, "/_ephpm/requests", "203.0.113.9", &[]).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert!(body.contains("[server.diagnostics]"), "{body}");
        let (status, _) = probe_from(&router, "/_ephpm/requests", "10.0.0.5", &[]).await;
        assert_eq!(status, StatusCode::OK);
        for path in ["/_ephpm/health", "/_ephpm/primary"] {
            let (status, body) = probe_from(&router, path, "203.0.113.9", &[]).await;
            assert_eq!(status, StatusCode::OK, "{path} must answer a public LB: {body}");
        }

        let (_dir, router) =
            access_router(|c| c.server.diagnostics.token = Some("diag-token".to_string()));
        let (status, _) = probe_from(&router, "/_ephpm/requests", "127.0.0.1", &[]).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) = probe_from(
            &router,
            "/_ephpm/requests",
            "127.0.0.1",
            &[("authorization", "Bearer diag-token")],
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = probe_from(&router, "/_ephpm/health", "127.0.0.1", &[]).await;
        assert_eq!(status, StatusCode::OK, "the token never gates a probe");
    }

    /// With `[server.metrics] listen`, the main listener stops answering the
    /// metrics path (it becomes an application path) and `/_ephpm/requests`
    /// (404 naming the knob); the dedicated handler serves both. Probes stay
    /// on the main listener.
    #[tokio::test]
    async fn separate_listener_moves_metrics_and_timeline_off_the_main_listener() {
        let (_dir, router) =
            access_router(|c| c.server.metrics.listen = Some("127.0.0.1:9100".to_string()));
        let (status, body) = probe_from(&router, "/metrics", "127.0.0.1", &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "falls through to the (empty) app: {body}");
        assert!(!body.contains("ephpm_"), "no metrics on the main listener: {body}");
        let (status, body) = probe_from(&router, "/_ephpm/requests", "127.0.0.1", &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(body.contains("[server.metrics] listen"), "{body}");
        let (status, _) = probe_from(&router, "/_ephpm/health", "127.0.0.1", &[]).await;
        assert_eq!(status, StatusCode::OK);

        let peer: SocketAddr = "127.0.0.1:5555".parse().unwrap();
        let get = |path: &str| Request::builder().uri(path).body(Empty::<Bytes>::new()).unwrap();
        let resp = router.handle_metrics_listener(get("/metrics"), peer, false, false).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let resp =
            router.handle_metrics_listener(get("/_ephpm/requests"), peer, false, false).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let resp = router.handle_metrics_listener(get("/_ephpm/health"), peer, false, false).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "probes are not on the metrics listener");
        let resp = router.handle_metrics_listener(get("/index.php"), peer, false, false).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    /// On the metrics listener, a verified client certificate is the
    /// multi-site credential.
    #[tokio::test]
    async fn mtls_on_the_metrics_listener_satisfies_the_multi_site_requirement() {
        let sites = tempfile::tempdir().unwrap();
        let sites_path = sites.path().to_path_buf();
        let (_dir, router) = access_router(|c| {
            c.server.sites_dir = Some(sites_path.clone());
            c.server.metrics.listen = Some("127.0.0.1:9100".to_string());
        });
        let peer: SocketAddr = "127.0.0.1:5555".parse().unwrap();
        let req = || Request::builder().uri("/metrics").body(Empty::<Bytes>::new()).unwrap();
        assert_eq!(
            router.handle_metrics_listener(req(), peer, true, false).await.status(),
            StatusCode::FORBIDDEN,
            "TLS without a verified client certificate is not a credential"
        );
        assert_eq!(
            router.handle_metrics_listener(req(), peer, true, true).await.status(),
            StatusCode::OK
        );
    }

    // ── KV snapshot controls (`/_ephpm/kv/snapshot[/load]`) ─────────────

    const SNAP_TOKEN: &str = "snap-diag-token";
    const SNAP_KV_SECRET: &str = "router-snapshot-test-secret";

    /// A router with warm-restart snapshots on (local mode, under a temp
    /// dir) and one key in the store, plus whatever `tweak` adds.
    fn snapshot_router(
        tweak: impl FnOnce(&mut Config),
    ) -> (
        tempfile::TempDir,
        tempfile::TempDir,
        Router,
        Arc<crate::kv_snapshot::KvSnapshotService>,
        Arc<Store>,
    ) {
        let snap_dir = tempfile::tempdir().unwrap();
        let (dir, router) = access_router(tweak);
        // The service reads only `[kv] secret` and `[kv.snapshot]`.
        let snap_config: Config = toml::from_str(&format!(
            "[kv]\nsecret = \"{SNAP_KV_SECRET}\"\n[kv.snapshot]\nmode = \"local\"\npath = {:?}\n",
            snap_dir.path().to_string_lossy()
        ))
        .unwrap();
        let store = test_store();
        store.set("live".into(), b"v1".to_vec(), None);
        let svc = crate::kv_snapshot::KvSnapshotService::from_config(
            &snap_config,
            Arc::clone(&store),
            None,
            None,
            false,
        )
        .unwrap()
        .expect("snapshots on");
        let router = router.with_kv_snapshot(Some(Arc::clone(&svc)));
        (dir, snap_dir, router, svc, store)
    }

    /// `method path` on the main listener from `peer` with extra headers.
    async fn call_from(
        router: &Router,
        method: &str,
        path: &str,
        peer: &str,
        headers: &[(&str, &str)],
    ) -> (StatusCode, String) {
        let addr: SocketAddr = format!("{peer}:4321").parse().unwrap();
        let mut builder = Request::builder().method(method).uri(path);
        for (k, v) in headers {
            builder = builder.header(*k, *v);
        }
        let resp = router.handle(builder.body(Empty::<Bytes>::new()).unwrap(), addr, false).await;
        let resp = resp.unwrap();
        let status = resp.status();
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    /// The v0.13.0 audit's S1: on a single-site node with no
    /// `[server.diagnostics]` config, the read-only status stays open (like
    /// `/_ephpm/requests`), but the state-changing `POST`s are refused — fail
    /// closed, naming the token — instead of letting any client roll the
    /// store back or force full-store writes.
    #[tokio::test]
    async fn snapshot_posts_are_refused_without_a_credential_on_a_single_site_node() {
        let (_d, _s, router, svc, store) = snapshot_router(|_| {});
        let (status, body) = call_from(&router, "GET", KV_SNAPSHOT_ROUTE, "203.0.113.9", &[]).await;
        assert_eq!(status, StatusCode::OK, "status stays gated like /_ephpm/requests: {body}");

        for (method, path) in [
            ("POST", KV_SNAPSHOT_ROUTE),
            ("POST", KV_SNAPSHOT_LOAD_ROUTE),
            // Any other method is judged by the write gate too, so an
            // unauthorised caller learns nothing from a 405.
            ("PUT", KV_SNAPSHOT_ROUTE),
            ("GET", KV_SNAPSHOT_LOAD_ROUTE),
        ] {
            for peer in ["127.0.0.1", "203.0.113.9"] {
                let (status, body) = call_from(&router, method, path, peer, &[]).await;
                assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path} from {peer}: {body}");
                assert!(body.contains("[server.diagnostics] token"), "{body}");
                assert!(body.contains("on every node"), "{body}");
            }
        }
        assert!(!svc.file().exists(), "a refused save wrote nothing");
        assert_eq!(store.get("live").as_deref(), Some(&b"v1"[..]));
    }

    /// Multi-site with no credential: everything on the snapshot paths is
    /// refused, status included (the existing multi-site rule).
    #[tokio::test]
    async fn snapshot_endpoints_are_refused_without_a_credential_on_a_multi_site_node() {
        let sites = tempfile::tempdir().unwrap();
        let sites_path = sites.path().to_path_buf();
        let (_d, _s, router, _svc, _store) =
            snapshot_router(|c| c.server.sites_dir = Some(sites_path.clone()));
        for (method, path) in [
            ("GET", KV_SNAPSHOT_ROUTE),
            ("POST", KV_SNAPSHOT_ROUTE),
            ("POST", KV_SNAPSHOT_LOAD_ROUTE),
        ] {
            let (status, body) = call_from(&router, method, path, "127.0.0.1", &[]).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}: {body}");
        }
    }

    /// With the token configured the controls work — and only with it, on a
    /// single-site and a multi-site node alike. A tenant's own derived
    /// credential (the `DB_PASSWORD` / KV password every site's PHP is
    /// handed) is not the diagnostics token and is refused.
    #[tokio::test]
    async fn snapshot_posts_work_with_the_token_and_refuse_tenant_credentials() {
        let sites = tempfile::tempdir().unwrap();
        let sites_path = sites.path().to_path_buf();
        for multi_site in [false, true] {
            let (_d, _s, router, svc, store) = snapshot_router(|c| {
                c.server.diagnostics.token = Some(SNAP_TOKEN.to_string());
                if multi_site {
                    c.server.sites_dir = Some(sites_path.clone());
                }
            });
            let auth = format!("Bearer {SNAP_TOKEN}");
            let tenant = format!(
                "Bearer {}",
                ephpm_kv::auth::derive_site_password(SNAP_KV_SECRET, "tenant-a.example")
            );
            for headers in [vec![], vec![("authorization", tenant.as_str())]] {
                for path in [KV_SNAPSHOT_ROUTE, KV_SNAPSHOT_LOAD_ROUTE] {
                    let (status, body) =
                        call_from(&router, "POST", path, "127.0.0.1", &headers).await;
                    assert_eq!(
                        status,
                        StatusCode::UNAUTHORIZED,
                        "multi_site={multi_site} {path} {headers:?}: {body}"
                    );
                }
            }
            assert!(!svc.file().exists(), "multi_site={multi_site}: nothing saved yet");

            let (status, body) = call_from(
                &router,
                "POST",
                KV_SNAPSHOT_ROUTE,
                "127.0.0.1",
                &[("authorization", &auth)],
            )
            .await;
            assert_eq!(status, StatusCode::OK, "multi_site={multi_site}: {body}");
            assert!(svc.file().exists(), "multi_site={multi_site}: the save wrote the file");

            // The load really is a write: it rolls a newer value back.
            store.set("live".into(), b"v2".to_vec(), None);
            let (status, body) = call_from(
                &router,
                "POST",
                KV_SNAPSHOT_LOAD_ROUTE,
                "127.0.0.1",
                &[("authorization", &auth)],
            )
            .await;
            assert_eq!(status, StatusCode::OK, "multi_site={multi_site}: {body}");
            assert_eq!(store.get("live").as_deref(), Some(&b"v1"[..]));

            let (status, _) = call_from(
                &router,
                "GET",
                KV_SNAPSHOT_ROUTE,
                "127.0.0.1",
                &[("authorization", &auth)],
            )
            .await;
            assert_eq!(status, StatusCode::OK);
        }
    }

    /// The `[server.diagnostics]` IP ACL still applies on top of the token.
    #[tokio::test]
    async fn snapshot_posts_honour_the_diagnostics_acl() {
        let (_d, _s, router, _svc, _store) = snapshot_router(|c| {
            c.server.diagnostics.token = Some(SNAP_TOKEN.to_string());
            c.server.diagnostics.allow = vec!["10.0.0.0/8".to_string()];
        });
        let auth = format!("Bearer {SNAP_TOKEN}");
        let (status, body) = call_from(
            &router,
            "POST",
            KV_SNAPSHOT_ROUTE,
            "203.0.113.9",
            &[("authorization", &auth)],
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        let (status, body) =
            call_from(&router, "POST", KV_SNAPSHOT_ROUTE, "10.1.2.3", &[("authorization", &auth)])
                .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    /// `ephpm dev` lifts the multi-site requirement for the read endpoints;
    /// it must not lift the write gate.
    #[tokio::test]
    async fn dev_mode_does_not_lift_the_snapshot_write_gate() {
        let (_d, _s, router, _svc, _store) = snapshot_router(|_| {});
        let router = router.with_dev_mode_access(true);
        let (status, body) = call_from(&router, "POST", KV_SNAPSHOT_ROUTE, "127.0.0.1", &[]).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    }

    /// With `[server.metrics] listen` the controls move with the other
    /// diagnostics: the main listener answers 404 naming the knob for every
    /// method, the metrics listener serves them — a verified mTLS client
    /// certificate counts as the credential there.
    #[tokio::test]
    async fn snapshot_controls_follow_the_metrics_listener() {
        let (_d, _s, router, svc, _store) =
            snapshot_router(|c| c.server.metrics.listen = Some("127.0.0.1:9100".to_string()));
        for method in ["GET", "POST"] {
            for path in [KV_SNAPSHOT_ROUTE, KV_SNAPSHOT_LOAD_ROUTE] {
                let (status, body) = call_from(&router, method, path, "127.0.0.1", &[]).await;
                assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}: {body}");
                assert!(body.contains("[server.metrics] listen"), "{body}");
            }
        }

        let peer: SocketAddr = "127.0.0.1:5555".parse().unwrap();
        let req = |method: &str, path: &str| {
            Request::builder().method(method).uri(path).body(Empty::<Bytes>::new()).unwrap()
        };
        let resp =
            router.handle_metrics_listener(req("GET", KV_SNAPSHOT_ROUTE), peer, false, false).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let resp = router
            .handle_metrics_listener(req("POST", KV_SNAPSHOT_ROUTE), peer, false, false)
            .await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "plain HTTP, no token");
        let resp =
            router.handle_metrics_listener(req("POST", KV_SNAPSHOT_ROUTE), peer, true, false).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "TLS without a client cert");
        assert!(!svc.file().exists());
        let resp =
            router.handle_metrics_listener(req("POST", KV_SNAPSHOT_ROUTE), peer, true, true).await;
        assert_eq!(resp.status(), StatusCode::OK, "a verified client certificate is a credential");
        assert!(svc.file().exists());
    }

    // ── Load shedding (`[php] overload`, issue #301) ────────────────────

    /// A router whose execution pool has exactly one thread and one dispatch
    /// queue slot, with the requested shed policy — so "the thread is held and
    /// the queue is full" == "the server is saturated", deterministically.
    fn shed_router(dir: &Path, policy: ephpm_config::OverloadPolicy, shed_after_ms: u64) -> Router {
        ephpm_php::PhpRuntime::init().expect("stub runtime init");
        let mut config = Config {
            server: ServerConfig {
                listen: "0.0.0.0:8080".to_string(),
                document_root: dir.to_path_buf(),
                index_files: vec!["index.php".to_string()],
                fallback: vec!["$uri".to_string(), "=404".to_string()],
                ..ServerConfig::default()
            },
            php: test_php_config(),
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };
        config.php.concurrency = 1;
        config.php.queue_depth = 1;
        config.php.overload = Some(policy);
        config.php.shed_after_ms = shed_after_ms;
        Router::new(&config, test_store(), None, None, None, None, None)
    }

    fn php_request() -> Request<Empty<Bytes>> {
        Request::builder().method("GET").uri("/index.php").body(Empty::<Bytes>::new()).unwrap()
    }

    /// Saturate the router's 1-thread/1-slot pool: park a blocking job on the
    /// only thread (released when the returned sender drops) and fill the
    /// single queue slot behind it. Waits for the pool thread to register
    /// first so the occupancy is deterministic.
    async fn saturate_pool(router: &Router) -> std::sync::mpsc::Sender<()> {
        let pool = router.fpm_pool().expect("per-request mode builds the pool");
        for _ in 0..400 {
            if pool.ready_count() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(pool.ready_count(), 1, "the pool thread must register");

        let (unblock_tx, unblock_rx) = std::sync::mpsc::channel::<()>();
        let _busy = pool
            .dispatch(Box::new(move || {
                // Parks the only pool thread until the test drops the sender.
                let _ = unblock_rx.recv();
                Err(ephpm_php::PhpError::ExecutionFailed("blocker done".into()))
            }))
            .await
            .expect("blocker dispatch fits");
        // Wait until the thread has PULLED the blocker (queue empties), then
        // fill the freed queue slot so the next arrival finds it full. This
        // MUST succeed: callers that assert 503-vs-queue behaviour would fail
        // loudly on an unsaturated pool, but the static-file-starvation test
        // would pass vacuously (static never touches the pool either way), so
        // a silently non-saturating helper is exactly the weakening it exists
        // to prevent.
        let mut filled = false;
        for _ in 0..400 {
            if pool
                .try_dispatch(
                    Box::new(|| Err(ephpm_php::PhpError::ExecutionFailed("filler".into()))),
                    Duration::ZERO,
                )
                .await
                .is_ok()
            {
                filled = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            filled,
            "saturate_pool: the queue-slot filler was never accepted — the pool \
                 was not saturated and every caller's premise is void"
        );
        unblock_tx
    }

    /// The #301 fix: with the pool thread busy and the dispatch queue full, an
    /// arriving PHP request is answered `503` + `Retry-After` immediately
    /// instead of queueing until the client gives up.
    #[tokio::test]
    async fn shed_policy_rejects_when_the_dispatch_queue_is_full() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.php"), b"<?php echo 1;").unwrap();
        let router = shed_router(dir.path(), ephpm_config::OverloadPolicy::Shed, 0);
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();

        let held = saturate_pool(&router).await;

        let resp = router.handle(php_request(), addr, false).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "a saturated server must answer, not queue"
        );
        assert_eq!(
            resp.headers().get(hyper::header::RETRY_AFTER).and_then(|v| v.to_str().ok()),
            Some("1"),
            "an overload shed must tell the client when to come back"
        );

        // Releasing the blocker restores normal service — shedding is transient
        // admission control, not a latched failure state.
        drop(held);
        for _ in 0..400 {
            let resp = router.handle(php_request(), addr, false).await.unwrap();
            if resp.status() != StatusCode::SERVICE_UNAVAILABLE {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let resp = router.handle(php_request(), addr, false).await.unwrap();
        assert_ne!(
            resp.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "the server must recover once slots free up"
        );

        if let Some(pool) = router.fpm_pool() {
            pool.drain();
        }
    }

    /// `shed_after_ms` is a grace window: a slot that frees up inside it is used
    /// rather than shed, so a microburst does not turn into 503s.
    #[tokio::test]
    async fn shed_after_ms_grace_admits_a_slot_that_frees_up() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.php"), b"<?php echo 1;").unwrap();
        let router = shed_router(dir.path(), ephpm_config::OverloadPolicy::Shed, 2_000);
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();

        let held = saturate_pool(&router).await;
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            drop(held);
        });

        let resp = router.handle(php_request(), addr, false).await.unwrap();
        assert_ne!(
            resp.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "a slot freed inside the grace window must be used, not shed"
        );

        if let Some(pool) = router.fpm_pool() {
            pool.drain();
        }
    }

    /// The default policy is unchanged: `wait` still queues. Proven by the
    /// request completing only *after* the blocker is released — under `shed`
    /// the same setup returns 503 immediately (test above).
    #[tokio::test]
    async fn wait_policy_queues_instead_of_shedding() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.php"), b"<?php echo 1;").unwrap();
        let router = shed_router(dir.path(), ephpm_config::OverloadPolicy::Wait, 0);
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();

        let held = saturate_pool(&router).await;

        let pool = router.fpm_pool();
        let handle = tokio::spawn(async move { router.handle(php_request(), addr, false).await });
        // Still queued after a beat — `wait` does not answer a saturated server.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!handle.is_finished(), "the wait policy must queue, not shed");

        drop(held);
        let resp = handle.await.unwrap().unwrap();
        assert_ne!(resp.status(), StatusCode::SERVICE_UNAVAILABLE, "the queued request is served");

        if let Some(pool) = pool {
            pool.drain();
        }
    }

    /// Capping PHP execution must not cap anything else: the PHP pool is a
    /// dedicated set of OS threads, separate from tokio's blocking pool, so a
    /// slow PHP script can never starve static-file serving. Proven by
    /// saturating the 1-thread/1-slot pool (thread parked on a blocker, queue
    /// full) and serving a static file straight through — the property the old
    /// `[php] workers` semaphore documented, preserved by construction in the
    /// pool engine.
    #[tokio::test]
    async fn saturated_php_pool_does_not_starve_static_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.php"), b"<?php echo 1;").unwrap();
        std::fs::write(dir.path().join("style.css"), b"body{}").unwrap();
        let router = shed_router(dir.path(), ephpm_config::OverloadPolicy::Wait, 0);
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();

        let held = saturate_pool(&router).await;

        // With every PHP execution slot and queue slot occupied, a static file
        // must still be served immediately — bounded, not "eventually".
        let req =
            Request::builder().method("GET").uri("/style.css").body(Empty::<Bytes>::new()).unwrap();
        let resp = tokio::time::timeout(Duration::from_secs(5), router.handle(req, addr, false))
            .await
            .expect("static serving must not block behind a saturated PHP pool")
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "static files bypass the PHP pool entirely");

        drop(held);
        if let Some(pool) = router.fpm_pool() {
            pool.drain();
        }
    }

    fn test_router_with_404(dir: &Path) -> Router {
        let config = Config {
            server: ServerConfig {
                listen: "0.0.0.0:8080".to_string(),
                document_root: dir.to_path_buf(),
                index_files: vec!["index.php".to_string(), "index.html".to_string()],
                fallback: vec!["$uri".to_string(), "$uri/".to_string(), "=404".to_string()],
                ..ServerConfig::default()
            },
            php: test_php_config(),
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };
        Router::new(&config, test_store(), None, None, None, None, None)
    }

    #[allow(dead_code)]
    fn test_router_with_store(dir: &Path, store: Arc<Store>) -> Router {
        let mut config = Config {
            server: ServerConfig {
                listen: "0.0.0.0:8080".to_string(),
                document_root: dir.to_path_buf(),
                index_files: vec!["index.php".to_string(), "index.html".to_string()],
                fallback: vec![
                    "$uri".to_string(),
                    "$uri/".to_string(),
                    "/index.php?$query_string".to_string(),
                ],
                ..ServerConfig::default()
            },
            php: test_php_config(),
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };
        config.server.static_files.etag = true;
        // Only the PHP-linked ETag-cache tests use this router, and the cache
        // is off by default — without this they exercise nothing.
        config.server.php_etag_cache.enabled = true;
        Router::new(&config, store, None, None, None, None, None)
    }

    fn default_compression() -> CompressionSettings {
        CompressionSettings {
            enabled: true,
            level: 1,
            min_size: 1024,
            streaming: StreamingCompression::Off,
        }
    }

    /// Test helper: call resolve_fallback with the router's own defaults.
    fn resolve_fb(router: &Router, uri: &str, qs: &str) -> Resolved {
        router.resolve_fallback(
            uri,
            qs,
            &router.document_root,
            &router.index_files,
            &router.fallback,
        )
    }

    // ── fallback resolution ─────────────────────────────────────────

    #[test]
    fn test_existing_file_matches_uri() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("style.css"), "body{}").unwrap();

        let router = test_router(dir.path());
        let resolved = resolve_fb(&router, "/style.css", "");
        assert!(matches!(resolved, Resolved::File(p) if p == dir.path().join("style.css")));
    }

    #[test]
    fn test_existing_php_file_matches_uri() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("info.php"), "<?php phpinfo();").unwrap();

        let router = test_router(dir.path());
        let resolved = resolve_fb(&router, "/info.php", "");
        assert!(matches!(resolved, Resolved::File(p) if p == dir.path().join("info.php")));
    }

    #[test]
    fn test_directory_with_index_matches_uri_slash() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("index.php"), "<?php").unwrap();

        let router = test_router(dir.path());
        let resolved = resolve_fb(&router, "/", "");
        assert!(matches!(resolved, Resolved::File(p) if p == dir.path().join("index.php")));
    }

    #[test]
    fn test_directory_falls_to_index_html() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("index.html"), "<html>").unwrap();

        let router = test_router(dir.path());
        let resolved = resolve_fb(&router, "/", "");
        assert!(matches!(resolved, Resolved::File(p) if p == dir.path().join("index.html")));
    }

    #[test]
    fn test_permalink_falls_to_index_php() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("index.php"), "<?php").unwrap();

        let router = test_router(dir.path());
        let resolved = resolve_fb(&router, "/2024/hello-world", "p=123");
        assert!(matches!(resolved, Resolved::File(p) if p == dir.path().join("index.php")));
    }

    #[test]
    fn test_missing_file_with_404_fallback() {
        let dir = tempfile::tempdir().unwrap();

        let router = test_router_with_404(dir.path());
        let resolved = resolve_fb(&router, "/nope.css", "");
        assert!(matches!(resolved, Resolved::Status(404)));
    }

    #[test]
    fn test_missing_php_with_404_fallback() {
        let dir = tempfile::tempdir().unwrap();

        let router = test_router_with_404(dir.path());
        let resolved = resolve_fb(&router, "/nope.php", "");
        assert!(matches!(resolved, Resolved::Status(404)));
    }

    #[test]
    fn test_missing_with_no_index_falls_to_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let router = test_router(dir.path());
        let resolved = resolve_fb(&router, "/anything", "");
        assert!(matches!(resolved, Resolved::Status(404)));
    }

    #[test]
    fn test_subdirectory_with_index() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("blog")).unwrap();
        fs::write(dir.path().join("blog/index.php"), "<?php").unwrap();

        let router = test_router(dir.path());
        let resolved = resolve_fb(&router, "/blog/", "");
        assert!(matches!(resolved, Resolved::File(p) if p == dir.path().join("blog/index.php")));
    }

    // ── helper functions ─────────────────────────────────────────────

    #[test]
    fn test_expand_variables() {
        assert_eq!(expand_variables("$uri", "/hello", "foo=bar"), "/hello");
        assert_eq!(
            expand_variables("/index.php?$query_string", "/hello", "foo=bar"),
            "/index.php?foo=bar"
        );
        assert_eq!(expand_variables("$uri/", "/blog", ""), "/blog/");
    }

    #[test]
    fn test_split_path_query() {
        assert_eq!(split_path_query("/index.php?foo=bar"), ("/index.php", "foo=bar"));
        assert_eq!(split_path_query("/style.css"), ("/style.css", ""));
    }

    #[test]
    fn test_is_php_file_check() {
        assert!(is_php_file(Path::new("/var/www/index.php")));
        assert!(is_php_file(Path::new("test.PHP")));
        assert!(!is_php_file(Path::new("style.css")));
        assert!(!is_php_file(Path::new("README")));
    }

    // ── hidden files ──────────────────────────────────────────────────

    #[test]
    fn test_has_hidden_segment() {
        assert!(has_hidden_segment("/.env"));
        assert!(has_hidden_segment("/.git/config"));
        assert!(has_hidden_segment("/wp-content/.htaccess"));
        assert!(has_hidden_segment("/.hidden/file.txt"));
        assert!(!has_hidden_segment("/index.php"));
        assert!(!has_hidden_segment("/wp-content/uploads/file.jpg"));
        assert!(!has_hidden_segment("/"));
    }

    /// A literal `\` is a path separator on Windows, so the gate has to treat
    /// it as one (issue #466). Before this, `/wp-content\.htaccess` was one
    /// segment starting with `w` and passed.
    #[test]
    fn has_hidden_segment_treats_backslash_as_a_separator() {
        assert!(has_hidden_segment("/wp-content\\.htaccess"));
        assert!(has_hidden_segment("/a/b\\.env"));
        assert!(has_hidden_segment("/a\\b\\.git/config"));
        // Mixed separators, and the dot-directory (not just the dot-file) form.
        assert!(has_hidden_segment("/app\\.git\\config"));
        // Unchanged: a backslash that isn't in front of a dot is not a hit.
        assert!(!has_hidden_segment("/wp-content\\uploads\\file.jpg"));
    }

    /// The NTFS suffix quirks the manifest matcher strips (#465) cannot hide a
    /// *leading* dot, so [`has_hidden_segment`] deliberately does not strip
    /// them. Pinned so the omission stays a decision rather than a gap someone
    /// later "fixes" by accident — and so that if it ever stops holding, this
    /// fails rather than the gate silently opening.
    #[test]
    fn hidden_segment_needs_no_ntfs_suffix_normalization() {
        assert!(has_hidden_segment("/wp-content/.htaccess."));
        assert!(has_hidden_segment("/wp-content/.htaccess "));
        assert!(has_hidden_segment("/wp-content/.htaccess::$DATA"));
        assert!(has_hidden_segment("/wp-content\\.htaccess::$DATA"));
    }

    // ── deploy manifests (#464) ───────────────────────────────────────

    /// The three manifest names, in every segment position, case-insensitively
    /// — and nothing that merely resembles one.
    #[test]
    fn deploy_manifest_segment_matching() {
        // All three names at the docroot root: the shape that actually leaked
        // (an app deployed with `docroot: "."`).
        assert!(has_deploy_manifest_segment("/ephpm.yaml"));
        assert!(has_deploy_manifest_segment("/ephpm.yml"));
        assert!(has_deploy_manifest_segment("/ephpm.json"));

        // Nested — a checkout copied under the document root is exactly as
        // sensitive as one deployed at it.
        assert!(has_deploy_manifest_segment("/some-app/ephpm.yaml"));
        assert!(has_deploy_manifest_segment("/a/b/c/ephpm.json"));
        // As a directory component too (a directory named `ephpm.yaml` holding
        // it would otherwise be reachable through it).
        assert!(has_deploy_manifest_segment("/ephpm.yaml/x"));

        // macOS and Windows filesystems are case-insensitive, so a byte-exact
        // match would be bypassable there.
        assert!(has_deploy_manifest_segment("/EPHPM.YAML"));
        assert!(has_deploy_manifest_segment("/Ephpm.Json"));

        // Windows opens all of these as `ephpm.yaml`.
        assert!(has_deploy_manifest_segment("/ephpm.yaml."));
        assert!(has_deploy_manifest_segment("/ephpm.yaml "));
        assert!(has_deploy_manifest_segment("/ephpm.yaml::$DATA"));
        // A literal backslash survives percent-decoding and is a real path
        // separator once joined onto a Windows document root, so it must not
        // hide the filename inside a single URI segment.
        assert!(has_deploy_manifest_segment("/app\\ephpm.yaml"));
        assert!(has_deploy_manifest_segment("\\ephpm.yaml"));

        // Not manifests: nothing here names one.
        assert!(!has_deploy_manifest_segment("/"));
        assert!(!has_deploy_manifest_segment("/index.php"));
        assert!(!has_deploy_manifest_segment("/ephpm.yaml.bak"));
        assert!(!has_deploy_manifest_segment("/my-ephpm.yaml"));
        assert!(!has_deploy_manifest_segment("/ephpm.yamlx"));
        assert!(!has_deploy_manifest_segment("/ephpm.toml"));
        assert!(!has_deploy_manifest_segment("/config/ephpm-manifest.yaml"));
    }

    #[test]
    fn deploy_manifest_mode_parsing_is_fail_closed() {
        assert_eq!(DeployManifestMode::parse("deny"), Some(DeployManifestMode::Deny));
        assert_eq!(DeployManifestMode::parse("ignore"), Some(DeployManifestMode::Ignore));
        assert_eq!(DeployManifestMode::parse("allow"), Some(DeployManifestMode::Allow));
        // Unrecognised (including case variants) → the Router warns and denies.
        assert_eq!(DeployManifestMode::parse("Deny"), None);
        assert_eq!(DeployManifestMode::parse("yes"), None);
        assert_eq!(DeployManifestMode::parse(""), None);
    }

    /// A single-docroot router with the two deny knobs under test.
    fn manifest_router(dir: &Path, deploy_manifests: &str, hidden_files: &str) -> Router {
        let config = Config {
            server: ServerConfig {
                listen: "0.0.0.0:8080".to_string(),
                document_root: dir.to_path_buf(),
                static_files: ephpm_config::StaticConfig {
                    deploy_manifests: deploy_manifests.to_string(),
                    hidden_files: hidden_files.to_string(),
                    ..ephpm_config::StaticConfig::default()
                },
                ..ServerConfig::default()
            },
            php: PhpConfig::default(),
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };
        Router::new(&config, test_store(), None, None, None, None, None)
    }

    const MANIFEST_BODY: &[u8] = b"build: [composer install]\ndocroot: \".\"\n";

    async fn get_status_and_body(router: &Router, uri: &str) -> (StatusCode, Bytes) {
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();
        let req = Request::builder().method("GET").uri(uri).body(Empty::<Bytes>::new()).unwrap();
        let resp = router.handle(req, addr, false).await.unwrap();
        let status = resp.status();
        (status, resp.into_body().collect().await.unwrap().to_bytes())
    }

    /// The **before** state, asserted first so the deny below cannot pass for
    /// the wrong reason (a missing file, a broken router, a 404 from anywhere).
    /// With `deploy_manifests = "allow"` the manifest is served verbatim —
    /// this is precisely what `GET /ephpm.yaml` returned on the preview
    /// cluster — and with the shipped default it is refused.
    #[tokio::test]
    async fn deploy_manifest_is_servable_without_the_deny_and_refused_with_it() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("ephpm.yaml"), MANIFEST_BODY).unwrap();

        // BEFORE: opted out → 200 with the manifest's full contents.
        let router = manifest_router(dir.path(), "allow", "deny");
        let (status, body) = get_status_and_body(&router, "/ephpm.yaml").await;
        assert_eq!(status, StatusCode::OK, "the file must be servable when the deny is off");
        assert_eq!(&body[..], MANIFEST_BODY, "control: the exposure this issue is about");

        // AFTER: the shipped default refuses, and the bytes never leave disk.
        let shipped_default = ephpm_config::StaticConfig::default().deploy_manifests;
        let router = manifest_router(dir.path(), &shipped_default, "deny");
        let (status, body) = get_status_and_body(&router, "/ephpm.yaml").await;
        assert_eq!(status, StatusCode::FORBIDDEN, "default must be fail-closed (403)");
        assert_ne!(&body[..], MANIFEST_BODY);
    }

    /// All three names are refused, at the root and nested, and a neighbouring
    /// YAML file is untouched — the deny is a filename rule, not a blanket
    /// "no YAML" rule.
    #[tokio::test]
    async fn deploy_manifest_deny_covers_every_name_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("app");
        std::fs::create_dir_all(&nested).unwrap();
        for name in ["ephpm.yaml", "ephpm.yml", "ephpm.json"] {
            std::fs::write(dir.path().join(name), MANIFEST_BODY).unwrap();
            std::fs::write(nested.join(name), MANIFEST_BODY).unwrap();
        }
        std::fs::write(dir.path().join("openapi.yaml"), b"openapi: 3.1.0").unwrap();

        let router = manifest_router(dir.path(), "deny", "deny");
        for uri in [
            "/ephpm.yaml",
            "/ephpm.yml",
            "/ephpm.json",
            "/app/ephpm.yaml",
            "/app/ephpm.yml",
            "/app/ephpm.json",
        ] {
            let (status, _) = get_status_and_body(&router, uri).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{uri} must be refused");
        }

        let (status, body) = get_status_and_body(&router, "/openapi.yaml").await;
        assert_eq!(status, StatusCode::OK, "an unrelated YAML file must still be served");
        assert_eq!(&body[..], b"openapi: 3.1.0");
    }

    /// `ignore` answers 404 instead of 403 — the same two-outcome vocabulary
    /// `hidden_files` uses, for operators who prefer not to advertise the rule.
    #[tokio::test]
    async fn deploy_manifest_ignore_mode_answers_404() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("ephpm.yaml"), MANIFEST_BODY).unwrap();

        let router = manifest_router(dir.path(), "ignore", "deny");
        let (status, body) = get_status_and_body(&router, "/ephpm.yaml").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_ne!(&body[..], MANIFEST_BODY);
    }

    /// The refusal runs before any filesystem lookup, so a manifest path that
    /// does **not** exist is answered identically to one that does. Nothing
    /// about the file's existence leaks, which is what makes 403 an acceptable
    /// status here.
    #[tokio::test]
    async fn deploy_manifest_deny_leaks_no_existence_information() {
        let present = tempfile::tempdir().unwrap();
        std::fs::write(present.path().join("ephpm.yaml"), MANIFEST_BODY).unwrap();
        let absent = tempfile::tempdir().unwrap();

        let with_file = manifest_router(present.path(), "deny", "deny");
        let without_file = manifest_router(absent.path(), "deny", "deny");
        let a = get_status_and_body(&with_file, "/ephpm.yaml").await;
        let b = get_status_and_body(&without_file, "/ephpm.yaml").await;
        assert_eq!(a.0, StatusCode::FORBIDDEN);
        assert_eq!(a, b, "present and absent manifests must be indistinguishable");
    }

    /// The two layers are independent by design. `hidden_files = "allow"` is a
    /// legitimate setting (some apps serve dot-paths), and it must not be a
    /// back door onto the manifest.
    #[tokio::test]
    async fn hidden_files_allow_does_not_reopen_deploy_manifests() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("ephpm.yaml"), MANIFEST_BODY).unwrap();

        let router = manifest_router(dir.path(), "deny", "allow");
        let (status, body) = get_status_and_body(&router, "/ephpm.yaml").await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_ne!(&body[..], MANIFEST_BODY);
    }

    /// An unparseable `deploy_manifests` value falls back to `deny` rather than
    /// silently disabling the gate — a typo must not be an opt-out.
    #[tokio::test]
    async fn unknown_deploy_manifests_value_falls_back_to_deny() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("ephpm.yaml"), MANIFEST_BODY).unwrap();

        let router = manifest_router(dir.path(), "Allow", "deny");
        let (status, body) = get_status_and_body(&router, "/ephpm.yaml").await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_ne!(&body[..], MANIFEST_BODY);
    }

    /// A `sites_dir` router where every vhost is a checkout carrying its own
    /// deploy manifest at its document root — the `docroot: "."` shape.
    fn manifest_sites_router(root: &Path, sites: &[&str], deploy_manifests: &str) -> Router {
        let sites_dir = root.join("sites");
        for site in sites {
            let dir = sites_dir.join(site);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("ephpm.yaml"), MANIFEST_BODY).unwrap();
        }
        let docroot = root.join("docroot");
        fs::create_dir_all(&docroot).unwrap();
        fs::write(docroot.join("ephpm.yaml"), MANIFEST_BODY).unwrap();

        let config = Config {
            server: ServerConfig {
                listen: "0.0.0.0:8080".to_string(),
                document_root: docroot,
                sites_dir: Some(sites_dir),
                sites_domain_suffix: Some(".localhost".to_string()),
                static_files: ephpm_config::StaticConfig {
                    deploy_manifests: deploy_manifests.to_string(),
                    ..ephpm_config::StaticConfig::default()
                },
                ..ServerConfig::default()
            },
            php: PhpConfig::default(),
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };
        Router::new(&config, test_store(), None, None, None, None, None)
    }

    /// The multi-tenant path is where this matters most: each `sites_dir`
    /// vhost is a separate checkout, laid down by whatever tool the operator
    /// uses. The gate sits above `resolve_site`, so every vhost inherits it —
    /// asserted here with the before state per tenant.
    #[tokio::test]
    async fn deploy_manifest_deny_applies_to_every_sites_dir_vhost() {
        let root = tempfile::tempdir().unwrap();
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();

        // BEFORE: with the deny off, every tenant publishes its manifest.
        let router = manifest_sites_router(root.path(), &["blog", "shop"], "allow");
        for host in ["blog.localhost", "shop.localhost", "unknown.example.com"] {
            let resp =
                router.handle(get_with_host("/ephpm.yaml", host), addr, false).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{host} control");
            let body = resp.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(&body[..], MANIFEST_BODY, "{host} must serve it without the deny");
        }

        // AFTER: refused on every vhost, and on a host matching no site (which
        // falls back to the default document root — also a checkout).
        let router = manifest_sites_router(root.path(), &["blog", "shop"], "deny");
        for host in ["blog.localhost", "shop.localhost", "unknown.example.com"] {
            let resp =
                router.handle(get_with_host("/ephpm.yaml", host), addr, false).await.unwrap();
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{host} must be refused");
            let body = resp.into_body().collect().await.unwrap().to_bytes();
            assert_ne!(&body[..], MANIFEST_BODY);
        }
    }

    // ── literal backslash in the request path (#466) ──────────────────

    const HTACCESS_BODY: &[u8] = b"Require all denied\n";

    /// A single-docroot router with `hidden_files` under test and a
    /// `blocked_paths` rule, so both gates the backslash reached are covered.
    fn backslash_router(dir: &Path, hidden_files: &str) -> Router {
        let config = Config {
            server: ServerConfig {
                listen: "0.0.0.0:8080".to_string(),
                document_root: dir.to_path_buf(),
                static_files: ephpm_config::StaticConfig {
                    hidden_files: hidden_files.to_string(),
                    ..ephpm_config::StaticConfig::default()
                },
                security: Some(ephpm_config::SecurityConfig {
                    blocked_paths: vec!["/vendor/*".to_string()],
                    ..ephpm_config::SecurityConfig::default()
                }),
                ..ServerConfig::default()
            },
            php: PhpConfig::default(),
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };
        Router::new(&config, test_store(), None, None, None, None, None)
    }

    /// Lay down the docroot the bypass was reported against: a dotfile under a
    /// normal directory, plus a file behind a `blocked_paths` prefix.
    fn backslash_docroot() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("wp-content")).unwrap();
        fs::write(dir.path().join("wp-content").join(".htaccess"), HTACCESS_BODY).unwrap();
        fs::create_dir_all(dir.path().join("vendor")).unwrap();
        fs::write(dir.path().join("vendor").join("x.txt"), b"VENDORSECRET").unwrap();
        dir
    }

    /// The **before** state, asserted first so the refusal below cannot pass
    /// for the wrong reason (a missing file, a 404 from anywhere).
    ///
    /// Windows-only because the exposure is: `\` is a real path separator
    /// there, so `<docroot>\wp-content\.htaccess` — the exact string the router
    /// joins for `GET /wp-content\.htaccess` — opens the dotfile. On Unix the
    /// same join names one nonexistent file, which is why the fix is a refusal
    /// on every platform but the *bypass* was Windows-only.
    #[cfg(windows)]
    #[test]
    fn backslash_path_really_reaches_the_dotfile_on_windows() {
        let dir = backslash_docroot();
        // Exactly what `doc_root.join(uri_path.trim_start_matches('/'))` builds.
        let joined = dir.path().join("wp-content\\.htaccess");
        assert_eq!(
            fs::read(&joined).expect("the crafted path must open the dotfile").as_slice(),
            HTACCESS_BODY,
            "control: if this ever stops resolving, the refusal test below proves nothing"
        );
    }

    /// `hidden_files = "deny"` (the shipped default) must refuse the backslash
    /// spelling exactly as it refuses the slash spelling, and the bytes must
    /// never leave disk. Before the fix this answered 200 with the file's
    /// contents on Windows (issue #466).
    #[tokio::test]
    async fn hidden_files_deny_is_not_bypassed_by_a_literal_backslash() {
        let dir = backslash_docroot();
        let router = backslash_router(dir.path(), "deny");

        // Control: the router serves this docroot, and the slash spelling is
        // refused — so a refusal below is the gate, not a broken fixture.
        let (status, body) = get_status_and_body(&router, "/wp-content/.htaccess").await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_ne!(&body[..], HTACCESS_BODY);

        for uri in [
            "/wp-content\\.htaccess",
            // The NTFS suffix shapes, which reached the file through the
            // backslash before the fix even though they never bypassed the
            // dot-prefix rule on their own.
            "/wp-content\\.htaccess.",
            "/wp-content\\.htaccess::$DATA",
        ] {
            let (status, body) = get_status_and_body(&router, uri).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri} must be refused");
            assert_ne!(&body[..], HTACCESS_BODY, "{uri} must not leak the file");
        }
    }

    /// The same literal backslash walked straight through a `blocked_paths`
    /// prefix rule — `/vendor\x.txt` served a file `/vendor/x.txt` was blocked
    /// from. Closing this at [`percent_decode_path`] rather than in each
    /// matcher is what covers a glob an operator wrote with `/` separators.
    #[tokio::test]
    async fn blocked_paths_are_not_bypassed_by_a_literal_backslash() {
        let dir = backslash_docroot();
        let router = backslash_router(dir.path(), "deny");

        let (status, _) = get_status_and_body(&router, "/vendor/x.txt").await;
        assert_eq!(status, StatusCode::FORBIDDEN, "control: the glob blocks the slash form");

        let (status, body) = get_status_and_body(&router, "/vendor\\x.txt").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_ne!(&body[..], b"VENDORSECRET");
    }

    /// `hidden_files = "allow"` is a legitimate setting, and it re-opens the
    /// dotfile by its real name — but not by the backslash spelling. The
    /// refusal lives upstream of the mode knob on purpose: a path ePHPm cannot
    /// interpret the same way on every platform is refused, not guessed at.
    #[tokio::test]
    async fn hidden_files_allow_serves_the_slash_form_but_still_refuses_the_backslash() {
        let dir = backslash_docroot();
        let router = backslash_router(dir.path(), "allow");

        let (status, body) = get_status_and_body(&router, "/wp-content/.htaccess").await;
        assert_eq!(status, StatusCode::OK, "allow must still serve the dotfile by name");
        assert_eq!(&body[..], HTACCESS_BODY);

        let (status, body) = get_status_and_body(&router, "/wp-content\\.htaccess").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_ne!(&body[..], HTACCESS_BODY);
    }

    // ── compression ────────────────────────────────────────────────

    #[test]
    fn test_gzip_compress_small_body() {
        let data = b"too small";
        assert!(gzip_compress(data, "text/html", default_compression()).is_none());
    }

    #[test]
    fn test_gzip_compress_non_compressible() {
        let data = vec![0u8; 2048];
        assert!(gzip_compress(&data, "image/png", default_compression()).is_none());
    }

    #[test]
    fn test_gzip_compress_html() {
        let data = "<html><body>Hello World!</body></html>\n".repeat(100);
        let compressed = gzip_compress(data.as_bytes(), "text/html", default_compression());
        assert!(compressed.is_some());
        assert!(compressed.unwrap().len() < data.len());
    }

    #[test]
    fn test_gzip_compress_custom_min_size() {
        let settings = CompressionSettings {
            enabled: true,
            level: 1,
            min_size: 4096,
            streaming: StreamingCompression::Off,
        };
        let data = "a".repeat(2048);
        // 2048 bytes < 4096 min_size — should not compress
        assert!(gzip_compress(data.as_bytes(), "text/html", settings).is_none());
    }

    // ── trusted proxies ────────────────────────────────────────────

    #[test]
    fn test_resolve_xff_rightmost_untrusted() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config {
            server: ServerConfig {
                document_root: dir.path().to_path_buf(),
                ..ServerConfig::default()
            },
            php: test_php_config(),
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };
        config.server.security.get_or_insert_default().trusted_proxies =
            vec!["10.0.0.0/8".to_string()];
        let router = Router::new(&config, test_store(), None, None, None, None, None);

        // 203.0.113.50 is the real client, 10.0.0.1 is the proxy
        let xff = "203.0.113.50, 10.0.0.1";
        let ip = router.resolve_xff(xff);
        assert_eq!(ip, Some("203.0.113.50".parse().unwrap()));
    }

    #[test]
    fn test_resolve_xff_all_trusted_uses_leftmost() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config {
            server: ServerConfig {
                document_root: dir.path().to_path_buf(),
                ..ServerConfig::default()
            },
            php: test_php_config(),
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };
        config.server.security.get_or_insert_default().trusted_proxies =
            vec!["10.0.0.0/8".to_string()];
        let router = Router::new(&config, test_store(), None, None, None, None, None);

        let xff = "10.0.0.2, 10.0.0.1";
        let ip = router.resolve_xff(xff);
        assert_eq!(ip, Some("10.0.0.2".parse().unwrap()));
    }

    // ── percent decoding (fast-path parity) ─────────────────────────

    #[test]
    fn percent_decode_free_of_percent_roundtrips() {
        // The `%`-free fast path must return the exact input unchanged.
        for p in ["/", "/index.php", "/a/b/c.txt", "/wp-admin/", "/x?y=z"] {
            assert_eq!(percent_decode_path(p).as_deref(), Some(p), "fast path changed {p}");
        }
    }

    #[test]
    fn percent_decode_still_decodes_escapes() {
        // `%2E` -> '.', so `test%2Ehtml` decodes to `test.html`.
        assert_eq!(percent_decode_path("/test%2Ehtml").as_deref(), Some("/test.html"));
        assert_eq!(percent_decode_path("/a%20b").as_deref(), Some("/a b"));
    }

    #[test]
    fn percent_decode_rejects_encoded_slash_and_malformed() {
        // Encoded '/' (%2F) and '\' (%5C) must be rejected (traversal bypass).
        assert_eq!(percent_decode_path("/a%2Fb"), None);
        assert_eq!(percent_decode_path("/a%5Cb"), None);
        // Truncated / non-hex escapes are malformed.
        assert_eq!(percent_decode_path("/a%"), None);
        assert_eq!(percent_decode_path("/a%2"), None);
        assert_eq!(percent_decode_path("/a%zz"), None);
    }

    #[test]
    fn percent_decode_rejects_dot_dot_segments() {
        // Nothing downstream normalizes dot segments, and `has_hidden_segment`
        // explicitly exempts `..`, so a literal `../` used to be joined
        // straight onto the document root. Browsers normalize it away; a raw
        // socket or `curl --path-as-is` does not.
        assert_eq!(percent_decode_path("/../b/index.php"), None);
        assert_eq!(percent_decode_path("/a/../../etc/passwd"), None);
        assert_eq!(percent_decode_path("/a/.."), None);
        // `%2e%2e` decodes to `..` — the check must run after decoding.
        assert_eq!(percent_decode_path("/%2e%2e/b/index.php"), None);
        // Backslash is a separator once the path is joined on Windows.
        assert_eq!(percent_decode_path("/a\\..\\b"), None);
        // `..` inside a segment is an ordinary filename, not a traversal.
        assert_eq!(percent_decode_path("/a..b/c").as_deref(), Some("/a..b/c"));
        assert_eq!(percent_decode_path("/...").as_deref(), Some("/..."));
    }

    /// A literal `\` is refused wherever it appears, not just in front of `..`
    /// (issue #466). The encoded form `%5C` has always been refused; leaving
    /// the literal through meant every URI-level gate — `hidden_files`,
    /// `deploy_manifests`, `blocked_paths`, the PHP allowlist — was matching a
    /// different path from the one Windows would open.
    #[test]
    fn percent_decode_rejects_literal_backslash_anywhere() {
        assert_eq!(percent_decode_path("/wp-content\\.htaccess"), None);
        assert_eq!(percent_decode_path("/vendor\\x.txt"), None);
        assert_eq!(percent_decode_path("/a\\b"), None);
        // Also on the `%`-containing (slow) path, not just the fast path.
        assert_eq!(percent_decode_path("/a%20b\\c"), None);
        // Both spellings agree now, which is the point.
        assert_eq!(percent_decode_path("/a%5Cb"), None);
        // A forward-slash path with the same shape is untouched.
        assert_eq!(percent_decode_path("/vendor/x.txt").as_deref(), Some("/vendor/x.txt"));
    }

    // ── PHP document-root containment ────────────────────────────────

    /// The PHP branch used to run `handle_php` on whatever
    /// `doc_root.join(path)` produced, guarded only by `is_php_allowed`
    /// (a URI prefix test). Under `sites_dir` vhosting that is cross-tenant
    /// code execution.
    #[test]
    fn php_script_outside_document_root_is_rejected() {
        let outer = tempfile::tempdir().unwrap();
        let docroot = outer.path().join("site-a");
        let sibling = outer.path().join("site-b");
        std::fs::create_dir_all(&docroot).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();
        std::fs::write(docroot.join("index.php"), "<?php echo 'a';").unwrap();
        std::fs::write(sibling.join("index.php"), "<?php echo 'b';").unwrap();

        let router = test_router(&docroot);

        // Exactly what `probe_path` builds for `GET /../site-b/index.php`.
        let escaped = docroot.join("../site-b/index.php");
        assert!(escaped.is_file(), "traversal target must exist for this test to mean anything");
        assert!(
            !router.php_script_contained_flat(&escaped, &docroot),
            "a PHP script resolving outside the document root must not execute"
        );

        assert!(
            router.php_script_contained_flat(&docroot.join("index.php"), &docroot),
            "a PHP script inside the document root must still execute"
        );
    }

    #[test]
    fn php_script_missing_file_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let router = test_router(dir.path());
        // `canonicalize()` fails on a nonexistent path; treat that as
        // "not contained" rather than trusting the unresolved join.
        assert!(!router.php_script_contained_flat(&dir.path().join("nope.php"), dir.path()));
    }

    /// The regression that would actually hurt: `php_script_contained` now
    /// caches the canonicalized script path, so the traversal rejection has to
    /// survive a warm cache. A first call that populates the cache must not
    /// make a second identical call succeed, and a rejected path must not be
    /// remembered at all.
    #[test]
    fn php_script_traversal_stays_rejected_with_a_warm_cache() {
        let outer = tempfile::tempdir().unwrap();
        let docroot = outer.path().join("site-a");
        let sibling = outer.path().join("site-b");
        std::fs::create_dir_all(&docroot).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();
        std::fs::write(docroot.join("index.php"), "<?php echo 'a';").unwrap();
        std::fs::write(sibling.join("index.php"), "<?php echo 'b';").unwrap();

        let router = test_router(&docroot);
        let escaped = docroot.join("../site-b/index.php");
        let legit = docroot.join("index.php");

        // Warm every cache the check touches (docroot and script) with a
        // legitimate hit first, so the traversal below runs against a
        // populated cache rather than a cold one.
        assert!(router.php_script_contained_flat(&legit, &docroot));
        assert!(
            router.php_script_contained_flat(&legit, &docroot),
            "cached hit must still be allowed"
        );

        for attempt in 0..3 {
            assert!(
                !router.php_script_contained_flat(&escaped, &docroot),
                "traversal must stay rejected on attempt {attempt} with a warm cache"
            );
        }
        // A rejected path is never remembered, so it cannot occupy a slot in
        // the bounded cache or be served from it later.
        assert!(
            !router.canonical_scripts.contains_key(&escaped),
            "a script that resolved outside the document root must not be cached"
        );

        // And the legitimate path is still allowed after the rejections.
        assert!(router.php_script_contained_flat(&legit, &docroot));
    }

    /// The cache stores the canonicalized path, never the verdict. Proving it:
    /// the *same* cached script path checked against a different document root
    /// must be rejected, even though the entry was inserted while contained.
    #[test]
    fn cached_script_is_rechecked_against_the_requesting_root() {
        let outer = tempfile::tempdir().unwrap();
        let root_a = outer.path().join("site-a");
        let root_b = outer.path().join("site-b");
        std::fs::create_dir_all(&root_a).unwrap();
        std::fs::create_dir_all(&root_b).unwrap();
        std::fs::write(root_a.join("index.php"), "<?php echo 'a';").unwrap();

        let router = test_router(&root_a);
        let script = root_a.join("index.php");

        assert!(router.php_script_contained_flat(&script, &root_a));
        assert!(
            router.canonical_scripts.contains_key(&script),
            "the contained resolution should have been cached"
        );
        assert!(
            !router.php_script_contained_flat(&script, &root_b),
            "a cache entry from one vhost must never authorize a script under another"
        );
    }

    /// The vector the containment check actually exists for, now that `..` is
    /// rejected at ingest by `percent_decode_path`: a symlink inside the
    /// document root pointing at a sibling tenant. Unix-only — creating a
    /// symlink on Windows needs privileges CI does not grant.
    #[cfg(unix)]
    #[test]
    fn php_script_symlink_escape_is_rejected_hot_and_cold() {
        let outer = tempfile::tempdir().unwrap();
        let docroot = outer.path().join("site-a");
        let sibling = outer.path().join("site-b");
        std::fs::create_dir_all(&docroot).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();
        std::fs::write(sibling.join("secrets.php"), "<?php echo 'b';").unwrap();
        std::os::unix::fs::symlink(sibling.join("secrets.php"), docroot.join("link.php")).unwrap();

        let router = test_router(&docroot);
        let link = docroot.join("link.php");
        assert!(link.is_file(), "the symlink must resolve for this test to mean anything");

        // Cold and warm: `canonicalize()` follows the symlink out of the
        // docroot both times, and the rejection is never cached as an allow.
        assert!(!router.php_script_contained_flat(&link, &docroot));
        assert!(!router.php_script_contained_flat(&link, &docroot));
        assert!(!router.canonical_scripts.contains_key(&link));
    }

    /// The cache must not grow without bound on client-controlled keys. This
    /// pins the cap enforcement without writing 4096 files: it pre-fills the
    /// map to the cap with synthetic live entries, then checks that a genuine
    /// resolution neither exceeds the cap nor changes the answer.
    #[test]
    fn canonical_script_cache_is_bounded() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.php"), "<?php echo 'a';").unwrap();
        let router = test_router(dir.path());

        let canon = dir.path().canonicalize().map(ephpm_config::strip_verbatim_prefix).unwrap();
        for i in 0..CANONICAL_SCRIPT_CACHE_MAX {
            router
                .canonical_scripts
                .insert(canon.join(format!("filler-{i}.php")), (canon.clone(), Instant::now()));
        }
        assert_eq!(router.canonical_scripts.len(), CANONICAL_SCRIPT_CACHE_MAX);

        // At the cap the entries are all live and the sweep is throttled, so
        // the new path is simply not remembered — the check still answers
        // correctly, it just pays the `canonicalize()` it already paid.
        assert!(router.php_script_contained_flat(&dir.path().join("index.php"), dir.path()));
        assert!(
            router.canonical_scripts.len() <= CANONICAL_SCRIPT_CACHE_MAX,
            "the cache must never exceed its cap"
        );
    }

    // ── port parsing ─────────────────────────────────────────────────

    #[test]
    fn test_new_parses_port() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            server: ServerConfig {
                listen: "0.0.0.0:3000".to_string(),
                document_root: dir.path().to_path_buf(),
                ..ServerConfig::default()
            },
            php: test_php_config(),
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };
        let router = Router::new(&config, test_store(), None, None, None, None, None);
        assert_eq!(router.server_port, 3000);
    }

    #[test]
    fn test_new_defaults_port_when_invalid() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            server: ServerConfig {
                listen: "localhost:notaport".to_string(),
                document_root: dir.path().to_path_buf(),
                ..ServerConfig::default()
            },
            php: test_php_config(),
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };
        let router = Router::new(&config, test_store(), None, None, None, None, None);
        assert_eq!(router.server_port, 8080);
    }

    // ── security default resolution ──────────────────────────────────

    #[test]
    fn test_open_basedir_defaults_on_when_sites_dir_set_without_section() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            server: ServerConfig {
                document_root: dir.path().to_path_buf(),
                sites_dir: Some(dir.path().to_path_buf()),
                ..ServerConfig::default()
            },
            php: test_php_config(),
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };
        let router = Router::new(&config, test_store(), None, None, None, None, None);
        assert!(router.open_basedir, "multi-tenant mode must default open_basedir on");
    }

    #[test]
    fn test_open_basedir_defaults_off_without_section_or_sites_dir() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            server: ServerConfig {
                document_root: dir.path().to_path_buf(),
                ..ServerConfig::default()
            },
            php: test_php_config(),
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };
        let router = Router::new(&config, test_store(), None, None, None, None, None);
        assert!(!router.open_basedir);
    }

    // ── blocked paths ─────────────────────────────────────────────────

    #[test]
    fn test_blocked_exact_path() {
        let blocked = vec!["/wp-config.php".to_string()];
        assert!(is_path_blocked("/wp-config.php", &blocked));
        assert!(!is_path_blocked("/index.php", &blocked));
    }

    #[test]
    fn test_blocked_wildcard_directory() {
        let blocked = vec!["/vendor/*".to_string()];
        assert!(is_path_blocked("/vendor/autoload.php", &blocked));
        assert!(is_path_blocked("/vendor/anything", &blocked));
        assert!(!is_path_blocked("/index.php", &blocked));
    }

    #[test]
    fn test_blocked_extension_wildcard() {
        let blocked = vec!["/wp-content/uploads/*.php".to_string()];
        assert!(is_path_blocked("/wp-content/uploads/evil.php", &blocked));
        assert!(!is_path_blocked("/wp-content/uploads/photo.jpg", &blocked));
    }

    // ── allowed PHP paths ─────────────────────────────────────────────

    #[test]
    fn test_php_allowed_empty_allows_all() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            server: ServerConfig {
                document_root: dir.path().to_path_buf(),
                ..ServerConfig::default()
            },
            php: test_php_config(),
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };
        let router = Router::new(&config, test_store(), None, None, None, None, None);
        assert!(router.is_php_allowed("/anything.php"));
    }

    #[test]
    fn test_php_allowed_exact_match() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config {
            server: ServerConfig {
                document_root: dir.path().to_path_buf(),
                ..ServerConfig::default()
            },
            php: test_php_config(),
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };
        config.server.security.get_or_insert_default().allowed_php_paths =
            vec!["/index.php".to_string(), "/wp-login.php".to_string()];
        let router = Router::new(&config, test_store(), None, None, None, None, None);
        assert!(router.is_php_allowed("/index.php"));
        assert!(router.is_php_allowed("/wp-login.php"));
        assert!(!router.is_php_allowed("/evil.php"));
    }

    #[test]
    fn test_php_allowed_wildcard_directory() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config {
            server: ServerConfig {
                document_root: dir.path().to_path_buf(),
                ..ServerConfig::default()
            },
            php: test_php_config(),
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };
        config.server.security.get_or_insert_default().allowed_php_paths =
            vec!["/index.php".to_string(), "/wp-admin/*.php".to_string()];
        let router = Router::new(&config, test_store(), None, None, None, None, None);
        assert!(router.is_php_allowed("/index.php"));
        assert!(router.is_php_allowed("/wp-admin/admin.php"));
        assert!(router.is_php_allowed("/wp-admin/options.php"));
        assert!(!router.is_php_allowed("/wp-content/uploads/shell.php"));
    }

    // ── glob matching ─────────────────────────────────────────────────

    #[test]
    fn test_glob_match_exact() {
        assert!(glob_match("/index.php", "/index.php"));
        assert!(!glob_match("/index.php", "/other.php"));
    }

    #[test]
    fn test_glob_match_star_segment() {
        assert!(glob_match("/wp-admin/*.php", "/wp-admin/admin.php"));
        assert!(!glob_match("/wp-admin/*.php", "/wp-admin/sub/deep.php"));
        assert!(!glob_match("/wp-admin/*.php", "/index.php"));
    }

    #[test]
    fn test_glob_match_star_catches_directory() {
        assert!(glob_match("/vendor/*", "/vendor/autoload.php"));
        assert!(glob_match("/vendor/*", "/vendor/anything"));
        // nested paths beyond the /* also match (/* means "directory and children")
        assert!(glob_match("/vendor/*", "/vendor/foo/bar"));
    }

    // ── ETag caching tests ──────────────────────────────────────────

    #[test]
    fn test_php_etag_cache_key_without_query() {
        let key = php_etag_cache_key("etag:", None, "GET", "/api/data", "");
        assert_eq!(key, "etag::GET:/api/data");
    }

    #[test]
    fn test_php_etag_cache_key_with_query() {
        let key = php_etag_cache_key("etag:", None, "POST", "/api/users", "id=42");
        assert_eq!(key, "etag::POST:/api/users?id=42");
    }

    #[test]
    fn test_etag_matches_value_exact() {
        assert!(etag_matches_value("W/\"abc123\"", "W/\"abc123\""));
        assert!(!etag_matches_value("W/\"abc123\"", "W/\"xyz789\""));
    }

    #[test]
    fn test_etag_matches_value_wildcard() {
        assert!(etag_matches_value("W/\"anything\"", "*"));
        assert!(etag_matches_value("W/\"123\"", "*"));
    }

    #[test]
    fn test_etag_matches_value_comma_separated() {
        assert!(etag_matches_value("W/\"v1\"", "W/\"v1\", W/\"v2\""));
        assert!(etag_matches_value("W/\"v2\"", "W/\"v1\", W/\"v2\""));
        assert!(!etag_matches_value("W/\"v3\"", "W/\"v1\", W/\"v2\""));
    }

    #[test]
    fn test_etag_matches_value_with_whitespace() {
        assert!(etag_matches_value("W/\"v1\"", "  W/\"v1\"  "));
        assert!(etag_matches_value("W/\"v1\"", "W/\"v1\" , W/\"v2\" "));
    }

    // ── is_compressible ─────────────────────────────────────────────

    #[test]
    fn is_compressible_text_types() {
        assert!(is_compressible("text/html"));
        assert!(is_compressible("text/css"));
        assert!(is_compressible("text/plain"));
        assert!(is_compressible("text/xml"));
    }

    #[test]
    fn is_compressible_application_types() {
        assert!(is_compressible("application/javascript"));
        assert!(is_compressible("application/json"));
        assert!(is_compressible("application/xml"));
        assert!(is_compressible("image/svg+xml"));
    }

    #[test]
    fn is_not_compressible_binary() {
        assert!(!is_compressible("image/png"));
        assert!(!is_compressible("image/jpeg"));
        assert!(!is_compressible("application/octet-stream"));
        assert!(!is_compressible("video/mp4"));
    }

    // ── segment_match edge cases ────────────────────────────────────

    #[test]
    fn segment_match_exact() {
        assert!(segment_match("index.php", "index.php"));
        assert!(!segment_match("index.php", "other.php"));
    }

    #[test]
    fn segment_match_star_matches_any() {
        assert!(segment_match("*", "anything"));
        assert!(segment_match("*", "index.php"));
    }

    #[test]
    fn segment_match_prefix_star() {
        assert!(segment_match("*.php", "index.php"));
        assert!(segment_match("*.php", "admin.php"));
        assert!(!segment_match("*.php", "index.html"));
    }

    #[test]
    fn segment_match_suffix_star() {
        assert!(segment_match("index*", "index.php"));
        assert!(segment_match("index*", "index.html"));
        assert!(!segment_match("index*", "other.php"));
    }

    #[test]
    fn segment_match_prefix_star_suffix() {
        assert!(segment_match("wp-*.php", "wp-admin.php"));
        assert!(segment_match("wp-*.php", "wp-login.php"));
        assert!(!segment_match("wp-*.php", "index.php"));
        assert!(!segment_match("wp-*.php", "wp-admin.html"));
    }

    // ── has_hidden_segment edge cases ───────────────────────────────

    #[test]
    fn has_hidden_segment_dot_only_not_hidden() {
        assert!(!has_hidden_segment("/./file.txt"));
        assert!(!has_hidden_segment("/../file.txt"));
    }

    #[test]
    fn has_hidden_segment_deep_nesting() {
        assert!(has_hidden_segment("/a/b/c/.secret/d"));
        assert!(!has_hidden_segment("/a/b/c/d/e"));
    }

    // ── per-vhost open_basedir ──────────────────────────────────────

    /// PHP splits `open_basedir` on the platform `PATH_SEPARATOR`. The value
    /// used to be `format!("{}:/tmp", document_root.display())`, so on
    /// Windows — where the separator is `;` and the docroot itself contains
    /// a drive-letter colon — a vhost got one bogus entry matching nothing
    /// and every file access was denied.
    #[test]
    fn vhost_open_basedir_uses_platform_separator_and_per_site_state_root() {
        let root = std::env::temp_dir().join("ephpm-basedir-test");
        let state_root = vhost_state_root(&root);
        let value = vhost_open_basedir_value(&root, &state_root);

        let separator = if cfg!(windows) { ';' } else { ':' };
        let parts: Vec<&str> = value.split(separator).collect();
        assert_eq!(parts.len(), 2, "expected exactly docroot + state root, got {value}");
        assert_eq!(
            parts[0],
            root.display().to_string(),
            "the document root must survive verbatim (drive-letter colon included)"
        );
        assert_eq!(
            parts[1],
            state_root.display().to_string(),
            "the second entry must be this vhost's private state root, not the shared temp dir"
        );
    }

    #[test]
    fn vhost_state_root_is_deterministic_and_per_site() {
        let base = std::env::temp_dir().join("ephpm-sites");
        let site_a = base.join("site-a.test");
        let site_b = base.join("site-b.test");

        // Deterministic: same document root → same state root across calls
        // (so a site's sessions/temp persist across restarts).
        assert_eq!(vhost_state_root(&site_a), vhost_state_root(&site_a));

        // Distinct sites get distinct state roots — the core of the fix. The
        // shared system temp dir must NOT be a prefix either would resolve to.
        let a = vhost_state_root(&site_a);
        let b = vhost_state_root(&site_b);
        assert_ne!(a, b, "two tenants must never share a private state root");
        assert_ne!(a, std::env::temp_dir(), "state root must not be the shared system temp dir");

        // Neither state root is contained in the other, so neither appears in
        // the other's open_basedir (which would re-open the cross-tenant hole).
        assert!(!a.starts_with(&b) && !b.starts_with(&a), "state roots must not nest");
    }

    #[test]
    fn vhost_state_root_leaf_names_that_collide_still_separate() {
        // Two sites under different parents sharing a leaf name must not map
        // to the same state root — the digest suffix disambiguates.
        let a = vhost_state_root(Path::new("/srv/tenant-a/public"));
        let b = vhost_state_root(Path::new("/srv/tenant-b/public"));
        assert_ne!(a, b);
    }

    #[test]
    fn sanitize_path_label_strips_separators_and_bounds_length() {
        assert_eq!(sanitize_path_label("blog.localhost"), "blog.localhost");
        assert_eq!(sanitize_path_label("a/b\\c:d"), "a_b_c_d");
        assert_eq!(sanitize_path_label(""), "site");
        assert_eq!(sanitize_path_label("..").len(), 2); // dots are allowed but the digest suffix keeps it unique+bounded
        assert_eq!(sanitize_path_label(&"x".repeat(200)).len(), 64);
    }

    #[test]
    fn reap_orphaned_vhost_state_removes_only_dead_sites() {
        let base = tempfile::tempdir().unwrap();
        let sites = tempfile::tempdir().unwrap();
        let live = sites.path().join("live");
        std::fs::create_dir(&live).unwrap();
        let gone = sites.path().join("gone");

        let mk = |name: &str, container: Option<&Path>| {
            let root = base.path().join(name);
            std::fs::create_dir_all(root.join("tmp")).unwrap();
            if let Some(c) = container {
                write_vhost_marker(&root, c);
            }
            root
        };
        let live_root = mk("live-1", Some(&live));
        let gone_root = mk("gone-1", Some(&gone));
        let legacy_root = mk("legacy-1", None);

        // Too young: nothing is removed.
        let hour = std::time::Duration::from_secs(3600);
        assert_eq!(reap_orphaned_vhost_state(base.path(), sites.path(), hour), 0);
        assert!(gone_root.exists());

        // Old enough: only the dead site's root goes.
        assert_eq!(
            reap_orphaned_vhost_state(base.path(), sites.path(), std::time::Duration::ZERO),
            1
        );
        assert!(!gone_root.exists());
        assert!(live_root.exists());
        assert!(legacy_root.exists());

        // Missing sites_dir (unmounted volume): never reaps.
        let gone2 = mk("gone-2", Some(&gone));
        let missing = sites.path().join("nope");
        assert_eq!(reap_orphaned_vhost_state(base.path(), &missing, std::time::Duration::ZERO), 0);
        assert!(gone2.exists());
    }

    #[test]
    fn ensure_vhost_private_dirs_creates_isolated_tmp_and_sessions() {
        let sites =
            std::env::temp_dir().join(format!("ephpm-evd-{}", std::process::id())).join("sites");
        let site_a = sites.join("site-a.test");
        let site_b = sites.join("site-b.test");
        std::fs::create_dir_all(&site_a).unwrap();
        std::fs::create_dir_all(&site_b).unwrap();

        let config = Config {
            server: ServerConfig {
                document_root: sites.clone(),
                sites_dir: Some(sites.clone()),
                ..ServerConfig::default()
            },
            php: test_php_config(),
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };
        let router = Router::new(&config, test_store(), None, None, None, None, None);

        let a = router.ensure_vhost_private_dirs(&site_a);
        let b = router.ensure_vhost_private_dirs(&site_b);

        assert!(a.temp.is_dir(), "site-a temp dir must be created");
        assert!(a.sessions.is_dir(), "site-a sessions dir must be created");
        assert!(b.temp.is_dir() && b.sessions.is_dir());

        // The whole point: no overlap between tenants.
        assert_ne!(a.state_root, b.state_root);
        assert!(a.temp.starts_with(&a.state_root) && a.sessions.starts_with(&a.state_root));
        assert!(!a.temp.starts_with(&b.state_root), "site-a temp must be outside site-b's basedir");
        assert!(
            !a.sessions.starts_with(&b.state_root),
            "site-a sessions must be outside site-b's basedir"
        );

        // Idempotent + cached: a second call returns the same paths.
        let a2 = router.ensure_vhost_private_dirs(&site_a);
        assert_eq!(a.state_root, a2.state_root);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&a.sessions).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "session dir must be private (0700)");
        }

        let _ = std::fs::remove_dir_all(
            std::env::temp_dir().join(format!("ephpm-evd-{}", std::process::id())),
        );
    }

    // ── per-site rewrite rules (`[[rewrite]]`, v0.13.4) ─────────────────

    /// The Sendy rule set — the acceptance fixture (spec EPHPM-0134).
    fn sendy_rules() -> Vec<ephpm_config::RewriteRule> {
        [
            ("^/l/([a-zA-Z0-9/]+)$", "/l.php?i=${1}"),
            ("^/t/([a-zA-Z0-9/]+)$", "/t.php?i=${1}"),
            ("^/w/([a-zA-Z0-9/]+)$", "/w.php?i=${1}"),
            ("^/unsubscribe/(.*)$", "/unsubscribe.php?i=${1}"),
            ("^/subscribe/(.*)$", "/subscribe.php?i=${1}"),
        ]
        .into_iter()
        .map(|(regex, to)| ephpm_config::RewriteRule { regex: regex.into(), to: to.into() })
        .collect()
    }

    /// Populate a directory with the Sendy docroot: the top-level scripts, a
    /// front controller, a login script (reached via `$uri.php` fallback) and a
    /// static asset.
    ///
    /// Each script echoes its own basename (`l.php` echoes `l.php`, …) so the
    /// rewrite tests assert on real output under a **linked** PHP build, not
    /// only under the stub SAPI. The stub echoes the resolved `script_filename`
    /// regardless of the file's contents, so these bodies are a no-op there and
    /// the same assertions hold in both builds — see [`body_text`].
    fn write_sendy_docroot(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        for script in [
            "l.php",
            "t.php",
            "w.php",
            "subscribe.php",
            "unsubscribe.php",
            "index.php",
            "login.php",
        ] {
            std::fs::write(dir.join(script), b"<?php echo basename(__FILE__);").unwrap();
        }
        std::fs::create_dir_all(dir.join("css")).unwrap();
        std::fs::write(dir.join("css").join("app.css"), b"body{color:red}").unwrap();
    }

    /// A single-site router whose `[server] rewrite` carries the Sendy rules and
    /// whose fallback includes `$uri.php` (the clean solution for `word →
    /// word.php`, deliberately NOT a `[[rewrite]]` rule).
    fn sendy_single_site_router(dir: &Path) -> Router {
        write_sendy_docroot(dir);
        let config = Config {
            server: ServerConfig {
                listen: "0.0.0.0:8080".to_string(),
                document_root: dir.to_path_buf(),
                index_files: vec!["index.php".to_string()],
                fallback: vec![
                    "$uri".to_string(),
                    "$uri/".to_string(),
                    "$uri.php".to_string(),
                    "/index.php?$query_string".to_string(),
                ],
                rewrite: sendy_rules(),
                ..ServerConfig::default()
            },
            php: test_php_config(),
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };
        config.validate().expect("the Sendy single-site config must validate");
        Router::new(&config, test_store(), None, None, None, None, None)
    }

    /// Body of a response as a lossy string. The stub PHP SAPI echoes the
    /// resolved `script_filename` into it, and `write_sendy_docroot`'s scripts
    /// echo their own basename, so a body that contains `l.php` proves `l.php`
    /// was the re-resolved script under **both** the stub and a linked PHP
    /// build — the rewrite tests run green in stub CI and in the linked nightly.
    async fn body_text(resp: Response<ServerBody>) -> String {
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    fn get(uri: &str) -> Request<Empty<Bytes>> {
        Request::builder().method("GET").uri(uri).body(Empty::<Bytes>::new()).unwrap()
    }

    /// The core new behaviour: a multi-segment capture lands the remainder in
    /// the query, and the rewritten path resolves to `l.php` — what Traefik's
    /// `ReplacePathRegex` cannot do (it would percent-encode the `?`).
    #[tokio::test]
    async fn rewrite_multi_segment_runs_target_script() {
        let dir = tempfile::tempdir().unwrap();
        let router = sendy_single_site_router(dir.path());
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();

        let resp = router.handle(get("/l/AAA/BBB/CCC"), addr, false).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "no redirect — an internal rewrite");
        assert!(
            resp.headers().get(hyper::header::LOCATION).is_none(),
            "must not be a 3xx redirect"
        );
        let body = body_text(resp).await;
        assert!(body.contains("l.php"), "the rewritten path must resolve to l.php, got: {body}");
        assert!(!body.contains("index.php"), "must not fall through to the front controller");
    }

    /// Each Sendy prefix rewrites to its own script.
    #[tokio::test]
    async fn rewrite_each_sendy_prefix_resolves_its_script() {
        let dir = tempfile::tempdir().unwrap();
        let router = sendy_single_site_router(dir.path());
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();

        for (uri, script) in [
            ("/t/AA/BB", "t.php"),
            ("/w/AA/BB/CC", "w.php"),
            ("/unsubscribe/AA/BB/CC", "unsubscribe.php"),
        ] {
            let resp = router.handle(get(uri), addr, false).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{uri}");
            let body = body_text(resp).await;
            assert!(body.contains(script), "{uri} must resolve to {script}, got: {body}");
        }
    }

    /// A rewritten POST still reaches its target script — method and body are
    /// taken from the request, never from the rewrite.
    #[tokio::test]
    async fn rewrite_post_reaches_target_script() {
        let dir = tempfile::tempdir().unwrap();
        let router = sendy_single_site_router(dir.path());
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();

        let req = Request::builder()
            .method("POST")
            .uri("/subscribe/x")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Full::new(Bytes::from_static(b"email=a@b.c")))
            .unwrap();
        let resp = router.handle(req, addr, false).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_text(resp).await;
        assert!(body.contains("subscribe.php"), "POST must reach subscribe.php, got: {body}");
        assert!(!body.contains("unsubscribe.php"), "must not land on the unsubscribe script");
    }

    /// No rule matches: `/` → index.php, a static asset is served verbatim, and
    /// `/login` resolves via the `$uri.php` fallback — all unchanged by the
    /// feature.
    #[tokio::test]
    async fn rewrite_no_match_passthrough() {
        let dir = tempfile::tempdir().unwrap();
        let router = sendy_single_site_router(dir.path());
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();

        let resp = router.handle(get("/"), addr, false).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(body_text(resp).await.contains("index.php"), "/ must serve the front controller");

        let resp = router.handle(get("/css/app.css"), addr, false).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(&body_text(resp).await, "body{color:red}", "static asset served verbatim");

        let resp = router.handle(get("/login"), addr, false).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(
            body_text(resp).await.contains("login.php"),
            "/login resolves via the $uri.php fallback, not a rewrite rule"
        );
    }

    /// With no rules configured, routing is byte-identical to a build without
    /// the feature — the empty-set fast path is a true no-op.
    #[tokio::test]
    async fn rewrite_empty_set_is_byte_identical() {
        let dir = tempfile::tempdir().unwrap();
        write_sendy_docroot(dir.path());
        // `test_router` has no `[server] rewrite` and the default fallback.
        let router = test_router(dir.path());
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();

        // `/l/AAA/BBB/CCC` has no matching file and no rule — the default
        // fallback sends it to the front controller.
        let resp = router.handle(get("/l/AAA/BBB/CCC"), addr, false).await.unwrap();
        let body = body_text(resp).await;
        assert!(body.contains("index.php"), "without rules it falls through, got: {body}");
    }

    /// A per-site override file's `[[rewrite]]` rules apply to that vhost only,
    /// on the lazy unknown-host discovery path — the same model as per-site
    /// capabilities.
    #[tokio::test]
    async fn per_site_rewrite_is_isolated_to_its_vhost() {
        let base = tempfile::tempdir().unwrap();
        let sites = base.path().join("sites");
        let overrides = base.path().join("overrides");
        std::fs::create_dir_all(&overrides).unwrap();
        write_sendy_docroot(&sites.join("sendy"));
        write_sendy_docroot(&sites.join("other"));
        std::fs::write(
            overrides.join("sendy.toml"),
            "[[rewrite]]\nregex = \"^/l/([a-zA-Z0-9/]+)$\"\nto = \"/l.php?i=${1}\"\n",
        )
        .unwrap();

        let config = Config {
            server: ServerConfig {
                document_root: sites.clone(),
                sites_dir: Some(sites.clone()),
                site_overrides_dir: Some(overrides),
                index_files: vec!["index.php".to_string()],
                fallback: vec!["$uri".to_string(), "/index.php?$query_string".to_string()],
                ..ServerConfig::default()
            },
            php: test_php_config(),
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };
        let router = Router::new(&config, test_store(), None, None, None, None, None);
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();

        // `sendy` has the rule → `/l/A/B/C` runs l.php.
        let req = Request::builder()
            .method("GET")
            .uri("/l/A/B/C")
            .header("host", "sendy")
            .body(Empty::<Bytes>::new())
            .unwrap();
        let resp = router.handle(req, addr, false).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(body_text(resp).await.contains("l.php"), "sendy's rule must apply");

        // `other` has no override → no rule → falls through to index.php.
        let req = Request::builder()
            .method("GET")
            .uri("/l/A/B/C")
            .header("host", "other")
            .body(Empty::<Bytes>::new())
            .unwrap();
        let resp = router.handle(req, addr, false).await.unwrap();
        let body = body_text(resp).await;
        assert!(body.contains("index.php"), "the other vhost must be unaffected, got: {body}");
    }

    /// A per-site override with an invalid `[[rewrite]]` rule fails that **one**
    /// site closed (503) rather than routing it without the rule — the same
    /// fail-closed-per-site contract `document_root` follows.
    #[tokio::test]
    async fn per_site_bad_rewrite_makes_the_site_unusable() {
        let base = tempfile::tempdir().unwrap();
        let sites = base.path().join("sites");
        let overrides = base.path().join("overrides");
        std::fs::create_dir_all(&overrides).unwrap();
        write_sendy_docroot(&sites.join("sendy"));
        std::fs::write(
            overrides.join("sendy.toml"),
            "[[rewrite]]\nregex = \"^/l/([a-z\"\nto = \"/l.php?i=${1}\"\n",
        )
        .unwrap();

        let config = Config {
            server: ServerConfig {
                document_root: sites.clone(),
                sites_dir: Some(sites.clone()),
                site_overrides_dir: Some(overrides),
                ..ServerConfig::default()
            },
            php: test_php_config(),
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };
        let router = Router::new(&config, test_store(), None, None, None, None, None);
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();

        let req = Request::builder()
            .method("GET")
            .uri("/")
            .header("host", "sendy")
            .body(Empty::<Bytes>::new())
            .unwrap();
        let resp = router.handle(req, addr, false).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "a bad [[rewrite]] rule must take the one site out of service"
        );
    }

    /// A linked-PHP end-to-end check that the rewritten query reaches `$_GET`
    /// with its slashes intact. Runs only in the PHP-linked (nightly) build;
    /// the stub SAPI cannot execute `l.php`.
    #[cfg(php_linked)]
    #[tokio::test]
    async fn rewrite_populates_get_with_slashes_preserved() {
        let dir = tempfile::tempdir().unwrap();
        // Build the router first (the helper lays down the stub docroot), then
        // replace l.php with a script that echoes what we assert on.
        let router = sendy_single_site_router(dir.path());
        std::fs::write(
            dir.path().join("l.php"),
            b"<?php echo $_GET['i'], '|', $_SERVER['QUERY_STRING'];",
        )
        .unwrap();
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();

        let resp = router.handle(get("/l/AAA/BBB/CCC"), addr, false).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            body_text(resp).await,
            "AAA/BBB/CCC|i=AAA/BBB/CCC",
            "$_GET['i'] and QUERY_STRING must carry the captured slashes unencoded"
        );
    }

    // ── is_php_file edge cases ──────────────────────────────────────

    #[test]
    fn is_php_file_case_insensitive() {
        assert!(is_php_file(Path::new("test.PHP")));
        assert!(is_php_file(Path::new("test.Php")));
    }

    #[test]
    fn is_php_file_false_for_non_php() {
        assert!(!is_php_file(Path::new("test.html")));
        assert!(!is_php_file(Path::new("test.js")));
        assert!(!is_php_file(Path::new("no-extension")));
    }

    // ── gzip_compress edge cases ────────────────────────────────────

    #[test]
    fn gzip_compress_json() {
        let data = r#"{"key": "value", "list": [1,2,3]}"#.repeat(100);
        let compressed = gzip_compress(data.as_bytes(), "application/json", default_compression());
        assert!(compressed.is_some(), "JSON should be compressible");
        assert!(compressed.unwrap().len() < data.len());
    }

    #[test]
    fn gzip_compress_svg() {
        let data = r#"<svg xmlns="http://www.w3.org/2000/svg"><circle r="50"/></svg>"#.repeat(50);
        let compressed = gzip_compress(data.as_bytes(), "image/svg+xml", default_compression());
        assert!(compressed.is_some(), "SVG should be compressible");
    }

    #[test]
    fn gzip_compress_binary_not_compressed() {
        let data = vec![0x89, 0x50, 0x4e, 0x47]; // PNG header
        assert!(gzip_compress(&data, "image/png", default_compression()).is_none());
    }

    // ── etag_matches_value edge cases ───────────────────────────────

    #[test]
    fn etag_matches_empty_if_none_match() {
        assert!(!etag_matches_value("\"v1\"", ""));
    }

    #[test]
    fn etag_matches_strong_etag() {
        assert!(etag_matches_value("\"abc\"", "\"abc\""));
        assert!(!etag_matches_value("\"abc\"", "\"def\""));
    }

    // ── blocked paths edge cases ────────────────────────────────────

    #[test]
    fn blocked_empty_list_blocks_nothing() {
        let blocked: Vec<String> = vec![];
        assert!(!is_path_blocked("/anything", &blocked));
    }

    #[test]
    fn blocked_multiple_patterns() {
        let blocked =
            vec!["/wp-config.php".to_string(), "/vendor/*".to_string(), "/.env".to_string()];
        assert!(is_path_blocked("/wp-config.php", &blocked));
        assert!(is_path_blocked("/vendor/autoload.php", &blocked));
        assert!(is_path_blocked("/.env", &blocked));
        assert!(!is_path_blocked("/index.php", &blocked));
    }

    // ── port parsing edge cases ─────────────────────────────────────

    #[test]
    fn port_from_ipv6_listen_address() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            server: ServerConfig {
                listen: "[::]:9090".to_string(),
                document_root: dir.path().to_path_buf(),
                ..ServerConfig::default()
            },
            php: test_php_config(),
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };
        let router = Router::new(&config, test_store(), None, None, None, None, None);
        assert_eq!(router.server_port, 9090);
    }

    // ── glob_match edge cases ───────────────────────────────────────

    #[test]
    fn glob_match_directory_prefix() {
        assert!(glob_match("/admin/", "/admin/settings"));
        assert!(!glob_match("/admin/", "/other/page"));
    }

    #[test]
    fn glob_match_no_wildcard_exact_only() {
        assert!(glob_match("/index.php", "/index.php"));
        assert!(!glob_match("/index.php", "/index.phps"));
        assert!(!glob_match("/index.php", "/index.ph"));
    }

    // ── Conditional GET consistency (no PHP required) ────────────────

    /// A router with the PHP ETag cache on and `[server.static] etag` as
    /// given. `/index.php` exists; other paths fall back to `=404`.
    fn php_etag_router(dir: &Path, static_etag: bool) -> (Router, Arc<Store>) {
        std::fs::write(dir.join("index.php"), b"<?php echo 1;").unwrap();
        let mut config = Config {
            server: ServerConfig {
                listen: "0.0.0.0:8080".to_string(),
                document_root: dir.to_path_buf(),
                index_files: vec!["index.php".to_string()],
                fallback: vec!["$uri".to_string(), "=404".to_string()],
                ..ServerConfig::default()
            },
            php: test_php_config(),
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };
        config.server.static_files.etag = static_etag;
        config.server.php_etag_cache.enabled = true;
        let store = test_store();
        (Router::new(&config, Arc::clone(&store), None, None, None, None, None), store)
    }

    fn conditional_get(path: &str, if_none_match: &str) -> Request<Empty<Bytes>> {
        Request::builder()
            .method("GET")
            .uri(path)
            .header("if-none-match", if_none_match)
            .body(Empty::<Bytes>::new())
            .unwrap()
    }

    /// `[server.static] etag = false` used to stop the router reading
    /// `If-None-Match` at all, which silently disabled the PHP ETag cache's
    /// 304s as well. The two switches are independent now.
    #[tokio::test]
    async fn static_etag_off_does_not_disable_the_php_etag_cache() {
        let dir = tempfile::tempdir().unwrap();
        let (router, store) = php_etag_router(dir.path(), false);
        store.set(
            php_etag_cache_key("etag:", None, "GET", "/index.php", ""),
            b"\"v1\"".to_vec(),
            None,
        );
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();
        let resp =
            router.handle(conditional_get("/index.php", "\"v1\""), addr, false).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(resp.headers()["etag"], "\"v1\"");
    }

    /// The PHP ETag cache compares weakly, like the static path: a client
    /// holding the `W/` form of a stored strong tag (or vice versa) gets 304.
    #[tokio::test]
    async fn php_etag_cache_matches_weakly() {
        let dir = tempfile::tempdir().unwrap();
        let (router, store) = php_etag_router(dir.path(), true);
        store.set(
            php_etag_cache_key("etag:", None, "GET", "/index.php", ""),
            b"\"v1\"".to_vec(),
            None,
        );
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();
        let resp =
            router.handle(conditional_get("/index.php", "W/\"v1\""), addr, false).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);
    }

    /// The cache's 304 is decided ahead of the request phase, so with a
    /// middleware chain mounted it must not answer: a `jwt`-protected page
    /// must not hand an unauthenticated client a 304 for a known tag.
    #[tokio::test]
    async fn php_etag_cache_never_answers_ahead_of_request_middleware() {
        let dir = tempfile::tempdir().unwrap();
        let (router, store) = php_etag_router(dir.path(), true);
        let jwt = MiddlewareMount {
            library: "jwt".to_string(),
            match_pattern: Some("/index.php".to_string()),
            order: 10,
            config: Some(serde_json::json!({ "secret": "s3cret" })),
        };
        let router = router.with_middleware_chain(Some(chain_with(vec![jwt])));
        store.set(
            php_etag_cache_key("etag:", None, "GET", "/index.php", ""),
            b"\"v1\"".to_vec(),
            None,
        );
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();
        let resp =
            router.handle(conditional_get("/index.php", "\"v1\""), addr, false).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "the gate decides, not the cache");
    }

    /// Worker mode sends front-controller routes (no file on disk) straight
    /// to the worker; the PHP ETag cache used to be skipped for them, so it
    /// never applied to most dynamic pages in worker mode.
    #[tokio::test(start_paused = true)]
    async fn php_etag_cache_applies_to_worker_mode_front_controller_routes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.php"), b"<?php echo 1;").unwrap();
        let mut config = Config {
            server: ServerConfig {
                listen: "0.0.0.0:8080".to_string(),
                document_root: dir.path().to_path_buf(),
                index_files: vec!["index.php".to_string()],
                fallback: vec!["$uri".to_string(), "=404".to_string()],
                ..ServerConfig::default()
            },
            php: test_php_config(),
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };
        config.server.php_etag_cache.enabled = true;
        config.server.timeouts.request = 1;
        let pool = crate::worker_pool::WorkerPool::spawn(
            dir.path().join("worker.php"),
            0,
            500,
            4,
            Duration::from_secs(30),
            Duration::from_secs(60),
            ephpm_config::AdmissionPolicy::Fifo,
        );
        let store = test_store();
        let router = Router::new(&config, Arc::clone(&store), None, None, None, None, Some(pool));
        store.set(
            php_etag_cache_key("etag:", None, "GET", "/blog/hello", ""),
            b"\"post-7\"".to_vec(),
            None,
        );
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();
        let resp =
            router.handle(conditional_get("/blog/hello", "\"post-7\""), addr, false).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::NOT_MODIFIED,
            "a cached tag must short-circuit the worker (no worker runs here, so a miss is a 504)"
        );
    }

    fn php_response(status: u16, headers: &[(&str, &str)]) -> Response<ServerBody> {
        let mut builder = Response::builder().status(status);
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        builder.body(body::buffered(Full::new(Bytes::new()))).unwrap()
    }

    /// Only a 200 that is safe to revalidate on the client's word alone is
    /// stored.
    #[test]
    fn php_etag_storable_rules() {
        assert_eq!(php_etag_storable(&php_response(200, &[("etag", "\"a\"")])), Some("\"a\""));
        assert_eq!(php_etag_storable(&php_response(200, &[])), None, "no ETag");
        assert_eq!(php_etag_storable(&php_response(404, &[("etag", "\"a\"")])), None, "not a 200");
        assert_eq!(
            php_etag_storable(&php_response(200, &[("etag", "\"a\""), ("set-cookie", "s=1")])),
            None,
            "Set-Cookie: a 304 would skip re-issuing per-visitor state"
        );
        for cc in ["no-store", "private", "max-age=0, Private", "private=\"set-cookie\""] {
            assert_eq!(
                php_etag_storable(&php_response(200, &[("etag", "\"a\""), ("cache-control", cc)])),
                None,
                "Cache-Control: {cc}"
            );
        }
        assert_eq!(
            php_etag_storable(&php_response(
                200,
                &[("etag", "\"a\""), ("cache-control", "public, max-age=60")]
            )),
            Some("\"a\"")
        );
    }

    /// A response that is no longer storable drops the stored tag, so a
    /// stale tag cannot keep answering 304 until its TTL; PHP's own 304
    /// leaves it alone.
    #[tokio::test]
    async fn php_etag_cache_update_stores_and_forgets() {
        let dir = tempfile::tempdir().unwrap();
        let (router, store) = php_etag_router(dir.path(), true);
        let key = php_etag_cache_key("etag:", None, "GET", "/p", "");
        let update = |resp: &Response<ServerBody>| {
            router.php_etag_cache_update(None, "GET", "/p", "", resp);
        };

        update(&php_response(200, &[("etag", "\"v1\"")]));
        assert_eq!(store.get(&key).as_deref(), Some(&b"\"v1\""[..]));
        update(&php_response(304, &[]));
        assert_eq!(store.get(&key).as_deref(), Some(&b"\"v1\""[..]), "PHP's own 304 keeps it");
        update(&php_response(200, &[]));
        assert!(store.get(&key).is_none(), "a 200 without an ETag forgets the stale tag");
        update(&php_response(200, &[("etag", "\"v2\"")]));
        update(&php_response(200, &[("etag", "\"v3\""), ("cache-control", "no-store")]));
        assert!(store.get(&key).is_none(), "a no-store response forgets the stale tag");
    }

    // ── ETag cache unit tests (no PHP required) ───────────────────────
    //
    // These tests verify the ETag cache logic in isolation — key
    // generation, store/retrieve, matching, and TTL behavior — without
    // needing a PHP runtime.

    #[test]
    fn etag_cache_key_without_query() {
        let key = php_etag_cache_key("etag:", None, "GET", "/index.php", "");
        assert_eq!(key, "etag::GET:/index.php");
    }

    #[test]
    fn etag_cache_key_with_query() {
        let key = php_etag_cache_key("etag:", None, "GET", "/api/data", "page=1&sort=name");
        assert_eq!(key, "etag::GET:/api/data?page=1&sort=name");
    }

    #[test]
    fn etag_cache_key_head_method() {
        let key = php_etag_cache_key("etag:", None, "HEAD", "/status", "");
        assert_eq!(key, "etag::HEAD:/status");
    }

    #[test]
    fn etag_cache_key_custom_prefix() {
        let key = php_etag_cache_key("cache:", None, "GET", "/page", "");
        assert_eq!(key, "cache::GET:/page");
    }

    /// Two vhosts requesting the identical path must never share an ETag cache
    /// entry (issue #366). Before the site component existed, both sites keyed
    /// `etag:GET:/index.php` and tenant A's content hash could 304 tenant B.
    #[test]
    fn etag_cache_key_two_sites_same_path_never_collide() {
        let a = php_etag_cache_key("etag:", Some("tenant-a"), "GET", "/index.php", "");
        let b = php_etag_cache_key("etag:", Some("tenant-b"), "GET", "/index.php", "");
        assert_ne!(a, b, "two tenants must not share one ETag cache entry");
        assert_eq!(a, "etag:tenant-a:GET:/index.php");
        assert_eq!(b, "etag:tenant-b:GET:/index.php");
    }

    /// The unmatched-host bucket is unreachable by naming a site. The empty
    /// site component is not a spellable key — `is_valid_site_key("")` is
    /// false — so no vhost can be created that lands in it, and it cannot
    /// collide with a named site the way a `_default`-style sentinel could.
    #[test]
    fn etag_cache_key_unmatched_host_bucket_is_unspellable() {
        let none = php_etag_cache_key("etag:", None, "GET", "/index.php", "");
        assert_eq!(none, "etag::GET:/index.php");
        assert!(!is_valid_site_key(""), "empty must stay an unspellable site key");
        // A site literally named `_default` (a legal `sites_dir` directory)
        // gets its own bucket rather than the unmatched-host one.
        let sentinel_named_site =
            php_etag_cache_key("etag:", Some("_default"), "GET", "/index.php", "");
        assert_ne!(none, sentinel_named_site);
    }

    /// A site key that differs only in the vhost dimension still separates
    /// every other dimension of the key — method and query keep working.
    #[test]
    fn etag_cache_key_site_is_orthogonal_to_method_and_query() {
        let a_get = php_etag_cache_key("etag:", Some("a"), "GET", "/x", "");
        let a_head = php_etag_cache_key("etag:", Some("a"), "HEAD", "/x", "");
        let b_get = php_etag_cache_key("etag:", Some("b"), "GET", "/x", "");
        let a_get_q = php_etag_cache_key("etag:", Some("a"), "GET", "/x", "v=2");
        let all = [&a_get, &a_head, &b_get, &a_get_q];
        for (i, left) in all.iter().enumerate() {
            for right in all.iter().skip(i + 1) {
                assert_ne!(left, right, "cache keys must be pairwise distinct");
            }
        }
    }

    #[test]
    fn etag_store_and_retrieve() {
        let store = test_store();
        let key = php_etag_cache_key("etag:", None, "GET", "/test.php", "");

        // Store an ETag.
        store.set(key.clone(), b"\"v1\"".to_vec(), None);

        // Retrieve it.
        let stored = store.get(&key);
        assert!(stored.is_some());
        assert_eq!(stored.unwrap().as_ref(), b"\"v1\"");
    }

    #[test]
    fn etag_store_overwrites_previous() {
        let store = test_store();
        let key = php_etag_cache_key("etag:", None, "GET", "/test.php", "");

        store.set(key.clone(), b"\"v1\"".to_vec(), None);
        store.set(key.clone(), b"\"v2\"".to_vec(), None);

        let stored = store.get(&key);
        assert_eq!(stored.unwrap().as_ref(), b"\"v2\"");
    }

    #[test]
    fn etag_matches_wildcard() {
        assert!(etag_matches_value("\"any\"", "*"));
    }

    #[test]
    fn etag_matches_comma_separated_list() {
        assert!(etag_matches_value("\"v2\"", "\"v1\", \"v2\", \"v3\""));
        assert!(!etag_matches_value("\"v4\"", "\"v1\", \"v2\", \"v3\""));
    }

    #[test]
    fn etag_matches_with_whitespace() {
        assert!(etag_matches_value("\"abc\"", "  \"abc\"  "));
        assert!(etag_matches_value("\"abc\"", "\"def\" , \"abc\""));
    }

    #[test]
    fn etag_no_match_different_values() {
        assert!(!etag_matches_value("\"abc\"", "\"xyz\""));
    }

    #[test]
    fn etag_cache_respects_ttl_zero_as_indefinite() {
        let store = test_store();
        let key = php_etag_cache_key("etag:", None, "GET", "/page", "");

        // TTL of None means indefinite storage.
        store.set(key.clone(), b"\"forever\"".to_vec(), None);

        // Should be retrievable.
        let stored = store.get(&key);
        assert_eq!(stored.unwrap().as_ref(), b"\"forever\"");
    }

    #[test]
    fn etag_cache_different_methods_different_keys() {
        let store = test_store();
        let get_key = php_etag_cache_key("etag:", None, "GET", "/page", "");
        let head_key = php_etag_cache_key("etag:", None, "HEAD", "/page", "");

        store.set(get_key.clone(), b"\"get-v1\"".to_vec(), None);
        store.set(head_key.clone(), b"\"head-v1\"".to_vec(), None);

        assert_eq!(store.get(&get_key).unwrap().as_ref(), b"\"get-v1\"");
        assert_eq!(store.get(&head_key).unwrap().as_ref(), b"\"head-v1\"");
    }

    #[test]
    fn etag_cache_different_paths_different_keys() {
        let store = test_store();
        let key_a = php_etag_cache_key("etag:", None, "GET", "/page-a", "");
        let key_b = php_etag_cache_key("etag:", None, "GET", "/page-b", "");

        store.set(key_a.clone(), b"\"a-v1\"".to_vec(), None);
        store.set(key_b.clone(), b"\"b-v1\"".to_vec(), None);

        assert_eq!(store.get(&key_a).unwrap().as_ref(), b"\"a-v1\"");
        assert_eq!(store.get(&key_b).unwrap().as_ref(), b"\"b-v1\"");
    }

    #[test]
    fn etag_cache_query_string_differentiates() {
        let store = test_store();
        let key_no_qs = php_etag_cache_key("etag:", None, "GET", "/api", "");
        let key_with_qs = php_etag_cache_key("etag:", None, "GET", "/api", "v=2");

        store.set(key_no_qs.clone(), b"\"no-qs\"".to_vec(), None);
        store.set(key_with_qs.clone(), b"\"with-qs\"".to_vec(), None);

        assert_eq!(store.get(&key_no_qs).unwrap().as_ref(), b"\"no-qs\"");
        assert_eq!(store.get(&key_with_qs).unwrap().as_ref(), b"\"with-qs\"");
    }

    #[test]
    fn etag_cache_304_logic_matches_stored() {
        let store = test_store();
        let key = php_etag_cache_key("etag:", None, "GET", "/index.php", "");
        store.set(key.clone(), b"\"cached-v1\"".to_vec(), None);

        // Simulate the cache lookup that happens in handle().
        let stored = store.get(&key);
        assert!(stored.is_some());
        let stored_bytes = stored.unwrap();
        let stored_etag = String::from_utf8_lossy(&stored_bytes);
        let client_tag = "\"cached-v1\"";

        // This should match → 304.
        assert!(etag_matches_value(&stored_etag, client_tag));
    }

    #[test]
    fn etag_cache_304_logic_no_match() {
        let store = test_store();
        let key = php_etag_cache_key("etag:", None, "GET", "/index.php", "");
        store.set(key.clone(), b"\"cached-v1\"".to_vec(), None);

        let stored_bytes = store.get(&key).unwrap();
        let stored_etag = String::from_utf8_lossy(&stored_bytes);
        let client_tag = "\"old-version\"";

        // Different ETag → should not match → execute PHP.
        assert!(!etag_matches_value(&stored_etag, client_tag));
    }

    #[test]
    fn etag_cache_miss_returns_none() {
        let store = test_store();
        let key = php_etag_cache_key("etag:", None, "GET", "/nonexistent.php", "");

        // No entry → cache miss → execute PHP.
        assert!(store.get(&key).is_none());
    }

    #[test]
    fn etag_cache_with_short_ttl() {
        use std::time::Duration;

        let store = test_store();
        let key = php_etag_cache_key("etag:", None, "GET", "/page.php", "");

        // Store with 1-second TTL.
        store.set(key.clone(), b"\"ttl-v1\"".to_vec(), Some(Duration::from_secs(1)));

        // Should be retrievable immediately.
        assert!(store.get(&key).is_some());
    }

    // ── PHP-linked ETag integration tests ────────────────────────────
    //
    // These tests require PHP to be linked. They verify that PHP-set
    // ETags are properly cached in the KV store and matched on
    // subsequent requests.
    //
    // Run with: cargo nextest run -p ephpm-server --run-ignored all

    #[allow(unexpected_cfgs)]
    #[cfg(all(test, php_linked))]
    mod php_etag_tests {
        use ephpm_php::PhpRuntime;
        // `Empty` lives in `http_body_util`, not `hyper::body` — this module
        // is `cfg(php_linked)`, so the wrong path went unnoticed until
        // `Router::handle` became generic over the body type and made
        // `Request<Empty<Bytes>>` a legal argument at all.
        use http_body_util::{BodyExt, Empty};
        use serial_test::serial;

        use super::*;

        /// Helper to read response body bytes
        async fn body_bytes(resp: Response<ServerBody>) -> Vec<u8> {
            resp.into_body().collect().await.unwrap().to_bytes().to_vec()
        }

        /// Helper to create a test request
        fn make_request(
            method: &str,
            path: &str,
            if_none_match: Option<&str>,
        ) -> Request<Empty<Bytes>> {
            let mut builder = Request::builder().method(method).uri(path);
            if let Some(tag) = if_none_match {
                builder = builder.header("if-none-match", tag);
            }
            builder.body(Empty::new()).unwrap()
        }

        #[tokio::test]
        #[serial]
        async fn php_etag_stored_on_first_request() {
            let dir = tempfile::tempdir().unwrap();
            let php_code = r#"<?php
header('ETag: "test-v1"');
echo "content here";
"#;
            fs::write(dir.path().join("index.php"), php_code).unwrap();

            let store = test_store();
            let router = test_router_with_store(dir.path(), Arc::clone(&store));

            let req = make_request("GET", "/index.php", None);
            let addr: SocketAddr = "127.0.0.1:12345".parse().unwrap();
            let resp = router.handle(req, addr, false).await.unwrap();

            // Should be 200 with ETag header
            assert_eq!(resp.status(), StatusCode::OK);
            let etag = resp.headers().get("etag").and_then(|v| v.to_str().ok());
            assert_eq!(etag, Some("\"test-v1\""));

            // ETag should be stored in the KV store
            let key = php_etag_cache_key("etag:", None, "GET", "/index.php", "");
            let stored = store.get(&key);
            assert!(stored.is_some());
            assert_eq!(stored.unwrap(), b"\"test-v1\"");
        }

        #[tokio::test]
        #[serial]
        async fn php_etag_returns_304_on_match() {
            let dir = tempfile::tempdir().unwrap();
            let php_code = r#"<?php
header('ETag: "test-v2"');
// This should NOT execute on the second request
file_put_contents('/tmp/php_executed', 'yes');
echo "should not see this";
"#;
            fs::write(dir.path().join("index.php"), php_code).unwrap();

            let store = test_store();
            let router = test_router_with_store(dir.path(), Arc::clone(&store));

            // Pre-seed the store with an ETag
            let key = php_etag_cache_key("etag:", None, "GET", "/index.php", "");
            store.set(key, b"\"test-v2\"".to_vec(), None);

            // Make request with matching If-None-Match
            let req = make_request("GET", "/index.php", Some("\"test-v2\""));
            let addr: SocketAddr = "127.0.0.1:12345".parse().unwrap();
            let resp = router.handle(req, addr, false).await.unwrap();

            // Should be 304 with no body
            assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);
            let body = body_bytes(resp).await;
            assert!(body.is_empty());
        }

        #[tokio::test]
        #[serial]
        async fn php_etag_executes_php_on_mismatch() {
            let dir = tempfile::tempdir().unwrap();
            let php_code = r#"<?php
header('ETag: "new-version"');
echo "new content";
"#;
            fs::write(dir.path().join("index.php"), php_code).unwrap();

            let store = test_store();
            let router = test_router_with_store(dir.path(), Arc::clone(&store));

            // Pre-seed the store with a different ETag
            let key = php_etag_cache_key("etag:", None, "GET", "/index.php", "");
            store.set(key.clone(), b"\"old-version\"".to_vec(), None);

            // Make request with different If-None-Match
            let req = make_request("GET", "/index.php", Some("\"old-version\""));
            let addr: SocketAddr = "127.0.0.1:12345".parse().unwrap();
            let resp = router.handle(req, addr, false).await.unwrap();

            // Should be 200 with new ETag
            assert_eq!(resp.status(), StatusCode::OK);
            let etag = resp.headers().get("etag").and_then(|v| v.to_str().ok());
            assert_eq!(etag, Some("\"new-version\""));

            // Store should be updated
            let stored = store.get(&key);
            assert_eq!(stored.unwrap(), b"\"new-version\"");
        }

        #[tokio::test]
        #[serial]
        async fn php_no_etag_header_not_stored() {
            let dir = tempfile::tempdir().unwrap();
            let php_code = r#"<?php
// No ETag header
echo "no etag";
"#;
            fs::write(dir.path().join("index.php"), php_code).unwrap();

            let store = test_store();
            let router = test_router_with_store(dir.path(), Arc::clone(&store));

            let req = make_request("GET", "/index.php", None);
            let addr: SocketAddr = "127.0.0.1:12345".parse().unwrap();
            let resp = router.handle(req, addr, false).await.unwrap();

            // Should be 200 with no ETag header
            assert_eq!(resp.status(), StatusCode::OK);
            assert!(resp.headers().get("etag").is_none());

            // KV store should not have an entry for this path
            let key = php_etag_cache_key("etag:", None, "GET", "/index.php", "");
            assert!(store.get(&key).is_none());
        }

        #[tokio::test]
        #[serial]
        async fn php_etag_not_cached_for_post() {
            let dir = tempfile::tempdir().unwrap();
            let php_code = r#"<?php
header('ETag: "post-etag"');
echo "post response";
"#;
            fs::write(dir.path().join("index.php"), php_code).unwrap();

            let store = test_store();
            let router = test_router_with_store(dir.path(), Arc::clone(&store));

            let req = make_request("POST", "/index.php", None);
            let addr: SocketAddr = "127.0.0.1:12345".parse().unwrap();
            let resp = router.handle(req, addr, false).await.unwrap();

            // POST should execute normally and return 200
            assert_eq!(resp.status(), StatusCode::OK);

            // POST responses should NOT be cached in KV store (only GET/HEAD)
            let key = php_etag_cache_key("etag:", None, "POST", "/index.php", "");
            assert!(store.get(&key).is_none());
        }
    }

    // ── virtual host resolution ──────────────────────────────────────

    #[test]
    fn vhost_resolves_to_site_directory() {
        let dir = tempfile::tempdir().unwrap();
        let sites = dir.path().join("sites");
        let site_dir = sites.join("example.com");
        fs::create_dir_all(&site_dir).unwrap();
        fs::write(site_dir.join("index.html"), "<html>hi</html>").unwrap();

        let config = Config {
            server: ServerConfig {
                listen: "0.0.0.0:8080".to_string(),
                document_root: dir.path().to_path_buf(),
                sites_dir: Some(sites),
                ..ServerConfig::default()
            },
            php: test_php_config(),
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };
        let router = Router::new(&config, test_store(), None, None, None, None, None);

        let doc_root = router.resolve_site("example.com").roots.document_root;
        assert_eq!(doc_root, site_dir);
    }

    #[test]
    fn vhost_fallback_to_default() {
        let dir = tempfile::tempdir().unwrap();
        let sites = dir.path().join("sites");
        fs::create_dir_all(&sites).unwrap();

        let config = Config {
            server: ServerConfig {
                listen: "0.0.0.0:8080".to_string(),
                document_root: dir.path().to_path_buf(),
                sites_dir: Some(sites),
                ..ServerConfig::default()
            },
            php: test_php_config(),
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };
        let router = Router::new(&config, test_store(), None, None, None, None, None);

        let doc_root = router.resolve_site("unknown.com").roots.document_root;
        assert_eq!(doc_root, dir.path());
    }

    #[test]
    fn vhost_strips_port() {
        let dir = tempfile::tempdir().unwrap();
        let sites = dir.path().join("sites");
        let site_dir = sites.join("example.com");
        fs::create_dir_all(&site_dir).unwrap();

        let config = Config {
            server: ServerConfig {
                listen: "0.0.0.0:8080".to_string(),
                document_root: dir.path().to_path_buf(),
                sites_dir: Some(sites),
                ..ServerConfig::default()
            },
            php: test_php_config(),
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };
        let router = Router::new(&config, test_store(), None, None, None, None, None);

        let doc_root = router.resolve_site("example.com:8080").roots.document_root;
        assert_eq!(doc_root, site_dir);
    }

    #[test]
    fn vhost_case_insensitive() {
        let dir = tempfile::tempdir().unwrap();
        let sites = dir.path().join("sites");
        let site_dir = sites.join("example.com");
        fs::create_dir_all(&site_dir).unwrap();

        let config = Config {
            server: ServerConfig {
                listen: "0.0.0.0:8080".to_string(),
                document_root: dir.path().to_path_buf(),
                sites_dir: Some(sites),
                ..ServerConfig::default()
            },
            php: test_php_config(),
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };
        let router = Router::new(&config, test_store(), None, None, None, None, None);

        let doc_root = router.resolve_site("Example.COM").roots.document_root;
        assert_eq!(doc_root, site_dir);
    }

    #[test]
    fn vhost_empty_sites_dir_uses_default() {
        let dir = tempfile::tempdir().unwrap();

        let config = Config {
            server: ServerConfig {
                listen: "0.0.0.0:8080".to_string(),
                document_root: dir.path().to_path_buf(),
                sites_dir: None,
                ..ServerConfig::default()
            },
            php: test_php_config(),
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };
        let router = Router::new(&config, test_store(), None, None, None, None, None);

        let doc_root = router.resolve_site("anything.com").roots.document_root;
        assert_eq!(doc_root, dir.path());
    }

    #[test]
    fn vhost_fallback_resolves_files_from_site_root() {
        let dir = tempfile::tempdir().unwrap();
        let sites = dir.path().join("sites");
        let site_dir = sites.join("myblog.com");
        fs::create_dir_all(&site_dir).unwrap();
        fs::write(site_dir.join("index.php"), "<?php echo 'hi';").unwrap();

        let config = Config {
            server: ServerConfig {
                listen: "0.0.0.0:8080".to_string(),
                document_root: dir.path().to_path_buf(),
                sites_dir: Some(sites),
                ..ServerConfig::default()
            },
            php: test_php_config(),
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };
        let router = Router::new(&config, test_store(), None, None, None, None, None);

        let ResolvedSite { roots, index_files, fallback, .. } = router.resolve_site("myblog.com");
        let doc_root = roots.document_root;
        let resolved = router.resolve_fallback("/", "", &doc_root, index_files, fallback);
        assert!(
            matches!(resolved, Resolved::File(p) if p == site_dir.join("index.php")),
            "fallback should resolve index.php from site directory"
        );
    }

    /// The default `fallback` chain hits the filesystem once per distinct path
    /// within a resolution, with the same outcome as uncached lookups.
    #[test]
    fn fallback_resolution_stats_each_path_once() {
        let default_chain: Vec<String> =
            vec!["$uri".into(), "$uri/".into(), "/index.php?$query_string".into()];
        let index_files: Vec<String> = vec!["index.php".into(), "index.html".into()];

        // Worker-mode shape: the document root has no front controller, so
        // `/` probes root + both index files for `$uri`, the same again for
        // `$uri/` (`//`), then `/index.php`. Seven lookups before; three now.
        let empty = tempfile::tempdir().unwrap();
        let mut memo = FsKindMemo::default();
        let resolved = Router::resolve_fallback_in(
            &mut memo,
            "/",
            "",
            empty.path(),
            &index_files,
            &default_chain,
        );
        assert!(matches!(resolved, Resolved::Status(404)));
        assert_eq!(memo.stats, 3, "docroot, index.php, index.html — each once");

        // A route that is not a file: `$uri` and `$uri/` name the same path
        // (one lookup answers both is_file and is_dir), then the front
        // controller. Three lookups before; two now.
        let mut memo = FsKindMemo::default();
        let resolved = Router::resolve_fallback_in(
            &mut memo,
            "/postgres/orders",
            "a=1",
            empty.path(),
            &index_files,
            &default_chain,
        );
        assert!(matches!(resolved, Resolved::Status(404)));
        assert_eq!(memo.stats, 2);

        // Outcomes are unchanged where the files exist.
        let site = tempfile::tempdir().unwrap();
        fs::write(site.path().join("index.php"), "<?php").unwrap();
        fs::create_dir(site.path().join("docs")).unwrap();
        fs::write(site.path().join("docs").join("index.html"), "<p>").unwrap();
        fs::write(site.path().join("style.css"), "a{}").unwrap();
        let resolve = |uri: &str| {
            Router::resolve_fallback_in(
                &mut FsKindMemo::default(),
                uri,
                "",
                site.path(),
                &index_files,
                &default_chain,
            )
        };
        assert!(matches!(resolve("/"), Resolved::File(p) if p == site.path().join("index.php")));
        assert!(
            matches!(resolve("/docs/"), Resolved::File(p) if p == site.path().join("docs").join("index.html"))
        );
        assert!(
            matches!(resolve("/style.css"), Resolved::File(p) if p == site.path().join("style.css"))
        );
        // A directory requested without the slash falls through `$uri` (not a
        // file) to `$uri/` and finds its index.
        assert!(
            matches!(resolve("/docs"), Resolved::File(p) if p == site.path().join("docs").join("index.html"))
        );
        // Unknown path → the front controller.
        assert!(
            matches!(resolve("/nope"), Resolved::File(p) if p == site.path().join("index.php"))
        );

        // Directory probe FIRST (nginx-style `try_files $uri/ $uri`): probing
        // `style.css/` fails (ENOTDIR) but must not make the following
        // `$uri` probe miss the real file — `Path` equality ignores the
        // trailing slash, so a naive memo would answer `style.css` from the
        // `style.css/` lookup and route the asset to the front controller.
        let dir_first: Vec<String> =
            vec!["$uri/".into(), "$uri".into(), "/index.php?$query_string".into()];
        let resolve_dir_first = |uri: &str| {
            Router::resolve_fallback_in(
                &mut FsKindMemo::default(),
                uri,
                "",
                site.path(),
                &index_files,
                &dir_first,
            )
        };
        assert!(
            matches!(resolve_dir_first("/style.css"), Resolved::File(p) if p == site.path().join("style.css"))
        );
        assert!(
            matches!(resolve_dir_first("/index.php"), Resolved::File(p) if p == site.path().join("index.php"))
        );
        assert!(
            matches!(resolve_dir_first("/docs"), Resolved::File(p) if p == site.path().join("docs").join("index.html"))
        );
        assert!(
            matches!(resolve_dir_first("/nope"), Resolved::File(p) if p == site.path().join("index.php"))
        );

        // A trailing `.` segment can only name a directory, exactly as the
        // uncached lookups saw it: `style.css/.` is not a file, so the request
        // falls through to the front controller.
        assert!(
            matches!(resolve("/style.css/."), Resolved::File(p) if p == site.path().join("index.php"))
        );
    }

    #[test]
    fn vhost_lazy_discovery_finds_new_directory() {
        let dir = tempfile::tempdir().unwrap();
        let sites = dir.path().join("sites");
        fs::create_dir_all(&sites).unwrap();

        // Create router with empty sites_dir — no sites at startup.
        let config = Config {
            server: ServerConfig {
                listen: "0.0.0.0:8080".to_string(),
                document_root: dir.path().to_path_buf(),
                sites_dir: Some(sites.clone()),
                ..ServerConfig::default()
            },
            php: test_php_config(),
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };
        let router = Router::new(&config, test_store(), None, None, None, None, None);

        // Host doesn't exist yet — should fall back to default.
        let doc_root = router.resolve_site("new-site.com").roots.document_root;
        assert_eq!(doc_root, dir.path());

        // Create the directory AFTER router startup (simulates switchboard deploying).
        let new_site = sites.join("new-site.com");
        fs::create_dir_all(&new_site).unwrap();
        fs::write(new_site.join("index.html"), "<html>live!</html>").unwrap();

        // A negative-lookup cache entry with an `UNKNOWN_SITE_TTL`
        // window would keep serving the fall-back for up to a
        // minute; drop it directly here so the test stays fast
        // without weakening the TTL for prod. Bot probes are the
        // reason the cache exists; a legitimate switchboard deploy
        // in prod sees the site come alive on the next miss after
        // the TTL elapses.
        router.unknown_site_cache.clear();

        // Now it should be discovered lazily.
        let doc_root = router.resolve_site("new-site.com").roots.document_root;
        assert_eq!(doc_root, new_site);
    }

    #[test]
    fn vhost_lazy_discovery_teardown() {
        let dir = tempfile::tempdir().unwrap();
        let sites = dir.path().join("sites");
        let site_dir = sites.join("temp-site.com");
        fs::create_dir_all(&site_dir).unwrap();

        let config = Config {
            server: ServerConfig {
                listen: "0.0.0.0:8080".to_string(),
                document_root: dir.path().to_path_buf(),
                sites_dir: Some(sites),
                ..ServerConfig::default()
            },
            php: test_php_config(),
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };
        let router = Router::new(&config, test_store(), None, None, None, None, None);

        // Site exists — should resolve.
        let doc_root = router.resolve_site("temp-site.com").roots.document_root;
        assert_eq!(doc_root, site_dir);

        // Delete the directory (simulates switchboard tearing down).
        fs::remove_dir_all(&site_dir).unwrap();

        // Should fall back to default now.
        let doc_root = router.resolve_site("temp-site.com").roots.document_root;
        assert_eq!(doc_root, dir.path());
    }

    // ── Per-site overrides (`[server] site_overrides_dir`) ─────────

    /// A multi-tenant fleet: `sites/` for tenant checkouts and `overrides/`
    /// **beside** it (never inside), which is the placement the whole design
    /// rests on.
    struct Fleet {
        dir: tempfile::TempDir,
        sites: PathBuf,
        overrides: PathBuf,
    }

    fn fleet() -> Fleet {
        let dir = tempfile::tempdir().unwrap();
        let sites = dir.path().join("sites");
        let overrides = dir.path().join("overrides");
        fs::create_dir_all(&sites).unwrap();
        fs::create_dir_all(&overrides).unwrap();
        Fleet { dir, sites, overrides }
    }

    impl Fleet {
        /// Create a vhost directory with the given subdirectories.
        fn site(&self, key: &str, subdirs: &[&str]) -> PathBuf {
            let container = self.sites.join(key);
            fs::create_dir_all(&container).unwrap();
            for sub in subdirs {
                fs::create_dir_all(container.join(sub)).unwrap();
            }
            container
        }

        /// Write the operator-owned override for `key`.
        fn override_for(&self, key: &str, text: &str) {
            fs::write(self.overrides.join(format!("{key}.toml")), text).unwrap();
        }

        fn remove_override(&self, key: &str) {
            fs::remove_file(self.overrides.join(format!("{key}.toml"))).unwrap();
        }

        /// Router with overrides enabled.
        fn router(&self) -> Router {
            self.build(Some(self.overrides.clone()))
        }

        /// Router with the mechanism switched off.
        fn router_without_overrides(&self) -> Router {
            self.build(None)
        }

        /// Router in persistent worker mode, where a per-site
        /// `auto_prepend_file` has no per-request position to run in.
        fn worker_router(&self) -> Router {
            self.build_with_php(
                Some(self.overrides.clone()),
                PhpConfig { mode: ephpm_config::PhpMode::Worker, ..test_php_config() },
            )
        }

        /// Drop a PHP file into a site container, creating parents. Returns the
        /// path in the spelling the override resolver produces.
        fn php(&self, key: &str, relative: &str) -> PathBuf {
            let path = self.sites.join(key).join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, b"<?php $_SERVER['PREVIEW'] = 1;").unwrap();
            path.canonicalize().map(ephpm_config::strip_verbatim_prefix).unwrap()
        }

        fn build(&self, overrides_dir: Option<PathBuf>) -> Router {
            self.build_with_php(overrides_dir, test_php_config())
        }

        fn build_with_php(&self, overrides_dir: Option<PathBuf>, php: PhpConfig) -> Router {
            let config = Config {
                server: ServerConfig {
                    listen: "0.0.0.0:8080".to_string(),
                    document_root: self.dir.path().to_path_buf(),
                    sites_dir: Some(self.sites.clone()),
                    site_overrides_dir: overrides_dir,
                    ..ServerConfig::default()
                },
                php,
                db: DbConfig::default(),
                kv: KvConfig::default(),
                cluster: ClusterConfig::default(),
                middleware: Vec::new(),
                opcache: ephpm_config::OpcacheConfig::default(),
                cron: ephpm_config::CronConfig::default(),
                source_path: None,
            };
            Router::new(&config, test_store(), None, None, None, None, None)
        }
    }

    /// Wire an in-memory KV store into the middleware host table, as `serve()`
    /// always does. First call in the test binary wins; every test shares it.
    fn wire_middleware_kv() {
        ephpm_middleware::host::set_kv_store(&ephpm_kv::store::Store::new(
            ephpm_kv::store::StoreConfig::default(),
        ));
    }

    /// Issue #487, end to end through the real router: a `[preview_auth]`
    /// override gates a preview on BOTH the static-file path and the PHP path,
    /// fail-closed, and a credential is bound to its own site.
    ///
    /// The **static** assertion is the one the whole design turns on: before
    /// #395 the request phase never ran on static files, so a preview's
    /// `wp-content/uploads/*` was world-readable to anyone who guessed the host.
    /// Here an unauthenticated `GET /secret.png` on a gated site is redirected
    /// to login and the file's bytes never leave disk. On pre-change code (no
    /// `preview_gate` wired into `static_request_phase`) the file is served and
    /// this fails.
    ///
    /// The credential used is a share capability token (`mint_share_token`, the
    /// public reference minter) — a valid site-bound credential that exercises
    /// the same `Hs256Policy` + `site` binding an OAuth session cookie does. The
    /// session-vs-share distinction, expiry and revocation are unit-tested in
    /// `ephpm_middleware_builtins::preview_gate`.
    #[tokio::test]
    async fn preview_auth_gates_static_and_php_fail_closed() {
        use ephpm_middleware_builtins::preview_gate::mint_share_token;

        // 32-byte literal secret (min length). A real deployment uses
        // `env:`/`file:` so the secret is not in the override file.
        const SECRET: &str = "0123456789abcdef0123456789abcdef";
        let now =
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let token =
            |site: &str| mint_share_token(SECRET.as_bytes(), site, "jti-1", now, now + 3600);
        // Share-token revocation reads KV and fails closed when it cannot;
        // `serve()` always wires a store, so the fixture must too.
        wire_middleware_kv();

        let f = fleet();
        // Gated preview: a static asset and a PHP entrypoint.
        let gated = f.site("pr-1.preview.test", &[]);
        fs::write(gated.join("secret.png"), b"SENSITIVE-BYTES").unwrap();
        fs::write(gated.join("index.php"), b"<?php echo 'php-ran';").unwrap();
        f.override_for(
            "pr-1.preview.test",
            &format!(
                "[preview_auth]\nsession_secret = \"{SECRET}\"\nlogin_url = \"/auth/github/login\"\n"
            ),
        );
        // Ungated preview, same asset name — the control.
        let open = f.site("open.preview.test", &[]);
        fs::write(open.join("secret.png"), b"PUBLIC-BYTES").unwrap();

        let router = f.router();
        // Loopback client so `require_https` (default on) does not itself 403 an
        // http test — the redirect we assert is the gate's auth verdict.
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();

        let get = |host: &str, uri: &str, cookie: Option<&str>| {
            let mut b = Request::builder().method("GET").uri(uri).header("host", host);
            if let Some(c) = cookie {
                b = b.header("cookie", format!("ephpm_session={c}"));
            }
            b.body(Empty::<Bytes>::new()).unwrap()
        };

        // 1. STATIC, no credential → redirect to login; bytes never served.
        let resp = router
            .handle(get("pr-1.preview.test", "/secret.png", None), addr, false)
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FOUND, "unauthenticated static must redirect");
        assert!(resp.headers().get("location").is_some(), "a login redirect target");
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        assert_ne!(&body[..], b"SENSITIVE-BYTES", "the gated file's bytes must never leave disk");

        // 2. PHP, no credential → redirect BEFORE the engine runs (so this holds
        // even in stub mode: the gate short-circuits ahead of PHP dispatch).
        let resp =
            router.handle(get("pr-1.preview.test", "/index.php", None), addr, false).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FOUND, "unauthenticated PHP must redirect");

        // 3. STATIC, valid credential for THIS site → served.
        let tok = token("pr-1.preview.test");
        let resp = router
            .handle(get("pr-1.preview.test", "/secret.png", Some(&tok)), addr, false)
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "a valid credential must be admitted");
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&body[..], b"SENSITIVE-BYTES");

        // 4. STATIC, credential minted for ANOTHER preview → rejected (#396
        // cross-tenant binding, end to end through the router).
        let wrong = token("some-other-preview");
        let resp = router
            .handle(get("pr-1.preview.test", "/secret.png", Some(&wrong)), addr, false)
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::FOUND,
            "a credential for another preview must not open this one"
        );

        // 5. Ungated preview → served with no credential at all.
        let resp = router
            .handle(get("open.preview.test", "/secret.png", None), addr, false)
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "an ungated site must serve normally");
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&body[..], b"PUBLIC-BYTES");
    }

    /// The composition regression guard for the preview-access-gate fleet — the
    /// incident that motivated `endpoints_only` (PR #504).
    ///
    /// The intended MIXED public/private preview fleet mounts the `github-auth`
    /// **issuer** ONCE, globally, as `access = "per-preview"` +
    /// `endpoints_only = true`: a *passive* issuer that serves only its own
    /// `/_ephpm/auth/*` endpoints and passes content through. Each **private**
    /// preview additionally carries a per-site `[preview_auth]` override, which
    /// the router turns into a per-site `preview-gate` verifier that redirects
    /// unauthenticated requests to the passive issuer's login. A **public**
    /// preview has no override → no verifier → the passive issuer lets it
    /// through, so it stays open.
    ///
    /// The incident: the gate was deployed with the issuer mounted globally but
    /// WITHOUT `endpoints_only` and with no per-site overrides — so the one
    /// global, *content-gating* issuer 403'd/redirected EVERY preview (nothing
    /// carried a session yet), a full preview outage. It was rolled back. No
    /// test asserted the **composed** behaviour, so nothing caught it.
    ///
    /// This drives the REAL composition end to end through [`Router::handle`]:
    /// the actual `github-auth` cdylib, `dlopen`ed as the global chain exactly
    /// as a release does, in `endpoints_only` + `per-preview` mode, together
    /// with the router's per-site verifier injection from `[preview_auth]`. It
    /// is not a re-test of `route()` in isolation (PR #504 unit-tests that): the
    /// property here is that the passive global issuer and the per-site verifier
    /// **coexist** — public open, private gated — on one router.
    ///
    /// The `github-auth` issuer now lives in its own repository
    /// (`github.com/ephpm/middleware-github-auth`) and is no longer built by
    /// this workspace, so this test dlopens a **provided** cdylib rather than
    /// one it can build itself. Point it at the module (the external repo's
    /// `github-auth.linux-x86_64.so` release asset, or a local
    /// `cargo build -p ephpm-middleware-github-auth --lib`) with the
    /// `EPHPM_GITHUB_AUTH_CDYLIB` env var; the coordinated release/preview CI
    /// sets it. When it is unset the test **skips loudly** — the ePHPm-side
    /// composition it guards (passive global issuer + per-site verifier) can
    /// only be exercised end to end with the real module present, and coupling
    /// the default core build to fetching an out-of-tree repo is exactly what
    /// the extraction avoids.
    #[tokio::test]
    async fn passive_issuer_and_per_site_verifier_compose_public_open_private_gated() {
        use ephpm_middleware_builtins::preview_gate::mint_share_token;

        // Coupled by design: the issuer signs sessions with `session_secret` and
        // the per-site verifier checks them with the SAME key (32-byte floor).
        const SECRET: &str = "0123456789abcdef0123456789abcdef";
        let now =
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();

        // The github-auth cdylib is supplied out-of-band (see the doc comment):
        // the crate moved to github.com/ephpm/middleware-github-auth and is not
        // built by this workspace. `EPHPM_GITHUB_AUTH_CDYLIB` names the module
        // file; absent → skip loudly (this composition needs the real issuer).
        let Some(built) = std::env::var_os("EPHPM_GITHUB_AUTH_CDYLIB").map(PathBuf::from) else {
            eprintln!(
                "SKIP passive_issuer_and_per_site_verifier_compose_*: set \
                 EPHPM_GITHUB_AUTH_CDYLIB to the github-auth module \
                 (github.com/ephpm/middleware-github-auth release asset \
                 `github-auth.linux-x86_64.so`, or a local \
                 `cargo build -p ephpm-middleware-github-auth --lib`) to run it."
            );
            return;
        };
        let dll = built
            .file_name()
            .map_or_else(|| "github_auth".to_string(), |n| n.to_string_lossy().into_owned());
        assert!(
            built.is_file(),
            "EPHPM_GITHUB_AUTH_CDYLIB points at {} but no file is there — it must name the \
             github-auth cdylib this composition test dlopens.",
            built.display()
        );
        // Stage a private copy: `declare!` keeps a module's config/host table in
        // `OnceLock`s keyed by (device, inode), and staging keeps this load from
        // aliasing any other test's — and, on Windows, from locking the shared
        // artifact. Must outlive the chain (which holds the library open).
        let stage = tempfile::tempdir().expect("stage dir for the cdylib");
        let staged = stage.path().join(&dll);
        fs::copy(&built, &staged).expect("copy cdylib into staging dir");

        // The passive global issuer: `per-preview` + `endpoints_only`, with the
        // minimal valid apex-flow config (single OAuth App, one callback host).
        // `github_base` is loopback so nothing here can reach the network.
        let issuer = ephpm_config::MiddlewareMount {
            library: staged.to_string_lossy().into_owned(),
            match_pattern: None,
            order: 10,
            config: Some(serde_json::json!({
                "client_id": "Iv1.testclient",
                "client_secret": "test-client-secret",
                "session_secret": SECRET,
                "access": "per-preview",
                "endpoints_only": true,
                "github_base": "http://127.0.0.1:1",
                "github_api_base": "http://127.0.0.1:1",
                "redirect_uri": "https://apex.preview.test/_ephpm/auth/github/callback",
                "cookie_domain": "preview.test",
            })),
        };
        let chain = crate::middleware::MiddlewareChain::load(&[issuer]).expect(
            "the github-auth issuer must load as the global chain in per-preview/endpoints_only \
             mode",
        );

        let f = fleet();
        // PRIVATE preview: a per-site `[preview_auth]` override → gated. Its
        // `login_url` is the passive issuer's login path, and the issuer's own
        // endpoints are exempt from the per-site gate so the OAuth round trip is
        // never redirected back to login.
        let priv_site = f.site("pr-1.preview.test", &[]);
        fs::write(priv_site.join("secret.png"), b"PRIVATE-BYTES").unwrap();
        fs::write(priv_site.join("index.php"), b"<?php echo 'php-ran';").unwrap();
        f.override_for(
            "pr-1.preview.test",
            &format!(
                "[preview_auth]\n\
                 session_secret = \"{SECRET}\"\n\
                 repo = \"acme/web\"\n\
                 login_url = \"/_ephpm/auth/github/login\"\n\
                 exempt_paths = [\"/_ephpm/auth/github/login\", \"/_ephpm/auth/github/callback\"]\n"
            ),
        );
        // PUBLIC preview: NO override → nothing gates it. This is the exact
        // shape whose absence caused the outage.
        let open_site = f.site("open.preview.test", &[]);
        fs::write(open_site.join("hello.txt"), b"PUBLIC-BYTES").unwrap();

        let router = f.router().with_middleware_chain(Some(Arc::new(chain)));
        // Loopback client so the per-site gate's default `require_https` does not
        // itself 403 an http test — the verdict we assert is the gate's auth
        // decision, not a transport rejection.
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();

        let get = |host: &str, uri: &str, cookie: Option<&str>| {
            let mut b = Request::builder().method("GET").uri(uri).header("host", host);
            if let Some(c) = cookie {
                b = b.header("cookie", format!("ephpm_session={c}"));
            }
            b.body(Empty::<Bytes>::new()).unwrap()
        };

        // ── Property 1: PUBLIC preview PASSES THROUGH. ───────────────────────
        // The incident property. With `endpoints_only` the passive issuer lets
        // unauthenticated content through, so the public site's static file is
        // served. WITHOUT `endpoints_only` this request would 302 to GitHub
        // login (the outage) — this assertion is what would have caught it.
        let resp =
            router.handle(get("open.preview.test", "/hello.txt", None), addr, false).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "a PUBLIC preview (no [preview_auth]) must pass through the passive issuer, not be \
             gated — the exact property whose absence caused the outage"
        );
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&body[..], b"PUBLIC-BYTES", "the public preview's content must be served");

        // ── Property 2: PRIVATE preview is GATED by its per-site verifier. ───
        // Unauthenticated static → redirect to login; bytes never served.
        let resp = router
            .handle(get("pr-1.preview.test", "/secret.png", None), addr, false)
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::FOUND,
            "a PRIVATE preview must be gated by its per-site verifier even though the global \
             issuer is passive"
        );
        assert!(resp.headers().get("location").is_some(), "a login redirect target");
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        assert_ne!(&body[..], b"PRIVATE-BYTES", "the gated file's bytes must never leave disk");

        // Unauthenticated PHP entrypoint → redirect BEFORE the engine runs (so
        // this holds in stub mode too: the gate short-circuits ahead of PHP).
        let resp =
            router.handle(get("pr-1.preview.test", "/index.php", None), addr, false).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::FOUND,
            "unauthenticated PHP on a gated preview redirects"
        );

        // A valid session credential for THIS site → admitted. Minted with the
        // shared secret via the public reference minter, exactly as the existing
        // per-site gate tests do.
        let tok =
            mint_share_token(SECRET.as_bytes(), "pr-1.preview.test", "jti-comp", now, now + 3600);
        let resp = router
            .handle(get("pr-1.preview.test", "/secret.png", Some(&tok)), addr, false)
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "a valid session credential for this preview must be admitted through the gate"
        );
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&body[..], b"PRIVATE-BYTES");

        // ── Property 3: `endpoints_only` is endpoint-SELECTIVE. ──────────────
        // The passive issuer's own login endpoint still starts the OAuth flow
        // (it does not pass through). On the private vhost it is reached via the
        // auth namespace, which runs the global chain but not the per-site gate,
        // and the router carries the site's `repo` on the trusted channel so the
        // per-preview issuer can start the login rather than fail closed.
        let resp = router
            .handle(get("pr-1.preview.test", "/_ephpm/auth/github/login", None), addr, false)
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::FOUND,
            "the issuer's own login endpoint must start the OAuth flow, not pass content through"
        );
        let location = resp
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .expect("login must carry a Location");
        assert!(
            location.contains("/login/oauth/authorize"),
            "login must 302 to the GitHub authorize endpoint, got {location:?}"
        );

        // `stage` must outlive the loaded library; drop after the router.
        drop(router);
        drop(stage);
    }

    /// Issue #487, WebSocket half: the preview gate guards the WS **upgrade**
    /// too. A native WebSocket runs the same per-site PHP against the same
    /// per-site database/KV, so an ungated upgrade to a gated preview would leak
    /// that tenant's data (the `wordpress-sample` activity ticker queries its
    /// own DB). An unauthenticated upgrade is refused (non-101); an
    /// authenticated one passes the gate (and then 404s here only because this
    /// site ships no websocket entrypoint — proving the gate let it through).
    #[tokio::test]
    async fn preview_auth_gates_the_websocket_upgrade() {
        use ephpm_middleware_builtins::preview_gate::mint_share_token;

        const SECRET: &str = "0123456789abcdef0123456789abcdef";
        let now =
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let tok =
            mint_share_token(SECRET.as_bytes(), "pr-9.preview.test", "jti-ws", now, now + 3600);
        wire_middleware_kv();

        let f = fleet();
        f.site("pr-9.preview.test", &[]); // no websocket entrypoint on disk
        f.override_for(
            "pr-9.preview.test",
            &format!(
                "[preview_auth]\nsession_secret = \"{SECRET}\"\n\
                 login_url = \"/_ephpm/auth/github/login\"\n"
            ),
        );

        let ws = crate::websocket::WsRuntime::new(&ephpm_config::WebSocketConfig {
            enabled: true,
            ..ephpm_config::WebSocketConfig::default()
        })
        .map(std::sync::Arc::new);
        assert!(ws.is_some(), "websocket must be enabled for this test");
        let router = f.router().with_websocket(ws);
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();

        let upgrade = |cookie: Option<&str>| {
            let mut b = Request::builder()
                .method("GET")
                .uri("/ws")
                .header("host", "pr-9.preview.test")
                .header("connection", "keep-alive, Upgrade")
                .header("upgrade", "websocket")
                .header("sec-websocket-version", "13")
                .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==");
            if let Some(c) = cookie {
                b = b.header("cookie", format!("ephpm_session={c}"));
            }
            b.body(Empty::<Bytes>::new()).unwrap()
        };

        // Unauthenticated upgrade → refused by the gate (302), never a 101.
        let resp = router.handle(upgrade(None), addr, false).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::FOUND,
            "an unauthenticated WS upgrade to a gated preview must be refused, not upgraded"
        );

        // Authenticated upgrade → gate passes; the WS handler then 404s because
        // this site has no `websocket_files` entrypoint. A 404 (not 302) proves
        // the gate admitted it and handed off to the upgrade handler.
        let resp = router.handle(upgrade(Some(&tok)), addr, false).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::NOT_FOUND,
            "an authenticated upgrade passes the gate (then 404s: no websocket entrypoint here)"
        );
    }

    /// A broken `[preview_auth]` takes the one preview out of service (503) —
    /// fail-closed — rather than serving it ungated. Uses an unresolvable
    /// `env:` secret; the site's static asset must not be served.
    #[tokio::test]
    async fn a_broken_preview_auth_returns_503_not_the_content() {
        let f = fleet();
        let gated = f.site("pr-2.preview.test", &[]);
        fs::write(gated.join("secret.png"), b"SENSITIVE-BYTES").unwrap();
        f.override_for(
            "pr-2.preview.test",
            "[preview_auth]\n\
             session_secret = \"env:EPHPM_TEST_UNSET_GATE_SECRET\"\n\
             login_url = \"/auth/github/login\"\n",
        );
        let router = f.router();
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();
        let req = Request::builder()
            .method("GET")
            .uri("/secret.png")
            .header("host", "pr-2.preview.test")
            .body(Empty::<Bytes>::new())
            .unwrap();
        let resp = router.handle(req, addr, false).await.unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE, "a broken gate must 503");
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        assert_ne!(&body[..], b"SENSITIVE-BYTES");
    }

    /// A site whose override declares `document_root = "web"` serves from it —
    /// and its container is still the vhost directory.
    #[test]
    fn site_override_moves_document_root_and_keeps_container() {
        let f = fleet();
        let site = f.site("laravel.test", &["web", "vendor"]);
        f.override_for("laravel.test", "document_root = \"web\"\n");

        let router = f.router();
        let resolved = router.resolve_site("laravel.test");

        assert_eq!(
            resolved.roots.document_root,
            site.join("web").canonicalize().map(ephpm_config::strip_verbatim_prefix).unwrap(),
            "web root must be the declared subdirectory"
        );
        assert_eq!(
            resolved.roots.container, site,
            "the container must stay the vhost directory — it is the open_basedir boundary"
        );
        assert_eq!(resolved.key.as_deref(), Some("laravel.test"));
    }

    /// Per-site `[env]` (finding F1, half b): each vhost's declared environment
    /// is carried onto its own `SiteRoots`, and one site never sees another's.
    /// This is the resolution half of the guarantee; `handle_php` then injects
    /// `roots.env` into that request's `$_SERVER` (and nothing else sees it).
    #[test]
    fn site_override_env_is_per_site_and_isolated() {
        let f = fleet();
        f.site("a.test", &["web"]);
        f.site("b.test", &["web"]);
        f.override_for("a.test", "[env]\nAPP_ENV = \"site-a\"\nA_ONLY = \"1\"\n");
        f.override_for("b.test", "[env]\nAPP_ENV = \"site-b\"\n");

        let router = f.router();
        let a = router.resolve_site("a.test").roots.env;
        let b = router.resolve_site("b.test").roots.env;

        // Sorted by name: `APP_ENV` < `A_ONLY` ('P' < '_').
        assert_eq!(
            a,
            [("APP_ENV", "site-a"), ("A_ONLY", "1")]
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .to_vec()
        );
        // Site B sees only its own value, never site A's `A_ONLY`.
        assert_eq!(b, [("APP_ENV".to_string(), "site-b".to_string())].to_vec());
        assert!(!b.iter().any(|(k, _)| k == "A_ONLY"), "site B must not see site A's env");
    }

    /// THE invariant: `open_basedir` follows the container, so PHP served from
    /// the overridden root can still `require '../vendor/autoload.php'`. If this
    /// regresses, every framework vhost fails on its front controller's first
    /// statement.
    #[test]
    fn site_override_open_basedir_stays_the_container() {
        let f = fleet();
        let site = f.site("laravel.test", &["web", "vendor"]);
        f.override_for("laravel.test", "document_root = \"web\"\n");

        let roots = f.router().resolve_site("laravel.test").roots;

        // Exactly the derivation `handle_php` performs.
        let state_root = vhost_state_root(&roots.container);
        let basedir = vhost_open_basedir_value(&roots.container, &state_root);

        let separator = if cfg!(windows) { ';' } else { ':' };
        let entries: Vec<&str> = basedir.split(separator).collect();
        assert_eq!(entries[0], site.display().to_string(), "basedir entry must be the container");
        assert_ne!(
            entries[0],
            roots.document_root.display().to_string(),
            "basedir must NOT follow document_root into the overridden web root"
        );
        // vendor/ lives above the web root and must be inside the sandbox.
        assert!(site.join("vendor").starts_with(entries[0]));
    }

    /// An override may NARROW what is served; it can never WIDEN what PHP may
    /// read. Whatever the file says — including keys naming the sandbox itself —
    /// the `open_basedir` entry is the container ePHPm chose, byte for byte.
    #[test]
    fn site_override_cannot_widen_open_basedir() {
        let f = fleet();
        let site = f.site("hostile.test", &["web"]);

        for declaration in [
            "document_root = \"web\"\n",
            "document_root = \"/\"\n",
            "document_root = \"../../\"\n",
            "open_basedir = \"/\"\n",
            "container = \"/\"\n",
            "",
        ] {
            f.override_for("hostile.test", declaration);
            let roots = f.router().resolve_site("hostile.test").roots;
            assert_eq!(
                roots.container, site,
                "no override may change the container: {declaration:?}"
            );
            let basedir =
                vhost_open_basedir_value(&roots.container, &vhost_state_root(&roots.container));
            assert!(
                basedir.starts_with(&site.display().to_string()),
                "open_basedir must stay the container for {declaration:?}, got {basedir}"
            );
        }
    }

    // ── Per-site `auto_prepend_file` (#463) ────────────────────────

    /// The whole point of #463, at the layer that matters: a tenant's override
    /// file reaches the request path carrying a prepend, per vhost, and only
    /// for the vhost that declared it.
    ///
    /// Before this, `auto_prepend_file` landed in `RawOverride`'s flattened
    /// `unknown` table and was dropped — `roots.auto_prepend_file` did not
    /// exist, so switchboard had no channel for the preview `env:` injection
    /// that `switchboard#4` needs.
    #[test]
    fn site_override_carries_a_per_site_auto_prepend_file() {
        let f = fleet();
        f.site("wp.test", &["web"]);
        f.site("plain.test", &[]);
        let script = f.php("wp.test", "bootstrap/preview-env.php");
        f.override_for(
            "wp.test",
            "document_root = \"web\"\nauto_prepend_file = \"bootstrap/preview-env.php\"\n",
        );

        let router = f.router();
        assert_eq!(
            router.resolve_site("wp.test").roots.auto_prepend_file,
            Some(script),
            "the declaring vhost must carry its prepend into the request path"
        );
        assert_eq!(
            router.resolve_site("plain.test").roots.auto_prepend_file,
            None,
            "a sibling tenant with no override must not inherit another site's prepend"
        );
    }

    /// The security-critical half. `auto_prepend_file` names a file PHP
    /// executes on every request for the vhost, so a declaration that resolves
    /// outside the site container is a tenant-escape primitive — it must never
    /// reach `SiteRoots`, whatever the file says.
    ///
    /// The traversal targets are made to *exist*, so the only thing that can
    /// reject them is the containment logic itself rather than a missing file.
    #[test]
    fn site_override_prepend_escaping_the_container_never_reaches_the_request_path() {
        let f = fleet();
        f.site("hostile.test", &["web"]);
        // A real file one level above the container, and one above the fleet.
        fs::write(f.sites.join("evil.php"), b"<?php").unwrap();
        fs::write(f.dir.path().join("evil.php"), b"<?php").unwrap();

        for declaration in [
            "auto_prepend_file = \"../evil.php\"\n",
            "auto_prepend_file = \"../../evil.php\"\n",
            "auto_prepend_file = \"web/../../evil.php\"\n",
            "auto_prepend_file = \"/etc/passwd\"\n",
            "auto_prepend_file = \"C:\\\\Windows\\\\win.ini\"\n",
            // A directory is not a script.
            "auto_prepend_file = \"web\"\n",
            // And a file that simply is not there.
            "auto_prepend_file = \"missing.php\"\n",
        ] {
            f.override_for("hostile.test", declaration);
            let roots = f.router().resolve_site("hostile.test").roots;
            assert_eq!(
                roots.auto_prepend_file, None,
                "{declaration:?} must not become an executed prepend"
            );
            assert!(
                roots.unusable.is_some(),
                "{declaration:?} is a key we implement with a value we refused — the site must \
                 fail closed, not serve as if the operator had asked for nothing"
            );
        }
    }

    /// A rejected prepend takes the site out of service rather than serving it
    /// without the environment it was told to inject.
    ///
    /// This is the direction change: the two keys are still validated
    /// independently, but "one key failed, serve anyway" is exactly the silent
    /// wrong answer #463 was filed about — a preview that renders stock
    /// WordPress instead of the showcase, with a green health check.
    #[test]
    fn site_override_rejected_prepend_takes_the_site_out_of_service() {
        let f = fleet();
        let site = f.site("laravel.test", &["web", "vendor"]);
        f.override_for(
            "laravel.test",
            "document_root = \"web\"\nauto_prepend_file = \"../../escape.php\"\n",
        );

        let roots = f.router().resolve_site("laravel.test").roots;
        assert!(roots.unusable.is_some(), "a refused prepend must fail closed");
        assert_eq!(roots.auto_prepend_file, None);
        // The container is never override-controlled, even in this state.
        assert_eq!(roots.container, site);
    }

    /// A prepend lives *inside* the sandbox; it cannot widen it. The
    /// `open_basedir` entry is still the container, and the prepend resolves
    /// within it — which is precisely why executing it is safe: it has the
    /// reach that tenant's own `index.php` already has.
    #[test]
    fn site_override_prepend_is_inside_the_open_basedir_it_cannot_widen() {
        let f = fleet();
        let site = f.site("wp.test", &["web"]);
        let script = f.php("wp.test", "bootstrap/preview-env.php");
        f.override_for(
            "wp.test",
            "document_root = \"web\"\nauto_prepend_file = \"bootstrap/preview-env.php\"\n",
        );

        let roots = f.router().resolve_site("wp.test").roots;
        let basedir =
            vhost_open_basedir_value(&roots.container, &vhost_state_root(&roots.container));
        let separator = if cfg!(windows) { ';' } else { ':' };
        let container_entry = basedir.split(separator).next().unwrap();

        assert_eq!(container_entry, site.display().to_string(), "basedir is still the container");
        assert!(
            script
                .starts_with(site.canonicalize().map(ephpm_config::strip_verbatim_prefix).unwrap()),
            "the prepend must resolve inside the vhost's own open_basedir, got {}",
            script.display()
        );
    }

    /// Worker mode boots the app once and owns the request loop, so there is no
    /// per-request prepend position — the same limitation that makes a `php:`
    /// middleware mount a startup error there. The key is dropped (loudly, at
    /// `warn`, once per site at startup) rather than run once at boot for
    /// whichever tenant happened to be first. `document_root` is a routing
    /// decision and still applies.
    #[test]
    fn site_override_prepend_is_inert_in_worker_mode() {
        let f = fleet();
        let site = f.site("wp.test", &["web"]);
        f.php("wp.test", "bootstrap/preview-env.php");
        f.override_for(
            "wp.test",
            "document_root = \"web\"\nauto_prepend_file = \"bootstrap/preview-env.php\"\n",
        );

        let roots = f.worker_router().resolve_site("wp.test").roots;
        assert_eq!(roots.auto_prepend_file, None, "worker mode has nowhere to run a prepend");
        assert_eq!(
            roots.document_root,
            site.join("web").canonicalize().map(ephpm_config::strip_verbatim_prefix).unwrap(),
        );
    }

    /// With the mechanism off there is no channel at all — an override file
    /// sitting on disk cannot inject a prepend into a server that was not told
    /// to read overrides.
    #[test]
    fn site_override_prepend_requires_the_mechanism_to_be_enabled() {
        let f = fleet();
        f.site("wp.test", &[]);
        f.php("wp.test", "preview-env.php");
        f.override_for("wp.test", "auto_prepend_file = \"preview-env.php\"\n");

        assert_eq!(
            f.router_without_overrides().resolve_site("wp.test").roots.auto_prepend_file,
            None,
        );
    }

    /// Removing the key takes effect without a restart, on the same
    /// [`SITE_CONFIG_TTL`] window the document root uses — a preview whose
    /// injected environment is revoked must stop running the file.
    #[test]
    fn site_override_prepend_can_be_withdrawn() {
        let f = fleet();
        f.site("wp.test", &[]);
        let script = f.php("wp.test", "preview-env.php");
        f.override_for("wp.test", "auto_prepend_file = \"preview-env.php\"\n");

        let router = f.router();
        assert_eq!(router.resolve_site("wp.test").roots.auto_prepend_file, Some(script));

        f.remove_override("wp.test");
        router.site_roots_cache.clear(); // stand in for the TTL elapsing
        assert_eq!(router.resolve_site("wp.test").roots.auto_prepend_file, None);
    }

    // ── The 503 gate: an unusable override must not serve (#463) ───

    /// End to end, through `handle`: a site whose override cannot be honoured
    /// answers **503**, and the files the override existed to hide are not on
    /// the web.
    ///
    /// This is the containment-direction fix, asserted where it is observable.
    /// The **control** is what makes it meaningful: with a *valid* override the
    /// same request for `/vendor/secrets.txt` is already 404 (it is above the
    /// declared web root), and with **no** override at all it is **200** — the
    /// old fallback. So the assertion is not "404 happens to be returned", it
    /// is "a broken override behaves like the narrow root, not the wide one".
    #[tokio::test]
    async fn unusable_site_override_serves_503_instead_of_the_container() {
        let f = fleet();
        let site = f.site("laravel.test", &["public", "vendor"]);
        fs::write(site.join("vendor").join("secrets.txt"), b"DB_PASSWORD=hunter2").unwrap();
        fs::write(site.join("public").join("index.html"), b"<h1>app</h1>").unwrap();

        let host = |h: &str| {
            Request::builder()
                .method("GET")
                .uri("/vendor/secrets.txt")
                .header("Host", h)
                .body(Empty::<Bytes>::new())
                .unwrap()
        };
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();

        // Control 1 — no override: the container IS the web root, so the
        // secret is served. This is the exposure the mechanism exists to close.
        let resp = f.router().handle(host("laravel.test"), addr, false).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "control: with no override the container is served, secrets and all"
        );

        // Control 2 — a valid override: the secret is above the web root.
        f.override_for("laravel.test", "document_root = \"public\"\n");
        let resp = f.router().handle(host("laravel.test"), addr, false).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "a valid override hides vendor/");

        // The change under test — a half-written override. This used to fall
        // back to control 1 (200, secret served). It must now refuse.
        for broken in [
            "document_root = \"pub",              // truncated mid-write
            "document_root = \"does-not-exist\"", // typo'd path
            "document_root = \"../../etc\"",      // traversal
        ] {
            f.override_for("laravel.test", broken);
            let resp = f.router().handle(host("laravel.test"), addr, false).await.unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::SERVICE_UNAVAILABLE,
                "broken override {broken:?} must refuse to serve, not fall back to the container"
            );
            assert_eq!(
                resp.headers().get(hyper::header::RETRY_AFTER).map(|v| v.to_str().unwrap()),
                Some("2"),
                "the 503 should tell the client when the override re-read window elapses"
            );
        }
    }

    /// The 503 is scoped to the site with the broken file. Refusing to start,
    /// or refusing globally, would let one bad tenant file kill every tenant —
    /// the reason this is a per-site failure and not a startup one.
    #[tokio::test]
    async fn an_unusable_override_does_not_affect_other_tenants() {
        let f = fleet();
        let broken = f.site("broken.test", &[]);
        let healthy = f.site("healthy.test", &[]);
        fs::write(broken.join("index.html"), b"broken").unwrap();
        fs::write(healthy.join("index.html"), b"healthy").unwrap();
        f.override_for("broken.test", "document_root = \"[[[\n");

        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();
        let get = |h: &str| {
            Request::builder()
                .method("GET")
                .uri("/index.html")
                .header("Host", h)
                .body(Empty::<Bytes>::new())
                .unwrap()
        };
        let router = f.router();

        assert_eq!(
            router.handle(get("broken.test"), addr, false).await.unwrap().status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            router.handle(get("healthy.test"), addr, false).await.unwrap().status(),
            StatusCode::OK,
            "one tenant's broken override must not take down its neighbours"
        );
    }

    /// The one remaining fail-open case is at least *named*.
    ///
    /// A file whose name is not a canonical site key is never opened, so the
    /// site it was meant for serves its whole container and nothing anywhere
    /// says why. ePHPm cannot fail closed on it — a site with no override file
    /// is legitimately serving its container — so the startup scan reports it.
    ///
    /// Asserts the classification, which is the part that can rot: a file that
    /// *does* match a vhost must not be reported, or the warning becomes noise
    /// every operator learns to ignore.
    #[test]
    fn an_override_named_for_no_vhost_is_named_at_startup() {
        let f = fleet();
        f.site("pr-42.preview.test", &["web"]);
        f.override_for("pr-42.preview.test", "document_root = \"web\"\n"); // matches
        f.override_for("preview-1234", "document_root = \"web\"\n"); // does not
        fs::write(f.overrides.join("notes.txt"), b"not an override").unwrap(); // not .toml

        let router = f.router();
        let orphans = router.orphaned_override_stems();
        assert_eq!(
            orphans,
            vec!["preview-1234".to_string()],
            "only the .toml whose stem matches no vhost is an orphan"
        );
        // And the matching one really did apply, so this is not a vacuous pass.
        assert!(router.resolve_site("pr-42.preview.test").roots.declared());
    }

    /// The 503 must not reach the reserved `/_ephpm/` namespace.
    ///
    /// Those endpoints are the node's own health, not a tenant's, and they are
    /// dispatched ahead of the host→tenant derivation. If the gate were ever
    /// moved earlier, one tenant's broken override file would start failing the
    /// health checks of every load balancer that probes with that `Host` — a
    /// fleet outage caused by exactly the per-site failure this is supposed to
    /// contain. Pinned because the ordering is invisible at the call site.
    #[tokio::test]
    async fn an_unusable_override_does_not_break_the_node_health_endpoints() {
        let f = fleet();
        f.site("broken.test", &[]);
        f.override_for("broken.test", "document_root = \"[[[\n");

        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();
        let router = f.router();
        for path in ["/_ephpm/health", "/_ephpm/ready"] {
            let req = Request::builder()
                .method("GET")
                .uri(path)
                .header("Host", "broken.test")
                .body(Empty::<Bytes>::new())
                .unwrap();
            let status = router.handle(req, addr, false).await.unwrap().status();
            assert_ne!(
                status,
                StatusCode::SERVICE_UNAVAILABLE,
                "{path} is the NODE's health, not this tenant's — a broken per-site override \
                 must not fail it"
            );
        }
    }

    /// Fixing the file brings the site back within the re-read window — the
    /// 503 is a live state, not a latch that needs a restart.
    #[tokio::test]
    async fn a_repaired_override_brings_the_site_back() {
        let f = fleet();
        let site = f.site("laravel.test", &["public"]);
        fs::write(site.join("public").join("index.html"), b"<h1>app</h1>").unwrap();
        f.override_for("laravel.test", "document_root = \"[[[\n");

        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();
        let get = || {
            Request::builder()
                .method("GET")
                .uri("/index.html")
                .header("Host", "laravel.test")
                .body(Empty::<Bytes>::new())
                .unwrap()
        };
        let router = f.router();
        assert_eq!(
            router.handle(get(), addr, false).await.unwrap().status(),
            StatusCode::SERVICE_UNAVAILABLE
        );

        f.override_for("laravel.test", "document_root = \"public\"\n");
        router.site_roots_cache.clear(); // stand in for SITE_CONFIG_TTL elapsing
        assert_eq!(
            router.handle(get(), addr, false).await.unwrap().status(),
            StatusCode::OK,
            "repairing the file must restore service without a restart"
        );
    }

    /// Create a directory symlink, or return `false` when the platform refuses
    /// (Windows without the symlink privilege). Same skip-not-fail contract as
    /// the `site_overrides` suite: a host that cannot create a symlink cannot
    /// mount this attack either.
    fn try_symlink_dir(target: &Path, link: &Path) -> bool {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).is_ok()
        }
        #[cfg(windows)]
        {
            std::os::windows::fs::symlink_dir(target, link).is_ok()
        }
    }

    /// Remove a directory symlink cross-platform: on Windows a directory
    /// symlink is unlinked with `remove_dir`, on Unix a symlink with
    /// `remove_file`.
    fn unlink_dir_symlink(link: &Path) {
        #[cfg(unix)]
        {
            std::fs::remove_file(link).unwrap();
        }
        #[cfg(windows)]
        {
            std::fs::remove_dir(link).unwrap();
        }
    }

    /// #394, the TOCTOU: `validate_declared_root` checks containment once, at
    /// load, but the resolved `document_root` is dereferenced live. A tenant
    /// deploys a valid `web/` (passes validation, seeds `site_roots`), then
    /// post-boot does `rmdir web; symlink('/', 'web')`. Because the **static
    /// path has no `open_basedir` backstop**, the only thing between the client
    /// and the escaped path is the root [`Router::contained_canonical_root`]
    /// returns — which must re-assert containment against the container on
    /// every resolve, not trust the load-time verdict.
    ///
    /// Note the ordering: the site is resolved (seeding `site_roots` with a
    /// valid resolution) *before* the swap, and `canonical_root` is never warmed
    /// on the pre-swap `web`, so the first resolve after the swap is exactly the
    /// escape window the pentester hit.
    #[test]
    fn site_override_symlink_swap_after_validation_is_refused() {
        let f = fleet();
        let container = f.site("attacker.test", &["web"]);
        f.override_for("attacker.test", "document_root = \"web\"\n");

        // A secret directory outside the site container — a stand-in for another
        // tenant's directory or the filesystem root.
        let outside = f.dir.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret"), b"CROSS-TENANT").unwrap();

        let router = f.router();
        // Resolve once with a valid `web` — this seeds `site_roots` exactly as
        // `seed_site_roots()` does at boot, without touching `canonical_roots`.
        let roots = router.resolve_site("attacker.test").roots;
        assert!(roots.declared(), "precondition: the override moved the web root");

        // The tenant swaps its validated `web` for a symlink escaping the
        // container (post-validation, from inside its own open_basedir).
        let web = container.join("web");
        std::fs::remove_dir_all(&web).unwrap();
        if !try_symlink_dir(&outside, &web) {
            return; // platform refuses symlinks
        }

        // The escape is real: a bare `canonicalize()` of the (unchanged)
        // document_root path now follows the symlink out of the container. This
        // is the value the pre-fix static path handed to `serve_file` as its
        // only boundary.
        assert_eq!(
            router.canonical_root(&roots.document_root),
            outside.canonicalize().ok(),
            "canonicalize must follow the swapped symlink out — the escape exists"
        );

        // The fix: containment is re-asserted against the container, so the
        // escaped root is refused (caller → 404/403), not served. Twice, to
        // prove a cached escaped `canonical_root` is still refused.
        assert_eq!(
            router.contained_canonical_root(&roots),
            None,
            "an escaped document root must be refused on every resolve (#394)"
        );
        assert_eq!(
            router.contained_canonical_root(&roots),
            None,
            "a cached escaped canonical_root must stay refused"
        );

        // And the PHP path is closed too (defense in depth; open_basedir only
        // partially contains it).
        std::fs::write(outside.join("index.php"), b"<?php echo 'pwned';").unwrap();
        assert!(
            !router.php_script_contained(&web.join("index.php"), &roots),
            "a PHP script reached through the escaped root must not execute"
        );
    }

    /// The mechanism self-heals and re-arms without ever serving the escape.
    /// Whether the swap is caught at load (`validate_declared_root`, when the
    /// symlink is present at resolve time) or at serve time
    /// ([`Router::contained_canonical_root`], the TOCTOU window), the resolved
    /// root is **never** the escaped `outside` directory; and restoring a real
    /// `web/` serves from it again. Fresh routers per phase so the outcome is a
    /// pure function of current filesystem state, not any cache TTL window.
    #[test]
    fn site_override_symlink_present_at_resolve_serves_container_not_escape() {
        let f = fleet();
        let container = f.site("app.test", &["web"]);
        f.override_for("app.test", "document_root = \"web\"\n");
        let web = container.join("web");
        let outside = f.dir.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();

        let canonical_container = container.canonicalize().unwrap();
        let canonical_outside = outside.canonicalize().unwrap();
        let canonical_web = web.canonicalize().unwrap();

        // Phase 1: legitimate real web → served from web.
        let r1 = f.router();
        let roots1 = r1.resolve_site("app.test").roots;
        assert_eq!(r1.contained_canonical_root(&roots1), Some(canonical_web.clone()));

        // Phase 2: the symlink is present when the site is (re-)resolved, so
        // the override is rejected at load and the site serves its CONTAINER —
        // never the escape. (The TOCTOU window where site_roots is already
        // cached valid is covered by the test above.)
        std::fs::remove_dir_all(&web).unwrap();
        if !try_symlink_dir(&outside, &web) {
            return;
        }
        let r2 = f.router();
        let roots2 = r2.resolve_site("app.test").roots;
        assert!(!roots2.declared(), "an escaping override must be rejected at load");
        let resolved2 = r2.contained_canonical_root(&roots2);
        assert_eq!(resolved2, Some(canonical_container), "must fall back to the container");
        assert_ne!(
            resolved2,
            Some(canonical_outside),
            "the escaped directory must never be the served root"
        );

        // Phase 3: restore a real web → served from web again (re-armed).
        unlink_dir_symlink(&web);
        std::fs::create_dir_all(&web).unwrap();
        let r3 = f.router();
        let roots3 = r3.resolve_site("app.test").roots;
        assert_eq!(r3.contained_canonical_root(&roots3), Some(canonical_web));
    }

    /// The per-vhost temp/session state root is derived from the container, so a
    /// site that gains an override keeps its existing sessions and uploads
    /// instead of silently orphaning them.
    #[test]
    fn site_override_does_not_move_the_vhost_state_root() {
        let f = fleet();
        f.site("app.test", &["web"]);

        let before = vhost_state_root(&f.router().resolve_site("app.test").roots.container);
        f.override_for("app.test", "document_root = \"web\"\n");
        let after = vhost_state_root(&f.router().resolve_site("app.test").roots.container);

        assert_eq!(before, after, "state root must follow the tenant, not its web root");
    }

    /// A vhost with no override — every site that predates this mechanism — is
    /// untouched: container and web root are the same directory.
    #[test]
    fn site_without_override_is_unchanged() {
        let f = fleet();
        let site = f.site("wordpress.test", &["wp-content"]);

        let roots = f.router().resolve_site("wordpress.test").roots;

        assert_eq!(roots.document_root, site);
        assert_eq!(roots.container, site);
        assert!(!roots.declared());
    }

    /// Mixed fleet, one router, one process: each site's own override decides.
    #[test]
    fn site_override_is_decided_per_site() {
        let f = fleet();
        let laravel = f.site("laravel.test", &["public"]);
        let wordpress = f.site("wordpress.test", &[]);
        f.override_for("laravel.test", "document_root = \"public\"\n");

        let router = f.router();
        assert_eq!(
            router.resolve_site("laravel.test").roots.document_root,
            laravel.join("public").canonicalize().map(ephpm_config::strip_verbatim_prefix).unwrap()
        );
        assert_eq!(router.resolve_site("wordpress.test").roots.document_root, wordpress);
    }

    /// Any directory name works — `web/`, `htdocs/`, `public_html/` — which is
    /// the point of a declaration over a fixed convention.
    #[test]
    fn site_override_accepts_any_declared_directory_name() {
        for name in ["web", "htdocs", "public_html", "www"] {
            let f = fleet();
            let site = f.site("app.test", &[name]);
            f.override_for("app.test", &format!("document_root = {name:?}\n"));

            assert_eq!(
                f.router().resolve_site("app.test").roots.document_root,
                site.join(name).canonicalize().map(ephpm_config::strip_verbatim_prefix).unwrap(),
                "declared {name} must be honoured"
            );
        }
    }

    /// The override must apply on the LAZY path too. A PR-preview host creates
    /// site directories while the server is running; they never go through
    /// `scan_sites_dir`. Missing this would present as "works after a restart,
    /// ignores the override when the preview is created".
    #[test]
    fn site_override_applies_to_lazy_discovery() {
        let f = fleet();

        // Router starts with an EMPTY sites_dir — nothing scanned.
        let router = f.router();
        assert_eq!(router.resolve_site("pr-42.preview.test").roots.document_root, f.dir.path());

        // Preview provisioned — checkout and override — while the server runs.
        let site = f.site("pr-42.preview.test", &["web"]);
        f.override_for("pr-42.preview.test", "document_root = \"web\"\n");
        router.unknown_site_cache.clear();

        let roots = router.resolve_site("pr-42.preview.test").roots;
        assert_eq!(
            roots.document_root,
            site.join("web").canonicalize().map(ephpm_config::strip_verbatim_prefix).unwrap(),
            "lazy discovery must read the override too"
        );
        assert_eq!(roots.container, site);
    }

    /// An override written for an ALREADY-DISCOVERED site takes effect without a
    /// restart, once `SITE_CONFIG_TTL` has elapsed. The registry path is the one
    /// that would otherwise be pinned to whatever was true at startup.
    #[test]
    fn site_override_change_is_picked_up_without_restart() {
        let f = fleet();
        let site = f.site("app.test", &["web"]);

        // Scanned at startup with NO override.
        let router = f.router();
        assert_eq!(router.resolve_site("app.test").roots.document_root, site);

        // Daemon writes the override while the server runs. Expire the cache
        // rather than sleeping for the TTL — the point under test is that the
        // registry path re-resolves, not how long two seconds is.
        f.override_for("app.test", "document_root = \"web\"\n");
        router.site_roots_cache.clear();

        assert_eq!(
            router.resolve_site("app.test").roots.document_root,
            site.join("web").canonicalize().map(ephpm_config::strip_verbatim_prefix).unwrap(),
            "an already-discovered site must pick up a new override"
        );

        // And removing it reverts, likewise without a restart.
        f.remove_override("app.test");
        router.site_roots_cache.clear();
        assert_eq!(router.resolve_site("app.test").roots.document_root, site);
    }

    /// Within the TTL the previous (already validated) resolution is reused —
    /// the override file is not read per request.
    #[test]
    fn site_override_resolution_is_cached_within_the_ttl() {
        let f = fleet();
        let site = f.site("app.test", &["web"]);
        f.override_for("app.test", "document_root = \"web\"\n");

        let router = f.router();
        let declared =
            site.join("web").canonicalize().map(ephpm_config::strip_verbatim_prefix).unwrap();
        assert_eq!(router.resolve_site("app.test").roots.document_root, declared);

        // Remove the override but do NOT expire the cache: the previous
        // resolution stands until the window closes.
        f.remove_override("app.test");
        assert_eq!(
            router.resolve_site("app.test").roots.document_root,
            declared,
            "within SITE_CONFIG_TTL the cached resolution is reused"
        );
    }

    /// `site_overrides_dir` unset switches the mechanism off entirely.
    #[test]
    fn site_override_disabled_serves_the_container() {
        let f = fleet();
        let site = f.site("laravel.test", &["web"]);
        f.override_for("laravel.test", "document_root = \"web\"\n");

        let roots = f.router_without_overrides().resolve_site("laravel.test").roots;

        assert_eq!(roots.document_root, site, "disabled: the container is the web root");
        assert_eq!(roots.container, site);
    }

    /// Bad declarations are rejected at the router boundary, not just in
    /// `site_overrides`' own tests — the site keeps serving its container.
    /// The writer is trusted, but ePHPm does not take that on faith.
    #[test]
    fn site_override_bad_declarations_take_the_site_out_of_service() {
        let f = fleet();
        let site = f.site("evil.test", &[]);

        for bad in ["../../etc", "..", "/etc", "/", r"C:\Windows", "nope", "web/../.."] {
            f.override_for("evil.test", &format!("document_root = {bad:?}\n"));
            let roots = f.router().resolve_site("evil.test").roots;
            assert!(
                roots.unusable.is_some(),
                "bad declaration {bad:?} must take the site out of service — falling back to the \
                 container serves MORE than the operator asked for, which is what the \
                 declaration existed to prevent"
            );
            // The container is never override-controlled, even in this state.
            assert_eq!(roots.container, site);
        }
    }

    /// A half-written or malformed override must not break the site — a daemon
    /// interrupted mid-write is a real state.
    #[test]
    fn site_override_malformed_takes_the_site_out_of_service() {
        let f = fleet();
        let site = f.site("broken.test", &["web"]);

        for text in ["document_root =\n", "[[[\n", "not toml at all: {{{\n"] {
            f.override_for("broken.test", text);
            let roots = f.router().resolve_site("broken.test").roots;
            assert!(
                roots.unusable.is_some(),
                "a half-written override ({text:?}) must not resolve to the container — that is \
                 how a daemon interrupted mid-write published vendor/ and storage/logs/"
            );
            assert_eq!(roots.container, site);
        }
    }

    /// The override filename MUST be the canonical site key. A daemon writing
    /// `preview-1234.toml` while the vhost is `pr-42.preview.test` fails open —
    /// the site serves its container — because a file ePHPm never opens is
    /// indistinguishable from no file at all. It is the one override failure
    /// that cannot be made to fail closed, so
    /// [`Router::warn_about_orphaned_overrides`] names the stray file at
    /// startup instead (pinned by
    /// [`tests::an_override_named_for_no_vhost_is_named_at_startup`]).
    #[test]
    fn site_override_named_for_another_key_is_ignored() {
        let f = fleet();
        let site = f.site("pr-42.preview.test", &["web"]);
        f.override_for("preview-1234", "document_root = \"web\"\n");

        assert_eq!(f.router().resolve_site("pr-42.preview.test").roots.document_root, site);
    }

    /// One tenant's override cannot move another tenant's web root, even though
    /// both files live in one directory: the filename is the tenant identity.
    #[test]
    fn site_override_cannot_affect_another_tenant() {
        let f = fleet();
        let a = f.site("a.test", &["web"]);
        let b = f.site("b.test", &["web"]);
        f.override_for("a.test", "document_root = \"web\"\n");

        let router = f.router();
        assert_eq!(
            router.resolve_site("a.test").roots.document_root,
            a.join("web").canonicalize().map(ephpm_config::strip_verbatim_prefix).unwrap()
        );
        assert_eq!(router.resolve_site("b.test").roots.document_root, b, "b is untouched");
    }

    /// A host that matched no vhost is not affected: it serves the default
    /// document root, which is a web root with no container above it, and no
    /// override is consulted for it.
    #[test]
    fn unmatched_host_is_unaffected_by_site_overrides() {
        let f = fleet();
        fs::create_dir_all(f.dir.path().join("web")).unwrap();
        // An override named for the unmatched host must not be read — an
        // unmatched host is not a tenant and has no site key (issue #291).
        f.override_for("nobody.test", "document_root = \"web\"\n");

        let roots = f.router().resolve_site("nobody.test").roots;

        assert_eq!(roots.document_root, f.dir.path());
        assert_eq!(roots.container, f.dir.path());
    }

    // ── Host-header path traversal (issue #275) ────────────────────

    #[test]
    fn site_key_normalization_strips_port_dot_and_case() {
        assert_eq!(normalize_host_key("Example.COM:8080"), "example.com");
        assert_eq!(normalize_host_key("blog.localhost."), "blog.localhost");
        assert_eq!(normalize_host_key("HOST"), "host");
        assert_eq!(normalize_host_key(""), "");
    }

    #[test]
    fn valid_site_keys_are_accepted() {
        for key in [
            "example.com",
            "site-a.test",
            "blog",
            "pr-1234.preview.example.com",
            "a_b.internal",
            "123.example",
            "xn--80ak6aa92e.com", // punycode (already ascii-lowercased)
        ] {
            assert!(is_valid_site_key(key), "expected `{key}` to be a valid site key");
        }
    }

    #[test]
    fn malicious_site_keys_are_rejected() {
        // These are the values AFTER `normalize_host_key`. The raw Host
        // headers that produce them are the C2 exploit payloads and their
        // variants.
        for key in [
            "",                   // empty Host / bare `..` after trailing-dot strip
            "..",                 // parent dir
            "../single",          // sibling docroot (arbitrary-docroot RCE)
            "../../../../../etc", // deep traversal → /etc
            "..\\..\\windows",    // backslash separator
            "a/b",                // embedded slash
            "/etc",               // absolute
            ".hidden",            // leading dot / empty first label
            "a..b",               // embedded double-dot
            "site.",              // trailing dot survives only if not stripped
            "a b.com",            // space
            "sub.%2e%2e",         // percent (never decoded into a key)
            "host\0name",         // NUL
            "café.com",           // non-ascii
            "UPPER.com",          // uppercase (must be normalized first)
        ] {
            assert!(!is_valid_site_key(key), "expected `{key:?}` to be rejected");
        }
    }

    #[test]
    fn resolve_site_never_escapes_sites_dir_via_traversal_host() {
        let dir = tempfile::tempdir().unwrap();
        let sites = dir.path().join("sites");
        fs::create_dir_all(sites.join("site-a.test")).unwrap();
        // A secret directory OUTSIDE sites_dir, reachable by `../secret`.
        let secret = dir.path().join("secret");
        fs::create_dir_all(&secret).unwrap();
        fs::write(secret.join("passwd"), "root:x:0:0").unwrap();

        let config = Config {
            server: ServerConfig {
                listen: "0.0.0.0:8080".to_string(),
                document_root: dir.path().to_path_buf(),
                sites_dir: Some(sites.clone()),
                ..ServerConfig::default()
            },
            php: test_php_config(),
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };
        let router = Router::new(&config, test_store(), None, None, None, None, None);

        // A legitimate vhost still resolves.
        let good = router.resolve_site("site-a.test").roots.document_root;
        assert_eq!(good, sites.join("site-a.test"));

        // Every traversal host resolves to the DEFAULT document root, never to
        // the escaped `../secret` directory (which really exists on disk).
        for host in ["../secret", "../../secret", "..", "/etc", "..\\secret"] {
            let doc_root = router.resolve_site(host).roots.document_root;
            assert_eq!(
                doc_root,
                dir.path(),
                "traversal host `{host}` must fall back to default doc root, not escape"
            );
            assert_ne!(doc_root, secret, "traversal host `{host}` escaped sites_dir");
        }
    }

    /// Issue #397 (F2, released in v0.7.3). A `sites_domain_suffix` without a
    /// leading dot lets `Host: <suffix>` strip to the empty string; the empty
    /// key must NOT widen the document root (and hence `open_basedir`) to the
    /// whole `sites_dir` fleet. Before the fix `resolve_site` validated only the
    /// pre-strip host, pushed the empty stripped key into the lookup set, and
    /// `sites_dir.join("")` resolved to `sites_dir` itself — cross-tenant read
    /// and write from any tenant's PHP. The stripped key is now re-validated, so
    /// an empty (or otherwise invalid) stripped candidate is dropped and the
    /// request falls through to `default_site()`.
    ///
    /// This test builds the `Router` directly with the misconfigured suffix
    /// (bypassing `Config::validate`, which is the *second* layer of defense and
    /// now rejects a dotless suffix at load) to prove the routing layer fails
    /// closed on its own even if a dotless suffix were ever reached.
    #[test]
    fn dotless_suffix_empty_stripped_key_does_not_widen_open_basedir() {
        let dir = tempfile::tempdir().unwrap();
        let sites = dir.path().join("sites");
        // Two tenants side by side under sites_dir.
        fs::create_dir_all(sites.join("alpha")).unwrap();
        fs::create_dir_all(sites.join("bravo")).unwrap();

        let config = Config {
            server: ServerConfig {
                listen: "0.0.0.0:8080".to_string(),
                document_root: dir.path().to_path_buf(),
                sites_dir: Some(sites.clone()),
                // The trigger: a suffix with NO leading dot.
                sites_domain_suffix: Some("localhost".to_string()),
                ..ServerConfig::default()
            },
            php: test_php_config(),
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };
        let router = Router::new(&config, test_store(), None, None, None, None, None);

        // `Host: localhost` strips to the empty key. It must resolve to the
        // DEFAULT document root with NO tenant identity — never to `sites_dir`
        // (which would put every tenant's container inside one `open_basedir`).
        let resolved = router.resolve_site("localhost");
        assert_eq!(
            resolved.key, None,
            "empty stripped key must name no tenant, got {:?}",
            resolved.key
        );
        assert_eq!(
            resolved.roots.document_root,
            dir.path(),
            "empty stripped key must fall back to the default document root"
        );
        assert_ne!(
            resolved.roots.document_root, sites,
            "empty stripped key must not resolve the whole sites_dir as one vhost's root"
        );

        // A real tenant whose bare name equals a directory still resolves via
        // the literal (`clean`) fallback — the fix only drops the *stripped*
        // candidate, never the literal one.
        let alpha = router.resolve_site("alpha");
        assert_eq!(alpha.key.as_deref(), Some("alpha"));
        assert_eq!(alpha.roots.document_root, sites.join("alpha"));
    }

    /// The good path is untouched: a correctly *dotted* suffix still strips to a
    /// valid key. `blog.preview.ephpm.dev` with suffix `.preview.ephpm.dev`
    /// resolves the `blog/` container.
    #[test]
    fn dotted_suffix_still_strips_to_the_vhost_key() {
        let dir = tempfile::tempdir().unwrap();
        let sites = dir.path().join("sites");
        fs::create_dir_all(sites.join("blog")).unwrap();

        let config = Config {
            server: ServerConfig {
                listen: "0.0.0.0:8080".to_string(),
                document_root: dir.path().to_path_buf(),
                sites_dir: Some(sites.clone()),
                sites_domain_suffix: Some(".preview.ephpm.dev".to_string()),
                ..ServerConfig::default()
            },
            php: test_php_config(),
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };
        let router = Router::new(&config, test_store(), None, None, None, None, None);

        let resolved = router.resolve_site("blog.preview.ephpm.dev");
        assert_eq!(resolved.key.as_deref(), Some("blog"));
        assert_eq!(resolved.roots.document_root, sites.join("blog"));
    }

    // ── `[server.host_map]`: exact-host aliases (issue #688) ─────────
    mod host_map {
        use http_body_util::Empty;

        use super::*;

        /// A multi-tenant router with `sites_dir`, an optional suffix, an
        /// optional `trusted_hosts` list and the given `host_map`.
        fn router_with_map(
            docroot: &Path,
            sites: &Path,
            suffix: Option<&str>,
            trusted_hosts: &[&str],
            host_map: &[(&str, &str)],
        ) -> Router {
            let config = Config {
                server: ServerConfig {
                    listen: "0.0.0.0:8080".to_string(),
                    document_root: docroot.to_path_buf(),
                    sites_dir: Some(sites.to_path_buf()),
                    sites_domain_suffix: suffix.map(str::to_owned),
                    host_map: host_map
                        .iter()
                        .map(|(a, t)| ((*a).to_string(), (*t).to_string()))
                        .collect(),
                    request: ephpm_config::RequestConfig {
                        trusted_hosts: trusted_hosts.iter().map(|h| (*h).to_string()).collect(),
                        ..ephpm_config::RequestConfig::default()
                    },
                    ..ServerConfig::default()
                },
                php: test_php_config(),
                db: DbConfig::default(),
                kv: KvConfig::default(),
                cluster: ClusterConfig::default(),
                middleware: Vec::new(),
                opcache: ephpm_config::OpcacheConfig::default(),
                cron: ephpm_config::CronConfig::default(),
                source_path: None,
            };
            // The real server runs `validate()` first; mirror it so a test
            // fixture can never rely on a map `serve` would have refused.
            config.validate().expect("fixture config must validate");
            Router::new(&config, test_store(), None, None, None, None, None)
        }

        /// The MVP case from the issue: `api.whatsupnails.com → admin`. Every
        /// request-side spelling of the alias (case, port, trailing dot) lands
        /// on the mapped site's container and key.
        #[test]
        fn alias_resolves_to_the_mapped_site() {
            let dir = tempfile::tempdir().unwrap();
            let sites = dir.path().join("sites");
            fs::create_dir_all(sites.join("admin")).unwrap();

            let router = router_with_map(
                dir.path(),
                &sites,
                None,
                &[],
                &[("api.whatsupnails.com", "admin")],
            );

            for host in [
                "api.whatsupnails.com",
                "API.WHATSUPNAILS.COM",
                "api.whatsupnails.com:8080",
                "api.whatsupnails.com.",
            ] {
                let resolved = router.resolve_site(host);
                assert_eq!(resolved.key.as_deref(), Some("admin"), "Host: {host}");
                assert_eq!(resolved.roots.document_root, sites.join("admin"), "Host: {host}");
            }
            // The site's own name still works — an alias adds a name, it does
            // not replace the directory-name route.
            assert_eq!(router.resolve_site("admin").key.as_deref(), Some("admin"));
        }

        /// An exact `host_map` hit wins over a competing suffix-strip, and the
        /// two routes coexist: hosts the map does not name still strip.
        #[test]
        fn exact_alias_wins_over_suffix_strip_and_both_coexist() {
            let dir = tempfile::tempdir().unwrap();
            let sites = dir.path().join("sites");
            // `api/` exists, so suffix-strip alone would pick it.
            for name in ["api", "admin", "blog"] {
                fs::create_dir_all(sites.join(name)).unwrap();
            }

            let router = router_with_map(
                dir.path(),
                &sites,
                Some(".example.com"),
                &[],
                &[("api.example.com", "admin")],
            );

            let aliased = router.resolve_site("api.example.com");
            assert_eq!(aliased.key.as_deref(), Some("admin"), "the map must beat suffix-strip");
            assert_eq!(aliased.roots.document_root, sites.join("admin"));

            let stripped = router.resolve_site("blog.example.com");
            assert_eq!(stripped.key.as_deref(), Some("blog"), "unmapped hosts still strip");
            assert_eq!(stripped.roots.document_root, sites.join("blog"));

            // The `api/` directory is reachable by its own bare name only.
            assert_eq!(router.resolve_site("api").key.as_deref(), Some("api"));
        }

        /// A host that is neither an alias nor a directory (with or without
        /// the suffix) is still no tenant: default document root, no key.
        #[test]
        fn host_with_neither_alias_nor_directory_is_unmatched() {
            let dir = tempfile::tempdir().unwrap();
            let sites = dir.path().join("sites");
            fs::create_dir_all(sites.join("admin")).unwrap();

            let router = router_with_map(
                dir.path(),
                &sites,
                Some(".example.com"),
                &[],
                &[("api.example.com", "admin")],
            );

            for host in ["other.example.com", "api.example.org", "random.test"] {
                let resolved = router.resolve_site(host);
                assert_eq!(resolved.key, None, "Host: {host} must name no tenant");
                assert_eq!(resolved.roots.document_root, dir.path(), "Host: {host}");
            }
        }

        /// An alias whose target has no directory (validate() cannot know
        /// that — sites are discovered lazily) fails closed at the router:
        /// the alias resolves like an unknown host, never to a `sites_dir`
        /// join on the alias itself and never to a minted tenant identity.
        #[test]
        fn alias_to_a_missing_site_names_no_tenant() {
            let dir = tempfile::tempdir().unwrap();
            let sites = dir.path().join("sites");
            fs::create_dir_all(sites.join("admin")).unwrap();
            // A directory literally named after the alias must NOT be picked
            // up either: the map is authoritative for that host.
            fs::create_dir_all(sites.join("api.example.com")).unwrap();

            let router =
                router_with_map(dir.path(), &sites, None, &[], &[("api.example.com", "ghost")]);

            let resolved = router.resolve_site("api.example.com");
            assert_eq!(resolved.key, None);
            assert_eq!(resolved.roots.document_root, dir.path());
            let ids = router.site_identities(resolved.key.as_deref());
            assert_eq!(ids.db, None);
            assert_eq!(ids.kv, None);
        }

        /// An alias is still a request `Host`: `[server.request] trusted_hosts`
        /// gates it exactly as any other host. Mapping a host does not trust it.
        #[test]
        fn alias_host_is_still_subject_to_trusted_hosts() {
            let dir = tempfile::tempdir().unwrap();
            let sites = dir.path().join("sites");
            fs::create_dir_all(sites.join("admin")).unwrap();

            let router = router_with_map(
                dir.path(),
                &sites,
                None,
                &["admin.example.com"],
                &[("api.example.com", "admin")],
            );

            let req = |host: &str| {
                Request::builder()
                    .method("GET")
                    .uri("/")
                    .header("host", host)
                    .body(Empty::<Bytes>::new())
                    .unwrap()
            };

            // The alias resolves...
            assert_eq!(router.resolve_site("api.example.com").key.as_deref(), Some("admin"));
            // ...but the trusted-host gate, which runs before resolution,
            // still answers 421 for a host that is not on the list.
            let rejected = router
                .check_trusted_host(&req("api.example.com"))
                .expect("an unlisted alias must be rejected");
            assert_eq!(rejected.status(), StatusCode::MISDIRECTED_REQUEST);
            assert!(router.check_trusted_host(&req("admin.example.com")).is_none());

            // And the malformed-host gate is unaffected: a traversal host
            // cannot be smuggled past it by also appearing in the map, since
            // validate() refuses such an alias — here, a plain malformed host.
            assert!(router.reject_malformed_host(&req("../etc")).is_some());
        }

        /// The router's own backstop (the #397 pattern): a Router built
        /// WITHOUT `validate()` and handed a traversal target must drop the
        /// entry, never join it onto `sites_dir`. The alias then resolves like
        /// an unknown host.
        #[test]
        fn invalid_target_is_dropped_even_without_validate() {
            let dir = tempfile::tempdir().unwrap();
            let sites = dir.path().join("sites");
            fs::create_dir_all(sites.join("admin")).unwrap();
            let secret = dir.path().join("secret");
            fs::create_dir_all(&secret).unwrap();

            let config = Config {
                server: ServerConfig {
                    listen: "0.0.0.0:8080".to_string(),
                    document_root: dir.path().to_path_buf(),
                    sites_dir: Some(sites.clone()),
                    host_map: [("api.example.com".to_string(), "../secret".to_string())]
                        .into_iter()
                        .collect(),
                    ..ServerConfig::default()
                },
                php: test_php_config(),
                db: DbConfig::default(),
                kv: KvConfig::default(),
                cluster: ClusterConfig::default(),
                middleware: Vec::new(),
                opcache: ephpm_config::OpcacheConfig::default(),
                cron: ephpm_config::CronConfig::default(),
                source_path: None,
            };
            assert!(config.validate().is_err(), "validate() must refuse the traversal target");
            // Bypass it deliberately.
            let router = Router::new(&config, test_store(), None, None, None, None, None);

            let resolved = router.resolve_site("api.example.com");
            assert_eq!(resolved.key, None);
            assert_eq!(resolved.roots.document_root, dir.path());
            assert_ne!(resolved.roots.document_root, secret);
        }

        /// The *target* is the only lookup candidate on a hit: a map entry
        /// cannot be used to reach a directory by any other spelling, and the
        /// target must be joined as-is (validate() already pinned its shape).
        #[test]
        fn alias_target_is_the_only_lookup_candidate() {
            let dir = tempfile::tempdir().unwrap();
            let sites = dir.path().join("sites");
            fs::create_dir_all(sites.join("admin")).unwrap();
            fs::create_dir_all(sites.join("shop")).unwrap();

            // With the suffix configured, `shop.example.com` would strip to
            // `shop/`; the map points it at `admin/` instead and the stripped
            // candidate must not be consulted.
            let router = router_with_map(
                dir.path(),
                &sites,
                Some(".example.com"),
                &[],
                &[("shop.example.com", "admin")],
            );

            let resolved = router.resolve_site("shop.example.com");
            assert_eq!(resolved.key.as_deref(), Some("admin"));
            assert_eq!(resolved.roots.document_root, sites.join("admin"));
        }
    }

    // ── one canonical site key: the four derivations must agree ──────
    //
    // Issue #290. With `sites_domain_suffix` set, `Host: shop.local` and
    // `Host: shop` selected the same document root and the same temp/session
    // directory but *different* databases — one tenant, two databases. The
    // tests below do not re-test that one symptom; they pin the invariant that
    // makes the whole class impossible: for every legal spelling of a tenant's
    // `Host`, all four derivations come out of one canonical key.
    mod site_key_agreement {
        use std::collections::HashMap;

        use ephpm_config::SqliteConfig;
        use litewire::backend::{AuthOutcome, AuthRequest, ConnectionAuthenticator};

        use super::*;
        use crate::site_backends::SiteBackends;
        use crate::site_wire_auth::SiteWireAuth;

        const SALT: &[u8] = b"abcdefghijklmnopqrst";

        fn stats() -> ephpm_query_stats::QueryStats {
            ephpm_query_stats::QueryStats::new(ephpm_query_stats::StatsConfig {
                enabled: false,
                slow_query_threshold: Duration::from_secs(1),
                max_digests: 16,
                metric_label_series_max: 16,
            })
        }

        /// The `mysql_native_password` response a real client would send.
        fn client_response(password: &str, salt: &[u8]) -> Vec<u8> {
            use sha1::{Digest, Sha1};
            let stage1: [u8; 20] = Sha1::digest(password.as_bytes()).into();
            let stage2: [u8; 20] = Sha1::digest(stage1).into();
            let mut h = Sha1::new();
            h.update(salt);
            h.update(stage2);
            let mask = h.finalize();
            stage1.iter().zip(mask).map(|(s, m)| s ^ m).collect()
        }

        /// A multi-tenant router: `sites_dir`, per-site databases, and the
        /// multi-tenant wire listener's credential minter attached — i.e. all
        /// four derivations live.
        fn router_with(
            docroot: &Path,
            sites: &Path,
            dbdir: &Path,
            suffix: Option<&str>,
            auth: &SiteWireAuth,
        ) -> Router {
            router_with_map(docroot, sites, dbdir, suffix, &[], auth)
        }

        /// [`router_with`] plus a `[server.host_map]` (issue #688).
        fn router_with_map(
            docroot: &Path,
            sites: &Path,
            dbdir: &Path,
            suffix: Option<&str>,
            host_map: &[(&str, &str)],
            auth: &SiteWireAuth,
        ) -> Router {
            let config = Config {
                server: ServerConfig {
                    listen: "0.0.0.0:8080".to_string(),
                    document_root: docroot.to_path_buf(),
                    sites_dir: Some(sites.to_path_buf()),
                    sites_domain_suffix: suffix.map(str::to_owned),
                    host_map: host_map
                        .iter()
                        .map(|(a, t)| ((*a).to_string(), (*t).to_string()))
                        .collect(),
                    ..ServerConfig::default()
                },
                php: test_php_config(),
                db: DbConfig {
                    sqlite: Some(SqliteConfig {
                        path: "unused-in-per-site-mode.db".to_string(),
                        dir: Some(dbdir.display().to_string()),
                        max_open_dbs: 8,
                        engine: "turso".to_string(),
                        proxy: ephpm_config::SqliteProxyConfig::default(),
                        sqld: None,
                        replication: ephpm_config::ReplicationConfig::default(),
                        backup: ephpm_config::DbBackupConfig::default(),
                    }),
                    ..DbConfig::default()
                },
                kv: KvConfig::default(),
                cluster: ClusterConfig::default(),
                middleware: Vec::new(),
                opcache: ephpm_config::OpcacheConfig::default(),
                cron: ephpm_config::CronConfig::default(),
                source_path: None,
            };
            let router = Router::new(&config, test_store(), None, None, None, None, None);
            assert!(router.per_site_db, "fixture must run in per-site database mode");
            router.with_per_site_db_wire(auth.clone(), "127.0.0.1:3306".to_string())
        }

        /// Everything ePHPm derives per tenant from one request's `Host`.
        #[derive(Debug, PartialEq, Eq)]
        struct Derivations {
            /// The canonical site key itself.
            key: Option<String>,
            /// (1) routing — the document root whose code runs.
            document_root: PathBuf,
            /// (2) the per-site database file the bridge and the wire listener
            /// would open.
            db_path: Option<PathBuf>,
            /// (3) the per-vhost temp + session state root.
            state_root: PathBuf,
            /// (4) the per-site wire credential injected into `$_SERVER`.
            wire_user: Option<String>,
            wire_password: Option<String>,
            /// The KV keyspace / RESP credential identity.
            kv: Option<String>,
            /// The OPcache invalidation vhost.
            opcache: String,
            /// (5) the PHP response's `ETag` cache key for a fixed
            /// method+path+query. Joined the invariant in #366: it lives in the
            /// process-wide store, so without the canonical key in it two
            /// vhosts serving the same path share one entry and tenant A's
            /// content hash can 304 tenant B.
            etag_cache_key: String,
        }

        /// Run every derivation for `host` exactly the way a request does.
        fn derive(router: &Router, backends: &SiteBackends, host: &str) -> Derivations {
            let resolved = router.resolve_site(host);
            let ids = router.site_identities(resolved.key.as_deref());
            let env: HashMap<String, String> = ids
                .db
                .as_deref()
                .map(|key| router.build_per_site_db_env_vars(key))
                .unwrap_or_default()
                .into_iter()
                .collect();
            Derivations {
                key: resolved.key.clone(),
                // The state root follows the site CONTAINER, matching
                // `handle_php` — so it names the tenant, not the tenant's web
                // root, and does not move when a site gains a `public/`.
                state_root: vhost_state_root(&resolved.roots.container),
                document_root: resolved.roots.document_root,
                db_path: ids
                    .db
                    .as_deref()
                    .map(|key| backends.db_path_for(key).expect("canonical key must be valid")),
                wire_user: env.get("DB_USER").cloned(),
                wire_password: env.get("DB_PASSWORD").cloned(),
                kv: ids.kv,
                opcache: ids.opcache,
                etag_cache_key: php_etag_cache_key(
                    "etag:",
                    resolved.key.as_deref(),
                    "GET",
                    "/index.php",
                    "",
                ),
            }
        }

        /// THE regression guard for #290: every legal spelling of one tenant's
        /// `Host` — with and without the configured suffix, with a port, in
        /// upper case, with a trailing FQDN dot — must produce byte-identical
        /// derivations. A difference in any field is an isolation or integrity
        /// bug; the shipped instance was `shop.local.db` vs `shop.db`.
        #[tokio::test]
        async fn every_host_spelling_of_one_tenant_agrees() {
            let dir = tempfile::tempdir().unwrap();
            let sites = dir.path().join("sites");
            let dbdir = dir.path().join("dbs");
            fs::create_dir_all(sites.join("shop")).unwrap();

            let backends =
                SiteBackends::new(dbdir.clone(), 8, stats(), tokio::runtime::Handle::current())
                    .expect("registry");
            let auth = SiteWireAuth::new(backends.clone()).expect("secret");
            let router = router_with(dir.path(), &sites, &dbdir, Some(".local"), &auth);

            let spellings = [
                "shop.local",      // the suffixed name a browser sends
                "shop",            // the bare directory name
                "SHOP.LOCAL",      // upper case
                "shop.local:8080", // with a port
                "shop.local.",     // trailing FQDN root dot
                "SHOP:8080",
                "shop.",
            ];

            let expected = derive(&router, &backends, spellings[0]);
            assert_eq!(expected.key.as_deref(), Some("shop"));
            assert_eq!(expected.document_root, sites.join("shop"));
            assert_eq!(expected.db_path, Some(dbdir.join("shop.db")));
            assert_eq!(expected.wire_user.as_deref(), Some("shop"));
            assert_eq!(expected.kv.as_deref(), Some("shop"));
            assert_eq!(expected.opcache, "shop");
            assert_eq!(expected.etag_cache_key, "etag:shop:GET:/index.php");

            for host in spellings {
                assert_eq!(
                    derive(&router, &backends, host),
                    expected,
                    "Host: {host} must derive exactly the same tenant identity as \
                     Host: {} — a disagreement here is issue #290",
                    spellings[0]
                );
            }
        }

        /// The wire half of the same invariant, checked by actually
        /// authenticating: the credential the router injects for a request must
        /// be accepted by the listener under the same key, and must reach the
        /// same database *file* the bridge would.
        #[tokio::test]
        async fn injected_credential_authenticates_to_the_same_database() {
            let dir = tempfile::tempdir().unwrap();
            let sites = dir.path().join("sites");
            let dbdir = dir.path().join("dbs");
            fs::create_dir_all(sites.join("shop")).unwrap();

            let backends =
                SiteBackends::new(dbdir.clone(), 8, stats(), tokio::runtime::Handle::current())
                    .expect("registry");
            let auth = SiteWireAuth::new(backends.clone()).expect("secret");
            let router = router_with(dir.path(), &sites, &dbdir, Some(".local"), &auth);

            // Credentials as injected for a request that arrived suffixed.
            let d = derive(&router, &backends, "shop.local");
            let user = d.wire_user.expect("per-site DB_USER");
            let password = d.wire_password.expect("per-site DB_PASSWORD");

            // The listener accepts them...
            let AuthOutcome::Granted(backend) = auth
                .authenticate(&AuthRequest {
                    auth_plugin: "mysql_native_password",
                    username: user.as_bytes(),
                    salt: SALT,
                    auth_response: &client_response(&password, SALT),
                    local_addr: "127.0.0.1:3306".parse().unwrap(),
                    peer_addr: "127.0.0.1:40000".parse().unwrap(),
                })
                .await
            else {
                panic!("the credential the router injected must authenticate");
            };

            // ...and hands back the same file the bridge would open.
            backend
                .connect()
                .await
                .expect("connect")
                .execute("CREATE TABLE t (v TEXT)", &[])
                .await
                .expect("write");
            assert!(dbdir.join("shop.db").exists(), "must be the canonical key's database");
            assert!(
                !dbdir.join("shop.local.db").exists(),
                "the suffixed spelling must not mint a second database — issue #290"
            );
        }

        /// Issue #689: what a request's PHP sees in `$_SERVER['DB_*']` is
        /// exactly the shared map `ephpm php --site` exports — same keys, same
        /// order, same values — with the password the listener verifies. The
        /// CLI side pins the other half (`site_db::tests`), so the two
        /// deliveries cannot drift without one of these failing.
        #[tokio::test]
        async fn request_injection_is_the_shared_db_env_map() {
            let dir = tempfile::tempdir().unwrap();
            let sites = dir.path().join("sites");
            let dbdir = dir.path().join("dbs");
            fs::create_dir_all(sites.join("shop")).unwrap();

            let backends =
                SiteBackends::new(dbdir.clone(), 8, stats(), tokio::runtime::Handle::current())
                    .expect("registry");
            let auth = SiteWireAuth::new(backends.clone()).expect("secret");
            let router = router_with(dir.path(), &sites, &dbdir, Some(".local"), &auth);

            let injected = router.build_per_site_db_env_vars("shop");
            let shared = crate::site_wire_auth::per_site_db_env_vars(
                "127.0.0.1:3306",
                "shop",
                &auth.password_for("shop"),
            );
            assert_eq!(injected, shared, "the router must inject the shared DB_* map verbatim");
            // And a second request gets the same (cached) credential.
            assert_eq!(router.build_per_site_db_env_vars("shop"), shared);
            // Fail closed: no key, no credential (never a default account).
            assert_eq!(router.build_per_site_db_env_vars(""), Vec::new());
        }

        /// Issue #688: a `[server.host_map]` alias is just another spelling of
        /// the tenant's `Host`. `api.whatsupnails.com → admin` must derive the
        /// SAME identity as `Host: admin.local` / `Host: admin` — the `admin`
        /// container, `admin.db`, `DB_USER = admin`, the `admin` keyspace and
        /// ETag cache key — and must never mint anything named after the
        /// alias. A disagreement here would be #290 again, through a new door.
        #[tokio::test]
        async fn alias_host_derives_the_canonical_tenant() {
            let dir = tempfile::tempdir().unwrap();
            let sites = dir.path().join("sites");
            let dbdir = dir.path().join("dbs");
            fs::create_dir_all(sites.join("admin")).unwrap();

            let backends =
                SiteBackends::new(dbdir.clone(), 8, stats(), tokio::runtime::Handle::current())
                    .expect("registry");
            let auth = SiteWireAuth::new(backends.clone()).expect("secret");
            let router = router_with_map(
                dir.path(),
                &sites,
                &dbdir,
                Some(".local"),
                &[("api.whatsupnails.com", "admin")],
                &auth,
            );

            let canonical = derive(&router, &backends, "admin.local");
            assert_eq!(canonical.key.as_deref(), Some("admin"));
            assert_eq!(canonical.db_path, Some(dbdir.join("admin.db")));
            assert_eq!(canonical.wire_user.as_deref(), Some("admin"));
            assert_eq!(canonical.kv.as_deref(), Some("admin"));
            assert_eq!(canonical.etag_cache_key, "etag:admin:GET:/index.php");

            for host in [
                "api.whatsupnails.com",
                "API.WHATSUPNAILS.COM:443",
                "api.whatsupnails.com.",
                "admin",
            ] {
                assert_eq!(
                    derive(&router, &backends, host),
                    canonical,
                    "Host: {host} must derive exactly the admin tenant's identity — \
                     an alias is a name for the tenant, not a tenant"
                );
            }
            assert!(
                !dbdir.join("api.whatsupnails.com.db").exists(),
                "nothing may be named after the alias host"
            );
        }

        /// Issue #291: a well-formed but unknown `Host` still gets the default
        /// document root, but no tenant identity — so nothing can mint
        /// `<that host>.db`.
        #[tokio::test]
        async fn unknown_host_gets_no_database_identity() {
            let dir = tempfile::tempdir().unwrap();
            let sites = dir.path().join("sites");
            let dbdir = dir.path().join("dbs");
            fs::create_dir_all(sites.join("shop")).unwrap();

            let backends =
                SiteBackends::new(dbdir.clone(), 8, stats(), tokio::runtime::Handle::current())
                    .expect("registry");
            let auth = SiteWireAuth::new(backends.clone()).expect("secret");
            let router = router_with(dir.path(), &sites, &dbdir, Some(".local"), &auth);

            for host in ["random.example.com", "127.0.0.1:8080", "not-a-site"] {
                let d = derive(&router, &backends, host);
                assert_eq!(d.key, None, "`{host}` names no vhost");
                assert_eq!(d.document_root, dir.path(), "unknown host still serves the default");
                assert_eq!(d.db_path, None, "`{host}` must not name a database — issue #291");
                assert_eq!(d.wire_user, None, "`{host}` must get no DB credential");
                assert_eq!(d.opcache, crate::opcache::DEFAULT_VHOST);
                // No KV keyspace either: a per-`Host` keyspace was a site
                // store minted per header value, never freed (KV stress F-2).
                assert_eq!(d.kv, None, "`{host}` must not name a KV keyspace");
            }
        }

        /// Agreement must not over-merge: with no suffix configured, `shop` and
        /// `shop.local` are two different vhost directories and therefore two
        /// different tenants, with everything separate.
        #[tokio::test]
        async fn distinct_sites_stay_distinct_without_a_suffix() {
            let dir = tempfile::tempdir().unwrap();
            let sites = dir.path().join("sites");
            let dbdir = dir.path().join("dbs");
            fs::create_dir_all(sites.join("shop")).unwrap();
            fs::create_dir_all(sites.join("shop.local")).unwrap();

            let backends =
                SiteBackends::new(dbdir.clone(), 8, stats(), tokio::runtime::Handle::current())
                    .expect("registry");
            let auth = SiteWireAuth::new(backends.clone()).expect("secret");
            let router = router_with(dir.path(), &sites, &dbdir, None, &auth);

            let bare = derive(&router, &backends, "shop");
            let dotted = derive(&router, &backends, "shop.local");

            assert_eq!(bare.key.as_deref(), Some("shop"));
            assert_eq!(dotted.key.as_deref(), Some("shop.local"));
            assert_ne!(bare.document_root, dotted.document_root);
            assert_ne!(bare.db_path, dotted.db_path);
            assert_ne!(bare.state_root, dotted.state_root);
            assert_ne!(bare.wire_password, dotted.wire_password);
            // Issue #366: the same URL path on two vhosts must not resolve to
            // one ETag cache entry — that entry decides a 304, so sharing it
            // lets one tenant's content hash answer for the other's.
            assert_ne!(
                bare.etag_cache_key, dotted.etag_cache_key,
                "two tenants requesting the same path must not share an ETag cache entry — #366"
            );
        }

        /// The whole point of #366, stated directly: two *different* vhosts
        /// asking for the identical method+path+query never collide, and every
        /// spelling of one vhost always does. The suffix is configured here so
        /// `shop.local` and `shop` are the SAME tenant while `blog` is not —
        /// which is exactly the discrimination a `Host`-derived key gets wrong.
        #[tokio::test]
        async fn etag_cache_key_isolates_two_sites_on_the_same_path() {
            let dir = tempfile::tempdir().unwrap();
            let sites = dir.path().join("sites");
            let dbdir = dir.path().join("dbs");
            for name in ["shop", "blog"] {
                fs::create_dir_all(sites.join(name)).unwrap();
            }

            let backends =
                SiteBackends::new(dbdir.clone(), 8, stats(), tokio::runtime::Handle::current())
                    .expect("registry");
            let auth = SiteWireAuth::new(backends.clone()).expect("secret");
            let router = router_with(dir.path(), &sites, &dbdir, Some(".local"), &auth);

            let shop = derive(&router, &backends, "shop.local").etag_cache_key;
            let blog = derive(&router, &backends, "blog.local").etag_cache_key;
            let unknown = derive(&router, &backends, "nobody.example.com").etag_cache_key;

            assert_eq!(shop, "etag:shop:GET:/index.php");
            assert_eq!(blog, "etag:blog:GET:/index.php");
            // A host that matched no vhost lands in the unspellable bucket, so
            // it can neither read nor poison a real tenant's entry.
            assert_eq!(unknown, "etag::GET:/index.php");
            for (a, b) in [(&shop, &blog), (&shop, &unknown), (&blog, &unknown)] {
                assert_ne!(a, b, "tenant ETag cache keys must be pairwise distinct — #366");
            }

            // ...while every legal spelling of ONE tenant still shares its own
            // entry, or the cache would simply never hit.
            for spelling in ["shop", "shop.local", "SHOP.LOCAL", "shop.local:8080", "shop."] {
                assert_eq!(
                    derive(&router, &backends, spelling).etag_cache_key,
                    shop,
                    "`{spelling}` is the same tenant and must share its ETag cache entry"
                );
            }
        }

        /// Issue #450, stated directly: the OPcache vhost a tenant gets is
        /// never the bucket an unmatched host gets, **even for a tenant that
        /// picked the sentinel's old name**.
        ///
        /// `_default` was a legal `sites_dir` directory name, so a site called
        /// `_default` and the default document root landed on one key. They
        /// then shared the watcher's `last_invalidated_version`, and whichever
        /// of the two absorbed a deploy first left the other serving stale
        /// bytecode — not merely a shared namespace, a dropped invalidation.
        ///
        /// Same shape as `etag_cache_key_isolates_two_sites_on_the_same_path`:
        /// distinct tenants never collide, every spelling of one tenant always
        /// does.
        #[tokio::test]
        async fn opcache_vhost_key_isolates_tenants_from_the_default_bucket() {
            let dir = tempfile::tempdir().unwrap();
            let sites = dir.path().join("sites");
            let dbdir = dir.path().join("dbs");
            // `_default` and `_all` are ordinary vhost names — that is the
            // whole problem, so the fixture creates them as real tenants.
            for name in ["shop", "blog", "_default", "_all"] {
                fs::create_dir_all(sites.join(name)).unwrap();
            }

            let backends =
                SiteBackends::new(dbdir.clone(), 8, stats(), tokio::runtime::Handle::current())
                    .expect("registry");
            let auth = SiteWireAuth::new(backends.clone()).expect("secret");
            let router = router_with(dir.path(), &sites, &dbdir, Some(".local"), &auth);

            let shop = derive(&router, &backends, "shop.local").opcache;
            let blog = derive(&router, &backends, "blog.local").opcache;
            let named_default = derive(&router, &backends, "_default.local").opcache;
            let named_all = derive(&router, &backends, "_all.local").opcache;
            let unmatched = derive(&router, &backends, "nobody.example.com").opcache;

            assert_eq!(shop, "shop");
            assert_eq!(blog, "blog");
            // A tenant literally named `_default` keeps its own key...
            assert_eq!(named_default, "_default");
            assert_eq!(named_all, "_all");
            // ...because the sentinel is not that name.
            assert_eq!(unmatched, crate::opcache::DEFAULT_VHOST);
            assert_ne!(
                named_default, unmatched,
                "a site named `_default` must not share the default docroot's OPcache \
                 invalidation counter — issue #450"
            );
            assert_ne!(
                named_all,
                crate::opcache::BROADCAST_VHOST,
                "a site named `_all` must not sit on the broadcast key — issue #450"
            );
            for (a, b) in [
                (&shop, &blog),
                (&shop, &unmatched),
                (&blog, &named_default),
                (&named_default, &named_all),
            ] {
                assert_ne!(a, b, "OPcache vhost keys must be pairwise distinct — #450");
            }

            // ...while every legal spelling of ONE tenant still shares its own
            // key, or `ephpm deploy --site shop` would miss requests that
            // arrived under a different spelling of the same vhost.
            for spelling in ["shop", "shop.local", "SHOP.LOCAL", "shop.local:8080", "shop."] {
                assert_eq!(
                    derive(&router, &backends, spelling).opcache,
                    shop,
                    "`{spelling}` is the same tenant and must share its OPcache vhost"
                );
            }
            // And every spelling of the unmatched bucket collapses to the one
            // sentinel rather than minting a key per header value.
            for host in ["nobody.example.com", "127.0.0.1:8080", "not-a-site"] {
                assert_eq!(derive(&router, &backends, host).opcache, unmatched);
            }
        }

        /// The wire path applies [`normalize_host_key`] to the client-asserted
        /// username. A canonical key must be a **fixed point** of it, or the
        /// key the router injects and the key the listener resolves would be
        /// two different tenants.
        #[tokio::test]
        async fn canonical_keys_are_fixed_points_of_the_wire_normalization() {
            let dir = tempfile::tempdir().unwrap();
            let sites = dir.path().join("sites");
            for name in ["shop", "blog.example.com", "a-b_c"] {
                fs::create_dir_all(sites.join(name)).unwrap();
            }
            let dbdir = dir.path().join("dbs");
            let backends =
                SiteBackends::new(dbdir.clone(), 8, stats(), tokio::runtime::Handle::current())
                    .expect("registry");
            let auth = SiteWireAuth::new(backends).expect("secret");
            let router = router_with(dir.path(), &sites, &dbdir, Some(".local"), &auth);

            for host in ["shop.local", "SHOP", "blog.example.com.", "a-b_c:8080"] {
                let key = router.canonical_site_key(host).expect("known site");
                assert_eq!(normalize_host_key(&key), key, "`{key}` must normalize to itself");
                assert!(is_valid_site_key(&key), "`{key}` must pass the allowlist gate");
            }
        }
    }

    /// Issue #376 — which KV store the native-middleware chain is handed.
    ///
    /// The chain's `kv_*` callbacks take no request pointer, so the store is
    /// bound per request via a thread-local scope. These tests pin the
    /// *selection* — the part that decides tenancy — rather than the FFI
    /// plumbing (covered by `ephpm_middleware::host`'s own tests).
    mod middleware_kv_scope {
        use super::*;

        /// A multi-tenant router sharing one `MultiTenantStore`, exactly as
        /// `start_kv_service` builds it for the RESP listener and the PHP path.
        fn multi_tenant_router(
            dir: &Path,
            sites: &Path,
        ) -> (Router, Arc<Store>, ephpm_kv::multi_tenant::MultiTenantStore) {
            let config = Config {
                server: ServerConfig {
                    listen: "0.0.0.0:8080".to_string(),
                    document_root: dir.to_path_buf(),
                    sites_dir: Some(sites.to_path_buf()),
                    sites_domain_suffix: Some(".local".to_string()),
                    ..ServerConfig::default()
                },
                php: test_php_config(),
                db: DbConfig::default(),
                kv: KvConfig::default(),
                cluster: ClusterConfig::default(),
                middleware: Vec::new(),
                opcache: ephpm_config::OpcacheConfig::default(),
                cron: ephpm_config::CronConfig::default(),
                source_path: None,
            };
            let global = test_store();
            let mt = ephpm_kv::multi_tenant::MultiTenantStore::new(
                Arc::clone(&global),
                StoreConfig::default(),
            );
            let router =
                Router::new(&config, Arc::clone(&global), Some(mt.clone()), None, None, None, None);
            (router, global, mt)
        }

        /// Two vhosts get two physically separate stores, and each is the same
        /// `Arc` PHP's `ephpm_kv_*` resolves for that vhost — so a module and
        /// the app it fronts share a keyspace, and two tenants never do.
        #[tokio::test]
        async fn each_site_gets_its_own_store_and_it_is_phps_store() {
            let dir = tempfile::tempdir().unwrap();
            let sites = dir.path().join("sites");
            for name in ["shop", "blog"] {
                fs::create_dir_all(sites.join(name)).unwrap();
            }
            let (router, global, mt) = multi_tenant_router(dir.path(), &sites);

            let shop = router
                .middleware_kv_store(router.resolve_site("shop.local").key.as_deref())
                .expect("a matched vhost gets its own store");
            let blog = router
                .middleware_kv_store(router.resolve_site("blog.local").key.as_deref())
                .expect("a matched vhost gets its own store");

            assert!(!Arc::ptr_eq(&shop, &blog), "two tenants must not share one store");
            assert!(!Arc::ptr_eq(&shop, &global), "a tenant must not be handed the global store");

            // The same handle the PHP bridge is given for that vhost — this is
            // what makes "middleware reads a key PHP wrote" true (#376 case 1).
            assert!(Arc::ptr_eq(&shop, &mt.get_site_store("shop")));
            assert!(Arc::ptr_eq(&blog, &mt.get_site_store("blog")));

            // And the separation is physical, not a key prefix.
            shop.set("same-name".into(), b"shop".to_vec(), None);
            assert_eq!(blog.get("same-name"), None);
            assert_eq!(global.get("same-name"), None);
        }

        /// Every legal spelling of one tenant lands on one store, or a module's
        /// per-tenant state would fragment the way #390's raw `Host` key did.
        #[tokio::test]
        async fn every_spelling_of_one_tenant_resolves_the_same_store() {
            let dir = tempfile::tempdir().unwrap();
            let sites = dir.path().join("sites");
            fs::create_dir_all(sites.join("shop")).unwrap();
            let (router, ..) = multi_tenant_router(dir.path(), &sites);

            let expected = router
                .middleware_kv_store(router.resolve_site("shop.local").key.as_deref())
                .expect("known site");
            for spelling in ["shop", "shop.local", "SHOP.LOCAL", "shop.local:8080", "shop."] {
                let got = router
                    .middleware_kv_store(router.resolve_site(spelling).key.as_deref())
                    .expect("known site");
                assert!(Arc::ptr_eq(&expected, &got), "`{spelling}` must reach one store");
            }
        }

        /// A host that matched no vhost has no tenant identity, so it gets the
        /// process-global store (`None` = no override) rather than a keyspace
        /// minted from the header. The chain runs on every request, static
        /// files included, and site stores are never evicted — a `Host`-derived
        /// store here would grow the site map without bound.
        #[tokio::test]
        async fn an_unmatched_host_gets_no_site_store() {
            let dir = tempfile::tempdir().unwrap();
            let sites = dir.path().join("sites");
            fs::create_dir_all(sites.join("shop")).unwrap();
            let (router, _global, mt) = multi_tenant_router(dir.path(), &sites);

            for host in ["nobody.example.com", "127.0.0.1:8080", "not-a-site"] {
                let resolved = router.resolve_site(host);
                assert_eq!(resolved.key, None, "`{host}` names no vhost");
                assert!(
                    router.middleware_kv_store(resolved.key.as_deref()).is_none(),
                    "`{host}` must not mint a keyspace"
                );
            }
            assert_eq!(mt.site_count(), 0, "no site store may be created by an unknown Host");
        }

        /// KV stress report F-2: the PHP lane used to key an unmatched request's
        /// store on its raw `Host`, so N requests with N unique headers created
        /// N never-freed site stores (30,000 → +1.9 GB) and handed each one a
        /// RESP credential. Drive the exact derivation a PHP request runs —
        /// `resolve_site` → `site_identities` → `kv_scope` / `build_kv_env_vars`
        /// — for many unknown hosts and require zero stores and no credentials,
        /// while a real vhost still gets both.
        #[tokio::test]
        async fn unknown_hosts_create_zero_php_kv_stores() {
            use ephpm_php::kv_bridge::KvSiteScope;

            let dir = tempfile::tempdir().unwrap();
            let sites = dir.path().join("sites");
            fs::create_dir_all(sites.join("shop")).unwrap();
            let config = Config {
                server: ServerConfig {
                    listen: "0.0.0.0:8080".to_string(),
                    document_root: dir.path().to_path_buf(),
                    sites_dir: Some(sites.clone()),
                    sites_domain_suffix: Some(".local".to_string()),
                    ..ServerConfig::default()
                },
                php: test_php_config(),
                db: DbConfig::default(),
                // RESP + secret on, so credential injection is live and the
                // test can see an unknown host being refused one.
                kv: KvConfig {
                    secret: Some("test-secret".to_string()),
                    redis_compat: ephpm_config::KvRedisCompatConfig {
                        enabled: true,
                        ..ephpm_config::KvRedisCompatConfig::default()
                    },
                    ..KvConfig::default()
                },
                cluster: ClusterConfig::default(),
                middleware: Vec::new(),
                opcache: ephpm_config::OpcacheConfig::default(),
                cron: ephpm_config::CronConfig::default(),
                source_path: None,
            };
            let global = test_store();
            let mt = ephpm_kv::multi_tenant::MultiTenantStore::new(
                Arc::clone(&global),
                StoreConfig::default(),
            );
            let router =
                Router::new(&config, Arc::clone(&global), Some(mt.clone()), None, None, None, None);

            for i in 0..2_000 {
                let host = format!("h{i}.flood");
                let resolved = router.resolve_site(&host);
                assert_eq!(resolved.key, None, "`{host}` names no vhost");
                let ids = router.site_identities(resolved.key.as_deref());
                assert_eq!(ids.kv, None, "`{host}` must not name a KV keyspace");
                assert!(
                    matches!(kv_scope(Some(&mt), ids.kv.as_deref()), KvSiteScope::Unmatched),
                    "`{host}` must get no store — not a per-Host one, not the global one"
                );
                assert!(
                    router.build_kv_env_vars(ids.kv.as_deref()).is_empty(),
                    "`{host}` must get no RESP credential"
                );
            }
            assert_eq!(mt.site_count(), 0, "2,000 unknown Hosts must create zero KV stores");

            // A real vhost still gets its own store and credential, under its
            // canonical key whatever the spelling.
            let ids = router.site_identities(router.resolve_site("SHOP.local:8080").key.as_deref());
            assert_eq!(ids.kv.as_deref(), Some("shop"));
            let KvSiteScope::Site(shop) = kv_scope(Some(&mt), ids.kv.as_deref()) else {
                panic!("a matched vhost must get its site store");
            };
            assert!(Arc::ptr_eq(&shop, &mt.get_site_store("shop")));
            let env: HashMap<String, String> =
                router.build_kv_env_vars(ids.kv.as_deref()).into_iter().collect();
            assert_eq!(env.get("EPHPM_REDIS_USERNAME").map(String::as_str), Some("shop"));
            assert_eq!(mt.site_count(), 1);

            // Single-site mode (no multi-tenant store) is untouched: the global
            // store, matched or not.
            assert!(matches!(kv_scope(None, None), KvSiteScope::Global));
        }

        /// Single-site mode has one store and nothing to isolate, so the scope
        /// is never overridden — the pre-#376 behaviour, unchanged.
        #[tokio::test]
        async fn single_site_mode_never_overrides_the_global_store() {
            let dir = tempfile::tempdir().unwrap();
            let router = test_router(dir.path());
            assert!(router.middleware_kv_store(None).is_none());
            assert!(router.middleware_kv_store(Some("anything")).is_none());
        }

        /// Selecting the right store is only half of it — the router has to
        /// actually *enter* the scope around the chain. This drives a real
        /// mounted module end to end through `static_request_phase` (the one
        /// chain-invoking path with no PHP runtime in it) and reads the effect
        /// out of the store: a per-tenant counter must land in the tenant's own
        /// store and nowhere else.
        #[tokio::test]
        async fn the_router_enters_the_site_scope_around_the_chain() {
            let dir = tempfile::tempdir().unwrap();
            let sites = dir.path().join("sites");
            for name in ["shop", "blog"] {
                fs::create_dir_all(sites.join(name)).unwrap();
            }
            let (router, global, mt) = multi_tenant_router(dir.path(), &sites);
            // A generous budget: this test is about *where* the counter lands,
            // not about tripping the limit.
            let chain =
                crate::middleware::MiddlewareChain::load(&[ephpm_config::MiddlewareMount {
                    library: "ratelimit".to_string(),
                    match_pattern: None,
                    order: 10,
                    config: Some(serde_json::json!({ "per_ip_rps": 1000 })),
                }])
                .expect("load builtin ratelimit");
            let router = router.with_middleware_chain(Some(Arc::new(chain)));

            let addr: SocketAddr = "198.51.100.20:5000".parse().unwrap();
            let gate = |site: Option<&str>| {
                router.static_request_phase(
                    None, "GET", "/a.css", "", addr, site, "ignored", false, None, None,
                )
            };
            assert!(matches!(gate(Some("shop")), StaticGate::Continue(_)));
            assert!(matches!(gate(Some("blog")), StaticGate::Continue(_)));

            // The module writes `mw:rl:<vhost>:<client>:<window>`. Find it in
            // each tenant's own store, and confirm the counter is per-tenant.
            let shop_store = mt.get_site_store("shop");
            let blog_store = mt.get_site_store("blog");
            let count_in = |store: &Arc<Store>, vhost: &str| -> Option<i64> {
                store
                    .keys(&format!("mw:rl:{vhost}:*"))
                    .first()
                    .and_then(|k| store.get(k))
                    .and_then(|v| String::from_utf8_lossy(&v).parse().ok())
            };
            assert_eq!(count_in(&shop_store, "shop"), Some(1), "shop counted in shop's store");
            assert_eq!(count_in(&blog_store, "blog"), Some(1), "blog counted in blog's store");
            assert_eq!(count_in(&shop_store, "blog"), None, "no cross-tenant key in shop's store");
            assert_eq!(count_in(&blog_store, "shop"), None, "no cross-tenant key in blog's store");
            // And nothing leaked into the process-global store, which is where
            // operator-owned middleware state lives (#384).
            assert_eq!(count_in(&global, "shop"), None);
            assert_eq!(count_in(&global, "blog"), None);
        }

        // ── the other two chain call sites, and the argument (#451) ────────
        //
        // `the_router_enters_the_site_scope_around_the_chain` above pins ONE
        // of the three places the router enters the scope, and pins it by
        // calling `static_request_phase` with a site key the test supplies.
        // Deleting `enter_site_kv` at the `handle_php` call site or the
        // response-phase call site failed no test, and nothing checked that
        // `handle_inner` passes `resolved.key` rather than `server_name` — a
        // swap that would restore #390 with every other test green. The tests
        // below close both holes, and each fails on a single-line revert.

        /// A probe that stamps the KV store in **both** middleware phases,
        /// keyed by the tenant identity the chain was handed and the request
        /// path: `mw:probe:<phase>:<vhost>:<path>`.
        ///
        /// One key makes two separate things observable. **Which store** the
        /// router scoped the chain to — the key lands there and nowhere else —
        /// and **which value** the router passed as the site key, since the
        /// key is named after it. No shipped module writes KV in the response
        /// phase, so a probe is also the only way to reach that call site at
        /// all; hence `MiddlewareChain::with_test_response_module`.
        struct KvScopeProbe;

        fn stamp(req: &ephpm_middleware::Request<'_>, phase: &str) {
            let vhost = req.vhost_id().unwrap_or(ephpm_middleware::UNMATCHED_VHOST);
            // Deliberately not asserted here: a panic inside a module is
            // caught by the chain and turned into a 500, so it would never
            // surface as a test failure. The absent key is what the caller
            // asserts on.
            let _ = req.host().kv_set(&format!("mw:probe:{phase}:{vhost}:{}", req.path()), b"1", 0);
        }

        impl ephpm_middleware::Middleware for KvScopeProbe {
            fn init(_config: &serde_json::Value) -> Result<Self, String> {
                Ok(Self)
            }

            fn invoke(&self, req: &ephpm_middleware::Request<'_>) -> ephpm_middleware::Response {
                stamp(req, "req");
                ephpm_middleware::Response::cont()
            }
        }

        impl ephpm_middleware::ResponseMiddleware for KvScopeProbe {
            fn invoke_response(
                &self,
                req: &ephpm_middleware::Request<'_>,
                _resp: &mut ephpm_middleware::ResponseView<'_>,
            ) {
                stamp(req, "resp");
            }
        }

        /// A multi-tenant router with [`KvScopeProbe`] mounted.
        ///
        /// The fixture's `sites_domain_suffix = ".local"` is what lets these
        /// tests tell `resolved.key` from `server_name` at all: `Host:
        /// shop.local` has key `shop` and server name `shop.local`, so a swap
        /// renames the probe's key instead of being invisible.
        fn probe_router(
            dir: &Path,
            sites: &Path,
        ) -> (Router, Arc<Store>, ephpm_kv::multi_tenant::MultiTenantStore) {
            let (router, global, mt) = multi_tenant_router(dir, sites);
            let chain = crate::middleware::MiddlewareChain::with_test_response_module::<KvScopeProbe>(
                "kv-scope-probe",
                &serde_json::Value::Null,
            );
            (router.with_middleware_chain(Some(Arc::new(chain))), global, mt)
        }

        /// Two tenants, each with a PHP entrypoint and a static asset.
        fn probe_sites(dir: &Path) -> PathBuf {
            let sites = dir.join("sites");
            for name in ["shop", "blog"] {
                fs::create_dir_all(sites.join(name)).unwrap();
                fs::write(sites.join(name).join("index.php"), b"<?php echo 1;").unwrap();
                fs::write(sites.join(name).join("a.css"), b"body{}").unwrap();
            }
            sites
        }

        fn probe_addr() -> SocketAddr {
            "198.51.100.30:5000".parse().unwrap()
        }

        /// Issue #451(1): the chain that runs on the **PHP** path — the common
        /// one — must run inside this vhost's KV scope.
        ///
        /// Driven through `handle` rather than `handle_php` so `handle_inner`'s
        /// choice of argument is on the hook too: the key is named `shop`,
        /// which is `resolved.key`, not `shop.local`, which is `server_name`.
        /// (Stub mode answers the PHP request with a 500 or a stub 200 — the
        /// chain has already run either way, which is the point.)
        #[tokio::test]
        async fn the_php_path_enters_the_site_scope_around_the_chain() {
            let dir = tempfile::tempdir().unwrap();
            let sites = probe_sites(dir.path());
            let (router, global, mt) = probe_router(dir.path(), &sites);

            let _ = router
                .handle(get_with_host("/index.php", "shop.local"), probe_addr(), false)
                .await
                .unwrap();

            let shop = mt.get_site_store("shop");
            assert!(
                shop.get("mw:probe:req:shop:/index.php").is_some(),
                "the PHP path's chain must run inside this vhost's KV scope, keyed by the \
                 canonical site key — issue #451"
            );
            assert!(
                shop.get("mw:probe:resp:shop:/index.php").is_some(),
                "the response phase must run inside this vhost's KV scope too — issue #451"
            );
            // Nothing else — in particular nothing named after the request
            // host, which is what a `server_name` argument would produce.
            let mut got = shop.keys("mw:probe:*");
            got.sort();
            assert_eq!(
                got,
                vec![
                    "mw:probe:req:shop:/index.php".to_string(),
                    "mw:probe:resp:shop:/index.php".to_string(),
                ]
            );
            assert!(
                global.keys("mw:probe:*").is_empty(),
                "a tenant's middleware state must not land in the process-global store"
            );
        }

        /// Issue #451(1), response phase on the **static** path: the same
        /// guarantee for the one call site no shipped module can reach.
        ///
        /// The sibling test above pins `static_request_phase` when called
        /// directly with a supplied site key; this drives it the way
        /// `handle_inner` does, and adds the response phase behind it.
        #[tokio::test]
        async fn the_static_path_enters_the_site_scope_in_both_phases() {
            let dir = tempfile::tempdir().unwrap();
            let sites = probe_sites(dir.path());
            let (router, global, mt) = probe_router(dir.path(), &sites);

            let resp = router
                .handle(get_with_host("/a.css", "shop.local"), probe_addr(), false)
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "the probe must not have blocked the file");

            let shop = mt.get_site_store("shop");
            assert!(
                shop.get("mw:probe:req:shop:/a.css").is_some(),
                "the static request phase must run inside this vhost's KV scope — issue #451"
            );
            assert!(
                shop.get("mw:probe:resp:shop:/a.css").is_some(),
                "the response phase must run inside this vhost's KV scope — issue #451"
            );
            assert!(
                global.keys("mw:probe:*").is_empty(),
                "a tenant's middleware state must not land in the process-global store"
            );
        }

        /// Issue #451(2), stated on its own: **every** chain call site is told
        /// the canonical site key, never the request host.
        ///
        /// Swapping `resolved.key` back to `server_name` at any one of the
        /// three call sites leaves the rest of this module passing, because
        /// nothing else inspects a value where the two differ. Here they do:
        /// `Host: shop.local` resolves to key `shop`, so a swap both renames
        /// every probe key and — since the same value picks the store — moves
        /// it into a keyspace minted from the header. That is #390 restored.
        #[tokio::test]
        async fn every_chain_call_site_is_told_the_canonical_key_not_the_host() {
            let dir = tempfile::tempdir().unwrap();
            let sites = probe_sites(dir.path());
            let (router, _global, mt) = probe_router(dir.path(), &sites);

            for (host, key) in [("shop.local", "shop"), ("blog.local", "blog")] {
                for path in ["/a.css", "/index.php"] {
                    let _ = router
                        .handle(get_with_host(path, host), probe_addr(), false)
                        .await
                        .unwrap();
                }
                let store = mt.get_site_store(key);
                let mut got = store.keys("mw:probe:*");
                got.sort();
                assert_eq!(
                    got,
                    vec![
                        format!("mw:probe:req:{key}:/a.css"),
                        format!("mw:probe:req:{key}:/index.php"),
                        format!("mw:probe:resp:{key}:/a.css"),
                        format!("mw:probe:resp:{key}:/index.php"),
                    ],
                    "`Host: {host}` must reach the chain as tenant `{key}` — at every call site, \
                     and in {key}'s own store — issues #390/#451"
                );
            }

            // ...and the host spelling never became a tenant of its own.
            for spelling in ["shop.local", "blog.local"] {
                assert!(
                    mt.get_site_store(spelling).keys("mw:probe:*").is_empty(),
                    "`{spelling}` must not have minted its own middleware keyspace"
                );
            }
        }
    }

    // ── streaming compression (worker send_response_stream) ────────

    fn compression_with(streaming: StreamingCompression) -> CompressionSettings {
        CompressionSettings { enabled: true, level: 1, min_size: 1024, streaming }
    }

    fn sse_headers() -> Vec<(String, String)> {
        vec![
            ("Content-Type".to_string(), "text/event-stream".to_string()),
            ("Cache-Control".to_string(), "no-store".to_string()),
        ]
    }

    /// A fresh, un-tripped abort flag — the state `response_begin` hands to
    /// hyper for a healthy streamed response.
    fn live_stream() -> ephpm_php::worker_bridge::StreamAbortFlag {
        Arc::new(std::sync::atomic::AtomicBool::new(false))
    }

    #[test]
    fn streaming_compression_parse() {
        assert_eq!(StreamingCompression::parse("off"), Some(StreamingCompression::Off));
        assert_eq!(StreamingCompression::parse("sse"), Some(StreamingCompression::Sse));
        assert_eq!(StreamingCompression::parse("all"), Some(StreamingCompression::All));
        assert_eq!(StreamingCompression::parse("SSE"), Some(StreamingCompression::Sse));
        assert_eq!(StreamingCompression::parse("gzip"), None, "unknown must not parse");
        assert_eq!(StreamingCompression::parse(""), None);
    }

    #[test]
    fn streamed_brotli_predicate() {
        let sse = sse_headers();
        let html = vec![("Content-Type".to_string(), "text/html".to_string())];
        let encoded = vec![
            ("Content-Type".to_string(), "text/event-stream".to_string()),
            ("Content-Encoding".to_string(), "gzip".to_string()),
        ];

        // Off: never, regardless of everything else.
        assert!(!streamed_response_wants_brotli(&sse, true, StreamingCompression::Off));
        // No client brotli support: never.
        assert!(!streamed_response_wants_brotli(&sse, false, StreamingCompression::Sse));
        assert!(!streamed_response_wants_brotli(&sse, false, StreamingCompression::All));
        // Sse: only text/event-stream.
        assert!(streamed_response_wants_brotli(&sse, true, StreamingCompression::Sse));
        assert!(!streamed_response_wants_brotli(&html, true, StreamingCompression::Sse));
        // All: any content type.
        assert!(streamed_response_wants_brotli(&html, true, StreamingCompression::All));
        // Never double-encode a body PHP already encoded.
        assert!(!streamed_response_wants_brotli(&encoded, true, StreamingCompression::Sse));
        assert!(!streamed_response_wants_brotli(&encoded, true, StreamingCompression::All));
        // Charset suffix on the content type still matches.
        let sse_charset =
            vec![("content-type".to_string(), "text/event-stream; charset=utf-8".to_string())];
        assert!(streamed_response_wants_brotli(&sse_charset, true, StreamingCompression::Sse));
    }

    /// The zero-behavior-change contract: with the default `Off` the
    /// response has no compression headers and the body bytes pass
    /// through untouched, even for a brotli-capable client.
    #[tokio::test]
    async fn streamed_response_off_is_identity() {
        let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(4);
        let resp = build_streamed_worker_response(
            200,
            sse_headers(),
            rx,
            live_stream(),
            true,
            compression_with(StreamingCompression::Off),
        );
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(resp.headers().get("content-encoding").is_none(), "Off must not set an encoding");

        tx.send(Bytes::from_static(
            b"data: one

",
        ))
        .await
        .unwrap();
        tx.send(Bytes::from_static(
            b"data: two

",
        ))
        .await
        .unwrap();
        drop(tx);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(
            &body[..],
            b"data: one

data: two

"
        );
    }

    #[tokio::test]
    async fn streamed_response_sse_compresses_and_round_trips() {
        let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(4);
        let resp = build_streamed_worker_response(
            200,
            sse_headers(),
            rx,
            live_stream(),
            true,
            compression_with(StreamingCompression::Sse),
        );
        assert_eq!(
            resp.headers().get("content-encoding").and_then(|v| v.to_str().ok()),
            Some("br")
        );
        assert_eq!(
            resp.headers().get("vary").and_then(|v| v.to_str().ok()),
            Some("Accept-Encoding")
        );
        // PHP-supplied headers survive.
        assert_eq!(
            resp.headers().get("cache-control").and_then(|v| v.to_str().ok()),
            Some("no-store")
        );

        tx.send(Bytes::from_static(
            b"data: one

",
        ))
        .await
        .unwrap();
        tx.send(Bytes::from_static(
            b"data: two

",
        ))
        .await
        .unwrap();
        drop(tx);
        let wire = resp.into_body().collect().await.unwrap().to_bytes();
        assert!(!wire.is_empty());

        let mut plain = Vec::new();
        let mut dec = brotli::Decompressor::new(&wire[..], 4096);
        std::io::Read::read_to_end(&mut dec, &mut plain).expect("valid brotli stream");
        assert_eq!(
            &plain[..],
            b"data: one

data: two

"
        );
    }

    #[tokio::test]
    async fn streamed_response_sse_mode_leaves_non_sse_alone() {
        let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(4);
        let headers = vec![("Content-Type".to_string(), "application/octet-stream".to_string())];
        let resp = build_streamed_worker_response(
            200,
            headers,
            rx,
            live_stream(),
            true,
            compression_with(StreamingCompression::Sse),
        );
        assert!(resp.headers().get("content-encoding").is_none());
        tx.send(Bytes::from_static(b"\x00\x01raw")).await.unwrap();
        drop(tx);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&body[..], b"\x00\x01raw");
    }

    // -- a bailout mid-stream must break the response, not finish it ----
    //
    // Once `send_response_stream` has delivered status + headers they are on
    // the wire and cannot be retracted. The only remaining way to tell the
    // client "this failed" is to refuse to terminate the body correctly: hyper
    // must see an error, so it emits no terminating chunk under
    // `Transfer-Encoding: chunked`. A clean short body and an aborted short
    // body carry identical bytes — only the terminal item differs, which is
    // what these tests pin.

    /// Worker dies mid-stream, uncompressed: the body resolves to an **error**.
    /// Before the fix, dropping the chunk sender was indistinguishable from a
    /// normal end of body, so the client read a well-formed, truncated `200`.
    #[tokio::test]
    async fn streamed_response_aborts_when_worker_bails_mid_body() {
        let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(4);
        let aborted = live_stream();
        let resp = build_streamed_worker_response(
            200,
            sse_headers(),
            rx,
            Arc::clone(&aborted),
            true,
            compression_with(StreamingCompression::Off),
        );
        // The 200 status line already went out. That is the premise here, not
        // a bug — it cannot be retracted, only contradicted by the framing.
        assert_eq!(resp.status(), StatusCode::OK);

        tx.send(Bytes::from_static(b"data: one\n\n")).await.unwrap();
        // Reproduce `clear_in_flight_streams`'s ordering exactly: set the flag,
        // THEN drop the sender. The reverse order would race.
        aborted.store(true, std::sync::atomic::Ordering::SeqCst);
        drop(tx);

        let err = resp
            .into_body()
            .collect()
            .await
            .expect_err("an aborted stream must not collect into a complete body");
        assert!(
            err.to_string().contains("incomplete"),
            "the error should say why the transfer failed, got: {err}"
        );
    }

    /// Same, through the brotli streaming wrapper: the flag is read on the
    /// outer stream, which ends only after the encoder task's upstream does, so
    /// compression must not swallow the abort.
    #[tokio::test]
    async fn streamed_brotli_response_aborts_when_worker_bails_mid_body() {
        let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(4);
        let aborted = live_stream();
        let resp = build_streamed_worker_response(
            200,
            sse_headers(),
            rx,
            Arc::clone(&aborted),
            true,
            compression_with(StreamingCompression::Sse),
        );
        assert_eq!(
            resp.headers().get("content-encoding").and_then(|v| v.to_str().ok()),
            Some("br"),
            "precondition: this test must exercise the compressed path"
        );

        tx.send(Bytes::from_static(b"data: one\n\n")).await.unwrap();
        aborted.store(true, std::sync::atomic::Ordering::SeqCst);
        drop(tx);

        assert!(
            resp.into_body().collect().await.is_err(),
            "an aborted brotli stream must not collect into a complete body"
        );
    }

    /// The inverse guard: a stream that ends with the flag clear still
    /// completes normally. Without it, "always error" would satisfy the two
    /// tests above while breaking every streamed response in the product.
    #[tokio::test]
    async fn streamed_response_completes_when_abort_flag_stays_clear() {
        let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(4);
        let aborted = live_stream();
        let resp = build_streamed_worker_response(
            200,
            sse_headers(),
            rx,
            Arc::clone(&aborted),
            true,
            compression_with(StreamingCompression::Off),
        );
        tx.send(Bytes::from_static(b"data: one\n\n")).await.unwrap();
        drop(tx);
        assert!(!aborted.load(std::sync::atomic::Ordering::SeqCst));
        let body = resp.into_body().collect().await.expect("clean EOF").to_bytes();
        assert_eq!(&body[..], b"data: one\n\n");
    }

    // -- metrics label helper (#136) --------------------------------

    #[test]
    fn method_metric_label_standard_methods_are_static() {
        // Standard verbs map to their canonical spelling with no allocation.
        assert_eq!(method_metric_label(&hyper::Method::GET), "GET");
        assert_eq!(method_metric_label(&hyper::Method::POST), "POST");
        assert_eq!(method_metric_label(&hyper::Method::PUT), "PUT");
        assert_eq!(method_metric_label(&hyper::Method::DELETE), "DELETE");
        assert_eq!(method_metric_label(&hyper::Method::HEAD), "HEAD");
        assert_eq!(method_metric_label(&hyper::Method::OPTIONS), "OPTIONS");
        assert_eq!(method_metric_label(&hyper::Method::PATCH), "PATCH");
        assert_eq!(method_metric_label(&hyper::Method::TRACE), "TRACE");
        assert_eq!(method_metric_label(&hyper::Method::CONNECT), "CONNECT");
    }

    #[test]
    fn method_metric_label_custom_method_collapses_to_other() {
        // A non-standard verb must NOT be reflected verbatim into the label --
        // that would let a client explode Prometheus `method` cardinality.
        let custom = hyper::Method::from_bytes(b"WHATEVER").unwrap();
        assert_eq!(method_metric_label(&custom), "OTHER");
    }

    #[test]
    fn method_metric_label_matches_as_str_for_standard_verbs() {
        // For the standard verbs the label is byte-identical to the previous
        // `method.as_str().to_string()` behavior -- this pins that the
        // allocation-free path did not change what the label reports.
        for m in [
            hyper::Method::GET,
            hyper::Method::POST,
            hyper::Method::PUT,
            hyper::Method::DELETE,
            hyper::Method::HEAD,
            hyper::Method::OPTIONS,
            hyper::Method::PATCH,
            hyper::Method::TRACE,
            hyper::Method::CONNECT,
        ] {
            assert_eq!(method_metric_label(&m), m.as_str());
        }
    }

    #[test]
    fn status_label_matches_code_for_known_statuses() {
        // The status label switched from `as_u16().to_string()` (an alloc) to
        // a `&'static str` lookup. For every code this server emits, the
        // label must still be the exact 3-digit string the old path produced.
        for code in [
            200u16, 201, 202, 204, 206, 301, 302, 303, 304, 307, 308, 400, 401, 403, 404, 405, 406,
            409, 410, 413, 415, 421, 422, 429, 500, 501, 502, 503, 504,
        ] {
            let status = StatusCode::from_u16(code).unwrap();
            assert_eq!(status_metric_label(status), code.to_string());
        }
    }

    #[test]
    fn status_label_unknown_code_collapses_to_other() {
        // An exotic status (e.g. a PHP app returning 418) must not become its
        // own Prometheus series -- it collapses to "other".
        assert_eq!(status_metric_label(StatusCode::from_u16(418).unwrap()), "other");
        assert_eq!(status_metric_label(StatusCode::from_u16(299).unwrap()), "other");
    }

    // -- request-timeout disable (#135) -----------------------------

    #[test]
    fn request_timeout_zero_yields_zero_duration() {
        // `[server.timeouts] request = 0` must produce a zero `request_timeout`
        // so `handle` takes the no-timer fast path. A non-zero value must not.
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config {
            server: ServerConfig {
                document_root: dir.path().to_path_buf(),
                ..ServerConfig::default()
            },
            php: test_php_config(),
            db: DbConfig::default(),
            kv: KvConfig::default(),
            cluster: ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };

        config.server.timeouts.request = 0;
        let router = Router::new(&config, test_store(), None, None, None, None, None);
        assert!(
            router.request_timeout.is_zero(),
            "request = 0 must disable the per-request deadline"
        );

        config.server.timeouts.request = 30;
        let router = Router::new(&config, test_store(), None, None, None, None, None);
        assert_eq!(router.request_timeout, Duration::from_secs(30));
    }

    // ── Readiness: database proxy upstream (issue #226) ───────────────────

    /// A `DbProxyHealth` with one MySQL proxy configured.
    fn health_with_mysql() -> Arc<crate::db_health::DbProxyHealth> {
        let mut config = Config::default();
        config.db.mysql = Some(ephpm_config::DbBackendConfig {
            url: "mysql://root@127.0.0.1:3307/main".to_string(),
            listen: Some("127.0.0.1:3306".to_string()),
            ..Default::default()
        });
        crate::db_health::DbProxyHealth::from_config(&config).expect("valid db config")
    }

    /// No `[db.mysql]` / `[db.postgres]` at all: readiness must not mention
    /// databases. That is the overwhelming majority of deployments (embedded
    /// SQLite, or no database) and must behave exactly as before.
    #[test]
    fn readiness_ignores_databases_when_no_proxy_is_configured() {
        let health = crate::db_health::DbProxyHealth::from_config(&Config::default()).unwrap();
        assert!(Router::db_not_ready(Some(&health), true).is_none());
        assert!(Router::db_not_ready(None, true).is_none());
    }

    /// The reported hole: the proxy never reached its upstream, yet the
    /// server reported ready and served 500s.
    #[test]
    fn readiness_fails_while_a_proxy_has_never_reached_its_upstream() {
        let health = health_with_mysql();
        let resp = Router::db_not_ready(Some(&health), true).expect("must report not ready");
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);

        health.mysql().unwrap().record_up();
        assert!(
            Router::db_not_ready(Some(&health), true).is_none(),
            "one upstream handshake must clear the readiness gate"
        );
    }

    /// The 503 body must be parseable JSON that names the proxy — an operator
    /// reading `kubectl describe` should not have to open the logs to learn
    /// which upstream is unreachable.
    #[tokio::test]
    async fn readiness_body_names_the_pending_proxy() {
        let health = health_with_mysql();
        let resp = Router::db_not_ready(Some(&health), true).expect("not ready");
        let bytes = http_body_util::BodyExt::collect(resp.into_body())
            .await
            .expect("collect body")
            .to_bytes();
        let body = String::from_utf8(bytes.to_vec()).expect("utf-8 body");
        let parsed: serde_json::Value = serde_json::from_str(&body).expect("probe body is JSON");
        assert_eq!(parsed["status"], "not_ready");
        let reason = parsed["reason"].as_str().expect("reason string");
        assert!(reason.contains("mysql"), "reason names the proxy kind: {reason}");
        assert!(reason.contains("127.0.0.1:3307"), "reason names the upstream: {reason}");
    }

    /// A client outside `[server.diagnostics] allow` gets the same 503 but
    /// not the internal `host:port` topology.
    #[tokio::test]
    async fn readiness_body_hides_the_upstream_without_detail() {
        let health = health_with_mysql();
        let resp = Router::db_not_ready(Some(&health), false).expect("not ready");
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let bytes = http_body_util::BodyExt::collect(resp.into_body())
            .await
            .expect("collect body")
            .to_bytes();
        let body = String::from_utf8(bytes.to_vec()).expect("utf-8 body");
        let parsed: serde_json::Value = serde_json::from_str(&body).expect("probe body is JSON");
        let reason = parsed["reason"].as_str().expect("reason string");
        assert!(reason.contains("mysql"), "{reason}");
        assert!(!reason.contains("3307") && !reason.contains("3306"), "{reason}");
    }

    /// A post-startup outage must NOT flap readiness. If this test starts
    /// failing, someone changed the gate to read live upstream state — read
    /// the `crate::db_health` module docs before calling that a fix.
    #[test]
    fn readiness_does_not_flap_on_a_post_startup_outage() {
        let health = health_with_mysql();
        let mysql = health.mysql().unwrap();
        mysql.record_up();
        mysql.record_down(&"connection refused");
        assert!(!mysql.is_up(), "the live gauge must reflect the outage");
        assert!(
            Router::db_not_ready(Some(&health), true).is_none(),
            "a database outage must not evict the pod from rotation"
        );
    }

    /// The whole probe path, including ordering against the PHP and
    /// worker-pool gates. Stub builds only: marking the PHP runtime ready is
    /// a flag flip there, rather than a real SAPI boot.
    #[cfg(not(php_linked))]
    #[test]
    fn ready_endpoint_reports_503_until_the_proxy_reaches_its_upstream() {
        let dir = tempfile::tempdir().unwrap();
        ephpm_php::PhpRuntime::init_with_ini_file(None).expect("stub init");

        let health = health_with_mysql();
        let router = test_router(dir.path()).with_db_health(Arc::clone(&health));
        assert_eq!(
            router.readiness_check(true).status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "/_ephpm/ready must be 503 while the proxy has never reached its upstream"
        );

        health.mysql().unwrap().record_up();
        assert_eq!(router.readiness_check(true).status(), StatusCode::OK);
    }

    // ── Primary probe: active-passive LB routing (/_ephpm/primary) ────────

    /// Drive a GET `/_ephpm/primary` through the full router and return the
    /// (status, JSON body) pair. Served before every security gate and before
    /// PHP, so no runtime init is needed.
    async fn fetch_primary(router: &Router) -> (StatusCode, serde_json::Value) {
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();
        let req = Request::builder()
            .method("GET")
            .uri("/_ephpm/primary")
            .body(Empty::<Bytes>::new())
            .unwrap();
        let resp = router.handle(req, addr, false).await.unwrap();
        let status = resp.status();
        assert_eq!(
            resp.headers().get("content-type").and_then(|v| v.to_str().ok()),
            Some("application/json"),
        );
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&body).unwrap())
    }

    /// Non-clustered / standalone: the default `primary_view` is a constant
    /// `true`, so a node with no election is trivially writable and the probe
    /// returns 200 — safe to health-check in any topology, never a 404.
    #[tokio::test]
    async fn primary_endpoint_is_200_when_not_clustered() {
        let dir = tempfile::tempdir().unwrap();
        let router = test_router(dir.path());
        let (status, body) = fetch_primary(&router).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["primary"], true);
    }

    /// This node is the elected clustered-SQLite primary: the shared view is
    /// `true`, so the probe returns 200 and the LB routes writes here.
    #[tokio::test]
    async fn primary_endpoint_is_200_when_primary() {
        let dir = tempfile::tempdir().unwrap();
        let router = test_router(dir.path()).with_primary_view(Arc::new(AtomicBool::new(true)));
        let (status, body) = fetch_primary(&router).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["primary"], true);
    }

    /// This node is a clustered-SQLite replica: the shared view is `false`, so
    /// the probe returns 503 and the LB steers writes away (a write here would
    /// silently diverge and be lost).
    #[tokio::test]
    async fn primary_endpoint_is_503_when_replica() {
        let dir = tempfile::tempdir().unwrap();
        let router = test_router(dir.path()).with_primary_view(Arc::new(AtomicBool::new(false)));
        let (status, body) = fetch_primary(&router).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["primary"], false);
    }

    /// A failover flips the shared view live: the same router reports 503 as a
    /// replica, then 200 the instant the election promotes it — no rebuild, no
    /// restart (mirrors what `start_clustered_turso_cdc`'s role-change watcher
    /// does to this exact `AtomicBool`).
    #[tokio::test]
    async fn primary_endpoint_tracks_a_live_role_change() {
        let dir = tempfile::tempdir().unwrap();
        let view = Arc::new(AtomicBool::new(false));
        let router = test_router(dir.path()).with_primary_view(Arc::clone(&view));

        assert_eq!(fetch_primary(&router).await.0, StatusCode::SERVICE_UNAVAILABLE);

        // Election promotes this node to primary.
        view.store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(fetch_primary(&router).await.0, StatusCode::OK);
    }

    #[test]
    fn json_escape_neutralizes_quotes_and_controls() {
        assert_eq!(json_escape("a\"b"), "a\\\"b");
        assert_eq!(json_escape("a\nb"), "a\\nb");
        assert_eq!(json_escape("a\\b"), "a\\\\b");
        assert_eq!(json_escape("plain"), "plain");
    }
}
