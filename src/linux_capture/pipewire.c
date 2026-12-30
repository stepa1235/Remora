/* Only the portal's connected descriptor enters this client. The capture
 * thread owns the loop, stream and buffer. No real-time callbacks. */
#include <dlfcn.h>
#include <errno.h>
#include <inttypes.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>

#include <pipewire/pipewire.h>
#include <spa/param/video/format-utils.h>

/* Keep libpipewire optional even for binaries built with its headers. The
 * loaded library and its global initialization live for the process lifetime. */
#define PW_FUNCTIONS(X) \
    X(pw_init) X(pw_loop_new) X(pw_loop_destroy) \
    X(pw_context_new) X(pw_context_destroy) X(pw_context_connect_fd) \
    X(pw_core_disconnect) X(pw_properties_new) \
    X(pw_stream_new) X(pw_stream_destroy) X(pw_stream_add_listener) \
    X(pw_stream_connect) X(pw_stream_update_params) \
    X(pw_stream_dequeue_buffer) X(pw_stream_queue_buffer)

static struct {
#define DECLARE(fn) __typeof__(&fn) fn;
    PW_FUNCTIONS(DECLARE)
#undef DECLARE
    bool loaded;
} api;
static pthread_once_t once = PTHREAD_ONCE_INIT;

static void load_pipewire(void)
{
    void *lib = dlopen("libpipewire-0.3.so.0", RTLD_NOW | RTLD_LOCAL);
    if (!lib)
        return;
#define LOAD(fn) if (!(api.fn = dlsym(lib, #fn))) { dlclose(lib); return; }
    PW_FUNCTIONS(LOAD)
#undef LOAD
    api.pw_init(NULL, NULL);
    api.loaded = true;
}

struct video {
    struct pw_loop *loop;
    struct pw_context *context;
    struct pw_core *core;
    struct pw_stream *stream;
    struct spa_hook core_listener, stream_listener;
    struct pw_buffer *held;
    struct spa_rectangle size;
    bool rgba, streaming, ready, reset;
    int error;
};

struct frame {
    const uint8_t *data;
    uint32_t capacity, offset, length;
    int32_t stride;
    uint32_t width, height, rgba;
};

static void core_error(void *data, uint32_t id, int seq, int res, const char *msg)
{
    (void)seq;
    (void)msg;
    struct video *v = data;
    if (id == PW_ID_CORE || res == -EPIPE)
        v->error = -EPIPE;
}

static void state_changed(void *data, enum pw_stream_state old,
                          enum pw_stream_state state, const char *message)
{
    (void)old;
    (void)message;
    struct video *v = data;
    v->streaming = state == PW_STREAM_STATE_STREAMING;
    if (!v->streaming) {
        v->reset = true;
        v->ready = false;
    }
    if (state == PW_STREAM_STATE_UNCONNECTED)
        v->error = -EPIPE;
    if (state == PW_STREAM_STATE_ERROR)
        v->error = -ENOTSUP;
}

static void format_changed(void *data, uint32_t id, const struct spa_pod *param)
{
    struct video *v = data;
    if (id != SPA_PARAM_Format)
        return;
    v->reset = true;
    v->size = SPA_RECTANGLE(0, 0);
    if (!param)
        return;
    uint32_t type, subtype;
    struct spa_video_info_raw info = {0};
    if (spa_format_parse(param, &type, &subtype) < 0 ||
        type != SPA_MEDIA_TYPE_video || subtype != SPA_MEDIA_SUBTYPE_raw ||
        spa_format_video_raw_parse(param, &info) < 0 ||
        (info.flags & SPA_VIDEO_FLAG_MODIFIER)) {
        v->error = -ENOTSUP;
        return;
    }
    switch (info.format) {
    case SPA_VIDEO_FORMAT_BGRx:
    case SPA_VIDEO_FORMAT_BGRA:
        v->rgba = false;
        break;
    case SPA_VIDEO_FORMAT_RGBx:
    case SPA_VIDEO_FORMAT_RGBA:
        v->rgba = true;
        break;
    default:
        v->error = -ENOTSUP;
        return;
    }
    v->size = info.size;
    _Alignas(8) uint8_t bytes[256];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(bytes, sizeof(bytes));
    const struct spa_pod *buffers = spa_pod_builder_add_object(&b,
        SPA_TYPE_OBJECT_ParamBuffers, SPA_PARAM_Buffers,
        SPA_PARAM_BUFFERS_blocks, SPA_POD_Int(1),
        SPA_PARAM_BUFFERS_dataType, SPA_POD_CHOICE_FLAGS_Int(
            (1 << SPA_DATA_MemFd) | (1 << SPA_DATA_MemPtr)));
    if (!buffers || api.pw_stream_update_params(v->stream, &buffers, 1) < 0)
        v->error = -ENOTSUP;
}

