//! Ticketed H.264 and Opus receive path for the browser prototype.

use std::cell::Cell;
use std::rc::Rc;

use futures_util::{FutureExt, pin_mut, select_biased};
use hestia_webtransport::browser_auth::CERTIFICATE_HASH_LEN;
use hestia_webtransport::gamepad::{GamepadState, open_gamepad};
use hestia_webtransport::media::{
    OPUS_DATAGRAM, OpusReorderBuffer, VIDEO_DATAGRAM, VIDEO_REPAIR_DATAGRAM, VideoFrameAssembler, parse_opus_datagram,
};
use hestia_webtransport::{MEDIA_TICKET_BYTES, MediaTicket, attach_media_with_video_repair, request_keyframe};
use js_sys::{Function, Int32Array, Promise};
use wasm_bindgen::{JsCast, JsValue, prelude::wasm_bindgen};
use wasm_bindgen_futures::{JsFuture, spawn_local};

use crate::browser_media_fixture::FixtureCodec;
use crate::{connect_browser, dispatch_audio, dispatch_video, sign_challenge};

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace = performance, js_name = now)]
    fn monotonic_now_ms() -> f64;
}

const KEYFRAME_RETRY_MS: f64 = 500.0;

/// Claim a ticket from the paired launch and deliver live encoded media to JS.
/// The callbacks receive transport sequence numbers and source timestamps.
/// Resolve stop to cancel reception and close any established session.
/// A preconnected transport is the native WebTransport chosen by the browser
/// readiness race. It can be omitted by callers without a fallback route.
/// When supplied, gamepad receives status strings and is called without
/// arguments to await each state. Null disconnects and undefined finishes.
#[wasm_bindgen]
pub async fn browser_receive_media(
    endpoint: String,
    certificate_hash: Vec<u8>,
    public_key: Vec<u8>,
    sign: Function,
    ticket: Vec<u8>,
    on_ready: Function,
    on_video: Function,
    on_audio: Function,
    stop: Promise,
    gamepad: Option<Function>,
    transport: Option<web_sys::WebTransport>,
) -> Result<(), JsValue> {
    let certificate_hash: [u8; CERTIFICATE_HASH_LEN] = certificate_hash
        .try_into()
        .map_err(|_| JsValue::from_str("expected a SHA-256 certificate hash"))?;
    let ticket: [u8; MEDIA_TICKET_BYTES] = ticket
        .try_into()
        .map_err(|_| JsValue::from_str("invalid browser media ticket length"))?;

    let stop = JsFuture::from(stop).fuse();
    pin_mut!(stop);
    let session = if let Some(transport) = transport {
        let url = url::Url::parse(&endpoint).map_err(|error| JsValue::from_str(&error.to_string()))?;
        web_transport::Session::from(web_transport::wasm::Session::new(transport, url))
    } else {
        let connect = connect_browser(&endpoint, &certificate_hash).fuse();
        pin_mut!(connect);
        select_biased! {
            stopped = stop => return stopped.map(|_| ()),
            connected = connect => connected?,
        }
    };
    let result = {
        let receive = async {
            sign_challenge(&session, &sign, public_key, &certificate_hash).await?;
            if !attach_media_with_video_repair(&session, MediaTicket::from_bytes(ticket))
                .await
                .map_err(|error| JsValue::from_str(&error.to_string()))?
            {
                return Err(JsValue::from_str("browser media offer denied"));
            }
            on_ready.call0(&JsValue::UNDEFINED)?;
            let media = receive_media(&session, &on_video, &on_audio).fuse();
            let Some(gamepad) = gamepad else { return media.await };
            let input = drive_gamepad(&session, &gamepad).fuse();
            pin_mut!(media, input);
            select_biased! {
                _ = input => media.await,
                result = media => result,
            }
        }
        .fuse();
        pin_mut!(receive);
        select_biased! {
            stopped = stop => stopped.map(|_| ()),
            result = receive => result,
        }
    };
    session.close(0, "browser media ended");
    result
}

