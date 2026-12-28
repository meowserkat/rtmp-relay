//! PROXY protocol (v1 text and v2 binary) support, as sent by TCP tunnels and load balancers
//! such as playit.gg, HAProxy, AWS NLB, etc. The header arrives before any TLS/HTTP/RTMP bytes and
//! carries the real client address.
//!
//! Safety rules:
//! * The header is only *honoured* when the direct peer is loopback or a private LAN address
//!   (where a tunnel agent / proxy normally runs). From anywhere else it is stripped but ignored,
//!   so outsiders can't spoof their IP by sending a fake header.
//! * Connections without a header are accepted normally (e.g. you opening the admin page on the LAN).

use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    time::Duration,
};

use tokio::{io::AsyncReadExt, net::TcpStream};

enum Pp {
    /// Header complete: its length in bytes, and the source address if it carried one.
    Done(usize, Option<SocketAddr>),
    More,
    Absent,
    Invalid,
}

const V2_SIG: [u8; 12] = [0x0D, 0x0A, 0x0D, 0x0A, 0x00, 0x0D, 0x0A, 0x51, 0x55, 0x49, 0x54, 0x0A];
const V1_PREFIX: &[u8] = b"PROXY ";
const V1_MAX: usize = 107;

fn parse(b: &[u8]) -> Pp {
    // ---- v2 (binary) ----
    if b.len() < V2_SIG.len() && V2_SIG.starts_with(b) {
        return Pp::More;
    }
    if b.len() >= V2_SIG.len() && b[..12] == V2_SIG {
        if b.len() < 16 {
            return Pp::More;
        }
        if b[12] >> 4 != 2 {
            return Pp::Invalid;
        }
        let total = 16 + u16::from_be_bytes([b[14], b[15]]) as usize;
        if b.len() < total {
            return Pp::More;
        }
        if b[12] & 0x0F == 0 {
            return Pp::Done(total, None); // LOCAL command (health check): no address
        }
        let a = &b[16..total];
        let addr = match b[13] >> 4 {
            1 if a.len() >= 12 => Some(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::new(a[0], a[1], a[2], a[3])),
                u16::from_be_bytes([a[8], a[9]]),
            )),
            2 if a.len() >= 36 => {
                let mut ip = [0u8; 16];
                ip.copy_from_slice(&a[0..16]);
                Some(SocketAddr::new(IpAddr::V6(Ipv6Addr::from(ip)), u16::from_be_bytes([a[32], a[33]])))
            }
            _ => None,
        };
        return Pp::Done(total, addr);
    }

    // ---- v1 (text): "PROXY TCP4 1.2.3.4 5.6.7.8 1111 443\r\n" ----
    let k = b.len().min(V1_PREFIX.len());
    if b[..k] != V1_PREFIX[..k] {
        return Pp::Absent;
    }
    if b.len() < V1_PREFIX.len() {
        return Pp::More;
    }
    let window = &b[..b.len().min(V1_MAX)];
    let Some(end) = window.windows(2).position(|w| w == b"\r\n") else {
        return if b.len() < V1_MAX { Pp::More } else { Pp::Invalid };
    };
    let Ok(line) = std::str::from_utf8(&b[..end]) else {
        return Pp::Invalid;
    };
    let p: Vec<&str> = line.split(' ').collect();
    let addr = if p.len() == 6 && (p[1] == "TCP4" || p[1] == "TCP6") {
        match (p[2].parse::<IpAddr>(), p[4].parse::<u16>()) {
            (Ok(ip), Ok(port)) => Some(SocketAddr::new(ip, port)),
            _ => None,
        }
    } else {
        None
    };
    Pp::Done(end + 2, addr)
}

/// This machine and private LAN ranges: the only peers allowed to tell us the real client address.
pub fn is_local(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v) => v.is_loopback() || v.is_private(),
        IpAddr::V6(v) => v.is_loopback() || (v.segments()[0] & 0xfe00) == 0xfc00,
    }
}

