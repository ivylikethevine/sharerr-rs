#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use axum::http::{HeaderValue, Request};
use sharerr_testkit::secrets::fresh_password;

fn loopback() -> std::net::IpAddr {
    std::net::IpAddr::from([127, 0, 0, 1])
}

#[tokio::test]
async fn a_burst_past_the_limit_is_refused() {
    let throttle = Throttle::new(3, Duration::from_secs(60));
    let ip = loopback();

    for attempt in 0..3 {
        assert!(
            throttle.check(ip).await.is_ok(),
            "attempt {attempt} should still be within budget"
        );
    }
    assert!(
        throttle.check(ip).await.is_err(),
        "the 4th attempt inside one window must be refused"
    );
}

#[tokio::test]
async fn a_different_source_address_has_its_own_budget() {
    let throttle = Throttle::new(1, Duration::from_secs(60));
    let a = loopback();
    let b = std::net::IpAddr::from([127, 0, 0, 2]);

    assert!(throttle.check(a).await.is_ok());
    assert!(
        throttle.check(a).await.is_err(),
        "a's single-attempt budget is spent"
    );
    assert!(
        throttle.check(b).await.is_ok(),
        "b must not be affected by a's flood"
    );
}

#[tokio::test]
async fn the_window_resets_once_it_elapses() {
    let throttle = Throttle::new(1, Duration::from_secs(60));
    let ip = loopback();

    assert!(throttle.check(ip).await.is_ok());
    assert!(throttle.check(ip).await.is_err());

    // Age the bucket past its window rather than sleeping for real — the
    // same trick `an_idle_session_expires` below uses for `Sessions`.
    if let Some(bucket) = throttle.inner.write().await.get_mut(&ip) {
        bucket.window_started = Instant::now() - throttle.window - Duration::from_secs(1);
    }

    assert!(
        throttle.check(ip).await.is_ok(),
        "a new window must grant a fresh budget"
    );
}

#[tokio::test]
async fn a_refused_attempt_reports_how_long_until_the_window_resets() {
    let throttle = Throttle::new(1, Duration::from_secs(60));
    let ip = loopback();
    throttle.check(ip).await.unwrap();

    let retry_after = throttle.check(ip).await.unwrap_err();
    assert!(
        retry_after <= Duration::from_secs(60) && !retry_after.is_zero(),
        "{retry_after:?}"
    );
}

#[tokio::test]
async fn a_session_round_trips_and_can_be_revoked() {
    let sessions = Sessions::default();
    let token = sessions.create("operator").await.unwrap();

    assert_eq!(sessions.touch(&token).await.as_deref(), Some("operator"));
    sessions.remove(&token).await;
    assert!(sessions.touch(&token).await.is_none());
}

/// Two sign-ins can wait on a code at once, and a finished one cannot be
/// finished again.
#[tokio::test]
async fn a_pending_sign_in_survives_another_and_ends_when_finished() {
    let sessions = Sessions::default();
    let first = sessions.begin_second_factor("operator").await.unwrap();
    let second = sessions.begin_second_factor("operator").await.unwrap();
    assert_eq!(
        sessions.pending_user(&first).await.as_deref(),
        Some("operator")
    );

    sessions.finish_second_factor(&first).await;
    assert!(sessions.pending_user(&first).await.is_none());
    assert!(sessions.pending_user(&second).await.is_some());
}

#[tokio::test]
async fn an_unknown_token_is_not_a_session() {
    let sessions = Sessions::default();
    sessions.create("operator").await.unwrap();
    assert!(sessions.touch("not-a-real-token").await.is_none());
}

#[tokio::test]
async fn tokens_are_unguessable_and_never_repeat() {
    let sessions = Sessions::default();
    let a = sessions.create("operator").await.unwrap();
    let b = sessions.create("operator").await.unwrap();

    assert_ne!(a, b, "two sessions must not share a token");
    assert_eq!(a.len(), 64, "256 bits, hex encoded");
    assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
}

#[tokio::test]
async fn an_idle_session_expires() {
    let sessions = Sessions::default();
    let token = sessions.create("operator").await.unwrap();

    // Reach in and age the entry rather than sleeping for a fortnight.
    if let Some(session) = sessions.inner.write().await.get_mut(&token) {
        session.last_seen = Instant::now() - SESSION_TTL - Duration::from_secs(1);
    }

    assert!(sessions.touch(&token).await.is_none());
    assert!(
        !sessions.inner.read().await.contains_key(&token),
        "an expired session should be dropped, not merely refused"
    );
}

fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in pairs {
        let name = axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap();
        map.insert(name, HeaderValue::from_str(value).unwrap());
    }
    map
}

#[test]
fn a_same_origin_post_is_allowed() {
    assert!(
        cross_origin_refusal(&headers(&[
            ("origin", "http://box.lan:8477"),
            ("host", "box.lan:8477"),
        ]))
        .is_none()
    );
}

#[test]
fn a_cross_origin_post_is_refused() {
    let refusal = cross_origin_refusal(&headers(&[
        ("origin", "https://evil.example"),
        ("host", "box.lan:8477"),
    ]))
    .expect("a foreign origin must not be accepted");
    assert_eq!(refusal.status(), StatusCode::FORBIDDEN);
}

#[test]
fn a_request_without_an_origin_is_allowed() {
    // curl and the scripted use of these endpoints send no Origin, and an
    // attacker's page cannot suppress it — so absence is not evidence of abuse.
    assert!(cross_origin_refusal(&headers(&[("host", "box.lan:8477")])).is_none());
}

#[test]
fn a_port_mismatch_counts_as_cross_origin() {
    assert!(
        cross_origin_refusal(&headers(&[
            ("origin", "http://box.lan:9999"),
            ("host", "box.lan:8477"),
        ]))
        .is_some()
    );
}

#[test]
fn a_request_with_no_proxy_headers_is_treated_as_plain_http() {
    assert!(!arrived_over_https(&headers(&[("host", "box.lan:8477")])));
}

#[test]
fn an_x_forwarded_proto_of_https_means_the_browser_spoke_tls() {
    assert!(arrived_over_https(&headers(&[
        ("host", "sharerr.example"),
        ("x-forwarded-proto", "https"),
    ])));
}

#[test]
fn an_x_forwarded_proto_of_http_keeps_the_cookie_insecure() {
    assert!(!arrived_over_https(&headers(&[(
        "x-forwarded-proto",
        "http",
    )])));
}

#[test]
fn a_proxy_chain_is_read_from_the_hop_nearest_the_browser() {
    // Two hops: the outer one terminated TLS and spoke plain HTTP inward. The
    // browser still used HTTPS, so the cookie may carry Secure.
    assert!(arrived_over_https(&headers(&[(
        "x-forwarded-proto",
        "https, http",
    )])));
    // The mirror image is not the same claim: TLS on an inner hop only says
    // two proxies encrypted a link the browser never touched.
    assert!(!arrived_over_https(&headers(&[(
        "x-forwarded-proto",
        "http, https",
    )])));
}

#[test]
fn a_forwarded_scheme_is_matched_regardless_of_case_or_padding() {
    assert!(arrived_over_https(&headers(&[(
        "x-forwarded-proto",
        "  HTTPS  ",
    )])));
}

#[test]
fn an_rfc_7239_forwarded_header_is_read_when_there_is_no_x_forwarded_proto() {
    assert!(arrived_over_https(&headers(&[(
        "forwarded",
        "for=192.0.2.60;proto=https;by=203.0.113.43",
    )])));
    // Parameter names are case-insensitive and values may be quoted.
    assert!(arrived_over_https(&headers(&[(
        "forwarded",
        "Proto=\"HTTPS\"",
    )])));
    assert!(!arrived_over_https(&headers(&[(
        "forwarded",
        "for=192.0.2.60;proto=http",
    )])));
    // A `Forwarded` carrying no `proto` says nothing about the scheme, which
    // is not the same as saying it was HTTPS.
    assert!(!arrived_over_https(&headers(&[(
        "forwarded",
        "for=192.0.2.60"
    )])));
}

#[test]
fn x_forwarded_proto_decides_when_a_proxy_sends_both_headers() {
    // Not a vote between them: a proxy that spells out `http` is stating a
    // fact, and a second header must not promote the connection behind its
    // back.
    assert!(!arrived_over_https(&headers(&[
        ("x-forwarded-proto", "http"),
        ("forwarded", "proto=https"),
    ])));
}

#[test]
fn password_rejection_flags_mismatch_before_length() {
    assert_eq!(
        password_rejection(&fresh_password(), &fresh_password()),
        Some("Those passwords do not match.".to_owned())
    );
    assert_eq!(
        // Deliberately short and matching: the one case that must reach
        // the length check rather than the mismatch check, and a
        // generated password (see `fresh_password`) is always long
        // enough to pass it. `password_rejection` is pure string
        // validation — nothing here is ever hashed or sent anywhere —
        // but CodeQL's hard-coded-cryptographic-value query cannot tell
        // that from a value reaching a parameter named `password`.
        password_rejection("short", "short"),
        Some(format!(
            "Password must be at least {MIN_PASSWORD_LEN} characters."
        ))
    );
    let password = fresh_password();
    assert_eq!(password_rejection(&password, &password), None);
}

