//! SQLite-backed record of what sharerr has shared.
//!
//! Queries are built at runtime rather than with `sqlx::query!`, so building the
//! project never requires a live database or a checked-in `.sqlx` cache.

use std::collections::HashMap;
use std::path::Path;
use std::str::FromStr;
use std::sync::LazyLock;

use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{AssertSqlSafe, Row, SqlitePool};

use sharerr_core::endpoint::now_epoch;
use sharerr_core::model::{ExternalIds, MediaMeta, MediaSource, MediaSpec, ShareState, SharedItem};

/// A bound, not-yet-executed SQLite query — what [`Store::update_item`]
/// takes, spelled out once rather than at every call site.
pub(crate) type SqliteQuery<'q> =
    sqlx::query::Query<'q, sqlx::Sqlite, sqlx::sqlite::SqliteArguments>;

/// A single-row `UPDATE shared_items`: `$set` plus the tail [`Store::update_item`]
/// binds.
macro_rules! item_update {
    ($set:literal) => {
        sqlx::query(concat!(
            "UPDATE shared_items SET ",
            $set,
            ", updated_at = ? WHERE source = ? AND file_id = ?"
        ))
    };
}

pub(crate) static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("../../migrations");

/// Serialises [`Store::open`] within this process.
///
/// `ServeState::store()`'s check-then-open and `doctor`'s database check, which
/// `/api/v1/doctor` reaches in-process, can each open a pool against the same
/// file, so on a fresh start (or an upgrade with a pending migration) they can
/// race each other in two ways: the very
/// first connection's WAL/pragma setup against a brand new file can itself
/// return `SQLITE_BUSY` immediately rather than waiting out `busy_timeout`,
/// and sqlx-sqlite's own migration `lock`/`unlock` are no-ops over
/// migrations that are plain `CREATE TABLE`/`ALTER TABLE ADD COLUMN` with no
/// `IF NOT EXISTS`, so a migration loser fails with "already exists". Either
/// way the feed answers 503, or the syncer is marked blocked until the next
/// retry. This only needs to be process-wide, not cross-process: two `serve`
/// processes pointed at the same database file is already a
/// misconfiguration this project does not support.
static MIGRATE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("database error: {0}")]
    Sql(#[from] sqlx::Error),

    #[error("failed to apply migrations: {0}")]
    Migrate(#[from] sqlx::migrate::MigrateError),

    #[error("could not create data directory {path}: {source}")]
    DataDir {
        path: std::path::PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("stored row {id} is malformed: {detail}")]
    Malformed { id: i64, detail: String },

    #[error("password hashing failed: {0}")]
    PasswordHash(String),

    /// Every Argon2 slot (`sharerr_store::users`'s `HASH_SLOTS`) is in use —
    /// distinct from [`Self::PasswordHash`] so a caller can answer `503`
    /// rather than `500`: this is load, not a broken hash or a panicked task.
    #[error("too many concurrent password checks — try again shortly")]
    TooBusy,

    /// A name the UNIQUE constraint refused: a username or a friend's label,
    /// which `noun` names.
    #[error("there is already a {noun} called {name:?}")]
    NameTaken { noun: &'static str, name: String },

    /// A name or password rejected before anything was written. `&'static str`
    /// rather than `String` because every one of these is a fixed message safe
    /// to render straight back to the form.
    #[error("{0}")]
    InvalidInput(&'static str),

    /// A gossip URL that failed to parse. Carries the offending value because,
    /// unlike [`Self::InvalidInput`], the message isn't a fixed string —
    /// [`Store::set_peer_gossip_url`](crate::Store::set_peer_gossip_url) is
    /// the one place that validates a friend's advertised URL, so both
    /// `web::peers::set_gossip` and the `[[peers]]` bootstrap importer get
    /// the same rejection instead of each parsing (or not) on their own.
    #[error("{value:?} is not a valid URL: {source}")]
    InvalidGossipUrl {
        value: String,
        #[source]
        source: url::ParseError,
    },
}

impl StoreError {
    /// An `INSERT` failure, naming the `noun` called `name` when the UNIQUE
    /// constraint refused it.
    pub(crate) fn from_insert(err: sqlx::Error, noun: &'static str, name: &str) -> Self {
        match &err {
            sqlx::Error::Database(db) if db.is_unique_violation() => Self::NameTaken {
                noun,
                name: name.to_owned(),
            },
            _ => Self::Sql(err),
        }
    }
}

pub(crate) type Result<T> = std::result::Result<T, StoreError>;

#[derive(Debug, Clone)]
/// sharerr's SQLite database: what is shared, and every reconciliation run.
///
/// Cheap to clone — it is a connection pool handle, not a connection.
pub struct Store {
    pool: SqlitePool,
    /// How much history each self-growing table keeps — see [`crate::retention`].
    pub(crate) retention: crate::retention::RetentionCell,
    #[cfg(feature = "fault-injection")]
    pub(crate) fault: std::sync::Arc<crate::fault::Fault>,
}

impl Store {
    /// Open (creating if needed) the database at `path` and apply migrations,
    /// pruning the self-growing tables to `retention` (see [`crate::retention`]).
    pub async fn open(path: &Path, retention: crate::Retention) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| StoreError::DataDir {
                path: parent.to_path_buf(),
                source,
            })?;
        }

        let opts = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            // WAL keeps the periodic sync from blocking reads by the HTTP server.
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .foreign_keys(true)
            .busy_timeout(std::time::Duration::from_secs(10));

        // Held across both connecting and migrating: on a brand new file the
        // very first connection's WAL/pragma setup can itself race a second
        // pool doing the same (`SQLITE_BUSY`, immediate rather than retried:
        // `busy_timeout` does not cover it), before either reaches
        // `MIGRATOR.run`. See `MIGRATE_LOCK`.
        let _guard = MIGRATE_LOCK.lock().await;
        Self::from_options(opts, 5, retention).await
    }

    /// An ephemeral database, for tests.
    pub async fn open_in_memory() -> Result<Self> {
        // Foreign keys on, matching the file-backed options — the peer-endpoint
        // cascade is a property tests must exercise the way production runs it.
        let opts = SqliteConnectOptions::from_str("sqlite::memory:")?.foreign_keys(true);
        // A single connection: each new connection to `:memory:` would otherwise
        // get its own empty database.
        Self::from_options(opts, 1, crate::Retention::default()).await
    }

    async fn from_options(
        opts: SqliteConnectOptions,
        max_connections: u32,
        retention: crate::Retention,
    ) -> Result<Self> {
        let pool = SqlitePoolOptions::new()
            .max_connections(max_connections)
            // Recycling a connection is ordinarily harmless, but for `:memory:` the
            // database lives *in* the connection — retiring it would silently discard
            // everything. Disabled unconditionally; a file-backed pool just reconnects.
            .idle_timeout(None)
            .max_lifetime(None)
            .connect_with(opts)
            .await?;
        MIGRATOR.run(&pool).await?;
        Ok(Self {
            pool,
            retention: std::sync::Arc::new(std::sync::RwLock::new(retention)),
            #[cfg(feature = "fault-injection")]
            fault: std::sync::Arc::new(crate::fault::Fault::new()),
        })
    }

    /// Close the database: every later query on this handle, and on every
    /// clone of it, fails as a database that went away would.
    pub async fn close(&self) {
        self.pool.close().await;
    }

    /// The underlying pool, for queries that live in sibling modules. Every
    /// query on this type goes through here, so a fault plan sees each one.
    pub(crate) fn pool(&self) -> &SqlitePool {
        #[cfg(feature = "fault-injection")]
        {
            self.fault.pool(&self.pool)
        }
        #[cfg(not(feature = "fault-injection"))]
        {
            &self.pool
        }
    }

    /// Every item sharerr knows about, in any state.
    pub async fn all_items(&self) -> Result<Vec<SharedItem>> {
        let rows = sqlx::query(SELECT_COLUMNS).fetch_all(self.pool()).await?;
        rows.iter().map(row_to_item).collect()
    }

    /// Every [`ShareState`] paired with its count, in declaration order — a
    /// missing state reads as zero rather than an absent series, same
    /// contract as `/metrics`'s own `items_by_state`. One `GROUP BY` instead
    /// of decoding every row's JSON columns just to tally which state each
    /// is in.
    pub async fn counts_by_state(&self) -> Result<Vec<(ShareState, i64)>> {
        let raw: Vec<(String, i64)> =
            sqlx::query_as("SELECT state, COUNT(*) FROM shared_items GROUP BY state")
                .fetch_all(self.pool())
                .await?;
        Ok(ShareState::ALL
            .iter()
            .map(|&state| {
                let count = raw
                    .iter()
                    .find(|(s, _)| s == state.as_str())
                    .map_or(0, |(_, c)| *c);
                (state, count)
            })
            .collect())
    }

    /// Whether this instance is currently seeding the torrent with this hash.
    ///
    /// The builtin tracker's admission check: it answers only for torrents sharerr
    /// made, so it never becomes an open tracker that strangers can register
    /// swarms on. Either of a hybrid torrent's two identities admits it (see
    /// [`Self::set_info_hash_v2`]). Runs on every announce from every peer, so
    /// the unary `+` on `state` keeps the planner off `idx_shared_items_state`
    /// (which matches most of the table) and on the two info-hash indexes.
    ///
    /// `Unshared` and `Failed` items are excluded deliberately — withdrawing a
    /// share has to stop the tracker introducing peers for it, or the swarm
    /// outlives the decision to leave it.
    pub async fn is_shared(&self, info_hash: &str) -> Result<bool> {
        let row = sqlx::query(
            "SELECT 1 AS present FROM shared_items \
             WHERE (info_hash = ?1 OR info_hash_v2 = ?1) AND +state IN (?2, ?3) LIMIT 1",
        )
        .bind(info_hash)
        .bind(ShareState::Seeding.as_str())
        .bind(ShareState::Pending.as_str())
        .fetch_optional(self.pool())
        .await?;
        Ok(row.is_some())
    }

    /// Every item currently being shared that `scope` may see, newest first.
    ///
    /// What the Torznab feed publishes. Filtered in SQL rather than by the caller
    /// for two reasons: an item without a torrent yet can never reach the feed —
    /// a release the friend's Sonarr can find but not download is worse than one
    /// it cannot see — and rows outside the caller's scope are skipped before
    /// their two JSON columns are decoded, which is most of a feed request's work
    /// for a narrowly-scoped friend.
    pub async fn seeding_items(&self, scope: crate::PeerScope) -> Result<Vec<SharedItem>> {
        let filter = scope_filter(scope);
        let rows = filter
            .query(&filter.items_sql)
            .fetch_all(self.pool())
            .await?;
        rows.iter().map(row_to_item).collect()
    }

    /// How many items are seeding right now, and their total size in bytes —
    /// the rows [`Self::seeding_items`] returns for [`crate::PeerScope::All`],
    /// aggregated in SQL rather than decoded, for the status page and metrics.
    /// A friend's own count comes from [`Self::seeding_summaries`].
    pub async fn seeding_summary(&self) -> Result<SeedingSummary> {
        let filter = scope_filter(crate::PeerScope::All);
        let row = filter
            .query(&filter.summary_sql)
            .fetch_one(self.pool())
            .await?;
        Ok(SeedingSummary {
            count: row.try_get(0)?,
            size: row.try_get(1)?,
        })
    }

    /// One item by its stable identity. The pair is the key — `file_id` alone is not
    /// unique across the two *arr apps.
    pub async fn get(&self, source: MediaSource, file_id: i64) -> Result<Option<SharedItem>> {
        let row = sqlx::query(AssertSqlSafe(format!(
            "{SELECT_COLUMNS} WHERE source = ?1 AND file_id = ?2"
        )))
        .bind(source.as_str())
        .bind(file_id)
        .fetch_optional(self.pool())
        .await?;
        row.as_ref().map(row_to_item).transpose()
    }

    /// Insert or update by the natural key `(source, file_id)`.
    ///
    /// `created_at` is preserved across updates; re-running discovery must not
    /// make an item look newly shared.
    pub async fn upsert(&self, item: &SharedItem) -> Result<i64> {
        let now = now_epoch();
        let spec_json = encode_json(&item.spec)?;
        let ids_json = encode_json(&item.ids)?;
        // `None` stays SQL NULL rather than the string "null": the COALESCE below
        // distinguishes the two, and a JSON "null" would satisfy it forever.
        let media_json = item.media.as_ref().map(encode_json).transpose()?;

        let row = sqlx::query(
            r#"
            INSERT INTO shared_items (
                source, source_id, file_id, spec_json, release_title, arr_path,
                size, ids_json, info_hash, announce_token_fp, created_by_sharerr,
                state, last_error, created_at, updated_at, media_json,
                achieved_ratio, ratio_limit_reported, private
            )
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?14, ?15, ?16, ?17, ?18)
            ON CONFLICT (source, file_id) DO UPDATE SET
                source_id     = excluded.source_id,
                spec_json     = excluded.spec_json,
                release_title = excluded.release_title,
                arr_path      = excluded.arr_path,
                size          = excluded.size,
                ids_json      = excluded.ids_json,
                -- Never clear a known infohash: discovery rebuilds items with
                -- `info_hash: None`, and a plain assignment would drop the hash
                -- of a torrent qBittorrent is still seeding, leaving nothing to
                -- remove if the item is later untagged. `set_seeding` is what
                -- records it, and `set_state(Unshared)` retires it.
                info_hash     = COALESCE(excluded.info_hash, shared_items.info_hash),
                -- Same reasoning as info_hash: a rediscovery must not blank out a
                -- fingerprint that only `set_seeding`/`confirm_seeding` know.
                announce_token_fp = COALESCE(excluded.announce_token_fp, shared_items.announce_token_fp),
                -- Deliberately absent from this clause. A rediscovery describes
                -- a file, not a torrent, so it always arrives with `false` and
                -- assigning that would strip the claim `set_seeding` recorded —
                -- and with it the client's licence to remove the torrent on
                -- withdrawal. Only `set_seeding` writes this column.
                -- `private` is the same story one column down: a rediscovery
                -- knows nothing about the torrent, only `set_seeding` (when it
                -- actually knows) writes this column, so it too is absent here.
                -- COALESCE for the same reason as info_hash, one step removed: a
                -- rediscovery whose *arr has not analysed the file yet, or whose
                -- probe failed this pass, arrives with NULL. Assigning it would
                -- throw away metadata an earlier pass established, and the feed
                -- would silently lose attributes it had been publishing. A source
                -- that later reports better metadata still overwrites.
                media_json    = COALESCE(excluded.media_json, shared_items.media_json),
                -- A rediscovery describes a file, not a torrent, so it never
                -- carries these — only `set_ratio`/`confirm_seeding` do, on
                -- the sync pass's fast (Unchanged) path. Same reasoning as
                -- media_json.
                achieved_ratio = COALESCE(excluded.achieved_ratio, shared_items.achieved_ratio),
                ratio_limit_reported =
                    COALESCE(excluded.ratio_limit_reported, shared_items.ratio_limit_reported),
                state         = excluded.state,
                last_error    = excluded.last_error,
                updated_at    = excluded.updated_at
            RETURNING id
            "#,
        )
        .bind(item.source.as_str())
        .bind(item.source_id)
        .bind(item.file_id)
        .bind(&spec_json)
        .bind(&item.release_title)
        .bind(item.arr_path.to_string_lossy().as_ref())
        .bind(sharerr_core::saturating_i64(item.size))
        .bind(&ids_json)
        .bind(item.info_hash.as_deref())
        .bind(item.announce_token_fp.as_deref())
        .bind(i64::from(item.created_by_sharerr))
        .bind(item.state.as_str())
        .bind(item.last_error.as_deref())
        .bind(now)
        .bind(media_json.as_deref())
        .bind(item.achieved_ratio)
        .bind(item.ratio_limit_reported)
        .bind(i64::from(item.private))
        .fetch_one(self.pool())
        .await?;

        Ok(row.try_get::<i64, _>("id")?)
    }

    /// Execute `query`, reporting whether it changed any row.
    pub(crate) async fn changed(&self, query: SqliteQuery<'_>) -> Result<bool> {
        Ok(query.execute(self.pool()).await?.rows_affected() > 0)
    }

    /// Execute an [`item_update!`] query, binding its trailing `updated_at`,
    /// `source` and `file_id`; reports whether the item existed.
    async fn update_item(
        &self,
        query: SqliteQuery<'_>,
        source: MediaSource,
        file_id: i64,
    ) -> Result<bool> {
        self.changed(query.bind(now_epoch()).bind(source.as_str()).bind(file_id))
            .await
    }

    /// Record a state transition, clearing or setting the error message with it.
    pub async fn set_state(
        &self,
        source: MediaSource,
        file_id: i64,
        state: ShareState,
        last_error: Option<&str>,
    ) -> Result<()> {
        self.update_item(
            item_update!("state = ?, last_error = ?")
                .bind(state.as_str())
                .bind(last_error),
            source,
            file_id,
        )
        .await
        .map(drop)
    }

    /// Mark an item seeding under `info_hash`, in one write.
    ///
    /// The hash and the state always change together when a share lands — a
    /// seeding item must have one, since it is what the tracker admits announces
    /// against and what the feed publishes — and two UPDATEs here were two write
    /// transactions per newly-shared item, hundreds back-to-back on a first
    /// sync. A cleared `last_error` rides along: the share just succeeded.
    ///
    /// `announce_token_fp` is the fingerprint of the token embedded in the
    /// torrent just built, so the items page can show whether it is still the
    /// currently configured one — see [`Self::confirm_seeding`] for the
    /// case where the torrent already existed and only this needed confirming.
    ///
    /// `created_by_sharerr` says whether this call is recording a torrent
    /// sharerr added or one it adopted, and is the only thing that writes that
    /// column — see [`SharedItem::created_by_sharerr`], and the withdrawal path
    /// that reads it.
    ///
    /// `private` is `Some` only when the caller actually knows — sharerr just
    /// built or reused its own cached `.torrent`, decoded to be sure — and
    /// `None` for an adopted torrent nobody here characterised. `COALESCE`
    /// leaves the column exactly as it was in the `None` case, the same
    /// treatment `upsert` already gives `info_hash` and `announce_token_fp`.
    pub async fn set_seeding(
        &self,
        source: MediaSource,
        file_id: i64,
        info_hash: &str,
        announce_token_fp: Option<&str>,
        created_by_sharerr: bool,
        private: Option<bool>,
    ) -> Result<()> {
        self.update_item(
            item_update!(
                "info_hash = ?, info_hash_v2 = NULL, announce_token_fp = ?, \
                 created_by_sharerr = ?, private = COALESCE(?, private), state = ?, \
                 last_error = NULL"
            )
            .bind(info_hash)
            .bind(announce_token_fp)
            .bind(i64::from(created_by_sharerr))
            .bind(private.map(i64::from))
            .bind(ShareState::Seeding.as_str()),
            source,
            file_id,
        )
        .await
        .map(drop)
    }

    /// [`Self::set_ratio`], plus recording which token an already-seeding
    /// item's torrent was just confirmed (or fixed) to be announcing with —
    /// both in one `UPDATE` instead of two, for the sync pass's fast path,
    /// which reaches this on every already-seeding item on every pass.
    /// Two writes to the same row there was twice the WAL traffic a steady
    /// state library — nothing changing, every item confirmed — needed to
    /// pay.
    ///
    /// Only reached when the announce comparison actually confirmed
    /// something; the pass's other outcomes (no cached `.torrent`, a
    /// refresh error) call [`Self::set_ratio`] alone and leave the stored
    /// fingerprint untouched — seeing the confirmation as still pending is
    /// correct in that case, not a value to overwrite.
    pub async fn confirm_seeding(
        &self,
        source: MediaSource,
        file_id: i64,
        announce_token_fp: Option<&str>,
        ratio: Option<f64>,
        ratio_limit: Option<f64>,
    ) -> Result<()> {
        self.update_item(
            item_update!(
                "announce_token_fp = ?, achieved_ratio = ?, \
                 ratio_limit_reported = ?"
            )
            .bind(announce_token_fp)
            .bind(ratio)
            .bind(ratio_limit),
            source,
            file_id,
        )
        .await
        .map(drop)
    }

    /// Record what the torrent client itself reports for an already-seeding
    /// item's achieved ratio and per-torrent limit — the sync pass's fast
    /// path calls this alone when the announce comparison confirmed
    /// nothing to fold it into (see [`Self::confirm_seeding`]), for the
    /// same reason either way: touching only these columns is one write
    /// instead of a full [`Self::upsert`] for every unchanged item on every
    /// pass.
    pub async fn set_ratio(
        &self,
        source: MediaSource,
        file_id: i64,
        ratio: Option<f64>,
        ratio_limit: Option<f64>,
    ) -> Result<()> {
        self.update_item(
            item_update!("achieved_ratio = ?, ratio_limit_reported = ?")
                .bind(ratio)
                .bind(ratio_limit),
            source,
            file_id,
        )
        .await
        .map(drop)
    }

    /// Record the file's identity on disk for the torrent sharerr just built
    /// for it, or clear it for one sharerr did not build. See
    /// `migrations/0014_file_stamp.sql`.
    pub async fn set_file_stamp(
        &self,
        source: MediaSource,
        file_id: i64,
        stamp: Option<FileStamp>,
    ) -> Result<()> {
        self.update_item(
            item_update!("file_inode = ?, file_mtime_ns = ?")
                .bind(stamp.and_then(|s| s.inode).map(inode_to_sql))
                .bind(stamp.map(|s| s.mtime_ns)),
            source,
            file_id,
        )
        .await
        .map(drop)
    }

    /// Every recorded [`FileStamp`], keyed like [`SharedItem::key`], for one
    /// read per sync pass rather than one per item.
    pub async fn file_stamps(&self) -> Result<HashMap<(MediaSource, i64), FileStamp>> {
        let rows = sqlx::query(
            "SELECT source, file_id, file_inode, file_mtime_ns FROM shared_items \
             WHERE file_mtime_ns IS NOT NULL",
        )
        .fetch_all(self.pool())
        .await?;
        let mut stamps = HashMap::with_capacity(rows.len());
        for row in &rows {
            let stamp = FileStamp {
                inode: row
                    .try_get::<Option<i64>, _>("file_inode")?
                    .map(inode_from_sql),
                mtime_ns: row.try_get("file_mtime_ns")?,
            };
            stamps.insert(row_key(row)?, stamp);
        }
        Ok(stamps)
    }

    /// Set or clear when an item's share ends on its own — see
    /// `migrations/0016_share_until.sql`. Returns whether the item existed.
    pub async fn set_share_until(
        &self,
        source: MediaSource,
        file_id: i64,
        until: Option<i64>,
    ) -> Result<bool> {
        self.update_item(item_update!("share_until = ?").bind(until), source, file_id)
            .await
    }

    /// Every set share-until date, keyed like [`SharedItem::key`], for one
    /// read per sync pass.
    pub async fn share_ends(&self) -> Result<HashMap<(MediaSource, i64), i64>> {
        let rows = sqlx::query(
            "SELECT source, file_id, share_until FROM shared_items WHERE share_until IS NOT NULL",
        )
        .fetch_all(self.pool())
        .await?;
        let mut ends = HashMap::with_capacity(rows.len());
        for row in &rows {
            ends.insert(row_key(row)?, row.try_get("share_until")?);
        }
        Ok(ends)
    }

    /// One item's share-until date, if it has one.
    pub async fn share_end(&self, source: MediaSource, file_id: i64) -> Result<Option<i64>> {
        let until: Option<Option<i64>> = sqlx::query_scalar(
            "SELECT share_until FROM shared_items WHERE source = ?1 AND file_id = ?2",
        )
        .bind(source.as_str())
        .bind(file_id)
        .fetch_optional(self.pool())
        .await?;
        Ok(until.flatten())
    }

    /// Record the v2 identity of an item's hybrid torrent, so the tracker admits
    /// announces under it too. A second write after [`Self::set_seeding`] (which
    /// clears it, since a new torrent is a new identity) rather than a parameter
    /// there, because only a hybrid build has one to record.
    pub async fn set_info_hash_v2(
        &self,
        source: MediaSource,
        file_id: i64,
        info_hash_v2: &str,
    ) -> Result<()> {
        self.update_item(
            item_update!("info_hash_v2 = ?").bind(info_hash_v2),
            source,
            file_id,
        )
        .await
        .map(drop)
    }

    /// Give an item an info hash with no other change, for a test setting up a row.
    /// Production records one through [`Self::set_seeding`].
    #[cfg(any(test, feature = "fault-injection"))]
    pub async fn set_info_hash(
        &self,
        source: MediaSource,
        file_id: i64,
        info_hash: &str,
    ) -> Result<()> {
        self.update_item(
            item_update!("info_hash = ?").bind(info_hash),
            source,
            file_id,
        )
        .await
        .map(drop)
    }

    /// Clear an item's torrent identity back to "never shared", so a fresh
    /// sync pass cannot take the `Seeding` fast path in `Syncer::share` and
    /// rebuilds it from the file as it exists on disk right now.
    ///
    /// The store half of a manual "force rebuild" — the caller removes the
    /// current torrent from the client first, if this instance owns it (see
    /// `Syncer::prepare_rebuild`), since this call only touches the row.
    pub async fn reset_for_rebuild(&self, source: MediaSource, file_id: i64) -> Result<()> {
        self.update_item(
            item_update!(
                "info_hash = NULL, info_hash_v2 = NULL, announce_token_fp = NULL, \
                 created_by_sharerr = 0, private = 1, state = ?, last_error = NULL"
            )
            .bind(ShareState::Pending.as_str()),
            source,
            file_id,
        )
        .await?;
        self.set_item_origin(source, file_id, None).await
    }
}

