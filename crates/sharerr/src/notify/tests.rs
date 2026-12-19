#![allow(clippy::unwrap_used, clippy::expect_used, clippy::result_large_err)]

use super::*;

#[tokio::test]
async fn the_same_staleness_is_reported_once() {
    let mut notified = QuietNotified::new();

    assert!(should_notify(&mut notified, 1, 1_000));
    assert!(!should_notify(&mut notified, 1, 1_000), "must not repeat");
}

/// A peer who was seen again and then went quiet a second time is worth a
/// fresh notification — the point of keying on `last_seen_at` rather than a
/// bare "already notified" flag.
#[tokio::test]
async fn a_later_staleness_notifies_again() {
    let mut notified = QuietNotified::new();

    assert!(should_notify(&mut notified, 1, 1_000));
    assert!(should_notify(&mut notified, 1, 2_000));
}

#[tokio::test]
async fn different_peers_are_independent() {
    let mut notified = QuietNotified::new();

    assert!(should_notify(&mut notified, 1, 1_000));
    assert!(should_notify(&mut notified, 2, 1_000));
}

// ------------------------------------------------------------ Webhook
//
// Built by hand against a wiremock server rather than through `webhook()`
// — that function opens the vault, which cannot in this suite (see
// CLAUDE.md). `Webhook`'s fields are private but this module's own tests
// can still construct one directly, which is exactly the "test the
// store-backed logic with the secret already resolved" pattern
// `checks::check_client` already uses for the same reason.

fn webhook_to(server: &wiremock::MockServer, kind: NotifyKind) -> Webhook {
    Webhook {
        url: sharerr_testkit::mock::base_url(server),
        kind,
        client: reqwest::Client::new(),
    }
}

#[tokio::test]
async fn a_generic_webhook_posts_event_and_message_as_json() {
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::body_json(serde_json::json!({
            "event": "sync failed",
            "message": "could not reach qBittorrent"
        })))
        .respond_with(wiremock::ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    webhook_to(&server, NotifyKind::Generic)
        .post("sync failed", "could not reach qBittorrent")
        .await;
}

#[tokio::test]
async fn a_discord_webhook_folds_event_and_message_into_one_content_field() {
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::body_json(serde_json::json!({
            "content": "**sharerr** — peer gone quiet\nSam has not been seen since 2 day(s) ago"
        })))
        .respond_with(wiremock::ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    webhook_to(&server, NotifyKind::Discord)
        .post(
            "peer gone quiet",
            "Sam has not been seen since 2 day(s) ago",
        )
        .await;
}

#[tokio::test]
async fn an_apprise_webhook_sends_a_title_and_body() {
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::body_json(serde_json::json!({
            "title": "sharerr — sync failed",
            "body": "could not reach qBittorrent"
        })))
        .respond_with(wiremock::ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    webhook_to(&server, NotifyKind::Apprise)
        .post("sync failed", "could not reach qBittorrent")
        .await;
}

/// A [`webhook_to`] whose stored URL has `path_and_query` on the server.
fn webhook_at(server: &wiremock::MockServer, path_and_query: &str, kind: NotifyKind) -> Webhook {
    Webhook {
        url: url::Url::parse(&format!("{}{path_and_query}", server.uri())).unwrap(),
        ..webhook_to(server, kind)
    }
}

