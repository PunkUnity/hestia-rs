// The reliable browser fallback uses the same proof and ticket as QUIC.
const encoder = new TextEncoder();
const decoder = new TextDecoder();
const challengePrefix = encoder.encode("hestia/browser/auth/v1\0");
const challengeLength = challengePrefix.length + 64;
const mediaPrefix = encoder.encode("HESTIA/2 MEDIA ");
const videoTag = 86;
const opusTag = 65;
const maxVideoBytes = 2 * 1024 * 1024;
const maxOpusBytes = 1087;

function streamReader(stream) {
    const reader = stream.getReader();
    let current = new Uint8Array();
    return {
        async take(size, allowEof = false) {
            const output = new Uint8Array(size);
            let offset = 0;
            while (offset < size) {
                if (current.length === 0) {
                    const { value, done } = await reader.read();
                    if (done) {
                        if (allowEof && offset === 0) return null;
                        throw new Error("Truncated browser media stream");
                    }
                    if (!(value instanceof Uint8Array)) throw new Error("Invalid browser stream chunk");
                    current = value;
                }
                const length = Math.min(size - offset, current.length);
                output.set(current.subarray(0, length), offset);
                offset += length;
                current = current.subarray(length);
            }
            return output;
        },
        release: () => reader.releaseLock(),
    };
}

async function readMessage(stream, limit) {
    const reader = stream.getReader();
    const bytes = new Uint8Array(limit);
    let length = 0;
    try {
        for (;;) {
            const { value, done } = await reader.read();
            if (done) return bytes.subarray(0, length);
            if (!(value instanceof Uint8Array) || value.length > limit - length) {
                throw new Error("Unexpected browser message length");
            }
            bytes.set(value, length);
            length += value.length;
        }
    } finally {
        reader.releaseLock();
    }
}

async function writeMessage(stream, message) {
    const writer = stream.getWriter();
    try {
        await writer.write(message);
        await writer.close();
    } finally {
        writer.releaseLock();
    }
}

async function authenticate(session, publicKey, certificatePin, sign) {
    await writeMessage(await session.createUnidirectionalStream(), publicKey);
    const incoming = session.incomingBidirectionalStreams.getReader();
    try {
        const { value: proof, done } = await incoming.read();
        if (done) throw new Error("Host closed before the browser challenge");
        const challenge = await readMessage(proof.readable, challengeLength);
        if (challenge.length !== challengeLength || certificatePin.length !== 32
            || !challengePrefix.every((value, index) => value === challenge[index])
            || !certificatePin.every((value, index) => value === challenge[challengePrefix.length + index])) {
            throw new Error("Invalid browser authentication challenge");
        }
        const signature = await sign(challenge);
        if (!(signature instanceof Uint8Array) || signature.length !== 64) throw new Error("Invalid browser signature");
        await writeMessage(proof.writable, signature);
    } finally {
        incoming.releaseLock();
    }
}

async function claim(session, ticket) {
    const request = new Uint8Array(mediaPrefix.length + ticket.length);
    request.set(mediaPrefix);
    request.set(ticket, mediaPrefix.length);
    const control = await session.createBidirectionalStream();
    await writeMessage(control.writable, request);
    const response = decoder.decode(await readMessage(control.readable, 6));
    if (response !== "READY") throw new Error(response === "DENIED" ? "Browser media offer denied" : "Unexpected browser offer response");
}

function isH264Keyframe(bytes) {
    for (let i = 2; i + 1 < bytes.length; i++) {
        if (bytes[i - 2] === 0 && bytes[i - 1] === 0 && bytes[i] === 1
            && (bytes[i + 1] & 31) === 5) return true;
    }
    return false;
}

async function receiveTrack(stream, seen, { onVideo, onAudio, onAudioGap }) {
    const reader = streamReader(stream);
    try {
        const [tag] = await reader.take(1);
        if ((tag !== videoTag && tag !== opusTag) || seen.has(tag)) throw new Error("Unexpected browser media track");
        seen.add(tag);
        const video = tag === videoTag;
        const limit = video ? maxVideoBytes : maxOpusBytes;
        let nextSequence;
        let waitingForKeyframe = true;
        for (;;) {
            const rawHeader = await reader.take(16, true);
            if (rawHeader === null) return;
            const header = new DataView(rawHeader.buffer);
            const size = header.getUint32(0);
            const sequence = header.getUint32(4);
            const timestamp = Number(header.getBigUint64(8));
            const missing = nextSequence === undefined ? 0 : (sequence - nextSequence) >>> 0;
            if (size === 0 || size > limit || !Number.isSafeInteger(timestamp) || missing >= 0x80000000) {
                throw new Error("Invalid browser media record");
            }
            nextSequence = (sequence + 1) >>> 0;
            const payload = await reader.take(size);
            if (video) {
                const keyframe = isH264Keyframe(payload);
                waitingForKeyframe = !keyframe && (waitingForKeyframe || missing > 0);
                if (!waitingForKeyframe) onVideo(sequence, timestamp, payload, keyframe);
            } else {
                if (missing) onAudioGap(missing);
                onAudio(sequence, timestamp, payload);
            }
        }
    } finally {
        reader.release();
    }
}

export async function receiveReliableMedia(session, options) {
    const { publicKey, certificatePin, sign, ticket, onReady, stop } = options;
    if (session.protocol !== "hestia-v2") throw new Error("Unexpected browser WebSocket protocol");
    if (publicKey.length !== 65 || ticket.length !== 16) throw new Error("Invalid browser media offer");
    await Promise.race([stop, (async () => {
        await authenticate(session, publicKey, certificatePin, sign);
        await claim(session, ticket);
        onReady();
        const incoming = session.incomingUnidirectionalStreams.getReader();
        try {
            const seen = new Set();
            const nextTrack = async () => {
                const { value, done } = await incoming.read();
                if (done) throw new Error("Browser media closed before both tracks arrived");
                await receiveTrack(value, seen, options);
            };
            await Promise.all([nextTrack(), nextTrack()]);
        } finally {
            incoming.releaseLock();
        }
    })()]);
}
