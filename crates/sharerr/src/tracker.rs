//! sharerr's own BitTorrent tracker, mounted on the `serve` router.
//!
//! The protocol lives in [`sharerr_torrent::announce`]; this is the HTTP skin over
//! it. Three things are decided here rather than there, because all three need
//! something only the running server has.
//!
//! **Admission.** A hash is served only if the store says this instance is sharing
//! it. Without that check anyone who found the port could register a swarm and use
//! a stranger's home connection as tracker infrastructure.
//!
//! **The peer's address.** Taken from the socket, not from what the client claims,
//! because a client behind NAT reports a private address that no other peer can
//! reach. This is why `serve` binds with `into_make_service_with_connect_info`.
//!
//! **The token.** When `tracker.token` is in the vault, announce URLs carry it in
//! the path and a request without it is refused — so possessing the `.torrent` is
//! what grants the right to announce.
//!
//! **Attribution.** The token is not always the one shared instance secret:
//! [`torrent_file`] rewrites the announce URLs of a `.torrent` it serves, in
//! memory rather than caching a variant per peer on disk, to carry the
//! requesting friend's own [`Peer::key_hash`](sharerr_store::Peer::key_hash)
//! instead — see that function's docs. A real announce using it can then be
//! traced back to them, and revoking that friend (which already zeroes their
//! `key_hash` out of the active peers) reaches the tracker too, not just the
//! feed. A magnet built by [`crate::torznab::collect`], when the operator has
//! turned `feed.magnet_links` on for a non-private item, carries the same
//! per-peer token in its `tr` tiers. The instance-wide shared token also
//! works, unattributed, so a magnet or `.torrent` carrying it stays valid
//! whether or not attribution is in play. See [`authenticate_token`].
//!
//! **Accounting.** Every announce carries the client's cumulative `uploaded`
//! and `downloaded`; [`Swarms`](sharerr_torrent::announce::Swarms) turns them
//! into a delta since that peer's previous announce, and a non-zero delta is
//! added to the store (`Store::record_transfer`): to the friend's own row
//! when the announce was attributed, and to the instance total either way.
//! The reasoning is in `migrations/0013_transfer_totals.sql`.
//!
//! **Rotating the shared token.** Overwriting `tracker.token` outright would
//! instantly lock out everyone still relying on the old value. Instead a
//! rotation (`crate::web::settings::rotate_tracker_token`) keeps the previous
//! value valid too, unattributed, until the operator finalizes it away — see
//! [`authenticate_token`] and [`LegacyTokenStatus`].

use std::net::SocketAddr;
use std::sync::Arc;

