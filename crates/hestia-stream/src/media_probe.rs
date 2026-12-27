//! Short, paired UDP packet train for measuring a prospective media route.

use std::fmt::Write as _;
use std::io;
use std::net::SocketAddr;
use std::time::{Duration, Instant, SystemTime};

use hestia_crypto::stream::{gcm_decrypt, gcm_encrypt};

/// Keep the bandwidth test bounded independently of the stream setting.
pub const MIN_RATE_KBPS: u32 = 1_000;
pub const MAX_RATE_KBPS: u32 = 100_000;

const RATES: [u32; 3] = [50, 75, 100];
const INTERVAL_MS: u64 = 400;
const MAX_LOSS_PERCENT: f64 = 0.5;
const MAX_DELAY_VARIATION_MS: f64 = 10.0;
const MIN_GOODPUT_PERCENT: u32 = 95;
const START_MARKER: &[u8; 8] = b"HSPROBE2";
const TAG_SIZE: usize = 16;
const PROOF_SIZE: usize = TAG_SIZE + START_MARKER.len();

#[derive(Debug, Clone, Copy)]
pub struct Sample {
    pub offered_kbps: u32,
    pub received_kbps: u32,
    pub lost_percent: f64,
    pub delay_variation_p95_ms: f64,
    scheduled_kbps: u32,
    expected_packets: u32,
    received_packets: u32,
    send_span_us: u64,
    receive_span_us: u64,
    /// p95 delay variation from the app's own read times, kept beside the
    /// kernel figure so a report shows how much the app's scheduling added.
    app_delay_variation_p95_ms: Option<f64>,
}

impl Sample {
    fn within_limits(&self) -> bool {
        self.failed_checks().next().is_none()
    }

    fn failed_checks(&self) -> impl Iterator<Item = &'static str> {
        [
            (self.lost_percent <= MAX_LOSS_PERCENT, "packet loss"),
            (self.delay_variation_p95_ms <= MAX_DELAY_VARIATION_MS, "delay variation"),
            (
                self.received_kbps >= self.scheduled_kbps * MIN_GOODPUT_PERCENT / 100,
                "received bitrate",
            ),
        ]
        .into_iter()
        .filter_map(|(passed, label)| (!passed).then_some(label))
    }

    fn assess(offered_kbps: u32, expected: u32, packet_size: u32, arrivals: &[(u32, u64)], path_baseline: i64) -> Self {
        let observed = arrivals.len() as u32;
        let delay_variation_p95_ms = delay_variation_p95_ms(arrivals, path_baseline);
        let span = |samples: &mut dyn Iterator<Item = u64>| {
            let first = samples.next()?;
            let (min, max) = samples.fold((first, first), |(min, max), value| (min.min(value), max.max(value)));
            Some(max - min)
        };
        let send_span = span(&mut arrivals.iter().map(|&(tx, _)| u64::from(tx))).unwrap_or_default();
        let receive_span = span(&mut arrivals.iter().map(|&(_, rx)| rx)).unwrap_or_default();
        let duration_us = (INTERVAL_MS * 1000).max(send_span).max(receive_span);
        Self {
            offered_kbps,
            scheduled_kbps: (u64::from(expected) * u64::from(packet_size) * 8 / INTERVAL_MS) as u32,
            received_kbps: (u64::from(observed) * u64::from(packet_size) * 8000 / duration_us) as u32,
            lost_percent: f64::from(expected - observed) / f64::from(expected) * 100.0,
            delay_variation_p95_ms,
            expected_packets: expected,
            received_packets: observed,
            send_span_us: send_span,
            receive_span_us: receive_span,
            app_delay_variation_p95_ms: None,
        }
    }
}

/// Where the probe's receive times come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiveClock {
    /// The kernel's socket timestamp for each datagram.
    Kernel,
    /// The app's clock after each read returns.
    App,
}

/// The p95 delay variation of `arrivals`, relative to `path_baseline`.
fn delay_variation_p95_ms(arrivals: &[(u32, u64)], path_baseline: i64) -> f64 {
    let mut deltas: Vec<_> = arrivals.iter().map(|&(tx, rx)| rx as i64 - i64::from(tx)).collect();
    deltas.sort_unstable();
    if deltas.is_empty() {
        return f64::INFINITY;
    }
    let p95 = (deltas.len() * 95).div_ceil(100) - 1;
    (deltas[p95] - path_baseline) as f64 / 1000.0
}

