//! Sign-in for the web UI: first-run claim, login, logout, and the guard.
//!
//! # Why the UI has a login at all
//!
//! `/health` and `/ready` are two strings worth nothing to an attacker, but the
//! settings pages are a different proposition: they accept API keys and a
//! qBittorrent password, and `server.bind` defaults to `0.0.0.0`. An
//! unauthenticated form that writes to the credential vault would be a worse
//! hole than the vault closes.
//!
//! # What it does and does not defend
//!
//! The session cookie is `HttpOnly` and `SameSite=Strict`, which shuts out both
//! script access and cross-site form submission. Whether it is also `Secure` is
//! decided per request, from what a reverse proxy says the browser used: sharerr
//! terminates no TLS itself, so on the plain-HTTP LAN it normally lives on, the
//! flag is left off — a `Secure` cookie there is silently dropped by the browser
//! and presents as "login does nothing" — and behind a TLS-terminating proxy it
//! is set, which is the deployment where it is worth having. Setting it from the
//! request rather than from a config key means an operator who puts a proxy in
//! front gets the protection without knowing there was a knob to turn. See
//! [`arrived_over_https`] for why headers nobody authenticated are good enough
//! evidence for this one decision, and for the line past which they are not.
//!
//! Over plain HTTP, anyone able to read traffic on that LAN can still read the
//! session cookie; `Secure` protects a cookie in flight, not one that was never
//! encrypted in the first place. That is the same ceiling the vault's own threat
//! model states — put sharerr behind a TLS-terminating proxy if the network is
//! not trusted.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use axum::Extension;
use axum::extract::{ConnectInfo, Form, State};
use axum::http::{Extensions, HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Redirect, Response};
use axum_extra::extract::CookieJar;
use axum_extra::extract::cookie::{Cookie, SameSite};
use secrecy::SecretString;
use serde::Deserialize;
use sharerr_core::config::ServerConfig;
use sharerr_core::saturating_i64;
use sharerr_store::{Store, StoreError};
use tokio::sync::RwLock;

use crate::web::WebState;
use crate::web::templates::{LoginPage, SetupPage, render};

pub(crate) const COOKIE_NAME: &str = "sharerr_session";

/// How long a session lives without being used.
///
/// Long, on purpose: this is a self-hosted tool an operator visits occasionally,
/// and an aggressive timeout would mean re-typing a password to read a status
/// page. Idle-based rather than absolute, so an active session is never cut off
/// mid-edit.
const SESSION_TTL: Duration = Duration::from_secs(14 * 24 * 60 * 60);

/// Rejected before hashing, with a message the form can show.
///
/// Enforced here rather than in the store because it is a policy about humans, and
/// the store's floor (non-empty) is a different, lower guarantee.
pub const MIN_PASSWORD_LEN: usize = 8;

/// Live sessions, keyed by the opaque token in the cookie.
///
/// In memory rather than in SQLite. Sessions do not survive a restart, which for a
/// single-instance service costs one extra sign-in after an upgrade and saves a
/// table, a migration, and a cleanup job. It also means a restart is a reliable way
/// to revoke everything.
#[derive(Debug, Default)]
pub struct Sessions {
    inner: RwLock<HashMap<String, Session>>,
    /// Sign-ins whose password was right and whose second-factor code has
    /// not arrived yet, keyed by the token in [`PENDING_COOKIE`]. In memory
    /// for the same reasons sessions are.
    pending: RwLock<HashMap<String, Pending>>,
}

/// How long the code step waits after the password step.
const PENDING_TTL: Duration = Duration::from_secs(5 * 60);

/// Wrong codes one pending sign-in absorbs before the password has to be
/// entered again. The per-address throttle still applies on top.
const PENDING_FAILURES: u32 = 5;

/// The cookie that carries a pending sign-in from `/login` to `/login/totp`.
pub(crate) const PENDING_COOKIE: &str = "sharerr_pending";

#[derive(Debug, Clone)]
struct Pending {
    username: String,
    created: Instant,
    failures: u32,
}

#[derive(Debug, Clone)]
struct Session {
    username: String,
    /// Extended on every authenticated request, so the TTL is idle time.
    last_seen: Instant,
}

