#![allow(clippy::unwrap_used, clippy::expect_used, clippy::result_large_err)]

use super::*;
use crate::state::fixtures::{unconfigured, unloadable};

/// `Frontend` always lands on the main listener; `Tracker` follows the
/// dedicated tracker listener when there is one, and falls back to the
/// main listener — which still carries the tracker's own routes — when
/// there is not.
#[test]
fn the_tracker_mount_falls_back_to_frontend_without_a_dedicated_listener() {
    use sharerr_core::config::LighthouseMount;

    let dedicated: SocketAddr = "0.0.0.0:9000".parse().unwrap();

    assert!(lighthouse_belongs_on_frontend(
        LighthouseMount::Frontend,
        None
    ));
    assert!(lighthouse_belongs_on_frontend(
        LighthouseMount::Frontend,
        Some(dedicated)
    ));
    assert!(lighthouse_belongs_on_frontend(
        LighthouseMount::Tracker,
        None
    ));
    assert!(!lighthouse_belongs_on_frontend(
        LighthouseMount::Tracker,
        Some(dedicated)
    ));
}

/// The regression that matters most: an unconfigured instance must still look
/// alive, or the orchestrator restarts the container the operator is trying to
/// type a password into. `health`'s lack of state is what enforces that, so this
/// mostly guards the signature.
#[tokio::test]
async fn health_is_unconditional() {
    assert_eq!(health().await, "ok");
}

#[tokio::test]
async fn ready_reports_the_config_error_before_anything_else() {
    let (_dir, state) = unloadable();

    let (status, body) = ready(State(state)).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(body.starts_with("configuration invalid:"), "got {body:?}");
    assert!(body.contains("taag"), "got {body:?}");
}

