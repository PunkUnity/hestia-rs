// H.264 and HEVC through GStreamer's hardware decoders, for Linux boards
// without VA-API: V4L2 stateless and stateful drivers (Raspberry Pi,
// Rockchip, Allwinner, i.MX, Snapdragon...) and Rockchip MPP. Built as its
// own library (scripts/build-gst-decoder.sh) and opened at run time by
// hestia-media/src/gst_decoder.rs, so neither GStreamer nor a board's
// plugins are dependencies of the app. Keep HESTIA_GST_ABI and the decoder
// table in step with that file.
//
// Input and output are independent: hestia_gst_push never waits for a
// picture, and `ready` is called (from a GStreamer thread) when there is one
// to pull, or an error to collect. Pictures carry the time given with their
// access unit. The caller bounds how many frames are inside (at most
// MAX_PICTURES, or the decoder waits for the oldest picture to be pulled).
// Pictures leave as NV12 (what most hardware decoders write, so videoconvert
// passes them through) or I420.
#include <gst/app/gstappsink.h>
#include <gst/app/gstappsrc.h>
#include <gst/video/video.h>
#include <stdint.h>
#include <stdio.h>

#define HESTIA_GST_ABI 2
#define MAX_PICTURES "8"

typedef struct {
    // NV12: Y and UV in the first two; I420: Y, U and V.
    const uint8_t *data[3];
    int32_t stride[3];
    uint32_t width, height;
    uint32_t nv12;
} HestiaGstPicture;

typedef struct {
    GstElement *pipeline, *src, *sink;
    GstClockTime period;
    void (*ready)(void *);
    void *user;
    // The last picture pulled, until the next one is; `frame` is only mapped
    // once the caller asks for its pixels.
    GstSample *sample;
    GstVideoFrame frame;
    int mapped;
    char error[256];
    // The pipeline's first error: 1 while it is being written, then 2.
    int failure;
    char pipeline_error[256];
} Decoder;

// A fixed table keeps pipeline descriptions out of the ABI; %s is h264 or
// h265. From avdec on they are FFmpeg's software decoder, to test this
// library on any machine; the app only offers the hardware ones.
static const char *const DECODERS[] = {
    "v4l2sl%sdec",
    "v4l2%sdec",
    "mppvideodec",
    "avdec_%s max-threads=1",
    "avdec_%s max-threads=1 ! videoconvert ! video/x-raw,format=NV12",
    // Takes 20 ms per picture, two at a time.
    "avdec_%s max-threads=1 ! queue ! identity sleep-time=10000 ! queue ! identity sleep-time=10000",
    // Frame threads hold pictures back until later access units arrive.
    "avdec_%s max-threads=4 thread-type=frame",
    // Never returns a picture.
    "avdec_%s max-threads=1 ! identity drop-probability=1",
    // Fails at its seventh picture.
    "avdec_%s max-threads=1 ! identity error-after=7",
};

uint32_t hestia_gst_abi(void) { return HESTIA_GST_ABI; }

static void release(Decoder *d) {
    if (d->mapped) gst_video_frame_unmap(&d->frame);
    d->mapped = 0;
    if (d->sample) gst_sample_unref(d->sample);
    d->sample = NULL;
}

static GstFlowReturn on_sample(GstAppSink *sink, gpointer user) {
    (void)sink;
    Decoder *d = user;
    d->ready(d->user);
    return GST_FLOW_OK;
}

// Keeps the first error and drops everything else: nothing reads the bus.
static GstBusSyncReply on_message(GstBus *bus, GstMessage *msg, gpointer user) {
    (void)bus;
    Decoder *d = user;
    if (GST_MESSAGE_TYPE(msg) == GST_MESSAGE_ERROR
        && g_atomic_int_compare_and_exchange(&d->failure, 0, 1)) {
        GError *err = NULL;
        gst_message_parse_error(msg, &err, NULL);
        snprintf(d->pipeline_error, sizeof d->pipeline_error, "%s",
                 err ? err->message : "pipeline error");
        g_clear_error(&err);
        g_atomic_int_set(&d->failure, 2);
        d->ready(d->user);
    }
    gst_message_unref(msg);
    return GST_BUS_DROP;
}

static int failed(const Decoder *d) { return g_atomic_int_get(&d->failure) == 2; }

void hestia_gst_close(Decoder *d) {
    if (!d) return;
    release(d);
    // Stops the pipeline's threads, so `ready` is not called after this.
    gst_element_set_state(d->pipeline, GST_STATE_NULL);
    gst_clear_object(&d->src);
    gst_clear_object(&d->sink);
    gst_clear_object(&d->pipeline);
    g_free(d);
}

const char *hestia_gst_error(const Decoder *d) { return failed(d) ? d->pipeline_error : d->error; }

