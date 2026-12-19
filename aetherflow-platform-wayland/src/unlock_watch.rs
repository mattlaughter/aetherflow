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
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use tracing::{info, warn};
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::OwnedObjectPath;

/// How long the watcher sleeps between subscribe retries when the locker
/// name is not on the bus yet, and between shutdown polls.
const RETRY: Duration = Duration::from_millis(250);

pub struct UnlockWatch {
    unlocked: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    conn: Arc<Mutex<Option<Connection>>>,
    thread: Option<JoinHandle<()>>,
}

impl UnlockWatch {
    /// Start the watcher thread. Always succeeds: a missing bus is logged
    /// and `take_unlock` stays false.
    pub fn start() -> Self {
        let unlocked = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let conn = Arc::new(Mutex::new(None));
        let thread = {
            let unlocked = unlocked.clone();
            let stop = stop.clone();
            let conn = conn.clone();
            thread::Builder::new()
                .name("aetherflow-unlock".into())
                .spawn(move || watch_loop(unlocked, stop, conn))
                .ok()
        };
        if thread.is_none() {
            warn!("screen unlock watcher thread failed to start; edge strip will not auto-rearm on unlock");
        }
        Self {
            unlocked,
            stop,
            conn,
            thread,
        }
    }

    /// True once per unlock. The capture loop forces a fresh strip.
    pub fn take_unlock(&self) -> bool {
        self.unlocked.swap(false, Ordering::SeqCst)
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(conn) = self.conn.lock().unwrap().take() {
            let _ = conn.close();
        }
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

fn watch_loop(
    unlocked: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    conn_slot: Arc<Mutex<Option<Connection>>>,
) {
    let mut logged_unavailable = false;
    while !stop.load(Ordering::SeqCst) {
        match attach_and_listen(&unlocked, &stop, &conn_slot) {
            Ok(()) => {
                // Listener ended (bus closed or locker name vanished).
                // Retry unless capture is shutting down.
            }
            Err(e) => {
                if !logged_unavailable {
                    logged_unavailable = true;
                    warn!(
                        error = %e,
                        "screen unlock watcher unavailable; edge strip will not auto-rearm on unlock"
                    );
                }
            }
        }
        if stop.load(Ordering::SeqCst) {
            break;
        }
        thread::sleep(RETRY);
    }
}

fn attach_and_listen(
    unlocked: &AtomicBool,
    stop: &AtomicBool,
    conn_slot: &Mutex<Option<Connection>>,
) -> zbus::Result<()> {
    if let Ok(conn) = Connection::session() {
        *conn_slot.lock().unwrap() = Some(conn.clone());
        match listen_screensaver(&conn, unlocked, stop) {
            Ok(()) => return Ok(()),
            Err(e) => {
                warn!(
                    error = %e,
                    "org.freedesktop.ScreenSaver unlock listen failed; trying login1 Unlock"
                );
            }
        }
    }

    let conn = Connection::system()?;
    *conn_slot.lock().unwrap() = Some(conn.clone());
    listen_login1(&conn, unlocked, stop)
}

fn listen_screensaver(
    conn: &Connection,
    unlocked: &AtomicBool,
    stop: &AtomicBool,
) -> zbus::Result<()> {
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
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let active: bool = match msg.body().deserialize() {
            Ok(v) => v,
            Err(_) => continue,
        };
        if !active {
            unlocked.store(true, Ordering::SeqCst);
        }
    }
    Ok(())
}

fn listen_login1(
    conn: &Connection,
    unlocked: &AtomicBool,
    stop: &AtomicBool,
) -> zbus::Result<()> {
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
        if stop.load(Ordering::SeqCst) {
            break;
        }
        unlocked.store(true, Ordering::SeqCst);
    }
    Ok(())
}
