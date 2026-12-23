//! An ordered, single-controller stream on a claimed WebTransport session.

use std::io;
#[cfg(not(target_arch = "wasm32"))]
use web_transport::RecvStream;
use web_transport::{SendStream, Session};

use crate::{DENIED, READY, Result, read_message, write_message};

const OPEN_GAMEPAD: &[u8] = b"HESTIA/2 GAMEPAD";
const STATE_BYTES: usize = 13;
// Standard GameStream button bits through Y, with bit 11 reserved.
const BUTTON_MASK: u16 = 0xf7ff;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GamepadState {
    pub buttons: u16,
    pub triggers: [u8; 2],
    pub sticks: [i16; 4],
}

fn encode(state: Option<GamepadState>) -> io::Result<[u8; STATE_BYTES]> {
    let mut bytes = [0; STATE_BYTES];
    if let Some(state) = state {
        if state.buttons & !BUTTON_MASK != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unsupported gamepad buttons",
            ));
        }
        bytes[0] = 1;
        bytes[1..3].copy_from_slice(&state.buttons.to_le_bytes());
        bytes[3..5].copy_from_slice(&state.triggers);
        for (target, axis) in bytes[5..].chunks_exact_mut(2).zip(state.sticks) {
            target.copy_from_slice(&axis.to_le_bytes());
        }
    }
    Ok(bytes)
}

#[cfg(not(target_arch = "wasm32"))]
fn decode(bytes: [u8; STATE_BYTES]) -> io::Result<Option<GamepadState>> {
    if bytes == [0; STATE_BYTES] {
        return Ok(None);
    }
    let buttons = u16::from_le_bytes([bytes[1], bytes[2]]);
    if bytes[0] != 1 || buttons & !BUTTON_MASK != 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid gamepad state"));
    }
    let sticks = std::array::from_fn(|axis| {
        let offset = 5 + axis * 2;
        i16::from_le_bytes([bytes[offset], bytes[offset + 1]])
    });
    Ok(Some(GamepadState {
        buttons,
        triggers: [bytes[3], bytes[4]],
        sticks,
    }))
}

/// Open the gamepad stream after a successful media claim. A media-only
/// offer may deny it while continuing to deliver video and audio.
pub async fn open_gamepad(session: &Session) -> Result<Option<GamepadWriter>> {
    let (mut send, recv) = session.open_bi().await?;
    write_message(&mut send, OPEN_GAMEPAD).await?;
    match read_message(recv).await?.as_slice() {
        READY => Ok(Some(GamepadWriter(send))),
        DENIED => Ok(None),
        _ => Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected gamepad response").into()),
    }
}

pub struct GamepadWriter(SendStream);

impl GamepadWriter {
    /// Send a complete state in order. None disconnects the controller.
    /// A cancelled or failed write requires closing this writer because it
    /// can leave part of a state on the stream.
    pub async fn update(&mut self, state: Option<GamepadState>) -> Result<()> {
        write_message(&mut self.0, &encode(state)?).await
    }

    pub fn finish(mut self) -> Result<()> {
        Ok(self.0.finish()?)
    }
}

#[cfg(not(target_arch = "wasm32"))]
async fn read_record<const N: usize>(stream: &mut RecvStream) -> Result<Option<[u8; N]>> {
    let mut bytes = [0; N];
    let mut cursor = 0;
    while cursor < N {
        let Some(chunk) = stream.read(N - cursor).await? else {
            return if cursor == 0 {
                Ok(None)
            } else {
                Err(io::Error::new(io::ErrorKind::UnexpectedEof, "partial gamepad record").into())
            };
        };
        bytes[cursor..cursor + chunk.len()].copy_from_slice(&chunk);
        cursor += chunk.len();
    }
    Ok(Some(bytes))
}

#[cfg(not(target_arch = "wasm32"))]
mod host {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::Duration;

    use tokio::time::timeout;

    use super::{DENIED, GamepadState, OPEN_GAMEPAD, READY, Session, decode, read_record};
    use crate::send_message;

    const MAX_QUEUED_STATES: usize = 32;
    const HANDSHAKE_DEADLINE: Duration = Duration::from_secs(2);

