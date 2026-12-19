// `result_large_err` for the same reason `state.rs`'s tests allow it: the
// Jail closures below return `Result<_, figment::Error>`, and that error is
// figment's to size, not ours.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::result_large_err)]

use super::*;

use secrecy::SecretString;
use sharerr_store::{ObservedVia, PeerScope};

#[tokio::test]
async fn legacy_token_status_reflects_record_used_and_reset() {
    let status = LegacyTokenStatus::default();
    assert!(status.snapshot().await.is_none());

    status.record_used().await;
    assert!(status.snapshot().await.is_some());

    status.reset().await;
    assert!(
        status.snapshot().await.is_none(),
        "a rotation or a finalize must clear the previous reading"
    );
}

#[tokio::test]
async fn an_unconfigured_token_accepts_any_announce_and_attributes_nothing() {
    let store = Store::open_in_memory().await.unwrap();
    assert_eq!(
        authenticate_token(&store, None, None, None).await,
        Ok(TokenAuth::default())
    );
    assert_eq!(
        authenticate_token(&store, None, None, Some("anything")).await,
        Ok(TokenAuth::default()),
        "a stray path segment is not a reason to refuse"
    );
}

#[tokio::test]
async fn the_shared_legacy_token_still_works_and_stays_unattributed() {
    let store = Store::open_in_memory().await.unwrap();
    assert_eq!(
        authenticate_token(&store, Some("s3cret"), None, Some("s3cret")).await,
        Ok(TokenAuth::default())
    );

    for wrong in [
        None,
        Some(""),
        Some("s3cre"),
        Some("s3crets"),
        Some("S3CRET"),
    ] {
        assert_eq!(
            authenticate_token(&store, Some("s3cret"), None, wrong).await,
            Err(AnnounceError::BadToken),
            "{wrong:?} should not be accepted"
        );
    }
}

/// The whole reason a rotation holds two tokens at once: whatever still
/// carries the old one keeps working, unattributed, and is flagged as
/// having used the previous token specifically so the operator can see
/// it before finalizing.
#[tokio::test]
async fn a_rotation_in_progress_still_accepts_the_previous_token() {
    let store = Store::open_in_memory().await.unwrap();
    assert_eq!(
        authenticate_token(
            &store,
            Some("new-token"),
            Some("old-token"),
            Some("old-token")
        )
        .await,
        Ok(TokenAuth {
            via_previous: true,
            ..TokenAuth::default()
        })
    );
    assert_eq!(
        authenticate_token(
            &store,
            Some("new-token"),
            Some("old-token"),
            Some("new-token")
        )
        .await,
        Ok(TokenAuth::default()),
        "the current token must not be reported as the previous one"
    );
    assert_eq!(
        authenticate_token(
            &store,
            Some("new-token"),
            Some("old-token"),
            Some("neither-of-these")
        )
        .await,
        Err(AnnounceError::BadToken)
    );
}

/// The whole point: an announce carrying a friend's own `key_hash`
/// resolves to them, and revoking them (already possible today, for the
/// feed) now silently reaches the tracker too, with no new revocation
/// step of its own.
#[tokio::test]
async fn a_peers_own_key_hash_authenticates_and_attributes_them_until_revoked() {
    let store = Store::open_in_memory().await.unwrap();
    let sam = store
        .create_peer("Sam", &SecretString::from("sam-key"), PeerScope::All)
        .await
        .unwrap();

    assert_eq!(
        authenticate_token(&store, Some("s3cret"), None, Some(&sam.key_hash)).await,
        Ok(TokenAuth {
            attributed_to: Some(sam.id),
            last_seen_at: sam.last_seen_at,
            via_previous: false,
        })
    );

    store.revoke_peer(sam.id).await.unwrap();
    assert_eq!(
        authenticate_token(&store, Some("s3cret"), None, Some(&sam.key_hash)).await,
        Err(AnnounceError::BadToken),
        "a revoked friend's own token must stop working"
    );
}