/// A shared file's identity on disk when sharerr built its torrent — see
/// [`Store::set_file_stamp`]. A rewrite in place changes the mtime; a
/// replacement under the same name changes the inode as well.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStamp {
    /// `None` where the platform has no inodes.
    pub inode: Option<u64>,
    /// Modification time, in nanoseconds since the Unix epoch.
    pub mtime_ns: i64,
}

impl FileStamp {
    /// The stamp for a file's metadata, or `None` when the platform reports
    /// no modification time.
    pub fn of(metadata: &std::fs::Metadata) -> Option<Self> {
        let mtime = metadata.modified().ok()?;
        let since = mtime.duration_since(std::time::UNIX_EPOCH).ok()?;
        #[cfg(unix)]
        let inode = Some(std::os::unix::fs::MetadataExt::ino(metadata));
        #[cfg(not(unix))]
        let inode = None;
        Some(Self {
            inode,
            mtime_ns: i64::try_from(since.as_nanos()).ok()?,
        })
    }
}

/// SQLite has no unsigned integer, so an inode is stored bit for bit.
fn inode_to_sql(inode: u64) -> i64 {
    i64::from_ne_bytes(inode.to_ne_bytes())
}

fn inode_from_sql(raw: i64) -> u64 {
    u64::from_ne_bytes(raw.to_ne_bytes())
}

