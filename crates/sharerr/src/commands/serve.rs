//! `sharerr serve` — the long-running mode: periodic reconciliation plus HTTP.
//!
//! One router carries everything: `/health` and `/ready` for the orchestrator, the
//! web UI ([`crate::web`]), sharerr's own tracker ([`crate::tracker`]), and the
//! Torznab feed a friend's Prowlarr indexes ([`crate::torznab`]). One process, one
//! port — whatever makes 8477 reachable makes all of it reachable.
//!
//! Serving is deliberately decoupled from being *configured*. An instance whose
//! vault has no `qbittorrent.api_key` in it yet still binds, still answers
//! `/health`, and reports the reason on `/ready`. The fix for that state is the
//! web UI (or `sharerr vault set` inside the running container), and a process
//! that exits during startup can never be reached by either — it just
//! restart-loops, and the operator has nowhere to type the key.
//!
//! The state all of this shares lives in [`crate::state`], not here: the tracker,
//! the feed, and the web UI need it too, and they are general layers rather than
//! CLI verbs.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::extract::{ConnectInfo, Query, State};
use axum::http::StatusCode;
use serde::Deserialize;
use sharerr_core::Config;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use crate::gluetun::GluetunTarget;
use crate::state::ServeState;

/// Whether the embedded lighthouse belongs on the *frontend* listener rather
/// than the tracker's.
///
/// [`sharerr_core::config::LighthouseMount::Tracker`] means "the port a
/// friend's torrent client already reaches", which is `tracker_bind` when a
/// dedicated tracker listener is configured — but when it is not, the main
/// listener carries the tracker's routes too, so that is where the choice
/// actually lands. Standalone so the two listeners built in `run` can share
/// one decision instead of each re-deriving it from the config differently.
fn lighthouse_belongs_on_frontend(
    mount: sharerr_core::config::LighthouseMount,
    tracker_bind: Option<SocketAddr>,
) -> bool {
    use sharerr_core::config::LighthouseMount;
    match mount {
        LighthouseMount::Frontend => true,
        LighthouseMount::Tracker => tracker_bind.is_none(),
    }
}

