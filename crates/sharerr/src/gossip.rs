//! Endpoint gossip: friends telling each other where they are.
//!
//! If A, B and C share with each other and A's address changes, B noticing first
//! should be enough for C to learn it — nobody should have to be reachable at
//! their *old* address in order to advertise the new one. Records ride the
//! existing peer-authenticated `/api` surface rather than a second protocol.
//!
//! # Trust model
//!
//! Every record is **signed by the peer it describes** (Ed25519), so a friend
//! can relay it but never rewrite it, and it carries a `signed_at` so an older
//! sighting cannot overwrite a newer one. A peer's public key is bound
//! trust-on-first-use from the first *self*-record they present over the API key
//! we issued them; from then on it is their identity, and a different key over
//! the same credential is refused rather than replacing it.
//!
//! # Who learns what
//!
//! A pull names the public keys the caller already knows
//! (`GET /api/gossip/endpoints?peers=pk1,pk2`), and the answer is the
//! intersection with our own peers — so nobody is told about the existence, let
//! alone the address, of a peer they are not already sharing with. This is
//! stricter than scoping by `PeerScope`: knowing the key *is* the proof of the
//! existing relationship.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use ed25519_dalek::{Signer, SigningKey};
use secrecy::ExposeSecret;
use serde::{Deserialize, Serialize};
use sharerr_client::error_chain;
use sharerr_core::config::secret_keys;
use sharerr_core::endpoint::{MAX_FUTURE_SKEW_SECS, now_epoch};
// `RecordEndpoint`, `EndpointRecord`, `verify`, and `signable_bytes` are
// `sharerr_lighthouse`'s, re-exported rather than redeclared — the
// lighthouse relays the identical wire format gossip uses, per the design
// brief, and `sharerr` already depends on `sharerr-lighthouse`, so nothing
// stops the two sharing one definition. A record signed for gossip must
// verify unchanged against a lighthouse, and vice versa.
pub use sharerr_lighthouse::{EndpointRecord, RecordEndpoint, signable_bytes, verify};
use sharerr_store::{EndpointKind, ObservedVia, Store};

use crate::state::ServeState;
use crate::torznab::Caller;

/// Cap on records accepted in one POST — a friend relays a friend list, not a
/// crawl of the internet.
const MAX_RECORDS: usize = 64;

// ---------------------------------------------------------------------------
// Records
// ---------------------------------------------------------------------------

/// The wire shape of both gossip endpoints' bodies.
#[derive(Debug, Default, Serialize, Deserialize, utoipa::ToSchema)]
#[schema(as = GossipRecordBatch)]
pub struct RecordBatch {
    pub records: Vec<EndpointRecord>,
}

// ---------------------------------------------------------------------------
// Identity
// ---------------------------------------------------------------------------

/// This instance's signing identity.
pub struct Identity {
    signing: SigningKey,
}

impl std::fmt::Debug for Identity {
    /// Hand-written so the private half cannot reach a log.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Identity")
            .field("pubkey", &self.pubkey_hex())
            .finish()
    }
}

impl Identity {
    /// Load the signing key from the vault, minting one on first use.
    pub fn load_or_create(vault: &mut sharerr_store::Vault) -> Result<Self, String> {
        let (seed, minted) = crate::secrets::load_or_create_seed(
            vault,
            secret_keys::IDENTITY_SIGNING_KEY,
            "identity key",
        )?;
        let signing = SigningKey::from_bytes(&seed);
        if minted {
            tracing::info!(pubkey = %hex::encode(signing.verifying_key().to_bytes()), "minted a gossip identity");
        }
        Ok(Self { signing })
    }

    pub fn pubkey_hex(&self) -> String {
        hex::encode(self.signing.verifying_key().to_bytes())
    }

    /// Produce this instance's signed self-record.
    pub fn sign_record(
        &self,
        endpoints: Vec<RecordEndpoint>,
        signed_at: i64,
    ) -> Result<EndpointRecord, String> {
        let pubkey = self.pubkey_hex();
        let bytes = signable_bytes(&pubkey, &endpoints, signed_at)
            .map_err(|err| format!("serialising the record: {err}"))?;
        let signature = hex::encode(self.signing.sign(&bytes).to_bytes());
        Ok(EndpointRecord {
            pubkey,
            endpoints,
            signed_at,
            signature,
        })
    }
}