// A `WebState` over `state::fixtures::unconfigured()`, same as web/settings.rs's
// handler tests — a real sqlite-backed `Store` (no vault involved), so account
// creation, login, and password change all exercise the genuine store queries.
use crate::web::{body_of, location, web_state};

/// Create `operator` with a generated password on `serve`'s store, and hand the
/// password back for whichever form field needs it — the shape underneath
/// most of this module's tests.
async fn seeded_user(serve: &crate::state::ServeState) -> String {
    let password = fresh_password();
    serve
        .store()
        .await
        .unwrap()
        .create_user("operator", &SecretString::from(password.clone()))
        .await
        .unwrap();
    password
}

#[tokio::test]
async fn setup_page_renders_the_form_on_an_unclaimed_instance() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    let response = setup_page(State(web_state(serve))).await;
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn setup_page_redirects_to_login_once_claimed() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    seeded_user(&serve).await;

    let response = setup_page(State(web_state(serve))).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(location(&response), "/login");
}

#[tokio::test]
async fn setup_submit_rejects_mismatched_passwords_without_creating_an_account() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    let store = serve.store().await.unwrap();
    let state = web_state(serve);

    let response = setup_submit(
        State(state),
        CookieJar::new(),
        HeaderMap::new(),
        Form(SetupForm {
            username: "operator".to_owned(),
            password: fresh_password(),
            confirm: fresh_password(),
        }),
    )
    .await;

    assert_eq!(response.status(), StatusCode::OK);
    assert!(body_of(response).await.contains("do not match"));
    assert_eq!(store.user_count().await.unwrap(), 0);
}

#[tokio::test]
async fn setup_submit_creates_the_first_account_and_signs_in() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    let store = serve.store().await.unwrap();
    let state = web_state(serve);

    let password = fresh_password();
    let response = setup_submit(
        State(state),
        CookieJar::new(),
        HeaderMap::new(),
        setup_form(&password),
    )
    .await;

    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        location(&response),
        "/wizard",
        "a fresh instance lands on the wizard, not the status page"
    );
    assert!(
        response
            .headers()
            .get_all(axum::http::header::SET_COOKIE)
            .iter()
            .any(|c| c.to_str().unwrap().starts_with(COOKIE_NAME)),
    );
    assert_eq!(store.user_count().await.unwrap(), 1);
}

#[tokio::test]
async fn setup_submit_redirects_when_someone_else_won_the_race() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    let store = serve.store().await.unwrap();
    store
        .create_user("first", &SecretString::from(fresh_password()))
        .await
        .unwrap();
    let state = web_state(serve);

    let password = fresh_password();
    let response = setup_submit(
        State(state),
        CookieJar::new(),
        HeaderMap::new(),
        Form(SetupForm {
            username: "second".to_owned(),
            password: password.clone(),
            confirm: password,
        }),
    )
    .await;

    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(location(&response), "/login");
    assert_eq!(store.user_count().await.unwrap(), 1);
}

#[tokio::test]
async fn login_page_redirects_to_setup_on_an_unclaimed_instance() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    let response = login_page(State(web_state(serve)), CookieJar::new()).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(location(&response), "/setup");
}

#[tokio::test]
async fn login_page_renders_the_form_once_claimed() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    seeded_user(&serve).await;

    let response = login_page(State(web_state(serve)), CookieJar::new()).await;
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn login_submit_signs_in_on_a_correct_password() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    let password = seeded_user(&serve).await;

    let response = login_submit(
        State(web_state(serve)),
        CookieJar::new(),
        HeaderMap::new(),
        login_form(&password),
    )
    .await;

    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(location(&response), "/");
}

/// With two-step sign-in on, the right password grants no session yet:
/// only a pending sign-in, and the way to the code step.
#[tokio::test]
async fn login_submit_hands_over_to_the_code_step_when_two_step_is_on() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    let password = seeded_user(&serve).await;
    serve
        .store()
        .await
        .unwrap()
        .set_totp_secret("operator", Some(&crate::totp::generate_secret().unwrap()))
        .await
        .unwrap();

    let response = login_submit(
        State(web_state(serve)),
        CookieJar::new(),
        HeaderMap::new(),
        login_form(&password),
    )
    .await;

    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(location(&response), "/login/totp");
    assert!(session_set_cookie(&response).is_none(), "no session yet");
    let cookies: Vec<_> = response
        .headers()
        .get_all(axum::http::header::SET_COOKIE)
        .iter()
        .map(|v| v.to_str().unwrap().to_owned())
        .collect();
    assert!(
        cookies
            .iter()
            .any(|c| c.starts_with(PENDING_COOKIE) && c.contains("HttpOnly")),
        "{cookies:?}"
    );
}

