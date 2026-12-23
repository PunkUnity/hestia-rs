import assert from "node:assert/strict";
import test from "node:test";
import { createPairedPlayout } from "./paired-playout.mjs";

test("keeps expired Opus out of the buffer-source decoder queue", async t => {
    const submitted = [];
    let now = 0;
    class AudioContext {
        sampleRate = 48_000;
        sinkId = { type: "none" };
        get currentTime() { return now; }
        async resume() {}
        async close() {}
        createAnalyser() { return { connect() {} }; }
    }
    class AudioDecoder {
        state = "configured";
        decodeQueueSize = 0;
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
    } finally {
        await playout.close();
    }
});
