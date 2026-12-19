//! Handing content to qBittorrent without disturbing what is already there.
//!
//! The README's "preserve any existing torrents" requirement comes down to four
//! rules, all enforced here or in [`sharerr_qbit::QbitClient::add_torrent`]:
//!
//! 1. **Detect first.** If a torrent already contains this file, reuse its infohash
//!    instead of creating a second one. Cross-seeding is well supported, but a
//!    duplicate sharerr keeps re-adding every sync is just noise. Reusing one
//!    sharerr did not create means *adopting* it — see [`Seeder::adopt`] for
//!    the two things that takes, and for why sharerr's tracker goes in
//!    alongside the torrent's own rather than over them.
//! 2. **`autoTMM=false`.** Automatic Torrent Management relocates content by
//!    category the instant a torrent is added. Enforced in the qbit client, with no
//!    override.
//! 3. **`savepath` is the file's existing parent directory**, in qBittorrent's view
//!    of the filesystem, so it finds the data in place.
//! 4. **Never delete.** Unsharing removes the torrent and leaves the media alone.
//!
//! Before building, a friend's torrent of the same file is preferred: joining
//! their swarm under their info hash keeps one swarm for one set of bytes. See
//! [`Seeder::fetch_from_friend`] for what that takes.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use sharerr_client::{AddRequest, TorrentClient, TorrentFileEntry, TorrentSummary};
use sharerr_core::paths::ResolvedPaths;
use sharerr_core::{CatalogEntry, MediaMeta};
use sharerr_store::ItemOrigin;
use sharerr_torrent::{
    AnnounceSet, SidecarRequest, Torrent, TorrentFactory, TorrentRequest, torrent_file_path,
};
use url::Url;

/// The largest `.torrent` taken from a friend. A hybrid torrent's piece layers
/// put a large file's at a few megabytes.
const MAX_FRIEND_TORRENT_BYTES: usize = 16 * 1024 * 1024;

/// What the sync loop knows about friends' torrents of the file being seeded.
#[derive(Debug, Default, Clone, Copy)]
pub struct FriendTorrents<'a> {
    /// Friends' catalog entries matching the file, with each friend's peer id,
    /// in preference order.
    pub matches: &'a [(i64, CatalogEntry)],
    /// The friend's swarm this item joined on an earlier pass, if it did.
    pub joined: Option<&'a ItemOrigin>,
}

/// What sharerr knows about a torrent it handed to the client itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddedTorrent {
    /// Decoded from the bytes handed over; see [`Seeder::seed`].
    pub private: bool,
    /// The v2 identity of a hybrid torrent, read from the same bytes.
    pub info_hash_v2: Option<String>,
}

/// What [`Seeder::refresh_announce`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnnounceRefresh {
    /// The cached `.torrent` already announced to the current endpoint; the
    /// client was not touched.
    Current,
    /// The client's tracker list and the cached file were both brought up to
    /// date.
    Updated,
    /// There is no cached `.torrent` to compare against, so nothing was
    /// checked or changed — the client may well still announce with an old
    /// token, and recording it as confirmed would show "Valid" for a torrent
    /// nobody has looked at.
    NoCachedTorrent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SeedOutcome {
    /// A torrent already covering this file was found; nothing was added.
    /// Whether it is private is not knowable here without an extra export
    /// call per item — an operator's own torrent or a cross-seed, not one
    /// sharerr built — so the caller does not update `shared_items.private`
    /// for this outcome and whatever the row already holds stands.
    Reused {
        info_hash: String,
        /// The trackers the client's copy came with, other than ours, kept
        /// after ours when an endpoint change rewrites its list. Empty when
        /// sharerr's own cache answered and the client was not asked.
        upstream: Vec<String>,
    },
    /// A new torrent was built and handed to qBittorrent. `private` is
    /// decoded from the actual bytes just built or reused from sharerr's own
    /// cache — see [`Seeder::seed`].
    Added {
        info_hash: String,
        private: bool,
        /// The v2 identity of a hybrid build, read from the same bytes.
        info_hash_v2: Option<String>,
    },
    /// A friend's torrent of the same file: their swarm, joined under their
    /// info hash.
    Joined {
        info_hash: String,
        origin: ItemOrigin,
        /// `Some` when sharerr handed the friend's torrent to the client, so it
        /// is sharerr's to withdraw; `None` when the client already held it,
        /// usually as the download the file came from.
        added: Option<AddedTorrent>,
    },
}

impl SeedOutcome {
    pub fn info_hash(&self) -> &str {
        match self {
            Self::Reused { info_hash, .. }
            | Self::Added { info_hash, .. }
            | Self::Joined { info_hash, .. } => info_hash,
        }
    }
}

