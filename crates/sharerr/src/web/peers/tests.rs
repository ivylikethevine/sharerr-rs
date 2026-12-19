#![allow(clippy::unwrap_used, clippy::expect_used, clippy::result_large_err)]

use axum::http::header;

use super::*;

#[test]
fn a_run_duration_reads_in_the_coarsest_useful_unit() {
    assert_eq!(took(100, 100), "under a second");
    assert_eq!(took(100, 145), "45s");
    assert_eq!(took(100, 100 + 125), "2m 5s");
    assert_eq!(took(100, 100 + 7_260), "2h 1m");
    // A clock that jumped backwards reports nothing rather than "-5s".
    assert_eq!(took(200, 100), "");
}

#[test]
fn an_absolute_timestamp_is_utc_and_needs_no_timezone() {
    assert_eq!(absolute(0), "1970-01-01 00:00:00 UTC");
    assert_eq!(absolute(1_700_000_000), "2023-11-14 22:13:20 UTC");
}

#[test]
fn relative_times_read_the_way_a_person_would_say_them() {
    let now = now_epoch();

    assert_eq!(ago(now), "just now");
    assert_eq!(ago(now - 120), "2 minute(s) ago");
    assert_eq!(ago(now - 7_200), "2 hour(s) ago");
    assert_eq!(ago(now - 172_800), "2 day(s) ago");
}

/// A container whose clock jumps backwards must not render a timestamp from the
/// future as an enormous negative age.
#[test]
fn a_timestamp_in_the_future_is_not_rendered_as_nonsense() {
    let now = now_epoch();

    assert_eq!(ago(now + 10_000), "just now");
}

#[test]
fn a_peer_that_has_never_connected_says_so() {
    let peer = crate::test_support::peer("Sam", PeerScope::All);

    assert_eq!(row(&peer, "sharerr", &[], false, None).last_seen, "never");
    assert!(!row(&peer, "sharerr", &[], false, None).revoked);
    assert_eq!(
        row(&peer, "sharerr", &[], false, None).served,
        "",
        "nothing served renders as nothing, not as 0 B"
    );
    let rendered = row(&peer, "sharerr", &[], false, None);
    assert_eq!(rendered.setup_done(), 1, "only the key has been issued");
    assert_eq!(rendered.setup.len(), 4);
    assert!(rendered.setup[0].done);
    assert!(!rendered.setup[1].done);
}

/// Each step reads one fact off the row: the key used at all, the
/// tracker seeing their client first-hand (a client address relayed by
/// gossip is not an announce), and a bound gossip identity.
#[test]
fn setup_steps_track_what_the_row_can_prove() {
    let endpoint = |kind, via| sharerr_store::PeerEndpoint {
        kind,
        addr: "203.0.113.5:51413".to_owned(),
        observed_at: 0,
        via,
    };
    let mut peer = Peer {
        last_seen_at: Some(0),
        ..crate::test_support::peer("Sam", PeerScope::All)
    };

    let relayed = [endpoint(
        EndpointKind::Client,
        sharerr_store::ObservedVia::Gossip,
    )];
    let rendered = row(&peer, "sharerr", &relayed, false, None);
    assert_eq!(rendered.setup_done(), 2, "feed pulled, but no announce yet");
    assert!(!rendered.setup[2].done);

    let direct = [
        endpoint(EndpointKind::Api, sharerr_store::ObservedVia::Direct),
        endpoint(EndpointKind::Client, sharerr_store::ObservedVia::Direct),
    ];
    let rendered = row(&peer, "sharerr", &direct, false, None);
    assert_eq!(rendered.setup_done(), 3);
    assert!(rendered.setup[2].done);
    assert!(!rendered.setup[3].done, "no gossip identity bound yet");

    peer.pubkey = Some("aa11".to_owned());
    let rendered = row(&peer, "sharerr", &direct, true, None);
    assert_eq!(rendered.setup_done(), 4);
    assert!(rendered.setup.iter().all(|step| step.done));
}

#[test]
fn a_peer_that_has_pulled_something_shows_how_much() {
    let peer = Peer {
        downloaded: 3 * 1024 * 1024 * 1024 + 200 * 1024 * 1024,
        uploaded: 512,
        last_seen_at: Some(0),
        ..crate::test_support::peer("Sam", PeerScope::All)
    };

    let rendered = row(&peer, "sharerr", &[], false, None);
    assert_eq!(rendered.served, "3.2 GiB");
    assert_eq!(rendered.shared_on, "512 B");
}

#[test]
fn a_revoked_peer_is_marked_as_such() {
    let peer = Peer {
        last_seen_at: Some(0),
        revoked_at: Some(1),
        ..crate::test_support::peer("Sam", PeerScope::Tv)
    };

    assert!(row(&peer, "sharerr", &[], false, None).revoked);
}

// ------------------------------------------------------------- handlers
//
// All against a real `Store` on a temp `data_dir` — no vault needed for
// any of these except `set_gossip`'s key-storage branch, which stays
// within this project's no-live-vault-in-tests rule (see CLAUDE.md) by
// only ever exercising the "vault would not open" path, never a real
// open one.

use super::super::{body_of, web_state};

async fn seed_sam(store: &sharerr_store::Store) -> Peer {
    store
        .create_peer("Sam", &SecretString::from("sam-key"), PeerScope::All)
        .await
        .unwrap()
}

/// The `store_or_503`/`build`'s "store unavailable" branches, reached
/// hermetically — see `state::fixtures::store_unopenable`.
fn web_state_with_unopenable_store() -> (tempfile::TempDir, WebState) {
    let (dir, serve) = crate::state::fixtures::store_unopenable();
    (dir, web_state(serve))
}

#[tokio::test]
async fn the_page_handler_renders() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    let state = web_state(serve);

    let response = page(State(state)).await;
    assert_eq!(response.status(), axum::http::StatusCode::OK);
}

