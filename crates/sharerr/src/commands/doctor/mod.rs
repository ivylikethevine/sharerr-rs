//! `sharerr doctor` — check everything a sync depends on, before a sync needs it.
//!
//! Almost every way sharerr can fail is silent: a tag that does not exist, a path
//! mapping that does not apply, an API key that was stored with a trailing newline.
//! None of those raise an error at startup, and all of them produce the same
//! symptom — nothing happens. This command exists to turn each one into a specific,
//! actionable line of output.
//!
//! Every check runs even after an earlier one fails, so a single invocation reports
//! the full picture rather than the first problem. The exit code is non-zero when
//! anything failed, which makes it usable as a container healthcheck.

use anyhow::{Result, bail};

use crate::checks::{self, ArrOutcome, ClientOutcome, DirOutcome};
use secrecy::SecretString;
use sharerr_arr::Discovered;
use sharerr_client::error_chain;
use sharerr_core::config::{ServiceConfig, TorrentBackend, secret_keys};
use sharerr_core::{Config, MediaSource};
use sharerr_store::{Store, Vault};
use url::Url;

/// How many individual problem files to name before summarising the rest. A
/// library with a broken mapping has *every* file broken; printing all of them
/// buries the advice that would fix it.
const MAX_LISTED: usize = 5;

/// Every line the run produced, grouped by section, plus the counts the exit
/// code rests on. Text mode prints each line as it lands, so a slow check
/// (an unreachable host waiting out its timeout) still shows progress; JSON
/// mode prints nothing until [`Report::json`] renders the whole thing, since a
/// document cannot stream.
#[derive(Default)]
struct Report {
    failures: usize,
    warnings: usize,
    json: bool,
    sections: Vec<Section>,
}

/// One titled group of lines, as `--json` renders it.
#[derive(Default, serde::Serialize)]
struct Section {
    title: String,
    lines: Vec<Line>,
}

#[derive(serde::Serialize)]
struct Line {
    level: Level,
    message: String,
}

#[derive(Clone, Copy, serde::Serialize)]
#[serde(rename_all = "lowercase")]
enum Level {
    Ok,
    Info,
    Warn,
    Fail,
}

impl Report {
    fn section(&mut self, title: &str) {
        self.sections.push(Section {
            title: title.to_owned(),
            lines: Vec::new(),
        });
        if !self.json {
            println!("\n{title}");
        }
    }

    fn ok(&mut self, message: impl std::fmt::Display) {
        self.push(Level::Ok, message, "  [ok]   ");
    }

    fn info(&mut self, message: impl std::fmt::Display) {
        self.push(Level::Info, message, "         ");
    }

    /// A configuration summary line: `info` in JSON, flush with the section's
    /// margin in text, where the aligned `key:  value` columns do the work.
    fn line(&mut self, message: impl std::fmt::Display) {
        self.push(Level::Info, message, "  ");
    }

    fn warn(&mut self, message: impl std::fmt::Display) {
        self.warnings += 1;
        self.push(Level::Warn, message, "  [warn] ");
    }

    fn fail(&mut self, message: impl std::fmt::Display) {
        self.failures += 1;
        self.push(Level::Fail, message, "  [FAIL] ");
    }

    fn push(&mut self, level: Level, message: impl std::fmt::Display, prefix: &str) {
        let message = message.to_string();
        if !self.json {
            println!("{prefix}{message}");
        }
        if self.sections.is_empty() {
            self.sections.push(Section::default());
        }
        if let Some(section) = self.sections.last_mut() {
            section.lines.push(Line { level, message });
        }
    }

    /// The whole run as one document: the verdict and counts first, then
    /// every section in the order it ran. Pretty-printed, since the usual
    /// reader is a person piping it through `jq` once before scripting it.
    fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "ok": self.failures == 0,
            "failures": self.failures,
            "warnings": self.warnings,
            "sections": self.sections,
        })
    }
}

/// Prints up to [`MAX_LISTED`] items via `show`, then a "... and N more" line
/// for the rest — the truncation shape both `report_paths` overflow reports
/// share.
fn report_capped<T>(
    report: &mut Report,
    items: &[T],
    mut show: impl FnMut(&mut Report, &T),
    more_suffix: &str,
) {
    for item in items.iter().take(MAX_LISTED) {
        show(report, item);
    }
    if items.len() > MAX_LISTED {
        report.info(format!(
            "  ... and {} more{more_suffix}",
            items.len() - MAX_LISTED
        ));
    }
}