pub struct Seeder {
    /// Whichever torrent client is configured.
    pub client: Arc<dyn TorrentClient>,
    pub category: String,
    pub tag: String,
    pub skip_checking: bool,
    /// `[seeding]` in `sharerr.toml`. The upload cap and ratio goal apply at add
    /// time and are restated by `Syncer::reconcile_limits` on torrents sharerr
    /// already created; `None` in either leaves the client's own default in
    /// effect. `private` is read once per `.torrent` build, so a config change only
    /// affects torrents built after it lands.
    pub seeding: sharerr_core::config::SeedingConfig,
    /// Directory libraries whose files' torrents also carry the subtitles beside
    /// them, from `SeedingConfig::sidecars`. Read once per `.torrent` build, the
    /// same as `private`.
    pub sidecar_roots: Vec<PathBuf>,
    /// Where sharerr keeps a copy of each `.torrent` it builds.
    pub torrent_dir: PathBuf,
    /// The announce set each cached `.torrent` was last confirmed or rewritten
    /// to, by info hash, so [`Self::refresh_announce`] reads a file once per
    /// announce change rather than once per pass. Lives as long as this
    /// `Seeder` (a syncer rebuild starts it empty), which is also how long a
    /// cache file deleted underneath goes unnoticed.
    pub confirmed: Mutex<HashMap<String, AnnounceSet>>,
    /// Fetches a friend's `.torrent` from the link their catalog gave.
    pub friends_http: reqwest::Client,
}

impl std::fmt::Debug for Seeder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Seeder")
            .field("category", &self.category)
            .field("tag", &self.tag)
            .field("skip_checking", &self.skip_checking)
            .field("seeding", &self.seeding)
            .field("sidecar_roots", &self.sidecar_roots)
            .field("torrent_dir", &self.torrent_dir)
            .finish_non_exhaustive()
    }
}

impl Seeder {
    /// Ensure the file at `paths` is being seeded, building a torrent only if
    /// nothing already covers it.
    ///
    /// `torrents` is the client's full list, fetched and indexed once per
    /// reconciliation pass by the caller — refetching it here per item would
    /// cost a first sync of a large library one full-library round trip per
    /// file. A snapshot is
    /// sound: a torrent this pass adds holds one media file, plus at most its
    /// subtitles, and each discovered item is a distinct media file, so a later
    /// item can never be covered by an earlier add.
    ///
    /// `known_info_hash` is the hash sharerr last recorded for this item, if
    /// any — set when the client no longer has the torrent (a reinstall, a
    /// wiped session) but sharerr's own cache under `torrent_dir` might still.
    /// Reusing that cached `.torrent` skips re-hashing the file, which for a
    /// media library is gigabytes of CPU `find_existing` above cannot save
    /// this call from, since the whole reason this path is reached is that
    /// `torrents` no longer contains a match.
    ///
    /// `friends` comes between the two: a friend's torrent the client already
    /// holds is adopted like any other, and one it does not is fetched and
    /// checked against the file before anything is built.
    pub async fn seed(
        &self,
        paths: &ResolvedPaths,
        announce: &AnnounceSet,
        torrents: &[TorrentSummary],
        known_info_hash: Option<&str>,
        media: Option<&MediaMeta>,
        friends: FriendTorrents<'_>,
    ) -> Result<SeedOutcome> {
        if let Some(existing) = self.find_existing(torrents, &paths.qbit).await? {
            tracing::info!(
                file = %paths.qbit.display(),
                info_hash = %existing,
                "already covered by an existing torrent — reusing it"
            );
            let upstream = self.adopt(&existing, announce).await?;
            return Ok(SeedOutcome::Reused {
                info_hash: existing,
                upstream,
            });
        }

        // A friend's torrent of this file that the client already holds.
        let held = friends.matches.iter().find(|(_, entry)| {
            torrents
                .iter()
                .any(|t| t.hash.eq_ignore_ascii_case(&entry.info_hash))
        });
        if let Some((peer_id, entry)) = held {
            tracing::info!(
                file = %paths.qbit.display(),
                info_hash = %entry.info_hash,
                "a friend's torrent of this file is already in the client — joining its swarm"
            );
            let upstream = self.adopt(&entry.info_hash, announce).await?;
            return Ok(SeedOutcome::Joined {
                info_hash: entry.info_hash.clone(),
                origin: ItemOrigin {
                    peer_id: Some(*peer_id),
                    upstream,
                },
                added: None,
            });
        }

        let (info_hash, data, joined) =
            match self.reuse_cached(known_info_hash, announce, paths).await {
                // A cached friend's torrent goes back with their tracker kept.
                Some((hash, data)) => match friends.joined {
                    Some(origin) => (
                        hash,
                        with_upstream(&data, announce, &origin.upstream)?,
                        Some(origin.clone()),
                    ),
                    None => (hash, data, None),
                },
                None => match self
                    .fetch_from_friends(paths, announce, friends.matches)
                    .await
                {
                    Some((hash, data, origin)) => (hash, data, Some(origin)),
                    None => {
                        let built = self.build(paths, announce, media).await?;
                        (built.info_hash, built.data, None)
                    }
                },
            };

        // Read from the bytes rather than the current config: a cached `.torrent`
        // may predate a later change, and this is what the client is handed. An
        // unparseable one falls back to conservative answers — it should not
        // happen, and privateness is not something to guess public.
        let parsed = sharerr_torrent::Torrent::read_from_bytes(&data).ok();
        let private = parsed
            .as_ref()
            .is_none_or(sharerr_torrent::Torrent::is_private);
        let info_hash_v2 = parsed
            .as_ref()
            .and_then(sharerr_torrent::Torrent::info_hash_v2);
        let root_folder = parsed
            .as_ref()
            .filter(|t| !t.is_single_file())
            .and_then(|t| t.name());

        // qBittorrent needs the directory the content sits in, not the file: for
        // a multi-file torrent, the parent of the root directory it names.
        let no_parent = || format!("{} has no parent directory", paths.qbit.display());
        let mut save_path = paths.qbit.parent().with_context(no_parent)?;
        if root_folder.is_some() {
            save_path = save_path.parent().with_context(no_parent)?;
        }

        let filename = sharerr_torrent::torrent_file_name(&info_hash);
        let save_path = save_path.to_string_lossy();
        let mut request = AddRequest::new(&data, &info_hash, &filename, &save_path)
            .category(&self.category)
            .tags(&self.tag)
            .skip_checking(self.skip_checking);
        if let Some(root) = root_folder {
            request = request.root_folder(root);
        }
        request = request.limits(sharerr_client::SeedingLimits {
            upload_limit_kib: self.seeding.upload_limit_kib,
            ratio_limit: self.seeding.ratio_limit,
        });
        self.client
            .add(&request)
            .await
            .with_context(|| format!("adding {}", paths.qbit.display()))?;

        Ok(match joined {
            Some(origin) => SeedOutcome::Joined {
                info_hash,
                origin,
                added: Some(AddedTorrent {
                    private,
                    info_hash_v2,
                }),
            },
            None => SeedOutcome::Added {
                info_hash,
                private,
                info_hash_v2,
            },
        })
    }

