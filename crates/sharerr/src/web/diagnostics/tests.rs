#![allow(clippy::unwrap_used, clippy::expect_used)]

use sharerr_core::config::{GluetunConfig, LibraryConfig, LibraryKind, ServiceConfig};
use sharerr_store::runs::RunSummary;
use url::Url;

use super::*;

use super::super::web_state;

// ------------------------------------------------------- setup_steps()

fn friend(last_seen_at: Option<i64>) -> Peer {
    Peer {
        last_seen_at,
        ..crate::test_support::peer("Sam", sharerr_store::PeerScope::All)
    }
}

fn open_steps(steps: &[SetupStep]) -> Vec<&'static str> {
    steps
        .iter()
        .filter(|step| !step.done)
        .map(|step| step.label)
        .collect()
}

#[test]
fn a_fresh_install_has_every_step_open_and_names_the_app_missing_the_tag() {
    let sources = [(
        MediaSource::Sonarr,
        ArrOutcome::TagMissing {
            version: "4.0".to_owned(),
        },
    )];
    let steps = setup_steps(
        "sharerr",
        false,
        &sources,
        &checks::PathReport::default(),
        &[],
    );

    assert_eq!(open_steps(&steps).len(), steps.len());
    assert!(steps[1].hint.contains("in Sonarr"), "{}", steps[1].hint);
    assert_eq!(steps[2].hint, "Checked once something is tagged.");
}

#[test]
fn a_broken_mapping_and_an_unseen_friend_are_the_only_open_steps() {
    let paths = checks::PathReport {
        checked: 10,
        missing: vec!["/tv/a.mkv".into()],
        ..checks::PathReport::default()
    };
    let steps = setup_steps("sharerr", true, &[], &paths, &[friend(None)]);

    assert_eq!(
        open_steps(&steps),
        ["Path mapping resolves", "Their first pull seen"]
    );
    assert!(steps[2].hint.starts_with("1 of 10"), "{}", steps[2].hint);
}

#[test]
fn every_step_closes_once_a_friend_has_pulled_from_a_resolving_library() {
    let paths = checks::PathReport {
        checked: 10,
        ..checks::PathReport::default()
    };
    let steps = setup_steps("sharerr", true, &[], &paths, &[friend(Some(1))]);

    assert!(open_steps(&steps).is_empty());
}

/// A `RunRow` at the given scale, with only the fields the strip reads set
/// to anything meaningful.
fn row(discovered: i64, changed: bool, failed: bool) -> RunRow {
    RunRow {
        when: format!("{discovered} ago"),
        when_absolute: String::new(),
        took: String::new(),
        summary: format!("{discovered} discovered"),
        failed,
        discovered,
        changed,
    }
}

/// Nothing to draw is `None` rather than an empty chart, so the template
/// omits the figure instead of rendering a zero-width box above the
/// empty-state message.
#[test]
fn run_chart_is_absent_when_there_are_no_runs() {
    assert_eq!(run_chart(&[]), None);
}

/// The rows arrive newest first because that is how the table reads; the
/// strip is a trend, so time has to run left to right. This is the one
/// thing about the layout that is easy to get backwards and impossible to
/// notice by eye once the bars are similar heights.
#[test]
fn run_chart_reverses_the_rows_so_the_newest_is_rightmost() {
    let chart = run_chart(&[row(100, true, false), row(50, false, false)]).unwrap();

    let [older, newer] = &chart.bars[..] else {
        panic!("expected two bars, got {}", chart.bars.len());
    };
    assert!(older.x < newer.x);
    // The 50-discovered run is the older one, so it is the shorter bar and
    // it is on the left.
    assert!(older.h < newer.h);
}

/// Height is relative to the tallest pass in the window, and the tallest
/// one fills the plot.
#[test]
fn run_chart_scales_bars_against_the_biggest_pass() {
    let chart = run_chart(&[row(400, false, false), row(200, false, false)]).unwrap();

    let [half, full] = &chart.bars[..] else {
        panic!("expected two bars");
    };
    assert_eq!(full.h, PLOT_H);
    assert_eq!(half.h, PLOT_H / 2);
    // Bars hang from a shared baseline, so a shorter one starts lower.
    assert!(half.y > full.y);
    assert_eq!(full.y + full.h, half.y + half.h);
}