#[tokio::test]
async fn an_ntfy_webhook_posts_to_the_server_root_naming_the_topic() {
    use wiremock::matchers::{body_json, method, path, query_param};

    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(method("POST"))
        .and(path("/"))
        .and(query_param("auth", "tk"))
        .and(body_json(serde_json::json!({
            "topic": "sharerr-alerts",
            "title": "sharerr — sync failed",
            "message": "could not reach qBittorrent"
        })))
        .respond_with(wiremock::ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    webhook_at(&server, "/sharerr-alerts?auth=tk", NotifyKind::Ntfy)
        .post("sync failed", "could not reach qBittorrent")
        .await;
}

#[test]
fn an_ntfy_url_without_a_topic_is_refused() {
    let webhook = Webhook {
        url: url::Url::parse("https://ntfy.sh/").unwrap(),
        kind: NotifyKind::Ntfy,
        client: reqwest::Client::new(),
    };
    assert!(webhook.request("sync failed", "x").is_err());
}

#[tokio::test]
async fn a_gotify_webhook_posts_title_and_message_to_the_stored_url() {
    use wiremock::matchers::{body_json, method, path, query_param};

    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(method("POST"))
        .and(path("/message"))
        .and(query_param("token", "app"))
        .and(body_json(serde_json::json!({
            "title": "sharerr — sync failed",
            "message": "could not reach qBittorrent"
        })))
        .respond_with(wiremock::ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    webhook_at(&server, "/message?token=app", NotifyKind::Gotify)
        .post("sync failed", "could not reach qBittorrent")
        .await;
}

#[tokio::test]
async fn a_telegram_webhook_moves_the_chat_id_into_the_body() {
    use wiremock::matchers::{body_json, method, path};

    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(method("POST"))
        .and(path("/bot123:abc/sendMessage"))
        .and(body_json(serde_json::json!({
            "chat_id": "-10042",
            "text": "sharerr — sync failed\ncould not reach qBittorrent"
        })))
        .respond_with(wiremock::ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    let webhook = webhook_at(
        &server,
        "/bot123:abc/sendMessage?chat_id=-10042",
        NotifyKind::Telegram,
    );
    let (url, _) = webhook.request("sync failed", "x").unwrap();
    assert_eq!(url.query(), None);
    webhook
        .post("sync failed", "could not reach qBittorrent")
        .await;
}

#[tokio::test]
async fn a_pushover_webhook_moves_both_keys_into_the_body() {
    use wiremock::matchers::{body_json, method, path};

    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(method("POST"))
        .and(path("/1/messages.json"))
        .and(body_json(serde_json::json!({
            "token": "app",
            "user": "me",
            "title": "sharerr — sync failed",
            "message": "could not reach qBittorrent"
        })))
        .respond_with(wiremock::ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    webhook_at(
        &server,
        "/1/messages.json?token=app&user=me",
        NotifyKind::Pushover,
    )
    .post("sync failed", "could not reach qBittorrent")
    .await;
}

#[tokio::test]
async fn a_pushover_url_missing_a_key_sends_nothing() {
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::any())
        .respond_with(wiremock::ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;

    let webhook = webhook_at(&server, "/1/messages.json?token=app", NotifyKind::Pushover);
    assert_eq!(
        webhook.request("sync failed", "x").unwrap_err(),
        "the URL has no user= parameter"
    );
    webhook.post("sync failed", "x").await;
}

#[test]
fn take_params_keeps_every_other_query_parameter() {
    let url = url::Url::parse("https://example.test/p?a=1&chat_id=7&b=2").unwrap();
    let (stripped, taken) = take_params(&url, &["chat_id"]).unwrap();
    assert_eq!(stripped.as_str(), "https://example.test/p?a=1&b=2");
    assert_eq!(taken["chat_id"], "7");
}

/// `post` must never panic or propagate an error outward — a notification
/// is best-effort, and a webhook responding with a server error is no
/// different from any other unreachable side channel.
#[tokio::test]
async fn a_failing_webhook_is_swallowed_rather_than_panicking() {
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(wiremock::ResponseTemplate::new(500))
        .mount(&server)
        .await;

    webhook_to(&server, NotifyKind::Generic)
        .post("sync failed", "whatever")
        .await;
}

#[tokio::test]
async fn posting_to_nothing_listening_does_not_panic() {
    let webhook = Webhook {
        url: sharerr_testkit::net::closed_url(),
        kind: NotifyKind::Generic,
        client: reqwest::Client::new(),
    };

    webhook.post("sync failed", "whatever").await;
}

// ---------------------------------------------------- webhook() resolution
//
// `webhook()` opens a real vault, which this suite otherwise avoids (see
// CLAUDE.md). `figment::Jail` scopes and serializes `SHARERR_MASTER_KEY`
// to one closure at a time, the same pattern `secrets.rs` and
// `web/mod.rs` already use, which makes exercising `webhook()` itself
// (rather than only its "vault will not open" fallback) safe here.

fn state_with_a_stored_webhook_url(jail: &mut figment::Jail, url: &str) -> Arc<ServeState> {
    jail.set_env("SHARERR_MASTER_KEY", "a-master-key");
    let dir = jail.directory().to_path_buf();
    let config = sharerr_core::Config {
        data_dir: dir.clone(),
        ..sharerr_core::Config::default()
    };
    let state = Arc::new(ServeState::new(config, dir.join("sharerr.toml"), None));

    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let mut vault = state.open_vault().await.unwrap();
        vault
            .put(
                secret_keys::NOTIFICATIONS_WEBHOOK_URL,
                &secrecy::SecretString::from(url.to_owned()),
            )
            .unwrap();
    });
    state
}

#[test]
fn webhook_resolves_the_url_and_kind_from_a_real_vault_secret() {
    figment::Jail::expect_with(|jail| {
        let state = state_with_a_stored_webhook_url(jail, "https://hooks.example/abc");

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let resolved = runtime.block_on(webhook(&state)).expect("must resolve");
        assert_eq!(resolved.url.as_str(), "https://hooks.example/abc");
        assert_eq!(resolved.kind, NotifyKind::Generic);
        Ok(())
    });
}

#[test]
fn webhook_with_an_unparseable_stored_url_is_treated_as_unconfigured() {
    figment::Jail::expect_with(|jail| {
        let state = state_with_a_stored_webhook_url(jail, "not a url at all");

        let runtime = tokio::runtime::Runtime::new().unwrap();
        assert!(runtime.block_on(webhook(&state)).is_none());
        Ok(())
    });
}

#[test]
fn send_delivers_through_a_vault_configured_webhook() {
    figment::Jail::expect_with(|jail| {
        jail.set_env("SHARERR_MASTER_KEY", "a-master-key");
        let dir = jail.directory().to_path_buf();
        let config = sharerr_core::Config {
            data_dir: dir.clone(),
            ..sharerr_core::Config::default()
        };
        let state = Arc::new(ServeState::new(config, dir.join("sharerr.toml"), None));

        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .respond_with(wiremock::ResponseTemplate::new(200))
                .expect(1)
                .mount(&server)
                .await;

            let mut vault = state.open_vault().await.unwrap();
            vault
                .put(
                    secret_keys::NOTIFICATIONS_WEBHOOK_URL,
                    &secrecy::SecretString::from(server.uri()),
                )
                .unwrap();
            drop(vault);

            send(
                &state,
                NotificationTrigger::SyncFailed,
                "could not reach qBittorrent",
            )
            .await;
        });
        Ok(())
    });
}

