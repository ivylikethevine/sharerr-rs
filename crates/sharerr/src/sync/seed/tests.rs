#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use crate::test_support::StubClient;
use sharerr_client::ClientError;
use url::Url;

fn seeder(client: Arc<dyn TorrentClient>, torrent_dir: PathBuf) -> Seeder {
    crate::test_support::trace();
    Seeder {
        client,
        category: "sharerr".to_owned(),
        tag: "sharerr".to_owned(),
        skip_checking: true,
        seeding: sharerr_core::config::SeedingConfig::default(),
        sidecar_roots: Vec::new(),
        torrent_dir,
        confirmed: Default::default(),
        friends_http: reqwest::Client::new(),
    }
}

/// One tracker URL as an announce set.
fn announce_at(url: &str) -> AnnounceSet {
    AnnounceSet::single(Url::parse(url).unwrap())
}

/// A private, single-file torrent of `media` announcing to `announce`.
fn built(media: &Path, announce: &AnnounceSet) -> sharerr_torrent::BuiltTorrent {
    TorrentFactory
        .create(&TorrentRequest {
            path: media,
            announce,
            media: None,
            private: true,
            hybrid: false,
        })
        .unwrap()
}

/// `media`, unmapped, as the client sees it at `/downloads/movie.mkv`.
fn paths_for(media: &Path) -> ResolvedPaths {
    ResolvedPaths {
        arr: media.to_path_buf(),
        sharerr: media.to_path_buf(),
        qbit: PathBuf::from("/downloads/movie.mkv"),
        mapping_applied: false,
    }
}

#[test]
fn the_debug_impl_names_the_configuration_without_the_client() {
    let seeder = seeder(Arc::new(StubClient::default()), PathBuf::from("/torrents"));
    let text = format!("{seeder:?}");
    assert!(text.contains("sharerr"), "{text}");
    assert!(text.contains("skip_checking"), "{text}");
}

#[test]
fn could_contain_is_false_for_an_empty_save_path() {
    let existing = summary("aa", "", "");
    assert!(!could_contain(&existing, Path::new("/downloads/tv/x.mkv")));
}

#[tokio::test]
async fn find_existing_skips_a_torrent_whose_files_cannot_be_listed() {
    // "aa" fails to list, "bb" succeeds and does not contain the target —
    // the search must survive the failure and keep looking rather than
    // stopping (or wrongly reporting a match) at the first error.
    let client = StubClient {
        files_result: Some(Box::new(|hash| match hash {
            "aa" => Err(ClientError::Config("boom".to_owned())),
            _ => Ok(vec![file("other.mkv")]),
        })),
        ..StubClient::default()
    };
    let seeder = seeder(Arc::new(client), PathBuf::from("/torrents"));
    let torrents = [
        summary("aa", "/downloads/tv", ""),
        summary("bb", "/downloads/tv", ""),
    ];

    let found = seeder
        .find_existing(&torrents, Path::new("/downloads/tv/target.mkv"))
        .await
        .unwrap();
    assert_eq!(found, None);
}

#[tokio::test]
async fn refresh_announce_with_no_cached_file_is_a_noop() {
    let dir = tempfile::tempdir().unwrap();
    let seeder = seeder(Arc::new(StubClient::default()), dir.path().to_path_buf());
    let announce = announce_at("http://tracker.example/announce");

    let outcome = seeder
        .refresh_announce("deadbeef", &announce, &[])
        .await
        .unwrap();
    assert_eq!(outcome, AnnounceRefresh::NoCachedTorrent);
}

#[tokio::test]
async fn refresh_announce_updates_the_client_and_rewrites_a_stale_cached_file() {
    let dir = tempfile::tempdir().unwrap();
    let media = dir.path().join("movie.mkv");
    std::fs::write(&media, b"pretend media bytes").unwrap();

    let old_announce = announce_at("http://old.example/announce");
    let built = built(&media, &old_announce);

    let torrent_dir = dir.path().join("torrents");
    std::fs::create_dir(&torrent_dir).unwrap();
    std::fs::write(
        torrent_file_path(&torrent_dir, &built.info_hash),
        &built.data,
    )
    .unwrap();

    let client = Arc::new(StubClient::default());
    let seeder = seeder(client.clone(), torrent_dir.clone());
    let new_announce = announce_at("http://new.example/announce");

    let outcome = seeder
        .refresh_announce(&built.info_hash, &new_announce, &[])
        .await
        .unwrap();
    assert_eq!(outcome, AnnounceRefresh::Updated);
    assert_eq!(client.set_trackers_calls.lock().unwrap().len(), 1);

    let rewritten = std::fs::read(torrent_file_path(&torrent_dir, &built.info_hash)).unwrap();
    let current = sharerr_torrent::Torrent::read_from_bytes(&rewritten)
        .unwrap()
        .announce;
    assert_eq!(current.as_deref(), Some("http://new.example/announce"));

    // Running it again against the now-current file must be a no-op.
    let outcome_again = seeder
        .refresh_announce(&built.info_hash, &new_announce, &[])
        .await
        .unwrap();
    assert_eq!(outcome_again, AnnounceRefresh::Current);
    assert_eq!(client.set_trackers_calls.lock().unwrap().len(), 1);
}

/// Once a cached file has been confirmed against an announce set, later
/// passes with the same set answer from memory: deleting the file is not
/// noticed until the announce changes and the file has to be read again.
#[tokio::test]
async fn refresh_announce_skips_the_file_once_confirmed_until_the_announce_changes() {
    let dir = tempfile::tempdir().unwrap();
    let media = dir.path().join("movie.mkv");
    std::fs::write(&media, b"pretend media bytes").unwrap();

    let announce = announce_at("http://tracker.example/announce");
    let built = built(&media, &announce);
    let torrent_dir = dir.path().join("torrents");
    std::fs::create_dir(&torrent_dir).unwrap();
    let cached = torrent_file_path(&torrent_dir, &built.info_hash);
    std::fs::write(&cached, &built.data).unwrap();

    let seeder = seeder(Arc::new(StubClient::default()), torrent_dir);
    let first = seeder
        .refresh_announce(&built.info_hash, &announce, &[])
        .await
        .unwrap();
    assert_eq!(first, AnnounceRefresh::Current, "read and confirmed");

    std::fs::remove_file(&cached).unwrap();
    let remembered = seeder
        .refresh_announce(&built.info_hash, &announce, &[])
        .await
        .unwrap();
    assert_eq!(
        remembered,
        AnnounceRefresh::Current,
        "the same announce is answered without the file"
    );

    let moved = announce_at("http://moved.example/announce");
    let reread = seeder
        .refresh_announce(&built.info_hash, &moved, &[])
        .await
        .unwrap();
    assert_eq!(
        reread,
        AnnounceRefresh::NoCachedTorrent,
        "a changed announce goes back to the file"
    );
}

