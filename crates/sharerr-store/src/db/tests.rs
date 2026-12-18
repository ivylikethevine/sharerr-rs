#![allow(clippy::unwrap_used)]

use super::*;
use std::path::PathBuf;

/// Invented titles only — no real show or movie names anywhere in the fixtures.
fn episode(file_id: i64) -> SharedItem {
    SharedItem {
        id: None,
        source: MediaSource::Sonarr,
        source_id: 7,
        file_id,
        spec: MediaSpec::Episode {
            series_title: "Lanternwick Hollow".to_owned(),
            season: 2,
            episode: 4,
        },
        release_title: "Lanternwick.Hollow.S02E04.1080p.WEB-DL.x264-SHARERR".to_owned(),
        arr_path: PathBuf::from("/tv/Lanternwick Hollow/Season 02/s02e04.mkv"),
        size: 2_147_483_648,
        ids: ExternalIds {
            tvdb: Some(918_273),
            tmdb: None,
            tvmaze: Some(4_242),
            imdb: Some("tt7654321".to_owned()),
            ..ExternalIds::default()
        },
        media: None,
        info_hash: None,
        announce_token_fp: None,
        created_by_sharerr: true,
        private: true,
        state: ShareState::Pending,
        last_error: None,
        created_at: None,
        achieved_ratio: None,
        ratio_limit_reported: None,
    }
}

fn sample_media() -> MediaMeta {
    MediaMeta {
        resolution: Some("1920x1080".to_owned()),
        video_codec: Some("x265".to_owned()),
        audio_channels: Some("5.1".to_owned()),
        ..MediaMeta::default()
    }
}

#[tokio::test]
async fn media_metadata_survives_an_insert_and_a_read_back() {
    let store = Store::open_in_memory().await.unwrap();
    let item = SharedItem {
        media: Some(sample_media()),
        ..episode(1)
    };
    store.upsert(&item).await.unwrap();

    let back = store.all_items().await.unwrap();
    assert_eq!(back[0].media, Some(sample_media()));
}

/// A row from before the column existed, and one whose source could say
/// nothing, are both "unknown" — and must load rather than fail the read.
#[tokio::test]
async fn an_item_with_no_metadata_round_trips_as_none() {
    let store = seeded(&[episode(1)]).await;

    let back = store.all_items().await.unwrap();
    assert_eq!(back[0].media, None);
}

/// The COALESCE in `upsert`. A rediscovery arrives with whatever the source
/// says *this pass* — and an *arr that has not re-analysed the file, or a
/// probe that failed, says nothing. Assigning that would silently strip
/// attributes the feed had been publishing.
#[tokio::test]
async fn a_rediscovery_with_no_metadata_does_not_erase_what_is_known() {
    let store = Store::open_in_memory().await.unwrap();
    store
        .upsert(&SharedItem {
            media: Some(sample_media()),
            ..episode(1)
        })
        .await
        .unwrap();

    // The same file, rediscovered by a pass that learned nothing about it.
    store.upsert(&episode(1)).await.unwrap();

    let back = store.all_items().await.unwrap();
    assert_eq!(
        back[0].media,
        Some(sample_media()),
        "a silent pass must not unpublish what an earlier one established"
    );
}

/// The other half of that clause: a source that *does* report metadata still
/// overwrites, or a first bad reading would be permanent.
#[tokio::test]
async fn a_rediscovery_with_better_metadata_replaces_the_old() {
    let store = Store::open_in_memory().await.unwrap();
    store
        .upsert(&SharedItem {
            media: Some(MediaMeta {
                resolution: Some("1280x720".to_owned()),
                ..MediaMeta::default()
            }),
            ..episode(1)
        })
        .await
        .unwrap();

    store
        .upsert(&SharedItem {
            media: Some(sample_media()),
            ..episode(1)
        })
        .await
        .unwrap();

    let back = store.all_items().await.unwrap();
    assert_eq!(back[0].media, Some(sample_media()));
}

/// Every source must survive an insert and a read-back.
///
/// Guards against a schema `CHECK (source IN (...))` silently excluding a
/// newly added source: such a row would fail at INSERT while the Rust side
/// compiles clean, and nothing else would notice.
#[tokio::test]
async fn every_media_source_round_trips_through_the_store() {
    let store = Store::open_in_memory().await.unwrap();

    for (n, source) in MediaSource::ALL.iter().copied().enumerate() {
        let item = SharedItem {
            source,
            ..episode(n as i64 + 1)
        };
        store
            .upsert(&item)
            .await
            .unwrap_or_else(|err| panic!("could not store a {source} item: {err}"));
    }

    let stored = store.all_items().await.unwrap();
    let sources: std::collections::HashSet<MediaSource> =
        stored.iter().map(|item| item.source).collect();
    assert_eq!(sources.len(), MediaSource::ALL.len());
}

