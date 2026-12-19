//! The Settings page's and the first-run wizard's view structs, and the form
//! rows and sections the two share. Split out of `templates/mod.rs` for
//! size; callers reach them through the flat `crate::web::templates::*`
//! re-export.

use super::*;

/// One row of the path-mapping table.
///
/// Strings rather than `PathBuf` because this is form state: a half-typed path is
/// a legitimate thing for the page to be holding, and it has to round-trip back
/// into the input exactly as typed.
#[derive(Debug, Default, Clone)]
pub struct PathRow {
    pub arr: String,
    pub sharerr: String,
    pub qbit: String,
}

impl From<&sharerr_core::config::PathMapping> for PathRow {
    fn from(m: &sharerr_core::config::PathMapping) -> Self {
        Self {
            arr: m.arr.display().to_string(),
            sharerr: m.sharerr.display().to_string(),
            qbit: m.qbit.as_ref().map_or_default(|q| q.display().to_string()),
        }
    }
}

/// One notification trigger's checkbox.
#[derive(Debug, Clone)]
pub struct TriggerRow {
    pub value: &'static str,
    pub prompt: &'static str,
    pub checked: bool,
}

/// One row of the `[[library]]` table — form state, same as [`PathRow`].
#[derive(Debug, Clone)]
pub struct LibraryRow {
    pub path: String,
    /// The selected kind's lowercase name; the blank spare row defaults to the
    /// first option the `<select>` offers.
    pub kind: &'static str,
}

impl Default for LibraryRow {
    fn default() -> Self {
        Self {
            path: String::new(),
            kind: sharerr_core::config::LibraryKind::Tv.as_str(),
        }
    }
}

/// Which page of the guided first-run is showing. Order matches the
/// progression the roadmap describes: services, then paths, then tracker.
/// Read from the `/wizard/{step}` path, by its lowercase name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WizardStep {
    Welcome,
    Services,
    Paths,
    Tracker,
    Done,
}

/// The qBittorrent form's fields, which Settings and the wizard both render.
#[derive(Debug)]
pub struct QbitFields {
    pub url: String,
    /// Whether a qBittorrent API key is stored — the sole credential qBittorrent
    /// authenticates with; there is no username/password fallback.
    pub api_key_set: bool,
    pub category: String,
    pub tag: String,
    pub skip_checking: bool,
}

/// The tracker form's fields, which Settings and the wizard both render.
#[derive(Debug)]
pub struct TrackerFields {
    pub advertised_host: String,
    pub port: String,
    /// The expressive alternative to host+port: a full base URL with scheme and
    /// path prefix. Empty when unset.
    pub advertised_url: String,
    pub token_set: bool,
}

/// The guided first-run: a handful of the same forms `SettingsPage` renders,
/// one step at a time, each submitting to the very same `/settings/*`
/// handlers with `?next=` set so a save lands back on the wizard instead of
/// on the full Settings page. Not a separate configuration path — every
/// field here is also on Settings, unlocked and re-orderable at any time.
#[derive(Debug, Template)]
#[template(path = "wizard.html")]
pub struct WizardPage {
    pub signed_in: bool,
    pub step: WizardStep,
    pub saved: Option<String>,
    pub master_key_present: bool,
    pub locks: &'static std::collections::BTreeMap<String, String>,

    pub tag: String,
    /// Sonarr and Radarr only — the two most instances run. The rest of the
    /// *arr apps stay on the full Settings page, same as their secondary
    /// disclosure there.
    pub arrs: Vec<ArrSection>,

    pub qbit: QbitFields,

    pub path_map: Vec<PathRow>,

    pub tracker: TrackerFields,
}

#[derive(Debug, Template)]
#[template(path = "settings.html")]
pub struct SettingsPage {
    pub signed_in: bool,
    pub saved: Option<String>,
    pub error: Option<String>,
    /// Why `sharerr.toml` did not load, when it did not. Unlike `error` this is not
    /// about the submission that just happened — it persists until the file is
    /// repaired, and it is the reason every field below shows a default.
    pub config_error: Option<String>,
    /// Set only when the file will not even parse, and so cannot be edited in
    /// place: says where the original is kept when a save replaces it.
    pub config_notice: Option<String>,
    pub master_key_present: bool,
    /// Config paths currently pinned by a `SHARERR_*` variable, mapped to the
    /// variable's name. Consulted per field by the template.
    pub locks: &'static std::collections::BTreeMap<String, String>,

    pub tag: String,

    /// One section per *arr app, in [`sharerr_core::MediaSource::ARRS`] order.
    /// The template renders these with a single loop, so a new app appears on
    /// this page without anyone editing HTML.
    pub arrs: Vec<ArrSection>,
    /// Whether any non-primary app is actually configured — the disclosure the
    /// secondary sections live in starts open in that case, because hiding a
    /// configured service behind a fold reads as it having vanished.
    pub secondary_arr_configured: bool,
    /// How many library sources are set up at all — *arr apps with a URL plus
    /// `[[library]]` directories — for the chip beside the section heading.
    pub library_sources_configured: usize,

