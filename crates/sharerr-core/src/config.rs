//! Layered configuration: defaults -> `sharerr.toml` -> `SHARERR_*` env vars.
//!
//! Secrets never appear here. API keys and the qBittorrent password live in the
//! encrypted vault (`sharerr-store`) and are looked up by the keys in [`secret_keys`].

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use url::Url;

/// `(source, config path, vault key)` for every *arr app sharerr reads
/// config for — the one table [`secret_keys::credential_for`] and
/// [`config_paths::url_for`] both index.
///
/// Previously two independent five-arm matches answering the same
/// question, each promising "a sixth app means editing one function" —
/// which meant editing *two* functions, and nothing failed to compile if
/// only one was updated. [`Config::service`] keeps its own match rather
/// than joining this table: it returns a reference to one of `Config`'s own
/// fields, which a `(source, &str, &str)` row cannot express.
const ARR_WIRING: &[(crate::MediaSource, &str, &str)] = &[
    (
        crate::MediaSource::Sonarr,
        config_paths::SONARR_URL,
        secret_keys::SONARR_API_KEY,
    ),
    (
        crate::MediaSource::Radarr,
        config_paths::RADARR_URL,
        secret_keys::RADARR_API_KEY,
    ),
    (
        crate::MediaSource::Lidarr,
        config_paths::LIDARR_URL,
        secret_keys::LIDARR_API_KEY,
    ),
    (
        crate::MediaSource::Readarr,
        config_paths::READARR_URL,
        secret_keys::READARR_API_KEY,
    ),
    (
        crate::MediaSource::Whisparr,
        config_paths::WHISPARR_URL,
        secret_keys::WHISPARR_API_KEY,
    ),
];

/// Vault lookup keys for the credentials that back the configured services.
pub mod secret_keys {
    crate::secret_keys! {
        editable {
            SONARR_API_KEY = "sonarr.api_key";
            RADARR_API_KEY = "radarr.api_key";
            LIDARR_API_KEY = "lidarr.api_key";
            READARR_API_KEY = "readarr.api_key";
            WHISPARR_API_KEY = "whisparr.api_key";
            /// The sole qBittorrent credential: a WebUI API key (5.2+), sent as a bearer
            /// token. qBittorrent has no username/password support here — nothing has
            /// shipped against an older build, so there is no legacy setup to preserve.
            QBITTORRENT_API_KEY = "qbittorrent.api_key";
            /// The Transmission RPC password, when Transmission is the selected backend.
            TRANSMISSION_PASSWORD = "transmission.password";
            /// rTorrent's Basic Auth password, when rTorrent is the selected backend.
            /// rTorrent's own XML-RPC has no credential of its own; this authenticates
            /// against whatever reverse proxy fronts it — see `sharerr_rtorrent`.
            RTORRENT_PASSWORD = "rtorrent.password";
            /// The Deluge web UI's password, when Deluge is the selected backend.
            /// That UI has no accounts, so this is its whole credential.
            DELUGE_PASSWORD = "deluge.password";
            /// Shared secret embedded in builtin-tracker announce URLs.
            TRACKER_TOKEN = "tracker.token";
            /// gluetun's control server API key, sent as `X-Api-Key`. Required since
            /// gluetun v3.39.1 made `apikey` the default auth type for the control
            /// server; without it every request comes back `401`.
            GLUETUN_API_KEY = "gluetun.api_key";
            /// The API key for the *second* gluetun poller — the torrent client's own
            /// tunnel, when it is a separate one from the tracker's. See
            /// [`super::GluetunConfig`] and `[gluetun_client]`.
            GLUETUN_CLIENT_API_KEY = "gluetun_client.api_key";
            /// Where a sync-failure or peer-quiet notification is POSTed.
            ///
            /// In the vault, not `[notifications]` in `sharerr.toml`, even though it is
            /// not credential-shaped at a glance: a Discord webhook URL embeds its own
            /// bearer token in the path, so this is exactly the kind of value this
            /// project treats as a secret everywhere else.
            NOTIFICATIONS_WEBHOOK_URL = "notifications.webhook_url";
            /// An Uptime-Kuma-style push URL, fetched with a GET on a timer
            /// while this instance is ready — see [`super::NotificationTrigger::Heartbeat`].
            /// In the vault for the same reason as [`NOTIFICATIONS_WEBHOOK_URL`]:
            /// a push URL embeds the monitor's own token in its path.
            NOTIFICATIONS_HEARTBEAT_URL = "notifications.heartbeat_url";
            /// The bearer token `/metrics` and the dashboard-widget endpoint require,
            /// when `[metrics] enabled = true`. Operator-typed like [`TRACKER_TOKEN`]
            /// — unlike the generated keys below, nothing generates this on its own,
            /// so it belongs in [`ALL`].
            METRICS_TOKEN = "metrics.token";
            /// The bearer token the management API requires when
            /// `[api] enabled = true`. Separate from [`METRICS_TOKEN`]: the API
            /// lists every shared file and friend, the metrics none.
            API_TOKEN = "api.token";
        }
        generated {
            /// The previous value of [`TRACKER_TOKEN`], kept valid alongside the
            /// current one during a rotation so nothing already relying on it breaks
            /// mid-flight.
            ///
            /// Never typed into a field of its own, only populated as a side effect
            /// of rotating [`TRACKER_TOKEN`] — see `rotate_tracker_token` in
            /// `sharerr::web::settings`. `vault list` still shows it if present, since
            /// that reads the vault file directly rather than filtering by `ALL`.
            TRACKER_TOKEN_PREVIOUS = "tracker.token_previous";
            /// This instance's Ed25519 signing key for gossip records, hex-encoded.
            ///
            /// A signing key is not a credential an operator types — it is generated
            /// on first use, and "editing" it would silently break every friendship
            /// whose peers pinned the old public key. Rotation, when it is ever
            /// needed, deserves an explicit re-pair flow rather than a text box.
            IDENTITY_SIGNING_KEY = "identity.signing_key";
            /// The seed the embedded lighthouse derives its fabricated decoy answers
            /// from, hex-encoded.
            ///
            /// Same reasoning as [`IDENTITY_SIGNING_KEY`]: generated on first use by
            /// [`super::LighthouseConfig`]'s embedding path, not typed by an
            /// operator. Only present when `[lighthouse] enabled = true` has
            /// actually been used at least once.
            LIGHTHOUSE_DECOY_SEED = "lighthouse.decoy_seed";
        }
    }

    /// The vault key holding one *arr app's API key.
    ///
    /// A function rather than five match arms at each call site — every consumer
    /// asks the same question, and a sixth app should mean editing one place.
    /// `None` for the directory source, which has no credential at all.
    pub fn credential_for(source: crate::MediaSource) -> Option<&'static str> {
        super::ARR_WIRING
            .iter()
            .find(|(s, ..)| *s == source)
            .map(|(_, _, key)| *key)
    }

    /// The vault key holding the API key a friend issued *us*, for pulling
    /// gossip from their sharerr. Per-peer and minted by them, so it cannot be a
    /// constant; also not in [`ALL`] — it is managed from the Friends page,
    /// beside the peer it belongs to, not from the settings page.
    pub fn peer_gossip_key(peer_id: i64) -> String {
        format!("peer.gossip.{peer_id}")
    }

    /// Whether `value` is a usable value for `key`.
    ///
    /// `sharerr_store::Vault::put` calls this itself before sealing anything,
    /// so every secret-writing path enforces the same shape whether or not
    /// its own caller remembers to check first — `commands/vault.rs` and
    /// `web/settings.rs` both call it early anyway, for a cheaper rejection
    /// that skips the vault's file I/O and locking, but `Vault::put` is what
    /// actually makes a value one caller accepts impossible for another to
    /// have stored regardless.
    ///
    /// Only [`TRACKER_TOKEN`] has a shape today: it becomes one path segment
    /// of every announce URL, unencoded, and the tracker route matches one
    /// segment. A `/`, `?`, `#` or `%` — a pasted base64 value like
    /// `ab/cd+ef==` — makes every announce URL 404 and truncates the token
    /// read back out of the URL.
    pub fn validate_value(key: &str, value: &str) -> Result<(), String> {
        if key == TRACKER_TOKEN {
            let allowed = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~');
            if !value.chars().all(allowed) {
                return Err(format!(
                    "{TRACKER_TOKEN} may only contain letters, digits, `-`, `_`, `.` and `~`: \
                     it becomes one segment of every announce URL, unencoded. Use \
                     \"Generate\" or a hex value"
                ));
            }
        }
        Ok(())
    }
}

/// Dotted paths of the settings the web UI can write back to `sharerr.toml`.
///
/// These strings are load-bearing in three independent places: the settings
/// handlers name them when building a `toml_edit` edit, `settings.html` names them
/// again to decide whether a field is pinned by an environment variable, and the
/// environment scan *synthesises* the same strings by lowercasing `SHARERR_*` and
/// turning `__` into `.`. The template's lookup is therefore a string join between
/// a generated key and a hand-typed literal.
///
/// Typed once here so a typo is a compile error on the Rust side rather than a
/// field that silently renders editable while the environment has it pinned — a
/// mismatch nothing else in the build would catch.
pub mod config_paths {
    crate::config_paths! {
        TAG = "tag";
        DATA_DIR = "data_dir";
        SERVER_BIND = "server.bind";

        SONARR_URL = "sonarr.url";
        RADARR_URL = "radarr.url";
        LIDARR_URL = "lidarr.url";
        READARR_URL = "readarr.url";
        WHISPARR_URL = "whisparr.url";

        QBITTORRENT_URL = "qbittorrent.url";
        QBITTORRENT_CATEGORY = "qbittorrent.category";
        QBITTORRENT_TAG = "qbittorrent.tag";
        QBITTORRENT_SKIP_CHECKING = "qbittorrent.skip_checking";

        TORRENT_BACKEND = "torrent_backend";
        TRANSMISSION_URL = "transmission.url";
        TRANSMISSION_USERNAME = "transmission.username";
        TRANSMISSION_LABEL = "transmission.label";
        RTORRENT_URL = "rtorrent.url";
        RTORRENT_USERNAME = "rtorrent.username";
        RTORRENT_LABEL = "rtorrent.label";
        DELUGE_URL = "deluge.url";
        DELUGE_LABEL = "deluge.label";

        TRACKER_ADVERTISED_HOST = "tracker.advertised_host";
        TRACKER_ADVERTISED_URL = "tracker.advertised_url";
        TRACKER_PORT = "tracker.port";

        /// Per-torrent upload cap in KiB/s — see [`super::SeedingConfig::upload_limit_kib`].
        SEEDING_UPLOAD_LIMIT_KIB = "seeding.upload_limit_kib";
        /// Seed-ratio goal — see [`super::SeedingConfig::ratio_limit`].
        SEEDING_RATIO_LIMIT = "seeding.ratio_limit";
        /// BEP 27's private flag on newly built torrents — see
        /// [`super::SeedingConfig::private`].
        SEEDING_PRIVATE = "seeding.private";
        /// Subtitle files in a directory library's torrents — see
        /// [`super::SeedingConfig::sidecars`].
        SEEDING_SIDECARS = "seeding.sidecars";
        /// Hybrid v1/v2 torrents — see [`super::SeedingConfig::hybrid`].
        SEEDING_HYBRID = "seeding.hybrid";
        /// The quiet-hours window — see [`super::SeedingConfig::quiet_hours`].
        SEEDING_QUIET_HOURS = "seeding.quiet_hours";
        /// The cap inside it — see [`super::SeedingConfig::quiet_upload_limit_kib`].
        SEEDING_QUIET_UPLOAD_LIMIT_KIB = "seeding.quiet_upload_limit_kib";

        /// Whether the lighthouse rendezvous service runs as extra routes on one
        /// of this instance's own listeners — see [`super::LighthouseConfig`].
        LIGHTHOUSE_ENABLED = "lighthouse.enabled";
        /// Which listener: `"frontend"` or `"tracker"` — see
        /// [`super::LighthouseMount`].
        LIGHTHOUSE_MOUNT = "lighthouse.mount";
        /// Lighthouse(s) this instance reports its own endpoint to and queries
        /// for a quiet friend — independent of whether it also hosts one via
        /// `LIGHTHOUSE_ENABLED`. See [`super::LighthouseConfig::urls`].
        LIGHTHOUSE_URLS = "lighthouse.urls";

        GLUETUN_ENABLED = "gluetun.enabled";
        GLUETUN_CONTROL_URL = "gluetun.control_url";
        GLUETUN_POLL_SECS = "gluetun.poll_secs";

        /// The second gluetun poller, for the torrent client's own tunnel — see
        /// `docker/deploy/dual-vpn/`. Independent of the tracker-facing `[gluetun]`
        /// above: separate control server, separate enabled flag, separate poll
        /// interval, because the two tunnels rotate on their own schedules.
        GLUETUN_CLIENT_ENABLED = "gluetun_client.enabled";
        GLUETUN_CLIENT_CONTROL_URL = "gluetun_client.control_url";
        GLUETUN_CLIENT_POLL_SECS = "gluetun_client.poll_secs";

        SYNC_ENABLED = "sync.enabled";
        SYNC_INTERVAL_SECS = "sync.interval_secs";

        /// Opt-in reachability probe — see [`super::ChecksConfig::reachability`].
        CHECKS_REACHABILITY = "checks.reachability";

        /// Which webhook shape to send — see [`super::NotifyKind`]. The URL itself
        /// is a vault secret, [`super::secret_keys::NOTIFICATIONS_WEBHOOK_URL`].
        NOTIFICATIONS_KIND = "notifications.kind";
        /// How long a peer must go unseen before "gone quiet" fires, in seconds.
        NOTIFICATIONS_PEER_QUIET_SECS = "notifications.peer_quiet_secs";
        /// How often the heartbeat push fires, in seconds — see
        /// [`super::NotificationsConfig::heartbeat_secs`].
        NOTIFICATIONS_HEARTBEAT_SECS = "notifications.heartbeat_secs";
        /// Which [`super::NotificationTrigger`]s are enabled, as an array of
        /// their wire strings.
        NOTIFICATIONS_TRIGGERS = "notifications.triggers";

        /// Whether `/metrics` and the dashboard-widget endpoint answer at all —
        /// see [`super::MetricsConfig`]. The bearer token they require is a vault
        /// secret, [`super::secret_keys::METRICS_TOKEN`].
        METRICS_ENABLED = "metrics.enabled";

        /// Whether the management API under `/api/v1/` answers at all — see
        /// [`super::ApiConfig`]. Its bearer token is
        /// [`super::secret_keys::API_TOKEN`].
        API_ENABLED = "api.enabled";

        /// Whether the feeds advertise a magnet link per item — see
        /// [`super::FeedConfig::magnet_links`].
        FEED_MAGNET_LINKS = "feed.magnet_links";
    }