    /// The first friend's torrent in `matches` that can seed the file at
    /// `paths`, as `(info hash, bytes for the client, origin)`. `None` when
    /// none can, so the caller builds; each refusal is logged, never an error.
    async fn fetch_from_friends(
        &self,
        paths: &ResolvedPaths,
        announce: &AnnounceSet,
        matches: &[(i64, CatalogEntry)],
    ) -> Option<(String, Vec<u8>, ItemOrigin)> {
        for (peer_id, entry) in matches {
            match self
                .fetch_from_friend(paths, announce, *peer_id, entry)
                .await
            {
                Ok(Some(found)) => return Some(found),
                Ok(None) => {}
                Err(err) => tracing::warn!(
                    info_hash = %entry.info_hash,
                    error = format!("{err:#}"),
                    "could not use a friend's torrent of this file — building one instead"
                ),
            }
        }
        None
    }

    /// Fetch one friend's `.torrent` and take it only if it describes this
    /// exact file where the client will look for it:
    ///
    /// - its info hash is the one the catalog named;
    /// - it is single-file and its `name` is the file's own name, since the
    ///   name is the path the client opens and cannot be changed without
    ///   changing the info hash;
    /// - it is v1-only when the client reports hybrids by their v2 hash;
    /// - every piece matches the file on disk, the same read a build costs.
    ///
    /// The cache gets the friend's torrent announcing to our tracker alone, the
    /// same as every other torrent the feed serves: their tracker tiers carry
    /// our token there and must not reach our friends. The client gets ours
    /// first and theirs after, so it announces to both swarms.
    async fn fetch_from_friend(
        &self,
        paths: &ResolvedPaths,
        announce: &AnnounceSet,
        peer_id: i64,
        entry: &CatalogEntry,
    ) -> Result<Option<(String, Vec<u8>, ItemOrigin)>> {
        let response = self
            .friends_http
            .get(&entry.download_url)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            // Without the URL: its query carries our token at the friend's
            // tracker, which has no business in a log.
            .map_err(|e| anyhow::anyhow!(sharerr_client::error_chain(&e.without_url())))
            .context("fetching the friend's .torrent")?;
        if let Some(length) = response.content_length() {
            anyhow::ensure!(
                usize::try_from(length).is_ok_and(|length| length <= MAX_FRIEND_TORRENT_BYTES),
                "the friend's .torrent is {length} bytes, past the \
                 {MAX_FRIEND_TORRENT_BYTES}-byte cap"
            );
        }
        let bytes = response
            .bytes()
            .await
            .map_err(reqwest::Error::without_url)
            .context("reading the friend's .torrent")?;
        anyhow::ensure!(
            bytes.len() <= MAX_FRIEND_TORRENT_BYTES,
            "the friend's .torrent is {} bytes, past the {MAX_FRIEND_TORRENT_BYTES}-byte cap",
            bytes.len()
        );
        let torrent = Torrent::read_from_bytes(&bytes).context("parsing the friend's .torrent")?;
        let info_hash = torrent.info_hash();
        anyhow::ensure!(
            info_hash.eq_ignore_ascii_case(&entry.info_hash),
            "the friend's .torrent is {info_hash}, not the {} their catalog named",
            entry.info_hash
        );

        let file_name = paths.qbit.file_name().and_then(|name| name.to_str());
        if !torrent.is_single_file() || torrent.name() != file_name {
            tracing::info!(
                info_hash,
                theirs = torrent.name().unwrap_or("(none)"),
                ours = file_name.unwrap_or("(none)"),
                "a friend's torrent of this file names it differently — building one instead"
            );
            return Ok(None);
        }
        if torrent.info_hash_v2().is_some() && !self.client.kind().hybrid_torrents() {
            tracing::info!(
                info_hash,
                client = %self.client.kind(),
                "a friend's torrent of this file is hybrid, which this client reports by \
                 another hash — building one instead"
            );
            return Ok(None);
        }

        let path = paths.sharerr.clone();
        let parsed = torrent.clone();
        let verified = tokio::task::spawn_blocking(move || {
            sharerr_torrent::verify_single_file(&path, &parsed)
        })
        .await
        .context("verification task panicked")?
        .with_context(|| format!("verifying {}", paths.sharerr.display()))?;
        if !verified {
            tracing::warn!(
                info_hash,
                file = %paths.sharerr.display(),
                "a friend's torrent of this file does not match it piece for piece — \
                 building one instead"
            );
            return Ok(None);
        }

        let cached = sharerr_torrent::rewrite_announce(&bytes, announce)?;
        write_cached(&torrent_file_path(&self.torrent_dir, &info_hash), cached).await?;

        let upstream = foreign_tiers(&torrent, announce);
        let data = with_upstream(&bytes, announce, &upstream)?;
        tracing::info!(
            info_hash,
            file = %paths.qbit.display(),
            "joining a friend's swarm for this file: their torrent verified and cached"
        );
        Ok(Some((
            info_hash,
            data,
            ItemOrigin {
                peer_id: Some(peer_id),
                upstream,
            },
        )))
    }