/// `PeerScope::admits` restates `ScopeFilter`'s SQL over an in-memory item,
/// and access control rests on the two agreeing.
#[tokio::test]
async fn the_rust_and_sql_forms_of_a_scope_agree() {
    let store = Store::open_in_memory().await.unwrap();

    let mut file_id = 0;
    for source in MediaSource::ALL.iter().copied() {
        for spec in [episode(0).spec, movie(0).spec] {
            file_id += 1;
            let item = SharedItem {
                source,
                spec,
                ..episode(file_id)
            };
            store.upsert(&item).await.unwrap();
            store
                .set_seeding(
                    source,
                    file_id,
                    &format!("{file_id:040x}"),
                    None,
                    true,
                    None,
                )
                .await
                .unwrap();
        }
    }

    let all = store.seeding_items(crate::PeerScope::All).await.unwrap();
    assert_eq!(all.len(), MediaSource::ALL.len() * 2);
    for &scope in crate::PeerScope::ALL {
        let mut in_sql: Vec<_> = store
            .seeding_items(scope)
            .await
            .unwrap()
            .iter()
            .map(SharedItem::key)
            .collect();
        let mut in_rust: Vec<_> = all
            .iter()
            .filter(|item| scope.admits(item))
            .map(SharedItem::key)
            .collect();
        in_sql.sort_by_key(|(_, file_id)| *file_id);
        in_rust.sort_by_key(|(_, file_id)| *file_id);
        assert_eq!(in_sql, in_rust, "{scope:?}");
    }
}

fn movie(file_id: i64) -> SharedItem {
    SharedItem {
        id: None,
        source: MediaSource::Radarr,
        source_id: 31,
        file_id,
        spec: MediaSpec::Movie {
            title: "The Gilded Ferry".to_owned(),
            year: Some(2019),
        },
        release_title: "The.Gilded.Ferry.2019.1080p.WEB-DL.x264-SHARERR".to_owned(),
        arr_path: PathBuf::from("/movies/The Gilded Ferry (2019)/gilded.ferry.mkv"),
        size: 8_589_934_592,
        ids: ExternalIds {
            tmdb: Some(555_444),
            ..ExternalIds::default()
        },
        media: None,
        info_hash: None,
        announce_token_fp: None,
        created_by_sharerr: true,
        private: true,
        state: ShareState::Pending,
        last_error: None,
        created_at: None,
        achieved_ratio: None,
        ratio_limit_reported: None,
    }
}

/// A fresh in-memory store holding `items`.
async fn seeded(items: &[SharedItem]) -> Store {
    let store = Store::open_in_memory().await.unwrap();
    for item in items {
        store.upsert(item).await.unwrap();
    }
    store
}

/// `SharedItem` carries no timestamps, so read them back directly.
async fn timestamps(store: &Store, file_id: i64) -> (i64, i64) {
    let row = sqlx::query("SELECT created_at, updated_at FROM shared_items WHERE file_id = ?1")
        .bind(file_id)
        .fetch_one(store.pool())
        .await
        .unwrap();
    (
        row.try_get("created_at").unwrap(),
        row.try_get("updated_at").unwrap(),
    )
}

#[tokio::test]
async fn migrations_apply_to_a_fresh_database() {
    let store = Store::open_in_memory().await.unwrap();
    assert!(store.all_items().await.unwrap().is_empty());
    assert!(store.recent_runs(10).await.unwrap().is_empty());
}

#[tokio::test]
async fn upsert_round_trips_every_field() {
    let store = Store::open_in_memory().await.unwrap();
    let item = episode(1001);
    let id = store.upsert(&item).await.unwrap();

    let got = store.get(MediaSource::Sonarr, 1001).await.unwrap().unwrap();
    assert_eq!(got.id, Some(id));

    // `created_at` is assigned by the store, so a freshly discovered item does
    // not carry one and this is the only place it can be checked. It is not
    // cosmetic: it becomes the feed's `pubDate`, and Sonarr rejects an entire
    // feed whose items lack one.
    assert!(
        got.created_at.is_some(),
        "the store must stamp created_at; the Torznab feed depends on it"
    );

    // Compare the rest on equal footing: `item` has neither a database id nor a
    // timestamp yet.
    assert_eq!(
        SharedItem {
            id: Some(id),
            created_at: got.created_at,
            ..item
        },
        got
    );
}

