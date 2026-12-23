import assert from "node:assert/strict";
import test from "node:test";
import { createGamepadFeed, standardState } from "./gamepad.mjs";

const buttons = Array.from({ length: 17 }, () => ({ value: 0, pressed: false }));
const pad = { index: 0, connected: true, mapping: "standard", buttons, axes: [-1, -1, 1, 1] };

test("maps standard buttons, triggers and stick polarity to GameStream", () => {
    const pressed = pad.buttons.map((button, index) => (
        [0, 9, 12, 16].includes(index) ? { value: 1, pressed: true } : button
    ));
    pressed[6] = { value: 0.5, pressed: true };
    pressed[7] = { value: 1, pressed: true };
    assert.deepEqual(
        [...standardState({ ...pad, buttons: pressed })],
        [0x1411, 128, 255, -32768, 32767, 32767, -32768],
    );
});

test("disconnects on blur and preserves changes for the next pull", async t => {
    let tick;
    let focused = true;
    let pads = [pad];
    const document = Object.assign(new EventTarget(), { visibilityState: "visible", hasFocus: () => focused });
    const window = new EventTarget();
    const globals = {
        document, window, navigator: { getGamepads: () => pads },
        requestAnimationFrame: callback => { tick = callback; return 1; },
        cancelAnimationFrame: () => {},
    };
    for (const [key, value] of Object.entries(globals)) {
        const descriptor = Object.getOwnPropertyDescriptor(globalThis, key);
        Object.defineProperty(globalThis, key, { configurable: true, value });
        t.after(() => {
            if (descriptor) Object.defineProperty(globalThis, key, descriptor);
            else delete globalThis[key];
        });
    }

    const feed = createGamepadFeed({ hidden: true, textContent: "" });
    await feed.callback("ready");
    tick();
    focused = false;
    window.dispatchEvent(new Event("blur"));
    assert.deepEqual(await feed.callback(), standardState(pad));
    assert.equal(await feed.callback(), null);

    focused = true;
    pads = [{ ...pad, axes: [0, 0, 0, 0] }];
    const waiting = feed.callback();
    tick();
    assert.deepEqual(await waiting, standardState(pads[0]));
    const stopped = feed.callback();
    feed.close();
    assert.equal(await stopped, undefined);
    assert.deepEqual(feed.stats, { status: "ready", states: 2, disconnects: 1 });
});
