//! Process-wide state shared by everything the server runs.
//!
//! This lived in [`crate::commands::serve`] until the surface around it grew: the
//! tracker, the Torznab feed, and the web UI all need it, and all three are general
//! layers rather than CLI verbs. Having them reach *up* into `commands::` to find
//! it pointed the dependency arrow the wrong way — `serve` is one consumer of this
//! state, not its owner.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use secrecy::{ExposeSecret, SecretString};
use sharerr_core::Config;
use sharerr_core::config::secret_keys;
use sharerr_core::endpoint::AdvertisedEndpoint;
use sharerr_store::{Store, Vault};
use tokio::sync::{Notify, RwLock};

use crate::gluetun::{GluetunStatus, GluetunTarget};
use crate::sync::Syncer;
use crate::system_stats::SystemStatus;
use crate::tracker::LegacyTokenStatus;

/// How soon to retry building the syncer after the first failure.
///
/// Much shorter than any sync interval, deliberately: this is the loop an operator
/// is actively waiting on just after typing a credential, not background work. It
/// is also the figure the status page quotes to them, so it is the *first* retry
/// delay rather than the current one — see [`ServeState::recovery_delay`].
pub const RECOVERY_INTERVAL: Duration = Duration::from_secs(15);

/// Ceiling for the backoff below.
///
/// An instance that has been misconfigured for an hour is not one anybody is
/// watching, and five minutes is still far inside the window where "I fixed it and
/// it picked itself up" feels automatic.
pub const RECOVERY_INTERVAL_MAX: Duration = Duration::from_secs(300);

/// Shared between the HTTP handlers and the background loop.
///
/// The syncer is fallible-and-absent rather than simply present because it may not
/// be constructible yet. The `Err` side carries the reason, so `/ready` can report
/// *what* is wrong instead of only that something is.
///
/// The config is behind a lock because the web UI can rewrite `sharerr.toml` while
/// the process runs. Everything reads a clone rather than holding the guard: a
/// handler that kept it across an `.await` would block the settings write it is
/// racing.
#[derive(Debug)]
pub struct ServeState {
    config: RwLock<Config>,
    /// Which `sharerr.toml` the UI writes back to — the `--config` flag's value.
    config_path: PathBuf,
    /// Why the config on disk could not be loaded, when it could not be.
    ///
    /// `Some` means the `config` above is [`crate::settings::load_or_recover`]'s
    /// salvage rather than what the operator wrote, and the server is up only so
    /// that the file can be repaired. Behind a lock because a successful settings
    /// save clears it — the write proved the file parses.
    config_error: RwLock<Option<String>>,
    /// Serialises every read-modify-write of `sharerr.toml` through the web
    /// UI. The per-field `RwLock`s above protect the in-memory `Config`; this
    /// protects the *file*: two section saves (two tabs, wizard plus
    /// settings, an htmx double-submit) each open the document, apply only
    /// their own edits, and rename over each other — the loser's edits vanish
    /// and the last `replace_config` installs a `Config` missing them.
    config_write: tokio::sync::Mutex<()>,
    /// Opened independently of the syncer, because login has to work *before* any
    /// credential exists. Going through `syncer.store()` would mean nobody could
    /// log in to fix the very thing blocking the syncer.
    store: RwLock<Option<Store>>,
    syncer: RwLock<Result<Arc<Syncer>, String>>,
    /// Consecutive failed attempts to build the syncer, which is what
    /// [`Self::recovery_delay`] backs off on. Reset the moment one succeeds, and by
    /// [`Self::invalidate`] — a credential was just written, so the next attempt is
    /// a fresh question rather than a continuation of the old one.
    recovery_failures: AtomicU32,
    /// Consecutive sync *passes* that failed outright once a syncer had already
    /// built — distinct from `recovery_failures`, which is about never having
    /// built one at all. [`Self::sync_retry_delay`] backs off on this the same
    /// way, so a torrent client or *arr app that dies mid-pass is retried within
    /// seconds instead of waiting out the rest of the configured interval.
    /// Reset on any pass that returns `Ok`, and by [`Self::invalidate`].
    sync_failures: AtomicU32,
    /// Everything cached out of the vault. [`Self::invalidate`] swaps in an empty
    /// set, so a cache added to [`VaultCaches`] cannot be missed there.
    vault_caches: RwLock<Arc<VaultCaches>>,
    /// The embedded lighthouse's state, built lazily the first time
    /// `[lighthouse] enabled = true` is actually observed — see
    /// [`Self::lighthouse_state`]. Same `Option<Option<_>>` shape as
    /// `gossip_identity`: outer `None` is "not looked up yet".
    lighthouse_state: RwLock<Option<Option<Arc<sharerr_lighthouse::LighthouseState>>>>,
    /// Raised by [`Self::invalidate`] to cut short whatever the background loop is
    /// sleeping on.
    ///
    /// Without it the loop only notices an invalidation when its current sleep
    /// expires — and on a *working* instance that sleep is `sync.interval_secs`,
    /// 15 minutes by default. A credential typed into the UI would sit unused for
    /// a quarter of an hour while the page claimed it would be picked up in
    /// fifteen seconds. `notify_one` stores a permit, so an invalidation that
    /// lands mid-sync is not lost.
    wake: Notify,
    /// Set by [`Self::request_pass`]: the next wake runs a pass even with
    /// periodic sync off. Separate from `wake` because an invalidation or an
    /// endpoint change wakes the loop too, and neither asks for a pass on an
    /// instance that does not sync on a timer.
    pass_requested: AtomicBool,
    /// The tracker-facing gluetun poller's slot. Its endpoint is the live
    /// externally reachable address a friend reaches this instance on — one
    /// value for the whole process: the syncer's tracker provider reads it,
    /// the poller updates it, and a settings save refreshes only its static
    /// half, so the poller's observations survive both a config change and a
    /// syncer rebuild.
    tracker: GluetunSlot,
    /// The client-facing poller's slot. Its endpoint is the live address of
    /// the torrent *client* — separate from the tracker's because the two can
    /// sit behind independent tunnels (see `docker/deploy/dual-vpn/`) that
    /// rotate on unrelated schedules. Populated only by the `[gluetun_client]`
    /// poller; there is no static configuration for it, since nothing else in
    /// `sharerr.toml` describes the torrent client's own reachable address.
    /// Read today by gossip's self-record.
    client: GluetunSlot,
    /// What the lighthouse poller last reported and looked up. Lighthouse was
    /// the one background subsystem with no observability at all — a refused
    /// report means quiet friends cannot find this instance, and the only
    /// trace of it was a log line every fifteen minutes.
    lighthouse_status: Arc<crate::lighthouse_client::LighthouseStatus>,
    /// When the previous shared tracker token was last actually used — see
    /// [`LegacyTokenStatus`].
    legacy_token_status: Arc<LegacyTokenStatus>,
    /// The tracker's live swarms. Owned here rather than by the tracker router
    /// because two consumers need one copy: however many listeners carry
    /// `/announce`, and the status page's "n peers connected" line.
    swarms: Arc<sharerr_torrent::Swarms>,
    /// What the CPU/memory/disk sampler last measured — see
    /// [`crate::system_stats`].
    system_status: Arc<SystemStatus>,
}

/// The tracker's announce tokens, `(current, previous)`.
type TrackerTokens = (Option<String>, Option<String>);

