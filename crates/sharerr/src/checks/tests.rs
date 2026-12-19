#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const API_KEY: &str = sharerr_testkit::mock::ARR_API_KEY;

/// Shaped to `check_arr`'s `api_key` parameter, which is itself a
/// `Result` because resolving a secret from the vault can fail. Unwrapping
/// it here would mean re-wrapping at every call site below.
#[allow(clippy::unnecessary_wraps, reason = "matches check_arr's parameter")]
fn key() -> Result<Option<SecretString>, String> {
    Ok(Some(SecretString::from(API_KEY)))
}

use sharerr_testkit::mock::mount_json_status as mount;

async fn mount_status(server: &MockServer) {
    sharerr_testkit::mock::mount_json(
        server,
        "/api/v3/system/status",
        sharerr_testkit::library::system_status_json("Sonarr"),
    )
    .await;
}

fn base(server: &MockServer) -> Url {
    sharerr_testkit::mock::base_url(server)
}

/// The distinction this module was created to preserve: a tag that does not
/// exist and a tag nobody has applied are different findings with different
/// fixes.
#[tokio::test]
async fn a_tag_that_does_not_exist_is_reported_as_missing() {
    let server = MockServer::start().await;
    mount_status(&server).await;
    // Only a decoy tag, so `sharerr` genuinely is not there.
    mount(
        &server,
        "/api/v3/tag",
        200,
        json!([{ "id": 1, "label": "anime" }]),
    )
    .await;

    let outcome = check_arr(MediaSource::Sonarr, Some(&base(&server)), key(), "sharerr").await;

    assert!(
        matches!(outcome, ArrOutcome::TagMissing { .. }),
        "got {outcome:?}"
    );
}

#[tokio::test]
async fn a_tag_that_exists_but_carries_nothing_is_reported_as_unused() {
    let server = MockServer::start().await;
    mount_status(&server).await;
    mount(
        &server,
        "/api/v3/tag",
        200,
        json!([{ "id": 3, "label": "sharerr" }]),
    )
    .await;
    // The tag resolves, but no series carries it.
    mount(&server, "/api/v3/series", 200, json!([])).await;

    let outcome = check_arr(MediaSource::Sonarr, Some(&base(&server)), key(), "sharerr").await;

    assert!(
        matches!(outcome, ArrOutcome::TagUnused { .. }),
        "got {outcome:?}"
    );
}

/// A rejected key must not be reported as anything else — "the tag is missing"
/// would send the operator to the wrong screen entirely.
#[tokio::test]
async fn a_rejected_api_key_is_reported_as_an_auth_failure() {
    let server = MockServer::start().await;
    mount(&server, "/api/v3/system/status", 401, json!({})).await;

    let outcome = check_arr(MediaSource::Sonarr, Some(&base(&server)), key(), "sharerr").await;

    assert!(
        matches!(outcome, ArrOutcome::AuthRejected),
        "got {outcome:?}"
    );
}

#[tokio::test]
async fn nothing_listening_is_reported_as_unreachable() {
    let url = sharerr_testkit::net::closed_url();

    let outcome = check_arr(MediaSource::Sonarr, Some(&url), key(), "sharerr").await;

    assert!(
        matches!(outcome, ArrOutcome::Unreachable(_)),
        "got {outcome:?}"
    );
}

#[tokio::test]
async fn an_absent_url_is_not_configured_rather_than_unreachable() {
    let outcome = check_arr(MediaSource::Sonarr, None, key(), "sharerr").await;
    assert!(
        matches!(outcome, ArrOutcome::NotConfigured),
        "got {outcome:?}"
    );
}

/// Each directory condition maps to its own outcome — the wording differs
/// per caller, the finding must not.
#[test]
fn library_conditions_map_to_distinct_outcomes() {
    use sharerr_core::config::{LibraryConfig, LibraryKind};

    let dir = tempfile::tempdir().unwrap();
    let library = |path: std::path::PathBuf| LibraryConfig {
        path,
        kind: LibraryKind::Movie,
    };

    let missing = check_library(&library(dir.path().join("nope")));
    assert!(matches!(missing, DirOutcome::Missing), "got {missing:?}");

    let file_path = dir.path().join("plain.mkv");
    std::fs::write(&file_path, b"x").unwrap();
    let not_dir = check_library(&library(file_path));
    assert!(
        matches!(not_dir, DirOutcome::NotADirectory),
        "got {not_dir:?}"
    );

    let empty_dir = dir.path().join("empty");
    std::fs::create_dir(&empty_dir).unwrap();
    let empty = check_library(&library(empty_dir));
    assert!(matches!(empty, DirOutcome::Empty), "got {empty:?}");

    let full_dir = dir.path().join("full");
    std::fs::create_dir(&full_dir).unwrap();
    std::fs::write(full_dir.join("Gilded.Ferry.2019.mkv"), b"xx").unwrap();
    let ready = check_library(&library(full_dir));
    match ready {
        DirOutcome::Ready { skipped, items } => {
            assert_eq!(skipped, 0);
            assert_eq!(items.len(), 1);
        }
        other => panic!("got {other:?}"),
    }
}

