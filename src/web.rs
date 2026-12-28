//! HTTP: public viewer server (page + HTTP-FLV streams) and password-protected admin API/panel.

use std::{
    collections::HashMap,
    convert::Infallible,
    net::{IpAddr, SocketAddr},
    pin::Pin,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    task::{Context, Poll},
    time::Duration,
};

use axum::{
    body::Body,
    extract::{ConnectInfo, DefaultBodyLimit, Path, Query, Request, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use bytes::Bytes;
use parking_lot::RwLock;
use rand::{distr::Alphanumeric, Rng};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::{broadcast, mpsc, Notify, Semaphore};
use tokio_stream::Stream;

use crate::{limits::ip_key, state::*};

type St = State<Arc<AppState>>;

const VIEWER_HTML: &str = include_str!("../static/index.html");
const ADMIN_HTML: &str = include_str!("../static/admin.html");
const LOGIN_HTML: &str = include_str!("../static/login.html");
/// Browser video player: mpegts.js 1.8.0, the unmodified dist/mpegts.js of the npm package.
const PLAYER_JS: &[u8] = include_bytes!("../static/player/mpegts.min.js");

async fn player_js() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        PLAYER_JS,
    )
        .into_response()
}

// ---------- helpers ----------

fn basic_creds(h: &HeaderMap) -> Option<(String, String)> {
    let v = h.get(header::AUTHORIZATION)?.to_str().ok()?;
    let b = v.strip_prefix("Basic ").or_else(|| v.strip_prefix("basic "))?;
    let d = String::from_utf8(B64.decode(b.trim()).ok()?).ok()?;
    let (u, p) = d.split_once(':')?;
    Some((u.to_string(), p.to_string()))
}

fn unauthorized(realm: &str) -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, format!("Basic realm=\"{realm}\", charset=\"UTF-8\""))],
        "Authentication required",
    )
        .into_response()
}

fn user_agent(h: &HeaderMap) -> String {
    h.get(header::USER_AGENT).and_then(|v| v.to_str().ok()).unwrap_or("").chars().take(200).collect()
}

/// The viewer's IP. Normally the TCP peer address. With `trust_proxy_headers`, the
/// X-Forwarded-For header is used instead, taking the LAST entry: that is the one appended
/// by your own proxy, so a client can't spoof it by sending a fake header of its own.
fn client_ip(st: &AppState, addr: SocketAddr, h: &HeaderMap) -> IpAddr {
    if st.cfg.read().trust_proxy_headers {
        if let Some(ip) = h
            .get_all("x-forwarded-for")
            .iter()
            .next_back()
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.rsplit(',').next())
            .and_then(|s| s.trim().parse::<IpAddr>().ok())
        {
            return ip.to_canonical();
        }
    }
    addr.ip().to_canonical()
}

fn viewer_guard(st: &AppState, ip: IpAddr, h: &HeaderMap, path: &str) -> Result<(), Response> {
    use crate::auth::Check;
    if !st.ip_allowed(ip) {
        st.log_denied(ip, Some(user_agent(h)), format!("ACL {path}"));
        return Err((StatusCode::FORBIDDEN, "Access denied").into_response());
    }
    let pw = st.cfg.read().viewer_password.clone().filter(|p| !p.is_empty());
    if let Some(pw) = pw {
        if let Some(secs) = st.viewer_limiter.locked(ip) {
            return Err((StatusCode::TOO_MANY_REQUESTS,
                format!("Too many wrong passwords. Try again in {} min.", secs.div_ceil(60))).into_response());
        }
        match basic_creds(h) {
            Some((_, p)) if ct_eq(&p, &pw) => {
                st.viewer_limiter.attempt(ip, true);
            }
            // The browser is still sending the password from before the admin changed it: ask for the new one.
            Some((_, p)) if st.retired_viewer_passwords.contains(&p) => return Err(unauthorized("Live stream")),
            Some(_) => {
                // Wrong password: count it (5 within 15 min locks the IP out for 15 min).
                if let Check::LockedOut { secs } = st.viewer_limiter.attempt(ip, false) {
                    st.log("viewer_lockout", &ip.to_string(), Some(user_agent(h)), None, None,
                        Some(format!("wrong viewer password, locked for {} min", secs / 60)));
                }
                return Err(unauthorized("Live stream"));
            }
            None => return Err(unauthorized("Live stream")),
        }
    }
    Ok(())
}

/// Pages may only load things from this server, so injected markup couldn't send data anywhere else.
/// Inline scripts are part of the pages; blob: is how the player feeds the video element.
macro_rules! csp {
    ($extra:literal) => {
        HeaderValue::from_static(concat!(
            "default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; ",
            "img-src 'self' blob: data:; media-src 'self' blob:; object-src 'none'; base-uri 'none'; form-action 'self'",
            $extra
        ))
    };
}

/// Headers for every viewer response. The viewer page may be embedded in other sites (iframe).
async fn viewer_headers(req: Request, next: Next) -> Response {
    let mut res = next.run(req).await;
    let h = res.headers_mut();
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    h.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    h.insert(header::CONTENT_SECURITY_POLICY, csp!(""));
    res
}

/// Headers for every admin response: no framing (clickjacking), no MIME sniffing, no referrer,
/// and nothing cached except the player script.
async fn admin_headers(req: Request, next: Next) -> Response {
    let cacheable = req.uri().path() == "/mpegts.min.js";
    let mut res = next.run(req).await;
    let h = res.headers_mut();
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    h.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(header::CONTENT_SECURITY_POLICY, csp!("; frame-ancestors 'none'"));
    if !cacheable {
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    res
}

fn bad(msg: impl Into<String>) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({ "error": msg.into() }))).into_response()
}

fn ok() -> Response {
    Json(json!({ "ok": true })).into_response()
}

/// Write config.toml after a change, and say so if that failed (the change would be lost at the next restart).
fn saved(st: &AppState) -> Response {
    match st.save_config() {
        Ok(()) => ok(),
        Err(e) => bad(format!("Applied, but config.toml could not be saved: {e}")),
    }
}

fn random_key() -> String {
    rand::rng().sample_iter(&Alphanumeric).take(24).map(char::from).collect()
}

/// What the pump hands to a viewer's response: an FLV tag header and its shared body.
type Chunk = (Bytes, Bytes);

/// Response body for a viewer. Ends at once when `stop` is set, without sending what is still queued.
struct FlvBody {
    rx: mpsc::Receiver<Chunk>,
    body: Option<Bytes>,
    stop: Arc<AtomicBool>,
}

impl Stream for FlvBody {
    type Item = Result<Bytes, Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.stop.load(Ordering::Relaxed) {
            return Poll::Ready(None);
        }
        if let Some(b) = self.body.take() {
            return Poll::Ready(Some(Ok(b)));
        }
        self.rx.poll_recv(cx).map(|chunk| {
            let (head, body) = chunk?;
            self.body = (!body.is_empty()).then_some(body);
            Some(Ok(head))
        })
    }
}

fn flv_response(rx: mpsc::Receiver<Chunk>, stop: Arc<AtomicBool>) -> Response {
    Response::builder()
        .header(header::CONTENT_TYPE, "video/x-flv")
        .header(header::CACHE_CONTROL, "no-cache, no-store")
        .header("X-Accel-Buffering", "no")
        .body(Body::from_stream(FlvBody { rx, body: None, stop }))
        .unwrap()
}