/// The quickest one-way offset across every stage.
fn path_baseline(samples: &[Vec<(u32, u64)>]) -> i64 {
    samples
        .iter()
        .flatten()
        .map(|&(tx, rx)| rx as i64 - i64::from(tx))
        .min()
        .unwrap_or_default()
}

#[derive(Debug)]
pub struct ProbeReport {
    pub ipv6: bool,
    pub first_reply_ms: f64,
    pub packet_size: u32,
    /// Zero for the adaptive bitrate.
    pub requested_kbps: u32,
    pub samples: [Sample; 3],
    pub receive_clock: ReceiveClock,
}

impl ProbeReport {
    pub fn summary(&self) -> Vec<String> {
        let mut lines = vec![format!(
            "IPv{} UDP · {}-byte payloads · first authenticated reply in {:.1} ms",
            if self.ipv6 { 6 } else { 4 },
            self.packet_size,
            self.first_reply_ms,
        )];
        let tested_kbps = self.samples[2].offered_kbps;
        let auto = self.requested_kbps == 0;
        if auto {
            lines.push(format!(
                "Automatic bitrate · tested up to {:.1} Mbps",
                f64::from(tested_kbps) / 1000.0
            ));
        } else if self.requested_kbps != tested_kbps {
            lines.push(format!(
                "Requested bitrate {:.1} Mbps · test ceiling {:.1} Mbps",
                f64::from(self.requested_kbps) / 1000.0,
                f64::from(tested_kbps) / 1000.0,
            ));
        } else {
            lines.push(format!(
                "Requested bitrate {:.1} Mbps",
                f64::from(self.requested_kbps) / 1000.0
            ));
        }
        lines.extend(self.samples.iter().map(|sample| {
            format!(
                "Target {:.1} Mbps · actual received {:.1} Mbps · {:.1}% lost · {:.1} ms p95 delay variation · {}",
                f64::from(sample.offered_kbps) / 1000.0,
                f64::from(sample.received_kbps) / 1000.0,
                sample.lost_percent,
                sample.delay_variation_p95_ms,
                if sample.within_limits() {
                    "within limits"
                } else {
                    "outside limits"
                },
            )
        }));
        // A clean run at the capped rate says nothing about the link above it.
        let capped = auto || self.requested_kbps > tested_kbps;
        lines.push(match self.suggested_kbps() {
            Some(kbps) if capped && kbps == tested_kbps * 80 / 100 => format!(
                "Suggested starting bitrate at least {:.1} Mbps. The test stops at {:.1} Mbps.",
                f64::from(kbps) / 1000.0,
                f64::from(tested_kbps) / 1000.0,
            ),
            Some(kbps) => format!("Suggested starting bitrate {:.1} Mbps", f64::from(kbps) / 1000.0),
            None if self.samples.iter().any(Sample::within_limits) => {
                "A later step passed, but the lowest step did not. No starting bitrate is suggested. Repeat the test to check consistency."
                    .into()
            }
            None => "No tested bitrate stayed within the media loss and delay limits.".into(),
        });
        lines
    }

    /// Keep the measured spans and recommendation criteria in the shareable report.
    pub fn render(&self) -> String {
        let mut text = self.summary().join("\n");
        let _ = writeln!(
            text,
            "\n\n== Probe details\n{INTERVAL_MS} ms per step. Rates count UDP payload bytes.\nPassing limits: loss ≤ {MAX_LOSS_PERCENT}%, p95 delay variation ≤ {MAX_DELAY_VARIATION_MS} ms, and received bitrate ≥ {MIN_GOODPUT_PERCENT}% of the scheduled rate.\np95 delay variation is measured relative to the quickest packet in the probe.\nThe recommendation keeps 20% headroom below the highest consecutive passing step.\n{}",
            match self.receive_clock {
                ReceiveClock::Kernel => "Receive times are kernel socket timestamps.",
                ReceiveClock::App =>
                    "Receive times are taken by the app after each read. Kernel timestamps were unavailable.",
            }
        );
        for (i, sample) in self.samples.iter().enumerate() {
            let failures = sample.failed_checks().collect::<Vec<_>>();
            let _ = writeln!(
                text,
                "\nStep {}\n  Target {} kbps · scheduled {} kbps · actual received {} kbps\n  Authenticated packets {}/{} · loss {:.3}%\n  Send span {:.3} ms · receive span {:.3} ms · p95 delay variation {:.3} ms",
                i + 1,
                sample.offered_kbps,
                sample.scheduled_kbps,
                sample.received_kbps,
                sample.received_packets,
                sample.expected_packets,
                sample.lost_percent,
                sample.send_span_us as f64 / 1000.0,
                sample.receive_span_us as f64 / 1000.0,
                sample.delay_variation_p95_ms,
            );
            if let Some(app) = sample.app_delay_variation_p95_ms {
                let _ = writeln!(text, "  p95 delay variation by app read time {app:.3} ms");
            }
            if !failures.is_empty() {
                let _ = writeln!(text, "  Outside limits: {}", failures.join(", "));
            }
        }
        text
    }

