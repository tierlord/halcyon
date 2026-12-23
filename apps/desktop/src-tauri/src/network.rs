//! Notices when the computer woke up or changed networks. Open connections
//! are dead then, but the system does not say so: they just stay silent. So
//! Halcyon connects anew at once instead of waiting for a timeout.

use std::net::{IpAddr, UdpSocket};
use std::time::{Duration, Instant, SystemTime};

use tauri::AppHandle;

const CHECK_EVERY: Duration = Duration::from_secs(5);
/// Clock difference that counts as sleep, well above scheduling hiccups.
const SLEPT: Duration = Duration::from_secs(20);

/// The address this computer currently uses for the internet. "Connecting" a
/// UDP socket only picks a route; nothing is sent. The targets are reserved
/// for documentation. IPv6 counts only without IPv4, because its privacy
/// addresses change regularly while the network stays the same.
fn local_address() -> Option<IpAddr> {
    let route = |bind: &str, target: &str| {
        let socket = UdpSocket::bind(bind).ok()?;
        socket.connect(target).ok()?;
        socket.local_addr().ok().map(|a| a.ip())
    };
    route("0.0.0.0:0", "192.0.2.1:9").or_else(|| route("[::]:0", "[2001:db8::1]:9"))
}

/// What is known about the connection to the outside.
struct Watch {
    address: Option<IpAddr>,
    /// A change happened while there was no network; reconnecting waits.
    pending: bool,
}

impl Watch {
    /// Takes in what is seen now; `true` means: connect anew.
    fn update(&mut self, address: Option<IpAddr>, slept: bool) -> bool {
        let changed = address != self.address;
        self.address = address;
        self.pending |= slept || changed;
        // Without a network there is nothing to connect to yet.
        address.is_some() && std::mem::take(&mut self.pending)
    }
}

pub fn start(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let mut watch = Watch {
            address: local_address(),
            pending: false,
        };
        loop {
            // On Linux the monotonic clock stands still during sleep, the
            // wall clock does not.
            let (wall, steady) = (SystemTime::now(), Instant::now());
            tokio::time::sleep(CHECK_EVERY).await;
            let slept = wall
                .elapsed()
                .is_ok_and(|w| w.saturating_sub(steady.elapsed()) > SLEPT);
            if watch.update(local_address(), slept) {
                tracing::info!(slept, "network changed or computer woke up, reconnecting");
                crate::watch::restart(&app);
                crate::outbox::retry_waiting(&app);
                crate::schedule_flush(&app);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconnects_after_sleep_and_in_a_new_network_only() {
        let home = Some("192.0.2.10".parse().unwrap());
        let train = Some("198.51.100.7".parse().unwrap());
        let mut w = Watch {
            address: home,
            pending: false,
        };
        assert!(!w.update(home, false));
        assert!(w.update(home, true));
        assert!(!w.update(home, false));
        assert!(w.update(train, false));
        // Offline: wait until there is a network, then connect once.
        assert!(!w.update(None, true));
        assert!(!w.update(None, false));
        assert!(w.update(train, false));
        assert!(!w.update(train, false));
    }
}
