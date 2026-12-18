//! The service checks `doctor` and the web UI both run, decided in one place.
//!
//! # Why this exists
//!
//! `sharerr doctor` and the settings page's "Test connection" button ask the same
//! questions of the same services. "Tag exists but nothing carries it" and "no tag
//! named X exists there yet" are not two phrasings of one finding — they are two
//! distinct states with different fixes, and a single implementation must report
//! the one that actually applies.
//!
//! So the decision lives here and the wording lives with the caller. This module
//! answers *what is true*; [`crate::commands::doctor`] and [`crate::web::probe`]
//! each render that their own way, because a terminal report and an inline badge
//! genuinely want different sentences. What they can no longer do is disagree about
//! the facts.
//!
//! # What is deliberately not here
//!
//! The checks only `doctor` runs — the vault's key inventory, the database, the
//! tracker endpoint, the gluetun control server — stay in
//! [`crate::commands::doctor`]; the web UI has no equivalent to keep in
//! agreement with.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use secrecy::SecretString;
use sharerr_arr::{ArrClient, Discovered};
use sharerr_client::{ClientKind, TorrentClient};
use sharerr_core::config::{TorrentBackend, TorrentClientConfig};
use sharerr_core::paths::{PathResolver, ResolvedPaths};
use sharerr_core::{Config, MediaSource};
use sharerr_deluge::DelugeClient;
use sharerr_qbit::QbitClient;
use sharerr_rtorrent::RtorrentClient;
use sharerr_transmission::TransmissionClient;
use url::Url;

use sharerr_client::error_chain;

/// What a Sonarr or Radarr instance turned out to be.
///
/// Ordered roughly as the checks run, and deliberately distinguishes
/// [`Self::TagMissing`] from [`Self::TagUnused`] — conflating them is the exact
/// drift this module was created to end. They have different fixes: create the tag,
/// versus apply the tag you already created.
#[derive(Debug)]
pub enum ArrOutcome {
    /// No URL in the config, so there is nothing to contact.
    NotConfigured,
    /// The API key is not in the vault yet.
    NoCredential,
    /// The vault itself would not open, or the key could not be read.
    CredentialUnreadable(String),
    /// The URL is not usable as an *arr base address.
    BadUrl(String),
    /// Nothing answered.
    Unreachable(String),
    /// Something answered and rejected the key.
    AuthRejected,
    /// Answered, but the request failed for some other reason.
    Failed(String),
    /// Reachable and authenticated, but no tag with that label exists.
    TagMissing { version: String },
    /// The tag exists, and nothing carries it.
    TagUnused { version: String },
    /// Everything is in order.
    Ready {
        version: String,
        app_name: String,
        items: Vec<Discovered>,
    },
}

impl ArrOutcome {
    /// The discovered files, if the check got that far.
    ///
    /// Every other state yields nothing, which is the honest answer: a service that
    /// could not be reached contributed no files, and callers summing across
    /// services want that to be an empty list rather than an error to handle.
    pub fn items(&self) -> &[Discovered] {
        match self {
            Self::Ready { items, .. } => items,
            _ => &[],
        }
    }
}

/// Contact one *arr instance and establish everything sharerr needs from it.
///
/// `api_key` is `None` when the vault has no entry, and `Err` when the vault could
/// not be read at all — a distinction worth keeping, because the first is a field to
/// fill in and the second is usually a missing environment variable.
pub async fn check_arr(
    kind: MediaSource,
    url: Option<&Url>,
    api_key: Result<Option<SecretString>, String>,
    tag: &str,
) -> ArrOutcome {
    let Some(url) = url else {
        return ArrOutcome::NotConfigured;
    };

    let api_key = match api_key {
        Ok(Some(api_key)) => api_key,
        Ok(None) => return ArrOutcome::NoCredential,
        Err(reason) => return ArrOutcome::CredentialUnreadable(reason),
    };

    let client = match ArrClient::new(kind, url, api_key) {
        Ok(client) => client,
        Err(err) => return ArrOutcome::BadUrl(error_chain(&err)),
    };

    // Reachability and authentication first: every later check would report the
    // same underlying problem in a less useful way.
    let status = match client.system_status().await {
        Ok(status) => status,
        Err(err) if err.is_auth_failure() => return ArrOutcome::AuthRejected,
        Err(err) if err.is_unreachable() => return ArrOutcome::Unreachable(error_chain(&err)),
        Err(err) => return ArrOutcome::Failed(error_chain(&err)),
    };

    let version = status.version;
    let app_name = if status.app_name.is_empty() {
        kind.as_str().to_owned()
    } else {
        status.app_name
    };

    // Both tag questions are asked, every time — the id from the first answer
    // feeds the walk, so the `/tag` list is fetched once.
    let Ok(tag_id) = client.tag_id(tag).await else {
        return ArrOutcome::TagMissing { version };
    };

    match client.discover_with_tag_id(tag_id).await {
        Ok(items) if items.is_empty() => ArrOutcome::TagUnused { version },
        Ok(items) => ArrOutcome::Ready {
            version,
            app_name,
            items,
        },
        Err(err) => ArrOutcome::Failed(error_chain(&err)),
    }
}

