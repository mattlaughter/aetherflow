#pragma once

#include <stdbool.h>
#include <stdint.h>
#include <wayland-client.h>

#ifdef __cplusplus
extern "C" {
#endif

struct AetherWaylandCtx {
    struct wl_display *display;
    struct wl_registry *registry;
    struct wl_seat *seat;
    struct wl_compositor *compositor;
    struct wl_shm *shm;
    struct zwlr_virtual_pointer_manager_v1 *virtual_pointer_mgr;
    struct zwp_virtual_keyboard_manager_v1 *virtual_keyboard_mgr;
    struct zwlr_layer_shell_v1 *layer_shell;
    struct zwp_pointer_constraints_v1 *pointer_constraints;
    struct zwlr_data_control_manager_v1 *data_control_mgr;
    // ext_data_control_manager_v1: the standardized successor KWin actually
    // implements (it never implemented the zwlr_ one above). Kept as a
    // separate field/opaque pointer rather than unifying with
    // data_control_mgr -- see clipboard.c's AETHER_DC_EXT half for why
    // this needs its own compiled variant, not just a cast.
    void *ext_data_control_mgr;
    struct zwp_relative_pointer_manager_v1 *relative_pointer_mgr;
    struct zxdg_output_manager_v1 *xdg_output_mgr;
    /* NULL when the compositor does not advertise it. Used only while the
     * pointer is captured, so the host's own Meta shortcuts keep working
     * the rest of the time. */
    struct zwp_keyboard_shortcuts_inhibit_manager_v1 *shortcuts_inhibit_mgr;

    /* Monitor tracking (wl_output + zxdg_output_v1). Populated during the
     * registry roundtrips in aether_wayland_connect() and kept in a fixed
     * array -- AETHER_MAX_MONITORS is a generous real-world ceiling, not a
     * protocol limit. */
    /* Array of pointers, not entries: each entry is the user_data of its
     * wl_output/xdg_output listeners, so it must never move when the
     * array grows or an output is removed. */
    struct AetherOutputEntry **outputs;
    int output_count;
    int output_capacity;
    /* Incremented when a wl_output global is added or removed, or when
     * its geometry actually changes. Add and remove always count, even
     * when the monitor returns at the same 3840x2160, so capture re-pins
     * the edge strip. Repeated identical geometry events do not bump. */
    uint32_t output_epoch;
};

typedef struct AetherWaylandCtx AetherWaylandCtx;
typedef struct AetherVirtualPointer AetherVirtualPointer;
typedef struct AetherVirtualKeyboard AetherVirtualKeyboard;

// Opaque context
AetherWaylandCtx* aether_wayland_connect(void);
void aether_wayland_disconnect(AetherWaylandCtx* ctx);

// Basic protocol availability probe
bool aether_wayland_has_virtual_pointer(const AetherWaylandCtx* ctx);
bool aether_wayland_has_virtual_keyboard(const AetherWaylandCtx* ctx);
bool aether_wayland_has_layer_shell(const AetherWaylandCtx* ctx);
bool aether_wayland_has_pointer_constraints(const AetherWaylandCtx* ctx);
bool aether_wayland_has_data_control(const AetherWaylandCtx* ctx);
bool aether_wayland_has_ext_data_control(const AetherWaylandCtx* ctx);
bool aether_wayland_has_relative_pointer(const AetherWaylandCtx* ctx);
bool aether_wayland_has_xdg_output(const AetherWaylandCtx* ctx);
bool aether_wayland_has_keyboard_shortcuts_inhibit(const AetherWaylandCtx* ctx);

// Multi-monitor query: real compositor-reported layout, not a guess.
//
// Uses zxdg_output_v1 (logical_position/logical_size) when the compositor
// supports xdg-output-unstable-v1 (virtually all wlroots compositors,
// including Hyprland, do) -- this reports monitor geometry in the same
// *logical* (scale-adjusted) coordinate space the pointer/layer-shell
// protocols use, which is exactly what's needed to place a barrier or
// compute a warp-to-center point correctly on HiDPI/mixed-DPI setups.
// Falls back to raw wl_output geometry (physical pixels, may be wrong
// under fractional scaling) if xdg-output isn't available.
struct AetherMonitorInfo {
    uint32_t id;            // wl_output global name (stable per-connection identifier)
    char name[64];          // e.g. "DP-1", "HDMI-A-1" (from xdg_output name, or "" if unknown)
    int32_t x, y;            // Logical position in the compositor's virtual desktop space
    int32_t width, height;   // Logical size
    bool is_primary;         // First output enumerated (wl_output has no native "primary" concept)
};

// Returns the number of monitors written into `out` (up to max_monitors),
// or -1 if ctx is NULL. Call after aether_wayland_connect() -- monitor
// data is captured via roundtrips during connect, no separate dispatch
// needed.
int aether_wayland_get_monitors(const AetherWaylandCtx *ctx,
    struct AetherMonitorInfo *out, int max_monitors);

// See AetherWaylandCtx.output_epoch. 0 if ctx is NULL.
uint32_t aether_wayland_output_epoch(const AetherWaylandCtx *ctx);

// Next epoch after one output event. A wl_output global add or remove
// always advances it (`global_add_or_remove`), including a monitor that
// comes back at the same position and the same 3840x2160. A geometry or
// mode update advances it only when `value_changed` is true.
uint32_t aether_wayland_output_epoch_next(uint32_t epoch,
    bool global_add_or_remove, bool value_changed);


// Virtual pointer
AetherVirtualPointer* aether_pointer_create(AetherWaylandCtx* ctx);
void aether_pointer_destroy(AetherVirtualPointer* ptr);
void aether_pointer_motion(AetherVirtualPointer* ptr, uint32_t time, double dx, double dy);
void aether_pointer_motion_absolute(AetherVirtualPointer* ptr, uint32_t time,
    uint32_t x, uint32_t y, uint32_t x_extent, uint32_t y_extent);
void aether_pointer_button(AetherVirtualPointer* ptr, uint32_t time, uint32_t button, bool pressed);
void aether_pointer_axis(AetherVirtualPointer* ptr, uint32_t time, double dx, double dy);
void aether_pointer_frame(AetherVirtualPointer* ptr);

// Virtual keyboard (basic)
AetherVirtualKeyboard* aether_keyboard_create(AetherWaylandCtx* ctx);
void aether_keyboard_destroy(AetherVirtualKeyboard* kb);
void aether_keyboard_key(AetherVirtualKeyboard* kb, uint32_t time, uint32_t key, bool pressed);
void aether_keyboard_set_numlock(AetherVirtualKeyboard* kb, bool on);
// Recompile and upload an XKB layout. variant may be NULL or empty.
// false leaves the keymap already installed.
bool aether_keyboard_set_layout(AetherVirtualKeyboard* kb,
    const char* layout, const char* variant);

// Force this keyboard's Num Lock / Caps Lock state, overriding whatever it
// picked up from key() presses forwarded so far this session. Called once
// when a session hands control to this machine, with the real host
// keyboard's current state -- see the doc comment in virtual_keyboard.c.
void aether_keyboard_set_locked_modifiers(AetherVirtualKeyboard* kb, bool num_lock, bool caps_lock);

// Keymap (to be implemented)
bool aether_keyboard_upload_keymap(AetherVirtualKeyboard* kb, const uint8_t* data, uint32_t size);

// Edge capture
enum aether_edge {
    AETHER_EDGE_TOP = 0,
    AETHER_EDGE_BOTTOM = 1,
    AETHER_EDGE_LEFT = 2,
    AETHER_EDGE_RIGHT = 3,
};

// `edge` is the enum aether_edge value (as int) that was passed to the
// aether_edge_capture_start() call whose strip fired this Enter/Leave --
// lets the caller pick a real target monitor based on crossing direction
// instead of guessing. Always the same value on Enter and its matching
// Leave, since it identifies which strip fired, not a runtime direction.
typedef void (*aether_edge_capture_callback)(bool entered, int edge, void *user_data);

/* Why a live capture was dropped by the compositor, not by our own
 * Leave / release path. */
enum aether_capture_lost_reason {
    AETHER_CAPTURE_LOST_LAYER_CLOSED = 1,
    AETHER_CAPTURE_LOST_LOCK = 2,
    AETHER_CAPTURE_LOST_INHIBITOR = 3,
};
typedef void (*aether_capture_lost_callback)(int reason, int edge, void *user_data);
typedef void (*aether_button_callback)(uint32_t button, bool pressed, void *user_data);
typedef void (*aether_axis_callback)(double dx, double dy, void *user_data);
typedef void (*aether_key_callback)(uint32_t key, bool pressed, void *user_data);
// `num_lock`/`caps_lock` are the real keyboard's current locked state,
// decoded from the standard "evdev" XKB rules' Mod2/Lock bits -- see
// handle_keyboard_modifiers() in edge_capture.c.
typedef void (*aether_modifiers_callback)(bool num_lock, bool caps_lock, void *user_data);

struct edge_capture;
struct edge_capture *aether_edge_capture_create(void);
void aether_edge_capture_destroy(struct edge_capture *ec);
bool aether_edge_capture_attach_layer(struct edge_capture *ec, struct wl_surface *surface);
bool aether_edge_capture_attach_constraints(struct edge_capture *ec, AetherWaylandCtx *ctx);
bool aether_edge_capture_is_entered(const struct edge_capture *ec);
struct zwlr_layer_surface_v1 *aether_edge_capture_get_layer_surface(const struct edge_capture *ec);
struct zwp_pointer_constraints_v1 *aether_edge_capture_get_pointer_constraints(const struct edge_capture *ec);

// High-level: create the surface, anchor it to an edge, and start
// listening for real pointer enter/leave events. `callback` is invoked
// synchronously from within aether_wayland_dispatch() whenever the
// pointer crosses in or out of the 1px-wide strip along that edge.
//
// `output_id` is the wl_output global name (AetherMonitorInfo.id) of the
// monitor the strip must sit on. 0 is the placeholder used when the
// compositor has no outputs; start fails without calling get_layer_surface.
// With several monitors the strip only touches the desktop's outer edge if
// it is pinned to the outermost monitor in that direction.
bool aether_edge_capture_start(struct edge_capture *ec, AetherWaylandCtx *ctx,
    enum aether_edge edge, uint32_t output_id,
    aether_edge_capture_callback callback, void *user_data);

/* Fired from the Wayland dispatch thread when the compositor drops the
 * strip or a lock we could not reacquire. `reason` is an
 * aether_capture_lost_reason. May run inside a protocol event; the
 * callback must not dispatch the display or re-arm the strip itself. */
void aether_edge_capture_set_lost_callback(struct edge_capture *ec,
    aether_capture_lost_callback callback, void *user_data);

/* True after zwlr_layer_surface_v1.closed until a re-arm sticks. */
bool aether_edge_capture_strip_closed(const struct edge_capture *ec);

/* Destroy the current layer surface (if any) and create a fresh one on
 * `output_id`. Returns false when `output_id` is 0, the id does not name a
 * live wl_output, the round-trip closes the surface, or that round-trip
 * does not deliver a configure with non-zero width and height. Does not
 * call get_layer_surface in the no-output cases. The seat pointer and
 * keyboard listeners are left in place. */
bool aether_edge_capture_rearm(struct edge_capture *ec, AetherWaylandCtx *ctx,
    uint32_t output_id);

/* True only when a real output was bound and the compositor configured a
 * non-zero strip that is still open. `output_id` 0 is never enough. */
bool aether_edge_capture_rearm_mapped(uint32_t output_id, bool output_bound,
    uint32_t surf_w, uint32_t surf_h, bool closed);

/* wl_output global name the strip was last bound to, or 0 if it was not. */
uint32_t aether_edge_capture_output_id(const struct edge_capture *ec);

/* Configured layer-surface size from the last configure event. 0×0 until
 * the compositor maps the strip. Either pointer may be NULL. */
void aether_edge_capture_configured_size(const struct edge_capture *ec,
    uint32_t *width, uint32_t *height);

// Looks up the wl_output for a global name (NULL if unknown or id == 0).
struct wl_output *aether_wayland_output_by_id(const AetherWaylandCtx *ctx, uint32_t id);

// Fraction (0..1) along the strip's long axis where the pointer last
// entered it. Returns false if unknown.
bool aether_edge_capture_enter_fraction(const struct edge_capture *ec, double *out);

// Ends the pointer lock and puts the cursor back on the strip at
// `along_frac` (0..1) along its long axis, for handing control back from
// the peer.
void aether_edge_capture_release_at(struct edge_capture *ec, AetherWaylandCtx *ctx, double along_frac);

// Real mouse-button and keyboard capture while the pointer has entered the
// capture surface. Buttons come from the same wl_pointer already bound in
// aether_edge_capture_start() -- button codes are Linux evdev BTN_* values
// (matching aetherflow_platform::keycodes' evdev table and the injector's
// button_code() mapping already used on the inject side, so no extra
// translation is needed on this side of the wire).
//
// Keyboard capture binds a real wl_keyboard on the same seat (separate
// from the zwp_virtual_keyboard used for *injection*) -- key codes are
// Linux evdev KEY_* values straight from the compositor, again matching
// this crate's canonical HID<->evdev table with zero extra work needed
// here (the HID translation happens once, centrally, in
// aetherflow_platform::keycodes -- this C layer only ever speaks evdev).
// Requires ec to already have a live wl_pointer/wl_surface from a prior
// aether_edge_capture_start() call (keyboard focus follows the same
// on-demand layer-surface keyboard_interactivity already set there).
void aether_edge_capture_watch_button(struct edge_capture *ec,
    aether_button_callback callback, void *user_data);
void aether_edge_capture_watch_axis(struct edge_capture *ec,
    aether_axis_callback callback, void *user_data);
void aether_edge_capture_watch_key(struct edge_capture *ec, AetherWaylandCtx *ctx,
    aether_key_callback callback, void *user_data);

// Relative pointer motion streaming: once the pointer has entered the
// capture surface (aether_edge_capture_is_entered() == true), call this
// to lock the real cursor in place and start receiving *relative* motion
// deltas via `motion_cb` instead of absolute position -- this is what lets
// AetherFlow keep "moving the mouse" indefinitely past the physical screen
// edge without the OS cursor actually leaving the strip. Call
// aether_edge_capture_unlock_pointer() on Leave/disconnect to give the
// cursor back to the user.
typedef void (*aether_relative_motion_callback)(double dx, double dy, void *user_data);

bool aether_edge_capture_lock_pointer(struct edge_capture *ec, AetherWaylandCtx *ctx,
    aether_relative_motion_callback motion_cb, void *user_data);
void aether_edge_capture_unlock_pointer(struct edge_capture *ec);

/* Inhibit compositor shortcuts on this capture surface, or drop that
 * inhibitor. Only while the pointer is captured: the host's own Meta
 * shortcuts must keep working when control is local.
 * Returns 1 if an inhibitor was created, 2 if one was destroyed,
 * 0 if nothing changed, -1 if asked to inhibit and the compositor has
 * no manager (or the request could not be sent). */
int aether_edge_capture_set_shortcuts_inhibited(struct edge_capture *ec,
    AetherWaylandCtx *ctx, bool inhibited);
bool aether_edge_capture_is_locked(const struct edge_capture *ec);
bool aether_edge_capture_has_keyboard_focus(const struct edge_capture *ec);

// Pump the Wayland event queue once (blocking until at least one event
// batch is processed). Callers should run this in a dedicated thread/loop.
int aether_wayland_dispatch(AetherWaylandCtx *ctx);

// Poll the Wayland display fd for up to timeout_ms and dispatch any
// pending events. Returns 0 on timeout with nothing to do, >0 if events
// were dispatched, <0 on error. Prefer this over aether_wayland_dispatch()
// in a loop that needs to observe an external stop flag.
int aether_wayland_dispatch_timeout(AetherWaylandCtx *ctx, int timeout_ms);

// Clipboard (ext_data_control_manager_v1, or zwlr_data_control_manager_v1
// on compositors that only implement the older wlr protocol -- picked at
// runtime in clipboard_dispatch.c)
typedef void (*aether_clipboard_callback)(const char *mime, void *user_data);

struct aether_clipboard;
struct aether_clipboard *aether_clipboard_create(AetherWaylandCtx *ctx);
void aether_clipboard_destroy(struct aether_clipboard *cb);

// Read the current clipboard contents for a given MIME type. Returns a
// malloc'd buffer (caller must free()) and sets *out_size, or NULL if the
// clipboard has no offer, the mime type isn't available, or on error.
uint8_t *aether_clipboard_read(struct aether_clipboard *cb, const char *mime, uint32_t *out_size);

// Set the clipboard to the given data for the given MIME type (single
// type only, for simplicity). Takes ownership of nothing -- data is
// copied internally.
bool aether_clipboard_write(struct aether_clipboard *cb, const char *mime,
    const uint8_t *data, uint32_t size);

// Register a callback fired (from aether_wayland_dispatch/_timeout) when
// a new clipboard selection appears (mime is the first advertised type,
// or NULL if the selection was cleared).
void aether_clipboard_watch(struct aether_clipboard *cb,
    aether_clipboard_callback callback, void *user_data);
/* Call after each dispatch. Selection does not announce inline. */
void aether_clipboard_flush(struct aether_clipboard *cb);

#ifdef __cplusplus
}
#endif