/// A torrent the client no longer has (a reinstall, a wiped session) must
/// not be re-hashed from the media file when sharerr's own cache under
/// `torrent_dir` already has the very `.torrent` that was built for it.
/// The new size check added alongside this test needs the file to still
/// exist (it stats it), so unlike before this test cannot prove reuse by
/// deleting the file out from under `seed` — instead it locks the file's
/// permissions to 0, the same technique
/// `web::probe::library_badge_reports_an_unreadable_directory` uses: a
/// fallback to `build` would fail trying to actually read the file to
/// hash it, while the new stat-only size check (which needs no read
/// permission on the file itself) still succeeds. Running as root
/// ignores permission bits and would let a rebuild through too — see
/// that same test's comment — but a rebuild over an unchanged file with
/// no `comment` field is deterministic, so the byte-for-byte assertion
/// below still holds either way.
#[cfg(unix)]
#[tokio::test]
async fn seed_reuses_a_cached_torrent_for_a_vanished_client_entry_with_a_current_announce() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let media = dir.path().join("movie.mkv");
    std::fs::write(&media, b"pretend media bytes").unwrap();

    let announce = announce_at("http://tracker.example/announce");
    let built = built(&media, &announce);

    let torrent_dir = dir.path().join("torrents");
    std::fs::create_dir(&torrent_dir).unwrap();
    std::fs::write(
        torrent_file_path(&torrent_dir, &built.info_hash),
        &built.data,
    )
    .unwrap();
    std::fs::set_permissions(&media, std::fs::Permissions::from_mode(0o000)).unwrap();

    let client = Arc::new(StubClient::default());
    let seeder = seeder(client.clone(), torrent_dir.clone());
    let paths = paths_for(&media);

    let outcome = seeder
        .seed(
            &paths,
            &announce,
            &[],
            Some(&built.info_hash),
            None,
            FriendTorrents::default(),
        )
        .await
        .unwrap();
    std::fs::set_permissions(&media, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(
        outcome,
        SeedOutcome::Added {
            info_hash: built.info_hash.clone(),
            private: true,
            info_hash_v2: None,
        }
    );

    let add_calls = client.add_calls.lock().unwrap();
    assert_eq!(add_calls.len(), 1);
    assert_eq!(add_calls[0].0, built.info_hash);
    assert_eq!(add_calls[0].1, built.data, "the cached bytes, unmodified");
}

/// As above, but the endpoint moved since the `.torrent` was cached: the
/// announce must be brought up to date, in the bytes handed to the
/// client *and* in the on-disk cache — the same guarantee
/// `refresh_announce` gives an already-seeding torrent — without ever
/// reading the (unreadable) media file. See the previous test's comment
/// for why permissions rather than deletion prove that now.
#[cfg(unix)]
#[tokio::test]
async fn seed_reuses_and_refreshes_a_stale_cached_torrent_for_a_vanished_client_entry() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let media = dir.path().join("movie.mkv");
    std::fs::write(&media, b"pretend media bytes").unwrap();

    let old_announce = announce_at("http://old.example/announce");
    let built = built(&media, &old_announce);

    let torrent_dir = dir.path().join("torrents");
    std::fs::create_dir(&torrent_dir).unwrap();
    std::fs::write(
        torrent_file_path(&torrent_dir, &built.info_hash),
        &built.data,
    )
    .unwrap();
    std::fs::set_permissions(&media, std::fs::Permissions::from_mode(0o000)).unwrap();

    let client = Arc::new(StubClient::default());
    let seeder = seeder(client.clone(), torrent_dir.clone());
    let new_announce = announce_at("http://new.example/announce");
    let paths = paths_for(&media);

    let outcome = seeder
        .seed(
            &paths,
            &new_announce,
            &[],
            Some(&built.info_hash),
            None,
            FriendTorrents::default(),
        )
        .await
        .unwrap();
    std::fs::set_permissions(&media, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(
        outcome,
        SeedOutcome::Added {
            info_hash: built.info_hash.clone(),
            private: true,
            info_hash_v2: None,
        }
    );

    let add_calls = client.add_calls.lock().unwrap();
    assert_eq!(add_calls.len(), 1);
    assert_eq!(add_calls[0].0, built.info_hash);
    let handed_to_client = sharerr_torrent::Torrent::read_from_bytes(&add_calls[0].1)
        .unwrap()
        .announce;
    assert_eq!(
        handed_to_client.as_deref(),
        Some("http://new.example/announce")
    );

    let cached = std::fs::read(torrent_file_path(&torrent_dir, &built.info_hash)).unwrap();
    assert_eq!(
        sharerr_torrent::Torrent::read_from_bytes(&cached)
            .unwrap()
            .announce
            .as_deref(),
        Some("http://new.example/announce"),
        "the on-disk cache must be refreshed too, not just the bytes sent to the client"
    );
}

/// The gap this covers: an in-place upgrade under the same `file_id`.
/// Unlike the two tests above, `media` is left in place — resized rather
/// than deleted — so the cached `.torrent` still parses and its info
/// hash still matches `known_info_hash`, but it now describes bytes that
/// no longer exist. `seed` must detect that and rebuild rather than
/// hand the client a torrent for the old content.
#[tokio::test]
async fn seed_rebuilds_a_cached_torrent_whose_size_no_longer_matches_the_file_on_disk() {
    let dir = tempfile::tempdir().unwrap();
    let media = dir.path().join("movie.mkv");
    std::fs::write(&media, b"pretend media bytes").unwrap();

    let announce = announce_at("http://tracker.example/announce");
    let stale = built(&media, &announce);

    let torrent_dir = dir.path().join("torrents");
    std::fs::create_dir(&torrent_dir).unwrap();
    std::fs::write(
        torrent_file_path(&torrent_dir, &stale.info_hash),
        &stale.data,
    )
    .unwrap();

    // The upgrade: same path, different (and differently sized) bytes.
    // No delete — proving this test's point requires the file to still
    // be there for the new check to read.
    std::fs::write(&media, b"a longer, different cut of the same episode").unwrap();

    let client = Arc::new(StubClient::default());
    let seeder = seeder(client.clone(), torrent_dir.clone());
    let paths = paths_for(&media);

    let outcome = seeder
        .seed(
            &paths,
            &announce,
            &[],
            Some(&stale.info_hash),
            None,
            FriendTorrents::default(),
        )
        .await
        .unwrap();

    // A rebuild over the new bytes has a different info hash than the
    // stale cache entry — that difference is itself the proof the stale
    // cache was not reused.
    let rebuilt = built(&media, &announce);
    assert_ne!(rebuilt.info_hash, stale.info_hash);
    assert_eq!(
        outcome,
        SeedOutcome::Added {
            info_hash: rebuilt.info_hash.clone(),
            private: true,
            info_hash_v2: None,
        }
    );

    let add_calls = client.add_calls.lock().unwrap();
    assert_eq!(add_calls.len(), 1);
    assert_eq!(add_calls[0].0, rebuilt.info_hash);
    assert_eq!(
        add_calls[0].1, rebuilt.data,
        "the client must receive a fresh torrent over the file as it is now, not the stale cache"
    );
}