/// A pass that discovered nothing still gets a mark. "A run happened and
/// found nothing" and "no run happened" are different facts, and a bar of
/// height zero would render them identically.
#[test]
fn run_chart_gives_an_empty_pass_a_visible_floor() {
    let chart = run_chart(&[row(300, false, false), row(0, false, true)]).unwrap();

    for bar in &chart.bars {
        assert!(bar.h >= MIN_BAR_H, "bar too short to see: {bar:?}");
    }
}

/// Every run at zero must not divide by zero on the way to the floor.
#[test]
fn run_chart_handles_every_pass_discovering_nothing() {
    let chart = run_chart(&[row(0, false, false), row(0, false, true)]).unwrap();

    assert!(chart.bars.iter().all(|bar| bar.h == MIN_BAR_H));
}

/// Failure outranks having changed something: a pass that added items and
/// then failed is a failure, and that is the one state the strip exists to
/// make findable.
#[test]
fn run_chart_states_rank_failure_over_change() {
    let chart = run_chart(&[
        row(10, false, false),
        row(10, true, false),
        row(10, true, true),
    ])
    .unwrap();

    let states: Vec<&str> = chart.bars.iter().map(|bar| bar.state).collect();
    // Reversed, so oldest first: failed, changed, quiet.
    assert_eq!(states, ["failed", "changed", "ok"]);
}

/// The tint is what makes a failure findable, and a failed pass is normally
/// the *shortest* bar on the strip because it broke before discovering
/// anything — so the tint has to key off the failure rather than off the
/// height, and it must not appear behind anything else.
#[test]
fn run_chart_tints_failed_runs_and_only_those() {
    let chart = run_chart(&[row(300, true, false), row(0, false, true)]).unwrap();

    let washed: Vec<bool> = chart.bars.iter().map(|bar| bar.wash).collect();
    assert_eq!(washed, [true, false]);
    // And the bar it sits behind is still telling the truth about scale.
    assert_eq!(chart.bars[0].h, MIN_BAR_H);
}

/// The tooltip is built from the row's own rendered strings rather than
/// re-derived from the counts, which is what stops the strip and the table
/// disagreeing about the same run.
#[test]
fn run_chart_titles_reuse_the_rows_own_wording() {
    let chart = run_chart(&[row(7, false, false)]).unwrap();

    assert_eq!(chart.bars[0].title, "7 ago — 7 discovered");
}

/// The box has to actually contain the bars — a viewBox narrower than the
/// last bar's right edge silently clips it.
#[test]
fn run_chart_box_contains_every_bar() {
    let chart = run_chart(&[
        row(400, false, false),
        row(1, false, false),
        row(80, true, false),
    ])
    .unwrap();

    for bar in &chart.bars {
        assert!(bar.x >= 0 && bar.x + bar.w <= chart.width, "{bar:?}");
        assert!(bar.y >= 0 && bar.y + bar.h <= chart.height, "{bar:?}");
    }
}

/// A `SwarmSample` with only the fields the strip reads set to anything
/// meaningful.
fn swarm_sample(sampled_at: i64, peers: i64) -> sharerr_store::SwarmSample {
    sharerr_store::SwarmSample {
        sampled_at,
        swarms: i64::from(peers > 0),
        peers,
        seeders: 0,
    }
}

#[test]
fn swarm_chart_is_absent_when_there_are_no_samples() {
    assert_eq!(swarm_chart(&[]), None);
}

/// Samples arrive oldest first already (unlike `RunRow`, which arrives
/// newest first) — see `swarm_sample_rows` — so the chart must not
/// reverse them a second time.
#[test]
fn swarm_chart_keeps_the_samples_oldest_first() {
    let chart = swarm_chart(&[swarm_sample(100, 1), swarm_sample(200, 5)]).unwrap();

    let [older, newer] = &chart.bars[..] else {
        panic!("expected two bars, got {}", chart.bars.len());
    };
    assert!(older.x < newer.x);
    assert!(older.h < newer.h, "the busier sample is the taller bar");
}

