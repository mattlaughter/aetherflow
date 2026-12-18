/**
 * @file edge_capture.c
 * @brief Edge capture using zwlr_layer_shell_v1 and pointer constraints.
 *
 * This module provides a basic skeleton for edge detection by tracking
 * pointer enter/leave events on layer surfaces with anchor configuration.
 *
 * Protocol references:
 *   - zwlr_layer_shell_v1: create layer surfaces with anchors/edges
 *   - zwp_pointer_constraints: pointer constraints for edge detection
 *
 * Build notes:
 *   - The wayland-protocol interface struct pointers (zwp_pointer_constraints_interface,
 *     zxdg_shell_v1_interface) come from wayland-protocols headers which may not
 *     be installed as system includes.  This module uses interface-name strings for
 *     runtime availability probing via the has_*() functions.  If the headers are
 *     absent, create/no-op and has_*() returns false.
 *
 * The intended workflow is:
 *   1. aether_wayland_connect() — connects to the compositor and binds core
 *      protocols (compositor, shell).  Extension protocol objects (layer_shell,
 *      pointer_constraints) are set during the registry roundtrip by matching
 *     interface-name strings; NULL if the compositor doesn't announce them.
 *   2. aether_edge_capture_create() — allocate an edge_capture instance.
 *   3. aether_edge_capture_attach_layer() — bind a zwlr_layer_surface_v1 to
 *      the layer_shell; the compositor must have announced zwlr_layer_shell_v1.
 *   4. aether_edge_capture_attach_constraints() — bind zwp_pointer_constraints
 *      if the compositor announced it.
 *   5. aether_edge_capture_on_enter()/on_leave() — pointer enter/leave
 *      callbacks; stubs that set a flag.
 *   6. aether_edge_capture_is_entered() / get_layer_surface() /
 *      get_pointer_constraints() — query helpers.
 *   7. aether_edge_capture_destroy() — free the instance.
 */

#define _DEFAULT_SOURCE
#include "aether_wayland.h"
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <sys/mman.h>
#include <fcntl.h>
// Include generated wayland-protocols headers from the build tree
#include "protocol-vp-client.h"
#include "protocol-ls-client.h"
#include "protocol-pc-client.h"
#include "protocol-rp-client.h"
#include "protocol-ksi-client.h"
// Include core wayland-client
#include <wayland-client.h>

/* ——————————————————————————————————————————————————————— */
/* Edge-capture state                                                          */

/** Opaque per-edge capture context. */
struct edge_capture {
    /* Layer shell managing this surface's layer_surface */
    struct zwlr_layer_shell_v1 *layer_shell;

    /* Individual layer surface for edge tracking */
    struct zwlr_layer_surface_v1 *layer_surface;

    /* Pointer constraints object (may be NULL if not available) */
    struct zwp_pointer_constraints_v1 *pointer_constraints;

    /* Track whether pointer is currently over the surface */
    bool pointer_entered;

    /* Wayland objects owned by start() */
    struct wl_surface *surface;
    struct wl_pointer *pointer;
    struct wl_shm *shm;

    /* Relative-motion pointer lock (set up by lock_pointer/unlock_pointer) */
    struct zwp_locked_pointer_v1 *locked_pointer;
    struct zwp_relative_pointer_v1 *relative_pointer;
    bool lock_active; /* true only after the compositor's 'locked' event fires */
    aether_relative_motion_callback motion_cb;
    void *motion_user_data;
    /* ctx passed to the lock_pointer() call that set motion_cb, kept around
     * so handle_unlocked() can immediately re-request the lock (see its
     * doc comment) without needing a round-trip back into Rust. */
    AetherWaylandCtx *lock_ctx;

    /* Callback fired on enter/leave */
    aether_edge_capture_callback callback;
    void *callback_user_data;
    /* Compositor took the lock or the strip (screen lock, closed layer
     * surface, inhibitor revoked after it had been active). */
    aether_capture_lost_callback lost_cb;
    void *lost_user_data;

    /* Which edge (enum aether_edge) this instance was started for -- set
     * in aether_edge_capture_start(), passed back on every Enter/Leave
     * so the caller can pick a real target monitor by direction instead
     * of guessing. */
    int edge;

    /* Monitor this strip is pinned to (NULL = compositor's choice).
     * output_id is the wl_output global name so a re-arm can look the
     * output up again after a hotplug; the wl_output pointer itself is
     * dangling once the registry removes that output. */
    struct wl_output *output;
    uint32_t output_id;
    /* Set when the compositor sends zwlr_layer_surface_v1.closed (KWin
     * does this for non-overlay layer surfaces when the screen locker
     * starts, and when the output goes away). The strip is gone until
     * aether_edge_capture_rearm() creates a fresh wl_surface. */
    bool strip_closed;

    /* Surface-local position of the last real pointer enter, and the
     * strip's configured size -- lets the caller work out how far along
     * the edge the crossing happened. */
    double enter_sx, enter_sy;
    uint32_t surf_w, surf_h;

    /* Button/key capture callbacks (registered via watch_button/watch_key) */
    aether_button_callback button_callback;
    void *button_user_data;
    aether_axis_callback axis_callback;
    void *axis_user_data;
    struct wl_keyboard *keyboard;
    aether_key_callback key_callback;
    void *key_user_data;
    aether_modifiers_callback modifiers_callback;
    void *modifiers_user_data;
    /* KWin only activates the pointer lock while this surface holds
     * keyboard focus -- see aether_edge_capture_has_keyboard_focus(). */
    bool kbd_focus;

    /* Compositor keyboard-shortcut inhibitor. Non-NULL only while the
     * pointer is captured. Destroyed on return, disconnect, and shutdown
     * so Meta on the host desktop keeps opening the launcher. */
    struct zwp_keyboard_shortcuts_inhibitor_v1 *inhibitor;
    /* True only after the compositor's `active` event. The first event
     * is often `inactive` (surface not focused yet); that one must not
     * be treated as the compositor revoking a grant it never made. */
    bool inhibitor_active;

