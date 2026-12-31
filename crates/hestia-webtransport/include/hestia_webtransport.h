#ifndef HESTIA_WEBTRANSPORT_H
#define HESTIA_WEBTRANSPORT_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct hestia_webtransport_handle hestia_webtransport_handle;
typedef struct hestia_webtransport_media_source hestia_webtransport_media_source;
typedef struct hestia_webtransport_gamepad_input hestia_webtransport_gamepad_input;

/* Return 1 to allow. A null peer with zero length is a certificate-only lookup
 * before proof of possession. Otherwise peer is the authenticated socket
 * address as UTF-8, including the port. Both inputs are valid only for this call.
 * The callback may run on the listener thread until stop returns, or on a
 * host thread preparing an offer. It must not throw or call start/stop. */
typedef uint8_t (*hestia_webtransport_authorize)(
    const uint8_t *certificate_der, size_t certificate_len,
    const char *peer, size_t peer_len);

typedef struct {
    const char *bind_ip;
    uint16_t port;
    const uint8_t *certificate_pem;
    size_t certificate_len;
    const uint8_t *private_key_pem;
    size_t private_key_len;
    hestia_webtransport_authorize authorize;
} hestia_webtransport_options;

enum {
    HESTIA_WEBTRANSPORT_OK = 0,
    HESTIA_WEBTRANSPORT_INVALID_ARGUMENT = 1,
    HESTIA_WEBTRANSPORT_INVALID_IDENTITY = 2,
    HESTIA_WEBTRANSPORT_BIND_FAILED = 3,
    HESTIA_WEBTRANSPORT_THREAD_FAILED = 4,
    HESTIA_WEBTRANSPORT_MEDIA_QUEUE_FULL = 5,
    HESTIA_WEBTRANSPORT_MEDIA_SOURCE_CLOSED = 6,
    HESTIA_WEBTRANSPORT_MEDIA_OWNER_DENIED = 7,
};

/* Inputs must be live through start. The output slots must be writable and
 * disjoint from each other and the inputs. Outputs are written only on success.
 * Port zero lets the OS assign a port. */
uint32_t hestia_webtransport_start(const hestia_webtransport_options *options,
                                  hestia_webtransport_handle **handle,
                                  uint16_t *bound_port);

/* Consume a handle exactly once and wait for all callbacks to finish.
 * A null handle is accepted. */
void hestia_webtransport_stop(hestia_webtransport_handle *handle);


typedef struct hestia_webtransport_browser_handle hestia_webtransport_browser_handle;

/* Return 1 to allow a proved browser key on the given route. The key is a
 * 65-byte uncompressed P-256 point. The UTF-8 peer includes its port. Both
 * buffers are borrowed through the call. The callback must remain callable
 * until browser_stop returns and must not throw or call start/stop. */
typedef uint8_t (*hestia_webtransport_authorize_browser)(
    const uint8_t *public_key, size_t public_key_len, const char *peer, size_t peer_len);

typedef struct {
    const char *bind_ip;
    uint16_t port;
    const uint8_t *certificate_pem;
    size_t certificate_len;
    const uint8_t *private_key_pem;
    size_t private_key_len;
    const char *origin;
    hestia_webtransport_authorize_browser authorize;
} hestia_webtransport_browser_options;

enum { HESTIA_WEBTRANSPORT_BROWSER_HASH_BYTES = 32 };

typedef struct {
    uint16_t port;
    uint8_t certificate_hash[HESTIA_WEBTRANSPORT_BROWSER_HASH_BYTES];
} hestia_webtransport_browser_endpoint;

/* Start the dedicated browser status endpoint with one short-lived TLS leaf.
 * IP and origin are NUL-terminated. Inputs remain live through start. Output
 * slots must be writable and disjoint from each other and from the inputs.
 * Outputs are written only on success. Port zero requests an ephemeral port. */
uint32_t hestia_webtransport_browser_start(const hestia_webtransport_browser_options *options,
                                          hestia_webtransport_browser_handle **handle,
                                          hestia_webtransport_browser_endpoint *endpoint);

typedef struct {
    const char *url;
    const uint8_t *certificate_pem;
    size_t certificate_len;
    const uint8_t *private_key_pem;
    size_t private_key_len;
} hestia_webtransport_browser_websocket_options;

enum { HESTIA_WEBTRANSPORT_WEBSOCKET_UNAVAILABLE = 8 };

/* Also attempt WSS on the TCP port from a wss:// URL ending in the browser
 * control path. The WSS TLS identity is separate from the pinned QUIC leaf.
 * On QUIC success this reports the WSS startup status separately. A WSS
 * configuration, TLS, bind or build error leaves QUIC available.
 * The URL is NUL-terminated. The options, buffers, and output slots obey
 * the original browser_start lifetime and disjointness requirements. */
uint32_t hestia_webtransport_browser_start_with_websocket(
    const hestia_webtransport_browser_options *options,
    const hestia_webtransport_browser_websocket_options *websocket,
    hestia_webtransport_browser_handle **handle,
    hestia_webtransport_browser_endpoint *endpoint,
    uint32_t *websocket_status);

/* Consume a handle exactly once and wait for all browser callbacks. A null
 * handle is accepted. Call from outside the listener's callback thread. */
void hestia_webtransport_browser_stop(hestia_webtransport_browser_handle *handle);


enum {
    HESTIA_WEBTRANSPORT_VIDEO = 1,
    HESTIA_WEBTRANSPORT_OPUS = 2,
    HESTIA_WEBTRANSPORT_MEDIA_TICKET_BYTES = 16,
};