/// Zero-peer hours are still visible marks, not gaps — same reasoning as
/// `run_chart`'s floor under an empty pass.
#[test]
fn swarm_chart_gives_a_quiet_hour_a_visible_floor() {
    let chart = swarm_chart(&[swarm_sample(100, 0), swarm_sample(200, 10)]).unwrap();
    assert!(chart.bars[0].h >= SWARM_MIN_BAR_H);
}

/// A totally quiet window — every sample zero — must not divide by zero
/// scaling against a busiest-of-zero.
#[test]
fn swarm_chart_handles_a_totally_quiet_window() {
    let chart = swarm_chart(&[swarm_sample(100, 0), swarm_sample(200, 0)]).unwrap();
    for bar in &chart.bars {
        assert_eq!(bar.h, SWARM_MIN_BAR_H);
    }
    assert!(chart.summary.starts_with("No peers"), "{}", chart.summary);
}

#[test]
fn swarm_chart_summary_reports_the_latest_and_the_busiest() {
    let chart = swarm_chart(&[swarm_sample(100, 8), swarm_sample(200, 2)]).unwrap();
    assert!(chart.summary.contains('2'), "{}", chart.summary);
    assert!(chart.summary.contains('8'), "{}", chart.summary);
}

/// However many samples the window holds, the strip stays within its
/// fixed total width rather than growing past it the way `run_chart`'s
/// fixed-per-bar strip would.
#[test]
fn swarm_chart_box_contains_every_bar_within_the_fixed_width() {
    let samples: Vec<_> = (0..200).map(|i| swarm_sample(i, i % 7)).collect();
    let chart = swarm_chart(&samples).unwrap();

    assert!(chart.width <= SWARM_CHART_W, "{}", chart.width);
    for bar in &chart.bars {
        assert!(bar.x >= 0 && bar.x + bar.w <= chart.width, "{bar:?}");
        assert!(bar.y >= 0 && bar.y + bar.h <= chart.height, "{bar:?}");
    }
}

// ---------------------------------------------------------------- gather

/// A fresh instance — no sources, no vault, nothing on disk — must still
/// render a page rather than panicking. This is the state a container
/// boots into on its very first start.
#[tokio::test]
async fn gather_on_an_unconfigured_instance_degrades_gracefully() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    let state = web_state(serve);

    let data = gather(&state).await;

    // Only the torrent client line, which every install has — and with
    // no vault it reports the missing credential rather than probing.
    assert_eq!(data.services.len(), 1, "{:?}", data.services);
    assert_eq!(data.services[0].name, "Torrent client");
    assert!(!data.services[0].ok);
    assert!(!data.scanned);
    assert_eq!(data.rules, 0);
    assert_eq!(data.checked, 0);
    assert!(data.missing.is_empty());
    assert_eq!(data.more_missing, 0);
    assert!(data.invalid.is_empty());
    assert!(data.sample.is_none());
    // No missing/invalid paths at all is a healthy report, even though
    // nothing was actually checked.
    assert!(data.healthy);
    assert!(data.runs.is_empty());
    assert_eq!(data.gluetun.len(), 2);
    // `enabled` defaults to true for both pollers — it is independent of
    // whether a `control_url` is set, see `GluetunConfig::default`.
    assert!(data.gluetun[0].enabled);
    assert!(!data.gluetun[0].configured);
    assert!(data.gluetun[1].enabled);
}

/// A configured Sonarr URL with no master key set in this process finds
/// the vault unreadable rather than open — see CLAUDE.md's "no tier-1
/// fixture opens a real vault" rule, and `web/probe.rs`'s tests, which
/// document the same deterministic outcome. This still exercises a real
/// branch: `configured_sources` picking Sonarr up, the vault lookup
/// failing, and that rendering as an unhealthy service line rather than
/// a panic or a silently dropped source.
#[tokio::test]
async fn gather_reports_a_configured_arr_source_as_credential_unreadable() {
    let (dir, serve) = crate::state::fixtures::unconfigured();
    let config = Config {
        data_dir: dir.path().to_path_buf(),
        sonarr: Some(ServiceConfig {
            url: Url::parse("http://sonarr.example:8989").unwrap(),
        }),
        ..Config::default()
    };
    serve.replace_config(config).await;
    let state = web_state(serve);

    let data = gather(&state).await;

    assert_eq!(data.services.len(), 2);
    assert!(!data.services[1].ok, "{:?}", data.services[1]);
    assert_eq!(data.services[1].name, "Sonarr");
    // Nothing was discovered, so path checking has nothing to say either.
    assert!(!data.scanned);
    assert!(data.healthy);
}

