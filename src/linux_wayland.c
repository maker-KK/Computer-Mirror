// Computer Mirror v2.0 — Native Ubuntu/Linux Wayland Host Backend
// (XDG Desktop Portal RemoteDesktop + ScreenCast + PipeWire).
//
// Enables screen capture AND mouse/keyboard injection on GNOME/KDE Wayland sessions
// without root privileges. Compiled when libpipewire-0.3 and dbus-1 are present.
//
// Licensed under either of Apache License 2.0 or MIT license at your option.

#ifdef CM_HAVE_WAYLAND_PORTAL

#include <dbus/dbus.h>
#include <pipewire/pipewire.h>
#include <spa/param/video/format-utils.h>
#include <spa/debug/types.h>

#include <pthread.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

typedef struct CmWaylandPortal {
    DBusConnection *bus;
    char session_handle[256];
    uint32_t pw_node_id;
    int pw_fd;
    struct pw_thread_loop *pw_loop;
    struct pw_context *pw_ctx;
    struct pw_core *pw_core;
    struct pw_stream *pw_stream;
    struct spa_hook stream_listener;

    pthread_mutex_t frame_lock;
    uint8_t *bgra;
    size_t bgra_cap;
    uint32_t width;
    uint32_t height;
    uint32_t stride;
    uint64_t frame_seq;
    bool active;
} CmWaylandPortal;

static void cm_wl_make_token(char *buf, size_t cap, const char *prefix) {
    static unsigned counter = 0;
    snprintf(buf, cap, "cm2_%s_%d_%u", prefix, (int)getpid(), ++counter);
}

static void cm_wl_sender_path(DBusConnection *bus, char *out, size_t cap) {
    const char *uniq = dbus_bus_get_unique_name(bus);
    if (!uniq) {
        snprintf(out, cap, "cm2");
        return;
    }
    size_t j = 0;
    for (size_t i = 0; uniq[i] && j + 1 < cap; i++) {
        if (uniq[i] == ':') continue;
        out[j++] = (uniq[i] == '.') ? '_' : uniq[i];
    }
    out[j] = '\0';
}

// Subscribe BEFORE invoking a portal method so the Response signal can never race ahead.
static bool cm_wl_subscribe_response(
    DBusConnection *bus,
    const char *req_path,
    char *rule_out,
    size_t rule_cap
) {
    snprintf(
        rule_out, rule_cap,
        "type='signal',interface='org.freedesktop.portal.Request',member='Response',path='%s'",
        req_path);
    DBusError err;
    dbus_error_init(&err);
    dbus_bus_add_match(bus, rule_out, &err);
    dbus_connection_flush(bus);
    if (dbus_error_is_set(&err)) {
        dbus_error_free(&err);
        rule_out[0] = '\0';
        return false;
    }
    return true;
}

static void cm_wl_unsubscribe_response(DBusConnection *bus, const char *rule) {
    if (bus && rule && rule[0] != '\0') {
        dbus_bus_remove_match(bus, rule, NULL);
        dbus_connection_flush(bus);
    }
}

// Wait up to timeout_ms for org.freedesktop.portal.Request::Response on an already-subscribed req_path.
static bool cm_wl_wait_response(
    DBusConnection *bus,
    const char *req_path,
    const char *rule,
    int timeout_ms,
    DBusMessage **out_msg
) {
    int elapsed = 0;
    bool ok = false;
    while (elapsed < timeout_ms) {
        dbus_connection_read_write(bus, 100);
        elapsed += 100;
        DBusMessage *msg = NULL;
        while ((msg = dbus_connection_pop_message(bus)) != NULL) {
            if (dbus_message_is_signal(msg, "org.freedesktop.portal.Request", "Response")
                && dbus_message_get_path(msg)
                && strcmp(dbus_message_get_path(msg), req_path) == 0) {
                uint32_t code = 1;
                DBusMessageIter it;
                if (dbus_message_iter_init(msg, &it)
                    && dbus_message_iter_get_arg_type(&it) == DBUS_TYPE_UINT32) {
                    dbus_message_iter_get_basic(&it, &code);
                }
                if (code == 0) {
                    if (out_msg) *out_msg = msg;
                    else dbus_message_unref(msg);
                    ok = true;
                } else {
                    dbus_message_unref(msg);
                }
                goto done;
            }
            dbus_message_unref(msg);
        }
    }
done:
    cm_wl_unsubscribe_response(bus, rule);
    return ok;
}