/// A row's `source` and `file_id`, keyed like [`SharedItem::key`].
fn row_key(row: &sqlx::sqlite::SqliteRow) -> Result<(MediaSource, i64)> {
    let source: String = row.try_get("source")?;
    let file_id: i64 = row.try_get("file_id")?;
    let source = MediaSource::parse(&source).ok_or_else(|| StoreError::Malformed {
        id: file_id,
        detail: format!("unknown source {source:?}"),
    })?;
    Ok((source, file_id))
}

/// What is seeding within one scope, aggregated — see [`Store::seeding_summary`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SeedingSummary {
    pub count: i64,
    /// Sum of the items' `size` in bytes.
    pub size: i64,
}

/// `n` comma-separated `?` placeholders for an `IN (...)`.
pub(crate) fn placeholders(n: usize) -> String {
    vec!["?"; n].join(", ")
}

/// The `WHERE` fragment selecting the seeding rows a [`crate::PeerScope`] may
/// see, and the binder that fills its placeholders in the same order.
///
/// One definition for [`Store::seeding_items`] and [`Store::seeding_summary`]:
/// the feed and the seeding count must agree about what a scope admits, and
/// two hand-written copies of this clause would not stay agreeing.
struct ScopeFilter {
    items_sql: String,
    summary_sql: String,
    /// Every placeholder value in either statement, in the order they name them.
    binds: Vec<&'static str>,
}

