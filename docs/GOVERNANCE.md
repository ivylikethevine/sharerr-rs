# Governance

How decisions get made, who holds which role, and what happens to the
project if the one person currently running it disappears. [The
README](../README.md) covers using sharerr;
[`CONTRIBUTING.md`](CONTRIBUTING.md) covers submitting a change; this page is
about who decides and why, for the parts neither of those documents.

## Contents

- [Decision-making model](#decision-making-model)
- [Roles](#roles)
- [How a change gets in](#how-a-change-gets-in)
- [Continuity](#continuity)

## Decision-making model

sharerr is a **single-maintainer project**. There is no steering committee,
no vote, and no second person to appeal a decision to;
[`.github/CODEOWNERS`](https://github.com/ivylikethevine/sharerr-rs/blob/main/.github/CODEOWNERS)
names one owner for the whole tree.

Decisions are still made in the open: direction lives in
[the roadmap](ROADMAP.md), design tradeoffs in
[`docs/DESIGN.md`](DESIGN.md) and [`docs/LIGHTHOUSE.md`](LIGHTHOUSE.md), and
anything feature-sized starts as a public issue before a PR.

## Roles

| Role        | Who                                                                                                                      | What they can do                                                                                                                                                                                |
| ----------- | ------------------------------------------------------------------------------------------------------------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Maintainer  | `@ivylikethevine`, per [`.github/CODEOWNERS`](https://github.com/ivylikethevine/sharerr-rs/blob/main/.github/CODEOWNERS) | Reviews and merges PRs, cuts releases, holds repo admin access, sets the project's direction in [the roadmap](ROADMAP.md), triages security reports.                                            |
| Contributor | Anyone who opens a PR                                                                                                    | Proposes a change. No merge rights; every PR is reviewed by the maintainer before it lands, per the CI table in [`CONTRIBUTING.md`](CONTRIBUTING.md#what-ci-runs).                              |
| Reporter    | Anyone who opens an issue, a discussion, or a private security advisory                                                  | Raises a bug, a feature request, or a vulnerability report. See [`docs/SUPPORT.md`](SUPPORT.md) and [`docs/SECURITY.md`](SECURITY.md#reporting-a-vulnerability) for the right channel for each. |

**Becoming a maintainer**: there is no process yet. One will be decided and
recorded here if sustained contribution calls for it.

## How a change gets in

The maintainer reviews and merges every change; the steps a contributor
takes, from the issue to the signed commits `main`'s ruleset requires, are in
[`CONTRIBUTING.md`](CONTRIBUTING.md).

## Continuity

All access (GitHub repository admin, pushing the `v*` tags that release
unattended through the `release` environment, the GHCR packages) sits with
the one maintainer account. sharerr holds no user data of its own: no hosted
accounts, no telemetry, nothing collected from any instance but the
maintainer's. Every secret an instance holds lives on that operator's own
machine, encrypted with a key only they hold, so losing the maintainer
exposes nobody. The project is MIT-licensed ([`LICENSE.md`](../LICENSE.md))
with its full source, history, and CI configuration public, so a fork by
anyone willing to pick it up needs no permission. That is the continuity
plan; the OpenSSF badge's `bus_factor` criterion is recorded as unmet in
[`OPENSSF-IMPROVEMENTS.md`](OPENSSF-IMPROVEMENTS.md).
