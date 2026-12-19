//! The Friends page's view structs and the printable per-friend guide. Split
//! out of `templates/mod.rs` for size; callers reach them through the flat
//! `crate::web::templates::*` re-export.

use super::*;

/// One friend, as the peers page lists them.
///
/// Timestamps arrive pre-rendered as strings: the template has no clock and no
/// formatter, and "never" is a legitimate value for `last_seen` that a number
/// cannot express.
#[derive(Debug)]
pub struct PeerRow {
    pub id: i64,
    pub label: String,
    /// The stored scope value (`all`/`tv`/`movies`), for pre-selecting the control.
    pub scope: &'static str,
    /// How to say it to a person — "everything", "TV only", "films only".
    pub scope_label: &'static str,
    /// The largest file they are offered in GiB, empty for no cap.
    pub max_size_gib: String,
    /// The highest resolution they are offered as a height, 0 for no cap.
    pub max_height: i64,
    /// The *arr tag that shares an item with this friend alone, empty when their
    /// name has nothing a tag can carry.
    pub friend_tag: String,
    pub created: String,
    /// The absolute instant behind `created`, for a `title=` tooltip.
    pub created_absolute: String,
    /// Rendered relative time, or "never" — the answer to "is my friend actually
    /// set up?", which nothing could report before peers existed.
    pub last_seen: String,
    /// The absolute instant behind `last_seen`, empty when it is "never".
    pub last_seen_absolute: String,
    pub revoked: bool,
    /// How many seeding items this friend's scope admits right now, or
    /// `None` when the store could not say. What "Can see: TV only"
    /// actually amounts to in files.
    pub sharing: Option<usize>,
    /// The combined size of those items, pre-rendered ("41 GiB"). Empty
    /// when `sharing` is `None` or nothing is admitted.
    pub sharing_size: String,
    /// Bytes this friend's client reports having downloaded from this
    /// tracker, pre-rendered ("3.2 GiB") -- the answer to "has sharing
    /// with them actually delivered anything". Empty until it has.
    pub served: String,
    /// Bytes that client reports having passed on to others, pre-rendered.
    /// Empty until it has; tells a friend who seeds back from one who only
    /// pulls.
    pub shared_on: String,
    /// When the key was revoked, rendered relative — stored all along and never
    /// shown, so "(revoked)" gave no clue whether it happened today or a year
    /// ago. Empty for a friend who is not revoked.
    pub revoked_when: String,
    /// A truncated render of their gossip identity, or `None` until their
    /// sharerr has introduced itself.
    pub pubkey_short: Option<String>,
    /// Where their sharerr can be pulled from, or empty.
    pub gossip_url: String,
    /// Whether the key *they* issued us is stored in the vault.
    pub gossip_key_set: bool,
    /// Recently observed addresses, newest first.
    pub endpoints: Vec<PeerEndpointView>,
    /// Key issued, feed pulled, first announce, gossip paired — in that
    /// order, each with whether it has happened. The answer to "is my friend
    /// actually set up", step by step, where "last seen: never" only said no.
    pub setup: Vec<SetupStep>,
}

impl PeerRow {
    /// How many of `setup` are done, for the "2/4" the table shows.
    pub fn setup_done(&self) -> usize {
        self.setup.iter().filter(|step| step.done).count()
    }
}

/// The printable per-friend guide: the Prowlarr steps with the feed URL
/// filled in and, on the response that minted it, the key itself.
#[derive(Debug, Template)]
#[template(path = "peer_guide.html")]
pub struct PeerGuidePage {
    pub signed_in: bool,
    pub label: String,
    pub scope_label: &'static str,
    pub feed_url: String,
    /// `None` after the reveal: sharerr holds only a hash, so a guide
    /// printed later leaves a line for the key the friend already has.
    pub key: Option<String>,
}

/// One observed address, rendered for the friends page.
#[derive(Debug)]
pub struct PeerEndpointView {
    pub kind: &'static str,
    pub addr: String,
    pub seen: String,
    /// "direct" or "gossip" — worth showing, because a first-hand sighting and a
    /// relayed one deserve different confidence.
    pub via: &'static str,
}

/// Friends this instance shares with, and the key each one holds.
#[derive(Debug, Template)]
#[template(path = "peers.html")]
pub struct PeersPage {
    /// One row per [`sharerr_store::PeerScope`], in `ALL` order, so both
    /// `<select>`s render from the enum — a scope added there appears here
    /// without editing HTML, and the strict form decoder can never 400 on a
    /// value this page itself offered.
    pub scope_options: Vec<SelectOption>,
    pub signed_in: bool,
    pub peers: Vec<PeerRow>,
    pub error: Option<String>,
    /// A freshly minted peer key, shown exactly once on the response that created
    /// it — the same reveal-once rule the Torznab key follows, and for the same
    /// reason: it has to be copied into someone else's Prowlarr, but it is never
    /// readable again.
    pub revealed: Option<RevealedPeer>,
    /// The outcome of pasting an invite, shown on the response that applied it.
    pub paired: Option<PairedPeer>,
    /// The feed URL a friend pastes alongside their key.
    pub feed_url: String,
}

#[derive(Debug)]
pub struct RevealedPeer {
    pub id: i64,
    pub label: String,
    pub key: String,
    /// The same key, address and identity as one invite string for a friend
    /// who also runs sharerr.
    pub invite: String,
}

/// A friend just paired from an invite. `return_failure` is why their sharerr
/// could not be told our side automatically; the page then also carries a
/// [`RevealedPeer`] holding the reply to send by hand.
#[derive(Debug)]
pub struct PairedPeer {
    pub label: String,
    pub return_failure: Option<String>,
}
