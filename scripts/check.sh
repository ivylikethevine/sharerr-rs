#!/usr/bin/env bash
# Run locally what CI's blocking jobs run, by the same commands. Every check
# step in ci.yml (and coverage.yml's floor) calls `scripts/check.sh <check>`,
# so this file is the one place a command lives and the two cannot drift.
#
#   scripts/check.sh                  same as --all
#   scripts/check.sh --fast           seconds; nothing compiles
#   scripts/check.sh --lint           --fast, plus every check that compiles
#                                     or scans without running the tests
#   scripts/check.sh --all            --lint, plus tests, MSRV and coverage
#   scripts/check.sh <check>...       just those checks, in that order
#   scripts/check.sh --install [...]  first install the pinned tools, then run
#   scripts/check.sh --list           print every check and its group
#   scripts/check.sh --msrv           print Cargo.toml's rust-version
#
# --install runs `mise install`, which installs the CI tools at the versions,
# URLs and checksums .config/mise/mise.lock holds, and `npm ci` in .github/
# for the Markdown tools. With mise on PATH, the bin directories of the tools
# it manages here go first on PATH whether or not --install ran, so once
# installed the lock's versions win over whatever else is installed.
#
# A tool that is missing locally is a skip with a note, not a failure, so a
# partial toolbox still gets an answer for the rest. Under GitHub Actions a
# skip is a failure: there, a missing tool means a broken install step, and a
# gate that skips itself would pass silently.
#
# Checks, by the ci.yml job that runs them (a job name here is a required
# check name there; see ci.yml's header):
#   quick lint                               fmt, deny, shellcheck, compose (needs
#                                            docker), terraform, zizmor, actionlint,
#                                            workflows, links, typos, markdownlint,
#                                            prettier, gitleaks, plan-scan; hadolint
#                                            (in no group: advisory)
#   clippy + tests                           clippy, test, doc (rustdoc -D warnings);
#                                            on a pull request, coverage-run and
#                                            doctest (in no group: test holds it)
#                                            in place of test
#   msrv                                     msrv (needs the rust-version toolchain)
#   advisory (semver)                       semver (in no group: advisory until a
#                                            crate is published)
#   no workflow                              mutants (in no group: run by hand)
#   scorecard.yml, after merge               osv (osv-scanner over every lockfile,
#                                            as Scorecard's Vulnerabilities check
#                                            reads them; needs the network)
#   coverage.yml, after merge                coverage = coverage-run + coverage-floor;
#                                            coverage-html and coverage-summary
#                                            render the same profile
#
# Not here, because it has no local equivalent: CI's dependency review (a
# PR-diff API).
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"

# The line-coverage floor, in percent, for the tier-1 suite. A few points
# under the measured figure (98.2% when this was set), so an ordinary change
# does not trip it and a real drop does. Raise it as coverage rises; lowering
# it is a decision to write down in the PR that does it.
COVERAGE_FLOOR_LINES=95

# Files the report leaves out, as one llvm-cov regex: test scaffolding that
# is compiled into the suite but is not product code. A trait double's
# `unimplemented!()` arm or `Debug` impl that no test reaches would otherwise
# count as an uncovered product line. Files named `tests.rs` and the `tests/`
# directories are already outside the report by cargo-llvm-cov's default.
COVERAGE_IGNORE='(^|/)(crates/sharerr-testkit/|crates/sharerr/src/test_support\.rs$)'

# Markdown tools come from .github/package-lock.json, not a global install.
node_bin=.github/node_modules/.bin

# mise's bin directories for the tools it manages here, the lock's versions
# among them, first on PATH; nothing when mise is not installed, under
# GitHub Actions, where setup-tools has put the lock's tools on PATH, or
# inside the mutation sandbox, whose PATH comes in already set
if [ "${GITHUB_ACTIONS:-}" != true ] && [ -z "${MUTANTS_SANDBOX_OUTER:-}" ] &&
  command -v mise >/dev/null 2>&1; then
  mise_bins="$(mise bin-paths 2>/dev/null | paste -sd: -)" || mise_bins=""
  [ -z "$mise_bins" ] || export PATH="$mise_bins:$PATH"
fi

fast=(fmt shellcheck compose zizmor actionlint workflows links typos markdownlint prettier plan-scan)
lint=("${fast[@]}" clippy doc deny terraform gitleaks osv)
all=("${lint[@]}" test msrv coverage)

in_ci() { [ "${GITHUB_ACTIONS:-}" = true ]; }

