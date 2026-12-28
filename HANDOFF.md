# RTMP Relay: handoff

> Moved from `claude-projects` to `meowserkat/rtmp-relay`. The project is now the repository root.

As of 2026-12-27, version **0.0.25**. Setup and use: [README.md](README.md). Technical guide: [ADVANCED.md](ADVANCED.md).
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
| `.github/workflows/rtmp-relay-release.yml` | Windows build, tests and publishing |

## Current status

- All work is merged into `main`. None open. 0.0.23 to 0.0.25 came from a whole-repo audit (pull requests 1 to 3).
- 0.0.25 is published: [rtmp-relay-setup.exe](https://github.com/meowserkat/rtmp-relay/releases/download/rtmp-relay-latest/rtmp-relay-setup.exe).
  28 unit tests pass, and the Windows build (service, fresh install and upgrade tests) passed.
- The server was last confirmed on 0.0.22 (2026-12-26), with no separate firewall limit on port 1935.
- The connection limit, keep-alive and blacklist warning changes in 0.0.24 have no tests of their own and have not been
  tried on a running server.
- The repository is public on purpose (decided 2026-12-26), so downloads need no GitHub sign-in.

## Next steps

1. Install 0.0.25 on the server, then check the version in the admin panel, OBS and the viewer page.
2. Audit leftover: `/status` counts viewers even when the stream picker is off (`src/web.rs`).
3. Audit leftover: the random-text code is written out three times; make it one helper.
4. Later: replace `chrono`, which is marked unmaintained (no known vulnerability).
5. Later: if a fixed `rml_amf0` is released, remove `vendor/rml_amf0` and the `[patch.crates-io]` section in `Cargo.toml`.

## Making a change

1. Work on a branch. Run `cargo test`. If `rustc` crashes, check SentinelOne first: it caused that before.
2. Raise `version` in `Cargo.toml`, run `cargo check` so `Cargo.lock` follows, and add a section to `CHANGELOG.md`.
3. Open a pull request and wait for the Windows build to pass, then merge. A new version number on `main` publishes the
   release and updates the download link.

Never commit `config.toml`, `tls/` or logs; they hold keys and are in `.gitignore`.