    /// Leave 20% headroom below the highest consecutive clean test rate.
    pub fn suggested_kbps(&self) -> Option<u32> {
        self.samples
            .iter()
            .take_while(|sample| sample.within_limits())
            .last()
            .map(|sample| sample.offered_kbps * 80 / 100)
    }
}

/// Collect a fresh lease issued by paired TLS. The peer port is assigned by
/// the host, while its address is the authenticated HTTPS endpoint.
pub fn measure(
    peer: SocketAddr,
    key: [u8; 16],
    packets: [u32; 3],
    interval_ms: u64,
    bitrate_kbps: u32,
    packet_size: u32,
) -> io::Result<ProbeReport> {
    let rates = RATES.map(|percent| bitrate_kbps.saturating_mul(percent) / 100);
    if !matches!(packet_size, 1024 | 1392)
        || !(MIN_RATE_KBPS..=MAX_RATE_KBPS).contains(&bitrate_kbps)
        || interval_ms != INTERVAL_MS
        || peer.port() == 0
        || packets
            != RATES.map(|percent| {
                (u64::from(bitrate_kbps) * u64::from(percent) * INTERVAL_MS / (100 * 8 * u64::from(packet_size))) as u32
            })
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported media probe parameters",
        ));
    }
    let socket = crate::video::bind_udp(&peer)?;
    socket.connect(peer)?;
    socket.set_read_timeout(Some(Duration::from_millis(75)))?;
    // Match the video socket, so a burst the stream would absorb isn't lost here.
    if let Err(e) = crate::video::set_recv_buffer(&socket, crate::video::VIDEO_RECV_BUFFER) {
        log::debug!("media probe: could not enlarge the receive buffer: {e}");
    }
    let kernel_clock = rx_stamp::enable(&socket);
    let mut iv = [0u8; 12];
    iv[11] = b'C';
    let (body, tag) = gcm_encrypt(&key, &iv, START_MARKER);
    let mut start = tag.to_vec();
    start.extend_from_slice(&body);
    let mut challenge_iv = [0u8; 12];
    challenge_iv[11] = b'S';
    let mut answer_iv = [0u8; 12];
    answer_iv[11] = b'A';

    let total: u32 = packets.iter().sum();
    let mut seen = vec![false; total as usize];
    let mut received = 0;
    // (sent, app read time, kernel receive time) per authenticated packet.
    let mut samples: [Vec<(u32, u64, Option<u64>)>; 3] = std::array::from_fn(|_| Vec::new());
    let mut first_reply = None;
    let mut answer: Option<Vec<u8>> = None;
    let mut buffer = vec![0u8; packet_size as usize + 1];
    let started = Instant::now();
    let started_wall = SystemTime::now();
    socket.send(&start)?;
    iv[11] = b'H';
    while started.elapsed() < Duration::from_secs(3) && received < total {
        let (size, kernel_at) = match rx_stamp::recv(&socket, &mut buffer, kernel_clock) {
            Ok(received) => received,
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                if received == 0 && started.elapsed() < Duration::from_millis(1500) {
                    socket.send(answer.as_deref().unwrap_or(&start))?;
                }
                continue;
            }
            Err(e) => return Err(e),
        };
        let received_at = started.elapsed().as_micros() as u64;
        if size == PROOF_SIZE && answer.is_none() {
            if let Some(token) = gcm_decrypt(&key, &challenge_iv, &buffer[TAG_SIZE..size], &buffer[..TAG_SIZE]) {
                first_reply = Some(received_at);
                let (body, tag) = gcm_encrypt(&key, &answer_iv, &token);
                let mut proof = tag.to_vec();
                proof.extend_from_slice(&body);
                socket.send(&proof)?;
                answer = Some(proof);
            }
            continue;
        }
        if answer.is_none() || size != packet_size as usize {
            continue;
        }
        let seq = u32::from_be_bytes(buffer[..4].try_into().unwrap());
        if seq >= total || seen[seq as usize] {
            continue;
        }
        iv[..4].copy_from_slice(&buffer[..4]);
        let Some(plain) = gcm_decrypt(&key, &iv, &buffer[20..size], &buffer[4..20]) else {
            continue;
        };
        let sent_at = u32::from_be_bytes(plain[..4].try_into().unwrap());
        seen[seq as usize] = true;
        received += 1;
        let stage = if seq < packets[0] {
            0
        } else if seq < packets[0] + packets[1] {
            1
        } else {
            2
        };
        let kernel_at = kernel_at.and_then(|at| kernel_receive_time(at, started_wall, received_at));
        samples[stage].push((sent_at, received_at, kernel_at));
    }
    if received == 0 {
        let detail = if first_reply.is_some() {
            "authenticated UDP challenge arrived, but no bandwidth samples followed"
        } else {
            "no authenticated UDP probe reply reached this client"
        };
        return Err(io::Error::new(io::ErrorKind::TimedOut, detail));
    }
    // A backward wall-clock adjustment can leave stamps in the valid range
    // while skewing delay across stages. Use monotonic app times for that run.
    if kernel_clock && !receive_clocks_agree(started_wall.elapsed().ok(), started.elapsed()) {
        for (_, _, stamp) in samples.iter_mut().flatten() {
            *stamp = None;
        }
    }
    Ok(report(
        peer.is_ipv6(),
        first_reply,
        packet_size,
        bitrate_kbps,
        rates,
        packets,
        &samples,
    ))
}

