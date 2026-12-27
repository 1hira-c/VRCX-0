# 0.1.4

- Update upstream VRCX-0 base to v2.38.0 (including v2.37.0).
- Support Annual Recap ("Year in review") on Web from SQLite history without accessing host screenshots or desktop-only audio protocols.
- Expose Web-safe v2.37/v2.38 data and API commands (avatar summary resolution, seen player search, group join request count, cached user summaries, and recap notice state).

# 0.1.3

- Update upstream VRCX-0 base to v2.36.0 (including v2.35.0), expose Web-safe world rating, instance creation options, and recent friend visit count commands, and drop renamed telemetry batch calls locally on Web.
- Align Web automatic sign-in, startup delay/cancellation, concurrent tab deduplication, and background auth failure recovery with desktop behavior.
- Identify the Web host as an unofficial fork (`VRCX-0-Web`) and send the fork contact URL comment only to VRChat hosts.
- Point the HAOS add-on metadata at the `web-haos` default branch and add `libdbus-1` to the container image for v2.36.0 builds.

# 0.1.2

- Let the Web server own automatic sign-in; browser sign-in waits for startup to finish.
- Resume services from database-runtime readiness, including recovery outside the HTTP retry route.
- Support “Start with new database”: archive the old database, restart the server runtime, and reconnect the browser.
- Wait for active migrations and disconnected requests before stopping services.
- Release upgrade waiters after a panic in unwind builds and allow another recovery attempt.

# 0.1.1

- Resume background services and automatic sign-in after a successful database-upgrade retry, without restarting the server.
- Keep failed or interrupted upgrades waiting for recovery; repeated successful requests do not restart the backend.

# 0.1.0

- Initial experimental Web host and Home Assistant Ingress packaging.
- Browser authentication, VRChat login/2FA, shared runtime events, persistent data and encryption key.
- Explicit server capabilities and desktop-agent extension plan.
