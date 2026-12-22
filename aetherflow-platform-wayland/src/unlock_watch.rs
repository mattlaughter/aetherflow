//! Watch for screen unlock so a layer-shell edge strip created while the
//! locker was up can be destroyed and created again.
//!
//! On this Plasma 6 session, KWin owns `org.freedesktop.ScreenSaver` on
//! the session bus and emits `ActiveChanged(false)` on unlock. That is
//! the freedesktop signal GNOME and other desktops implement as well.
//! `org.freedesktop.login1.Session.Unlock` is only a fallback: it needs
//! the system bus and a session path, and not every locker emits it.
//!
//! If neither bus is available the watcher logs once and stays idle.
//! Capture startup never depends on D-Bus.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use tracing::{info, warn};
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::OwnedObjectPath;

/// Wait before the first subscribe retry, for a locker name that is not
/// on the bus yet. Doubles after each failure up to [`RETRY_MAX`], because
/// some desktops never provide a usable unlock signal.
const RETRY_FIRST: Duration = Duration::from_millis(250);
const RETRY_MAX: Duration = Duration::from_secs(30);

/// `stop` and `conn` share one lock so shutdown cannot fall between the
/// watcher checking the flag and publishing its connection. A connection
/// missed that way would never be closed, and `stop` would join forever.
#[derive(Default)]
struct Link {
    stop: bool,
    conn: Option<Connection>,
}

#[derive(Default)]
struct Shared {
    unlocked: AtomicBool,
    link: Mutex<Link>,
    wake: Condvar,
}

impl Shared {
    /// Hand `conn` to `request_stop` so it can close it. False when the
    /// watcher is already stopping and must not start to listen.
    fn publish(&self, conn: &Connection) -> bool {
        let mut link = self.link.lock().unwrap();
        if link.stop {
            return false;
        }
        link.conn = Some(conn.clone());
        true
    }

    fn stopping(&self) -> bool {
        self.link.lock().unwrap().stop
    }

    /// Wait out a retry delay, or less when asked to stop. True to stop.
    fn wait_or_stop(&self, delay: Duration) -> bool {
        let link = self.link.lock().unwrap();
        let (link, _) = self
            .wake
            .wait_timeout_while(link, delay, |link| !link.stop)
            .unwrap();
        link.stop
    }

    fn request_stop(&self) {
        let conn = {
            let mut link = self.link.lock().unwrap();
            link.stop = true;
            link.conn.take()
        };
        self.wake.notify_all();
        if let Some(conn) = conn {
            let _ = conn.close();
        }
    }
}

pub struct UnlockWatch {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl UnlockWatch {
    /// Start the watcher thread. Always succeeds: a missing bus is logged
    /// and `take_unlock` stays false.
    pub fn start() -> Self {
        let shared = Arc::new(Shared::default());
        let thread = {
            let shared = shared.clone();
            thread::Builder::new()
                .name("aetherflow-unlock".into())
                .spawn(move || watch_loop(&shared))
                .ok()
        };
        if thread.is_none() {
            warn!("screen unlock watcher thread failed to start; edge strip will not auto-rearm on unlock");
        }
        Self { shared, thread }
    }

    /// True once per unlock. The capture loop forces a fresh strip.
    pub fn take_unlock(&self) -> bool {
        self.shared.unlocked.swap(false, Ordering::SeqCst)
    }