pub async fn run(config: &Config, config_path: &Path, config_error: Option<String>) -> Result<()> {
    let degraded = config_error.is_some();
    let state = Arc::new(ServeState::new(config.clone(), config_path, config_error));

    // A one-time restore, before anything else touches the store — see
    // `sharerr_core::config::PeerImport`. Almost always a no-op: the field is
    // empty unless an operator hand-restored a `[[peers]]` block.
    import_peers(&state).await;

    // The embedded lighthouse, if `[lighthouse] enabled = true` — see
    // `sharerr_lighthouse` for the protocol and `ServeState::lighthouse_state`
    // for why this can come back `None` even when enabled (an unopenable
    // vault). Exactly one listener carries its routes: the frontend either because
    // that is literally what was chosen, or because "the tracker port" was chosen but
    // there is no *dedicated* tracker listener below to put it on, so this is where a
    // peer reaching "the tracker port" actually lands.
    let lighthouse_routes = state
        .lighthouse_state()
        .await
        .map(sharerr_lighthouse::routes);
    let (frontend_lighthouse, tracker_lighthouse) =
        if lighthouse_belongs_on_frontend(config.lighthouse.mount, config.tracker.bind) {
            (lighthouse_routes, None)
        } else {
            (None, lighthouse_routes)
        };

    // The probes keep their own state and stay outside the web UI's auth layer.
    // `/health` in particular is what the Dockerfile's HEALTHCHECK curls, with no
    // cookie and no intention of getting one. `/gluetun/refresh` and
    // `/gluetun/down` sit here too: gluetun's VPN_PORT_FORWARDING_UP_COMMAND and
    // VPN_PORT_FORWARDING_DOWN_COMMAND are bare wgets with no cookie jar, and the
    // only value either takes is `?target=client` to nudge the second poller
    // instead of the first (the default) — so there is nothing to protect
    // beyond the private-address check both handlers share. `/hooks/arr` is
    // an *arr app's Webhook connection, which has no cookie either and can
    // only ask for a pass sooner, under the same check.
    let (ops, _) = ops_router()
        .with_state(Arc::clone(&state))
        .split_for_parts();
    let mut app = ops
        .merge(crate::tracker::routes(Arc::clone(&state)))
        .merge(crate::torznab::routes(Arc::clone(&state)))
        .merge(crate::web::routes(Arc::clone(&state)));

    if let Some(routes) = frontend_lighthouse {
        app = app.merge(routes);
    }

    let listener = tokio::net::TcpListener::bind(config.server.bind)
        .await
        .with_context(|| format!("binding {}", config.server.bind))?;
    tracing::info!(bind = %config.server.bind, "http server listening");

    // The optional dedicated tracker listener, for the topology where exactly
    // one port is forwarded and it has to be the tracker's. The main listener
    // keeps serving the tracker too — this adds a door, it does not move one.
    let tracker_listener = match config.tracker.bind {
        Some(bind) => {
            let listener = tokio::net::TcpListener::bind(bind)
                .await
                .with_context(|| format!("binding tracker listener {bind}"))?;
            tracing::info!(%bind, "dedicated tracker listener");
            Some(listener)
        }
        None => None,
    };

    // Stated at startup rather than from inside the loop: it is true regardless of
    // whether any credentials load, and an operator reading the first few lines of
    // the log should not have to wait for a vault fix to learn it.
    if degraded {
        tracing::warn!(
            config = %config_path.display(),
            "serving only so the configuration can be repaired — open the web UI"
        );
    } else if !config.sync.enabled {
        tracing::info!("periodic sync is disabled; serving http only");
    }

    // Run everything until the *server* stops. A sync that fails — or a syncer
    // that cannot be built at all — is logged and retried rather than taking the
    // process down; the HTTP endpoint staying up is what lets an operator see and
    // repair the problem.
    // `into_make_service_with_connect_info` rather than a bare service: the
    // tracker records the address a peer actually reached us from, because a
    // client behind NAT reports a private address that no other peer can dial.
    // Both listeners get it — whichever serves /announce has nothing else to
    // fall back on.
    let service = app.into_make_service_with_connect_info::<SocketAddr>();
    let tracker_serve = async {
        match tracker_listener {
            Some(listener) => {
                let mut router = crate::tracker::routes(Arc::clone(&state));
                if let Some(routes) = tracker_lighthouse {
                    router = router.merge(routes);
                }
                let service = router.into_make_service_with_connect_info::<SocketAddr>();
                axum::serve(listener, service)
                    .with_graceful_shutdown(sharerr_lighthouse::shutdown_signal())
                    .await
                    .context("tracker listener failed")
            }
            // No dedicated listener: park forever so the select below never
            // resolves on this arm.
            None => std::future::pending().await,
        }
    };

    // Both listeners stop on SIGTERM/SIGINT, which resolves this select and
    // drops every background loop mid-await — a sync pass is interrupted, but
    // never the in-progress store write or config rename, which are
    // synchronous. Without a handler the binary, as PID 1 in its container,
    // ignored SIGTERM and every `docker stop` ended in a SIGKILL.
    tokio::select! {
        result = axum::serve(listener, service).with_graceful_shutdown(sharerr_lighthouse::shutdown_signal()) => result.context("http server failed"),
        result = tracker_serve => result,
        () = background(Arc::clone(&state)) => Ok(()),
        () = crate::gluetun::poll_loop(Arc::clone(&state), GluetunTarget::Tracker) => Ok(()),
        () = crate::gluetun::poll_loop(Arc::clone(&state), GluetunTarget::Client) => Ok(()),
        () = crate::notify::quiet_peers_loop(Arc::clone(&state)) => Ok(()),
        () = crate::notify::reachability_loop(Arc::clone(&state)) => Ok(()),
        () = crate::notify::heartbeat_loop(Arc::clone(&state)) => Ok(()),
        () = crate::gossip::exchange_loop(Arc::clone(&state)) => Ok(()),
        () = crate::system_stats::poll_loop(Arc::clone(&state)) => Ok(()),
        () = crate::swarm_history::poll_loop(Arc::clone(&state)) => Ok(()),
        () = crate::lighthouse_client::sync_loop(Arc::clone(&state)) => Ok(()),
    }
}