    /// `"qbittorrent"`, `"transmission"`, `"rtorrent"` or `"deluge"` — which
    /// client `torrent_backend` currently selects to actually seed. Only this
    /// one's settings render inline; the others sit behind a fold.
    pub torrent_backend: &'static str,
    /// Whether a torrent client *other* than the selected one already holds a
    /// credential — the fold those live in starts open in that case, same
    /// reasoning as [`Self::secondary_arr_configured`].
    pub unselected_client_configured: bool,

    pub qbit: QbitFields,

    pub transmission_url: String,
    pub transmission_username: String,
    /// Whether a Transmission password is stored — its RPC has no API-key
    /// alternative, unlike qBittorrent.
    pub transmission_password_set: bool,
    pub transmission_label: String,

    /// The exact XML-RPC endpoint — not a base a path is appended to, since
    /// rTorrent has no one standard path. See `sharerr_rtorrent`'s module
    /// docs.
    pub rtorrent_url: String,
    pub rtorrent_username: String,
    /// Whether an rTorrent password is stored. rTorrent's own XML-RPC has no
    /// credential of its own — this authenticates against whatever reverse
    /// proxy fronts it.
    pub rtorrent_password_set: bool,
    pub rtorrent_label: String,

    pub deluge_url: String,
    /// Whether the Deluge web UI's password is stored — it has no accounts, so
    /// there is no username beside it.
    pub deluge_password_set: bool,
    pub deluge_label: String,
    pub deluge_skip_checking: bool,

    /// Per-torrent upload cap in KiB/s, applied at add time. Empty when unset —
    /// see [`sharerr_core::config::SeedingConfig::upload_limit_kib`].
    pub seeding_upload_limit_kib: String,
    /// Seed-ratio goal, applied at add time. Empty when unset — see
    /// [`sharerr_core::config::SeedingConfig::ratio_limit`].
    pub seeding_ratio_limit: String,
    /// `HH:MM-HH:MM`, empty when unset — see
    /// [`sharerr_core::config::SeedingConfig::quiet_hours`].
    pub seeding_quiet_hours: String,
    /// The cap inside quiet hours, empty when unset.
    pub seeding_quiet_upload_limit_kib: String,
    /// Whether newly built torrents set BEP 27's private flag. On by default
    /// — see [`sharerr_core::config::SeedingConfig::private`].
    pub seeding_private: bool,
    /// See [`sharerr_core::config::SeedingConfig::sidecars`].
    pub seeding_sidecars: bool,
    pub seeding_hybrid: bool,
    /// Whether the feeds may advertise a magnet per item. Off by default, and
    /// only takes effect for a non-private item even when on — see
    /// [`sharerr_core::config::FeedConfig::magnet_links`].
    pub feed_magnet_links: bool,

    pub tracker: TrackerFields,
    /// Whether a rotation is in progress — the previous token is still being
    /// accepted alongside the current one. See
    /// `crate::web::settings::rotate_tracker_token`.
    pub tracker_token_previous_set: bool,
    /// Rendered relative time the previous token was last actually used to
    /// authenticate, or `None` when either no rotation is in progress or
    /// nothing has used it since this process started.
    pub tracker_token_previous_last_used: Option<String>,

    /// Whether the embedded lighthouse (`crates/sharerr-lighthouse`, run as
    /// extra routes on one of this instance's own listeners) is on.
    pub lighthouse_enabled: bool,
    /// `"frontend"` or `"tracker"` — see
    /// [`sharerr_core::config::LighthouseMount`].
    pub lighthouse_mount: &'static str,
    /// Lighthouse(s) this instance reports to and queries, one URL per line —
    /// see [`sharerr_core::config::LighthouseConfig::urls`].
    pub lighthouse_urls: String,
    /// How many lines `lighthouse_urls` holds, for the section chip — a
    /// template cannot count them itself.
    pub lighthouse_url_count: usize,

    /// The tracker-facing poller's own section on the settings page.
    pub gluetun: GluetunSection,
    /// The second poller — the torrent client's own tunnel, for a peer
    /// reachable at two different addresses depending on which one answers.
    pub gluetun_client: GluetunSection,
    /// Whether the client poller has ever been pointed at anything — the
    /// disclosure it lives in starts open once it has, same reasoning as
    /// `secondary_arr_configured`.
    pub gluetun_client_configured: bool,

    /// A freshly minted secret, shown exactly once on the response that created it.
    /// Never populated by an ordinary page load.
    pub revealed: Option<String>,

    pub sync_enabled: bool,
    pub sync_interval_secs: u64,

    /// Whether the opt-in reachability probe is on — see
    /// [`sharerr_core::config::ChecksConfig`].
    pub checks_reachability: bool,

    /// Whether a webhook URL is stored — see
    /// `secret_keys::NOTIFICATIONS_WEBHOOK_URL`.
    pub notifications_webhook_set: bool,
    pub notifications_kind: &'static str,
    pub notifications_peer_quiet_secs: u64,
    pub notification_triggers: Vec<TriggerRow>,
    /// Whether an Uptime-Kuma-style push URL is stored — see
    /// `secret_keys::NOTIFICATIONS_HEARTBEAT_URL`.
    pub notifications_heartbeat_set: bool,
    pub notifications_heartbeat_secs: u64,