static void cm_wl_close_session(DBusConnection *bus, const char *session_handle) {
    if (!bus || !session_handle || session_handle[0] == '\0') return;
    DBusMessage *m = dbus_message_new_method_call(
        "org.freedesktop.portal.Desktop",
        session_handle,
        "org.freedesktop.portal.Session",
        "Close");
    if (!m) return;
    dbus_message_set_no_reply(m, TRUE);
    dbus_connection_send(bus, m, NULL);
    dbus_connection_flush(bus);
    dbus_message_unref(m);
}

static void cm_wl_append_dict_str(DBusMessageIter *dict, const char *key, const char *val) {
    DBusMessageIter entry, var;
    dbus_message_iter_open_container(dict, DBUS_TYPE_DICT_ENTRY, NULL, &entry);
    dbus_message_iter_append_basic(&entry, DBUS_TYPE_STRING, &key);
    dbus_message_iter_open_container(&entry, DBUS_TYPE_VARIANT, "s", &var);
    dbus_message_iter_append_basic(&var, DBUS_TYPE_STRING, &val);
    dbus_message_iter_close_container(&entry, &var);
    dbus_message_iter_close_container(dict, &entry);
}

static void cm_wl_append_dict_u32(DBusMessageIter *dict, const char *key, uint32_t val) {
    DBusMessageIter entry, var;
    dbus_message_iter_open_container(dict, DBUS_TYPE_DICT_ENTRY, NULL, &entry);
    dbus_message_iter_append_basic(&entry, DBUS_TYPE_STRING, &key);
    dbus_message_iter_open_container(&entry, DBUS_TYPE_VARIANT, "u", &var);
    dbus_message_iter_append_basic(&var, DBUS_TYPE_UINT32, &val);
    dbus_message_iter_close_container(&entry, &var);
    dbus_message_iter_close_container(dict, &entry);
}

static void on_pw_param_changed(void *userdata, uint32_t id, const struct spa_pod *param) {
    CmWaylandPortal *wl = (CmWaylandPortal *)userdata;
    if (!wl || !param || id != SPA_PARAM_Format) return;
    struct spa_video_info_raw info;
    memset(&info, 0, sizeof(info));
    if (spa_format_video_raw_parse(param, &info) < 0) return;
    if (info.size.width == 0 || info.size.height == 0
        || info.size.width > 16384 || info.size.height > 16384) {
        return;
    }
    pthread_mutex_lock(&wl->frame_lock);
    wl->width = info.size.width;
    wl->height = info.size.height;
    wl->stride = wl->width * 4;
    pthread_mutex_unlock(&wl->frame_lock);
}

static void on_pw_process(void *userdata) {
    CmWaylandPortal *wl = (CmWaylandPortal *)userdata;
    if (!wl || !wl->pw_stream) return;
    struct pw_buffer *b = pw_stream_dequeue_buffer(wl->pw_stream);
    if (!b) return;
    struct spa_buffer *buf = b->buffer;
    if (buf && buf->n_datas > 0 && buf->datas[0].data && buf->datas[0].chunk
        && buf->datas[0].chunk->size > 0 && buf->datas[0].chunk->stride >= 0) {
        size_t chunk_off = (size_t)buf->datas[0].chunk->offset;
        size_t chunk_size = (size_t)buf->datas[0].chunk->size;
        size_t maxsz = (size_t)buf->datas[0].maxsize;
        pthread_mutex_lock(&wl->frame_lock);
        uint32_t w = wl->width;
        uint32_t h = wl->height;
        if (w > 0 && h > 0 && w <= 16384 && h <= 16384) {
            size_t row_bytes = (size_t)w * 4;
            size_t src_stride = (size_t)buf->datas[0].chunk->stride;
            if (src_stride < row_bytes) src_stride = row_bytes;
            size_t need = row_bytes * (size_t)h;
            size_t src_bytes = src_stride * (size_t)h;
            if (chunk_size >= src_bytes && chunk_off <= maxsz && src_bytes <= maxsz - chunk_off) {
                if (!wl->bgra || wl->bgra_cap < need) {
                    uint8_t *nb = (uint8_t *)malloc(need);
                    if (nb) {
                        free(wl->bgra);
                        wl->bgra = nb;
                        wl->bgra_cap = need;
                    }
                }
                if (wl->bgra && wl->bgra_cap >= need) {
                    const uint8_t *src = (const uint8_t *)buf->datas[0].data + chunk_off;
                    for (uint32_t y = 0; y < h; y++) {
                        memcpy(wl->bgra + (size_t)y * row_bytes, src + (size_t)y * src_stride, row_bytes);
                    }
                    wl->stride = (uint32_t)row_bytes;
                    wl->frame_seq++;
                }
            }
        }
        pthread_mutex_unlock(&wl->frame_lock);
    }
    pw_stream_queue_buffer(wl->pw_stream, b);
}