/// Printed later, the guide carries the feed URL and a blank for the key;
/// posted from the reveal, it carries the key itself. Either way it is
/// the friend's own page: their name, their scope.
#[tokio::test]
async fn the_guide_renders_with_and_without_the_key() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    let store = serve.store().await.unwrap();
    let sam = store
        .create_peer("Sam", &SecretString::from("sam-key"), PeerScope::Tv)
        .await
        .unwrap();
    let state = web_state(serve);

    let response = guide(State(state.clone()), Path(sam.id)).await;
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    let html = body_of(response).await;
    assert!(html.contains("Sam"), "{html}");
    assert!(html.contains("TV only"), "{html}");
    assert!(html.contains("/api</code>"), "{html}");
    assert!(
        html.contains("key-line"),
        "a blank line for the key: {html}"
    );
    assert!(!html.contains("sam-key"), "{html}");

    let response = guide_with_key(
        State(state.clone()),
        Path(sam.id),
        Form(GuideForm {
            key: " sam-key ".to_owned(),
        }),
    )
    .await;
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    let html = body_of(response).await;
    assert!(html.contains("<code>sam-key</code>"), "{html}");
    assert!(!html.contains("key-line"), "{html}");

    let response = guide_with_key(
        State(state),
        Path(sam.id),
        Form(GuideForm { key: String::new() }),
    )
    .await;
    assert!(
        body_of(response).await.contains("key-line"),
        "a blank key is no key"
    );
}

#[tokio::test]
async fn the_guide_answers_not_found_for_an_unknown_peer_and_503_without_a_store() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    let response = guide(State(web_state(serve)), Path(404)).await;
    assert_eq!(response.status(), axum::http::StatusCode::NOT_FOUND);

    let (_dir, state) = web_state_with_unopenable_store();
    let response = guide(State(state), Path(1)).await;
    assert_eq!(
        response.status(),
        axum::http::StatusCode::SERVICE_UNAVAILABLE
    );
}

/// A store that opened and then stopped answering is the `Err` arm of the
/// peer lookup, distinct from one that never opened.
#[tokio::test]
async fn the_guide_reports_a_store_that_stops_answering() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    serve.store().await.unwrap();
    crate::state::fixtures::close_store(&serve).await;
    let response = guide(State(web_state(serve)), Path(1)).await;
    assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
}

/// On a gluetun-only deployment (no static `tracker.advertised_host`),
/// `feed_url` must track the live resolved endpoint — not fall back to
/// `http://localhost:<port>`, which only works from the box sharerr
/// itself runs on.
#[tokio::test]
async fn the_feed_url_tracks_the_live_endpoint_not_localhost() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    serve
        .endpoint()
        .observe(url::Url::parse("http://203.0.113.9:41234/").unwrap());
    let state = web_state(serve);

    let page = build(&state, None).await;
    assert_eq!(page.feed_url, "http://203.0.113.9:41234/api");
}

#[tokio::test]
async fn the_page_reports_when_the_store_will_not_open() {
    let (_dir, state) = web_state_with_unopenable_store();

    let response = page(State(state)).await;
    assert_eq!(
        response.status(),
        axum::http::StatusCode::OK,
        "still renders"
    );
}

#[tokio::test]
async fn add_rejects_a_blank_label() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    let state = web_state(serve);

    let response = add(
        State(state),
        Form(AddForm {
            label: "   ".to_owned(),
            scope: PeerScope::All,
        }),
    )
    .await;

    assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn add_answers_503_when_the_store_will_not_open() {
    let (_dir, state) = web_state_with_unopenable_store();

    let response = add(
        State(state),
        Form(AddForm {
            label: "Sam".to_owned(),
            scope: PeerScope::All,
        }),
    )
    .await;

    assert_eq!(
        response.status(),
        axum::http::StatusCode::SERVICE_UNAVAILABLE
    );
}

#[tokio::test]
async fn revoke_answers_503_when_the_store_will_not_open() {
    let (_dir, state) = web_state_with_unopenable_store();

    let response = revoke(State(state), Path(1)).await;
    assert_eq!(
        response.status(),
        axum::http::StatusCode::SERVICE_UNAVAILABLE
    );
}

#[tokio::test]
async fn set_scope_answers_503_when_the_store_will_not_open() {
    let (_dir, state) = web_state_with_unopenable_store();

    let response = set_scope(
        State(state),
        Path(1),
        Form(ScopeForm {
            scope: PeerScope::Tv,
        }),
    )
    .await;
    assert_eq!(
        response.status(),
        axum::http::StatusCode::SERVICE_UNAVAILABLE
    );
}

#[tokio::test]
async fn set_gossip_answers_503_when_the_store_will_not_open() {
    let (_dir, state) = web_state_with_unopenable_store();

    let response = set_gossip(
        State(state),
        Path(1),
        Form(GossipForm {
            url: String::new(),
            key: String::new(),
            clear_key: None,
        }),
    )
    .await;
    assert_eq!(
        response.status(),
        axum::http::StatusCode::SERVICE_UNAVAILABLE
    );
}

#[tokio::test]
async fn delete_answers_503_when_the_store_will_not_open() {
    let (_dir, state) = web_state_with_unopenable_store();

    let response = delete(State(state), Path(1)).await;
    assert_eq!(
        response.status(),
        axum::http::StatusCode::SERVICE_UNAVAILABLE
    );
}

#[tokio::test]
async fn feed_preview_answers_503_when_the_store_will_not_open() {
    let (_dir, state) = web_state_with_unopenable_store();

    let response = feed_preview(State(state), Path(1)).await;
    assert_eq!(
        response.status(),
        axum::http::StatusCode::SERVICE_UNAVAILABLE
    );
}

