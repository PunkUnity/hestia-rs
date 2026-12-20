//! Loopback-only packet delay and bandwidth shaping for the controller timing fixture.

use std::collections::BTreeMap;
use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep_until};

const MAX_QUEUED_PACKETS: usize = 1_024;
const MAX_DOWNLINK_QUEUE: Duration = Duration::from_millis(40);

pub(super) struct Relay {
    pub(super) endpoint: SocketAddr,
    stop: oneshot::Sender<()>,
    task: JoinHandle<io::Result<u64>>,
}

impl Relay {
    pub(super) async fn start(host: SocketAddr, delay: Duration, downlink_mbps: u32) -> io::Result<Self> {
        if !host.ip().is_loopback() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "controller delay requires a loopback host",
            ));
        }
        let socket = UdpSocket::bind(SocketAddr::new(host.ip(), 0)).await?;
        let endpoint = socket.local_addr()?;
        let (stop, stopping) = oneshot::channel();
        let task = tokio::spawn(forward(socket, host, delay, downlink_mbps, stopping));
        Ok(Self { endpoint, stop, task })
    }

    pub(super) async fn finish(self) -> io::Result<u64> {
        let _ = self.stop.send(());
        self.task.await?
    }
}

struct Datagram {
    destination: SocketAddr,
    payload: Vec<u8>,
}

async fn forward(
    socket: UdpSocket,
    host: SocketAddr,
    delay: Duration,
    downlink_mbps: u32,
    mut stop: oneshot::Receiver<()>,
) -> io::Result<u64> {
    let mut buffer = vec![0; 65_536];
    let mut client = None;
    let mut queue = BTreeMap::<(Instant, u64), Datagram>::new();
    let mut order = 0;
    let mut dropped = 0;
    let mut downlink_available = Instant::now();
    let ip_udp_header_bytes = if host.is_ipv4() { 28 } else { 48 };

    loop {
        let deadline = queue.first_key_value().map(|((due, _), _)| *due);
        tokio::select! {
            biased;
            _ = &mut stop => return Ok(dropped),
            _ = sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {
                let (_, datagram) = queue.pop_first().expect("a scheduled datagram");
                socket.send_to(&datagram.payload, datagram.destination).await?;
            }
            received = socket.recv_from(&mut buffer) => {
                let (length, peer) = received?;
                let destination = if peer == host {
                    let Some(client) = client else { continue };
                    client
                } else if peer == *client.get_or_insert(peer) {
                    host
                } else {
                    continue;
                };
                if queue.len() == MAX_QUEUED_PACKETS {
                    return Err(io::Error::other("controller delay relay filled its packet queue"));
                }
                let now = Instant::now();
                let mut departure = now;
                if peer == host && downlink_mbps != 0 {
                    let packet_bits = (length + ip_udp_header_bytes) * 8;
                    departure = downlink_available.max(now)
                        + Duration::from_secs_f64(packet_bits as f64 / (f64::from(downlink_mbps) * 1_000_000.0));
                    if departure - now > MAX_DOWNLINK_QUEUE {
                        dropped += 1;
                        continue;
                    }
                    downlink_available = departure;
                }
                queue.insert((departure + delay, order), Datagram {
                    destination,
                    payload: buffer[..length].to_vec(),
                });
                order += 1;
            }
        }
    }
}
