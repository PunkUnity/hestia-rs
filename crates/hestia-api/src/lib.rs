//! Client for the Hestia protocol v1, the optional API Hermes exposes next to
//! the standard GameStream endpoints (capabilities, session preparation,
//! diagnostics, clipboard, server commands...).
//!
//! Everything here is optional: callers should probe [`HestiaApi::capabilities`]
//! and fall back to plain GameStream behaviour when it fails. Endpoints other
//! than `capabilities` authenticate with the paired client certificate, so
//! they only work after pairing.

pub mod types;

use std::net::SocketAddr;
use std::time::Duration;

use hestia_nvhttp::NvHttpClient;
use hestia_nvhttp::http::Request;
use serde::Serialize;
use serde::de::DeserializeOwned;

pub use types::*;

const BASE: &str = "/api/hestia/v1";
const CAPABILITIES_TIMEOUT: Duration = Duration::from_secs(2);
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);
/// The host answers once the app and its undo commands are done.
const RECOVER_TIMEOUT: Duration = Duration::from_secs(30);
const CLIPBOARD_TIMEOUT: Duration = Duration::from_secs(1);
const REPORT_TIMEOUT: Duration = Duration::from_secs(15);
/// Clipboard payload limit enforced by Hestia/Hermes.
pub const MAX_CLIPBOARD_BYTES: usize = 64 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error(transparent)]
    Transport(#[from] hestia_nvhttp::NvHttpError),
    #[error("host answered {status} ({code}): {message}")]
    Host { status: u16, code: String, message: String },
    #[error("invalid JSON from host: {0}")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Rejected(String),
}

impl ApiError {
    /// The host doesn't implement the Hestia API (plain Sunshine/Apollo).
    pub fn is_unsupported(&self) -> bool {
        matches!(self, Self::Host { status: 404, .. })
    }

    pub fn is_permission_denied(&self) -> bool {
        matches!(self, Self::Host { status: 403, .. })
    }
}

pub type Result<T, E = ApiError> = std::result::Result<T, E>;

/// Borrowing view over an [`NvHttpClient`]: same host, same identity, same
/// pinned certificate, but the web/API port.
pub struct HestiaApi<'a> {
    client: &'a NvHttpClient,
}

fn decode_response<T: DeserializeOwned>(response: hestia_nvhttp::http::Response) -> Result<T> {
    if !response.is_success() {
        let body: types::ErrorEnvelope = serde_json::from_slice(&response.body).unwrap_or_default();
        return Err(ApiError::Host {
            status: response.status,
            code: body.error.code,
            message: body.error.message,
        });
    }
    Ok(serde_json::from_slice(&response.body)?)
}

/// The key is deliberately excluded from Debug output.
#[derive(serde::Deserialize)]
pub struct MediaProbeOffer {
    pub port: u16,
    pub key: String,
    pub packets: [u32; 3],
    pub interval_ms: u64,
}

impl<'a> HestiaApi<'a> {
    pub fn new(client: &'a NvHttpClient) -> Self {
        Self { client }
    }

    fn call<T: DeserializeOwned>(&self, request: Request<'_>, timeout: Duration) -> Result<T> {
        let response = self.client.https_request(self.client.api_port(), &request, timeout)?;
        decode_response(response)
    }

    fn get<T: DeserializeOwned>(&self, path: &str, timeout: Duration) -> Result<T> {
        let target = format!("{BASE}{path}");
        let request = Request::get(&target);
        if matches!(path, "/capabilities" | "/diagnostics") {
            return decode_response(self.client.https_api_probe(&request, timeout)?);
        }
        self.call(request, timeout)
    }

    fn post<T: DeserializeOwned, B: Serialize>(&self, path: &str, body: &B, timeout: Duration) -> Result<T> {
        let target = format!("{BASE}{path}");
        let json = serde_json::to_vec(body)?;
        self.call(Request::post_json(&target, &json), timeout)
    }

    fn post_ok<B: Serialize>(&self, path: &str, body: &B, timeout: Duration) -> Result<()> {
        let value: serde_json::Value = self.post(path, body, timeout)?;
        ensure_ok(&value)
    }

    /// Open a short authenticated UDP media probe without starting an app.
    pub fn start_media_probe(
        &self,
        bitrate_kbps: u32,
        packet_size: u32,
    ) -> Result<(std::net::SocketAddr, MediaProbeOffer)> {
        let body =
            serde_json::to_vec(&serde_json::json!({ "bitrate_kbps": bitrate_kbps, "packet_size": packet_size }))?;
        let target = format!("{BASE}/stream/probe");
        let (response, peer) = self.client.https_request_with_peer(
            self.client.api_port(),
            &Request::post_json(&target, &body),
            DEFAULT_TIMEOUT,
        )?;
        let offer: MediaProbeOffer = decode_response(response)?;
        let mut peer = peer.ok_or_else(|| ApiError::Rejected("paired HTTPS peer address is unavailable".into()))?;
        peer.set_port(offer.port);
        Ok((peer, offer))
    }

    /// Probes the host. Plain GameStream hosts answer 404 here
    /// ([`ApiError::is_unsupported`]).
    pub fn capabilities(&self) -> Result<Capabilities> {
        self.get("/capabilities", CAPABILITIES_TIMEOUT)
    }