#[tokio::test]
async fn get_is_scoped_by_source_as_well_as_file_id() {
    // Same file_id in both apps — only the pair is unique.
    let store = seeded(&[episode(500), movie(500)]).await;

    let from_sonarr = store.get(MediaSource::Sonarr, 500).await.unwrap().unwrap();
    let from_radarr = store.get(MediaSource::Radarr, 500).await.unwrap().unwrap();
    assert_eq!(from_sonarr.source, MediaSource::Sonarr);
    assert_eq!(from_radarr.source, MediaSource::Radarr);
    assert_eq!(store.all_items().await.unwrap().len(), 2);
}

#[tokio::test]
async fn get_returns_none_for_an_unknown_key() {
    let store = Store::open_in_memory().await.unwrap();
    assert!(store.get(MediaSource::Sonarr, 999).await.unwrap().is_none());
}

/// The property the whole "running sync twice changes nothing" design rests on.
#[tokio::test]
async fn upsert_is_idempotent_on_the_natural_key() {
    let store = Store::open_in_memory().await.unwrap();
    let first = store.upsert(&episode(1001)).await.unwrap();
    let second = store.upsert(&episode(1001)).await.unwrap();

    assert_eq!(
        first, second,
        "re-discovery must reuse the row, not insert a second"
    );
    assert_eq!(store.all_items().await.unwrap().len(), 1);
}

#[tokio::test]
async fn upsert_preserves_created_at_and_advances_updated_at() {
    let store = seeded(&[episode(1001)]).await;

    // Backdate the row rather than sleeping: `now_epoch` has one-second
    // resolution, so a same-second re-upsert would prove nothing either way.
    sqlx::query("UPDATE shared_items SET created_at = 1000, updated_at = 1000")
        .execute(store.pool())
        .await
        .unwrap();

    let mut changed = episode(1001);
    changed.release_title = "Lanternwick.Hollow.S02E04.2160p.WEB-DL.x265-SHARERR".to_owned();
    store.upsert(&changed).await.unwrap();

    let (created, updated) = timestamps(&store, 1001).await;
    assert_eq!(
        created, 1000,
        "an item must not look newly shared after a re-sync"
    );
    assert!(
        updated > created,
        "updated_at should advance, got {updated}"
    );

    let got = store.get(MediaSource::Sonarr, 1001).await.unwrap().unwrap();
    assert_eq!(got.release_title, changed.release_title);
}

/// Re-running discovery must not forget which torrent an item is seeding.
///
/// Discovery has no way to know the infohash, so the item it rebuilds carries
/// `None`. If that overwrote the stored hash, a later withdrawal would have
/// nothing to remove and the torrent would seed on after the row said
/// otherwise.
#[tokio::test]
async fn upsert_never_clears_a_known_info_hash() {
    let store = seeded(&[episode(1001)]).await;
    store
        .set_info_hash(MediaSource::Sonarr, 1001, "abc123")
        .await
        .unwrap();

    // Exactly what the reconciliation loop re-upserts: no hash on it.
    let rediscovered = episode(1001);
    assert!(rediscovered.info_hash.is_none());
    store.upsert(&rediscovered).await.unwrap();

    let got = store.get(MediaSource::Sonarr, 1001).await.unwrap().unwrap();
    assert_eq!(got.info_hash.as_deref(), Some("abc123"));
}

#[tokio::test]
async fn upsert_still_applies_a_new_info_hash() {
    let store = seeded(&[episode(1001)]).await;
    store
        .set_info_hash(MediaSource::Sonarr, 1001, "old")
        .await
        .unwrap();

    let mut replacement = episode(1001);
    replacement.info_hash = Some("new".to_owned());
    store.upsert(&replacement).await.unwrap();

    let got = store.get(MediaSource::Sonarr, 1001).await.unwrap().unwrap();
    assert_eq!(
        got.info_hash.as_deref(),
        Some("new"),
        "an explicit hash must still win"
    );
}

#[tokio::test]
async fn set_seeding_records_the_token_fingerprint_alongside_the_hash() {
    let store = seeded(&[episode(1001)]).await;

    store
        .set_seeding(
            MediaSource::Sonarr,
            1001,
            "abc123",
            Some("fp1"),
            true,
            Some(true),
        )
        .await
        .unwrap();

    let got = store.get(MediaSource::Sonarr, 1001).await.unwrap().unwrap();
    assert_eq!(got.state, ShareState::Seeding);
    assert_eq!(got.info_hash.as_deref(), Some("abc123"));
    assert_eq!(got.announce_token_fp.as_deref(), Some("fp1"));
}