/// No cache under the known hash (never cached, or the file was lost) —
/// `seed` must still fall back to a full rebuild rather than failing the
/// item, exactly as it did before `known_info_hash` existed.
#[tokio::test]
async fn seed_falls_back_to_building_when_the_known_hash_has_nothing_cached() {
    let dir = tempfile::tempdir().unwrap();
    let media = dir.path().join("movie.mkv");
    std::fs::write(&media, b"pretend media bytes").unwrap();

    let torrent_dir = dir.path().join("torrents");
    let client = Arc::new(StubClient::default());
    let seeder = seeder(client.clone(), torrent_dir);
    let announce = announce_at("http://tracker.example/announce");
    let paths = paths_for(&media);

    let outcome = seeder
        .seed(
            &paths,
            &announce,
            &[],
            Some("stale-hash-nothing-cached"),
            None,
            FriendTorrents::default(),
        )
        .await
        .unwrap();
    assert!(matches!(outcome, SeedOutcome::Added { .. }));
    assert_eq!(client.add_calls.lock().unwrap().len(), 1);
}

/// `seeding.hybrid` builds a hybrid torrent, whose v2 identity rides along
/// in the outcome for the store, and caches the hybrid bytes.
#[tokio::test]
async fn seed_builds_a_hybrid_torrent_when_configured() {
    let dir = tempfile::tempdir().unwrap();
    let media = dir.path().join("movie.mkv");
    std::fs::write(&media, b"pretend media bytes").unwrap();

    let torrent_dir = dir.path().join("torrents");
    let client = Arc::new(StubClient::default());
    let mut seeder = seeder(client.clone(), torrent_dir.clone());
    seeder.seeding.hybrid = true;
    let announce = announce_at("http://tracker.example/announce");
    let paths = paths_for(&media);

    let outcome = seeder
        .seed(
            &paths,
            &announce,
            &[],
            None,
            None,
            FriendTorrents::default(),
        )
        .await
        .unwrap();
    let SeedOutcome::Added {
        info_hash,
        info_hash_v2,
        ..
    } = outcome
    else {
        panic!("expected a build, got {outcome:?}");
    };
    let v2 = info_hash_v2.expect("a hybrid build has a v2 identity");
    assert_eq!(v2.len(), 40);
    assert_ne!(v2, info_hash);

    let cached = std::fs::read(torrent_file_path(&torrent_dir, &info_hash)).unwrap();
    let torrent = sharerr_torrent::Torrent::read_from_bytes(&cached).unwrap();
    assert_eq!(torrent.info_hash_v2().as_deref(), Some(v2.as_str()));
}

/// Adoption, end to end: a torrent the operator already had covers the
/// file, so `seed` reuses it — and must leave behind the two things a
/// friend's download needs, which reusing it alone did not.
#[tokio::test]
async fn seed_adopts_a_pre_existing_torrent_by_adding_its_tracker_and_caching_it() {
    let dir = tempfile::tempdir().unwrap();
    let media = dir.path().join("movie.mkv");
    std::fs::write(&media, b"pretend media bytes").unwrap();

    // Stand in for the operator's own torrent: built against *their*
    // tracker, and never seen by sharerr.
    let theirs = built(
        &media,
        &announce_at("http://their-tracker.example/announce"),
    );

    let torrent_dir = dir.path().join("torrents");
    let client = Arc::new(StubClient {
        export_result: Some(theirs.data.clone()),
        ..StubClient::default()
    });
    let seeder = seeder(client.clone(), torrent_dir.clone());
    let announce = announce_at("http://sharerr.example/announce");
    let paths = paths_for(&media);
    let existing = [summary(
        &theirs.info_hash,
        "/downloads",
        "/downloads/movie.mkv",
    )];

    let outcome = seeder
        .seed(
            &paths,
            &announce,
            &existing,
            None,
            None,
            FriendTorrents::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        outcome,
        SeedOutcome::Reused {
            info_hash: theirs.info_hash.clone(),
            upstream: vec!["http://their-tracker.example/announce".to_owned()],
        }
    );
    assert!(
        client.add_calls.lock().unwrap().is_empty(),
        "adoption must not add a second torrent for the same file"
    );

    // Additive, not a replace: their tracker list is theirs.
    let added = client.add_trackers_calls.lock().unwrap();
    assert_eq!(added.len(), 1);
    assert_eq!(added[0].0, theirs.info_hash);
    assert_eq!(added[0].1, announce.tiers());
    assert!(
        client.set_trackers_calls.lock().unwrap().is_empty(),
        "set_trackers would drop the trackers the torrent came with"
    );

    // And the feed now has something to serve, announcing to sharerr.
    let cached = std::fs::read(torrent_file_path(&torrent_dir, &theirs.info_hash)).unwrap();
    assert_eq!(
        sharerr_torrent::Torrent::read_from_bytes(&cached)
            .unwrap()
            .announce
            .as_deref(),
        Some(announce.primary().as_str())
    );
    // Rewriting the announce must not disturb the info dict — a cached
    // file under a different infohash than the torrent being seeded is
    // exactly the 404 this is here to prevent.
    assert_eq!(
        sharerr_torrent::Torrent::read_from_bytes(&cached)
            .unwrap()
            .info_hash(),
        theirs.info_hash
    );
}

/// The same adoption against a client that cannot export — Transmission
/// and rTorrent both return `Ok(None)`. There is no way to serve this
/// release, so the item fails with a message naming the choice, rather
/// than being published as a download nobody can complete.
#[tokio::test]
async fn seed_fails_an_adoption_when_the_client_cannot_hand_back_the_torrent() {
    let dir = tempfile::tempdir().unwrap();
    let media = dir.path().join("movie.mkv");
    std::fs::write(&media, b"pretend media bytes").unwrap();

    let client = Arc::new(StubClient::default());
    let seeder = seeder(client.clone(), dir.path().join("torrents"));
    let announce = announce_at("http://sharerr.example/announce");
    let paths = paths_for(&media);
    let existing = [summary("deadbeef", "/downloads", "/downloads/movie.mkv")];

    let err = seeder
        .seed(
            &paths,
            &announce,
            &existing,
            None,
            None,
            FriendTorrents::default(),
        )
        .await
        .unwrap_err();
    let text = format!("{err:#}");
    assert!(text.contains("cannot"), "{text}");
    assert!(text.contains("deadbeef"), "{text}");
}