use axum::extract::{ConnectInfo, Path, Query, RawQuery, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use sharerr_store::{EndpointKind, Store};
use sharerr_torrent::announce::{
    self, AnnounceError, AnnounceRequest, InfoHash, failure_bencode, scrape_bencode,
};
use utoipa_axum::router::OpenApiRouter;

use crate::state::ServeState;

/// The bencoded content type. Clients do not check it, but a browser hitting the
/// endpoint by hand should not be offered a download prompt.
const BENCODE: &str = "text/plain; charset=utf-8";

/// When the previous (rotated-out) shared tracker token was last actually
/// used, so an operator deciding whether to finalize a rotation — see
/// `crate::web::settings::finalize_tracker_token` — can tell "nothing has
/// announced with it in a week" from "no idea, it might still be in use".
///
/// Process-lifetime only, on the same reasoning `crate::gluetun::GluetunStatus`
/// is: losing this on restart is an honest reset back to "unknown", not a
/// correctness problem, so it is not worth a migration to persist.
#[derive(Debug, Default)]
pub struct LegacyTokenStatus {
    last_used_at: tokio::sync::RwLock<Option<i64>>,
}

impl LegacyTokenStatus {
    async fn record_used(&self) {
        *self.last_used_at.write().await = Some(sharerr_core::endpoint::now_epoch());
    }

    /// Cleared when a rotation replaces which token is "previous", or when
    /// that token is finalized away — either way, whatever this used to track
    /// no longer applies.
    pub async fn reset(&self) {
        *self.last_used_at.write().await = None;
    }

    pub async fn snapshot(&self) -> Option<i64> {
        *self.last_used_at.read().await
    }
}

/// Every route the tracker serves.
///
/// Takes the state rather than building it, because the routes may be mounted on
/// *two* listeners — the main router and an optional dedicated `tracker.bind` — and
/// both have to see [`ServeState::swarms`] so peers arriving on either are
/// introduced to each other.
///
/// The token variants are separate routes rather than one optional path segment:
/// axum resolves `/announce` and `/announce/{token}` as distinct patterns, and
/// spelling them out keeps the tokenless case from depending on how an optional
/// extractor behaves when the segment is missing.
pub fn routes(state: Arc<ServeState>) -> axum::Router {
    let (router, _) = api_router().with_state(state).split_for_parts();
    router
}

/// The same routes without state, for [`crate::openapi`].
///
/// Unlike every other surface here these are mounted with `.route` rather than
/// `routes!`, and keep deriving their paths from the constants
/// `sharerr-torrent` writes into announce URLs — that is what stops the two
/// sides of the crate boundary drifting, and it is worth more than the
/// convenience. The document gets them from the handlers' `#[utoipa::path]`
/// attributes instead, listed in `crate::openapi`, and
/// `the_documented_tracker_paths_match_the_constants` holds the literal and
/// the constant together.
pub(crate) fn api_router() -> OpenApiRouter<Arc<ServeState>> {
    OpenApiRouter::new()
        .route(sharerr_torrent::ANNOUNCE_PATH, axum::routing::get(announce))
        .route(
            &format!("{}/{{token}}", sharerr_torrent::ANNOUNCE_PATH),
            axum::routing::get(announce_with_token),
        )
        .route(sharerr_torrent::SCRAPE_PATH, axum::routing::get(scrape))
        .route(
            &format!("{}/{{token}}", sharerr_torrent::SCRAPE_PATH),
            axum::routing::get(scrape_with_token),
        )
        .route("/torrents/{name}", axum::routing::get(torrent_file))
}

/// The announce query string, for the OpenAPI document only.
///
/// Nothing deserializes into this type. The real handler takes `RawQuery` and
/// hands the bytes to [`AnnounceRequest::parse`], because `info_hash` and
/// `peer_id` are **20 raw bytes** percent-encoded, and every string-based
/// extractor replaces the invalid UTF-8 with U+FFFD — destroying the identity
/// the whole protocol is keyed on. So this exists to describe that query to a
/// reader, and `announce_query_matches_the_parser` keeps it honest against the
/// parser's own field names.
#[derive(utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[allow(
    dead_code,
    reason = "documentation shape; the handler parses raw bytes"
)]
pub struct AnnounceParams {
    /// The torrent's info hash: 20 raw bytes, percent-encoded. **Not hex.**
    #[param(required = true)]
    info_hash: String,
    /// The client's own id: 20 raw bytes, percent-encoded.
    #[param(required = true)]
    peer_id: String,
    /// The port the client accepts connections on.
    #[param(required = true, example = 6881)]
    port: u16,
    /// Bytes still to download. `0` means a seeder.
    #[param(required = true)]
    left: u64,
    /// Bytes uploaded for this torrent since the client started it. Cumulative;
    /// the tracker keeps only the change since this peer's previous announce.
    uploaded: Option<u64>,
    /// Bytes downloaded for this torrent since the client started it, read the
    /// same way. This is what the status page's "served" figure and a friend's
    /// own served figure are built from.
    downloaded: Option<u64>,
    /// `started`, `stopped`, `completed`, or absent for a periodic re-announce.
    event: Option<String>,
    /// `1` for the compact peer list. Anything else returns the dictionary form.
    compact: Option<u8>,
    /// How many peers to return.
    numwant: Option<usize>,
    /// The client's own address. Honoured **only when it is a private address** —
    /// otherwise the connection's source address wins, so a peer cannot announce
    /// somebody else into the swarm.
    ip: Option<String>,
}

/// The scrape query string. Documentation-only, for the same reason as
/// [`AnnounceParams`].
#[derive(utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[allow(
    dead_code,
    reason = "documentation shape; the handler parses raw bytes"
)]
pub struct ScrapeParams {
    /// One or more info hashes, 20 raw bytes each, percent-encoded. Repeat the
    /// parameter for several. Omitted entirely means every torrent this instance
    /// shares with the caller.
    info_hash: Option<String>,
}