/// This instance's current self-record: identity from the vault, endpoints from
/// the live advertised bases. `None` when the vault (and so the identity) is
/// unavailable — gossip still relays without it, it just cannot speak for
/// itself.
pub(crate) async fn self_record(state: &ServeState) -> Option<EndpointRecord> {
    let Some(identity) = state.gossip_identity().await else {
        tracing::debug!("no gossip identity available");
        return None;
    };

    let now = now_epoch();
    let endpoint = |kind: EndpointKind, base: &url::Url| RecordEndpoint {
        kind: kind.as_str().to_owned(),
        addr: sharerr_core::endpoint::base_string(base),
        observed_at: now,
    };
    let mut endpoints = Vec::new();
    if let Some(base) = state.endpoint().current() {
        // Tracker and Api share one listener today, so they always carry the
        // same address; recorded separately so a friend who only understands
        // one of the two kinds still gets it.
        endpoints.push(endpoint(EndpointKind::Tracker, &base));
        endpoints.push(endpoint(EndpointKind::Api, &base));
    }
    // Unlike Tracker/Api, Client is genuinely independent. Present only once
    // `[gluetun_client]` (or some other future source) has actually observed
    // the torrent client's own address; absent is honest where nothing knows
    // it, rather than repeating the tracker's address as a guess.
    if let Some(base) = state.client_endpoint().current() {
        endpoints.push(endpoint(EndpointKind::Client, &base));
    }

    match identity.sign_record(endpoints, now) {
        Ok(record) => Some(record),
        Err(reason) => {
            tracing::warn!(reason, "could not sign a self-record");
            None
        }
    }
}

// ---------------------------------------------------------------------------
// Ingest
// ---------------------------------------------------------------------------

/// What one batch of records amounted to, for logging and the POST response.
#[derive(Debug, Default, PartialEq, Eq, Serialize, utoipa::ToSchema)]
#[schema(as = GossipIngestSummary)]
pub struct IngestSummary {
    pub accepted: usize,
    /// Signature or shape failures — records nobody should have sent.
    pub invalid: usize,
    /// Valid records about peers we do not share with; ignored by design.
    pub unknown: usize,
    /// Valid records no newer than what is already stored.
    pub stale: usize,
}