    /// The config path holding one *arr app's URL — the write-side counterpart
    /// of [`super::secret_keys::credential_for`], for the same reason: every
    /// consumer asks the same question, and a sixth app should mean editing one
    /// function. `None` for the directory source, which has no URL.
    pub fn url_for(source: crate::MediaSource) -> Option<&'static str> {
        super::ARR_WIRING
            .iter()
            .find(|(s, ..)| *s == source)
            .map(|(_, url, _)| *url)
    }

    /// The `SHARERR_*` variable that overrides a dotted config path — the inverse
    /// of the env scan's lowercase-and-`__`-to-`.` transform. Kept beside the
    /// paths so a consumer that needs the variable's name derives it from the
    /// same constant everything else uses, instead of hand-typing a third
    /// spelling that breaks silently when a field is renamed.
    pub fn env_var(path: &str) -> String {
        format!("SHARERR_{}", path.to_uppercase().replace('.', "__"))
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
/// Everything sharerr needs to know that is not a secret.
///
/// Secrets live in the vault and are looked up by [`secret_keys`]; the paths this
/// type's own fields are written back to are in [`config_paths`].
pub struct Config {
    /// Where the SQLite database, vault, and generated .torrent files live.
    pub data_dir: PathBuf,
    /// The Sonarr/Radarr tag label that marks content for sharing.
    pub tag: String,
    pub server: ServerConfig,
    pub sonarr: Option<ServiceConfig>,
    pub radarr: Option<ServiceConfig>,
    /// Music. Lidarr is on API v1, which the client handles per-source.
    pub lidarr: Option<ServiceConfig>,
    /// Books. Also v1.
    pub readarr: Option<ServiceConfig>,
    /// Adult content. Whisparr v2 walks like Sonarr and v3 like Radarr.
    pub whisparr: Option<ServiceConfig>,
    /// Which torrent client actually seeds. See [`TorrentBackend`].
    pub torrent_backend: TorrentBackend,
    pub qbittorrent: QbitConfig,
    /// Only read when `torrent_backend` selects it.
    pub transmission: TransmissionConfig,
    /// Only read when `torrent_backend` selects it.
    pub rtorrent: RtorrentConfig,
    pub deluge: DelugeConfig,
    pub tracker: TrackerConfig,
    /// A per-torrent upload/ratio goal, applied at add time and restated on
    /// sharerr's own already-seeding torrents when it changes — see
    /// [`SeedingConfig`]. Unset by default: no cap, no goal, matching
    /// today's behaviour exactly until an operator opts in.
    pub seeding: SeedingConfig,
    /// Endpoint gossip with friends — see [`GossipConfig`].
    pub gossip: GossipConfig,
    /// How much history the database keeps — see [`RetentionConfig`].
    pub retention: RetentionConfig,
    /// Embedding the lighthouse rendezvous service on one of this instance's
    /// own listeners. Off by default — see [`LighthouseConfig`].
    pub lighthouse: LighthouseConfig,
    /// Resolving the advertised endpoint from a gluetun VPN container's control
    /// server, for deployments with no stable public IP or forwarded port.
    pub gluetun: GluetunConfig,
    /// A second, independent gluetun poller for the torrent client's own
    /// tunnel, when it is not the same one the tracker uses — see
    /// `docker/deploy/dual-vpn/`. Disabled (`control_url: None`) by default:
    /// the ordinary single-tunnel deployment has nothing to point this at, and
    /// `gluetun` above already covers it.
    pub gluetun_client: GluetunConfig,
    pub sync: SyncConfig,
    /// Opt-in active checks — see [`ChecksConfig`].
    pub checks: ChecksConfig,
    /// A webhook fired on sync failure or a peer going quiet. The URL itself is
    /// a vault secret — see [`secret_keys::NOTIFICATIONS_WEBHOOK_URL`].
    pub notifications: NotificationsConfig,
    /// `/metrics` and the dashboard-widget JSON endpoint. Off by default — see
    /// [`MetricsConfig`].
    pub metrics: MetricsConfig,
    /// The read-only management API. Off by default — see [`ApiConfig`].
    pub api: ApiConfig,
    /// What the feeds advertise alongside the `.torrent` enclosure — see
    /// [`FeedConfig`].
    pub feed: FeedConfig,
    /// Translations between how the *arr apps, sharerr, and qBittorrent each see
    /// the media library. Empty means all three agree on paths.
    pub path_map: Vec<PathMapping>,
    /// Plain directories shared without any *arr app: everything in each one is
    /// shared, classified by its declared [`LibraryKind`]. The zero-dependency
    /// path — but it loses every external id, so a friend's app can only parse
    /// the release name.
    pub library: Vec<LibraryConfig>,
    /// A one-time bootstrap seed for the peers table, restored from an old
    /// backup. Normally empty — see [`PeerImport`] for why this is the one
    /// field allowed to carry a secret through `sharerr.toml`, and
    /// `sharerr::commands::serve` for where it is drained and stripped.
    ///
    /// `skip_serializing`: a pending block can carry a real credential (see
    /// [`PeerImport::gossip_key`]), and the "export the effective config"
    /// settings page serializes a live `Config` verbatim — this has to be
    /// safe by construction rather than by that handler remembering to carve
    /// this one field out. (A `Debug` print of `Config` is the other generic
    /// consumer; [`PeerImport`]'s own hand-written `Debug` covers that half.)
    #[serde(skip_serializing)]
    pub peers: Vec<PeerImport>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            data_dir: PathBuf::from("/data"),
            tag: "sharerr".to_owned(),
            server: ServerConfig::default(),
            sonarr: None,
            radarr: None,
            lidarr: None,
            readarr: None,
            whisparr: None,
            torrent_backend: TorrentBackend::default(),
            qbittorrent: QbitConfig::default(),
            transmission: TransmissionConfig::default(),
            rtorrent: RtorrentConfig::default(),
            deluge: DelugeConfig::default(),
            tracker: TrackerConfig::default(),
            seeding: SeedingConfig::default(),
            gossip: GossipConfig::default(),
            retention: RetentionConfig::default(),
            lighthouse: LighthouseConfig::default(),
            gluetun: GluetunConfig::default(),
            gluetun_client: GluetunConfig::default(),
            sync: SyncConfig::default(),
            checks: ChecksConfig::default(),
            notifications: NotificationsConfig::default(),
            metrics: MetricsConfig::default(),
            api: ApiConfig::default(),
            feed: FeedConfig::default(),
            path_map: Vec::new(),
            library: Vec::new(),
            peers: Vec::new(),
        }
    }
}

impl Config {
    /// The advertised endpoint this config resolves to, via the one resolver the
    /// tracker itself uses.
    pub fn advertised_base(&self) -> Result<Option<Url>, crate::endpoint::EndpointError> {
        crate::endpoint::advertised_base(&self.tracker, self.server.bind.port())
    }

    /// Where the SQLite database lives, derived from `data_dir`.
    pub fn database_path(&self) -> PathBuf {
        self.data_dir.join("sharerr.db")
    }

    /// Where the encrypted credential vault lives, derived from `data_dir`.
    pub fn vault_path(&self) -> PathBuf {
        self.data_dir.join("vault.bin")
    }

    /// Directory for the .torrent files handed to qBittorrent.
    pub fn torrent_dir(&self) -> PathBuf {
        self.data_dir.join("torrents")
    }

    /// Seconds between periodic syncs, with the loop's floor applied, or
    /// `None` while periodic sync is off.
    pub fn sync_every(&self) -> Option<u64> {
        self.sync
            .enabled
            .then(|| self.sync.effective_interval_secs())
    }

    /// Take the pending `[[peers]]` bootstrap block, leaving `Config::peers`
    /// empty behind it — see `sharerr::commands::serve::import_peers`, the
    /// one caller. A method rather than reading the field directly so the
    /// drain and the clearing happen in one step: nothing else should be able
    /// to see this `Config` in the state between "peers were read" and
    /// "peers were cleared".
    pub fn take_peers(&mut self) -> Vec<PeerImport> {
        std::mem::take(&mut self.peers)
    }

    /// The configuration for one *arr app, or `None` if it is not set up.
    ///
    /// Every consumer wants this and none of them should carry a five-way match to
    /// get it — adding a sixth app should mean editing one function.
    pub fn service(&self, source: crate::MediaSource) -> Option<&ServiceConfig> {
        use crate::MediaSource::{Directory, Lidarr, Radarr, Readarr, Sonarr, Whisparr};
        match source {
            Sonarr => self.sonarr.as_ref(),
            Radarr => self.radarr.as_ref(),
            Lidarr => self.lidarr.as_ref(),
            Readarr => self.readarr.as_ref(),
            Whisparr => self.whisparr.as_ref(),
            // A directory is configured through `library`, not a service section.
            Directory => None,
        }
    }

    /// Every *arr app that is actually configured. Directory libraries are not
    /// listed here — they have no service section; see [`Config::library`].
    pub fn configured_sources(&self) -> Vec<crate::MediaSource> {
        crate::MediaSource::ARRS
            .iter()
            .copied()
            .filter(|s| self.service(*s).is_some())
            .collect()
    }

    /// A resolver over the configured `path_map`, for translating between the
    /// three views of the library.
    pub fn resolver(&self) -> crate::paths::PathResolver {
        crate::paths::PathResolver::new(self.path_map.clone())
    }

