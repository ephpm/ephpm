//! E2E test helpers for ephpm.
//!
//! This crate is excluded from the workspace and is built as part of the
//! bare-process E2E path (`cargo xtask e2e`) or the opt-in Kind path
//! (`cargo xtask k8s-e2e`).
//!
//! Two use modes:
//!
//! - **xtask-managed** — `cargo xtask e2e` spawns ephpm processes and sets
//!   `EPHPM_URL` / `EPHPM_CLUSTER_URL_*` in the environment; test files just
//!   call [`required_env`] to read those. This is what every historical test
//!   under `tests/*.rs` already does.
//!
//! - **self-managed** — a test that wants its own topology can construct a
//!   [`SingleNodeFixture`] or [`ClusterFixture`] directly. Both spawn ephpm
//!   as child processes under a per-fixture [`tempfile::TempDir`] and kill
//!   the children on drop. Requires the `EPHPM_BINARY` env var; tests should
//!   skip gracefully when it is unset so the whole crate still compile-checks
//!   without a built binary.

use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use tempfile::TempDir;

/// Bearer token the E2E configs set as `[server.metrics] token` /
/// `[server.diagnostics] token` on every multi-site (`sites_dir`) node.
///
/// A multi-site node refuses `/metrics` and `/_ephpm/requests` (403) unless a
/// credential is configured, because every tenant's PHP can reach the
/// listener. The token is fixed (these nodes are throwaway, loopback-bound) and
/// sent on every scrape: a single-site node with no token configured ignores
/// the header, so one helper works on both kinds of node.
pub const E2E_METRICS_TOKEN: &str = "e2e-metrics-token-not-for-production";

/// GET an internal data endpoint (`/metrics`, `/_ephpm/requests`) with the
/// E2E bearer token. See [`E2E_METRICS_TOKEN`].
///
/// # Errors
///
/// Propagates the request error.
pub async fn get_metrics(url: &str) -> reqwest::Result<reqwest::Response> {
    reqwest::Client::new().get(url).bearer_auth(E2E_METRICS_TOKEN).send().await
}

/// Read an environment variable or panic with a helpful message.
pub fn required_env(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} environment variable must be set"))
}

/// Path to the ephpm binary for tests that spawn their own topology.
///
/// Returns `None` when `EPHPM_BINARY` is unset — callers should treat that as
/// "skip, no binary available" so the test file still compiles and links in
/// environments without a full release build (e.g. `cargo test --no-run` on
/// a fresh checkout).
pub fn ephpm_binary_env() -> Option<PathBuf> {
    std::env::var_os("EPHPM_BINARY").map(PathBuf::from)
}

/// A single ephpm process bound to 127.0.0.1.
///
/// Dropping the fixture SIGTERMs (then SIGKILLs) the child and removes the
/// scratch directory.
pub struct SingleNodeFixture {
    child: Option<Child>,
    base_url: String,
    http_port: u16,
    binary: PathBuf,
    config_path: PathBuf,
    _tempdir: TempDir,
}

impl SingleNodeFixture {
    /// Spawn an ephpm on a free-ish port under `127.0.0.1` and wait for its
    /// health endpoint.
    ///
    /// `docroot` is the directory ephpm will serve — typically
    /// `crates/ephpm-e2e/tests/docroot` or its own scratch dir.
    pub async fn start(ephpm_binary: &Path, docroot: &Path) -> Result<Self> {
        Self::start_with(ephpm_binary, docroot, "").await
    }

    /// [`start`](Self::start) with extra TOML appended to the generated
    /// config. `extra_toml` may use the `{DATA_DIR}` placeholder (the
    /// fixture's scratch data directory, already TOML-escaped), so a suite
    /// can point a feature at a path that dies with the fixture.
    pub async fn start_with(ephpm_binary: &Path, docroot: &Path, extra_toml: &str) -> Result<Self> {
        // Ports stay *held* by live probe sockets (see `PortReserver`) until
        // the moment this fixture spawns its child, so nothing else on the box
        // can be handed one in between.
        let lease = PortReserver::new().lease(&[PortKind::Tcp, PortKind::Tcp])?;
        let (http_port, mysql_port) = (lease.port(0), lease.port(1));

        let tmp = tempfile::Builder::new()
            .prefix("ephpm-e2e-single-")
            .tempdir()
            .context("create tempdir")?;
        let data_dir = tmp.path().join("data");
        fs::create_dir_all(&data_dir).context("create data dir")?;

        let config = format!("{SINGLE_NODE_TEMPLATE}\n{extra_toml}\n")
            .replace("{HTTP_PORT}", &http_port.to_string())
            .replace("{MYSQL_PORT}", &mysql_port.to_string())
            .replace("{DATA_DIR}", &escape_toml(&data_dir))
            .replace("{DOCROOT}", &escape_toml(docroot));

        let config_path = tmp.path().join("ephpm.toml");
        fs::write(&config_path, config).context("write config")?;

        // Hand the ports off: release the probes and spawn in the same breath.
        lease.release();
        let child = spawn_serve(ephpm_binary, &config_path, tmp.path(), http_port, &[]).await?;

        Ok(Self {
            child: Some(child),
            base_url: format!("http://127.0.0.1:{http_port}"),
            http_port,
            binary: ephpm_binary.to_path_buf(),
            config_path,
            _tempdir: tmp,
        })
    }

    /// Base URL (`http://127.0.0.1:<port>`) for HTTP clients.
    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Stop the node gracefully (`SIGTERM`, the same path a rolling deploy
    /// takes) and start it again on the same ports with the same config and
    /// data directory. Returns once the restarted node reports healthy.
    ///
    /// Everything a graceful stop does — draining, the WAL checkpoint, the
    /// KV snapshot — happens before the new process starts, so a suite can
    /// assert on what survives a restart.
    pub async fn restart(&mut self) -> Result<()> {
        if let Some(mut child) = self.child.take() {
            tokio::task::spawn_blocking(move || terminate(&mut child))
                .await
                .map_err(|e| anyhow!("join error: {e}"))?;
        }
        let tmp = self._tempdir.path().to_path_buf();
        let child = spawn_serve(&self.binary, &self.config_path, &tmp, self.http_port, &[]).await?;
        self.child = Some(child);
        Ok(())
    }

    /// The fixture's scratch directory (config, logs, `data/`).
    #[must_use]
    pub fn scratch_dir(&self) -> &Path {
        self._tempdir.path()
    }
}

/// Spawn `ephpm serve --config <config>` with its logs in `dir`, and wait for
/// its health endpoint on `http_port`. Logs are opened in append mode so a
/// restarted node's output follows the previous run's. `env` is added to the
/// child's environment (on top of the inherited one).
async fn spawn_serve(
    binary: &Path,
    config_path: &Path,
    dir: &Path,
    http_port: u16,
    env: &[(String, String)],
) -> Result<Child> {
    let stdout = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("stdout.log"))
        .context("open stdout log")?;
    let stderr = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("stderr.log"))
        .context("open stderr log")?;
    let mut child = Command::new(binary)
        .args(["serve", "--config"])
        .arg(config_path)
        .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr))
        .spawn()
        .with_context(|| format!("spawn ephpm ({})", binary.display()))?;

    wait_for_health(&mut child, http_port, Duration::from_secs(15)).await.with_context(|| {
        format!(
            "ephpm on 127.0.0.1:{http_port} never healthy — check {}",
            dir.join("stderr.log").display()
        )
    })?;
    Ok(child)
}

impl Drop for SingleNodeFixture {
    fn drop(&mut self) {
        if let Some(child) = self.child.as_mut() {
            terminate(child);
        }
    }
}

/// A self-managed, multi-tenant **per-site** node for exercising
/// `ephpm db import` end to end.
///
/// `ephpm db import --site` requires per-site mode (`[server] sites_dir` +
/// `[db.sqlite] dir`), which [`SingleNodeFixture`]'s single-database template
/// does not provide — hence a dedicated fixture rather than an `extra_toml`
/// tweak. It is built in two phases so the import can run **offline**
/// (direct-open, the preferred transport) before any server exists:
///
/// 1. [`prepare`](Self::prepare) lays down an isolated scratch tree — one
///    vhost directory holding the supplied `index.php`, a per-site database
///    directory, and a config — and reserves the HTTP/MySQL ports, but starts
///    nothing.
/// 2. [`import`](Self::import) runs `ephpm db import` as a subprocess against
///    that config while no server holds the file open.
/// 3. [`serve`](Self::serve) starts the node so the imported rows can be read
///    back over HTTP.
///
/// Everything lives under a per-fixture [`TempDir`] and dies with it: no shared
/// node, no interaction with sibling suites (#288/#295).
pub struct DbImportFixture {
    child: Option<Child>,
    base_url: String,
    http_port: u16,
    kv_port: u16,
    binary: PathBuf,
    config_path: PathBuf,
    site: String,
    lease: Option<PortLease>,
    /// The operator-owned per-site overrides directory (a sibling of
    /// `sites_dir`). Empty unless a suite calls
    /// [`write_site_override`](Self::write_site_override).
    overrides_dir: PathBuf,
    /// The confined secrets directory (`[server] site_secrets_dir`) every
    /// per-site override `file:` indirection is allowed to read from. A suite
    /// that exercises a `file:`-referenced secret must drop it in HERE (not in
    /// `overrides_dir`), or the resolver confines it out.
    secrets_dir: PathBuf,
    /// Added to the environment of every subprocess this fixture spawns (the
    /// server and each CLI invocation) — e.g. `AWS_*` credentials for
    /// `[db.sqlite.backup]`, which are read from the environment only.
    env: Vec<(String, String)>,
    _tempdir: TempDir,
}