    /* User data cookie */
    void *user_data;
};

/* ——————————————————————————————————————————————————————— */
/* Edge capture creation                                                         */

/**
 * aether_edge_capture_create — create a new edge context.
 *
 * Returns: pointer to allocated edge_capture, or NULL on failure.
 *
 * Note: We initialise layer_shell and pointer_constraints to NULL since
 * AetherWaylandCtx is forward-declared in aether_wayland.h.  The caller
 * should use the has_*() probe functions after connect() to determine
 * availability, then populate the fields via the attach functions below.
 */
struct edge_capture *
aether_edge_capture_create(void)
{
    struct edge_capture *ec = calloc(1, sizeof(*ec));
    if (!ec) return NULL;

    /* Fields are zero-initialised; attach functions will populate them. */
    ec->layer_shell = NULL;
    ec->pointer_constraints = NULL;

    return ec;
}

/* ——————————————————————————————————————————————————————— */
/* Edge capture destroy                                                          */

void
aether_edge_capture_destroy(struct edge_capture *ec)
{
    if (!ec) return;

    if (ec->inhibitor) zwp_keyboard_shortcuts_inhibitor_v1_destroy(ec->inhibitor);
    if (ec->relative_pointer) zwp_relative_pointer_v1_destroy(ec->relative_pointer);
    if (ec->locked_pointer) zwp_locked_pointer_v1_destroy(ec->locked_pointer);
    if (ec->keyboard) wl_keyboard_destroy(ec->keyboard);
    if (ec->pointer) wl_pointer_destroy(ec->pointer);
    if (ec->layer_surface) zwlr_layer_surface_v1_destroy(ec->layer_surface);
    if (ec->surface) wl_surface_destroy(ec->surface);

    free(ec);
}

/* Forward declarations for layer surface handlers */
static void handle_layer_surface_configure(void *data,
    struct zwlr_layer_surface_v1 *surface,
    uint32_t serial, uint32_t width, uint32_t height);
static void handle_layer_surface_closed(void *data,
    struct zwlr_layer_surface_v1 *surface);
static void drop_capture_objects(struct edge_capture *ec);
static bool arm_strip(struct edge_capture *ec, AetherWaylandCtx *ctx, uint32_t output_id);

/* ——————————————————————————————————————————————————————— */
/* Layer surface create                                                          */

/**
 * aether_edge_capture_attach_layer — attach a layer_surface for edge tracking.
 *
 * The compositor must have announced zwlr_layer_shell_v1 during registry
 * roundtrip, and the layer_shell object must be bound in ctx.
 *
 * Returns: true on success, false if the layer_shell or
 * zwlr_layer_surface_v1_create cannot be performed.
 */
bool
aether_edge_capture_attach_layer(struct edge_capture *ec,
    struct wl_surface *surface)
{
    /* A NULL output is the zero-output placeholder. Do not ask the
     * compositor for a layer surface it will never map. */
    if (!ec || !surface || !ec->output) return false;

    /* Use the zwlr prefix from the generated protocol header (protocol-ls-client.h).
     * ZWLR_LAYER_SHELL_V1_LAYER_TOP is the enum value for the top layer. */
    ec->layer_surface =
        zwlr_layer_shell_v1_get_layer_surface(ec->layer_shell, surface,
            ec->output, ZWLR_LAYER_SHELL_V1_LAYER_TOP, "aetherflow-edge");
    if (!ec->layer_surface) return false;

    /* Attach the layer surface listener */
    static const struct zwlr_layer_surface_v1_listener layer_listener = {
        .configure = handle_layer_surface_configure,
        .closed    = handle_layer_surface_closed,
    };
    zwlr_layer_surface_v1_add_listener(ec->layer_surface, &layer_listener, ec);

    return true;
}

/* ——————————————————————————————————————————————————————— */
/* Pointer constraints attach                                                      */

/**
 * aether_edge_capture_attach_constraints — bind pointer constraints.
 *
 * Most compositors announce zwp_pointer_constraints; if available we
 * bind it now.  If the headers / protocol are absent, this is a no-op.
 *
 * NOTE: Uses zwp_pointer_constraints_interface from protocol-vp-client.h
 * if available.  If the header isn't installed, this is a no-op and
 * has_pointer_constraints() will return false.
 */
bool
aether_edge_capture_attach_constraints(struct edge_capture *ec,
    AetherWaylandCtx *ctx)
{
    if (!ec || !ctx) return false;

    if (ec->pointer_constraints) return true;

    if (!ctx->pointer_constraints) return false;

    ec->pointer_constraints = ctx->pointer_constraints;
    return true;
}

/* ——————————————————————————————————————————————————————— */
/* Layer surface event handlers                                                  */