/// Values read out of the vault and kept, because reading one means an Argon2
/// derivation.
///
/// In each, outer `None` means "not looked up yet" and `Some(None)` means "looked
/// up, and there is none". Dropped whole by [`ServeState::invalidate`], so a
/// credential changed through the UI takes effect without a restart.
#[derive(Debug, Default)]
struct VaultCaches {
    /// The builtin tracker's announce tokens, `(current, previous)`: consulted on
    /// every announce from every peer. `previous` is the one a rotation just
    /// replaced; see `crate::web::settings::rotate_tracker_token`.
    tracker_tokens: RwLock<Option<Option<TrackerTokens>>>,
    /// This instance's gossip signing identity: the pull side of gossip is asked
    /// on every friend's poll.
    gossip_identity: RwLock<Option<Option<Arc<crate::gossip::Identity>>>>,
    /// The bearer token `/metrics` requires: a scrape target is polled on whatever
    /// interval the operator's Prometheus uses, often as tight as every 15 seconds.
    /// See [`ServeState::try_metrics_token`] for the fail-closed contract this
    /// cache exists to serve, not just to speed up.
    metrics_token: RwLock<Option<Option<String>>>,
    /// The management API's bearer token, for the same reason as `metrics_token`.
    api_token: RwLock<Option<Option<String>>>,
    /// The gluetun pollers' control-server API keys: a poller re-reads its key every
    /// interval, so a default 60-second poll would pay 1,440 derivations a day.
    tracker_gluetun_key: RwLock<Option<Option<SecretString>>>,
    client_gluetun_key: RwLock<Option<Option<SecretString>>>,
    /// The notification senders' URLs: the webhook is read on every event sent,
    /// the heartbeat on every push. Kept as the stored string; `notify` parses
    /// it, so a value that is not a URL still warns on every use.
    webhook_url: RwLock<Option<Option<SecretString>>>,
    heartbeat_url: RwLock<Option<Option<SecretString>>>,
}

/// Which notification URL [`ServeState::notification_url`] reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationUrl {
    /// `notifications.webhook_url`: where every trigger but the heartbeat posts.
    Webhook,
    /// `notifications.heartbeat_url`: the push-monitor URL fetched on a timer.
    Heartbeat,
}

impl NotificationUrl {
    /// The vault key holding it.
    pub fn secret_key(self) -> &'static str {
        match self {
            Self::Webhook => secret_keys::NOTIFICATIONS_WEBHOOK_URL,
            Self::Heartbeat => secret_keys::NOTIFICATIONS_HEARTBEAT_URL,
        }
    }

    /// The setting as the Settings page names it, for messages.
    pub fn setting(self) -> &'static str {
        match self {
            Self::Webhook => "notifications.webhook_url",
            Self::Heartbeat => "notifications.heartbeat_url",
        }
    }
}

/// Everything one gluetun poller reads and writes, one per [`GluetunTarget`].
///
/// The two pollers are independent — see the `tracker`/`client` fields on
/// [`ServeState`] — and differ only in which slot they are handed, so every
/// accessor dispatches through [`ServeState::slot`] rather than matching on
/// the target itself.
#[derive(Debug)]
struct GluetunSlot {
    /// The live externally reachable address this poller keeps in step.
    endpoint: Arc<AdvertisedEndpoint>,
    /// Raised by the gluetun push endpoint so the poller re-asks its control
    /// server *now* instead of at the next tick — the "reacted to in seconds"
    /// half of the endpoint story.
    refresh: Notify,
    /// What the poller last saw and last failed with — the "when did gluetun
    /// last actually tell sharerr something" the Diagnostics page answers.
    status: Arc<GluetunStatus>,
}

impl GluetunSlot {
    fn new(static_base: Option<url::Url>) -> Self {
        Self {
            endpoint: Arc::new(AdvertisedEndpoint::new(static_base)),
            refresh: Notify::new(),
            status: Arc::new(GluetunStatus::default()),
        }
    }
}

impl ServeState {
    pub fn new(
        config: Config,
        config_path: impl Into<PathBuf>,
        config_error: Option<String>,
    ) -> Self {
        // Only the tracker-facing endpoint has a static half: nothing in
        // `sharerr.toml` describes the torrent client's own address.
        let tracker = GluetunSlot::new(static_base(&config));
        Self {
            config: RwLock::new(config),
            config_path: config_path.into(),
            config_error: RwLock::new(config_error),
            config_write: tokio::sync::Mutex::new(()),
            store: RwLock::new(None),
            // Replaced by the first `ensure_ready`, which the background loop runs
            // the moment `run` starts polling it. Only observable in the sliver
            // between binding the listener and that first attempt finishing.
            syncer: RwLock::new(Err("still starting up".to_owned())),
            recovery_failures: AtomicU32::new(0),
            sync_failures: AtomicU32::new(0),
            vault_caches: RwLock::default(),
            lighthouse_state: RwLock::new(None),
            wake: Notify::new(),
            pass_requested: AtomicBool::new(false),
            tracker,
            client: GluetunSlot::new(None),
            lighthouse_status: Arc::new(crate::lighthouse_client::LighthouseStatus::default()),
            legacy_token_status: Arc::new(LegacyTokenStatus::default()),
            swarms: Arc::new(sharerr_torrent::Swarms::default()),
            system_status: Arc::new(SystemStatus::default()),
        }
    }

    /// The tracker's live swarms — one copy for every listener and the status
    /// page alike.
    pub fn swarms(&self) -> Arc<sharerr_torrent::Swarms> {
        Arc::clone(&self.swarms)
    }

    /// What the CPU/memory/disk sampler last measured.
    pub fn system_status(&self) -> Arc<SystemStatus> {
        Arc::clone(&self.system_status)
    }

    /// The live advertised endpoint this whole process shares — where friends
    /// reach the tracker and the feed.
    pub fn endpoint(&self) -> Arc<AdvertisedEndpoint> {
        self.endpoint_for(GluetunTarget::Tracker)
    }

    /// The slot `target`'s poller reads and writes.
    fn slot(&self, target: GluetunTarget) -> &GluetunSlot {
        match target {
            GluetunTarget::Tracker => &self.tracker,
            GluetunTarget::Client => &self.client,
        }
    }

    /// The base URL clients should fetch `.torrent` files and feed endpoints
    /// from right now.
    ///
    /// Unlike [`Config::public_base_url`], which only ever knows the
    /// statically configured address, this reflects gluetun's live
    /// resolution the same way a torznab response's magnet tiers do (when
    /// magnets are enabled) via `endpoint().recent()` — the feed and the
    /// tracker share one advertised address, so a `.torrent` download link
    /// must track it too. Falls back to the static address, then to
    /// `http://localhost:<bind port>`, in the same order
    /// `Config::public_base_url` does.
    pub async fn public_base_url(&self) -> String {
        match self.endpoint().current() {
            Some(base) => sharerr_core::endpoint::base_string(&base),
            // With no live or static address, `Config::public_base_url` can
            // only land on its own localhost fallback — reused rather than
            // spelled a second time here.
            None => self.with_config(Config::public_base_url).await,
        }
    }

    /// The live advertised address of the torrent client — see the field
    /// comment on `client`.
    pub fn client_endpoint(&self) -> Arc<AdvertisedEndpoint> {
        self.endpoint_for(GluetunTarget::Client)
    }

    /// The endpoint gluetun keeps in step for `target`.
    pub fn endpoint_for(&self, target: GluetunTarget) -> Arc<AdvertisedEndpoint> {
        Arc::clone(&self.slot(target).endpoint)
    }

    /// What `target`'s poller last saw and last failed with.
    pub fn gluetun_status(&self, target: GluetunTarget) -> Arc<GluetunStatus> {
        Arc::clone(&self.slot(target).status)
    }

    /// What the lighthouse poller last reported and looked up.
    pub fn lighthouse_status(&self) -> Arc<crate::lighthouse_client::LighthouseStatus> {
        Arc::clone(&self.lighthouse_status)
    }

    /// Ask the background loop to run a pass soon, without invalidating the
    /// syncer. Used when something the syncer reads *through a shared handle*
    /// changed — the advertised endpoint above — so a rebuild would be waste.
    pub fn request_sync(&self) {
        self.wake.notify_one();
    }

