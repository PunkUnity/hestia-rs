// Loopback probe for the browser handoff returned by an authorized paired launch.

import { connectBrowserTransport } from "./transport-race.mjs";
import { receiveReliableMedia } from "./reliable-media.mjs";
import WebTransportWs from "./webtransport-ws/index.js";

const capability = location.hash.slice(1);
history.replaceState(null, "", "/");
const keyAlgorithm = { name: "ECDSA", namedCurve: "P-256" };

function requestResult(request) {
    return new Promise((resolve, reject) => {
        request.onsuccess = () => resolve(request.result);
        request.onerror = () => reject(request.error);
    });
}

async function enrolledKey() {
    const open = indexedDB.open("hestia-paired-probe", 1);
    open.onupgradeneeded = () => open.result.createObjectStore("keys");
    const identity = await requestResult(open);
    try {
        const saved = await requestResult(identity.transaction("keys").objectStore("keys").get("browser"));
        if (saved) return saved;
        const pair = await crypto.subtle.generateKey(keyAlgorithm, false, ["sign", "verify"]);
        const write = identity.transaction("keys", "readwrite");
        const committed = new Promise((resolve, reject) => {
            write.oncomplete = resolve;
            write.onabort = () => reject(write.error);
        });
        write.objectStore("keys").add(pair, "browser");
        await committed;
        return pair;
    } finally {
        identity.close();
    }
}

async function post(path, body) {
    const response = await fetch(path, {
        method: "POST",
        headers: { Authorization: "Bearer " + capability },
        body,
    });
    if (!response.ok) throw new Error("Local probe request failed");
    return response.json();
}

function bytes(hex, length) {
    if (typeof hex !== "string" || hex.length !== 2 * length || !/^[a-f\d]+$/i.test(hex)) {
        throw new Error("Invalid browser offer");
    }
    return Uint8Array.from(hex.match(/../g), octet => parseInt(octet, 16));
}

function installVideoRepairCheck() {
    const report = { erased_sequence: null, recovered: false };
    const prototype = WebTransportDatagramDuplexStream.prototype;
    const readable = Object.getOwnPropertyDescriptor(prototype, "readable");
    const videoHeaderBytes = 21;
    let erased;
    Object.defineProperty(prototype, "readable", {
        ...readable,
        get() {
            return readable.get.call(this).pipeThrough(new TransformStream({
                transform(packet, stream) {
                    if (!erased && packet[0] === 1 && packet.length > videoHeaderBytes) {
                        const header = new DataView(packet.buffer, packet.byteOffset, videoHeaderBytes);
                        const first = header.getUint32(5, true) === 0;
                        const fragmented = header.getUint32(9, true) > packet.length - videoHeaderBytes;
                        if (first && fragmented) {
                            report.erased_sequence = header.getUint32(1, true);
                            erased = packet.slice(videoHeaderBytes);
                            return;
                        }
                    }
                    stream.enqueue(packet);
                },
            }));
        },
    });
    return {
        report,
        video(sequence, payload) {
            if (sequence === report.erased_sequence && erased) {
                report.recovered = erased.every((byte, index) => byte === payload[index]);
            }
        },
        close() {
            Object.defineProperty(prototype, "readable", readable);
        },
    };
}

function websocketEndpoint(value) {
    if (typeof value !== "string") return undefined;
    let endpoint;
    try {
        endpoint = new URL(value);
    } catch {
        return undefined;
    }
    if (endpoint.protocol !== "wss:" || !endpoint.hostname || endpoint.username || endpoint.password
        || endpoint.pathname !== "/hestia/browser/control" || endpoint.search || endpoint.hash
        || endpoint.port === "0") return undefined;
    return endpoint.href;
}

async function run() {
    if (!capability) throw new Error("Open this page through the paired browser probe");
    const config = await post("/config", "probe");
    const identity = await enrolledKey();
    const publicKey = new Uint8Array(await crypto.subtle.exportKey("raw", identity.publicKey));
    const keyHex = Array.from(publicKey, byte => byte.toString(16).padStart(2, "0")).join("");
    if (config.keyOnly) return { public_key: keyHex };

    const { default: init, browser_receive_media } = await import("/webtransport_control_spike.js");
    await init();
    const stats = {
        browser_media_status: "attach timeout",
        attach_ms: null,
        video: { units: 0, bytes: 0, first_ms: null, first_source_us: null, first_sequence: null },
        opus: { units: 0, bytes: 0, gaps: 0, first_ms: null, first_source_us: null, first_sequence: null },
    };
    let playout;
    try {
        if (config.playout) {
            const started = performance.now();
            try {
                const { createPairedPlayout } = await import("./paired-playout.mjs");
                playout = await createPairedPlayout(document.querySelector("canvas"), config.videoWorker, config.audioWorklet);
            } catch (error) {
                stats.playout_error = String(error);
            }
            stats.playout_init_ms = performance.now() - started;
        }

        const { browser_offer: offer } = await post("/offer", keyHex);
        const offerReceived = performance.now();
        if (!offer && !config.websocketOnly) return { browser_media_status: "no offer" };
        const sign = async challenge => new Uint8Array(await crypto.subtle.sign(
            { name: "ECDSA", hash: "SHA-256" }, identity.privateKey, challenge,
        ));
        return await receiveBrowserMedia(config, offer, {
            browser_receive_media, publicKey, sign, playout, stats, offerReceived,
        });
    } finally {
        await playout?.close();
    }
}

