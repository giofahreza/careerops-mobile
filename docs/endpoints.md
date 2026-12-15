# Endpoint inventory: Career Ops web, capture, and Rust servers

Inventory date: 2026-12-14. Scope: reachable HTTP surfaces and outbound service destinations in the legacy checkout and the Rust migration crate. Ordinary navigation links, documentation URLs, tests, and private local IPC are excluded.

## Listener and reachability

The legacy web launchers are `npm run dev` / `npm start` in `career-ops-1.41.0/web/server.mjs` and root `npm run ui` in `career-ops-1.41.0/scripts/ui-server.mjs`. They start one Next.js listener. Default port is `3000`; `PORT` or `-p/--port` can change it. The wrapper binds to `127.0.0.1` by default. `CAREER_OPS_WEB_ALLOWED_HOSTS` can opt in named hosts and select a wider bind; an explicit Next `-H/--hostname` flag also controls the bind. See `web/server.mjs`, `web/src/lib/bind-host.mjs`, `web/src/proxy.ts`, and `web/README.md` → “Exposing it beyond this machine”.

`src/proxy.ts` gates pages and API requests with the same-origin/Fetch Metadata and Host checks. `CAREER_OPS_ALLOWED_ORIGINS` is an explicit origin allowlist; `CAREER_OPS_WEB_ALLOWED_HOSTS` controls allowed non-loopback hosts and the wrapper bind. These are reachability/CSRF checks, not user authentication. No login/authentication layer was found. The proxy excludes Next build assets and `/_next/image` from this guard.

The optional capture extension receiver is launched independently with root `npm run capture:server` (`career-ops-1.41.0/capture-server.mjs`). It defaults to `127.0.0.1:7788`; `--host` and `--port` change the bind, and non-loopback binding is refused unless `CAREER_OPS_CAPTURE_ALLOW_NETWORK=1`. `GET /health` is unauthenticated. `POST /capture` requires the token in `data/.capture-token`; origin access is restricted to Chrome extension origins. `--no-eval` or `CAREER_OPS_CAPTURE_EVAL=off` disables the optional detached evaluation. The extension's capture write and optional evaluation are not part of the Next listener.

The migration target is the Rust Axum listener in `rust/src/main.rs`, launched with `cargo run --release`. It defaults to loopback port `3000`; `PORT`, `-p/--port`, `-H/--hostname`, `CAREER_OPS_WEB_ALLOWED_HOSTS`, and `CAREER_OPS_ALLOWED_ORIGINS` affect binding and request access. It is an alternative production entrypoint to the legacy Next service, not a second listener started by the same launcher. Its optional extension receiver is launched separately with `cargo run --release --bin career-ops-capture-server`.

The legacy web `server.mjs` also starts `generate-pdf.mjs --pdf-server`. That helper communicates over a private Unix socket or Windows named pipe, not an HTTP listener, so it is excluded from the HTTP endpoint count. Scheduled-job helpers likewise do not create a second web listener. The Go dashboard is a terminal interface and contains no HTTP listener.

## Inbound API routes

All paths below are served by the same Next.js listener and pass through the common proxy guard. Path parameters use `{name}` notation. Query parameters do not change the route identity. Each row groups only the explicit methods declared for that one path; source references point to the export lines.

| Path | Explicit methods | Source declarations |
| --- | --- | --- |
| `/api/answers` | GET, POST | `career-ops-1.41.0/web/src/app/api/answers/route.ts` (GET:137, POST:154) |
| `/api/appearance` | GET, PUT | `career-ops-1.41.0/web/src/app/api/appearance/route.ts` (GET:30, PUT:36) |
| `/api/application-kit` | GET, POST, PATCH | `career-ops-1.41.0/web/src/app/api/application-kit/route.ts` (GET:435, POST:443, PATCH:571) |
| `/api/apply/close` | POST | `career-ops-1.41.0/web/src/app/api/apply/close/route.ts` (POST:9) |
| `/api/apply/drive` | POST | `career-ops-1.41.0/web/src/app/api/apply/drive/route.ts` (POST:20) |
| `/api/apply/fill` | POST | `career-ops-1.41.0/web/src/app/api/apply/fill/route.ts` (POST:18) |
| `/api/apply/prefill` | POST | `career-ops-1.41.0/web/src/app/api/apply/prefill/route.ts` (POST:25) |
| `/api/apply/session` | POST | `career-ops-1.41.0/web/src/app/api/apply/session/route.ts` (POST:16) |
| `/api/assistant/chats` | GET, PUT, DELETE | `career-ops-1.41.0/web/src/app/api/assistant/chats/route.ts` (GET:10, PUT:18, DELETE:27) |
| `/api/assistant` | POST | `career-ops-1.41.0/web/src/app/api/assistant/route.ts` (POST:45) |
| `/api/clis` | GET | `career-ops-1.41.0/web/src/app/api/clis/route.ts` (GET:11) |
| `/api/company-history` | GET | `career-ops-1.41.0/web/src/app/api/company-history/route.ts` (GET:20) |
| `/api/cover-pdf` | GET | `career-ops-1.41.0/web/src/app/api/cover-pdf/route.ts` (GET:25) |
| `/api/cv/ingest` | POST | `career-ops-1.41.0/web/src/app/api/cv/ingest/route.ts` (POST:74) |
| `/api/cv` | GET, POST | `career-ops-1.41.0/web/src/app/api/cv/route.ts` (GET:13, POST:31) |
| `/api/cv-pdf` | GET | `career-ops-1.41.0/web/src/app/api/cv-pdf/route.ts` (GET:22) |
| `/api/cv-reveal` | POST | `career-ops-1.41.0/web/src/app/api/cv-reveal/route.ts` (POST:10) |
| `/api/cv-studio/{n}/rewrite` | POST | `career-ops-1.41.0/web/src/app/api/cv-studio/[n]/rewrite/route.ts` (POST:22) |
| `/api/cv-studio/{n}` | GET, PUT, POST | `career-ops-1.41.0/web/src/app/api/cv-studio/[n]/route.ts` (GET:18, PUT:28, POST:44) |
| `/api/doctor` | GET | `career-ops-1.41.0/web/src/app/api/doctor/route.ts` (GET:31) |
| `/api/documents` | GET | `career-ops-1.41.0/web/src/app/api/documents/route.ts` (GET:8) |
| `/api/explore/add` | POST | `career-ops-1.41.0/web/src/app/api/explore/add/route.ts` (POST:11) |
| `/api/explore/ai` | POST | `career-ops-1.41.0/web/src/app/api/explore/ai/route.ts` (POST:51) |
| `/api/explore` | POST | `career-ops-1.41.0/web/src/app/api/explore/route.ts` (POST:18) |
| `/api/followups/cadence` | GET, POST | `career-ops-1.41.0/web/src/app/api/followups/cadence/route.ts` (GET:103, POST:150) |
| `/api/followups/log` | POST, DELETE | `career-ops-1.41.0/web/src/app/api/followups/log/route.ts` (POST:31, DELETE:118) |
| `/api/followups/override` | POST, DELETE | `career-ops-1.41.0/web/src/app/api/followups/override/route.ts` (POST:45, DELETE:73) |
| `/api/followups` | GET | `career-ops-1.41.0/web/src/app/api/followups/route.ts` (GET:16) |
| `/api/followups/seed` | POST | `career-ops-1.41.0/web/src/app/api/followups/seed/route.ts` (POST:11) |
| `/api/inbox/skip` | POST | `career-ops-1.41.0/web/src/app/api/inbox/skip/route.ts` (POST:30) |
| `/api/jd/extract` | POST | `career-ops-1.41.0/web/src/app/api/jd/extract/route.ts` (POST:23) |
| `/api/keyword-match` | GET | `career-ops-1.41.0/web/src/app/api/keyword-match/route.ts` (GET:21) |
| `/api/linkedin-import` | POST | `career-ops-1.41.0/web/src/app/api/linkedin-import/route.ts` (POST:110) |
| `/api/logo` | GET | `career-ops-1.41.0/web/src/app/api/logo/route.ts` (GET:31) |
| `/api/memory` | GET, POST | `career-ops-1.41.0/web/src/app/api/memory/route.ts` (GET:8, POST:15) |
| `/api/output` | GET | `career-ops-1.41.0/web/src/app/api/output/route.ts` (GET:54) |
| `/api/page-format` | GET, POST | `career-ops-1.41.0/web/src/app/api/page-format/route.ts` (GET:26, POST:38) |
| `/api/patterns` | GET | `career-ops-1.41.0/web/src/app/api/patterns/route.ts` (GET:21) |
| `/api/pdf-ready` | POST | `career-ops-1.41.0/web/src/app/api/pdf-ready/route.ts` (POST:18) |
| `/api/personalization` | GET, POST | `career-ops-1.41.0/web/src/app/api/personalization/route.ts` (GET:38, POST:47) |
| `/api/pipeline/capture` | POST | `career-ops-1.41.0/web/src/app/api/pipeline/capture/route.ts` (POST:19) |
| `/api/pipeline` | GET | `career-ops-1.41.0/web/src/app/api/pipeline/route.ts` (GET:9) |
| `/api/portals` | POST | `career-ops-1.41.0/web/src/app/api/portals/route.ts` (POST:21) |
| `/api/portals/verify` | GET | `career-ops-1.41.0/web/src/app/api/portals/verify/route.ts` (GET:25) |
| `/api/prep-progress` | GET, PUT | `career-ops-1.41.0/web/src/app/api/prep-progress/route.ts` (GET:17, PUT:28) |
| `/api/profile` | POST | `career-ops-1.41.0/web/src/app/api/profile/route.ts` (POST:64) |
| `/api/quiet-companies` | GET | `career-ops-1.41.0/web/src/app/api/quiet-companies/route.ts` (GET:21) |
| `/api/report/shape` | GET | `career-ops-1.41.0/web/src/app/api/report/shape/route.ts` (GET:33) |
| `/api/role-change-radar` | POST | `career-ops-1.41.0/web/src/app/api/role-change-radar/route.ts` (POST:9) |
| `/api/run` | POST | `career-ops-1.41.0/web/src/app/api/run/route.ts` (POST:44) |
| `/api/runs/save` | POST | `career-ops-1.41.0/web/src/app/api/runs/save/route.ts` (POST:26) |
| `/api/scheduled-jobs/{id}` | PATCH, DELETE | `career-ops-1.41.0/web/src/app/api/scheduled-jobs/[id]/route.ts` (PATCH:12, DELETE:26) |
| `/api/scheduled-jobs/{id}/run` | POST | `career-ops-1.41.0/web/src/app/api/scheduled-jobs/[id]/run/route.ts` (POST:72) |
| `/api/scheduled-jobs` | GET, POST | `career-ops-1.41.0/web/src/app/api/scheduled-jobs/route.ts` (GET:18, POST:27) |
| `/api/scheduler` | GET, POST | `career-ops-1.41.0/web/src/app/api/scheduler/route.ts` (GET:15, POST:19) |
| `/api/stats` | GET | `career-ops-1.41.0/web/src/app/api/stats/route.ts` (GET:25) |
| `/api/status` | POST | `career-ops-1.41.0/web/src/app/api/status/route.ts` (POST:55) |
| `/api/templates/default` | POST | `career-ops-1.41.0/web/src/app/api/templates/default/route.ts` (POST:15) |
| `/api/templates/delete` | POST | `career-ops-1.41.0/web/src/app/api/templates/delete/route.ts` (POST:10) |
| `/api/templates/duplicate` | POST | `career-ops-1.41.0/web/src/app/api/templates/duplicate/route.ts` (POST:9) |
| `/api/templates/file` | GET, PUT | `career-ops-1.41.0/web/src/app/api/templates/file/route.ts` (GET:22, PUT:34) |
| `/api/templates/preview` | GET | `career-ops-1.41.0/web/src/app/api/templates/preview/route.ts` (GET:10) |
| `/api/templates/rename` | POST | `career-ops-1.41.0/web/src/app/api/templates/rename/route.ts` (POST:14) |
| `/api/templates` | GET | `career-ops-1.41.0/web/src/app/api/templates/route.ts` (GET:12) |
| `/api/tracker/delete` | POST | `career-ops-1.41.0/web/src/app/api/tracker/delete/route.ts` (POST:22) |
| `/api/upskill` | GET | `career-ops-1.41.0/web/src/app/api/upskill/route.ts` (GET:20) |
| `/api/usage` | GET | `career-ops-1.41.0/web/src/app/api/usage/route.ts` (GET:66) |
| `/api/version` | GET | `career-ops-1.41.0/web/src/app/api/version/route.ts` (GET:49) |
| `/api/whats-new` | GET | `career-ops-1.41.0/web/src/app/api/whats-new/route.ts` (GET:24) |