/// Rediscovering a torrent sharerr itself added takes the same reuse
/// branch, and must not export over its own cache — the bytes on disk are
/// the ones the feed has been serving all along.
#[tokio::test]
async fn adopting_a_torrent_sharerr_already_cached_leaves_the_cached_file_alone() {
    let dir = tempfile::tempdir().unwrap();
    let media = dir.path().join("movie.mkv");
    std::fs::write(&media, b"pretend media bytes").unwrap();

    let announce = announce_at("http://sharerr.example/announce");
    let built = built(&media, &announce);

    let torrent_dir = dir.path().join("torrents");
    std::fs::create_dir(&torrent_dir).unwrap();
    let cached_path = torrent_file_path(&torrent_dir, &built.info_hash);
    std::fs::write(&cached_path, &built.data).unwrap();

    // Exporting would replace the cache with these — so if they turn up on
    // disk, the cache was not consulted first.
    let client = Arc::new(StubClient {
        export_result: Some(b"not a torrent".to_vec()),
        ..StubClient::default()
    });
    let seeder = seeder(client.clone(), torrent_dir.clone());
    let paths = paths_for(&media);
    let existing = [summary(
        &built.info_hash,
        "/downloads",
        "/downloads/movie.mkv",
    )];

    let outcome = seeder
        .seed(
            &paths,
            &announce,
            &existing,
            None,
            None,
            FriendTorrents::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        outcome,
        SeedOutcome::Reused {
            info_hash: built.info_hash.clone(),
            upstream: Vec::new(),
        }
    );
    assert_eq!(std::fs::read(&cached_path).unwrap(), built.data);
    // The tracker still goes in: a torrent the client has and sharerr has
    // cached may still have been added by hand from that same cached file.
    assert_eq!(client.add_trackers_calls.lock().unwrap().len(), 1);
}

fn summary(hash: &str, save_path: &str, content_path: &str) -> TorrentSummary {
    TorrentSummary {
        hash: hash.to_owned(),
        name: "whatever".to_owned(),
        save_path: save_path.to_owned(),
        content_path: content_path.to_owned(),
        is_seeding: true,
        is_stopped: false,
        ratio: None,
        ratio_limit: None,
        upload_limit_kib: None,
    }
}

fn file(name: &str) -> TorrentFileEntry {
    TorrentFileEntry {
        name: name.to_owned(),
        size: 1,
    }
}

#[test]
fn a_single_file_torrent_is_matched_by_its_content_path() {
    let existing = summary(
        "aa",
        "/downloads/tv",
        "/downloads/tv/lanternwick.s02e01.mkv",
    );
    assert!(matches_content_path(
        &existing,
        Path::new("/downloads/tv/lanternwick.s02e01.mkv")
    ));
    assert!(!matches_content_path(
        &existing,
        Path::new("/downloads/tv/other.mkv")
    ));
}

#[test]
fn trailing_separators_and_dot_segments_do_not_defeat_matching() {
    let existing = summary(
        "aa",
        "/downloads/tv/",
        "/downloads/tv/./lanternwick.s02e01.mkv",
    );
    assert!(matches_content_path(
        &existing,
        Path::new("/downloads/tv/lanternwick.s02e01.mkv")
    ));
}

#[test]
fn an_empty_content_path_matches_nothing() {
    let existing = summary("aa", "/downloads", "");
    assert!(!matches_content_path(&existing, Path::new("/downloads")));
}

/// The check that keeps a neighbouring directory from looking like a parent.
#[test]
fn save_path_containment_respects_component_boundaries() {
    let existing = summary("aa", "/downloads/tv", "");
    assert!(could_contain(
        &existing,
        Path::new("/downloads/tv/Show/ep.mkv")
    ));
    assert!(!could_contain(
        &existing,
        Path::new("/downloads/tv-archive/Show/ep.mkv")
    ));
    assert!(!could_contain(
        &existing,
        Path::new("/media/tv/Show/ep.mkv")
    ));
}

/// With a content path known, only a directory above the target is asked
/// for its files: a single-file sibling under the same save path cannot hold
/// it.
#[test]
fn content_path_containment_skips_single_file_siblings() {
    let target = Path::new("/downloads/tv/Show/ep.mkv");
    let sibling = summary("aa", "/downloads/tv", "/downloads/tv/other.mkv");
    let season = summary("bb", "/downloads/tv", "/downloads/tv/Show");
    let itself = summary("cc", "/downloads/tv/Show", "/downloads/tv/Show/ep.mkv");
    assert!(!could_contain(&sibling, target));
    assert!(could_contain(&season, target));
    assert!(!could_contain(&itself, target));
}

#[test]
fn a_multi_file_torrent_is_matched_through_its_file_list() {
    let files = [
        file("Lanternwick Hollow/lanternwick.s02e01.mkv"),
        file("Lanternwick Hollow/lanternwick.s02e02.mkv"),
    ];

    assert!(contains_file(
        Path::new("/downloads/tv"),
        &files,
        Path::new("/downloads/tv/Lanternwick Hollow/lanternwick.s02e01.mkv")
    ));
    assert!(!contains_file(
        Path::new("/downloads/tv"),
        &files,
        Path::new("/downloads/tv/Lanternwick Hollow/lanternwick.s02e09.mkv")
    ));
}

#[test]
fn a_file_under_a_different_save_path_is_not_matched() {
    let files = [file("lanternwick.s02e01.mkv")];
    assert!(!contains_file(
        Path::new("/downloads/other"),
        &files,
        Path::new("/downloads/tv/lanternwick.s02e01.mkv")
    ));
}

// ------------------------------------------------------ the long tail

/// Adopting a torrent sharerr had cached under a *stale* announce: the
/// cache is rewritten in place, and the client is still only told to add
/// the tracker, never to replace its list.
#[tokio::test]
async fn adopting_a_cached_torrent_with_a_stale_announce_rewrites_the_cache() {
    let dir = tempfile::tempdir().unwrap();
    let media = dir.path().join("movie.mkv");
    std::fs::write(&media, b"pretend media bytes").unwrap();
    let old = built(&media, &announce_at("http://old.example/announce"));
    let torrent_dir = dir.path().join("torrents");
    let cached = torrent_file_path(&torrent_dir, &old.info_hash);
    write_torrent_file(&cached, &old.data).unwrap();

    let client = Arc::new(StubClient::default());
    let seeder = seeder(client.clone(), torrent_dir);
    let announce = announce_at("http://sharerr.example/announce");

    seeder.adopt(&old.info_hash, &announce).await.unwrap();

    let rewritten = std::fs::read(&cached).unwrap();
    assert_eq!(
        sharerr_torrent::Torrent::read_from_bytes(&rewritten)
            .unwrap()
            .announce
            .as_deref(),
        Some(announce.primary().as_str())
    );
    assert_eq!(client.add_trackers_calls.lock().unwrap().len(), 1);
}

