//! Wayland/wlroots input driver — C + libwayland backend.
//!
//! This crate wraps the AetherWayland C driver (in `c/`) which speaks
//! directly to `libwayland-client` and the generated wlr-protocol code.
//! We intentionally do NOT depend on the `wayland-protocols`/
//! `wayland-protocols-wlr` Rust crates: their generated module layout has
//! repeatedly changed across releases and broken this crate. The C driver
//! is compiled from vendored protocol XML via `wayland-scanner` in
//! `build.rs`, so it is immune to upstream Rust-binding churn.
//!
//! STATUS (M1 + M2 complete): all four `aetherflow_platform` traits are
//! implemented for real against a live Hyprland/wlroots session on this
//! machine, not stubbed:
//!
//! - `InputInject`: virtual pointer (motion/button/scroll) and virtual
//!   keyboard (key events + keymap upload). `release_all()` tracks held
//!   keys/buttons in the Rust layer and really releases them.
//! - `InputCapture`: creates a genuine layer-shell surface (anchored +
//!   committed with a transparent SHM buffer so wlroots actually maps it),
//!   binds `wl_pointer` enter/leave listeners, and streams `CaptureEvent`s
//!   over a channel from a dedicated dispatch thread. On real edge entry it
//!   also locks the physical cursor (`zwp_pointer_constraints_v1`) and
//!   streams `CaptureEvent::Motion` deltas via `zwp_relative_pointer_v1` --
//!   this is what lets AetherFlow keep forwarding mouse movement past the
//!   physical screen edge instead of just detecting the crossing. While the
//!   pointer is captured, compositor keyboard shortcuts are inhibited on
//!   that surface (`zwp_keyboard_shortcuts_inhibit_manager_v1`) and the
//!   inhibitor is destroyed when control returns. If the compositor then
//!   closes that surface (KWin does this when the screen locker starts),
//!   drops the pointer lock for good, or changes outputs, capture returns
//!   to the uncaptured state and a fresh layer-shell strip is created.
//!   A strip created while the locker is still up can stay mapped after
//!   unlock and receive no pointer events; unlock therefore forces that
//!   same destroy-and-recreate even when KWin never sent `closed`.
//!   Verified
//!   live end-to-end: a `WaylandInjector` on a *separate* Wayland
//!   connection driving the real cursor down to the anchored edge produces
//!   `CaptureEvent::Enter`, then injected motion while locked produces a
//!   matching stream of `CaptureEvent::Motion` events (confirmed exact
//!   delta match in isolated C-level testing, and 20 real Motion events
//!   with correct accumulated totals through the full Rust stack). NOTE:
//!   on this desktop (Omarchy/Hyprland) transient overlay layers --
//!   notification popups, the on-screen keyboard panel, app launcher --
//!   can render above our capture surface and swallow pointer focus; this
//!   is expected desktop behavior, not a driver bug.
//! - `Clipboard`: real read/write/watch via `zwlr_data_control_manager_v1`,
//!   on its own dedicated connection + dispatch thread. Verified both
//!   directions against the system clipboard independently (`wl-copy`/
//!   `wl-paste`), plus same-process write-then-read round trips.
//!
//! KNOWN LIMITATION: `WaylandCapture::event_stream()` can only be called
//! once per capture instance -- its `mpsc` receiver is `take()`n on first
//! call and returns `None` afterward. Fine for the current single-consumer
//! usage; would need a broadcast channel if multiple consumers are ever
//! required.
//!
//! HARD-WON LESSONS (worth reading before touching edge_capture.c /
//! virtual_keyboard.c again):
//! - `zwp_virtual_keyboard_v1.key()` is a protocol violation without a
//!   prior `keymap()` upload; wlroots compositors don't necessarily reject
//!   it loudly -- on Hyprland it silently corrupted subsequent seat input
//!   (virtual-pointer motion stopped moving the cursor at all, no error).
//!   `aether_keyboard_create()` now uploads a default "us" XKB keymap via
//!   libxkbcommon automatically so this can't be forgotten.
//! - `zwp_virtual_keyboard_v1_keymap()`'s C binding argument order is
//!   `(format, fd, size)`, not `(format, size, fd)` -- getting this backward
//!   compiles fine (both are integer-ish types) but produces "dup failed:
//!   Bad file descriptor" at runtime because `size` gets passed as if it
//!   were the fd.
//! - A `wl_pointer` listener can receive a synthetic `enter` at the
//!   sentinel position `(-1, -1)` the instant it's attached via
//!   `wl_seat_get_pointer()`, paired with an immediate `leave` -- observed
//!   on Hyprland. This isn't a real edge crossing; `edge_capture.c` filters
//!   it out so callers only ever see genuine Enter/Leave pairs.
//! - Virtual-pointer motion events fired back-to-back with no real time
//!   between them can land on the same millisecond timestamp and get
//!   coalesced/dropped by the compositor; callers driving many synthetic
//!   moves in a loop should pace them with a few ms of real delay.

use aetherflow_platform::{
    CaptureEvent, Clipboard, ClipboardChange, Edge, EventStream, InputCapture, InputInject,
    KeyState, MouseButton, MouseButtonState,
};
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use futures::stream;
use std::collections::HashSet;
use std::os::raw::c_void;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use tokio_stream::wrappers::UnboundedReceiverStream;
use tracing::{info, warn};

#[cfg(target_os = "linux")]
mod unlock_watch;

// ============================================================================
// Raw FFI to the C driver (c/ + build.rs)
// ============================================================================

#[repr(C)]
struct CtxOpaque {
    _private: [u8; 0],
}
#[repr(C)]
struct PointerOpaque {
    _private: [u8; 0],
}
#[repr(C)]
struct KeyboardOpaque {
    _private: [u8; 0],
}
#[repr(C)]
struct EdgeCaptureOpaque {
    _private: [u8; 0],
}

/// Mirrors C's `struct AetherMonitorInfo` (aether_wayland.h) field-for-field --
/// layout must stay in exact sync with the C definition.
#[repr(C)]
struct AetherMonitorInfoRaw {
    id: u32,
    name: [std::os::raw::c_char; 64],
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    is_primary: bool,
}

extern "C" {
    fn aether_wayland_connect() -> *mut CtxOpaque;
    fn aether_wayland_disconnect(ctx: *mut CtxOpaque);

    fn aether_wayland_has_virtual_pointer(ctx: *const CtxOpaque) -> bool;
    fn aether_wayland_has_virtual_keyboard(ctx: *const CtxOpaque) -> bool;
    fn aether_wayland_has_layer_shell(ctx: *const CtxOpaque) -> bool;
    fn aether_wayland_has_pointer_constraints(ctx: *const CtxOpaque) -> bool;
    fn aether_wayland_has_keyboard_shortcuts_inhibit(ctx: *const CtxOpaque) -> bool;

    // Multi-monitor query: real compositor-reported layout via
    // wl_output + zxdg_output_v1 (see AetherMonitorInfo below), captured
    // during aether_wayland_connect()'s registry roundtrips.
    fn aether_wayland_get_monitors(
        ctx: *const CtxOpaque,
        out: *mut AetherMonitorInfoRaw,
        max_monitors: i32,
    ) -> i32;
    fn aether_wayland_output_epoch(ctx: *const CtxOpaque) -> u32;

    fn aether_pointer_create(ctx: *mut CtxOpaque) -> *mut PointerOpaque;
    fn aether_pointer_destroy(ptr: *mut PointerOpaque);
    fn aether_pointer_motion(ptr: *mut PointerOpaque, time: u32, dx: f64, dy: f64);
    fn aether_pointer_motion_absolute(
        ptr: *mut PointerOpaque,
        time: u32,
        x: u32,
        y: u32,
        x_extent: u32,
        y_extent: u32,
    );
    fn aether_pointer_button(ptr: *mut PointerOpaque, time: u32, button: u32, pressed: bool);
    fn aether_pointer_axis(ptr: *mut PointerOpaque, time: u32, dx: f64, dy: f64);
    fn aether_pointer_frame(ptr: *mut PointerOpaque);

    fn aether_keyboard_create(ctx: *mut CtxOpaque) -> *mut KeyboardOpaque;
    fn aether_keyboard_destroy(kb: *mut KeyboardOpaque);
    fn aether_keyboard_key(kb: *mut KeyboardOpaque, time: u32, key: u32, pressed: bool);
    fn aether_keyboard_set_numlock(kb: *mut KeyboardOpaque, on: bool);
    fn aether_keyboard_set_layout(
        kb: *mut KeyboardOpaque,
        layout: *const i8,
        variant: *const i8,
    ) -> bool;
    fn aether_keyboard_set_locked_modifiers(kb: *mut KeyboardOpaque, num_lock: bool, caps_lock: bool);
    #[allow(dead_code)]
    fn aether_keyboard_upload_keymap(kb: *mut KeyboardOpaque, data: *const u8, size: u32) -> bool;

    fn aether_edge_capture_create() -> *mut EdgeCaptureOpaque;
    fn aether_edge_capture_destroy(ec: *mut EdgeCaptureOpaque);
    fn aether_edge_capture_enter_fraction(ec: *const EdgeCaptureOpaque, out: *mut f64) -> bool;
    fn aether_edge_capture_release_at(ec: *mut EdgeCaptureOpaque, ctx: *mut CtxOpaque, along_frac: f64);
    fn aether_edge_capture_start(
        ec: *mut EdgeCaptureOpaque,
        ctx: *mut CtxOpaque,
        edge: u32,
        output_id: u32,
        callback: extern "C" fn(bool, i32, *mut c_void),
        user_data: *mut c_void,
    ) -> bool;
    fn aether_edge_capture_watch_button(
        ec: *mut EdgeCaptureOpaque,
        callback: extern "C" fn(u32, bool, *mut c_void),
        user_data: *mut c_void,
    );
    fn aether_edge_capture_watch_axis(
        ec: *mut EdgeCaptureOpaque,
        callback: extern "C" fn(f64, f64, *mut c_void),
        user_data: *mut c_void,
    );
    fn aether_edge_capture_watch_key(
        ec: *mut EdgeCaptureOpaque,
        ctx: *mut CtxOpaque,
        callback: extern "C" fn(u32, bool, *mut c_void),
        user_data: *mut c_void,
    );
    fn aether_edge_capture_watch_modifiers(
        ec: *mut EdgeCaptureOpaque,
        ctx: *mut CtxOpaque,
        callback: extern "C" fn(bool, bool, *mut c_void),
        user_data: *mut c_void,
    );
    // NOTE: aether_wayland_dispatch() (blocking variant) exists in the C API
    // but is intentionally not bound here -- dispatch_timeout() below is used
    // everywhere so background threads can observe a shutdown flag instead of
    // blocking indefinitely on wl_display_dispatch().
    fn aether_wayland_dispatch_timeout(ctx: *mut CtxOpaque, timeout_ms: i32) -> i32;
    fn aether_edge_capture_lock_pointer(
        ec: *mut EdgeCaptureOpaque,
        ctx: *mut CtxOpaque,
        motion_cb: extern "C" fn(f64, f64, *mut c_void),
        user_data: *mut c_void,
    ) -> bool;
    fn aether_edge_capture_unlock_pointer(ec: *mut EdgeCaptureOpaque);
    fn aether_edge_capture_set_shortcuts_inhibited(
        ec: *mut EdgeCaptureOpaque,
        ctx: *mut CtxOpaque,
        inhibited: bool,
    ) -> i32;
    fn aether_edge_capture_has_keyboard_focus(ec: *const EdgeCaptureOpaque) -> bool;
    fn aether_edge_capture_set_lost_callback(
        ec: *mut EdgeCaptureOpaque,
        callback: extern "C" fn(i32, i32, *mut c_void),
        user_data: *mut c_void,
    );
    fn aether_edge_capture_strip_closed(ec: *const EdgeCaptureOpaque) -> bool;
    fn aether_edge_capture_rearm(ec: *mut EdgeCaptureOpaque, ctx: *mut CtxOpaque, output_id: u32) -> bool;
    fn aether_edge_capture_rearm_mapped(
        output_id: u32,
        output_bound: bool,
        surf_w: u32,
        surf_h: u32,
        closed: bool,
    ) -> bool;
    fn aether_edge_capture_output_id(ec: *const EdgeCaptureOpaque) -> u32;
    fn aether_edge_capture_configured_size(
        ec: *const EdgeCaptureOpaque,
        width: *mut u32,
        height: *mut u32,
    );
    #[cfg(test)]
    fn aether_wayland_output_epoch_next(
        epoch: u32,
        global_add_or_remove: bool,
        value_changed: bool,
    ) -> u32;
    // NOTE: aether_edge_capture_is_locked() exists in the C API but isn't
    // needed on the Rust side -- lock/unlock calls are driven entirely by
    // the Enter/Leave trampoline, which doesn't need to query lock state.
}

/// Matches `enum aether_capture_lost_reason` in aether_wayland.h.
const AETHER_CAPTURE_LOST_LAYER_CLOSED: i32 = 1;
const AETHER_CAPTURE_LOST_LOCK: i32 = 2;
const AETHER_CAPTURE_LOST_INHIBITOR: i32 = 3;