### Framework-generated methods and streaming

No route module explicitly exports `HEAD` or `OPTIONS`. Next.js supplies `OPTIONS` for each route path and `HEAD` where that path has a `GET` handler; those framework methods are not included in the explicit-method count above. `GET` pages and API routes are subject to the same proxy guard.

Streaming HTTP responses are returned by `POST /api/run`, `/api/explore`, `/api/explore/ai`, `/api/assistant`, `/api/apply/drive`, `/api/apply/prefill`, and `/api/cv/ingest`. These are streamed HTTP responses (text or NDJSON), not SSE or WebSocket endpoints. PDF and logo handlers return binary HTTP responses.

## Rust migration API routes

These are explicit declarations in `rust/src/lib.rs::build_app`. They are served by the Rust listener above and do not yet replace all legacy routes. The listed count excludes framework-generated methods.

| Path | Explicit methods | Source declarations |
| --- | --- | --- |
| `/api/answers` | GET, POST | `rust/src/lib.rs` |
| `/api/apply/close` | POST | `rust/src/lib.rs` + `rust/src/apply_safety.rs` + `rust/src/apply_browser.rs` |
| `/api/apply/drive` | POST | `rust/src/lib.rs` + `rust/src/apply_drive.rs` + `rust/src/apply_browser.rs` + `rust/src/apply_greenhouse.rs` + `rust/src/answer_planner.rs` + `rust/src/cv_pdf.rs` |
| `/api/apply/fill` | POST | `rust/src/lib.rs` + `rust/src/apply_fill.rs` + `rust/src/apply_browser.rs` + `rust/src/cv_pdf.rs` |
| `/api/apply/prefill` | POST | `rust/src/lib.rs` + `rust/src/apply_prefill.rs` + `rust/src/apply_browser.rs` + `rust/src/answer_planner.rs` |
| `/api/apply/session` | POST | `rust/src/lib.rs` + `rust/src/apply_safety.rs` + `rust/src/apply_browser.rs` + `rust/src/apply_greenhouse.rs` + `rust/src/browser_egress.rs` |
| `/api/assistant` | POST | `rust/src/lib.rs` + `rust/src/assistant.rs` |
| `/api/application-kit` | GET, POST, PATCH | `rust/src/lib.rs` + `rust/src/application_kit.rs` |
| `/api/assistant/chats` | GET, PUT, DELETE | `rust/src/lib.rs` + `rust/src/assistant_chats.rs` |
| `/api/appearance` | GET, PUT | `rust/src/lib.rs` |
| `/api/clis` | GET | `rust/src/lib.rs` |
| `/api/company-history` | GET | `rust/src/lib.rs` + `rust/src/company_history.rs` |
| `/api/company-history/cards` | GET | `rust/src/lib.rs` + `rust/src/company_history.rs` |
| `/api/company-history/signals` | GET | `rust/src/lib.rs` + `rust/src/company_history.rs` |
| `/api/reposts` | GET, POST | `rust/src/lib.rs` + `rust/src/company_history.rs` |
| `/api/cover-pdf` | GET | `rust/src/lib.rs` + `rust/src/cv_pdf.rs` |
| `/api/cv` | GET, POST | `rust/src/lib.rs` |
| `/api/cv/ingest` | POST | `rust/src/lib.rs` + `rust/src/cv_ingest.rs` + `rust/src/jd_extract.rs` |
| `/api/cv-studio/{n}` | GET, PUT, POST | `rust/src/lib.rs` + `rust/src/cv_studio.rs` |
| `/api/cv-studio/{n}/rewrite` | POST | `rust/src/lib.rs` + `rust/src/cv_studio.rs` |
| `/api/cv-pdf` | GET | `rust/src/lib.rs` + `rust/src/cv_pdf.rs` |
| `/api/cv-reveal` | POST | `rust/src/lib.rs` + `rust/src/cv_pdf.rs` |
| `/api/doctor` | GET | `rust/src/lib.rs` |
| `/api/documents` | GET | `rust/src/lib.rs` |
| `/api/explore` | POST | `rust/src/lib.rs` + `rust/src/explore.rs` |
| `/api/explore/add` | POST | `rust/src/lib.rs` + `rust/src/explore_add.rs` |
| `/api/explore/ai` | POST | `rust/src/lib.rs` + `rust/src/explore_ai.rs` |
| `/api/followups` | GET | `rust/src/lib.rs` |
| `/api/followups/cadence` | GET, POST | `rust/src/lib.rs` |
| `/api/followups/log` | POST, DELETE | `rust/src/lib.rs` |
| `/api/followups/override` | POST, DELETE | `rust/src/lib.rs` |
| `/api/followups/seed` | POST | `rust/src/lib.rs` |
| `/api/inbox/skip` | POST | `rust/src/lib.rs` |
| `/api/jd-archive` | GET | `rust/src/lib.rs` + `rust/src/jd_archive_audit.rs` |
| `/api/jd/extract` | POST | `rust/src/lib.rs` |
| `/api/keyword-match` | GET, POST | `rust/src/lib.rs` + `rust/src/keyword_match.rs` |
| `/api/linkedin-import` | POST | `rust/src/lib.rs` + `rust/src/linkedin_import.rs` + `rust/src/explore_add.rs` |
| `/api/liveness/check` | POST | `rust/src/lib.rs` + `rust/src/liveness.rs` |
| `/api/logo` | GET | `rust/src/lib.rs` + `rust/src/logo.rs` |
| `/api/memory` | GET, POST | `rust/src/lib.rs` |
| `/api/output` | GET | `rust/src/lib.rs` |
| `/api/page-format` | GET, POST | `rust/src/lib.rs` |
| `/api/patterns` | GET | `rust/src/lib.rs` + `rust/src/patterns.rs` |
| `/api/pdf-ready` | POST | `rust/src/lib.rs` + `rust/src/pdf_ready.rs` |
| `/api/personalization` | GET, POST | `rust/src/lib.rs` |
| `/api/pipeline` | GET | `rust/src/lib.rs` |
| `/api/pipeline/capture` | GET, POST | `rust/src/lib.rs` + `rust/src/capture.rs` |
| `/api/portals` | POST | `rust/src/lib.rs` |
| `/api/portals/verify` | GET | `rust/src/lib.rs` + `rust/src/portals_verify.rs` |
| `/api/prep-progress` | GET, PUT | `rust/src/lib.rs` |
| `/api/profile` | POST | `rust/src/lib.rs` |
| `/api/quiet-companies` | GET | `rust/src/lib.rs` + `rust/src/quiet_companies.rs` |
| `/api/report/shape` | GET | `rust/src/lib.rs` |
| `/api/role-change-radar` | POST | `rust/src/lib.rs` + `rust/src/role_change_radar.rs` |
| `/api/run` | POST | `rust/src/lib.rs` + `rust/src/run.rs` + `rust/src/run_persist.rs` |
| `/api/runs/save` | POST | `rust/src/lib.rs` + `rust/src/runs_save.rs` |
| `/api/scan/feeds` | POST | `rust/src/lib.rs` + `rust/src/scan_feeds.rs` |
| `/api/scan/hn` | POST | `rust/src/lib.rs` + `rust/src/hn_scan.rs` + `rust/src/privacy_guard.rs` + `rust/src/explore_add.rs` |
| `/api/scan/run` | POST | `rust/src/lib.rs` + `rust/src/scan_run.rs` + `rust/src/scan_feeds.rs` + `rust/src/scheduled_jobs.rs` + `rust/src/explore_add.rs` |
| `/api/scheduled-jobs/{id}` | PATCH, DELETE | `rust/src/lib.rs` + `rust/src/scheduled_jobs.rs` |
| `/api/scheduled-jobs/{id}/run` | POST | `rust/src/lib.rs` + `rust/src/scheduled_jobs.rs` + `rust/src/scan_feeds.rs` + `rust/src/explore_add.rs` |
| `/api/scheduled-jobs` | GET, POST | `rust/src/lib.rs` + `rust/src/scheduled_jobs.rs` |
| `/api/scheduler` | GET, POST | `rust/src/lib.rs` + `rust/src/scheduler.rs` |
| `/api/stats` | GET | `rust/src/lib.rs` + `rust/src/stats.rs` |
| `/api/table-freshness` | GET | `rust/src/lib.rs` + `rust/src/table_freshness.rs` |
| `/api/templates/default` | POST | `rust/src/lib.rs` + `rust/src/template_catalog.rs` |
| `/api/templates/delete` | POST | `rust/src/lib.rs` + `rust/src/template_edit.rs` |
| `/api/templates/duplicate` | POST | `rust/src/lib.rs` + `rust/src/template_edit.rs` |
| `/api/templates/file` | GET, PUT | `rust/src/lib.rs` + `rust/src/template_edit.rs` |
| `/api/templates` | GET | `rust/src/lib.rs` + `rust/src/template_catalog.rs` |
| `/api/templates/preview` | GET | `rust/src/lib.rs` + `rust/src/template_preview.rs` |
| `/api/templates/rename` | POST | `rust/src/lib.rs` + `rust/src/template_edit.rs` |
| `/api/whats-new` | GET | `rust/src/lib.rs` + `rust/src/whats_new.rs` |
| `/api/status` | POST | `rust/src/lib.rs` |
| `/api/tracker/delete` | POST | `rust/src/lib.rs` + `rust/src/tracker_delete.rs` |
| `/api/version` | GET | `rust/src/lib.rs` |
| `/api/usage` | GET | `rust/src/lib.rs` + `rust/src/usage.rs` |
| `/api/upskill` | GET, POST | `rust/src/lib.rs` + `rust/src/upskill.rs` + `rust/src/keyword_match.rs` |
| `/api/upskill/report` | POST | `rust/src/lib.rs` + `rust/src/upskill.rs` |

