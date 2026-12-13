// Exercises FFmpeg Vulkan Video decode and direct DRM PRIME export on Linux.
#include <inttypes.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <libavcodec/avcodec.h>
#include <libavformat/avformat.h>
#include <libavutil/hwcontext_drm.h>
#include <libavutil/hwcontext_vulkan.h>
#include <libavutil/pixdesc.h>
#include <libavutil/time.h>

static int failed(const char *stage, int error) {
    fprintf(stderr, "%s: %s\n", stage, av_err2str(error));
    return error;
}

static enum AVPixelFormat vulkan_format(AVCodecContext *codec, const enum AVPixelFormat *formats) {
    for (; *formats != AV_PIX_FMT_NONE && *formats != AV_PIX_FMT_VULKAN; ++formats) {
    }
    if (*formats != AV_PIX_FMT_VULKAN) {
        av_log(codec, AV_LOG_ERROR, "Decoder did not offer Vulkan Video output\n");
        return AV_PIX_FMT_NONE;
    }

    AVBufferRef *frames = NULL;
    int error = avcodec_get_hw_frames_parameters(codec, codec->hw_device_ctx, *formats, &frames);
    if (error < 0) {
        failed("Get Vulkan Video frame parameters", error);
        return AV_PIX_FMT_NONE;
    }

    AVHWFramesContext *context = (AVHWFramesContext *) frames->data;
    AVVulkanFramesContext *vulkan = context->hwctx;
    vulkan->tiling = VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT;
    error = av_hwframe_ctx_init(frames);
    if (error < 0) {
        failed("Allocate exportable Vulkan Video frames", error);
        av_buffer_unref(&frames);
        return AV_PIX_FMT_NONE;
    }

    av_buffer_unref(&codec->hw_frames_ctx);
    codec->hw_frames_ctx = frames;
    return AV_PIX_FMT_VULKAN;
}

static int map_frame(const AVFrame *frame, AVFrame *mapped, uint64_t count) {
    if (frame->format != AV_PIX_FMT_VULKAN || !frame->hw_frames_ctx) {
        return failed("Decoder returned a non-Vulkan frame", AVERROR_INVALIDDATA);
    }

    mapped->format = AV_PIX_FMT_DRM_PRIME;
    int error = av_hwframe_map(mapped, frame, AV_HWFRAME_MAP_READ | AV_HWFRAME_MAP_DIRECT);
    if (error < 0) {
        return failed("Export Vulkan picture as DMA-BUF", error);
    }

    const AVDRMFrameDescriptor *const descriptor = (const AVDRMFrameDescriptor *) mapped->data[0];
    if (!descriptor || descriptor->nb_objects <= 0 || descriptor->nb_layers <= 0) {
        return failed("Invalid DMA-BUF export", AVERROR_INVALIDDATA);
    }

    if (count == 0) {
        const AVHWFramesContext *context = (const AVHWFramesContext *) frame->hw_frames_ctx->data;
        const char *transfer = av_color_transfer_name(frame->color_trc);
        printf("Vulkan Video output %dx%d, %s, transfer %s\n",
               frame->width, frame->height, av_get_pix_fmt_name(context->sw_format),
               transfer ? transfer : "unspecified");
        for (int i = 0; i < descriptor->nb_objects; ++i) {
            const AVDRMObjectDescriptor *object = &descriptor->objects[i];
            printf("DMA-BUF object %d modifier 0x%016" PRIx64 " (%zu bytes)\n",
                   i, object->format_modifier, object->size);
        }
        for (int i = 0; i < descriptor->nb_layers; ++i) {
            const AVDRMLayerDescriptor *layer = &descriptor->layers[i];
            const uint32_t format = layer->format;
            printf("DMA-BUF layer %d FourCC %c%c%c%c, %d plane(s)\n", i,
                   (int) (format & 255), (int) ((format >> 8) & 255),
                   (int) ((format >> 16) & 255), (int) ((format >> 24) & 255),
                   layer->nb_planes);
        }
    }
    return 0;
}

