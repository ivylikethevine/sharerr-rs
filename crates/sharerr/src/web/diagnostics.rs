//! The health checks folded into the combined status/diagnostics page: does
//! the library actually resolve?
//!
//! `doctor` answers this from a shell. The settings page's "Test connection"
//! buttons deliberately do not — they answer a one-line question about one
//! service, while path resolution needs a full discovery walk plus a look at
//! the filesystem. Without this page, the check most likely to explain
//! "sharerr does nothing" was the one an operator who never opens a terminal
//! could not run.
//!
//! The checking is shared with `doctor` via [`crate::checks`]; this module
//! only gathers — the status page renders it together with the glance, since
//! both answer "is this instance healthy" at different levels of detail and
//! a second page to click through to answered no one's question.

use secrecy::SecretString;
use sharerr_core::{Config, MediaSource};
use sharerr_store::Peer;

use super::WebState;
use super::peers::ago;
use super::templates::{
    DiagnosticsData, EndpointStatus, LighthouseRow, LighthouseView, RunBar, RunChart, RunRow,
    SampleRow, ServiceLine, SetupStep, SwarmBar, SwarmChart,
};
use crate::checks::{self, ArrOutcome, ClientOutcome, DirOutcome};
use crate::gluetun::GluetunTarget;

/// How many problem paths to name before summarising the rest.
///
/// A library with a broken mapping has *every* file broken, and a page listing ten
/// thousand of them buries the advice that would fix it.
const MAX_LISTED: usize = 20;

/// How many past runs to show. The status page's glance already answers "is
/// the *last* sync healthy"; this answers "is that typical", which needs a
/// few rather than one — enough to see a pattern, not so many the page reads
/// like a log dump.
const RECENT_RUNS: i64 = 10;

/// Run every health check and return the results, unrendered — [`super::status_page`]
/// folds this into the combined page alongside the glance and the banners.
pub(super) async fn gather(state: &WebState) -> DiagnosticsData {
    let config = state.serve.config().await;

    // One vault open for the whole page. Opening it derives the key with Argon2 —
    // ~16ms of solid CPU, more on ARM — so paying that once per configured
    // service turned this into the most expensive page in the UI.
    let api_key = secret_reader(state.serve.open_vault().await);

    // Shared with `web::topology::gather` — see `checks::snapshot`'s docs for
    // why the arr probes, library scan, and path check live there instead of
    // being duplicated per page. The run history and the two poller rows do
    // not depend on it, so they are gathered alongside rather than after.
    let config = &config;
    let (snapshot, torrent_client, runs, swarm_samples, friends, tracker, client) = tokio::join!(
        checks::snapshot(config, &api_key),
        torrent_client_line(config, &api_key),
        recent_run_rows(state),
        swarm_sample_rows(state),
        active_friends(state),
        endpoint_status(&state.serve, config, GluetunTarget::Tracker),
        endpoint_status(&state.serve, config, GluetunTarget::Client),
    );
    let gluetun = vec![tracker, client];
    let checks::Snapshot {
        sources,
        libraries,
        paths,
    } = snapshot;

    let setup = setup_steps(&config.tag, torrent_client.ok, &sources, &paths, &friends);

    // The client leads: it is the one service every install has, and the
    // one whose absence stops everything else from mattering.
    let mut services = vec![torrent_client];
    services.extend(
        sources
            .iter()
            .map(|(kind, outcome)| describe(*kind, config, outcome)),
    );
    match &libraries {
        checks::LibraryScan::Scanned(scanned) => {
            services.extend(
                scanned
                    .iter()
                    .map(|(library, outcome)| describe_library(library, outcome)),
            );
        }
        checks::LibraryScan::Panicked(err) => {
            // A panicked scan must not make a configured [[library]] install
            // look identical to one with no libraries at all.
            services.push(ServiceLine {
                name: "library".to_owned(),
                message: format!("the scan did not complete: {err}"),
                ok: false,
                url: String::new(),
            });
        }
    }

    // `paths.checked` is `discovered.len()` from `checks::snapshot` — nonzero
    // exactly when either phase found something.
    let scanned = paths.checked > 0;
    let more_missing = paths.missing.len().saturating_sub(MAX_LISTED);

    DiagnosticsData {
        services,
        scanned,
        rules: paths.rules,
        checked: paths.checked,
        unmapped: paths.unmapped,
        missing: paths
            .missing
            .iter()
            .take(MAX_LISTED)
            .map(|path| path.display().to_string())
            .collect(),
        more_missing,
        missing_total: paths.missing.len(),
        invalid: paths.invalid.iter().take(MAX_LISTED).cloned().collect(),
        readable: paths.readable(),
        healthy: !paths.is_failure(),
        sample: paths.sample.as_ref().map(|sample| SampleRow {
            arr: sample.arr.display().to_string(),
            sharerr: sample.sharerr.display().to_string(),
            qbit: sample.qbit.display().to_string(),
        }),
        gluetun,
        run_chart: run_chart(&runs),
        runs,
        swarm_chart: swarm_chart(&swarm_samples),
        lighthouse: lighthouse_view(state, config).await,
        setup,
    }
}

