import assert from "node:assert/strict";
import test from "node:test";
import { AudioFrameQueue } from "./realtime-audio-worklet.mjs";

const planar = (left, right) => [Float32Array.from(left), Float32Array.from(right)];
const silent = size => [new Float32Array(size), new Float32Array(size)];

test("renders both channels across quantum boundaries and keeps gaps silent", () => {
    const queue = new AudioFrameQueue();
    queue.add(2, planar([1, 2, 3], [-1, -2, -3]));
    queue.add(7, planar([4], [-4]));
    const first = silent(4);
    assert.equal(queue.render(0, first), 0);
    assert.deepEqual(first, planar([0, 0, 1, 2], [0, 0, -1, -2]));
    const second = silent(4);
    assert.equal(queue.render(4, second), 2);
    assert.deepEqual(second, planar([3, 0, 0, 4], [-3, 0, 0, -4]));
    assert.deepEqual(queue.stats(), {
        audioScheduled: 2,
        audioMissed: 0,
        audioTrimmedFrames: 0,
        audioPlayedFrames: 4,
        audioPeakPending: 2,
        onsetFrame: 2,
    });
});

test("drops fully late audio and trims a partial block to the live timeline", () => {
    const queue = new AudioFrameQueue();
    queue.add(1, planar([1], [-1]));
    queue.add(3, planar([1, 2, 3, 4], [-1, -2, -3, -4]));
    const output = silent(4);
    assert.equal(queue.render(5, output), 2);
    assert.deepEqual(output, planar([3, 4, 0, 0], [-3, -4, 0, 0]));
    assert.deepEqual(queue.stats(), {
        audioScheduled: 1,
        audioMissed: 1,
        audioTrimmedFrames: 2,
        audioPlayedFrames: 2,
        audioPeakPending: 2,
        onsetFrame: 5,
    });
});

test("preserves an earlier block when timestamps overlap and bounds the queue", () => {
    const queue = new AudioFrameQueue();
    queue.add(0, planar([1, 2], [-1, -2]));
    queue.add(1, planar([3, 4], [-3, -4]));
    const output = silent(4);
    assert.equal(queue.render(0, output), 2);
    assert.deepEqual(output, planar([1, 2, 4, 0], [-1, -2, -4, 0]));
    assert.equal(queue.stats().audioTrimmedFrames, 1);

    for (let block = 0; block < 128; block++) {
        assert.ok(queue.add(10 + block, planar([1], [-1])));
    }
    assert.equal(queue.add(138, planar([2], [-2])), false);
    assert.equal(queue.stats().audioMissed, 1);
    assert.equal(queue.stats().audioPeakPending, 128);
});