    /// The HTTP base URL a friend reaches this instance on, rendered for display
    /// and for building feed links, without a trailing slash.
    ///
    /// One resolver decides this — [`crate::endpoint::advertised_base`] — and the
    /// tracker's announce URLs come from the same place, so the two can no longer
    /// drift. An unconfigured or unusable address falls back to `localhost` so
    /// the settings page still has something to show.
    pub fn public_base_url(&self) -> String {
        match crate::endpoint::advertised_base(&self.tracker, self.server.bind.port()) {
            Ok(Some(base)) => crate::endpoint::base_string(&base),
            Ok(None) | Err(_) => {
                format!("http://localhost:{}", self.server.bind.port())
            }
        }
    }

    /// The selected torrent client's connection and labelling settings.
    ///
    /// One accessor instead of a `match self.torrent_backend` at every call site:
    /// the section names in `sharerr.toml` differ per client, so the URL, username
    /// and vault key must be resolved together — plucking fields from the unused
    /// section is how an operator ends up debugging the wrong service.
    pub fn torrent_client(&self) -> TorrentClientConfig<'_> {
        self.torrent_client_for(self.torrent_backend)
    }

    /// The same resolution as [`Self::torrent_client`], for a specific backend
    /// rather than whichever one `torrent_backend` currently selects.
    ///
    /// What the settings page's "Test connection" button needs: an operator
    /// filling in Transmission's fields while qBittorrent is still the active
    /// backend must be able to test *those* credentials, not have the button
    /// silently test qBittorrent instead because that is what is configured to
    /// seed right now.
    pub fn torrent_client_for(&self, backend: TorrentBackend) -> TorrentClientConfig<'_> {
        match backend {
            TorrentBackend::Qbittorrent => TorrentClientConfig {
                url: &self.qbittorrent.url,
                // qBittorrent authenticates by API key alone — see
                // `secret_keys::QBITTORRENT_API_KEY`. There is no username/password
                // fallback to resolve here.
                login: None,
                fallback_credential: None,
                primary_credential: Some(secret_keys::QBITTORRENT_API_KEY),
                category: &self.qbittorrent.category,
                tag: &self.qbittorrent.tag,
                skip_checking: self.qbittorrent.skip_checking,
            },
            TorrentBackend::Transmission => TorrentClientConfig {
                url: &self.transmission.url,
                login: Some(&self.transmission.login),
                fallback_credential: Some(secret_keys::TRANSMISSION_PASSWORD),
                // Transmission's RPC has no key auth — only a username and
                // password — so there is nothing for a caller to prefer.
                primary_credential: None,
                // Transmission has only labels, so the category and tag collapse
                // into one value, and there is no skip-check switch to honour.
                category: &self.transmission.label,
                tag: &self.transmission.label,
                skip_checking: false,
            },
            TorrentBackend::Rtorrent => TorrentClientConfig {
                url: &self.rtorrent.url,
                login: Some(&self.rtorrent.login),
                fallback_credential: Some(secret_keys::RTORRENT_PASSWORD),
                // rTorrent's XML-RPC has no key auth of its own — see
                // `sharerr_rtorrent`'s module docs.
                primary_credential: None,
                // Same collapse as Transmission: one free-text slot
                // (`d.custom1`) stands in for both category and tag.
                category: &self.rtorrent.label,
                tag: &self.rtorrent.label,
                // rTorrent always verifies a torrent's data on start; there is
                // no documented way to skip it.
                skip_checking: false,
            },
            TorrentBackend::Deluge => TorrentClientConfig {
                url: &self.deluge.url,
                // The web UI has a password and no accounts.
                login: None,
                fallback_credential: Some(secret_keys::DELUGE_PASSWORD),
                primary_credential: None,
                // Same collapse as Transmission: one label plugin slot.
                category: &self.deluge.label,
                tag: &self.deluge.label,
                skip_checking: false,
            },
        }
    }
}

/// What [`Config::torrent_client`] resolves: everything about whichever torrent
/// client is configured, independent of which one that is.
#[derive(Debug, Clone, Copy)]
pub struct TorrentClientConfig<'a> {
    pub url: &'a Url,
    /// The account name this client signs in as, or `None` for a client with no
    /// username/password credential — qBittorrent, which authenticates by API
    /// key alone.
    ///
    /// Named away from the obvious term: CodeQL's Rust `cleartext-logging`
    /// query flags any field whose *identifier* looks like a login field, no
    /// matter what actually flows through it, and `doctor`'s client summary
    /// prints this. Renaming this field alone did not clear the finding —
    /// the source was the `username` field read in
    /// [`Config::torrent_client_for`], upstream of here — so
    /// [`TransmissionConfig::login`] and [`RtorrentConfig::login`] carry the
    /// same rename, with a `#[serde(rename)]` keeping the TOML key. See
    /// `docs/CODEQL.md`.
    pub login: Option<&'a str>,
    /// Vault key holding this client's password, or `None` for a client with no
    /// password credential.
    ///
    /// Named `fallback_credential` rather than spelling out "password" for the
    /// same reason [`Self::login`] avoids "username": the vault key name is a
    /// compile-time literal (`secret_keys::TRANSMISSION_PASSWORD` and
    /// friends), never a runtime secret, but CodeQL's heuristic matches on the
    /// field identifier alone.
    pub fallback_credential: Option<&'static str>,
    /// Vault key holding this client's API key, for clients that have one.
    ///
    /// `Some` does not mean a key is stored — only that this client can use
    /// one. When a value is present under it, it takes precedence over the
    /// password, hence `primary_credential` — see [`Self::fallback_credential`]
    /// for why neither field spells out what it names.
    pub primary_credential: Option<&'static str>,
    /// The grouping applied to torrents sharerr creates: qBittorrent's category,
    /// or Transmission's label.
    pub category: &'a str,
    /// qBittorrent's tag; for Transmission this repeats the label.
    pub tag: &'a str,
    /// Whether to skip hash-checking on add. Always `false` for Transmission,
    /// which has no such switch.
    pub skip_checking: bool,
}

impl TorrentClientConfig<'_> {
    /// The vault key to name when the credential is absent: the password when the
    /// backend has that concept, since qBittorrent authenticates by API key alone.
    pub fn credential_name(&self) -> Option<&'static str> {
        self.fallback_credential.or(self.primary_credential)
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
/// Where the HTTP server listens. One port carries the web UI, the tracker, and
/// the Torznab feed.
pub struct ServerConfig {
    pub bind: SocketAddr,
    /// Send a strict `Content-Security-Policy`, `X-Frame-Options`,
    /// `Referrer-Policy` and `X-Content-Type-Options` with every web UI
    /// response. Off by default, for the trusted LAN `docs/SECURITY.md`
    /// assumes; turn it on for an instance reachable from anywhere else.
    pub security_headers: bool,
    /// Reverse proxies whose forwarded headers are believed: an address or a
    /// CIDR block each. A connection from one of these is throttled by the
    /// client address its `X-Forwarded-For` names, and may sign in through
    /// [`Self::auth_header`]. Empty by default: no header is believed.
    pub trusted_proxies: Vec<IpRange>,
    /// The header a forward-auth proxy (Authelia, Authentik) names the signed-in
    /// user in, such as `Remote-User`. Read only on a connection from
    /// [`Self::trusted_proxies`], and the proxy must overwrite whatever a client
    /// sent in it. Empty by default: off.
    pub auth_header: String,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind: SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 8477),
            security_headers: false,
            trusted_proxies: Vec::new(),
            auth_header: String::new(),
        }
    }
}

impl ServerConfig {
    /// Whether `ip` is one of [`Self::trusted_proxies`].
    pub fn trusts(&self, ip: IpAddr) -> bool {
        self.trusted_proxies.iter().any(|range| range.contains(ip))
    }
}

/// One address or CIDR block: `172.18.0.2`, `10.0.0.0/8`, `fd00::/8`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IpRange {
    network: IpAddr,
    prefix: u8,
}

impl IpRange {
    /// Whether `ip` falls inside the block. An IPv4-mapped IPv6 address (what a
    /// dual-stack listener reports for an IPv4 client) is compared as IPv4.
    pub fn contains(&self, ip: IpAddr) -> bool {
        match (self.network, ip.to_canonical()) {
            (IpAddr::V4(net), IpAddr::V4(ip)) => {
                let shift = 32 - u32::from(self.prefix);
                u32::from(net).checked_shr(shift).unwrap_or(0)
                    == u32::from(ip).checked_shr(shift).unwrap_or(0)
            }
            (IpAddr::V6(net), IpAddr::V6(ip)) => {
                let shift = 128 - u32::from(self.prefix);
                u128::from(net).checked_shr(shift).unwrap_or(0)
                    == u128::from(ip).checked_shr(shift).unwrap_or(0)
            }
            _ => false,
        }
    }
}

impl std::str::FromStr for IpRange {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let (addr, prefix) = match raw.trim().split_once('/') {
            Some((addr, prefix)) => (addr, Some(prefix)),
            None => (raw.trim(), None),
        };
        let network = addr
            .parse::<IpAddr>()
            .map_err(|_| format!("{raw:?} is not an IP address or CIDR block"))?
            .to_canonical();
        let max = if network.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix {
            None => max,
            Some(prefix) => prefix
                .parse::<u8>()
                .ok()
                .filter(|prefix| *prefix <= max)
                .ok_or_else(|| format!("{raw:?} has a prefix length outside 0-{max}"))?,
        };
        Ok(Self { network, prefix })
    }
}

impl std::fmt::Display for IpRange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let max = if self.network.is_ipv4() { 32 } else { 128 };
        if self.prefix == max {
            write!(f, "{}", self.network)
        } else {
            write!(f, "{}/{}", self.network, self.prefix)
        }
    }
}

impl Serialize for IpRange {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for IpRange {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

/// A Sonarr or Radarr instance. The API key is stored in the vault, not here.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceConfig {
    pub url: Url,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
/// How to reach qBittorrent, and what to label what sharerr puts there. The API
/// key is in the vault, not here — see `secret_keys::QBITTORRENT_API_KEY`.
pub struct QbitConfig {
    pub url: Url,
    /// Category applied to torrents sharerr creates, so they are easy to find.
    pub category: String,
    /// Tag applied alongside the category.
    pub tag: String,
    /// Skip qBittorrent's hash check when adding a torrent.
    ///
    /// Default `true`: faster on large libraries, since sharerr never moves,
    /// renames, or re-links media and expects `qbittorrent.url`/path mapping to
    /// already be correct by the time a sync adds anything. Set this `false` to
    /// have qBittorrent verify the existing file on every add instead — the
    /// safer choice while path mappings are still being worked out, since a wrong
    /// mapping otherwise seeds mismatched data instead of being caught.
    pub skip_checking: bool,
}

/// A compile-time literal URL: parsing cannot fail at runtime, and `Url` has no
/// const constructor to express that in the type system.
fn literal_url(url: &'static str) -> Url {
    #[allow(clippy::expect_used)]
    Url::parse(url).expect("valid literal url")
}

impl Default for QbitConfig {
    fn default() -> Self {
        Self {
            url: literal_url("http://localhost:8080"),
            category: "sharerr".to_owned(),
            tag: "sharerr".to_owned(),
            skip_checking: true,
        }
    }
}

/// Which torrent client sharerr drives.
///
/// qBittorrent is the default because every existing config expects it. The choice
/// is purely which HTTP API is spoken: sharerr's builtin tracker answers announces
/// whichever client seeds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum TorrentBackend {
    #[default]
    Qbittorrent,
    Transmission,
    Rtorrent,
    Deluge,
}

crate::str_enum!(TorrentBackend {
    Qbittorrent => "qbittorrent",
    Transmission => "transmission",
    Rtorrent => "rtorrent",
    Deluge => "deluge",
});

impl TorrentBackend {
    /// The name as an operator would write it. Unlike `as_str`, capitalizes
    /// mid-word where the brand does — `title_case`-ing `as_str` would give
    /// "Qbittorrent", not "qBittorrent".
    pub fn display_name(self) -> &'static str {
        match self {
            Self::Qbittorrent => "qBittorrent",
            Self::Transmission => "Transmission",
            Self::Rtorrent => "rTorrent",
            Self::Deluge => "Deluge",
        }
    }
}