/// Unrevoked friends, or none when the store will not answer — same
/// empty-on-error tolerance as [`recent_run_rows`].
async fn active_friends(state: &WebState) -> Vec<Peer> {
    let Ok(store) = state.serve.store().await else {
        return Vec::new();
    };
    store.active_peers().await.unwrap_or_default()
}

/// The setup checklist, read off checks this page already ran rather than
/// probing anything again.
fn setup_steps(
    tag: &str,
    client_ok: bool,
    sources: &[(MediaSource, ArrOutcome)],
    paths: &checks::PathReport,
    friends: &[Peer],
) -> Vec<SetupStep> {
    // A tag that is missing or unused names the app to fix; otherwise the
    // hint covers every way content reaches sharerr.
    let tag_hint = sources
        .iter()
        .find_map(|(kind, outcome)| {
            let app = super::settings::title_case(kind.as_str());
            match outcome {
                ArrOutcome::TagMissing { .. } => Some(format!(
                    "Create a tag named {tag:?} in {app} and apply it to what you want to share."
                )),
                ArrOutcome::TagUnused { .. } => Some(format!(
                    "Apply the {tag:?} tag in {app} to what you want to share."
                )),
                _ => None,
            }
        })
        .unwrap_or_else(|| {
            format!(
                "Tag something {tag:?} in a connected *arr app, or add a [[library]] directory."
            )
        });

    let broken = paths.missing.len() + paths.invalid.len();
    let paths_hint = if paths.checked == 0 {
        "Checked once something is tagged.".to_owned()
    } else {
        format!(
            "{broken} of {} tagged file(s) do not resolve; see Path mapping below.",
            paths.checked
        )
    };

    vec![
        SetupStep {
            label: "Torrent client reachable",
            done: client_ok,
            hint: "See Services below; its address and credential are saved under Settings."
                .to_owned(),
            href: "/settings",
        },
        SetupStep {
            label: "Something tagged to share",
            done: paths.checked > 0,
            hint: tag_hint,
            href: "",
        },
        SetupStep {
            label: "Path mapping resolves",
            done: paths.checked > 0 && !paths.is_failure(),
            hint: paths_hint,
            href: "",
        },
        SetupStep {
            label: "A friend added",
            done: !friends.is_empty(),
            hint: "Add one and hand them the feed URL and their key.".to_owned(),
            href: "/peers",
        },
        SetupStep {
            label: "Their first pull seen",
            done: friends.iter().any(|peer| peer.last_seen_at.is_some()),
            hint: "Marked the first time a friend's Prowlarr uses their key.".to_owned(),
            href: "/peers",
        },
    ]
}

/// The row heading for one gluetun poller, as the status page words it.
fn display_label(target: GluetunTarget) -> &'static str {
    match target {
        GluetunTarget::Tracker => "Tracker/feed",
        GluetunTarget::Client => "Torrent client",
    }
}

/// A vault open (or its failure), wrapped as the `secret` reader `checks` takes.
///
/// Opening the vault derives the key with Argon2 — ~16ms of solid CPU, more
/// on ARM — so a page or badge that needs several secrets opens it once and
/// reads through this rather than going through `WebState::secret` per key.
/// A vault that would not open answers every read with the same reason.
pub(super) fn secret_reader(
    vault: Result<sharerr_store::Vault, String>,
) -> impl Fn(&'static str) -> Result<Option<SecretString>, String> {
    move |key: &'static str| match &vault {
        Ok(vault) => vault.get(key).map_err(|err| err.to_string()),
        Err(reason) => Err(reason.clone()),
    }
}

