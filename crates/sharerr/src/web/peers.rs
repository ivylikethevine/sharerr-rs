//! The friends page: who this instance shares with, and on what key.
//!
//! # Why per-friend keys
//!
//! A single `torznab.api_key` shared by everybody makes two ordinary things
//! impossible: seeing whether a friend actually got set up, and cutting one
//! person off without cutting off everyone. A peer is therefore an identity
//! with its own credential, and `last_seen` answers the first question
//! directly.
//!
//! # The key is shown once
//!
//! Same rule as the Torznab key, for the same reason: it has to be copied into
//! somebody else's Prowlarr, so a write-only field would make it useless — but only
//! a SHA-256 is stored, so sharerr genuinely cannot show it again. Losing one means
//! issuing another, which is the correct behaviour for a bearer credential.

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use axum_extra::extract::Form;
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use sharerr_core::config::secret_keys;
use sharerr_core::endpoint::now_epoch;
use sharerr_store::{EndpointKind, Peer, PeerLimits, PeerScope, SeedingSummary};

use super::WebState;
use super::settings::title_case;
use super::templates::{
    PairedPeer, PeerEndpointView, PeerGuidePage, PeerRow, PeersPage, RevealedPeer, SelectOption,
    SetupStep, render,
};
use crate::pairing::Invite;

pub async fn page(State(state): State<WebState>) -> Response {
    render(&build(&state, None).await)
}

#[derive(Debug, Deserialize)]
pub struct AddForm {
    label: String,
    /// Strictly one of `PeerScope`'s names. An unknown value fails
    /// deserialization rather than widening — see the enum's docs. Absent
    /// defaults to `all`, matching the `<select>`'s first option.
    #[serde(default)]
    scope: PeerScope,
}

#[derive(Debug, Deserialize)]
pub struct ScopeForm {
    scope: PeerScope,
}

/// Mint a key, record the peer, and reveal the key exactly once.
pub async fn add(State(state): State<WebState>, Form(form): Form<AddForm>) -> Response {
    let store = ok_or_return!(state.store_or_503().await);

    let (peer, key) = ok_or_return!(mint_peer(&state, &store, form.label.trim(), form.scope).await);
    tracing::info!(peer = %peer.label, scope = peer.scope.as_str(), "added a friend");
    let invite = own_invite(&state, &key, None).await;
    let mut page = build(&state, None).await;
    page.revealed = Some(RevealedPeer {
        id: peer.id,
        label: peer.label,
        key,
        invite,
    });
    render(&page)
}

/// Mint a key and record a friend holding it, or the page saying why not.
async fn mint_peer(
    state: &WebState,
    store: &sharerr_store::Store,
    label: &str,
    scope: PeerScope,
) -> Result<(Peer, String), Box<Response>> {
    let minted = async {
        let key = crate::secrets::random_hex(crate::secrets::KEY_BYTES)?;
        let peer = store
            .create_peer(label, &SecretString::from(key.clone()), scope)
            .await
            .map_err(|err| match err {
                sharerr_store::StoreError::UserExists { username } => {
                    format!("There is already a friend called {username:?}.")
                }
                sharerr_store::StoreError::InvalidUser(message) => message.to_owned(),
                err => format!("could not add that friend: {err}"),
            })?;
        Ok::<_, String>((peer, key))
    }
    .await;
    match minted {
        Ok(minted) => Ok(minted),
        Err(reason) => Err(Box::new(rejected(state, &reason).await)),
    }
}

/// This instance's side of a friendship as one string: where it is, the key
/// it issued, and its gossip identity when the vault is open. `in_reply_to`
/// names the friend's key the string answers, on a reply.
async fn own_invite(state: &WebState, key: &str, in_reply_to: Option<String>) -> String {
    let pubkey = state
        .serve
        .gossip_identity()
        .await
        .map(|identity| identity.pubkey_hex());
    let mut invite = Invite::new(state.serve.public_base_url().await, key.to_owned(), pubkey);
    invite.in_reply_to = in_reply_to;
    invite.encode()
}