/// What every tracker route documents about its one status code.
const ALWAYS_200: &str = "A bencoded dictionary. **Always 200** — the BitTorrent tracker protocol \
     reports refusal as a bencoded `failure reason` key, not as an HTTP status, so a \
     client that only checks the status code will read an error as a swarm.";

/// `GET /announce`.
#[utoipa::path(
    get,
    path = "/announce",
    tag = "tracker",
    operation_id = "announce",
    params(AnnounceParams),
    responses((status = 200, content_type = "text/plain", body = String, description = ALWAYS_200)),
)]
pub async fn announce(
    State(state): State<Arc<ServeState>>,
    ConnectInfo(remote): ConnectInfo<SocketAddr>,
    RawQuery(query): RawQuery,
) -> Response {
    respond(&state, None, remote, query).await
}

/// `GET /announce/{token}`.
#[utoipa::path(
    get,
    path = "/announce/{token}",
    tag = "tracker",
    operation_id = "announceWithToken",
    params(
        ("token" = String, Path, description =
         "The announce token baked into this torrent's announce URL. Identifies which \
          peer is announcing, so a swarm can be attributed and one friend's access \
          revoked without disturbing anyone else's."),
        AnnounceParams,
    ),
    responses((status = 200, content_type = "text/plain", body = String, description = ALWAYS_200)),
)]
pub async fn announce_with_token(
    State(state): State<Arc<ServeState>>,
    Path(token): Path<String>,
    ConnectInfo(remote): ConnectInfo<SocketAddr>,
    RawQuery(query): RawQuery,
) -> Response {
    respond(&state, Some(token), remote, query).await
}

async fn respond(
    state: &ServeState,
    token: Option<String>,
    remote: SocketAddr,
    query: Option<String>,
) -> Response {
    // `RawQuery` rather than `Query<T>`: info_hash is 20 raw bytes, and every
    // string-based extractor replaces the invalid UTF-8 with U+FFFD and destroys
    // the identity the whole protocol is keyed on.
    let query = query.unwrap_or_default();

    match handle_announce(state, token, remote, query.as_bytes()).await {
        Ok(body) => bencode(body),
        Err(err) => {
            tracing::debug!(error = %err, %remote, "refused an announce");
            bencode(failure_bencode(&err.to_string()))
        }
    }
}

async fn handle_announce(
    state: &ServeState,
    token: Option<String>,
    remote: SocketAddr,
    query: &[u8],
) -> Result<Vec<u8>, AnnounceError> {
    // Parsed first: a malformed query needs neither lookup below.
    let request = AnnounceRequest::parse(query)?;

    // Fails closed: an announce this instance cannot check the token for is
    // no more admissible than one for a hash it cannot check either — see
    // `is_served`'s own identical reasoning. The two checks are independent,
    // so they run together.
    let (auth, served) = tokio::join!(
        authenticate(state, token.as_deref()),
        is_served(state, &request.info_hash)
    );
    let (store, auth) = auth?;
    if !served {
        return Err(AnnounceError::UnknownTorrent);
    }

    let addr = request.resolve_addr(remote.ip());
    let response = state.swarms().announce(&request, addr);

    if let Some(peer_id) = auth.attributed_to {
        crate::torznab::record_sighting(
            state,
            &store,
            peer_id,
            auth.last_seen_at,
            EndpointKind::Client,
            Some(&addr.to_string()),
        )
        .await;
    }
    // After the sighting, so a friend's first-ever announce is recorded as
    // contact before its bytes are. `record_transfer` is a no-op on an empty
    // delta, the common case for a seeded torrent nobody is pulling.
    let moved = response.transferred;
    if let Err(err) = store
        .record_transfer(auth.attributed_to, moved.downloaded, moved.uploaded)
        .await
    {
        // The announce already succeeded; a lost delta is an undercount, not
        // a reason to fail the client.
        tracing::warn!(error = %err, "could not record an announce's transfer");
    }

    tracing::debug!(
        info_hash = %hex::encode(request.info_hash),
        peer = %addr,
        event = ?request.event,
        peers = response.peers.len(),
        "announce"
    );

    Ok(response.to_bencode(request.compact))
}

/// `GET /scrape` — swarm counts, for clients and for Prowlarr's seeder column.
#[utoipa::path(
    get,
    path = "/scrape",
    tag = "tracker",
    operation_id = "scrape",
    params(ScrapeParams),
    responses((status = 200, content_type = "text/plain", body = String, description = ALWAYS_200)),
)]
pub async fn scrape(State(state): State<Arc<ServeState>>, RawQuery(query): RawQuery) -> Response {
    handle_scrape(&state, None, query).await
}