/// The point of `snapshot`: what `diagnostics` and `topology` each need —
/// an arr probe and a library scan — merges into one path check, and a
/// library that scanned cleanly comes back as `LibraryScan::Scanned`
/// rather than lost or misreported.
#[tokio::test]
async fn snapshot_merges_arr_and_library_discoveries_into_the_path_check() {
    use sharerr_core::config::{LibraryConfig, LibraryKind};

    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("Gilded.Ferry.2019.mkv"), b"xx").unwrap();

    let config = Config {
        library: vec![LibraryConfig {
            path: dir.path().to_path_buf(),
            kind: LibraryKind::Movie,
        }],
        ..Config::default()
    };
    // No *arr apps configured, so `configured_sources()` is empty and
    // this closure is never actually called — present only to satisfy
    // `snapshot`'s signature.
    let secret = |_: &'static str| -> Result<Option<SecretString>, String> { Ok(None) };

    let snap = snapshot(&config, &secret).await;

    assert!(snap.sources.is_empty(), "no *arr apps were configured");
    match &snap.libraries {
        LibraryScan::Scanned(scanned) => {
            assert_eq!(scanned.len(), 1);
            match &scanned[0].1 {
                DirOutcome::Ready { items, .. } => assert_eq!(items.len(), 1),
                other => panic!("got {other:?}"),
            }
        }
        other => panic!("got {other:?}"),
    }
    assert_eq!(
        snap.paths.checked, 1,
        "the library's one file must have reached the path check"
    );
}

/// A directory item resolving through no rule is by design, not a
/// misconfiguration — the warning is reserved for paths another container
/// reported.
#[test]
fn directory_items_are_not_counted_as_unmapped() {
    use sharerr_core::config::PathMapping;
    use sharerr_core::{ExternalIds, MediaSpec};

    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("Gilded.Ferry.2019.mkv");
    std::fs::write(&file, b"xx").unwrap();

    let config = Config {
        path_map: vec![PathMapping {
            arr: "/tv".into(),
            sharerr: dir.path().to_path_buf(),
            qbit: None,
        }],
        ..Config::default()
    };
    let item = sharerr_core::Discovered {
        source: MediaSource::Directory,
        source_id: 1,
        file_id: 2,
        spec: MediaSpec::Movie {
            title: "Gilded Ferry".to_owned(),
            year: Some(2019),
        },
        arr_path: file,
        size: 2,
        ids: ExternalIds::default(),
        media: None,
        scene_name: None,
        original_path: None,
        scene: None,
    };

    let report = check_paths(&config, &[item]);
    assert_eq!(report.unmapped, 0);
    assert!(report.missing.is_empty());
}

/// "No key stored yet" and "the vault would not open" have different fixes —
/// a field to fill in versus a missing environment variable.
#[tokio::test]
async fn a_missing_and_an_unreadable_credential_are_distinguished() {
    let server = MockServer::start().await;
    let url = base(&server);

    let missing = check_arr(MediaSource::Sonarr, Some(&url), Ok(None), "sharerr").await;
    assert!(
        matches!(missing, ArrOutcome::NoCredential),
        "got {missing:?}"
    );

    let unreadable = check_arr(
        MediaSource::Sonarr,
        Some(&url),
        Err("no master key".to_owned()),
        "sharerr",
    )
    .await;
    assert!(
        matches!(unreadable, ArrOutcome::CredentialUnreadable(_)),
        "got {unreadable:?}"
    );
}

/// Every other state's `items` must be an honest empty, not a panic —
/// callers summing across services rely on that.
#[test]
fn arr_outcome_items_is_empty_unless_ready() {
    assert!(ArrOutcome::NotConfigured.items().is_empty());
    assert!(ArrOutcome::AuthRejected.items().is_empty());

    let item = sharerr_core::Discovered {
        source: MediaSource::Sonarr,
        source_id: 1,
        file_id: 2,
        spec: sharerr_core::MediaSpec::Movie {
            title: "Gilded Ferry".to_owned(),
            year: Some(2019),
        },
        arr_path: "/tv/Gilded.Ferry.2019.mkv".into(),
        size: 2,
        ids: sharerr_core::ExternalIds::default(),
        media: None,
        original_path: None,
        scene_name: None,
        scene: None,
    };
    let ready = ArrOutcome::Ready {
        version: "4.0".to_owned(),
        app_name: "Sonarr".to_owned(),
        items: vec![item],
    };
    assert_eq!(ready.items().len(), 1);
}