impl DbImportFixture {
    /// Lay down the scratch tree and config for site `site`, writing
    /// `vhost_index_php` as that vhost's `index.php`. Reserves ports but does
    /// not start the server (the import runs offline first).
    ///
    /// # Errors
    ///
    /// Fails if ports cannot be reserved or the scratch files cannot be
    /// written.
    pub fn prepare(ephpm_binary: &Path, site: &str, vhost_index_php: &str) -> Result<Self> {
        Self::prepare_with(ephpm_binary, site, vhost_index_php, "", &[])
    }

    /// [`prepare`](Self::prepare) with `extra_toml` appended to the generated
    /// config (a whole section such as `[db.sqlite.backup]`, scoped to this
    /// fixture and nothing else — #288/#295) and `env` added to every
    /// subprocess the fixture spawns. `extra_toml` may use the `{SCRATCH_DIR}`
    /// placeholder (the fixture's scratch directory, already TOML-escaped).
    ///
    /// # Errors
    ///
    /// As [`prepare`](Self::prepare).
    pub fn prepare_with(
        ephpm_binary: &Path,
        site: &str,
        vhost_index_php: &str,
        extra_toml: &str,
        env: &[(&str, &str)],
    ) -> Result<Self> {
        let mut reserver = PortReserver::new();
        // Three ports: HTTP, the MySQL listener, and the RESP (KV) listener —
        // the last so the `db shell` live `/kv` round-trip has a per-fixture,
        // non-clashing port rather than the default 6379. The `db_import` suite
        // never touches the KV listener; it is inert for that suite.
        let lease = reserver.lease(&[PortKind::Tcp, PortKind::Tcp, PortKind::Tcp])?;
        let (http_port, mysql_port, kv_port) = (lease.port(0), lease.port(1), lease.port(2));

        let tmp = tempfile::Builder::new()
            .prefix("ephpm-e2e-dbimport-")
            .tempdir()
            .context("create tempdir")?;
        let sites_dir = tmp.path().join("sites");
        let vhost = sites_dir.join(site);
        fs::create_dir_all(&vhost).context("create vhost dir")?;
        fs::write(vhost.join("index.php"), vhost_index_php).context("write vhost index.php")?;
        let db_dir = tmp.path().join("db");
        fs::create_dir_all(&db_dir).context("create db dir")?;
        // Operator-owned per-site overrides, a SIBLING of sites_dir (never
        // inside it — `Config::validate` refuses that). Empty by default, so
        // the mechanism is inert for every suite that writes no override file;
        // `write_site_override` drops one in for the suites that exercise it
        // (e.g. per-site `[env]` injection on the `php --site` CLI lane).
        let overrides_dir = tmp.path().join("site-overrides");
        fs::create_dir_all(&overrides_dir).context("create site-overrides dir")?;
        // The confined secrets directory every override `file:` target must
        // resolve inside. A sibling of sites_dir (never inside it), like the
        // overrides dir. Empty by default; a suite exercising a `file:` secret
        // drops it in here.
        let secrets_dir = tmp.path().join("site-secrets");
        fs::create_dir_all(&secrets_dir).context("create site-secrets dir")?;

        let config = format!("{DB_IMPORT_TEMPLATE}\n{extra_toml}\n")
            .replace("{HTTP_PORT}", &http_port.to_string())
            .replace("{MYSQL_PORT}", &mysql_port.to_string())
            .replace("{KV_PORT}", &kv_port.to_string())
            .replace("{SITES_DIR}", &escape_toml(&sites_dir))
            .replace("{OVERRIDES_DIR}", &escape_toml(&overrides_dir))
            .replace("{SECRETS_DIR}", &escape_toml(&secrets_dir))
            .replace("{DB_DIR}", &escape_toml(&db_dir))
            .replace("{SCRATCH_DIR}", &escape_toml(tmp.path()))
            .replace("{SITE}", site)
            .replace("{METRICS_TOKEN}", E2E_METRICS_TOKEN);
        let config_path = tmp.path().join("ephpm.toml");
        fs::write(&config_path, config).context("write config")?;

        Ok(Self {
            child: None,
            base_url: String::new(),
            http_port,
            kv_port,
            binary: ephpm_binary.to_path_buf(),
            config_path,
            site: site.to_string(),
            lease: Some(lease),
            overrides_dir,
            secrets_dir,
            env: env.iter().map(|(k, v)| ((*k).to_string(), (*v).to_string())).collect(),
            _tempdir: tmp,
        })
    }

    /// Write an operator-owned override file for this fixture's site
    /// (`<site-overrides>/<site>.toml`), the trusted file ePHPm reads for a
    /// vhost's `document_root` / `[env]` / `[[rewrite]]` / `[preview_auth]`. Use
    /// it to exercise per-site `[env]` injection: the same resolved environment
    /// must reach both an HTTP request and an `ephpm php --site` CLI run.
    ///
    /// # Panics
    ///
    /// Panics if the file cannot be written (a broken fixture, not a test
    /// condition).
    pub fn write_site_override(&self, toml: &str) {
        fs::write(self.overrides_dir.join(format!("{}.toml", self.site)), toml)
            .expect("write site override");
    }

    /// The per-site overrides directory (a sibling of `sites_dir`), for a suite
    /// that needs to drop in a `file:`-referenced secret beside the override.
    #[must_use]
    pub fn overrides_dir(&self) -> &Path {
        &self.overrides_dir
    }

    /// The confined secrets directory (`[server] site_secrets_dir`), where a
    /// suite drops a `file:`-referenced secret an override points at. A target
    /// outside this directory is confined out by the resolver, so a `file:`
    /// secret MUST live here.
    #[must_use]
    pub fn secrets_dir(&self) -> &Path {
        &self.secrets_dir
    }

    /// The site's database file: `<scratch>/db/<site>.db`. Exists only once
    /// something has written to the site (an import, a served request).
    #[must_use]
    pub fn db_path(&self) -> PathBuf {
        self._tempdir.path().join("db").join(format!("{}.db", self.site))
    }