#[tokio::test]
async fn login_submit_rejects_a_wrong_password_with_one_generic_message() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    seeded_user(&serve).await;

    let response = login_submit(
        State(web_state(serve)),
        CookieJar::new(),
        HeaderMap::new(),
        login_form(&fresh_password()),
    )
    .await;

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert!(body_of(response).await.contains("do not match"));
}

/// The `Set-Cookie` line this response writes for the session, if any.
///
/// Borrowed from the response rather than owned: every assertion below is a
/// substring check, and the error messages read better with the whole line.
fn session_set_cookie(response: &Response) -> Option<&str> {
    response
        .headers()
        .get_all(axum::http::header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .find(|value| value.starts_with(COOKIE_NAME))
}

#[tokio::test]
async fn a_sign_in_over_plain_http_leaves_the_cookie_without_secure() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    let password = seeded_user(&serve).await;

    let response = login_submit(
        State(web_state(serve)),
        CookieJar::new(),
        headers(&[("host", "box.lan:8477")]),
        login_form(&password),
    )
    .await;

    let cookie = session_set_cookie(&response).expect("a sign-in must set the session cookie");
    assert!(
        !cookie.contains("Secure"),
        "a Secure cookie on the plain-HTTP LAN is dropped by the browser, which \
             presents as a login that does nothing: {cookie}"
    );
}

#[tokio::test]
async fn a_sign_in_behind_a_tls_proxy_marks_the_cookie_secure() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    let password = seeded_user(&serve).await;

    let response = login_submit(
        State(web_state(serve)),
        CookieJar::new(),
        headers(&[("host", "sharerr.example"), ("x-forwarded-proto", "https")]),
        login_form(&password),
    )
    .await;

    let cookie = session_set_cookie(&response).expect("a sign-in must set the session cookie");
    assert!(cookie.contains("; Secure"), "{cookie}");
    assert!(cookie.contains("HttpOnly"), "{cookie}");
    assert!(cookie.contains("SameSite=Strict"), "{cookie}");
}

#[tokio::test]
async fn a_first_run_setup_behind_a_tls_proxy_marks_the_cookie_secure() {
    // The other route into `sign_in`. A first run through a proxy is how most
    // operators first meet this cookie, and it is the one sign-in that cannot
    // be repeated to correct a bad flag.
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    let state = web_state(serve);

    let password = fresh_password();
    let response = setup_submit(
        State(state),
        CookieJar::new(),
        headers(&[("forwarded", "proto=https")]),
        setup_form(&password),
    )
    .await;

    let cookie = session_set_cookie(&response).expect("setup must sign the operator in");
    assert!(cookie.contains("; Secure"), "{cookie}");
}

#[tokio::test]
async fn logout_expires_the_cookie_on_the_path_it_was_set_on() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    let state = web_state(serve);
    let token = state.sessions.create("operator").await.unwrap();

    // Assembled from a request header rather than with `.add`, because
    // `CookieJar::remove` only emits a removal for a cookie the request
    // actually carried — a jar the handler built itself would produce no
    // `Set-Cookie` at all and this test would assert on nothing.
    let sent = format!("{COOKIE_NAME}={token}");
    let jar = CookieJar::from_headers(&headers(&[("cookie", &sent)]));

    let response = logout(
        State(state.clone()),
        jar,
        headers(&[("host", "box.lan:8477")]),
    )
    .await;

    let cookie = session_set_cookie(&response).expect("logout must expire the cookie");
    assert!(
        cookie.contains("Path=/"),
        "a removal is only honoured when its Path matches the original's: {cookie}"
    );
    assert!(cookie.contains("Max-Age=0"), "{cookie}");
    assert!(!cookie.contains("Secure"), "{cookie}");
    assert!(state.sessions.touch(&token).await.is_none());
}

