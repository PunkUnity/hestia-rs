import assert from "node:assert/strict";
import test from "node:test";
import { connectBrowserTransport } from "./transport-race.mjs";

function attempt() {
    const ready = Promise.withResolvers();
    const closed = Promise.withResolvers();
    let closeCalls = 0;
    return {
        ready: ready.promise,
        closed: closed.promise,
        close() { closeCalls++; closed.resolve(); },
        resolve: ready.resolve,
        reject: ready.reject,
        closeBeforeReady: closed.resolve,
        get closeCalls() { return closeCalls; },
    };
}

function race(quic, websocket, fallbackDelayMs = 1000, timeoutMs = 1000) {
    return connectBrowserTransport({ quic, websocket, fallbackDelayMs, timeoutMs });
}

test("ready QUIC wins without starting the delayed fallback", async () => {
    const quic = attempt();
    const selected = race(() => quic, () => assert.fail("fallback must remain unopened"));
    quic.resolve();
    assert.equal((await selected).kind, "quic");
    assert.equal(quic.closeCalls, 0);
});

test("a ready fallback closes QUIC while its readiness is pending", async () => {
    const quic = attempt();
    const websocket = attempt();
    const selected = race(() => quic, () => websocket, 0);
    websocket.resolve();
    assert.equal((await selected).kind, "websocket");
    assert.equal(quic.closeCalls, 1);
    assert.equal(websocket.closeCalls, 0);
    quic.reject(new Error("late QUIC failure"));
});

test("an early QUIC error starts WSS immediately", async () => {
    const quic = attempt();
    const websocket = attempt();
    const selected = race(() => quic, () => websocket, 60_000);
    quic.reject(new Error("QUIC unavailable"));
    websocket.resolve();
    assert.equal((await selected).kind, "websocket");
});

test("fallback close before ready still leaves the QUIC attempt available", async () => {
    const quic = attempt();
    const websocket = attempt();
    const launched = Promise.withResolvers();
    const selected = race(() => quic, () => { launched.resolve(); return websocket; }, 0);
    await launched.promise;
    websocket.closeBeforeReady();
    await Promise.resolve();
    websocket.resolve();
    quic.resolve();
    assert.equal((await selected).kind, "quic");
    assert.equal(websocket.closeCalls, 1);
});

test("an overall deadline closes both pending attempts", async () => {
    const quic = attempt();
    const websocket = attempt();
    await assert.rejects(race(() => quic, () => websocket, 0, 30), /timed out/);
    assert.equal(quic.closeCalls, 1);
    assert.equal(websocket.closeCalls, 1);
});

test("no approved fallback is invented", async () => {
    const quic = attempt();
    const selected = race(() => quic, undefined);
    quic.reject(new Error("QUIC unavailable"));
    await assert.rejects(selected, AggregateError);
    await assert.rejects(race(undefined, undefined), /No approved browser transport/);
});

test("unsupported QUIC permits the supplied WSS transport", async () => {
    const websocket = attempt();
    const selected = race(undefined, () => websocket);
    websocket.resolve();
    assert.equal((await selected).kind, "websocket");
});