    /// Take responsibility for a torrent the client already had, without
    /// taking it over.
    ///
    /// Reusing an existing torrent is the right call — a second torrent of the
    /// same file is noise — but reusing it and doing nothing else leaves a
    /// share that only looks like one. Two things are missing, and each breaks
    /// a different half of a friend's download:
    ///
    /// 1. **The client is not announcing to sharerr's tracker.** Whatever
    ///    trackers the torrent came with are the only ones it has, so the local
    ///    client never registers in the swarm sharerr introduces friends to,
    ///    and they arrive to find nobody seeding.
    /// 2. **Nothing is cached under this infohash.** `tracker::torrent_file`
    ///    serves downloads out of `torrent_dir` and nowhere else, so the feed
    ///    advertises a release that 404s.
    ///
    /// The tracker goes in **additively**: this torrent is the operator's, and
    /// `set_trackers` would drop the trackers it came with. Ordering matches
    /// [`Self::refresh_announce`] — the client is corrected before the cache
    /// is written, so a failure leaves the next pass with the same work to do
    /// rather than a cache that claims it is done.
    ///
    /// Failure here fails the item. An adopted torrent that friends cannot
    /// download from is worse than one the items page marks Failed with a
    /// reason: the feed would carry it either way, and only one of those is
    /// visible to the operator.
    ///
    /// Returns the tracker tiers the client's own copy came with, other than
    /// ours, when it had to be exported; empty when sharerr's cache answered.
    async fn adopt(&self, info_hash: &str, announce: &AnnounceSet) -> Result<Vec<String>> {
        self.client
            .add_trackers(info_hash, announce.tiers())
            .await
            .with_context(|| format!("adding sharerr's tracker to {info_hash}"))?;

        let path = torrent_file_path(&self.torrent_dir, info_hash);
        let cached = read_cached(&path)
            .await
            .with_context(|| format!("reading {}", path.display()))?;

        // A cache hit is the common case and not really an adoption at all:
        // sharerr built this torrent on an earlier run and is only rediscovering
        // it, which is also why it must not be exported over.
        let from_cache = cached.is_some();
        let bytes = match cached {
            Some(data) => data,
            None => self
                .client
                .export(info_hash)
                .await
                .with_context(|| format!("exporting {info_hash}"))?
                .with_context(|| {
                    format!(
                        "{} already has a torrent covering this file ({info_hash}) but cannot \
                         hand back its .torrent, and sharerr has none cached — so there would \
                         be nothing to serve a friend who asked for it. Remove that torrent, \
                         or let sharerr add its own",
                        self.client.kind()
                    )
                })?,
        };
        let outcome = sharerr_torrent::retarget_announce(&bytes, announce).with_context(|| {
            if from_cache {
                format!("parsing {}", path.display())
            } else {
                format!("rewriting the announce URLs of {info_hash}")
            }
        })?;
        let upstream = if from_cache {
            Vec::new()
        } else {
            Torrent::read_from_bytes(&bytes)
                .map_or_default(|exported| foreign_tiers(&exported, announce))
        };
        let (rewritten, actual) = match outcome {
            // Already correct: a prior `adopt` already verified and wrote this
            // cache entry, so there is nothing left to do.
            sharerr_torrent::Retargeted::Current { .. } if from_cache => return Ok(upstream),
            // Never cached before, so it still needs verifying and writing even
            // though the exported announce already matches.
            sharerr_torrent::Retargeted::Current { torrent } => (bytes, torrent.info_hash()),
            sharerr_torrent::Retargeted::Updated { data, torrent, .. } => {
                (data, torrent.info_hash())
            }
        };

        // What is about to be filed under `info_hash` must actually *be*
        // `info_hash`. These bytes came from the client, not from
        // `TorrentFactory`, so nothing so far has checked that — and a
        // mismatch would hand every friend a torrent for a different swarm than
        // the feed pointed them at, which fails in a much more confusing place
        // than here.
        anyhow::ensure!(
            actual.eq_ignore_ascii_case(info_hash),
            "{} handed back a .torrent for {actual}, not {info_hash}",
            self.client.kind()
        );

        // Unlike `build`'s cache write, a failure is returned — nothing else
        // holds these bytes.
        write_cached(&path, rewritten).await?;

        tracing::info!(
            info_hash,
            path = %path.display(),
            "adopted an existing torrent: sharerr's tracker added and its .torrent cached"
        );
        Ok(upstream)
    }

