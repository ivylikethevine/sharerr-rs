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

- `scripts/check.sh clippy test doc` passes over the simplification passes
  (16CPU/60GB). Before them every group of `scripts/check.sh` passed, `msrv`
  on the 1.98 toolchain included, with line coverage at 97.13%. `url` 2.5.9 in
  `Cargo.lock` clears RUSTSEC-2026-0592.
- Mutation phase 5a: every survivor worth killing in `sync/mod.rs`,
  `sync/seed.rs`, `library.rs` and `tracker.rs` is killed, and what is left is
  recorded in `docs/TESTING.md`. Each mutation copy builds inside itself.
- A `scripts/check.sh mutants` sitting runs in PID and network namespaces of
  its own under a capped systemd scope, and its baseline passes there with no
  route out (`sharerr-core`'s `paths.rs`, 16CPU/60GB).
- No script or workflow pipes into `grep -q` (SC2337, shellcheck 0.12.0); the
  two tag-format checks read a here-string, and `CI` and `Docker` pass with
  them.
- `scripts/check.sh --fast terraform` passes, `tofu fmt -check` and
  `tofu validate` over all five lighthouse modules included, on OpenTofu
  1.12.6. The mise lock pins `tofu` and `ci.yml` installs it.

Not done or not run:

- Coverage, MSRV and CodeQL over the simplification passes.
- The `light-dark()` palette, the theme toggle's phone-width fix, and the
  shared tracker form, gluetun fields, copy buttons and flash lines have not
  been seen in a browser.
- The pinned OpenTofu 1.13.11, locally or in `ci.yml`'s terraform step.
- The disk saving of line-tables-only dependencies and the uncached coverage
  build, and their effect on build and mutant times (5), are not measured.

Open questions: who may call the local hooks (6), and simplifications 45, 49,
52, 65, 99, 103 and 104.

## Order of work

- The simplifications under Now: 69, 91, 97 and 42, all large.
- 4, which publishes outside the repo and so starts on the maintainer's word,
  and 5 a phase at a time.
- 6, 45, 49, 52, 65, 99, 103 and 104 once their decisions are made; 7 once
  Prowlarr allows it.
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
   `cargo mutants --list -p sharerr` taken before 5a and before the
   simplification passes (they move with the code; re-list a phase before
   starting it, then split it by file into sittings of about 95). Each phase
   records its survivors in `docs/TESTING.md` and kills only the ones whose
   behaviour matters. A sitting starts as
   `bash scripts/scratch/mutants.sh ARGS`, which `.claude/settings.json` allows
   and runs outside the agent sandbox, inside which the sitting's own sandbox
   cannot start; its arguments take `-p` for a crate, `--file` for a file, and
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

### Simplifications

Left from the simplification passes, each agreed to; "Changes behaviour"
marks the ones whose fix does.

<!-- a gap in the numbers is a shipped item; the comment keeps the formatter from renumbering -->

42. **`ClientKind` and `TorrentBackend` as one enum.** Large. The two name the
    same four clients; merging them makes `sharerr-client` depend on
    `sharerr-core`.

<!-- a gap in the numbers is a shipped item; the comment keeps the formatter from renumbering -->

69. **Settings client sections from `TorrentBackend::ALL`.** Large.
    `settings.html` handles the four clients as five string branches over 12
    page fields, and `save_rpc_client`'s match restates the config.

<!-- a gap in the numbers is a shipped item; the comment keeps the formatter from renumbering -->

91. **Shared `sharerr` test helpers.** Large. `with_open_vault` is rebuilt by
    hand about 17 times; also the `Seeder` literal ×3, the gluetun stub ×2
    and about nine hand JSON mocks, signing helpers ×2, client configs ×3,
    and the request recipe ×6.

<!-- a gap in the numbers is a shipped item; the comment keeps the formatter from renumbering -->

97. **Title code.** Large. `ParsedTitle` duplicates `MediaSpec`, `library.rs`
    keeps its own release-token list, `parse` has two near-identical loops,
    and `resolve` takes six positional arguments.

## On hold

6. **IPv6 link-local and IPv4-mapped addresses in `is_private_ip`.** Waits on
   a decision. Its doc says link-local, but the IPv6 branch covers only
   loopback and `fc00::/7`, so `fe80::/10` reads as public; and it never
   canonicalises, so with `server.bind = "[::]:8477"` an IPv4 neighbour
   arrives as `::ffff:a.b.c.d` and reads as public too. Three callers would
   change: the local hooks' `PrivateCaller` extractor (`commands/serve.rs`)
   would admit those neighbours, the advertised-host check in `web/settings`
   would refuse a typed `fe80::` address, and an announce from `fe80::` would
   take the peer's declared IP. Widens who may call the local hooks, so it
   needs a decision first; the code is a line plus a test case.
7. **A Prowlarr catalog listing.** Blocked upstream. A per-host definition
   friends install by hand exists ([`docs/prowlarr/`](prowlarr/README.md)); one
   listing in Prowlarr's own catalog, so a friend picks "sharerr" and types one
   key, needs Prowlarr to accept a custom base URL for Cardigann indexers. That
   doc says why.

### Simplifications waiting on a decision

Each turned out to change behaviour, or to need a structure the code does not
have, once worked on.

<!-- a gap in the numbers is a shipped item; the comment keeps the formatter from renumbering -->

45. **Default trait methods for adding trackers.** Changes behaviour. The
    read-modify-write is written twice, and `set_trackers(&[])` differs per
    client. Transmission keeps a tierless text list and Deluge tiered
    objects, so a shared default needs a read-and-write-tiers pair of its
    own, and Transmission's existing list is then re-serialised rather than
    appended verbatim.

<!-- a gap in the numbers is a shipped item; the comment keeps the formatter from renumbering -->

49. **One shared `Failure` type.** Changes behaviour. Two checks sort errors
    into unreachable, auth-rejected or other, and four renderers split them
    again. Nesting the failures under one type adds a match level everywhere
    without removing any renderer's own wording; sharing the wording changes
    what each page says.

<!-- a gap in the numbers is a shipped item; the comment keeps the formatter from renumbering -->

52. **One process-wide `reqwest::Client`.** Each constructor builds its own,
    so a page load or test button pays a TLS handshake and a rebuild drops
    warm pools; friend traffic has three more. One pool per process is shared
    by every wiremock server in a test binary too, where a reused port can
    hand a test a stale connection, so it wants repeated suite runs before it
    lands.

<!-- a gap in the numbers is a shipped item; the comment keeps the formatter from renumbering -->

65. **One list of the feeds' media fields.** jackett and torznab each list
    the ten media fields. The JSON list is named fields because they carry
    its OpenAPI schema, and Jackett's names differ from the Torznab
    attributes, so one list needs a schema of its own.

<!-- a gap in the numbers is a shipped item; the comment keeps the formatter from renumbering -->

99. **`hash_key` in the store and the lighthouse.** Neither crate depends on a
    crate the other could take it from, so sharing it means a new dependency.

<!-- a gap in the numbers is a shipped item; the comment keeps the formatter from renumbering -->

103. **A tokened download without a round trip.** Each one decodes and
     re-encodes the file to rewrite its announce, which the rewrite needs as
     the code stands.
104. **Swarm tracker sweeps and announce URLs.** Changes behaviour. Stale
     swarms are swept only by an announce, and announce URLs are built as
     strings then re-parsed; building them in place would percent-encode the
     token segment.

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
