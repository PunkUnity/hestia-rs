//! The shared status client can also be built against the browser backend.

pub mod browser_auth_fixture;
pub mod browser_media_fixture;

pub use hestia_webtransport::probe;

#[cfg(target_arch = "wasm32")]
mod browser_live;
#[cfg(target_arch = "wasm32")]
pub use browser_live::browser_receive_media;

#[cfg(not(target_arch = "wasm32"))]
pub mod paired_endpoint;

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen::prelude::wasm_bindgen]
pub async fn browser_status(
    endpoint: String,
    certificate_hash: Vec<u8>,
    sign: js_sys::Function,
    public_key: Vec<u8>,
    frame: Option<js_sys::Function>,
    audio: Option<js_sys::Function>,
    request_keyframe: bool,
    h264: bool,
) -> Result<bool, wasm_bindgen::JsValue> {
    use browser_media_fixture::{FixtureCodec, REQUEST_KEYFRAME, START, START_WITH_FEEDBACK};
    use futures_util::FutureExt;
    use hestia_webtransport::browser_auth::CERTIFICATE_HASH_LEN;
    use hestia_webtransport::media::{OPUS_DATAGRAM, OpusReorderBuffer, VIDEO_DATAGRAM, parse_opus_datagram};
    use wasm_bindgen::JsValue;

    let certificate_hash: [u8; CERTIFICATE_HASH_LEN] = certificate_hash
        .try_into()
        .map_err(|_| JsValue::from_str("expected a SHA-256 certificate hash"))?;
    let session = connect_browser(&endpoint, &certificate_hash).await?;
    let result = async {
        sign_challenge(&session, &sign, public_key, &certificate_hash).await?;
        let ready = probe(&session)
            .await
            .map_err(|error| JsValue::from_str(&error.to_string()))?;
        if let Some(callback) = frame.filter(|_| ready) {
            let control = session
                .open_uni()
                .await
                .map_err(|error| JsValue::from_str(&error.to_string()))?;
            let start = if request_keyframe { START_WITH_FEEDBACK } else { START };
            browser_auth_fixture::send(control, start)
                .await
                .map_err(|error| JsValue::from_str(&error.to_string()))?;
            let codec = if h264 { FixtureCodec::H264 } else { FixtureCodec::Vp8 };
            let mut assembler = hestia_webtransport::media::VideoFrameAssembler::default();
            let mut next = 0;
            let mut audio_buffer = OpusReorderBuffer::default();
            let mut audio_reordered = 0;
            let audio_count = if audio.is_some() {
                browser_media_fixture::AUDIO_PACKET_COUNT
            } else {
                0
            };
            let mut audio_ending = audio.is_some();
            let audio_end = wait_for_audio_tail(&session, audio_ending).fuse();
            futures_util::pin_mut!(audio_end);
            while next < browser_media_fixture::FRAME_COUNT || audio_ending {
                let incoming = session.recv_datagram().fuse();
                futures_util::pin_mut!(incoming);
                let datagram = futures_util::select_biased! {
                    data = incoming => data.map_err(|error| JsValue::from_str(&error.to_string()))?,
                    end = audio_end => {
                        let end = end?;
                        if end as usize != audio_count {
                            return Err(JsValue::from_str("Opus stream end is outside the fixture range"));
                        }
                        audio_buffer.finish(end).map_err(|error| JsValue::from_str(&error.to_string()))?;
                        let callback = audio.as_ref().ok_or_else(|| JsValue::from_str("unexpected Opus stream end"))?;
                        dispatch_audio(&mut audio_buffer, callback, audio_reordered)?;
                        audio_ending = false;
                        continue;
                    }
                };
                match datagram.first() {
                    Some(&OPUS_DATAGRAM) => {
                        let Some(callback) = &audio else {
                            return Err(JsValue::from_str("unexpected Opus datagram"));
                        };
                        let (sequence, timestamp_us, packet) =
                            parse_opus_datagram(&datagram).map_err(|error| JsValue::from_str(&error.to_string()))?;
                        if sequence as usize >= audio_count {
                            return Err(JsValue::from_str("Opus packet is outside the fixture range"));
                        }
                        let reordered = audio_buffer
                            .insert(sequence, timestamp_us, packet)
                            .map_err(|error| JsValue::from_str(&error.to_string()))?;
                        audio_reordered += u32::from(reordered);
                        dispatch_audio(&mut audio_buffer, callback, audio_reordered)?;
                        continue;
                    }
                    Some(&VIDEO_DATAGRAM) => {}
                    _ => return Err(JsValue::from_str("unknown WebTransport media datagram")),
                }
                let new_gap = assembler
                    .insert_recovering(&datagram)
                    .map_err(|error| JsValue::from_str(&error.to_string()))?;
                if new_gap && request_keyframe {
                    let control = session
                        .open_uni()
                        .await
                        .map_err(|error| JsValue::from_str(&error.to_string()))?;
                    browser_auth_fixture::send(control, REQUEST_KEYFRAME)
                        .await
                        .map_err(|error| JsValue::from_str(&error.to_string()))?;
                }
                while let Some(frame) = assembler.take_next_recovering(|frame| codec.is_keyframe(frame)) {
                    dispatch_video(&callback, &frame, codec.is_keyframe(&frame.bytes))?;
                    next = frame.number as usize + 1;
                }
            }
        }
        Ok(ready)
    }
    .await;
    session.close(0, "status probe complete");
    result
}

