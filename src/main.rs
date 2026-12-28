mod auth;
mod limits;
mod proxy;
mod rtmp;
mod service;
mod state;
mod web;

use std::{net::SocketAddr, path::PathBuf, sync::atomic::Ordering, sync::Arc, time::Duration};

use anyhow::Context;
use axum::{extract::ConnectInfo, Router};
use hyper_util::{
    rt::{TokioExecutor, TokioIo, TokioTimer},
    server::conn::auto::Builder as ConnBuilder,
    service::TowerToHyperService,
};
use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
use rand::{distr::Alphanumeric, Rng};
use limits::{IpSlots, StallGuard};
use state::{AppState, Config, LogFile};
use tokio::{
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};
use tokio_rustls::TlsAcceptor;
use tower::ServiceExt;

fn random(n: usize) -> String {
    rand::rng().sample_iter(&Alphanumeric).take(n).map(char::from).collect()
}

pub fn load_or_create(path: &PathBuf) -> anyhow::Result<Config> {
    let mut cfg: Config = if path.exists() {
        // Ignore a UTF-8 byte-order mark (added by Notepad and some installers).
        let text = std::fs::read_to_string(path).with_context(|| format!("can't read {}", path.display()))?;
        toml::from_str(text.trim_start_matches('\u{feff}'))
            .with_context(|| format!("{} has a mistake in it", path.display()))?
    } else {
        Config::default()
    };
    let mut changed = !path.exists();
    // Migrate the old single `stream_key` into the stream list; create a default stream.
    if cfg.streams.is_empty() {
        // It is on the main feed, but like every new stream not published in the stream picker.
        let migrated = !cfg.stream_key.is_empty();
        let key = if migrated { std::mem::take(&mut cfg.stream_key) } else { random(24) };
        cfg.streams.push(state::StreamDef { name: "main".into(), key, published: migrated });
        cfg.program = Some("main".into());
        changed = true;
    } else if !cfg.stream_key.is_empty() {
        cfg.stream_key.clear();
        changed = true;
    }
    // Admin password: keep only a hash in config.toml.
    if !cfg.admin_password.is_empty() {
        // Plain text found (older config, or typed in by hand to reset it): hash it and remove it.
        cfg.admin_password_hash = auth::hash_password(&cfg.admin_password);
        cfg.admin_password.clear();
        println!("Admin password from config.toml is now stored as a hash.");
        changed = true;
    } else if cfg.admin_password_hash.is_empty() {
        let pw = random(16);
        cfg.admin_password_hash = auth::hash_password(&pw);
        println!("Generated admin password (user '{}'): {pw}", cfg.admin_user);
        println!("Write it down: it is stored only as a hash. To reset it later, put");
        println!("  admin_password = \"new-password\"  in config.toml and restart.");
        changed = true;
    }
    if changed {
        state::write_atomic(path, toml::to_string_pretty(&cfg)?.as_bytes())?;
        println!("Wrote {}", path.display());
    }
    Ok(cfg)
}

/// Load the configured certificate, or create/reuse a self-signed one in ./tls/.
async fn load_tls(cfg: &Config) -> anyhow::Result<Option<Arc<rustls::ServerConfig>>> {
    if !cfg.https {
        return Ok(None);
    }
    let (cert, key) = match (&cfg.tls_cert, &cfg.tls_key) {
        (Some(c), Some(k)) => {
            tracing::info!("TLS: using certificate {c}");
            let read = |p: &String| std::fs::read(p).with_context(|| format!("can't read the TLS file {p}"));
            (read(c)?, read(k)?)
        }
        _ => self_signed(cfg)?,
    };
    let certs = CertificateDer::pem_slice_iter(&cert)
        .collect::<Result<Vec<_>, _>>()
        .context("the TLS certificate file is not valid PEM")?;
    let key = PrivateKeyDer::from_pem_slice(&key).context("no private key found in the TLS key file")?;
    // Newer rustls deprecates ring in favour of aws-lc-rs, which needs CMake/NASM to build on Windows.
    // ring is still supported and keeps the build simple, so it stays.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut sc = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(certs, key)?;
    sc.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(Some(Arc::new(sc)))
}

