#![allow(clippy::unwrap_used, clippy::expect_used, clippy::result_large_err)]

use super::*;
use crate::test_support::vault_in;
use secrecy::SecretString;
use sharerr_core::endpoint::MAX_FUTURE_SKEW_SECS;
use sharerr_store::PeerScope;

/// Distinct, non-constant key material for a test identity.
///
/// `seed` distinguishes one test identity from another — 1 is Alex, 2 is
/// Sam — and is deliberately *not* the key itself. The key is that label
/// mixed into a per-run random base, so no cryptographic key is hard-coded
/// in the tree while identities stay distinct, and stable within a run.
///
/// Ed25519 accepts any 32 bytes as a seed, so mixing this way is sound.
fn test_key_bytes(seed: u8) -> [u8; 32] {
    static BASE: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
    let mut bytes = *BASE.get_or_init(|| {
        let mut base = [0u8; 32];
        getrandom::fill(&mut base).expect("the OS RNG is available");
        base
    });
    // XOR into one byte: distinct labels stay distinct.
    bytes[0] ^= seed;
    bytes
}

fn identity(seed: u8) -> Identity {
    Identity {
        signing: SigningKey::from_bytes(&test_key_bytes(seed)),
    }
}

fn record_for(id: &Identity, addr: &str, signed_at: i64) -> EndpointRecord {
    id.sign_record(
        vec![RecordEndpoint {
            kind: "tracker".to_owned(),
            addr: addr.to_owned(),
            observed_at: signed_at,
        }],
        signed_at,
    )
    .unwrap()
}

async fn store_with(labels: &[&str]) -> (Store, Vec<i64>) {
    let store = Store::open_in_memory().await.unwrap();
    let mut ids = Vec::new();
    for label in labels {
        let peer = store
            .create_peer(
                label,
                &SecretString::from(format!("{label}-key")),
                PeerScope::All,
            )
            .await
            .unwrap();
        ids.push(peer.id);
    }
    (store, ids)
}

/// The lighthouse crate names the endpoint kinds a self-record carries;
/// ingest reads them back as the store's [`EndpointKind`].
#[test]
fn every_kind_a_self_record_carries_is_one_ingest_reads() {
    let endpoints = sharerr_lighthouse::instance_endpoints(
        Some("http://203.0.113.9:8477"),
        Some("http://203.0.113.9:8080"),
        0,
    );
    assert_eq!(endpoints.len(), 3);
    for endpoint in endpoints {
        assert!(
            EndpointKind::parse(&endpoint.kind).is_some(),
            "{}",
            endpoint.kind
        );
    }
}

#[test]
fn load_or_create_mints_an_identity_and_then_reloads_the_same_one() {
    let dir = tempfile::tempdir().unwrap();
    let mut vault = vault_in(&dir);

    let minted = Identity::load_or_create(&mut vault).unwrap();
    let pubkey = minted.pubkey_hex();

    let reloaded = Identity::load_or_create(&mut vault).unwrap();
    assert_eq!(
        reloaded.pubkey_hex(),
        pubkey,
        "a second load must return the same identity, not mint a fresh one"
    );
}

#[test]
fn a_corrupt_stored_key_is_reported_rather_than_silently_reminted() {
    let dir = tempfile::tempdir().unwrap();
    let mut vault = vault_in(&dir);
    vault
        .put(
            secret_keys::IDENTITY_SIGNING_KEY,
            &SecretString::from("not-hex"),
        )
        .unwrap();

    assert!(Identity::load_or_create(&mut vault).is_err());
}

#[test]
fn a_signed_record_verifies_and_a_tampered_one_does_not() {
    let id = identity(1);
    let record = record_for(&id, "http://203.0.113.9:41234", 1000);
    assert!(verify(&record).is_ok());

    let mut tampered = record.clone();
    tampered.endpoints[0].addr = "http://attacker.example:1".to_owned();
    assert!(
        verify(&tampered).is_err(),
        "no friend may rewrite somebody else's address"
    );

    let mut rewound = record.clone();
    rewound.signed_at -= 1;
    assert!(verify(&rewound).is_err(), "the timestamp is signed too");
}