static void
handle_layer_surface_configure(void *data,
    struct zwlr_layer_surface_v1 *surface,
    uint32_t serial, uint32_t width, uint32_t height)
{
    struct edge_capture *ec = data;

    /* Required: acknowledge the configure event */
    zwlr_layer_surface_v1_ack_configure(surface, serial);

    if (ec) {
        ec->surf_w = width;
        ec->surf_h = height;
    }

    if (!ec || !ec->shm || !ec->surface) return;
    if (width == 0) width = 1;
    if (height == 0) height = 1;

    int stride = width * 4;
    int size = stride * height;

    char name[] = "/aetherflow-edge-XXXXXX";
    int fd = -1;
    for (int i = 0; i < 100 && fd < 0; i++) {
        snprintf(name, sizeof(name), "/aetherflow-edge-%06x", rand() & 0xFFFFFF);
        fd = shm_open(name, O_CREAT | O_EXCL | O_RDWR, 0600);
    }
    if (fd < 0) return;
    shm_unlink(name);

    if (ftruncate(fd, size) != 0) { close(fd); return; }

    void *pool_data = mmap(NULL, size, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (pool_data == MAP_FAILED) { close(fd); return; }
    memset(pool_data, 0, size); /* fully transparent ARGB8888 */

    struct wl_shm_pool *pool = wl_shm_create_pool(ec->shm, fd, size);
    struct wl_buffer *buffer = wl_shm_pool_create_buffer(pool, 0,
        width, height, stride, WL_SHM_FORMAT_ARGB8888);
    wl_shm_pool_destroy(pool);
    munmap(pool_data, size);
    close(fd);

    wl_surface_attach(ec->surface, buffer, 0, 0);
    wl_surface_damage_buffer(ec->surface, 0, 0, width, height);
    wl_surface_commit(ec->surface);
}

static void
handle_layer_surface_closed(void *data,
    struct zwlr_layer_surface_v1 *surface)
{
    struct edge_capture *ec = data;
    (void)surface;
    if (!ec) return;

    /* KWin sends `closed` for layer-shell surfaces that are not the lock
     * screen when kscreenlocker starts, and compositors send it when the
     * output the surface was on goes away. The object is inert: it must be
     * destroyed, and a new wl_surface is required to map the strip again
     * (get_layer_surface on a wl_surface that already has a committed
     * buffer is a protocol error). Nulling the pointer and keeping the
     * dead surface is why the edge never captured again after a lock. */
    ec->strip_closed = true;
    ec->pointer_entered = false;
    ec->kbd_focus = false;

    /* Notify while the lock and inhibitor still exist so the caller can
     * drop them through the normal helpers (and log once). Must not
     * round-trip or re-arm from that callback: we are inside dispatch. */
    if (ec->lost_cb)
        ec->lost_cb(AETHER_CAPTURE_LOST_LAYER_CLOSED, ec->edge, ec->lost_user_data);

    drop_capture_objects(ec);

    if (ec->layer_surface) {
        zwlr_layer_surface_v1_destroy(ec->layer_surface);
        ec->layer_surface = NULL;
    }
    if (ec->surface) {
        wl_surface_destroy(ec->surface);
        ec->surface = NULL;
    }
}

/* ——————————————————————————————————————————————————————— */
/* Enter / leave event handling stubs                                            */

/**
 * aether_edge_capture_on_enter — pointer entered the layer surface.
 *
 * Stub: record that the pointer is over the surface.  In a full
 * implementation this would interrogate the anchor/edge configuration
 * to determine which edge(s) the pointer is near.
 */
void
aether_edge_capture_on_enter(struct edge_capture *ec)
{
    if (!ec) return;
    ec->pointer_entered = true;
}

/**
 * aether_edge_capture_on_leave — pointer left the layer surface.
 *
 * Stub: clear the entered flag.  Full implementation would compute
 * edge-specific data (e.g. which anchor corner the pointer approached).
 */
void
aether_edge_capture_on_leave(struct edge_capture *ec)
{
    if (!ec) return;
    ec->pointer_entered = false;
}

/* ——————————————————————————————————————————————————————— */
/* Edge query helpers (stubs)                                                    */

/** Return true if the pointer is currently over the layer surface. */
bool
aether_edge_capture_is_entered(const struct edge_capture *ec)
{
    if (!ec) return false;
    return ec->pointer_entered;
}

/** Return the layer_surface object, or NULL. */
struct zwlr_layer_surface_v1 *
aether_edge_capture_get_layer_surface(const struct edge_capture *ec)
{
    if (!ec) return NULL;
    return ec->layer_surface;
}

/** Return the pointer_constraints object, or NULL. */
struct zwp_pointer_constraints_v1 *
aether_edge_capture_get_pointer_constraints(const struct edge_capture *ec)
{
    if (!ec) return NULL;
    return ec->pointer_constraints;
}

/* ——————————————————————————————————————————————————————— */
/* Registry global listeners                                                       */

/* ——————————————————————————————————————————————————————— */
/* High-level start(): real edge-anchored surface + pointer events              */

static void
handle_pointer_enter(void *data, struct wl_pointer *pointer,
    uint32_t serial, struct wl_surface *surface, wl_fixed_t sx, wl_fixed_t sy)
{
    (void)pointer; (void)serial; (void)surface;
    struct edge_capture *ec = data;
    if (!ec) return;

    /* Wayland/wlroots seat implementations (observed on Hyprland) can fire
     * a synthetic enter at the sentinel coordinate (-1, -1) the instant a
     * wl_pointer listener is attached via wl_seat_get_pointer(), before any
     * real cursor motion has happened -- this establishes serial state, not
     * a genuine edge crossing. It's immediately followed by a locked/
     * unlocked/leave sequence in the same event batch. Ignore it so callers
     * only see real edge-crossing Enter events. */
    if (sx == wl_fixed_from_int(-1) && sy == wl_fixed_from_int(-1)) {
        return;
    }

    ec->enter_sx = wl_fixed_to_double(sx);
    ec->enter_sy = wl_fixed_to_double(sy);
    ec->pointer_entered = true;
    if (ec->callback) ec->callback(true, ec->edge, ec->callback_user_data);
}

static void
handle_pointer_leave(void *data, struct wl_pointer *pointer,
    uint32_t serial, struct wl_surface *surface)
{
    (void)pointer; (void)serial; (void)surface;
    struct edge_capture *ec = data;
    if (!ec) return;

    /* Guard against the phantom leave that pairs with the phantom (-1,-1)
     * enter filtered in handle_pointer_enter() above: if we never actually
     * recorded a real entry (pointer_entered is already false), this leave
     * has nothing real to end and would otherwise fire a spurious Leave
     * callback with no matching Enter ever delivered to the caller. */
    if (!ec->pointer_entered) {
        return;
    }

    ec->pointer_entered = false;
    if (ec->callback) ec->callback(false, ec->edge, ec->callback_user_data);
}

static void handle_pointer_motion(void *data, struct wl_pointer *pointer,
    uint32_t time, wl_fixed_t sx, wl_fixed_t sy)
{ (void)data; (void)pointer; (void)time; (void)sx; (void)sy; }

static void handle_pointer_button(void *data, struct wl_pointer *pointer,
    uint32_t serial, uint32_t time, uint32_t button, uint32_t state)
{
    (void)pointer; (void)serial; (void)time;
    struct edge_capture *ec = data;
    if (!ec || !ec->button_callback) return;
    /* Only forward while actually captured -- clicks on this machine's
     * own desktop, made anywhere other than our capture strip, never
     * generate a wl_pointer event for us in the first place (the strip
     * surface only receives events while the real cursor is over it),
     * so this doesn't need its own "entered" guard the way the Windows/
     * macOS hooks do -- those observe ALL system input and must filter;
     * this only ever sees input already scoped to our surface. */
    bool pressed = (state == WL_POINTER_BUTTON_STATE_PRESSED);
    ec->button_callback(button, pressed, ec->button_user_data);
}

static void handle_pointer_axis(void *data, struct wl_pointer *pointer,
    uint32_t time, uint32_t axis, wl_fixed_t value)
{
    (void)pointer; (void)time;
    struct edge_capture *ec = data;
    if (!ec || !ec->axis_callback) return;
    /* Same scoping as handle_pointer_button: only arrives while the cursor
     * is on our strip. Value is in surface pixels, positive = down/right. */
    double v = wl_fixed_to_double(value);
    if (axis == WL_POINTER_AXIS_VERTICAL_SCROLL) {
        ec->axis_callback(0.0, v, ec->axis_user_data);
    } else if (axis == WL_POINTER_AXIS_HORIZONTAL_SCROLL) {
        ec->axis_callback(v, 0.0, ec->axis_user_data);
    }
}

static void handle_pointer_frame(void *data, struct wl_pointer *pointer)
{ (void)data; (void)pointer; }

static const struct wl_pointer_listener pointer_listener = {
    .enter = handle_pointer_enter,
    .leave = handle_pointer_leave,
    .motion = handle_pointer_motion,
    .button = handle_pointer_button,
    .axis = handle_pointer_axis,
    .frame = handle_pointer_frame,
};

/* Map a fresh layer-shell strip. Destroys any previous surface first:
 * the protocol rejects get_layer_surface on a wl_surface that already
 * has a committed buffer, which is exactly the state `closed` leaves
 * us in. Does not touch the seat pointer/keyboard or round-trip. */
static bool
arm_strip(struct edge_capture *ec, AetherWaylandCtx *ctx, uint32_t output_id)
{
    if (!ec || !ctx || !ctx->compositor || !ec->layer_shell) return false;

    if (ec->layer_surface) {
        zwlr_layer_surface_v1_destroy(ec->layer_surface);
        ec->layer_surface = NULL;
    }
    if (ec->surface) {
        wl_surface_destroy(ec->surface);
        ec->surface = NULL;
    }
    ec->pointer_entered = false;
    ec->kbd_focus = false;
    ec->surf_w = 0;
    ec->surf_h = 0;

    /* Thickness of the strip, perpendicular to the edge it's anchored to.
     * A 1px strip (the original value) loses the race against real cursor
     * motion on compositors that don't confirm zwp_locked_pointer_v1
     * quickly: live-captured KWin logs showed the physical pointer exiting
     * the 1px hit-test region and firing a genuine wl_pointer.leave on
     * *every* crossing attempt, with the compositor's 'locked' event
     * still unconfirmed (lock_active=false) each time -- the freeze
     * request always lost the race before it could take effect. This
     * doesn't change where the edge visually is (exclusive_zone is -1,
     * so it never reserves screen space or shifts other windows) -- it
     * just gives the lock enough real screen room to land before
     * ordinary hand motion could carry the cursor past it. */
    const uint32_t STRIP_THICKNESS = 8;

    uint32_t anchor;
    uint32_t width = 0, height = 0;
    switch ((enum aether_edge)ec->edge) {
    case AETHER_EDGE_TOP:    anchor = ZWLR_LAYER_SURFACE_V1_ANCHOR_TOP
                                     | ZWLR_LAYER_SURFACE_V1_ANCHOR_LEFT
                                     | ZWLR_LAYER_SURFACE_V1_ANCHOR_RIGHT;
                              height = STRIP_THICKNESS; break;
    case AETHER_EDGE_BOTTOM: anchor = ZWLR_LAYER_SURFACE_V1_ANCHOR_BOTTOM
                                     | ZWLR_LAYER_SURFACE_V1_ANCHOR_LEFT
                                     | ZWLR_LAYER_SURFACE_V1_ANCHOR_RIGHT;
                              height = STRIP_THICKNESS; break;
    case AETHER_EDGE_LEFT:   anchor = ZWLR_LAYER_SURFACE_V1_ANCHOR_LEFT
                                     | ZWLR_LAYER_SURFACE_V1_ANCHOR_TOP
                                     | ZWLR_LAYER_SURFACE_V1_ANCHOR_BOTTOM;
                              width = STRIP_THICKNESS; break;
    case AETHER_EDGE_RIGHT:  anchor = ZWLR_LAYER_SURFACE_V1_ANCHOR_RIGHT
                                     | ZWLR_LAYER_SURFACE_V1_ANCHOR_TOP
                                     | ZWLR_LAYER_SURFACE_V1_ANCHOR_BOTTOM;
                              width = STRIP_THICKNESS; break;
    default: return false;
    }

    /* id 0 is VirtualDesktopLayout's fake monitor when wl_output count
     * is zero. A removed global also misses the lookup. Either way,
     * get_layer_surface must not run: KWin accepts a NULL output and
     * then never configures the surface, and the retry loop would stop. */
    ec->output = NULL;
    ec->output_id = 0;
    if (output_id == 0)
        return false;
    ec->output = aether_wayland_output_by_id(ctx, output_id);
    if (!ec->output)
        return false;
    ec->output_id = output_id;

    ec->surface = wl_compositor_create_surface(ctx->compositor);
    if (!ec->surface) return false;

    if (!aether_edge_capture_attach_layer(ec, ec->surface)) {
        wl_surface_destroy(ec->surface);
        ec->surface = NULL;
        return false;
    }

    zwlr_layer_surface_v1_set_anchor(ec->layer_surface, anchor);
    zwlr_layer_surface_v1_set_size(ec->layer_surface, width, height);
    zwlr_layer_surface_v1_set_exclusive_zone(ec->layer_surface, -1);
    /* On-demand keyboard focus: without this Hyprland (and likely other
     * wlroots compositors) never treats our capture surface as "focused",
     * and zwp_pointer_constraints_v1.lock_pointer silently never fires its
     * 'locked' event even though the request itself succeeds. We don't
     * actually need keyboard events here -- just enough focus to make
     * pointer locking activate.
     *
     * EXCLUSIVE was tried here as an experiment to see if KWin needed
     * stronger focus than on-demand eligibility to confirm the lock
     * promptly -- it didn't help (KWin still needed a pointer click, see
     * prime_pointer_activation() in the Rust capture code; switching to
     * EXCLUSIVE only while capturing was also tried and didn't help),
     * and EXCLUSIVE has a real downside ON_DEMAND doesn't: it can steal
     * keyboard focus just from hovering near the edge, without ever
     * intending to cross. Back to ON_DEMAND. */
    zwlr_layer_surface_v1_set_keyboard_interactivity(ec->layer_surface,
        ZWLR_LAYER_SURFACE_V1_KEYBOARD_INTERACTIVITY_ON_DEMAND);
    wl_surface_commit(ec->surface);
    ec->strip_closed = false;
    return true;
}

bool
aether_edge_capture_start(struct edge_capture *ec, AetherWaylandCtx *ctx,
    enum aether_edge edge, uint32_t output_id,
    aether_edge_capture_callback callback, void *user_data)
{
    if (!ec || !ctx) return false;
    if (!ctx->compositor || !ctx->layer_shell || !ctx->seat) return false;

    ec->edge = (int)edge;
    ec->layer_shell = ctx->layer_shell;
    ec->shm = ctx->shm;
    ec->callback = callback;
    ec->callback_user_data = user_data;

    if (!arm_strip(ec, ctx, output_id)) return false;

    wl_display_roundtrip(ctx->display);

    /* A close during that round-trip (screen already locked) destroyed
     * the surface. Still bind the pointer so a later re-arm receives
     * enter/leave; the caller retries the strip. */
    if (!ec->pointer) {
        ec->pointer = wl_seat_get_pointer(ctx->seat);
        if (!ec->pointer) return false;
        wl_pointer_add_listener(ec->pointer, &pointer_listener, ec);
    }

    return true;
}

void
aether_edge_capture_set_lost_callback(struct edge_capture *ec,
    aether_capture_lost_callback callback, void *user_data)
{
    if (!ec) return;
    ec->lost_cb = callback;
    ec->lost_user_data = user_data;
}

bool
aether_edge_capture_strip_closed(const struct edge_capture *ec)
{
    return ec && ec->strip_closed;
}

bool
aether_edge_capture_rearm_mapped(uint32_t output_id, bool output_bound,
    uint32_t surf_w, uint32_t surf_h, bool closed)
{
    return output_id != 0 && output_bound && !closed && surf_w > 0 && surf_h > 0;
}

uint32_t
aether_edge_capture_output_id(const struct edge_capture *ec)
{
    return ec ? ec->output_id : 0;
}

void
aether_edge_capture_configured_size(const struct edge_capture *ec,
    uint32_t *width, uint32_t *height)
{
    if (width) *width = ec ? ec->surf_w : 0;
    if (height) *height = ec ? ec->surf_h : 0;
}

bool
aether_edge_capture_rearm(struct edge_capture *ec, AetherWaylandCtx *ctx,
    uint32_t output_id)
{
    bool output_bound;

    if (!ec || !ctx || !ctx->compositor || !ctx->layer_shell) return false;
    ec->layer_shell = ctx->layer_shell;
    ec->shm = ctx->shm;
    /* The previous lock named the old wl_surface. Drop it before the
     * new strip exists so a oneshot `unlocked` cannot relock the corpse. */
    drop_capture_objects(ec);
    if (!arm_strip(ec, ctx, output_id)) return false;
    /* If the locker is still up, KWin closes this surface before the
     * round-trip returns. With zero outputs there is no configure at all. */
    if (ctx->display) wl_display_roundtrip(ctx->display);
    output_bound = aether_wayland_output_by_id(ctx, ec->output_id) != NULL;
    if (!output_bound) {
        /* Removed during the round-trip. Do not touch the old wl_output. */
        ec->output = NULL;
        ec->output_id = 0;
    }
    return ec->layer_surface != NULL
        && aether_edge_capture_rearm_mapped(ec->output_id, output_bound,
            ec->surf_w, ec->surf_h, ec->strip_closed);
}

void
aether_edge_capture_watch_button(struct edge_capture *ec,
    aether_button_callback callback, void *user_data)
{
    if (!ec) return;
    ec->button_callback = callback;
    ec->button_user_data = user_data;
}

void
aether_edge_capture_watch_axis(struct edge_capture *ec,
    aether_axis_callback callback, void *user_data)
{
    if (!ec) return;
    ec->axis_callback = callback;
    ec->axis_user_data = user_data;
}

static void
handle_keyboard_keymap(void *data, struct wl_keyboard *kb,
    uint32_t format, int32_t fd, uint32_t size)
{
    (void)data; (void)kb; (void)format;
    /* We only care about key press/release events, not the keymap
     * itself -- evdev keycodes arrive in handle_keyboard_key() below
     * regardless of layout, which is all this capture path forwards
     * (the layout-aware symbol lookup, if ever needed, belongs on the
     * *injecting* end, not here). Still must close the fd we're handed
     * or it leaks one per keymap update. */
    if (fd >= 0) close(fd);
    (void)size;
}

static void
handle_keyboard_enter(void *data, struct wl_keyboard *kb, uint32_t serial,
    struct wl_surface *surface, struct wl_array *keys)
{
    (void)kb; (void)serial; (void)keys;
    struct edge_capture *ec = data;
    if (ec && surface == ec->surface) ec->kbd_focus = true;
}

static void
handle_keyboard_leave(void *data, struct wl_keyboard *kb, uint32_t serial,
    struct wl_surface *surface)
{
    (void)kb; (void)serial;
    struct edge_capture *ec = data;
    if (ec && surface == ec->surface) ec->kbd_focus = false;
}

static void
handle_keyboard_key(void *data, struct wl_keyboard *kb, uint32_t serial,
    uint32_t time, uint32_t key, uint32_t state)
{
    (void)kb; (void)serial; (void)time;
    struct edge_capture *ec = data;
    if (!ec || !ec->key_callback) return;
    /* Same reasoning as handle_pointer_button: this seat's keyboard focus
     * is on-demand and tied to our capture surface's focus state (set in
     * aether_edge_capture_start()), so we only receive key events at all
     * while genuinely focused/captured -- no separate "entered" guard
     * needed here either. */
    bool pressed = (state == WL_KEYBOARD_KEY_STATE_PRESSED);
    ec->key_callback(key, pressed, ec->key_user_data);
}

static void
handle_keyboard_modifiers(void *data, struct wl_keyboard *kb, uint32_t serial,
    uint32_t mods_depressed, uint32_t mods_latched, uint32_t mods_locked, uint32_t group)
{
    (void)kb; (void)serial; (void)mods_depressed; (void)mods_latched; (void)group;
    struct edge_capture *ec = data;
    if (!ec || !ec->modifiers_callback) return;
    /* Standard "evdev" XKB rules (the default on every tested compositor,
     * and what aether_keyboard_create()'s uploaded keymap also uses) fix
     * Lock (Caps) at bit 1 and Mod2 (Num) at bit 4 -- decode here, once,
     * so the wire format carries a named NumLock/CapsLock pair rather
     * than a raw xkb mask the receiving side would have no way to
     * interpret without assuming the same keymap. */
    bool caps = (mods_locked & (1u << 1)) != 0;
    bool num = (mods_locked & (1u << 4)) != 0;
    ec->modifiers_callback(num, caps, ec->modifiers_user_data);
}

static const struct wl_keyboard_listener keyboard_listener = {
    .keymap = handle_keyboard_keymap,
    .enter = handle_keyboard_enter,
    .leave = handle_keyboard_leave,
    .key = handle_keyboard_key,
    .modifiers = handle_keyboard_modifiers,
};

void
aether_edge_capture_watch_key(struct edge_capture *ec, AetherWaylandCtx *ctx,
    aether_key_callback callback, void *user_data)
{
    if (!ec || !ctx || !ctx->seat) return;
    if (!ec->keyboard) {
        ec->keyboard = wl_seat_get_keyboard(ctx->seat);
        if (!ec->keyboard) return;
        wl_keyboard_add_listener(ec->keyboard, &keyboard_listener, ec);
    }
    ec->key_callback = callback;
    ec->key_user_data = user_data;
}

void
aether_edge_capture_watch_modifiers(struct edge_capture *ec, AetherWaylandCtx *ctx,
    aether_modifiers_callback callback, void *user_data)
{
    if (!ec || !ctx || !ctx->seat) return;
    if (!ec->keyboard) {
        ec->keyboard = wl_seat_get_keyboard(ctx->seat);
        if (!ec->keyboard) return;
        wl_keyboard_add_listener(ec->keyboard, &keyboard_listener, ec);
    }
    ec->modifiers_callback = callback;
    ec->modifiers_user_data = user_data;
}

/* ——————————————————————————————————————————————————————— */
/* Relative pointer motion: lock the real cursor, stream deltas          */

static void
handle_relative_motion(void *data, struct zwp_relative_pointer_v1 *pointer,
    uint32_t utime_hi, uint32_t utime_lo,
    wl_fixed_t dx, wl_fixed_t dy, wl_fixed_t dx_unaccel, wl_fixed_t dy_unaccel)
{
    (void)pointer; (void)utime_hi; (void)utime_lo; (void)dx; (void)dy;
    struct edge_capture *ec = data;
    if (!ec || !ec->motion_cb) return;
    /* Prefer unaccelerated deltas: we're forwarding raw motion to a peer
     * machine, which will apply its own pointer acceleration on the far
     * end. Using the accelerated values here would double-apply it. */
    double ddx = wl_fixed_to_double(dx_unaccel);
    double ddy = wl_fixed_to_double(dy_unaccel);
    ec->motion_cb(ddx, ddy, ec->motion_user_data);
}

static const struct zwp_relative_pointer_v1_listener relative_pointer_listener = {
    .relative_motion = handle_relative_motion,
};

/* Re-request the lock against whatever ec->pointer/ec->surface/ec->lock_ctx
 * are currently set to. Used both by aether_edge_capture_lock_pointer() (the
 * first lock) and by handle_unlocked() below (recovering from a hiccup —
 * see its doc comment). Assumes any previous locked_pointer/relative_pointer
 * are already gone (destroyed, or never created). Defined after
 * locked_pointer_listener (below) since it references it; declared here so
 * handle_unlocked can call it. */
static bool relock(struct edge_capture *ec);

/* Drop the pointer lock and the shortcut inhibitor. Safe to call when
 * either was already destroyed (a Leave, or the lost callback). */
static void
drop_capture_objects(struct edge_capture *ec)
{
    if (!ec) return;
    if (ec->relative_pointer) {
        zwp_relative_pointer_v1_destroy(ec->relative_pointer);
        ec->relative_pointer = NULL;
    }
    if (ec->locked_pointer) {
        zwp_locked_pointer_v1_destroy(ec->locked_pointer);
        ec->locked_pointer = NULL;
    }
    if (ec->inhibitor) {
        zwp_keyboard_shortcuts_inhibitor_v1_destroy(ec->inhibitor);
        ec->inhibitor = NULL;
    }
    ec->inhibitor_active = false;
    ec->lock_active = false;
    ec->motion_cb = NULL;
    ec->motion_user_data = NULL;
    ec->lock_ctx = NULL;
}

static void
handle_locked(void *data, struct zwp_locked_pointer_v1 *locked_pointer)
{
    (void)locked_pointer;
    struct edge_capture *ec = data;
    if (!ec) return;
    ec->lock_active = true;
}

static void
handle_unlocked(void *data, struct zwp_locked_pointer_v1 *locked_pointer)
{
    (void)locked_pointer;
    struct edge_capture *ec = data;
    if (!ec) return;
    ec->lock_active = false;

    /* The old locked_pointer/relative_pointer objects are defunct once the
     * compositor unlocks them -- drop our references before re-creating. */
    if (ec->relative_pointer) {
        zwp_relative_pointer_v1_destroy(ec->relative_pointer);
        ec->relative_pointer = NULL;
    }
    if (ec->locked_pointer) {
        zwp_locked_pointer_v1_destroy(ec->locked_pointer);
        ec->locked_pointer = NULL;
    }

    /* motion_cb is only non-NULL while we're supposed to be capturing --
     * aether_edge_capture_unlock_pointer() (a real Leave) clears it before
     * this event could fire for that case, and destroying the proxy drops
     * the queued `unlocked`. A non-NULL motion_cb here means the compositor
     * dropped an ONESHOT lock we still need. Re-lock when the strip is
     * still mapped (ordinary KWin oneshot hiccup). If the strip is gone
     * or the new lock cannot be created (screen locker), give capture up
     * so the edge can arm again instead of staying "locked" with no lock. */
    if (!ec->motion_cb) return;
    if (!ec->strip_closed && ec->surface && ec->layer_surface && relock(ec))
        return;
    if (ec->lost_cb)
        ec->lost_cb(AETHER_CAPTURE_LOST_LOCK, ec->edge, ec->lost_user_data);
    /* Do not relock on a later event: capture is over until the next enter. */
    ec->motion_cb = NULL;
    ec->motion_user_data = NULL;
}

static const struct zwp_locked_pointer_v1_listener locked_pointer_listener = {
    .locked = handle_locked,
    .unlocked = handle_unlocked,
};

static bool
relock(struct edge_capture *ec)
{
    if (!ec || !ec->lock_ctx || !ec->pointer || !ec->surface) return false;
    if (!ec->lock_ctx->pointer_constraints || !ec->lock_ctx->relative_pointer_mgr) return false;

    /* zwp_pointer_constraints_v1.lifetime: ONESHOT, not PERSISTENT. KWin's
     * PERSISTENT handling was observed to repeatedly unlock/re-lock on its
     * own during ordinary sustained mouse motion -- 16 enter/leave cycles
     * in 20 seconds in one live capture, each one visible as the injected
     * pointer jumping back to its warp center -- which is what "rough"
     * pointer motion during a session actually was. ONESHOT plus our own
     * immediate relock() from handle_unlocked() above gets the same
     * resilience (a transient hiccup doesn't end capture, fixing the
     * earlier "snaps back to host desktop" bug) without the compositor's
     * own retry loop fighting the pointer. */
    ec->locked_pointer = zwp_pointer_constraints_v1_lock_pointer(
        ec->lock_ctx->pointer_constraints, ec->surface, ec->pointer, NULL,
        ZWP_POINTER_CONSTRAINTS_V1_LIFETIME_ONESHOT);
    if (!ec->locked_pointer) return false;

    ec->relative_pointer = zwp_relative_pointer_manager_v1_get_relative_pointer(
        ec->lock_ctx->relative_pointer_mgr, ec->pointer);
    if (!ec->relative_pointer) {
        zwp_locked_pointer_v1_destroy(ec->locked_pointer);
        ec->locked_pointer = NULL;
        return false;
    }

    zwp_relative_pointer_v1_add_listener(ec->relative_pointer,
        &relative_pointer_listener, ec);
    zwp_locked_pointer_v1_add_listener(ec->locked_pointer,
        &locked_pointer_listener, ec);

    wl_display_flush(ec->lock_ctx->display);
    return true;
}

/**
 * aether_edge_capture_lock_pointer — lock the real cursor at its current
 * position and start receiving relative motion deltas instead.
 *
 * Requires both zwp_pointer_constraints_v1 and zwp_relative_pointer_manager_v1
 * to be bound (probe with aether_wayland_has_pointer_constraints() /
 * aether_wayland_has_relative_pointer() first), and an active
 * ec->pointer/ec->surface from a prior aether_edge_capture_start() call.
 */
bool
aether_edge_capture_lock_pointer(struct edge_capture *ec, AetherWaylandCtx *ctx,
    aether_relative_motion_callback motion_cb, void *user_data)
{
    if (!ec || !ctx || !motion_cb) return false;
    if (!ec->pointer || !ec->surface) return false;
    if (!ctx->pointer_constraints || !ctx->relative_pointer_mgr) return false;
    if (ec->locked_pointer) return true; /* already locked */

    ec->lock_ctx = ctx;
    ec->motion_cb = motion_cb;
    ec->motion_user_data = user_data;

    if (!relock(ec)) {
        ec->motion_cb = NULL;
        ec->motion_user_data = NULL;
        return false;
    }
    return true;
}

void
aether_edge_capture_unlock_pointer(struct edge_capture *ec)
{
    if (!ec) return;
    if (ec->relative_pointer) {
        zwp_relative_pointer_v1_destroy(ec->relative_pointer);
        ec->relative_pointer = NULL;
    }
    if (ec->locked_pointer) {
        zwp_locked_pointer_v1_destroy(ec->locked_pointer);
        ec->locked_pointer = NULL;
    }
    ec->motion_cb = NULL;
    ec->motion_user_data = NULL;
    ec->lock_active = false;
}

bool
aether_edge_capture_enter_fraction(const struct edge_capture *ec, double *out)
{
    if (!ec || !out) return false;
    bool vertical = (ec->edge == AETHER_EDGE_LEFT || ec->edge == AETHER_EDGE_RIGHT);
    double span = vertical ? (double)ec->surf_h : (double)ec->surf_w;
    double pos = vertical ? ec->enter_sy : ec->enter_sx;
    if (span <= 1.0) return false;
    double f = pos / span;
    if (f < 0.0) f = 0.0;
    if (f > 1.0) f = 1.0;
    *out = f;
    return true;
}

void
aether_edge_capture_release_at(struct edge_capture *ec, AetherWaylandCtx *ctx, double along_frac)
{
    if (!ec) return;
    if (ec->locked_pointer && ec->surface && ec->surf_w > 0 && ec->surf_h > 0) {
        if (along_frac < 0.0) along_frac = 0.0;
        if (along_frac > 1.0) along_frac = 1.0;
        bool vertical = (ec->edge == AETHER_EDGE_LEFT || ec->edge == AETHER_EDGE_RIGHT);
        double x = vertical ? ec->surf_w / 2.0 : along_frac * ec->surf_w;
        double y = vertical ? along_frac * ec->surf_h : ec->surf_h / 2.0;
        /* The hint is double-buffered: it takes effect when the lock is
         * released, after this commit. */
        zwp_locked_pointer_v1_set_cursor_position_hint(ec->locked_pointer,
            wl_fixed_from_double(x), wl_fixed_from_double(y));
        wl_surface_commit(ec->surface);
    }
    aether_edge_capture_unlock_pointer(ec);
    if (ctx && ctx->display) wl_display_flush(ctx->display);
}

bool
aether_edge_capture_is_locked(const struct edge_capture *ec)
{
    return ec && ec->lock_active;
}

bool
aether_edge_capture_has_keyboard_focus(const struct edge_capture *ec)
{
    return ec && ec->kbd_focus;
}

static void
handle_inhibitor_active(void *data, struct zwp_keyboard_shortcuts_inhibitor_v1 *inhibitor)
{
    (void)inhibitor;
    struct edge_capture *ec = data;
    if (!ec) return;
    ec->inhibitor_active = true;
}

static void
handle_inhibitor_inactive(void *data, struct zwp_keyboard_shortcuts_inhibitor_v1 *inhibitor)
{
    struct edge_capture *ec = data;
    if (!ec || inhibitor != ec->inhibitor) return;
    /* KWin sends `inactive` as soon as the inhibitor is created, then
     * `active` once this surface is allowed to take shortcuts. Only an
     * active→inactive edge while the pointer is still captured is the
     * compositor taking control back (the screen locker does this). */
    bool was_active = ec->inhibitor_active;
    ec->inhibitor_active = false;
    if (!was_active || !ec->motion_cb || !ec->lost_cb) return;
    ec->lost_cb(AETHER_CAPTURE_LOST_INHIBITOR, ec->edge, ec->lost_user_data);
    ec->motion_cb = NULL;
    ec->motion_user_data = NULL;
}

static const struct zwp_keyboard_shortcuts_inhibitor_v1_listener inhibitor_listener = {
    .active = handle_inhibitor_active,
    .inactive = handle_inhibitor_inactive,
};

int
aether_edge_capture_set_shortcuts_inhibited(struct edge_capture *ec,
    AetherWaylandCtx *ctx, bool inhibited)
{
    if (!ec) return 0;

    if (!inhibited) {
        if (!ec->inhibitor) return 0;
        zwp_keyboard_shortcuts_inhibitor_v1_destroy(ec->inhibitor);
        ec->inhibitor = NULL;
        ec->inhibitor_active = false;
        if (ctx && ctx->display) wl_display_flush(ctx->display);
        return 2;
    }

    if (ec->inhibitor) return 0;
    if (!ctx || !ctx->shortcuts_inhibit_mgr || !ctx->seat || !ec->surface) return -1;

    ec->inhibitor = zwp_keyboard_shortcuts_inhibit_manager_v1_inhibit_shortcuts(
        ctx->shortcuts_inhibit_mgr, ec->surface, ctx->seat);
    if (!ec->inhibitor) return -1;
    ec->inhibitor_active = false;

    zwp_keyboard_shortcuts_inhibitor_v1_add_listener(
        ec->inhibitor, &inhibitor_listener, ec);
    if (ctx->display) wl_display_flush(ctx->display);
    return 1;
}

/* ——————————————————————————————————————————————————————— */
/* End of edge_capture.c */