/// Drain a one-time `[[peers]]` bootstrap block (see
/// [`sharerr_core::config::PeerImport`]) into the real peer store, then strip
/// it from `sharerr.toml` — and from the live `Config` this instance is
/// already running on — in the same pass that recorded the result. Logs and
/// returns rather than propagating a failure: a bad restore file must not
/// stop the instance from serving everything else.
///
/// Clearing the live `Config` too (not just the file) matters because
/// `Config` can also be replaced at runtime — a `[[peers]]` block pasted
/// through Settings → Backup and restore is adopted into memory the moment
/// it saves, before any restart would otherwise trigger this drain. Reading
/// `peers` fresh from `state.config()` rather than taking a parameter is
/// what lets this same function serve both entry points, at startup and
/// after a config import — see `web::settings::import_config`.
///
/// All-or-nothing on the parts a partial attempt could not safely undo — with
/// no store there is nowhere to write a peer at all, and with no vault a
/// `gossip_key` would be lost the moment the block is stripped, so either
/// missing accessor aborts the whole import and leaves the block in place to
/// retry on the next start. Past that gate, each entry is independent: one
/// that fails (most likely a duplicate label, because a previous attempt at
/// this same block already created it) is logged and skipped rather than
/// aborting the rest, and the block is still stripped afterward — leaving it
/// in place would only repeat the same skips on every future start.
pub(crate) async fn import_peers(state: &ServeState) {
    let mut config = state.config().await;
    let peers = config.take_peers();
    if peers.is_empty() {
        return;
    }

    let store = match state.store().await {
        Ok(store) => store,
        Err(reason) => {
            tracing::error!(
                error = %reason,
                count = peers.len(),
                "sharerr.toml carries a [[peers]] bootstrap block, but the store could not \
                 be opened — leaving it in place to retry on the next start"
            );
            return;
        }
    };

    // Checked before anything is imported, so a vault that will not open
    // leaves the whole block for the next start rather than half of it.
    let needs_vault = peers.iter().any(|peer| peer.gossip_key.is_some());
    if needs_vault && let Err(reason) = state.open_vault().await {
        tracing::error!(
            error = %reason,
            count = peers.len(),
            "sharerr.toml carries a [[peers]] bootstrap block with a gossip key, but \
             the vault could not be opened — leaving it in place to retry on the next start"
        );
        return;
    }

    let mut imported = 0usize;
    for peer in &peers {
        match import_one_peer(state, &store, peer).await {
            Ok(()) => imported += 1,
            Err(reason) => {
                tracing::warn!(
                    peer = %peer.label,
                    error = %reason,
                    "skipped one [[peers]] bootstrap entry"
                );
            }
        }
    }

    tracing::info!(
        imported,
        total = peers.len(),
        "drained the [[peers]] bootstrap block; removing it from sharerr.toml"
    );
    match strip_peers_block(state).await {
        // `config` already has `peers` taken out — install it so the live
        // instance's view matches the file it was just stripped from, not
        // just at the next restart. See this function's own doc comment.
        Ok(()) => state.replace_config(config).await,
        Err(err) => tracing::error!(
            error = %err,
            "imported [[peers]] but could not remove the block from sharerr.toml — it will \
             be re-imported (and every already-created label skipped) on the next start"
        ),
    }
}

/// One `[[peers]]` entry: mint a fresh key exactly like adding a friend
/// through the web UI (see `web::peers::add`) — this friend's own key into
/// this instance can never be restored, only reissued — then apply whatever
/// of the rest was supplied.
async fn import_one_peer(
    state: &ServeState,
    store: &sharerr_store::Store,
    peer: &sharerr_core::config::PeerImport,
) -> anyhow::Result<()> {
    let key = crate::secrets::random_hex(crate::secrets::KEY_BYTES)
        .map_err(|reason| anyhow::anyhow!(reason))?;
    let scope = sharerr_store::PeerScope::parse(&peer.scope);
    let created = store
        .create_peer(&peer.label, &secrecy::SecretString::from(key), scope)
        .await?;

    if peer.max_size_bytes.is_some() || peer.max_height.is_some() {
        store
            .set_peer_limits(created.id, peer.max_size_bytes, peer.max_height)
            .await?;
    }

    if let Some(url) = present(&peer.gossip_url) {
        store.set_peer_gossip_url(created.id, Some(url)).await?;
    }

    if let Some(key) = present(&peer.gossip_key) {
        state
            .set_outbound_key(
                created.id,
                Some(secrecy::SecretString::from(key.to_owned())),
            )
            .await
            .map_err(anyhow::Error::msg)?;
    }

    if let Some(addr) = present(&peer.last_addr) {
        // `None`, not `now_epoch()`: `ObservedVia::Restored`'s whole point is
        // that there is no real timestamp for this sighting, and claiming
        // "now" would let it out-rank a genuine sighting of the same address
        // recorded before the restore. See `Store::record_peer_endpoint`'s
        // own doc comment for what `None` does instead.
        store
            .record_peer_endpoint(
                created.id,
                sharerr_store::EndpointKind::Api,
                addr,
                None,
                sharerr_store::ObservedVia::Restored,
            )
            .await?;
    }

    Ok(())
}