    #[derive(Debug, PartialEq, Eq)]
    pub enum GamepadEvent {
        State(Option<GamepadState>),
        Ended,
    }

    #[derive(Default)]
    pub(crate) struct GamepadQueue {
        states: VecDeque<Option<GamepadState>>,
        ended: bool,
        end_pending: bool,
    }

    type SharedQueue = Arc<Mutex<GamepadQueue>>;
    pub(crate) type GamepadOffer = Arc<OnceLock<SharedQueue>>;

    pub struct GamepadInput(SharedQueue);

    impl GamepadInput {
        pub(crate) fn open(offer: &GamepadOffer) -> Option<Self> {
            let queue = SharedQueue::default();
            offer.set(queue.clone()).ok()?;
            Some(Self(queue))
        }

        /// The host consumes updates using its current controller permission.
        /// Ended tells it to release the device. Older queued states are gone.
        pub fn poll(&mut self) -> Option<GamepadEvent> {
            let mut queue = self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if std::mem::take(&mut queue.end_pending) {
                Some(GamepadEvent::Ended)
            } else {
                queue.states.pop_front().map(GamepadEvent::State)
            }
        }
    }

    fn end(queue: &SharedQueue) {
        let mut queue = queue.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        queue.ended = true;
        queue.end_pending = true;
        queue.states.clear();
    }

    impl Drop for GamepadInput {
        fn drop(&mut self) {
            end(&self.0);
        }
    }

    struct InputLease(SharedQueue);

    impl InputLease {
        fn push(&self, state: Option<GamepadState>) -> bool {
            let mut queue = self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if queue.ended || queue.states.len() == MAX_QUEUED_STATES {
                return false;
            }
            queue.states.push_back(state);
            true
        }
    }

    impl Drop for InputLease {
        fn drop(&mut self) {
            end(&self.0);
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn full_queue_releases_the_controller_without_replaying_stale_state() {
            let offer = GamepadOffer::default();
            let mut input = GamepadInput::open(&offer).unwrap();
            let lease = InputLease(offer.get().unwrap().clone());
            for _ in 0..MAX_QUEUED_STATES {
                assert!(lease.push(Some(GamepadState::default())));
            }
            assert!(!lease.push(None));
            drop(lease);
            assert_eq!(input.poll(), Some(GamepadEvent::Ended));
            assert_eq!(input.poll(), None);
        }

        #[test]
        fn invalid_button_bits_and_disconnected_payloads_are_rejected() {
            let state = GamepadState {
                buttons: 0x0800,
                ..GamepadState::default()
            };
            assert!(super::super::encode(Some(state)).is_err());
            let mut malformed = [0; super::super::STATE_BYTES];
            malformed[1] = 1;
            assert!(decode(malformed).is_err());
            malformed[0] = 2;
            assert!(decode(malformed).is_err());
        }
    }

    pub(crate) async fn serve(session: &Session, offer: GamepadOffer, allowed: impl Fn() -> bool) {
        let mut claimed = false;
        while let Ok((send, mut recv)) = session.accept_bi().await {
            if !matches!(
                timeout(HANDSHAKE_DEADLINE, read_record::<{ OPEN_GAMEPAD.len() }>(&mut recv)).await,
                Ok(Ok(Some(header))) if header == OPEN_GAMEPAD
            ) {
                continue;
            }
            let queue = offer.get().filter(|queue| {
                !claimed && allowed() && !queue.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).ended
            });
            let Some(queue) = queue else {
                let _ = timeout(HANDSHAKE_DEADLINE, send_message(send, DENIED)).await;
                continue;
            };
            let lease = InputLease(queue.clone());
            claimed = true;
            if !matches!(timeout(HANDSHAKE_DEADLINE, send_message(send, READY)).await, Ok(Ok(()))) {
                continue;
            }
            while let Ok(Some(bytes)) = read_record(&mut recv).await {
                if !allowed() {
                    break;
                }
                let Ok(state) = decode(bytes) else { break };
                if !lease.push(state) {
                    break;
                }
                tokio::task::yield_now().await;
            }
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub use host::{GamepadEvent, GamepadInput};
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use host::{GamepadOffer, serve};