static const struct pw_stream_events g_pw_stream_events = {
    PW_VERSION_STREAM_EVENTS,
    .param_changed = on_pw_param_changed,
    .process = on_pw_process,
};

CmWaylandPortal *cm_wayland_portal_open(char *err_buf, size_t err_cap) {
    dbus_threads_init_default();

    DBusError err;
    dbus_error_init(&err);
    DBusConnection *bus = dbus_bus_get(DBUS_BUS_SESSION, &err);
    if (!bus || dbus_error_is_set(&err)) {
        snprintf(err_buf, err_cap, "D-Bus session bus unavailable: %s", err.message ? err.message : "unknown");
        dbus_error_free(&err);
        if (bus) dbus_connection_unref(bus);
        return NULL;
    }

    CmWaylandPortal *wl = (CmWaylandPortal *)calloc(1, sizeof(CmWaylandPortal));
    if (!wl) {
        dbus_connection_unref(bus);
        return NULL;
    }
    wl->bus = bus;
    wl->pw_fd = -1;
    pthread_mutex_init(&wl->frame_lock, NULL);

    char sender[128], tok[64], sess_tok[64], req_path[384], match_rule[512];
    cm_wl_sender_path(bus, sender, sizeof(sender));

    // 1. RemoteDesktop.CreateSession
    cm_wl_make_token(tok, sizeof(tok), "cs");
    cm_wl_make_token(sess_tok, sizeof(sess_tok), "sess");
    snprintf(req_path, sizeof(req_path), "/org/freedesktop/portal/desktop/request/%s/%s", sender, tok);
    {
        if (!cm_wl_subscribe_response(bus, req_path, match_rule, sizeof(match_rule))) {
            snprintf(err_buf, err_cap, "Failed to subscribe to CreateSession response");
            goto fail;
        }
        DBusMessage *m = dbus_message_new_method_call(
            "org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop",
            "org.freedesktop.portal.RemoteDesktop", "CreateSession");
        if (!m) {
            cm_wl_unsubscribe_response(bus, match_rule);
            snprintf(err_buf, err_cap, "OOM creating CreateSession message");
            goto fail;
        }
        DBusMessageIter it, dict;
        dbus_message_iter_init_append(m, &it);
        dbus_message_iter_open_container(&it, DBUS_TYPE_ARRAY, "{sv}", &dict);
        cm_wl_append_dict_str(&dict, "handle_token", tok);
        cm_wl_append_dict_str(&dict, "session_handle_token", sess_tok);
        dbus_message_iter_close_container(&it, &dict);

        DBusMessage *reply = dbus_connection_send_with_reply_and_block(bus, m, 5000, &err);
        dbus_message_unref(m);
        if (!reply) {
            cm_wl_unsubscribe_response(bus, match_rule);
            snprintf(err_buf, err_cap, "RemoteDesktop portal CreateSession failed: %s", err.message ? err.message : "err");
            dbus_error_free(&err);
            goto fail;
        }
        dbus_message_unref(reply);

        DBusMessage *resp = NULL;
        if (!cm_wl_wait_response(bus, req_path, match_rule, 10000, &resp)) {
            snprintf(err_buf, err_cap, "RemoteDesktop portal CreateSession timed out or rejected");
            goto fail;
        }
        // Extract session_handle string from a{sv}
        DBusMessageIter rit, aiter;
        dbus_message_iter_init(resp, &rit);
        dbus_message_iter_next(&rit); // skip response code u32
        if (dbus_message_iter_get_arg_type(&rit) == DBUS_TYPE_ARRAY) {
            dbus_message_iter_recurse(&rit, &aiter);
            while (dbus_message_iter_get_arg_type(&aiter) == DBUS_TYPE_DICT_ENTRY) {
                DBusMessageIter eiter, viter;
                const char *k = NULL;
                dbus_message_iter_recurse(&aiter, &eiter);
                dbus_message_iter_get_basic(&eiter, &k);
                dbus_message_iter_next(&eiter);
                dbus_message_iter_recurse(&eiter, &viter);
                if (k && strcmp(k, "session_handle") == 0
                    && dbus_message_iter_get_arg_type(&viter) == DBUS_TYPE_STRING) {
                    const char *sh = NULL;
                    dbus_message_iter_get_basic(&viter, &sh);
                    if (sh) snprintf(wl->session_handle, sizeof(wl->session_handle), "%s", sh);
                }
                dbus_message_iter_next(&aiter);
            }
        }
        dbus_message_unref(resp);
        if (wl->session_handle[0] == '\0') {
            snprintf(wl->session_handle, sizeof(wl->session_handle),
                     "/org/freedesktop/portal/desktop/session/%s/%s", sender, sess_tok);
        }
    }

    // 2. RemoteDesktop.SelectDevices (1=keyboard | 2=pointer = 3)
    cm_wl_make_token(tok, sizeof(tok), "sd");
    snprintf(req_path, sizeof(req_path), "/org/freedesktop/portal/desktop/request/%s/%s", sender, tok);
    {
        if (!cm_wl_subscribe_response(bus, req_path, match_rule, sizeof(match_rule))) {
            snprintf(err_buf, err_cap, "Failed to subscribe to SelectDevices response");
            goto fail;
        }
        DBusMessage *m = dbus_message_new_method_call(
            "org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop",
            "org.freedesktop.portal.RemoteDesktop", "SelectDevices");
        if (!m) {
            cm_wl_unsubscribe_response(bus, match_rule);
            snprintf(err_buf, err_cap, "OOM creating SelectDevices message");
            goto fail;
        }
        const char *sh = wl->session_handle;
        DBusMessageIter it, dict;
        dbus_message_iter_init_append(m, &it);
        dbus_message_iter_append_basic(&it, DBUS_TYPE_OBJECT_PATH, &sh);
        dbus_message_iter_open_container(&it, DBUS_TYPE_ARRAY, "{sv}", &dict);
        cm_wl_append_dict_str(&dict, "handle_token", tok);
        cm_wl_append_dict_u32(&dict, "types", 3);
        dbus_message_iter_close_container(&it, &dict);
        DBusMessage *reply = dbus_connection_send_with_reply_and_block(bus, m, 5000, &err);
        dbus_message_unref(m);
        if (!reply) {
            cm_wl_unsubscribe_response(bus, match_rule);
            dbus_error_free(&err);
            snprintf(err_buf, err_cap, "SelectDevices failed");
            goto fail;
        }
        dbus_message_unref(reply);
        if (!cm_wl_wait_response(bus, req_path, match_rule, 10000, NULL)) {
            snprintf(err_buf, err_cap, "SelectDevices rejected");
            goto fail;
        }
    }

    // 3. ScreenCast.SelectSources (types=1 monitor, cursor_mode=2 embedded)
    cm_wl_make_token(tok, sizeof(tok), "ss");
    snprintf(req_path, sizeof(req_path), "/org/freedesktop/portal/desktop/request/%s/%s", sender, tok);
    {
        if (!cm_wl_subscribe_response(bus, req_path, match_rule, sizeof(match_rule))) {
            snprintf(err_buf, err_cap, "Failed to subscribe to SelectSources response");
            goto fail;
        }
        DBusMessage *m = dbus_message_new_method_call(
            "org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop",
            "org.freedesktop.portal.ScreenCast", "SelectSources");
        if (!m) {
            cm_wl_unsubscribe_response(bus, match_rule);
            snprintf(err_buf, err_cap, "OOM creating SelectSources message");
            goto fail;
        }
        const char *sh = wl->session_handle;
        DBusMessageIter it, dict;
        dbus_message_iter_init_append(m, &it);
        dbus_message_iter_append_basic(&it, DBUS_TYPE_OBJECT_PATH, &sh);
        dbus_message_iter_open_container(&it, DBUS_TYPE_ARRAY, "{sv}", &dict);
        cm_wl_append_dict_str(&dict, "handle_token", tok);
        cm_wl_append_dict_u32(&dict, "types", 1);
        cm_wl_append_dict_u32(&dict, "cursor_mode", 2);
        dbus_message_iter_close_container(&it, &dict);
        DBusMessage *reply = dbus_connection_send_with_reply_and_block(bus, m, 5000, &err);
        dbus_message_unref(m);
        if (!reply) {
            cm_wl_unsubscribe_response(bus, match_rule);
            dbus_error_free(&err);
            snprintf(err_buf, err_cap, "SelectSources failed");
            goto fail;
        }
        dbus_message_unref(reply);
        if (!cm_wl_wait_response(bus, req_path, match_rule, 10000, NULL)) {
            snprintf(err_buf, err_cap, "SelectSources rejected");
            goto fail;
        }
    }

    // 4. RemoteDesktop.Start (interactive user approval on Wayland desktop)
    cm_wl_make_token(tok, sizeof(tok), "st");
    snprintf(req_path, sizeof(req_path), "/org/freedesktop/portal/desktop/request/%s/%s", sender, tok);
    {
        if (!cm_wl_subscribe_response(bus, req_path, match_rule, sizeof(match_rule))) {
            snprintf(err_buf, err_cap, "Failed to subscribe to Portal Start response");
            goto fail;
        }
        DBusMessage *m = dbus_message_new_method_call(
            "org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop",
            "org.freedesktop.portal.RemoteDesktop", "Start");
        if (!m) {
            cm_wl_unsubscribe_response(bus, match_rule);
            snprintf(err_buf, err_cap, "OOM creating Start message");
            goto fail;
        }
        const char *sh = wl->session_handle;
        const char *parent_win = "";
        DBusMessageIter it, dict;
        dbus_message_iter_init_append(m, &it);
        dbus_message_iter_append_basic(&it, DBUS_TYPE_OBJECT_PATH, &sh);
        dbus_message_iter_append_basic(&it, DBUS_TYPE_STRING, &parent_win);
        dbus_message_iter_open_container(&it, DBUS_TYPE_ARRAY, "{sv}", &dict);
        cm_wl_append_dict_str(&dict, "handle_token", tok);
        dbus_message_iter_close_container(&it, &dict);
        DBusMessage *reply = dbus_connection_send_with_reply_and_block(bus, m, 5000, &err);
        dbus_message_unref(m);
        if (!reply) {
            cm_wl_unsubscribe_response(bus, match_rule);
            dbus_error_free(&err);
            snprintf(err_buf, err_cap, "Portal Start failed");
            goto fail;
        }
        dbus_message_unref(reply);
        DBusMessage *resp = NULL;
        if (!cm_wl_wait_response(bus, req_path, match_rule, 45000, &resp)) {
            snprintf(err_buf, err_cap, "Wayland RemoteDesktop permission denied or timed out");
            goto fail;
        }
        // Parse streams: a(ua{sv}) -> first stream's node_id
        DBusMessageIter rit, aiter;
        dbus_message_iter_init(resp, &rit);
        dbus_message_iter_next(&rit);
        if (dbus_message_iter_get_arg_type(&rit) == DBUS_TYPE_ARRAY) {
            dbus_message_iter_recurse(&rit, &aiter);
            while (dbus_message_iter_get_arg_type(&aiter) == DBUS_TYPE_DICT_ENTRY) {
                DBusMessageIter eiter, viter;
                const char *k = NULL;
                dbus_message_iter_recurse(&aiter, &eiter);
                dbus_message_iter_get_basic(&eiter, &k);
                dbus_message_iter_next(&eiter);
                dbus_message_iter_recurse(&eiter, &viter);
                if (k && strcmp(k, "streams") == 0
                    && dbus_message_iter_get_arg_type(&viter) == DBUS_TYPE_ARRAY) {
                    DBusMessageIter siter, struct_it;
                    dbus_message_iter_recurse(&viter, &siter);
                    if (dbus_message_iter_get_arg_type(&siter) == DBUS_TYPE_STRUCT) {
                        dbus_message_iter_recurse(&siter, &struct_it);
                        if (dbus_message_iter_get_arg_type(&struct_it) == DBUS_TYPE_UINT32) {
                            dbus_message_iter_get_basic(&struct_it, &wl->pw_node_id);
                        }
                    }
                }
                dbus_message_iter_next(&aiter);
            }
        }
        dbus_message_unref(resp);
        if (wl->pw_node_id == 0) {
            snprintf(err_buf, err_cap, "No PipeWire video stream node returned by Wayland portal");
            goto fail;
        }
    }

    // 5. ScreenCast.OpenPipeWireRemote -> fd
    {
        DBusMessage *m = dbus_message_new_method_call(
            "org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop",
            "org.freedesktop.portal.ScreenCast", "OpenPipeWireRemote");
        const char *sh = wl->session_handle;
        DBusMessageIter it, dict;
        dbus_message_iter_init_append(m, &it);
        dbus_message_iter_append_basic(&it, DBUS_TYPE_OBJECT_PATH, &sh);
        dbus_message_iter_open_container(&it, DBUS_TYPE_ARRAY, "{sv}", &dict);
        dbus_message_iter_close_container(&it, &dict);
        DBusMessage *reply = dbus_connection_send_with_reply_and_block(bus, m, 5000, &err);
        dbus_message_unref(m);
        if (!reply) { dbus_error_free(&err); snprintf(err_buf, err_cap, "OpenPipeWireRemote failed"); goto fail; }
        DBusMessageIter rit;
        if (dbus_message_iter_init(reply, &rit)
            && dbus_message_iter_get_arg_type(&rit) == DBUS_TYPE_UNIX_FD) {
            dbus_message_iter_get_basic(&rit, &wl->pw_fd);
        }
        dbus_message_unref(reply);
        if (wl->pw_fd < 0) {
            snprintf(err_buf, err_cap, "Invalid PipeWire fd from portal");
            goto fail;
        }
    }

    // 6. Connect PipeWire stream
    pw_init(NULL, NULL);
    wl->pw_loop = pw_thread_loop_new("cm2-pw", NULL);
    if (!wl->pw_loop) { snprintf(err_buf, err_cap, "pw_thread_loop_new failed"); goto fail; }
    wl->pw_ctx = pw_context_new(pw_thread_loop_get_loop(wl->pw_loop), NULL, 0);
    if (!wl->pw_ctx) { snprintf(err_buf, err_cap, "pw_context_new failed"); goto fail; }

    pw_thread_loop_lock(wl->pw_loop);
    wl->pw_core = pw_context_connect_fd(wl->pw_ctx, dup(wl->pw_fd), NULL, 0);
    if (!wl->pw_core) {
        pw_thread_loop_unlock(wl->pw_loop);
        snprintf(err_buf, err_cap, "pw_context_connect_fd failed");
        goto fail;
    }

    struct pw_properties *props = pw_properties_new(
        PW_KEY_MEDIA_TYPE, "Video",
        PW_KEY_MEDIA_CATEGORY, "Capture",
        PW_KEY_MEDIA_ROLE, "Screen",
        NULL);
    wl->pw_stream = pw_stream_new(wl->pw_core, "Computer Mirror Capture", props);
    if (!wl->pw_stream) {
        pw_thread_loop_unlock(wl->pw_loop);
        snprintf(err_buf, err_cap, "pw_stream_new failed");
        goto fail;
    }
    pw_stream_add_listener(wl->pw_stream, &wl->stream_listener, &g_pw_stream_events, wl);

    uint8_t pod_buf[1024];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(pod_buf, sizeof(pod_buf));
    const struct spa_pod *params[1];
    struct spa_rectangle def_rect = SPA_RECTANGLE(1920, 1080);
    struct spa_rectangle min_rect = SPA_RECTANGLE(64, 64);
    struct spa_rectangle max_rect = SPA_RECTANGLE(7680, 4320);
    struct spa_fraction def_fps = SPA_FRACTION(60, 1);
    struct spa_fraction min_fps = SPA_FRACTION(1, 1);
    struct spa_fraction max_fps = SPA_FRACTION(120, 1);
    params[0] = spa_pod_builder_add_object(
        &b,
        SPA_TYPE_OBJECT_Format, SPA_PARAM_EnumFormat,
        SPA_FORMAT_mediaType, SPA_POD_Id(SPA_MEDIA_TYPE_video),
        SPA_FORMAT_mediaSubtype, SPA_POD_Id(SPA_MEDIA_SUBTYPE_raw),
        SPA_FORMAT_VIDEO_format, SPA_POD_CHOICE_ENUM_Id(3,
            SPA_VIDEO_FORMAT_BGRx, SPA_VIDEO_FORMAT_BGRx, SPA_VIDEO_FORMAT_BGRA),
        SPA_FORMAT_VIDEO_size, SPA_POD_CHOICE_RANGE_Rectangle(&def_rect, &min_rect, &max_rect),
        SPA_FORMAT_VIDEO_framerate, SPA_POD_CHOICE_RANGE_Fraction(&def_fps, &min_fps, &max_fps));

    int res = pw_stream_connect(
        wl->pw_stream,
        PW_DIRECTION_INPUT,
        wl->pw_node_id,
        PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_MAP_BUFFERS,
        params,
        1);
    pw_thread_loop_unlock(wl->pw_loop);
    if (res < 0 || pw_thread_loop_start(wl->pw_loop) < 0) {
        snprintf(err_buf, err_cap, "pw_stream_connect/start failed (%d)", res);
        goto fail;
    }

    // Wait briefly for first PipeWire frame dimensions (up to 3s)
    for (int i = 0; i < 150; i++) {
        pthread_mutex_lock(&wl->frame_lock);
        uint32_t w = wl->width;
        uint32_t h = wl->height;
        pthread_mutex_unlock(&wl->frame_lock);
        if (w > 0 && h > 0) break;
        usleep(20000);
    }

    wl->active = true;
    return wl;

fail:
    if (wl->pw_loop) {
        pw_thread_loop_stop(wl->pw_loop);
        if (wl->pw_stream) pw_stream_destroy(wl->pw_stream);
        if (wl->pw_core) pw_core_disconnect(wl->pw_core);
        if (wl->pw_ctx) pw_context_destroy(wl->pw_ctx);
        pw_thread_loop_destroy(wl->pw_loop);
    }
    if (wl->pw_fd >= 0) close(wl->pw_fd);
    cm_wl_close_session(wl->bus, wl->session_handle);
    if (wl->bus) dbus_connection_unref(wl->bus);
    pthread_mutex_destroy(&wl->frame_lock);
    free(wl->bgra);
    free(wl);
    return NULL;
}

