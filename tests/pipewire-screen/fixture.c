// A memory-only video source and a probe to check the fixture without Remora.
#include <pipewire/pipewire.h>
#include <spa/param/video/format-utils.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

enum { WIDTH = 320, HEIGHT = 180, STRIDE = WIDTH * 4, SIZE = STRIDE * HEIGHT };

struct fixture {
    struct pw_main_loop *loop;
    struct pw_stream *stream;
    bool probe, still;
    unsigned frames;
    uint8_t frame[SIZE];
};

// Distinct red and blue bytes expose channel swaps. Fill the image once,
// before PipeWire starts processing buffers.
static void fill(struct fixture *f, bool rgb)
{
    const uint8_t colors[4][3] = {
        {232, 35, 65}, {25, 188, 76}, {33, 69, 219}, {139, 92, 246},
    };
    for (unsigned y = 0; y < HEIGHT; y++) {
        for (unsigned x = 0; x < WIDTH; x++) {
            const uint8_t *color = colors[2 * (y >= HEIGHT/2) + (x >= WIDTH/2)];
            uint8_t *pixel = f->frame + y * STRIDE + x * 4;
            pixel[0] = color[rgb ? 0 : 2];
            pixel[1] = color[1];
            pixel[2] = color[rgb ? 2 : 0];
            pixel[3] = 255;
        }
    }
}

static void state_changed(void *data, enum pw_stream_state old,
                          enum pw_stream_state state, const char *error)
{
    (void)old;
    struct fixture *f = data;
    if (state == PW_STREAM_STATE_STREAMING && !f->probe)
        f->frames = 0;
    if (state == PW_STREAM_STATE_ERROR) {
        fprintf(stderr, "PipeWire stream error: %s\n", error ? error : "unknown");
        exit(1);
    }
}

static void format_changed(void *data, uint32_t id, const struct spa_pod *format)
{
    if (id != SPA_PARAM_Format || !format)
        return;

    struct fixture *f = data;
    _Alignas(8) uint8_t bytes[512];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(bytes, sizeof(bytes));
    const struct spa_pod *params[] = {
        spa_pod_builder_add_object(&b, SPA_TYPE_OBJECT_ParamBuffers, SPA_PARAM_Buffers,
            SPA_PARAM_BUFFERS_buffers, SPA_POD_CHOICE_RANGE_Int(4, 2, 8),
            SPA_PARAM_BUFFERS_blocks, SPA_POD_Int(1),
            SPA_PARAM_BUFFERS_size, SPA_POD_Int(SIZE),
            SPA_PARAM_BUFFERS_stride, SPA_POD_Int(STRIDE),
            SPA_PARAM_BUFFERS_dataType, SPA_POD_CHOICE_FLAGS_Int(1 << SPA_DATA_MemFd))
    };
    if (pw_stream_update_params(f->stream, params, 1) < 0)
        exit(1);
}

static void process(void *data)
{
    struct fixture *f = data;
    // Simulate a compositor that produces no updates on a static screen.
    if (f->still && f->frames)
        return;
    struct pw_buffer *b = pw_stream_dequeue_buffer(f->stream);
    if (!b)
        return;
    if (b->buffer->n_datas != 1)
        exit(1);
    struct spa_data *d = &b->buffer->datas[0];
    if (!d->data || !d->chunk || d->maxsize < SIZE) {
        fprintf(stderr, "Missing mapped frame buffer\n");
        exit(1);
    }

    if (f->probe) {
        if (d->chunk->offset || d->chunk->stride != STRIDE || d->chunk->size != SIZE ||
            memcmp(d->data, f->frame, SIZE))
            exit(1);
    } else {
        *d->chunk = (struct spa_chunk){ .size = SIZE, .stride = STRIDE };
        memcpy(d->data, f->frame, SIZE);
    }
    if (pw_stream_queue_buffer(f->stream, b) < 0)
        exit(1);
    if (++f->frames == 3 && f->probe)
        pw_main_loop_quit(f->loop);
}