/// A `[[library]]` pointed at a real directory is the one path through
/// `gather` that can be genuinely healthy without a vault: the file was
/// scanned from disk moments before `check_paths` re-stats it, so it is
/// always there.
#[tokio::test]
async fn gather_scans_a_real_library_and_reports_it_healthy() {
    let (dir, serve) = crate::state::fixtures::unconfigured();
    let media = tempfile::tempdir().unwrap();
    let library = sharerr_testkit::library::tv_library(media.path()).unwrap();

    let config = Config {
        data_dir: dir.path().to_path_buf(),
        library: vec![LibraryConfig {
            path: library.root.join("tv"),
            kind: LibraryKind::Tv,
        }],
        ..Config::default()
    };
    serve.replace_config(config).await;
    let state = web_state(serve);

    let data = gather(&state).await;

    assert_eq!(data.services.len(), 2);
    assert!(data.services[1].ok, "{:?}", data.services[1]);
    assert!(data.services[1].name.contains("library"));
    assert!(data.scanned);
    assert_eq!(data.checked, library.files.len());
    assert_eq!(data.readable, library.files.len());
    assert!(data.missing.is_empty());
    assert!(data.invalid.is_empty());
    assert!(data.healthy);
    let sample = data.sample.expect("a scanned library yields a sample");
    assert_eq!(sample.arr, sample.sharerr);
}

/// A `[[library]]` pointed at a directory that does not exist must be
/// named as broken, not silently skipped — this is `doctor`'s "does
/// nothing" failure mode, reachable from the web UI too.
#[tokio::test]
async fn gather_reports_a_missing_library_directory() {
    let (dir, serve) = crate::state::fixtures::unconfigured();
    let config = Config {
        data_dir: dir.path().to_path_buf(),
        library: vec![LibraryConfig {
            path: dir.path().join("does-not-exist"),
            kind: LibraryKind::Movie,
        }],
        ..Config::default()
    };
    serve.replace_config(config).await;
    let state = web_state(serve);

    let data = gather(&state).await;

    assert_eq!(data.services.len(), 2);
    assert!(!data.services[1].ok, "{:?}", data.services[1]);
    assert!(data.services[1].message.contains("does not exist"));
    // Nothing was discovered, so the scan flag stays false even though a
    // library is configured.
    assert!(!data.scanned);
}

/// The run history renders "still running" for an unfinished run and the
/// stored error for a failed one, newest first, capped at `RECENT_RUNS`
/// even when more rows exist.
#[tokio::test]
async fn gather_renders_run_history_and_caps_it_at_recent_runs() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    let store = serve
        .store()
        .await
        .expect("store opens with an empty vault");

    // More rows than RECENT_RUNS reports, so the cap actually bites.
    let total = RECENT_RUNS as usize + 3;
    for i in 0..total {
        let id = store.begin_run().await.unwrap();
        if i == total - 1 {
            // The most recent run: still in flight.
            continue;
        }
        let summary = if i == total - 2 {
            RunSummary {
                error: Some("could not reach sonarr".to_owned()),
                ..RunSummary::default()
            }
        } else {
            RunSummary {
                discovered: 4,
                added: 1,
                ..RunSummary::default()
            }
        };
        store.finish_run(id, &summary).await.unwrap();
    }

    let state = web_state(serve);
    let data = gather(&state).await;

    assert_eq!(data.runs.len(), RECENT_RUNS as usize);
    // Newest first: the last-inserted (unfinished) run leads.
    assert_eq!(data.runs[0].summary, "still running");
    assert!(!data.runs[0].failed);
    // The one before it recorded an error.
    assert!(data.runs[1].failed);
    assert_eq!(data.runs[1].summary, "could not reach sonarr");
    assert!(!data.runs[2].failed);
}

