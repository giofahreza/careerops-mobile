# Mobile implementation

## Delivered approach

This workspace now contains a Kotlin Multiplatform app for Android and iOS. It reuses the existing mobile-responsive Career Ops web app inside the native platform WebViews. The server remains the owner of all Career Ops data and business rules; this app adds a connection screen and a platform shell rather than duplicating each web page and endpoint contract in Kotlin.

This choice exposes all workflows already present in the web app, while preserving its forms, streamed operations, report rendering, and manual application-review boundary. The original endpoint inventory remains partial overall, and not every API endpoint is itself a user-facing workflow.

## Pre-coding inspection summary

- **Modules and targets:** The workspace had no Gradle project or Kotlin code. A `shared` KMP module now contains common Compose screens and platform browser adapters; `androidApp` hosts Android; `iosApp` hosts the iOS framework. Targets are Android, iOS device, iOS Simulator ARM64, and iOS Simulator x64.
- **State-holder pattern:** No app convention existed. The shell uses small immutable values and Compose-owned state because it owns no asynchronous domain workflow. Platform WebViews report `Loading`, `Ready`, and `Failed`; retry and disconnect are explicit user actions.
- **Repository/data-source conventions:** There was no mobile repository layer. The mobile app makes no direct API calls. The embedded web app continues to call its own server routes.
- **Domain layer:** None added. A separate mobile domain layer would only forward browser actions.
- **Error model:** No mobile error convention existed. Browser navigation failures map to a generic, privacy-safe unavailable screen with retry; raw server error details are not shown.
- **UI and tests:** Compose Multiplatform Material 3 is used for shared connection and shell UI. No tests were added in this implementation.

## Data ownership

| Data | Source of truth and owner | Mobile behavior |
| --- | --- | --- |
| Pipeline, reports, statuses, CVs, applications, follow-ups, settings | Career Ops server and canonical user files | Displayed and changed by the existing web app in the WebView. The mobile app does not cache or write these records itself. |
| Server address | User input for the current app session | Validated as an HTTPS origin and held in memory only. It is not restored after app restart. |
| Web session cookies and browser storage | Platform WebView | Android clears cookies and web storage at startup and when the view is released. iOS uses a nonpersistent WKWebView data store. |
| Downloaded files | Android DownloadManager or iOS WebKit behavior | Android saves same-origin downloads under app-specific Downloads storage. No mobile document database is created. |

The Career Ops server has no device-authentication endpoint. An HTTPS origin alone does not grant safe remote access. The mobile connection guide requires the server to sit behind a private VPN or an authenticated gateway that protects every request. The in-app confirmation is only a reminder and does not provide authorization.

## State pipeline

The app has two top-level states: disconnected (show the connection form) and connected (show the workspace shell). The confirmation is associated with the validated server origin; changing the origin clears the confirmation.

| Event/state | Behavior |
| --- | --- |
| App launch | Begin disconnected. Android clears leftover WebView cookies and storage before showing the app. |
| Invalid address | Keep Connect disabled and show an inline validation message. Only an HTTPS origin without path, query, credentials, or fragment is accepted. |
| Connect | Require the origin-specific access confirmation, then load the web app root. |
| Loading | Show a progress indicator and wait for the top-level page. |
| Success | Show the responsive web app; same-origin HTTPS navigation stays inside the WebView. |
| Failure | Show a generic unavailable message. Retry reloads the current origin; raw server details stay hidden. |
| External navigation | Open external HTTPS links in the system browser. Block non-HTTPS navigation. |
| Disconnect | Destroy the WebView and clear cookies/storage; return to the connection form. |

The web server remains the only writer. Status changes continue through `/api/status`, and applications remain manually reviewed and submitted through the existing web workflow.

## KMP layer plan

- **Shared/commonMain:** Compose connection and workspace screens, color theme, HTTPS origin validation, state, resources, and the expected browser API.
- **Android/androidMain:** WebView with same-origin navigation, Android back handling, document picker, same-origin downloads, and session cleanup.
- **iOS/iosMain:** WKWebView with an ephemeral data store, same-origin navigation policy, native external links, and the shared Compose controller.
- **Host apps:** `androidApp` contains the Android activity and manifest; `iosApp` contains a SwiftUI/Xcode host.
- **API/data:** No client DTOs, repository, database, or API transport were added. Existing server routes and browser call sites remain authoritative.
- **Domain:** Not used because the mobile app does not implement business rules or duplicate workflow state.

## Workflow coverage

The app starts at the existing web dashboard. All destinations available in the connected web app remain reachable through its own mobile navigation and configuration:

| Workflow | Existing web destination / behavior |
| --- | --- |
| Daily overview | Home dashboard |
| Role discovery | `/explore`, including current search, evaluate, and save flows |
| Pipeline and reports | `/pipeline` and `/pipeline/{id}` |
| CV and generated documents | `/cv`, CV Studio, `/documents`, and existing PDF routes |
| Application preparation | Existing application review and prefill flow; the server's manual submission boundary remains in force |
| Follow-ups | `/followups` and its configured cadence/override flows |
| Secondary destinations | Analytics, portals, scheduled scans, preparation, output, and settings where enabled by the web app |

The native shell does not create one Kotlin screen per API endpoint. Stream parsing, route contracts, and server-side file access stay in the existing web application. Android file inputs use the system picker, attachments use Android's download service, and PDF links open in the system browser.

## Implementation steps

| Step | Result |
| --- | --- |
| Secure access boundary | Client-side guardrails and setup instructions are implemented. The server itself still has no mobile authentication; a private VPN or authenticated network gateway is a deployment prerequisite. |
| KMP foundation | Shared Compose module, Android app, iOS framework target, and Xcode host are present. |
| Contract and transport | Reused the existing browser API calls; no parallel Kotlin API contract was created. |
| Pipeline, Explore, report, CV, follow-up, and secondary workflows | Available through the corresponding existing responsive web pages inside the WebView. |
| Application preparation | Reuses existing server browser automation and manual final submission behavior. |

## Risks and limitations

- The mobile app does not authenticate with the Career Ops server. A public or otherwise untrusted server address must not be used, even if it has HTTPS.
- The connection confirmation cannot inspect or enforce VPN/gateway policy.
- The server normally binds to loopback; phone access requires a deliberate private-network deployment. Host/origin allowlists are not authentication.
- Authentication that depends on an interactive redirect to a different host is not supported in the embedded session. Use network-level VPN access for the app connection.
- External HTTPS links open outside the app. Browser state is not shared with the external browser.
- iOS build and device signing require macOS and Xcode. This environment has Android tooling but no `xcodebuild`.
- The apply workflow remains the server-side Playwright flow. No mobile action submits an application automatically.

## Verification

No app tests or platform builds were run for this implementation. The Gradle wrapper task was used only to generate wrapper files. The environment has an Android SDK and connected Android emulators; iOS build verification is unavailable without Xcode. Build commands and platform requirements are documented in the project README.

## Assumptions

- Android and iOS are the intended app targets because the workspace is described as mobile and the feature-implementation workflow is KMP-focused.
- Reusing the existing responsive web client is the scope that preserves all current workflows without creating a second API implementation or duplicating server business logic.
- The operator will configure the Career Ops service behind a private VPN or request-protecting gateway before connecting a phone.