/// Debug/smoke-test helper: connects, queries real monitor geometry via
/// aether_wayland_get_monitors(), disconnects, and returns it in a form
/// that doesn't require exposing any of the crate's internal FFI types.
/// Not used by the production capture path (see `capture::VirtualDesktopLayout`
/// for that) -- this exists purely so `examples/monitor_smoke.rs` can print
/// what the compositor actually reports, for comparison against
/// `hyprctl monitors -j` or equivalent.
#[cfg(target_os = "linux")]
pub fn wayland_debug_get_monitors() -> Vec<(u32, String, i32, i32, i32, i32, bool)> {
    const MAX_MONITORS: usize = 16;
    unsafe {
        let ctx = aether_wayland_connect();
        if ctx.is_null() {
            return Vec::new();
        }

        let mut raw: [AetherMonitorInfoRaw; MAX_MONITORS] = std::mem::zeroed();
        let count = aether_wayland_get_monitors(ctx, raw.as_mut_ptr(), MAX_MONITORS as i32);

        let result = if count > 0 {
            raw[..count as usize]
                .iter()
                .map(|m| {
                    let name = std::ffi::CStr::from_ptr(m.name.as_ptr())
                        .to_string_lossy()
                        .into_owned();
                    (m.id, name, m.x, m.y, m.width, m.height, m.is_primary)
                })
                .collect()
        } else {
            Vec::new()
        };

        aether_wayland_disconnect(ctx);
        result
    }
}

// SAFETY: the C driver's Wayland objects are only ever touched from the
// thread that owns the `WaylandInjector`; we serialize all access behind
// a `Mutex` so `Send + Sync` is upheld at the Rust boundary.
struct RawState {
    ctx: *mut CtxOpaque,
    pointer: *mut PointerOpaque,
    keyboard: *mut KeyboardOpaque,
    held_keys: HashSet<u32>,
    held_buttons: HashSet<u32>,
    /// client_span / host_span. 1.0 until Enter tells us both sizes.
    motion_scale: f64,
    scale_rem_x: f64,
    scale_rem_y: f64,
    /// Set by `enter_at`; while `Some`, motion is tracked so we notice the
    /// pointer being pushed back over the edge it came in on.
    entry: Option<EntryTrack>,
    return_tx: mpsc::UnboundedSender<i32>,
    /// User setting: compensate Mac pointer acceleration at all.
    flatten_setting: bool,
    /// Whether the host's motion carries a Mac acceleration curve. True
    /// until the handshake says otherwise, which keeps the old behaviour
    /// for peers that predate `Hello.platform`.
    host_flattens: bool,
    /// Last number-pad choice. A layout upload replaces the XKB state, so
    /// the lock has to be applied again.
    numpad: bool,
}
unsafe impl Send for RawState {}

/// Tracks where the pointer is on this machine after being handed over,
/// in the compositor's bounding box, so a push back over the entry edge
/// can be detected without asking the compositor for the pointer position.
struct EntryTrack {
    /// The *host's* crossed edge: 0=Right, 1=Left, 2=Top, 3=Bottom.
    host_edge: i32,
    x: f64,
    y: f64,
    x_extent: f64,
    y_extent: f64,
}

impl EntryTrack {
    /// Applies a motion. Returns the fraction (0..=10000) along the entry
    /// edge if the pointer was pushed back over it.
    fn apply(&mut self, dx: f64, dy: f64) -> Option<i32> {
        self.x += dx;
        self.y += dy;
        // The entry edge is opposite the host's crossed edge.
        let over = match self.host_edge {
            0 => self.x < 0.0,
            1 => self.x > self.x_extent - 1.0,
            2 => self.y > self.y_extent - 1.0,
            _ => self.y < 0.0,
        };
        if over {
            let along = match self.host_edge {
                0 | 1 => self.y / self.y_extent,
                _ => self.x / self.x_extent,
            };
            return Some((along.clamp(0.0, 1.0) * 10_000.0).round() as i32);
        }
        self.x = self.x.clamp(0.0, self.x_extent - 1.0);
        self.y = self.y.clamp(0.0, self.y_extent - 1.0);
        None
    }
}

/// Whether a host of this OS sends motion that carries a Mac acceleration
/// curve. An empty name is a peer that predates `Hello.platform`, which
/// kept the flattening, so it still gets it.
fn platform_flattens(platform: &str) -> bool {
    platform.is_empty() || platform == "macos"
}

/// Releases every held key/button on the virtual devices.
fn release_held(state: &mut RawState) {
    let time = current_time_ms();
    if !state.pointer.is_null() {
        let held: Vec<u32> = state.held_buttons.drain().collect();
        for code in held {
            unsafe { aether_pointer_button(state.pointer, time, code, false) };
        }
        unsafe { aether_pointer_frame(state.pointer) };
    }
    if !state.keyboard.is_null() {
        let held: Vec<u32> = state.held_keys.drain().collect();
        for key in held {
            unsafe { aether_keyboard_key(state.keyboard, time, key, false) };
        }
    }
}

fn current_time_ms() -> u32 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u32)
        .unwrap_or(0)
}

fn button_code(button: MouseButton) -> u32 {
    // Linux evdev BTN_* codes, as expected by zwlr_virtual_pointer_v1.
    match button {
        MouseButton::Left => 0x110,
        MouseButton::Right => 0x111,
        MouseButton::Middle => 0x112,
        MouseButton::Extra(code) => code,
    }
}

/// Inverse of [`button_code`], for the capture side's wl_pointer button
/// events (which already arrive as the same evdev BTN_* codes).
fn evdev_button_to_platform(code: u32) -> MouseButton {
    match code {
        0x110 => MouseButton::Left,
        0x111 => MouseButton::Right,
        0x112 => MouseButton::Middle,
        other => MouseButton::Extra(other),
    }
}

/// Maps a host-edge crossing fraction onto the opposite edge of this
/// machine's layout. Returns absolute coordinates in the compositor's
/// bounding box, which is what `motion_absolute` wants as (x, y, extents).
fn entry_warp(ctx: *const CtxOpaque, along_bp: i32, host_edge: i32) -> Result<(u32, u32, u32, u32)> {
    const MAX_MONITORS: usize = 16;
    let mut raw: [AetherMonitorInfoRaw; MAX_MONITORS] = unsafe { std::mem::zeroed() };
    let count = unsafe { aether_wayland_get_monitors(ctx, raw.as_mut_ptr(), MAX_MONITORS as i32) };
    if count <= 0 {
        anyhow::bail!("no monitors to place the entry cursor on");
    }
    let monitors = &raw[..count as usize];
    let min_x = monitors.iter().map(|m| m.x).min().unwrap_or(0);
    let min_y = monitors.iter().map(|m| m.y).min().unwrap_or(0);
    let max_x = monitors.iter().map(|m| m.x + m.width).max().unwrap_or(1);
    let max_y = monitors.iter().map(|m| m.y + m.height).max().unwrap_or(1);
    let x_extent = (max_x - min_x).max(1) as u32;
    let y_extent = (max_y - min_y).max(1) as u32;
    let frac = (along_bp.clamp(0, 10_000) as f64) / 10_000.0;
    let inset = 8i32;

    // Host crossed its right edge → we sit to the host's right → enter on our left.
    let mon = match host_edge {
        0 => monitors.iter().min_by_key(|m| m.x),
        1 => monitors.iter().max_by_key(|m| m.x + m.width),
        2 => monitors.iter().max_by_key(|m| m.y + m.height),
        3 => monitors.iter().min_by_key(|m| m.y),
        _ => monitors.iter().min_by_key(|m| m.x),
    }
    .ok_or_else(|| anyhow!("empty monitor list"))?;

    let (abs_x, abs_y) = match host_edge {
        1 => (
            mon.x + mon.width - inset,
            mon.y + (frac * (mon.height as f64 - 1.0)) as i32,
        ),
        2 => (
            mon.x + (frac * (mon.width as f64 - 1.0)) as i32,
            mon.y + mon.height - inset,
        ),
        3 => (
            mon.x + (frac * (mon.width as f64 - 1.0)) as i32,
            mon.y + inset,
        ),
        _ => (
            mon.x + inset,
            mon.y + (frac * (mon.height as f64 - 1.0)) as i32,
        ),
    };
    let abs_x = abs_x.clamp(mon.x + 1, (mon.x + mon.width - 2).max(mon.x + 1));
    let abs_y = abs_y.clamp(mon.y + 1, (mon.y + mon.height - 2).max(mon.y + 1));
    let rel_x = (abs_x - min_x).max(0) as u32;
    let rel_y = (abs_y - min_y).max(0) as u32;
    Ok((rel_x.min(x_extent.saturating_sub(1)), rel_y.min(y_extent.saturating_sub(1)), x_extent, y_extent))
}

/// Same fraction of the crossed edge should take the same hand movement.
/// Left/right crossings compare heights; top/bottom compare widths. One
/// factor on both axes so a diagonal stays a diagonal.
fn client_motion_scale(ctx: *const CtxOpaque, host_edge: i32, host_w: i32, host_h: i32) -> f64 {
    const MAX_MONITORS: usize = 16;
    let mut raw: [AetherMonitorInfoRaw; MAX_MONITORS] = unsafe { std::mem::zeroed() };
    let count = unsafe { aether_wayland_get_monitors(ctx, raw.as_mut_ptr(), MAX_MONITORS as i32) };
    if count <= 0 {
        return 1.0;
    }
    let monitors = &raw[..count as usize];
    let mon = match host_edge {
        0 => monitors.iter().min_by_key(|m| m.x),
        1 => monitors.iter().max_by_key(|m| m.x + m.width),
        2 => monitors.iter().max_by_key(|m| m.y + m.height),
        3 => monitors.iter().min_by_key(|m| m.y),
        _ => monitors.iter().min_by_key(|m| m.x),
    };
    let Some(mon) = mon else { return 1.0 };
    let (host_span, client_span) = match host_edge {
        2 | 3 => (host_w, mon.width),
        _ => (host_h, mon.height),
    };
    if host_span <= 0 || client_span <= 0 {
        1.0
    } else {
        client_span as f64 / host_span as f64
    }
}

/// Mac reports post-acceleration deltas. A flat pointer should not keep
/// that curve. Slow events (a few pixels) pass through; larger ones are
/// pulled back toward a linear slope.
fn flatten_mac_accel(dx: i32, dy: i32) -> (f64, f64) {
    let x = dx as f64;
    let y = dy as f64;
    let mag = (x * x + y * y).sqrt();
    if mag <= 6.0 {
        return (x, y);
    }
    let linear = 6.0 + (mag - 6.0) * 0.62;
    let scale = linear / mag;
    (x * scale, y * scale)
}

// ============================================================================
// WaylandInjector: implements aetherflow_platform::InputInject
// ============================================================================

pub struct WaylandInjector {
    state: Mutex<RawState>,
    return_rx: Mutex<Option<mpsc::UnboundedReceiver<i32>>>,
    pub protocols: AvailableProtocols,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct AvailableProtocols {
    pub virtual_pointer: bool,
    pub virtual_keyboard: bool,
    pub layer_shell: bool,
    pub pointer_constraints: bool,
}

impl WaylandInjector {
    /// Connect to the compositor and bind whichever of the required
    /// protocols it advertises. Never fails just because a protocol is
    /// missing -- callers should check `self.protocols` and degrade
    /// gracefully.
    pub fn connect() -> Result<Self> {
        let ctx = unsafe { aether_wayland_connect() };
        if ctx.is_null() {
            return Err(anyhow!("failed to connect to Wayland display"));
        }

        let protocols = unsafe {
            AvailableProtocols {
                virtual_pointer: aether_wayland_has_virtual_pointer(ctx),
                virtual_keyboard: aether_wayland_has_virtual_keyboard(ctx),
                layer_shell: aether_wayland_has_layer_shell(ctx),
                pointer_constraints: aether_wayland_has_pointer_constraints(ctx),
            }
        };

        if !protocols.virtual_pointer {
            warn!("compositor did not advertise zwlr_virtual_pointer_manager_v1; pointer injection disabled");
        }
        if !protocols.virtual_keyboard {
            warn!("compositor did not advertise zwp_virtual_keyboard_manager_v1; key injection disabled");
        }
        info!(?protocols, "connected to Wayland compositor");

        let pointer = if protocols.virtual_pointer {
            unsafe { aether_pointer_create(ctx) }
        } else {
            std::ptr::null_mut()
        };
        let keyboard = if protocols.virtual_keyboard {
            unsafe { aether_keyboard_create(ctx) }
        } else {
            std::ptr::null_mut()
        };
        if !keyboard.is_null() {
            // Install default is on. A machine with no number pad still
            // types digits from the other computer's pad. The window can
            // turn this off before the first key.
            unsafe { aether_keyboard_set_numlock(keyboard, true) };
        }

        let (return_tx, return_rx) = mpsc::unbounded_channel();
        Ok(Self {
            state: Mutex::new(RawState {
                ctx,
                pointer,
                keyboard,
                held_keys: HashSet::new(),
                held_buttons: HashSet::new(),
                motion_scale: 1.0,
                scale_rem_x: 0.0,
                scale_rem_y: 0.0,
                entry: None,
                return_tx,
                flatten_setting: true,
                host_flattens: true,
                numpad: true,
            }),
            return_rx: Mutex::new(Some(return_rx)),
            protocols,
        })
    }

    /// Turn the number pad on or off for this session. On means keypad
    /// keys type digits. Off leaves them as navigation keys. Missing
    /// config means on.
    pub fn set_numpad(&self, on: bool) {
        let mut state = self.state.lock().unwrap();
        state.numpad = on;
        if !state.keyboard.is_null() {
            unsafe { aether_keyboard_set_numlock(state.keyboard, on) };
        }
    }

    /// Current monitors in logical layout coordinates. For an injector
    /// that places the pointer itself but has no compositor connection of
    /// its own (uinput).
    pub fn monitor_rects(&self) -> Vec<aetherflow_platform::entry::Rect> {
        const MAX_MONITORS: usize = 16;
        let state = self.state.lock().unwrap();
        if state.ctx.is_null() {
            return Vec::new();
        }
        let mut raw: [AetherMonitorInfoRaw; MAX_MONITORS] = unsafe { std::mem::zeroed() };
        let count = unsafe { aether_wayland_get_monitors(state.ctx, raw.as_mut_ptr(), MAX_MONITORS as i32) };
        raw[..count.max(0) as usize]
            .iter()
            .filter(|m| m.width > 0 && m.height > 0)
            .map(|m| aetherflow_platform::entry::Rect {
                x: m.x as f64,
                y: m.y as f64,
                w: m.width as f64,
                h: m.height as f64,
            })
            .collect()
    }