// ---------- viewer server ----------

pub fn viewer_router(st: Arc<AppState>) -> Router {
    Router::new()
        .route("/", get(viewer_page))
        .route("/live.flv", get(live_flv))
        .route("/status", get(viewer_status))
        .route("/mpegts.min.js", get(player_js))
        .route("/offline-image", get(viewer_offline_image))
        .route("/logo", get(viewer_logo))
        .layer(middleware::from_fn(viewer_headers))
        .with_state(st)
}

async fn viewer_page(State(st): St, ConnectInfo(addr): ConnectInfo<SocketAddr>, h: HeaderMap) -> Response {
    let ip = client_ip(&st, addr, &h);
    if let Err(r) = viewer_guard(&st, ip, &h, "/") {
        return r;
    }
    Html(VIEWER_HTML).into_response()
}

fn image_response(slot: &RwLock<Option<OfflineImage>>) -> Response {
    match slot.read().as_ref() {
        Some(o) => (
            [(header::CONTENT_TYPE, o.mime), (header::CACHE_CONTROL, "no-cache")],
            o.data.clone(),
        )
            .into_response(),
        None => (StatusCode::NOT_FOUND, "No image").into_response(),
    }
}

async fn viewer_offline_image(State(st): St, ConnectInfo(addr): ConnectInfo<SocketAddr>, h: HeaderMap) -> Response {
    let ip = client_ip(&st, addr, &h);
    if let Err(r) = viewer_guard(&st, ip, &h, "/offline-image") {
        return r;
    }
    image_response(&st.offline)
}

async fn viewer_logo(State(st): St, ConnectInfo(addr): ConnectInfo<SocketAddr>, h: HeaderMap) -> Response {
    let ip = client_ip(&st, addr, &h);
    if let Err(r) = viewer_guard(&st, ip, &h, "/logo") {
        return r;
    }
    if !st.cfg.read().show_logo_on_viewer {
        return (StatusCode::NOT_FOUND, "No image").into_response();
    }
    image_response(&st.logo)
}

async fn viewer_status(State(st): St, ConnectInfo(addr): ConnectInfo<SocketAddr>, h: HeaderMap) -> Response {
    let ip = client_ip(&st, addr, &h);
    if let Err(r) = viewer_guard(&st, ip, &h, "/status") {
        return r;
    }
    let per = st.viewers_per_stream();
    let picker = st.picker_enabled();
    // Individual streams are only revealed to viewers when the admin enabled the picker.
    let streams: Vec<Value> = if picker {
        st.published_streams()
            .into_iter()
            .map(|n| {
                let live = st.channel(&n).is_some_and(|c| c.is_live());
                json!({ "name": n, "live": live, "viewers": per.get(&n).copied().unwrap_or(0) })
            })
            .collect()
    } else {
        vec![]
    };
    let program = st.effective_program();
    let program_live = program.as_deref().and_then(|p| st.channel(p)).is_some_and(|c| c.is_live());
    Json(json!({
        "state": st.status(),
        "picker": picker,
        "program": if picker { program.clone() } else { None },
        "program_live": program_live,
        "streams": streams,
        "viewers": st.viewers.lock().len(),
        "offline_image": st.offline.read().as_ref().map(|o| o.version),
        "logo": if st.cfg.read().show_logo_on_viewer { st.logo.read().as_ref().map(|o| o.version) } else { None },
        "footer_text": st.cfg.read().footer_text.clone(),
    }))
    .into_response()
}

#[derive(Deserialize)]
struct StreamQuery {
    stream: Option<String>,
}

/// GET /live.flv            -> follows the program feed (switches when the admin switches)
/// GET /live.flv?stream=cam2 -> a specific published stream
async fn live_flv(
    State(st): St,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Query(q): Query<StreamQuery>,
    h: HeaderMap,
) -> Response {
    let ip = client_ip(&st, addr, &h);
    if let Err(r) = viewer_guard(&st, ip, &h, "/live.flv") {
        return r;
    }
    if st.status() == BroadcastState::Off {
        return (StatusCode::SERVICE_UNAVAILABLE, "Broadcast is off").into_response();
    }
    let requested = q.stream.filter(|s| !s.is_empty());
    let first = match &requested {
        Some(n) if st.viewer_may_pick(n) => n.clone(),
        Some(_) => return (StatusCode::NOT_FOUND, "No such stream").into_response(),
        None => match st.effective_program() {
            Some(n) => n,
            None => return (StatusCode::NOT_FOUND, "No published streams").into_response(),
        },
    };
    {
        let viewers = st.viewers.lock();
        if viewers.len() >= MAX_VIEWERS {
            return (StatusCode::SERVICE_UNAVAILABLE, "Too many viewers").into_response();
        }
        // Local addresses are not limited: a tunnel or proxy brings every viewer in from one.
        if !crate::proxy::is_local(ip) && viewers.values().filter(|v| ip_key(v.ip) == ip_key(ip)).count() >= MAX_VIEWERS_PER_IP {
            return (StatusCode::TOO_MANY_REQUESTS, "Too many streams open from your address").into_response();
        }
    }
    let follows = requested.is_none();
    let (id, ctr, kick) = st.add_viewer(ip, user_agent(&h), first.clone(), follows);
    start_viewer_stream(st, Some(id), ctr, kick, requested, first, false)
}

/// Most viewers at the same time (one HTTP/2 connection can carry several).
const MAX_VIEWERS: usize = 4096;
/// ... and from one internet address (or IPv6 /64 network), so one person can't take every place.
const MAX_VIEWERS_PER_IP: usize = 50;

struct Output {
    st: Arc<AppState>,
    tx: mpsc::Sender<Chunk>,
    ctr: Arc<AtomicU64>,
}

impl Output {
    /// Queue data for the viewer, waiting while its queue is full. False = the viewer is gone.
    async fn push(&self, head: Bytes, body: Bytes) -> bool {
        let n = (head.len() + body.len()) as u64;
        if self.tx.send((head, body)).await.is_err() {
            return false;
        }
        self.ctr.fetch_add(n, Ordering::Relaxed);
        self.st.bytes_out.fetch_add(n, Ordering::Relaxed);
        true
    }

    async fn push_tag(&self, kind: u8, ts: i64, body: &Bytes) -> bool {
        self.push(flv_tag_header(kind, ts as u32, body.len()), body.clone()).await
    }
}

/// Start sending a stream, and return the response that carries it. `id` is None for the admin preview.
fn start_viewer_stream(
    st: Arc<AppState>,
    id: Option<u64>,
    ctr: Arc<AtomicU64>,
    kick: Arc<Notify>,
    requested: Option<String>,
    first: String,
    preview: bool,
) -> Response {
    let (tx, rx) = mpsc::channel::<Chunk>(512);
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    let mut status_rx = st.status_tx.subscribe();
    let mut epoch_rx = st.viewer_epoch.subscribe();
    // An admin preview also ends when every admin session is ended (e.g. the password changed), so a
    // preview started while signed in can't outlive the sign-in. Regular viewers ignore this.
    let mut admin_epoch_rx = st.admin_epoch.subscribe();
    tokio::spawn(async move {
        let out = Output { st: st.clone(), tx, ctr };
        // The reasons to disconnect are watched next to the pump, not inside it: the pump can be stuck waiting
        // for a slow viewer, who must still be kickable.
        tokio::select! {
            _ = pump(&out, id, requested, first, preview) => {}
            _ = kick.notified() => stopped.store(true, Ordering::Relaxed),
            _ = epoch_rx.changed() => stopped.store(true, Ordering::Relaxed),
            _ = admin_epoch_rx.changed(), if preview => stopped.store(true, Ordering::Relaxed),
            _ = status_rx.wait_for(|s| *s == BroadcastState::Off) => stopped.store(true, Ordering::Relaxed),
        }
        if let Some(id) = id {
            st.remove_viewer(id);
        }
    });
    flv_response(rx, stop)
}

