//! The `[notifications]` section: which events fire the webhook, and the shape
//! it is sent in.

use super::*;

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