/// The refresh nudge is reachable to gluetun's up-command (loopback, docker
/// neighbours) and to nothing on the internet side of the tunnel — the
/// endpoint takes only `target`, but an open one would let strangers drive
/// the poll timer.
#[tokio::test]
async fn the_gluetun_refresh_nudge_is_private_only() {
    let (_dir, state) = unconfigured();
    let no_target = Query(GluetunQuery::default());

    let private = ConnectInfo(std::net::SocketAddr::from(([127, 0, 0, 1], 40000)));
    let (status, _) = gluetun_refresh(State(Arc::clone(&state)), private, no_target.clone()).await;
    assert_eq!(status, StatusCode::OK);

    let public = ConnectInfo(std::net::SocketAddr::from(([203, 0, 113, 9], 40000)));
    let (status, _) = gluetun_refresh(State(state), public, no_target).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

/// `?target=client` must nudge the *second* poller, not the first — the
/// whole reason the query parameter exists.
#[tokio::test]
async fn a_client_target_nudges_the_client_poller_only() {
    let (_dir, state) = unconfigured();
    let private = ConnectInfo(std::net::SocketAddr::from(([127, 0, 0, 1], 40000)));

    let tracker_waiter = {
        let state = Arc::clone(&state);
        tokio::spawn(async move {
            state
                .endpoint_refresh_requested(GluetunTarget::Tracker)
                .await;
        })
    };
    let client_waiter = {
        let state = Arc::clone(&state);
        tokio::spawn(async move {
            state
                .endpoint_refresh_requested(GluetunTarget::Client)
                .await;
        })
    };
    tokio::task::yield_now().await;

    let query = Query(GluetunQuery {
        target: Some("client".to_owned()),
    });
    gluetun_refresh(State(Arc::clone(&state)), private, query).await;

    tokio::time::timeout(Duration::from_secs(5), client_waiter)
        .await
        .expect("the client poller must be nudged")
        .expect("must not panic");
    assert!(
        !tracker_waiter.is_finished(),
        "the tracker poller must not be nudged by a client-targeted refresh"
    );
    tracker_waiter.abort();
}

/// Mirrors `the_gluetun_refresh_nudge_is_private_only`: the down hook sits
/// behind the same private-address check, since it is reachable to the same
/// callers (gluetun's down-command, a docker neighbour) and to nothing else.
#[tokio::test]
async fn the_gluetun_down_hook_is_private_only() {
    let (_dir, state) = unconfigured();
    let no_target = Query(GluetunQuery::default());

    let public = ConnectInfo(std::net::SocketAddr::from(([203, 0, 113, 9], 40000)));
    let (status, _) = gluetun_down(State(Arc::clone(&state)), public, no_target.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let private = ConnectInfo(std::net::SocketAddr::from(([127, 0, 0, 1], 40000)));
    let (status, _) = gluetun_down(State(state), private, no_target).await;
    assert_eq!(status, StatusCode::OK);
}

/// The whole point of `/gluetun/down`: a port gluetun says is dead must not
/// linger as `resolve`'s fallback (see [`crate::gluetun::GluetunClient::resolve_base`]),
/// so the dynamic history has to be gone, not just re-nudged.
#[tokio::test]
async fn the_gluetun_down_hook_forgets_the_dynamic_observation() {
    let (_dir, state) = unconfigured();
    let endpoint = state.endpoint_for(GluetunTarget::Tracker);
    endpoint.observe("http://10.0.0.5:51413".parse().unwrap());
    assert!(
        endpoint.last_observed().is_some(),
        "setup: must have observed something"
    );

    let private = ConnectInfo(std::net::SocketAddr::from(([127, 0, 0, 1], 40000)));
    gluetun_down(
        State(Arc::clone(&state)),
        private,
        Query(GluetunQuery::default()),
    )
    .await;

    assert!(
        state
            .endpoint_for(GluetunTarget::Tracker)
            .last_observed()
            .is_none(),
        "the dynamic observation must be forgotten, not merely refreshed"
    );
}

/// `?target=client` must forget and nudge the *client* poller's endpoint,
/// leaving the tracker's own dynamic history untouched.
#[tokio::test]
async fn a_client_target_only_forgets_the_client_endpoint() {
    let (_dir, state) = unconfigured();
    state
        .endpoint_for(GluetunTarget::Tracker)
        .observe("http://10.0.0.5:51413".parse().unwrap());
    state
        .endpoint_for(GluetunTarget::Client)
        .observe("http://10.0.0.6:51414".parse().unwrap());

    let private = ConnectInfo(std::net::SocketAddr::from(([127, 0, 0, 1], 40000)));
    let query = Query(GluetunQuery {
        target: Some("client".to_owned()),
    });
    gluetun_down(State(Arc::clone(&state)), private, query).await;

    assert!(
        state
            .endpoint_for(GluetunTarget::Client)
            .last_observed()
            .is_none(),
        "the client endpoint must have forgotten its observation"
    );
    assert!(
        state
            .endpoint_for(GluetunTarget::Tracker)
            .last_observed()
            .is_some(),
        "the tracker endpoint must be untouched by a client-targeted call"
    );
}

#[tokio::test]
async fn ready_reports_503_and_names_what_is_missing() {
    let (_dir, state) = unconfigured();
    state.ensure_ready().await;

    let (status, body) = ready(State(state)).await;

    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    // The whole point of the body is to name the thing to go and fix.
    let reason = body
        .strip_prefix("not configured: ")
        .unwrap_or_else(|| panic!("unexpected body: {body}"));
    assert!(!reason.trim().is_empty(), "no reason given");
}

/// The success arm, previously untested: once a syncer has actually built
/// and the database answers, `/ready` must say so rather than staying on
/// whichever earlier branch got exercised elsewhere.
#[tokio::test]
async fn ready_reports_ok_once_the_syncer_is_built_and_the_database_answers() {
    let (_dir, state) = crate::state::fixtures::ready().await;

    let (status, body) = ready(State(state)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, "ready");
}

/// The one failure `/ready` distinguishes from a configuration problem: the
/// syncer built fine, but the database itself stopped answering. Forcing
/// this by closing the pool out from under a live `Syncer` is the only way
/// to reach it — a config or credential problem never gets this far.
#[tokio::test]
async fn ready_reports_503_when_the_database_stops_answering() {
    let (_dir, state) = crate::state::fixtures::ready().await;
    let syncer = state
        .syncer()
        .await
        .expect("setup: the fixture's syncer must be present");
    syncer.store().close().await;

    let (status, body) = ready(State(state)).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body, "database unavailable");
}

/// The wiring the backoff fix actually depends on: `background` itself
/// must record a failed pass, not just the `ServeState` methods it calls
/// in isolation. The fixture's syncer has no library source, so its one
/// pass fails immediately with "no library source could be scanned"
/// rather than needing a live service to fail against.
#[tokio::test]
async fn a_failed_pass_backs_off_the_next_attempt() {
    let (_dir, state) = crate::state::fixtures::ready().await;
    let interval = Duration::from_secs(state.config().await.sync.effective_interval_secs());
    assert_eq!(
        state.sync_retry_delay(interval),
        interval,
        "setup: no failures recorded yet"
    );

    drive_background_until(&state, Duration::from_secs(5), || {
        state.sync_retry_delay(interval) < interval
    })
    .await;

    assert!(
        state.sync_retry_delay(interval) < interval,
        "a failed pass must shorten the next attempt's wait"
    );
}

/// Run `background` until `done` holds or `window` passes.
///
/// `background` never returns and its future is not `Send` (a `tracing`
/// macro holds a non-`Send` value across an `.await` upstream in
/// `ensure_ready`), so it is raced on the current task via `select!`,
/// the way `run` drives it, rather than spawned. The other arm polls for
/// the effect rather than yielding a fixed number of times, which gets
/// flaky under a loaded test binary; `window` is only reached when the
/// wiring is broken or nothing is expected to happen.
async fn drive_background_until(
    state: &Arc<ServeState>,
    window: Duration,
    done: impl Fn() -> bool,
) {
    let _ = tokio::time::timeout(window, async {
        tokio::select! {
            () = background(Arc::clone(state)) => {}
            () = async {
                while !done() {
                    tokio::task::yield_now().await;
                }
            } => {}
        }
    })
    .await;
}

/// `background` with periodic sync off for `window`; whether a pass ran
/// shows as a recorded failure.
async fn pass_ran_with_sync_disabled(request: bool, window: Duration) -> bool {
    // `fixtures::ready`'s syncer with `[sync] enabled = false`, built in
    // place: `replace_config` would drop the syncer, and no master key is
    // here to rebuild it.
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config {
        data_dir: dir.path().to_path_buf(),
        ..Config::default()
    };
    config.sync.enabled = false;
    let state = crate::state::fixtures::ready_state(config, &dir, Vec::new()).await;
    let interval = Duration::from_secs(state.config().await.sync.effective_interval_secs());
    if request {
        state.request_pass();
    }
    drive_background_until(&state, window, || {
        state.sync_retry_delay(interval) < interval
    })
    .await;
    state.sync_retry_delay(interval) < interval
}

#[tokio::test]
async fn a_requested_pass_runs_with_periodic_sync_disabled() {
    assert!(pass_ran_with_sync_disabled(true, Duration::from_secs(5)).await);
}

/// The other half: with nothing requested, the loop runs nothing.
#[tokio::test]
async fn periodic_sync_disabled_runs_no_pass_unrequested() {
    assert!(!pass_ran_with_sync_disabled(false, Duration::from_millis(300)).await);
}

fn arr_event(body: &str) -> axum::body::Bytes {
    axum::body::Bytes::from(body.to_owned())
}

#[tokio::test]
async fn the_arr_webhook_requests_a_pass_from_a_private_address_only() {
    let (_dir, state) = unconfigured();
    let private = ConnectInfo(SocketAddr::from(([172, 18, 0, 5], 40000)));
    let public = ConnectInfo(SocketAddr::from(([203, 0, 113, 9], 40000)));

    let (status, _) = arr_webhook(
        State(Arc::clone(&state)),
        public,
        arr_event(r#"{"eventType":"Download"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(!state.take_pass_request());

    let (status, body) = arr_webhook(
        State(Arc::clone(&state)),
        private,
        arr_event(r#"{"eventType":"Download","series":{"id":1}}"#),
    )
    .await;
    assert_eq!((status, body), (StatusCode::OK, "sync requested"));
    assert!(state.take_pass_request());
}

/// Saving the connection in the *arr app sends `Test`, which must succeed
/// without running a pass; a body that is not JSON at all still asks for
/// one, since only the address is trusted.
#[tokio::test]
async fn the_arr_webhook_answers_a_test_event_without_a_pass() {
    let (_dir, state) = unconfigured();
    let private = ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40000)));

    let (status, body) = arr_webhook(
        State(Arc::clone(&state)),
        private,
        arr_event(r#"{"eventType":"Test"}"#),
    )
    .await;
    assert_eq!((status, body), (StatusCode::OK, "test received"));
    assert!(!state.take_pass_request());

    let (status, _) = arr_webhook(State(Arc::clone(&state)), private, arr_event("")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(state.take_pass_request());
}

/// What bounds the webhook's parse of an unauthenticated body: axum's default
/// body limit refuses an oversized one before the handler runs, and
/// serde_json's recursion limit refuses a deeply nested one, which then reads
/// as any other body that is not JSON.
#[tokio::test]
async fn the_arr_webhook_bounds_the_body_it_parses() {
    use tower::ServiceExt as _;

    let post = async |state: &Arc<ServeState>, body: Vec<u8>| {
        let private = ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40000)));
        let request = axum::http::Request::post("/hooks/arr")
            .extension(private)
            .body(axum::body::Body::from(body))
            .unwrap();
        let (router, _) = ops_router().split_for_parts();
        let response = router
            .with_state(Arc::clone(state))
            .oneshot(request)
            .await
            .unwrap();
        response.status()
    };

    let (_dir, state) = unconfigured();
    let oversized = vec![b' '; 2 * 1024 * 1024 + 1];
    assert_eq!(post(&state, oversized).await, StatusCode::PAYLOAD_TOO_LARGE);
    assert!(!state.take_pass_request());

    let nested = format!(r#"{{"eventType":"Test","x":{}"#, "[".repeat(100_000));
    assert_eq!(post(&state, nested.into_bytes()).await, StatusCode::OK);
    assert!(state.take_pass_request());
}

/// The digest notifications `background` fires on a successful pass —
/// tested directly against a synthetic report rather than by driving a
/// real share through a syncer, which `notify::send`'s own tests already
/// cover for the trigger-gating and payload shape.
#[test]
fn notify_sync_report_digests_added_and_failed_into_two_notifications() {
    figment::Jail::expect_with(|jail| {
        jail.set_env("SHARERR_MASTER_KEY", "a-master-key");
        let dir = jail.directory().to_path_buf();
        let config = Config {
            data_dir: dir.clone(),
            ..Config::default()
        };
        let state = Arc::new(ServeState::new(config, dir.join("sharerr.toml"), None));

        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .respond_with(wiremock::ResponseTemplate::new(200))
                .expect(2)
                .mount(&server)
                .await;

            let mut vault = state.open_vault().await.unwrap();
            vault
                .put(
                    sharerr_core::config::secret_keys::NOTIFICATIONS_WEBHOOK_URL,
                    &secrecy::SecretString::from(server.uri()),
                )
                .unwrap();
            drop(vault);

            notify_sync_report(
                &state,
                &crate::sync::SyncReport {
                    added: 3,
                    failed: 1,
                    ..Default::default()
                },
                &mut Notified::default(),
            )
            .await;
            // The mock's `expect(2)` — one for ItemsShared, one for
            // ItemFailed — is checked on drop.
        });
        Ok(())
    });
}

