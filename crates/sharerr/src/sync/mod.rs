//! The reconciliation loop.
//!
//! One pass is: discover what carries the tag, diff it against what sharerr has
//! recorded, share what is new, and withdraw what is no longer tagged. It is
//! **idempotent** — running it twice in a row makes no second change — and
//! **additive** — withdrawing a share removes a torrent and never a file.
//!
//! Failures are per item. One unreadable file, one rejected torrent, or one series
//! that vanished mid-run marks that item `Failed` with the reason and the pass
//! continues. A library of five hundred files must not be held hostage by one.

pub mod seed;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use secrecy::SecretString;
use sha2::{Digest, Sha256};
use sharerr_arr::{ArrClient, Discovered};
use sharerr_client::TorrentClient;
use sharerr_core::config::{LibraryKind, secret_keys};
use sharerr_core::endpoint::AdvertisedEndpoint;
use sharerr_core::paths::PathResolver;
use sharerr_core::{Config, MediaSource, ShareState, SharedItem};
use sharerr_store::{FileStamp, ItemOrigin, RunSummary, Store, Vault};
use sharerr_torrent::{AnnounceSet, BuiltinTracker, TrackerProvider, title};

use crate::library::DirectoryScanner;
use seed::{AnnounceRefresh, FriendTorrents, SeedOutcome, Seeder};

/// A short, non-secret fingerprint of a tracker token — truncated SHA-256, hex.
///
/// Never the token itself: this is what gets stored per item and read back by
/// the items page purely to answer "is this the currently configured token".
/// Shared between [`token_fingerprint`] (which derives it from a built
/// announce URL) and `web::items` (which derives it from the raw token to
/// compare against).
pub(crate) fn fingerprint(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))[..12].to_owned()
}

/// [`fingerprint`] of the token embedded in `announce`'s primary URL — `None`
/// when the tracker carries no token at all. See [`Syncer::share`], which
/// records this per item as its torrent is built or confirmed.
pub(crate) fn token_fingerprint(announce: &AnnounceSet) -> Option<String> {
    let token = sharerr_torrent::token_from_announce_url(announce.primary())?;
    Some(fingerprint(&token))
}

#[cfg(test)]
mod fingerprint_tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn announce(primary: &str) -> AnnounceSet {
        AnnounceSet::single(url::Url::parse(primary).unwrap())
    }

    #[test]
    fn the_same_token_always_fingerprints_the_same_way() {
        assert_eq!(fingerprint("s3cret"), fingerprint("s3cret"));
    }

    #[test]
    fn different_tokens_fingerprint_differently() {
        assert_ne!(fingerprint("s3cret"), fingerprint("different"));
    }

    /// Never the token itself — the whole point of storing this instead.
    #[test]
    fn the_fingerprint_does_not_contain_the_token() {
        assert!(!fingerprint("s3cret").contains("s3cret"));
    }

    #[test]
    fn an_announce_url_with_no_token_fingerprints_to_none() {
        assert_eq!(
            token_fingerprint(&announce("http://sharerr.example/announce")),
            None
        );
    }

    #[test]
    fn an_announce_url_with_a_token_fingerprints_it() {
        let with = token_fingerprint(&announce("http://sharerr.example/announce/tok1"));
        let other = token_fingerprint(&announce("http://sharerr.example/announce/tok2"));
        assert!(with.is_some());
        assert_ne!(with, other);
    }
}

/// Anything that can answer "which files should be shared right now?".
///
/// The *arr clients and the directory scanner disagree about everything except
/// that question, which is why the trait is one method wide plus a label. The
/// label matters to the loop: [`Discovery::scanned`] records which sources
/// answered, and only an answering source may have items withdrawn.
#[async_trait::async_trait]
pub trait LibrarySource: Send + Sync {
    /// Which [`MediaSource`] this source's items carry.
    fn kind(&self) -> MediaSource;
    /// Every file this source currently wants shared. The tag is the *arr
    /// share marker; sources without tags ignore it.
    async fn discover(&self, tag: &str) -> Result<SourceScan>;
}

/// What one source's discovery produced.
#[derive(Debug)]
pub struct SourceScan {
    pub items: Vec<Discovered>,
    /// Whether every corner of the source was listed. `false` — a directory
    /// walk that could not read one subtree — means the items are still shared,
    /// because sharing is additive, but nothing may be withdrawn on this
    /// source's behalf: an absent item may simply have been in the part that
    /// was not seen.
    pub complete: bool,
    /// Which friends each `file_id` is for, when it carries only `<tag>-<friend>`
    /// tags. Empty for a source with no tags.
    pub audience: HashMap<i64, Vec<String>>,
}

#[async_trait::async_trait]
impl LibrarySource for ArrClient {
    fn kind(&self) -> MediaSource {
        ArrClient::kind(self)
    }

    async fn discover(&self, tag: &str) -> Result<SourceScan> {
        let found = self.discover_with_audience(tag).await?;
        Ok(SourceScan {
            items: found.items,
            // An *arr answer is its whole database: there is no partial success.
            complete: true,
            audience: found.audience,
        })
    }
}

#[async_trait::async_trait]
impl LibrarySource for DirectoryScanner {
    fn kind(&self) -> MediaSource {
        MediaSource::Directory
    }

    async fn discover(&self, _tag: &str) -> Result<SourceScan> {
        // A directory has no tag — being in it is the tag. The walk is
        // filesystem-bound, so it runs off the async loop; a library on a slow
        // or remote mount must not stall /health while it is listed.
        let scanner = self.clone();
        let outcome = tokio::task::spawn_blocking(move || scanner.scan_all()).await??;
        Ok(SourceScan {
            items: outcome.items,
            complete: outcome.incomplete == 0,
            audience: HashMap::new(),
        })
    }
}

