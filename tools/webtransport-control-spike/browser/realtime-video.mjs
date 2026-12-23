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
export function createRealtimeVideo(draw, nowMs, monotonicMs = () => performance.now()) {
    const pending = [];
    const delays = [];
    let dropped = 0;
    let drawn = 0;
    let peakPending = 0;
    let firstDrawMs;
    let lastDrawCompletedMs;
    let longestDrawGapMs = 0;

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
                // The playout clock can be resampled. Measure gaps on the
                // renderer's monotonic clock instead.
                const completedAt = monotonicMs();
                if (lastDrawCompletedMs !== undefined) {
                    longestDrawGapMs = Math.max(longestDrawGapMs, completedAt - lastDrawCompletedMs);
                }
                lastDrawCompletedMs = completedAt;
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
                videoDrawGapMaxMs: drawn > 1 ? longestDrawGapMs : null,
                videoDrawDelayP95Ms: delays[Math.ceil(delays.length * 0.95) - 1]
            };
        },
        close() {
            for (const frame of pending) frame.close();
            pending.length = 0;
        }
    };
}