bool cm_wayland_portal_grab(
    CmWaylandPortal *wl,
    uint8_t **out_bgra,
    uint32_t *out_w,
    uint32_t *out_h,
    uint64_t *io_last_seq
) {
    if (!wl || !wl->active) return false;
    pthread_mutex_lock(&wl->frame_lock);
    if (!wl->bgra || wl->width == 0 || wl->height == 0) {
        pthread_mutex_unlock(&wl->frame_lock);
        return false;
    }
    bool changed = (*io_last_seq != wl->frame_seq);
    *io_last_seq = wl->frame_seq;
    *out_w = wl->width;
    *out_h = wl->height;
    size_t sz = (size_t)wl->width * (size_t)wl->height * 4;
    uint8_t *copy = (uint8_t *)malloc(sz);
    if (copy) memcpy(copy, wl->bgra, sz);
    pthread_mutex_unlock(&wl->frame_lock);
    if (!copy) return false;
    *out_bgra = copy;
    return changed;
}

void cm_wayland_portal_mouse_abs(CmWaylandPortal *wl, double x, double y) {
    if (!wl || !wl->bus || wl->session_handle[0] == '\0') return;
    DBusMessage *m = dbus_message_new_method_call(
        "org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.RemoteDesktop", "NotifyPointerMotionAbsolute");
    if (!m) return;
    dbus_message_set_no_reply(m, TRUE);
    const char *sh = wl->session_handle;
    DBusMessageIter it, dict;
    dbus_message_iter_init_append(m, &it);
    dbus_message_iter_append_basic(&it, DBUS_TYPE_OBJECT_PATH, &sh);
    dbus_message_iter_open_container(&it, DBUS_TYPE_ARRAY, "{sv}", &dict);
    dbus_message_iter_close_container(&it, &dict);
    dbus_message_iter_append_basic(&it, DBUS_TYPE_UINT32, &wl->pw_node_id);
    dbus_message_iter_append_basic(&it, DBUS_TYPE_DOUBLE, &x);
    dbus_message_iter_append_basic(&it, DBUS_TYPE_DOUBLE, &y);
    dbus_connection_send(wl->bus, m, NULL);
    dbus_connection_flush(wl->bus);
    dbus_message_unref(m);
}

