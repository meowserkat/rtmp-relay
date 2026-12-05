# rtmp-relay

OBS → **RTMP** → this Rust server → **HTTP-FLV** → any browser (via mpegts.js).
Includes a password-protected web control panel.

## Features

| Requirement | How it's done |
|---|---|
| Control IP + port | `rtmp_bind`, `viewer_bind`, `admin_bind` in `config.toml`; viewer and RTMP binds can be changed live from the panel |
| On / Pause / Off | **On**: normal. **Pause**: OBS stays connected, viewers stay connected, nothing is forwarded; resumes at the next keyframe. **Off**: OBS is dropped and refused, viewers are disconnected and refused |
| Password protection | Optional viewer password (browser login prompt, any username). Admin panel always requires `admin_user` / `admin_password`. OBS needs the stream key |
| Bandwidth stats | Inbound kbps (from OBS), outbound kbps (all viewers), totals, 2-minute graph, per-viewer bytes sent, encoder resolution/fps |
| Live viewer count | Live table + peak; also shown on the public page |
| IP logging | Every connect / disconnect (duration, bytes, user agent) / denial / kick written as JSON lines to `viewers.log`; last 500 in the panel; downloadable |
| Whitelist / blacklist | IPs or CIDRs (`10.0.0.0/8`, `2001:db8::/32`). Blacklist always wins; whitelist mode allows only listed IPs. Changes kick affected viewers immediately. One-click "Block IP" from viewer table and log |

| Multiple inbound streams | Any number of OBS instances, each with its own stream key (same server URL). Add / delete / re-key streams from the panel |
| Program switching | **Take** puts a stream on the main feed; viewers on the main feed switch over at the next keyframe without reloading. **Preview** watches any stream in the panel first |
| Viewer stream picker | Every **Published** stream appears as a button on the viewer page ("Main feed" + each stream). Direct links: `/?stream=cam2` |
| HTTPS | Viewer page and admin panel both served over TLS (rustls). Uses `tls_cert`/`tls_key` if set, otherwise generates a self-signed cert in `./tls/` |
| Offline image | Upload from the admin panel; viewers see it whenever the stream is offline, off or paused |
| CPU usage | System CPU %, rtmp-relay process CPU % and RAM, with a 2-minute graph |

## HTTPS certificates

* **Self-signed (default):** works immediately but browsers show a warning. Add your LAN IP / hostname to
  `tls_hostnames`, delete the `tls` folder, and restart to regenerate.
* **Real certificate (recommended for the public):** you need a domain name pointing at your IP. On Windows,
  [win-acme](https://www.win-acme.com/) can issue a free Let's Encrypt certificate as PEM files; set
  `tls_cert` (fullchain) and `tls_key` (private key) and restart.
* Set `https = false` if a reverse proxy (nginx/Caddy) terminates TLS for you.

## Security notes

* Admin password: stored only as a hash. Forgot it? Add `admin_password = "new-password"` to `config.toml` and restart.
* Admin sign-in, viewer password and RTMP stream keys all lock an IP out for 15 minutes after 5 wrong attempts.
* Idle/slow connections are timed out; connections per port are capped; `viewers.log` rotates at 20 MB.
* Viewer password and stream keys are kept in plain text in `config.toml` (the panel can show/copy them), so keep
  that file private.

## Remote admin access

The admin panel can be opened from any device: `https://<server-ip>:8091/`. Set *Admin panel ip:port* to `0.0.0.0:8091`
in Settings (or `admin_bind = "0.0.0.0:8091"` in `config.toml`) and restart.

* A sign-in page asks for the admin user name and password; sessions last 12 hours of inactivity; **Sign out** in the header.
* 5 wrong passwords from one IP within 15 minutes lock that IP out for 15 minutes. Attempts are logged with the IP.
* HTTPS uses a generated self-signed certificate for `localhost`, this PC's name and its LAN IP (regenerated when they
  change). Browsers warn once per device; click through (*Advanced → Proceed*). Add other names, e.g. a playit.gg
  address, to `tls_hostnames`.
* To reach it from the internet, create a second playit.gg TCP tunnel to port 8091. Use a strong admin password.

## Install on Windows / Windows Server (installer)