    /// Whether `/metrics` and the dashboard-widget endpoint answer at all —
    /// see [`sharerr_core::config::MetricsConfig`].
    pub metrics_enabled: bool,
    /// Whether the bearer token they require is stored — see
    /// `secret_keys::METRICS_TOKEN`.
    pub metrics_token_set: bool,
    /// `[api] enabled` — see [`sharerr_core::config::ApiConfig`].
    pub api_enabled: bool,
    /// Whether the vault holds `secret_keys::API_TOKEN`.
    pub api_token_set: bool,

    /// One row per `[[library]]` directory, plus a spare blank row.
    pub libraries: Vec<LibraryRow>,

    /// One row per configured mapping, plus a spare blank row.
    pub path_map: Vec<PathRow>,
    /// The number of real rows in `path_map` (the spare excluded), for the
    /// section chip.
    pub path_map_count: usize,

    /// Stated on the change-password form so the rule is visible before the
    /// submission that would otherwise reject it. Comes from the constant the
    /// handler actually enforces, so the two cannot drift.
    pub min_password_len: usize,

    // Shown but not editable: changing either needs a restart, and getting `bind`
    // wrong from the UI would strand the operator on a port nothing is listening on.
    pub data_dir: String,
    pub bind: String,
    pub config_path: String,
}

/// One *arr app's section on the settings page.
#[derive(Debug)]
pub struct ArrSection {
    /// The lowercase name, used in ids, routes and test-button targets.
    pub source: &'static str,
    /// The heading form of the name.
    pub title: String,
    /// The configured URL, or empty when the app is not set up.
    pub url: String,
    pub key_set: bool,
    /// Example URL with the app's documented default port.
    pub placeholder: &'static str,
    /// The app's own upstream documentation, for the section's reference link.
    /// Empty only for a source with no upstream project, which the *arr loop
    /// never renders.
    pub docs_url: &'static str,
    /// The config path of the URL field, for the template's shared lock macros —
    /// a precomputed "is it locked" flag here would hide these fields from the
    /// test that proves every lock key in the template is a real config path.
    pub url_path: &'static str,
    /// Whether the section renders in the always-visible group. Sonarr and
    /// Radarr are what most instances run; the rest fold into a disclosure so
    /// the page is not a wall of identical forms.
    pub primary: bool,
}

/// One gluetun poller's section on the settings page — the tracker poller and
/// the torrent client's own poller share this shape and one form macro,
/// distinguished by `target`.
#[derive(Debug)]
pub struct GluetunSection {
    /// Which poller this is — resolves the form action, config paths, and
    /// vault key on the Rust side, and the copy that differs between the two
    /// sections in the template.
    pub target: crate::gluetun::GluetunTarget,
    /// The configured control server URL, or empty when off.
    pub control_url: String,
    pub enabled: bool,
    pub api_key_set: bool,
    pub poll_secs: u64,
    /// The three config paths for this target's fields, for the template's
    /// shared lock macros — precomputed rather than derived in the template,
    /// same reasoning as `ArrSection::url_path`.
    pub enabled_path: &'static str,
    pub control_url_path: &'static str,
    pub poll_secs_path: &'static str,
    /// What this section's input ids start with.
    pub id_prefix: &'static str,
    /// The on/off checkbox's label and the control URL's placeholder, which
    /// name the tunnel this poller watches.
    pub enabled_label: &'static str,
    pub placeholder: &'static str,
    /// What this poller last saw and last failed with, rendered for the
    /// settings page's own small status line — the fuller version lives on
    /// Diagnostics.
    pub last_observed: Option<String>,
    pub last_error: Option<String>,
}

impl GluetunSection {
    /// The three path fields are derived from `target`, so a caller only
    /// supplies what actually varies per poller.
    pub fn new(
        target: crate::gluetun::GluetunTarget,
        control_url: String,
        enabled: bool,
        api_key_set: bool,
        poll_secs: u64,
        last_observed: Option<String>,
        last_error: Option<String>,
    ) -> Self {
        let (enabled_path, control_url_path, poll_secs_path) = target.config_paths();
        let (id_prefix, enabled_label, placeholder) = match target {
            crate::gluetun::GluetunTarget::Tracker => (
                "gluetun",
                "Poll gluetun",
                "http://localhost:8000 — leave empty to disable",
            ),
            crate::gluetun::GluetunTarget::Client => (
                "gluetun_client",
                "Poll the torrent client's gluetun",
                "http://media-gluetun:8000 — leave empty to disable",
            ),
        };
        Self {
            target,
            control_url,
            enabled,
            api_key_set,
            poll_secs,
            enabled_path,
            control_url_path,
            poll_secs_path,
            id_prefix,
            enabled_label,
            placeholder,
            last_observed,
            last_error,
        }
    }
}
