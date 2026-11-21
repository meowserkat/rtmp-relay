//! RTMP ingest: any number of OBS publishers, each identified by its stream key.

use std::{collections::VecDeque, net::IpAddr, net::SocketAddr, sync::atomic::Ordering, sync::Arc, time::Duration};

use anyhow::anyhow;
use rml_rtmp::{
    handshake::{Handshake, HandshakeProcessResult, PeerType},
    sessions::{ServerSession, ServerSessionConfig, ServerSessionEvent, ServerSessionResult},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

use crate::state::{AppState, BroadcastState, Channel};

/// The RTMP handshake must finish within this time.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// A connection must start publishing (valid stream key) within this time of connecting.
const PUBLISH_DEADLINE: Duration = Duration::from_secs(20);
/// A publisher that sends nothing for this long is disconnected (OBS sends data continuously).
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum simultaneous RTMP connections (publishers plus not-yet-authenticated ones).
const MAX_RTMP_CONNECTIONS: usize = 256;

pub async fn accept_loop(state: Arc<AppState>, listener: TcpListener) {
    let slots = Arc::new(tokio::sync::Semaphore::new(MAX_RTMP_CONNECTIONS));
    loop {
        match listener.accept().await {
            Ok((sock, addr)) => {
                let Ok(permit) = slots.clone().try_acquire_owned() else {
                    tracing::warn!("rtmp: {MAX_RTMP_CONNECTIONS} connections open, refusing {addr}");
                    continue;
                };
                let st = state.clone();
                tokio::spawn(async move {
                    if let Err(e) = handle(st, sock, addr).await {
                        tracing::warn!("rtmp {addr}: {e}");
                    }
                    drop(permit);
                });
            }
            Err(e) => {
                tracing::error!("rtmp accept: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await; // don't spin on e.g. "too many open files"
            }
        }
    }
}

struct Conn {
    ip: IpAddr,
    /// Set once a publish is accepted.
    channel: Option<Arc<Channel>>,
    close: bool,
}

async fn handle(state: Arc<AppState>, mut sock: TcpStream, addr: SocketAddr) -> anyhow::Result<()> {
    let use_pp = state.cfg.read().proxy_protocol;
    let addr = crate::proxy::resolve_peer(use_pp, &mut sock, addr).await?;
    let ip = addr.ip().to_canonical();
    if state.is_blacklisted(ip) {
        state.log_denied(ip, None, "rtmp blacklisted".into());
        return Ok(());
    }
    if state.publish_limiter.locked(ip).is_some() {
        state.log_denied(ip, None, "rtmp locked out after wrong stream keys".into());
        return Ok(());
    }
    if state.status() == BroadcastState::Off {
        return Ok(());
    }
    sock.set_nodelay(true)?;

    // --- RTMP handshake ---
    let started = tokio::time::Instant::now();
    let mut buf = vec![0u8; 64 * 1024];
    let mut hs = Handshake::new(PeerType::Server);
    let handshake = async {
        loop {
            let n = sock.read(&mut buf).await?;
            if n == 0 {
                return anyhow::Ok(None);
            }
            state.bytes_in.fetch_add(n as u64, Ordering::Relaxed);
            match hs.process_bytes(&buf[..n]).map_err(|e| anyhow!("handshake: {e:?}"))? {
                HandshakeProcessResult::InProgress { response_bytes } => sock.write_all(&response_bytes).await?,
                HandshakeProcessResult::Completed { response_bytes, remaining_bytes } => {
                    sock.write_all(&response_bytes).await?;
                    return Ok(Some(remaining_bytes));
                }
            }
        }
    };
    let remaining = match tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake).await {
        Ok(Ok(Some(r))) => r,
        Ok(Ok(None)) => return Ok(()),
        Ok(Err(e)) => return Err(e),
        Err(_) => return Err(anyhow!("handshake timed out")),
    };

    let (mut session, initial) =
        ServerSession::new(ServerSessionConfig::new()).map_err(|e| anyhow!("session: {e:?}"))?;
    let mut ctx = Conn { ip, channel: None, close: false };

    let result = async {
        process(&state, &mut session, &mut sock, initial, &mut ctx).await?;
        if !remaining.is_empty() {
            let r = session.handle_input(&remaining).map_err(|e| anyhow!("{e:?}"))?;
            process(&state, &mut session, &mut sock, r, &mut ctx).await?;
        }
        let mut status_rx = state.status_tx.subscribe();
        while !ctx.close {
            let ch = ctx.channel.clone();
            // Publishers: idle cutoff. Others: must start publishing before the deadline.
            let wait = if ch.is_some() { IDLE_TIMEOUT } else { PUBLISH_DEADLINE.saturating_sub(started.elapsed()) };
            tokio::select! {
                _ = tokio::time::sleep(wait) => {
                    tracing::info!("rtmp {ip}: {}", if ch.is_some() { "publisher idle, disconnecting" } else { "did not publish in time, disconnecting" });
                    break;
                }
                r = sock.read(&mut buf) => {
                    let n = r?;
                    if n == 0 { break; }
                    state.bytes_in.fetch_add(n as u64, Ordering::Relaxed);
                    if let Some(ch) = &ch { ch.bytes_in.fetch_add(n as u64, Ordering::Relaxed); }
                    let res = session.handle_input(&buf[..n]).map_err(|e| anyhow!("{e:?}"))?;
                    process(&state, &mut session, &mut sock, res, &mut ctx).await?;
                }
                r = status_rx.changed() => {
                    if r.is_err() || *status_rx.borrow_and_update() == BroadcastState::Off {
                        break; // broadcast switched off: drop the publisher
                    }
                }
                _ = async {
                    match &ch {
                        Some(c) => c.kick_publisher.notified().await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    state.log("publish_kick", &ip.to_string(), None, None, None,
                        ch.as_ref().map(|c| format!("stream {}", c.name)));
                    break;
                }
            }
        }
        anyhow::Ok(())
    }
    .await;

    if let Some(ch) = ctx.channel.take() {
        end_publish(&state, &ch, ip);
    }
    result
}

fn end_publish(state: &AppState, ch: &Channel, ip: IpAddr) {
    ch.publisher_ended();
    state.log("publish_end", &ip.to_string(), None, None, None, Some(format!("stream {}", ch.name)));
    state.bump_routing();
}

async fn process(
    state: &Arc<AppState>,
    session: &mut ServerSession,
    sock: &mut TcpStream,
    results: Vec<ServerSessionResult>,
    ctx: &mut Conn,
) -> anyhow::Result<()> {
    let mut queue: VecDeque<ServerSessionResult> = results.into();
    while let Some(r) = queue.pop_front() {
        match r {
            ServerSessionResult::OutboundResponse(packet) => sock.write_all(&packet.bytes).await?,
            ServerSessionResult::RaisedEvent(ev) => queue.extend(on_event(state, session, ev, ctx)?),
            ServerSessionResult::UnhandleableMessageReceived(_) => {}
        }
    }
    Ok(())
}

fn on_event(
    state: &Arc<AppState>,
    session: &mut ServerSession,
    ev: ServerSessionEvent,
    ctx: &mut Conn,
) -> anyhow::Result<Vec<ServerSessionResult>> {
    let err = |e| anyhow!("{e:?}");
    Ok(match ev {
        ServerSessionEvent::ConnectionRequested { request_id, app_name } => {
            if app_name == state.cfg.read().app_name {
                session.accept_request(request_id).map_err(err)?
            } else {
                ctx.close = true;
                state.log("denied", &ctx.ip.to_string(), None, None, None,
                    Some(format!("rtmp bad app '{app_name}'")));
                session
                    .reject_request(request_id, "NetConnection.Connect.Rejected", "bad application")
                    .map_err(err)?
            }
        }
        ServerSessionEvent::PublishStreamRequested { request_id, stream_key, .. } => {
            let name = state.stream_for_key(&stream_key);
            // Count wrong keys per IP: 5 within 15 min locks the IP out of RTMP for 15 min.
            match &name {
                Some(_) => { state.publish_limiter.attempt(ctx.ip, true); }
                None => {
                    if let crate::auth::Check::LockedOut { secs } = state.publish_limiter.attempt(ctx.ip, false) {
                        state.log("publish_lockout", &ctx.ip.to_string(), None, None, None,
                            Some(format!("wrong stream keys, locked for {} min", secs / 60)));
                    }
                }
            }
            let ch = name.as_deref().and_then(|n| state.channel(n));
            let why = match &ch {
                None => Some("unknown stream key"),
                Some(c) if c.is_live() => Some("stream already has a publisher"),
                _ if state.status() == BroadcastState::Off => Some("broadcast off"),
                _ => None,
            };
            match (why, ch) {
                (None, Some(ch)) => {
                    ch.publisher_started(ctx.ip, state.new_session_id());
                    state.log("publish_start", &ctx.ip.to_string(), None, None, None,
                        Some(format!("stream {}", ch.name)));
                    ctx.channel = Some(ch);
                    state.bump_routing();
                    session.accept_request(request_id).map_err(err)?
                }
                (why, _) => {
                    ctx.close = true;
                    let why = why.unwrap_or("rejected");
                    state.log("denied", &ctx.ip.to_string(), None, None, None, Some(format!("rtmp publish: {why}")));
                    session
                        .reject_request(request_id, "NetStream.Publish.BadName", why)
                        .map_err(err)?
                }
            }
        }
        ServerSessionEvent::PublishStreamFinished { .. } => {
            if let Some(ch) = ctx.channel.take() {
                end_publish(state, &ch, ctx.ip);
            }
            vec![]
        }
        ServerSessionEvent::StreamMetadataChanged { metadata, .. } => {
            if let Some(ch) = &ctx.channel {
                if let Some(p) = ch.publisher.lock().as_mut() {
                    p.width = metadata.video_width;
                    p.height = metadata.video_height;
                    p.fps = metadata.video_frame_rate;
                    p.encoder_kbps = metadata.video_bitrate_kbps;
                }
            }
            vec![]
        }
        ServerSessionEvent::VideoDataReceived { data, timestamp, .. } => {
            if let Some(ch) = &ctx.channel {
                ch.on_media(9, timestamp.value, data, state.status() == BroadcastState::On);
            }
            vec![]
        }
        ServerSessionEvent::AudioDataReceived { data, timestamp, .. } => {
            if let Some(ch) = &ctx.channel {
                ch.on_media(8, timestamp.value, data, state.status() == BroadcastState::On);
            }
            vec![]
        }
        _ => vec![],
    })
}
