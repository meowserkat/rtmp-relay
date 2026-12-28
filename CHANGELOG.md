# Changelog

Versioning is `MAJOR.MINOR.PATCH`. While the project is in early development it stays at `0.0.x`,
where `x` is the number of change sets since the project started.

## 0.0.25 — 2026-12-27
Existing settings keep working.
### Security
- **Portable version as a service:** installing now lets only administrators and the service open its folder, so other
  users of the computer can't read the stream keys or replace the program. A folder that also holds other files is left
  as it was, with a warning. To apply this to an existing install, run `install-service.bat` again after uninstalling.
### Tests
- Who may publish with a stream key, and whose PROXY protocol header is believed.

## 0.0.24 — 2026-12-27
Existing settings keep working.
### Security
- The limit on connections per address now counts a connection as soon as it opens, so silent ones can't fill every
  place.
### Fixed
- A browser that vanished from the network could keep its HTTPS connection open for good.
- A blacklist or whitelist entry in `config.toml` that can't be read is now reported in the log, not silently ignored.
### Docs
- Restart the service after renewing your own certificate.

## 0.0.23 — 2026-12-27
Existing settings keep working.
### Security
- One internet address can have at most 50 streams open at once, so a single person can't take every viewer place.
  Local addresses are not limited, so tunnels and proxies are unaffected.
### Fixed
- **Block IP** and the blacklist now refuse this computer's own address. Behind a tunnel without PROXY protocol, every
  viewer has that address, so blocking one blocked them all.

## 0.0.22 — 2026-12-24
Security review follow-up. Existing settings keep working.
### Security
- **RTMP ingest:** a malformed control message could previously make the server run out of memory and
  restart. The decoder now rejects such a message and closes just that connection, so the service keeps
  running. This came from the bundled AMF decoder (`rml_amf0`), which has no fixed release, so the program
  now builds against a local copy of it with the limit added (`vendor/rml_amf0`); it is otherwise identical.
- **Admin preview:** changing the admin password now also stops any stream preview that was already open,
  matching the existing behaviour that a password change signs everyone out.

## 0.0.21 — 2026-12-24
New look for the admin panel, the viewer page and the sign-in page. Only the pages changed; existing settings keep working.
### Changed
- **Tiles:** each number now has an icon and a trend line of the last 2 minutes. Point at a line to see earlier values.
  "On air" shows whether OBS is connected, with resolution and frame rate.
- **Graphs:** bandwidth and CPU have their own cards with current values, a time axis and a tooltip, also with the arrow
  keys. They are shown unless you turned them off with the **Graphs** button.
- Published, whitelist and other tick boxes are switches, and buttons use drawn icons instead of emoji.
- Tables are only redrawn when something in them changed.
- The design follows BoardUI (cards, colours) and EvilCharts (charts). It is built into the program: nothing is loaded
  from other sites.

## 0.0.20 — 2026-12-22
Bug, security and performance review, a simpler installer and new instructions. Existing settings keep working.
### Security
- **New key** now disconnects whoever is streaming with the old key. Before, they stayed connected.
- Adding an address to the blacklist also disconnects its stream, not only its viewers.
- Changing the viewer password disconnects current viewers until they enter the new one.
- Requests to the admin panel from other sites or ports are refused, and its pages can only load content from this
  server. The player no longer falls back to a public CDN.
- Sign-in: passwords are checked two at a time, so a flood of attempts can't slow down the stream; a faked
  `X-Forwarded-For` header no longer avoids the lockout; one IPv6 network counts as one address.
- RTMP: stream key guesses sent in one go stop at the first wrong one, a connection may send 256 KB before it has a valid
  key, and one internet address may hold 16 connections (512 on the web ports).
- The build uses fixed dependency versions (`Cargo.lock`) and a player stored in the repository, instead of downloading
  whatever is current. The unmaintained `rustls-pemfile` is gone.
- Installer: no log file with the silent-install password unless asked for, and a settings folder that someone else
  created beforehand is taken over.
### Fixed
- **Updating** with the installer took away all access to the existing settings files, so the service could not start.
  Found by the new upgrade test.
- **Clear log** could not empty the log file on Windows. It now also deletes the older `viewers.log.1`.
- A viewer whose connection had stalled could not be kicked or blocked, and stayed connected with the broadcast off.
  Stalled connections are now also closed after 30 seconds.
