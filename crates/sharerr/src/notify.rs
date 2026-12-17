//! Outbound notifications: a webhook fired on sync failure or a peer going quiet.
//!
//! # Why the URL is a vault secret, not a config field
//!
//! A Discord webhook URL embeds its own bearer token in the path — posting it is
//! indistinguishable from handing someone your credential. `sharerr.toml` is
//! rewritten in place by the web UI and is the kind of file operators paste into
//! a bug report; the vault is the one place this project already keeps that class
//! of value. See [`sharerr_core::config::secret_keys::NOTIFICATIONS_WEBHOOK_URL`].
//!
//! # Several triggers, one sender
//!
//! [`send`] is the one place a request actually goes out for every trigger but
//! one — [`quiet_peers_loop`] here calls `Webhook::post` directly instead, since
//! it already resolves the webhook once per tick and reuses it across every
//! quiet peer found, where `send` would resolve it again per call. Every
//! trigger checks [`sharerr_core::config::NotificationsConfig::triggers`]
//! before anything else, so a disabled one costs nothing beyond an in-memory
//! read. Callers span `commands::serve`'s background loop (a sync that failed,
//! or a digest of what it added/failed), [`quiet_peers_loop`] itself (a peer
//! whose `last_seen_at` has not moved in longer than
//! `notifications.peer_quiet_secs`), `gluetun::poll_once` (the advertised
//! endpoint rotating), `web::peers::revoke` (a friend's key revoked),
//! `torznab::record_sighting` via [`peer_first_contact`] (a friend's very
//! first sighting), [`reachability_loop`] here (this instance's own tracker
//! address no longer accepting connections), and `commands::serve::background`
//! again for a `[[library]]` path that could not be read. None block on each
//! other, and none failing to reach the webhook stops anything else sharerr
//! does — a notification is best-effort by nature.
//!
//! # The heartbeat is the odd one out
//!
//! [`heartbeat_loop`] never posts to the webhook. It fetches a separate
//! Uptime-Kuma-style push URL on a timer while the instance is healthy, so the
//! monitor on the other end notices *silence*. It shares the trigger list so
//! one tickbox turns it off, but nothing else here — different URL, different
//! verb, different failure semantics (a missed push is the signal).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use secrecy::ExposeSecret;
use sharerr_core::config::{NotificationTrigger, NotifyKind, secret_keys};
use sharerr_core::endpoint::now_epoch;

use crate::state::{NotificationUrl, ServeState};

/// How often the peer-quiet check runs. Peers do not go quiet on a schedule
/// worth polling faster than this — the threshold itself is measured in days —
/// so an hour costs nothing in responsiveness.
const QUIET_CHECK_INTERVAL: Duration = Duration::from_secs(3600);

/// Per-peer dedupe for the quiet-peer notification: which `last_seen_at` this
/// peer was last notified as stale for.
///
/// Not persisted. A restart before the peer reappears costs one duplicate
/// notification for what is, at most, a weekly event — cheaper than a migration
/// for state that is naturally reconstructed the next time the peer is seen.
type QuietNotified = HashMap<i64, i64>;

/// Whether `peer_id` being stale as of `last_seen_at` is new information: `false`
/// if this exact staleness was already reported. Recording happens here too, so a
/// caller cannot check and forget to mark in one step.
fn should_notify(notified: &mut QuietNotified, peer_id: i64, last_seen_at: i64) -> bool {
    notified.insert(peer_id, last_seen_at) != Some(last_seen_at)
}

/// Where notifications go, and in what shape — resolved once.
///
/// Reading the URL means opening the vault, an Argon2 derivation, so a caller
/// with several notifications to send resolves this once and reuses it rather
/// than paying that per message.
struct Webhook {
    url: url::Url,
    kind: NotifyKind,
    client: reqwest::Client,
}

/// The HTTP client every notification shares, built once for the life of the
/// process rather than once per call.
///
/// `webhook()` is the single choke point both callers reach a client
/// through — [`send`], a per-event notification, and `check_quiet_peers`, a
/// per-tick batch — so caching it here covers both the same way
/// `gossip::exchange_loop` and `lighthouse_client::sync_loop` cache theirs
/// for their own loops. Unlike those, `send` has no enclosing loop to build
/// the client ahead of, hence the lazy static instead of a hoisted local.
fn http_client() -> Option<&'static reqwest::Client> {
    static CLIENT: std::sync::OnceLock<Option<reqwest::Client>> = std::sync::OnceLock::new();
    CLIENT
        .get_or_init(
            || match sharerr_client::http_client_with_timeout(Duration::from_secs(10)) {
                Ok(client) => Some(client),
                Err(err) => {
                    tracing::warn!(error = %err, "could not build the notification HTTP client");
                    None
                }
            },
        )
        .as_ref()
}

