//! End-to-end reconciliation against a mock stack.
//!
//! Fully hermetic: a wiremock Sonarr, a *stateful* wiremock qBittorrent, synthetic
//! media on disk, and an in-memory database. The qBittorrent mock has to remember
//! what was added, because the property under test — running sync twice changes
//! nothing the second time — is invisible to a stateless mock.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::result_large_err)]

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use secrecy::SecretString;
use serde_json::{Value, json};
use sharerr_core::config::{PathMapping, SeedingConfig, ServiceConfig};
use sharerr_core::{Config, MediaSource, ShareState};
use sharerr_qbit::QbitClient;
use sharerr_store::Store;
use sharerr_testkit::library::{self, Library};
use sharerr_testkit::mock::{self, QBIT_API_KEY, multipart_field};
use sharerr_torrent::{AnnounceSet, TorrentFactory, TorrentRequest, TrackerProvider};
use url::Url;

use crate::test_support::vault_in;
use wiremock::matchers::{method, path as route};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use super::seed::Seeder;
use super::{SyncReport, Syncer};

/// The qbit-view prefix. Deliberately a third distinct path, so a bug that
/// conflates any two of the three views shows up here.
const QBIT_PREFIX: &str = "/downloads/tv";

// ------------------------------------------------------------------ fake qbit

/// What the fake qBittorrent remembers between calls.
#[derive(Debug, Default)]
struct QbitState {
    torrents: Vec<AddedTorrent>,
    removed: Vec<String>,
    add_calls: usize,
    /// Bodies of `torrents/addTrackers` calls, for the rotation assertions.
    trackers_added: Vec<String>,
    /// Bodies of `torrents/removeTrackers` calls.
    trackers_removed: Vec<String>,
    /// Bodies of `torrents/setUploadLimit` and `torrents/setShareLimits`
    /// calls, for the retroactive-limits assertions.
    limits_set: Vec<String>,
    /// Hashes `torrents/info` reports as `stoppedUP`.
    stopped: Vec<String>,
}

#[derive(Debug, Clone)]
struct AddedTorrent {
    hash: String,
    save_path: String,
    /// For a single-file torrent this is the file itself; for a multi-file one it
    /// is the root directory. Mirroring qBittorrent here matters, because
    /// existing-torrent detection takes a different path for each.
    content_path: String,
    /// Paths relative to `save_path`, as `torrents/files` reports them.
    files: Vec<String>,
    /// Everything the `torrents/add` form carried, for assertions.
    form: String,
    /// What `torrents/export` hands back for this torrent. Empty for one the
    /// fake has no bytes for, which the route answers as a 404 — the same
    /// shape a real qBittorrent gives for an unknown hash.
    data: Vec<u8>,
    /// What `torrents/info` reports for this torrent's achieved ratio and
    /// per-torrent limit. `ratio_limit: -2.0` is qBittorrent's own
    /// "use the global default" sentinel — the same default a freshly added
    /// torrent actually has — which `TorrentInfo::ratio_limit_reported` maps
    /// to `None`.
    ratio: f64,
    ratio_limit: f64,
    /// `torrents/info`'s `up_limit`, bytes/s; `-1` is qBittorrent's "no cap".
    up_limit: i64,
}

impl AddedTorrent {
    /// A torrent qBittorrent was already seeding before sharerr came along.
    fn preexisting(hash: &str, save_path: &str, files: &[&str]) -> Self {
        let content_path = match files {
            [single] => format!("{save_path}/{single}"),
            _ => save_path.to_owned(),
        };
        Self {
            hash: hash.to_owned(),
            save_path: save_path.to_owned(),
            content_path,
            files: files.iter().map(|f| (*f).to_owned()).collect(),
            form: String::new(),
            data: Vec::new(),
            ratio: 0.0,
            ratio_limit: -2.0,
            up_limit: -1,
        }
    }

    /// The same, for a torrent the fake can also *export*.
    ///
    /// The hash is read back out of `data` rather than invented, because
    /// adoption checks the two agree before caching the file — a fixture whose
    /// bytes describe some other torrent would be testing the check, not the
    /// path. What the bytes contain is still fiction: `files` and
    /// `content_path` are what detection reads, and they stay hand-written.
    fn preexisting_exportable(data: Vec<u8>, save_path: &str, files: &[&str]) -> Self {
        let hash = sharerr_torrent::Torrent::read_from_bytes(&data)
            .unwrap()
            .info_hash();
        Self {
            data,
            ..Self::preexisting(&hash, save_path, files)
        }
    }
}

/// A real `.torrent`, over a throwaway file, to stand in for one the operator
/// already had. Only its bytes and its infohash matter to the caller.
fn a_real_torrent(dir: &Path, name: &str) -> Vec<u8> {
    let path = dir.join(name);
    std::fs::write(&path, format!("pretend media bytes for {name}")).unwrap();
    TorrentFactory
        .create(&TorrentRequest {
            path: &path,
            announce: &AnnounceSet::single(Url::parse(FOREIGN_ANNOUNCE).unwrap()),
            media: None,
            private: true,
            hybrid: false,
        })
        .unwrap()
        .data
}

#[derive(Clone, Default)]
struct FakeQbit {
    state: Arc<Mutex<QbitState>>,
}

impl FakeQbit {
    async fn mount(&self, server: &MockServer) {
        let state = Arc::clone(&self.state);
        Mock::given(method("POST"))
            .and(route("/api/v2/torrents/add"))
            .respond_with(move |request: &Request| {
                let body = mock::body_text(request);
                let mut state = state.lock().unwrap();
                state.add_calls += 1;
                // The Seeder names the part `<info_hash>.torrent`, so the mock can
                // learn the identity of what it was handed without bencode parsing.
                let save_path = multipart_field(&body, "savepath").unwrap_or_default();
                state.torrents.push(AddedTorrent {
                    hash: form_field(&body, "filename=")
                        .and_then(|f| f.strip_suffix(".torrent").map(str::to_owned))
                        .unwrap_or_default(),
                    content_path: save_path.clone(),
                    save_path,
                    files: Vec::new(),
                    form: body,
                    // Nothing to export: sharerr keeps its own copy of every
                    // torrent it adds, so it never asks the client for one back.
                    data: Vec::new(),
                    ratio: 0.0,
                    ratio_limit: -2.0,
                    up_limit: -1,
                });
                ResponseTemplate::new(200).set_body_string("Ok.")
            })
            .mount(server)
            .await;

        let state = Arc::clone(&self.state);
        Mock::given(method("GET"))
            .and(route("/api/v2/torrents/info"))
            .respond_with(move |_: &Request| {
                let state = state.lock().unwrap();
                let torrents: Vec<Value> = state
                    .torrents
                    .iter()
                    .filter(|t| !state.removed.contains(&t.hash))
                    .map(|t| {
                        json!({
                            "hash": t.hash,
                            "name": t.hash,
                            "save_path": t.save_path,
                            "content_path": t.content_path,
                            "state": if state.stopped.contains(&t.hash) {
                                "stoppedUP"
                            } else {
                                "stalledUP"
                            },
                            "progress": 1.0,
                            "category": "sharerr",
                            "tags": "sharerr",
                            "ratio": t.ratio,
                            "ratio_limit": t.ratio_limit,
                            "up_limit": t.up_limit,
                        })
                    })
                    .collect();
                ResponseTemplate::new(200).set_body_json(Value::Array(torrents))
            })
            .mount(server)
            .await;

        let state = Arc::clone(&self.state);
        Mock::given(method("GET"))
            .and(route("/api/v2/torrents/files"))
            .respond_with(move |request: &Request| {
                let hash = request
                    .url
                    .query_pairs()
                    .find(|(k, _)| k == "hash")
                    .map_or_default(|(_, v)| v.into_owned());

                let state = state.lock().unwrap();
                let files: Vec<Value> = state
                    .torrents
                    .iter()
                    .find(|t| t.hash == hash)
                    .map_or_default(|t| {
                        t.files
                            .iter()
                            .enumerate()
                            .map(|(i, name)| {
                                json!({ "index": i, "name": name, "size": 1, "progress": 1.0 })
                            })
                            .collect()
                    });
                ResponseTemplate::new(200).set_body_json(Value::Array(files))
            })
            .mount(server)
            .await;

        let state = Arc::clone(&self.state);
        Mock::given(method("POST"))
            .and(route("/api/v2/torrents/delete"))
            .respond_with(move |request: &Request| {
                let body = mock::body_text(request);
                if let Some(hashes) = form_field(&body, "hashes=") {
                    state.lock().unwrap().removed.push(hashes.to_owned());
                }
                ResponseTemplate::new(200).set_body_string("Ok.")
            })
            .mount(server)
            .await;

        // The retroactive-limits surface: both endpoints record their body
        // and update what `torrents/info` reports next, so a pass after an
        // apply sees the new figures the way a real qBittorrent would.
        for endpoint in ["setUploadLimit", "setShareLimits"] {
            let state = Arc::clone(&self.state);
            Mock::given(method("POST"))
                .and(route(format!("/api/v2/torrents/{endpoint}")))
                .respond_with(move |request: &Request| {
                    let body = mock::body_text(request);
                    let mut state = state.lock().unwrap();
                    // Several torrents in one call, `|`-joined (form-encoded).
                    let hashes = form_field(&body, "hashes=")
                        .unwrap_or_default()
                        .replace("%7C", "|");
                    for hash in hashes.split('|') {
                        if let Some(t) = state.torrents.iter_mut().find(|t| t.hash == hash) {
                            if let Some(limit) = form_field(&body, "limit=") {
                                t.up_limit = limit.parse().unwrap_or(-1);
                            }
                            if let Some(ratio) = form_field(&body, "ratioLimit=") {
                                t.ratio_limit = ratio.parse().unwrap_or(-2.0);
                            }
                        }
                    }
                    state.limits_set.push(body);
                    ResponseTemplate::new(200).set_body_string("Ok.")
                })
                .mount(server)
                .await;
        }

        // The tracker-rotation surface: a torrent sharerr added reports the
        // harness's birth announce URL, so a rotated endpoint produces one add
        // and one remove per torrent.
        //
        // A pre-existing one reports somebody else's tracker instead, which is
        // the whole point of it being pre-existing — adoption has to notice
        // sharerr's own is missing and add it.
        let state = Arc::clone(&self.state);
        Mock::given(method("GET"))
            .and(route("/api/v2/torrents/trackers"))
            .respond_with(move |request: &Request| {
                let hash = request
                    .url
                    .query_pairs()
                    .find(|(k, _)| k == "hash")
                    .map_or_default(|(_, v)| v.into_owned());
                let state = state.lock().unwrap();
                let url = match state.torrents.iter().find(|t| t.hash == hash) {
                    Some(t) if !t.data.is_empty() => FOREIGN_ANNOUNCE,
                    _ => STUB_ANNOUNCE,
                };
                ResponseTemplate::new(200).set_body_json(json!([{ "url": url, "status": 2 }]))
            })
            .mount(server)
            .await;

        let state = Arc::clone(&self.state);
        Mock::given(method("POST"))
            .and(route("/api/v2/torrents/addTrackers"))
            .respond_with(move |request: &Request| {
                let body = mock::body_text(request);
                state.lock().unwrap().trackers_added.push(body);
                ResponseTemplate::new(200)
            })
            .mount(server)
            .await;

        let state = Arc::clone(&self.state);
        Mock::given(method("GET"))
            .and(route("/api/v2/torrents/export"))
            .respond_with(move |request: &Request| {
                let hash = request
                    .url
                    .query_pairs()
                    .find(|(k, _)| k == "hash")
                    .map_or_default(|(_, v)| v.into_owned());
                let state = state.lock().unwrap();
                match state.torrents.iter().find(|t| t.hash == hash) {
                    Some(t) if !t.data.is_empty() => {
                        ResponseTemplate::new(200).set_body_bytes(t.data.clone())
                    }
                    _ => ResponseTemplate::new(404),
                }
            })
            .mount(server)
            .await;

        let state = Arc::clone(&self.state);
        Mock::given(method("POST"))
            .and(route("/api/v2/torrents/removeTrackers"))
            .respond_with(move |request: &Request| {
                let body = mock::body_text(request);
                state.lock().unwrap().trackers_removed.push(body);
                ResponseTemplate::new(200)
            })
            .mount(server)
            .await;
    }

    /// What a subsequent `torrents/info` poll reports for this torrent's
    /// achieved ratio and per-torrent limit — simulating a pass where the
    /// client has since accumulated seeding progress.
    fn set_ratio(&self, hash: &str, ratio: f64, ratio_limit: f64) {
        let mut state = self.state.lock().unwrap();
        if let Some(torrent) = state.torrents.iter_mut().find(|t| t.hash == hash) {
            torrent.ratio = ratio;
            torrent.ratio_limit = ratio_limit;
        }
    }

    /// Someone stops this torrent in the client.
    fn stop(&self, hash: &str) {
        self.state.lock().unwrap().stopped.push(hash.to_owned());
    }

    /// Someone deletes this torrent in the client, behind sharerr's back, so
    /// a re-add under the same hash shows up again (unlike `removed`).
    fn vanish(&self, hash: &str) {
        self.state
            .lock()
            .unwrap()
            .torrents
            .retain(|t| t.hash != hash);
    }