#[tokio::test]
async fn logout_behind_a_tls_proxy_expires_a_secure_cookie() {
    // A removal missing `Secure` cannot overwrite a cookie that has it, so the
    // scheme has to be worked out again here rather than assumed to be plain.
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    let state = web_state(serve);
    let token = state.sessions.create("operator").await.unwrap();
    let sent = format!("{COOKIE_NAME}={token}");
    let jar = CookieJar::from_headers(&headers(&[("cookie", &sent)]));

    let response = logout(
        State(state),
        jar,
        headers(&[("x-forwarded-proto", "https")]),
    )
    .await;

    let cookie = session_set_cookie(&response).expect("logout must expire the cookie");
    assert!(cookie.contains("; Secure"), "{cookie}");
    assert!(cookie.contains("Path=/"), "{cookie}");
}

#[tokio::test]
async fn logout_clears_both_the_session_and_the_cookie() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    let state = web_state(serve);
    let token = state.sessions.create("operator").await.unwrap();
    let jar = CookieJar::new().add(session_cookie(token.clone(), false));

    let response = logout(State(state.clone()), jar, HeaderMap::new()).await;

    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(location(&response), "/login");
    assert!(state.sessions.touch(&token).await.is_none());
}

#[tokio::test]
async fn change_password_without_a_session_bounces_to_login() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    // Let in by a forward-auth proxy, with no sharerr session.
    let response = change_password(
        State(web_state(serve)),
        Extension(SignedIn(None)),
        CookieJar::new(),
        Form(ChangePasswordForm {
            current_password: fresh_password(),
            new_password: fresh_password(),
            confirm_password: fresh_password(),
        }),
    )
    .await;

    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(location(&response), "/login");
}

#[tokio::test]
async fn change_password_rejects_the_wrong_current_password() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    seeded_user(&serve).await;
    let state = web_state(serve);
    let token = state.sessions.create("operator").await.unwrap();
    let jar = CookieJar::new().add(session_cookie(token, false));

    let new_password = fresh_password();
    let response = change_password(
        State(state),
        operator(),
        jar,
        Form(ChangePasswordForm {
            current_password: fresh_password(),
            new_password: new_password.clone(),
            confirm_password: new_password,
        }),
    )
    .await;

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(
        body_of(response)
            .await
            .contains("not your current password")
    );
}

#[tokio::test]
async fn change_password_succeeds_and_revokes_every_other_session() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    let current_password = seeded_user(&serve).await;
    let store = serve.store().await.unwrap();
    let state = web_state(serve);
    let current = state.sessions.create("operator").await.unwrap();
    let other = state.sessions.create("operator").await.unwrap();
    let jar = CookieJar::new().add(session_cookie(current.clone(), false));

    let new_password = fresh_password();
    let response = change_password(
        State(state.clone()),
        operator(),
        jar,
        Form(ChangePasswordForm {
            current_password,
            new_password: new_password.clone(),
            confirm_password: new_password.clone(),
        }),
    )
    .await;

    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(location(&response), "/settings?saved=account");
    assert!(
        store
            .verify_password("operator", &SecretString::from(new_password))
            .await
            .unwrap()
    );
    assert!(state.sessions.touch(&current).await.is_some());
    assert!(state.sessions.touch(&other).await.is_none());
}

#[test]
fn internal_reports_the_message_as_a_500() {
    let response = internal("something broke");
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn login_page_sends_a_signed_in_visitor_home() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    let state = web_state(serve);
    let token = state.sessions.create("operator").await.unwrap();
    let sent = format!("{COOKIE_NAME}={token}");
    let jar = CookieJar::from_headers(&headers(&[("cookie", &sent)]));

    let response = login_page(State(state), jar).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(location(&response), "/");
}

// ------------------------------------------- the store stops answering

/// A `WebState` whose store opened and then went away — the fault
/// `store_unopenable` cannot inject. Every account query fails on it.
async fn web_state_with_closed_store() -> (tempfile::TempDir, WebState) {
    let (dir, serve) = crate::state::fixtures::store_closed().await;
    (dir, web_state(serve))
}

/// A session for `operator` on `state`, as the cookie jar a request carries.
async fn signed_in(state: &WebState) -> CookieJar {
    let token = state.sessions.create("operator").await.unwrap();
    CookieJar::new().add(session_cookie(token, false))
}

/// What `require_auth` hands a handler for an `operator` session.
fn operator() -> Extension<SignedIn> {
    Extension(SignedIn(Some("operator".to_owned())))
}

fn setup_form(password: &str) -> Form<SetupForm> {
    Form(SetupForm {
        username: "operator".to_owned(),
        password: password.to_owned(),
        confirm: password.to_owned(),
    })
}

fn login_form(password: &str) -> Form<LoginForm> {
    Form(LoginForm {
        username: "operator".to_owned(),
        password: password.to_owned(),
    })
}

