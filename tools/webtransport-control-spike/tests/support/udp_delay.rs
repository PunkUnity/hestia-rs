//! Loopback-only packet delay for the controller timing fixture.

use std::collections::VecDeque;
use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep_until};

const MAX_QUEUED_PACKETS: usize = 1_024;

pub(super) struct Relay {
    pub(super) endpoint: SocketAddr,
    stop: oneshot::Sender<()>,
    task: JoinHandle<io::Result<()>>,
}

impl Relay {
    pub(super) async fn start(host: SocketAddr, delay: Duration) -> io::Result<Self> {
        if !host.ip().is_loopback() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "controller delay requires a loopback host",
            ));
        }
        let socket = UdpSocket::bind(SocketAddr::new(host.ip(), 0)).await?;
        let endpoint = socket.local_addr()?;
        let (stop, stopping) = oneshot::channel();
        let task = tokio::spawn(forward(socket, host, delay, stopping));
        Ok(Self { endpoint, stop, task })
    }

    pub(super) async fn finish(self) -> io::Result<()> {
        let _ = self.stop.send(());
        self.task.await?
    }
}

struct Datagram {
    deadline: Instant,
    destination: SocketAddr,
    payload: Vec<u8>,
}

async fn forward(
    socket: UdpSocket,
    host: SocketAddr,
    delay: Duration,
    mut stop: oneshot::Receiver<()>,
) -> io::Result<()> {
    let mut buffer = vec![0; 65_536];
    let mut client = None;
    let mut queue: VecDeque<Datagram> = VecDeque::new();

    loop {
        let deadline = queue.front().map(|datagram| datagram.deadline);
        tokio::select! {
            biased;
            _ = &mut stop => return Ok(()),
            _ = sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {
                let datagram = queue.pop_front().expect("a scheduled datagram");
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
                queue.push_back(Datagram {
                    deadline: Instant::now() + delay,
                    destination,
                    payload: buffer[..length].to_vec(),
                });
            }
        }
    }
}