/// Names the self-signed certificate should cover: localhost, this computer's name, its LAN IP,
/// plus anything in `tls_hostnames` (e.g. a playit.gg address or your own domain).
fn cert_names(cfg: &Config) -> Vec<String> {
    let mut names = vec!["localhost".to_string(), "127.0.0.1".to_string()];
    if let Ok(host) = std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")) {
        let host = host.trim().to_lowercase();
        if !host.is_empty() {
            names.push(host);
        }
    }
    // Local LAN address: "connect" a UDP socket (no packet is sent) and read the chosen source address.
    if let Ok(sock) = std::net::UdpSocket::bind("0.0.0.0:0") {
        if sock.connect("8.8.8.8:80").is_ok() {
            if let Ok(a) = sock.local_addr() {
                if !a.ip().is_unspecified() {
                    names.push(a.ip().to_string());
                }
            }
        }
    }
    names.extend(cfg.tls_hostnames.iter().map(|n| n.trim().to_string()).filter(|n| !n.is_empty()));
    let mut seen = std::collections::HashSet::new();
    names.retain(|n| seen.insert(n.clone()));
    names
}

fn self_signed(cfg: &Config) -> anyhow::Result<(Vec<u8>, Vec<u8>)> {
    let dir = PathBuf::from("tls");
    let (cp, kp, np) = (
        dir.join("self-signed-cert.pem"),
        dir.join("self-signed-key.pem"),
        dir.join("self-signed-names.txt"),
    );
    let names = cert_names(cfg);
    let wanted = names.join("\n");
    // Reuse the existing certificate unless the names it should cover have changed
    // (new LAN IP, renamed PC, edited tls_hostnames).
    if cp.exists() && kp.exists() && std::fs::read_to_string(&np).map(|n| n == wanted).unwrap_or(false) {
        tracing::info!("TLS: using self-signed certificate in {} for {}", dir.display(), names.join(", "));
        return Ok((std::fs::read(&cp)?, std::fs::read(&kp)?));
    }
    std::fs::create_dir_all(&dir)?;
    let ck = rcgen::generate_simple_self_signed(names.clone())?;
    let (cert, key) = (ck.cert.pem(), ck.key_pair.serialize_pem());
    std::fs::write(&cp, &cert)?;
    std::fs::write(&kp, &key)?;
    std::fs::write(&np, &wanted)?;
    tracing::info!(
        "TLS: generated self-signed certificate in {} for {} (browsers show a warning once; that's expected)",
        dir.display(),
        names.join(", ")
    );
    Ok((cert.into_bytes(), key.into_bytes()))
}

fn scheme(st: &AppState) -> &'static str {
    if st.tls.is_some() { "https" } else { "http" }
}

/// Maximum simultaneous connections per HTTP(S) listener.
const MAX_CONNECTIONS: usize = 4096;
/// ... and from one internet address. Generous, because a company or campus can share one address.
const MAX_CONNECTIONS_PER_IP: usize = 512;
/// Disconnect a client that accepts no data for this long.
const STALL_TIMEOUT: Duration = Duration::from_secs(30);