    /// A `Command` for the fixture's binary carrying the fixture's extra
    /// environment — the one place every subprocess is built.
    fn command(&self) -> Command {
        let mut cmd = Command::new(&self.binary);
        cmd.envs(self.env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        cmd
    }

    /// Run `ephpm db <leading…> --site <site> --config <cfg> <trailing…>` as a
    /// subprocess and return its captured output — for the `db` subcommands
    /// that have no dedicated helper (`db backup list --json`,
    /// `db restore --from … --yes`). Whether the server must be up or down is
    /// the subcommand's business, not this method's.
    ///
    /// # Errors
    ///
    /// Fails if the subprocess cannot be spawned.
    pub fn db(&self, leading: &[&str], trailing: &[&str]) -> Result<std::process::Output> {
        self.command()
            .arg("db")
            .args(leading)
            .args(["--site", &self.site, "--config"])
            .arg(&self.config_path)
            .args(trailing)
            .output()
            .with_context(|| {
                format!("running `ephpm db {}` ({})", leading.join(" "), self.binary.display())
            })
    }

    /// Stop the served node (SIGTERM, then SIGKILL) so an offline-only command
    /// (`db restore`, `db import`) sees "the server is down"; also drops any
    /// port reservation still held, for the same reason as
    /// [`import`](Self::import). [`serve`](Self::serve) starts it again on
    /// the same ports and data.
    pub fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            terminate(&mut child);
        }
        if let Some(lease) = self.lease.take() {
            lease.release();
        }
        self.base_url = String::new();
    }

    /// The generated config file path.
    #[must_use]
    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    /// The site key this fixture serves.
    #[must_use]
    pub fn site(&self) -> &str {
        &self.site
    }

    /// The reserved RESP (KV) listener port.
    #[must_use]
    pub fn kv_port(&self) -> u16 {
        self.kv_port
    }

    /// Run `ephpm db query …` as a subprocess, returning its captured output.
    ///
    /// # Errors
    ///
    /// Fails if the subprocess cannot be spawned.
    pub fn query(&self, extra_args: &[&str]) -> Result<std::process::Output> {
        self.command()
            .args(["db", "query", "--site", &self.site, "--config"])
            .arg(&self.config_path)
            .args(extra_args)
            .output()
            .with_context(|| format!("running `ephpm db query` ({})", self.binary.display()))
    }

    /// Run `ephpm db shell …` as a subprocess, feeding `stdin_script` on stdin,
    /// and return its captured output.
    ///
    /// # Errors
    ///
    /// Fails if the subprocess cannot be spawned or stdin cannot be written.
    pub fn shell(&self, extra_args: &[&str], stdin_script: &str) -> Result<std::process::Output> {
        let mut child = self
            .command()
            .args(["db", "shell", "--site", &self.site, "--config"])
            .arg(&self.config_path)
            .args(extra_args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("spawning `ephpm db shell` ({})", self.binary.display()))?;
        child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("no stdin pipe on db shell child"))?
            .write_all(stdin_script.as_bytes())
            .context("writing the db shell script to stdin")?;
        child.wait_with_output().context("waiting for `ephpm db shell`")
    }

    /// The fixture's scratch directory.
    #[must_use]
    pub fn scratch_dir(&self) -> &Path {
        self._tempdir.path()
    }

    /// Run `ephpm php --site <site> --config <cfg> <php_args…>` as a
    /// subprocess and return its captured output — the cron-style invocation
    /// (issue #689). Whether it takes the wire path (server up, `DB_*`
    /// exported) or the offline direct-open (no `DB_*`) is the CLI's own
    /// probe-based decision; release the port reservation first (as
    /// [`import`](Self::import) does) so an offline run's probe is honest.
    ///
    /// # Errors
    ///
    /// Fails if the subprocess cannot be spawned.
    pub fn php(&self, php_args: &[&str]) -> Result<std::process::Output> {
        let mut cmd = Command::new(&self.binary);
        // php-cli's `$_SERVER` is the process environment, so anything the
        // *test runner's* environment carries under these names (a developer
        // box with a `DATABASE_URL` for some other project) would show up in
        // the script as if the CLI had exported it. Scrub them, so what the
        // script sees is exactly what `ephpm php --site` added.
        for key in [
            "DB_CONNECTION",
            "DB_HOST",
            "DB_PORT",
            "DB_DATABASE",
            "DB_NAME",
            "DB_USER",
            "DB_USERNAME",
            "DB_PASSWORD",
            "DATABASE_URL",
        ] {
            cmd.env_remove(key);
        }
        cmd.args(["php", "--site", &self.site, "--config"])
            .arg(&self.config_path)
            .args(php_args)
            .output()
            .with_context(|| format!("running `ephpm php --site` ({})", self.binary.display()))
    }

    /// Release the port reservation without importing, so a following offline
    /// `ephpm php --site` sees a genuinely closed `mysql_listen` port and takes
    /// the offline direct-open rather than the wire path (#673). Use when a test
    /// drives the CLI offline but seeds no data of its own — otherwise the held
    /// listener answers the CLI's probe and the run blocks on a MySQL handshake
    /// that never completes. [`import`](Self::import) does this as a side effect;
    /// this is the standalone form for tests that don't import.
    pub fn go_offline(&mut self) {
        if let Some(lease) = self.lease.take() {
            lease.release();
        }
    }

    /// Run `ephpm db import <dump> --site <site> --config <cfg> <extra_args>`
    /// as a subprocess and return its captured output. The server must not be
    /// running (offline direct-open) — the state right after
    /// [`prepare`](Self::prepare).
    ///
    /// Releasing the port reservation first is load-bearing: `db import`
    /// decides between the offline direct-open and the live-server wire path by
    /// TCP-probing the configured `mysql_listen` port, and the reservation holds
    /// a *listener* on it that accepts the probe. Left held, the import would
    /// pick the wire path and block forever on a MySQL handshake the reservation
    /// socket never answers. The import binds nothing itself, so dropping the
    /// reservation here (rather than in [`serve`](Self::serve)) costs nothing and
    /// makes "the server is down" actually true for the probe.
    ///
    /// # Errors
    ///
    /// Fails if the subprocess cannot be spawned.
    pub fn import(&mut self, dump: &Path, extra_args: &[&str]) -> Result<std::process::Output> {
        if let Some(lease) = self.lease.take() {
            lease.release();
        }
        self.command()
            .args(["db", "import"])
            .arg(dump)
            .args(["--site", &self.site, "--config"])
            .arg(&self.config_path)
            .args(extra_args)
            .output()
            .with_context(|| format!("running `ephpm db import` ({})", self.binary.display()))
    }

    /// Like [`import`](Self::import) but samples the import process's peak
    /// resident set, returning `(output, peak_rss_kib)`.
    ///
    /// On Linux `peak_rss_kib` is the kernel's `VmHWM` high-water mark read from
    /// `/proc/<pid>/status`, sampled until the child exits; on other platforms it
    /// is `None` (the bare-process E2E memory guard runs on the Linux legs).
    /// stdout/stderr are redirected to files in the scratch dir so the sampling
    /// loop can never deadlock on a full child pipe.
    ///
    /// # Errors
    ///
    /// Fails if the subprocess cannot be spawned or waited on.
    pub fn import_sampling_rss(
        &mut self,
        dump: &Path,
        extra_args: &[&str],
    ) -> Result<(std::process::Output, Option<u64>)> {
        if let Some(lease) = self.lease.take() {
            lease.release();
        }
        let out_path = self.scratch_dir().join("import-stdout.log");
        let err_path = self.scratch_dir().join("import-stderr.log");
        let mut child = self
            .command()
            .args(["db", "import"])
            .arg(dump)
            .args(["--site", &self.site, "--config"])
            .arg(&self.config_path)
            .args(extra_args)
            .stdout(Stdio::from(fs::File::create(&out_path).context("import stdout log")?))
            .stderr(Stdio::from(fs::File::create(&err_path).context("import stderr log")?))
            .spawn()
            .with_context(|| format!("spawning `ephpm db import` ({})", self.binary.display()))?;
        let peak = sample_peak_rss(&mut child);
        let status = child.wait().context("waiting for `ephpm db import`")?;
        let stdout = fs::read(&out_path).unwrap_or_default();
        let stderr = fs::read(&err_path).unwrap_or_default();
        Ok((std::process::Output { status, stdout, stderr }, peak))
    }

    /// Start the node serving the imported site and wait for health.
    ///
    /// # Errors
    ///
    /// Fails if the child cannot be spawned or never reports healthy.
    pub async fn serve(&mut self) -> Result<()> {
        if let Some(lease) = self.lease.take() {
            lease.release();
        }
        let child = spawn_serve(
            &self.binary,
            &self.config_path,
            self._tempdir.path(),
            self.http_port,
            &self.env,
        )
        .await?;
        self.child = Some(child);
        self.base_url = format!("http://127.0.0.1:{}", self.http_port);
        Ok(())
    }

    /// Base URL (`http://127.0.0.1:<port>`); empty until [`serve`](Self::serve).
    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }
}

/// Sample a child process's peak resident set (KiB) until it exits.
///
/// Linux-only via `/proc/<pid>/status` `VmHWM` (the kernel's monotonic
/// high-water mark); returns `None` on other platforms. Samples every 20 ms, so
/// the reported peak trails the true peak by at most one interval — ample for a
/// bounded-vs-unbounded assertion.
fn sample_peak_rss(child: &mut Child) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let status_path = format!("/proc/{}/status", child.id());
        let mut peak: u64 = 0;
        loop {
            if let Ok(s) = fs::read_to_string(&status_path) {
                for line in s.lines() {
                    if let Some(rest) = line.strip_prefix("VmHWM:") {
                        if let Some(kib) =
                            rest.split_whitespace().next().and_then(|n| n.parse::<u64>().ok())
                        {
                            peak = peak.max(kib);
                        }
                    }
                }
            }
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                Err(_) => break,
            }
        }
        (peak > 0).then_some(peak)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = child;
        None
    }
}

impl Drop for DbImportFixture {
    fn drop(&mut self) {
        if let Some(child) = self.child.as_mut() {
            terminate(child);
        }
    }
}

/// A self-managed **multi-tenant** node serving several virtual hosts from one
/// scratch `sites_dir`, with a suite-supplied `[server.tenant_network]` (or any
/// other) section appended to its config.
///
/// Built for the `tenant_unix_socket` suite, which needs two real vhosts on one
/// server (to prove the AF_UNIX allowlist is per-site) and a config no shared
/// node may carry (#288/#295: a kernel fence that denies unix connects would
/// perturb every sibling suite). Like [`DbImportFixture`] it is two-phase so a
/// suite can assert on a node that is *supposed* to refuse to start:
/// [`prepare`](Self::prepare) lays the tree down, [`serve`](Self::serve)
/// starts it, and [`logs`](Self::logs) reads the node's log either way.
pub struct MultiSiteFixture {
    child: Option<Child>,
    base_url: String,
    http_port: u16,
    binary: PathBuf,
    config_path: PathBuf,
    lease: Option<PortLease>,
    _tempdir: TempDir,
}

