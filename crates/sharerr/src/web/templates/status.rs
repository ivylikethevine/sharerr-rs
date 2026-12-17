//! The Status page's view structs: the at-a-glance strip, the library
//! composition bars, and the diagnostics bundle with its run and swarm
//! charts. Split out of `templates/mod.rs` for size; callers reach them
//! through the flat `crate::web::templates::*` re-export.

use super::*;

/// What the library is made of, three ways — see `web::composition`.
#[derive(Debug)]
pub struct Composition {
    pub items: usize,
    /// Bytes across the whole library, pre-rendered.
    pub total_size: String,
    pub breakdowns: Vec<Breakdown>,
}

/// One roll-up: a stacked bar and the table that carries the same figures for a
/// reader who cannot see it.
#[derive(Debug)]
pub struct Breakdown {
    pub title: &'static str,
    pub hint: &'static str,
    pub segments: Vec<Segment>,
    pub rows: Vec<CompositionRow>,
    pub width: i32,
    pub height: i32,
}

/// One slice of a stacked bar, in user units. Colour is a CSS modifier suffix,
/// not a value — the same arrangement `RunBar` uses, so the palette lives in one
/// stylesheet rather than being computed per request.
#[derive(Debug)]
pub struct Segment {
    pub x: i32,
    pub w: i32,
    pub h: i32,
    pub accent: &'static str,
    pub title: String,
}

/// A [`Segment`]'s figures, for the table beneath the bar. The bar is
/// `aria-hidden`; this is what is actually read out.
#[derive(Debug)]
pub struct CompositionRow {
    pub label: String,
    pub accent: &'static str,
    pub count: usize,
    pub size: String,
    pub share: String,
}

/// The status page's four headline numbers on their own, for `/status/tiles`.
///
/// The same partial `status.html` includes, rendered without the page around it
/// so htmx can swap it in place. It carries `Glance` and nothing else on purpose:
/// the moment this needs a field from `DiagnosticsData`, polling it starts firing
/// live requests at every configured *arr app on a timer.
#[derive(Debug, Template)]
#[template(path = "_stat_tiles.html")]
pub struct StatTiles {
    pub glance: Option<Glance>,
}

/// The one page a signed-in operator lands on: what is working, what is not,
/// and why. Status and Diagnostics live together here because they answer
/// the same underlying question ("is this instance healthy") at two
/// different levels of detail, and splitting them made a person chasing
/// "why isn't this working" hunt for a second page.
#[derive(Debug, Template)]
#[template(path = "status.html")]
pub struct StatusPage {
    pub signed_in: bool,
    /// The one-glance answer to "is it working?" — n items shared, last sync,
    /// friends seen, peers in swarms. `None` only when the database itself is
    /// unavailable, which the banners below already explain.
    pub glance: Option<Glance>,
    /// Why reconciliation is not running, or `None` when it is. Carries the same
    /// string `/ready` reports, so the page and the probe cannot drift apart.
    pub blocked: Option<String>,
    /// Why `sharerr.toml` did not load, when it did not. Takes the place of
    /// `blocked`, which in this state is only relaying the same sentence.
    pub config_error: Option<String>,
    pub recovery_secs: u64,
    pub master_key_present: bool,
    pub tag: String,
    /// The *configured* torrent client — showing the unused section's URL on the
    /// "what is this instance using" page sent operators debugging the wrong
    /// service.
    pub client_name: &'static str,
    pub client_url: String,
    pub sync_enabled: bool,
    pub sync_interval_secs: u64,
    /// Arrived from "Sync now", so the page says the pass is on its way.
    pub sync_requested: bool,
    pub config_path: String,

    // ------------------------------------------------------ diagnostics
    /// The deeper checks, gathered by `diagnostics::gather` — the template
    /// reads them as `diag.x`.
    pub diag: DiagnosticsData,
}

