//! Shared application state: config, broadcast control, per-stream channels, stats, viewers, ACL, logging.

use std::{
    collections::{HashMap, VecDeque},
    fs::{File, OpenOptions},
    io::Write,
    net::IpAddr,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use bytes::Bytes;
use chrono::{DateTime, Local, Utc};
use ipnet::IpNet;
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use tokio::{
    sync::{broadcast, watch, Notify},
    task::JoinHandle,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BroadcastState {
    /// Ingest accepted, viewers receive video.
    On,
    /// Ingest stays connected, viewers stay connected but receive nothing until resumed.
    Paused,
    /// Publishers are disconnected / refused, viewers are disconnected / refused.
    Off,
}

fn yes() -> bool {
    true
}

/// One inbound stream. OBS publishes to rtmp://host:port/<app_name> with `key` as the Stream Key.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StreamDef {
    pub name: String,
    pub key: String,
    /// Visible to viewers (in the stream picker / via ?stream=name).
    #[serde(default = "yes")]
    pub published: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Where OBS connects, e.g. "0.0.0.0:1935".
    pub rtmp_bind: String,
    /// Public viewer page + stream, e.g. "0.0.0.0:8080".
    pub viewer_bind: String,
    /// Control panel. Keep on 127.0.0.1 or a LAN IP.
    pub admin_bind: String,
    /// RTMP application name: OBS server URL is rtmp://host:port/<app_name>
    pub app_name: String,
    /// Legacy single stream key; migrated into `streams` on startup.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub stream_key: String,
    /// Inbound streams.
    pub streams: Vec<StreamDef>,
    /// The "program" stream: what viewers see on the main feed. Admin switches this live.
    /// It does not have to be published.
    pub program: Option<String>,
    /// Show the stream picker on the viewer page (only takes effect with 2+ published streams).
    /// When off, viewers can only watch the main feed.
    pub show_stream_picker: bool,
    pub admin_user: String,
    /// Plain-text password: only read once, then replaced by `admin_password_hash` and removed.
    /// You can type a new password here and restart to reset it.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub admin_password: String,
    /// PBKDF2 hash of the admin password (see auth.rs).
    pub admin_password_hash: String,
    /// If set (non-empty), viewers must enter this password (HTTP Basic auth, any username).
    pub viewer_password: Option<String>,
    /// When true, ONLY IPs/CIDRs in `whitelist` may watch.
    pub whitelist_enabled: bool,
    pub whitelist: Vec<String>,
    /// IPs/CIDRs that may never watch or publish. Blacklist beats whitelist.
    pub blacklist: Vec<String>,
    /// Use X-Forwarded-For for the viewer IP (only enable behind your own reverse proxy).
    pub trust_proxy_headers: bool,
    /// Accept PROXY protocol v1/v2 headers (TCP tunnels such as playit.gg, HAProxy) to learn the
    /// real client IP. Honoured only from loopback / private-LAN peers.
    pub proxy_protocol: bool,
    /// JSON-lines file of viewer connects/disconnects/denials.
    pub viewer_log: String,
    /// Broadcast state at startup.
    pub initial_state: BroadcastState,
    /// Serve the viewer page and admin panel over HTTPS.
    pub https: bool,
    /// PEM certificate chain + private key. If either is missing, a self-signed
    /// certificate is generated in ./tls/ and reused.
    pub tls_cert: Option<String>,
    pub tls_key: Option<String>,
    /// Extra hostnames/IPs to put in the self-signed certificate (besides localhost/127.0.0.1).
    pub tls_hostnames: Vec<String>,
    /// Image shown to viewers when the stream is offline, off or paused (uploaded via admin panel).
    pub offline_image: Option<String>,
    /// Logo shown in the admin title bar (and optionally on the viewer page).
    pub logo_image: Option<String>,
    pub show_logo_on_viewer: bool,
    /// Short text displayed under the video on the viewer page, e.g. "Provided by MobileComm".
    pub footer_text: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            rtmp_bind: "0.0.0.0:1935".into(),
            viewer_bind: "0.0.0.0:8090".into(),
            admin_bind: "0.0.0.0:8091".into(),
            app_name: "live".into(),
            stream_key: String::new(),
            streams: vec![],
            program: None,
            show_stream_picker: false,
            admin_user: "admin".into(),
            admin_password: String::new(),
            admin_password_hash: String::new(),
            viewer_password: None,
            whitelist_enabled: false,
            whitelist: vec![],
            blacklist: vec![],
            trust_proxy_headers: false,
            proxy_protocol: false,
            viewer_log: "viewers.log".into(),
            initial_state: BroadcastState::On,
            https: true,
            tls_cert: None,
            tls_key: None,
            tls_hostnames: vec![],
            offline_image: None,
            logo_image: None,
            show_logo_on_viewer: false,
            footer_text: String::new(),
        }
    }
}

