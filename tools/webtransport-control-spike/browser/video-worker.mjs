import { createVideoPlayout } from "./playout.mjs";
import { createRealtimeVideo, drawVideoFrame } from "./realtime-video.mjs";

let clock;
let playout;
let video;
let tickId;
let finish;
let maxPending;
let failed = false;

function nowMs() {
    return clock.playbackMs + (performance.timeOrigin + performance.now() - clock.sampledAtMs);
}

function fail(error) {
    failed = true;
    cancelAnimationFrame(tickId);
    video?.close();
    postMessage({ type: "error", message: String(error) });
}

function tick() {
    try {
        video.tick();
        if (finish && !video.pending) {
            postMessage({ type: "finished", media: finish, video: video.stats() });
        } else {
            tickId = requestAnimationFrame(tick);
        }
    } catch (error) {
        fail(error);
    }
}

function configure(codec, width, height) {
    return createVideoPlayout({
        width, height, codec, maxPending, draw: () => {}, onFrame: video.enqueue,
    });
}

self.onmessage = async ({ data: message }) => {
    if (failed) return;
    try {
        if (message.type === "init") {
            const surface = message.canvas.getContext("2d");
            if (!surface) throw new Error("Could not open the video worker canvas");
            video = createRealtimeVideo(frame => drawVideoFrame(surface, frame), nowMs);
            maxPending = message.maxPending;
            if (message.codec) playout = configure(message.codec, message.canvas.width, message.canvas.height);
            postMessage({ type: "ready" });
        } else if (message.type === "frame") {
            clock = message.clock;
            if (!playout) {
                if (!message.codec || !message.keyframe) throw new Error("Video worker needs a codec and initial keyframe");
                playout = configure(message.codec);
            }
            if (tickId === undefined) tickId = requestAnimationFrame(tick);
            playout.frame(message.index, message.timestampUs, message.payload, message.keyframe,
                clock.sampledAtMs - performance.timeOrigin);
        } else if (message.type === "finish") {
            clock = message.clock;
            finish = await playout.finish();
        }
    } catch (error) {
        fail(error);
    }
};