pub struct Syncer {
    config: Config,
    store: Store,
    /// Every configured library source — the *arr apps, then the directory
    /// scanner when any `[[library]]` is set — in a stable order.
    ///
    /// A list rather than one field per source: five named `Option`s would mean
    /// five places to edit for a sixth, and the discovery loop treats them
    /// identically anyway — the differences live behind [`LibrarySource`].
    sources: Vec<Box<dyn LibrarySource>>,
    tracker: Arc<dyn TrackerProvider>,
    /// Owns the torrent client too — the syncer reads it through
    /// [`Seeder::client`], so there is exactly one handle to keep consistent.
    seeder: Seeder,
    resolver: PathResolver,
    limits: std::sync::Mutex<LimitsMemo>,
    /// Minutes past local midnight; the system clock, or a fixed one in tests.
    clock: fn() -> u16,
}

/// What this syncer has already done about seeding limits.
#[derive(Debug, Default)]
struct LimitsMemo {
    /// Torrents whose limits this syncer has already brought into line with
    /// `[seeding]`; see [`Syncer::reconcile_limits`]. Per syncer lifetime on purpose:
    /// a settings save rebuilds the syncer, which is exactly when the configured
    /// goal can have changed.
    applied: HashSet<String>,
    /// The upload cap the last pass applied: the normal one, or the quiet one
    /// inside `[seeding] quiet_hours`. A pass that lands on the other side of a
    /// window edge clears `applied`, so every torrent takes the new cap once.
    cap: Option<Option<u64>>,
}

/// What every item in one reconciliation pass shares.
struct PassContext<'a> {
    announce: &'a AnnounceSet,
    /// [`token_fingerprint`] of `announce`, computed once for the pass.
    token_fp: Option<String>,
    live: &'a HashMap<String, &'a sharerr_client::TorrentSummary>,
    torrents: &'a [sharerr_client::TorrentSummary],
    /// Which friend's swarm each item joined, for those that did.
    origins: &'a HashMap<(MediaSource, i64), ItemOrigin>,
    /// The torrents this pass sent the configured seeding limits to.
    limits_applied: &'a HashSet<String>,
    dry_run: bool,
}

impl std::fmt::Debug for Syncer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Syncer")
            .field("tag", &self.config.tag)
            .field(
                "sources",
                &self.sources.iter().map(|s| s.kind()).collect::<Vec<_>>(),
            )
            .finish_non_exhaustive()
    }
}

/// What one pass did. Mirrors the `sync_runs` row, plus a count of items that were
/// already correct — the number that should be everything on a repeat run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncReport {
    pub discovered: usize,
    pub added: usize,
    pub reused: usize,
    pub unchanged: usize,
    pub unshared: usize,
    pub failed: usize,
    /// Library sources that could not be scanned at all. Their existing shares
    /// are left untouched, so this is a gap in coverage rather than a set of
    /// failed items.
    pub sources_failed: usize,
    /// Why the `[[library]]` directory scan fell short this pass, if it did —
    /// the outright failure reason, or a note that the walk was incomplete.
    /// `None` when every library path read cleanly (or none is configured).
    /// Carried as text so `commands::serve::background` can notify once per
    /// distinct reason rather than once per pass.
    pub library_unreadable: Option<String>,
    /// Shares withdrawn this pass because their share-until date passed.
    pub ended: usize,
    /// Torrents sharerr built that the client reports stopped (paused).
    pub stopped: Vec<Flagged>,
    /// Torrents sharerr built that were gone from the client this pass, and
    /// that the pass adds back.
    pub removed: Vec<Flagged>,
    /// Seeding items whose file changed on disk since sharerr built the
    /// torrent, so its pieces no longer match.
    pub changed: Vec<Flagged>,
}

/// One item a pass found something wrong with, for a notification to name.
/// `commands::serve::background` dedupes on `hash` across passes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Flagged {
    pub hash: String,
    pub title: String,
}

impl SyncReport {
    fn to_summary(&self) -> RunSummary {
        RunSummary {
            discovered: self.discovered as i64,
            added: (self.added + self.reused) as i64,
            unshared: (self.unshared + self.ended) as i64,
            failed: (self.failed + self.sources_failed) as i64,
            error: None,
        }
    }

    /// How this pass reads to an operator — the same wording the status
    /// page's glance and Diagnostics' run history use, via the same
    /// `RunSummary` they render, so a sync triggered from a "Retry now" or
    /// "Force rebuild" button cannot describe itself differently from the
    /// row it will show up as in the run history a moment later.
    pub(crate) fn describe(&self, with_discovered: bool) -> (String, bool) {
        self.to_summary().describe(with_discovered)
    }

    /// Whether anything needs an operator's attention.
    pub fn has_problems(&self) -> bool {
        self.failed > 0 || self.sources_failed > 0
    }
}

impl std::fmt::Display for SyncReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} discovered, {} added, {} reused, {} unchanged, {} unshared, {} failed",
            self.discovered, self.added, self.reused, self.unchanged, self.unshared, self.failed
        )?;
        if self.ended > 0 {
            write!(f, " ({} share(s) ended on their date)", self.ended)?;
        }
        if self.sources_failed > 0 {
            write!(
                f,
                " ({} source(s) could not be scanned; their shares were left alone)",
                self.sources_failed
            )?;
        }
        Ok(())
    }
}

/// The outcome of asking every configured library source what carries the tag.
#[derive(Debug, Default)]
struct Discovery {
    items: Vec<Discovered>,
    /// Sources that answered at all — the pass is abandoned when this is empty.
    scanned: HashSet<MediaSource>,
    /// Sources that answered *completely*. **Only these may have items
    /// withdrawn** — see [`Syncer::withdraw_untagged`]. A source that answered
    /// but could not list part of itself shares what it found and withdraws
    /// nothing.
    withdrawable: HashSet<MediaSource>,
    /// Who each answering source's items are for, from [`SourceScan::audience`].
    /// A source that failed has no entry, and keeps what it last recorded.
    audiences: Vec<(MediaSource, HashMap<i64, Vec<String>>)>,
    failures: usize,
    /// The directory scanner's shortfall, if any — see
    /// [`SyncReport::library_unreadable`].
    library_unreadable: Option<String>,
}

