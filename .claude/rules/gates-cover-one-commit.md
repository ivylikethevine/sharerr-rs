---
paths:
  - "**/scripts/**"
  - "**/tests/**"
  - "**/test/**"
  - "**/docs/RUNS.md"
  - "**/docs/reports/**"
  - "**/CHANGELOG.md"
---

# A gate covers one commit

A gate (a replay, a benchmark, a soak, a corpus run, a full suite a ship,
release or merge decision rests on) covers the exact commit and settings it
ran on, and nothing after.

- Record the commit, the settings and the tool versions with the result. A run
  over a dirty tree records its diff, or it gates nothing.
- Any later change un-gates the tree: a one-line fix, a switch flipped, a
  settings value, code added behind a switch that ships off. Re-run the gate
  on the new commit. A lighter check passing on the new tree, or a run of only
  the part the change can reach, is reported as that, with the part skipped
  named, and does not stand in for the gate.
- Before a ship decision, diff the tree against the gate run's commit and
  settings. A non-empty diff means the gate is pending: say so and launch it
  then, before anything else.
- The one exception is a diff that holds documentation only: Markdown files
  under `docs/` and the root `README.md`, and nothing else. The gate then
  stands for the later commit, unless the gate or a CI job reads or checks
  those files, or a build ships them. `AGENTS.md`, `CLAUDE.md` and anything
  under `.claude/` steer an agent and are not documentation here.
- Never stitch one result from runs on different commits.
- A gate that did not finish, or whose first output does not prove it ran on
  the intended commit, is not a result: report it as not run.
- A record says "gated" only with the run's name and the commit it ran on;
  under the exception it names both commits, the one the gate ran on and the
  one it stands for.