pub fn valid_stream_name(n: &str) -> bool {
    !n.is_empty() && n.len() <= 32 && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

pub fn valid_acl_entry(e: &str) -> bool {
    let e = e.trim();
    e.parse::<IpNet>().is_ok() || e.parse::<IpAddr>().is_ok()
}

/// Parse an ACL entry ("1.2.3.4", "10.0.0.0/8", "2001:db8::/32") into a network.
fn parse_acl_entry(entry: &str) -> Option<IpNet> {
    let e = entry.trim();
    e.parse::<IpNet>()
        .ok()
        .or_else(|| e.parse::<IpAddr>().ok().map(|a| IpNet::from(a.to_canonical())))
}

/// True if blacklisting this entry would block this computer itself. A tunnel or proxy running here brings every
/// viewer in from that address unless it passes on the real one, so blocking it blocks everybody.
pub fn covers_this_computer(entry: &str) -> bool {
    parse_acl_entry(entry)
        .is_some_and(|n| n.contains(&IpAddr::from([127, 0, 0, 1])) || n.contains(&IpAddr::from(std::net::Ipv6Addr::LOCALHOST)))
}

/// Whitelist/blacklist parsed once per change instead of on every request.
#[derive(Default)]
pub struct Acl {
    whitelist_enabled: bool,
    whitelist: Vec<IpNet>,
    blacklist: Vec<IpNet>,
}

impl Acl {
    fn from_config(c: &Config) -> Self {
        let parse = |list: &str, entries: &[String]| -> Vec<IpNet> {
            entries
                .iter()
                .filter_map(|e| {
                    let net = parse_acl_entry(e);
                    if net.is_none() && !e.trim().is_empty() {
                        tracing::warn!("{list} entry '{e}' is not an IP or CIDR and is IGNORED. Fix it in config.toml.");
                    }
                    net
                })
                .collect()
        };
        Self {
            whitelist_enabled: c.whitelist_enabled,
            whitelist: parse("whitelist", &c.whitelist),
            blacklist: parse("blacklist", &c.blacklist),
        }
    }
}

pub fn ct_eq(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

pub struct OfflineImage {
    pub mime: &'static str,
    pub data: Bytes,
    /// Changes on every upload so browsers re-fetch.
    pub version: i64,
}

/// Identify an image by its magic bytes -> (mime type, file extension).
pub fn sniff_image(b: &[u8]) -> Option<(&'static str, &'static str)> {
    if b.starts_with(&[0x89, b'P', b'N', b'G']) {
        Some(("image/png", "png"))
    } else if b.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some(("image/jpeg", "jpg"))
    } else if b.starts_with(b"GIF8") {
        Some(("image/gif", "gif"))
    } else if b.len() > 12 && &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        Some(("image/webp", "webp"))
    } else {
        None
    }
}

/// Secrets (stream keys, viewer passwords) replaced since startup. They no longer work, but someone still using
/// one is not guessing, so they don't count towards a lockout.
#[derive(Default)]
pub struct Retired(Mutex<VecDeque<String>>);

impl Retired {
    pub fn add(&self, secret: String) {
        let mut q = self.0.lock();
        q.push_front(secret);
        q.truncate(20);
    }
    pub fn contains(&self, secret: &str) -> bool {
        self.0.lock().iter().any(|s| ct_eq(s, secret))
    }
}

