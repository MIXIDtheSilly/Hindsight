# Contributing to Hindsight

Thanks for helping! Hindsight is licensed under the [AGPLv3](LICENSE); by contributing you
agree your work is released under the same license.

## The one hard rule: privacy

**Never store prompt text, code, file paths, file contents, command lines or tool output.**
Only lengths, typed-vs-pasted ratios, line counts and keyed hashes may be recorded.

The single exception is text the user deliberately writes to Byte (answers and notes), in
`EventMeta::checkin_text`. It's allowed only on check-in events (`Event::check_text`, enforced
by both daemon and server) and is readable only by its author (and by a reviewer who opens a
flagged person's answer, which is logged). Don't widen it. Snapshot pictures are uploaded
only for their owner, and never on the event itself.

- Put sensitive strings through `hindsight_core::privacy::Hasher`; don't add free-text fields
  to `EventMeta` (it rejects unknown fields on purpose).
- Events (which hold no content, by the rule above) are uploaded to the server in hash-chained
  batches, and the server computes all credited time. Never add a way for a client to report
  totals the server would trust.
- Adapters that read agent payloads must have a test proving the secret strings never appear
  in the serialized events (see `crates/hindsight-daemon/src/hook.rs`).

A change that weakens this will not be merged, even if everything else is great.

## Setup

You need Rust (the stable toolchain is pinned by `rust-toolchain.toml`), Node 20+ and Docker.

```sh
docker compose up -d                       # Postgres
cp .env.example .env
(cd apps/desktop && npm install && npm run build)   # the app embeds this at compile time
cargo build --workspace
```

On Linux the desktop app also needs the Tauri system libraries (the full list is in
[`.github/workflows/ci.yml`](.github/workflows/ci.yml); see also
[the Tauri prerequisites](https://v2.tauri.app/start/prerequisites/)). Building the daemon and
server needs none of this: `cargo build -p hindsight-daemon -p hindsight-server`.

## Before you open a PR

CI runs exactly these, so please run them first:

```sh
(cd apps/desktop && npm ci && npm run check && npm run build)
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
DATABASE_URL=postgres://hindsight:hindsight@localhost:5432/hindsight cargo test --workspace
```

CI also builds the app for Windows, macOS and Linux on every pull request.

The server's integration test creates a throwaway database, so it never touches your dev data.
Without `DATABASE_URL` it is skipped.

## Guidelines

- **Keep the daemon light.** It targets under about 20 MB of idle RAM on a 10-year-old laptop:
  no background screen capture (snapshots happen only when asked), no polling loops beyond
  presence's 5-second check, no new heavy dependencies without a good reason.
- **Nothing an antivirus would flag.** No keyboard hooks, no raw input: presence asks the OS
  for the idle time and the focused app, nothing more.
- **Test the logic that decides time.** Anything touching `attention.rs`, the hash chain or
  validation needs unit tests, including the awkward edge cases.
- **sqlx queries are runtime queries** (no `query!` macros) so builds never need a database.
  Schema changes go in a new numbered file in `crates/hindsight-server/migrations/`; never edit
  one that has shipped.
- **No `unsafe`.** It is forbidden workspace-wide.
- Keep PRs focused, and explain *why* in the description.
- Commit messages: a short imperative summary line, then details if needed.

## Adding an adapter

An adapter turns another tool's activity into `Event`s. Look at `adapters/claude-code` and
`crates/hindsight-daemon/src/hook.rs` for the pattern (`codex.rs`, `copilot.rs`, `cursor.rs`,
`antigravity.rs`, `gemini.rs` and `zed_agent.rs` are the others): map the payload to events, store lengths
and hashes only, print nothing to stdout, and document exactly what is recorded in the
adapter's README and [https://hindsight.hackclub.com/docs/privacy](https://hindsight.hackclub.com/docs/privacy). If installing it touches the user's
config, add it to `hindsight-daemon connect` / `disconnect` (`connect.rs`).

## Reporting security issues

Please don't open a public issue for vulnerabilities (especially anything that could let someone
forge or backdate time). Contact the maintainers privately instead.