/// What the lighthouse poller is doing, or `None` when none is configured.
///
/// Reads the running poller's own record rather than probing anything: a
/// lighthouse is contacted on a 15-minute timer, and dialling one from a page
/// load would report on a request the poller never made.
async fn lighthouse_view(
    state: &WebState,
    config: &sharerr_core::config::Config,
) -> Option<LighthouseView> {
    let configured = config.lighthouse.urls.len();
    if configured == 0 {
        return None;
    }

    let snapshot = state.serve.lighthouse_status().snapshot().await;
    let rows: Vec<LighthouseRow> = snapshot
        .lighthouses
        .iter()
        .map(|(url, report)| LighthouseRow {
            url: url.clone(),
            last_success: report.last_success_at.map(ago),
            last_error: report.last_error.clone(),
        })
        .collect();

    // Healthy means every configured lighthouse has accepted a report and none
    // is currently failing. A URL the poller has not reached yet has no row at
    // all, so a short row list is itself a failure to report — which is why
    // this compares against `configured` rather than against `rows.len()`.
    let accepting = rows
        .iter()
        .filter(|row| row.last_success.is_some() && row.last_error.is_none())
        .count();

    Some(LighthouseView {
        configured,
        last_pass: snapshot.last_pass_at.map(ago),
        healthy: accepting == configured,
        rows,
        last_recovery: snapshot.last_recovery_at.map(ago),
        last_recovery_peer: snapshot.last_recovery_peer.clone(),
        lookups_attempted: snapshot.lookups_attempted,
    })
}

/// The last few sync runs, newest first — "is the last one healthy" is the
/// status page's glance; this is "is that typical", which needs more than
/// one data point. Empty (not an error) when the store is unavailable — the
/// rest of this page still has a useful answer without it.
async fn recent_run_rows(state: &WebState) -> Vec<RunRow> {
    let Ok(store) = state.serve.store().await else {
        return Vec::new();
    };
    let Ok(runs) = store.recent_runs(RECENT_RUNS).await else {
        return Vec::new();
    };

    runs.into_iter()
        .map(|run| {
            let Some(finished_at) = run.finished_at else {
                return RunRow {
                    when: ago(run.started_at),
                    when_absolute: super::peers::absolute(run.started_at),
                    // Nothing to measure to yet, and "0s" would read as a run
                    // that finished instantly rather than one still going.
                    took: String::new(),
                    summary: "still running".to_owned(),
                    failed: false,
                    // Its counts are still being accumulated, so anything read
                    // off them now would be a number that shrinks on reload.
                    discovered: 0,
                    changed: false,
                };
            };
            let (summary, failed) = run.summary.describe(true);
            RunRow {
                when: ago(finished_at),
                when_absolute: super::peers::absolute(finished_at),
                took: super::peers::took(run.started_at, finished_at),
                summary,
                failed,
                discovered: run.summary.discovered,
                changed: run.summary.added > 0 || run.summary.unshared > 0,
            }
        })
        .collect()
}

/// Every kept hourly swarm-activity sample (a fortnight by default), oldest
/// first — same empty-on-error tolerance as [`recent_run_rows`].
async fn swarm_sample_rows(state: &WebState) -> Vec<sharerr_store::SwarmSample> {
    let Ok(store) = state.serve.store().await else {
        return Vec::new();
    };
    store
        .recent_swarm_samples(store.retention().swarm_samples)
        .await
        .unwrap_or_default()
}

/// One bar's width, and the gap to the next.
const BAR_W: i32 = 24;
const BAR_GAP: i32 = 8;
/// How tall the tallest bar is drawn. The strip sits above a table it
/// summarises, so it is deliberately short — this is a shape to glance at, not
/// a chart to read values off.
const PLOT_H: i32 = 56;
/// Floor under every bar, so a pass that discovered nothing — or failed before
/// it could scan — is still a visible, hoverable mark rather than a gap. A run
/// that happened and found nothing is a different fact from no run at all, and
/// the strip has to be able to show both.
const MIN_BAR_H: i32 = 3;
/// Headroom above the tallest bar, so it does not sit flush against the edge.
const PAD_TOP: i32 = 4;

/// Lays out the run history as a bar strip: one bar per run, height by how much
/// the pass discovered, colour by what it did.
///
/// **Time runs left to right**, so this reverses the rows — they arrive newest
/// first, which is right for a table you read top-down and wrong for a strip
/// you read as a trend.
///
/// Height encodes `discovered` and nothing else. It is tempting to segment each
/// bar by added/unshared/failed, but those do not partition it: `unshared`
/// counts items that were *not* discovered this pass (they lost the tag), and
/// `failed` merges failed items with whole sources that could not be scanned,
/// which is not an item count at all. Stacking them inside a discovered-height
/// bar would draw a part-of relationship the data does not have. So magnitude
/// is the scale of the pass, the three states below carry the outcome, and the
/// exact counts stay in the table underneath where they can be read properly.
pub(crate) fn run_chart(runs: &[RunRow]) -> Option<RunChart> {
    if runs.is_empty() {
        return None;
    }

    let tallest = runs.iter().map(|run| run.discovered).max().unwrap_or(0);
    let count = i32::try_from(runs.len()).unwrap_or(i32::MAX);

    let bars = runs
        .iter()
        .rev()
        .enumerate()
        .map(|(index, run)| {
            let index = i32::try_from(index).unwrap_or(i32::MAX);
            let h = bar_height(run.discovered as f64, tallest as f64, PLOT_H, MIN_BAR_H);
            RunBar {
                x: index * (BAR_W + BAR_GAP),
                y: PAD_TOP + PLOT_H - h,
                w: BAR_W,
                h,
                state: if run.failed {
                    "failed"
                } else if run.changed {
                    "changed"
                } else {
                    "ok"
                },
                wash: run.failed,
                title: if run.summary.is_empty() {
                    run.when.clone()
                } else {
                    format!("{} — {}", run.when, run.summary)
                },
            }
        })
        .collect();

    Some(RunChart {
        bars,
        width: count * BAR_W + (count - 1) * BAR_GAP,
        height: PAD_TOP + PLOT_H,
    })
}

