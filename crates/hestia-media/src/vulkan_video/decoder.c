// SPDX-License-Identifier: GPL-3.0-or-later
#include "decoder.h"

#include <limits.h>
#include <string.h>

#include <libavcodec/avcodec.h>
#include <libavutil/hwcontext_drm.h>
#include <libavutil/hwcontext_vulkan.h>
#include <libavutil/mem.h>

#define FOURCC(a, b, c, d) ((uint32_t) (a) | ((uint32_t) (b) << 8) | \
                            ((uint32_t) (c) << 16) | ((uint32_t) (d) << 24))

struct hestia_vk_decoder {
    AVCodecContext *codec;
    AVPacket *packet;
    AVFrame *frame;
};

static enum AVPixelFormat video_format(AVCodecContext *codec, const enum AVPixelFormat *formats) {
    for (; *formats != AV_PIX_FMT_NONE && *formats != AV_PIX_FMT_VULKAN; ++formats) {
    }
    if (*formats != AV_PIX_FMT_VULKAN) {
        return AV_PIX_FMT_NONE;
    }

    AVBufferRef *frames = NULL;
    if (avcodec_get_hw_frames_parameters(codec, codec->hw_device_ctx, *formats, &frames) < 0) {
        return AV_PIX_FMT_NONE;
    }

    AVHWFramesContext *context = (AVHWFramesContext *) frames->data;
    AVVulkanFramesContext *vulkan = context->hwctx;
    if (context->sw_format != AV_PIX_FMT_NV12) {
        av_buffer_unref(&frames);
        return AV_PIX_FMT_NONE;
    }

    vulkan->tiling = VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT;
    if (av_hwframe_ctx_init(frames) < 0) {
        av_buffer_unref(&frames);
        return AV_PIX_FMT_NONE;
    }

    av_buffer_unref(&codec->hw_frames_ctx);
    codec->hw_frames_ctx = frames;
    return *formats;
}

int hestia_vk_open(struct hestia_vk_decoder **decoder, const char *render_node,
                   enum hestia_vk_codec codec) {
    *decoder = NULL;
    const enum AVCodecID ids[] = { AV_CODEC_ID_H264, AV_CODEC_ID_HEVC, AV_CODEC_ID_AV1 };
    if ((unsigned) codec >= sizeof(ids) / sizeof(ids[0])) {
        return AVERROR(EINVAL);
    }
    const AVCodec *implementation = avcodec_find_decoder(ids[codec]);
    if (!implementation) {
        return AVERROR_DECODER_NOT_FOUND;
    }
    int i = 0;
    for (; ; ++i) {
        const AVCodecHWConfig *config = avcodec_get_hw_config(implementation, i);
        if (!config) {
            return AVERROR(ENOSYS);
        }
        if (config->device_type == AV_HWDEVICE_TYPE_VULKAN &&
            config->pix_fmt == AV_PIX_FMT_VULKAN &&
            config->methods & AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX) {
            break;
        }
    }

    struct hestia_vk_decoder *state = av_mallocz(sizeof(*state));
    if (!state) {
        return AVERROR(ENOMEM);
    }
    state->codec = avcodec_alloc_context3(implementation);
    state->packet = av_packet_alloc();
    state->frame = av_frame_alloc();
    int error = AVERROR(ENOMEM);
    if (!state->codec || !state->packet || !state->frame) {
        goto fail;
    }

    AVBufferRef *drm = NULL;
    error = av_hwdevice_ctx_create(&drm, AV_HWDEVICE_TYPE_DRM, render_node, NULL, 0);
    if (error < 0) {
        goto fail;
    }
    error = av_hwdevice_ctx_create_derived(&state->codec->hw_device_ctx, AV_HWDEVICE_TYPE_VULKAN, drm, 0);
    av_buffer_unref(&drm);
    if (error < 0) {
        goto fail;
    }

    state->codec->get_format = video_format;
    state->codec->thread_count = 1;
    error = avcodec_open2(state->codec, implementation, NULL);
    if (error < 0) {
        goto fail;
    }
    *decoder = state;
    return 0;

fail:
    hestia_vk_close(state);
    return error;
}

void hestia_vk_close(struct hestia_vk_decoder *decoder) {
    if (decoder) {
        av_frame_free(&decoder->frame);
        av_packet_free(&decoder->packet);
        avcodec_free_context(&decoder->codec);
        av_free(decoder);
    }
}

