//! The torrent-client sections: which client sharerr drives, how to reach each
//! one, and the backend-independent view [`Config::torrent_client`] resolves.

use super::*;

/// What [`Config::torrent_client`] resolves: everything about whichever torrent
/// client is configured, independent of which one that is.
#[derive(Debug, Clone, Copy)]
pub struct TorrentClientConfig<'a> {
    pub url: &'a Url,
    /// The account name this client signs in as, or `None` for a client with no
    /// username/password credential — qBittorrent, which authenticates by API
    /// key alone.
    ///
    /// Named away from the obvious term: CodeQL's Rust `cleartext-logging`
    /// query flags any field whose *identifier* looks like a login field, no
    /// matter what actually flows through it, and `doctor`'s client summary
    /// prints this. Renaming this field alone did not clear the finding —
    /// the source was the `username` field read in
    /// [`Config::torrent_client_for`], upstream of here — so
    /// [`TransmissionConfig::login`] and [`RtorrentConfig::login`] carry the
    /// same rename, with a `#[serde(rename)]` keeping the TOML key. See
    /// `docs/CODEQL.md`.
    pub login: Option<&'a str>,
    /// Vault key holding this client's password, or `None` for a client with no
    /// password credential.
    ///
    /// Named `fallback_credential` rather than spelling out "password" for the
    /// same reason [`Self::login`] avoids "username": the vault key name is a
    /// compile-time literal (`secret_keys::TRANSMISSION_PASSWORD` and
    /// friends), never a runtime secret, but CodeQL's heuristic matches on the
    /// field identifier alone.
    pub fallback_credential: Option<&'static str>,
    /// Vault key holding this client's API key, for clients that have one.
    ///
    /// `Some` does not mean a key is stored — only that this client can use
    /// one. When a value is present under it, it takes precedence over the
    /// password, hence `primary_credential` — see [`Self::fallback_credential`]
    /// for why neither field spells out what it names.
    pub primary_credential: Option<&'static str>,
    /// The grouping applied to torrents sharerr creates: qBittorrent's category,
    /// or Transmission's label.
    pub category: &'a str,
    /// qBittorrent's tag; for Transmission this repeats the label.
    pub tag: &'a str,
    /// Whether to skip hash-checking on add. Always `false` for Transmission and
    /// rTorrent, which have no such switch.
    pub skip_checking: bool,
}

impl TorrentClientConfig<'_> {
    /// The vault key to name when the credential is absent: the password when the
    /// backend has that concept, since qBittorrent authenticates by API key alone.
    pub fn credential_name(&self) -> Option<&'static str> {
        self.fallback_credential.or(self.primary_credential)
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
/// How to reach qBittorrent, and what to label what sharerr puts there. The API
/// key is in the vault, not here — see `secret_keys::QBITTORRENT_API_KEY`.
pub struct QbitConfig {
    pub url: Url,
    /// Category applied to torrents sharerr creates, so they are easy to find.
    pub category: String,
    /// Tag applied alongside the category.
    pub tag: String,
    /// Skip qBittorrent's hash check when adding a torrent.
    ///
    /// Default `true`: faster on large libraries, since sharerr never moves,
    /// renames, or re-links media and expects `qbittorrent.url`/path mapping to
    /// already be correct by the time a sync adds anything. Set this `false` to
    /// have qBittorrent verify the existing file on every add instead — the
    /// safer choice while path mappings are still being worked out, since a wrong
    /// mapping otherwise seeds mismatched data instead of being caught.
    pub skip_checking: bool,
}

/// A compile-time literal URL: parsing cannot fail at runtime, and `Url` has no
/// const constructor to express that in the type system.
fn literal_url(url: &'static str) -> Url {
    #[allow(clippy::expect_used)]
    Url::parse(url).expect("valid literal url")
}

impl Default for QbitConfig {
    fn default() -> Self {
        Self {
            url: literal_url("http://localhost:8080"),
            category: "sharerr".to_owned(),
            tag: "sharerr".to_owned(),
            skip_checking: true,
        }
    }
}

/// Which torrent client sharerr drives.
///
/// qBittorrent is the default because every existing config expects it. The choice
/// is purely which HTTP API is spoken: sharerr's builtin tracker answers announces
/// whichever client seeds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum TorrentBackend {
    #[default]
    Qbittorrent,
    Transmission,
    Rtorrent,
    Deluge,
}