async fn drive_gamepad(session: &web_transport::Session, callback: &Function) {
    let report = |status: &str| callback.call1(&JsValue::UNDEFINED, &JsValue::from_str(status));
    let result = async {
        let Some(mut writer) = open_gamepad(session).await.map_err(gamepad_error)? else {
            report("denied")?;
            return Ok(());
        };
        report("ready")?;
        loop {
            let update = callback.call0(&JsValue::UNDEFINED)?;
            let value = JsFuture::from(Promise::resolve(&update)).await?;
            if value.is_undefined() {
                writer.finish().map_err(gamepad_error)?;
                report("ended")?;
                return Ok(());
            }
            let state = if value.is_null() {
                None
            } else {
                Some(gamepad_state(value)?)
            };
            writer.update(state).await.map_err(gamepad_error)?;
        }
    }
    .await;
    if let Err(error) = result {
        let _ = callback.call2(&JsValue::UNDEFINED, &JsValue::from_str("unavailable"), &error);
    }
}

fn gamepad_error(error: hestia_webtransport::Error) -> JsValue {
    JsValue::from_str(&error.to_string())
}

fn gamepad_state(value: JsValue) -> Result<GamepadState, JsValue> {
    let invalid = || JsValue::from_str("invalid browser gamepad state");
    let data = value.dyn_into::<Int32Array>().map_err(|_| invalid())?;
    if data.length() != 7 {
        return Err(invalid());
    }
    let mut state = [0; 7];
    data.copy_to(&mut state);
    let [buttons, lt, rt, lx, ly, rx, ry] = state;
    Ok(GamepadState {
        buttons: buttons.try_into().map_err(|_| invalid())?,
        triggers: [
            lt.try_into().map_err(|_| invalid())?,
            rt.try_into().map_err(|_| invalid())?,
        ],
        sticks: [
            lx.try_into().map_err(|_| invalid())?,
            ly.try_into().map_err(|_| invalid())?,
            rx.try_into().map_err(|_| invalid())?,
            ry.try_into().map_err(|_| invalid())?,
        ],
    })
}

async fn receive_media(session: &web_transport::Session, video: &Function, audio: &Function) -> Result<(), JsValue> {
    let mut assembler = VideoFrameAssembler::waiting_for_keyframe();
    let mut audio_buffer = OpusReorderBuffer::for_live_stream();
    let mut reordered = 0u32;
    // The sender requests the first keyframe as part of the claim.
    let mut last_request_ms = monotonic_now_ms();
    let request_pending = Rc::new(Cell::new(false));
    let is_keyframe = |frame: &[u8]| FixtureCodec::H264.is_keyframe(frame);
    loop {
        let datagram = session
            .recv_datagram()
            .await
            .map_err(|error| JsValue::from_str(&error.to_string()))?;
        match datagram.first() {
            Some(&VIDEO_DATAGRAM | &VIDEO_REPAIR_DATAGRAM) => {
                assembler
                    .insert_recovering(&datagram)
                    .map_err(|error| JsValue::from_str(&error.to_string()))?;
                while let Some(frame) = assembler.take_next_recovering(is_keyframe) {
                    dispatch_video(video, &frame, is_keyframe(&frame.bytes))?;
                }
            }
            Some(&OPUS_DATAGRAM) => {
                let (sequence, timestamp_us, packet) =
                    parse_opus_datagram(&datagram).map_err(|error| JsValue::from_str(&error.to_string()))?;
                let arrived_behind = audio_buffer
                    .insert(sequence, timestamp_us, packet)
                    .map_err(|error| JsValue::from_str(&error.to_string()))?;
                reordered = reordered.saturating_add(u32::from(arrived_behind));
                dispatch_audio(&mut audio_buffer, audio, reordered)?;
            }
            _ => return Err(JsValue::from_str("unknown WebTransport media datagram")),
        }
        if assembler.needs_keyframe() {
            let now = monotonic_now_ms();
            if now - last_request_ms >= KEYFRAME_RETRY_MS && !request_pending.replace(true) {
                last_request_ms = now;
                let request_pending = request_pending.clone();
                let session = session.clone();
                spawn_local(async move {
                    // A delayed or unsupported request cannot stall datagram reception.
                    let _ = request_keyframe(&session).await;
                    request_pending.set(false);
                });
            }
        }
    }
}
