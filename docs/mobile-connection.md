# Mobile connection setup

The mobile app is a WebView client for the existing Career Ops web server. That server reads and writes local career data and can start local workers, but it does not authenticate clients. Treat any reachable API as privileged access to the Career Ops workspace.

## Protect the server first

1. Keep the service behind a private VPN or an authenticated gateway that protects every request, including `/api/*`, PDFs, and streamed responses. A login page protecting only `/` is not sufficient.
2. Do not expose the service directly to the public internet. The server binds to loopback by default; widening the bind and host allowlists is not authentication. Follow the web server's own exposure guidance and bind only to a private interface reachable through the access boundary.
3. Use a DNS name with a certificate trusted by the phone. The mobile app requires HTTPS and does not bypass certificate errors.
4. Ensure the private network or gateway denies access from devices and networks that should not use the workspace.

The confirmation in the app cannot verify any of these conditions. It only reminds the user of the server's trust boundary.

## Connect

1. Join the private VPN or other protected network on the phone.
2. Enter the Career Ops server's HTTPS origin, for example `https://careerops.private.example`. Enter only the origin: no path, query, credentials, or fragment.
3. Confirm that the server is restricted to you or trusted members of the private network, then connect.
4. Disconnect when finished. The server address is held in memory only.

The app opens only same-origin HTTPS pages inside its WebView. External HTTPS links open in the system browser; non-HTTPS navigation is blocked. Use network-level VPN access for the workspace. Interactive login redirects to another host are not handled inside the app.

## Data handling

- The web server remains the source of truth; the mobile app does not create an offline database or write Career Ops files directly.
- Android clears WebView cookies and web storage before the connection screen appears and again when the WebView closes. Its WebView cache is disabled and cleared on close.
- iOS uses a nonpersistent WKWebView data store.
- Android file uploads use the system document picker. Same-origin attachments use Android's download service, and PDF links open in the system browser for PDF viewing. iOS file selection and inline PDF viewing use WebKit's native behavior.
- No JavaScript bridge is exposed to web content. External HTTPS pages are opened outside the app.

Application preparation continues to use the existing server workflow. The app does not add an automatic application submission path.