# _files <pathspec>... - NUL-separated files matching the pathspecs that exist
# on disk: tracked, plus untracked-but-not-ignored so a file about to be
# committed is checked too. In a CI checkout the second set is empty.
_files() {
  local f
  while IFS= read -r -d '' f; do
    [ -f "$f" ] && printf '%s\0' "$f"
  done < <(git ls-files -z --cached --others --exclude-standard -- "$@")
}

# _skip <reason> - exit status 3, which the loop at the bottom reports as a skip
_skip() {
  echo "skip: $1"
  return 3
}

# _need <tool> - the tool is on PATH, or skip. A tool mise manages here whose
# PATH binary is not the one mise gives for the lock gets a note, since its
# findings may differ from CI's.
_need() {
  local tool="$1" have want
  if ! have="$(command -v "$tool" 2>/dev/null)"; then
    _skip "$tool is not installed (scripts/check.sh --install installs the lock's)"
    return
  fi
  ! in_ci && command -v mise >/dev/null 2>&1 || return 0
  want="$(mise which "$tool" 2>/dev/null)" || return 0
  [ "$have" = "$want" ] ||
    echo "note: $have is not the lock's $want; results may differ from CI"
}

# _need_node <tool> - a Markdown tool from .github/node_modules, or skip
_need_node() {
  [ -x "$node_bin/$1" ] || _skip "$node_bin/$1 is missing (scripts/check.sh --install runs npm ci in .github/)"
}

check_fmt() {
  cargo fmt --all --check
}

check_clippy() {
  cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
}

# Broken intra-doc links and the like; rustdoc only warns by default.
check_doc() {
  RUSTDOCFLAGS="${RUSTDOCFLAGS:+$RUSTDOCFLAGS }-D warnings" \
    cargo doc --workspace --no-deps --all-features --locked
}

# --all-features compiles the tier-2 suite so it cannot rot; its #[ignore]
# keeps it from running. Never add --include-ignored (see docs/TESTING.md).
check_test() {
  cargo test --workspace --all-features --locked
}

# What coverage-run leaves out of check_test: cargo-llvm-cov instruments no
# doctest without a nightly flag.
check_doctest() {
  cargo test --workspace --all-features --locked --doc
}

# _msrv - Cargo.toml's rust-version, the one place it is parsed: check_msrv
# here, and through --msrv ci.yml's msrv job and check_tool_versions.local.sh
_msrv() {
  local msrv
  msrv="$(sed -n 's/^rust-version[[:space:]]*=[[:space:]]*"\([0-9.]*\)".*/\1/p' Cargo.toml | head -1)"
  [ -n "$msrv" ] || {
    echo "msrv: no rust-version in Cargo.toml" >&2
    return 1
  }
  echo "$msrv"
}

# `check`, not `test`: the claim is that the code compiles on the declared
# minimum. The toolchain comes from Cargo.toml's rust-version, so this has no
# version of its own to drift; ci.yml's msrv job installs it first.
check_msrv() {
  local msrv tc
  msrv="$(_msrv)" || return 1
  for tc in "$msrv" "$msrv.0"; do
    if rustup run "$tc" cargo --version >/dev/null 2>&1; then
      cargo "+$tc" check --workspace --all-targets --all-features --locked
      return
    fi
  done
  _skip "the $msrv toolchain is not installed (rustup toolchain install $msrv --profile minimal)"
}

check_deny() {
  _need cargo-deny || return
  cargo deny --all-features check advisories licenses bans sources
}

# Public API changes since the last release tag, for the crates publishing
# would ship. The workspace version is a placeholder (Cargo.toml), so the bump
# a change needs cannot be read off a version change: --release-type patch
# reports every change that needs a minor or major bump, each named with it
# (a purely additive item needs neither and is not reported). Advisory (ci.yml's `advisory (semver)`) and in no group here until a
# crate is published with a real version; then drop --release-type and move
# it into lint.
check_semver() {
  _need cargo-semver-checks || return
  local base
  base="$(git describe --tags --abbrev=0 --match 'v*' 2>/dev/null)" || {
    _skip "no v* tag to compare against (git fetch --tags)"
    return
  }
  echo "semver: public API against $base"
  cargo semver-checks --workspace --all-features --baseline-rev "$base" --release-type patch
}