/// An observed endpoint must show up as both `current` and
/// `last_observed`, for whichever poller it belongs to — the two entries
/// must not be swapped or conflated.
#[tokio::test]
async fn gather_reflects_endpoint_observations_per_poller() {
    let (dir, serve) = crate::state::fixtures::unconfigured();
    let config = Config {
        data_dir: dir.path().to_path_buf(),
        gluetun: GluetunConfig {
            enabled: true,
            control_url: Some(Url::parse("http://127.0.0.1:8000").unwrap()),
            ..GluetunConfig::default()
        },
        ..Config::default()
    };
    serve.replace_config(config).await;
    serve
        .endpoint()
        .observe(Url::parse("http://tracker.example:9000").unwrap());
    serve
        .client_endpoint()
        .observe(Url::parse("http://client.example:9001").unwrap());
    let state = web_state(serve);

    let data = gather(&state).await;

    assert_eq!(data.gluetun.len(), 2);
    let tracker = &data.gluetun[0];
    assert!(tracker.enabled);
    assert!(tracker.configured);
    assert_eq!(
        tracker.current.as_deref(),
        Some("http://tracker.example:9000/")
    );
    assert!(tracker.last_observed.is_some());

    let client = &data.gluetun[1];
    // No `[gluetun_client]` configured, but it's still enabled by default
    // (independent of `control_url`), and the observation still shows —
    // the two pollers are independent.
    assert!(client.enabled);
    assert!(!client.configured);
    assert_eq!(
        client.current.as_deref(),
        Some("http://client.example:9001/")
    );
}

// -------------------------------------------------------- describe (arr)

#[test]
fn describe_covers_every_arr_outcome() {
    let config = Config::default();

    let cases: Vec<(ArrOutcome, bool)> = vec![
        (ArrOutcome::NotConfigured, false),
        (ArrOutcome::NoCredential, false),
        (
            ArrOutcome::CredentialUnreadable("no master key".to_owned()),
            false,
        ),
        (ArrOutcome::BadUrl("not a url".to_owned()), false),
        (
            ArrOutcome::Unreachable("connection refused".to_owned()),
            false,
        ),
        (ArrOutcome::AuthRejected, false),
        (ArrOutcome::Failed("500".to_owned()), false),
        (
            ArrOutcome::TagMissing {
                version: "4.0.0".to_owned(),
            },
            false,
        ),
        (
            ArrOutcome::TagUnused {
                version: "4.0.0".to_owned(),
            },
            true,
        ),
        (
            ArrOutcome::Ready {
                version: "4.0.0".to_owned(),
                app_name: "Sonarr".to_owned(),
                items: Vec::new(),
            },
            true,
        ),
    ];

    for (outcome, expect_ok) in cases {
        let line = describe(MediaSource::Sonarr, &config, &outcome);
        assert_eq!(line.ok, expect_ok, "{outcome:?} -> {line:?}");
        assert_eq!(line.name, "Sonarr");
        assert!(!line.message.is_empty());
    }
}

/// The distinction the whole module exists to preserve, reasserted at
/// the rendering layer: a missing tag and an unused one must not read
/// the same to an operator.
#[test]
fn describe_distinguishes_tag_missing_from_tag_unused() {
    let config = Config::default();

    let missing = describe(
        MediaSource::Radarr,
        &config,
        &ArrOutcome::TagMissing {
            version: "1.0".to_owned(),
        },
    );
    let unused = describe(
        MediaSource::Radarr,
        &config,
        &ArrOutcome::TagUnused {
            version: "1.0".to_owned(),
        },
    );

    assert_ne!(missing.message, unused.message);
    assert!(missing.message.contains("no tag named"));
    assert!(unused.message.contains("nothing carries"));
    // Both outcomes carry the version they were told, and both used to
    // discard it — leaving the page unable to say which *arr it reached.
    assert!(missing.message.contains("1.0"), "{}", missing.message);
    assert!(unused.message.contains("1.0"), "{}", unused.message);
}