/// The settings page's test button: one POST regardless of the trigger
/// list (none is ticked here), and the answer in words.
#[test]
fn send_test_posts_whatever_the_triggers_say_and_reports_the_status() {
    figment::Jail::expect_with(|jail| {
        jail.set_env("SHARERR_MASTER_KEY", "a-master-key");
        let dir = jail.directory().to_path_buf();
        let mut config = sharerr_core::Config {
            data_dir: dir.clone(),
            ..sharerr_core::Config::default()
        };
        config.notifications.triggers.clear();
        let state = Arc::new(ServeState::new(config, dir.join("sharerr.toml"), None));

        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::body_json(serde_json::json!({
                    "event": "test",
                    "message": "A test notification from the Settings page."
                })))
                .respond_with(wiremock::ResponseTemplate::new(204))
                .expect(1)
                .mount(&server)
                .await;

            let mut vault = state.open_vault().await.unwrap();
            vault
                .put(
                    secret_keys::NOTIFICATIONS_WEBHOOK_URL,
                    &secrecy::SecretString::from(server.uri()),
                )
                .unwrap();
            drop(vault);

            let outcome = send_test(&state).await.expect("the POST was accepted");
            assert!(outcome.contains("204"), "{outcome}");

            server.reset().await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .respond_with(wiremock::ResponseTemplate::new(401))
                .mount(&server)
                .await;
            let outcome = send_test(&state)
                .await
                .expect_err("a rejection is reported");
            assert!(outcome.contains("401"), "{outcome}");
        });
        Ok(())
    });
}

