pub mod acme;
pub mod backup_store;
pub mod body;
pub mod cron_scheduler;
pub mod db_backup;
pub mod db_health;
pub mod db_shutdown;
pub mod debug_lane;
pub mod dns01;
pub mod dns01_digitalocean;
pub mod dns01_google;
pub mod dns01_linode;
pub mod dns01_route53;
pub mod drain;
pub mod file_cache;
pub mod fpm_pool;
pub mod framing;
#[cfg(test)]
mod framing_conn_tests;
mod handoff_gate;
pub mod http3;
mod idle;
pub mod internal_access;
pub mod internal_kv;
pub mod kv_snapshot;
pub mod metrics;
pub mod metrics_listener;
pub mod middleware;
pub mod opcache;
#[cfg(feature = "otlp")]
pub mod otlp;
mod php_wait;
pub mod privdrop;
pub mod proxy;
pub mod rate_limit;
pub mod router;
pub mod s3;
pub mod screened_backend;
pub mod server_sandbox;
pub mod sigv4;
pub mod site_admission;
pub mod site_backends;
mod site_overrides;
mod site_version;
pub mod site_wire_auth;
pub mod sql_forward;
pub mod static_files;
pub mod stream_compress;
pub mod tenant_ebpf;
pub mod tenant_unix_fence;
mod timeline;
pub mod tls;
pub mod tracked_backend;
pub mod turso_cdc;
pub mod turso_cdc_metrics;
mod user_locks;
pub mod wal_gate;
pub mod websocket;
pub mod wire_auth;
pub mod worker_pool;
pub mod xdebug_trigger;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::Context;
use ephpm_config::Config;
use http_body_util::Full;
use hyper::body::Bytes;
use hyper::server::conn::http1;
use hyper::{Response, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto;
use router::Router;
use rustls::ServerConfig;
use rustls_acme::is_tls_alpn_challenge;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::signal;
use tokio_rustls::{LazyConfigAcceptor, TlsAcceptor};

/// `tracing` target of the request spans (`http.request`,
/// `worker.queue_wait`, `php.execute`) emitted by the router at DEBUG level.
///
/// A dedicated target so the OTLP layer (see the `otlp` feature) can enable
/// exactly these spans with a `Targets` filter without also exporting every
/// debug log line — and so the default `info`-level stack leaves the span
/// callsites disabled (a single static check per request).
pub const OTEL_TRACE_TARGET: &str = "ephpm_otel";

/// Startup warning for the built-in `ratelimit` module mounted on a clustered
/// node. Points at the published reference section that documents the cluster
/// scope (`site/content/reference/middleware/ratelimit.md`, `## In a cluster`).
///
/// Since #416 `INCR` replicates, but as a last-arrival-wins write of the
/// resulting value, not a cluster-wide atomic add — so the shared count can
/// undercount under concurrent cross-node traffic.
const CLUSTER_RATELIMIT_WARNING: &str = "[middleware] ratelimit mounted with [cluster].enabled = \
     true — the counter replicates across nodes as a last-arrival-wins value, not a cluster-wide \
     atomic add, so concurrent increments on different nodes can overwrite each other. The \
     limit is approximate: up to N × the configured allowance in the worst case for a client \
     spread across N nodes. See \
     https://ephpm.dev/reference/middleware/ratelimit/#in-a-cluster for details.";

/// Cache the process's `AWS_*` credentials before the environment scrub
/// removes them (multi-tenant breakout audit finding **F1**).
///
/// The S3 KV-snapshot store and the S3 DB-backup store read their credentials
/// lazily, long after the CLI scrubs the environment ahead of `php_embed_init()`.
/// This hoists that read to startup so the scrub can drop `AWS_*` from the
/// environment PHP sees without breaking a later upload. Idempotent; call once,
/// on the single-threaded startup path, immediately before the scrub. A no-op
/// when the server never uses S3 (no credentials to cache).
pub fn cache_aws_credentials() {
    sigv4::cache_credentials_from_env();
}

/// Start the HTTP server with the given configuration.
///
/// `dev_mode` is `true` under `ephpm dev` / bare `ephpm` and `false` under
/// `ephpm serve`. It selects the default for the request-timeline ring
/// buffer (`/_ephpm/requests`): on in dev, off in serve, unless
/// `[server.diagnostics] request_log` says otherwise.
///
/// Listens on the configured address and routes requests to either
/// PHP execution or static file serving based on the request path.
///
/// Also starts background services:
/// - KV store with optional RESP protocol server
/// - `MySQL` connection proxy (if configured)
/// - `PostgreSQL` connection proxy (if configured)
/// - `TDS` (SQL Server) connection proxy (if configured)
///
/// When `[server.tls]` is configured, the server terminates TLS using
/// either manual cert/key files or automatic ACME provisioning.
///
/// # Errors
///
/// Returns an error if the listen address is invalid or binding fails.
pub async fn serve(config: Config, dev_mode: bool) -> anyhow::Result<()> {
    // Install the process-wide rustls crypto provider before anything can
    // build a TLS config. ePHPm's own listeners name the provider explicitly
    // and do not need this, but third-party rustls users in the tree
    // (hyper-rustls behind the Prometheus push gateway, for one) call the
    // bare `builder()` and consult the process default. Installing it here,
    // deliberately and once, is what keeps every TLS config in the process on
    // the same provider. Idempotent — see `tls::install_default_crypto_provider`.
    tls::install_default_crypto_provider();

    // Multi-tenant breakout audit finding F3, part 1: fail closed on a dangerous
    // privilege posture (root with no `run_as_user`). Done first, before any port
    // is bound, so a misconfigured production deployment stops immediately rather
    // than binding privileged ports and serving tenant PHP as host root. `dev`
    // downgrades the failure to a warning.
    privdrop::enforce_posture(&config, dev_mode).context("privilege posture check failed")?;

    // Install Prometheus recorder if metrics are enabled.
    let metrics_handle = if config.server.metrics.enabled {
        let handle = metrics::init().context("failed to initialize metrics")?;
        warn_internal_access_exposure(
            &config,
            "[server.metrics]",
            &config.server.metrics.path,
            &config.server.metrics.allow,
            &config.server.metrics.deny,
            config.server.metrics.token.as_deref(),
            dev_mode,
        );
        Some(handle)
    } else {
        None
    };

    // Start background services.
    let (kv_store, multi_tenant_kv, _kv_handle) = start_kv_service(&config)?;

    // Internal loopback KV endpoint for the `ephpm php --site` CLI wire (#700).
    // Bound only when multi-tenant with `[kv] secret` (the same bar as the DB
    // CLI wire); held for the whole server lifetime so its discovery file is
    // removed on graceful shutdown.
    let _internal_kv_endpoint = internal_kv::start(&config, &kv_store, multi_tenant_kv.as_ref());

    // Wire the KV store into the middleware host table (a no-op when no
    // middleware is mounted), then load the chain — fail fast at startup on
    // any unresolvable library, missing symbol, or failing init.
    ephpm_middleware::host::set_kv_store(&kv_store);
    // ABI minor 5 (issue #469): tell modules whether this node is
    // multi-tenant, so one can tell "untenanted node" from "unmatched host".
    // Set before the chain loads, because a module may read it from `init`.
    // `sites_dir` is exactly the router's `multi_site` condition — its other
    // half (`!sites.is_empty()`) can only be true when `sites_dir` is set.
    ephpm_middleware::host::set_node_multi_tenant(config.server.sites_dir.is_some());
    let middleware_chain = if config.middleware.is_empty() {
        None
    } else {
        let chain = middleware::MiddlewareChain::load(&config.middleware)
            .context("failed to load native middleware chain")?;
        tracing::info!(
            count = chain.len(),
            modules = ?chain.module_names(),
            "middleware chain loaded"
        );
        // The two lanes are two PHASES, and saying so at startup is the only
        // way `order` is not a quiet lie: native modules run before the request
        // body is read and outside PHP; `php:` mounts run inside the PHP
        // request, after the body, immediately before the application script.
        // `order` sorts within each phase and cannot interleave them.
        if chain.has_php_mounts() {
            tracing::info!(
                php_mounts = ?chain.php_mount_names(),
                "PHP middleware mounted (EXPERIMENTAL) — these run INSIDE the PHP request, \
                 after the request body has been read and after every native module, so they \
                 cannot reject before the body transfer the way a native module can"
            );
            chain.check_php_mount_scripts(
                &config.server.document_root,
                config.server.sites_dir.is_some(),
            )?;
        }
        // In cluster mode, the built-in ratelimit middleware counts each
        // window with KV INCR. Since #416 the resulting value replicates as
        // a last-arrival-wins write, not an atomic cluster-wide add, so
        // concurrent increments on different nodes can overwrite one another
        // and the limit is approximate (see
        // site/content/roadmap/clustered-kv-v2.md, "Replicated counters").
        // Surface that at startup instead of leaving operators to find it in
        // prod.
        //
        // Matched through `builtin_short_name`, not the raw `library` string:
        // the module answers to `ratelimit`, `rate-limit`, `rate_limit`, the
        // `ephpm-middleware-ratelimit` crate forms, and a path to its cdylib
        // shell, and the warning must fire for every one of them.
        if config.cluster.enabled && chain.mounts_builtin("ratelimit") {
            tracing::warn!("{CLUSTER_RATELIMIT_WARNING}");
        }
        Some(Arc::new(chain))
    };

    // Peer handoff of large KV values (`[kv.snapshot] peer_handoff`): built
    // inside the cluster block, used before the accept loop (pull) and after
    // it (push).
    let mut kv_handoff: Option<Arc<ephpm_cluster::PeerHandoff>> = None;
    // Gossip-tier bulk transfer (#631): built for EVERY clustered node (not
    // gated on peer_handoff — it fixes the small tier's slow per-MTU catch-up,
    // which affects every node on rejoin), pulled concurrently with the accept
    // loop below.
    let mut kv_gossip_pull: Option<Arc<ephpm_cluster::GossipBulkTransfer>> = None;

    // Large-tier anti-entropy (`[cluster.kv] anti_entropy_interval_secs`):
    // built inside the cluster block, spawned alongside the accept loop and
    // aborted at drain. Reconciles this node's large KV copies against the
    // current replica set so origin/ex-replica copies converge without waiting
    // for a gossip marker (#632).
    let mut kv_anti_entropy: Option<Arc<ephpm_cluster::AntiEntropy>> = None;

    // Start cluster gossip before DB proxies — clustered SQLite needs the handle.
    let cluster_handle = if config.cluster.enabled {
        // Fail closed on an unauthenticated cluster: an empty secret means
        // gossip and the KV data plane run as plaintext with no auth, so any
        // host on the cluster network can forge KV writes. Require a secret
        // unless the operator explicitly opts into insecure mode.
        config
            .cluster
            .ensure_secure()
            .map_err(|msg| anyhow::anyhow!(msg))
            .context("refusing to start clustering without authentication")?;
        if config.cluster.allow_insecure_no_auth && config.cluster.secret.is_empty() {
            tracing::warn!(
                "[cluster] allow_insecure_no_auth = true with an empty secret: gossip and the \
                 KV data plane are running as UNAUTHENTICATED PLAINTEXT. Any host on the cluster \
                 network can read and forge KV writes. Only use this on a fully trusted private \
                 network with the gossip and data-plane ports firewalled from untrusted hosts."
            );
        }

        let handle = ephpm_cluster::start_gossip(&config.cluster)
            .await
            .context("failed to start cluster gossip")?;
        tracing::info!(
            node_id = %handle.self_node().id,
            cluster_id = %handle.cluster_id(),
            "cluster gossip started"
        );

        // Start the KV TCP data plane for large-value cross-node fetches.
        // When [cluster] secret is set, frames are sealed with a key
        // derived from it (nodes without the secret cannot read/inject).
        // It binds the `[cluster] bind` IP (not 0.0.0.0) on
        // `[cluster.kv] data_port`, and that port is advertised to peers over
        // gossip so each peer dials the port this node really listens on.
        let data_addr = handle.kv_data_plane_addr();
        let data_plane_store = Arc::clone(&kv_store);
        let data_plane_cipher = if config.cluster.secret.is_empty() {
            None
        } else {
            Some(Arc::new(ephpm_cluster::ClusterCipher::for_kv_data_plane(&config.cluster.secret)))
        };
        // In multi-tenant mode the data plane must route per-site keys into
        // the owning vhost's store (the large-value counterpart of the gossip
        // applier's routing); otherwise a tenant's large value would land in
        // the receiving node's GLOBAL keyspace. Single-keyspace nodes keep the
        // original listener exactly as before.
        let data_plane_sites = multi_tenant_kv.clone();
        // Shared last-writer-wins ordering map: threaded through the
        // replicator (records origin writes), the gossip applier (records
        // remote applies) and the data plane (records stamped replica
        // writes), so every path that lands a value on this node agrees on
        // which write is newest.
        let applied = ephpm_cluster::clustered_store::new_applied_write_map();
        let cluster_handle = Arc::new(handle);

        // Publish live gossip membership as the `ephpm_cluster_nodes` gauge.
        spawn_cluster_membership_sampler(Arc::clone(&cluster_handle));

        // The router the data plane serves. It also answers peer warm-up
        // pulls (`OP_SHARE`) from the handoff source when `[kv.snapshot]
        // peer_handoff` is on, and is the router this node's own pull and
        // push walk — so a value handed off lands exactly as a replica write.
        let handoff_source = config.kv.snapshot.peer_handoff.then(|| {
            ephpm_cluster::HandoffSource::new(Arc::clone(&cluster_handle), &config.cluster.kv)
        });
        let data_plane_router = match data_plane_sites {
            Some(sites) => {
                ephpm_cluster::data_plane::KvRouter::multi_tenant(data_plane_store, sites)
            }
            None => ephpm_cluster::data_plane::KvRouter::global(data_plane_store),
        }
        .with_applied(Arc::clone(&applied))
        // Answer gossip-tier bulk pulls (#631) with this node's small tier.
        // Always on for a clustered node: the slow per-MTU gossip catch-up it
        // works around affects every node on rejoin, not just large-value
        // replicas.
        .with_gossip_share(config.cluster.kv.small_key_threshold, cluster_handle.self_node().id);
        let data_plane_router = match &handoff_source {
            Some(source) => data_plane_router.with_handoff(Arc::clone(source)),
            None => data_plane_router,
        };
        if let Some(source) = &handoff_source {
            kv_handoff = Some(ephpm_cluster::PeerHandoff::new(
                Arc::clone(&cluster_handle),
                data_plane_cipher.clone(),
                data_plane_router.clone(),
                Arc::clone(source),
                &config.cluster.kv,
            ));
        }
        // The gossip bulk transfer shares the same router (its applied map), so
        // a pulled small-tier entry lands exactly as a gossip-applied write.
        kv_gossip_pull = Some(ephpm_cluster::GossipBulkTransfer::new(
            Arc::clone(&cluster_handle),
            data_plane_cipher.clone(),
            data_plane_router.clone(),
            &config.cluster.kv,
        ));

        // Large-tier anti-entropy reconciler. It shares the data-plane router
        // (same stores + applied map), so a dropped copy and an adopted value
        // land exactly as the live read/write paths would. Independent of
        // `peer_handoff` — it is a steady-state safety net, not a restart one.
        // Built even when disabled (zero interval); `run()` returns at once.
        kv_anti_entropy = Some(ephpm_cluster::AntiEntropy::new(
            &cluster_handle,
            data_plane_cipher.clone(),
            data_plane_router.clone(),
            &config.cluster.kv,
        ));
        tokio::spawn(async move {
            if let Err(e) = ephpm_cluster::data_plane::serve_router(
                data_plane_router,
                data_addr,
                data_plane_cipher,
            )
            .await
            {
                tracing::error!(%e, "KV data plane error");
            }
        });

        // Wire the local KV Store through the ClusteredStore replicator so
        // RESP + PHP native writes routed via `Store::set`/`remove`/`expire`
        // fan out to cluster peers (small values via chitchat gossip; large
        // values via the TCP data plane with `replication_factor` copies).
        //
        // This resolves the gap where a `SET foo bar` on node A would only
        // touch node A's local map — issue #143. Without this hook the
        // clustered KV knobs (`[cluster.kv].replication_factor` /
        // `.replication_mode`) are silent no-ops from the RESP + PHP lanes,
        // and cluster-wide features like OPcache invalidation cannot fan
        // out across nodes.
        let clustered = ephpm_cluster::ClusteredStore::new(
            Arc::clone(&kv_store),
            Arc::clone(&cluster_handle),
            config.cluster.kv.clone(),
            if config.cluster.secret.is_empty() {
                None
            } else {
                Some(Arc::new(ephpm_cluster::ClusterCipher::for_kv_data_plane(
                    &config.cluster.secret,
                )))
            },
        );
        // Wake the hot-key invalidation watcher (no-op when hot_key_cache
        // is disabled in config).
        clustered.init_hot_key_watcher().await;
        // Serve reads through peers until this node's gossip catch-up is
        // complete: a (re)started node otherwise serves whatever version its
        // per-peer, version-ordered catch-up delivered first, which can be a
        // copy a peer has already superseded — for minutes (#631).
        clustered.init_catch_up_gate().await;

        let replicator = ephpm_cluster::KvReplicator::new(
            Arc::clone(&clustered),
            tokio::runtime::Handle::current(),
            Arc::clone(&applied),
        );
        kv_store.set_replicator(Some(replicator as Arc<dyn ephpm_kv::store::Replicator>));

        // Per-vhost keyspaces replicate too. Each site's Store is created
        // lazily (on a request, a RESP AUTH, or an inbound replicated write),
        // so the replicator is installed by a factory at creation time rather
        // than up-front — there is no window in which a vhost's writes are
        // silently node-local. A site replicator namespaces that vhost's keys
        // on the wire (`site_namespace`) and materializes into that vhost's own
        // store, so tenant keyspaces stay isolated on every node.
        if let Some(sites) = &multi_tenant_kv {
            let factory_clustered = Arc::clone(&clustered);
            let factory_applied = Arc::clone(&applied);
            // Captured HERE, in async context, and moved into the factory. The
            // factory itself runs on a request thread during a site's first
            // access, where `Handle::current()` would panic off a runtime
            // thread — and blocking there would stall dispatch.
            let factory_handle = tokio::runtime::Handle::current();
            let factory: ephpm_kv::multi_tenant::SiteReplicatorFactory =
                Arc::new(move |site: &str, store: &Arc<ephpm_kv::store::Store>| {
                    // Pure construction over the store handed in — the factory
                    // never resolves a store itself, so it cannot re-enter the
                    // registry that is mid-creation for this very site.
                    ephpm_cluster::SiteKvReplicator::new(
                        Arc::clone(&factory_clustered),
                        Arc::clone(store),
                        site,
                        factory_handle.clone(),
                        Arc::clone(&factory_applied),
                    ) as Arc<dyn ephpm_kv::store::Replicator>
                });
            sites.set_replicator_factory(Some(factory));
            tracing::info!("clustered KV replication enabled for per-vhost keyspaces");
        }

        // Materialize REMOTE gossip-tier writes into this node's local
        // Store so raw-store readers (RESP GET, PHP native functions, the
        // OPcache watcher) see cluster writes; the origin node materializes
        // synchronously inside the replicator. In multi-tenant mode an
        // enveloped key is routed into its own vhost's store instead.
        ephpm_cluster::clustered_store::start_gossip_applier_multi_tenant(
            &cluster_handle,
            Arc::clone(&kv_store),
            multi_tenant_kv.clone(),
            applied,
        )
        .await;

        tracing::info!(
            small_key_threshold = config.cluster.kv.small_key_threshold,
            replication_factor = config.cluster.kv.replication_factor,
            replication_mode = %config.cluster.kv.replication_mode,
            per_vhost = multi_tenant_kv.is_some(),
            "clustered KV replicator installed on local Store"
        );

        Some(cluster_handle)
    } else {
        None
    };

    // Cluster channel — lazy-bound. Bound only if a channel feature
    // (today: Turso CDC replication) is enabled on this node. When no
    // feature asks, `maybe_start_cluster_channel` returns `Ok(None)`
    // and no socket is bound — preserving byte-identical startup for
    // any config that doesn't opt in to a channel feature.
    let channel_handle = if let Some(ref cluster_handle) = cluster_handle {
        let features = resolve_channel_features(&config);
        ephpm_cluster::maybe_start_cluster_channel(
            &config.cluster.channel,
            &config.cluster.secret,
            cluster_handle,
            features,
        )
        .await
        .context("failed to start cluster channel")?
    } else {
        None
    };

    // Create shared query stats collector. The label-series cap keeps
    // Prometheus cardinality bounded regardless of query template
    // explosion (see `StatsConfig::metric_label_series_max`).
    let query_stats = ephpm_query_stats::QueryStats::new(ephpm_query_stats::StatsConfig {
        enabled: config.db.analysis.query_stats,
        slow_query_threshold: parse_duration(&config.db.analysis.slow_query_threshold)
            .unwrap_or(Duration::from_secs(1)),
        max_digests: config.db.analysis.digest_store_max_entries,
        metric_label_series_max: config.db.analysis.metric_label_series_max,
    });

    // Per-site database registry (secure multi-tenancy): build and register it
    // with the PHP `ephpm_db_*` bridge BEFORE the HTTP listeners bind, so the
    // bridge is wired before any request can run. Fails closed if `[db.sqlite]
    // dir` is missing in multi-site mode.
    //
    // `Some` also carries the per-site MySQL credentials: the wire listener
    // verifies against them and the router injects them, so both are handed
    // this one value rather than deriving their own.
    let (per_site_wire_auth, per_site_cluster) = match wire_per_site_db(
        &config,
        &query_stats,
        cluster_handle.as_ref(),
        channel_handle.as_ref(),
    )? {
        Some((auth, cluster_wiring)) => (Some(auth), cluster_wiring),
        None => (None, None),
    };

    // Upstream health for every configured SQL proxy, built BEFORE the HTTP
    // listeners so `/_ephpm/ready` can never report ready in the window
    // between the router existing and the proxies starting. Fails startup on
    // a malformed proxy URL.
    let db_health = db_health::DbProxyHealth::from_config(&config)?;

    // Bind the HTTP listeners BEFORE constructing DB proxies: proxy startup
    // now retries a down backend with backoff (up to ~40s per proxy), and if
    // that ran first the listen sockets wouldn't exist yet — long enough for
    // orchestrator TCP readiness probes to kill the pod. With the sockets
    // bound, probes pass and connections queue in the accept backlog while
    // the proxies come up. Hard proxy errors still fail startup.
    // Effective node id for PHP's EPHPM_NODE_ID: the running gossip node's id
    // when clustered (distinct per node even if `[cluster] node_id` was left
    // empty and auto-derived), else None (Router falls back to config).
    let effective_node_id = cluster_handle.as_ref().map(|h| h.self_node().id.clone());

    // Request timeline ring buffer (`/_ephpm/requests`): on by default in
    // dev mode, opt-in via [server.diagnostics] request_log in serve mode.
    let request_log = config
        .server
        .diagnostics
        .effective_request_log(dev_mode)
        .then(|| Arc::new(timeline::RequestLog::new(timeline::REQUEST_LOG_CAPACITY)));
    if request_log.is_some() {
        tracing::info!(
            capacity = timeline::REQUEST_LOG_CAPACITY,
            "request timeline enabled — last requests served at /_ephpm/requests"
        );
        warn_internal_access_exposure(
            &config,
            "[server.diagnostics]",
            "/_ephpm/requests",
            &config.server.diagnostics.allow,
            &config.server.diagnostics.deny,
            config.server.diagnostics.token.as_deref(),
            dev_mode,
        );
    }

    // Start the multi-tenant MySQL listener BEFORE the router, so the router
    // only ever injects `DB_*` credentials for an endpoint that is actually
    // bound. A bind failure here is fatal (same contract as the other DB
    // proxies) rather than leaving every tenant's `pdo_mysql` pointed at a
    // dead port with no indication why.
    let mut per_site_wire_handles = Vec::new();
    // The `Some`/`Some` arm is the only reachable one when an auth exists —
    // `wire_per_site_db` returns `Some` only with `[db.sqlite]` present — but
    // pairing them here avoids asserting that in a way that could panic.
    let per_site_db_wire = match (per_site_wire_auth, config.db.sqlite.as_ref()) {
        // `[db.sqlite.proxy] mysql_wire_enabled = false`: bridge-only mode. The
        // per-site registry and `ephpm_db_*` bridge were already wired up by
        // `wire_per_site_db` above; here we deliberately skip the wire FRONTEND
        // (no `:3306` bind) and hand the router `None` so it advertises no
        // `DB_HOST`/`DB_PORT`/`DB_USER`/`DB_PASSWORD` for an endpoint that does
        // not exist. In-process database access via `ephpm_db_*` is unaffected.
        (Some(_auth), Some(sqlite)) if !per_site_wire_enabled(sqlite) => {
            tracing::info!(
                "per-site MySQL wire listener DISABLED ([db.sqlite.proxy] mysql_wire_enabled = \
                 false): not binding {:?}. Per-site databases are reachable only through the \
                 in-process ephpm_db_* bridge (no pdo_mysql); no DB_* credentials are injected.",
                sqlite.proxy.mysql_listen
            );
            None
        }
        (Some(auth), Some(sqlite)) => {
            let listen = start_per_site_wire(
                sqlite,
                &auth,
                config.db.analysis.log_failed_sql,
                &mut per_site_wire_handles,
            )
            .await?;
            Some((auth, listen))
        }
        _ => None,
    };

    // Baseline authentication for the SHARED SQL wire listeners ([db.mysql]
    // proxy, single-node / whole-database clustered [db.sqlite]). Resolved ONCE
    // here so the listener (its authenticator) and the router (the credential
    // it injects into $_SERVER) agree — the per-process random fallback would
    // otherwise differ between them. Per-site mode is NOT covered here: it has
    // its own per-vhost credential (`per_site_wire_auth`). When no shared
    // listener exists we stay `Disabled` (and silent) rather than mint and log
    // a credential nothing uses. Finding F4 (multi-tenant breakout audit).
    let shared_db_wire = if shared_db_wire_present(&config, cluster_handle.is_some()) {
        wire_auth::SharedWireAuth::resolve(&config)?
    } else {
        wire_auth::SharedWireAuth::Disabled
    };

    // A shared SQL wire listener in a multi-tenant deployment gives every
    // tenant the SAME database — the shared credential authenticates the
    // *server*, not a tenant, so one tenant's PHP reads and writes every
    // other's data. Per-site mode (one database per vhost, per-vhost
    // credential) is the isolating configuration. Warn loudly; don't refuse,
    // because a single trusted-app multi-site front end is a legitimate (if
    // unusual) shape.
    if config.server.sites_dir.is_some()
        && shared_db_wire_present(&config, cluster_handle.is_some())
    {
        tracing::warn!(
            "[server] sites_dir is set together with a SHARED SQL wire listener ([db.mysql] or \
             single-node / whole-database clustered [db.sqlite]). Every virtual host shares ONE \
             database with NO tenant isolation — any tenant's PHP can read and write every other \
             tenant's data. For per-tenant isolation use per-site mode: [db.sqlite] with \
             [db.sqlite] dir set (and, clustered, [db.sqlite.replication] per_site = true)."
        );
    }

    // Shared "am I the writable SQLite target?" view, exposed at
    // `/_ephpm/primary` for active-passive load-balancer routing. Starts `true`
    // (a standalone/non-clustered node is trivially writable); in
    // clustered-SQLite mode `start_db_proxies` hands this exact `Arc` to the
    // CDC election path, which flips it on every role change. Built before the
    // router so the same handle reaches both the request path (via
    // `with_primary_view`) and the election (via `start_db_proxies`).
    let primary_view = Arc::new(AtomicBool::new(true));

    // Warm-restart KV snapshots: load before any listener opens, so the first
    // request served is served warm. Bounded by `[kv.snapshot] load_timeout`;
    // a file that does not verify is ignored (cold start), never fatal.
    let kv_snapshot = kv_snapshot::KvSnapshotService::from_config(
        &config,
        Arc::clone(&kv_store),
        multi_tenant_kv.clone(),
        effective_node_id.as_deref(),
        // With peer handoff the snapshot is restored only when no peer is
        // found after the join wait (see `load_after_pull`).
        kv_handoff.is_some(),
    )
    .context("failed to set up KV snapshots")?;
    if let Some(svc) = &kv_snapshot {
        svc.load_at_startup().await;
    }
    let kv_snapshot_periodic =
        kv_snapshot.as_ref().and_then(kv_snapshot::KvSnapshotService::spawn_periodic);

    // Scheduled embedded-database backups (`[db.sqlite.backup]`): the task
    // opens its own gated engine handle per database per tick, so it needs
    // nothing from the serving factories and can start now. In clustered
    // modes it gates each database on this node's election/HRW ownership
    // (whole-DB: the shared `primary_view`; per-site: `hrw_owner`) so each is
    // snapshotted by exactly one node.
    let db_backup =
        db_backup::DbBackupService::from_config(&config, cluster_handle.as_ref(), &primary_view)
            .context("failed to set up embedded database backups")?;
    let db_backup_periodic = db_backup.as_ref().map(db_backup::DbBackupService::spawn_periodic);

    // Distributed cron scheduler (`[cron]`): spawned here so it holds the same
    // cluster handle and KV store the rest of the server uses. Disabled ⇒
    // `None`, no task. The `Arc<CronScheduler>` is handed to the router for the
    // `/_ephpm/cron` status endpoint; the loop `JoinHandle` is aborted at drain.
    let cron_self_id = cluster_handle
        .as_ref()
        .map(|h| h.self_node().id.clone())
        .or_else(|| effective_node_id.clone())
        .unwrap_or_else(|| "local".to_string());
    // Finding M3: hand siteless (operator) cron children the shared wire
    // listener's DB_* — the same map an HTTP request's $_SERVER gets (php-cli
    // reads $_SERVER from the environment) — so an operator's own pdo_mysql cron
    // script authenticates to the now-required-by-default listener. `None`
    // (auth disabled / [db.postgres] / [db.mysql] inject_env = false / no shared
    // listener) → empty, so nothing is injected. Per-site (tenant) cron is never
    // handed this (see `exec_request`).
    let cron_siteless_db_env =
        build_shared_db_env_vars(&config, &shared_db_wire, config.cluster.enabled)
            .unwrap_or_default();
    let (cron_scheduler, cron_periodic) = match cron_scheduler::spawn(
        &config,
        cluster_handle.clone(),
        cron_self_id,
        Arc::clone(&kv_store),
        cron_siteless_db_env,
    ) {
        Some((scheduler, handle)) => (Some(scheduler), Some(handle)),
        None => (None, None),
    };

    // Multi-tenant breakout audit finding F3, part 2: decide and preflight the
    // self-applied Landlock sandbox for the PHP execution engine BEFORE
    // `bind_listeners` spawns the PHP pools. Each PHP thread arms the sandbox on
    // itself at startup (see `fpm_pool`/`worker_pool`/`debug_lane`), so the
    // decision and path set must be stored before any of those threads exist. In
    // `Enforce` mode this fails startup if the kernel does not support Landlock.
    server_sandbox::init(&config, dev_mode).context("failed to initialise the engine sandbox")?;

    let listeners = bind_listeners(
        &config,
        kv_store,
        multi_tenant_kv,
        metrics_handle,
        middleware_chain,
        effective_node_id,
        Arc::clone(&db_health),
        request_log,
        per_site_db_wire,
        Arc::clone(&primary_view),
        kv_snapshot.clone(),
        db_backup.clone(),
        cron_scheduler,
        dev_mode,
        &shared_db_wire,
    )
    .await?;

    let db_handles = start_db_proxies(
        &config,
        cluster_handle.as_ref(),
        channel_handle.as_ref(),
        &query_stats,
        &db_health,
        Arc::clone(&primary_view),
        per_site_cluster,
        &shared_db_wire,
    )
    .await?;
    // Everything root is needed for is now done: privileged ports are bound,
    // DB proxies and per-site wire listeners are up, the generated php.ini has
    // been read at MINIT, and ACME/sqlite/vhost directories exist. Drop the
    // whole process to the unprivileged uid (if configured) before we accept a
    // single request. No PHP has run yet, so no request-carrying thread can
    // race the process-wide credential change.
    // The KV snapshot directory (and the staging dir in object mode) is
    // written by the periodic and shutdown saves, i.e. after the drop; so is
    // the database backup's staging directory.
    let mut snapshot_paths =
        kv_snapshot.as_ref().map(|svc| svc.runtime_paths()).unwrap_or_default();
    if let Some(svc) = &db_backup {
        snapshot_paths.extend(svc.runtime_paths());
    }
    privdrop::drop_privileges(&config, &snapshot_paths).context("failed to drop privileges")?;

    // Reap per-vhost temp/session roots left by sites that no longer exist
    // (runs as the post-drop uid, which owns the base). Live sites keep theirs.
    if let Some(sites_dir) = config.server.sites_dir.clone() {
        std::thread::spawn(move || {
            let base = std::env::temp_dir().join("ephpm-vhosts");
            let n =
                router::reap_orphaned_vhost_state(&base, &sites_dir, router::VHOST_REAP_MIN_AGE);
            if n > 0 {
                tracing::info!(removed = n, "reaped temp/session state of deleted vhosts");
            }
        });
    }

    // Peer warm-up: pull this node's share of large KV values from its
    // peers — a join wait of up to 10 s for gossip to list a peer (not
    // shortened by `load_timeout`, since `peers == 0` is what lets the
    // snapshot be restored), then the transfer bounded by `load_timeout`.
    // It runs *concurrently with the accept loop*, not before it: holding
    // the first request back for the ~2 s the transfer takes roughly
    // doubled the node's downtime per restart, and the lab measured
    // 1.3–1.7x the small-tier stale reads of a plain restart from that
    // alone (the gossip tier's own catch-up is what goes stale; longer
    // downtime widens it). Serving during the pull is safe by
    // construction: every pulled entry lands through the stamped-write
    // path, so a request racing the pull sees a miss — never an older
    // value — exactly what a node with handoff off would serve.
    let warm_up = kv_handoff.as_ref().map(|handoff| {
        let handoff = Arc::clone(handoff);
        let snapshot = kv_snapshot.clone();
        let deadline = tokio::time::Instant::now() + kv_snapshot::load_timeout_from(&config);
        let expect_peers = !config.cluster.join.is_empty();
        tokio::spawn(async move {
            let report = handoff.pull(deadline, expect_peers).await;
            kv_snapshot::record_handoff("in", &report);
            // Alone (no alive peer within the join wait): the snapshot is
            // the only copy there is, so restore it. With peers present
            // nothing is restored from it — gossip and the pull are the
            // sources.
            if let Some(svc) = &snapshot {
                svc.load_after_pull(report.peers).await;
            }
        })
    });

    // Gossip-tier bulk fill (#631): pull the whole small tier from every alive
    // peer over the data plane so a (re)joining node's local store is complete
    // in seconds, instead of the seconds-to-minutes the per-MTU, version-order
    // chitchat catch-up takes (and which a tombstone-grace reset storm can keep
    // from ever finishing). Runs concurrently with the accept loop for the same
    // reason as the large-value warm-up above, and is safe during serving for
    // the same reason: every entry lands through the stamped-write path, so a
    // read racing it sees a miss, never an older value. It does NOT open the
    // catch-up gate early — live-write freshness during the remaining gossip
    // convergence stays the gate's job.
    let gossip_warm_up = kv_gossip_pull.as_ref().map(|pull| {
        let pull = Arc::clone(pull);
        let deadline = tokio::time::Instant::now() + kv_snapshot::load_timeout_from(&config);
        let expect_peers = !config.cluster.join.is_empty();
        tokio::spawn(async move {
            let report = pull.pull(deadline, expect_peers).await;
            kv_snapshot::record_handoff("gossip-in", &report);
        })
    });

    // Large-tier anti-entropy: reconcile this node's large KV copies against
    // the current replica set on a timer, concurrently with the accept loop.
    // A disabled (zero-interval) reconciler returns immediately. Aborted at
    // drain below.
    let anti_entropy = kv_anti_entropy.as_ref().filter(|ae| ae.enabled()).map(|ae| {
        let ae = Arc::clone(ae);
        tokio::spawn(ae.run())
    });

    let served = accept_loop(listeners).await;

    // Stop the anti-entropy timer before draining — its passes are pure
    // reconciliation and have no shutdown work to finish.
    if let Some(anti_entropy) = anti_entropy {
        anti_entropy.abort();
    }

    // A drain that begins before the warm-up finished: abandon the pull
    // rather than push while still pulling (both walk the same stores and
    // the peers are about to take over this node's slots anyway).
    if let Some(warm_up) = warm_up
        && !warm_up.is_finished()
    {
        warm_up.abort();
        tracing::info!("shutdown began before the KV warm-up pull finished; pull abandoned");
    }
    if let Some(gossip_warm_up) = gossip_warm_up
        && !gossip_warm_up.is_finished()
    {
        gossip_warm_up.abort();
        tracing::info!("shutdown began before the KV gossip bulk pull finished; pull abandoned");
    }

    // Requests are drained. In per-site clustered mode, announce the leave now,
    // before anything below closes the cluster channel: peers stop counting
    // this node as an owner within a gossip round and re-home its sites, so
    // they stop forwarding to a channel that is about to close. The handover
    // wait overlaps the KV work below. See `drain` for the whole ordering.
    //
    // #656: in *every* clustered mode, flush the gossip writer's coalescing
    // queue before the process winds down (the writer task is detached and the
    // runtime stops moments later), or the last up-to-`DRAIN_IDLE` of queued
    // small-tier KV writes never reach gossip state and are lost to peers on
    // restart. The per-site leave flushes as part of `mark_draining`; the other
    // clustered modes (whole-database, KV-only) announce no leave, so they must
    // flush here. The flush is idempotent and bounded, and runs before the
    // channel is closed below.
    let leave = match &cluster_handle {
        Some(cluster) if is_per_site_clustered(&config, true) => {
            let leave = drain::announce_leave(cluster).await;
            turso_cdc::stop_replication_drivers();
            Some(leave)
        }
        Some(cluster) => {
            cluster.flush_gossip_writer().await;
            None
        }
        None => None,
    };

    // Whole-database clustered primary: wait for every attached replica to apply
    // the CDC head before the channel closes, so a primary deleted right after
    // this graceful drain does not lose its shipped-but-not-yet-applied tail
    // (v0.16.2). Run as LATE as possible — right before `channel.shutdown()`
    // below, after the KV handoff/snapshot and the cron abort — to shrink the
    // window in which a straggler commits after the gate (F2). The channel is
    // still open and the replication drivers still ship here (they stop only at
    // `stop_replication_drivers()` below). Gate on **whole-database** clustered
    // mode specifically (`EmbeddedSqliteMode::Clustered`), not every
    // `is_clustered_sqlite`: per-site clustered is a different variant that never
    // registers `WHOLE_DB_MGMT` yet sets `primary_view` on every node, so a
    // broader predicate would spin the full timeout on every per-site shutdown
    // (R1). Non-primaries are not the writer and skip it.
    //
    // The wire listener is stopped *first* (immediately before the gate below,
    // #706), so no new wire write — a detached cron child's `pdo_mysql`, an
    // operator's `mysql` — can land after the gate samples the head. The CDC
    // shipping drivers stay up through the gate (they stop only at
    // `stop_replication_drivers()` below) so the already-captured tail still
    // ships to replicas while the gate waits for them to apply it.
    let whole_db_drain = cluster_handle.as_ref().filter(|_| {
        embedded_sqlite_mode(&config) == EmbeddedSqliteMode::Clustered
            && primary_view.load(std::sync::atomic::Ordering::Relaxed)
    });

    // Requests are drained. Hand this node's large KV values to the peers
    // that take over their replica slots — while gossip still lists this
    // node and the data plane is still up on both ends. Then the snapshot.
    if let Some(handoff) = &kv_handoff {
        let deadline = tokio::time::Instant::now() + kv_snapshot::load_timeout_from(&config);
        let report = handoff.push(deadline).await;
        kv_snapshot::record_handoff("out", &report);
    }

    // Requests are drained. Write the warm-restart KV snapshot first — it
    // reflects the last request served, and it needs nothing below to still
    // be running. A periodic save that is mid-flight finishes first (the
    // service serialises saves); the periodic task is stopped so it cannot
    // start another.
    if let Some(task) = kv_snapshot_periodic {
        task.abort();
    }
    if let Some(svc) = &kv_snapshot {
        svc.save_at_shutdown().await;
    }
    // Stop the backup scheduler before the databases are closed below. A
    // tick mid-flight is abandoned at its next await (its staging files go
    // with the staging directory when the service drops); the object it was
    // writing, if any, is simply not there — the previous one is.
    if let Some(task) = db_backup_periodic {
        task.abort();
    }
    // Stop the cron scheduler loop: a run already in flight is a detached child
    // process the scheduler no longer supervises (abandoned, like a backup
    // tick), but no new ticks fire.
    if let Some(task) = cron_periodic {
        task.abort();
    }

    // Requests are drained (bounded by `[server.timeouts] shutdown`). Now close
    // the embedded databases cleanly — deliberately NOT under that bound:
    //
    // 1. Stop every source of writes, so a log truncated below stays empty:
    //    the cluster channel (statements forwarded to this node by peers), the
    //    per-site replication drivers (replicated batches, snapshots and
    //    handoffs applied here), and the database listeners and stream
    //    handlers.
    // 2. Truncate every open database's write-ahead log (`db_shutdown`),
    //    which runs to completion.
    //
    // A node that announced its leave first keeps the channel open until the
    // sites' new owners have pulled what they need from it (`drain`).
    if let Some(leave) = leave {
        leave.await_handover().await;
    }
    // Whole-database primary: the last step before the channel closes (F2) —
    // wait for replicas to apply the CDC head. `expect_replicas` is whether
    // gossip still lists an alive peer, so a replica that dropped mid-drain is
    // waited for rather than closed past (F3).
    if let Some(cluster) = whole_db_drain {
        // (a, #706) Stop accepting and serving wire writes BEFORE the gate
        // samples the head, so a client still connected during shutdown cannot
        // commit after the gate — the real closure of the straggler window that
        // v0.16.2 only shrank. Only the wire listener is stopped; the CDC
        // shipping drivers keep running so the gate can still ship and confirm
        // the captured tail. Idempotent with the later `db_handles` sweep.
        turso_cdc::stop_whole_db_wire_listener();
        let self_id = cluster.self_node().id;
        let expect_replicas = cluster
            .nodes()
            .await
            .iter()
            .any(|n| n.id != self_id && n.state == ephpm_cluster::NodeState::Alive);
        turso_cdc::drain_whole_db_primary(expect_replicas).await;
    }
    if let Some(channel) = &channel_handle {
        channel.shutdown();
    }
    turso_cdc::stop_replication_drivers();
    for handle in db_handles.iter().chain(per_site_wire_handles.iter()) {
        handle.abort();
    }
    let checkpoint = db_shutdown::checkpoint_all().await;
    if !checkpoint.abandoned.is_empty() {
        tracing::warn!(
            sites = ?checkpoint.abandoned,
            "exiting with un-truncated WAL on these databases"
        );
    }
    served
}

/// How often the `ephpm_cluster_nodes` gauge is refreshed from gossip
/// membership. Short enough that the e2e convergence check (which retries for
/// 30 s) settles on a stable value quickly, without adding meaningful load.
const CLUSTER_MEMBERSHIP_SAMPLE_INTERVAL: Duration = Duration::from_secs(5);

/// Spawn a background task that publishes the alive cluster-member count as the
/// `ephpm_cluster_nodes` gauge on a fixed cadence.
///
/// Reads membership through [`ephpm_cluster::ClusterHandle::nodes`] — the same
/// accessor the cron scheduler and peer handoff already use — so it stays off
/// the replication hot path. Spawned once per clustered process; a single-node
/// process never calls this, so the gauge is only ever emitted while clustered.
/// The count includes this node itself (gossip always lists self as alive).
fn spawn_cluster_membership_sampler(cluster: Arc<ephpm_cluster::ClusterHandle>) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(CLUSTER_MEMBERSHIP_SAMPLE_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            let alive = cluster
                .nodes()
                .await
                .into_iter()
                .filter(|n| n.state == ephpm_cluster::NodeState::Alive)
                .count();
            // Leading `::` — `crate::metrics` shadows the external crate here.
            ::metrics::gauge!("ephpm_cluster_nodes").set(alive as f64);
        }
    });
}