`POST /api/keyword-match` applies the legacy 200 UTF-16-unit floor to pasted JD text and fetched known-ATS text. Under that floor, only `http_gone`, `expired_body`, and `expired_body_soft` liveness verdicts return `unavailable`; listing-page, past-deadline, redirect-only, challenge, and generic short text return `insufficient`. Questions follow each legacy pattern's own guards, so hard closure questions and `job expired?` remain closure signals while `Applications closed?` stays insufficient. AC-365 maps valid ATS URLs with missing JD text or a caught adapter error to `fetch-miss`, matching the legacy fetcher’s null-result handling. Broader keyword-match parity remains in progress.

`POST /api/liveness/check` runs the API-first liveness rung for Greenhouse, Lever, Workable, and Ashby postings. Greenhouse company URLs with a numeric `gh_jid` use a fixed-host embed request with automatic redirects disabled; Rust accepts only a validated 301/302 Greenhouse redirect whose `for` board and token match, then checks the specific public job API. Workable direct URLs map to the per-posting API; short share URLs require a validated same-host redirect preserving the shortcode. Workable 404/410 means expired, while a published posting is active and an unknown readable state remains inconclusive without a browser retry. Ashby checks the requested ID against a bounded board response; only a valid board that omits the posting means expired. Greenhouse 404/410 means expired; Lever is active only on 200 because its public API can omit confidential live jobs. Inconclusive results identify whether browser verification is required. This route currently performs no browser fallback and writes neither `liveness-checks.tsv` nor `scan-history.tsv`.

`POST /api/apply/session` applies URL and ATS preflight, then launches an
isolated ChromeDriver session. A local Rust HTTP/CONNECT proxy rejects private
destinations and pins direct connections to checked DNS results. The route
returns the page title, extracted form fields, and a screenshot, and keeps the
browser session alive for subsequent apply operations. Install Chrome and a
matching ChromeDriver, setting `CAREER_OPS_CHROMEDRIVER` when it is not on
`PATH`. The controller does not attach to an existing browser or use a user
profile. It scans up to 64 top-level and nested frame contexts and keeps the
richest form's fields, with the top-level page title as fallback. `/api/apply/fill`
uses those server-retained frame paths for text fill, resume upload, and read-back,
and checks password controls across searched frames. Session opening now tries
recognized visible consent banners in the top-level page before extraction and
reports an informational issue when it attempts an accept button. It also maps
the initial document response's authentication, region, bot-check, rate-limit,
server, and removed-page statuses to the legacy blocking messages before DOM
work. ChromeDriver performance logs supply the final response headers/status,
with Navigation Timing as a status-only fallback. No-form diagnostics also
mirror the legacy closed/expired wording and exact listing-route path boundaries;
visible captcha and multi-step warnings use the legacy widget-size and
submit-suppression rules (AC-359/360). AC-361 enriches Greenhouse fields from
the fixed public questions endpoint after initial Apply recovery and during
drive finalization, with an 8-second timeout and fail-open behavior. When no
form is found and a CLI is selected, an otherwise unclassified page stays open
and returns `needsDrive: true` so `/api/apply/drive` can continue (AC-362);
classified blockers still close. After extraction/recovery, AC-363 checks the
current page and richest form frame for unsupported ATS and configured handoff
hosts before enrichment or session retention. A refusal returns the existing
unsupported-session body and closes the browser; unreadable frame URLs do not
block a supported form. Broader failure classification, AI
interpretation, and full AI/browser behavior remain incomplete.
`/api/apply/fill` and full `/api/apply/drive` resolve the tailored
PDF for the application and attach it only to resume/CV file controls. A
private renamed upload copy stays available until its browser session closes
or expires; other file fields remain for the user.
`POST /api/apply/drive` streams no-store NDJSON from a bounded Claude browser
planner over the retained Rust WebDriver session. It snapshots the top document
and nested frames, bounded to 64 frame contexts and 280 controls. Each turn gets
fresh frame-specific references; their frame paths stay in Rust's retained
session state. Actions are rechecked in their source frame, then the controller
restores the top frame. Unsupported ATS/handoff checks cover the top page and
selected form frame. Full-drive typing and choice clicks are limited to reviewed
answers, and the final handoff reuses the native field and required-answer
checks and tailored-CV upload gate. The current slice remains partial: it does
not reproduce every legacy multilingual submit-control and control-label rule,
planner event, browser retry, or failure classification. Drive finalization also
enriches Greenhouse fields from the retained session URL's public question
schema (AC-361).
If the initial session request returned `needsDrive: true` for a generic
no-form page, this route continues from that retained browser session.

`POST /api/apply/close` validates an object body, returns idempotent success for
missing or unknown session IDs, and closes a matching live browser and
ChromeDriver process. Sessions expire after 15 minutes and are pruned on the
next session open.

`POST /api/apply/fill` validates the request, uses only form fields retained
with the live Rust browser session, blanks unedited protected or AI-directed
answers unless the selected profile states an allowed value, avoids consent
checkboxes, verifies required fields, and can move the browser window on-screen
when the legacy handoff gate passes. It reads the controls back and reports
mismatches, required empty fields, unverified values, and visible validation
messages. It never clicks a submission control. This is a partial port:
tailored CV lookup/attachment uses the shared legacy resolver and retains its
renamed temporary copy for the session. Session extraction and `/fill` now
target fields in nested frames; `/api/apply/drive` snapshots and targets nested
frame controls using server-retained paths. Broader custom widget, full apply
handoff, and browser-focus parity remain open.

`POST /api/apply/prefill` streams no-store NDJSON diagnostics and a `done`
event after running the selected local planner against the title and fields
retained by the session. Its prompt fences page text as untrusted JSON and uses
the readable source for the tailored CV selected for that application, with
`cv.md` as the fallback. It salvages JSON from planner output, then applies the
profile-answer and AI-directed-question gates before returning drafts. Planner
stdout/stderr and total runtime are bounded; prompt spill files are temporary.
The route is registered as a partial native handler; broader apply-drive,
browser, and CLI parity remain open.