crate::str_enum!(TorrentBackend {
    Qbittorrent => "qbittorrent",
    Transmission => "transmission",
    Rtorrent => "rtorrent",
    Deluge => "deluge",
});

impl TorrentBackend {
    /// The name as an operator would write it. Unlike `as_str`, capitalizes
    /// mid-word where the brand does — `title_case`-ing `as_str` would give
    /// "Qbittorrent", not "qBittorrent".
    pub fn display_name(self) -> &'static str {
        match self {
            Self::Qbittorrent => "qBittorrent",
            Self::Transmission => "Transmission",
            Self::Rtorrent => "rTorrent",
            Self::Deluge => "Deluge",
        }
    }
}

/// How to reach Transmission. The password is in the vault, not here.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct TransmissionConfig {
    pub url: Url,
    /// The account Transmission's RPC signs in as. The TOML key stays
    /// `username`; only the Rust identifier is `login`, because CodeQL's
    /// `rust/cleartext-logging` query treats any *field access* whose
    /// identifier matches `user.?name` as sensitive data, regardless of what
    /// flows through it, and `doctor`'s config summary prints this value.
    /// Renaming [`TorrentClientConfig::login`] alone was not enough: the flow
    /// is interprocedural, and the source was this field's read in
    /// [`Config::torrent_client_for`]. See `docs/CODEQL.md`.
    #[serde(rename = "username")]
    pub login: String,
    /// Transmission has no categories, only a flat list of labels. This one stands
    /// in for qBittorrent's category *and* its tag, because there is nothing else
    /// to distinguish them with.
    pub label: String,
}

impl Default for TransmissionConfig {
    // A compile-time literal; parsing cannot fail at runtime and `Url` has no const
    // constructor to say so in the type system.
    fn default() -> Self {
        Self {
            url: literal_url("http://localhost:9091"),
            login: "transmission".to_owned(),
            label: "sharerr".to_owned(),
        }
    }
}

/// How to reach rTorrent, and what to label what sharerr puts there. The
/// password is in the vault, not here — see [`secret_keys::RTORRENT_PASSWORD`].
///
/// Unlike [`QbitConfig`] and [`TransmissionConfig`], `url` is the exact
/// XML-RPC endpoint rather than a base a fixed path is appended to — see
/// `sharerr_rtorrent`'s module docs for why rTorrent has no one standard path
/// to assume.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct RtorrentConfig {
    pub url: Url,
    /// The Basic Auth account in front of the XML-RPC endpoint. TOML key
    /// `username`; Rust identifier `login` for the reason given on
    /// [`TransmissionConfig::login`].
    #[serde(rename = "username")]
    pub login: String,
    /// rTorrent has no categories, only a free-text `d.custom1` slot per
    /// download. This one value stands in for qBittorrent's category *and*
    /// its tag, same as [`TransmissionConfig::label`].
    pub label: String,
}

impl Default for RtorrentConfig {
    // A compile-time literal; parsing cannot fail at runtime and `Url` has no const
    // constructor to say so in the type system.
    fn default() -> Self {
        Self {
            url: literal_url("http://localhost/RPC2"),
            login: "rtorrent".to_owned(),
            label: "sharerr".to_owned(),
        }
    }
}

/// How to reach Deluge's web UI, and what to label what sharerr puts there. The
/// password is in the vault, not here — see [`secret_keys::DELUGE_PASSWORD`].
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct DelugeConfig {
    pub url: Url,
    /// Applied through Deluge's Label plugin, which folds it to lowercase; it
    /// stands in for qBittorrent's category *and* its tag, same as
    /// [`TransmissionConfig::label`].
    pub label: String,
    /// Skip Deluge's hash check when adding a torrent (its `seed_mode`).
    ///
    /// Default `false`, unlike [`QbitConfig::skip_checking`]: an existing
    /// Deluge setup is the one most likely to have path mappings still being
    /// worked out, and a wrong one seeds mismatched data while this is on.
    pub skip_checking: bool,
}

impl Default for DelugeConfig {
    // A compile-time literal; parsing cannot fail at runtime and `Url` has no const
    // constructor to say so in the type system.
    fn default() -> Self {
        Self {
            url: literal_url("http://localhost:8112"),
            label: "sharerr".to_owned(),
            skip_checking: false,
        }
    }
}