/// The attribution carries the friend's `last_seen_at` as stored, which
/// is what `touch_peer` throttles on and tells a first contact by.
#[tokio::test]
async fn attribution_carries_the_peers_last_seen_time() {
    let store = Store::open_in_memory().await.unwrap();
    let sam = store
        .create_peer("Sam", &SecretString::from("sam-key"), PeerScope::All)
        .await
        .unwrap();
    store.touch_peer(sam.id, None).await.unwrap();
    let seen = store
        .peer_by_key_hash(&sam.key_hash)
        .await
        .unwrap()
        .unwrap()
        .last_seen_at;
    assert!(seen.is_some());

    let auth = authenticate_token(&store, Some("s3cret"), None, Some(&sam.key_hash))
        .await
        .unwrap();
    assert_eq!(auth.last_seen_at, seen);
}

/// The other half of attribution: once `authenticate_token` names a
/// peer, a real client address must land in peer endpoint memory as a
/// first-hand [`ObservedVia::Direct`] sighting of their
/// [`EndpointKind::Client`] — the actual gap this whole feature closes.
#[tokio::test]
async fn a_successful_attribution_records_the_clients_address() {
    let store = Store::open_in_memory().await.unwrap();
    let sam = store
        .create_peer("Sam", &SecretString::from("sam-key"), PeerScope::All)
        .await
        .unwrap();
    // Only the notification path reads `state`, and with no master key
    // there is no webhook to reach — see `notify::peer_first_contact`.
    let (_dir, serve) = crate::state::fixtures::unconfigured();

    crate::torznab::record_sighting(
        &serve,
        &store,
        sam.id,
        sam.last_seen_at,
        EndpointKind::Client,
        Some("203.0.113.9:51413"),
    )
    .await;

    let endpoints = store
        .peer_endpoints_for(&[sam.id])
        .await
        .unwrap()
        .remove(&sam.id)
        .unwrap_or_default();
    assert_eq!(endpoints.len(), 1);
    assert_eq!(endpoints[0].kind, EndpointKind::Client);
    assert_eq!(endpoints[0].via, ObservedVia::Direct);
    assert_eq!(endpoints[0].addr, "203.0.113.9:51413");
}

// ------------------------------------------------- router-level coverage

use crate::state::fixtures::unconfigured;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;

/// Drive `body` against a state whose vault genuinely opens.
///
/// [`authenticate`] fails closed on a vault it cannot read, so the
/// `unconfigured()` fixture — which has no master key — refuses *every*
/// announce and scrape with `invalid announce token` before the handler
/// under test is reached. Any test asserting what happens after admission
/// needs a real `SHARERR_MASTER_KEY`, and the vault it opens is empty, so
/// no token is configured and admission is the "none required" path.
///
/// `Jail` scopes the variable to this closure and serializes against every
/// other Jail-based test in the binary; a bare `std::env::set_var` would do
/// neither and race the parallel runner. `Jail` is not async, hence the
/// plain `#[test]` callers and the runtime built here.
fn with_open_vault<F, Fut>(body: F)
where
    F: FnOnce(Arc<crate::state::ServeState>) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    crate::state::fixtures::with_open_vault(sharerr_core::Config::default(), |_| {}, body);
}

async fn get(state: &Arc<crate::state::ServeState>, uri: &str) -> (StatusCode, String) {
    let state = Arc::clone(state);
    let mut request = Request::builder().uri(uri).body(Body::empty()).unwrap();
    // The announce handler records the address a peer actually reached us from,
    // which `serve` supplies via `into_make_service_with_connect_info`. Driving
    // the router directly skips that, and the extractor then fails with a 500
    // that looks like a handler bug — so the test provides it the way the real
    // server does.
    request
        .extensions_mut()
        .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
            [203, 0, 113, 7],
            51413,
        ))));

    let response = routes(state).oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