`GET /api/cv-studio/{n}` resolves a tracker row to its linked report, reads
that report's indexed tailored HTML under `output/`, and returns a block tree,
keyword comparison, normalized saved edits, and stale-source status. `PUT`
supports ordered autosaves with stale-source checks and preserves a recorded
PDF-export error; `POST` supports keyword lookup and restores an available full
CV in the shared PDF index after Reset. The HTML/Markdown parser is still a
partial port. Save-for-apply rendering and several editor behaviors remain open.
`POST /api/cv-studio/{n}/rewrite` resolves a local AI CLI, restricts Claude,
Codex, and Pi to their read-only modes, and allows Grok with its legacy
unrestricted-access warning. It returns a parsed bullet, matched job keywords,
and any dash warning. Native checks reject unsupported metric strings,
recognized new tool names after legacy tool-introduction phrases, configured
and stock phrases, and a limited set of changed action verbs when enough
meaningful words anchor the rewrite to its source bullet. The legacy semantic
fact, full bullet-drift, and complete metric audits are not yet ported. Local
AI CLI egress remains configured inside the selected CLI.

`GET /api/scheduled-jobs` returns the stored jobs and run history with
`Cache-Control: no-store`. The collection's `POST` creates an active UUID-v4
job; the item route updates or soft-deletes it. These operations preserve the
legacy `jobs`/`runs`/`queue` JSON store, default to
`{DATA_ROOT}/data/scheduled-jobs.json`, honor `CAREER_OPS_SCHEDULED_JOBS_PATH`,
and serialize mutations through the adjacent directory lock. Schedule input
normalizes timezone, cadence, weekday constraints, and Explore filters in Rust.
`POST /api/scheduled-jobs/{id}/run` executes supported portal scans in Rust,
persists accepted offers to the existing pipeline and scan-history files, and
records claim-fenced run completion. It fails closed with HTTP 501 for the
`full` engine, any enabled `tracked_companies` entry, or any enabled job-board
feed outside the nineteen native adapters; no JavaScript process is started.
`GET /api/scheduler` reports the platform task, external heartbeat, and runner
lock using native Rust code. It reports `available: false` until the native
scheduled worker can execute the full queue. `POST /api/scheduler` remains
limited to one asynchronous native due-job pass. It queues active due jobs
with the stored timezone and weekday cadence, then tries one queued `portals`
job whose configured feeds are supported by the native scanner. `full` jobs,
unsupported feeds, LinkedIn inbox polling, repeated worker ticks, and OS
scheduler installation/migration remain open. The in-process worker can be
interrupted with the server; stale claims are recovered on a later pass.

The three company-history routes accept `silenceWindowDays` and `includeStale`.
They also accept optional `followupsPath` and `scanHistoryPath` query values;
relative paths resolve from the selected data root, and absolute paths must
canonicalize to regular files beneath that root.

`GET /api/patterns` accepts `minThreshold` (a non-negative safe integer,
default 5), plus `minVendorN` and `minFamilyN` (positive safe integers,
defaults 8 and 20). Invalid or duplicate values return HTTP 400. The route
reads tracker and report files without writing them or launching JavaScript.

`GET /api/upskill` returns the legacy `{available,reason,data}` envelope and the
schema-v2 aggregate over linked evaluation reports. It requires five scored
reports by default, reads the selected CV/profile to exclude known skills, confines report
links to `reports/`, and reports repeated blockers from recent Skip/Discarded
evaluations. It is read-only and launches no JavaScript.

`GET /api/upskill?minReports=N` exposes the legacy `--min-reports` option over
HTTP. `N` must be one positive integer; the default is 5. Invalid, repeated, or
unknown query parameters return HTTP 400. The report-generation endpoint keeps
the default threshold.

`POST /api/upskill` accepts either `{ "jdText": "..." }` or
`{ "url": "https://..." }` and returns the legacy targeted-analysis data shape
inside the same envelope. Local JD files are read by the client and sent as
`jdText`; the server does not accept an arbitrary filesystem path. URL input uses
native ATS adapters when available, otherwise a bounded public static-page fetch
that pins DNS answers and refuses redirects. The JSON body is limited to 1 MiB,
URL values to 2,048 bytes, and fetched text is compacted to 12,000 characters.
Invalid input returns 400, an oversized request returns 413, and a failed fetch
returns 502. The endpoint reads the selected CV/profile and does
not write files or launch JavaScript. Pages that require browser rendering
remain incomplete.

`POST /api/upskill/report` generates the dated `data/upskill/report-YYYY-MM-DD.md`
artifact under the selected data root and returns its Markdown, path, top-gap
evidence, and diff highlights. It compares only the newest earlier report, and
only when the schema versions match. Missing or insufficient analysis data
returns 422 without creating the report directory. Since no native model or web
search provider is configured for this workflow, the report explicitly says
that synthesis and the learning plan were skipped.

`GET /api/templates` defaults to `kind=cv` and accepts `kind=cover` for cover
letter templates. It merges shipped templates from the code root with user
templates under `data/templates`; a user template overrides a shipped template
with the same name. The selected profile's template is returned as `defaultName`.

`POST /api/templates/default` accepts `{ "name": "…", "kind": "cv"|"cover" }`
and defaults `kind` to `cv`. It validates that the selected HTML template resolves,
then updates only `cv.template` or `cover_letter.template` in the selected profile.
The existing profile is required; successful updates create the usual backup and
preserve supported comments and line endings. This route does not launch JavaScript.

`GET /api/templates/file?name=…&kind=cv` reads an owned user template and returns
its text with a SHA-256 version. `PUT /api/templates/file` accepts the template
name, text, version, and optional kind; it validates the optimistic version,
ownership boundary, size, required placeholders, and declared pack partials before
creating a backup and atomically replacing the file. Shipped templates, symlinked
files, linked packs outside the user template root, stale versions, and invalid
HTML edits are refused. Validation runs in Rust and does not launch JavaScript.

`POST /api/templates/duplicate` accepts `{ "from": "…", "name": "…", "kind": "cv"|"cover" }`
and defaults `kind` to `cv`. It copies a resolvable shipped or user template into
the user layer, including a pack's `sections/` directory, and returns the new name.
Names follow the legacy lowercase letters/digits/single-hyphens rule (maximum 40
characters, excluding `standard`). The route does not launch JavaScript.

`POST /api/templates/delete` accepts `{ "name": "…", "kind": "cv"|"cover" }`
and defaults `kind` to `cv`. It removes only an owned user template, refuses the
selected default, shipped templates, and linked folders outside the user root,
and cleans owned pack files only when no other template remains in that pack.

`POST /api/templates/rename` accepts `{ "name": "…", "to": "…", "kind": "cv"|"cover" }`
and defaults `kind` to `cv`. It renames only an owned user template; if it is the
profile default, the profile follows with a backup. A failed profile write rolls
the file move back. Both routes run in Rust without launching JavaScript.

`GET /api/templates/preview?name=…&kind=cv` renders the selected template using
bundled fictional sample content. It defaults to CV templates, returns standalone
HTML with `Cache-Control: no-store`, applies a restrictive sandbox CSP header and
adds a CSP meta tag for iframe `srcdoc` use. The renderer is native Rust and does
not read the user's CV or launch JavaScript.

The explicit Rust count is 77 unique paths and 101 method/path pairs. Axum also serves `HEAD` through the 42 paths with a `GET` declaration, with an empty response body; no `OPTIONS` route is registered. These framework methods are separate from the explicit count. The Rust API includes the migrated legacy routes plus additional REST contracts for CLI capabilities; method behavior and test coverage are tracked in `docs/rust-migration-progress.md`.

## Optional capture receiver routes

The separately launched capture receiver in `career-ops-1.41.0/capture-server.mjs` has these registrations. `OPTIONS` is a path-wide preflight response; it does not authenticate, while the actual capture POST requires the token.

| Path | Explicit methods | Reachability and source |
| --- | --- | --- |
| `*` (any path) | OPTIONS | CORS preflight handler at `career-ops-1.41.0/capture-server.mjs` (258); permits the `POST, GET, OPTIONS` method list and `Content-Type, X-Capture-Token` headers. |
| `/health` | GET | `career-ops-1.41.0/capture-server.mjs` (262); unauthenticated status/version response. |
| `/capture` | POST | `career-ops-1.41.0/capture-server.mjs` (265); requires `X-Capture-Token` or bearer token, returns CORS access only to matching Chrome extension origins, caps request bodies at 2 MiB, writes a capture, and may start one detached evaluation when enabled and requested. |

The receiver has 2 concrete paths and 3 explicit method/path patterns when the path-wide `OPTIONS *` handler is counted. `POST /capture` can push only when the request explicitly sets `push: true`; its default is local capture without push.

## Rust optional extension capture receiver

The standalone Rust binary `career-ops-capture-server` replaces the legacy optional listener. Run it with `cargo run --release --bin career-ops-capture-server`; its default bind is `127.0.0.1:7788`. It uses the same resolved data root as the main server. Non-loopback binding requires `CAREER_OPS_CAPTURE_ALLOW_NETWORK=1`.

| Path | Explicit methods | Reachability and source |
| --- | --- | --- |
| `*` (any path) | OPTIONS | CORS preflight middleware in `rust/src/capture.rs`; permits `POST, GET, OPTIONS` and `Content-Type, X-Capture-Token`, reflecting only Chrome extension origins. |
| `/health` | GET | Unauthenticated version/health response in `rust/src/capture.rs`. |
| `/capture` | POST | `rust/src/capture.rs`; requires the token in `data/.capture-token`, limits JSON bodies to 2 MiB, writes through the shared capture service, and supports explicit push and evaluation controls. |

