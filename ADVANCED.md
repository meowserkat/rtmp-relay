# RTMP Relay: advanced guide

For installing and everyday use, see [README.md](README.md).

- [Reset the admin password](#reset-the-admin-password)
- [Where things are](#where-things-are)
- [Several streams](#several-streams)
- [Access control](#access-control)
- [Certificates](#certificates)
- [Admin panel from other devices](#admin-panel-from-other-devices)
- [Reverse proxies and tunnels](#reverse-proxies-and-tunnels)
- [Install without clicking](#install-without-clicking)
- [Portable version](#portable-version)
- [Security](#security)
- [Limits](#limits)
- [Building and releasing](#building-and-releasing)
- [How it works](#how-it-works)

## Reset the admin password

Open **PowerShell as administrator** and paste this, with your own password in the first line (at least 8 characters,
without `"` or `\`):

```powershell
$new = 'my-new-password'
$cfg = 'C:\ProgramData\RTMP Relay\config.toml'
Stop-Service RtmpRelay
$old = Get-Content $cfg -Encoding UTF8 | Where-Object { $_ -notmatch '^admin_password\s*=' }
@("admin_password = `"$new`"") + $old | Set-Content $cfg -Encoding UTF8
Start-Service RtmpRelay
```

On start, the password is replaced by a hash and removed from the file.

## Where things are

| What | Installer | Portable version |
|---|---|---|
| Program | `C:\Program Files\RTMP Relay\` | the folder you unzipped |
| `config.toml`, `tls\`, `viewers.log`, images | `C:\ProgramData\RTMP Relay\` | next to `rtmp-relay.exe` |
| Program log | `rtmp-relay.log` in the same folder | the console window |

Only administrators and the service can open `C:\ProgramData\RTMP Relay\`, because `config.toml` holds the stream keys
and the viewer password. Every setting is explained in [config.example.toml](config.example.toml). Restart the service
after editing the file: `Restart-Service RtmpRelay`.

| Port | Used for | Setting |
|---|---|---|
| 1935 | OBS streams in (RTMP) | `rtmp_bind` |
| 8090 | Viewers watch (HTTPS) | `viewer_bind` |
| 8091 | Admin panel (HTTPS) | `admin_bind`, used after a restart |

The installer adds a Windows Firewall rule that allows incoming connections to `rtmp-relay.exe`.

## Several streams

Add a stream in the admin panel for each OBS. They all use the same server address, each with its own key.

* **Take** puts a stream on the main feed. Viewers switch over without reloading. It does not publish the stream.
* **Preview** shows a stream only to you.
* **Published** streams are offered to viewers as buttons, but only when **Show stream picker to viewers** is on and at
  least two streams are published. Direct link: `https://SERVER-IP:8090/?stream=cam2`.
* New streams start unpublished, with their key hidden.
* **New key** disconnects whoever is streaming with the old key.

**On / Pause / Off** at the top controls the whole broadcast. Pause keeps OBS and viewers connected but sends nothing.
Off disconnects everyone.

## Access control

* **Viewer password:** the browser asks for it; any user name works. Changing it disconnects current viewers.
* **Whitelist:** when on, only the listed addresses may watch.
* **Blacklist:** the listed addresses may neither watch nor stream. It always wins over the whitelist.

Entries are single addresses (`203.0.113.7`) or ranges (`192.168.1.0/24`, `2001:db8::/32`). Changes disconnect people who
are no longer allowed. `viewers.log` records connects, disconnects and refusals as one JSON object per line.

## Certificates

By default RTMP Relay makes its own certificate, so browsers show a warning once per device. It covers `localhost`, the
computer's name and its LAN address, plus anything in `tls_hostnames`. It is made again when those change.

To get rid of the warning you need a domain name that points to your server and a real certificate.
[win-acme](https://www.win-acme.com/) gets free ones from Let's Encrypt as PEM files. Set both of these, then restart:

```toml
tls_cert = "C:/certs/fullchain.pem"
tls_key  = "C:/certs/privkey.pem"
```

The service runs as **Local Service**, which must be allowed to read both files.

The files are read only at startup. Certificates are renewed every few weeks, so have your renewal tool restart the
service afterwards, or browsers will start refusing the expired one. In win-acme, add a script installation step that
runs a `.ps1` file containing `Restart-Service RtmpRelay`. OBS and viewers disconnect for a few seconds.

## Admin panel from other devices

On your own network, open `https://SERVER-IP:8091/`. New installs allow this. If yours doesn't, set **Admin panel ip:port**
to `0.0.0.0:8091` in the panel's Settings and restart the service. Use `127.0.0.1:8091` to allow only the server itself.

Sign-ins last until 12 hours without activity. Opening the panel to the internet isn't recommended. If you must, use a
long password.

## Reverse proxies and tunnels

**TCP tunnels (playit.gg, HAProxy):** turn on **Accept PROXY protocol** in the panel and in the tunnel. Otherwise all
viewers appear to have the tunnel's address, and one person's wrong passwords lock out everybody.

**HTTP proxies (nginx, Caddy, IIS):** set `viewer_bind = "127.0.0.1:8090"` and turn on **Trust X-Forwarded-For header**.
Leave it off without a proxy, because anyone could then pretend to have another address. Set `https = false` if the proxy
handles HTTPS and runs on the same computer. For nginx:

```nginx
location / {
    proxy_pass http://127.0.0.1:8090;
    proxy_buffering off;               # required for live streaming
    proxy_set_header X-Forwarded-For $remote_addr;
}
```

For the admin sign-in, the header only counts when the proxy is on the same computer or LAN.

## Install without clicking

In PowerShell as administrator:

```powershell
.\rtmp-relay-setup.exe /VERYSILENT /SUPPRESSMSGBOXES /ADMINPASSWORD=your-password
```

The password is only needed the first time; updates keep the existing one. Add `/LOG=setup.log` for a log file (it will
contain the password). To remove the program and keep the settings:

```powershell
& "C:\Program Files\RTMP Relay\unins000.exe" /VERYSILENT /SUPPRESSMSGBOXES
```

## Portable version

Every [release](https://github.com/meowserkat/rtmp-relay/releases/tag/rtmp-relay-latest) also has
`rtmp-relay-portable.zip`. Unzip it and run `rtmp-relay.exe`. The first start prints a generated admin password in the
window; write it down.

To run it as a service, put the folder somewhere permanent, such as `C:\rtmp-relay\`, and double-click
`install-service.bat`. `uninstall-service.bat` undoes that. Installing lets only administrators (and the service) open
the folder, because it holds your stream keys. Keep nothing else in it: a folder with other files is left open, with a
warning. Other commands, in PowerShell as administrator:

```powershell
.\rtmp-relay.exe status
.\rtmp-relay.exe stop
.\rtmp-relay.exe start
.\rtmp-relay.exe help
```

To update, stop it, replace the program files with the new ones, and start it again. To move from the portable version to
the installer: run `uninstall-service.bat`, run the installer, then stop the service, copy your old `config.toml` to
`C:\ProgramData\RTMP Relay\` and start the service.

## Security

* The admin password is stored only as a PBKDF2 hash.
* Five wrong admin passwords, viewer passwords or stream keys within 15 minutes lock that address out for 15 minutes.
* The service runs under the low-privilege **Local Service** account.
* Connections are limited per address and in total, and closed when they stall. One internet address can have 50 streams
  open at once.
* RTMP itself is not encrypted: the stream key can be read on the way. Over the internet, send OBS through a VPN if that
  matters to you, and click **New key** if you think a key has leaked.
* `SHA256SUMS.txt` in each release lets you check a download: `Get-FileHash .\rtmp-relay-setup.exe`.

## Limits

* H.264 video and AAC audio only. Nothing is converted, so every viewer gets the quality OBS sends.
* Each viewer uses the full stream bitrate: 50 viewers of a 6 Mbps stream need 300 Mbps upload.
* The delay is usually 1 to 3 seconds. A shorter keyframe interval makes the picture appear sooner.
* iPhones need iOS 17.1 or newer.
* The viewer count is connections, not people.

## Building and releasing

You need [Rust](https://rustup.rs/) and the Visual Studio C++ build tools. Double-click `build-release.bat`; the result is
in `dist\`. Tests: `cargo test`. The installer is built with [Inno Setup 6](https://jrsoftware.org/isinfo.php) from
`windows\installer.iss`.

Don't turn on LTO in `Cargo.toml`: it crashes the compiler on Windows.

To release a version: change `version` in `Cargo.toml`, run `cargo check` so `Cargo.lock` follows, add a section to
`CHANGELOG.md`, and merge the pull request. GitHub Actions
([workflow](../.github/workflows/rtmp-relay-release.yml)) builds it, runs the tests, tries out the service, the installer
and an upgrade from 0.0.19, and publishes the release and the download link in the README.

The video player in `static/player/` is the unmodified `dist/mpegts.js` from the npm package `mpegts.js` 1.8.0.

## How it works

```
OBS ──RTMP──▶ rtmp.rs    checks the stream key, reads audio/video packets
                 │
                 ▼
              state.rs   one channel per stream; keeps the codec headers for late joiners
                 │
                 ▼
              web.rs     one task per viewer: waits for a keyframe, then sends FLV over HTTPS
                 │
                 ▼
              browser    mpegts.js plays it
```

RTMP packets already have the format of FLV tags, so the server only passes them on. That keeps CPU use very low.
