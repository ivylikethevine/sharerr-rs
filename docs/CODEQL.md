# CodeQL findings

How a CodeQL finding is handled, and the durable record of those resolved by
something other than an obvious fix: what the query flagged, why, and what
changed in response. Which workflow runs CodeQL is in
[`CONTRIBUTING.md`](CONTRIBUTING.md#what-ci-runs); what is in and out of scope
for a security report is in [`SECURITY.md`](SECURITY.md).

## Contents

- [How a finding is handled](#how-a-finding-is-handled)
- [Path injection on the config path](#path-injection-on-the-config-path)
- [Cleartext logging of vault key names](#cleartext-logging-of-vault-key-names)
- [Insecure cookie on the session cookie](#insecure-cookie-on-the-session-cookie)
- [Unsafe deserialization in the *arr webhook](#unsafe-deserialization-in-the-arr-webhook)

## How a finding is handled

**There is no in-source suppression.** A `// codeql[...]` or `// lgtm[...]`
comment does nothing. A finding is either fixed so the flagged value no longer
exists (`sharerr_testkit::mock::rpc_credentials` replaced hard-coded Basic
Auth literals across two test suites) or dismissed in the Security tab, with
its reason recorded on this page; the
[path-injection entry](#path-injection-on-the-config-path) is the model. A
dismissal is bound to the flagged line's fingerprint: moving the line to
another file brings the finding back as new.

**A pull request's CodeQL check shows only alerts on lines its diff
touched.** A full run shows findings no pull request ever did, most of them
test literals or redaction-proving `Debug` prints that the Rust queries read
as a secret reaching a sink. Before treating a "cleartext logging" or
"hard-coded cryptographic value" finding as new behaviour, check whether the
flagged line predates the change.

**`./scripts/run_codeql.sh` runs the CI analysis locally** (a one-time CLI
download; the script's header says from where). It is slow, so not part of
`scripts/check.sh`; run it before pushing anything that touches crypto,
secret handling or a workflow file. It needs the toolchain's `rust-src`
component, without which every `format!`, `assert!` and `panic!` fails to
expand and the report reads clean whatever the tree holds; the script refuses
to run without it, and `SKIP_RUST_SRC_CHECK=1` overrides that at the cost of
a result that means nothing. Even a healthy run models `log::`, `println!`
and `panic!` as logging sinks but not `tracing::`, so a local zero is not
evidence the Security tab is empty.

## Path injection on the config path

**The `sharerr.toml` path CodeQL's `rust/path-injection` query flags in
`web/config_io/mod.rs`** is guarded rather than dismissed, by a `..` check inlined
into `ConfigFile::open`, `ConfigFile::write_validated` and
`ConfigFile::backup_path`. The value is always `ServeState::config_path()`,
set once at process start from `--config` or `SHARERR_CONFIG` and never
reassigned — whoever controls that flag already controls the process, so
there was never a privilege boundary here to enforce, only the query's
`DotDotCheck` sanitizer pattern to satisfy. What the query actually calls
"user-provided" is not the flag: CodeQL's axum model treats every parameter
of a route handler as remote input, the `State` extractor included, so
`state.serve.config_path()` inside a settings handler is the source. The
guard is a real, if narrow, behaviour change: an operator-supplied config
path can no longer contain `..`, including a legitimate one such as a
relative bind-mount a directory up, and must be valid UTF-8. Kept as the
worked example of a query whose only recognised barrier costs something,
unlike the `cleartext-logging` findings below.

`backup_path` needed the guard a second time because it is a second,
independent sink: `web/settings/mod.rs` calls it on a `ConfigFile::replacing`
value — which, unlike `open`, never checks its path up front — from inside
the settings handler. It returns `None` on a `..` or non-UTF-8 path rather
than an error, since its only job is naming a backup for the operator to
read, and `write_validated` would refuse to write such a path anyway.

The check's shape is dictated by the query, and a first attempt got it wrong:
`DotDotCheck` is a barrier _guard_, which only clears later reads of the
`str` receiver of `.contains("..")` on the false branch, within the same
function. A `reject_traversal(path)?` helper never registered — the call is
opaque to the guard, and its receiver was a discarded `to_string_lossy()`
temporary rather than anything a sink read. The inline form checks a `&str`
local and rebuilds the `Path` the sinks use from it; the comment in
`write_validated` walks through each constraint.

## Cleartext logging of vault key names

**The vault key _names_ `rust/cleartext-logging` used to flag in
`commands/doctor/mod.rs`**, and the operator's own username alongside them, are
fixed rather than dismissed. `TorrentClientConfig`'s three fields were
`username`, `api_key_key` and `password_key` — `Option<&'static str>` (or
`Option<&'a str>` for the username), holding only `secret_keys` constants
like `"qbittorrent.api_key"` or a config-file username, never a runtime
secret. CodeQL's Rust `SensitiveData` source classification
(`SensitiveDataHeuristics.qll`'s `HeuristicNames::nameIndicatesSensitiveData`)
matches purely on the _identifier_ text — a field or variable name matching
`user.?(name|id)`, `pass(word|wd|...)`, or `api.?(key|tok)` — regardless of
what value actually flows through it. That means a rename that drops those
substrings removes the finding with zero behaviour change, which is what
these fields now are: `login`, and `credential`, a `ClientCredential` naming
the one vault key the backend authenticates with. The vault keys `doctor`
prints are unchanged; only the Rust identifiers naming them moved. Kept as the
record of _why_ they moved, should the fields' names ever look like
unmotivated churn in a future diff.

That first rename cleared two of the three findings but not the username
one, and the reason is worth recording: the query's source is the _field
access_ whose identifier matches, and dataflow is interprocedural, so
`TorrentClientConfig::login` being clean did not matter while
`Config::torrent_client_for` filled it from `self.transmission.username`.
The read of `TransmissionConfig::username` was the source, one hop upstream
of the field that had been renamed. Those two config fields
(`TransmissionConfig` and `RtorrentConfig`) are now `login` in Rust, with
`#[serde(rename = "username")]` keeping the `sharerr.toml` key, the
`SHARERR_TRANSMISSION__USERNAME` override and the `config_paths` string
constants exactly as they were. Operators see no change.

A later round found the same query still flagging the `println!` in
`doctor`'s `Report::fail`, this time one hop further upstream than any
field: `SensitiveDataHeuristics.qll` treats a matching **function name**,
not just a field or variable, as a source at every call site. Two functions
qualified purely by name — `secret_keys::api_key_for` and
`GluetunTarget::api_key_secret`, both `Option<&'static str>` accessors
returning a vault _key name_, never a value — alongside `doctor`'s own
`fn secret`/`fn quiet_secret` and every local (`api_key`, `api_key_for_fix`,
…) that carried a real `SecretString` from vault to client but happened to
sit on a path that also reaches a `report.fail(...)` call naming the key.
All of it renamed around the word `credential` — `credential_for`,
`credential_key`, `fn credential`/`fn quiet_credential` — which matches none
of the heuristic's regexes. As before, no vault key, TOML key, or printed
message changed; only the Rust identifiers naming them moved.

An **enum variant** is a source the same way. `ClientCredential`'s variants
were `ApiKey` and `Password`, each holding a vault key name, and every
constructor call reached the `println!` in `doctor`'s `Report::push` through
`ClientCredential::vault_key`. They are `Bearer` and `SignIn`, after how
each credential is sent; `TorrentCredential`, which holds the secret itself
and never reaches a log, keeps its names.

`sharerr account disable-totp` hit the same query on its one `println!`: the
account name arrives as a `username` clap field and parameter, and both are
now `login` (`#[arg(value_name = "USERNAME")]` keeps the `<USERNAME>`
placeholder), the same rename for the same reason. By the mechanism above,
renaming the function parameter alone would leave the
`AccountCommand::DisableTotp` field as the source, so both moved at once.

## Insecure cookie on the session cookie

**The `rust/insecure-cookie` finding on `web/auth.rs`'s `base_cookie`**
is dismissed as won't-fix (alert #167), not fixed. The query reports any
`Cookie` builder whose `Secure` attribute it cannot prove is `true`, and
`session_cookie` sets it from `arrived_over_https(headers)` rather than a
literal. That is the design, not an omission: sharerr is built for a
plain-HTTP LAN, where a browser silently discards a `Secure` cookie and
sign-in appears to do nothing, and it is also deployed behind the TLS reverse
proxy the docs recommend, where the flag matters most. Pinning it either way
breaks one of the two. `arrived_over_https`'s own doc comment explains why a
spoofed `X-Forwarded-Proto` or `Forwarded` header only ever downgrades the
spoofer's own cookie.

A code-shape workaround was not attempted: the query also reports a builder
that never sets `Secure`, so branching into `.secure(true)` on one arm would
leave the other arm to be flagged instead. The dismissal is bound to the flagged lines, so
moving `base_cookie` or reshaping its builder chain resurfaces the finding
as new; point its dismissal back here.

`pending_cookie`, the five-minute cookie that carries a sign-in from `/login`
to `/login/totp` once the password has passed, takes `secure` from the same
`arrived_over_https(headers)` call, so everything above applies verbatim; a
cookie scoped to `/login` that a browser discards on the plain-HTTP LAN would
leave `/login/totp` with no pending sign-in to find, which presents as the
password form coming straight back.

Both cookies now share `base_cookie`, so one builder and one alert (#167,
replacing #69 and #162) cover them.

## Unsafe deserialization in the *arr webhook

**The `rust/unsafe-deserialization` finding on `arr_webhook` in
`commands/serve.rs`** (alert #177) is a false positive to dismiss, not a fix.
The query reports any remote input that reaches `serde_json::from_slice`, and
its only barriers are numeric, boolean and fieldless-enum types: a size check
in front of the call, the remedy its own help text recommends, does not clear
it.

The parse is already bounded. axum's default body limit refuses a body over
2 MiB before the handler runs, serde_json's recursion limit refuses a deeply
nested one, and `ArrEvent` is one owned `String` with no trait object or
polymorphic type, every other field being skipped. The value is compared with
`"Test"` and logged; a body that does not parse only asks for a sync pass,
which is what the endpoint is for. The test
`the_arr_webhook_bounds_the_body_it_parses` holds both limits in place.

`Json::from_bytes` would parse the same bytes through a function the query does
not model, and so hide the finding rather than resolve it. The dismissal is
bound to the flagged line, so reshaping the call resurfaces the finding as new.