#[test]
fn send_test_with_no_stored_url_says_to_save_one() {
    figment::Jail::expect_with(|jail| {
        jail.set_env("SHARERR_MASTER_KEY", "a-master-key");
        let dir = jail.directory().to_path_buf();
        let config = sharerr_core::Config {
            data_dir: dir.clone(),
            ..sharerr_core::Config::default()
        };
        let state = Arc::new(ServeState::new(config, dir.join("sharerr.toml"), None));
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let reason = runtime
            .block_on(send_test(&state))
            .expect_err("nothing stored");
        assert!(reason.contains("Save one first"), "{reason}");
        Ok(())
    });
}

/// `Jail` with the key cleared, per CLAUDE.md: a bare test asserting on the
/// vault failing to open races the Jail tests above.
#[test]
fn send_test_without_a_master_key_names_the_vault() {
    figment::Jail::expect_with(|jail| {
        jail.clear_env();
        let (_dir, state) = crate::state::fixtures::unconfigured();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let reason = runtime.block_on(send_test(&state)).expect_err("no vault");
        assert!(reason.contains("vault"), "{reason}");
        Ok(())
    });
}

#[test]
fn send_uses_the_triggers_label_as_the_event_text() {
    figment::Jail::expect_with(|jail| {
        jail.set_env("SHARERR_MASTER_KEY", "a-master-key");
        let dir = jail.directory().to_path_buf();
        let config = sharerr_core::Config {
            data_dir: dir.clone(),
            ..sharerr_core::Config::default()
        };
        let state = Arc::new(ServeState::new(config, dir.join("sharerr.toml"), None));

        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::body_json(serde_json::json!({
                    "event": "friend revoked",
                    "message": "revoked friend #7's key"
                })))
                .respond_with(wiremock::ResponseTemplate::new(200))
                .expect(1)
                .mount(&server)
                .await;

            let mut vault = state.open_vault().await.unwrap();
            vault
                .put(
                    secret_keys::NOTIFICATIONS_WEBHOOK_URL,
                    &secrecy::SecretString::from(server.uri()),
                )
                .unwrap();
            drop(vault);

            send(
                &state,
                NotificationTrigger::PeerRevoked,
                "revoked friend #7's key",
            )
            .await;
        });
        Ok(())
    });
}

#[test]
fn send_does_nothing_when_the_trigger_is_disabled() {
    figment::Jail::expect_with(|jail| {
        jail.set_env("SHARERR_MASTER_KEY", "a-master-key");
        let dir = jail.directory().to_path_buf();
        let config = sharerr_core::Config {
            data_dir: dir.clone(),
            notifications: sharerr_core::config::NotificationsConfig {
                // Every trigger but the one under test — proves `send` checks
                // the specific trigger, not merely "is anything enabled".
                triggers: sharerr_core::config::NotificationTrigger::ALL
                    .iter()
                    .copied()
                    .filter(|t| *t != NotificationTrigger::EndpointRotated)
                    .collect(),
                ..Default::default()
            },
            ..sharerr_core::Config::default()
        };
        let state = Arc::new(ServeState::new(config, dir.join("sharerr.toml"), None));

        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let server = wiremock::MockServer::start().await;
            // No `.expect(1)` — any request at all fails the test via the
            // server's own drop-time verification of zero-or-more, so the
            // absence of a mount at all would also pass; mount one anyway so
            // a regression shows as a real assertion failure, not a hang.
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .respond_with(wiremock::ResponseTemplate::new(200))
                .expect(0)
                .mount(&server)
                .await;

            let mut vault = state.open_vault().await.unwrap();
            vault
                .put(
                    secret_keys::NOTIFICATIONS_WEBHOOK_URL,
                    &secrecy::SecretString::from(server.uri()),
                )
                .unwrap();
            drop(vault);

            send(
                &state,
                NotificationTrigger::EndpointRotated,
                "advertised endpoint is now 203.0.113.5:51413",
            )
            .await;
        });
        Ok(())
    });
}

