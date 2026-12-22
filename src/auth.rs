//! Admin sign-in: random session tokens (HttpOnly cookie) and lockout after repeated failures.

use std::{
    collections::HashMap,
    net::IpAddr,
    time::{Duration, Instant},
};

use parking_lot::Mutex;
use rand::{distr::Alphanumeric, Rng};

use crate::limits::ip_key;

pub const COOKIE: &str = "rr_admin";
/// Sessions expire after this long without any activity.
const IDLE: Duration = Duration::from_secs(12 * 3600);
/// Wrong passwords allowed per IP within WINDOW before that IP is locked out for LOCKOUT.
const MAX_FAILS: u32 = 5;
const WINDOW: Duration = Duration::from_secs(15 * 60);
const LOCKOUT: Duration = Duration::from_secs(15 * 60);

struct Fails {
    count: u32,
    first: Instant,
    locked_until: Option<Instant>,
}

#[derive(Default)]
pub struct Auth {
    sessions: Mutex<HashMap<String, Instant>>, // token -> last seen
    fails: Mutex<HashMap<IpAddr, Fails>>,
}

pub enum Check {
    Ok,
    Wrong { remaining: u32 },
    LockedOut { secs: u64 },
}

impl Auth {
    /// Is this IP currently locked out? Returns seconds remaining.
    pub fn locked(&self, ip: IpAddr) -> Option<u64> {
        let now = Instant::now();
        let f = self.fails.lock();
        f.get(&ip_key(ip))
            .and_then(|f| f.locked_until)
            .filter(|t| *t > now)
            .map(|t| (t - now).as_secs().max(1))
    }

    /// Record the result of a sign-in attempt.
    pub fn attempt(&self, ip: IpAddr, success: bool) -> Check {
        if let Some(secs) = self.locked(ip) {
            return Check::LockedOut { secs };
        }
        let ip = ip_key(ip);
        let now = Instant::now();
        let mut fails = self.fails.lock();
        if success {
            fails.remove(&ip);
            return Check::Ok;
        }
        let f = fails.entry(ip).or_insert(Fails { count: 0, first: now, locked_until: None });
        if now - f.first > WINDOW {
            *f = Fails { count: 0, first: now, locked_until: None };
        }
        f.count += 1;
        if f.count >= MAX_FAILS {
            f.locked_until = Some(now + LOCKOUT);
            f.count = 0;
            f.first = now;
            return Check::LockedOut { secs: LOCKOUT.as_secs() };
        }
        // keep the table small
        if fails.len() > 10_000 {
            fails.retain(|_, f| now - f.first < WINDOW || f.locked_until.is_some_and(|t| t > now));
        }
        Check::Wrong { remaining: MAX_FAILS - fails[&ip].count }
    }

    pub fn create_session(&self) -> String {
        let token: String = rand::rng().sample_iter(&Alphanumeric).take(48).map(char::from).collect();
        let mut s = self.sessions.lock();
        let now = Instant::now();
        s.retain(|_, seen| now - *seen < IDLE);
        s.insert(token.clone(), now);
        token
    }

    /// Valid and not idle-expired? Refreshes the idle timer.
    pub fn touch(&self, token: &str) -> bool {
        let mut s = self.sessions.lock();
        let now = Instant::now();
        match s.get_mut(token) {
            Some(seen) if now - *seen < IDLE => {
                *seen = now;
                true
            }
            Some(_) => {
                s.remove(token);
                false
            }
            None => false,
        }
    }

    pub fn end_session(&self, token: &str) {
        self.sessions.lock().remove(token);
    }

    /// Sign everyone out (e.g. after a password change).
    pub fn end_all(&self) {
        self.sessions.lock().clear();
    }
}

/// Read our session cookie from a Cookie header.
pub fn token_from_cookie(header: Option<&str>) -> Option<String> {
    header?
        .split(';')
        .filter_map(|c| c.trim().split_once('='))
        .find(|(k, _)| *k == COOKIE)
        .map(|(_, v)| v.to_string())
        .filter(|v| !v.is_empty())
}

// ---------- password hashing ----------
// Stored as "pbkdf2-sha256$<iterations>$<salt b64>$<hash b64>", so config.toml never holds the
// admin password itself.

use base64::{engine::general_purpose::STANDARD_NO_PAD as B64, Engine};
use ring::{pbkdf2, rand::SecureRandom};
use std::num::NonZeroU32;

const PBKDF2_ITERATIONS: u32 = 210_000; // OWASP recommendation for PBKDF2-HMAC-SHA256

pub fn hash_password(password: &str) -> String {
    let mut salt = [0u8; 16];
    ring::rand::SystemRandom::new().fill(&mut salt).expect("system random number generator");
    let mut out = [0u8; 32];
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA256,
        NonZeroU32::new(PBKDF2_ITERATIONS).unwrap(),
        &salt,
        password.as_bytes(),
        &mut out,
    );
    format!("pbkdf2-sha256${PBKDF2_ITERATIONS}${}${}", B64.encode(salt), B64.encode(out))
}

/// Constant-time check of a password against a stored hash. Slow on purpose (~0.1 s):
/// call it from `spawn_blocking`.
pub fn verify_password(password: &str, stored: &str) -> bool {
    let parts: Vec<&str> = stored.split('$').collect();
    let [scheme, iters, salt, hash] = parts.as_slice() else { return false };
    if *scheme != "pbkdf2-sha256" {
        return false;
    }
    let (Some(iters), Ok(salt), Ok(hash)) = (
        iters.parse::<u32>().ok().and_then(NonZeroU32::new),
        B64.decode(salt),
        B64.decode(hash),
    ) else {
        return false;
    };
    pbkdf2::verify(pbkdf2::PBKDF2_HMAC_SHA256, iters, &salt, password.as_bytes(), &hash).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_hash_round_trip() {
        let h = hash_password("correct horse");
        assert!(verify_password("correct horse", &h));
        assert!(!verify_password("wrong", &h));
        assert!(!verify_password("", ""));
    }

    #[test]
    fn locks_out_after_repeated_failures() {
        let a = Auth::default();
        let ip: IpAddr = "2001:db8::1".parse().unwrap();
        for _ in 0..MAX_FAILS {
            a.attempt(ip, false);
        }
        assert!(matches!(a.attempt(ip, true), Check::LockedOut { .. }));
        // A neighbouring address in the same IPv6 network is the same person.
        assert!(a.locked("2001:db8::2".parse().unwrap()).is_some());
        assert!(a.locked("2001:db8:0:1::1".parse().unwrap()).is_none());
    }
}