/// `Some(&str)` for a field that is set and not blank — an operator hand-editing
/// TOML can leave `gossip_url = ""` as easily as omitting the key, and both mean
/// "not supplied" the same way an empty text input does on every web settings
/// form.
fn present(value: &Option<String>) -> Option<&str> {
    value.as_deref().filter(|s| !s.is_empty())
}

/// Holds the same config-write lock every UI-driven save takes
/// (`ServeState::lock_config_write`), so a settings save racing this cannot
/// interleave with it, and validates the edited document exactly as
/// `web/settings.rs`'s `prepare_config` does before calling
/// `write_validated` — this runs before any listener binds, but that
/// ordering precondition lived nowhere in the function itself until now.
async fn strip_peers_block(state: &ServeState) -> anyhow::Result<()> {
    let _guard = state.lock_config_write().await;
    let mut file = crate::web::config_io::ConfigFile::open(state.config_path())?;
    file.clear_peers();
    let text = file.to_toml();
    crate::settings::validate(&text)?;
    file.write_validated(&text)?;
    Ok(())
}

#[derive(Debug, Default, Clone, Deserialize)]
struct GluetunQuery {
    #[serde(default)]
    target: Option<String>,
}

/// A caller on a private address, which every local hook requires. An
/// extractor, so a hook cannot compile without the check; a request with no
/// source address is refused like a public one.
struct PrivateCaller;

impl<S: Send + Sync> axum::extract::FromRequestParts<S> for PrivateCaller {
    type Rejection = (StatusCode, &'static str);

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> Result<Self, Self::Rejection> {
        parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .is_some_and(|remote| sharerr_core::endpoint::is_private_ip(remote.0.ip()))
            .then_some(Self)
            .ok_or((StatusCode::FORBIDDEN, "refused"))
    }
}

/// `GET|POST /gluetun/refresh[?target=client]` — the push half of endpoint
/// resolution.
///
/// Only nudges the poller; the control server stays the source of truth, so a
/// caller can make sharerr ask a question sooner but can never feed it an
/// answer. Refused from non-private addresses: the legitimate caller is
/// gluetun's up-command inside the same namespace (loopback) or a container
/// neighbour, never the internet side of the tunnel. `target` picks which
/// poller — the tracker's tunnel (default, unchanged) or the torrent client's
/// second one, when `[gluetun_client]` is configured.
#[utoipa::path(
    method(get, post),
    path = "/gluetun/refresh",
    tag = "ops",
    operation_id = "gluetunRefresh",
    params(
        ("target" = Option<String>, Query,
         description = "Which poller to nudge: omitted for the tracker's tunnel, \
                        `client` for the torrent client's second one."),
    ),
    responses(
        (status = 200, description = "The poller was nudged. This only makes sharerr \
            ask gluetun sooner — a caller can never supply the answer.", body = String),
        (status = 403, description = "Refused: the caller is not on a private address. \
            The legitimate caller is gluetun's own up-command.", body = String),
    ),
)]
async fn gluetun_refresh(
    State(state): State<Arc<ServeState>>,
    _caller: PrivateCaller,
    Query(query): Query<GluetunQuery>,
) -> (StatusCode, &'static str) {
    state.nudge_endpoint(GluetunTarget::from_query(query.target.as_deref()));
    (StatusCode::OK, "refreshing")
}