#[derive(Debug, Deserialize)]
pub struct PairForm {
    invite: String,
    #[serde(default)]
    label: String,
    #[serde(default)]
    scope: PeerScope,
}

/// Paste a friend's invite. A fresh invite adds them, stores their side, and
/// returns ours to their sharerr over HTTP; a reply fills the row its
/// `in_reply_to` names instead. See [`crate::pairing`].
pub async fn pair(State(state): State<WebState>, Form(form): Form<PairForm>) -> Response {
    let store = ok_or_return!(state.store_or_503().await);
    let invite = match Invite::decode(&form.invite) {
        Ok(invite) => invite,
        Err(reason) => return rejected(&state, &reason).await,
    };
    // The key they issued has to land in the vault, so a vault that will not
    // open stops this before a row exists that nothing could complete.
    let mut vault = match state.serve.open_vault().await {
        Ok(vault) => vault,
        Err(reason) => {
            return rejected(
                &state,
                &format!("the vault must be open to store the key they issued: {reason}"),
            )
            .await;
        }
    };

    if let Some(hash) = &invite.in_reply_to {
        let peer = match store.peer_by_key_hash(hash).await {
            Ok(Some(peer)) => peer,
            Ok(None) => {
                return rejected(
                    &state,
                    "that reply answers a key this instance never issued, or one since revoked",
                )
                .await;
            }
            Err(err) => return rejected(&state, &format!("could not look that up: {err}")).await,
        };
        if let Err(reason) = crate::pairing::apply_invite(&store, &mut vault, &peer, &invite).await
        {
            return rejected(&state, &reason).await;
        }
        tracing::info!(peer = %peer.label, "paired: applied a friend's reply");
        let mut page = build(&state, None).await;
        page.paired = Some(PairedPeer {
            label: peer.label,
            return_failure: None,
        });
        return render(&page);
    }

    let label = form.label.trim().to_owned();
    if label.is_empty() {
        return rejected(&state, "give this friend a name before pairing").await;
    }
    let (peer, key) = ok_or_return!(mint_peer(&state, &store, &label, form.scope).await);
    if let Err(reason) = crate::pairing::apply_invite(&store, &mut vault, &peer, &invite).await {
        return rejected(&state, &reason).await;
    }
    tracing::info!(peer = %peer.label, scope = peer.scope.as_str(), "added a friend from an invite");

    // Our side goes back to them over HTTP under the key they just gave us;
    // if that cannot reach them, the same facts become a reply to send by hand.
    let request = crate::pairing::PairRequest {
        url: state.serve.public_base_url().await,
        key: key.clone(),
        record: crate::gossip::self_record(&state.serve).await,
    };
    let return_failure = crate::pairing::send_pair(&invite, &request).await.err();
    let mut page = build(&state, None).await;
    if let Some(reason) = &return_failure {
        tracing::info!(peer = %peer.label, reason, "paired: could not return our side automatically");
        page.revealed = Some(RevealedPeer {
            id: peer.id,
            label: peer.label.clone(),
            invite: own_invite(
                &state,
                &key,
                Some(sharerr_lighthouse::hash_key(&invite.key)),
            )
            .await,
            key,
        });
    }
    page.paired = Some(PairedPeer {
        label: peer.label,
        return_failure,
    });
    render(&page)
}

/// Stop honouring a friend's key, keeping the row so the operator can see it
/// happened. `revoke_peer`'s `false` — already revoked — is not an error worth
/// showing.
pub async fn revoke(State(state): State<WebState>, Path(id): Path<i64>) -> Response {
    let store = ok_or_return!(state.store_or_503().await);
    let result = store.revoke_peer(id).await;
    if result.is_ok() {
        tracing::info!(peer_id = id, "revoked a friend's key");
        crate::notify::send(
            &state.serve,
            sharerr_core::config::NotificationTrigger::PeerRevoked,
            &format!("revoked friend #{id}'s key"),
        )
        .await;
    }
    applied(&state, result, "revoke that key").await
}

/// A blank field means no cap, as a select's "any resolution" does.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct LimitsForm {
    max_size_gib: String,
    max_height: String,
}

const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

