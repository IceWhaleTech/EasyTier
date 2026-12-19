//! Experimental CAKE-inspired packet scheduling and negotiated hop admission.
//! The reserved header byte is an untrusted, bounded scheduling hint, not an identity.
mod adaptive;
mod queue;
use super::{
    TunnelError, ZCPacketSink,
    packet_def::{
        PEER_MANAGER_HEADER_SIZE, PacketType, TCP_TUNNEL_HEADER_SIZE, ZCPacket, ZCPacketType,
    },
};
use bytes::BytesMut;
use futures::SinkExt;
use queue::{Packet, Queue};
use std::{
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::Notify;

pub fn option(name: &str) -> bool {
    std::env::var(name).as_deref() != Ok("0")
}
pub fn credit_enabled() -> bool {
    option("ET_USERSPACE_QOS_CREDIT")
}
pub fn credit_features() -> Vec<String> {
    vec![format!("qos-hop-credit:{}", window())]
}

pub const MAX_CREDIT_PREFIX: usize = 4;
const CREDIT_PIGGYBACK_DELAY: Duration = Duration::from_micros(250);
// Reliable-hop framing: canonical unsigned LEB128 byte grant followed by
// the untouched original packet, or no packet for a standalone credit update.
fn encode_grant(grant: u32, out: &mut BytesMut) {
    prost::encoding::encode_varint(u64::from(grant), out);
}
fn decode_grant(input: &[u8]) -> Option<(usize, usize)> {
    // Reuse prost's LEB128 implementation, but retain this protocol's stricter
    // maximum and canonical encoding requirements.
    let mut encoded = &input[..input.len().min(MAX_CREDIT_PREFIX)];
    let before = encoded.len();
    let value = prost::encoding::decode_varint(&mut encoded).ok()?;
    let prefix = before - encoded.len();
    if value > 4 * 1024 * 1024 || prost::encoding::encoded_len_varint(value) != prefix {
        return None;
    }
    Some((value as usize, prefix))
}
fn compact_frame(mut packet: Option<ZCPacket>, grant: usize) -> (ZCPacket, usize) {
    let mut body = BytesMut::with_capacity(
        TCP_TUNNEL_HEADER_SIZE + MAX_CREDIT_PREFIX + packet.as_ref().map_or(0, Packet::size),
    );
    body.resize(TCP_TUNNEL_HEADER_SIZE, 0);
    encode_grant(grant as u32, &mut body);
    let prefix = body.len() - TCP_TUNNEL_HEADER_SIZE;
    let mut receive_credit = None;
    if let Some(packet) = &mut packet {
        body.extend_from_slice(packet.tunnel_payload());
        receive_credit = packet.recv_credit.take();
    }
    let mut frame = ZCPacket::new_from_buf(body, ZCPacketType::TCP);
    frame.hop_compact = true;
    frame.recv_credit = receive_credit;
    (frame, prefix)
}
fn compact_deadline(window: usize, pending: usize, debt: usize) -> Duration {
    if debt >= window - window / 4 || pending >= window / 2 {
        CREDIT_PIGGYBACK_DELAY
    } else {
        Duration::from_millis(25)
    }
}
fn compact_ready_at(
    first_pending: Instant,
    coalesced: &mut Option<Instant>,
    now: Instant,
    window: usize,
    pending: usize,
    debt: usize,
) -> Instant {
    let idle_deadline = first_pending + Duration::from_millis(25);
    let delay = compact_deadline(window, pending, debt);
    if delay < Duration::from_millis(25) {
        // Start the short opportunity to piggyback when the threshold is crossed,
        // not when the first tiny grant arrived. Never extend it on new arrivals.
        idle_deadline.min(*coalesced.get_or_insert(now + delay))
    } else {
        idle_deadline
    }
}

#[derive(Default)]
struct ForwardMetrics {
    data_packets: u64,
    data_bytes: u64,
    credit_packets: u64,
    flushes: u64,
    send_ns: u64,
    credit_wait_ns: u64,
    piggyback_updates: u64,
    credit_prefix_bytes: u64,
    credit_grant_bytes: u64,
}

pub fn window() -> usize {
    std::env::var("ET_USERSPACE_QOS_WINDOW")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(if adaptive_enabled() {
            1024 * 1024
        } else {
            8192
        })
        .clamp(4096, 4 * 1024 * 1024)
}

fn adaptive_enabled() -> bool {
    // An explicitly configured window retains its previous fixed-window semantics.
    option("ET_USERSPACE_QOS_ADAPTIVE") && std::env::var_os("ET_USERSPACE_QOS_WINDOW").is_none()
}

fn data(packet: &ZCPacket) -> bool {
    let Some(header) = packet.peer_manager_header() else {
        return false;
    };
    crate::peers::peer_manager::PeerManager::is_relay_data_packet(
        packet
            .foreign_network_inner_header()
            .unwrap_or(header)
            .packet_type,
    )
}
impl Packet for ZCPacket {
    fn key(&self) -> queue::Key {
        self.peer_manager_header()
            .map(|h| {
                (
                    h.from_peer_id.get(),
                    h.to_peer_id.get(),
                    self.scheduling_flow.unwrap_or_else(|| {
                        self.foreign_network_inner_header().unwrap_or(h).flow_hint() as u64
                    }),
                    h.packet_type,
                )
            })
            .unwrap_or((0, 0, 0, 0))
    }
    fn size(&self) -> usize {
        self.tunnel_payload().len()
    }
    fn control(&self) -> bool {
        !data(self)
    }
}

pub fn classify(packet: &mut ZCPacket) {
    if !packet.is_lossy() {
        return;
    }
    if packet
        .peer_manager_header()
        .is_some_and(|h| h.is_encrypted() || h.is_compressed())
    {
        return;
    }
    let flow = flow_hash(packet.payload());
    let Some(flow) = flow else { return };
    packet.scheduling_flow = Some(flow);
    let hint = (flow % 255 + 1) as u8;
    if let Some(header) = packet.mut_peer_manager_header() {
        header.set_flow_hint(hint);
    }
}

fn flow_hash(payload: &[u8]) -> Option<u64> {
    use pnet::packet::{
        PacketSize,
        icmp::{IcmpPacket, IcmpTypes, echo_request::EchoRequestPacket},
        ip::IpNextHeaderProtocols,
        ipv4::Ipv4Packet,
        ipv6::{ExtensionPacket, FragmentPacket, Ipv6Packet},
        tcp::TcpPacket,
        udp::UdpPacket,
    };
    let mut hasher = DefaultHasher::new();
    let (mut protocol, mut transport, mut fragmented);
    match payload.first()? >> 4 {
        4 => {
            let ip = Ipv4Packet::new(payload)?;
            let header_len = usize::from(ip.get_header_length()) * 4;
            if header_len < Ipv4Packet::minimum_packet_size()
                || usize::from(ip.get_total_length()) > payload.len()
                || usize::from(ip.get_total_length()) < header_len
            {
                return None;
            }
            ip.get_source().hash(&mut hasher);
            ip.get_destination().hash(&mut hasher);
            protocol = ip.get_next_level_protocol();
            transport = payload.get(header_len..usize::from(ip.get_total_length()))?;
            fragmented = ip.get_fragment_offset() != 0
                || ip.get_flags() & pnet::packet::ipv4::Ipv4Flags::MoreFragments != 0;
        }
        6 => {
            let ip = Ipv6Packet::new(payload)?;
            let end = Ipv6Packet::minimum_packet_size() + usize::from(ip.get_payload_length());
            if end > payload.len() {
                return None;
            }
            ip.get_source().hash(&mut hasher);
            ip.get_destination().hash(&mut hasher);
            protocol = ip.get_next_header();
            transport = payload.get(Ipv6Packet::minimum_packet_size()..end)?;
            fragmented = false;
            // pnet supplies the extension views and length calculation. Every
            // iteration consumes bytes, so malformed chains cannot loop forever.
            loop {
                match protocol {
                    IpNextHeaderProtocols::Hopopt
                    | IpNextHeaderProtocols::Ipv6Route
                    | IpNextHeaderProtocols::Ipv6Opts => {
                        let extension = ExtensionPacket::new(transport)?;
                        protocol = extension.get_next_header();
                        transport = transport.get(extension.packet_size()..)?;
                    }
                    IpNextHeaderProtocols::Ipv6Frag => {
                        let fragment = FragmentPacket::new(transport)?;
                        protocol = fragment.get_next_header();
                        fragmented =
                            fragment.get_fragment_offset() != 0 || !fragment.is_last_fragment();
                        transport = transport.get(FragmentPacket::minimum_packet_size()..)?;
                        if fragmented {
                            break;
                        }
                    }
                    _ => break,
                }
            }
        }
        _ => return None,
    }
    protocol.hash(&mut hasher);
    // All fragments use the address/protocol key; never parse ports from a
    // non-initial fragment's payload. Atomic IPv6 fragments can use ports.
    if !fragmented {
        match protocol {
            IpNextHeaderProtocols::Tcp => {
                let tcp = TcpPacket::new(transport)?;
                (tcp.get_source(), tcp.get_destination()).hash(&mut hasher);
            }
            IpNextHeaderProtocols::Udp => {
                let udp = UdpPacket::new(transport)?;
                (udp.get_source(), udp.get_destination()).hash(&mut hasher);
            }
            IpNextHeaderProtocols::Icmp => {
                let icmp = IcmpPacket::new(transport)?;
                icmp.get_icmp_type().0.hash(&mut hasher);
                icmp.get_icmp_code().0.hash(&mut hasher);
                if matches!(
                    icmp.get_icmp_type(),
                    IcmpTypes::EchoRequest | IcmpTypes::EchoReply
                ) {
                    EchoRequestPacket::new(transport)?
                        .get_identifier()
                        .hash(&mut hasher);
                }
            }
            _ => {}
        }
    }
    Some(hasher.finish())
}

#[derive(Debug)]
pub struct ReceiveCredit {
    owner: Weak<State>,
    bytes: usize,
}
impl Drop for ReceiveCredit {
    fn drop(&mut self) {
        if let Some(owner) = self.owner.upgrade() {
            if owner.closed.load(Ordering::Acquire) {
                return;
            }
            owner.returned.fetch_add(self.bytes, Ordering::Relaxed);
            owner.notify.notify_one();
        }
    }
}

pub struct State {
    queue: Mutex<Queue<ZCPacket>>,
    notify: Notify,
    closed: AtomicBool,
    negotiated: AtomicBool,
    flow_hints: AtomicBool,
    limit: AtomicUsize,
    available: AtomicUsize,
    returned: AtomicUsize,
    my_peer: AtomicU32,
    peer: AtomicU32,
    batch_packets: usize,
    receive_window: usize,
    receive_debt: AtomicUsize,
    adaptive: bool,
}
impl std::fmt::Debug for State {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("QosState")
    }
}
impl State {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            queue: Mutex::new(Queue::with_options(
                1024 * 1024,
                option("ET_USERSPACE_QOS_FAIR"),
                option("ET_USERSPACE_QOS_AQM"),
            )),
            notify: Notify::new(),
            closed: AtomicBool::new(false),
            negotiated: AtomicBool::new(false),
            flow_hints: AtomicBool::new(false),
            limit: AtomicUsize::new(0),
            available: AtomicUsize::new(0),
            returned: AtomicUsize::new(0),
            my_peer: AtomicU32::new(0),
            peer: AtomicU32::new(0),
            batch_packets: std::env::var("ET_USERSPACE_QOS_BATCH")
                .ok()
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(1)
                .clamp(1, 64),
            receive_window: window(),
            receive_debt: AtomicUsize::new(0),
            adaptive: adaptive_enabled(),
        })
    }
    pub fn negotiate(&self, my: u32, peer: u32, features: &[String], reliable: bool) {
        self.my_peer.store(my, Ordering::Relaxed);
        self.peer.store(peer, Ordering::Relaxed);
        self.flow_hints.store(
            features.iter().any(|f| f == "qos-flow-hint"),
            Ordering::Release,
        );
        let peer_window = features
            .iter()
            .find_map(|f| f.strip_prefix("qos-hop-credit:")?.parse::<usize>().ok())
            .filter(|n| (4096..=4 * 1024 * 1024).contains(n));
        if let Some(n) = peer_window.filter(|_| reliable && credit_enabled()) {
            self.limit.store(n, Ordering::Relaxed);
            self.available.store(n, Ordering::Relaxed);
            // Publish the complete hop configuration only after its window is ready.
            self.negotiated.store(true, Ordering::Release);
            tracing::info!(
                peer,
                window_bytes = n,
                "userspace QoS hop admission negotiated"
            );
            self.notify.notify_one();
        }
    }
    pub fn enqueue(&self, packet: ZCPacket) -> Result<(), TunnelError> {
        // Data rejection is an IP-level AQM drop. Do not block the shared TUN reader on bulk traffic.
        let control = !data(&packet);
        let mut queue = self.queue.lock().unwrap();
        if self.closed.load(Ordering::Acquire) {
            return Err(TunnelError::Shutdown);
        }
        let accepted = queue.enqueue(packet, Instant::now());
        drop(queue);
        self.notify.notify_one();
        if !accepted && control {
            return Err(TunnelError::BufferFull);
        }
        Ok(())
    }
    pub fn close(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        *self.queue.lock().unwrap() = Queue::new(1024 * 1024);
        self.notify.notify_waiters();
        self.notify.notify_one();
    }
    pub fn receive(self: &Arc<Self>, packet: &mut ZCPacket) -> Result<bool, TunnelError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(TunnelError::Shutdown);
        }
        if packet.hop_compact && !self.negotiated.load(Ordering::Acquire) {
            self.close();
            return Err(TunnelError::InvalidPacket(
                "unnegotiated compact credit frame".into(),
            ));
        }
        if self.negotiated.load(Ordering::Acquire) {
            if packet.packet_type() == ZCPacketType::TCP && !packet.hop_compact {
                self.close();
                return Err(TunnelError::InvalidPacket(
                    "invalid QoS credit frame".into(),
                ));
            }
            let raw = packet.tunnel_payload();
            let Some((grant, prefix)) = decode_grant(raw) else {
                self.close();
                return Err(TunnelError::InvalidPacket(
                    "invalid QoS credit frame".into(),
                ));
            };
            let body_length = raw.len() - prefix;
            let limit = self.limit.load(Ordering::Acquire);
            let available = self.available.load(Ordering::Acquire);
            if grant > limit.saturating_sub(available)
                || (body_length > 0 && body_length < PEER_MANAGER_HEADER_SIZE)
            {
                self.close();
                return Err(TunnelError::InvalidPacket(
                    "invalid QoS credit frame".into(),
                ));
            }
            if grant > 0 {
                self.available.fetch_add(grant, Ordering::AcqRel);
                self.notify.notify_one();
            }
            if body_length == 0 {
                return Ok(true);
            }
            let offset = packet.buf_len() - packet.tunnel_payload().len() + prefix;
            let body = packet.mut_inner().split_off(offset);
            *packet = ZCPacket::new_from_buf(body, ZCPacketType::DummyTunnel);
        }
        let Some(_) = packet.peer_manager_header() else {
            return Ok(false);
        };
        if data(packet) && !self.flow_hints.load(Ordering::Acquire) {
            // Legacy implementations did not initialize this reserved byte consistently.
            // Preserve wire bytes, which may be authenticated by an end-to-end session.
            packet.scheduling_flow = Some(0);
        }
        if data(packet) && self.negotiated.load(Ordering::Acquire) {
            let bytes = packet.size().min(self.receive_window);
            if self
                .receive_debt
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |debt| {
                    debt.checked_add(bytes)
                        .filter(|n| *n <= self.receive_window)
                })
                .is_err()
            {
                self.close();
                return Err(TunnelError::InvalidPacket(
                    "QoS receive window exceeded".into(),
                ));
            }
            packet.recv_credit = Some(Arc::new(ReceiveCredit {
                owner: Arc::downgrade(self),
                bytes,
            }));
        }
        Ok(false)
    }
    fn take_returned(&self) -> usize {
        let grant = self
            .returned
            .swap(0, Ordering::AcqRel)
            .min(self.receive_window);
        let _ = self
            .receive_debt
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                Some(n.saturating_sub(grant))
            });
        grant
    }
    fn credit_ready_at(
        &self,
        first_pending: Instant,
        coalesced_ready: &mut Option<Instant>,
        now: Instant,
        pending: usize,
    ) -> Instant {
        let deadline = compact_ready_at(
            first_pending,
            coalesced_ready,
            now,
            if self.adaptive {
                self.receive_window.min(8192)
            } else {
                self.receive_window
            },
            pending,
            self.receive_debt.load(Ordering::Acquire),
        );
        // Adaptive admission measures the credit circulation delay. A sparse
        // 25 ms return timer otherwise looks like congestion and repeatedly
        // shrinks the window. Retain the short piggyback opportunity instead.
        if self.adaptive {
            deadline.min(first_pending + CREDIT_PIGGYBACK_DELAY)
        } else {
            deadline
        }
    }
    fn dequeue(
        &self,
        admission: &mut Option<adaptive::AdaptiveWindow>,
        now: Instant,
    ) -> Option<ZCPacket> {
        let negotiated = self.negotiated.load(Ordering::Acquire);
        let limit = self.limit.load(Ordering::Relaxed);
        let available = self.available.load(Ordering::Acquire);
        let mut queue = self.queue.lock().unwrap();
        let budget = if !negotiated {
            usize::MAX
        } else if let Some(admission) = admission {
            admission.observe(limit.saturating_sub(available), limit, now);
            if queue.bytes > 0 {
                admission.budget(limit, available)
            } else {
                usize::MAX
            }
        } else if available == limit {
            usize::MAX
        } else {
            available
        };
        queue.pop(now, budget)
    }
    pub async fn forward(
        self: Arc<Self>,
        sink: &mut std::pin::Pin<Box<dyn ZCPacketSink>>,
        send_timeout: Option<Duration>,
    ) -> Result<(), TunnelError> {
        use std::io::Write;
        #[cfg(unix)]
        use std::os::unix::fs::OpenOptionsExt;
        let mut metrics_file = if std::env::var("ET_USERSPACE_QOS_METRICS").as_deref() == Ok("1") {
            let mut options = std::fs::OpenOptions::new();
            options.create(true).append(true);
            #[cfg(unix)]
            options.mode(0o600);
            options
                .open(format!("/tmp/et-qos-metrics-{}.jsonl", std::process::id()))
                .ok()
        } else {
            None
        };
        let mut metrics = ForwardMetrics::default();
        let mut last_metrics = Instant::now();
        let mut pending_since = None;
        let mut coalesced_ready = None;
        let mut admission = self
            .adaptive
            .then(|| adaptive::AdaptiveWindow::new(Instant::now()));
        loop {
            if let Some(file) = &mut metrics_file {
                if last_metrics.elapsed() >= Duration::from_secs(1) {
                    let record = {
                        let q = self.queue.lock().unwrap();
                        serde_json::json!({
                            "time_unix_ns": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos() as u64,
                            "my_peer": self.my_peer.load(Ordering::Relaxed), "peer": self.peer.load(Ordering::Relaxed),
                            "data_packets": metrics.data_packets, "data_bytes": metrics.data_bytes,
                            "credit_packets": metrics.credit_packets, "flushes": metrics.flushes,
                            "credit_protocol": "qos-hop-credit",
                            "piggyback_updates": metrics.piggyback_updates,
                            "credit_prefix_bytes": metrics.credit_prefix_bytes,
                            "credit_grant_bytes": metrics.credit_grant_bytes,
                            "send_ns": metrics.send_ns, "credit_wait_ns": metrics.credit_wait_ns,
                            "queue_bytes": q.bytes, "aqm_drops": q.aqm_drops,
                            "overflow_drops": q.overflow_drops, "rejected": q.rejected,
                            "credit_negotiated": self.negotiated.load(Ordering::Relaxed),
                            "available": self.available.load(Ordering::Relaxed), "batch_packets": self.batch_packets,
                            "adaptive_window": self.adaptive,
                            "send_window": admission.as_ref().map_or(self.limit.load(Ordering::Relaxed), |a| a.window.min(self.limit.load(Ordering::Relaxed))),
                        })
                    };
                    // One append write per record: several connection workers share
                    // this file, and writeln! may otherwise interleave JSON fragments.
                    let line = format!("{record}\n");
                    let _ = file.write_all(line.as_bytes());
                    last_metrics = Instant::now();
                }
            }
            let notified = self.notify.notified();
            if self.closed.load(Ordering::Acquire) {
                break;
            }
            let negotiated = self.negotiated.load(Ordering::Acquire);
            let pending = self.returned.load(Ordering::Relaxed);
            if pending > 0 {
                pending_since.get_or_insert_with(Instant::now);
            } else {
                pending_since = None;
                coalesced_ready = None;
            }
            let packet = self.dequeue(&mut admission, Instant::now());
            if let Some(mut packet) = packet {
                let started = Instant::now();
                let mut batch_bytes = 0usize;
                super::mpsc::with_send_timeout(
                    async {
                        for index in 0..self.batch_packets {
                            // Negotiation may finish while the queued handshake is being
                            // flushed. Refresh per packet, not once per batch/iteration.
                            let negotiated = self.negotiated.load(Ordering::Acquire);
                            let limit = self.limit.load(Ordering::Acquire);
                            let size = packet.size();
                            if data(&packet) {
                                metrics.data_packets += 1;
                                metrics.data_bytes += size as u64;
                                if negotiated {
                                    self.available.fetch_sub(size.min(limit), Ordering::AcqRel);
                                    if let Some(admission) = &mut admission {
                                        admission.sent(size.min(limit), started);
                                    }
                                }
                            }
                            batch_bytes += size;
                            if negotiated
                                && !packet
                                    .peer_manager_header()
                                    .is_some_and(|h| h.packet_type == PacketType::HandShake as u8)
                            {
                                let grant = self.take_returned();
                                let (framed, prefix) = compact_frame(Some(packet), grant);
                                packet = framed;
                                metrics.credit_prefix_bytes += prefix as u64;
                                metrics.credit_grant_bytes += grant as u64;
                                if grant > 0 {
                                    metrics.piggyback_updates += 1;
                                    pending_since = None;
                                    coalesced_ready = None;
                                }
                            }
                            sink.feed(packet).await?;
                            if index + 1 == self.batch_packets || batch_bytes >= 32768 {
                                break;
                            }
                            let next = self.dequeue(&mut admission, Instant::now());
                            let Some(next) = next else {
                                break;
                            };
                            packet = next;
                        }
                        sink.flush().await
                    },
                    send_timeout,
                )
                .await?;
                metrics.flushes += 1;
                metrics.send_ns += started.elapsed().as_nanos() as u64;
            } else {
                let queued = self.queue.lock().unwrap().bytes > 0;
                let waiting_credit = queued
                    && negotiated
                    && self.available.load(Ordering::Acquire) < self.limit.load(Ordering::Relaxed);
                let now = Instant::now();
                // pop returns None only when no packet is eligible. Compute a
                // single credit deadline and await either it or new work.
                let pending = self.returned.load(Ordering::Acquire);
                if negotiated && pending > 0 {
                    let deadline = self.credit_ready_at(
                        *pending_since.get_or_insert(now),
                        &mut coalesced_ready,
                        now,
                        pending,
                    );
                    if now >= deadline {
                        let grant = self.take_returned();
                        if grant > 0 {
                            let (packet, prefix) = compact_frame(None, grant);
                            let started = Instant::now();
                            super::mpsc::with_send_timeout(sink.send(packet), send_timeout).await?;
                            metrics.credit_packets += 1;
                            metrics.credit_prefix_bytes += prefix as u64;
                            metrics.credit_grant_bytes += grant as u64;
                            metrics.flushes += 1;
                            metrics.send_ns += started.elapsed().as_nanos() as u64;
                        }
                        pending_since = None;
                        coalesced_ready = None;
                        continue;
                    }
                    tokio::select! {
                        _ = notified => {},
                        _ = tokio::time::sleep_until(deadline.into()) => {},
                    }
                } else {
                    notified.await;
                }
                if waiting_credit {
                    metrics.credit_wait_ns += now.elapsed().as_nanos() as u64;
                }
            }
        }
        Ok(())
    }
}

