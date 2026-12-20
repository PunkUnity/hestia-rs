import assert from "node:assert/strict";
import { test } from "node:test";
import { receiveReliableMedia } from "./reliable-media.mjs";

const encoder = new TextEncoder();

function readable(chunks) {
    return new ReadableStream({
        start(controller) {
            for (const chunk of chunks) controller.enqueue(chunk);
            controller.close();
        },
    });
}

function record(sequence, timestamp, payload) {
    const bytes = new Uint8Array(16 + payload.length);
    const header = new DataView(bytes.buffer);
    header.setUint32(0, payload.length);
    header.setUint32(4, sequence);
    header.setBigUint64(8, BigInt(timestamp));
    bytes.set(payload, 16);
    return bytes;
}

function session({ wrongPin = false, response = "READY", videoRows, audioRows } = {}) {
    const writes = [];
    const pin = new Uint8Array(32).fill(7);
    const prefix = encoder.encode("hestia/browser/auth/v1\0");
    const challenge = new Uint8Array(prefix.length + 64);
    challenge.set(prefix);
    challenge.set(pin, prefix.length);
    if (wrongPin) challenge[prefix.length] ^= 1;
    const writable = name => new WritableStream({
        write(chunk) { writes.push([name, chunk]); },
    });
    const idr = Uint8Array.of(0, 0, 0, 1, 5, 0);
    const delta = Uint8Array.of(0, 0, 1, 1, 0);
    const video = readable([Uint8Array.of(86), ...(videoRows ?? [
        record(10, 101, idr), record(12, 103, delta), record(13, 104, idr),
    ])]);
    const opus = readable([Uint8Array.of(65), ...(audioRows ?? [
        record(50, 201, Uint8Array.of(42)), record(52, 203, Uint8Array.of(43)),
    ])]);
    const bridge = {
        protocol: "hestia-v2",
        createUnidirectionalStream: async () => writable("key"),
        incomingBidirectionalStreams: readable([{
            readable: readable([challenge.subarray(0, 18), challenge.subarray(18)]),
            writable: writable("proof"),
        }]),
        createBidirectionalStream: async () => ({
            readable: readable([encoder.encode(response)]),
            writable: writable("ticket"),
        }),
        incomingUnidirectionalStreams: readable([opus, video]),
    };
    const videoOutput = [];
    const audioOutput = [];
    const gaps = [];
    let attached = false;
    const options = {
        publicKey: new Uint8Array(65),
        certificatePin: pin,
        sign: async () => new Uint8Array(64),
        ticket: new Uint8Array(16),
        onReady: () => { attached = true; },
        onVideo: (seq, ts, payload, keyframe) => videoOutput.push([seq, ts, keyframe]),
        onAudio: (seq, ts, payload) => audioOutput.push([seq, ts, payload[0]]),
        onAudioGap: count => gaps.push(count),
        stop: new Promise(() => {}),
    };
    return { bridge, writes, options, videoOutput, audioOutput, gaps, attached: () => attached };
}

test("claims the ticket once and resumes video at an IDR after a sequence gap", async () => {
    const fixture = session();
    await receiveReliableMedia(fixture.bridge, fixture.options);
    assert.deepEqual(fixture.writes.map(([kind]) => kind), ["key", "proof", "ticket"]);
    assert.deepEqual(fixture.videoOutput, [[10, 101, true], [13, 104, true]]);
    assert.deepEqual(fixture.audioOutput, [[50, 201, 42], [52, 203, 43]]);
    assert.deepEqual(fixture.gaps, [1]);
    assert.equal(fixture.attached(), true);
});

test("rejects a mismatched challenge pin before signing or claiming media", async () => {
    const fixture = session({ wrongPin: true });
    await assert.rejects(receiveReliableMedia(fixture.bridge, fixture.options), /Invalid browser authentication challenge/);
    assert.deepEqual(fixture.writes.map(([kind]) => kind), ["key"]);
});

test("a denied ticket never starts the media callbacks", async () => {
    const fixture = session({ response: "DENIED" });
    await assert.rejects(receiveReliableMedia(fixture.bridge, fixture.options), /offer denied/);
    assert.deepEqual(fixture.writes.map(([kind]) => kind), ["key", "proof", "ticket"]);
    assert.equal(fixture.attached(), false);
});

test("rejects malformed media headers before reading their payload", async () => {
    const header = new Uint8Array(16);
    new DataView(header.buffer).setUint32(0, 0xffffffff);
    const fixture = session({ videoRows: [header] });
    await assert.rejects(receiveReliableMedia(fixture.bridge, fixture.options), /Invalid browser media record/);
    assert.deepEqual(fixture.videoOutput, []);
});
