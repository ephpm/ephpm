+++
title = "Configuration"
weight = 2
+++

Every key in `ephpm.toml`, with type, default, and a short description. The source of truth is [`crates/ephpm-config/src/lib.rs`](https://github.com/ephpm/ephpm/blob/main/crates/ephpm-config/src/lib.rs) — if a field has been added there but not here, that's a doc bug.

All sections and keys are optional. Missing sections use defaults; `Config::default_config()` produces a fully working configuration.

## Unknown keys are a startup error

**Every section rejects keys it does not recognize**, failing startup with an error that names the offending key. This covers `[server]` and all its subsections, `[php]`, `[db]` and all its subsections, `[kv]`, `[cluster]`, `[opcache]`, and `[[middleware]]` / `[[server.proxy]]` blocks.

That now includes the **contents** of a `[[middleware]]` mount's `config` table for the twelve built-in modules, which each declare the keys they read: `config = { per_ip_rp = 50 }` on a `ratelimit` mount fails startup with a "did you mean `per_ip_rps`?" instead of silently running the default limit. See [Native middleware → Unknown `config` keys](/guides/native-middleware/#unknown-config-keys) for what stays unchecked (free-form maps, and third-party modules that have not declared a key set).

A key this binary does not declare is far more likely to be a typo — or a knob from a newer version — than something safe to ignore, and ignoring it silently turns an explicit instruction into a no-op that every health check reports green. The case that prompted this: `per_site = true` on a binary predating the knob parsed fine, was dropped on the floor, and brought the node up in whole-database clustered mode with every tenant sharing one database.

The forward-compatibility cost is intended. A config naming a knob your binary does not implement now fails loudly instead of quietly running something else. **If you are upgrading and startup fails naming a key, that key was already doing nothing** — remove it, or upgrade to a build that implements it.

Four things stay lenient on purpose:

- **Unknown *top-level* keys** (outside any section). `EPHPM_`-prefixed environment variables are merged as top-level keys and not all of them are configuration — ePHPm's own Windows service wrapper sets `EPHPM_SERVICE_LOG_FILE`, and the e2e harness sets `EPHPM_URL` / `EPHPM_BINARY`. Rejecting these would stop the server starting as a Windows service. **The cost:** an override variable with a single underscore where the section ends — `EPHPM_SERVER_LISTEN` instead of `EPHPM_SERVER__LISTEN`, `EPHPM_PHP_MODE` instead of `EPHPM_PHP__MODE` — becomes an unknown top-level key and is ignored. It is not silent: `ephpm serve` / `ephpm dev` log a `WARN` at startup for each `EPHPM_*` variable that maps to no key, with the double-underscore spelling it most likely meant. ePHPm's own non-config variables, the test-harness ones, and any variable a `[[middleware]]` config references as `env:NAME` are not reported. See [Environment variables → Single underscores do not nest](/reference/environment-variables/#single-underscores-do-not-nest-startup-warns).
- **`[db.sqlite.sqld]`**, which exists only so pre-v0.7.0 configs keep parsing (see below).
- **The `config` payload of a third-party (`dlopen`ed) middleware module**, unless that module declares its key set. The host does not know an out-of-tree module's schema until the module tells it: a module that exports the optional `ephpm_middleware_config_keys` symbol (the Rust authoring kit does this from `CONFIG_KEYS`; a C module can export it by hand) is checked by ePHPm before its `init`, and one that does not is loaded unchecked, as before. Every in-tree module declares.
- **Unknown keys in a per-site override file** (`<[server] site_overrides_dir>/<site-key>.toml`) — a different file, not part of `ephpm.toml`. It understands `document_root`, `auto_prepend_file`, the `[preview_auth]` section (the access gate) and the `[security]` section (per-site function capabilities); a key it does not implement at all is ignored with a `WARN` naming the file, the site, the keys and a "did you mean" hint, because that file is written by a separately-released provisioning daemon and strict parsing would let one of its deploys take a whole fleet off its web roots. A key ePHPm *does* implement with a value it cannot honour is **not** lenient — that site refuses to serve (503) rather than fall back to serving its container. See [Virtual Hosts → Failure modes](/guides/virtual-hosts/#failure-modes-a-broken-override-takes-the-site-out-of-service).

Knobs that were *removed* but are still honoured for upgrades — `[db.sqlite.sqld]`, `cdc_experimental`, `engine` — remain accepted and warn.

Mode-selecting string *values* are checked too: an unrecognised `[db.sqlite.replication] role`, `[kv] compression`, `[kv] eviction_policy` or `[cluster.kv] replication_mode` fails startup with an error naming the value and the accepted ones. Each of these except `eviction_policy` used to fall back to a default silently (single-node, no compression, `async`). These value checks run in `ephpm serve`; `ephpm dev` (which reads no config file, only defaults and `EPHPM_*` variables) does not run them.

## `[server]`

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `listen` | string | `"0.0.0.0:8080"` | Address to listen on. Plain HTTP, unless `[server.tls]` is configured **without** `[server.tls] listen` — then this address serves HTTPS only (see [`[server.tls]`](#servertls)). Overridden by `ephpm serve --listen`; ignored by `ephpm dev`. |
| `document_root` | path | `"."` | Document root for static files and PHP scripts. A relative path is resolved against the working directory ePHPm is started from (made absolute at startup). |
| `sites_dir` | path | (none) | Virtual host directory. Each subdirectory is named after a domain. A `Host` that matches no subdirectory falls back to `document_root` and gets no per-site identity (no per-site database, credentials or KV keyspace). A `Host` that cannot be a safe directory name (traversal, separators, non-DNS characters) is rejected with `404` whether or not `trusted_hosts` is set. Omit for single-site mode. A relative path is resolved against the working directory ePHPm is started from (made absolute at startup). See [Virtual Hosts](/guides/virtual-hosts/). |
| `sites_domain_suffix` | string | (none) | Suffix stripped from the `Host` header before resolving vhosts against `sites_dir` (e.g. `".localhost"` maps `blog.localhost` → `<sites_dir>/blog`). Used by `ephpm dev --sites`. **Must begin with a dot** — startup fails closed otherwise (a dotless suffix would let the apex host strip to the empty vhost key and resolve the whole `sites_dir` as one virtual host). |
| `host_map` | table (string → string) | `{}` | **Multi-tenant only.** Exact-host aliases: `[server.host_map]` entries of `"<hostname>" = "<site-key>"` make the site directory `<sites_dir>/<site-key>/` also answer that hostname (`"api.whatsupnails.com" = "admin"`). Consulted **first** on the normalized `Host` (port and trailing dot stripped, lowercased), before `sites_domain_suffix`; a hit is authoritative for that host, every other host takes the suffix-strip/directory-name path, so the two coexist. The resolved **site key stays canonical** — database file, `pdo_mysql` credential, KV keyspace and temp/session root all derive from the mapped key, never from the alias — while PHP still sees the real request host in `$_SERVER['HTTP_HOST']`. Aliases remain subject to `[server.request] trusted_hosts`. **Fails closed at startup**: requires `sites_dir`; an alias must be a bare, port-free DNS name of `[a-z0-9._-]` labels (matched case-insensitively; two aliases that normalize to one host are refused); a target must be a canonical site key. A target whose directory does not yet exist is a startup `WARN` (sites are discovered lazily), and that alias serves `document_root` with no tenant identity until the directory appears. Env: not settable (a table). See [Virtual Hosts → Host aliases](/guides/virtual-hosts/#host-aliases-serverhost_map). |
| `site_overrides_dir` | path | (none) | **Multi-tenant only.** Directory of operator-supplied per-site overrides, one `<site-key>.toml` per virtual host. Keys: `document_root = "public"` (that site's web root), `auto_prepend_file = ".preview-env.php"` (a PHP file that site runs before every request — per-request mode only), and a `[preview_auth]` section that turns the [preview access gate](/guides/virtual-hosts/#preview_auth-the-access-gate) on for that vhost (enforced on the static **and** PHP paths, fail-closed) — full key list in [Per-site override files](#per-site-override-files-site_overrides_dir) below. `document_root`/`auto_prepend_file` are relative to the **site container** and refused if they resolve outside it. A file that exists but cannot be honoured takes **that one site** out of service (503) rather than falling back to serving its container, which would be wider than the operator asked for. **The directory must live outside `sites_dir`** — startup fails closed otherwise. `open_basedir` is unaffected and stays the site container. Unset disables the mechanism. See [Virtual Hosts → Per-site document root](/guides/virtual-hosts/#per-site-document-root-frameworks-with-a-public-directory) and [Per-site `auto_prepend_file`](/guides/virtual-hosts/#per-site-auto_prepend_file-bootstrap-one-site-before-every-request). |
| `site_secrets_dir` | path | `/etc/ephpm/secrets` | **Multi-tenant only.** Allowlist root every per-site override `file:` indirection is confined to — both `[env]` values spelled `file:<path>` and `[preview_auth] session_secret = "file:<path>"`. Override files are tenant-influenced, so a `file:` read is confined here: the target must be **absolute**, its canonical form (after `..` and symlinks) **inside** this directory, a **regular file** of at most **64 KiB**, readable by the `run_as_user` uid. A target outside it, missing, unreadable, a directory, too large, or empty is skipped (for `[env]`) or fails the preview closed (for `session_secret`), with a `WARN` that never logs the file's contents. Must be a path no tenant can write; keep it off the Landlock-readable trees (`/usr`, `/opt`, …) — `/etc/ephpm/secrets` is. Env: `EPHPM_SERVER__SITE_SECRETS_DIR`. |
| `run_as_user` | string | (none) | **Unix only.** Numeric uid or username to drop the whole process to after binding privileged ports and opening root-owned files, before serving. See [Virtual Hosts → Dropping root](/guides/virtual-hosts/#dropping-root-run_as_user). A **single non-root uid for the whole process, not per-tenant.** Ignored (with a warning) when not started as root or on Windows. |
| `run_as_group` | string | (none) | **Unix only.** Numeric gid or group name to drop to alongside `run_as_user`. Defaults to the user's primary group (named user) or the same numeric id as the uid. Only consulted when `run_as_user` is set. |
| `require_privilege_drop` | bool | multi-tenant: `true`; else `false` | **Unix only.** Fail startup closed when the process runs as root (`euid == 0`) with no `run_as_user` to drop to — the posture where a tenant breakout runs as **host root** (multi-tenant breakout audit F3). Defaults on in multi-tenant mode (`sites_dir` set). Set `run_as_user` to satisfy it, or set this to `false` to acknowledge running as root with no drop (only safe behind an external sandbox). A root process with no drop always logs a WARN regardless; this flag only decides whether it is fatal. Ignored on non-Unix and downgraded to a warning under `ephpm dev`. Env: `EPHPM_SERVER__REQUIRE_PRIVILEGE_DROP`. See [Multi-tenant hardening → What ePHPm self-enforces](/guides/multi-tenant-hardening/#what-ephpm-self-enforces). |
| `self_sandbox` | string (`auto`\|`enforce`\|`off`) | `auto` | **Linux only.** Self-applied **Landlock** filesystem sandbox on the PHP execution engine (F3). **Secure by default:** `auto` arms it in multi-tenant mode and **fails startup closed** if the kernel does not enforce Landlock (≥ 5.13) — the same posture as `require_privilege_drop`; there is no "warn and serve unsandboxed" tier. `enforce` requires it regardless of tenancy (same fail-closed behaviour, and a PHP thread that cannot arm it refuses to serve) — use it to sandbox a single-tenant node. `off` disables it (the explicit escape hatch; logs a loud WARN in multi-tenant mode). Restricts every PHP-executing thread to the site trees, the per-vhost state root, the embedded-DB dir, and the read-only system dirs a program needs — `/etc/ephpm`, `/etc/ssl/private`, `/etc/shadow`, `/root`, `/proc/self/environ` (the service env, incl. `AWS_*`; unreachable because this sandbox grants neither the `/proc/self` directory nor `/proc/self/task`, **and** because the environment scrub of finding F1 clears it) and other host paths become unreachable, enforced by the kernel even against root. **The read+execute grant does cover `/usr`, `/usr/local`, and `/opt`** (loader + shared libraries), so a secret placed under those trees — e.g. `/opt/ephpm/ephpm.toml`, `/usr/local/etc/ephpm.toml` — **is** readable by every tenant's PHP; keep config and secrets under `/etc/ephpm` (not granted). In whole-DB mode the **parent directory of `[db.sqlite] path`** is also granted read-write (for Turso's deferred `-wal` open), so do not set `[db.sqlite] path` inside a secret-bearing dir like `/etc/ephpm`. A typo fails startup (fail-closed). Ignored on non-Linux and under `ephpm dev`. Env: `EPHPM_SERVER__SELF_SANDBOX`. See [Multi-tenant hardening → What ePHPm self-enforces](/guides/multi-tenant-hardening/#what-ephpm-self-enforces). |
| `index_files` | array of strings | `["index.php", "index.html"]` | Index file names to try when a directory is requested. |
| `fallback` | array of strings | `["$uri", "$uri/", "/index.php?$query_string"]` | URL fallback chain. Variables: `$uri`, `$query_string`. Last entry is the fallback (prefix `=` for status code, e.g. `=404`). |
| `[[rewrite]]` | array of tables | `[]` | Ordered **regex rewrite rules** evaluated *before* `fallback`, for hosting legacy `.htaccess` apps with multiple top-level scripts. Each rule is `{ regex, to }`; a capture (`${1}`..`${9}`) substitutes into `to`, and a `?` in `to` sets the new `QUERY_STRING` (reaching PHP as `$_GET`, slashes preserved). First-match-wins, internal (never a 3xx), script re-resolved from the new path. Under `[server]` the rules apply in single-site mode; multi-tenant vhosts put them in their [override file](#per-site-override-files-site_overrides_dir). In `ephpm.toml` the TOML spelling is `[[server.rewrite]]`. See [Rewrite rules](#rewrite-rules-rewrite) below. Env: not settable (array of tables). |
| `preview` | bool | `false` | Preview-host preset for **not-production** PR-preview instances. Adds `X-Ephpm-Preview: 1` to every response, and every `[server.limits]` knob you did not set explicitly resolves to a preview default instead of "off": `max_connections = 256`, `per_ip_max_connections = 32`, `per_ip_rate = 10.0`, `per_ip_burst = 50`, `per_site_rate = 5.0`, `per_site_burst = 20`. The preset also supplies one `[php]` knob: [`overload = "shed"`](#php), so a saturated preview instance answers `503` + `Retry-After` instead of absorbing requests until the client times out. Explicit values always win — including explicit `0`, which disables that limit even under preview, and an explicit `overload = "wait"`. Startup logs exactly which values the preset supplied. **Behind a load balancer** the preset's `per_ip_max_connections = 32` counts the balancer, not each client, and so caps the whole node — see [Behind a load balancer](#behind-a-load-balancer-or-reverse-proxy). Env override: `EPHPM_SERVER__PREVIEW=true`. |
| `io_threads` | usize | `0` (tokio default) | Number of async I/O threads (tokio worker threads: accept, HTTP parsing, middleware, static files). Does **not** size PHP execution — that is [`[php] concurrency`](#php) on its own dedicated pool — and leaves tokio's blocking pool alone. `0` keeps tokio's choice: `TOKIO_WORKER_THREADS` when set, else the host's available parallelism (logical CPUs). A non-zero value wins over `TOKIO_WORKER_THREADS`. Startup logs the effective value and its source at INFO (`tokio async I/O threads`). Env override: `EPHPM_SERVER__IO_THREADS=8`. |

### Per-site override files (`site_overrides_dir`)

Not part of `ephpm.toml`: one `<site_overrides_dir>/<site-key>.toml` per virtual host, written by the operator or a provisioning daemon and never by the tenant. Multi-tenant mode only. `<site-key>` is the canonical site key (the vhost directory name under `sites_dir`); a file whose name matches no site is never read. Unknown keys — at the top level or inside a `[section]` such as `[preview_auth]` or `[limits]` — are ignored with a `WARN`; a key ePHPm implements with a value it cannot honour takes that one site out of service (`503`). See [Virtual Hosts](/guides/virtual-hosts/#per-site-document-root-frameworks-with-a-public-directory) for the narrative.

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `document_root` | path | (the site container) | The site's web root, relative to the site container. Must resolve to a directory inside it. |
| `auto_prepend_file` | path | (none) | A PHP file run before every request to this site, relative to the container. Must resolve to a regular file inside it. Per-request mode only; worker mode warns that it is inert. |
| `[env]` | section | (absent = none) | Per-site environment injected into **this** vhost's `$_SERVER` only (the [per-site environment model](/guides/virtual-hosts/#env-per-site-environment-the-container-model)). Each value is a string, either a literal or a `file:<absolute-path>` reference resolved to the file's trimmed contents. Keys below. A non-string value, an empty name, or a name ePHPm injects itself (`DB_*`, `WS_*`, `EPHPM_*`, `HTTP_*`, `PHP_AUTH_*`, `DATABASE_URL`, core CGI vars) takes the site out of service (503). |
| `[preview_auth]` | section | (absent = no gate) | Turns the [preview access gate](/guides/virtual-hosts/#preview_auth-the-access-gate) on for this vhost. ePHPm builds a per-site [`preview-gate`](/guides/native-middleware/#preview-gate) instance from it and runs it on the static, PHP and WebSocket paths, fail-closed. Keys below. |
| `[security] capabilities` | array of strings | `[]` | **Experimental.** Grant this one vhost PHP functions the [multi-tenant hardening preset](/guides/multi-tenant-hardening/#per-site-capabilities-grant-one-tenant-a-hardened-function-experimental) otherwise disables process-wide, gated per request so no other tenant is weakened. Allowlist: `mail`, `fsockopen`, `pfsockopen` (shell-exec and all other hardened functions are never grantable). An **unknown name fails startup**. No grant anywhere = byte-identical `disable_functions`. Grants are read at startup (restart to change). |
| `[[rewrite]]` | array of tables | `[]` | This vhost's [rewrite rules](#rewrite-rules-rewrite) — the per-site equivalent of `[server] rewrite`, spelled `[[rewrite]]` at the top of the override file. A site that declares any uses its own set in place of the server-level one. A bad regex or an escaping `to` takes **this one site** out of service (503), like any other understood-but-unhonourable key. |
| `[limits]` | section | (absent = global defaults) | This vhost's **resource envelope** — the admin's per-site dial for "which tenants get CPU" ([multi-tenant fairness](/guides/multi-tenant-hardening/#per-tenant-concurrency-fairness-f-dos-1)). Keys below. Unknown keys inside it are tolerated (forward-compat with the planned F-DoS-2 quotas `max_db_bytes` / `max_memory`) and reported with a `limits.` prefix. |

**`[env]` keys.** Each key is an environment-variable name and each value a string. A value may be a **literal**, or a **`file:<absolute-path>`** reference resolved to the file's trimmed contents (keep a secret out of this tenant-influenced file). A `file:` target is **confined** to [`[server] site_secrets_dir`](#server) (default `/etc/ephpm/secrets`): absolute path, canonical target inside the secrets directory (so `..` and symlink escapes are refused), a regular file of at most 64 KiB, readable by the `run_as_user` uid. A target that is out of bounds, missing, unreadable, a directory, too large, non-UTF-8, or empty after trimming is **skipped** with a `WARN` naming the variable and the path (never the contents) — the app's own check for the variable then fires, rather than the site or a cron run being taken down. A bare `file:` with no path fails the site closed. The same resolved set reaches an [`ephpm php --site`](/reference/cli/php/) cron run, injected after the [environment scrub](/guides/multi-tenant-hardening/#environment-scrubbing-finding-f1).

**`[limits]` keys.** Per-request, multi-tenant mode only — the per-site admission gate that enforces them exists only there. Each omitted key falls through to the matching global `[php]` default; out-of-range values are clamped (`reserved_concurrency <= max_concurrency <= `[`concurrency`](#php)).

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `max_concurrency` | usize | (global [`per_site_max_concurrency`](#php)) | This vhost's PHP concurrency **ceiling** — the most in-flight pool requests it may hold at once under contention. Raise it for a VIP, tighten it for a cheap/untrusted tenant. Work-conserving: it may borrow idle capacity above this when the box is otherwise quiet. Keep `>= 2` where loopback subrequests are used (#461). |
| `reserved_concurrency` | usize | (global [`per_site_reserved`](#php)) | This vhost's PHP concurrency **reservation** — idle execution slots other tenants may not *borrow*, held available for this site. Does not guarantee a thread when the sum of all ceilings exceeds the pool (see the honest scope note on the global [`per_site_reserved`](#php)). Clamped to `max_concurrency`. |

**`[security]` keys.** `capabilities` is the only key. A granted function is moved from the process-global `disable_functions` and gated: only a request to this site may call it; every other tenant gets the same "disabled for security reasons" error as before. This is cooperative-tenant isolation at the ePHPm layer, **not** a kernel boundary. Granting `pfsockopen` to more than one site reintroduces a cross-tenant persistent-socket leak (ePHPm warns). See the [capabilities section of the hardening guide](/guides/multi-tenant-hardening/#per-site-capabilities-grant-one-tenant-a-hardened-function-experimental).

**`[preview_auth]` keys.** `session_secret` and `login_url` are required. Every other key is optional and, when omitted, takes the `preview-gate` builtin's default. A declared section that cannot be honoured — a missing required key, a secret shorter than 32 bytes, an unset `env:` variable, an unreadable `file:`, a malformed `repo` — takes the site out of service (`503`); it never serves the preview ungated.

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `session_secret` | string | **required** | HS256 secret shared with the `github-auth` issuer. Accepts a literal, `env:NAME` (read that environment variable), or `file:/abs/path` (read the file); the value is trimmed and must be **at least 32 bytes**. Prefer `env:`/`file:` — this file is usually derived from tenant-influenced input. A `file:` target is **confined** to [`[server] site_secrets_dir`](#server) under the same rules as an `[env]` `file:` (absolute, inside the secrets directory, a regular file ≤ 64 KiB); an out-of-bounds, unreadable, or empty target fails the preview **closed** (503), never ungated. Passed to the gate as its `secret` key. |
| `login_url` | string | **required** | Where an unauthenticated browser is redirected — the issuer's login endpoint, normally `/_ephpm/auth/github/login` (reachable, see [the reserved namespace](#the-_ephpm-namespace-is-reserved)). |
| `repo` | string | (none) | The preview's repository as `owner/name`. Validated here and handed to the OAuth issuer for per-preview authorization; it is **not** given to the gate's verifier. |
| `cookie` | string | `"ephpm_session"` | Session cookie name. Must match the issuer's `cookie_name`. |
| `issuer` | string | (none) | Required `iss` claim. |
| `audience` | string | (none) | Required `aud` claim. |
| `require_https` | bool | `true` | Refuse a credential presented over cleartext (loopback exempt). |
| `require_site` | bool | `true` | Require the token's `site` claim to equal this vhost's site key, so a session for one preview never opens another. |
| `share_param` | string | `"ephpm_share"` | Query parameter carrying a shareable-URL capability token. |
| `share_epoch` | integer | `0` | Static revoke-all floor: a share token issued (`iat`) before this Unix time is refused. |
| `share_revocation` | bool | `true` | Consult the per-site KV deny-list and epoch for share tokens. |
| `return_to_param` | string | (none) | Query parameter on `login_url` carrying the validated same-origin return path. |
| `site_param` | string | (none) | Query parameter on `login_url` carrying this vhost's site key. |
| `exempt_paths` | array of strings | `[]` | Absolute request paths that bypass the gate. Not needed for the default `/_ephpm/auth/…` endpoints, which the gate never sees. |

The OAuth *issuer* that mints the session (`github-auth`, which holds the GitHub OAuth App's client secret) is **not** configured here. It is an out-of-tree module mounted globally under `[[middleware]]` — see the [GitHub auth middleware guide](/guides/github-auth-middleware/).

### Rewrite rules (`[[rewrite]]`)

An ordered list of **regex rewrite rules**, evaluated at routing time **before** the `fallback` chain. This is how you host a legacy `.htaccess` PHP app — one with many top-level scripts and "pretty" URLs — rather than only a single-front-controller framework. Each rule has two keys, both required:

| Key | Type | Description |
|-----|------|-------------|
| `regex` | string | A regular expression matched against the request's percent-decoded path. Not implicitly anchored — write `^…$` as in `.htaccess`. |
| `to` | string | The rewrite target: a root-relative path, optionally followed by `?` and a query template. Capture groups from `regex` substitute in as `${1}`..`${9}`. |

**Where they live.** Under `[server]` (spelled `[[server.rewrite]]` in `ephpm.toml`) for single-site mode; in a vhost's [override file](#per-site-override-files-site_overrides_dir) (spelled `[[rewrite]]` there) for multi-tenant mode. A vhost that declares its own rules uses them in place of the server-level set.

**Semantics:**

- **Order, first-match-wins** (Apache `[L]`). Evaluated once, before `fallback`. No match → routing is byte-identical to a build without the feature.
- **Internal rewrite, never a 3xx.** The client-visible URL does not change.
- **Capture substitution.** `${1}`..`${9}` in `to` are replaced by the regex's capture groups (the unbraced `$1` and named `$name` forms also work; prefer the **braced** `${N}` so a literal digit immediately after a group is unambiguous — `${1}0` is group 1 then `0`, whereas `$10` is group 10). At least nine groups are supported.
- **Query output.** If `to` contains `?`, everything after the first `?` becomes the new `QUERY_STRING`, **replacing** the original (Apache's default; not `[QSA]`). It reaches PHP as `$_SERVER['QUERY_STRING']` and is parsed into `$_GET` by PHP's own request startup — **with slashes preserved, not re-encoded**. So `GET /l/AAA/BBB/CCC` with `to = "/l.php?i=${1}"` gives `l.php` both `QUERY_STRING == "i=AAA/BBB/CCC"` and `$_GET['i'] == "AAA/BBB/CCC"`.
- **The script is re-resolved from the new path**, so `SCRIPT_NAME`, `SCRIPT_FILENAME` and `PATH_INFO` reflect the rewritten target. This is deliberately **different from the native-middleware `rewrite` verdict**, where a `REQUEST_URI` change does *not* re-resolve the script in per-request mode (see the `[[middleware]]` verdict table below). A `[[rewrite]]` runs at routing time, before script resolution; a middleware `rewrite` runs after.
- **Method and body are preserved** — a rewritten `POST /subscribe/x` still delivers its body to `subscribe.php`.

> **This is why `[[rewrite]]` exists and a path-regex proxy middleware does not suffice.** Traefik's `ReplacePathRegex` (and ePHPm's own native-middleware rewrite) operate on the path only; they percent-encode a `?` in the replacement, producing `REQUEST_URI=/l.php%3Fi=…` with an *empty* `QUERY_STRING`. The query has to be produced by whatever does the rewrite — which is what this feature does.

**Containment and limits (fail-closed):**

- The literal path of `to` (before `?`) must be root-relative and must not escape the document root. A `to` whose static path contains `..`, a backslash or a NUL is a **hard startup error** (`[server] rewrite`) or takes the one site out of service (override file). A bad `regex` is rejected the same way, **naming the offending rule**.
- Captures are normally substituted into the **query**. If a capture lands in the **path** and the expanded path would escape the document root (a `..` segment), the request is refused `403` — the matched rule still wins (`[L]`), so no later rule is tried.
- At most **64 rules** per list. The regex engine is linear-time with no backtracking, so a pattern cannot be a ReDoS vector; the rule cap and a per-pattern compiled-size limit bound the remaining cost.

Keep the generic `/word → word.php` rule out of `[[rewrite]]`: add `"$uri.php"` to the `fallback` chain instead, which inherits fallback's "only if the file exists, else fall through" behaviour (exactly Apache's `!-f` condition). See the [Sendy worked example](/guides/virtual-hosts/#hosting-a-legacy-htaccess-app-sendy) for the full rule set.

### `[server]` — WebSocket entrypoint

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `websocket_files` | array of strings | `["websocket.php"]` | Entrypoint script names tried, in order, when a WebSocket upgrade request arrives — the `index_files` of the WebSocket path. Resolved against the **vhost's** document root, so each virtual host has its own handler or none. The first name that exists wins and receives every event for connections upgraded on that vhost (`connect`, `message`, `disconnect`, distinguished by `$_SERVER['WS_EVENT']`). If **no** name exists in that document root, the upgrade request is answered `404` — it never falls through to static files, `index.php`, or the `[server] fallback` chain. Only consulted when `[server.websocket] enabled = true`. Env override: `EPHPM_SERVER__WEBSOCKET_FILES`. |

### `[server.request]`

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `max_body_size` | u64 (bytes) | `10_485_760` (10 MiB) | Max request body. `0` = unlimited. Exceeding sends 413. |
| `max_header_size` | usize (bytes) | `8192` | Max total request header size. |
| `trusted_hosts` | array of strings | `[]` | Allowed `Host` header values. Empty = allow all. Mismatched hosts get 421. Case-insensitive. A bare entry (`"example.com"`) matches that host on any port; an entry with a port (`"example.com:8080"`) matches only that exact `host:port`. A trailing dot is not stripped, so `example.com.` is refused by `"example.com"`. `/_ephpm/health`, `/_ephpm/ready`, `/_ephpm/primary`, `/_ephpm/requests` (when the request timeline is enabled), and the metrics path are exempt (probes/scrapes address pods by IP). |
| `middleware_body_limit` | u64 (bytes) | `0` (disabled) | Max request-body bytes buffered and exposed to **request-phase** native middleware via the `request_body` ABI accessor. `0` (default) disables buffering — the chain runs before the body is read, so a `RESPOND` never pays for the transfer. When `> 0` **and** a `[[middleware]]` chain is mounted, the body is buffered up front so middleware can inspect up to this many bytes (a longer body is truncated *for the middleware view only*; the full body, subject to `max_body_size`, still reaches PHP). Enables webhook/HMAC verification, CSRF-with-body, and payload validation. Buffering bypasses worker-mode request streaming for such requests. |

### `[server.timeouts]` (all in seconds)

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `header_read` | u64 | `30` | Time to receive complete request headers after connect. |
| `idle` | u64 | `60` | Idle connection timeout: a connection with no read or write activity for this long is shut down gracefully. `0` disables it. |
| `request` | u64 | `300` | Total request timeout including PHP execution, measured from when the request arrives. A request still waiting on PHP at the deadline gets a 504, and the PHP thread running it (if it had started) is abandoned and replaced; see `ephpm_http_timeouts_total` in [Metrics](/reference/metrics/#http). `0` disables the per-request deadline (the router skips arming a tokio timer per request); a stuck request then relies on the idle/header-read timeouts instead of a hard cutoff. |
| `shutdown` | u64 | `30` | Grace period for the whole shutdown drain (SIGTERM/Ctrl+C). Listeners stop accepting, every open HTTP connection finishes the request it is serving and then closes (keep-alive connections do not wait for another request), and the PHP pool threads drain — all inside this one budget, not one budget per phase. In per-site clustered mode the node then announces its leave in gossip, so peers move its sites to their next owners within about a second, and keeps its cluster channel open 5–30 s so new owners can pull site data from it ([Clustering → Give pods time](/guides/clustering-setup/#give-pods-time-to-close-their-databases)). Then cluster replication and forwarding stop (no more writes arrive) and every open embedded database gets a final `wal_checkpoint(TRUNCATE)`, which runs to completion outside this budget (progress is logged at INFO after 3 s; only a reader that never finishes stops it, after 10 minutes, with a WARN naming the site), so a clean exit leaves no `-wal` to recover. Finally the async runtime gets at most 15 s to stop, then the process exits. |

### `[server.response]`

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `compression` | bool | `true` | Enable compression for text responses — brotli when the client accepts it, gzip fallback. |
| `compression_level` | u32 | `1` | Compression level (1=fastest, 9=best). It is the gzip level, and the same number (capped at 9) is used as the brotli quality when brotli is negotiated — it is not rescaled onto brotli's 0–11 range. |
| `compression_min_size` | usize (bytes) | `1024` | Minimum response size before compression applies. |
| `compression_streaming` | string | `"off"` | Streamed worker-response (`send_response_stream`) compression: `"off"` (identity, byte-for-byte the previous behavior), `"sse"` (brotli with a per-event flush and a stream-lifetime window for `text/event-stream` responses), `"all"` (every streamed response). Needs `compression = true` and a client `Accept-Encoding: br`; unknown values warn at startup and act as `"off"`. Buffered responses are unaffected. |
| `headers` | array of `[string, string]` | `[]` | Custom headers set on responses. A configured header **replaces** a same-named header the application set, and is **not** applied to `/_ephpm/*`, the metrics path, early gate errors (400/403/404/421), the per-IP 429 or the request-timeout 504. See [HTTP Endpoints → `[server.response] headers`](/reference/http-endpoints/#serverresponse-headers). |

### `[server.static]`

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `cache_control` | string | `""` | Cache-Control header value for static files. Empty = no header. |
| `hidden_files` | string | `"deny"` | How to handle dot-files: `"deny"` (403), `"ignore"` (404), `"allow"`. |
| `deploy_manifests` | string | `"deny"` | How to handle a path with a segment named `ephpm.yaml`, `ephpm.yml` or `ephpm.json` — an application deploy manifest, which is deployment metadata, never web content. `"deny"` (403), `"ignore"` (404), `"allow"`. Unknown values warn at startup and act as `"deny"`. Independent of `hidden_files`: `hidden_files = "allow"` does **not** re-open manifests. |
| `etag` | bool | `true` | Emit weak `ETag` headers on static files and answer a matching `If-None-Match` (GET/HEAD only, weak comparison per RFC 9110) with `304 Not Modified`. Files up to 1 MiB read from disk get a content-hash tag; larger (streamed) files and `[server.file_cache]` hits get an mtime+size tag. `false` turns both off on every static path. Does not affect `[server.php_etag_cache]`. |

### `[server.php_etag_cache]`

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `enabled` | bool | `false` | Cache PHP-emitted ETags in the KV store; answer a GET/HEAD whose `If-None-Match` matches the stored tag (weak comparison) with 304 without running PHP. Only a `200` with an `ETag`, no `Set-Cookie` and no `Cache-Control: no-store`/`private` is stored; any other non-304 response to the same URL removes the stored tag. Applies to worker-mode front-controller routes too. Independent of `[server.static] etag`. **Inactive** (no lookup, no store) while any `[[middleware]]` chain is mounted, and for a site with a `[preview_auth]` gate: the 304 would otherwise be answered before the gate runs. |
| `ttl_secs` | i64 | `300` | TTL for cached entries. `<=0` means cache indefinitely. |
| `key_prefix` | string | `"etag:"` | KV key prefix for cached entries. Full key is `{prefix}{site}:{method}:{path}?{query}`, where `{site}` is the request's canonical site key (empty for a host matching no vhost — i.e. always empty on a single-site node). |

### `[server.security]`

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `trusted_proxies` | array of strings | `[]` | CIDR ranges trusted for `X-Forwarded-For`/`X-Forwarded-Proto`. From a trusted peer, the client address (`REMOTE_ADDR`, the access log's `client_ip`, `per_ip_rate`) is the rightmost `X-Forwarded-For` entry that is not itself a trusted proxy, and `HTTPS` follows `X-Forwarded-Proto`. See [Behind a load balancer](#behind-a-load-balancer-or-reverse-proxy) for what is *not* honoured. |
| `blocked_paths` | array of strings | `[]` | Glob patterns blocked with 403. Patterns are matched against the `/`-separated URI path; a request path containing a literal `\` is refused with 400 before matching, so a `/`-written glob cannot be walked around with a backslash on Windows. |
| `allowed_php_paths` | array of strings | `[]` | When non-empty, only matching PHP paths execute. Others get 403. |
| `open_basedir` | bool | `true` if a `[server.security]` section is present **or** `server.sites_dir` is set, else `false` | Restrict PHP filesystem access to the **site container** (the vhost directory under `sites_dir`) plus that site's own private temp/session state root (never the shared system temp — see [Virtual Hosts → Filesystem Isolation](/guides/virtual-hosts/#filesystem-isolation-temp--sessions)). Note *container*, not document root: with `site_overrides_dir` a site's web root may be a subdirectory, and the sandbox deliberately stays the whole container so PHP can `require` from above the web root. **Multi-tenant only — see below.** |
| `disable_shell_exec` | bool | `true` if a `[server.security]` section is present **or** `server.sites_dir` is set, else `false` | Disable `exec`, `shell_exec`, `system`, `passthru`, `proc_open`, `popen`, `pcntl_exec`. **Multi-tenant only — see below.** |
| `multi_tenant_hardening` | bool | `true` if a `[server.security]` section is present **or** `server.sites_dir` is set, else `false` | Apply the [multi-tenant confidentiality/integrity denylist preset](/guides/virtual-hosts/#multi-tenant-hardening-preset) on top of `disable_shell_exec`: `pcntl_*`, `posix_kill`/`posix_set*id`, `pfsockopen`/`fsockopen`, SysV `shm_*`/`sem_*`/`msg_*`, `opcache_reset`/`opcache_compile_file`, `dl`, `mail`, plus `mysqli.allow_persistent=0` and (when `[opcache] cluster_invalidation` is off) `opcache.restrict_api`. Composed as a **union** with any operator `disable_functions`. **Cost: persistent DB/socket connections stop working.** (`fsockopen` alone can be lifted by `network_egress_externally_managed` — see below.) **Multi-tenant only — see below.** |
| `network_egress_externally_managed` | bool | `false` | Assert that network egress is enforced **below PHP** (nftables, eBPF, systemd `IPAddressDeny`, cloud security group). When `true` and the hardening preset is active, ePHPm stops adding the **reachability-only** `fsockopen` to `disable_functions` — blocking it while `stream_socket_client`/`curl` stay open is redundant and bypassable once the kernel decides reachability. Does **not** lift `pfsockopen` or `mysqli`/`pgsql` persistence (those close a cross-tenant *persistence* leak in the shared ZTS worker pool, not a reachability one), nor any process-control/IPC/`dl`/`mail`/OPcache block. **Defaults to `false`** (safe): never inferred from multi-tenant mode, since ePHPm cannot verify the external control exists. Setting it where the preset is inactive logs a warning. **Multi-tenant only.** |

> **These knobs are enforced only in multi-tenant mode.** They take effect only
> when `[server] sites_dir` is set. In single-site mode the values resolve
> normally but nothing acts on them: `open_basedir` is gated on
> `sites_dir.is_some()` before the per-request ini hook applies it, and
> `disable_shell_exec` and `multi_tenant_hardening` are gated the same way
> before anything is written into the generated `php.ini`. Setting any of the
> three to `true` on a single-site deployment gives you **no sandboxing** —
> ePHPm logs a startup warning for each flag that resolves to `true` while
> inert, but it does not refuse to start. To harden a single-site install,
> use `[php] ini_overrides` to set `open_basedir` / `disable_functions`
> directly.

**Note:** an explicitly set value always wins. When unset, these three resolve to `true` if either the `[server.security]` section is present (matching earlier releases) or `server.sites_dir` is set — so multi-tenant deployments get filesystem isolation, shell-exec hardening, and the full hardening denylist by default, even without a `[server.security]` section. To opt out in multi-tenant mode you must set them to `false` explicitly (ephpm logs a warning at startup when you do). `multi_tenant_hardening = false` keeps persistent DB/socket connections at the cost of the cross-tenant channels the preset closes.

"Section present" includes a section created only by an environment variable: setting **any** `EPHPM_SERVER__SECURITY__*` variable — for example `EPHPM_SERVER__SECURITY__TRUSTED_PROXIES` — makes `[server.security]` present, so the three flags resolve to `true` unless set. In multi-tenant mode that changes nothing (they already default to `true` there). In single-site mode they stay inert, but adding `trusted_proxies` alone is enough to produce the three "inert" startup warnings; set the flags to `false` explicitly to silence them.

**These flags do nothing in single-site mode** (`server.sites_dir` unset). They are implemented only on the vhost request path: `open_basedir` is set per-request from the resolved site's directory, and the `disable_functions` line (baseline + hardening) is only written into the generated php.ini when `sites_dir` is set. Because a single-site `document_root` is the *web root* rather than a site container directory, confining PHP to it would break any application that keeps its code above the web root — so the multi-tenant mechanism is not reused here. ephpm logs a warning at startup for each flag that resolves to `true` while inert, rather than silently doing nothing.

To sandbox a single-site deployment, set PHP's own directives through `[php] ini_overrides` — those lines go into the generated php.ini and are applied at MINIT:

```toml
[php]
ini_overrides = [
  ["open_basedir", "/app:/tmp"],
  ["disable_functions", "exec,passthru,shell_exec,system,proc_open,popen,pcntl_exec"],
]
```

### Behind a load balancer or reverse proxy

When ePHPm sits behind nginx, HAProxy, a cloud load balancer or Cloudflare, every TCP connection comes from the balancer. What that changes:

- **Set `[server.security] trusted_proxies`** to the balancer's address range. Without it, `REMOTE_ADDR`, the access log's `client_ip` and `[server.limits] per_ip_rate` all see the balancer's IP, so one rate-limit bucket throttles all traffic.
- **`per_ip_max_connections` ignores `trusted_proxies`.** It is enforced when the connection is accepted, against the raw TCP peer, before any header is read. Behind a balancer it caps the balancer's connections to this node, not each client's. The `[server] preview` preset sets it to `32`, which then caps the **whole node** at 32 concurrent connections from that balancer; set `per_ip_max_connections = 0` (or a value sized for the balancer) under `[server.limits]` when previews run behind one. `max_connections` is unaffected.
- **Only `X-Forwarded-For` and `X-Forwarded-Proto` are read.** `X-Forwarded-Host`, `X-Forwarded-Port` and RFC 7239 `Forwarded` are ignored: vhost resolution, `trusted_hosts` and `SERVER_NAME` always use the request's own `Host` (or HTTP/2–3 `:authority`), so the balancer must forward the original `Host` unchanged. PHP still sees those headers as ordinary `HTTP_*` variables.
- **A trusted `X-Forwarded-Proto` overrides the connection.** From a trusted peer, any value other than `https` turns `HTTPS` off — even on a connection ePHPm terminated with TLS itself. Make the balancer send `X-Forwarded-Proto: https` for HTTPS traffic, or strip the header.
- Headers from a peer **outside** `trusted_proxies` are ignored, so a client cannot spoof its address by sending `X-Forwarded-For` directly.

The built-in [`[[server.proxy]]`](#serverproxy--built-in-reverse-proxy) is the opposite direction (ePHPm forwarding to an upstream) and is covered separately.

### `[server.tenant_network]`

Per-vhost kernel network policy via eBPF. **Linux-only, multi-tenant-only, experimental, and off by default** — with `ebpf_policy = false` ePHPm loads no BPF programs, attaches nothing, and the request path writes no tag. See [Per-vhost network policy (eBPF)](/guides/ebpf-per-vhost-network/) for the host prerequisites (kernel ≥ 5.10 + BTF, `CAP_BPF`/`CAP_NET_ADMIN`, `LimitMEMLOCK=infinity`, and the nftables loopback handoff), none of which ePHPm can set up for you.

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `ebpf_policy` | bool | `false` | Enable the per-vhost eBPF policy: per-thread vhost tagging, `cgroup/bind4+6` transparent sidecar port-rewrite, and `cgroup/connect4+6` per-vhost loopback authorization. Requires `[server] sites_dir` and per-request mode (worker mode is not supported). **Setting it `true` on a non-Linux platform is a hard startup error**, never a silent no-op, and it is otherwise **fail-closed**: if the programs cannot load or attach, or the port range overlaps the ephemeral range, ePHPm refuses to start rather than serve with the policy silently absent. |
| `cgroup_path` | string | (none) | Cgroup the programs attach to. Unset means the process's own cgroup, read from `/proc/self/cgroup`, which covers exactly ePHPm's threads and any sidecars it spawns. Override only for unusual systemd slice layouts. |
| `sidecar_port_range` | string | `"20000-32767"` | Inclusive `"low-high"` range of **real** sidecar ports ePHPm hands out; `bind4` pops a free port from it and range size is the box-wide sidecar concurrency cap. **Must not overlap the kernel ephemeral range** (`net.ipv4.ip_local_port_range`, default `32768-60999`) or a tenant's outbound connect could be assigned a source port ePHPm also wants to hand out — ePHPm reads `ip_local_port_range` at load time and refuses to start on overlap. |
| `max_sidecar_ports_per_vhost` | u32 | `8` | Maximum concurrent sidecar real ports one vhost may hold. Enforced **in-kernel** at `bind4` against the un-forgeable ePHPm-set vhost tag, so a tenant cannot bypass it and cannot starve siblings out of the shared pool. |
| `unix_socket_policy` | string | `"auto"` | AF_UNIX connect fence for tenant PHP (multi-tenant breakout audit finding F2). **On by default**: `"auto"` fences tenant unix connects on a node where the fence can run (**Linux ≥ 6.7**, multi-tenant, per-request mode, not `ephpm dev`) and is inert everywhere else, so single-tenant / dev / non-Linux / worker nodes are unaffected — where it applies it behaves as `"warn"`. `"required"`: attach `cgroup/connect_unix` + `cgroup/sendmsg_unix` programs so a tenant thread can `connect()`/`sendto()` only the unix sockets listed for its site in `unix_socket_allow` — **a site with no entry can reach no unix socket at all** — and **refuse to start** if the fence cannot be attached (the hard-guarantee posture). `"warn"`: same fence, but on failure log an ERROR and start **unfenced**. `"off"`: the explicit opt-out — nothing loaded; a node where the fence would otherwise run logs one WARN naming the exposure. Needs BTF and `CAP_BPF` + `CAP_NET_ADMIN`; `"auto"` is valid on every platform (it self-disables), but an explicit `"required"`/`"warn"` off Linux, without `[server] sites_dir`, or in worker mode is a hard startup error, as is any unrecognised value. Independent of `ebpf_policy` (either switch alone loads the per-thread tag). ePHPm's own threads are never fenced. |
| `unix_socket_allow` | table | `{}` | Per-site allowlist for `unix_socket_policy`, keyed by **canonical site key** (vhost directory name): `"a.example" = ["/run/a/app.sock", "@a-bus"]`. Entries are absolute pathname sockets or abstract-namespace sockets written `@name`; a relative path, an embedded NUL, or a path over 108 bytes is a startup error, as is setting this while `unix_socket_policy = "off"`. Matched on the literal destination *before* the kernel resolves it, so list only paths in directories the tenant cannot write (a tenant-writable path can be swapped for a symlink to any other socket). |
| `tcp_egress_policy` | string | `"auto"` | TCP egress fence for tenant PHP (multi-tenant breakout audit finding F-SSRF-1). **On by default**, same four postures as `unix_socket_policy`: `"auto"` fences tenant TCP egress where the fence can run (Linux, multi-tenant, per-request mode, not `ephpm dev`; behaves as `"warn"` there) and is inert everywhere else; `"required"` refuses to start if the fence cannot attach; `"warn"` logs an ERROR and starts **unfenced** on failure; `"off"` is the explicit opt-out (a node where it would otherwise run logs a WARN naming the exposure). When on, the `cgroup/connect4+6` programs deny a tagged tenant thread's connect to **`169.254.0.0/16` (cloud IMDS — always)**, **loopback except ePHPm's own service ports** (the stock `pdo_mysql` wire listener and the KV RESP listener, which `pdo_mysql`/phpredis use), and **RFC-1918** (`10/8`, `172.16/12`, `192.168/16`; see `tcp_egress_deny_rfc1918`). **Public-internet egress stays allowed** — this is an SSRF fence, not a deny-all egress wall. The fence is **TCP-only**: all UDP (incl. DNS) and **TCP destination port 53** (DNS-over-TCP) are exempt, as is SCTP. Shares the `cgroup/connect4+6` programs and per-thread tag with `ebpf_policy`; needs `CAP_BPF` + `CAP_NET_ADMIN` + `LimitMEMLOCK` (see below). `"auto"` is valid on every platform; explicit `"required"`/`"warn"` off Linux, without `[server] sites_dir`, or in worker mode is a hard startup error, as is any unrecognised value. ePHPm's own threads are never fenced. |
| `tcp_egress_deny_rfc1918` | bool | `true` | Whether `tcp_egress_policy`, when on, **also denies RFC-1918** (`10/8`, `172.16/12`, `192.168/16`). This is the deny tier most likely to block a legitimate tenant that calls an internal API directly. Leave `true` (secure) and permit specific internal destinations per site via `tcp_egress_allow`, or set `false` to keep the IMDS + loopback-except-infra fence while leaving private-network egress open. IMDS (`169.254.0.0/16`) is denied regardless of this knob. Only applies while the fence is on. |
| `tcp_egress_allow` | table | `{}` | Per-site TCP egress allowlist for `tcp_egress_policy`, keyed by **canonical site key**: `"a.example" = ["10.0.0.0/8", "10.1.2.3:8080", "172.16.3.4"]`. Each entry is an IPv4 address (treated as `/32`), an IPv4 CIDR (any port), or `ip:port` (that exact port). A matching entry overrides the loopback-floor and RFC-1918 denies — an explicit per-site allow is a deliberate operator decision, so grant narrowly. **IMDS (`169.254.0.0/16`) cannot be allowlisted** — there is no legitimate tenant reason to reach cloud metadata, so an allow entry never re-opens it; the only way to reach IMDS is `tcp_egress_policy = "off"`. IPv6 allowlisting is unsupported — native-IPv6 metadata/link-local (`fe80::/10`, `fd00:ec2::254`) is denied unconditionally and `fc00::/7` ULA under `tcp_egress_deny_rfc1918`, but neither can be allowlisted; relax the v6 ULA tier with `tcp_egress_deny_rfc1918 = false` or use the host firewall. The fence is **TCP-only** (UDP, incl. DNS, is never touched). Setting this while `tcp_egress_policy = "off"` is a startup error. |

> **Known limitation.** Closed sidecar ports return to the pool only on ePHPm restart — the close-time reclaim path is not implemented (see the guide). A vhost re-binding the *same* virtual port reuses its existing real port, so a restarting sidecar does not consume a second slot; an app that opens many *different* sidecar ports over one process lifetime can reach `max_sidecar_ports_per_vhost` until restart.

> **Requires privileges — and fails open without them.** Both the AF_UNIX fence and the TCP egress fence attach eBPF programs, which needs `CAP_BPF` + `CAP_NET_ADMIN` and a raised `RLIMIT_MEMLOCK` (`LimitMEMLOCK=infinity` / `--ulimit memlock=-1`). Under an unprivileged service user BPF map creation returns `EPERM`, so on the `"auto"`/`"warn"` postures the fence logs an ERROR and **serves UNFENCED** — tenant TCP egress to IMDS stays open. Use `tcp_egress_policy = "required"` to refuse startup instead, grant the capabilities (see the [eBPF guide](/guides/ebpf-per-vhost-network/)), and/or block `169.254.0.0/16` at the host firewall as defence-in-depth.

The fence is **on by default** (`unix_socket_policy = "auto"`), so a multi-tenant
Linux ≥ 6.7 node already denies tenant unix connects — you only need a
`[server.tenant_network.unix_socket_allow]` table for the sockets a site
legitimately uses. Tune the allowlist; or set `unix_socket_policy = "required"`
to make an unattachable fence refuse startup, or `unix_socket_policy = "off"` to
opt out entirely:

```toml
# AF_UNIX fence: deny every unix socket to tenant PHP except these.
# `unix_socket_policy` defaults to "auto" (on where the fence can run); set it
# to "required" to also refuse startup if the fence cannot attach.
[server.tenant_network]
unix_socket_policy = "required"          # Linux >= 6.7 + BTF, CAP_BPF + CAP_NET_ADMIN
# unix_socket_policy = "off"             # opt out: run tenant PHP unfenced

[server.tenant_network.unix_socket_allow]
"shop.example"  = ["/run/ephpm/shop/php-worker.sock"]
"blog.example"  = []                     # same as absent: no unix socket at all
```

The TCP egress fence is also **on by default** (`tcp_egress_policy = "auto"`), so
a multi-tenant Linux node already denies tenant PHP's reach to cloud IMDS,
loopback-except-infra, and RFC-1918. Permit the specific internal destinations a
site needs with `[server.tenant_network.tcp_egress_allow]`; relax the RFC-1918
tier wholesale with `tcp_egress_deny_rfc1918 = false`; or opt out with
`tcp_egress_policy = "off"`:

```toml
[server.tenant_network]
# tcp_egress_policy defaults to "auto"; use "required" to refuse startup if the
# fence cannot attach (so an unprivileged container never silently runs open).
tcp_egress_policy = "required"           # Linux + BTF, CAP_BPF + CAP_NET_ADMIN, LimitMEMLOCK
# tcp_egress_deny_rfc1918 = false        # keep IMDS + loopback fence, allow private networks
# tcp_egress_policy = "off"              # opt out: unrestricted tenant TCP egress

[server.tenant_network.tcp_egress_allow]
# Let one tenant reach a specific internal API; everything else stays denied.
"shop.example" = ["10.20.0.0/16", "10.9.9.9:6379"]
```

### `[server.logging]`

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `access` | string | `""` | Path to the access log file. Empty = disabled. When set, one structured-JSON record is written per served request (see below). |
| `level` | string | `"info"` | Log level: `trace`, `debug`, `info`, `warn`, `error`. Overridden by `RUST_LOG`. |

When `access` names a file, the server writes one JSON object per served
request to it — for example:

```json
{"timestamp":"2026-09-08T12:00:00.123456Z","level":"INFO","method":"GET","path":"/wp-login.php","status":200,"duration_ms":12.4,"bytes":5321,"client_ip":"203.0.113.7","version":"HTTP/1.1","target":"access_log","message":"access"}
```

Fields: `method`, `path` (the request path only — **never** the query
string), `status`, `duration_ms`, `bytes` (omitted for streaming responses of
unknown size), `client_ip` (the effective client after trusted-proxy
resolution — a spoofed `X-Forwarded-For` from an untrusted peer is ignored),
and `version`.

The access log deliberately carries **no** request headers
(`Authorization`/`Cookie`), no query string, and no `$_SERVER` value
(`DB_PASSWORD`, `DATABASE_URL`, `PHP_AUTH_PW`), so it cannot leak a
credential. Records go only to this file — they are not echoed to stdout or
the service log. JSON (rather than a combined/common text line) is chosen so
that attacker-influenced fields (the request path, the forwarded client IP)
are escaped and cannot inject forged log lines.

### `[server.metrics]`

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `enabled` | bool | `false` | Enable the Prometheus `/metrics` endpoint. |
| `path` | string | `"/metrics"` | URL path for the metrics endpoint (`GET` only). |
| `allow` | array of strings | `[]` (allow all) | IP ACL allowlist: client addresses (CIDR, or a bare IP for one host) allowed to read the metrics endpoint. Empty allows every address. Clients outside the list get `403`. An invalid entry fails startup. Limits network exposure only. See [access to internal endpoints](#access-to-internal-endpoints). |
| `deny` | array of strings | `[]` | IP ACL denylist (CIDR or bare IP). A match gets `403`, even when `allow` also matches: deny wins. An invalid entry fails startup. |
| `token` | string | (none) | Bearer token. When set, a scrape must send `Authorization: Bearer <token>` or get `401`. **Required on a multi-site node** (`sites_dir` set) unless the mTLS listener below is used; without it the endpoint answers `403`. Must not be empty. Env override: `EPHPM_SERVER__METRICS__TOKEN`, but on a multi-site node set it in the config file instead: tenant PHP shares the process environment (`getenv()`), and startup warns. |
| `listen` | string | (none) | Serve the metrics endpoint, `/_ephpm/requests` **and** the KV snapshot controls (`/_ephpm/kv/snapshot[/load]`) on this separate `IP:port` (e.g. `"127.0.0.1:9100"`) instead of the main listener. When set, the main listener no longer answers them: the metrics path becomes an ordinary application path there, and the `/_ephpm/` ones answer `404` naming this key. Health, readiness and primary probes stay on the main listener. The ACL and token still apply. A bind failure fails startup. |
| `tls_cert` / `tls_key` | path | (none) | PEM certificate chain and key, which serve the `listen` listener over HTTPS. They must be set together, and both require `listen`. |
| `client_ca` | path | (none) | PEM CA bundle for **mutual TLS** on the `listen` listener. Every client must present a certificate signed by one of these CAs, or the TLS handshake fails. Requires `tls_cert`/`tls_key`. A verified client certificate counts as the credential a multi-site node requires. Any certificate that chains to this bundle is accepted, so use a CA dedicated to scrapers, not one that also signs tenant or cluster certificates. |

### Access to internal endpoints

> **Upgrading: multi-site nodes need a token.** Before this change, `/metrics`
> and `/_ephpm/requests` were served to any client. After upgrading, a
> multi-site node (`[server] sites_dir` set) answers both with `403` until a
> credential is configured. Startup logs an ERROR naming the setting. To restore
> scraping:
>
> 1. Set `[server.metrics] token` (and `[server.diagnostics] token` if you read
>    the request timeline).
> 2. Send it from Prometheus. See
>    [Scraping with Prometheus](/reference/metrics/#scraping-with-prometheus).
>
> An mTLS `[server.metrics] listen` also works instead of a token.
> Single-site nodes are unaffected for these two read endpoints: the IP ACL
> defaults to open and no token is required. The KV snapshot **write**
> controls (`POST /_ephpm/kv/snapshot`, `POST /_ephpm/kv/snapshot/load`) are
> different — they need `[server.diagnostics] token` (or mTLS) on **every**
> node, single-site included; see [state-changing endpoints](#state-changing-endpoints-kv-snapshot-controls).

`/metrics` and `/_ephpm/*` are answered **before** `trusted_hosts`,
`blocked_paths`, site resolution and middleware, because Kubernetes probes and
Prometheus scrapes address a pod by IP. Two of them carry data that should not
be public:

- **`/metrics`** includes every tenant's normalized SQL digests, vhost names,
  and DB-proxy upstream `host:port` labels.
- **`/_ephpm/requests`** is one process-wide list of recent request paths
  across every vhost.

They face two different threats, and each threat needs a different control.

**Network exposure: someone on the internet reaching the port.** Two settings
address this:

- **IP ACL** (`allow` / `deny`): a makeshift firewall.
- **Separate listener** (`[server.metrics] listen`, optionally with TLS and
  mTLS): moves the endpoints off the public port. This follows the pattern of
  Caddy's admin API on `localhost:2019`, Envoy's admin listener and Traefik's
  metrics entrypoint.

The ACL is **open by default**, so an upgrade with no config change serves
exactly what it served before. ePHPm logs a startup warning when an endpoint is
readable from public addresses with no token or mTLS. A separate listener bound
to loopback does not trigger the warning.

**Tenant isolation: one tenant reading another's data on a multi-site node.**
Every tenant's PHP runs on the node. It can reach loopback, every internal
port, and every unix socket the server listens on. Anywhere the scraper can
connect, a tenant can connect too. No IP ACL and no listener address can tell
them apart; only a **credential** can:

- the bearer `token`, or
- a client certificate verified by an mTLS `listen` with `client_ca`.

So on a multi-site node, **both endpoints answer `403` until a credential is
configured**: `[server.metrics] token` (or mTLS) for `/metrics`, and
`[server.diagnostics] token` (or mTLS, when `/_ephpm/requests` is on the metrics
listener) for the timeline. The 403 names the setting, and startup logs an
ERROR. The server still starts. Refusing to start would take every tenant's
site offline over an observability setting, while the 403 already keeps the
data in. `ephpm dev` is exempt, because all of its sites belong to the
developer.

#### State-changing endpoints: KV snapshot controls

`POST /_ephpm/kv/snapshot` (write a snapshot now) and
`POST /_ephpm/kv/snapshot/load` (load the snapshot **over** the live store —
every key in it is rolled back to its snapshot value: sessions, lock tokens,
rate-limit windows) are writes, not reads. An open default is not acceptable
for them, so they need a **credential on every node**, single-site included,
and `ephpm dev` does not lift it:

- `[server.diagnostics] token`, sent as `Authorization: Bearer <token>`, or
- a client certificate verified by an mTLS `[server.metrics] listen`.

With neither configured they answer `403` naming the setting — fail closed.
Periodic (`interval`) and shutdown (`on_shutdown`) saves do not go through
HTTP and are unaffected. The `[server.diagnostics]` IP ACL applies on top.
The read-only `GET /_ephpm/kv/snapshot` status keeps the `/_ephpm/requests`
rules (open on single-site by default, credential on multi-site). A tenant's
own credentials (`DB_PASSWORD`, its KV password) are derived from `[kv]
secret`, not from this token, and are refused. With `[server.metrics] listen`
set, all three move to that listener with the other diagnostics (the main
listener answers `404` naming the key), so a private mTLS port leaves no
public write path.

The probes `/_ephpm/health`, `/_ephpm/ready` and `/_ephpm/primary` are never
restricted, in either mode. Load balancers and kubelets send no credentials,
and these probes return only a status. The `503` body of `/_ephpm/ready` names
the unreachable DB upstream (`host:port`). It includes that address only for
clients the `[server.diagnostics]` IP ACL admits, which is everyone by default.

Evaluation order: credential requirement (multi-site), then the IP ACL, then
the token. How the ACL sees the client:

- It is the TCP peer, resolved through `[server.security] trusted_proxies`
  exactly as `REMOTE_ADDR` is.
- When an ACL is configured, a request carrying `Forwarded`, `X-Forwarded-For`
  or `X-Real-IP` from a peer that is **not** a trusted proxy is refused.
  Without this rule, a reverse proxy on the same host would connect from
  loopback and launder every internet client behind it. Add the proxy to
  `trusted_proxies` so the real client address is used.
- From a trusted proxy, the client is read from `X-Forwarded-For` (every
  header line, in order). If the proxy sends only `X-Real-IP` or `Forwarded`,
  or the chain has an entry that is not a bare IP address (such as
  `ip:port`), the client cannot be resolved and the request is refused rather
  than judged by the proxy's own address.
- Spoofing these headers can only remove access, never grant it.
- **A same-host proxy that adds no forwarding header at all** (nginx
  `proxy_pass` without `proxy_set_header X-Forwarded-For`, HAProxy without
  `option forwardfor`) is indistinguishable from a local client. If such a
  proxy fronts ePHPm, do not admit loopback in `allow`; use a token.
- IPv4-mapped addresses (`::ffff:a.b.c.d`) are matched as IPv4, for the
  client, for `trusted_proxies`, and for `allow`/`deny` entries.

Address-rewriting NAT, such as Docker's userland proxy, rootless
Podman/slirp4netns and some load balancers, makes every client look the same to
the ACL. Use a token or mTLS there too.

**Startup messages.** Configuration errors stop startup. Warnings and errors
are logged once per endpoint (`/metrics`, and `/_ephpm/requests` when the
timeline is on):

| Level | When | Effect |
|---|---|---|
| Startup error (exits) | An `allow`/`deny` entry is not a CIDR or IP address | Server does not start |
| Startup error (exits) | `token` is set but empty | Server does not start |
| Startup error (exits) | `[server.metrics] listen` is not an `IP:port` address, or cannot be bound | Server does not start |
| Startup error (exits) | `tls_cert`/`tls_key`/`client_ca` set without `listen`; only one of `tls_cert`/`tls_key`; `client_ca` without TLS; unreadable or invalid PEM files | Server does not start |
| ERROR | Multi-site node with no token and no mTLS listener | Endpoint answers `403` naming the setting; server runs |
| WARN | Endpoint readable from public addresses (empty `allow`, or an `allow` reaching outside private ranges) with no token and no mTLS. A separate `listen` on loopback is exempt | Informational: the endpoint is served |
| WARN | Multi-site node whose token comes from `EPHPM_SERVER__METRICS__TOKEN` / `EPHPM_SERVER__DIAGNOSTICS__TOKEN` | Informational: tenant PHP can read it with `getenv()`; move it into the config file |
| INFO | Always, per enabled endpoint | Logs the listener, whether an ACL/token/mTLS is set, and whether a credential is required |

### The `/_ephpm/` namespace is reserved

Every path at or under `/_ephpm/` is answered by ePHPm itself and is **never**
routed to your application — in per-request and worker
mode alike. This matters most in worker mode, where the framework owns every
non-static path: without the reservation an operator probing a server endpoint
would get the *application's* answer (issue #444). The one sub-namespace not
answered by ePHPm itself is `/_ephpm/auth/`, which goes to auth middleware
instead (see the table) — it still never reaches the application.

| Path | Method | Answer |
|---|---|---|
| `/_ephpm/health` | GET | `200 {"status":"ok"}` — liveness. Open to every client. |
| `/_ephpm/ready` | GET | `200`/`503` — readiness (PHP initialized, workers booted, DB proxies connected). Open to every client; the DB upstream address in a `503` reason is shown only to clients the `[server.diagnostics]` IP ACL admits (everyone by default). |
| `/_ephpm/primary` | GET | `200 {"primary":true}` when this node accepts writes, `503 {"primary":false}` on a clustered-SQLite replica. Open to every client. |
| `/_ephpm/requests` | GET | The request timeline when `[server.diagnostics] request_log` is on; otherwise `404` naming the knob. Subject to `[server.diagnostics]` `allow`/`deny`/`token` (`403`/`401`); requires a token on a multi-site node; moves to the metrics listener when `[server.metrics] listen` is set — see [access to internal endpoints](#access-to-internal-endpoints). |
| `/_ephpm/kv/snapshot` | GET, POST | KV snapshot status (`GET`) / save now (`POST`); `404` naming `[kv.snapshot] mode` when snapshots are off. `GET` follows the `/_ephpm/requests` rules; `POST` needs `[server.diagnostics] token` (or mTLS) on every node. Moves to the metrics listener with `[server.metrics] listen` — see [state-changing endpoints](#state-changing-endpoints-kv-snapshot-controls). |
| `/_ephpm/kv/snapshot/load` | POST | Load the snapshot into the live store now. Same credential rule as `POST /_ephpm/kv/snapshot`. |
| `/_ephpm/db/backup` | GET | Scheduled [database backup](#dbsqlitebackup) status (last object and last error per site, last tick); `404` naming `[db.sqlite.backup]` when backups are off. Read-only; follows the `/_ephpm/requests` rules and moves to the metrics listener with `[server.metrics] listen`. |
| `/_ephpm/auth/…` | any | **Carved out for auth middleware.** Not answered by the server directly: after `trusted_hosts` and vhost resolution it is handed to the global `[[middleware]]` request-phase chain, so an auth module (e.g. the `github-auth` issuer's `/_ephpm/auth/github/login` and `/callback`) can serve it. If no mounted module responds, or no chain is mounted, the answer is `404`. It never reaches your application, and a per-site `[preview_auth]` gate is not run on it. |
| any other `/_ephpm/…` | GET | `404` from the server, listing the endpoints above. |
| any of the above except `/_ephpm/auth/…` | not an allowed method | `405` with `Allow` naming the allowed method(s) — `GET` for all but the two snapshot paths (`GET, POST` / `POST`), whose access check runs before the method check. |

These endpoints (all but `/_ephpm/auth/…`) answer for every `Host`, ahead of
`trusted_hosts`, `blocked_paths` and middleware. The probes need no
authentication. `/_ephpm/requests` holds request paths from every vhost, so it
is gated by `[server.diagnostics]` (see
[access to internal endpoints](#access-to-internal-endpoints) and
[HTTP Endpoints → Exposure](/reference/http-endpoints/#exposure-read-this-first)).

The Prometheus endpoint is **not** in this namespace: its path is yours to
choose (`[server.metrics] path`, default `/metrics`), so with
`[server.metrics] enabled = false` your application may serve `/metrics`
itself. Pointing `path` *into* `/_ephpm/` works — metrics are matched first.

### `[server.diagnostics]`

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `request_log` | bool | (mode default) | Per-request timeline: the last 256 completed requests (method, path, status, total/queue-wait/PHP durations in ms, response bytes, timestamp) served as JSON at `GET /_ephpm/requests`, newest first. Unset resolves per mode: **on** under `ephpm dev` / bare `ephpm`, **off** under `ephpm serve`. `queue_wait_ms` records the dispatch-queue wait in both modes (`null` for requests that never dispatch to PHP, e.g. static files); `php_ms` includes the queue wait, matching `ephpm_php_execution_duration_seconds`. Requests to `/_ephpm/*` and the metrics path are not recorded. When off, `GET /_ephpm/requests` answers 404 naming this knob — the path is never routed to your application (see [the reserved namespace](#the-_ephpm-namespace-is-reserved)). Env override: `EPHPM_SERVER__DIAGNOSTICS__REQUEST_LOG`. |
| `otlp_endpoint` | string | (none) | OTLP trace-export endpoint, e.g. `"http://127.0.0.1:4318"`. The transport is chosen by `OTEL_EXPORTER_OTLP_PROTOCOL` — **http/protobuf** by default (`/v1/traces` appended when missing, conventional port 4318) or **grpc** (used as-is, no path appended, conventional port 4317). Exports one `http.request` **server** span per request (attrs: `http.request.method`, `url.path`, `http.response.status_code`, plus `error.type` on a 5xx and `ephpm.site` in multi-site mode) with `worker.queue_wait` and `php.execute` children, and honors an incoming W3C `traceparent` header. A 5xx sets the span status to `ERROR`; a 4xx does not, per OTel HTTP semantic conventions for server spans. Requires a binary built with the `otlp` cargo feature. **Official release binaries and the Docker image have it** (`cargo xtask release` builds with it); a plain `cargo build` does not, and there a set value only logs a startup warning. The standard `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` / `OTEL_EXPORTER_OTLP_ENDPOINT` env vars take precedence over this knob, and `OTEL_SERVICE_NAME` overrides the default service name `ephpm`. Unset (and no env vars): no exporter is built and no background export thread runs (verified — thread count is identical to a binary without the feature). Both `http://` and `https://` endpoints are supported on both transports — see the notes below. |
| `allow` | array of strings | `[]` (allow all) | IP ACL allowlist for `/_ephpm/requests` (others get `403`). Also decides who sees the DB upstream address in a `503` `/_ephpm/ready` body. Same syntax as `[server.metrics] allow`; empty allows everyone. Never restricts the probe status. See [access to internal endpoints](#access-to-internal-endpoints). |
| `deny` | array of strings | `[]` | IP ACL denylist for `/_ephpm/requests`; deny wins over allow. |
| `token` | string | (none) | Bearer token for `/_ephpm/requests` and the KV snapshot controls (`401` without it). **Required on a multi-site node**, unless the timeline is served on an mTLS `[server.metrics] listen`. **Required on every node for `POST /_ephpm/kv/snapshot` and `POST /_ephpm/kv/snapshot/load`** (`ephpm kv snapshot save`/`load`): unset, those answer `403` — see [state-changing endpoints](#state-changing-endpoints-kv-snapshot-controls). Not required by the probes. Must not be empty. Env override: `EPHPM_SERVER__DIAGNOSTICS__TOKEN`, but on a multi-site node set it in the config file instead: tenant PHP shares the process environment (`getenv()`), and startup warns. |
| `otlp_protocol` | string | (none → `http/protobuf`) | OTLP wire protocol for `otlp_endpoint`: `"grpc"` or `"http/protobuf"`. `"http/json"` is rejected at startup. The standard `OTEL_EXPORTER_OTLP_TRACES_PROTOCOL` / `OTEL_EXPORTER_OTLP_PROTOCOL` env vars take precedence over this knob. Setting it without an endpoint logs a startup warning and does nothing. Env override: `EPHPM_SERVER__DIAGNOSTICS__OTLP_PROTOCOL`. |

**OTLP transport selection.** `OTEL_EXPORTER_OTLP_PROTOCOL` (or
`OTEL_EXPORTER_OTLP_TRACES_PROTOCOL`, which wins for traces) selects the wire
protocol: `http/protobuf` (the default, and what every release before this one
used) or `grpc`. `http/json` is rejected at startup rather than silently
falling back. Both transports are compiled into the same binary — there is no
rebuild and no separate cargo feature. The endpoint's path handling differs:
http/protobuf gets `/v1/traces` appended when missing, gRPC uses the value
as-is. When the configured endpoint uses the *other* transport's conventional
port (4317 vs 4318) ePHPm logs a WARN naming both, since that mix-up otherwise
presents as silence; it is a warning rather than an error because running
either transport on any port is legal.

**OTLP export failures are logged, and rate-limited.** A wrong endpoint, an
unreachable collector or an untrusted certificate produces:

- one **WARN** naming the cause on the first failed batch;
- one **WARN** summary per minute while the failure continues, carrying the
  consecutive-failure count and how long it has been failing (the batch delay
  is ~5s, so an unfiltered line per batch would be ~720 an hour);
- one **INFO** when export recovers.

All three are on ePHPm's own `ephpm_server::otlp` target, so a `[server.logging]
level` of `info` or lower shows them. Serving is never affected by a failing
exporter — requests keep returning normally.

**OTLP over HTTPS.** An `https://` endpoint works with no extra configuration,
on either transport.
TLS is rustls (the same crypto provider the HTTPS listener uses — never
OpenSSL or a second TLS stack), and the exporter trusts the **union of the
operating system's trust store and the bundled Mozilla root set**. The OS
store is what lets ePHPm reach an internal collector fronted by a corporate or
private CA; the bundled set is a fallback so a publicly trusted endpoint still
works from a `scratch`/distroless image that ships no CA bundle. To trust a
private CA that is not installed system-wide, point the standard
`SSL_CERT_FILE` (a PEM bundle) or `SSL_CERT_DIR` environment variable at it —
there is no ePHPm-specific trust-store setting. Note that setting either
variable *replaces* the OS trust store rather than adding to it (the bundled
Mozilla set is still trusted), so such a bundle must contain every CA the
exporter needs. `http://` endpoints are
unaffected and remain the zero-config default for a collector on localhost.
Export timeout follows the standard `OTEL_EXPORTER_OTLP_TRACES_TIMEOUT` /
`OTEL_EXPORTER_OTLP_TIMEOUT` variables (milliseconds, default `10000`).

### `[server.limits]`

Defaults below are the resolved values when the key is absent. Under
`[server] preview = true`, absent keys resolve to the preview preset instead
(shown per key); an explicitly set value always wins over either default,
including explicit `0` = that limit off.

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `max_connections` | usize | `0` (preview preset: `256`) | Total concurrent connections. `0` = unlimited. Connections beyond the limit get a raw 503 at accept time and are closed, not served. |
| `per_ip_max_connections` | usize | `0` (preview preset: `32`) | Per-IP concurrent connections. `0` = unlimited. Counted at accept time against the **raw TCP peer** — `trusted_proxies` does not apply, so behind a load balancer this limits the balancer's connections to the node (see [Behind a load balancer](#behind-a-load-balancer-or-reverse-proxy)). |
| `per_ip_rate` | f64 | `0.0` (preview preset: `10.0`) | Per-IP requests/second (token bucket), keyed by the client address after `[server.security] trusted_proxies` resolution. Over-limit requests get 429. `0` = unlimited. |
| `per_ip_burst` | u32 | `50` (preview preset: `50`) | Burst allowance for per-IP rate limiting. |
| `per_site_rate` | f64 | `0.0` (preview preset: `5.0`) | Per-virtual-host **PHP executions**/second (token bucket), keyed by the canonical site key from vhost resolution — so one tenant addressed as `blog.localhost` and `blog` drains one bucket. Over-limit requests get 429 with `Retry-After`, before PHP runs. Static files and PHP-ETag-cache 304s are not counted. Only acts when `[server] sites_dir` is set (requests that match no site have no site key and are not per-site-capped). `0` = unlimited. |
| `per_site_burst` | u32 | `20` (preview preset: `20`) | Burst allowance for the per-site rate limit: PHP executions a site may make instantly before `per_site_rate` applies. |

### `[server.file_cache]`

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `enabled` | bool | `false` | In-memory cache for static file metadata + small-file content. |
| `max_entries` | usize | `10_000` | Max cached entries. Oldest evicted on overflow. |
| `valid_secs` | u64 | `30` | Re-stat interval. |
| `inactive_secs` | u64 | `60` | Evict entries not accessed within this many seconds. |
| `inline_threshold` | usize (bytes) | `1_048_576` (1 MiB) | Cache file content below this size; metadata-only above. |
| `precompress` | bool | `true` | Pre-compute gzip-compressed variants for small compressible files. |

### `[server.tls]`

Two mutually exclusive modes — manual (`cert`+`key`) or ACME (`domains`). If both are set, manual wins. ACME itself offers two challenge types via `challenge`: the default TLS-ALPN-01, and DNS-01 for **wildcard** certificates.

> **Fixed in v0.6.2.** Manual `cert`+`key` mode panicked at startup on every
> release from v0.1.0 through v0.6.1 — the process exited before binding a
> listener ([#243](https://github.com/ephpm/ephpm/pull/243)). ACME mode was
> unaffected. If you are on v0.6.2 or newer, both modes work; upgrade rather
> than working around it. See [TLS / ACME](/guides/tls-acme/).

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `cert` | path | (none) | PEM-encoded certificate chain (manual mode). |
| `key` | path | (none) | PEM-encoded private key (manual mode). |
| `domains` | array of strings | `[]` | Domains for ACME / Let's Encrypt (auto mode). |
| `email` | string | (none) | Contact email for ACME registration. |
| `cache_dir` | path | `"certs"` | Directory for ACME cert + account key cache. **Set this in production.** |
| `staging` | bool | `false` | Use Let's Encrypt staging (untrusted certs, generous rate limits). |
| `challenge` | string | `"tls-alpn-01"` | ACME challenge type: `"tls-alpn-01"` (default, zero-config, no wildcards) or `"dns-01"` (required for wildcards; needs `dns_provider` + a token). |
| `dns_provider` | string | (none) | DNS provider for `dns-01`: `"cloudflare"`, `"linode"`, `"digitalocean"`, `"route53"` (AWS), or `"google"` (Cloud DNS). Required when `challenge = "dns-01"`, along with that provider's credential(s) — see below. |
| `cloudflare_api_token_file` | path | (none) | Path to a file holding a zone-scoped `Zone.DNS:Edit` Cloudflare token. Preferred over inlining the secret; takes precedence over `cloudflare_api_token`. |
| `cloudflare_api_token` | string | (none) | Cloudflare token inline (discouraged). Usually supplied via `EPHPM_SERVER__TLS__CLOUDFLARE_API_TOKEN` instead. |
| `cloudflare_zone_id` | string | (none) | Explicit Cloudflare zone id. When absent, resolved from the challenge FQDN (adds a `Zone:Read` requirement to the token). |
| `linode_api_token_file` | path | (none) | Path to a file holding a Linode API v4 token (scope `domains:read_write`). Wins over `linode_api_token`. Only used when `dns_provider = "linode"`. |
| `linode_api_token` | string | (none) | Linode token inline. Usually supplied via `EPHPM_SERVER__TLS__LINODE_API_TOKEN`. |
| `digitalocean_api_token_file` | path | (none) | Path to a file holding a DigitalOcean API token (write scope). Wins over `digitalocean_api_token`. Only used when `dns_provider = "digitalocean"`. |
| `digitalocean_api_token` | string | (none) | DigitalOcean token inline. Usually supplied via `EPHPM_SERVER__TLS__DIGITALOCEAN_API_TOKEN`. |
| `route53_access_key_id` | string | (none) | AWS access key id. **Required** when `dns_provider = "route53"`. Usually supplied via `EPHPM_SERVER__TLS__ROUTE53_ACCESS_KEY_ID`. |
| `route53_secret_access_key_file` | path | (none) | Path to a file holding the AWS secret access key. Wins over `route53_secret_access_key`. |
| `route53_secret_access_key` | string | (none) | AWS secret access key inline. Usually supplied via `EPHPM_SERVER__TLS__ROUTE53_SECRET_ACCESS_KEY`. |
| `route53_hosted_zone_id` | string | (none) | Explicit Route 53 hosted zone id. When absent, resolved from the challenge FQDN via `ListHostedZonesByName` (which does not paginate — set this on accounts with more than ~100 zones). |
| `google_service_account_json_file` | path | (none) | Path to the GCP service-account JSON key file. Wins over `google_service_account_json`. Only used when `dns_provider = "google"`. |
| `google_service_account_json` | string | (none) | Service-account JSON key **contents** inline. Usually supplied via `EPHPM_SERVER__TLS__GOOGLE_SERVICE_ACCOUNT_JSON`. |
| `google_project` | string | (none) | GCP project id owning the Cloud DNS zone. **Required** when `dns_provider = "google"`. |
| `google_managed_zone` | string | (none) | Explicit Cloud DNS managed-zone name. When absent, resolved from the challenge FQDN by listing the project's managed zones. |
| `listen` | string | (none) | Separate HTTPS listener. When set, `[server] listen` serves plain HTTP and this serves HTTPS. **When unset, `[server] listen` serves HTTPS only and there is no plain-HTTP listener at all** — enabling TLS on a default `0.0.0.0:8080` config turns that port into HTTPS and drops HTTP. Set this (e.g. `"0.0.0.0:443"`, with `[server] listen = "0.0.0.0:80"`) to serve both. |
| `redirect_http` | bool | `false` | When `listen` is set, the HTTP listener redirects everything to HTTPS (301) — including `/_ephpm/health`, `/_ephpm/ready` and the metrics path, so point HTTP-port probes and scrapes at the TLS listener. The `Location` is built from the client's `Host` header as sent. When `false`, that listener keeps serving plain HTTP normally. Has no effect without `listen` (startup logs a warning). |

Credentials follow one rule across every provider: the `*_file` variant wins over the inline value, and both can be supplied entirely from the environment (`EPHPM_SERVER__TLS__<FIELD>`) so no secret has to live in `ephpm.toml`. `Config::validate` requires the selected provider's credential(s) at startup and rejects an unknown `dns_provider` rather than silently doing nothing.

**DNS-01 wildcard example.** One wildcard cert covers every preview subdomain and stays under Let's Encrypt's 50-certs-per-registered-domain-per-week limit. In a cluster (`[cluster] enabled = true`) only the elected leader orders the certificate; every other node loads it from the KV store — the same leader-election and distribution machinery as the TLS-ALPN-01 lane. TLS-ALPN-01 and DNS-01 are mutually exclusive per server; wildcard domains **require** DNS-01.

*Cloudflare* — a **zone-scoped** token with `Zone.DNS:Edit` on the challenge zone (add `Zone:Read`, or set `cloudflare_zone_id`, to skip zone resolution):

```toml
[server.tls]
domains = ["*.preview.example.com", "preview.example.com"]
email = "ops@example.com"
challenge = "dns-01"
dns_provider = "cloudflare"
cloudflare_api_token_file = "/run/secrets/cf-token"   # or EPHPM_SERVER__TLS__CLOUDFLARE_API_TOKEN
```

*Linode* — an API v4 token scoped `domains:read_write`:

```toml
[server.tls]
domains = ["*.preview.example.com", "preview.example.com"]
email = "ops@example.com"
challenge = "dns-01"
dns_provider = "linode"
linode_api_token_file = "/run/secrets/linode-token"   # or EPHPM_SERVER__TLS__LINODE_API_TOKEN
```

*DigitalOcean* — an API token with write scope:

```toml
[server.tls]
domains = ["*.preview.example.com", "preview.example.com"]
email = "ops@example.com"
challenge = "dns-01"
dns_provider = "digitalocean"
digitalocean_api_token_file = "/run/secrets/do-token"  # or EPHPM_SERVER__TLS__DIGITALOCEAN_API_TOKEN
```

*AWS Route 53* — an access-key/secret pair for an IAM identity allowed to change records in the hosted zone. Set `route53_hosted_zone_id` explicitly on accounts with more than ~100 zones (zone lookup does not paginate):

```toml
[server.tls]
domains = ["*.preview.example.com", "preview.example.com"]
email = "ops@example.com"
challenge = "dns-01"
dns_provider = "route53"
route53_access_key_id = "AKIA..."                      # or EPHPM_SERVER__TLS__ROUTE53_ACCESS_KEY_ID
route53_secret_access_key_file = "/run/secrets/aws-secret"  # or EPHPM_SERVER__TLS__ROUTE53_SECRET_ACCESS_KEY
route53_hosted_zone_id = "Z123EXAMPLE"                 # optional
```

*Google Cloud DNS* — a service-account JSON key with the `roles/dns.admin` role and the owning `google_project`. Set `google_managed_zone` to skip zone resolution:

```toml
[server.tls]
domains = ["*.preview.example.com", "preview.example.com"]
email = "ops@example.com"
challenge = "dns-01"
dns_provider = "google"
google_service_account_json_file = "/run/secrets/gcp-sa.json"  # or EPHPM_SERVER__TLS__GOOGLE_SERVICE_ACCOUNT_JSON
google_project = "my-gcp-project"                      # required
google_managed_zone = "preview-zone"                   # optional
```

### `[server.http3]`

HTTP/3 runs over **UDP**, *in addition to* the TCP listeners — HTTP/1.1 and HTTP/2 keep working exactly as before. Enabling it binds one extra UDP socket.

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `enabled` | bool | `false` | Enable the HTTP/3 (QUIC) listener. Requires a static `[server.tls]` `cert`+`key`; startup **fails** if TLS is absent or in ACME mode rather than silently serving TCP only. |
| `listen` | string | (none) | UDP address for QUIC. Unset derives it from the HTTPS listener — `[server.tls] listen` when set, otherwise `[server] listen` — i.e. the same port as HTTPS, on UDP. |
| `alt_svc_max_age` | u64 (sec) | `86400` (24 h) | `ma=` value of the `Alt-Svc` header advertised on HTTPS responses. `0` suppresses the header entirely. |

**Clients only reach HTTP/3 after seeing `Alt-Svc`.** A browser speaks TCP first and switches to HTTP/3 on a later request, once it has seen `Alt-Svc: h3=":443"; ma=86400` on an HTTPS response. ePHPm emits that header on every TLS-terminated response (not on plain `http://`, which cannot upgrade). Setting `alt_svc_max_age = 0` means no browser will ever discover HTTP/3 — only clients told about it out of band (`curl --http3-only`, or an `HTTPS`/`SVCB` DNS record) will connect.

**Limitation — ACME is not supported on HTTP/3 yet.** QUIC bakes its certificate into the endpoint at bind time, whereas `rustls-acme` rotates certificates during the process lifetime. `enabled = true` together with ACME TLS is a startup error, deliberately: ePHPm refuses to come up quietly without the HTTP/3 listener you asked for. Use a static `cert`/`key` for now; ACME support is planned.

**Firewalls:** QUIC is UDP. Opening TCP/443 is not enough — UDP on the same port must also be reachable, or clients will try HTTP/3, fail, and silently fall back to TCP.

### `[server.websocket]`

**Experimental.** Native WebSocket termination: Rust owns the sockets, PHP runs per event via the vhost's `[server] websocket_files` entrypoint. See the [WebSockets guide](/guides/websockets/).

With `enabled = false` (the default) an upgrade request routes exactly like any other `GET`, so turning this section on is the only thing that changes upgrade routing.

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `enabled` | bool | `false` | Enable native WebSocket support. Opt-in: it changes how upgrade requests route and admits long-lived connections that outlive their HTTP request. Env override: `EPHPM_SERVER__WEBSOCKET__ENABLED`. **Startup error** when combined with `[php] mode = "worker"` (WebSocket events dispatch through the per-request path), or when `[server] websocket_files` is empty. |
| `max_connections` | usize | `10000` | Total concurrent WebSocket connections across all vhosts. `0` = unlimited. Upgrades beyond the cap get `503`. A **separate** budget from `[server.limits] max_connections`: an upgraded socket is handed to its own task and stops occupying an HTTP connection slot, so the HTTP cap cannot bound it. |
| `max_connections_per_site` | usize | `1000` | Per-vhost cap, enforced in addition to `max_connections` so one tenant cannot consume a shared node's whole budget. `0` = unlimited. Rejected upgrades get `503`. |
| `max_message_size` | usize (bytes) | `1048576` (1 MiB) | Largest inbound message (after reassembling continuation frames), and largest payload PHP may push with `ephpm_ws_send()` / `ephpm_ws_broadcast()`. Deliberately independent of `[server.request] max_body_size` — a WebSocket event's payload is bounded by this knob, not the HTTP body limit. |
| `max_frame_size` | usize (bytes) | `1048576` (1 MiB) | Largest single inbound frame. `max_message_size` bounds the reassembled total. |
| `send_queue` | usize (frames) | `64` | Depth of each connection's outbound queue. When full, the frame is **not** buffered: the send reports failure and the socket is closed with WebSocket status `1013`. A slow reader costs one connection, never the server's memory. `0` is normalized to `1` with a warning. |
| `ping_interval_secs` | u64 | `30` | Seconds between server-initiated pings. `0` disables keepalive — which also means idle connections will be dropped, since pings are what refresh `idle_timeout_secs`. |
| `idle_timeout_secs` | u64 | `120` | Seconds a connection may receive **nothing** (including a pong) before it is closed with `1001`. `0` disables the check. Keep comfortably larger than `ping_interval_secs`; a warning is logged if it is not. |

Two ceilings are fixed rather than configurable: 64 channel subscriptions per connection and 256-byte channel names. They bound what one misbehaving script can pin.

### `[[server.proxy]]` — built-in reverse proxy

An **ordered rule list**. Each rule matches on host and path and forwards a matched request to **one** upstream. Rules are tried top-to-bottom and the **first match wins**. A matched rule **short-circuits all local serving** — static files, PHP, and native WebSocket termination — so a proxied host/path belongs entirely to the backend. An empty list (the default) turns the feature off.

It is deliberately a **single-hop forwarder, not an edge load balancer**. See the [reverse-proxy guide](/guides/reverse-proxy/) for the multi-PHP-version and strangler-migration use cases.

**Precedence:** the global host-validation gates (`[server.request] trusted_hosts`) and the `[server.security]` hidden-file / `blocked_paths` gates run **before** the proxy match, so an operator's blocks still apply to proxied paths — a proxy rule can never be used to bypass them.

```toml
# Route pr-A's host to the PHP 8.4 backend, pr-B's to the 8.5 backend.
[[server.proxy]]
host = "pr-a.preview.example.com"
upstream = "http://127.0.0.1:9084"

[[server.proxy]]
host = "pr-b.preview.example.com"
upstream = "http://127.0.0.1:9085"

# Strangler migration: send /api to a legacy backend, keep the rest local.
[[server.proxy]]
path = "/api"
upstream = "http://127.0.0.1:8000"
```

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `host` | string | *(any)* | Host matcher. `"app.example.com"` = exact (case-insensitive; port/trailing-dot ignored); `"*.example.com"` = wildcard over exactly one leftmost label; `".example.com"` = suffix matching the apex and any subdomain; `"*"` or omitted = any host. A non-leftmost `*` is a **startup error**. |
| `path` | string | `"/"` | Path matcher. A **segment-aware prefix** by default (`/api` matches `/api`, `/api/`, `/api/x` but not `/apiary`); `/` matches every path. Must begin with `/`. |
| `path_exact` | bool | `false` | When `true`, `path` must equal the request path exactly rather than being a prefix. |
| `upstream` | string | *(required)* | `http://host[:port]` — scheme + authority only. `https://` upstreams and any path/query/fragment are **startup errors in v1** (see below). |
| `connect_timeout_secs` | u64 | `5` | TCP connect deadline to the upstream. A matched but unreachable upstream returns `502 Bad Gateway` within this bound rather than hanging. `0` = OS default. |
| `read_timeout_secs` | u64 | `60` | Time to receive the upstream **response head** (time-to-first-byte). Deliberately does **not** bound the streamed response body, so SSE and long downloads are not cut off. `0` disables the head-read deadline. |

**Streaming and WebSockets.** Both directions stream unbuffered (uploads, SSE, large downloads). An RFC 6455 WebSocket **upgrade** on a matched rule is tunnelled to the upstream (raw byte passthrough), distinct from the native WebSocket *termination* of `[server.websocket]`.

**Forwarded headers.** The original `Host` is preserved. `X-Forwarded-For` is set to the resolved client IP (the inbound proxy chain has already been collapsed to that IP by `[server.security] trusted_proxies`), `X-Forwarded-Proto` to the client-facing scheme, and `X-Forwarded-Host` to the original `Host`. Hop-by-hop headers are stripped in both directions, together with any header the message's own `Connection` field names. Requests with ambiguous framing are refused with `400` before they reach the proxy (see [HTTP request framing](/architecture/security/#http-request-framing-request-smuggling)).

**Not in v1 (documented as out of scope):** load balancing, multiple upstreams per route, health checks, retries, circuit breaking, dynamic upstreams, response-body/redirect rewriting, canary/percentage routing — and, specifically, **`https://` upstreams** (terminate TLS at this instance and proxy plaintext to a loopback backend) and **request-path rewriting** (the original request path is forwarded unchanged; there is no prefix strip/prepend). These are v2+.

```toml
[server.tls]
cert = "/etc/ephpm/fullchain.pem"
key  = "/etc/ephpm/privkey.pem"

[server.http3]
enabled = true          # binds UDP on the HTTPS address
alt_svc_max_age = 86400
```

## `[php]`

> **Upgrading to v0.13.1 — `memory_limit` changes.** An explicit
> `[php] memory_limit` is now honoured in `ephpm serve` (configs that say
> `"128M"`, including old `ephpm install` / Windows service configs, now really
> get 128M per request instead of the autotuned value). A script's raise above
> `memory_limit_max` — default: the starting `memory_limit` — is refused, so
> WordPress admin's raise to `256M` fails under `memory_limit = "128M"`; set
> `memory_limit_max = "512M"` to allow it. The autotuned limit is capped at
> `1024M`. Each refused raise logs one WARN. See
> [Upgrading → v0.13.1](/upgrading/#v0131).

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `max_execution_time` | u32 (sec) | `30` | PHP `max_execution_time` per request (`0` = unlimited). Natively enforced on Linux ZTS builds (per-thread execution timers): exceeding it raises the catchable "Maximum execution time exceeded" fatal (HTTP 500, shutdown functions run, output flushed), is wall-clock (`sleep()` counts), and is overridable at runtime with `set_time_limit()`. `[server.timeouts] request` is the outer hard 504 backstop — keep this below it. Not natively enforced on macOS/Windows (no per-thread timers); there the request timeout is the only ceiling. |
| `memory_limit` | string | (unset → derived in serve, `128M` in dev) | Per-request PHP `memory_limit` (PHP quantity syntax: `"256M"`, `"1G"`, `"-1"`). When set it is used as written in **every** mode, including `ephpm serve`, where it wins over the [auto-derived](#resource-aware-autotuning) value. Same setting as `php_memory_limit`, which wins if both are set. Through v0.13.0 an explicit value was silently replaced by the derived one in serve mode on Linux and Windows. Scripts can lower it and raise it again up to `memory_limit_max`. |
| `memory_limit_max` | string | (unset → the `memory_limit` PHP started with) | Ceiling on a script raising `memory_limit` at runtime. `ini_set('memory_limit', …)` above it — including `-1` — returns `false`, leaves the value unchanged and logs a WARN (`ePHPm refused memory_limit=…`); lowering, and raising back up to the ceiling, work as usual. Also bounds the per-request INI channel ePHPm uses for per-site settings. Startup values (`ini_file`, `ini_overrides`, the generated php.ini) are not bounded, but a startup `memory_limit` above an explicit ceiling — or an explicit `memory_limit` above it — is a startup error; a derived `memory_limit` is lowered to it. Unset, scripts can never raise `memory_limit` above what the operator configured, which keeps [PHP's hard memory limit](#phps-hard-memory-limit) (a percentage of `memory_limit`) meaningful. Set it above `memory_limit` to give apps headroom (WordPress raises admin requests to `256M`; with the ceiling below that, its `ini_set` is refused and the request continues at the lower limit), or `"-1"` for no ceiling (startup then WARNs). Same quantity syntax, parsed strictly (`"512MB"` is rejected). Not applied by `ephpm php`. Independent of PHP 8.5's own `max_memory_limit` directive, which clamps a raise with a warning instead of refusing it. Startup logs the effective limit and ceiling at INFO. Env: `EPHPM_PHP__MEMORY_LIMIT_MAX`. |
| `opcache_validate_timestamps` | bool | (mode default) | Override `opcache.validate_timestamps`. Unset resolves per mode: **off** (`0`) under `ephpm serve` (trust the cache — refresh code with `ephpm deploy` / `ephpm cache reset`), **on** (`1`) under `ephpm dev` (instant edit-refresh). Set `true`/`false` to force a value in either mode. See the [deploy guide](/guides/opcache-cluster-invalidation/) for the deploys-are-events contract. |
| `opcache_revalidate_freq` | u32 (sec) | (none → PHP default `2`) | Override `opcache.revalidate_freq`. Only meaningful when timestamp validation is on: how often (at most) the engine re-`stat()`s a cached script. Raising it (e.g. `60`) cuts `stat()` traffic on overlay/network filesystems at the cost of slower edit pickup. Ignored when validation is off. |
| `opcache_memory_consumption` | u32 (MB) | (auto-derived) | Override `opcache.memory_consumption`. Unset → auto-derived in serve mode (~18% of the detected memory budget, clamped `[64, 512]` MB on Linux/macOS and `[64, 256]` MB on Windows); dev keeps PHP's 128 MB. An explicit value is honoured on every platform. See [Resource-aware autotuning](#resource-aware-autotuning). |
| `opcache_interned_strings_buffer` | u32 (MB) | (auto-derived) | Override `opcache.interned_strings_buffer`. Unset → auto-derived (~1 MB per 16 MB of opcache SHM, clamped `[8, 64]` MB) in serve mode; PHP default in dev. |
| `opcache_jit_buffer_size` | u32 (MB) | (auto-derived) | Override `opcache.jit_buffer_size`. Unset → auto-sized (~1/64 of memory, clamped `[32, 64]` MB) in serve mode. Whether the JIT *uses* the buffer is governed by `opcache_jit` (below). When the JIT is on and no size was derived (dev mode), the same derivation is forced so an enabled JIT is never silently bufferless. An explicit `0` is respected — and warned about — because it makes the JIT inert. |
| `opcache_jit` | string | unset (→ `disable` in every mode — see [OPcache JIT](#opcache-jit)) | `opcache.jit` mode: `"tracing"`, `"function"`, or `"disable"` (anything else is a startup error; raw CRTO digits are deliberately not accepted — use `ini_overrides` if you truly need them). Set explicitly, it wins in **every** mode. **Unset, the JIT is off (`disable`) in every mode**, for a different reason in each: single-site serve (an unfixed upstream tracing-JIT defect crashes the process), multi-tenant serve (`sites_dir` set — per-vhost invalidation never reclaims JIT buffer), worker mode (not positively verified against the persistent-worker lifecycle), and dev (no `opcache.jit` line is emitted). Startup always logs the effective state and why. Env: `EPHPM_PHP__OPCACHE_JIT=disable`. |
| `opcache_max_accelerated_files` | u32 | `20000` (serve) | Override `opcache.max_accelerated_files`. A generous **fixed** default in serve mode (PHP default in dev). Deliberately *not* derived from memory — the right value is shaped by how many `.php` files the app has, not the machine size. |
| `php_memory_limit` | string | (auto-derived) | The same setting as `memory_limit` (kept for existing configs); wins if both are set. With neither set, serve mode derives `(memory_budget − opcache_shm − ~64 MB overhead) / concurrency`, clamped to `[128, 1024]` MB and to an explicit `memory_limit_max`; with no detectable memory budget it uses `128M`. Dev uses `128M`. |
| `realpath_cache_size` | string | `16M` (serve) | Override `realpath_cache_size`. Serve uses `16M` (vs PHP's `256K`) to cut `realpath()`/`stat()` traffic on deep autoload trees; dev keeps the PHP default so new files resolve instantly. |
| `realpath_cache_ttl` | u32 (sec) | `600` (serve) | Override `realpath_cache_ttl`. Serve uses `600` (vs PHP's `120`); dev keeps the PHP default. |
| `zend_assertions` | i8 | `-1` (serve) / `1` (dev) | Override `zend.assertions`. Serve uses `-1` (assertions compiled out — zero runtime cost, production-recommended); dev uses `1` (assertions active). Set `-1`/`0`/`1` to pin. |
| `ini_file` | path | (none) | Custom `php.ini` loaded before `ini_overrides`. |
| `ini_overrides` | array of `[string, string]` | `[]` | INI directives applied after `ini_file`. Server-wide: there is no per-site INI setting. ePHPm seeds mode-dependent error defaults **before** `ini_file`/`ini_overrides` (either one can override them): under `ephpm serve`, `display_errors=Off`, `display_startup_errors=Off`, `log_errors=On`, so PHP warnings/notices/fatals — which quote the script's absolute filesystem path — never render into an HTTP response and instead appear in ePHPm's own log on the `php` target (fatal/parse → ERROR, warning → WARN, notice/deprecated → INFO), unless you configure an `error_log` file; under `ephpm dev` / bare `ephpm`, `display_errors=On` (plus `log_errors=On`). Worker mode follows the same defaults, so worker boot fatals always reach the log. Through v0.11.3, ePHPm set no `display_errors` line and PHP's compiled-in `display_errors=1` applied in every mode — set `[["display_errors", "On"]]` to restore it. `ephpm php` is unaffected (php-cli defaults). |
| `extensions` | array of string | `[]` | Shared PHP extensions loaded at startup as `extension=` lines in the generated php.ini, emitted **before** `ini_file`/`ini_overrides`. Bare names (`"redis"`) use PHP's `extension_dir` search; paths load verbatim (values are written double-quoted with `\`, `"` and `$` escaped, so PHP reads them back literally). A library that exports `zend_extension_entry` and `extension_version_info` (a **Zend extension** — Xdebug, OPcache-style) is detected by inspecting the file and emitted as `zend_extension=` instead, with a relative path made absolute against the working directory (PHP resolves a relative `zend_extension` against `extension_dir`); bare names are inspected only when `extension_dir` is known (an `ini_overrides` entry, else the compiled-in default). Must match the embedded PHP's ABI: same PHP minor, ZTS (every platform, Windows included), glibc on Linux — PHP reports a mismatch at startup. Note distro/[Sury](https://deb.sury.org/) extension packages are NTS-only (no ZTS variants as of July 2026) — on Linux, compile the extension for ZTS (phpize/gcc against matching ZTS headers). On Windows only the shared-engine build (`--variant shared`) can load extension DLLs; the default static Windows build refuses a non-empty `extensions` at startup. Empty entries fail validation. See the [PHP Extensions guide](/guides/php-extensions/). |
| `mode` | enum | `"per_request"` | Request-execution model. `"per_request"` (default) = php-fpm-shaped: full `php_request_startup`/`shutdown` per request on ePHPm's dedicated PHP thread pool. `"worker"` = persistent worker mode: boot the framework once per worker, loop over requests (Octane/RoadRunner model); worker-only knobs live in [`[php.worker]`](#phpworker). Any other value — including the pre-v0.9.0 `"fpm"` — is a **startup error naming the key**, never a silent fallback. Env: `EPHPM_PHP__MODE=worker`. |
| `concurrency` | usize | `0` (derive) | Max PHP requests executing concurrently — the execution-pool size in **both** modes (per-request thread pool / persistent worker pool). `0` derives it: from the cgroup CPU quota when running under one (Linux), otherwise from host parallelism — clamped `[2, 32]` on **both** paths. The floor is 2, never 1: a 1-thread pool deadlocks a PHP loopback subrequest (a script HTTP-requesting its own server holds the only thread while waiting for a response that needs that thread — #461), and `--cpus 1` is a common container shape. An explicit value is used as-is, including `1`. The pool is separate from tokio's blocking pool, so capping PHP never caps static-file serving. Startup logs the effective value and its source at INFO. Env: `EPHPM_PHP__CONCURRENCY=8`. |
| `queue_depth` | usize | `0` (= `concurrency`) | Dispatch-queue depth in front of the execution pool (both modes). A full queue applies backpressure (`overload = "wait"`) or sheds 503 (`overload = "shed"`); a starved queue becomes a 504 via the request timeout. Named `queue_depth`, not `backlog` — `backlog` collides with the TCP listen backlog an operator may also be tuning. Env: `EPHPM_PHP__QUEUE_DEPTH=64`. |
| `crash_containment` | bool | `false` | **Experimental. Per-request mode only. Linux/macOS only** — Windows has no stack-overflow containment (the mechanism is POSIX-signal based; Windows raises SEH exceptions), so there the knob is ignored and startup logs a WARN. Contain a PHP C-stack overflow **from a deep object-graph free** instead of letting its `SIGSEGV` abort the whole process. (Runaway *recursion* does not need this: PHP's own C-stack guard catches it at the VM's call checkpoints and raises the catchable `Error: Maximum call stack size ... reached`, which is a plain `500` on every platform and in every mode. A destructor cascade passes no such checkpoint, which is what this knob is for.) The offending request is answered `500` and the pool thread that ran it is retired and replaced. **Only stack-overflow faults are contained** — heap corruption and wild writes produce the same signal but may already have damaged shared memory, so they still die with the usual fatal-signal diagnostic. Costs: each contained crash abandons the poisoned thread's PHP context — a leak that **plateaus** on PHP ≤ 8.5 (the engine reclaims the abandoned heap when a replacement thread reuses the OS thread) but **grows with the crash count on PHP 8.6+** (8.6 moved the memory-manager globals to native `__thread` storage, so that reuse no longer reclaims the heap) — and once any crash has been contained the process skips PHP module shutdown at exit. Set in worker mode it changes nothing and startup logs a WARN. Not to be confused with PHP's **hard memory limit** exit, which ePHPm contains on Linux whatever this knob says, in both modes — see [PHP's hard memory limit](#phps-hard-memory-limit). Env: `EPHPM_PHP__CRASH_CONTAINMENT=true`. |
| `overload` | string | unset (`"wait"`; `"shed"` under `[server] preview`) | What a PHP request does when no execution slot is free. `"wait"` queues and waits — historical behaviour, where the outer `[server.timeouts] request` deadline is the only bound. `"shed"` answers `503 Service Unavailable` + `Retry-After: 1` once the request has waited `shed_after_ms`, turning overload into fast, countable errors instead of client timeouts. **Unset is not the same as `"wait"`**: it resolves to `"shed"` under `[server] preview = true` (set `"wait"` explicitly to opt out). What it bounds is the dispatch queue (`queue_depth`), which always exists, so shedding works out of the box. Startup logs which policy is in force and where it came from. Ignored in worker mode (startup WARNs). Shed responses are counted by `ephpm_php_shed_total`. An unknown value is a startup error. Env: `EPHPM_PHP__OVERLOAD=shed`. |
| `shed_after_ms` | u64 (ms) | `0` | How long a request may wait for a PHP execution slot before `overload = "shed"` rejects it. `0` = do not wait at all — take a free slot if there is one, otherwise shed immediately (the dispatch queue, `queue_depth` slots, is already the buffer). Raise it to absorb bursts before shedding. Inert when the policy is `"wait"`. Env: `EPHPM_PHP__SHED_AFTER_MS=250`. |
| `admission` | string | `"fifo"` | Dispatch-admission policy for the bounded queues in front of PHP execution — the per-request pool and the worker pool. `"fifo"` (**default**) admits waiters in strict arrival order via a FIFO-fair semaphore — removes the multi-lap starvation tail (worker-mode P99 280 ms → 58 ms at unchanged throughput, issue #442). `"barge"` restores the pre-fix racing admission (wait in the bounded channel's own `send()`, where a fresh request can steal a freed slot ahead of parked waiters) — work-conserving but unfair; operator escape hatch. An unknown value is a startup error. Startup logs the effective policy on the pool-started line. Env: `EPHPM_PHP__ADMISSION=barge`. |
| `per_site_max_concurrency` | usize | `0` (derive) | **Multi-tenant, per-request mode only.** Default per-site PHP concurrency **ceiling** — the most in-flight pool requests any one virtual host may hold at once, so one tenant's slow requests (`sleep()`, a slow upstream) cannot park every pool thread and starve its neighbours (red-team finding **F-DoS-1**). The slot is charged to the PHP thread for the whole request (so a 504'd `sleep()` keeps counting until its thread finishes), and the cap is **work-conserving**: a lone busy site may borrow idle capacity and exceed this value when nothing else is running, held back to it only when the box is saturated. `0` (**default**) divides the pool equally among the configured vhosts — `ceil(concurrency / known_sites)`, floored at `2` (so a tenant owning several vhosts cannot default its way to the whole box; for one or two vhosts it is half the pool); a non-zero value is used as-is, clamped to the pool size. The vhost count is read once at startup, so a site added later uses the startup-derived ceiling (it only shrinks as the count grows) — restart, or set this explicitly, after growing the fleet substantially. A per-site [`[limits] max_concurrency`](#per-site-override-files-site_overrides_dir) override replaces it for one vhost. Keep it `>= 2` where PHP loopback subrequests are used (#461). Single-site and worker deployments ignore it (startup WARNs if set). Env: `EPHPM_PHP__PER_SITE_MAX_CONCURRENCY=8`. |
| `per_site_reserved` | usize | `0` | **Multi-tenant, per-request mode only.** Default per-site PHP concurrency **reservation** — idle execution slots other tenants may **not** borrow, held available for a site (**F-DoS-1**). **Honest scope:** it stops *other* tenants borrowing into the last `reserved` idle slots; it does **not** guarantee a thread when the sum of all sites' ceilings already exceeds the pool (a strict guarantee needs pool-side priority, which is planned). Clamped to `max_concurrency` (a reservation above the explicit ceiling is a startup error). Setting it globally reserves slots for *every* tenant (rarely wanted, oversubscribes a busy box); the normal use is a per-site [`[limits] reserved_concurrency`](#per-site-override-files-site_overrides_dir) override on a VIP vhost, leaving this `0`. Env: `EPHPM_PHP__PER_SITE_RESERVED=2`. |
| `scrub_environment` | bool | `true` | Scrub the process environment before PHP starts, so a tenant's PHP cannot read the operator's secrets through `getenv()` / `$_ENV` / `phpinfo()` (all three read libc's `environ`). On by default: ePHPm clears every variable not on `env_allowlist` (and not on its small internal keep-set) once, on the single-threaded startup path, before `php_embed_init()` and before any PHP pool thread exists — so the superglobals are clean at the source. Secrets ePHPm itself consumes are already captured first (figment reads the `EPHPM_*` config at load; `AWS_*` are cached just before the scrub), so the scrub never breaks the server. **Cannot be disabled under `[server] sites_dir`** (multi-tenant): `false` there is a startup error, because it would expose `[kv] secret` / `[cluster] secret` / `AWS_*` to every tenant. In a single-site deployment it may be set to `false` as an opt-out for an app that reads its own secrets from `getenv()` (prefer widening `env_allowlist`). See the [multi-tenant hardening guide](/guides/multi-tenant-hardening/#environment-scrubbing-finding-f1). Env: `EPHPM_PHP__SCRUB_ENVIRONMENT=false`. |
| `env_allowlist` | array of string | `["PATH", "TZ", "LANG", "LC_*"]` | Environment variable names a tenant's PHP may still see after the scrub (`scrub_environment`). Each entry is an exact, case-sensitive name or — ending in `*` — a prefix glob (`LC_*` matches `LC_ALL`, `LC_TIME`, …); a bare `*` keeps everything. The default is the four safe locale/path families, none of which can carry a secret. Widen it to the exact variables an app legitimately reads from `getenv()` / `$_ENV` (e.g. `["PATH", "TZ", "LANG", "LC_*", "APP_ENV", "AWS_REGION"]`); **never add a secret here**. ePHPm's own operational variables (the PHP-pool dispatch tuning, `EPHPM_MIDDLEWARE_DIR`, `OTEL_*`, the Rust/tokio runtime vars) and any middleware `env:NAME` reference are kept automatically and need not be listed. Ignored when `scrub_environment = false`. Not expressible as an env override (it is a list) — set it in the TOML config. |

### PHP's hard memory limit

Applies to PHP 8.3.36, 8.4.27, 8.5.12, 8.6.0 and later (the fix for
CVE-2026-109618/109619). Older SDKs keep the old behaviour: exceeding
`memory_limit` is an immediate fatal error and a `500`.

From those versions on, `memory_limit` is a *soft* limit. Going over it queues
an out-of-memory error that PHP raises at the script's next VM instruction, so
a single internal function call (decompressing, formatting or copying a large
string, for example) can allocate well past `memory_limit` before the script is
stopped. A second, **hard** limit bounds that overshoot:

| Directive | Default | Meaning |
|-----------|---------|---------|
| `memory_hard_limit_percent` | `-1` | Hard limit as a percentage of `memory_limit` (`>= 100`). `-1` means 200%, or `memory_limit` + 1 GB when `memory_limit` is above 1 GB. |

An allocation that cannot fail gracefully and would cross the hard limit makes
PHP print `Hard memory limit of N bytes exhausted ...` to stderr and call
`_exit(137)`. php-fpm loses one worker process that way. ePHPm runs every
request, and every tenant, on threads of **one** process, so what happens next
depends on the platform (startup logs which applies: an INFO line where it is
contained, a WARN where it is not):

- **Linux** (every shipped Linux binary): contained. The binary is linked with
  `-Wl,--wrap=_exit`, and an exit with status 137 from a PHP request thread is
  turned back into a failed request. The request is answered `500`, the
  thread that ran it is retired without PHP teardown, its PHP memory is freed,
  and a replacement thread (per-request mode) or worker (worker mode) takes
  its place. This does not depend on `crash_containment`, which is about
  C-stack overflows. Each event is logged at ERROR (`hit the hard memory
  limit`) after PHP's own stderr line, and counted in
  `ephpm_fpm_pool_contained_crashes_total` (per-request mode) or
  `ephpm_worker_recycles_total{reason="contained"}` (worker mode).
- **macOS and Windows**: **not contained.** Neither linker can wrap `_exit`, so
  a request that crosses the hard limit ends the whole ePHPm process with exit
  status 137. Run these platforms under a supervisor that restarts the process
  (launchd `KeepAlive`, the Windows service's recovery actions), and do not use
  them to host code you do not trust.

What containment does not undo, on Linux: files, sockets and `flock()` locks the
request still held are not closed (closing them would mean running the PHP
teardown that containment skips), and once any thread has been retired this
way the process skips PHP module shutdown when it exits. In per-request mode,
replacing a retired thread is rate-limited (up to 500 ms) the same way it is
after a contained stack overflow. `ephpm php` (the CLI) is not covered: there
the hard limit ends the CLI process, like `php` does.

Sizing guidance:

- **Budget host memory against the hard limit, not `memory_limit`.** One
  request can reach roughly the hard limit before it is stopped. With the
  default that is 2 × `memory_limit` (or `memory_limit` + 1 GB above 1 GB), so
  `concurrency` × that figure is the worst case. Serve-mode autotuning derives
  `memory_limit` from the memory budget (see [Resource-aware
  autotuning](#resource-aware-autotuning)); when you size by hand, keep
  `concurrency × hard limit` within what the host or container can give PHP,
  or the kernel's OOM killer ends the process instead.
- `memory_hard_limit_percent` moves the cliff, it does not remove it. Raising
  it makes hard-limit exits rarer at the cost of a higher worst-case peak per
  request. Lowering it towards `100` stops overshooting requests sooner, and on
  Linux that only ever costs the request. Set it server-wide with
  `ini_overrides = [["memory_hard_limit_percent", "150"]]`.
- Only operators set `memory_hard_limit_percent`. Upstream registers it
  `PHP_INI_ALL`; ePHPm lowers it to system-only at startup, so `ini_set()` and
  `ini_restore()` on it return `false` and leave the value unchanged, while
  `[php] ini_file` and `[php] ini_overrides` still apply. Both are
  server-wide: there is no per-site INI setting (a [per-site override
  file](#per-site-override-files-site_overrides_dir) accepts only
  `document_root`, `auto_prepend_file` and `[preview_auth]`), so every site on a
  server shares one `memory_hard_limit_percent`. The CLI (`ephpm php`) keeps
  the upstream behaviour.
- `memory_limit` stays `PHP_INI_ALL` as upstream ships it (applications
  legitimately lower and raise it), but a raise is bounded by
  [`memory_limit_max`](#php), which defaults to the `memory_limit` PHP started
  with. So a script cannot lift its soft limit — and with it the hard limit,
  which is a percentage of it — above what the operator configured;
  `ini_set('memory_limit', '-1')` returns `false`. Through v0.13.0 there was no
  ceiling, and a tenant could raise `memory_limit` to `-1` and allocate until
  the host ran out. A tenant can still reach the hard limit on purpose with one
  large allocation; on Linux that costs only its own request.

### Where PHP errors go

ePHPm writes mode-dependent error defaults at the top of the php.ini it
generates, so `[php] ini_file` and `[php] ini_overrides` both win over them
(there is no per-site INI setting):

| Mode | `display_errors` | `display_startup_errors` | `log_errors` |
|------|------------------|--------------------------|--------------|
| `ephpm serve` | `Off` | `Off` | `On` |
| `ephpm dev` / bare `ephpm` | `On` | `On` | `On` |

Worker mode gets the same defaults as per-request mode. Under `ephpm serve`,
warnings, notices and fatal errors (which quote the script's full filesystem
path) never reach the HTTP response. With no `error_log` file configured, each
one appears in ePHPm's own log on the `php` target, for example
`WARN php: PHP Warning:  Undefined variable $x in /var/www/app/index.php on line 3`.
Fatal and parse errors log at ERROR, warnings at WARN, notices and deprecations
at INFO, and userland `error_log()` lines at WARN. If you set an `error_log`
file, PHP writes there instead. `ephpm php` keeps php-cli's defaults.

To show errors in responses under `serve` (for example on a staging host):

```toml
[php]
ini_overrides = [["display_errors", "On"]]
```

or, from the environment, `EPHPM_PHP__INI_OVERRIDES='[["display_errors","On"]]'`. Check the effective value with `ini_get('display_errors')` from a request.

Through v0.11.3, ePHPm set no `display_errors` line, so PHP's compiled-in
`display_errors=1` applied in every mode (`serve` included), and outside worker
mode `log_errors` stayed at `0`.

### `[php.worker]`

Worker-mode configuration — every knob here applies only when `[php] mode = "worker"`. The shared scheduling knobs (`concurrency`, `queue_depth`, `admission`, `overload`, `shed_after_ms`) stay on `[php]` because they bound both modes. An unknown key under `[php.worker]` — including a pre-rename top-level name like `worker_count` — fails startup naming the key.

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `script` | path | (none) | Worker entrypoint, relative to `document_root`. **Required** when `mode = "worker"`; config load hard-errors if absent or not a file under `document_root`. Env: `EPHPM_PHP__WORKER__SCRIPT=worker.php`. |
| `max_requests` | u64 | `10000` | Recycle a worker after N requests — pure leak guard for the framework kernel. For a leak-free loop, recycling is pure overhead (framework re-boot cost); prefer `0` when you trust your kernel. Each recycle is logged at debug (worker id, requests served, uptime). |
| `boot_timeout` | u64 (sec) | `30` | Seconds a worker gets to boot and reach its first `take_request()`. A boot still running when this expires is logged as an error and counted in `ephpm_worker_boot_timeouts_total`; the thread is not killed and still becomes ready if the boot completes. (A boot that *fails* — the script exits before its first `take_request()` — is counted as a boot failure and respawned with backoff, independent of this timeout.) |
| `populate_superglobals` | bool | `false` | Populate native `$_GET`, `$_COOKIE` and `$_SERVER` per request. `$_POST` and `$_FILES` are **not** populated: PHP's form/multipart parser does not run per worker iteration, so read the body from the request `Envelope` (`rawBody()` / `bodyStream()`; `parsedBody()` is always `null`) and parse it in the adapter. Off for Octane/PSR-15 (they build their own request); on for the WordPress adapter. |
| `stream_threshold` | u64 (bytes) | `1048576` (1 MiB) | Request-body size at/above which the body **streams** into the worker in fixed-size chunks instead of buffering whole (Phase 3). Requests with a `Content-Length` at/above this — or with no `Content-Length` (chunked) — flow through `Envelope::bodyStream()` with flat worker memory (a multi-GB upload never materializes in RAM). Smaller bodies stay buffered, and over HTTP/1.1 and HTTP/2 a request with no body at all (a GET with neither `Content-Length` nor `Transfer-Encoding`) is buffered as an empty body. HTTP/3 request bodies carry no length hint, so there a request without `Content-Length` follows the unknown-length (streaming) rule. |
| `debug_workers` | usize | `1` | Cap on concurrent **Xdebug step-debugging requests** (the "debug lane"); `0` disables it. Only in force when the xdebug extension is loaded with `xdebug.mode` including `debug` (and `start_with_request` not `no`) — otherwise inert, and startup logs why. A request Xdebug would start a session for runs on a fresh one-request worker thread (framework boot inside the session; the thread retires after the response, ending the session) while every other request stays on the warm pool. Separate from `concurrency`. Beyond the cap a triggered request **waits** for a slot (bounded by `[server.timeouts] request`, and at most `16 × debug_workers` may wait — further ones get 503); an abandoned request (504 / client disconnect) frees its slot at once while its thread stays paused in the debugger; at most `2 × debug_workers` debug threads may be alive, beyond which a triggered request gets 503. Linux only today. See [Debugging with Xdebug](/guides/xdebug/). |

> **Worker mode is not supported with `[server] sites_dir`** (multi-tenant vhosting) in Phase 1 — config load hard-errors. Worker mode boots one framework per worker; per-host worker pools are a later phase.

### Migration from the pre-v0.9.0 `[php]` keys

The v0.9.0 rename removed the `spawn_blocking` execution engine (the dedicated pool is the only per-request engine) and collapsed/renamed the concurrency knobs. **Every old key is a startup error naming the key** — an old config fails fast rather than silently dropping your concurrency cap. The mapping:

| Old key | New key | Notes |
|---------|---------|-------|
| `mode = "fpm"` | `mode = "per_request"` | Same behaviour; renamed because ePHPm is not php-fpm and the old name invited `pm.*` expectations. `mode` is now an enum — a typo is a startup error. |
| `fpm_engine` | *(removed)* | The dedicated pool is the only engine. Delete the key. |
| `workers` | `concurrency` | The `spawn_blocking` semaphore this capped is gone; `concurrency` is the pool size and the cap. `workers = 0` meant *unlimited*; `concurrency = 0` means *derived* (clamped `[2, 32]`) — an unbounded PHP concurrency setting no longer exists. |
| `worker_count` | `concurrency` | Collapsed into the one knob; it sizes the worker pool in worker mode exactly as before. |
| `worker_backlog` | `queue_depth` | Same semantics, both modes. |
| `overload_policy` | `overload` | Same values (`"wait"`/`"shed"`) and preview-preset behaviour. |
| `worker_script` | `[php.worker] script` | Moved into the subsection. |
| `worker_max_requests` | `[php.worker] max_requests` | Moved. |
| `worker_boot_timeout` | `[php.worker] boot_timeout` | Moved. |
| `worker_populate_superglobals` | `[php.worker] populate_superglobals` | Moved. |
| `worker_stream_threshold` | `[php.worker] stream_threshold` | Moved. |

Also new in v0.9.0: the derived `concurrency` clamps to a floor of **2 on the cgroup-quota path too** (#461) — a `--cpus 1` container used to derive a 1-thread pool, which deadlocks a PHP loopback subrequest. Startup logs an INFO line when the clamp raises the derived value; set `concurrency = 1` explicitly to override.

### Resource-aware autotuning

On boot, `ephpm serve` detects the container's CPU and memory limits (cgroup-aware) and derives a tuned set of PHP/OPcache ini defaults sized to the box it is actually running on. This is the *deploys-are-events, right-size-the-runtime* story: you ship the same image to a 320 MiB / 0.25-CPU pod and a 4 GiB / 4-CPU node, and each one sizes OPcache, the per-request memory limit, interned-string and JIT buffers, and the realpath cache to fit — without a per-environment config file.

**Detection (Linux):**

1. **CPU quota** — cgroup v2 `cpu.max`, else v1 `cpu.cfs_quota_us`/`cpu.cfs_period_us`. `None` when unlimited. (Already drives `concurrency`.)
2. **Memory budget** — cgroup v2 `/sys/fs/cgroup/memory.max`, else v1 `memory.limit_in_bytes`; `"max"`/the unlimited sentinel means no limit, in which case ePHPm falls back to total system memory (`/proc/meminfo` `MemTotal`). No new crate — it reads the same cgroupfs/`/proc` files as the CPU path.

**Detection (Windows):**

1. **CPU quota** — no cgroup equivalent is read; `concurrency` derives from host parallelism.
2. **Memory budget** — the calling process's **job-object** memory limit (`QueryInformationJobObject` with `JOBOBJECT_EXTENDED_LIMIT_INFORMATION`; the smaller of `JOB_OBJECT_LIMIT_PROCESS_MEMORY` / `JOB_OBJECT_LIMIT_JOB_MEMORY` when set), else **total physical RAM** (`GlobalMemoryStatusEx` → `ullTotalPhys`). A job limit is only used when it is strictly below physical RAM — one that isn't restricts nothing, so the physical figure is reported instead.

macOS has no memory probe: it reports `mem=unknown (unknown)` and keeps PHP defaults for memory-shaped knobs.

The source label in the startup line says which probe won — `cgroup v2`, `cgroup v1`, `job-object`, `system-total`, or `unknown`. A budget is never guessed: if every probe fails the label is `unknown` and the derivation falls back to the floors in the table below.

**Derivation (serve mode):**

| Directive | Formula | Clamp |
|-----------|---------|-------|
| `opcache.memory_consumption` | ~18% of memory budget | `[64, 512]` MB (Linux/macOS)<br>`[64, 256]` MB (Windows — see below) |
| `opcache.interned_strings_buffer` | ~1 MB per 16 MB of opcache SHM | `[8, 64]` MB |
| `opcache.jit_buffer_size` | ~1/64 of memory budget (used when the JIT is on — see [OPcache JIT](#opcache-jit)) | `[32, 64]` MB |
| `opcache.max_accelerated_files` | fixed `20000` (app-shaped, not memory-shaped) | — |
| `memory_limit` (per request) | `(budget − opcache_shm − ~64 MB overhead) / concurrency` | `[128, 1024]` MB, and at most an explicit `memory_limit_max` |
| `realpath_cache_size` | `16M` | — |
| `realpath_cache_ttl` | `600` | — |
| `zend.assertions` | `-1` (compiled out) | — |

Dev mode (`ephpm dev` / bare `ephpm`) derives none of these: it keeps PHP-friendly defaults (timestamp validation on, assertions on, loose realpath) so the edit-refresh loop stays tight.

**Resolution precedence (per directive):** explicit `[php]` value → auto-derived → PHP stock default. Pin any single knob (e.g. `opcache_memory_consumption = 256`) and the rest keep auto-tuning. `ini_overrides` still layers last as the ultimate escape hatch.

The 1024 MB cap on the derived `memory_limit` is new in v0.13.1. Before it, a large host handed every request a share of the whole machine (15.9 GB per request at `concurrency = 4` on a 64 GB host), so neither `memory_limit` nor PHP's hard limit derived from it bounded anything; a 2 MB gzip bomb inflated to 2 GiB and returned `200`. An application that genuinely needs more per request sets `memory_limit` explicitly.

**Windows: OPcache shared memory.** Two things differ on Windows, both because PHP's Windows OPcache backend is a named, pagefile-backed section object rather than an anonymous mapping:

- **The derived `opcache.memory_consumption` is capped at 256 MB**, not 512 MB. Windows charges the whole segment against the system commit limit the moment it is created — before a single script is cached — whereas the Unix mapping commits pages lazily as the cache fills. 256 MB still holds far more compiled script than WordPress-plus-plugins or a large Laravel app produces. An **explicit** `opcache_memory_consumption` is honoured as written on every platform; on Windows a value above 256 MB additionally logs a startup `WARN`, because if the reservation fails PHP aborts the process from module startup rather than starting without OPcache.
- **ePHPm sets `opcache.cache_id` to a per-process value** (`ephpm-<pid>`). PHP names its Windows SHM section from the user name, SAPI name, build id, `opcache.cache_id`, and the requested size, in a namespace shared across the session. Two ePHPm processes that compute the same name make the second one *reattach* to the first one's segment, which PHP permits only if the VM opcode handlers sit at the same address in both images — cached opcodes store absolute handler pointers. Different binaries get different ASLR image bases, so the second process would die at startup with `Opcode handlers are unusable due to ASLR`. A per-process `cache_id` gives each process its own segment, which is how ePHPm already behaves on Linux and macOS (PHP does not support cross-process reattachment there at all). Setting your own `opcache.cache_id` through `ini_overrides` overrides this.

  **Interaction with `opcache.file_cache`.** ePHPm never sets `opcache.file_cache`, but if you enable it through `ini_overrides` on Windows, be aware that PHP also keys the file cache's on-disk directory off `opcache.cache_id` (via `md5(user ‖ cache_id)`). With the per-process `ephpm-<pid>` value this hands every process a fresh file-cache directory, so the file cache is cold on every restart and orphan directories accumulate on disk unbounded. To use a persistent file cache, pin your own stable `opcache.cache_id` next to it — accepting that you re-own the ASLR-collision risk if you run two different ePHPm images on the same box. See [Getting the Most from PHP on a Windows Box](/guides/windows-performance/) for the full caveat. (Not to be confused with `[server.file_cache]`, ePHPm's in-memory static-file cache.)

**Transparency:** serve startup logs one INFO line summarizing what was detected and derived, marking any explicitly-pinned value with a `*`. Example for a 320 MiB / 0.25-CPU pod:

```
autotune (serve): cpu_quota=0.25 mem=320MiB (cgroup v2) -> concurrency=2[cgroup_quota] opcache.memory_consumption=64MB memory_limit=128M interned=8MB jit_buffer=32MB (jit=disable) max_files=20000 realpath=16M/ttl=600 validate_timestamps=0 assertions=-1
```

and for a 4 GiB / 4-CPU node:

```
autotune (serve): cpu_quota=4.00 mem=4096MiB (cgroup v2) -> concurrency=4[cgroup_quota] opcache.memory_consumption=512MB memory_limit=880M interned=32MB jit_buffer=64MB (jit=disable) max_files=20000 realpath=16M/ttl=600 validate_timestamps=0 assertions=-1
```

(The `jit=` segment shows the resolved `opcache.jit` mode. With the knob unset it reads `jit=disable` in every serve mode — see [OPcache JIT](#opcache-jit) — and an explicitly pinned mode carries the `*` marker like every other tunable. Dev mode with the knob unset shows `jit=off (php default)` — no line is emitted at all.)

### OPcache JIT

`ephpm serve` **disables the JIT by default in every mode**, for a different reason in each. In single-site serve the reason is an unfixed upstream defect in PHP's tracing JIT that kills the process (see below); this was Windows-only until the same crash was reproduced on Linux, and the default is now off on **every platform**. `[php] opcache_jit` overrides the default in any mode. A dedicated startup INFO line always states the effective JIT state and the reason (and risky explicit combinations WARN) — the state is never silent.

| Mode | `opcache_jit` unset | Why |
|------|--------------------|-----|
| Single-site serve (no `sites_dir`, `mode = "per_request"`) | **`disable`** | Upstream PHP defect, not an ePHPm one. PHP's tracing JIT resolves an opcode handler through `ZEND_FUNC_INFO(exit_info->op_array)` when it compiles a **side trace**; that `op_array` can be a heap copy (a method of a linked class the inheritance cache could not persist into SHM) which is freed at request shutdown while the parent trace's exit info lives on in SHM. Compiling the side trace in a *later* request reads a dangling pointer: `0xC0000005` on Windows, `SIGSEGV` on Unix — no PHP error, process gone, every in-flight request lost. A stock Laravel app dies after **three requests** on Windows; on Linux the same app dies at **request 2** as soon as any class links against a parent that is not in OPcache SHM, in the identical faulting frames. It reproduces on **stock `php -S`** with no ePHPm involved, on Linux and Windows alike, on both PHP 8.4.23 and 8.5.7. Tracked upstream at [php-src PR 21710](https://github.com/php/php-src/pull/21710) (open; regression from php-src PR 21368, first released in 8.4.24 / 8.5.5). PHP 8.3 predates the regression and is unaffected. |
| Multi-tenant serve (`sites_dir` set) | **`disable`** | Per-vhost deploys invalidate OPcache with `opcache_invalidate`, and invalidation **never reclaims JIT buffer** (measured: `buffer_free` is untouched). Each deploy would permanently consume buffer until the JIT silently stops compiling — no error, no log. Only a full `opcache_reset` reclaims it, and the multi-tenant hardening preset disables `opcache_reset`; a restart is the practical reset. |
| Worker mode (`mode = "worker"`) | **`disable`** | Long-lived workers are *theoretically* ideal for the JIT (compile once, stay hot — see the worker-mode design doc), but the combination has not been positively verified against the persistent-worker request lifecycle, so it stays off until it is. Opt in explicitly if your workload benefits. |
| Dev (`ephpm dev` / bare `ephpm`) | off (nothing emitted) | Dev keeps the generated ini minimal; PHP's own defaults keep the JIT off. |

Caveats, honestly stated:

- **JIT helps CPU-bound *PHP* code, not builtins or I/O.** A workload dominated by C builtins (e.g. `hash()`) measured **−17% RPS** with the JIT on — tracing overhead with nothing compilable to win back (see [benchmarking findings](/benchmarking/findings/)). Real filesystem-bound apps measure roughly flat. The `disable` knob is the benched answer for such workloads.
- **A JIT miscompile has no crash containment.** The JIT emits native code; a miscompiled trace that faults is a process-level `SIGSEGV`/access violation, and (unlike the contained PHP stack-overflow case on Linux) there is **no** containment for it — on Windows none at all. This is exactly why the escape hatch is a single trivially set knob: `opcache_jit = "disable"` (or `EPHPM_PHP__OPCACHE_JIT=disable`) and nothing else changes.
- **Forcing the tracing JIT back on** works and is the operator's call, but buys the crash described above; startup WARNs. Whether *your* app trips it depends on whether it links a class whose parent is not in OPcache SHM — an untouched Laravel skeleton on Linux served 20 000 requests clean, but an `eval()`-defined parent (mock and proxy generators do this) or an OPcache-blacklisted parent file both killed it at request 2, and a full or restarting OPcache has the same effect. If you want *some* JIT, use `opcache_jit = "function"` — the function JIT compiles whole hot functions and never builds traces, so it cannot reach the defective side-trace path (verified clean where `"tracing"` dies at 2–3). Its measured benefit on real web apps is close to zero, though; `disable` is the honest default.
- **Forcing the JIT on in multi-tenant mode** (`opcache_jit = "tracing"` with `sites_dir`) works and is the operator's call, but inherits the buffer-leak-on-deploy cost above; startup WARNs, and the `ephpm_opcache_jit_buffer_free_bytes` gauge ([metrics reference](/reference/metrics/#opcache-jit)) is the thing to watch — when it flatlines near 0, newly deployed code runs interpreted. Note the gauge samples `opcache_get_status`, which the multi-tenant hardening preset removes unless `[opcache] cluster_invalidation` keeps the OPcache API open — enable it if you want the gauge in this configuration.

## `[db]`

### `[db.mysql]` / `[db.postgres]` / `[db.tds]`

All three share the same backend config schema. Adding a `[db.mysql]` or `[db.postgres]` section enables that proxy. The TDS proxy is **not yet implemented** — a `[db.tds]` section is accepted, but startup logs a warning and skips it.

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `url` | string | (required) | Connection URL: `mysql://user:pass@host:port/db`, `postgres://...`. |
| `listen` | string | `"127.0.0.1:3306"` (mysql), `"127.0.0.1:5432"` (postgres) | TCP address PHP connects to. |
| `socket` | path | (none) | **Planned — not yet implemented.** Parsed but unused on **both** proxies: the MySQL and PostgreSQL paths each log a "Unix socket listeners are not yet supported" warning at startup and fall back to the TCP `listen` address. |
| `min_connections` | u32 | `2` | Warm pool size (idle connections kept open). |
| `max_connections` | u32 | `20` | Max total backend connections. |
| `idle_timeout` | duration string | `"300s"` | Close idle backend connections after this. |
| `max_lifetime` | duration string | `"1800s"` | Recycle connections older than this. |
| `pool_timeout` | duration string | `"5s"` | Time to wait for a connection before failing. |
| `health_check_interval` | duration string | `"30s"` | Frequency of backend health checks. |
| `inject_env` | bool | `true` | Inject `DB_CONNECTION`, `DB_HOST`, `DB_PORT`, `DB_NAME`, `DB_USER`, `DB_PASSWORD`, `DATABASE_URL` into PHP. |
| `reset_strategy` | string | `"smart"` | `"smart"` (reset after non-SELECT), `"always"`, `"never"`. Both proxies frame every session under every strategy, so [query stats](#dbanalysis) coverage does not depend on this knob on either engine. |
| `replicas.urls` | array of strings | `[]` | Read replica URLs. Reads distributed across; writes go to primary. |

> **The proxy listener is unauthenticated — keep it on loopback.**
> The proxy does not validate client credentials. The MySQL proxy reads the client handshake response and discards it; the PostgreSQL proxy answers any startup message with `AuthenticationOk`. The real credentials in `url` are used only for the proxy's own pooled connections to the backend, and are never required of the client.
>
> Binding `listen` to a non-loopback address therefore gives full read/write access to your database to any host that can reach the port. ePHPm logs a startup warning when `listen` is a non-loopback IP literal (`0.0.0.0:3306`, `10.0.0.5:3306`, …), but does **not** refuse to start — binding `0.0.0.0` inside a container that is firewalled by a network policy is a legitimate deployment. Addresses given as hostnames (`localhost:3306`, `db.internal:3306`) are not classified, because that would require a DNS lookup at startup; no warning is logged for them either way.

#### Startup: the upstream does not have to be reachable

The proxy binds `listen` at startup and reaches `url` from a background task,
retrying forever with exponential backoff (250 ms doubling to a 30 s ceiling).
A database that is slower to start than ePHPm — or that restarts later — is
picked up when it appears; no ePHPm restart is needed.

Clients that connect during the first **5 seconds** of that window queue in the
kernel accept backlog rather than getting `ECONNREFUSED`, so PHP's first
request waits a moment and then succeeds. Past 5 seconds the proxy accepts and
immediately closes each client, so callers fail fast: a client whose TCP
connect succeeded would otherwise block reading a server greeting that never
comes, and mysqlnd's read timeout is 24 hours by default — that would pin a PHP
worker until the HTTP request deadline. PHP reports the close promptly
(`Lost connection to MySQL server at 'reading initial communication packet'`).

Two things *are* fatal at startup, because both are configuration errors: a
`url` that cannot be parsed, and a `listen` address that cannot be bound.

#### Readiness and the database proxy

`/_ephpm/ready` reports **503 until every configured proxy has reached its
upstream once**. A process whose proxy has never connected cannot serve a
single query, so it must stay out of load-balancer rotation, and a rollout
containing such a pod should stall rather than replace healthy pods.

After that first success, readiness never flaps on upstream state again. This
is deliberate: gating readiness on live database reachability would fail every
replica's probe at the same instant during a shared-database outage, empty the
Service, and turn a degraded database into a total outage — including for the
static assets and non-DB routes those pods could still serve. Liveness
(`/_ephpm/health`) stays green throughout; restarting the process does not
bring a remote database back.

A post-startup outage is reported instead of routed around:
`ephpm_db_proxy_upstream_up` drops to `0`,
`ephpm_db_proxy_connect_failures_total` climbs, and the proxy logs at ERROR
(throttled to one line per minute). See
[Metrics → Database (proxy upstream health)](/reference/metrics/#database-proxy-upstream-health).

### `[db.sqlite]`

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `path` | string | `"ephpm.db"` | SQLite database file path. Used in **single-site** mode. In multi-site mode (`[server] sites_dir` set) it is ignored in favour of `dir` (see below). |
| `dir` | string | (none) | **Per-site database directory (multi-site mode).** When `[server] sites_dir` is set, each virtual host gets its **own** database file at `<dir>/<site-key>.db`, opened lazily on that site's first query. This is the tenant-isolation boundary: Turso has no per-schema ACL, so one database file per site is what keeps one tenant's SQL from reading or writing another's data (closes the cross-tenant hole of issue #274). The filename component is the **canonical site key** — the traversal-safe `[a-z0-9._-]` key that also selected the document root, i.e. `Host` normalized (port and trailing dot stripped, lowercased) with `[server] sites_domain_suffix` removed — never a raw `Host` header. One tenant therefore has exactly one database no matter which of its names a client used (issue #290). A well-formed but **unknown** host resolves to `[server] document_root` and gets *no* database context at all — `ephpm_db_*` reports `no per-site database context for this request` rather than creating a file named after the header (issue #291). **Required in per-site mode: startup fails closed if `sites_dir` is set, `[db.sqlite]` is present, and `dir` is unset** — ePHPm refuses to share one database across tenants. This applies to single-node per-site mode and, when `[db.sqlite.replication] per_site = true`, to per-site clustered mode. Ignored (with a warning) in single-site mode. In clustered mode with the default `per_site = false` there are no per-site databases and `dir` is unused. |
| `max_open_dbs` | integer | `256` | Maximum per-site databases held open at once (multi-site mode). Turso holds a file open per database (~3 fds each: `db` + `-wal` + `-shm`); when the cache is full the least-recently-used **idle** site (no in-flight request or live bridge session) is closed to make room, and a later request re-opens it. A site with a live session is never evicted, so this is a **soft** bound — size it with headroom under the process `RLIMIT_NOFILE` (`max_open_dbs × ~3 + server sockets`). |
| `engine` | string | `"turso"` | The embedded SQLite-compatible engine. **`"turso"` is the only accepted value (and the default).** ePHPm embeds the [Turso Database](https://github.com/tursodatabase/turso) engine — a Rust rewrite of SQLite (**Beta upstream**; `VACUUM` and multi-process access unsupported) — through litewire. As of v0.7.0 the rusqlite (genuine SQLite C engine) backend and the sqld sidecar were removed: legacy `engine = "sqlite"` or `engine = "rusqlite"` is now a **hard startup error** with a migration message — it fails closed, never silently falling back. See [Database engines](/architecture/database/engines/) and the [Turso engine roadmap](/roadmap/turso-engine/). |

> **Per-site isolation reaches both paths (multi-site mode).** PHP can use the native `ephpm_db_query()` / `ephpm_db_execute()` functions (see [Using the database from PHP](/guides/db-from-php/)) **or** stock `pdo_mysql`. The MySQL handshake carries no virtual-host name, so the tenant is identified by a per-site credential instead: `DB_USER` is the site key and `DB_PASSWORD` is derived per site, both injected into that site's `$_SERVER` per request, and the connection's database is fixed by the credential it authenticates with — see [Multi-tenant `pdo_mysql`](/guides/multi-tenant-pdo-mysql/). Only the MySQL frontend can do this; `hrana_listen` / `postgres_listen` / `tds_listen` are **not started** in multi-site mode. Combining multi-site with clustered replication logs a warning and shares the clustered database across tenants **unless** `[db.sqlite.replication] per_site = true` (experimental — see [`[db.sqlite.replication]`](#dbsqlitereplication-clustered-mode-only)), which keeps one replicated database per tenant. In that clustered mode **both** routes forward writes to the site's owner, so `pdo_mysql` and `ephpm_db_*` both read and write on any node — see [the owner-served write note](#dbsqlitereplication-clustered-mode-only) below.

#### `[db.sqlite.proxy]`

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `mysql_listen` | string | `"127.0.0.1:3306"` | MySQL wire protocol address (PHP connects here with `pdo_mysql`). In multi-site mode this is the single listener every tenant uses, and it **requires per-site credentials** — see the note below. |
| `hrana_listen` | string | (none) | Hrana HTTP API listener. |
| `postgres_listen` | string | (none) | PostgreSQL wire protocol listener. |
| `tds_listen` | string | (none) | TDS (SQL Server) wire protocol listener. |
| `max_connections` | integer | `0` (unlimited) | Cap on concurrent wire connections across the MySQL/PostgreSQL/TDS frontends combined. Beyond the cap, connections are refused at accept time (MySQL clients get error 1040 "Too many connections"), never queued. Each wire session holds one OS thread, so this also bounds those threads. Hrana (stateless HTTP) is not counted. This is **not** the same as `[db.mysql] max_connections`, which sizes the proxy's backend pool (default `20`) and makes callers wait up to `pool_timeout` instead of refusing them. |
| `mysql_wire_enabled` | bool | `true` | Whether to bind the per-site MySQL wire listener at all. Set `false` for **bridge-only** multi-tenant deployments where every app talks to its per-site database exclusively through the in-process `ephpm_db_*` SAPI bridge and nothing uses stock `pdo_mysql`. When `false`, ePHPm does not bind `mysql_listen` and injects no `DB_HOST`/`DB_PORT`/`DB_USER`/`DB_PASSWORD` — one fewer local attack surface. The per-site database registry and the `ephpm_db_*` bridge stay wired up, so in-process access is unaffected; only the wire frontend is skipped. Applies to the per-site (multi-tenant) listener. |

**A listener that cannot be bound stops startup.** Every listener ePHPm is going to start from this table (in multi-site mode, only `mysql_listen`) is parsed and test-bound before the server comes up. An address that is not an `IP:port`, or one already in use (for example a second ePHPm, or a real MySQL server, on `:3306`), fails startup with an error naming the key and the address. Earlier releases logged one `litewire error` line and kept serving HTTP with no database behind `pdo_mysql`. ePHPm checks each address and then releases it before litewire binds it again, so another process could still take the port in the gap between the two. That case still logs `litewire error` and does not stop startup.

> **Single-site: these listeners are unauthenticated.** litewire's MySQL, Hrana, PostgreSQL, and TDS frontends accept any client — the PostgreSQL frontend is explicitly wired to a no-op startup handler, and the others never ask for credentials. The design assumes only PHP inside this process reaches them. As with `[db.mysql]`, each of these four keys is checked at startup and a non-loopback IP literal logs a warning naming the risk; startup is not blocked. Bind loopback unless the port is firewalled from untrusted networks.
>
> **Multi-site (`[server] sites_dir` + `[db.sqlite] dir`): `mysql_listen` IS authenticated, and it is the only listener served.** Each virtual host gets its own MySQL account — `DB_USER` is the site key, `DB_PASSWORD` is `HMAC-SHA256(master secret, site key)` — and the connection's database is fixed by the credential it authenticates with. A tenant claiming another site's username without its password gets `ERROR 1698 (28000)`. `hrana_listen`, `postgres_listen`, and `tds_listen` are **not started** in this mode (they cannot bind a database per connection); configuring them logs a warning.
>
> Where the master secret comes from decides how long the passwords live:
>
> - **`[kv] secret` set:** the master secret **is** `[kv] secret`, so each site's password is stable across restarts. This is what lets [`ephpm php --site`](/reference/cli/php/) reach a running server's per-site database. The cost: **anyone who can read the config file can derive any tenant's password and connect as that tenant** (the site key is public). See [`[kv] secret`](#kv).
> - **`[kv] secret` unset:** ePHPm generates a random master secret in memory at startup. It is never written to disk or shown to PHP, the passwords **change on every restart**, and the `ephpm php --site` wire path is unavailable (it fails closed).
>
> Either way, read the credentials from `$_SERVER` rather than hard-coding them. See [Multi-tenant `pdo_mysql`](/guides/multi-tenant-pdo-mysql/) for the threat model and the failure modes.

> **The `-wal` file is checkpointed by ePHPm itself, and there is nothing to configure.** Turso 0.8.3 cannot rewind its write-ahead log while readers are active, so ePHPm runs its own checkpointing on every embedded database as a workaround until Turso's checkpoint can wait for readers. See [Engines → WAL growth under load, and the checkpoint gate](/architecture/database/engines/#wal-growth-under-load-and-the-checkpoint-gate) for how it works, and [Metrics → Embedded database (WAL checkpoint gate)](/reference/metrics/#embedded-database-wal-checkpoint-gate) to watch it.

> **Removed in v0.7.0:** the `[db.sqlite.sqld]` block (`http_listen`, `grpc_listen`, `write_permits`) is gone along with the sqld sidecar. Clustered SQLite now replicates in-process via the Turso CDC path (see `[db.sqlite.replication]` below) — there is no sqld child process, no gRPC listener, and no write-admission semaphore. A config that still sets these keys logs a deprecation warning at startup; they have no effect.

#### `[db.sqlite.replication]` (clustered mode only)

Clustered SQLite is **experimental** in v0.7.0: it uses the in-process Turso CDC replication path (`turso_cdc`) over the [cluster channel](#clusterchannel), tested on Linux/macOS. The Turso engine is Beta upstream — treat clustered mode accordingly.

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `role` | string | `"auto"` | `"auto"` (gossip-elected; clustered only when `[cluster] enabled = true`, single-node otherwise), `"primary"`, `"replica"`, or `"single"` (alias `"none"`) to force single-node even with `[cluster]` on. In `auto` the alive node whose [`node_id`](#cluster) sorts lowest becomes primary. The match is exact and case-sensitive: any other value, including a different case such as `"Primary"`, **fails startup** naming the value and the accepted ones (it used to select single-node mode silently). Check the `embedded SQLite mode selected` startup line (below) to confirm the mode. |
| `primary_grpc_url` | string | `""` | The primary's **cluster channel address** (e.g. `10.0.0.1:7948` — the channel defaults to the gossip port + 2). Set automatically in `auto` mode; required for `replica`. Replicas tail the primary's `turso_cdc` stream over this address. (The key name is retained for config compatibility; despite the name there is no gRPC — the sqld/gRPC transport was removed in v0.7.0.) |
| `max_snapshot_bytes` | u64 (bytes) | `1073741824` (1 GiB) | Largest snapshot-bootstrap payload a cold replica will accept from the primary. Used by the Turso CDC replication path. Both the length the primary advertises and the running total of received chunks are checked against it, so a peer cannot exhaust the replica's memory by claiming an absurd size or streaming without an end marker. Bootstrap fails with a message naming this knob when a legitimate dump is larger. |
| `per_site` | bool | `false` | **Replicate per-site databases across the cluster (multi-tenant clustered mode) — EXPERIMENTAL.** Only meaningful when clustered mode is active **and** `[server] sites_dir` is set. When `true`, each virtual host's database at `<dir>/<site-key>.db` replicates to every node, so any node can serve any site. Ownership of a site is chosen by **rendezvous hashing (HRW)** over the alive nodes, so a node death moves only that node's sites — each to a node already holding a warm replica. Every node must compute ownership with the same hash scheme; v0.13.0 changed it, so upgrading a per-site cluster to v0.13.0 needs a full-cluster restart, not a rolling upgrade — see [Clustering setup](/guides/clustering-setup/). When `false` (the default), a clustered + multi-site config gets **no** per-site isolation: every vhost shares the one clustered database, and startup warns. Ignored outside clustered multi-site mode. See the note below for the write path and its gap. |

> **Per-site clustered mode: writes are owner-served.** A request that lands on a node which does **not** own the site has its statements forwarded to the site's HRW owner over the cluster channel (already mutually authenticated and encrypted); the owner runs them against its local database, so the write is captured into CDC and replicates to every node. Reads and writes therefore both work on any node, and read-your-writes holds because one node serves both. Forwarding covers **both** tenant routes — the `ephpm_db_*` bridge and stock `pdo_mysql` on the multi-tenant wire listener. Two things to know: a connection is routed **once, when it is opened**, so if ownership moves while it is open the old owner refuses and the tenant sees a connection error until it reconnects (loud, rather than a write that would not replicate); and a forwarded statement's query stats are recorded on the **owner**, not on the node the request hit. `ATTACH` / `VACUUM` / path-`PRAGMA` screening is unchanged — it runs locally, before anything is forwarded. This mode is **experimental**: the Turso engine is Beta upstream, per-site CDC layers on top of it, and multi-node behaviour is unit-tested rather than validated on a live cluster.

> **Per-site clustered mode: every node that serves a site also replicates it.** A node joins a site's replication set — subscribing to that site's CDC stream and materializing a local replica — as soon as it serves the site at all, whether it owns the site or merely forwards to the owner. This is what makes the "each to a node already holding a warm replica" guarantee above true for the recommended bridge-only deployment. Through v0.8.6 only a *local database open* triggered replication, so a node whose apps used the `db-*` drop-ins exclusively (`ephpm_db_*`, never stock `pdo_mysql`) forwarded a site's traffic without ever replicating it: the tenant's data lived on exactly one node, invisibly, until that node died. Note that a site's replication set is **not** bounded by `[db.sqlite] max_open_dbs` — that knob bounds *serving* database handles, and an evicted serving handle never stops replication.

> **Per-site clustered mode: what an ownership move does to the data.** A site's owner is recomputed from live membership, so it changes whenever the cluster does — a node **joining** is enough, no failure required. When ownership moves to a node that holds none of the site's data, that node refuses the site's statements until it has pulled a snapshot. It asks every alive peer in HRW rank order, starting with the previous owner, and takes the first snapshot that contains tables, so the move takes the data with it. The site starts empty only when every alive peer answers that it holds no copy, and no sooner than 15 s after the node started. If a peer that may hold the data cannot be reached, the site stays refused (the error names the peer), and the node logs a `WARN` and retries. A peer without a copy says so and creates no database file. Two more rules bound the damage if a pull goes wrong: a node never discards data it originated in order to bootstrap from a peer, and a snapshot carrying no tables is refused outright rather than applied over live data — the node keeps serving what it has and retries. While any alive peer advertises a different ownership-hash scheme (a v0.12.x node advertises none), a v0.13.0 node serves no site as owner at all. Ownership resolution follows live membership rather than the published claim, so a claim left behind by a membership change cannot wedge a site's replication. Multi-node ownership churn has **not** been validated on a live cluster; treat it as experimental.

> **Per-site clustered mode and `/_ephpm/primary`.** There is no cluster-wide primary in this mode, so the endpoint returns `200` on every healthy node. Ownership is per tenant and a non-owner forwards its writes to the site's owner, so every node accepts writes for every site. Use round-robin routing here; the active-passive pattern applies to single-database clustered mode. See [Kubernetes → Active-passive writes](/roadmap/kubernetes/#active-passive-writes-_ephpmprimary).

> **Removed in v0.7.0:** the `cdc_experimental` opt-in flag is gone. Clustered mode always uses CDC replication now — there is no per-node flag to set. A config that still sets `cdc_experimental` logs a deprecation warning; it has no effect.

> **Unknown keys under `[db.sqlite]` are a startup error**, as they are in [every section](#unknown-keys-are-a-startup-error). It matters most here: every knob in these sections selects a *mode*, and a mis-typed or not-yet-supported mode knob is the one config error that passes every health check while running the wrong thing. Keys that were *removed* but are still honoured for upgrades (`[db.sqlite.sqld]`, `cdc_experimental`, `engine`) remain accepted and warn, as described above.
>
> To confirm which mode a node actually chose, look for the single startup line `embedded SQLite mode selected` — its `mode` field is one of `per-site-clustered`, `clustered`, `per-site`, or `single-node`.

#### `[db.sqlite.backup]`

Scheduled backups of every embedded database to S3-compatible object storage **or a local filesystem directory** (`dir`), with `ephpm db restore` to bring one back. Every `interval`, each database — the one `[db.sqlite] path` in single-node mode (site key `default`), every `<dir>/<site-key>.db` in per-site mode, open or not — is snapshotted with the engine's own `VACUUM INTO` through an in-process handle (memory-bounded in the engine as of the pinned Turso `v0.8.3-ephpm.3`: the peak does not grow with the database size — roughly `66 MiB + 2× the largest single index`, about **~100 MB per database** for typical small-index data, where stock 0.8.3 needed ~2× the file and OOM-killed large backups; never a second process on the file; see [memory headroom](#memory-headroom-when-you-turn-backups-on) and [why external SQLite tools lock a Turso file](/architecture/database/engines/#backups-and-why-external-sqlite-tools-lock-the-file)), gzipped, and uploaded as `<s3_path>/<site-key>/<YYYYMMDDTHHMMSSZ>.db.gz`. **The RPO is `interval`**: a restore loses whatever was written after the chosen snapshot. Point-in-time restore at transaction granularity is [planned — not yet implemented](/roadmap/turso-engine/#tier-1-point-in-time-restore-planned).

```toml
[db.sqlite.backup]
enabled   = true
s3_bucket = "ephpm-backups"
# dir     = "/var/backups/ephpm"      # OR a local directory instead of s3_bucket
#                                     # (set exactly one; dir needs no AWS creds)
s3_path   = "ephpm/db"        # objects land at <s3_path>/<site-key>/<utc-ts>.db.gz
interval  = "15m"             # snapshot cadence = the RPO
retention = "14d"             # older objects are deleted after each successful upload
# endpoint   = "http://minio:9000"   # S3-compatible override; default AWS S3 for `region`
# region     = "us-east-1"
# path_style = true                  # default: true when `endpoint` is set, false for AWS
```

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `enabled` | bool | `false` | Turn scheduled backups on. With `true`, **exactly one** destination (`s3_bucket` or `dir`) is required and the rest of the section is validated at startup. |
| `s3_bucket` | string | (none) | S3-compatible destination bucket (a lowercase S3 bucket name). Set **exactly one** of this or `dir` when enabled — both set is a startup error, neither is a startup error. Credentials come from the standard `AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY` (+ optional `AWS_SESSION_TOKEN`) environment variables, never from this file and never logged; **startup fails when they are unset**. Instance-profile / IRSA credential providers are not implemented. |
| `dir` | string | (none) | **Local-filesystem destination directory**, as an alternative to `s3_bucket` — objects are written under `<dir>/<s3_path>/<site-key>/<YYYYMMDDTHHMMSSZ>.db.gz`, the same key shape, atomically (temp file → fsync → rename). Needs **no** AWS credentials, and the S3 addressing knobs (`endpoint`/`region`/`path_style`) do not apply — setting `endpoint` alongside `dir` is a startup error. Use it for plain on-disk backups and for local blue-green / failover testing. `ephpm db restore --from <dir>` and `ephpm db backup list --from <dir>` read it back (and both default to the configured `dir` when `--from` is omitted). Set **exactly one** of this or `s3_bucket` when enabled. |
| `s3_path` | string | `"ephpm/db"` | Key prefix; objects are `<s3_path>/<site-key>/<YYYYMMDDTHHMMSSZ>.db.gz` (under the bucket for `s3_bucket`, or under `dir`). Leading/trailing slashes are ignored; empty puts the site directories at the destination root. |
| `interval` | string | `"15m"` | Snapshot cadence, i.e. the recovery point objective. Integer + `ms`, `s`, `m`, `h` or `d`; `"0"` is a startup error (`enabled` is the switch). The first backup runs one interval after startup. A tick that takes longer than the interval is logged at `WARN` and the next tick starts when it finishes — ticks never overlap, so under that condition the effective RPO is the tick duration. Within a tick at most four databases are processed at once. |
| `retention` | string | `"14d"` | After each **successful** upload for a site, every object of that site older than this is deleted — **always keeping the newest object regardless of age**, so a site that stopped changing still has a restorable backup. Same format as `interval`; `"0"` is an error. A failed sweep is logged and counted (`ephpm_db_backup_retention_errors_total`), never fatal to the backup. |
| `endpoint` | string | (AWS S3) | The S3-compatible endpoint origin — `https://<account>.r2.cloudflarestorage.com`, `http://minio.internal:9000`, `https://storage.googleapis.com`. Default `https://s3.<region>.amazonaws.com`. Must carry a scheme. |
| `region` | string | `"us-east-1"` | SigV4 signing region. `auto` for Cloudflare R2; MinIO accepts anything. |
| `path_style` | bool | (derived) | Path-style addressing (`endpoint/bucket/key`) instead of virtual-hosted (`bucket.endpoint/key`). Default `true` whenever `endpoint` is set, `false` for AWS S3. |
| `source` | string | `"primary"` | **Which node snapshots each clustered database.** `"primary"` backs it up from the write node — the elected primary in whole-database clustered mode, the site's HRW owner in per-site clustered mode — for the freshest recovery point; the `VACUUM INTO` read and its WAL pin land on that write-critical node. `"replica"` backs it up from a non-write holder instead (a non-primary node), sparing the write path the I/O and the WAL pin at the cost of `interval + replication lag` as the recovery point — **but only in whole-database clustered mode**. In **per-site** clustered mode `"replica"` is **not yet supported** and is **coerced to each site's owner (primary)** with a startup `WARN`: the replica picker selects an HRW rank-2 node from membership alone, which may not hold the site's copy, so a site could go silently unbacked — until a holder signal exists, per-site always backs up from the owner. A typo is a startup error naming the accepted values. **Only meaningful in clustered mode** — single-node and per-site-single servers have one holder, so this is ignored there. |

What a tick does, per database: open a short-lived engine handle on the file (with the same [WAL checkpoint gate](/architecture/database/engines/#wal-growth-under-load-and-the-checkpoint-gate) the serving handle uses, so the two coordinate), take the gate's shared permit, run `VACUUM INTO` a fresh file in a private per-process staging directory under the system temp dir (the source is read under a `BEGIN` read view — no write pause; the engine builds the copy in batches and renames the finished file into place, so the peak is bounded by the largest index rather than the whole database — tens of MB, not the ~2× the file that stock Turso 0.8.3 needed, which OOM-killed v0.15.0 on a 1.6 GB database; the permit is released before anything below), gzip it on a blocking thread, upload it as one `PutObject`, delete the staging files (on success and failure), then run the retention sweep. While the snapshot runs, the gate's truncate window is delayed by its duration, as it is by a clustered snapshot dump. Every success is one `INFO` line (`site`, `key`, `bytes`, `elapsed_ms`); every failure a `WARN` naming the site; the per-site outcome moves `ephpm_db_backup_total{site,outcome}` and the rest of the [backup metrics](/reference/metrics/#database-backups), and `GET /_ephpm/db/backup` reports the last object and last error per site.

##### Memory headroom (when you turn backups on)

A snapshot runs in a bounded amount of resident memory that **is not proportional to the database's size** (it tracks the largest index, not the whole file) — the reason the feature snapshots inside the process with the pinned engine (`v0.8.3-ephpm.3`) instead of shelling out to `sqlite3`, whose `VACUUM INTO` needs ~2× the file. Per database, the peak is about `66 MiB + 2× the largest single index` in that database: a database whose largest index is small sits near the ~66 MiB floor (a 328 MiB TEXT-indexed database measured ~62 MB peak), and only an unusually large single index pushes it higher — sized by that index, never by the file. Within a tick **up to four databases are snapshotted at once**, so budget **~100 MB of headroom per database** and multiply by the concurrency your deployment will actually hit: a **single-node** server pays it once (~100 MB), a **multi-tenant** server up to **4×** (≈400 MB for typical small-index sites). Validate your own data shape with `cargo run -p ephpm-server --example db_backup_memtest`. The task-oriented [backups guide](/guides/database-backups/#memory-headroom) covers the same numbers for operators.

**The object is not encrypted by ePHPm.** It is a plain gzip of a standard SQLite main file — unlike `[kv.snapshot]`, deliberately: the value of a physical image is that *anything* can open it when ePHPm is gone (`sqlite3 <file>` works), and the KV envelope keys off `[kv] secret`, which most single-node deployments do not set. So the bucket **must** carry server-side encryption (SSE-S3/KMS, or the R2/MinIO equivalent) and a tight bucket policy: the object is readable by anyone who can read the bucket. The artifact carries everything in the database — triggers included — which is what makes it a backup rather than a replica bootstrap.

**Modes.** All modes. In single-node and per-site-single mode the one holder backs each database up. In clustered mode the scheduler gates each database on this node's election/HRW ownership (whole-database: the elected primary or, with `source = "replica"`, a non-primary node; per-site: each site's HRW owner or a replica holder) so each database is snapshotted by **exactly one node** per interval — confirm the split with `ephpm_db_backup_skipped_total{site,reason}` on the non-responsible nodes. A clustered backup carries the CDC replication bookkeeping; `ephpm db restore` strips it so the restored file becomes clean origin data **on the node it is installed on**. Installing it does **not** by itself converge the cluster: a replica that still holds its old database treats the restored node's fresh log identity as an ordinary failover, **keeps its old rows**, and tails the restored log on top — a silently *mixed* database. A clustered restore therefore requires every node stopped (the CLI can only check the local node), and convergence needs one of two things. The two clustered topologies differ in maturity: **whole-database clustered backup is supported**, and `ephpm db restore --reseed` (whole-database, every node on v0.16.2+) stamps a reseed generation into the restored image so every replica force-discards its own data and cold re-bootstraps from the restored node automatically — restore on the lowest-ordinal node, start it first, and the others converge on their own; **without** `--reseed` convergence is manual (stop every node and delete every *other* node's `.db`/`-wal`/`-shm` before restart). **Per-site clustered backup is EXPERIMENTAL** — reachable only through the experimental [`per_site = true`](#dbsqlitereplication-clustered-mode-only) opt-in, with startup and `ephpm db restore` warning about it — but since **v0.20.0 (#707)** `ephpm db restore --reseed --site <key>` converges a per-site clustered deployment the same way the whole-database path does: it stamps a per-site reseed generation that **dominates the `SiteVersion` order** so a stale peer cannot out-rank the restore in any direction — a peer that still holds the site force-discards and cold re-bootstraps from the owner, a peer that itself holds the restore refuses to tail a staler owner (rather than merging its pre-reseed rows back), the destructive snapshot install refuses a lower-generation copy, an owner ships no CDC/snapshot for a site it has not settled, and a CDC log floor makes a replica with a stale cursor re-bootstrap instead of replaying the owner's pre-lineage-switch history. This convergence is **implemented and unit-tested but not yet validated on a live multi-node cluster** (Turso is Beta upstream). `--reseed` requires every node on v0.20.0+; a *plain* per-site restore still needs the manual wipe and still carries the overwrite hazard, so prefer `--reseed`. Note that a *plain* (gen-0) restore after a prior `--reseed` is **refused loudly, not silently merged**: a replica that already adopted the old generation out-ranks the plain-restored owner and refuses to replicate from it until that replica's `.db` is wiped. Restoring is offline only in this release: see [`ephpm db restore`](/reference/cli/db/#ephpm-db-restore). The design, the exactly-once guarantees, and the multi-node lab validation still pending are in the [clustered-backup design note](/roadmap/clustered-db-backups/). Boot-time auto-hydrate (pulling the newest object when a site's local `.db` is absent at first open) is **planned — not yet implemented**. A task-oriented walkthrough (enable, credentials for S3/MinIO/R2, listing, retention, a worked restore) is the [Database backups guide](/guides/database-backups/).

### `[db.wire_auth]`

Baseline authentication for the **shared** SQL wire listeners — the `[db.mysql]`
proxy and single-node / whole-database clustered `[db.sqlite]`. The per-site
(multi-tenant) MySQL listener is not covered here; it already authenticates each
virtual host with its own credential.

**Authentication is required by default** (a behavior change — finding F4 of the
multi-tenant breakout audit). These listeners previously authenticated nobody:
any process that could reach the loopback port, a tenant's own PHP included,
connected credential-free with full read/write access. PHP keeps working
transparently because ePHPm injects the credential into each request's
`$_SERVER` (`DB_USER` / `DB_PASSWORD` / `DATABASE_URL`) — never into the process
environment (`getenv()` cannot read it) and never logged — exactly as per-site
mode injects per-site credentials.

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `allow_insecure_no_auth` | bool | `false` | Opt out of authentication, restoring the pre-hardening credential-free behavior. Logs a loud `WARN` at startup. Intended only for deployments where the ports are firewalled from untrusted networks. |
| `password` | string | *(none)* | Explicit shared password. An **empty string is a startup error** — unset the key (to accept the derived/random credential) or give it a real value. When unset, the credential is `HMAC-SHA256([kv] secret, "EPHPM:db-wire")`; when `[kv] secret` is also unset, a per-process random value (stable only for the process lifetime). Never logged. |

Notes:

- **What changed for clients (behavior change).** The injected `DB_USER` is now
  the shared wire user `ephpm` and `DB_PASSWORD` is the shared credential — not a
  backend account. In-process PHP (HTTP requests) authenticates transparently
  because the server injects these into `$_SERVER`. An external client, or a PHP
  script that connects with the *old* empty-password / `root` credentials, now
  gets `ER_ACCESS_DENIED` (MySQL error **1045**) unless it presents the shared
  credential. `[db.postgres]` is **not** gated (its proxy auth is unimplemented),
  and a configured Hrana / PostgreSQL / TDS `[db.sqlite.proxy]` frontend is a
  **startup error** while authentication is required (litewire authenticates only
  its MySQL frontend) — remove it or opt out.
- **A standalone client or cron PHP needs a stable, knowable credential.** Set
  `[db.wire_auth] password` (or a stable `[kv] secret`); the credential is then
  stable across restarts and the operator can derive it
  (`HMAC-SHA256([kv] secret, "EPHPM:db-wire")`). **Anyone who can read the config
  file (or the `[kv] secret`) can connect** — the same trust boundary `ephpm exec`
  documents. With neither set the credential is random per process: in-process
  PHP still works, but nothing outside the process can authenticate and the
  credential rotates on restart.
- **`ephpm php --site` does *not* use this credential.** The `--site` CLI binds a
  *per-site* database and authenticates with the per-site credential
  (`HMAC-SHA256([kv] secret, site_key)`); it is available only in per-site modes,
  which have no shared listener. It is not a consumer of the shared wire
  credential.
- **Operator (global-tier) cron.** Siteless `[[cron.jobs]]` run on the operator's
  behalf (not a tenant), so the shared `DB_*` are injected into the child
  process's environment and a raw-`pdo_mysql` cron script authenticates the same
  way an HTTP request does. Per-site (tenant) cron is unaffected — it uses its own
  per-site credential, never the shared one.
- **`inject_env = false` requires an explicit, stable credential.** When
  `[db.mysql] inject_env = false` the shared `DB_*` are *not* injected into PHP,
  so the only way anything reaches the authenticated proxy is a credential the
  operator can configure by hand. With no `[db.wire_auth] password` and no
  `[kv] secret` the credential would be random and unreachable, so that
  combination is a **startup error** telling you to set `[db.wire_auth] password`.
- `[server] sites_dir` with a shared listener gives every tenant the **same**
  database (no isolation); startup warns and points you at per-site mode.

### `[db.read_write_split]`

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `enabled` | bool | `false` | Enable R/W splitting. Requires backend with `replicas`. |
| `strategy` | string | `"sticky-after-write"` | After a write, reads stick to primary for `sticky_duration`. `"lag-aware"` is parsed but **not yet implemented**. |
| `sticky_duration` | duration string | `"2s"` | How long reads stay on primary after a write. |
| `max_replica_lag` | duration string | `"500ms"` | **Not yet implemented** — parsed but unused. |

### `[db.analysis]`

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `query_stats` | bool | `true` | Track per-digest timing/throughput metrics. Applies to the embedded SQLite paths **and** the MySQL/PostgreSQL proxies — see the coverage table below. |
| `log_failed_sql` | bool | `false` | Log the raw SQL of statements that fail at the embedded-SQLite wire frontend (litewire), at WARN, with the failing SQL text truncated. Covers the single-node, per-site, and clustered embedded-Turso modes; it does **not** affect the `[db.mysql]` / `[db.postgres]` proxies. **Off by default and a data-exposure risk when on:** the logged statement includes its literal values, which may be tenant data. Enable only for debugging, where the logs are an acceptable place for that data. |
| `slow_query_threshold` | duration string | `"1s"` | Queries exceeding this are logged at WARN. |
| `auto_explain` | bool | `false` | **Not yet implemented** — parsed but unused. |
| `auto_explain_target` | string | `"stderr"` | **Not yet implemented**. |
| `digest_store_max_entries` | usize | `100_000` | Max in-memory query digests; oldest evicted on overflow. |
| `metric_label_series_max` | usize | `1000` | Max distinct `digest` label values emitted to Prometheus; overflow folds into `digest="__other__"` (and logs a warning once). **There is no unlimited setting** — admission is `len() < metric_label_series_max`, so `0` admits nothing and folds *every* digest into `digest="__other__"`, effectively turning per-digest labels off. Use a large number if you want a high cap. Internal tracking (`top_queries()`) is unaffected either way and is bounded by `digest_store_max_entries`. |

#### What query stats cover

One collector serves every database path, so proxied and embedded queries land on the same metric names with no extra label to distinguish them. What each path can *see* differs, because the proxy only observes statements at the points where it already parses the wire protocol:

| Path | Statements recorded | Duration measured | Row counts |
|------|--------------------|-------------------|------------|
| Embedded SQLite (`[db.sqlite]`, single-node or clustered) | All queries and mutations | In-process execution time | Rows returned / rows affected |
| MySQL proxy, single-backend path (any reset strategy) | `COM_QUERY` only | Wire round trip: command written to the backend → last response byte read back | Not available |
| MySQL proxy, R/W splitting enabled with replicas | `COM_QUERY` and `COM_STMT_EXECUTE` | Same wire round trip | Rows returned, or affected rows from the `OK` packet — summed across every result set of a multi-result command (`CALL`, multi-statement), which is recorded as one statement |
| PostgreSQL proxy, any reset strategy, with or without replicas | Simple `Query` messages | Wire round trip: message written → `ReadyForQuery` | Rows returned (`DataRow` count); mutations record `0` |

No `reset_strategy` value turns recording off on either engine — every proxy path frames the wire protocol.

Notable gaps, all deliberate:

- **Proxy durations include the network.** The embedded-SQLite numbers are in-process execution time; the proxy numbers are a round trip to your database server. Comparing them directly is comparing two different things.
- **`COM_STMT_PREPARE` is never recorded.** Preparing is a metadata round trip, not an execution — recording it under the statement's digest would publish parse latency as query latency.
- **`COM_STMT_EXECUTE` is invisible on the default MySQL path.** Attributing an execute to its SQL requires having parsed the *prepare response*, which only the R/W-split routing loop does. Applications that turn off PDO's emulated prepares (`PDO::ATTR_EMULATE_PREPARES = false`) will therefore see little or no proxy query-stat traffic unless R/W splitting is on.
- **PostgreSQL extended-protocol executions are invisible.** Messages stay framed, but attributing an `Execute` to the SQL a `Parse` carried means tracking named statements and portals across the session; recording the `Parse` alone would publish planning time as query time, exactly as for `COM_STMT_PREPARE`. Same for `COPY`. A simple `Query` issued later on such a session *is* recorded.
- **MySQL durations on the single-backend path are an upper bound.** That path does not frame the backend→client direction, so completion is inferred from the arrival of the next client command. PostgreSQL has an explicit `ReadyForQuery` marker on every path and is exact everywhere.
- **Rows the proxy cannot count are reported as `0`, never estimated.**

## `[kv]`

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `memory_limit` | string | `"256MB"` | Max memory for **stored data**, per store (each per-site store has its own): keys, values as stored (compressed size when compressed), per-entry metadata, the TTL index and hash fields. Expired keys are reclaimed before anything is evicted or refused. Process RSS runs above this (allocator retention and fragmentation, compression scratch memory; about 1.3× uncompressed and up to ~4× with brotli in our measurements) — see [What `memory_limit` counts](/architecture/kv-store/#what-memory_limit-counts). Per-connection RESP protocol buffers are NOT counted here — bound those with `[kv.redis_compat]` `max_connections` / `max_input_buffer`. |
| `eviction_policy` | string | `"allkeys-lru"` | `noeviction`, `allkeys-lru`, `volatile-lru`, `allkeys-random`. Case-sensitive; any other value is rejected at startup with an error listing the four valid options. |
| `compression` | string | `"none"` | `none`, `gzip`, `brotli` (alias `br`), `zstd`; case-insensitive. Any other value fails startup naming the value (it used to mean `none` silently). |
| `compression_level` | u32 | `6` | Passed unchanged to the chosen algorithm, so the range depends on it: gzip 0-9, brotli 0-11, zstd 1-22. Lower is faster; higher compresses more. |
| `compression_min_size` | usize (bytes) | `1024` | Values below this are stored uncompressed. |
| `secret` | string | (none) | Master secret for per-site credentials. Not auto-generated. It does two things in multi-site mode (`sites_dir` set): (1) per-site RESP `AUTH` — each site's KV password is `HMAC-SHA256(secret, site key)`; (2) since #471, the per-site **MySQL** wire password (`DB_PASSWORD`) is derived from it too, so those passwords stay the same across restarts and [`ephpm php --site`](/reference/cli/php/) can connect to a running server as a site (without it the MySQL passwords come from a random per-process secret and change on every restart — see [the multi-site note](#dbsqliteproxy)). **Security:** every password is a pure function of this secret and the public site name, so **anyone who can read the config file can derive any tenant's KV and database password and impersonate that tenant.** Protect the config file accordingly, or leave the secret unset if you do not need the RESP listener or the CLI wire path. **Required to run the RESP listener in multi-tenant mode:** with `sites_dir` set and `[kv.redis_compat] enabled = true`, an unset (or empty/whitespace-only) secret is a **hard startup error** — without it every tenant would share one unauthenticated global store. Single-site deployments (no `sites_dir`) don't need it, and it cannot authenticate a single-site RESP listener: with `[kv.redis_compat] enabled = true`, a secret and no (or an empty) `[kv.redis_compat] password`, single-site startup **fails closed**; set `password` instead. (Through v0.11.3 that configuration started, demanded `AUTH`, and accepted any value.) |

### `[kv.redis_compat]`

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `enabled` | bool | `false` | Enable the RESP listener. Off by default. In multi-tenant (`sites_dir`) mode, enabling it **requires** `[kv] secret` so per-site `AUTH <site-key> <derived-password>` scopes each connection to its own site store; without the secret startup fails closed (see `[kv] secret`). Prefer keeping it off in multi-tenant mode and using the per-vhost `ephpm_kv_*` PHP functions. |
| `listen` | string | `"127.0.0.1:6379"` | RESP listener address (TCP only). |
| `socket` | string | (none) | **Not yet implemented** — parsed but unused; startup logs a warning if set. |
| `password` | string | (none) | RESP `AUTH` password. **Single-site:** the client sends `AUTH <password>` (the first `AUTH` argument is the one checked); this is the only setting that authenticates a single-site listener, and it is **required** there whenever `[kv] secret` is set (startup error otherwise). **Multi-tenant** (`[kv] secret` + `sites_dir`): the **operator** credential — a one-argument `AUTH <password>` reaches the process-global store (what native middleware reads), while per-site `AUTH <site> <derived-password>` stays tenant-scoped. No tenant ever holds this password, so no tenant credential can reach the global store; unset means no RESP path to the global store at all. See [KV RESP → Reaching the process-global store](/reference/kv-resp/#reaching-the-process-global-store-multi-tenant). Compared in constant time. |
| `max_connections` | usize | `1000` | Max concurrent RESP connections; excess clients get `ERR max number of clients reached` (like Redis `maxclients`). `0` = unlimited. |
| `max_input_buffer` | usize (bytes) | `1048576` (1 MiB) | Per-connection input buffer cap (like Redis `client-query-buffer-limit`). Not counted against `[kv] memory_limit`. |
| `idle_timeout_secs` | u64 | `300` | Close RESP connections idle this long, freeing their buffers. `0` = never. |

#### Internal loopback KV endpoint (CLI wire)

Independently of `[kv.redis_compat]`, a server running in multi-tenant mode
(`[server] sites_dir`) with `[kv] secret` set binds a **second, always-on RESP
listener on an ephemeral loopback port** for the co-located
[`ephpm php --site`](/reference/cli/php/#the-kv-store-under-ephpm-php) CLI (the
KV wire, new in 0.16.0, experimental). It reuses the same per-site `AUTH` and
the same per-vhost stores as the public listener, so a CLI write lands in — and
replicates from — the exact keyspace a request reaches. It is **not**
configurable and has no bearing on `[kv.redis_compat]` (which stays off by
default): it exists only so the CLI KV wire works whenever the database CLI wire
does. The server advertises its ephemeral port in a runtime file at
`<temp-dir>/ephpm-kv-endpoint-<hash>.json` (`<hash>` derived from the canonical
`sites_dir`, created `0600` on Unix), written at startup and removed on
graceful shutdown; the CLI, which has the same `--config`, derives the same path
and probes the port before using it, so a stale file is harmless. Loopback only;
same trust boundary as `[kv] secret` (whoever can read the config can
impersonate any tenant).

### `[kv.snapshot]`

Warm-restart snapshots: an encrypted copy of every live key (default store and every per-site store) written at graceful shutdown and loaded at the next start, so a restarted node serves warm instead of cold. **A cache warm-up, not durability** — nothing is written between snapshots, and a snapshot that does not verify is ignored (cold start). Design and format: [KV snapshots](/architecture/kv-snapshots/); setup: [Warm restarts](/guides/kv-warm-restart/).

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `mode` | string | `"off"` | `off`, `local` (a file under `path`) or `object` (an S3-compatible object, see `url`). Any other value fails startup naming the three. Both modes **require `[kv] secret`** — every snapshot is sealed with a key derived from it (HKDF-SHA256 + ChaCha20-Poly1305 per block); there is no plaintext mode, since a snapshot holds every site's keys and sessions. Changing the secret makes existing snapshots unreadable: the next start is cold, logged at WARN with reason `wrong_key`. |
| `path` | string | (none) | `local`: directory the snapshot lives in; **required**, created at startup if missing. The file is `<path>/<identity>.kvsnap`, written beside it as `.<identity>.kvsnap.tmp-<pid>-<n>` and renamed into place, so a reader only ever sees a complete file. Leftover temporary files are removed at startup. `object`: optional staging directory for the file while it is being uploaded or after it is downloaded. Unset, each process creates a fresh private directory under the system temp dir (`ephpm-kv-snapshot-<pid>-<random>`, mode `0700` on Unix, removed when the server stops) — never a predictable shared path another local user could pre-create or symlink. The staging copy is deleted after each save and load. With `[server] run_as_user`, the snapshot/staging directory is handed to that user before the privilege drop. |
| `identity` | string | (derived) | File-name stem (or object name) of this instance's snapshot. Defaults to `[cluster] node_id` when set, else the host name — stable for a VM, a systemd unit or a Kubernetes StatefulSet pod. A Deployment pod's host name is random, so set this explicitly there; every replica may share one identity (the last writer's snapshot is the one a replacement loads). Must be a plain name (no `/`, `\`). |
| `url` | string | (none) | `object`: `s3://<bucket>[/<prefix>]` — **required** in object mode, refused in any other. The object is `<prefix>/<identity>.kvsnap`. Credentials come from the standard `AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY` (+ optional `AWS_SESSION_TOKEN`) environment variables, never from this file; **startup fails when they are unset**. Instance-profile / IRSA credential providers are not implemented. |
| `endpoint` | string | (AWS S3) | `object`: the S3-compatible endpoint origin — `https://<account>.r2.cloudflarestorage.com`, `http://minio.internal:9000`, `https://storage.googleapis.com`. Default `https://s3.<region>.amazonaws.com`. Must carry a scheme. |
| `region` | string | `"us-east-1"` | `object`: SigV4 signing region. `auto` for Cloudflare R2; MinIO accepts anything. |
| `path_style` | bool | (derived) | `object`: path-style addressing (`endpoint/bucket/key`) instead of virtual-hosted (`bucket.endpoint/key`). Default `true` whenever `endpoint` is set (MinIO, R2 and GCS all accept it), `false` for AWS S3. |
| `peer_handoff` | bool | `true` | Clustered nodes only. On graceful shutdown, after the HTTP drain, push every **large** KV value this node holds (above `[cluster.kv] small_key_threshold`) to the nodes that form its replica set without this node; on startup, pull this node's share of large values from every alive peer — concurrently with the first requests, not before them (a request that races the pull sees a miss, never an older value; holding traffic back for the pull was measured to widen the restart's stale window instead of narrowing it). Independent of `mode` — a cluster node warms from its peers with no file or bucket. Small values need nothing: the gossip tier re-sends them (over minutes for a large keyspace — misses, never stale). A sender hands off only keys it holds as a **current replica**, never a leftover copy from an earlier membership. The transfer in each direction is bounded by `load_timeout`; a node with `[cluster] join` seeds first waits up to 10 s for gossip to list an alive peer, and that join wait is not shortened by `load_timeout` (it decides whether the snapshot is restored, see `load_on_start`). Every handed-off value lands through the stamped-write path, so a write that reaches a node before, during or after the handoff is never overwritten by an older handed-off copy. No effect without `[cluster] enabled`. See [KV snapshots → Cluster](/architecture/kv-snapshots/#cluster). |
| `on_shutdown` | bool | `true` | Write a snapshot during graceful shutdown, after the HTTP drain. Not bounded by `[server.timeouts] shutdown`; its own last-resort bound is 5 minutes, past which the process exits with the previous snapshot in place. |
| `load_on_start` | bool | `true` | Load the snapshot before the listeners open. On a clustered node with `peer_handoff` the load is deferred until the peer pull has run and happens **only if no alive peer was found** within the join wait (10 s) — with peers present the snapshot is not restored at all (logged `restored_small_tier=false reason=peers_present`): large values come from the pull, small values from gossip, so the node misses until gossip has caught up and never serves a value another node rewrote while it was down. Consequence: a whole-cluster restart where every node comes up together is cold; start one node first if warmth matters. |
| `interval` | string | `"0"` | Also write a snapshot every this often while running (`"15m"`, `"1h"`); `"0"` = never. A periodic snapshot is what survives a crash or `SIGKILL`, at the cost of a CPU/disk burst each time. Integer + `ms`, `s`, `m`, `h` or `d`. |
| `load_timeout` | string | `"30s"` | Stop loading after this long and start with whatever was restored (reported as `partial`, reason `timeout`). Same format as `interval`. |
| `max_size` | string | `"1GB"` | Largest snapshot to write or load. A write that would exceed it is abandoned (the previous file is kept); a file over it is not loaded. Bytes, or `KB`/`MB`/`GB` (1024-based). |

In object mode a save writes the file to the staging directory, uploads it as one `PutObject` (streamed, never held in memory) and deletes the staging copy; a load downloads the object to the staging file, loads it and deletes it. The object is the only source: a failed download is a cold start (reason `io`), never a fallback to a stale local copy. The download counts against `load_timeout`.

What a load does with a file, in order: header (magic, version, CRC) → key check (is this `[kv] secret`?) → trailer and index → data blocks in parallel. Any failure before the data blocks means **nothing** is restored. A data block that fails to authenticate is skipped and counted (`partial`, reason `corrupt_blocks`); every other block still loads, because each one is independently sealed. Entries past their expiry are never restored. The outcome is logged and recorded in `ephpm_kv_snapshot_load_total{outcome,reason}` — see [Metrics → KV snapshots](/reference/metrics/#kv-snapshots).

Control endpoint: `GET`/`POST /_ephpm/kv/snapshot` and `POST /_ephpm/kv/snapshot/load`. `GET` (status) is gated like `/_ephpm/requests`. The two `POST`s change the live store — a load rolls every key in the snapshot back to its snapshot value — so they need `[server.diagnostics] token` (or mTLS) on **every** node, single-site included, and answer `403` without one; periodic and shutdown saves are unaffected. With `[server.metrics] listen` set they are served on that listener only. See [state-changing endpoints](#state-changing-endpoints-kv-snapshot-controls), [HTTP endpoints](/reference/http-endpoints/#server-owned-paths) and [`ephpm kv snapshot`](/reference/cli/kv/#snapshot).

## `[cluster]`

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `enabled` | bool | `false` | Enable gossip clustering. |
| `bind` | string | `"0.0.0.0:7946"` | Gossip UDP listener. |
| `join` | array of strings | `[]` | Seed addresses for initial cluster join. |
| `secret` | string | `""` | Shared secret for cluster transport security. When set, gossip UDP and the KV TCP data plane are encrypted and authenticated (ChaCha20-Poly1305, keys derived via HKDF-SHA256); nodes without it cannot join, read, or inject. **Required when `enabled = true`:** an empty secret is a hard startup error unless `allow_insecure_no_auth = true`. |
| `allow_insecure_no_auth` | bool | `false` | Opt in to running clustering with an empty `secret` (unauthenticated plaintext gossip + KV data plane). Off by default so clustering fails closed. Set `true` only on a fully trusted private network with ports 7946/7947 firewalled from untrusted hosts; a loud warning is still logged. Not recommended. |
| `node_id` | string | (auto) | Unique node identifier. Auto-generated if empty as `<$HOSTNAME>-<8 hex digits>` (the suffix comes from the clock, so it changes on every start; when `HOSTNAME` is not in the environment, as is typical under systemd, the prefix is `unknown`). Node ids are what the clustered-SQLite election orders by: with `[db.sqlite.replication] role = "auto"` the alive node whose id **sorts lowest** (plain string comparison) is primary. With auto-generated ids that is effectively arbitrary among nodes sharing a hostname prefix; set `node_id` explicitly (e.g. `node-1`, `node-2`) if you want to choose the primary. In Kubernetes StatefulSets `$HOSTNAME` is the pod name, so `ephpm-0` sorts first (note `ephpm-10` sorts before `ephpm-2`). |
| `cluster_id` | string | `"ephpm"` | Nodes with different `cluster_id`s ignore each other. |

### `[cluster.channel]`

**Experimental-adjacent.** The cluster channel is a single,
authenticated, `yamux`-multiplexed TCP listener that opt-in cluster
features share (Turso CDC replication and its snapshot bootstrap
today). It is **only bound when at least one feature asks for it**: a
config that ships no channel feature is byte-identical to a config
without this section — no socket, no task, no startup log noise above
`debug!`. Adding `[cluster.channel]` to a config is not itself an
opt-in; a feature elsewhere (today just clustered SQLite — i.e.
`[db.sqlite]` with clustering enabled, which replicates via Turso CDC)
has to ask. See the
[cluster channel roadmap](/roadmap/cluster-channel/) for the design.

**Security posture.** Connections complete a mutual challenge/response
handshake in which both peers prove possession of the shared secret and
both contribute fresh randomness, so a recorded handshake cannot be
replayed. Both ends then derive a per-connection key from the secret
salted with the handshake transcript, and every subsequent byte —
yamux framing included — is sealed with ChaCha20-Poly1305. Inbound
connections must additionally come from an IP that gossip currently
knows as a cluster member. There is **no TLS and no certificate-based
peer identity**: authentication is "holds the shared cluster secret",
and the membership check is per-host and trusts the TCP source address.

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `listen` | string, optional | *(derived: gossip bind IP with port `bind_port + 2` — `+ 2` because the KV data plane already claims gossip + 1 (7947), so defaults land on 7948)* | TCP listen address for the channel. Ignored when no channel feature is enabled. |
| `secret` | string, optional | *(fall back to `[cluster] secret`)* | Shared secret for the channel handshake and per-connection frame keys (distinct HKDF domains from gossip/KV and from each other). When neither this nor `[cluster] secret` is set, the channel refuses to bind — channel features require authentication (fail-closed). |

### `[cluster.kv]`

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `small_key_threshold` | usize (bytes) | `512` | Boundary between gossip tier and TCP data plane. |
| `replication_factor` | usize | `2` | Replicas for large-tier values. |
| `replication_mode` | string | `"async"` | `"async"` (write returns once the primary copy is written; replicas update in the background) or `"sync"` (the write also waits for every *reachable* replica; a down replica is logged, not a failure — this is not a quorum). Case-insensitive. Any other value fails startup naming the value (it used to mean `"async"` silently). |
| `hot_key_cache` | bool | `true` | Promote frequently-fetched remote values to a local cache. |
| `hot_key_threshold` | u32 | `5` | Remote fetches in `hot_key_window_secs` before promotion. |
| `hot_key_window_secs` | u64 | `10` | Window for counting fetches. |
| `hot_key_local_ttl_secs` | u64 | `30` | Max age of cached hot-key values. |
| `hot_key_max_memory` | string | `"64MB"` | Memory budget for hot-key cache. |
| `data_port` | u16 | `7947` | TCP listener for the KV data plane. Binds the **IP of `[cluster] bind`** on this port (so `bind = "0.0.0.0:7946"` still exposes it on every interface — firewall it on multi-homed hosts, or bind a specific IP). Each node advertises its own `data_port` over gossip and peers dial it at `<gossip IP>:<advertised port>`, so nodes may use different ports. A peer running a build older than this advertisement is dialled on this node's own `data_port`. Every connection to a peer is bounded: 2 s to connect, 10 s per request, and a peer that refuses a connection is not redialled for 2 s. |
| `anti_entropy_interval_secs` | u64 | `300` | How often (seconds) a node reconciles its large-tier copies against the current replica set. `0` disables it; any other value must be at least `10` (a smaller interval would run back-to-back full scans — startup fails otherwise). Each pass drops a copy this node no longer owns only when a reachable replica proves a **real, strictly-newer** stamp (readers then fetch through) or holds a snapshot-restored copy's key with a real stamp; pushes a copy strictly newer than the replica set to it; and refreshes an owned copy from a co-replica holding a strictly newer stamp (newest-stamp-wins). Ordering stamps are pruned after a 10-minute horizon, so a value not written in that window has no stamp and is **kept**, never dropped on a guess — anti-entropy reclaims copies that drifted within ~10 minutes; older stale copies wait for the gossip delete marker. A broadcast value (identical stamp on every node, e.g. an ACME certificate) is kept on every node because an equal stamp is never a supersession. Small (gossip-tier) values are unaffected. |

## `[[middleware]]`

Native middleware mounts — repeatable array-of-tables. Each mount resolves
against the **builtin registry first**: the twelve official modules (`jwt`,
`session-cookie`, `cors`, `ratelimit`, `security-headers`, `api-key`,
`ip-allowlist`, `maintenance-mode`, `redirect`, `request-id`,
`header-transform`, `preview-gate`) are compiled into every binary and run
in-process — no shared library on disk,
no `dlopen`. `request-id` and `header-transform` also run in the response
phase. (`preview-gate` is usually activated per site through a
[`[preview_auth]` override](#per-site-override-files-site_overrides_dir)
rather than mounted here.) Any other name
loads a shared library (`.so`/`.dylib`/`.dll`) at startup. Loading is
fail-fast: a builtin rejecting its config, an unresolvable library, a
missing ABI symbol, or a failing module `init` aborts server startup.

**Where the chain runs.** The native request phase runs on PHP-bound
requests **and** on static-file requests (before the file is read, so a
mount can gate confidential static assets), and on the
[`/_ephpm/auth/` sub-namespace](#the-_ephpm-namespace-is-reserved). It runs
before the request body is read, unless `[server.request]
middleware_body_limit` is above `0`, in which case the body is buffered first
so modules can inspect it. Internal endpoints (the rest of `/_ephpm/*`, metrics, ACME)
and the `trusted_hosts` / hidden-file / `blocked_paths` rejections answer
before the chain and are never seen by it. Mounts apply globally, not per
vhost. A module that needs per-tenant behaviour discriminates by the
request's canonical site key (`vhost_id()` in the Rust kit), never by the
`Host` header or server name — see
[`vhost_id()` is the tenant identity](/guides/native-middleware/#vhost_id-is-the-tenant-identity-http_host-is-not).
See the [Native Middleware guide](/guides/native-middleware/).

**Built-ins work in every binary.** Shared-library mounts (custom
out-of-tree modules) work out of the box with the stock release binaries
on all platforms — the Linux release is glibc-dynamic
(`<arch>-unknown-linux-gnu`), so `dlopen` is available. Only a self-built
fully static musl binary lacks `dlopen` (`Dynamic loading not supported`
at startup) — see the guide's
[dynamic-lane section](/guides/native-middleware/#the-dynamic-lane).

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `library` | string | **required** | A `php:`-prefixed script path (**experimental PHP lane** — see below), a builtin name (`jwt`, `session-cookie`, `cors`, `ratelimit`/`rate-limit`, `security-headers`, `api-key`, `ip-allowlist`, `maintenance-mode`, `redirect`, `request-id`, `header-transform`, `preview-gate`, or their `ephpm-middleware-*` long forms; `-`/`_` interchangeable), a bare module name resolved through the middleware search path (`<name>.<os>-<arch>.<ext>`, `lib<name>.<ext>`, `<name>.<ext>` in the working directory, `$EPHPM_MIDDLEWARE_DIR`, then `/usr/local/lib/ephpm/middleware` on Linux/macOS, or on Windows `<directory of ephpm.exe>\middleware` followed by `%ProgramData%\ephpm\middleware`), or an explicit path (any value containing a path separator or file extension). Must not be empty. |
| `match` | string | (none) | Glob the request path must match for the mount to run. `*` matches any character sequence, including `/`. Unset = every request the chain sees — PHP-bound **and** static-file (a `php:` mount only ever runs on PHP requests). |
| `order` | u32 | **required** | Chain position; lower runs first. Equal orders keep declaration order. Orders sort **within a lane**, not across the two lanes — see the PHP lane below. |
| `config` | inline table | (none) | Arbitrary module configuration, serialised to JSON and passed to the module's `init` (native lanes) or returned by `ephpm_middleware_config()` (PHP lane). |

### PHP middleware — `library = "php:<path>"` (EXPERIMENTAL)

Middleware written in plain PHP: no compiler, no shared library, no C. The
script runs **inside the same PHP request** as the application script,
immediately before it — the position PHP's own `auto_prepend_file` occupies,
except there can be several, each with its own `match` glob and `config`.

```toml
[[middleware]]
library = "php:middleware.php"   # relative to the request's document root
match   = "/api/*"
order   = 30
config  = { realm = "admin" }
```

**This is a different chain position from the native lanes, not a third
implementation of the same one.** Native modules run outside PHP, before the
request body is read (unless `middleware_body_limit > 0`); a `php:` mount runs after the body has been read and
after every native module. So a `php:` mount **cannot reject before the body
transfer**, which is the main reason the native lane exists. Startup logs the
resolved two-phase plan.

| Aspect | Behaviour |
|---|---|
| Verdict: continue | Fall off the end of the script, or `return;` |
| Verdict: respond | `http_response_code(403); echo '...'; exit;` — remaining mounts and the application script are skipped |
| Verdict: rewrite | Assign to `$_SERVER` (e.g. `$_SERVER['HTTP_X_USER']`). As in the native lane, a `REQUEST_URI` change does not re-resolve the script in per-request mode. To change *which script runs* from a path, use a [`[[rewrite]]` rule](#rewrite-rules-rewrite) instead — it runs at routing time, before resolution. |
| Response headers | `header()`, as in any PHP script |
| Mount config | `json_decode(ephpm_middleware_config() ?? '{}', true)` — returns `null` outside a middleware file |
| Path resolution | Relative to the **request's** document root. Absolute paths, `..`, `\`, and drive prefixes are rejected at startup. |
| Multi-tenancy | In `sites_dir` mode each site supplies its own file, which runs in that site's PHP context (its `open_basedir`, OPcache vhost, database session, KV keyspace). A mount has no more reach than that tenant's own `index.php`. Sharing one operator-owned file across tenants is **not** supported — it would need a hole in every vhost's `open_basedir`. |
| Failure | Fail-closed, always. A missing file, parse error, uncaught exception, or fatal returns 500 and the application script does **not** run. In single-site mode a missing script is caught earlier still — it aborts **startup**, naming the mount and the path. |
| Worker mode | **Rejected at startup.** The worker script owns the request loop; use the framework's own middleware (PSR-15 / Octane). |
| Limit | At most 16 `php:` mounts may run for one request (rejected at startup, not silently dropped). |
| Metrics | `ephpm_middleware_invocations_total{module,action}` with `action` = `continue`, `respond`, or `error`. There is no `rewrite` action for this lane — PHP expresses a rewrite by assigning to `$_SERVER`, which is not observable without diffing the superglobal. |
| Working directory | Unchanged (unlike `auto_prepend_file`). Use `__DIR__` for relative filesystem paths; relative `include`/`require` still resolves against the including file's own directory. |
| Cost | ~12 µs for one mount, ~7 µs per additional mount, vs ~3.5 µs for a Rust builtin — measured over HTTP on a ~366 µs baseline request. See the guide. |

Scripts execute at global scope, so their variables are visible to the
application script — same as `auto_prepend_file`. Wrap logic in a function or
`return` early. See the
[Native Middleware guide](/guides/native-middleware/#the-php-lane-experimental)
for the cost measurements.

## `[cron]`

Declarative distributed scheduled jobs that run **exactly once across a
cluster**, modelled on Kubernetes `CronJob`. Off by default. See the
[Distributed Cron design](/roadmap/distributed-cron/) for the full model and the
[scheduled-jobs guide](/guides/cron-and-scheduled-scripts/#native-distributed-cron-cron)
for recipes. Clustered mode is experimental (lab-gated).

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `enabled` | bool | `false` | Master switch. `false` ⇒ no scheduler runs at all. |
| `timezone` | string | `"UTC"` | Default IANA timezone for jobs that omit their own. Coordination is always resolved to UTC instants. |
| `max_concurrent` | int | `4` | Node-wide cap on simultaneously-running cron jobs. Must be `>= 1`. A due job at the cap is skipped (not queued), like a traditional cron. |
| `directory_cron` | bool | `false` | Enable the per-site `.ephpm/cron/` directory tier for **every** site (operator opt-in; a tenant can never self-enable). Requires `[server] sites_dir`. |
| `directory_cron_sites` | list | `[]` | Site keys for which the directory tier is enabled, unioned with `directory_cron`. |
| `max_jobs_per_site` | int | `20` | Cap on directory-tier jobs discovered per site; extras ignored with a WARN. |
| `directory_hourly` / `directory_daily` / `directory_weekly` / `directory_monthly` | string | `"0 * * * *"` / `"0 0 * * *"` / `"0 0 * * 0"` / `"0 0 1 * *"` | Override the fixed clock for each cadence subdirectory (a five-field cron expression). |
| `memory_max` | string | *(detected memory budget ÷ `max_concurrent`)* | Default memory ceiling for a cron job that sets no `memory_max`. A byte count or a `K`/`M`/`G` quantity (1024-based), or `"0"`/`"unlimited"`/`"none"` for no ceiling. Unset ⇒ ePHPm's own cgroup `memory.max` / host RAM divided by `max_concurrent`, so that all `max_concurrent` jobs running at once stay within one node's budget (nothing on a platform with no probe). A forked binary (`ephpm exec`) cron child enforces it as an OS `RLIMIT_AS`; a PHP (`ephpm php --site`) cron child enforces it as the PHP `memory_limit` ceiling (ZendMM allocations only), so a tenant `ini_set('memory_limit', '-1')` can no longer exhaust host memory. When `[php] memory_limit_max` is set, the effective ceiling for a PHP cron child is the *tighter* of the two — cron never exceeds the operator's HTTP-tenant cap. **Availability (DoS) hardening, not confidentiality.** |
| `cpu_max` | float | *(half the detected CPU, floored at 1.0)* | Default CPU ceiling in **cores** (e.g. `0.5`, `2.0`) for a cron job that sets no `cpu_max`. `0` ⇒ no ceiling. Enforced on every forked per-site cron child as an `RLIMIT_CPU` ceiling of `ceil(cpu_max × timeout)` **CPU-seconds** — the kernel SIGKILLs the process once it has *consumed* that much CPU time (distinct from, and additive to, the wall-clock `timeout`). This is a per-process CPU-*time* budget, not a core-count / share ceiling: a single-threaded PHP child, whose CPU time cannot exceed wall time, is effectively bounded by `timeout` and only a multi-threaded or sub-core (`cpu_max < 1`) job trips it earlier. A true per-core / aggregate CPU share cap (cgroup `cpu.max`) is a planned follow-up. |

### `[[cron.jobs]]`

Each array-of-tables entry is one operator-defined job. Every field is validated
at startup (fail-closed, naming the job).

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `name` | string | *(required)* | Unique identifier — the lease key, metric label, and log key. |
| `site` | string | *(none)* | The vhost to run as. Present ⇒ runs as that tenant on the site's HRW owner. Absent ⇒ "siteless", runs on the elected cluster leader only. A site requires `[server] sites_dir` and an existing vhost directory. |
| `schedule` | string | *(required)* | Five-field cron (`minute hour day-of-month month day-of-week`), one-minute granularity. |
| `timezone` | string | `[cron] timezone` | Per-job IANA timezone override. |
| `command` | list | *(required)* | The command argv (never a shell string). A first element ending in `.php` runs via `ephpm php --site` (DB bridge bound); otherwise via `ephpm exec --site` (sandbox), or spawned directly for a siteless job. A `.php` command with no `site` is a config error. |
| `timeout` | string | `"1h"` | Wall-clock cap (`ms`/`s`/`m`/`h`/`d`); the child is killed when exceeded. Must be greater than zero. |
| `concurrency_policy` | string | `"forbid"` | Overlap policy: `forbid`, `allow`, or `replace` (Kubernetes `concurrencyPolicy`). |
| `starting_deadline` | string | *(unset)* | Kubernetes `startingDeadlineSeconds`. **Unset ⇒ no catch-up** (only the current tick fires). Set ⇒ the single most-recent missed tick within the window fires. |
| `suspend` | bool | `false` | Kubernetes `suspend`: parsed and listed, but never fires. |
| `memory_max` | string | `[cron] memory_max` | Per-job override of the section memory ceiling (same syntax; `"0"`/`"unlimited"`/`"none"` opts this job out). |
| `cpu_max` | float | `[cron] cpu_max` | Per-job override of the section CPU ceiling in cores (`0` opts this job out). |

The status endpoint is `GET /_ephpm/cron` (read-only, gated like
`/_ephpm/db/backup`); `POST /_ephpm/cron/run/<name>` triggers a job now (a
credential is required on every node). The `ephpm cron` CLI wraps both.

## `[opcache]`

Governs the cluster-wide OPcache invalidation watcher (Phase 1 of the
[OPcache clustering roadmap](/roadmap/opcache-clustering/)). When enabled,
every PHP request checks `opcache:version:<vhost>` in the in-process KV
store and, when the value has advanced since this node last saw it, runs
`opcache_invalidate()` for every cached script under the vhost's docroot
before executing the request. The lookup is one atomic load plus one
`DashMap::get` — sub-microsecond in the fast path.

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `cluster_invalidation` | bool | (auto) | Watch the KV store for invalidation events. Unset defaults to `true` when `[cluster] enabled = true`, `false` otherwise. Applies to per-request mode only (`[php] mode = "per_request"`); worker mode logs a WARN at startup and skips the watcher. |

The companion CLI is `ephpm deploy` / `ephpm cache reset` — both write
the version key via the RESP listener, so `[kv.redis_compat] enabled = true`
is required for the CLI to reach the running server. See the roadmap
page for the wire semantics.

## See also

- [Environment variables](environment-variables/) — how to override any of these via `EPHPM_*`
- [`crates/ephpm-config/src/lib.rs`](https://github.com/ephpm/ephpm/blob/main/crates/ephpm-config/src/lib.rs) — definitive source