impl Sessions {
    /// Mint a session and return its token.
    pub async fn create(&self, username: &str) -> Result<String, String> {
        // 256 bits: a session token is a bearer credential with a fortnight's life.
        let token = crate::secrets::random_hex(32)?;
        let mut sessions = self.inner.write().await;

        // Expired entries are only ever removed here. There is no reaper task: a
        // handful of stale rows in a HashMap costs nothing, and an instance that is
        // never signed into is exactly the one that should not be waking a timer.
        sessions.retain(|_, session| session.last_seen.elapsed() < SESSION_TTL);

        sessions.insert(
            token.clone(),
            Session {
                username: username.to_owned(),
                last_seen: Instant::now(),
            },
        );
        Ok(token)
    }

    /// The username behind a token, refreshing its idle timer.
    async fn touch(&self, token: &str) -> Option<String> {
        let mut sessions = self.inner.write().await;
        let session = sessions.get_mut(token)?;

        if session.last_seen.elapsed() >= SESSION_TTL {
            sessions.remove(token);
            return None;
        }

        session.last_seen = Instant::now();
        Some(session.username.clone())
    }

    async fn remove(&self, token: &str) {
        self.inner.write().await.remove(token);
    }

    /// Drop every session except `keep`.
    ///
    /// Used after a password change. The point of changing a password is usually
    /// that someone else might know the old one, and leaving their session alive
    /// would make the change cosmetic — sessions are bearer tokens and do not
    /// re-check the password. The current session is spared so the operator is not
    /// signed out of the page they just used.
    pub(crate) async fn revoke_all_except(&self, keep: &str) {
        self.inner.write().await.retain(|token, _| token == keep);
    }

    /// Hold a sign-in whose password was right until its code arrives, and
    /// return the token for [`PENDING_COOKIE`].
    pub(crate) async fn begin_second_factor(&self, username: &str) -> Result<String, String> {
        let token = crate::secrets::random_hex(32)?;
        let mut pending = self.pending.write().await;
        pending.retain(|_, p| p.created.elapsed() < PENDING_TTL);
        pending.insert(
            token.clone(),
            Pending {
                username: username.to_owned(),
                created: Instant::now(),
                failures: 0,
            },
        );
        Ok(token)
    }

    /// Who a pending sign-in is for, while it is still fresh.
    pub(crate) async fn pending_user(&self, token: &str) -> Option<String> {
        self.pending
            .read()
            .await
            .get(token)
            .filter(|p| p.created.elapsed() < PENDING_TTL)
            .map(|p| p.username.clone())
    }

    /// Count a wrong code. `false` once the pending sign-in is used up and
    /// gone, so the password has to be entered again.
    pub(crate) async fn fail_second_factor(&self, token: &str) -> bool {
        let mut pending = self.pending.write().await;
        let Some(entry) = pending.get_mut(token) else {
            return false;
        };
        entry.failures += 1;
        if entry.failures >= PENDING_FAILURES {
            pending.remove(token);
            return false;
        }
        true
    }

    pub(crate) async fn finish_second_factor(&self, token: &str) {
        self.pending.write().await.remove(token);
    }
}

/// How many `/login` or `/setup` POSTs one source address gets inside a
/// window before a 429, and how long that window is.
///
/// Generous relative to a legitimate operator — the point is closing the
/// unauthenticated CPU/memory amplification a flood of guesses creates (each
/// one costs a real Argon2 derivation, even against an unknown username; see
/// `sharerr_store::users`'s decoy-hash comment and its own concurrency cap),
/// not policing someone who mistyped a password twice. **Throttle, never
/// lock out**: with exactly one operator account, turning this into a
/// lockout would hand an attacker a free denial of service against the one
/// person who is allowed in.
const THROTTLE_MAX_ATTEMPTS: u32 = 5;
const THROTTLE_WINDOW: Duration = Duration::from_secs(60);

/// One source address's standing inside the current window.
#[derive(Debug, Clone, Copy)]
struct Bucket {
    /// Attempts recorded since `window_started`.
    spent: u32,
    window_started: Instant,
}