/// Whole GiB render without a fraction, and anything else to one decimal place.
fn format_gib(bytes: i64) -> String {
    #[allow(clippy::cast_precision_loss, reason = "a display value")]
    let gib = bytes as f64 / GIB;
    if gib.fract() == 0.0 {
        format!("{gib:.0}")
    } else {
        format!("{gib:.1}")
    }
}

fn parse_limits(form: &LimitsForm) -> Result<(Option<i64>, Option<i64>), String> {
    let max_size = match form.max_size_gib.trim() {
        "" => None,
        text => {
            let gib: f64 = text
                .parse()
                .ok()
                .filter(|gib: &f64| gib.is_finite() && *gib > 0.0)
                .ok_or_else(|| "the size cap must be a positive number of GiB".to_owned())?;
            // Saturates at the top of `i64`, which is no file's size anyway.
            #[allow(clippy::cast_possible_truncation, reason = "see the comment above")]
            Some((gib * GIB) as i64)
        }
    };
    let max_height = match form.max_height.trim() {
        "" => None,
        text => Some(
            text.parse::<i64>()
                .ok()
                .filter(|height| *height > 0)
                .ok_or_else(|| "the resolution cap must be a height such as 1080".to_owned())?,
        ),
    };
    Ok((max_size, max_height))
}

/// Change the largest file and highest resolution a friend is offered.
pub async fn set_limits(
    State(state): State<WebState>,
    Path(id): Path<i64>,
    Form(form): Form<LimitsForm>,
) -> Response {
    let (max_size, max_height) = match parse_limits(&form) {
        Ok(limits) => limits,
        Err(reason) => return rejected(&state, &reason).await,
    };
    let store = ok_or_return!(state.store_or_503().await);
    let result = store.set_peer_limits(id, max_size, max_height).await;
    if result.is_ok() {
        tracing::info!(
            peer_id = id,
            max_size,
            max_height,
            "changed a friend's caps"
        );
    }
    applied(&state, result, "change that").await
}

/// Change what a friend is allowed to see.
pub async fn set_scope(
    State(state): State<WebState>,
    Path(id): Path<i64>,
    Form(form): Form<ScopeForm>,
) -> Response {
    let store = ok_or_return!(state.store_or_503().await);
    let result = store.set_peer_scope(id, form.scope).await;
    if result.is_ok() {
        tracing::info!(
            peer_id = id,
            scope = form.scope.as_str(),
            "changed what a friend can see"
        );
    }
    applied(&state, result, "change that").await
}

#[derive(Debug, Deserialize)]
pub struct GossipForm {
    url: String,
    key: String,
    #[serde(default)]
    clear_key: Option<String>,
}

/// Configure the outbound half of a friendship: where their sharerr is, and the
/// key they issued us. The URL lands in the database; the key in the vault —
/// unlike our own peers' key *hashes*, it is a secret sharerr replays.
pub async fn set_gossip(
    State(state): State<WebState>,
    Path(id): Path<i64>,
    Form(form): Form<GossipForm>,
) -> Response {
    let store = ok_or_return!(state.store_or_503().await);

    // The URL is written first, and only then the key: `set_peer_gossip_url`
    // answers whether the peer exists at all, so a `POST` for a peer deleted
    // from another tab cannot leave an orphan `peer.gossip.{id}` in the vault
    // that nothing could ever remove. The URL half is what the vault half is
    // *for*, so a peer that cannot take the URL takes no key. Parsing and
    // normalizing both live in `set_peer_gossip_url`, so a bad URL and a
    // nonexistent peer both surface here rather than one being caught earlier
    // by a second copy of the same check.
    let result = store.set_peer_gossip_url(id, Some(&form.url)).await;
    match result {
        Ok(true) => {}
        Ok(false) => return rejected(&state, "there is no friend with that id any more").await,
        Err(err) => return rejected(&state, &format!("could not save that: {err}")).await,
    }

    // The key is optional and write-only, same rules as every stored secret:
    // blank means leave alone, the checkbox means clear.
    let key = form.key.trim().to_owned();
    let clear = form.clear_key.is_some();
    if !key.is_empty() || clear {
        let written = state
            .serve
            .with_vault(move |mut vault| {
                let vault_key = secret_keys::peer_gossip_key(id);
                let result = if clear {
                    vault.remove(&vault_key).map(|_| ())
                } else {
                    vault.put(&vault_key, &SecretString::from(key))
                };
                Ok(result.map_err(|err| format!("could not store the key: {err}")))
            })
            .await;
        // The outer `Err` is the vault not opening, rejected as it reads; the
        // inner one the write itself.
        if let Err(reason) = written.and_then(|written| written) {
            return rejected(&state, &reason).await;
        }
    }

    tracing::info!(peer_id = id, "updated a friend's gossip settings");
    Redirect::to("/peers").into_response()
}