pub async fn run(
    config: &Config,
    config_error: Option<&str>,
    args: &crate::cli::DoctorArgs,
) -> Result<()> {
    let report = checks(config, config_error, args, None).await;
    if report.json {
        println!("{}", serde_json::to_string_pretty(&report.json())?);
    } else {
        println!();
    }
    summarize(report.failures, report.warnings, report.json)
}

/// The same checks as `doctor --json`, read-only (no `--fix`, no path
/// suggestions), for the management API's `GET /api/v1/doctor`, on `served`:
/// the store `serve` already holds, or why it would not open.
pub(crate) async fn json_report(
    config: &Config,
    config_error: Option<&str>,
    served: Result<Store, String>,
) -> serde_json::Value {
    let args = crate::cli::DoctorArgs {
        json: true,
        ..Default::default()
    };
    checks(config, config_error, &args, Some(served))
        .await
        .json()
}

/// Every check, in order. `args.json` holds the lines back instead of printing
/// them. `served` is a running instance's store; `None` opens one, as the CLI
/// does.
async fn checks(
    config: &Config,
    config_error: Option<&str>,
    args: &crate::cli::DoctorArgs,
    served: Option<Result<Store, String>>,
) -> Report {
    let fix = args.fix;
    let mut report = Report {
        json: args.json,
        ..Report::default()
    };

    report.section("configuration");
    // Reported as a check rather than bailing, so the rest of the picture is still
    // printed — and so the summary below explains why every subsequent line is
    // describing defaults instead of what the operator wrote.
    if let Some(error) = config_error {
        report.fail(error);
        report.info("everything below reflects built-in defaults, not this file");
    }
    config_summary(config, &mut report);

    report.section("vault");
    // Off the runtime: opening the vault is an Argon2 derivation, and a
    // running instance answers `/health` on the same runtime.
    let opened = {
        let config = config.clone();
        tokio::task::spawn_blocking(move || crate::secrets::open_vault(&config))
            .await
            .unwrap_or_else(|err| Err(anyhow::anyhow!("the vault task panicked: {err}")))
    };
    let (vault, torrent_credential) = check_vault(config, opened, &mut report);

    report.section("database");
    check_database(config, served, &mut report).await;

    // The *arr probes and the library scan run together, the walks off the
    // runtime, the same gather the diagnostics page renders.
    let stored = |key: &'static str| vault_credential(vault.as_ref(), key);
    let snapshot = checks::snapshot(config, &stored).await;

    let mut discovered = Vec::new();
    for (kind, outcome) in snapshot.sources {
        // `service()` is Some for everything `configured_sources` returned.
        let Some(service) = config.service(kind) else {
            continue;
        };
        report.section(kind.as_str());
        discovered.extend(
            report_arr(
                kind,
                service,
                config,
                outcome,
                vault.as_ref(),
                fix,
                &mut report,
            )
            .await,
        );
    }
    match snapshot.libraries {
        checks::LibraryScan::Scanned(scanned) => {
            for (library, outcome) in scanned {
                report.section(&format!("library {}", library.path.display()));
                discovered.extend(report_library(&library, outcome, &mut report));
            }
        }
        checks::LibraryScan::Panicked(reason) => {
            report.section("libraries");
            report.fail(format!("the library scan did not complete: {reason}"));
        }
    }
    if config.configured_sources().is_empty() && config.library.is_empty() {
        report.section("library sources");
        report
            .fail("no *arr app or [[library]] directory is configured — there is nothing to share");
    }

    report.section(config.torrent_backend.as_str());
    check_client(config, torrent_credential, fix, &mut report).await;

    // Independent of each other: a dual-VPN deployment keeps the torrent client behind
    // its own tunnel, and a broken client-tunnel key would otherwise never surface
    // here, only in `serve`'s live poller (see `web/diagnostics.rs`, which already
    // checks both).
    for (target, title) in [
        (crate::gluetun::GluetunTarget::Tracker, "gluetun"),
        (
            crate::gluetun::GluetunTarget::Client,
            "gluetun (torrent client)",
        ),
    ] {
        if let Some(control) = &target.config(config).control_url {
            report.section(title);
            check_gluetun(config, vault.as_ref(), target, control, &mut report).await;
        }
    }

    report.section("tracker");
    check_tracker(config, vault.as_ref(), &mut report);
    check_reachability(config, &mut report).await;

    report.section("paths");
    report_paths(config, &snapshot.paths, &mut report);

    if args.suggest_paths {
        report.section("path suggestions");
        suggest_paths(
            config,
            &discovered,
            args.search_root.as_deref(),
            &mut report,
        );
    }

    report
}