impl Syncer {
    /// Wire everything from configuration and the vault.
    ///
    /// `endpoint` is the *live* advertised endpoint, shared with whatever keeps
    /// it fresh — `serve` hands in the one its gluetun poller updates, so a
    /// rotated forwarded port reaches the next announce URL without rebuilding
    /// the syncer. One-shot commands build a static one from configuration.
    pub async fn build(config: &Config, endpoint: Arc<AdvertisedEndpoint>) -> Result<Self> {
        Self::build_with_store(config, endpoint, async {
            // This handle closes the runs it records, so it is the one that prunes
            // them.
            Store::open(&config.database_path(), (&config.retention).into())
                .await
                .with_context(|| format!("opening {}", config.database_path().display()))
        })
        .await
    }

    /// [`Self::build`] on a store the caller supplies, such as `serve`'s, which
    /// already holds a pool for this file. `store` is only polled once every
    /// credential has been read — see below.
    pub async fn build_with_store(
        config: &Config,
        endpoint: Arc<AdvertisedEndpoint>,
        store: impl Future<Output = Result<Store>>,
    ) -> Result<Self> {
        // Off the runtime — `serve` calls this on a timer *while already serving
        // HTTP*. See `secrets::open_vault_async`.
        let vault = crate::secrets::open_vault_async(config).await?;

        // Every credential is read before anything is *opened*. `serve` retries this
        // whole function on a timer while the vault is incomplete, and opening the
        // store is the expensive half: it creates the data directory, builds a
        // connection pool, and runs the migrations. Ordering it after the cheap
        // lookups keeps a not-yet-configured instance from doing that work — and
        // from materialising sharerr.db — every time round the loop.
        let qbit = build_client(config, &vault)?;

        let mut sources: Vec<Box<dyn LibrarySource>> = Vec::new();
        for source in MediaSource::ARRS.iter().copied() {
            if let Some(client) = build_arr(source, config, &vault)? {
                sources.push(Box::new(client));
            }
        }
        if !config.library.is_empty() {
            sources.push(Box::new(DirectoryScanner::new(config.library.clone())));
        }
        if sources.is_empty() {
            bail!(
                "no library source is configured — there is nothing to share. Set at \
                 least one of sonarr, radarr, lidarr, readarr or whisparr, or a \
                 [[library]] directory."
            );
        }

        let tracker = build_tracker(endpoint, &vault)?;

        // Resolved here rather than inside the seeder, which should not have to
        // know which client it is driving.
        let client_config = config.torrent_client();
        let seeder = Seeder {
            client: Arc::clone(&qbit),
            category: client_config.category.to_owned(),
            tag: client_config.tag.to_owned(),
            skip_checking: client_config.skip_checking,
            seeding: config.seeding,
            sidecar_roots: sidecar_roots(config),
            torrent_dir: config.torrent_dir(),
            confirmed: Default::default(),
            friends_http: sharerr_client::http_client_with_timeout(std::time::Duration::from_secs(
                60,
            ))
            .map_err(|err| anyhow::anyhow!("building the HTTP client for friends: {err}"))?,
        };

        let store = store.await?;

        Ok(Self::new(config.clone(), store, sources, tracker, seeder))
    }

    /// Assemble from already-built parts.
    ///
    /// [`Self::build`] is the production path; this exists so tests can inject
    /// clients pointed at a mock stack without a vault or a master key in the
    /// process environment.
    pub(crate) fn new(
        config: Config,
        store: Store,
        sources: Vec<Box<dyn LibrarySource>>,
        tracker: Arc<dyn TrackerProvider>,
        seeder: Seeder,
    ) -> Self {
        Self {
            resolver: config.resolver(),
            config,
            store,
            sources,
            tracker,
            seeder,
            limits: std::sync::Mutex::default(),
            clock: crate::localtime::minute_of_day,
        }
    }

    /// The same syncer on a fixed clock, for quiet-hours tests.
    #[cfg(test)]
    pub(crate) fn with_clock(mut self, clock: fn() -> u16) -> Self {
        self.clock = clock;
        self
    }

    /// The upload cap for now: `[seeding] quiet_hours`' one inside the
    /// window, the seeder's normal one outside it.
    fn upload_cap_now(&self) -> Option<u64> {
        self.seeder.seeding.upload_limit_at((self.clock)())
    }