/// How the tagged files resolve across the three views of the library.
///
/// This is the check most likely to explain "sharerr does nothing": the services
/// can all be reachable, the tag can be right, and every file can still be
/// invisible because the *arr view and sharerr's mount do not line up.
///
/// It lived only in `doctor` and so was only ever available from a shell. The
/// summary is computed here so the web UI can show it too, without either copy
/// deciding for itself what "unmapped" means.
#[derive(Debug, Default)]
pub struct PathReport {
    /// How many `[[path_map]]` rules are configured.
    pub rules: usize,
    /// How many tagged files were examined.
    pub checked: usize,
    /// Files that matched no rule and passed through unchanged. Only meaningful
    /// when at least one rule exists — with none, everything passes through by
    /// design.
    pub unmapped: usize,
    /// Files that do not exist at the path sharerr resolved them to. This is the
    /// finding that matters: sharerr cannot build a torrent for a file it cannot
    /// open.
    pub missing: Vec<std::path::PathBuf>,
    /// Paths that could not be resolved at all, with the reason.
    pub invalid: Vec<String>,
    /// One worked example, for showing what the mapping actually does.
    pub sample: Option<ResolvedPaths>,
}

impl PathReport {
    /// Whether anything here stops sharerr sharing a file.
    pub fn is_failure(&self) -> bool {
        !self.missing.is_empty() || !self.invalid.is_empty()
    }

    /// Files that resolved to something readable.
    pub fn readable(&self) -> usize {
        self.checked
            .saturating_sub(self.missing.len())
            .saturating_sub(self.invalid.len())
    }
}

/// Resolve every discovered file through the configured mapping and summarise it.
///
/// Touches the filesystem — `exists()` per file — which is the entire point: a
/// mapping that looks plausible and resolves to nothing is the failure being
/// hunted. Only sharerr's own view can be checked this way; the qBittorrent view
/// is another container's filesystem and has to be verified against qBittorrent.
pub fn check_paths(config: &Config, discovered: &[Discovered]) -> PathReport {
    check_paths_of(
        config.path_map.len(),
        &config.resolver(),
        discovered
            .iter()
            .map(|item| (item.source, item.arr_path.as_path())),
    )
}

/// [`check_paths`] over just the two things it needs per file — where the
/// path came from and the path itself — so a caller that already holds the
/// discovered items borrowed elsewhere (see [`snapshot`]) does not have to
/// clone every one of them, and the whole `Config`, to run the walk on a
/// blocking thread.
pub fn check_paths_of<'a>(
    rules: usize,
    resolver: &PathResolver,
    items: impl IntoIterator<Item = (MediaSource, &'a Path)>,
) -> PathReport {
    let mut report = PathReport {
        rules,
        ..PathReport::default()
    };

    for (source, arr_path) in items {
        report.checked += 1;
        match resolver.resolve_for(source, arr_path) {
            Ok(paths) => {
                // "Matched no rule" is the normal case for a directory item,
                // not the warning sign it is for a path another container
                // reported.
                if !paths.mapping_applied && source != MediaSource::Directory {
                    report.unmapped += 1;
                }
                if !paths.sharerr.exists() {
                    report.missing.push(paths.sharerr.clone());
                }
                if report.sample.is_none() {
                    report.sample = Some(paths);
                }
            }
            Err(err) => report.invalid.push(error_chain(&err)),
        }
    }

    report
}

