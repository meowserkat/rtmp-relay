# RTMP Relay: handoff

As of 2026-12-26, version **0.0.22**. Setup and use: [README.md](README.md). Technical guide: [ADVANCED.md](ADVANCED.md).
Full history: [CHANGELOG.md](CHANGELOG.md).

## What it is

A Rust server for Windows. OBS streams in over RTMP, viewers watch in a browser over HTTPS, and one admin panel controls
it all. In the planned setup, OBS is on the same LAN and viewers come in through a playit.gg TCP tunnel.

| Port | Used for |
|---|---|
| 1935 | OBS in (RTMP) |
| 8090 | Viewer page (HTTPS) |
| 8091 | Admin panel (HTTPS, sign-in) |

## Architecture decisions

| Decision | Why |
|---|---|
| HTTP-FLV to the browser, played by mpegts.js | RTMP packets already have the FLV layout, so nothing is transcoded: low CPU use and a 1 to 3 second delay. HLS is slower; WebRTC needs more servers and audio transcoding. |
| RTMP in, not SRT | OBS is on the LAN, so SRT's packet-loss recovery adds little. |
| One channel per stream, each with its own key | **Take** picks the main feed; viewers switch at the next keyframe without reloading. |
| Private by default | New streams are unpublished with hidden keys, the viewer stream picker is off, and Take never publishes. Admin sections start locked. |
| Own accept loop (hyper + rustls) | It reads the PROXY protocol header before TLS, which is how real viewer addresses arrive through playit.gg. Only honoured from loopback or LAN peers. |
| Settings in `config.toml`, no database | Simple to back up. Old files must keep loading. The admin password is stored only as a hash. |
| Pages and player built into the `.exe` | Plain HTML, CSS and canvas; nothing loads from other sites. The 0.0.21 look follows BoardUI and EvilCharts, but uses none of their code because they need React. |
| Windows service, Inno Setup installer | The server has no Rust. The service runs as Local Service; settings are in `C:\ProgramData\RTMP Relay`. |
| Local copy of `rml_amf0` in `vendor/` | Version 0.3.0 can be crashed by deeply nested data and has no fixed release. Ours adds a depth limit. |
| **LTO stays off** | It crashed the compiler on Windows. |

## Where the code is

| Path | Contents |
|---|---|
| `src/main.rs` | Startup, TLS certificate, listeners, statistics |
| `src/rtmp.rs` | OBS connections and stream keys |
| `src/state.rs` | Settings, streams, viewers, access lists, logs |
| `src/web.rs` | Viewer page, FLV output, admin API |
| `src/auth.rs`, `src/limits.rs`, `src/proxy.rs` | Sign-in and lockout, connection limits, PROXY protocol |
| `src/service.rs`, `windows/` | Windows service and installer |
| `static/` | Admin, viewer and sign-in pages, video player |
| `../.github/workflows/rtmp-relay-release.yml` | Windows build, tests and publishing |

## Current status

- All work is merged into `main` (pull requests 1, 3, 9, 14, 23 and 28). None are open.
- 0.0.22 is published: [rtmp-relay-setup.exe](https://github.com/meowserkat/claude-projects/releases/download/rtmp-relay-latest/rtmp-relay-setup.exe).
  The Windows build passed its 23 unit tests, plus service, fresh install and upgrade-from-0.0.19 tests.
- Not confirmed: which version the server is running.

## Next steps

1. **Install 0.0.22 on the server if it isn't there yet.** Versions up to 0.0.21 can be crashed by anyone who can reach
   port 1935, without a stream key. The version is at the bottom of the admin panel's **Settings** menu.
2. If port 1935 was limited in Windows Firewall as a stopgap, that limit can go after the update.
3. **Check the repository's visibility.** On December 22 the choice was to keep it private, but it is public now. If public
   is right, remove "This repository is private, so sign in to GitHub first" from step 1 of README.md. If not, make it
   private under GitHub **Settings > General > Danger Zone**.
4. Later: replace `chrono`, which is marked unmaintained (no known vulnerability).
5. Later: if a fixed `rml_amf0` is released, remove `vendor/rml_amf0` and the `[patch.crates-io]` section in `Cargo.toml`.

## Making a change

1. Work on a branch. Run `cargo test` in `rtmp-relay`. If `rustc` crashes, check SentinelOne first: it caused that before.
2. Raise `version` in `Cargo.toml`, run `cargo check` so `Cargo.lock` follows, and add a section to `CHANGELOG.md`.
3. Open a pull request and wait for the Windows build to pass, then merge. A new version number on `main` publishes the
   release and updates the download link.

Never commit `config.toml`, `tls/` or logs; they hold keys and are in `.gitignore`.