/// The all-zero pass most sync runs actually are — nothing added, nothing
/// failed — must not notify at all.
#[tokio::test]
async fn notify_sync_report_is_silent_on_an_unchanged_pass() {
    let (_dir, state) = crate::state::fixtures::unconfigured();
    // No master key, so a webhook lookup would fail anyway — this proves
    // the counts gate it before that, not incidentally.
    notify_sync_report(
        &state,
        &crate::sync::SyncReport::default(),
        &mut Notified::default(),
    )
    .await;
}

/// The library-unreadable trigger is deduped on its reason: the same
/// broken path across three passes is one notification, a changed reason
/// is a second, and a clean pass resets so a later breakage speaks again.
#[test]
fn notify_sync_report_reports_an_unreadable_library_once_per_reason() {
    figment::Jail::expect_with(|jail| {
        jail.set_env("SHARERR_MASTER_KEY", "a-master-key");
        let dir = jail.directory().to_path_buf();
        let config = Config {
            data_dir: dir.clone(),
            ..Config::default()
        };
        let state = Arc::new(ServeState::new(config, dir.join("sharerr.toml"), None));

        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::body_partial_json(serde_json::json!({
                    "event": "library path unreadable"
                })))
                .respond_with(wiremock::ResponseTemplate::new(200))
                .expect(3)
                .mount(&server)
                .await;

            let mut vault = state.open_vault().await.unwrap();
            vault
                .put(
                    sharerr_core::config::secret_keys::NOTIFICATIONS_WEBHOOK_URL,
                    &secrecy::SecretString::from(server.uri()),
                )
                .unwrap();
            drop(vault);

            let broken = |reason: &str| crate::sync::SyncReport {
                library_unreadable: Some(reason.to_owned()),
                ..Default::default()
            };
            let mut notified = Notified::default();
            // Same reason three times: one notification.
            for _ in 0..3 {
                notify_sync_report(&state, &broken("permission denied"), &mut notified).await;
            }
            assert_eq!(notified.library.as_deref(), Some("permission denied"));
            // A different reason: a second.
            notify_sync_report(&state, &broken("no such directory"), &mut notified).await;
            // Clean pass resets; the original reason then fires a third time.
            notify_sync_report(&state, &crate::sync::SyncReport::default(), &mut notified).await;
            assert!(notified.library.is_none());
            notify_sync_report(&state, &broken("permission denied"), &mut notified).await;
        });
        Ok(())
    });
}