- After a viewer password change, open viewer pages kept sending the old one and got locked out for 15 minutes. The same
  happened to OBS after **New key**.
- A stream could stay "live" with nobody streaming, until a restart, after certain broken connections. Two encoders
  connecting at the same moment could both get in.
- The picture broke when the resolution changed mid-stream, and after 49 days of non-stop streaming.
- `rtmp-relay.log` is now also limited to 20 MB while the service keeps running, not only when it starts.
- Settings: impossible addresses and double-used ports are refused. A wrong admin address used to stop the server from
  starting again. A failed save of `config.toml` is reported.
### Changed
- **Installer:** asks only for the admin password, then installs and offers to open the admin panel. Adds a Start menu
  link to the panel. Updating waits for Windows to finish removing the old service.
- **Memory:** viewers share one copy of the video. In a test with 60 viewers on slow connections, memory use fell from
  351 MB to 27 MB.
- A new install's `main` stream starts unpublished, like other new streams. It is still on the main feed.
- **Downloads:** one link always gives the newest installer. Releases include checksums.
- The README is a short step-by-step guide; everything else moved to `ADVANCED.md`.
- Every build runs the unit tests and an upgrade from 0.0.19 on Windows.

## 0.0.19 — 2026-12-05
### Added
- **Windows installer** `rtmp-relay-setup.exe` (published with each release): installs to Program Files, asks for
  the admin password, keeps settings in `C:\ProgramData\RTMP Relay` (Administrators, SYSTEM and the service only),
  installs and starts the auto-start Windows service, and adds an uninstaller to Apps & features. Upgrades keep
  settings. Silent install: `/VERYSILENT /SUPPRESSMSGBOXES /ADMINPASSWORD=...`.
- Every release build now installs and uninstalls the real installer on Windows and signs in with the chosen
  password before publishing.
### Fixed
- `config.toml` saved with a UTF-8 byte-order mark (e.g. by Notepad) now loads.

## 0.0.18 — 2026-12-05
### Added
- **Windows service**: `rtmp-relay.exe install` installs and starts the "RTMP Relay" service, which starts
  automatically with Windows (delayed start) and restarts itself on failure. Works on Windows Server.
  Also `uninstall`, `start`, `stop`, `status`, and `help`.
- `install-service.bat` / `uninstall-service.bat` in the release package (they ask for administrator rights).
- The service runs as the low-privilege **Local Service** account; install grants it write access to the data folder
  and adds a Windows Firewall rule for the program.
- As a service, the log goes to `rtmp-relay.log` in the data folder (rotated at 20 MB).
### Changed
- Clean shutdown when Windows stops the service (open connections get up to 5 seconds).
- Running `rtmp-relay.exe` with no arguments, or with a config path, works exactly as before.

## 0.0.17 — 2026-11-21
### Added
- Automatic Windows builds on GitHub: when the version changes on `main`, GitHub Actions builds rtmp-relay and
  publishes a Release (tag `rtmp-relay-v<version>`) with `rtmp-relay-portable.zip`, ready to run with nothing to
  install. README links to the releases.

## 0.0.16 — 2026-11-21
Security and performance review.
### Security
- **Admin password is stored as a PBKDF2-SHA256 hash** (`admin_password_hash`), never in plain text. Existing
  plain-text passwords are converted automatically on start. To reset a forgotten password, put
  `admin_password = "new-password"` back in `config.toml` and restart.
- **Lockout for viewer passwords and RTMP stream keys**: 5 wrong attempts from one IP within 15 minutes lock that IP
  out for 15 minutes (as the admin sign-in already did). Logged as `viewer_lockout` / `publish_lockout`.
- **Timeouts**: HTTP request headers must arrive within 20 s; RTMP handshake within 10 s; an RTMP connection must
  start publishing within 20 s; a publisher that sends nothing for 30 s is disconnected. Stops idle or slow
  connections from piling up.
- **Connection caps**: 4096 simultaneous connections per web port, 256 on the RTMP port; HTTP/2 limited to 64
  streams per connection.
- **Security headers**: admin pages can't be framed (clickjacking), `nosniff` and `no-referrer` everywhere, admin
  responses never cached.
- **Log flood protection**: "denied" entries are logged at most once a minute per IP; `viewers.log` is rotated to
  `viewers.log.1` at 20 MB so it can't fill the disk.