/// Per-source-address rate limit on `/login` and `/setup` POSTs.
///
/// A fixed window rather than a smoother token bucket: simpler to reason
/// about and to test, and the difference does not matter here — either shape
/// closes the same amplification, and this is a courtesy against casual
/// flooding, not a security boundary on its own (see
/// [`throttle_unauthenticated_posts`] for why keying on the connection's own
/// address, never a client-supplied header, is load-bearing).
///
/// In memory, like [`Sessions`] and for the same reason: a property of the
/// running process, not something worth a migration to persist. A restart
/// resetting every bucket is an honest "start over", not a correctness
/// problem.
#[derive(Debug)]
pub struct Throttle {
    inner: RwLock<HashMap<std::net::IpAddr, Bucket>>,
    max_attempts: u32,
    window: Duration,
}

impl Default for Throttle {
    fn default() -> Self {
        Self::new(THROTTLE_MAX_ATTEMPTS, THROTTLE_WINDOW)
    }
}

impl Throttle {
    /// Parameterised for tests, which need a window short enough to sleep
    /// past; production always goes through [`Default::default`].
    fn new(max_attempts: u32, window: Duration) -> Self {
        Self {
            inner: RwLock::new(HashMap::new()),
            max_attempts,
            window,
        }
    }

    /// Record one attempt from `ip`. `Ok(())` when the window's budget has
    /// room; `Err(retry_after)` when it is spent, with how long until the
    /// window resets.
    async fn check(&self, ip: std::net::IpAddr) -> Result<(), Duration> {
        let now = Instant::now();
        let mut buckets = self.inner.write().await;

        // Lazy eviction, on every write, the same reasoning as
        // `Sessions::create`: a handful of stale entries in a HashMap costs
        // nothing, and an instance nobody is flooding should not run a
        // reaper task for it.
        buckets.retain(|_, bucket| now.duration_since(bucket.window_started) < self.window);

        let bucket = buckets.entry(ip).or_insert(Bucket {
            spent: 0,
            window_started: now,
        });

        if bucket.spent >= self.max_attempts {
            let retry_after = self
                .window
                .saturating_sub(now.duration_since(bucket.window_started));
            return Err(retry_after);
        }

        bucket.spent += 1;
        Ok(())
    }
}

/// Gate in front of [`login_submit`] and [`setup_submit`]: refuse with `429`
/// once one source address has made too many attempts inside the window —
/// see [`Throttle`].
///
/// Keyed on the connection's own address, and on `X-Forwarded-For` only when
/// that connection is a listed `server.trusted_proxies` entry (see
/// [`client_address`]): a spoofable header must never buy a privilege, and a
/// rate-limit exemption is exactly that. Behind an unlisted proxy every
/// request collapses to the proxy's address and this degrades to a global
/// limit, which the store-level concurrency cap (`sharerr_store::users`)
/// still bounds.
///
/// Deliberately reads [`ConnectInfo`] out of the
/// request's own extensions rather than taking it as an extractor argument:
/// an extractor argument is resolved for *every* method before this
/// function's body runs at all, so a GET here would need it present too.
/// `serve` always supplies it (`into_make_service_with_connect_info`), but a
/// test driving this router directly with `.oneshot` — as most of this
/// crate's route tests do — normally has no reason to and must not be made
/// to for a plain page load.
pub async fn throttle_unauthenticated_posts(
    State(state): State<WebState>,
    request: axum::extract::Request,
    next: Next,
) -> Response {
    if request.method() == axum::http::Method::GET {
        return next.run(request).await;
    }

    let Some(peer) = connection_address(request.extensions()) else {
        // Only reachable if this listener was not bound with
        // `into_make_service_with_connect_info` — every real one is (see
        // `commands::serve`) — or a test exercises a POST without supplying
        // it. Fail open rather than refuse every sign-in attempt over a
        // configuration problem nobody attempting to log in caused.
        tracing::error!("no connection address available; skipping the login throttle");
        return next.run(request).await;
    };
    // Cloned out rather than read inside `with_config`: a borrow of the
    // request held across that await would make this future `!Send`.
    let server = state
        .serve
        .with_config(|config| config.server.clone())
        .await;
    let remote = client_address(&server, peer, request.headers());

    match state.throttle.check(remote).await {
        Ok(()) => next.run(request).await,
        Err(retry_after) => {
            tracing::warn!(ip = %remote, "too many login attempts");
            let mut response = (
                StatusCode::TOO_MANY_REQUESTS,
                "Too many attempts. Try again shortly.",
            )
                .into_response();
            if let Ok(value) = axum::http::HeaderValue::from_str(&retry_after.as_secs().to_string())
            {
                response
                    .headers_mut()
                    .insert(axum::http::header::RETRY_AFTER, value);
            }
            response
        }
    }
}