fn load_offline_image(path: &Option<String>) -> Option<OfflineImage> {
    let data = std::fs::read(path.as_ref()?).ok()?;
    let (mime, _) = sniff_image(&data)?;
    Some(OfflineImage { mime, data: data.into(), version: Utc::now().timestamp_millis() })
}

/// One audio (8) or video (9) packet from OBS, ready to send: every viewer shares the same bytes.
pub struct MediaTag {
    pub kind: u8,
    pub ts: u32,
    /// Payload followed by the FLV "previous tag size" trailer (see `flv_body`).
    pub body: Bytes,
    pub keyframe: bool,
    /// Unique per publish session, so viewers resync when OBS reconnects.
    pub session: u64,
    /// `SeqHeaders::generation` when this arrived, so viewers notice a codec change mid-stream.
    pub generation: u64,
}

#[derive(Default)]
pub struct SeqHeaders {
    pub video: Option<Bytes>,
    pub audio: Option<Bytes>,
    /// Goes up whenever one of the two changes.
    pub generation: u64,
}

impl SeqHeaders {
    /// Some encoders repeat identical headers before every keyframe; only a real change counts.
    fn set(&mut self, kind: u8, data: Bytes) {
        let slot = if kind == 9 { &mut self.video } else { &mut self.audio };
        if slot.as_ref() != Some(&data) {
            *slot = Some(data);
            self.generation += 1;
        }
    }
}

#[derive(Clone, Serialize)]
pub struct PublisherInfo {
    pub ip: String,
    pub since: DateTime<Utc>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<f32>,
    pub encoder_kbps: Option<u32>,
    /// False if OBS sends something other than H.264 (e.g. HEVC/AV1) which browsers can't get via FLV.
    pub video_codec_ok: bool,
}

struct Publisher {
    info: PublisherInfo,
    session: u64,
    /// Notified to disconnect this publisher. Belongs to the publisher, not the stream, so a late kick
    /// can't hit whoever connects next.
    kick: Arc<Notify>,
}

/// Live state of one inbound stream.
pub struct Channel {
    pub name: String,
    pub media_tx: broadcast::Sender<Arc<MediaTag>>,
    pub seq: Mutex<SeqHeaders>,
    publisher: Mutex<Option<Publisher>>,
    session: AtomicU64,
    pub bytes_in: AtomicU64,
    pub last_bytes_in: AtomicU64,
    pub in_kbps: Mutex<f64>,
}

impl Channel {
    pub fn new(name: &str) -> Arc<Self> {
        let (media_tx, _) = broadcast::channel(2048);
        Arc::new(Self {
            name: name.to_string(),
            media_tx,
            seq: Mutex::new(SeqHeaders::default()),
            publisher: Mutex::new(None),
            session: AtomicU64::new(0),
            bytes_in: AtomicU64::new(0),
            last_bytes_in: AtomicU64::new(0),
            in_kbps: Mutex::new(0.0),
        })
    }

    pub fn is_live(&self) -> bool {
        self.publisher.lock().is_some()
    }

    pub fn publisher_info(&self) -> Option<PublisherInfo> {
        self.publisher.lock().as_ref().map(|p| p.info.clone())
    }

    /// Become the publisher of this stream. None if it already has one. Returns the handle that is notified
    /// when the publisher should be disconnected.
    pub fn start_publisher(&self, ip: IpAddr, session: u64) -> Option<Arc<Notify>> {
        let mut publisher = self.publisher.lock();
        if publisher.is_some() {
            return None;
        }
        self.session.store(session, Ordering::Relaxed);
        {
            let mut s = self.seq.lock();
            s.video = None;
            s.audio = None;
            s.generation += 1;
        }
        let kick = Arc::new(Notify::new());
        *publisher = Some(Publisher {
            info: PublisherInfo {
                ip: ip.to_string(),
                since: Utc::now(),
                width: None,
                height: None,
                fps: None,
                encoder_kbps: None,
                video_codec_ok: true,
            },
            session,
            kick: kick.clone(),
        });
        Some(kick)
    }

    pub fn end_publisher(&self, session: u64) {
        let mut p = self.publisher.lock();
        if p.as_ref().is_some_and(|p| p.session == session) {
            *p = None;
        }
    }