/// An exported torrent that already announces to sharerr is cached as is
/// — never cached before, so it still has to be verified and written.
#[tokio::test]
async fn adopting_an_export_that_already_announces_to_sharerr_caches_it_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let media = dir.path().join("movie.mkv");
    std::fs::write(&media, b"pretend media bytes").unwrap();
    let theirs = built(&media, &announce_at("http://sharerr.example/announce"));
    let torrent_dir = dir.path().join("torrents");
    let client = Arc::new(StubClient {
        export_result: Some(theirs.data.clone()),
        ..StubClient::default()
    });
    let seeder = seeder(client, torrent_dir.clone());
    let announce = announce_at("http://sharerr.example/announce");

    seeder.adopt(&theirs.info_hash, &announce).await.unwrap();

    let cached = std::fs::read(torrent_file_path(&torrent_dir, &theirs.info_hash)).unwrap();
    assert_eq!(cached, theirs.data);
}

/// The client hands back a `.torrent` for a different swarm than the one
/// it was asked about: refused, and nothing is cached under either hash.
#[tokio::test]
async fn adopting_refuses_an_export_whose_info_hash_does_not_match() {
    let dir = tempfile::tempdir().unwrap();
    let media = dir.path().join("movie.mkv");
    std::fs::write(&media, b"pretend media bytes").unwrap();
    let other = dir.path().join("other.mkv");
    std::fs::write(&other, b"entirely different bytes").unwrap();
    let wrong = built(
        &other,
        &announce_at("http://their-tracker.example/announce"),
    );
    let asked_for = built(
        &media,
        &announce_at("http://their-tracker.example/announce"),
    );
    let torrent_dir = dir.path().join("torrents");
    let client = Arc::new(StubClient {
        export_result: Some(wrong.data),
        ..StubClient::default()
    });
    let seeder = seeder(client, torrent_dir.clone());
    let announce = announce_at("http://sharerr.example/announce");

    let err = seeder
        .adopt(&asked_for.info_hash, &announce)
        .await
        .unwrap_err();

    assert!(
        format!("{err:#}").contains("handed back a .torrent for"),
        "{err:#}"
    );
    assert!(!torrent_file_path(&torrent_dir, &asked_for.info_hash).exists());
}

async fn seed_with_known_hash(dir: &Path, hash: &str, client: Arc<StubClient>) -> SeedOutcome {
    let media = dir.join("movie.mkv");
    std::fs::write(&media, b"pretend media bytes").unwrap();
    let seeder = seeder(client, dir.join("torrents"));
    let announce = announce_at("http://sharerr.example/announce");
    let paths = paths_for(&media);
    seeder
        .seed(
            &paths,
            &announce,
            &[],
            Some(hash),
            None,
            FriendTorrents::default(),
        )
        .await
        .unwrap()
}

/// A cache entry that cannot be read or parsed is a reason to rebuild,
/// not to fail the item.
#[tokio::test]
async fn seed_rebuilds_when_the_cached_torrent_is_unreadable_or_unparseable() {
    let dir = tempfile::tempdir().unwrap();
    let torrent_dir = dir.path().join("torrents");

    // Unreadable: the cache path is a directory.
    std::fs::create_dir_all(torrent_file_path(&torrent_dir, "unreadable")).unwrap();
    let client = Arc::new(StubClient::default());
    let outcome = seed_with_known_hash(dir.path(), "unreadable", client.clone()).await;
    assert!(matches!(outcome, SeedOutcome::Added { .. }), "{outcome:?}");

    // Unparseable: garbage where bencode should be.
    write_torrent_file(&torrent_file_path(&torrent_dir, "garbage"), b"not bencode").unwrap();
    let outcome = seed_with_known_hash(dir.path(), "garbage", client.clone()).await;
    assert!(matches!(outcome, SeedOutcome::Added { .. }), "{outcome:?}");
    assert_eq!(client.add_calls.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn a_media_file_that_cannot_be_stat_ed_counts_as_a_stale_cache() {
    let seeder = seeder(Arc::new(StubClient::default()), PathBuf::from("/torrents"));
    assert!(
        seeder
            .cached_size_is_stale(
                Path::new("/nonexistent/movie.mkv"),
                &[],
                1,
                "hash",
                Path::new("/torrents/hash.torrent"),
            )
            .await
    );
}

/// A media file and its subtitles, in a directory the client sees under
/// another name, with what `seed` handed the client for it.
async fn seed_with_sidecars(
    media_dir: &Path,
    torrent_dir: PathBuf,
    client: Arc<StubClient>,
    sidecar_roots: Vec<PathBuf>,
    known_hash: Option<&str>,
) -> SeedOutcome {
    let mut seeder = seeder(client, torrent_dir);
    seeder.sidecar_roots = sidecar_roots;
    let media = media_dir.join("Show.S01E01.mkv");
    let paths = ResolvedPaths {
        arr: media.clone(),
        sharerr: media,
        qbit: PathBuf::from("/downloads/tv/Season 01/Show.S01E01.mkv"),
        mapping_applied: true,
    };
    let announce = announce_at("http://sharerr.example/announce");
    seeder
        .seed(
            &paths,
            &announce,
            &[],
            known_hash,
            None,
            FriendTorrents::default(),
        )
        .await
        .unwrap()
}

fn media_with_subtitle(dir: &Path) {
    std::fs::write(dir.join("Show.S01E01.mkv"), b"pretend media bytes").unwrap();
    std::fs::write(dir.join("Show.S01E01.en.srt"), b"pretend subtitles").unwrap();
}

/// The whole feature: a multi-file torrent over the files where they sit,
/// with the client told the parent of the directory the torrent names.
#[tokio::test]
async fn sidecars_build_a_multi_file_torrent_the_client_finds_in_place() {
    let dir = tempfile::tempdir().unwrap();
    media_with_subtitle(dir.path());
    let client = Arc::new(StubClient::default());

    let outcome = seed_with_sidecars(
        dir.path(),
        dir.path().join("torrents"),
        client.clone(),
        vec![dir.path().to_path_buf()],
        None,
    )
    .await;
    assert!(matches!(outcome, SeedOutcome::Added { private: true, .. }));

    let add_calls = client.add_calls.lock().unwrap();
    let torrent = sharerr_torrent::Torrent::read_from_bytes(&add_calls[0].1).unwrap();
    assert_eq!(torrent.name(), Some("Season 01"), "the client's directory");
    assert_eq!(
        torrent.file_paths(),
        vec!["Show.S01E01.mkv", "Show.S01E01.en.srt"]
    );
    assert_eq!(
        *client.add_locations.lock().unwrap(),
        vec![("/downloads/tv".to_owned(), Some("Season 01".to_owned()))]
    );
}

/// Opt-in: the same files outside any sidecar root build what they always did.
#[tokio::test]
async fn without_a_sidecar_root_the_torrent_stays_single_file() {
    let dir = tempfile::tempdir().unwrap();
    media_with_subtitle(dir.path());
    let client = Arc::new(StubClient::default());

    seed_with_sidecars(
        dir.path(),
        dir.path().join("torrents"),
        client.clone(),
        vec![PathBuf::from("/somewhere/else")],
        None,
    )
    .await;

    let add_calls = client.add_calls.lock().unwrap();
    let torrent = sharerr_torrent::Torrent::read_from_bytes(&add_calls[0].1).unwrap();
    assert!(torrent.is_single_file());
    assert_eq!(
        *client.add_locations.lock().unwrap(),
        vec![("/downloads/tv/Season 01".to_owned(), None)]
    );
}

/// Nothing to include means the same torrent, and so the same info hash, as
/// with the setting off.
#[tokio::test]
async fn a_file_with_no_subtitles_stays_single_file_under_a_sidecar_root() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("Show.S01E01.mkv"), b"bytes").unwrap();
    let client = Arc::new(StubClient::default());

    seed_with_sidecars(
        dir.path(),
        dir.path().join("torrents"),
        client.clone(),
        vec![dir.path().to_path_buf()],
        None,
    )
    .await;

    let add_calls = client.add_calls.lock().unwrap();
    assert!(
        sharerr_torrent::Torrent::read_from_bytes(&add_calls[0].1)
            .unwrap()
            .is_single_file()
    );
}