/// The admission rule, asserted over the assembled router rather than the
/// helper. This is what stops sharerr becoming an open tracker that strangers
/// can register swarms on, and it is a property of what `routes()` wires up.
#[tokio::test]
async fn the_tracker_refuses_an_info_hash_it_is_not_sharing() {
    let (_dir, state) = unconfigured();

    // 20 bytes, percent-encoded the way a real client sends them.
    let hash = "%00".repeat(20);
    let (status, body) = get(
        &state,
        &format!("/announce?info_hash={hash}&peer_id={hash}&port=6881"),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "trackers report refusals in-band");
    assert!(
        body.contains("failure reason"),
        "an unknown hash must be refused, not introduced to peers: {body}"
    );
}

/// End to end, through the real router, for a torrent this instance
/// actually shares: the announce is admitted and answered rather than
/// refused. No prior test in this module exercises the success path —
/// every existing one is a rejection.
///
/// Needs [`with_open_vault`], not `unconfigured()`: admission fails closed
/// on a vault it cannot read, so without a master key this never gets past
/// [`authenticate`] to the behaviour it means to check. The vault it opens
/// is empty, so no token is configured and this is the "none required"
/// path — the peer-hash branch is proven by `authenticate_token`'s own unit
/// tests and by `a_successful_attribution_records_the_clients_address`.
#[test]
fn an_announce_for_a_shared_torrent_is_admitted_and_answered() {
    with_open_vault(|state| async move {
        use sharerr_core::model::MediaSource;

        let store = state.store().await.unwrap();

        let hash_hex = "00".repeat(20);
        store.upsert(&shared_item()).await.unwrap();
        store
            .set_seeding(MediaSource::Sonarr, 1, &hash_hex, None, true, Some(true))
            .await
            .unwrap();

        let hash_query = "%00".repeat(20);
        let (status, body) = get(
            &state,
            &format!("/announce?info_hash={hash_query}&peer_id={hash_query}&port=6881"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(!body.contains("failure reason"), "body was: {body}");
    });
}

/// A hybrid torrent announces under its truncated v2 hash as well; the
/// store's second identity admits that announce like the first.
#[test]
fn an_announce_under_a_hybrid_torrents_v2_identity_is_admitted() {
    with_open_vault(|state| async move {
        use sharerr_core::model::MediaSource;

        let store = state.store().await.unwrap();
        store.upsert(&shared_item()).await.unwrap();
        store
            .set_seeding(
                MediaSource::Sonarr,
                1,
                &"00".repeat(20),
                None,
                true,
                Some(true),
            )
            .await
            .unwrap();
        store
            .set_info_hash_v2(MediaSource::Sonarr, 1, &"11".repeat(20))
            .await
            .unwrap();

        let v2_query = "%11".repeat(20);
        let peer = "%00".repeat(20);
        let (status, body) = get(
            &state,
            &format!("/announce?info_hash={v2_query}&peer_id={peer}&port=6881"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(!body.contains("failure reason"), "body was: {body}");
    });
}

/// Every route the tracker claims to serve must actually be wired up. A handler
/// that exists but was never routed is exactly the class of bug router-level
/// tests exist to catch.
#[tokio::test]
async fn every_tracker_route_is_reachable() {
    let (_dir, state) = unconfigured();
    let hash = "%00".repeat(20);

    for uri in [
        format!("/announce?info_hash={hash}&peer_id={hash}&port=6881"),
        format!("/announce/sometoken?info_hash={hash}&peer_id={hash}&port=6881"),
        "/scrape".to_owned(),
        "/scrape/sometoken".to_owned(),
    ] {
        let (status, _) = get(&state, &uri).await;
        assert_ne!(status, StatusCode::NOT_FOUND, "{uri} is not routed");
    }
}

/// The other half of [`with_open_vault`]'s reason for existing: a vault that
/// cannot be opened refuses announces rather than admitting them.
///
/// [`authenticate`] deliberately fails closed here, because
/// `tracker_token()`'s `None` cannot distinguish "no token configured" from
/// "could not read the vault", and admitting on the latter would silently
/// switch enforcement off after a transient error — a master-key file briefly
/// unreadable during a mount or a rotation.
///
/// The master key is set to the empty string rather than left alone: empty
/// counts as unset (see `sharerr_store::vault::master_key_from`), so this
/// pins "no master key" deterministically instead of inheriting whatever a
/// concurrently-running Jail test happens to have set. Without this pin, a
/// test asserting post-admission behaviour would pass only while some
/// other, concurrently-running Jail test happened to hold a master key in
/// the environment.
#[test]
fn an_announce_is_refused_when_the_vault_cannot_be_opened() {
    figment::Jail::expect_with(|jail| {
        jail.set_env("SHARERR_MASTER_KEY", "");
        let config = sharerr_core::Config {
            data_dir: jail.directory().to_path_buf(),
            ..Default::default()
        };
        let path = jail.directory().join("sharerr.toml");
        let state = Arc::new(crate::state::ServeState::new(config, path, None));

        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let hash = "%00".repeat(20);
            let (status, body) = get(
                &state,
                &format!("/announce?info_hash={hash}&peer_id={hash}&port=6881"),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "trackers report refusals in-band");
            assert!(
                body.contains("invalid announce token"),
                "an unreadable vault must refuse, not admit: {body}"
            );
        });
        Ok(())
    });
}

/// A `.torrent` sharerr did not make must not be served, whoever asks — the
/// same admission rule as the announce endpoint, one layer along.
#[tokio::test]
async fn an_unknown_torrent_file_is_not_served() {
    let (_dir, state) = unconfigured();

    let (status, _) = get(&state, "/torrents/deadbeef.torrent").await;
    assert_ne!(
        status,
        StatusCode::OK,
        "serving an arbitrary name would be a file-read primitive"
    );
}

/// A path that tries to climb out of the torrent directory must not be honoured.
#[tokio::test]
async fn a_traversing_torrent_name_is_refused() {
    let (_dir, state) = unconfigured();

    for name in ["..%2f..%2fetc%2fpasswd", "....//etc/passwd"] {
        let (status, _) = get(&state, &format!("/torrents/{name}")).await;
        assert_ne!(status, StatusCode::OK, "{name} was served");
    }
}

// ------------------------------------------------- per-peer download attribution

/// Like `unconfigured`, but with an advertised host set — needed for
/// anything that builds an [`sharerr_torrent::AnnounceSet`], which fails
/// closed with no endpoint configured at all.
fn with_advertised_host() -> (tempfile::TempDir, Arc<crate::state::ServeState>) {
    let dir = tempfile::tempdir().unwrap();
    let mut config = sharerr_core::config::Config {
        data_dir: dir.path().to_path_buf(),
        ..Default::default()
    };
    config.tracker.advertised_host = Some("seed.example".to_owned());
    let path = dir.path().join("sharerr.toml");
    (
        dir,
        Arc::new(crate::state::ServeState::new(config, path, None)),
    )
}

fn built_torrent(dir: &std::path::Path, announce_url: &str) -> sharerr_torrent::BuiltTorrent {
    let media = dir.join("movie.mkv");
    sharerr_testkit::media::write_media_file(&media, 4096, 1).unwrap();
    let announce = sharerr_torrent::AnnounceSet::single(url::Url::parse(announce_url).unwrap());
    sharerr_torrent::TorrentFactory
        .create(&sharerr_torrent::TorrentRequest {
            path: &media,
            announce: &announce,
            media: None,
            private: true,
            hybrid: false,
        })
        .unwrap()
}

/// The whole point of Stage 2: a `.torrent` download carrying a peer's own
/// token gets an announce rewritten to that token, in memory — never the
/// shared instance token the cached file on disk actually holds.
#[tokio::test]
async fn a_downloaded_torrent_is_attributed_to_the_peer_whose_token_it_carries() {
    let (dir, state) = with_advertised_host();
    let store = state.store().await.unwrap();
    let sam = store
        .create_peer("Sam", &SecretString::from("sam-key"), PeerScope::All)
        .await
        .unwrap();

    let built = built_torrent(
        dir.path(),
        "http://seed.example:8477/announce/shared-secret",
    );
    let tracker_state = Arc::clone(&state);

    let rewritten = attributed_bytes(&tracker_state, built.data.clone(), &sam.key_hash).await;

    let announce = sharerr_torrent::Torrent::read_from_bytes(&rewritten)
        .unwrap()
        .announce
        .unwrap();
    assert!(
        announce.contains(&sam.key_hash),
        "expected Sam's own token in {announce}"
    );
    assert!(
        !announce.contains("shared-secret"),
        "the shared instance token must not leak into an attributed download: {announce}"
    );
}

/// A token that does not resolve to any currently active peer — unknown,
/// or belonging to someone since revoked — must not break the download; it
/// falls back to serving the file exactly as cached, same as no token at
/// all. This is what keeps a download link carrying no resolvable token
/// working unchanged.
#[tokio::test]
async fn an_unresolvable_token_falls_back_to_the_cached_file_unchanged() {
    let (dir, state) = with_advertised_host();
    let store = state.store().await.unwrap();
    let alex = store
        .create_peer("Alex", &SecretString::from("alex-key"), PeerScope::All)
        .await
        .unwrap();
    store.revoke_peer(alex.id).await.unwrap();

    let built = built_torrent(dir.path(), "http://seed.example:8477/announce");
    let tracker_state = Arc::clone(&state);

    for token in ["not-a-real-token", &alex.key_hash] {
        let result = attributed_bytes(&tracker_state, built.data.clone(), token).await;
        assert_eq!(
            result, built.data,
            "token {token:?} should not change the served bytes"
        );
    }
}

/// Bytes that do not parse as a `.torrent` at all — the cached file
/// somehow corrupted — must still fall back to being served unchanged
/// rather than the rewrite attempt propagating a failure to the caller.
#[tokio::test]
async fn attribution_falls_back_when_the_cached_bytes_do_not_parse_as_a_torrent() {
    let (_dir, state) = with_advertised_host();
    let store = state.store().await.unwrap();
    let sam = store
        .create_peer("Sam", &SecretString::from("sam-key"), PeerScope::All)
        .await
        .unwrap();
    let tracker_state = Arc::clone(&state);

    let garbage = b"not a bencoded torrent".to_vec();
    let result = attributed_bytes(&tracker_state, garbage.clone(), &sam.key_hash).await;
    assert_eq!(result, garbage);
}

// ------------------------------------------------------------- scrape

/// A scrape naming no `info_hash` at all is refused with a specific
/// reason rather than treated as "tell me about everything" — this
/// tracker never enumerates its whole library.
#[test]
fn scrape_with_no_info_hash_is_refused() {
    with_open_vault(|state| async move {
        let (status, body) = get(&state, "/scrape").await;
        assert_eq!(status, StatusCode::OK, "trackers report refusals in-band");
        assert!(
            body.contains("this tracker only scrapes specific torrents"),
            "{body}"
        );
    });
}

/// An `info_hash` of the wrong length cannot be a real info hash — refused
/// by shape before any store lookup happens.
#[test]
fn scrape_with_a_short_info_hash_is_refused() {
    with_open_vault(|state| async move {
        let (status, body) = get(&state, "/scrape?info_hash=%00").await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body.contains("info_hash must be exactly 20 bytes"),
            "{body}"
        );
    });
}

/// A well-formed hash for a torrent this instance does not share gets an
/// empty scrape answer, not a failure — a client scraping something we
/// withdrew should learn "no peers", not "something went wrong".
#[test]
fn scrape_for_an_unshared_torrent_is_not_a_failure() {
    with_open_vault(|state| async move {
        let hash = "%00".repeat(20);

        let (status, body) = get(&state, &format!("/scrape?info_hash={hash}")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(!body.contains("failure reason"), "{body}");
        assert!(!body.contains("complete"), "no counts for it: {body}");
    });
}

/// The success path: a torrent this instance actually shares gets real
/// scrape counts back rather than the empty-files fallback above.
#[test]
fn scrape_for_a_shared_torrent_reports_it() {
    with_open_vault(|state| async move {
        use sharerr_core::model::MediaSource;

        let store = state.store().await.unwrap();

        let hash_hex = "00".repeat(20);
        store.upsert(&shared_item()).await.unwrap();
        store
            .set_seeding(MediaSource::Sonarr, 1, &hash_hex, None, true, Some(true))
            .await
            .unwrap();

        let hash_query = "%00".repeat(20);
        let (status, body) = get(&state, &format!("/scrape?info_hash={hash_query}")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(!body.contains("failure reason"), "{body}");
        assert!(body.contains("8:completei0e"), "its counts: {body}");

        // The tokened route answers the same, for a client whose announce
        // URL carries the token.
        let (status, body) = get(&state, &format!("/scrape/anytoken?info_hash={hash_query}")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("8:completei0e"), "its counts: {body}");
    });
}

// -------------------------------------------------------- torrent_file

/// The success path end to end: a cached `.torrent` for a shared torrent
/// is served with the right headers and its bytes untouched when no
/// per-peer token is supplied.
#[tokio::test]
async fn torrent_file_serves_the_cached_bytes_for_a_shared_torrent() {
    use sharerr_core::model::MediaSource;

    let (dir, state) = unconfigured();
    let store = state.store().await.unwrap();

    let built = built_torrent(dir.path(), "http://seed.example:8477/announce");
    let config = state.config().await;
    let torrent_dir = config.torrent_dir();
    tokio::fs::create_dir_all(&torrent_dir).await.unwrap();
    tokio::fs::write(
        sharerr_torrent::torrent_file_path(&torrent_dir, &built.info_hash),
        &built.data,
    )
    .await
    .unwrap();

    store.upsert(&shared_item()).await.unwrap();
    store
        .set_seeding(
            MediaSource::Sonarr,
            1,
            &built.info_hash,
            None,
            true,
            Some(true),
        )
        .await
        .unwrap();

    let uri = format!("/torrents/{}.torrent", built.info_hash);
    let state_arc = Arc::clone(&state);
    let request = Request::builder().uri(&uri).body(Body::empty()).unwrap();
    let response = routes(state_arc).oneshot(request).await.unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("application/x-bittorrent")
    );
    let disposition = response
        .headers()
        .get(header::CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok())
        .unwrap()
        .to_owned();
    assert!(disposition.contains(&built.info_hash), "{disposition}");

    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    assert_eq!(bytes.as_ref(), built.data.as_slice());
}

// ------------------------------------------------------ the long tail

use crate::test_support::shared_item;

/// An announce carrying a friend's own key hash, through the real router:
/// admitted, answered, and the address it came from recorded against that
/// friend as a client-side sighting.
#[test]
fn an_attributed_announce_records_the_clients_address_through_the_router() {
    with_open_vault(|state| async move {
        use sharerr_core::model::MediaSource;
        // With no instance token configured every announce is admitted
        // unattributed; attribution only happens once one is required.
        state
            .open_vault()
            .await
            .unwrap()
            .put(
                sharerr_core::config::secret_keys::TRACKER_TOKEN,
                &SecretString::from("instance-token"),
            )
            .unwrap();
        let store = state.store().await.unwrap();
        let sam = store
            .create_peer("Sam", &SecretString::from("sam-key"), PeerScope::All)
            .await
            .unwrap();
        store.upsert(&shared_item()).await.unwrap();
        store
            .set_seeding(
                MediaSource::Sonarr,
                1,
                &"00".repeat(20),
                None,
                true,
                Some(true),
            )
            .await
            .unwrap();

        let hash = "%00".repeat(20);
        let (status, body) = get(
            &state,
            &format!(
                "/announce/{}?info_hash={hash}&peer_id={hash}&port=6881",
                sam.key_hash
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(!body.contains("failure reason"), "{body}");

        let endpoints = store
            .peer_endpoints_for(&[sam.id])
            .await
            .unwrap()
            .remove(&sam.id)
            .unwrap_or_default();
        assert_eq!(endpoints.len(), 1, "{endpoints:?}");
        assert_eq!(endpoints[0].kind, EndpointKind::Client);
        assert!(
            endpoints[0].addr.starts_with("203.0.113.7:"),
            "{endpoints:?}"
        );
    });
}

/// A rotation in progress: the previous token still admits an announce,
/// unattributed, and the fact that it was used is noted for the
/// operator deciding when to finalize.
#[test]
fn an_announce_on_the_previous_token_is_admitted_and_noted() {
    with_open_vault(|state| async move {
        use sharerr_core::config::secret_keys::{TRACKER_TOKEN, TRACKER_TOKEN_PREVIOUS};
        use sharerr_core::model::MediaSource;
        let mut vault = state.open_vault().await.unwrap();
        vault
            .put(TRACKER_TOKEN, &SecretString::from("new-token"))
            .unwrap();
        vault
            .put(TRACKER_TOKEN_PREVIOUS, &SecretString::from("old-token"))
            .unwrap();
        let store = state.store().await.unwrap();
        store.upsert(&shared_item()).await.unwrap();
        store
            .set_seeding(
                MediaSource::Sonarr,
                1,
                &"00".repeat(20),
                None,
                true,
                Some(true),
            )
            .await
            .unwrap();
        assert!(state.legacy_token_status().snapshot().await.is_none());

        let hash = "%00".repeat(20);
        let uri = format!("/announce/old-token?info_hash={hash}&peer_id={hash}&port=6881");
        // Twice: the second announce reads both tokens from the cache
        // rather than the vault, and must come to the same answer.
        for _ in 0..2 {
            let (status, body) = get(&state, &uri).await;
            assert_eq!(status, StatusCode::OK);
            assert!(!body.contains("failure reason"), "{body}");
        }
        assert!(
            state.legacy_token_status().snapshot().await.is_some(),
            "using the previous token must be recorded"
        );
    });
}

/// The accounting half of attribution: a friend's second announce
/// reports what moved since their first, and that delta lands on their
/// row and on the instance total. An announce on the shared instance
/// token moves only the total.
#[test]
fn announces_account_their_transfer_to_the_friend_and_the_instance() {
    with_open_vault(|state| async move {
        use sharerr_core::model::MediaSource;
        state
            .open_vault()
            .await
            .unwrap()
            .put(
                sharerr_core::config::secret_keys::TRACKER_TOKEN,
                &SecretString::from("instance-token"),
            )
            .unwrap();
        let store = state.store().await.unwrap();
        let sam = store
            .create_peer("Sam", &SecretString::from("sam-key"), PeerScope::All)
            .await
            .unwrap();
        store.upsert(&shared_item()).await.unwrap();
        store
            .set_seeding(
                MediaSource::Sonarr,
                1,
                &"00".repeat(20),
                None,
                true,
                Some(true),
            )
            .await
            .unwrap();

        let hash = "%00".repeat(20);
        let sam_announce = |downloaded: u64| {
            format!(
                "/announce/{}?info_hash={hash}&peer_id={hash}&port=6881&uploaded=0&downloaded={downloaded}",
                sam.key_hash
            )
        };
        // First sight is a baseline, not a delta.
        let (status, body) = get(&state, &sam_announce(1_000)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(store.peer(sam.id).await.unwrap().unwrap().downloaded, 0);
        assert_eq!(store.transfer_totals().await.unwrap().downloaded, 0);

        let (status, body) = get(&state, &sam_announce(6_000)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            store.peer(sam.id).await.unwrap().unwrap().downloaded,
            5_000,
            "the delta, not the cumulative figure"
        );
        assert_eq!(store.transfer_totals().await.unwrap().downloaded, 5_000);

        // The operator's own client, on the shared token: a different
        // peer_id, so its own baseline, then a delta that is nobody's.
        let own = "%01".repeat(20);
        let own_announce = |uploaded: u64| {
            format!(
                "/announce/instance-token?info_hash={hash}&peer_id={own}&port=6882&uploaded={uploaded}&downloaded=0&left=0"
            )
        };
        get(&state, &own_announce(0)).await;
        let (status, body) = get(&state, &own_announce(7_000)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let totals = store.transfer_totals().await.unwrap();
        assert_eq!((totals.downloaded, totals.uploaded), (5_000, 7_000));
        assert_eq!(
            store.peer(sam.id).await.unwrap().unwrap().uploaded,
            0,
            "an unattributed announce reaches no friend's row"
        );
    });
}

/// The row says seeding but the cached file is gone (a wiped data
/// directory with an intact database): a 404 that says so, not a 500.
/// And with the file present, a `?token=` download is rewritten for the
/// friend the token names — the router-level counterpart of
/// `a_downloaded_torrent_is_attributed_to_the_peer_whose_token_it_carries`.
#[tokio::test]
async fn a_torrent_download_is_a_404_without_its_file_and_attributed_with_one() {
    use sharerr_core::model::MediaSource;
    let (dir, state) = with_advertised_host();
    let store = state.store().await.unwrap();
    let sam = store
        .create_peer("Sam", &SecretString::from("sam-key"), PeerScope::All)
        .await
        .unwrap();
    let built = built_torrent(dir.path(), "http://seed.example:8477/announce");
    store.upsert(&shared_item()).await.unwrap();
    store
        .set_seeding(
            MediaSource::Sonarr,
            1,
            &built.info_hash,
            None,
            true,
            Some(true),
        )
        .await
        .unwrap();
    let uri = format!("/torrents/{}.torrent", built.info_hash);

    let (status, body) = get(&state, &uri).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(body.contains("torrent file missing"), "{body}");

    let torrent_dir = state.config().await.torrent_dir();
    tokio::fs::create_dir_all(&torrent_dir).await.unwrap();
    tokio::fs::write(
        sharerr_torrent::torrent_file_path(&torrent_dir, &built.info_hash),
        &built.data,
    )
    .await
    .unwrap();

    // `get` lossily decodes the body, so the rewrite itself is asserted
    // on `attributed_bytes` directly elsewhere; this proves the route
    // takes the token path and still serves a torrent.
    let (status, body) = get(&state, &format!("{uri}?token={}", sam.key_hash)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains(&sam.key_hash), "{body}");
}

// ------------------------------------------- the store stops answering

/// Every store-backed decision fails closed where it guards admission
/// and open where it only narrows attribution: a torrent the database
/// cannot vouch for is not served, a token it cannot check is a bad
/// token, and a download it cannot attribute is served as cached. Both
/// the database that never opened and the one that stopped answering.
#[tokio::test]
async fn store_failures_refuse_announces_and_serve_downloads_unattributed() {
    let bytes = b"cached bytes".to_vec();

    let (_dir, state) = crate::state::fixtures::store_closed().await;
    let store = state.store().await.unwrap();
    let tracker_state = Arc::clone(&state);
    assert!(!is_served(&tracker_state, &InfoHash::new([0u8; 20])).await);
    assert_eq!(
        authenticate_token(&store, Some("s3cret"), None, Some("not-the-token")).await,
        Err(AnnounceError::BadToken)
    );
    assert_eq!(
        attributed_bytes(&tracker_state, bytes.clone(), "any-token").await,
        bytes
    );

    let (_dir, state) = crate::state::fixtures::store_unopenable();
    let tracker_state = Arc::clone(&state);
    assert!(!is_served(&tracker_state, &InfoHash::new([0u8; 20])).await);
    assert_eq!(
        attributed_bytes(&tracker_state, bytes.clone(), "any-token").await,
        bytes
    );
}

/// The announce already succeeded when its transfer delta is recorded;
/// a store that will not take the delta is an undercount, not a refusal
/// sent to the client.
#[test]
fn a_transfer_that_cannot_be_recorded_does_not_fail_the_announce() {
    with_open_vault(|state| async move {
        let store = state.store().await.unwrap();
        store.upsert(&shared_item()).await.unwrap();
        let hash_hex = "00".repeat(20);
        store
            .set_seeding(
                sharerr_core::model::MediaSource::Sonarr,
                1,
                &hash_hex,
                None,
                true,
                Some(true),
            )
            .await
            .unwrap();
        // `is_shared` answers; `record_transfer` does not.
        store.fail_after(1).await.unwrap();

        let hash_query = "%00".repeat(20);
        let (status, body) = get(
            &state,
            &format!("/announce?info_hash={hash_query}&peer_id={hash_query}&port=6881"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(!body.contains("failure reason"), "body was: {body}");
    });
}