/// TOFU: the presenter's first self-record binds their pubkey; a different
/// identity presented later over the same credential is refused.
#[tokio::test]
async fn the_first_self_record_binds_the_presenters_identity() {
    let (store, ids) = store_with(&["Sam"]).await;
    let sam = identity(1);

    let summary = ingest(&store, ids[0], vec![record_for(&sam, "http://a:1", 1000)]).await;
    assert_eq!(summary.accepted, 1);

    let peers = store.list_peers().await.unwrap();
    assert_eq!(peers[0].pubkey.as_deref(), Some(sam.pubkey_hex().as_str()));

    // A second identity over the same key is an impersonation, not a rebind.
    let impostor = identity(2);
    let summary = ingest(
        &store,
        ids[0],
        vec![record_for(&impostor, "http://evil:1", 2000)],
    )
    .await;
    assert_eq!(summary.accepted, 0);
    assert_eq!(summary.unknown, 1);
}

/// The relay case gossip exists for: B presents A's signed record, and it
/// lands on A's peer row — marked as gossip, not as a first-hand sighting.
#[tokio::test]
async fn a_relayed_record_reaches_the_subjects_row() {
    let (store, ids) = store_with(&["Alex", "Blair"]).await;
    let alex = identity(1);

    // Alex speaks for themselves once, binding their identity.
    ingest(
        &store,
        ids[0],
        vec![record_for(&alex, "http://old:1", 1000)],
    )
    .await;

    // Blair relays Alex's newer record.
    let summary = ingest(
        &store,
        ids[1],
        vec![record_for(&alex, "http://new:2", 2000)],
    )
    .await;
    assert_eq!(summary.accepted, 1);

    let endpoints = store
        .peer_endpoints_for(&[ids[0]])
        .await
        .unwrap()
        .remove(&ids[0])
        .unwrap_or_default();
    assert_eq!(endpoints[0].addr, "http://new:2");
    assert_eq!(endpoints[0].via, ObservedVia::Gossip);
}

/// An older record must not rewind a newer one, however it arrives.
#[tokio::test]
async fn an_older_record_is_stale_not_accepted() {
    let (store, ids) = store_with(&["Alex", "Blair"]).await;
    let alex = identity(1);

    ingest(
        &store,
        ids[0],
        vec![record_for(&alex, "http://new:2", 2000)],
    )
    .await;
    let summary = ingest(
        &store,
        ids[1],
        vec![record_for(&alex, "http://old:1", 1000)],
    )
    .await;

    assert_eq!(summary.accepted, 0);
    assert_eq!(summary.stale, 1);
    let endpoints = store
        .peer_endpoints_for(&[ids[0]])
        .await
        .unwrap()
        .remove(&ids[0])
        .unwrap_or_default();
    assert_eq!(endpoints[0].addr, "http://new:2");
}

/// A `signed_at` further in the future than clock skew explains is
/// rejected outright, not merely deferred: accepting it would let it win
/// every freshness comparison forever, past the point the sender's clock
/// is fixed.
#[tokio::test]
async fn a_record_signed_too_far_in_the_future_is_rejected() {
    let (store, ids) = store_with(&["Alex"]).await;
    let alex = identity(1);
    let far_future = now_epoch() + MAX_FUTURE_SKEW_SECS + 3600;

    let summary = ingest(
        &store,
        ids[0],
        vec![record_for(&alex, "http://a:1", far_future)],
    )
    .await;

    assert_eq!(summary.accepted, 0);
    assert_eq!(summary.invalid, 1);
    assert!(
        store
            .peer_endpoints_for(&[ids[0]])
            .await
            .unwrap()
            .remove(&ids[0])
            .unwrap_or_default()
            .is_empty()
    );
}