    /// Ask the background loop for one pass now, whether or not periodic sync
    /// is on: Status's "Sync now" and the *arr webhook. Requests that land
    /// while a pass runs coalesce into one more pass after it, so a season
    /// import's burst of webhooks never runs passes side by side.
    pub fn request_pass(&self) {
        self.pass_requested.store(true, Ordering::Release);
        self.wake.notify_one();
    }

    /// Whether a pass was requested since the last call, clearing the request.
    pub fn take_pass_request(&self) -> bool {
        self.pass_requested.swap(false, Ordering::AcqRel)
    }

    /// Ask `target`'s gluetun poller to re-resolve its endpoint now.
    pub fn nudge_endpoint(&self, target: GluetunTarget) {
        self.slot(target).refresh.notify_one();
    }

    /// Park until [`Self::nudge_endpoint`] is called for `target`.
    pub async fn endpoint_refresh_requested(&self, target: GluetunTarget) {
        self.slot(target).refresh.notified().await;
    }

    /// A snapshot of the current configuration.
    pub async fn config(&self) -> Config {
        self.config.read().await.clone()
    }

    /// Read one thing out of the configuration under the lock, for a caller
    /// that would otherwise clone the whole `Config` to look at a field.
    ///
    /// `f` runs synchronously under the read guard, so it must not block or
    /// `.await` — the point is to be *cheaper* than [`Self::config`], not to
    /// hold the lock across anything a settings write could be waiting on.
    pub async fn with_config<T>(&self, f: impl FnOnce(&Config) -> T) -> T {
        f(&*self.config.read().await)
    }

    /// Where the `.torrent` files live — [`Config::torrent_dir`] without the
    /// whole-`Config` clone.
    pub async fn torrent_dir(&self) -> PathBuf {
        self.with_config(Config::torrent_dir).await
    }

    /// Where the database, vault, and `.torrent` cache all live — what the
    /// system sampler measures disk usage against, since it is the one path
    /// an operator running out of room here would actually feel.
    pub async fn data_dir(&self) -> PathBuf {
        self.with_config(|c| c.data_dir.clone()).await
    }

    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    /// Why `sharerr.toml` could not be loaded, or `None` when it was.
    /// Hold this across an open → edit → save of `sharerr.toml` — see the
    /// field's own doc comment.
    pub async fn lock_config_write(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.config_write.lock().await
    }

    pub async fn config_error(&self) -> Option<String> {
        self.config_error.read().await.clone()
    }

    /// The database, opening it on first use and caching it thereafter.
    ///
    /// Lazy rather than opened in `run` so that an unwritable `/data` is a legible
    /// error on the page that needed it, not a startup failure that stops the
    /// operator reaching any page at all.
    pub async fn store(&self) -> Result<Store, String> {
        if let Some(store) = &*self.store.read().await {
            return Ok(store.clone());
        }

        let (path, retention) = {
            let config = self.config.read().await;
            (config.database_path(), (&config.retention).into())
        };
        // Held across the open, and checked again under it: two first callers
        // racing would otherwise each open a pool of their own. Taken after the
        // config read above, never around one.
        let mut slot = self.store.write().await;
        if let Some(store) = &*slot {
            return Ok(store.clone());
        }
        match Store::open(&path, retention).await {
            Ok(store) => {
                *slot = Some(store.clone());
                Ok(store)
            }
            Err(err) => Err(format!("opening {}: {err}", path.display())),
        }
    }

    /// Open the credential vault, off the runtime.
    ///
    /// Argon2 key derivation is tens of milliseconds of solid CPU and ~19 MiB; a
    /// container pinned to one core has one runtime worker, so doing it inline
    /// stalls `/health` for the duration. The single opener for the whole binary —
    /// the web settings pages, the connection probes, and the tracker all come
    /// through here.
    pub async fn open_vault(&self) -> Result<Vault, String> {
        // Just the path, not a clone of the whole `Config` — this is called on
        // every cache miss and every settings save.
        let path = self.config.read().await.vault_path();
        crate::secrets::open_vault_at(path)
            .await
            .map_err(|err| err.to_string())
    }