/// The cached [`ScopeFilter`] for `scope`, built once on first use rather
/// than once per request. `ScopeFilter::new` is a pure function of a
/// five-variant enum — every field it computes is identical on every call
/// for a given scope — and [`Store::seeding_items`] is the Torznab feed's
/// hot path: without the cache, every Prowlarr RSS poll from every friend
/// rebuilds the same handful of SQL fragments and bind lists from scratch.
fn scope_filter(scope: crate::PeerScope) -> &'static ScopeFilter {
    static FILTERS: LazyLock<[ScopeFilter; crate::PeerScope::ALL.len()]> =
        LazyLock::new(|| std::array::from_fn(|i| ScopeFilter::new(crate::PeerScope::ALL[i])));

    // `ALL` is exhaustive over every `PeerScope` variant by construction
    // (it is `str_enum!`'s generated list, built directly from the enum's
    // own variants), so every `scope` a caller can construct is in it —
    // this cannot fail.
    #[allow(
        clippy::expect_used,
        reason = "ALL is exhaustive by construction; see comment above"
    )]
    let index = crate::PeerScope::ALL
        .iter()
        .position(|&s| s == scope)
        .expect("PeerScope::ALL is exhaustive over every variant");
    &FILTERS[index]
}

impl ScopeFilter {
    /// `sql`, one of this filter's own statements, with every placeholder bound.
    fn query<'a>(&'a self, sql: &'a str) -> SqliteQuery<'a> {
        // `AssertSqlSafe`: everything interpolated is this module's own
        // constants — see `ScopeFilter::new`; the peer scope itself travels
        // through `.bind()`.
        self.binds
            .iter()
            .fold(sqlx::query(AssertSqlSafe(sql)), |query, value| {
                query.bind(*value)
            })
    }