static int drain(AVCodecContext *codec, AVFrame *frame, AVFrame *mapped, uint64_t *count) {
    while (1) {
        int error = avcodec_receive_frame(codec, frame);
        if (error == AVERROR(EAGAIN) || error == AVERROR_EOF) {
            return 0;
        }
        if (error < 0) {
            return failed("Decode Vulkan Video picture", error);
        }

        error = map_frame(frame, mapped, *count);
        av_frame_unref(mapped);
        av_frame_unref(frame);
        if (error < 0) {
            return error;
        }
        ++*count;
    }
}

int main(int argc, char **argv) {
    if (argc != 3 || strncmp(argv[2], "/dev/dri/renderD", 16) != 0) {
        fprintf(stderr, "Usage: %s VIDEO /dev/dri/renderDNNN\n", argv[0]);
        return EXIT_FAILURE;
    }

    AVFormatContext *input = NULL;
    AVBufferRef *drm = NULL;
    AVCodecContext *codec = NULL;
    AVPacket *packet = NULL;
    AVFrame *frame = NULL, *mapped = NULL;
    uint64_t count = 0;
    int status = EXIT_FAILURE;
    int error = avformat_open_input(&input, argv[1], NULL, NULL);
    if (error < 0 || (error = avformat_find_stream_info(input, NULL)) < 0) {
        failed("Open video sample", error);
        goto done;
    }

    const AVCodec *decoder = NULL;
    int video = av_find_best_stream(input, AVMEDIA_TYPE_VIDEO, -1, -1, &decoder, 0);
    if (video < 0) {
        failed("Find video stream", video);
        goto done;
    }

    codec = avcodec_alloc_context3(decoder);
    packet = av_packet_alloc();
    frame = av_frame_alloc();
    mapped = av_frame_alloc();
    if (!codec || !packet || !frame || !mapped) {
        failed("Allocate FFmpeg decode state", AVERROR(ENOMEM));
        goto done;
    }

    if ((error = avcodec_parameters_to_context(codec, input->streams[video]->codecpar)) < 0 ||
        (error = av_hwdevice_ctx_create(&drm, AV_HWDEVICE_TYPE_DRM, argv[2], NULL, 0)) < 0 ||
        (error = av_hwdevice_ctx_create_derived(&codec->hw_device_ctx, AV_HWDEVICE_TYPE_VULKAN, drm, 0)) < 0) {
        failed("Open DRM render node for Vulkan Video", error);
        goto done;
    }

    codec->get_format = vulkan_format;
    codec->pkt_timebase = input->streams[video]->time_base;
    if ((error = avcodec_open2(codec, decoder, NULL)) < 0) {
        failed("Open video decoder", error);
        goto done;
    }

    const int64_t start = av_gettime_relative();
    while ((error = av_read_frame(input, packet)) >= 0) {
        if (packet->stream_index == video) {
            if ((error = avcodec_send_packet(codec, packet)) < 0) {
                failed("Submit video packet", error);
                goto done;
            }
            if (drain(codec, frame, mapped, &count) < 0) {
                goto done;
            }
        }
        av_packet_unref(packet);
    }

    if (error != AVERROR_EOF) {
        failed("Read video packet", error);
        goto done;
    }
    if ((error = avcodec_send_packet(codec, NULL)) < 0) {
        failed("Drain video decoder", error);
        goto done;
    }
    if (drain(codec, frame, mapped, &count) < 0) {
        goto done;
    }
    if (count == 0) {
        fprintf(stderr, "No Vulkan pictures exported\n");
        goto done;
    }

    double seconds = (av_gettime_relative() - start) / 1000000.0;
    printf("Exported %" PRIu64 " frames in %.3f s", count, seconds);
    if (seconds > 0) {
        printf(" (%.1f frames/s)", count / seconds);
    }
    putchar('\n');
    status = EXIT_SUCCESS;

done:
    av_frame_free(&mapped);
    av_frame_free(&frame);
    av_packet_free(&packet);
    avcodec_free_context(&codec);
    av_buffer_unref(&drm);
    avformat_close_input(&input);
    return status;
}