/// What `[[library]]` scanning produced — distinguishing a completed scan
/// (however many libraries turned out empty, missing, or unreadable) from
/// the blocking scan task itself panicking partway through. See
/// [`snapshot`]'s docs for why that distinction has to survive out of this
/// function rather than being flattened away.
#[derive(Debug)]
pub enum LibraryScan {
    Scanned(Vec<(sharerr_core::config::LibraryConfig, DirOutcome)>),
    /// The blocking scan task panicked. Carries the panic's message.
    Panicked(String),
}

/// Everything [`snapshot`] gathers, unrendered.
#[derive(Debug)]
pub struct Snapshot {
    pub sources: Vec<(MediaSource, ArrOutcome)>,
    pub libraries: LibraryScan,
    pub paths: PathReport,
}

/// Probe every configured *arr source and scan every `[[library]]`
/// directory, then resolve everything either found through the path
/// mapping — the full gather both `web::diagnostics::gather` and
/// `web::topology::gather` need before they can render their own view of
/// "is this instance healthy".
///
/// One function used by both is what keeps the two pages from drifting: a
/// panicked library scan reads the same on the diagnostics page and the
/// topology page, rather than producing a synthetic "did not complete" line
/// on one and silently vanishing from the other. Same shape as
/// [`resolve_torrent_credential`] for credential resolution.
///
/// The arr probes (network) and the library scan (filesystem) touch
/// disjoint state, so they run concurrently rather than one after the
/// other — wall time is the slower of the two, not their sum.
/// Path-checking still runs after both: it needs everything either phase
/// discovered.
pub async fn snapshot(
    config: &Config,
    secret: &impl Fn(&'static str) -> Result<Option<SecretString>, String>,
) -> Snapshot {
    let sources_fut = async {
        futures::future::join_all(
            config
                .configured_sources()
                .into_iter()
                // `configured_sources` yields only *arr apps, each of which has a key.
                .filter_map(|kind| {
                    sharerr_core::config::secret_keys::credential_for(kind).map(|key| (kind, key))
                })
                .map(|(kind, key)| {
                    let api_key = secret(key);
                    async move {
                        let url = config.service(kind).map(|s| &s.url);
                        (kind, check_arr(kind, url, api_key, &config.tag).await)
                    }
                }),
        )
        .await
    };

    let (sources, libraries) = tokio::join!(sources_fut, scan_libraries(config.library.clone()));

    let libraries = match libraries {
        Ok(scanned) => LibraryScan::Scanned(scanned),
        // A panicked scan must not make a configured [[library]] install look
        // identical to one with no libraries at all — see `LibraryScan`.
        Err(err) => LibraryScan::Panicked(err.to_string()),
    };

    // Only the source and path of each item cross to the blocking thread —
    // the items themselves stay borrowed by the outcomes returned below.
    let scanned_items = match &libraries {
        LibraryScan::Scanned(scanned) => scanned.as_slice(),
        LibraryScan::Panicked(_) => &[],
    };
    let discovered: Vec<(MediaSource, PathBuf)> = sources
        .iter()
        .flat_map(|(_, outcome)| outcome.items())
        .chain(
            scanned_items
                .iter()
                .flat_map(|(_, outcome)| outcome.items()),
        )
        .map(|item| (item.source, item.arr_path.clone()))
        .collect();

    // Filesystem-bound too, and depends on everything either phase above
    // discovered, so it cannot start until both are done.
    let paths = {
        let rules = config.path_map.len();
        let resolver = config.resolver();
        tokio::task::spawn_blocking(move || {
            check_paths_of(
                rules,
                &resolver,
                discovered
                    .iter()
                    .map(|(source, path)| (*source, path.as_path())),
            )
        })
        .await
        // A panicked walk renders as an empty report rather than a 500;
        // the source/library lines still carry the useful half of the page.
        .unwrap_or_default()
    };

    Snapshot {
        sources,
        libraries,
        paths,
    }
}

/// Whether one advertised address actually accepts a connection.
///
/// Deliberately a *TCP* connect and nothing more: an HTTP request would need
/// a credential for the feed and would confuse "the port is closed" with "the
/// port is open and answered 401", which have completely different fixes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReachOutcome {
    /// Nothing to dial — no advertised address is configured yet.
    NotConfigured,
    /// The address is set but could not be parsed into a host and port.
    Unusable(String),
    Reachable,
    Refused(String),
    TimedOut,
}