/// A peer with a recorded endpoint must have it round-trip into the
/// rendered row's endpoint list — the branch a peer with none (the tests
/// above) cannot exercise.
#[tokio::test]
async fn build_renders_a_peer_with_a_recorded_endpoint() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    let store = serve.store().await.unwrap();
    let peer = seed_sam(&store).await;
    store
        .record_peer_endpoint(
            peer.id,
            sharerr_store::EndpointKind::Client,
            "10.0.0.5:51413",
            Some(now_epoch()),
            sharerr_store::ObservedVia::Direct,
        )
        .await
        .unwrap();

    let state = web_state(serve);
    let page = build(&state, None).await;
    let row = page
        .peers
        .iter()
        .find(|r| r.label == "Sam")
        .expect("Sam must be listed");
    assert_eq!(row.endpoints.len(), 1);
    assert_eq!(row.endpoints[0].addr, "10.0.0.5:51413");
    assert_eq!(row.endpoints[0].kind, "client");
}

#[tokio::test]
async fn add_creates_a_peer_that_list_peers_then_sees() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    let store = serve.store().await.unwrap();
    let state = web_state(serve);

    let response = add(
        State(state),
        Form(AddForm {
            label: "Sam".to_owned(),
            scope: PeerScope::All,
        }),
    )
    .await;

    assert_eq!(response.status(), axum::http::StatusCode::OK);
    let peers = store.list_peers().await.unwrap();
    assert_eq!(peers.len(), 1);
    assert_eq!(peers[0].label, "Sam");
}

#[tokio::test]
async fn adding_a_duplicate_label_is_rejected_rather_than_stored_twice() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    let store = serve.store().await.unwrap();
    store
        .create_peer("Sam", &SecretString::from("first-key"), PeerScope::All)
        .await
        .unwrap();
    let state = web_state(serve);

    let response = add(
        State(state),
        Form(AddForm {
            label: "Sam".to_owned(),
            scope: PeerScope::All,
        }),
    )
    .await;

    assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
    assert_eq!(store.list_peers().await.unwrap().len(), 1);
}

#[tokio::test]
async fn revoke_marks_the_peer_revoked_and_redirects() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    let store = serve.store().await.unwrap();
    let sam = seed_sam(&store).await;
    let state = web_state(serve);

    let response = revoke(State(state), Path(sam.id)).await;

    assert_eq!(response.status(), axum::http::StatusCode::SEE_OTHER);
    let peers = store.list_peers().await.unwrap();
    assert!(peers[0].revoked_at.is_some());
}

#[tokio::test]
async fn revoking_an_unknown_peer_still_redirects_rather_than_erroring() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    let state = web_state(serve);

    let response = revoke(State(state), Path(404)).await;

    // `revoke_peer`'s `false` — nothing to revoke — is not an error worth
    // showing; see the handler's own doc comment.
    assert_eq!(response.status(), axum::http::StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn set_limits_stores_the_caps_and_a_blank_form_clears_them() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    let store = serve.store().await.unwrap();
    let sam = seed_sam(&store).await;
    let state = web_state(serve);

    let response = set_limits(
        State(state.clone()),
        Path(sam.id),
        Form(LimitsForm {
            max_size_gib: "1.5".to_owned(),
            max_height: "1080".to_owned(),
        }),
    )
    .await;
    assert_eq!(response.status(), axum::http::StatusCode::SEE_OTHER);
    let listed = store.list_peers().await.unwrap();
    assert_eq!(listed[0].max_size_bytes, Some(1_610_612_736));
    assert_eq!(listed[0].max_height, Some(1080));
    assert_eq!(format_gib(1_610_612_736), "1.5");
    assert_eq!(format_gib(5_368_709_120), "5");

    set_limits(State(state), Path(sam.id), Form(LimitsForm::default())).await;
    let listed = store.list_peers().await.unwrap();
    assert_eq!(listed[0].max_size_bytes, None);
    assert_eq!(listed[0].max_height, None);
}

#[tokio::test]
async fn set_limits_refuses_what_is_not_a_cap_and_changes_nothing() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    let store = serve.store().await.unwrap();
    let sam = seed_sam(&store).await;
    let state = web_state(serve);

    for (size, height) in [("-1", ""), ("lots", ""), ("inf", ""), ("", "0"), ("", "hd")] {
        let response = set_limits(
            State(state.clone()),
            Path(sam.id),
            Form(LimitsForm {
                max_size_gib: size.to_owned(),
                max_height: height.to_owned(),
            }),
        )
        .await;
        assert_eq!(
            response.status(),
            axum::http::StatusCode::BAD_REQUEST,
            "{size:?} {height:?}"
        );
    }
    assert_eq!(store.list_peers().await.unwrap()[0].max_height, None);
}

#[tokio::test]
async fn set_scope_changes_what_a_friend_can_see() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    let store = serve.store().await.unwrap();
    let sam = seed_sam(&store).await;
    let state = web_state(serve);

    let response = set_scope(
        State(state),
        Path(sam.id),
        Form(ScopeForm {
            scope: PeerScope::Tv,
        }),
    )
    .await;

    assert_eq!(response.status(), axum::http::StatusCode::SEE_OTHER);
    let peers = store.list_peers().await.unwrap();
    assert_eq!(peers[0].scope, PeerScope::Tv);
}

#[tokio::test]
async fn delete_removes_the_peer_entirely() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    let store = serve.store().await.unwrap();
    let sam = seed_sam(&store).await;
    let state = web_state(serve);

    let response = delete(State(state), Path(sam.id)).await;

    assert_eq!(response.status(), axum::http::StatusCode::SEE_OTHER);
    assert!(store.list_peers().await.unwrap().is_empty());
}

#[tokio::test]
async fn set_gossip_stores_a_valid_url_with_no_key_involved() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    let store = serve.store().await.unwrap();
    let sam = seed_sam(&store).await;
    let state = web_state(serve);

    let response = set_gossip(
        State(state),
        Path(sam.id),
        Form(GossipForm {
            url: "https://sams-sharerr.example".to_owned(),
            key: String::new(),
            clear_key: None,
        }),
    )
    .await;

    assert_eq!(response.status(), axum::http::StatusCode::SEE_OTHER);
    let peers = store.list_peers().await.unwrap();
    assert_eq!(
        peers[0].gossip_url.as_deref(),
        Some("https://sams-sharerr.example/")
    );
}