static void process(void *data)
{
    struct video *v = data;
    v->ready = true;
}

static const struct pw_core_events core_events = {
    .version = PW_VERSION_CORE_EVENTS,
    .error = core_error,
};
static const struct pw_stream_events stream_events = {
    .version = PW_VERSION_STREAM_EVENTS,
    .state_changed = state_changed,
    .param_changed = format_changed,
    .process = process,
};

void remora_pw_close(struct video *v)
{
    if (v->stream)
        api.pw_stream_destroy(v->stream);
    if (v->core)
        api.pw_core_disconnect(v->core);
    if (v->context)
        api.pw_context_destroy(v->context);
    if (v->loop) {
        pw_loop_leave(v->loop);
        api.pw_loop_destroy(v->loop);
    }
    free(v);
}

/* Takes ownership of fd on every path. Zero serial selects legacy node ID. */
int remora_pw_open(struct video **out, int fd, uint32_t node, uint64_t serial)
{
    pthread_once(&once, load_pipewire);
    if (!api.loaded) {
        close(fd);
        return -ENOTSUP;
    }
    struct video *v = calloc(1, sizeof(*v));
    if (!v) {
        close(fd);
        return -ENOMEM;
    }
    int error = -ENOTSUP;
    if (!(v->loop = api.pw_loop_new(NULL)))
        goto failed;
    pw_loop_enter(v->loop);
    /* A regular capture loop needs no RTKit/D-Bus negotiation or elevated
     * thread priority. Keep this setting local to the portal client. */
    struct pw_properties *settings = api.pw_properties_new("module.rt", "false", NULL);
    if (!settings || !(v->context = api.pw_context_new(v->loop, settings, 0)))
        goto failed;
    /* pw_context_connect_fd consumes fd even when it fails. */
    v->core = api.pw_context_connect_fd(v->context, fd, NULL, 0);
    fd = -1;
    if (!v->core || pw_core_add_listener(v->core, &v->core_listener, &core_events, v) < 0)
        goto failed;

    char target[24];
    snprintf(target, sizeof(target), "%" PRIu64, serial);
    struct pw_properties *props = api.pw_properties_new(
        PW_KEY_MEDIA_TYPE, "Video",
        PW_KEY_MEDIA_CATEGORY, "Capture",
        PW_KEY_MEDIA_ROLE, "Screen",
        PW_KEY_MEDIA_CLASS, "Stream/Input/Video",
        PW_KEY_NODE_DONT_RECONNECT, "true",
        "node.dont-fallback", "true",
        "node.follow-default-target", "false",
        serial ? PW_KEY_TARGET_OBJECT : NULL, target, NULL);
    if (!props)
        goto failed;
    v->stream = api.pw_stream_new(v->core, "Remora screen", props);
    if (!v->stream)
        goto failed;
    api.pw_stream_add_listener(v->stream, &v->stream_listener, &stream_events, v);

    _Alignas(8) uint8_t bytes[512];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(bytes, sizeof(bytes));
    const struct spa_pod *format = spa_pod_builder_add_object(&b,
        SPA_TYPE_OBJECT_Format, SPA_PARAM_EnumFormat,
        SPA_FORMAT_mediaType, SPA_POD_Id(SPA_MEDIA_TYPE_video),
        SPA_FORMAT_mediaSubtype, SPA_POD_Id(SPA_MEDIA_SUBTYPE_raw),
        SPA_FORMAT_VIDEO_format, SPA_POD_CHOICE_ENUM_Id(5,
            SPA_VIDEO_FORMAT_BGRx, SPA_VIDEO_FORMAT_BGRx, SPA_VIDEO_FORMAT_BGRA,
            SPA_VIDEO_FORMAT_RGBx, SPA_VIDEO_FORMAT_RGBA),
        SPA_FORMAT_VIDEO_size, SPA_POD_CHOICE_RANGE_Rectangle(
            &SPA_RECTANGLE(1920, 1080), &SPA_RECTANGLE(1, 1), &SPA_RECTANGLE(8192, 8192)));
    if (!format)
        goto failed;
    error = api.pw_stream_connect(v->stream, PW_DIRECTION_INPUT, serial ? PW_ID_ANY : node,
        PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_MAP_BUFFERS | PW_STREAM_FLAG_DONT_RECONNECT,
        &format, 1);
    if (error < 0)
        goto failed;
    *out = v;
    return 0;
failed:
    if (fd >= 0)
        close(fd);
    remora_pw_close(v);
    return error;
}