async function receiveBrowserMedia(config, offer, {
    browser_receive_media, publicKey, sign, playout, stats, offerReceived,
}) {
    const websocket = websocketEndpoint(offer?.websocket_url);
    if (config.websocketOnly && !websocket) throw new Error("The paired host did not offer WSS media");
    const certificatePin = bytes(offer.certificate_sha256, 32);
    const ticket = bytes(offer.ticket, 16);
    const record = (track, sequence, timestamp, payload) => {
        track.units++;
        track.bytes += payload.length;
        track.first_ms ??= performance.now() - started;
        track.first_source_us ??= timestamp;
        track.first_sequence ??= sequence;
    };
    let gamepad;
    if (config.gamepad) {
        try {
            const { createGamepadFeed } = await import("./gamepad.mjs");
            gamepad = createGamepadFeed(document.querySelector("output"));
            stats.gamepad = gamepad.stats;
        } catch (error) {
            stats.gamepad = { status: "unavailable", error: String(error) };
        }
    }
    function schedule(track, ...args) {
        if (stats.playout_error) return;
        try {
            playout?.[track](...args);
        } catch (error) {
            stats.playout_error = String(error);
        }
    }
    const repair = config.verifyVideoRepair ? installVideoRepairCheck() : null;
    if (repair) stats.video_repair = repair.report;
    const started = performance.now();
    const stop = Promise.withResolvers();
    const timeout = setTimeout(stop.resolve, config.seconds * 1000 + 4000);
    const onReady = () => {
        stats.browser_media_status = "attached";
        const attached = performance.now();
        stats.attach_ms = attached - started;
        stats.offer_response_to_attach_ms = attached - offerReceived;
        if (gamepad) {
            stats.gamepad.status = stats.browser_transport === "websocket"
                ? "requires WebTransport"
                : "awaiting host approval";
        }
    };
    const onVideo = (sequence, timestamp, payload, keyframe) => {
        record(stats.video, sequence, timestamp, payload);
        repair?.video(sequence, payload);
        schedule("video", sequence, timestamp, payload, keyframe);
    };
    const onAudio = (sequence, timestamp, payload) => {
        if (payload) {
            record(stats.opus, sequence, timestamp, payload);
            schedule("audio", timestamp, payload);
        } else {
            stats.opus.gaps++;
        }
    };
    let selected;
    try {
        if (websocket && !repair) {
            selected = await connectBrowserTransport({
                quic: !config.websocketOnly && globalThis.WebTransport && (() => new WebTransport(offer.endpoint, {
                    serverCertificateHashes: [{ algorithm: "sha-256", value: certificatePin }],
                })),
                websocket: () => new WebTransportWs(websocket, { protocols: ["hestia-v2"] }),
                fallbackDelayMs: 150,
                timeoutMs: 5000,
            });
        }
        stats.browser_transport = selected?.kind ?? "quic";
        if (selected?.kind === "websocket") {
            await receiveReliableMedia(selected.transport, {
                publicKey, certificatePin, sign, ticket, onReady, onVideo, onAudio,
                onAudioGap: missing => { stats.opus.gaps += missing; },
                stop: stop.promise,
            });
        } else {
            await browser_receive_media(
                offer.endpoint, certificatePin, publicKey, sign, ticket, onReady,
                onVideo, onAudio, stop.promise, gamepad?.callback, selected?.transport,
            );
        }
    } catch (error) {
        stats.browser_media_status = stats.attach_ms === null ? "unavailable" : "stream closed";
        stats.browser_media_error = String(error);
    } finally {
        clearTimeout(timeout);
        repair?.close();
        try { selected?.transport.close(); } catch { /* The transport may already be closed. */ }
        gamepad?.close();
    }
    if (playout) {
        try {
            if (!stats.playout_error && (stats.video.units || stats.opus.units)) {
                stats.playout = await playout.finish();
            }
        } catch (error) {
            stats.playout_error = String(error);
        }
    }
    return stats;
}

const report = await run().catch(error => ({ error: String(error) }));
document.querySelector("pre").textContent = JSON.stringify(report, null, 2);
if (capability) await post("/result", JSON.stringify(report));