#[tokio::test]
async fn set_gossip_rejects_a_url_that_does_not_parse() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    let store = serve.store().await.unwrap();
    let sam = seed_sam(&store).await;
    let state = web_state(serve);

    let response = set_gossip(
        State(state),
        Path(sam.id),
        Form(GossipForm {
            url: "not a url".to_owned(),
            key: String::new(),
            clear_key: None,
        }),
    )
    .await;

    assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
    assert!(store.list_peers().await.unwrap()[0].gossip_url.is_none());
}

/// A non-blank key routes through the vault, which cannot open with no
/// master key set — the exact condition this suite is limited to for
/// anything vault-shaped, per CLAUDE.md.
///
/// `master_key_from_env` reads the real process environment, which
/// several tests elsewhere in this binary legitimately mutate via
/// `figment::Jail`. Wrapped in `Jail` too (with `clear_env`) so this is
/// guaranteed to run with no other Jail closure's env mutation active,
/// rather than racing the parallel runner for a var it needs absent.
#[test]
fn set_gossip_with_a_key_fails_cleanly_when_the_vault_will_not_open() {
    figment::Jail::expect_with(|jail| {
        jail.clear_env();
        let (_dir, serve) = crate::state::fixtures::unconfigured();
        let state = web_state(serve.clone());

        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let store = serve.store().await.unwrap();
            let sam = seed_sam(&store).await;

            let response = set_gossip(
                State(state),
                Path(sam.id),
                Form(GossipForm {
                    url: String::new(),
                    key: "a-key-alex-issued-us".to_owned(),
                    clear_key: None,
                }),
            )
            .await;

            assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
            // The URL write must not have happened either — a rejected secret
            // write must not leave a half-applied change behind.
            assert!(store.list_peers().await.unwrap()[0].gossip_url.is_none());
        });
        Ok(())
    });
}

#[tokio::test]
async fn feed_preview_answers_not_found_for_an_unknown_peer() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    let state = web_state(serve);

    let response = feed_preview(State(state), Path(404)).await;

    assert_eq!(response.status(), axum::http::StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn feed_preview_renders_an_empty_feed_for_a_known_peer_with_nothing_shared() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    let store = serve.store().await.unwrap();
    let sam = seed_sam(&store).await;
    let state = web_state(serve);

    let response = feed_preview(State(state), Path(sam.id)).await;

    assert_eq!(response.status(), axum::http::StatusCode::OK);
}

#[tokio::test]
async fn scope_preview_serves_only_what_that_scope_admits() {
    use sharerr_core::{MediaSource, ShareState};

    let (_dir, serve) = crate::state::fixtures::unconfigured();
    let store = serve.store().await.unwrap();
    for (source, file_id, hash) in [
        (MediaSource::Sonarr, 1, "aa"),
        (MediaSource::Radarr, 2, "bb"),
    ] {
        let hash = hash.repeat(20);
        let item = sharerr_core::SharedItem {
            id: None,
            source,
            source_id: 1,
            file_id,
            spec: sharerr_core::MediaSpec::Movie {
                title: "Something".to_owned(),
                year: None,
            },
            release_title: "Something".to_owned(),
            arr_path: "/x".into(),
            size: 1,
            ids: sharerr_core::ExternalIds::default(),
            media: None,
            info_hash: None,
            announce_token_fp: None,
            created_by_sharerr: true,
            private: true,
            state: ShareState::Pending,
            last_error: None,
            created_at: None,
            achieved_ratio: None,
            ratio_limit_reported: None,
        };
        store.upsert(&item).await.unwrap();
        store.set_info_hash(source, file_id, &hash).await.unwrap();
        store
            .set_state(source, file_id, ShareState::Seeding, None)
            .await
            .unwrap();
        store
            .set_seeding(source, file_id, &hash, None, true, Some(true))
            .await
            .unwrap();
    }
    let state = web_state(serve);

    let response = scope_preview(
        State(state),
        Query(ScopeForm {
            scope: PeerScope::Tv,
        }),
    )
    .await;

    assert_eq!(response.status(), axum::http::StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    let feed = String::from_utf8_lossy(&bytes);
    assert!(feed.contains(&"aa".repeat(20)), "{feed}");
    assert!(!feed.contains(&"bb".repeat(20)), "{feed}");
}

// -------------------------------------------------------------- export()

use sharerr_testkit::secrets::fresh_password;

#[tokio::test]
async fn export_excludes_revoked_peers_and_never_carries_a_peer_key() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    let store = serve.store().await.unwrap();
    let sam_key = fresh_password();
    let alex_key = fresh_password();
    store
        .create_peer("Sam", &SecretString::from(sam_key.clone()), PeerScope::Tv)
        .await
        .unwrap();
    let alex = store
        .create_peer(
            "Alex",
            &SecretString::from(alex_key.clone()),
            PeerScope::All,
        )
        .await
        .unwrap();
    store.revoke_peer(alex.id).await.unwrap();
    let state = web_state(serve);

    let response = export(State(state)).await;
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok()),
        Some("attachment; filename=\"sharerr-peers-export.toml\"")
    );
    let body = body_of(response).await;

    assert!(body.contains("label = \"Sam\""), "{body}");
    assert!(
        !body.contains("Alex"),
        "a revoked friend must not be exported: {body}"
    );
    assert!(
        !body.contains(&sam_key) && !body.contains(&alex_key),
        "a friend's own key into this instance must never be exported: {body}"
    );
}