- `config.toml` is saved atomically (temp file + rename), so a crash or power loss can't corrupt it.
### Performance
- Whitelist/blacklist are parsed once when they change instead of on every request.
- CPU/RAM sampler no longer scans every process on the PC at startup.
- RTMP read buffer raised from 16 KB to 64 KB (fewer system calls at high bitrates).
- Password hashing runs off the network threads, so sign-ins never stall streaming.

## 0.0.15 — 2026-11-08
### Added
- **Admin sign-in page** replaces the browser's password pop-up: session cookie (HttpOnly, Secure, SameSite=Strict),
  12-hour idle timeout, **Sign out** button. The logo (if uploaded) is shown on the sign-in page.
- **Lockout**: 5 wrong passwords from one IP within 15 minutes locks that IP out for 15 minutes.
- Sign-ins, failed attempts and lockouts are written to the viewer log with the IP (`admin_login`,
  `admin_login_failed`, `admin_lockout`).
- Self-signed certificate now also covers this computer's name and LAN IP, and is regenerated automatically when
  those (or `tls_hostnames`) change.
- Startup warning if the admin panel is reachable from the network without HTTPS.
### Changed
- Default admin address is now `0.0.0.0:8091` (reachable from other devices) for new installs. Existing
  `config.toml` files keep their `admin_bind`.
- Changing the admin password signs out every admin session.

## 0.0.14 — 2026-11-08
### Changed
- `sysinfo` now builds with only its `system` feature (CPU, memory, own process). Disk, network, sensor, user and
  multithreading support were unused; dropping them cuts most of the very large `windows` crate out of the build,
  so builds are faster and use less memory (works around compiler crashes on some machines).

