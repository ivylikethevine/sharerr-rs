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
pub mod secret_keys;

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
pub mod config_paths;

mod clients;
mod notifications;
mod peer_import;
mod seeding;

pub use clients::{
    DelugeConfig, QbitConfig, RtorrentConfig, TorrentBackend, TorrentClientConfig,
    TransmissionConfig,
};
pub use notifications::{NotificationTrigger, NotificationsConfig, NotifyKind};
pub use peer_import::{PeerImport, PeerImportDocument};
pub use seeding::{QuietHours, SeedingConfig};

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
                skip_checking: self.deluge.skip_checking,
            },
        }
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

#[cfg(test)]
mod tests;