const CLOCK_ORIGIN_SLACK: Duration = Duration::from_millis(1);

fn receive_clocks_agree(wall_elapsed: Option<Duration>, monotonic_elapsed: Duration) -> bool {
    wall_elapsed.is_some_and(|elapsed| elapsed.abs_diff(monotonic_elapsed) <= CLOCK_ORIGIN_SLACK)
}

/// A kernel receive time on the same axis as the app's read times.
///
/// Kernel stamps use the wall clock, so count them from the moment the probe
/// started; both clocks then share an origin to within a few µs. The kernel
/// receives a datagram before the app reads it, so a stamp later than the
/// read means the wall clock stepped. Treat that stamp as missing, which
/// sends the whole run back to the app's read times.
fn kernel_receive_time(at: SystemTime, started_wall: SystemTime, read_at_us: u64) -> Option<u64> {
    let at_us = u64::try_from(at.duration_since(started_wall).ok()?.as_micros()).ok()?;
    (at_us <= read_at_us.saturating_add(CLOCK_ORIGIN_SLACK.as_micros() as u64)).then_some(at_us)
}

/// Judge the steps on kernel receive times when every packet has one, and
/// keep the app's read times beside them for comparison.
fn report(
    ipv6: bool,
    first_reply: Option<u64>,
    packet_size: u32,
    requested_kbps: u32,
    rates: [u32; 3],
    packets: [u32; 3],
    samples: &[Vec<(u32, u64, Option<u64>)>; 3],
) -> ProbeReport {
    let app: [Vec<(u32, u64)>; 3] = std::array::from_fn(|i| samples[i].iter().map(|&(tx, rx, _)| (tx, rx)).collect());
    let kernel: Option<[Vec<(u32, u64)>; 3]> =
        samples
            .iter()
            .flatten()
            .all(|&(_, _, kernel)| kernel.is_some())
            .then(|| {
                std::array::from_fn(|i| {
                    samples[i]
                        .iter()
                        .map(|&(tx, _, rx)| (tx, rx.unwrap_or_default()))
                        .collect()
                })
            });
    let app_baseline = path_baseline(&app);
    let (arrivals, receive_clock) = match &kernel {
        Some(kernel) => (kernel, ReceiveClock::Kernel),
        None => (&app, ReceiveClock::App),
    };
    let baseline = path_baseline(arrivals);
    ProbeReport {
        ipv6,
        first_reply_ms: first_reply.unwrap_or_default() as f64 / 1000.0,
        packet_size,
        requested_kbps,
        samples: std::array::from_fn(|i| Sample {
            app_delay_variation_p95_ms: (receive_clock == ReceiveClock::Kernel)
                .then(|| delay_variation_p95_ms(&app[i], app_baseline)),
            ..Sample::assess(rates[i], packets[i], packet_size, &arrivals[i], baseline)
        }),
        receive_clock,
    }
}