impl ReachOutcome {
    /// Whether this is a clean pass. A refusal is deliberately *not* a
    /// failure worth alarming over on its own — see [`check_reachable`].
    pub fn is_reachable(&self) -> bool {
        matches!(self, Self::Reachable)
    }
}

/// How long to wait for the connect before calling it a timeout.
const REACH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Dial `base`'s host and port and report what happened.
///
/// The caveat that shapes every message built from this: an instance dialling
/// its *own* public address from inside its own network is exercising NAT
/// hairpinning, which plenty of routers simply do not do — so a failure here
/// means "could not confirm", never "your port is closed". That is also why
/// the check is opt-in (`[checks] reachability`) rather than always-on.
pub async fn check_reachable(base: Option<&Url>) -> ReachOutcome {
    let Some(base) = base else {
        return ReachOutcome::NotConfigured;
    };
    let target = match dial_target(base) {
        Ok(target) => target,
        Err(reason) => return ReachOutcome::Unusable(reason),
    };

    match tokio::time::timeout(REACH_TIMEOUT, tokio::net::TcpStream::connect(&target)).await {
        Ok(Ok(_)) => ReachOutcome::Reachable,
        Ok(Err(err)) => ReachOutcome::Refused(err.to_string()),
        Err(_) => ReachOutcome::TimedOut,
    }
}

/// The `host:port` a connection to `base` dials.
///
/// An IPv6 literal arrives bracketed from the URL and unbracketed from the resolver,
/// so the brackets come off before either is dialled.
pub fn dial_target(base: &Url) -> Result<String, String> {
    let host = base
        .host_str()
        .ok_or_else(|| format!("{base} has no host"))?;
    let port = base
        .port_or_known_default()
        .ok_or_else(|| format!("{base} has no port"))?;
    Ok(format!("{}:{port}", host.trim_matches(['[', ']'])))
}

/// What a `[[library]]` directory turned out to be.
///
/// The same decide-once contract as [`ArrOutcome`]: `doctor`, the settings
/// probe, and the diagnostics page each word these their own way, but cannot
/// disagree about which condition they found.
#[derive(Debug)]
pub enum DirOutcome {
    /// The path does not exist as sharerr sees it.
    Missing,
    /// The path exists but is not a directory.
    NotADirectory,
    /// The walk failed partway — permissions, usually. Carries the reason.
    Unreadable(String),
    /// A perfectly good directory with nothing shareable in it.
    Empty,
    /// Scanned. `skipped` counts media files whose names could not be
    /// classified; they are reported rather than shared.
    Ready {
        skipped: usize,
        items: Vec<Discovered>,
    },
}

impl DirOutcome {
    /// The discovered files, if the scan got that far — same honest-empty
    /// contract as [`ArrOutcome::items`].
    pub fn items(&self) -> &[Discovered] {
        match self {
            Self::Ready { items, .. } => items,
            _ => &[],
        }
    }
}

/// Scan one `[[library]]` directory and establish what sharerr would share.
pub async fn scan_libraries(
    libraries: Vec<sharerr_core::config::LibraryConfig>,
) -> Result<Vec<(sharerr_core::config::LibraryConfig, DirOutcome)>, tokio::task::JoinError> {
    // Filesystem-bound, off the async loop: a container pinned to one CPU has
    // exactly one runtime worker, and a slow mount must not stall /health and
    // every other request for the duration of the walk.
    tokio::task::spawn_blocking(move || {
        libraries
            .into_iter()
            .map(|library| {
                let outcome = check_library(&library);
                (library, outcome)
            })
            .collect()
    })
    .await
}

pub fn check_library(library: &sharerr_core::config::LibraryConfig) -> DirOutcome {
    use crate::library::ScanError;

    match crate::library::scan(library) {
        Ok(outcome) if outcome.items.is_empty() && outcome.skipped == 0 => DirOutcome::Empty,
        Ok(outcome) => DirOutcome::Ready {
            skipped: outcome.skipped,
            items: outcome.items,
        },
        Err(ScanError::Missing(_)) => DirOutcome::Missing,
        Err(ScanError::NotADirectory(_)) => DirOutcome::NotADirectory,
        // `scan` refuses an empty root — it is what an unmounted bind mount
        // looks like, and scanning it to nothing would withdraw everything.
        // The probes report it as "empty" rather than as a scan failure.
        Err(ScanError::Empty(_)) => DirOutcome::Empty,
        Err(err @ ScanError::NotAbsolute(_)) => DirOutcome::Unreadable(err.to_string()),
        Err(ScanError::Unreadable { source, .. }) => DirOutcome::Unreadable(source.to_string()),
    }
}