fn flagged(hash: &str) -> crate::sync::Flagged {
    crate::sync::Flagged {
        hash: hash.to_owned(),
        title: format!("Title.{hash}"),
    }
}

#[test]
fn a_digest_names_only_what_is_new_and_forgets_what_recovered() {
    let (a, b) = (flagged("a"), flagged("b"));
    let mut seen = HashSet::new();

    let first = fresh(&mut seen, &[(&a, "stopped")]).unwrap();
    assert_eq!(first, "1 torrent(s): Title.a (stopped)");
    assert_eq!(fresh(&mut seen, &[(&a, "stopped")]), None, "repeated");

    let second = fresh(&mut seen, &[(&a, "stopped"), (&b, "gone")]).unwrap();
    assert_eq!(second, "1 torrent(s): Title.b (gone)");

    // `a` recovers for a pass, then stops again: it speaks again.
    assert_eq!(fresh(&mut seen, &[(&b, "gone")]), None);
    assert!(fresh(&mut seen, &[(&a, "stopped"), (&b, "gone")]).is_some());
}

#[test]
fn a_long_digest_sums_up_past_the_named_few() {
    let many: Vec<_> = (0..8).map(|n| flagged(&n.to_string())).collect();
    let pairs: Vec<_> = many.iter().map(|f| (f, "stopped")).collect();
    let message = fresh(&mut HashSet::new(), &pairs).unwrap();
    assert!(
        message.starts_with("8 torrent(s): Title.0 (stopped)"),
        "{message}"
    );
    assert!(message.ends_with("and 3 more"), "{message}");
}