/// Take a batch of records presented by an authenticated peer.
///
/// The presenter matters twice: their own self-record is what TOFU-binds their
/// pubkey, and endpoints from a self-record are first-hand (`direct`) where
/// relayed ones are `gossip`.
pub async fn ingest(
    store: &Store,
    presenter_id: i64,
    records: Vec<EndpointRecord>,
) -> IngestSummary {
    let mut summary = IngestSummary::default();

    let peers = match store.list_peers().await {
        Ok(peers) => peers,
        Err(err) => {
            tracing::warn!(error = %err, "could not list peers for gossip ingest");
            return summary;
        }
    };

    let now = now_epoch();
    // Identity is the pubkey, nothing else — indexed once rather than scanned
    // per record.
    let by_pubkey: std::collections::HashMap<&str, &sharerr_store::Peer> = peers
        .iter()
        .filter_map(|p| p.pubkey.as_deref().map(|pubkey| (pubkey, p)))
        .collect();

    // One read for every stored `signed_at`, kept current as records are accepted so
    // a duplicate subject later in the batch still reads as stale. Only the timestamp
    // is read out: the endpoints and the signature would be deserialised and dropped.
    #[derive(Deserialize)]
    struct SignedAt {
        signed_at: i64,
    }
    let peer_ids: Vec<i64> = peers.iter().map(|p| p.id).collect();
    let mut stored_signed_at: std::collections::HashMap<i64, i64> = store
        .peer_gossip_records(&peer_ids)
        .await
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(id, raw)| {
            let stored = serde_json::from_str::<SignedAt>(&raw).ok()?;
            Some((id, stored.signed_at))
        })
        .collect();

    for record in records.into_iter().take(MAX_RECORDS) {
        if let Err(reason) = verify(&record) {
            tracing::debug!(reason, "rejected a gossip record");
            summary.invalid += 1;
            continue;
        }
        // A `signed_at` further in the future than clock skew explains is
        // treated the same as a bad signature: shape freshness is decided
        // purely by comparing `signed_at` values below, so an unclamped
        // future one would lock the subject's slot — every genuine update
        // reads as `stale` — until this host's clock catches up to it, which
        // for a wildly wrong sender clock is never.
        if record.signed_at > now.saturating_add(MAX_FUTURE_SKEW_SECS) {
            tracing::debug!("rejected a gossip record signed too far in the future");
            summary.invalid += 1;
            continue;
        }

        // Who is this record about?
        let subject_id = match by_pubkey.get(record.pubkey.as_str()) {
            Some(subject) if !subject.is_revoked() => subject.id,
            Some(_) => {
                summary.unknown += 1;
                continue;
            }
            None => {
                // Unbound pubkey. The one legitimate case is the presenter's own
                // first self-record: their API key authenticated the request, so
                // the key they sign with becomes theirs — trust on first use.
                let presenter = peers.iter().find(|p| p.id == presenter_id);
                let presenter_unbound = presenter.is_some_and(|p| p.pubkey.is_none());
                if presenter_unbound
                    && store
                        .bind_peer_pubkey(presenter_id, &record.pubkey)
                        .await
                        .unwrap_or(false)
                {
                    tracing::info!(
                        peer = presenter_id,
                        pubkey = %record.pubkey,
                        "bound a peer to their gossip identity"
                    );
                    presenter_id
                } else {
                    // A record about somebody we do not know — or a presenter
                    // trying to present a second identity. Ignored either way:
                    // gossip must not teach us about strangers.
                    summary.unknown += 1;
                    continue;
                }
            }
        };

        // Freshness: never let an older record rewind a newer one.
        if stored_signed_at
            .get(&subject_id)
            .is_some_and(|&stored| stored >= record.signed_at)
        {
            summary.stale += 1;
            continue;
        }

        let via = if subject_id == presenter_id {
            ObservedVia::Direct
        } else {
            ObservedVia::Gossip
        };
        record_endpoints(store, subject_id, &record.endpoints, via).await;

        match serde_json::to_string(&record) {
            Ok(raw) => {
                if let Err(err) = store.set_peer_gossip_record(subject_id, &raw).await {
                    tracing::warn!(error = %err, "could not store a gossip record");
                } else {
                    stored_signed_at.insert(subject_id, record.signed_at);
                }
            }
            Err(err) => tracing::warn!(error = %err, "could not serialise a gossip record"),
        }
        summary.accepted += 1;
    }

    summary
}

// ---------------------------------------------------------------------------
// HTTP
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
pub struct PullQuery {
    /// Comma-separated hex pubkeys the caller already knows.
    #[serde(default)]
    peers: String,
}

/// Record each endpoint a signed record names for one friend. A kind this build does
/// not know is skipped, and a failed write only warns: the record stays good for the
/// other endpoints.
pub(crate) async fn record_endpoints(
    store: &Store,
    peer_id: i64,
    endpoints: &[RecordEndpoint],
    via: ObservedVia,
) {
    for endpoint in endpoints {
        let Some(kind) = EndpointKind::parse(&endpoint.kind) else {
            continue;
        };
        let recorded = store
            .record_peer_endpoint(
                peer_id,
                kind,
                &endpoint.addr,
                Some(endpoint.observed_at),
                via,
            )
            .await;
        if let Err(err) = recorded {
            tracing::warn!(error = %err, via = via.as_str(), "could not record an endpoint");
        }
    }
}