void cm_wayland_portal_mouse_btn(CmWaylandPortal *wl, int32_t linux_btn, uint32_t state) {
    if (!wl || !wl->bus || wl->session_handle[0] == '\0') return;
    DBusMessage *m = dbus_message_new_method_call(
        "org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.RemoteDesktop", "NotifyPointerButton");
    if (!m) return;
    dbus_message_set_no_reply(m, TRUE);
    const char *sh = wl->session_handle;
    DBusMessageIter it, dict;
    dbus_message_iter_init_append(m, &it);
    dbus_message_iter_append_basic(&it, DBUS_TYPE_OBJECT_PATH, &sh);
    dbus_message_iter_open_container(&it, DBUS_TYPE_ARRAY, "{sv}", &dict);
    dbus_message_iter_close_container(&it, &dict);
    dbus_message_iter_append_basic(&it, DBUS_TYPE_INT32, &linux_btn);
    dbus_message_iter_append_basic(&it, DBUS_TYPE_UINT32, &state);
    dbus_connection_send(wl->bus, m, NULL);
    dbus_connection_flush(wl->bus);
    dbus_message_unref(m);
}

void cm_wayland_portal_mouse_axis(CmWaylandPortal *wl, uint32_t axis, int32_t steps) {
    if (!wl || !wl->bus || wl->session_handle[0] == '\0' || steps == 0) return;
    DBusMessage *m = dbus_message_new_method_call(
        "org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.RemoteDesktop", "NotifyPointerAxisDiscrete");
    if (!m) return;
    dbus_message_set_no_reply(m, TRUE);
    const char *sh = wl->session_handle;
    DBusMessageIter it, dict;
    dbus_message_iter_init_append(m, &it);
    dbus_message_iter_append_basic(&it, DBUS_TYPE_OBJECT_PATH, &sh);
    dbus_message_iter_open_container(&it, DBUS_TYPE_ARRAY, "{sv}", &dict);
    dbus_message_iter_close_container(&it, &dict);
    dbus_message_iter_append_basic(&it, DBUS_TYPE_UINT32, &axis);
    dbus_message_iter_append_basic(&it, DBUS_TYPE_INT32, &steps);
    dbus_connection_send(wl->bus, m, NULL);
    dbus_connection_flush(wl->bus);
    dbus_message_unref(m);
}