impl MultiSiteFixture {
    /// Lay down `sites` (each `(site_key, index.php source)`) under a scratch
    /// `sites_dir`, write the config with `extra_toml` appended, and reserve
    /// the ports — but start nothing. `extra_toml` may use `{SCRATCH_DIR}`
    /// (the fixture's scratch directory, TOML-escaped).
    ///
    /// # Errors
    ///
    /// Fails if ports cannot be reserved or the scratch files cannot be
    /// written.
    pub fn prepare(ephpm_binary: &Path, sites: &[(&str, &str)], extra_toml: &str) -> Result<Self> {
        let mut reserver = PortReserver::new();
        let lease = reserver.lease(&[PortKind::Tcp, PortKind::Tcp])?;
        let (http_port, mysql_port) = (lease.port(0), lease.port(1));

        let tmp = tempfile::Builder::new()
            .prefix("ephpm-e2e-multisite-")
            .tempdir()
            .context("create tempdir")?;
        let sites_dir = tmp.path().join("sites");
        for (site, index_php) in sites {
            let vhost = sites_dir.join(site);
            fs::create_dir_all(&vhost).context("create vhost dir")?;
            fs::write(vhost.join("index.php"), index_php).context("write vhost index.php")?;
        }
        let db_dir = tmp.path().join("db");
        fs::create_dir_all(&db_dir).context("create db dir")?;

        let trusted: Vec<String> = sites.iter().map(|(s, _)| format!("\"{s}\"")).collect();
        let config = format!("{MULTI_SITE_TEMPLATE}\n{extra_toml}\n")
            .replace("{HTTP_PORT}", &http_port.to_string())
            .replace("{MYSQL_PORT}", &mysql_port.to_string())
            .replace("{SITES_DIR}", &escape_toml(&sites_dir))
            .replace("{DB_DIR}", &escape_toml(&db_dir))
            .replace("{SCRATCH_DIR}", &escape_toml(tmp.path()))
            .replace("{TRUSTED_SITES}", &trusted.join(", "))
            .replace("{METRICS_TOKEN}", E2E_METRICS_TOKEN);
        let config_path = tmp.path().join("ephpm.toml");
        fs::write(&config_path, config).context("write config")?;

        Ok(Self {
            child: None,
            base_url: String::new(),
            http_port,
            binary: ephpm_binary.to_path_buf(),
            config_path,
            lease: Some(lease),
            _tempdir: tmp,
        })
    }

    /// Start the node and wait for health. On `Err` the node either exited
    /// (a startup refusal — read [`logs`](Self::logs) for why) or never
    /// became healthy.
    ///
    /// # Errors
    ///
    /// Fails if the child cannot be spawned or never reports healthy.
    pub async fn serve(&mut self) -> Result<()> {
        if let Some(lease) = self.lease.take() {
            lease.release();
        }
        let child =
            spawn_serve(&self.binary, &self.config_path, self._tempdir.path(), self.http_port, &[])
                .await?;
        self.child = Some(child);
        self.base_url = format!("http://127.0.0.1:{}", self.http_port);
        Ok(())
    }

    /// Everything the node has written so far — stdout (where the tracing
    /// subscriber logs) followed by stderr (startup refusals) — empty if
    /// nothing yet.
    #[must_use]
    pub fn logs(&self) -> String {
        let read =
            |name: &str| fs::read_to_string(self._tempdir.path().join(name)).unwrap_or_default();
        format!("{}\n{}", read("stdout.log"), read("stderr.log"))
    }

    /// Base URL (`http://127.0.0.1:<port>`); empty until [`serve`](Self::serve).
    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// The fixture's scratch directory (config, logs, `sites/`, `db/`).
    #[must_use]
    pub fn scratch_dir(&self) -> &Path {
        self._tempdir.path()
    }
}

impl Drop for MultiSiteFixture {
    fn drop(&mut self) {
        if let Some(child) = self.child.as_mut() {
            terminate(child);
        }
    }
}

/// A single ephpm process whose database is a **`[db.mysql]` proxy** pointed at
/// a real MySQL/MariaDB backend.
///
/// This is deliberately distinct from [`SingleNodeFixture`], whose node runs
/// the embedded Turso engine behind litewire (`[db.sqlite]`). The MySQL proxy
/// (`crates/ephpm-db`) is a different code path entirely: it speaks the MySQL
/// wire protocol on both sides and forwards to an external server through a
/// connection pool. Nothing in the bare-process E2E rig provisions a real MySQL,
/// so before this fixture existed the only PHP-through-`pdo_mysql` coverage ran
/// against the *embedded* engine — the proxy's own connection/protocol
/// behaviour toward `pdo_mysql` had no end-to-end guard (issue #433).
///
/// Requires a reachable backend URL (`mysql://user:pass@host:port/db`); the
/// caller supplies it (the e2e suite reads `EPHPM_MYSQL_PROXY_TEST_URL`, set by
/// the CI job that boots the database). Dropping the fixture SIGTERMs (then
/// SIGKILLs) the child.
pub struct MysqlProxyFixture {
    child: Option<Child>,
    base_url: String,
    _tempdir: TempDir,
}

impl MysqlProxyFixture {
    /// Spawn an ephpm on a free loopback port with a `[db.mysql]` proxy in
    /// front of `backend_url`, serving `docroot`, and wait for its health
    /// endpoint.
    ///
    /// The proxy's own listener gets a second reserved loopback port (not the
    /// default 3306), so this fixture can coexist with any other node on the
    /// host. `inject_env = true`, so the served PHP sees `DB_HOST`/`DB_PORT`
    /// pointing at that listener.
    ///
    /// # Errors
    ///
    /// Fails if ports cannot be reserved, the config/scratch files cannot be
    /// written, the child cannot be spawned, or it never reports healthy.
    pub async fn start(ephpm_binary: &Path, docroot: &Path, backend_url: &str) -> Result<Self> {
        let mut reserver = PortReserver::new();
        let lease = reserver.lease(&[PortKind::Tcp, PortKind::Tcp])?;
        let (http_port, proxy_port) = (lease.port(0), lease.port(1));

        let tmp = tempfile::Builder::new()
            .prefix("ephpm-e2e-mysqlproxy-")
            .tempdir()
            .context("create tempdir")?;

        let config = MYSQL_PROXY_TEMPLATE
            .replace("{HTTP_PORT}", &http_port.to_string())
            .replace("{PROXY_PORT}", &proxy_port.to_string())
            .replace("{DOCROOT}", &escape_toml(docroot))
            // The backend URL carries operator-supplied credentials that may
            // contain characters TOML treats specially (a backslash, a quote);
            // escape it exactly like a path.
            .replace("{BACKEND_URL}", &escape_toml_str(backend_url));

        let config_path = tmp.path().join("ephpm.toml");
        fs::write(&config_path, config).context("write config")?;

        let stdout = fs::File::create(tmp.path().join("stdout.log")).context("open stdout log")?;
        let stderr = fs::File::create(tmp.path().join("stderr.log")).context("open stderr log")?;

        // Hand the ports off: release the probes and spawn in the same breath.
        lease.release();
        let mut child = Command::new(ephpm_binary)
            .args(["serve", "--config"])
            .arg(&config_path)
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr))
            .spawn()
            .with_context(|| format!("spawn ephpm ({})", ephpm_binary.display()))?;

        // The MySQL proxy connects to its backend lazily (deferred), so the
        // node reports healthy well before the pool warms; 30s is ample for a
        // cold ~120 MB binary to page in and PHP to init.
        wait_for_health(&mut child, http_port, Duration::from_secs(30)).await.with_context(
            || {
                format!(
                    "ephpm on 127.0.0.1:{http_port} never healthy — check {}",
                    tmp.path().join("stderr.log").display()
                )
            },
        )?;

        Ok(Self {
            child: Some(child),
            base_url: format!("http://127.0.0.1:{http_port}"),
            _tempdir: tmp,
        })
    }

    /// Base URL (`http://127.0.0.1:<port>`) for HTTP clients.
    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }
}

impl Drop for MysqlProxyFixture {
    fn drop(&mut self) {
        if let Some(child) = self.child.as_mut() {
            terminate(child);
        }
    }
}