/// Remove a friend entirely, freeing the name for reuse.
pub async fn delete(State(state): State<WebState>, Path(id): Path<i64>) -> Response {
    let store = ok_or_return!(state.store_or_503().await);
    let result = store.delete_peer(id).await;
    if result.is_ok() {
        tracing::info!(peer_id = id, "deleted a friend");
        // The row is gone; the friend's gossip key must not outlive it as an
        // orphan only `sharerr vault list` can see. Best-effort: a vault that
        // will not open now is a startup problem the operator already knows
        // about, not a reason to fail a delete that has already happened.
        // `peers.id` is AUTOINCREMENT, so a leftover can never re-attach.
        let removed = state
            .serve
            .with_vault(move |mut vault| {
                Ok(vault
                    .remove(&secret_keys::peer_gossip_key(id))
                    .map_err(|err| err.to_string()))
            })
            .await;
        match removed {
            Ok(Ok(_)) => {}
            Ok(Err(err)) => {
                tracing::warn!(peer_id = id, error = %err, "could not remove the friend's gossip key");
            }
            Err(err) => {
                tracing::warn!(peer_id = id, error = %err, "could not open the vault to remove the friend's gossip key");
            }
        }
    }
    applied(&state, result, "delete that friend").await
}

/// The literal XML this friend's Prowlarr would fetch: their scope, their
/// links, their key's own view. Scope filtering happens per key, so "why
/// can't Sam find the album" otherwise means hand-crafting a Torznab query
/// with Sam's key — this button answers it in one click.
///
/// Rendered through [`crate::torznab::render_feed`], the same function the
/// real `/torznab` route calls — not a second, hand-built HTML table that
/// could show a field the real feed gets right (or wrong) differently. The
/// honest test of scoping is not what the rules *say* a friend can see, but
/// literally what the feed *serves* them, byte for byte.
pub async fn feed_preview(State(state): State<WebState>, Path(id): Path<i64>) -> Response {
    let store = ok_or_return!(state.store_or_503().await);

    let peer = match store.peer(id).await {
        Ok(Some(peer)) => peer,
        Ok(None) => return (StatusCode::NOT_FOUND, "no such friend").into_response(),
        Err(err) => return rejected_response(&format!("could not read that friend: {err}")),
    };

    render_preview(&state, peer.scope, &peer.limits(), &peer.key_hash).await
}

/// Stands in for a friend's `key_hash` on the links of a scope preview, where
/// no friend, and so no key, exists yet.
const PREVIEW_TOKEN: &str = "preview";

/// What a friend with a given scope would be served, before one is added: the
/// same render as [`feed_preview`], so scoping can be checked before a key is
/// handed over. Its links carry a placeholder token the tracker refuses.
pub async fn scope_preview(
    State(state): State<WebState>,
    Query(form): Query<ScopeForm>,
) -> Response {
    render_preview(&state, form.scope, &PeerLimits::default(), PREVIEW_TOKEN).await
}

async fn render_preview(
    state: &WebState,
    scope: PeerScope,
    limits: &PeerLimits,
    token: &str,
) -> Response {
    let matched = match crate::torznab::collect(
        &state.serve,
        &crate::torznab::SearchQuery::default(),
        scope,
        limits,
        token,
    )
    .await
    {
        Ok(matched) => matched,
        Err((status, reason)) => return (status, reason).into_response(),
    };

    crate::torznab::xml(crate::torznab::render_feed(&matched))
}

