import assert from "node:assert/strict";
import test from "node:test";
import { createPairedPlayout } from "./paired-playout.mjs";

test("skips expired Opus and schedules decoded blocks at their source times", async t => {
    const submitted = [];
    const scheduled = [];
    let output;
    let now = 0;
    class AudioContext {
        sampleRate = 48_000;
        sinkId = { type: "none" };
        get currentTime() { return now; }
        async resume() {}
        async close() {}
        createAnalyser() { return { connect() {} }; }
        createBufferSource() {
            return { connect() {}, start(time) { scheduled.push(time); } };
        }
        createBuffer(_channels, frames, sampleRate) {
            return { duration: frames / sampleRate, copyToChannel() {} };
        }
    }
    class AudioDecoder {
        state = "configured";
        decodeQueueSize = 0;
        constructor(callbacks) { output = callbacks.output; }
        configure() {}
        decode({ timestamp }) { submitted.push(timestamp); }
        close() { this.state = "closed"; }
    }
    class EncodedAudioChunk {
        constructor({ timestamp }) { this.timestamp = timestamp; }
    }
    const globals = {
        AudioContext,
        AudioDecoder,
        EncodedAudioChunk,
        requestAnimationFrame: () => 1,
        cancelAnimationFrame: () => {},
    };
    for (const [name, value] of Object.entries(globals)) {
        const descriptor = Object.getOwnPropertyDescriptor(globalThis, name);
        t.after(() => {
            if (descriptor) Object.defineProperty(globalThis, name, descriptor);
            else delete globalThis[name];
        });
        Object.defineProperty(globalThis, name, { value, configurable: true });
    }
    const playout = await createPairedPlayout({ getContext: () => ({}) }, false, false);
    try {
        const packet = Uint8Array.of(1);
        playout.audio(1_000_000, packet);
        now = 0.375;
        playout.audio(1_100_000, packet);
        playout.audio(1_125_000, packet);
        playout.audio(1_130_000, packet);
        assert.deepEqual(submitted, [1_000_000, 1_125_000, 1_130_000]);

        for (const timestamp of [1_000_000, 1_005_000, 1_010_000]) {
            output({ timestamp, numberOfChannels: 2, numberOfFrames: 240, copyTo() {}, close() {} });
        }
        assert.deepEqual(scheduled.map(time => Math.round(time * 48_000)), [18_000, 18_240]);
    } finally {
        await playout.close();
    }
});