/// How long each cluster node gets to answer `/_ephpm/health`.
///
/// Sized against measured cold-start, not guessed: two ephpm processes
/// starting at once take ~18-25s from `spawn` to first 200 on a Windows host
/// (a ~120 MB binary to page in, plus PHP runtime init), and the previous 20s
/// sat inside that spread — which showed up as intermittent "never healthy"
/// with an *empty* stderr, i.e. a node that was fine and merely slow.
///
/// A generous deadline costs nothing on a healthy node (the poll returns as
/// soon as it gets a 200) and nothing on a genuinely broken one either:
/// [`wait_for_health`] returns immediately when the child exits, which is how
/// a bind clash reports. Only the "hung but alive" case waits this long.
const CLUSTER_HEALTH_TIMEOUT: Duration = Duration::from_secs(90);

/// A cluster of ephpm processes on 127.0.0.1 (each on its own port set).
pub struct ClusterFixture {
    nodes: Vec<ClusterFixtureNode>,
    _tempdir: TempDir,
}

struct ClusterFixtureNode {
    /// `Some` while the node runs; `None` once it has been stopped (by
    /// [`ClusterFixture::stop_node`]) or taken by `Drop`. Keyed on this so a
    /// node stopped mid-test is never terminated twice.
    child: Option<Child>,
    base_url: String,
    /// `host:port` of this node's `[db.sqlite.proxy] mysql_listen` listener —
    /// the whole-database shared MySQL wire frontend. See
    /// [`ClusterFixture::mysql_addrs`].
    mysql_addr: String,
    /// This node's `stderr.log` under the fixture tempdir, so a failing test
    /// can inline the node's own diagnostics (see [`ClusterFixture::stderr_tail`]).
    stderr_path: PathBuf,
    /// The ephpm binary this node was spawned from — kept so a stopped node can
    /// be [restarted](ClusterFixture::restart_node) and so a suite can run
    /// offline CLI commands (`ephpm db …`) against it ([`ClusterFixture::run_cli`]).
    binary: PathBuf,
    /// This node's config file, for the same two uses.
    config_path: PathBuf,
    /// This node's scratch directory (config, logs, `data/`), so a restart's
    /// logs append to the same files.
    node_dir: PathBuf,
    /// This node's HTTP port, for the restart health probe.
    http_port: u16,
}

impl ClusterFixture {
    /// Spawn `size` ephpm instances all in cluster mode on 127.0.0.1.
    ///
    /// Each node picks its own port set; every node joins every other node.
    /// Health-polls each node before returning.
    pub async fn start(ephpm_binary: &Path, docroot: &Path, size: usize) -> Result<Self> {
        if size < 2 {
            return Err(anyhow!("cluster fixture needs at least 2 nodes, got {size}"));
        }

        // Reserve all port sets before spawning so overlap is impossible. Each
        // set stays *held* by its own probe sockets until that node spawns.
        let port_sets = reserve_cluster_ports(size)?;

        let join_addrs: Vec<String> =
            port_sets.iter().map(|p| format!("127.0.0.1:{}", p.gossip)).collect();

        let tmp = tempfile::Builder::new()
            .prefix("ephpm-e2e-cluster-")
            .tempdir()
            .context("create tempdir")?;

        let mut nodes = Vec::with_capacity(size);
        for (i, ports) in port_sets.into_iter().enumerate() {
            let node_dir = tmp.path().join(format!("node-{i}"));
            fs::create_dir_all(&node_dir).context("create node dir")?;
            let data_dir = node_dir.join("data");
            fs::create_dir_all(&data_dir).context("create data dir")?;

            let joins = join_addrs
                .iter()
                .enumerate()
                .filter(|(j, _)| *j != i)
                .map(|(_, a)| format!("\"{a}\""))
                .collect::<Vec<_>>()
                .join(", ");

            let config = CLUSTER_NODE_TEMPLATE
                .replace("{HTTP_PORT}", &ports.http.to_string())
                .replace("{MYSQL_PORT}", &ports.mysql.to_string())
                .replace("{GOSSIP_PORT}", &ports.gossip.to_string())
                .replace("{KV_DATA_PORT}", &ports.kv_data.to_string())
                .replace("{NODE_ID}", &format!("fixture-node-{i}"))
                .replace("{CLUSTER_JOIN}", &joins)
                .replace("{DATA_DIR}", &escape_toml(&data_dir))
                .replace("{DOCROOT}", &escape_toml(docroot));

            let config_path = node_dir.join("ephpm.toml");
            fs::write(&config_path, config).context("write config")?;

            let stderr_path = node_dir.join("stderr.log");
            let stdout =
                fs::File::create(node_dir.join("stdout.log")).context("open stdout log")?;
            let stderr = fs::File::create(&stderr_path).context("open stderr log")?;

            // Hand this node's ports off: release its probes, spawn at once.
            let http_port = ports.http;
            let mysql_port = ports.mysql;
            ports.lease.release();
            let child = Command::new(ephpm_binary)
                .args(["serve", "--config"])
                .arg(&config_path)
                .stdout(Stdio::from(stdout))
                .stderr(Stdio::from(stderr))
                .spawn()
                .with_context(|| format!("spawn ephpm node {i}"))?;

            nodes.push(ClusterFixtureNode {
                child: Some(child),
                base_url: format!("http://127.0.0.1:{http_port}"),
                mysql_addr: format!("127.0.0.1:{mysql_port}"),
                stderr_path,
                binary: ephpm_binary.to_path_buf(),
                config_path,
                node_dir,
                http_port,
            });
        }

        for (i, node) in nodes.iter_mut().enumerate() {
            let port: u16 = node
                .base_url
                .rsplit(':')
                .next()
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| anyhow!("could not parse port from {}", node.base_url))?;
            let child = node.child.as_mut().ok_or_else(|| anyhow!("node {i} has no child"))?;
            if let Err(e) = wait_for_health(child, port, CLUSTER_HEALTH_TIMEOUT).await {
                // Inline the child's stderr rather than pointing at it: the
                // tempdir is deleted when this `Err` unwinds the fixture, so a
                // path in the message would name a file the reader can never
                // open. A bind clash — the failure mode this fixture is most
                // prone to, see `GOSSIP_PORT_SPAN` — says so in one line.
                let log = tmp.path().join(format!("node-{i}")).join("stderr.log");
                let detail = fs::read_to_string(&log)
                    .map(|s| s.trim().to_string())
                    .unwrap_or_else(|e| format!("(stderr.log unreadable: {e})"));
                return Err(e.context(format!(
                    "cluster node {i} (http {port}) never healthy; its stderr said: {detail}"
                )));
            }
        }