The extension token is generated on first run with user-only permissions on Unix. Evaluation is enabled unless `--no-eval` or `CAREER_OPS_CAPTURE_EVAL=off` disables it.

## Page routes

These 19 App Router pages render on the same listener. They are not counted as API method/path pairs.

| Path | Source |
| --- | --- |
| `/analytics` | `career-ops-1.41.0/web/src/app/analytics/page.tsx` |
| `/apply` | `career-ops-1.41.0/web/src/app/apply/page.tsx` |
| `/config` | `career-ops-1.41.0/web/src/app/config/page.tsx` |
| `/cv` | `career-ops-1.41.0/web/src/app/cv/page.tsx` |
| `/documents` | `career-ops-1.41.0/web/src/app/documents/page.tsx` |
| `/explore` | `career-ops-1.41.0/web/src/app/explore/page.tsx` |
| `/followups` | `career-ops-1.41.0/web/src/app/followups/page.tsx` |
| `/jobs/{id}` | `career-ops-1.41.0/web/src/app/jobs/[id]/page.tsx` |
| `/jobs` | `career-ops-1.41.0/web/src/app/jobs/page.tsx` |
| `/output` | `career-ops-1.41.0/web/src/app/output/page.tsx` |
| `/` | `career-ops-1.41.0/web/src/app/page.tsx` |
| `/pipeline/{id}/apply` | `career-ops-1.41.0/web/src/app/pipeline/[id]/apply/page.tsx` |
| `/pipeline/{id}/cv-studio` | `career-ops-1.41.0/web/src/app/pipeline/[id]/cv-studio/page.tsx` |
| `/pipeline/{id}` | `career-ops-1.41.0/web/src/app/pipeline/[id]/page.tsx` |
| `/pipeline/compare` | `career-ops-1.41.0/web/src/app/pipeline/compare/page.tsx` |
| `/pipeline` | `career-ops-1.41.0/web/src/app/pipeline/page.tsx` |
| `/portals` | `career-ops-1.41.0/web/src/app/portals/page.tsx` |
| `/scheduled-scans` | `career-ops-1.41.0/web/src/app/scheduled-scans/page.tsx` |
| `/workspace` | `career-ops-1.41.0/web/src/app/workspace/page.tsx` |

## Other inbound/framework surfaces

- `/icon.svg` is the static App Router icon from `src/app/icon.svg`.
- `/_next/image` is Next.js's built-in image optimizer route. It is excluded from `src/proxy.ts`'s matcher; no `next/image` usage was found in the app source.
- Next's development server provides a development-only HMR WebSocket on this listener. It is framework-managed, not an app-declared upgrade handler; its exact internal path depends on the Next.js dev bundler/runtime and is not pinned in this source tree.
- No app-owned WebSocket upgrade handler, SSE route, webhook ingress, or metrics listener was found on the Next.js listener. Its streaming routes above are ordinary HTTP responses; the separate capture receiver and its `/health` route are documented above.
- `src/app/api/templates/manage.ts` is an imported helper for the template route modules, not a route module or separate endpoint. No other unmounted HTTP route declarations were found.

## Outbound service destinations

The fixed external destinations established by web source and migrated Rust routes are listed first. The default Explorer scanner selects Greenhouse, Lever, Ashby, and Workday (`career-ops-1.41.0/web/src/lib/explore.ts:11-12,36-44`); its optional China-employer preset selects Tencent, ByteDance/Feishu, and Meituan. Service endpoints are separate from the app's inbound routes.