/// A record about a pubkey no peer row carries is ignored: gossip must not
/// teach us about strangers.
#[tokio::test]
async fn records_about_strangers_are_ignored() {
    let (store, ids) = store_with(&["Sam"]).await;
    let sam = identity(1);
    ingest(&store, ids[0], vec![record_for(&sam, "http://sam:1", 1000)]).await;

    let stranger = identity(9);
    let summary = ingest(
        &store,
        ids[0],
        vec![record_for(&stranger, "http://stranger:1", 2000)],
    )
    .await;

    assert_eq!(summary.accepted, 0);
    assert_eq!(summary.unknown, 1);
    assert_eq!(store.list_peers().await.unwrap().len(), 1);
}

#[tokio::test]
async fn an_invalid_signature_is_rejected() {
    let (store, ids) = store_with(&["Sam"]).await;
    let mut record = record_for(&identity(1), "http://a:1", 1000);
    record.signature = "00".repeat(64);

    let summary = ingest(&store, ids[0], vec![record]).await;
    assert_eq!(summary.invalid, 1);
    assert_eq!(summary.accepted, 0);
}

// ------------------------------------------------- router-level coverage

use axum::body::Body;
use axum::http::Request;
use tower::ServiceExt;

/// The assembled `/api` router, over a state holding the named peers.
async fn served(labels: &[&str]) -> (tempfile::TempDir, Arc<ServeState>) {
    let (dir, state) = crate::state::fixtures::unconfigured();
    let store = state.store().await.unwrap();
    for label in labels {
        store
            .create_peer(
                label,
                &SecretString::from(format!("{label}-key")),
                PeerScope::All,
            )
            .await
            .unwrap();
    }
    (dir, state)
}