        Ok(Self { nodes, _tempdir: tmp })
    }

    /// Base URLs, one per node, in the same order they were spawned.
    #[must_use]
    pub fn base_urls(&self) -> Vec<&str> {
        self.nodes.iter().map(|n| n.base_url.as_str()).collect()
    }

    /// `host:port` of each node's whole-database MySQL wire listener
    /// (`[db.sqlite.proxy] mysql_listen`), in spawn order — the same order as
    /// [`base_urls`](Self::base_urls), so index `i` is the same node in both.
    ///
    /// In whole-database clustered mode this is the *shared* `pdo_mysql`
    /// listener: litewire's `MysqlFrontend::new` (the `Fixed` backend source),
    /// which does not authenticate — a client connects with any username and an
    /// empty password and reaches the node's local replicated database. Reads
    /// work on any node; writes must go to the elected primary (a write landing
    /// on a replica is applied to its local file, which is never captured into
    /// CDC and would silently diverge).
    #[must_use]
    pub fn mysql_addrs(&self) -> Vec<&str> {
        self.nodes.iter().map(|n| n.mysql_addr.as_str()).collect()
    }

    /// Gracefully stop one node (SIGTERM, then SIGKILL after a grace period,
    /// via [`terminate`]) and leave the rest of the cluster running.
    ///
    /// SIGTERM is the trigger for ephpm's graceful shutdown, so on a whole-
    /// database clustered primary this runs the CDC drain gate
    /// (`drain_whole_db_primary`) before the cluster channel closes — which is
    /// exactly the path the failover harness exercises.
    ///
    /// The node's `child` handle is taken, so the fixture's `Drop` will not try
    /// to terminate it a second time. Stopping an index that is already stopped
    /// (or out of range) is a no-op.
    pub fn stop_node(&mut self, index: usize) {
        if let Some(node) = self.nodes.get_mut(index)
            && let Some(mut child) = node.child.take()
        {
            terminate(&mut child);
        }
    }

    /// Abruptly **kill** one node (SIGKILL, no graceful shutdown) and leave the
    /// rest of the cluster running — simulating a crash or power loss (#706).
    ///
    /// Unlike [`stop_node`](Self::stop_node) (SIGTERM → ephpm's graceful drain,
    /// which runs the CDC drain gate), SIGKILL cannot be caught, so **none** of
    /// the shutdown path runs: no drain gate, no clean WAL checkpoint. The
    /// surviving cluster must detect the death through gossip and auto-promote a
    /// replica. This is the path the promotion-side crash-safety gate
    /// (`turso_cdc::await_promotion_settle`) is validated against.
    ///
    /// On a non-Unix host (where there is no SIGKILL) this falls back to
    /// `Child::kill`, which is itself a forced, un-catchable terminate — fine,
    /// since the clustered failover suite is skipped on Windows anyway. The
    /// node's `child` handle is taken, so `Drop` will not terminate it twice;
    /// an already-stopped or out-of-range index is a no-op.
    pub fn kill_node(&mut self, index: usize) {
        if let Some(node) = self.nodes.get_mut(index)
            && let Some(mut child) = node.child.take()
        {
            hard_kill(&mut child);
        }
    }

    /// Node `index`'s config file path — for running offline `ephpm db …`
    /// commands against the stopped node (see [`run_cli`](Self::run_cli)).
    #[must_use]
    pub fn config_path(&self, index: usize) -> Option<&Path> {
        self.nodes.get(index).map(|n| n.config_path.as_path())
    }

    /// Node `index`'s scratch directory (`data/`, config, logs). The embedded
    /// database lives at `<node_dir>/data/wordpress.db` (the fixture template).
    #[must_use]
    pub fn node_dir(&self, index: usize) -> Option<&Path> {
        self.nodes.get(index).map(|n| n.node_dir.as_path())
    }

    /// Restart a previously [stopped](Self::stop_node) node on the same ports,
    /// config and data directory, and wait for it to report healthy.
    ///
    /// The node must have been stopped first; restarting a running node is an
    /// error (it would clash on its own ports). Used by the reseed-convergence
    /// sub-test, which stops a node, runs `ephpm db restore --reseed` against its
    /// config, then brings it back up.
    ///
    /// # Errors
    ///
    /// The index is out of range, the node is still running, or the restarted
    /// process never becomes healthy within the cluster health timeout.
    pub async fn restart_node(&mut self, index: usize) -> Result<()> {
        let node = self.nodes.get_mut(index).ok_or_else(|| anyhow!("no node at index {index}"))?;
        if node.child.is_some() {
            return Err(anyhow!("node {index} is still running; stop it before restarting"));
        }
        let child =
            spawn_serve(&node.binary, &node.config_path, &node.node_dir, node.http_port, &[])
                .await?;
        node.child = Some(child);
        Ok(())
    }

    /// Run `ephpm <args…>` with node `index`'s binary, appending
    /// `--config <node's config>`, and return the finished process output.
    ///
    /// For offline CLI commands against a **stopped** node — `ephpm db dump` /
    /// `ephpm db restore` refuse to run while the node holds its database open,
    /// so the caller must [`stop_node`](Self::stop_node) first. Not a server
    /// spawn: the command runs to completion and its stdout/stderr are captured.
    ///
    /// # Errors
    ///
    /// The index is out of range or the process could not be spawned/waited on.
    pub fn run_cli(&self, index: usize, args: &[&str]) -> Result<std::process::Output> {
        let node = self.nodes.get(index).ok_or_else(|| anyhow!("no node at index {index}"))?;
        Command::new(&node.binary)
            .args(args)
            .arg("--config")
            .arg(&node.config_path)
            .output()
            .with_context(|| format!("run ephpm {args:?} for node {index}"))
    }

    /// The last `max_lines` lines of node `index`'s `stderr.log`, for inlining
    /// into a test failure message.
    ///
    /// The fixture keeps every node's scratch directory alive for its whole
    /// lifetime (`_tempdir`), so unlike the start-time path this can be read
    /// after the node has been stopped — the log file outlives the process.
    #[must_use]
    pub fn stderr_tail(&self, index: usize, max_lines: usize) -> String {
        let Some(node) = self.nodes.get(index) else {
            return format!("(no node at index {index})");
        };
        match fs::read_to_string(&node.stderr_path) {
            Ok(contents) => {
                let lines: Vec<&str> = contents.lines().collect();
                let start = lines.len().saturating_sub(max_lines);
                lines[start..].join("\n")
            }
            Err(e) => format!("(stderr.log unreadable: {e})"),
        }
    }
}

impl Drop for ClusterFixture {
    fn drop(&mut self) {
        for node in &mut self.nodes {
            if let Some(child) = node.child.as_mut() {
                terminate(child);
            }
        }
    }
}

struct ClusterPorts {
    http: u16,
    mysql: u16,
    gossip: u16,
    kv_data: u16,
    /// Probes holding this node's ports until it is spawned. See [`PortLease`].
    lease: PortLease,
}

/// Ports past `[cluster] bind` that a node claims without anyone reserving
/// them.
///
/// `ephpm-cluster` derives the cluster-channel listener from the gossip bind
/// address as `gossip_socket_addr().port() + 2` (see `cluster_channel.rs`), so
/// a node with gossip on `G` also owns `G + 2`. Reserving `G..=G + 2` keeps
/// that derived port out of every other node's port set.
///
/// This is what made `bare_process_smoke` fail the first time it ever ran
/// (issue #239): the kernel hands out ephemeral ports consecutively, so node
/// 0's gossip `G` put its channel on `G + 2` — which had already been handed
/// to node 1 as its HTTP port. Node 1 then died with "failed to bind ...
/// (os error 10048 / EADDRINUSE)" and the fixture reported "never healthy".
const CLUSTER_CHANNEL_PORT_OFFSET: u16 = 2;

/// Size of the port window a gossip port claims: the bind port itself through
/// its derived cluster-channel port inclusive.
const GOSSIP_PORT_SPAN: u16 = CLUSTER_CHANNEL_PORT_OFFSET + 1;

/// Probe sockets held open while a port plan is being assembled.
///
/// Holding them is load-bearing: dropping a probe returns its port to the
/// ephemeral pool, and the kernel walks that pool in order, so an early
/// release is exactly how a rejected port comes back as the answer to the
/// next request.
///
/// **`std::net`, not `tokio::net`, and that is not incidental.** A probe never
/// does any I/O — it exists to occupy a port — so it has no use for the
/// reactor; but more importantly, tokio's sockets come from mio, and mio
/// creates Windows sockets with `WSASocketW(..., WSA_FLAG_OVERLAPPED)` **without**
/// `WSA_FLAG_NO_HANDLE_INHERIT`, which `std` does pass. An inheritable socket
/// is duplicated into every child `Command::spawn` starts (stdio redirection
/// implies `bInheritHandles = TRUE`), so a probe held across one node's spawn
/// leaks into *that node's process* and stays bound there after this process
/// drops it — and the next node dies with `os error 10048` on a port nothing
/// visibly holds. `std` sockets are `HANDLE_FLAG_INHERIT`-clear on Windows and
/// `SOCK_CLOEXEC` on Unix, so they vanish from the child exactly as intended.
#[derive(Default)]
struct PortProbes {
    tcp: Vec<std::net::TcpListener>,
    udp: Vec<std::net::UdpSocket>,
}

/// What a reserved loopback port will actually be bound as by the child.
///
/// The protocol matters: a port that accepts a TCP bind can still refuse a UDP
/// one — on Windows, Hyper-V/WinNAT reserve large UDP-only ranges and the bind
/// fails with `WSAEACCES` (issue #239) — so a gossip port has to be probed with
/// a real UDP socket, not a TCP one.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PortKind {
    /// A TCP listener: HTTP, MySQL, Hrana, KV data plane, cluster channel.
    Tcp,
    /// A UDP socket: gossip, where the cluster-channel port is configured
    /// explicitly (`[cluster.channel] listen`) rather than derived.
    Udp,
    /// A gossip (UDP) port whose **derived** cluster-channel port is claimed
    /// alongside it.
    ///
    /// `ephpm-cluster` derives the channel listener from the gossip bind
    /// address as `gossip_socket_addr().port() + 2` (see `cluster_channel.rs`),
    /// so a node with gossip on `G` also owns `G + 2`. Nobody configures that
    /// port, so nobody would otherwise probe it — and the kernel hands out
    /// ephemeral ports consecutively, which is how node 0's `G + 2` once landed
    /// on node 1's HTTP port and killed it with EADDRINUSE (issue #239). Use
    /// this variant when the node's channel port is derived; use [`Self::Udp`]
    /// when it is pinned explicitly.
    GossipWithDerivedChannel,
}

/// A set of loopback ports **held open** by live probe sockets until the child
/// that will bind them is spawned.
///
/// This is the whole point of the type. Asking the kernel for a port by binding
/// `127.0.0.1:0`, reading the number and *closing the socket* leaves a TOCTOU
/// window in which the port goes straight back into the ephemeral pool — and a
/// live ephpm cluster churning gossip, CDC and MySQL connections drains that
/// pool continuously. That is how a port reserved for a node reached
/// `Address already in use` before the node ever spawned, reported as "node N
/// never became healthy" ~1 run in 25 (issue #438). The window is proportional
/// to reserve→spawn distance, and a fixture that reserves every node's ports up
/// front but spawns one of them ~100s later has a *very* wide one.
///
/// Holding the probe closes the window instead of narrowing it: the port cannot
/// be re-issued to anything while the probe lives. Call [`release`](Self::release)
/// immediately before `Command::spawn` so the handoff gap is a few
/// instructions rather than the length of a test phase.
///
/// A held TCP probe accepts nothing and a held UDP probe reads nothing; peers
/// dialing a not-yet-spawned node see a connection that is reset (or datagrams
/// dropped) when the probe is released, which is indistinguishable from the
/// closed port they would have seen anyway.
pub struct PortLease {
    ports: Vec<u16>,
    probes: PortProbes,
}