fn change_form(current: &str, new: &str, confirm: &str) -> Form<ChangePasswordForm> {
    Form(ChangePasswordForm {
        current_password: current.to_owned(),
        new_password: new.to_owned(),
        confirm_password: confirm.to_owned(),
    })
}

#[tokio::test]
async fn the_setup_and_login_pages_answer_503_when_accounts_cannot_be_read() {
    let (_dir, state) = web_state_with_closed_store().await;

    let response = setup_page(State(state.clone())).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(body_of(response).await.contains("reading accounts"));

    let response = login_page(State(state), CookieJar::new()).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn every_account_form_answers_503_when_the_store_will_not_open() {
    let (_dir, serve) = crate::state::fixtures::store_unopenable();
    let state = web_state(serve);
    let password = fresh_password();

    let response = setup_submit(
        State(state.clone()),
        CookieJar::new(),
        HeaderMap::new(),
        setup_form(&password),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);

    let response = login_submit(
        State(state.clone()),
        CookieJar::new(),
        HeaderMap::new(),
        login_form(&password),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);

    let jar = signed_in(&state).await;
    let response = change_password(
        State(state),
        operator(),
        jar,
        change_form(&password, &password, &password),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
}

/// The forms that read or write an account after the store opened report
/// the failure as a 500 naming the step, never as a password problem.
#[tokio::test]
async fn every_account_form_answers_500_when_the_store_stops_answering() {
    let (_dir, state) = web_state_with_closed_store().await;
    let password = fresh_password();

    let response = setup_submit(
        State(state.clone()),
        CookieJar::new(),
        HeaderMap::new(),
        setup_form(&password),
    )
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(body_of(response).await.contains("reading accounts"));

    let response = login_submit(
        State(state.clone()),
        CookieJar::new(),
        HeaderMap::new(),
        login_form(&password),
    )
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(body_of(response).await.contains("checking the password"));

    let jar = signed_in(&state).await;
    let response = change_password(
        State(state),
        operator(),
        jar,
        change_form(&password, &password, &password),
    )
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(body_of(response).await.contains("checking the password"));
}

/// Mismatched or short new passwords are rejected onto the settings page
/// before the current one is even checked.
#[tokio::test]
async fn change_password_rejects_a_bad_new_password_before_touching_the_store() {
    let (_dir, state) = web_state_with_closed_store().await;
    let jar = signed_in(&state).await;

    let response = change_password(
        State(state),
        operator(),
        jar,
        change_form(&fresh_password(), &fresh_password(), &fresh_password()),
    )
    .await;

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(body_of(response).await.contains("do not match"));
}

/// `require_auth` through a router, the way `web::routes` mounts it: a
/// session passes straight through, no session is sent to `/login` on a
/// claimed instance, and a store that will not answer is a 503 rather than
/// a login form the visitor could never satisfy.
async fn guarded(state: WebState, jar: Option<CookieJar>) -> Response {
    use axum::routing::get;
    let app = axum::Router::new()
        .route("/", get(|| async { "inside" }))
        .route_layer(axum::middleware::from_fn_with_state(state, require_auth));
    let mut request = Request::builder().uri("/");
    if let Some(jar) = jar {
        let cookie = jar.get(COOKIE_NAME).unwrap();
        request = request.header("cookie", format!("{COOKIE_NAME}={}", cookie.value()));
    }
    tower::ServiceExt::oneshot(app, request.body(axum::body::Body::empty()).unwrap())
        .await
        .unwrap()
}

#[tokio::test]
async fn the_guard_lets_a_session_through_and_bounces_a_visitor_to_login() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    seeded_user(&serve).await;
    let state = web_state(serve);

    let jar = signed_in(&state).await;
    let response = guarded(state.clone(), Some(jar)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_of(response).await, "inside");

    let response = guarded(state, None).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(location(&response), "/login");
}

#[tokio::test]
async fn the_guard_answers_503_when_the_store_stops_answering() {
    let (_dir, state) = web_state_with_closed_store().await;

    let response = guarded(state, None).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
}

/// A POST with no connection address fails open: every real listener
/// supplies one, and refusing every sign-in over its absence would turn a
/// wiring mistake into a lockout.
#[tokio::test]
async fn the_throttle_fails_open_without_a_connection_address() {
    use axum::routing::post;
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    let state = web_state(serve);
    let app = axum::Router::new()
        .route("/login", post(|| async { "reached" }))
        .route_layer(axum::middleware::from_fn_with_state(
            state,
            throttle_unauthenticated_posts,
        ));

    let request = Request::builder()
        .method("POST")
        .uri("/login")
        .body(axum::body::Body::empty())
        .unwrap();
    let response = tower::ServiceExt::oneshot(app, request).await.unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_of(response).await, "reached");
}