    /// Query the paired HTTPS responder for the optional WebTransport status endpoint.
    ///
    /// Use the authenticated HTTPS peer's host and the advertised UDP port. Hosts
    /// without a supported advertisement leave the caller on the existing path.
    pub fn webtransport_control_endpoint(&self) -> Result<Option<SocketAddr>> {
        let request = Request::get("/api/hestia/v1/capabilities");
        let (response, peer) =
            self.client
                .https_request_with_peer(self.client.api_port(), &request, CAPABILITIES_TIMEOUT)?;
        let capabilities: Capabilities = match decode_response(response) {
            Ok(capabilities) => capabilities,
            Err(error) if error.is_unsupported() => return Ok(None),
            Err(error) => return Err(error),
        };
        if !capabilities.is_compatible() {
            return Ok(None);
        }
        Ok(peer.and_then(|peer| capabilities.features.webtransport_control?.endpoint(peer)))
    }

    /// Asks the host to set up the display/session before `/launch`.
    pub fn prepare_session(&self, request: &SessionPrepareRequest) -> Result<SessionPrepareResponse> {
        let response: SessionPrepareResponse = self.post("/session/prepare", request, DEFAULT_TIMEOUT)?;
        if !response.ok || response.session_id.is_empty() {
            return Err(ApiError::Rejected("session prepare was not accepted".into()));
        }
        Ok(response)
    }

    /// Clears this client's prepared session and stops the stream it owns.
    pub fn stop_session(&self) -> Result<()> {
        self.post_ok("/session/stop", &serde_json::json!({}), DEFAULT_TIMEOUT)
    }

    pub fn display_status(&self) -> Result<serde_json::Value> {
        self.get("/display/status", DEFAULT_TIMEOUT)
    }

    pub fn recover_display(&self, force: bool) -> Result<serde_json::Value> {
        self.post(
            "/display/recover",
            &serde_json::json!({ "force": force }),
            RECOVER_TIMEOUT,
        )
    }

    pub fn client_permissions(&self) -> Result<ClientPermissions> {
        self.get("/client/permissions", DEFAULT_TIMEOUT)
    }

    /// Live runtime status, readiness preflight and optional dependencies.
    /// Kept as raw JSON: the document is large and still evolving.
    pub fn diagnostics(&self) -> Result<serde_json::Value> {
        self.get("/diagnostics", DEFAULT_TIMEOUT)
    }

    pub fn clipboard(&self) -> Result<String> {
        let value: serde_json::Value = self.get("/clipboard", CLIPBOARD_TIMEOUT)?;
        ensure_ok(&value)?;
        let parsed: types::ClipboardText = serde_json::from_value(value)?;
        parsed
            .text
            .ok_or_else(|| ApiError::Rejected("clipboard response has no text".into()))
    }

    pub fn set_clipboard(&self, text: &str) -> Result<()> {
        if text.contains('\0') || text.len() > MAX_CLIPBOARD_BYTES {
            return Err(ApiError::Rejected("clipboard text is too large or contains NUL".into()));
        }
        self.post_ok("/clipboard", &serde_json::json!({ "text": text }), CLIPBOARD_TIMEOUT)
    }

    /// [`Self::diagnostics`] parsed into the sections clients present.
    pub fn host_diagnostics(&self) -> Result<HostDiagnostics> {
        Ok(HostDiagnostics::from_value(&self.diagnostics()?))
    }

    /// The host's full diagnostic report (plain text: logs, device and
    /// configuration details). Can be large; never log its contents.
    pub fn diagnostics_report(&self) -> Result<String> {
        let target = format!("{BASE}/diagnostics/report");
        let response = self
            .client
            .https_request(self.client.api_port(), &Request::get(&target), REPORT_TIMEOUT)?;
        if !response.is_success() {
            let body: types::ErrorEnvelope = serde_json::from_slice(&response.body).unwrap_or_default();
            return Err(ApiError::Host {
                status: response.status,
                code: body.error.code,
                message: body.error.message,
            });
        }
        if response.body.is_empty() || response.body.len() > MAX_DIAGNOSTIC_REPORT_BYTES {
            return Err(ApiError::Rejected("the diagnostic report is empty or too large".into()));
        }
        Ok(String::from_utf8_lossy(&response.body).into_owned())
    }

    /// How Hermes serves the current stream (capture path, encoder, GPU).
    /// Hosts without the endpoint answer 404 ([`ApiError::is_unsupported`]).
    pub fn stream_info(&self) -> Result<StreamReadiness> {
        let envelope: types::StreamInfoEnvelope = self.get("/stream/info", DEFAULT_TIMEOUT)?;
        envelope
            .readiness
            .ok_or_else(|| ApiError::Rejected("stream info has no readiness check".into()))
    }

    pub fn commands(&self) -> Result<Vec<ServerCommand>> {
        let list: types::CommandList = self.get("/commands", DEFAULT_TIMEOUT)?;
        Ok(list.commands)
    }

    pub fn run_command(&self, id: u32) -> Result<()> {
        self.post_ok("/commands/run", &serde_json::json!({ "id": id }), DEFAULT_TIMEOUT)
    }
}

fn ensure_ok(value: &serde_json::Value) -> Result<()> {
    if value.get("ok").and_then(|v| v.as_bool()) == Some(true) {
        Ok(())
    } else {
        Err(ApiError::Rejected("host did not report ok".into()))
    }
}
