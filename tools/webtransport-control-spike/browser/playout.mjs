const browser = {
    createDecoder: callbacks => new VideoDecoder(callbacks),
    createChunk: chunk => new EncodedVideoChunk(chunk),
    now: () => performance.now()
};

export function decoderConfig(width, height, codec) {
    return { codec, codedWidth: width, codedHeight: height, optimizeForLatency: true };
}

export function createVideoPlayout({ width, height, codec = "vp8", draw, maxPending, onFrame }, api = browser) {
    const pending = new Map();
    const decoded = [];
    const drawn = [];
    const drawDurations = [];
    const config = decoderConfig(width, height, codec);
    const started = api.now();
    let received = 0;
    let firstSourceUs, latestSourceUs, longestSourceGapUs = 0;
    let nextFrame = 0;
    let skippedFrames = 0;
    let playoutDrops = 0;
    let waitingForKeyframe = false;
    let longestRecoveryGapMs = 0;
    let longestDrawGapMs = 0;
    let firstReceived, lastReceived, firstDrawn, lastDrawn;
    let maxDecodeQueue = 0;
    let peakPending = 0;
    let decodeError;
    const decoder = api.createDecoder({
        error: error => { decodeError = error; },
        output: frame => {
            try {
                const readyAt = pending.get(frame.timestamp);
                if (readyAt === undefined) return;
                pending.delete(frame.timestamp);
                const decodedAt = api.now();
                onFrame?.(frame);
                draw(frame);
                const drawnAt = api.now();
                if (lastDrawn !== undefined) {
                    longestDrawGapMs = Math.max(longestDrawGapMs, drawnAt - lastDrawn);
                }
                firstDrawn ??= drawnAt;
                lastDrawn = drawnAt;
                decoded.push(decodedAt - readyAt);
                drawn.push(drawnAt - readyAt);
                drawDurations.push(drawnAt - decodedAt);
            } catch (error) {
                decodeError = error;
            } finally {
                frame.close();
            }
        }
    });
    decoder.configure(config);

    function close() {
        if (decoder.state !== "closed") decoder.close();
    }

    return {
        frame(index, timestampUs, data, keyframe, readyAt = api.now()) {
            if (decodeError) throw decodeError;
            if (data.length === 0) throw new Error("empty video frame");
            if (index < nextFrame || (index > nextFrame && !keyframe)) {
                throw new Error(`invalid recovery at video frame ${index}`);
            }
            if (!Number.isSafeInteger(timestampUs) || timestampUs < 0
                || (latestSourceUs !== undefined && timestampUs <= latestSourceUs)) {
                throw new Error("invalid video source timestamp");
            }
            if (latestSourceUs !== undefined) longestSourceGapUs = Math.max(longestSourceGapUs, timestampUs - latestSourceUs);
            firstSourceUs ??= timestampUs;
            latestSourceUs = timestampUs;
            if (index > nextFrame) {
                skippedFrames += index - nextFrame;
                if (lastReceived !== undefined) {
                    longestRecoveryGapMs = Math.max(longestRecoveryGapMs, readyAt - lastReceived);
                }
            }
            nextFrame = index + 1;
            received++;
            firstReceived ??= readyAt;
            lastReceived = readyAt;

            const atLimit = maxPending !== null && pending.size >= maxPending;
            if (!keyframe && (waitingForKeyframe || atLimit)) {
                waitingForKeyframe = true;
                playoutDrops++;
                return;
            }
            if (atLimit) {
                // Only a keyframe can replace outstanding work after a reset.
                decoder.reset();
                playoutDrops += pending.size;
                pending.clear();
                decoder.configure(config);
            }

            waitingForKeyframe = false;
            pending.set(timestampUs, readyAt);
            decoder.decode(api.createChunk({ timestamp: timestampUs, type: keyframe ? "key" : "delta", data }));
            maxDecodeQueue = Math.max(maxDecodeQueue, decoder.decodeQueueSize);
            peakPending = Math.max(peakPending, pending.size);
        },
        close,
        async finish() {
            try {
                if (decodeError) throw decodeError;
                await decoder.flush();
                if (decodeError) throw decodeError;
            } finally {
                close();
            }
            if (pending.size !== 0 || drawn.length === 0 || drawn.length + playoutDrops !== received) {
                throw new Error("video frame accounting is incomplete");
            }
            function p95(samples) {
                return samples.sort((a, b) => a - b)[Math.ceil(samples.length * 0.95) - 1];
            }
            function fps(count, first, last) {
                return count > 1 && last > first ? 1_000 * (count - 1) / (last - first) : 0;
            }
            return {
                receivedFrames: received,
                firstSourceUs,
                latestSourceUs,
                longestSourceGapUs,
                frames: drawn.length,
                skippedFrames,
                playoutDrops,
                longestRecoveryGapMs,
                longestDrawGapMs,
                firstDrawFromProbeMs: firstDrawn - started,
                frameReadyToDecoderOutputP95Ms: p95(decoded),
                frameReadyToDrawP95Ms: p95(drawn),
                drawCallP95Ms: p95(drawDurations),
                receiveFps: fps(received, firstReceived, lastReceived),
                drawFps: fps(drawn.length, firstDrawn, lastDrawn),
                maxDecodeQueue,
                peakPending
            };
        }
    };
}