/// Why a URL stored in the vault could not be used.
enum StoredUrlError {
    Vault(String),
    Unreadable(String),
    Absent,
    Invalid,
}

/// The URL stored under `key`.
async fn stored_url(state: &ServeState, key: &str) -> Result<url::Url, StoredUrlError> {
    let vault = state.open_vault().await.map_err(StoredUrlError::Vault)?;
    let configured = vault
        .get(key)
        .map_err(|err| StoredUrlError::Unreadable(err.to_string()))?
        .ok_or(StoredUrlError::Absent)?;
    url::Url::parse(configured.expose_secret()).map_err(|_| StoredUrlError::Invalid)
}

/// A background sender's URL, from [`ServeState::notification_url`]'s cache
/// rather than a vault open per send: nothing to send to is the ordinary state
/// for most instances, so only a URL that will not parse is worth a warning.
/// The test-send handler reads [`stored_url`] fresh instead, so it reports what
/// the vault holds now.
async fn background_url(state: &ServeState, which: NotificationUrl) -> Option<url::Url> {
    let configured = state.notification_url(which).await?;
    match url::Url::parse(configured.expose_secret()) {
        Ok(url) => Some(url),
        Err(_) => {
            tracing::warn!("{} is not a valid URL — check Settings", which.setting());
            None
        }
    }
}

/// The configured webhook, or `None` when there is none to send through.
async fn webhook(state: &ServeState) -> Option<Webhook> {
    let url = background_url(state, NotificationUrl::Webhook).await?;

    Some(Webhook {
        url,
        kind: state.with_config(|c| c.notifications.kind).await,
        client: http_client()?.clone(),
    })
}

/// Send one notification, if a webhook is configured and `trigger` is
/// enabled. Never fails outward: a misconfigured or unreachable webhook is
/// logged and otherwise ignored, the same as any other best-effort side
/// channel in this codebase.
pub async fn send(state: &ServeState, trigger: NotificationTrigger, message: &str) {
    if !trigger_enabled(state, trigger).await {
        return;
    }
    let Some(webhook) = webhook(state).await else {
        return;
    };
    webhook.post(trigger.label(), message).await;
}

/// Send one notification on request, for the settings page's test button,
/// and say what happened. Unlike [`send`] this ignores the trigger list (the
/// operator asked) and reports every failure in words instead of logging it,
/// since for once there is someone to tell.
pub async fn send_test(state: &ServeState) -> Result<String, String> {
    let url = stored_url(state, secret_keys::NOTIFICATIONS_WEBHOOK_URL)
        .await
        .map_err(|err| match err {
            StoredUrlError::Vault(err) => format!("The vault could not be opened: {err}"),
            StoredUrlError::Unreadable(err) => {
                format!("The stored webhook URL could not be read: {err}")
            }
            StoredUrlError::Absent => "No webhook URL is stored. Save one first.".to_owned(),
            StoredUrlError::Invalid => "The stored webhook URL is not a valid URL.".to_owned(),
        })?;
    let client = http_client()
        .cloned()
        .ok_or_else(|| "The notification HTTP client could not be built.".to_owned())?;
    let kind = state.with_config(|c| c.notifications.kind).await;
    let webhook = Webhook { url, kind, client };
    let status = webhook
        .try_post("test", "A test notification from the Settings page.")
        .await
        .map_err(|reason| format!("Not sent: {reason}."))?;
    Ok(format!(
        "Sent. The {} endpoint answered {status}.",
        kind.as_str()
    ))
}

/// Whether `trigger` is in [`sharerr_core::config::NotificationsConfig::triggers`]
/// — checked ahead of resolving the webhook itself, so a disabled trigger
/// costs nothing beyond reading the in-memory config.
async fn trigger_enabled(state: &ServeState, trigger: NotificationTrigger) -> bool {
    state
        .with_config(|c| c.notifications.triggers.contains(&trigger))
        .await
}

