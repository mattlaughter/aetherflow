/**
 * @file connection.c
 * @brief Basic Wayland connection + registry binding for the AetherWayland driver.
 */

#include "aether_wayland.h"
#include <wayland-client.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <poll.h>

#include "protocol-vp-client.h"
#include "protocol-vk-client.h"
#include "protocol-ls-client.h"
#include "protocol-pc-client.h"
#include "protocol-dc-client.h"
#include "protocol-edc-client.h"
#include "protocol-rp-client.h"
#include "protocol-xo-client.h"
#include "protocol-ksi-client.h"

/* ——————————————————————————————————————————————————————— */
/* Monitor tracking (wl_output + zxdg_output_v1)                              */
/*
 * One entry per wl_output global. Geometry arrives asynchronously via
 * Wayland events (wl_output.geometry/mode/done, then
 * zxdg_output_v1.logical_position/logical_size/name/done once xdg-output
 * is bound for it) -- populated across the two roundtrips performed in
 * aether_wayland_connect() below, not synchronously at bind time.
 */
struct AetherOutputEntry {
    uint32_t global_name;         /* wl_registry name -- stable id for this output */
    struct wl_output *output;
    struct zxdg_output_v1 *xdg_output;

    /* Raw wl_output geometry (physical pixels; fallback only). */
    int32_t raw_x, raw_y;
    int32_t raw_width, raw_height; /* from the most recent wl_output.mode */

    /* Logical (scale-adjusted) geometry from zxdg_output_v1 -- preferred. */
    int32_t logical_x, logical_y;
    int32_t logical_width, logical_height;
    bool have_logical;

    char name[64];

    /* Back-pointer so geometry events can bump ctx->output_epoch. */
    AetherWaylandCtx *ctx;
};

uint32_t
aether_wayland_output_epoch_next(uint32_t epoch, bool global_add_or_remove,
    bool value_changed)
{
    /* Same 3840x2160 on a new global is still a layout change. A repeated
     * geometry event for an output we already track is not. */
    if (global_add_or_remove || value_changed)
        return epoch + 1;
    return epoch;
}

static void
bump_output_epoch(struct AetherOutputEntry *entry)
{
    if (entry && entry->ctx) {
        entry->ctx->output_epoch = aether_wayland_output_epoch_next(
            entry->ctx->output_epoch, false, true);
    }
}

#define AETHER_OUTPUT_INITIAL_CAPACITY 4

static struct AetherOutputEntry *
output_entry_new(AetherWaylandCtx *ctx)
{
    if (ctx->output_count >= ctx->output_capacity) {
        int new_cap = ctx->output_capacity ? ctx->output_capacity * 2
                                            : AETHER_OUTPUT_INITIAL_CAPACITY;
        struct AetherOutputEntry **grown =
            realloc(ctx->outputs, (size_t)new_cap * sizeof(*grown));
        if (!grown) return NULL;
        ctx->outputs = grown;
        ctx->output_capacity = new_cap;
    }
    struct AetherOutputEntry *entry = calloc(1, sizeof(*entry));
    if (!entry) return NULL;
    entry->ctx = ctx;
    ctx->outputs[ctx->output_count++] = entry;
    return entry;
}

static void
handle_output_geometry(void *data, struct wl_output *wl_output,
    int32_t x, int32_t y, int32_t phys_w, int32_t phys_h, int32_t subpixel,
    const char *make, const char *model, int32_t transform)
{
    (void)wl_output; (void)phys_w; (void)phys_h; (void)subpixel;
    (void)make; (void)model; (void)transform;
    struct AetherOutputEntry *entry = data;
    if (entry->raw_x == x && entry->raw_y == y) return;
    entry->raw_x = x;
    entry->raw_y = y;
    bump_output_epoch(entry);
}

static void
handle_output_mode(void *data, struct wl_output *wl_output,
    uint32_t flags, int32_t width, int32_t height, int32_t refresh)
{
    (void)wl_output; (void)refresh;
    struct AetherOutputEntry *entry = data;
    if (flags & WL_OUTPUT_MODE_CURRENT) {
        if (entry->raw_width == width && entry->raw_height == height) return;
        entry->raw_width = width;
        entry->raw_height = height;
        bump_output_epoch(entry);
    }
}

static void
handle_output_done(void *data, struct wl_output *wl_output)
{ (void)data; (void)wl_output; }

static void
handle_output_scale(void *data, struct wl_output *wl_output, int32_t factor)
{ (void)data; (void)wl_output; (void)factor; }

static const struct wl_output_listener output_listener = {
    .geometry = handle_output_geometry,
    .mode = handle_output_mode,
    .done = handle_output_done,
    .scale = handle_output_scale,
};