/// The field exists to answer "where do I reach them", not "everywhere
/// they have ever been seen" — an older sighting or a different kind
/// (their torrent client, not their API) must not win.
#[tokio::test]
async fn export_picks_only_the_most_recent_api_endpoint() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    let store = serve.store().await.unwrap();
    let sam = store
        .create_peer("Sam", &SecretString::from(fresh_password()), PeerScope::All)
        .await
        .unwrap();
    store
        .record_peer_endpoint(
            sam.id,
            EndpointKind::Api,
            "203.0.113.5:1",
            Some(100),
            sharerr_store::ObservedVia::Direct,
        )
        .await
        .unwrap();
    store
        .record_peer_endpoint(
            sam.id,
            EndpointKind::Api,
            "203.0.113.9:2",
            Some(200),
            sharerr_store::ObservedVia::Direct,
        )
        .await
        .unwrap();
    store
        .record_peer_endpoint(
            sam.id,
            EndpointKind::Client,
            "198.51.100.7:6881",
            Some(300),
            sharerr_store::ObservedVia::Gossip,
        )
        .await
        .unwrap();
    let state = web_state(serve);

    let body = body_of(export(State(state)).await).await;
    assert!(body.contains("203.0.113.9:2"), "{body}");
    assert!(
        !body.contains("203.0.113.5:1"),
        "must pick the newest sighting, not an older one: {body}"
    );
    assert!(
        !body.contains("198.51.100.7"),
        "must not use a non-API sighting: {body}"
    );
}

/// Without an openable vault, a gossip key cannot be read back at
/// all — the export must still deliver everything else rather than
/// failing outright, and say plainly what it left out.
///
/// The realistic shape of this — a key genuinely exists but the master
/// key is not available *right now* — needs two phases: create the
/// friend and store the key with the vault reachable, then take the
/// master key away before exporting. Exporting into an *empty* vault (no
/// key ever stored) is deliberately not this test: `export` only opens
/// the vault when `Vault::key_names` — which needs no master key — shows
/// an active friend actually has one stored, so a friend with nothing to
/// look up must not trigger this banner at all; that is covered by
/// `export_picks_only_the_most_recent_api_endpoint`, which has a
/// gossip URL but no key and asserts no such banner.
///
/// `master_key_from_env` reads the real process environment with no
/// injection point, so — per this repo's testing rule for a
/// vault-closed outcome — this runs inside `Jail`, `clear_env()` and all,
/// exactly as if it needed a var *set*.
#[test]
fn export_degrades_gracefully_without_an_openable_vault() {
    figment::Jail::expect_with(|jail| {
        jail.set_env("SHARERR_MASTER_KEY", "a-master-key");
        let (_dir, serve) = crate::state::fixtures::unconfigured();

        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let store = serve.store().await.unwrap();
            let sam = store
                .create_peer("Sam", &SecretString::from(fresh_password()), PeerScope::All)
                .await
                .unwrap();
            store
                .set_peer_gossip_url(sam.id, Some("https://sam.example/sharerr"))
                .await
                .unwrap();
            let mut vault = serve.open_vault().await.unwrap();
            vault
                .put(
                    &secret_keys::peer_gossip_key(sam.id),
                    &SecretString::from("sam-issued-us-this"),
                )
                .unwrap();
        });

        // The vault is unreachable for the export itself, even though it
        // genuinely holds a key for Sam.
        jail.clear_env();
        runtime.block_on(async {
            let state = web_state(serve);

            let body = body_of(export(State(state)).await).await;
            assert!(body.contains("gossip_url"), "{body}");
            assert!(!body.contains("gossip_key"), "no vault, no key: {body}");
            assert!(
                body.contains("vault could not be opened"),
                "must say why a key is missing: {body}"
            );
        });
        Ok(())
    });
}

/// The one path that actually reaches the vault: a real
/// `SHARERR_MASTER_KEY`, via `Jail` per this repo's rule for
/// vault-backed tests.
#[test]
fn export_includes_a_gossip_key_when_the_vault_is_reachable() {
    figment::Jail::expect_with(|jail| {
        jail.set_env("SHARERR_MASTER_KEY", "a-master-key");
        let (_dir, serve) = crate::state::fixtures::unconfigured();

        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let store = serve.store().await.unwrap();
            let sam = store
                .create_peer("Sam", &SecretString::from(fresh_password()), PeerScope::All)
                .await
                .unwrap();
            let mut vault = serve.open_vault().await.unwrap();
            vault
                .put(
                    &secret_keys::peer_gossip_key(sam.id),
                    &SecretString::from("sam-issued-us-this"),
                )
                .unwrap();
            let state = web_state(serve);

            let body = body_of(export(State(state)).await).await;
            assert!(body.contains("sam-issued-us-this"), "{body}");
        });
        Ok(())
    });
}

#[tokio::test]
async fn export_answers_503_when_the_store_will_not_open() {
    let (_dir, state) = web_state_with_unopenable_store();

    let response = export(State(state)).await;
    assert_eq!(
        response.status(),
        axum::http::StatusCode::SERVICE_UNAVAILABLE
    );
}

// ------------------------------------------------------ the long tail

#[test]
fn an_absolute_timestamp_outside_the_calendar_renders_nothing() {
    assert_eq!(absolute(i64::MAX), "");
}

#[tokio::test]
async fn set_gossip_for_a_friend_that_no_longer_exists_is_rejected() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    let state = web_state(serve);

    let response = set_gossip(
        State(state),
        Path(999),
        Form(GossipForm {
            url: "https://sams-sharerr.example".to_owned(),
            key: String::new(),
            clear_key: None,
        }),
    )
    .await;

    assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
}