    /// Read back the `.torrent` sharerr cached for `known_info_hash`, bringing
    /// its announce up to date if the endpoint has since moved, instead of
    /// rebuilding it from the media file (see [`Self::seed`]).
    ///
    /// `None` covers every reason to fall back to a full rebuild — no known
    /// hash, nothing cached under it, the cached file being unreadable or
    /// unparseable, or the cache describing a different size than the file
    /// now has — uniformly and without failing the item: none of these are
    /// worth more than a warning, since a rebuild recovers all of them.
    async fn reuse_cached(
        &self,
        known_info_hash: Option<&str>,
        announce: &AnnounceSet,
        paths: &ResolvedPaths,
    ) -> Option<(String, Vec<u8>)> {
        let hash = known_info_hash?;
        let path = torrent_file_path(&self.torrent_dir, hash);

        let data = match read_cached(&path).await {
            Ok(Some(data)) => data,
            Ok(None) => return None,
            Err(err) => {
                tracing::warn!(
                    info_hash = hash,
                    path = %path.display(),
                    %err,
                    "could not read the cached .torrent — rebuilding instead"
                );
                return None;
            }
        };

        let outcome = match sharerr_torrent::retarget_announce(&data, announce) {
            Ok(outcome) => outcome,
            Err(err) => {
                tracing::warn!(
                    info_hash = hash,
                    path = %path.display(),
                    %err,
                    "cached .torrent could not be parsed — rebuilding instead"
                );
                return None;
            }
        };

        // Checked before acting on either branch below: a cache that parses
        // fine but describes different bytes is the in-place-upgrade case —
        // same `file_id`, same recorded info hash, a torrent that would seed
        // the wrong content. Catching it here means the next scheduled sync
        // pass rebuilds it automatically, instead of the operator needing to
        // notice and click Force rebuild.
        let torrent = outcome.torrent();
        if self
            .cached_size_is_stale(
                &paths.sharerr,
                &torrent.file_paths(),
                torrent.content_length(),
                hash,
                &path,
            )
            .await
        {
            return None;
        }

        match outcome {
            sharerr_torrent::Retargeted::Current { .. } => {
                tracing::info!(
                    info_hash = hash,
                    "reusing the cached .torrent for a vanished torrent — skipping the rebuild"
                );
                Some((hash.to_owned(), data))
            }
            sharerr_torrent::Retargeted::Updated {
                previous,
                data: rewritten,
                ..
            } => {
                if let Err(err) = write_cached(&path, rewritten.clone()).await {
                    // The rewritten bytes are still handed to the client below; only
                    // the on-disk cache failed to update, and the next pass to touch
                    // this item will simply try the write again.
                    tracing::warn!(
                        info_hash = hash,
                        path = %path.display(),
                        %err,
                        "could not update the cached .torrent on disk"
                    );
                }

                tracing::info!(
                    info_hash = hash,
                    from = previous.as_deref().unwrap_or("(none)"),
                    to = %announce.primary(),
                    "reusing the cached .torrent for a vanished torrent, with its announce refreshed"
                );
                Some((hash.to_owned(), rewritten))
            }
        }
    }