/// The most recently observed sighting of one [`EndpointKind`], relying on
/// [`sharerr_store::Store::peer_endpoints_for`]'s own
/// `observed_at DESC, id DESC` ordering — so the *first* match here is
/// already the newest, and re-deriving that with `max_by_key` would in fact
/// pick the *oldest* of a tied `observed_at`.
pub(crate) fn latest_endpoint(
    endpoints: &[sharerr_store::PeerEndpoint],
    kind: EndpointKind,
) -> Option<&sharerr_store::PeerEndpoint> {
    endpoints.iter().find(|endpoint| endpoint.kind == kind)
}

/// Download every active friend as a one-time `[[peers]]` restore block —
/// the export half of `sharerr_core::config::PeerImport`; see
/// `SETTINGS.md`'s "Restoring friends after a full data-directory
/// loss". Meant to be saved somewhere outside sharerr (a password manager,
/// an offline backup) and hand-pasted back into `sharerr.toml` only if the
/// data directory is ever lost — this does not write anywhere itself.
///
/// A revoked friend is deliberately excluded: importing this block always
/// creates an *active* peer, and a revoked friend flowing back through it
/// would silently un-revoke them on the next restore. No friend's own key
/// *into* this instance ever appears here, revoked or not — only a one-way
/// hash of it was ever stored, so there is nothing to export; a restore
/// always mints a fresh one, exactly like adding a friend normally.
pub async fn export(State(state): State<WebState>) -> Response {
    let store = ok_or_return!(state.store_or_503().await);

    let active = match store.active_peers().await {
        Ok(active) => active,
        Err(err) => return rejected(&state, &format!("could not list friends: {err}")).await,
    };

    let peer_ids: Vec<i64> = active.iter().map(|peer| peer.id).collect();
    let endpoints_by_peer = store
        .peer_endpoints_for(&peer_ids)
        .await
        .unwrap_or_default();

    // Only opened when at least one active friend actually has a gossip key
    // stored — `Vault::key_names` (via `secrets_present`, the same call the
    // settings page's "stored"/"not set" badges use) answers that without
    // deriving the master key, so the common case — nobody has an outbound
    // gossip relationship configured yet — costs nothing beyond a file read.
    // A failure to then open the vault degrades the export rather than
    // failing it outright: every other field is still useful on its own,
    // and the missing keys are called out in the file.
    let stored_secrets = super::settings::secrets_present(&state.serve.config().await).await;
    let any_gossip_key = active
        .iter()
        .any(|peer| stored_secrets.contains(&secret_keys::peer_gossip_key(peer.id)));
    let vault = if any_gossip_key {
        state.serve.open_vault().await.ok()
    } else {
        None
    };
    let vault_unavailable = any_gossip_key && vault.is_none();

    let imports: Vec<sharerr_core::config::PeerImport> = active
        .iter()
        .map(|peer| {
            let last_addr = endpoints_by_peer
                .get(&peer.id)
                .map(Vec::as_slice)
                .and_then(|endpoints| latest_endpoint(endpoints, EndpointKind::Api))
                .map(|endpoint| endpoint.addr.clone());
            let gossip_key = vault.as_ref().and_then(|vault| {
                vault
                    .get(&secret_keys::peer_gossip_key(peer.id))
                    .ok()
                    .flatten()
                    .map(|secret| secret.expose_secret().to_owned())
            });

            sharerr_core::config::PeerImport {
                label: peer.label.clone(),
                scope: peer.scope.as_str().to_owned(),
                max_size_bytes: peer.max_size_bytes,
                max_height: peer.max_height,
                last_addr,
                gossip_url: peer.gossip_url.clone(),
                gossip_key,
            }
        })
        .collect();

    let mut text = match (sharerr_core::config::PeerImportDocument { peers: imports }).to_toml() {
        Ok(text) => text,
        Err(err) => return rejected(&state, &format!("could not export friends: {err}")).await,
    };
    if vault_unavailable {
        text = format!(
            "# The vault could not be opened during this export, so no gossip keys are\n\
             # included below even for friends that have one configured. Re-export once\n\
             # the vault is reachable to capture them.\n\n{text}"
        );
    }

    tracing::info!(count = active.len(), "exported a [[peers]] restore block");

    super::toml_download("sharerr-peers-export.toml", text)
}