/// The exit-code decision, split out from [`run`] so the three outcomes can be
/// checked without driving a full check pass. `quiet` is JSON mode: the
/// document already carries the verdict, and a trailing line would break it
/// for whatever is parsing stdout.
fn summarize(failures: usize, warnings: usize, quiet: bool) -> Result<()> {
    match (failures, warnings) {
        (0, 0) => {
            if !quiet {
                println!("all checks passed");
            }
            Ok(())
        }
        (0, warnings) => {
            if !quiet {
                println!("all checks passed, {warnings} warning(s)");
            }
            Ok(())
        }
        (failures, warnings) => {
            bail!("{failures} check(s) failed, {warnings} warning(s)")
        }
    }
}

// ------------------------------------------------------------------ vault

/// Report on the vault `opened` and which keys it holds. Also hands back the
/// torrent client's resolved credential, so the client section can use the
/// one this section already diagnosed instead of resolving it a second time.
fn check_vault(
    config: &Config,
    opened: anyhow::Result<Vault>,
    report: &mut Report,
) -> (Option<Vault>, Option<checks::TorrentCredential>) {
    let vault = match opened {
        Ok(vault) => vault,
        Err(err) => {
            // `{:#}` renders anyhow's context chain, which already names the
            // vault path for an open failure and correctly does not for a
            // missing master key.
            report.fail(format!("{err:#}"));
            return (None, None);
        }
    };

    report.ok(format!("opened {}", config.vault_path().display()));

    // Report only which keys are present. Values are never printed, by design.
    // The password key follows the *configured* client — hardcoding qBittorrent's
    // would fail a perfectly good Transmission setup that never reads it.
    // The torrent client is satisfied by *either* of its credentials, so it is
    // checked as a pair rather than as two independent keys — demanding both would
    // fail an operator who moved to an API key and, correctly, cleared the
    // password they no longer use.
    let torrent_credential = check_torrent_credential(&vault, &config.torrent_client(), report);

    for key in config
        .configured_sources()
        .into_iter()
        .filter_map(secret_keys::credential_for)
    {
        if credential(Some(&vault), key, report).is_some() {
            report.ok(format!("{key} is set"));
        }
    }

    (Some(vault), torrent_credential)
}

/// Report on the credential the configured torrent client will authenticate with.
///
/// One report line, not two, because the keys are alternatives: whichever is
/// present is the one that will be used, and only the absence of *both* is a
/// problem worth failing on.
///
/// Which key wins is `checks::resolve_torrent_credential`'s decision, made
/// once for every caller; this only reports it. The resolved credential is
/// returned so `check_client` can authenticate with it.
fn check_torrent_credential(
    vault: &Vault,
    client: &sharerr_core::config::TorrentClientConfig<'_>,
    report: &mut Report,
) -> Option<checks::TorrentCredential> {
    let stored = |key: &'static str| -> Result<Option<SecretString>, String> {
        vault
            .get(key)
            .map_err(|err| format!("{key} could not be read: {}", error_chain(&err)))
    };

    match checks::resolve_torrent_credential(client, &stored) {
        Ok(Some(credential)) => {
            report.ok(format!("{} is set", client.credential.vault_key()));
            Some(credential)
        }
        Ok(None) => {
            fail_missing(report, client.credential.vault_key());
            None
        }
        Err(reason) => {
            report.fail(reason);
            None
        }
    }
}

/// How to supply a missing secret.
///
/// Names the web UI first and the CLI second, which is the order of least effort
/// since the UI needs no shell inside the container. Both write the same vault.
fn fix_hint(key: &str) -> String {
    format!("set it in Settings on the web UI, or run: sharerr vault set {key}")
}

/// Report that `key` is absent from the vault, with the fix.
fn fail_missing(report: &mut Report, key: &str) {
    report.fail(format!("{key} is missing — {}", fix_hint(key)));
}

/// A stored secret as [`checks::snapshot`] takes one, with this command's
/// wording for a vault that did not open or could not be read. An unreadable
/// key carries the cause chain: vault errors wrap a source (a decryption or
/// I/O failure), and that source is what tells the operator what to fix.
fn vault_credential(
    vault: Option<&Vault>,
    key: &'static str,
) -> Result<Option<SecretString>, String> {
    let Some(vault) = vault else {
        // The vault section already said why it could not be opened; do not
        // restate it, but do record that this check could not run.
        return Err(format!(
            "skipped: {key} is unreadable until the vault opens"
        ));
    };
    vault
        .get(key)
        .map_err(|err| format!("{key} could not be read: {}", error_chain(&err)))
}