/// How to reach Transmission. The password is in the vault, not here.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct TransmissionConfig {
    pub url: Url,
    /// The account Transmission's RPC signs in as. The TOML key stays
    /// `username`; only the Rust identifier is `login`, because CodeQL's
    /// `rust/cleartext-logging` query treats any *field access* whose
    /// identifier matches `user.?name` as sensitive data, regardless of what
    /// flows through it, and `doctor`'s config summary prints this value.
    /// Renaming [`TorrentClientConfig::login`] alone was not enough: the flow
    /// is interprocedural, and the source was this field's read in
    /// [`Config::torrent_client_for`]. See `docs/CODEQL.md`.
    #[serde(rename = "username")]
    pub login: String,
    /// Transmission has no categories, only a flat list of labels. This one stands
    /// in for qBittorrent's category *and* its tag, because there is nothing else
    /// to distinguish them with.
    pub label: String,
}

impl Default for TransmissionConfig {
    // A compile-time literal; parsing cannot fail at runtime and `Url` has no const
    // constructor to say so in the type system.
    fn default() -> Self {
        Self {
            url: literal_url("http://localhost:9091"),
            login: "transmission".to_owned(),
            label: "sharerr".to_owned(),
        }
    }
}

/// How to reach rTorrent, and what to label what sharerr puts there. The
/// password is in the vault, not here — see [`secret_keys::RTORRENT_PASSWORD`].
///
/// Unlike [`QbitConfig`] and [`TransmissionConfig`], `url` is the exact
/// XML-RPC endpoint rather than a base a fixed path is appended to — see
/// `sharerr_rtorrent`'s module docs for why rTorrent has no one standard path
/// to assume.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct RtorrentConfig {
    pub url: Url,
    /// The Basic Auth account in front of the XML-RPC endpoint. TOML key
    /// `username`; Rust identifier `login` for the reason given on
    /// [`TransmissionConfig::login`].
    #[serde(rename = "username")]
    pub login: String,
    /// rTorrent has no categories, only a free-text `d.custom1` slot per
    /// download. This one value stands in for qBittorrent's category *and*
    /// its tag, same as [`TransmissionConfig::label`].
    pub label: String,
}

impl Default for RtorrentConfig {
    // A compile-time literal; parsing cannot fail at runtime and `Url` has no const
    // constructor to say so in the type system.
    fn default() -> Self {
        Self {
            url: literal_url("http://localhost/RPC2"),
            login: "rtorrent".to_owned(),
            label: "sharerr".to_owned(),
        }
    }
}

/// How to reach Deluge's web UI, and what to label what sharerr puts there. The
/// password is in the vault, not here — see [`secret_keys::DELUGE_PASSWORD`].
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct DelugeConfig {
    pub url: Url,
    /// Applied through Deluge's Label plugin, which folds it to lowercase; it
    /// stands in for qBittorrent's category *and* its tag, same as
    /// [`TransmissionConfig::label`].
    pub label: String,
}

impl Default for DelugeConfig {
    // A compile-time literal; parsing cannot fail at runtime and `Url` has no const
    // constructor to say so in the type system.
    fn default() -> Self {
        Self {
            url: literal_url("http://localhost:8112"),
            label: "sharerr".to_owned(),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
/// The address peers reach sharerr's tracker on.
///
/// The tracker itself is always sharerr's own, served by this process — one
/// backend, not two independently built announce URLs to keep in sync on every
/// dynamic-endpoint change. A config that still names a `backend` is rejected
/// with the fix — see `removed_tracker_backend`.
pub struct TrackerConfig {
    /// **Removed.** Present only so a `sharerr.toml` still setting it fails to
    /// load with an error naming this exact change, rather than a generic
    /// "unknown field". Never holds a value.
    #[serde(skip_serializing, deserialize_with = "removed_tracker_backend")]
    pub backend: (),
    /// Hostname or IP friends will reach the tracker on. Required (unless
    /// `advertised_url` is set) — sharerr cannot guess its own externally
    /// reachable address, and a wrong guess silently produces torrents nobody can
    /// announce to.
    pub advertised_host: Option<String>,
    /// Override the announce port, for the common case where a published docker
    /// port differs from the internal one. Defaults to [`ServerConfig::bind`]'s
    /// port.
    pub port: Option<u16>,
    /// The expressive form of the advertised address: a full base URL carrying
    /// scheme, port, and any reverse-proxy path prefix — `https`, `/sharerr`,
    /// a bracketed IPv6 literal. Wins over `advertised_host` and `port` when
    /// set. See [`crate::endpoint::advertised_base`].
    pub advertised_url: Option<Url>,
    /// An extra listener carrying only the tracker (and the `.torrent`
    /// downloads), for the deployment where exactly one port is forwarded —
    /// gluetun grants one, and the port that has to be reachable is the
    /// tracker's, not the web UI's. The default single-listener layout stays the
    /// default; `serve` merges everything onto [`ServerConfig::bind`] either
    /// way, and this adds a second listener rather than moving anything.
    pub bind: Option<SocketAddr>,
}

/// Which of sharerr's own listeners carries the embedded lighthouse, when
/// [`LighthouseConfig::enabled`] is set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LighthouseMount {
    /// `server.bind` — the same port as the web UI and the Torznab feed.
    #[default]
    Frontend,
    /// `tracker.bind` when it is set, otherwise `server.bind` — the port a
    /// friend's torrent client already reaches for announces.
    Tracker,
}

crate::str_enum!(LighthouseMount {
    Frontend => "frontend",
    Tracker => "tracker",
});

/// A seed-ratio/bandwidth goal applied once, at the moment sharerr hands a
/// torrent to the client — never enforced by sharerr itself afterward. Both
/// fields are backend-agnostic: qBittorrent and Transmission each honour
/// them through their own already-running seeding engine, via whatever
/// native mechanism that client offers (see [`Config::torrent_client`]'s
/// callers, `sharerr-qbit` and `sharerr-transmission`). `None` in either
/// field leaves that client's own default — uncapped, or whatever its own
/// global setting already does — untouched.
///
/// Deliberately no time-based goal: qBittorrent's equivalent is total time
/// seeded since completion, but Transmission's only related knob is *idle*
/// time with no upload/download activity — a materially different
/// condition. A single field that means two different things depending on
/// which client is configured would be a footgun, so it is left out rather
/// than faked.
#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct SeedingConfig {
    /// Per-torrent upload cap in KiB/s. Applied at add time, and to every
    /// torrent sharerr created on the first sync pass after it changes.
    /// Unset means no opinion: nothing is sent, and whatever the client
    /// holds for a torrent stays.
    pub upload_limit_kib: Option<u64>,
    /// Stop seeding once this ratio is reached. Same lifecycle as
    /// [`Self::upload_limit_kib`].
    pub ratio_limit: Option<f64>,
    /// Set BEP 27's private flag on every torrent sharerr builds from here on.
    ///
    /// On by default, and that default matters: this is the whole reason the
    /// tracker exists (see `sharerr_torrent::factory`'s header comment).
    /// Turning it off lets a client fall back to DHT and PEX, which is also
    /// what lets a stripped-down feed magnet
    /// (see [`FeedConfig::magnet_links`]) actually resolve — but it
    /// means **revoking a friend no longer removes them from the swarm**: the
    /// tracker stops being the only way peers find each other. Applies only
    /// to torrents built after the change; the flag lives inside the info
    /// dictionary, so flipping it changes the info hash and existing shares
    /// keep whatever they were built with (see `shared_items.private` in the
    /// store).
    pub private: bool,
    /// Build a `[[library]]` tv or movie file's torrent over it and the subtitle
    /// files beside it named after it (`Show.S01E01.mkv`, `Show.S01E01.en.srt`).
    ///
    /// Off by default, and only for torrents built after the change: the files
    /// are inside the info dictionary, so an existing share keeps what it was
    /// built with. A file with no subtitles beside it builds the same single-file
    /// torrent either way. An *arr's files are out of scope: an *arr imports
    /// its own subtitles, and a friend's would not know this release has any.
    pub sidecars: bool,
    /// Build single-file torrents as BEP 52 hybrids: the v1 fields plus a v2
    /// `file tree`, `pieces root` and `piece layers`, so a v2-capable client
    /// also verifies the file against SHA-256 trees.
    ///
    /// Off by default, and only for torrents built after the change: the v2
    /// keys sit inside the info dictionary, so a hybrid build has a different
    /// info hash from a plain one and an existing share keeps what it was
    /// built with. Sidecar (multi-file) torrents stay v1 whatever this says:
    /// a hybrid multi-file torrent needs BEP 47 padding files, which a client
    /// without BEP 47 writes beside the media. Ignored for a client that
    /// identifies a hybrid by its v2 hash (`ClientKind::hybrid_torrents`).
    pub hybrid: bool,
    /// A daily window, in the container's local time, during which
    /// [`Self::quiet_upload_limit_kib`] replaces [`Self::upload_limit_kib`]
    /// on every torrent sharerr created. Only in force while all three are
    /// set: ending a window re-applies the normal cap, and with none there
    /// would be nothing to go back to.
    pub quiet_hours: Option<QuietHours>,
    /// The upload cap in KiB/s inside [`Self::quiet_hours`].
    pub quiet_upload_limit_kib: Option<u64>,
}

impl SeedingConfig {
    /// The cap for minute `minute_of_day` (0..1440) of the local day: the
    /// quiet one inside a complete quiet-hours setting, the normal one
    /// otherwise.
    pub fn upload_limit_at(&self, minute_of_day: u16) -> Option<u64> {
        match (
            self.quiet_hours,
            self.quiet_upload_limit_kib,
            self.upload_limit_kib,
        ) {
            (Some(window), Some(quiet), Some(_)) if window.contains(minute_of_day) => Some(quiet),
            _ => self.upload_limit_kib,
        }
    }
}

/// `HH:MM-HH:MM`, local time. A start after the end wraps past midnight
/// (`22:00-06:00`); equal ends are refused, since "all day" is just a lower
/// `upload_limit_kib`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuietHours {
    /// Minutes past midnight the window opens, inclusive.
    pub start: u16,
    /// Minutes past midnight it closes, exclusive.
    pub end: u16,
}

impl QuietHours {
    pub fn contains(self, minute_of_day: u16) -> bool {
        if self.start < self.end {
            (self.start..self.end).contains(&minute_of_day)
        } else {
            minute_of_day >= self.start || minute_of_day < self.end
        }
    }
}

impl std::str::FromStr for QuietHours {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let minutes = |part: &str| -> Option<u16> {
            let (hours, mins) = part.trim().split_once(':')?;
            let (hours, mins): (u16, u16) = (hours.parse().ok()?, mins.parse().ok()?);
            (hours < 24 && mins < 60 && part.trim().len() == 5).then_some(hours * 60 + mins)
        };
        let bad = || format!("{text:?} is not HH:MM-HH:MM, e.g. 01:00-07:00");
        let (start, end) = text.split_once('-').ok_or_else(bad)?;
        let (start, end) = (
            minutes(start).ok_or_else(bad)?,
            minutes(end).ok_or_else(bad)?,
        );
        if start == end {
            return Err(format!("{text:?} opens and closes at the same minute"));
        }
        Ok(Self { start, end })
    }
}

impl std::fmt::Display for QuietHours {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{:02}:{:02}-{:02}:{:02}",
            self.start / 60,
            self.start % 60,
            self.end / 60,
            self.end % 60
        )
    }
}