fn rejected_response(message: &str) -> Response {
    (StatusCode::BAD_REQUEST, message.to_owned()).into_response()
}

/// The shared tail of every peer mutation: back to the list on success, or the
/// page again with the failure sentence.
async fn applied<T>(
    state: &WebState,
    result: Result<T, sharerr_store::StoreError>,
    action: &str,
) -> Response {
    match result {
        Ok(_) => Redirect::to("/peers").into_response(),
        Err(err) => rejected(state, &format!("could not {action}: {err}")).await,
    }
}

async fn rejected(state: &WebState, message: &str) -> Response {
    tracing::warn!(message, "rejected a peers change");
    let page = build(state, Some(message.to_owned())).await;
    (axum::http::StatusCode::BAD_REQUEST, render(&page)).into_response()
}

/// Every friend's row. Their endpoint history comes in one round trip rather than
/// one per friend. The seeding count rides alongside, per friend since their caps and
/// tags make it theirs alone: it is the concrete answer to what "Can see: TV only"
/// means.
async fn rows(
    store: &sharerr_store::Store,
    config: &sharerr_core::Config,
) -> Result<Vec<PeerRow>, String> {
    let peers = store
        .list_peers()
        .await
        .map_err(|err| format!("could not list friends: {err}"))?;
    let peer_ids: Vec<i64> = peers.iter().map(|peer| peer.id).collect();
    let (endpoints_by_peer, counts) = tokio::join!(
        store.peer_endpoints_for(&peer_ids),
        store.seeding_summaries(&peers),
    );
    let endpoints_by_peer = endpoints_by_peer.unwrap_or_default();
    let counts = counts.ok();
    let stored_secrets = super::settings::secrets_present(config).await;
    Ok(peers
        .iter()
        .enumerate()
        .map(|(index, peer)| {
            let endpoints = endpoints_by_peer
                .get(&peer.id)
                .map_or(&[][..], Vec::as_slice);
            let key_set = stored_secrets.contains(&secret_keys::peer_gossip_key(peer.id));
            let sharing = counts.as_ref().map(|counts| counts[index]);
            PeerRow {
                friend_tag: peer.limits().friend.map_or_default(|friend| {
                    format!("{}-{friend}", config.tag.to_ascii_lowercase())
                }),
                ..row(peer, endpoints, key_set, sharing)
            }
        })
        .collect())
}

async fn build(state: &WebState, error: Option<String>) -> PeersPage {
    let config = state.serve.config().await;

    let listed = match state.serve.store().await {
        Ok(store) => rows(&store, &config).await,
        Err(reason) => Err(reason),
    };
    let (peers, list_error) = match listed {
        Ok(peers) => (peers, None),
        Err(reason) => (Vec::new(), Some(reason)),
    };

    PeersPage {
        signed_in: true,
        scope_options: scope_options(),
        peers,
        error: error.or(list_error),
        revealed: None,
        paired: None,
        // The live endpoint, not `config.public_base_url()` — see
        // `ServeState::public_base_url`'s docs: a gluetun-only deployment
        // must advertise the resolved address here too.
        feed_url: format!("{}/api", state.serve.public_base_url().await),
    }
}

/// Every scope a friend can be given, for the add and edit forms.
pub(crate) fn scope_options() -> Vec<SelectOption> {
    PeerScope::ALL
        .iter()
        .map(|scope| SelectOption {
            value: scope.as_str(),
            label: title_case(scope.label()),
        })
        .collect()
}