int remora_pw_release(struct video *v)
{
    struct pw_buffer *buffer = v->held;
    v->held = NULL;
    return api.pw_stream_queue_buffer(v->stream, buffer);
}

/* 0 invalidates any cached image, 1 means still streaming, 2 lends the
 * mapped buffer to the caller until remora_pw_release. Errors are -errno. */
int remora_pw_poll(struct video *v, int timeout, struct frame *out)
{
    int res = pw_loop_iterate(v->loop, timeout);
    if (v->error)
        return v->error;
    if (res < 0 && res != -EINTR)
        return res;
    int idle = v->streaming && !v->reset;
    v->reset = false;
    if (!v->streaming || !v->ready)
        return idle;
    v->ready = false;
    /* Skip queued stale images without an unbounded dequeue loop. */
    for (unsigned int i = 0; i < 8; ++i) {
        struct pw_buffer *next = api.pw_stream_dequeue_buffer(v->stream);
        if (!next)
            break;
        if (v->held && remora_pw_release(v) < 0) {
            api.pw_stream_queue_buffer(v->stream, next);
            return -EPIPE;
        }
        v->held = next;
    }
    if (!v->held)
        return idle;
    const struct spa_buffer *buffer = v->held->buffer;
    res = -ENOTSUP;
    if (!buffer || buffer->n_datas != 1 || !buffer->datas)
        goto discard;
    const struct spa_meta_header *header =
        spa_buffer_find_meta_data(buffer, SPA_META_Header, sizeof(*header));
    if (header && (header->flags & (SPA_META_HEADER_FLAG_CORRUPTED | SPA_META_HEADER_FLAG_GAP))) {
        res = 0;
        goto discard;
    }
    /* A cropped frame may contain pixels outside the selected area.
     * Only complete, uncropped monitor buffers are supported here. */
    const struct spa_meta_region *crop =
        spa_buffer_find_meta_data(buffer, SPA_META_VideoCrop, sizeof(*crop));
    if (crop && spa_meta_region_is_valid(crop) &&
        (crop->region.position.x || crop->region.position.y ||
         crop->region.size.width != v->size.width || crop->region.size.height != v->size.height))
        goto discard;
    const struct spa_data *d = buffer->datas;
    if ((d->type != SPA_DATA_MemFd && d->type != SPA_DATA_MemPtr) ||
        !d->chunk || !d->data || !d->maxsize)
        goto discard;
    const struct spa_chunk chunk = *d->chunk;
    if (chunk.flags & (SPA_CHUNK_FLAG_CORRUPTED | SPA_CHUNK_FLAG_EMPTY) || !chunk.size) {
        res = 0;
        goto discard;
    }
    *out = (struct frame){
        .data = d->data, .capacity = d->maxsize, .offset = chunk.offset % d->maxsize,
        .length = chunk.size, .stride = chunk.stride, .width = v->size.width,
        .height = v->size.height, .rgba = v->rgba,
    };
    return 2;
discard:
    return remora_pw_release(v) < 0 ? -EPIPE : res;
}