/// Fetch an *optional* secret without reporting its absence.
///
/// For credentials that are alternatives rather than requirements: a missing API
/// key is not a fault when a password is configured, and saying so would turn a
/// correct setup into a failing report.
fn quiet_credential(vault: Option<&Vault>, key: &str) -> Option<SecretString> {
    vault?.get(key).ok().flatten()
}

/// Fetch a stored credential, reporting the precise reason it is unavailable —
/// **exactly once**. A read error and a missing entry have different fixes,
/// and reporting a decryption failure as a missing value sends the operator
/// the wrong way.
fn credential(
    vault: Option<&Vault>,
    key: &'static str,
    report: &mut Report,
) -> Option<SecretString> {
    match vault_credential(vault, key) {
        Ok(Some(value)) => Some(value),
        Ok(None) => {
            fail_missing(report, key);
            None
        }
        Err(reason) => {
            report.fail(reason);
            None
        }
    }
}

// ------------------------------------------------------------------ database

/// The database, opened here or, for a running instance, the one it serves
/// from: a second pool there would re-run the migrations on every call.
async fn check_database(
    config: &Config,
    served: Option<Result<Store, String>>,
    report: &mut Report,
) {
    let path = config.database_path();
    let opened = match served {
        Some(served) => served.map(|store| (store, "is open")),
        None => Store::open(&path, (&config.retention).into())
            .await
            .map(|store| (store, "opened, migrations applied"))
            .map_err(|err| error_chain(&err)),
    };
    match opened {
        Ok((store, how)) => {
            report.ok(format!("{} {how}", path.display()));
            match store.counts_by_state().await {
                Ok(counts) => {
                    let total: i64 = counts.iter().map(|(_, count)| count).sum();
                    report.info(format!("{total} item(s) on record"));
                }
                Err(err) => report.fail(format!("reading shared_items: {err}")),
            }
        }
        Err(reason) => report.fail(format!("{}: {reason}", path.display())),
    }
}

// ------------------------------------------------------------------ *arr

/// Report one *arr source's `outcome`, handing back the items it found.
async fn report_arr(
    kind: MediaSource,
    service: &ServiceConfig,
    config: &Config,
    outcome: ArrOutcome,
    vault: Option<&Vault>,
    fix: bool,
    report: &mut Report,
) -> Vec<Discovered> {
    // Only *arr apps reach here, and every *arr app has a vault key.
    let Some(key_name) = secret_keys::credential_for(kind) else {
        return Vec::new();
    };

    // `TagMissing` is the one mechanical case `--fix` can close here: creating
    // the tag turns it into `TagUnused` (or `Ready`, if content already carries
    // it by the time this runs) without a restart or a second invocation.
    if fix
        && let ArrOutcome::TagMissing { .. } = &outcome
        && let Some(credential) = quiet_credential(vault, key_name)
    {
        fix_missing_tag(kind, service, config, credential, report).await;
        return Vec::new();
    }

    // The rendering is this command's own — a terminal report in the third person,
    // where the web UI writes a badge in the second. What the two can no longer do
    // is disagree about which condition they found.
    match outcome {
        ArrOutcome::Ready {
            version,
            app_name,
            items,
        } => {
            report.ok(format!("{} responded ({app_name} {version})", service.url));
            report.ok(format!("{} file(s) tagged {:?}", items.len(), config.tag));
            // Whisparr v3 tags per movie or scene, like Radarr.
            let per_item =
                kind == MediaSource::Whisparr && sharerr_arr::whisparr_walks_like_radarr(&version);
            if kind.has_coarse_tagging() && !per_item {
                // Not a defect, but it surprises people: these apps have no
                // per-item tags, so tagging one thing shares its whole run.
                report.info(format!(
                    "note: {kind} tags are not per-item, so tagging one thing shares everything under it"
                ));
            }
            return items;
        }
        ArrOutcome::TagUnused { version } => {
            report.ok(format!("{} responded ({version})", service.url));
            report.warn(format!(
                "tag {:?} exists but nothing carries it — apply it to content you want to share",
                config.tag
            ));
        }
        // Distinct from TagUnused above: a tag that does not exist needs
        // creating, not applying.
        ArrOutcome::TagMissing { version } => {
            report.ok(format!("{} responded ({version})", service.url));
            report.fail(format!(
                "no tag named {:?} exists in {} — create it, then apply it to content",
                config.tag,
                kind.as_str()
            ));
        }
        ArrOutcome::AuthRejected => {
            report.fail(format!(
                "{} rejected the API key — check {key_name}",
                service.url
            ));
        }
        ArrOutcome::Unreachable(reason) => {
            report.fail(format!("{} could not be reached: {reason}", service.url));
        }
        ArrOutcome::NoCredential => fail_missing(report, key_name),
        ArrOutcome::BadUrl(reason)
        | ArrOutcome::Failed(reason)
        | ArrOutcome::CredentialUnreadable(reason) => report.fail(reason),
        // Unreachable from here: only configured sources are probed.
        ArrOutcome::NotConfigured => {}
    }
    Vec::new()
}