    fn upload_layout(&self, layout: &str) -> bool {
        let (base, variant) = match aetherflow_platform::keyboard_layout::split_owned(layout) {
            Some(pair) => pair,
            None => return false,
        };
        let Ok(base_c) = std::ffi::CString::new(base) else {
            return false;
        };
        let Ok(variant_c) = std::ffi::CString::new(variant) else {
            return false;
        };
        let state = self.state.lock().unwrap();
        if state.keyboard.is_null() {
            return false;
        }
        let ok = unsafe {
            aether_keyboard_set_layout(
                state.keyboard,
                base_c.as_ptr(),
                variant_c.as_ptr(),
            )
        };
        if ok {
            unsafe { aether_keyboard_set_numlock(state.keyboard, state.numpad) };
        }
        ok
    }
}

impl WaylandInjector {
    /// Turns Mac-acceleration compensation on or off. On (the default)
    /// only takes effect when the host is a Mac, or does not say.
    pub fn set_flatten_mac_accel(&self, on: bool) {
        self.state.lock().unwrap().flatten_setting = on;
    }
}

impl Drop for WaylandInjector {
    fn drop(&mut self) {
        // A poisoned lock during process teardown must not panic again.
        // panic-in-cleanup is an abort -- see WaylandClipboard::drop, which
        // hit this same failure mode. Recover the guard instead of
        // unwrapping so the FFI teardown below still runs.
        let state = match self.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        };
        unsafe {
            if !state.pointer.is_null() {
                aether_pointer_destroy(state.pointer);
            }
            if !state.keyboard.is_null() {
                aether_keyboard_destroy(state.keyboard);
            }
            if !state.ctx.is_null() {
                aether_wayland_disconnect(state.ctx);
            }
        }
    }
}

#[async_trait]
impl InputInject for WaylandInjector {
    fn set_keyboard_layout(&self, layout: &str) -> bool {
        self.upload_layout(layout)
    }

    async fn move_rel(&self, dx: i32, dy: i32) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        if state.pointer.is_null() {
            return Err(anyhow!("virtual pointer not available on this compositor"));
        }
        // Mac deltas are already accelerated. This machine's pointer is
        // flat, so a flick would outrun a slow move. Compress the gain
        // on large per-event deltas; small moves stay 1:1.
        let (fx, fy) = if state.flatten_setting && state.host_flattens {
            flatten_mac_accel(dx, dy)
        } else {
            (dx as f64, dy as f64)
        };
        let sx = fx * state.motion_scale + state.scale_rem_x;
        let sy = fy * state.motion_scale + state.scale_rem_y;
        let ox = sx.trunc();
        let oy = sy.trunc();
        state.scale_rem_x = sx - ox;
        state.scale_rem_y = sy - oy;
        if ox == 0.0 && oy == 0.0 {
            return Ok(());
        }
        unsafe {
            aether_pointer_motion(state.pointer, current_time_ms(), ox, oy);
            aether_pointer_frame(state.pointer);
        }
        if let Some(track) = state.entry.as_mut() {
            if let Some(along_bp) = track.apply(ox, oy) {
                // Pushed back over the entry edge: hand control back, and
                // release anything held since the host stops sending.
                state.entry = None;
                release_held(&mut state);
                let _ = state.return_tx.send(along_bp);
            }
        }
        Ok(())
    }

    async fn mouse_button(&self, button: MouseButton, state_: MouseButtonState) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        if state.pointer.is_null() {
            return Err(anyhow!("virtual pointer not available on this compositor"));
        }
        let pressed = matches!(state_, MouseButtonState::Pressed);
        let code = button_code(button);
        unsafe {
            aether_pointer_button(state.pointer, current_time_ms(), code, pressed);
            aether_pointer_frame(state.pointer);
        }
        if pressed {
            state.held_buttons.insert(code);
        } else {
            state.held_buttons.remove(&code);
        }
        Ok(())
    }

    async fn scroll(&self, dx: i32, dy: i32) -> Result<()> {
        let state = self.state.lock().unwrap();
        if state.pointer.is_null() {
            return Err(anyhow!("virtual pointer not available on this compositor"));
        }
        unsafe {
            aether_pointer_axis(state.pointer, current_time_ms(), dx as f64, dy as f64);
            aether_pointer_frame(state.pointer);
        }
        Ok(())
    }

    async fn key(&self, hid_usage: u32, state_: KeyState) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        if state.keyboard.is_null() {
            return Err(anyhow!("virtual keyboard not available on this compositor"));
        }
        let pressed = matches!(state_, KeyState::Pressed);
        let evdev = aetherflow_platform::keycodes::hid_to_evdev(hid_usage).ok_or_else(|| {
            anyhow!(
                "no evdev mapping for HID usage 0x{hid_usage:02x} — zwp_virtual_keyboard_v1.key wants an evdev code, not a USB HID usage"
            )
        })?;
        unsafe {
            aether_keyboard_key(state.keyboard, current_time_ms(), evdev, pressed);
        }
        if pressed {
            state.held_keys.insert(evdev);
        } else {
            state.held_keys.remove(&evdev);
        }
        Ok(())
    }

    async fn release_all(&self) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        state.entry = None;
        release_held(&mut state);
        Ok(())
    }

    fn take_return_events(&self) -> Option<mpsc::UnboundedReceiver<i32>> {
        self.return_rx.lock().unwrap().take()
    }

    fn set_host_platform(&self, platform: &str) {
        let flattens = platform_flattens(platform);
        self.state.lock().unwrap().host_flattens = flattens;
        info!(platform, flattens, "host platform noted for motion handling");
    }

    /// Caps Lock follows the host. Num Lock follows the "Number pad"
    /// setting instead: it is the user's explicit choice, and the host's
    /// Num Lock would otherwise undo it on every modifier change.
    fn set_locked_modifiers(&self, _num_lock: bool, caps_lock: bool) {
        let state = self.state.lock().unwrap();
        if state.keyboard.is_null() {
            return;
        }
        unsafe { aether_keyboard_set_locked_modifiers(state.keyboard, state.numpad, caps_lock) };
    }

    async fn enter_at(&self, along_bp: i32, host_edge: i32, host_w: i32, host_h: i32) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        if state.pointer.is_null() || state.ctx.is_null() {
            return Err(anyhow!("virtual pointer not available"));
        }
        let (x, y, x_extent, y_extent) = entry_warp(state.ctx, along_bp, host_edge)?;
        let scale = client_motion_scale(state.ctx, host_edge, host_w, host_h);
        state.motion_scale = scale;
        state.scale_rem_x = 0.0;
        state.scale_rem_y = 0.0;
        state.entry = Some(EntryTrack {
            host_edge,
            x: x as f64,
            y: y as f64,
            x_extent: x_extent as f64,
            y_extent: y_extent as f64,
        });
        unsafe {
            aether_pointer_motion_absolute(
                state.pointer,
                current_time_ms(),
                x,
                y,
                x_extent,
                y_extent,
            );
            aether_pointer_frame(state.pointer);
        }
        info!(x, y, along_bp, host_edge, host_w, host_h, scale, "warped pointer to entry edge");
        Ok(())
    }
}

// ============================================================================
// CAPTURE MODULE — Deskflow-style virtual-desktop-layout architecture
// ============================================================================

pub use capture::WaylandCapture;

#[cfg(target_os = "linux")]
mod capture {
    use super::*;

    // ========================================================================
    // Virtual Desktop Layout Model (Deskflow-style)
    // ========================================================================

    /// Represents a single monitor in the virtual desktop layout.
    #[derive(Debug, Clone)]
    pub struct MonitorGeometry {
        /// Unique monitor identifier (from wl_output).
        pub id: u32,
        /// Name of the monitor (e.g., "DP-1", "HDMI-A-1").
        pub name: String,
        /// X position in virtual desktop space.
        pub x: i32,
        /// Y position in virtual desktop space.
        pub y: i32,
        /// Width in pixels.
        pub width: u32,
        /// Height in pixels.
        pub height: u32,
        /// Whether this is the primary/main monitor.
        pub is_primary: bool,
    }

    /// Virtual desktop layout — all monitors arranged in 2D space.
    #[derive(Debug, Clone)]
    pub struct VirtualDesktopLayout {
        /// All monitors in the layout.
        pub monitors: Vec<MonitorGeometry>,
    }

    impl VirtualDesktopLayout {
        /// Query compositor outputs. `loud` logs the layout line the service
        /// log is checked for; re-arm polls call this with `loud == false`
        /// so a retry loop does not flood the log.
        fn from_ctx(ctx: *const CtxOpaque, loud: bool) -> Self {
            const MAX_MONITORS: usize = 16;
            let mut raw: [AetherMonitorInfoRaw; MAX_MONITORS] = unsafe { std::mem::zeroed() };

            let count = unsafe {
                aether_wayland_get_monitors(ctx, raw.as_mut_ptr(), MAX_MONITORS as i32)
            };

            if count <= 0 {
                if loud {
                    warn!(count, "aether_wayland_get_monitors returned no monitors -- using single-monitor fallback");
                }
                return Self {
                    monitors: vec![MonitorGeometry {
                        id: 0,
                        name: "primary".to_string(),
                        x: 0,
                        y: 0,
                        width: 1920,
                        height: 1080,
                        is_primary: true,
                    }],
                };
            }

            let monitors = raw[..count as usize]
                .iter()
                .map(|m| {
                    // SAFETY: name is a NUL-terminated (or fully-populated)
                    // fixed C char buffer written by aether_wayland_get_monitors;
                    // CStr::from_ptr is valid as long as there's a NUL within
                    // the 64-byte buffer, which connection.c guarantees.
                    let name = unsafe { std::ffi::CStr::from_ptr(m.name.as_ptr()) }
                        .to_string_lossy()
                        .into_owned();
                    MonitorGeometry {
                        id: m.id,
                        name,
                        x: m.x,
                        y: m.y,
                        width: m.width.max(0) as u32,
                        height: m.height.max(0) as u32,
                        is_primary: m.is_primary,
                    }
                })
                .collect::<Vec<_>>();

            if loud {
                info!(monitor_count = monitors.len(), "built virtual desktop layout from real compositor output geometry");
            }
            Self { monitors }
        }

        /// Builds the virtual desktop layout from all connected monitors by
        /// querying the real compositor via wl_output + zxdg_output_v1
        /// (aether_wayland_get_monitors(), see connection.c). Falls back to
        /// a single synthetic 1920x1080 monitor only if the query returns
        /// nothing (e.g. called before aether_wayland_connect() finished,
        /// or a compositor that somehow announces zero outputs).
        pub fn build(ctx: *const CtxOpaque) -> Self {
            Self::from_ctx(ctx, true)
        }

        /// Returns the center point of a monitor in virtual desktop coordinates.
        pub fn monitor_center(&self, idx: usize) -> Option<(f64, f64)> {
            let monitor = self.monitors.get(idx)?;
            Some((
                (monitor.x + monitor.width as i32 / 2) as f64,
                (monitor.y + monitor.height as i32 / 2) as f64,
            ))
        }

        /// Given a crossed edge (matches C's `enum aether_edge`: 0=top,
        /// 1=bottom, 2=left, 3=right), returns the monitor that geometrically
        /// sits at that edge of the *virtual desktop* -- i.e. where the
        /// cursor should land after wrapping around. For a single monitor
        /// this always resolves to that monitor; for real multi-monitor
        /// layouts it picks the correct outermost monitor in that direction
        /// instead of blindly defaulting to primary.
        ///
        /// NOTE: this is a virtual-desktop-edge heuristic, not a true
        /// per-output edge report -- the C driver currently anchors each
        /// edge strip to the whole compositor space (output=NULL in
        /// zwlr_layer_shell_v1_get_layer_surface), so we don't yet know
        /// *which physical output's* edge was crossed when there are
        /// multiple monitors sharing that virtual-desktop edge (e.g. two
        /// monitors both touching the top of the desktop). Picking the
        /// monitor with the most extreme coordinate in the crossed
        /// direction is the best available answer until the C driver is
        /// extended to anchor per-output edge strips.
        pub fn monitor_at_edge(&self, edge: i32) -> usize {
            if self.monitors.len() <= 1 {
                return 0;
            }
            let cmp: fn(&MonitorGeometry) -> i32 = match edge {
                0 => |m| m.y,                              // top: smallest y
                1 => |m| -(m.y + m.height as i32),         // bottom: largest y+height
                2 => |m| m.x,                              // left: smallest x
                3 => |m| -(m.x + m.width as i32),          // right: largest x+width
                _ => |m| m.x,
            };
            self.monitors
                .iter()
                .enumerate()
                .min_by_key(|(_, m)| cmp(m))
                .map(|(idx, _)| idx)
                .unwrap_or(0)
        }

    }

    // ========================================================================
    // Capture arming state machine
    // ========================================================================