/// `GET|POST /gluetun/down[?target=client]` — for
/// `VPN_PORT_FORWARDING_DOWN_COMMAND`.
///
/// The port gluetun is about to report as gone must not linger as the fallback
/// a resolve falls back to when the port lookup itself fails (see
/// [`crate::gluetun::GluetunClient::resolve_base`]) — that fallback exists for a
/// lookup that is merely *flaky*, and this is gluetun saying the port is
/// authoritatively dead. Forgetting the dynamic history first, then nudging the
/// poller the same way `/gluetun/refresh` does, means the very next resolve
/// either finds a fresh port or degrades cleanly to the static endpoint rather
/// than keep advertising one that no longer works.
#[utoipa::path(
    method(get, post),
    path = "/gluetun/down",
    tag = "ops",
    operation_id = "gluetunDown",
    params(
        ("target" = Option<String>, Query,
         description = "Which tunnel went down: omitted for the tracker's, `client` \
                        for the torrent client's."),
    ),
    responses(
        (status = 200, description = "The dead port was forgotten and the poller \
            nudged, so the next resolve finds a fresh port or degrades to the static \
            endpoint.", body = String),
        (status = 403, description = "Refused: the caller is not on a private address.",
         body = String),
    ),
)]
async fn gluetun_down(
    State(state): State<Arc<ServeState>>,
    _caller: PrivateCaller,
    Query(query): Query<GluetunQuery>,
) -> (StatusCode, &'static str) {
    let target = GluetunTarget::from_query(query.target.as_deref());
    state.endpoint_for(target).forget_dynamic();
    state.nudge_endpoint(target);
    (StatusCode::OK, "acknowledged")
}

/// The one field of an *arr webhook payload this reads.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ArrEvent {
    #[serde(rename = "eventType")]
    event_type: String,
}

/// `POST /hooks/arr` — a Sonarr, Radarr, Lidarr, Readarr or Whisparr Webhook
/// connection (On Import, On Series or Movie Add, and the like).
///
/// Asks for a sync pass now, the way Status's "Sync now" does; the payload is
/// never trusted, since the pass reads every source itself. The *arr app's
/// `Test` event is answered without one, so saving the connection does not run
/// a pass. Refused from non-private addresses, as `/gluetun/refresh` is: the
/// caller is an *arr app on the same host, Docker network or LAN.
#[utoipa::path(
    post,
    path = "/hooks/arr",
    tag = "ops",
    operation_id = "arrWebhook",
    request_body(content = String, content_type = "application/json",
        description = "The *arr app's Webhook payload. Only `eventType` is read."),
    responses(
        (status = 200, description = "A sync pass was requested, or a `Test` event was \
            acknowledged. Requests that arrive during a pass coalesce into one more \
            pass after it.", body = String),
        (status = 403, description = "Refused: the caller is not on a private address.",
         body = String),
    ),
)]
async fn arr_webhook(
    State(state): State<Arc<ServeState>>,
    _caller: PrivateCaller,
    body: axum::body::Bytes,
) -> (StatusCode, &'static str) {
    let event = serde_json::from_slice::<ArrEvent>(&body).unwrap_or_default();
    if event.event_type == "Test" {
        return (StatusCode::OK, "test received");
    }
    tracing::info!(
        event = event.event_type,
        "sync requested by an *arr webhook"
    );
    state.request_pass();
    (StatusCode::OK, "sync requested")
}

