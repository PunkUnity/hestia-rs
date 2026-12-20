import { createVideoPlayout } from "./playout.mjs";
import { createRealtimeProbe } from "./realtime.mjs";
import { drawVideoFrame } from "./realtime-video.mjs";
import { createWorkerPlayout } from "./worker-playout.mjs";

const SAMPLE_RATE = 48_000;
const MAX_OPUS_PACKET_US = 120_000;
const SILK_FRAME_DURATIONS_US = [10_000, 20_000, 40_000, 60_000];

// RFC 6716 table of contents. WebCodecs still validates the encoded frames.
export function opusPacketDurationUs(packet) {
    const toc = packet[0];
    if (toc === undefined) return undefined;
    const config = toc >>> 3;
    const code = toc & 3;
    if (code >= 2 && packet.length < 2) return undefined;
    const frames = code === 3 ? packet[1] & 63 : code === 0 ? 1 : 2;
    let frameUs;
    if (config < 12) {
        frameUs = SILK_FRAME_DURATIONS_US[config & 3];
    } else if (config < 16) {
        frameUs = 10_000 << (config & 1);
    } else {
        frameUs = 2500 << (config & 3);
    }
    const durationUs = frames * frameUs;
    return durationUs > 0 && durationUs <= MAX_OPUS_PACKET_US ? durationUs : undefined;
}
// Raw stereo GameStream Opus carries no container pre-skip or gain.
const OPUS_HEAD = Uint8Array.of(
    79, 112, 117, 115, 72, 101, 97, 100, 1, 2, 0, 0, 128, 187, 0, 0, 0, 0, 0,
);

function annexBCodec(data) {
    for (let index = 2; index + 4 < data.length; index++) {
        if (data[index - 2] === 0 && data[index - 1] === 0 && data[index] === 1 &&
            (data[index + 1] & 0x1f) === 7) {
            const profile = data.subarray(index + 2, index + 5);
            return "avc1." + Array.from(profile, byte => byte.toString(16).padStart(2, "0")).join("");
        }
    }
    throw new Error("The first H.264 access unit has no SPS");
}

export async function createPairedPlayout(canvas, videoWorker, audioWorklet) {
    const surface = videoWorker ? null : canvas.getContext("2d");
    if (!surface && !videoWorker) throw new Error("Could not open the video canvas");
    const realtime = await createRealtimeProbe(surface && (frame => {
        canvas.hidden = false;
        drawVideoFrame(surface, frame);
    }), audioWorklet);
    let worker;
    let video;
    let audio;
    let audioError;
    let audioDecoded = 0;
    let audioDecodeDrops = 0;
    let audioExpiredBeforeDecode = 0;
    let peakAudioDecodeQueue = 0;
    let originUs;
    try {
        if (videoWorker) worker = await createWorkerPlayout(canvas, null, 32, realtime.anchor);
        audio = new AudioDecoder({
            error: error => { audioError = error; },
            output: data => {
                try {
                    const channels = Array.from({ length: data.numberOfChannels }, (_, planeIndex) => {
                        const samples = new Float32Array(data.numberOfFrames);
                        data.copyTo(samples, { planeIndex, format: "f32-planar" });
                        return samples;
                    });
                    realtime.audio(Math.round(data.timestamp * SAMPLE_RATE / 1_000_000), ...channels);
                    audioDecoded++;
                } catch (error) {
                    audioError = error;
                } finally {
                    data.close();
                }
            },
        });
        audio.configure({
            codec: "opus", sampleRate: SAMPLE_RATE, numberOfChannels: 2, description: OPUS_HEAD,
        });
    } catch (error) {
        worker?.close();
        if (audio && audio.state !== "closed") audio.close();
        await realtime.close();
        throw error;
    }

    function start(timestampUs) {
        originUs ??= timestampUs;
        realtime.startClock(originUs);
    }

    return {
        video(sequence, timestampUs, payload, keyframe) {
            let codec;
            if (!video) {
                if (!keyframe) throw new Error("H.264 playback requires an initial IDR");
                codec = annexBCodec(payload);
                video = worker ?? createVideoPlayout({
                    codec, maxPending: 32, draw: () => {}, onFrame: realtime.video,
                });
                canvas.hidden = false;
            }
            start(timestampUs);
            if (worker) worker.frame(sequence, timestampUs, payload, keyframe, codec);
            else video.frame(sequence, timestampUs, payload, keyframe);
        },
        audio(timestampUs, payload) {
            if (audioError) throw audioError;
            start(timestampUs);
            if (audioWorklet) {
                const durationUs = opusPacketDurationUs(payload) ?? MAX_OPUS_PACKET_US;
                if ((timestampUs + durationUs) / 1000 <= realtime.playbackMs()) {
                    audioExpiredBeforeDecode++;
                    return;
                }
            }
            if (audio.decodeQueueSize >= 32) {
                audioDecodeDrops++;
                return;
            }
            audio.decode(new EncodedAudioChunk({ type: "key", timestamp: timestampUs, data: payload }));
            peakAudioDecodeQueue = Math.max(peakAudioDecodeQueue, audio.decodeQueueSize);
        },
        async finish() {
            await audio.flush();
            if (audioError) throw audioError;
            const result = await video?.finish();
            const decode = worker ? result?.media : result;
            const videoDecode = decode && {
                frames: decode.frames,
                playoutDrops: decode.playoutDrops,
                outputP95Ms: decode.frameReadyToDecoderOutputP95Ms,
                peakPending: decode.peakPending,
            };
            return {
                videoWorker, audioWorklet, originUs, audioDecoded, audioDecodeDrops,
                audioExpiredBeforeDecode, peakAudioDecodeQueue, videoDecode,
                ...await realtime.finish(worker ? result?.video : undefined),
            };
        },
        async close() {
            (worker ?? video)?.close();
            if (audio.state !== "closed") audio.close();
            await realtime.close();
        },
    };
}