    /// Whether the edge strip is up and whether the pointer is captured.
    /// `Disarmed` means the compositor closed the strip (or the output
    /// moved) and a fresh layer surface has to be created before the next
    /// crossing can capture.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum ArmPhase {
        Armed,
        Captured,
        Disarmed,
    }

    /// What the compositor or the peer just did.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum CaptureSignal {
        /// Pointer entered the strip. `lock_ok` is the lock_pointer request.
        EdgeEnter { lock_ok: bool },
        /// Pointer left the strip.
        EdgeLeave,
        /// ONESHOT lock dropped. `relocked` means a new lock was requested
        /// on a strip that is still mapped, so capture continues.
        LockDropped { relocked: bool },
        /// zwlr_layer_surface_v1.closed.
        LayerClosed,
        /// Inhibitor went inactive after it had been active.
        InhibitorInactive,
        /// An output was added, removed, or its geometry changed.
        OutputChanged,
        /// The session locker became inactive. A strip created while the
        /// locker was up can stay mapped after unlock and still receive
        /// no pointer events, and KWin does not send `closed`.
        ScreenUnlocked,
        /// Peer pushed the pointer back onto this desktop.
        PeerRelease,
        /// A fresh layer surface was created and the compositor kept it.
        Rearmed,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    struct ArmEffects {
        send_enter: bool,
        send_leave: bool,
        /// Log "released pointer back to the local desktop" once for this
        /// transition out of Captured.
        log_release: bool,
        rearm: bool,
    }

    /// One capture episode sends Leave once. A oneshot unlock that relocks
    /// stays Captured. Closing the strip, failing to relock, an inhibitor
    /// revoke, or an output change while captured all return to uncaptured
    /// and (when the strip itself is gone or the pin is stale) ask for a
    /// new layer surface.
    fn step_capture(phase: ArmPhase, signal: CaptureSignal) -> (ArmPhase, ArmEffects) {
        let none = ArmEffects::default();
        match (phase, signal) {
            (ArmPhase::Armed, CaptureSignal::EdgeEnter { lock_ok: true }) => (
                ArmPhase::Captured,
                ArmEffects { send_enter: true, ..none },
            ),
            (ArmPhase::Captured, CaptureSignal::EdgeLeave)
            | (ArmPhase::Captured, CaptureSignal::LockDropped { relocked: false })
            | (ArmPhase::Captured, CaptureSignal::InhibitorInactive) => (
                ArmPhase::Armed,
                ArmEffects { send_leave: true, log_release: true, ..none },
            ),
            (ArmPhase::Captured, CaptureSignal::LockDropped { relocked: true }) => {
                (ArmPhase::Captured, none)
            }
            (ArmPhase::Captured, CaptureSignal::PeerRelease) => (
                ArmPhase::Armed,
                ArmEffects { log_release: true, ..none },
            ),
            (ArmPhase::Captured, CaptureSignal::LayerClosed)
            | (ArmPhase::Captured, CaptureSignal::OutputChanged)
            | (ArmPhase::Captured, CaptureSignal::ScreenUnlocked) => (
                ArmPhase::Disarmed,
                ArmEffects {
                    send_leave: true,
                    log_release: true,
                    rearm: true,
                    ..none
                },
            ),
            (ArmPhase::Armed, CaptureSignal::LayerClosed)
            | (ArmPhase::Armed, CaptureSignal::OutputChanged)
            | (ArmPhase::Armed, CaptureSignal::ScreenUnlocked)
            | (ArmPhase::Disarmed, CaptureSignal::LayerClosed)
            | (ArmPhase::Disarmed, CaptureSignal::OutputChanged)
            | (ArmPhase::Disarmed, CaptureSignal::ScreenUnlocked) => {
                (ArmPhase::Disarmed, ArmEffects { rearm: true, ..none })
            }
            (ArmPhase::Disarmed, CaptureSignal::Rearmed) => (ArmPhase::Armed, none),
            _ => (phase, none),
        }
    }

    // ========================================================================
    // Capture State
    // ========================================================================

    /// Capture state — tracks whether we're currently in "captured" mode.
    #[derive(Debug)]
    struct CaptureState {
        phase: ArmPhase,
        /// Set when the strip must be created again. Cleared only after a
        /// re-arm binds a real wl_output and the compositor configures a
        /// non-zero size without closing the surface.
        rearm_needed: bool,
        /// along_bp from the enter that started this episode, so a
        /// compositor-initiated release logs the same field as a peer return.
        last_along_bp: i32,
        warp_x: f64,  // Warp center X (monitor center when entered)
        warp_y: f64,  // Warp center Y
        last_x: i32,  // Last reported cursor X (for delta calculation)
        last_y: i32,  // Last reported cursor Y
        /// BTN_LEFT events still expected back from our own activation click
        /// (press + release). They land on the strip after capture has
        /// started, and would otherwise be forwarded as a real click on the
        /// peer. Only honored until `swallow_until`, so a click the
        /// compositor dropped can't eat a later real one.
        swallow_clicks: u8,
        swallow_until: Option<std::time::Instant>,
        /// Fractional scroll pixels not yet sent (the wire carries whole
        /// pixels; touchpads report fractions).
        scroll_remainder: (f64, f64),
        /// evdev keys already reported as unmappable, so each is warned
        /// about once rather than on every press.
        unmapped_keys_logged: std::collections::HashSet<u32>,
    }

    impl Default for CaptureState {
        fn default() -> Self {
            Self {
                phase: ArmPhase::Armed,
                rearm_needed: false,
                last_along_bp: 5_000,
                warp_x: 0.0,
                warp_y: 0.0,
                last_x: 0,
                last_y: 0,
                swallow_clicks: 0,
                swallow_until: None,
                scroll_remainder: (0.0, 0.0),
                unmapped_keys_logged: Default::default(),
            }
        }
    }

    fn configured_size(ec: *const EdgeCaptureOpaque) -> (u32, u32) {
        let mut surf_w = 0u32;
        let mut surf_h = 0u32;
        if !ec.is_null() {
            unsafe { aether_edge_capture_configured_size(ec, &mut surf_w, &mut surf_h) };
        }
        (surf_w, surf_h)
    }

    /// One re-arm attempt. Stays disarmed, with `rearm_needed` set, until
    /// `aether_edge_capture_rearm_mapped` accepts a real output and a
    /// non-zero configure. That is what keeps the 500 ms loop running
    /// through an HDMI drop.
    fn accept_rearm(
        state: &mut CaptureState,
        output_id: u32,
        output_bound: bool,
        surf_w: u32,
        surf_h: u32,
        closed: bool,
        c_ok: bool,
    ) -> bool {
        let live = c_ok
            && unsafe {
                aether_edge_capture_rearm_mapped(output_id, output_bound, surf_w, surf_h, closed)
            };
        if live {
            let (phase, _) = step_capture(state.phase, CaptureSignal::Rearmed);
            state.phase = phase;
            state.rearm_needed = false;
        } else {
            state.rearm_needed = true;
            state.phase = ArmPhase::Disarmed;
        }
        live
    }

    /// Unlock always asks for a fresh strip, even when the current one
    /// still looks mapped. If HDMI is still down, `rearm_needed` stays
    /// set and the existing real-output retry finishes the re-arm.
    fn apply_screen_unlock(state: &mut CaptureState) -> ArmEffects {
        let (phase, effects) = step_capture(state.phase, CaptureSignal::ScreenUnlocked);
        state.phase = phase;
        state.rearm_needed = true;
        effects
    }

    // ========================================================================
    // C Callback Trampolines (updated for virtual-desktop-layout)
    // ========================================================================

    /// See CaptureCallbackCtx::ready_at doc comment: registering 4 layer-shell
    /// surfaces in a row triggers a burst of spurious real Enter/Leave events
    /// from wlroots as each surface appears. Live-measured burst duration was
    /// <1ms; 150ms is a generous margin without meaningfully delaying real
    /// capture readiness.
    const STARTUP_GRACE_PERIOD: std::time::Duration = std::time::Duration::from_millis(150);

    /// While the screen locker is up, or the compositor has no real output,
    /// KWin closes the new strip or never configures it. Retry until a
    /// round-trip reports a non-zero size on a live wl_output.
    const REARM_BACKOFF: std::time::Duration = std::time::Duration::from_millis(500);

    /// Give KWin a moment to tear down `kscreenlocker_greet` before the
    /// unlock-triggered recreate. A failed first configure still retries
    /// on [`REARM_BACKOFF`].
    const UNLOCK_SETTLE: std::time::Duration = std::time::Duration::from_millis(250);

    const BTN_LEFT: u32 = 0x110;

    /// How long after a synthetic click its press/release may still arrive
    /// back at our surface; see `CaptureState::swallow_clicks`.
    const PRIME_CLICK_WINDOW: std::time::Duration = std::time::Duration::from_millis(500);

    /// The uinput device the activation click is sent through. It must
    /// exist well before it's used: a device created and clicked within the
    /// same few milliseconds (as this used to do) has its events dropped
    /// because the compositor hasn't registered it yet -- live logs showed
    /// the synthetic click never once restoring keyboard focus, while a
    /// real click at the same point always did.
    #[cfg(target_os = "linux")]
    static PRIMER: Mutex<Option<evdev::uinput::VirtualDevice>> = Mutex::new(None);

    #[cfg(target_os = "linux")]
    fn init_primer_device() {
        let mut primer = PRIMER.lock().unwrap();
        if primer.is_some() {
            return;
        }
        match build_primer_device() {
            Ok(device) => *primer = Some(device),
            Err(e) => warn!("failed to create uinput pointer-lock activation device: {e}"),
        }
    }

    #[cfg(target_os = "linux")]
    fn build_primer_device() -> anyhow::Result<evdev::uinput::VirtualDevice> {
        use evdev::uinput::VirtualDeviceBuilder;
        use evdev::{AttributeSet, Key, RelativeAxisType};

        // REL_X/REL_Y alongside the button, or libinput may not classify
        // the device as a pointer and ignore the click.
        let mut buttons = AttributeSet::<Key>::new();
        buttons.insert(Key::new(BTN_LEFT as u16));
        let mut axes = AttributeSet::<RelativeAxisType>::new();
        axes.insert(RelativeAxisType::REL_X);
        axes.insert(RelativeAxisType::REL_Y);

        Ok(VirtualDeviceBuilder::new()?
            .name("AetherFlow pointer-lock activation primer")
            .with_keys(&buttons)?
            .with_relative_axes(&axes)?
            .build()?)
    }

    /// Click the capture strip so KWin gives it keyboard focus, which it
    /// requires before granting the pointer lock. See the call site in
    /// `edge_capture_trampoline`.
    #[cfg(target_os = "linux")]
    fn prime_pointer_activation() {
        use evdev::{EventType, InputEvent};
        let mut primer = PRIMER.lock().unwrap();
        let Some(device) = primer.as_mut() else {
            return;
        };
        let mut click = |value| device.emit(&[InputEvent::new(EventType::KEY, BTN_LEFT as u16, value)]);
        if let Err(e) = click(1).and_then(|_| click(0)) {
            warn!("failed to synthesize pointer-lock activation click via uinput: {e}");
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn init_primer_device() {}

    #[cfg(not(target_os = "linux"))]
    fn prime_pointer_activation() {}

    /// Create or destroy the shortcut inhibitor. Logs the transition the
    /// service log is checked for. A missing manager is logged once at
    /// capture-thread start, not on every edge cross.
    fn set_shortcut_inhibit(ec: *mut EdgeCaptureOpaque, ctx: *mut CtxOpaque, inhibited: bool) {
        if ec.is_null() {
            return;
        }
        let rc = unsafe { aether_edge_capture_set_shortcuts_inhibited(ec, ctx, inhibited) };
        if rc == 1 {
            info!("shortcuts inhibitor created");
        } else if rc == 2 {
            info!("shortcuts inhibitor destroyed");
        } else if rc < 0 && unsafe { aether_wayland_has_keyboard_shortcuts_inhibit(ctx) } {
            warn!("shortcuts inhibitor was not created");
        }
    }

    /// Leave the captured state: drop the inhibitor and the pointer lock,
    /// and when this transition is the one that ends the episode, log the
    /// release and send Leave once.
    fn apply_uncapture(
        cb_ctx: &CaptureCallbackCtx,
        ec: *mut EdgeCaptureOpaque,
        effects: ArmEffects,
        along_bp: i32,
    ) {
        if !effects.send_leave && !effects.log_release {
            return;
        }
        set_shortcut_inhibit(ec, cb_ctx.ctx, false);
        unsafe { aether_edge_capture_unlock_pointer(ec) };
        if effects.log_release {
            info!(along_bp, "released pointer back to the local desktop");
        }
        if effects.send_leave {
            let _ = cb_ctx.tx.send(CaptureEvent::Leave);
        }
    }

    fn output_id_for_edge(ctx: *mut CtxOpaque, edge_id: i32) -> u32 {
        let layout = VirtualDesktopLayout::from_ctx(ctx, false);
        layout
            .monitors
            .get(layout.monitor_at_edge(edge_id))
            .map(|m| m.id)
            .unwrap_or(0)
    }

    extern "C" fn capture_lost_trampoline(reason: i32, edge: i32, user_data: *mut c_void) {
        // SAFETY: same CaptureCallbackCtx pointer as edge_capture_trampoline.
        // Runs on the dispatch thread, inside a Wayland event. Must not
        // round-trip or re-arm; the dispatch loop does that.
        let cb_ctx = unsafe { &*(user_data as *const CaptureCallbackCtx) };
        let signal = match reason {
            AETHER_CAPTURE_LOST_LAYER_CLOSED => CaptureSignal::LayerClosed,
            AETHER_CAPTURE_LOST_LOCK => CaptureSignal::LockDropped { relocked: false },
            AETHER_CAPTURE_LOST_INHIBITOR => CaptureSignal::InhibitorInactive,
            _ => return,
        };
        let ec = cb_ctx.ecs.get(edge as usize).copied().unwrap_or(std::ptr::null_mut());
        let along_bp;
        let effects;
        let announce_rearm;
        {
            let mut st = cb_ctx.state.lock().unwrap();
            along_bp = st.last_along_bp;
            let already = st.rearm_needed;
            let (phase, step) = step_capture(st.phase, signal);
            st.phase = phase;
            if step.rearm {
                st.rearm_needed = true;
            }
            announce_rearm = step.rearm && !already;
            effects = step;
        }
        apply_uncapture(cb_ctx, ec, effects, along_bp);
        if announce_rearm {
            info!("edge strip closed by compositor; will re-arm");
        }
    }

    extern "C" fn edge_capture_trampoline(entered: bool, edge: i32, user_data: *mut c_void) {
        // SAFETY: user_data is a leaked Box<CaptureCallbackCtx> pointer set up
        // in WaylandCapture::start, valid for the capture's lifetime (freed in
        // Drop / at the end of the dispatch thread).
        let cb_ctx = unsafe { &*(user_data as *const CaptureCallbackCtx) };

        if std::time::Instant::now() < cb_ctx.ready_at {
            // Startup transient -- see STARTUP_GRACE_PERIOD doc comment.
            // Deliberately don't even lock/unlock the pointer here: the
            // real per-edge surfaces haven't all finished announcing
            // themselves to the compositor yet, so treating this as a
            // genuine Enter/Leave could race with that setup.
            return;
        }

        // `edge` indexes cb_ctx.ecs -- each edge has its own edge_capture
        // instance (own surface/pointer), so lock/unlock must target the
        // specific one that actually fired, not a shared instance.
        let ec = cb_ctx.ecs.get(edge as usize).copied().unwrap_or(std::ptr::null_mut());

        if !entered {
            let along_bp;
            let effects;
            {
                let mut st = cb_ctx.state.lock().unwrap();
                along_bp = st.last_along_bp;
                let (phase, step) = step_capture(st.phase, CaptureSignal::EdgeLeave);
                st.phase = phase;
                effects = step;
            }
            // Only the transition out of Captured sends Leave. A leave that
            // follows a peer release or a compositor close must not send
            // a second one.
            apply_uncapture(cb_ctx, ec, effects, along_bp);
            return;
        }

        // Already captured, or the strip was closed and is not armed yet.
        if cb_ctx.state.lock().unwrap().phase != ArmPhase::Armed {
            return;
        }

        // KWin (unlike Hyprland) was observed to never actually confirm
        // zwp_locked_pointer_v1's 'locked' event -- and so never really
        // freeze the cursor -- until this capture surface has received
        // one genuine pointer click; per wlr-layer-shell's spec,
        // on-demand keyboard focus is only granted "when the user
        // clicks", and KWin apparently gates the pointer lock on that
        // same click-driven activation. Live-captured logs showed every
        // crossing losing the race against real motion until the user
        // happened to click once, after which locks landed immediately
        // on every later crossing. This has to fire here (real Enter),
        // not any earlier -- it's the only point where the real cursor
        // is confirmed to already be sitting on our own surface, so the
        // synthetic click can't land on some other window instead.
        // Only needed on compositors that lack the wlroots
        // virtual-pointer protocol (the same KWin-shaped case that
        // already needs the uinput injection fallback) -- Hyprland
        // grants the lock without this. What KWin actually gates on is
        // keyboard focus: the strip keeps it until the user clicks
        // another window, so only click when it has been lost.
        if unsafe {
            !aether_wayland_has_virtual_pointer(cb_ctx.ctx)
                && !aether_edge_capture_has_keyboard_focus(ec)
        } {
            {
                let mut cap_state = cb_ctx.state.lock().unwrap();
                cap_state.swallow_clicks = 2;
                cap_state.swallow_until = Some(std::time::Instant::now() + PRIME_CLICK_WINDOW);
            }
            prime_pointer_activation();
        }

        // Re-lock the real cursor and start streaming relative motion.
        let lock_ok = unsafe {
            aether_edge_capture_lock_pointer(
                ec,
                cb_ctx.ctx,
                relative_motion_trampoline,
                user_data,
            )
        };
        info!("WaylandCapture: lock_pointer request result = {lock_ok}");

        let (phase, effects) = {
            let st = cb_ctx.state.lock().unwrap();
            step_capture(st.phase, CaptureSignal::EdgeEnter { lock_ok })
        };
        if !effects.send_enter {
            if !lock_ok {
                warn!("WaylandCapture: failed to lock pointer on Enter — not marking captured");
            }
            let mut st = cb_ctx.state.lock().unwrap();
            st.phase = phase;
            return;
        }

        // Only while captured. KWin otherwise treats Meta as its
        // own shortcut, opens the launcher, and the pointer leave
        // that follows ends the capture before Meta-up is sent.
        set_shortcut_inhibit(ec, cb_ctx.ctx, true);

        // Build virtual desktop layout for barrier crossing detection.
        let layout = VirtualDesktopLayout::build(cb_ctx.ctx);
        // Pick the target monitor using the crossed edge's direction
        // (see monitor_at_edge doc comment for the current
        // virtual-desktop-edge-level precision limitation).
        let target_idx = layout.monitor_at_edge(edge);
        let (cx, cy) = layout.monitor_center(target_idx).unwrap_or((0.0, 0.0));

        // Wire semantics (see the client's enter_at): x = how far
        // along the crossed edge, 0..=10000; y = the host edge that
        // was crossed, 0=Right 1=Left 2=Top 3=Bottom (the C edge
        // ids are 0=top 1=bottom 2=left 3=right). host_w/h = size
        // of the crossed monitor, for motion scaling.
        let mut frac = 0.5f64;
        unsafe { aether_edge_capture_enter_fraction(ec, &mut frac) };
        let along_bp = (frac * 10_000.0).round() as i32;
        let wire_edge = match edge {
            0 => 2,
            1 => 3,
            2 => 1,
            _ => 0,
        };
        let (mon_w, mon_h) = layout
            .monitors
            .get(target_idx)
            .map(|m| (m.width as i32, m.height as i32))
            .unwrap_or((0, 0));

        {
            // Mark captured and record the warp center so
            // relative_motion_trampoline can compute deltas and
            // track last-known position from here.
            let mut cap_state = cb_ctx.state.lock().unwrap();
            cap_state.phase = phase;
            cap_state.warp_x = cx;
            cap_state.warp_y = cy;
            cap_state.last_x = cx as i32;
            cap_state.last_y = cy as i32;
            cap_state.last_along_bp = along_bp;
        }

        let _ = cb_ctx.tx.send(CaptureEvent::Enter {
            x: along_bp,
            y: wire_edge,
            host_w: mon_w,
            host_h: mon_h,
        });
    }

    extern "C" fn relative_motion_trampoline(dx: f64, dy: f64, user_data: *mut c_void) {
        // SAFETY: same CaptureCallbackCtx pointer as edge_capture_trampoline.
        let cb_ctx = unsafe { &*(user_data as *const CaptureCallbackCtx) };

        // Calculate delta from warp center (Deskflow-style).
        let mut cap_state = cb_ctx.state.lock().unwrap();

        if cap_state.phase == ArmPhase::Captured {
            // Forward motion deltas relative to warp center.
            let _ = cb_ctx.tx.send(CaptureEvent::Motion { dx, dy });

            // Update last position.
            cap_state.last_x = (cap_state.warp_x + dx) as i32;
            cap_state.last_y = (cap_state.warp_y + dy) as i32;
        }
    }

    extern "C" fn button_capture_trampoline(button: u32, pressed: bool, user_data: *mut c_void) {
        // SAFETY: same CaptureCallbackCtx pointer as edge_capture_trampoline.
        let cb_ctx = unsafe { &*(user_data as *const CaptureCallbackCtx) };

        // Only forward button events if captured.
        let mut cap_state = cb_ctx.state.lock().unwrap();
        if cap_state.phase != ArmPhase::Captured {
            return; // Not captured — ignore button events.
        }

        if button == BTN_LEFT && cap_state.swallow_clicks > 0 {
            if cap_state.swallow_until.is_some_and(|t| std::time::Instant::now() < t) {
                cap_state.swallow_clicks -= 1;
                return; // our own activation click, not the user's
            }
            cap_state.swallow_clicks = 0;
        }

        let platform_button = evdev_button_to_platform(button);
        let state = if pressed { MouseButtonState::Pressed } else { MouseButtonState::Released };
        let _ = cb_ctx.tx.send(CaptureEvent::Button { button: platform_button, state });
    }

    extern "C" fn axis_capture_trampoline(dx: f64, dy: f64, user_data: *mut c_void) {
        // SAFETY: same CaptureCallbackCtx pointer as edge_capture_trampoline.
        let cb_ctx = unsafe { &*(user_data as *const CaptureCallbackCtx) };

        let mut cap_state = cb_ctx.state.lock().unwrap();
        if cap_state.phase != ArmPhase::Captured {
            return;
        }
        let (rx, ry) = cap_state.scroll_remainder;
        let (tx, ty) = (rx + dx, ry + dy);
        let (sx, sy) = (tx.trunc(), ty.trunc());
        cap_state.scroll_remainder = (tx - sx, ty - sy);
        if sx != 0.0 || sy != 0.0 {
            let _ = cb_ctx.tx.send(CaptureEvent::Scroll { dx: sx as i32, dy: sy as i32 });
        }
    }

    extern "C" fn key_capture_trampoline(evdev_key: u32, pressed: bool, user_data: *mut c_void) {
        // SAFETY: same CaptureCallbackCtx pointer as edge_capture_trampoline.
        let cb_ctx = unsafe { &*(user_data as *const CaptureCallbackCtx) };

        // Only forward key events if captured.
        let mut cap_state = cb_ctx.state.lock().unwrap();
        if cap_state.phase != ArmPhase::Captured {
            return; // Not captured — ignore key events.
        }

        // The C layer hands us a raw Linux evdev KEY_* code straight from the
        // compositor -- convert to the canonical HID usage ID here (once,
        // centrally) rather than pushing evdev numbers onto the wire.
        match aetherflow_platform::keycodes::evdev_to_hid(evdev_key) {
            Some(hid_usage) => {
                let state = if pressed { KeyState::Pressed } else { KeyState::Released };
                let _ = cb_ctx.tx.send(CaptureEvent::Key { hid_usage, state });
            }
            None if pressed && cap_state.unmapped_keys_logged.insert(evdev_key) => {
                warn!(
                    evdev_key,
                    "key has no HID mapping in aetherflow_platform::keycodes; not forwarded"
                );
            }
            None => {}
        }
    }

    extern "C" fn modifiers_capture_trampoline(num_lock: bool, caps_lock: bool, user_data: *mut c_void) {
        // SAFETY: same CaptureCallbackCtx pointer as edge_capture_trampoline.
        let cb_ctx = unsafe { &*(user_data as *const CaptureCallbackCtx) };
        let _ = cb_ctx.tx.send(CaptureEvent::Modifiers { num_lock, caps_lock });
    }

    // ========================================================================
    // Capture Callback Context (updated with virtual-desktop-layout)
    // ========================================================================

    /// Bundles everything the C callbacks need: the channel to report events on,
    /// plus the edge_capture/ctx pointers so the Enter/Leave trampoline can
    /// lock/unlock the real pointer without a second round-trip through Rust.
    struct CaptureCallbackCtx {
        tx: mpsc::UnboundedSender<CaptureEvent>,
        // One edge_capture PER edge (index = enum aether_edge value: 0=top,
        // 1=bottom, 2=left, 3=right) -- each owns its own wl_surface/
        // layer_surface/wl_pointer. A single shared edge_capture reused
        // across all 4 aether_edge_capture_start() calls was the original
        // (buggy) design: each call overwrote the previous edge's surface/
        // pointer/edge fields in place, leaking the old surface (which
        // stayed alive and kept delivering events) while `ec->edge` only
        // ever reflected whichever edge registered *last* -- so every real
        // Enter/Leave was misreported as that last edge, and multiple live
        // surfaces caused the phantom-event flood seen at startup.
        ecs: [*mut EdgeCaptureOpaque; 4],
        ctx: *mut CtxOpaque,
        state: Arc<Mutex<CaptureState>>,
        // Wall-clock instant right after all 4 edges finished registering.
        // Creating 4 layer-shell surfaces one after another makes wlroots
        // re-evaluate pointer-over-surface as each new surface appears,
        // firing spurious (but real, non -1/-1-sentinel) Enter/Leave pairs
        // during setup -- confirmed live: every startup event lands within
        // ~1ms of the "edge-capture surface active" log line, then goes
        // silent. STARTUP_GRACE_PERIOD below suppresses forwarding until
        // just after that transient settles, rather than surfacing bogus
        // captures to callers on every start().
        ready_at: std::time::Instant,
    }
    // SAFETY: these raw pointers are only ever dereferenced from the single
    // dedicated Wayland dispatch thread that owns them (see WaylandCapture::start).
    unsafe impl Send for CaptureCallbackCtx {}
    unsafe impl Sync for CaptureCallbackCtx {}

    // ========================================================================
    // WaylandCapture (updated with virtual-desktop-layout)
    // ========================================================================

    pub struct WaylandCapture {
        running: Arc<AtomicBool>,
        thread: Mutex<Option<std::thread::JoinHandle<()>>>,
        rx: Mutex<Option<mpsc::UnboundedReceiver<CaptureEvent>>>,
        // Which single edge hands off to the peer -- see Edge doc comment
        // in aetherflow-platform for why this exists (bare "true outer
        // edge" is ambiguous: a single monitor already has 4 of them).
        edge: Edge,
        // Pending "peer returned control" request (along_bp), or
        // NO_RELEASE. Handled on the dispatch thread, which owns the
        // Wayland objects.
        release_request: Arc<AtomicI32>,
    }

    const NO_RELEASE: i32 = i32::MIN;

    impl Default for WaylandCapture {
        fn default() -> Self {
            Self {
                running: Arc::new(AtomicBool::new(false)),
                thread: Mutex::new(None),
                rx: Mutex::new(None),
                edge: Edge::default(),
                release_request: Arc::new(AtomicI32::new(NO_RELEASE)),
            }
        }
    }

    impl WaylandCapture {
        pub fn new() -> Self {
            Self::default()
        }

        pub fn with_edge(edge: Edge) -> Self {
            Self { edge, ..Self::default() }
        }
    }

    #[async_trait]
    impl InputCapture for WaylandCapture {
        async fn start(&self) -> Result<()> {
            if self.running.load(Ordering::SeqCst) {
                return Ok(()); // already running
            }

            let (tx, rx) = mpsc::unbounded_channel::<CaptureEvent>();
            let running = self.running.clone();
            running.store(true, Ordering::SeqCst);
            let running_for_thread = running.clone();
            let release_request = self.release_request.clone();
            let edge = self.edge;

            // NOTE: virtual desktop layout can't be built yet -- it needs a
            // live AetherWaylandCtx*, which only exists once the dispatch
            // thread below calls aether_wayland_connect(). Built there
            // instead (see "layout" right after the connect() call).

            // The thread builds its own CaptureCallbackCtx (it owns ec/ctx) and
            // hands the pointer back via a plain mpsc channel so start() can
            // report failures / know registration succeeded before returning.
            let (ctx_addr_tx, ctx_addr_rx) = std::sync::mpsc::channel::<Option<usize>>();

            let handle = std::thread::spawn(move || {
                let running = running_for_thread;

                // Connect to Wayland display.
                let ctx = unsafe { aether_wayland_connect() };
                if ctx.is_null() {
                    warn!("WaylandCapture thread: failed to connect to Wayland display");
                    let _ = ctx_addr_tx.send(None);
                    return;
                }

                // Build the real virtual desktop layout now that we have a
                // live ctx -- logged once at startup so multi-monitor
                // detection is verifiable from the logs, not just trusted.
                if unsafe { !aether_wayland_has_virtual_pointer(ctx) } {
                    init_primer_device();
                }

                if unsafe { aether_wayland_has_keyboard_shortcuts_inhibit(ctx) } {
                    info!("compositor advertised zwp_keyboard_shortcuts_inhibit_manager_v1");
                } else {
                    warn!("compositor did not advertise zwp_keyboard_shortcuts_inhibit_manager_v1; host keyboard shortcuts stay active during capture");
                }

                let layout = VirtualDesktopLayout::build(ctx);
                for m in &layout.monitors {
                    info!(
                        id = m.id,
                        name = %m.name,
                        x = m.x,
                        y = m.y,
                        width = m.width,
                        height = m.height,
                        is_primary = m.is_primary,
                        "detected monitor"
                    );
                }

                // Create one edge_capture only for the CONFIGURED edge --
                // this is the actual fix for "capture fires on every true
                // outer edge, not just the one facing the peer": previously
                // all 4 were always registered, so ANY outer-desktop-edge
                // crossing (top/bottom/left/right) triggered a handoff with
                // no way to say "only the right edge goes to Linux". Only
                // registering the one edge means the other 3 stay fully
                // native OS behavior, and there is no ambiguity about which
                // edge maps to this peer.
                let configured_edge_id: u32 = match edge {
                    Edge::Top => 0,
                    Edge::Bottom => 1,
                    Edge::Left => 2,
                    Edge::Right => 3,
                };
                let mut ecs: [*mut EdgeCaptureOpaque; 4] = [std::ptr::null_mut(); 4];
                let ec = unsafe { aether_edge_capture_create() };
                if ec.is_null() {
                    warn!(edge = configured_edge_id, "WaylandCapture thread: failed to allocate edge_capture");
                    unsafe { aether_wayland_disconnect(ctx) };
                    let _ = ctx_addr_tx.send(None);
                    return;
                }
                ecs[configured_edge_id as usize] = ec;

                // Create capture state.
                let cap_state = Arc::new(Mutex::new(CaptureState::default()));

                // Build callback context.
                let cb_ctx = Box::new(CaptureCallbackCtx {
                    tx,
                    ecs,
                    ctx,
                    state: cap_state,
                    // Registering the remaining edges happens right after
                    // this, so start the grace window now -- STARTUP_GRACE
                    // just needs to outlast that registration burst plus a
                    // safety margin; the live test above showed the actual
                    // burst completes in under 1ms.
                    ready_at: std::time::Instant::now() + STARTUP_GRACE_PERIOD,
                });
                let cb_ctx_ptr = Box::as_ref(&cb_ctx) as *const CaptureCallbackCtx as *mut c_void;

                // Start each edge's own capture surface. The C driver's
                // aether_edge_capture_start() accepts an edge ID matching
                // C's `enum aether_edge` (aether_wayland.h):
                // 0 = top, 1 = bottom, 2 = left, 3 = right. Each call back
                // into our trampoline reports that same edge id, and the
                // trampoline indexes cb_ctx.ecs[edge] to lock/unlock the
                // right surface's pointer.
                let mut any_ok = false;

                // With several monitors the strip must sit on the outermost
                // one in this direction, or it lands on an interior edge.
                let output_id = layout
                    .monitors
                    .get(layout.monitor_at_edge(configured_edge_id as i32))
                    .map(|m| {
                        info!(monitor = %m.name, "pinning edge strip to outermost monitor");
                        m.id
                    })
                    .unwrap_or(0);

                unsafe {
                    aether_edge_capture_set_lost_callback(
                        ec,
                        capture_lost_trampoline,
                        cb_ctx_ptr,
                    );
                }
                let ok = unsafe {
                    aether_edge_capture_start(
                        ec,
                        ctx,
                        configured_edge_id,
                        output_id,
                        edge_capture_trampoline,
                        cb_ctx_ptr,
                    )
                };
                if ok {
                    any_ok = true;
                    let (surf_w, surf_h) = configured_size(ec);
                    info!(edge = configured_edge_id, output_id, surf_w, surf_h, "registered edge barrier");
                } else {
                    warn!(edge = configured_edge_id, "failed to register edge barrier (compositor may not support it)");
                }

                if !any_ok {
                    warn!("WaylandCapture thread: all edge_capture_start calls failed (missing layer_shell/compositor/seat?)");
                    for &ec in &ecs {
                        unsafe { aether_edge_capture_destroy(ec) };
                    }
                    unsafe { aether_wayland_disconnect(ctx) };
                    let _ = ctx_addr_tx.send(None);
                    return;
                }

                // Register button and key capture on every edge's surface --
                // whichever edge is actually focused/entered at the time is
                // the only one that will ever deliver real button/key
                // events (see the comment in handle_pointer_button), so
                // watching all 4 is safe and necessary now that each edge
                // has its own surface/pointer/keyboard.
                for &ec in &ecs {
                    unsafe {
                        aether_edge_capture_watch_button(ec, button_capture_trampoline, cb_ctx_ptr);
                        aether_edge_capture_watch_axis(ec, axis_capture_trampoline, cb_ctx_ptr);
                        aether_edge_capture_watch_key(ec, ctx, key_capture_trampoline, cb_ctx_ptr);
                        aether_edge_capture_watch_modifiers(ec, ctx, modifiers_capture_trampoline, cb_ctx_ptr);
                    }
                }

                let _ = ctx_addr_tx.send(Some(cb_ctx_ptr as usize));
                info!("WaylandCapture: edge-capture surface active, dispatching events");

                let edge_ec = ecs[configured_edge_id as usize];
                let mut output_epoch = unsafe { aether_wayland_output_epoch(ctx) };
                // Allow the first re-arm immediately. A failed attempt (the
                // locker is still up and closes the new surface) waits
                // REARM_BACKOFF before trying again.
                let mut last_rearm_attempt = std::time::Instant::now() - REARM_BACKOFF;
                let mut logged_rearm_failure = false;
                let mut unlock_watch = crate::unlock_watch::UnlockWatch::start();
                let mut unlock_settle_until: Option<std::time::Instant> = None;

                // Dispatch loop.
                while running.load(Ordering::SeqCst) {
                    let along_bp = release_request.swap(NO_RELEASE, Ordering::SeqCst);
                    if along_bp != NO_RELEASE {
                        // The peer pushed back over its entry edge: unlock
                        // the pointer and put it back on our capture edge.
                        let frac = (along_bp as f64 / 10_000.0).clamp(0.0, 1.0);
                        unsafe {
                            set_shortcut_inhibit(edge_ec, ctx, false);
                            aether_edge_capture_release_at(edge_ec, ctx, frac);
                        }
                        {
                            let mut st = cb_ctx.state.lock().unwrap();
                            let (phase, _) = step_capture(st.phase, CaptureSignal::PeerRelease);
                            st.phase = phase;
                        }
                        info!(along_bp, "released pointer back to the local desktop");
                    }

                    let epoch = unsafe { aether_wayland_output_epoch(ctx) };
                    if epoch != output_epoch {
                        output_epoch = epoch;
                        let release_at_bp;
                        let effects;
                        {
                            let mut st = cb_ctx.state.lock().unwrap();
                            release_at_bp = st.last_along_bp;
                            let (phase, step) = step_capture(st.phase, CaptureSignal::OutputChanged);
                            st.phase = phase;
                            if step.rearm {
                                st.rearm_needed = true;
                            }
                            effects = step;
                        }
                        if effects.rearm {
                            info!("output layout changed; re-arming edge strip");
                        }
                        apply_uncapture(&cb_ctx, edge_ec, effects, release_at_bp);
                    }

                    if unlock_watch.take_unlock() {
                        let release_at_bp;
                        let effects;
                        {
                            let mut st = cb_ctx.state.lock().unwrap();
                            release_at_bp = st.last_along_bp;
                            effects = apply_screen_unlock(&mut st);
                        }
                        apply_uncapture(&cb_ctx, edge_ec, effects, release_at_bp);
                        unlock_settle_until =
                            Some(std::time::Instant::now() + UNLOCK_SETTLE);
                        logged_rearm_failure = false;
                        info!("screen unlocked; re-arming edge strip");
                    }

                    let settling = unlock_settle_until
                        .is_some_and(|until| std::time::Instant::now() < until);
                    if !settling {
                        if unlock_settle_until.take().is_some() {
                            // First recreate after unlock should not wait
                            // out a leftover HDMI backoff.
                            last_rearm_attempt =
                                std::time::Instant::now() - REARM_BACKOFF;
                        }
                    }

                    let (needs_rearm, still_captured) = {
                        let st = cb_ctx.state.lock().unwrap();
                        (
                            st.rearm_needed || unsafe { aether_edge_capture_strip_closed(edge_ec) },
                            st.phase == ArmPhase::Captured,
                        )
                    };
                    if !settling && needs_rearm && last_rearm_attempt.elapsed() >= REARM_BACKOFF {
                        if still_captured {
                            let release_at_bp;
                            let effects;
                            {
                                let mut st = cb_ctx.state.lock().unwrap();
                                release_at_bp = st.last_along_bp;
                                let (phase, step) = step_capture(st.phase, CaptureSignal::LayerClosed);
                                st.phase = phase;
                                if step.rearm {
                                    st.rearm_needed = true;
                                }
                                effects = step;
                            }
                            apply_uncapture(&cb_ctx, edge_ec, effects, release_at_bp);
                        }
                        last_rearm_attempt = std::time::Instant::now();
                        let pinned = output_id_for_edge(ctx, configured_edge_id as i32);
                        let ok = unsafe { aether_edge_capture_rearm(edge_ec, ctx, pinned) };
                        let closed = unsafe { aether_edge_capture_strip_closed(edge_ec) };
                        let bound_id = unsafe { aether_edge_capture_output_id(edge_ec) };
                        let (surf_w, surf_h) = configured_size(edge_ec);
                        let mut st = cb_ctx.state.lock().unwrap();
                        if accept_rearm(
                            &mut st,
                            bound_id,
                            bound_id != 0,
                            surf_w,
                            surf_h,
                            closed,
                            ok,
                        ) {
                            logged_rearm_failure = false;
                            last_rearm_attempt = std::time::Instant::now() - REARM_BACKOFF;
                            info!(output_id = bound_id, surf_w, surf_h, "edge strip re-armed");
                        } else if !logged_rearm_failure {
                            logged_rearm_failure = true;
                            warn!("edge strip re-arm has no configured output; retrying");
                        }
                    }

                    // Short timeout so a release request is picked up promptly.
                    let ret = unsafe { aether_wayland_dispatch_timeout(ctx, 25) };
                    if ret < 0 {
                        break;
                    }
                }

                // A release stored as the thread exits (the session ending
                // while the pointer is still captured) has to land before
                // the surface is destroyed, or the cursor stays on the strip.
                let along_bp = release_request.swap(NO_RELEASE, Ordering::SeqCst);
                if along_bp != NO_RELEASE {
                    let frac = (along_bp as f64 / 10_000.0).clamp(0.0, 1.0);
                    unsafe {
                        set_shortcut_inhibit(ecs[configured_edge_id as usize], ctx, false);
                        aether_edge_capture_release_at(ecs[configured_edge_id as usize], ctx, frac);
                    }
                    info!(along_bp, "released pointer back to the local desktop");
                }

                unlock_watch.stop();

                // Cleanup.
                for &ec in &ecs {
                    unsafe {
                        set_shortcut_inhibit(ec, ctx, false);
                        aether_edge_capture_unlock_pointer(ec);
                        aether_edge_capture_destroy(ec);
                    }
                }
                unsafe { aether_wayland_disconnect(ctx) };


                // cb_ctx drops here, after dispatch has stopped and no more
                // callbacks can fire into it.
                drop(cb_ctx);
            });

            // Wait for the thread to report success/failure before returning.
            match ctx_addr_rx.recv_timeout(std::time::Duration::from_secs(3)) {
                Ok(Some(_)) => {}
                Ok(None) => {
                    running.store(false, Ordering::SeqCst);
                    let _ = handle.join();
                    return Err(anyhow!("WaylandCapture: failed to start edge capture (see logs)"));
                }
                Err(_) => {
                    // Timed out waiting -- leave the thread running and let the
                    // caller retry stop()/start() rather than blocking forever.
                    warn!("WaylandCapture: start() timed out waiting for capture thread readiness");
                }
            }

            *self.thread.lock().unwrap() = Some(handle);
            *self.rx.lock().unwrap() = Some(rx);

            Ok(())
        }

        async fn stop(&self) -> Result<()> {
            self.running.store(false, Ordering::SeqCst);
            // Note: wl_display_dispatch() blocks until the next event; the
            // thread will exit on its next wakeup rather than instantly.
            if let Some(handle) = self.thread.lock().unwrap().take() {
                let _ = handle.join();
            }
            Ok(())
        }

        fn event_stream(&self) -> EventStream<CaptureEvent> {
            match self.rx.lock().unwrap().take() {
                Some(rx) => Box::pin(UnboundedReceiverStream::new(rx)),
                None => Box::pin(stream::empty()),
            }
        }

        async fn release(&self, along_bp: i32) -> Result<()> {
            self.release_request.store(along_bp.clamp(0, 10_000), Ordering::SeqCst);
            Ok(())
        }
    }

    #[cfg(test)]
    mod arm_tests {
        use super::super::aether_wayland_output_epoch_next;
        use super::{
            accept_rearm, aether_edge_capture_rearm_mapped, apply_screen_unlock, step_capture,
            ArmEffects, ArmPhase, CaptureSignal, CaptureState,
        };

        fn apply(phase: &mut ArmPhase, signal: CaptureSignal) -> ArmEffects {
            let (next, effects) = step_capture(*phase, signal);
            *phase = next;
            effects
        }

        #[test]
        fn screen_lock_leave_then_close_sends_one_leave_and_rearms() {
            // The incident: pointer leave (inhibitor dropped, Leave sent)
            // and then the layer surface is closed. Leave once, log the
            // release, recreate the strip, and the next crossing captures.
            let mut phase = ArmPhase::Armed;
            let enter = apply(&mut phase, CaptureSignal::EdgeEnter { lock_ok: true });
            assert!(enter.send_enter);
            assert_eq!(phase, ArmPhase::Captured);

            let leave = apply(&mut phase, CaptureSignal::EdgeLeave);
            assert!(leave.send_leave && leave.log_release && !leave.rearm);
            assert_eq!(phase, ArmPhase::Armed);

            let closed = apply(&mut phase, CaptureSignal::LayerClosed);
            assert!(!closed.send_leave && !closed.log_release && closed.rearm);
            assert_eq!(phase, ArmPhase::Disarmed);

            // Locker still up: the new surface is closed too. No second Leave.
            let closed_again = apply(&mut phase, CaptureSignal::LayerClosed);
            assert!(!closed_again.send_leave && closed_again.rearm);
            assert_eq!(phase, ArmPhase::Disarmed);

            let rearmed = apply(&mut phase, CaptureSignal::Rearmed);
            assert!(!rearmed.send_enter && !rearmed.send_leave && !rearmed.rearm);
            assert_eq!(phase, ArmPhase::Armed);
            let again = apply(&mut phase, CaptureSignal::EdgeEnter { lock_ok: true });
            assert!(again.send_enter);
            assert_eq!(phase, ArmPhase::Captured);
        }

        #[test]
        fn layer_closed_while_captured_leaves_once_and_rearms() {
            let mut phase = ArmPhase::Armed;
            apply(&mut phase, CaptureSignal::EdgeEnter { lock_ok: true });
            let closed = apply(&mut phase, CaptureSignal::LayerClosed);
            assert!(closed.send_leave && closed.log_release && closed.rearm);
            assert_eq!(phase, ArmPhase::Disarmed);
            let leave = apply(&mut phase, CaptureSignal::EdgeLeave);
            assert!(!leave.send_leave && !leave.log_release);
            assert_eq!(phase, ArmPhase::Disarmed);
        }

        #[test]
        fn oneshot_unlock_keeps_capture() {
            let mut phase = ArmPhase::Armed;
            apply(&mut phase, CaptureSignal::EdgeEnter { lock_ok: true });
            let hiccup = apply(&mut phase, CaptureSignal::LockDropped { relocked: true });
            assert!(!hiccup.send_leave && !hiccup.log_release && !hiccup.rearm);
            assert_eq!(phase, ArmPhase::Captured);
        }

        #[test]
        fn unlock_that_cannot_relock_returns_to_armed() {
            let mut phase = ArmPhase::Armed;
            apply(&mut phase, CaptureSignal::EdgeEnter { lock_ok: true });
            let lost = apply(&mut phase, CaptureSignal::LockDropped { relocked: false });
            assert!(lost.send_leave && lost.log_release && !lost.rearm);
            assert_eq!(phase, ArmPhase::Armed);
            let again = apply(&mut phase, CaptureSignal::EdgeEnter { lock_ok: true });
            assert!(again.send_enter);
        }

        #[test]
        fn inhibitor_inactive_then_close_leaves_once() {
            let mut phase = ArmPhase::Armed;
            apply(&mut phase, CaptureSignal::EdgeEnter { lock_ok: true });
            let inactive = apply(&mut phase, CaptureSignal::InhibitorInactive);
            assert!(inactive.send_leave && inactive.log_release && !inactive.rearm);
            assert_eq!(phase, ArmPhase::Armed);
            let closed = apply(&mut phase, CaptureSignal::LayerClosed);
            assert!(!closed.send_leave && closed.rearm);
        }

        #[test]
        fn output_change_while_captured_leaves_and_rearms() {
            let mut phase = ArmPhase::Armed;
            apply(&mut phase, CaptureSignal::EdgeEnter { lock_ok: true });
            let changed = apply(&mut phase, CaptureSignal::OutputChanged);
            assert!(changed.send_leave && changed.log_release && changed.rearm);
            assert_eq!(phase, ArmPhase::Disarmed);
            apply(&mut phase, CaptureSignal::Rearmed);
            assert_eq!(phase, ArmPhase::Armed);
        }

        #[test]
        fn output_change_while_idle_rearms_without_leave() {
            let mut phase = ArmPhase::Armed;
            let changed = apply(&mut phase, CaptureSignal::OutputChanged);
            assert!(!changed.send_leave && !changed.log_release && changed.rearm);
            assert_eq!(phase, ArmPhase::Disarmed);
        }

        #[test]
        fn peer_release_then_edge_leave_does_not_send_leave() {
            let mut phase = ArmPhase::Armed;
            apply(&mut phase, CaptureSignal::EdgeEnter { lock_ok: true });
            let release = apply(&mut phase, CaptureSignal::PeerRelease);
            assert!(!release.send_leave && release.log_release);
            assert_eq!(phase, ArmPhase::Armed);
            let leave = apply(&mut phase, CaptureSignal::EdgeLeave);
            assert!(!leave.send_leave && !leave.log_release);
        }

        #[test]
        fn failed_lock_does_not_capture_and_leave_is_quiet() {
            let mut phase = ArmPhase::Armed;
            let enter = apply(&mut phase, CaptureSignal::EdgeEnter { lock_ok: false });
            assert!(!enter.send_enter && !enter.send_leave);
            assert_eq!(phase, ArmPhase::Armed);
            let leave = apply(&mut phase, CaptureSignal::EdgeLeave);
            assert!(!leave.send_leave && !leave.log_release);
        }

        #[test]
        fn zero_output_rearm_retries_until_real_output_configures() {
            // HDMI drop: the layout substitutes monitor id 0, no wl_output
            // is bound, and KWin never configures the strip. Each attempt
            // stays disarmed so the 500 ms loop tries again. The same
            // 3840x2160 output then comes back and the configure sticks.
            let mut state = CaptureState::default();
            state.phase = ArmPhase::Disarmed;
            state.rearm_needed = true;

            assert!(!accept_rearm(&mut state, 0, false, 0, 0, false, true));
            assert!(state.rearm_needed);
            assert_eq!(state.phase, ArmPhase::Disarmed);

            // Global is back, but the round-trip produced no configure.
            assert!(!accept_rearm(&mut state, 84, true, 0, 0, false, true));
            assert!(state.rearm_needed);
            assert_eq!(state.phase, ArmPhase::Disarmed);

            // Configured, then closed before the round-trip returned.
            assert!(!accept_rearm(&mut state, 84, true, 8, 2160, true, true));
            assert!(state.rearm_needed);
            assert_eq!(state.phase, ArmPhase::Disarmed);

            // C reported failure. Do not clear the retry on stale size.
            assert!(!accept_rearm(&mut state, 84, true, 8, 2160, false, false));
            assert!(state.rearm_needed);

            assert!(accept_rearm(&mut state, 84, true, 8, 2160, false, true));
            assert!(!state.rearm_needed);
            assert_eq!(state.phase, ArmPhase::Armed);
        }

        #[test]
        fn rearm_mapped_rejects_placeholder_and_zero_size() {
            assert!(!unsafe { aether_edge_capture_rearm_mapped(0, false, 0, 0, false) });
            assert!(!unsafe { aether_edge_capture_rearm_mapped(0, true, 8, 2160, false) });
            assert!(!unsafe { aether_edge_capture_rearm_mapped(84, true, 0, 2160, false) });
            assert!(!unsafe { aether_edge_capture_rearm_mapped(84, true, 8, 0, false) });
            assert!(!unsafe { aether_edge_capture_rearm_mapped(84, false, 8, 2160, false) });
            assert!(!unsafe { aether_edge_capture_rearm_mapped(84, true, 8, 2160, true) });
            assert!(unsafe { aether_edge_capture_rearm_mapped(84, true, 8, 2160, false) });
        }

        #[test]
        fn same_resolution_hotplug_bumps_epoch_on_add_and_remove() {
            // A repeated 3840x2160 geometry event does not bump. Removing
            // the wl_output and adding it back at that same mode does.
            let epoch = unsafe { aether_wayland_output_epoch_next(7, false, false) };
            assert_eq!(epoch, 7);
            let epoch = unsafe { aether_wayland_output_epoch_next(epoch, true, false) };
            assert_eq!(epoch, 8);
            let epoch = unsafe { aether_wayland_output_epoch_next(epoch, true, false) };
            assert_eq!(epoch, 9);
            let epoch = unsafe { aether_wayland_output_epoch_next(epoch, false, true) };
            assert_eq!(epoch, 10);
            let epoch = unsafe { aether_wayland_output_epoch_next(epoch, false, false) };
            assert_eq!(epoch, 10);
        }

        #[test]
        fn enter_while_disarmed_does_not_capture() {
            let mut phase = ArmPhase::Disarmed;
            let enter = apply(&mut phase, CaptureSignal::EdgeEnter { lock_ok: true });
            assert!(!enter.send_enter);
            assert_eq!(phase, ArmPhase::Disarmed);
        }

        #[test]
        fn screen_unlock_while_armed_rearms_without_leave() {
            // HDMI came back and the strip re-armed during the lock.
            // Unlock must recreate even though the surface still looks
            // mapped and KWin never sent closed.
            let mut phase = ArmPhase::Armed;
            let unlocked = apply(&mut phase, CaptureSignal::ScreenUnlocked);
            assert!(!unlocked.send_leave && !unlocked.log_release && unlocked.rearm);
            assert_eq!(phase, ArmPhase::Disarmed);
            apply(&mut phase, CaptureSignal::Rearmed);
            assert_eq!(phase, ArmPhase::Armed);
        }

        #[test]
        fn screen_unlock_while_captured_leaves_and_rearms() {
            let mut phase = ArmPhase::Armed;
            apply(&mut phase, CaptureSignal::EdgeEnter { lock_ok: true });
            let unlocked = apply(&mut phase, CaptureSignal::ScreenUnlocked);
            assert!(unlocked.send_leave && unlocked.log_release && unlocked.rearm);
            assert_eq!(phase, ArmPhase::Disarmed);
        }

        #[test]
        fn screen_unlock_while_disarmed_keeps_rearm_pending() {
            let mut phase = ArmPhase::Disarmed;
            let unlocked = apply(&mut phase, CaptureSignal::ScreenUnlocked);
            assert!(!unlocked.send_leave && unlocked.rearm);
            assert_eq!(phase, ArmPhase::Disarmed);
        }

        #[test]
        fn unlock_with_hdmi_already_up_recreates_then_arms() {
            // The 07:59 case: strip re-armed on the real output while
            // locked, then unlock. Force a fresh re-arm; a configured
            // real output sticks.
            let mut state = CaptureState::default();
            state.phase = ArmPhase::Armed;
            state.rearm_needed = false;

            let effects = apply_screen_unlock(&mut state);
            assert!(effects.rearm);
            assert!(state.rearm_needed);
            assert_eq!(state.phase, ArmPhase::Disarmed);

            assert!(accept_rearm(&mut state, 92, true, 8, 2160, false, true));
            assert!(!state.rearm_needed);
            assert_eq!(state.phase, ArmPhase::Armed);
        }

        #[test]
        fn unlock_while_hdmi_still_down_keeps_rearm_pending() {
            // Unlock raced the reconnect: no real wl_output yet. Stay
            // pending so the 5ce447e real-output guard finishes later.
            let mut state = CaptureState::default();
            state.phase = ArmPhase::Armed;

            apply_screen_unlock(&mut state);
            assert!(state.rearm_needed);

            assert!(!accept_rearm(&mut state, 0, false, 0, 0, false, true));
            assert!(state.rearm_needed);
            assert_eq!(state.phase, ArmPhase::Disarmed);

            assert!(!accept_rearm(&mut state, 92, true, 0, 0, false, true));
            assert!(state.rearm_needed);

            assert!(accept_rearm(&mut state, 92, true, 8, 2160, false, true));
            assert!(!state.rearm_needed);
            assert_eq!(state.phase, ArmPhase::Armed);
        }
    }

} // mod capture

// ============================================================================
// Capture module re-export (for non-Linux builds)
// ============================================================================

#[cfg(not(target_os = "linux"))]
mod capture {
    use super::*;

    pub struct WaylandCapture {
        running: Arc<AtomicBool>,
        thread: Mutex<Option<std::thread::JoinHandle<()>>>,
        rx: Mutex<Option<mpsc::UnboundedReceiver<CaptureEvent>>>,
    }

    impl Default for WaylandCapture {
        fn default() -> Self {
            Self {
                running: Arc::new(AtomicBool::new(false)),
                thread: Mutex::new(None),
                rx: Mutex::new(None),
            }
        }
    }

    impl WaylandCapture {
        pub fn new() -> Self {
            Self::default()
        }

        pub fn with_edge(_edge: Edge) -> Self {
            Self::default()
        }
    }

    #[async_trait]
    impl InputCapture for WaylandCapture {
        async fn start(&self) -> Result<()> {
            warn!("WaylandCapture::start called on a non-Linux host -- no-op");
            Ok(())
        }

        async fn stop(&self) -> Result<()> {
            self.running.store(false, Ordering::SeqCst);
            if let Some(handle) = self.thread.lock().unwrap().take() {
                let _ = handle.join();
            }
            Ok(())
        }

        fn event_stream(&self) -> EventStream<CaptureEvent> {
            Box::pin(stream::empty())
        }
    }

} // mod capture

// ============================================================================
// Clipboard: real read/write/watch via zwlr_data_control_manager_v1.
// ============================================================================

#[repr(C)]
struct ClipboardOpaque {
    _private: [u8; 0],
}

extern "C" {
    fn aether_clipboard_create(ctx: *mut CtxOpaque) -> *mut ClipboardOpaque;
    fn aether_clipboard_destroy(cb: *mut ClipboardOpaque);
    fn aether_clipboard_read(
        cb: *mut ClipboardOpaque,
        mime: *const std::os::raw::c_char,
        out_size: *mut u32,
    ) -> *mut u8;
    fn aether_clipboard_write(
        cb: *mut ClipboardOpaque,
        mime: *const std::os::raw::c_char,
        data: *const u8,
        size: u32,
    ) -> bool;
    fn aether_clipboard_watch(
        cb: *mut ClipboardOpaque,
        callback: extern "C" fn(*const std::os::raw::c_char, *mut c_void),
        user_data: *mut c_void,
    );
    fn aether_clipboard_flush(cb: *mut ClipboardOpaque);
}

extern "C" {
    fn free(ptr: *mut c_void);
}

enum ClipboardCommand {
    Read {
        mime: String,
        reply: std::sync::mpsc::Sender<Option<Vec<u8>>>,
    },
    Write {
        mime: String,
        data: Vec<u8>,
        reply: std::sync::mpsc::Sender<bool>,
    },
}

extern "C" fn clipboard_selection_trampoline(mime: *const std::os::raw::c_char, user_data: *mut c_void) {
    // SAFETY: user_data is a leaked Box<mpsc::UnboundedSender<ClipboardChange>>
    // set up in WaylandClipboard::watch, valid for the clipboard's lifetime.
    let tx = unsafe { &*(user_data as *const mpsc::UnboundedSender<ClipboardChange>) };
    let mime_str = if mime.is_null() {
        None
    } else {
        Some(unsafe { std::ffi::CStr::from_ptr(mime) }.to_string_lossy().into_owned())
    };
    if let Some(mime) = mime_str {
        let _ = tx.send(ClipboardChange { mime, hash: Vec::new() });
    }
}

pub struct WaylandClipboard {
    running: Arc<AtomicBool>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    cmd_tx: Mutex<Option<std::sync::mpsc::Sender<ClipboardCommand>>>,
    watch_tx_holder: Mutex<Option<Box<mpsc::UnboundedSender<ClipboardChange>>>>,
}

impl Default for WaylandClipboard {
    fn default() -> Self {
        Self {
            running: Arc::new(AtomicBool::new(false)),
            thread: Mutex::new(None),
            cmd_tx: Mutex::new(None),
            watch_tx_holder: Mutex::new(None),
        }
    }
}

impl WaylandClipboard {
    pub fn new() -> Self {
        Self::default()
    }

    /// Start the background connection + dispatch thread if not already
    /// running. Safe to call multiple times.
    fn ensure_started(&self, watch_tx_ptr: *mut c_void) -> Result<std::sync::mpsc::Sender<ClipboardCommand>> {
        {
            let existing = self.cmd_tx.lock().unwrap();
            if let Some(tx) = existing.as_ref() {
                return Ok(tx.clone());
            }
        }

        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<ClipboardCommand>();
        let running = self.running.clone();
        running.store(true, Ordering::SeqCst);

        let watch_ptr_addr = watch_tx_ptr as usize;

        let handle = std::thread::spawn(move || {
            let watch_ptr = watch_ptr_addr as *mut c_void;
            let ctx = unsafe { aether_wayland_connect() };
            if ctx.is_null() {
                warn!("WaylandClipboard thread: failed to connect to Wayland display");
                return;
            }
            let cb = unsafe { aether_clipboard_create(ctx) };
            if cb.is_null() {
                warn!("WaylandClipboard thread: failed to create clipboard (compositor advertises neither ext_data_control_manager_v1 nor zwlr_data_control_manager_v1?)");
                unsafe { aether_wayland_disconnect(ctx) };
                return;
            }
            if !watch_ptr.is_null() {
                unsafe { aether_clipboard_watch(cb, clipboard_selection_trampoline, watch_ptr) };
            }
            info!("WaylandClipboard: connected, dispatching events");

            while running.load(Ordering::SeqCst) {
                // Drain any pending commands first.
                while let Ok(cmd) = cmd_rx.try_recv() {
                    match cmd {
                        ClipboardCommand::Read { mime, reply } => {
                            let c_mime = std::ffi::CString::new(mime).unwrap_or_default();
                            let mut size: u32 = 0;
                            let ptr = unsafe { aether_clipboard_read(cb, c_mime.as_ptr(), &mut size) };
                            let result = if ptr.is_null() {
                                None
                            } else {
                                let slice = unsafe { std::slice::from_raw_parts(ptr, size as usize) };
                                let v = slice.to_vec();
                                unsafe { free(ptr as *mut c_void) };
                                Some(v)
                            };
                            let _ = reply.send(result);
                        }
                        ClipboardCommand::Write { mime, data, reply } => {
                            let c_mime = std::ffi::CString::new(mime).unwrap_or_default();
                            let ok = unsafe {
                                aether_clipboard_write(cb, c_mime.as_ptr(), data.as_ptr(), data.len() as u32)
                            };
                            let _ = reply.send(ok);
                        }
                    }
                }

                let ret = unsafe { aether_wayland_dispatch_timeout(ctx, 200) };
                unsafe { aether_clipboard_flush(cb) };
                if ret < 0 {
                    break;
                }
            }

            unsafe {
                aether_clipboard_destroy(cb);
                aether_wayland_disconnect(ctx);
            }
        });

        *self.thread.lock().unwrap() = Some(handle);
        *self.cmd_tx.lock().unwrap() = Some(cmd_tx.clone());

        Ok(cmd_tx)
    }
}

/// Incoming file payload: u16be name length, UTF-8 basename, then bytes.
/// Stage it under ~/Downloads and hand the compositor a local file URI so
/// paste into a folder copies the file instead of a path string.
fn stage_incoming_file(data: &[u8]) -> Result<String> {
    if data.len() < 2 {
        anyhow::bail!("short file clipboard payload");
    }
    let n = u16::from_be_bytes([data[0], data[1]]) as usize;
    if n == 0 || data.len() < 2 + n {
        anyhow::bail!("truncated file clipboard name");
    }
    let name = std::str::from_utf8(&data[2..2 + n])?;
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        anyhow::bail!("unsafe clipboard file name");
    }
    let bytes = &data[2 + n..];
    if bytes.len() > 32 * 1024 * 1024 {
        anyhow::bail!("clipboard file exceeds 32MB");
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
    let dir = std::path::PathBuf::from(home).join("Downloads");
    std::fs::create_dir_all(&dir)?;
    let dest = unique_download(&dir, name);
    std::fs::write(&dest, bytes)?;
    tracing::info!("clipboard file received: {}", dest.display());
    Ok(path_to_file_uri(&dest))
}

fn unique_download(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
    let first = dir.join(name);
    if !first.exists() {
        return first;
    }
    let path = std::path::Path::new(name);
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or(name);
    let ext = path.extension().and_then(|s| s.to_str());
    for i in 2..100 {
        let next = match ext {
            Some(ext) => format!("{stem} ({i}).{ext}"),
            None => format!("{stem} ({i})"),
        };
        let candidate = dir.join(&next);
        if !candidate.exists() {
            return candidate;
        }
    }
    first
}

fn path_to_file_uri(path: &std::path::Path) -> String {
    let mut uri = String::from("file://");
    for b in path.to_string_lossy().bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => {
                uri.push(b as char);
            }
            _ => uri.push_str(&format!("%{b:02X}")),
        }
    }
    uri.push_str("\r\n");
    uri
}