/// What the torrent client turned out to be.
#[derive(Debug)]
pub enum ClientOutcome {
    NoCredential,
    CredentialUnreadable(String),
    BadUrl(String),
    Unreachable(String),
    AuthRejected,
    Failed(String),
    /// Signed in. Carries the client so a caller that has more to ask — `doctor`
    /// goes on to list torrents and read preferences — does not have to build and
    /// authenticate a second one.
    Ready {
        version: String,
        /// Which client answered, so a message can name it.
        kind: ClientKind,
        client: Arc<dyn TorrentClient>,
    },
}

/// Construct whichever torrent client `backend` selects.
///
/// The one place the backend→constructor decision lives: the reconciliation
/// loop and every health probe build their client through here, so a change to
/// how one is constructed cannot leave `doctor` testing a different thing from
/// what actually seeds.
pub fn build_torrent_client(
    backend: TorrentBackend,
    url: &Url,
    username: Option<&str>,
    credential: TorrentCredential,
) -> Result<Arc<dyn TorrentClient>, String> {
    Ok(match (backend, credential) {
        // Unreachable in practice: qBittorrent's `fallback_credential` is `None`, so
        // nothing ever resolves a `TorrentCredential::Password` for it. Reported
        // rather than matched away, in case that ever changes.
        (TorrentBackend::Qbittorrent, TorrentCredential::Password(_)) => {
            return Err(
                "qBittorrent no longer authenticates with a username and password — set an \
                 API key instead (Options -> Web UI -> API key, qBittorrent 5.2+)."
                    .to_owned(),
            );
        }
        (TorrentBackend::Qbittorrent, TorrentCredential::ApiKey(key)) => {
            Arc::new(QbitClient::with_api_key(url, key).map_err(|e| error_chain(&e))?)
        }
        (TorrentBackend::Transmission, TorrentCredential::Password(password)) => {
            let username = username.unwrap_or_default();
            Arc::new(TransmissionClient::new(url, username, password).map_err(|e| error_chain(&e))?)
        }
        // Reported rather than silently ignored: an operator who stored a key for
        // Transmission believes it is in use, and falling back to the password
        // would leave them debugging why rotating the key changed nothing.
        (TorrentBackend::Transmission, TorrentCredential::ApiKey(_)) => {
            return Err(
                "Transmission has no API key — its RPC authenticates with a username and \
                 password. Clear transmission's API key, or select qBittorrent."
                    .to_owned(),
            );
        }
        (TorrentBackend::Rtorrent, TorrentCredential::Password(password)) => {
            let username = username.unwrap_or_default();
            Arc::new(RtorrentClient::new(url, username, password).map_err(|e| error_chain(&e))?)
        }
        // Same reasoning as Transmission above: rTorrent's XML-RPC has no key
        // auth of its own, only the username/password sent as Basic Auth.
        (TorrentBackend::Rtorrent, TorrentCredential::ApiKey(_)) => {
            return Err(
                "rTorrent has no API key — this authenticates with a username and password \
                 sent as HTTP Basic Auth. Clear rtorrent's API key, or select qBittorrent."
                    .to_owned(),
            );
        }
        (TorrentBackend::Deluge, TorrentCredential::Password(password)) => {
            Arc::new(DelugeClient::new(url, password).map_err(|e| error_chain(&e))?)
        }
        (TorrentBackend::Deluge, TorrentCredential::ApiKey(_)) => {
            return Err(
                "Deluge has no API key — its web UI authenticates with a password. Clear \
                 deluge's API key, or select qBittorrent."
                    .to_owned(),
            );
        }
    })
}

/// How sharerr proves itself to the torrent client.
///
/// Kept as one value rather than two optional arguments so that "which credential
/// is in play" is decided once, by [`TorrentCredential::choose`], instead of at
/// every call site — see [`resolve_torrent_credential`], which is that one place.
#[derive(Debug)]
pub enum TorrentCredential {
    Password(SecretString),
    /// A qBittorrent 5.2+ WebUI API key.
    ApiKey(SecretString),
}