// -------------------------------------------------- check_quiet_peers, live

#[test]
fn check_quiet_peers_notifies_a_stale_peer_once_then_dedupes() {
    figment::Jail::expect_with(|jail| {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .respond_with(wiremock::ResponseTemplate::new(200))
                .expect(1)
                .mount(&server)
                .await;

            jail.set_env("SHARERR_MASTER_KEY", "a-master-key");
            let dir = jail.directory().to_path_buf();
            let config = sharerr_core::Config {
                data_dir: dir.clone(),
                notifications: sharerr_core::config::NotificationsConfig {
                    // A 1-second threshold, cleared with a short sleep
                    // below — there is no store API to backdate
                    // `last_seen_at` directly, only `touch_peer` (always
                    // "now"), so time is left to actually pass instead.
                    peer_quiet_secs: 1,
                    ..Default::default()
                },
                ..sharerr_core::Config::default()
            };
            let state = Arc::new(ServeState::new(config, dir.join("sharerr.toml"), None));

            let mut vault = state.open_vault().await.unwrap();
            vault
                .put(
                    secret_keys::NOTIFICATIONS_WEBHOOK_URL,
                    &secrecy::SecretString::from(server.uri()),
                )
                .unwrap();
            drop(vault);

            let store = state.store().await.unwrap();
            let peer = store
                .create_peer(
                    "Sam",
                    &secrecy::SecretString::from("sam-key"),
                    sharerr_store::PeerScope::All,
                )
                .await
                .unwrap();
            store.touch_peer(peer.id, peer.last_seen_at).await.unwrap();
            tokio::time::sleep(Duration::from_millis(1500)).await;

            let mut notified = QuietNotified::new();
            check_quiet_peers(&state, &mut notified).await.unwrap();
            // A second pass finds the same staleness and must not notify
            // again — the mock's `expect(1)` above enforces this.
            check_quiet_peers(&state, &mut notified).await.unwrap();
        });
        Ok(())
    });
}

// ------------------------------------------------------- send / quiet loop

#[tokio::test]
async fn send_with_no_webhook_configured_returns_without_erroring() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    // No master key is set, so `webhook()` cannot open the vault — the
    // same "not configured" outcome an operator who never set one sees.
    send(&serve, NotificationTrigger::SyncFailed, "whatever").await;
}

#[tokio::test]
async fn check_quiet_peers_with_the_threshold_off_never_touches_the_vault_or_store() {
    let (dir, _serve) = crate::state::fixtures::unconfigured();
    let config = sharerr_core::Config {
        data_dir: dir.path().to_path_buf(),
        notifications: sharerr_core::config::NotificationsConfig {
            peer_quiet_secs: 0,
            ..Default::default()
        },
        ..Default::default()
    };
    let state = Arc::new(ServeState::new(
        config,
        dir.path().join("sharerr.toml"),
        None,
    ));

    // `0` turns the check off entirely — see `NotificationsConfig::peer_quiet_secs`.
    // No database exists at this data_dir; a store touch here would fail.
    assert_eq!(
        check_quiet_peers(&state, &mut QuietNotified::new()).await,
        Ok(())
    );
}

// ------------------------------------------------------- first contact

#[test]
fn first_contact_message_says_how_the_friend_showed_up() {
    assert_eq!(
        first_contact_message("Sam", sharerr_store::EndpointKind::Api),
        "Sam fetched the feed for the first time"
    );
    assert_eq!(
        first_contact_message("Sam", sharerr_store::EndpointKind::Client),
        "Sam announced to the tracker for the first time"
    );
}