/// `GET /api/gossip/endpoints?peers=pk1,pk2` — the pull side.
#[utoipa::path(
    get,
    path = "/api/gossip/endpoints",
    tag = "gossip",
    operation_id = "gossipPull",
    security(("peerApiKey" = [])),
    params(
        ("peers" = Option<String>, Query, description =
         "Comma-separated hex pubkeys the caller already knows, so the answer can \
          skip them."),
    ),
    responses(
        (status = 200, description =
         "Signed endpoint records: this instance's own first, then any it holds for \
          peers it shares with. Each is signed by the peer it describes, so nothing \
          here has to be trusted on the relayer's word.", body = RecordBatch),
        (status = 401, content_type = "application/xml", description =
         "No `apikey`, or one that matches no active peer. Answered as Torznab's own \
          XML error, the same as the feed — this rides the feed's authentication.",
         body = String),
        (status = 503, description = "The database is not open yet.", body = String),
    ),
)]
pub async fn pull(
    State(state): State<Arc<ServeState>>,
    // Unused beyond authenticating the caller — the extractor is what rejects an
    // unauthenticated request; the pull side has nothing further to check per-peer.
    _caller: Caller,
    Query(query): Query<PullQuery>,
) -> Response {
    let Ok(store) = state.store().await else {
        return (StatusCode::SERVICE_UNAVAILABLE, "not ready").into_response();
    };

    let mut batch = RecordBatch::default();
    if let Some(own) = self_record(&state).await {
        batch.records.push(own);
    }

    let wanted: std::collections::HashSet<&str> = query
        .peers
        .split(',')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    if !wanted.is_empty()
        && let Ok(peers) = store.active_peers().await
    {
        // The intersection rule: only relay records for peers the caller
        // proved they already know by naming the pubkey.
        let matched_ids: Vec<i64> = peers
            .iter()
            .filter_map(|peer| {
                let pubkey = peer.pubkey.as_deref()?;
                wanted.contains(pubkey).then_some(peer.id)
            })
            .collect();

        // One round trip for every matched peer's record, rather than one
        // query per peer inside this loop.
        if let Ok(records) = store.peer_gossip_records(&matched_ids).await {
            for id in &matched_ids {
                if let Some(raw) = records.get(id)
                    && let Ok(record) = serde_json::from_str::<EndpointRecord>(raw)
                {
                    batch.records.push(record);
                }
            }
        }
    }

    axum::Json(batch).into_response()
}

/// `POST /api/gossip/endpoints` — the push side, for a friend whose address
/// changed and who can therefore no longer be pulled from.
#[utoipa::path(
    post,
    path = "/api/gossip/endpoints",
    tag = "gossip",
    operation_id = "gossipPush",
    security(("peerApiKey" = [])),
    request_body = RecordBatch,
    responses(
        (status = 200, description =
         "What the batch amounted to. Records about peers this instance does not \
          share with are counted `unknown` and dropped by design, not rejected — a \
          friend relaying their whole view is normal.", body = IngestSummary),
        (status = 401, content_type = "application/xml",
         description = crate::torznab::NO_ACTIVE_PEER, body = String),
        (status = 503, description = "The database is not open yet.", body = String),
    ),
)]
pub async fn push(
    State(state): State<Arc<ServeState>>,
    caller: Caller,
    axum::Json(batch): axum::Json<RecordBatch>,
) -> Response {
    let presenter = caller.peer_id();
    let Ok(store) = state.store().await else {
        return (StatusCode::SERVICE_UNAVAILABLE, "not ready").into_response();
    };

    let summary = ingest(&store, presenter, batch.records).await;
    tracing::debug!(?summary, presenter, "gossip push");
    axum::Json(summary).into_response()
}

// ---------------------------------------------------------------------------
// Outbound exchange
// ---------------------------------------------------------------------------

/// Periodically exchange records with every friend whose sharerr we know how to
/// reach. Never returns.
pub async fn exchange_loop(state: Arc<ServeState>) {
    // Built once and reused for the life of the poller — the same pattern
    // gluetun::poll_loop uses, and for the same reason: `reqwest::Client` is
    // an Arc internally, so building a fresh one every exchange discards a
    // live connection pool for nothing. A build failure is kept rather than
    // retried every interval; nothing here can fix a broken TLS backend by
    // trying again in fifteen minutes.
    let http = sharerr_client::http_client_with_timeout(Duration::from_secs(15))
        .map_err(|e| e.to_string());

    loop {
        let outcome = match &http {
            Ok(http) => run_exchange(&state, http).await,
            Err(reason) => Err(reason.clone()),
        };
        if let Err(reason) = outcome {
            tracing::debug!(reason, "gossip exchange skipped");
        }
        // Read fresh each pass, the same as `sync`'s own loop
        // (`commands::serve::background`) — cheap, and it means a changed
        // `gossip.exchange_secs` takes effect on the next tick rather than
        // needing a restart.
        let interval = state.with_config(|c| c.gossip.exchange_secs).await;
        tokio::time::sleep(Duration::from_secs(interval)).await;
    }
}