/// The gossip key's whole life through the vault: stored with the URL,
/// cleared by the checkbox, and — once stored again — removed along with
/// the friend. Opens a real vault through `Jail`, per CLAUDE.md.
#[test]
fn a_gossip_key_is_stored_cleared_and_removed_with_the_friend() {
    figment::Jail::expect_with(|jail| {
        jail.set_env("SHARERR_MASTER_KEY", "peers-tests-master-key");
        let config = sharerr_core::Config {
            data_dir: jail.directory().to_path_buf(),
            ..Default::default()
        };
        let path = jail.directory().join("sharerr.toml");
        let serve = std::sync::Arc::new(crate::state::ServeState::new(config, path, None));
        let state = web_state(serve.clone());

        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let store = serve.store().await.unwrap();
            let sam = seed_sam(&store).await;
            let vault_key = secret_keys::peer_gossip_key(sam.id);
            async fn stored(serve: &crate::state::ServeState, key: &str) -> bool {
                serve
                    .open_vault()
                    .await
                    .unwrap()
                    .get(key)
                    .unwrap()
                    .is_some()
            }

            let response = set_gossip(
                State(state.clone()),
                Path(sam.id),
                Form(GossipForm {
                    url: "https://sams-sharerr.example".to_owned(),
                    key: "a-key-sam-issued-us".to_owned(),
                    clear_key: None,
                }),
            )
            .await;
            assert_eq!(response.status(), axum::http::StatusCode::SEE_OTHER);
            assert!(stored(&serve, &vault_key).await, "stored with the URL");

            let response = set_gossip(
                State(state.clone()),
                Path(sam.id),
                Form(GossipForm {
                    url: "https://sams-sharerr.example".to_owned(),
                    key: String::new(),
                    clear_key: Some("on".to_owned()),
                }),
            )
            .await;
            assert_eq!(response.status(), axum::http::StatusCode::SEE_OTHER);
            assert!(!stored(&serve, &vault_key).await, "the checkbox clears it");

            set_gossip(
                State(state.clone()),
                Path(sam.id),
                Form(GossipForm {
                    url: "https://sams-sharerr.example".to_owned(),
                    key: "a-key-sam-issued-us".to_owned(),
                    clear_key: None,
                }),
            )
            .await;
            let response = delete(State(state), Path(sam.id)).await;
            assert_eq!(response.status(), axum::http::StatusCode::SEE_OTHER);
            assert!(
                !stored(&serve, &vault_key).await,
                "deleting the friend removes the key"
            );
        });
        Ok(())
    });
}

// ------------------------------------------- the store stops answering

/// A store that opened and then went away: every query fails, which is
/// the arm behind each handler's own store call rather than the 503 the
/// unopenable fixture reaches before any of them run.
async fn web_state_with_closed_store() -> (tempfile::TempDir, WebState) {
    let (dir, serve) = crate::state::fixtures::store_closed().await;
    (dir, web_state(serve))
}

#[tokio::test]
async fn the_page_reports_when_friends_cannot_be_listed() {
    let (_dir, state) = web_state_with_closed_store().await;

    let page = build(&state, None).await;
    assert!(page.peers.is_empty());
    let error = page.error.expect("the failure must be named on the page");
    assert!(error.contains("could not list friends"), "{error}");
}

#[tokio::test]
async fn add_reports_a_store_failure_rather_than_a_duplicate() {
    let (_dir, state) = web_state_with_closed_store().await;

    let response = add(
        State(state),
        Form(AddForm {
            label: "Sam".to_owned(),
            scope: PeerScope::All,
        }),
    )
    .await;

    assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
    assert!(
        body_of(response)
            .await
            .contains("could not add that friend")
    );
}

#[tokio::test]
async fn every_mutation_reports_what_it_could_not_do() {
    let (_dir, state) = web_state_with_closed_store().await;

    let response = revoke(State(state.clone()), Path(1)).await;
    assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
    assert!(
        body_of(response)
            .await
            .contains("could not revoke that key")
    );

    let response = set_scope(
        State(state.clone()),
        Path(1),
        Form(ScopeForm {
            scope: PeerScope::Tv,
        }),
    )
    .await;
    assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
    assert!(body_of(response).await.contains("could not change that"));

    let response = set_gossip(
        State(state.clone()),
        Path(1),
        Form(GossipForm {
            url: "http://friend.example:8477".to_owned(),
            key: String::new(),
            clear_key: None,
        }),
    )
    .await;
    assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
    assert!(body_of(response).await.contains("could not save that"));

    let response = delete(State(state), Path(1)).await;
    assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
    assert!(
        body_of(response)
            .await
            .contains("could not delete that friend")
    );
}

#[tokio::test]
async fn feed_preview_and_export_report_when_friends_cannot_be_listed() {
    let (_dir, state) = web_state_with_closed_store().await;

    let response = feed_preview(State(state.clone()), Path(1)).await;
    assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
    assert!(
        body_of(response)
            .await
            .contains("could not read that friend")
    );

    let response = export(State(state)).await;
    assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
    assert!(body_of(response).await.contains("could not list friends"));
}

/// A vault that opens but cannot be written — its lock file is a
/// directory — fails a key store with the reason, and is only a warning
/// on a delete that has already happened.
#[test]
fn a_vault_that_cannot_be_written_rejects_a_key_and_does_not_undo_a_delete() {
    figment::Jail::expect_with(|jail| {
        jail.set_env("SHARERR_MASTER_KEY", "peers-tests-master-key");
        let config = sharerr_core::Config {
            data_dir: jail.directory().to_path_buf(),
            ..Default::default()
        };
        std::fs::create_dir(config.vault_path().with_extension("lock")).unwrap();
        let path = jail.directory().join("sharerr.toml");
        let serve = std::sync::Arc::new(crate::state::ServeState::new(config, path, None));
        let state = web_state(serve.clone());

        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let store = serve.store().await.unwrap();
            let sam = seed_sam(&store).await;

            let response = set_gossip(
                State(state.clone()),
                Path(sam.id),
                Form(GossipForm {
                    url: "https://sams-sharerr.example".to_owned(),
                    key: "a-key-sam-issued-us".to_owned(),
                    clear_key: None,
                }),
            )
            .await;
            assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
            assert!(body_of(response).await.contains("could not store the key"));

            let response = delete(State(state), Path(sam.id)).await;
            assert_eq!(response.status(), axum::http::StatusCode::SEE_OTHER);
            assert!(store.list_peers().await.unwrap().is_empty());
        });
        Ok(())
    });
}
// ------------------------------------------------------------- pairing

/// The invite string the reveal box shows, if any — found by its element,
/// since the paste form's placeholder also starts with the prefix.
fn invite_in(body: &str) -> Option<crate::pairing::Invite> {
    let marker = "<code class=\"invite\">";
    let start = body.find(marker)? + marker.len();
    let end = body[start..].find('<')?;
    Some(crate::pairing::Invite::decode(&body[start..start + end]).unwrap())
}