/// The pass reports a stopped torrent on every pass it stays stopped;
/// the webhook hears about it once, under its own trigger.
#[test]
fn a_stopped_torrent_notifies_once_while_it_stays_stopped() {
    figment::Jail::expect_with(|jail| {
        jail.set_env("SHARERR_MASTER_KEY", "a-master-key");
        let dir = jail.directory().to_path_buf();
        let config = Config {
            data_dir: dir.clone(),
            ..Config::default()
        };
        let state = Arc::new(ServeState::new(config, dir.join("sharerr.toml"), None));

        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::body_partial_json(serde_json::json!({
                    "event": "torrent stopped or removed"
                })))
                .respond_with(wiremock::ResponseTemplate::new(200))
                .expect(1)
                .mount(&server)
                .await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::body_partial_json(serde_json::json!({
                    "event": "shared file changed"
                })))
                .respond_with(wiremock::ResponseTemplate::new(200))
                .expect(1)
                .mount(&server)
                .await;

            let mut vault = state.open_vault().await.unwrap();
            vault
                .put(
                    sharerr_core::config::secret_keys::NOTIFICATIONS_WEBHOOK_URL,
                    &secrecy::SecretString::from(server.uri()),
                )
                .unwrap();
            drop(vault);

            let report = crate::sync::SyncReport {
                stopped: vec![flagged("a")],
                changed: vec![flagged("b")],
                ..Default::default()
            };
            let mut notified = Notified::default();
            for _ in 0..3 {
                notify_sync_report(&state, &report, &mut notified).await;
            }
        });
        Ok(())
    });
}

/// `run`'s startup sequence — building the router, binding listeners, and
/// logging why (or whether) reconciliation is running — was previously
/// only exercised indirectly, by `tests/cli.rs`'s subprocess suite, and
/// only with that suite's one default, single-listener, lighthouse-off
/// configuration. This drives it with a config-load failure and no
/// dedicated tracker listener, which additionally means `tracker_serve`
/// takes its "nothing to serve" arm rather than the one below binding an
/// actual listener.
///
/// `run` never returns and its future is not `Send` (the same `tracing`
/// macro issue that affects `background` propagates up through it), so it
/// is raced via `select!` against a real sleep long enough for startup to
/// finish and the final `select!` inside `run` to be reached — at which
/// point this drops it there rather than waiting on it forever.
#[tokio::test]
async fn run_logs_the_config_error_with_no_dedicated_tracker_listener() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        data_dir: dir.path().to_path_buf(),
        server: sharerr_core::config::ServerConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            ..Default::default()
        },
        ..Config::default()
    };
    let path = dir.path().join("sharerr.toml");

    tokio::select! {
        result = run(&config, &path, Some("bad field".to_owned())) => {
            panic!("run must not return on its own: {result:?}");
        }
        () = tokio::time::sleep(Duration::from_millis(300)) => {}
    }
}