/// A client that lost the torrent gets the cached multi-file one back with the
/// save path its shape needs, whatever the setting says now.
#[tokio::test]
async fn a_cached_multi_file_torrent_is_reused_with_its_own_save_path() {
    let dir = tempfile::tempdir().unwrap();
    media_with_subtitle(dir.path());
    let torrents = dir.path().join("torrents");
    let first = Arc::new(StubClient::default());
    let outcome = seed_with_sidecars(
        dir.path(),
        torrents.clone(),
        first.clone(),
        vec![dir.path().to_path_buf()],
        None,
    )
    .await;
    let hash = outcome.info_hash().to_owned();

    let second = Arc::new(StubClient::default());
    let reused = seed_with_sidecars(
        dir.path(),
        torrents,
        second.clone(),
        Vec::new(),
        Some(&hash),
    )
    .await;

    assert_eq!(reused.info_hash(), hash);
    assert_eq!(
        *second.add_locations.lock().unwrap(),
        vec![("/downloads/tv".to_owned(), Some("Season 01".to_owned()))]
    );
}

/// A subtitle deleted since the build leaves a torrent no client can complete,
/// so the cache is stale the same as a resized media file.
#[tokio::test]
async fn a_cached_multi_file_torrent_with_a_file_gone_is_rebuilt() {
    let dir = tempfile::tempdir().unwrap();
    media_with_subtitle(dir.path());
    let torrents = dir.path().join("torrents");
    let roots = vec![dir.path().to_path_buf()];
    let outcome = seed_with_sidecars(
        dir.path(),
        torrents.clone(),
        Arc::new(StubClient::default()),
        roots.clone(),
        None,
    )
    .await;
    let hash = outcome.info_hash().to_owned();
    std::fs::remove_file(dir.path().join("Show.S01E01.en.srt")).unwrap();

    let client = Arc::new(StubClient::default());
    let rebuilt =
        seed_with_sidecars(dir.path(), torrents, client.clone(), roots, Some(&hash)).await;

    assert_ne!(rebuilt.info_hash(), hash);
    assert_eq!(
        *client.add_locations.lock().unwrap(),
        vec![("/downloads/tv/Season 01".to_owned(), None)]
    );
}

/// A client entry with no save path cannot cover anything; the search
/// moves on rather than matching it against an empty prefix.
#[tokio::test]
async fn find_existing_skips_a_torrent_with_no_save_path() {
    let seeder = seeder(Arc::new(StubClient::default()), PathBuf::from("/torrents"));
    let known = [summary("abc", "", "")];
    let found = seeder
        .find_existing(&known, Path::new("/downloads/movie.mkv"))
        .await
        .unwrap();
    assert!(found.is_none());
}

/// The client is corrected before the cache is written, so a tracker the
/// client refuses to add fails the item and leaves nothing cached.
#[tokio::test]
async fn an_adoption_fails_when_the_client_refuses_the_tracker() {
    let dir = tempfile::tempdir().unwrap();
    let media = dir.path().join("movie.mkv");
    std::fs::write(&media, b"pretend media bytes").unwrap();
    let theirs = built(
        &media,
        &announce_at("http://their-tracker.example/announce"),
    );
    let torrent_dir = dir.path().join("torrents");
    let client = Arc::new(StubClient {
        export_result: Some(theirs.data.clone()),
        fail_add_trackers: true,
        ..StubClient::default()
    });
    let seeder = seeder(client, torrent_dir.clone());
    let announce = announce_at("http://sharerr.example/announce");
    let existing = [summary(
        &theirs.info_hash,
        "/downloads",
        "/downloads/movie.mkv",
    )];

    let err = seeder
        .seed(
            &paths_for(&media),
            &announce,
            &existing,
            None,
            None,
            FriendTorrents::default(),
        )
        .await
        .unwrap_err();
    let text = format!("{err:#}");
    assert!(text.contains("adding sharerr's tracker"), "{text}");
    assert!(!torrent_file_path(&torrent_dir, &theirs.info_hash).exists());
}

/// A cached `.torrent` that exists but cannot be read — a directory
/// squatting on its path — is an error naming the path, not the
/// "nothing cached" case, on both the refresh and the adoption paths.
#[tokio::test]
async fn an_unreadable_cached_torrent_is_an_error_not_an_absence() {
    let dir = tempfile::tempdir().unwrap();
    let media = dir.path().join("movie.mkv");
    std::fs::write(&media, b"pretend media bytes").unwrap();
    let theirs = built(
        &media,
        &announce_at("http://their-tracker.example/announce"),
    );
    let torrent_dir = dir.path().join("torrents");
    let squatter = torrent_file_path(&torrent_dir, &theirs.info_hash);
    std::fs::create_dir_all(&squatter).unwrap();
    let client = Arc::new(StubClient {
        export_result: Some(theirs.data.clone()),
        ..StubClient::default()
    });
    let seeder = seeder(client, torrent_dir);
    let announce = announce_at("http://sharerr.example/announce");

    let err = seeder
        .refresh_announce(&theirs.info_hash, &announce, &[])
        .await
        .unwrap_err();
    let text = format!("{err:#}");
    assert!(text.contains("reading"), "{text}");
    assert!(text.contains(&theirs.info_hash), "{text}");

    let existing = [summary(
        &theirs.info_hash,
        "/downloads",
        "/downloads/movie.mkv",
    )];
    let err = seeder
        .seed(
            &paths_for(&media),
            &announce,
            &existing,
            None,
            None,
            FriendTorrents::default(),
        )
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("reading"), "{err:#}");
}