/// What the lighthouse poller is doing, pre-rendered.
///
/// `None` on [`StatusPage`] when no lighthouse is configured — the section is
/// then omitted entirely rather than shown empty, since lighthouse is an
/// opt-in fallback and most instances never set one up.
#[derive(Debug)]
pub struct LighthouseView {
    /// Configured lighthouse URLs, whether or not one has been contacted yet.
    pub configured: usize,
    /// Rendered relative time of the last completed pass, or `None` before the
    /// first — a real state, given the 15-minute interval.
    pub last_pass: Option<String>,
    pub rows: Vec<LighthouseRow>,
    /// When a lookup last recovered a friend's address, and whose. The only
    /// evidence a lighthouse has ever actually helped.
    pub last_recovery: Option<String>,
    pub last_recovery_peer: Option<String>,
    /// Friends quiet enough to be worth looking up in the last pass. Zero is
    /// the healthy case, so the template says so rather than showing a bare 0.
    pub lookups_attempted: usize,
    /// Whether every configured lighthouse has accepted a report. Drives the
    /// section's one-line verdict.
    pub healthy: bool,
}

/// One lighthouse's report state, pre-rendered.
#[derive(Debug)]
pub struct LighthouseRow {
    pub url: String,
    /// Rendered relative time of the last accepted report, or `None` if none
    /// has ever been accepted.
    pub last_success: Option<String>,
    pub last_error: Option<String>,
}

/// The numbers an operator actually came to check, in one strip.
#[derive(Debug)]
pub struct Glance {
    /// Items currently seeding.
    pub items_shared: i64,
    /// Their combined size, pre-rendered ("412 GiB") — what "128 items"
    /// amounts to on disk, which is the number a friend's quota actually
    /// feels. Empty when nothing is seeding.
    pub shared_size: String,
    /// Rendered relative time of the last finished sync, or `None` for never.
    pub last_sync: Option<String>,
    /// What that sync amounted to — "3 added, 1 failed" — or empty when it was
    /// an uneventful pass. The error string when the run failed outright.
    pub last_sync_note: String,
    /// Whether the note is a failure, so the template can colour it honestly.
    pub last_sync_failed: bool,
    /// Friends whose key was used within the last hour — the working proxy for
    /// "connected", since a healthy Prowlarr polls well inside that.
    pub friends_recent: usize,
    pub friends_total: usize,
    /// Live peers across the tracker's swarms right now, and how many of them
    /// have the whole file. First-hand data, not an estimate — this process is
    /// the tracker.
    pub swarm_peers: usize,
    pub swarm_seeders: usize,
    /// How many distinct torrents have a live swarm. Computed alongside the
    /// two counts above and previously discarded — without it, twenty peers on
    /// one torrent and one peer on each of twenty read identically.
    pub swarm_torrents: usize,
    /// Rendered relative time of the last hourly sample that saw at least one
    /// peer — see `migrations/0011_swarm_samples.sql`. Only meaningful, and
    /// only rendered, when `swarm_peers` is `0`: it is what tells "nobody is
    /// here right now" apart from "nobody has been here in a fortnight",
    /// which otherwise read identically. `None` when no sample has ever seen
    /// a peer, including before the sampler's first hour has passed.
    pub swarm_quiet_since: Option<String>,
    /// Bytes friends' clients report having downloaded from this tracker's
    /// swarms, all-time, pre-rendered ("1.2 TiB") -- the first-hand figure
    /// for bytes out, from `transfer_totals`. Empty while nothing has moved.
    pub bytes_served: String,
    /// When the next periodic sync is due, rendered relative ("in ~4 min",
    /// "due now") — derived from the last finished run plus the configured
    /// interval, since the sync loop stores no deadline of its own. Empty when
    /// periodic sync is off or nothing has run yet.
    pub next_sync: String,
    /// Current CPU utilization across every core, pre-rendered ("12.3%").
    /// `None` before the background sampler's first tick has completed — see
    /// `crate::system_stats`.
    pub cpu_percent: Option<String>,
    /// Memory in use versus total, pre-rendered ("4.2 GiB of 15.6 GiB").
    /// `None` before the first sample.
    pub memory_usage: Option<String>,
    /// Disk usage of the filesystem holding the data directory, pre-rendered
    /// the same way. `None` before the first sample, or if no mounted
    /// filesystem was found covering it.
    pub disk_usage: Option<String>,
}

