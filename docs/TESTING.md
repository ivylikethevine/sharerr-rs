# Testing

The runner, the three tiers, the compose stacks tiers 2 and 3 drive,
fixtures, coverage, and mutation testing. [`docs/CONTRIBUTING.md`](CONTRIBUTING.md#the-verification-loop) has
the loop to run before opening a pull request; this page is the reference
behind it.

## Contents

- [Tier 1: hermetic](#tier-1-hermetic)
- [Tier 2: the compose stacks](#tier-2-the-compose-stacks)
- [Tier 3: the mesh stack](#tier-3-the-mesh-stack)
- [In CI: integration.yml](#in-ci-integrationyml)
- [Fixtures](#fixtures)
- [Coverage](#coverage)
- [Mutation testing](#mutation-testing)
- [Benchmarks and fuzzing](#benchmarks-and-fuzzing)

## Tier 1: hermetic

```bash
cargo test --workspace --all-features
```

This is what `ci.yml`'s `clippy + tests` job runs on every push and pull
request, through `scripts/check.sh test` (with `--locked`). The same job also
runs clippy and `scripts/check.sh doc`, which builds the rustdoc with
`-D warnings`, so a broken intra-doc link fails CI rather than printing a
warning nobody reads. Nothing in it needs network access, a
container, or a database: service clients (Sonarr, Radarr, qBittorrent,
Transmission, rTorrent, Deluge) run against `wiremock` on loopback, `sqlx` runs
against `sqlite::memory:`, and migrations are embedded at compile time by
`sqlx::migrate!`. Keeping this tier hermetic is what makes CI fast and
reliable. `--all-features` compiles the tier-2 suite too, so it cannot
silently rot, without running it.

**Every migration is rehearsed as an upgrade, not just applied to an empty
database.** `sharerr-store`'s `upgrade` test module builds a file-backed
database at each migration level that has ever existed, fills it with rows
written in that level's columns (literal SQL and literal JSON, the shapes an
older release actually wrote), opens it through `Store::open` so the newer
migrations run over populated tables, and reads everything back through the
store's own API. A migration that only works on an empty table, or a decoder
that assumes a column every row has, fails there. A new migration needs its
rows added to that module's `seed` and its expectations to `check`; the
level loop picks the new version up by itself.

**The fixtures.** `state::fixtures::unconfigured()` and `unloadable()` are a
fresh container with or without a loadable `sharerr.toml`; keep the returned
`TempDir` alive. `web::web_state(serve)` wraps one in a `WebState`.
`sharerr_testkit::mock::{base_url, mount_json, mount_ok, mount_text,
multipart_field, QBIT_API_KEY, ARR_API_KEY}` serve the wiremock-backed
service clients.

**One fixture opens a real vault: `state::fixtures::with_open_vault(config,
seed, body)`.** `unconfigured()` has no master key, so `open_vault`,
`tracker_token` and `gossip_identity` resolve to "unavailable" there. Prefer
testing store-backed logic directly, with the store and the resolved secret
as plain parameters, the way `tracker::authenticate_token` does. A test that
needs the vault open uses `with_open_vault`, which runs inside
`figment::Jail::expect_with` with `SHARERR_MASTER_KEY` set. `Jail` scopes the
variable and serialises against every other `Jail` test in the binary; a bare
`std::env::set_var` does neither and races the parallel runner.

**A test that needs the master key _absent_ is just as exposed.**
`master_key_from_env` reads the real process environment, which the `Jail`
tests mutate, and `Jail` only serialises against other `Jail` closures. A bare
`#[tokio::test]` asserting a rejection that depends on the vault failing to
open can flip to success while a `Jail` test runs on another thread; it
passes until enough `Jail` tests exist to widen the window, so a green suite
is not evidence the race is absent. Wrap such a test in `Jail` too, with
`jail.clear_env()` and nothing else, as `secrets.rs`'s
`opening_a_vault_without_a_master_key_fails_with_no_side_effects` does.

**Dependencies that fail on cue.** `state::fixtures::store_unopenable` is
a database that never opens; `store_closed` (and `close_store(&state)`) one
that opened and then stops answering every query; a syncer's own handle is
closed through `Syncer::store().close()`. For the arm behind a call that
follows a successful one on the same store, `Store::fail_after(n)` answers n
more queries and then fails every later one, and `busy_after(n)` grants n more
password hashes and then reports `TooBusy`; both come from `sharerr-store`'s
`fault-injection` feature, which only `sharerr`'s dev-dependency turns on, and
every clone of a `Store` shares the fault. `test_support::StubClient`'s
`fail_remove`, `fail_set_limits` and `fail_add_trackers` each refuse one
torrent-client call. A vault that opens but cannot be written is a directory
on its `.lock` path.

## Tier 2: the compose stacks

```bash
./scripts/run_docker_tests.sh                 # qBittorrent, the plain stack
./scripts/run_docker_tests.sh --vpn           # qBittorrent behind gluetun
./scripts/run_docker_tests.sh --transmission
./scripts/run_docker_tests.sh --rtorrent
./scripts/run_docker_tests.sh --deluge
./scripts/run_docker_tests.sh --sonarr-v5     # the plain stack on Sonarr v5
./scripts/run_docker_tests_two_instance.sh    # two friend-to-friend instances
```

Opt-in locally; `ci.yml` compiles it but never runs it, and
[`integration.yml`](#in-ci-integrationyml) runs it weekly. One flag at a
time. The script
brings up `docker/compose.test.yml` (or the `--vpn`, `--transmission`,
`--rtorrent`, `--deluge` sibling, or with `--sonarr-v5` the same stack on Sonarr v5),
seeds Sonarr, Radarr, Lidarr and Readarr (Bookshelf) with tagged synthetic
content via `sharerr-testkit`'s `seed-arr` binary, runs the suite behind the
`e2e` feature and `#[ignore]` (`cargo test -p sharerr --features e2e --test e2e
-- --ignored --test-threads=1`), and tears the stack down on exit whether the
run passed or not. Every step is idempotent, so re-running after a failure is
safe.

The assertion that justifies this tier existing, and that no mock can prove:
after a real sync through a real torrent client, every media file has the
same inode, mtime, and length it started with.

The two-instance script drives a real Torznab request/grab exchange between
two independent sharerr stacks, the one scenario a single-instance stack
cannot exercise — it creates a peer purely to mint a Torznab key for
Prowlarr, but never wires the two instances as gossip partners; see
[Tier 3](#tier-3-the-mesh-stack) for the tier that actually does.
[`docker/README.md`](https://github.com/ivylikethevine/sharerr-rs/blob/main/docker/README.md)
owns the stacks: each one's services, ports, seeding, and how to exercise the
feed and tracker by hand.

## Tier 3: the mesh stack

```bash
./scripts/run_docker_tests_mesh.sh
```

Opt-in locally, and run in CI only by `integration.yml`, same as tier 2. No
*arr app and no torrent client: tiers 1-2 prove the media path, and this one
the gossip/lighthouse mesh, which no other stack exercises.

Three independent sharerr nodes and one independent lighthouse. The script
meshes every pair (not just a line) so every identity is bound, then severs
the direct link between two of them and rotates one node's advertised
endpoint — the one event the whole reconnection system exists to survive.
One pair is wired from an invite string: B adds A and A pastes the invite,
whose return call over `/api/gossip/pair` must leave both rows complete and
both identities pinned before the first gossip pass; the other two pairs
are typed in by hand, so the manual path stays covered too. Bash asserts the mechanical outcomes by reading each
node's own peers page: the still-linked pair updates directly, the severed
pair recovers only through the third node's relay or the lighthouse, and a
restarted node rejoins and re-converges. `crates/sharerr/tests/e2e_mesh.rs`
covers the one thing bash cannot: an actual Ed25519 verification that the
lighthouse's answer is a real record, not one of its fabricated decoys.

`gossip.exchange_secs`, `lighthouse.interval_secs` and
`lighthouse.quiet_secs` are config keys rather than constants so this stack
need not wait out their production defaults: `docker/compose.mesh.yml` sets
all three to single-digit seconds through `SHARERR_*` overrides. They have no
floor and no settings-page field; `GossipConfig`'s doc in
`crates/sharerr-core/src/config.rs` says why.

## In CI: integration.yml

`integration.yml` runs the docker-backed tiers on a GitHub-hosted runner's
own Docker daemon, on a weekly schedule rather than per PR: a stack takes
minutes to boot and pulls real third-party images, and a flake in one of
those must not block a merge. The schedule runs the default tier
(`run_docker_tests.sh` with no flag). A manual dispatch picks one tier
(`default`, `vpn`, `transmission`, `rtorrent`, `deluge`, `sonarr-v5`,
`two-instance`, `mesh`) or `all`, which runs every tier as a matrix. No tier needs a secret.

It is advisory, and reports by keeping one `integration` tracking issue
current: a failing scheduled run opens or rewrites it, the next passing
scheduled run closes it. A dispatch only ever opens or updates the issue,
since it may have run a different tier from the one that failed. Reproduce a
failure locally with the script the tier names above.

## Fixtures

All test content is synthetic: invented titles, seeded pseudo-random bytes,
`FAKEGRP` release names, so torrent info hashes are stable across machines.
No real media, ever. `sharerr-testkit`'s `gen-fixtures` binary generates the
files tier 2 seeds; `seed-arr` pushes them into the *arr apps. Neither runs
as part of tier 1. `scripts/screenshot_pages.sh` screenshots every page
`sharerr preview` serves, for refreshing the README's screenshots after a
layout change. `scripts/scratch/preview_html_diff.sh` and
`scripts/scratch/preview_visual_diff.sh` compare two binaries' preview pages,
by HTML and by pixels, to show that a template or stylesheet refactor changes
nothing a browser shows.

## Coverage

```bash
scripts/check.sh coverage                             # measure, then enforce the floor
scripts/check.sh coverage-html                        # render target/../coverage-html from that run
```

`coverage` is `coverage-run` (`cargo llvm-cov --workspace --all-features
--locked --no-report`) followed by `coverage-floor`, which fails when line
coverage is under `COVERAGE_FLOOR_LINES` in `scripts/check.sh`. Every reader of the profile (`coverage-floor`, `coverage-html`,
`coverage-summary`) goes through the script, which leaves test scaffolding
out of the report with one `--ignore-filename-regex`: `sharerr-testkit` and
`crates/sharerr/src/test_support.rs`, where the trait doubles live. A stub
method no test reaches is not an uncovered product line, so a new double
belongs in `test_support.rs`, not beside the tests that use it. The floor sits a few points under the measured figure, so an
ordinary change does not trip it and a real drop does; raise it as coverage
rises, and write down the reason in the PR that ever lowers it. A test
module kept in a sibling `tests.rs` has no row of its own; its parent's row
counts product code only.

**A local figure that cannot be right is stale build output, not the
code.** `target/llvm-cov-target/` outlives toolchain updates and a move of
Cargo's build directory (`build.build-dir`), and the report reads every
instrumented binary it finds:

- `llvm-profdata merge` failing with `raw profile version mismatch` means
  profiles from an older toolchain are still there.
- A file's row counting more instrumented lines than the file has, far
  under its usual figure, means test binaries built from an older tree are
  read beside the current ones, their line maps laid over today's source.

`cargo llvm-cov clean` removes both; `--workspace` clears the profiles but
leaves the old binaries. Then rerun `scripts/check.sh coverage`.

This covers tier 1 only, on two paths:

- **After every green run of `ci.yml` on `main`** (and on dispatch):
  `coverage.yml` measures, uploads the figures that `pages.yml` publishes as shields.io
  endpoint badges (no Codecov upload, no third-party account, no token), and
  enforces the floor post-merge. A run under the floor goes red after the
  upload, and `pages.yml` keeps serving the previous badge until coverage is
  back above it. The [badge on the README](../README.md) is the current
  figure.
- **On a same-repo, non-draft pull request**: `ci.yml`'s `clippy + tests`
  runs the suite this way, and `coverage (comment)` keeps one comment on the
  PR current, with its line coverage, `main`'s latest figure, the change, and
  whether the floor is met. The figure never blocks a merge, and a fork's PR
  gets no comment, since its token cannot write one.

See the workflow's own comments for the column it reads out of
`cargo-llvm-cov`'s summary (Lines, not Regions).

## Mutation testing

```bash
MUTANTS_ARGS="-p sharerr-torrent -j 4" scripts/check.sh mutants
MUTANTS_ARGS="--file crates/sharerr/src/library.rs" scripts/check.sh mutants
```

`cargo-mutants` changes one operator or return value at a time and runs the
tests against each change; a mutant the suite survives (`MISSED`) is a line
that runs without anything checking what it does. It is run by hand, in no
`check.sh` group and no workflow: `sharerr-torrent`'s 393 mutants take 3
minutes at `-j 4` (16CPU/60GB), but the workspace holds 3,521, 2,065 of
them in the `sharerr` crate, whose build and suite are the slowest.
`.cargo/mutants.toml` leaves out the same scaffolding the coverage report
does, uses the tier-1 features, and writes the report to the gitignored
directory its `output` names (`missed.txt` there lists the survivors).
`check.sh` puts the build copies under the cargo target directory rather
than `$TMPDIR`: each job copies the tree and builds it, a few GB apiece,
which fills a RAM-backed `/tmp`.

A mutant is code nobody has read, so `check.sh mutants` runs the sitting in
a `bwrap` sandbox with PID, network, IPC and user namespaces of its own,
inside a `systemd-run --user --scope` that caps its memory, tasks and CPU
share; both tools are required, and the sitting refuses to start unless its
namespaces differ from the caller's. Its filesystem is built up from `/usr`,
`/etc` and `/sys` read-only, the toolchain and `PATH` tools read-only, and
the cargo home and the repository read-write, with an empty `/tmp` and
`$HOME`. The namespace's own loopback serves wiremock, and nothing has a
route out, so `cargo fetch --locked` runs first, outside it. No product code
sends a signal, spawns a process or deletes a file: it only listens for
SIGTERM and Ctrl-C, renames the vault and config files it writes, and makes
HTTP requests to configured URLs. Those mutants stay in the run, contained
by the sandbox, rather than being excluded. `MUTANTS_MEMORY_MAX` (systemd's
`MemoryMax=`, default `75%`) and `MUTANTS_TASKS_MAX` (default 4096) change
the caps.

Each mutant is tested against its own package's tests only, cargo-mutants'
default. A mutant in `sharerr-core` that the `sharerr` crate's tests would
catch reads as missed; `--test-workspace=true` asks the whole suite instead,
at the cost of building every crate per mutant. Give that a `--timeout` of a
few minutes: the timeout is set from a baseline that tests only the named
package, so it lands on the 20-second floor and every mutant then times out
against the whole suite (all 142 viable `sharerr-core` mutants did, at about
two minutes of build each, 16CPU/60GB, `-j 4`).

Kill a survivor with a test when the behaviour matters, and leave the rest.
Three are known to be equivalent, with no observable difference to test:
`<` to `<=` and `<` to `>` in `factory::hash_pieces`'s read loop (it ends on
a zero-length read either way), and `||` to `&&` in `title::season_episode`
(an empty number fails the parse that follows).

Survivors left on purpose after each crate's last run, at `-j 4`
(16CPU/60GB); counts move with the code:

- **`sharerr-core`**: 243 mutants in 56 seconds, 18 left. `Config`'s
  delegating accessors (`database_path`, `vault_path`, `torrent_dir`,
  `sync_every`, `resolver`, `configured_sources`, `advertised_base`), which
  only the `sharerr` crate's tests reach; display text
  (`NotificationTrigger::prompt`, `MediaSource`'s `Display`,
  `ClientCredential::vault_key`); the `5 * 60` of
  `MAX_FUTURE_SKEW_SECS`; and one equivalent, `<` to `<=` in
  `QuietHours::contains`, since parsing refuses a window that opens and
  closes at the same minute.
- **`sharerr-store`**: 379 mutants in 18 minutes, about 2.9 seconds each
  against `sharerr-torrent`'s 0.5, 8 left. Equivalent: `hasher()` to
  `Default` (the argon2 crate's defaults are these parameters), `>` to `>=`
  on `record_peer_endpoint`'s prune (it is idempotent), and both `-` to `+`
  in `touch_peer` (the throttle check and the `UPDATE`'s guard each mask the
  other). Left: `PeerScope::label` (display text), `master_key_from_env`
  (the environment read around the tested `master_key_from`), and
  `from_insert`'s unique-violation guard, which needs a database error other
  than a unique violation that no fixture produces.
- **The service crates** (`sharerr-arr`, `-client`, `-deluge`, `-lighthouse`,
  `-probe`, `-qbit`, `-rtorrent`, `-transmission`, one run with a `-p` each):
  665 mutants in about 5 minutes, 34 left, none in `sharerr-deluge`.
  Equivalent: `<` to `<=` in `sonarr::numbering_by_file` (a rank tie is the
  same season and episode), in `SeedingLimits::matches`' float slack, and in
  the lighthouse's future-skew, sweep-throttle and expiry comparisons (one
  second at the boundary); `%` to `/` in the lighthouse decoy's offset (still
  inside the last day); `no_limit` to `0` in `sharerr-qbit` (0 also means no
  cap); and the rTorrent parser's end-tag guards, since quick-xml refuses a
  mismatched end tag before they run. Left: the `Debug` impls that redact
  credentials (a mutant prints less, never more), `http_client`'s builder,
  the lighthouse's constants, `health` and `api_spec`, the "first video track
  wins" guards and Matroska's zero-dimension checks in `sharerr-probe` (the
  hand-built fixtures have one sized video track), and `call_many`'s
  one-value check, which only a malformed multicall reply reaches. The three
  timeouts are detections: the lighthouse's `main` and `shutdown_signal`, and
  deleting `parse_response`'s `Eof` arm, which loops forever on a truncated
  reply.
- **`sharerr`, `web/auth.rs` and `totp.rs`** (by `--file`): 195 mutants in 62
  minutes, about 19 seconds each, since every mutant runs the crate's whole
  suite (54 seconds alone in the baseline); 13 left. Equivalent: `|` to `^`
  in both base32 loops (the shifted buffer's low bits are zero), `||` to
  `&&` in `totp::verify`'s shape check (a code it then lets through matches
  no step), and `<` to `<=` on the session, pending-sign-in and throttle
  expiry comparisons (one instant at the boundary). Left: the
  `SESSION_TTL` and `PENDING_TTL` constants.
- **`sharerr`, `sync/mod.rs`, shard 1/3** (lines 442 to 807,
  `upload_cap_now` to `watch`; shards count from 0): 43 mutants in 43
  minutes at `-j 2` (8CPU/15GB), about 56 seconds each against a 109-second
  baseline suite; 34 caught, 7 unviable, none left.
- **`sharerr`, `sync/mod.rs`, shard 0/3** (the top of the file to
  `upload_cap_now`): 43 mutants in 42 minutes at `-j 2` (8CPU/15GB) against
  a 110-second baseline suite; 35 caught, 6 unviable, none left.
- **`sharerr`, `sync/mod.rs`, shard 2/3** (`watch` to the end of the file):
  42 mutants in 39 minutes at `-j 2` (8CPU/15GB) against a 109-second
  baseline suite; 31 caught, 9 unviable, none left.
- **`sharerr`, `sync/seed.rs`, shard 0/2**: 46 mutants in 39 minutes at
  `-j 2` (8CPU/15GB) against a 110-second baseline suite; 27 caught, 14
  unviable, 3 left. Equivalent: `from_cache` to `false` in `Seeder::adopt`'s
  `Retargeted::Current` guard (a current cached file is verified and written
  back unchanged). Left: the two `*` in `MAX_FRIEND_TORRENT_BYTES`, since a
  test above a 1 MiB cap needs a friend's `.torrent` of that size.
- **`sharerr`, `sync/seed.rs`, shard 1/2**: 46 mutants in 52 minutes at
  `-j 2` (8CPU/15GB) against a 122-second baseline suite; 44 caught, 1
  unviable, 1 left. Equivalent: `>` to `>=` on `with_upstream`'s tier count,
  a check now `AnnounceSet::tier_list`'s (a single tier then also goes out as
  a one-tier `announce-list` naming the same URL, which BEP 12 reads the
  same).
- **`sharerr`, `library.rs`, shard 0/2**: 42 mutants in 47 minutes at
  `-j 2` (8CPU/15GB) against a 109-second baseline suite; 30 caught, 5 left.
  Equivalent: `walk`'s `depth > 0` guard to `true` and `>` to `>=` (`scan`
  lists the root before `walk` does, so a root `walk` cannot list is a race).
  Left: the `+=` on a directory entry that fails to read (no test can make
  `ReadDir` yield an error) and the `NotFound` guard to `false` on an entry's
  stat (a file deleted between listing and stat).
- **`sharerr`, `library.rs`, shard 1/2**: 41 mutants in 46 minutes at
  `-j 2` (8CPU/15GB) against a 110-second baseline suite; 32 caught, 2
  unviable, 3 left. Equivalent: the three mutants of `scan_all`'s
  `skipped > 0`, which only decides whether to log a warning.
- **`sharerr`, `tracker.rs`**: 38 mutants in 39 minutes at `-j 2`
  (8CPU/15GB) against a 109-second baseline suite; 30 caught, 5 unviable,
  none left.
- **`sharerr`, `web/config_io/mod.rs`**: 52 mutants in 13 minutes at `-j 4`
  (16CPU/60GB) against a 43-second baseline suite; 33 caught, 13 unviable, 6
  left. Equivalent: `header()` to `Default::default()` (a default `Table` is
  already not implicit, so `a_missing_table_is_created_as_a_header` still
  sees `[sonarr]`). Left: the five constant maps in place of `env_overrides`,
  the memoised read of the process environment around the tested
  `collect_overrides`.

## Benchmarks and fuzzing

Neither exists. `unsafe_code = "forbid"` at the workspace level narrows what
fuzzing would catch, but the surfaces that parse externally influenced input
(`sharerr-torrent`'s bencoding, `sharerr-rtorrent`'s XML-RPC responses,
`sharerr-probe`'s media-file parsing) are real candidates for `cargo-fuzz`.
Scorecard's fuzzing check reports the same gap, deliberately left unannotated
in `.scorecard.yml` rather than marked not-applicable until fuzzing is added
or decided against.
