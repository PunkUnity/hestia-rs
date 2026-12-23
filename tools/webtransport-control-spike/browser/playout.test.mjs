import assert from "node:assert/strict";
import test from "node:test";

import { createVideoPlayout } from "./playout.mjs";

function fixture(maxPending) {
    const submitted = [];
    const drawn = [];
    let now = 0;
    let resets = 0;
    let output;
    const decoder = {
        state: "unconfigured",
        configure() { this.state = "configured"; },
        decode(chunk) {
            assert.equal(this.state, "configured");
            submitted.push(chunk);
        },
        reset() {
            this.state = "unconfigured";
            resets++;
            submitted.length = 0;
        },
        close() { this.state = "closed"; },
        get decodeQueueSize() { return submitted.length; },
        async flush() {
            while (submitted.length) drawNext();
        }
    };
    function drawNext() {
        const { timestamp } = submitted.shift();
        output({ timestamp, close() {} });
    }
    const playout = createVideoPlayout({
        width: 1920, height: 1080, maxPending,
        draw: frame => drawn.push(frame.timestamp)
    }, {
        createDecoder: callbacks => {
            output = callbacks.output;
            return decoder;
        },
        createChunk: chunk => chunk,
        now: () => ++now
    });
    return {
        playout,
        drawn,
        drawNext,
        resets: () => resets,
        send: (index, keyframe = false) => playout.frame(index, Math.round(index * 1_000_000 / 60), Uint8Array.of(keyframe ? 0 : 1), keyframe)
    };
}

test("a saturated playout resumes at a keyframe even after queue space returns", async () => {
    const f = fixture(2);
    f.send(0, true);
    f.send(1);
    f.send(2);
    f.drawNext();
    f.send(3);
    f.send(4, true);
    const stats = await f.playout.finish();
    assert.deepEqual(f.drawn, [0, 16_667, 66_667]);
    assert.equal(stats.receivedFrames, 5);
    assert.equal(stats.playoutDrops, 2);
    assert.equal(stats.peakPending, 2);
    assert.equal(f.resets(), 0);
});

test("a new keyframe can replace queued work without exceeding the cap", async () => {
    const f = fixture(2);
    f.send(0, true);
    f.send(1);
    f.send(2, true);
    f.send(3);
    const stats = await f.playout.finish();
    assert.deepEqual(f.drawn, [33_333, 50_000]);
    assert.equal(stats.playoutDrops, 2);
    assert.equal(stats.peakPending, 2);
    assert.equal(f.resets(), 1);
});

test("the uncapped comparison decodes all complete input frames", async () => {
    const f = fixture(null);
    f.send(0, true);
    f.send(1);
    f.send(2);
    const stats = await f.playout.finish();
    assert.equal(stats.frames, 3);
    assert.equal(stats.playoutDrops, 0);
    assert.equal(stats.peakPending, 3);
});

test("decoding preserves nonuniform source timestamps", async () => {
    const f = fixture(null);
    f.playout.frame(0, 120_000, Uint8Array.of(0), true);
    f.playout.frame(1, 203_333, Uint8Array.of(1), false);
    const stats = await f.playout.finish();
    assert.deepEqual(f.drawn, [120_000, 203_333]);
    assert.equal(stats.firstSourceUs, 120_000);
    assert.equal(stats.longestSourceGapUs, 83_333);
});
