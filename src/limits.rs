//! Connection limits: how many connections one address may hold, and how long a connection may stay
//! stuck because the other side stopped reading.

use std::{
    collections::HashMap,
    future::Future,
    io,
    net::{IpAddr, Ipv6Addr},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use parking_lot::Mutex;
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    time::{sleep, Instant, Sleep},
};

/// The address used for counting. One IPv6 customer normally owns a whole /64 network, so counting single
/// IPv6 addresses would let one person start over as often as they like.
pub fn ip_key(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(v) => IpAddr::V6(Ipv6Addr::from(u128::from(v) & !(u64::MAX as u128))),
        v4 => v4,
    }
}

/// Limits simultaneous connections per client address. This computer and LAN addresses are not limited,
/// because tunnels (playit.gg) and reverse proxies bring every viewer in from one local address.
#[derive(Clone)]
pub struct IpSlots {
    max: usize,
    open: Arc<Mutex<HashMap<IpAddr, usize>>>,
}

/// Holds one connection's place; dropping it frees the place.
pub struct IpSlot {
    key: Option<IpAddr>,
    open: Arc<Mutex<HashMap<IpAddr, usize>>>,
}

impl IpSlots {
    pub fn new(max: usize) -> Self {
        Self { max, open: Default::default() }
    }

    pub fn acquire(&self, ip: IpAddr) -> Option<IpSlot> {
        if crate::proxy::is_local(ip) {
            return Some(IpSlot { key: None, open: self.open.clone() });
        }
        let key = ip_key(ip);
        let mut open = self.open.lock();
        let n = open.entry(key).or_insert(0);
        if *n >= self.max {
            return None;
        }
        *n += 1;
        Some(IpSlot { key: Some(key), open: self.open.clone() })
    }
}

impl Drop for IpSlot {
    fn drop(&mut self) {
        let Some(key) = self.key else { return };
        let mut open = self.open.lock();
        if let Some(n) = open.get_mut(&key) {
            *n -= 1;
            if *n == 0 {
                open.remove(&key);
            }
        }
    }
}

/// A socket that fails with `TimedOut` when nothing could be written to it for `max`. Without this, a
/// client that stops reading keeps its connection (and its place among the viewers) forever.
pub struct StallGuard<S> {
    inner: S,
    max: Duration,
    timer: Pin<Box<Sleep>>,
    waiting: bool,
}

impl<S> StallGuard<S> {
    pub fn new(inner: S, max: Duration) -> Self {
        Self { inner, max, timer: Box::pin(sleep(max)), waiting: false }
    }

    fn check<T>(&mut self, cx: &mut Context<'_>, r: Poll<io::Result<T>>) -> Poll<io::Result<T>> {
        if r.is_ready() {
            self.waiting = false;
            return r;
        }
        if !self.waiting {
            self.waiting = true;
            self.timer.as_mut().reset(Instant::now() + self.max);
        }
        match self.timer.as_mut().poll(cx) {
            Poll::Ready(()) => Poll::Ready(Err(io::Error::new(io::ErrorKind::TimedOut, "client stopped reading"))),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for StallGuard<S> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for StallGuard<S> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let r = Pin::new(&mut self.inner).poll_write(cx, buf);
        self.check(cx, r)
    }
    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let r = Pin::new(&mut self.inner).poll_write_vectored(cx, bufs);
        self.check(cx, r)
    }
    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let r = Pin::new(&mut self.inner).poll_flush(cx);
        self.check(cx, r)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let r = Pin::new(&mut self.inner).poll_shutdown(cx);
        self.check(cx, r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[test]
    fn per_address_limit() {
        let slots = IpSlots::new(2);
        let ip: IpAddr = "203.0.113.5".parse().unwrap();
        let a = slots.acquire(ip).unwrap();
        let _b = slots.acquire(ip).unwrap();
        assert!(slots.acquire(ip).is_none());
        assert!(slots.acquire("203.0.113.6".parse().unwrap()).is_some());
        drop(a);
        assert!(slots.acquire(ip).is_some());
        // Tunnels and proxies on this computer or the LAN are not limited.
        let local: Vec<_> = (0..10).map(|_| slots.acquire("127.0.0.1".parse().unwrap())).collect();
        assert!(local.iter().all(|s| s.is_some()));
    }

    #[test]
    fn ipv6_counts_per_network() {
        let k = |s: &str| ip_key(s.parse().unwrap());
        assert_eq!(k("2001:db8:1:2::1"), k("2001:db8:1:2:ffff::9"));
        assert_ne!(k("2001:db8:1:2::1"), k("2001:db8:1:3::1"));
        assert_eq!(k("::ffff:203.0.113.5"), k("203.0.113.5"));
    }

    #[tokio::test]
    async fn stalled_client_is_dropped() {
        let (a, _b) = tokio::io::duplex(16); // nobody reads the other end
        let mut g = StallGuard::new(a, Duration::from_millis(100));
        let e = g.write_all(&[0u8; 64]).await.unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
    }
}