    pub fn update_publisher(&self, f: impl FnOnce(&mut PublisherInfo)) {
        if let Some(p) = self.publisher.lock().as_mut() {
            f(&mut p.info);
        }
    }

    /// Disconnect the current publisher, if there is one.
    pub fn kick_publisher(&self) {
        if let Some(p) = self.publisher.lock().as_ref() {
            p.kick.notify_one();
        }
    }

    /// Called for every audio/video packet from OBS.
    pub fn on_media(&self, kind: u8, ts: u32, data: Bytes, forward: bool) {
        if data.is_empty() {
            return;
        }
        let b0 = data[0];
        let mut keyframe = false;
        if kind == 9 {
            if b0 & 0x80 != 0 || b0 & 0x0f != 7 {
                // Enhanced-RTMP (HEVC/AV1) or non-AVC codec: not playable via FLV in browsers.
                self.update_publisher(|p| p.video_codec_ok = false);
                return;
            }
            keyframe = b0 >> 4 == 1;
            if data.len() > 1 && data[1] == 0 {
                self.seq.lock().set(kind, data);
                return;
            }
        } else if kind == 8 && b0 >> 4 == 10 && data.len() > 1 && data[1] == 0 {
            self.seq.lock().set(kind, data);
            return;
        }
        if !forward || self.media_tx.receiver_count() == 0 {
            return;
        }
        let _ = self.media_tx.send(Arc::new(MediaTag {
            kind,
            ts,
            body: flv_body(&data),
            keyframe,
            session: self.session.load(Ordering::Relaxed),
            generation: self.seq.lock().generation,
        }));
    }
}

#[derive(Default, Clone, Serialize)]
pub struct Rates {
    pub in_kbps: f64,
    pub out_kbps: f64,
    pub total_in_bytes: u64,
    pub total_out_bytes: u64,
    pub peak_viewers: usize,
    /// Whole-machine CPU %.
    pub cpu_total: f64,
    /// This server's CPU % (of the whole machine, all cores).
    pub cpu_process: f64,
    pub cores: usize,
    pub mem_process_bytes: u64,
    pub mem_used_bytes: u64,
    pub mem_total_bytes: u64,
    pub cpu_history: VecDeque<f64>,
    pub cpu_process_history: VecDeque<f64>,
    pub in_history: VecDeque<f64>,
    pub out_history: VecDeque<f64>,
    pub viewer_history: VecDeque<usize>,
}

pub struct Viewer {
    pub ip: IpAddr,
    pub since: DateTime<Utc>,
    pub user_agent: String,
    pub bytes: Arc<AtomicU64>,
    pub kick: Arc<Notify>,
    /// Stream currently being sent to this viewer.
    pub stream: String,
    /// True if the viewer follows the program feed (switches when the admin switches).
    pub follows_program: bool,
}