#[tokio::test]
async fn reset_for_rebuild_clears_the_torrent_identity() {
    let store = seeded(&[episode(1001)]).await;
    store
        .set_seeding(
            MediaSource::Sonarr,
            1001,
            "abc123",
            Some("fp1"),
            true,
            Some(true),
        )
        .await
        .unwrap();

    store
        .reset_for_rebuild(MediaSource::Sonarr, 1001)
        .await
        .unwrap();

    let got = store.get(MediaSource::Sonarr, 1001).await.unwrap().unwrap();
    assert_eq!(got.state, ShareState::Pending);
    assert_eq!(got.info_hash, None);
    assert_eq!(got.announce_token_fp, None);
    assert!(!got.created_by_sharerr);
    assert_eq!(got.last_error, None);
}

#[tokio::test]
async fn reset_for_rebuild_on_an_unknown_item_is_a_harmless_no_op() {
    let store = Store::open_in_memory().await.unwrap();
    store
        .reset_for_rebuild(MediaSource::Sonarr, 999)
        .await
        .unwrap();
}

/// The fast path's confirmed-refresh write: fingerprint and ratio move
/// together, in one `UPDATE`, and nothing else does — proving
/// An inode past `i64::MAX` survives the trip through SQLite's signed
/// integer, and clearing a stamp drops the row from the map.
#[tokio::test]
async fn file_stamps_round_trip_and_clear() {
    let store = seeded(&[episode(1001), episode(1002)]).await;
    assert!(store.file_stamps().await.unwrap().is_empty());

    let stamp = FileStamp {
        inode: Some(u64::MAX - 7),
        mtime_ns: 1_700_000_000_123_456_789,
    };
    store
        .set_file_stamp(MediaSource::Sonarr, 1001, Some(stamp))
        .await
        .unwrap();
    let stamps = store.file_stamps().await.unwrap();
    assert_eq!(stamps.len(), 1);
    assert_eq!(stamps[&(MediaSource::Sonarr, 1001)], stamp);

    store
        .set_file_stamp(MediaSource::Sonarr, 1001, None)
        .await
        .unwrap();
    assert!(store.file_stamps().await.unwrap().is_empty());
}

#[tokio::test]
async fn a_share_until_date_is_set_listed_and_cleared() {
    let store = seeded(&[episode(1001)]).await;
    assert!(store.share_ends().await.unwrap().is_empty());

    assert!(
        store
            .set_share_until(MediaSource::Sonarr, 1001, Some(1_800_000_000))
            .await
            .unwrap()
    );
    assert_eq!(
        store.share_ends().await.unwrap()[&(MediaSource::Sonarr, 1001)],
        1_800_000_000
    );
    assert_eq!(
        store.share_end(MediaSource::Sonarr, 1001).await.unwrap(),
        Some(1_800_000_000)
    );
    assert_eq!(
        store.share_end(MediaSource::Sonarr, 9999).await.unwrap(),
        None
    );
    assert!(
        store
            .set_share_until(MediaSource::Sonarr, 1001, None)
            .await
            .unwrap()
    );
    assert!(store.share_ends().await.unwrap().is_empty());
    assert!(
        !store
            .set_share_until(MediaSource::Sonarr, 9999, None)
            .await
            .unwrap()
    );
}

#[test]
fn a_file_stamp_reads_the_files_inode_and_mtime() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("f");
    std::fs::write(&path, b"x").unwrap();
    let stamp = FileStamp::of(&std::fs::metadata(&path).unwrap()).unwrap();
    assert!(stamp.mtime_ns > 0);
    #[cfg(unix)]
    assert!(stamp.inode.is_some());
}