    /// [`Self::open_vault`], then `write` over the vault in the same blocking
    /// task: see [`crate::secrets::with_vault_at`]. An `Err` is the open
    /// failing or whatever `write` returned, as text either way.
    pub async fn with_vault<T: Send + 'static>(
        &self,
        write: impl FnOnce(Vault) -> Result<T, String> + Send + 'static,
    ) -> Result<T, String> {
        let path = self.config.read().await.vault_path();
        crate::secrets::with_vault_at(path, move |vault| write(vault).map_err(anyhow::Error::msg))
            .await
            .map_err(|err| err.to_string())
    }

    /// Store the key friend `peer_id` issued this instance, or with `None`
    /// remove it, through [`Self::with_vault`].
    pub async fn set_outbound_key(
        &self,
        peer_id: i64,
        key: Option<SecretString>,
    ) -> Result<(), String> {
        self.with_vault(move |mut vault| {
            let vault_key = secret_keys::peer_gossip_key(peer_id);
            match key {
                Some(key) => vault.put(&vault_key, &key),
                None => vault.remove(&vault_key).map(drop),
            }
            .map_err(|err| format!("could not store the key: {err}"))
        })
        .await
    }

    /// Read `cache`, or fill it by opening the vault and deriving a value with
    /// `load`, caching the result. `load` runs in the vault's blocking task,
    /// since minting a value (a gossip identity, a decoy seed) writes the
    /// vault file.
    ///
    /// The shape shared by [`Self::tracker_tokens`], [`Self::gossip_identity`],
    /// and [`Self::lighthouse_state`]: each differs only in which lock it
    /// touches and how it derives a value from an opened vault. The outer
    /// `None` means "not looked up yet", `Some(None)` means "looked up, and
    /// there is none".
    ///
    /// A vault that will not open is `Err` and is **not** cached: the next
    /// call tries again. Caching it as "there is none" looked correct — with
    /// no vault there is nothing to read — but for the tracker it turned a
    /// transient error (a master-key file briefly unreadable during a mount
    /// or rotation) into token enforcement silently switched off until the
    /// next settings save. The cost of not caching is one Argon2 derivation
    /// per call for as long as the vault stays broken, which is the right
    /// place to spend it.
    async fn try_cached_from_vault<T: Clone + Send + 'static>(
        &self,
        cache: &RwLock<Option<Option<T>>>,
        load: impl FnOnce(Vault) -> Option<T> + Send + 'static,
    ) -> Result<Option<T>, String> {
        if let Some(cached) = &*cache.read().await {
            return Ok(cached.clone());
        }

        // The write guard is held across the open, so concurrent misses queue
        // behind one Argon2 derivation instead of each paying for their own;
        // whoever wins re-checks, since a loser wakes to a filled cache.
        let mut slot = cache.write().await;
        if let Some(cached) = &*slot {
            return Ok(cached.clone());
        }
        let value = self.with_vault(move |vault| Ok(load(vault))).await?;
        *slot = Some(value.clone());
        Ok(value)
    }

    /// [`Self::try_cached_from_vault`] for a plain string secret under `key`.
    async fn try_vault_string(
        &self,
        cache: &RwLock<Option<Option<String>>>,
        key: &'static str,
    ) -> Result<Option<String>, String> {
        self.try_cached_from_vault(cache, |vault| vault_string(&vault, key))
            .await
    }

    /// [`Self::try_cached_from_vault`] for the accessors where an unopenable
    /// vault genuinely means "absent" — a gossip identity or lighthouse seed
    /// that cannot be loaded is simply not there yet — rather than a reason
    /// to refuse anything.
    async fn cached_from_vault<T: Clone + Send + 'static>(
        &self,
        cache: &RwLock<Option<Option<T>>>,
        load: impl FnOnce(Vault) -> Option<T> + Send + 'static,
    ) -> Option<T> {
        self.try_cached_from_vault(cache, load)
            .await
            .unwrap_or_default()
    }

    /// The token the builtin tracker requires in announce URLs, if any.
    ///
    /// `None` when there is none *or* the vault could not be opened — fine
    /// for rendering ("is a token configured?"), not for admission: the
    /// tracker goes through [`Self::tracker_tokens`], which keeps the two
    /// apart.
    pub async fn tracker_token(&self) -> Option<String> {
        self.tracker_tokens()
            .await
            .ok()
            .and_then(|(current, _)| current)
    }

    /// The current set of vault caches.
    async fn vault_caches(&self) -> Arc<VaultCaches> {
        Arc::clone(&*self.vault_caches.read().await)
    }

    /// Both announce tokens — `(current, previous)` — for the tracker's
    /// admission check, or `Err` when the vault could not be opened so the
    /// tracker can fail *closed*, the same way it already does for a store
    /// that will not open. `Ok((None, _))` is the genuine "no token
    /// required" answer and only ever comes from an opened vault.
    ///
    /// One cache for both, so a cold miss is one vault open rather than two: this
    /// is asked on every announce, and the miss is what every peer's first announce
    /// after a settings save hits at once.
    pub async fn tracker_tokens(&self) -> Result<TrackerTokens, String> {
        let caches = self.vault_caches().await;
        let tokens = self
            .try_cached_from_vault(&caches.tracker_tokens, |vault| {
                Some((
                    vault_string(&vault, secret_keys::TRACKER_TOKEN),
                    vault_string(&vault, secret_keys::TRACKER_TOKEN_PREVIOUS),
                ))
            })
            .await?;
        Ok(tokens.unwrap_or_default())
    }

    /// The bearer token `/metrics` requires, or `Err` when the vault could not
    /// be opened so the endpoint can fail *closed* — same reasoning as
    /// [`Self::tracker_tokens`]: `Ok(None)` is the genuine "no token
    /// configured" answer and only ever comes from an opened vault, so a
    /// transient vault error cannot be mistaken for "there is no token" and
    /// admit an unauthenticated scrape.
    pub async fn try_metrics_token(&self) -> Result<Option<String>, String> {
        let caches = self.vault_caches().await;
        self.try_vault_string(&caches.metrics_token, secret_keys::METRICS_TOKEN)
            .await
    }

    /// The management API's bearer token, failing closed exactly as
    /// [`Self::try_metrics_token`] does.
    pub async fn try_api_token(&self) -> Result<Option<String>, String> {
        let caches = self.vault_caches().await;
        self.try_vault_string(&caches.api_token, secret_keys::API_TOKEN)
            .await
    }

    /// When the previous shared tracker token was last actually used.
    pub fn legacy_token_status(&self) -> Arc<LegacyTokenStatus> {
        Arc::clone(&self.legacy_token_status)
    }

    /// A gluetun poller's control-server API key, cached after the first read.
    ///
    pub async fn gluetun_api_key(&self, target: GluetunTarget) -> Option<SecretString> {
        let caches = self.vault_caches().await;
        let cache = match target {
            GluetunTarget::Tracker => &caches.tracker_gluetun_key,
            GluetunTarget::Client => &caches.client_gluetun_key,
        };
        self.cached_from_vault(cache, move |vault| {
            vault.get(target.credential_key()).ok().flatten()
        })
        .await
    }

    /// A notification sender's stored URL, cached after the first read.
    ///
    /// `None` when none is stored *or* the vault would not open: the senders
    /// are best-effort, so neither is worth more than skipping the send. Only
    /// a settings save drops the cache, so a `sharerr vault set` against a
    /// running instance is seen at its next save or restart.
    pub async fn notification_url(&self, which: NotificationUrl) -> Option<SecretString> {
        let caches = self.vault_caches().await;
        let cache = match which {
            NotificationUrl::Webhook => &caches.webhook_url,
            NotificationUrl::Heartbeat => &caches.heartbeat_url,
        };
        self.cached_from_vault(cache, move |vault| {
            vault.get(which.secret_key()).ok().flatten()
        })
        .await
    }

    /// This instance's gossip signing identity, cached after the first load.
    ///
    /// Loading means opening the vault — an Argon2 derivation — and
    /// `self_record` is asked on every pull request a friend makes.
    pub async fn gossip_identity(&self) -> Option<Arc<crate::gossip::Identity>> {
        let caches = self.vault_caches().await;
        self.cached_from_vault(&caches.gossip_identity, |mut vault| {
            crate::gossip::Identity::load_or_create(&mut vault)
                .ok()
                .map(Arc::new)
        })
        .await
    }

    /// The embedded lighthouse's state, built on first use and cached
    /// thereafter — same reasoning as [`Self::gossip_identity`]: building it
    /// means opening the vault to load or mint the decoy seed, and `lookup`
    /// is answered on every friend's probe.
    ///
    /// `None` when `[lighthouse] enabled` is false, or when the vault cannot
    /// be opened — an unconfigured instance still binds and serves
    /// everything else, so a lighthouse that cannot get its seed yet is
    /// simply absent rather than a startup failure.
    pub async fn lighthouse_state(&self) -> Option<Arc<sharerr_lighthouse::LighthouseState>> {
        if !self.config.read().await.lighthouse.enabled {
            return None;
        }
        self.cached_from_vault(&self.lighthouse_state, |mut vault| {
            crate::secrets::load_or_create_seed(
                &mut vault,
                secret_keys::LIGHTHOUSE_DECOY_SEED,
                "lighthouse decoy seed",
            )
            .ok()
            .map(|(seed, _minted)| Arc::new(sharerr_lighthouse::LighthouseState::new(seed)))
        })
        .await
    }

    /// Why reconciliation is not running, or `None` when it is.
    ///
    /// `Option` rather than a `(bool, String)` pair, whose `String` would be
    /// meaningless in half its states. This is the *credential* half of what
    /// `/ready` reports — that endpoint additionally probes the database, so a
    /// green status page with a 503 from `/ready` means the database, not the
    /// configuration.
    pub async fn blocked_reason(&self) -> Option<String> {
        self.syncer.read().await.as_ref().err().cloned()
    }

    /// The cached syncer, or the reason there is not one.
    ///
    /// An accessor rather than a public field so that `/ready` — which lives with
    /// the other HTTP plumbing in [`crate::commands::serve`] — can ask without this
    /// module having to expose its locks.
    pub async fn syncer(&self) -> Result<Arc<Syncer>, String> {
        match &*self.syncer.read().await {
            Ok(syncer) => Ok(Arc::clone(syncer)),
            Err(reason) => Err(reason.clone()),
        }
    }

    /// Adopt a freshly written configuration and force the syncer to be rebuilt.
    ///
    /// Clears any recorded load error: the caller only has a `Config` because
    /// `settings::validate` accepted the document it just wrote, so whatever was
    /// wrong with the file on disk no longer is.
    pub async fn replace_config(&self, config: Config) {
        // Only the static half is refreshed: the poller's observed endpoints are
        // still true regardless of what the operator just typed.
        self.tracker.endpoint.set_static(static_base(&config));
        // The open store keeps its own copy of the limits, so a saved
        // `[retention]` reaches the next prune without a restart.
        if let Some(store) = &*self.store.read().await {
            store.set_retention((&config.retention).into());
        }
        *self.config.write().await = config;
        *self.config_error.write().await = None;
        self.invalidate("configuration changed").await;
    }

    /// Drop the cached syncer so the recovery loop builds a new one.
    ///
    /// Every credential and settings write calls this. Without it a *changed*
    /// credential would never take effect: `ensure_ready` caches the first syncer
    /// that builds successfully and would otherwise keep using the old values until
    /// someone restarted the container.
    pub async fn invalidate(&self, reason: &str) {
        tracing::info!(reason, "rebuilding the syncer");
        *self.syncer.write().await = Err(format!("reloading — {reason}"));
        // These are vault values too, so a credential change has to drop them or
        // the tracker and the feed keep enforcing the old ones.
        *self.vault_caches.write().await = Arc::default();
        // `lighthouse_state` is not cleared here: its only vault input is the
        // decoy seed, which is minted once and never written by any settings
        // page, so there is no newer value for a rebuild to pick up.
        // Back to the fast retry. Someone has just changed something, so the next
        // attempt is a new question — making them wait out a backoff earned by the
        // *previous* configuration would be the opposite of what they expect.
        self.recovery_failures.store(0, Ordering::Relaxed);
        // Same reasoning: a rebuilt syncer has run no passes yet, so a backoff
        // earned by the syncer this replaces must not carry over.
        self.sync_failures.store(0, Ordering::Relaxed);
        self.wake.notify_one();
    }

    /// How long to wait before the next attempt to build the syncer.
    ///
    /// Doubles per consecutive failure from [`RECOVERY_INTERVAL`], capped at
    /// [`RECOVERY_INTERVAL_MAX`]. A flat 15s retry meant an instance with a master
    /// key but no usable credentials re-ran `Syncer::build` — and with it an Argon2
    /// derivation of ~19 MiB and tens of milliseconds — 5,760 times a day, forever,
    /// on a runtime worker.
    ///
    /// Backing off costs nothing in responsiveness because [`Self::invalidate`]
    /// both resets the counter and wakes the loop, so the moment an operator
    /// actually changes something the next attempt is immediate.
    pub fn recovery_delay(&self) -> Duration {
        let failures = self.recovery_failures.load(Ordering::Relaxed);
        backoff_for(failures)
    }

    /// Record that a sync pass returned successfully, clearing any backoff a
    /// prior failed pass built up.
    pub fn note_sync_success(&self) {
        self.sync_failures.store(0, Ordering::Relaxed);
    }

    /// Record that a sync pass failed outright, so [`Self::sync_retry_delay`]
    /// backs off the next attempt instead of repeating the same failure on a
    /// fixed schedule.
    pub fn note_sync_failure(&self) {
        self.sync_failures.fetch_add(1, Ordering::Relaxed);
    }

    /// How long to wait before the next sync attempt, given `interval` — the
    /// configured (or default) delay between passes.
    ///
    /// Zero failures is `interval` exactly, unlike [`Self::recovery_delay`]
    /// (whose zero-failures floor is [`RECOVERY_INTERVAL`], because there it
    /// answers "how long until the very first attempt"): a healthy instance
    /// with nothing to recover from must sync on the schedule it was
    /// configured with, not race ahead of it every fifteen seconds. Only once
    /// a pass has actually failed does this back off on the same schedule
    /// [`Self::recovery_delay`] backs off a failed *build* on — and never past
    /// `interval` itself, so backoff can only shorten the wait, never lengthen
    /// it. A torrent client or *arr app that comes back after a brief restart
    /// is then retried within seconds rather than whatever is left of a
    /// 15-minute interval.
    pub fn sync_retry_delay(&self, interval: Duration) -> Duration {
        let failures = self.sync_failures.load(Ordering::Relaxed);
        if failures == 0 {
            return interval;
        }
        backoff_for(failures).min(interval)
    }

    /// Sleep for `interval`, or until [`Self::invalidate`] cuts it short.
    ///
    /// The timer is still the floor — a `Syncer::build` that failed because
    /// qBittorrent is down has nothing to wait on, since the service will not
    /// announce its return — but a settings write no longer has to wait for it.
    pub async fn sleep_or_wake(&self, interval: Duration) {
        tokio::select! {
            () = tokio::time::sleep(interval) => {}
            () = self.wake.notified() => {}
        }
    }

    /// The syncer, building it on first success and caching it until invalidated.
    ///
    /// Retried while absent — see [`Self::recovery_delay`] for the schedule. That
    /// repetition is the whole mechanism: [`Syncer::build`] re-reads the vault file
    /// on each attempt, so a credential written through the UI is picked up without
    /// a restart.
    pub async fn ensure_ready(&self) -> Option<Arc<Syncer>> {
        if let Ok(syncer) = &*self.syncer.read().await {
            return Some(Arc::clone(syncer));
        }

        // Short-circuit rather than letting `Syncer::build` run against the salvage.
        // It would fail anyway, but with "neither sonarr nor radarr is configured",
        // which sends the operator looking for a missing URL instead of the typo
        // that actually stopped the file loading.
        if let Some(reason) = self.config_error().await {
            *self.syncer.write().await = Err(format!("{}: {reason}", self.config_path.display()));
            self.recovery_failures.fetch_add(1, Ordering::Relaxed);
            return None;
        }

        let config = self.config().await;
        let store = async { self.store().await.map_err(|reason| anyhow::anyhow!(reason)) };
        match Syncer::build_with_store(&config, self.endpoint(), store).await {
            Ok(syncer) => {
                let syncer = Arc::new(syncer);
                tracing::info!("credentials accepted; reconciliation is available");
                *self.syncer.write().await = Ok(Arc::clone(&syncer));
                self.recovery_failures.store(0, Ordering::Relaxed);
                Some(syncer)
            }
            Err(err) => {
                // `warn`, not `error`: an unpopulated vault is the expected state of
                // a container on its very first start, not a malfunction.
                let reason = format!("{err:#}");
                self.recovery_failures.fetch_add(1, Ordering::Relaxed);
                tracing::warn!(
                    reason,
                    retry_secs = self.recovery_delay().as_secs(),
                    "cannot reconcile yet — fix this and it will be picked up without a restart"
                );
                *self.syncer.write().await = Err(reason);
                None
            }
        }
    }
}