Download **`rtmp-relay-setup.exe`** from the newest
[rtmp-relay release](https://github.com/meowserkat/claude-projects/releases?q=rtmp-relay) and run it on the server.
Nothing else needs to be installed: no Rust, no runtimes.

The installer:

1. asks for the **admin password** for the admin panel (user name `admin`);
2. installs `rtmp-relay.exe` to `C:\Program Files\RTMP Relay\`;
3. keeps settings, certificate and logs in `C:\ProgramData\RTMP Relay\` (readable only by Administrators and the
   service, since it holds stream keys);
4. installs and starts the **RTMP Relay** Windows service (starts with Windows, restarts on failure) and adds the
   Windows Firewall rule.

Then open `https://<server-ip>:8091/` and sign in. Running a newer `rtmp-relay-setup.exe` upgrades in place and keeps
all settings. To remove it: **Settings → Apps → RTMP Relay → Uninstall** (it asks whether to also delete the
settings folder).

Windows SmartScreen may say "Windows protected your PC" because the installer isn't code-signed: click
**More info → Run anyway**. Security software (e.g. SentinelOne) may need to allow it as well.

Unattended install: `rtmp-relay-setup.exe /VERYSILENT /SUPPRESSMSGBOXES /ADMINPASSWORD=your-password`
(the password is required for a first silent install).

## Run as a Windows service (starts with Windows)

Using the installer above does all of this for you. Without the installer (portable zip): on Windows 10/11 or Windows Server, rtmp-relay can run as a background service that starts automatically at boot,
with no one signed in.

1. Put the program in a permanent folder, e.g. `C:\rtmp-relay\` (not Downloads). That folder becomes the data folder
   (config, certificate, logs). If you already have a `config.toml`, put it there too.
2. Close any copy of rtmp-relay running in a console window (it would hold the ports).
3. Double-click **`install-service.bat`** (it asks for administrator rights), or in an administrator prompt run:
   `rtmp-relay.exe install`

That installs and starts the **RTMP Relay** service. It:

* starts automatically with Windows (delayed start, so networking is ready), and restarts itself if it fails;
* runs under the low-privilege built-in **Local Service** account, which is given write access to the data folder;
* adds a Windows Firewall rule for `rtmp-relay.exe` (services can't show the "allow access" prompt);
* writes its log to `rtmp-relay.log` in the data folder (rotated at 20 MB), since there is no console window.

If no `config.toml` exists yet, `install` creates one and prints the generated admin password in that window: write it down.

Managing it (administrator prompt), or use `services.msc`:

```
rtmp-relay.exe status
rtmp-relay.exe stop
rtmp-relay.exe start
rtmp-relay.exe uninstall      (or double-click uninstall-service.bat)
```

Settings marked "after restart" in the admin panel need `rtmp-relay.exe stop` then `start`. To update the program:
`stop`, replace `rtmp-relay.exe`, `start`. Uninstalling keeps your config, certificate and logs.

## Download a ready-to-run build

Every version is built automatically on GitHub and published as a Release:
**[rtmp-relay releases](https://github.com/meowserkat/claude-projects/releases?q=rtmp-relay)**.
Download `rtmp-relay-portable.zip` from the newest one, unzip it on any Windows 10/11 64-bit PC and run
`rtmp-relay.exe`. Nothing else needs to be installed. (The repository is private: sign in to GitHub first.)

New releases are published when the version in `Cargo.toml` changes on `main`
(workflow: `.github/workflows/rtmp-relay-release.yml`).

## Running on another PC (portable, nothing to install)

On your build PC, double-click **`build-release.bat`** (or run it from a terminal). It runs `cargo build --release` and creates:

* `dist\rtmp-relay\` with `rtmp-relay.exe`, `config.example.toml`, `README.md`, `CHANGELOG.md`
* `dist\rtmp-relay-portable.zip` with the same files

Copy either one to the other computer (Windows 10 or 11, 64-bit) and run `rtmp-relay.exe`. Nothing else is needed there:
no Rust, no Visual C++ Redistributable, no OpenSSL, no runtime files.

* **One file.** The web pages, the video player script (mpegts.js) and the TLS library are built into the `.exe`.
* **No Visual C++ Redistributable.** `.cargo/config.toml` links the Microsoft C runtime statically. (If you set a
  `RUSTFLAGS` environment variable yourself, it overrides that file.)
* **Viewers don't need internet access** to load the player; it is served by this program. (If the build couldn't
  download the player once, `cargo build` prints a warning and the pages fall back to the jsDelivr CDN.)
* **Data folder.** On first run the program creates `config.toml`, `tls\`, `viewers.log` and any uploaded images
  **next to the .exe** (or in the current folder if it already contains a `config.toml`, or next to a config path
  given on the command line). The console prints `data folder: …` at startup. Copy that folder to move a whole setup.
* **On the new PC:** allow the Windows Firewall prompt on first start, and accept the self-signed certificate warning
  in browsers (or put your own certificate files in the config).
* If it can't start (for example a port is taken), the window stays open with the error until you press Enter.
* Building still needs Rust, the Visual Studio C++ build tools and internet (for crates and the one-time player
  download), but only on the build PC.

To check for DLL dependencies yourself, in a "Developer Command Prompt for VS":
`dumpbin /dependents target\release\rtmp-relay.exe` should list only Windows system DLLs (KERNEL32, WS2_32, …),
not `VCRUNTIME140.dll`.

## Updating

Every release is named `rtmp-relay.zip` and contains a single `rtmp-relay` folder, so updating is always the same:

1. Stop the running server (Ctrl+C in its window). Windows can't replace a running `.exe`.
2. Extract `rtmp-relay.zip` into the same place as before, choosing **Replace / overwrite** when asked.
3. `cargo build --release`
4. Run `.\target\release\rtmp-relay.exe` as before.

The zip only contains source and build files (`src`, `static`, `.cargo`, `build.rs`, `build-release.bat`, `Cargo.toml`, docs). Your own files are never in it, so they are kept:
`config.toml` (ports, passwords, streams, settings), `tls/` (certificate), `viewers.log`, the uploaded offline image and logo,
`Cargo.lock`, `target/`, `dist/` and the downloaded player in `static/vendor/`. New settings added in a release get their defaults automatically.
See `CHANGELOG.md` for what changed; the running version is shown in the admin panel.

If your browser saves the download as `rtmp-relay (1).zip`, that's only the download name; the folder inside is still `rtmp-relay`.

## Run

```bash
cargo build --release
./target/release/rtmp-relay            # uses ./config.toml, creates it if missing
./target/release/rtmp-relay /etc/rtmp-relay.toml
```

First run prints a generated admin password. Open the panel at `https://127.0.0.1:8091/`.
The "Connect" card shows the exact OBS server URL and stream key.

### OBS settings
* Settings → Stream → Service **Custom…**, Server `rtmp://<server-ip>:1935/live`, Stream Key from the panel.
* Settings → Output (Advanced): encoder **x264 / NVENC H.264** (not HEVC/AV1), **keyframe interval 1–2 s**, audio AAC.
* Short keyframe intervals = faster startup for new viewers and faster resume after Pause.

### Ports / firewall
Open TCP 1935 (only to your OBS machine if possible) and the viewer port. Keep the admin port on
localhost/LAN, or put it behind a TLS reverse proxy — Basic auth over plain HTTP sends the password in clear.

## Architecture

```
OBS ──RTMP──▶ rtmp.rs (rml_rtmp handshake + ServerSession, stream-key check)
                  │ audio/video payloads (already FLV tag bodies)
                  ▼
             state.rs: caches AVC/AAC sequence headers, tokio broadcast channel
                  │
                  ▼  one task per viewer: waits for keyframe → FLV header + codec config → live tags
             web.rs  GET /live.flv  (chunked HTTP, rebased timestamps)
                     GET /          viewer page (mpegts.js player, auto-reconnect, LIVE/PAUSED badge)
                     admin router   /api/stats, /api/state, /api/acl, /api/kick, /api/settings, /api/log
```

Why HTTP-FLV instead of HLS or WebRTC:
* RTMP packets are already FLV tags, so no transcoding or muxing library is needed — the server just
  wraps bytes, which keeps CPU near zero and latency around **1–3 s** (HLS is typically 6–30 s).
* Works in every browser with Media Source Extensions (Chrome, Firefox, Edge, Safari 17+ desktop, Android).
  **iPhone Safari before iOS 17.1 has no MSE**; if you need older iPhones, add an HLS output (e.g. by
  piping into ffmpeg) or use a full media server.
* WebRTC gives sub-second latency but needs STUN/TURN, DTLS, and Opus audio transcoding — much more
  moving parts.

## Behind a reverse proxy (TLS / port 443)

```nginx
location / {
    proxy_pass http://127.0.0.1:8090;
    proxy_buffering off;               # required for live streaming
    proxy_set_header X-Forwarded-For $remote_addr;
}
```
Then set `trust_proxy_headers = true` and `viewer_bind = "127.0.0.1:8090"` so IP logging and ACLs see the real client.

## Capacity

Each viewer receives the full stream bitrate. At 6 Mbps from OBS, 50 viewers ≈ 300 Mbps upload.
Slow viewers are skipped forward to the next keyframe instead of buffering memory. For large audiences
put a CDN in front, or lower the OBS bitrate.

## Limitations / next steps
* One stream (one publisher) at a time.
* H.264 + AAC only (no transcoding, no adaptive bitrate).
* Viewer count is connections, not unique people (a page reload briefly counts twice).
* Not compiled in the environment where it was written (crates.io was unreachable) — expect possibly
  a small compile fix on first build, most likely around `rml_rtmp` metadata field names in `rtmp.rs`.

## Alternatives considered
* **xiu** (pure Rust media server): RTMP/RTSP/WebRTC/HLS/HTTP-FLV, token auth, HTTP API. Good if you need
  many protocols; you'd still have to build the control panel, ACLs and viewer logging around it.
* **SRS / MediaMTX / nginx-rtmp**: mature, but not Rust and not built around a single control panel.
