// W3C standard gamepad indices in GameStream's Xbox button layout.
const BUTTONS = [
    0x1000, 0x2000, 0x4000, 0x8000, 0x0100, 0x0200, 0, 0,
    0x0020, 0x0010, 0x0040, 0x0080, 0x0001, 0x0002, 0x0004, 0x0008, 0x0400,
];
const MAX_PENDING = 32;

function clamp(value, low, high) {
    return Number.isFinite(value) ? Math.min(high, Math.max(low, value)) : 0;
}

function axis(value) {
    const normalized = clamp(value, -1, 1);
    return Math.round(normalized * (normalized < 0 ? 32768 : 32767));
}

export function standardState(pad) {
    let buttons = 0;
    for (const [index, bit] of BUTTONS.entries()) {
        if (pad.buttons[index]?.pressed) buttons |= bit;
    }
    return Int32Array.of(
        buttons,
        Math.round(clamp(pad.buttons[6]?.value, 0, 1) * 255),
        Math.round(clamp(pad.buttons[7]?.value, 0, 1) * 255),
        axis(pad.axes[0]), axis(-pad.axes[1]), axis(pad.axes[2]), axis(-pad.axes[3]),
    );
}

export function createGamepadFeed(output) {
    const pending = [];
    const stats = { status: "waiting for media", states: 0, disconnects: 0 };
    let waiter;
    let previous;
    let index;
    let frame;
    let done = false;

    output.hidden = false;
    output.textContent = "Waiting for the controller stream";
    function close() {
        if (stats.status === "waiting for media" || stats.status === "awaiting host approval") {
            stats.status = "unavailable";
            output.textContent = "Controller stream unavailable";
        }
        done = true;
        cancelAnimationFrame(frame);
        window.removeEventListener("blur", disconnect);
        document.removeEventListener("visibilitychange", disconnect);
        pending.length = 0;
        waiter?.(undefined);
        waiter = undefined;
    }

    function enqueue(state) {
        if (done) return;
        if (waiter) {
            const resolve = waiter;
            waiter = undefined;
            resolve(state);
        } else if (pending.length < MAX_PENDING) {
            pending.push(state);
        } else {
            stats.status = "input queue full";
            output.textContent = "Controller stream ended because the input queue filled";
            close();
        }
    }

    function disconnect() {
        if (previous) {
            previous = undefined;
            index = undefined;
            enqueue(null);
            if (!done) output.textContent = "Press a button on a standard controller";
        }
    }

    function tick() {
        let pads;
        try {
            pads = document.visibilityState === "visible" && document.hasFocus() ? navigator.getGamepads() : [];
        } catch (error) {
            stats.status = "unavailable";
            stats.error = String(error);
            output.textContent = "Controller unavailable";
            close();
            return;
        }
        const isStandard = pad => pad?.connected && pad.mapping === "standard";
        const pad = isStandard(pads[index]) ? pads[index] : Array.from(pads).find(isStandard);
        if (index !== pad?.index) disconnect();
        if (pad && !done) {
            const state = standardState(pad);
            if (!previous || state.some((value, axis) => value !== previous[axis])) {
                enqueue(state);
                previous = state;
                index = pad.index;
                if (!done) output.textContent = "Controller connected";
            }
        }
        if (!done) frame = requestAnimationFrame(tick);
    }

    return {
        stats,
        async callback(status, error) {
            if (status !== undefined) {
                if (done) return;
                stats.status = status;
                if (error) stats.error = String(error);
                if (status === "ready") {
                    output.textContent = "Press a button on a standard controller";
                    window.addEventListener("blur", disconnect);
                    document.addEventListener("visibilitychange", disconnect);
                    frame = requestAnimationFrame(tick);
                } else {
                    output.textContent = "Controller stream " + status;
                    close();
                }
                return;
            }
            const state = pending.length ? pending.shift() : done ? undefined : await new Promise(resolve => {
                waiter = resolve;
            });
            if (state === null) stats.disconnects++;
            else if (state !== undefined) stats.states++;
            return state;
        },
        close,
    };
}