/// Check a proposed password against the rules the forms state.
///
/// Shared by setup and by the change-password form so the two cannot drift — the
/// rule is also rendered into the page from [`MIN_PASSWORD_LEN`].
fn password_rejection(password: &str, confirm: &str) -> Option<String> {
    if password != confirm {
        return Some("Those passwords do not match.".to_owned());
    }
    if password.chars().count() < MIN_PASSWORD_LEN {
        return Some(format!(
            "Password must be at least {MIN_PASSWORD_LEN} characters."
        ));
    }
    None
}

/// The signed-in user, if any.
pub async fn current_user(state: &WebState, jar: &CookieJar) -> Option<String> {
    let token = jar.get(COOKIE_NAME)?.value().to_owned();
    state.sessions.touch(&token).await
}

/// Who [`require_auth`] let in, handed to the handlers behind it: the
/// session's user, or `None` for a request a trusted forward-auth proxy
/// vouched for, which has no sharerr password.
#[derive(Debug, Clone)]
pub struct SignedIn(pub Option<String>);

/// Gate for every page that is not `/login`, `/setup`, `/assets/*`, `/health`, or
/// `/ready`.
///
/// A session cookie or a user named by a trusted forward-auth proxy (see
/// [`vouched_user`]) lets the request through. Anyone else is sent to `/setup`
/// when the instance has no account yet and to `/login` when it does — the two
/// states need different pages, and guessing wrong strands a first-time user on
/// a form they cannot satisfy.
pub async fn require_auth(
    State(state): State<WebState>,
    jar: CookieJar,
    mut request: axum::extract::Request,
    next: Next,
) -> Response {
    if let Some(username) = current_user(&state, &jar).await {
        request.extensions_mut().insert(SignedIn(Some(username)));
        return next.run(request).await;
    }

    let server = state
        .serve
        .with_config(|config| config.server.clone())
        .await;
    let peer = connection_address(request.extensions());
    if let Some(username) = vouched_user(&server, peer, request.headers()) {
        tracing::debug!(%username, "signed in by the forward-auth proxy");
        request.extensions_mut().insert(SignedIn(None));
        return next.run(request).await;
    }

    match instance_is_claimed(&state).await {
        Ok(true) => Redirect::to("/login").into_response(),
        Ok(false) => Redirect::to("/setup").into_response(),
        // The database is the thing that knows whether an account exists. If it
        // cannot be opened, sending the visitor to a login form they can never
        // satisfy would hide the actual fault behind a password prompt.
        Err(reason) => super::unavailable(reason),
    }
}

/// Refuse a state-changing request that came from another site.
///
/// Applied once over the whole router rather than per handler, with no exemption
/// for `/login` or `/setup`: a rejection there just returns the refusal verbatim
/// like anywhere else, so carving them out would buy nothing while leaving the
/// two most attackable POSTs relying on someone remembering an inline call.
pub async fn deny_cross_origin(request: axum::extract::Request, next: Next) -> Response {
    // GETs are not state-changing and browsers do not send `Origin` for ordinary
    // navigation, so checking them would reject every normal page load.
    if request.method() != axum::http::Method::GET
        && let Some(refusal) = cross_origin_refusal(request.headers())
    {
        return refusal;
    }

    next.run(request).await
}

async fn instance_is_claimed(state: &WebState) -> Result<bool, String> {
    let store = state.serve.store().await?;
    store
        .user_count()
        .await
        .map(|count| count > 0)
        .map_err(|err| format!("reading accounts: {err}"))
}

#[derive(Debug, Deserialize)]
pub struct SetupForm {
    username: String,
    password: String,
    confirm: String,
}