/// One bar's height, scaled against the tallest. Every bar sits at the floor
/// until one has a value, rather than dividing by zero to get there.
fn bar_height(value: f64, tallest: f64, plot: i32, floor: i32) -> i32 {
    let scaled = if tallest > 0.0 {
        (value / tallest * f64::from(plot)).round() as i32
    } else {
        0
    };
    scaled.clamp(floor, plot)
}

/// Fixed total width for the swarm-history strip, however many samples it
/// holds — see [`crate::web::templates::SwarmChart`]'s own doc for why this
/// differs from the run-history strip's fixed per-bar width and gap above.
const SWARM_CHART_W: i32 = 600;
/// How tall the busiest sample is drawn — a glance-height shape, same
/// reasoning as [`PLOT_H`].
const SWARM_CHART_H: i32 = 48;
/// Floor under every bar, so an hour that was genuinely quiet is still a
/// visible, hoverable mark rather than a gap — same reasoning as
/// [`MIN_BAR_H`], adapted to a shorter chart.
const SWARM_MIN_BAR_H: i32 = 2;

/// Lays out up to a fortnight of hourly swarm samples as a contiguous bar
/// strip, oldest to newest, scaled against the busiest sample in the window.
pub(crate) fn swarm_chart(samples: &[sharerr_store::SwarmSample]) -> Option<SwarmChart> {
    let newest = samples.last()?;
    let busiest = samples.iter().map(|s| s.peers).max().unwrap_or(0);
    let count = i32::try_from(samples.len()).unwrap_or(i32::MAX);
    // At least one pixel per bar even if the window somehow held more
    // samples than the strip is wide — dividing to zero would draw nothing.
    let w = (SWARM_CHART_W / count).max(1);

    let bars = samples
        .iter()
        .enumerate()
        .map(|(index, sample)| {
            let index = i32::try_from(index).unwrap_or(i32::MAX);
            let h = bar_height(
                sample.peers as f64,
                busiest as f64,
                SWARM_CHART_H,
                SWARM_MIN_BAR_H,
            );
            SwarmBar {
                x: index * w,
                y: SWARM_CHART_H - h,
                w,
                h,
                title: format!(
                    "{} — {} peer(s), {} seeder(s), {} torrent(s)",
                    super::peers::absolute(sample.sampled_at),
                    sample.peers,
                    sample.seeders,
                    sample.swarms
                ),
            }
        })
        .collect();

    let summary = if newest.peers > 0 {
        format!(
            "{} peer(s) as of the last sample; the busiest sample in this window saw {busiest}.",
            newest.peers
        )
    } else {
        format!("No peers as of the last sample; the busiest sample in this window saw {busiest}.")
    };

    Some(SwarmChart {
        bars,
        width: count * w,
        height: SWARM_CHART_H,
        summary,
    })
}