/// Resolve which cluster-channel features are enabled on this node.
///
/// The single source of truth for the "if nothing needs it, don't bind
/// it" contract — extend this when adding a new channel feature.
///
/// The conditions must match the ones `start_db_proxies` uses to
/// actually take the CDC path, `is_clustered_sqlite()` included:
/// without that last check a config with `replication.role = "single"`
/// would open a channel listener and only *then* log that
/// `cdc_experimental` is being ignored.
fn resolve_channel_features(config: &Config) -> ephpm_cluster::ChannelFeatureFlags {
    // Clustered SQLite always replicates over the Turso CDC path as of
    // v0.7.0 (sqld removed), so the channel is needed exactly when the
    // SQLite config resolves to clustered mode. Turso is the only engine,
    // so there is no engine gate. Per-site clustered mode
    // (`is_per_site_clustered`) is a strict subset of `is_clustered_sqlite`,
    // so it is already covered here — its CDC/snapshot streams ride the same
    // channel — and needs no separate flag.
    let cdc =
        config.db.sqlite.as_ref().is_some_and(|s| is_clustered_sqlite(s, config.cluster.enabled));
    ephpm_cluster::ChannelFeatureFlags { cdc }
}

/// Which TLS mode the server is operating in.
enum TlsMode {
    /// No TLS — plain HTTP only.
    None,
    /// Manual TLS with a static cert/key loaded at startup.
    Manual(TlsAcceptor),
    /// Automatic ACME certificate provisioning (Let's Encrypt).
    Acme { challenge_config: Arc<ServerConfig>, default_config: Arc<ServerConfig> },
}

/// Resolved listener state after binding.
struct Listeners {
    main: TcpListener,
    tls_listener: Option<TcpListener>,
    tls_mode: TlsMode,
    redirect_http: bool,
    conn: ConnSettings,
    shutdown_timeout: Duration,
    router: Arc<Router>,
    limiter: Option<Arc<rate_limit::Limiter>>,
    file_cache: Option<Arc<file_cache::FileCache>>,
    /// Interval for file cache eviction sweeps (derived from `inactive_secs`).
    file_cache_eviction_interval: Duration,
    /// Persistent worker pool (worker mode), drained on shutdown.
    worker_pool: Option<Arc<worker_pool::WorkerPool>>,
    /// Bound QUIC endpoint serving HTTP/3, when `[server.http3]` is enabled.
    /// `None` means HTTP/3 is off — the TCP listeners are unaffected either
    /// way, since HTTP/3 is additive (UDP) rather than a replacement.
    http3_endpoint: Option<quinn::Endpoint>,
    /// The separate `[server.metrics] listen` listener, when configured.
    metrics_listener: Option<metrics_listener::MetricsListener>,
}

/// Connection-level settings passed into spawned tasks.
#[derive(Clone)]
struct ConnSettings {
    header_read_timeout: Duration,
    max_header_size: usize,
    /// Close connections with no read/write activity for this long.
    /// Zero disables the idle watchdog.
    idle_timeout: Duration,
    /// Cancelled once when the server begins shutting down. Every HTTP
    /// connection watches it and switches to hyper's graceful shutdown: the
    /// request in progress finishes, then the connection closes instead of
    /// waiting for the client's next keep-alive request.
    ///
    /// Without it, a client holding keep-alive connections open (any load
    /// generator, any busy reverse proxy) kept every connection in flight
    /// for the whole drain window, so a loaded node never finished shutting
    /// down inside `[server.timeouts] shutdown` (stress report F8) while an
    /// idle one stopped at once.
    shutdown: tokio_util::sync::CancellationToken,
}

/// Parse config, build TLS, and bind all listeners.
async fn bind_listeners(
    config: &Config,
    kv_store: Arc<ephpm_kv::store::Store>,
    // The one `MultiTenantStore` built by `start_kv_service`. `Some` exactly
    // when `[server] sites_dir` is set; shared with the RESP listener so PHP
    // and RESP clients see one keyspace per vhost.
    multi_tenant_kv: Option<ephpm_kv::multi_tenant::MultiTenantStore>,
    metrics_handle: Option<metrics_exporter_prometheus::PrometheusHandle>,
    middleware_chain: Option<Arc<middleware::MiddlewareChain>>,
    // Effective cluster node id (from the running gossip handle), injected into
    // PHP `$_SERVER` as `EPHPM_NODE_ID`. `None` in single-node mode, where the
    // Router falls back to `[cluster] node_id` from config.
    node_id: Option<String>,
    // Upstream health of the configured SQL proxies, so the readiness probe
    // reports 503 until each one has reached its upstream at least once.
    // (`request_log` follows below: the dev-mode request timeline buffer,
    // `None` when disabled — resolved in `serve` from
    // `[server.diagnostics] request_log` + the mode default.)
    db_health: Arc<db_health::DbProxyHealth>,
    request_log: Option<Arc<timeline::RequestLog>>,
    // Per-site `pdo_mysql` credentials, with the address of the listener that
    // accepts them. `Some` only in per-site mode *and* only once that listener
    // is confirmed bindable — so the router never advertises a database
    // endpoint that does not exist.
    per_site_db_wire: Option<(site_wire_auth::SiteWireAuth, String)>,
    // Shared clustered-SQLite "am I the primary?" view for `/_ephpm/primary`
    // (active-passive LB routing). Constant `true` for a standalone node; the
    // CDC election path flips it in clustered mode.
    primary_view: Arc<AtomicBool>,
    // Warm-restart KV snapshots, for the `/_ephpm/kv/snapshot` control
    // endpoint. `None` when `[kv.snapshot] mode = "off"`.
    kv_snapshot: Option<Arc<kv_snapshot::KvSnapshotService>>,
    // Scheduled database backups, for the `GET /_ephpm/db/backup` status
    // endpoint. `None` when `[db.sqlite.backup] enabled = false`.
    db_backup: Option<Arc<db_backup::DbBackupService>>,
    // Distributed cron scheduler, for the `GET /_ephpm/cron` status endpoint.
    // `None` when `[cron] enabled = false`.
    cron_scheduler: Option<Arc<cron_scheduler::CronScheduler>>,
    // `ephpm dev`: lifts the multi-site credential requirement on the
    // internal endpoints (see `Router::with_dev_mode_access`).
    dev_mode: bool,
    // Shared SQL wire-listener authentication (finding F4), resolved once in
    // `serve()` so the router injects the SAME credential the listener verifies.
    shared_db_wire: &wire_auth::SharedWireAuth,
) -> anyhow::Result<Listeners> {
    let addr: SocketAddr = config.server.listen.parse().context("invalid listen address")?;

    // `[server.limits]` resolved against the `[server] preview` preset:
    // explicit operator values win; unset fields take the preview defaults
    // when preview mode is on, the regular all-off defaults otherwise.
    let limits = config.server.effective_limits();
    log_preview_preset(config, &limits);
    log_php_execution_config(config);
    let limiter = {
        let l = rate_limit::Limiter::new(limits);
        if l.is_enabled() {
            tracing::info!("rate limiting enabled");
            Some(Arc::new(l))
        } else {
            None
        }
    };

    let conn = ConnSettings {
        header_read_timeout: Duration::from_secs(config.server.timeouts.header_read),
        max_header_size: config.server.request.max_header_size,
        idle_timeout: Duration::from_secs(config.server.timeouts.idle),
        shutdown: tokio_util::sync::CancellationToken::new(),
    };
    let file_cache = if config.server.file_cache.enabled {
        tracing::info!(
            max_entries = config.server.file_cache.max_entries,
            "open file cache enabled"
        );
        Some(Arc::new(file_cache::FileCache::new(&config.server.file_cache)))
    } else {
        None
    };
    // Determine TLS mode (before router creation so we can share the kv_store).
    let tls_mode = match config.server.tls.as_ref() {
        Some(tls_config) if tls_config.is_manual() => {
            let cert = tls_config.cert.as_ref().expect("is_manual checks cert");
            let key = tls_config.key.as_ref().expect("is_manual checks key");
            tracing::info!(
                cert = %cert.display(),
                key = %key.display(),
                "TLS enabled (manual)"
            );
            let acceptor = tls::build_tls_acceptor(cert, key)?;
            TlsMode::Manual(acceptor)
        }
        // DNS-01 wildcard lane (opt-in via `challenge = "dns-01"`). Checked
        // before the general ACME arm because it is the more specific case.
        // It shares the TLS *serving* path with manual mode: the resolver
        // inside the acceptor is hot-swapped by the renewal task, so no ACME
        // ClientHello inspection is needed (the challenge is answered over DNS,
        // not on the TLS socket).
        Some(tls_config) if tls_config.is_dns01() => {
            let acme_store =
                if config.cluster.enabled { Some(Arc::clone(&kv_store)) } else { None };
            let setup =
                dns01::start_dns01_acme(tls_config, acme_store, Some(&config.cluster.node_id))?;
            TlsMode::Manual(setup.acceptor)
        }
        Some(tls_config) if tls_config.is_acme() => {
            let acme_store =
                if config.cluster.enabled { Some(Arc::clone(&kv_store)) } else { None };
            let setup = acme::start_acme(tls_config, acme_store, Some(&config.cluster.node_id))?;
            TlsMode::Acme {
                challenge_config: setup.challenge_config,
                default_config: setup.default_config,
            }
        }
        Some(tls_config) if tls_config.cert.is_some() || tls_config.key.is_some() => {
            anyhow::bail!("TLS config must provide both cert and key, or neither (for ACME mode)");
        }
        _ => TlsMode::None,
    };

    // HTTP/3 (UDP) is bound before the router is built so the `Alt-Svc`
    // advertisement can be attached only if the QUIC socket really came up.
    //
    // The address it defaults to is whatever terminates TLS over TCP:
    // `[server.tls] listen` when a separate HTTPS listener is configured,
    // otherwise `[server] listen`. Same authority and port as HTTPS, different
    // transport — which is exactly what an `Alt-Svc: h3=":<port>"` promises.
    let https_addr: SocketAddr = match config.server.tls.as_ref().and_then(|t| t.listen.as_ref()) {
        Some(raw) => raw.parse().context("invalid TLS listen address")?,
        None => addr,
    };
    let (http3_endpoint, alt_svc) = match http3::Http3Params::resolve(config, https_addr)? {
        Some(params) => {
            let endpoint = http3::build_endpoint(params.listen, &params.cert, &params.key)?;
            // Read the port back off the socket rather than trusting config:
            // with `listen = "…:0"` the OS picks it, and advertising `:0`
            // would send every client to a port that is not there.
            let bound = endpoint
                .local_addr()
                .context("HTTP/3 endpoint has no local address after binding")?;
            let max_age = config.server.http3.alt_svc_max_age;
            tracing::info!(
                listen = %bound,
                alt_svc_max_age = max_age,
                "HTTP/3 (QUIC) listening on UDP"
            );
            if max_age == 0 {
                tracing::warn!(
                    "[server.http3] alt_svc_max_age = 0 suppresses the Alt-Svc header — \
                     browsers will never discover HTTP/3 and will stay on TCP"
                );
            }
            (Some(endpoint), Some((bound.port(), max_age)))
        }
        None => {
            // add-config-knob: the two supporting knobs only mean anything when
            // `enabled = true`. Warn rather than let them read as effective.
            if config.server.http3.listen.is_some() {
                tracing::warn!(
                    "[server.http3] listen is ignored while enabled = false — \
                     no QUIC socket is bound"
                );
            }
            if config.server.http3.alt_svc_max_age != 86400 {
                tracing::warn!(
                    "[server.http3] alt_svc_max_age is ignored while enabled = false — \
                     no Alt-Svc header is advertised"
                );
            }
            (None, None)
        }
    };

    // Worker mode: wire the worker ops table and spawn the persistent worker
    // pool BEFORE the router so PHP requests can be dispatched to it. PHP is
    // already initialized (in main.rs, before the tokio runtime). Per-request
    // mode leaves this None; the router builds the per-request execution pool
    // instead.
    let worker_pool = if config.php.is_worker_mode() {
        let script = config
            .resolve_worker_script()
            .context("worker mode: failed to resolve [php.worker] script")?;

        let (concurrency, source) = config.php.effective_concurrency_with_source();
        log_concurrency_source(concurrency, source);
        // Historical note: the worker count used to be forced to 1 on Windows
        // on the belief that Windows builds were NTS (single PHP context). The
        // Windows php-sdk's `php8embed.lib` is in fact ZTS (#326) — same
        // TSRM-per-thread model as Linux/macOS — and multi-worker mode was
        // verified behaviorally on Windows (3 workers, overlapping wall-clock
        // sleeps + fatal/recycle), so the clamp was removed.

        ephpm_php::PhpRuntime::install_worker_ops(config.php.worker.populate_superglobals);

        tracing::info!(
            stream_threshold = config.php.worker.stream_threshold,
            "worker mode: request bodies at/above [php.worker] stream_threshold \
             stream into the worker (flat memory); smaller bodies buffer"
        );

        let pool = worker_pool::WorkerPool::spawn(
            script.clone(),
            concurrency,
            config.php.worker.max_requests,
            config.php.effective_queue_depth(),
            Duration::from_secs(config.php.worker.boot_timeout),
            // A client that stops reading a streamed download for longer than
            // the idle timeout aborts the stream (frees the worker thread) —
            // same idleness contract the connection layer applies.
            Duration::from_secs(config.server.timeouts.idle),
            config.php.admission,
        );

        // Xdebug debug lane: fresh one-request worker threads for requests
        // Xdebug would start a step-debugging session for. Armed only when
        // the extension is loaded with step debugging on — otherwise `None`
        // and worker routing is untouched.
        let debug_lane = debug_lane::arm(
            script,
            config.php.worker.debug_workers,
            ephpm_php::xdebug::settings(),
            config.server.timeouts.request,
            Duration::from_secs(config.server.timeouts.idle),
        );
        Some((pool, debug_lane))
    } else {
        // add-config-knob: `[php.worker]` is structurally scoped to worker
        // mode, but an operator who configured it still deserves one line
        // saying it is not in force (the no-silent-no-op rule).
        if config.php.worker.is_customized() {
            tracing::info!(
                "[php.worker] is configured but [php] mode = \"per_request\" — \
                 worker-mode knobs are not in force (set [php] mode = \"worker\" \
                 to use them)"
            );
        }
        None
    };
    let (worker_pool, debug_lane) = match worker_pool {
        Some((pool, lane)) => (Some(pool), lane),
        None => (None, None),
    };

    // Native WebSockets (experimental). `None` when `[server.websocket]` is
    // disabled, which also means the PHP bridge stays unwired: `ephpm_ws_*`
    // then throws "not enabled" instead of silently pretending to deliver.
    let websocket = crate::websocket::WsRuntime::new(&config.server.websocket).map(Arc::new);
    if let Some(ref runtime) = websocket {
        ephpm_php::PhpRuntime::set_ws_registry(Arc::clone(&runtime.registry));
    }

    // Per-vhost eBPF network policies ([server.tenant_network] ebpf_policy for
    // TCP/loopback, unix_socket_policy for the AF_UNIX fence). Load + attach
    // BEFORE the router is built, then hand the Arc to it — the router tags
    // request threads whenever the handle exists, and both policies key on
    // that tag. Fail closed: with ebpf_policy = true a load/attach, range, or
    // overlap failure aborts startup; with unix_socket_policy = "required" a
    // fence failure does too — ePHPm must never come up with a policy the
    // operator asked for silently absent (docs-must-match-code).
    // Loopback service ports a tagged tenant is meant to reach — every bound
    // SQL wire listener + the KV RESP listener — so the egress fence's loopback
    // floor exempts exactly them (F-SSRF-1 review F-NEW-1). Computed here, where
    // the per-site wire listener and the cluster state are both known.
    let infra_ports = tenant_infra_ports(
        config,
        config.cluster.enabled,
        per_site_db_wire.as_ref().map(|(_, listen)| listen.as_str()),
    );
    let tenant_ebpf: Option<Arc<tenant_ebpf::TenantEbpf>> =
        start_tenant_ebpf(config, &infra_ports, dev_mode)?;

    // `Router::share` rather than `Arc::new`: a WebSocket session outlives the
    // request that created it and keeps dispatching PHP events through this
    // router, so the Arc has to be reachable from the router itself.
    let router = {
        let router = Router::new(
            config,
            kv_store,
            multi_tenant_kv,
            metrics_handle,
            limiter.clone(),
            file_cache.clone(),
            worker_pool.clone(),
        )
        .with_debug_lane(debug_lane)
        .with_tenant_ebpf(tenant_ebpf)
        .with_middleware_chain(middleware_chain)
        // Expose the effective gossip node id to PHP (EPHPM_NODE_ID). When
        // clustering is on this is the runtime id -- distinct per node even
        // when `[cluster] node_id` is left empty (auto-derived per pod in
        // Kind). In single-node mode this is None, so Router keeps whatever it
        // derived from `[cluster] node_id`.
        .with_node_id(node_id)
        .with_db_health(db_health)
        .with_primary_view(primary_view)
        .with_kv_snapshot(kv_snapshot)
        .with_db_backup(db_backup)
        .with_cron(cron_scheduler)
        .with_websocket(websocket)
        .with_request_log(request_log)
        .with_dev_mode_access(dev_mode)
        // Access logging is on whenever `[server.logging] access` names a
        // file; the file layer that consumes the records is built in `main`.
        .with_access_log(!config.server.logging.access.is_empty());

        let router = match per_site_db_wire {
            Some((auth, listen)) => router.with_per_site_db_wire(auth, listen),
            None => router,
        };

        // Inject the shared wire credential into PHP's $_SERVER DB_* for the
        // shared-listener modes ([db.mysql] proxy, single-node / whole-database
        // clustered [db.sqlite]) so stock pdo_mysql authenticates transparently.
        // `None` leaves the router's config-derived injection untouched (opt-out,
        // or a mode this does not cover — e.g. per-site or [db.postgres]).
        let router = match build_shared_db_env_vars(config, shared_db_wire, config.cluster.enabled)
        {
            Some(env_vars) => router.with_shared_db_wire(env_vars),
            None => router,
        };

        // Only advertise HTTP/3 once its UDP socket is confirmed bound.
        match alt_svc {
            Some((port, max_age)) => router.with_alt_svc(port, max_age),
            None => router,
        }
        .share()
    };

    let has_tls = !matches!(tls_mode, TlsMode::None);

    // Determine if we need a separate TLS listener.
    let tls_listen_addr: Option<SocketAddr> = config
        .server
        .tls
        .as_ref()
        .and_then(|t| t.listen.as_ref())
        .map(|s| s.parse().context("invalid TLS listen address"))
        .transpose()?;

    let redirect_http = has_tls
        && config.server.tls.as_ref().is_some_and(|t| t.redirect_http && t.listen.is_some());

    if config.server.tls.as_ref().is_some_and(|t| t.redirect_http && t.listen.is_none()) {
        tracing::warn!(
            "tls.redirect_http is set but tls.listen is not — \
             redirect has no effect without a separate HTTP listener"
        );
    }

    let main =
        TcpListener::bind(addr).await.with_context(|| format!("failed to bind to {addr}"))?;

    let tls_listener = match tls_listen_addr {
        Some(tls_addr) if has_tls => {
            if tls_addr == addr {
                anyhow::bail!(
                    "server.listen ({addr}) and server.tls.listen ({tls_addr}) \
                     must be different addresses"
                );
            }
            let listener = TcpListener::bind(tls_addr)
                .await
                .with_context(|| format!("failed to bind TLS to {tls_addr}"))?;
            tracing::info!(%tls_addr, "HTTPS listening");
            Some(listener)
        }
        _ => None,
    };

    if has_tls && tls_listener.is_none() {
        tracing::info!(%addr, "HTTPS listening");
    } else if redirect_http {
        tracing::info!(%addr, "HTTP listening (redirecting to HTTPS)");
    } else {
        tracing::info!(%addr, "HTTP listening");
    }

    let shutdown_timeout = Duration::from_secs(config.server.timeouts.shutdown);

    // Eviction interval: half of inactive_secs, clamped to [1, 60].
    let inactive = config.server.file_cache.inactive_secs;
    let eviction_secs = (inactive / 2).max(1).min(60);
    let file_cache_eviction_interval = Duration::from_secs(eviction_secs);

    // The optional separate metrics listener (`[server.metrics] listen`).
    // Bound here with the others so a bad address or TLS file fails startup.
    let metrics_listener = metrics_listener::MetricsListener::bind(&config.server.metrics).await?;

    Ok(Listeners {
        main,
        tls_listener,
        tls_mode,
        redirect_http,
        conn,
        shutdown_timeout,
        router,
        limiter,
        file_cache,
        file_cache_eviction_interval,
        worker_pool,
        http3_endpoint,
        metrics_listener,
    })
}