impl Webhook {
    /// Where to POST and what, in this kind's shape; `Err` when the stored URL
    /// lacks a part the kind needs.
    fn request(&self, event: &str, message: &str) -> Result<(url::Url, serde_json::Value), String> {
        use serde_json::json;

        let title = format!("sharerr — {event}");
        Ok(match self.kind {
            NotifyKind::Generic => (
                self.url.clone(),
                json!({ "event": event, "message": message }),
            ),
            // Discord's own webhook shape: a single "content" field, Markdown-ish.
            NotifyKind::Discord => (
                self.url.clone(),
                json!({ "content": format!("**sharerr** — {event}\n{message}") }),
            ),
            // Apprise's API server shape: POST to its own /notify endpoint, which
            // fans this one call out to whatever Apprise itself is configured to
            // reach.
            NotifyKind::Apprise => (self.url.clone(), json!({ "title": title, "body": message })),
            // The topic's URL is what ntfy's apps show, so that is what is
            // stored; JSON publishing wants the server root with the topic in
            // the body. The query (an `auth=` token) stays on the root.
            NotifyKind::Ntfy => {
                let path = self.url.path().trim_end_matches('/');
                let (parent, topic) = path.rsplit_once('/').unwrap_or(("", path));
                if topic.is_empty() {
                    return Err("the ntfy URL names no topic".to_owned());
                }
                let mut root = self.url.clone();
                root.set_path(&format!("{parent}/"));
                (
                    root,
                    json!({ "topic": topic, "title": title, "message": message }),
                )
            }
            NotifyKind::Gotify => (
                self.url.clone(),
                json!({ "title": title, "message": message }),
            ),
            NotifyKind::Telegram => {
                let (url, mut body) = take_params(&self.url, &["chat_id"])?;
                body.insert("text".to_owned(), format!("{title}\n{message}").into());
                (url, body.into())
            }
            // Pushover reads its keys from the body only.
            NotifyKind::Pushover => {
                let (url, mut body) = take_params(&self.url, &["token", "user"])?;
                body.insert("title".to_owned(), title.into());
                body.insert("message".to_owned(), message.into());
                (url, body.into())
            }
        })
    }

    /// Fire-and-log: the shape every background caller wants, since none of
    /// them has anyone to report a failure to.
    async fn post(&self, event: &str, message: &str) {
        match self.try_post(event, message).await {
            Ok(_) => tracing::debug!(event, "sent a notification"),
            Err(reason) => {
                tracing::warn!(
                    event,
                    "could not send a notification: {reason} — check Settings"
                );
            }
        }
    }

    /// One POST, with the outcome as data: the status the endpoint answered,
    /// or why nothing was accepted, in words the settings page can show.
    async fn try_post(&self, event: &str, message: &str) -> Result<reqwest::StatusCode, String> {
        let (url, body) = self.request(event, message)?;
        match self.client.post(url).json(&body).send().await {
            Ok(response) if response.status().is_success() => Ok(response.status()),
            Ok(response) => Err(format!("the webhook responded with {}", response.status())),
            // `without_url`: every kind's URL carries a credential.
            Err(err) => Err(format!(
                "could not reach the webhook: {}",
                err.without_url()
            )),
        }
    }
}

/// `url` without the query parameters `names`, and their values as a JSON
/// object; `Err` names the first one missing.
fn take_params(
    url: &url::Url,
    names: &[&str],
) -> Result<(url::Url, serde_json::Map<String, serde_json::Value>), String> {
    let mut taken = serde_json::Map::new();
    let kept: Vec<(String, String)> = url
        .query_pairs()
        .filter_map(|(key, value)| {
            if names.contains(&key.as_ref()) {
                taken.insert(key.into_owned(), value.into_owned().into());
                None
            } else {
                Some((key.into_owned(), value.into_owned()))
            }
        })
        .collect();
    if let Some(missing) = names.iter().find(|name| !taken.contains_key(**name)) {
        return Err(format!("the URL has no {missing}= parameter"));
    }
    let mut stripped = url.clone();
    stripped.set_query(None);
    if !kept.is_empty() {
        stripped.query_pairs_mut().extend_pairs(kept);
    }
    Ok((stripped, taken))
}