#[derive(Debug, Deserialize)]
pub struct LoginForm {
    username: String,
    password: String,
}

pub async fn setup_page(State(state): State<WebState>) -> Response {
    match instance_is_claimed(&state).await {
        Ok(true) => Redirect::to("/login").into_response(),
        Ok(false) => render(&SetupPage::blank()),
        Err(reason) => super::unavailable(reason),
    }
}

pub async fn setup_submit(
    State(state): State<WebState>,
    jar: CookieJar,
    headers: HeaderMap,
    Form(form): Form<SetupForm>,
) -> Response {
    let reject = |message: &str| render(&SetupPage::rejected(&form.username, message));

    if let Some(message) = password_rejection(&form.password, &form.confirm) {
        return reject(&message);
    }

    let store = ok_or_return!(state.store_or_503().await);

    // Re-checked here and not only in `setup_page`: two people racing the form on an
    // unclaimed instance would both have been shown it.
    match store.user_count().await {
        Ok(0) => {}
        Ok(_) => return Redirect::to("/login").into_response(),
        Err(err) => return internal(&format!("reading accounts: {err}")),
    }

    let password = SecretString::from(form.password);
    match store.create_user(&form.username, &password).await {
        Ok(_) => {}
        // Both of these are the user's mistake and safe to show verbatim.
        Err(StoreError::InvalidInput(message)) => return reject(message),
        Err(StoreError::NameTaken { .. }) => return Redirect::to("/login").into_response(),
        Err(StoreError::TooBusy) => return too_busy(),
        Err(err) => return internal(&format!("creating the account: {err}")),
    }

    tracing::info!(username = %form.username, "operator account created");
    // A fresh instance has nothing configured yet — the wizard, not the
    // status page, is the useful first thing to see.
    sign_in(&state, jar, &headers, &form.username, "/wizard").await
}

pub async fn login_page(State(state): State<WebState>, jar: CookieJar) -> Response {
    // Already signed in? Skip the form rather than making them re-enter a password
    // to reach a page they can already see.
    if current_user(&state, &jar).await.is_some() {
        return Redirect::to("/").into_response();
    }

    match instance_is_claimed(&state).await {
        Ok(true) => render(&LoginPage::blank()),
        Ok(false) => Redirect::to("/setup").into_response(),
        Err(reason) => super::unavailable(reason),
    }
}

pub async fn login_submit(
    State(state): State<WebState>,
    jar: CookieJar,
    headers: HeaderMap,
    Form(form): Form<LoginForm>,
) -> Response {
    let store = ok_or_return!(state.store_or_503().await);

    match password_ok(&store, &form.username, form.password).await {
        Ok(true) => match store.totp_secret(&form.username).await {
            Ok(None) => sign_in(&state, jar, &headers, &form.username, "/").await,
            Ok(Some(_)) => super::two_factor::begin(&state, jar, &headers, &form.username).await,
            Err(err) => internal(&format!("reading the account: {err}")),
        },
        Ok(false) => {
            // Deliberately one message for both a wrong password and an unknown
            // username. `Store::verify_password` already equalises the timing;
            // saying "no such user" here would undo that.
            tracing::warn!(username = %form.username, "rejected sign-in");
            (
                StatusCode::UNAUTHORIZED,
                render(&LoginPage::rejected(
                    &form.username,
                    "That username and password do not match.",
                )),
            )
                .into_response()
        }
        Err(response) => *response,
    }
}

pub async fn logout(State(state): State<WebState>, jar: CookieJar, headers: HeaderMap) -> Response {
    if let Some(cookie) = jar.get(COOKIE_NAME) {
        state.sessions.remove(cookie.value()).await;
    }

    // Removing the cookie as well as the server-side session: leaving a stale token
    // in the browser means every later request carries a credential that no longer
    // works, which reads as a bug on the next sign-in.
    //
    // Built by the same builder that set it, because a browser only honours a
    // removal whose Path (and Secure, if set) match the original's — a bare
    // `Cookie::from(name)` carries no Path at all and only worked here by luck,
    // since a browser defaults an absent Path to the request URI's directory and
    // `/logout`'s directory happens to be `/`. `CookieJar::remove` blanks the
    // value and back-dates the expiry; every other attribute survives from what
    // is built here, which is why the scheme is re-detected rather than assumed
    // plain: a Secure cookie set over a TLS proxy cannot be overwritten by a
    // removal that arrives without it.
    let jar = jar.remove(session_cookie(String::new(), arrived_over_https(&headers)));
    (jar, Redirect::to("/login")).into_response()
}