/// `GET /scrape/{token}`.
#[utoipa::path(
    get,
    path = "/scrape/{token}",
    tag = "tracker",
    operation_id = "scrapeWithToken",
    params(
        ("token" = String, Path, description = "As on `/announce/{token}`."),
        ScrapeParams,
    ),
    responses((status = 200, content_type = "text/plain", body = String, description = ALWAYS_200)),
)]
pub async fn scrape_with_token(
    State(state): State<Arc<ServeState>>,
    Path(token): Path<String>,
    RawQuery(query): RawQuery,
) -> Response {
    handle_scrape(&state, Some(token), query).await
}

async fn handle_scrape(
    state: &ServeState,
    token: Option<String>,
    query: Option<String>,
) -> Response {
    // Scrape is swarm counts, not an announce — nothing here to attribute,
    // so the resolved peer id (if any) is simply discarded.
    if let Err(err) = authenticate(state, token.as_deref()).await {
        return bencode(failure_bencode(&err.to_string()));
    }

    // Bound to a local first: `parse_query`'s result borrows from this
    // buffer, and a temporary dropped at the end of the `let` statement it
    // was created in would leave that borrow dangling.
    let query = query.unwrap_or_default();
    let params = announce::parse_query(query.as_bytes());

    // A scrape with no info_hash means "tell me about everything you have", which
    // this tracker deliberately does not answer — it would enumerate the whole
    // library to anyone who found the port.
    let Some(raw) = params.get("info_hash") else {
        return bencode(failure_bencode(
            "this tracker only scrapes specific torrents",
        ));
    };
    let Ok(info_hash) = InfoHash::try_from(raw.as_ref()) else {
        return bencode(failure_bencode("info_hash must be exactly 20 bytes"));
    };

    if !is_served(state, &info_hash).await {
        // An empty `files` dict rather than a failure: a client scraping a torrent
        // we have withdrawn should learn there are no peers, not that something
        // went wrong.
        return bencode(scrape_bencode(&[]));
    }

    let (complete, incomplete) = state.swarms().scrape(&info_hash);
    bencode(scrape_bencode(&[(info_hash, complete, incomplete)]))
}

/// Whether this instance is sharing the torrent, per the store.
///
/// A database that cannot be read is treated as "not served". Announcing peers to
/// each other on the strength of an unverified hash is the one thing this check
/// exists to prevent, so failing open would defeat it.
async fn is_served(state: &ServeState, info_hash: &InfoHash) -> bool {
    let Ok(store) = state.store().await else {
        tracing::warn!("refusing announces: the database is unavailable");
        return false;
    };

    match store.is_shared(&hex::encode(info_hash)).await {
        Ok(served) => served,
        Err(err) => {
            tracing::warn!(error = %err, "could not check whether a torrent is shared");
            false
        }
    }
}

/// The result of checking an announce/scrape token: whether the request is
/// allowed at all, which peer (if any) it should be attributed to, and
/// whether it was allowed specifically via the rotated-out previous token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct TokenAuth {
    attributed_to: Option<i64>,
    /// The attributed peer's `last_seen_at` as the lookup read it, for the
    /// sighting's throttle.
    last_seen_at: Option<i64>,
    via_previous: bool,
}