fn row(
    peer: &Peer,
    endpoints: &[sharerr_store::PeerEndpoint],
    gossip_key_set: bool,
    sharing: Option<SeedingSummary>,
) -> PeerRow {
    let setup = setup_steps(peer, endpoints);
    PeerRow {
        sharing: sharing.map(|summary| summary.count.unsigned_abs() as usize),
        sharing_size: sharing.map_or_default(|summary| bytes_or_empty(summary.size)),
        served: bytes_or_empty(peer.downloaded),
        shared_on: bytes_or_empty(peer.uploaded),
        id: peer.id,
        label: peer.label.clone(),
        scope: peer.scope.as_str(),
        scope_label: peer.scope.label(),
        max_size_gib: peer.max_size_bytes.map_or_default(format_gib),
        max_height: peer.max_height.unwrap_or(0),
        friend_tag: String::new(),
        created: ago(peer.created_at),
        created_absolute: absolute(peer.created_at),
        last_seen: match peer.last_seen_at {
            Some(at) => ago(at),
            // The answer an operator is actually looking for: the friend has the
            // key but has never used it, so they have not finished setting up.
            None => "never".to_owned(),
        },
        last_seen_absolute: peer.last_seen_at.map_or_default(absolute),
        revoked: peer.is_revoked(),
        revoked_when: peer.revoked_at.map_or_default(ago),
        // Truncated: this is a recogniser, not a copy source — the full key
        // travels peer-to-peer inside signed records, never through this page.
        pubkey_short: peer
            .pubkey
            .as_deref()
            .map(|pk| format!("{}…", &pk[..pk.len().min(12)])),
        gossip_url: peer.gossip_url.clone().unwrap_or_default(),
        gossip_key_set,
        endpoints: endpoints
            .iter()
            .map(|e| PeerEndpointView {
                kind: e.kind.as_str(),
                addr: e.addr.clone(),
                seen: ago(e.observed_at),
                via: e.via.as_str(),
            })
            .collect(),
        setup_done: setup.iter().filter(|step| step.done).count(),
        setup,
    }
}

/// Each setup step's label and the hint shown while it is not done, in the
/// order a friend gets through them.
pub(crate) const SETUP_STEPS: [(&str, &str); 4] = [
    ("Key issued", ""),
    (
        "Feed pulled",
        "Their Prowlarr has not used the key yet: the indexer is not added, or its test failed.",
    ),
    (
        "First announce",
        "Their torrent client has not reached the tracker yet: nothing grabbed from the feed, \
         or the advertised address is not reachable from their side.",
    ),
    (
        "Runs sharerr (optional)",
        "Only for a friend who runs sharerr: their instance has not introduced itself yet.",
    ),
];

/// [`SETUP_STEPS`], with what the row can prove about each. "Feed pulled" is
/// any authenticated use of the key, the feed or gossip: a friend who runs
/// sharerr pairs through gossip before Prowlarr ever pulls, and either shows
/// the key works. "First announce" is their torrent client reaching the
/// tracker with the key, which the tracker records as a `client` address
/// seen directly.
pub(crate) fn setup_steps(
    peer: &Peer,
    endpoints: &[sharerr_store::PeerEndpoint],
) -> Vec<SetupStep> {
    let announced = endpoints
        .iter()
        .any(|e| e.kind == EndpointKind::Client && e.via == sharerr_store::ObservedVia::Direct);
    let done = [
        true,
        peer.last_seen_at.is_some(),
        announced,
        peer.pubkey.is_some(),
    ];
    SETUP_STEPS
        .iter()
        .zip(done)
        .map(|(&(label, hint), done)| SetupStep {
            label,
            done,
            hint: hint.to_owned(),
            href: "",
        })
        .collect()
}

/// `GET /peers/{id}/guide`: the printable setup guide, with a blank for
/// the key, since the one the friend holds is never readable again.
pub async fn guide(State(state): State<WebState>, Path(id): Path<i64>) -> Response {
    render_guide(&state, id, None).await
}