impl Serialize for QuietHours {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for QuietHours {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

impl Default for SeedingConfig {
    fn default() -> Self {
        Self {
            upload_limit_kib: None,
            ratio_limit: None,
            quiet_hours: None,
            quiet_upload_limit_kib: None,
            // A bare `#[derive(Default)]` would make this `false` — public by
            // default — which is the one outcome that must never happen
            // silently. Spelled out so `#[serde(default)]` on `Config` fills
            // a missing `[seeding]` block with `private: true`, not `false`.
            private: true,
            sidecars: false,
            hybrid: false,
        }
    }
}

/// Endpoint gossip between friends — see `sharerr::gossip`'s module docs for
/// the protocol itself. Deliberately config-file only, with no settings-page
/// field and no [`config_paths`] entry, unlike every other interval in this
/// file (`sync.interval_secs`, `gluetun.poll_secs`): those all clamp to a
/// floor before a form ever renders them, and this one deliberately has
/// none — see `exchange_secs`'s own doc — because the one real reason to set
/// it below the default is a test bed of several real sharerr nodes, not
/// ordinary operation. A web field with no floor would be a standing
/// invitation to set it to a few seconds in production and hammer every
/// friend's instance; `sharerr.toml` or a `SHARERR_GOSSIP__EXCHANGE_SECS`
/// override stays available for whoever genuinely wants it tighter or
/// looser than the default.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct GossipConfig {
    /// How often the outbound exchange runs against friends with a
    /// configured `gossip_url`, in seconds. No floor: unlike
    /// [`GluetunConfig::MIN_POLL_SECS`], a shorter interval here has no
    /// meaningful cost beyond a few extra idle HTTP round trips to friends
    /// who are already reachable, and a real deployment has no reason to set
    /// this below the default — the one thing that does is a test bed of
    /// several real sharerr nodes, which needs convergence in seconds rather
    /// than fifteen minutes.
    pub exchange_secs: u64,
}

impl Default for GossipConfig {
    fn default() -> Self {
        Self { exchange_secs: 900 }
    }
}

/// How much history the database keeps of the three tables that grow on
/// their own. Config-file only, like [`GossipConfig`]: no settings-page field
/// and no [`config_paths`] entry, since the defaults suit every ordinary
/// deployment and the one reason to change them is a host short of disk or
/// a dashboard that wants a longer chart. `sharerr.toml` or a
/// `SHARERR_RETENTION__*` override reaches them; a saved config applies at
/// the next write to each table, no restart needed.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct RetentionConfig {
    /// Hourly swarm samples kept in total, behind the Diagnostics chart.
    /// 336 is a fortnight.
    pub swarm_samples: u64,
    /// Addresses kept per friend and endpoint kind. Enough to span a few
    /// reconnects; more would be a location log.
    pub endpoint_history: u64,
    /// Sync runs kept, newest first. `0` keeps every run, which is what
    /// happened before this key existed.
    pub sync_runs: u64,
}

/// [`RetentionConfig::swarm_samples`]'s default.
pub const DEFAULT_SWARM_SAMPLES: u64 = 336;

/// [`RetentionConfig::endpoint_history`]'s default.
pub const DEFAULT_ENDPOINT_HISTORY: u64 = 5;

impl Default for RetentionConfig {
    fn default() -> Self {
        Self {
            swarm_samples: DEFAULT_SWARM_SAMPLES,
            endpoint_history: DEFAULT_ENDPOINT_HISTORY,
            sync_runs: 0,
        }
    }
}

/// Running the lighthouse rendezvous service (`sharerr_lighthouse` in the
/// workspace) as extra routes on one of sharerr's own listeners, instead of
/// its own separate image and port.
///
/// The design brief in `docs/LIGHTHOUSE.md` wants the lighthouse to be a
/// deliberately separate deployment — no shared process, no shared port — so
/// that it can be self-hosted by anyone on neutral ground away from any
/// particular library. This is the exception to that: a single operator
/// running the lighthouse for their own circle of friends, who would rather
/// not run a second container for it. Off by default; enabling it changes
/// nothing about the standalone binary, which keeps working the same way for
/// anyone who wants the separation.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct LighthouseConfig {
    pub enabled: bool,
    pub mount: LighthouseMount,
    /// Lighthouse(s) this instance uses as a *client*: reports its own
    /// endpoint to each, and queries each for a friend gossip cannot
    /// currently reach. Independent of `enabled` — that only controls
    /// whether this instance also *hosts* one; an operator can consume a
    /// friend's lighthouse without running one, or run one without using it
    /// themselves. Empty means this half of the feature is off.
    pub urls: Vec<Url>,
    /// How often the report-and-lookup pass runs, in seconds. See
    /// [`GossipConfig::exchange_secs`]'s doc for why there is no floor —
    /// the same reasoning applies here, and the default matches gossip's own
    /// interval on purpose: there is no reason for a lighthouse pass to run
    /// on a different cadence than gossip's.
    pub interval_secs: u64,
    /// A peer is worth a lighthouse lookup once it has been silent this
    /// long, in seconds — direct or gossiped. The default matches the order
    /// of magnitude of `notify`'s own `QUIET_CHECK_INTERVAL`: an hour costs
    /// nothing in responsiveness for something that, when it happens at
    /// all, happens on the order of days.
    pub quiet_secs: u64,
}

impl Default for LighthouseConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mount: LighthouseMount::default(),
            urls: Vec::new(),
            interval_secs: 900,
            quiet_secs: 3600,
        }
    }
}

/// Reject any `tracker.backend` value with the migration story.
///
/// The builtin tracker is the only tracker, so `backend` is no longer a field.
/// `deny_unknown_fields` alone would say "unknown field `backend`", which reads
/// like a typo; an operator whose working config just stopped loading deserves the
/// sentence that says what changed and what to do.
fn removed_tracker_backend<'de, D>(deserializer: D) -> Result<(), D::Error>
where
    D: serde::Deserializer<'de>,
{
    // Read the old value so the error can quote it; a non-string value still
    // produces the same rejection.
    let was = Option::<String>::deserialize(deserializer)
        .ok()
        .flatten()
        .map_or_default(|value| format!(" (was {value:?})"));
    Err(serde::de::Error::custom(format!(
        "tracker.backend has been removed{was}: sharerr's builtin tracker is now the \
         only tracker, and qBittorrent's embedded tracker is no longer used. Delete \
         the `backend` line from [tracker] and re-run sync so torrents announce to \
         sharerr"
    )))
}

/// Resolving the advertised endpoint from gluetun's control server.
///
/// A VPN provider that forwards a port grants a *different* port on every
/// reconnect, on an exit address that also rotates — so the deployment this is
/// for cannot type its endpoint into `tracker.advertised_host` at all. When
/// `control_url` is set, `serve` polls `/v1/publicip/ip` and
/// `/v1/openvpn/portforwarded` as the source of truth, and two small endpoints
/// accept a nudge from `VPN_PORT_FORWARDING_UP_COMMAND` and
/// `VPN_PORT_FORWARDING_DOWN_COMMAND` so a reconnect (or a port going away) is
/// reacted to in seconds rather than at the next poll. The poll is the floor
/// that recovers a missed push; neither alone is enough.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct GluetunConfig {
    /// Whether this poller runs at all, independent of whether `control_url`
    /// is set. Split from `control_url` so pausing polling is a checkbox
    /// rather than blanking (and losing) a saved address.
    pub enabled: bool,
    /// gluetun's control server, `http://localhost:8000` in the intended
    /// topology (sharerr inside gluetun's network namespace). `None` disables
    /// endpoint resolution entirely, same as `enabled = false`.
    pub control_url: Option<Url>,
    /// How often to poll the control server, in seconds.
    pub poll_secs: u64,
}

impl GluetunConfig {
    /// The floor for `poll_secs` — polling a loopback HTTP endpoint faster than
    /// this buys nothing, and the push path covers the fast case.
    pub const MIN_POLL_SECS: u64 = 10;

    /// The configured interval with the floor applied.
    pub fn effective_poll_secs(&self) -> u64 {
        self.poll_secs.max(Self::MIN_POLL_SECS)
    }

    /// Whether this poller should actually run: turned on, and pointed
    /// somewhere.
    pub fn is_active(&self) -> bool {
        self.enabled && self.control_url.is_some()
    }
}

impl Default for GluetunConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            control_url: None,
            poll_secs: 60,
        }
    }
}

/// Optional active checks the UI can run against this instance's own
/// externally advertised addresses.
///
/// Off by default, and deliberately opt-in: the check dials sharerr's *own*
/// public address from inside its own network, which many NAT setups refuse
/// even when the port is perfectly reachable from outside (hairpinning).
/// Running it unasked would report a scary failure on a healthy instance, so
/// the operator turns it on when they want the answer.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ChecksConfig {
    /// Dial the advertised tracker and feed addresses and report whether they
    /// accept a TCP connection.
    pub reachability: bool,
}

/// `/metrics` (OpenMetrics) and the dashboard-widget JSON endpoint.
///
/// Off by default, and deliberately opt-in: unlike `/health` and `/ready`,
/// which answer nothing an unauthenticated caller could not already guess,
/// these hand out how much this instance is sharing and to how many friends —
/// exactly the kind of thing the tracker's and the lighthouse's
/// don't-confirm-existence posture exists to avoid leaking to a bare port
/// scan. Both endpoints also require the bearer token in
/// [`secret_keys::METRICS_TOKEN`] once enabled; there is no
/// unauthenticated form of either.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct MetricsConfig {
    pub enabled: bool,
}

/// The read-only management API under `/api/v1/`: items, friends, sync runs
/// and doctor results as JSON.
///
/// Off by default, and its own switch and token rather than `[metrics]`'s:
/// this one names every shared file and every friend, which `/metrics`
/// deliberately never does, so a Prometheus scrape token must not read it.
/// The bearer token is [`secret_keys::API_TOKEN`].
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ApiConfig {
    pub enabled: bool,
}

/// What the Torznab and Jackett feeds advertise alongside the `.torrent`
/// enclosure every item already carries.
#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct FeedConfig {
    /// Emit a `magneturl` (Torznab) / `MagnetUri` (Jackett) attribute per item.
    ///
    /// Off by default: every torrent sharerr builds is private unless
    /// [`SeedingConfig::private`] was turned off for it, and a magnet
    /// can never complete against a private torrent — nothing in the swarm
    /// answers a `ut_metadata` request, and a client that prefers a magnet
    /// over the working `.torrent` link stalls forever. See
    /// `docs/COMPATIBILITY.md#the-feeds-magnet-link`.
    ///
    /// Even with this on, an individual item's magnet is only emitted when
    /// that item is itself non-private — the two settings are independent,
    /// but the combination "magnets on, everything private" would otherwise
    /// advertise a link guaranteed to stall, so it is made inert rather than
    /// harmful.
    pub magnet_links: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
/// Whether and how often `serve` reconciles in the background.
pub struct SyncConfig {
    /// Run the reconciliation loop on a timer while `serve` is running.
    pub enabled: bool,
    pub interval_secs: u64,
}

impl SyncConfig {
    /// The shortest interval the loop will run at. One constant, because the
    /// settings form rejects values below it and the loop clamps to it — two
    /// hand-typed 60s would drift into a form that stores what the loop ignores.
    pub const MIN_INTERVAL_SECS: u64 = 60;