    pub fn stop(&mut self) {
        self.shared.request_stop();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for UnlockWatch {
    fn drop(&mut self) {
        self.stop();
    }
}

fn next_retry(delay: Duration) -> Duration {
    (delay * 2).min(RETRY_MAX)
}

fn watch_loop(shared: &Shared) {
    let mut delay = RETRY_FIRST;
    // One warning per outage, not one per retry.
    let mut logged_unavailable = false;
    while !shared.stopping() {
        let wait = match attach_and_listen(shared, logged_unavailable) {
            Ok(()) => {
                // Listener ended (bus closed or locker name vanished).
                // Retry unless capture is shutting down.
                delay = RETRY_FIRST;
                logged_unavailable = false;
                RETRY_FIRST
            }
            Err(e) => {
                // Closing the connection to stop also ends up here.
                if !logged_unavailable && !shared.stopping() {
                    logged_unavailable = true;
                    warn!(
                        error = %e,
                        "screen unlock watcher unavailable; edge strip will not auto-rearm on unlock"
                    );
                }
                let wait = delay;
                delay = next_retry(delay);
                wait
            }
        };
        if shared.wait_or_stop(wait) {
            break;
        }
    }
}

/// `quiet` drops the fallback warning on a retry that already logged it.
fn attach_and_listen(shared: &Shared, quiet: bool) -> zbus::Result<()> {
    if let Ok(conn) = Connection::session() {
        if !shared.publish(&conn) {
            return Ok(());
        }
        match listen_screensaver(&conn, shared) {
            Ok(()) => return Ok(()),
            Err(e) => {
                if !quiet && !shared.stopping() {
                    warn!(
                        error = %e,
                        "org.freedesktop.ScreenSaver unlock listen failed; trying login1 Unlock"
                    );
                }
            }
        }
    }

    let conn = Connection::system()?;
    if !shared.publish(&conn) {
        return Ok(());
    }
    listen_login1(&conn, shared)
}

fn listen_screensaver(conn: &Connection, shared: &Shared) -> zbus::Result<()> {
    let proxy = Proxy::new(
        conn,
        "org.freedesktop.ScreenSaver",
        "/ScreenSaver",
        "org.freedesktop.ScreenSaver",
    )?;
    // Fail here if KWin/GNOME has not claimed the name yet.
    let _: bool = proxy.call("GetActive", &())?;
    let signals = proxy.receive_signal("ActiveChanged")?;
    info!(
        bus = "session",
        "screen unlock watcher attached; listening for org.freedesktop.ScreenSaver ActiveChanged"
    );
    for msg in signals {
        if shared.stopping() {
            break;
        }
        let active: bool = match msg.body().deserialize() {
            Ok(v) => v,
            Err(_) => continue,
        };
        if !active {
            shared.unlocked.store(true, Ordering::SeqCst);
        }
    }
    Ok(())
}

fn listen_login1(conn: &Connection, shared: &Shared) -> zbus::Result<()> {
    let session_id = std::env::var("XDG_SESSION_ID").unwrap_or_default();
    if session_id.is_empty() {
        return Err(zbus::Error::Failure(
            "XDG_SESSION_ID is unset; cannot watch login1 Unlock".into(),
        ));
    }
    let manager = Proxy::new(
        conn,
        "org.freedesktop.login1",
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )?;
    let path: OwnedObjectPath = manager.call("GetSession", &session_id)?;
    let proxy = Proxy::new(
        conn,
        "org.freedesktop.login1",
        path.as_str(),
        "org.freedesktop.login1.Session",
    )?;
    let signals = proxy.receive_signal("Unlock")?;
    info!(
        bus = "system",
        session = %path.as_str(),
        "screen unlock watcher attached; listening for org.freedesktop.login1.Session Unlock"
    );
    for _msg in signals {
        if shared.stopping() {
            break;
        }
        shared.unlocked.store(true, Ordering::SeqCst);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    /// Runs with or without a session bus. Without one, the watcher is in
    /// its retry wait instead of connecting, and stop must still return.
    #[test]
    fn stop_returns_while_the_watcher_is_still_connecting() {
        for micros in (0..4000).step_by(100) {
            let (tx, rx) = mpsc::channel();
            thread::spawn(move || {
                let mut watch = UnlockWatch::start();
                thread::sleep(Duration::from_micros(micros));
                watch.stop();
                let _ = tx.send(());
            });
            assert!(
                rx.recv_timeout(Duration::from_secs(3)).is_ok(),
                "stop() hung when called {micros} us after start()"
            );
        }
    }
    #[test]
    fn retry_delay_doubles_up_to_the_cap() {
        let mut delay = RETRY_FIRST;
        let mut total = Duration::ZERO;
        for _ in 0..12 {
            total += delay;
            delay = next_retry(delay);
        }
        assert_eq!(delay, RETRY_MAX);
        // A desktop with no unlock signal: 12 attempts span minutes.
        assert!(total > Duration::from_secs(120));
    }

    #[test]
    fn stop_cuts_a_long_retry_wait_short() {
        let shared = Arc::new(Shared::default());
        let (tx, rx) = mpsc::channel();
        let waiter = shared.clone();
        thread::spawn(move || {
            let _ = tx.send(waiter.wait_or_stop(RETRY_MAX));
        });
        thread::sleep(Duration::from_millis(20));
        shared.request_stop();
        assert_eq!(rx.recv_timeout(Duration::from_secs(3)), Ok(true));
    }
}