#[test]
fn dir_outcome_items_is_empty_unless_ready() {
    assert!(DirOutcome::Missing.items().is_empty());
    assert!(DirOutcome::Empty.items().is_empty());

    let item = sharerr_core::Discovered {
        source: MediaSource::Directory,
        source_id: 0,
        file_id: 0,
        spec: sharerr_core::MediaSpec::Movie {
            title: "Gilded Ferry".to_owned(),
            year: Some(2019),
        },
        arr_path: "/movies/Gilded.Ferry.2019.mkv".into(),
        size: 2,
        original_path: None,
        ids: sharerr_core::ExternalIds::default(),
        media: None,
        scene_name: None,
        scene: None,
    };
    let ready = DirOutcome::Ready {
        skipped: 3,
        items: vec![item],
    };
    assert_eq!(ready.items().len(), 1);
}

#[test]
fn path_report_is_failure_and_readable_reflect_missing_and_invalid() {
    let clean = PathReport {
        checked: 5,
        ..PathReport::default()
    };
    assert!(!clean.is_failure());
    assert_eq!(clean.readable(), 5);

    let broken = PathReport {
        checked: 5,
        missing: vec!["/tv/gone.mkv".into()],
        invalid: vec!["not absolute".to_owned()],
        ..PathReport::default()
    };
    assert!(broken.is_failure());
    assert_eq!(broken.readable(), 3);
}

/// The finding `check_paths` exists to surface: a mapped path that does not
/// exist on disk, counted as unmapped only when nothing matched — here a
/// rule matches, so it must not be.
#[test]
fn check_paths_flags_a_missing_file_after_a_rule_applies() {
    use sharerr_core::config::PathMapping;

    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        path_map: vec![PathMapping {
            arr: "/tv".into(),
            sharerr: dir.path().to_path_buf(),
            qbit: None,
        }],
        ..Config::default()
    };
    let item = sharerr_core::Discovered {
        source: MediaSource::Sonarr,
        source_id: 1,
        file_id: 2,
        spec: sharerr_core::MediaSpec::Movie {
            title: "Gilded Ferry".to_owned(),
            year: Some(2019),
        },
        arr_path: "/tv/Gilded.Ferry.2019.mkv".into(),
        original_path: None,
        size: 2,
        ids: sharerr_core::ExternalIds::default(),
        media: None,
        scene_name: None,
        scene: None,
    };

    let report = check_paths(&config, &[item]);
    assert_eq!(report.rules, 1);
    assert_eq!(report.checked, 1);
    assert_eq!(report.unmapped, 0, "a rule did match");
    assert_eq!(report.missing.len(), 1);
    assert!(report.is_failure());
}

/// A source path that never made it through the *arr's own absolute-path
/// contract must be reported as invalid, not silently passed through.
#[test]
fn check_paths_reports_a_relative_arr_path_as_invalid() {
    let item = sharerr_core::Discovered {
        source: MediaSource::Sonarr,
        source_id: 1,
        file_id: 2,
        spec: sharerr_core::MediaSpec::Movie {
            title: "Gilded Ferry".to_owned(),
            year: Some(2019),
        },
        original_path: None,
        arr_path: "relative/Gilded.Ferry.2019.mkv".into(),
        size: 2,
        ids: sharerr_core::ExternalIds::default(),
        media: None,
        scene_name: None,
        scene: None,
    };

    let report = check_paths(&Config::default(), &[item]);
    assert_eq!(report.invalid.len(), 1);
    assert!(report.missing.is_empty());
    assert!(report.is_failure());
}