static void
handle_xdg_output_logical_position(void *data, struct zxdg_output_v1 *xo,
    int32_t x, int32_t y)
{
    (void)xo;
    struct AetherOutputEntry *entry = data;
    bool changed = entry->logical_x != x || entry->logical_y != y || !entry->have_logical;
    entry->logical_x = x;
    entry->logical_y = y;
    entry->have_logical = true;
    if (changed) bump_output_epoch(entry);
}

static void
handle_xdg_output_logical_size(void *data, struct zxdg_output_v1 *xo,
    int32_t width, int32_t height)
{
    (void)xo;
    struct AetherOutputEntry *entry = data;
    bool changed = entry->logical_width != width || entry->logical_height != height
        || !entry->have_logical;
    entry->logical_width = width;
    entry->logical_height = height;
    entry->have_logical = true;
    if (changed) bump_output_epoch(entry);
}

static void
handle_xdg_output_done(void *data, struct zxdg_output_v1 *xo)
{ (void)data; (void)xo; }

static void
handle_xdg_output_name(void *data, struct zxdg_output_v1 *xo, const char *name)
{
    (void)xo;
    struct AetherOutputEntry *entry = data;
    if (!name) return;
    char buf[sizeof(entry->name)];
    snprintf(buf, sizeof(buf), "%s", name);
    if (strcmp(entry->name, buf) == 0) return;
    memcpy(entry->name, buf, sizeof(buf));
    bump_output_epoch(entry);
}

static void
handle_xdg_output_description(void *data, struct zxdg_output_v1 *xo, const char *description)
{ (void)data; (void)xo; (void)description; }

static const struct zxdg_output_v1_listener xdg_output_listener;

/* Request logical geometry for one output, once. No-op until the xdg
 * output manager is bound (connect()'s second pass catches those). */
static void
attach_xdg_output(struct AetherWaylandCtx *ctx, struct AetherOutputEntry *entry)
{
    if (!ctx->xdg_output_mgr || entry->xdg_output) return;
    entry->xdg_output = zxdg_output_manager_v1_get_xdg_output(
        ctx->xdg_output_mgr, entry->output);
    if (entry->xdg_output) {
        zxdg_output_v1_add_listener(entry->xdg_output, &xdg_output_listener, entry);
    }
}

static const struct zxdg_output_v1_listener xdg_output_listener = {
    .logical_position = handle_xdg_output_logical_position,
    .logical_size = handle_xdg_output_logical_size,
    .done = handle_xdg_output_done,
    .name = handle_xdg_output_name,
    .description = handle_xdg_output_description,
};


static void registry_global(void *data, struct wl_registry *registry,
                            uint32_t name, const char *interface, uint32_t version)
{
    struct AetherWaylandCtx *ctx = data;

    if (strcmp(interface, "wl_seat") == 0) {
        ctx->seat = wl_registry_bind(registry, name, &wl_seat_interface, 1);
    } else if (strcmp(interface, "wl_compositor") == 0) {
        ctx->compositor = wl_registry_bind(registry, name, &wl_compositor_interface, 4);
    } else if (strcmp(interface, "wl_shm") == 0) {
        ctx->shm = wl_registry_bind(registry, name, &wl_shm_interface, 1);
    } else if (strcmp(interface, "zwlr_virtual_pointer_manager_v1") == 0) {
        ctx->virtual_pointer_mgr = wl_registry_bind(registry, name,
            &zwlr_virtual_pointer_manager_v1_interface, 1);
    } else if (strcmp(interface, "zwp_virtual_keyboard_manager_v1") == 0) {
        ctx->virtual_keyboard_mgr = wl_registry_bind(registry, name,
            &zwp_virtual_keyboard_manager_v1_interface, 1);
    } else if (strcmp(interface, "zwlr_layer_shell_v1") == 0 && version >= 1) {
        ctx->layer_shell = wl_registry_bind(registry, name,
            &zwlr_layer_shell_v1_interface, 1);
    } else if (strcmp(interface, "zwp_pointer_constraints_v1") == 0 && version >= 1) {
        ctx->pointer_constraints = wl_registry_bind(registry, name,
            &zwp_pointer_constraints_v1_interface, 1);
    } else if (strcmp(interface, "zwlr_data_control_manager_v1") == 0 && version >= 1) {
        ctx->data_control_mgr = wl_registry_bind(registry, name,
            &zwlr_data_control_manager_v1_interface, 1);
    } else if (strcmp(interface, "ext_data_control_manager_v1") == 0 && version >= 1) {
        ctx->ext_data_control_mgr = wl_registry_bind(registry, name,
            &ext_data_control_manager_v1_interface, 1);
    } else if (strcmp(interface, "zwp_relative_pointer_manager_v1") == 0 && version >= 1) {
        ctx->relative_pointer_mgr = wl_registry_bind(registry, name,
            &zwp_relative_pointer_manager_v1_interface, 1);
    } else if (strcmp(interface, "zxdg_output_manager_v1") == 0 && version >= 1) {
        uint32_t bind_version = version < 3 ? version : 3;
        ctx->xdg_output_mgr = wl_registry_bind(registry, name,
            &zxdg_output_manager_v1_interface, bind_version);
    } else if (strcmp(interface, "zwp_keyboard_shortcuts_inhibit_manager_v1") == 0 && version >= 1) {
        ctx->shortcuts_inhibit_mgr = wl_registry_bind(registry, name,
            &zwp_keyboard_shortcuts_inhibit_manager_v1_interface, 1);
    } else if (strcmp(interface, "wl_output") == 0) {
        /* Bind at min(advertised, 3) -- version 2 adds wl_output.done,
         * version 3 doesn't change this listener's shape but is the
         * highest we've validated against. */
        uint32_t bind_version = version < 3 ? version : 3;
        struct wl_output *output = wl_registry_bind(registry, name,
            &wl_output_interface, bind_version);
        struct AetherOutputEntry *entry = output_entry_new(ctx);
        if (entry) {
            entry->global_name = name;
            entry->output = output;
            wl_output_add_listener(output, &output_listener, entry);
            /* A monitor plugged in after connect() needs its logical
             * geometry too; aether_wayland_connect()'s second pass only
             * covers outputs that existed at startup. */
            attach_xdg_output(ctx, entry);
            /* Always, even when the mode matches the output that just
             * left. Geometry events below will not bump if 3840x2160 and
             * the origin are unchanged from the stored values. */
            ctx->output_epoch = aether_wayland_output_epoch_next(
                ctx->output_epoch, true, false);
        }
    }
}

