# Roadmap

<!-- markdownlint-disable-file MD029 -->
<!-- a list after a heading goes on from the number before it -->

Where sharerr is going next. Nothing below is a release commitment; within a
section the ordering is by size, not a schedule. Items are numbered through
the whole file, so a number names one item, and a step of an item is a letter
on its number. An item is removed the moment it ships. An idea that gets
declined instead moves to
[`docs/COMPATIBILITY.md`](COMPATIBILITY.md#not-supported), with the reason
attached.

## Where it stands

Verified:

- Every group of `scripts/check.sh` passes, `msrv` on the 1.98 toolchain
  included, with line coverage at 97.13% (16CPU/60GB). `url` 2.5.9 in
  `Cargo.lock` clears RUSTSEC-2026-0592.
- Mutation phase 5a: every survivor worth killing in `sync/mod.rs`,
  `sync/seed.rs`, `library.rs` and `tracker.rs` is killed, and what is left is
  recorded in `docs/TESTING.md`. Each mutation copy builds inside itself.
- No script or workflow pipes into `grep -q` (SC2337, shellcheck 0.12.0); the
  two tag-format checks read a here-string, and `CI` and `Docker` pass with
  them.
- `scripts/check.sh --fast terraform` passes, `tofu fmt -check` and
  `tofu validate` over all five lighthouse modules included, on OpenTofu
  1.12.6. The mise lock pins `tofu` and `ci.yml` installs it.
- A `scripts/check.sh mutants` sitting runs in PID and network namespaces
  of its own under a capped systemd scope, and its baseline passes there
  with no route out (`sharerr-core`'s `paths.rs`, 16CPU/60GB).

- The third simplification pass (the items gone from 39 to 104, and parts
  of 55, 70, 99, 103 and 104), and the approved ones gone from 11 to 106:
  `scripts/check.sh clippy test doc` passes (16CPU/60GB).

Not done or not run:

- Coverage, MSRV and CodeQL over the third simplification pass.
- The `light-dark()` palette (the approved simplifications gone from 11 to 106) has not been seen in a browser.
- The pinned OpenTofu 1.13.11, locally or in `ci.yml`'s terraform step.
- The theme toggle's phone-width fix has not been seen in a narrow preview.
- The disk saving of line-tables-only dependencies and the uncached coverage
  build, and their effect on build and mutant times (5), are not measured.

Open questions: who may call the local hooks (6), and simplifications 45, 49,
52 and 104.

## Order of work

- The items under Now: 108; 4, which publishes outside the repo and so starts
  on the maintainer's word; and 5 a phase at a time.
- The approved simplifications: 61, 86 and 98.
- The open simplifications that keep behaviour: 42, 55, 60, 65, 69, 70, 75,
  91, 97, 99 and 103.
- 6, 45, 49, 52 and 104 once their decisions are made; 7 once Prowlarr
  allows it.
- The items under Later are not scheduled.

## Now

4. **Unraid and TrueNAS app listings.** Where much of the \*arr audience
   installs from; a Community Applications template and a TrueNAS app.
5. **Mutation survivors in `sharerr`, in phases.** `scripts/check.sh mutants`
   exists, and every other crate, plus `sharerr`'s `web/auth.rs` and
   `totp.rs`, has had its survivors worth killing killed (what is left and
   why: [`docs/TESTING.md`](TESTING.md#mutation-testing)). A `sharerr` mutant
   costs about 19 seconds at `-j 4` (16CPU/60GB), measured before the dev
   profile cut dependencies' debug info, because each one runs the crate's
   whole suite, so a 30-minute sitting covers about 95 mutants; after it, 5b's
   first sitting ran 52 in 13 minutes at `-j 4` (16CPU/60GB), about 15
   seconds each. On 8CPU/15GB at `-j 2` one cost about 56 seconds in 5a,
   against a 109-second suite, so an hour covers about 60. 5a (sync) is done.
   The rest of the crate is 1,781 mutants, about 9.4 hours or 19 sittings at
   19 seconds, below by phase with counts from
   `cargo mutants --list -p sharerr` taken before 5a (they move with the code;
   re-list a phase before starting it, then split it by file into sittings of
   about 95). Each phase records its survivors in `docs/TESTING.md` and kills
   only the ones whose behaviour matters. A sitting starts as
   `bash scripts/scratch/mutants.sh ARGS`, which `.claude/settings.json` allows
   and runs outside the agent sandbox, inside which the sitting's own
   sandbox cannot start; its arguments take `-p` for a crate, `--file` for a file, and
   `--iterate` to re-test only the last run's survivors after adding tests.
   - 5b. Items and settings, 298 left (2): `web/items/mod.rs` (164),
     `web/settings/mod.rs` (134); `web/config_io/mod.rs` is done.
   - 5c. Friends, 415 (5): `web/topology/mod.rs` (203), `web/peers.rs` (121),
     `gossip.rs` (48), `pairing.rs` (33), `catalog.rs` (10).
   - 5d. Feeds and diagnostics, 350 (4): `torznab/mod.rs` (119),
     `web/diagnostics.rs` (79), `checks.rs` (58), `web/composition.rs` (55),
     `api.rs` (27), `jackett.rs` (12).
   - 5e. Commands and state, 435 (5): `commands/doctor/mod.rs` (91),
     `state.rs` (82), `commands/preview.rs` (71), `notify.rs` (61),
     `commands/serve.rs` (54), `metrics.rs` (43), `gluetun.rs` (33).
   - 5f. The rest, 283 (3): the 21 files under 35 mutants each.

<!-- a gap in the numbers is a shipped item; the comment keeps the formatter from renumbering -->

108. **The lighthouse binary tests check their own child answers.** Small.
     `the_bind_address_can_come_from_the_environment`
     (`crates/sharerr-lighthouse/tests/binary.rs`) takes a port answering as
     its child listening, so a port `free_port` handed out and something else
     took fails it: seen once, as a missing secret file with the port open.
     Done when each startup test checks the answer is its own process.

## On hold

6. **IPv6 link-local and IPv4-mapped addresses in `is_private_ip`.** Waits on
   a decision. Its doc says link-local, but the IPv6 branch covers only
   loopback and `fc00::/7`, so `fe80::/10` reads as public; and it never
   canonicalises, so with `server.bind = "[::]:8477"` an IPv4 neighbour
   arrives as `::ffff:a.b.c.d` and reads as public too. Three callers would
   change: the gluetun refresh hook (`commands/serve.rs`'s `refuse_public`)
   would admit those neighbours, the advertised-host check in `web/settings`
   would refuse a typed `fe80::` address, and an announce from `fe80::` would
   take the peer's declared IP. Widens who may call the local hooks, so it
   needs a decision first; the code is a line plus a test case.
7. **A Prowlarr catalog listing.** Blocked upstream. A per-host definition
   friends install by hand exists ([`docs/prowlarr/`](prowlarr/README.md)); one
   listing in Prowlarr's own catalog, so a friend picks "sharerr" and types one
   key, needs Prowlarr to accept a custom base URL for Cardigann indexers. That
   doc says why.

Held back from the second simplification pass, over the torrent-client, core
and support crates, `sharerr` and the docs. "Changes behaviour" marks the ones
whose fix does; each is TBD unless marked approved.

### Torrent-client crates

<!-- a gap in the numbers is a shipped item; the comment keeps the formatter from renumbering -->

42. **`ClientKind` and `TorrentBackend` as one enum.** TBD. The two name the
    same four clients; merging them makes `sharerr-client` depend on
    `sharerr-core`.

<!-- a gap in the numbers is a shipped item; the comment keeps the formatter from renumbering -->

45. **Default trait methods for adding trackers.** TBD. Changes behaviour.
    The read-modify-write is written twice, and `set_trackers(&[])` differs
    per client. Transmission keeps a tierless text list and Deluge tiered
    objects, so a shared default needs a read-and-write-tiers pair of its
    own, and Transmission's existing list is then re-serialised rather than
    appended verbatim.

<!-- a gap in the numbers is a shipped item; the comment keeps the formatter from renumbering -->

49. **One shared `Failure` type.** TBD. Changes behaviour. Two checks sort
    errors into unreachable, auth-rejected or other, and four renderers split
    them again. Nesting the failures under one type adds a match level
    everywhere without removing any renderer's own wording; sharing the
    wording changes what each page says.

<!-- a gap in the numbers is a shipped item; the comment keeps the formatter from renumbering -->

52. **One process-wide `reqwest::Client`.** TBD. Each constructor builds its
    own, so a page load or test button pays a TLS handshake and a rebuild
    drops warm pools; friend traffic has three more. One pool per process is
    shared by every wiremock server in a test binary too, where a reused
    port can hand a test a stale connection, so it wants repeated suite runs
    before it lands.

<!-- a gap in the numbers is a shipped item; the comment keeps the formatter from renumbering -->

55. **Small copies in the client crates.** TBD. `json!` deep-copies request
    bodies, and rTorrent allocates a string per XML value.

<!-- a gap in the numbers is a shipped item; the comment keeps the formatter from renumbering -->

60. **Shared client-crate test helpers.** TBD. Closed-port URLs ×3
    (`closed_url` exists), qBittorrent builders ×4, rTorrent XML fixtures, a
    Transmission matcher ×9, a `TorrentSummary` literal ×3.

### `sharerr`: sync and feeds

61. **Parse a `.torrent` once per add.** Approved. Changes behaviour. The seed
    path parses it up to four times, `with_upstream` re-implements
    `rewrite_announce`, and the factory sets announce fields three ways;
    `Torrent::set_announce` and `AnnounceSet::followed_by`.

<!-- a gap in the numbers is a shipped item; the comment keeps the formatter from renumbering -->

65. **Feed rendering without throwaway strings.** TBD. It allocates per item,
    and jackett and torznab each list the ten media fields. The JSON list is
    named fields because they carry its OpenAPI schema, and Jackett's names
    differ from the Torznab attributes, so one list needs a schema of its
    own.

### `sharerr`: web

69. **Settings client sections from `TorrentBackend::ALL`.** TBD.
    `settings.html` handles the four clients as five string branches over 12
    page fields, and `save_rpc_client`'s match restates the config.
70. **One tracker form.** TBD. The wizard copies Settings' tracker form, which
    has fields the wizard leaves out.

<!-- a gap in the numbers is a shipped item; the comment keeps the formatter from renumbering -->

75. **Template copies.** TBD. The gluetun panel hand-writes field macros,
    `peers.html` copies its scope select ×3 and copy button ×3, flash
    messages follow two conventions, and Topology's lanes and accents live in
    three places.

### `sharerr`: friends, state and ops

<!-- a gap in the numbers is a shipped item; the comment keeps the formatter from renumbering -->

86. **Doctor on `checks::snapshot`.** Approved. Changes behaviour. Doctor runs the
    probes one at a time, and `/api/v1/doctor` wraps it in `spawn_blocking`
    plus `block_on`.

<!-- a gap in the numbers is a shipped item; the comment keeps the formatter from renumbering -->

91. **Shared `sharerr` test helpers.** TBD. `with_open_vault` is rebuilt by
    hand about 17 times; also the `Seeder` literal ×3, the gluetun stub ×2
    and about nine hand JSON mocks, signing helpers ×4, client configs ×3,
    and the request recipe ×6.

### Core and support crates

<!-- a gap in the numbers is a shipped item; the comment keeps the formatter from renumbering -->

97. **Title code.** TBD. `ParsedTitle` duplicates `MediaSpec`, `library.rs`
    keeps its own release-token list, `parse` has two near-identical loops,
    and `resolve` takes six positional arguments.
98. **An `InfoHash` newtype.** Approved. Changes behaviour. Hashes are raw bytes in
    one API and hex in the other, with six conversion sites; `parse_scrape`
    replaces the public `parse_query`.
99. **`hash_key` in the store and the lighthouse.** TBD. Neither crate
    depends on a crate the other could take it from.

### Core and support crates, continued

<!-- a gap in the numbers is a shipped item; the comment keeps the formatter from renumbering -->

103. **A tokened download without a round trip.** TBD. Each one decodes and
     re-encodes the file to rewrite its announce.
104. **Swarm tracker sweeps and announce URLs.** TBD. Changes behaviour.
     Stale swarms are swept only by an announce, and announce URLs are built
     as strings then re-parsed; building them in place would percent-encode
     the token segment.

## Later

8. **Season packs and albums as one torrent.** One media file per torrent means
   a friend's season search returns single episodes; a multi-file torrent over
   the existing folder still moves nothing, and `seeding.sidecars` already builds
   one. `seeding.hybrid` and joining a friend's swarm take single-file torrents
   only, so each needs its multi-file case too.
9. **Request flow.** Discovery is one-way today. An inbound request queue
   with an approve step is the other half of the original idea. Seerr (the
   merged Overseerr and Jellyseerr) is the request app most friends already
   run, so its request model is the one to fit.

## Decisions

A declined idea is recorded in
[`docs/COMPATIBILITY.md`](COMPATIBILITY.md#not-supported) with its reason, and
none is kept here.

## Done

Nothing is listed: an item is removed the moment it ships.