/// The other half: a dedicated tracker listener actually gets bound and
/// served, and a disabled sync logs the other startup branch — mutually
/// exclusive with the config-error branch the previous test covers.
#[tokio::test]
async fn run_serves_a_dedicated_tracker_listener_with_sync_disabled() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        data_dir: dir.path().to_path_buf(),
        server: sharerr_core::config::ServerConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            ..Default::default()
        },
        tracker: sharerr_core::config::TrackerConfig {
            bind: Some("127.0.0.1:0".parse().unwrap()),
            ..Config::default().tracker
        },
        sync: sharerr_core::config::SyncConfig {
            enabled: false,
            ..Config::default().sync
        },
        ..Config::default()
    };
    let path = dir.path().join("sharerr.toml");

    tokio::select! {
        result = run(&config, &path, None) => {
            panic!("run must not return on its own: {result:?}");
        }
        () = tokio::time::sleep(Duration::from_millis(300)) => {}
    }
}

/// The mirror of `a_failed_pass_backs_off_the_next_attempt`: a pass that
/// actually succeeds must clear a backoff a prior failure built up, not
/// merely avoid growing it further. `ready`'s deliberately sourceless
/// syncer can never reach `background`'s success arm — this fixture's one
/// (empty) library source lets a pass complete instead of bailing.
#[tokio::test]
async fn a_successful_pass_clears_the_backoff() {
    let (_dir, state) = crate::state::fixtures::ready_with_source().await;
    let interval = Duration::from_secs(state.config().await.sync.effective_interval_secs());
    state.note_sync_failure();
    assert!(
        state.sync_retry_delay(interval) < interval,
        "setup: a failure must be recorded first"
    );

    drive_background_until(&state, Duration::from_secs(5), || {
        state.sync_retry_delay(interval) >= interval
    })
    .await;

    assert_eq!(
        state.sync_retry_delay(interval),
        interval,
        "a successful pass must clear the backoff"
    );
}

// ------------------------------------------------- import_peers()

fn peer_import(label: &str) -> sharerr_core::config::PeerImport {
    sharerr_core::config::PeerImport {
        label: label.to_owned(),
        ..Default::default()
    }
}

fn write_peers_toml(dir: &tempfile::TempDir, body: &str) -> std::path::PathBuf {
    let path = dir.path().join("sharerr.toml");
    std::fs::write(&path, body).unwrap();
    path
}

/// A `ServeState` carrying a pending `[[peers]]` block, both on disk (for
/// `strip_peers_block` to open and rewrite) and in the `Config` `state`
/// was built from (what `import_peers` actually reads) — the same shape
/// `serve::run` sees once `settings::load_or_recover` has parsed a real
/// `sharerr.toml` containing the same block. Keep the returned `TempDir`
/// alive for as long as `state` is in use, same as every other fixture
/// here.
fn state_with_pending_peers(
    peers: Vec<sharerr_core::config::PeerImport>,
) -> (tempfile::TempDir, ServeState) {
    let dir = tempfile::tempdir().unwrap();
    // Content is a placeholder for `strip_peers_block` to find and
    // remove; the peers that actually get processed are `config.peers`.
    let path = write_peers_toml(&dir, "data_dir = \"/data\"\n\n[[peers]]\nlabel = \"Sam\"\n");
    let config = Config {
        data_dir: dir.path().to_path_buf(),
        peers,
        ..Config::default()
    };
    let state = ServeState::new(config, path, None);
    (dir, state)
}

#[tokio::test]
async fn an_empty_peers_slice_touches_nothing() {
    let (_dir, state) = unconfigured();
    // No `[[peers]]` at all — must not even try to open the store, let
    // alone write a file that was never created.
    import_peers(&state).await;
    assert!(!state.config_path().exists());
}

