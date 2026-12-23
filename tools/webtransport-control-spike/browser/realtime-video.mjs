const MAX_VIDEO_FRAMES = 32;

export function drawVideoFrame(surface, frame) {
    const { canvas } = surface;
    if (canvas.width !== frame.displayWidth || canvas.height !== frame.displayHeight) {
        canvas.width = frame.displayWidth;
        canvas.height = frame.displayHeight;
    }
    surface.drawImage(frame, 0, 0);
}

// Keep only the latest due picture. Both main-thread and worker playout
// use the same queue and report the same draw measurements.
export function createRealtimeVideo(draw, nowMs) {
    const pending = [];
    const delays = [];
    let dropped = 0;
    let drawn = 0;
    let peakPending = 0;
    let firstDrawMs;

    return {
        enqueue(frame) {
            if (pending.length === MAX_VIDEO_FRAMES) {
                pending.shift().close();
                dropped++;
            }
            pending.push(frame.clone());
            peakPending = Math.max(peakPending, pending.length);
        },
        tick() {
            const nowUs = nowMs() * 1000;
            let ready;
            while (pending.length && pending[0].timestamp <= nowUs) {
                if (ready) {
                    ready.close();
                    dropped++;
                }
                ready = pending.shift();
            }
            if (!ready) return;
            try {
                draw(ready);
                const drawnAt = nowMs();
                firstDrawMs ??= drawnAt;
                delays.push(drawnAt - ready.timestamp / 1000);
                drawn++;
            } finally {
                ready.close();
            }
        },
        get pending() { return pending.length; },
        stats() {
            delays.sort((a, b) => a - b);
            return {
                videoDrawn: drawn,
                videoDropped: dropped,
                peakVideoPending: peakPending,
                firstVideoDrawMs: firstDrawMs,
                videoDrawDelayP95Ms: delays[Math.ceil(delays.length * 0.95) - 1]
            };
        },
        close() {
            for (const frame of pending) frame.close();
            pending.length = 0;
        }
    };
}
