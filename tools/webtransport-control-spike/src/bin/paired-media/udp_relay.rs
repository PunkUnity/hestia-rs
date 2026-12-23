//! A loopback-only relay for exercising the media probe's QUIC path.

use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use tokio::net::UdpSocket;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

const WARMUP: Duration = Duration::from_millis(500);
const MAX_UDP_PACKET: usize = 65_536;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mode {
    Interrupt(Duration),
    Rebind,
}

pub(super) struct Relay {
    endpoint: SocketAddr,
    rebound: Arc<OnceLock<()>>,
    stop: oneshot::Sender<()>,
    task: JoinHandle<io::Result<Stats>>,
}

#[derive(Default)]
pub(super) struct Stats {
    dropped_client: u64,
    dropped_host: u64,
    forwarded_after: u64,
    rebound_ports: Option<(u16, u16)>,
    host_packets_after_rebind: u64,
}

impl Stats {
    pub(super) fn print(&self) {
        println!("interruption_dropped_client_packets={}", self.dropped_client);
        println!("interruption_dropped_host_packets={}", self.dropped_host);
        println!("interruption_forwarded_after={}", self.forwarded_after);
        if let Some((old, new)) = self.rebound_ports {
            println!("rebind_previous_peer_port={old}");
            println!("rebind_new_peer_port={new}");
            println!("rebind_new_path_host_packets={}", self.host_packets_after_rebind);
        }
    }
}

impl Relay {
    pub(super) async fn start(host: SocketAddr, media_ready: Arc<OnceLock<Instant>>, mode: Mode) -> io::Result<Self> {
        if !host.ip().is_loopback() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the test relay requires a loopback WebTransport endpoint",
            ));
        }
        let bind = SocketAddr::new(host.ip(), 0);
        let incoming = UdpSocket::bind(bind).await?;
        let endpoint = incoming.local_addr()?;
        let outgoing = connect_to_host(host).await?;
        let (stop, stopping) = oneshot::channel();
        let rebound = Arc::new(OnceLock::new());
        let task = tokio::spawn(relay(
            incoming,
            outgoing,
            host,
            media_ready,
            mode,
            rebound.clone(),
            stopping,
        ));
        Ok(Self {
            endpoint,
            rebound,
            stop,
            task,
        })
    }

    pub(super) fn endpoint(&self) -> SocketAddr {
        self.endpoint
    }

    pub(super) fn has_rebound(&self) -> bool {
        self.rebound.get().is_some()
    }

    pub(super) async fn finish(self) -> io::Result<Stats> {
        let _ = self.stop.send(());
        self.task.await?
    }
}

enum Packet {
    Client(usize),
    Host(usize),
}

#[derive(PartialEq, Eq, Debug)]
enum Phase {
    WarmingUp,
    Interrupted,
    Restored,
}

fn phase(ready: Option<Instant>, now: Instant, duration: Duration) -> Phase {
    let elapsed = ready
        .and_then(|ready| now.checked_duration_since(ready))
        .and_then(|elapsed| elapsed.checked_sub(WARMUP));
    match elapsed {
        None => Phase::WarmingUp,
        Some(elapsed) if elapsed < duration => Phase::Interrupted,
        Some(_) => Phase::Restored,
    }
}

async fn connect_to_host(host: SocketAddr) -> io::Result<UdpSocket> {
    let socket = UdpSocket::bind(SocketAddr::new(host.ip(), 0)).await?;
    socket.connect(host).await?;
    Ok(socket)
}

