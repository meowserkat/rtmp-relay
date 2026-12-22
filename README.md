# RTMP Relay

Stream from OBS to your own Windows PC or server, and let people watch in any web browser.
You control everything from a web page.

## Install

1. **[Download rtmp-relay-setup.exe](https://github.com/meowserkat/claude-projects/releases/download/rtmp-relay-latest/rtmp-relay-setup.exe)**
   (always the newest version). This repository is private, so sign in to GitHub first; without access the link shows "404".
2. Run it. If Windows says *"Windows protected your PC"*, click **More info**, then **Run anyway**. (The installer isn't
   code-signed, which costs money.)
3. Choose a password for the admin panel and write it down. Click **Install**, then **Finish**.

That's all. RTMP Relay is now running, and starts by itself whenever Windows starts.
It works on 64-bit Windows 10, Windows 11 and Windows Server 2016 or newer. Nothing else needs to be installed.

## Start streaming

1. **Open the admin panel:** Start menu → **RTMP Relay admin panel**, or <https://127.0.0.1:8091/> on that computer.
   The browser warns about the certificate the first time. That is expected: click **Advanced**, then **Continue** (or
   **Proceed**).
2. **Sign in** with user name `admin` and your password.
3. **Get your stream key:** in the **Streams** table, click **Copy** next to `main`.
4. **Set up OBS:** Settings → Stream.

   | Field | What to enter |
   |---|---|
   | Service | Custom... |
   | Server | `rtmp://127.0.0.1:1935/live` if OBS runs on the same computer, otherwise `rtmp://SERVER-IP:1935/live` |
   | Stream Key | the key you copied |

   Then Settings → Output → Output Mode **Advanced** → Streaming: choose an **H.264** encoder and set **Keyframe
   Interval** to **2 s**.
5. Click **Start Streaming** in OBS.
6. **Watch:** open `https://SERVER-IP:8090/` in any browser. Send that address to your viewers.

`SERVER-IP` is the address of the computer running RTMP Relay. To find it, open PowerShell there, type `ipconfig`, and
look for **IPv4 Address**.

The sections in the admin panel are locked so nothing changes by accident. Click the padlock in a section's corner to
unlock it.

## Viewers outside your network

In your router, forward **TCP port 8090** to the server; viewers then open `https://YOUR-PUBLIC-IP:8090/`. Forward port
1935 too only if OBS streams in over the internet. Leave port **8091** (the admin panel) closed.

To keep strangers out, set a **viewer password** in the admin panel under **Settings**.

## Update

Download the installer again from the [same link](https://github.com/meowserkat/claude-projects/releases/download/rtmp-relay-latest/rtmp-relay-setup.exe)
and run it. Your password, stream keys and settings are kept. Viewers and OBS are disconnected for a few seconds.

The version you have is at the bottom of the admin panel's **⚙ Settings** menu. What changed: [CHANGELOG.md](CHANGELOG.md).

## Uninstall

Windows **Settings → Apps → RTMP Relay → Uninstall**. It asks whether to delete your settings too.

## Something not working?

| Problem | Fix |
|---|---|
| The page doesn't open | In PowerShell, run `Get-Service RtmpRelay`. If it isn't **Running**, open PowerShell as administrator and run `Start-Service RtmpRelay`. |
| It still doesn't start | Open `C:\ProgramData\RTMP Relay\rtmp-relay.log` (needs administrator rights). The last lines say why; usually another program is using the port. |
| OBS says it can't connect | Check the server address and stream key. After 5 wrong keys, your address is locked out for 15 minutes. |
| The page says "Stream offline" | Start streaming in OBS, and check that the stream says **ON AIR** in the admin panel. If not, click **Take**. |
| The panel says "unsupported codec" | In OBS, choose an H.264 encoder, not HEVC or AV1. |
| Forgot the admin password | See [Reset the admin password](ADVANCED.md#reset-the-admin-password). |

Certificates, reverse proxies, tunnels, the portable version, building from source and how it works:
**[ADVANCED.md](ADVANCED.md)**.