int main(int argc, char **argv)
{
    bool legacy = argc == 2 && !strcmp(argv[1], "--node");
    struct fixture f = { .probe = legacy || (argc == 2 && !strcmp(argv[1], "--serial")) };
    const char *still = getenv("REMORA_TEST_PW_STILL");
    f.still = !f.probe && still && !strcmp(still, "1");
    const char *remote = getenv("PIPEWIRE_REMOTE");
    const char *runtime = getenv("PIPEWIRE_RUNTIME_DIR");
    const char *target = getenv(legacy ? "REMORA_TEST_PW_NODE" : "REMORA_TEST_PW_SERIAL");
    const char *layout = getenv("REMORA_TEST_PW_FORMAT");
    if (!remote || strcmp(remote, "pipewire-remora") ||
        !layout ||
        !runtime || strcmp(runtime, "/run/remora-test") || (f.probe && !target))
        return 2;

    enum spa_video_format pixels;
    if (!strcmp(layout, "RGBx")) pixels = SPA_VIDEO_FORMAT_RGBx;
    else if (!strcmp(layout, "BGRx")) pixels = SPA_VIDEO_FORMAT_BGRx;
    else if (!strcmp(layout, "RGBA")) pixels = SPA_VIDEO_FORMAT_RGBA;
    else if (!strcmp(layout, "BGRA")) pixels = SPA_VIDEO_FORMAT_BGRA;
    else return 2;
    fill(&f, layout[0] == 'R');
    pw_init(NULL, NULL);
    f.loop = pw_main_loop_new(NULL);
    if (!f.loop)
        return 1;
    struct pw_properties *props = pw_properties_new(
        PW_KEY_NODE_NAME, f.probe ? "remora-test-probe" : "remora-test-video",
        PW_KEY_MEDIA_CLASS, f.probe ? "Stream/Input/Video" : "Video/Source",
        PW_KEY_MEDIA_TYPE, "Video",
        PW_KEY_MEDIA_CATEGORY, "Capture",
        PW_KEY_MEDIA_ROLE, "Screen",
        PW_KEY_NODE_LATENCY, "1/30",
        NULL);
    if (f.probe && !legacy)
        pw_properties_set(props, PW_KEY_TARGET_OBJECT, target);

    const struct pw_stream_events events = {
        .version = PW_VERSION_STREAM_EVENTS,
        .state_changed = state_changed,
        .param_changed = format_changed,
        .process = process,
    };
    f.stream = pw_stream_new_simple(pw_main_loop_get_loop(f.loop),
                                   "Remora virtual screen", props, &events, &f);
    if (!f.stream)
        return 1;
    _Alignas(8) uint8_t bytes[512];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(bytes, sizeof(bytes));
    const struct spa_pod *format = spa_format_video_raw_build(&b, SPA_PARAM_EnumFormat,
        &(struct spa_video_info_raw) {
            .format = pixels,
            .size = SPA_RECTANGLE(WIDTH, HEIGHT),
            .framerate = SPA_FRACTION(30, 1),
        });
    enum pw_stream_flags flags = PW_STREAM_FLAG_MAP_BUFFERS;
    if (f.probe)
        flags |= PW_STREAM_FLAG_AUTOCONNECT;
    uint32_t target_id = legacy ? (uint32_t)strtoul(target, NULL, 10) : PW_ID_ANY;
    if (pw_stream_connect(f.stream, f.probe ? PW_DIRECTION_INPUT : PW_DIRECTION_OUTPUT,
                          target_id, flags, &format, 1) < 0)
        return 1;
    int status = pw_main_loop_run(f.loop);
    pw_stream_destroy(f.stream);
    pw_main_loop_destroy(f.loop);
    pw_deinit();
    if (f.probe && status == 0 && f.frames >= 3) {
        printf("PASS 3 matching %s frames at %d x %d via %s\n",
               layout, WIDTH, HEIGHT, legacy ? "node ID" : "serial");
        return 0;
    }
    return 1;
}