    fn snapshot(&self) -> QbitSnapshot {
        let state = self.state.lock().unwrap();
        QbitSnapshot {
            live: state
                .torrents
                .iter()
                .filter(|t| !state.removed.contains(&t.hash))
                .cloned()
                .collect(),
            removed: state.removed.clone(),
            add_calls: state.add_calls,
            trackers_added: state.trackers_added.clone(),
            trackers_removed: state.trackers_removed.clone(),
            limits_set: state.limits_set.clone(),
        }
    }
}

struct QbitSnapshot {
    live: Vec<AddedTorrent>,
    removed: Vec<String>,
    add_calls: usize,
    trackers_added: Vec<String>,
    trackers_removed: Vec<String>,
    limits_set: Vec<String>,
}

/// Pull a `key=value` out of either a multipart header or a urlencoded body.
fn form_field<'a>(body: &'a str, key: &str) -> Option<&'a str> {
    let rest = body.split(key).nth(1)?;
    Some(
        rest.trim_start_matches('"')
            .split(['"', '\r', '\n', '&'])
            .next()
            .unwrap_or(""),
    )
}

// ------------------------------------------------------------------ harness

/// The announce URL every harness torrent is born with.
const STUB_ANNOUNCE: &str = "http://sharerr.example:9000/announce";

/// The tracker a torrent sharerr did not create announces to. Nothing sharerr
/// does may remove it.
const FOREIGN_ANNOUNCE: &str = "http://someone-elses-tracker.example/announce";

/// A tracker whose announce URL the test can move, standing in for a gluetun
/// endpoint rotation.
#[derive(Debug)]
struct StubTracker(Mutex<Url>);

impl Default for StubTracker {
    fn default() -> Self {
        Self(Mutex::new(Url::parse(STUB_ANNOUNCE).unwrap()))
    }
}

impl StubTracker {
    fn rotate(&self, url: &str) {
        *self.0.lock().unwrap() = Url::parse(url).unwrap();
    }
}

impl TrackerProvider for StubTracker {
    fn announce_set(&self) -> sharerr_torrent::Result<sharerr_torrent::AnnounceSet> {
        Ok(sharerr_torrent::AnnounceSet::single(
            self.0.lock().unwrap().clone(),
        ))
    }
}

struct Harness {
    syncer: Syncer,
    qbit: FakeQbit,
    library: Library,
    /// A handle on the syncer's tracker, so a test can rotate its endpoint.
    tracker: Arc<StubTracker>,
    _media: tempfile::TempDir,
    torrents: tempfile::TempDir,
    _sonarr: MockServer,
    _qbit_server: MockServer,
}

/// A seeder over `qbit` in the `sharerr` category and tag, with checking on
/// and no sidecar roots.
fn test_seeder(
    qbit: Arc<dyn sharerr_client::TorrentClient>,
    seeding: SeedingConfig,
    torrent_dir: PathBuf,
) -> Seeder {
    Seeder {
        client: qbit,
        category: "sharerr".to_owned(),
        tag: "sharerr".to_owned(),
        skip_checking: false,
        seeding,
        sidecar_roots: Vec::new(),
        torrent_dir,
        confirmed: Default::default(),
        friends_http: reqwest::Client::new(),
    }
}

/// Build a stack with Sonarr serving `series_json` (the library's own tagged
/// series when `None`) and the library on disk.
async fn harness(series_json: Option<Value>, seeding: SeedingConfig) -> Harness {
    crate::test_support::trace();
    let media = tempfile::tempdir().unwrap();
    let torrents = tempfile::tempdir().unwrap();
    let lib = library::tv_library(media.path()).unwrap();

    let sonarr_server = MockServer::start().await;
    let series_json = series_json.unwrap_or_else(library::series_json);
    for (path, body) in [
        (
            "/api/v3/system/status",
            library::system_status_json("Sonarr"),
        ),
        ("/api/v3/tag", library::tag_json()),
        ("/api/v3/series", series_json),
        ("/api/v3/episodefile", lib.episodefile_json()),
        ("/api/v3/episode", library::episode_json()),
    ] {
        mock::mount_json(&sonarr_server, path, body).await;
    }

    let qbit_server = MockServer::start().await;
    let qbit_mock = FakeQbit::default();
    qbit_mock.mount(&qbit_server).await;

    let sonarr = sharerr_arr::ArrClient::new(
        MediaSource::Sonarr,
        &mock::base_url(&sonarr_server),
        SecretString::from("test-key"),
    )
    .unwrap();

    // Typed as the trait object, because that is what the syncer holds now — the
    // concrete client is one implementation of it.
    let qbit: Arc<dyn sharerr_client::TorrentClient> = Arc::new(
        QbitClient::with_api_key(
            &mock::base_url(&qbit_server),
            SecretString::from(QBIT_API_KEY),
        )
        .unwrap(),
    );

    // The three views: Sonarr says /tv, sharerr sees the tempdir, qbit sees /downloads/tv.
    let config = Config {
        tag: "sharerr".to_owned(),
        sonarr: Some(ServiceConfig {
            url: mock::base_url(&sonarr_server),
        }),
        path_map: vec![PathMapping {
            arr: PathBuf::from(library::ARR_TV_PREFIX),
            sharerr: media.path().join("tv"),
            qbit: Some(PathBuf::from(QBIT_PREFIX)),
        }],
        seeding,
        ..Config::default()
    };

    let seeder = test_seeder(Arc::clone(&qbit), seeding, torrents.path().to_path_buf());

    let tracker = Arc::new(StubTracker::default());
    let syncer = Syncer::new(
        config,
        Store::open_in_memory().await.unwrap(),
        vec![Box::new(sonarr)],
        Arc::clone(&tracker) as Arc<dyn TrackerProvider>,
        seeder,
    );

    Harness {
        syncer,
        qbit: qbit_mock,
        library: lib,
        tracker,
        _media: media,
        torrents,
        _sonarr: sonarr_server,
        _qbit_server: qbit_server,
    }
}

impl Harness {
    /// A folder beside the library, inside the harness's temp dir, for files
    /// that stand in for media the operator keeps elsewhere.
    fn elsewhere(&self) -> PathBuf {
        let dir = self.library.root.join("elsewhere");
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A second syncer over the same store, client and tracker, with a
    /// different `[seeding]` — what a settings save produces in production,
    /// where `ServeState::invalidate` rebuilds the syncer from the new config.
    fn rebuilt_with_seeding(&self, seeding: SeedingConfig) -> Syncer {
        let config = Config {
            seeding,
            ..self.syncer.config.clone()
        };
        let sonarr = sharerr_arr::ArrClient::new(
            MediaSource::Sonarr,
            &mock::base_url(&self._sonarr),
            SecretString::from("test-key"),
        )
        .unwrap();
        let seeder = test_seeder(
            Arc::clone(&self.syncer.seeder.client),
            seeding,
            self.torrents.path().to_path_buf(),
        );
        Syncer::new(
            config,
            self.syncer.store().clone(),
            vec![Box::new(sonarr)],
            Arc::clone(&self.tracker) as Arc<dyn TrackerProvider>,
            seeder,
        )
    }
}

/// The default library: one tagged series with two files.
async fn tagged_harness() -> Harness {
    harness(None, SeedingConfig::default()).await
}

/// The default library, with a seeding goal configured — see
/// `an_add_carries_the_configured_seeding_goal`.
async fn tagged_harness_with_seeding(seeding: SeedingConfig) -> Harness {
    harness(None, seeding).await
}

/// The same library with the tag removed — what happens after an operator untags.
async fn untagged_harness() -> Harness {
    harness(
        Some(json!([
            { "id": library::SERIES_ID, "title": library::SERIES_TITLE, "tvdbId": library::SERIES_TVDB_ID, "tags": [1] },
        ])),
        SeedingConfig::default(),
    )
    .await
}

/// Every stored item keyed the way `withdraw_untagged` wants it.
async fn known(h: &Harness) -> HashMap<(MediaSource, i64), sharerr_core::SharedItem> {
    h.syncer
        .store()
        .all_items()
        .await
        .unwrap()
        .into_iter()
        .map(|i| (i.key(), i))
        .collect()
}

fn file_identity(path: &Path) -> (u64, std::time::SystemTime, u64) {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path).unwrap();
    (meta.ino(), meta.modified().unwrap(), meta.len())
}

// ------------------------------------------------------------------ tests

/// The gluetun rotation story, end to end through the sync loop: when the
/// advertised endpoint moves between passes, the next pass rewrites every cached
/// `.torrent` to the new announce URL and repoints the client's tracker lists —
/// without re-adding anything.
#[tokio::test]
async fn a_rotated_endpoint_rewrites_torrents_and_repoints_the_client() {
    let h = tagged_harness().await;
    h.syncer.run(false).await.unwrap();

    h.tracker.rotate("http://203.0.113.9:41234/announce");
    let report = h.syncer.run(false).await.unwrap();

    // Still a no-op as far as shares go: nothing added, nothing withdrawn.
    assert_eq!(report.unchanged, 2);
    assert_eq!(report.added, 0);
    let snapshot = h.qbit.snapshot();
    assert_eq!(snapshot.add_calls, 2, "rotation must not re-add torrents");

    // The client's tracker lists were repointed: new URL added, old removed.
    assert_eq!(snapshot.trackers_added.len(), 2);
    assert!(
        snapshot
            .trackers_added
            .iter()
            .all(|body| body.contains("203.0.113.9")),
        "{:?}",
        snapshot.trackers_added
    );
    assert_eq!(snapshot.trackers_removed.len(), 2);
    assert!(
        snapshot
            .trackers_removed
            .iter()
            .all(|body| body.contains("sharerr.example")),
        "{:?}",
        snapshot.trackers_removed
    );

    // And the cached .torrent files — what the feed serves a friend — carry the
    // new endpoint.
    let items = h.syncer.store().all_items().await.unwrap();
    for item in &items {
        let hash = item.info_hash.as_deref().unwrap();
        let path = sharerr_torrent::torrent_file_path(h.torrents.path(), hash);
        let data = std::fs::read(&path).unwrap();
        assert_eq!(
            sharerr_torrent::Torrent::read_from_bytes(&data)
                .unwrap()
                .announce
                .as_deref(),
            Some("http://203.0.113.9:41234/announce")
        );
    }

    // A third pass changes nothing: the files already match, so no tracker
    // calls are issued at all.
    h.syncer.run(false).await.unwrap();
    let settled = h.qbit.snapshot();
    assert_eq!(
        settled.trackers_added.len(),
        2,
        "rotation must be idempotent"
    );
}