#[derive(Clone, Serialize)]
pub struct LogEntry {
    pub time: DateTime<Local>, // host time zone, e.g. 2026-11-03T19:17:05.123-06:00
    pub event: String,
    pub ip: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_agent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_secs: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

pub struct AppState {
    pub config_path: PathBuf,
    pub cfg: RwLock<Config>,
    pub status_tx: watch::Sender<BroadcastState>,
    pub channels: RwLock<HashMap<String, Arc<Channel>>>,
    /// Bumped whenever the program, published flags or stream list change; viewers re-route.
    pub routing_tx: watch::Sender<u64>,
    next_session: AtomicU64,
    pub bytes_in: AtomicU64,
    pub bytes_out: AtomicU64,
    pub rates: Mutex<Rates>,
    pub viewers: Mutex<HashMap<u64, Viewer>>,
    next_viewer_id: AtomicU64,
    pub recent_log: Mutex<VecDeque<LogEntry>>,
    log_file: Mutex<LogFile>,
    /// Held while writing config.toml, so two saves at once can't mix.
    save_lock: Mutex<()>,
    acl: RwLock<Acl>,
    /// Last time a "denied" line was logged per IP (so a blocked client retrying can't flood the log).
    deny_logged: Mutex<HashMap<IpAddr, Instant>>,
    /// Bumped when the viewer listener is rebound; open streams end.
    pub viewer_epoch: watch::Sender<u64>,
    /// Bumped when every admin session is ended (e.g. the admin password changed); open admin
    /// previews end, so a preview started with the old password can't keep playing.
    pub admin_epoch: watch::Sender<u64>,
    pub viewer_server: Mutex<Option<JoinHandle<()>>>,
    pub rtmp_server: Mutex<Option<JoinHandle<()>>>,
    pub tls: Option<Arc<rustls::ServerConfig>>,
    pub auth: crate::auth::Auth,
    /// Lockout after repeated wrong viewer passwords.
    pub viewer_limiter: crate::auth::Auth,
    /// Lockout after repeated wrong RTMP stream keys.
    pub publish_limiter: crate::auth::Auth,
    pub retired_keys: Retired,
    pub retired_viewer_passwords: Retired,
    pub offline: RwLock<Option<OfflineImage>>,
    pub logo: RwLock<Option<OfflineImage>>,
}

impl AppState {
    pub fn new(
        config_path: PathBuf,
        cfg: Config,
        tls: Option<Arc<rustls::ServerConfig>>,
    ) -> Arc<Self> {
        let offline = load_offline_image(&cfg.offline_image);
        let logo = load_offline_image(&cfg.logo_image);
        let (status_tx, _) = watch::channel(cfg.initial_state);
        let (viewer_epoch, _) = watch::channel(0u64);
        let (admin_epoch, _) = watch::channel(0u64);
        let (routing_tx, _) = watch::channel(0u64);
        let channels = cfg
            .streams
            .iter()
            .map(|s| (s.name.clone(), Channel::new(&s.name)))
            .collect();
        let log_file = LogFile::open(&cfg.viewer_log);
        let acl = Acl::from_config(&cfg);
        Arc::new(Self {
            config_path,
            cfg: RwLock::new(cfg),
            status_tx,
            channels: RwLock::new(channels),
            routing_tx,
            next_session: AtomicU64::new(1),
            bytes_in: AtomicU64::new(0),
            bytes_out: AtomicU64::new(0),
            rates: Mutex::new(Rates::default()),
            viewers: Mutex::new(HashMap::new()),
            next_viewer_id: AtomicU64::new(1),
            recent_log: Mutex::new(VecDeque::new()),
            log_file: Mutex::new(log_file),
            save_lock: Mutex::new(()),
            acl: RwLock::new(acl),
            deny_logged: Mutex::new(HashMap::new()),
            viewer_epoch,
            admin_epoch,
            viewer_server: Mutex::new(None),
            rtmp_server: Mutex::new(None),
            tls,
            auth: Default::default(),
            viewer_limiter: Default::default(),
            publish_limiter: Default::default(),
            retired_keys: Default::default(),
            retired_viewer_passwords: Default::default(),
            offline: RwLock::new(offline),
            logo: RwLock::new(logo),
        })
    }

    pub fn status(&self) -> BroadcastState {
        *self.status_tx.borrow()
    }

    pub fn set_status(&self, s: BroadcastState) {
        self.status_tx.send_replace(s);
        self.log("state", "-", None, None, None, Some(format!("{s:?}")));
    }

    /// Write config.toml atomically (temp file + rename), so a crash or power loss mid-save
    /// can't leave a half-written config behind.
    pub fn save_config(&self) -> anyhow::Result<()> {
        let _saving = self.save_lock.lock();
        let text = toml::to_string_pretty(&*self.cfg.read())?;
        write_atomic(&self.config_path, text.as_bytes())?;
        Ok(())
    }

    pub fn bump_routing(&self) {
        self.routing_tx.send_modify(|v| *v += 1);
    }

    pub fn new_session_id(&self) -> u64 {
        self.next_session.fetch_add(1, Ordering::Relaxed)
    }

    pub fn channel(&self, name: &str) -> Option<Arc<Channel>> {
        self.channels.read().get(name).cloned()
    }

    /// Stream name for a publish key.
    pub fn stream_for_key(&self, key: &str) -> Option<String> {
        self.cfg.read().streams.iter().find(|s| ct_eq(&s.key, key)).map(|s| s.name.clone())
    }