/// One service's contribution to the scan behind the diagnostics page.
#[derive(Debug)]
pub struct ServiceLine {
    pub name: String,
    pub message: String,
    pub ok: bool,
    /// Where sharerr reached for it, so a line saying "could not reach it" also
    /// says *what* it could not reach — the misconfiguration is usually visible
    /// in the URL itself. Empty for a line describing a local directory, whose
    /// path is already in `name`.
    pub url: String,
}

/// One file traced through all three views of the library.
#[derive(Debug)]
pub struct SampleRow {
    pub arr: String,
    pub sharerr: String,
    pub qbit: String,
}

/// The gathered results of the checks folded into [`StatusPage`] — kept as one
/// bundle so `diagnostics`'s gathering function has a single return type
/// instead of an eleven-tuple.
#[derive(Debug)]
pub struct DiagnosticsData {
    /// Live connectivity + tag/path checks, one line per *arr app and per
    /// `[[library]]` directory — only for what is actually configured. Shared
    /// with `doctor` via `crate::checks`, so the two cannot disagree about
    /// what they found.
    pub services: Vec<ServiceLine>,
    /// Whether any tagged file was found at all. Distinguishes "everything
    /// resolves" from "there was nothing to resolve", which look identical if you
    /// only count failures.
    pub scanned: bool,
    pub rules: usize,
    pub checked: usize,
    pub unmapped: usize,
    /// Capped for display; `more_missing` carries the remainder and
    /// `missing_total` the sum — the count sentence must name the total,
    /// not the length of the capped list.
    pub missing: Vec<String>,
    pub more_missing: usize,
    pub missing_total: usize,
    pub invalid: Vec<String>,
    pub sample: Option<SampleRow>,
    /// Files that resolved to something sharerr can actually open.
    pub readable: usize,
    /// Whether anything here stops a file being shared. Drives the one-line verdict
    /// at the top, so the answer is visible without reading the whole page.
    pub healthy: bool,
    /// One row per gluetun poller (tracker, then client) — what each is
    /// pointed at, what it last saw, and what it last failed with.
    pub gluetun: Vec<EndpointStatus>,
    /// The last few sync runs, newest first — the glance above only shows the
    /// single latest one.
    pub runs: Vec<RunRow>,
    /// The same runs as a bar strip, oldest to newest. `None` when there is
    /// nothing to draw, so the template omits the figure rather than rendering
    /// an empty box above an empty-state message.
    pub run_chart: Option<RunChart>,
    /// Up to a fortnight of hourly swarm-activity samples, oldest to newest —
    /// see `migrations/0011_swarm_samples.sql`. `None` when nothing has been
    /// sampled yet, same convention as `run_chart`.
    pub swarm_chart: Option<SwarmChart>,
    /// What the lighthouse poller is doing, or `None` when none is configured
    /// — the section is omitted entirely in that case.
    pub lighthouse: Option<LighthouseView>,
    /// The setup checklist, in the order a new install meets each step.
    pub setup: Vec<SetupStep>,
}

impl DiagnosticsData {
    /// Whether any setup step is still open; the checklist is hidden once none is.
    pub fn setup_pending(&self) -> bool {
        self.setup.iter().any(|step| !step.done)
    }
}

/// One step of the status page's setup checklist, and of each friend's on
/// the Friends page.
#[derive(Debug, Clone)]
pub struct SetupStep {
    pub label: &'static str,
    pub done: bool,
    /// What to do next; only rendered while the step is open.
    pub hint: String,
    /// The page the fix is made on, or empty when it is this one.
    pub href: &'static str,
}