async fn run_exchange(state: &Arc<ServeState>, http: &reqwest::Client) -> Result<(), String> {
    let store = state.store().await?;
    let peers = store.list_peers().await.map_err(|e| e.to_string())?;

    let any_outbound = peers
        .iter()
        .any(|p| !p.is_revoked() && p.gossip_url.is_some());
    if !any_outbound {
        return Ok(());
    }

    // What we will ask about: every identity we already know. Naming them is
    // what keeps the exchange inside existing relationships.
    let known: Vec<&str> = peers.iter().filter_map(|p| p.pubkey.as_deref()).collect();
    let own = self_record(state).await;

    // Opened fresh every exchange, unlike `http` above: a peer's outbound key
    // can rotate between ticks (a re-friending, a revoke-and-reissue), and a
    // stale in-memory copy would gossip under a key the peer no longer
    // recognises. `http` carries no such per-tick state, which is the whole
    // difference.
    let vault = state.open_vault().await?;

    // Concurrently: the friends are independent hosts behind independent keys,
    // and each exchange can sit on the 15s timeout above. In series, one friend
    // behind a dead tunnel delayed every friend after them — with five friends
    // and two unreachable, a single pass burned 30s of wall time doing nothing.
    let (store, own, known) = (&store, own.as_ref(), &known);
    let exchanges = peers.iter().filter(|p| !p.is_revoked()).filter_map(|peer| {
        let url = peer.gossip_url.as_deref()?;
        let Ok(Some(key)) = vault.get(&secret_keys::peer_gossip_key(peer.id)) else {
            tracing::debug!(peer = %peer.label, "no outbound key stored — skipping gossip");
            return None;
        };

        Some(async move {
            if let Err(reason) =
                exchange_with(http, store, peer.id, url, key.expose_secret(), own, known).await
            {
                tracing::debug!(peer = %peer.label, reason, "gossip exchange failed");
            }
        })
    });
    futures::future::join_all(exchanges).await;

    Ok(())
}

/// One push-then-pull against one friend's sharerr.
async fn exchange_with(
    http: &reqwest::Client,
    store: &Store,
    peer_id: i64,
    base: &str,
    key: &str,
    own: Option<&EndpointRecord>,
    known: &[&str],
) -> Result<(), String> {
    let base = base.trim_end_matches('/');
    let endpoint = format!("{base}/api/gossip/endpoints");

    // The key and the peer list ride as real query parameters rather than being
    // formatted into the URL: reqwest escapes them, and a key containing a `&`
    // would otherwise silently truncate the request.
    //
    // `error_chain` rather than `{e}` on the sends — reqwest's own Display stops
    // at "error sending request for url (…)" and drops the cause, which is the
    // "Connection refused" an operator actually needs.
    if let Some(own) = own {
        let batch = RecordBatch {
            records: vec![own.clone()],
        };
        http.post(&endpoint)
            .query(&[("apikey", key)])
            .json(&batch)
            .send()
            .await
            .map_err(|e| format!("push: {}", error_chain(&e)))?;
    }

    let response = http
        .get(&endpoint)
        .query(&[("apikey", key), ("peers", &known.join(","))])
        .send()
        .await
        .map_err(|e| format!("pull: {}", error_chain(&e)))?;
    if !response.status().is_success() {
        return Err(format!("pull answered {}", response.status()));
    }
    let batch: RecordBatch = response
        .json()
        .await
        .map_err(|e| format!("pull body: {e}"))?;

    let summary = ingest(store, peer_id, batch.records).await;
    if summary.accepted > 0 {
        tracing::info!(
            peer = peer_id,
            accepted = summary.accepted,
            "gossip ingested"
        );
    }

    // The friend answered, so their catalog is worth asking for on the same
    // pass. Its own failure is logged and leaves the last one in place.
    match crate::catalog::pull(http, store, peer_id, base, key).await {
        Ok(entries) => tracing::debug!(peer = peer_id, entries, "catalog pulled"),
        Err(reason) => tracing::debug!(peer = peer_id, reason, "catalog pull failed"),
    }
    Ok(())
}

#[cfg(test)]
mod tests;