impl PortLease {
    /// The `index`-th port of this lease, in the order the kinds were requested.
    ///
    /// # Panics
    ///
    /// Panics when `index` is past the number of ports requested.
    #[must_use]
    pub fn port(&self, index: usize) -> u16 {
        self.ports[index]
    }

    /// Every port in this lease, in request order.
    #[must_use]
    pub fn ports(&self) -> &[u16] {
        &self.ports
    }

    /// Release the probe sockets, handing the ports to the child.
    ///
    /// Consuming `self` is deliberate: it makes "the ports are no longer
    /// protected" a state you cannot use by accident, and puts the release at
    /// the exact statement it belongs next to — the `spawn`.
    pub fn release(self) {
        drop(self.probes);
    }
}

/// Hands out loopback ports that stay reserved until they are handed off.
///
/// One reserver serves a whole topology: ports it has already issued are
/// remembered forever, so a port released by an earlier [`PortLease`] (whose
/// node is by then binding it) is never offered to a later one.
#[derive(Default)]
pub struct PortReserver {
    claimed: BTreeSet<u16>,
}

impl PortReserver {
    /// A reserver with nothing claimed yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Reserve one port per entry in `kinds`, returning a lease that **holds**
    /// them until [`PortLease::release`].
    ///
    /// # Errors
    ///
    /// Fails when the kernel cannot produce a bindable, not-already-claimed
    /// port of the requested kind within [`MAX_PORT_ATTEMPTS`] tries.
    pub fn lease(&mut self, kinds: &[PortKind]) -> Result<PortLease> {
        let mut probes = PortProbes::default();
        let mut ports = Vec::with_capacity(kinds.len());
        for kind in kinds {
            let port = match kind {
                PortKind::Tcp => claim_tcp_port(&mut probes, &mut self.claimed)?,
                PortKind::Udp => claim_udp_port(&mut probes, &mut self.claimed)?,
                PortKind::GossipWithDerivedChannel => {
                    claim_gossip_port(&mut probes, &mut self.claimed)?
                }
            };
            ports.push(port);
        }
        Ok(PortLease { ports, probes })
    }
}

/// Reserve a non-overlapping port set per node, each set held by its own lease
/// until that node spawns.
fn reserve_cluster_ports(size: usize) -> Result<Vec<ClusterPorts>> {
    let mut reserver = PortReserver::new();
    let mut sets = Vec::with_capacity(size);

    for _ in 0..size {
        let lease = reserver.lease(&[
            PortKind::Tcp,
            PortKind::Tcp,
            PortKind::Tcp,
            PortKind::GossipWithDerivedChannel,
        ])?;
        sets.push(ClusterPorts {
            http: lease.port(0),
            mysql: lease.port(1),
            kv_data: lease.port(2),
            gossip: lease.port(3),
            lease,
        });
    }

    Ok(sets)
}

/// Number of attempts any single port claim gets before giving up.
pub const MAX_PORT_ATTEMPTS: usize = 64;

/// Claim one unclaimed loopback **UDP** port, for a gossip listener whose
/// cluster-channel port is configured explicitly rather than derived.
fn claim_udp_port(probes: &mut PortProbes, claimed: &mut BTreeSet<u16>) -> Result<u16> {
    for _ in 0..MAX_PORT_ATTEMPTS {
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").context("bind udp :0")?;
        let port = socket.local_addr().context("local_addr")?.port();
        probes.udp.push(socket);
        if claimed.insert(port) {
            return Ok(port);
        }
    }
    Err(anyhow!("could not reserve a free loopback UDP port in {MAX_PORT_ATTEMPTS} attempts"))
}

/// Claim one unclaimed loopback TCP port.
fn claim_tcp_port(probes: &mut PortProbes, claimed: &mut BTreeSet<u16>) -> Result<u16> {
    for _ in 0..MAX_PORT_ATTEMPTS {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").context("bind :0")?;
        let port = listener.local_addr().context("local_addr")?.port();
        probes.tcp.push(listener);
        if claimed.insert(port) {
            return Ok(port);
        }
    }
    Err(anyhow!("could not reserve a free loopback TCP port in {MAX_PORT_ATTEMPTS} attempts"))
}

/// Claim a gossip port `G` that is genuinely bindable as **UDP**, and whose
/// derived cluster-channel port `G + 2` is genuinely bindable as **TCP**.
///
/// Claims the whole `G..G + GOSSIP_PORT_SPAN` window so no other node can be
/// handed the channel port.
fn claim_gossip_port(probes: &mut PortProbes, claimed: &mut BTreeSet<u16>) -> Result<u16> {
    for _ in 0..MAX_PORT_ATTEMPTS {
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").context("bind udp :0")?;
        let port = socket.local_addr().context("local_addr")?.port();
        probes.udp.push(socket);

        let span: Vec<u16> = match (0..GOSSIP_PORT_SPAN)
            .map(|off| port.checked_add(off))
            .collect::<Option<Vec<_>>>()
        {
            Some(ports) if !ports.iter().any(|p| claimed.contains(p)) => ports,
            _ => continue,
        };

        // The channel port is TCP and nobody probes it but us. If it is taken
        // (or excluded), this whole gossip port is unusable — try another.
        let channel = port + CLUSTER_CHANNEL_PORT_OFFSET;
        let Ok(listener) = std::net::TcpListener::bind(("127.0.0.1", channel)) else {
            continue;
        };
        probes.tcp.push(listener);

        claimed.extend(span);
        return Ok(port);
    }
    Err(anyhow!(
        "could not reserve a loopback UDP gossip port with a free TCP channel port \
         (gossip + {CLUSTER_CHANNEL_PORT_OFFSET}) in {MAX_PORT_ATTEMPTS} attempts"
    ))
}

/// Poll `child`'s health endpoint until it answers 200, the child exits, or
/// `timeout` elapses.
///
/// The child-exit check is a backstop for a port that got taken anyway (see
/// [`PortLease`], which is what stops that happening): a stolen port makes the
/// child fail its bind and exit, and without the check the poll could get a 200
/// from whatever *else* is listening there and hand the test a stranger's
/// server.
async fn wait_for_health(child: &mut Child, port: u16, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    let mut last_err = String::from("no attempts made");
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait().context("try_wait on ephpm child")? {
            return Err(anyhow!(
                "ephpm exited ({status}) before reporting healthy — \
                 possibly its reserved port was taken; check its stderr log"
            ));
        }
        match tokio::task::spawn_blocking(move || tcp_get(port, "/_ephpm/health"))
            .await
            .map_err(|e| anyhow!("join error: {e}"))?
        {
            Ok(200) => return Ok(()),
            Ok(code) => last_err = format!("HTTP {code}"),
            Err(e) => last_err = e,
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Err(anyhow!("health did not report 200 within {timeout:?}: {last_err}"))
}

fn tcp_get(port: u16, path: &str) -> Result<u16, String> {
    let addr =
        format!("127.0.0.1:{port}").parse().map_err(|e: std::net::AddrParseError| e.to_string())?;
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(1))
        .map_err(|e| format!("connect: {e}"))?;
    stream.set_read_timeout(Some(Duration::from_secs(2))).ok();
    stream.set_write_timeout(Some(Duration::from_secs(2))).ok();

    let req = format!("GET {path} HTTP/1.0\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).map_err(|e| format!("write: {e}"))?;

    let mut buf = [0u8; 128];
    let n = stream.read(&mut buf).map_err(|e| format!("read: {e}"))?;
    if n == 0 {
        return Err("empty response".into());
    }
    let first_line = std::str::from_utf8(&buf[..n]).unwrap_or("").lines().next().unwrap_or("");
    first_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("could not parse status from {first_line:?}"))
}