/* libwayland aborts the process if this slot is NULL. A screen going
 * away (or a brief "no outputs" flicker) sends opcode 1. Drop our
 * copy of that output and keep dispatching. */
static void registry_global_remove(void *data, struct wl_registry *registry,
                                   uint32_t name)
{
    (void)registry;
    struct AetherWaylandCtx *ctx = data;
    if (!ctx || !ctx->outputs)
        return;
    for (int i = 0; i < ctx->output_count; i++) {
        struct AetherOutputEntry *entry = ctx->outputs[i];
        if (entry->global_name != name)
            continue;
        ctx->output_epoch = aether_wayland_output_epoch_next(
            ctx->output_epoch, true, false);
        if (entry->xdg_output)
            zxdg_output_v1_destroy(entry->xdg_output);
        if (entry->output)
            wl_output_destroy(entry->output);
        free(entry);
        int remain = ctx->output_count - i - 1;
        if (remain > 0) {
            memmove(&ctx->outputs[i], &ctx->outputs[i + 1],
                (size_t)remain * sizeof(ctx->outputs[0]));
        }
        ctx->output_count--;
        return;
    }
}

static const struct wl_registry_listener registry_listener = {
    .global = registry_global,
    .global_remove = registry_global_remove,
};

AetherWaylandCtx* aether_wayland_connect(void)
{
    AetherWaylandCtx *ctx = calloc(1, sizeof(*ctx));
    if (!ctx) return NULL;

    ctx->display = wl_display_connect(NULL);
    if (!ctx->display) {
        free(ctx);
        return NULL;
    }

    ctx->registry = wl_display_get_registry(ctx->display);
    wl_registry_add_listener(ctx->registry, &registry_listener, ctx);
    /* First roundtrip: enumerate every global (including every wl_output
     * and, if present, zxdg_output_manager_v1) and let each wl_output's
     * own listener populate raw geometry/mode. */
    wl_display_roundtrip(ctx->display);

    /* Second pass: now that we know whether zxdg_output_manager_v1 was
     * announced, bind zxdg_output_v1 for every output we've already
     * collected and request its logical geometry. Must happen after the
     * first roundtrip -- the manager global might be announced anywhere
     * in the registry stream, including after some wl_outputs. */
    if (ctx->xdg_output_mgr) {
        for (int i = 0; i < ctx->output_count; i++) {
            attach_xdg_output(ctx, ctx->outputs[i]);
        }
        /* Second roundtrip: receive logical_position/logical_size/name/done
         * for every xdg_output we just requested. */
        wl_display_roundtrip(ctx->display);
    }

    return ctx;
}

void aether_wayland_disconnect(AetherWaylandCtx *ctx)
{
    if (!ctx) return;
    for (int i = 0; i < ctx->output_count; i++) {
        struct AetherOutputEntry *entry = ctx->outputs[i];
        if (entry->xdg_output) zxdg_output_v1_destroy(entry->xdg_output);
        if (entry->output) wl_output_destroy(entry->output);
        free(entry);
    }
    free(ctx->outputs);
    if (ctx->display) wl_display_flush(ctx->display);
    if (ctx->registry) wl_registry_destroy(ctx->registry);
    if (ctx->display) wl_display_disconnect(ctx->display);
    free(ctx);
}