    fn new(scope: crate::PeerScope) -> Self {
        // Derived from `PeerScope::allows` over the fixed source list — the SQL
        // fragment interpolates only the placeholder count, never input.
        let allowed: Vec<&'static str> = MediaSource::ALL
            .iter()
            .copied()
            .filter(|source| scope.allows(*source))
            .map(MediaSource::as_str)
            .collect();
        let allowed_slots = placeholders(allowed.len());

        // Items from the kind-scoped directory source carry no single app
        // identity, so a narrow scope admits them by the declared kind in
        // their spec instead — see `PeerScope::directory_kind`. Under `All`
        // the source list already includes it and this clause is absent.
        let kind_placeholders = placeholders(MediaSource::KIND_SCOPED.len());
        let directory_kind = scope.directory_kind();
        let kind_arm = match directory_kind {
            Some(_) => format!(
                " OR (source IN ({kind_placeholders}) AND json_extract(spec_json, '$.kind') = ?)"
            ),
            None => String::new(),
        };
        let clause = format!(
            "state = ? AND info_hash IS NOT NULL AND (source IN ({allowed_slots}){kind_arm})"
        );

        let mut binds = vec![ShareState::Seeding.as_str()];
        binds.extend(allowed);
        if let Some(kind) = directory_kind {
            binds.extend(
                MediaSource::KIND_SCOPED
                    .iter()
                    .map(|source| source.as_str()),
            );
            binds.push(kind);
        }

        Self {
            items_sql: format!("{SELECT_COLUMNS} WHERE {clause} ORDER BY created_at DESC, id DESC"),
            summary_sql: format!(
                "SELECT COUNT(*), COALESCE(SUM(size), 0) FROM shared_items WHERE {clause}"
            ),
            binds,
        }
    }
}