impl Drop for WaylandClipboard {
    fn drop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
        // A poisoned lock during process teardown must not panic again.
        // panic-in-cleanup is an abort, which is what the image paste hit.
        if let Ok(mut tx) = self.cmd_tx.lock() {
            *tx = None;
        }
        if let Ok(mut thread) = self.thread.lock() {
            if let Some(handle) = thread.take() {
                let _ = handle.join();
            }
        }
    }
}

#[async_trait]
impl Clipboard for WaylandClipboard {
    async fn watch(&self) -> Result<EventStream<ClipboardChange>> {
        let (tx, rx) = mpsc::unbounded_channel::<ClipboardChange>();
        let tx_boxed = Box::new(tx);
        let tx_ptr = Box::as_ref(&tx_boxed) as *const _ as *mut c_void;

        self.ensure_started(tx_ptr)?;
        *self.watch_tx_holder.lock().unwrap() = Some(tx_boxed);

        Ok(Box::pin(UnboundedReceiverStream::new(rx)))
    }

    async fn read(&self, mime: &str) -> Result<Vec<u8>> {
        let cmd_tx = self.ensure_started(std::ptr::null_mut())?;
        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        cmd_tx
            .send(ClipboardCommand::Read { mime: mime.to_string(), reply: reply_tx })
            .map_err(|_| anyhow!("clipboard thread not running"))?;

        let data = tokio::task::spawn_blocking(move || reply_rx.recv())
            .await
            .map_err(|e| anyhow!("clipboard read task join error: {e}"))?
            .map_err(|_| anyhow!("clipboard thread dropped reply channel"))?;

        data.ok_or_else(|| anyhow!("clipboard has no offer for mime type '{mime}'"))
    }