/// The Unchanged fast path — an already-seeding item whose torrent is still
/// live — is what carries the achieved ratio into the store on every later
/// pass, not just the add.
#[tokio::test]
async fn the_unchanged_fast_path_records_the_reported_ratio() {
    let h = tagged_harness().await;
    h.syncer.run(false).await.unwrap();

    let items = h.syncer.store().all_items().await.unwrap();
    let item = items.first().expect("the default library shares something");
    assert_eq!(item.achieved_ratio, None, "nothing reported yet");
    let hash = item.info_hash.clone().expect("a seeding item has a hash");

    h.qbit.set_ratio(&hash, 1.85, 2.0);
    let report = h.syncer.run(false).await.unwrap();
    assert_eq!(report.unchanged, 2, "a second pass must still be a no-op");

    let updated = h
        .syncer
        .store()
        .get(item.source, item.file_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(updated.achieved_ratio, Some(1.85));
    assert_eq!(updated.ratio_limit_reported, Some(2.0));
}

#[tokio::test]
async fn a_first_sync_shares_every_tagged_file() {
    let h = tagged_harness().await;

    let report = h.syncer.run(false).await.unwrap();

    assert_eq!(
        report,
        SyncReport {
            discovered: 2,
            added: 2,
            reused: 0,
            unchanged: 0,
            unshared: 0,
            failed: 0,
            sources_failed: 0,
            library_unreadable: None,
            ..SyncReport::default()
        }
    );

    let snapshot = h.qbit.snapshot();
    assert_eq!(snapshot.live.len(), 2);
    assert_eq!(snapshot.add_calls, 2);

    let items = h.syncer.store().all_items().await.unwrap();
    assert_eq!(items.len(), 2);
    for item in &items {
        assert_eq!(item.state, ShareState::Seeding);
        assert!(
            item.info_hash.is_some(),
            "a seeding item must record its infohash"
        );
    }
}

/// The core property. A second pass must not create anything, and in particular
/// must not hand qBittorrent a second copy of every torrent.
#[tokio::test]
async fn running_sync_twice_changes_nothing_the_second_time() {
    let h = tagged_harness().await;

    let first = h.syncer.run(false).await.unwrap();
    let after_first = h.qbit.snapshot();

    let second = h.syncer.run(false).await.unwrap();
    let after_second = h.qbit.snapshot();

    assert_eq!(first.added, 2);
    assert_eq!(
        second,
        SyncReport {
            discovered: 2,
            added: 0,
            reused: 0,
            unchanged: 2,
            unshared: 0,
            failed: 0,
            sources_failed: 0,
            library_unreadable: None,
            // The stamps recorded on the first pass still match.
            ..SyncReport::default()
        }
    );

    assert_eq!(
        after_first.add_calls, after_second.add_calls,
        "the second run added torrents"
    );
    assert_eq!(after_second.live.len(), 2, "a duplicate torrent appeared");
    assert_eq!(
        h.syncer.store().all_items().await.unwrap().len(),
        2,
        "a duplicate row appeared"
    );
}

/// The proof that the "never move files" requirement holds: inode, mtime, and
/// length all unchanged across a full share.
#[tokio::test]
async fn sharing_never_touches_the_media_file() {
    let h = tagged_harness().await;

    let before: Vec<_> = h
        .library
        .files
        .iter()
        .map(|f| file_identity(&f.disk_path))
        .collect();
    h.syncer.run(false).await.unwrap();
    let after: Vec<_> = h
        .library
        .files
        .iter()
        .map(|f| file_identity(&f.disk_path))
        .collect();

    assert_eq!(
        before, after,
        "a media file was moved, rewritten, or replaced"
    );
}

/// The hashes of everything the first pass shared.
async fn shared_hashes(h: &Harness) -> Vec<String> {
    let mut hashes: Vec<String> = h
        .syncer
        .store()
        .all_items()
        .await
        .unwrap()
        .into_iter()
        .filter_map(|i| i.info_hash)
        .collect();
    hashes.sort();
    hashes
}

#[tokio::test]
async fn a_stopped_torrent_is_reported_and_left_stopped() {
    let h = tagged_harness().await;
    h.syncer.run(false).await.unwrap();
    let hashes = shared_hashes(&h).await;
    h.qbit.stop(&hashes[0]);

    let report = h.syncer.run(false).await.unwrap();
    assert_eq!(report.stopped.len(), 1, "{report:?}");
    assert_eq!(report.stopped[0].hash, hashes[0]);
    assert!(report.removed.is_empty() && report.changed.is_empty());
    assert_eq!(
        report.unchanged, 2,
        "a stopped torrent is still not re-added"
    );
}

#[tokio::test]
async fn a_torrent_removed_behind_sharerrs_back_is_reported_and_added_back() {
    let h = tagged_harness().await;
    h.syncer.run(false).await.unwrap();
    let hashes = shared_hashes(&h).await;
    h.qbit.vanish(&hashes[1]);

    let report = h.syncer.run(false).await.unwrap();
    assert_eq!(report.removed.len(), 1, "{report:?}");
    assert_eq!(report.removed[0].hash, hashes[1]);
    assert_eq!(report.added, 1, "the self-healing re-add still happens");

    let again = h.syncer.run(false).await.unwrap();
    assert!(again.removed.is_empty(), "{again:?}");
}

/// A rewrite in place keeps the path and the inode and moves the mtime.
#[tokio::test]
async fn a_file_changed_since_its_torrent_was_built_is_reported() {
    let h = tagged_harness().await;
    h.syncer.run(false).await.unwrap();

    let path = &h.library.files[0].disk_path;
    let later =
        std::fs::metadata(path).unwrap().modified().unwrap() + std::time::Duration::from_secs(60);
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(later)
        .unwrap();

    let report = h.syncer.run(false).await.unwrap();
    assert_eq!(report.changed.len(), 1, "{report:?}");
    assert_eq!(
        report.unchanged, 2,
        "a changed file is reported, not rebuilt"
    );
}

/// A row from before stamps were recorded gets one on the next pass, and
/// is not reported as changed for lacking one.
#[tokio::test]
async fn an_unstamped_row_is_stamped_rather_than_reported() {
    let h = tagged_harness().await;
    h.syncer.run(false).await.unwrap();
    let store = h.syncer.store();
    for item in store.all_items().await.unwrap() {
        store
            .set_file_stamp(item.source, item.file_id, None)
            .await
            .unwrap();
    }
    assert!(store.file_stamps().await.unwrap().is_empty());

    let report = h.syncer.run(false).await.unwrap();
    assert!(report.changed.is_empty(), "{report:?}");
    assert_eq!(store.file_stamps().await.unwrap().len(), 2);
}

/// A dry run leaves an unstamped row unstamped: it writes nothing.
#[tokio::test]
async fn a_dry_run_does_not_stamp_an_unstamped_row() {
    let h = tagged_harness().await;
    h.syncer.run(false).await.unwrap();
    let store = h.syncer.store();
    for item in store.all_items().await.unwrap() {
        store
            .set_file_stamp(item.source, item.file_id, None)
            .await
            .unwrap();
    }

    let report = h.syncer.run(true).await.unwrap();
    assert!(report.changed.is_empty(), "{report:?}");
    assert!(store.file_stamps().await.unwrap().is_empty());
}

/// Only an adopted torrent has trackers of its own to recover; one sharerr
/// built with no origin row keeps none, even when the client would export a
/// copy announcing elsewhere.
#[tokio::test]
async fn a_torrent_sharerr_built_records_no_recovered_trackers() {
    let h = tagged_harness().await;
    h.syncer.run(false).await.unwrap();
    let elsewhere = a_real_torrent(&h.elsewhere(), "elsewhere.mkv");
    for torrent in &mut h.qbit.state.lock().unwrap().torrents {
        torrent.data.clone_from(&elsewhere);
    }
    let store = h.syncer.store();
    let items = store.all_items().await.unwrap();
    for item in &items {
        store
            .set_item_origin(item.source, item.file_id, None)
            .await
            .unwrap();
    }

    h.syncer.run(false).await.unwrap();
    for item in &items {
        assert_eq!(
            store.item_origin(item.source, item.file_id).await.unwrap(),
            None,
            "{item:?}"
        );
    }
}

/// Automatic Torrent Management is what would relocate the file. It must be off on
/// every single add, and the save path must be the qbit view of where the file is.
#[tokio::test]
async fn every_add_disables_auto_torrent_management_and_seeds_in_place() {
    let h = tagged_harness().await;
    h.syncer.run(false).await.unwrap();

    for torrent in &h.qbit.snapshot().live {
        assert_eq!(
            multipart_field(&torrent.form, "autoTMM").as_deref(),
            Some("false"),
            "autoTMM was not disabled"
        );
        assert_eq!(
            torrent.save_path, "/downloads/tv/Lanternwick Hollow/Season 02",
            "savepath must be the qbit view of the existing directory"
        );
        assert_eq!(
            multipart_field(&torrent.form, "category").as_deref(),
            Some("sharerr")
        );
        assert_eq!(
            multipart_field(&torrent.form, "tags").as_deref(),
            Some("sharerr")
        );
    }
}

/// A configured seeding goal reaches the wire on every add — proving
/// `Config::seeding` → `Seeder` → `AddRequest` → qBittorrent's `torrents/add`
/// end to end, not just each hop in isolation.
#[tokio::test]
async fn an_add_carries_the_configured_seeding_goal() {
    let h = tagged_harness_with_seeding(SeedingConfig {
        upload_limit_kib: Some(500),
        ratio_limit: Some(2.0),
        ..SeedingConfig::default()
    })
    .await;
    h.syncer.run(false).await.unwrap();

    let live = h.qbit.snapshot().live;
    assert!(
        !live.is_empty(),
        "the tagged library must have shared something"
    );
    for torrent in &live {
        assert_eq!(
            multipart_field(&torrent.form, "upLimit").as_deref(),
            Some("512000"),
            "500 KiB/s converted to bytes/s"
        );
        assert_eq!(
            multipart_field(&torrent.form, "ratioLimit").as_deref(),
            Some("2")
        );
    }
}

/// The roadmap's "seeding limits that apply retroactively": a goal changed
/// after a torrent was added reaches it on the next pass of the rebuilt
/// syncer, exactly once, and a syncer whose goal the client already reports
/// sends nothing.
#[tokio::test]
async fn a_changed_seeding_goal_reaches_torrents_already_seeding_once() {
    let h = tagged_harness().await;
    h.syncer.run(false).await.unwrap();
    h.syncer.run(false).await.unwrap();
    assert!(
        h.qbit.snapshot().limits_set.is_empty(),
        "no goal configured and none reported: nothing to reconcile"
    );
    let seeding = h.qbit.snapshot().live.len();
    assert!(seeding > 0);

    // The operator sets a cap and a ratio; the syncer is rebuilt.
    let goal = SeedingConfig {
        upload_limit_kib: Some(250),
        ratio_limit: Some(1.5),
        ..SeedingConfig::default()
    };
    let changed = h.rebuilt_with_seeding(goal);
    changed.run(false).await.unwrap();

    let set = h.qbit.snapshot().limits_set;
    assert_eq!(
        set.len(),
        2,
        "one setUploadLimit and one setShareLimits for every seeding torrent at once: {set:?}"
    );
    assert!(
        set.iter().all(|b| b.matches("%7C").count() == seeding - 1),
        "each call names every seeding torrent: {set:?}"
    );
    assert!(
        set.iter().any(|b| b.contains("limit=256000")),
        "250 KiB/s converted to bytes/s: {set:?}"
    );
    assert!(set.iter().any(|b| b.contains("ratioLimit=1.5")), "{set:?}");
    for torrent in h.qbit.snapshot().live {
        assert_eq!(torrent.up_limit, 256_000);
        assert_eq!(torrent.ratio_limit, 1.5);
    }

    // The same syncer again: already applied, nothing more on the wire.
    changed.run(false).await.unwrap();
    assert_eq!(h.qbit.snapshot().limits_set.len(), 2);

    // A restart with the same goal: the client reports it, so nothing to do.
    h.rebuilt_with_seeding(goal).run(false).await.unwrap();
    assert_eq!(h.qbit.snapshot().limits_set.len(), 2);

    // What the store holds is the limit now in force, not the stale reading.
    for item in h.syncer.store().all_items().await.unwrap() {
        assert_eq!(item.ratio_limit_reported, Some(1.5), "{item:?}");
    }

    // Dropping the ratio from config is "no opinion", not "clear it": only
    // the changed cap goes out, and the ratio on the torrent stays.
    h.rebuilt_with_seeding(SeedingConfig {
        upload_limit_kib: Some(100),
        ratio_limit: None,
        ..SeedingConfig::default()
    })
    .run(false)
    .await
    .unwrap();
    let set = h.qbit.snapshot().limits_set;
    assert_eq!(
        set.len(),
        3,
        "one setUploadLimit for every torrent at once: {set:?}"
    );
    assert!(set.iter().any(|b| b.contains("limit=102400")), "{set:?}");
    for torrent in h.qbit.snapshot().live {
        assert_eq!(torrent.ratio_limit, 1.5, "left alone");
    }

    // And no goal at all never touches a torrent, whatever the client holds.
    h.rebuilt_with_seeding(SeedingConfig::default())
        .run(false)
        .await
        .unwrap();
    assert_eq!(h.qbit.snapshot().limits_set.len(), 3);
}

/// An adopted torrent carries the operator's own limits; a configured goal
/// must never be written over them.
#[tokio::test]
async fn a_seeding_goal_is_never_applied_to_an_adopted_torrent() {
    let h = tagged_harness().await;
    h.syncer.run(false).await.unwrap();

    // Restate both items as adopted rather than created — the same trick
    // `withdrawing_an_adopted_torrent_leaves_it_in_the_client` uses.
    for item in h.syncer.store().all_items().await.unwrap() {
        h.syncer
            .store()
            .set_seeding(
                item.source,
                item.file_id,
                item.info_hash.as_deref().unwrap(),
                item.announce_token_fp.as_deref(),
                false,
                None,
            )
            .await
            .unwrap();
    }

    h.rebuilt_with_seeding(SeedingConfig {
        upload_limit_kib: Some(250),
        ratio_limit: Some(1.5),
        ..SeedingConfig::default()
    })
    .run(false)
    .await
    .unwrap();

    assert!(
        h.qbit.snapshot().limits_set.is_empty(),
        "adopted torrents keep the operator's limits"
    );
}

#[tokio::test]
async fn release_titles_come_from_the_scene_name_when_there_is_one() {
    let h = tagged_harness().await;
    h.syncer.run(false).await.unwrap();

    let items = h.syncer.store().all_items().await.unwrap();
    let with_scene = items.iter().find(|i| i.file_id == 501).unwrap();
    let without_scene = items.iter().find(|i| i.file_id == 502).unwrap();

    assert_eq!(
        with_scene.release_title,
        h.library.file(501).scene_name.as_deref().unwrap(),
        "a recorded scene name is the best possible title and must win"
    );
    // No scene name, and `lanternwick.s02e02` does not parse to a series title, so
    // it is synthesised rather than published as-is. The quality tokens are the
    // fallback guess: the fixtures are seeded pseudo-random bytes with a `.mkv`
    // suffix, so the probe rejects them as containers and there is no real
    // resolution or codec to fold in.
    assert_eq!(
        without_scene.release_title,
        "Lanternwick.Hollow.S02E02.1080p.WEB-DL.x264-SHARERR"
    );
}

#[tokio::test]
async fn untagging_withdraws_the_share_but_never_the_file() {
    let h = tagged_harness().await;
    h.syncer.run(false).await.unwrap();
    let identities: Vec<_> = h
        .library
        .files
        .iter()
        .map(|f| file_identity(&f.disk_path))
        .collect();

    // Rebuild the stack with the tag removed, reusing the same media directory is
    // not possible across harnesses, so assert on the second harness's own files.
    let h2 = untagged_harness().await;
    let first = h2.syncer.run(false).await.unwrap();
    assert_eq!(first.discovered, 0, "nothing carries the tag any more");

    // And on the original: files are still exactly where they were.
    let after: Vec<_> = h
        .library
        .files
        .iter()
        .map(|f| file_identity(&f.disk_path))
        .collect();
    assert_eq!(identities, after);
}

/// The real withdrawal path: share, then have discovery come back empty.
#[tokio::test]
async fn an_item_that_loses_its_tag_is_unshared_and_its_torrent_removed() {
    let h = tagged_harness().await;
    h.syncer.run(false).await.unwrap();
    let hashes: Vec<String> = h
        .qbit
        .snapshot()
        .live
        .iter()
        .map(|t| t.hash.clone())
        .collect();
    assert_eq!(hashes.len(), 2);

    // Point the same syncer at a Sonarr that no longer reports the tag by swapping
    // the series response. Simpler: drive `withdraw_untagged` through a run where
    // discovery returns nothing, which is what untagging looks like from here.
    let known = known(&h).await;
    let removed = h
        .syncer
        // Sonarr answered and reported nothing tagged, so its items may be withdrawn.
        .withdraw_untagged(
            &known,
            &Default::default(),
            &HashSet::from([MediaSource::Sonarr]),
            false,
        )
        .await;

    assert_eq!(removed, 2);
    let snapshot = h.qbit.snapshot();
    assert_eq!(
        snapshot.removed.len(),
        2,
        "both torrents should have been removed"
    );
    assert!(snapshot.live.is_empty());

    for item in h.syncer.store().all_items().await.unwrap() {
        assert_eq!(item.state, ShareState::Unshared);
    }

    // The files are untouched, which is the entire point.
    for file in &h.library.files {
        assert!(
            file.disk_path.exists(),
            "{} was deleted",
            file.disk_path.display()
        );
    }
}

/// The manual "unshare one file" action — same effect the tag-diff path
/// above gives an item whose tag disappeared, but callable directly for one
/// item an operator chose, without waiting for the source to stop reporting
/// its tag first.
#[tokio::test]
async fn unshare_one_removes_the_torrent_and_marks_unshared() {
    let h = tagged_harness().await;
    h.syncer.run(false).await.unwrap();

    let known = known(&h).await;
    let item = known.values().next().expect("one item was shared");
    let hash = item.info_hash.clone().expect("it has a torrent");

    h.syncer.unshare_one(item).await.unwrap();

    let snapshot = h.qbit.snapshot();
    assert!(snapshot.removed.contains(&hash));

    let got = h
        .syncer
        .store()
        .get(item.source, item.file_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got.state, ShareState::Unshared);

    for file in &h.library.files {
        assert!(
            file.disk_path.exists(),
            "{} was deleted",
            file.disk_path.display()
        );
    }
}

/// The manual "force rebuild" action: the old torrent is removed and the
/// row's identity cleared, so the very next pass — triggered immediately by
/// the real web handler, run manually here — treats the file as freshly
/// discovered and rebuilds it, never moving or rewriting the file itself.
#[tokio::test]
async fn prepare_rebuild_forces_a_fresh_torrent_on_the_next_pass() {
    let h = tagged_harness().await;
    h.syncer.run(false).await.unwrap();

    let known_before = known(&h).await;
    let item = known_before.values().next().expect("one item was shared");
    let old_hash = item.info_hash.clone().expect("it has a torrent");
    let identities_before: Vec<_> = h
        .library
        .files
        .iter()
        .map(|f| file_identity(&f.disk_path))
        .collect();

    h.syncer.prepare_rebuild(item).await.unwrap();

    let cleared = h
        .syncer
        .store()
        .get(item.source, item.file_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cleared.state, ShareState::Pending);
    assert_eq!(cleared.info_hash, None);

    let snapshot = h.qbit.snapshot();
    assert!(snapshot.removed.contains(&old_hash));

    h.syncer.run(false).await.unwrap();

    let after = h
        .syncer
        .store()
        .get(item.source, item.file_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.state, ShareState::Seeding);
    assert!(after.info_hash.is_some(), "a fresh torrent was built");

    let identities_after: Vec<_> = h
        .library
        .files
        .iter()
        .map(|f| file_identity(&f.disk_path))
        .collect();
    assert_eq!(
        identities_before, identities_after,
        "the file itself must never move or change"
    );
}

/// Withdrawal is not only for a `Seeding` item: one that never got that far —
/// stuck `Failed` because its file could not be found — must still be cleared
/// out once its tag is gone, or a stale error keeps haunting the Items page
/// for a file the operator has already untagged. It has no info hash to remove
/// from the client, which is the `(None, _)` arm right beside the `Seeding`
/// removal branch.
#[tokio::test]
async fn a_failed_items_tag_removal_still_unshares_it() {
    let h = tagged_harness().await;
    std::fs::remove_file(&h.library.file(501).disk_path).unwrap();
    let report = h.syncer.run(false).await.unwrap();
    assert_eq!(report.failed, 1, "setup: one item must be stuck Failed");

    let known = known(&h).await;
    let failed_key = known
        .iter()
        .find(|(_, item)| item.state == ShareState::Failed)
        .map(|(key, _)| *key)
        .expect("setup: a Failed item must be recorded");

    // The whole source lost its tag, same as `an_item_that_loses_its_tag_...`
    // below — both its items (one Seeding, one Failed) are eligible, but only
    // the Failed one's `(None, _)` arm is new coverage here.
    let removed = h
        .syncer
        .withdraw_untagged(
            &known,
            &Default::default(),
            &HashSet::from([failed_key.0]),
            false,
        )
        .await;

    assert_eq!(removed, 2);
    let item = h
        .syncer
        .store()
        .all_items()
        .await
        .unwrap()
        .into_iter()
        .find(|i| i.key() == failed_key)
        .expect("the item must still be recorded");
    assert_eq!(item.state, ShareState::Unshared);
}

/// A torrent sharerr only *adopted* is left running when the item is withdrawn.
///
/// `Seeder::seed` reuses whatever already covers a file instead of adding a
/// duplicate, so an item can be Seeding under the operator's own torrent.
/// Removing that on withdrawal would stop a swarm sharerr never started —
/// the same class of mistake as deleting the media.
#[tokio::test]
async fn withdrawing_an_adopted_torrent_leaves_it_in_the_client() {
    let h = tagged_harness().await;
    h.syncer.run(false).await.unwrap();

    // Restate both items as adopted rather than created, which is what
    // `set_seeding` records when `seed` takes its reuse branch.
    for item in h.syncer.store().all_items().await.unwrap() {
        h.syncer
            .store()
            .set_seeding(
                item.source,
                item.file_id,
                item.info_hash.as_deref().unwrap(),
                item.announce_token_fp.as_deref(),
                false,
                None,
            )
            .await
            .unwrap();
    }

    // Re-read, so the map carries the flag just written — the withdrawal reads
    // it off these rows.
    let known = known(&h).await;
    assert!(known.values().all(|i| !i.created_by_sharerr));

    let removed = h
        .syncer
        .withdraw_untagged(
            &known,
            &Default::default(),
            &HashSet::from([MediaSource::Sonarr]),
            false,
        )
        .await;

    assert_eq!(removed, 2, "both shares are still withdrawn");
    assert!(
        h.qbit.snapshot().removed.is_empty(),
        "an adopted torrent must not be removed from the client"
    );
    assert_eq!(
        h.qbit.snapshot().live.len(),
        2,
        "and it must still be there, seeding"
    );
    for item in h.syncer.store().all_items().await.unwrap() {
        assert_eq!(item.state, ShareState::Unshared);
    }
}

/// The withdrawal side of a dry run: it must report what it *would* unshare
/// without touching qBittorrent or the store — the counterpart to
/// `an_item_that_loses_its_tag_is_unshared_and_its_torrent_removed`, which
/// covers the same call with `dry_run: false`.
#[tokio::test]
async fn withdraw_untagged_dry_run_counts_without_removing_anything() {
    let h = tagged_harness().await;
    h.syncer.run(false).await.unwrap();

    let known = known(&h).await;
    let removed = h
        .syncer
        .withdraw_untagged(
            &known,
            &Default::default(),
            &HashSet::from([MediaSource::Sonarr]),
            true,
        )
        .await;

    assert_eq!(removed, 2, "a dry run still reports what it would unshare");
    assert!(
        h.qbit.snapshot().removed.is_empty(),
        "a dry run must not remove any torrent"
    );
    for item in h.syncer.store().all_items().await.unwrap() {
        assert_eq!(
            item.state,
            ShareState::Seeding,
            "a dry run must not write the store"
        );
    }
}

#[tokio::test]
async fn a_dry_run_reports_without_writing_anything() {
    let h = tagged_harness().await;

    let report = h.syncer.run(true).await.unwrap();

    assert_eq!(report.discovered, 2);
    assert_eq!(report.added, 2, "a dry run reports what it would add");
    assert_eq!(
        h.qbit.snapshot().add_calls,
        0,
        "a dry run must not touch qBittorrent"
    );
    assert!(
        h.syncer.store().all_items().await.unwrap().is_empty(),
        "a dry run must not write rows"
    );
    assert!(
        h.syncer.store().recent_runs(10).await.unwrap().is_empty(),
        "not even a run record"
    );
}

/// A file the *arr app reports but sharerr cannot see is the single most common
/// real-world failure. It must fail that one item, with a reason, and share the rest.
#[tokio::test]
async fn a_missing_file_fails_only_its_own_item() {
    let h = tagged_harness().await;
    std::fs::remove_file(&h.library.file(501).disk_path).unwrap();

    let report = h.syncer.run(false).await.unwrap();

    assert_eq!(report.discovered, 2);
    assert_eq!(report.failed, 1);
    assert_eq!(report.added, 1, "the healthy file must still be shared");

    let items = h.syncer.store().all_items().await.unwrap();
    let failed = items.iter().find(|i| i.file_id == 501).unwrap();
    assert_eq!(failed.state, ShareState::Failed);
    let reason = failed.last_error.as_deref().unwrap_or_default();
    assert!(
        reason.contains("path_map"),
        "the reason should point at the likely fix: {reason}"
    );
}

/// The specific way `resolve_for` can fail that a missing *file* cannot: a
/// path the *arr app reported that is not absolute at all, e.g. a Windows
/// `C:\tv\…` path from Sonarr, which `Path::is_absolute()` rejects on Linux.
/// This must still leave a row behind for the caller's `Failed` state to
/// attach a reason to — before the fix, the error propagated out of `share`
/// before the "record before anything can fail" upsert ever ran.
#[tokio::test]
async fn a_path_that_cannot_be_resolved_still_leaves_a_row_to_fail() {
    let h = tagged_harness().await;
    let announce = sharerr_torrent::AnnounceSet::single(
        Url::parse("http://tracker.example/announce").unwrap(),
    );
    let item = sharerr_core::Discovered {
        source: MediaSource::Sonarr,
        source_id: 99,
        file_id: 999,
        spec: sharerr_core::MediaSpec::Episode {
            series_title: "Windowsy Show".to_owned(),
            season: 1,
            episode: 1,
        },
        arr_path: PathBuf::from(r"C:\tv\Windowsy Show\ep.mkv"),
        size: 1024,
        ids: sharerr_core::ExternalIds::default(),
        media: None,
        scene_name: None,
        original_path: None,
        scene: None,
    };

    let result = h
        .syncer
        .share(
            &item,
            &super::PassContext {
                announce: &announce,
                token_fp: None,
                live: &HashMap::new(),
                torrents: &[],
                origins: &HashMap::new(),
                limits_applied: &std::collections::HashSet::new(),
                dry_run: false,
            },
            None,
        )
        .await;
    let Err(err) = result else {
        panic!("an unresolvable path must fail");
    };
    assert!(format!("{err:#}").contains("resolving"), "{err:#}");

    let stored = h
        .syncer
        .store()
        .get(MediaSource::Sonarr, 999)
        .await
        .unwrap();
    assert!(
        stored.is_some(),
        "a row must exist for the run summary's Failed state to attach to"
    );
}

/// Self-healing: a torrent removed behind sharerr's back is re-added, rather than
/// the row sitting at Seeding forever while nothing seeds.
#[tokio::test]
async fn a_torrent_removed_outside_sharerr_is_restored() {
    let h = tagged_harness().await;
    h.syncer.run(false).await.unwrap();

    {
        let mut state = h.qbit.state.lock().unwrap();
        let hash = state.torrents[0].hash.clone();
        state.removed.push(hash);
    }

    let report = h.syncer.run(false).await.unwrap();
    assert_eq!(report.unchanged, 1);
    assert_eq!(
        report.added, 1,
        "the missing torrent should have been re-added"
    );
}

#[tokio::test]
async fn a_pre_existing_torrent_is_reused_rather_than_duplicated() {
    let h = tagged_harness().await;

    // A single-file torrent already seeding one of the files. Detection should
    // catch this on the cheap pass, straight from `content_path`.
    let theirs = a_real_torrent(&h.elsewhere(), "theirs.mkv");
    let their_hash = sharerr_torrent::Torrent::read_from_bytes(&theirs)
        .unwrap()
        .info_hash();
    {
        let mut state = h.qbit.state.lock().unwrap();
        state.torrents.push(AddedTorrent::preexisting_exportable(
            theirs,
            &format!("{QBIT_PREFIX}/Lanternwick Hollow/Season 02"),
            &["lanternwick.s02e01.mkv"],
        ));
    }

    let report = h.syncer.run(false).await.unwrap();

    assert_eq!(report.discovered, 2);
    assert_eq!(
        report.reused, 1,
        "the already-seeding file should reuse its torrent"
    );
    assert_eq!(report.added, 1);
    assert_eq!(
        h.qbit.snapshot().add_calls,
        1,
        "only the uncovered file should be added"
    );

    let items = h.syncer.store().all_items().await.unwrap();
    let reused = items.iter().find(|i| i.file_id == 501).unwrap();
    assert_eq!(
        reused.info_hash.as_deref(),
        Some(their_hash.as_str()),
        "the existing torrent's infohash should have been adopted"
    );
    assert!(
        !reused.created_by_sharerr,
        "sharerr did not add this torrent, and must not remove it on withdrawal"
    );

    // Adoption's two halves, which reusing the torrent alone did not do:
    // sharerr's tracker is in the client's list, additively, and the feed has
    // a .torrent to serve under that infohash.
    let snapshot = h.qbit.snapshot();
    assert!(
        snapshot
            .trackers_added
            .iter()
            .any(|body| body.contains(&their_hash)),
        "sharerr's tracker should have been added to the adopted torrent: {:?}",
        snapshot.trackers_added
    );
    assert!(
        snapshot.trackers_removed.is_empty(),
        "an adopted torrent's own trackers must be left alone: {:?}",
        snapshot.trackers_removed
    );
    let cached = sharerr_torrent::torrent_file_path(h.torrents.path(), &their_hash);
    assert!(
        cached.exists(),
        "{} should hold the adopted torrent for the feed to serve",
        cached.display()
    );
    assert_eq!(
        sharerr_torrent::Torrent::read_from_bytes(&std::fs::read(&cached).unwrap())
            .unwrap()
            .announce
            .as_deref(),
        Some(STUB_ANNOUNCE),
        "the cached copy must announce to sharerr, not to whoever built it"
    );
}

/// An adopted torrent keeps the trackers it came with when sharerr's endpoint
/// moves: they are recorded at adoption, and kept after sharerr's own when the
/// client's list is rewritten.
#[tokio::test]
async fn an_adopted_torrent_keeps_its_own_trackers_through_an_endpoint_change() {
    let h = tagged_harness().await;
    let their_hash = adopt_one(&h);
    h.syncer.run(false).await.unwrap();
    assert_eq!(
        h.syncer
            .store()
            .item_origin(MediaSource::Sonarr, 501)
            .await
            .unwrap(),
        Some(sharerr_store::ItemOrigin {
            peer_id: None,
            upstream: vec![FOREIGN_ANNOUNCE.to_owned()],
        })
    );

    h.tracker.rotate("http://203.0.113.9:41234/announce");
    h.syncer.run(false).await.unwrap();

    assert_kept_their_tracker(&h, &their_hash);
}

/// A torrent adopted before its trackers were recorded has them read back from
/// the client once, so the same endpoint change keeps them too.
#[tokio::test]
async fn an_adoption_from_before_trackers_were_recorded_recovers_them() {
    let h = tagged_harness().await;
    let their_hash = adopt_one(&h);
    h.syncer.run(false).await.unwrap();
    h.syncer
        .store()
        .set_item_origin(MediaSource::Sonarr, 501, None)
        .await
        .unwrap();

    h.tracker.rotate("http://203.0.113.9:41234/announce");
    h.syncer.run(false).await.unwrap();

    assert_kept_their_tracker(&h, &their_hash);
    assert_eq!(
        h.syncer
            .store()
            .item_origin(MediaSource::Sonarr, 501)
            .await
            .unwrap()
            .map(|origin| origin.upstream),
        Some(vec![FOREIGN_ANNOUNCE.to_owned()]),
        "recovered once, then read from the store"
    );
}

/// Give the client an exportable torrent of its own over file 501, announcing
/// to [`FOREIGN_ANNOUNCE`], and return its hash.
fn adopt_one(h: &Harness) -> String {
    let theirs = a_real_torrent(&h.elsewhere(), "theirs.mkv");
    let hash = sharerr_torrent::Torrent::read_from_bytes(&theirs)
        .unwrap()
        .info_hash();
    h.qbit
        .state
        .lock()
        .unwrap()
        .torrents
        .push(AddedTorrent::preexisting_exportable(
            theirs,
            &format!("{QBIT_PREFIX}/Lanternwick Hollow/Season 02"),
            &["lanternwick.s02e01.mkv"],
        ));
    hash
}

fn assert_kept_their_tracker(h: &Harness, their_hash: &str) {
    let snapshot = h.qbit.snapshot();
    assert!(
        snapshot
            .trackers_added
            .iter()
            .any(|body| body.contains(their_hash) && body.contains("203.0.113.9")),
        "the new endpoint reaches the adopted torrent: {:?}",
        snapshot.trackers_added
    );
    assert!(
        !snapshot
            .trackers_removed
            .iter()
            .any(|body| body.contains("someone-elses-tracker")),
        "the adopted torrent's own tracker must survive: {:?}",
        snapshot.trackers_removed
    );
}

/// The expensive detection path: a season-pack torrent whose `content_path` is a
/// directory, so the file list has to be consulted.
#[tokio::test]
async fn a_file_inside_a_pre_existing_season_pack_is_detected() {
    let h = tagged_harness().await;

    {
        let mut state = h.qbit.state.lock().unwrap();
        state.torrents.push(AddedTorrent::preexisting_exportable(
            a_real_torrent(&h.elsewhere(), "season-pack.mkv"),
            QBIT_PREFIX,
            &[
                "Lanternwick Hollow/Season 02/lanternwick.s02e01.mkv",
                "Lanternwick Hollow/Season 02/lanternwick.s02e02.mkv",
            ],
        ));
    }

    let report = h.syncer.run(false).await.unwrap();

    assert_eq!(
        report.reused, 2,
        "both files are already covered by the season pack"
    );
    assert_eq!(report.added, 0);
    assert_eq!(
        h.qbit.snapshot().add_calls,
        0,
        "nothing should have been added"
    );
}

// ------------------------------------------------- directory libraries

/// Give the harness a `[[library]]` directory of movies alongside its Sonarr.
fn with_movie_library(h: &mut Harness) -> tempfile::TempDir {
    use sharerr_core::config::{LibraryConfig, LibraryKind};

    let extras = tempfile::tempdir().unwrap();
    sharerr_testkit::media::write_media_file(
        &extras.path().join("The.Gilded.Ferry.2019.mkv"),
        4096,
        77,
    )
    .unwrap();

    h.syncer
        .sources
        .push(Box::new(crate::library::DirectoryScanner::new(vec![
            LibraryConfig {
                path: extras.path().to_path_buf(),
                kind: LibraryKind::Movie,
            },
        ])));
    extras
}

/// A source that answers with one file for one friend, and then nothing.
struct OneFriendsFile {
    item: sharerr_core::Discovered,
    audience: HashMap<i64, Vec<String>>,
}

#[async_trait]
impl super::LibrarySource for OneFriendsFile {
    fn kind(&self) -> MediaSource {
        self.item.source
    }

    async fn discover(&self, _tag: &str) -> anyhow::Result<super::SourceScan> {
        Ok(super::SourceScan {
            items: vec![self.item.clone()],
            complete: true,
            audience: self.audience.clone(),
        })
    }
}

/// An item for one friend must never reach the feed as an item for everyone, so
/// who it is for is on record once the pass that shares it has run, and a dry run
/// records nothing.
#[tokio::test]
async fn a_sync_pass_records_who_a_friends_item_is_for() {
    let mut h = tagged_harness().await;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("Gilded.Ferry.2019.mkv");
    std::fs::write(&file, vec![7u8; 1024]).unwrap();
    let directory = sharerr_core::Discovered {
        source: MediaSource::Directory,
        source_id: 1,
        file_id: 777,
        spec: sharerr_core::MediaSpec::Movie {
            title: "Gilded Ferry".to_owned(),
            year: Some(2019),
        },
        arr_path: file,
        size: 1024,
        ids: sharerr_core::ExternalIds::default(),
        media: None,
        scene_name: None,
        original_path: None,
        scene: None,
    };
    let key = (directory.source, directory.file_id);
    h.syncer.sources.push(Box::new(OneFriendsFile {
        audience: HashMap::from([(directory.file_id, vec!["sam".to_owned()])]),
        item: directory,
    }));

    h.syncer.run(true).await.unwrap();
    assert!(h.syncer.store.audiences().await.unwrap().is_empty());

    h.syncer.run(false).await.unwrap();
    let audiences = h.syncer.store.audiences().await.unwrap();
    assert_eq!(audiences.get(&key).unwrap(), &vec!["sam".to_owned()]);

    let everyone = h
        .syncer
        .store
        .seeding_items_for(
            sharerr_store::PeerScope::All,
            &sharerr_store::PeerLimits::default(),
        )
        .await
        .unwrap();
    assert!(everyone.iter().all(|item| item.key() != key));
}

/// Sidecars are opt-in, and only for the libraries that have subtitles at all.
#[test]
fn sidecar_roots_are_the_video_libraries_once_opted_in() {
    use sharerr_core::config::{LibraryConfig, LibraryKind};

    let library = |path: &str, kind| LibraryConfig {
        path: PathBuf::from(path),
        kind,
    };
    let mut config = Config {
        library: vec![
            library("/tv", LibraryKind::Tv),
            library("/films", LibraryKind::Movie),
            library("/music", LibraryKind::Music),
            library("/books", LibraryKind::Book),
        ],
        ..Config::default()
    };
    assert!(super::sidecar_roots(&config).is_empty(), "off by default");

    config.seeding.sidecars = true;
    assert_eq!(
        super::sidecar_roots(&config),
        vec![PathBuf::from("/tv"), PathBuf::from("/films")]
    );
}

/// The zero-dependency source: a plain directory shares alongside a Sonarr,
/// idempotently, and its filename becomes the release title.
#[tokio::test]
async fn a_directory_library_shares_alongside_sonarr() {
    let mut h = tagged_harness().await;
    let _extras = with_movie_library(&mut h);

    let report = h.syncer.run(false).await.unwrap();
    assert_eq!(
        report.discovered, 3,
        "two episodes plus the directory movie"
    );
    assert_eq!(report.added, 3);
    assert_eq!(report.sources_failed, 0);

    let items = h.syncer.store().all_items().await.unwrap();
    let movie = items
        .iter()
        .find(|i| i.source == MediaSource::Directory)
        .expect("the directory item should be recorded");
    assert_eq!(movie.state, ShareState::Seeding);
    assert_eq!(
        movie.release_title, "The.Gilded.Ferry.2019",
        "a parseable filename is its own release title"
    );
    assert_eq!(movie.ids, sharerr_core::ExternalIds::default());

    let second = h.syncer.run(false).await.unwrap();
    assert_eq!(second.added, 0, "a repeat run must change nothing");
    assert_eq!(second.unchanged, 3);
}

/// Deleting a file from the directory is the tag being removed: the torrent is
/// withdrawn and nothing on disk is touched.
#[tokio::test]
async fn a_file_removed_from_the_directory_is_withdrawn() {
    let mut h = tagged_harness().await;
    let extras = with_movie_library(&mut h);
    // A second file, so removing the first leaves a mounted, non-empty root —
    // an *emptied* root is the failed-mount signature and refuses to scan.
    sharerr_testkit::media::write_media_file(
        &extras.path().join("Bramble.Gate.2022.mkv"),
        4096,
        78,
    )
    .unwrap();
    h.syncer.run(false).await.unwrap();

    std::fs::remove_file(extras.path().join("The.Gilded.Ferry.2019.mkv")).unwrap();
    let report = h.syncer.run(false).await.unwrap();

    assert_eq!(report.unshared, 1, "the vanished file must be withdrawn");
    assert_eq!(
        h.qbit.snapshot().removed.len(),
        1,
        "its torrent should have been removed"
    );
}

/// An emptied root is indistinguishable from a bind mount that has not come
/// up: the source fails and the shares survive to the next pass, instead of
/// every directory torrent being torn down in one sweep.
#[tokio::test]
async fn an_emptied_library_root_never_causes_withdrawals() {
    let mut h = tagged_harness().await;
    let extras = with_movie_library(&mut h);
    h.syncer.run(false).await.unwrap();

    std::fs::remove_file(extras.path().join("The.Gilded.Ferry.2019.mkv")).unwrap();
    let report = h.syncer.run(false).await.unwrap();

    assert_eq!(report.sources_failed, 1);
    assert_eq!(report.unshared, 0, "an empty root must not withdraw");
    assert!(h.qbit.snapshot().removed.is_empty());
    let movie_state = h
        .syncer
        .store()
        .all_items()
        .await
        .unwrap()
        .into_iter()
        .find(|i| i.source == MediaSource::Directory)
        .unwrap()
        .state;
    assert_eq!(
        movie_state,
        ShareState::Seeding,
        "the item must be untouched"
    );
}

/// A `[[path_map]]` rule is written for an *arr app's view of the library. One
/// whose prefix happens to match a `[[library]]` path on disk must not rewrite
/// the directory item's path — it is already the sharerr view.
#[tokio::test]
async fn a_path_map_rule_never_rewrites_a_directory_item() {
    let mut h = tagged_harness().await;
    let extras = with_movie_library(&mut h);
    h.syncer.resolver = sharerr_core::paths::PathResolver::new(vec![
        // Correct for some *arr app, catastrophic if applied to the directory.
        PathMapping {
            arr: extras.path().to_path_buf(),
            sharerr: PathBuf::from("/nonexistent"),
            qbit: None,
        },
        // The harness's own Sonarr mapping, unchanged.
        PathMapping {
            arr: PathBuf::from(library::ARR_TV_PREFIX),
            sharerr: h._media.path().join("tv"),
            qbit: Some(PathBuf::from(QBIT_PREFIX)),
        },
    ]);

    let report = h.syncer.run(false).await.unwrap();
    assert_eq!(
        report.failed, 0,
        "the directory item must resolve to itself"
    );
    assert_eq!(report.added, 3);
}

/// One unreadable subdirectory must not stop the readable files from sharing —
/// and must not read as "everything in it was deleted" either.
#[tokio::test]
#[cfg(unix)]
async fn an_incomplete_directory_scan_shares_but_never_withdraws() {
    use std::os::unix::fs::PermissionsExt;

    let mut h = tagged_harness().await;
    let extras = with_movie_library(&mut h);
    sharerr_testkit::media::write_media_file(
        &extras.path().join("deep/Bramble.Gate.2022.mkv"),
        4096,
        78,
    )
    .unwrap();
    h.syncer.run(false).await.unwrap();

    let locked = extras.path().join("deep");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let report = h.syncer.run(false).await;
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    let report = report.unwrap();

    assert_eq!(report.sources_failed, 0, "an incomplete scan still answers");
    assert!(
        report.library_unreadable.is_some(),
        "an incomplete directory scan is reported as an unreadable library"
    );
    assert_eq!(
        report.unshared, 0,
        "a file behind an unreadable directory must not be withdrawn"
    );
    assert!(h.qbit.snapshot().removed.is_empty());
}

/// A library that cannot be scanned is a silent source, and silence never
/// withdraws — same contract as an *arr app that did not answer.
#[tokio::test]
async fn an_unscannable_directory_never_causes_withdrawals() {
    use sharerr_core::config::{LibraryConfig, LibraryKind};

    let mut h = tagged_harness().await;
    let extras = with_movie_library(&mut h);
    h.syncer.run(false).await.unwrap();

    // Replace the scanner with one whose directory does not exist.
    h.syncer.sources.pop();
    h.syncer
        .sources
        .push(Box::new(crate::library::DirectoryScanner::new(vec![
            LibraryConfig {
                path: extras.path().join("vanished"),
                kind: LibraryKind::Movie,
            },
        ])));

    let report = h.syncer.run(false).await.unwrap();
    assert_eq!(report.sources_failed, 1);
    assert!(
        report.library_unreadable.is_some(),
        "a directory that cannot be scanned is reported as an unreadable library"
    );
    assert_eq!(report.unshared, 0, "a silent source must not withdraw");
    assert!(h.qbit.snapshot().removed.is_empty());

    let movie_state = h
        .syncer
        .store()
        .all_items()
        .await
        .unwrap()
        .into_iter()
        .find(|i| i.source == MediaSource::Directory)
        .unwrap()
        .state;
    assert_eq!(
        movie_state,
        ShareState::Seeding,
        "the item must be untouched"
    );
}

/// A dry run against a directory library reports without writing.
#[tokio::test]
async fn a_directory_dry_run_writes_nothing() {
    let mut h = tagged_harness().await;
    let _extras = with_movie_library(&mut h);

    let report = h.syncer.run(true).await.unwrap();
    assert_eq!(report.discovered, 3);
    assert_eq!(report.added, 3, "a dry run reports what it would add");
    assert_eq!(h.qbit.snapshot().add_calls, 0, "nothing must reach qbit");
    assert!(h.syncer.store().all_items().await.unwrap().is_empty());
}

// ------------------------------------------------- multi-app resilience

/// An *arr app of the given kind that fails every request.
async fn broken_arr(source: MediaSource) -> (MockServer, Box<dyn super::LibrarySource>) {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(route("/api/v3/tag"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    let client = sharerr_arr::ArrClient::new(
        source,
        &mock::base_url(&server),
        SecretString::from("test-key"),
    )
    .unwrap();
    (server, Box::new(client))
}

/// Attach a Radarr that fails every request to an otherwise-healthy harness.
async fn with_broken_radarr(h: &mut Harness) -> MockServer {
    let (radarr, client) = broken_arr(MediaSource::Radarr).await;
    h.syncer.sources.push(client);
    radarr
}

/// "Sonarr has the tag, Radarr does not" is an ordinary setup: one broken app must
/// not fail the whole pass — the healthy app should still share, and nothing
/// should be withdrawn.
#[tokio::test]
async fn one_broken_arr_app_does_not_stop_the_other() {
    let mut h = tagged_harness().await;
    let _radarr = with_broken_radarr(&mut h).await;

    let report = h.syncer.run(false).await.unwrap();

    assert_eq!(
        report.discovered, 2,
        "Sonarr's library should still be discovered"
    );
    assert_eq!(
        report.added, 2,
        "the healthy app's content should still be shared"
    );
    assert_eq!(report.sources_failed, 1);
    assert!(
        report.has_problems(),
        "a broken app must still surface as a problem"
    );
    assert_eq!(
        report.library_unreadable, None,
        "a broken *arr app is not an unreadable library"
    );
}

/// The dangerous half of that change. An app that did not answer has said nothing
/// about what it still carries; reading its silence as "everything was untagged"
/// would tear down a working library because a container was restarting.
#[tokio::test]
async fn a_broken_arr_app_never_causes_its_shares_to_be_withdrawn() {
    let mut h = tagged_harness().await;

    // Seed the database with a Radarr item that is already seeding.
    let movie = sharerr_core::SharedItem {
        id: None,
        source: MediaSource::Radarr,
        source_id: 31,
        file_id: 900,
        spec: sharerr_core::MediaSpec::Movie {
            title: "The Gilded Ferry".to_owned(),
            year: Some(2019),
        },
        release_title: "The.Gilded.Ferry.2019.WEB-DL.x264-SHARERR".to_owned(),
        arr_path: PathBuf::from("/movies/The Gilded Ferry (2019)/gilded.ferry.2019.mkv"),
        size: 1024,
        ids: sharerr_core::ExternalIds::default(),
        media: None,
        info_hash: Some("radarrhash0000000000000000000000000000aa".to_owned()),
        announce_token_fp: None,
        created_by_sharerr: true,
        private: true,
        state: ShareState::Seeding,
        last_error: None,
        created_at: None,
        achieved_ratio: None,
        ratio_limit_reported: None,
    };
    h.syncer.store().upsert(&movie).await.unwrap();

    let _radarr = with_broken_radarr(&mut h).await;
    let report = h.syncer.run(false).await.unwrap();

    assert_eq!(report.sources_failed, 1);
    assert_eq!(
        report.unshared, 0,
        "a silent app must not cause withdrawals"
    );
    assert!(
        h.qbit.snapshot().removed.is_empty(),
        "no torrent should have been removed on behalf of an app that never answered"
    );

    let stored = h
        .syncer
        .store()
        .get(MediaSource::Radarr, 900)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        stored.state,
        ShareState::Seeding,
        "the Radarr item should be untouched"
    );
}

/// With nothing answering, every item looks untagged. Withdrawing the whole library
/// on that basis would be far worse than doing nothing, so the pass stops instead.
#[tokio::test]
async fn a_pass_with_no_reachable_arr_app_changes_nothing() {
    let mut h = tagged_harness().await;
    h.syncer.run(false).await.unwrap();
    let before = h.qbit.snapshot();

    // Break the one healthy app too: replace the only *arr client with a broken one.
    let (_broken, client) = broken_arr(MediaSource::Sonarr).await;
    h.syncer.sources = vec![client];

    let err = h.syncer.run(false).await.unwrap_err();
    assert!(err.to_string().contains("no library source"), "got {err:#}");

    let after = h.qbit.snapshot();
    assert!(
        after.removed.is_empty(),
        "nothing should have been withdrawn"
    );
    assert_eq!(before.live.len(), after.live.len());
    for item in h.syncer.store().all_items().await.unwrap() {
        assert_eq!(item.state, ShareState::Seeding);
    }
}

/// A failed run is still recorded, so the gap in history has a stated reason.
#[tokio::test]
async fn a_failed_pass_records_its_reason() {
    let mut h = tagged_harness().await;
    // Replace the only *arr client with a broken one.
    let (_broken, client) = broken_arr(MediaSource::Sonarr).await;
    h.syncer.sources = vec![client];

    h.syncer.run(false).await.unwrap_err();

    let runs = h.syncer.store().recent_runs(1).await.unwrap();
    assert_eq!(runs.len(), 1);
    assert!(
        runs[0].summary.error.is_some(),
        "the reason should survive in history"
    );
}

#[tokio::test]
async fn a_run_is_recorded_in_history() {
    let h = tagged_harness().await;
    h.syncer.run(false).await.unwrap();

    let runs = h.syncer.store().recent_runs(10).await.unwrap();
    assert_eq!(runs.len(), 1);
    assert!(runs[0].finished_at.is_some());
    assert_eq!(runs[0].summary.discovered, 2);
    assert_eq!(runs[0].summary.added, 2);
    assert!(runs[0].summary.error.is_none());
}

// --------------------------------------------------------- building from config

/// Store the qBittorrent credential `build_client` needs for the default backend.
fn seed_qbit_key(vault: &mut sharerr_store::Vault) {
    vault
        .put(
            sharerr_core::config::secret_keys::QBITTORRENT_API_KEY,
            &SecretString::from(QBIT_API_KEY),
        )
        .unwrap();
}

/// Open `config`'s vault under `master_key` and seed the qBittorrent credential,
/// for the `Syncer::build` tests that read the vault from disk.
fn seed_qbit_key_at(config: &Config, master_key: &str) {
    let mut vault =
        sharerr_store::Vault::open(config.vault_path(), &SecretString::from(master_key)).unwrap();
    seed_qbit_key(&mut vault);
}

#[test]
fn build_arr_is_none_when_the_service_is_not_configured() {
    let dir = tempfile::tempdir().unwrap();
    let vault = vault_in(&dir);
    let config = Config::default();

    assert!(
        super::build_arr(MediaSource::Sonarr, &config, &vault)
            .unwrap()
            .is_none()
    );
}

#[test]
fn build_arr_fails_with_the_missing_key_named_when_no_credential_is_stored() {
    let dir = tempfile::tempdir().unwrap();
    let vault = vault_in(&dir);
    let config = Config {
        sonarr: Some(ServiceConfig {
            url: Url::parse("http://sonarr.example").unwrap(),
        }),
        ..Config::default()
    };

    let err = super::build_arr(MediaSource::Sonarr, &config, &vault).unwrap_err();
    assert!(format!("{err:#}").contains("sonarr.api_key"), "{err:#}");
}

#[test]
fn build_arr_succeeds_once_the_vault_holds_the_key() {
    let dir = tempfile::tempdir().unwrap();
    let mut vault = vault_in(&dir);
    vault
        .put(
            sharerr_core::config::secret_keys::SONARR_API_KEY,
            &SecretString::from("a-key"),
        )
        .unwrap();
    let config = Config {
        sonarr: Some(ServiceConfig {
            url: Url::parse("http://sonarr.example").unwrap(),
        }),
        ..Config::default()
    };

    assert!(
        super::build_arr(MediaSource::Sonarr, &config, &vault)
            .unwrap()
            .is_some()
    );
}

#[test]
fn build_client_fails_naming_the_missing_key_for_the_selected_backend() {
    let dir = tempfile::tempdir().unwrap();
    let vault = vault_in(&dir);
    let config = Config::default(); // defaults to qBittorrent

    let err = super::build_client(&config, &vault).unwrap_err();
    assert!(
        format!("{err:#}").contains("qbittorrent.api_key"),
        "{err:#}"
    );
}

#[test]
fn build_client_succeeds_once_the_backends_credential_is_stored() {
    let dir = tempfile::tempdir().unwrap();
    let mut vault = vault_in(&dir);
    seed_qbit_key(&mut vault);
    let config = Config::default();

    assert!(super::build_client(&config, &vault).is_ok());
}

#[test]
fn build_client_reads_the_backend_specific_key_when_the_backend_is_switched() {
    let dir = tempfile::tempdir().unwrap();
    let mut vault = vault_in(&dir);
    // Only Transmission's own key is stored — if `build_client` mistakenly kept
    // reading qBittorrent's key name after the backend switched, this would fail.
    vault
        .put(
            sharerr_core::config::secret_keys::TRANSMISSION_PASSWORD,
            &SecretString::from("a-password"),
        )
        .unwrap();
    let config = Config {
        torrent_backend: sharerr_core::config::TorrentBackend::Transmission,
        ..Config::default()
    };

    assert!(super::build_client(&config, &vault).is_ok());
}

/// `Syncer::build` is the one function in this module that reads
/// `SHARERR_MASTER_KEY` from the process environment (via `secrets::open_vault_async`),
/// so — same as `secrets.rs`'s own vault-opening tests — it can only be exercised
/// safely inside a `figment::Jail`, which clears/scopes the env and serializes
/// against every other Jail-based test in this binary rather than racing them.
/// A plain `#[tokio::test]` cannot host a `Jail` (its closure needs to drive its
/// own runtime), hence a `#[test]` with a runtime built inside the closure.
#[test]
fn build_fails_without_a_master_key() {
    figment::Jail::expect_with(|jail| {
        jail.clear_env();
        let config = Config {
            data_dir: jail.directory().to_path_buf(),
            library: vec![sharerr_core::config::LibraryConfig {
                path: jail.directory().to_path_buf(),
                kind: sharerr_core::config::LibraryKind::Movie,
            }],
            ..Config::default()
        };
        let endpoint = Arc::new(sharerr_core::endpoint::AdvertisedEndpoint::new(None));

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let err = runtime
            .block_on(Syncer::build(&config, endpoint))
            .unwrap_err();
        assert!(format!("{err:#}").to_lowercase().contains("master key"));
        Ok(())
    });
}

#[test]
fn build_bails_when_no_library_source_is_configured() {
    figment::Jail::expect_with(|jail| {
        jail.clear_env();
        jail.set_env("SHARERR_MASTER_KEY", "a-master-key");
        let data_dir = jail.directory().to_path_buf();
        let config = Config {
            data_dir: data_dir.clone(),
            ..Config::default() // no sonarr/radarr/etc, no [[library]]
        };

        // build_client (called before the sources check) needs the qbit
        // credential in the vault, or the bail this test wants would be masked
        // by an earlier, unrelated failure.
        seed_qbit_key_at(&config, "a-master-key");

        let endpoint = Arc::new(sharerr_core::endpoint::AdvertisedEndpoint::new(None));
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let err = runtime
            .block_on(Syncer::build(&config, endpoint))
            .unwrap_err();
        assert!(format!("{err:#}").contains("no library source"), "{err:#}");
        Ok(())
    });
}

#[test]
fn build_succeeds_with_a_configured_library_and_torrent_client() {
    figment::Jail::expect_with(|jail| {
        jail.clear_env();
        jail.set_env("SHARERR_MASTER_KEY", "a-master-key");
        let data_dir = jail.directory().to_path_buf();
        let config = Config {
            data_dir: data_dir.clone(),
            library: vec![sharerr_core::config::LibraryConfig {
                path: data_dir.clone(),
                kind: sharerr_core::config::LibraryKind::Movie,
            }],
            ..Config::default()
        };

        seed_qbit_key_at(&config, "a-master-key");

        let endpoint = Arc::new(sharerr_core::endpoint::AdvertisedEndpoint::new(None));
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let syncer = runtime.block_on(Syncer::build(&config, endpoint)).unwrap();
        assert!(format!("{syncer:?}").contains("sharerr"));
        Ok(())
    });
}

#[test]
fn build_client_reports_the_missing_password_alone_when_theres_no_api_key_option() {
    // Transmission's credential is a password, so the message names it, as
    // `build_client_fails_naming_the_missing_key_for_the_selected_backend`
    // checks qBittorrent's API key is named.
    let dir = tempfile::tempdir().unwrap();
    let vault = vault_in(&dir);
    let config = Config {
        torrent_backend: sharerr_core::config::TorrentBackend::Transmission,
        ..Config::default()
    };

    let err = super::build_client(&config, &vault).unwrap_err();
    assert!(
        format!("{err:#}").contains("transmission.password"),
        "{err:#}"
    );
    assert!(
        !format!("{err:#}").contains(" or "),
        "the password-only arm must not read like an either/or, got: {err:#}"
    );
}

#[test]
fn build_tracker_works_with_and_without_a_stored_token() {
    let dir = tempfile::tempdir().unwrap();
    let vault = vault_in(&dir);
    let endpoint = Arc::new(sharerr_core::endpoint::AdvertisedEndpoint::new(None));

    assert!(super::build_tracker(Arc::clone(&endpoint), &vault).is_ok());

    let mut vault = vault;
    vault
        .put(
            sharerr_core::config::secret_keys::TRACKER_TOKEN,
            &SecretString::from("a-token"),
        )
        .unwrap();
    assert!(super::build_tracker(endpoint, &vault).is_ok());
}

// ------------------------------------------------------------ report formatting

#[test]
fn a_report_with_no_failures_has_no_problems() {
    let report = SyncReport {
        discovered: 3,
        added: 3,
        ..SyncReport::default()
    };
    assert!(!report.has_problems());
    let text = report.to_string();
    assert!(text.contains("3 discovered"), "{text}");
    assert!(!text.contains("could not be scanned"), "{text}");
}

#[test]
fn a_report_with_a_failed_source_flags_problems_and_says_so() {
    let report = SyncReport {
        sources_failed: 1,
        ..SyncReport::default()
    };
    assert!(report.has_problems());
    let text = report.to_string();
    assert!(text.contains("1 source(s) could not be scanned"), "{text}");
}

#[test]
fn a_report_with_a_failed_item_flags_problems() {
    let report = SyncReport {
        failed: 1,
        ..SyncReport::default()
    };
    assert!(report.has_problems());
}

#[test]
fn the_run_summary_counts_ended_shares_as_unshared() {
    let report = SyncReport {
        unshared: 2,
        ended: 3,
        ..SyncReport::default()
    };
    assert_eq!(report.to_summary().unshared, 5);
}

#[tokio::test]
async fn the_debug_impl_names_the_tag_and_source_kinds_without_the_credentials() {
    let h = tagged_harness().await;
    let debug = format!("{:?}", h.syncer);
    assert!(debug.contains("sharerr"), "{debug}");
}

// ------------------------------------------------------------ the long tail

#[test]
fn a_report_reads_as_a_sentence_and_names_unscannable_sources() {
    let report = SyncReport {
        discovered: 3,
        added: 1,
        reused: 1,
        unchanged: 1,
        ..Default::default()
    };
    assert_eq!(
        report.to_string(),
        "3 discovered, 1 added, 1 reused, 1 unchanged, 0 unshared, 0 failed"
    );
    assert!(!report.has_problems());

    let partial = SyncReport {
        sources_failed: 2,
        ..Default::default()
    };
    assert!(
        partial
            .to_string()
            .contains("2 source(s) could not be scanned")
    );
    assert!(partial.has_problems());
    let (sentence, failed) = partial.describe(true);
    assert!(failed, "{sentence}");
}

#[test]
fn build_arr_needs_both_a_configured_url_and_a_stored_key() {
    let dir = tempfile::tempdir().unwrap();
    let mut vault = vault_in(&dir);
    let config = Config {
        sonarr: Some(ServiceConfig {
            url: Url::parse("http://sonarr.example:8989").unwrap(),
        }),
        ..Config::default()
    };

    assert!(
        super::build_arr(MediaSource::Radarr, &config, &vault)
            .unwrap()
            .is_none(),
        "not configured"
    );
    let err = super::build_arr(MediaSource::Sonarr, &config, &vault).unwrap_err();
    assert!(
        format!("{err:#}").contains("sonarr.api_key is not in the vault"),
        "{err:#}"
    );

    vault
        .put(
            sharerr_core::config::secret_keys::SONARR_API_KEY,
            &SecretString::from("k"),
        )
        .unwrap();
    assert!(
        super::build_arr(MediaSource::Sonarr, &config, &vault)
            .unwrap()
            .is_some()
    );
}

#[test]
fn build_client_names_the_missing_credential_for_the_selected_backend() {
    let dir = tempfile::tempdir().unwrap();
    let vault = vault_in(&dir);

    let err = super::build_client(&Config::default(), &vault).unwrap_err();
    assert!(
        format!("{err:#}").contains("no qbittorrent.api_key in the vault"),
        "{err:#}"
    );

    let transmission = Config {
        torrent_backend: sharerr_core::config::TorrentBackend::Transmission,
        ..Config::default()
    };
    let err = super::build_client(&transmission, &vault).unwrap_err();
    assert!(
        format!("{err:#}").contains("no transmission.password in the vault"),
        "{err:#}"
    );
}

/// The unchanged fast path when the cached `.torrent` has gone missing:
/// nothing can be compared, so nothing is confirmed, but the ratio the
/// client reported is still recorded.
#[tokio::test]
async fn the_unchanged_fast_path_still_records_the_ratio_without_a_cached_torrent() {
    let h = tagged_harness().await;
    h.syncer.run(false).await.unwrap();
    let items = h.syncer.store().all_items().await.unwrap();
    let item = items.first().unwrap();
    let hash = item.info_hash.clone().unwrap();

    std::fs::remove_file(sharerr_torrent::torrent_file_path(h.torrents.path(), &hash)).unwrap();
    h.qbit.set_ratio(&hash, 0.5, 1.0);
    let report = h.syncer.run(false).await.unwrap();
    assert_eq!(report.unchanged, 2);

    let updated = h
        .syncer
        .store()
        .get(item.source, item.file_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(updated.achieved_ratio, Some(0.5));
}

/// The same path when the cached `.torrent` is unreadable garbage: a
/// warning, the ratio still recorded, and the item still Unchanged rather
/// than Failed — the torrent is seeding either way.
#[tokio::test]
async fn the_unchanged_fast_path_tolerates_a_corrupt_cached_torrent() {
    let h = tagged_harness().await;
    h.syncer.run(false).await.unwrap();
    let items = h.syncer.store().all_items().await.unwrap();
    let item = items.first().unwrap();
    let hash = item.info_hash.clone().unwrap();

    std::fs::write(
        sharerr_torrent::torrent_file_path(h.torrents.path(), &hash),
        b"not bencode",
    )
    .unwrap();
    h.qbit.set_ratio(&hash, 0.25, 1.0);
    let report = h.syncer.run(false).await.unwrap();
    assert_eq!(report.unchanged, 2);
    assert_eq!(report.failed, 0);

    let updated = h
        .syncer
        .store()
        .get(item.source, item.file_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(updated.achieved_ratio, Some(0.25));
}

// ------------------------------------------------------------------ the report

/// The one-line summary `sharerr sync` prints: the source-failure clause is
/// there only when a source actually failed, since "0 source(s) could not be
/// scanned" on every healthy pass would train an operator to stop reading.
#[test]
fn the_report_mentions_unscannable_sources_only_when_there_were_any() {
    let clean = SyncReport {
        discovered: 3,
        added: 1,
        unchanged: 2,
        ..Default::default()
    };
    let line = clean.to_string();
    assert!(
        line.starts_with("3 discovered, 1 added, 0 reused, 2 unchanged, 0 unshared, 0 failed"),
        "{line}"
    );
    assert!(!line.contains("could not be scanned"), "{line}");
    assert!(!clean.has_problems());

    let gapped = SyncReport {
        sources_failed: 2,
        ..Default::default()
    };
    let line = gapped.to_string();
    assert!(
        line.ends_with("(2 source(s) could not be scanned; their shares were left alone)"),
        "{line}"
    );
    assert!(gapped.has_problems());
}

// ------------------------------------------------------------------ construction

/// The error an operator gets from `sharerr sync` when the vault has no
/// credential for the selected client names the key to set, per backend —
/// not a generic "no credential", and not the *other* client's key.
#[test]
fn a_missing_torrent_credential_names_the_key_for_the_selected_backend() {
    use sharerr_core::config::{TorrentBackend, secret_keys};

    let dir = tempfile::tempdir().unwrap();
    let vault = vault_in(&dir);

    for (backend, key) in [
        (
            TorrentBackend::Qbittorrent,
            secret_keys::QBITTORRENT_API_KEY,
        ),
        (
            TorrentBackend::Transmission,
            secret_keys::TRANSMISSION_PASSWORD,
        ),
        (TorrentBackend::Rtorrent, secret_keys::RTORRENT_PASSWORD),
    ] {
        let config = Config {
            torrent_backend: backend,
            ..Config::default()
        };
        let err = super::build_client(&config, &vault).unwrap_err();
        let rendered = format!("{err:#}");
        assert!(
            rendered.contains(&format!("no {key} in the vault")),
            "{backend:?}: {rendered}"
        );
    }
}

/// A configured *arr app whose API key never reached the vault fails
/// construction with the key's name, rather than building a client that
/// would be rejected on its first request.
#[test]
fn a_configured_arr_app_without_its_key_in_the_vault_names_the_key() {
    let dir = tempfile::tempdir().unwrap();
    let vault = vault_in(&dir);
    let config = Config {
        sonarr: Some(ServiceConfig {
            url: Url::parse("http://sonarr.example:8989").unwrap(),
        }),
        ..Config::default()
    };

    let err = super::build_arr(MediaSource::Sonarr, &config, &vault).unwrap_err();
    let rendered = format!("{err:#}");
    assert!(
        rendered.contains("sonarr is configured but") && rendered.contains("is not in the vault"),
        "{rendered}"
    );

    // And an app that is simply not configured is not an error at all.
    assert!(
        super::build_arr(MediaSource::Radarr, &config, &vault)
            .unwrap()
            .is_none()
    );
}

// --------------------------------- failures behind the client and the store

use crate::test_support::{AlwaysReadyTracker, StubClient};

/// A syncer over an in-process client double and an in-memory store, for the
/// actions that need no source: `unshare_one` and `prepare_rebuild`. The
/// torrent directory is never written to.
async fn stub_syncer(client: Arc<StubClient>) -> Syncer {
    crate::test_support::trace();
    let seeder = test_seeder(client, SeedingConfig::default(), PathBuf::from("/torrents"));
    Syncer::new(
        Config::default(),
        Store::open_in_memory().await.unwrap(),
        Vec::new(),
        Arc::new(AlwaysReadyTracker) as Arc<dyn TrackerProvider>,
        seeder,
    )
}

/// A row for a torrent this instance added and is seeding.
fn seeding_item() -> sharerr_core::SharedItem {
    sharerr_core::SharedItem {
        info_hash: Some("ab".repeat(20)),
        state: ShareState::Seeding,
        ..crate::test_support::shared_item()
    }
}

/// A client that will not remove the torrent is a warning: the row is still
/// marked unshared, since that is what is true of the share, and the torrent
/// is left for the operator to clean up.
#[tokio::test]
async fn unshare_one_still_marks_the_row_when_the_client_refuses_the_removal() {
    let syncer = stub_syncer(Arc::new(StubClient {
        fail_remove: true,
        ..StubClient::default()
    }))
    .await;
    let item = seeding_item();
    syncer.store().upsert(&item).await.unwrap();

    syncer.unshare_one(&item).await.unwrap();

    let got = syncer
        .store()
        .get(item.source, item.file_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got.state, ShareState::Unshared);
}

#[tokio::test]
async fn unshare_one_reports_a_store_that_will_not_record_it() {
    let syncer = stub_syncer(Arc::new(StubClient::default())).await;
    let item = seeding_item();
    syncer.store().upsert(&item).await.unwrap();
    syncer.store().close().await;

    let err = syncer.unshare_one(&item).await.unwrap_err();
    assert!(err.to_string().contains("closed"), "{err}");
}

#[tokio::test]
async fn prepare_rebuild_still_clears_the_identity_when_the_client_refuses_the_removal() {
    let syncer = stub_syncer(Arc::new(StubClient {
        fail_remove: true,
        ..StubClient::default()
    }))
    .await;
    let item = seeding_item();
    syncer.store().upsert(&item).await.unwrap();

    syncer.prepare_rebuild(&item).await.unwrap();

    let got = syncer
        .store()
        .get(item.source, item.file_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got.info_hash, None);
    assert_eq!(got.state, ShareState::Pending);
}

/// An announce refresh that fails — the cached `.torrent` is unreadable — is
/// a warning on an otherwise unchanged item: the pass completes, nothing is
/// counted as failed, and the item stays seeding.
#[tokio::test]
async fn a_failed_announce_refresh_leaves_the_item_unchanged_and_the_pass_green() {
    let h = tagged_harness().await;
    h.syncer.run(false).await.unwrap();
    let known_before = known(&h).await;
    let item = known_before.values().next().expect("one item was shared");
    let hash = item.info_hash.clone().expect("it has a torrent");
    let cached = sharerr_torrent::torrent_file_path(h.torrents.path(), &hash);
    std::fs::remove_file(&cached).unwrap();
    std::fs::create_dir(&cached).unwrap();

    let report = h.syncer.run(false).await.unwrap();

    assert_eq!(report.failed, 0, "{report}");
    assert_eq!(report.unchanged, known_before.len(), "{report}");
    let got = h
        .syncer
        .store()
        .get(item.source, item.file_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got.state, ShareState::Seeding);
}

#[test]
fn the_report_mentions_sources_that_could_not_be_scanned() {
    let report = SyncReport {
        discovered: 1,
        sources_failed: 2,
        ..SyncReport::default()
    };
    let text = report.to_string();
    assert!(text.contains("2 source(s) could not be scanned"), "{text}");
    assert!(
        !SyncReport::default()
            .to_string()
            .contains("could not be scanned")
    );
}

/// A run whose record cannot be closed still reports its own outcome: the
/// failure to write the row is a warning, and the pass's result is what the
/// caller sees.
#[tokio::test]
async fn a_run_whose_record_cannot_be_closed_still_reports_its_outcome() {
    let syncer = stub_syncer(Arc::new(StubClient::default())).await;
    // `begin_run` answers; nothing after it does.
    syncer.store().fail_after(1).await.unwrap();

    let err = syncer.run(false).await.unwrap_err();
    assert!(format!("{err:#}").contains("no library source"), "{err:#}");
}

/// A seeding item whose confirmation cannot be written stays unchanged and
/// the pass still completes: the next pass confirms it instead.
#[tokio::test]
async fn a_confirmation_that_cannot_be_written_leaves_the_pass_green() {
    let h = tagged_harness().await;
    h.syncer.run(false).await.unwrap();
    let known_before = known(&h).await;
    // `begin_run`, the pass's four reads (`all_items`, `file_stamps`,
    // `share_ends`, `item_origins`) and one `replace_audience` per source
    // answer; every confirmation after fails.
    let answered = 5 + h.syncer.sources.len();
    h.syncer.store().fail_after(answered).await.unwrap();

    let report = h.syncer.run(false).await.unwrap();

    assert_eq!(report.failed, 0, "{report}");
    assert_eq!(report.unchanged, known_before.len(), "{report}");
}

/// A pass that cannot record who items are for stops before sharing anything, or a
/// friend's item would reach everyone's feed.
#[tokio::test]
async fn a_pass_that_cannot_record_an_audience_stops() {
    let h = tagged_harness().await;
    // `begin_run` and the pass's four reads answer; the audience write does not.
    h.syncer.store().fail_after(5).await.unwrap();

    let err = h.syncer.run(false).await.unwrap_err();

    assert!(format!("{err:#}").contains("who"), "{err:#}");
}

// ------------------------------------------------------------ friends

/// A friend's catalog lists the same episode file, so the pass joins their
/// swarm under their info hash instead of building a second torrent, and
/// records whose swarm it is.
#[tokio::test]
async fn a_file_a_friend_already_shares_joins_their_swarm() {
    let h = tagged_harness().await;
    let file = h
        .library
        .files
        .iter()
        .find(|f| f.file_id == 501)
        .unwrap()
        .clone();
    let theirs = sharerr_torrent::TorrentFactory
        .create(&sharerr_torrent::TorrentRequest {
            path: &file.disk_path,
            announce: &AnnounceSet::single(
                url::Url::parse("http://friend.example/announce/our-token").unwrap(),
            ),
            media: None,
            private: false,
            hybrid: false,
        })
        .unwrap();
    let friend_server = MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::path(format!(
        "/torrents/{}.torrent",
        theirs.info_hash
    )))
    .respond_with(wiremock::ResponseTemplate::new(200).set_body_bytes(theirs.data.clone()))
    .mount(&friend_server)
    .await;

    let store = h.syncer.store();
    let sam = store
        .create_peer(
            "Sam",
            &SecretString::from("sam-key"),
            sharerr_store::PeerScope::All,
        )
        .await
        .unwrap();
    store
        .replace_peer_catalog(
            sam.id,
            &[sharerr_core::CatalogEntry {
                info_hash: theirs.info_hash.clone(),
                spec: sharerr_core::MediaSpec::Episode {
                    series_title: "Lanternwick Hollow (as Sam's Sonarr spells it)".to_owned(),
                    season: 2,
                    episode: 1,
                },
                ids: sharerr_core::ExternalIds {
                    tvdb: Some(library::SERIES_TVDB_ID),
                    ..Default::default()
                },
                size: file.size,
                private: false,
                download_url: format!(
                    "{}/torrents/{}.torrent",
                    friend_server.uri(),
                    theirs.info_hash
                ),
            }],
        )
        .await
        .unwrap();

    let report = h.syncer.run(false).await.unwrap();
    assert_eq!(
        (report.added, report.reused, report.failed),
        (1, 1, 0),
        "{report}"
    );

    let joined = store.get(MediaSource::Sonarr, 501).await.unwrap().unwrap();
    assert_eq!(joined.info_hash.as_deref(), Some(theirs.info_hash.as_str()));
    assert!(joined.created_by_sharerr, "sharerr handed it to the client");
    let origins = store.item_origins().await.unwrap();
    assert_eq!(
        origins.get(&(MediaSource::Sonarr, 501)),
        Some(&sharerr_store::ItemOrigin {
            peer_id: Some(sam.id),
            upstream: vec!["http://friend.example/announce/our-token".to_owned()],
        })
    );
    assert!(
        !origins.contains_key(&(MediaSource::Sonarr, 502)),
        "a file no friend lists is built as before"
    );
}

// ------------------------------------------------------------ quiet hours

/// The clock the quiet-hours test moves; a `fn` reads it, since a syncer's
/// clock is a plain `fn() -> u16`.
static QUIET_TEST_MINUTE: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);

fn quiet_test_clock() -> u16 {
    QUIET_TEST_MINUTE.load(std::sync::atomic::Ordering::SeqCst)
}

/// Inside the window every torrent sharerr built takes the quiet cap once,
/// in one call; crossing back out puts the normal cap back, once.
#[tokio::test]
async fn quiet_hours_swap_the_upload_cap_at_each_edge() {
    let h = tagged_harness().await;
    h.syncer.run(false).await.unwrap();
    let seeding = h.qbit.snapshot().live.len();
    let names_every_torrent = |body: &String| body.matches("%7C").count() == seeding - 1;

    QUIET_TEST_MINUTE.store(2 * 60, std::sync::atomic::Ordering::SeqCst);
    let syncer = h
        .rebuilt_with_seeding(SeedingConfig {
            upload_limit_kib: Some(100),
            quiet_hours: Some("01:00-07:00".parse().unwrap()),
            quiet_upload_limit_kib: Some(10),
            ..SeedingConfig::default()
        })
        .with_clock(quiet_test_clock);

    syncer.run(false).await.unwrap();
    let set = h.qbit.snapshot().limits_set;
    assert_eq!(set.len(), 1, "{set:?}");
    assert!(
        set[0].contains("limit=10240") && names_every_torrent(&set[0]),
        "{set:?}"
    );

    // Still inside: nothing more is sent.
    syncer.run(false).await.unwrap();
    assert_eq!(h.qbit.snapshot().limits_set.len(), 1);

    QUIET_TEST_MINUTE.store(8 * 60, std::sync::atomic::Ordering::SeqCst);
    syncer.run(false).await.unwrap();
    let set = h.qbit.snapshot().limits_set;
    assert_eq!(set.len(), 2, "{set:?}");
    assert!(
        set[1].contains("limit=102400") && names_every_torrent(&set[1]),
        "{set:?}"
    );
}

// ------------------------------------------------------------ share until

#[tokio::test]
async fn a_share_past_its_date_is_withdrawn_and_stays_withdrawn_until_cleared() {
    let h = tagged_harness().await;
    h.syncer.run(false).await.unwrap();
    let store = h.syncer.store();
    let item = store.all_items().await.unwrap().remove(0);
    store
        .set_share_until(
            item.source,
            item.file_id,
            Some(sharerr_core::endpoint::now_epoch() - 10),
        )
        .await
        .unwrap();

    let report = h.syncer.run(false).await.unwrap();
    assert_eq!(report.ended, 1, "{report:?}");
    assert!(report.to_string().contains("1 share(s) ended"), "{report}");
    let after = store.get(item.source, item.file_id).await.unwrap().unwrap();
    assert_eq!(after.state, ShareState::Unshared);
    assert_eq!(h.qbit.snapshot().live.len(), 1, "its torrent was removed");

    // Still tagged, but the date stands: left unshared, not re-added.
    let report = h.syncer.run(false).await.unwrap();
    assert_eq!((report.ended, report.added), (0, 0), "{report:?}");
    assert_eq!(h.qbit.snapshot().live.len(), 1);

    store
        .set_share_until(item.source, item.file_id, None)
        .await
        .unwrap();
    let report = h.syncer.run(false).await.unwrap();
    assert_eq!(report.added, 1, "{report:?}");
}

#[tokio::test]
async fn a_future_share_until_date_changes_nothing_yet() {
    let h = tagged_harness().await;
    h.syncer.run(false).await.unwrap();
    let store = h.syncer.store();
    let item = store.all_items().await.unwrap().remove(0);
    store
        .set_share_until(
            item.source,
            item.file_id,
            Some(sharerr_core::endpoint::now_epoch() + 3600),
        )
        .await
        .unwrap();
    let report = h.syncer.run(false).await.unwrap();
    assert_eq!((report.ended, report.unchanged), (0, 2), "{report:?}");
}