# Mutation testing, by hand only: the workspace is thousands of mutants, each
# a build and a test run, so it is in no group and no workflow. .cargo/mutants.toml holds the excludes and the output
# directory; MUTANTS_ARGS narrows a run (`MUTANTS_ARGS="-p sharerr-torrent"`,
# `-j 4`, `--file crates/sharerr/src/library.rs`).
#
# Each job builds in its own copy of the tree, a few GB with its target, so
# the copies go under target/ rather than a $TMPDIR that is often RAM-backed.
# Each copy keeps its build output inside itself: a build-dir set outside the
# workspace (in a shared CARGO_HOME, say) is keyed by the workspace's path, so
# every run's fresh copy would leave a few GB there that nothing removes.
#
# A mutant is code nobody has read: it can turn a signal's target into -1 or
# 0, which reaches every process of the user, or a URL into one that leaves
# the machine. So the sitting runs in a bwrap sandbox built up from the system
# folders and the few it needs, with PID, network, IPC and user namespaces of
# its own (bwrap brings the namespace's loopback up, which wiremock needs),
# inside a systemd scope that caps its memory, tasks and CPU share. The
# namespace has no route out, so the dependencies are fetched before it
# starts. MUTANTS_MEMORY_MAX (systemd's MemoryMax=, default 75%) and
# MUTANTS_TASKS_MAX (default 4096) change the caps.
check_mutants() {
  if [ -n "${MUTANTS_SANDBOX_OUTER:-}" ]; then
    _mutants_inside
    return
  fi
  _need cargo-mutants || return
  _need bwrap || return
  _need systemd-run || return
  cargo fetch --locked || return 1
  local sandbox=() outer
  _mutants_sandbox
  outer="$(_namespaces)"
  systemd-run --user --scope \
    -p MemoryMax="${MUTANTS_MEMORY_MAX:-75%}" -p MemorySwapMax=0 \
    -p TasksMax="${MUTANTS_TASKS_MAX:-4096}" -p CPUWeight=50 \
    -- bwrap "${sandbox[@]}" --setenv MUTANTS_SANDBOX_OUTER "$outer" \
    -- "$root/scripts/check.sh" mutants
}

_namespaces() {
  echo "pid=$(readlink /proc/self/ns/pid) net=$(readlink /proc/self/ns/net)"
}

# _mutants_sandbox - bwrap's arguments into the caller's `sandbox` array. The
# root is /usr, /etc and /sys read-only, a fresh /proc, /dev, /tmp and $HOME,
# the toolchain and the PATH tools read-only, and the cargo home and the
# repository read-write: cargo locks its package cache even offline. The
# environment is cleared and only what the build needs is passed in.
_mutants_sandbox() {
  local cargo_home="${CARGO_HOME:-$HOME/.cargo}" rustup_home="${RUSTUP_HOME:-$HOME/.rustup}"
  local d tool var dirs=()
  sandbox=(--unshare-all --die-with-parent --new-session --clearenv
    --ro-bind /usr /usr --ro-bind /etc /etc --ro-bind /sys /sys
    --proc /proc --dev /dev --tmpfs /tmp --tmpfs "$HOME")
  for d in /bin /lib /lib64 /sbin; do
    if [ -L "$d" ]; then
      sandbox+=(--symlink "$(readlink "$d")" "$d")
    elif [ -d "$d" ]; then
      sandbox+=(--ro-bind "$d" "$d")
    fi
  done
  sandbox+=(--ro-bind-try "$rustup_home" "$rustup_home" --bind-try "$cargo_home" "$cargo_home")
  IFS=: read -ra dirs <<<"$PATH"
  for tool in cargo-mutants cargo rustc; do
    d="$(command -v "$tool")" && dirs+=("$(dirname "$(readlink -f "$d")")")
  done
  for d in "${dirs[@]}"; do
    case "$d" in
    "" | /bin | /sbin | /lib | /lib64 | /usr | /usr/* | "$cargo_home" | "$cargo_home"/* | "$root" | "$root"/*) ;;
    *) [ ! -d "$d" ] || sandbox+=(--ro-bind "$d" "$d") ;;
    esac
  done
  sandbox+=(--bind "$root" "$root" --chdir "$root"
    --setenv HOME "$HOME" --setenv PATH "$PATH"
    --setenv CARGO_HOME "$cargo_home" --setenv RUSTUP_HOME "$rustup_home"
    --setenv MUTANTS_ARGS "${MUTANTS_ARGS:-}")
  for var in USER LANG TERM RUSTUP_TOOLCHAIN RUSTFLAGS CARGO_INCREMENTAL CARGO_BUILD_JOBS RUST_BACKTRACE; do
    [ -z "${!var:-}" ] || sandbox+=(--setenv "$var" "${!var}")
  done
}

# The sitting itself, run by check_mutants inside the sandbox. It refuses
# unless both namespaces differ from the caller's, so a sitting can never
# run on the bare machine by this path.
_mutants_inside() {
  local rc=0 inner scratch="$root/target/mutants-tmp"
  inner="$(_namespaces)"
  echo "mutants: in $inner as pid $$; outside: $MUTANTS_SANDBOX_OUTER"
  if [ "${inner%% *}" = "${MUTANTS_SANDBOX_OUTER%% *}" ] ||
    [ "${inner##* }" = "${MUTANTS_SANDBOX_OUTER##* }" ]; then
    echo "mutants: not in a PID and network namespace of its own; refusing" >&2
    return 1
  fi
  mkdir -p "$scratch"
  # shellcheck disable=SC2086 # MUTANTS_ARGS is flags, word-split on purpose
  TMPDIR="$scratch" CARGO_BUILD_BUILD_DIR='{workspace-root}/target' CARGO_NET_OFFLINE=true \
    cargo mutants ${MUTANTS_ARGS:-} || rc=$?
  # cargo-mutants exits 3 when a mutant timed out; here 3 means a skip.
  [ "$rc" -ne 3 ] || rc=1
  return "$rc"
}

# The Dockerfile's lint, advisory (ci.yml's quick lint reports it without
# failing): DL3008 and its neighbours are about a Debian mirror's churn, not
# a defect here. `.hadolint.yaml` gives a reason per silenced rule; any other
# finding exits non-zero.
check_hadolint() {
  _need hadolint || return
  hadolint -c .hadolint.yaml docker/Dockerfile
}

# Every tracked shell script, composite-action helpers included, rather than
# a hand-kept list.
check_shellcheck() {
  _need shellcheck || return
  _files '*.sh' | xargs -0 --no-run-if-empty shellcheck
}

# `compose config` reads files only, but it is still docker's CLI plugin.
check_compose() {
  docker compose version >/dev/null 2>&1 || {
    _skip "docker compose is not available"
    return
  }
  .github/scripts/validate_compose.sh
}

# The lighthouse modules, by OpenTofu: fmt over the whole tree; init +
# validate in every directory holding *.tf. -backend=false: validation needs
# the providers' schemas, never state. Provider plugins go under target/
# rather than a .terraform/ in the tree.
check_terraform() {
  _need tofu || return
  local base=docker/deploy/lighthouse/terraform dir data rc=0
  tofu fmt -check -recursive -diff "$base" || rc=1
  while IFS= read -r dir; do
    echo "tofu validate: $dir"
    data="$root/target/tofu/${dir//\//_}"
    TF_DATA_DIR="$data" tofu -chdir="$dir" init -backend=false -input=false -no-color >/dev/null || {
      rc=1
      continue
    }
    TF_DATA_DIR="$data" tofu -chdir="$dir" validate -no-color || rc=1
  done < <(_files "$base/**/*.tf" | xargs -0 -n1 dirname | sort -u)
  return "$rc"
}