    /// `true` when the cached `.torrent`'s recorded size no longer matches
    /// the file `sharerr_path` now points at — an in-place upgrade under the
    /// same path, with the same info hash still recorded. `files` are a
    /// multi-file torrent's names, beside `sharerr_path`, whose sizes are summed
    /// instead; a subtitle since deleted is the same stale cache. A metadata read
    /// failure is treated the same way: not proof of anything on its own,
    /// but not worth trusting the cache over either, so it falls back to the
    /// same rebuild that would hit the file's real state regardless.
    async fn cached_size_is_stale(
        &self,
        sharerr_path: &Path,
        files: &[String],
        cached_length: u64,
        hash: &str,
        cache_path: &Path,
    ) -> bool {
        let on_disk = match content_size(sharerr_path, files).await {
            Ok(size) => size,
            Err(err) => {
                tracing::warn!(
                    info_hash = hash,
                    path = %sharerr_path.display(),
                    %err,
                    "could not read the on-disk file's size — rebuilding instead"
                );
                return true;
            }
        };
        if on_disk == cached_length {
            return false;
        }
        tracing::warn!(
            info_hash = hash,
            cache_path = %cache_path.display(),
            media_path = %sharerr_path.display(),
            cached_size = cached_length,
            on_disk_size = on_disk,
            "cached .torrent describes a different size than the file on disk — rebuilding instead"
        );
        true
    }

    /// Bring one already-seeding torrent's announce URLs up to date, in both
    /// places they live: the cached `.torrent` the feed serves, and the tracker
    /// list inside the torrent client.
    ///
    /// The client is updated **before** the file is rewritten: the file's
    /// announce is what the next pass compares against, so if the client
    /// update fails the comparison stays stale and the whole step is retried
    /// — the opposite order would record success it did not achieve.
    ///
    /// A file already confirmed against this same `announce` (see
    /// [`Self::confirmed`]) is `Current` without being read again.
    ///
    /// `upstream` is a joined friend's tracker tiers ([`ItemOrigin::upstream`]),
    /// kept in the client's list after ours so the rewrite does not drop them.
    pub async fn refresh_announce(
        &self,
        info_hash: &str,
        announce: &AnnounceSet,
        upstream: &[String],
    ) -> Result<AnnounceRefresh> {
        if self.is_confirmed(info_hash, announce) {
            return Ok(AnnounceRefresh::Current);
        }
        let path = torrent_file_path(&self.torrent_dir, info_hash);
        // Nothing cached means nothing to compare or serve; the torrent in the client
        // still works, so this is not worth failing the item over, but nothing here
        // has confirmed what it announces to either, which the caller must not
        // mistake for "current".
        let Some(data) = read_cached(&path)
            .await
            .with_context(|| format!("reading {}", path.display()))?
        else {
            return Ok(AnnounceRefresh::NoCachedTorrent);
        };

        let (previous, rewritten) = match sharerr_torrent::retarget_announce(&data, announce)
            .with_context(|| format!("parsing {}", path.display()))?
        {
            sharerr_torrent::Retargeted::Current { .. } => {
                self.mark_confirmed(info_hash, announce);
                return Ok(AnnounceRefresh::Current);
            }
            sharerr_torrent::Retargeted::Updated { previous, data, .. } => (previous, data),
        };

        let mut tiers = announce.tiers().to_vec();
        tiers.extend(upstream.iter().filter_map(|url| Url::parse(url).ok()));
        self.client
            .set_trackers(info_hash, &tiers)
            .await
            .context("updating trackers")?;

        write_cached(&path, rewritten).await?;

        tracing::info!(
            info_hash,
            from = previous.as_deref().unwrap_or("(none)"),
            to = %announce.primary(),
            "announce URLs refreshed"
        );
        self.mark_confirmed(info_hash, announce);
        Ok(AnnounceRefresh::Updated)
    }