// ------------------------------------------------------------ friends

/// A friend's torrent over `media`, announcing to their tracker with our
/// token there.
fn friends_torrent(media: &Path) -> sharerr_torrent::BuiltTorrent {
    TorrentFactory
        .create(&TorrentRequest {
            path: media,
            announce: &announce_at("http://friend.example/announce/our-token"),
            media: None,
            private: false,
            hybrid: false,
        })
        .unwrap()
}

fn entry(info_hash: &str, download_url: String) -> CatalogEntry {
    CatalogEntry {
        info_hash: info_hash.to_owned(),
        spec: sharerr_core::MediaSpec::Movie {
            title: "Copper Vale".to_owned(),
            year: Some(2001),
        },
        ids: sharerr_core::ExternalIds::default(),
        size: 0,
        private: false,
        download_url,
    }
}

struct FriendCase {
    _dir: tempfile::TempDir,
    media: PathBuf,
    torrent_dir: PathBuf,
    paths: ResolvedPaths,
    announce: AnnounceSet,
}

fn friend_case(contents: &[u8]) -> FriendCase {
    let dir = tempfile::tempdir().unwrap();
    let media = dir.path().join("movie.mkv");
    std::fs::write(&media, contents).unwrap();
    FriendCase {
        torrent_dir: dir.path().join("torrents"),
        paths: ResolvedPaths {
            arr: media.clone(),
            sharerr: media.clone(),
            qbit: PathBuf::from("/movies/movie.mkv"),
            mapping_applied: false,
        },
        announce: announce_at("http://sharerr.example/announce"),
        media,
        _dir: dir,
    }
}

async fn serve(bytes: Vec<u8>) -> wiremock::MockServer {
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::path_regex("^/torrents/"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_bytes(bytes))
        .mount(&server)
        .await;
    server
}

/// The case the catalog exists for: the client still holds the download
/// the library file came from, so the item joins that swarm instead of
/// starting a second one, and the torrent stays the operator's.
#[tokio::test]
async fn a_friends_torrent_the_client_already_holds_is_joined_by_hash() {
    let case = friend_case(b"pretend media bytes");
    let theirs = friends_torrent(&case.media);
    let client = Arc::new(StubClient {
        export_result: Some(theirs.data.clone()),
        ..StubClient::default()
    });
    let seeder = seeder(client.clone(), case.torrent_dir.clone());
    let held = [summary(
        &theirs.info_hash,
        "/downloads",
        "/downloads/movie.mkv",
    )];
    let matches = [(7, entry(&theirs.info_hash, "http://unused".to_owned()))];

    let outcome = seeder
        .seed(
            &case.paths,
            &case.announce,
            &held,
            None,
            None,
            FriendTorrents {
                matches: &matches,
                joined: None,
            },
        )
        .await
        .unwrap();

    assert_eq!(
        outcome,
        SeedOutcome::Joined {
            info_hash: theirs.info_hash.clone(),
            origin: ItemOrigin {
                peer_id: Some(7),
                upstream: vec!["http://friend.example/announce/our-token".to_owned()],
            },
            added: None,
        }
    );
    assert!(client.add_calls.lock().unwrap().is_empty());
    assert_eq!(client.add_trackers_calls.lock().unwrap().len(), 1);
    assert!(torrent_file_path(&case.torrent_dir, &theirs.info_hash).exists());
}

/// Fetched, checked piece for piece, cached announcing to us alone, and
/// handed to the client announcing to us and then the friend.
#[tokio::test]
async fn a_friends_torrent_that_matches_the_file_is_fetched_and_joined() {
    let case = friend_case(b"pretend media bytes");
    let theirs = friends_torrent(&case.media);
    let server = serve(theirs.data.clone()).await;
    let client = Arc::new(StubClient::default());
    let seeder = seeder(client.clone(), case.torrent_dir.clone());
    let matches = [(
        7,
        entry(
            &theirs.info_hash,
            format!("{}/torrents/{}.torrent", server.uri(), theirs.info_hash),
        ),
    )];

    let outcome = seeder
        .seed(
            &case.paths,
            &case.announce,
            &[],
            None,
            None,
            FriendTorrents {
                matches: &matches,
                joined: None,
            },
        )
        .await
        .unwrap();

    let SeedOutcome::Joined {
        info_hash,
        origin,
        added: Some(added),
    } = outcome
    else {
        panic!("expected a joined, added torrent: {outcome:?}");
    };
    assert_eq!(info_hash, theirs.info_hash);
    assert_eq!(origin.peer_id, Some(7));
    assert!(!added.private);

    let adds = client.add_calls.lock().unwrap();
    assert_eq!(adds.len(), 1);
    let handed = sharerr_torrent::Torrent::read_from_bytes(&adds[0].1).unwrap();
    assert_eq!(handed.info_hash(), theirs.info_hash);
    assert_eq!(
        handed.announce_tiers(),
        vec![
            vec!["http://sharerr.example/announce".to_owned()],
            vec!["http://friend.example/announce/our-token".to_owned()],
        ]
    );

    let cached = std::fs::read(torrent_file_path(&case.torrent_dir, &theirs.info_hash)).unwrap();
    let cached = sharerr_torrent::Torrent::read_from_bytes(&cached).unwrap();
    assert_eq!(
        cached.announce_tiers(),
        vec![vec!["http://sharerr.example/announce".to_owned()]],
        "our token at the friend's tracker must never reach the feed"
    );
}

/// A friend's hybrid torrent is joined on a client that reports a hybrid
/// by its v1 hash, as qBittorrent does.
#[tokio::test]
async fn a_friends_hybrid_torrent_is_joined_on_a_client_that_takes_hybrids() {
    let case = friend_case(b"pretend media bytes");
    let theirs = TorrentFactory
        .create(&TorrentRequest {
            path: &case.media,
            announce: &announce_at("http://friend.example/announce/our-token"),
            media: None,
            private: false,
            hybrid: true,
        })
        .unwrap();
    let server = serve(theirs.data.clone()).await;
    let client = Arc::new(StubClient::default());
    let seeder = seeder(client.clone(), case.torrent_dir.clone());
    let matches = [(
        7,
        entry(
            &theirs.info_hash,
            format!("{}/torrents/{}.torrent", server.uri(), theirs.info_hash),
        ),
    )];

    let outcome = seeder
        .seed(
            &case.paths,
            &case.announce,
            &[],
            None,
            None,
            FriendTorrents {
                matches: &matches,
                joined: None,
            },
        )
        .await
        .unwrap();

    assert!(
        matches!(&outcome, SeedOutcome::Joined { info_hash, .. } if *info_hash == theirs.info_hash),
        "{outcome:?}"
    );
}

