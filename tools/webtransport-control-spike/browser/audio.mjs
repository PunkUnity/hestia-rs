export async function createAudioProbe(description, packetMs, onBlock) {
    const config = {
        codec: "opus",
        sampleRate: 48_000,
        numberOfChannels: 1,
        description: Uint8Array.from(description)
    };
    const support = await AudioDecoder.isConfigSupported(config);
    if (!support.supported) throw new Error("Opus is unavailable in WebCodecs");

    if (packetMs !== 5 && packetMs !== 20) throw new Error("unsupported Opus fixture packet duration");
    const packetUs = packetMs * 1000;
    const framesPerPacket = config.sampleRate * packetMs / 1000;
    const preSkip = description[10] + description[11] * 256;
    if (!Number.isInteger(preSkip) || preSkip >= framesPerPacket) throw new Error("unsupported Opus fixture pre-skip");
    const blocks = new Map();
    const submitted = [];
    let outputIndex = 0;
    const gaps = [];
    let failure;
    let packetCount = 0;
    let next = 0;
    let reorderedPackets = 0;
    let firstSourceUs;
    const leadingOffset = () => Math.round(firstSourceUs * config.sampleRate / 1_000_000);
    const offsetOf = sequence => leadingOffset() + (sequence === 0 ? 0 : sequence * framesPerPacket - preSkip);
    const decoder = new AudioDecoder({
        error: error => { failure = error; },
        output: data => {
            try {
                const samples = new Float32Array(data.numberOfFrames);
                data.copyTo(samples, { planeIndex: 0, format: "f32-planar" });
                // The fixture expects exactly one ordered block per submitted packet.
                // Preserve the wire sequence because decoder timestamps can be contiguous across loss.
                const sequence = submitted[outputIndex++];
                if (sequence === undefined) throw new Error("unexpected Opus decoder output");
                blocks.set(sequence, samples);
                onBlock?.(offsetOf(sequence), samples);
            } catch (error) {
                failure = error;
            } finally {
                data.close();
            }
        }
    });
    decoder.configure(config);

    return {
        packet(sequence, timestampUs, data, reordered) {
            if (failure) throw failure;
            if (sequence !== next++) throw new Error(`unexpected audio interval ${sequence}`);
            reorderedPackets = reordered;
            if (data === null) {
                gaps.push(sequence);
                return;
            }
            const origin = timestampUs - sequence * packetUs;
            if (!Number.isSafeInteger(timestampUs) || origin < 0
                || (firstSourceUs !== undefined && origin !== firstSourceUs)) {
                throw new Error("invalid audio source timestamp for the fixture cadence");
            }
            firstSourceUs ??= origin;
            packetCount++;
            submitted.push(sequence);
            decoder.decode(new EncodedAudioChunk({
                type: "key",
                timestamp: timestampUs,
                duration: packetUs,
                data
            }));
        },
        async finish() {
            try {
                if (failure) throw failure;
                await decoder.flush();
                if (failure) throw failure;
            } finally {
                if (decoder.state !== "closed") decoder.close();
            }
            if (blocks.size !== packetCount) throw new Error("Opus decoder returned incomplete audio");
            const leadingFrames = leadingOffset();
            const renderedFrames = leadingFrames + next * framesPerPacket - preSkip;
            const context = new OfflineAudioContext(1, renderedFrames, config.sampleRate);
            const source = context.createBufferSource();
            source.buffer = context.createBuffer(1, renderedFrames, config.sampleRate);
            let decodedFrames = 0;
            for (const [sequence, block] of blocks) {
                const expectedFrames = sequence === 0 ? framesPerPacket - preSkip : framesPerPacket;
                if (sequence < 0 || sequence >= next || block.length !== expectedFrames) {
                    throw new Error("unexpected Opus decoder output duration");
                }
                source.buffer.copyToChannel(block, 0, offsetOf(sequence));
                decodedFrames += block.length;
            }
            source.connect(context.destination);
            source.start();
            const rendered = await context.startRendering();
            const samples = rendered.getChannelData(0);
            let energy = 0;
            let crossings = 0;
            for (let index = 0; index < samples.length; index++) {
                const sample = samples[index];
                energy += sample * sample;
                if (index > 0 && (sample >= 0) !== (samples[index - 1] >= 0)) crossings++;
            }
            let largestLeadingSample = 0;
            for (const sample of samples.subarray(0, leadingFrames)) {
                largestLeadingSample = Math.max(largestLeadingSample, Math.abs(sample));
            }
            let largestGapSample = 0;
            for (const sequence of gaps) {
                for (const sample of samples.subarray(offsetOf(sequence), offsetOf(sequence + 1))) {
                    largestGapSample = Math.max(largestGapSample, Math.abs(sample));
                }
            }
            return {
                packetCount,
                reorderedPackets,
                gaps,
                decodedFrames,
                renderedFrames,
                firstSourceUs,
                leadingFrames,
                largestLeadingSample,
                largestGapSample,
                rms: Math.sqrt(energy / samples.length),
                toneHz: crossings * config.sampleRate / (2 * decodedFrames)
            };
        }
    };
}