    fn limits_memo(&self) -> Result<std::sync::MutexGuard<'_, LimitsMemo>> {
        self.limits
            .lock()
            .map_err(|_| anyhow::anyhow!("limits memo lock poisoned"))
    }

    /// Note which cap this pass applies, and forget which torrents already
    /// have one if it changed since the last pass.
    fn track_cap_in_force(&self) -> Result<()> {
        let cap = self.upload_cap_now();
        let mut memo = self.limits_memo()?;
        if memo.cap.is_some_and(|previous| previous != cap) {
            memo.applied.clear();
        }
        memo.cap = Some(cap);
        Ok(())
    }

    /// Bring the already-seeding torrents' limits into line with `[seeding]`,
    /// each once per syncer lifetime, in one batch. Returns the hashes the
    /// goal was sent to.
    ///
    /// The cap and ratio used to bind at add time only; this is what makes a
    /// later change reach the torrents already seeding. Gated three ways:
    ///
    /// - once per hash per syncer, because the syncer is rebuilt on every
    ///   settings save, so "first pass after a rebuild" is precisely "the
    ///   configured goal may have changed";
    /// - only when what the client reports differs from the goal
    ///   ([`sharerr_client::SeedingLimits::matches`]), which keeps a
    ///   restart's first pass off the wire for every torrent already right —
    ///   a client that cannot report the cap (rTorrent) pays one apply per
    ///   rebuild instead;
    /// - and only for torrents sharerr created: an adopted torrent carries the
    ///   operator's own limits.
    ///
    /// A field with no configured value is never touched — removing a goal
    /// from `[seeding]` stops sharerr restating it, but clearing it off the
    /// torrents is done in the client, so a limit the operator tuned by hand
    /// on one of sharerr's torrents is not undone behind their back.
    ///
    /// A failed batch is not remembered, so the next pass retries it.
    async fn reconcile_limits(
        &self,
        discovered: &[Discovered],
        known: &HashMap<(MediaSource, i64), SharedItem>,
        live: &HashMap<String, &sharerr_client::TorrentSummary>,
    ) -> Result<HashSet<String>> {
        let goal = sharerr_client::SeedingLimits {
            upload_limit_kib: self.upload_cap_now(),
            ratio_limit: self.seeder.seeding.ratio_limit,
        };
        let due: Vec<&str> = {
            let mut memo = self.limits_memo()?;
            let mut due = Vec::new();
            for item in discovered {
                let Some(known) = known.get(&item.key()) else {
                    continue;
                };
                let Some(hash) = known.info_hash.as_deref() else {
                    continue;
                };
                let Some(reported) = live.get(hash) else {
                    continue;
                };
                if !known.created_by_sharerr
                    || known.state != ShareState::Seeding
                    || memo.applied.contains(hash)
                {
                    continue;
                }
                if goal.matches(reported) {
                    memo.applied.insert(hash.to_owned());
                } else {
                    due.push(hash);
                }
            }
            due
        };
        if due.is_empty() {
            return Ok(HashSet::new());
        }
        self.seeder
            .client
            .set_limits_many(&due, &goal)
            .await
            .with_context(|| format!("applying seeding limits to {} torrent(s)", due.len()))?;
        let applied: HashSet<String> = due.into_iter().map(str::to_owned).collect();
        self.limits_memo()?.applied.extend(applied.iter().cloned());
        Ok(applied)
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    /// Run one reconciliation pass.
    ///
    /// A dry run reports what would change and writes nothing — no torrents, no
    /// database rows, not even a `sync_runs` entry.
    pub async fn run(&self, dry_run: bool) -> Result<SyncReport> {
        let run_id = if dry_run {
            None
        } else {
            Some(self.store.begin_run().await?)
        };

        let outcome = self.reconcile(dry_run).await;

        if let Some(run_id) = run_id {
            let summary = match &outcome {
                Ok(report) => report.to_summary(),
                // A run that failed outright is still worth recording; an operator
                // looking at history needs to see the gap and its reason.
                Err(err) => RunSummary {
                    error: Some(format!("{err:#}")),
                    ..Default::default()
                },
            };
            if let Err(err) = self.store.finish_run(run_id, &summary).await {
                tracing::warn!(%err, "could not record the sync run");
            }
        }

        outcome
    }

    async fn reconcile(&self, dry_run: bool) -> Result<SyncReport> {
        let mut report = SyncReport::default();
        if !dry_run {
            self.track_cap_in_force()?;
        }

        // Refuse early rather than building torrents that announce into the void.
        let announce = self.tracker.announce_set()?;

        // Three independent reads, overlapped: the *arr walk is the long pole,
        // and the torrent list plus the store snapshot ride under it instead of
        // queueing behind it. The torrent list is fetched once for the whole
        // pass — the hash set answers "is it still live", and the summaries feed
        // the seeder's cross-seed search without a refetch per item. This is
        // also what makes the loop self-healing: a torrent removed behind
        // sharerr's back is simply absent here and gets re-added.
        let (discovery, torrents, known_items, stamps, ends, origins) = tokio::join!(
            self.discover(),
            self.seeder.client.list(),
            self.store.all_items(),
            self.store.file_stamps(),
            self.store.share_ends(),
            self.store.item_origins()
        );
        // Only the changed-file check reads these, and it is a notification,
        // not a reason to fail the pass.
        let stamps = stamps.unwrap_or_else(|err| {
            tracing::warn!(%err, "could not read the recorded file stamps");
            HashMap::new()
        });

        let discovered = &discovery.items;
        report.discovered = discovered.len();
        report.sources_failed = discovery.failures;
        report.library_unreadable = discovery.library_unreadable.clone();

        // If nothing answered, every item looks untagged. Withdrawing the entire
        // library because Sonarr happened to be restarting would be far worse than
        // doing nothing, so this is the one failure that stops the pass.
        if discovery.scanned.is_empty() {
            bail!("no library source could be scanned — nothing was changed");
        }
        // Unlike the stamps, a failure here stops the pass: carrying on would
        // share again what an operator set to stop.
        let ends = ends.context("reading share-until dates")?;
        // Stopping too: an announce refresh without them would drop a joined
        // friend's tracker.
        let origins = origins.context("reading which friends' swarms items joined")?;
        let now = sharerr_core::endpoint::now_epoch();

        // Before anything is shared, and stopping the pass on failure: an item
        // reaching the feed ahead of its audience would be offered to everyone.
        if !dry_run {
            for (kind, audience) in &discovery.audiences {
                self.store
                    .replace_audience(*kind, audience)
                    .await
                    .with_context(|| format!("recording who {kind}'s items are for"))?;
            }
        }

        let torrents = torrents.context("listing torrents")?;
        // Hashes are compared lowercase: every adapter reports them so, and the
        // stored side is folded while `known` is built below rather than per
        // item in `share`. Every writer already produces lowercase hex, so
        // folding the stored hash in place changes nothing looked up by it.
        //
        // Keyed by hash for two things at once: whether the torrent is still
        // live (key presence — a plain `HashSet` would otherwise sit beside
        // this and say nothing a lookup here doesn't), and what the client
        // itself reports for its ratio, read on the Unchanged fast path below
        // and written to the store via `Store::set_ratio`.
        let live: HashMap<String, &sharerr_client::TorrentSummary> =
            torrents.iter().map(|t| (t.hash.clone(), t)).collect();

        let known: HashMap<(MediaSource, i64), SharedItem> = known_items?
            .into_iter()
            .map(|mut item| {
                if let Some(hash) = &mut item.info_hash {
                    hash.make_ascii_lowercase();
                }
                (item.key(), item)
            })
            .collect();

        let limits_applied = if dry_run {
            HashSet::new()
        } else {
            self.reconcile_limits(discovered, &known, &live)
                .await
                .unwrap_or_else(|err| {
                    tracing::warn!(
                        error = format!("{err:#}"),
                        "could not apply the configured seeding limits"
                    );
                    HashSet::new()
                })
        };

        let pass = PassContext {
            announce: &announce,
            token_fp: token_fingerprint(&announce),
            live: &live,
            torrents: &torrents,
            origins: &origins,
            limits_applied: &limits_applied,
            dry_run,
        };
        for item in discovered {
            if ends.get(&item.key()).is_some_and(|&until| until <= now) {
                if let Some(known) = known.get(&item.key())
                    && known.state != ShareState::Unshared
                    && (dry_run || self.unshare_one(known).await.is_ok())
                {
                    tracing::info!(item = %item.spec, "share ended on its date");
                    report.ended += 1;
                }
                continue;
            }
            self.watch(item, known.get(&item.key()), &pass, &stamps, &mut report)
                .await;
            match self.share(item, &pass, known.get(&item.key())).await {
                Ok(Step::Added) => report.added += 1,
                Ok(Step::Reused) => report.reused += 1,
                Ok(Step::Unchanged) => report.unchanged += 1,
                Err(err) => {
                    report.failed += 1;
                    // The reason has to survive to the next run, or an operator
                    // sees only a count and no cause.
                    tracing::error!(
                        item = %item.spec,
                        file = %item.arr_path.display(),
                        error = format!("{err:#}"),
                        "could not share item"
                    );
                    if !dry_run {
                        let _ = self
                            .store
                            .set_state(
                                item.source,
                                item.file_id,
                                ShareState::Failed,
                                Some(&format!("{err:#}")),
                            )
                            .await;
                    }
                }
            }
        }

        let tagged: HashSet<(MediaSource, i64)> = discovered.iter().map(Discovered::key).collect();
        report.unshared = self
            .withdraw_untagged(&known, &tagged, &discovery.withdrawable, dry_run)
            .await;

        Ok(report)
    }

    /// Ask every configured library source what carries the tag.
    ///
    /// One source failing does not abort the pass — the module's whole contract
    /// is that a healthy library is not held hostage by a broken neighbour, and
    /// "Sonarr has the tag, Radarr does not" is a routine setup that surfaces as a
    /// hard error from [`sharerr_arr::ArrError::TagNotFound`].
    async fn discover(&self) -> Discovery {
        // The sources are independent, so scan them concurrently: the phase
        // costs the slowest source's walk rather than the sum of all of them.
        // `join_all` preserves input order, which keeps the fold — and the log
        // lines — stable regardless of which source answers first.
        let results = futures::future::join_all(
            self.sources
                .iter()
                .map(|source| async { (source.kind(), source.discover(&self.config.tag).await) }),
        )
        .await;

        let mut discovery = Discovery::default();
        for (kind, result) in results {
            match result {
                Ok(scan) => {
                    discovery.scanned.insert(kind);
                    if scan.complete {
                        discovery.withdrawable.insert(kind);
                    } else {
                        tracing::warn!(
                            service = %kind,
                            "the scan was incomplete — new files are still shared, but \
                             nothing is withdrawn until the whole library can be listed"
                        );
                        if kind == MediaSource::Directory {
                            discovery.library_unreadable = Some(
                                "part of a library could not be listed — new files are \
                                 still shared, but nothing is withdrawn until the whole \
                                 library can be read; see the log for which directory"
                                    .to_owned(),
                            );
                        }
                    }
                    discovery.items.extend(scan.items);
                    discovery.audiences.push((kind, scan.audience));
                }
                Err(err) => {
                    discovery.failures += 1;
                    let reason = format!("{err:#}");
                    tracing::error!(
                        service = %kind,
                        error = reason,
                        "discovery failed — everything already shared from this source \
                         will be left exactly as it is"
                    );
                    if kind == MediaSource::Directory {
                        discovery.library_unreadable = Some(reason);
                    }
                }
            }
        }

        discovery
    }

    /// Note what has happened to a torrent sharerr built since the last pass,
    /// for the `torrent_interrupted` and `file_changed` notifications. Reports
    /// only: a removed torrent is re-added by [`Self::share`] as it always
    /// was, and a stopped one or a changed file is left for the operator.
    ///
    /// Adopted torrents are not sharerr's to watch, so only an item whose
    /// torrent sharerr created is looked at.
    async fn watch(
        &self,
        item: &Discovered,
        known: Option<&SharedItem>,
        pass: &PassContext<'_>,
        stamps: &HashMap<(MediaSource, i64), FileStamp>,
        report: &mut SyncReport,
    ) {
        let Some(known) = known else { return };
        let Some(hash) = &known.info_hash else { return };
        if known.state != ShareState::Seeding || !known.created_by_sharerr {
            return;
        }
        let flagged = || Flagged {
            hash: hash.clone(),
            title: known.release_title.clone(),
        };
        match pass.live.get(hash) {
            None => {
                report.removed.push(flagged());
                return;
            }
            Some(torrent) if torrent.is_stopped => report.stopped.push(flagged()),
            Some(_) => {}
        }

        let Ok(paths) = self.resolver.resolve_for(item.source, &item.arr_path) else {
            return;
        };
        // A file that cannot be read now is `share`'s to report, not this.
        let Some(now) = tokio::fs::metadata(&paths.sharerr)
            .await
            .ok()
            .as_ref()
            .and_then(FileStamp::of)
        else {
            return;
        };
        match stamps.get(&known.key()) {
            Some(built) if *built != now => report.changed.push(flagged()),
            Some(_) => {}
            // A row from before stamps were recorded: what is there now is
            // the best baseline there is.
            None if !pass.dry_run => {
                if let Err(err) = self
                    .store
                    .set_file_stamp(item.source, item.file_id, Some(now))
                    .await
                {
                    tracing::warn!(item = %item.spec, %err, "could not record the file stamp");
                }
            }
            None => {}
        }
    }

    async fn share(
        &self,
        item: &Discovered,
        pass: &PassContext<'_>,
        known: Option<&SharedItem>,
    ) -> Result<Step> {
        let PassContext {
            announce,
            token_fp,
            live,
            torrents,
            origins,
            dry_run,
            ..
        } = pass;
        let dry_run = *dry_run;
        // Already seeding, and qBittorrent agrees. This is the branch that makes a
        // repeat run a no-op — except when the advertised endpoint has moved
        // since the torrent was built, in which case its announce URLs are
        // brought up to date in place. Failure there is a warning, not a failed
        // item: the torrent is still seeding, just announcing to a stale
        // address, and the comparison stays stale so the next pass retries.
        if let Some(known) = known
            && known.state == ShareState::Seeding
            && let Some(hash) = &known.info_hash
            && let Some(&reported) = live.get(hash)
        {
            if !dry_run {
                self.confirm_live(item, known, hash, reported, pass).await;
            }
            return Ok(Step::Unchanged);
        }

        // Fill in what the source could not say about the file, by reading the
        // file. Sonarr and Radarr report `mediaInfo` and never reach this; a
        // `[[library]]` directory has no application to report anything, and an
        // *arr file whose analysis has not run looks identical from here.
        //
        // Ahead of the release title on purpose: `title::synthesize` folds the
        // resolution and codec into the name it invents, so the metadata has to
        // exist before the title is computed.
        //
        // The resolution here is opportunistic and its failure is *not* handled —
        // an unresolvable path simply yields no metadata. The authoritative
        // attempt, the one whose error fails the item, is still below, after the
        // row has been recorded.
        let mut item = std::borrow::Cow::Borrowed(item);
        if item.media.is_none()
            && let Ok(paths) = self.resolver.resolve_for(item.source, &item.arr_path)
        {
            // `probe` reads the file, which is blocking work on a runtime whose
            // other tasks are HTTP requests to Sonarr and qBittorrent. Off-thread
            // rather than stalling the executor for the length of a disk read.
            // The probe turns a backend's panic into `None` itself.
            let probed = tokio::task::spawn_blocking(move || sharerr_probe::probe(&paths.sharerr))
                .await
                .ok()
                .flatten();
            if probed.is_some() {
                item.to_mut().media = probed;
            }
        }
        let item = item.as_ref();

        // Path mapping only ever substitutes the prefix (`PathResolver::resolve`
        // joins the mapped root to `rest`, the part after `strip_prefix`), so the
        // file's basename is identical under `item.arr_path` and under
        // `paths.sharerr` once resolved. That means the release title can be
        // computed now, without waiting on resolution to succeed.
        let release_title = title::resolve(
            &item.spec,
            item.scene_name.as_deref(),
            item.original_path.as_deref(),
            item.media.as_ref(),
            &item.arr_path,
            item.scene.as_ref(),
        );

        if !dry_run {
            // Record before anything can fail — including resolution itself. A
            // `NotAbsolute` path (e.g. a Windows `C:\tv\…` path from Sonarr) used
            // to fail here before any row existed, so the `Failed` state set by
            // the caller below matched zero rows: the run summary said "1
            // failed" but the items page had no row and no `last_error`.
            let record = item.clone().into_shared_item(release_title.clone());
            self.store.upsert(&record).await?;
        }

        let paths = self
            .resolver
            .resolve_for(item.source, &item.arr_path)
            .with_context(|| format!("resolving {}", item.arr_path.display()))?;

        // Checked before hashing: discovering a missing file only after SHA-1ing
        // gigabytes would be a needlessly expensive way to find out. `try_exists`
        // rather than a blocking `exists()`: this runs per item on the async loop,
        // against a mount that may be remote.
        if !tokio::fs::try_exists(&paths.sharerr).await.unwrap_or(false) {
            // No mapping was involved for a directory, so pointing at [[path_map]]
            // would send the operator to the wrong setting.
            return Err(if item.source == MediaSource::Directory {
                anyhow::anyhow!(
                    "{} does not exist as sharerr sees it — check the [[library]] mount",
                    paths.sharerr.display()
                )
            } else {
                anyhow::anyhow!(
                    "{} does not exist as sharerr sees it (reported by {} as {}). Check [[path_map]]",
                    paths.sharerr.display(),
                    item.source,
                    paths.arr.display()
                )
            });
        }

        if dry_run {
            tracing::info!(
                item = %item.spec,
                release = %release_title,
                file = %paths.sharerr.display(),
                "would share"
            );
            return Ok(Step::Added);
        }

        // Before hashing, so a file rewritten while it hashes reads as changed
        // on the next pass rather than matching the stamp.
        let stamp_before_seed = tokio::fs::metadata(&paths.sharerr)
            .await
            .ok()
            .as_ref()
            .and_then(FileStamp::of);
        // A friend's torrent of the same file, to join rather than build.
        let matches = match self
            .store
            .catalog_matches(&item.spec, &item.ids, item.size)
            .await
        {
            Ok(matches) => matches,
            Err(err) => {
                tracing::warn!(item = %item.spec, %err, "could not read friends' catalogs");
                Vec::new()
            }
        };
        let friends = FriendTorrents {
            matches: &matches,
            joined: origins.get(&item.key()),
        };
        let outcome = self
            .seeder
            .seed(
                &paths,
                announce,
                torrents,
                known.and_then(|k| k.info_hash.as_deref()),
                item.media.as_ref(),
                friends,
            )
            .await?;
        let info_hash = outcome.info_hash().to_owned();
        // `None` for `Reused`: an operator's own torrent or a cross-seed is not
        // sharerr's to characterise, so `set_seeding` leaves the stored
        // `private` value exactly as it was rather than guessing. The same
        // goes for the file stamp, which only a torrent sharerr built has.
        //
        // A joined friend's torrent counts as reused: no new swarm was started.
        // It is sharerr's own, limits and withdrawal included, when sharerr
        // handed it to the client after checking it piece for piece.
        //
        // `added` is `(private, info_hash_v2)` of a torrent sharerr handed the
        // client itself, the one case that is sharerr's own.
        let (step, added, origin) = match outcome {
            SeedOutcome::Added {
                private,
                info_hash_v2,
                ..
            } => (Step::Added, Some((private, info_hash_v2)), None),
            SeedOutcome::Reused { upstream, .. } => {
                let origin = ItemOrigin {
                    peer_id: None,
                    upstream,
                };
                (Step::Reused, None, Some(origin))
            }
            SeedOutcome::Joined { origin, added, .. } => (
                Step::Reused,
                added.map(|added| (added.private, added.info_hash_v2)),
                Some(origin),
            ),
        };
        let created = added.is_some();
        let stamp = stamp_before_seed.filter(|_| created);
        let (private, info_hash_v2) =
            added.map_or((None, None), |(private, v2)| (Some(private), v2));
        self.store
            .set_seeding(
                item.source,
                item.file_id,
                &info_hash,
                token_fp.as_deref(),
                created,
                private,
            )
            .await?;
        // After `set_seeding`, which clears it: a hybrid torrent's second identity,
        // so the tracker admits its v2 announces too.
        if let Some(v2) = info_hash_v2 {
            self.store
                .set_info_hash_v2(item.source, item.file_id, &v2)
                .await?;
        }
        self.store
            .set_item_origin(item.source, item.file_id, origin.as_ref())
            .await?;
        if let Err(err) = self
            .store
            .set_file_stamp(item.source, item.file_id, stamp)
            .await
        {
            tracing::warn!(item = %item.spec, %err, "could not record the file stamp");
        }

        Ok(step)
    }

    /// The fast path for an item already seeding that the client agrees about:
    /// bring its limits and announce URLs up to date and record what the client
    /// reports. Every failure here is a warning, not a failed item: the torrent is
    /// still seeding, and the next pass retries.
    async fn confirm_live(
        &self,
        item: &Discovered,
        known: &SharedItem,
        hash: &str,
        reported: &sharerr_client::TorrentSummary,
        pass: &PassContext<'_>,
    ) {
        let (announce, token_fp) = (pass.announce, pass.token_fp.as_deref());
        let recovered;
        let upstream = match pass.origins.get(&item.key()) {
            Some(origin) => origin.upstream.as_slice(),
            None if !known.created_by_sharerr => {
                recovered = self.recover_upstream(item, hash, announce).await;
                recovered.as_slice()
            }
            None => &[],
        };
        let ratio = reported.ratio;
        let mut ratio_limit = reported.ratio_limit;
        // What the store records as the limit should be the one now in force,
        // not the reading from before this pass applied it.
        if pass.limits_applied.contains(hash) {
            ratio_limit = self.seeder.seeding.ratio_limit.or(ratio_limit);
        }
        match self.seeder.refresh_announce(hash, announce, upstream).await {
            // Either branch means the live torrent now genuinely matches
            // `announce.primary()`: a no-op refresh is still a confirmation. Confirmed
            // fingerprint and reported ratio land in the one write `confirm_seeding`
            // makes for them, which is what saves the second UPDATE most passes
            // would otherwise pay.
            Ok(AnnounceRefresh::Current | AnnounceRefresh::Updated) => {
                // A steady library confirms the same values every pass: skip
                // the write transaction when nothing would change.
                let unchanged = known.announce_token_fp.as_deref() == token_fp
                    && known.achieved_ratio == ratio
                    && known.ratio_limit_reported == ratio_limit;
                if unchanged {
                    return;
                }
                if let Err(err) = self
                    .store
                    .confirm_seeding(item.source, item.file_id, token_fp, ratio, ratio_limit)
                    .await
                {
                    tracing::warn!(
                        item = %item.spec,
                        error = %err,
                        "could not record the confirmed announce token and ratio"
                    );
                }
            }
            // Nothing was compared, so nothing is confirmed: leave the stored
            // fingerprint alone and the items page keeps showing this one as
            // not-yet-current rather than Valid. The ratio is still worth recording.
            Ok(AnnounceRefresh::NoCachedTorrent) => {
                tracing::debug!(
                    item = %item.spec,
                    info_hash = %hash,
                    "no cached .torrent to confirm the announce URL against"
                );
                self.record_ratio(item, known, ratio, ratio_limit).await;
            }
            Err(err) => {
                tracing::warn!(
                    item = %item.spec,
                    error = format!("{err:#}"),
                    "could not refresh announce URLs"
                );
                self.record_ratio(item, known, ratio, ratio_limit).await;
            }
        }
    }

    /// The trackers a torrent adopted before they were recorded carries in
    /// the client besides ours, recorded once so later passes read them from
    /// the store. A failure is a warning and an empty answer, retried on the
    /// next pass; a client that cannot export records an empty set, since
    /// asking again will not help.
    async fn recover_upstream(
        &self,
        item: &Discovered,
        hash: &str,
        announce: &AnnounceSet,
    ) -> Vec<String> {
        let upstream = match self.seeder.recover_upstream(hash, announce).await {
            Ok(upstream) => upstream.unwrap_or_default(),
            Err(err) => {
                tracing::warn!(
                    item = %item.spec,
                    error = format!("{err:#}"),
                    "could not read an adopted torrent's own trackers"
                );
                return Vec::new();
            }
        };
        let origin = ItemOrigin {
            peer_id: None,
            upstream,
        };
        if let Err(err) = self
            .store
            .set_item_origin(item.source, item.file_id, Some(&origin))
            .await
        {
            tracing::warn!(item = %item.spec, %err, "could not record an adopted torrent's trackers");
        }
        origin.upstream
    }

    /// Record the client-reported ratio alone, for a fast-path pass whose
    /// announce comparison confirmed nothing to fold it into via
    /// `Store::confirm_seeding` — see [`Self::share`]. A write failure is a
    /// warning, not a failed item: the torrent is still seeding either way.
    /// Nothing is written when the stored values already match.
    async fn record_ratio(
        &self,
        item: &Discovered,
        known: &SharedItem,
        ratio: Option<f64>,
        ratio_limit: Option<f64>,
    ) {
        if known.achieved_ratio == ratio && known.ratio_limit_reported == ratio_limit {
            return;
        }
        if let Err(err) = self
            .store
            .set_ratio(item.source, item.file_id, ratio, ratio_limit)
            .await
        {
            tracing::warn!(
                item = %item.spec,
                error = %err,
                "could not record the reported ratio"
            );
        }
    }

    /// Withdraw items whose tag was removed upstream.
    ///
    /// Removes the torrent and marks the row `Unshared`. **The file is never
    /// touched** — sharerr shares media it does not own.
    ///
    /// Nor is a torrent sharerr did not add. `Seeder::seed` reuses one that
    /// already covers the file rather than creating a duplicate, so an item can
    /// be Seeding under an infohash belonging to the operator's own torrent;
    /// removing that on withdrawal would stop a swarm sharerr was only ever a
    /// guest in. `created_by_sharerr` is what tells the two apart.
    async fn withdraw_untagged(
        &self,
        known: &HashMap<(MediaSource, i64), SharedItem>,
        tagged: &HashSet<(MediaSource, i64)>,
        withdrawable: &HashSet<MediaSource>,
        dry_run: bool,
    ) -> usize {
        let stale = known.values().filter(|item| {
            // Only withdraw on behalf of a source that answered completely. One
            // that failed to respond — or listed only part of itself — has said
            // nothing certain about what it still carries, and reading that
            // silence as "untagged everything" would tear down a working library
            // because a container was restarting.
            withdrawable.contains(&item.source)
                && !tagged.contains(&item.key())
                && matches!(
                    item.state,
                    ShareState::Seeding | ShareState::Pending | ShareState::Failed
                )
        });

        let mut count = 0;
        for item in stale {
            if dry_run {
                tracing::info!(item = %item.spec, "would unshare");
                count += 1;
                continue;
            }

            if self.unshare_one(item).await.is_ok() {
                count += 1;
            }
        }

        count
    }

    /// Remove `item`'s torrent from the client, if this instance added it,
    /// and mark it `Unshared` — the file itself is never touched. Shared by
    /// [`Self::withdraw_untagged`]'s tag-diff loop above and a manual
    /// "unshare" action an operator can trigger for one file directly,
    /// without waiting for its tag to disappear upstream first.
    pub(crate) async fn unshare_one(
        &self,
        item: &SharedItem,
    ) -> Result<(), sharerr_store::StoreError> {
        match (&item.info_hash, item.created_by_sharerr) {
            // Worth continuing on a failure: marking the row Unshared is still
            // correct, and the torrent can be cleaned up by hand.
            (Some(_), true) => self.remove_own_torrent(item, "").await,
            (Some(hash), false) => tracing::info!(
                %hash,
                item = %item.spec,
                "the torrent was already in the client before sharerr shared this \
                 file, so it is left running — only the share is withdrawn"
            ),
            (None, _) => {}
        }

        match self
            .store
            .set_state(item.source, item.file_id, ShareState::Unshared, None)
            .await
        {
            Ok(()) => {
                tracing::info!(item = %item.spec, "unshared (the file was not touched)");
                Ok(())
            }
            Err(err) => {
                tracing::warn!(item = %item.spec, %err, "could not mark unshared");
                Err(err)
            }
        }
    }

    /// Prepare `item` for a fresh torrent on the next sync pass: remove the
    /// current one from the client, if this instance owns it, and clear the
    /// item's torrent identity in the store — the manual counterpart to the
    /// self-healing behaviour `reconcile`'s own doc comment describes (a
    /// torrent removed behind sharerr's back is simply re-added). Does not
    /// itself run a pass; the caller triggers one immediately afterward so
    /// the rebuild happens now rather than at the next scheduled interval.
    pub(crate) async fn prepare_rebuild(
        &self,
        item: &SharedItem,
    ) -> Result<(), sharerr_store::StoreError> {
        self.remove_own_torrent(item, " before rebuilding").await;
        self.store
            .reset_for_rebuild(item.source, item.file_id)
            .await
    }

    /// Remove `item`'s torrent from the client when sharerr added it, and warn
    /// (naming the client, `when` appended) when the client refuses.
    async fn remove_own_torrent(&self, item: &SharedItem, when: &str) {
        let (Some(hash), true) = (&item.info_hash, item.created_by_sharerr) else {
            return;
        };
        if let Err(err) = self.seeder.client.remove(hash).await {
            let client = self.seeder.client.kind();
            tracing::warn!(%hash, %err, %client, "could not remove the torrent from the client{when}");
        }
    }
}

