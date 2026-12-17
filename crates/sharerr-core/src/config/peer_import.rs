//! The `[[peers]]` bootstrap block, drained into the vault on the next start.

use super::*;

/// One friend to seed into the peers table the next time `sharerr serve`
/// starts, from a `[[peers]]` block an operator hand-restored into
/// `sharerr.toml` (typically from an old "Backup and restore" export).
///
/// This is the one deliberate exception to "secrets never go in
/// `sharerr.toml`": [`Self::gossip_key`] is a real credential, briefly at
/// rest in plaintext on disk. It exists here anyway because it is the one
/// piece of a friendship's credentials that genuinely *can* be restored
/// verbatim — see `secret_keys::peer_gossip_key`, which is where it lives
/// once drained. This friend's own key *into* this instance cannot be
/// restored under any circumstances — sharerr only ever stores a one-way
/// hash of it (`peers.key_hash`) — so there is deliberately no field for it
/// here; the drain always mints a fresh one, exactly like adding a friend
/// through the web UI, and the operator re-sends it.
///
/// Read exactly once, by `sharerr::commands::serve::import_peers`, and
/// stripped from the file — and from the live `Config`, see
/// [`Config::take_peers`] — in the same pass that records the result.
/// `Config::peers` is `skip_serializing`, so [`Self::gossip_key`] never
/// round-trips back out through `Config`'s own `Serialize` impl once
/// populated; [`Self`]'s own hand-written [`std::fmt::Debug`] below is what
/// keeps it out of a `Debug` print of the whole `Config` the same way.
#[derive(Clone, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct PeerImport {
    /// This friend's name, as it will appear on the Friends page.
    pub label: String,
    /// One of `sharerr_store::PeerScope`'s names (`"all"`, `"tv"`,
    /// `"movies"`, `"music"`, `"books"`). Parsed leniently at drain time —
    /// the same rule an already-stored row gets — so a stray value widens to
    /// "all" rather than blocking the rest of the restore. Not typed as
    /// `PeerScope` directly: that type lives in `sharerr-store`, which
    /// depends on this crate, not the other way around.
    pub scope: String,
    /// The largest file this friend is offered, in bytes. A restore has to carry
    /// the caps: losing one would widen what the friend sees.
    pub max_size_bytes: Option<i64>,
    /// The highest resolution this friend is offered, as a height (`1080`).
    pub max_height: Option<i64>,
    /// Where this friend was last reachable, as `host:port`. Seeded as a
    /// low-trust observation (see `sharerr_store::endpoints::ObservedVia`) —
    /// any real sighting after this friend's own sharerr next reaches out
    /// supersedes it.
    pub last_addr: Option<String>,
    /// Where their sharerr can be pulled from, for outbound gossip.
    pub gossip_url: Option<String>,
    /// The API key *they* issued *us*, for pulling their gossip — see this
    /// struct's own docs for why this is the one credential a restore can
    /// carry.
    pub gossip_key: Option<String>,
}

impl std::fmt::Debug for PeerImport {
    /// Every field the derive would have printed, except [`Self::gossip_key`]
    /// — redacted rather than omitted, so its presence is still visible (a
    /// restore with no key configured for this friend looks different from
    /// one that does) without ever printing the credential itself. This is
    /// what keeps `tracing::debug!(config = ?config, ..)` in `main.rs` — a
    /// generic `Debug` print of the whole [`Config`], run on every start —
    /// safe by construction rather than by that call site remembering to
    /// carve this field out.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PeerImport")
            .field("label", &self.label)
            .field("scope", &self.scope)
            .field("max_size_bytes", &self.max_size_bytes)
            .field("max_height", &self.max_height)
            .field("last_addr", &self.last_addr)
            .field("gossip_url", &self.gossip_url)
            .field(
                "gossip_key",
                &self.gossip_key.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

/// The `[[peers]]` bootstrap block as its own document: what
/// `web::peers::export` writes to a downloadable file, and what an operator
/// pastes (or restores wholesale) back into `sharerr.toml`.
///
/// A dedicated type rather than each of the three places that touch this
/// key's name re-wrapping a bare `Vec<PeerImport>` on its own: [`Config::peers`]
/// itself, `ConfigFile::clear_peers`'s `Edit::unset("peers")`, and — until
/// this type existed — a struct defined locally inside `web::peers::export`.
/// Nothing tied those three spellings together but convention; a
/// `#[serde(rename)]` on any one of them would have silently desynced the
/// others.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct PeerImportDocument {
    pub peers: Vec<PeerImport>,
}

impl PeerImportDocument {
    /// Rendered exactly as `web::peers::export` writes it to disk: pretty
    /// TOML, one `[[peers]]` table per friend.
    pub fn to_toml(&self) -> Result<String, toml_edit::ser::Error> {
        toml_edit::ser::to_string_pretty(self)
    }
}