// NULL when GStreamer or the decoder's plugin is missing.
Decoder *hestia_gst_open(uint32_t backend, uint32_t hevc, uint32_t fps, void (*ready)(void *), void *user) {
    if (backend >= G_N_ELEMENTS(DECODERS) || !fps || !gst_init_check(NULL, NULL, NULL))
        return NULL;
    const char *codec = hevc ? "h265" : "h264";
    gchar *element = g_strdup_printf(DECODERS[backend], codec);
    gchar *description = g_strdup_printf(
        "appsrc name=input is-live=true format=time "
        "caps=video/x-%s,stream-format=byte-stream,alignment=au,framerate=%u/1 "
        "! %sparse ! %s ! videoconvert ! video/x-raw,format={NV12,I420} "
        "! appsink name=output sync=false max-buffers=" MAX_PICTURES " enable-last-sample=false",
        codec, fps, codec, element);
    GError *err = NULL;
    GstElement *pipeline = gst_parse_launch(description, &err);
    g_free(description);
    g_free(element);
    if (err || !pipeline) {
        g_clear_error(&err);
        gst_clear_object(&pipeline);
        return NULL;
    }
    Decoder *d = g_new0(Decoder, 1);
    d->pipeline = pipeline;
    d->period = GST_SECOND / fps;
    d->ready = ready;
    d->user = user;
    d->src = gst_bin_get_by_name(GST_BIN(pipeline), "input");
    d->sink = gst_bin_get_by_name(GST_BIN(pipeline), "output");
    GstAppSinkCallbacks callbacks = {.new_sample = on_sample};
    gst_app_sink_set_callbacks(GST_APP_SINK(d->sink), &callbacks, d, NULL);
    GstBus *bus = gst_element_get_bus(pipeline);
    gst_bus_set_sync_handler(bus, on_message, d, NULL);
    gst_object_unref(bus);
    if (gst_element_set_state(pipeline, GST_STATE_PLAYING) == GST_STATE_CHANGE_FAILURE) {
        hestia_gst_close(d);
        return NULL;
    }
    return d;
}

// Hands over one access unit without waiting for its picture. 1, or -1 on
// an error (see hestia_gst_error).
int hestia_gst_push(Decoder *d, const uint8_t *data, size_t len, uint64_t time_ns) {
    GstBuffer *buf = gst_buffer_new_allocate(NULL, len, NULL);
    if (!buf) {
        snprintf(d->error, sizeof d->error, "out of memory");
        return -1;
    }
    gst_buffer_fill(buf, 0, data, len);
    GST_BUFFER_PTS(buf) = time_ns;
    GST_BUFFER_DURATION(buf) = d->period;
    if (gst_app_src_push_buffer(GST_APP_SRC(d->src), buf) != GST_FLOW_OK) {
        snprintf(d->error, sizeof d->error, "the pipeline refused input");
        return -1;
    }
    return 1;
}

// 1: the next picture replaced the last one, and `time_ns` is its access
// unit's; 0: none came within `wait_ns`; -1: an error.
int hestia_gst_pull(Decoder *d, uint64_t wait_ns, uint64_t *time_ns) {
    GstSample *sample = gst_app_sink_try_pull_sample(GST_APP_SINK(d->sink), wait_ns);
    if (!sample) return failed(d) ? -1 : 0;
    release(d);
    d->sample = sample;
    *time_ns = GST_BUFFER_PTS(gst_sample_get_buffer(sample));
    return 1;
}

// Maps the last picture pulled until the next call to pull. 1, or -1 on an
// error.
int hestia_gst_map(Decoder *d, HestiaGstPicture *out) {
    GstVideoInfo info;
    if (!d->sample || d->mapped || !gst_video_info_from_caps(&info, gst_sample_get_caps(d->sample))
        || (GST_VIDEO_INFO_FORMAT(&info) != GST_VIDEO_FORMAT_I420
            && GST_VIDEO_INFO_FORMAT(&info) != GST_VIDEO_FORMAT_NV12)
        || !gst_video_frame_map(&d->frame, &info, gst_sample_get_buffer(d->sample), GST_MAP_READ)) {
        snprintf(d->error, sizeof d->error, "unexpected picture format");
        return -1;
    }
    d->mapped = 1;
    unsigned planes = GST_VIDEO_FRAME_N_PLANES(&d->frame);
    for (unsigned i = 0; i < 3; ++i) {
        out->data[i] = i < planes ? GST_VIDEO_FRAME_PLANE_DATA(&d->frame, i) : NULL;
        out->stride[i] = i < planes ? GST_VIDEO_FRAME_PLANE_STRIDE(&d->frame, i) : 0;
    }
    out->nv12 = GST_VIDEO_FRAME_FORMAT(&d->frame) == GST_VIDEO_FORMAT_NV12;
    out->width = GST_VIDEO_FRAME_WIDTH(&d->frame);
    out->height = GST_VIDEO_FRAME_HEIGHT(&d->frame);
    return 1;
}
