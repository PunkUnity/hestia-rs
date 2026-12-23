//! The client's microphone, sent to the host with Apollo's microphone
//! passthrough, which Hermes speaks too: one UDP packet per Opus frame, a
//! 12-byte header and the frame, encrypted like the audio the host sends.

use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::Instant;

use hestia_crypto::stream::cbc_encrypt_pkcs7;
use log::debug;

use crate::video::bind_udp_from;

/// The format the host decodes: mono Opus at this rate.
pub const SAMPLE_RATE: u32 = 48_000;
/// 20 ms, the frame size other clients send. The host plays from a buffer
/// of 30 ms, so a longer one would leave it dry between packets.
pub const FRAME_SAMPLES: usize = 960;

const PACKET_TYPE_OPUS: u8 = 0x61;
const SSRC: u32 = 0x1234_5678;

/// Where the microphone's packets go, for as long as the stream runs. A
/// microphone that is muted and opened again keeps the same one: the host
/// drops packets older than the last it heard.
#[derive(Debug)]
pub struct MicrophoneSender {
    socket: UdpSocket,
    remote: SocketAddr,
    key: [u8; 16],
    key_id: u32,
    sequence: AtomicU16,
    started: Instant,
}

impl MicrophoneSender {
    /// `key` and `key_id` are the stream's `rikey` and `rikeyid`.
    pub(crate) fn new(remote: SocketAddr, local: Option<SocketAddr>, key: [u8; 16], key_id: u32) -> io::Result<Self> {
        let socket = bind_udp_from(&remote, local)?;
        if let Err(e) = crate::qos::mark_interactive(&socket, &remote) {
            debug!("could not mark the microphone's packets: {e}");
        }
        Ok(Self {
            socket,
            remote,
            key,
            key_id,
            sequence: AtomicU16::new(0),
            started: Instant::now(),
        })
    }

    /// Sends one Opus frame.
    pub fn send(&self, opus: &[u8]) -> io::Result<()> {
        let sequence = self.sequence.fetch_add(1, Ordering::Relaxed);
        let packet = encode(
            &self.key,
            self.key_id,
            sequence,
            self.started.elapsed().as_millis() as u32,
            opus,
        );
        self.socket.send_to(&packet, self.remote).map(drop)
    }
}

fn encode(key: &[u8; 16], key_id: u32, sequence: u16, timestamp: u32, opus: &[u8]) -> Vec<u8> {
    let mut iv = [0; 16];
    iv[..4].copy_from_slice(&key_id.wrapping_add(u32::from(sequence)).to_be_bytes());
    let mut packet = vec![0, PACKET_TYPE_OPUS];
    packet.extend(sequence.to_le_bytes());
    packet.extend(timestamp.to_le_bytes());
    packet.extend(SSRC.to_le_bytes());
    packet.extend(cbc_encrypt_pkcs7(key, &iv, opus));
    packet
}

#[cfg(test)]
mod tests {
    use hestia_crypto::stream::cbc_decrypt_pkcs7;

    use super::*;

    #[test]
    fn packets_have_the_layout_the_host_reads() {
        let packet = encode(&[7; 16], 0xffff_ffff, 2, 0x0102_0304, b"opus");
        assert_eq!(
            packet[..12],
            [0, 0x61, 2, 0, 0x04, 0x03, 0x02, 0x01, 0x78, 0x56, 0x34, 0x12]
        );
        // The key id wraps around like the host's.
        let mut iv = [0; 16];
        iv[3] = 1;
        assert_eq!(cbc_decrypt_pkcs7(&[7; 16], &iv, &packet[12..]).unwrap(), b"opus");
    }
}