/// Which stream this viewer should be on right now. None = disconnect.
fn route(st: &AppState, requested: &Option<String>, preview: bool) -> Option<String> {
    match requested {
        Some(n) if preview => st.channel(n).map(|_| n.clone()),
        Some(n) => st.viewer_may_pick(n).then(|| n.clone()),
        None => st.effective_program(),
    }
}

/// A timestamp this far behind the previous one is a restarted clock (RTMP's wraps after 49 days), not jitter.
const CLOCK_RESTART_MS: i64 = 10_000;

/// Per-viewer pump: waits for a keyframe, sends FLV header + codec config, then live tags.
/// Timestamps are rebased so the viewer's timeline stays continuous across pauses, OBS
/// reconnects and program switches between streams. Returns when the viewer should be disconnected.
async fn pump(out: &Output, id: Option<u64>, requested: Option<String>, first: String, preview: bool) {
    let st = &out.st;
    let mut cur = first;
    let Some(mut ch) = st.channel(&cur) else { return };
    let mut media_rx = ch.media_tx.subscribe();
    let mut status_rx = st.status_tx.subscribe();
    let mut routing_rx = st.routing_tx.subscribe();

    let mut header_sent = false;
    let mut need_key = true;
    let mut seq_gen = u64::MAX;
    let mut session = u64::MAX;
    let mut offset: i64 = 0;
    let mut last_out: i64 = -40;

    loop {
        tokio::select! {
            r = media_rx.recv() => match r {
                Ok(tag) => {
                    if tag.session != session {
                        session = tag.session;
                        need_key = true;
                        seq_gen = u64::MAX;
                    }
                    // New codec settings (e.g. another resolution) or a restarted clock: start over from here.
                    if (tag.keyframe && tag.generation != seq_gen)
                        || (tag.ts as i64 - offset) < last_out - CLOCK_RESTART_MS
                    {
                        need_key = true;
                    }
                    if need_key {
                        if !(tag.kind == 9 && tag.keyframe) { continue; }
                        let (v, a, g) = { let s = ch.seq.lock(); (s.video.clone(), s.audio.clone(), s.generation) };
                        let Some(v) = v else { continue };
                        if !header_sent {
                            let mut hdr = FLV_HEADER;
                            hdr[4] = if a.is_some() { 0x05 } else { 0x01 };
                            if !out.push(Bytes::copy_from_slice(&hdr), Bytes::new()).await { return; }
                            header_sent = true;
                        }
                        let t0 = last_out + 40;
                        offset = tag.ts as i64 - t0;
                        if g != seq_gen {
                            if !out.push_tag(9, t0, &flv_body(&v)).await { return; }
                            if let Some(a) = &a {
                                if !out.push_tag(8, t0, &flv_body(a)).await { return; }
                            }
                            seq_gen = g;
                        }
                        need_key = false;
                    }
                    let ts = (tag.ts as i64 - offset).max(0);
                    last_out = last_out.max(ts);
                    if !out.push_tag(tag.kind, ts, &tag.body).await { return; }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => need_key = true,
                Err(broadcast::error::RecvError::Closed) => return,
            },
            r = routing_rx.changed() => {
                if r.is_err() { return; }
                match route(st, &requested, preview) {
                    None => return,
                    Some(n) if n != cur => {
                        let Some(c) = st.channel(&n) else { return };
                        // Switch streams: resubscribe and resync at the new stream's next keyframe.
                        ch = c;
                        media_rx = ch.media_tx.subscribe();
                        cur = n;
                        need_key = true;
                        seq_gen = u64::MAX;
                        session = u64::MAX;
                        if let Some(id) = id { st.set_viewer_stream(id, &cur); }
                    }
                    _ => {}
                }
            }
            r = status_rx.changed() => {
                if r.is_err() { return; }
                need_key = true; // paused or resumed: continue at the next keyframe
            }
            _ = out.tx.closed() => return,
        }
    }
}

// ---------- admin server ----------

pub fn admin_router(st: Arc<AppState>) -> Router {
    Router::new()
        .route("/", get(|| async { ([(header::CACHE_CONTROL, "no-store")], Html(ADMIN_HTML)) }))
        .route("/login", get(login_page))
        .route("/login-logo", get(login_logo))
        .route("/api/login", post(login).layer(DefaultBodyLimit::max(8 * 1024)))
        .route("/api/logout", post(logout))
        .route("/mpegts.min.js", get(player_js))
        .route("/api/stats", get(stats))
        .route("/api/state", post(set_state))
        .route("/api/settings", post(settings))
        .route("/api/acl", post(set_acl))
        .route("/api/acl/{action}", post(acl_edit))
        .route("/api/kick", post(kick_viewer))
        .route("/api/log", get(recent_log))
        .route("/api/log/download", get(download_log))
        .route("/api/log/clear", post(clear_log))
        .route("/api/streams/add", post(stream_add))
        .route("/api/streams/update", post(stream_update))
        .route("/api/streams/delete", post(stream_delete))
        .route("/api/streams/kick", post(stream_kick))
        .route("/api/program", post(set_program))
        .route("/api/preview.flv", get(preview_flv))
        .route(
            "/api/offline-image",
            get(|State(st): St| async move { image_response(&st.offline) })
                .post(upload_offline_image)
                .delete(delete_offline_image),
        )
        .route(
            "/api/logo",
            get(|State(st): St| async move { image_response(&st.logo) })
                .post(upload_logo)
                .delete(delete_logo),
        )
        .layer(DefaultBodyLimit::max(15 * 1024 * 1024))
        .layer(middleware::from_fn_with_state(st.clone(), admin_auth))
        .layer(middleware::from_fn(admin_headers))
        .with_state(st)
}

/// Every admin route except the sign-in page needs a valid session cookie.
/// Pages redirect to /login; API calls get 401 so the panel can send the user there.
async fn admin_auth(State(st): St, req: Request, next: Next) -> Response {
    // Changes must come from the panel itself. Browsers say where a request comes from; this stops pages on the
    // same host but another port, which SameSite cookies don't.
    if !req.method().is_safe() {
        let site = req.headers().get("sec-fetch-site").map(|v| v.as_bytes());
        if !matches!(site, None | Some(b"same-origin" | b"none")) {
            return (StatusCode::FORBIDDEN, Json(json!({ "error": "request from another site refused" }))).into_response();
        }
    }
    let path = req.uri().path();
    if matches!(path, "/login" | "/api/login" | "/login-logo") {
        // Not signed in yet, so don't wait long for a slowly sent request.
        return tokio::time::timeout(Duration::from_secs(30), next.run(req))
            .await
            .unwrap_or_else(|_| StatusCode::REQUEST_TIMEOUT.into_response());
    }
    let token = crate::auth::token_from_cookie(req.headers().get(header::COOKIE).and_then(|v| v.to_str().ok()));
    if token.as_deref().is_some_and(|t| st.auth.touch(t)) {
        return next.run(req).await;
    }
    if path.starts_with("/api/") {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "signed out", "login": true }))).into_response();
    }
    (StatusCode::SEE_OTHER, [(header::LOCATION, "/login")]).into_response()
}