    pub fn is_published(&self, name: &str) -> bool {
        self.cfg.read().streams.iter().any(|s| s.name == name && s.published)
    }

    /// Names of published streams, in configured order.
    pub fn published_streams(&self) -> Vec<String> {
        self.cfg.read().streams.iter().filter(|s| s.published).map(|s| s.name.clone()).collect()
    }

    /// True when viewers may pick individual streams (admin switch on + 2 or more published).
    pub fn picker_enabled(&self) -> bool {
        let c = self.cfg.read();
        c.show_stream_picker && c.streams.iter().filter(|s| s.published).count() >= 2
    }

    /// May a viewer request this specific stream (picker or ?stream= link)?
    pub fn viewer_may_pick(&self, name: &str) -> bool {
        self.picker_enabled() && self.is_published(name)
    }

    /// The stream on the main feed: the admin's program choice (published or not) if it still
    /// exists, else the first published live stream, else the first published stream.
    pub fn effective_program(&self) -> Option<String> {
        let (program, all) = {
            let c = self.cfg.read();
            (c.program.clone(), c.streams.iter().map(|s| s.name.clone()).collect::<Vec<_>>())
        };
        if let Some(p) = program.filter(|p| all.contains(p)) {
            return Some(p);
        }
        let published = self.published_streams();
        published
            .iter()
            .find(|n| self.channel(n).is_some_and(|c| c.is_live()))
            .or(published.first())
            .cloned()
    }

    pub fn is_blacklisted(&self, ip: IpAddr) -> bool {
        self.acl.read().blacklist.iter().any(|n| n.contains(&ip))
    }

    pub fn ip_allowed(&self, ip: IpAddr) -> bool {
        let a = self.acl.read();
        if a.blacklist.iter().any(|n| n.contains(&ip)) {
            return false;
        }
        !a.whitelist_enabled || a.whitelist.iter().any(|n| n.contains(&ip))
    }

    /// Re-read the whitelist/blacklist from the config, then disconnect live viewers and publishers it no
    /// longer allows.
    /// Call after any change to the lists.
    pub fn enforce_acl(&self) {
        let acl = Acl::from_config(&self.cfg.read());
        *self.acl.write() = acl;
        let viewers = self.viewers.lock();
        for v in viewers.values() {
            if !self.ip_allowed(v.ip) {
                v.kick.notify_one();
            }
        }
        drop(viewers);
        for ch in self.channels.read().values() {
            let ip = ch.publisher_info().and_then(|p| p.ip.parse::<IpAddr>().ok());
            if ip.is_some_and(|ip| self.is_blacklisted(ip)) {
                ch.kick_publisher();
            }
        }
    }

    pub fn add_viewer(
        &self,
        ip: IpAddr,
        ua: String,
        stream: String,
        follows_program: bool,
    ) -> (u64, Arc<AtomicU64>, Arc<Notify>) {
        let id = self.next_viewer_id.fetch_add(1, Ordering::Relaxed);
        let bytes = Arc::new(AtomicU64::new(0));
        let kick = Arc::new(Notify::new());
        self.log("connect", &ip.to_string(), Some(ua.clone()), None, None, Some(format!("stream {stream}")));
        self.viewers.lock().insert(
            id,
            Viewer {
                ip,
                since: Utc::now(),
                user_agent: ua,
                bytes: bytes.clone(),
                kick: kick.clone(),
                stream,
                follows_program,
            },
        );
        (id, bytes, kick)
    }

    pub fn set_viewer_stream(&self, id: u64, stream: &str) {
        if let Some(v) = self.viewers.lock().get_mut(&id) {
            v.stream = stream.to_string();
        }
    }

    pub fn remove_viewer(&self, id: u64) {
        let removed = self.viewers.lock().remove(&id);
        if let Some(v) = removed {
            let dur = (Utc::now() - v.since).num_seconds();
            self.log(
                "disconnect",
                &v.ip.to_string(),
                Some(v.user_agent),
                Some(v.bytes.load(Ordering::Relaxed)),
                Some(dur),
                Some(format!("stream {}", v.stream)),
            );
        }
    }

