//! Port of the parts of pkg/utils that the bridge reaches.
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use crate::error::{Error, Result};

/// Lock ignoring poisoning: a panicking holder must not take the bridge down.
pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// MaskEmail returns a PII-light representation of an email suitable for logs:
/// "andrea.cervesato@dontouch.ch" becomes "a***@dontouch.ch".
pub(crate) fn mask_email(email: &str) -> String {
    match email.find('@') {
        Some(at) if at > 0 && at != email.len() - 1 => {
            let first: String = email.chars().take(1).collect();
            format!("{first}***{}", &email[at..])
        }
        _ => "***".to_string(),
    }
}

const SYMBOLS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ-_";

/// RandString with base10/16/36/64 symbols from crypto randomness.
pub(crate) fn rand_string(size: usize, base: u8) -> String {
    let mut b = vec![0u8; size];
    rand::fill(&mut b[..]);
    b.iter()
        .map(|v| SYMBOLS[(v % base) as usize] as char)
        .collect()
}

/// Waiter: the first `done` wins and releases every current and future `wait`.
#[derive(Default)]
pub(crate) struct Waiter {
    state: Mutex<Option<Option<Error>>>,
    cv: Condvar,
}

impl Waiter {
    pub(crate) fn done(&self, err: Option<Error>) {
        let mut state = lock(&self.state);
        if state.is_none() {
            *state = Some(err);
            self.cv.notify_all();
        }
    }

    pub(crate) fn wait(&self) -> Result<()> {
        let mut state = lock(&self.state);
        loop {
            if let Some(result) = state.as_ref() {
                return match result {
                    Some(e) => Err(e.clone()),
                    None => Ok(()),
                };
            }
            state = self.cv.wait(state).unwrap_or_else(PoisonError::into_inner);
        }
    }
}

/// Cancellable one-shot timer, the `time.AfterFunc` the server uses.
pub(crate) struct Timer {
    cancelled: Arc<(Mutex<bool>, Condvar)>,
}

impl Timer {
    pub(crate) fn after(delay: Duration, f: impl FnOnce() + Send + 'static) -> Timer {
        let cancelled = Arc::new((Mutex::new(false), Condvar::new()));
        let c = cancelled.clone();
        std::thread::spawn(move || {
            let (m, cv) = &*c;
            let guard = lock(m);
            let (guard, _) = cv
                .wait_timeout_while(guard, delay, |stopped| !*stopped)
                .unwrap_or_else(PoisonError::into_inner);
            let stopped = *guard;
            drop(guard);
            if !stopped {
                f();
            }
        });
        Timer { cancelled }
    }

    pub(crate) fn stop(&self) {
        let (m, cv) = &*self.cancelled;
        *lock(m) = true;
        cv.notify_all();
    }
}

pub(crate) struct UdpPortPair {
    pub(crate) rtp: UdpSocket,
    pub(crate) rtcp: UdpSocket,
    pub(crate) rtp_port: u16,
    pub(crate) rtcp_port: u16,
}

static PORT_ALLOCATOR: Mutex<()> = Mutex::new(());

/// PortAllocator.GetConsecutiveUDPPorts on 0.0.0.0: an even RTP port and RTP+1.
pub(crate) fn get_consecutive_udp_ports(max_attempts: usize) -> Result<UdpPortPair> {
    let _guard = lock(&PORT_ALLOCATOR);
    let ip = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
    for _ in 0..max_attempts {
        let Ok(temp) = UdpSocket::bind(SocketAddr::new(ip, 0)) else {
            continue;
        };
        let Ok(addr) = temp.local_addr() else {
            continue;
        };
        drop(temp);
        let mut base = addr.port();
        if base % 2 == 1 {
            base -= 1;
        }
        let Ok(rtp) = UdpSocket::bind(SocketAddr::new(ip, base)) else {
            continue;
        };
        let Ok(rtcp) = UdpSocket::bind(SocketAddr::new(ip, base.wrapping_add(1))) else {
            continue;
        };
        return Ok(UdpPortPair {
            rtp,
            rtcp,
            rtp_port: base,
            rtcp_port: base.wrapping_add(1),
        });
    }
    Err(errorf!(
        "failed to allocate consecutive UDP ports after {} attempts",
        max_attempts
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mask_email_cases() {
        for (input, want) in [
            ("andrea.cervesato@dontouch.ch", "a***@dontouch.ch"),
            ("a@b.co", "a***@b.co"),
            ("ä@b.co", "ä***@b.co"),
            ("", "***"),
            ("noatsign", "***"),
            ("@leading.com", "***"),
            ("trailing@", "***"),
        ] {
            assert_eq!(mask_email(input), want, "MaskEmail({input:?})");
        }
    }

    #[test]
    fn rand_string_uses_base() {
        let s = rand_string(32, 16);
        assert_eq!(s.len(), 32);
        assert!(
            s.chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
    }

    #[test]
    fn waiter_first_done_wins() {
        let w = Waiter::default();
        w.done(Some(Error::new("first")));
        w.done(None);
        assert_eq!(w.wait(), Err(Error::new("first")));
    }

    #[test]
    fn consecutive_ports_are_even_and_adjacent() {
        let pair = get_consecutive_udp_ports(10).unwrap();
        assert_eq!(pair.rtp_port % 2, 0);
        assert_eq!(pair.rtcp_port, pair.rtp_port + 1);
    }
}