/// `POST /peers/{id}/guide`: the same guide with the key filled in, from
/// the reveal block of the response that minted it. A POST rather than a
/// query parameter so the key never lands in a URL, a history or a log.
pub async fn guide_with_key(
    State(state): State<WebState>,
    Path(id): Path<i64>,
    Form(form): Form<GuideForm>,
) -> Response {
    let key = form.key.trim();
    render_guide(&state, id, (!key.is_empty()).then(|| key.to_owned())).await
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
pub struct GuideForm {
    key: String,
}

async fn render_guide(state: &WebState, id: i64, key: Option<String>) -> Response {
    let store = ok_or_return!(state.store_or_503().await);
    let peer = match store.peer(id).await {
        Ok(Some(peer)) => peer,
        Ok(None) => return (StatusCode::NOT_FOUND, "no such friend").into_response(),
        Err(err) => return rejected_response(&format!("could not load that friend: {err}")),
    };
    render(&PeerGuidePage {
        signed_in: true,
        label: peer.label,
        scope_label: peer.scope.label(),
        feed_url: format!("{}/api", state.serve.public_base_url().await),
        key,
    })
}

/// A byte count rendered for a cell, or empty for zero so the template can
/// show a dash: "0 B served" reads as a measurement, and it is not one yet.
pub(crate) fn bytes_or_empty(bytes: i64) -> String {
    if bytes > 0 {
        super::items::human_size(bytes.unsigned_abs())
    } else {
        String::new()
    }
}

/// Which relative-time bucket a moment falls into, and the whole-unit count
/// within it. `ago` and `topology::compact_ago` share this ladder and differ
/// only in the words they wrap it in — this is the one function whose
/// thresholds a single test can cover for both.
pub(crate) enum AgoBucket {
    Now,
    Minutes(i64),
    Hours(i64),
    Days(i64),
}

pub(crate) fn ago_bucket(epoch_secs: i64) -> AgoBucket {
    // Includes negative values, which mean a clock that moved backwards.
    let seconds = now_epoch().saturating_sub(epoch_secs);

    match seconds {
        s if s < 60 => AgoBucket::Now,
        s if s < 3_600 => AgoBucket::Minutes(s / 60),
        s if s < 86_400 => AgoBucket::Hours(s / 3_600),
        s => AgoBucket::Days(s / 86_400),
    }
}

/// Coarse relative time.
///
/// Relative rather than absolute because the question is always "recently?", never
/// "at what o'clock?" — and a relative string needs no timezone, which a container
/// usually does not have configured. `pub(crate)` because the status page's
/// one-glance line answers the same "recently?" question.
pub(crate) fn ago(epoch_secs: i64) -> String {
    match ago_bucket(epoch_secs) {
        AgoBucket::Now => "just now".to_owned(),
        AgoBucket::Minutes(n) => format!("{n} minute(s) ago"),
        AgoBucket::Hours(n) => format!("{n} hour(s) ago"),
        AgoBucket::Days(n) => format!("{n} day(s) ago"),
    }
}

/// The absolute instant behind a relative string, for a `title=` tooltip.
///
/// `ago` answers "recently?", which is nearly always the question — but not
/// "which of these two happened first" once both of them read "3 day(s) ago".
/// UTC with no conversion: a container's local zone is usually unset, so an
/// offset here would be a guess dressed up as a fact. Formatted by hand rather
/// than through `time`'s `format_description!`, which needs the `macros`
/// feature the workspace does not enable.
pub(crate) fn absolute(epoch_secs: i64) -> String {
    let Ok(at) = time::OffsetDateTime::from_unix_timestamp(epoch_secs) else {
        // Only reachable for a timestamp outside year ±9999 — a corrupt row
        // rather than anything an operator did. An empty title just omits the
        // tooltip, which beats rendering "invalid" next to a real time.
        return String::new();
    };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC",
        at.year(),
        u8::from(at.month()),
        at.day(),
        at.hour(),
        at.minute(),
        at.second()
    )
}

/// How long something took, given a start and an end.
///
/// Sync runs span seconds to minutes, so the units stay coarse: the useful
/// signal is "this pass is taking much longer than the last one", never the
/// exact millisecond.
pub(crate) fn took(started_at: i64, finished_at: i64) -> String {
    match finished_at.saturating_sub(started_at) {
        // A clock that moved backwards mid-run. Reporting a negative duration
        // would read as a bug in sharerr rather than in the host's clock.
        s if s < 0 => String::new(),
        0 => "under a second".to_owned(),
        s if s < 60 => format!("{s}s"),
        s if s < 3_600 => format!("{}m {}s", s / 60, s % 60),
        s => format!("{}h {}m", s / 3_600, (s % 3_600) / 60),
    }
}

#[cfg(test)]
mod tests;