#[cfg(target_arch = "wasm32")]
async fn connect_browser(
    endpoint: &str,
    certificate_hash: &[u8; hestia_webtransport::browser_auth::CERTIFICATE_HASH_LEN],
) -> Result<web_transport::Session, wasm_bindgen::JsValue> {
    use wasm_bindgen::JsValue;

    let url = url::Url::parse(endpoint).map_err(|error| JsValue::from_str(&error.to_string()))?;
    let client = web_transport::ClientBuilder::new()
        .with_server_certificate_hashes(vec![certificate_hash.to_vec()])
        .map_err(|error| JsValue::from_str(&error.to_string()))?;
    client
        .connect(url)
        .await
        .map_err(|error| JsValue::from_str(&error.to_string()))
}

#[cfg(target_arch = "wasm32")]
fn dispatch_video(
    callback: &js_sys::Function,
    frame: &hestia_webtransport::media::VideoFrame,
    keyframe: bool,
) -> Result<(), wasm_bindgen::JsValue> {
    use wasm_bindgen::JsValue;

    callback.call4(
        &JsValue::UNDEFINED,
        &JsValue::from_f64(f64::from(frame.number)),
        &JsValue::from_f64(frame.timestamp_us as f64),
        &js_sys::Uint8Array::from(frame.bytes.as_slice()),
        &JsValue::from_bool(keyframe),
    )?;
    Ok(())
}

#[cfg(target_arch = "wasm32")]
fn dispatch_audio(
    buffer: &mut hestia_webtransport::media::OpusReorderBuffer,
    callback: &js_sys::Function,
    reordered: u32,
) -> Result<(), wasm_bindgen::JsValue> {
    use hestia_webtransport::media::AudioPlayout;
    use wasm_bindgen::JsValue;

    while let Some(interval) = buffer.take_next() {
        let (sequence, timestamp, data) = match interval {
            AudioPlayout::Opus {
                sequence,
                timestamp_us,
                packet,
            } => (
                sequence,
                JsValue::from_f64(timestamp_us as f64),
                js_sys::Uint8Array::from(packet.as_slice()).into(),
            ),
            AudioPlayout::Gap { sequence } => (sequence, JsValue::NULL, JsValue::NULL),
        };
        callback.call4(
            &JsValue::UNDEFINED,
            &JsValue::from_f64(f64::from(sequence)),
            &timestamp,
            &data,
            &JsValue::from_f64(f64::from(reordered)),
        )?;
    }
    Ok(())
}

#[cfg(target_arch = "wasm32")]
async fn wait_for_audio_tail(
    session: &web_transport::Session,
    audio_enabled: bool,
) -> Result<u32, wasm_bindgen::JsValue> {
    use wasm_bindgen::JsValue;

    if !audio_enabled {
        return std::future::pending().await;
    }
    let incoming = session
        .accept_uni()
        .await
        .map_err(|error| JsValue::from_str(&error.to_string()))?;
    let end = browser_auth_fixture::receive::<8>(incoming)
        .await
        .map_err(|error| JsValue::from_str(&error.to_string()))?;
    if !end.starts_with(browser_media_fixture::AUDIO_END_TAG) {
        return Err(JsValue::from_str("invalid Opus end marker"));
    }
    let window = web_sys::window().ok_or_else(|| JsValue::from_str("browser window unavailable"))?;
    let timeout = js_sys::Promise::new(&mut |resolve, reject| {
        if let Err(error) = window.set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, 60) {
            let _ = reject.call1(&JsValue::UNDEFINED, &error);
        }
    });
    wasm_bindgen_futures::JsFuture::from(timeout).await?;
    Ok(u32::from_le_bytes(end[4..].try_into().unwrap()))
}

#[cfg(target_arch = "wasm32")]
async fn sign_challenge(
    session: &web_transport::Session,
    sign: &js_sys::Function,
    public_key: Vec<u8>,
    certificate_hash: &[u8; hestia_webtransport::browser_auth::CERTIFICATE_HASH_LEN],
) -> Result<(), wasm_bindgen::JsValue> {
    use hestia_webtransport::browser_auth::{PUBLIC_KEY_LEN, SIGNATURE_LEN, begin, respond};
    use js_sys::{Promise, Uint8Array};
    use wasm_bindgen::{JsCast, JsValue};
    use wasm_bindgen_futures::JsFuture;

    let public_key: [u8; PUBLIC_KEY_LEN] = public_key
        .try_into()
        .map_err(|_| JsValue::from_str("invalid browser public key length"))?;
    let (outgoing, challenge) = begin(session, &public_key, certificate_hash)
        .await
        .map_err(|error| JsValue::from_str(&error.to_string()))?;
    let promise = sign
        .call1(&JsValue::UNDEFINED, &Uint8Array::from(challenge.as_slice()))?
        .dyn_into::<Promise>()?;
    let signature = JsFuture::from(promise).await?.dyn_into::<Uint8Array>()?;
    let signature: [u8; SIGNATURE_LEN] = signature
        .to_vec()
        .try_into()
        .map_err(|_| JsValue::from_str("invalid browser signature length"))?;
    respond(outgoing, &signature)
        .await
        .map_err(|error| JsValue::from_str(&error.to_string()))
}