| Destination | Use and condition | Source |
| --- | --- | --- |
| `GET https://api.github.com/search/issues?per_page=4&q={encoded-query}` | Optional beta issue search checks for similar public repository issues. | `career-ops-1.41.0/web/src/lib/beta/issue-search.mjs:45-52` |
| `GET https://hn.algolia.com/api/v1/search_by_date?tags=story,author_whoishiring&hitsPerPage=5` | `scan-hn.mjs` and Rust `POST /api/scan/hn` locate the newest monthly hiring thread. Rust uses public-address pinning, a 15-second timeout, a 10 MiB cap, and refuses redirects. | `career-ops-1.41.0/providers/hackernews.mjs`; `rust/src/hn_scan.rs` |
| `GET https://hn.algolia.com/api/v1/items/{threadId}` | Reads top-level comments for the selected hiring thread; Rust uses the same bounded request policy as the search. | `career-ops-1.41.0/providers/hackernews.mjs`; `rust/src/hn_scan.rs` |
| `POST https://generativelanguage.googleapis.com/v1beta/models/{model}:generateContent` | Optional Rust HN extraction when `GEMINI_API_KEY` is set; `GEMINI_MODEL` selects the model and defaults to `gemini-3.6-flash`. The key is sent in `x-goog-api-key`; the system instruction and prompt pass the configured privacy guard first. | `career-ops-1.41.0/scan-hn.mjs`; `career-ops-1.41.0/lib/llm-outbound.mjs`; `rust/src/hn_scan.rs`; `rust/src/privacy_guard.rs` |
| `GET https://boards-api.greenhouse.io/v1/boards/{board}/jobs/{jobId}?questions=true` | Fetches public Greenhouse application-question metadata when the user-supplied apply URL is recognized as a Greenhouse board URL. | `career-ops-1.41.0/web/src/lib/apply/greenhouse.ts:43-48`; `rust/src/apply_greenhouse.rs` |
| `GET https://www.google.com/s2/favicons?domain={domain}&sz=64` | `/api/logo` looks up and caches a company-domain favicon. | `career-ops-1.41.0/web/src/lib/core/logo-fetch.mjs:33-39`; caller `career-ops-1.41.0/web/src/app/api/logo/route.ts` |
| `GET https://boards-api.greenhouse.io/v1/boards/{board}/jobs?content=true` | Default Explorer ATS source and configured-feed request. Reads job listings with descriptions inline; may fetch per-job detail records and `/v1/boards/{board}/offices` for conditional enrichment. Configured scans fall back to the plain list when this body exceeds the response cap. | `career-ops-1.41.0/providers/greenhouse.mjs` (`fetch`); `rust/src/scan_feeds.rs` |
| `GET https://boards-api.greenhouse.io/v1/boards/{board}/jobs` | Greenhouse list without inline content, used for probes and as an oversized-board fallback. | `career-ops-1.41.0/providers/greenhouse.mjs` (`probe`, `fetch`) |
| `GET https://boards-api.greenhouse.io/v1/boards/{board}/jobs/{jobId}` | Greenhouse detail read after an oversized list. Rust fetches title-matched bodies when `greenhouse.fetchDetails: true` and reads detail offices first when a small title-matched set needs location enrichment; failed enrichment keeps the listing. Rust also uses this endpoint for full-JD reads and API-first liveness checks; redirects are refused and only 404/410 are definitive removal. | `career-ops-1.41.0/providers/greenhouse.mjs` (`fetchPostingDetail`); `career-ops-1.41.0/liveness-api.mjs`; `rust/src/scan_feeds.rs`; `rust/src/jd_fetch.rs`; `rust/src/liveness.rs` |
| `GET https://boards-api.greenhouse.io/v1/boards/{board}/jobs/{jobId}?content=true` | Rust full-JD read for a canonical Greenhouse posting or a Greenhouse embedded posting after its redirect names the board. | `rust/src/jd_fetch.rs` (`greenhouse_api_url`, `greenhouse_embed_redirect_api_url`) |
| `GET https://boards.greenhouse.io/embed/job_app?token={jobId}` | Rust full-JD reads use one validated redirect for a company URL carrying `gh_jid` or a standalone embed URL. The liveness API rung also uses this fixed URL for company-page IDs, then checks the per-job API only when the HTTPS redirect host belongs to greenhouse.io and its board and token match. | `career-ops-1.41.0/liveness-api.mjs`; `rust/src/liveness.rs`; `rust/src/jd_fetch.rs`; `rust/src/scan_feeds.rs` (`greenhouse_embedded_request`, `fetch_public_redirect_location`) |
| `GET https://boards-api.greenhouse.io/v1/boards/{board}/offices` | Conditional fallback for office/location enrichment when listing and detail data do not contain office records; Rust Explore and configured-feed scans use it for work-model-only locations on oversized boards. Configured scans try title-matched per-posting office reads first when the affected set fits the configured detail limit, then skip the lookup if their title filter rejects every affected posting. | `career-ops-1.41.0/providers/greenhouse.mjs` (`officesUrlFor`, `fetch`); `rust/src/explore.rs`; `rust/src/scan_feeds.rs` |
| `GET https://api.{lever-region}/v0/postings/{board}`, where `lever-region` is `lever.co` or `eu.lever.co` | Default Explorer ATS source and Rust configured-feed request. Reads the full listings response first with a 30-second timeout and the standard 10 MiB cap; valid per-entry `timeout_ms` and `max_response_mb` override those defaults. | `career-ops-1.41.0/providers/lever.mjs` (`resolveApiUrl`, `fetch`); `rust/src/scan_feeds.rs` |
| `GET https://api.{lever-region}/v0/postings/{board}/{postingId}`, where `lever-region` is `lever.co` or `eu.lever.co` | API-first liveness check for a direct Lever posting. HTTP 200 confirms active; 404/410 and other statuses stay inconclusive because the public API can omit live confidential postings. | `career-ops-1.41.0/liveness-api.mjs`; `rust/src/liveness.rs` |
| `GET https://api.{lever-region}/v0/postings/{board}?limit={N}&skip={N}`, where `lever-region` is `lever.co` or `eu.lever.co` | Lever health probes and large-board/configured-feed fallback use 100-row pages, up to 3,000 postings, 4 MiB/page and 64 MiB total by default; oversized pages shrink to 10 rows. | `career-ops-1.41.0/providers/lever.mjs` (`fetch`); `rust/src/scan_feeds.rs` |
| `GET https://api.ashbyhq.com/posting-api/job-board/{board}?includeCompensation=true` | Default Explorer ATS source and Rust configured-feed request. Reads listings with a 30-second timeout, 64-MiB cap, and Ashby two-retry policy. An oversized response falls back to the same board embed; `ashby.embed: true` reads the embed directly. | `career-ops-1.41.0/providers/ashby.mjs` (`resolveApiUrl`, `fetch`); `rust/src/scan_feeds.rs`; `rust/src/portals_verify.rs` |
| `GET https://api.ashbyhq.com/posting-api/job-board/{board}` | Rust full-JD lookup for a canonical Ashby posting; one board response is shared per scan request. The liveness API uses the same fixed endpoint with a 20-second timeout and a 4-MiB response cap to check whether the requested ID remains listed. | `career-ops-1.41.0/liveness-api.mjs`; `rust/src/jd_fetch.rs`; `rust/src/scan_feeds.rs`; `rust/src/liveness.rs` |
| `GET https://api.lever.co/v0/postings/{board}/{postingId}` | Rust full-JD read for canonical US Lever posting URLs. | `rust/src/jd_fetch.rs` (`resolve_jd_request`) |
| `GET https://api.eu.lever.co/v0/postings/{board}/{postingId}` | Rust full-JD read for canonical EU Lever posting URLs. | `rust/src/jd_fetch.rs` (`resolve_jd_request`) |
| `GET https://jobs.ashbyhq.com/{board}?embed=js` | Ashby embed source for opted-in boards and oversized API responses in Rust Explore and configured-feed scans. Embed rows have no descriptions, dates, salary, or posting identity. | `career-ops-1.41.0/providers/ashby.mjs` (`buildEmbedUrl`, `fetchFromEmbed`); `rust/src/explore.rs`; `rust/src/scan_feeds.rs` |
| `GET https://www.arbeitnow.com/api/job-board-api?page={page}` | Configured portal feed and Rust verifier probe; pages are constructed directly and the health probe stops at four requests. | `career-ops-1.41.0/providers/arbeitnow.mjs`; `rust/src/portals_verify.rs` |
| `GET https://4dayweek.io/api/v2/jobs?page={page}` | Configured portal feed and Rust verifier probe; page size and `has_more` bound the health check. | `career-ops-1.41.0/providers/4dayweek.mjs`; `rust/src/portals_verify.rs` |
| `GET https://himalayas.app/jobs/api?limit=20[&cursor={cursor}]` | Configured cursor-paginated feed; the Rust verifier reads one health-check page. | `career-ops-1.41.0/providers/himalayas.mjs`; `rust/src/portals_verify.rs` |
| `GET https://{configured-board-host}/?feed=job_feed&posts_per_page=100[&paged={N}]` | Configured WP Job Manager RSS feed. Rust derives only the HTTPS host from `careers_url` or `api`; the scanner refuses redirects and uses public-address pinning, while portal health follows up to five checked redirects and probes at most four pages. Both use shared WordPress row normalization; health applies the configured timeout and response-size limits. | `career-ops-1.41.0/providers/wp-job-manager.mjs`; `career-ops-1.41.0/verify-portals.mjs`; `rust/src/scan_feeds.rs`; `rust/src/portals_verify.rs` |
| `GET https://jobspresso.co/feed/job_feed/?posts_per_page={count}` | Configured WordPress RSS feed; `count` defaults to 100 and is capped at 100. Scanner requests refuse redirects; the health probe manually checks up to five redirects against public-address rules. Both paths count scanner-normalized postings. | `career-ops-1.41.0/providers/jobspresso.mjs`; `career-ops-1.41.0/verify-portals.mjs`; `rust/src/scan_feeds.rs`; `rust/src/portals_verify.rs` |
| `GET https://jobicy.com/api/v2/remote-jobs?count=100[&geo={geo}&industry={industry}&tag={tag}&cursor={cursor}]` | Configured cursor-paginated JSON feed. Rust scanning preserves filters across pages, refuses redirects, retries transient errors, deduplicates URLs, and caps pages; portal health reads one normalized page and follows up to five checked public-address redirects. | `career-ops-1.41.0/providers/jobicy.mjs`; `career-ops-1.41.0/verify-portals.mjs`; `rust/src/scan_feeds.rs`; `rust/src/portals_verify.rs` |
| `GET https://apply.remote.com/api/public/jobs` | Fixed public Remote company feed. Rust scanner and portal verifier make one bounded JSON request, refuse redirects, and use the same normalized postings; exact HTTPS `apply.remote.com` board URLs are detected. | `career-ops-1.41.0/providers/remote-com.mjs`; `career-ops-1.41.0/verify-portals.mjs`; `rust/src/scan_feeds.rs`; `rust/src/portals_verify.rs` |
| `GET https://cryptocurrencyjobs.co/index.xml` | Configured CryptocurrencyJobs RSS feed for the Rust scanner and portal verifier. The verifier counts scanner-normalized postings and uses entry timeout/size limits, public-address pinning, and up to five checked redirects without retries. The teaser stays out of `description`; its location clause supplies `location` and `eligibilityText`. | `career-ops-1.41.0/providers/cryptocurrencyjobs.mjs`; `rust/src/cryptocurrencyjobs.rs`; `rust/src/scan_feeds.rs`; `rust/src/portals_verify.rs` |
| `GET https://larajobs.com/feed` | Explicitly selected LaraJobs RSS feed for configured scans, scheduled portal runs, and portal health. Rust uses bounded requests, refuses redirects, and counts the same normalized postings in scanning and health checks. | `career-ops-1.41.0/providers/larajobs.mjs`; `rust/src/larajobs.rs`; `rust/src/scan_feeds.rs`; `rust/src/portals_verify.rs` |
| `GET https://nodesk.co/remote-jobs/index.xml` | Explicitly selected NoDesk RSS feed for configured scans, scheduled portal runs, and portal health. Rust uses bounded requests, refuses redirects, and counts the same normalized postings in scanning and health checks. | `career-ops-1.41.0/providers/nodesk.mjs`; `rust/src/nodesk.rs`; `rust/src/scan_feeds.rs`; `rust/src/portals_verify.rs` |
| `GET https://himalayas.app/jobs/api/companies/{companySlug}/jobs/{jobSlug}` | Rust full-JD read for canonical Himalayas postings. The response is limited to 1 MiB and accepted only when publisher age, open status, and posting identity checks pass. | `career-ops-1.41.0/himalayas-posting.mjs`, `career-ops-1.41.0/browser-extract.mjs`, `rust/src/jd_fetch.rs`, `rust/src/scan_feeds.rs` |
| `GET https://{tenant}.careers.hibob.com/api/job-ad/{uuid}/application-form` | Rust full-JD read for a canonical HiBob posting. The tenant header is required; the read is capped at 10 MiB, times out after 10 seconds, and refuses redirects. | `career-ops-1.41.0/liveness-api.mjs`, `career-ops-1.41.0/browser-extract.mjs`, `rust/src/jd_fetch.rs`, `rust/src/scan_feeds.rs`, `rust/src/portals_verify.rs` |
| `GET https://{tenant}.hirehive.com/api/{v1-or-v2}/jobs/{id}` | Rust full-JD read for HireHive slug and numeric posting routes. The response must identify the requested posting; requests accept JSON, are capped at 10 MiB, and refuse redirects without retries. | `career-ops-1.41.0/liveness-api.mjs`, `career-ops-1.41.0/browser-extract.mjs`, `rust/src/jd_fetch.rs`, `rust/src/scan_feeds.rs`, `rust/src/portals_verify.rs` |
| `GET https://recruiting[N].ultipro.{com,ca}/{tenant}/JobBoard/{boardId}/OpportunityDetail?opportunityId={uuid}` | Rust full-JD read from the UltiPro posting’s own detail page. It validates the embedded record identity; requests accept HTML, are capped at 10 MiB, use a 10-second timeout, and refuse redirects without retries. | `career-ops-1.41.0/liveness-api.mjs`, `career-ops-1.41.0/browser-extract.mjs`, `career-ops-1.41.0/providers/ultipro.mjs`, `rust/src/jd_fetch.rs`, `rust/src/scan_feeds.rs`, `rust/src/portals_verify.rs` |
| `GET https://{tenant}.zohorecruit.{com,ca,eu,in,com.au,jp,sa,com.cn}/jobs/Careers` | Rust configured feed list page. Optional `zohoRecruit.fetchDetails` reads the first 1–100 posting URLs sequentially with 250 ms pacing, bounded public-address-checked text requests, refused redirects, and transient retries. | `career-ops-1.41.0/providers/zoho-recruit.mjs`, `rust/src/zoho_recruit.rs`, `rust/src/scan_feeds.rs`, `rust/src/portals_verify.rs` |
| `GET https://{tenant}.zohorecruit.{com,ca,eu,in,com.au,jp,sa,com.cn}/jobs/{portal}/{postingId}` | Rust full-JD read and optional scanner detail enrichment from the Zoho Recruit posting page. Both parse embedded JSON without executing page scripts and check posting identity; full-JD reads cap HTML at 10 MiB, use a 10-second timeout, and refuse redirects without retries. Scanner detail reads use the configured shared feed timeout, the same 10 MiB cap, refused redirects, public-address checks, and up to two transient retries. | `career-ops-1.41.0/providers/zoho-recruit.mjs`, `career-ops-1.41.0/browser-extract.mjs`, `rust/src/jd_fetch.rs`, `rust/src/zoho_recruit.rs`, `rust/src/scan_feeds.rs` |
| `GET https://remotive.com/api/remote-jobs` | Configured portal feed and Rust verifier probe. | `career-ops-1.41.0/providers/remotive.mjs`; `rust/src/portals_verify.rs` |
| `GET https://remoteok.com/api` | Configured portal feed and Rust verifier probe. | `career-ops-1.41.0/providers/remoteok.mjs`; `rust/src/portals_verify.rs` |
| `GET https://www.workingnomads.com/api/exposed_jobs/` | Configured board feed for the Rust scanner and portal verifier. Scanner requests refuse redirects; the health probe manually checks up to five redirects against public-address rules. Both paths count normalized postings. | `career-ops-1.41.0/providers/workingnomads.mjs`; `career-ops-1.41.0/verify-portals.mjs`; `rust/src/scan_feeds.rs`; `rust/src/portals_verify.rs` |
| `GET https://weworkremotely.com/remote-jobs.rss` | Configured RSS feed for the Rust scanner and portal verifier. Scanner requests refuse redirects; the health probe manually checks up to five redirects against public-address rules. Both paths count scanner-normalized postings. | `career-ops-1.41.0/providers/weworkremotely.mjs`; `career-ops-1.41.0/verify-portals.mjs`; `rust/src/scan_feeds.rs`; `rust/src/portals_verify.rs` |
| `POST https://{host}.{wd-instance}.myworkdayjobs.com/wday/cxs/{tenant}/{site}/jobs` | Default Explorer ATS source for Workday boards on `myworkdayjobs.com`; paging and facets are in the JSON body. Rust Explore matches the provider retry ladder, Retry-After caps, tenant budget, breaker, and concurrency limits. | `career-ops-1.41.0/providers/workday.mjs` (`resolveEndpoint`, `fetch`); `rust/src/explore.rs`; `rust/src/portals_verify.rs` |
| `POST https://{instance}.myworkdaysite.com/wday/cxs/{tenant}/{site}/jobs` | Default Explorer ATS source for Workday's `myworkdaysite.com` tenant form; paging and facets are in the JSON body. Rust keeps retry budgets separate by CXS path tenant while serializing requests by host. | `career-ops-1.41.0/providers/workday.mjs` (`resolveEndpoint`, `fetch`); `rust/src/explore.rs` |
| `GET https://{host}.{wd-instance}.myworkdayjobs.com/{site}` | Conditional Workday dead-board verification after particular CXS errors. | `career-ops-1.41.0/providers/workday.mjs` (`confirmDeadViaCareersPage`) |
| `GET https://{instance}.myworkdaysite.com/recruiting/{tenant}/{site}` | Conditional Workday dead-board verification for `myworkdaysite.com` after particular CXS errors. | `career-ops-1.41.0/providers/workday.mjs` (`confirmDeadViaCareersPage`) |
| `GET https://{host}.{wd-instance}.myworkdayjobs.com/wday/cxs/{tenant}/{site}/job/{location}/{title-slug}_{requisition}` | Conditional Workday detail lookup for unresolved multi-location postings. The job path is appended once; its source `externalPath` already begins with `/job/`. | `career-ops-1.41.0/providers/workday.mjs` (`workdayDetailUrlFromJobUrl`, `enrichLocation`) |
| `GET https://{tenant}.{wd-instance}.myworkdayjobs.com/wday/cxs/{tenant}/{site}/job/{job-path}` | Rust full-JD read for canonical Workday posting URLs; locale prefixes are removed and the API host/path are derived from validated tenant, shard, site, and job path. | `rust/src/jd_fetch.rs` (`workday_api_url`) |
| `GET https://{wd-instance}.myworkdaysite.com/wday/cxs/{tenant}/{site}/job/{job-path}` | Rust full-JD read for the `myworkdaysite.com` posting form, including its `/recruiting/{tenant}/{site}/job/...` path. | `rust/src/jd_fetch.rs` (`workday_api_url`) |
| `GET https://api.smartrecruiters.com/v1/companies/{company}/postings?limit=100&offset={offset}&status=PUBLIC` | Configured SmartRecruiters scanner page and portal-health probe. Rust scanning reads 100 postings per page, paces requests, allows three transient retries, and caps the walk at 50 pages by default or 300 when configured. It stops on a short raw page and marks a page-cap partial only when `totalFound` is unknown or exceeds the cap. Portal health reads offset 0 only and counts rows through the scanner normalizer. | `career-ops-1.41.0/providers/smartrecruiters.mjs` (`buildPostingsUrl`, `fetch`); `rust/src/scan_feeds.rs`; `rust/src/portals_verify.rs` |
| `GET https://api.smartrecruiters.com/v1/companies/{company}/postings/{postingId}` | Optional configured-feed detail enrichment and Rust full-JD reads for canonical SmartRecruiters posting URLs. Feed details are opt-in, limited to 25 by default and at most 100, run five at a time, and fail open to list rows. | `career-ops-1.41.0/providers/smartrecruiters.mjs` (`buildPostingDetailUrl`, `fetch`); `rust/src/scan_feeds.rs`; `rust/src/jd_fetch.rs` (`smartrecruiters_api_url`) |
| `GET https://apply.workable.com/api/v2/accounts/{account}/jobs/{shortcode}` | Rust full-JD read and liveness check for canonical Workable routes and validated same-posting redirects from `/j/{shortcode}` share links. The liveness body is capped at 4 MiB and recognizes only `state: published` as active. | `career-ops-1.41.0/liveness-api.mjs`; `rust/src/jd_fetch.rs`; `rust/src/scan_feeds.rs` (`workable_request`, `workable_redirect_api_url`); `rust/src/liveness.rs` |
| `GET https://apply.workable.com/j/{shortcode}` | Rust full-JD and liveness readers use one redirect response for a Workable share link without automatically following it; only a validated same-host, same-shortcode target proceeds to the API row above. | `career-ops-1.41.0/liveness-api.mjs`; `rust/src/jd_fetch.rs`; `rust/src/scan_feeds.rs` (`workable_short_request`, `fetch_public_redirect_location`); `rust/src/liveness.rs` |
| `GET https://{tenant}.bamboohr.com/careers/{jobId}/detail` | Rust full-JD read for a canonical BambooHR posting. The tenant and numeric job path are validated, redirects are refused, response size is capped at 1 MiB, and the body must identify the same open posting. | `rust/src/jd_fetch.rs` (`bamboohr_request`, `bamboohr_description`, `provider_response_limit`) |
| `GET https://{tenant}.bamboohr.com/careers/list` | Configured BambooHR board scans and `GET /api/portals/verify` health probes. Rust pins a public tenant address, caps the response, refuses automatic redirects, normalizes usable rows, and classifies legacy marketing-site versus account redirects. | `career-ops-1.41.0/providers/bamboohr.mjs`; `rust/src/scan_feeds.rs`; `rust/src/portals_verify.rs` |
| `GET https://{tenant}.bamboohr.com/jobs/embed2.php?version=1.0.0&format=json` | After a non-marketing `/careers/list` redirect, configured scans and health probes read the public embed feed with redirects refused; only an empty `{success:true,departments:[]}` confirms a live empty board. | `career-ops-1.41.0/providers/bamboohr.mjs` (`isLiveWithNoOpenings`); `rust/src/scan_feeds.rs`; `rust/src/portals_verify.rs` |
| `GET https://careers.tencent.com/tencentcareer/api/post/Query?{paging-and-filter-query}` | Optional fixed China-employer Explore preset; also available to configured portal scans using the Tencent provider and the bounded Tencent health probe in `GET /api/portals/verify`. | `career-ops-1.41.0/web/src/lib/employer-preset.mjs:9-13`; `career-ops-1.41.0/providers/tencent.mjs` (`API_PATH`, `buildUrl`, `fetch`); `career-ops-1.41.0/verify-portals.mjs` (`probeProvider`) |
| `POST https://jobs.bytedance.com/api/v1/search/job/posts` | Optional China-employer Explore preset uses ByteDance. | `career-ops-1.41.0/web/src/lib/employer-preset.mjs:14-18`; `career-ops-1.41.0/providers/feishu-jobs.mjs` (`resolveFeishuOrigin`, `fetch`) |
| `POST https://{tenant}.jobs.feishu.cn/api/v1/search/job/posts` | Configured portal scans can use a supported shared Feishu tenant. | `career-ops-1.41.0/providers/feishu-jobs.mjs` (`resolveFeishuOrigin`, `fetch`) |
| `POST https://zhaopin.meituan.com/api/official/job/getJobList` | Optional fixed China-employer Explore preset; also available to configured portal scans using the Meituan provider. | `career-ops-1.41.0/web/src/lib/employer-preset.mjs:19-22`; `career-ops-1.41.0/providers/meituan.mjs` (`API`, `fetch`) |