#[test]
fn build_torrent_client_rejects_a_credential_the_backend_cannot_use() {
    let url = Url::parse("http://localhost:8080").unwrap();

    let err = build_torrent_client(
        TorrentBackend::Qbittorrent,
        &url,
        None,
        TorrentCredential::Password(SecretString::from(
            sharerr_testkit::secrets::fresh_password(),
        )),
    )
    .unwrap_err();
    assert!(err.contains("API key"), "{err}");

    let err = build_torrent_client(
        TorrentBackend::Transmission,
        &url,
        None,
        TorrentCredential::ApiKey(SecretString::from(API_KEY)),
    )
    .unwrap_err();
    assert!(err.contains("username and password"), "{err}");

    let err = build_torrent_client(
        TorrentBackend::Rtorrent,
        &url,
        None,
        TorrentCredential::ApiKey(SecretString::from(API_KEY)),
    )
    .unwrap_err();
    assert!(err.contains("username and password"), "{err}");

    let err = build_torrent_client(
        TorrentBackend::Deluge,
        &url,
        None,
        TorrentCredential::ApiKey(SecretString::from(API_KEY)),
    )
    .unwrap_err();
    assert!(err.contains("password"), "{err}");
}

#[test]
fn build_torrent_client_builds_a_deluge_client_from_a_password() {
    let url = Url::parse("http://localhost:8112").unwrap();
    let client = build_torrent_client(
        TorrentBackend::Deluge,
        &url,
        None,
        TorrentCredential::Password(SecretString::from(
            sharerr_testkit::secrets::fresh_password(),
        )),
    )
    .unwrap();
    assert_eq!(client.kind(), sharerr_client::ClientKind::Deluge);
}

#[test]
fn build_torrent_client_builds_a_qbit_client_from_a_valid_api_key() {
    let url = Url::parse("http://localhost:8080").unwrap();
    let client = build_torrent_client(
        TorrentBackend::Qbittorrent,
        &url,
        None,
        TorrentCredential::ApiKey(SecretString::from(sharerr_testkit::mock::QBIT_API_KEY)),
    )
    .unwrap();
    assert_eq!(client.kind(), ClientKind::QBittorrent);
}

#[test]
fn a_credential_resolves_to_its_own_kind_and_names_it() {
    let config = Config::default();
    let qbit = config.torrent_client_for(TorrentBackend::Qbittorrent);
    let stored = |_: &'static str| Ok(Some(SecretString::from(API_KEY)));

    let chosen = resolve_torrent_credential(&qbit, &stored).unwrap().unwrap();
    assert!(matches!(chosen, TorrentCredential::ApiKey(_)));
    assert_eq!(chosen.noun(), "API key");

    let transmission = config.torrent_client_for(TorrentBackend::Transmission);
    let chosen = resolve_torrent_credential(&transmission, &stored)
        .unwrap()
        .unwrap();
    assert!(matches!(chosen, TorrentCredential::Password(_)));
    assert_eq!(chosen.noun(), "username or password");

    let empty = |_: &'static str| Ok(None);
    assert!(resolve_torrent_credential(&qbit, &empty).unwrap().is_none());
}

#[tokio::test]
async fn check_qbit_distinguishes_a_missing_from_an_unreadable_credential() {
    let url = Url::parse("http://localhost:8080").unwrap();

    let missing = check_client(TorrentBackend::Qbittorrent, &url, None, Ok(None)).await;
    assert!(
        matches!(missing, ClientOutcome::NoCredential),
        "{missing:?}"
    );

    let unreadable = check_client(
        TorrentBackend::Qbittorrent,
        &url,
        None,
        Err("no master key".to_owned()),
    )
    .await;
    assert!(
        matches!(unreadable, ClientOutcome::CredentialUnreadable(_)),
        "{unreadable:?}"
    );
}

#[tokio::test]
async fn check_qbit_signs_in_and_reports_the_version() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v2/app/version"))
        .respond_with(ResponseTemplate::new(200).set_body_string("v5.2.3"))
        .mount(&server)
        .await;

    let credential = Ok(Some(TorrentCredential::ApiKey(SecretString::from(
        sharerr_testkit::mock::QBIT_API_KEY,
    ))));
    let outcome = check_client(
        TorrentBackend::Qbittorrent,
        &base(&server),
        None,
        credential,
    )
    .await;

    match outcome {
        ClientOutcome::Ready { version, kind, .. } => {
            assert_eq!(version, "v5.2.3");
            assert_eq!(kind, ClientKind::QBittorrent);
        }
        other => panic!("got {other:?}"),
    }
}

#[test]
fn qbit_versions_before_5_2_1_are_below_the_security_floor() {
    for old in ["v5.2.0", "5.1.4", "v4.6.7", "v5.2.0beta1", "v5.2"] {
        assert!(qbit_below_security_floor(old), "{old}");
    }
    for current in ["v5.2.1", "v5.2.3", "5.3.0", "v6.0.0rc1", " v5.2.1 "] {
        assert!(!qbit_below_security_floor(current), "{current}");
    }
    for unparsed in ["", "unknown", "vx.y"] {
        assert!(!qbit_below_security_floor(unparsed), "{unparsed}");
    }
}