#[derive(Debug, Deserialize)]
pub struct ChangePasswordForm {
    current_password: String,
    new_password: String,
    confirm_password: String,
}

/// Change the signed-in operator's own password.
///
/// This closes the one hole in the account model: [`sharerr_store::Store::set_password`]
/// existed and was tested, but nothing called it, so an operator who forgot their
/// password had no route back in short of deleting a row from the `users` table by
/// hand.
///
/// The current password is required even though the session already proves who
/// this is. A session cookie is a long-lived bearer token — a borrowed laptop is
/// enough to hold one — and re-asking is what stops it being escalated into
/// permanent ownership of the account.
pub async fn change_password(
    State(state): State<WebState>,
    Extension(SignedIn(user)): Extension<SignedIn>,
    jar: CookieJar,
    Form(form): Form<ChangePasswordForm>,
) -> Response {
    let Some(username) = user else {
        // Past the guard without a session: a forward-auth proxy let this
        // request in, and the proxy's user has no sharerr password to check.
        // `/login` is where to get a session that has one.
        return Redirect::to("/login").into_response();
    };

    // Rejections render back onto the settings page rather than redirecting, so the
    // reason sits next to the form that caused it — the same choice every other
    // settings rejection makes.
    use crate::web::settings::reject as settings_error;

    if let Some(message) = password_rejection(&form.new_password, &form.confirm_password) {
        return settings_error(&state, &message).await;
    }

    let store = ok_or_return!(state.store_or_503().await);

    // Verified before anything is written, and reported in the same words as a
    // failed sign-in.
    match password_ok(&store, &username, form.current_password).await {
        Ok(true) => {}
        Ok(false) => {
            tracing::warn!(%username, "rejected a password change: wrong current password");
            return settings_error(&state, "That is not your current password.").await;
        }
        Err(response) => return *response,
    }

    let new = SecretString::from(form.new_password);
    match store.set_password(&username, &new).await {
        Ok(true) => {}
        // The account vanished between the two queries, which means someone is
        // editing the database underneath us.
        Ok(false) => return settings_error(&state, "That account no longer exists.").await,
        Err(StoreError::InvalidInput(message)) => return settings_error(&state, message).await,
        Err(StoreError::TooBusy) => return too_busy(),
        Err(err) => return internal(&format!("changing the password: {err}")),
    }

    // Everything else holding a session was authorised by the *old* password.
    if let Some(cookie) = jar.get(COOKIE_NAME) {
        state.sessions.revoke_all_except(cookie.value()).await;
    }

    tracing::info!(%username, "password changed");
    Redirect::to("/settings?saved=account").into_response()
}

/// Boxed like `WebState::store_or_503`'s error, to keep the `Result` small.
pub(crate) async fn password_ok(
    store: &Store,
    username: &str,
    password: String,
) -> Result<bool, Box<Response>> {
    let password = SecretString::from(password);
    match store.verify_password(username, &password).await {
        Ok(verified) => Ok(verified),
        Err(StoreError::TooBusy) => Err(Box::new(too_busy())),
        Err(err) => Err(Box::new(internal(&format!("checking the password: {err}")))),
    }
}

pub(crate) async fn sign_in(
    state: &WebState,
    jar: CookieJar,
    headers: &HeaderMap,
    username: &str,
    destination: &str,
) -> Response {
    match state.sessions.create(username).await {
        Ok(token) => (
            jar.add(session_cookie(token, arrived_over_https(headers))),
            Redirect::to(destination),
        )
            .into_response(),
        Err(reason) => internal(&reason),
    }
}

fn session_cookie(token: String, secure: bool) -> Cookie<'static> {
    base_cookie(COOKIE_NAME, token, "/", secure)
}

