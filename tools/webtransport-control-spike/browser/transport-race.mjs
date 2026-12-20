/**
 * Open approved transports before sending application requests. The caller
 * owns the selected session and performs authorization after selection.
 */
export function connectBrowserTransport({ quic, websocket, fallbackDelayMs, timeoutMs }) {
    return new Promise((resolve, reject) => {
        const attempts = new Map();
        const failures = [];
        let finished = false;
        let fallbackTimer;
        let deadline;

        function close(transport) {
            try { transport.close(); } catch { /* The attempt already closed. */ }
        }

        function complete(winner, error) {
            if (finished) return;
            finished = true;
            clearTimeout(fallbackTimer);
            clearTimeout(deadline);
            for (const attempt of attempts.values()) {
                if (attempt.transport && attempt !== winner) close(attempt.transport);
            }
            if (winner) resolve(winner);
            else reject(error);
        }

        function fail(attempt, error) {
            if (finished || attempt.failed) return;
            attempt.failed = true;
            failures.push(error);
            if (attempt.kind === "quic") start("websocket", websocket);
            if ([...attempts.values()].every(candidate => candidate.failed)) {
                complete(null, new AggregateError(failures, "No approved browser transport became ready"));
            }
        }

        function start(kind, open) {
            if (finished || !open || attempts.has(kind)) return;
            const attempt = { kind, transport: undefined, failed: false };
            attempts.set(kind, attempt);
            try {
                attempt.transport = open();
                Promise.resolve(attempt.transport.closed).then(
                    () => fail(attempt, new Error(kind + " closed before readiness")),
                    error => fail(attempt, error),
                );
                Promise.resolve(attempt.transport.ready).then(
                    () => { if (!attempt.failed) complete(attempt); },
                    error => fail(attempt, error),
                );
            } catch (error) {
                fail(attempt, error);
            }
        }

        deadline = setTimeout(() => complete(null, new Error("Browser transport readiness timed out")), timeoutMs);
        if (!quic) {
            if (websocket) start("websocket", websocket);
            else complete(null, new Error("No approved browser transport is available"));
            return;
        }

        if (websocket) fallbackTimer = setTimeout(() => start("websocket", websocket), fallbackDelayMs);
        start("quic", quic);
    });
}
