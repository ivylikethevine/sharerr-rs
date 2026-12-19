//! The contract sharerr needs from a torrent client.
//!
//! # Why this is so small
//!
//! sharerr asks a torrent client to do one unusual thing: seed a file that already
//! exists, from where it already is, without moving, renaming, or re-linking it.
//! Everything else — scheduling, ratios, RSS, categories as an organising system —
//! belongs to the client and is none of sharerr's business.
//!
//! So the surface here is deliberately narrow. That narrowness is what
//! makes a second client tractable at all: qBittorrent, Transmission, Deluge and
//! rTorrent disagree about almost everything *except* "add this torrent, with the
//! data already at this path". Announces always go to sharerr's own tracker, so a
//! client needs no tracker of its own.
//!
//! The one deliberate exception is [`AddRequest::upload_limit_kib`] and
//! [`AddRequest::ratio_limit`], with [`TorrentClient::set_limits`] as their
//! after-the-fact counterpart: an operator-configured seeding goal, stated
//! at add time through whichever native mechanism the client already offers
//! for it, and restated on a torrent sharerr created when the configured
//! goal later changes. sharerr still runs no scheduling of its own — the
//! client's own already-running seeding engine does the continuous
//! enforcement, the same as it would for a torrent added by hand.

use std::fmt::Debug;
use std::sync::Mutex;

use async_trait::async_trait;
use secrecy::{ExposeSecret, SecretString};
use std::time::Duration;
use url::Url;

/// Enough of an error body to identify the problem, bounded so a stray HTML error
/// page from a misconfigured reverse proxy does not flood the logs.
const MAX_ERROR_BODY: usize = 400;

/// Clamp an error body for inclusion in a message.
///
/// Bounded by **characters, not bytes**: `String::truncate` panics outright if the
/// byte index lands inside a multi-byte character, and error bodies are exactly
/// where non-ASCII shows up — a localized error page from a reverse proxy, or a
/// title quoted back in the message.
pub fn clamp_body(body: &str) -> String {
    body.chars().take(MAX_ERROR_BODY).collect()
}

/// Render an error together with its cause chain.
///
/// The distinction matters: reqwest's own `Display` is just "error sending request
/// for url (...)", and the part an operator actually needs — `Connection refused`,
/// `dns error`, `operation timed out` — lives further down the chain.
pub fn error_chain(err: &dyn std::error::Error) -> String {
    let mut rendered = err.to_string();
    let mut cause = err.source();

    while let Some(next) = cause {
        let text = next.to_string();
        // `#[source]` fields are often interpolated into the parent's message
        // already; only append what is genuinely new.
        if !rendered.contains(&text) {
            rendered.push_str(": ");
            rendered.push_str(&text);
        }
        cause = next.source();
    }

    rendered
}

/// Split a comma-joined tag string, however the sender spaced it.
///
/// The one place the comma-joined-tag convention is decoded — qBittorrent reports
/// tags this way and [`AddRequest::tags`] carries them this way.
pub fn split_tags(raw: &str) -> Vec<&str> {
    raw.split(',')
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .collect()
}

/// Check an HTTP response's status, returning [`ClientError::AuthRejected`]
/// or [`ClientError::Api`] as appropriate. `Ok(())` means the response is a
/// success and the caller may go on to read its body. `what` names the call
/// for the `Api` message, typically the RPC method name.
pub fn check_status(kind: ClientKind, status: reqwest::StatusCode, what: &str) -> Result<()> {
    if is_auth_rejection(status) {
        return Err(ClientError::AuthRejected { kind });
    }
    if !status.is_success() {
        return Err(ClientError::Api {
            kind,
            detail: format!("HTTP {status} from {what}"),
        });
    }
    Ok(())
}

/// Wrap a response-body decode failure as [`ClientError::Malformed`].
pub fn malformed(kind: ClientKind, what: &str, err: impl std::fmt::Display) -> ClientError {
    ClientError::Malformed {
        kind,
        detail: format!("reading the {what} response: {err}"),
    }
}

/// Decode one JSON RPC result, naming the call on failure.
///
/// Typed on purpose: a renamed field must be an error, not an empty value that
/// makes reconciliation re-add every torrent.
pub fn decode_json<T: serde::de::DeserializeOwned>(
    kind: ClientKind,
    call: &str,
    value: serde_json::Value,
) -> Result<T> {
    serde_json::from_value(value).map_err(|err| malformed(kind, call, err))
}

/// Standard base64, as the RPC clients send a `.torrent`'s bytes.
pub fn base64(data: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(data)
}

/// A client's single label as a tag list: empty when it has none.
pub fn single_tag(label: String) -> Vec<String> {
    if label.is_empty() {
        Vec::new()
    } else {
        vec![label]
    }
}