#[test]
fn peer_first_contact_notifies_with_the_peers_label() {
    figment::Jail::expect_with(|jail| {
        jail.set_env("SHARERR_MASTER_KEY", "a-master-key");
        let dir = jail.directory().to_path_buf();
        let config = sharerr_core::Config {
            data_dir: dir.clone(),
            ..sharerr_core::Config::default()
        };
        let state = Arc::new(ServeState::new(config, dir.join("sharerr.toml"), None));

        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::body_json(serde_json::json!({
                    "event": "friend made first contact",
                    "message": "Sam fetched the feed for the first time"
                })))
                .respond_with(wiremock::ResponseTemplate::new(200))
                .expect(1)
                .mount(&server)
                .await;

            let mut vault = state.open_vault().await.unwrap();
            vault
                .put(
                    secret_keys::NOTIFICATIONS_WEBHOOK_URL,
                    &secrecy::SecretString::from(server.uri()),
                )
                .unwrap();
            drop(vault);

            let store = state.store().await.unwrap();
            let sam = store
                .create_peer(
                    "Sam",
                    &secrecy::SecretString::from("sam-key"),
                    sharerr_store::PeerScope::All,
                )
                .await
                .unwrap();

            peer_first_contact(&state, &store, sam.id, sharerr_store::EndpointKind::Api).await;
        });
        Ok(())
    });
}

#[tokio::test]
async fn peer_first_contact_with_no_webhook_is_a_no_op_even_for_an_unknown_peer() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    let store = sharerr_store::Store::open_in_memory().await.unwrap();
    peer_first_contact(&serve, &store, 42, sharerr_store::EndpointKind::Client).await;
}

// ------------------------------------------------------- reachability

#[test]
fn reach_watch_notifies_only_on_the_fall_from_reachable() {
    use crate::checks::ReachOutcome;
    let base = url::Url::parse("http://203.0.113.5:8478/").unwrap();
    let mut watch = ReachWatch::default();

    // Never confirmed reachable (a router that refuses hairpinning): silent.
    assert!(
        watch
            .observe(Some(&base), &ReachOutcome::Refused("refused".into()))
            .is_none()
    );
    assert!(
        watch
            .observe(Some(&base), &ReachOutcome::Reachable)
            .is_none()
    );
    // Confirmed, then gone: exactly one message.
    let message = watch
        .observe(Some(&base), &ReachOutcome::TimedOut)
        .expect("the fall must notify");
    assert_eq!(
        message,
        "http://203.0.113.5:8478/ stopped accepting connections (timed out)"
    );
    // Still gone: no repeat until it has been reachable again.
    assert!(
        watch
            .observe(Some(&base), &ReachOutcome::TimedOut)
            .is_none()
    );
    assert!(
        watch
            .observe(Some(&base), &ReachOutcome::Reachable)
            .is_none()
    );
    assert!(
        watch
            .observe(Some(&base), &ReachOutcome::Refused("nope".into()))
            .is_some()
    );
}

#[test]
fn reach_watch_words_a_lost_or_unusable_address() {
    use crate::checks::ReachOutcome;
    let mut watch = ReachWatch::default();
    watch.observe(None, &ReachOutcome::Reachable);
    assert_eq!(
        watch.observe(None, &ReachOutcome::NotConfigured).unwrap(),
        "the advertised tracker address is no longer configured"
    );
    watch.observe(None, &ReachOutcome::Reachable);
    assert_eq!(
        watch
            .observe(None, &ReachOutcome::Unusable("no host".into()))
            .unwrap(),
        "the advertised tracker address became unusable (no host)"
    );
}

// ---------------------------------------------------------- heartbeat