/// The common restore case: label, scope, a last-known address, and a
/// gossip URL — nothing that needs the vault.
#[tokio::test]
async fn peers_with_no_gossip_key_import_without_touching_the_vault() {
    let (_dir, state) = state_with_pending_peers(vec![sharerr_core::config::PeerImport {
        label: "Sam".to_owned(),
        scope: "tv".to_owned(),
        max_size_bytes: Some(1024),
        max_height: Some(720),
        last_addr: Some("203.0.113.5:51413".to_owned()),
        gossip_url: Some("https://sam.example/sharerr".to_owned()),
        gossip_key: None,
    }]);

    import_peers(&state).await;

    let store = state.store().await.unwrap();
    let listed = store.list_peers().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].label, "Sam");
    assert_eq!(listed[0].scope, sharerr_store::PeerScope::Tv);
    assert_eq!(listed[0].max_size_bytes, Some(1024), "a restore keeps caps");
    assert_eq!(listed[0].max_height, Some(720));
    assert_eq!(
        listed[0].gossip_url.as_deref(),
        Some("https://sam.example/sharerr")
    );

    let endpoints = store
        .peer_endpoints_for(&[listed[0].id])
        .await
        .unwrap()
        .remove(&listed[0].id)
        .unwrap_or_default();
    assert_eq!(endpoints.len(), 1);
    assert_eq!(endpoints[0].addr, "203.0.113.5:51413");
    assert_eq!(
        endpoints[0].via,
        sharerr_store::ObservedVia::Restored,
        "seeded from a bootstrap block, not an actual sighting"
    );

    let text = std::fs::read_to_string(state.config_path()).unwrap();
    assert!(
        !text.contains("[[peers]]"),
        "block must be stripped from the file: {text}"
    );
    assert!(
        state.config().await.peers.is_empty(),
        "and from the live config this instance is already running on"
    );
}

/// `import_one_peer` no longer parses (or fails to parse) a gossip URL
/// itself — it delegates to `Store::set_peer_gossip_url`, the same
/// validation `web::peers::set_gossip` uses. A hand-typed `[[peers]]`
/// block with a malformed URL must be rejected the same way a bad value
/// in the settings form is, not stored raw.
#[tokio::test]
async fn a_malformed_gossip_url_is_rejected_rather_than_stored_raw() {
    let (_dir, state) = state_with_pending_peers(vec![sharerr_core::config::PeerImport {
        gossip_url: Some("not a url".to_owned()),
        ..peer_import("Sam")
    }]);

    import_peers(&state).await;

    let store = state.store().await.unwrap();
    let listed = store.list_peers().await.unwrap();
    assert_eq!(listed.len(), 1, "the peer itself is still created");
    assert_eq!(listed[0].gossip_url, None, "but the bad URL is not stored");
}

/// `strip_peers_block` must validate the document it is about to write,
/// not just parse it as TOML — `clear_peers` never touches a field
/// elsewhere in the file, so a `sharerr.toml` `Config` would reject on
/// its own (`deny_unknown_fields`, here) must still block the strip
/// rather than being written unchecked.
#[tokio::test]
async fn strip_peers_block_refuses_to_write_a_document_config_would_reject() {
    let (_dir, state) = state_with_pending_peers(vec![peer_import("Sam")]);
    // `bogus_field` has to land *before* `[[peers]]` — TOML would
    // otherwise read it as a field of the peers table itself, and
    // `clear_peers` would carry it away along with everything else in
    // that array, proving nothing about top-level validation.
    std::fs::write(
        state.config_path(),
        "data_dir = \"/data\"\nbogus_field = true\n\n[[peers]]\nlabel = \"Sam\"\n",
    )
    .unwrap();

    import_peers(&state).await;

    let stored_text = std::fs::read_to_string(state.config_path()).unwrap();
    assert!(
        stored_text.contains("[[peers]]"),
        "an invalid document must not be written, even just to remove the peers \
             block: {stored_text}"
    );
}

/// The gate that stops a partial import from losing a credential:
/// without an openable vault, a `gossip_key` cannot be written anywhere,
/// so nothing must be created and the block must survive to retry.
///
/// `master_key_from_env` reads the real process environment with no
/// injection point, so this — like any test asserting a vault-closed
/// outcome — must run inside `Jail` with `clear_env()`, exactly as if it
/// needed a var *set*: otherwise a concurrent `Jail` test elsewhere in
/// this binary that legitimately sets `SHARERR_MASTER_KEY` can make the
/// vault open here too, flipping this test's outcome. See `CLAUDE.md`'s
/// testing-tiers section.
#[test]
fn a_gossip_key_with_no_openable_vault_imports_nothing_and_keeps_the_block() {
    figment::Jail::expect_with(|jail| {
        jail.clear_env();
        let peers = vec![sharerr_core::config::PeerImport {
            label: "Sam".to_owned(),
            gossip_key: Some("sam-issued-us-this".to_owned()),
            ..Default::default()
        }];
        let config = Config {
            data_dir: jail.directory().to_path_buf(),
            peers,
            ..Config::default()
        };
        let path = jail.directory().join("sharerr.toml");
        std::fs::write(
            &path,
            "data_dir = \"/data\"\n\n[[peers]]\nlabel = \"Sam\"\ngossip_key = \"sam-issued-us-this\"\n",
        )
        .unwrap();
        let state = ServeState::new(config, path.clone(), None);

        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            import_peers(&state).await;

            let store = state.store().await.unwrap();
            assert!(
                store.list_peers().await.unwrap().is_empty(),
                "no vault, no import — nothing must be half-created"
            );
            assert!(
                !state.config().await.peers.is_empty(),
                "the live config must still carry the block too, to retry from"
            );
        });

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("[[peers]]"),
            "the block must survive to retry once the vault is reachable: {text}"
        );
        Ok(())
    });
}