/// Keeps the syncer alive and reconciles on a timer, or at once when
/// [`ServeState::request_pass`] asks.
///
/// Never returns, and never stops re-checking. It cannot simply build the syncer
/// once and settle into a sync loop, because a settings or credential write calls
/// [`ServeState::invalidate`] and puts the syncer back to absent — so readiness is
/// re-established every pass, not just at the start.
///
/// The retry runs even when periodic sync is disabled, because `/ready` should
/// still start telling the truth once the configuration is repaired.
async fn background(state: Arc<ServeState>) {
    // What has already been notified, so a condition that persists across
    // passes is reported once, not every interval — see `notify_sync_report`.
    // Loop-local on purpose: a restart re-notifying a still-broken thing once
    // is the right outcome, not a bug to persist away.
    let mut notified = Notified::default();
    loop {
        let Some(syncer) = state.ensure_ready().await else {
            // Still polling here, not purely waiting: a failed `Syncer::build` has
            // no event to hang off — the service it cannot reach will not tell us
            // when it comes back — so the retry has to be on a timer. The delay
            // grows with consecutive failures so a permanently misconfigured
            // instance stops burning an Argon2 derivation every fifteen seconds.
            let delay = state.recovery_delay();
            state.sleep_or_wake(delay).await;
            continue;
        };

        // Re-read every pass rather than once: the UI can enable sync, or change
        // the interval, without a restart.
        let sync = state.with_config(|c| c.sync.clone()).await;
        // Taken before the pass, so a request that lands during it asks for one
        // more pass after it rather than being consumed by this one.
        let requested = state.take_pass_request();
        if !sync.enabled && !requested {
            // Parking on the notify alone would be wrong even here: `ensure_ready`
            // is what makes `/ready` start telling the truth, and it should keep
            // being retried on an instance that never syncs on a timer.
            state.sleep_or_wake(state.recovery_delay()).await;
            continue;
        }

        match syncer.run(false).await {
            Ok(report) => {
                tracing::info!(%report, "sync complete");
                state.note_sync_success();
                notify_sync_report(&state, &report, &mut notified).await;
            }
            Err(err) => {
                let reason = format!("{err:#}");
                tracing::error!(error = reason, "sync failed");
                crate::notify::send(
                    &state,
                    sharerr_core::config::NotificationTrigger::SyncFailed,
                    &reason,
                )
                .await;
                state.note_sync_failure();
            }
        }

        // Sleeping after the pass rather than on a fixed schedule, so a slow sync is
        // never followed by a burst of catch-up runs. A pass that failed outright
        // backs off instead of waiting out the rest of the configured interval —
        // see `ServeState::sync_retry_delay` — so a torrent client or *arr app
        // that comes back after a brief restart is caught up within seconds.
        let interval = Duration::from_secs(sync.effective_interval_secs());
        state.sleep_or_wake(state.sync_retry_delay(interval)).await;
    }
}

/// The digest triggers a successful pass can fire — split out of
/// `background`'s match arm so the gating logic is testable against a
/// synthetic [`crate::sync::SyncReport`] without driving a real sync pass.
///
/// `notified` is the dedupe across passes; see [`Notified`].
async fn notify_sync_report(
    state: &ServeState,
    report: &crate::sync::SyncReport,
    notified: &mut Notified,
) {
    match &report.library_unreadable {
        Some(reason) if notified.library.as_ref() != Some(reason) => {
            crate::notify::send(
                state,
                sharerr_core::config::NotificationTrigger::LibraryUnreadable,
                reason,
            )
            .await;
            notified.library = Some(reason.clone());
        }
        Some(_) => {}
        None => notified.library = None,
    }
    let interrupted: Vec<(&crate::sync::Flagged, &str)> = report
        .stopped
        .iter()
        .map(|f| (f, "stopped in the client"))
        .chain(
            report
                .removed
                .iter()
                .map(|f| (f, "gone from the client, added back")),
        )
        .collect();
    if let Some(message) = fresh(&mut notified.interrupted, &interrupted) {
        crate::notify::send(
            state,
            sharerr_core::config::NotificationTrigger::TorrentInterrupted,
            &format!("{message} — friends cannot download from a torrent that is not seeding"),
        )
        .await;
    }
    let changed: Vec<(&crate::sync::Flagged, &str)> = report
        .changed
        .iter()
        .map(|f| (f, "changed on disk"))
        .collect();
    if let Some(message) = fresh(&mut notified.changed, &changed) {
        crate::notify::send(
            state,
            sharerr_core::config::NotificationTrigger::FileChanged,
            &format!(
                "{message} since its torrent was built — friends' downloads will fail \
                 the piece checks; Force rebuild on the item page builds a new one"
            ),
        )
        .await;
    }
    if report.added > 0 {
        crate::notify::send(
            state,
            sharerr_core::config::NotificationTrigger::ItemsShared,
            &format!("{} item(s) newly shared", report.added),
        )
        .await;
    }
    if report.failed > 0 {
        crate::notify::send(
            state,
            sharerr_core::config::NotificationTrigger::ItemFailed,
            &format!(
                "{} item(s) failed to share this pass — see the items page for details",
                report.failed
            ),
        )
        .await;
    }
}