/// Create the configured tag in `kind`, for `check_arr`'s `--fix` path.
///
/// A tag that had to be created cannot yet carry any content, so there is nothing
/// new to walk this run: the operator still has to go and apply it, same as
/// [`ArrOutcome::TagUnused`] already says.
async fn fix_missing_tag(
    kind: MediaSource,
    service: &ServiceConfig,
    config: &Config,
    credential: SecretString,
    report: &mut Report,
) {
    let client = match sharerr_arr::ArrClient::new(kind, &service.url, credential) {
        Ok(client) => client,
        Err(err) => {
            report.fail(format!("could not create tag {:?}: {err}", config.tag));
            return;
        }
    };

    match client.create_tag(&config.tag).await {
        Ok(()) => {
            report.ok(format!("created tag {:?} in {}", config.tag, kind.as_str()));
            report.info("apply it to content there to start sharing it");
        }
        Err(err) => report.fail(format!("could not create tag {:?}: {err}", config.tag)),
    }
}

// ------------------------------------------------------------------ library

/// Report one `[[library]]` scan's `outcome`, handing back the items it found.
fn report_library(
    library: &sharerr_core::config::LibraryConfig,
    outcome: DirOutcome,
    report: &mut Report,
) -> Vec<Discovered> {
    match outcome {
        DirOutcome::Missing => {
            report.fail(format!(
                "{} does not exist as sharerr sees it — check the mount",
                library.path.display()
            ));
        }
        DirOutcome::NotADirectory => {
            report.fail(format!(
                "{} is not a directory — [[library]] shares a folder, not a file",
                library.path.display()
            ));
        }
        DirOutcome::Unreadable(reason) => {
            report.fail(format!("could not scan: {reason}"));
        }
        DirOutcome::Empty => {
            report.warn(format!(
                "no {} files found — anything placed here is shared automatically",
                library.kind.as_str()
            ));
        }
        DirOutcome::Ready { skipped, items } => {
            report.ok(format!(
                "{} {} file(s) found",
                items.len(),
                library.kind.as_str()
            ));
            if skipped > 0 {
                report.warn(format!(
                    "{skipped} file(s) skipped — their names carry nothing a release could \
                     advertise. Rename them the way a release is named"
                ));
            }
            report.info("note: no external ids — a friend's app matches these by name alone");
            return items;
        }
    }
    Vec::new()
}

// ------------------------------------------------------------ torrent client

/// Everything about whichever torrent client is configured.
///
/// Which one that is comes from `torrent_backend`. The section names in
/// `sharerr.toml` differ per client, so the URL, username and vault key are all
/// resolved together rather than assuming qBittorrent's.
///
/// `credential` is what the vault section resolved (see
/// `check_torrent_credential`); when it is `None` that section has already
/// said why — a missing key, an unreadable one, or a vault that would not
/// open — so this only records that the check could not run.
async fn check_client(
    config: &Config,
    credential: Option<checks::TorrentCredential>,
    fix: bool,
    report: &mut Report,
) {
    let settings = config.torrent_client();
    let (url, label) = (settings.url, settings.category);

    let Some(credential) = credential else {
        let key = settings.credential.vault_key();
        report.fail(format!(
            "skipped: {key} is unavailable — see the vault section above"
        ));
        return;
    };

    let checked_key = settings.credential.vault_key();
    let noun = credential.noun();

    // Shared with the web UI's "Test connection" button — see `crate::checks`. The
    // client comes back on success so the checks below do not re-authenticate.
    let client = match checks::check_client(
        config.torrent_backend,
        url,
        settings.login,
        Ok(Some(credential)),
    )
    .await
    {
        ClientOutcome::Ready {
            version,
            kind,
            client,
        } => {
            report.ok(format!("{url} responded ({kind} {version})"));
            if config.torrent_backend == TorrentBackend::Qbittorrent
                && checks::qbit_below_security_floor(&version)
            {
                let [major, minor, patch] = checks::QBIT_SECURITY_FLOOR;
                report.warn(format!(
                    "qBittorrent {version} predates {major}.{minor}.{patch}, which fixed a \
                     high-severity SSRF in the WebUI's redirect handling — upgrade it"
                ));
            }
            client
        }
        ClientOutcome::AuthRejected => {
            report.fail(format!("{url} rejected the {noun} — check {checked_key}"));
            return;
        }
        ClientOutcome::Unreachable(reason) => {
            report.fail(format!("{url} could not be reached: {reason}"));
            return;
        }
        ClientOutcome::BadUrl(reason)
        | ClientOutcome::Failed(reason)
        | ClientOutcome::CredentialUnreadable(reason) => {
            report.fail(reason);
            return;
        }
        // Unreachable: the credential was resolved above.
        ClientOutcome::NoCredential => return,
    };

    match client.list().await {
        Ok(torrents) => report.info(format!("{} torrent(s) in the client", torrents.len())),
        Err(err) => report.warn(format!("could not list torrents: {err}")),
    }

    check_category(client.as_ref(), label, fix, report).await;
}