int hestia_vk_send(struct hestia_vk_decoder *decoder, const uint8_t *data,
                   size_t size, int64_t pts, int keyframe) {
    if (size == 0 || size > INT_MAX - AV_INPUT_BUFFER_PADDING_SIZE) {
        return AVERROR(EINVAL);
    }
    AVPacket *packet = decoder->packet;
    int error = av_new_packet(packet, (int) size);
    if (error < 0) {
        return error;
    }
    memcpy(packet->data, data, size);
    packet->pts = pts;
    if (keyframe) {
        packet->flags |= AV_PKT_FLAG_KEY;
    }
    error = avcodec_send_packet(decoder->codec, packet);
    av_packet_unref(packet);
    if (error == AVERROR(EAGAIN)) {
        return 0;
    }
    return error < 0 ? error : 1;
}

static int add_plane(struct hestia_vk_picture *picture, const AVDRMFrameDescriptor *descriptor,
                     const AVDRMPlaneDescriptor *plane) {
    if (plane->object_index < 0 || plane->object_index >= descriptor->nb_objects ||
        plane->offset < 0 || plane->offset > INT32_MAX || plane->pitch <= 0 || plane->pitch > INT32_MAX) {
        return AVERROR_INVALIDDATA;
    }
    const AVDRMObjectDescriptor *object = &descriptor->objects[plane->object_index];
    if (object->fd < 0 || (size_t) plane->offset >= object->size) {
        return AVERROR_INVALIDDATA;
    }
    picture->planes[picture->num_planes++] = (struct hestia_vk_plane) {
        .fd = object->fd,
        .offset = (uint32_t) plane->offset,
        .pitch = (uint32_t) plane->pitch,
        .modifier = object->format_modifier,
    };
    return 0;
}

static int describe_nv12(struct hestia_vk_picture *picture, const AVDRMFrameDescriptor *descriptor) {
    if (!descriptor || descriptor->nb_objects <= 0 || descriptor->nb_objects > AV_DRM_MAX_PLANES) {
        return AVERROR_INVALIDDATA;
    }
    const AVDRMLayerDescriptor *layers = descriptor->layers;
    if (descriptor->nb_layers == 1 && layers[0].format == FOURCC('N', 'V', '1', '2') && layers[0].nb_planes == 2) {
        if (add_plane(picture, descriptor, &layers[0].planes[0]) < 0) {
            return AVERROR_INVALIDDATA;
        }
        return add_plane(picture, descriptor, &layers[0].planes[1]);
    }
    if (descriptor->nb_layers != 2 || layers[0].format != FOURCC('R', '8', ' ', ' ') ||
        layers[1].format != FOURCC('G', 'R', '8', '8') ||
        layers[0].nb_planes != layers[1].nb_planes ||
        layers[0].nb_planes < 1 || layers[0].nb_planes > 2) {
        return AVERROR(ENOSYS);
    }
    for (int plane = 0; plane < layers[0].nb_planes; ++plane) {
        for (int layer = 0; layer < 2; ++layer) {
            const int error = add_plane(picture, descriptor, &layers[layer].planes[plane]);
            if (error < 0) {
                return error;
            }
        }
    }
    return 0;
}

int hestia_vk_receive(struct hestia_vk_decoder *decoder, struct hestia_vk_picture *picture) {
    *picture = (struct hestia_vk_picture) {0};
    AVFrame *frame = decoder->frame;
    int error = avcodec_receive_frame(decoder->codec, frame);
    if (error == AVERROR(EAGAIN) || error == AVERROR_EOF) {
        return 0;
    }
    if (error < 0) {
        return error;
    }

    if (frame->format != AV_PIX_FMT_VULKAN || !frame->hw_frames_ctx ||
        frame->width <= 0 || frame->height <= 0 || frame->crop_left || frame->crop_top) {
        av_frame_unref(frame);
        return AVERROR_INVALIDDATA;
    }

    AVFrame *mapped = av_frame_alloc();
    if (!mapped) {
        av_frame_unref(frame);
        return AVERROR(ENOMEM);
    }
    mapped->format = AV_PIX_FMT_DRM_PRIME;
    error = av_hwframe_map(mapped, frame, AV_HWFRAME_MAP_READ | AV_HWFRAME_MAP_DIRECT);
    if (error >= 0) {
        error = describe_nv12(picture, (const AVDRMFrameDescriptor *) mapped->data[0]);
    }
    if (error < 0) {
        av_frame_free(&mapped);
        av_frame_unref(frame);
        return error;
    }

    const AVHWFramesContext *context = (const AVHWFramesContext *) frame->hw_frames_ctx->data;
    picture->lease = mapped;
    picture->pts = frame->pts;
    picture->width = (uint32_t) frame->width;
    picture->height = (uint32_t) frame->height;
    picture->coded_width = (uint32_t) context->width;
    picture->coded_height = (uint32_t) context->height;
    av_frame_unref(frame);
    return 1;
}

void hestia_vk_reset(struct hestia_vk_decoder *decoder) {
    avcodec_flush_buffers(decoder->codec);
}

void hestia_vk_release(void *lease) {
    AVFrame *mapped = lease;
    av_frame_free(&mapped);
}