fn sams_invite(url: &str) -> crate::pairing::Invite {
    crate::pairing::Invite::new(
        url.to_owned(),
        "the-key-sam-issued-us".to_owned(),
        Some("ab".repeat(32)),
    )
}

fn pair_form(invite: &crate::pairing::Invite, label: &str) -> Form<PairForm> {
    Form(PairForm {
        invite: invite.encode(),
        label: label.to_owned(),
        scope: PeerScope::Tv,
    })
}

#[tokio::test]
async fn pair_refuses_something_that_is_not_an_invite() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    let store = serve.store().await.unwrap();
    let state = web_state(serve);

    let response = pair(
        State(state),
        Form(PairForm {
            invite: "definitely not".to_owned(),
            label: "Sam".to_owned(),
            scope: PeerScope::All,
        }),
    )
    .await;

    assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
    assert!(body_of(response).await.contains("not a sharerr invite"));
    assert!(store.list_peers().await.unwrap().is_empty());
}

#[tokio::test]
async fn pair_answers_503_when_the_store_will_not_open() {
    let (_dir, state) = web_state_with_unopenable_store();
    let response = pair(
        State(state),
        pair_form(&sams_invite("http://sam.example"), "Sam"),
    )
    .await;
    assert_eq!(
        response.status(),
        axum::http::StatusCode::SERVICE_UNAVAILABLE
    );
}

/// The key they issued has nowhere to go without the vault, so no row is
/// created either — `Jail` with `clear_env`, per CLAUDE.md, so another
/// Jail test's master key cannot leak in and flip this to success.
#[test]
fn pair_without_a_vault_creates_nothing() {
    figment::Jail::expect_with(|jail| {
        jail.clear_env();
        let (_dir, serve) = crate::state::fixtures::unconfigured();
        let state = web_state(serve.clone());
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let response = pair(
                State(state),
                pair_form(&sams_invite("http://sam.example"), "Sam"),
            )
            .await;
            assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
            assert!(body_of(response).await.contains("vault must be open"));
            let store = serve.store().await.unwrap();
            assert!(store.list_peers().await.unwrap().is_empty());
        });
        Ok(())
    });
}

/// The whole fresh-invite path against a stand-in for Sam's sharerr:
/// Sam's row is created with their side stored and their identity
/// pinned, and the return `POST` carries our freshly minted key under the
/// key Sam's invite held.
#[test]
fn pair_adds_the_friend_and_returns_our_side_to_their_sharerr() {
    figment::Jail::expect_with(|jail| {
        jail.set_env("SHARERR_MASTER_KEY", "a-master-key");
        let (_dir, serve) = crate::state::fixtures::unconfigured();
        let state = web_state(serve.clone());
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let sam = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::path("/api/gossip/pair"))
                .and(wiremock::matchers::query_param(
                    "apikey",
                    "the-key-sam-issued-us",
                ))
                .respond_with(wiremock::ResponseTemplate::new(204))
                .mount(&sam)
                .await;
            let invite = sams_invite(&sam.uri());

            let response = pair(State(state), pair_form(&invite, "Sam")).await;
            assert_eq!(response.status(), axum::http::StatusCode::OK);
            let body = body_of(response).await;
            assert!(body.contains("Paired with Sam"), "{body}");
            assert!(body.contains("nothing to send back"), "{body}");
            assert!(invite_in(&body).is_none(), "no reply to show: {body}");

            let store = serve.store().await.unwrap();
            let peers = store.list_peers().await.unwrap();
            assert_eq!(peers.len(), 1);
            let peer = &peers[0];
            assert_eq!(peer.label, "Sam");
            assert_eq!(peer.scope, PeerScope::Tv);
            assert_eq!(
                peer.gossip_url.as_deref(),
                Some(format!("{}/", sam.uri()).as_str())
            );
            assert_eq!(peer.pubkey.as_deref(), Some("ab".repeat(32).as_str()));
            let vault = serve.open_vault().await.unwrap();
            let stored = vault
                .get(&secret_keys::peer_gossip_key(peer.id))
                .unwrap()
                .unwrap();
            assert_eq!(stored.expose_secret(), "the-key-sam-issued-us");

            let received = sam.received_requests().await.unwrap();
            assert_eq!(received.len(), 1);
            let sent: crate::pairing::PairRequest =
                serde_json::from_slice(&received[0].body).unwrap();
            assert_eq!(
                sharerr_lighthouse::hash_key(&sent.key),
                peer.key_hash,
                "the key sent back is the one Sam's row was created under"
            );
            assert_eq!(sent.url, serve.public_base_url().await);
        });
        Ok(())
    });
}

/// When their sharerr cannot be reached the friend is still added, and the
/// page hands over a reply naming the key their invite carried.
#[test]
fn pair_shows_a_reply_when_their_sharerr_is_unreachable() {
    figment::Jail::expect_with(|jail| {
        jail.set_env("SHARERR_MASTER_KEY", "a-master-key");
        let (_dir, serve) = crate::state::fixtures::unconfigured();
        let state = web_state(serve.clone());
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let invite = sams_invite("http://127.0.0.1:9");

            let response = pair(State(state), pair_form(&invite, "Sam")).await;
            assert_eq!(response.status(), axum::http::StatusCode::OK);
            let body = body_of(response).await;
            assert!(body.contains("could not reach their sharerr"), "{body}");

            let store = serve.store().await.unwrap();
            let peer = store.list_peers().await.unwrap().remove(0);
            let reply = invite_in(&body).expect("a reply is shown");
            assert_eq!(
                reply.in_reply_to.as_deref(),
                Some(sharerr_lighthouse::hash_key("the-key-sam-issued-us").as_str())
            );
            assert_eq!(sharerr_lighthouse::hash_key(&reply.key), peer.key_hash);
            assert!(body.contains(&reply.key), "the key itself is revealed too");
        });
        Ok(())
    });
}