## 0.0.13 — 2026-11-08
### Added
- **Portable build**: `build-release.bat` builds and creates `dist\rtmp-relay\` and `dist\rtmp-relay-portable.zip`.
  The `.exe` runs on any Windows 10/11 x64 PC with nothing installed.
- The video player (mpegts.js 1.8.0) is downloaded once at build time and **embedded in the .exe**, served at
  `/mpegts.min.js`; viewers and the admin preview no longer need internet access to load it. Falls back to the CDN
  if the build couldn't fetch it.
- Startup errors keep the console window open until Enter is pressed (useful when double-clicking the .exe).
### Changed
- The Microsoft C runtime is linked statically (`.cargo/config.toml`), so the Visual C++ Redistributable is not required.
- **Data folder**: config, certificate, log and images are kept next to the `.exe` when there is no `config.toml` in the
  current folder (e.g. double-clicked on another PC). Existing setups that start from the project folder are unchanged.
  The folder is printed at startup.

## 0.0.12 — 2026-11-03
### Changed
- Console log window no longer shows the UTC offset: `2026-11-03 19:23:10.131`.

## 0.0.11 — 2026-11-03
### Changed
- All times use **24-hour format** in the **host computer's time zone**:
  - Console log lines: `2026-11-03 19:17:05.123 -06:00` (previously UTC).
  - `viewers.log` entries: `2026-11-03T19:17:05.123-06:00` (previously UTC `…Z`). Older lines keep their UTC timestamps.
  - Admin viewer log: shown exactly as recorded on the host (`2026-11-03 19:17:05`), no longer converted to the
    browser's zone or 12-hour AM/PM; the column header shows the host offset.
- Admin title bar shows the server's current time and UTC offset.

## 0.0.10 — 2026-10-31
### Docs
- README: **Updating** section. Every release is `rtmp-relay.zip` with a `rtmp-relay` folder; extract over the existing
  folder, `cargo build --release`, run as before. Lists which of your files are kept (config, certificate, log, images).

## 0.0.9 — 2026-10-25
### Fixed
- Browsers showed **SSL_ERROR_DECODE_ERROR_ALERT** when the tunnel (e.g. playit.gg) sent PROXY protocol headers while
  *Accept PROXY protocol* was off: the header reached the TLS handshake and broke it. PROXY headers are now always
  recognised and stripped; the real IP inside is only used when the option is on. A warning is printed in the console
  when a header arrives with the option off.

## 0.0.8 — 2026-10-25
### Added
- **PROXY protocol** support (v1 and v2) for TCP tunnels such as playit.gg and for HAProxy. Turn on
  *Accept PROXY protocol* in Settings → Tunnel / reverse proxy, and enable Proxy Protocol on the tunnel itself; the
  log, viewer list and whitelist/blacklist then see visitors' real IPs. Applies to the viewer, admin and RTMP ports.
  The real IP is only accepted from loopback or private-LAN peers (where the tunnel agent runs), so it can't be spoofed
  from outside. Connections without the header keep working.
### Changed
- The HTTP(S) server is now a small built-in accept loop (hyper + rustls) instead of `axum-server`, so the PROXY header
  can be read before the TLS handshake.
- Settings menu: "Reverse proxy" renamed **Tunnel / reverse proxy**; explains which option applies to tunnels vs HTTP proxies.

## 0.0.7 — 2026-10-25
### Added
- Changelog (this file) and version numbering; the version is shown in the admin page title and at the bottom of the Settings menu.
- Info bubble (ⓘ) next to the **Streams** title; click it to show the OBS connection details and how Take / Published / the stream picker work.
- Viewer password **Show** and **Copy** buttons next to *Set password* / *Make public*.
- **Reverse proxy** section in the Settings menu, with a plain explanation of what trusting X-Forwarded-For does and when it is unsafe.
### Changed
- Settings menu sections are collapsed to their titles; click a title to expand, click again to collapse.
- *Trust X-Forwarded-For* moved from the Settings card to the Settings menu.
- The Streams help text moved from the card body into the info bubble.
- Default viewer port is now **8090** and default admin port **8091** (existing `config.toml` files are not changed).
### Fixed / security
- With *Trust X-Forwarded-For* on, the server now uses the **last** address in the header (the one your proxy adds)
  instead of the first, so a viewer can no longer spoof their IP by sending their own header.

## 0.0.6 — 2026-10-25
### Added
- Logo upload in the Settings menu, shown in the admin title bar, with sizing guidance (≈400 × 100 px, 4:1, transparent PNG/WebP)
  and warnings after upload if it is too small, too square or too large.
- Option to show the logo above the video on the viewer page.
- *Text under video*: a short line of plain text shown below the player (e.g. "Provided by MobileComm").
### Changed
- Admin password change moved to the Settings menu, with a confirm field.
- Stream keys stay hidden when a new stream is added.

## 0.0.5 — 2026-10-25
### Changed
- New streams are created **unpublished**; the admin must tick *Published*.
- **Take** no longer publishes a stream; the main feed can show unpublished streams.
### Added
- *Show stream picker to viewers* switch (off by default). The picker only appears when it is on **and** 2+ streams are
  published. When off, viewers only get the main feed and direct `?stream=` links are refused.

## 0.0.4 — 2026-10-25
### Added
- Lock icons on every admin section (locked by default, remembered per browser) to prevent accidental changes.
- Settings menu (side drawer), with the offline image upload and a small preview.
- *Clear log* button (clears the panel and the `viewers.log` file).
### Changed
- Bandwidth and CPU graphs are smaller and hidden behind a *Graphs* toggle.
- Viewer log shows about 10 rows and scrolls for more.
- Turning the broadcast **Off** asks for confirmation.

## 0.0.3 — 2026-10-25
### Added
- Multiple inbound streams, each with its own stream key; add, delete, re-key and kick publishers from the panel.
- Main feed ("program") switching with **Take**; viewers on the main feed switch at the next keyframe without reloading.
- Admin **Preview** of any stream.
- Viewer stream picker for published streams, and per-stream viewer counts.
### Changed
- The old single `stream_key` is migrated automatically into a stream named `main`.

## 0.0.2 — 2026-10-25
### Added
- HTTPS for the viewer page and the admin panel (own certificate, or an auto-generated self-signed one in `./tls/`).
- Offline image shown to viewers when the stream is offline, off or paused.
- System and server-process CPU / RAM stats with a graph.
### Fixed
- Release builds crashed the compiler on some machines (`STATUS_ILLEGAL_INSTRUCTION`); removed the LTO release settings.

## 0.0.1 — 2026-10-25
### Added
- Initial version: RTMP ingest from OBS, browser playback over HTTP-FLV (mpegts.js), web control panel.
- On / Pause / Off broadcast control; configurable RTMP, viewer and admin ip:port.
- Optional viewer password, admin login, stream key check.
- Inbound / outbound bandwidth, viewer count, per-viewer stats.
- Viewer IP logging (`viewers.log`), whitelist and blacklist (IPs and CIDR ranges), kick and block.