/// `confirm_seeding` cannot be confused with `set_seeding` at the SQL
/// layer.
#[tokio::test]
async fn confirm_seeding_touches_the_fingerprint_and_ratio_together() {
    let store = seeded(&[episode(1001)]).await;
    store
        .set_seeding(
            MediaSource::Sonarr,
            1001,
            "abc123",
            Some("fp1"),
            true,
            Some(true),
        )
        .await
        .unwrap();

    store
        .confirm_seeding(
            MediaSource::Sonarr,
            1001,
            Some("fp2"),
            Some(1.85),
            Some(2.0),
        )
        .await
        .unwrap();

    let got = store.get(MediaSource::Sonarr, 1001).await.unwrap().unwrap();
    assert_eq!(got.info_hash.as_deref(), Some("abc123"), "must not change");
    assert_eq!(got.state, ShareState::Seeding, "must not change");
    assert_eq!(got.announce_token_fp.as_deref(), Some("fp2"));
    assert_eq!(got.achieved_ratio, Some(1.85));
    assert_eq!(got.ratio_limit_reported, Some(2.0));
}

/// A rediscovery (`upsert` with `announce_token_fp: None`) must not blank
/// out a fingerprint only `set_seeding`/`confirm_seeding` know —
/// same COALESCE reasoning as `info_hash`.
#[tokio::test]
async fn upsert_never_blanks_an_existing_fingerprint() {
    let store = seeded(&[episode(1001)]).await;
    store
        .set_seeding(
            MediaSource::Sonarr,
            1001,
            "abc123",
            Some("fp1"),
            true,
            Some(true),
        )
        .await
        .unwrap();

    // A plain rediscovery, as `Discovered::into_shared_item` produces one.
    store.upsert(&episode(1001)).await.unwrap();

    let got = store.get(MediaSource::Sonarr, 1001).await.unwrap().unwrap();
    assert_eq!(got.announce_token_fp.as_deref(), Some("fp1"));
}

/// The write the fast path makes alone when nothing else confirmed —
/// proving `set_ratio` cannot be confused with `set_seeding` or `upsert`
/// at the SQL layer either.
#[tokio::test]
async fn set_ratio_touches_only_the_ratio_columns() {
    let store = seeded(&[episode(1001)]).await;
    store
        .set_seeding(
            MediaSource::Sonarr,
            1001,
            "abc123",
            Some("fp1"),
            true,
            Some(true),
        )
        .await
        .unwrap();

    store
        .set_ratio(MediaSource::Sonarr, 1001, Some(1.85), Some(2.0))
        .await
        .unwrap();

    let got = store.get(MediaSource::Sonarr, 1001).await.unwrap().unwrap();
    assert_eq!(got.info_hash.as_deref(), Some("abc123"), "must not change");
    assert_eq!(got.state, ShareState::Seeding, "must not change");
    assert_eq!(got.achieved_ratio, Some(1.85));
    assert_eq!(got.ratio_limit_reported, Some(2.0));
}

/// A rediscovery must not blank a ratio only `set_ratio` knows — same
/// COALESCE reasoning as `upsert_never_blanks_an_existing_fingerprint`.
#[tokio::test]
async fn upsert_never_blanks_an_existing_ratio() {
    let store = seeded(&[episode(1001)]).await;
    store
        .set_ratio(MediaSource::Sonarr, 1001, Some(1.85), Some(2.0))
        .await
        .unwrap();

    // A plain rediscovery, as `Discovered::into_shared_item` produces one.
    store.upsert(&episode(1001)).await.unwrap();

    let got = store.get(MediaSource::Sonarr, 1001).await.unwrap().unwrap();
    assert_eq!(got.achieved_ratio, Some(1.85));
    assert_eq!(got.ratio_limit_reported, Some(2.0));
}

#[tokio::test]
async fn set_state_and_info_hash_touch_only_their_own_row() {
    let store = seeded(&[episode(1001), episode(1002)]).await;

    store
        .set_state(
            MediaSource::Sonarr,
            1001,
            ShareState::Failed,
            Some("qbit refused"),
        )
        .await
        .unwrap();
    store
        .set_info_hash(MediaSource::Sonarr, 1001, "abc123")
        .await
        .unwrap();

    let target = store.get(MediaSource::Sonarr, 1001).await.unwrap().unwrap();
    assert_eq!(target.state, ShareState::Failed);
    assert_eq!(target.last_error.as_deref(), Some("qbit refused"));
    assert_eq!(target.info_hash.as_deref(), Some("abc123"));

    let untouched = store.get(MediaSource::Sonarr, 1002).await.unwrap().unwrap();
    assert_eq!(untouched.state, ShareState::Pending);
    assert!(untouched.last_error.is_none());
    assert!(untouched.info_hash.is_none());
}

