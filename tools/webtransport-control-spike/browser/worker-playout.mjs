export async function createWorkerPlayout(canvas, codec, maxPending, anchor) {
    const worker = new Worker("/video-worker.mjs", { type: "module" });
    let failure;
    let resolveReady, rejectReady;
    const ready = new Promise((resolve, reject) => { resolveReady = resolve; rejectReady = reject; });
    let finishing;

    function fail(error) {
        failure = error;
        rejectReady(error);
        finishing?.reject(error);
    }

    worker.onmessage = ({ data }) => {
        if (data.type === "ready") resolveReady();
        if (data.type === "finished") finishing?.resolve(data);
        if (data.type === "error") fail(new Error(data.message));
    };
    worker.onerror = event => fail(new Error(event.message));

    try {
        const offscreen = canvas.transferControlToOffscreen();
        worker.postMessage({ type: "init", canvas: offscreen, codec, maxPending }, [offscreen]);
        await ready;
    } catch (error) {
        worker.terminate();
        throw error;
    }
    return {
        frame(index, timestampUs, payload, keyframe, codec) {
            if (failure) throw failure;
            worker.postMessage({
                type: "frame", index, timestampUs, payload, keyframe, codec, clock: anchor(),
            }, [payload.buffer]);
        },
        async finish() {
            if (failure) throw failure;
            let timer;
            try {
                return await new Promise((resolve, reject) => {
                    finishing = { resolve, reject };
                    timer = setTimeout(() => reject(new Error("worker playout missed its final timestamp")), 5000);
                    worker.postMessage({ type: "finish", clock: anchor() });
                });
            } finally {
                clearTimeout(timer);
            }
        },
        close() { worker.terminate(); }
    };
}