/// What [`notify_sync_report`] has already said, so a condition that lasts
/// several passes is one notification.
#[derive(Debug, Default)]
struct Notified {
    /// The library-unreadable reason last sent, cleared the first pass the
    /// library reads cleanly again. The same reason is not repeated; a
    /// *different* one (permission denied, then gone entirely) is.
    library: Option<String>,
    /// Info hashes reported stopped or removed. One drops out once it seeds
    /// again, so a second interruption speaks.
    interrupted: HashSet<String>,
    /// Info hashes reported changed on disk. One drops out once its item is
    /// rebuilt under a new hash.
    changed: HashSet<String>,
}

/// How many torrents a digest names before summing up the rest.
const DIGEST_NAMES: usize = 5;

/// A digest of the `flagged` items not already in `seen`, or `None` when
/// every one was. `seen` becomes exactly this pass's set, so an item that
/// recovers and breaks again is reported again.
fn fresh(seen: &mut HashSet<String>, flagged: &[(&crate::sync::Flagged, &str)]) -> Option<String> {
    let new: Vec<String> = flagged
        .iter()
        .filter(|(f, _)| !seen.contains(&f.hash))
        .map(|(f, why)| format!("{} ({why})", f.title))
        .collect();
    *seen = flagged.iter().map(|(f, _)| f.hash.clone()).collect();
    if new.is_empty() {
        return None;
    }
    let mut message = format!(
        "{} torrent(s): {}",
        new.len(),
        new[..new.len().min(DIGEST_NAMES)].join(", ")
    );
    if new.len() > DIGEST_NAMES {
        let _ = write!(message, " and {} more", new.len() - DIGEST_NAMES);
    }
    Some(message)
}

/// The operational endpoints, without state, so [`crate::openapi`] reads the
/// document off the same declaration that mounts them.
pub(crate) fn ops_router() -> OpenApiRouter<Arc<ServeState>> {
    OpenApiRouter::new()
        .routes(routes!(health))
        .routes(routes!(ready))
        .routes(routes!(gluetun_refresh))
        .routes(routes!(gluetun_down))
        .routes(routes!(arr_webhook))
        .merge(crate::metrics::routes())
        .merge(crate::api::routes())
}

/// Liveness, not correctness — this answers "should this container be restarted?",
/// and the answer is no even when the vault is empty, because a restart cannot
/// populate it. The Dockerfile's HEALTHCHECK is wired here, so anything conditional
/// in this handler turns a fixable configuration gap into a restart loop.
#[utoipa::path(
    get,
    path = "/health",
    tag = "ops",
    operation_id = "health",
    responses((status = 200, description = "Alive. Answers `ok` whatever state the \
        configuration is in — a restart cannot fix a missing credential, so this \
        never reports one.", body = String)),
)]
async fn health() -> &'static str {
    "ok"
}

/// Readiness covers the three things that stop this instance doing work: a config
/// file it could not load, credentials it could not load, and its own database. The
/// *arr apps and qBittorrent being down is a `doctor` question, not a reason to pull
/// this instance out of service.
#[utoipa::path(
    get,
    path = "/ready",
    tag = "ops",
    operation_id = "ready",
    responses(
        (status = 200, description = "Configuration, credentials and database all \
            loaded.", body = String),
        (status = 503, description = "One of those three is not available; the body \
            names which. The *arr apps and the torrent client being down is not \
            covered here — that is what `sharerr doctor` is for.", body = String),
    ),
)]
async fn ready(State(state): State<Arc<ServeState>>) -> (StatusCode, String) {
    // Reported ahead of the syncer's reason, which would otherwise relay the same
    // string under the less specific "not configured" heading.
    if let Some(reason) = state.config_error().await {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            format!("configuration invalid: {reason}"),
        );
    }

    let syncer = match state.syncer().await {
        Ok(syncer) => syncer,
        Err(reason) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                format!("not configured: {reason}"),
            );
        }
    };

    match syncer.store().recent_runs(1).await {
        Ok(_) => (StatusCode::OK, "ready".to_owned()),
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            "database unavailable".to_owned(),
        ),
    }
}

#[cfg(test)]
mod tests;