/// Each reason a friend's torrent cannot seed this file falls back to a
/// build of our own, never fails the item.
#[tokio::test]
async fn a_friends_torrent_that_cannot_seed_the_file_falls_back_to_a_build() {
    let case = friend_case(b"pretend media bytes");
    let other = case.media.with_file_name("other.mkv");
    std::fs::write(&other, b"pretend media bytes").unwrap();
    let renamed = friends_torrent(&other);
    // Different bytes of the same size: the pieces differ.
    let same_name_dir = tempfile::tempdir().unwrap();
    let same_name = same_name_dir.path().join("movie.mkv");
    std::fs::write(&same_name, b"different bytes!!!!").unwrap();
    let different_pieces = friends_torrent(&same_name);

    for (why, theirs, catalog_hash) in [
        (
            "a different file name",
            renamed.clone(),
            renamed.info_hash.clone(),
        ),
        (
            "different pieces",
            different_pieces.clone(),
            different_pieces.info_hash.clone(),
        ),
        (
            "a hash other than the catalog's",
            different_pieces.clone(),
            "ab".repeat(20),
        ),
    ] {
        let server = serve(theirs.data.clone()).await;
        let client = Arc::new(StubClient::default());
        let seeder = seeder(client.clone(), case.torrent_dir.clone());
        let matches = [(
            7,
            entry(
                &catalog_hash,
                format!("{}/torrents/{catalog_hash}.torrent", server.uri()),
            ),
        )];
        let outcome = seeder
            .seed(
                &case.paths,
                &case.announce,
                &[],
                None,
                None,
                FriendTorrents {
                    matches: &matches,
                    joined: None,
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(outcome, SeedOutcome::Added { .. }),
            "{why}: {outcome:?}"
        );
        assert_ne!(outcome.info_hash(), theirs.info_hash, "{why}");
    }

    // And a friend who does not answer at all.
    let client = Arc::new(StubClient::default());
    let seeder = seeder(client, case.torrent_dir.clone());
    let matches = [(
        7,
        entry(&"ab".repeat(20), "http://127.0.0.1:0/x".to_owned()),
    )];
    let outcome = seeder
        .seed(
            &case.paths,
            &case.announce,
            &[],
            None,
            None,
            FriendTorrents {
                matches: &matches,
                joined: None,
            },
        )
        .await
        .unwrap();
    assert!(matches!(outcome, SeedOutcome::Added { .. }), "{outcome:?}");
}

/// A joined torrent the client lost goes back from the cache with the
/// friend's tracker kept, and stays joined.
#[tokio::test]
async fn a_cached_joined_torrent_goes_back_with_the_friends_tracker() {
    let case = friend_case(b"pretend media bytes");
    let theirs = friends_torrent(&case.media);
    write_torrent_file(
        &torrent_file_path(&case.torrent_dir, &theirs.info_hash),
        &sharerr_torrent::rewrite_announce(&theirs.data, &case.announce).unwrap(),
    )
    .unwrap();
    let client = Arc::new(StubClient::default());
    let seeder = seeder(client.clone(), case.torrent_dir.clone());
    let origin = ItemOrigin {
        peer_id: Some(7),
        upstream: vec!["http://friend.example/announce/our-token".to_owned()],
    };

    let outcome = seeder
        .seed(
            &case.paths,
            &case.announce,
            &[],
            Some(&theirs.info_hash),
            None,
            FriendTorrents {
                matches: &[],
                joined: Some(&origin),
            },
        )
        .await
        .unwrap();

    assert!(
        matches!(&outcome, SeedOutcome::Joined { origin: o, added: Some(_), .. } if *o == origin),
        "{outcome:?}"
    );
    let adds = client.add_calls.lock().unwrap();
    let handed = sharerr_torrent::Torrent::read_from_bytes(&adds[0].1).unwrap();
    assert_eq!(handed.announce_tiers().len(), 2);
}

/// An endpoint change rewrites the client's list with the friend's
/// tracker still after ours.
#[tokio::test]
async fn refreshing_a_joined_torrents_announce_keeps_the_friends_tracker() {
    let case = friend_case(b"pretend media bytes");
    let theirs = friends_torrent(&case.media);
    write_torrent_file(
        &torrent_file_path(&case.torrent_dir, &theirs.info_hash),
        &sharerr_torrent::rewrite_announce(&theirs.data, &case.announce).unwrap(),
    )
    .unwrap();
    let client = Arc::new(StubClient::default());
    let seeder = seeder(client.clone(), case.torrent_dir.clone());
    let moved = announce_at("http://moved.example/announce");
    let upstream = ["http://friend.example/announce/our-token".to_owned()];

    let refreshed = seeder
        .refresh_announce(&theirs.info_hash, &moved, &upstream)
        .await
        .unwrap();

    assert_eq!(refreshed, AnnounceRefresh::Updated);
    let set = client.set_trackers_calls.lock().unwrap();
    assert_eq!(
        set[0].1,
        vec![
            Url::parse("http://moved.example/announce").unwrap(),
            Url::parse("http://friend.example/announce/our-token").unwrap(),
        ]
    );
}

/// What an adopted torrent carries besides us: the client's export, less
/// every tier our cached copy or the current announce names.
#[tokio::test]
async fn an_adopted_torrents_own_trackers_are_recovered_from_its_export() {
    let case = friend_case(b"pretend media bytes");
    let theirs = friends_torrent(&case.media);
    let old_ours = announce_at("http://old.example/announce");
    write_torrent_file(
        &torrent_file_path(&case.torrent_dir, &theirs.info_hash),
        &sharerr_torrent::rewrite_announce(&theirs.data, &old_ours).unwrap(),
    )
    .unwrap();
    let mut exported = sharerr_torrent::Torrent::read_from_bytes(&theirs.data).unwrap();
    exported.announce_list = Some(vec![
        vec!["http://old.example/announce".to_owned()],
        vec!["http://friend.example/announce/our-token".to_owned()],
        vec!["http://sharerr.example/announce".to_owned()],
    ]);
    let client = Arc::new(StubClient {
        export_result: Some(exported.encode()),
        ..StubClient::default()
    });
    let seeder = seeder(client, case.torrent_dir.clone());

    assert_eq!(
        seeder
            .recover_upstream(&theirs.info_hash, &case.announce)
            .await
            .unwrap(),
        Some(vec!["http://friend.example/announce/our-token".to_owned()])
    );

    let cannot_export = seeder_without_export(case.torrent_dir.clone());
    assert_eq!(
        cannot_export
            .recover_upstream(&theirs.info_hash, &case.announce)
            .await
            .unwrap(),
        None
    );
}

fn seeder_without_export(torrent_dir: PathBuf) -> Seeder {
    seeder(Arc::new(StubClient::default()), torrent_dir)
}