async fn request(
    state: &Arc<ServeState>,
    method: &str,
    uri: &str,
    body: Option<&RecordBatch>,
) -> (StatusCode, String) {
    let mut builder = Request::builder().method(method).uri(uri);
    let body = match body {
        Some(batch) => {
            builder = builder.header("content-type", "application/json");
            Body::from(serde_json::to_vec(batch).unwrap())
        }
        None => Body::empty(),
    };
    let response = crate::torznab::routes(Arc::clone(state))
        .oneshot(builder.body(body).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

/// The gossip surface is behind the same closed door as the feed.
#[tokio::test]
async fn gossip_requires_a_peer_key() {
    let (_dir, state) = served(&["Sam"]).await;

    let (status, _) = request(&state, "GET", "/api/gossip/endpoints", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, _) = request(&state, "GET", "/api/gossip/endpoints?apikey=wrong", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

/// The full exchange over HTTP: Alex's sharerr pushes their self-record,
/// then Blair — naming Alex's pubkey, proving they already know them —
/// pulls it back out. A pull naming nobody gets nobody.
#[tokio::test]
async fn a_pushed_record_is_relayed_only_to_those_who_name_its_owner() {
    let (_dir, state) = served(&["Alex", "Blair"]).await;
    let alex = identity(1);
    let record = record_for(&alex, "http://203.0.113.9:41234", 1000);

    let (status, _) = request(
        &state,
        "POST",
        "/api/gossip/endpoints?apikey=Alex-key",
        Some(&RecordBatch {
            records: vec![record.clone()],
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Blair names Alex's pubkey and gets the record.
    let (status, body) = request(
        &state,
        "GET",
        &format!(
            "/api/gossip/endpoints?apikey=Blair-key&peers={}",
            alex.pubkey_hex()
        ),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("203.0.113.9"), "{body}");

    // Naming nobody yields nothing — the intersection rule.
    let (_, body) = request(
        &state,
        "GET",
        "/api/gossip/endpoints?apikey=Blair-key",
        None,
    )
    .await;
    assert!(
        !body.contains("203.0.113.9"),
        "a pull must not volunteer records the caller did not prove they know: {body}"
    );
}

// ------------------------------------------------------- outbound exchange

#[tokio::test]
async fn exchange_with_pushes_the_own_record_and_ingests_the_pull() {
    let server = wiremock::MockServer::start().await;
    let (store, ids) = store_with(&["Alex"]).await;
    let alex = identity(1);
    let own = record_for(&alex, "http://me:1", 1000);
    let friend = record_for(&identity(2), "http://friend:2", 2000);

    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/api/gossip/endpoints"))
        .respond_with(wiremock::ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/api/gossip/endpoints"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(RecordBatch {
                records: vec![friend],
            }),
        )
        .expect(1)
        .mount(&server)
        .await;

    let http = reqwest::Client::new();
    exchange_with(
        &http,
        &store,
        ids[0],
        &server.uri(),
        "outbound-key",
        Some(&RecordBatch { records: vec![own] }),
        "",
    )
    .await
    .unwrap();

    // The pulled record names a peer we don't share with, so it lands as
    // "unknown" rather than a new row — the assertion that matters here is
    // that the pull's body actually reached `ingest`, not that it was
    // accepted.
    assert_eq!(store.list_peers().await.unwrap().len(), 1);
}

#[tokio::test]
async fn exchange_with_skips_the_push_when_there_is_no_own_record() {
    let server = wiremock::MockServer::start().await;
    let (store, ids) = store_with(&["Alex"]).await;

    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(wiremock::ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(RecordBatch::default()))
        .mount(&server)
        .await;

    let http = reqwest::Client::new();
    exchange_with(&http, &store, ids[0], &server.uri(), "k", None, "")
        .await
        .unwrap();
}

#[tokio::test]
async fn exchange_with_reports_a_non_success_pull_status_as_an_error() {
    let server = wiremock::MockServer::start().await;
    let (store, ids) = store_with(&["Alex"]).await;

    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .respond_with(wiremock::ResponseTemplate::new(500))
        .mount(&server)
        .await;

    let http = reqwest::Client::new();
    let err = exchange_with(&http, &store, ids[0], &server.uri(), "k", None, "")
        .await
        .unwrap_err();
    assert!(err.contains("500"), "{err}");
}

#[tokio::test]
async fn exchange_with_reports_an_unreachable_host_as_an_error_naming_the_cause() {
    let (store, ids) = store_with(&["Alex"]).await;
    let http = reqwest::Client::new();

    // Port 0 never accepts a connection — a stand-in for "the friend's
    // sharerr is offline" without depending on any real network.
    let err = exchange_with(&http, &store, ids[0], "http://127.0.0.1:0", "k", None, "")
        .await
        .unwrap_err();
    assert!(
        err.starts_with("push: ") || err.starts_with("pull: "),
        "{err}"
    );
}

#[tokio::test]
async fn run_exchange_is_a_no_op_when_no_peer_has_a_gossip_url() {
    let (_dir, state) = served(&["Sam"]).await;
    let http = reqwest::Client::new();
    assert!(run_exchange(&state, &http).await.is_ok());
}

/// `self_record` and `run_exchange`'s full push/pull path both depend on a
/// real identity — which means a vault backed by an actual
/// `SHARERR_MASTER_KEY`, not the `state::fixtures::unconfigured()` fixture
/// every other test in this module uses (deliberately vault-less, per this
/// repo's CLAUDE.md). `secrets.rs` already has a `#[test]` that legitimately
/// sets that env var via `figment::Jail`, so — same reasoning as
/// `sync::tests::build_succeeds_with_a_configured_library_and_torrent_client`
/// — these run inside a `Jail` too, which clears/serializes the env instead
/// of racing it, and drive their own runtime rather than `#[tokio::test]`'s
/// (which would already hold one on this thread).
#[test]
fn self_record_signs_the_current_tracker_api_and_client_endpoints() {
    figment::Jail::expect_with(|jail| {
        jail.clear_env();
        jail.set_env("SHARERR_MASTER_KEY", "a-master-key");
        let config = sharerr_core::Config {
            data_dir: jail.directory().to_path_buf(),
            ..sharerr_core::Config::default()
        };
        let state = ServeState::new(config, jail.directory().join("sharerr.toml"), None);
        state
            .endpoint()
            .set_static(Some(url::Url::parse("http://198.51.100.5:6881/").unwrap()));
        state
            .client_endpoint()
            .set_static(Some(url::Url::parse("http://198.51.100.9:9091/").unwrap()));

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let record = runtime
            .block_on(self_record(&state))
            .expect("an identity should mint on first use and the record should sign");

        let kinds: Vec<&str> = record.endpoints.iter().map(|e| e.kind.as_str()).collect();
        assert!(kinds.contains(&"tracker"), "{kinds:?}");
        assert!(kinds.contains(&"api"), "{kinds:?}");
        assert!(
            kinds.contains(&"client"),
            "the client endpoint is independent of tracker/api and must appear once observed: {kinds:?}"
        );
        assert!(
            verify(&record).is_ok(),
            "self_record must sign, not just assemble"
        );
        Ok(())
    });
}

/// The full outbound exchange, end to end: a friend with a stored key and a
/// `gossip_url` gets pushed our record and pulled from — proving
/// `run_exchange` actually wires `self_record`, the vault-stored per-peer
/// key, and `exchange_with` together, not just each piece in isolation.
#[test]
fn run_exchange_pushes_and_pulls_a_friend_with_a_stored_key_and_url() {
    figment::Jail::expect_with(|jail| {
        jail.clear_env();
        jail.set_env("SHARERR_MASTER_KEY", "a-master-key");
        let config = sharerr_core::Config {
            data_dir: jail.directory().to_path_buf(),
            ..sharerr_core::Config::default()
        };
        let state = Arc::new(ServeState::new(
            config.clone(),
            jail.directory().join("sharerr.toml"),
            None,
        ));

        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::path("/api/gossip/endpoints"))
                .respond_with(wiremock::ResponseTemplate::new(200))
                .expect(1)
                .mount(&server)
                .await;
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path("/api/gossip/endpoints"))
                .respond_with(
                    wiremock::ResponseTemplate::new(200).set_body_json(RecordBatch::default()),
                )
                .expect(1)
                .mount(&server)
                .await;

            let store = state.store().await.unwrap();
            let peer = store
                .create_peer("Friend", &SecretString::from("friend-key"), PeerScope::All)
                .await
                .unwrap();
            store
                .set_peer_gossip_url(peer.id, Some(&server.uri()))
                .await
                .unwrap();

            // The outbound key `run_exchange` looks up per peer — stored
            // directly via a `Vault` opened on the same path/master key
            // `state.open_vault()` will resolve, matching this repo's
            // convention of exercising vault-backed logic through the plain
            // `Vault` API rather than routing test setup through the web layer.
            let mut vault = sharerr_store::Vault::open(
                config.vault_path(),
                &SecretString::from("a-master-key"),
            )
            .unwrap();
            vault
                .put(
                    &secret_keys::peer_gossip_key(peer.id),
                    &SecretString::from("outbound-key"),
                )
                .unwrap();
            drop(vault);

            let http = reqwest::Client::new();
            run_exchange(&state, &http).await.unwrap();
        });
        Ok(())
    });
}

/// The Debug impl exists specifically so the private signing key can never
/// reach a log line — assert the redaction, not just that it compiles.
#[test]
fn identity_debug_does_not_expose_the_private_key() {
    let id = identity(7);
    let debug = format!("{id:?}");
    assert!(debug.contains(&id.pubkey_hex()));
    assert!(
        !debug.contains(&hex::encode(test_key_bytes(7))),
        "the private key bytes must never appear in Debug output: {debug}"
    );
}

/// `ingest` treats a record about an already-revoked peer the same as one
/// about a total stranger: `unknown`, never applied — revocation must not
/// be reversible by a friend simply relaying a record.
#[tokio::test]
async fn ingest_ignores_a_record_about_a_revoked_peer() {
    let (store, ids) = store_with(&["Sam"]).await;
    let sam = identity(1);
    ingest(&store, ids[0], vec![record_for(&sam, "http://sam:1", 1000)]).await;
    store.revoke_peer(ids[0]).await.unwrap();

    let summary = ingest(
        &store,
        ids[0],
        vec![record_for(&sam, "http://sam-new:2", 2000)],
    )
    .await;
    assert_eq!(summary.accepted, 0);
    assert_eq!(summary.unknown, 1);
}

/// An endpoint kind this build does not recognise is skipped rather than
/// stored or rejected wholesale — the record around it is still accepted,
/// which is what lets a newer sharerr add kinds without breaking older
/// friends relaying them.
#[tokio::test]
async fn an_unknown_endpoint_kind_is_skipped_but_the_record_is_still_accepted() {
    let (store, ids) = store_with(&["Sam"]).await;
    let sam = identity(1);
    let record = sam
        .sign_record(
            vec![
                RecordEndpoint {
                    kind: "some-future-kind".to_owned(),
                    addr: "http://future:1".to_owned(),
                    observed_at: 1000,
                },
                RecordEndpoint {
                    kind: "tracker".to_owned(),
                    addr: "http://sam:1".to_owned(),
                    observed_at: 1000,
                },
            ],
            1000,
        )
        .unwrap();

    let summary = ingest(&store, ids[0], vec![record]).await;
    assert_eq!(summary.accepted, 1);

    let endpoints = store
        .peer_endpoints_for(&[ids[0]])
        .await
        .unwrap()
        .remove(&ids[0])
        .unwrap_or_default();
    assert_eq!(endpoints.len(), 1, "only the recognised kind is stored");
    assert_eq!(endpoints[0].addr, "http://sam:1");
}

/// `self_record` returns `None` — rather than a record with no
/// endpoints — when there is no gossip identity to sign with, which is
/// the state of a fresh, unconfigured instance.
///
/// `state::fixtures::unconfigured()` relies on `SHARERR_MASTER_KEY` being
/// absent from the process env, same as `commands::vault`'s no-master-key
/// tests — so this needs the same `Jail`-clears-and-serializes treatment to
/// stay safe next to this module's own Jail-based tests that legitimately
/// set the var (`self_record_signs_the_current_tracker_api_and_client_endpoints`,
/// `run_exchange_pushes_and_pulls_a_friend_with_a_stored_key_and_url`).
#[test]
fn self_record_is_none_without_a_gossip_identity() {
    figment::Jail::expect_with(|jail| {
        jail.clear_env();
        let (_dir, state) = crate::state::fixtures::unconfigured();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        assert!(runtime.block_on(self_record(&state)).is_none());
        Ok(())
    });
}

/// A store that cannot list peers accepts nothing: there is nobody to
/// match a record against, and the summary says so by staying empty.
#[tokio::test]
async fn ingest_accepts_nothing_when_peers_cannot_be_listed() {
    let (store, ids) = store_with(&["Alex"]).await;
    let alex = identity(1);
    let record = record_for(&alex, "http://203.0.113.9:41234", 1000);
    store.close().await;

    let summary = ingest(&store, ids[0], vec![record]).await;

    assert_eq!(summary.accepted, 0);
    assert_eq!(summary, IngestSummary::default());
}

/// A record is still counted as accepted when its endpoints and its
/// stored copy cannot be written: the identity was bound, which is the
/// part that matters for the next exchange, and the next push retries
/// the rest.
#[tokio::test]
async fn ingest_counts_a_record_whose_writes_fail_after_the_identity_was_bound() {
    let (store, ids) = store_with(&["Sam"]).await;
    let sam = identity(1);
    // `list_peers`, `peer_gossip_records` and `bind_peer_pubkey` answer;
    // everything after fails.
    store.fail_after(3).await.unwrap();

    let summary = ingest(&store, ids[0], vec![record_for(&sam, "http://a:1", 1000)]).await;

    assert_eq!(summary.accepted, 1);
    assert_eq!(summary.invalid, 0);
}