    async fn write(&self, mime: &str, data: &[u8]) -> Result<()> {
        let (mime, owned) = if mime == "application/x-aetherflow-file" {
            let uri = stage_incoming_file(data)?;
            ("text/uri-list".to_string(), uri.into_bytes())
        } else {
            (mime.to_string(), data.to_vec())
        };
        let cmd_tx = self.ensure_started(std::ptr::null_mut())?;
        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        cmd_tx
            .send(ClipboardCommand::Write {
                mime,
                data: owned,
                reply: reply_tx,
            })
            .map_err(|_| anyhow!("clipboard thread not running"))?;

        let ok = tokio::task::spawn_blocking(move || reply_rx.recv())
            .await
            .map_err(|e| anyhow!("clipboard write task join error: {e}"))?
            .map_err(|_| anyhow!("clipboard thread dropped reply channel"))?;

        if ok {
            Ok(())
        } else {
            Err(anyhow!("clipboard write failed (data-control manager unavailable?)"))
        }
    }
}

#[cfg(test)]
mod entry_track_tests {
    use super::{platform_flattens, EntryTrack};

    #[test]
    fn only_mac_or_unknown_hosts_get_flattened_motion() {
        assert!(platform_flattens("macos"));
        assert!(platform_flattens("")); // older peer, keep the old behaviour
        assert!(!platform_flattens("linux"));
        assert!(!platform_flattens("windows"));
    }