### Scanner route notes

The legacy `POST /api/explore` and `GET /api/portals/verify` execute scanner code from the resolved Career Ops code root. The legacy Explorer selects its four default ATS providers or the optional three-employer preset; configured hosts and slugs come from portal settings. Rust `POST /api/explore` scans the four default directories and a fixed Tencent, ByteDance, and Meituan preset. It supports Ashby oversized-response embed fallback, bounded Workday offset-clamp recovery, and Greenhouse office enrichment for work-model locations. Rust `GET /api/portals/verify` probes direct Greenhouse, Ashby, and Lever boards and supported configured feed shapes. The route and verifier source files are `career-ops-1.41.0/web/src/app/api/explore/route.ts`, `career-ops-1.41.0/web/src/app/api/portals/verify/route.ts`, `career-ops-1.41.0/web/src/lib/core/scan.ts`, and `career-ops-1.41.0/web/src/lib/core/employer-source.mjs`.

Rust `POST /api/scan/feeds` fetches and normalizes twenty-one configured providers: Arbeitnow, 4dayweek, Greenhouse, Lever, Ashby, Himalayas, Jobspresso, Remotive, RemoteOK, CryptocurrencyJobs, Zoho Recruit, We Work Remotely, Working Nomads, WP Job Manager, Jobicy, Remote.com, Tencent, SmartRecruiters, BambooHR, LaraJobs, and NoDesk. Both RSS providers are explicit-provider-only and read fixed feeds. Requests use public-address pinning and refuse redirects. Tencent results can report `queryScope` and partial-fetch metadata. Greenhouse reads descriptions inline, falls back to plain listings when a response is oversized, and supports opt-in detail reads plus work-model office enrichment.