/// Which peer, if any, an announce/scrape token identifies, and whether the
/// request is allowed at all.
///
/// Four outcomes, in the order checked:
///
/// 1. No token configured on this instance at all → open, always allowed.
///    The announce URLs sharerr generates then carry no token segment
///    either, so an unauthenticated request is the expected shape — today's
///    default, unchanged.
/// 2. Matches the instance's own shared legacy token (`tracker.token` in the
///    vault) → allowed but unattributed. This is what keeps everything
///    seeded before per-peer attribution existed working, and what any
///    friend not yet re-synced to a `.torrent` (or magnet) rewritten after
///    it existed keeps using.
/// 3. Matches the *previous* shared legacy token, if a rotation is in
///    progress → allowed, unattributed, `via_previous: true`. See
///    `crate::web::settings::rotate_tracker_token`: this is the whole point
///    of holding the old value a little longer instead of overwriting it in
///    place.
/// 4. Matches an active peer's own `key_hash` → allowed and attributed. A
///    revoked peer's hash matches nothing — `peer_by_key_hash` already
///    excludes them — which is the entire "cut this friend off reaches the
///    tracker too" payoff: no separate revocation step exists or is needed
///    here.
///
/// Anything else is `Err(AnnounceError::BadToken)`.
///
/// The one admission path for announce and scrape alike: store, both vault
/// tokens, [`authenticate_token`], and the previous-token usage bookkeeping.
///
/// Fails closed: an announce this instance cannot check the token for — a
/// store that will not open, or a vault that will not open — is no more
/// admissible than one for a hash it cannot check either (see `is_served`).
/// The vault half matters: `tracker_token()`'s `None` cannot tell "no token
/// configured" from "could not read the vault", and admitting on the latter
/// silently turned enforcement off after a transient error.
async fn authenticate(
    state: &ServeState,
    supplied: Option<&str>,
) -> Result<(Store, TokenAuth), AnnounceError> {
    let store = state.store().await.map_err(|_| AnnounceError::BadToken)?;
    let (current, previous) = state.tracker_tokens().await.map_err(|err| {
        tracing::warn!(error = %err, "refusing announces: the vault could not be opened");
        AnnounceError::BadToken
    })?;
    let auth =
        authenticate_token(&store, current.as_deref(), previous.as_deref(), supplied).await?;
    if auth.via_previous {
        state.legacy_token_status().record_used().await;
    }
    Ok((store, auth))
}

/// Takes `store`, `required`, and `previous` as plain parameters rather than
/// reaching into `ServeState` itself: the peer-hash branch is exactly the
/// part worth testing directly against an in-memory `Store`, with no vault or
/// master key needed to exercise it.
async fn authenticate_token(
    store: &Store,
    required: Option<&str>,
    previous: Option<&str>,
    supplied: Option<&str>,
) -> Result<TokenAuth, AnnounceError> {
    let Some(required) = required else {
        return Ok(TokenAuth::default());
    };
    let Some(supplied) = supplied else {
        return Err(AnnounceError::BadToken);
    };

    if crate::secrets::constant_time_eq(required, supplied) {
        return Ok(TokenAuth::default());
    }

    if let Some(previous) = previous
        && crate::secrets::constant_time_eq(previous, supplied)
    {
        return Ok(TokenAuth {
            via_previous: true,
            ..TokenAuth::default()
        });
    }

    match store.peer_by_key_hash(supplied).await {
        Ok(Some(peer)) => Ok(TokenAuth {
            attributed_to: Some(peer.id),
            last_seen_at: peer.last_seen_at,
            ..TokenAuth::default()
        }),
        Ok(None) => Err(AnnounceError::BadToken),
        Err(err) => {
            tracing::warn!(error = %err, "could not check a peer's announce token");
            Err(AnnounceError::BadToken)
        }
    }
}

fn bencode(body: Vec<u8>) -> Response {
    // Always 200, even for a refusal. Many clients treat a non-2xx as a transport
    // failure and retry forever without ever showing the operator the reason.
    ([(header::CONTENT_TYPE, BENCODE)], body).into_response()
}

/// The URL path one torrent is served under — the shape [`torrent_file`] parses
/// back apart. Kept beside the route so the feed's links cannot drift from it.
pub(crate) fn torrent_download_path(info_hash: &str) -> String {
    format!(
        "/torrents/{}",
        sharerr_torrent::torrent_file_name(info_hash)
    )
}

/// The optional query string on a `.torrent` download.
#[derive(Debug, Deserialize)]
pub struct TorrentFileQuery {
    /// A peer's own `key_hash`, the same value [`crate::torznab::Matched::download_url`]
    /// embeds — see [`torrent_file`].
    token: Option<String>,
}