// ------------------------------------------------- trusted proxies

/// Server settings trusting `172.18.0.0/16`, signing in by `Remote-User`.
fn behind_proxy() -> ServerConfig {
    ServerConfig {
        trusted_proxies: vec!["172.18.0.0/16".parse().unwrap()],
        auth_header: "Remote-User".to_owned(),
        ..ServerConfig::default()
    }
}

fn ip(raw: &str) -> IpAddr {
    raw.parse().unwrap()
}

#[test]
fn the_client_address_is_the_connection_unless_a_trusted_proxy_forwarded_it() {
    let server = behind_proxy();
    let forwarded = headers(&[("x-forwarded-for", "203.0.113.9")]);

    assert_eq!(
        client_address(&server, ip("198.51.100.4"), &forwarded),
        ip("198.51.100.4"),
        "an untrusted connection's own header is never read"
    );
    assert_eq!(
        client_address(&server, ip("172.18.0.2"), &forwarded),
        ip("203.0.113.9")
    );
    assert_eq!(
        client_address(&server, ip("172.18.0.2"), &HeaderMap::new()),
        ip("172.18.0.2"),
        "no header leaves the proxy's own address"
    );
}

#[test]
fn the_client_address_stops_at_the_first_hop_no_trusted_proxy_wrote() {
    let server = behind_proxy();
    // The client claimed 10.9.9.9; the outer proxy (172.18.0.3) heard
    // 203.0.113.9 and the inner one heard the outer one.
    let chain = headers(&[("x-forwarded-for", "10.9.9.9, 203.0.113.9, 172.18.0.3")]);
    assert_eq!(
        client_address(&server, ip("172.18.0.2"), &chain),
        ip("203.0.113.9")
    );

    let garbled = headers(&[("x-forwarded-for", "203.0.113.9, unknown")]);
    assert_eq!(
        client_address(&server, ip("172.18.0.2"), &garbled),
        ip("172.18.0.2")
    );
}

#[test]
fn only_a_trusted_proxy_can_name_the_user() {
    let server = behind_proxy();
    let named = headers(&[("remote-user", " ivy ")]);

    assert_eq!(
        vouched_user(&server, Some(ip("172.18.0.2")), &named).as_deref(),
        Some("ivy")
    );
    assert_eq!(
        vouched_user(&server, Some(ip("198.51.100.4")), &named),
        None
    );
    assert_eq!(vouched_user(&server, None, &named), None);
    assert_eq!(
        vouched_user(
            &server,
            Some(ip("172.18.0.2")),
            &headers(&[("remote-user", "  ")])
        ),
        None
    );

    let header_unset = ServerConfig {
        auth_header: String::new(),
        ..behind_proxy()
    };
    assert_eq!(
        vouched_user(&header_unset, Some(ip("172.18.0.2")), &named),
        None,
        "trusting a proxy for its addresses does not turn on sign-in"
    );
}

/// A `WebState` whose config trusts [`behind_proxy`]'s range.
fn web_state_behind_proxy(dir: &tempfile::TempDir) -> WebState {
    let config = sharerr_core::Config {
        data_dir: dir.path().to_path_buf(),
        server: behind_proxy(),
        ..sharerr_core::Config::default()
    };
    web_state(std::sync::Arc::new(crate::state::ServeState::new(
        config,
        dir.path().join("sharerr.toml"),
        None,
    )))
}

fn from(addr: &str, request: axum::http::request::Builder) -> Request<axum::body::Body> {
    request
        .extension(ConnectInfo(SocketAddr::new(ip(addr), 40000)))
        .body(axum::body::Body::empty())
        .unwrap()
}

#[tokio::test]
async fn the_guard_lets_in_a_user_the_trusted_proxy_names_and_nobody_else() {
    use axum::routing::get;
    let dir = tempfile::tempdir().unwrap();
    let state = web_state_behind_proxy(&dir);
    seeded_user(&state.serve).await;
    let app = axum::Router::new()
        .route("/", get(|| async { "inside" }))
        .route_layer(axum::middleware::from_fn_with_state(state, require_auth));
    let named = || Request::builder().uri("/").header("remote-user", "ivy");

    let response = tower::ServiceExt::oneshot(app.clone(), from("172.18.0.2", named()))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let response = tower::ServiceExt::oneshot(app, from("198.51.100.4", named()))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(location(&response), "/login");
}