/// Whether `label` is a category the client already knows, and — with `--fix`
/// — create it if not. Only qBittorrent has categories apart from the
/// torrents filed under them; other clients' labels need no creating.
///
/// Unlike a missing tag this is not a hard failure: a torrent adds fine under a
/// category qBittorrent has never seen, it simply will not appear in the
/// WebUI's own category list until one exists. Still worth naming, since "the
/// category picker is empty" is a real point of confusion for an operator who
/// has not looked at qBittorrent's own settings.
async fn check_category(
    client: &dyn sharerr_client::TorrentClient,
    label: &str,
    fix: bool,
    report: &mut Report,
) {
    if label.is_empty() {
        return;
    }

    let kind = client.kind();
    match client.has_category(label).await {
        Ok(None) => return,
        Ok(Some(true)) => {
            report.ok(format!("category {label:?} exists"));
            return;
        }
        Ok(Some(false)) => {}
        Err(err) => {
            report.warn(format!("could not list {kind}'s categories: {err}"));
            return;
        }
    }

    if !fix {
        report.warn(format!(
            "category {label:?} does not exist in {kind} yet — torrents still add \
             fine, but it will not appear in the WebUI's category list until created. \
             Re-run with --fix, or create it under Options -> Categories"
        ));
        return;
    }

    match client.create_category(label).await {
        Ok(()) => report.ok(format!("created category {label:?}")),
        Err(err) => report.fail(format!("could not create category {label:?}: {err}")),
    }
}

// ------------------------------------------------------------------ tracker

fn check_tracker(config: &Config, vault: Option<&Vault>, report: &mut Report) {
    // The one way the builtin tracker can look configured and still not work:
    // `doctor` and `sync` are one-shot commands, and the announce endpoint
    // only exists while `serve` is running.
    report.info(
        "announces are answered by `sharerr serve`; a one-shot sync builds \
         correct torrents whose announces fail until it is running",
    );

    if quiet_credential(vault, secret_keys::TRACKER_TOKEN_PREVIOUS).is_some() {
        report.info(
            "a previous announce token is still accepted alongside the current one — \
             finish the rotation from Settings once nothing needs the old one any more",
        );
    }

    match config.advertised_base() {
        Ok(Some(base)) => report.ok(format!(
            "advertised endpoint: {}",
            sharerr_core::endpoint::base_string(&base)
        )),
        Ok(None) if config.gluetun.is_active() => report.info(
            "no static advertised address — the endpoint is resolved from gluetun, \
             see the gluetun section above",
        ),
        Ok(None) => report.fail(
            "neither tracker.advertised_host nor tracker.advertised_url is set. sharerr \
             cannot guess the address friends reach it on, and a wrong guess produces \
             torrents nobody can announce to",
        ),
        Err(err) => report.fail(err.to_string()),
    }
}