/// The pending-sign-in cookie: scoped to `/login`, gone when the step is.
pub(crate) fn pending_cookie(token: String, secure: bool) -> Cookie<'static> {
    let mut cookie = base_cookie(PENDING_COOKIE, token, "/login", secure);
    cookie.set_max_age(time::Duration::seconds(saturating_i64(
        PENDING_TTL.as_secs(),
    )));
    cookie
}

fn base_cookie(
    name: &'static str,
    token: String,
    path: &'static str,
    secure: bool,
) -> Cookie<'static> {
    Cookie::build((name, token))
        .path(path)
        .http_only(true)
        // Strict, not Lax: this is what makes a cross-site POST unable to carry the
        // session, which is the whole of the CSRF defence for the settings forms.
        // Nothing links into sharerr from elsewhere, so the usual cost of Strict —
        // arriving from an external link and appearing signed out — does not apply.
        .same_site(SameSite::Strict)
        // Set from the request rather than pinned either way: see
        // `arrived_over_https`. Always-on would make a browser silently discard
        // the cookie on the plain-HTTP LAN this is built for, which presents as
        // "login does nothing"; always-off throws the flag away on the TLS proxy
        // the docs recommend, which is the deployment that most needs it.
        .secure(secure)
        .build()
}

/// The refusal for a cross-site form post, or `None` if the request is fine.
///
/// `Option<Response>` rather than `Result<(), Response>`: an axum `Response` is a
/// large type, and a `Result` whose error variant is that big is a lint the
/// workspace would otherwise carry for no benefit. `None` reads as "nothing to
/// say" at every call site anyway.
///
/// `SameSite=Strict` is the real defence; this is the belt to its braces, and it
/// catches the case of a browser that does not enforce SameSite. A request with no
/// `Origin` is allowed through — `curl` sends none, and refusing it would break
/// scripted use of these same endpoints for no security gain, since an attacker's
/// page cannot suppress the header.
fn cross_origin_refusal(headers: &HeaderMap) -> Option<Response> {
    let origin = headers.get("origin").and_then(|v| v.to_str().ok())?;

    let Some(host) = headers.get("host").and_then(|v| v.to_str().ok()) else {
        return Some(internal("request has an Origin but no Host"));
    };

    // Compare authorities, not whole URLs: Origin carries a scheme, Host does not.
    let origin_host = origin
        .split_once("://")
        .map_or(origin, |(_, rest)| rest)
        .trim_end_matches('/');

    if origin_host == host {
        return None;
    }

    tracing::warn!(origin, host, "rejected a cross-origin form submission");
    Some(
        (
            StatusCode::FORBIDDEN,
            "This form was submitted from another site.",
        )
            .into_response(),
    )
}

/// Whether the request reached sharerr over HTTPS, so the session cookie can
/// carry `Secure` exactly when a browser will accept it.
///
/// sharerr terminates no TLS of its own — it always serves over a plain TCP
/// listener — so the only evidence available is what a reverse proxy in front
/// says it did. `X-Forwarded-Proto` is checked first because it is what every
/// proxy in the deployment guide emits by default; RFC 7239's `Forwarded` is the
/// fallback for the ones configured to speak the standardised header instead.
/// Whichever is present decides, including when it says `http` — a proxy that
/// states the scheme is better evidence than a second opinion from the other
/// header.
///
/// Both headers can carry a comma-separated chain when a request crosses more
/// than one hop, written left to right. The leftmost entry is the hop nearest
/// the browser, which is the only hop that saw the scheme the browser actually
/// used, so that is the one read here.
///
/// # These headers are spoofable, and that is fine for this one use
///
/// Anyone who can reach the port can send `X-Forwarded-Proto: https`, and there
/// is no list of trusted proxies to check it against — sharerr does not know
/// what is in front of it. Neither lie buys anything. Claiming `https` on a
/// plain-HTTP connection makes the browser discard the `Secure` cookie it is
/// handed, so the spoofer denies their own sign-in. Claiming `http` on a TLS
/// connection produces a cookie without `Secure`, and the flag rides on the
/// response to the spoofer's own request, so it is a downgrade they can inflict
/// only on themselves, never on somebody else's live session.
///
/// That reasoning is specific to a cookie flag, and it does not generalise. This
/// must never become the input to anything a spoofed value would *grant* —
/// an authentication bypass for "internal" traffic, a redirect target, a
/// rate-limit exemption. Each of those turns a free header into a free
/// privilege.
pub(crate) fn arrived_over_https(headers: &HeaderMap) -> bool {
    if let Some(value) = headers
        .get("x-forwarded-proto")
        .and_then(|value| value.to_str().ok())
    {
        return first_hop(value).eq_ignore_ascii_case("https");
    }

    headers
        .get("forwarded")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| forwarded_proto(first_hop(value)))
        .is_some_and(|proto| proto.eq_ignore_ascii_case("https"))
}

