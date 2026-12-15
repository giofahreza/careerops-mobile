# Career Ops Rust REST server

This crate is the production server target for the migration tracked in
[`../docs/rust-migration-progress.md`](../docs/rust-migration-progress.md). It
does not invoke legacy Career Ops Node scripts or a terminal interface. Routes
that draft answers may launch the user's selected local AI CLI; on Windows, an
npm-installed CLI shim is resolved to its local `.js` entrypoint and launched
directly through Node without a shell.

The Rust server currently registers these routes:

- `GET /api/version`
- `GET`, `PUT /api/appearance`
- `GET`, `POST /api/answers`
- `GET /api/application-kit`
- `GET`, `PUT`, `DELETE /api/assistant/chats`
- `GET /api/clis`
- `GET /api/usage`
- `GET /api/company-history`
- `GET /api/company-history/cards`
- `GET /api/company-history/signals`
- `GET`, `POST /api/reposts`
- `GET /api/cover-pdf`
- `POST /api/cv-reveal`
- `GET`, `POST /api/cv`
- `GET /api/cv-pdf`
- `GET /api/doctor`
- `GET /api/documents`
- `POST /api/jd/extract`
- `GET /api/logo`
- `GET`, `POST /api/pipeline/capture`
- `GET`, `POST /api/followups/cadence`
- `GET /api/followups`
- `POST`, `DELETE /api/followups/log`
- `POST`, `DELETE /api/followups/override`
- `POST /api/followups/seed`
- `POST /api/inbox/skip`
- `GET`, `POST /api/memory`
- `GET /api/output`
- `GET`, `POST /api/page-format`
- `GET`, `POST /api/personalization`
- `GET /api/pipeline`
- `POST /api/portals`
- `POST /api/profile`
- `GET /api/quiet-companies`
- `GET /api/report/shape`
- `POST /api/status`
- `GET`, `PUT /api/prep-progress`

The API migration is incomplete. The migration ledger records parity status,
remaining legacy contracts, and workflow coverage for each route.

`GET /api/assistant/chats` lists versioned chat summaries or reads a chat by
UUID. `PUT` validates and cleans messages, then saves them atomically with
revision checks and same-page retry recovery. `DELETE` requires the current
revision. Conversations stay in `.career-ops-web/chats/` under the selected
data root, with the shared per-chat lock and stale-lock recovery.

`GET /api/application-kit` lists saved application kits newest first from
`data/application-kits/`. AI kit generation and edits that synchronize with
the tracker remain in the migration ledger as incomplete.

`GET /api/company-history` reads one company's evidence card;
`GET /api/company-history/cards` returns the full structured report and
`GET /api/company-history/signals` returns privacy-limited no-response-friction
records. The `silenceWindowDays` and `includeStale=true` query parameters apply
to all three routes. `followupsPath` and `scanHistoryPath` can select alternate
source files on all three routes. Relative paths start at the selected data
root; absolute paths are accepted only when canonical resolution keeps them
inside that root. Missing paths, directories, traversal, and external symlinks
return HTTP 400. The CLI's human-readable `--summary` is replaced by the
structured report.

`GET /api/quiet-companies` compares interview rounds with tracker rows that are
still in `Interview`, using the profile's `rejection_latency.courtesy_days` or
the 30-day default. It returns elapsed-time observations and copyable blacklist
suggestions; it does not change the tracker or blacklist.

`GET /api/reposts` returns full repost clusters with `windowDays` and
`minSpanDays` controls. `POST /api/reposts` accepts `retainDays` and optional
`dryRun`; a write prunes only eligible old scan-history rows under the shared
pipeline lock, saves the original bytes to `scan-history.tsv.bak`, and returns
the resulting report.

`GET /api/cover-pdf` resolves a cover by company or tracker application. For an
application it uses the report's indexed cover first, then the report number or
the role slug to avoid returning another application at the same company.

`POST /api/cv-reveal` resolves the same CV or cover selectors and asks the
platform's native file browser to reveal the selected PDF.

`GET /api/answers` reads saved application answers or evaluation drafts from a
contained report. `POST /api/answers` saves the free-text group, preserving the
other answer groups and prior versions under the report's shared lock. Requests
with `draft:true` also save generated answers after a read-only planner run.
Claude Code, Codex, and Pi have verified read-only launch rules; other installed
CLIs receive HTTP 501 until their permission controls are verified. Sensitive
questions and answers requiring confirmation stay blank, and timed-out planners
are stopped before the report is saved.

`POST /api/jd/extract` accepts a multipart `file` upload in PDF, DOCX,
Markdown, or text format. It reads uploaded content without saving it. PDF
parsing runs in a child process with a 20-second timeout and a 256 MiB memory
limit.

`GET /api/logo` accepts either a validated `domain` or a company name. It
proxies Google favicon lookups through the Rust server and stores permanent
positive and confirmed-negative results under `.career-ops-web/logo-cache/` in
the selected data root. Transient provider failures are not cached.

`POST /api/status` updates a selected tracker row under the shared tracker lock,
records transition history, and runs the Applied follow-up hook. An Interview
transition starts a detached browser capture. Set
`CAREER_OPS_BROWSER_EXECUTABLE` to a browser executable, or make Chromium,
Chrome, or Edge available on `PATH`; without one, the status update succeeds
and the archive is skipped. The archive implementation is still being checked
against the legacy capture workflow.

## Run

The REST API adds URL or pasted job descriptions through
GET/POST /api/pipeline/capture. URL capture lookup uses the GET route; POST
records a URL or pasted JD. It never commits or evaluates. The optional
extension receiver is a separate Rust listener:

    cargo run --release --bin career-ops-capture-server

It listens on 127.0.0.1:7788 by default and stores the extension token at
data/.capture-token. Its token-protected POST /capture supports the legacy
commit, opt-in push, and optional detached evaluation behavior. Pass --no-eval
to disable evaluation. It refuses non-loopback binds unless
CAREER_OPS_CAPTURE_ALLOW_NETWORK=1 is set.

```sh
cargo run --release
```

The server listens on `127.0.0.1:3000` by default. `PORT` or `-p/--port`
changes the port; `-H/--hostname` explicitly selects the bind host.
`CAREER_OPS_WEB_ALLOWED_HOSTS` opts in named hosts and selects the bind address;
invalid or wildcard entries fail at startup. `CAREER_OPS_ALLOWED_ORIGINS` opts
in browser origins, including extension origins, through the same request guard
used by the legacy web server.

`CAREER_OPS_CODE_ROOT` selects the install/system root. `CAREER_OPS_ROOT`, then
`CAREER_OPS_DATA_DIR`, selects the user data root; otherwise the server reads a
`.career-ops-data` marker from the code root, then defaults to the crate's code
root. Claude Code plugin copies default to `~/career-ops-data`, and explicit
roots inside a replaceable plugin copy are refused. `/api/appearance` reads and
atomically writes `config/ui-appearance.json` under that user data root while
preserving a damaged file for the user to repair.

The version response keeps the legacy JSON fields. `version` identifies this
runtime as Rust; `coreVersion` reports the crate version, `channel` follows the
legacy prerelease rules, and `sha` is captured at build time or supplied through
`CAREER_OPS_GIT_SHA`.