/// The exponential backoff shared by [`ServeState::recovery_delay`] (a failed
/// *build*) and [`ServeState::sync_retry_delay`] (a failed *pass*): doubles
/// from [`RECOVERY_INTERVAL`] per consecutive failure, capped at
/// [`RECOVERY_INTERVAL_MAX`].
fn backoff_for(failures: u32) -> Duration {
    // Saturating, and capped well below the point where the shift itself could
    // overflow.
    let factor = 1_u32.checked_shl(failures.min(16)).unwrap_or(u32::MAX);
    RECOVERY_INTERVAL
        .saturating_mul(factor)
        .min(RECOVERY_INTERVAL_MAX)
}

/// The advertised base as configuration alone resolves it, with an unusable
/// address treated as unset rather than fatal — `serve` must come up either way,
/// and the tracker provider reports the absence with the sentence that names the
/// fix.
///
/// One function for both the startup read and the post-save refresh, so this
/// match is not duplicated for a value this load-bearing.
fn static_base(config: &Config) -> Option<url::Url> {
    match config.advertised_base() {
        Ok(base) => base,
        Err(err) => {
            tracing::warn!(%err, "the advertised address is unusable");
            None
        }
    }
}

/// A plain string secret under `key`, or `None` when it is absent or the
/// vault could not read it.
fn vault_string(vault: &Vault, key: &str) -> Option<String> {
    vault
        .get(key)
        .ok()
        .flatten()
        .map(|secret| secret.expose_secret().to_owned())
}

#[cfg(test)]
pub(crate) mod fixtures {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use crate::test_support::{AlwaysReadyTracker, StubClient};

