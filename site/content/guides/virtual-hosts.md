# Virtual Hosts

ePHPm supports multi-tenant hosting through directory-based virtual hosts. Each domain gets its own document root, its own isolated KV store, its own private temp/session directory, and — when `[db.sqlite] dir` is configured — its own database file. No per-site configuration files needed — the directory structure IS the config.

## How It Works

```toml
[server]
listen = "0.0.0.0:8080"
document_root = "/var/www/default"   # fallback site (optional)
sites_dir = "/var/www/sites"         # vhost directory
```

When a request comes in, ePHPm matches the `Host` header against directories in `sites_dir`:

```
Request: Host: alice-blog.com
  → Look for /var/www/sites/alice-blog.com/
  → Found? Serve from that directory (or the web root its override
           declares), with that site's own KV store,
           temp/session directory and (with [db.sqlite] dir) database
  → Not found? Fall back to server.document_root (or 404 if not configured).
               An unmatched host is NOT a tenant: it gets no per-site database,
               no per-site DB credentials and no KV keyspace.
```

### Directory Convention

```
/var/www/
  default/                        # fallback site (marketing, signup page)
    index.php
    wp-content/
  sites/
    alice-blog.com/               # site container for alice-blog.com
      index.php                   # ...which is also its docroot, because
      wp-content/                 #    WordPress's web root IS its app root
    bobs-recipes.com/             # site container for bobs-recipes.com
      index.php
      wp-content/
    cool-photos.net/              # site container for cool-photos.net
      index.php
      wp-content/
```

Adding a site: create a directory named after the domain, drop WordPress in it.
Removing a site: delete the directory. Requests to that domain hit the fallback.

### Per-site document root (frameworks with a `public/` directory)

By default a vhost directory **is** the web root, which is right for WordPress — its web root and its application root are the same directory. It is wrong for every framework that keeps code above the web root. A Laravel or Symfony checkout served this way publishes `composer.json`, `vendor/`, `config/` and `storage/logs/laravel.log` over HTTP, and a Laravel log routinely contains stack traces carrying env values and database credentials. (`.env` and `.git` happen to be covered because `[server.static]` `hidden_files` defaults to `"deny"`, and an ePHPm deploy manifest — `ephpm.yaml`/`.yml`/`.json` — because `deploy_manifests` defaults to `"deny"`; nothing else is.)

Point `[server] site_overrides_dir` at a directory and drop one file per site into it:

```toml
[server]
sites_dir          = "/var/www/sites"
site_overrides_dir = "/var/lib/ephpm/site-overrides"   # NOT inside sites_dir
```

```toml
# /var/lib/ephpm/site-overrides/alice-blog.com.toml
document_root = "public"    # relative to the site container
```