/// An RPC endpoint a client POSTs to: behind HTTP Basic Auth, as Transmission
/// and rTorrent speak, or with none, for Deluge, which signs in by a call.
pub struct RpcConnection {
    kind: ClientKind,
    http: reqwest::Client,
    endpoint: Url,
    basic_auth: Option<(String, SecretString)>,
}

impl Debug for RpcConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.debug_as(f, "RpcConnection")
    }
}

impl RpcConnection {
    pub fn new(
        kind: ClientKind,
        endpoint: Url,
        username: &str,
        password: SecretString,
    ) -> Result<Self> {
        Ok(Self {
            kind,
            http: http_client()?,
            endpoint,
            basic_auth: Some((username.to_owned(), password)),
        })
    }

    /// An endpoint with no HTTP authentication of its own.
    pub fn without_auth(kind: ClientKind, endpoint: Url) -> Result<Self> {
        Ok(Self {
            kind,
            http: http_client()?,
            endpoint,
            basic_auth: None,
        })
    }

    /// A POST to the endpoint, authenticated where it has credentials, ready
    /// for its body.
    pub fn post(&self) -> reqwest::RequestBuilder {
        let request = self.http.post(self.endpoint.clone());
        match &self.basic_auth {
            Some((username, password)) => {
                request.basic_auth(username, Some(password.expose_secret()))
            }
            None => request,
        }
    }

    /// Send `request`, naming the endpoint on a transport failure.
    pub async fn send(&self, request: reqwest::RequestBuilder) -> Result<reqwest::Response> {
        request
            .send()
            .await
            .map_err(|e| unreachable(self.kind, self.endpoint.as_str(), &e))
    }

    /// Render the owning client's `Debug` under `name`, with the password
    /// redacted. A client that signs in by a call holds its own password, so
    /// that one is named redacted here too.
    pub fn debug_as(&self, f: &mut std::fmt::Formatter<'_>, name: &str) -> std::fmt::Result {
        let endpoint = ("endpoint", &self.endpoint.as_str() as &dyn Debug);
        match &self.basic_auth {
            Some((username, _)) => debug_redacted(
                f,
                name,
                &[endpoint, ("username", username as &dyn Debug)],
                &["password"],
            ),
            None => debug_redacted(f, name, &[endpoint], &["password"]),
        }
    }
}

/// Whether a status means "the credential was not accepted".
///
/// Both, and not one: a rejected key or password can come back as either 401 or
/// 403 depending on the server, and treating only one as rejection would silently
/// ignore the other.
pub fn is_auth_rejection(status: reqwest::StatusCode) -> bool {
    status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN
}

/// The request timeout every torrent-client HTTP client is built with.
///
/// A host that accepts the TCP connection and then stalls — a VPN namespace
/// half-up, a reverse proxy whose SCGI backend has wedged — would otherwise
/// block the sequential sync loop forever, with `/ready` still reporting
/// ready. Sixty seconds is generous for an RPC call and short enough that
/// the loop reports the stall on the same pass.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);

/// Build the `reqwest::Client` a torrent client speaks through: the shared
/// [`DEFAULT_TIMEOUT`], nothing else. One place so a client cannot forget the
/// timeout.
pub fn http_client() -> Result<reqwest::Client> {
    http_client_with_timeout(DEFAULT_TIMEOUT)
        .map_err(|e| ClientError::Config(format!("building the HTTP client: {e}")))
}

/// [`http_client`] with an explicit timeout, for callers whose round trips are
/// bounded differently from a torrent client's (gossip, gluetun, notifications).
///
/// Returns the raw `reqwest::Error` rather than [`ClientError`] — unlike
/// [`http_client`], this is also the primitive qBittorrent's and the *arr
/// client's own constructors call directly, so each can map the failure into
/// its own error type and keep its typed `reqwest::Error` source rather than
/// flattening it through `ClientError::Config` first.
pub fn http_client_with_timeout(
    timeout: Duration,
) -> std::result::Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder().timeout(timeout).build()
}

/// Wrap a transport-level failure as [`ClientError::Unreachable`], with the
/// cause chain rendered via [`error_chain`].
pub fn unreachable(kind: ClientKind, url: &str, err: &reqwest::Error) -> ClientError {
    ClientError::Unreachable {
        kind,
        url: url.to_owned(),
        detail: error_chain(err),
    }
}

/// Render a client struct's `Debug` impl with its secret fields redacted.
///
/// `fields` print as given, in order; `redacted` print as `"<redacted>"`,
/// after them.
pub fn debug_redacted(
    f: &mut std::fmt::Formatter<'_>,
    name: &str,
    fields: &[(&str, &dyn Debug)],
    redacted: &[&str],
) -> std::fmt::Result {
    let mut out = f.debug_struct(name);
    for (field_name, value) in fields {
        out.field(field_name, value);
    }
    for field_name in redacted {
        out.field(field_name, &"<redacted>");
    }
    // `finish_non_exhaustive` rather than `finish`: the omission is
    // deliberate, and rendering `..` says so to whoever reads the log
    // instead of implying this is the whole struct.
    out.finish_non_exhaustive()
}