    /// The trackers an already-adopted torrent carries in the client besides
    /// ours, for one adopted before they were recorded: what the client's
    /// export lists, less every tier sharerr's cached copy or `announce` names.
    /// `None` when the client cannot export, so nothing can be learned.
    pub async fn recover_upstream(
        &self,
        info_hash: &str,
        announce: &AnnounceSet,
    ) -> Result<Option<Vec<String>>> {
        let Some(exported) = self
            .client
            .export(info_hash)
            .await
            .with_context(|| format!("exporting {info_hash}"))?
        else {
            return Ok(None);
        };
        let exported = Torrent::read_from_bytes(&exported).with_context(|| {
            format!("parsing {info_hash} as {} exported it", self.client.kind())
        })?;
        let path = torrent_file_path(&self.torrent_dir, info_hash);
        let ours: Vec<String> = match read_cached(&path)
            .await
            .with_context(|| format!("reading {}", path.display()))?
        {
            Some(data) => Torrent::read_from_bytes(&data)
                .map_or_default(|cached| cached.announce_tiers().into_iter().flatten().collect()),
            None => Vec::new(),
        };
        Ok(Some(
            foreign_tiers(&exported, announce)
                .into_iter()
                .filter(|url| !ours.contains(url))
                .collect(),
        ))
    }

    /// Whether `info_hash`'s cached file was last seen announcing `announce`.
    fn is_confirmed(&self, info_hash: &str, announce: &AnnounceSet) -> bool {
        self.confirmed
            .lock()
            .is_ok_and(|confirmed| confirmed.get(info_hash) == Some(announce))
    }

    /// Record that `info_hash`'s cached file announces `announce`, as of now.
    fn mark_confirmed(&self, info_hash: &str, announce: &AnnounceSet) {
        if let Ok(mut confirmed) = self.confirmed.lock() {
            confirmed.insert(info_hash.to_owned(), announce.clone());
        }
    }

    /// Build the `.torrent` and keep a copy on disk.
    async fn build(
        &self,
        paths: &ResolvedPaths,
        announce: &AnnounceSet,
        media: Option<&MediaMeta>,
    ) -> Result<sharerr_torrent::BuiltTorrent> {
        let path = paths.sharerr.clone();
        let announce = announce.clone();
        let torrent_dir = self.torrent_dir.clone();
        let private = self.seeding.private;
        let hybrid = self.seeding.hybrid && self.client.kind().hybrid_torrents();
        // Owned: the closure below outlives this frame on a blocking thread.
        let media = media.cloned();
        let wants_sidecars = self.sidecar_roots.iter().any(|root| path.starts_with(root));
        // The client's view of the directory, since that is where it will look. A
        // file at that filesystem's root has no directory to name, so it stays a
        // single-file torrent.
        let root_name = paths
            .qbit
            .parent()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            .map(str::to_owned);

        // Hashing a media file is gigabytes of CPU work, and the cache write can
        // block for tens of milliseconds on the network mounts these deployments
        // sit on. Both stay off the runtime; doing either inline would stall
        // every other task — /health and /announce included — for the duration.
        let built = tokio::task::spawn_blocking(move || {
            let sidecars = if wants_sidecars && root_name.is_some() {
                crate::library::subtitles_beside(&path)
            } else {
                Vec::new()
            };
            let built = match root_name.as_deref().filter(|_| !sidecars.is_empty()) {
                Some(root_name) => TorrentFactory.create_with_sidecars(&SidecarRequest {
                    path: &path,
                    sidecars: &sidecars,
                    root_name,
                    announce: &announce,
                    media: media.as_ref(),
                    private,
                })?,
                None => TorrentFactory.create(&TorrentRequest {
                    path: &path,
                    announce: &announce,
                    media: media.as_ref(),
                    private,
                    hybrid,
                })?,
            };

            // Best-effort: the torrent is already in memory and about to be
            // handed over, so a failure to cache it must not fail the share.
            let cached = torrent_file_path(&torrent_dir, &built.info_hash);
            if let Err(err) = write_torrent_file(&cached, &built.data) {
                tracing::warn!(path = %cached.display(), %err, "could not cache the .torrent file");
            }

            Ok::<_, sharerr_torrent::TorrentError>(built)
        })
        .await
        .context("torrent build task panicked")?
        .with_context(|| format!("building a torrent for {}", paths.sharerr.display()))?;

        Ok(built)
    }