The file understands `document_root` here, [`auto_prepend_file`](#per-site-auto_prepend_file-bootstrap-one-site-before-every-request) below, the [`[env]`](#env-per-site-environment-the-container-model) table of per-site environment variables, and the [`[preview_auth]`](#preview_auth-the-access-gate) section that turns the preview access gate on for one vhost. A key ePHPm does not know is ignored with a warning; a key it knows with a value it cannot honour takes that site out of service. See [Failure modes](#failure-modes-a-broken-override-takes-the-site-out-of-service).

```
/var/www/sites/alice-blog.com/     ← the site CONTAINER
  composer.json                    ← no longer reachable over HTTP
  vendor/                          ← no longer reachable over HTTP
  storage/logs/laravel.log         ← no longer reachable over HTTP
  public/                          ← the WEB ROOT
    index.php
```

A site with no override file is completely unaffected: the container stays its document root, exactly as before. Nothing changes for an existing deployment until you write an override.

**`open_basedir` stays the site container — this is the point.** PHP served from `public/index.php` still does `require __DIR__.'/../vendor/autoload.php'` on its first line, and that must keep working. So an override moves the **HTTP surface** only; the **PHP sandbox** remains the whole container:

| | Without an override | With `document_root = "public"` |
|---|---|---|
| Served over HTTP | the whole container | `public/` only |
| `$_SERVER['DOCUMENT_ROOT']` | the container | `<container>/public` |
| `open_basedir` | the container + its private state root | **the container** + its private state root (unchanged) |
| `require '../vendor/autoload.php'` | works | **works** |
| Per-site database, KV keyspace, sessions, temp | keyed by site key | unchanged — they follow the tenant, not its web root |

The per-vhost temp/session state root is derived from the container too, so adding an override to a live site does **not** orphan its existing sessions and uploads.

#### The override directory must not be tenant-writable

This is the whole security property. A vhost's `open_basedir` includes its own container by design, so a file placed *inside* a site container can be rewritten by that site's own PHP — a tenant would be choosing its own routing. ePHPm therefore **refuses to start** if `site_overrides_dir` is inside `sites_dir`, and never reads anything from inside a tenant's checkout to decide routing. Keep the directory owned by the operator (or the provisioning daemon), not by the deployed application.

For the same reason ePHPm does not read an application's own manifest (`ephpm.yaml` or similar). A provisioning daemon that consumes such a manifest is welcome to *derive* these override files from it; ePHPm only ever reads the derived, operator-owned artifact.

#### Naming: the filename is the canonical site key

The file must be `<site-key>.toml`, where `<site-key>` is the [canonical site key](#site-identity-the-canonical-site-key) — the same validated `[a-z0-9._-]` string that names the vhost directory, selects `<dir>/<key>.db` and derives the `pdo_mysql` credential. For `Host: alice-blog.com` served from `/var/www/sites/alice-blog.com/`, that is `alice-blog.com.toml`.

**An override under any other name is not read at all**, and the site serves its container. This is the one override failure that cannot fail closed — a file ePHPm never opens is indistinguishable from no file — so it is *reported* instead: startup names every `*.toml` in the directory whose stem matches no known vhost.

```
WARN per-site override files that match no virtual host discovered at startup —
     these are NOT being read, and any site they were meant for is serving its
     whole container   files=preview-1234
```

If you are generating these files from a provisioning system, make sure it uses the same identifier it used for the vhost directory. A daemon writing `preview-1234.toml` for a vhost named `pr-42-owner-repo` produces a fleet that silently ignores every override it writes. The warning is harmless for a vhost created after startup and discovered lazily, or for leftovers from torn-down sites.

#### Failure modes: a broken override takes the site out of service

An override that **cannot be honoured makes that one site answer `503`** with `Retry-After: 2`, rather than falling back to serving its container.

That is the opposite of what earlier versions did, and the reason is worth stating plainly. `document_root` is a *narrowing* instruction — you wrote it to stop serving `vendor/` and `storage/logs/laravel.log`. Falling back to the container when it cannot be applied is safe for *availability* and the **wrong direction for containment**: a provisioning daemon interrupted mid-write, or one typo in a path, published exactly the files the override existed to hide, with a warning nobody read and a green health check. A site that is briefly down during its own provisioning is normal; a site that briefly publishes its `.git` and its database credentials is not.

| Situation | Result |
|---|---|
| No override file for this site | Container is the web root (the normal case) |
| Provisioning daemon down or lagging, override not yet written | **Container is the web root** — the site serves its whole checkout until the override lands |
| `document_root = "."`, `""`, or the key absent | Container is the web root (the explicit spelling of "no separate web root") |
| Override is malformed TOML, or half-written | **503**, `ERROR` at startup, `WARN` per request |
| Override exists but cannot be read (permissions, I/O) | **503** |
| `document_root` is absolute, contains `..`, or has a drive prefix | **503** |
| `document_root` names a missing directory, or a file | **503** |
| `document_root` is a symlink resolving outside the container | **503** |
| `auto_prepend_file` names a path outside the container, a directory, or a missing file | **503** |
| `auto_prepend_file` set while `[php] mode = "worker"` | Key ignored with a `WARN`; the site still serves (see below) |
| `[env]` has a non-string value, an empty name, or a name ePHPm injects (`DB_*`, `WS_*`, `EPHPM_*`, `HTTP_*`, `PHP_AUTH_*`, `DATABASE_URL`, or a core CGI var such as `REMOTE_ADDR` / `HTTPS` / `SCRIPT_FILENAME` / `DOCUMENT_ROOT`) | **503** |
| Override contains keys this ePHPm version doesn't know | Ignored — with a `WARN` naming the file, the site, every unrecognised key, and a "did you mean" hint. Recognised keys still apply |

Row two remains the one to recognise in production: **a site unexpectedly serving `composer.json` and `vendor/` means its override is missing entirely**, which ePHPm cannot distinguish from a site that has none. Only a file that *exists* and is broken produces a 503. Startup names both cases: `grep` the boot log for `per-site document root overrides applied` and for `per-site overrides that cannot be honoured`.

Two consequences worth planning for:

- **Write override files atomically** (write to a temp file, then rename). A non-atomic write has a window in which the file is truncated, and during that window the site 503s instead of serving.
- **Upgrading to this behaviour can surface latent breakage.** A site whose override has been quietly broken — and quietly serving its whole container — starts returning 503 after the upgrade. That is the point, but check the boot log for `per-site overrides that cannot be honoured` after rolling it out.

**Why an unknown key is still tolerated when every `ephpm.toml` section rejects one.** This is the one config surface in ePHPm that is not `deny_unknown_fields`, and the leniency is now as narrow as it can be: everything ePHPm *understood and could not do* fails closed, per the table above. What stays lenient is only a key it did not understand at all. Three things separate that from `ephpm.toml`:

- **Different author, different release cadence — by design.** `ephpm.toml` is written by the operator who chose the binary. This file is written by a separate provisioning program, deliberately (that is the whole point of it being a *derived, operator-owned artifact*), so the assumption that the config author knows which binary they are running does not hold.
- **The skew has a direction, and it is the bad one.** In the motivating deployment the daemon is built from source on demand while ePHPm comes from tagged releases, so the *writer leads the server*. Under strict parsing, the next daemon release that adds a key would take every site it manages off its web root simultaneously, from a routine deploy of a different program. A missing feature is better than a fleet outage.
- **The strict reaction is unbounded here.** For `ephpm.toml`, strict means one node fails to start while the operator is watching it. Here it would mean every site failing at once, asynchronously, on a running fleet.

A schema-version field in the file was considered as the "make skew explicit" answer and rejected: it renames the problem. A daemon adding a key must bump the version or the key fails closed; bumping it makes every server that does not know that version reject the file — the same outage with a nicer message. What did change is the silence: a misspelled `documnet_root` now names itself in the log, next to the site it broke, with a suggestion.

Overrides are re-read at most every 2 seconds, so writing, editing or removing one takes effect on a running server within that window — on sites discovered at startup as well as previews created later. No restart, no filesystem watcher.

Note that the declared path is validated as if hostile — relative only, no `..`, canonicalized and required to resolve inside the container — even though the writer is trusted. "The provisioning daemon validated it" is a claim about another program's current behaviour, not something ePHPm can enforce.

### Per-site `auto_prepend_file` (bootstrap one site before every request)

`[php] ini_file` / `ini_overrides` are **process-global**, so an `auto_prepend_file` set there fires for every tenant at one fixed path — useless in a fleet where each site is a different application. The override file gives a single vhost its own:

```toml
# /var/lib/ephpm/site-overrides/pr-42-owner-repo.toml
document_root     = "."                      # this repo has no separate web root
auto_prepend_file = ".preview-env.php"       # relative to the site CONTAINER
```

The named file runs at global scope immediately before that vhost's script, on every PHP request to that site — PHP's own `auto_prepend_file`, scoped to one tenant. The motivating case is a preview host injecting per-deployment environment into an app whose document root *is* its repository root, where there is nowhere else to put a bootstrap hook:

```php
<?php // .preview-env.php
$_SERVER['EPHPM_SEED_TOKEN'] = '…';
putenv('APP_ENV=preview');
```

**Where to put the file.** The path is resolved against the **site container**, not the web root — the same base `document_root` uses — precisely so a secret-bearing bootstrap file can live *above* the web root where no URL reaches it:

```
/var/www/sites/alice-blog.com/
  .preview-env.php     ← above the web root: not reachable over HTTP at all
  public/
    index.php
```

When the document root *is* the container (`document_root = "."`), name the file with a leading dot. `[server.static]` `hidden_files` defaults to `"deny"`, so `GET /.preview-env.php` is refused — and `hidden_files` gates *serving*, never PHP's own `include`, so the prepend still runs.

**What it can and cannot do.** A prepend runs inside the tenant's own request, so it inherits that tenant's `open_basedir`, temp and session directories, OPcache vhost, database session and KV keyspace. It has exactly the reach that tenant's `index.php` already has, and not one byte more:

| | Behaviour |
|---|---|
| Path base | The site **container** (may be above the document root) |
| Refused | Absolute paths, drive prefixes, `..`, backslashes, anything resolving outside the container (including through a symlink), a directory, a missing file |
| `open_basedir` | Unchanged — the container. A prepend lives *inside* the sandbox; it cannot widen it |
| Scope | Global, like PHP's own `auto_prepend_file` — variables it defines are visible to the application script |
| Working directory | PHP `chdir`s to the primary script's directory first, exactly as for a stock `auto_prepend_file` |
| Relationship to the global setting | A per-site value **replaces** the global `[php]` one for that request. A site that declares none keeps whatever the global config set |
| Worker mode | **Not supported.** The worker script owns the request loop, so there is no per-request prepend position — the key is ignored with a `WARN` naming the site. Use the framework's own middleware (PSR-15 / Octane) |
| Failure at validation | The site **refuses to serve** (503) — running without the environment it was told to inject is the silent wrong answer this key exists to fix |
| Failure at runtime | If the file is deleted after validation, PHP's `require` of it is fatal and the request 500s |

Two independent boundaries keep this contained. ePHPm canonicalizes the declared path and requires it to resolve inside the container before handing it to PHP. PHP then opens it through its stream layer, which checks the **realpath** against `open_basedir` — and `open_basedir` is derived from the container and is never override-controlled. So a tenant that swaps a validated prepend file for a symlink out of its container after the check has run gets a fatal at include time, not a read.

Adding, changing or removing the key takes effect within the same 2-second window as `document_root`, with no restart. Startup names every site that has one: `grep` the boot log for `per-site auto_prepend_file overrides applied`.

**One reporting wrinkle.** After a site's prepend is *withdrawn*, `ini_get('auto_prepend_file')` inside that site can still return the old path for the life of the process, even though nothing is prepended any more. The value PHP executes from is cleared — the string `ini_get` reports lags behind it. It is confined to the site that had the prepend (another vhost reads empty, verified by driving both tenants through a single shared PHP thread), and it affects reporting only. Trust the behaviour, not `ini_get`, and check the boot log to see what is actually in effect.

### `[preview_auth]`: the access gate

A preview at `<label>.preview.example.com` resolves for anyone who knows the hostname. The `[preview_auth]` section turns the [Preview Access Gate](/roadmap/preview-access-gate/) on for one vhost, so an unauthenticated request is redirected to a GitHub-OAuth login and the content — a script **or** a static file — is never served. It is enforced in the request phase on **both** the static and PHP paths, fail-closed.

```toml
# <site_overrides_dir>/<site-key>.toml   (operator-owned, written by the provisioning daemon)
document_root = "public"

[preview_auth]
session_secret = "env:EPHPM_PREVIEW_SESSION_SECRET"   # HS256 key; env:/file:/literal
login_url      = "/_ephpm/auth/github/login"          # the github-auth issuer's login endpoint
repo           = "acme/web"                           # per-preview authz target (optional)
# optional: cookie, issuer, audience, require_https, require_site,
#           share_param, share_epoch, share_revocation, return_to_param, site_param,
#           exempt_paths (not needed for the default /_ephpm/auth/ endpoints)
```

- **`session_secret`** is the HS256 key ePHPm verifies sessions with — the *same* key the `github-auth` **issuer** (a global `[[middleware]]` mount) signs them with. Use an `env:NAME` or `file:/abs/path` **reference** so the secret is not a literal in this tenant-derived file and both halves name one source of truth. It must resolve to ≥ 32 bytes.
- **`repo`** (optional, `owner/name`) is this preview's authorization target for the issuer's `access = "per-preview"` mode. The router carries it to the `github-auth` issuer on a trusted channel (never a request header) so the issuer authorizes each preview against its own PR's base repo instead of one coarse fleet-wide check — see the [github-auth guide](/guides/github-auth-middleware/#per-preview-authorization-access--per-preview). It is **not** given to the per-site verifier, and a malformed value fails the site closed (503). Omit it when the issuer is in the default `access = "fixed"` mode.
- **Only the enforcement half lives here.** The OAuth issuer — and its GitHub App `client_id`/`client_secret` and per-repo access check — stays in the global mount, never in this file. Putting a client secret in a tenant-derived file would defeat the very trust boundary this directory exists for.
- **Fail-closed.** A missing/short/unresolvable `session_secret`, or a missing `login_url`, takes the one preview **out of service (503)** rather than serving it ungated — the same narrowing rule `document_root` follows. Unknown keys inside the section are tolerated (reported), so a newer provisioning daemon can add one without a fleet outage.
- **Reachability.** The router routes the `/_ephpm/auth/` sub-namespace to the middleware chain, so `github-auth`'s default endpoints work: login at `/_ephpm/auth/github/login`, callback at `/_ephpm/auth/github/callback` (the URL to register in the GitHub OAuth App). The gate never runs on `/_ephpm/auth/`, so no `exempt_paths` entry is needed for the defaults.
- **Share links.** A `via:"share"` capability token (short `exp`, per-`jti` KV revocation, per-site epoch) admits a stakeholder who lacks repo access, as the cookie or `?ephpm_share=<token>`. It is a **bearer capability** — see the [roadmap page](/roadmap/preview-access-gate/) for the threat model, revocation, and the switchboard contract.

### `[env]`: per-site environment (the container model)

Because the process environment is [scrubbed before PHP starts](/guides/multi-tenant-hardening/#environment-scrubbing-finding-f1), a tenant sees none of the operator's environment. The `[env]` table is how you give one vhost back the variables *its* app needs — the per-site half of a container's environment model: the host environment is hidden, and each tenant gets only what its operator declared.

```toml
# <site_overrides_dir>/<site-key>.toml   (operator-owned)
document_root = "public"

[env]
APP_ENV   = "production"
APP_DEBUG = "false"
FEATURE_X = "1"
# A value may instead be `file:<absolute-path>`, resolved to the file's trimmed
# contents — keep a secret out of this (tenant-influenced) file:
SECURITY_SALT = "file:/etc/ephpm/secrets/security_salt"
```

- **Injected per request, into that vhost's `$_SERVER` only** — thread-local, exactly like the `DB_*` credentials ePHPm already injects. It is **never** written into the process `environ`, so one tenant's declared env is invisible to another tenant's PHP (and to `getenv()` process-wide). Read it as `$_SERVER['APP_ENV']`; the same `$_SERVER`-first pattern the `DB_*` variables use (see [Multi-tenant `pdo_mysql`](/guides/multi-tenant-pdo-mysql/)).
- **Values must be strings.** A non-string value, an empty name, or a name ePHPm injects itself takes the one site out of service (503) — a key ePHPm understood and could not honour, the same fail-closed rule `document_root` follows. The rejected names are `DB_*`, `WS_*`, `EPHPM_*`, `HTTP_*`, `PHP_AUTH_*`, `DATABASE_URL`, and the request's core CGI variables (`REMOTE_ADDR`, `HTTPS`, `SCRIPT_FILENAME`, `DOCUMENT_ROOT`, `HTTP_HOST`, …). An `[env]` entry is merged into `$_SERVER` after those, and `php_register_variable` is last-wins, so allowing one would let a vhost spoof the client address, scheme or script path — ePHPm's own value must win.
- **A value may be a literal or a `file:` reference.** A value spelled `file:<absolute-path>` is resolved to that file's **trimmed** contents, so the secret itself never sits in this (tenant-influenced) override file — the recommended shape for `SECURITY_SALT`, API keys and the like. The target is **confined** to `[server] site_secrets_dir` (default `/etc/ephpm/secrets`): the path must be **absolute**, its canonical form (after `..` and symlinks are resolved) must be **inside** the secrets directory, it must be a **regular file** of at most **64 KiB**, and it must be readable by the `run_as_user` uid. A target that fails any of these — out of bounds, missing, unreadable, a directory, too large, non-UTF-8, or empty after trimming — is **skipped** with a `WARN` naming the variable and the path (never the contents), and the app's own "X is not set" check fires rather than the site or a cron being taken down. A bare `file:` with no path is an operator mistake and fails the site closed. This confinement is why a `file:` target outside the secrets directory is a disclosure the resolver refuses, not a convenience.
- **Operator-owned, not tenant-owned.** Like the rest of this file it lives outside `sites_dir`; a tenant cannot write it. It is still the right place for a secret an app reads from `$_SERVER` — unlike the (scrubbed) process environment, it never leaks to another tenant.

### Other per-site configuration

Beyond the document root, `auto_prepend_file` and `[preview_auth]`, per-site configuration is intentionally minimal. What's discovered per site from `sites_dir` is the site container plus that site's `index_files` and `fallback`. Settings — PHP limits, timeouts, security rules — come from the global `ephpm.toml` and apply to every site. Per-site *state* (database, KV keyspace, temp and session storage) is separated automatically; it is not something you configure per site.

**The override file is deliberately not an `ini` channel.** It carries a small set of named, typed keys, and an arbitrary INI table is refused rather than unimplemented. In the deployment this mechanism exists for, the operator's daemon derives the file from a manifest committed *inside the tenant's repository* — so every value in it is transitively tenant-influenced. `open_basedir`, `include_path`, `sys_temp_dir`, `upload_tmp_dir`, `session.save_path` and `error_log` are precisely the directives ePHPm derives per vhost to keep tenants apart, and a file that could set them would hand that boundary to the thing it defends against. `auto_prepend_file` is safe under the opposite argument: it can only ever name a file *inside* the tenant's own container.

So if one site needs a larger `memory_limit`, raise the global value in `ephpm.toml`; if one site needs longer to run, raise the global `[php] max_execution_time` (natively enforced on Linux ZTS builds — see [Signal handling and `max_execution_time`](/architecture/http/#signal-handling-and-max_execution_time)) and, above it, the `[server.timeouts] request` hard 504 backstop. A bounded set of named, individually-clamped per-site resource knobs may arrive later; a free-form `ini` table will not.

### SQLite Database Location

Set `[db.sqlite] dir` and each virtual host gets its **own** database file at `<dir>/<site-key>.db`, opened lazily on that site's first query — the tenant-isolation boundary, since Turso has no per-schema ACL. `dir` is **required** in multi-site single-node mode; ePHPm fails closed rather than share one database between tenants. Both routes reach it: the native `ephpm_db_*` bridge (routed by the request's site) and stock `pdo_mysql` (routed by a per-site credential — see [Multi-tenant `pdo_mysql`](/guides/multi-tenant-pdo-mysql/)).

With `[cluster]` enabled, per-site databases are off by default: the database is clustered and **shared** across tenants, and startup warns about it. Set `[db.sqlite.replication] per_site = true` to keep per-site isolation on a cluster — each site's database replicates to every node, and writes are forwarded to the site's current owner (chosen by rendezvous hashing, so a node failure moves only that node's sites). Forwarding covers both routes — the native `ephpm_db_*` bridge and stock `pdo_mysql` — so reads and writes work on any node. This is **experimental** (the Turso engine is Beta upstream, and multi-node behaviour is unit-tested rather than validated on a live cluster). See [`[db.sqlite.replication]`](/reference/config/#dbsqlitereplication-clustered-mode-only).

### Host Matching

| Request Host | Directory checked | Result |
|-------------|-------------------|--------|
| `alice-blog.com` | `/var/www/sites/alice-blog.com/` | Serve from site directory |
| `www.alice-blog.com` | `/var/www/sites/www.alice-blog.com/` | Serve if exists, else fallback |
| `unknown.com` | `/var/www/sites/unknown.com/` | Not found → fallback to `document_root` |
| No Host header | — | Fallback to `document_root` |

Port numbers and trailing dots are stripped before matching, and the host is lowercased. The match is exact — no wildcard or regex patterns. To make one site answer to more than one hostname (`www.`, an `api.` subdomain, a vanity or legacy domain), map the extra names onto it with [`[server.host_map]`](#host-aliases-serverhost_map) below; a symlinked directory also works but creates a *second* tenant with its own database and keyspace.

### Host aliases (`[server.host_map]`)

One site directory, several hostnames. `[server.host_map]` is an exact-host → site-key table consulted **before** everything above:

```toml
[server]
sites_dir            = "/var/www/sites"
sites_domain_suffix  = ".whatsupnails.com"     # optional; the two coexist

[server.host_map]
"api.whatsupnails.com" = "admin"               # /var/www/sites/admin/ also answers api.
"www.whatsupnails.com" = "whatsupnails.com"    # apex + www are one tenant
"legacy-shop.example"  = "shop"                # keep an old domain alive during a migration
```

Resolution order for a request `Host`, after port/trailing-dot stripping and lowercasing:

1. **`host_map` exact hit** — the mapped site key is the *only* candidate. `api.whatsupnails.com` resolves `admin/` even if an `api/` directory (via the suffix) or an `api.whatsupnails.com/` directory exists; the map is authoritative for that host.
2. Otherwise the existing path: `sites_domain_suffix` stripped, then the literal host, as directory names under `sites_dir`.
3. Otherwise `document_root`, with no tenant identity.

What an alias does **not** change:

- **The site key stays canonical.** `api.whatsupnails.com` resolves to the key `admin`, and every per-tenant identity in the [Site Identity](#site-identity-the-canonical-site-key) table — `admin.db`, the `admin` KV keyspace, `DB_USER = admin`, the `admin` temp/session root, the `admin` OPcache vhost — follows that key. Nothing is ever named after the alias host, so `Host: api.whatsupnails.com` and `Host: admin.whatsupnails.com` are one tenant with one database (the same invariant issue #290 established for the suffix).
- **PHP still sees the real host.** `$_SERVER['HTTP_HOST']` (and `SERVER_NAME`) carry the request's own `Host`, not the site key — an app can branch on `api.` versus the main host, generate absolute URLs for the domain the visitor used, and serve a different route tree per hostname, all from one checkout.
- **Gates still apply.** An alias is validated like any other host: it must be a well-formed DNS name (the [Host Sanitization](#host-sanitization) rule), and `[server.request] trusted_hosts`, when set, must list it or the request is answered `421` before resolution runs. Mapping a host does not trust it.

Fail-closed at startup (`ephpm serve` refuses to start, naming the entry): `host_map` without `sites_dir`; an alias that is not a bare, port-free DNS name of `[a-z0-9._-]` labels; two aliases that normalize to one host (`API.example.com` and `api.example.com.`); a target that is not a canonical site key (uppercase, `..`, a path). Aliases are matched case-insensitively.

Whether the target **directory exists** is checked when the server starts (`WARN` per alias whose site has no directory under `sites_dir`) rather than refused, because sites are discovered lazily and a provisioning daemon may create the directory after startup. Until it exists the alias resolves like an unknown host — `document_root`, no per-site database, credentials or KV keyspace — and the router logs a `WARN` naming the alias and the missing site about once a minute while requests keep arriving. It never falls back to a directory named after the alias.

Not in this release: a *list* of `sites_domain_suffix` values, and a per-site `hosts = [...]` key in the [override file](#per-site-document-root-frameworks-with-a-public-directory). `host_map` covers both cases with one more line per hostname.

### Site Identity (the canonical site key)

The key that matched above is the tenant's **whole** identity, not just its document-root lookup. Everything per-tenant is derived from that one value:

| Derived from the site key | Where it lands |
|---|---|
| Site container | `<sites_dir>/<site-key>/` |
| Document root | the container, or the subdirectory its [override](#per-site-document-root-frameworks-with-a-public-directory) declares |
| Per-site override file | `<[server] site_overrides_dir>/<site-key>.toml` |
| Database file | `<[db.sqlite] dir>/<site-key>.db` |
| Private temp + session directory | `<system temp>/ephpm-vhosts/<label>-<digest>` (from the site container) |
| `pdo_mysql` credential | `DB_USER = <site-key>`, `DB_PASSWORD` derived per site |
| KV keyspace and RESP credential | `EPHPM_REDIS_USERNAME = <site-key>` |

Two consequences worth stating explicitly:

- **Every name that reaches a site is the same tenant.** With `[server] sites_domain_suffix = ".localhost"`, `Host: blog.localhost`, `Host: blog` and `Host: BLOG.LOCALHOST:8080` all resolve to `blog` — one document root, one `blog.db`, one session directory, one set of credentials. (Until issue #290 the database key was derived separately and kept the suffix, so a tenant addressed both ways silently used two database files.) A [`[server.host_map]`](#host-aliases-serverhost_map) alias is one more name for the same key: `api.whatsupnails.com → admin` derives the `admin` identity, never an `api.whatsupnails.com` one.
- **An unmatched host is not a tenant.** It serves `document_root`, but it has no site key, so it gets no per-site database and no `DB_*` credentials — a client cannot create `<anything>.db` by inventing a `Host` header (issue #291). `ephpm_db_*` on the fallback docroot reports `no per-site database context for this request`. The same applies to the KV store: an unmatched host gets no KV store and no `EPHPM_REDIS_*` credentials. Its `ephpm_kv_*` calls return their failure value with a `no per-site KV context for this request` warning, once per request. Previously each distinct `Host` header created its own KV store, which was never freed. If you want the fallback site to have a database or a KV keyspace, give it a real vhost directory.

### Host Sanitization

The `Host` header is used to pick a directory under `sites_dir`, so it is validated before it is ever joined onto that path. A host is only accepted as a vhost key if — after port/trailing-dot stripping and lowercasing — it is a non-empty series of DNS-style labels drawn from `[a-z0-9._-]` with no empty label. Anything else (a `..` segment, a `/` or `\`, a NUL, or any other non-DNS character) is rejected with **404 Not Found** before routing.

This holds independently of `[server.request] trusted_hosts` (which is empty by default), so it cannot be bypassed by leaving that list unset. It prevents a crafted header such as `Host: ../../../../../etc` from escaping `sites_dir` and serving arbitrary host files, and `Host: ../some-dir` from pointing the document root — and PHP execution — at an arbitrary directory. Well-formed but unmatched hosts are unaffected: they still fall back to `document_root` as shown above.

Single-site deployments (no `sites_dir`) never join the `Host` header onto the filesystem, so no host validation is applied there.

## Architecture

### Single Process, Shared Thread Pool

All sites share one ephpm process and the dedicated PHP execution pool. A request to `alice-blog.com` and a request to `bobs-recipes.com` are handled by the same threads — the router sets the correct document root and database before dispatching to PHP.

```
   ┌──────────────────── ePHPm (single process) ────────────────────┐
   │                                                                │
   │   ┌──────────────────────────────┐                             │
   │   │ Router                       │ ──── no match ──────────────┼──► Fallback site
   │   │ (Host → site directory)      │                             │    /var/www/default
   │   └──────────────┬───────────────┘                             │
   │                  │                                             │
   │                  ▼                                             │
   │   ┌──────────────────────────────┐                             │
   │   │ PHP Threads (ZTS)            │                             │
   │   │ (shared execution pool)      │                             │
   │   └──────────────┬───────────────┘                             │
   │                  │                                             │
   │   ┌──────────────┴───── Shared Backend ─────────────┐          │
   │   │                                                 │          │
   │   │   litewire → Turso → global [db.sqlite].path    │          │
   │   │   (all sites, one database)                     │          │
   │   │                                                 │          │
   │   └─────────────────────────────────────────────────┘          │
   │                                                                │
   └────────────────────────────────────────────────────────────────┘
```

This is efficient — 20 sites don't need 20x the threads. Any execution-pool thread can serve any site.

### One litewire Listener, One Database Per Site

One litewire MySQL frontend serves every site; the *backend* is per site. PHP on any site connects to `127.0.0.1:3306` as usual, and the connection's database is fixed by the credential it authenticates with — the MySQL handshake carries no `Host`, so the tenant is proven by a per-site password rather than claimed by a name. A listener per site was rejected deliberately: every tenant runs in one process as one OS user, so neither a port (enumerable) nor a unix socket (identical permissions) separates them. See [Multi-tenant `pdo_mysql`](/guides/multi-tenant-pdo-mysql/).

## Resource Usage

### Memory (single-node, all sites share workers)

| Sites | Typical memory | Notes |
|-------|---------------|-------|
| 1 | ~270 MB | Baseline (4 workers) |
| 5 | ~300 MB | Small per-site overhead (KV store, file cache) |
| 10 | ~330 MB | Idle sites use near-zero extra memory |
| 20 | ~390 MB | The thread pool doesn't grow with site count |

All sites share one SQLite database and one thread pool, so memory grows only with actively cached data — not with the number of directories in `sites_dir`.

### CPU

Shared across all sites. A 2 vCPU machine handles ~20-40 total req/s across all sites combined, regardless of how many sites exist. Individual site throughput depends on how the traffic is distributed.

### Disk

| Component | Per site |
|-----------|----------|
| WordPress installation | 60-80 MB |
| SQLite database (typical blog) | 10-100 MB |
| Uploads (images, media) | Varies |

20 WordPress sites fit comfortably on a 40 GB SSD.

## Clustered Mode with Virtual Hosts

Virtual hosts work with clustered SQLite (experimental Turso CDC replication). Because every site shares the single global database, each node replicates exactly one database's CDC stream in-process regardless of how many vhosts exist — replication cost does not grow with site count, and there is no separate database-server process.

The tradeoff is granularity: the whole shared database replicates as a unit. You can't cluster one site and leave the rest single-node.

**Recommendation:** Use single-node SQLite for multi-tenant hosting. Back up with the built-in [`[db.sqlite.backup]`](/reference/config/#dbsqlitebackup) (per-site snapshots to object storage every `interval`, restored with `ephpm db restore`), crash-consistent volume snapshots, or a stop-and-copy of the database file — **not** Litestream/LiteFS, which are built for stock SQLite and lock ePHPm out of a Turso file ([why](/architecture/database/engines/#backups-and-why-external-sqlite-tools-lock-the-file)). If you need more, consider:

- Enable clustering — the shared database replicates across nodes as one unit
- Move high-traffic sites to an external MySQL via the DB proxy
- Run a separate ephpm instance (with its own database) for sites with different HA needs

## Filesystem Isolation (temp & sessions)

In multi-tenant mode each virtual host also gets its own private temp and session storage, so tenants cannot read, enumerate, or overwrite each other's temp files, uploads, or PHP session files.

### How It Works

For each vhost, ephpm derives a private state root `<system-temp>/ephpm-vhosts/<label>-<digest>` from the resolved (traversal-safe) **site container** — stable per site across restarts, distinct for every site, and unchanged by a [document-root override](#per-site-document-root-frameworks-with-a-public-directory). Its `tmp/` and `sessions/` subdirectories are created once per site (`0700` on Unix). The root is kept across restarts, so a live site keeps its sessions; when a site's directory is deleted, its state root (identified by a `.ephpm-site` marker ePHPm writes into it) is removed at the next start once it is at least 24 hours old, and only while `sites_dir` itself exists. Every request routed to that vhost runs with:

| PHP directive | Value | Effect |
|---|---|---|
| `open_basedir` | `<site-container>` + `<state-root>` | the **only** temp path in the sandbox is this vhost's own state root — never the shared system temp. The container, not the web root, so PHP can `require` from above the web root |
| `sys_temp_dir` / `upload_tmp_dir` | `<state-root>/tmp` | `tempnam()` and file uploads land in the site's own temp |
| `session.save_path` | `<state-root>/sessions` | the default `files` session handler writes each site's sessions to its own directory |

Because `open_basedir` no longer contains the shared system temp dir, even an absolute-path read of another tenant's temp or `sess_*` file is denied by PHP. `session.save_path` and `upload_tmp_dir` are re-read per request, so sessions persist correctly within a site across its own requests while staying invisible to other sites. This is the fix for the shared-`/tmp` cross-tenant read/write and session-hijack issue (#276).

Single-site deployments (no `sites_dir`) are unchanged: `open_basedir` stays off and PHP keeps its default system-temp behaviour for temp files and sessions.

> Note: `open_basedir` is an in-process boundary, not a kernel/container boundary. It is the right control for cooperating tenants and defence-in-depth; to host **untrusted** per-PR code you still want a real per-preview isolation boundary (container/VM or per-uid + namespace).

## Metrics and the request timeline need a credential

`/metrics` and `/_ephpm/requests` are node-wide. The first carries every
tenant's SQL digests and vhost names; the second, every vhost's recent request
paths. Every tenant's PHP runs on the node and can reach loopback, internal
ports and unix sockets, so no IP rule can keep it away from these endpoints.
**On a multi-site node both answer `403` until a credential is configured**,
and startup logs an ERROR naming the missing setting:

```toml
[server.metrics]
enabled = true
token = "<long random string>"   # Prometheus sends Authorization: Bearer <token>

[server.diagnostics]
token = "<another random string>"  # only needed if request_log is on
```

The alternative to a token is an mTLS metrics listener (`[server.metrics]
listen`, `tls_cert`, `tls_key`, `client_ca`). Set tokens in the config file, not
in `EPHPM_*` environment variables, because tenant PHP can read the server's
environment with `getenv()`.

- Probes are unaffected: `/_ephpm/health`, `/_ephpm/ready` and
  `/_ephpm/primary` stay open.
- `ephpm dev --sites` is exempt.

For the full model see
[access to internal endpoints](/reference/config/#access-to-internal-endpoints).
For copy-paste Prometheus configs see
[Scraping with Prometheus](/reference/metrics/#scraping-with-prometheus).

## Multi-tenant hardening preset

`open_basedir` closes cross-tenant *filesystem* reads, but several other PHP userland channels can cross the tenant boundary inside one shared ZTS process. A hostile-PHP-userland pentest confirmed that, on top of the shell-exec baseline (`disable_shell_exec`), a specific denylist closes **every** cross-tenant confidentiality/integrity channel it found. That denylist is the `multi_tenant_hardening` preset, and it is **on by default in multi-tenant mode** (whenever `[server] sites_dir` is set — same defaulting as `open_basedir` / `disable_shell_exec`).

### What it disables

On top of the shell-exec family, the preset extends the generated `php.ini`'s `disable_functions` with:

| Group | Functions | Channel it closes |
|---|---|---|
| Persistent socket | `pfsockopen` | `EG(persistent_list)` is keyed `host:port` with no tenant component and survives request end on the shared ZTS worker — one tenant could reuse (and read/write) another tenant's live, authenticated persistent socket (Redis `pconnect`, mysqli `p:`). This is a **persistence** leak; it stays disabled regardless of any external egress control. |
| Raw-socket reachability | `fsockopen` | A **non-persistent** raw socket — no cross-tenant persistence risk; blocking it is purely a reachability control (stop a tenant dialing arbitrary hosts). **Lifted when [`network_egress_externally_managed`](/reference/config/#serversecurity) is set**, because egress is then enforced below PHP and `stream_socket_client`/`curl` reach the same destinations anyway. Blocked by default. |
| SysV IPC | `shm_attach`, `shm_get_var`, `shm_put_var`, `shm_remove`, `shm_detach`, `shm_has_var`, `sem_get`, `sem_acquire`, `sem_release`, `sem_remove`, `msg_get_queue`, `msg_send`, `msg_receive`, `msg_remove_queue`, `msg_set_queue`, `msg_stat_queue` | A global kernel IPC namespace keyed by integer; one shared uid ⇒ full cross-tenant read/write. |
| Process control | `pcntl_fork`, `pcntl_signal`, `pcntl_alarm`, `pcntl_wait`, `pcntl_waitpid`, `pcntl_async_signals`, `pcntl_signal_dispatch`, `pcntl_sigprocmask`, `pcntl_sigwaitinfo`, `pcntl_sigtimedwait`, `posix_kill`, `posix_setuid`, `posix_setgid`, `posix_seteuid`, `posix_setegid` | Fork-bomb + fd/secret inheritance into a child, whole-process signals, and process-credential changes. |
| OPcache flush | `opcache_reset`, `opcache_compile_file` | `opcache_reset()` flushes **every** tenant's bytecode from the shared cache; `opcache_compile_file()` compiles arbitrary files into it. |
| Misc | `dl`, `mail` | Runtime extension loading; mail relay from the shared identity. |

It also sets two INI directives:

- `mysqli.allow_persistent = 0` — closes the mysqli persistent path the same way disabling `pfsockopen` closes the raw-socket one.
- `opcache.restrict_api = <unreachable sentinel>` — refuses **all** OPcache userland API calls (including `opcache_invalidate` / `opcache_get_status`, which the `disable_functions` list also removes). **This is emitted only when `[opcache] cluster_invalidation` is off.** ePHPm's own cluster invalidator calls those two functions through the function table, and `restrict_api` keys its check on the executing script path, so it would block ePHPm too. With cluster invalidation **on**, `restrict_api` is not set and `opcache_invalidate`/`opcache_get_status` stay callable by tenants — a metadata/per-file-invalidation residual (never a full `opcache_reset`, which stays disabled). ePHPm logs this residual at startup.

### It composes with your `disable_functions` — it never clobbers it

The effective `disable_functions` is the **union** of the preset (and `disable_shell_exec`) with any `disable_functions` you supply in `[php] ini_overrides`. Add your own entries and they stay disabled *alongside* ePHPm's:

```toml
[php]
ini_overrides = [
  # Disable pcntl_fork AND your own additions; both survive.
  ["disable_functions", "phpinfo,dl_local"],
]
```

> Historically ePHPm appended its own `disable_functions` line *after* the operator's, and PHP's last-wins INI semantics silently discarded the operator's list. That is fixed: a single composed `disable_functions` line is emitted, so operator additions are always kept.

### The cost: persistent connections

Disabling `pfsockopen` and setting `mysqli.allow_persistent = 0` **turns off persistent connections** — Redis `pconnect`, mysqli `p:` hosts, and any raw persistent socket. Non-persistent connections are unaffected: `stream_socket_client`, ordinary PDO/mysqli connections, and curl all keep working, and ePHPm's own per-request KV bridge and per-site `pdo_mysql` are unchanged. (`fsockopen` is *also* a non-persistent connection — it is blocked by default only as a reachability control, and [`network_egress_externally_managed`](/reference/config/#serversecurity) lifts it when egress is enforced at the network/kernel layer.) For most WordPress/Laravel workloads the practical loss is Redis object-cache persistence (each request reconnects). To keep persistent connections at the cost of the cross-tenant channels above, opt out:

```toml
[server.security]
multi_tenant_hardening = false
```

> This is **not** a denylist against bugs real apps depend on: `unserialize`, `preg_*`, etc. are *not* disabled. The one structural residual the denylist cannot close is a whole-process crash (e.g. a deep recursive object-graph free overflowing the C stack) — that is a shared-fate availability problem, not a confidentiality one, and needs per-tenant process isolation, which the single-process model does not provide.

## Hosting a legacy `.htaccess` app (Sendy)

ePHPm's default `fallback` is perfect for a single-front-controller framework (Laravel, WordPress, CakePHP). A **pre-front-controller** app — many top-level scripts plus pretty URLs cleaned onto them by Apache `RewriteRule`s — needs two things working together: a `fallback` entry for the generic `/word → word.php` case, and [`[[rewrite]]` rules](/reference/config/#rewrite-rules-rewrite) for the capture-and-query cases. [Sendy](https://sendy.co/) 7.1.6 is the worked example.

Sendy's `.htaccess`:

```apache
RewriteRule ^([a-zA-Z0-9-]+)$ $1.php [L]              # /subscribe -> subscribe.php
RewriteRule ^l/([a-zA-Z0-9/]+)$ l.php?i=$1 [L]        # click tracking
RewriteRule ^t/([a-zA-Z0-9/]+)$ t.php?i=$1 [L]        # open tracking
RewriteRule ^w/([a-zA-Z0-9/]+)$ w.php?i=$1 [L]        # web version
RewriteRule ^unsubscribe/(.*)$ unsubscribe.php?i=$1 [L]
RewriteRule ^subscribe/(.*)$ subscribe.php?i=$1 [L]
```

Its click/open/unsubscribe links are **multi-segment** — a click URL is `/l/<subscriberID>/<linkID>/<campaignID>` — and the receiving script reads `$_GET['i']` and splits on `/`. So the captured value legitimately contains slashes and must land in `QUERY_STRING` intact.

### Rule 1 is a `fallback` entry, not a rewrite

The generic `^([a-zA-Z0-9-]+)$ → $1.php` rule is just "if `/name` has no file but `/name.php` does, run it". Add `"$uri.php"` to the `fallback` chain and you get it for free — including the `!-f` "only if the file exists" behaviour, which fallback resolution already has:

```toml
[server]
fallback = ["$uri", "$uri/", "$uri.php", "/index.php?$query_string"]
```

Now `GET /subscribe` reaches `subscribe.php`, `GET /login` reaches `login.php`, and `GET /` still serves `index.php`. Do **not** fold this into `[[rewrite]]`.

### Rules 2–6 are `[[rewrite]]` rules

These strip a path prefix and move the remainder into `$_GET['i']` — the capture-and-query case `fallback` cannot express. In **single-site** mode they go under `[server]`:

```toml
[server]
document_root = "/var/www/sendy"
fallback = ["$uri", "$uri/", "$uri.php", "/index.php?$query_string"]

[[server.rewrite]]
regex = "^/l/([a-zA-Z0-9/]+)$"
to    = "/l.php?i=${1}"

[[server.rewrite]]
regex = "^/t/([a-zA-Z0-9/]+)$"
to    = "/t.php?i=${1}"

[[server.rewrite]]
regex = "^/w/([a-zA-Z0-9/]+)$"
to    = "/w.php?i=${1}"

[[server.rewrite]]
regex = "^/unsubscribe/(.*)$"
to    = "/unsubscribe.php?i=${1}"

[[server.rewrite]]
regex = "^/subscribe/(.*)$"
to    = "/subscribe.php?i=${1}"
```

`GET /l/AAA/BBB/CCC` now runs `l.php` with `$_GET['i'] === "AAA/BBB/CCC"` and `$_SERVER['QUERY_STRING'] === "i=AAA/BBB/CCC"` — slashes preserved, no redirect. A rewritten `POST /subscribe/x` still delivers its body to `subscribe.php`.

**Multi-tenant:** if Sendy is one vhost among many under `sites_dir`, put the five `[[rewrite]]` rules (spelled `[[rewrite]]`, not `[[server.rewrite]]`) in that vhost's [override file](/reference/config/#per-site-override-files-site_overrides_dir), `<site_overrides_dir>/sendy.toml`. They then apply to the `sendy` vhost only; other tenants are untouched. The `$uri.php` fallback stays in `[server]` and is shared.

See the [`[[rewrite]]` reference](/reference/config/#rewrite-rules-rewrite) for the full semantics (capture syntax, containment, the ReDoS bound, and why a path-regex reverse proxy can't produce the query).

## Dropping root (`run_as_user`)

Every tenant's PHP runs in one process. By default that process keeps whatever uid it was started with — and if you start it as root (to bind :80/:443), **all tenants run as root**, so `open_basedir` is the only confidentiality wall with no kernel behind it. `run_as_user` removes the root-escalation blast radius: ePHPm binds privileged ports, starts the DB proxies, opens the generated `php.ini`, and creates its runtime directories **as root**, then permanently drops the whole process to an unprivileged uid/gid before it serves a single request.

```toml
[server]
run_as_user = "www-data"   # numeric uid ("1000") or a username
run_as_group = "www-data"  # optional; defaults to the user's primary group
```

Mechanics and limits:

- **Process-wide, not per-thread.** The drop is `setgroups` + `setgid` + `setuid`; glibc broadcasts it to every thread, so all tokio/PHP threads change together. It happens before any request runs, so no request-carrying thread can race it. ePHPm verifies the drop took (fails closed if euid is still 0) and that root cannot be regained.
- **Single non-root uid — NOT per-tenant.** This removes root escalation, but every tenant still shares this one uid. Cross-tenant isolation still rests on `open_basedir` + the hardening denylist above, not on kernel permissions. Per-tenant uids require per-tenant **processes**, which this model does not have.
- **Directory ownership.** Before dropping, ePHPm `chown`s the directories it keeps writing to afterwards — `[db.sqlite] dir` (per-site database files), the per-vhost temp/session base (`<tmpdir>/ephpm-vhosts`), and the ACME cache directory — to the target uid/gid.
- **Required by default in multi-tenant mode.** As of the F3 hardening, a multi-tenant deployment (`sites_dir` set) that runs as root with **no** `run_as_user` **fails to start** — see [`require_privilege_drop`](/reference/config/#server). Set `run_as_user`, or set `require_privilege_drop = false` to acknowledge running as root with no drop. After the drop, ePHPm also self-applies a Landlock sandbox to the PHP engine ([`self_sandbox`](/reference/config/#server)). Both are covered in [Multi-tenant hardening → What ePHPm self-enforces](/guides/multi-tenant-hardening/#what-ephpm-self-enforces).
- **Unix only.** On Windows, or when the process is not started as root, the setting is ignored with a startup warning (a drop can only happen from root).

## Resource limits (run ePHPm under a cgroup)

The denylist and privilege drop cover cross-tenant confidentiality/integrity. **Availability** (one tenant starving or OOM-killing the shared process) is a resource-limit problem, and because all tenants share one process it must be bounded from **outside** PHP:

- **Memory.** PHP's `memory_limit` is per-request. The aggregate ceiling is `memory_limit × concurrent PHP executions`, which can exceed the pod's memory and OOM-kill everyone. Set a cgroup `memory.max` on the pod/container and size `[php] concurrency` (the pool size and concurrency cap, below) and `[php] memory_limit` so their product stays under it. A tenant script cannot raise its own `memory_limit` above `[php] memory_limit_max` (default: the configured `memory_limit`), so size against that ceiling — and against PHP's [hard memory limit](/reference/config/#phps-hard-memory-limit), 2 × it by default.
- **Concurrency.** `[php] concurrency` caps concurrent PHP executions process-wide — it is the size of the dedicated execution pool (php-fpm `max_children` semantics — requests past the cap queue, subject to the request timeout). This is a **global** cap, not per-tenant: it bounds total memory/CPU but does not stop one busy tenant from monopolizing the slots. A per-tenant concurrency cap is not yet implemented; until it is, give hostile-adjacent tenants their own ePHPm process/pod.
- **Request timeout.** `[server.timeouts] request` and `[php] max_execution_time` bound how long any one request holds a worker slot, so a slow-loop tenant cannot hold the pool indefinitely.
- **Process limits.** A cgroup `pids.max` and an `RLIMIT_NOFILE` (`nofile`) ceiling bound fork/fd exhaustion at the OS layer (the process-shared fd table is not per-tenant).

## KV Store Isolation

In multi-tenant mode, each virtual host gets its own physically separate KV store. Not key prefixing — a completely separate `DashMap`. PHP applications don't need any code changes, and RESP (Redis protocol) connections are also isolated per-site via AUTH.

### How It Works

When `sites_dir` is configured, ephpm creates a `MultiTenantStore` that manages per-site `Store` instances. Each site's store is created lazily on the first request — same pattern as the vhost directory discovery.

```php
// PHP on alice-blog.com:
ephpm_kv_set("cache:page:home", $html);
// Stored in alice-blog.com's DashMap as "cache:page:home"

// PHP on bobs-recipes.com:
ephpm_kv_get("cache:page:home");
// Looks in bobs-recipes.com's DashMap → not found (physically separate)
```

Keys are stored exactly as PHP sends them — no prefixes, no munging. The isolation is physical, not logical. A site's store is a completely separate data structure.

### Native middleware sees the same per-site store

A mounted [native middleware](/guides/native-middleware/)'s `kv_get`/`kv_set`/`kv_incr_ttl` resolve the **serving vhost's** store too — the same `Arc<Store>` that vhost's PHP reaches. So a rate limiter is per-tenant without prefixing anything, and a module can read a key the site's own PHP wrote. Which vhost is decided by the canonical site key the router resolved, never re-derived from the `Host` header, so it always agrees with the database file and the RESP credential.

A request whose `Host` matched no vhost has no tenant identity and falls back to the process-global store rather than minting a keyspace from the header. Middleware that genuinely needs node-wide state — operator-owned config a tenant must not be able to rewrite — uses the explicit `kv_*_global` accessors (ABI minor 3).

### Per-Site Memory Limits

Each site store has its own memory limit and eviction policy. One site filling its cache doesn't evict another site's data:

```toml
[kv]
memory_limit = "64MB"   # per-site limit (each site gets up to this much)
```

### Single-Site Mode

When `sites_dir` is not configured, all KV operations go to the global store. No `MultiTenantStore` is created. Zero overhead.

### RESP Protocol (Redis-Compatible) with AUTH

The RESP protocol listener supports per-site isolation via the Redis `AUTH` command. Multi-tenant auth requires a `[kv] secret` — and in multi-tenant mode it is **mandatory**: enabling `[kv.redis_compat]` with `sites_dir` set but no `[kv] secret` is a **hard startup error** (fail closed). Without the secret, per-site AUTH scoping can't be derived and the listener would serve one shared global store to every tenant, so ePHPm refuses to start rather than expose it. Set the secret, or leave `[kv.redis_compat] enabled = false` (the default) and use the per-vhost `ephpm_kv_*` PHP functions.

```toml
[kv]
secret = "generate-a-long-random-string"   # enables multi-tenant HMAC auth

[kv.redis_compat]
enabled = true
listen = "127.0.0.1:6379"
```

A RESP connection authenticates with **two** arguments — the site's hostname plus a password derived from the secret: `HMAC-SHA256(kv.secret, hostname)`. ePHPm injects that derived password into each site's PHP environment as `EPHPM_REDIS_PASSWORD`, so PHP Redis clients can authenticate without hardcoded credentials:

```
redis-cli -p 6379
AUTH alice-blog.com <derived_password>
SET cache:page:home "<html>..."
GET cache:page:home   → "<html>..."
```

When `[kv] secret` is set, unauthenticated connections are rejected with `NOAUTH` — they do **not** fall back to the default store. The single-argument form `AUTH <password>` does not select a site store: it is the **operator** path to the process-global store (what native middleware reads), active only when `[kv.redis_compat] password` is set, and reachable only with that operator password — never a tenant's derived one. See [KV RESP → Reaching the process-global store](/reference/kv-resp/#reaching-the-process-global-store-multi-tenant).

### Architecture

```
PHP (alice-blog.com)                PHP (bobs-recipes.com)
  │                                   │
  ├─ ephpm_kv_set("key", "val")       ├─ ephpm_kv_set("key", "val")
  │                                   │
  ▼                                   ▼
SAPI bridge                         SAPI bridge
  ├─ site store = alice's DashMap     ├─ site store = bob's DashMap
  ├─ store.set("key", "val")          ├─ store.set("key", "val")
  │                                   │
  ▼                                   ▼
MultiTenantStore
  ├─ "alice-blog.com" → DashMap { "key" → "val" }
  ├─ "bobs-recipes.com" → DashMap { "key" → "val" }
  └─ default → DashMap (global, single-site fallback)
```

### RESP connection flow

```
RESP client connects → AUTH alice-blog.com <derived_password>
  → verify password == HMAC-SHA256(kv.secret, "alice-blog.com")
  → MultiTenantStore.auth_site("alice-blog.com")
  → returns alice's Store
  → all subsequent commands operate on alice's DashMap only
(no AUTH while [kv] secret is set → NOAUTH error)
```

## Fallback Site as Marketing Funnel

The fallback `document_root` serves requests for any domain not matched by `sites_dir`. This is useful for hosting businesses:

```
/var/www/default/
  index.php    → "Start your blog today! Sign up at hosting.example.com"
```

When a customer cancels and their site directory is removed, traffic from existing backlinks, bookmarks, and search engine rankings flows to your marketing page instead of a dead 404. Free inbound traffic to your signup funnel.

### Lifecycle

```
1. Customer signs up for alice-blog.com
   → Create /var/www/sites/alice-blog.com/
   → Install WordPress
   → Site is live within ~2 seconds (no restart — the router re-checks
     unknown hosts after a short negative-lookup TTL)

2. Customer is active
   → Requests to alice-blog.com served from site directory
   → SQLite database grows organically

3. Customer cancels
   → Archive /var/www/sites/alice-blog.com/ (backup the .db file)
   → Delete directory
   → Traffic to alice-blog.com hits fallback marketing page

4. Domain expires / new customer
   → Create directory again for new owner
   → Fresh WordPress install
```

## Configuration Reference

```toml
[server]
listen = "0.0.0.0:8080"

# Fallback document root for unmatched Host headers.
# Omit to return 404 for unknown domains.
document_root = "/var/www/default"

# Virtual host directory. Each subdirectory is named after a domain.
# Omit to disable vhosting (single-site mode).
sites_dir = "/var/www/sites"

# Global PHP settings (shared by all sites)
[php]
concurrency = 4
memory_limit = "128M"

# Per-site databases: one <site-key>.db per virtual host (required in
# multi-site mode — ePHPm will not share one database between tenants).
[db.sqlite]
dir = "/var/lib/ephpm/dbs"
max_open_dbs = 256

# One MySQL listener for every tenant; the database is fixed by the
# per-site credential injected into that site's $_SERVER.
[db.sqlite.proxy]
mysql_listen = "127.0.0.1:3306"
```

Environment variable overrides:

```bash
EPHPM_SERVER__SITES_DIR=/var/www/sites
EPHPM_SERVER__DOCUMENT_ROOT=/var/www/default
```

## Deployment Example: 20-Blog Hosting on Hetzner CAX11

**VM:** Hetzner CAX11 — 2 ARM vCPUs, 4 GB RAM, 40 GB SSD — $3.69/mo

```toml
[server]
listen = "0.0.0.0:8080"
document_root = "/var/www/marketing"
sites_dir = "/var/www/sites"

[php]
concurrency = 4
memory_limit = "64M"

[kv]
memory_limit = "64MB"
```

Use ePHPm's built-in ACME for TLS. For a fixed set of hosts, the default TLS-ALPN-01 challenge issues per-host certificates with every hostname listed explicitly in `[server.tls] domains`. For **many** hosts under one parent — the typical multi-tenant / preview case — set `challenge = "dns-01"` with a `dns_provider` (Cloudflare, Linode, DigitalOcean, AWS Route 53, or Google Cloud DNS) and request a **wildcard** certificate such as `*.preview.example.com`: one cert covers every subdomain and stays under Let's Encrypt's rate limit. See [TLS / ACME → DNS-01](/guides/tls-acme/#dns-01-challenge-wildcards). A reverse proxy (Caddy, with automatic HTTPS per domain) in front is still an option if you prefer to terminate TLS elsewhere.

**Capacity:**
- 20 WordPress blogs
- ~390 MB memory used
- ~20-40 req/s total throughput
- $0.18/mo per site
- Zero ops: one binary, one config file, automated backups via Hetzner snapshots

## Implementation Phases

### Phase 1: Directory-Based Routing (implemented)

Host header → site directory mapping with per-site document roots, plus per-site KV store isolation (`MultiTenantStore`). All sites share the PHP thread pool. (Per-site databases followed in a later release — see below.)

| Step | Change | File |
|------|--------|------|
| 1 | Add `sites_dir: Option<PathBuf>` to `ServerConfig` | `ephpm-config/src/lib.rs` |
| 2 | Add `SiteConfig` struct and site registry `HashMap<String, SiteConfig>` to `Router` | `ephpm-server/src/router.rs` |
| 3 | Scan `sites_dir` at startup, populate registry from directory names | `ephpm-server/src/router.rs` |
| 4 | Add `resolve_site()` — extract Host header, strip port/trailing dot, lowercase, lookup in registry | `ephpm-server/src/router.rs` |
| 5 | Thread per-site `document_root` through `resolve_fallback()`, `probe_path()`, `handle_php()` | `ephpm-server/src/router.rs` |
| 6 | Unit tests: site resolution, fallback, port stripping, case insensitivity | `ephpm-server/src/router.rs` |

When `sites_dir` is not configured, the router behaves identically to today (single-site mode). Zero cost path — the `sites` HashMap is empty and `resolve_site()` returns the global defaults.

### Phase 1b: Per-Site Databases (implemented)

| Feature | Description |
|---------|-------------|
| Per-site SQLite | Each site gets its own database file at `<[db.sqlite] dir>/<site-key>.db`, opened lazily and bounded by an LRU (`max_open_dbs`). Single-node only |
| Per-site `pdo_mysql` | One MySQL listener, per-site credentials (`DB_USER` / `DB_PASSWORD` injected per request); the connection's database is fixed by the credential it authenticates with |
| Per-site temp + sessions | Each vhost gets a private state root; `open_basedir` contains only that vhost's own directories |

### Phase 2: Per-Site Overrides (partly implemented)

| Feature | Status |
|---------|--------|
| Operator-owned `<site-key>.toml` in `[server] site_overrides_dir` | **Implemented** — carries `document_root`, `auto_prepend_file`, a `[preview_auth]` gate, `[security] capabilities`, and `[[rewrite]]` rules. See [Per-site document root](#per-site-document-root-frameworks-with-a-public-directory), [Per-site `auto_prepend_file`](#per-site-auto_prepend_file-bootstrap-one-site-before-every-request) and [Hosting a legacy `.htaccess` app](#hosting-a-legacy-htaccess-app-sendy) |
| Per-site `[[rewrite]]` rules | **Implemented** — regex rewrite with capture + query output, for legacy `.htaccess` apps. Also accepted under `[server]` for single-site mode. See [Rewrite rules](/reference/config/#rewrite-rules-rewrite) |
| Per-site `index_files` / `fallback` | Not implemented. No consumer has asked for it; the global values apply to every site |
| Per-site PHP resource limits (`memory_limit`, `max_execution_time`) | Not implemented. If it lands it will be named, typed, individually-clamped fields — **not** a free-form `ini` table, for the reason given in [Other per-site configuration](#other-per-site-configuration) |
| Per-site metrics | Not implemented — a `host` label on Prometheus metrics for per-site traffic visibility |

The earlier design for this phase put a `site.toml` **inside** the site directory. That was abandoned: a vhost's `open_basedir` includes its own container, so a config file placed there is rewritable by that site's own PHP. The shipped mechanism reads only an operator-owned file outside `sites_dir`.

### Phase 3: Operational Features (future)

| Feature | Description |
|---------|-------------|
| Hot reload | Detect new/removed site directories without restart (via `notify` or periodic rescan) |
| Per-site resource limits | Memory and CPU quotas per site to prevent noisy neighbors |
| Site provisioning API | REST API to create/delete sites, manage domains |