/// A copy of `base` whose path ends in `/`, so `Url::join` appends rather than
/// replacing the last segment. This is what makes reverse-proxy subpaths
/// (`http://host/sonarr/`) work.
pub fn normalise_base(base: &Url) -> Url {
    let mut base = base.clone();
    if !base.path().ends_with('/') {
        let with_slash = format!("{}/", base.path());
        base.set_path(&with_slash);
    }
    base
}

/// The fixed RPC path under a client's web root, keeping any reverse-proxy
/// subpath the operator configured.
pub fn rpc_endpoint(base: &Url, path: &str) -> Result<Url> {
    let base = normalise_base(base);
    base.join(path)
        .map_err(|e| ClientError::Config(format!("{base} is not a usable base URL: {e}")))
}

/// The session token a stateful RPC client learned and replays on every request.
///
/// A plain mutex: only ever held for a clone or a store, never across an await. A
/// poisoned one only means another task panicked mid-store of a `String`, and a
/// stale token is what a client's own re-handshake already recovers from.
#[derive(Debug, Default)]
pub struct SessionSlot(Mutex<Option<String>>);

impl SessionSlot {
    pub fn get(&self) -> Option<String> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn set(&self, token: String) {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(token);
    }
}

/// [`TorrentSummary::content_path`] for a client that reports only a directory and
/// a name. The same thing qBittorrent reports directly, so cross-seed detection
/// behaves alike on every client. Empty when either half is unknown.
pub fn content_path(dir: &str, name: &str) -> String {
    if dir.is_empty() || name.is_empty() {
        String::new()
    } else {
        format!("{}/{name}", dir.trim_end_matches('/'))
    }
}

/// The `wanted` URLs `listed` does not already hold: what
/// [`TorrentClient::add_trackers`]' no-duplicates rule leaves to send.
pub fn missing_urls(wanted: &[Url], listed: impl Fn(&str) -> bool) -> Vec<&str> {
    wanted
        .iter()
        .map(Url::as_str)
        .filter(|url| !listed(url))
        .collect()
}

/// Which client an error or message is about.
///
/// Carried so that a failure can name the thing the operator has to go and look at,
/// rather than saying "the torrent client" and leaving them to work it out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientKind {
    QBittorrent,
    Transmission,
    Rtorrent,
    Deluge,
}

impl ClientKind {
    /// The name as an operator would write it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::QBittorrent => "qBittorrent",
            Self::Transmission => "Transmission",
            Self::Rtorrent => "rTorrent",
            Self::Deluge => "Deluge",
        }
    }

    /// What this client authenticates sharerr with, as a rejection names it.
    pub fn credential(self) -> &'static str {
        match self {
            Self::QBittorrent => "API key",
            Self::Deluge => "password",
            Self::Transmission | Self::Rtorrent => "username or password",
        }
    }

    /// What else a rejection can mean, where the client has a known trap;
    /// empty, or a sentence that starts with `. `.
    pub fn rejection_hint(self) -> &'static str {
        match self {
            Self::QBittorrent => {
                ". Check the qbittorrent.api_key entry in the vault matches the key in \
                 Options -> Web UI -> API key — rotating the key there invalidates the old \
                 one immediately. This could also be a Host-header port mismatch: \
                 qBittorrent validates the Host header's port against its own WebUI port, \
                 so reaching it through a remapped docker port or a reverse proxy on a \
                 different port is rejected the same way. API keys need qBittorrent 5.2 \
                 or newer"
            }
            Self::Transmission | Self::Rtorrent | Self::Deluge => "",
        }
    }

    /// Whether a BEP 52 hybrid torrent keeps its v1 info hash as this client's
    /// identity for it. sharerr joins its store to the client by that hash, so a
    /// client that reports a hybrid under its v2 hash instead is handed plain v1
    /// torrents. Deluge does (libtorrent 2 prefers the v2 hash); qBittorrent and
    /// Transmission keep v1, and rTorrent reads only the v1 half.
    pub fn hybrid_torrents(self) -> bool {
        match self {
            Self::QBittorrent | Self::Transmission | Self::Rtorrent => true,
            Self::Deluge => false,
        }
    }
}

impl std::fmt::Display for ClientKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What can go wrong talking to a torrent client.
///
/// The variants exist to keep apart the failures with *different fixes*.
/// "Unreachable" sends an operator to their network or their URL; "auth rejected"
/// sends them to their password. Collapsing the two into one error string is how a
/// diagnostic stops being useful.
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("{kind} at {url} could not be reached: {detail}")]
    Unreachable {
        kind: ClientKind,
        url: String,
        detail: String,
    },

    #[error("{kind} rejected the {}{}", kind.credential(), kind.rejection_hint())]
    AuthRejected { kind: ClientKind },

    #[error("{kind} refused the request: {detail}")]
    Api { kind: ClientKind, detail: String },

    #[error("{kind} sent a response this build could not read: {detail}")]
    Malformed { kind: ClientKind, detail: String },

    #[error("{0}")]
    Config(String),
}