fn session_cookie(st: &AppState, value: &str, max_age: i64) -> String {
    let secure = if st.tls.is_some() { "; Secure" } else { "" };
    format!("{}={value}; Path=/; HttpOnly; SameSite=Strict; Max-Age={max_age}{secure}", crate::auth::COOKIE)
}

async fn login_page() -> Response {
    ([(header::CACHE_CONTROL, "no-store")], Html(LOGIN_HTML)).into_response()
}

async fn login_logo(State(st): St) -> Response {
    image_response(&st.logo)
}

#[derive(Deserialize)]
struct LoginReq {
    user: String,
    password: String,
}

async fn login(
    State(st): St,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    h: HeaderMap,
    Json(r): Json<LoginReq>,
) -> Response {
    use crate::auth::Check;
    // X-Forwarded-For only counts from a local proxy here: anyone else could use it to dodge the lockout.
    let ip = if crate::proxy::is_local(addr.ip()) { client_ip(&st, addr, &h) } else { addr.ip().to_canonical() };
    let locked = |secs: u64| {
        (StatusCode::TOO_MANY_REQUESTS,
            Json(json!({ "error": format!("Too many failed attempts. Try again in {} min.", secs.div_ceil(60)) })))
            .into_response()
    };
    if let Some(secs) = st.auth.locked(ip) {
        return locked(secs);
    }
    // Checking a password takes real CPU time. Two at a time, so a flood of sign-ins can't slow down the stream.
    static CHECKS: Semaphore = Semaphore::const_new(2);
    let _slot = CHECKS.acquire().await;
    if let Some(secs) = st.auth.locked(ip) {
        return locked(secs);
    }
    let (user_ok, hash) = {
        let c = st.cfg.read();
        (ct_eq(&r.user, &c.admin_user), c.admin_password_hash.clone())
    };
    // Hashing is deliberately slow; run it off the async worker threads.
    let password = r.password.clone();
    let pw_ok = !hash.is_empty()
        && tokio::task::spawn_blocking(move || crate::auth::verify_password(&password, &hash))
            .await
            .unwrap_or(false);
    let ok = user_ok && pw_ok;
    match st.auth.attempt(ip, ok) {
        Check::Ok => {
            let token = st.auth.create_session();
            st.log("admin_login", &ip.to_string(), Some(user_agent(&h)), None, None, None);
            (
                [(header::SET_COOKIE, session_cookie(&st, &token, 12 * 3600))],
                Json(json!({ "ok": true })),
            )
                .into_response()
        }
        Check::Wrong { remaining } => {
            st.log("admin_login_failed", &ip.to_string(), Some(user_agent(&h)), None, None,
                Some(format!("user '{}'", r.user.chars().take(40).collect::<String>())));
            (StatusCode::UNAUTHORIZED,
                Json(json!({ "error": format!("Wrong user name or password. {remaining} attempt(s) left.") })))
                .into_response()
        }
        Check::LockedOut { secs } => {
            st.log("admin_lockout", &ip.to_string(), Some(user_agent(&h)), None, None,
                Some(format!("locked for {} min", secs / 60)));
            locked(secs)
        }
    }
}

async fn logout(State(st): St, h: HeaderMap) -> Response {
    if let Some(t) = crate::auth::token_from_cookie(h.get(header::COOKIE).and_then(|v| v.to_str().ok())) {
        st.auth.end_session(&t);
    }
    ([(header::SET_COOKIE, session_cookie(&st, "", 0))], Json(json!({ "ok": true }))).into_response()
}

async fn stats(State(st): St) -> Json<Value> {
    let viewers: Vec<Value> = {
        let v = st.viewers.lock();
        let mut list: Vec<_> = v
            .iter()
            .map(|(id, v)| {
                json!({
                    "id": id, "ip": v.ip.to_string(), "since": v.since,
                    "user_agent": v.user_agent, "bytes": v.bytes.load(Ordering::Relaxed),
                    "stream": v.stream, "follows_program": v.follows_program,
                })
            })
            .collect();
        list.sort_by_key(|x| x["id"].as_u64());
        list
    };
    let c = st.cfg.read().clone();
    let per: HashMap<String, usize> = st.viewers_per_stream();
    let program = st.effective_program();
    let streams: Vec<Value> = c
        .streams
        .iter()
        .map(|s| {
            let ch = st.channel(&s.name);
            let publisher = ch.as_ref().and_then(|c| c.publisher_info());
            let kbps = ch.as_ref().map(|c| *c.in_kbps.lock()).unwrap_or(0.0);
            json!({
                "name": s.name, "key": s.key, "published": s.published,
                "live": publisher.is_some(), "publisher": publisher, "in_kbps": kbps,
                "viewers": per.get(&s.name).copied().unwrap_or(0),
                "is_program": program.as_deref() == Some(s.name.as_str()),
            })
        })
        .collect();
    let rates = st.rates.lock().clone();
    Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        // Host time zone offset, e.g. "-06:00", and host clock in 24-hour format.
        "host_tz": chrono::Local::now().format("%:z").to_string(),
        "host_time": chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
        "state": st.status(),
        "program": program,
        "streams": streams,
        "rates": rates,
        "viewer_count": viewers.len(),
        "viewers": viewers,
        "offline_image": st.offline.read().as_ref().map(|o| o.version),
        "logo": st.logo.read().as_ref().map(|o| o.version),
        "config": {
            "show_logo_on_viewer": c.show_logo_on_viewer,
            "footer_text": c.footer_text,
            "https": st.tls.is_some(),
            "rtmp_bind": c.rtmp_bind, "viewer_bind": c.viewer_bind, "admin_bind": c.admin_bind,
            "app_name": c.app_name,
            "show_stream_picker": c.show_stream_picker,
            "picker_active": st.picker_enabled(),
            "viewer_password_enabled": c.viewer_password.as_deref().is_some_and(|p| !p.is_empty()),
            // Admin-only endpoint: lets the panel show/copy the viewer password to share it.
            "viewer_password": c.viewer_password.clone().unwrap_or_default(),
            "whitelist_enabled": c.whitelist_enabled, "whitelist": c.whitelist, "blacklist": c.blacklist,
            "trust_proxy_headers": c.trust_proxy_headers, "proxy_protocol": c.proxy_protocol, "initial_state": c.initial_state,
        }
    }))
}

#[derive(Deserialize)]
struct StateReq {
    state: BroadcastState,
}

async fn set_state(State(st): St, Json(r): Json<StateReq>) -> Response {
    st.set_status(r.state);
    Json(json!({ "ok": true, "state": r.state })).into_response()
}

// ----- streams -----

#[derive(Deserialize)]
struct NameReq {
    name: String,
}

