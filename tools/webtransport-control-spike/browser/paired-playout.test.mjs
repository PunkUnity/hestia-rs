import assert from "node:assert/strict";
import test from "node:test";
import { opusPacketDurationUs } from "./paired-playout.mjs";

function packet(config, code, ...rest) {
    return Uint8Array.of((config << 3) | code, ...rest);
}

test("reads SILK, hybrid, and CELT packet durations", () => {
    for (const [config, duration] of [
        [0, 10_000], [1, 20_000], [2, 40_000], [3, 60_000], [11, 60_000],
        [12, 10_000], [13, 20_000], [14, 10_000], [15, 20_000],
        [16, 2_500], [17, 5_000], [18, 10_000], [19, 20_000], [31, 20_000],
    ]) {
        assert.equal(opusPacketDurationUs(packet(config, 0, 0)), duration);
    }
});

test("accounts for multi-frame packets up to the Opus limit", () => {
    assert.equal(opusPacketDurationUs(packet(17, 1, 0, 0)), 10_000);
    assert.equal(opusPacketDurationUs(packet(17, 2, 1, 0, 0, 0)), 10_000);
    assert.equal(opusPacketDurationUs(packet(19, 3, 6)), 120_000);
    assert.equal(opusPacketDurationUs(packet(19, 3, 0xc3)), 60_000);
});

test("returns no duration for a missing, truncated, or invalid header", () => {
    for (const malformed of [
        Uint8Array.of(), packet(17, 2), packet(17, 3), packet(17, 3, 0),
        packet(19, 3, 7), packet(19, 3, 0xff),
    ]) {
        assert.equal(opusPacketDurationUs(malformed), undefined);
    }
});