/// Which address a connection counts as, when its header claims `claimed`. Only a local peer is believed.
fn client_addr(enabled: bool, peer: SocketAddr, claimed: Option<SocketAddr>) -> SocketAddr {
    match claimed {
        Some(a) if enabled && is_local(peer.ip()) => a,
        Some(_) if !enabled => {
            tracing::warn!(
                "received a PROXY protocol header from {peer} but 'Accept PROXY protocol' is off; \
                 stripped it and using the tunnel address. Turn the option on to log real viewer IPs."
            );
            peer
        }
        _ => peer,
    }
}

/// Consume a PROXY protocol header if one was sent, and return the client address to use.
///
/// The header is ALWAYS stripped when present, even with `enabled == false`, so a tunnel that sends
/// it while the option is off can't corrupt the TLS/HTTP/RTMP stream ("SSL decode error").
/// The address inside it is only used when `enabled` and the peer is local/LAN.
pub async fn resolve_peer(enabled: bool, s: &mut TcpStream, peer: SocketAddr) -> io::Result<SocketAddr> {
    let fut = async {
        let mut buf = [0u8; 1024];
        loop {
            let n = s.peek(&mut buf).await?;
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "connection closed"));
            }
            match parse(&buf[..n]) {
                Pp::Absent => return Ok(peer),
                Pp::Invalid => return Err(io::Error::new(io::ErrorKind::InvalidData, "malformed PROXY header")),
                Pp::More => {
                    if n == buf.len() {
                        return Err(io::Error::new(io::ErrorKind::InvalidData, "PROXY header too long"));
                    }
                    // peek returns immediately while data is buffered; wait briefly for the rest.
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                Pp::Done(len, addr) => {
                    let mut skip = vec![0u8; len];
                    s.read_exact(&mut skip).await?;
                    return Ok(client_addr(enabled, peer, addr));
                }
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(5), fut)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "timed out waiting for PROXY header"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v1_tcp4() {
        let h = b"PROXY TCP4 203.0.113.9 10.0.0.2 51000 443\r\nGET / HTTP/1.1\r\n";
        match parse(h) {
            Pp::Done(len, Some(a)) => {
                assert_eq!(len, 43);
                assert_eq!(a, "203.0.113.9:51000".parse().unwrap());
            }
            _ => panic!("expected v1 header"),
        }
    }

    #[test]
    fn v2_tcp4() {
        let mut h = V2_SIG.to_vec();
        h.extend_from_slice(&[0x21, 0x11, 0x00, 12, 198, 51, 100, 7, 10, 0, 0, 2, 0xC3, 0x50, 0x01, 0xBB]);
        h.extend_from_slice(b"\x16\x03\x01"); // start of a TLS ClientHello
        match parse(&h) {
            Pp::Done(28, Some(a)) => assert_eq!(a, "198.51.100.7:50000".parse().unwrap()),
            _ => panic!("expected v2 header"),
        }
    }

    #[test]
    fn only_a_local_peer_is_believed() {
        let addr = |s: &str| s.parse::<SocketAddr>().unwrap();
        let claimed = addr("198.51.100.7:5000");
        for local in ["127.0.0.1:1", "192.168.1.9:1", "[::1]:1", "[::ffff:10.0.0.2]:1"] {
            assert_eq!(client_addr(true, addr(local), Some(claimed)), claimed, "{local}");
            assert_eq!(client_addr(false, addr(local), Some(claimed)), addr(local), "{local}");
        }
        for internet in ["203.0.113.9:1", "[2001:db8::1]:1"] {
            assert_eq!(client_addr(true, addr(internet), Some(claimed)), addr(internet), "{internet}");
        }
        assert_eq!(client_addr(true, addr("127.0.0.1:1"), None), addr("127.0.0.1:1"));
    }

    #[test]
    fn absent_and_partial() {
        assert!(matches!(parse(b"\x16\x03\x01\x02"), Pp::Absent)); // TLS
        assert!(matches!(parse(b"GET / HTTP/1.1"), Pp::Absent));
        assert!(matches!(parse(b"POST /api"), Pp::Absent));
        assert!(matches!(parse(b"PRO"), Pp::More));
        assert!(matches!(parse(&V2_SIG[..5]), Pp::More));
    }
}