/// "could not reach it" is only actionable next to the address that was
/// actually dialled — the cause is usually a typo visible in the URL.
#[test]
fn describe_carries_the_address_it_was_talking_to() {
    let config = Config {
        radarr: Some(ServiceConfig {
            url: Url::parse("http://radarr.example:7878").unwrap(),
        }),
        ..Config::default()
    };

    let line = describe(
        MediaSource::Radarr,
        &config,
        &ArrOutcome::Unreachable("connection refused".to_owned()),
    );

    assert!(line.url.contains("radarr.example:7878"), "{}", line.url);
}

/// A service with no section at all has no address to name, and must not
/// invent one — the line still has to render.
#[test]
fn an_unconfigured_service_reports_no_address() {
    let line = describe(
        MediaSource::Radarr,
        &Config::default(),
        &ArrOutcome::NotConfigured,
    );

    assert!(line.url.is_empty());
    assert!(!line.message.is_empty());
}

/// A library line is identified by its path, which is already the name —
/// a URL there would be a second, emptier identity.
#[test]
fn a_library_line_has_no_address() {
    let library = LibraryConfig {
        path: std::path::PathBuf::from("/media/tv"),
        kind: LibraryKind::Tv,
    };
    let line = describe_library(&library, &DirOutcome::Empty);

    assert!(line.url.is_empty());
}

#[test]
fn describe_names_a_healthy_service_with_its_file_count() {
    let config = Config {
        tag: "sharerr".to_owned(),
        ..Config::default()
    };
    let outcome = ArrOutcome::Ready {
        version: "4.0.15".to_owned(),
        app_name: "Sonarr".to_owned(),
        items: vec![sample_discovered(), sample_discovered()],
    };

    let line = describe(MediaSource::Sonarr, &config, &outcome);

    assert!(line.ok);
    assert!(line.message.contains('2'), "{}", line.message);
    assert!(line.message.contains("v4.0.15"), "{}", line.message);
}

fn sample_discovered() -> sharerr_core::Discovered {
    sharerr_core::Discovered {
        source: MediaSource::Sonarr,
        source_id: 1,
        file_id: 2,
        spec: sharerr_core::MediaSpec::Movie {
            title: "Gilded Ferry".to_owned(),
            year: Some(2019),
        },
        arr_path: std::path::PathBuf::from("/tv/Gilded Ferry/ep.mkv"),
        size: 2,
        ids: sharerr_core::ExternalIds::default(),
        media: None,
        scene_name: None,
        original_path: None,
        scene: None,
    }
}

// ------------------------------------------------------- describe_library

#[test]
fn describe_library_covers_every_dir_outcome() {
    let library = LibraryConfig {
        path: std::path::PathBuf::from("/media/tv"),
        kind: LibraryKind::Tv,
    };

    let cases: Vec<(DirOutcome, bool)> = vec![
        (DirOutcome::Missing, false),
        (DirOutcome::NotADirectory, false),
        (
            DirOutcome::Unreadable("permission denied".to_owned()),
            false,
        ),
        (DirOutcome::Empty, true),
        (
            DirOutcome::Ready {
                skipped: 0,
                items: vec![sample_discovered()],
            },
            true,
        ),
        (
            DirOutcome::Ready {
                skipped: 2,
                items: vec![sample_discovered()],
            },
            true,
        ),
    ];

    for (outcome, expect_ok) in cases {
        let line = describe_library(&library, &outcome);
        assert_eq!(line.ok, expect_ok, "{outcome:?} -> {line:?}");
        assert!(line.name.contains("/media/tv"));
    }
}

/// Skipped files are named as such rather than silently vanishing from
/// the count — an operator staring at "3 file(s)" when 5 exist on disk
/// would otherwise have no way to learn why.
#[test]
fn describe_library_mentions_skipped_files_only_when_there_are_any() {
    let library = LibraryConfig {
        path: std::path::PathBuf::from("/media/tv"),
        kind: LibraryKind::Tv,
    };

    let clean = describe_library(
        &library,
        &DirOutcome::Ready {
            skipped: 0,
            items: vec![sample_discovered()],
        },
    );
    assert!(!clean.message.contains("skipped"));

    let dirty = describe_library(
        &library,
        &DirOutcome::Ready {
            skipped: 2,
            items: vec![sample_discovered()],
        },
    );
    assert!(dirty.message.contains("2 skipped"));
}

