import assert from "node:assert/strict";
import test from "node:test";
import { createRealtimeVideo } from "./realtime-video.mjs";

function frame(timestamp, closed) {
    return {
        timestamp,
        clone: () => ({ timestamp, close: () => closed.push(timestamp) })
    };
}

test("draws the latest due frame and retains future frames", () => {
    const closed = [];
    const drawn = [];
    let now = 8;
    const video = createRealtimeVideo(frame => drawn.push(frame.timestamp), () => now);
    for (const timestamp of [0, 8000, 16000]) video.enqueue(frame(timestamp, closed));
    video.tick();
    assert.deepEqual(drawn, [8000]);
    assert.deepEqual(closed, [0, 8000]);
    assert.equal(video.pending, 1);
    now = 20;
    video.tick();
    assert.deepEqual(video.stats(), {
        videoDrawn: 2,
        videoDropped: 1,
        peakVideoPending: 3,
        firstVideoDrawMs: 8,
        videoDrawDelayP95Ms: 4
    });
});

test("bounds retained video frames and releases them on shutdown", () => {
    const closed = [];
    const video = createRealtimeVideo(() => {}, () => 0);
    for (let index = 0; index < 38; index++) video.enqueue(frame(index, closed));
    assert.equal(video.pending, 32);
    assert.equal(video.stats().videoDropped, 6);
    assert.deepEqual(closed, [0, 1, 2, 3, 4, 5]);
    video.close();
    assert.equal(closed.length, 38);
    assert.equal(video.pending, 0);
});