check_zizmor() {
  _need zizmor || return
  # The repo root rather than .github/: zizmor honours .gitignore only when
  # it walks from the root, and .github/node_modules holds vendored workflows.
  zizmor --no-progress .
}

check_actionlint() {
  _need actionlint || return
  if in_ci; then actionlint -color; else actionlint; fi
}

check_workflows() {
  _need yq || return
  .github/scripts/lint_workflows.sh
}

# Offline: relative links and #fragments only, so it cannot flake on someone
# else's server. link-check.yml sweeps external URLs weekly.
check_links() {
  _need lychee || return
  _files '*.md' | xargs -0 --no-run-if-empty \
    lychee --config lychee.toml --offline --include-fragments --no-progress
}

# A typo can live in Rust source as easily as in a doc: the whole tree.
check_typos() {
  _need typos || return
  typos
}

check_markdownlint() {
  _need_node markdownlint-cli2 || return
  _files '*.md' | xargs -0 --no-run-if-empty \
    "$node_bin/markdownlint-cli2" --config .markdownlint.yaml
}

check_prettier() {
  _need_node prettier || return
  _files '*.md' | xargs -0 --no-run-if-empty "$node_bin/prettier" --check
}

# Full history; CI checks out with fetch-depth: 0 for the same answer.
# .gitleaks.toml carries the known false positives, each with a reason.
check_gitleaks() {
  _need gitleaks || return
  gitleaks git --redact --no-banner --config .gitleaks.toml .
}

# The committed plans (docs/plans/) and agent rules (.claude/rules/), for a
# developer's paths, addresses and names, and through gitleaks for secrets:
# both are public once merged. Locally the scan reads the developer's own
# lists. A hosted runner has none, and the login the scan blocks there is a
# word a plan about CI spells, so an allow file excuses it.
check_plan-scan() {
  _need rg || return
  _need jq || return
  local data
  if in_ci; then
    data="${RUNNER_TEMP:-${TMPDIR:-/tmp}}/plan-scan"
    mkdir -p "$data"
    printf 'runner\n' >"$data/allow"
    PLAN_SCAN_DIR="$data" .claude/plan-scan
  else
    .claude/plan-scan
  fi
}

