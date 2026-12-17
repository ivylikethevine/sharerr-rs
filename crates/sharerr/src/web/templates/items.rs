//! The Items list's and an item's own page's view structs, and the
//! announce-token status both show. Split out of `templates/mod.rs` for
//! size; callers reach them through the flat `crate::web::templates::*`
//! re-export.

use super::*;

/// One column header on the items page, pre-rendered as a link that toggles
/// direction on the next click — the template has no scripting to do this
/// itself.
#[derive(Debug)]
pub struct SortLink {
    pub label: &'static str,
    /// One sentence for the header's tooltip, saying what the column means.
    pub hint: &'static str,
    pub href: String,
    /// Whether this is the column the list is currently sorted by.
    pub active: bool,
    /// "asc" / "desc" when active, empty otherwise — the template renders it
    /// as a small arrow.
    pub dir: &'static str,
}

/// One row of the items list — every file this instance has ever discovered,
/// in whatever state it is in.
#[derive(Debug)]
pub struct ItemRow {
    pub facts: ItemFacts,
    /// The path exactly as the *arr app reported it, before any mapping. The
    /// first thing to check when an item will not share, and previously
    /// visible only as the single `sample` row on the status page.
    pub arr_path: String,
    /// The first twelve characters of `info_hash`, for the cell itself; the
    /// full value rides on the tooltip and the copy button.
    pub info_hash_short: Option<String>,
    /// `"2↑ 1↓"`: who the tracker currently sees in this torrent's swarm.
    /// Empty when nobody is announcing, which the template shows as a dash.
    pub peers: String,
    /// The long form of `peers` — `"2 seeding · 1 downloading"` — for hover.
    pub peers_hint: String,
}

/// What the items list and an item's own page both say about it.
#[derive(Debug)]
pub struct ItemFacts {
    pub title: String,
    /// The scene-style name the feed advertises. `items::page` already filters
    /// on it, so leaving it unrendered meant matching against a string the
    /// operator could not see. Distinct from `title` by design — see
    /// `sharerr-torrent` on why conflating the two stalls seeding at 0%.
    pub release_title: String,
    /// `episode` / `movie` / `track` / `book`, for the small kind badge.
    pub kind: &'static str,
    pub source_label: String,
    /// Pre-rendered human size (`"1.5 GiB"`) — see `web::items::human_size`.
    pub size: String,
    pub state_label: String,
    /// A short explanation for a state that would otherwise read as a dead
    /// end — `Pending` with no `last_error` looks identical whether it is
    /// mid-sync or has been stuck since a crash, and `Unshared` gives no hint
    /// that it is not a fault at all. `None` for `Seeding` and `Failed`,
    /// which already explain themselves (the second via `last_error`).
    pub state_hint: Option<&'static str>,
    /// What the torrent client reports for this item's achieved ratio —
    /// see `web::items::ratio_cell`. Empty before a torrent has reported
    /// anything, rendered as a dash the same way `peers` is.
    pub ratio: String,
    /// The client's own per-torrent limit if it reports a fixed one, or an
    /// explanation of why it doesn't, for hover.
    pub ratio_hint: String,
    /// Which friends' scopes admit this item, joined for display — empty
    /// unless the item is actually seeding, since nothing else reaches a
    /// friend's feed.
    pub visible_to: String,
    pub since: String,
    /// The full 40-character hash, or `None` before a torrent exists.
    pub info_hash: Option<String>,
    /// `"Sonarr series 42, file 1337"`: the *arr's own identifiers, shown on
    /// hover over the source cell because they are what an operator greps
    /// the *arr's logs for.
    pub source_hint: String,
    /// Where this torrent currently announces — the same URL a freshly built
    /// torrent would carry, computed live rather than stored, since it tracks
    /// whatever the endpoint currently resolves to. `None` before a torrent
    /// exists, or when nothing is configured to announce to.
    pub announce_url: Option<String>,
    /// A short fingerprint of the token this item's torrent was last confirmed
    /// to announce with, and whether it still matches the currently configured
    /// one — see `sync::token_fingerprint`. `None` alongside
    /// [`TokenStatus::None`] before a torrent exists.
    pub token_fp: Option<String>,
    pub token_status: TokenStatus,
    /// The metadata IDs carried in the feed — "tvdb 12345 · imdb tt0111161" —
    /// which are what a friend's *arr matches the release on. Empty when
    /// the item has none, which is itself the reason a friend's app
    /// would ignore it.
    pub ids: String,
    pub last_error: Option<String>,
    /// Whether sharerr added this torrent itself, rather than reusing one that
    /// already covered the file. Changes what withdrawing the item does, so it
    /// is worth seeing before withdrawing anything — see
    /// `SharedItem::created_by_sharerr`. Meaningless before a torrent exists,
    /// which `info_hash: None` already says.
    pub created_by_sharerr: bool,
    /// The absolute instant behind `since`, for a `title=` tooltip.
    pub since_absolute: String,
    /// The natural-key pair a detail-page link or action form addresses this
    /// item by — items have no single-column id, see `SharedItem::key`.
    pub source: &'static str,
    pub file_id: i64,
}