// --------------------------------------------------------- endpoint_status

#[tokio::test]
async fn endpoint_status_reports_nothing_configured_and_never_observed() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();

    let row = endpoint_status(&serve, &Config::default(), GluetunTarget::Tracker).await;

    assert_eq!(row.label, display_label(GluetunTarget::Tracker));
    // `enabled` defaults to true — it's independent of `control_url`.
    assert!(row.enabled);
    assert!(!row.configured);
    assert!(row.current.is_none());
    assert!(row.last_observed.is_none());
    assert!(row.last_poll.is_none());
    assert!(row.last_success.is_none());
    assert!(row.last_error.is_none());
}

#[tokio::test]
async fn endpoint_status_reports_what_the_targets_poller_observed() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    let config = Config {
        gluetun_client: GluetunConfig {
            enabled: true,
            control_url: Some(Url::parse("http://127.0.0.1:8000").unwrap()),
            ..GluetunConfig::default()
        },
        ..Config::default()
    };
    serve
        .endpoint_for(GluetunTarget::Client)
        .observe(Url::parse("http://dynamic.example").unwrap());

    let row = endpoint_status(&serve, &config, GluetunTarget::Client).await;

    assert_eq!(row.label, display_label(GluetunTarget::Client));
    assert!(row.enabled);
    assert!(row.configured);
    assert_eq!(row.current.as_deref(), Some("http://dynamic.example/"));
    let observed = row.last_observed.expect("an observation was recorded");
    assert!(
        observed.starts_with("http://dynamic.example/"),
        "{observed}"
    );
}

// --------------------------------------------------------- recent_run_rows

/// A store that cannot open — an unwritable `data_dir` — must degrade to
/// an empty run history rather than fail the whole page.
#[tokio::test]
async fn recent_run_rows_is_empty_when_the_store_cannot_open() {
    let (dir, serve) = crate::state::fixtures::unconfigured();
    // A file where the store would need to create a directory: `create_dir_all`
    // fails deterministically, regardless of which user runs the test.
    let blocker = dir.path().join("blocker");
    std::fs::write(&blocker, b"not a directory").unwrap();
    let config = Config {
        data_dir: blocker.join("data"),
        ..Config::default()
    };
    serve.replace_config(config).await;
    let state = web_state(serve);

    let runs = recent_run_rows(&state).await;

    assert!(runs.is_empty());
}

// ------------------------------------------------- torrent_client_line

use sharerr_testkit::mock::base_url;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn transmission_config(url: &Url) -> Config {
    Config {
        torrent_backend: sharerr_core::config::TorrentBackend::Transmission,
        transmission: sharerr_core::config::TransmissionConfig {
            url: url.clone(),
            ..Default::default()
        },
        ..Config::default()
    }
}

/// A vault reader that answers every key with a password — Transmission
/// authenticates with one, so the check gets past credential resolution
/// and on to the wire.
#[allow(clippy::unnecessary_wraps, reason = "matches the reader's signature")]
fn password(_: &'static str) -> Result<Option<SecretString>, String> {
    Ok(Some(SecretString::from("pw")))
}

async fn transmission_answering(status: u16, body: serde_json::Value) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/transmission/rpc"))
        .respond_with(ResponseTemplate::new(status).set_body_json(body))
        .mount(&server)
        .await;
    server
}

#[tokio::test]
async fn torrent_client_line_names_a_reachable_client_with_its_version() {
    let server = transmission_answering(
        200,
        serde_json::json!({ "result": "success", "arguments": { "version": "4.0.5" } }),
    )
    .await;
    let line = torrent_client_line(&transmission_config(&base_url(&server)), &password).await;
    assert!(line.ok, "{line:?}");
    assert!(line.message.contains("4.0.5"), "{line:?}");
    assert_eq!(line.name, "Torrent client");
}

#[tokio::test]
async fn torrent_client_line_reports_a_rejected_credential() {
    let server = transmission_answering(401, serde_json::json!({})).await;
    let line = torrent_client_line(&transmission_config(&base_url(&server)), &password).await;
    assert!(!line.ok);
    assert!(line.message.contains("rejected the credential"), "{line:?}");
}