Rust `POST /api/scan/run` forwards the same provider-selection request to the configured-feed scanner, then persists accepted postings through the shared pipeline and scan-history writer. It preserves available compensation, trust, experience, JD fingerprint, listing identity, requisition, language, and employment-type metadata. Partial provider results persist successful boards and retain HTTP 207 with `partial: true`; all-provider failures write no postings but still record a completed run counter, while invalid configuration and malformed scanner output write no postings or run row. Repeated runs report only newly added pipeline rows. Re-apply cooldown decisions write one `cooldown:<company>:<until>` scan-history row per URL/status, with the original posting metadata; those rows never enter the pipeline. Title, location, posting-age, and confident full-JD experience rejections write one observational row per URL/status using `skipped_title`, `skipped_location`, `skipped_age`, and `skipped_experience`; listing-only experience evidence cannot reject a posting. These rows never enter the pipeline or pin a posting. The response includes `cooldownRecorded`/`cooldownRows` and `rejectedRecorded`/`rejectedRows`. Persistence errors report possible partial effects and retain the pipeline row count. Each valid sweep appends the legacy 21-column `data/scan-runs.tsv` row. Passing `{"dryRun":true}` returns the scanner results and status without writing pipeline, scan-history, or scan-run data; a non-boolean `dryRun` returns 400. `/api/scan/feeds` remains a read-only preview.

Rust `POST /api/scan/hn` locates and parses the latest Hacker News "Who is hiring?" thread, applies `hn_hiring.keywords`, global title negatives, blacklist, location, and normalized seen filters, then persists accepted postings to pipeline and scan history with the comment's own date. Optional Gemini extraction runs only for unseen keyword matches and is guarded by `config/privacy.yml`; privacy blocks leave the posting eligible for a later scan. The response is a JSON summary with fetched, added, skip, and AI-failure counts. `/api/scan/hn` is a new REST contract for the legacy terminal-only `scan-hn.mjs` workflow.

Feed scans apply title and declared-field gates, tier, location, age, salary, workplace, employment, staffing-agency, content, country-eligibility, visa, profile cooldown, and experience filters. Trust scores are attached before declared-field filtering. Content rules can rescue a title miss only when the description passes and no title negative vetoes it. Re-apply windows run after visa filtering. Responses include filter counts, missing-field diagnostics, agency notes, and `trustSummary` when configured. After the field filters, read-only scan-history, pipeline, tracker, and blacklist snapshots drive URL, ATS, company-role, language, and blacklist suppression before request-local URL deduplication, cooldown, and experience enrichment. Configured Greenhouse, Lever, Ashby, SmartRecruiters, and BambooHR feeds validate strong listing identities and persist derived `listing_key` values; `/api/explore` still has no listing-identity field. History writes remain incomplete and broader scanner/run parity is still open.

An optional `crossListings` array reports accepted feed offers whose descriptions score at least 0.92 by the legacy 64-bit SimHash against a scan-history fingerprint dated within the inclusive 90-day window, where the companies after normalization and the URLs differ. Each entry contains `offer` (`url`, `company`, `title`), `row` (`url`, `dateStr`, `company`, `title`), and `score`, sorted best-first. The array is omitted when there are no matches; matches are advisory and never suppress a job. History stores the 16-hex fingerprint and does not store the JD description.

When `experience_filter` is active, surviving canonical Greenhouse, Lever, Ashby, Workday, SmartRecruiters, Workable, BambooHR, UltiPro, and Zoho Recruit postings can receive bounded full-JD reads before listing fallback; failed or unsupported reads retain uncertain listing evidence and do not drop a posting. Remaining provider dispatch/configuration, additional cross-run deduplication, broader scan-history status writes, and scan-run side effects remain unported. Other profile-derived provider configuration is unported, and unsupported providers fail closed. Sources also include `career-ops-1.41.0/providers/` and `rust/src/scan_feeds.rs`.

Additional outbound destinations are configuration- or input-dependent and cannot be reduced to a fixed host/path list from this checkout:

- Evaluation prefetch and apply flows can visit a posting or application URL supplied at runtime. Evaluation invokes the core `read-known-jd` / `fetch-jd` helpers; the apply browser can also load redirects, subresources, and permitted WebSocket resources. The URL safety guard restricts protocols and private destinations, but the exact public hosts and paths are user-input-dependent. Source: `career-ops-1.41.0/web/src/app/api/run/route.ts`, `career-ops-1.41.0/web/src/lib/jd-prefetch.mjs`, `career-ops-1.41.0/web/src/app/api/apply/session/route.ts`, `career-ops-1.41.0/web/src/lib/apply/url-guard.mjs`.
- The Rust `POST /api/status` route can launch a browser for the posting URL stored in the selected tracker row when its status changes to Interview. The URL and the browser's page requests are data-dependent; the current Rust archive restricts the browser to the posting host and resolved public addresses. Source: `rust/src/jd_archive.rs`.
- `POST /capture` in the optional capture receiver starts a local AI CLI only when the request sets `evaluate: true` and evaluation is enabled. Its remote destinations are inside the configured CLI. `push: true` delegates to the capture helper's configured git remote and does not have a fixed HTTP URL in this server. Source: `career-ops-1.41.0/capture-server.mjs`, `career-ops-1.41.0/capture-jd.mjs`.
- Assistant and worker routes spawn the selected local AI CLI. Any remote model/API destination is inside that CLI's own configuration and is not formed by this web app. Source: `career-ops-1.41.0/web/src/app/api/assistant/route.ts`, `career-ops-1.41.0/web/src/app/api/run/route.ts`, `career-ops-1.41.0/web/src/lib/clis.ts`.

Ordinary external links in the UI and provider-produced job/application URLs are not listed as fixed service endpoints: they are navigation/data values unless a reachable operation actually requests them.

## Completeness ledger

| Check | Result |
| --- | --- |
| Network listeners and launch conditions | Legacy Next.js listener, optional capture receiver, and Rust migration listener identified; web and Rust default to loopback port 3000, while the capture receiver defaults to 127.0.0.1:7788. PDF helper uses private IPC. |
| Mounted route sources | All 69 `src/app/api/**/route.ts` modules examined (69 paths, 89 explicit pairs); Rust has 79 paths and 103 explicit pairs; capture receiver has 2 concrete paths plus path-wide OPTIONS. The helper `templates/manage.ts` is imported, not mounted. |
| Pages | 19 page routes identified. |
| Code routes reconciled with specs, tests, and docs | No OpenAPI/Swagger spec or exhaustive route manifest found. Client `/api` call sites were cross-checked against the route tree; no unmatched app route path found. Existing tests are partial behavioral checks, not a route census; capability checks are recorded in the migration ledger. |
| Protocol, webhook, and optional ingress | Optional capture receiver is a separate HTTP listener. No app-owned WebSocket upgrade, webhook, metrics listener, or Go dashboard HTTP listener found. Next dev HMR WebSocket is framework-managed; exact internal path is runtime-owned. PDF IPC excluded. |
| Outbound destinations | Fifty-eight fixed URL templates are listed above across the web app, migrated Rust routes, and default Explorer providers, plus runtime-configured provider, AI CLI, and user-supplied browser destinations. |
| Unresolved scope | Rust replaces only a subset of the legacy route set. The optional capture receiver has a separate Rust binary. Exact runtime ATS endpoints depend on portal config/provider code root; CLI egress depends on CLI configuration; browser targets and subresources depend on user URLs; Next dev HMR path is not pinned. |

**Status: partial.** The App Router census is complete for the checked-out web source, and the Rust router and optional capture receiver registrations were independently checked. The overall inventory remains partial because runtime configuration and user input determine additional outbound destinations, and the development HMR path belongs to the installed Next.js runtime rather than app source. Explicit inbound counts are 69 legacy web paths/89 method/path pairs, 79 Rust paths/103 method/path pairs, and 2 concrete capture paths plus the path-wide OPTIONS handler. Rust also serves 42 GET-derived HEAD routes. Framework-generated Next methods are separate: 69 generated `OPTIONS` handlers and 37 generated `HEAD` handlers. Page routes, static assets, generated framework routes, and outbound URL templates are not included in the explicit application route-pair counts.