/// Whether an item's confirmed announce-token fingerprint still matches one
/// of the tokens the tracker currently admits. Four states, not two: "no
/// token in use" is not a fault the way "used to match and no longer does"
/// is, and collapsing them would make an instance that has never set a
/// tracker token look exactly like one whose token just rotated out from
/// under every torrent. A third state sits between those two extremes:
/// during a rotation the tracker admits both the current token and the one
/// it replaced (see `ServeState::tracker_tokens`), so an item still on the
/// previous token is genuinely still being served — showing it identically
/// to one that is fully cut off (`Stale`) would be misleading in the exact
/// window an operator most wants an accurate signal in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenStatus {
    /// No token configured, currently or as last recorded — nothing to check.
    None,
    /// Matches the currently configured token.
    Valid,
    /// Does not match the current token, but does match the previous one —
    /// still admitted while a rotation is in progress, on borrowed time.
    Rotating,
    /// Matches neither the current nor the previous token — either the
    /// token rotated with no grace window covering it, or it has never been
    /// confirmed at all.
    Stale,
}

impl TokenStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::None => "no token",
            Self::Valid => "valid",
            Self::Rotating => "rotating",
            Self::Stale => "changed",
        }
    }

    /// The `.field-status--*` modifier this status renders with — reusing the
    /// settings page's set/unset pill styling rather than inventing a second
    /// small-badge vocabulary for the same shape of question.
    pub fn css_class(self) -> &'static str {
        match self {
            Self::None => "field-status--unset",
            Self::Valid => "field-status--set",
            Self::Rotating => "field-status--warn",
            Self::Stale => "field-status--stale",
        }
    }
}

/// One state's share of the library, for the tally above the items table.
#[derive(Debug)]
pub struct StateCount {
    pub label: String,
    pub count: usize,
}

/// Every file sharerr has discovered, sortable and filterable — the page
/// an operator wants right after setup.
#[derive(Debug, Template)]
#[template(path = "items.html")]
pub struct ItemsPage {
    pub signed_in: bool,
    pub error: Option<String>,
    /// A bulk action's outcome, carried back through the redirect.
    pub ok: Option<String>,
    /// The filters in force, echoed into the bulk form so its redirect
    /// returns to this same view.
    pub filters: FilterState,
    pub items: Vec<ItemRow>,
    /// Rows before filtering — so "12 of 340" is answerable without a second
    /// query.
    pub total: usize,
    pub shown: usize,
    /// How the whole library breaks down by state, counted before any filter
    /// is applied. "128 of 132 seeding" is the question the page exists to
    /// answer, and it was previously only derivable by filtering four times.
    pub state_counts: Vec<StateCount>,
    /// Bytes across every `Seeding` item in the library, before filters, and
    /// across the rows currently shown — both via `web::items::human_size`.
    pub seeding_size: String,
    pub shown_size: String,
    pub source_options: Vec<SelectOption>,
    pub state_options: Vec<SelectOption>,
    pub kind_options: Vec<SelectOption>,
    pub sort_links: Vec<SortLink>,
    /// How the whole library breaks down by format, state and source — counted
    /// over the same unfiltered rows `state_counts` is, and `None` when there is
    /// nothing to break down.
    pub composition: Option<Composition>,
}

