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
    DELUGE_SKIP_CHECKING = "deluge.skip_checking";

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