/* Submit each picture as VIDEO_KEYFRAME or VIDEO_DELTA, in any format. A
 * decoder can start at a keyframe and show every picture after it. After a
 * loss the QUIC sender drops deltas until the next keyframe. VIDEO is for a
 * host that does not know. The sender then recognises H.264 keyframes only.
 * These are macros, so a host can test whether its adapter has them. */
#define HESTIA_WEBTRANSPORT_VIDEO_KEYFRAME 3
#define HESTIA_WEBTRANSPORT_VIDEO_DELTA 4

typedef struct {
    uint8_t bytes[HESTIA_WEBTRANSPORT_MEDIA_TICKET_BYTES];
} hestia_webtransport_media_ticket;

/* Call after verifying the launch owner's permissions. certificate_der is
 * the owner's verified leaf. Deliver the ticket in the authenticated launch
 * response. A ticket is usable once before it expires. Outputs are written
 * only on success. The handle and certificate must stay live through the
 * call and the output slots must be disjoint and writable. Prepare and cancel
 * must be serialized against listener shutdown. */
uint32_t hestia_webtransport_prepare_media(const hestia_webtransport_handle *handle,
                                          const uint8_t *certificate_der, size_t certificate_len,
                                          hestia_webtransport_media_ticket *ticket,
                                          hestia_webtransport_media_source **source);

/* Cancel a pending offer. Returns 1 if an offer was removed. */
uint8_t hestia_webtransport_cancel_media(const hestia_webtransport_handle *handle,
                                        const hestia_webtransport_media_ticket *ticket);

/* Prepare an offer only after authorizing a launch for the enrolled browser
 * key. Pass the key as a 65-byte uncompressed P-256 point. The listener checks
 * the recipient's current policy at attach and while sending. Inputs must
 * remain live and the output slots must be aligned, writable and disjoint.
 * Serialize prepare and cancel against the browser listener's shutdown. */
uint32_t hestia_webtransport_browser_prepare_media(const hestia_webtransport_browser_handle *handle,
                                                   const uint8_t *public_key, size_t public_key_len,
                                                   hestia_webtransport_media_ticket *ticket,
                                                   hestia_webtransport_media_source **source);

uint8_t hestia_webtransport_browser_cancel_media(const hestia_webtransport_browser_handle *handle,
                                                 const hestia_webtransport_media_ticket *ticket);

/* Consume the source exactly once, even after listener shutdown. Serialize
 * release against every operation on the source. An attached receiver can
 * drain accepted packets. */
void hestia_webtransport_release_source(hestia_webtransport_media_source *source);

/* Return 1 once for a pending keyframe request. Keep the source live through
 * the call and serialize against source release. A null source returns 0. */
uint8_t hestia_webtransport_take_keyframe_request(const hestia_webtransport_media_source *source);

typedef struct {
    uint16_t buttons;
    uint8_t triggers[2];
    int16_t sticks[4];
} hestia_webtransport_gamepad_snapshot;

enum {
    HESTIA_WEBTRANSPORT_GAMEPAD_IDLE = 0,
    HESTIA_WEBTRANSPORT_GAMEPAD_STATE = 1,
    HESTIA_WEBTRANSPORT_GAMEPAD_DISCONNECTED = 2,
    HESTIA_WEBTRANSPORT_GAMEPAD_ENDED = 3,
};

/* The source must live through the call. Null means the launch cannot
 * create another consumer. The consumer is owned independently of the source. */
hestia_webtransport_gamepad_input *hestia_webtransport_enable_gamepad(
    const hestia_webtransport_media_source *source);

/* Poll without waiting for the network. The output is written for
 * GAMEPAD_STATE only. Serialize calls on the same consumer. */
uint8_t hestia_webtransport_poll_gamepad(hestia_webtransport_gamepad_input *input,
                                       hestia_webtransport_gamepad_snapshot *snapshot);

/* Consume the handle exactly once. Serialize release against polling.
 * Null is accepted. The host must release its own device separately. */
void hestia_webtransport_release_gamepad(hestia_webtransport_gamepad_input *input);

typedef struct {
    uint64_t queued;
    uint64_t rejected_full;
    uint64_t submitted;
    uint64_t waited_datagrams;
    uint64_t queue_total_us;
    uint64_t queue_max_us;
    uint64_t submission_total_us;
    uint64_t submission_max_us;
} hestia_webtransport_track_sender_stats;

typedef struct {
    hestia_webtransport_track_sender_stats video;
    hestia_webtransport_track_sender_stats opus;
} hestia_webtransport_media_sender_stats;

/* Sample per-track sender counters. Timing covers complete units submitted
 * to Quinn. Keep source and the disjoint output live through the call. */
uint32_t hestia_webtransport_get_sender_stats(const hestia_webtransport_media_source *source,
                                             hestia_webtransport_media_sender_stats *stats);

typedef void (*hestia_webtransport_release_media)(void *context);

typedef struct {
    const uint8_t *data;
    size_t len;
    void *context;
    hestia_webtransport_release_media release;
} hestia_webtransport_media_buffer;

/* Submit on a live session source without waiting for the network. Source
 * and descriptor stay live through return. On success the immutable data is
 * released exactly once by the callback, possibly before this call returns.
 * On error the caller still owns the data. The descriptor must be separate
 * from the data, which must be readable on the sender thread. The release
 * callback and context must be valid on any thread. The callback must not
 * throw or stop the listener from its callback thread. */
uint32_t hestia_webtransport_submit_media(const hestia_webtransport_media_source *source,
                                         uint8_t kind, uint32_t sequence,
                                         uint64_t timestamp_us,
                                         const hestia_webtransport_media_buffer *buffer);

#ifdef __cplusplus
}
#endif

#endif