/// One past sync run, pre-rendered for display.
#[derive(Debug)]
pub struct RunRow {
    pub when: String,
    /// The absolute instant behind `when`, for a `title=` tooltip — see
    /// `peers::absolute`. Empty for a run still in flight.
    pub when_absolute: String,
    /// How long the run took, pre-rendered. Empty while it is still running,
    /// which is also the only case where there is no end to measure to.
    pub took: String,
    /// Either the run's own error, or a summary of what it did.
    pub summary: String,
    pub failed: bool,
    /// How many items the pass found, raw rather than rendered — the one
    /// number the history strip needs a magnitude for. Zero for a run still in
    /// flight and for one that failed before it could scan anything.
    pub discovered: i64,
    /// Whether the pass actually moved anything, which the counts answer but
    /// `summary` does not: with the discovered count leading, a quiet pass and
    /// a busy one both render as a non-empty sentence.
    pub changed: bool,
}

/// One bar in the sync-history strip: a run, placed.
///
/// The same division of labour as [`Node`] — every coordinate is computed by
/// `diagnostics::run_chart` so the template only places what it is handed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunBar {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    /// `ok`, `changed` or `failed` — the modifier suffix, so the stylesheet
    /// owns the colours rather than this struct carrying them.
    pub state: &'static str,
    /// Whether to draw a full-height tint behind this bar.
    ///
    /// Set for a failed run, and it exists because height and importance point
    /// opposite ways there: a pass that broke before it could scan discovered
    /// nothing, so it earns the shortest bar on the strip — the least visible
    /// mark for the one event the strip is meant to make findable. The tint
    /// carries the failure at full height while the bar keeps telling the truth
    /// about magnitude, rather than inflating the bar and lying about both.
    pub wash: bool,
    /// Hover text, built from the row's own `when` and `summary`. Reusing
    /// those rather than re-deriving them is what keeps the strip and the
    /// table beneath it from disagreeing about the same run, the same reason
    /// `RunSummary::describe` is shared.
    pub title: String,
}

/// The sync-history strip: bars left to right, oldest to newest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunChart {
    pub bars: Vec<RunBar>,
    pub width: i32,
    pub height: i32,
}

/// One hour's swarm sample, drawn as a contiguous bar — see [`SwarmChart`]
/// for why these have no gap and no state colour, unlike [`RunBar`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwarmBar {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    /// Hover text: when this sample was taken and what it saw.
    pub title: String,
}

/// The swarm-history strip: up to a fortnight of hourly samples, oldest to
/// newest, plus one pre-rendered sentence answering what the chart shows at
/// a glance.
///
/// A fortnight of hourly bars is up to 336 of them — an order of magnitude
/// more than [`RunChart`] ever draws, so bars here are contiguous and sized
/// to fill a fixed total width rather than [`RunBar`]'s fixed per-bar width
/// and gap; at this count a gap would vanish and a fixed width would make
/// the strip several thousand pixels wide. Individual hourly samples are
/// also not the individually-meaningful events sync runs are, so the
/// accessible equivalent here is `summary`, one sentence, rather than
/// `RunChart`'s full per-row table — a table of 336 nearly-identical rows
/// would tell a screen reader user less than the sentence does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwarmChart {
    pub bars: Vec<SwarmBar>,
    pub width: i32,
    pub height: i32,
    pub summary: String,
}

/// One gluetun-tracked endpoint's state, pre-rendered for display.
#[derive(Debug)]
pub struct EndpointStatus {
    pub label: &'static str,
    /// Whether this poller is turned on. A poller can be `configured` (has a
    /// control server URL) but not `enabled` — the whole point of the on/off
    /// switch.
    pub enabled: bool,
    /// Whether a control server URL is set at all.
    pub configured: bool,
    /// What sharerr would advertise right now — the dynamic observation if
    /// there is one, else the static configured address, else nothing.
    pub current: Option<String>,
    /// What gluetun last actually reported, with when — `None` even for a
    /// configured poller that has not resolved yet.
    pub last_observed: Option<String>,
    pub last_poll: Option<String>,
    pub last_success: Option<String>,
    pub last_error: Option<String>,
}
