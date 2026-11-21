//! HTTP: public viewer server (page + HTTP-FLV streams) and password-protected admin API/panel.

use std::{
    collections::HashMap,
    convert::Infallible,
    net::{IpAddr, SocketAddr},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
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
use tokio::sync::{broadcast, mpsc, Notify};
use tokio_stream::{wrappers::ReceiverStream, StreamExt};

use crate::state::*;

type St = State<Arc<AppState>>;

const VIEWER_HTML: &str = include_str!("../static/index.html");
const ADMIN_HTML: &str = include_str!("../static/admin.html");
const LOGIN_HTML: &str = include_str!("../static/login.html");
/// Browser video player, embedded at build time by build.rs (empty if it couldn't be fetched).
const PLAYER_JS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/mpegts.min.js"));

async fn player_js() -> Response {
    if PLAYER_JS.is_empty() {
        // Pages then fall back to the CDN copy.
        return (StatusCode::NOT_FOUND, "player not embedded").into_response();
    }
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
            .last()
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

/// Headers for every viewer response. The viewer page may be embedded in other sites (iframe).
async fn viewer_headers(req: Request, next: Next) -> Response {
    let mut res = next.run(req).await;
    let h = res.headers_mut();
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    h.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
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
    h.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static("frame-ancestors 'none'"));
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

fn random_key() -> String {
    rand::rng().sample_iter(&Alphanumeric).take(24).map(char::from).collect()
}

fn flv_response(rx: mpsc::Receiver<Bytes>) -> Response {
    let stream = ReceiverStream::new(rx).map(Ok::<_, Infallible>);
    Response::builder()
        .header(header::CONTENT_TYPE, "video/x-flv")
        .header(header::CACHE_CONTROL, "no-cache, no-store")
        .header("X-Accel-Buffering", "no")
        .body(Body::from_stream(stream))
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
    let (tx, rx) = mpsc::channel::<Bytes>(512);
    let follows = requested.is_none();
    let (id, ctr, kick) = st.add_viewer(ip, user_agent(&h), first.clone(), follows);
    tokio::spawn(viewer_task(st.clone(), Some(id), ctr, kick, tx, requested, first, false));
    flv_response(rx)
}

async fn push(st: &AppState, tx: &mpsc::Sender<Bytes>, ctr: &AtomicU64, b: Bytes) -> bool {
    let n = b.len() as u64;
    if tx.send(b).await.is_err() {
        return false;
    }
    ctr.fetch_add(n, Ordering::Relaxed);
    st.bytes_out.fetch_add(n, Ordering::Relaxed);
    true
}

/// Which stream this viewer should be on right now. None = disconnect.
fn route(st: &AppState, requested: &Option<String>, preview: bool) -> Option<String> {
    match requested {
        Some(n) if preview => st.channel(n).map(|_| n.clone()),
        Some(n) => st.viewer_may_pick(n).then(|| n.clone()),
        None => st.effective_program(),
    }
}

/// Per-viewer pump: waits for a keyframe, sends FLV header + codec config, then live tags.
/// Timestamps are rebased so the viewer's timeline stays continuous across pauses, OBS
/// reconnects and program switches between streams.
#[allow(clippy::too_many_arguments)]
async fn viewer_task(
    st: Arc<AppState>,
    id: Option<u64>,
    ctr: Arc<AtomicU64>,
    kick: Arc<Notify>,
    tx: mpsc::Sender<Bytes>,
    requested: Option<String>,
    first: String,
    preview: bool,
) {
    let mut cur = first;
    let Some(mut ch) = st.channel(&cur) else {
        if let Some(id) = id { st.remove_viewer(id); }
        return;
    };
    let mut media_rx = ch.media_tx.subscribe();
    let mut status_rx = st.status_tx.subscribe();
    let mut epoch_rx = st.viewer_epoch.subscribe();
    let mut routing_rx = st.routing_tx.subscribe();
    epoch_rx.borrow_and_update();
    routing_rx.borrow_and_update();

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
                    if need_key {
                        if !(tag.kind == 9 && tag.keyframe) { continue; }
                        let (v, a, g) = { let s = ch.seq.lock(); (s.video.clone(), s.audio.clone(), s.generation) };
                        let Some(v) = v else { continue };
                        if !header_sent {
                            let mut hdr = FLV_HEADER;
                            hdr[4] = if a.is_some() { 0x05 } else { 0x01 };
                            if !push(&st, &tx, &ctr, Bytes::copy_from_slice(&hdr)).await { break; }
                            header_sent = true;
                        }
                        let t0 = last_out + 40;
                        offset = tag.ts as i64 - t0;
                        if g != seq_gen {
                            if !push(&st, &tx, &ctr, flv_tag(9, t0 as u32, &v)).await { break; }
                            if let Some(a) = &a {
                                if !push(&st, &tx, &ctr, flv_tag(8, t0 as u32, a)).await { break; }
                            }
                            seq_gen = g;
                        }
                        need_key = false;
                    }
                    let out = (tag.ts as i64 - offset).max(0);
                    last_out = last_out.max(out);
                    if !push(&st, &tx, &ctr, flv_tag(tag.kind, out as u32, &tag.data)).await { break; }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => need_key = true,
                Err(broadcast::error::RecvError::Closed) => break,
            },
            r = routing_rx.changed() => {
                if r.is_err() { break; }
                routing_rx.borrow_and_update();
                match route(&st, &requested, preview) {
                    None => break,
                    Some(n) if n != cur => {
                        let Some(c) = st.channel(&n) else { break };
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
                if r.is_err() { break; }
                match *status_rx.borrow_and_update() {
                    BroadcastState::Off => break,
                    BroadcastState::Paused => need_key = true,
                    BroadcastState::On => {}
                }
            }
            _ = epoch_rx.changed() => break,
            _ = kick.notified() => break,
            _ = tx.closed() => break,
        }
    }
    if let Some(id) = id {
        st.remove_viewer(id);
    }
}

// ---------- admin server ----------

pub fn admin_router(st: Arc<AppState>) -> Router {
    Router::new()
        .route("/", get(|| async { ([(header::CACHE_CONTROL, "no-store")], Html(ADMIN_HTML)) }))
        .route("/login", get(login_page))
        .route("/login-logo", get(login_logo))
        .route("/api/login", post(login))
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
    let path = req.uri().path();
    if matches!(path, "/login" | "/api/login" | "/login-logo") {
        return next.run(req).await;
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
    let ip = client_ip(&st, addr, &h);
    if let Some(secs) = st.auth.locked(ip) {
        return (StatusCode::TOO_MANY_REQUESTS,
            Json(json!({ "error": format!("Too many failed attempts. Try again in {} min.", secs.div_ceil(60)) })))
            .into_response();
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
            (StatusCode::TOO_MANY_REQUESTS,
                Json(json!({ "error": format!("Too many failed attempts. Try again in {} min.", secs.div_ceil(60)) })))
                .into_response()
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
            let publisher = ch.as_ref().and_then(|c| c.publisher.lock().clone());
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
    let _ = st.save_config();
    st.bump_routing();
    st.log("stream_add", "-", None, None, None, Some(name));
    ok()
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
            s.key = random_key();
        }
    }
    let _ = st.save_config();
    st.bump_routing();
    ok()
}

async fn stream_delete(State(st): St, Json(r): Json<NameReq>) -> Response {
    {
        let mut c = st.cfg.write();
        let before = c.streams.len();
        c.streams.retain(|s| s.name != r.name);
        if c.streams.len() == before {
            return bad("No such stream");
        }
        if c.program.as_deref() == Some(r.name.as_str()) {
            c.program = None;
        }
    }
    let removed = st.channels.write().remove(&r.name);
    if let Some(ch) = removed {
        ch.kick_publisher.notify_one();
    }
    let _ = st.save_config();
    st.bump_routing();
    st.log("stream_delete", "-", None, None, None, Some(r.name));
    ok()
}

async fn stream_kick(State(st): St, Json(r): Json<NameReq>) -> Response {
    match st.channel(&r.name) {
        Some(ch) => {
            ch.kick_publisher.notify_one();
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
    let _ = st.save_config();
    st.bump_routing();
    st.log("program", "-", None, None, None, Some(format!("switched to {}", r.name)));
    ok()
}

/// Admin preview of any stream (published or not). Not counted as a viewer.
async fn preview_flv(State(st): St, Query(q): Query<StreamQuery>) -> Response {
    let Some(name) = q.stream.filter(|n| st.channel(n).is_some()) else {
        return (StatusCode::NOT_FOUND, "No such stream").into_response();
    };
    let (tx, rx) = mpsc::channel::<Bytes>(512);
    let ctr = Arc::new(AtomicU64::new(0));
    let kick = Arc::new(Notify::new());
    tokio::spawn(viewer_task(st.clone(), None, ctr, kick, tx, Some(name.clone()), name, true));
    flv_response(rx)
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

async fn settings(State(st): St, Json(r): Json<SettingsReq>) -> Response {
    let mut notes = vec![];
    let mut new_admin_hash = match r.admin_password.clone() {
        Some(p) if p.len() < 8 => return bad("Admin password must be at least 8 characters"),
        Some(p) => tokio::task::spawn_blocking(move || crate::auth::hash_password(&p)).await.ok(),
        None => None,
    };
    let cur = st.cfg.read().clone();

    if let Some(b) = r.viewer_bind.filter(|b| *b != cur.viewer_bind) {
        if let Err(e) = crate::start_viewer(st.clone(), &b).await {
            return bad(format!("viewer bind {b}: {e}"));
        }
        st.cfg.write().viewer_bind = b;
        notes.push("viewer server rebound");
    }
    if let Some(b) = r.rtmp_bind.filter(|b| *b != cur.rtmp_bind) {
        if let Err(e) = crate::start_rtmp(st.clone(), &b).await {
            return bad(format!("rtmp bind {b}: {e}"));
        }
        st.cfg.write().rtmp_bind = b;
        notes.push("rtmp listener rebound");
    }
    if let Some(b) = r.admin_bind.filter(|b| *b != cur.admin_bind) {
        if b.parse::<SocketAddr>().is_err() {
            return bad("admin_bind must be ip:port");
        }
        st.cfg.write().admin_bind = b;
        notes.push("admin bind saved; takes effect after restart");
    }
    {
        let mut c = st.cfg.write();
        if let Some(v) = r.app_name.filter(|v| !v.is_empty()) { c.app_name = v; }
        if let Some(v) = r.viewer_password { c.viewer_password = if v.is_empty() { None } else { Some(v) }; }
        if let Some(v) = new_admin_hash.take() {
            c.admin_password_hash = v;
            c.admin_password.clear();
            st.auth.end_all(); // everyone (including this browser) must sign in with the new password
        }
        if let Some(v) = r.trust_proxy_headers { c.trust_proxy_headers = v; }
        if let Some(v) = r.initial_state { c.initial_state = v; }
        if let Some(v) = r.show_stream_picker { c.show_stream_picker = v; }
        if let Some(v) = r.show_logo_on_viewer { c.show_logo_on_viewer = v; }
        if let Some(v) = r.proxy_protocol { c.proxy_protocol = v; }
        if let Some(v) = r.footer_text { c.footer_text = v.trim().chars().take(300).collect(); }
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
    {
        let mut c = st.cfg.write();
        c.whitelist_enabled = r.whitelist_enabled;
        c.whitelist = wl;
        c.blacklist = bl;
    }
    st.enforce_acl();
    let _ = st.save_config();
    ok()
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
    let _ = st.save_config();
    ok()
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
        let _ = st.save_config();
    }
    st.log("kick", &ip.to_string(), None, None, None, Some(if r.block { "and blacklisted".into() } else { String::new() }));
    ok()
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
    let old = which.cfg_path(&mut st.cfg.write()).clone();
    if let Some(old) = old.filter(|o| *o != path) {
        let _ = tokio::fs::remove_file(old).await;
    }
    if let Err(e) = tokio::fs::write(&path, &body).await {
        return bad(format!("could not save image: {e}"));
    }
    *which.slot(st).write() = Some(OfflineImage {
        mime,
        data: body,
        version: chrono::Utc::now().timestamp_millis(),
    });
    *which.cfg_path(&mut st.cfg.write()) = Some(path);
    let _ = st.save_config();
    st.log("image", "-", None, None, None, Some(format!("{} uploaded", which.file_stem())));
    ok()
}

async fn remove_image(st: &AppState, which: Img) -> Response {
    let old = which.cfg_path(&mut st.cfg.write()).take();
    if let Some(old) = old {
        let _ = tokio::fs::remove_file(old).await;
    }
    *which.slot(st).write() = None;
    let _ = st.save_config();
    ok()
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