/// The torrent client's line in the services list: sign in and read its
/// version, the same probe `doctor` and the topology page run. Reachable
/// *arr apps mean nothing if the client that seeds is not.
async fn torrent_client_line(
    config: &Config,
    secret: &impl Fn(&'static str) -> Result<Option<SecretString>, String>,
) -> ServiceLine {
    let backend = config.torrent_backend;
    let client = config.torrent_client_for(backend);
    let credential = checks::resolve_torrent_credential(&client, secret);
    let outcome = checks::check_client(backend, client.url, client.login, credential).await;

    let (message, ok) = match outcome {
        ClientOutcome::Ready { version, kind, .. } => {
            (format!("{kind} v{version} — reachable"), true)
        }
        ClientOutcome::NoCredential => (
            "no credential stored — save one under Settings".to_owned(),
            false,
        ),
        ClientOutcome::CredentialUnreadable(reason) => {
            (format!("credential unreadable: {reason}"), false)
        }
        ClientOutcome::BadUrl(reason) => (format!("misconfigured: {reason}"), false),
        ClientOutcome::Unreachable(reason) => (format!("could not reach it: {reason}"), false),
        ClientOutcome::AuthRejected => (
            "reachable, but it rejected the credential".to_owned(),
            false,
        ),
        ClientOutcome::Failed(reason) => (format!("failed: {reason}"), false),
    };
    ServiceLine {
        name: "Torrent client".to_owned(),
        message,
        ok,
        url: client.url.to_string(),
    }
}

/// One gluetun poller's row, pre-rendered for the template.
async fn endpoint_status(
    serve: &crate::state::ServeState,
    config: &Config,
    target: GluetunTarget,
) -> EndpointStatus {
    let gluetun_config = target.config(config);
    let endpoint = serve.endpoint_for(target);
    let snapshot = serve.gluetun_status(target).snapshot().await;
    EndpointStatus {
        label: display_label(target),
        enabled: gluetun_config.enabled,
        configured: gluetun_config.control_url.is_some(),
        current: endpoint.current().map(|base| base.to_string()),
        last_observed: super::settings::gluetun_last_observed(&endpoint),
        last_poll: snapshot.last_poll_at.map(ago),
        last_success: snapshot.last_success_at.map(ago),
        last_error: snapshot.last_error,
    }
}

/// One line per service, saying whether it contributed anything to the scan.
///
/// The wording is this page's own — the same outcome renders differently as a
/// settings badge — but the *conditions* come from `checks`, so this cannot drift
/// away from what `doctor` reports.
fn describe(kind: MediaSource, config: &Config, outcome: &ArrOutcome) -> ServiceLine {
    let (ok, message) = match outcome {
        ArrOutcome::Ready {
            version,
            items,
            app_name,
            ..
        } => (
            true,
            // The app's own name, so a Sonarr URL that actually answers as
            // Radarr is visible here rather than only in `doctor`.
            format!(
                "{} file(s) tagged {:?} ({app_name} v{version})",
                items.len(),
                config.tag
            ),
        ),
        ArrOutcome::TagUnused { version } => (
            true,
            format!(
                "connected, but nothing carries the {:?} tag yet (v{version})",
                config.tag
            ),
        ),
        ArrOutcome::TagMissing { version } => (
            false,
            format!(
                "no tag named {:?} exists there — create it first (v{version})",
                config.tag
            ),
        ),
        ArrOutcome::AuthRejected => (false, "the API key was rejected".to_owned()),
        ArrOutcome::Unreachable(reason) => (false, format!("could not reach it: {reason}")),
        ArrOutcome::NoCredential => (false, "no API key stored yet".to_owned()),
        ArrOutcome::CredentialUnreadable(reason) => (false, reason.clone()),
        ArrOutcome::BadUrl(reason) | ArrOutcome::Failed(reason) => (false, reason.clone()),
        ArrOutcome::NotConfigured => (false, "not configured".to_owned()),
    };

    ServiceLine {
        name: super::settings::title_case(kind.as_str()),
        message,
        ok,
        // Already in hand from the config this function was passed. A line
        // reading "could not reach it: connection refused" is far more
        // actionable next to the address that was actually dialled.
        url: config
            .service(kind)
            .map_or_default(|service| service.url.to_string()),
    }
}

/// One line per `[[library]]` directory, in this page's voice.
fn describe_library(
    library: &sharerr_core::config::LibraryConfig,
    outcome: &DirOutcome,
) -> ServiceLine {
    let (ok, message) = match outcome {
        DirOutcome::Ready { skipped: 0, items } => (
            true,
            format!("{} {} file(s)", items.len(), library.kind.as_str()),
        ),
        DirOutcome::Ready { skipped, items } => (
            true,
            format!(
                "{} {} file(s); {skipped} skipped — their names could not be classified",
                items.len(),
                library.kind.as_str()
            ),
        ),
        DirOutcome::Empty => (true, "empty — nothing to share yet".to_owned()),
        DirOutcome::Missing => (
            false,
            "does not exist as sharerr sees it — check the mount".to_owned(),
        ),
        DirOutcome::NotADirectory => (false, "not a directory".to_owned()),
        DirOutcome::Unreadable(reason) => (false, format!("could not scan: {reason}")),
    };

    ServiceLine {
        name: format!("library {}", library.path.display()),
        message,
        ok,
        // The path is the identity here, and it is already in `name`.
        url: String::new(),
    }
}

#[cfg(test)]
mod tests;