impl ClientError {
    /// Whether this is a credential problem rather than a reachability one.
    pub fn is_auth_failure(&self) -> bool {
        matches!(self, Self::AuthRejected { .. })
    }

    /// Whether nothing answered at all.
    pub fn is_unreachable(&self) -> bool {
        matches!(self, Self::Unreachable { .. })
    }
}

/// Result alias for client operations.
pub type Result<T> = std::result::Result<T, ClientError>;

/// A torrent the client already knows about.
///
/// Deliberately not the union of every client's fields: this is what sharerr's
/// reconciliation actually reads, and a field nobody reads is a field two clients
/// have to agree about for no reason.
#[derive(Debug, Clone, PartialEq)]
pub struct TorrentSummary {
    /// Lowercase hex info hash. sharerr's join key between its store and the client.
    pub hash: String,
    pub name: String,
    /// Directory the client expects the content in — **the client's view of the
    /// filesystem**, which need not match sharerr's.
    pub save_path: String,
    /// Full path of the content: the file itself for a single-file torrent, the
    /// root directory for a multi-file one.
    ///
    /// qBittorrent reports this directly; the other clients derive it from a
    /// directory and the torrent name with [`content_path`], so cross-seed
    /// detection works alike on every client.
    pub content_path: String,
    /// Whether the client considers this complete and uploading.
    pub is_seeding: bool,
    /// Whether someone stopped (paused) this torrent in the client, so it
    /// neither uploads nor announces. Narrower than `!is_seeding`, which is
    /// also true while a torrent is checking or downloading.
    pub is_stopped: bool,
    /// Uploaded ÷ downloaded, as the client itself computes it for this specific
    /// torrent. `None` only on a genuine read/parse failure — every supported
    /// backend can report this, unlike [`Self::ratio_limit`].
    pub ratio: Option<f64>,
    /// The per-torrent seed-ratio limit the client is actually enforcing on this
    /// torrent, when it can express one as a plain number. `None` covers three
    /// different backend realities, deliberately not distinguished here: no limit
    /// is set on this torrent, the client falls back to its own global default, or
    /// (rTorrent) the backend has no per-torrent ratio-limit RPC at all — see the
    /// module docs on `sharerr_rtorrent`.
    pub ratio_limit: Option<f64>,
    /// The per-torrent upload cap the client is enforcing, in KiB/s, when it
    /// reports one. `None` is the same three-way ambiguity as
    /// [`Self::ratio_limit`]: no cap, the global default, or a backend
    /// (rTorrent) whose list call cannot report the throttle's rate.
    pub upload_limit_kib: Option<u64>,
}

/// An operator's seeding goal for one torrent, as [`TorrentClient::set_limits`]
/// applies it. `None` on either field means **no opinion**: that field is
/// left exactly as the client has it, never cleared. An operator who tunes a
/// limit by hand in the client, with nothing configured in sharerr, must
/// not have it undone on the next pass — so removing a goal from `[seeding]`
/// stops sharerr restating it, and clearing it off a torrent is done in the
/// client, the same as for a torrent added by hand.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct SeedingLimits {
    /// Per-torrent upload cap in KiB/s.
    pub upload_limit_kib: Option<u64>,
    /// Seed-ratio goal.
    pub ratio_limit: Option<f64>,
}

impl SeedingLimits {
    /// Whether there is anything here to apply at all.
    pub fn is_empty(&self) -> bool {
        self.upload_limit_kib.is_none() && self.ratio_limit.is_none()
    }

    /// Whether `reported` — what a client's [`TorrentClient::list`] says a
    /// torrent is held to — already satisfies every field this goal has an
    /// opinion on. A `None` here matches anything; a `None` on the reported
    /// side against a `Some` here does not.
    pub fn matches(&self, reported: &TorrentSummary) -> bool {
        let cap_ok = match self.upload_limit_kib {
            None => true,
            Some(want) => reported.upload_limit_kib == Some(want),
        };
        let ratio_ok = match self.ratio_limit {
            None => true,
            Some(want) => reported
                .ratio_limit
                .is_some_and(|have| (have - want).abs() < 0.001),
        };
        cap_ok && ratio_ok
    }
}

/// One file inside a torrent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TorrentFileEntry {
    /// Path relative to the torrent's save path.
    pub name: String,
    pub size: u64,
}

