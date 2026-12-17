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
