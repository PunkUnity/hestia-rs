const MAX_BLOCKS = 128;
const CREDIT_BATCH = 16;
const PROCESSOR = "hestia-timestamped-audio";

export class AudioFrameQueue {
    pending = [];
    scheduled = 0;
    missed = 0;
    trimmedFrames = 0;
    playedFrames = 0;
    lastPlayedEndFrame;
    gapCount = 0;
    gapFrames = 0;
    longestGapFrames = 0;
    peakPending = 0;
    onsetFrame;

    add(start, channels) {
        const previous = this.pending.at(-1);
        if (this.pending.length === MAX_BLOCKS || (previous && start < previous.start)) {
            this.missed++;
            return false;
        }
        this.pending.push({ start, end: start + channels[0].length, channels, played: false });
        this.peakPending = Math.max(this.peakPending, this.pending.length);
        return true;
    }

    render(frame, outputs) {
        const end = frame + outputs[0].length;
        let cursor = frame;
        let released = 0;
        while (this.pending.length && this.pending[0].start < end) {
            const block = this.pending[0];
            const start = Math.max(cursor, block.start);
            const stop = Math.min(end, block.end);
            if (start < stop) {
                if (!block.played) {
                    block.played = true;
                    this.scheduled++;
                    this.trimmedFrames += start - block.start;
                }
                for (const [channel, output] of outputs.entries()) {
                    const samples = block.channels[channel];
                    if (!samples) continue;
                    output.set(samples.subarray(start - block.start, stop - block.start), start - frame);
                }
                if (this.onsetFrame === undefined) {
                    for (let sample = start - frame; sample < stop - frame; sample++) {
                        if (outputs.some(output => Math.abs(output[sample]) > 0.02)) {
                            this.onsetFrame = frame + sample;
                            break;
                        }
                    }
                }
                if (this.lastPlayedEndFrame !== undefined && start > this.lastPlayedEndFrame) {
                    const gap = start - this.lastPlayedEndFrame;
                    this.gapCount++;
                    this.gapFrames += gap;
                    this.longestGapFrames = Math.max(this.longestGapFrames, gap);
                }
                this.lastPlayedEndFrame = stop;
                this.playedFrames += stop - start;
                cursor = stop;
            }
            if (block.end > end) break;
            if (!block.played) this.missed++;
            this.pending.shift();
            released++;
        }
        return released;
    }

    stats() {
        return {
            audioScheduled: this.scheduled,
            audioMissed: this.missed,
            audioTrimmedFrames: this.trimmedFrames,
            audioPlayedFrames: this.playedFrames,
            audioGapCount: this.gapCount,
            audioGapFrames: this.gapFrames,
            audioGapMaxFrames: this.longestGapFrames,
            audioPeakPending: this.peakPending,
            onsetFrame: this.onsetFrame ?? null,
        };
    }
}

if (typeof registerProcessor === "function") {
    registerProcessor(PROCESSOR, class extends AudioWorkletProcessor {
        queue = new AudioFrameQueue();
        released = 0;
        finishing = false;

        constructor() {
            super();
            this.port.onmessage = ({ data }) => {
                if (data.type === "finish") {
                    this.finishing = true;
                } else if (!this.queue.add(data.frame, data.channels)) {
                    this.released++;
                }
            };
        }

        process(_inputs, [outputs]) {
            this.released += this.queue.render(currentFrame, outputs);
            if (this.finishing && this.queue.pending.length === 0) {
                this.port.postMessage({ type: "finished", ...this.queue.stats() });
                return false;
            }
            if (this.released >= CREDIT_BATCH) {
                this.port.postMessage({ type: "credit", count: this.released });
                this.released = 0;
            }
            return true;
        }
    });
}

export async function createAudioWorkletOutput(context, destination) {
    await context.audioWorklet.addModule("/realtime-audio-worklet.mjs");
    const node = new AudioWorkletNode(context, PROCESSOR, {
        numberOfInputs: 0,
        numberOfOutputs: 1,
        outputChannelCount: [2],
    });
    let outstanding = 0;
    let rejected = 0;
    let failure;
    let finishing;
    node.port.onmessage = ({ data }) => {
        if (data.type === "credit") outstanding -= data.count;
        if (data.type === "finished") finishing?.resolve(data);
    };
    node.onprocessorerror = () => {
        failure = new Error("realtime audio worklet failed");
        finishing?.reject(failure);
    };
    node.connect(destination);

    return {
        enqueue(frame, channels) {
            if (failure) throw failure;
            if (outstanding === MAX_BLOCKS) {
                rejected++;
                return;
            }
            node.port.postMessage({ type: "samples", frame, channels }, channels.map(samples => samples.buffer));
            outstanding++;
        },
        async finish() {
            if (failure) throw failure;
            let timer;
            try {
                const { type, ...stats } = await new Promise((resolve, reject) => {
                    finishing = { resolve, reject };
                    timer = setTimeout(() => reject(new Error("audio worklet did not drain")), 5000);
                    node.port.postMessage({ type: "finish" });
                });
                return { ...stats, audioMissed: stats.audioMissed + rejected, audioTransferDrops: rejected };
            } finally {
                clearTimeout(timer);
            }
        },
        close() {
            node.disconnect();
            node.port.close();
        },
    };
}