/// Kernel receive timestamps keep the app's scheduling (a cold CPU, a
/// descheduled thread) out of the delay figure, leaving the network path.
#[cfg(any(target_os = "linux", target_os = "android"))]
mod rx_stamp {
    use std::io;
    use std::net::UdpSocket;
    use std::os::fd::AsRawFd;
    use std::time::{Duration, SystemTime};

    /// Ask for a timestamp on every datagram. Returns whether the kernel agreed.
    pub fn enable(socket: &UdpSocket) -> bool {
        let on: libc::c_int = 1;
        // SAFETY: setsockopt on a socket we own with a correctly sized int.
        unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_TIMESTAMPNS,
                (&raw const on).cast(),
                size_of::<libc::c_int>() as libc::socklen_t,
            ) == 0
        }
    }

    /// Read one datagram with its kernel receive time, when one was attached.
    pub fn recv(socket: &UdpSocket, buffer: &mut [u8], stamped: bool) -> io::Result<(usize, Option<SystemTime>)> {
        if !stamped {
            return socket.recv(buffer).map(|size| (size, None));
        }
        let mut iov = libc::iovec {
            iov_base: buffer.as_mut_ptr().cast(),
            iov_len: buffer.len(),
        };
        // u64 keeps the control buffer aligned for cmsghdr.
        let mut control = [0u64; 8];
        // SAFETY: msghdr is plain data; a zeroed one is a valid empty header.
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &raw mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = size_of_val(&control) as _;
        // SAFETY: msg points at iov and control, which outlive the call.
        let size = unsafe { libc::recvmsg(socket.as_raw_fd(), &raw mut msg, 0) };
        if size < 0 {
            return Err(io::Error::last_os_error());
        }
        if msg.msg_flags & libc::MSG_CTRUNC != 0 {
            return Ok((size as usize, None));
        }
        let mut stamp = None;
        // SAFETY: walk the control messages the kernel just wrote, within
        // msg_controllen, using the libc helpers.
        unsafe {
            let mut cmsg = libc::CMSG_FIRSTHDR(&raw const msg);
            while !cmsg.is_null() {
                if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_TIMESTAMPNS {
                    let expected_len = libc::CMSG_LEN(size_of::<libc::timespec>() as _);
                    if (*cmsg).cmsg_len as usize == expected_len as usize {
                        let at: libc::timespec = std::ptr::read_unaligned(libc::CMSG_DATA(cmsg).cast());
                        stamp = u64::try_from(at.tv_sec)
                            .ok()
                            .zip(u32::try_from(at.tv_nsec).ok().filter(|&ns| ns < 1_000_000_000))
                            .and_then(|(secs, nanos)| SystemTime::UNIX_EPOCH.checked_add(Duration::new(secs, nanos)));
                    }
                    break;
                }
                cmsg = libc::CMSG_NXTHDR(&raw const msg, cmsg);
            }
        }
        Ok((size as usize, stamp))
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
mod rx_stamp {
    use std::io;
    use std::net::UdpSocket;
    use std::time::SystemTime;

    pub fn enable(_socket: &UdpSocket) -> bool {
        false
    }

    pub fn recv(socket: &UdpSocket, buffer: &mut [u8], _stamped: bool) -> io::Result<(usize, Option<SystemTime>)> {
        socket.recv(buffer).map(|size| (size, None))
    }
}

#[cfg(test)]
mod tests {
    use std::net::UdpSocket;

    use super::*;

    #[test]
    fn estimator_stops_at_first_overloaded_rate() {
        let good = Sample {
            offered_kbps: 12_000,
            received_kbps: 11_900,
            scheduled_kbps: 12_000,
            lost_percent: 0.0,
            delay_variation_p95_ms: 2.0,
            expected_packets: 585,
            received_packets: 585,
            send_span_us: 399_000,
            receive_span_us: 403_000,
            app_delay_variation_p95_ms: None,
        };
        let overloaded = Sample {
            offered_kbps: 18_000,
            lost_percent: 1.0,
            ..good
        };
        let report = ProbeReport {
            ipv6: false,
            first_reply_ms: 5.0,
            packet_size: 1024,
            requested_kbps: 12_000,
            samples: [good, overloaded, good],
            receive_clock: ReceiveClock::Kernel,
        };
        assert_eq!(report.suggested_kbps(), Some(9600));
    }

    #[test]
    fn a_later_passing_step_is_reported_when_lower_rates_fail() {
        let report = ProbeReport {
            ipv6: false,
            first_reply_ms: 4.9,
            packet_size: 1024,
            requested_kbps: 40_500,
            samples: [(20_250, 19_600, 43.7), (30_375, 30_375, 26.0), (40_500, 40_500, 9.5)].map(
                |(offered_kbps, received_kbps, delay_variation_p95_ms)| Sample {
                    offered_kbps,
                    scheduled_kbps: offered_kbps,
                    received_kbps,
                    lost_percent: 0.0,
                    delay_variation_p95_ms,
                    expected_packets: offered_kbps * 400 / 8192,
                    received_packets: offered_kbps * 400 / 8192,
                    send_span_us: 399_000,
                    receive_span_us: 399_500,
                    app_delay_variation_p95_ms: None,
                },
            ),
            receive_clock: ReceiveClock::App,
        };
        assert_eq!(report.suggested_kbps(), None);
        let summary = report.summary();
        assert_eq!(summary[1], "Requested bitrate 40.5 Mbps");
        assert!(summary[2].starts_with("Target 20.2 Mbps · actual received 19.6 Mbps"));
        assert!(summary[2].ends_with("outside limits"));
        assert!(summary[3].ends_with("outside limits"));
        assert!(summary[4].ends_with("within limits"));
        assert!(summary[5].starts_with("A later step passed, but the lowest step did not."));
        let details = report.render();
        assert!(details.contains("Authenticated packets 1977/1977"));
        assert!(details.contains("Outside limits: delay variation"));
        assert!(details.contains("Send span 399.000 ms · receive span 399.500 ms"));
    }

    #[test]
    fn goodput_accounts_for_arrivals_spread_by_queueing() {
        let sample = Sample::assess(20_000, 2, 1024, &[(0, 1000), (390_000, 801_000)], 1000);
        assert_eq!(sample.received_kbps, 20);
        assert_eq!(sample.lost_percent, 0.0);
        assert_eq!(sample.delay_variation_p95_ms, 410.0);
    }

    #[test]
    fn lossless_low_rate_passes_with_whole_packet_rounding() {
        let packet_size = 1392;
        let samples = RATES.map(|percent| {
            let offered = 1000 * percent / 100;
            let expected = offered * INTERVAL_MS as u32 / (packet_size * 8);
            let arrivals: Vec<_> = (0..expected)
                .map(|seq| {
                    let tx = seq * 400_000 / expected;
                    (tx, u64::from(tx))
                })
                .collect();
            Sample::assess(offered, expected, packet_size, &arrivals, 0)
        });
        assert!(samples[0].received_kbps < samples[0].offered_kbps * 95 / 100);
        let report = ProbeReport {
            ipv6: true,
            first_reply_ms: 1.0,
            packet_size,
            requested_kbps: 1_000,
            samples,
            receive_clock: ReceiveClock::Kernel,
        };
        assert_eq!(report.suggested_kbps(), Some(800));
    }

    #[test]
    fn a_capped_test_reports_the_configured_and_tested_rates() {
        let good = Sample {
            offered_kbps: MAX_RATE_KBPS,
            received_kbps: MAX_RATE_KBPS,
            lost_percent: 0.0,
            delay_variation_p95_ms: 0.0,
            scheduled_kbps: MAX_RATE_KBPS,
            expected_packets: 4882,
            received_packets: 4882,
            send_span_us: 399_000,
            receive_span_us: 399_000,
            app_delay_variation_p95_ms: None,
        };
        let mut report = ProbeReport {
            ipv6: false,
            first_reply_ms: 1.0,
            packet_size: 1024,
            requested_kbps: 150_000,
            samples: [good; 3],
            receive_clock: ReceiveClock::Kernel,
        };
        let summary = report.summary();
        assert_eq!(summary[1], "Requested bitrate 150.0 Mbps · test ceiling 100.0 Mbps");
        assert_eq!(
            summary.last().unwrap(),
            "Suggested starting bitrate at least 80.0 Mbps. The test stops at 100.0 Mbps."
        );

        report.requested_kbps = 0; // adaptive
        let summary = report.summary();
        assert_eq!(summary[1], "Automatic bitrate · tested up to 100.0 Mbps");
        assert_eq!(
            summary.last().unwrap(),
            "Suggested starting bitrate at least 80.0 Mbps. The test stops at 100.0 Mbps."
        );
    }

    /// One stage of evenly paced packets. `app_lag_us` adds a read delay that
    /// shrinks to zero over the stage, as a cold receive thread catches up.
    fn paced_stage(start_us: u32, count: u32, app_lag_us: u64, kernel: bool) -> Vec<(u32, u64, Option<u64>)> {
        (0..count)
            .map(|i| {
                let tx = start_us + i * 400_000 / count;
                let rx = u64::from(tx) + 3_000;
                let lag = app_lag_us * u64::from(count - i) / u64::from(count);
                (tx, rx + 20 + lag, kernel.then_some(rx))
            })
            .collect()
    }

    #[test]
    fn kernel_receive_times_keep_app_scheduling_out_of_the_verdict() {
        let packets = [976, 1464, 1953];
        let samples = [
            paced_stage(0, packets[0], 45_000, true),
            paced_stage(400_000, packets[1], 0, true),
            paced_stage(800_000, packets[2], 0, true),
        ];
        let report = report(
            false,
            Some(5_000),
            1024,
            40_000,
            [20_000, 30_000, 40_000],
            packets,
            &samples,
        );
        assert_eq!(report.receive_clock, ReceiveClock::Kernel);
        assert!(report.samples.iter().all(Sample::within_limits));
        assert_eq!(report.suggested_kbps(), Some(32_000));
        let app = report.samples[0].app_delay_variation_p95_ms.unwrap();
        assert!(app > 40.0, "app-time p95 {app}");
        let details = report.render();
        assert!(details.contains("Receive times are kernel socket timestamps."));
        assert!(details.contains("p95 delay variation by app read time"));
    }

    #[test]
    fn a_packet_without_a_kernel_time_falls_back_to_app_times() {
        let packets = [976, 1464, 1953];
        let mut samples = [
            paced_stage(0, packets[0], 45_000, true),
            paced_stage(400_000, packets[1], 0, true),
            paced_stage(800_000, packets[2], 0, true),
        ];
        samples[1][7].2 = None;
        let report = report(false, None, 1024, 40_000, [20_000, 30_000, 40_000], packets, &samples);
        assert_eq!(report.receive_clock, ReceiveClock::App);
        assert!(!report.samples[0].within_limits());
        assert!(
            report
                .samples
                .iter()
                .all(|sample| sample.app_delay_variation_p95_ms.is_none())
        );
        assert!(report.render().contains("Kernel timestamps were unavailable."));
    }

    #[test]
    fn kernel_times_after_the_read_or_before_the_start_are_discarded() {
        let start = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let at = |us| start + Duration::from_micros(us);
        assert_eq!(kernel_receive_time(at(5_000), start, 5_200), Some(5_000));
        // Within the slack between the two clock reads at the start.
        assert_eq!(kernel_receive_time(at(5_900), start, 5_200), Some(5_900));
        // The wall clock stepped forward.
        assert_eq!(kernel_receive_time(at(60_000), start, 5_200), None);
        // The wall clock stepped back past the start.
        assert_eq!(
            kernel_receive_time(start - Duration::from_millis(1), start, 5_200),
            None
        );
    }

    #[test]
    fn either_direction_of_wall_clock_change_invalidates_kernel_times() {
        let monotonic_elapsed = Duration::from_millis(1200);
        let wall = |millis| Some(Duration::from_millis(millis));
        assert!(receive_clocks_agree(wall(1201), monotonic_elapsed));
        assert!(!receive_clocks_agree(wall(1190), monotonic_elapsed));
        assert!(!receive_clocks_agree(wall(1210), monotonic_elapsed));
        assert!(!receive_clocks_agree(None, monotonic_elapsed));
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn loopback_datagrams_carry_kernel_receive_times() {
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        receiver.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        assert!(rx_stamp::enable(&receiver));
        let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
        let before = SystemTime::now();
        sender.send_to(b"probe", receiver.local_addr().unwrap()).unwrap();
        let mut buffer = [0u8; 16];
        let (size, stamp) = rx_stamp::recv(&receiver, &mut buffer, true).unwrap();
        assert_eq!(&buffer[..size], b"probe");
        let stamp = stamp.expect("kernel timestamp");
        let after = SystemTime::now();
        assert!(stamp + Duration::from_millis(5) >= before && stamp <= after + Duration::from_millis(5));
    }

    /// A host that answers the start marker, checks the answer, then paces
    /// the three stages like Hermes does, stamping each packet's send time.
    fn fake_host(key: [u8; 16], packets: [u32; 3], packet_size: usize) -> (SocketAddr, std::thread::JoinHandle<()>) {
        let host = UdpSocket::bind("127.0.0.1:0").unwrap();
        host.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let addr = host.local_addr().unwrap();
        let thread = std::thread::spawn(move || {
            let mut buffer = [0u8; 64];
            let iv = |byte| {
                let mut iv = [0u8; 12];
                iv[11] = byte;
                iv
            };
            let token = *b"8bytetok";
            let (body, tag) = gcm_encrypt(&key, &iv(b'S'), &token);
            let challenge = [&tag[..], &body[..]].concat();
            // Like Hermes: answer each start retry until the answer arrives.
            let client = loop {
                let (size, client) = host.recv_from(&mut buffer).unwrap();
                let (sealed, tag) = (&buffer[TAG_SIZE..size], &buffer[..TAG_SIZE]);
                if gcm_decrypt(&key, &iv(b'A'), sealed, tag).as_deref() == Some(&token[..]) {
                    break client;
                }
                assert_eq!(
                    gcm_decrypt(&key, &iv(b'C'), sealed, tag).as_deref(),
                    Some(&START_MARKER[..])
                );
                host.send_to(&challenge, client).unwrap();
            };
            let began = Instant::now();
            let mut seq = 0u32;
            for count in packets {
                let stage = Instant::now();
                for i in 0..count {
                    let due = stage + Duration::from_millis(INTERVAL_MS) * i / count;
                    std::thread::sleep(due.saturating_duration_since(Instant::now()));
                    let mut payload = vec![0u8; packet_size - 20];
                    payload[..4].copy_from_slice(&(began.elapsed().as_micros() as u32).to_be_bytes());
                    let mut packet_iv = iv(b'H');
                    packet_iv[..4].copy_from_slice(&seq.to_be_bytes());
                    let (body, tag) = gcm_encrypt(&key, &packet_iv, &payload);
                    host.send_to(&[&seq.to_be_bytes()[..], &tag[..], &body[..]].concat(), client)
                        .unwrap();
                    seq += 1;
                }
            }
        });
        (addr, thread)
    }

    #[test]
    fn measure_reads_a_paced_train_over_loopback() {
        let key = [7u8; 16];
        let (bitrate, packet_size) = (MIN_RATE_KBPS, 1024);
        let packets = RATES.map(|percent| {
            (u64::from(bitrate) * u64::from(percent) * INTERVAL_MS / (100 * 8 * u64::from(packet_size))) as u32
        });
        let (host, thread) = fake_host(key, packets, packet_size as usize);
        let report = measure(host, key, packets, INTERVAL_MS, bitrate, packet_size).unwrap();
        thread.join().unwrap();
        let received: u32 = report.samples.iter().map(|sample| sample.received_packets).sum();
        assert_eq!(received, packets.iter().sum::<u32>());
        if cfg!(any(target_os = "linux", target_os = "android")) {
            assert_eq!(report.receive_clock, ReceiveClock::Kernel);
            assert!(
                report
                    .samples
                    .iter()
                    .all(|sample| sample.app_delay_variation_p95_ms.is_some())
            );
        }
    }

    #[test]
    fn measure_rejects_untrusted_counts_without_allocating() {
        let result = measure(
            "127.0.0.1:32000".parse().unwrap(),
            [0; 16],
            [u32::MAX; 3],
            400,
            42000,
            1392,
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
    }
}