/// A friend was just seen for the first time — `torznab::record_sighting`
/// observed [`sharerr_store::Touch::First`] for them. Fires
/// [`NotificationTrigger::PeerFirstContact`] with their label and how they
/// showed up (feed request or tracker announce).
///
/// The label is looked up here rather than passed in because the tracker's
/// announce path only knows the peer's id; one indexed read on an event that
/// happens once per friend ever is not worth widening both call sites for.
pub async fn peer_first_contact(
    state: &ServeState,
    store: &sharerr_store::Store,
    peer_id: i64,
    kind: sharerr_store::EndpointKind,
) {
    if !trigger_enabled(state, NotificationTrigger::PeerFirstContact).await {
        return;
    }
    let label = match store.peer(peer_id).await {
        Ok(Some(peer)) => peer.label,
        Ok(None) => format!("friend #{peer_id}"),
        Err(err) => {
            tracing::warn!(peer_id, error = %err, "could not look up a peer for its first-contact notification");
            format!("friend #{peer_id}")
        }
    };
    send(
        state,
        NotificationTrigger::PeerFirstContact,
        &first_contact_message(&label, kind),
    )
    .await;
}

/// The one-line body of a first-contact notification, split out so the
/// wording is testable without a store or a vault.
fn first_contact_message(label: &str, kind: sharerr_store::EndpointKind) -> String {
    let how = match kind {
        sharerr_store::EndpointKind::Api => "fetched the feed",
        sharerr_store::EndpointKind::Client => "announced to the tracker",
        sharerr_store::EndpointKind::Tracker => "made contact",
    };
    format!("{label} {how} for the first time")
}

/// How often [`reachability_loop`] dials the advertised tracker address. The
/// check is a single TCP connect bounded by `checks::REACH_TIMEOUT`, so this
/// is about not hammering one's own router, not about cost.
const REACH_CHECK_INTERVAL: Duration = Duration::from_secs(15 * 60);

/// Watch this instance's own advertised tracker address for going
/// unreachable, on a timer. Never returns.
///
/// Gated twice: on `[checks] reachability` (the opt-in that owns the
/// NAT-hairpin caveat — see `checks::check_reachable`) and on the
/// [`NotificationTrigger::TrackerUnreachable`] trigger. It notifies only on
/// the transition from confirmed-reachable to not, so an instance whose
/// router never hairpins is never told its port is closed; it simply never
/// reaches the "reachable" state a later failure would be measured against.
pub async fn reachability_loop(state: Arc<ServeState>) {
    let mut watch = ReachWatch::default();
    loop {
        let (enabled, trigger) = (
            state.with_config(|c| c.checks.reachability).await,
            trigger_enabled(&state, NotificationTrigger::TrackerUnreachable).await,
        );
        if enabled && trigger {
            let base = state.endpoint().current();
            let outcome = crate::checks::check_reachable(base.as_ref()).await;
            if let Some(message) = watch.observe(base.as_ref(), &outcome) {
                send(&state, NotificationTrigger::TrackerUnreachable, &message).await;
            }
        }
        tokio::time::sleep(REACH_CHECK_INTERVAL).await;
    }
}

/// The transition detector behind [`reachability_loop`]: remembers whether
/// the last dial succeeded, and yields a message exactly when a confirmed
/// address stops answering.
#[derive(Debug, Default)]
struct ReachWatch {
    was_reachable: bool,
}

impl ReachWatch {
    /// Feed one dial's outcome; `Some(message)` when it is worth notifying.
    fn observe(
        &mut self,
        base: Option<&url::Url>,
        outcome: &crate::checks::ReachOutcome,
    ) -> Option<String> {
        use crate::checks::ReachOutcome;
        let reachable = outcome.is_reachable();
        let fell = self.was_reachable && !reachable;
        self.was_reachable = reachable;
        if !fell {
            return None;
        }
        let address = base.map_or_default(ToString::to_string);
        Some(match outcome {
            ReachOutcome::Refused(reason) => {
                format!("{address} stopped accepting connections ({reason})")
            }
            ReachOutcome::TimedOut => {
                format!("{address} stopped accepting connections (timed out)")
            }
            ReachOutcome::NotConfigured => {
                "the advertised tracker address is no longer configured".to_owned()
            }
            ReachOutcome::Unusable(reason) => {
                format!("the advertised tracker address became unusable ({reason})")
            }
            ReachOutcome::Reachable => unreachable!("a reachable outcome is never a fall"),
        })
    }
}