/// What gluetun's control server says the world sees, next to what the config
/// advertises — the mismatch this catches is a hand-typed address the tunnel no
/// longer holds.
///
/// Runs against either tunnel a dual-VPN deployment might configure —
/// `target` picks `[gluetun]` (the tracker's) or `[gluetun_client]` (the
/// torrent client's own, independent of the tracker's) — the same
/// [`crate::gluetun::GluetunTarget`] the live poller in `serve` and
/// `web/diagnostics.rs` already distinguish between. Taking a target is what
/// keeps a broken `[gluetun_client]` key from producing a clean `doctor`
/// report while the live poller for it fails continuously.
async fn check_gluetun(
    config: &Config,
    vault: Option<&Vault>,
    target: crate::gluetun::GluetunTarget,
    control: &Url,
    report: &mut Report,
) {
    let credential = quiet_credential(vault, target.credential_key());
    let client = match crate::gluetun::GluetunClient::new(control, credential) {
        Ok(client) => client,
        Err(err) => {
            report.fail(format!("{err}"));
            return;
        }
    };

    let (ip_result, port_result) = tokio::join!(client.public_ip(), client.forwarded_port());

    let ip = match ip_result {
        Ok(ip) => {
            report.ok(format!("public IP per {control}: {ip}"));
            Some(ip)
        }
        Err(err) => {
            report.fail(format!("{err}"));
            None
        }
    };

    match port_result {
        Ok(port) => report.ok(format!(
            "forwarded port: {port} — the endpoint is resolved dynamically"
        )),
        Err(err) => report.warn(format!("{err}")),
    }

    // The mismatch worth naming: a static advertised host that is not the
    // tunnel's exit. A DNS name cannot be compared without resolving it, so only
    // literal addresses are checked. Only meaningful for the tracker's own
    // tunnel — `tracker.advertised_host` is what friends reach *this instance*
    // on, which the torrent client's separate tunnel has no bearing on.
    if target == crate::gluetun::GluetunTarget::Tracker
        && let Some(ip) = ip
        && let Some(host) = config.tracker.advertised_host.as_deref()
        && let Ok(advertised) = host.trim_matches(['[', ']']).parse::<std::net::IpAddr>()
        && advertised != ip
    {
        report.warn(format!(
            "tracker.advertised_host is {advertised}, but the tunnel's exit is {ip} — \
             torrents built with the static address cannot be announced to"
        ));
    }
}

/// Try to actually connect to the advertised endpoint.
///
/// From inside the namespace a closed forwarded port and a quiet swarm look
/// identical, so an answer either way is information: a completed TCP connect
/// proves the address routes back in, and a refused or timed-out one is worth a
/// warning rather than a failure — some networks cannot hairpin their own
/// public address even when it works from outside.
async fn check_reachability(config: &Config, report: &mut Report) {
    let base = match config.advertised_base() {
        Ok(Some(base)) => base,
        // Already reported by check_tracker.
        _ => return,
    };
    // An address with no host or port is `check_tracker`'s finding, not this one's:
    // nothing is dialled and nothing is said.
    let Ok(target) = checks::dial_target(&base) else {
        return;
    };

    match checks::check_reachable(Some(&base)).await {
        checks::ReachOutcome::Reachable => {
            report.ok(format!("{target} accepts TCP connections from here"));
        }
        checks::ReachOutcome::Refused(err) => report.warn(format!(
            "could not connect to {target}: {err}. If this instance cannot reach its \
             own public address (common behind NAT), verify the port from outside"
        )),
        checks::ReachOutcome::TimedOut => report.warn(format!(
            "connecting to {target} timed out. If this instance cannot reach its own \
             public address (common behind NAT), verify the port from outside"
        )),
        // An address with no host or port is `check_tracker`'s finding, not
        // this one's — as before, nothing is dialled and nothing is said.
        checks::ReachOutcome::NotConfigured | checks::ReachOutcome::Unusable(_) => {}
    }
}

/// The advertised endpoint rendered for a summary line: the address, or why
/// there is none.
fn describe_advertised(config: &Config) -> String {
    match config.advertised_base() {
        Ok(Some(base)) => sharerr_core::endpoint::base_string(&base),
        Ok(None) => "(unset)".to_owned(),
        Err(err) => format!("(invalid: {err})"),
    }
}

// ------------------------------------------------------------------ paths

/// The check this command exists for.
///
/// A file has up to three absolute paths at once, and a mismatch between them is
/// the most likely cause of a sync that appears to work and shares nothing.
fn report_paths(config: &Config, paths: &checks::PathReport, report: &mut Report) {
    if config.path_map.is_empty() {
        report.info("no path_map configured — all three views are assumed identical");
    } else {
        report.ok(format!(
            "{} mapping rule(s) configured",
            config.path_map.len()
        ));
    }

    if paths.checked == 0 {
        report.info("nothing tagged, so there are no paths to resolve");
        return;
    }

    // Resolution itself is shared with the web UI — see `crate::checks`. Only the
    // wording below belongs to this command.
    report_capped(
        report,
        &paths.invalid,
        |r, reason| r.fail(reason),
        " unresolvable path(s)",
    );

    if let Some(sample) = &paths.sample {
        report.info(format!(
            "example resolution, {} file(s) checked:",
            paths.checked
        ));
        report.info(format!("  arr view     {}", sample.arr.display()));
        report.info(format!("  sharerr view {}", sample.sharerr.display()));
        // sharerr cannot stat this one — it is another container's filesystem.
        report.info(format!(
            "  qbit view    {} (verify against qBittorrent)",
            sample.qbit.display()
        ));
    }

    if paths.unmapped > 0 && paths.rules > 0 {
        report.warn(format!(
            "{} of {} file(s) matched no mapping rule and passed through unchanged",
            paths.unmapped, paths.checked
        ));
    }

    if paths.missing.is_empty() {
        report.ok(format!(
            "all {} tagged file(s) are readable by sharerr",
            paths.checked
        ));
    } else {
        report.fail(format!(
            "{} of {} tagged file(s) do not exist at their sharerr-view path",
            paths.missing.len(),
            paths.checked
        ));
        report_capped(
            report,
            &paths.missing,
            |r, path| r.info(format!("  {}", path.display())),
            "",
        );
        report.info("fix the [[path_map]] rules so the arr view maps onto sharerr's mount");
    }
}