#[tokio::test]
async fn a_heartbeat_is_a_bare_get_to_the_stored_url() {
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/api/push/abc"))
        .and(wiremock::matchers::query_param("status", "up"))
        .respond_with(wiremock::ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    let url = url::Url::parse(&format!(
        "{}/api/push/abc?status=up&msg=OK&ping=",
        server.uri()
    ))
    .unwrap();
    push_heartbeat(&reqwest::Client::new(), &url).await;
}

#[tokio::test]
async fn a_failing_heartbeat_is_swallowed() {
    let port = sharerr_testkit::net::closed_port();
    let url = url::Url::parse(&format!("http://127.0.0.1:{port}/push")).unwrap();
    push_heartbeat(&reqwest::Client::new(), &url).await;
}

#[test]
fn heartbeat_target_resolves_the_stored_push_url() {
    figment::Jail::expect_with(|jail| {
        jail.set_env("SHARERR_MASTER_KEY", "a-master-key");
        let dir = jail.directory().to_path_buf();
        let config = sharerr_core::Config {
            data_dir: dir.clone(),
            ..sharerr_core::Config::default()
        };
        let state = Arc::new(ServeState::new(config, dir.join("sharerr.toml"), None));

        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            assert!(
                heartbeat_target(&state).await.is_none(),
                "nothing stored yet"
            );

            let mut vault = state.open_vault().await.unwrap();
            vault
                .put(
                    secret_keys::NOTIFICATIONS_HEARTBEAT_URL,
                    &secrecy::SecretString::from("https://kuma.example/api/push/abc?status=up"),
                )
                .unwrap();
            drop(vault);

            // Written behind the cache: the absent answer stands until a settings
            // save (or `vault set` followed by a restart) drops the vault caches.
            assert!(
                heartbeat_target(&state).await.is_none(),
                "the cached absence is what a sender sees"
            );
            state.invalidate("credentials changed").await;

            let (url, _) = heartbeat_target(&state).await.expect("must resolve");
            assert_eq!(url.path(), "/api/push/abc");
        });
        Ok(())
    });
}

#[tokio::test]
async fn an_unconfigured_instance_is_not_ready_to_heartbeat() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    assert!(!is_ready(&serve).await);
    assert!(heartbeat_target(&serve).await.is_none());
}

#[tokio::test]
async fn check_quiet_peers_with_no_webhook_configured_is_a_silent_no_op() {
    let (dir, _serve) = crate::state::fixtures::unconfigured();
    let config = sharerr_core::Config {
        data_dir: dir.path().to_path_buf(),
        notifications: sharerr_core::config::NotificationsConfig {
            peer_quiet_secs: 3600,
            ..Default::default()
        },
        ..Default::default()
    };
    let state = Arc::new(ServeState::new(
        config,
        dir.path().join("sharerr.toml"),
        None,
    ));

    // No master key, so `webhook()` finds nothing to send through and this
    // returns before ever touching the (nonexistent) database either.
    assert_eq!(
        check_quiet_peers(&state, &mut QuietNotified::new()).await,
        Ok(())
    );
}

/// A peer the store can no longer describe is still announced, under
/// its id: the sighting happened whether or not the label can be read.
#[test]
fn peer_first_contact_falls_back_to_the_peers_id_when_the_store_fails() {
    figment::Jail::expect_with(|jail| {
        jail.set_env("SHARERR_MASTER_KEY", "a-master-key");
        let dir = jail.directory().to_path_buf();
        let config = sharerr_core::Config {
            data_dir: dir.clone(),
            ..sharerr_core::Config::default()
        };
        let state = Arc::new(ServeState::new(config, dir.join("sharerr.toml"), None));

        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::body_json(serde_json::json!({
                    "event": "friend made first contact",
                    "message": "friend #42 announced to the tracker for the first time"
                })))
                .respond_with(wiremock::ResponseTemplate::new(200))
                .expect(1)
                .mount(&server)
                .await;

            let mut vault = state.open_vault().await.unwrap();
            vault
                .put(
                    secret_keys::NOTIFICATIONS_WEBHOOK_URL,
                    &secrecy::SecretString::from(server.uri()),
                )
                .unwrap();
            drop(vault);

            let store = state.store().await.unwrap();
            store.close().await;

            peer_first_contact(&state, &store, 42, sharerr_store::EndpointKind::Client).await;
        });
        Ok(())
    });
}