/// Push an Uptime-Kuma-style heartbeat on a timer. Never returns.
///
/// Each tick: `notifications.heartbeat_secs` is re-read (so the UI can change
/// it without a restart; `0` parks the loop on a one-minute re-check), the
/// [`NotificationTrigger::Heartbeat`] trigger is consulted, and the push URL
/// is read from the vault. The GET goes out only while the instance would
/// answer `/ready` with 200 — configuration loaded and the syncer built — so
/// a monitor that expects this push sees the same truth `/ready` tells.
///
/// The vault is opened every tick rather than once, the same as
/// `check_quiet_peers`: Argon2 is tens of milliseconds, the minimum tick is
/// a minute, and it means a URL pasted into Settings takes effect on the next
/// beat rather than after a restart.
pub async fn heartbeat_loop(state: Arc<ServeState>) {
    loop {
        let secs = state.with_config(|c| c.notifications.heartbeat_secs).await;
        if secs == 0 {
            tokio::time::sleep(Duration::from_secs(60)).await;
            continue;
        }
        if trigger_enabled(&state, NotificationTrigger::Heartbeat).await
            && is_ready(&state).await
            && let Some((url, client)) = heartbeat_target(&state).await
        {
            push_heartbeat(&client, &url).await;
        }
        tokio::time::sleep(Duration::from_secs(secs)).await;
    }
}

/// The readiness `/ready` reports, without the database round-trip: the
/// configuration loaded and the syncer is built. Cheap enough to ask every
/// beat.
async fn is_ready(state: &ServeState) -> bool {
    state.config_error().await.is_none() && state.syncer().await.is_ok()
}

/// The stored push URL and the shared client, or `None` when there is
/// nothing to push to (the ordinary state — most instances have no monitor).
async fn heartbeat_target(state: &ServeState) -> Option<(url::Url, reqwest::Client)> {
    let url = background_url(state, NotificationUrl::Heartbeat).await?;
    Some((url, http_client()?.clone()))
}

/// One heartbeat: a bare GET, which is what Uptime Kuma's push monitor
/// expects (`/api/push/<token>?status=up&msg=OK&ping=`, all of it already in
/// the stored URL). Best-effort like every other sender here.
async fn push_heartbeat(client: &reqwest::Client, url: &url::Url) {
    match client.get(url.clone()).send().await {
        Ok(response) if response.status().is_success() => {
            tracing::debug!("sent a heartbeat");
        }
        Ok(response) => tracing::warn!(
            status = %response.status(),
            "the heartbeat push URL responded with an error"
        ),
        // `without_url`: the push URL carries the monitor's token.
        Err(err) => {
            let err = err.without_url();
            tracing::warn!(error = %err, "could not reach the heartbeat push URL");
        }
    }
}

/// Watch every friend for having gone quiet, on a timer. Never returns.
pub async fn quiet_peers_loop(state: Arc<ServeState>) {
    let mut notified = QuietNotified::new();
    loop {
        if let Err(reason) = check_quiet_peers(&state, &mut notified).await {
            tracing::debug!(reason, "peer-quiet check skipped");
        }
        tokio::time::sleep(QUIET_CHECK_INTERVAL).await;
    }
}

async fn check_quiet_peers(
    state: &Arc<ServeState>,
    notified: &mut QuietNotified,
) -> Result<(), String> {
    let threshold = state.with_config(|c| c.notifications.peer_quiet_secs).await;
    if threshold == 0 || !trigger_enabled(state, NotificationTrigger::PeerQuiet).await {
        return Ok(());
    }
    // A threshold configured but no webhook to report through is the same as
    // the check being off — cheaper to notice here than to run the query and
    // discard every result. Resolved once and reused for every quiet peer
    // found, so an hourly pass with N quiet friends pays one Argon2
    // derivation, not N.
    let Some(webhook) = webhook(state).await else {
        return Ok(());
    };

    let store = state.store().await?;
    let peers = store.active_peers().await.map_err(|err| err.to_string())?;
    let now = now_epoch();
    let threshold = sharerr_core::saturating_i64(threshold);

    for peer in &peers {
        // A peer never seen at all has not "gone" quiet — it was never
        // otherwise, and there is nothing to compare a silence against.
        let Some(last_seen) = peer.last_seen_at else {
            continue;
        };
        if now - last_seen < threshold {
            continue;
        }
        if !should_notify(notified, peer.id, last_seen) {
            continue;
        }

        webhook
            .post(
                NotificationTrigger::PeerQuiet.label(),
                &format!(
                    "{} has not been seen since {}",
                    peer.label,
                    crate::web::peers::ago(last_seen)
                ),
            )
            .await;
    }

    Ok(())
}

#[cfg(test)]
mod tests;