    /// A config pointing at an empty directory: no vault, no credentials. This is a
    /// fresh container's first start, and it is independent of whether a master key
    /// happens to be set in the test process — with an empty data dir the build
    /// fails either way.
    /// The `TempDir` is returned because it must outlive the test — dropping it
    /// deletes the directory the config points at.
    pub(crate) fn unconfigured() -> (tempfile::TempDir, Arc<ServeState>) {
        crate::test_support::trace();
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            data_dir: dir.path().to_path_buf(),
            ..Config::default()
        };
        let path = dir.path().join("sharerr.toml");
        (dir, Arc::new(ServeState::new(config, path, None)))
    }

    /// The same fresh container, except its `sharerr.toml` did not load at all.
    pub(crate) fn unloadable() -> (tempfile::TempDir, Arc<ServeState>) {
        crate::test_support::trace();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sharerr.toml");
        let state = ServeState::new(
            Config::default(),
            path,
            Some("invalid key `taag`".to_owned()),
        );
        (dir, Arc::new(state))
    }

    /// A config whose database path is a directory rather than a file, so
    /// `Store::open` fails deterministically — the hermetic way to reach a
    /// handler's "store unavailable" branch without depending on real
    /// filesystem permissions.
    pub(crate) fn store_unopenable() -> (tempfile::TempDir, Arc<ServeState>) {
        crate::test_support::trace();
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sharerr.db")).unwrap();
        let config = Config {
            data_dir: dir.path().to_path_buf(),
            ..Config::default()
        };
        let path = dir.path().join("sharerr.toml");
        (dir, Arc::new(ServeState::new(config, path, None)))
    }

    /// `config` in a `Jail` with a master key set, so the vault really opens:
    /// `seed` fills it, then `body` runs against the state. `data_dir` is replaced
    /// with the Jail's directory.
    #[allow(clippy::result_large_err)]
    pub(crate) fn with_open_vault<F, Fut>(
        config: Config,
        seed: impl FnOnce(&mut sharerr_store::Vault),
        body: F,
    ) where
        F: FnOnce(Arc<ServeState>) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        figment::Jail::expect_with(|jail| {
            jail.set_env("SHARERR_MASTER_KEY", "fixture-master-key");
            let config = Config {
                data_dir: jail.directory().to_path_buf(),
                ..config
            };
            let path = jail.directory().join("sharerr.toml");
            let state = Arc::new(ServeState::new(config, path, None));
            tokio::runtime::Runtime::new().unwrap().block_on(async {
                let mut vault = state.open_vault().await.unwrap();
                seed(&mut vault);
                drop(vault);
                body(state).await;
            });
            Ok(())
        });
    }

    /// [`unconfigured`], with its store opened and then closed: `ServeState::store`
    /// keeps handing out the cached handle, and every query on it fails. This
    /// is the fault [`store_unopenable`] cannot inject — a database that
    /// answered at startup and stopped mid-operation — and it reaches the
    /// `Err` arm behind a store call that follows a successful open. The
    /// `TempDir` must outlive the test, as with every other fixture here.
    pub(crate) async fn store_closed() -> (tempfile::TempDir, Arc<ServeState>) {
        let (dir, state) = unconfigured();
        close_store(&state).await;
        (dir, state)
    }

    /// Close `state`'s store pool after a test has seeded it, so the rows
    /// written so far stay readable up to the point the fault is injected.
    /// Every clone of that `Store` shares the pool and stops answering with
    /// it. The syncer [`ready`] builds holds a second pool over the same
    /// file, which this leaves open; close it through `Syncer::store` when
    /// the arm under test sits behind the syncer's own handle.
    pub(crate) async fn close_store(state: &ServeState) {
        state.store().await.unwrap().close().await;
    }

    /// Builds the config/qbit/seeder/syncer plumbing [`ready`] and
    /// [`ready_with_source`] both need, differing only in which library
    /// sources the syncer gets.
    pub(crate) async fn ready_state(
        config: Config,
        dir: &tempfile::TempDir,
        sources: Vec<Box<dyn crate::sync::LibrarySource>>,
    ) -> Arc<ServeState> {
        let path = dir.path().join("sharerr.toml");
        let state = ServeState::new(config.clone(), path, None);

        let client: Arc<dyn sharerr_client::TorrentClient> = Arc::new(StubClient::default());
        let seeder = crate::sync::seed::Seeder {
            client,
            category: "sharerr".to_owned(),
            tag: "sharerr".to_owned(),
            skip_checking: true,
            seeding: sharerr_core::config::SeedingConfig {
                upload_limit_kib: None,
                ratio_limit: None,
                ..config.seeding
            },
            sidecar_roots: Vec::new(),
            torrent_dir: dir.path().to_path_buf(),
            confirmed: Default::default(),
            friends_http: reqwest::Client::new(),
        };
        // Opened from `config.database_path()`, the same path `ServeState::store`
        // itself lazily opens — two independent `Store`/pool handles sharing one
        // file, exactly as `Syncer::build` and `ServeState::store` do in
        // production. An in-memory store here would be its own, permanently
        // empty database, invisible to anything that reaches the store through
        // `state.store()` instead of `state.syncer().store()` — which is exactly
        // what a web handler that looks an item up one way and mutates it
        // through the syncer the other way needs to be a faithful test of.
        let syncer = Syncer::new(
            config.clone(),
            Store::open(&config.database_path(), (&config.retention).into())
                .await
                .unwrap(),
            sources,
            Arc::new(AlwaysReadyTracker) as Arc<dyn sharerr_torrent::TrackerProvider>,
            seeder,
        );
        *state.syncer.write().await = Ok(Arc::new(syncer));

        Arc::new(state)
    }

    /// A container whose syncer has already built successfully — the state
    /// `serve`'s background loop reaches once credentials are accepted, which
    /// neither [`unconfigured`] nor [`unloadable`] ever does. Exists for
    /// `/ready`'s two remaining branches, which only occur once a syncer is
    /// present: the database answering, and the database going away under it.
    ///
    /// No mock server behind the torrent client and no library source: nothing
    /// here runs a sync pass, so the harness `crate::sync::tests` builds for
    /// that would be pure unused weight — this only has to exist as a value.
    /// A pass run against this fixture always fails outright (nothing was
    /// scanned) — see [`ready_with_source`] for the opposite case.
    pub(crate) async fn ready() -> (tempfile::TempDir, Arc<ServeState>) {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            data_dir: dir.path().to_path_buf(),
            ..Config::default()
        };
        let state = ready_state(config, &dir, Vec::new()).await;
        (dir, state)
    }

    /// Same as [`ready`], except the syncer has one `[[library]]` source — a
    /// subdirectory of its own tempdir holding one dotfile, which `library::scan`
    /// skips while walking but which still keeps `fs::read_dir` from seeing an
    /// empty directory. That distinction is load-bearing: `library::scan`
    /// deliberately treats a *truly* empty directory as [`crate::library::ScanError::Empty`]
    /// (an unmounted bind mount must not read as "nothing to share" and withdraw
    /// every existing share), so a genuinely empty directory here would make the
    /// scan fail exactly like [`ready`]'s sourceless syncer does — the dotfile is
    /// what lets the scan complete with zero items instead. Exists for testing the
    /// success arm of `serve`'s background loop, which [`ready`] can never reach.
    pub(crate) async fn ready_with_source() -> (tempfile::TempDir, Arc<ServeState>) {
        let dir = tempfile::tempdir().unwrap();
        let library_path = dir.path().join("library");
        std::fs::create_dir_all(&library_path).unwrap();
        std::fs::write(library_path.join(".keep"), b"").unwrap();
        let config = Config {
            data_dir: dir.path().to_path_buf(),
            library: vec![sharerr_core::config::LibraryConfig {
                path: library_path,
                kind: sharerr_core::config::LibraryKind::Movie,
            }],
            ..Config::default()
        };
        let source: Box<dyn crate::sync::LibrarySource> = Box::new(
            crate::library::DirectoryScanner::new(config.library.clone()),
        );
        let state = ready_state(config, &dir, vec![source]).await;
        (dir, state)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::result_large_err)]

    use super::fixtures::{unconfigured, unloadable};
    use super::*;

    #[tokio::test]
    async fn an_empty_vault_leaves_the_instance_blocked_rather_than_failing() {
        let (_dir, state) = unconfigured();

        assert!(state.ensure_ready().await.is_none());
        assert!(state.syncer.read().await.is_err());
    }

    /// A file that would not load must be *named* as the obstacle. Letting
    /// `Syncer::build` run against the salvaged config instead reports "neither
    /// sonarr nor radarr is configured", which is true of the defaults and sends
    /// the operator hunting for a missing URL rather than the typo.
    #[tokio::test]
    async fn an_unloadable_config_is_the_reported_reason() {
        let (_dir, state) = unloadable();

        assert!(state.ensure_ready().await.is_none());
        let reason = state.blocked_reason().await.expect("must be blocked");
        assert!(reason.contains("taag"), "got {reason:?}");
        assert!(
            !reason.contains("nothing to share"),
            "must not relay Syncer::build's misleading reason: {reason:?}"
        );
    }

    /// A successful save is proof the file parses — `settings::validate` produced
    /// the `Config` being adopted — so the banner has to clear itself. Leaving it
    /// set would tell an operator who just fixed the file that it is still broken.
    #[tokio::test]
    async fn a_successful_save_clears_the_config_error() {
        let (_dir, state) = unloadable();

        state.replace_config(Config::default()).await;

        assert_eq!(state.config_error().await, None);
    }

    /// The regression the web UI depends on. `ensure_ready` caches the first
    /// syncer that builds, so without invalidation a credential *changed* through
    /// the UI would keep using the old value until someone restarted the
    /// container — and the symptom (auth failures against a key you can see is
    /// correct on screen) is deeply confusing.
    ///
    /// Driven from the absent side because building a real syncer needs a live
    /// Sonarr and qBittorrent; what is being asserted is that the cache is cleared
    /// and the reason is replaced, which is the whole of the mechanism.
    #[tokio::test]
    async fn invalidate_clears_the_cached_syncer_and_says_why() {
        let (_dir, state) = unconfigured();
        // Stand in for a syncer that built successfully at some earlier point.
        *state.syncer.write().await = Err("some earlier reason".to_owned());

        state.invalidate("credentials changed").await;

        let reason = match &*state.syncer.read().await {
            Err(reason) => reason.clone(),
            Ok(_) => panic!("invalidate must leave the syncer absent"),
        };
        assert!(reason.contains("credentials changed"), "got {reason:?}");
    }

    /// The wait a user actually experiences after saving a credential.
    ///
    /// Without this cutoff, `invalidate` only marks the syncer stale and the
    /// background loop notices whenever its current sleep expires — which on a
    /// *working* instance is `sync.interval_secs`, 15 minutes by default, though
    /// the status page promises fifteen seconds. The sleep here is an hour: if it
    /// is not cut short, the test hangs rather than passing slowly.
    #[tokio::test]
    async fn invalidating_cuts_short_a_long_sleep() {
        let (_dir, state) = unconfigured();

        let sleeper = {
            let state = Arc::clone(&state);
            tokio::spawn(async move { state.sleep_or_wake(Duration::from_secs(3600)).await })
        };

        // Yield so the sleeper is parked on `notified()` before the permit lands —
        // though `notify_one` stores one either way, which is what makes an
        // invalidation racing a sync impossible to lose.
        tokio::task::yield_now().await;
        state.invalidate("credentials changed").await;

        tokio::time::timeout(Duration::from_secs(5), sleeper)
            .await
            .expect("invalidate must wake the loop, not leave it sleeping")
            .expect("the sleeping task should not panic");
    }

    /// Replacing the config must both take effect and force a rebuild — swapping
    /// one without the other leaves the running syncer wired to the old settings.
    #[tokio::test]
    async fn replacing_the_config_swaps_it_and_invalidates() {
        let (dir, state) = unconfigured();

        let updated = Config {
            data_dir: dir.path().to_path_buf(),
            tag: "renamed".to_owned(),
            ..Config::default()
        };
        state.replace_config(updated).await;

        assert_eq!(state.config().await.tag, "renamed");
        assert!(state.syncer.read().await.is_err());
    }

    /// Login has to work before any credential exists, so the store must open
    /// without the syncer — and stay the same handle once opened.
    #[tokio::test]
    async fn the_store_opens_independently_of_the_syncer() {
        let (_dir, state) = unconfigured();

        state
            .store()
            .await
            .expect("store opens with an empty vault");
        assert!(
            state.syncer.read().await.is_err(),
            "the syncer is still unbuildable, which is the point"
        );
        state.store().await.expect("a second call reuses the pool");
    }

    /// The first retry must still be the fifteen seconds the status page promises;
    /// backing off is only allowed to affect *subsequent* attempts.
    #[tokio::test]
    async fn the_first_retry_is_the_advertised_interval() {
        let (_dir, state) = unconfigured();

        assert_eq!(state.recovery_delay(), RECOVERY_INTERVAL);
    }

    /// The point of the backoff: a permanently blocked instance must stop
    /// re-deriving its Argon2 vault key every fifteen seconds forever.
    #[tokio::test]
    async fn repeated_failures_back_off_and_then_settle_at_the_cap() {
        let (_dir, state) = unloadable();

        // Two failed attempts: 15s, then 30s.
        state.ensure_ready().await;
        assert_eq!(state.recovery_delay(), Duration::from_secs(30));
        state.ensure_ready().await;
        assert_eq!(state.recovery_delay(), Duration::from_secs(60));

        for _ in 0..20 {
            state.ensure_ready().await;
        }
        assert_eq!(
            state.recovery_delay(),
            RECOVERY_INTERVAL_MAX,
            "the delay must be capped, and must not overflow on the way there"
        );
    }

    /// Backoff must never make an operator wait for a change they just made.
    #[tokio::test]
    async fn invalidating_resets_the_backoff() {
        let (_dir, state) = unloadable();

        for _ in 0..5 {
            state.ensure_ready().await;
        }
        assert!(state.recovery_delay() > RECOVERY_INTERVAL);

        state.invalidate("credentials changed").await;

        assert_eq!(state.recovery_delay(), RECOVERY_INTERVAL);
    }

    /// The case that matters most: a healthy instance with nothing to recover
    /// from must sync on schedule, not race ahead of its own configured
    /// interval — unlike `recovery_delay`, zero failures is not a 15s floor
    /// here.
    #[tokio::test]
    async fn a_healthy_instance_waits_the_full_configured_interval() {
        let (_dir, state) = unconfigured();
        let interval = Duration::from_secs(900);

        assert_eq!(state.sync_retry_delay(interval), interval);
    }

    /// The point of the fix: a pass that fails outright is retried within
    /// seconds, not left to wait out the rest of a long configured interval.
    #[tokio::test]
    async fn a_failed_pass_backs_off_instead_of_waiting_the_full_interval() {
        let (_dir, state) = unconfigured();
        let interval = Duration::from_secs(900);

        state.note_sync_failure();
        assert_eq!(state.sync_retry_delay(interval), Duration::from_secs(30));

        state.note_sync_failure();
        assert_eq!(state.sync_retry_delay(interval), Duration::from_secs(60));
    }

    /// Backoff must never make a pass wait *longer* than it would have on a
    /// healthy schedule — only ever shorter. A short configured interval must
    /// cap the backoff rather than the other way around.
    #[tokio::test]
    async fn backed_off_pass_retries_never_exceed_the_configured_interval() {
        let (_dir, state) = unconfigured();
        let interval = Duration::from_secs(45);

        for _ in 0..10 {
            state.note_sync_failure();
        }

        assert_eq!(state.sync_retry_delay(interval), interval);
    }

    /// A pass that succeeds clears whatever backoff earlier failures built up
    /// — the next scheduled pass runs on the normal interval again.
    #[tokio::test]
    async fn a_successful_pass_clears_the_sync_backoff() {
        let (_dir, state) = unconfigured();
        let interval = Duration::from_secs(900);

        state.note_sync_failure();
        state.note_sync_failure();
        assert!(state.sync_retry_delay(interval) < interval);

        state.note_sync_success();

        assert_eq!(state.sync_retry_delay(interval), interval);
    }

    /// Invalidating rebuilds the syncer from scratch, so a backoff earned by
    /// the syncer it replaces must not carry over to the first pass of the new
    /// one.
    #[tokio::test]
    async fn invalidating_also_resets_the_sync_backoff() {
        let (_dir, state) = unconfigured();
        let interval = Duration::from_secs(900);

        state.note_sync_failure();
        state.note_sync_failure();
        assert!(state.sync_retry_delay(interval) < interval);

        state.invalidate("credentials changed").await;

        assert_eq!(state.sync_retry_delay(interval), interval);
    }

    /// `swarms` and `system_status` both hand out one shared handle for the
    /// whole process — asserting `Arc::ptr_eq` is what proves a second call
    /// reuses it rather than building a fresh, disconnected one.
    #[tokio::test]
    async fn swarms_and_system_status_are_shared_handles() {
        let (_dir, state) = unconfigured();

        assert!(Arc::ptr_eq(&state.swarms(), &state.swarms()));
        assert!(Arc::ptr_eq(&state.system_status(), &state.system_status()));
    }

    /// `endpoint_for`/`gluetun_status` must route `Client` to the client-facing
    /// handle, not silently alias the tracker-facing one — the whole reason
    /// the two are separate fields.
    #[tokio::test]
    async fn endpoint_for_and_gluetun_status_route_by_target() {
        let (_dir, state) = unconfigured();

        assert!(Arc::ptr_eq(
            &state.endpoint_for(GluetunTarget::Tracker),
            &state.endpoint()
        ));
        assert!(Arc::ptr_eq(
            &state.endpoint_for(GluetunTarget::Client),
            &state.client_endpoint()
        ));
        assert!(!Arc::ptr_eq(
            &state.endpoint_for(GluetunTarget::Tracker),
            &state.endpoint_for(GluetunTarget::Client)
        ));

        assert!(Arc::ptr_eq(
            &state.gluetun_status(GluetunTarget::Client),
            &state.gluetun_status(GluetunTarget::Client)
        ));
        assert!(!Arc::ptr_eq(
            &state.gluetun_status(GluetunTarget::Tracker),
            &state.gluetun_status(GluetunTarget::Client)
        ));
    }

    /// `request_sync` must not panic when nothing is parked on the wake
    /// notify yet — `notify_one` storing a permit for the next waiter is the
    /// whole point, and calling it with no waiter present is the common case.
    #[tokio::test]
    async fn request_sync_is_harmless_with_no_waiter() {
        let (_dir, state) = unconfigured();
        state.request_sync();
    }

    /// `nudge_endpoint`/`endpoint_refresh_requested` must route by target too
    /// — a tracker-facing push must not wake the client-facing poller.
    #[tokio::test]
    async fn nudge_endpoint_wakes_only_the_matching_target() {
        let (_dir, state) = unconfigured();

        let waiter = {
            let state = Arc::clone(&state);
            tokio::spawn(async move {
                state
                    .endpoint_refresh_requested(GluetunTarget::Client)
                    .await;
            })
        };
        tokio::task::yield_now().await;

        state.nudge_endpoint(GluetunTarget::Tracker);
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            !waiter.is_finished(),
            "a tracker-facing nudge must not wake the client-facing waiter"
        );

        state.nudge_endpoint(GluetunTarget::Client);
        tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("the client-facing nudge must wake it")
            .expect("the waiting task should not panic");
    }

    /// `lighthouse_state` must return `None` without ever touching the vault
    /// when the feature is disabled — the default for an unconfigured
    /// instance, and the branch that keeps a fresh container's `/health`
    /// from paying an Argon2 derivation it does not need.
    #[tokio::test]
    async fn lighthouse_state_is_none_when_disabled() {
        let (_dir, state) = unconfigured();
        assert!(!state.config().await.lighthouse.enabled);
        assert!(state.lighthouse_state().await.is_none());
    }

    /// Every `cached_from_vault`-backed accessor's *success* path needs a real
    /// open vault, which means a real `SHARERR_MASTER_KEY` — safe here (unlike
    /// a plain `std::env::set_var`) because `Jail` scopes it to this closure
    /// and serializes against every other Jail-based test in the binary. `Jail`
    /// itself is not async, hence the plain `#[test]` driving its own runtime
    /// rather than `#[tokio::test]`.
    #[test]
    fn vault_backed_accessors_succeed_and_cache_once_the_vault_opens() {
        figment::Jail::expect_with(|jail| {
            jail.set_env("SHARERR_MASTER_KEY", "a-master-key");
            let config = Config {
                data_dir: jail.directory().to_path_buf(),
                lighthouse: sharerr_core::config::LighthouseConfig {
                    enabled: true,
                    ..Default::default()
                },
                ..Default::default()
            };
            let path = jail.directory().join("sharerr.toml");
            let state = ServeState::new(config, path, None);

            let runtime = tokio::runtime::Runtime::new().unwrap();
            runtime.block_on(async {
                // No token stored yet: `load` runs against a real, empty vault
                // and legitimately returns `None` — this still exercises the
                // `Ok(vault) => load(vault)` success arm, distinct from the
                // vault-unavailable `Err(_) => None` arm covered elsewhere.
                assert!(state.tracker_token().await.is_none());
                // Cached: a second call must not need the vault again. There is
                // no direct way to assert that from outside, so this only
                // guards against a changed return value, not the caching path
                // itself — `cached_from_vault`'s doc comment covers the intent.
                assert!(state.tracker_token().await.is_none());

                // Same shape, same reasoning, no rotation in progress yet.
                assert_eq!(state.tracker_tokens().await.unwrap(), (None, None));
                assert_eq!(state.tracker_tokens().await.unwrap(), (None, None));

                assert!(
                    state
                        .gluetun_api_key(GluetunTarget::Tracker)
                        .await
                        .is_none(),
                    "no gluetun key stored yet"
                );

                assert!(
                    state
                        .notification_url(NotificationUrl::Webhook)
                        .await
                        .is_none(),
                    "no webhook URL stored yet"
                );
                assert!(
                    state
                        .notification_url(NotificationUrl::Webhook)
                        .await
                        .is_none(),
                    "cached: the same answer without the vault"
                );

                let identity = state.gossip_identity().await;
                assert!(identity.is_some(), "an identity is minted on first use");

                let lighthouse = state.lighthouse_state().await;
                assert!(
                    lighthouse.is_some(),
                    "a decoy seed is minted on first use once enabled"
                );
            });
            Ok(())
        });
    }

    /// An advertised host that does not parse is treated as unset: `serve`
    /// must come up either way, and the tracker provider is what names the fix.
    #[test]
    fn an_unusable_advertised_host_reads_as_no_static_base() {
        let config = Config {
            tracker: sharerr_core::config::TrackerConfig {
                advertised_host: Some("not a host".to_owned()),
                ..Config::default().tracker
            },
            ..Config::default()
        };
        assert!(static_base(&config).is_none());
    }
}
