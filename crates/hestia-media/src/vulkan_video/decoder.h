// SPDX-License-Identifier: GPL-3.0-or-later
#pragma once

#include <stddef.h>
#include <stdint.h>

struct hestia_vk_decoder;

enum hestia_vk_codec {
    HESTIA_VK_H264,
    HESTIA_VK_HEVC,
    HESTIA_VK_AV1,
};

struct hestia_vk_plane {
    int fd;
    uint32_t offset;
    uint32_t pitch;
    uint64_t modifier;
};

struct hestia_vk_picture {
    // The DRM mapping owns all file descriptors and keeps the Vulkan frame
    // leased. Release it only after the renderer completes its reads.
    void *lease;
    int64_t pts;
    uint32_t width;
    uint32_t height;
    uint32_t coded_width;
    uint32_t coded_height;
    uint32_t num_planes;
    struct hestia_vk_plane planes[4];
};

int hestia_vk_open(struct hestia_vk_decoder **decoder, const char *render_node,
                   enum hestia_vk_codec codec, uint32_t width, uint32_t height);
void hestia_vk_close(struct hestia_vk_decoder *decoder);
// 1 if the packet was accepted, 0 if decoded output must be read first.
int hestia_vk_send(struct hestia_vk_decoder *decoder, const uint8_t *data,
                   size_t size, int64_t pts, int keyframe);
// 1 for a picture, 0 when no picture is available, or a negative FFmpeg error.
int hestia_vk_receive(struct hestia_vk_decoder *decoder, struct hestia_vk_picture *picture);
void hestia_vk_reset(struct hestia_vk_decoder *decoder);
void hestia_vk_release(void *lease);
