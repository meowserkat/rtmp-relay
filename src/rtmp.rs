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
    sync::Notify,
};

use crate::{
    limits::IpSlots,
    state::{AppState, BroadcastState, Channel},
};

/// The RTMP handshake must finish within this time.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// A connection must start publishing (valid stream key) within this time of connecting.
const PUBLISH_DEADLINE: Duration = Duration::from_secs(20);
/// A publisher that sends nothing for this long is disconnected (OBS sends data continuously).
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum simultaneous RTMP connections (publishers plus not-yet-authenticated ones).
const MAX_RTMP_CONNECTIONS: usize = 256;
/// ... and from one internet address, so a single client can't use them all up.
const MAX_RTMP_PER_IP: usize = 16;
/// Signing in takes a few hundred bytes. More than this without a valid stream key is not an encoder.
const MAX_BYTES_BEFORE_PUBLISH: usize = 256 * 1024;

pub async fn accept_loop(state: Arc<AppState>, listener: TcpListener) {
    let slots = Arc::new(tokio::sync::Semaphore::new(MAX_RTMP_CONNECTIONS));
    let per_ip = IpSlots::new(MAX_RTMP_PER_IP);
    loop {
        match listener.accept().await {
            Ok((sock, addr)) => {
                let Ok(permit) = slots.clone().try_acquire_owned() else {
                    tracing::warn!("rtmp: {MAX_RTMP_CONNECTIONS} connections open, refusing {addr}");
                    continue;
                };
                let (st, per_ip) = (state.clone(), per_ip.clone());
                tokio::spawn(async move {
                    if let Err(e) = handle(st, sock, addr, per_ip).await {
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
    publishing: Option<Publishing>,
    close: bool,
}

/// An accepted publish. Dropping it frees the stream for the next publisher, whichever way the connection
/// ended (including a panic in the RTMP library, which would otherwise leave the stream "live" forever).
struct Publishing {
    state: Arc<AppState>,
    ch: Arc<Channel>,
    ip: IpAddr,
    session: u64,
    kick: Arc<Notify>,
}

impl Drop for Publishing {
    fn drop(&mut self) {
        self.ch.end_publisher(self.session);
        self.state.log("publish_end", &self.ip.to_string(), None, None, None, Some(format!("stream {}", self.ch.name)));
        self.state.bump_routing();
    }
}

async fn handle(state: Arc<AppState>, mut sock: TcpStream, addr: SocketAddr, per_ip: IpSlots) -> anyhow::Result<()> {
    // Counted before waiting for any bytes, so silent connections can't fill every place.
    let too_many = |ip| state.log_denied(ip, None, format!("rtmp: more than {MAX_RTMP_PER_IP} connections from this address"));
    let peer = addr.ip().to_canonical();
    let Some(_peer_slot) = per_ip.acquire(peer) else {
        too_many(peer);
        return Ok(());
    };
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
    // A local tunnel (never limited itself) may have named the real client: count that one too.
    let _client_slot = if ip == peer {
        None
    } else {
        let Some(slot) = per_ip.acquire(ip) else {
            too_many(ip);
            return Ok(());
        };
        Some(slot)
    };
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
    let mut ctx = Conn { ip, publishing: None, close: false };
    let mut before_publish = remaining.len();

    process(&state, &mut session, &mut sock, initial, &mut ctx).await?;
    if !remaining.is_empty() {
        let r = session.handle_input(&remaining).map_err(|e| anyhow!("{e:?}"))?;
        process(&state, &mut session, &mut sock, r, &mut ctx).await?;
    }
    let mut status_rx = state.status_tx.subscribe();
    while !ctx.close {
        let live = ctx.publishing.as_ref().map(|p| (p.ch.clone(), p.kick.clone()));
        // Publishers: idle cutoff. Others: must start publishing before the deadline.
        let wait = if live.is_some() { IDLE_TIMEOUT } else { PUBLISH_DEADLINE.saturating_sub(started.elapsed()) };
        tokio::select! {
            _ = tokio::time::sleep(wait) => {
                tracing::info!("rtmp {ip}: {}", if live.is_some() { "publisher idle, disconnecting" } else { "did not publish in time, disconnecting" });
                break;
            }
            r = sock.read(&mut buf) => {
                let n = r?;
                if n == 0 { break; }
                state.bytes_in.fetch_add(n as u64, Ordering::Relaxed);
                match &live {
                    Some((ch, _)) => { ch.bytes_in.fetch_add(n as u64, Ordering::Relaxed); }
                    None => {
                        before_publish += n;
                        if before_publish > MAX_BYTES_BEFORE_PUBLISH {
                            return Err(anyhow!("sent too much data without a valid stream key"));
                        }
                    }
                }
                let res = session.handle_input(&buf[..n]).map_err(|e| anyhow!("{e:?}"))?;
                process(&state, &mut session, &mut sock, res, &mut ctx).await?;
            }
            // Broadcast switched off (checked at once, in case it happened while connecting): drop the publisher.
            _ = async { status_rx.wait_for(|s| *s == BroadcastState::Off).await.is_ok() } => break,
            _ = async {
                match &live {
                    Some((_, kick)) => kick.notified().await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                state.log("publish_kick", &ip.to_string(), None, None, None,
                    live.as_ref().map(|(c, _)| format!("stream {}", c.name)));
                break;
            }
        }
    }
    Ok(())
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
            // A peer that stops reading must not hold the connection open.
            ServerSessionResult::OutboundResponse(packet) => {
                tokio::time::timeout(HANDSHAKE_TIMEOUT, sock.write_all(&packet.bytes))
                    .await
                    .map_err(|_| anyhow!("timed out sending a reply"))??
            }
            // Once rejected, ignore anything else in the same batch (e.g. more guesses at a stream key).
            ServerSessionResult::RaisedEvent(_) if ctx.close => {}
            ServerSessionResult::RaisedEvent(ev) => queue.extend(on_event(state, session, ev, ctx)?),
            ServerSessionResult::UnhandleableMessageReceived(_) => {}
        }
    }
    Ok(())
}

/// May this connection publish with this key? If so it now is the stream's publisher: returns the stream, the
/// session number and the handle that is notified to disconnect it. Otherwise, why not.
fn authorize_publish(
    state: &AppState,
    ip: IpAddr,
    stream_key: &str,
    already_publishing: bool,
) -> Result<(Arc<Channel>, u64, Arc<Notify>), &'static str> {
    let name = state.stream_for_key(stream_key);
    // Count wrong keys per IP: 5 within 15 min locks the IP out of RTMP for 15 min.
    // A key that was replaced a moment ago is refused but not counted: OBS keeps retrying with it, and
    // would lock its own address out before anyone can paste in the new key.
    if name.is_some() || !state.retired_keys.contains(stream_key) {
        if let crate::auth::Check::LockedOut { secs } = state.publish_limiter.attempt(ip, name.is_some()) {
            if name.is_none() {
                state.log("publish_lockout", &ip.to_string(), None, None, None,
                    Some(format!("wrong stream keys, locked for {} min", secs / 60)));
            }
            return Err("locked out after wrong stream keys");
        }
    }
    let ch = name.and_then(|n| state.channel(&n)).ok_or("unknown stream key")?;
    if already_publishing {
        return Err("this connection is already publishing");
    }
    if state.status() == BroadcastState::Off {
        return Err("broadcast off");
    }
    // Checking for and becoming the publisher is one step, so two encoders can't both get in.
    let session = state.new_session_id();
    let kick = ch.start_publisher(ip, session).ok_or("stream already has a publisher")?;
    Ok((ch, session, kick))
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
            match authorize_publish(state, ctx.ip, &stream_key, ctx.publishing.is_some()) {
                Ok((ch, session_id, kick)) => {
                    state.log("publish_start", &ctx.ip.to_string(), None, None, None,
                        Some(format!("stream {}", ch.name)));
                    ctx.publishing =
                        Some(Publishing { state: state.clone(), ch, ip: ctx.ip, session: session_id, kick });
                    state.bump_routing();
                    session.accept_request(request_id).map_err(err)?
                }
                Err(why) => {
                    ctx.close = true;
                    state.log("denied", &ctx.ip.to_string(), None, None, None, Some(format!("rtmp publish: {why}")));
                    session
                        .reject_request(request_id, "NetStream.Publish.BadName", why)
                        .map_err(err)?
                }
            }
        }
        ServerSessionEvent::PublishStreamFinished { .. } => {
            ctx.publishing = None;
            vec![]
        }
        ServerSessionEvent::StreamMetadataChanged { metadata, .. } => {
            if let Some(p) = &ctx.publishing {
                p.ch.update_publisher(|i| {
                    i.width = metadata.video_width;
                    i.height = metadata.video_height;
                    i.fps = metadata.video_frame_rate;
                    i.encoder_kbps = metadata.video_bitrate_kbps;
                });
            }
            vec![]
        }
        ServerSessionEvent::VideoDataReceived { data, timestamp, .. } => {
            if let Some(p) = &ctx.publishing {
                p.ch.on_media(9, timestamp.value, data, state.status() == BroadcastState::On);
            }
            vec![]
        }
        ServerSessionEvent::AudioDataReceived { data, timestamp, .. } => {
            if let Some(p) = &ctx.publishing {
                p.ch.on_media(8, timestamp.value, data, state.status() == BroadcastState::On);
            }
            vec![]
        }
        _ => vec![],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{Config, StreamDef};

    #[test]
    fn who_may_publish() {
        let dir = std::env::temp_dir().join(format!("rtmp-relay-test-{}-publish", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let st = AppState::new(
            dir.join("config.toml"),
            Config {
                viewer_log: dir.join("viewers.log").to_string_lossy().into_owned(),
                streams: vec![StreamDef { name: "main".into(), key: "good".into(), published: false }],
                ..Default::default()
            },
            None,
        );
        let try_key = |ip: &str, key: &str, busy: bool| {
            authorize_publish(&st, ip.parse().unwrap(), key, busy).map(|(ch, _, _)| ch.name.clone())
        };
        let obs = "203.0.113.5";
        assert_eq!(try_key(obs, "good", true), Err("this connection is already publishing"));
        assert_eq!(try_key(obs, "good", false), Ok("main".into()));
        assert_eq!(try_key(obs, "good", false), Err("stream already has a publisher"));

        // A replaced key is refused however often it is retried, without a lockout.
        st.retired_keys.add("old".into());
        for _ in 0..10 {
            assert_eq!(try_key("203.0.113.6", "old", false), Err("unknown stream key"));
        }
        assert_eq!(try_key("203.0.113.6", "good", false), Err("stream already has a publisher"));

        // Guessing locks the address out, even for the right key.
        for _ in 0..4 {
            assert_eq!(try_key("203.0.113.7", "guess", false), Err("unknown stream key"));
        }
        assert_eq!(try_key("203.0.113.7", "guess", false), Err("locked out after wrong stream keys"));
        assert_eq!(try_key("203.0.113.7", "good", false), Err("locked out after wrong stream keys"));
        let _ = std::fs::remove_dir_all(dir);
    }
}
