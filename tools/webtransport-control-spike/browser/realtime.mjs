import { createRealtimeVideo } from "./realtime-video.mjs";

const START_BUFFER_SECONDS = 0.25;
const AUDIO_START_TIMEOUT_MS = 5000;

export async function createRealtimeProbe(draw, audioWorklet = false) {
    const context = new AudioContext({ sampleRate: 48_000, sinkId: { type: "none" } });
    let capture;
    let output;
    let worklet;

    async function closeAudio() {
        worklet?.close();
        for (const track of capture?.stream.getTracks() ?? []) track.stop();
        await context.close();
    }

    try {
        if (context.sinkId?.type !== "none") capture = context.createMediaStreamDestination();
        output = capture ?? context.destination;
        let timer;
        try {
            await Promise.race([
                context.resume(),
                new Promise((_, reject) => {
                    timer = setTimeout(() => reject(new Error(
                        "Web Audio did not start. Check browser autoplay and the audio backend.",
                    )), AUDIO_START_TIMEOUT_MS);
                }),
            ]);
        } finally {
            clearTimeout(timer);
        }
        if (audioWorklet) {
            const { createAudioWorkletOutput } = await import("./realtime-audio-worklet.mjs");
            worklet = await createAudioWorkletOutput(context, output);
        }
    } catch (error) {
        await closeAudio();
        throw error;
    }

    const analyser = worklet ? null : context.createAnalyser();
    if (analyser) {
        analyser.fftSize = 256;
        analyser.connect(output);
    }
    const audioWindow = analyser && new Float32Array(analyser.fftSize);
    const video = draw ? createRealtimeVideo(draw, relativeMs) : null;
    let epoch;
    let tickId;
    let resolveDone;
    let rejectDone;
    let failure;
    let finishing = false;
    let lastAudioEnd = 0;
    let audioScheduled = 0;
    let audioMissed = 0;
    let audioOnsetMs;

    function startClock(sourceUs = 0) {
        if (epoch !== undefined) return;
        epoch = context.currentTime + START_BUFFER_SECONDS - sourceUs / 1_000_000;
        tickId = requestAnimationFrame(tick);
    }

    function relativeMs() {
        return (context.currentTime - epoch) * 1000;
    }

    function audioFrame(timestampUs) {
        return Math.round(timestampUs * context.sampleRate / 1_000_000);
    }

    function audioTargetTime(frame) {
        return epoch + frame / context.sampleRate;
    }

    function tick() {
        const now = relativeMs();
        if (analyser && audioOnsetMs === undefined && now >= 0) {
            analyser.getFloatTimeDomainData(audioWindow);
            if (audioWindow.some(sample => Math.abs(sample) > 0.02)) {
                audioOnsetMs = now;
            }
        }
        try {
            video?.tick();
        } catch (error) {
            failure = error;
            rejectDone?.(error);
            return;
        }

        if (finishing && context.currentTime >= lastAudioEnd && !video?.pending) {
            resolveDone();
        } else {
            tickId = requestAnimationFrame(tick);
        }
    }

    return {
        startClock,
        playbackMs: relativeMs,
        audioStartPassed(timestampUs) {
            return audioTargetTime(audioFrame(timestampUs)) < context.currentTime;
        },
        anchor() {
            startClock();
            return { sampledAtMs: performance.timeOrigin + performance.now(), playbackMs: relativeMs() };
        },
        audio(timestampUs, ...channels) {
            startClock();
            const offsetFrames = audioFrame(timestampUs);
            if (worklet) {
                worklet.enqueue(Math.round(epoch * context.sampleRate) + offsetFrames, channels);
                return;
            }
            const target = audioTargetTime(offsetFrames);
            if (target < context.currentTime) {
                audioMissed++;
                return;
            }
            const source = context.createBufferSource();
            source.buffer = context.createBuffer(channels.length, channels[0].length, context.sampleRate);
            channels.forEach((samples, index) => source.buffer.copyToChannel(samples, index));
            source.connect(analyser);
            source.start(target);
            lastAudioEnd = Math.max(lastAudioEnd, target + source.buffer.duration);
            audioScheduled++;
        },
        video(frame) {
            startClock();
            video.enqueue(frame);
        },
        async finish(workerVideo) {
            if (epoch === undefined) throw new Error("realtime probe received no media");
            if (failure) throw failure;
            let timer;
            const presentation = new Promise((resolve, reject) => {
                resolveDone = resolve;
                rejectDone = reject;
                finishing = true;
                timer = setTimeout(() => reject(new Error("realtime playout did not reach its final timestamp")), 5000);
            });
            let audioStats;
            try {
                const [, played] = await Promise.all([presentation, worklet?.finish()]);
                if (played) {
                    const { onsetFrame, ...counts } = played;
                    audioStats = counts;
                    if (onsetFrame !== null) audioOnsetMs = (onsetFrame / context.sampleRate - epoch) * 1000;
                } else {
                    audioStats = { audioScheduled, audioMissed };
                }
            } finally {
                clearTimeout(timer);
            }
            const videoStats = workerVideo ?? video?.stats();
            const firstVideoDrawMs = videoStats?.firstVideoDrawMs ?? null;
            return {
                ...videoStats,
                firstVideoDrawMs,
                audioSink: capture ? "MediaStream" : "silent sink",
                ...audioStats,
                audioOnsetMs: audioOnsetMs ?? null,
                audioAfterVideoMs: audioOnsetMs === undefined || firstVideoDrawMs === null ? null : audioOnsetMs - firstVideoDrawMs
            };
        },
        async close() {
            cancelAnimationFrame(tickId);
            video?.close();
            await closeAudio();
        }
    };
}