/// `GET /torrents/{info_hash}.torrent` — the file itself.
///
/// Serves out of `data_dir/torrents`, which is where the factory wrote it. The
/// Torznab feed links here, so this is what a friend's Sonarr actually fetches.
///
/// The cached file on disk always carries the shared instance token (or none),
/// because it is written once by the sync loop and reused for every requester.
/// When the request carries a `token` that still resolves to an active peer,
/// the announce URLs are rewritten in memory — never on disk — to that peer's
/// own token before the response goes out — the same per-peer attribution a
/// feed magnet carries too, when `feed.magnet_links` is on.
#[utoipa::path(
    get,
    path = "/torrents/{name}",
    tag = "tracker",
    operation_id = "torrentFile",
    params(
        ("name" = String, Path, description =
         "`{info_hash}.torrent` — 40 lowercase hex characters and the suffix. Parsed \
          as a hash rather than used as a path component, so no traversal is possible."),
        ("token" = Option<String>, Query, description =
         "The requesting peer's own token, as the feed's download links carry. When it \
          resolves to an active peer the announce URLs are rewritten to that peer's \
          token in the response body — never on disk."),
    ),
    responses(
        (status = 200, content_type = "application/x-bittorrent",
         description = "The `.torrent` file.", body = Vec<u8>),
        (status = 404, description =
         "Not a torrent name, not currently shared, or shared but its cached file is \
          missing from disk. Deliberately one status for all three: a caller without \
          a valid token learns nothing about what this instance holds.", body = String),
    ),
)]
pub async fn torrent_file(
    State(state): State<Arc<ServeState>>,
    Path(name): Path<String>,
    Query(query): Query<TorrentFileQuery>,
) -> Response {
    // Parsed as a hash rather than used as a path component. `..` and `/` cannot
    // survive this, so the filename below is always exactly 40 hex characters.
    let Some(info_hash) = name
        .strip_suffix(".torrent")
        .and_then(announce::info_hash_from_hex)
    else {
        return (StatusCode::NOT_FOUND, "not a torrent").into_response();
    };

    if !is_served(&state, &info_hash).await {
        return (StatusCode::NOT_FOUND, "not shared").into_response();
    }

    let hex_hash = hex::encode(info_hash);
    let path = sharerr_torrent::torrent_file_path(&state.torrent_dir().await, &hex_hash);

    let bytes = match tokio::fs::read(&path).await {
        Ok(bytes) => bytes,
        Err(err) => {
            // The row says seeding but the file is gone — a wiped /data with an
            // intact database, usually. Worth an error line: the friend's Sonarr
            // sees only a failed download.
            tracing::error!(path = %path.display(), error = %err, "torrent file missing");
            return (StatusCode::NOT_FOUND, "torrent file missing").into_response();
        }
    };

    let bytes = match query.token.as_deref() {
        Some(supplied) => attributed_bytes(&state, bytes, supplied).await,
        None => bytes,
    };

    (
        [
            (header::CONTENT_TYPE, "application/x-bittorrent".to_owned()),
            (
                header::CONTENT_DISPOSITION,
                format!(
                    "attachment; filename=\"{}\"",
                    sharerr_torrent::torrent_file_name(&hex_hash)
                ),
            ),
        ],
        bytes,
    )
        .into_response()
}

/// Rewrite `bytes`' announce URLs to carry `supplied` as the token, when it
/// resolves to a peer whose access has not been revoked. Any other outcome —
/// no such peer, a revoked one, a database that will not answer, a rewrite
/// that fails to parse — falls back to serving `bytes` unchanged: this
/// parameter only ever narrows attribution, so a caller for whom it cannot be
/// honoured still gets the same file an unauthenticated download always got.
///
/// Takes `bytes` by value so every fallback arm hands the same buffer back
/// rather than copying it.
async fn attributed_bytes(state: &ServeState, bytes: Vec<u8>, supplied: &str) -> Vec<u8> {
    let store = match state.store().await {
        Ok(store) => store,
        Err(_) => return bytes,
    };

    let peer = match store.peer_by_key_hash(supplied).await {
        Ok(Some(peer)) => peer,
        Ok(None) => return bytes,
        Err(err) => {
            tracing::warn!(error = %err, "could not check a peer's download token");
            return bytes;
        }
    };

    let announce = match sharerr_torrent::announce_set_for(&state.endpoint(), Some(&peer.key_hash))
    {
        Ok(announce) => announce,
        Err(err) => {
            tracing::warn!(error = %err, "could not build a per-peer announce set");
            return bytes;
        }
    };

    match sharerr_torrent::rewrite_announce(&bytes, &announce) {
        Ok(rewritten) => rewritten,
        Err(err) => {
            tracing::warn!(error = %err, "could not attribute a .torrent download");
            bytes
        }
    }
}

#[cfg(test)]
mod tests;