#[tokio::test]
async fn torrent_client_line_reports_a_server_error_as_failed() {
    let server = transmission_answering(500, serde_json::json!({})).await;
    let line = torrent_client_line(&transmission_config(&base_url(&server)), &password).await;
    assert!(!line.ok);
    assert!(line.message.starts_with("failed:"), "{line:?}");
}

#[tokio::test]
async fn torrent_client_line_reports_nothing_listening_as_unreachable() {
    let url = sharerr_testkit::net::closed_url();
    let line = torrent_client_line(&transmission_config(&url), &password).await;
    assert!(!line.ok);
    assert!(line.message.starts_with("could not reach it:"), "{line:?}");
}

#[tokio::test]
async fn torrent_client_line_reports_an_unreadable_vault_as_such() {
    let sealed = |_: &'static str| Err::<Option<SecretString>, _>("vault sealed".to_owned());
    let line = torrent_client_line(&Config::default(), &sealed).await;
    assert!(!line.ok);
    assert_eq!(line.message, "credential unreadable: vault sealed");
}

#[tokio::test]
async fn torrent_client_line_reports_a_url_the_client_cannot_use_as_misconfigured() {
    let config = Config {
        qbittorrent: sharerr_core::config::QbitConfig {
            url: Url::parse("file:///not-a-host").unwrap(),
            ..Default::default()
        },
        ..Config::default()
    };
    let line = torrent_client_line(&config, &password).await;
    assert!(!line.ok);
    assert!(line.message.starts_with("misconfigured:"), "{line:?}");
}

// ------------------------------------------------------ lighthouse_view

/// A configured lighthouse the poller has not reached yet has no row, and
/// a short row list is itself unhealthy — see the function's own comment.
#[tokio::test]
async fn lighthouse_view_is_unhealthy_until_every_configured_lighthouse_has_reported() {
    let (_dir, serve) = crate::state::fixtures::unconfigured();
    let state = web_state(serve);

    assert!(lighthouse_view(&state, &Config::default()).await.is_none());

    let config = Config {
        lighthouse: sharerr_core::config::LighthouseConfig {
            urls: vec![Url::parse("https://beacon.example/").unwrap()],
            ..Default::default()
        },
        ..Config::default()
    };
    let view = lighthouse_view(&state, &config)
        .await
        .expect("one lighthouse is configured");
    assert_eq!(view.configured, 1);
    assert!(view.rows.is_empty());
    assert!(!view.healthy);
    assert!(view.last_pass.is_none());
    assert_eq!(view.lookups_attempted, 0);
}

#[test]
fn run_chart_titles_a_quiet_run_with_its_time_alone() {
    let quiet = RunRow {
        summary: String::new(),
        ..row(0, false, false)
    };
    // Rows arrive newest first and the strip draws oldest first.
    let chart = run_chart(&[quiet, row(3, true, false)]).unwrap();
    assert_eq!(chart.bars[0].title, "3 ago — 3 discovered");
    assert_eq!(chart.bars[1].title, "0 ago");
}

/// The history strips are empty, not an error, whether the database
/// never opened or stopped answering: the rest of the page still has a
/// useful answer without them.
#[tokio::test]
async fn run_history_and_swarm_samples_are_empty_when_the_store_fails() {
    let (_dir, serve) = crate::state::fixtures::store_closed().await;
    let state = crate::web::web_state(serve);
    assert!(recent_run_rows(&state).await.is_empty());
    assert!(swarm_sample_rows(&state).await.is_empty());

    let (_dir, serve) = crate::state::fixtures::store_unopenable();
    let state = crate::web::web_state(serve);
    assert!(recent_run_rows(&state).await.is_empty());
    assert!(swarm_sample_rows(&state).await.is_empty());
}

/// A vault that would not open answers every key with the one reason.
#[test]
fn secret_reader_relays_a_failed_vault_open_for_every_key() {
    let read = secret_reader(Err("no master key".to_owned()));
    for key in ["sonarr.api_key", "radarr.api_key"] {
        assert_eq!(read(key).err().as_deref(), Some("no master key"));
    }
}