/// A request to seed content that already exists on disk.
///
/// `save_path` is the single most important field and the easiest to get wrong: it
/// is the directory **as the torrent client sees it**, which on a containerised
/// setup is usually not the path sharerr used to read the file. Getting it wrong
/// does not fail loudly — the client simply re-downloads, or sits at 0%.
#[derive(Debug, Clone)]
pub struct AddRequest<'a> {
    /// The `.torrent` file's bytes.
    pub data: &'a [u8],
    /// The torrent's info hash, lowercase hex. The caller always has this —
    /// it built the `.torrent` file — so a client implementation that needs
    /// to address the torrent it just added (rTorrent, to attach a
    /// per-torrent throttle) can use it directly instead of guessing which
    /// of the client's torrents was the one just added.
    pub info_hash: &'a str,
    /// Filename for the upload. Cosmetic, but clients log it.
    pub filename: &'a str,
    /// Directory holding the existing content, as the *client* sees it. For a
    /// multi-file torrent, the parent of [`Self::root_folder`].
    pub save_path: &'a str,
    /// A multi-file torrent's root directory name, inside `save_path`. `None`
    /// for a single-file torrent. Only a client whose add call takes the
    /// content's own directory rather than its parent needs this (rTorrent).
    pub root_folder: Option<&'a str>,
    /// qBittorrent's category; Transmission has no equivalent and folds it into
    /// labels.
    pub category: Option<&'a str>,
    /// Comma-separated for qBittorrent, a label list for Transmission.
    pub tags: Option<&'a str>,
    /// Skip the hash check.
    ///
    /// Default `false`: the client verifies what is already on disk, finds it
    /// complete, and seeds. `true` is faster on a large library and will happily
    /// seed mismatched data if the path is wrong.
    pub skip_checking: bool,
    /// The seeding goal, applied at add time. The one exception to this trait's
    /// "ratios and scheduling belong to the client" rule at the module level:
    /// sharerr states the goal here (and restates it through
    /// [`TorrentClient::set_limits`] if the configured goal later changes), and
    /// the client's own seeding engine enforces it from then on — sharerr never
    /// polls for it.
    pub limits: SeedingLimits,
}

impl<'a> AddRequest<'a> {
    pub fn new(data: &'a [u8], info_hash: &'a str, filename: &'a str, save_path: &'a str) -> Self {
        Self {
            data,
            info_hash,
            filename,
            save_path,
            root_folder: None,
            category: None,
            tags: None,
            skip_checking: false,
            limits: SeedingLimits::default(),
        }
    }

    /// Name a multi-file torrent's root directory, inside the save path.
    pub fn root_folder(mut self, root: &'a str) -> Self {
        self.root_folder = Some(root);
        self
    }

    /// Set the category the client files this torrent under.
    pub fn category(mut self, category: &'a str) -> Self {
        self.category = Some(category);
        self
    }

    /// Set the tags applied alongside the category.
    pub fn tags(mut self, tags: &'a str) -> Self {
        self.tags = Some(tags);
        self
    }

    /// Skip the hash check on add. See the field docs before setting this.
    pub fn skip_checking(mut self, skip: bool) -> Self {
        self.skip_checking = skip;
        self
    }

    /// Cap this torrent's upload speed at `kib` KiB/s, from the moment it is
    /// added.
    pub fn upload_limit_kib(mut self, kib: u64) -> Self {
        self.limits.upload_limit_kib = Some(kib);
        self
    }

    /// Set this torrent's seed-ratio goal, from the moment it is added.
    pub fn ratio_limit(mut self, ratio: f64) -> Self {
        self.limits.ratio_limit = Some(ratio);
        self
    }

    /// Set this torrent's whole seeding goal, from the moment it is added.
    pub fn limits(mut self, limits: SeedingLimits) -> Self {
        self.limits = limits;
        self
    }

    /// The tags as a list, however the caller joined them.
    pub fn tag_list(&self) -> Vec<&str> {
        split_tags(self.tags.unwrap_or_default())
    }
}

/// Everything sharerr asks of a torrent client.
///
/// `Send + Sync + Debug` because it is held in an `Arc` inside the reconciliation
/// loop and logged when things go wrong.
#[async_trait]
pub trait TorrentClient: Send + Sync + Debug {
    /// Which client this is, for messages that need to name it.
    fn kind(&self) -> ClientKind;

    /// Establish a session, if the protocol has one.
    ///
    /// Called explicitly rather than lazily so that "reached it but the password is
    /// wrong" and "could not reach it" can be reported separately — an implicit
    /// login reports them identically, and they have different fixes.
    ///
    /// A client with no login call proves both by asking its version, the
    /// cheapest call that needs them.
    async fn login(&self) -> Result<()> {
        self.version().await.map(|_| ())
    }

    /// The client's version string. Proof of both reachability and authentication.
    async fn version(&self) -> Result<String>;

    /// Every torrent the client knows about.
    async fn list(&self) -> Result<Vec<TorrentSummary>>;