    /// Viewer counts per stream name.
    pub fn viewers_per_stream(&self) -> HashMap<String, usize> {
        let mut m = HashMap::new();
        for v in self.viewers.lock().values() {
            *m.entry(v.stream.clone()).or_insert(0) += 1;
        }
        m
    }

    /// Log an access denial, at most once a minute per IP.
    pub fn log_denied(&self, ip: IpAddr, user_agent: Option<String>, detail: String) {
        let now = Instant::now();
        {
            let mut m = self.deny_logged.lock();
            if m.get(&ip).is_some_and(|t| now.duration_since(*t) < Duration::from_secs(60)) {
                return;
            }
            if m.len() > 10_000 {
                m.retain(|_, t| now.duration_since(*t) < Duration::from_secs(60));
            }
            m.insert(ip, now);
        }
        self.log("denied", &ip.to_string(), user_agent, None, None, Some(detail));
    }

    /// Empty the in-memory log and the log file.
    pub fn clear_log(&self) -> std::io::Result<()> {
        self.recent_log.lock().clear();
        self.log_file.lock().clear()
    }

    pub fn log(
        &self,
        event: &str,
        ip: &str,
        user_agent: Option<String>,
        bytes: Option<u64>,
        duration_secs: Option<i64>,
        detail: Option<String>,
    ) {
        // Details can hold text sent by strangers (e.g. an RTMP app name): keep it to one short line, so it can't
        // forge log entries.
        let detail = detail.map(|d| d.chars().map(|c| if c.is_control() { ' ' } else { c }).take(300).collect::<String>());
        let e = LogEntry {
            time: Local::now(),
            event: event.into(),
            ip: ip.into(),
            user_agent,
            bytes,
            duration_secs,
            detail,
        };
        if let Ok(line) = serde_json::to_string(&e) {
            self.log_file.lock().write_line(&line);
        }
        tracing::info!("{} {} {}", e.event, e.ip, e.detail.clone().unwrap_or_default());
        let mut r = self.recent_log.lock();
        r.push_front(e);
        r.truncate(500);
    }
}

pub const FLV_HEADER: [u8; 13] = [b'F', b'L', b'V', 1, 0x05, 0, 0, 0, 9, 0, 0, 0, 0];

/// Size of an FLV tag header.
const FLV_TAG_HEADER: usize = 11;

/// The part of an FLV tag that is different for every viewer (each has its own timeline).
/// `body_len` is the length of the matching `flv_body`.
pub fn flv_tag_header(kind: u8, ts: u32, body_len: usize) -> Bytes {
    let len = ((body_len - 4) as u32).to_be_bytes();
    let t = ts.to_be_bytes();
    Bytes::copy_from_slice(&[kind, len[1], len[2], len[3], t[1], t[2], t[3], t[0], 0, 0, 0])
}

/// The part of an FLV tag all viewers share: the RTMP payload plus the PreviousTagSize trailer.
pub fn flv_body(data: &[u8]) -> Bytes {
    let mut v = Vec::with_capacity(data.len() + 4);
    v.extend_from_slice(data);
    v.extend_from_slice(&((FLV_TAG_HEADER + data.len()) as u32).to_be_bytes());
    v.into()
}

/// Write a file via a temporary file + rename (atomic replace on Windows and Unix).
pub fn write_atomic(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    {
        let mut f = File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)
}

/// A log file, renamed to <name>.1 when it passes MAX_LOG_BYTES so it can't fill the disk.
/// Used for viewers.log and, when running as a service, rtmp-relay.log.
pub struct LogFile {
    path: PathBuf,
    file: Option<File>,
    len: u64,
}

const MAX_LOG_BYTES: u64 = 20 * 1024 * 1024;

impl LogFile {
    pub fn open(path: impl Into<PathBuf>) -> Self {
        let mut f = Self { path: path.into(), file: None, len: 0 };
        if let Err(e) = f.reopen() {
            tracing::warn!("cannot open log file {}: {e}", f.path.display());
        }
        f
    }

    pub fn is_open(&self) -> bool {
        self.file.is_some()
    }

