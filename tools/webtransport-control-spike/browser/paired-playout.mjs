import { createVideoPlayout } from "./playout.mjs";
import { createRealtimeProbe } from "./realtime.mjs";
import { drawVideoFrame } from "./realtime-video.mjs";
import { createWorkerPlayout } from "./worker-playout.mjs";

const SAMPLE_RATE = 48_000;
const MAX_PENDING_OPUS_PACKETS = 32;
// A legal Opus packet cannot span more than 120 ms.
const MAX_OPUS_PACKET_MS = 120;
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
    const submittedAudioTimes = [];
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
                    // WebCodecs can return a continuous PCM timeline across
                    // missing input packets. Use the submitted source time.
                    const timestampUs = submittedAudioTimes.shift();
                    if (timestampUs === undefined) throw new Error("unexpected Opus decoder output");
                    const channels = Array.from({ length: data.numberOfChannels }, (_, planeIndex) => {
                        const samples = new Float32Array(data.numberOfFrames);
                        data.copyTo(samples, { planeIndex, format: "f32-planar" });
                        return samples;
                    });
                    realtime.audio(timestampUs, ...channels);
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
            // The worklet can render part of a late block. Buffer sources
            // discard the whole block once its start time has passed.
            const expired = audioWorklet
                ? timestampUs / 1000 + MAX_OPUS_PACKET_MS <= realtime.playbackMs()
                : realtime.audioStartPassed(timestampUs);
            if (expired) {
                audioExpiredBeforeDecode++;
                return;
            }
            if (submittedAudioTimes.length >= MAX_PENDING_OPUS_PACKETS) {
                audioDecodeDrops++;
                return;
            }
            audio.decode(new EncodedAudioChunk({ type: "key", timestamp: timestampUs, data: payload }));
            submittedAudioTimes.push(timestampUs);
            peakAudioDecodeQueue = Math.max(peakAudioDecodeQueue, audio.decodeQueueSize);
        },
        async finish() {
            await audio.flush();
            if (audioError) throw audioError;
            if (submittedAudioTimes.length !== 0) throw new Error("Opus decoder returned incomplete audio");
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