async fn stream_add(State(st): St, Json(r): Json<NameReq>) -> Response {
    let name = r.name.trim().to_string();
    if !valid_stream_name(&name) {
        return bad("Name must be 1-32 letters, digits, - or _");
    }
    {
        let mut c = st.cfg.write();
        if c.streams.iter().any(|s| s.name == name) {
            return bad("A stream with that name already exists");
        }
        // New streams stay private until the admin publishes them.
        c.streams.push(StreamDef { name: name.clone(), key: random_key(), published: false });
    }
    st.channels.write().insert(name.clone(), Channel::new(&name));
    let done = saved(&st);
    st.bump_routing();
    st.log("stream_add", "-", None, None, None, Some(name));
    done
}

#[derive(Deserialize)]
struct StreamUpdateReq {
    name: String,
    published: Option<bool>,
    #[serde(default)]
    regenerate_key: bool,
}

async fn stream_update(State(st): St, Json(r): Json<StreamUpdateReq>) -> Response {
    {
        let mut c = st.cfg.write();
        let Some(s) = c.streams.iter_mut().find(|s| s.name == r.name) else {
            return bad("No such stream");
        };
        if let Some(p) = r.published {
            s.published = p;
        }
        if r.regenerate_key {
            st.retired_keys.add(std::mem::replace(&mut s.key, random_key()));
        }
    }
    if r.regenerate_key {
        // Whoever is publishing got in with the old key, which may be why it is being replaced.
        if let Some(ch) = st.channel(&r.name) {
            ch.kick_publisher();
        }
    }
    let done = saved(&st);
    st.bump_routing();
    done
}

async fn stream_delete(State(st): St, Json(r): Json<NameReq>) -> Response {
    {
        let mut c = st.cfg.write();
        let Some(i) = c.streams.iter().position(|s| s.name == r.name) else {
            return bad("No such stream");
        };
        st.retired_keys.add(c.streams.remove(i).key);
        if c.program.as_deref() == Some(r.name.as_str()) {
            c.program = None;
        }
    }
    let removed = st.channels.write().remove(&r.name);
    if let Some(ch) = removed {
        ch.kick_publisher();
    }
    let done = saved(&st);
    st.bump_routing();
    st.log("stream_delete", "-", None, None, None, Some(r.name));
    done
}

async fn stream_kick(State(st): St, Json(r): Json<NameReq>) -> Response {
    match st.channel(&r.name) {
        Some(ch) => {
            ch.kick_publisher();
            ok()
        }
        None => bad("No such stream"),
    }
}

/// Switch the main feed. Does not change whether the stream is published in the picker.
async fn set_program(State(st): St, Json(r): Json<NameReq>) -> Response {
    {
        let mut c = st.cfg.write();
        if !c.streams.iter().any(|s| s.name == r.name) {
            return bad("No such stream");
        }
        c.program = Some(r.name.clone());
    }
    let done = saved(&st);
    st.bump_routing();
    st.log("program", "-", None, None, None, Some(format!("switched to {}", r.name)));
    done
}

/// Admin preview of any stream (published or not). Not counted as a viewer.
async fn preview_flv(State(st): St, Query(q): Query<StreamQuery>) -> Response {
    let Some(name) = q.stream.filter(|n| st.channel(n).is_some()) else {
        return (StatusCode::NOT_FOUND, "No such stream").into_response();
    };
    start_viewer_stream(st, None, Default::default(), Default::default(), Some(name.clone()), name, true)
}

// ----- settings -----

#[derive(Deserialize, Default)]
#[serde(default)]
struct SettingsReq {
    rtmp_bind: Option<String>,
    viewer_bind: Option<String>,
    admin_bind: Option<String>,
    app_name: Option<String>,
    /// "" disables the viewer password.
    viewer_password: Option<String>,
    admin_password: Option<String>,
    trust_proxy_headers: Option<bool>,
    initial_state: Option<BroadcastState>,
    show_stream_picker: Option<bool>,
    show_logo_on_viewer: Option<bool>,
    footer_text: Option<String>,
    proxy_protocol: Option<bool>,
}

/// Check new listening addresses before anything is changed. The admin address only takes effect after a restart,
/// when a mistake would stop the whole server from starting, so that one is tried out here.
async fn check_binds(cur: &Config, r: &SettingsReq) -> Result<(), String> {
    let mut addrs = vec![];
    for (what, old, new) in [
        ("Viewer", &cur.viewer_bind, &r.viewer_bind),
        ("RTMP", &cur.rtmp_bind, &r.rtmp_bind),
        ("Admin", &cur.admin_bind, &r.admin_bind),
    ] {
        let changed = new.as_ref().filter(|n| *n != old);
        match (changed.unwrap_or(old).parse::<SocketAddr>(), changed) {
            (Ok(a), _) => addrs.push((what, a, changed.is_some())),
            (Err(_), Some(n)) => return Err(format!("{what} address: '{n}' is not ip:port, e.g. 0.0.0.0:8090")),
            (Err(_), None) => {}
        }
    }
    for (i, (what, a, changed)) in addrs.iter().enumerate() {
        for (other, b, other_changed) in &addrs[i + 1..] {
            if (*changed || *other_changed) && a.port() == b.port() {
                return Err(format!("{what} and {other} can't both use port {}", a.port()));
            }
        }
    }
    if let Some((_, a, true)) = addrs.iter().find(|x| x.0 == "Admin") {
        // Same port, other address: the port is in use by this panel, so only try the address.
        let same_port = cur.admin_bind.parse::<SocketAddr>().is_ok_and(|c| c.port() == a.port());
        let probe = SocketAddr::new(a.ip(), if same_port { 0 } else { a.port() });
        if let Err(e) = tokio::net::TcpListener::bind(probe).await {
            return Err(format!("Admin address {a} can't be used on this computer: {e}"));
        }
    }
    Ok(())
}