bool aether_wayland_has_virtual_pointer(const AetherWaylandCtx *ctx)
{
    return ctx && ctx->virtual_pointer_mgr != NULL;
}

bool aether_wayland_has_virtual_keyboard(const AetherWaylandCtx *ctx)
{
    return ctx && ctx->virtual_keyboard_mgr != NULL;
}

bool aether_wayland_has_layer_shell(const AetherWaylandCtx *ctx)
{
    return ctx && ctx->layer_shell != NULL;
}

bool aether_wayland_has_pointer_constraints(const AetherWaylandCtx *ctx)
{
    return ctx && ctx->pointer_constraints != NULL;
}

bool aether_wayland_has_data_control(const AetherWaylandCtx *ctx)
{
    return ctx && (ctx->data_control_mgr != NULL || ctx->ext_data_control_mgr != NULL);
}

bool aether_wayland_has_ext_data_control(const AetherWaylandCtx *ctx)
{
    return ctx && ctx->ext_data_control_mgr != NULL;
}

bool aether_wayland_has_relative_pointer(const AetherWaylandCtx *ctx)
{
    return ctx && ctx->relative_pointer_mgr != NULL;
}

bool aether_wayland_has_xdg_output(const AetherWaylandCtx *ctx)
{
    return ctx && ctx->xdg_output_mgr != NULL;
}

bool aether_wayland_has_keyboard_shortcuts_inhibit(const AetherWaylandCtx *ctx)
{
    return ctx && ctx->shortcuts_inhibit_mgr != NULL;
}

int aether_wayland_get_monitors(const AetherWaylandCtx *ctx,
    struct AetherMonitorInfo *out, int max_monitors)
{
    if (!ctx) return -1;
    if (!out || max_monitors <= 0) return 0;

    int written = 0;
    for (int i = 0; i < ctx->output_count && written < max_monitors; i++) {
        const struct AetherOutputEntry *entry = ctx->outputs[i];
        struct AetherMonitorInfo *info = &out[written];

        info->id = entry->global_name;
        /* snprintf always NUL-terminates and truncates safely -- avoids
         * both GCC's stringop-truncation warning on strncpy() (when
         * source and dest are the same size) and memccpy()'s missing
         * declaration without _GNU_SOURCE. */
        snprintf(info->name, sizeof(info->name), "%s", entry->name);

        if (entry->have_logical) {
            info->x = entry->logical_x;
            info->y = entry->logical_y;
            info->width = entry->logical_width;
            info->height = entry->logical_height;
        } else {
            /* xdg-output unavailable or its done event hasn't landed --
             * fall back to raw wl_output geometry. Correct at 100% scale,
             * may misreport size under fractional scaling. */
            info->x = entry->raw_x;
            info->y = entry->raw_y;
            info->width = entry->raw_width;
            info->height = entry->raw_height;
        }

        info->is_primary = (written == 0);
        written++;
    }

    return written;
}

int aether_wayland_dispatch(AetherWaylandCtx *ctx)
{
    if (!ctx || !ctx->display) return -1;
    return wl_display_dispatch(ctx->display);
}

int aether_wayland_dispatch_timeout(AetherWaylandCtx *ctx, int timeout_ms)
{
    if (!ctx || !ctx->display) return -1;

    /* Flush any outgoing requests before waiting so we don't deadlock
     * waiting on a reply we never sent. */
    while (wl_display_prepare_read(ctx->display) != 0) {
        if (wl_display_dispatch_pending(ctx->display) < 0) return -1;
    }
    wl_display_flush(ctx->display);

    struct pollfd pfd = {
        .fd = wl_display_get_fd(ctx->display),
        .events = POLLIN,
    };
    int ret = poll(&pfd, 1, timeout_ms);
    if (ret <= 0) {
        wl_display_cancel_read(ctx->display);
        return ret; /* 0 = timeout, <0 = poll error */
    }

    if (wl_display_read_events(ctx->display) < 0) return -1;
    return wl_display_dispatch_pending(ctx->display);
}

struct wl_output *
aether_wayland_output_by_id(const AetherWaylandCtx *ctx, uint32_t id)
{
    if (!ctx || id == 0) return NULL;
    for (int i = 0; i < ctx->output_count; i++) {
        if (ctx->outputs[i]->global_name == id) return ctx->outputs[i]->output;
    }
    return NULL;
}

uint32_t
aether_wayland_output_epoch(const AetherWaylandCtx *ctx)
{
    return ctx ? ctx->output_epoch : 0;
}