/// Serve a router on ip:port, over HTTPS when TLS is configured.
/// Each connection: optional PROXY-protocol header → optional TLS → HTTP/1.1 or HTTP/2.
async fn serve_app(
    st: Arc<AppState>,
    bind: &str,
    app: Router,
    name: &'static str,
) -> anyhow::Result<JoinHandle<()>> {
    let addr: SocketAddr = bind
        .parse()
        .map_err(|_| anyhow::anyhow!("'{bind}' is not a valid ip:port"))?;
    let listener = TcpListener::bind(addr).await?;
    let tls = st.tls.clone().map(TlsAcceptor::from);
    // Cap simultaneous connections per listener so a flood can't exhaust sockets/memory.
    let slots = Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
    let per_ip = IpSlots::new(MAX_CONNECTIONS_PER_IP);
    Ok(tokio::spawn(async move {
        loop {
            let (tcp, peer) = match listener.accept().await {
                Ok(x) => x,
                Err(e) => {
                    tracing::warn!("{name} accept: {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            };
            let Ok(permit) = slots.clone().try_acquire_owned() else {
                tracing::warn!("{name}: {MAX_CONNECTIONS} connections open, refusing {peer}");
                drop(tcp);
                continue;
            };
            let (st, app, tls, per_ip) = (st.clone(), app.clone(), tls.clone(), per_ip.clone());
            tokio::spawn(async move {
                if let Err(e) = serve_conn(st, tcp, peer, tls, app, per_ip).await {
                    tracing::debug!("{name} {peer}: {e}");
                }
                drop(permit);
            });
        }
    }))
}

async fn serve_conn(
    st: Arc<AppState>,
    mut tcp: TcpStream,
    peer: SocketAddr,
    tls: Option<TlsAcceptor>,
    app: Router,
    per_ip: IpSlots,
) -> anyhow::Result<()> {
    let _ = tcp.set_nodelay(true);
    let full = || anyhow::anyhow!("more than {MAX_CONNECTIONS_PER_IP} connections from this address");
    // Counted before waiting for any bytes, so silent connections can't pile up.
    let _slot = per_ip.acquire(peer.ip()).ok_or_else(full)?;
    let use_pp = st.cfg.read().proxy_protocol;
    let client = proxy::resolve_peer(use_pp, &mut tcp, peer).await?;
    // A local tunnel (never limited itself) may have named the real client: count that one too.
    let _client_slot = match client.ip() != peer.ip() {
        true => Some(per_ip.acquire(client.ip()).ok_or_else(full)?),
        false => None,
    };
    let tcp = StallGuard::new(tcp, STALL_TIMEOUT);

    // Make the (possibly tunnel-supplied) client address available to handlers via ConnectInfo.
    let svc = tower::service_fn(move |mut req: hyper::Request<hyper::body::Incoming>| {
        req.extensions_mut().insert(ConnectInfo(client));
        app.clone().oneshot(req)
    });
    let svc = TowerToHyperService::new(svc);
    let mut builder = ConnBuilder::new(TokioExecutor::new());
    // Drop clients that connect but never finish sending request headers (slowloris).
    builder
        .http1()
        .timer(TokioTimer::new())
        .header_read_timeout(Duration::from_secs(20));
    // The ping frees the places of browsers that vanished while nothing was being sent to them.
    builder
        .http2()
        .timer(TokioTimer::new())
        .keep_alive_interval(Duration::from_secs(30))
        .max_concurrent_streams(64u32);

    match tls {
        Some(acc) => {
            let stream = tokio::time::timeout(Duration::from_secs(15), acc.accept(tcp)).await??;
            builder
                .serve_connection_with_upgrades(TokioIo::new(stream), svc)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;
        }
        None => {
            builder
                .serve_connection_with_upgrades(TokioIo::new(tcp), svc)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;
        }
    }
    Ok(())
}

/// (Re)bind the public viewer server. Existing viewer streams are closed.
pub async fn start_viewer(st: Arc<AppState>, bind: &str) -> anyhow::Result<()> {
    let old = st.viewer_server.lock().take();
    let had_old = old.is_some();
    if let Some(h) = old {
        h.abort();
        tokio::time::sleep(Duration::from_millis(200)).await; // let the old socket close
    }
    match serve_app(st.clone(), bind, web::viewer_router(st.clone()), "viewer").await {
        Ok(h) => {
            st.viewer_epoch.send_modify(|e| *e += 1);
            *st.viewer_server.lock() = Some(h);
            tracing::info!("viewer page: {}://{bind}/", scheme(&st));
            Ok(())
        }
        Err(e) => {
            if had_old {
                let prev = st.cfg.read().viewer_bind.clone();
                if let Ok(h) = serve_app(st.clone(), &prev, web::viewer_router(st.clone()), "viewer").await {
                    *st.viewer_server.lock() = Some(h);
                }
            }
            Err(e)
        }
    }
}

/// (Re)bind the RTMP ingest listener. A connected OBS session is not interrupted.
pub async fn start_rtmp(st: Arc<AppState>, bind: &str) -> anyhow::Result<()> {
    let old = st.rtmp_server.lock().take();
    let had_old = old.is_some();
    if let Some(h) = old {
        h.abort();
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let listener = match TcpListener::bind(bind).await {
        Ok(l) => l,
        Err(e) => {
            if had_old {
                let prev = st.cfg.read().rtmp_bind.clone();
                if let Ok(l) = TcpListener::bind(&prev).await {
                    *st.rtmp_server.lock() = Some(tokio::spawn(rtmp::accept_loop(st.clone(), l)));
                }
            }
            return Err(e.into());
        }
    };
    *st.rtmp_server.lock() = Some(tokio::spawn(rtmp::accept_loop(st.clone(), listener)));
    tracing::info!("rtmp ingest: rtmp://{bind}/{}", st.cfg.read().app_name);
    Ok(())
}

async fn stats_ticker(st: Arc<AppState>) {
    use sysinfo::{get_current_pid, ProcessesToUpdate, System};

    // Only CPU, memory and this process are sampled (new_all() would scan every process on the PC).
    let mut sys = System::new();
    let pid = get_current_pid().ok();
    let mut iv = tokio::time::interval(Duration::from_secs(1));
    let (mut last_in, mut last_out) = (0u64, 0u64);
    loop {
        iv.tick().await;

        sys.refresh_cpu_usage();
        sys.refresh_memory();
        if let Some(pid) = pid {
            sys.refresh_processes(ProcessesToUpdate::Some(&[pid]), true);
        }
        let cores = sys.cpus().len().max(1);
        let cpu_total = sys.global_cpu_usage() as f64;
        let (cpu_proc, mem_proc) = pid
            .and_then(|p| sys.process(p))
            .map(|p| (p.cpu_usage() as f64 / cores as f64, p.memory()))
            .unwrap_or((0.0, 0));

        let channels: Vec<_> = st.channels.read().values().cloned().collect();
        for ch in channels {
            let now = ch.bytes_in.load(Ordering::Relaxed);
            let prev = ch.last_bytes_in.swap(now, Ordering::Relaxed);
            *ch.in_kbps.lock() = now.saturating_sub(prev) as f64 * 8.0 / 1000.0;
        }

        let i = st.bytes_in.load(Ordering::Relaxed);
        let o = st.bytes_out.load(Ordering::Relaxed);
        let viewers = st.viewers.lock().len();
        let mut guard = st.rates.lock();
        let r = &mut *guard;
        r.in_kbps = (i - last_in) as f64 * 8.0 / 1000.0;
        r.out_kbps = (o - last_out) as f64 * 8.0 / 1000.0;
        r.total_in_bytes = i;
        r.total_out_bytes = o;
        r.peak_viewers = r.peak_viewers.max(viewers);
        r.cpu_total = cpu_total;
        r.cpu_process = cpu_proc;
        r.cores = cores;
        r.mem_process_bytes = mem_proc;
        r.mem_used_bytes = sys.used_memory();
        r.mem_total_bytes = sys.total_memory();
        let (ik, ok) = (r.in_kbps, r.out_kbps);
        r.in_history.push_back(ik);
        r.out_history.push_back(ok);
        r.cpu_history.push_back(cpu_total);
        r.cpu_process_history.push_back(cpu_proc);
        r.viewer_history.push_back(viewers);
        for h in [&mut r.in_history, &mut r.out_history, &mut r.cpu_history, &mut r.cpu_process_history] {
            while h.len() > 120 {
                h.pop_front();
            }
        }
        while r.viewer_history.len() > 120 {
            r.viewer_history.pop_front();
        }
        (last_in, last_out) = (i, o);
    }
}

/// Where config.toml lives: (folder, file name). No side effects.
///   1. an explicit path (`rtmp-relay.exe <config.toml>`, or the service's argument) -> that file's folder
///   2. config.toml in the current folder                                         -> current folder
///   3. otherwise                                                                  -> the folder containing the .exe
pub fn resolve_config(arg: Option<PathBuf>) -> anyhow::Result<(PathBuf, PathBuf)> {
    Ok(if let Some(p) = arg {
        let p = if p.is_absolute() { p } else { std::env::current_dir()?.join(p) };
        let file = p.file_name().map(PathBuf::from).unwrap_or_else(|| "config.toml".into());
        (p.parent().map(PathBuf::from).unwrap_or(std::env::current_dir()?), file)
    } else if PathBuf::from("config.toml").exists() {
        (std::env::current_dir()?, PathBuf::from("config.toml"))
    } else {
        let exe = std::env::current_exe()?;
        (exe.parent().map(PathBuf::from).unwrap_or(std::env::current_dir()?), PathBuf::from("config.toml"))
    })
}

/// Pick the data folder (config.toml, tls/, viewers.log, uploaded images) and make it the working
/// directory, so every relative path in the config resolves there no matter how the program was started.
pub fn data_folder(arg: Option<PathBuf>) -> anyhow::Result<PathBuf> {
    let (dir, file) = resolve_config(arg)?;
    std::fs::create_dir_all(&dir)?;
    std::env::set_current_dir(&dir)?;
    Ok(file)
}

/// Log to the console (host local time, 24-hour), or to rtmp-relay.log in the data folder when running
/// as a Windows service (there is no console then). The file is rotated to .1 at 20 MB.
pub fn init_tracing(to_file: bool) {
    let timer = tracing_subscriber::fmt::time::ChronoLocal::new("%Y-%m-%d %H:%M:%S%.3f".to_string());
    if to_file {
        let log = LogFile::open("rtmp-relay.log");
        if log.is_open() {
            tracing_subscriber::fmt()
                .with_target(false)
                .with_ansi(false)
                .with_timer(timer)
                .with_writer(std::sync::Mutex::new(log))
                .init();
            return;
        }
    }
    tracing_subscriber::fmt().with_target(false).with_timer(timer).init();
}

enum Cmd {
    /// Run in this console (optionally with a config path, as before).
    Run(Option<PathBuf>),
    /// Started by Windows as a service.
    Service(PathBuf),
    Install(Option<PathBuf>),
    Uninstall,
    Start,
    Stop,
    Status,
    Help,
}

fn parse_args() -> Cmd {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let first = args.first().map(|a| a.to_ascii_lowercase());
    let second = args.get(1).map(PathBuf::from);
    match first.as_deref() {
        None => Cmd::Run(None),
        Some("service") => match second {
            Some(p) => Cmd::Service(p),
            None => Cmd::Help,
        },
        Some("install") => Cmd::Install(second),
        Some("uninstall") | Some("remove") => Cmd::Uninstall,
        Some("start") => Cmd::Start,
        Some("stop") => Cmd::Stop,
        Some("status") => Cmd::Status,
        Some("help") | Some("-h") | Some("--help") | Some("/?") | Some("-?") => Cmd::Help,
        Some(_) => Cmd::Run(args.first().map(PathBuf::from)),
    }
}

fn print_help() {
    println!("rtmp-relay {}", env!("CARGO_PKG_VERSION"));
    println!();
    println!("  rtmp-relay.exe                    run in this window (data folder: next to the .exe)");
    println!("  rtmp-relay.exe <config.toml>      run with a specific config file");
    println!();
    println!("Windows service (run as administrator):");
    println!("  rtmp-relay.exe install [config]   install as a service that starts with Windows, and start it");
    println!("  rtmp-relay.exe uninstall          stop and remove the service");
    println!("  rtmp-relay.exe start | stop       start or stop the service");
    println!("  rtmp-relay.exe status             show whether the service is installed and running");
}

fn main() {
    let result = match parse_args() {
        Cmd::Run(config) => run_console(config),
        Cmd::Service(config) => service::run_as_service(config),
        Cmd::Install(config) => service::install(config),
        Cmd::Uninstall => service::uninstall(),
        Cmd::Start => service::start(),
        Cmd::Stop => service::stop(),
        Cmd::Status => service::status(),
        Cmd::Help => {
            print_help();
            Ok(())
        }
    };
    if let Err(e) = result {
        eprintln!("\nError: {e:#}");
        // When started by double-click the console would close instantly; keep the message visible.
        use std::io::IsTerminal;
        if std::io::stdin().is_terminal() {
            eprintln!("Press Enter to exit.");
            let _ = std::io::stdin().read_line(&mut String::new());
        }
        std::process::exit(1);
    }
}

fn run_console(config: Option<PathBuf>) -> anyhow::Result<()> {
    init_tracing(false);
    let file = data_folder(config)?;
    tracing::info!("data folder: {}", std::env::current_dir()?.display());
    run_blocking(file, None)
}

/// Run the server until it fails or, when `shutdown` is given, until it becomes true.
pub fn run_blocking(config_file: PathBuf, shutdown: Option<tokio::sync::watch::Receiver<bool>>) -> anyhow::Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    let result = rt.block_on(run(config_file, shutdown));
    // Don't let an open connection hold up a service stop.
    rt.shutdown_timeout(Duration::from_secs(5));
    result
}

async fn run(path: PathBuf, shutdown: Option<tokio::sync::watch::Receiver<bool>>) -> anyhow::Result<()> {
    let cfg = load_or_create(&path)?;
    let tls = load_tls(&cfg).await?;
    let st = AppState::new(path, cfg.clone(), tls);

    start_rtmp(st.clone(), &cfg.rtmp_bind).await?;
    start_viewer(st.clone(), &cfg.viewer_bind).await?;
    tokio::spawn(stats_ticker(st.clone()));

    let admin = serve_app(st.clone(), &cfg.admin_bind, web::admin_router(st.clone()), "admin").await?;
    if st.tls.is_none() && !cfg.admin_bind.starts_with("127.") && !cfg.admin_bind.starts_with("[::1]") {
        tracing::warn!("admin panel is reachable from the network over plain HTTP: passwords are sent unencrypted. Set https = true.");
    }
    tracing::info!("admin panel: {}://{}/  (user '{}')", scheme(&st), cfg.admin_bind, cfg.admin_user);
    tracing::info!(
        "OBS -> Server: rtmp://<this-host>:{}/{}  Stream keys: see admin panel",
        cfg.rtmp_bind.rsplit(':').next().unwrap_or("1935"),
        cfg.app_name
    );
    match shutdown {
        Some(mut stop) => {
            tokio::select! {
                r = admin => r?,
                _ = stop.wait_for(|stopping| *stopping) => tracing::info!("stop requested, shutting down"),
            }
        }
        None => admin.await?,
    }
    Ok(())
}