pub fn configure_tcp(stream: &tokio::net::TcpStream, enabled: bool) {
    if !enabled || !option("ET_USERSPACE_QOS_LOWAT") {
        return;
    }
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
    {
        use nix::libc;
        use std::os::fd::AsRawFd;
        #[cfg(target_os = "linux")]
        let option = libc::TCP_NOTSENT_LOWAT;
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        let option = 0x201;
        let value: libc::c_uint = 4096;
        // Unsupported kernels retain normal socket behavior; no global sysctl is changed.
        let result = unsafe {
            libc::setsockopt(
                stream.as_raw_fd(),
                libc::IPPROTO_TCP,
                option,
                &value as *const _ as *const libc::c_void,
                std::mem::size_of_val(&value) as libc::socklen_t,
            )
        };
        if result != 0 {
            tracing::debug!(
                "TCP_NOTSENT_LOWAT unavailable: {}",
                std::io::Error::last_os_error()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn packet(kind: u8, payload: &[u8]) -> ZCPacket {
        let mut p = ZCPacket::new_with_payload(payload);
        p.fill_peer_manager_hdr(1, 2, kind);
        p
    }
    fn compact_state() -> Arc<State> {
        let s = State::new();
        s.negotiate(
            1,
            2,
            &["qos-flow-hint".into(), "qos-hop-credit:4096".into()],
            true,
        );
        assert!(s.negotiated.load(Ordering::Relaxed));
        s
    }
    #[test]
    fn qos_empty_queue_after_burst_does_not_expand_admission() {
        let s = State::new();
        s.negotiate(
            1,
            2,
            &["qos-flow-hint".into(), "qos-hop-credit:1048576".into()],
            true,
        );
        let now = Instant::now();
        let mut admission = Some(adaptive::AdaptiveWindow::new(now));
        for _ in 0..5 {
            s.enqueue(packet(1, &[0; 1384])).unwrap();
        }
        for _ in 0..5 {
            let p = s.dequeue(&mut admission, now).unwrap();
            s.available.fetch_sub(p.size(), Ordering::AcqRel);
            admission.as_mut().unwrap().sent(p.size(), now);
        }
        let before = admission.as_ref().unwrap().window;
        assert!(s.dequeue(&mut admission, now).is_none());
        s.available
            .store(s.limit.load(Ordering::Relaxed), Ordering::Release);
        assert!(
            s.dequeue(&mut admission, now + Duration::from_millis(20))
                .is_none()
        );
        assert_eq!(admission.unwrap().window, before);
    }
    #[test]
    fn compact_varints_are_bounded_canonical_and_exact() {
        for value in [0, 1, 127, 128, 1404, 4096, 8192, 4 * 1024 * 1024] {
            let mut out = BytesMut::new();
            encode_grant(value, &mut out);
            assert_eq!(decode_grant(&out), Some((value as usize, out.len())));
            assert!(out.len() <= MAX_CREDIT_PREFIX);
        }
        for raw in [
            &[][..],
            &[128],
            &[128, 0],
            &[255, 255, 255, 255],
            &[255, 255, 255, 3],
            &[128, 128, 128, 128, 0],
        ] {
            assert_eq!(decode_grant(raw), None);
        }
    }
    #[test]
    fn compact_piggyback_preserves_authenticated_packet_and_clone_credit_lifetime() {
        let s = compact_state();
        s.available.store(0, Ordering::Relaxed);
        let mut original = packet(1, &[91; 200]);
        original
            .mut_peer_manager_header()
            .unwrap()
            .set_encrypted(true);
        let original_bytes = original.tunnel_payload().to_vec();
        let size = original.size();
        let (mut frame, prefix) = compact_frame(Some(original), 1404);
        assert_eq!(prefix, 2);
        assert!(!s.receive(&mut frame).unwrap());
        assert_eq!(frame.tunnel_payload(), original_bytes);
        assert_eq!(s.available.load(Ordering::Relaxed), 1404);
        assert_eq!(s.receive_debt.load(Ordering::Relaxed), size);
        let clone = frame.clone();
        drop(frame);
        assert_eq!(s.returned.load(Ordering::Relaxed), 0);
        drop(clone);
        assert_eq!(s.take_returned(), size);
        assert_eq!(s.receive_debt.load(Ordering::Relaxed), 0);
    }
    #[test]
    fn malformed_or_excess_compact_credit_closes_without_inflating_window() {
        for raw in [&[128][..], &[128, 0], &[1, 2, 3]] {
            let s = compact_state();
            let mut frame = ZCPacket::new_from_buf(BytesMut::from(raw), ZCPacketType::DummyTunnel);
            assert!(s.receive(&mut frame).is_err());
            assert!(s.closed.load(Ordering::Acquire));
            assert_eq!(s.available.load(Ordering::Relaxed), 4096);
        }
        let s = compact_state();
        s.available.store(0, Ordering::Relaxed);
        let (mut frame, _) = compact_frame(None, 4097);
        assert!(s.receive(&mut frame).is_err());
        assert!(s.closed.load(Ordering::Acquire));
        assert_eq!(s.available.load(Ordering::Relaxed), 0);
    }
    #[test]
    fn compact_credit_batches_sparse_returns_but_never_delays_exhausted_peer() {
        assert_eq!(compact_deadline(8192, 100, 100), Duration::from_millis(25));
        assert_eq!(
            compact_deadline(8192, 4096, 4096),
            Duration::from_micros(250)
        );
        assert_eq!(
            compact_deadline(8192, 7000, 7000),
            Duration::from_micros(250)
        );
        let s = State::new();
        s.negotiate(1, 2, &["qos-hop-credit:4096".into()], true);
        assert!(s.negotiated.load(Ordering::Relaxed));
        let udp = State::new();
        udp.negotiate(1, 2, &["qos-hop-credit:4096".into()], false);
        assert!(!udp.negotiated.load(Ordering::Relaxed));
    }
    #[test]
    fn urgent_credit_gets_one_bounded_piggyback_opportunity_after_threshold_crossing() {
        let first = Instant::now();
        let now = first + Duration::from_millis(10);
        let mut ready = None;
        let deadline = compact_ready_at(first, &mut ready, now, 8192, 7000, 7000);
        assert_eq!(deadline, now + Duration::from_micros(250));
        assert_eq!(
            compact_ready_at(
                first,
                &mut ready,
                now + Duration::from_micros(100),
                8192,
                8000,
                8000
            ),
            deadline
        );
        assert_eq!(
            compact_ready_at(
                first,
                &mut None,
                first + Duration::from_millis(26),
                8192,
                100,
                100
            ),
            first + Duration::from_millis(25)
        );
    }
    fn spawn_collector(
        state: Arc<State>,
    ) -> (
        Arc<Mutex<Vec<Vec<u8>>>>,
        Arc<Notify>,
        tokio::task::JoinHandle<()>,
    ) {
        let output = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let ready = Arc::new(Notify::new());
        let sink = futures::sink::unfold(
            (output.clone(), ready.clone()),
            |(out, ready), packet: ZCPacket| async move {
                out.lock().unwrap().push(packet.tunnel_payload().to_vec());
                ready.notify_one();
                Ok::<_, TunnelError>((out, ready))
            },
        );
        let worker = tokio::spawn(async move {
            let mut sink: std::pin::Pin<Box<dyn ZCPacketSink>> = Box::pin(sink);
            state
                .forward(&mut sink, Some(Duration::from_secs(7)))
                .await
                .unwrap();
        });
        (output, ready, worker)
    }
    #[tokio::test]
    async fn queued_handshake_stays_raw_even_if_negotiation_finishes_before_writer_runs() {
        let s = compact_state();
        let handshake = packet(2, &[9; 80]);
        let expected_handshake = handshake.tunnel_payload().to_vec();
        let data_packet = packet(1, &[3; 100]);
        let expected_data = data_packet.tunnel_payload().to_vec();
        s.enqueue(handshake).unwrap();
        s.enqueue(data_packet).unwrap();
        let (output, ready, worker) = spawn_collector(s.clone());
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let notified = ready.notified();
                if output.lock().unwrap().len() >= 2 {
                    break;
                }
                notified.await;
            }
        })
        .await
        .unwrap();
        {
            let frames = output.lock().unwrap();
            assert_eq!(frames[0], expected_handshake);
            assert_eq!(frames[1][0], 0);
            assert_eq!(&frames[1][1..], expected_data);
        }
        s.close();
        worker.await.unwrap();
    }
    #[test]
    fn adaptive_credit_return_does_not_add_25ms_of_artificial_queue_delay() {
        let mut state = compact_state();
        Arc::get_mut(&mut state).unwrap().adaptive = true;
        state.receive_debt.store(100, Ordering::Relaxed);
        let first = Instant::now();
        assert_eq!(
            state.credit_ready_at(first, &mut None, first, 100),
            first + Duration::from_micros(250)
        );
        Arc::get_mut(&mut state).unwrap().adaptive = false;
        assert_eq!(
            state.credit_ready_at(first, &mut None, first, 100),
            first + Duration::from_millis(25)
        );
    }

    #[tokio::test]
    async fn adaptive_admission_waits_at_soft_limit_then_resumes_on_valid_credit() {
        let s = State::new();
        s.negotiate(1, 2, &["qos-hop-credit:1048576".into()], true);
        for _ in 0..20 {
            s.enqueue(packet(1, &[0; 2000])).unwrap();
        }
        let (output, ready, worker) = spawn_collector(s.clone());
        tokio::time::timeout(Duration::from_secs(1), async {
            while output.lock().unwrap().len() < 4 {
                ready.notified().await;
            }
        })
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(output.lock().unwrap().len(), 4);
        let debt = s.limit.load(Ordering::Relaxed) - s.available.load(Ordering::Relaxed);
        assert!(debt <= 8192);
        let (mut credit, _) = compact_frame(None, debt);
        assert!(s.receive(&mut credit).unwrap());
        tokio::time::timeout(Duration::from_secs(1), async {
            while output.lock().unwrap().len() < 5 {
                ready.notified().await;
            }
        })
        .await
        .unwrap();
        s.close();
        worker.await.unwrap();
    }

    #[tokio::test]
    async fn compact_credit_only_frame_bypasses_empty_data_window() {
        let s = compact_state();
        s.available.store(0, Ordering::Relaxed);
        s.returned.store(1024, Ordering::Relaxed);
        s.receive_debt.store(4096, Ordering::Relaxed);
        let (output, ready, worker) = spawn_collector(s.clone());
        tokio::time::timeout(Duration::from_secs(1), ready.notified())
            .await
            .unwrap();
        assert_eq!(output.lock().unwrap()[0], vec![128, 8]);
        assert_eq!(s.available.load(Ordering::Relaxed), 0);
        s.close();
        worker.await.unwrap();
    }
    #[test]
    fn legacy_peer_does_not_enable_new_control_packets_or_random_flow_hints() {
        let s = State::new();
        s.negotiate(1, 2, &[], true);
        assert!(!s.negotiated.load(Ordering::Relaxed));
        let mut p = packet(1, &[1; 100]);
        p.mut_peer_manager_header().unwrap().set_flow_hint(199);
        assert!(!s.receive(&mut p).unwrap());
        assert_eq!(p.peer_manager_header().unwrap().flow_hint(), 199);
        assert_eq!(p.key().2, 0);
        assert!(p.recv_credit.is_none());
        let mut outer = foreign(&packet(PacketType::Data as u8, &[0; 80]));
        let expected = outer.tunnel_payload().to_vec();
        assert!(!s.receive(&mut outer).unwrap());
        assert_eq!(outer.tunnel_payload(), expected);
        assert!(outer.recv_credit.is_none());
        assert!(!outer.control());
    }
    #[test]
    fn credit_is_disabled_for_udp_and_unsupported_or_invalid_capabilities() {
        let udp = State::new();
        udp.negotiate(1, 2, &["qos-hop-credit:4096".into()], false);
        assert!(!udp.negotiated.load(Ordering::Relaxed));
        for capability in [
            "unrecognized-credit:4096",
            "qos-hop-credit:0",
            "qos-hop-credit:99999999",
        ] {
            let state = State::new();
            state.negotiate(1, 2, &[capability.into()], true);
            assert!(!state.negotiated.load(Ordering::Relaxed));
        }
    }
    #[test]
    fn classification_uses_connections_and_not_tcp_sequence_or_http_body() {
        let mut ip = vec![0u8; 80];
        ip[0] = 0x45;
        ip[2..4].copy_from_slice(&80u16.to_be_bytes());
        ip[9] = 6;
        ip[12] = 10;
        ip[15] = 1;
        ip[16] = 10;
        ip[19] = 2;
        ip[20..22].copy_from_slice(&12345u16.to_be_bytes());
        ip[22..24].copy_from_slice(&443u16.to_be_bytes());
        let mut a = packet(1, &ip);
        classify(&mut a);
        ip[24..80].fill(91);
        let mut b = packet(1, &ip);
        classify(&mut b);
        assert_eq!(a.scheduling_flow, b.scheduling_flow);
        ip[20..22].copy_from_slice(&12346u16.to_be_bytes());
        let mut c = packet(1, &ip);
        classify(&mut c);
        assert_ne!(a.scheduling_flow, c.scheduling_flow);
        assert!(a.scheduling_flow.is_some());
    }
    #[test]
    fn closed_sender_rejects_packets_and_short_ip_input_is_safe() {
        let s = State::new();
        s.close();
        assert!(matches!(
            s.enqueue(packet(1, &[0; 40])),
            Err(TunnelError::Shutdown)
        ));
        for length in 0..64 {
            let mut ip = vec![0u8; length];
            if length > 0 {
                ip[0] = 0x4f;
            }
            let mut p = packet(1, &ip);
            classify(&mut p);
            if length < 60 {
                assert!(p.scheduling_flow.is_none());
            }
        }
    }
    fn foreign(inner: &ZCPacket) -> ZCPacket {
        let mut outer = ZCPacket::new_for_foreign_network(&"lab".to_owned(), 2, inner);
        outer.fill_peer_manager_hdr(1, 2, PacketType::ForeignNetworkPacket as u8);
        outer
    }

    #[test]
    fn relay_data_reuses_original_packet_semantics_and_control_remains_control() {
        let state = compact_state();
        for kind in [
            PacketType::Data,
            PacketType::KcpSrc,
            PacketType::KcpDst,
            PacketType::QuicSrc,
            PacketType::QuicDst,
        ] {
            let inner = packet(kind as u8, &[0; 80]);
            let outer = foreign(&inner);
            assert!(!inner.control());
            assert!(!outer.control());
            assert!(data(&inner));
            assert!(data(&outer));
            let (mut frame, _) = compact_frame(Some(outer), 0);
            assert!(!state.receive(&mut frame).unwrap());
            assert!(frame.recv_credit.is_some());
            let size = frame.size();
            drop(frame);
            assert_eq!(state.take_returned(), size);
        }
        for kind in [PacketType::Ping, PacketType::Pong, PacketType::RpcReq] {
            let inner = packet(kind as u8, &[0; 80]);
            assert!(inner.control());
            assert!(foreign(&inner).control());
        }
    }

    #[test]
    fn foreign_wrap_unwrap_retains_credit_until_final_clone_is_consumed() {
        let state = compact_state();
        let mut native = packet(PacketType::Data as u8, &[0; 80]);
        native.mut_peer_manager_header().unwrap().set_flow_hint(73);
        native.scheduling_flow = Some(991);
        let (mut received, _) = compact_frame(Some(native), 0);
        state.receive(&mut received).unwrap();
        let expected = received.size();
        received.scheduling_flow = Some(991);
        let envelope = foreign(&received);
        assert_eq!(envelope.key().2, 991);
        drop(received);
        assert_eq!(state.returned.load(Ordering::Relaxed), 0);
        let copy = envelope.clone();
        let unpacked = envelope.foreign_network_packet();
        assert_eq!(unpacked.scheduling_flow, Some(991));
        assert_eq!(unpacked.peer_manager_header().unwrap().flow_hint(), 73);
        drop(unpacked);
        assert_eq!(state.returned.load(Ordering::Relaxed), 0);
        drop(copy);
        assert_eq!(state.take_returned(), expected);
        // A remote envelope with no local sidecar still uses its inner wire hint.
        let native = packet(PacketType::Data as u8, &[0; 80]);
        let mut hinted = native;
        hinted.mut_peer_manager_header().unwrap().set_flow_hint(73);
        assert_eq!(foreign(&hinted).key().2, 73);
    }

    #[test]
    fn peer_cannot_send_beyond_its_advertised_receive_window() {
        let mut state = compact_state();
        // Test enforcement independently of the default advertised capacity.
        Arc::get_mut(&mut state).unwrap().receive_window = 8192;
        let mut held = Vec::new();
        for _ in 0..2 {
            let (mut frame, _) = compact_frame(Some(packet(1, &[0; 4080])), 0);
            state.receive(&mut frame).unwrap();
            held.push(frame);
        }
        assert_eq!(state.receive_debt.load(Ordering::Relaxed), 8192);
        let (mut excess, _) = compact_frame(Some(packet(1, &[0; 1])), 0);
        assert!(matches!(
            state.receive(&mut excess),
            Err(TunnelError::InvalidPacket(_))
        ));
        assert!(state.closed.load(Ordering::Acquire));
        assert_eq!(state.receive_debt.load(Ordering::Relaxed), 8192);
    }

    #[test]
    fn ipv6_extensions_use_pnet_and_preserve_connection_isolation() {
        let mut ip = vec![0; 68];
        ip[0] = 0x60;
        ip[4..6].copy_from_slice(&28u16.to_be_bytes());
        ip[6] = 0; // Hop-by-Hop
        ip[23] = 1;
        ip[39] = 2;
        ip[40] = 6; // TCP after eight-byte extension
        ip[48..50].copy_from_slice(&12345u16.to_be_bytes());
        ip[50..52].copy_from_slice(&443u16.to_be_bytes());
        let a = flow_hash(&ip).unwrap();
        ip[52..].fill(91);
        assert_eq!(flow_hash(&ip), Some(a));
        ip[48..50].copy_from_slice(&12346u16.to_be_bytes());
        assert_ne!(flow_hash(&ip), Some(a));
        for end in 0..68 {
            assert_eq!(flow_hash(&ip[..end]), None);
        }
        ip[41] = 255; // extension overruns payload
        assert_eq!(flow_hash(&ip), None);
    }

    #[test]
    fn ipv4_fragments_do_not_treat_fragment_bytes_as_ports() {
        let mut ip = vec![0; 40];
        ip[0] = 0x45;
        ip[2..4].copy_from_slice(&40u16.to_be_bytes());
        ip[9] = 6;
        ip[6] = 0x20; // first fragment, more follow
        let a = flow_hash(&ip).unwrap();
        ip[6] = 0;
        ip[7] = 1; // non-initial fragment
        ip[20..].fill(91);
        assert_eq!(flow_hash(&ip), Some(a));
    }

    #[tokio::test]
    async fn qos_uses_callers_send_timeout_and_preserves_sink_error() {
        let state = State::new();
        state.enqueue(packet(1, &[0; 80])).unwrap();
        let pending = futures::sink::unfold((), |(), _: ZCPacket| async {
            std::future::pending::<Result<(), TunnelError>>().await
        });
        let mut sink: std::pin::Pin<Box<dyn ZCPacketSink>> = Box::pin(pending);
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            state.forward(&mut sink, Some(Duration::from_millis(10))),
        )
        .await
        .unwrap();
        assert!(matches!(result, Err(TunnelError::Timeout(_))));
        let state = State::new();
        state.enqueue(packet(1, &[0; 80])).unwrap();
        let failing = futures::sink::unfold((), |(), _: ZCPacket| async {
            Err::<(), TunnelError>(TunnelError::InvalidPacket("sentinel".into()))
        });
        let mut sink: std::pin::Pin<Box<dyn ZCPacketSink>> = Box::pin(failing);
        assert!(matches!(state.forward(&mut sink, None).await,
            Err(TunnelError::InvalidPacket(message)) if message == "sentinel"));
    }
    #[test]
    fn compact_tcp_serialization_keeps_the_same_allocation() {
        use crate::tunnel::common::{TcpZCPacketToBytes, ZCPacketToBytes};
        let (mut frame, _) = compact_frame(Some(packet(1, &[7; 200])), 0);
        let ptr = frame.mut_inner().as_ptr();
        let encoded = TcpZCPacketToBytes.zcpacket_into_bytes(frame).unwrap();
        assert_eq!(
            encoded.as_ptr(),
            ptr,
            "TCP framing allocated and copied the body again"
        );
        let (mut ws_frame, _) = compact_frame(Some(packet(1, &[7; 200])), 0);
        let body = ws_frame.tunnel_payload().to_vec();
        let body_ptr = ws_frame.mut_inner().as_ptr();
        let offset = ws_frame.buf_len() - ws_frame.tunnel_payload().len();
        let encoded = ws_frame.tunnel_payload_bytes();
        assert_eq!(encoded.as_ptr(), body_ptr.wrapping_add(offset));
        assert_eq!(encoded.as_ref(), body);
    }

    #[test]
    fn packet_type_conversion_preserves_credit_flow_and_compact_metadata() {
        let state = compact_state();
        let (mut packet, _) = compact_frame(Some(packet(1, &[7; 200])), 0);
        state.receive(&mut packet).unwrap();
        packet.scheduling_flow = Some(9123);
        packet.hop_compact = true;
        let expected = packet.tunnel_payload().to_vec();
        let size = packet.size();
        let packet = packet.convert_type(ZCPacketType::UDP);
        assert_eq!(state.returned.load(Ordering::Relaxed), 0);
        assert!(packet.recv_credit.is_some());
        assert_eq!(packet.scheduling_flow, Some(9123));
        assert!(packet.hop_compact);
        let packet = packet.convert_type(ZCPacketType::TCP);
        assert_eq!(packet.tunnel_payload(), expected);
        assert!(packet.hop_compact);
        assert!(packet.recv_credit.is_some());
        drop(packet);
        assert_eq!(state.take_returned(), size);
    }
}