void cm_wayland_portal_key(CmWaylandPortal *wl, int32_t evdev_kc, uint32_t state) {
    if (!wl || !wl->bus || wl->session_handle[0] == '\0' || evdev_kc <= 0) return;
    DBusMessage *m = dbus_message_new_method_call(
        "org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.RemoteDesktop", "NotifyKeyboardKeycode");
    if (!m) return;
    dbus_message_set_no_reply(m, TRUE);
    const char *sh = wl->session_handle;
    DBusMessageIter it, dict;
    dbus_message_iter_init_append(m, &it);
    dbus_message_iter_append_basic(&it, DBUS_TYPE_OBJECT_PATH, &sh);
    dbus_message_iter_open_container(&it, DBUS_TYPE_ARRAY, "{sv}", &dict);
    dbus_message_iter_close_container(&it, &dict);
    dbus_message_iter_append_basic(&it, DBUS_TYPE_INT32, &evdev_kc);
    dbus_message_iter_append_basic(&it, DBUS_TYPE_UINT32, &state);
    dbus_connection_send(wl->bus, m, NULL);
    dbus_connection_flush(wl->bus);
    dbus_message_unref(m);
}

void cm_wayland_portal_close(CmWaylandPortal *wl) {
    if (!wl) return;
    wl->active = false;
    if (wl->pw_loop) {
        pw_thread_loop_stop(wl->pw_loop);
        if (wl->pw_stream) pw_stream_destroy(wl->pw_stream);
        if (wl->pw_core) pw_core_disconnect(wl->pw_core);
        if (wl->pw_ctx) pw_context_destroy(wl->pw_ctx);
        pw_thread_loop_destroy(wl->pw_loop);
    }
    if (wl->pw_fd >= 0) close(wl->pw_fd);
    cm_wl_close_session(wl->bus, wl->session_handle);
    if (wl->bus) {
        dbus_connection_unref(wl->bus);
        wl->bus = NULL;
    }
    pthread_mutex_destroy(&wl->frame_lock);
    free(wl->bgra);
    free(wl);
}

#endif // CM_HAVE_WAYLAND_PORTAL