enum Step {
    Added,
    Reused,
    Unchanged,
}

/// The directory libraries `SeedingConfig::sidecars` applies to: subtitles go
/// with video, so a music or book library never has any to include.
fn sidecar_roots(config: &Config) -> Vec<std::path::PathBuf> {
    if !config.seeding.sidecars {
        return Vec::new();
    }
    config
        .library
        .iter()
        .filter(|library| matches!(library.kind, LibraryKind::Tv | LibraryKind::Movie))
        .map(|library| library.path.clone())
        .collect()
}

fn build_arr(kind: MediaSource, config: &Config, vault: &Vault) -> Result<Option<ArrClient>> {
    let Some(service) = config.service(kind) else {
        return Ok(None);
    };
    // Only called over `MediaSource::ARRS`, and every *arr app has a vault key.
    let Some(key_name) = secret_keys::credential_for(kind) else {
        return Ok(None);
    };
    let api_key = vault
        .get(key_name)?
        .with_context(|| format!("{kind} is configured but {key_name} is not in the vault"))?;

    Ok(Some(ArrClient::new(kind, &service.url, api_key)?))
}

/// Construct whichever torrent client the configuration selects.
///
/// Reads its credential from the vault under `client`'s own keys, so an operator
/// switching backends does not silently keep authenticating with the other
/// client's credential — see `checks::resolve_torrent_credential`, which is what
/// every other caller resolving a torrent-client credential goes through too.
fn build_client(config: &Config, vault: &Vault) -> Result<Arc<dyn TorrentClient>> {
    let client = config.torrent_client();
    let secret = |key: &'static str| -> Result<Option<SecretString>, String> {
        vault.get(key).map_err(|err| err.to_string())
    };

    let credential = crate::checks::resolve_torrent_credential(&client, &secret)
        .map_err(|reason| anyhow::anyhow!(reason))?
        .with_context(|| format!("no {} in the vault", client.credential.vault_key()))?;

    crate::checks::build_torrent_client(
        config.torrent_backend,
        client.url,
        client.login,
        credential,
    )
    .map_err(|reason| anyhow::anyhow!(reason))
}

fn build_tracker(
    endpoint: Arc<AdvertisedEndpoint>,
    vault: &Vault,
) -> Result<Arc<dyn TrackerProvider>> {
    let token = vault.get(secret_keys::TRACKER_TOKEN)?;
    let token = token.as_ref().map(secrecy::ExposeSecret::expose_secret);
    Ok(Arc::new(BuiltinTracker::new(endpoint, token)))
}