    fn reopen(&mut self) -> std::io::Result<()> {
        let f = OpenOptions::new().create(true).append(true).open(&self.path)?;
        self.len = f.metadata()?.len();
        self.file = Some(f);
        Ok(())
    }

    fn old_path(&self) -> PathBuf {
        let mut old = self.path.as_os_str().to_owned();
        old.push(".1");
        old.into()
    }

    fn write_line(&mut self, line: &str) {
        let _ = self.write_all(format!("{line}\n").as_bytes());
    }

    fn rotate(&mut self) {
        self.file = None; // close before renaming (required on Windows)
        let old = self.old_path();
        let _ = std::fs::remove_file(&old);
        let _ = std::fs::rename(&self.path, &old);
        let _ = self.reopen();
        if self.len > MAX_LOG_BYTES {
            self.len = 0; // the rename failed (file in use?): try again after another MAX_LOG_BYTES
        }
    }

    /// Empty the log, including the rotated older part.
    fn clear(&mut self) -> std::io::Result<()> {
        // Windows does not allow truncating a file opened for appending, so close it and create it anew.
        self.file = None;
        let emptied = File::create(&self.path).map(|_| ());
        let _ = std::fs::remove_file(self.old_path());
        self.reopen()?;
        emptied
    }
}

impl Write for LogFile {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.len > MAX_LOG_BYTES {
            self.rotate();
        }
        let Some(f) = self.file.as_mut() else { return Ok(buf.len()) };
        let n = f.write(buf)?;
        self.len += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.file.as_mut().map_or(Ok(()), |f| f.flush())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rtmp-relay-test-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn log_can_be_cleared_and_rotated() {
        let dir = temp_dir("log");
        let path = dir.join("viewers.log");
        let mut log = LogFile::open(&path);
        log.write_line("one");
        log.clear().unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "");
        log.write_line("two");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two\n");
        log.len = MAX_LOG_BYTES + 1;
        log.write_line("three");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "three\n");
        assert_eq!(std::fs::read_to_string(dir.join("viewers.log.1")).unwrap(), "two\n");
        log.clear().unwrap();
        assert!(!dir.join("viewers.log.1").exists());
        drop(log);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn one_publisher_at_a_time() {
        let ch = Channel::new("main");
        let ip: IpAddr = "203.0.113.5".parse().unwrap();
        ch.kick_publisher(); // nobody connected: must not affect the next publisher
        assert!(ch.start_publisher(ip, 1).is_some());
        assert!(ch.start_publisher(ip, 2).is_none());
        ch.end_publisher(2); // not the current publisher
        assert!(ch.is_live());
        ch.end_publisher(1);
        assert!(!ch.is_live());
        assert!(ch.start_publisher(ip, 3).is_some());
    }

    #[test]
    fn repeated_codec_headers_are_not_a_change() {
        let mut s = SeqHeaders::default();
        s.set(9, Bytes::from_static(b"a"));
        s.set(9, Bytes::from_static(b"a"));
        assert_eq!(s.generation, 1);
        s.set(9, Bytes::from_static(b"b"));
        s.set(8, Bytes::from_static(b"a"));
        assert_eq!(s.generation, 3);
    }

    #[test]
    fn flv_tag_layout() {
        let body = flv_body(b"abc");
        assert_eq!(&body[..], b"abc\x00\x00\x00\x0e");
        let h = flv_tag_header(9, 0x0102_0304, body.len());
        assert_eq!(&h[..], [9, 0, 0, 3, 2, 3, 4, 1, 0, 0, 0]);
    }

    #[test]
    fn config_from_older_versions_loads() {
        let c: Config = toml::from_str(
            "rtmp_bind = \"0.0.0.0:1935\"\nstream_key = \"abc\"\n[[streams]]\nname = \"main\"\nkey = \"k\"\n",
        )
        .unwrap();
        assert!(c.streams[0].published); // older files without the setting stay published
        assert!(!c.show_stream_picker);
        let again: Config = toml::from_str(&toml::to_string_pretty(&c).unwrap()).unwrap();
        assert_eq!(again.streams[0].key, "k");
    }
}