async fn settings(State(st): St, Json(r): Json<SettingsReq>) -> Response {
    let mut notes = vec![];
    let cur = st.cfg.read().clone();
    if let Err(e) = check_binds(&cur, &r).await {
        return bad(e);
    }
    let app_name = r.app_name.as_deref().map(str::trim).filter(|v| !v.is_empty()).map(str::to_string);
    if app_name.as_ref().is_some_and(|a| a.len() > 64 || a.chars().any(|c| c.is_whitespace() || c.is_control())) {
        return bad("The RTMP app name can't contain spaces (64 characters at most)");
    }
    let mut new_admin_hash = match r.admin_password.clone() {
        Some(p) if p.len() < 8 => return bad("Admin password must be at least 8 characters"),
        Some(p) => tokio::task::spawn_blocking(move || crate::auth::hash_password(&p)).await.ok(),
        None => None,
    };

    if let Some(b) = r.viewer_bind.filter(|b| *b != cur.viewer_bind) {
        if let Err(e) = crate::start_viewer(st.clone(), &b).await {
            return bad(format!("viewer bind {b}: {e}"));
        }
        st.cfg.write().viewer_bind = b;
        notes.push("viewer server rebound");
    }
    if let Some(b) = r.rtmp_bind.filter(|b| *b != cur.rtmp_bind) {
        if let Err(e) = crate::start_rtmp(st.clone(), &b).await {
            let _ = st.save_config(); // keep a viewer address that was just changed
            return bad(format!("rtmp bind {b}: {e}"));
        }
        st.cfg.write().rtmp_bind = b;
        notes.push("rtmp listener rebound");
    }
    if let Some(b) = r.admin_bind.filter(|b| *b != cur.admin_bind) {
        st.cfg.write().admin_bind = b;
        notes.push("admin bind saved; takes effect after restart");
    }
    let mut password_added = false;
    {
        let mut c = st.cfg.write();
        if let Some(v) = app_name { c.app_name = v; }
        if let Some(v) = r.viewer_password {
            let new = Some(v).filter(|v| !v.is_empty());
            if new != c.viewer_password {
                password_added = new.is_some();
                if let Some(old) = std::mem::replace(&mut c.viewer_password, new) {
                    st.retired_viewer_passwords.add(old);
                }
            }
        }
        if let Some(v) = new_admin_hash.take() {
            c.admin_password_hash = v;
            c.admin_password.clear();
            st.auth.end_all(); // everyone (including this browser) must sign in with the new password
            st.admin_epoch.send_modify(|e| *e += 1); // and any open admin preview ends
        }
        if let Some(v) = r.trust_proxy_headers { c.trust_proxy_headers = v; }
        if let Some(v) = r.initial_state { c.initial_state = v; }
        if let Some(v) = r.show_stream_picker { c.show_stream_picker = v; }
        if let Some(v) = r.show_logo_on_viewer { c.show_logo_on_viewer = v; }
        if let Some(v) = r.proxy_protocol { c.proxy_protocol = v; }
        if let Some(v) = r.footer_text { c.footer_text = v.trim().chars().take(300).collect(); }
    }
    if password_added {
        st.viewer_epoch.send_modify(|e| *e += 1); // current viewers must enter the new password
    }
    if r.show_stream_picker.is_some() {
        st.bump_routing(); // viewers on individual streams return to the main feed if the picker was hidden
    }
    if let Err(e) = st.save_config() {
        return bad(format!("applied but could not save config: {e}"));
    }
    Json(json!({ "ok": true, "notes": notes })).into_response()
}

// ----- access control -----

#[derive(Deserialize)]
struct AclReq {
    whitelist_enabled: bool,
    whitelist: Vec<String>,
    blacklist: Vec<String>,
}

const BLOCKS_THIS_COMPUTER: &str = "Not blocked: that is this computer's own address. If viewers come through a tunnel, \
turn on Accept PROXY protocol (Settings menu) to see and block their real addresses.";

fn clean_list(v: Vec<String>) -> Result<Vec<String>, String> {
    let mut out = vec![];
    for e in v.into_iter().map(|e| e.trim().to_string()).filter(|e| !e.is_empty()) {
        if !valid_acl_entry(&e) {
            return Err(format!("not an IP or CIDR: {e}"));
        }
        if !out.contains(&e) {
            out.push(e);
        }
    }
    Ok(out)
}

async fn set_acl(State(st): St, Json(r): Json<AclReq>) -> Response {
    let (wl, bl) = match (clean_list(r.whitelist), clean_list(r.blacklist)) {
        (Ok(w), Ok(b)) => (w, b),
        (Err(e), _) | (_, Err(e)) => return bad(e),
    };
    if bl.iter().any(|e| covers_this_computer(e)) {
        return bad(BLOCKS_THIS_COMPUTER);
    }
    {
        let mut c = st.cfg.write();
        c.whitelist_enabled = r.whitelist_enabled;
        c.whitelist = wl;
        c.blacklist = bl;
    }
    st.enforce_acl();
    saved(&st)
}

#[derive(Deserialize)]
struct AclEditReq {
    list: String,
    entry: String,
}

async fn acl_edit(State(st): St, Path(action): Path<String>, Json(r): Json<AclEditReq>) -> Response {
    let entry = r.entry.trim().to_string();
    if !valid_acl_entry(&entry) {
        return bad(format!("not an IP or CIDR: {entry}"));
    }
    // Removing stays possible, to undo an entry made by an earlier version or by hand.
    if action == "add" && r.list == "blacklist" && covers_this_computer(&entry) {
        return bad(BLOCKS_THIS_COMPUTER);
    }
    {
        let mut c = st.cfg.write();
        let list = match r.list.as_str() {
            "whitelist" => &mut c.whitelist,
            "blacklist" => &mut c.blacklist,
            _ => return bad("list must be whitelist or blacklist"),
        };
        match action.as_str() {
            "add" => {
                if !list.contains(&entry) {
                    list.push(entry)
                }
            }
            "remove" => list.retain(|e| *e != entry),
            _ => return bad("action must be add or remove"),
        }
    }
    st.enforce_acl();
    saved(&st)
}

#[derive(Deserialize)]
struct KickReq {
    id: u64,
    #[serde(default)]
    block: bool,
}

async fn kick_viewer(State(st): St, Json(r): Json<KickReq>) -> Response {
    let ip = {
        let v = st.viewers.lock();
        match v.get(&r.id) {
            Some(v) if r.block && covers_this_computer(&v.ip.to_string()) => return bad(BLOCKS_THIS_COMPUTER),
            Some(v) => {
                v.kick.notify_one();
                v.ip
            }
            None => return bad("no such viewer"),
        }
    };
    if r.block {
        {
            let mut c = st.cfg.write();
            let e = ip.to_string();
            if !c.blacklist.contains(&e) {
                c.blacklist.push(e);
            }
        }
        st.enforce_acl();
    }
    let done = if r.block { saved(&st) } else { ok() };
    st.log("kick", &ip.to_string(), None, None, None, Some(if r.block { "and blacklisted".into() } else { String::new() }));
    done
}

// ----- log + offline image -----

async fn recent_log(State(st): St) -> Json<Value> {
    Json(json!(st.recent_log.lock().iter().take(200).cloned().collect::<Vec<_>>()))
}

async fn clear_log(State(st): St) -> Response {
    if let Err(e) = st.clear_log() {
        return bad(format!("could not clear log file: {e}"));
    }
    st.log("log_cleared", "-", None, None, None, None);
    ok()
}

/// The two uploadable images.
#[derive(Clone, Copy)]
enum Img {
    Offline,
    Logo,
}

impl Img {
    fn slot(self, st: &AppState) -> &RwLock<Option<OfflineImage>> {
        match self {
            Img::Offline => &st.offline,
            Img::Logo => &st.logo,
        }
    }
    fn cfg_path(self, c: &mut Config) -> &mut Option<String> {
        match self {
            Img::Offline => &mut c.offline_image,
            Img::Logo => &mut c.logo_image,
        }
    }
    fn file_stem(self) -> &'static str {
        match self {
            Img::Offline => "offline-image",
            Img::Logo => "logo",
        }
    }
}

async fn save_image(st: &AppState, which: Img, body: Bytes) -> Response {
    let Some((mime, ext)) = sniff_image(&body) else {
        return bad("Upload a PNG, JPEG, GIF or WebP image");
    };
    let path = format!("{}.{ext}", which.file_stem());
    if let Err(e) = tokio::fs::write(&path, &body).await {
        return bad(format!("could not save image: {e}"));
    }
    *which.slot(st).write() = Some(OfflineImage {
        mime,
        data: body,
        version: chrono::Utc::now().timestamp_millis(),
    });
    let old = which.cfg_path(&mut st.cfg.write()).replace(path.clone());
    if let Some(old) = old.filter(|o| *o != path) {
        let _ = tokio::fs::remove_file(old).await;
    }
    let done = saved(st);
    st.log("image", "-", None, None, None, Some(format!("{} uploaded", which.file_stem())));
    done
}