/// A label already used by an earlier entry in the same block (most
/// plausibly a previous, interrupted attempt at this exact block) is
/// skipped, not fatal to the rest — and the block is still stripped,
/// since leaving it in place would only repeat the same skip forever.
#[tokio::test]
async fn a_duplicate_label_is_skipped_but_the_rest_still_import() {
    let (_dir, state) = state_with_pending_peers(vec![
        peer_import("Sam"),
        peer_import("Sam"),
        peer_import("Alex"),
    ]);

    import_peers(&state).await;

    let store = state.store().await.unwrap();
    let listed = store.list_peers().await.unwrap();
    assert_eq!(
        listed.len(),
        2,
        "the duplicate label must be skipped, not both created"
    );
    let labels: std::collections::BTreeSet<&str> =
        listed.iter().map(|peer| peer.label.as_str()).collect();
    assert!(labels.contains("Sam"));
    assert!(labels.contains("Alex"));

    let text = std::fs::read_to_string(state.config_path()).unwrap();
    assert!(
        !text.contains("[[peers]]"),
        "block must still be stripped: {text}"
    );
}

/// Without a store there is nowhere to write a peer at all — the whole
/// import must abort, leaving the block untouched to retry.
#[tokio::test]
async fn a_store_that_cannot_open_leaves_the_block_untouched() {
    let dir = tempfile::tempdir().unwrap();
    // A directory where `Store::open` expects to open a file — the same
    // trick `state::fixtures::store_unopenable` uses, kept local here
    // rather than that fixture itself because this test also needs
    // `peers` populated, which the shared fixture does not parameterize.
    std::fs::create_dir(dir.path().join("sharerr.db")).unwrap();
    let config = Config {
        data_dir: dir.path().to_path_buf(),
        peers: vec![peer_import("Sam")],
        ..Config::default()
    };
    let path = write_peers_toml(&dir, "data_dir = \"/data\"\n\n[[peers]]\nlabel = \"Sam\"\n");
    let state = ServeState::new(config, path.clone(), None);

    import_peers(&state).await;

    let text = std::fs::read_to_string(&path).unwrap();
    assert!(
        text.contains("[[peers]]"),
        "must survive when the store cannot open: {text}"
    );
}

/// The one path that actually reaches the vault: a real `SHARERR_MASTER_KEY`,
/// via `Jail` per this repo's rule for vault-backed tests.
#[test]
fn a_gossip_key_is_written_to_the_vault_and_the_block_is_stripped() {
    figment::Jail::expect_with(|jail| {
        jail.set_env("SHARERR_MASTER_KEY", "a-master-key");
        let peers = vec![sharerr_core::config::PeerImport {
            label: "Sam".to_owned(),
            gossip_key: Some("sam-issued-us-this".to_owned()),
            ..Default::default()
        }];
        let config = Config {
            data_dir: jail.directory().to_path_buf(),
            peers,
            ..Config::default()
        };
        let path = jail.directory().join("sharerr.toml");
        std::fs::write(
            &path,
            "data_dir = \"/data\"\n\n[[peers]]\nlabel = \"Sam\"\ngossip_key = \"sam-issued-us-this\"\n",
        )
        .unwrap();
        let state = ServeState::new(config, path.clone(), None);

        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            import_peers(&state).await;

            let store = state.store().await.unwrap();
            let listed = store.list_peers().await.unwrap();
            assert_eq!(listed.len(), 1);
            let peer_id = listed[0].id;

            let vault = state.open_vault().await.unwrap();
            let stored = vault
                .get(&sharerr_core::config::secret_keys::peer_gossip_key(peer_id))
                .unwrap();
            assert_eq!(
                stored.map(|secret| {
                    use secrecy::ExposeSecret;
                    secret.expose_secret().to_owned()
                }),
                Some("sam-issued-us-this".to_owned())
            );
            assert!(
                state.config().await.peers.is_empty(),
                "drained peers must be cleared from the live config too"
            );
        });

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            !text.contains("[[peers]]"),
            "block must be stripped: {text}"
        );
        Ok(())
    });
}