async fn relay(
    incoming: UdpSocket,
    mut outgoing: UdpSocket,
    host: SocketAddr,
    media_ready: Arc<OnceLock<Instant>>,
    mode: Mode,
    rebound: Arc<OnceLock<()>>,
    mut stopping: oneshot::Receiver<()>,
) -> io::Result<Stats> {
    let mut from_client = vec![0; MAX_UDP_PACKET];
    let mut from_host = vec![0; MAX_UDP_PACKET];
    let mut client = None;
    let mut stats = Stats::default();

    loop {
        let packet = tokio::select! {
            _ = &mut stopping => return Ok(stats),
            result = incoming.recv_from(&mut from_client) => {
                let (length, address) = result?;
                if *client.get_or_insert(address) != address {
                    continue;
                }
                Packet::Client(length)
            }
            result = outgoing.recv(&mut from_host) => Packet::Host(result?),
        };
        let duration = match mode {
            Mode::Interrupt(duration) => duration,
            Mode::Rebind => Duration::ZERO,
        };
        let phase = phase(media_ready.get().copied(), Instant::now(), duration);
        match packet {
            Packet::Client(_) if phase == Phase::Interrupted => stats.dropped_client += 1,
            Packet::Host(_) if phase == Phase::Interrupted => stats.dropped_host += 1,
            Packet::Client(length) => {
                if mode == Mode::Rebind && phase == Phase::Restored && rebound.get().is_none() {
                    let replacement = connect_to_host(host).await?;
                    stats.rebound_ports = Some((outgoing.local_addr()?.port(), replacement.local_addr()?.port()));
                    outgoing = replacement;
                    let _ = rebound.set(());
                }
                outgoing.send(&from_client[..length]).await?;
                stats.forwarded_after += u64::from(phase == Phase::Restored);
            }
            Packet::Host(length) if let Some(client) = client => {
                incoming.send_to(&from_host[..length], client).await?;
                stats.forwarded_after += u64::from(phase == Phase::Restored);
                stats.host_packets_after_rebind += u64::from(rebound.get().is_some());
            }
            Packet::Host(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interruption_starts_after_media_and_ends_at_the_requested_duration() {
        let ready = Instant::now();
        let duration = Duration::from_millis(350);
        assert_eq!(phase(None, ready, duration), Phase::WarmingUp);
        assert_eq!(phase(Some(ready), ready, duration), Phase::WarmingUp);
        let started = ready + WARMUP;
        assert_eq!(phase(Some(ready), started, duration), Phase::Interrupted);
        assert_eq!(phase(Some(ready), started + duration, duration), Phase::Restored);
    }

    #[tokio::test]
    async fn drops_only_the_relayed_flow() {
        const WAIT: Duration = Duration::from_secs(2);
        let host = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let ready = Arc::new(OnceLock::new());
        let interruption = Relay::start(host.local_addr().unwrap(), ready.clone(), Mode::Interrupt(WAIT))
            .await
            .unwrap();
        let endpoint = interruption.endpoint();
        let mut bytes = [0; 32];

        client.send_to(b"before", endpoint).await.unwrap();
        let (n, relay_host) = tokio::time::timeout(WAIT, host.recv_from(&mut bytes))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&bytes[..n], b"before");

        ready.set(Instant::now() - WARMUP - Duration::from_millis(20)).unwrap();
        client.send_to(b"relayed", endpoint).await.unwrap();
        host.send_to(b"relayed", relay_host).await.unwrap();
        client.send_to(b"direct", host.local_addr().unwrap()).await.unwrap();
        let (n, sender) = tokio::time::timeout(WAIT, host.recv_from(&mut bytes))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sender, client.local_addr().unwrap());
        assert_eq!(&bytes[..n], b"direct");
        assert!(
            tokio::time::timeout(Duration::from_millis(40), client.recv(&mut bytes))
                .await
                .is_err()
        );

        let stats = interruption.finish().await.unwrap();
        assert_eq!(stats.dropped_client, 1);
        assert_eq!(stats.dropped_host, 1);
    }
    #[tokio::test]
    async fn rebinds_only_the_host_facing_socket_after_warmup() {
        const WAIT: Duration = Duration::from_secs(2);
        let host = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let ready = Arc::new(OnceLock::new());
        let relay = Relay::start(host.local_addr().unwrap(), ready.clone(), Mode::Rebind)
            .await
            .unwrap();
        let endpoint = relay.endpoint();
        let mut bytes = [0; 32];

        client.send_to(b"before", endpoint).await.unwrap();
        let (n, previous) = tokio::time::timeout(WAIT, host.recv_from(&mut bytes))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&bytes[..n], b"before");
        assert!(!relay.has_rebound());
        ready.set(Instant::now() - WARMUP).unwrap();

        client.send_to(b"after", endpoint).await.unwrap();
        let (n, rebound) = tokio::time::timeout(WAIT, host.recv_from(&mut bytes))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&bytes[..n], b"after");
        assert_ne!(previous, rebound);
        assert!(relay.has_rebound());
        host.send_to(b"reply", rebound).await.unwrap();
        let (n, peer) = tokio::time::timeout(WAIT, client.recv_from(&mut bytes))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&bytes[..n], b"reply");
        assert_eq!(peer, endpoint);

        let stats = relay.finish().await.unwrap();
        assert_eq!(stats.rebound_ports, Some((previous.port(), rebound.port())));
        assert_eq!(stats.host_packets_after_rebind, 1);
    }
}