fn terminate(child: &mut Child) {
    #[cfg(unix)]
    {
        // SAFETY: libc::kill takes a pid and a signal. A dead child returns
        // ESRCH, which is fine — we ignore the return value.
        unsafe {
            let pid = child.id() as i32;
            libc_kill(pid, 15);
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if Instant::now() >= deadline => break,
                Ok(None) => std::thread::sleep(Duration::from_millis(100)),
                Err(_) => break,
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// SIGKILL a child immediately (no SIGTERM, no grace) and reap it, simulating a
/// crash / power loss. See [`ClusterFixture::kill_node`].
fn hard_kill(child: &mut Child) {
    #[cfg(unix)]
    {
        // SAFETY: libc::kill takes a pid and a signal; signal 9 is SIGKILL. A
        // dead child returns ESRCH, which is harmless and ignored.
        unsafe {
            let pid = child.id() as i32;
            libc_kill(pid, 9);
        }
    }
    // `Child::kill` on Unix sends SIGKILL too, so this is both the non-Unix path
    // and a belt-and-braces no-op after the explicit signal above.
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(unix)]
unsafe extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}
#[cfg(unix)]
#[inline]
unsafe fn libc_kill(pid: i32, sig: i32) -> i32 {
    // SAFETY: forwarded to libc, see terminate().
    unsafe { kill(pid, sig) }
}

fn escape_toml(path: &Path) -> String {
    escape_toml_str(&path.to_string_lossy())
}

/// Escape `value` for use inside a TOML basic (double-quoted) string.
///
/// Mandatory for any **path** written into a generated config: a Windows path
/// interpolated raw makes `C:\Users\...` a TOML parse error (`\U` starts an
/// 8-digit unicode escape), so the server never even reaches the behaviour the
/// test is about — it dies on "invalid unicode 8-digit hex code" and the
/// assertion failure names the wrong thing entirely.
#[must_use]
pub fn escape_toml_str(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

// ── config templates (mirror xtask/src/e2e_bare.rs) ────────────────────────

const SINGLE_NODE_TEMPLATE: &str = r#"# Auto-generated by ephpm-e2e SingleNodeFixture — do not edit.
[server]
listen = "127.0.0.1:{HTTP_PORT}"
document_root = "{DOCROOT}"
index_files = ["index.php", "index.html"]

[server.request]
trusted_hosts = ["localhost", "127.0.0.1", "127.0.0.1:{HTTP_PORT}"]

[server.metrics]
enabled = true

[php]
max_execution_time = 30
memory_limit = "128M"
# Keep the DB wire coordinates visible to the docroot scripts' getenv()
# after the environment scrub (finding F1; default allowlist is PATH/TZ/LANG/LC_*).
env_allowlist = ["PATH", "TZ", "LANG", "LC_*", "DB_HOST", "DB_PORT"]

[db.sqlite]
path = "{DATA_DIR}/ephpm-fixture.db"

[db.sqlite.proxy]
mysql_listen = "127.0.0.1:{MYSQL_PORT}"
"#;

/// Config for [`MysqlProxyFixture`]. Placeholders: `{HTTP_PORT}`,
/// `{PROXY_PORT}` (the `[db.mysql]` listener PHP's `pdo_mysql` connects to),
/// `{DOCROOT}`, `{BACKEND_URL}` (the real MySQL/MariaDB the proxy forwards to).
///
/// This is `[db.mysql]`, NOT `[db.sqlite]`: it exercises the wire-protocol
/// forwarding proxy in `crates/ephpm-db`, not the embedded engine. `inject_env`
/// is left at its default (`true`) so the served PHP finds the proxy listener
/// via `DB_HOST`/`DB_PORT` — the same auto-detection production PHP relies on.
const MYSQL_PROXY_TEMPLATE: &str = r#"# Auto-generated by ephpm-e2e MysqlProxyFixture — do not edit.
[server]
listen = "127.0.0.1:{HTTP_PORT}"
document_root = "{DOCROOT}"
index_files = ["index.php", "index.html"]

[server.request]
trusted_hosts = ["localhost", "127.0.0.1", "127.0.0.1:{HTTP_PORT}"]

[server.metrics]
enabled = true

[php]
max_execution_time = 30
memory_limit = "128M"

[db.mysql]
url = "{BACKEND_URL}"
listen = "127.0.0.1:{PROXY_PORT}"
"#;

/// Config for [`DbImportFixture`] — a per-site (`sites_dir` + `[db.sqlite]
/// dir`) node, the mode `ephpm db import --site` requires. Placeholders:
/// `{HTTP_PORT}`, `{MYSQL_PORT}`, `{KV_PORT}`, `{SITES_DIR}`, `{OVERRIDES_DIR}`,
/// `{SECRETS_DIR}`, `{DB_DIR}`, `{SITE}` (the one vhost key), `{METRICS_TOKEN}`,
/// and `{SCRATCH_DIR}` for a caller's `extra_toml`
/// ([`DbImportFixture::prepare_with`]). `[kv] secret` is fixed so
/// the per-site MySQL and RESP passwords are stable (unused by the offline
/// import, which direct-opens, but required for a valid per-site config). The
/// RESP listener is enabled on `{KV_PORT}` for the `db shell` live `/kv`
/// round-trip; the `db_import` suite ignores it.
const DB_IMPORT_TEMPLATE: &str = r#"# Auto-generated by ephpm-e2e DbImportFixture — do not edit.
[server]
listen = "127.0.0.1:{HTTP_PORT}"
document_root = "{SITES_DIR}"
sites_dir = "{SITES_DIR}"
site_overrides_dir = "{OVERRIDES_DIR}"
site_secrets_dir = "{SECRETS_DIR}"
index_files = ["index.php", "index.html"]

[server.request]
trusted_hosts = ["localhost", "127.0.0.1", "127.0.0.1:{HTTP_PORT}", "{SITE}"]

[server.metrics]
enabled = true
token = "{METRICS_TOKEN}"

[server.diagnostics]
token = "{METRICS_TOKEN}"

[php]
max_execution_time = 30
memory_limit = "128M"

[kv]
secret = "e2e-db-import-secret-not-for-prod"

[kv.redis_compat]
enabled = true
listen = "127.0.0.1:{KV_PORT}"

[db.sqlite]
dir = "{DB_DIR}"

[db.sqlite.proxy]
mysql_listen = "127.0.0.1:{MYSQL_PORT}"
"#;

/// Config for [`MultiSiteFixture`] — a per-site (`sites_dir` + `[db.sqlite]
/// dir`) node with several vhosts. Placeholders: `{HTTP_PORT}`, `{MYSQL_PORT}`,
/// `{SITES_DIR}`, `{DB_DIR}`, `{TRUSTED_SITES}` (the quoted, comma-joined site
/// keys), `{METRICS_TOKEN}`, and `{SCRATCH_DIR}` for a caller's `extra_toml`.
/// `[kv] secret` is fixed because a multi-tenant node refuses to start without
/// one. No RESP listener: the fixture's suites do not need it and a listener
/// is one more port to reserve.
const MULTI_SITE_TEMPLATE: &str = r#"# Auto-generated by ephpm-e2e MultiSiteFixture — do not edit.
[server]
listen = "127.0.0.1:{HTTP_PORT}"
document_root = "{SITES_DIR}"
sites_dir = "{SITES_DIR}"
index_files = ["index.php", "index.html"]

[server.request]
trusted_hosts = ["localhost", "127.0.0.1", "127.0.0.1:{HTTP_PORT}", {TRUSTED_SITES}]

[server.metrics]
enabled = true
token = "{METRICS_TOKEN}"

[server.diagnostics]
token = "{METRICS_TOKEN}"

[php]
max_execution_time = 30
memory_limit = "128M"

[kv]
secret = "e2e-multisite-secret-not-for-prod"

[db.sqlite]
dir = "{DB_DIR}"

[db.sqlite.proxy]
mysql_listen = "127.0.0.1:{MYSQL_PORT}"
"#;

const CLUSTER_NODE_TEMPLATE: &str = r#"# Auto-generated by ephpm-e2e ClusterFixture — do not edit.
[server]
listen = "127.0.0.1:{HTTP_PORT}"
document_root = "{DOCROOT}"
index_files = ["index.php", "index.html"]

[server.request]
trusted_hosts = ["localhost", "127.0.0.1", "127.0.0.1:{HTTP_PORT}"]

[server.metrics]
enabled = true

[php]
mode = "per_request"
max_execution_time = 60
memory_limit = "256M"

[db.sqlite]
path = "{DATA_DIR}/wordpress.db"

[db.sqlite.proxy]
mysql_listen = "127.0.0.1:{MYSQL_PORT}"

# The whole-database clustered wire listener authenticates by default
# ([db.wire_auth], finding F4). The cluster_failover suite drives it with a
# bare mysql_async client and an empty password, and this fixture is testing
# CDC failover, not auth — so opt the listener back to open loopback access.
[db.wire_auth]
allow_insecure_no_auth = true

[db.sqlite.replication]
role = "auto"

[cluster]
enabled = true
bind = "127.0.0.1:{GOSSIP_PORT}"
join = [{CLUSTER_JOIN}]
node_id = "{NODE_ID}"
cluster_id = "ephpm-e2e-bare-fixture"
secret = "bare-e2e-secret-do-not-use-in-prod-b7e4d3f0"

[cluster.kv]
data_port = {KV_DATA_PORT}
"#;