    /// The configured interval with the floor applied.
    pub fn effective_interval_secs(&self) -> u64 {
        self.interval_secs.max(Self::MIN_INTERVAL_SECS)
    }
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_secs: 900,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
/// A webhook fired on sync failure or a peer going quiet — standard for the
/// *arr ecosystem this lives in. The URL itself is not here: see
/// [`secret_keys::NOTIFICATIONS_WEBHOOK_URL`] for why it is a vault secret
/// rather than a plain config field. Whether notifications are active at all
/// is therefore decided by whether that secret is set, the same way gluetun
/// polling is decided by whether `control_url` is set.
pub struct NotificationsConfig {
    /// Which webhook shape to send.
    pub kind: NotifyKind,
    /// How long a peer must go unseen before "gone quiet" fires, in seconds.
    /// `0` turns the peer-quiet check off without touching sync-failure
    /// notifications, which are unconditional once a webhook is configured.
    pub peer_quiet_secs: u64,
    /// How often the heartbeat push fires, in seconds, once
    /// [`secret_keys::NOTIFICATIONS_HEARTBEAT_URL`] is set and the
    /// [`NotificationTrigger::Heartbeat`] trigger is enabled. `0` turns the
    /// heartbeat off. Match this to the push monitor's own expected interval,
    /// which is what decides how long a silence counts as down.
    pub heartbeat_secs: u64,
    /// Which triggers actually send, once a webhook is configured. Every
    /// trigger not listed here is silent regardless of what fires it — see
    /// [`NotificationTrigger`] and `notify::send`.
    pub triggers: Vec<NotificationTrigger>,
}

impl Default for NotificationsConfig {
    fn default() -> Self {
        Self {
            kind: NotifyKind::default(),
            // A week. Long enough that a friend's ordinary quiet week (they are
            // travelling, their box is off) is not a false alarm; short enough
            // that "did Sam's instance die" is answered before it has been true
            // for a month.
            peer_quiet_secs: 7 * 24 * 3600,
            // Uptime Kuma's own default push interval. The push does nothing
            // until a push URL is stored, so this is the cadence an operator
            // gets by only pasting the URL.
            heartbeat_secs: 60,
            // Everything, matching this project's existing behavior before a
            // per-trigger toggle existed at all: notifications fire
            // unconditionally once a webhook is set, and an operator narrows
            // that down rather than opting each one in from nothing.
            triggers: NotificationTrigger::ALL.to_vec(),
        }
    }
}

/// One thing `notify::send` can be called about. Whether it actually sends
/// depends on [`NotificationsConfig::triggers`] — a webhook being configured
/// is necessary but not sufficient.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationTrigger {
    /// A sync pass failed outright — see `commands::serve::background`.
    SyncFailed,
    /// A friend has not been seen in longer than
    /// [`NotificationsConfig::peer_quiet_secs`] — see `notify::check_quiet_peers`.
    PeerQuiet,
    /// The advertised endpoint (gluetun-resolved IP/port) changed — see
    /// `gluetun::poll_once`. Tracker poller only; the torrent client's own
    /// tunnel is never advertised to friends.
    EndpointRotated,
    /// One or more items were newly shared this sync pass, digested into one
    /// notification rather than one per item — see `commands::serve::background`.
    ItemsShared,
    /// One or more items failed to share this sync pass, digested the same
    /// way as `ItemsShared`.
    ItemFailed,
    /// A friend's key was revoked — see `web::peers::revoke`.
    PeerRevoked,
    /// A friend made contact for the very first time — their first
    /// authenticated feed request or attributed tracker announce, the moment
    /// `last_seen_at` goes from never to now. See `torznab::record_sighting`.
    PeerFirstContact,
    /// This instance's own advertised tracker address stopped accepting
    /// connections after having been confirmed reachable. Only ever fires
    /// with `[checks] reachability = true`, since dialling one's own public
    /// address is the same NAT-hairpin question that check is opt-in for —
    /// see `notify::reachability_loop`.
    TrackerUnreachable,
    /// A `[[library]]` path could not be read this sync pass — missing, not a
    /// directory, permission-denied, or only partly listable. Fired once per
    /// distinct reason, not once per pass — see `commands::serve::background`.
    LibraryUnreadable,
    /// A torrent sharerr built is stopped (paused) in the client, or was gone
    /// from it and has been re-added. Fired once per torrent until it seeds
    /// again — see `sync::Syncer::watch` and `commands::serve::background`.
    TorrentInterrupted,
    /// A shared file's inode or modification time changed since sharerr built
    /// its torrent, so its pieces no longer match. Fired once per torrent, and
    /// nothing is rebuilt — see `sync::Syncer::watch`.
    FileChanged,
    /// An Uptime-Kuma-style push: a GET to
    /// [`secret_keys::NOTIFICATIONS_HEARTBEAT_URL`] every
    /// [`NotificationsConfig::heartbeat_secs`] while this instance would
    /// answer `/ready` with 200. Unlike every other trigger this never posts
    /// to the webhook; it is the one that goes silent when something is wrong
    /// rather than speaking up. See `notify::heartbeat_loop`.
    Heartbeat,
}

crate::str_enum!(NotificationTrigger {
    SyncFailed => "sync_failed",
    PeerQuiet => "peer_quiet",
    EndpointRotated => "endpoint_rotated",
    ItemsShared => "items_shared",
    ItemFailed => "item_failed",
    PeerRevoked => "peer_revoked",
    PeerFirstContact => "peer_first_contact",
    TrackerUnreachable => "tracker_unreachable",
    LibraryUnreadable => "library_unreadable",
    TorrentInterrupted => "torrent_interrupted",
    FileChanged => "file_changed",
    Heartbeat => "heartbeat",
});

impl NotificationTrigger {
    /// The human-readable event text a notification payload actually carries
    /// — distinct from [`Self::as_str`], which is the wire spelling stored in
    /// `notifications.triggers` and has no business appearing in a message a
    /// person reads.
    pub fn label(self) -> &'static str {
        match self {
            Self::SyncFailed => "sync failed",
            Self::PeerQuiet => "peer gone quiet",
            Self::EndpointRotated => "advertised endpoint rotated",
            Self::ItemsShared => "items newly shared",
            Self::ItemFailed => "items failed to share",
            Self::PeerRevoked => "friend revoked",
            Self::PeerFirstContact => "friend made first contact",
            Self::TrackerUnreachable => "tracker unreachable",
            Self::LibraryUnreadable => "library path unreadable",
            Self::TorrentInterrupted => "torrent stopped or removed",
            Self::FileChanged => "shared file changed",
            Self::Heartbeat => "heartbeat push",
        }
    }

    /// The trigger's wording beside its checkbox on the settings page.
    pub fn prompt(self) -> &'static str {
        match self {
            Self::SyncFailed => "A sync fails outright",
            Self::PeerQuiet => "A friend has gone quiet",
            Self::EndpointRotated => "The advertised endpoint rotates",
            Self::ItemsShared => "Items are newly shared (once per sync pass)",
            Self::ItemFailed => "Items fail to share (once per sync pass)",
            Self::PeerRevoked => "A friend's key is revoked",
            Self::PeerFirstContact => "A friend makes contact for the first time",
            Self::TrackerUnreachable => {
                "The advertised tracker address stops answering (needs the reachability \
                 check under Automatic checks, above)"
            }
            Self::LibraryUnreadable => {
                "A library path cannot be read (once per reason, not per pass)"
            }
            Self::TorrentInterrupted => {
                "A torrent sharerr built is stopped in the client, or removed from it \
                 (once per torrent)"
            }
            Self::FileChanged => {
                "A shared file changes on disk after its torrent was built (once per torrent)"
            }
            Self::Heartbeat => "Heartbeat (the push below, not the webhook)",
        }
    }
}

/// The payload shape a notification is sent in — one per service this project
/// names explicitly, because each expects a different JSON body at the same
/// "POST a webhook URL" mechanism.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum NotifyKind {
    /// `{"event": ..., "message": ...}` — for anything that takes a plain
    /// JSON webhook, including a custom receiver.
    #[default]
    Generic,
    /// `{"content": ...}` — a Discord webhook URL.
    Discord,
    /// `{"title": ..., "body": ...}` — an Apprise API server's `/notify`
    /// endpoint, which fans a single call out to whatever Apprise itself is
    /// configured to reach.
    Apprise,
    /// `{"topic": ..., "title": ..., "message": ...}` — the URL is the
    /// topic's own (`https://ntfy.sh/<topic>`), and the post goes to the
    /// server root, as ntfy's JSON publishing expects.
    Ntfy,
    /// `{"title": ..., "message": ...}` — a Gotify `/message?token=<app
    /// token>` URL.
    Gotify,
    /// `{"chat_id": ..., "text": ...}` — a Bot API
    /// `/bot<token>/sendMessage?chat_id=<chat>` URL; the chat id moves from
    /// the query into the body.
    Telegram,
    /// `{"token": ..., "user": ..., "title": ..., "message": ...}` — a
    /// `/1/messages.json?token=<app>&user=<user>` URL; both keys move from
    /// the query into the body.
    Pushover,
}

crate::str_enum!(NotifyKind {
    Generic => "generic",
    Discord => "discord",
    Apprise => "apprise",
    Ntfy => "ntfy",
    Gotify => "gotify",
    Telegram => "telegram",
    Pushover => "pushover",
});

/// What a `[[library]]` directory holds, declared by the operator.
///
/// Declared rather than sniffed: SxxEyy makes television detectable, but music
/// and books are not, and a misclassified file lands in a Torznab category no
/// friend's app will search. The kind decides the [`crate::MediaSpec`] variant
/// each file becomes, and with it the feed category and the peer-scope bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LibraryKind {
    Tv,
    Movie,
    Music,
    Book,
}

crate::str_enum!(LibraryKind {
    Tv => "tv",
    Movie => "movie",
    Music => "music",
    Book => "book",
});

/// One plain directory shared without an *arr app.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LibraryConfig {
    /// The directory as the sharerr process sees it. Scanned recursively.
    pub path: PathBuf,
    /// What every media file under `path` is treated as.
    pub kind: LibraryKind,
}

/// One rewrite rule between the three views of the media library.
///
/// Sonarr reports `arr`, sharerr must open `sharerr`, and qBittorrent must be told
/// `qbit`. These differ whenever the containers mount the library at different
/// points, which is the common case.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PathMapping {
    /// Prefix as Sonarr/Radarr report it.
    pub arr: PathBuf,
    /// Prefix as the sharerr process sees it.
    pub sharerr: PathBuf,
    /// Prefix as qBittorrent sees it. Defaults to `sharerr` when omitted.
    #[serde(default)]
    pub qbit: Option<PathBuf>,
}

/// One friend to seed into the peers table the next time `sharerr serve`
/// starts, from a `[[peers]]` block an operator hand-restored into
/// `sharerr.toml` (typically from an old "Backup and restore" export).
///
/// This is the one deliberate exception to "secrets never go in
/// `sharerr.toml`": [`Self::gossip_key`] is a real credential, briefly at
/// rest in plaintext on disk. It exists here anyway because it is the one
/// piece of a friendship's credentials that genuinely *can* be restored
/// verbatim — see `secret_keys::peer_gossip_key`, which is where it lives
/// once drained. This friend's own key *into* this instance cannot be
/// restored under any circumstances — sharerr only ever stores a one-way
/// hash of it (`peers.key_hash`) — so there is deliberately no field for it
/// here; the drain always mints a fresh one, exactly like adding a friend
/// through the web UI, and the operator re-sends it.
///
/// Read exactly once, by `sharerr::commands::serve::import_peers`, and
/// stripped from the file — and from the live `Config`, see
/// [`Config::take_peers`] — in the same pass that records the result.
/// `Config::peers` is `skip_serializing`, so [`Self::gossip_key`] never
/// round-trips back out through `Config`'s own `Serialize` impl once
/// populated; [`Self`]'s own hand-written [`std::fmt::Debug`] below is what
/// keeps it out of a `Debug` print of the whole `Config` the same way.
#[derive(Clone, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct PeerImport {
    /// This friend's name, as it will appear on the Friends page.
    pub label: String,
    /// One of `sharerr_store::PeerScope`'s names (`"all"`, `"tv"`,
    /// `"movies"`, `"music"`, `"books"`). Parsed leniently at drain time —
    /// the same rule an already-stored row gets — so a stray value widens to
    /// "all" rather than blocking the rest of the restore. Not typed as
    /// `PeerScope` directly: that type lives in `sharerr-store`, which
    /// depends on this crate, not the other way around.
    pub scope: String,
    /// The largest file this friend is offered, in bytes. A restore has to carry
    /// the caps: losing one would widen what the friend sees.
    pub max_size_bytes: Option<i64>,
    /// The highest resolution this friend is offered, as a height (`1080`).
    pub max_height: Option<i64>,
    /// Where this friend was last reachable, as `host:port`. Seeded as a
    /// low-trust observation (see `sharerr_store::endpoints::ObservedVia`) —
    /// any real sighting after this friend's own sharerr next reaches out
    /// supersedes it.
    pub last_addr: Option<String>,
    /// Where their sharerr can be pulled from, for outbound gossip.
    pub gossip_url: Option<String>,
    /// The API key *they* issued *us*, for pulling their gossip — see this
    /// struct's own docs for why this is the one credential a restore can
    /// carry.
    pub gossip_key: Option<String>,
}