impl TorrentCredential {
    /// Pick the credential to use, preferring an API key when one is stored.
    ///
    /// The key wins because storing one is a deliberate act: an operator who
    /// generated a key and saved it expects it to be what authenticates, even
    /// though the password they set up first is still sitting in the vault.
    pub fn choose(api_key: Option<SecretString>, password: Option<SecretString>) -> Option<Self> {
        api_key
            .map(Self::ApiKey)
            .or_else(|| password.map(Self::Password))
    }

    /// The word to use for this credential in a message aimed at an operator.
    pub fn noun(&self) -> &'static str {
        match self {
            Self::Password(_) => "username or password",
            Self::ApiKey(_) => "API key",
        }
    }
}

/// Read whichever of `client`'s vault keys are configured and resolve them to a
/// credential, via `secret` — the one place this decision is made.
///
/// `sync::build_client`, `web::probe::torrent_client_badge`,
/// `web::topology::client_node` and `commands::doctor::check_client` all route
/// through here rather than each reading both keys and calling
/// [`TorrentCredential::choose`] themselves — four places that would
/// otherwise drift on what "resolve the configured credential" means. `secret`
/// stays generic over the error type each caller already reports failures as
/// (an owned `String` describing what went wrong), rather than forcing every
/// caller through one concrete vault or reporting type.
pub fn resolve_torrent_credential(
    client: &TorrentClientConfig<'_>,
    secret: &impl Fn(&'static str) -> Result<Option<SecretString>, String>,
) -> Result<Option<TorrentCredential>, String> {
    let api_key = match client.primary_credential {
        Some(key) => secret(key)?,
        None => None,
    };
    let password = match client.fallback_credential {
        Some(key) => secret(key)?,
        None => None,
    };
    Ok(TorrentCredential::choose(api_key, password))
}

/// Read the configured torrent client's version, which proves both that it
/// answers and that it accepts the credential.
///
/// The error is sorted three ways, because "reached it but the credential is
/// wrong" and "could not reach it" have different fixes. No separate `login()`
/// first: qBittorrent's does nothing, Transmission's and rTorrent's are a
/// `version()` call themselves, and Deluge signs in on the first refused call.
///
/// Which client this talks to is a configuration choice, and the caller passes the
/// already-resolved backend rather than guessing from the URL — two clients can
/// perfectly well live on the same host.
pub async fn check_client(
    backend: TorrentBackend,
    url: &Url,
    username: Option<&str>,
    credential: Result<Option<TorrentCredential>, String>,
) -> ClientOutcome {
    let credential = match credential {
        Ok(Some(credential)) => credential,
        Ok(None) => return ClientOutcome::NoCredential,
        Err(reason) => return ClientOutcome::CredentialUnreadable(reason),
    };

    let client = match build_torrent_client(backend, url, username, credential) {
        Ok(client) => client,
        Err(reason) => return ClientOutcome::BadUrl(reason),
    };

    match client.version().await {
        Ok(version) => ClientOutcome::Ready {
            version,
            kind: client.kind(),
            client,
        },
        Err(err) if err.is_auth_failure() => ClientOutcome::AuthRejected,
        Err(err) if err.is_unreachable() => ClientOutcome::Unreachable(error_chain(&err)),
        Err(err) => ClientOutcome::Failed(error_chain(&err)),
    }
}

/// The oldest qBittorrent without the WebUI's redirect-handling SSRF, fixed in
/// 5.2.1.
pub const QBIT_SECURITY_FLOOR: [u32; 3] = [5, 2, 1];

/// Whether a qBittorrent `app/version` string (`v5.2.0`, `5.1.4beta1`) is
/// older than [`QBIT_SECURITY_FLOOR`]. A version that does not parse is not
/// called old.
pub fn qbit_below_security_floor(version: &str) -> bool {
    let mut parts = [0u32; 3];
    let mut fields = version.trim().trim_start_matches(['v', 'V']).split('.');
    for part in &mut parts {
        let Some(field) = fields.next() else { break };
        let digits = field.split(|c: char| !c.is_ascii_digit()).next();
        match digits.and_then(|d| d.parse().ok()) {
            Some(n) => *part = n,
            None => return false,
        }
    }
    parts < QBIT_SECURITY_FLOOR
}

#[cfg(test)]
mod tests;