    /// The files inside one torrent.
    async fn files(&self, hash: &str) -> Result<Vec<TorrentFileEntry>>;

    /// Seed content that already exists, from where it already is.
    ///
    /// The whole point of this trait. An implementation that moves, copies, or
    /// renames the data is wrong, however convenient its API makes it.
    async fn add(&self, request: &AddRequest<'_>) -> Result<()>;

    /// Stop seeding a torrent **without deleting its data**.
    ///
    /// Every client can delete the content on removal and most make it easy;
    /// sharerr never wants that. The media belongs to the operator and predates
    /// sharerr knowing about it.
    async fn remove(&self, hash: &str) -> Result<()>;

    /// Replace an existing torrent's tracker list with `urls`, one tier each,
    /// most-preferred first.
    ///
    /// This is what keeps an already-added torrent announcing somewhere alive
    /// after the advertised endpoint rotates — without it, every torrent added
    /// before a VPN reconnect keeps announcing to the dead address until it is
    /// removed and re-added.
    async fn set_trackers(&self, hash: &str, urls: &[Url]) -> Result<()>;

    /// Add `urls` to an existing torrent's tracker list **without removing
    /// anything already on it**, one tier each, ahead of what is there.
    ///
    /// The additive counterpart to [`Self::set_trackers`], and the only one of
    /// the two that may be pointed at a torrent sharerr did not create. A
    /// pre-existing torrent that already covers a file gets reused rather than
    /// duplicated, and it needs sharerr's tracker in its list to announce
    /// there — but its own trackers are the operator's, and replacing them
    /// would be sharerr rearranging something it does not own.
    ///
    /// Adding a URL the torrent already has must be a no-op, not a duplicate
    /// entry: this runs again on every pass that re-seeds the item.
    async fn add_trackers(&self, hash: &str, urls: &[Url]) -> Result<()>;

    /// Apply the `Some` fields of `limits` to a torrent the client already
    /// holds; a `None` field is left untouched (see [`SeedingLimits`]). With
    /// both `None` this is a no-op that never reaches the wire.
    ///
    /// The retroactive half of [`AddRequest::upload_limit_kib`] and
    /// [`AddRequest::ratio_limit`]. Only ever pointed at a torrent sharerr
    /// created: a torrent it adopted carries the operator's own limits, and
    /// rewriting those would be the same overreach as replacing their
    /// trackers. A client that cannot express one of the two (rTorrent has
    /// no per-torrent ratio) applies what it can and logs the rest, matching
    /// what its `add` does.
    async fn set_limits(&self, hash: &str, limits: &SeedingLimits) -> Result<()> {
        self.set_limits_many(&[hash], limits).await
    }

    /// [`Self::set_limits`] for several torrents sharing one goal, in as few
    /// requests as the client allows.
    async fn set_limits_many(&self, hashes: &[&str], limits: &SeedingLimits) -> Result<()> {
        if limits.is_empty() || hashes.is_empty() {
            return Ok(());
        }
        self.apply_limits(hashes, limits).await?;
        tracing::info!(
            torrents = hashes.len(),
            ?limits,
            "applied the configured seeding limits"
        );
        Ok(())
    }

    /// [`Self::set_limits_many`] with at least one field set and one hash:
    /// the client's own call.
    async fn apply_limits(&self, hashes: &[&str], limits: &SeedingLimits) -> Result<()>;

    /// Whether the client lists `name` among its categories, for a client
    /// whose categories exist apart from the torrents filed under them
    /// (qBittorrent); `Ok(None)` from one whose labels need no creating.
    async fn has_category(&self, _name: &str) -> Result<Option<bool>> {
        Ok(None)
    }

    /// Create the category `name`, for a client [`Self::has_category`]
    /// answers for; a no-op elsewhere.
    async fn create_category(&self, _name: &str) -> Result<()> {
        Ok(())
    }

    /// The `.torrent` bytes for a torrent the client already holds.
    ///
    /// `Ok(None)` — not an error — from a client whose API cannot produce
    /// them. Only qBittorrent has a call that returns the file itself;
    /// Transmission and rTorrent can each name a path to it on the daemon's
    /// own filesystem, which is not necessarily a filesystem sharerr can read.
    ///
    /// sharerr needs these for a torrent it is adopting rather than creating:
    /// the feed serves downloads out of its own `.torrent` cache, so a torrent
    /// with nothing cached under its infohash is a release every friend gets a
    /// 404 for.
    async fn export(&self, _hash: &str) -> Result<Option<Vec<u8>>> {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn the_error_variants_that_have_different_fixes_stay_apart() {
        let unreachable = ClientError::Unreachable {
            kind: ClientKind::Transmission,
            url: "http://box:9091".to_owned(),
            detail: "connection refused".to_owned(),
        };
        let rejected = ClientError::AuthRejected {
            kind: ClientKind::Transmission,
        };

        assert!(unreachable.is_unreachable() && !unreachable.is_auth_failure());
        assert!(rejected.is_auth_failure() && !rejected.is_unreachable());
    }

    /// An error must name the client, or an operator running two of them cannot
    /// tell which one to go and look at.
    #[test]
    fn an_error_names_the_client_it_is_about() {
        let err = ClientError::AuthRejected {
            kind: ClientKind::Transmission,
        };
        assert!(err.to_string().contains("Transmission"), "{err}");
    }

    #[test]
    fn tags_split_the_way_every_client_expects_to_receive_them() {
        let data = b"x";
        let request =
            AddRequest::new(data, "abc123", "a.torrent", "/downloads").tags("sharerr, shared ,");
        assert_eq!(request.tag_list(), vec!["sharerr", "shared"]);
    }

    #[test]
    fn a_request_with_no_tags_has_no_tags_rather_than_one_empty_one() {
        let data = b"x";
        assert!(
            AddRequest::new(data, "abc123", "a.torrent", "/downloads")
                .tag_list()
                .is_empty()
        );
    }

    /// The default is the safe one: verify what is on disk.
    #[test]
    fn the_default_verifies() {
        let data = b"x";
        let request = AddRequest::new(data, "abc123", "a.torrent", "/downloads");
        assert!(!request.skip_checking, "skipping the check must be opt-in");
    }

    /// The cause chain is the whole reason this helper exists: reqwest's own
    /// `Display` stops before the part that names what went wrong.
    #[test]
    fn the_cause_chain_is_appended_without_repeating_itself() {
        #[derive(Debug)]
        struct Inner;
        impl std::fmt::Display for Inner {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "connection refused")
            }
        }
        impl std::error::Error for Inner {}

        #[derive(Debug)]
        struct Outer;
        impl std::fmt::Display for Outer {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "error sending request")
            }
        }
        impl std::error::Error for Outer {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&Inner)
            }
        }

        assert_eq!(
            error_chain(&Outer),
            "error sending request: connection refused"
        );
    }

    /// A parent that already interpolates its source must not say it twice.
    #[test]
    fn an_already_interpolated_cause_is_not_repeated() {
        #[derive(Debug)]
        struct Inner;
        impl std::fmt::Display for Inner {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "refused")
            }
        }
        impl std::error::Error for Inner {}

        #[derive(Debug)]
        struct Outer;
        impl std::fmt::Display for Outer {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "sending request: refused")
            }
        }
        impl std::error::Error for Outer {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&Inner)
            }
        }

        assert_eq!(error_chain(&Outer), "sending request: refused");
    }

    /// Both statuses that mean a credential was rejected must be treated alike.
    #[test]
    fn both_statuses_that_mean_the_credential_was_rejected_are_treated_alike() {
        assert!(is_auth_rejection(reqwest::StatusCode::UNAUTHORIZED));
        assert!(is_auth_rejection(reqwest::StatusCode::FORBIDDEN));
        assert!(!is_auth_rejection(reqwest::StatusCode::OK));
        assert!(!is_auth_rejection(reqwest::StatusCode::NOT_FOUND));
    }

    fn reported(upload_limit_kib: Option<u64>, ratio_limit: Option<f64>) -> TorrentSummary {
        TorrentSummary {
            hash: "abc".to_owned(),
            name: String::new(),
            save_path: String::new(),
            content_path: String::new(),
            is_seeding: true,
            is_stopped: false,
            ratio: None,
            ratio_limit,
            upload_limit_kib,
        }
    }

    /// `matches` is what keeps the retroactive apply off the wire on the
    /// common pass: every field the goal has an opinion on must agree; a
    /// field it has no opinion on matches whatever the client holds.
    #[test]
    fn seeding_limits_match_when_every_stated_field_agrees() {
        let goal = SeedingLimits {
            upload_limit_kib: Some(500),
            ratio_limit: Some(2.0),
        };
        assert!(goal.matches(&reported(Some(500), Some(2.0))));
        assert!(
            goal.matches(&reported(Some(500), Some(2.0004))),
            "float slack"
        );
        assert!(!goal.matches(&reported(None, Some(2.0))));
        assert!(!goal.matches(&reported(Some(500), None)));
        assert!(!goal.matches(&reported(Some(400), Some(2.0))));

        let cap_only = SeedingLimits {
            upload_limit_kib: Some(500),
            ratio_limit: None,
        };
        assert!(
            cap_only.matches(&reported(Some(500), Some(3.0))),
            "a ratio sharerr has no opinion on is the operator's"
        );

        let ratio_only = SeedingLimits {
            upload_limit_kib: None,
            ratio_limit: Some(2.0),
        };
        assert!(!cap_only.is_empty() && !ratio_only.is_empty());

        let none = SeedingLimits::default();
        assert!(none.is_empty());
        assert!(none.matches(&reported(None, None)));
        assert!(
            none.matches(&reported(Some(500), Some(3.0))),
            "no goal at all never touches a torrent"
        );
    }

    #[test]
    fn an_error_body_is_clamped_by_characters() {
        assert_eq!(clamp_body("short"), "short");
        let long = "é".repeat(MAX_ERROR_BODY + 10);
        assert_eq!(clamp_body(&long).chars().count(), MAX_ERROR_BODY);
    }

    #[test]
    fn a_status_is_success_an_auth_rejection_or_an_api_error_naming_the_call() {
        let kind = ClientKind::Transmission;
        assert!(check_status(kind, reqwest::StatusCode::OK, "torrent-get").is_ok());
        assert!(
            check_status(kind, reqwest::StatusCode::UNAUTHORIZED, "torrent-get")
                .unwrap_err()
                .is_auth_failure()
        );
        let err = check_status(kind, reqwest::StatusCode::BAD_GATEWAY, "torrent-get")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("HTTP 502") && err.contains("torrent-get"),
            "{err}"
        );
    }

    #[test]
    fn the_small_shared_helpers_keep_their_edge_cases() {
        assert!(single_tag(String::new()).is_empty());
        assert_eq!(single_tag("sharerr".to_owned()), vec!["sharerr"]);

        assert_eq!(content_path("/downloads/", "ep.mkv"), "/downloads/ep.mkv");
        assert_eq!(content_path("", "ep.mkv"), "");
        assert_eq!(content_path("/downloads", ""), "");

        let wanted = [
            Url::parse("http://a.example/announce").unwrap(),
            Url::parse("http://b.example/announce").unwrap(),
        ];
        let missing = missing_urls(&wanted, |url| url.starts_with("http://a."));
        assert_eq!(missing, vec!["http://b.example/announce"]);

        let slot = SessionSlot::default();
        assert_eq!(slot.get(), None);
        slot.set("token-1".to_owned());
        assert_eq!(slot.get().as_deref(), Some("token-1"));
    }

    #[test]
    fn only_deluge_is_handed_plain_v1_torrents() {
        assert!(!ClientKind::Deluge.hybrid_torrents());
        for kind in [
            ClientKind::QBittorrent,
            ClientKind::Transmission,
            ClientKind::Rtorrent,
        ] {
            assert!(kind.hybrid_torrents(), "{kind:?}");
        }
    }

    /// Answers `version` with an error and counts `apply_limits` calls, so
    /// the trait's default methods can be told apart from a no-op.
    #[derive(Debug, Default)]
    struct DefaultsProbe {
        applied: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl TorrentClient for DefaultsProbe {
        fn kind(&self) -> ClientKind {
            ClientKind::Transmission
        }
        async fn version(&self) -> Result<String> {
            Err(ClientError::AuthRejected { kind: self.kind() })
        }
        async fn list(&self) -> Result<Vec<TorrentSummary>> {
            Ok(Vec::new())
        }
        async fn files(&self, _: &str) -> Result<Vec<TorrentFileEntry>> {
            Ok(Vec::new())
        }
        async fn add(&self, _: &AddRequest<'_>) -> Result<()> {
            Ok(())
        }
        async fn remove(&self, _: &str) -> Result<()> {
            Ok(())
        }
        async fn set_trackers(&self, _: &str, _: &[Url]) -> Result<()> {
            Ok(())
        }
        async fn add_trackers(&self, _: &str, _: &[Url]) -> Result<()> {
            Ok(())
        }
        async fn apply_limits(&self, _: &[&str], _: &SeedingLimits) -> Result<()> {
            self.applied
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
    }

    #[tokio::test]
    async fn the_default_methods_log_in_by_version_skip_empty_limits_and_export_nothing() {
        let client = DefaultsProbe::default();
        assert!(client.login().await.unwrap_err().is_auth_failure());

        client
            .set_limits("abc", &SeedingLimits::default())
            .await
            .unwrap();
        let cap = SeedingLimits {
            upload_limit_kib: Some(500),
            ratio_limit: None,
        };
        client.set_limits("abc", &cap).await.unwrap();
        assert_eq!(client.applied.load(std::sync::atomic::Ordering::SeqCst), 1);

        assert_eq!(client.export("abc").await.unwrap(), None);
    }

    /// A subpath base must keep its prefix once normalised, or a reverse-proxied
    /// client would have its last segment replaced by `Url::join`.
    #[test]
    fn a_normalised_subpath_base_keeps_its_prefix() {
        let base = Url::parse("http://host/qbit").unwrap();
        let normalised = normalise_base(&base);
        assert_eq!(normalised.as_str(), "http://host/qbit/");
        assert_eq!(
            normalise_base(&normalised).as_str(),
            "http://host/qbit/",
            "an already-normalised base must pass through unchanged"
        );
    }
}