/// Pause after an `accept()` failure that is likely to repeat immediately.
///
/// Long enough that a wedged listener cannot spin a core, short enough that a
/// transient descriptor shortage clears without a visible stall.
const ACCEPT_BACKOFF_MS: u64 = 50;

/// Decide what to do about a failed `accept()`.
///
/// An accept error is never fatal to the server. Descriptor exhaustion
/// (`EMFILE`/`ENFILE`) and an aborted handshake (`ECONNABORTED`) are
/// transient, per-connection conditions; propagating either out of
/// [`accept_loop`] used to terminate the loop and shut the whole process
/// down over one bad connection.
///
/// Returns `Some(backoff)` when the caller should pause before accepting
/// again. Errors that clearly concern a single connection retry immediately;
/// everything else — including descriptor exhaustion, which has no stable
/// [`std::io::ErrorKind`] and would otherwise busy-loop — backs off first.
fn handle_accept_error(err: &std::io::Error, listener: &str) -> Option<Duration> {
    match err.kind() {
        std::io::ErrorKind::ConnectionAborted
        | std::io::ErrorKind::ConnectionReset
        | std::io::ErrorKind::Interrupted => {
            tracing::debug!(
                error = %err,
                "{listener} accept failed for one connection; continuing"
            );
            None
        }
        _ => {
            tracing::warn!(
                error = %err,
                backoff_ms = ACCEPT_BACKOFF_MS,
                "{listener} accept failed; backing off and continuing"
            );
            Some(Duration::from_millis(ACCEPT_BACKOFF_MS))
        }
    }
}