#[test]
fn pair_with_a_reply_fills_the_friend_it_answers_and_adds_nobody() {
    figment::Jail::expect_with(|jail| {
        jail.set_env("SHARERR_MASTER_KEY", "a-master-key");
        let (_dir, serve) = crate::state::fixtures::unconfigured();
        let state = web_state(serve.clone());
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let store = serve.store().await.unwrap();
            let sam = store
                .create_peer(
                    "Sam",
                    &SecretString::from("key-we-issued-sam"),
                    PeerScope::All,
                )
                .await
                .unwrap();
            let mut reply = sams_invite("http://sam.example:8477");
            reply.in_reply_to = Some(sharerr_lighthouse::hash_key("key-we-issued-sam"));

            let response = pair(State(state), pair_form(&reply, "ignored")).await;
            assert_eq!(response.status(), axum::http::StatusCode::OK);
            assert!(body_of(response).await.contains("Paired with Sam"));

            let peers = store.list_peers().await.unwrap();
            assert_eq!(peers.len(), 1, "a reply never adds a friend");
            let peer = &peers[0];
            assert_eq!(peer.id, sam.id);
            assert_eq!(peer.gossip_url.as_deref(), Some("http://sam.example:8477/"));
            assert_eq!(peer.pubkey.as_deref(), Some("ab".repeat(32).as_str()));
            let vault = serve.open_vault().await.unwrap();
            assert!(
                vault
                    .get(&secret_keys::peer_gossip_key(sam.id))
                    .unwrap()
                    .is_some()
            );
        });
        Ok(())
    });
}

#[test]
fn pair_with_a_reply_to_an_unknown_or_revoked_key_is_refused() {
    figment::Jail::expect_with(|jail| {
        jail.set_env("SHARERR_MASTER_KEY", "a-master-key");
        let (_dir, serve) = crate::state::fixtures::unconfigured();
        let state = web_state(serve.clone());
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let store = serve.store().await.unwrap();
            let sam = store
                .create_peer(
                    "Sam",
                    &SecretString::from("key-we-issued-sam"),
                    PeerScope::All,
                )
                .await
                .unwrap();
            store.revoke_peer(sam.id).await.unwrap();
            let mut reply = sams_invite("http://sam.example:8477");
            reply.in_reply_to = Some(sharerr_lighthouse::hash_key("key-we-issued-sam"));

            let response = pair(State(state), pair_form(&reply, "")).await;
            assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
            assert!(
                body_of(response)
                    .await
                    .contains("never issued, or one since revoked")
            );
            assert!(
                store
                    .peer(sam.id)
                    .await
                    .unwrap()
                    .unwrap()
                    .gossip_url
                    .is_none()
            );
        });
        Ok(())
    });
}

#[test]
fn pair_with_a_reply_refuses_an_identity_other_than_the_pinned_one() {
    figment::Jail::expect_with(|jail| {
        jail.set_env("SHARERR_MASTER_KEY", "a-master-key");
        let (_dir, serve) = crate::state::fixtures::unconfigured();
        let state = web_state(serve.clone());
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let store = serve.store().await.unwrap();
            let sam = store
                .create_peer(
                    "Sam",
                    &SecretString::from("key-we-issued-sam"),
                    PeerScope::All,
                )
                .await
                .unwrap();
            assert!(
                store
                    .bind_peer_pubkey(sam.id, &"cd".repeat(32))
                    .await
                    .unwrap()
            );
            let mut reply = sams_invite("http://sam.example:8477");
            reply.in_reply_to = Some(sharerr_lighthouse::hash_key("key-we-issued-sam"));

            let response = pair(State(state), pair_form(&reply, "")).await;
            assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
            assert!(body_of(response).await.contains("different identity"));
            assert!(
                store
                    .peer(sam.id)
                    .await
                    .unwrap()
                    .unwrap()
                    .gossip_url
                    .is_none()
            );
        });
        Ok(())
    });
}

#[test]
fn pair_needs_a_name_for_a_fresh_invite_and_refuses_a_taken_one() {
    figment::Jail::expect_with(|jail| {
        jail.set_env("SHARERR_MASTER_KEY", "a-master-key");
        let (_dir, serve) = crate::state::fixtures::unconfigured();
        let state = web_state(serve.clone());
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let store = serve.store().await.unwrap();
            let invite = sams_invite("http://sam.example:8477");

            let response = pair(State(state.clone()), pair_form(&invite, "  ")).await;
            assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
            assert!(body_of(response).await.contains("give this friend a name"));
            assert!(store.list_peers().await.unwrap().is_empty());

            store
                .create_peer("Sam", &SecretString::from("first"), PeerScope::All)
                .await
                .unwrap();
            let response = pair(State(state), pair_form(&invite, "Sam")).await;
            assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
            assert!(body_of(response).await.contains("already a friend called"));
            assert_eq!(store.list_peers().await.unwrap().len(), 1);
        });
        Ok(())
    });
}

/// `add`'s reveal carries the invite for a friend who runs sharerr, built
/// from the same live address the feed URL is.
#[tokio::test]
async fn add_reveals_an_invite_carrying_the_key_and_the_live_address() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    serve
        .endpoint()
        .observe(url::Url::parse("http://203.0.113.9:41234/").unwrap());
    let store = serve.store().await.unwrap();
    let state = web_state(serve);

    let response = add(
        State(state),
        Form(AddForm {
            label: "Sam".to_owned(),
            scope: PeerScope::All,
        }),
    )
    .await;
    let body = body_of(response).await;

    let invite = invite_in(&body).expect("the invite is shown");
    assert_eq!(invite.url, "http://203.0.113.9:41234");
    assert!(invite.in_reply_to.is_none());
    // Whether a pubkey rides along depends on the vault opening, which a
    // `Jail` test elsewhere in the binary can flip under a bare
    // `#[tokio::test]` (see CLAUDE.md); not asserted either way.
    let peer = store.list_peers().await.unwrap().remove(0);
    assert_eq!(sharerr_lighthouse::hash_key(&invite.key), peer.key_hash);
}