const SELECT_COLUMNS: &str = "SELECT id, source, source_id, file_id, spec_json, release_title, \
     arr_path, size, ids_json, info_hash, announce_token_fp, created_by_sharerr, state, \
     last_error, created_at, media_json, achieved_ratio, ratio_limit_reported, private \
     FROM shared_items";

fn row_to_item(row: &sqlx::sqlite::SqliteRow) -> Result<SharedItem> {
    let id: i64 = row.try_get("id")?;
    let malformed = |detail: String| StoreError::Malformed { id, detail };

    // Decoded as `&str`, borrowing the row's own buffer instead of allocating:
    // all four of these are either parsed into an enum or handed straight to
    // serde, so a `String` would only be built to be dropped. This runs per row
    // of every feed request and every sync pass.
    let raw_source = row.try_get::<&str, _>("source")?;
    let source = MediaSource::parse(raw_source)
        .ok_or_else(|| malformed(format!("unknown source {raw_source:?}")))?;

    let raw_state = row.try_get::<&str, _>("state")?;
    let state = ShareState::parse(raw_state)
        .ok_or_else(|| malformed(format!("unknown state {raw_state:?}")))?;

    let spec: MediaSpec = serde_json::from_str(row.try_get::<&str, _>("spec_json")?)
        .map_err(|e| malformed(format!("spec_json: {e}")))?;
    let ids: ExternalIds = serde_json::from_str(row.try_get::<&str, _>("ids_json")?)
        .map_err(|e| malformed(format!("ids_json: {e}")))?;
    // Nullable, unlike the two above: rows predating the column have none, and so
    // does anything neither the *arr apps nor a probe could describe.
    let media: Option<MediaMeta> = row
        .try_get::<Option<&str>, _>("media_json")?
        .map(serde_json::from_str)
        .transpose()
        .map_err(|e| malformed(format!("media_json: {e}")))?;

    let size: i64 = row.try_get("size")?;

    Ok(SharedItem {
        id: Some(id),
        source,
        source_id: row.try_get("source_id")?,
        file_id: row.try_get("file_id")?,
        spec,
        release_title: row.try_get("release_title")?,
        arr_path: row.try_get::<String, _>("arr_path")?.into(),
        size: u64::try_from(size).unwrap_or(0),
        ids,
        info_hash: row.try_get("info_hash")?,
        announce_token_fp: row.try_get("announce_token_fp")?,
        created_by_sharerr: row.try_get::<i64, _>("created_by_sharerr")? != 0,
        state,
        last_error: row.try_get("last_error")?,
        created_at: row.try_get("created_at").ok(),
        media,
        achieved_ratio: row.try_get("achieved_ratio")?,
        ratio_limit_reported: row.try_get("ratio_limit_reported")?,
        private: row.try_get::<i64, _>("private")? != 0,
    })
}

/// Serialise a column value to JSON, wrapping a failure as [`StoreError::Malformed`].
pub(crate) fn encode_json(value: &impl serde::Serialize) -> Result<String> {
    serde_json::to_string(value).map_err(|e| StoreError::Malformed {
        id: 0,
        detail: e.to_string(),
    })
}

/// Trim and bound a human-entered name, with the caller's own messages.
///
/// Usernames and peer labels share the same rule — non-blank, at most 64
/// characters — but the messages stay per-caller because they render straight
/// back to different forms.
pub(crate) fn validate_name(
    raw: &str,
    blank_msg: &'static str,
    long_msg: &'static str,
) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(StoreError::InvalidInput(blank_msg));
    }
    if trimmed.chars().count() > 64 {
        return Err(StoreError::InvalidInput(long_msg));
    }
    Ok(trimmed.to_owned())
}

#[cfg(test)]
mod tests;