/// `--suggest-paths`: propose `[[path_map]]` rules by matching tagged files
/// against what actually exists under `search_root` (default `/media`), by
/// name and size. See `crate::pathsuggest` for the algorithm and why it never
/// searches anywhere the operator has not named.
fn suggest_paths(
    config: &Config,
    discovered: &[Discovered],
    search_root: Option<&std::path::Path>,
    report: &mut Report,
) {
    let default_root = std::path::Path::new("/media");
    let root = search_root.unwrap_or(default_root);

    if !root.is_dir() {
        report.fail(format!(
            "{} is not a directory sharerr can see — pass --search-root, or mount \
             the library there",
            root.display()
        ));
        return;
    }
    if discovered.is_empty() {
        report.info("nothing tagged, so there is nothing to match against");
        return;
    }

    let existing: std::collections::HashSet<(&std::path::Path, &std::path::Path)> = config
        .path_map
        .iter()
        .map(|m| (m.arr.as_path(), m.sharerr.as_path()))
        .collect();

    let suggestions: Vec<_> = crate::pathsuggest::suggest(discovered, root)
        .into_iter()
        .filter(|s| !existing.contains(&(s.arr.as_path(), s.sharerr.as_path())))
        .collect();

    if suggestions.is_empty() {
        report.info(format!(
            "no new mapping found under {} — every match either already has a rule, \
             or nothing tagged matched a file there by name and size",
            root.display()
        ));
        return;
    }

    for s in &suggestions {
        report.ok(format!(
            "{} -> {} ({} file(s) agree)",
            s.arr.display(),
            s.sharerr.display(),
            s.agreement
        ));
        report.info(format!(
            "  add as: arr = \"{}\", sharerr = \"{}\"",
            s.arr.display(),
            s.sharerr.display()
        ));
    }
    report.info(
        "proposals only — nothing was written; add the ones that look right under \
         Settings or in [[path_map]]",
    );
}

// ------------------------------------------------------------------ summary

fn config_summary(config: &Config, report: &mut Report) {
    report.line(format!("data dir:  {}", config.data_dir.display()));
    report.line(format!("tag:       {}", config.tag));
    report.line(format!("bind:      {}", config.server.bind));
    for kind in MediaSource::ARRS.iter().copied() {
        report.line(format!(
            "{:<11}{}",
            format!("{kind}:"),
            config
                .service(kind)
                .map_or("(not configured)", |s| s.url.as_str())
        ));
    }
    for library in &config.library {
        report.line(format!(
            "library:   {} ({})",
            library.path.display(),
            library.kind.as_str()
        ));
    }
    // The configured client, not always qBittorrent's — printing the unused
    // section's URL is how an operator ends up debugging the wrong service.
    let client = config.torrent_client();
    match client.login {
        Some(login) => report.line(format!(
            "client:    {} {} (user {login})",
            config.torrent_backend.as_str(),
            client.url,
        )),
        None => report.line(format!(
            "client:    {} {}",
            config.torrent_backend.as_str(),
            client.url,
        )),
    }
    report.line(format!(
        "tracker:   builtin, advertised as {}",
        describe_advertised(config)
    ));
    if config.path_map.is_empty() {
        report.line("path map:  (none — all three views assumed identical)");
    } else {
        for m in &config.path_map {
            report.line(format!(
                "path map:  arr {} -> sharerr {} -> qbit {}",
                m.arr.display(),
                m.sharerr.display(),
                m.qbit.as_ref().unwrap_or(&m.sharerr).display()
            ));
        }
    }
}

#[cfg(test)]
mod tests;