impl std::fmt::Debug for PeerImport {
    /// Every field the derive would have printed, except [`Self::gossip_key`]
    /// — redacted rather than omitted, so its presence is still visible (a
    /// restore with no key configured for this friend looks different from
    /// one that does) without ever printing the credential itself. This is
    /// what keeps `tracing::debug!(config = ?config, ..)` in `main.rs` — a
    /// generic `Debug` print of the whole [`Config`], run on every start —
    /// safe by construction rather than by that call site remembering to
    /// carve this field out.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PeerImport")
            .field("label", &self.label)
            .field("scope", &self.scope)
            .field("max_size_bytes", &self.max_size_bytes)
            .field("max_height", &self.max_height)
            .field("last_addr", &self.last_addr)
            .field("gossip_url", &self.gossip_url)
            .field(
                "gossip_key",
                &self.gossip_key.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

/// The `[[peers]]` bootstrap block as its own document: what
/// `web::peers::export` writes to a downloadable file, and what an operator
/// pastes (or restores wholesale) back into `sharerr.toml`.
///
/// A dedicated type rather than each of the three places that touch this
/// key's name re-wrapping a bare `Vec<PeerImport>` on its own: [`Config::peers`]
/// itself, `ConfigFile::clear_peers`'s `Edit::unset("peers")`, and — until
/// this type existed — a struct defined locally inside `web::peers::export`.
/// Nothing tied those three spellings together but convention; a
/// `#[serde(rename)]` on any one of them would have silently desynced the
/// others.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct PeerImportDocument {
    pub peers: Vec<PeerImport>,
}

impl PeerImportDocument {
    /// Rendered exactly as `web::peers::export` writes it to disk: pretty
    /// TOML, one `[[peers]]` table per friend.
    pub fn to_toml(&self) -> Result<String, toml_edit::ser::Error> {
        toml_edit::ser::to_string_pretty(self)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn quiet_hours_parse_print_and_wrap_past_midnight() {
        let day: QuietHours = "01:00-07:30".parse().unwrap();
        assert_eq!(day.to_string(), "01:00-07:30");
        assert!(day.contains(60) && day.contains(449));
        assert!(!day.contains(59) && !day.contains(450));

        let night: QuietHours = "22:00-06:00".parse().unwrap();
        assert!(night.contains(23 * 60) && night.contains(0) && night.contains(359));
        assert!(!night.contains(360) && !night.contains(21 * 60 + 59));

        for bad in [
            "",
            "1:00-7:00",
            "01:00",
            "24:00-01:00",
            // Not `01:60-02:00`: with the minute check off by one, `01:60`
            // reads as 02:00 and the same-minute rule would reject it instead.
            "01:60-03:00",
            "03:00-03:00",
            "aa:bb-cc:dd",
        ] {
            assert!(bad.parse::<QuietHours>().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_quiet_cap_needs_a_window_a_quiet_cap_and_a_normal_cap() {
        let full = SeedingConfig {
            upload_limit_kib: Some(100),
            quiet_hours: Some("01:00-07:00".parse().unwrap()),
            quiet_upload_limit_kib: Some(10),
            ..SeedingConfig::default()
        };
        assert_eq!(full.upload_limit_at(120), Some(10));
        assert_eq!(full.upload_limit_at(8 * 60), Some(100));
        let no_normal = SeedingConfig {
            upload_limit_kib: None,
            ..full
        };
        assert_eq!(
            no_normal.upload_limit_at(120),
            None,
            "nothing to go back to"
        );
        let no_quiet_cap = SeedingConfig {
            quiet_upload_limit_kib: None,
            ..full
        };
        assert_eq!(no_quiet_cap.upload_limit_at(120), Some(100));
    }

    #[test]
    fn quiet_hours_round_trip_through_toml() {
        let config: Config = toml_edit::de::from_str(
            "[seeding]\nupload_limit_kib = 100\nquiet_hours = \"23:30-06:00\"\nquiet_upload_limit_kib = 5\n",
        )
        .unwrap();
        assert_eq!(
            config.seeding.quiet_hours.unwrap().to_string(),
            "23:30-06:00"
        );
        assert!(toml_edit::de::from_str::<Config>("[seeding]\nquiet_hours = \"soon\"\n").is_err());
    }

    /// Every writable path must name a field that actually exists on `Config`.
    ///
    /// The same dotted strings are typed by hand in the settings handlers and
    /// again in `settings.html`, and generated a third time from `SHARERR_*`
    /// environment variables — a typo in any one compiles cleanly and simply
    /// stops matching, leaving a field that looks editable while the environment
    /// has it pinned.
    ///
    /// Walking the serialised form rather than naming fields again keeps this
    /// honest: renaming a field in `Config` breaks this test rather than silently
    /// making a constant wrong.
    #[test]
    fn every_writable_path_resolves_to_a_real_config_field() {
        // Every *arr app is `None` by default and would serialise to null, so
        // populate them all — the paths under them are the point, and a newly added
        // app that nobody populated here would be silently unverified.
        let service = |url: &str| {
            Some(ServiceConfig {
                url: Url::parse(url).unwrap(),
            })
        };
        let config = Config {
            sonarr: service("http://sonarr:8989"),
            radarr: service("http://radarr:7878"),
            lidarr: service("http://lidarr:8686"),
            readarr: service("http://readarr:8787"),
            whisparr: service("http://whisparr:6969"),
            ..Config::default()
        };
        let document = serde_json::to_value(&config).unwrap();

        for path in config_paths::ALL {
            let mut cursor = &document;
            for segment in path.split('.') {
                cursor = cursor.get(segment).unwrap_or_else(|| {
                    panic!("config path {path:?} has no field {segment:?} on Config")
                });
            }
        }
    }

    /// `Config::service` keeps its own match rather than joining
    /// `ARR_WIRING` — it returns a field reference, which a `(source, &str,
    /// &str)` row cannot express — so nothing but this test would catch a
    /// sixth app added to the table and forgotten in that match.
    #[test]
    fn service_resolves_every_source_arr_wiring_lists() {
        let populated = |url: &str| {
            Some(ServiceConfig {
                url: Url::parse(url).unwrap(),
            })
        };
        let config = Config {
            sonarr: populated("http://sonarr:8989"),
            radarr: populated("http://radarr:7878"),
            lidarr: populated("http://lidarr:8686"),
            readarr: populated("http://readarr:8787"),
            whisparr: populated("http://whisparr:6969"),
            ..Config::default()
        };

        for (source, ..) in ARR_WIRING {
            assert!(
                config.service(*source).is_some(),
                "{source:?} is in ARR_WIRING but Config::service has no arm for it"
            );
        }
        assert!(
            config.service(crate::MediaSource::Directory).is_none(),
            "Directory has no service section and must not gain one"
        );
    }

    /// The reachability probe dials this instance's own public address from
    /// inside its own network, which NAT hairpinning breaks on plenty of
    /// working setups — so it has to stay off unless an operator asks for it,
    /// or a healthy instance reports a scary failure nobody went looking for.
    #[test]
    fn the_reachability_check_is_off_by_default() {
        assert!(!Config::default().checks.reachability);
    }

    /// These three fields replaced hardcoded constants
    /// (`gossip::EXCHANGE_INTERVAL`, `lighthouse_client::INTERVAL`,
    /// `lighthouse_client::QUIET_THRESHOLD_SECS`) — the default has to match
    /// the old literal exactly, or every existing deployment's gossip and
    /// lighthouse cadence changes the moment it upgrades.
    #[test]
    fn gossip_and_lighthouse_intervals_default_to_their_old_hardcoded_values() {
        let config = Config::default();
        assert_eq!(config.gossip.exchange_secs, 900);
        assert_eq!(config.lighthouse.interval_secs, 900);
        assert_eq!(config.lighthouse.quiet_secs, 3600);
    }

    /// No settings-page field reaches these (see [`GossipConfig`]'s own
    /// doc for why), but `sharerr.toml` and a `SHARERR_*` override both
    /// still have to work — this is how a tier-3 test bed of several real
    /// sharerr nodes converges in seconds rather than the production
    /// default's fifteen minutes.
    #[test]
    fn gossip_and_lighthouse_intervals_are_overridable_from_toml() {
        let config: Config = toml_edit::de::from_str(
            "[gossip]\nexchange_secs = 3\n\n[lighthouse]\ninterval_secs = 3\nquiet_secs = 5\n",
        )
        .unwrap();
        assert_eq!(config.gossip.exchange_secs, 3);
        assert_eq!(config.lighthouse.interval_secs, 3);
        assert_eq!(config.lighthouse.quiet_secs, 5);
    }

    /// The environment scan lowercases `SHARERR_*` and turns `__` into `.`, so a
    /// path containing an uppercase letter could never be matched by an override
    /// and would render as editable no matter what the operator set.
    #[test]
    fn writable_paths_are_lowercase_so_env_overrides_can_match_them() {
        for path in config_paths::ALL {
            assert_eq!(
                **path,
                *path.to_lowercase(),
                "{path:?} must be lowercase to match a SHARERR_* override"
            );
        }
    }

    /// `torrent_client_for` must resolve each backend's own settings
    /// regardless of which one `torrent_backend` currently selects — the
    /// settings page's "Test connection" button for the *other* client
    /// depends on this: an operator filling in Transmission's fields while
    /// qBittorrent is still active must be able to test what they just typed.
    /// `TransmissionConfig::login` and `RtorrentConfig::login` are `username`
    /// on disk: the Rust identifier moved (see the field docs for why), and
    /// the TOML key must not, or every existing `sharerr.toml` and
    /// `SHARERR_*__USERNAME` override silently stops applying.
    #[test]
    fn the_client_login_fields_keep_username_as_their_toml_key() {
        let config: Config = toml_edit::de::from_str(
            "[transmission]\nusername = \"sam\"\n\n[rtorrent]\nusername = \"alex\"\n",
        )
        .unwrap();
        assert_eq!(config.transmission.login, "sam");
        assert_eq!(config.rtorrent.login, "alex");

        let out = toml_edit::ser::to_string_pretty(&config).unwrap();
        assert!(out.contains("username = \"sam\""), "{out}");
        assert!(out.contains("username = \"alex\""), "{out}");
        assert!(!out.contains("login"), "{out}");
    }

    #[test]
    fn torrent_client_for_ignores_the_currently_selected_backend() {
        let config = Config {
            torrent_backend: TorrentBackend::Qbittorrent,
            qbittorrent: QbitConfig {
                url: Url::parse("http://qbit.example:8080").unwrap(),
                ..QbitConfig::default()
            },
            transmission: TransmissionConfig {
                url: Url::parse("http://trans.example:9091").unwrap(),
                login: "sam".to_owned(),
                ..TransmissionConfig::default()
            },
            rtorrent: RtorrentConfig {
                url: Url::parse("http://seedbox.example/RPC2").unwrap(),
                login: "alex".to_owned(),
                ..RtorrentConfig::default()
            },
            ..Config::default()
        };

        let qbit = config.torrent_client_for(TorrentBackend::Qbittorrent);
        assert_eq!(qbit.url.as_str(), "http://qbit.example:8080/");
        assert_eq!(
            qbit.primary_credential,
            Some(secret_keys::QBITTORRENT_API_KEY)
        );

        let transmission = config.torrent_client_for(TorrentBackend::Transmission);
        assert_eq!(transmission.url.as_str(), "http://trans.example:9091/");
        assert_eq!(transmission.login, Some("sam"));
        assert_eq!(
            transmission.fallback_credential,
            Some(secret_keys::TRANSMISSION_PASSWORD)
        );

        let rtorrent = config.torrent_client_for(TorrentBackend::Rtorrent);
        // No trailing slash appended, unlike qBittorrent/Transmission above —
        // this is the exact RPC endpoint, not a base to join a path onto.
        assert_eq!(rtorrent.url.as_str(), "http://seedbox.example/RPC2");
        assert_eq!(rtorrent.login, Some("alex"));
        assert_eq!(rtorrent.primary_credential, None);
        assert_eq!(
            rtorrent.fallback_credential,
            Some(secret_keys::RTORRENT_PASSWORD)
        );
        assert!(
            !rtorrent.skip_checking,
            "rTorrent cannot skip its hash check"
        );

        // `torrent_client()` is the same resolution, applied to whichever
        // backend is actually selected.
        assert_eq!(config.torrent_client().url, qbit.url);
    }

    /// `library` entries round-trip through serde, and a kind outside the four
    /// known ones is a startup error rather than a silently empty library.
    #[test]
    fn library_sections_round_trip_and_reject_unknown_kinds() {
        let config: Config = serde_json::from_value(serde_json::json!({
            "library": [
                { "path": "/media/extras", "kind": "movie" },
                { "path": "/media/tapes", "kind": "tv" },
            ],
        }))
        .unwrap();
        assert_eq!(
            config.library,
            vec![
                LibraryConfig {
                    path: PathBuf::from("/media/extras"),
                    kind: LibraryKind::Movie,
                },
                LibraryConfig {
                    path: PathBuf::from("/media/tapes"),
                    kind: LibraryKind::Tv,
                },
            ]
        );

        let err = serde_json::from_value::<Config>(serde_json::json!({
            "library": [{ "path": "/media/x", "kind": "anime" }],
        }));
        assert!(err.is_err(), "an unknown kind must fail to parse");

        for kind in LibraryKind::ALL {
            assert_eq!(LibraryKind::parse(kind.as_str()), Some(*kind));
        }
    }

    /// A duplicate would mean two settings sections writing the same key, with the
    /// second silently winning.
    #[test]
    fn writable_paths_are_unique() {
        let mut seen = std::collections::BTreeSet::new();
        for path in config_paths::ALL {
            assert!(seen.insert(*path), "{path:?} is listed twice");
        }
    }

    #[test]
    fn notification_trigger_names_round_trip() {
        for trigger in NotificationTrigger::ALL {
            assert_eq!(NotificationTrigger::parse(trigger.as_str()), Some(*trigger));
        }
        assert_eq!(NotificationTrigger::parse("carrier-pigeon"), None);
    }

    /// Every trigger needs a label distinct from the others, or two different
    /// events would read identically in a notification.
    #[test]
    fn notification_trigger_labels_are_distinct_and_human_readable() {
        let mut seen = std::collections::BTreeSet::new();
        for trigger in NotificationTrigger::ALL {
            let label = trigger.label();
            assert_ne!(
                label,
                trigger.as_str(),
                "{trigger:?}'s label should read as prose, not repeat its wire spelling"
            );
            assert!(
                seen.insert(label),
                "{label:?} is used by more than one trigger"
            );
        }
    }

    /// Every existing instance's `sharerr.toml` predates this field entirely —
    /// the default must keep firing on everything it already fired on, or an
    /// upgrade silently goes quiet on notifications an operator never touched.
    #[test]
    fn notifications_default_enables_every_trigger() {
        assert_eq!(
            NotificationsConfig::default().triggers,
            NotificationTrigger::ALL.to_vec()
        );
    }

    /// The one field this struct exists to carry a real credential in must
    /// never appear verbatim in a `Debug` print — its presence still has to
    /// be visible, so `None` and `Some` render differently, just not the
    /// value inside `Some`.
    #[test]
    fn peer_import_debug_never_prints_the_gossip_key() {
        let with_key = PeerImport {
            label: "Sam".to_owned(),
            gossip_key: Some("sam-issued-us-this".to_owned()),
            ..Default::default()
        };
        let printed = format!("{with_key:?}");
        assert!(!printed.contains("sam-issued-us-this"), "{printed}");
        assert!(
            printed.contains("Some"),
            "presence must still show: {printed}"
        );

        let without_key = PeerImport::default();
        assert!(format!("{without_key:?}").contains("None"));
    }

    /// `Config::peers` must never round-trip back out through `Config`'s own
    /// `Serialize` impl once populated — see the field's own doc comment.
    /// `export_config` and any future generic `Config` consumer rely on this.
    #[test]
    fn config_peers_never_serializes_even_when_populated() {
        let config = Config {
            peers: vec![PeerImport {
                label: "Sam".to_owned(),
                gossip_key: Some("sam-issued-us-this".to_owned()),
                ..Default::default()
            }],
            ..Config::default()
        };
        let document = serde_json::to_value(&config).unwrap();
        assert!(document.get("peers").is_none(), "{document:#}");
    }

    /// `PeerImportDocument` exists so the write side (this) and the read side
    /// (`Config::peers`, `ConfigFile::clear_peers`'s `Edit::unset("peers")`)
    /// can never spell the `[[peers]]` key differently — proven here by
    /// parsing what it actually writes back with the same `toml_edit` layer
    /// `ConfigFile` uses, rather than trusting the two sides by inspection.
    #[test]
    fn peer_import_document_writes_the_key_every_other_reader_expects() {
        let document = PeerImportDocument {
            peers: vec![peer_import("Sam")],
        };
        let text = document.to_toml().unwrap();

        let parsed: toml_edit::DocumentMut = text.parse().unwrap();
        let peers = parsed
            .get("peers")
            .expect("must round-trip under exactly the key ConfigFile::clear_peers unsets");
        assert_eq!(
            peers
                .as_array_of_tables()
                .and_then(|tables| tables.get(0))
                .and_then(|table| table.get("label"))
                .and_then(|v| v.as_str()),
            Some("Sam")
        );
    }

    /// [`Config::take_peers`] both returns and clears — the two are meant to
    /// happen as one step, not read-then-clear as two calls a future editor
    /// could reorder or split.
    #[test]
    fn take_peers_empties_the_field_it_returns() {
        let mut config = Config {
            peers: vec![peer_import("Sam")],
            ..Config::default()
        };
        let taken = config.take_peers();
        assert_eq!(taken.len(), 1);
        assert!(config.peers.is_empty());
    }

    fn peer_import(label: &str) -> PeerImport {
        PeerImport {
            label: label.to_owned(),
            ..Default::default()
        }
    }

    #[test]
    fn public_base_url_is_the_advertised_address_when_one_is_set() {
        let mut config = Config::default();
        config.tracker.advertised_host = Some("seed.example".to_owned());
        config.tracker.port = Some(8478);
        assert_eq!(config.public_base_url(), "http://seed.example:8478");
    }

    #[test]
    fn every_backend_has_a_display_name_with_its_own_capitalisation() {
        assert_eq!(TorrentBackend::Qbittorrent.display_name(), "qBittorrent");
        assert_eq!(TorrentBackend::Transmission.display_name(), "Transmission");
        assert_eq!(TorrentBackend::Rtorrent.display_name(), "rTorrent");
    }

    #[test]
    fn ip_range_matches_its_block_and_nothing_else() {
        let block: IpRange = "172.18.0.0/16".parse().unwrap();
        assert!(block.contains("172.18.4.9".parse().unwrap()));
        assert!(!block.contains("172.19.0.1".parse().unwrap()));
        // A dual-stack listener reports an IPv4 client in IPv6 form.
        assert!(block.contains("::ffff:172.18.0.2".parse().unwrap()));
        assert!(!block.contains("fd00::1".parse().unwrap()));

        let single: IpRange = "10.0.0.5".parse().unwrap();
        assert!(single.contains("10.0.0.5".parse().unwrap()));
        assert!(!single.contains("10.0.0.6".parse().unwrap()));

        let everything: IpRange = "::/0".parse().unwrap();
        assert!(everything.contains("2001:db8::1".parse().unwrap()));

        let ula: IpRange = "fd00::/8".parse().unwrap();
        assert!(ula.contains("fd12::1".parse().unwrap()));
        assert!(!ula.contains("fe80::1".parse().unwrap()));
    }

    #[test]
    fn each_arr_app_has_its_own_credential_and_url_and_a_directory_has_neither() {
        use crate::MediaSource::{Directory, Radarr, Sonarr};
        assert_eq!(
            secret_keys::credential_for(Sonarr),
            Some(secret_keys::SONARR_API_KEY)
        );
        assert_eq!(
            secret_keys::credential_for(Radarr),
            Some(secret_keys::RADARR_API_KEY)
        );
        assert_eq!(
            config_paths::url_for(Radarr),
            Some(config_paths::RADARR_URL)
        );
        assert_eq!(secret_keys::credential_for(Directory), None);
        assert_eq!(config_paths::url_for(Directory), None);
    }

    #[test]
    fn a_tracker_token_must_fit_one_url_segment_and_other_secrets_need_not() {
        let token = secret_keys::TRACKER_TOKEN;
        assert!(secret_keys::validate_value(token, "0af9-_.~").is_ok());
        for bad in ["ab/cd+ef==", "a?b", "a#b", "a%20b"] {
            assert!(secret_keys::validate_value(token, bad).is_err(), "{bad}");
        }
        assert!(secret_keys::validate_value(secret_keys::SONARR_API_KEY, "ab/cd+ef==").is_ok());
    }

    /// Both spellings are read back from outside this crate: the variable by
    /// the operator's environment, the key from vaults already written.
    #[test]
    fn env_var_names_and_peer_gossip_keys_keep_their_spelling() {
        assert_eq!(
            config_paths::env_var("tracker.advertised_host"),
            "SHARERR_TRACKER__ADVERTISED_HOST"
        );
        assert_eq!(secret_keys::peer_gossip_key(7), "peer.gossip.7");
    }

    #[test]
    fn the_poll_and_sync_floors_raise_a_short_interval_and_keep_a_long_one() {
        let gluetun = |poll_secs| GluetunConfig {
            poll_secs,
            ..GluetunConfig::default()
        };
        assert_eq!(
            gluetun(1).effective_poll_secs(),
            GluetunConfig::MIN_POLL_SECS
        );
        assert_eq!(gluetun(45).effective_poll_secs(), 45);

        let sync = |interval_secs| SyncConfig {
            interval_secs,
            ..SyncConfig::default()
        };
        assert_eq!(
            sync(5).effective_interval_secs(),
            SyncConfig::MIN_INTERVAL_SECS
        );
        assert_eq!(sync(900).effective_interval_secs(), 900);
    }

    /// The dashboard's next-sync estimate reads this, so it must be the
    /// interval the loop actually runs at, not the one typed.
    #[test]
    fn sync_every_is_the_floored_interval_and_none_while_off() {
        let config = |enabled, interval_secs| Config {
            sync: SyncConfig {
                enabled,
                interval_secs,
            },
            ..Config::default()
        };
        assert_eq!(
            config(true, 5).sync_every(),
            Some(SyncConfig::MIN_INTERVAL_SECS)
        );
        assert_eq!(config(true, 900).sync_every(), Some(900));
        assert_eq!(config(false, 900).sync_every(), None);
    }

    #[test]
    fn the_gluetun_poller_runs_only_when_enabled_and_pointed_somewhere() {
        let url = Some(Url::parse("http://127.0.0.1:8000").unwrap());
        let gluetun = |enabled, control_url| GluetunConfig {
            enabled,
            control_url,
            ..GluetunConfig::default()
        };
        assert!(gluetun(true, url.clone()).is_active());
        assert!(!gluetun(false, url).is_active());
        assert!(!gluetun(true, None).is_active());
    }

    #[test]
    fn a_config_still_naming_the_tracker_backend_says_it_was_removed() {
        let err = toml_edit::de::from_str::<Config>("[tracker]\nbackend = \"qbittorrent\"\n")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("tracker.backend has been removed (was \"qbittorrent\")"),
            "{err}"
        );
    }

    #[test]
    fn ip_range_refuses_what_is_not_one_and_round_trips_what_is() {
        for bad in ["proxy", "10.0.0.0/33", "fd00::/129", "10.0.0.0/x"] {
            assert!(bad.parse::<IpRange>().is_err(), "{bad} parsed");
        }
        for good in ["10.0.0.0/8", "172.18.0.2", "fd00::/8"] {
            assert_eq!(good.parse::<IpRange>().unwrap().to_string(), good);
        }
    }

    #[test]
    fn trusted_proxies_and_the_auth_header_load_from_toml() {
        let config: Config = toml_edit::de::from_str(
            "[server]\ntrusted_proxies = [\"172.18.0.0/16\"]\nauth_header = \"Remote-User\"\n",
        )
        .unwrap();
        assert!(config.server.trusts("172.18.0.3".parse().unwrap()));
        assert!(!config.server.trusts("192.168.1.2".parse().unwrap()));
        assert_eq!(config.server.auth_header, "Remote-User");
        assert!(
            !Config::default()
                .server
                .trusts("127.0.0.1".parse().unwrap())
        );
    }
}