    fn track(host_edge: i32, x: f64, y: f64) -> EntryTrack {
        EntryTrack { host_edge, x, y, x_extent: 1920.0, y_extent: 1080.0 }
    }

    #[test]
    fn host_right_edge_returns_when_pushed_off_our_left() {
        let mut t = track(0, 8.0, 540.0);
        assert_eq!(t.apply(100.0, 0.0), None);
        assert_eq!(t.apply(-100.0, 0.0), None); // back at x=8
        assert_eq!(t.apply(-9.0, 0.0), Some(5000)); // past x=0, halfway down
    }

    #[test]
    fn other_edges_do_not_trigger_a_return() {
        let mut t = track(0, 8.0, 540.0);
        assert_eq!(t.apply(0.0, 5000.0), None); // clamped at the bottom
        assert_eq!(t.apply(0.0, -9000.0), None); // clamped at the top
        assert_eq!(t.apply(5000.0, 0.0), None); // clamped at the far right
    }

    #[test]
    fn host_left_edge_returns_off_our_right() {
        let mut t = track(1, 1912.0, 0.0);
        assert_eq!(t.apply(-50.0, 0.0), None);
        assert_eq!(t.apply(200.0, 0.0), Some(0));
    }

    #[test]
    fn host_top_and_bottom_edges() {
        let mut bottom_of_us = track(2, 960.0, 1072.0);
        assert_eq!(bottom_of_us.apply(0.0, 20.0), Some(5000));
        let mut top_of_us = track(3, 480.0, 8.0);
        assert_eq!(top_of_us.apply(0.0, -20.0), Some(2500));
    }
}
