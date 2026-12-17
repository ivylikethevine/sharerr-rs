//! The `[seeding]` section: limits applied when a torrent is handed to the
//! client, and the quiet-hours window.

use super::*;

/// A seed-ratio/bandwidth goal applied once, at the moment sharerr hands a
/// torrent to the client — never enforced by sharerr itself afterward. Both
/// fields are backend-agnostic: qBittorrent and Transmission each honour
/// them through their own already-running seeding engine, via whatever
/// native mechanism that client offers (see [`Config::torrent_client`]'s
/// callers, `sharerr-qbit` and `sharerr-transmission`). `None` in either
/// field leaves that client's own default — uncapped, or whatever its own
/// global setting already does — untouched.
///
/// Deliberately no time-based goal: qBittorrent's equivalent is total time
/// seeded since completion, but Transmission's only related knob is *idle*
/// time with no upload/download activity — a materially different
/// condition. A single field that means two different things depending on
/// which client is configured would be a footgun, so it is left out rather
/// than faked.
#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct SeedingConfig {
    /// Per-torrent upload cap in KiB/s. Applied at add time, and to every
    /// torrent sharerr created on the first sync pass after it changes.
    /// Unset means no opinion: nothing is sent, and whatever the client
    /// holds for a torrent stays.
    pub upload_limit_kib: Option<u64>,
    /// Stop seeding once this ratio is reached. Same lifecycle as
    /// [`Self::upload_limit_kib`].
    pub ratio_limit: Option<f64>,
    /// Set BEP 27's private flag on every torrent sharerr builds from here on.
    ///
    /// On by default, and that default matters: this is the whole reason the
    /// tracker exists (see `sharerr_torrent::factory`'s header comment).
    /// Turning it off lets a client fall back to DHT and PEX, which is also
    /// what lets a stripped-down feed magnet
    /// (see [`FeedConfig::magnet_links`]) actually resolve — but it
    /// means **revoking a friend no longer removes them from the swarm**: the
    /// tracker stops being the only way peers find each other. Applies only
    /// to torrents built after the change; the flag lives inside the info
    /// dictionary, so flipping it changes the info hash and existing shares
    /// keep whatever they were built with (see `shared_items.private` in the
    /// store).
    pub private: bool,
    /// Build a `[[library]]` tv or movie file's torrent over it and the subtitle
    /// files beside it named after it (`Show.S01E01.mkv`, `Show.S01E01.en.srt`).
    ///
    /// Off by default, and only for torrents built after the change: the files
    /// are inside the info dictionary, so an existing share keeps what it was
    /// built with. A file with no subtitles beside it builds the same single-file
    /// torrent either way. An *arr's files are out of scope: an *arr imports
    /// its own subtitles, and a friend's would not know this release has any.
    pub sidecars: bool,
    /// Build single-file torrents as BEP 52 hybrids: the v1 fields plus a v2
    /// `file tree`, `pieces root` and `piece layers`, so a v2-capable client
    /// also verifies the file against SHA-256 trees.
    ///
    /// Off by default, and only for torrents built after the change: the v2
    /// keys sit inside the info dictionary, so a hybrid build has a different
    /// info hash from a plain one and an existing share keeps what it was
    /// built with. Sidecar (multi-file) torrents stay v1 whatever this says:
    /// a hybrid multi-file torrent needs BEP 47 padding files, which a client
    /// without BEP 47 writes beside the media. Ignored for a client that
    /// identifies a hybrid by its v2 hash (`ClientKind::hybrid_torrents`).
    pub hybrid: bool,
    /// A daily window, in the container's local time, during which
    /// [`Self::quiet_upload_limit_kib`] replaces [`Self::upload_limit_kib`]
    /// on every torrent sharerr created. Only in force while all three are
    /// set: ending a window re-applies the normal cap, and with none there
    /// would be nothing to go back to.
    pub quiet_hours: Option<QuietHours>,
    /// The upload cap in KiB/s inside [`Self::quiet_hours`].
    pub quiet_upload_limit_kib: Option<u64>,
}

impl SeedingConfig {
    /// The cap for minute `minute_of_day` (0..1440) of the local day: the
    /// quiet one inside a complete quiet-hours setting, the normal one
    /// otherwise.
    pub fn upload_limit_at(&self, minute_of_day: u16) -> Option<u64> {
        match (
            self.quiet_hours,
            self.quiet_upload_limit_kib,
            self.upload_limit_kib,
        ) {
            (Some(window), Some(quiet), Some(_)) if window.contains(minute_of_day) => Some(quiet),
            _ => self.upload_limit_kib,
        }
    }
}

/// `HH:MM-HH:MM`, local time. A start after the end wraps past midnight
/// (`22:00-06:00`); equal ends are refused, since "all day" is just a lower
/// `upload_limit_kib`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuietHours {
    /// Minutes past midnight the window opens, inclusive.
    pub start: u16,
    /// Minutes past midnight it closes, exclusive.
    pub end: u16,
}

impl QuietHours {
    pub fn contains(self, minute_of_day: u16) -> bool {
        if self.start < self.end {
            (self.start..self.end).contains(&minute_of_day)
        } else {
            minute_of_day >= self.start || minute_of_day < self.end
        }
    }
}

impl std::str::FromStr for QuietHours {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let minutes = |part: &str| -> Option<u16> {
            let (hours, mins) = part.trim().split_once(':')?;
            let (hours, mins): (u16, u16) = (hours.parse().ok()?, mins.parse().ok()?);
            (hours < 24 && mins < 60 && part.trim().len() == 5).then_some(hours * 60 + mins)
        };
        let bad = || format!("{text:?} is not HH:MM-HH:MM, e.g. 01:00-07:00");
        let (start, end) = text.split_once('-').ok_or_else(bad)?;
        let (start, end) = (
            minutes(start).ok_or_else(bad)?,
            minutes(end).ok_or_else(bad)?,
        );
        if start == end {
            return Err(format!("{text:?} opens and closes at the same minute"));
        }
        Ok(Self { start, end })
    }
}

impl std::fmt::Display for QuietHours {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{:02}:{:02}-{:02}:{:02}",
            self.start / 60,
            self.start % 60,
            self.end / 60,
            self.end % 60
        )
    }
}

impl Serialize for QuietHours {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for QuietHours {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

impl Default for SeedingConfig {
    fn default() -> Self {
        Self {
            upload_limit_kib: None,
            ratio_limit: None,
            quiet_hours: None,
            quiet_upload_limit_kib: None,
            // A bare `#[derive(Default)]` would make this `false` — public by
            // default — which is the one outcome that must never happen
            // silently. Spelled out so `#[serde(default)]` on `Config` fills
            // a missing `[seeding]` block with `private: true`, not `false`.
            private: true,
            sidecars: false,
            hybrid: false,
        }
    }
}