/// The leftmost entry of a comma-separated proxy chain, trimmed.
fn first_hop(value: &str) -> &str {
    value.split(',').next().unwrap_or(value).trim()
}

/// The `proto` parameter of one RFC 7239 forwarded-element, with any quotes
/// stripped.
///
/// An element is a `;`-separated list of `name=value` pairs in any order, whose
/// names are case-insensitive and whose values may be quoted (`proto="https"`).
/// Splitting on `;` without tracking quoting would mis-parse a quoted value
/// containing a semicolon; no proxy writes one, and the only parameter read here
/// is a four-letter scheme.
fn forwarded_proto(element: &str) -> Option<&str> {
    element.split(';').find_map(|pair| {
        let (name, value) = pair.split_once('=')?;
        name.trim()
            .eq_ignore_ascii_case("proto")
            .then_some(value.trim().trim_matches('"'))
    })
}

/// The connection's own address, which `serve` supplies through
/// `into_make_service_with_connect_info`.
fn connection_address(extensions: &Extensions) -> Option<IpAddr> {
    extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(addr)| addr.ip())
}

/// The address a request is throttled as: the connection's own, unless that
/// is a trusted proxy, in which case the nearest `X-Forwarded-For` hop that is
/// not one.
///
/// Read right to left: each proxy appends the address it heard from, so the
/// entries a trusted proxy wrote are believable and everything left of the
/// first untrusted one is that client's own claim. A missing or unparseable
/// hop stops the walk at the last address that could be believed.
fn client_address(server: &ServerConfig, peer: IpAddr, headers: &HeaderMap) -> IpAddr {
    if !server.trusts(peer) {
        return peer;
    }
    let hops: Vec<&str> = headers
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .collect();

    let mut client = peer;
    for hop in hops.iter().rev() {
        let Ok(ip) = hop.trim().parse::<IpAddr>() else {
            break;
        };
        client = ip;
        if !server.trusts(ip) {
            break;
        }
    }
    client
}

/// The user a forward-auth proxy (Authelia, Authentik) signed in, from the
/// `server.auth_header` it sets.
///
/// Believed only from a connection that is itself a `server.trusted_proxies`
/// entry: anyone can send a `Remote-User` header, so the header is the
/// proxy's word only when the proxy is the one sending it. That also makes a
/// test or listener with no connection address fail closed. The proxy's own
/// access policy decides who gets in; whatever name it passes is accepted.
fn vouched_user(
    server: &ServerConfig,
    peer: Option<IpAddr>,
    headers: &HeaderMap,
) -> Option<String> {
    if server.auth_header.is_empty() || !server.trusts(peer?) {
        return None;
    }
    let name = headers
        .get(server.auth_header.as_str())?
        .to_str()
        .ok()?
        .trim();
    (!name.is_empty()).then(|| name.to_owned())
}

pub fn internal(message: &str) -> Response {
    tracing::error!(message, "web request failed");
    (StatusCode::INTERNAL_SERVER_ERROR, message.to_owned()).into_response()
}

/// `StoreError::TooBusy`'s response: every Argon2 slot
/// (`sharerr_store::users`'s `HASH_SLOTS`) is in use. `503`, not `500` — this
/// is load, not a broken hash or a panicked task, and not something the
/// per-source-address [`Throttle`] alone can prevent, since a flood spread
/// across many addresses never trips it.
pub(crate) fn too_busy() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        "Too many password checks in flight right now. Try again shortly.",
    )
        .into_response()
}

#[cfg(test)]
mod tests;
