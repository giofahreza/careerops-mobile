# Career Ops Mobile

A Kotlin Multiplatform app for Android and iOS. It opens the existing responsive Career Ops web app in a platform WebView, so the server continues to own the pipeline, reports, CVs, follow-ups, settings, and all writes.

## Connection requirement

The Career Ops API does not authenticate mobile devices. Before connecting a phone, make the server reachable only through a private VPN or an authenticated gateway that restricts every request. HTTPS encrypts traffic but does not provide API authorization. See [the mobile connection guide](docs/mobile-connection.md).

The app requires an HTTPS origin and a per-connection confirmation. That confirmation is a reminder, not a security control. The app does not remember the server address between launches. Disconnecting destroys the WebView session and clears its cookies and web storage.

## Project layout

- `shared/src/commonMain` — connection screen, address validation, app state, and shared Compose UI.
- `shared/src/androidMain` — Android WebView, same-origin navigation, file selection and downloads, browser cleanup.
- `shared/src/iosMain` — ephemeral WKWebView and its navigation policy.
- `androidApp` — Android application entry point.
- `iosApp` — Xcode host application for the shared Compose UI.

## Build

Use JDK 17, Android SDK 36, and the Gradle wrapper for Android. If your default Java is a newer version, point `JAVA_HOME` at JDK 17 when running the wrapper:

```sh
JAVA_HOME=/path/to/jdk-17 ./gradlew :androidApp:assembleDebug
```

Open `iosApp/iosApp.xcodeproj` on macOS to build or run the iOS app. The iOS target needs Xcode and an Apple signing setup for device installation.

The app does not contain a separate API client or local copy of Career Ops records. All workflow behavior comes from the connected web app.