/// qBittorrent has no sign-in step (the key rides on every request), so
/// the version call is where a rejected key shows.
#[tokio::test]
async fn check_qbit_reports_a_rejected_key_as_auth_rejected() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v2/app/version"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;

    let credential = Ok(Some(TorrentCredential::ApiKey(SecretString::from(
        sharerr_testkit::mock::QBIT_API_KEY,
    ))));
    let outcome = check_client(
        TorrentBackend::Qbittorrent,
        &base(&server),
        None,
        credential,
    )
    .await;

    assert!(
        matches!(outcome, ClientOutcome::AuthRejected),
        "{outcome:?}"
    );
}

#[tokio::test]
async fn check_qbit_reports_an_unreachable_client_as_unreachable() {
    let url = sharerr_testkit::net::closed_url();

    let credential = Ok(Some(TorrentCredential::ApiKey(SecretString::from(
        sharerr_testkit::mock::QBIT_API_KEY,
    ))));
    let outcome = check_client(TorrentBackend::Qbittorrent, &url, None, credential).await;

    assert!(
        matches!(outcome, ClientOutcome::Unreachable(_)),
        "{outcome:?}"
    );
}

/// An address that cannot be dialled at all is "unusable", not
/// "refused": nothing was tried, and the message says what is missing.
#[tokio::test]
async fn an_address_without_a_host_or_port_is_unusable() {
    let no_host = Url::parse("unix:/run/sharerr.sock").unwrap();
    let outcome = check_reachable(Some(&no_host)).await;
    assert!(
        matches!(&outcome, ReachOutcome::Unusable(reason) if reason.contains("no host")),
        "got {outcome:?}"
    );
    assert!(!outcome.is_reachable());

    let no_port = Url::parse("sharerr://seed.example").unwrap();
    let outcome = check_reachable(Some(&no_port)).await;
    assert!(
        matches!(&outcome, ReachOutcome::Unusable(reason) if reason.contains("no port")),
        "got {outcome:?}"
    );
}

#[test]
fn a_relative_library_path_is_unreadable_and_says_why() {
    use sharerr_core::config::{LibraryConfig, LibraryKind};
    let outcome = check_library(&LibraryConfig {
        path: std::path::PathBuf::from("relative/movies"),
        kind: LibraryKind::Movie,
    });
    assert!(
        matches!(&outcome, DirOutcome::Unreadable(reason) if reason.contains("absolute")),
        "got {outcome:?}"
    );
}

/// A source that is not an *arr app cannot have a client built for it;
/// the refusal is reported as a bad URL, since that is the only input.
#[tokio::test]
async fn a_source_with_no_api_is_reported_as_a_bad_url() {
    let url = Url::parse("http://127.0.0.1:9/").unwrap();
    let outcome = check_arr(MediaSource::Directory, Some(&url), key(), "sharerr").await;
    assert!(matches!(outcome, ArrOutcome::BadUrl(_)), "got {outcome:?}");
}

/// A status answer with no `appName` falls back to the source's own name,
/// and a tag walk that fails after the status answered is a failure
/// naming the cause, not a missing tag.
#[tokio::test]
async fn a_nameless_status_falls_back_and_a_failed_walk_is_a_failure() {
    let server = MockServer::start().await;
    mount(
        &server,
        "/api/v3/system/status",
        200,
        json!({ "version": "4.0.0.0" }),
    )
    .await;
    mount(
        &server,
        "/api/v3/tag",
        200,
        json!([{ "id": 3, "label": "sharerr" }]),
    )
    .await;
    mount(&server, "/api/v3/series", 500, json!({ "message": "boom" })).await;

    let outcome = check_arr(MediaSource::Sonarr, Some(&base(&server)), key(), "sharerr").await;

    let ArrOutcome::Failed(reason) = outcome else {
        panic!("got {outcome:?}");
    };
    assert!(reason.contains("series"), "{reason}");
}

#[test]
fn build_torrent_client_builds_an_rtorrent_client_from_a_password() {
    let url = Url::parse("http://localhost:8000/RPC2").unwrap();
    let client = build_torrent_client(
        TorrentBackend::Rtorrent,
        &url,
        Some("operator"),
        TorrentCredential::Password(SecretString::from(
            sharerr_testkit::secrets::fresh_password(),
        )),
    )
    .unwrap();
    assert_eq!(client.kind(), sharerr_client::ClientKind::Rtorrent);
}