    /// Find a torrent the client already has that contains `target`.
    ///
    /// Two passes, cheap first. The summary list alone answers the common case,
    /// because a single-file torrent's `content_path` is the file itself. Only
    /// torrents that could plausibly contain the target — by save path — cost an
    /// extra `torrents/files` call.
    async fn find_existing(
        &self,
        torrents: &[TorrentSummary],
        target: &Path,
    ) -> Result<Option<String>> {
        if let Some(found) = torrents.iter().find(|t| matches_content_path(t, target)) {
            return Ok(Some(found.hash.clone()));
        }

        for torrent in torrents.iter().filter(|t| could_contain(t, target)) {
            let files = match self.client.files(&torrent.hash).await {
                Ok(files) => files,
                Err(err) => {
                    // One unreadable torrent must not stop the search; the worst
                    // case is a duplicate, not a moved file.
                    tracing::warn!(hash = %torrent.hash, %err, "could not list torrent files");
                    continue;
                }
            };

            if contains_file(Path::new(&torrent.save_path), &files, target) {
                return Ok(Some(torrent.hash.clone()));
            }
        }

        Ok(None)
    }
}

/// The size of a torrent's content on disk: the file at `path`, or with `files`
/// (a multi-file torrent's names, in the same directory) the sum of those.
async fn content_size(path: &Path, files: &[String]) -> std::io::Result<u64> {
    if files.is_empty() {
        return Ok(tokio::fs::metadata(path).await?.len());
    }
    let dir = path.parent().unwrap_or(Path::new(""));
    let mut total = 0u64;
    for name in files {
        total = total.saturating_add(tokio::fs::metadata(dir.join(name)).await?.len());
    }
    Ok(total)
}

/// `torrent`'s announce URLs other than ours, one per tier, in order.
fn foreign_tiers(torrent: &Torrent, announce: &AnnounceSet) -> Vec<String> {
    torrent
        .announce_tiers()
        .into_iter()
        .flatten()
        .filter(|url| !announce.tiers().iter().any(|ours| ours.as_str() == url))
        .collect()
}

/// `data` announcing to our tiers first and then `upstream`'s, one URL per
/// tier: the client's copy of a joined friend's torrent.
fn with_upstream(data: &[u8], announce: &AnnounceSet, upstream: &[String]) -> Result<Vec<u8>> {
    let mut torrent = Torrent::read_from_bytes(data).context("parsing a friend's .torrent")?;
    let tiers: Vec<Vec<String>> = announce
        .tiers()
        .iter()
        .map(|url| vec![url.to_string()])
        .chain(upstream.iter().map(|url| vec![url.clone()]))
        .collect();
    torrent.announce = Some(announce.primary().to_string());
    torrent.announce_list = (tiers.len() > 1).then_some(tiers);
    Ok(torrent.encode())
}

/// Write a `.torrent` into the cache, creating `torrent_dir` if this is the
/// first one. Blocking; callers run it off the runtime.
fn write_torrent_file(path: &Path, data: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, data)
}

/// [`write_torrent_file`] off the runtime: the one way the `.torrent` cache
/// is written from async code.
async fn write_cached(path: &Path, data: Vec<u8>) -> Result<()> {
    let target = path.to_path_buf();
    tokio::task::spawn_blocking(move || write_torrent_file(&target, &data))
        .await
        .context("cache write task panicked")?
        .with_context(|| format!("writing {}", path.display()))
}

/// The `.torrent` at `path`, or `None` when nothing is cached there.
async fn read_cached(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    match tokio::fs::read(path).await {
        Ok(data) => Ok(Some(data)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

/// A single-file torrent points `content_path` straight at the file.
///
/// `Path` compares by components, so `.` segments and trailing separators are
/// two spellings of one path. Deliberately not `canonicalize`: these are paths in
/// another container's filesystem, which this process cannot stat.
fn matches_content_path(torrent: &TorrentSummary, target: &Path) -> bool {
    Path::new(&torrent.content_path) == target
}

/// Whether this torrent could hold `target` somewhere inside it, so is worth
/// asking for its file list.
///
/// Only a torrent whose content path is a directory above `target` can: a
/// single-file torrent's content path is its one file, which
/// [`matches_content_path`] has already ruled out. A torrent that reports no
/// content path falls back to its save path. Compared component-wise, so
/// `/downloads/tv` does not appear to contain `/downloads/tv-archive/...` the
/// way a string prefix check would.
fn could_contain(torrent: &TorrentSummary, target: &Path) -> bool {
    if torrent.save_path.is_empty() {
        return false;
    }
    if torrent.content_path.is_empty() {
        return target.starts_with(&torrent.save_path);
    }
    let content = Path::new(&torrent.content_path);
    target != content && target.starts_with(content)
}

/// Whether any file in the torrent resolves to `target`.
fn contains_file(save_path: &Path, files: &[TorrentFileEntry], target: &Path) -> bool {
    files
        .iter()
        .any(|file| save_path.join(&file.name) == target)
}

#[cfg(test)]
mod tests;