/// Run the accept loop, dispatching connections to the appropriate handler.
async fn accept_loop(listeners: Listeners) -> anyhow::Result<()> {
    let Listeners {
        main,
        tls_listener,
        tls_mode,
        redirect_http,
        conn,
        shutdown_timeout,
        router,
        limiter,
        file_cache,
        file_cache_eviction_interval,
        worker_pool,
        http3_endpoint,
        metrics_listener,
    } = listeners;

    // Separate metrics listener: its own task, aborted at shutdown (a
    // half-finished scrape has nothing worth draining).
    let metrics_task = metrics_listener.map(|l| l.spawn(Arc::clone(&router)));

    // Track in-flight connections for graceful shutdown.
    let in_flight = Arc::new(AtomicUsize::new(0));

    // HTTP/3 accepts on its own task: QUIC connections arrive on a UDP socket
    // that has nothing to do with the TCP `accept()` calls below. It shares
    // `in_flight` so the drain loop at the end of this function waits for
    // in-progress HTTP/3 requests exactly as it does for TCP connections.
    let http3_shutdown = tokio::sync::watch::channel(false);
    let http3_task = http3_endpoint.map(|endpoint| {
        let router = Arc::clone(&router);
        let in_flight = Arc::clone(&in_flight);
        let mut rx = http3_shutdown.0.subscribe();
        tokio::spawn(async move {
            http3::accept_loop(endpoint, router, in_flight, async move {
                // `changed()` only errors if every sender is gone, which also
                // means shutdown; either way, stop accepting.
                let _ = rx.changed().await;
            })
            .await;
        })
    });

    // Spawn background cleanup task for rate limiter state.
    if let Some(ref l) = limiter {
        let l = Arc::clone(l);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(30));
            loop {
                interval.tick().await;
                l.cleanup_stale();
            }
        });
    }

    // Spawn background eviction task for file cache.
    if let Some(ref fc) = file_cache {
        let fc = Arc::clone(fc);
        let eviction_interval = file_cache_eviction_interval;
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(eviction_interval);
            loop {
                interval.tick().await;
                fc.evict_inactive();
            }
        });
    }

    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);

    loop {
        tokio::select! {
            result = main.accept() => {
                let (stream, remote_addr) = match result {
                    Ok(conn) => conn,
                    Err(e) => {
                        if let Some(backoff) = handle_accept_error(&e, "HTTP") {
                            tokio::time::sleep(backoff).await;
                        }
                        continue;
                    }
                };
                // HTTP responses (JSON APIs, small pages, 304s) are frequently
                // sub-MSS; without nodelay, Nagle holds the response tail until
                // the client ACKs, which delayed-ACK defers ~40ms — surfacing as
                // p50 latency under keep-alive/concurrency. hyper's server does
                // not set this; the KV RESP listener already does for the same
                // reason (ephpm-kv server.rs).
                let _ = stream.set_nodelay(true);
                let guard = match acquire_connection(&limiter, &stream, remote_addr).await {
                    ConnAdmission::Admit(guard) => guard,
                    // Over the connection cap: the 503 was written; dropping
                    // the stream closes it instead of serving it anyway.
                    ConnAdmission::Shed => continue,
                };
                dispatch_main_connection(
                    stream, remote_addr, &tls_mode, tls_listener.is_some(),
                    redirect_http, conn.clone(), &router, guard, &in_flight,
                );
            }

            result = async {
                tls_listener.as_ref().expect("guarded by is_some").accept().await
            }, if tls_listener.is_some() => {
                let (stream, remote_addr) = match result {
                    Ok(conn) => conn,
                    Err(e) => {
                        if let Some(backoff) = handle_accept_error(&e, "HTTPS") {
                            tokio::time::sleep(backoff).await;
                        }
                        continue;
                    }
                };
                // Same rationale as the plain-HTTP accept above; set on the raw
                // TCP stream before the TLS handshake wraps it.
                let _ = stream.set_nodelay(true);
                let guard = match acquire_connection(&limiter, &stream, remote_addr).await {
                    ConnAdmission::Admit(guard) => guard,
                    ConnAdmission::Shed => continue,
                };
                dispatch_tls_connection(stream, remote_addr, &tls_mode, conn.clone(), &router, guard, &in_flight);
            }

            () = &mut shutdown => {
                tracing::info!("shutdown signal received, stopping server");
                break;
            }
        }
    }

    // ONE deadline for the whole drain. Every wait below (connections, then
    // each pool's threads) used to get a fresh `shutdown_timeout` of its own,
    // so a node with lingering work took a multiple of the configured grace —
    // longer than any supervisor that sends SIGKILL after that grace waits.
    let shutdown_started = tokio::time::Instant::now();
    let deadline = shutdown_started + shutdown_timeout;

    // Tell every open HTTP connection to finish its current request and close
    // (see `ConnSettings::shutdown`): keep-alive clients otherwise hold their
    // connections — and the drain below — open for the full grace period.
    conn.shutdown.cancel();

    // Stop accepting new QUIC connections. In-flight HTTP/3 requests keep
    // running and are covered by the `in_flight` drain below.
    let _ = http3_shutdown.0.send(true);
    if let Some(task) = metrics_task {
        task.abort();
    }

    // Worker mode: stop accepting new dispatch so in-flight worker iterations
    // finish and workers exit their loops cleanly (design §4.5).
    if let Some(pool) = &worker_pool {
        pool.drain();
    }
    // The worker-mode debug lane: refuse queued/new debug requests (503).
    let debug_lane = router.debug_lane();
    if let Some(lane) = &debug_lane {
        lane.drain();
    }

    // Per-request execution pool: same contract — close the dispatch queue so
    // pool threads finish any in-flight request and exit. Mutually exclusive
    // with `worker_pool` (the pool exists in per-request mode only).
    let fpm_pool = router.fpm_pool();
    if let Some(pool) = &fpm_pool {
        pool.drain();
    }

    // Graceful shutdown: wait for in-flight connections to drain.
    let active = in_flight.load(Ordering::Relaxed);
    if active > 0 {
        tracing::info!(
            active_connections = active,
            timeout_secs = shutdown_timeout.as_secs(),
            "waiting for in-flight connections to drain"
        );

        loop {
            let remaining = in_flight.load(Ordering::Relaxed);
            if remaining == 0 {
                tracing::info!("all connections drained");
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                tracing::warn!(
                    remaining_connections = remaining,
                    "shutdown timeout reached, force-closing remaining connections"
                );
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    // Worker mode: wait (bounded) for the worker OS threads themselves to
    // finish retiring. They are detached, so nothing else joins them — and
    // `live` only reaches 0 after every worker has run
    // `PhpRuntime::worker_thread_shutdown()` (php_request_shutdown +
    // ts_free_thread on its own thread). php_embed_shutdown() must not run
    // while any of those TSRM entries are still live (issue #266), so give
    // the drain a real window before the caller proceeds to PHP teardown.
    if let Some(pool) = &worker_pool {
        loop {
            let live = pool.live_count();
            if live == 0 {
                tracing::info!("all worker threads retired");
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                tracing::warn!(
                    live_workers = live,
                    "shutdown timeout reached with worker threads still live — \
                     PHP teardown may be unsafe if a worker is wedged mid-request"
                );
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    // Debug lane: same #266 wait for its one-request threads. A session still
    // paused in an IDE keeps its thread (and TSRM context) alive past the
    // deadline; `PhpRuntime::shutdown()` then skips module teardown, which is
    // the safe outcome.
    if let Some(lane) = &debug_lane {
        loop {
            let live = lane.live_count();
            if live == 0 {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                tracing::warn!(
                    live_debug_workers = live,
                    "shutdown timeout reached with debug-lane threads still live (an Xdebug \
                     session paused in an IDE?) — PHP module teardown will be skipped"
                );
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    // FPM pool engine: same #266 wait — `live` reaches 0 only after every pool
    // thread has released its TSRM slot (worker_thread_shutdown), so
    // php_embed_shutdown() is safe once it does.
    if let Some(pool) = &fpm_pool {
        loop {
            let live = pool.live_count();
            if live == 0 {
                tracing::info!("all fpm pool threads retired");
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                tracing::warn!(
                    live_threads = live,
                    "shutdown timeout reached with fpm pool threads still live — \
                     PHP teardown may be unsafe if a thread is wedged mid-request"
                );
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    // The QUIC endpoint sends CONNECTION_CLOSE to its peers as the accept loop
    // exits; give that task a bounded moment to finish so clients see a clean
    // close instead of a timeout.
    if let Some(task) = http3_task {
        let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
    }

    tracing::info!(
        elapsed_ms = u64::try_from(shutdown_started.elapsed().as_millis()).unwrap_or(u64::MAX),
        "server drain finished"
    );
    Ok(())
}

/// Log, at startup, exactly what the `[server] preview` preset did — which
/// `[server.limits]` fields it supplied and which the operator set — plus the
/// marker header. Never silent (the no-silent-knob rule, same pattern as the
/// multi-tenant hardening preset log).
fn log_preview_preset(config: &ephpm_config::Config, limits: &ephpm_config::ResolvedLimits) {
    let server = &config.server;
    if !server.preview {
        return;
    }
    let mut applied = server.preview_preset_applied();
    // The preset reaches outside `[server.limits]` for exactly one knob: the
    // request-granularity shed policy (issue #301). Reported in the same list so
    // "what did preview change?" has one answer. `log_php_execution_config` then
    // says what the resulting policy actually does.
    if config.overload_from_preview_preset() {
        applied.push(("php.overload", "shed".to_string()));
    }
    let preset_supplied =
        applied.iter().map(|(key, value)| format!("{key}={value}")).collect::<Vec<_>>().join(", ");
    tracing::info!(
        max_connections = limits.max_connections,
        per_ip_max_connections = limits.per_ip_max_connections,
        per_ip_rate = limits.per_ip_rate,
        per_ip_burst = limits.per_ip_burst,
        per_site_rate = limits.per_site_rate,
        per_site_burst = limits.per_site_burst,
        "preview mode ON: every response carries X-Ephpm-Preview: 1; \
         preset supplied [{}]; every other [server.limits] value above was \
         set explicitly by the operator (explicit values always win, \
         including explicit 0 = that limit off)",
        if preset_supplied.is_empty() {
            "nothing — all limits operator-set"
        } else {
            &preset_supplied
        },
    );
}

/// Log where the effective `[php] concurrency` came from, at INFO — the sizing
/// decision an operator and a bench gate assert on.
///
/// The `#461` arm: when a cgroup quota derives a value below the safe floor,
/// the clamp raises it and this says so — an operator on a `--cpus 1` box
/// should understand why they got 2 threads rather than 1 (a 1-thread pool
/// deadlocks PHP loopback subrequests).
pub(crate) fn log_concurrency_source(concurrency: usize, source: ephpm_config::ConcurrencySource) {
    match source {
        ephpm_config::ConcurrencySource::Explicit => {
            tracing::info!(concurrency, source = "explicit", "concurrency from [php] concurrency");
        }
        ephpm_config::ConcurrencySource::CgroupQuota { quota_cpus, unclamped } => {
            tracing::info!(
                concurrency,
                source = "cgroup_quota",
                quota_cpus,
                "concurrency derived from cgroup CPU quota (ceil(quota), clamped [2, 32])"
            );
            if unclamped < concurrency {
                tracing::info!(
                    quota_cpus,
                    derived = unclamped,
                    clamped_to = concurrency,
                    "cgroup CPU quota derived fewer execution threads than the safe floor; \
                     raised to the floor — a 1-thread pool deadlocks a PHP loopback \
                     subrequest (#461). Set [php] concurrency = 1 explicitly to override."
                );
            }
        }
        ephpm_config::ConcurrencySource::HostParallelism { cpus } => {
            tracing::info!(
                concurrency,
                source = "host_parallelism",
                detected_cpus = cpus,
                "concurrency derived from host parallelism (clamped [2, 32])"
            );
        }
    }
}

/// Log, in one line, the full effective PHP execution configuration — mode,
/// concurrency (+source), queue depth, admission and overload policy. The one
/// line an operator and a bench gate can assert on.
///
/// Worker mode gets an extra WARN when `overload = "shed"` is set: the worker
/// pool bounds concurrency with its own queue and answers 504 on a starved
/// queue, so the shed policy does not apply there (never a silent no-op).
fn log_php_execution_config(config: &ephpm_config::Config) {
    use ephpm_config::OverloadPolicy;

    let policy = config.effective_overload();
    let (concurrency, source) = config.php.effective_concurrency_with_source();
    tracing::info!(
        mode = config.php.mode.as_str(),
        concurrency,
        concurrency_source = source.label(),
        queue_depth = config.php.effective_queue_depth(),
        admission = config.php.admission.as_str(),
        overload = match policy {
            OverloadPolicy::Wait => "wait",
            OverloadPolicy::Shed => "shed",
        },
        shed_after_ms = config.php.shed_after_ms,
        "php execution configured"
    );

    if policy == OverloadPolicy::Shed {
        let overload_source = if config.overload_from_preview_preset() {
            "[server] preview preset"
        } else {
            "[php] overload"
        };
        if config.php.is_worker_mode() {
            tracing::warn!(
                source = overload_source,
                "[php] overload = \"shed\" is ignored in worker mode — the persistent \
                 worker pool bounds concurrency with its own queue ([php] queue_depth) and \
                 answers 504 on a starved queue"
            );
        } else {
            tracing::info!(
                source = overload_source,
                shed_after_ms = config.php.shed_after_ms,
                queue_depth = config.php.effective_queue_depth(),
                pool_threads = concurrency,
                "load shedding ON: a PHP request that cannot get a pool slot within \
                 shed_after_ms of a full dispatch queue is answered 503 + Retry-After \
                 instead of queueing"
            );
        }
    }
}

/// Outcome of the accept-time connection-limit check.
enum ConnAdmission {
    /// Serve the connection. The guard is `Some` when a limiter is active
    /// (it holds the connection slot until drop) and `None` when no limiter
    /// is configured.
    Admit(Option<rate_limit::ConnectionGuard>),
    /// Over the global or per-IP connection cap: a raw 503 was already
    /// written; the caller must drop the stream, not serve it.
    Shed,
}

/// Try to acquire a connection slot. On rejection, send a raw 503 and return
/// [`ConnAdmission::Shed`] so the accept loop drops the connection — the shed
/// must actually shed. (It previously returned the same `None` for "no
/// limiter" and "rejected", so rejected connections were served anyway after
/// the 503 bytes, and the cap protected nothing.)
async fn acquire_connection(
    limiter: &Option<Arc<rate_limit::Limiter>>,
    stream: &TcpStream,
    remote_addr: SocketAddr,
) -> ConnAdmission {
    let Some(l) = limiter else {
        return ConnAdmission::Admit(None);
    };
    match l.try_acquire_connection(remote_addr.ip()) {
        Some(guard) => ConnAdmission::Admit(Some(guard)),
        None => {
            tracing::debug!(%remote_addr, "connection rejected (limit reached)");
            // Best-effort raw HTTP response — the TLS handshake hasn't happened yet
            // for TLS connections, so this only works for plain HTTP.
            //
            // The stream was just accepted and has never been polled, so
            // tokio's cached readiness is empty and a bare `try_write` often
            // returns `WouldBlock` — silently skipping the 503 (the #299 E2E
            // pin flaked on exactly this: bare close, no bytes). Await
            // writability first; on a freshly accepted socket the send
            // buffer is empty, so this resolves on the next reactor tick.
            // The timeout is a belt-and-braces bound so a shed connection
            // can never stall the accept loop.
            let write_503 = async {
                loop {
                    if stream.writable().await.is_err() {
                        break;
                    }
                    match stream.try_write(
                        b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    ) {
                        // Spurious readiness — re-arm and retry (bounded by
                        // the timeout below).
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                        _ => break,
                    }
                }
            };
            let _ = tokio::time::timeout(Duration::from_millis(100), write_503).await;
            ConnAdmission::Shed
        }
    }
}

/// RAII guard that decrements the in-flight connection counter on drop.
struct InFlightGuard(Arc<AtomicUsize>);

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Dispatch a connection from the main listener.
///
/// # The main listener is plain HTTP whenever a separate TLS listener exists
///
/// `[server.tls] listen` means, per its documented contract, *"`server.listen`
/// serves HTTP and this address serves HTTPS"*. So the moment a separate TLS
/// listener is bound, this listener speaks plain HTTP — whatever [`TlsMode`]
/// the server is in. `redirect_http` then chooses only what that plain-HTTP
/// listener *says*: a 301 to HTTPS, or the site itself.
///
/// This used to be gated on `has_tls_listener && redirect_http`, and
/// `redirect_http` defaults to `false`. A config with both `[server] listen`
/// and `[server.tls] listen` but no redirect therefore fell through to the
/// `tls_mode` match below and TLS-wrapped the *plain* listener: a plaintext
/// `GET` got a TLS alert record (`15 03 03 ...`) instead of a response, so
/// every plain-HTTP client — browsers, load-balancer health checks — failed to
/// connect. Serving HTTPS on both listeners is never a valid reading of the
/// contract, so there is no `tls_mode` arm here at all.
fn dispatch_main_connection(
    stream: TcpStream,
    remote_addr: SocketAddr,
    tls_mode: &TlsMode,
    has_tls_listener: bool,
    redirect_http: bool,
    conn: ConnSettings,
    router: &Arc<Router>,
    guard: Option<rate_limit::ConnectionGuard>,
    in_flight: &Arc<AtomicUsize>,
) {
    in_flight.fetch_add(1, Ordering::Relaxed);
    let flight_guard = InFlightGuard(Arc::clone(in_flight));

    if has_tls_listener {
        let router = Arc::clone(router);
        tokio::spawn(async move {
            let _guard = guard; // held until connection closes
            let _flight = flight_guard;
            if redirect_http {
                serve_http_redirect(stream, remote_addr, conn).await;
            } else {
                serve_connection(stream, router, remote_addr, false, conn).await;
            }
        });
        return;
    }

    match tls_mode {
        TlsMode::Manual(acceptor) => {
            let acceptor = acceptor.clone();
            let router = Arc::clone(router);
            tokio::spawn(async move {
                let _guard = guard; // held until connection closes
                let _flight = flight_guard;
                serve_manual_tls(stream, acceptor, router, remote_addr, conn).await;
            });
        }
        TlsMode::Acme { challenge_config, default_config } => {
            let challenge = Arc::clone(challenge_config);
            let default = Arc::clone(default_config);
            let router = Arc::clone(router);
            tokio::spawn(async move {
                let _guard = guard;
                let _flight = flight_guard;
                serve_acme_tls(stream, challenge, default, router, remote_addr, conn).await;
            });
        }
        TlsMode::None => {
            let router = Arc::clone(router);
            tokio::spawn(async move {
                let _guard = guard;
                let _flight = flight_guard;
                serve_connection(stream, router, remote_addr, false, conn).await;
            });
        }
    }
}

/// Dispatch a connection from the separate TLS listener.
fn dispatch_tls_connection(
    stream: TcpStream,
    remote_addr: SocketAddr,
    tls_mode: &TlsMode,
    conn: ConnSettings,
    router: &Arc<Router>,
    guard: Option<rate_limit::ConnectionGuard>,
    in_flight: &Arc<AtomicUsize>,
) {
    in_flight.fetch_add(1, Ordering::Relaxed);
    let flight_guard = InFlightGuard(Arc::clone(in_flight));

    match tls_mode {
        TlsMode::Manual(acceptor) => {
            let acceptor = acceptor.clone();
            let router = Arc::clone(router);
            tokio::spawn(async move {
                let _guard = guard;
                let _flight = flight_guard;
                serve_manual_tls(stream, acceptor, router, remote_addr, conn).await;
            });
        }
        TlsMode::Acme { challenge_config, default_config } => {
            let challenge = Arc::clone(challenge_config);
            let default = Arc::clone(default_config);
            let router = Arc::clone(router);
            tokio::spawn(async move {
                let _guard = guard;
                let _flight = flight_guard;
                serve_acme_tls(stream, challenge, default, router, remote_addr, conn).await;
            });
        }
        TlsMode::None => {
            unreachable!("tls_listener only exists when TLS is configured");
        }
    }
}

/// Perform a manual TLS handshake and then serve the connection.
async fn serve_manual_tls(
    stream: TcpStream,
    acceptor: TlsAcceptor,
    router: Arc<Router>,
    remote_addr: SocketAddr,
    settings: ConnSettings,
) {
    let tls_stream =
        match tokio::time::timeout(settings.header_read_timeout, acceptor.accept(stream)).await {
            Ok(Ok(s)) => s,
            Ok(Err(err)) => {
                tracing::debug!(%remote_addr, %err, "TLS handshake failed");
                return;
            }
            Err(_) => {
                tracing::debug!(%remote_addr, "TLS handshake timed out");
                return;
            }
        };

    serve_connection(tls_stream, router, remote_addr, true, settings).await;
}

/// Handle an ACME-aware TLS connection using `LazyConfigAcceptor`.
///
/// Inspects the TLS `ClientHello` to distinguish ACME challenge connections
/// (TLS-ALPN-01) from normal HTTPS traffic. Challenge connections are handled
/// inline and closed; normal connections are passed through to hyper.
async fn serve_acme_tls(
    stream: TcpStream,
    challenge_config: Arc<ServerConfig>,
    default_config: Arc<ServerConfig>,
    router: Arc<Router>,
    remote_addr: SocketAddr,
    settings: ConnSettings,
) {
    let handshake = match tokio::time::timeout(
        settings.header_read_timeout,
        LazyConfigAcceptor::new(rustls::server::Acceptor::default(), stream),
    )
    .await
    {
        Ok(Ok(h)) => h,
        Ok(Err(err)) => {
            tracing::debug!(%remote_addr, %err, "TLS ClientHello failed");
            return;
        }
        Err(_) => {
            tracing::debug!(%remote_addr, "TLS ClientHello timed out");
            return;
        }
    };

    if is_tls_alpn_challenge(&handshake.client_hello()) {
        tracing::debug!(%remote_addr, "handling ACME TLS-ALPN-01 challenge");
        match handshake.into_stream(challenge_config).await {
            Ok(mut tls) => {
                let _ = tls.shutdown().await;
            }
            Err(err) => {
                tracing::debug!(%remote_addr, %err, "ACME challenge handshake failed");
            }
        }
        return;
    }

    match handshake.into_stream(default_config).await {
        Ok(tls_stream) => {
            serve_connection(tls_stream, router, remote_addr, true, settings).await;
        }
        Err(err) => {
            tracing::debug!(%remote_addr, %err, "TLS handshake failed");
        }
    }
}

// hyper's `max_buf_size` panics if given a value below its internal
// `MINIMUM_MAX_BUFFER_SIZE` (8192 in hyper 1.x). Our `max_header_size` config is
// allowed to be smaller — oversized headers above the configured limit are still
// rejected by hyper's buffer ceiling, which is at most this floor.
const HYPER_MIN_BUF_SIZE: usize = 8192;

fn hyper_max_buf_size(configured: usize) -> usize {
    configured.max(HYPER_MIN_BUF_SIZE)
}

/// Serve an HTTP connection over any transport (`TcpStream` or `TlsStream`).
///
/// Uses [`auto::Builder`], which serves HTTP/2 when the connection opens with
/// the HTTP/2 preface and HTTP/1.1 otherwise. Over TLS that follows the ALPN
/// protocol; on a plain listener it means h2c with prior knowledge is accepted
/// too (browsers never use it, but `curl --http2-prior-knowledge` does).
///
/// Every request first passes [`framing::reject`] (request smuggling), and an
/// HTTP/1.x request framed by `Transfer-Encoding` gets `Connection: close` on
/// its response — see [`framing::must_close_after`].
///
/// When `settings.idle_timeout` is non-zero, the stream is wrapped in an
/// activity-tracking adapter and the connection future is raced against an
/// idle watchdog: after a full quiet window with no bytes read or written,
/// hyper's graceful shutdown is triggered so in-flight requests finish and
/// idle keep-alive connections close immediately.
async fn serve_connection<I>(
    stream: I,
    router: Arc<Router>,
    remote_addr: SocketAddr,
    is_tls: bool,
    settings: ConnSettings,
) where
    I: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let service = hyper::service::service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
        let router = Arc::clone(&router);
        async move {
            // Ambiguous framing is refused before routing, middleware, the
            // reverse proxy or PHP can see the request (request smuggling —
            // see `framing`).
            if let Some(rejected) = framing::reject(&req, remote_addr) {
                return Ok::<_, hyper::Error>(rejected);
            }
            let close_after = framing::must_close_after(&req);
            let mut response = router.handle(req, remote_addr, is_tls).await?;
            if close_after {
                framing::mark_connection_close(&mut response);
            }
            Ok(response)
        }
    });

    let tracker = idle::ActivityTracker::new();
    let io = TokioIo::new(idle::IdleIo::new(stream, tracker.clone()));

    let mut builder = auto::Builder::new(TokioExecutor::new());
    builder
        .http1()
        .keep_alive(true)
        .header_read_timeout(settings.header_read_timeout)
        .max_buf_size(hyper_max_buf_size(settings.max_header_size))
        .timer(hyper_util::rt::TokioTimer::new());

    let conn = builder.serve_connection_with_upgrades(io, service);
    let mut conn = std::pin::pin!(conn);

    // The idle watchdog, or a future that never fires when it is disabled.
    let idle_timeout = settings.idle_timeout;
    let idle = async {
        if idle_timeout.is_zero() {
            std::future::pending::<()>().await;
        } else {
            tracker.idle_expired(idle_timeout).await;
        }
    };
    let result = tokio::select! {
        result = conn.as_mut() => result,
        () = idle => {
            tracing::debug!(
                %remote_addr,
                idle_secs = idle_timeout.as_secs(),
                "closing idle connection"
            );
            conn.as_mut().graceful_shutdown();
            conn.await
        }
        // Server shutdown: finish the request in progress (if any), then
        // close rather than wait for the next keep-alive request. See
        // `ConnSettings::shutdown`.
        () = settings.shutdown.cancelled() => {
            conn.as_mut().graceful_shutdown();
            conn.await
        }
    };

    if let Err(err) = result {
        // Downcast to hyper::Error to suppress noisy "connection closed before
        // message was completed" errors (clients disconnecting mid-request).
        let is_incomplete =
            err.downcast_ref::<hyper::Error>().is_some_and(hyper::Error::is_incomplete_message);
        if !is_incomplete {
            tracing::debug!(%remote_addr, %err, "connection error");
        }
    }
}

/// Serve a plain HTTP connection that redirects all requests to HTTPS.
async fn serve_http_redirect(stream: TcpStream, remote_addr: SocketAddr, settings: ConnSettings) {
    let io = TokioIo::new(stream);
    let service = hyper::service::service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
        // The redirect echoes `Host` into `Location`, so it needs the same
        // single-unambiguous-Host guarantee as the main listener.
        let rejected = framing::reject(&req, remote_addr);
        let host = req
            .headers()
            .get("host")
            .and_then(|h| h.to_str().ok())
            .unwrap_or("localhost")
            .to_owned();
        let path_and_query =
            req.uri().path_and_query().map_or("/", http::uri::PathAndQuery::as_str).to_owned();

        async move {
            if let Some(rejected) = rejected {
                return Ok(rejected);
            }
            let location = format!("https://{host}{path_and_query}");
            Ok::<_, hyper::Error>(
                Response::builder()
                    .status(StatusCode::MOVED_PERMANENTLY)
                    .header("location", location)
                    .body(body::buffered(Full::new(Bytes::from("Redirecting to HTTPS\n"))))
                    .expect("valid redirect response"),
            )
        }
    });

    if let Err(err) = http1::Builder::new()
        .keep_alive(false)
        .header_read_timeout(settings.header_read_timeout)
        .max_buf_size(hyper_max_buf_size(settings.max_header_size))
        .timer(hyper_util::rt::TokioTimer::new())
        .serve_connection(io, service)
        .await
        && !err.is_incomplete_message()
    {
        tracing::debug!(%remote_addr, %err, "redirect connection error");
    }
}

/// Wait for a shutdown signal (Ctrl+C or SIGTERM).
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm =
            signal(SignalKind::terminate()).expect("failed to install SIGTERM handler");
        tokio::select! {
            _ = signal::ctrl_c() => {
                tracing::info!("received SIGINT (Ctrl+C), shutting down");
            }
            _ = sigterm.recv() => {
                tracing::info!("received SIGTERM, shutting down");
            }
        }
    }

    #[cfg(not(unix))]
    {
        signal::ctrl_c().await.expect("failed to install ctrl+c handler");
        tracing::info!("received Ctrl+C, shutting down");
    }
}

/// What [`start_kv_service`] hands back: the process-wide default store, the
/// per-vhost store when `sites_dir` is configured, and the RESP listener's
/// join handle.
///
/// Named rather than written inline so the signature stays under
/// `clippy::type_complexity`.
type KvService = (
    Arc<ephpm_kv::store::Store>,
    Option<ephpm_kv::multi_tenant::MultiTenantStore>,
    Option<tokio::task::JoinHandle<()>>,
);

/// Start the KV store with optional RESP server.
///
/// Returns the process-wide default [`Store`](ephpm_kv::store::Store), the
/// per-vhost [`MultiTenantStore`](ephpm_kv::multi_tenant::MultiTenantStore)
/// when `sites_dir` is configured, and the RESP listener's join handle.
///
/// The multi-tenant store is built **here and only here**. Its `sites` map is
/// what makes two vhost keyspaces distinct, so every consumer — the PHP path
/// (`Router` → `kv_bridge::set_site_store`) and the RESP listener alike — has
/// to be handed this same instance. Constructing a second one gives each
/// consumer its own lazily-populated map, and `ephpm_kv_set()` from PHP then
/// lands in a different `Store` than a Predis `SET` on the same vhost.
fn start_kv_service(config: &Config) -> anyhow::Result<KvService> {
    // Create the KV store
    let store_config = ephpm_kv::store::StoreConfig {
        memory_limit: parse_memory_size(&config.kv.memory_limit)?,
        eviction_policy: ephpm_kv::store::EvictionPolicy::from_str_lossy(
            &config.kv.eviction_policy,
        ),
        compression: ephpm_kv::store::CompressionConfig {
            algo: ephpm_kv::store::CompressionAlgo::from_str_lossy(&config.kv.compression),
            level: config.kv.compression_level,
            min_size: config.kv.compression_min_size,
        },
    };
    let store = ephpm_kv::store::Store::new(store_config.clone());

    // Wire the store into PHP native functions (ephpm_kv_get, etc.)
    ephpm_php::PhpRuntime::set_kv_store(&store);

    // Per-vhost stores inherit the `[kv]` block (memory_limit, eviction_policy,
    // compression) rather than `StoreConfig::default()` — otherwise every vhost
    // silently ran on the hardcoded 256 MiB / allkeys-lru / no-compression
    // defaults no matter what the operator configured.
    let multi_tenant = if config.server.sites_dir.is_some() {
        Some(ephpm_kv::multi_tenant::MultiTenantStore::new(Arc::clone(&store), store_config))
    } else {
        None
    };

    // Active expiry runs whatever the RESP setting: expired keys hold memory
    // (and count against `memory_limit`) until reaped, and a PHP-only node
    // used to have no reaper at all. Covers the default store and every
    // per-site store, including ones created later. The thread exits once the
    // stores are dropped.
    ephpm_kv::expiry::spawn(&store, multi_tenant.as_ref())
        .context("failed to start the KV active-expiry thread")?;

    if !config.kv.redis_compat.enabled {
        tracing::debug!("KV store initialized (RESP server disabled)");
        return Ok((store, multi_tenant, None));
    }

    // Start RESP server if enabled
    if config.kv.redis_compat.socket.is_some() {
        tracing::warn!(
            "[kv.redis_compat].socket is set but Unix-socket listening is not yet \
             implemented — the RESP listener is TCP-only (listening on {}); remove \
             the socket key or point clients at the TCP address",
            config.kv.redis_compat.listen
        );
    }
    let listen = config.kv.redis_compat.listen.clone();
    let password = config.kv.redis_compat.password.clone();
    let secret = config.kv.secret.clone();
    let server_config = ephpm_kv::server::ServerConfig {
        listen,
        password,
        secret: secret.clone(),
        max_connections: config.kv.redis_compat.max_connections,
        max_input_buffer: config.kv.redis_compat.max_input_buffer,
        idle_timeout_secs: config.kv.redis_compat.idle_timeout_secs,
    };

    // Fail closed: in multi-tenant mode a RESP listener with no master secret
    // cannot derive per-site AUTH, so every tenant (and anything else that can
    // reach the listener) would talk to the single shared default store
    // unauthenticated — cross-tenant KV read/write. `Config::validate` already
    // rejects this before `serve()`, but guard here too so any embedding or
    // test path that skips validation still refuses rather than silently
    // exposing every site's KV.
    if config.server.sites_dir.is_some() && !config.kv.secret_is_set() {
        anyhow::bail!(
            "refusing to start the KV RESP listener: [kv.redis_compat] enabled \
             with [server] sites_dir (multi-tenant vhosting) but no [kv] secret \
             — the listener would serve one shared KV store to every tenant \
             with no authentication. Set [kv] secret to enable per-site RESP \
             AUTH scoping, or disable the listener with [kv.redis_compat] \
             enabled = false."
        );
    }

    // Fail closed, single-site counterpart (also enforced by
    // `Config::validate`): a secret with no per-site stores and no password
    // leaves the listener demanding AUTH it has no credential to check.
    if let Some(reason) =
        config.kv.single_site_resp_secret_without_password(config.server.sites_dir.is_some())
    {
        anyhow::bail!("refusing to start the KV RESP listener: {reason}");
    }

    // Hand the RESP listener the *same* multi-tenant handle the router gets,
    // so `AUTH <hostname> <derived>` resolves to the identical `Arc<Store>`
    // that PHP's `ephpm_kv_*` functions write through for that vhost. In
    // single-site mode there is no per-vhost store, so this is `None` and the
    // listener serves the (correct) shared store; the multi-tenant + no-secret
    // case never reaches here (rejected just above).
    let resp_multi_tenant = if config.kv.secret_is_set() { multi_tenant.clone() } else { None };

    // Make the operator/process-global RESP path visible at startup (#384). In
    // multi-tenant mode a one-argument `AUTH <password>` reaches the
    // process-global store (the keyspace native middleware reads), gated on the
    // operator password. Log whether that path is open so an operator can see at
    // a glance whether they can seed operator-scoped middleware state over RESP.
    if resp_multi_tenant.is_some() {
        let operator_password_set =
            config.kv.redis_compat.password.as_deref().is_some_and(|p| !p.is_empty());
        if operator_password_set {
            tracing::info!(
                "KV RESP operator path enabled: a one-argument AUTH with [kv.redis_compat] \
                 password reaches the process-global KV store (per-site AUTH <host> <derived> \
                 stays tenant-scoped). Knowing the operator password is an operator-level \
                 capability — treat it like [kv] secret."
            );
        } else {
            tracing::debug!(
                "KV RESP has no operator path: [kv.redis_compat] password is unset, so the \
                 process-global KV store is not reachable over RESP (set it to enable \
                 operator-scoped seeding)."
            );
        }
    }

    let store_for_resp = Arc::clone(&store);
    let handle = tokio::spawn(async move {
        match ephpm_kv::server::run(store_for_resp, server_config, resp_multi_tenant).await {
            Ok(()) => tracing::info!("KV RESP server stopped"),
            Err(e) => tracing::error!("KV RESP server error: {e:#}"),
        }
    });

    Ok((store, multi_tenant, Some(handle)))
}

/// Log how a data-bearing internal endpoint (`/metrics`, `/_ephpm/requests`)
/// is protected, and say so loudly when it is either refused or exposed. See
/// [`internal_access`] for the policy itself.
///
/// * **Multi-site with no credential** (no token, no mTLS metrics listener;
///   `ephpm dev` excepted): logged at ERROR — the endpoint answers `403`
///   naming the setting. The server still starts: refusing startup would take
///   every tenant's site offline over an observability setting on upgrade,
///   while the 403 already keeps the data in.
/// * **Open to public addresses with no credential**: WARN. The IP ACL is
///   open by default (so an upgrade changes nothing), which is exactly the case
///   worth a line in the log. A separate listener bound to loopback is not
///   network-exposed and does not warn.
fn warn_internal_access_exposure(
    config: &Config,
    section: &'static str,
    endpoint: &str,
    allow: &[String],
    deny: &[String],
    token: Option<&str>,
    dev_mode: bool,
) {
    let multi_site = config.server.sites_dir.is_some() && !dev_mode;
    let policy = internal_access::InternalAccess::new(section, allow, deny, token, multi_site);
    let m = &config.server.metrics;
    let separate = m.listen.as_deref().and_then(|l| l.parse::<SocketAddr>().ok());
    let mtls = separate.is_some() && m.client_ca.is_some();
    let listener = separate.map_or_else(|| "main listener".to_owned(), |a| a.to_string());
    tracing::info!(
        endpoint,
        %listener,
        acl = policy.has_acl(),
        token = policy.has_token(),
        mtls,
        credential_required = policy.requires_credential(),
        "{section} access policy"
    );
    // The token is a credential only while tenants cannot read it. Tenant PHP
    // shares this process's environment (`getenv()`), so on a multi-site node
    // an env-sourced token is readable by every tenant.
    let env_key = format!(
        "EPHPM_SERVER__{}__TOKEN",
        section.trim_start_matches("[server.").trim_end_matches(']').to_ascii_uppercase()
    );
    // figment matches the `EPHPM_` env names case-insensitively, so do the same.
    let token_from_env = std::env::vars_os()
        .any(|(k, _)| k.to_str().is_some_and(|k| k.eq_ignore_ascii_case(&env_key)));
    if multi_site && policy.has_token() && token_from_env {
        tracing::warn!(
            endpoint,
            "{section} token comes from {env_key}: tenant PHP shares the process environment \
             (getenv()), so every tenant can read it. Set it in the config file instead."
        );
    }
    if policy.has_token() || mtls {
        return;
    }
    if policy.requires_credential() {
        tracing::error!(
            endpoint,
            "{section}: {endpoint} is REFUSED (403) on this multi-site node until a credential \
             is configured — every tenant's PHP can reach loopback, internal ports and unix \
             sockets, so an IP ACL or a separate address cannot keep tenants out. Set {section} \
             token, or serve it on an mTLS [server.metrics] listen with client_ca."
        );
        return;
    }
    // Not network-exposed: a separate listener on loopback, or (with no
    // separate listener) every main listener — plain, TLS, HTTP/3 — bound to
    // loopback, as under `ephpm dev`.
    let is_loopback = |s: &str| s.parse::<SocketAddr>().is_ok_and(|a| a.ip().is_loopback());
    let loopback_only = match separate {
        Some(a) => a.ip().is_loopback(),
        None => {
            is_loopback(&config.server.listen)
                && config
                    .server
                    .tls
                    .as_ref()
                    .and_then(|t| t.listen.as_deref())
                    .is_none_or(is_loopback)
                && config.server.http3.listen.as_deref().is_none_or(is_loopback)
        }
    };
    if policy.admits_public() && !loopback_only {
        tracing::warn!(
            endpoint,
            "{section}: {endpoint} is readable from public addresses with no token — anyone who \
             can reach {listener} can read it. Set {section} token, restrict allow/deny, or move \
             it to [server.metrics] listen on a private address."
        );
    }
}

/// Warn about every database listener bound to a non-loopback address.
///
/// None of the SQL frontends authenticate anyone. The `[db.mysql]` proxy
/// reads the client handshake and discards it without validating
/// credentials; the `[db.postgres]` proxy answers any startup message
/// with `AuthenticationOk`; litewire's `MySQL`/Hrana/`PostgreSQL`/TDS
/// frontends in front of embedded `SQLite` do no authentication either.
/// That is by design — the whole model assumes the listener is reachable
/// only by PHP running in this same process. A routable bind address
/// therefore publishes unauthenticated read/write access to the database
/// to anyone who can reach the port.
///
/// This warns rather than refusing to start. Unlike `[cluster] secret`
/// there is no credential an operator could configure to make the
/// listener safe, and binding `0.0.0.0` inside a container that is
/// firewalled by a network policy is a legitimate deployment.
fn warn_on_exposed_db_listeners(config: &Config, shared_wire: &wire_auth::SharedWireAuth) {
    // The shared listeners ([db.mysql] proxy, single-node / whole-database
    // clustered [db.sqlite] mysql_listen) authenticate when `shared_wire` is
    // required. The optional Hrana/PostgreSQL/TDS SQLite frontends, and the
    // [db.postgres] proxy, are not covered by the shared credential.
    let mysql_authed = shared_wire.is_required();
    // Defaults mirror the ones applied where each proxy is started below.
    if let Some(mysql) = &config.db.mysql {
        warn_if_db_listener_exposed(
            "[db.mysql] listen",
            mysql.listen.as_deref().unwrap_or("127.0.0.1:3306"),
            mysql_authed,
        );
    }
    if let Some(pg) = &config.db.postgres {
        warn_if_db_listener_exposed(
            "[db.postgres] listen",
            pg.listen.as_deref().unwrap_or("127.0.0.1:5432"),
            false,
        );
    }
    if let Some(sqlite) = &config.db.sqlite {
        let proxy = &sqlite.proxy;
        // The MySQL frontend is authenticated in single-node / whole-database
        // clustered mode; in per-site mode it is gated per vhost by
        // `site_wire_auth` (also authenticated), so `mysql_authed` is only
        // false under the explicit opt-out. The optional frontends are never
        // authenticated (they refuse to start when auth is required).
        let sqlite_mysql_authed = mysql_authed || config.server.sites_dir.is_some();
        warn_if_db_listener_exposed(
            "[db.sqlite.proxy] mysql_listen",
            &proxy.mysql_listen,
            sqlite_mysql_authed,
        );
        let optional = [
            ("[db.sqlite.proxy] hrana_listen", proxy.hrana_listen.as_deref()),
            ("[db.sqlite.proxy] postgres_listen", proxy.postgres_listen.as_deref()),
            ("[db.sqlite.proxy] tds_listen", proxy.tds_listen.as_deref()),
        ];
        for (key, addr) in optional {
            if let Some(addr) = addr {
                warn_if_db_listener_exposed(key, addr, false);
            }
        }
    }
}

/// Emit the exposure warning for one listener, if it is in fact exposed.
///
/// `authenticated` tightens the message: an authenticated listener still
/// warrants a firewall (whoever can read the credential has full access), but
/// it is not the wide-open hole an unauthenticated one is.
fn warn_if_db_listener_exposed(key: &str, addr: &str, authenticated: bool) {
    let Some(exposure) = db_listen_exposure(addr) else {
        return;
    };
    if authenticated {
        tracing::warn!(
            "{key} = \"{addr}\" listens on {exposure}. The listener requires the shared \
             [db.wire_auth] credential, but anyone who can read it (or the config/[kv] secret it \
             derives from) gets full read/write access. Bind a loopback address unless this port \
             is firewalled from untrusted networks."
        );
    } else {
        tracing::warn!(
            "{key} = \"{addr}\" listens on {exposure}. This SQL wire frontend does NOT \
             authenticate clients — any host that can reach this port gets full read/write \
             access to the database. Bind a loopback address unless this port is firewalled \
             from untrusted networks."
        );
    }
}

/// Classify a listen address for the exposure warning.
///
/// Returns a description of how the address is exposed, or `None` when it
/// is loopback-only. Addresses that are not IP literals (`localhost:3306`,
/// `db.internal:3306`) also return `None`: classifying them would require
/// a DNS lookup at startup, and a wrong warning is worse than no warning.
fn db_listen_exposure(addr: &str) -> Option<&'static str> {
    let socket: SocketAddr = addr.trim().parse().ok()?;
    if socket.ip().is_loopback() {
        None
    } else if socket.ip().is_unspecified() {
        Some("all network interfaces")
    } else {
        Some("a non-loopback address")
    }
}

/// Start database proxies (`MySQL`, `PostgreSQL`, `TDS`, embedded `SQLite`).
///
/// # Startup ordering
///
/// The SQL proxies bind their listen sockets here and reach their upstreams
/// from background tasks, so nothing in this function blocks on a database
/// being reachable. That is load-bearing, not tidiness: the embedded-SQLite
/// branch below runs *after* the proxy branches, and a `[db.mysql]` proxy
/// pointed at `[db.sqlite]`'s own litewire listener used to exhaust its
/// entire connect budget against a listener this function had not bound yet,
/// then give up permanently (issue #226). The same inversion fixes every
/// deployment whose database is simply slower to start than ePHPm.
///
/// Errors from proxy startup — a malformed URL, a listen address that cannot
/// be bound — are now fatal rather than logged. A proxy that cannot bind its
/// port is a configuration error, and the previous behavior (log, continue,
/// leave the port dead) is precisely the failure mode this function is being
/// fixed for.
/// Every loopback service port a *tagged tenant thread* is legitimately meant
/// to reach — ePHPm's own SQL wire listeners and the KV RESP listener — so the
/// TCP egress fence's loopback floor ([`start_tenant_ebpf`]) exempts exactly
/// them. Mirrors the listeners [`start_db_proxies`] actually binds for this
/// config (plus the per-site stock-`pdo_mysql` listener passed in and the KV
/// RESP port), computed from config because the fence is loaded before the
/// proxies bind.
///
/// This is the F-SSRF-1 review fix for F-NEW-1: a `sites_dir` node with a
/// **shared** SQL listener (`[db.mysql]`, `[db.postgres]`, or single-node /
/// whole-database clustered `[db.sqlite]`) must keep its tenant DB path
/// (`pdo_mysql` to `127.0.0.1:3306`) working under `tcp_egress_policy = "auto"`.
/// The security consequence is nil: those are the tenant's intended DB path,
/// and a shared listener already warns about the isolation trade (see
/// `shared_db_wire_present`).
fn tenant_infra_ports(
    config: &Config,
    cluster_enabled: bool,
    per_site_db_wire_listen: Option<&str>,
) -> Vec<u16> {
    fn port_of(addr: &str) -> Option<u16> {
        addr.rsplit_once(':').and_then(|(_, p)| p.trim().parse().ok())
    }

    // Every loopback address `start_db_proxies` (and the per-site/KV wiring)
    // actually binds for this config.
    let mut addrs: Vec<&str> = Vec::new();
    // [db.mysql] proxy (default 127.0.0.1:3306).
    if let Some(mysql) = &config.db.mysql {
        addrs.push(mysql.listen.as_deref().unwrap_or("127.0.0.1:3306"));
    }
    // [db.postgres] proxy (default 127.0.0.1:5432).
    if let Some(pg) = &config.db.postgres {
        addrs.push(pg.listen.as_deref().unwrap_or("127.0.0.1:5432"));
    }
    // Shared [db.sqlite] proxy (single-node or whole-database clustered): the
    // mysql_listen always, plus each optional frontend that is set. Per-site
    // modes bind no shared listener (covered by `per_site_db_wire_listen`).
    if let Some(sqlite) = &config.db.sqlite
        && !is_per_site_sqlite(config, cluster_enabled)
        && !is_per_site_clustered(config, cluster_enabled)
    {
        addrs.push(&sqlite.proxy.mysql_listen);
        if let Some(a) = &sqlite.proxy.hrana_listen {
            addrs.push(a);
        }
        if let Some(a) = &sqlite.proxy.postgres_listen {
            addrs.push(a);
        }
        if let Some(a) = &sqlite.proxy.tds_listen {
            addrs.push(a);
        }
    }
    // Per-site stock pdo_mysql wire listener (per-site single / clustered).
    if let Some(a) = per_site_db_wire_listen {
        addrs.push(a);
    }
    // KV RESP listener.
    if config.kv.redis_compat.enabled {
        addrs.push(&config.kv.redis_compat.listen);
    }

    let mut ports: Vec<u16> = addrs.iter().filter_map(|a| port_of(a)).collect();
    ports.sort_unstable();
    ports.dedup();
    ports
}

async fn start_db_proxies(
    config: &Config,
    cluster: Option<&Arc<ephpm_cluster::ClusterHandle>>,
    channel_handle: Option<&ephpm_cluster::ChannelHandle>,
    query_stats: &ephpm_query_stats::QueryStats,
    db_health: &db_health::DbProxyHealth,
    // Shared "am I the writable SQLite target?" view for `/_ephpm/primary`.
    // In clustered-SQLite mode this is handed to the CDC election path, which
    // flips it on every role change; in every other mode it is left at its
    // constant `true` (a standalone node is trivially writable).
    primary_view: Arc<AtomicBool>,
    // Per-site clustered replication wiring, built in `serve()` alongside the
    // registry so the resolver is registered before any request. `Some` only
    // in per-site clustered mode; consumed by the CDC path below.
    per_site_cluster: Option<PerSiteClusterWiring>,
    // Baseline authentication for the SHARED SQL wire listeners ([db.mysql],
    // single-node / whole-database clustered [db.sqlite]). Resolved once in
    // `serve()` so the listener and the router's $_SERVER injection agree.
    shared_wire: &wire_auth::SharedWireAuth,
) -> anyhow::Result<Vec<tokio::task::JoinHandle<()>>> {
    let mut handles = vec![];

    warn_on_exposed_db_listeners(config, shared_wire);

    // MySQL proxy
    if let Some(mysql_config) = &config.db.mysql {
        let url = mysql_config.url.clone();
        let listen = mysql_config.listen.clone().unwrap_or_else(|| "127.0.0.1:3306".to_string());

        if let Some(socket) = &mysql_config.socket {
            tracing::warn!(
                socket = %socket.display(),
                listen = %listen,
                "[db.mysql].socket is configured but Unix socket listeners are not \
                 yet supported — only the TCP listener is active"
            );
        }

        let pool_config = ephpm_db::pool::PoolConfig {
            min_connections: mysql_config.min_connections,
            max_connections: mysql_config.max_connections,
            idle_timeout: parse_duration(&mysql_config.idle_timeout)?,
            max_lifetime: parse_duration(&mysql_config.max_lifetime)?,
            pool_timeout: parse_duration(&mysql_config.pool_timeout)?,
            health_check_interval: parse_duration(&mysql_config.health_check_interval)?,
        };

        let reset_strategy = ephpm_db::ResetStrategy::from_str_lossy(&mysql_config.reset_strategy);

        let replica_urls =
            mysql_config.replicas.as_ref().map(|r| r.urls.clone()).unwrap_or_default();

        let rw_split = ephpm_db::mysql::RwSplitParams {
            enabled: config.db.read_write_split.enabled,
            sticky_duration: parse_duration(&config.db.read_write_split.sticky_duration)?,
        };

        let health = db_health
            .mysql()
            .cloned()
            .context("[db.mysql] is configured but no health handle was registered")?;

        handles.push(
            ephpm_db::mysql::spawn_deferred(
                &url,
                &listen,
                mysql_config.socket.clone(),
                pool_config,
                reset_strategy,
                replica_urls,
                rw_split,
                // Same collector the litewire paths hand to `TrackedBackend`, so
                // proxied and embedded queries land on one metrics surface.
                query_stats.clone(),
                health,
                // Verify the client's handshake against the shared credential
                // before forwarding, unless the operator opted out. `None`
                // restores the old credential-free behavior.
                shared_wire
                    .injected_credential()
                    .map(|(_, password)| ephpm_db::mysql::ClientAuth::from_password(password)),
            )
            .await
            .context("failed to start MySQL proxy")?,
        );
    }

    // PostgreSQL proxy
    if let Some(pg_config) = &config.db.postgres {
        let url = pg_config.url.clone();
        let listen = pg_config.listen.clone().unwrap_or_else(|| "127.0.0.1:5432".to_string());

        if let Some(socket) = &pg_config.socket {
            tracing::warn!(
                socket = %socket.display(),
                listen = %listen,
                "[db.postgres].socket is configured but Unix socket listeners are not \
                 yet supported — only the TCP listener is active"
            );
        }

        let pool_config = ephpm_db::pool::PoolConfig {
            min_connections: pg_config.min_connections,
            max_connections: pg_config.max_connections,
            idle_timeout: parse_duration(&pg_config.idle_timeout)?,
            max_lifetime: parse_duration(&pg_config.max_lifetime)?,
            pool_timeout: parse_duration(&pg_config.pool_timeout)?,
            health_check_interval: parse_duration(&pg_config.health_check_interval)?,
        };

        let reset_strategy = ephpm_db::ResetStrategy::from_str_lossy(&pg_config.reset_strategy);

        let replica_urls = pg_config.replicas.as_ref().map(|r| r.urls.clone()).unwrap_or_default();

        let rw_split = ephpm_db::postgres::PgRwSplitParams {
            enabled: config.db.read_write_split.enabled,
            sticky_duration: parse_duration(&config.db.read_write_split.sticky_duration)?,
        };

        let health = db_health
            .postgres()
            .cloned()
            .context("[db.postgres] is configured but no health handle was registered")?;

        handles.push(
            ephpm_db::postgres::spawn_deferred(
                &url,
                &listen,
                pool_config,
                reset_strategy,
                replica_urls,
                rw_split,
                query_stats.clone(),
                health,
            )
            .await
            .context("failed to start PostgreSQL proxy")?,
        );
    }

    // TDS (SQL Server) proxy — not yet implemented.
    // The TDS wire protocol is planned but not available. Log a clear
    // warning so users know to use the MySQL proxy instead.
    if config.db.tds.is_some() {
        tracing::warn!(
            "TDS (SQL Server) proxy is configured but not yet implemented. \
             The TDS wire protocol is planned for a future release. \
             Consider using the MySQL proxy ([db.mysql]) instead."
        );
    }

    // Embedded SQLite via litewire (Turso engine only as of v0.7.0).
    if let Some(sqlite_config) = &config.db.sqlite {
        validate_sqlite_engine(&sqlite_config.engine)?;
        warn_on_removed_sqlite_knobs(sqlite_config);

        // One unambiguous line naming the resolved mode, emitted at the single
        // point where the branch is taken. Operators (and the benchmark gates)
        // assert on this rather than inferring the mode from the presence or
        // absence of other log lines: the modes differ in tenancy and in
        // durability, and "which one am I actually running?" must never be a
        // question you answer by elimination.
        tracing::info!(
            mode = sqlite_mode_label(config, cluster.is_some()),
            "embedded SQLite mode selected"
        );

        if is_per_site_clustered(config, cluster.is_some()) {
            // Per-site CLUSTERED mode: one replicated Turso database per
            // virtual host, HRW ownership. Tested BEFORE `is_clustered_sqlite`
            // because it is strictly more specific (it also satisfies
            // `is_clustered_sqlite`, which is what already enabled the `cdc`
            // channel feature for it). The registry + resolver + wire listener
            // were wired in `serve()`; here we start the replication plane.
            let wiring = per_site_cluster.context(
                "per-site clustered mode is active but its replication wiring is missing \
                 (startup ordering bug: wire_per_site_db should have produced it)",
            )?;
            // The ownership-hash scheme watch (fail closed on a mixed-scheme
            // cluster) is started by `start_clustered_per_site_turso`, which
            // owns the serving gate it drives.
            turso_cdc::start_clustered_per_site_turso(
                sqlite_config,
                wiring.dir,
                cluster,
                channel_handle,
                wiring.site_events,
                wiring.registry,
                &mut handles,
                &primary_view,
            )
            .await?;
        } else if is_clustered_sqlite(sqlite_config, cluster.is_some()) {
            // Clustered SQLite replicates through the in-process Turso CDC
            // path over the cluster channel — no sqld sidecar. The channel
            // handle is guaranteed Some by `resolve_channel_features` (which
            // enables the `cdc` channel feature for exactly this
            // configuration); if it is None here, something reordered
            // startup wrong and `start_clustered_turso_cdc` fails loudly.
            turso_cdc::start_clustered_turso_cdc(
                sqlite_config,
                cluster,
                channel_handle,
                query_stats,
                config.db.analysis.log_failed_sql,
                &mut handles,
                primary_view,
                shared_wire,
            )
            .await?;
        } else if is_per_site_sqlite(config, cluster.is_some()) {
            // Per-site (multi-tenant) mode. Nothing to do here: `serve()`
            // already started the one multi-tenant MySQL listener (before the
            // router, so credentials are never injected for an unbound
            // endpoint) via `start_per_site_wire`.
        } else {
            start_single_node_sqlite(
                sqlite_config,
                query_stats,
                config.db.analysis.log_failed_sql,
                &mut handles,
                shared_wire,
            )
            .await?;
        }

        // One sampler for every embedded-database mode: publishes each open
        // database's -wal size and, where the gate is on, its counters.
        // Sources registered by the paths above (and by the per-site mgmt
        // registry, lazily) are walked on every tick.
        wal_gate::spawn_sampler(&mut handles);
    }

    Ok(handles)
}

/// Validate the `[db.sqlite].engine` knob.
///
/// As of v0.7.0 the only embedded SQLite-family engine is Turso: the
/// rusqlite backend and the sqld sidecar were removed. `"turso"` (the
/// default) is the only accepted value. The legacy `"sqlite"` / `"rusqlite"`
/// values are rejected with a migration message rather than silently
/// falling back to a now-absent backend (fail closed).
fn validate_sqlite_engine(engine: &str) -> anyhow::Result<()> {
    match engine {
        "turso" => Ok(()),
        "sqlite" | "rusqlite" => anyhow::bail!(
            "[db.sqlite] engine = \"{engine}\" was removed in v0.7.0. The embedded \
             SQLite-family engine is now Turso only — the rusqlite backend and the \
             sqld clustered sidecar were dropped. Remove the `engine` key (it now \
             defaults to \"turso\") or set engine = \"turso\". See the v0.7.0 upgrade \
             notes for database file-format details before upgrading production data."
        ),
        other => anyhow::bail!(
            "[db.sqlite] engine = \"{other}\" is not a valid engine; \
             the only supported value is \"turso\" (the default)"
        ),
    }
}

/// Warn on `[db.sqlite]` knobs that were removed in v0.7.0 but are still
/// parsed so upgrading configs do not hard-fail.
///
/// Honors the "no silent no-op config knob" rule: a knob that is set but no
/// longer does anything must be surfaced, not silently ignored.
fn warn_on_removed_sqlite_knobs(sqlite_config: &ephpm_config::SqliteConfig) {
    if let Some(sqld) = &sqlite_config.sqld {
        tracing::warn!(
            "[db.sqlite.sqld] was removed in v0.7.0 (the sqld sidecar and the rusqlite \
             backend were dropped). Clustered SQLite now replicates through the in-process \
             Turso CDC path — no sqld process. This section is ignored; delete it."
        );
        if sqld.write_permits.is_some() {
            tracing::warn!(
                "[db.sqlite.sqld] write_permits was removed in v0.7.0: it gated sqld's \
                 single writer, and Turso is MVCC with no single writer to admit against. \
                 Ignored."
            );
        }
    }
    if sqlite_config.replication.cdc_experimental {
        tracing::warn!(
            "[db.sqlite.replication] cdc_experimental was removed in v0.7.0: CDC is now the \
             only clustered SQLite replication path and is always active in clustered mode. \
             This knob is ignored; delete it."
        );
    }
}

/// Load and attach the `[server.tenant_network]` eBPF policies, if any is on.
///
/// Returns `None` when both `ebpf_policy` and `unix_socket_policy` are off
/// (zero cost: nothing loaded, no per-request tag). Otherwise the `vhostnet`
/// object is loaded once; the TCP/loopback programs attach when `ebpf_policy`,
/// and the AF_UNIX fence per `unix_socket_policy`, which the secure default
/// `"auto"` resolves here against this node (Linux + multi-tenant +
/// per-request + non-dev ⇒ best-effort fence; otherwise off):
///
/// * `"required"` — a fence failure is a startup error.
/// * `"warn"` / `"auto"` (where applicable) — a fence failure is logged at
///   ERROR and startup continues with tenant unix connects **unfenced** (the
///   TCP policy, if on, still applies).
///
/// `infra_ports` are ePHPm's own loopback service ports a tagged tenant is
/// meant to reach (every bound SQL wire listener + the KV RESP listener),
/// computed by [`tenant_infra_ports`] from the config so the egress fence's
/// loopback floor exempts exactly them.
///
/// When an operator **explicitly** sets the fence `"off"` on a node where the
/// secure default would otherwise fence, logs one WARN naming the exposure
/// (audit finding F2), so the opt-out never passes silently.
fn start_tenant_ebpf(
    config: &Config,
    infra_ports: &[u16],
    dev_mode: bool,
) -> anyhow::Result<Option<Arc<tenant_ebpf::TenantEbpf>>> {
    use ephpm_config::{TcpEgressPolicy, UnixSocketPolicy};

    let tn = &config.server.tenant_network;
    let raw_policy = tn
        .parse_unix_socket_policy()
        .map_err(|e| anyhow::anyhow!("[server.tenant_network] {e}"))?;
    let raw_egress =
        tn.parse_tcp_egress_policy().map_err(|e| anyhow::anyhow!("[server.tenant_network] {e}"))?;
    // Resolve the secure default `auto` for this node. The fences can only run,
    // and the secure default should only turn them on, where the per-thread
    // tenant tag exists and the hooks are available: Linux, multi-tenant
    // (`sites_dir`), per-request mode, and not `ephpm dev`. Elsewhere `auto`
    // resolves to off so single-tenant / dev / non-Linux / worker nodes keep
    // running unchanged. Explicit `required`/`warn`/`off` pass through.
    let fenceable = cfg!(target_os = "linux")
        && config.server.sites_dir.is_some()
        && !dev_mode
        && !config.php.is_worker_mode();
    let unix_policy = raw_policy.resolve(fenceable);
    let egress_policy = raw_egress.resolve(fenceable);
    let opts = tenant_ebpf::LoadOptions {
        tcp_policy: tn.ebpf_policy,
        tcp_egress: egress_policy.is_enabled(),
        deny_rfc1918: egress_policy.is_enabled() && tn.tcp_egress_deny_rfc1918,
        unix_fence: unix_policy.is_enabled(),
    };

    // A configured `unix_socket_allow` list that will never be enforced is a
    // silent no-op. `Config::validate` already hard-errors the EXPLICIT
    // `unix_socket_policy = "off"` + non-empty-allowlist combination, but it
    // cannot catch `"auto"` RESOLVING to off here (worker mode, non-Linux,
    // single-tenant, or `ephpm dev`) — the resolution depends on the running
    // node, not the config text. Warn so the operator knows the allowlist is
    // being ignored, consistent with the repo's "never a silent no-op config
    // knob" rule.
    if !unix_policy.is_enabled() && !tn.unix_socket_allow.is_empty() {
        tracing::warn!(
            policy = %tn.unix_socket_policy,
            sites = tn.unix_socket_allow.len(),
            "tenant_network: unix_socket_allow is set but the AF_UNIX fence is OFF on this node \
             (unix_socket_policy resolved to \"off\" — worker mode, non-Linux, single-tenant, or \
             `ephpm dev`), so the allowlist is IGNORED. Set unix_socket_policy = \"required\" or \
             \"warn\" on a fenceable node to enforce it, or remove the allowlist."
        );
    }
    if !egress_policy.is_enabled() && !tn.tcp_egress_allow.is_empty() {
        tracing::warn!(
            policy = %tn.tcp_egress_policy,
            sites = tn.tcp_egress_allow.len(),
            "tenant_network: tcp_egress_allow is set but the TCP egress fence is OFF on this node \
             (tcp_egress_policy resolved to \"off\" — worker mode, non-Linux, single-tenant, or \
             `ephpm dev`), so the allowlist is IGNORED. Set tcp_egress_policy = \"required\" or \
             \"warn\" on a fenceable node to enforce it, or remove the allowlist."
        );
    }

    if !opts.tcp_policy && !opts.tcp_egress && !opts.unix_fence {
        // No fence is active. Warn about the exposure only where the operator
        // EXPLICITLY opted out (`"off"`) on a node where the secure default
        // would otherwise have fenced — `fenceable` captures exactly that
        // (Linux, multi-tenant, per-request, non-dev). `auto` resolving to off
        // (non-Linux / worker) is the feature being inapplicable, not an
        // opt-out, so it does not nag.
        if raw_policy == UnixSocketPolicy::Off && fenceable {
            tracing::warn!(
                "tenant_network: unix_socket_policy = \"off\" on a multi-tenant node — tenant PHP \
                 can connect() to EVERY unix socket this uid can reach (docker.sock, database auth \
                 sockets, D-Bus) via unix:// streams, PDO unix_socket= or curl's \
                 CURLOPT_UNIX_SOCKET_PATH; open_basedir gates none of them. Remove this line for \
                 the secure default, or set unix_socket_policy = \"required\" (Linux >= 6.7 with \
                 BTF, CAP_BPF + CAP_NET_ADMIN), to deny them all except an explicit per-site \
                 unix_socket_allow list."
            );
        }
        if raw_egress == TcpEgressPolicy::Off && fenceable {
            tracing::warn!(
                "tenant_network: tcp_egress_policy = \"off\" on a multi-tenant node — tenant PHP \
                 has UNRESTRICTED TCP egress and can reach 169.254.169.254 (cloud IMDS → \
                 instance-role credentials → the S3 KV-snapshot bucket), the loopback \
                 diagnostics/metrics/snapshot control ports, and internal RFC-1918 services \
                 (SSRF). Remove this line for the secure default, or set tcp_egress_policy = \
                 \"required\" (Linux with BTF, CAP_BPF + CAP_NET_ADMIN, raised RLIMIT_MEMLOCK)."
            );
        }
        return Ok(None);
    }

    let range = if opts.tcp_policy {
        let range = tn.parse_range().map_err(|e| anyhow::anyhow!("[server.tenant_network] {e}"))?;
        // The sidecar range must not overlap the kernel ephemeral range, or an
        // outbound source port could collide with a handed-out real port.
        tenant_ebpf::TenantEbpf::assert_no_ephemeral_overlap(range)?;
        Some(range)
    } else {
        None
    };

    // The best-effort posture (an explicit `"warn"`, or the secure default
    // `"auto"` resolved on a node where a fence applies) covers the WHOLE object
    // setup chain when NO fail-closed policy is on: a failure anywhere (cgroup,
    // object, verifier, attach) is logged at ERROR and the node runs unfenced.
    // With `ebpf_policy = true` or any `"required"` policy the base load stays
    // fail-closed. The logs name the configured policy string so they are never
    // misleading.
    let warn_unix_unfenced = |e: &anyhow::Error| {
        // Machine-readable signal for a fleet: the fence was intended (auto on a
        // fenceable node, or explicit warn) but degraded to unfenced. `0` ==
        // degraded; the attach-success path below sets `1`. Lets an operator
        // alert on the default silently not taking (e.g. the ordinary systemd
        // hardening drops CAP_BPF/CAP_NET_ADMIN), rather than grepping logs.
        ::metrics::gauge!(
            "ephpm_tenant_unix_fence_active",
            "policy" => tn.unix_socket_policy.clone()
        )
        .set(0.0);
        tracing::error!(
            error = %format!("{e:#}"),
            policy = %tn.unix_socket_policy,
            "tenant_network: AF_UNIX connect fence could NOT be attached — starting UNFENCED on a \
             multi-tenant node: tenant PHP can connect() to every unix socket this uid can reach \
             (audit finding F2). Needs Linux >= 6.7 with BTF and CAP_BPF + CAP_NET_ADMIN; set \
             unix_socket_policy = \"required\" to refuse startup instead."
        );
    };
    let warn_egress_unfenced = |e: &anyhow::Error| {
        ::metrics::gauge!(
            "ephpm_tenant_tcp_egress_active",
            "policy" => tn.tcp_egress_policy.clone()
        )
        .set(0.0);
        tracing::error!(
            error = %format!("{e:#}"),
            policy = %tn.tcp_egress_policy,
            "tenant_network: TCP egress fence could NOT be attached — starting UNFENCED on a \
             multi-tenant node: tenant PHP has UNRESTRICTED TCP egress and can reach \
             169.254.169.254 (cloud IMDS → instance-role credentials → the S3 KV-snapshot bucket) \
             and internal services (audit finding F-SSRF-1). Needs Linux with BTF, CAP_BPF + \
             CAP_NET_ADMIN and a raised RLIMIT_MEMLOCK; set tcp_egress_policy = \"required\" to \
             refuse startup instead, or block 169.254.0.0/16 at the host firewall."
        );
    };
    // Fail closed if the sidecar feature is on (always has been) or ANY fence is
    // explicitly `"required"`. Otherwise every active policy is best-effort
    // (`auto` resolved to `Warn`, or explicit `warn`), so a base-load failure
    // degrades to unfenced instead of refusing startup.
    let base_required = opts.tcp_policy
        || egress_policy == TcpEgressPolicy::Required
        || unix_policy == UnixSocketPolicy::Required;

    let loaded =
        tenant_ebpf::TenantEbpf::load_and_attach(tn.cgroup_path.as_deref(), infra_ports, &opts)
            .context(
                "loading the eBPF per-vhost network policy ([server.tenant_network] ebpf_policy / \
             tcp_egress_policy / unix_socket_policy). Requires Linux >= 5.10 with \
             CONFIG_CGROUP_BPF + BTF and CAP_BPF + CAP_NET_ADMIN. It also needs a raised \
             RLIMIT_MEMLOCK (LimitMEMLOCK=infinity in the systemd unit): BPF maps are charged \
             against memlock and the loader cannot raise the limit itself under NoNewPrivileges \
             (no CAP_SYS_RESOURCE), so its absence surfaces as 'failed to create map ... Operation \
             not permitted' even when the capabilities are correct. Also confirm any external nft \
             egress floor drops its blanket loopback-DROP for the ePHPm cgroup, or every sidecar \
             connect will fail.",
            );
    let handle = match loaded {
        Ok(handle) => handle,
        Err(e) if base_required => return Err(e),
        Err(e) => {
            // Best-effort: degrade to unfenced, warning per active policy.
            if opts.tcp_egress {
                warn_egress_unfenced(&e);
            }
            if opts.unix_fence {
                warn_unix_unfenced(&e);
            }
            return Ok(None);
        }
    };

    if let Some(range) = range {
        handle.fill_pool(range, tn.max_sidecar_ports_per_vhost)?;
        tracing::info!(
            cgroup = ?tn.cgroup_path,
            sidecar_port_range = %tn.sidecar_port_range,
            max_per_vhost = tn.max_sidecar_ports_per_vhost,
            ?infra_ports,
            "tenant_network: eBPF per-vhost policy loaded and attached"
        );
    }

    if opts.tcp_egress {
        // The connect4/6 programs are already attached by load_and_attach (and
        // POL_EGRESS is set), so the egress fence is live once the per-site
        // allowlist is written. Write it BEFORE announcing the fence active so
        // the first request never races the operator's own allowlist.
        let allow = tn
            .parse_tcp_egress_allow()
            .map_err(|e| anyhow::anyhow!("[server.tenant_network] {e}"))?;
        let mut entries = 0usize;
        for (site, targets) in &allow {
            handle.set_egress_allow(site, targets)?;
            entries += targets.len();
        }
        // `1` == attached and enforcing; a degraded load set `0` above.
        ::metrics::gauge!(
            "ephpm_tenant_tcp_egress_active",
            "policy" => tn.tcp_egress_policy.clone()
        )
        .set(1.0);
        // Install the handle as the source of the per-reason deny counters,
        // sampled on each Prometheus scrape.
        tenant_ebpf::register_egress_source(&handle);
        tracing::info!(
            policy = %tn.tcp_egress_policy,
            deny_rfc1918 = opts.deny_rfc1918,
            sites_allowlisted = allow.len(),
            allow_entries = entries,
            ?infra_ports,
            "tenant_network: TCP egress fence attached (cgroup/connect4+6) — tenant PHP is denied \
             egress to 169.254.0.0/16 (IMDS), loopback except ePHPm's own service ports, and \
             RFC-1918 (when deny_rfc1918); public egress and the per-site tcp_egress_allow list \
             are permitted"
        );
    }

    if opts.unix_fence {
        // Allowlist first, fence second: once the fence is attached, a tagged
        // thread is denied anything not yet in the map, and the first request
        // must never race the operator's own allowlist.
        let allow = tn
            .parse_unix_socket_allow()
            .map_err(|e| anyhow::anyhow!("[server.tenant_network] {e}"))?;
        let mut entries = 0usize;
        for (site, targets) in &allow {
            handle.set_unix_allow(site, targets)?;
            entries += targets.len();
        }
        match handle.attach_unix_fence() {
            Ok(()) => {
                // `1` == attached and enforcing; the degraded path sets `0`.
                ::metrics::gauge!(
                    "ephpm_tenant_unix_fence_active",
                    "policy" => tn.unix_socket_policy.clone()
                )
                .set(1.0);
                tracing::info!(
                    policy = %tn.unix_socket_policy,
                    sites_allowlisted = allow.len(),
                    allow_entries = entries,
                    "tenant_network: AF_UNIX connect fence attached (cgroup/connect_unix + \
                     sendmsg_unix) — tenant PHP may reach ONLY the allowlisted unix sockets; every \
                     other unix connect from a tenant thread is denied (EPERM)"
                );
            }
            Err(e) => match unix_policy {
                UnixSocketPolicy::Required => {
                    return Err(e.context(
                        "attaching the AF_UNIX connect fence ([server.tenant_network] \
                         unix_socket_policy = \"required\"). Requires Linux >= 6.7 with BTF \
                         (CONFIG_DEBUG_INFO_BTF), the bpf JIT enabled, and CAP_BPF + CAP_NET_ADMIN. \
                         Refusing to start multi-tenant with tenant unix connects unfenced; set \
                         unix_socket_policy = \"warn\" to start anyway on a host that cannot meet \
                         the floor.",
                    ));
                }
                // `unix_policy` is already resolved, so `Off`/`Auto` are
                // unreachable here (`opts.unix_fence` is false for `Off`, and
                // `resolve` never yields `Auto`); folded in for exhaustiveness.
                UnixSocketPolicy::Warn | UnixSocketPolicy::Off | UnixSocketPolicy::Auto => {
                    warn_unix_unfenced(&e);
                    if !opts.tcp_policy && !opts.tcp_egress {
                        // Nothing left for the tag to serve: drop the object
                        // rather than pay a per-request map write for no policy.
                        // (If the sidecar feature or the TCP egress fence is on,
                        // the connect programs still use the tag, so keep it.)
                        return Ok(None);
                    }
                }
            },
        }
    }

    Ok(Some(handle))
}

/// The resolved embedded-SQLite mode, as a stable label for the startup log.
///
/// Mirrors the branch order in `start_db_proxies` exactly — most specific
/// first — so the logged mode can never disagree with the mode that runs. The
/// four values are a committed interface: operators and benchmark gates assert
/// on them.
///
/// * `per-site-clustered` — one **replicated** database per virtual host.
/// * `clustered` — one replicated database shared by every virtual host.
/// * `per-site` — one local database per virtual host, no replication.
/// * `single-node` — one local database, no replication.
fn sqlite_mode_label(config: &Config, cluster_enabled: bool) -> &'static str {
    if is_per_site_clustered(config, cluster_enabled) {
        "per-site-clustered"
    } else if config.db.sqlite.as_ref().is_some_and(|s| is_clustered_sqlite(s, cluster_enabled)) {
        "clustered"
    } else if is_per_site_sqlite(config, cluster_enabled) {
        "per-site"
    } else {
        "single-node"
    }
}

/// Check if clustered SQLite mode should be used.
fn is_clustered_sqlite(sqlite_config: &ephpm_config::SqliteConfig, cluster_enabled: bool) -> bool {
    let role = sqlite_config.replication.role.as_str();
    role == "primary" || role == "replica" || (role == "auto" && cluster_enabled)
}

/// Whether the embedded database runs in **per-site** (secure multi-tenant)
/// mode: `[db.sqlite]` is configured, `[server] sites_dir` is set, and the
/// database is not clustered.
///
/// This is the single source of truth shared by `serve()` (which builds and
/// registers the per-site registry), `start_db_proxies` (which then skips the
/// shared wire listener), and `Router::new` (which pushes the per-request site
/// key to the bridge) — so all three agree on when isolation is active.
///
/// Clustered multi-site is intentionally excluded here: with
/// `[db.sqlite.replication] per_site = false` (the default) all tenants share
/// the one clustered database and `serve()` warns loudly. The opt-in
/// per-site *clustered* mode ([`is_per_site_clustered`]) is a separate path —
/// one replicated database per tenant — and this predicate stays `false` for
/// it, so the single-node per-site path is never taken for a cluster.
pub(crate) fn is_per_site_sqlite(config: &Config, cluster_enabled: bool) -> bool {
    config.db.sqlite.as_ref().is_some_and(|s| {
        config.server.sites_dir.is_some() && !is_clustered_sqlite(s, cluster_enabled)
    })
}

/// Whether the embedded database runs in **per-site clustered** mode:
/// `[db.sqlite]` is configured, `[server] sites_dir` is set, the database is
/// clustered, AND `[db.sqlite.replication] per_site = true`.
///
/// This is the opt-in that makes multi-tenant per-site isolation coexist with
/// clustering: each virtual host gets its own Turso database that *replicates*
/// across the cluster (HRW ownership), instead of every tenant sharing the one
/// clustered database (the `per_site = false` default, which warns).
///
/// Strictly more specific than [`is_clustered_sqlite`], so `start_db_proxies`
/// and `resolve_channel_features` must test it **before** the single-database
/// clustered case — a per-site-clustered config also satisfies
/// `is_clustered_sqlite` (which is what already enables the `cdc` channel
/// feature for it), and would otherwise wrongly take the single-DB CDC path.
pub(crate) fn is_per_site_clustered(config: &Config, cluster_enabled: bool) -> bool {
    config.db.sqlite.as_ref().is_some_and(|s| {
        config.server.sites_dir.is_some()
            && is_clustered_sqlite(s, cluster_enabled)
            && s.replication.per_site
    })
}

/// Whether a **shared** SQL wire listener (one the `[db.wire_auth]` credential
/// gates) exists: the `[db.mysql]` proxy, or single-node / whole-database
/// clustered `[db.sqlite]`.
///
/// Per-site modes are excluded — they have their own per-vhost wire credential
/// (`site_wire_auth`), so the shared credential neither gates nor is injected
/// for them. When this is false the shared credential is left unresolved
/// (`SharedWireAuth::Disabled`) so nothing is minted or logged for a listener
/// that does not exist.
pub(crate) fn shared_db_wire_present(config: &Config, cluster_enabled: bool) -> bool {
    if config.db.mysql.is_some() {
        return true;
    }
    config.db.sqlite.is_some()
        && !is_per_site_sqlite(config, cluster_enabled)
        && !is_per_site_clustered(config, cluster_enabled)
}

/// Build the `$_SERVER` `DB_*` injection for the shared-listener modes, with
/// the shared wire credential, or `None` to leave the router's config-derived
/// injection ([`build_db_env_vars`]) untouched.
///
/// Returns `None` when:
/// * authentication is disabled (opt-out) — PHP keeps the old behavior; for
///   `[db.mysql]` the backend credentials it already injected still reach a
///   now-credential-free proxy, and single-node `[db.sqlite]` injected nothing;
/// * `[db.postgres]` is the backend (not covered by the shared credential);
/// * there is no shared listener at all (per-site, or no `[db.sqlite]`).
///
/// For `[db.mysql]` it overrides the injected `DB_USER`/`DB_PASSWORD` (and the
/// `DATABASE_URL`) with the shared credential, because PHP now authenticates to
/// the *proxy* with it, not with the backend account. The database name stays
/// the one parsed from the backend URL so framework config reads sensibly. For
/// single-node / whole-database clustered `[db.sqlite]` it synthesizes the full
/// map pointing at `mysql_listen`.
pub(crate) fn build_shared_db_env_vars(
    config: &Config,
    shared_wire: &wire_auth::SharedWireAuth,
    cluster_enabled: bool,
) -> Option<Vec<(String, String)>> {
    let (username, password) = shared_wire.injected_credential()?; // None => disabled

    // [db.mysql] proxy takes precedence (matches `build_db_env_vars`).
    if let Some(mysql) = &config.db.mysql
        && mysql.inject_env
    {
        let listen = mysql.listen.as_deref().unwrap_or("127.0.0.1:3306");
        let db_name = router::db_name_from_url(&mysql.url);
        return Some(router::wire_db_env_vars(listen, username, password, &db_name, "mysql"));
    }

    // [db.postgres] is not gated by the shared credential — leave it alone.
    if config.db.postgres.is_some() {
        return None;
    }

    // Single-node / whole-database clustered [db.sqlite]: inject a full map
    // pointing at the authenticated MySQL listener. (Per-site modes are handled
    // per request by `build_per_site_db_env_vars` and never reach here.)
    if let Some(sqlite) = &config.db.sqlite
        && !is_per_site_sqlite(config, cluster_enabled)
        && !is_per_site_clustered(config, cluster_enabled)
    {
        let listen = &sqlite.proxy.mysql_listen;
        // Cosmetic database name; litewire fixes the real database by the
        // backend bound, and answers `USE <db>` without switching.
        return Some(router::wire_db_env_vars(listen, username, password, "ephpm", "mysql"));
    }

    None
}

/// The embedded-SQLite mode a loaded [`Config`] selects, classified for the
/// `ephpm php --site` CLI (issue #471) so it can pick a DB-binding strategy
/// without duplicating the private mode predicates.
///
/// This is the same taxonomy [`sqlite_mode_label`] reports; exposing it as an
/// enum keeps the CLI's strategy picker in agreement with `serve()` about what
/// a config means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbeddedSqliteMode {
    /// No `[db.sqlite]` — there is no embedded database to bind.
    None,
    /// One shared, non-clustered database (single-site).
    SingleNode,
    /// One shared clustered database.
    Clustered,
    /// Per-site single-node: one Turso file per virtual host, not replicated.
    PerSite,
    /// Per-site clustered: one replicated Turso database per virtual host.
    PerSiteClustered,
}

/// Classify the embedded-SQLite mode of a loaded [`Config`] — see
/// [`EmbeddedSqliteMode`].
///
/// `cluster_enabled` is taken from `[cluster] enabled`, matching how `serve()`
/// derives it (a cluster handle exists iff clustering is enabled). Ordering
/// mirrors [`sqlite_mode_label`]: the strictly-more-specific per-site-clustered
/// case is tested before the single-DB clustered case.
#[must_use]
pub fn embedded_sqlite_mode(config: &Config) -> EmbeddedSqliteMode {
    if config.db.sqlite.is_none() {
        return EmbeddedSqliteMode::None;
    }
    let cluster_enabled = config.cluster.enabled;
    if is_per_site_clustered(config, cluster_enabled) {
        EmbeddedSqliteMode::PerSiteClustered
    } else if config.db.sqlite.as_ref().is_some_and(|s| is_clustered_sqlite(s, cluster_enabled)) {
        EmbeddedSqliteMode::Clustered
    } else if is_per_site_sqlite(config, cluster_enabled) {
        EmbeddedSqliteMode::PerSite
    } else {
        EmbeddedSqliteMode::SingleNode
    }
}

/// Scan the operator's per-site overrides directory for **function capability**
/// grants (experimental, opt-in; the migration case of a legacy tenant that
/// needs `mail()`/`fsockopen()` while a co-tenant stays hardened).
///
/// Returns `site key → granted canonical capability names`, the authoritative
/// startup input for both deciding which functions to leave out of the
/// process-global `disable_functions` and which site the request-time gate lets
/// call them. See [`site_overrides::scan_capabilities`] for the fail-closed
/// rules; the key one is that an **unknown capability name fails startup**.
///
/// An empty map (no directory, or no file grants anything) means the mechanism
/// is inactive and `disable_functions` is unchanged.
///
/// # Errors
///
/// Returns the human-readable reason when a readable, valid-TOML override file
/// names a capability outside [`ephpm_config::GRANTABLE_CAPABILITIES`].
pub fn scan_site_capabilities(
    overrides_dir: &std::path::Path,
) -> Result<std::collections::BTreeMap<String, std::collections::BTreeSet<String>>, String> {
    site_overrides::scan_capabilities(overrides_dir)
}

/// Collect the `env:NAME` environment-variable references across every per-site
/// override file in `overrides_dir`, so the startup environment scrub (finding
/// F1) keeps those names available for the fields that resolve them lazily at
/// request time (today only `[preview_auth] session_secret`).
///
/// Best-effort and never fatal — see
/// [`site_overrides::scan_env_references`]. Returns the bare names (`env:`
/// stripped), sorted and de-duplicated; empty when the directory is absent or
/// nothing uses an `env:` reference.
#[must_use]
pub fn scan_site_env_references(overrides_dir: &std::path::Path) -> Vec<String> {
    site_overrides::scan_env_references(overrides_dir)
}

/// Resolve the per-site `[env]` table for `site_key` (following `file:`
/// indirections) into `(name, value)` pairs, for the `ephpm php --site` CLI
/// lane to inject into the process environment **after** the finding-F1 env
/// scrub and **before** tenant PHP boots — so a distributed-cron / CLI run
/// (`bin/cake`, `wp`, `artisan`) sees the same per-site variables (literal or
/// `file:`, e.g. `SECURITY_SALT` / `SHOPIFY_*`) an HTTP request to that vhost
/// gets. php-cli's `$_SERVER` / `getenv()` *is* the process environment, so a
/// `set_var` of these pairs is the CLI equivalent of the router's per-request
/// `$_SERVER` injection.
///
/// Reuses the one resolver the HTTP request path feeds into
/// `SiteOverride::env`, so the CLI and request deliveries cannot drift. Scoped
/// to the single `site_key` (per-site isolation). Best-effort and never fatal —
/// see [`site_overrides::resolve_env_for_site`]: an absent/unreadable file,
/// invalid TOML, or an `[env]` the HTTP path would reject contributes nothing,
/// and the application's own check for the variable fires.
///
/// `secrets_dir` is the allowlist root (`[server] site_secrets_dir`) every
/// `file:` target is confined to — the same confinement the HTTP request path
/// applies — so the CLI lane cannot read a secret the request path would
/// refuse.
#[must_use]
pub fn resolve_site_env(
    overrides_dir: &std::path::Path,
    site_key: &str,
    secrets_dir: &std::path::Path,
) -> Vec<(String, String)> {
    site_overrides::resolve_env_for_site(overrides_dir, site_key, secrets_dir)
}

/// Build the per-site database registry and register it with the PHP bridge,
/// when per-site mode is active. Returns whether it is active (for the router
/// flag). The registry itself is kept alive by the resolver `Arc` handed to
/// the bridge, so it is dropped here intentionally.
///
/// Fails closed: in multi-site mode `[db.sqlite] dir` is **required** — a
/// single shared database would defeat tenant isolation, so refuse to start
/// rather than silently share one.
fn wire_per_site_db(
    config: &Config,
    query_stats: &ephpm_query_stats::QueryStats,
    cluster: Option<&Arc<ephpm_cluster::ClusterHandle>>,
    channel: Option<&ephpm_cluster::ChannelHandle>,
) -> anyhow::Result<Option<(site_wire_auth::SiteWireAuth, Option<PerSiteClusterWiring>)>> {
    let cluster_enabled = cluster.is_some();
    // Per-site CLUSTERED mode (opt-in via [db.sqlite.replication] per_site):
    // isolated per-tenant databases that ALSO replicate across the cluster.
    // Built here (before the listeners bind) like single-node per-site, plus
    // the replication wiring the CDC path consumes in `start_db_proxies`.
    if is_per_site_clustered(config, cluster_enabled) {
        return wire_per_site_clustered_db(config, query_stats, cluster, channel).map(Some);
    }

    // Reaching here means per-site clustered mode did NOT engage, so if the
    // knob is set it is inert. The repo forbids silent no-op config knobs:
    // say so rather than let an operator believe tenants are isolated.
    if let Some(sqlite) = &config.db.sqlite
        && sqlite.replication.per_site
    {
        tracing::warn!(
            sites_dir = config.server.sites_dir.is_some(),
            clustered = is_clustered_sqlite(sqlite, cluster_enabled),
            "[db.sqlite.replication] per_site = true has NO EFFECT in this configuration: it \
             requires BOTH [server] sites_dir (multi-tenant) AND clustered replication \
             ([cluster] enabled with replication.role auto/primary/replica). This deployment \
             is running unchanged without per-site clustered replication."
        );
    }

    // A multi-site + clustered SQLite config WITHOUT per_site cannot get
    // per-site isolation: warn rather than silently pretend it is isolated.
    // (When per_site is set the branch above took the isolated path instead.)
    if let Some(sqlite) = &config.db.sqlite
        && config.server.sites_dir.is_some()
        && is_clustered_sqlite(sqlite, cluster_enabled)
    {
        tracing::warn!(
            "[db.sqlite] multi-site mode ([server] sites_dir) combined with clustered \
                 replication does NOT get per-site database isolation — all virtual hosts share \
                 the clustered database. Set [db.sqlite.replication] per_site = true for isolated, \
                 per-tenant databases that replicate across the cluster (experimental; reads on \
                 any node, writes to each site's owner), or accept a shared database."
        );
    }

    if !is_per_site_sqlite(config, cluster_enabled) {
        return Ok(None);
    }

    let sqlite = config.db.sqlite.as_ref().expect("sqlite present in per-site mode");
    validate_sqlite_engine(&sqlite.engine)?;

    let dir = sqlite.dir.as_ref().map(std::path::PathBuf::from).ok_or_else(|| {
        anyhow::anyhow!(
            "[db.sqlite] dir is required in multi-site mode ([server] sites_dir is set): each \
             virtual host needs its own database file at <dir>/<site-key>.db. Set \
             `[db.sqlite] dir = \"...\"` to enable per-site isolation. Refusing to start with a \
             single shared database, which would let one tenant read and write another's data \
             (see issue #274)."
        )
    })?;

    wal_gate::log_active();
    let registry = site_backends::SiteBackends::new_with_gate(
        dir,
        sqlite.max_open_dbs,
        query_stats.clone(),
        tokio::runtime::Handle::current(),
    )?;
    registry.register_wal_gate_metrics();
    ephpm_php::PhpRuntime::set_db_backend_resolver(
        registry.as_resolver(),
        tokio::runtime::Handle::current(),
    );

    // Mint the per-site MySQL credentials over the SAME registry, so a site's
    // `pdo_mysql` connections and its `ephpm_db_*` bridge queries resolve to
    // one backend instance and one LRU entry — not two handles on one file.
    //
    // When `[kv] secret` is set the credentials derive from it (stable across
    // restarts), which is what lets a co-located `ephpm php --site` process
    // authenticate to this listener (issue #471). Without it, a per-process
    // random secret is used and the CLI wire path is unavailable — see
    // `SiteWireAuth::with_route_and_secret`.
    let auth = site_wire_auth::SiteWireAuth::new_with_secret(registry, config.kv.secret.clone())?;

    tracing::info!(
        max_open_dbs = sqlite.max_open_dbs,
        "per-site database isolation enabled (one Turso database per virtual host), reachable \
         both through the in-process ephpm_db_* bridge and through pdo_mysql via per-site \
         credentials on the MySQL wire listener"
    );
    Ok(Some((auth, None)))
}

/// Replication wiring for per-site clustered mode, handed from
/// [`wire_per_site_db`] (which builds the registry before the listeners bind)
/// to [`start_db_proxies`] (which starts the CDC replication plane).
struct PerSiteClusterWiring {
    /// `[db.sqlite] dir`, the per-site database directory.
    dir: std::path::PathBuf,
    /// Site keys that became active locally (a request opened them), fed by
    /// the registry's open hook. Drives the per-site replication working set.
    site_events: tokio::sync::mpsc::UnboundedReceiver<String>,
    /// The per-site registry, shared with the CDC path so the owner-side
    /// `sql/` forwarding handler runs statements against the same local
    /// backends the resolver and wire listener use.
    registry: site_backends::SiteBackends,
}

/// Build the per-site **clustered** registry: capture-on Turso backends (so an
/// owned site captures the writes it ships) plus an open hook that feeds newly
/// active sites to the replication driver. Registers the **forwarding**
/// `ephpm_db_*` resolver ([`sql_forward::ClusteredSiteResolver`]) — which
/// serves a site locally when this node is its HRW owner and forwards to the
/// owner otherwise — and mints the per-site MySQL credentials over the same
/// registry.
///
/// # Errors
///
/// Fails closed if `[db.sqlite] dir` is unset (a shared database would defeat
/// tenant isolation), if the cluster/channel context is missing (a startup
/// ordering bug — per-site clustered mode requires both), or if the registry
/// cannot be built.
fn wire_per_site_clustered_db(
    config: &Config,
    query_stats: &ephpm_query_stats::QueryStats,
    cluster: Option<&Arc<ephpm_cluster::ClusterHandle>>,
    channel: Option<&ephpm_cluster::ChannelHandle>,
) -> anyhow::Result<(site_wire_auth::SiteWireAuth, Option<PerSiteClusterWiring>)> {
    let sqlite = config.db.sqlite.as_ref().expect("sqlite present in per-site clustered mode");
    validate_sqlite_engine(&sqlite.engine)?;

    let cluster = cluster.context(
        "per-site clustered mode requires [cluster] enabled = true, but no cluster handle is \
         available (startup ordering bug)",
    )?;
    let channel = channel.context(
        "per-site clustered mode requires the cluster channel to be bound, but it is not \
         (startup ordering bug: resolve_channel_features should have enabled the cdc feature)",
    )?;

    let dir = sqlite.dir.as_ref().map(std::path::PathBuf::from).ok_or_else(|| {
        anyhow::anyhow!(
            "[db.sqlite] dir is required in per-site clustered mode ([server] sites_dir set with \
             [db.sqlite.replication] per_site = true): each virtual host needs its own database \
             file at <dir>/<site-key>.db. Refusing to start with a single shared database."
        )
    })?;

    // Announces a newly-active site to the per-site replication driver.
    //
    // Shared by BOTH activation paths, which is the point: a site becomes
    // active on this node either by having its database opened locally
    // (`SiteBackends`, the owner and stock-`pdo_mysql` routes) or by being
    // forwarded to its owner (`ClusteredSiteResolver`, the bridge route on a
    // non-owner). Wiring only the first left a bridge-only node forwarding a
    // site it never replicated — see `sql_forward::ClusteredSiteResolver`.
    let (site_tx, site_events) = tokio::sync::mpsc::unbounded_channel::<String>();
    let note_active: site_backends::SiteOpenHook = Arc::new(move |site: &str| {
        // The driver dedups; a full channel is impossible (unbounded), and a
        // dropped receiver only means the CDC path is not running.
        let _ = site_tx.send(site.to_string());
    });

    // The gate is installed on every per-site factory (serving and mgmt alike;
    // the per-site clustered mgmt registry installs it too, in
    // `start_clustered_per_site_turso`). A per-site clustered owner's WAL
    // was the worst case measured — 6.5 GB in ten minutes, since its CDC
    // tailers are continuous readers.
    wal_gate::log_active();
    let registry = site_backends::SiteBackends::new_clustered(
        dir.clone(),
        sqlite.max_open_dbs,
        query_stats.clone(),
        tokio::runtime::Handle::current(),
        Arc::clone(&note_active),
    )?;
    registry.register_wal_gate_metrics();

    // ONE resolver, shared by both tenant routes: local when this node is the
    // site's HRW owner, a remote proxy to the owner otherwise. This is what
    // makes writes work on any node.
    let resolver = Arc::new(sql_forward::ClusteredSiteResolver::new(
        registry.clone(),
        Arc::clone(cluster),
        channel.clone(),
        cluster.self_node().id,
        tokio::runtime::Handle::current(),
        note_active,
    ));

    // Route 1: the `ephpm_db_*` bridge.
    ephpm_php::PhpRuntime::set_db_backend_resolver(
        Arc::clone(&resolver) as Arc<dyn ephpm_php::db_bridge::SiteBackendResolver>,
        tokio::runtime::Handle::current(),
    );

    // Route 2: stock `pdo_mysql` on the multi-tenant wire listener. It resolves
    // through the SAME resolver, so a wire write on a non-owner is forwarded to
    // the owner and captured into CDC. Handing the wire listener the bare
    // registry instead (as it did before) made a non-owner's `pdo_mysql` write
    // commit to a local replica that nothing replicates and that is discarded
    // on the next re-bootstrap — silent divergence.
    let auth = site_wire_auth::SiteWireAuth::with_route_and_secret(
        Arc::clone(&resolver) as Arc<dyn site_wire_auth::SiteWireRoute>,
        config.kv.secret.clone(),
    )?;

    tracing::info!(
        max_open_dbs = sqlite.max_open_dbs,
        "per-site CLUSTERED database isolation enabled (one replicated Turso database per virtual \
         host). Owner-serves forwarding is active on BOTH tenant routes — the ephpm_db_* bridge \
         and stock pdo_mysql — so a site is served locally on its HRW owner and forwarded to the \
         owner from any other node, and reads and writes work on any node (experimental)."
    );

    Ok((auth, Some(PerSiteClusterWiring { dir, site_events, registry })))
}

/// Whether the per-site MySQL wire *frontend* should be bound.
///
/// Controlled by `[db.sqlite.proxy] mysql_wire_enabled` (default `true`).
/// Setting it `false` is for **bridge-only** deployments: every app reaches
/// its per-site database exclusively through the in-process `ephpm_db_*` SAPI
/// bridge and nothing uses stock `pdo_mysql`, so the `:3306` listener is pure
/// attack surface and stays unbound.
///
/// This gates ONLY the wire frontend. The per-site database registry and the
/// `ephpm_db_*` bridge are wired up independently in [`wire_per_site_db`], so
/// in-process database access is unaffected when this returns `false`.
fn per_site_wire_enabled(sqlite: &ephpm_config::SqliteConfig) -> bool {
    sqlite.proxy.mysql_wire_enabled
}

/// Start the multi-tenant MySQL wire listener for per-site mode.
///
/// One listener, many databases. The connection's tenant is the identity it
/// authenticates as, not anything it merely claims:
/// [`SiteWireAuth`](site_wire_auth::SiteWireAuth) verifies a per-site
/// `mysql_native_password` credential and only then resolves that site's
/// backend out of the same registry the `ephpm_db_*` bridge uses. A tenant that
/// cannot produce another tenant's password is refused at the handshake and
/// never reaches a backend at all.
///
/// # Why one listener and not one per site
///
/// A listener per site would cost N file descriptors and N ports and buy
/// **nothing**: every tenant's PHP runs in this process as this OS user, so
/// neither a port (enumerable) nor a unix socket (identical permissions) can
/// tell one tenant's connection from another's. The credential has to do that
/// work either way — so the listener count stays at one, the address stays the
/// stable, configured `[db.sqlite.proxy] mysql_listen`, and resource use is
/// O(1) in the number of sites. See `site_wire_auth`'s module docs for the full
/// argument.
///
/// # The other frontends stay off
///
/// Hrana, PostgreSQL, and TDS cannot resolve a backend per connection (litewire
/// refuses to start them under an authenticator, and would otherwise have to
/// bind one shared backend). They are skipped with a warning rather than served
/// a single tenant's database.
///
/// # Errors
///
/// Fails if `mysql_listen` is unparseable or cannot be bound. Both are fatal
/// on purpose: litewire's builder silently ignores an address it cannot parse
/// (leaving no frontend at all), and a port already in use would otherwise
/// surface only as every tenant's `pdo_mysql` getting connection-refused at
/// runtime. Refusing to start is the same contract the other DB proxies use.
///
/// Returns the address tenants should connect to, for injection into `DB_HOST`
/// / `DB_PORT`.
async fn start_per_site_wire(
    sqlite_config: &ephpm_config::SqliteConfig,
    auth: &site_wire_auth::SiteWireAuth,
    // From `[db.analysis] log_failed_sql` (off by default). Covers both per-site
    // single-node and per-site clustered mode (both reach the wire through this
    // one listener). When set, litewire logs the raw failing SQL (truncated) at
    // WARN — see the config doc comment.
    log_failed_sql: bool,
    handles: &mut Vec<tokio::task::JoinHandle<()>>,
) -> anyhow::Result<String> {
    let proxy = &sqlite_config.proxy;

    // Validate before spawning. `LiteWire::mysql` does `addr.parse().ok()`, so
    // a typo becomes a listener that never exists and a "no frontends
    // configured" error buried in a detached task.
    // In multi-site mode this is the endpoint every tenant's pdo_mysql connects
    // to; the other frontends are not started (below), so only it is probed.
    probe_sqlite_listeners(&[("[db.sqlite.proxy] mysql_listen", &proxy.mysql_listen)])
        .await
        .context("cannot start the multi-tenant MySQL wire listener")?;

    if proxy.hrana_listen.is_some() || proxy.postgres_listen.is_some() || proxy.tds_listen.is_some()
    {
        tracing::warn!(
            "[db.sqlite.proxy] hrana/postgres/tds listeners are configured but NOT started in \
             multi-site mode: only the MySQL frontend can bind a database per connection, so the \
             others would serve one shared database to every tenant. Only mysql_listen is served."
        );
    }

    let mut builder = litewire::LiteWire::with_authenticator(auth.as_authenticator());
    if log_failed_sql {
        builder = builder.log_failed_sql(true);
    }
    builder = builder.mysql(&proxy.mysql_listen);

    if proxy.max_connections > 0 {
        builder = builder.max_connections(proxy.max_connections);
    }

    tracing::info!(
        listen = %proxy.mysql_listen,
        // A global cap, not a per-tenant one: see the `site_wire_auth` docs on
        // noisy neighbours.
        max_connections = proxy.max_connections,
        "per-site database mode: MySQL wire listener enabled with per-site credentials. Each \
         virtual host connects with DB_USER = its own hostname and the DB_PASSWORD injected into \
         its requests, and reaches ONLY its own database."
    );

    handles.push(tokio::spawn(async move {
        match builder.serve().await {
            Ok(()) => tracing::info!("litewire (per-site) stopped"),
            Err(e) => tracing::error!("litewire (per-site) error: {e:#}"),
        }
    }));

    Ok(proxy.mysql_listen.clone())
}

/// Every wire frontend `[db.sqlite.proxy]` configures for the shared-backend
/// (single-node / whole-database clustered) paths, as `(config key, address)`
/// pairs: `mysql_listen` always, plus each optional frontend that is set.
pub(crate) fn sqlite_frontend_addrs(
    proxy: &ephpm_config::SqliteProxyConfig,
) -> Vec<(&'static str, &str)> {
    let mut addrs = vec![("[db.sqlite.proxy] mysql_listen", proxy.mysql_listen.as_str())];
    for (key, addr) in [
        ("[db.sqlite.proxy] hrana_listen", &proxy.hrana_listen),
        ("[db.sqlite.proxy] postgres_listen", &proxy.postgres_listen),
        ("[db.sqlite.proxy] tds_listen", &proxy.tds_listen),
    ] {
        if let Some(addr) = addr {
            addrs.push((key, addr.as_str()));
        }
    }
    addrs
}

/// Parse and probe-bind the embedded database's wire listeners, so a listener
/// that cannot exist fails **startup** with an error naming its key and
/// address.
///
/// # Why a probe
///
/// litewire's builder takes addresses as strings and binds inside
/// `LiteWire::serve()`, which ePHPm runs in a spawned task. Without this, an
/// unparseable address is silently dropped (`addr.parse().ok()` — no frontend
/// at all), and a port already in use surfaces only as one ERROR line from that
/// detached task while the server keeps serving HTTP with no database behind
/// `pdo_mysql`: every query fails with connection-refused at runtime, and every
/// health check is green. Refusing to start is the same contract the DB proxies
/// (`[db.mysql]` / `[db.postgres]`) already have.
///
/// All probe sockets are held until every address has bound, so two frontends
/// configured on the same address are caught too. They are then dropped and
/// litewire binds the addresses for real a moment later. The window between
/// the two is a race in theory, but the failure this catches — a port owned by
/// another process (or another ePHPm) for the whole run — is not.
///
/// # Errors
///
/// Fails on the first address that does not parse as a socket address or
/// cannot be bound.
pub(crate) async fn probe_sqlite_listeners(frontends: &[(&str, &str)]) -> anyhow::Result<()> {
    let mut held = Vec::with_capacity(frontends.len());
    for &(key, addr) in frontends {
        let sock: std::net::SocketAddr = addr
            .parse()
            .with_context(|| format!("{key} is not a valid socket address: {addr:?}"))?;
        let listener = TcpListener::bind(sock).await.with_context(|| {
            format!(
                "failed to bind the embedded database listener {key} on {sock} — is another \
                 process (or another ephpm instance) already listening there?"
            )
        })?;
        held.push(listener);
    }
    drop(held);
    Ok(())
}

/// Start single-node SQLite via the in-process Turso engine.
///
/// As of v0.7.0 Turso is the only embedded SQLite-family engine
/// (`validate_sqlite_engine` rejects any other value upstream). Turso is a
/// factory — one `turso::Database` per file, a `turso::Connection` per
/// session — so there is no `sqlite3_open`-per-connect cost and no
/// handle-reuse pool to tune.
///
/// # Errors
///
/// Fails if a wire listener cannot be bound (see [`probe_sqlite_listeners`])
/// or the database file cannot be opened.
async fn start_single_node_sqlite(
    sqlite_config: &ephpm_config::SqliteConfig,
    query_stats: &ephpm_query_stats::QueryStats,
    // From `[db.analysis] log_failed_sql` (off by default), forwarded to the
    // litewire wire frontend.
    log_failed_sql: bool,
    handles: &mut Vec<tokio::task::JoinHandle<()>>,
    shared_wire: &wire_auth::SharedWireAuth,
) -> anyhow::Result<()> {
    probe_sqlite_listeners(&sqlite_frontend_addrs(&sqlite_config.proxy))
        .await
        .context("cannot start the embedded database's wire listeners")?;
    let db_path = &sqlite_config.path;
    wal_gate::log_active();
    let backend = wal_gate::builder_with_gate(litewire::Turso::builder(db_path))
        .build()
        .await
        .with_context(|| format!("failed to open database with Turso engine: {db_path}"))?;
    tracing::info!(
        path = %db_path,
        engine = "turso",
        "opened embedded database (single-node, Turso engine)"
    );
    // Held as a concrete `Arc` first so the WAL-gate sampler can read the
    // factory's counters through the decorator; the same allocation is then
    // erased for litewire and the PHP bridge.
    let tracked = Arc::new(tracked_backend::TrackedBackend::new(backend, query_stats.clone()));
    wal_gate::DatabaseProbe::register(wal_gate::DEFAULT_SITE_LABEL, db_path, &tracked);
    // One database, one node, one lock namespace: MySQL named locks
    // (`GET_LOCK()` & co.) exclude across every connection to this database —
    // wire and bridge alike — and die with the connection that holds them.
    let scoped = user_locks::scope_shared(tracked as litewire::backend::SharedBackend);
    spawn_single_node_litewire(
        sqlite_config,
        share_backend_with_php(scoped),
        log_failed_sql,
        handles,
        shared_wire,
    )?;
    Ok(())
}

/// Erase `backend` behind an `Arc`, register that same instance as the
/// target of the PHP native `ephpm_db_*` functions, and return a
/// forwarding wrapper for the litewire builder.
///
/// This is how wire clients and in-process PHP bridge sessions come to
/// share ONE backend object — including the [`tracked_backend::TrackedBackend`]
/// wrapper passed in by every SQLite startup path, so bridge queries land
/// in query-stats exactly like wire queries. Called only from the
/// `[db.sqlite]` startup paths; when none of them runs, the bridge stays
/// unregistered and `ephpm_db_*` throws a clean PHP exception.
///
/// Must be called from within the server's tokio runtime (it pins
/// [`tokio::runtime::Handle::current`] for the bridge's sync-to-async
/// boundary).
pub(crate) fn share_backend_with_php(backend: impl litewire::backend::Backend) -> PhpSharedBackend {
    share_shared_backend_with_php(std::sync::Arc::new(backend))
}

/// [`share_backend_with_php`] for a backend the caller already holds in an
/// `Arc` — so it can keep a concrete handle for observability (the WAL-gate
/// sampler) while litewire and the bridge share that same allocation.
pub(crate) fn share_shared_backend_with_php(
    shared: std::sync::Arc<impl litewire::backend::Backend + 'static>,
) -> PhpSharedBackend {
    let shared: litewire::backend::SharedBackend = shared;
    ephpm_php::PhpRuntime::set_db_backend(
        std::sync::Arc::clone(&shared),
        tokio::runtime::Handle::current(),
    );
    PhpSharedBackend(shared)
}

/// Forwarding wrapper handing an already-erased [`litewire::backend::SharedBackend`]
/// back to `LiteWire::new`, which insists on taking `impl Backend` by value.
/// The default `query`/`execute` convenience methods route through
/// `connect()`, whose returned connections carry the stats wrapper.
pub(crate) struct PhpSharedBackend(litewire::backend::SharedBackend);

#[async_trait::async_trait]
impl litewire::backend::Backend for PhpSharedBackend {
    async fn connect(
        &self,
    ) -> Result<Box<dyn litewire::backend::BackendConn>, litewire::backend::BackendError> {
        self.0.connect().await
    }
}

/// Wire the configured frontends onto a litewire builder and spawn it.
///
/// # Errors
///
/// Fails closed when authentication is required (`[db.wire_auth]`, the default)
/// and a Hrana/PostgreSQL/TDS frontend is also configured: litewire can
/// authenticate only its MySQL frontend, so there is no way to serve the
/// others behind the shared credential. The operator removes those frontends
/// or opts out with `allow_insecure_no_auth = true`.
fn spawn_single_node_litewire(
    sqlite_config: &ephpm_config::SqliteConfig,
    backend: impl litewire::backend::Backend,
    // From `[db.analysis] log_failed_sql` (off by default). When set, litewire
    // logs the raw failing SQL (truncated) at WARN — see the config doc comment.
    log_failed_sql: bool,
    handles: &mut Vec<tokio::task::JoinHandle<()>>,
    shared_wire: &wire_auth::SharedWireAuth,
) -> anyhow::Result<()> {
    let proxy = &sqlite_config.proxy;

    // Authenticated: MySQL frontend only (litewire refuses the others under an
    // authenticator). Build with_authenticator, binding this one backend to
    // every connection that proves the shared credential.
    if shared_wire.is_required() {
        reject_unauthenticatable_sqlite_frontends(proxy, "single-node")?;
        let shared = std::sync::Arc::new(backend) as litewire::backend::SharedBackend;
        let authenticator =
            shared_wire.authenticator(shared).expect("is_required() => authenticator() is Some");
        let mut builder = litewire::LiteWire::with_authenticator(authenticator);
        if log_failed_sql {
            builder = builder.log_failed_sql(true);
        }
        builder = builder.mysql(&proxy.mysql_listen);
        if proxy.max_connections > 0 {
            builder = builder.max_connections(proxy.max_connections);
        }
        tracing::info!(
            listen = %proxy.mysql_listen,
            "SQLite MySQL wire protocol enabled (authenticated; clients present the shared \
             [db.wire_auth] credential, injected into PHP's $_SERVER)"
        );
        handles.push(tokio::spawn(async move {
            match builder.serve().await {
                Ok(()) => tracing::info!("litewire stopped"),
                Err(e) => tracing::error!("litewire error: {e:#}"),
            }
        }));
        return Ok(());
    }

    // Opt-out (`allow_insecure_no_auth = true`): the historical shape — one
    // fixed backend served to every client on every configured frontend, with
    // no credential. The loud WARN was already emitted at resolution.
    let mut builder = litewire::LiteWire::new(backend);
    if log_failed_sql {
        builder = builder.log_failed_sql(true);
    }
    builder = builder.mysql(&proxy.mysql_listen);
    tracing::info!(
        listen = %proxy.mysql_listen,
        "SQLite MySQL wire protocol enabled (UNAUTHENTICATED — allow_insecure_no_auth)"
    );

    if let Some(ref hrana_addr) = proxy.hrana_listen {
        builder = builder.hrana(hrana_addr);
        tracing::info!(listen = %hrana_addr, "SQLite Hrana HTTP API enabled");
    }

    if let Some(ref pg_addr) = proxy.postgres_listen {
        builder = builder.postgres(pg_addr);
        tracing::info!(listen = %pg_addr, "SQLite PostgreSQL wire protocol enabled");
    }

    if let Some(ref tds_addr) = proxy.tds_listen {
        builder = builder.tds(tds_addr);
        tracing::info!(listen = %tds_addr, "SQLite TDS wire protocol enabled");
    }

    if proxy.max_connections > 0 {
        builder = builder.max_connections(proxy.max_connections);
        tracing::info!(
            max_connections = proxy.max_connections,
            "SQLite wire frontends: connection cap enabled"
        );
    }

    handles.push(tokio::spawn(async move {
        match builder.serve().await {
            Ok(()) => tracing::info!("litewire stopped"),
            Err(e) => tracing::error!("litewire error: {e:#}"),
        }
    }));
    Ok(())
}

/// Fail startup if an unauthenticatable wire frontend (Hrana / PostgreSQL /
/// TDS) is configured while authentication is required.
///
/// litewire's per-connection authenticator binds only the MySQL frontend;
/// starting it with any of the others configured is refused by litewire
/// anyway, so this catches it early with an actionable message naming the
/// opt-out. `mode` is a short label for the log ("single-node" / "clustered").
pub(crate) fn reject_unauthenticatable_sqlite_frontends(
    proxy: &ephpm_config::SqliteProxyConfig,
    mode: &str,
) -> anyhow::Result<()> {
    let mut extra = Vec::new();
    if proxy.hrana_listen.is_some() {
        extra.push("hrana_listen");
    }
    if proxy.postgres_listen.is_some() {
        extra.push("postgres_listen");
    }
    if proxy.tds_listen.is_some() {
        extra.push("tds_listen");
    }
    anyhow::ensure!(
        extra.is_empty(),
        "[db.sqlite.proxy] {frontends} cannot be authenticated: litewire authenticates only the \
         MySQL frontend, so the shared [db.wire_auth] credential cannot gate them ({mode} mode). \
         Remove {frontends}, or set [db.wire_auth] allow_insecure_no_auth = true to serve every \
         frontend WITHOUT authentication.",
        frontends = extra.join(" / "),
    );
    Ok(())
}

/// Parse a memory size string (e.g. "256MB", "1GB") to bytes.
fn parse_memory_size(s: &str) -> anyhow::Result<usize> {
    let s = s.trim().to_uppercase();

    let (num_str, multiplier) = if s.ends_with("MB") {
        (&s[..s.len() - 2], 1024 * 1024)
    } else if s.ends_with("GB") {
        (&s[..s.len() - 2], 1024 * 1024 * 1024)
    } else if s.ends_with("KB") {
        (&s[..s.len() - 2], 1024)
    } else {
        (s.as_str(), 1)
    };

    let num: usize = num_str.trim().parse().with_context(|| format!("invalid memory size: {s}"))?;
    Ok(num.saturating_mul(multiplier))
}

/// Parse a duration string (e.g. "30s", "5m", "1h") to `std::time::Duration`.
fn parse_duration(s: &str) -> anyhow::Result<std::time::Duration> {
    ephpm_db::duration::parse_duration(s).map_err(|e| anyhow::anyhow!("{e}"))
}

#[cfg(test)]
mod lib_tests {
    use super::*;

    /// The cluster rate-limit warning must point at a published page that
    /// exists (it used to name a repo source path), and its section anchor
    /// must exist: `## In a cluster` renders as `#in-a-cluster`.
    #[test]
    fn cluster_ratelimit_warning_links_to_the_real_reference_section() {
        assert!(
            CLUSTER_RATELIMIT_WARNING
                .contains("https://ephpm.dev/reference/middleware/ratelimit/#in-a-cluster"),
            "{CLUSTER_RATELIMIT_WARNING}"
        );
        // Since #416 INCR replicates; the warning must not claim otherwise.
        let lower = CLUSTER_RATELIMIT_WARNING.to_ascii_lowercase();
        assert!(!lower.contains("per node"), "{CLUSTER_RATELIMIT_WARNING}");
        assert!(!lower.contains("not yet replicated"), "{CLUSTER_RATELIMIT_WARNING}");
        let page = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../site/content/reference/middleware/ratelimit.md"
        ))
        .expect("the page the warning links to exists");
        assert!(
            page.lines().any(|line| line.trim() == "## In a cluster"),
            "the page must keep the section the warning's anchor names"
        );
    }

    /// `share_backend_with_php` must register the erased backend with the
    /// PHP bridge AND hand back a wrapper whose `connect()` reaches the
    /// same instance. Runs in stub mode — the bridge core is stub-safe.
    #[tokio::test]
    async fn share_backend_with_php_registers_and_forwards() {
        // Turso is the only embedded engine as of v0.7.0; open one on a
        // temp file (rusqlite's in-memory backend is no longer linked).
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("share.db");
        let backend = litewire::Turso::open(db_path.to_str().expect("utf-8 path"))
            .await
            .expect("open turso backend");
        let wrapper = share_backend_with_php(backend);
        assert!(ephpm_php::db_bridge::is_configured());

        // The wrapper still opens working sessions for the wire frontends.
        use litewire::backend::Backend as _;
        let conn = wrapper.connect().await.expect("connect through wrapper");
        conn.execute("CREATE TABLE t (id INTEGER PRIMARY KEY)", &[])
            .await
            .expect("execute through wrapper");
    }

    // ── Main-listener role when a separate TLS listener is configured ───
    //
    // `[server.tls] listen` documents: "server.listen serves HTTP and this
    // address serves HTTPS". These tests pin that contract at
    // `dispatch_main_connection` itself, over a real socket, by inspecting
    // the first bytes the server writes back to a plaintext GET. The two
    // answers are unambiguous on the wire: an HTTP response begins
    // `HTTP/1.1`, whereas a TLS record begins with a content-type byte
    // (0x16 handshake, 0x15 alert). The live bug was diagnosed exactly this
    // way — `nc` to the plain port returned `15 03 03 00 02 02 32`.

    /// A router serving one static file out of a temp document root.
    fn dispatch_test_router(docroot: &std::path::Path) -> Arc<Router> {
        let config = ephpm_config::Config {
            server: ephpm_config::ServerConfig {
                listen: "127.0.0.1:0".to_owned(),
                document_root: docroot.to_path_buf(),
                index_files: vec!["index.html".to_owned()],
                ..ephpm_config::ServerConfig::default()
            },
            php: test_php_config(),
            db: ephpm_config::DbConfig::default(),
            kv: ephpm_config::KvConfig::default(),
            cluster: ephpm_config::ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };
        let store = ephpm_kv::store::Store::new(ephpm_kv::store::StoreConfig::default());
        Arc::new(Router::new(&config, store, None, None, None, None, None))
    }

    /// PHP config for router-building tests in this module. Same treatment as
    /// `router::tests::test_php_config`: pin `concurrency = 2` so each test
    /// router spins two pool threads instead of a host-derived count
    /// (`clamp(host_cpus, 2, 32)`, at 8 MiB stack each), and run the
    /// idempotent stub `PhpRuntime::init()` first so those threads register
    /// with TSRM instead of failing registration and respawn-looping on the
    /// boot-failure backoff (nothing else in this test binary calls `init()`).
    /// The pool threads clone the pool `Arc` and are only retired by
    /// `drain()`, so keeping them few and parked matters.
    fn test_php_config() -> ephpm_config::PhpConfig {
        ephpm_php::PhpRuntime::init().expect("stub runtime init");
        ephpm_config::PhpConfig { concurrency: 2, ..ephpm_config::PhpConfig::default() }
    }

    /// Manual TLS over a freshly generated self-signed cert.
    fn dispatch_test_manual_tls(dir: &std::path::Path) -> TlsMode {
        tls::tests_support::init_crypto();
        let (cert, key) = tls::tests_support::generate_ec_cert(dir);
        TlsMode::Manual(tls::build_tls_acceptor(&cert, &key).expect("build acceptor"))
    }

    /// ACME TLS mode over the same cert material, so the tests cover the
    /// `TlsMode::Acme` arm too — the original bug hit both.
    fn dispatch_test_acme_tls(dir: &std::path::Path) -> TlsMode {
        tls::tests_support::init_crypto();
        let (cert, key) = tls::tests_support::generate_ec_cert(dir);
        let alpn = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        let build =
            || Arc::new(tls::build_server_config(&cert, &key, &alpn).expect("build server config"));
        TlsMode::Acme { challenge_config: build(), default_config: build() }
    }

    /// Send a plaintext `GET /` through `dispatch_main_connection` and
    /// return the first bytes written back.
    async fn plaintext_probe(
        tls_mode: TlsMode,
        has_tls_listener: bool,
        redirect_http: bool,
    ) -> Vec<u8> {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("index.html"), "hello").expect("write index");
        let router = dispatch_test_router(dir.path());

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind probe listener");
        let addr = listener.local_addr().expect("probe local addr");
        let in_flight = Arc::new(AtomicUsize::new(0));

        let server = tokio::spawn(async move {
            let (stream, remote) = listener.accept().await.expect("accept probe connection");
            dispatch_main_connection(
                stream,
                remote,
                &tls_mode,
                has_tls_listener,
                redirect_http,
                ConnSettings {
                    header_read_timeout: Duration::from_secs(5),
                    max_header_size: 16 * 1024,
                    idle_timeout: Duration::from_secs(5),
                    shutdown: tokio_util::sync::CancellationToken::new(),
                },
                &router,
                None,
                &in_flight,
            );
            // `dispatch_main_connection` spawns the connection task with its
            // own clones, so this task has nothing left to hold.
        });

        let mut client = tokio::net::TcpStream::connect(addr).await.expect("connect to probe");
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .expect("write plaintext request");

        let mut buf = vec![0u8; 512];
        let read = tokio::time::timeout(Duration::from_secs(10), client.read(&mut buf))
            .await
            .expect("probe read timed out")
            .expect("probe read failed");
        buf.truncate(read);
        server.await.expect("probe server task");
        buf
    }

    /// Render the probe bytes for an assertion message: a TLS record is not
    /// printable, so show the leading bytes in hex as well.
    fn probe_debug(bytes: &[u8]) -> String {
        let head: Vec<String> = bytes.iter().take(8).map(|b| format!("{b:02x}")).collect();
        format!("{:?} (first bytes: {})", String::from_utf8_lossy(bytes), head.join(" "))
    }

    /// The regression: `[server] listen` plus `[server.tls] listen` with
    /// `redirect_http` unset (its default, `false`) must leave the main
    /// listener speaking plain HTTP. It used to fall through to the
    /// `tls_mode` match and TLS-wrap the plain listener, so every
    /// plain-HTTP client — including load-balancer health checks — got a
    /// TLS alert and a failed connection.
    #[tokio::test]
    async fn main_listener_serves_plain_http_when_tls_listener_is_configured() {
        let dir = tempfile::tempdir().expect("cert dir");
        let got = plaintext_probe(dispatch_test_manual_tls(dir.path()), true, false).await;
        assert!(
            got.starts_with(b"HTTP/1.1 "),
            "main listener must answer plain HTTP, got {}",
            probe_debug(&got)
        );
        assert_ne!(
            got.first(),
            Some(&0x15),
            "main listener wrote a TLS alert record instead of HTTP: {}",
            probe_debug(&got)
        );
        assert_ne!(
            got.first(),
            Some(&0x16),
            "main listener wrote a TLS handshake record instead of HTTP: {}",
            probe_debug(&got)
        );
    }

    /// Same contract in ACME mode: the bug was in the shared fall-through,
    /// so both `TlsMode` variants have to be pinned.
    #[tokio::test]
    async fn acme_main_listener_serves_plain_http_when_tls_listener_is_configured() {
        let dir = tempfile::tempdir().expect("cert dir");
        let got = plaintext_probe(dispatch_test_acme_tls(dir.path()), true, false).await;
        assert!(
            got.starts_with(b"HTTP/1.1 "),
            "ACME main listener must answer plain HTTP, got {}",
            probe_debug(&got)
        );
    }

    /// `redirect_http` keeps its only job: it decides what the plain-HTTP
    /// listener *says*, not whether it is plain HTTP.
    #[tokio::test]
    async fn main_listener_redirects_when_redirect_http_is_enabled() {
        let dir = tempfile::tempdir().expect("cert dir");
        let got = plaintext_probe(dispatch_test_manual_tls(dir.path()), true, true).await;
        assert!(
            got.starts_with(b"HTTP/1.1 301"),
            "redirect_http must 301 to HTTPS, got {}",
            probe_debug(&got)
        );
    }

    /// The other half of the contract, so the fix cannot regress into
    /// "never terminate TLS on the main listener": with no separate TLS
    /// listener, `server.listen` *is* the HTTPS listener, and a plaintext
    /// GET must not be answered with HTTP.
    #[tokio::test]
    async fn main_listener_terminates_tls_when_it_is_the_only_listener() {
        let dir = tempfile::tempdir().expect("cert dir");
        let got = plaintext_probe(dispatch_test_manual_tls(dir.path()), false, false).await;
        assert!(
            !got.starts_with(b"HTTP/"),
            "sole listener must terminate TLS, not answer plain HTTP: {}",
            probe_debug(&got)
        );
    }

    #[test]
    fn validate_sqlite_engine_accepts_turso() {
        assert!(validate_sqlite_engine("turso").is_ok());
    }

    #[test]
    fn validate_sqlite_engine_rejects_legacy_values_with_migration_message() {
        for legacy in ["sqlite", "rusqlite"] {
            let err = validate_sqlite_engine(legacy).expect_err("legacy engine must be rejected");
            let msg = err.to_string();
            assert!(msg.contains("removed in v0.7.0"), "message should flag removal: {msg}");
            assert!(msg.contains("turso"), "message should point at turso: {msg}");
        }
    }

    #[test]
    fn validate_sqlite_engine_rejects_unknown_value() {
        assert!(validate_sqlite_engine("postgres").is_err());
    }

    #[test]
    fn parse_memory_size_megabytes() {
        assert_eq!(parse_memory_size("256MB").unwrap(), 256 * 1024 * 1024);
    }

    #[test]
    fn parse_memory_size_gigabytes() {
        assert_eq!(parse_memory_size("1GB").unwrap(), 1024 * 1024 * 1024);
    }

    #[test]
    fn parse_memory_size_kilobytes() {
        assert_eq!(parse_memory_size("512KB").unwrap(), 512 * 1024);
    }

    #[test]
    fn parse_memory_size_bytes_no_suffix() {
        assert_eq!(parse_memory_size("1024").unwrap(), 1024);
    }

    #[test]
    fn parse_memory_size_lowercase() {
        assert_eq!(parse_memory_size("256mb").unwrap(), 256 * 1024 * 1024);
    }

    #[test]
    fn parse_memory_size_with_whitespace() {
        assert_eq!(parse_memory_size(" 256MB ").unwrap(), 256 * 1024 * 1024);
    }

    #[test]
    fn parse_memory_size_invalid() {
        assert!(parse_memory_size("notanumber").is_err());
    }

    #[test]
    fn parse_memory_size_zero() {
        assert_eq!(parse_memory_size("0").unwrap(), 0);
    }

    #[test]
    fn db_listen_exposure_allows_loopback() {
        assert!(db_listen_exposure("127.0.0.1:3306").is_none());
        assert!(db_listen_exposure("127.0.0.2:3306").is_none());
        assert!(db_listen_exposure("[::1]:3306").is_none());
        assert!(db_listen_exposure(" 127.0.0.1:3306 ").is_none());
    }

    #[test]
    fn db_listen_exposure_flags_wildcard_and_routable() {
        assert_eq!(db_listen_exposure("0.0.0.0:3306"), Some("all network interfaces"));
        assert_eq!(db_listen_exposure("[::]:3306"), Some("all network interfaces"));
        assert_eq!(db_listen_exposure("10.0.0.5:3306"), Some("a non-loopback address"));
        assert_eq!(db_listen_exposure("203.0.113.7:5432"), Some("a non-loopback address"));
    }

    #[test]
    fn db_listen_exposure_skips_addresses_it_cannot_classify() {
        // Hostnames would need a DNS lookup to classify; warning on a
        // guess would be worse than staying quiet.
        assert!(db_listen_exposure("localhost:3306").is_none());
        assert!(db_listen_exposure("db.internal:3306").is_none());
        assert!(db_listen_exposure("").is_none());
    }

    fn make_sqlite_config(role: &str) -> ephpm_config::SqliteConfig {
        ephpm_config::SqliteConfig {
            path: "test.db".into(),
            dir: None,
            max_open_dbs: 256,
            engine: "turso".into(),
            proxy: ephpm_config::SqliteProxyConfig::default(),
            sqld: None,
            replication: ephpm_config::ReplicationConfig {
                role: role.into(),
                primary_grpc_url: String::new(),
                ..ephpm_config::ReplicationConfig::default()
            },
            backup: ephpm_config::DbBackupConfig::default(),
        }
    }

    /// Load a `Config` from inline TOML (for the wire-auth injection tests).
    fn cfg_from(toml: &str) -> Config {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("ephpm.toml");
        std::fs::write(&path, toml).expect("write config");
        Config::load(&path).expect("load config")
    }

    fn env_get<'a>(vars: &'a [(String, String)], k: &str) -> Option<&'a str> {
        vars.iter().find(|(key, _)| key == k).map(|(_, v)| v.as_str())
    }

    // ── finding F4: shared wire-listener authentication ──────────────────

    #[test]
    fn shared_wire_present_only_for_shared_listener_modes() {
        // [db.mysql] proxy → shared listener.
        assert!(shared_db_wire_present(
            &cfg_from("[db.mysql]\nurl = \"mysql://u:p@127.0.0.1:3306/d\"\n"),
            false
        ));
        // single-node [db.sqlite] → shared listener.
        assert!(shared_db_wire_present(&cfg_from("[db.sqlite]\npath = \"app.db\"\n"), false));
        // per-site [db.sqlite] (sites_dir + dir) → NOT shared (own per-vhost creds).
        assert!(!shared_db_wire_present(
            &cfg_from("[server]\nsites_dir = \"/srv/sites\"\n[db.sqlite]\ndir = \"/srv/dbs\"\n"),
            false
        ));
        // No database → nothing to gate.
        assert!(!shared_db_wire_present(&cfg_from(""), false));
    }

    // ── F-SSRF-1 review F-NEW-1: every bound SQL listener is an infra port ──

    #[test]
    fn infra_ports_cover_every_bound_sql_listener() {
        // [db.mysql] proxy on the default 3306 — the signature regression: a
        // sites_dir + [db.mysql] node must keep pdo_mysql to 127.0.0.1:3306.
        let cfg = cfg_from(
            "[server]\nsites_dir = \"/srv/sites\"\n[db.mysql]\nurl = \"mysql://u:p@db:3306/d\"\n",
        );
        assert!(
            tenant_infra_ports(&cfg, false, None).contains(&3306),
            "[db.mysql] listener 3306 must be an infra port"
        );

        // [db.mysql] with a custom listen port.
        let cfg =
            cfg_from("[db.mysql]\nurl = \"mysql://u:p@db:3306/d\"\nlisten = \"127.0.0.1:3310\"\n");
        assert!(tenant_infra_ports(&cfg, false, None).contains(&3310));

        // [db.postgres] proxy on the default 5432 (shared_db_wire_present omits
        // postgres, but the listener still binds — it must be an infra port).
        let cfg = cfg_from("[db.postgres]\nurl = \"postgres://u:p@db:5432/d\"\n");
        assert!(
            tenant_infra_ports(&cfg, false, None).contains(&5432),
            "[db.postgres] listener 5432 must be an infra port"
        );

        // Shared single-node [db.sqlite]: the proxy mysql_listen binds.
        let cfg = cfg_from(
            "[db.sqlite]\npath = \"app.db\"\n[db.sqlite.proxy]\nmysql_listen = \"127.0.0.1:3399\"\n",
        );
        assert!(tenant_infra_ports(&cfg, false, None).contains(&3399));

        // Whole-database clustered [db.sqlite] (cluster_enabled): still shared,
        // proxy mysql_listen binds.
        let cfg = cfg_from(
            "[cluster]\nenabled = true\n[db.sqlite]\npath = \"app.db\"\n[db.sqlite.proxy]\nmysql_listen = \"127.0.0.1:3401\"\n",
        );
        assert!(
            tenant_infra_ports(&cfg, true, None).contains(&3401),
            "whole-DB clustered sqlite listener must be an infra port"
        );

        // Per-site [db.sqlite]: no SHARED listener binds; the per-site wire
        // listener (passed in) is the infra port instead.
        let cfg =
            cfg_from("[server]\nsites_dir = \"/srv/sites\"\n[db.sqlite]\ndir = \"/srv/dbs\"\n");
        let ports = tenant_infra_ports(&cfg, false, Some("127.0.0.1:3306"));
        assert!(ports.contains(&3306), "per-site wire listener must be an infra port");

        // KV RESP listener is always included when enabled.
        let cfg = cfg_from("[kv.redis_compat]\nenabled = true\nlisten = \"127.0.0.1:6380\"\n");
        assert!(tenant_infra_ports(&cfg, false, None).contains(&6380));
    }

    #[test]
    fn shared_db_env_injects_credential_for_single_node_sqlite() {
        let config = cfg_from(
            "[db.sqlite]\npath = \"app.db\"\n[db.sqlite.proxy]\nmysql_listen = \"127.0.0.1:3399\"\n",
        );
        let wire = wire_auth::SharedWireAuth::Required(std::sync::Arc::from("tok"));
        let vars = build_shared_db_env_vars(&config, &wire, false)
            .expect("single-node sqlite must inject DB_*");
        assert_eq!(env_get(&vars, "DB_HOST"), Some("127.0.0.1"));
        assert_eq!(env_get(&vars, "DB_PORT"), Some("3399"));
        assert_eq!(env_get(&vars, "DB_USER"), Some(wire_auth::WIRE_USERNAME));
        assert_eq!(env_get(&vars, "DB_PASSWORD"), Some("tok"));
        assert_eq!(env_get(&vars, "DB_CONNECTION"), Some("mysql"));
    }

    #[test]
    fn shared_db_env_overrides_mysql_proxy_password() {
        // The injected credential for [db.mysql] is the wire credential, NOT
        // the backend URL's password — PHP authenticates to the proxy now.
        let config = cfg_from("[db.mysql]\nurl = \"mysql://root:backendpw@127.0.0.1:3306/shop\"\n");
        let wire = wire_auth::SharedWireAuth::Required(std::sync::Arc::from("wiretok"));
        let vars = build_shared_db_env_vars(&config, &wire, false).expect("mysql proxy injects");
        assert_eq!(env_get(&vars, "DB_PASSWORD"), Some("wiretok"));
        assert_eq!(env_get(&vars, "DB_NAME"), Some("shop"), "db name stays the backend's");
        assert!(
            !vars.iter().any(|(_, v)| v.contains("backendpw")),
            "the backend password must not leak into the injected env"
        );
    }

    #[test]
    fn shared_db_env_is_none_when_auth_disabled() {
        let config = cfg_from("[db.sqlite]\npath = \"app.db\"\n");
        assert!(
            build_shared_db_env_vars(&config, &wire_auth::SharedWireAuth::Disabled, false)
                .is_none(),
            "opt-out leaves the router's config-derived injection untouched"
        );
    }

    #[test]
    fn clustered_sqlite_auto_without_cluster() {
        let config = make_sqlite_config("auto");
        assert!(!is_clustered_sqlite(&config, false));
    }

    #[test]
    fn clustered_sqlite_auto_with_cluster() {
        let config = make_sqlite_config("auto");
        assert!(is_clustered_sqlite(&config, true));
    }

    #[test]
    fn clustered_sqlite_explicit_primary() {
        let config = make_sqlite_config("primary");
        assert!(is_clustered_sqlite(&config, false));
        assert!(is_clustered_sqlite(&config, true));
    }

    #[test]
    fn clustered_sqlite_explicit_replica() {
        let config = make_sqlite_config("replica");
        assert!(is_clustered_sqlite(&config, false));
        assert!(is_clustered_sqlite(&config, true));
    }

    /// Full `Config` for the mode matrix: `[db.sqlite]` always present,
    /// `[server] sites_dir` / `[db.sqlite.replication] per_site` /
    /// `[cluster] enabled` toggled.
    fn make_mode_config(
        sites_dir: Option<&std::path::Path>,
        role: &str,
        per_site: bool,
        cluster_enabled: bool,
    ) -> Config {
        let mut sqlite = make_sqlite_config(role);
        sqlite.replication.per_site = per_site;
        Config {
            server: ephpm_config::ServerConfig {
                sites_dir: sites_dir.map(std::path::Path::to_path_buf),
                ..ephpm_config::ServerConfig::default()
            },
            cluster: ephpm_config::ClusterConfig {
                enabled: cluster_enabled,
                ..Config::default().cluster
            },
            db: ephpm_config::DbConfig {
                sqlite: Some(sqlite),
                ..ephpm_config::DbConfig::default()
            },
            ..Config::default()
        }
    }

    #[test]
    fn sqlite_mode_matrix_is_exclusive_and_preserves_the_pre_existing_modes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sites = Some(dir.path());

        /// The database mode a config resolves to. Exactly one holds, which is
        /// the property this test exists to pin.
        #[derive(Debug, PartialEq, Eq, Clone, Copy)]
        enum Mode {
            /// One database, no vhost dimension, no cluster.
            SingleNode,
            /// One database per vhost, no cluster (pre-existing).
            PerSiteSingleNode,
            /// One clustered database shared by every vhost (pre-existing).
            ClusteredSingleDb,
            /// One replicated database per vhost (the new opt-in).
            PerSiteClustered,
        }

        /// Resolve the mode via the **production** label function rather than
        /// a copy of its branch order.
        ///
        /// `sqlite_mode_label` is what `start_db_proxies` logs as the effective
        /// mode, so routing the matrix through it pins two things at once: that
        /// exactly one mode holds per config, and that the label an operator
        /// (or a benchmark gate) reads at startup names the mode that actually
        /// runs. A re-implementation here could agree with the matrix while
        /// disagreeing with the log, which is the failure this guards.
        fn resolve_mode(config: &Config, cluster: bool) -> Mode {
            match sqlite_mode_label(config, cluster) {
                "per-site-clustered" => Mode::PerSiteClustered,
                "clustered" => Mode::ClusteredSingleDb,
                "per-site" => Mode::PerSiteSingleNode,
                "single-node" => Mode::SingleNode,
                other => panic!("unknown [db.sqlite] mode label: {other:?}"),
            }
        }

        // (sites_dir, role, per_site, cluster) => resolved mode
        let cases: &[(bool, &str, bool, bool, Mode)] = &[
            // --- Pre-existing modes, which must be unchanged. ---
            // Plain single-node: no sites_dir, no cluster.
            (false, "auto", false, false, Mode::SingleNode),
            // Single-node per-site: sites_dir, no cluster.
            (true, "auto", false, false, Mode::PerSiteSingleNode),
            // Single-DB clustered, single-site.
            (false, "auto", false, true, Mode::ClusteredSingleDb),
            // Single-DB clustered + multi-site WITHOUT the opt-in: the shared
            // database (warns). This is the row the new mode must not steal.
            (true, "auto", false, true, Mode::ClusteredSingleDb),
            // Forced single-node (role neither auto/primary/replica) even with
            // clustering on: still the single-node per-site path.
            (true, "single", false, true, Mode::PerSiteSingleNode),
            // --- The new opt-in mode. ---
            (true, "auto", true, true, Mode::PerSiteClustered),
            (true, "primary", true, false, Mode::PerSiteClustered),
            // --- The opt-in is inert wherever it does not apply. ---
            // per_site with no cluster => plain single-node per-site.
            (true, "auto", true, false, Mode::PerSiteSingleNode),
            // per_site with no sites_dir => single-DB clustered, unchanged.
            (false, "auto", true, true, Mode::ClusteredSingleDb),
        ];

        for &(has_sites, role, per_site, cluster, want) in cases {
            let sites_dir = if has_sites { sites } else { None };
            let config = make_mode_config(sites_dir, role, per_site, cluster);
            let label =
                format!("sites_dir={has_sites} role={role} per_site={per_site} cluster={cluster}");
            assert_eq!(resolve_mode(&config, cluster), want, "resolved mode: {label}");

            // The two per-site predicates are mutually exclusive, so the
            // single-node per-site path can never be taken for a cluster.
            assert!(
                !(is_per_site_sqlite(&config, cluster) && is_per_site_clustered(&config, cluster)),
                "per-site single-node and per-site clustered must never both hold: {label}"
            );
            // And per-site clustered is a strict subset of clustered, which is
            // why `start_db_proxies` must test it first.
            let sqlite = config.db.sqlite.as_ref().expect("sqlite present");
            assert!(
                !is_per_site_clustered(&config, cluster) || is_clustered_sqlite(sqlite, cluster),
                "per-site clustered implies clustered: {label}"
            );
        }
    }

    #[test]
    fn per_site_wire_enabled_by_default() {
        let config = make_sqlite_config("single");
        assert!(
            per_site_wire_enabled(&config),
            "the per-site MySQL wire listener is bound by default"
        );
    }

    #[test]
    fn per_site_wire_disabled_when_toggled_off() {
        let mut config = make_sqlite_config("single");
        config.proxy.mysql_wire_enabled = false;
        assert!(
            !per_site_wire_enabled(&config),
            "mysql_wire_enabled = false must skip binding the wire frontend (bridge-only mode)"
        );
    }

    // ── KV service wiring ───────────────────────────────────────────────────

    #[test]
    fn kv_service_has_no_multi_tenant_store_without_sites_dir() {
        let config = Config::default();
        let (_store, multi_tenant, handle) = start_kv_service(&config).expect("start kv service");
        assert!(multi_tenant.is_none(), "single-site mode needs no per-vhost stores");
        assert!(handle.is_none(), "[kv.redis_compat] is off by default");
    }

    #[test]
    fn kv_service_site_stores_inherit_the_kv_config() {
        // Per-vhost stores are templated from the `[kv]` block, not
        // `StoreConfig::default()`. They previously ran on the hardcoded
        // 256 MiB / allkeys-lru / no-compression defaults no matter what the
        // operator configured.
        let dir = tempfile::tempdir().expect("tempdir");
        let config = Config {
            server: ephpm_config::ServerConfig {
                sites_dir: Some(dir.path().to_path_buf()),
                ..ephpm_config::ServerConfig::default()
            },
            kv: ephpm_config::KvConfig {
                memory_limit: "8MB".to_string(),
                ..ephpm_config::KvConfig::default()
            },
            ..Config::default()
        };

        let (default_store, multi_tenant, _handle) =
            start_kv_service(&config).expect("start kv service");
        let multi_tenant = multi_tenant.expect("sites_dir set, so a per-vhost store exists");

        assert_eq!(default_store.config().memory_limit, 8 * 1024 * 1024);
        assert_eq!(
            multi_tenant.get_site_store("blog.example.com").config().memory_limit,
            8 * 1024 * 1024,
            "site stores must inherit [kv] memory_limit"
        );
    }

    #[test]
    fn kv_service_multi_tenant_clone_shares_site_stores() {
        // The handle handed to the router and the one handed to the RESP
        // listener are clones of one instance, so a vhost resolves to the same
        // `Arc<Store>` on both paths. Two `MultiTenantStore::new` calls would
        // not — that was the split-keyspace bug.
        let dir = tempfile::tempdir().expect("tempdir");
        let config = Config {
            server: ephpm_config::ServerConfig {
                sites_dir: Some(dir.path().to_path_buf()),
                ..ephpm_config::ServerConfig::default()
            },
            ..Config::default()
        };

        let (_store, multi_tenant, _handle) = start_kv_service(&config).expect("start kv service");
        let router_side = multi_tenant.expect("sites_dir set, so a per-vhost store exists");
        let resp_side = router_side.clone();

        let a = router_side.get_site_store("blog.example.com");
        let b = resp_side.get_site_store("blog.example.com");
        assert!(Arc::ptr_eq(&a, &b), "PHP and RESP must share one store per vhost");
    }

    #[test]
    fn kv_service_expires_keys_without_the_resp_listener() {
        // The only reaper used to live inside the RESP listener, so on a node
        // with `[kv.redis_compat]` off (the default) expired keys were never
        // reclaimed — in the default store or any per-site store. Expired keys
        // are written and never read again, so only active expiry can remove
        // them; `len()` counts not-yet-reaped keys.
        let dir = tempfile::tempdir().expect("tempdir");
        let config = Config {
            server: ephpm_config::ServerConfig {
                sites_dir: Some(dir.path().to_path_buf()),
                ..ephpm_config::ServerConfig::default()
            },
            ..Config::default()
        };
        let (store, multi_tenant, handle) = start_kv_service(&config).expect("start kv service");
        assert!(handle.is_none(), "RESP listener is off");
        // Keep the registry alive: the expiry thread follows it weakly.
        let multi_tenant = multi_tenant.expect("sites_dir set");
        let site = multi_tenant.get_site_store("blog.example.com");
        for s in [&store, &site] {
            for i in 0..200 {
                assert!(s.set(format!("k{i}"), b"v".to_vec(), Some(Duration::from_millis(1))));
            }
        }
        let give_up = std::time::Instant::now() + Duration::from_secs(10);
        while store.len() + site.len() > 0 {
            assert!(
                std::time::Instant::now() < give_up,
                "expired keys not reclaimed: default={} site={}",
                store.len(),
                site.len()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Multi-tenant config with the RESP listener enabled, secret optional.
    fn kv_resp_config(sites_dir: Option<&std::path::Path>, secret: Option<&str>) -> Config {
        Config {
            server: ephpm_config::ServerConfig {
                sites_dir: sites_dir.map(std::path::Path::to_path_buf),
                ..ephpm_config::ServerConfig::default()
            },
            kv: ephpm_config::KvConfig {
                secret: secret.map(str::to_string),
                redis_compat: ephpm_config::KvRedisCompatConfig {
                    enabled: true,
                    // Ephemeral port so the Ok path doesn't fight for 6379.
                    listen: "127.0.0.1:0".to_string(),
                    ..ephpm_config::KvRedisCompatConfig::default()
                },
                ..ephpm_config::KvConfig::default()
            },
            ..Config::default()
        }
    }

    #[test]
    fn start_kv_service_refuses_multi_tenant_resp_without_secret() {
        // Defense in depth: even if `Config::validate` is bypassed (embedding,
        // tests), startup itself must fail closed rather than serve a shared
        // global store to every tenant. The bail is before any `tokio::spawn`,
        // so no runtime is needed here.
        let dir = tempfile::tempdir().expect("tempdir");
        let config = kv_resp_config(Some(dir.path()), None);
        // `KvService` (the Ok type) isn't `Debug`, so match rather than
        // `expect_err`.
        let err = match start_kv_service(&config) {
            Ok(_) => panic!("must refuse to start a multi-tenant RESP listener without a secret"),
            Err(e) => e,
        };
        let msg = format!("{err:#}");
        assert!(msg.contains("secret"), "error should point at [kv] secret: {msg}");
    }

    #[tokio::test]
    async fn start_kv_service_multi_tenant_resp_with_secret_starts() {
        // The secure config starts and returns a live RESP listener handle.
        let dir = tempfile::tempdir().expect("tempdir");
        let config = kv_resp_config(Some(dir.path()), Some("s3cret-value"));
        let (_store, multi_tenant, handle) =
            start_kv_service(&config).expect("secure multi-tenant config must start");
        assert!(multi_tenant.is_some(), "sites_dir set → per-vhost stores exist");
        let handle = handle.expect("RESP listener enabled → a listener task exists");
        handle.abort();
    }

    #[tokio::test]
    async fn start_kv_service_single_tenant_resp_without_secret_starts() {
        // Single-site is unaffected: the shared store is correct, no secret
        // required, RESP listener still starts.
        let config = kv_resp_config(None, None);
        let (_store, multi_tenant, handle) =
            start_kv_service(&config).expect("single-tenant RESP must keep working");
        assert!(multi_tenant.is_none(), "no sites_dir → no per-vhost stores");
        let handle = handle.expect("RESP listener enabled → a listener task exists");
        handle.abort();
    }

    #[test]
    fn start_kv_service_refuses_single_site_resp_with_secret_but_no_password() {
        // Regression: a single-site listener with `[kv] secret` and no
        // password demanded AUTH and then accepted any password. Defense in
        // depth behind `Config::validate` — startup itself must refuse.
        let config = kv_resp_config(None, Some("s3cret-value"));
        let err = match start_kv_service(&config) {
            Ok(_) => panic!("must refuse a single-site RESP listener with secret and no password"),
            Err(e) => e,
        };
        let msg = format!("{err:#}");
        assert!(msg.contains("[kv.redis_compat] password"), "should point at password: {msg}");
    }

    #[tokio::test]
    async fn start_kv_service_single_site_resp_with_secret_and_password_starts() {
        let mut config = kv_resp_config(None, Some("s3cret-value"));
        config.kv.redis_compat.password = Some("pw".to_string());
        let (_store, _mt, handle) =
            start_kv_service(&config).expect("a configured password protects the listener");
        handle.expect("RESP listener enabled → a listener task exists").abort();
    }

    // ── idle timeout ────────────────────────────────────────────────────────

    /// Minimal router serving `dir` with a static-only fallback (no PHP).
    /// `test_php_config()` (not the raw default) — see its doc: the pinned
    /// 2-thread pool + stub init keep router construction from spawning a
    /// host-derived thread count that respawn-loops without TSRM.
    fn idle_test_router(dir: &std::path::Path) -> Arc<Router> {
        let config = ephpm_config::Config {
            server: ephpm_config::ServerConfig {
                document_root: dir.to_path_buf(),
                fallback: vec!["$uri".to_string(), "=404".to_string()],
                ..ephpm_config::ServerConfig::default()
            },
            php: test_php_config(),
            db: ephpm_config::DbConfig::default(),
            kv: ephpm_config::KvConfig::default(),
            cluster: ephpm_config::ClusterConfig::default(),
            middleware: Vec::new(),
            opcache: ephpm_config::OpcacheConfig::default(),
            cron: ephpm_config::CronConfig::default(),
            source_path: None,
        };
        let store = ephpm_kv::store::Store::new(ephpm_kv::store::StoreConfig::default());
        Arc::new(Router::new(&config, store, None, None, None, None, None))
    }

    /// Bind a listener and serve exactly one connection with `settings`.
    async fn spawn_one_shot_server(settings: ConnSettings) -> SocketAddr {
        let dir = tempfile::tempdir().expect("tempdir");
        let router = idle_test_router(dir.path());
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        tokio::spawn(async move {
            // Keep the docroot alive for the connection's lifetime.
            let _dir = dir;
            let (stream, remote) = listener.accept().await.expect("accept");
            serve_connection(stream, router, remote, false, settings).await;
        });
        addr
    }

    #[tokio::test]
    async fn idle_timeout_closes_silent_connection() {
        use tokio::io::AsyncReadExt as _;

        let addr = spawn_one_shot_server(ConnSettings {
            header_read_timeout: Duration::from_secs(30),
            max_header_size: 8192,
            idle_timeout: Duration::from_secs(1),
            shutdown: tokio_util::sync::CancellationToken::new(),
        })
        .await;

        let mut client = TcpStream::connect(addr).await.expect("connect");
        let mut buf = [0u8; 32];
        // Send nothing — the server must close the connection shortly after
        // the 1s idle window (well before the 30s header-read timeout).
        let n = tokio::time::timeout(Duration::from_secs(5), client.read(&mut buf))
            .await
            .expect("server did not close idle connection within 5s")
            .expect("read after server-side close");
        assert_eq!(n, 0, "expected EOF from server-side close");
    }

    #[tokio::test]
    async fn idle_timeout_closes_keep_alive_connection_after_response() {
        use tokio::io::AsyncReadExt as _;

        let addr = spawn_one_shot_server(ConnSettings {
            header_read_timeout: Duration::from_secs(30),
            max_header_size: 8192,
            idle_timeout: Duration::from_secs(1),
            shutdown: tokio_util::sync::CancellationToken::new(),
        })
        .await;

        let mut client = TcpStream::connect(addr).await.expect("connect");
        client
            .write_all(b"GET /missing.txt HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .expect("write request");

        // Read the response, then keep the connection open and silent — the
        // idle watchdog must re-arm after activity and close it afterwards.
        let mut saw_response = false;
        let mut buf = [0u8; 4096];
        loop {
            let n = tokio::time::timeout(Duration::from_secs(5), client.read(&mut buf))
                .await
                .expect("server did not respond/close within 5s")
                .expect("read");
            if n == 0 {
                break;
            }
            saw_response = true;
        }
        assert!(saw_response, "expected an HTTP response before the idle close");
    }

    /// **F8 regression.** Server shutdown must close a keep-alive connection
    /// as soon as its current request is done, not leave it open for the
    /// client's next request. Before, nothing told the connection the server
    /// was stopping: a load generator's keep-alive connections stayed in
    /// flight for the entire drain window, so a loaded node never finished
    /// shutting down inside the grace and was SIGKILLed. The idle watchdog is
    /// disabled here, so only the shutdown signal can close the connection.
    #[tokio::test]
    async fn server_shutdown_closes_keep_alive_connections() {
        use tokio::io::AsyncReadExt as _;

        let shutdown = tokio_util::sync::CancellationToken::new();
        let addr = spawn_one_shot_server(ConnSettings {
            header_read_timeout: Duration::from_secs(30),
            max_header_size: 8192,
            idle_timeout: Duration::ZERO,
            shutdown: shutdown.clone(),
        })
        .await;

        let mut client = TcpStream::connect(addr).await.expect("connect");
        client
            .write_all(b"GET /missing.txt HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .expect("write request");
        let mut buf = [0u8; 4096];
        let n = tokio::time::timeout(Duration::from_secs(5), client.read(&mut buf))
            .await
            .expect("response within 5s")
            .expect("read response");
        assert!(buf[..n].starts_with(b"HTTP/1.1"), "expected a response first");

        // The connection is now idle and keep-alive: it would stay open
        // indefinitely. Shutdown must close it promptly.
        shutdown.cancel();
        let closed = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match client.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        })
        .await;
        assert!(closed.is_ok(), "shutdown must close an idle keep-alive connection");
    }

    #[tokio::test]
    async fn idle_timeout_zero_disables_watchdog() {
        use tokio::io::AsyncReadExt as _;

        let addr = spawn_one_shot_server(ConnSettings {
            header_read_timeout: Duration::from_secs(30),
            max_header_size: 8192,
            idle_timeout: Duration::ZERO,
            shutdown: tokio_util::sync::CancellationToken::new(),
        })
        .await;

        let mut client = TcpStream::connect(addr).await.expect("connect");
        // Stay silent past what would be a small idle window, then confirm
        // the connection still works.
        tokio::time::sleep(Duration::from_millis(1500)).await;
        client
            .write_all(b"GET /missing.txt HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .expect("write request");
        let mut buf = [0u8; 64];
        let n = tokio::time::timeout(Duration::from_secs(5), client.read(&mut buf))
            .await
            .expect("no response within 5s")
            .expect("read response");
        assert!(n > 0, "expected response bytes on a still-open connection");
        assert!(buf.starts_with(b"HTTP/1.1"), "expected an HTTP/1.1 response line");
    }

    // ── accept() error handling ──────────────────────────────────────

    /// An accept error must never be fatal. Both of these used to be
    /// `result.context(..)?` out of `accept_loop`, so one aborted handshake
    /// or a momentary descriptor shortage took the whole process down.
    #[test]
    fn aborted_handshake_retries_without_backoff() {
        let err = std::io::Error::from(std::io::ErrorKind::ConnectionAborted);
        assert_eq!(handle_accept_error(&err, "HTTP"), None);
    }

    #[test]
    fn unrecognised_accept_error_backs_off_instead_of_spinning() {
        // Descriptor exhaustion (EMFILE/ENFILE) has no stable `ErrorKind`, so
        // it lands in the catch-all arm. Retrying instantly would busy-loop a
        // core while the process is already degraded.
        let err = std::io::Error::other("simulated descriptor exhaustion");
        assert_eq!(
            handle_accept_error(&err, "HTTP"),
            Some(Duration::from_millis(ACCEPT_BACKOFF_MS))
        );
    }

    /// An embedded-database wire listener whose port is taken must stop
    /// startup with an error naming the key and the address — it used to log
    /// one `litewire error` from a detached task and keep serving HTTP with no
    /// database behind `pdo_mysql`.
    #[tokio::test]
    async fn sqlite_listener_bind_failure_is_fatal_and_names_the_address() {
        let occupied = TcpListener::bind("127.0.0.1:0").await.expect("occupy a port");
        let addr = occupied.local_addr().expect("addr").to_string();

        let err = probe_sqlite_listeners(&[("[db.sqlite.proxy] mysql_listen", &addr)])
            .await
            .expect_err("an occupied port must fail the probe");
        let msg = format!("{err:#}");
        assert!(msg.contains("[db.sqlite.proxy] mysql_listen"), "must name the key: {msg}");
        assert!(msg.contains(&addr), "must name the address: {msg}");
    }

    #[tokio::test]
    async fn sqlite_listener_probe_rejects_unparseable_and_duplicate_addresses() {
        let err = probe_sqlite_listeners(&[("[db.sqlite.proxy] hrana_listen", "localhost:8080")])
            .await
            .expect_err("litewire would silently drop a non-IP address");
        assert!(format!("{err:#}").contains("not a valid socket address"), "got: {err:#}");

        // Two frontends on one address: the probe holds every socket until all
        // have bound, so the second one fails.
        let free = TcpListener::bind("127.0.0.1:0").await.expect("pick").local_addr().unwrap();
        let free = free.to_string();
        let err = probe_sqlite_listeners(&[
            ("[db.sqlite.proxy] mysql_listen", &free),
            ("[db.sqlite.proxy] postgres_listen", &free),
        ])
        .await
        .expect_err("two frontends on one address must fail");
        assert!(format!("{err:#}").contains("postgres_listen"), "got: {err:#}");

        // A free address passes, and is released again for litewire.
        probe_sqlite_listeners(&[("[db.sqlite.proxy] mysql_listen", &free)])
            .await
            .expect("a free address must pass");
        drop(TcpListener::bind(&free).await.expect("the probe must release the port"));
    }

    /// The single-node startup path itself refuses to come up — before it
    /// opens (or creates) the database file.
    #[tokio::test]
    async fn single_node_sqlite_startup_fails_on_an_occupied_mysql_port() {
        let occupied = TcpListener::bind("127.0.0.1:0").await.expect("occupy a port");
        let addr = occupied.local_addr().expect("addr").to_string();
        let dir = tempfile::tempdir().expect("tempdir");
        let db = dir.path().join("never-opened.db");

        let mut cfg = make_sqlite_config("single");
        cfg.path = db.to_str().expect("utf-8").to_string();
        cfg.proxy.mysql_listen.clone_from(&addr);
        let stats = ephpm_query_stats::QueryStats::new(ephpm_query_stats::StatsConfig::default());
        let mut handles = Vec::new();

        let err = start_single_node_sqlite(
            &cfg,
            &stats,
            false,
            &mut handles,
            &wire_auth::SharedWireAuth::Disabled,
        )
        .await
        .expect_err("an occupied mysql_listen must fail startup");
        assert!(format!("{err:#}").contains(&addr), "got: {err:#}");
        assert!(handles.is_empty(), "no litewire task may be spawned");
        assert!(!db.exists(), "the database must not be opened before the listener check");
    }

    /// The optional frontends are probed too, not only `mysql_listen`.
    #[test]
    fn sqlite_frontend_addrs_lists_every_configured_frontend() {
        let mut proxy = ephpm_config::SqliteProxyConfig::default();
        assert_eq!(sqlite_frontend_addrs(&proxy).len(), 1);
        proxy.hrana_listen = Some("127.0.0.1:1".into());
        proxy.postgres_listen = Some("127.0.0.1:2".into());
        proxy.tds_listen = Some("127.0.0.1:3".into());
        let keys: Vec<&str> = sqlite_frontend_addrs(&proxy).into_iter().map(|(k, _)| k).collect();
        assert_eq!(
            keys,
            [
                "[db.sqlite.proxy] mysql_listen",
                "[db.sqlite.proxy] hrana_listen",
                "[db.sqlite.proxy] postgres_listen",
                "[db.sqlite.proxy] tds_listen",
            ]
        );
    }
}