# Cargo.lock and .github/package-lock.json as Scorecard reads them after a
# merge, run before one. An osv-scanner.toml beside a lockfile (.github's)
# accepts the advisories it lists for that lockfile alone.
check_osv() {
  _need osv-scanner || return
  osv-scanner scan source --recursive .
}

# No incremental cache: the instrumented tree is rebuilt whole, never edited
# in a loop, so the cache would only take disk.
check_coverage-run() {
  _need cargo-llvm-cov || return
  CARGO_INCREMENTAL=0 cargo llvm-cov --workspace --all-features --locked --no-report
}

# The three readers of the profile coverage-run left behind; none reruns
# the suite. One `cargo llvm-cov report`, so the ignore regex cannot
# differ between the floor, the HTML and the badge figure.
_cov_report() {
  cargo llvm-cov report --ignore-filename-regex "$COVERAGE_IGNORE" "$@"
}

check_coverage-floor() {
  _need cargo-llvm-cov || return
  _cov_report --summary-only --fail-under-lines "$COVERAGE_FLOOR_LINES"
}

check_coverage-html() {
  _need cargo-llvm-cov || return
  _cov_report --html --output-dir coverage-html
}

# Stdout is the summary table alone, for a caller that keeps it in a file.
check_coverage-summary() {
  _need cargo-llvm-cov || return
  _cov_report --summary-only
}

check_coverage() {
  check_coverage-run && check_coverage-floor
}

install_tools() {
  if command -v mise >/dev/null 2>&1; then
    echo "install: mise install (the CI tools at .config/mise/mise.lock's versions)"
    mise install
    mise_bins="$(mise bin-paths 2>/dev/null | paste -sd: -)" || mise_bins=""
    [ -z "$mise_bins" ] || export PATH="$mise_bins:$PATH"
  else
    echo "install: no mise on PATH - the CI tools will skip unless installed otherwise" >&2
  fi
  if command -v npm >/dev/null 2>&1; then
    echo "install: npm ci in .github/ (markdownlint-cli2, prettier)"
    npm ci --prefix .github --ignore-scripts --no-audit --no-fund >/dev/null
  else
    echo "install: no npm on PATH - markdownlint and prettier will skip" >&2
  fi
}

usage() {
  sed -n '3,16s/^# \{0,1\}//p' "${BASH_SOURCE[0]}"
}

checks=()
install=0
for arg in "$@"; do
  case "$arg" in
  --fast) checks+=("${fast[@]}") ;;
  --lint) checks+=("${lint[@]}") ;;
  --all) checks+=("${all[@]}") ;;
  --install) install=1 ;;
  --list)
    printf 'fast: %s\nlint: %s\nall:  %s\n' "${fast[*]}" "${lint[*]}" "${all[*]}"
    exit 0
    ;;
  --msrv)
    _msrv
    exit
    ;;
  -h | --help)
    usage
    exit 0
    ;;
  -*)
    echo "check.sh: unknown option $arg" >&2
    usage >&2
    exit 2
    ;;
  *)
    declare -F "check_$arg" >/dev/null || {
      echo "check.sh: unknown check '$arg' (--list shows them)" >&2
      exit 2
    }
    checks+=("$arg")
    ;;
  esac
done
[ "$install" -eq 0 ] || install_tools
[ "${#checks[@]}" -gt 0 ] || checks=("${all[@]}")

passed=()
failed=()
skipped=()
for c in "${checks[@]}"; do
  if [ "${#checks[@]}" -gt 1 ]; then echo "==> $c"; fi
  rc=0
  "check_$c" || rc=$?
  if [ "$rc" -eq 0 ]; then
    passed+=("$c")
  elif [ "$rc" -eq 3 ] && ! in_ci; then
    skipped+=("$c")
  else
    [ "$rc" -ne 3 ] || echo "check.sh: '$c' cannot skip under GitHub Actions - the install step above it failed" >&2
    failed+=("$c")
  fi
done

if [ "${#checks[@]}" -gt 1 ]; then
  echo
  echo "passed:  ${passed[*]:-none}"
  [ "${#skipped[@]}" -eq 0 ] || echo "skipped: ${skipped[*]}"
  [ "${#failed[@]}" -eq 0 ] || echo "FAILED:  ${failed[*]}"
fi
[ "${#failed[@]}" -eq 0 ]