#[tokio::test]
async fn set_state_clears_a_previous_error() {
    let store = seeded(&[episode(1001)]).await;

    store
        .set_state(
            MediaSource::Sonarr,
            1001,
            ShareState::Failed,
            Some("transient"),
        )
        .await
        .unwrap();
    store
        .set_state(MediaSource::Sonarr, 1001, ShareState::Seeding, None)
        .await
        .unwrap();

    let got = store.get(MediaSource::Sonarr, 1001).await.unwrap().unwrap();
    assert_eq!(got.state, ShareState::Seeding);
    assert!(
        got.last_error.is_none(),
        "a successful retry must not keep the stale error"
    );
}

/// The closed set of states lives in `ShareState`, not a SQL CHECK
/// constraint, which would silently reject any state a future version adds.
/// Writes only ever bind `as_str`, and a row something else scribbled a bad
/// state into must surface as `Malformed` on read, never decode to a wrong
/// state.
#[tokio::test]
async fn a_state_outside_the_enum_is_malformed_on_read() {
    let store = seeded(&[episode(1001)]).await;

    sqlx::query("UPDATE shared_items SET state = 'bogus' WHERE file_id = 1001")
        .execute(store.pool())
        .await
        .unwrap();

    let err = store.get(MediaSource::Sonarr, 1001).await.unwrap_err();
    assert!(matches!(err, StoreError::Malformed { .. }), "got {err:?}");

    for state in ShareState::ALL.iter().copied() {
        store
            .set_state(MediaSource::Sonarr, 1001, state, None)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn a_malformed_row_is_an_error_not_a_panic() {
    let store = seeded(&[episode(1001)]).await;

    sqlx::query("UPDATE shared_items SET spec_json = '{not json' WHERE file_id = 1001")
        .execute(store.pool())
        .await
        .unwrap();

    let err = store.all_items().await.unwrap_err();
    assert!(
        matches!(&err, StoreError::Malformed { detail, .. } if detail.starts_with("spec_json")),
        "expected a Malformed error naming the column, got {err:?}"
    );
}

#[tokio::test]
async fn is_shared_admits_only_live_torrents() {
    // The tracker's admission check. A withdrawn share must stop being served,
    // or the swarm outlives the decision to leave it.
    let store = Store::open_in_memory().await.unwrap();
    let mut item = episode(1);
    item.info_hash = Some("aa".repeat(20));
    item.state = ShareState::Seeding;
    store.upsert(&item).await.unwrap();

    assert!(store.is_shared(&"aa".repeat(20)).await.unwrap());
    assert!(
        !store.is_shared(&"bb".repeat(20)).await.unwrap(),
        "unknown hash"
    );

    let v2 = "cc".repeat(32);
    store
        .set_info_hash_v2(MediaSource::Sonarr, 1, &v2)
        .await
        .unwrap();
    assert!(
        store.is_shared(&v2).await.unwrap(),
        "a hybrid's v2 identity"
    );

    store
        .set_state(MediaSource::Sonarr, 1, ShareState::Unshared, None)
        .await
        .unwrap();
    assert!(
        !store.is_shared(&"aa".repeat(20)).await.unwrap(),
        "an unshared item must stop being tracked"
    );
}

#[tokio::test]
async fn seeding_items_excludes_anything_without_a_torrent() {
    let store = Store::open_in_memory().await.unwrap();

    // Pending, no info_hash: discovered but not built yet.
    store.upsert(&episode(1)).await.unwrap();

    let mut ready = episode(2);
    ready.info_hash = Some("cc".repeat(20));
    ready.state = ShareState::Seeding;
    store.upsert(&ready).await.unwrap();

    let feed = store.seeding_items(crate::PeerScope::All).await.unwrap();
    assert_eq!(feed.len(), 1, "only the seeding item belongs in the feed");
    assert_eq!(feed[0].file_id, 2);
}

/// The aggregate must count and size exactly the rows the feed returns:
/// same filter, so a pending item contributes to neither.
#[tokio::test]
async fn seeding_summary_aggregates_the_same_rows_the_feed_returns() {
    let store = Store::open_in_memory().await.unwrap();

    let seeding = |mut item: SharedItem, hash: &str, size: u64| {
        item.info_hash = Some(hash.repeat(20));
        item.state = ShareState::Seeding;
        item.size = size;
        item
    };
    store.upsert(&episode(1)).await.unwrap(); // pending: excluded
    store
        .upsert(&seeding(episode(2), "aa", 1_000))
        .await
        .unwrap();
    store
        .upsert(&seeding(episode(3), "bb", 2_000))
        .await
        .unwrap();
    store.upsert(&seeding(movie(4), "cc", 4_000)).await.unwrap();

    let all = store.seeding_summary().await.unwrap();
    assert_eq!(
        all,
        SeedingSummary {
            count: 3,
            size: 7_000
        }
    );
    let feed = store.seeding_items(crate::PeerScope::All).await.unwrap();
    assert_eq!(all.count as usize, feed.len());
    assert_eq!(
        all.size.unsigned_abs(),
        feed.iter().map(|i| i.size).sum::<u64>()
    );

    let empty = Store::open_in_memory().await.unwrap();
    assert_eq!(
        empty.seeding_summary().await.unwrap(),
        SeedingSummary::default(),
        "an empty table must sum to zero, not NULL"
    );
}

/// Every declared state is present even at zero, and the total across
/// them matches the row count — the same contract `items_by_state`
/// promises `/metrics` callers.
#[tokio::test]
async fn counts_by_state_zero_fills_every_declared_state() {
    let store = Store::open_in_memory().await.unwrap();

    let mut failed = episode(1);
    failed.state = ShareState::Failed;
    store.upsert(&episode(2)).await.unwrap(); // pending
    store.upsert(&failed).await.unwrap();

    let counts = store.counts_by_state().await.unwrap();
    assert_eq!(
        counts,
        vec![
            (ShareState::Pending, 1),
            (ShareState::Seeding, 0),
            (ShareState::Unshared, 0),
            (ShareState::Failed, 1),
        ]
    );

    let empty = Store::open_in_memory().await.unwrap();
    assert_eq!(
        empty.counts_by_state().await.unwrap(),
        vec![
            (ShareState::Pending, 0),
            (ShareState::Seeding, 0),
            (ShareState::Unshared, 0),
            (ShareState::Failed, 0),
        ]
    );
}

/// Directory items have no app identity, so narrow scopes admit them by
/// the declared kind in their spec — a tv-scoped friend sees a directory
/// *episode* but not a directory *movie*, and Whisparr stays excluded.
#[tokio::test]
async fn narrow_scopes_admit_directory_items_by_spec_kind() {
    let store = Store::open_in_memory().await.unwrap();

    let seeding = |mut item: SharedItem, hash: &str| {
        item.info_hash = Some(hash.repeat(20));
        item.state = ShareState::Seeding;
        item
    };

    store.upsert(&seeding(episode(1), "aa")).await.unwrap();
    let directory_episode = SharedItem {
        source: MediaSource::Directory,
        ..seeding(episode(2), "bb")
    };
    store.upsert(&directory_episode).await.unwrap();
    let directory_movie = SharedItem {
        source: MediaSource::Directory,
        ..seeding(movie(3), "cc")
    };
    store.upsert(&directory_movie).await.unwrap();
    let whisparr_episode = SharedItem {
        source: MediaSource::Whisparr,
        ..seeding(episode(4), "dd")
    };
    store.upsert(&whisparr_episode).await.unwrap();

    let ids = |items: Vec<SharedItem>| {
        let mut ids: Vec<i64> = items.iter().map(|i| i.file_id).collect();
        ids.sort_unstable();
        ids
    };

    let tv = store.seeding_items(crate::PeerScope::Tv).await.unwrap();
    assert_eq!(ids(tv), vec![1, 2]);

    let movies = store.seeding_items(crate::PeerScope::Movies).await.unwrap();
    assert_eq!(ids(movies), vec![3]);

    let music = store.seeding_items(crate::PeerScope::Music).await.unwrap();
    assert_eq!(ids(music), Vec::<i64>::new());

    let all = store.seeding_items(crate::PeerScope::All).await.unwrap();
    assert_eq!(ids(all), vec![1, 2, 3, 4]);
}

/// A friend's feed is their scope, then their caps, then who an item is for —
/// with the count beside their name agreeing with it.
#[tokio::test]
async fn a_friends_limits_narrow_what_their_scope_admits() {
    use crate::{PeerLimits, PeerScope};
    use secrecy::SecretString;
    use sharerr_core::MediaMeta;
    use std::collections::HashMap;

    let store = Store::open_in_memory().await.unwrap();
    let with = |mut item: SharedItem, hash: &str, size: u64, resolution: Option<&str>| {
        item.info_hash = Some(hash.repeat(20));
        item.state = ShareState::Seeding;
        item.size = size;
        item.media = resolution.map(|r| MediaMeta {
            resolution: Some(r.to_owned()),
            ..MediaMeta::default()
        });
        item
    };
    store
        .upsert(&with(episode(1), "aa", 100, Some("1280x720")))
        .await
        .unwrap();
    store
        .upsert(&with(episode(2), "bb", 900, Some("3840x2160")))
        .await
        .unwrap();
    // No known resolution: a cap on video must not hide it.
    store
        .upsert(&with(episode(3), "cc", 100, None))
        .await
        .unwrap();
    // For Sam alone.
    store
        .upsert(&with(episode(4), "dd", 100, Some("1280x720")))
        .await
        .unwrap();
    store
        .replace_audience(
            MediaSource::Sonarr,
            &HashMap::from([(4, vec!["sam".to_owned()])]),
        )
        .await
        .unwrap();
    assert_eq!(
        store.audience(MediaSource::Sonarr, 4).await.unwrap(),
        Some(vec!["sam".to_owned()])
    );
    assert_eq!(store.audience(MediaSource::Sonarr, 1).await.unwrap(), None);

    let ids_for = async |limits: PeerLimits| {
        let mut ids: Vec<i64> = store
            .seeding_items_for(PeerScope::All, &limits)
            .await
            .unwrap()
            .iter()
            .map(|i| i.file_id)
            .collect();
        ids.sort_unstable();
        ids
    };
    let sam = || Some("sam".to_owned());

    assert_eq!(ids_for(PeerLimits::default()).await, vec![1, 2, 3]);
    assert_eq!(
        ids_for(PeerLimits {
            friend: sam(),
            ..PeerLimits::default()
        })
        .await,
        vec![1, 2, 3, 4]
    );
    assert_eq!(
        ids_for(PeerLimits {
            friend: Some("alex".to_owned()),
            ..PeerLimits::default()
        })
        .await,
        vec![1, 2, 3]
    );
    assert_eq!(
        ids_for(PeerLimits {
            max_height: Some(1080),
            ..PeerLimits::default()
        })
        .await,
        vec![1, 3]
    );
    assert_eq!(
        ids_for(PeerLimits {
            max_size_bytes: Some(500),
            friend: sam(),
            ..PeerLimits::default()
        })
        .await,
        vec![1, 3, 4]
    );

    let capped = store
        .create_peer("Capped", &SecretString::from("k"), PeerScope::All)
        .await
        .unwrap();
    store
        .set_peer_limits(capped.id, Some(500), None)
        .await
        .unwrap();
    let peers = store.list_peers().await.unwrap();
    let summaries = store.seeding_summaries(&peers).await.unwrap();
    assert_eq!((summaries[0].count, summaries[0].size), (2, 200));

    // The next pass's answer replaces the last one: Sam's item is now for all.
    store
        .replace_audience(MediaSource::Sonarr, &HashMap::new())
        .await
        .unwrap();
    assert_eq!(ids_for(PeerLimits::default()).await, vec![1, 2, 3, 4]);
}

#[tokio::test]
async fn open_creates_missing_parent_directories() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nested/deeper/sharerr.db");

    let store = Store::open(&path, crate::Retention::default())
        .await
        .unwrap();
    store.upsert(&movie(4242)).await.unwrap();
    assert!(path.exists());

    // Reopening the same file must find the data, and re-running migrations
    // against an already-migrated database must be a no-op.
    drop(store);
    let reopened = Store::open(&path, crate::Retention::default())
        .await
        .unwrap();
    assert_eq!(reopened.all_items().await.unwrap().len(), 1);
}

/// `ServeState::store()` and `Syncer::build` each open their own pool
/// against the same file independently, so on a fresh start they can
/// both reach `MIGRATOR.run` at once — see `MIGRATE_LOCK`. Without it
/// this races on sqlx-sqlite's own migration lock being a no-op and the
/// migrations having no `IF NOT EXISTS`: the loser fails with "already
/// exists".
#[tokio::test]
async fn concurrent_first_opens_against_a_fresh_file_both_succeed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sharerr.db");

    let (a, b) = tokio::join!(
        Store::open(&path, crate::Retention::default()),
        Store::open(&path, crate::Retention::default())
    );
    a.unwrap();
    b.unwrap();
}

#[test]
fn a_name_over_sixty_four_characters_is_refused_with_the_callers_message() {
    let err = validate_name(&"x".repeat(65), "blank", "too long").unwrap_err();
    assert!(matches!(err, StoreError::InvalidInput("too long")), "{err}");
    // Exactly 64 is fine, and surrounding whitespace is not counted.
    assert_eq!(
        validate_name(&format!("  {}  ", "y".repeat(64)), "blank", "too long").unwrap(),
        "y".repeat(64)
    );
}