async fn remove_image(st: &AppState, which: Img) -> Response {
    let old = which.cfg_path(&mut st.cfg.write()).take();
    if let Some(old) = old {
        let _ = tokio::fs::remove_file(old).await;
    }
    *which.slot(st).write() = None;
    saved(st)
}

async fn upload_offline_image(State(st): St, body: Bytes) -> Response {
    save_image(&st, Img::Offline, body).await
}
async fn delete_offline_image(State(st): St) -> Response {
    remove_image(&st, Img::Offline).await
}
async fn upload_logo(State(st): St, body: Bytes) -> Response {
    save_image(&st, Img::Logo, body).await
}
async fn delete_logo(State(st): St) -> Response {
    remove_image(&st, Img::Logo).await
}

async fn download_log(State(st): St) -> Response {
    let path = st.cfg.read().viewer_log.clone();
    match tokio::fs::read(&path).await {
        Ok(b) => (
            [
                (header::CONTENT_TYPE, "application/x-ndjson".to_string()),
                (header::CONTENT_DISPOSITION, "attachment; filename=\"viewers.log\"".to_string()),
            ],
            b,
        )
            .into_response(),
        Err(e) => bad(format!("cannot read log: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Method;
    use tower::ServiceExt;

    fn state(cfg: Config) -> Arc<AppState> {
        let dir = std::env::temp_dir().join(format!("rtmp-relay-test-{}-{}", std::process::id(), random_key()));
        std::fs::create_dir_all(&dir).unwrap();
        let stream = |name: &str| StreamDef { name: name.into(), key: format!("key-{name}"), published: false };
        let cfg = Config {
            viewer_log: dir.join("viewers.log").to_string_lossy().into_owned(),
            streams: vec![stream("main"), stream("cam2")],
            program: Some("main".into()),
            admin_password_hash: crate::auth::hash_password("test-password"),
            ..cfg
        };
        AppState::new(dir.join("config.toml"), cfg, None)
    }

    struct Reply {
        status: u16,
        cookie: Option<String>,
        json: Value,
    }

    async fn send(app: Router, from: &str, method: Method, path: &str, headers: &[(&str, &str)], body: Value) -> Reply {
        let mut req = Request::builder().method(method).uri(path).header("content-type", "application/json");
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let mut req = req.body(Body::from(body.to_string())).unwrap();
        req.extensions_mut().insert(ConnectInfo(SocketAddr::new(from.parse().unwrap(), 5000)));
        let res = app.oneshot(req).await.unwrap();
        let status = res.status().as_u16();
        let cookie = res.headers().get("set-cookie").map(|c| c.to_str().unwrap().split(';').next().unwrap().to_string());
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
        Reply { status, cookie, json: serde_json::from_slice(&bytes).unwrap_or(Value::Null) }
    }

    async fn login(st: &Arc<AppState>, from: &str, headers: &[(&str, &str)], password: &str) -> Reply {
        let body = json!({ "user": "admin", "password": password });
        send(admin_router(st.clone()), from, Method::POST, "/api/login", headers, body).await
    }

    async fn admin(st: &Arc<AppState>, cookie: &str, path: &str, body: Value) -> Reply {
        send(admin_router(st.clone()), "203.0.113.1", Method::POST, path, &[("cookie", cookie)], body).await
    }

    #[tokio::test]
    async fn admin_needs_a_session() {
        let st = state(Config::default());
        for path in ["/api/stats", "/api/log", "/api/log/download", "/api/preview.flv?stream=main", "/api/logo"] {
            let r = send(admin_router(st.clone()), "203.0.113.1", Method::GET, path, &[], Value::Null).await;
            assert_eq!(r.status, 401, "{path}");
        }
        assert_eq!(login(&st, "203.0.113.1", &[], "nope").await.status, 401);
        let cookie = login(&st, "203.0.113.1", &[], "test-password").await.cookie.unwrap();
        let app = admin_router(st.clone());
        assert_eq!(send(app, "203.0.113.1", Method::GET, "/api/stats", &[("cookie", &cookie)], Value::Null).await.status, 200);
        // Same cookie, but the request comes from another site or port.
        let headers = [("cookie", cookie.as_str()), ("sec-fetch-site", "same-site")];
        let app = admin_router(st.clone());
        let r = send(app, "203.0.113.1", Method::POST, "/api/state", &headers, json!({ "state": "off" })).await;
        assert_eq!(r.status, 403);
        assert_eq!(st.status(), BroadcastState::On);
    }

    #[tokio::test]
    async fn sign_in_lockout_cannot_be_dodged_with_a_header() {
        let st = state(Config { trust_proxy_headers: true, ..Default::default() });
        for i in 0..5 {
            let fake = format!("198.51.100.{i}");
            login(&st, "203.0.113.1", &[("x-forwarded-for", &fake)], "nope").await;
        }
        let r = login(&st, "203.0.113.1", &[("x-forwarded-for", "198.51.100.99")], "test-password").await;
        assert_eq!(r.status, 429);
        assert_eq!(login(&st, "203.0.113.2", &[], "test-password").await.status, 200);
    }

    #[tokio::test]
    async fn new_streams_are_private_and_take_does_not_publish() {
        let st = state(Config::default());
        let cookie = login(&st, "203.0.113.1", &[], "test-password").await.cookie.unwrap();
        assert_eq!(admin(&st, &cookie, "/api/streams/add", json!({ "name": "cam3" })).await.status, 200);
        assert!(!st.is_published("cam3"));
        assert_eq!(admin(&st, &cookie, "/api/program", json!({ "name": "cam3" })).await.status, 200);
        assert!(!st.is_published("cam3"));
        let r = send(viewer_router(st.clone()), "203.0.113.9", Method::GET, "/status", &[], Value::Null).await;
        assert_eq!(r.json["streams"], json!([]));
        assert!(!r.json.to_string().contains("cam3"));
    }

    #[tokio::test]
    async fn replacing_a_key_disconnects_the_publisher() {
        let st = state(Config::default());
        let cookie = login(&st, "203.0.113.1", &[], "test-password").await.cookie.unwrap();
        let kick = st.channel("main").unwrap().start_publisher("203.0.113.7".parse().unwrap(), 1).unwrap();
        admin(&st, &cookie, "/api/streams/update", json!({ "name": "main", "regenerate_key": true })).await;
        tokio::time::timeout(Duration::from_secs(1), kick.notified()).await.expect("publisher kicked");
        assert!(st.stream_for_key("key-main").is_none());
        assert!(st.retired_keys.contains("key-main"));
    }

    #[tokio::test]
    async fn blocking_an_address_disconnects_its_publisher() {
        let st = state(Config::default());
        let cookie = login(&st, "203.0.113.1", &[], "test-password").await.cookie.unwrap();
        let kick = st.channel("main").unwrap().start_publisher("203.0.113.7".parse().unwrap(), 1).unwrap();
        admin(&st, &cookie, "/api/acl/add", json!({ "list": "blacklist", "entry": "203.0.113.7" })).await;
        tokio::time::timeout(Duration::from_secs(1), kick.notified()).await.expect("publisher kicked");
    }

    #[tokio::test]
    async fn old_viewer_password_is_refused_without_a_lockout() {
        let st = state(Config { viewer_password: Some("old".into()), ..Default::default() });
        let cookie = login(&st, "203.0.113.1", &[], "test-password").await.cookie.unwrap();
        admin(&st, &cookie, "/api/settings", json!({ "viewer_password": "new" })).await;
        let status = |pw: &'static str| {
            let auth = format!("Basic {}", B64.encode(format!("x:{pw}")));
            let app = viewer_router(st.clone());
            async move {
                send(app, "203.0.113.9", Method::GET, "/status", &[("authorization", &auth)], Value::Null).await.status
            }
        };
        for _ in 0..10 {
            assert_eq!(status("old").await, 401);
        }
        assert_eq!(status("new").await, 200);
        for _ in 0..5 {
            assert_eq!(status("guess").await, 401);
        }
        assert_eq!(status("new").await, 429);
    }

    #[tokio::test]
    async fn bad_addresses_are_refused_before_anything_changes() {
        let st = state(Config::default());
        let cookie = login(&st, "203.0.113.1", &[], "test-password").await.cookie.unwrap();
        for body in [
            json!({ "admin_bind": "nonsense" }),
            json!({ "admin_bind": "203.0.113.200:8091" }), // not an address of this computer
            json!({ "viewer_bind": "0.0.0.0:1935" }),      // the RTMP port
        ] {
            assert_eq!(admin(&st, &cookie, "/api/settings", body).await.status, 400);
        }
        let c = st.cfg.read();
        assert_eq!((c.admin_bind.as_str(), c.viewer_bind.as_str()), ("0.0.0.0:8091", "0.0.0.0:8090"));
    }

    #[tokio::test]
    async fn one_address_cannot_take_every_viewer_place() {
        let st = state(Config::default());
        let watch = |from: &str| {
            let mut req = Request::builder().uri("/live.flv").body(Body::empty()).unwrap();
            req.extensions_mut().insert(ConnectInfo(SocketAddr::new(from.parse().unwrap(), 5000)));
            viewer_router(st.clone()).oneshot(req)
        };
        for from in ["2001:db8::1", "127.0.0.1"] {
            for _ in 0..MAX_VIEWERS_PER_IP {
                assert_eq!(watch(from).await.unwrap().status(), 200);
            }
        }
        assert_eq!(watch("2001:db8::2").await.unwrap().status(), 429); // same /64 network
        assert_eq!(watch("203.0.113.9").await.unwrap().status(), 200);
        assert_eq!(watch("127.0.0.1").await.unwrap().status(), 200); // tunnels are not limited
    }

    #[tokio::test]
    async fn this_computer_cannot_be_blacklisted() {
        let st = state(Config::default());
        let cookie = login(&st, "203.0.113.1", &[], "test-password").await.cookie.unwrap();
        let (id, _, _) = st.add_viewer("127.0.0.1".parse().unwrap(), String::new(), "main".into(), true);
        assert_eq!(admin(&st, &cookie, "/api/kick", json!({ "id": id, "block": true })).await.status, 400);
        for entry in ["127.0.0.1", "::1", "::ffff:127.0.0.1", "127.0.0.0/8"] {
            let r = admin(&st, &cookie, "/api/acl/add", json!({ "list": "blacklist", "entry": entry })).await;
            assert_eq!(r.status, 400, "{entry}");
        }
        let body = json!({ "whitelist_enabled": false, "whitelist": [], "blacklist": ["127.0.0.1"] });
        assert_eq!(admin(&st, &cookie, "/api/acl", body).await.status, 400);
        assert!(st.cfg.read().blacklist.is_empty());
        // Other LAN addresses can still be blocked, and an old loopback entry can still be removed.
        let add = json!({ "list": "blacklist", "entry": "192.168.1.20" });
        assert_eq!(admin(&st, &cookie, "/api/acl/add", add).await.status, 200);
        let remove = json!({ "list": "blacklist", "entry": "127.0.0.1" });
        assert_eq!(admin(&st, &cookie, "/api/acl/remove", remove).await.status, 200);
    }

    /// A deeply nested AMF0 value (as could arrive in an RTMP command) is rejected with an error
    /// instead of recursing until the stack overflows and the process aborts.
    #[test]
    fn deeply_nested_amf0_is_rejected_not_fatal() {
        use std::io::Cursor;
        let mut bytes = vec![];
        for _ in 0..5000 {
            bytes.push(0x0a); // strict-array marker
            bytes.extend_from_slice(&1u32.to_be_bytes()); // one element: another array
        }
        bytes.push(0x00); // a number...
        bytes.extend_from_slice(&1.0f64.to_be_bytes());
        assert!(rml_amf0::deserialize(&mut Cursor::new(bytes)).is_err());
    }

    /// An admin preview stops streaming once the admin password is changed (which ends every
    /// session), so a preview opened while signed in can't keep playing afterwards.
    #[tokio::test]
    async fn changing_the_admin_password_ends_an_open_preview() {
        let st = state(Config::default());
        let cookie = login(&st, "203.0.113.1", &[], "test-password").await.cookie.unwrap();
        let req = {
            let mut req = Request::builder()
                .method(Method::GET)
                .uri("/api/preview.flv?stream=main")
                .header("cookie", &cookie)
                .body(Body::empty())
                .unwrap();
            req.extensions_mut().insert(ConnectInfo(SocketAddr::new("203.0.113.1".parse().unwrap(), 5000)));
            req
        };
        let res = admin_router(st.clone()).oneshot(req).await.unwrap();
        assert_eq!(res.status(), 200);
        // The preview body stays open while signed in.
        let collect = tokio::spawn(axum::body::to_bytes(res.into_body(), 1 << 20));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!collect.is_finished(), "preview ended before the password changed");
        // Changing the password ends all sessions; the open preview must end too.
        admin(&st, &cookie, "/api/settings", json!({ "admin_password": "a-new-password" })).await;
        let ended = tokio::time::timeout(Duration::from_secs(2), collect).await;
        assert!(ended.is_ok(), "preview kept streaming after the password changed");
    }

    /// Everything a viewer has queued up is dropped, even if it isn't reading, when the broadcast goes off.
    #[tokio::test]
    async fn a_viewer_that_is_not_reading_can_be_disconnected() {
        let st = state(Config::default());
        let (id, ctr, kick) = st.add_viewer("203.0.113.9".parse().unwrap(), String::new(), "main".into(), true);
        let res = start_viewer_stream(st.clone(), Some(id), ctr, kick.clone(), None, "main".into(), false);
        let ch = st.channel("main").unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        ch.on_media(9, 0, Bytes::from_static(&[0x17, 0, 0, 0, 0]), true);
        for i in 0..1500 {
            ch.on_media(9, i * 33, Bytes::from_static(&[0x17, 1, 0, 0, 0, 1]), true);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(st.viewers.lock().len(), 1);
        kick.notify_one();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(st.viewers.lock().len(), 0);
        assert!(axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap().is_empty());
    }
}