#[tokio::test]
async fn behind_a_trusted_proxy_each_client_has_its_own_budget() {
    use axum::routing::post;
    let dir = tempfile::tempdir().unwrap();
    let app = axum::Router::new()
        .route("/login", post(|| async { "reached" }))
        .route_layer(axum::middleware::from_fn_with_state(
            web_state_behind_proxy(&dir),
            throttle_unauthenticated_posts,
        ));
    let attempt = |client: &str| {
        from(
            "172.18.0.2",
            Request::builder()
                .method("POST")
                .uri("/login")
                .header("x-forwarded-for", client),
        )
    };

    for _ in 0..THROTTLE_MAX_ATTEMPTS {
        let response = tower::ServiceExt::oneshot(app.clone(), attempt("203.0.113.9"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
    let response = tower::ServiceExt::oneshot(app.clone(), attempt("203.0.113.9"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);

    let response = tower::ServiceExt::oneshot(app, attempt("203.0.113.10"))
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "another client behind the same proxy is not caught in the first one's limit"
    );
}

#[test]
fn an_origin_without_a_host_is_a_server_error_not_a_refusal() {
    let response = cross_origin_refusal(&headers(&[("origin", "http://box.lan:8477")]))
        .expect("a request with an Origin but no Host cannot be checked");
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

// ------------------------------------- the store fails after it answered

/// The write behind a read that succeeded: accounts counted, then the
/// account not created; the current password verified, then the new one
/// not written. Each is a 500 naming the step.
#[tokio::test]
async fn setup_reports_an_account_that_could_not_be_created_after_the_count() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    let store = serve.store().await.unwrap();
    let state = web_state(serve);
    store.fail_after(1).await.unwrap();

    let response = setup_submit(
        State(state),
        CookieJar::new(),
        HeaderMap::new(),
        setup_form(&fresh_password()),
    )
    .await;

    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(body_of(response).await.contains("creating the account"));
}

#[tokio::test]
async fn change_password_reports_a_password_that_could_not_be_written_after_verifying() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    let current = seeded_user(&serve).await;
    let store = serve.store().await.unwrap();
    let state = web_state(serve);
    let jar = signed_in(&state).await;
    store.fail_after(1).await.unwrap();

    let new = fresh_password();
    let response = change_password(
        State(state),
        operator(),
        jar,
        change_form(&current, &new, &new),
    )
    .await;

    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(body_of(response).await.contains("changing the password"));
}

/// Every Argon2 slot taken is load, not a wrong password: a 503 that
/// says to retry, on every form that hashes.
#[tokio::test]
async fn every_password_check_answers_503_when_the_hash_slots_are_all_busy() {
    let password = fresh_password();

    let (_dir, serve) = crate::state::fixtures::unconfigured();
    serve.store().await.unwrap().busy_after(0);
    let response = setup_submit(
        State(web_state(serve)),
        CookieJar::new(),
        HeaderMap::new(),
        setup_form(&password),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(body_of(response).await.contains("Try again shortly"));

    let (_dir, serve) = crate::state::fixtures::unconfigured();
    seeded_user(&serve).await;
    serve.store().await.unwrap().busy_after(0);
    let response = login_submit(
        State(web_state(serve)),
        CookieJar::new(),
        HeaderMap::new(),
        login_form(&password),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);

    // Busy on the check of the current password, then busy only on the
    // hash of the new one.
    for granted in [0, 1] {
        let (_dir, serve) = crate::state::fixtures::unconfigured();
        let current = seeded_user(&serve).await;
        let store = serve.store().await.unwrap();
        let state = web_state(serve);
        let jar = signed_in(&state).await;
        store.busy_after(granted);
        let response = change_password(
            State(state),
            operator(),
            jar,
            change_form(&current, &password, &password),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "with {granted} hash(es) granted"
        );
    }
}

#[tokio::test]
async fn setup_rejects_a_blank_username_with_the_stores_own_reason() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    let store = serve.store().await.unwrap();
    let password = fresh_password();

    let response = setup_submit(
        State(web_state(serve)),
        CookieJar::new(),
        HeaderMap::new(),
        Form(SetupForm {
            username: "   ".to_owned(),
            password: password.clone(),
            confirm: password,
        }),
    )
    .await;

    assert_eq!(response.status(), StatusCode::OK);
    assert!(body_of(response).await.contains("must not be blank"));
    assert_eq!(store.user_count().await.unwrap(), 0);
}