/// The items page's filter and sort parameters, as given.
#[derive(Debug, Default)]
pub struct FilterState {
    pub q: String,
    pub source: String,
    pub state: String,
    pub kind: String,
    pub sort: String,
    pub dir: String,
}

impl FilterState {
    /// The four filters as a query string, for a link back to this view.
    pub fn query(&self) -> String {
        use crate::torznab::encode_component as urlencode;
        format!(
            "source={}&state={}&kind={}&q={}",
            urlencode(&self.source),
            urlencode(&self.state),
            urlencode(&self.kind),
            urlencode(&self.q),
        )
    }
}

/// Everything about one item, reached from a row on [`ItemsPage`] — built
/// specifically to put **release title against the file's actual name,
/// side by side**, the reason worth building a whole page for: conflating
/// the two is the first trap
/// `CLAUDE.md` lists, and there was previously no view anywhere that showed
/// both at once. Also carries the manual actions an operator otherwise has
/// no way to trigger without editing tags in the source app.
#[derive(Debug, Template)]
#[template(path = "item_detail.html")]
pub struct ItemDetailPage {
    pub signed_in: bool,
    pub facts: ItemFacts,

    /// How a friend's Sonarr or Radarr reads the release title, from
    /// `sharerr_torrent::title::check`. `None` for music and books, which it
    /// does not check.
    pub title_reads_as: Option<String>,
    /// What would stop that title matching, one sentence each.
    pub title_problems: Vec<&'static str>,
    /// The friend whose swarm this item joined under their info hash, by name.
    pub joined_from: Option<String>,
    /// The share-until date as `YYYY-MM-DD` in local time, empty when unset.
    pub share_until: String,
    /// Whether that date has passed, so the share has ended.
    pub share_ended: bool,
    /// The file's actual name on disk, from `SharedItem::arr_path` — what a
    /// torrent sharerr built for this item is named, since the torrent's own
    /// name always describes the file where it sits. `None` only if the path
    /// somehow has no final component.
    pub file_name: Option<String>,
    /// Present only when the item carries something — a probe or an *arr's
    /// own `mediaInfo` found nothing, or nothing has looked yet.
    pub media: Option<sharerr_core::MediaMeta>,

    pub arr_path: String,
    pub sharerr_path: String,
    pub qbit_path: String,
    /// Whether a `[[path_map]]` rule actually matched — `false` means every
    /// container shares the same mounts, or a mapping bug `doctor` would
    /// also catch.
    pub mapping_applied: bool,
    /// Whether the resolved sharerr-side path exists on disk right now.
    /// `None` when the path could not be resolved at all (a non-absolute
    /// `arr_path`, which `doctor` would already be reporting as a problem).
    pub path_exists: Option<bool>,

    /// The tracker's own live view of this torrent's swarm — `None` before a
    /// torrent exists or when nobody is announcing right now.
    pub swarm: Option<SwarmRow>,

    /// Whether the action forms below should render at all — the operator's
    /// last click, or a store error, or nothing to say.
    pub can_retry: bool,
    pub can_rebuild: bool,
    pub can_unshare: bool,

    /// A flash message from the action just taken, and whether it reads as
    /// a failure — same one-shot, redirect-then-render convention every
    /// other mutating page on this app uses.
    pub message: Option<String>,
    pub message_failed: bool,
}
