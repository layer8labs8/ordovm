//! Pure-Rust User-Mode NAT Engine (SLIRP-style) & Network Condition Simulator.
//!
//! Provides real host internet connectivity to guest VMs with **zero admin privileges**
//! and **zero TAP drivers**:
//! - ARP responder (`10.0.2.2` gateway, `10.0.2.3` DNS)
//! - ICMP Echo responder (gateway & DNS health checks)
//! - DHCP server (`10.0.2.15/24`, gw `10.0.2.2`, dns `10.0.2.3`)
//! - DNS resolver (host OS resolver for A records + upstream UDP fallback)
//! - Real TCP NAT proxy (RFC 793 state machine backed by host `std::net::TcpStream`)
//! - Real UDP NAT proxy (backed by host `std::net::UdpSocket`)
//! - VMware-style Network Condition Simulation (latency, packet loss, bandwidth cap)

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::io::{ErrorKind, Read, Write};
use std::net::{
    IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener, TcpStream, ToSocketAddrs, UdpSocket,
};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const GATEWAY_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x01];
pub const GATEWAY_IP: [u8; 4] = [10, 0, 2, 2];
pub const DNS_IP: [u8; 4] = [10, 0, 2, 3];
pub const GUEST_DEFAULT_IP: [u8; 4] = [10, 0, 2, 15];
pub const SUBNET_MASK: [u8; 4] = [255, 255, 255, 0];

const TCP_FLAG_FIN: u8 = 0x01;
const TCP_FLAG_SYN: u8 = 0x02;
const TCP_FLAG_RST: u8 = 0x04;
const TCP_FLAG_PSH: u8 = 0x08;
const TCP_FLAG_ACK: u8 = 0x10;
const TCP_MSS: usize = 1440;
/// What fits into one packet of UDP.
const UDP_MOST: usize = 1472;
/// The room for what a guest sends, as TCP can say it without scaling.
const WINDOW: usize = 65535;
/// So many frames may wait for the guest before nothing more is read for it.
const RX_MOST: usize = 4096;
const TCP_FLOWS_MOST: usize = 2048;
const CONNECTS_MOST: usize = 256;
const UDP_FLOWS_MOST: usize = 1024;
/// Every question for a name waits in a thread of its own.
const DNS_MOST: u64 = 64;

/// Host `127.0.0.1:<host_port>` -> Guest `10.0.2.15:<guest_port>` TCP port-forwarding rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortForwardSpec {
    pub host_port: u16,
    pub guest_port: u16,
}

/// VMware Workstation-equivalent network condition simulation & port-forwarding parameters.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NetSimConfig {
    /// Artificial one-way latency added to frames delivered to guest (ms).
    pub latency_ms: u32,
    /// Simulated packet drop percentage (`0.0` .. `100.0`).
    pub packet_loss_pct: f32,
    /// Bandwidth limit in kilobits per second (`0` = unlimited).
    pub bandwidth_kbps: u32,
    /// Enable host NAT internet routing (`true` by default; `false` = isolated local gateway only).
    pub enable_nat: bool,
    /// Host -> Guest TCP port forwards (e.g. `33890:3389` for RDP, `2222:22` for SSH, `8080:80` for HTTP).
    #[serde(default)]
    pub port_forwards: Vec<PortForwardSpec>,
    /// Let the guest reach host loopback services through the gateway `10.0.2.2`
    /// (QEMU SLIRP convention). Off by default: untrusted guest code must not be able to
    /// talk to services bound to the host's `127.0.0.1`, such as the OrdoVM API itself.
    #[serde(default)]
    pub allow_host_loopback: bool,
}

impl NetSimConfig {
    pub fn internet_default() -> Self {
        Self {
            latency_ms: 0,
            packet_loss_pct: 0.0,
            bandwidth_kbps: 0,
            enable_nat: true,
            port_forwards: Vec::new(),
            allow_host_loopback: false,
        }
    }

    /// Map a guest destination address to the host address NAT should contact, or `None`
    /// when the destination must be refused.
    pub fn host_target(&self, dst_ip: [u8; 4]) -> Option<Ipv4Addr> {
        if dst_ip == GATEWAY_IP {
            return self.allow_host_loopback.then_some(Ipv4Addr::LOCALHOST);
        }
        let ip = Ipv4Addr::from(dst_ip);
        // Never let crafted guest packets reach host loopback, "this network",
        // multicast or broadcast addresses.
        if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() || ip.is_broadcast() {
            return None;
        }
        Some(ip)
    }
}

/// Live traffic & NAT counters for diagnostics and monitoring.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NetStats {
    pub tx_packets: u64,
    pub tx_bytes: u64,
    pub rx_packets: u64,
    pub rx_bytes: u64,
    pub dropped_packets: u64,
    pub dhcp_leases: u64,
    pub dns_queries: u64,
    pub tcp_connections_opened: u64,
    pub active_tcp_flows: usize,
    pub active_udp_flows: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct TcpFlowKey {
    guest_ip: [u8; 4],
    guest_port: u16,
    dst_ip: [u8; 4],
    dst_port: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct UdpFlowKey {
    guest_ip: [u8; 4],
    guest_port: u16,
    dst_ip: [u8; 4],
    dst_port: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TcpState {
    Connecting,
    SynSent,
    /// Host -> Guest port-forward accepted on `127.0.0.1:<host_port>`, waiting for guest `SYN+ACK`.
    InboundSynSent,
    /// Until both sides have sent all they have.
    Established,
}

struct TcpFlow {
    guest_mac: [u8; 6],
    state: TcpState,
    stream: Option<TcpStream>,
    /// Next sequence number expected from guest.
    guest_next_seq: u32,
    /// Our next sequence number to send to guest.
    srv_next_seq: u32,
    /// Highest sequence acknowledged by guest.
    srv_acked_seq: u32,
    /// Guest's last advertised receive window.
    guest_rwnd: u32,
    /// Buffered unacked outbound bytes (for flow control & recovery).
    host_tx_buf: VecDeque<u8>,
    /// The room that the guest was told last.
    told_window: u16,
    /// The largest piece the guest takes.
    mss: usize,
    /// The guest has sent all it has; the host's side hears of it when `host_tx_buf` is empty.
    guest_fin: bool,
    host_shut: bool,
    /// The host's side has sent all it has, and the guest was told.
    host_fin: bool,
    last_activity: Instant,
    syn_retries: u8,
    last_syn_sent: Instant,
    connect_result: Option<Arc<Mutex<Option<Result<TcpStream, String>>>>>,
}

impl TcpFlow {
    fn window(&mut self) -> u16 {
        self.told_window = (WINDOW - self.host_tx_buf.len().min(WINDOW)) as u16;
        self.told_window
    }
}

/// Whether the connection `key` began with the number `seq`.
fn existing_is_this(s: &NatShared, key: &TcpFlowKey, seq: u32) -> bool {
    s.tcp_flows.get(key).is_some_and(|flow| {
        matches!(flow.state, TcpState::Connecting | TcpState::SynSent) || flow.guest_next_seq == seq.wrapping_add(1)
    })
}

/// The largest piece that the options of a SYN allow.
fn mss_of(options: &[u8]) -> usize {
    let mut rest = options;
    while let [kind, more @ ..] = rest {
        rest = match (kind, more) {
            (0, _) => break,
            (1, _) => more,
            (2, [4, a, b, ..]) => return usize::from(u16::from_be_bytes([*a, *b])).clamp(64, TCP_MSS),
            (_, [len, ..]) if *len >= 2 => rest.get(usize::from(*len)..).unwrap_or(&[]),
            _ => break,
        }
    }
    TCP_MSS
}

struct UdpFlow {
    guest_mac: [u8; 6],
    socket: UdpSocket,
    last_activity: Instant,
}

struct NatShared {
    guest_mac: [u8; 6],
    sim: NetSimConfig,
    /// Ready-to-deliver RX Ethernet frames for guest.
    rx_ready: VecDeque<Vec<u8>>,
    /// Delayed frames when `sim.latency_ms > 0`.
    rx_delayed: VecDeque<(Instant, Vec<u8>)>,
    /// Token bucket bytes available for `sim.bandwidth_kbps`.
    bw_tokens: f64,
    bw_last_refill: Instant,
    prng_state: u64,
    tcp_flows: HashMap<TcpFlowKey, TcpFlow>,
    udp_flows: HashMap<UdpFlowKey, UdpFlow>,
    /// Active non-blocking host `127.0.0.1:<host_port>` listeners mapped to `(actual_host_port, guest_port)`.
    tcp_listeners: Vec<(TcpListener, u16, u16)>,
    next_host_ephemeral_port: u16,
    next_isn: u32,
    ip_id: u16,
    // Stats
    tx_packets: u64,
    tx_bytes: u64,
    rx_packets: u64,
    rx_bytes: u64,
    dropped_packets: u64,
    dhcp_leases: u64,
    dns_queries: u64,
    tcp_connections_opened: u64,
    wake_cb: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl NatShared {
    fn next_rand_pct(&mut self) -> f32 {
        // Deterministic Xorshift64* for reproducible packet-loss simulation.
        let mut x = self.prng_state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.prng_state = x;
        let val = x.wrapping_mul(0x2545_F491_4F6C_DD1D);
        ((val >> 40) as f32 / ((1u64 << 24) as f32)) * 100.0
    }

    fn should_drop(&mut self) -> bool {
        if self.sim.packet_loss_pct <= 0.0 {
            return false;
        }
        if self.sim.packet_loss_pct >= 100.0 {
            self.dropped_packets += 1;
            return true;
        }
        if self.next_rand_pct() < self.sim.packet_loss_pct {
            self.dropped_packets += 1;
            true
        } else {
            false
        }
    }

    fn enqueue_rx(&mut self, frame: Vec<u8>) {
        if self.should_drop() {
            return;
        }
        if self.sim.latency_ms > 0 || self.sim.bandwidth_kbps > 0 {
            let deliver_at = Instant::now() + Duration::from_millis(self.sim.latency_ms as u64);
            self.rx_delayed.push_back((deliver_at, frame));
        } else {
            self.rx_packets += 1;
            self.rx_bytes += frame.len() as u64;
            self.rx_ready.push_back(frame);
        }
        if let Some(cb) = &self.wake_cb {
            cb();
        }
    }

    fn flush_delayed_and_rate_limit(&mut self) {
        let now = Instant::now();
        if self.sim.bandwidth_kbps > 0 {
            let dt = now.duration_since(self.bw_last_refill).as_secs_f64();
            self.bw_last_refill = now;
            let bytes_per_sec = (self.sim.bandwidth_kbps as f64) * 1000.0 / 8.0;
            self.bw_tokens = (self.bw_tokens + dt * bytes_per_sec).min(bytes_per_sec.max(65536.0));
        }

        while let Some((due, _)) = self.rx_delayed.front() {
            if *due > now {
                break;
            }
            let frame_len = self.rx_delayed.front().unwrap().1.len() as f64;
            if self.sim.bandwidth_kbps > 0 && self.bw_tokens < frame_len {
                break;
            }
            if let Some((_, frame)) = self.rx_delayed.pop_front() {
                if self.sim.bandwidth_kbps > 0 {
                    self.bw_tokens -= frame.len() as f64;
                }
                self.rx_packets += 1;
                self.rx_bytes += frame.len() as u64;
                self.rx_ready.push_back(frame);
            }
        }
    }

    fn next_ip_id(&mut self) -> u16 {
        self.ip_id = self.ip_id.wrapping_add(1);
        self.ip_id
    }

    fn build_ipv4_udp_frame(
        &mut self,
        dst_mac: [u8; 6],
        src_ip: [u8; 4],
        dst_ip: [u8; 4],
        src_port: u16,
        dst_port: u16,
        payload: &[u8],
    ) -> Vec<u8> {
        let payload = &payload[..payload.len().min(UDP_MOST)];
        let udp_len = (8 + payload.len()) as u16;
        let total_len = (20 + udp_len as usize) as u16;
        let ip_id = self.next_ip_id();

        let mut frame = vec![0u8; 14 + total_len as usize];
        // Ethernet header
        frame[0..6].copy_from_slice(&dst_mac);
        frame[6..12].copy_from_slice(&GATEWAY_MAC);
        frame[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
        // IPv4 header
        let ip = &mut frame[14..34];
        ip[0] = 0x45; // v4, IHL=5
        ip[2..4].copy_from_slice(&total_len.to_be_bytes());
        ip[4..6].copy_from_slice(&ip_id.to_be_bytes());
        ip[6..8].copy_from_slice(&0x4000u16.to_be_bytes()); // DF
        ip[8] = 64; // TTL
        ip[9] = 17; // UDP
        ip[12..16].copy_from_slice(&src_ip);
        ip[16..20].copy_from_slice(&dst_ip);
        let ip_csum = ipv4_checksum(ip);
        ip[10..12].copy_from_slice(&ip_csum.to_be_bytes());

        // UDP header + payload
        let udp = &mut frame[34..];
        udp[0..2].copy_from_slice(&src_port.to_be_bytes());
        udp[2..4].copy_from_slice(&dst_port.to_be_bytes());
        udp[4..6].copy_from_slice(&udp_len.to_be_bytes());
        udp[8..].copy_from_slice(payload);
        let udp_csum = transport_checksum(src_ip, dst_ip, 17, udp);
        udp[6..8].copy_from_slice(&if udp_csum == 0 { 0xFFFF } else { udp_csum }.to_be_bytes());
        frame
    }

    #[allow(clippy::too_many_arguments)]
    fn build_ipv4_tcp_frame(
        &mut self,
        dst_mac: [u8; 6],
        src_ip: [u8; 4],
        dst_ip: [u8; 4],
        src_port: u16,
        dst_port: u16,
        seq: u32,
        ack: u32,
        flags: u8,
        window: u16,
        options: &[u8],
        payload: &[u8],
    ) -> Vec<u8> {
        let tcp_hdr_len = 20 + options.len();
        let total_len = (20 + tcp_hdr_len + payload.len()) as u16;
        let ip_id = self.next_ip_id();

        let mut frame = vec![0u8; 14 + total_len as usize];
        // Ethernet header
        frame[0..6].copy_from_slice(&dst_mac);
        frame[6..12].copy_from_slice(&GATEWAY_MAC);
        frame[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
        // IPv4 header
        let ip = &mut frame[14..34];
        ip[0] = 0x45;
        ip[2..4].copy_from_slice(&total_len.to_be_bytes());
        ip[4..6].copy_from_slice(&ip_id.to_be_bytes());
        ip[6..8].copy_from_slice(&0x4000u16.to_be_bytes());
        ip[8] = 64;
        ip[9] = 6; // TCP
        ip[12..16].copy_from_slice(&src_ip);
        ip[16..20].copy_from_slice(&dst_ip);
        let ip_csum = ipv4_checksum(ip);
        ip[10..12].copy_from_slice(&ip_csum.to_be_bytes());

        // TCP header + options + payload
        let tcp = &mut frame[34..];
        tcp[0..2].copy_from_slice(&src_port.to_be_bytes());
        tcp[2..4].copy_from_slice(&dst_port.to_be_bytes());
        tcp[4..8].copy_from_slice(&seq.to_be_bytes());
        tcp[8..12].copy_from_slice(&ack.to_be_bytes());
        tcp[12] = ((tcp_hdr_len / 4) as u8) << 4;
        tcp[13] = flags;
        tcp[14..16].copy_from_slice(&window.to_be_bytes());
        tcp[20..20 + options.len()].copy_from_slice(options);
        tcp[tcp_hdr_len..].copy_from_slice(payload);

        let tcp_csum = transport_checksum(src_ip, dst_ip, 6, tcp);
        tcp[16..18].copy_from_slice(&tcp_csum.to_be_bytes());
        frame
    }
}

fn bind_port_forwards(forwards: &[PortForwardSpec]) -> Vec<(TcpListener, u16, u16)> {
    let mut listeners = Vec::new();
    for pf in forwards {
        if pf.host_port == 0 || pf.guest_port == 0 {
            continue;
        }
        match TcpListener::bind(("127.0.0.1", pf.host_port)) {
            Ok(listener) => {
                let actual_port = listener
                    .local_addr()
                    .map(|a| a.port())
                    .unwrap_or(pf.host_port);
                let _ = listener.set_nonblocking(true);
                listeners.push((listener, actual_port, pf.guest_port));
            }
            Err(e) => tracing::warn!("port {} of this computer leads nowhere: {e}", pf.host_port),
        }
    }
    listeners
}

/// Complete Pure-Rust User-Mode NAT Engine attached to `VirtioNet`.
pub struct NatEngine {
    shared: Arc<Mutex<NatShared>>,
    stop_poller: Arc<AtomicBool>,
    active_flows_hint: Arc<AtomicU64>,
    /// Questions of `ping` that wait for their answer.
    pings: Arc<AtomicU64>,
    /// Questions for names that wait for their answer.
    dns: Arc<AtomicU64>,
    /// Frames the guest has sent.
    sent: Arc<AtomicU64>,
    poller: Option<std::thread::JoinHandle<()>>,
}

impl NatEngine {
    pub fn new(
        guest_mac: [u8; 6],
        sim: NetSimConfig,
        wake_cb: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
        let tcp_listeners = bind_port_forwards(&sim.port_forwards);
        let initial_hint = tcp_listeners.len() as u64;
        let shared = Arc::new(Mutex::new(NatShared {
            guest_mac,
            sim,
            rx_ready: VecDeque::new(),
            rx_delayed: VecDeque::new(),
            bw_tokens: 65536.0,
            bw_last_refill: Instant::now(),
            prng_state: 0xD01D_B000_CAFE_BABE,
            tcp_flows: HashMap::new(),
            udp_flows: HashMap::new(),
            tcp_listeners,
            next_host_ephemeral_port: 40000,
            next_isn: 0x2000_0000,
            ip_id: 1,
            tx_packets: 0,
            tx_bytes: 0,
            rx_packets: 0,
            rx_bytes: 0,
            dropped_packets: 0,
            dhcp_leases: 0,
            dns_queries: 0,
            tcp_connections_opened: 0,
            wake_cb,
        }));

        let stop_poller = Arc::new(AtomicBool::new(false));
        let active_flows_hint = Arc::new(AtomicU64::new(initial_hint));

        // Polls sockets every 2 ms while there is traffic. A quiet network is looked at less
        // often; whatever the guest sends ends the wait at once.
        let shared_bg = Arc::clone(&shared);
        let stop_bg = Arc::clone(&stop_poller);
        let hint_bg = Arc::clone(&active_flows_hint);
        let sent = Arc::new(AtomicU64::new(0));
        let sent_bg = Arc::clone(&sent);
        let poller = std::thread::Builder::new()
            .name("ordovm-nat".into())
            .spawn(move || {
                let mut busy_at = Instant::now();
                let mut seen = 0;
                while !stop_bg.load(Ordering::Acquire) {
                    let look = if hint_bg.load(Ordering::Relaxed) > 0 { poll_nat_shared(&shared_bg) } else { Look::Later };
                    let has_more = look != Look::Later;
                    let sent = sent_bg.load(Ordering::Acquire);
                    if has_more || sent != seen {
                        seen = sent;
                        busy_at = Instant::now();
                    }
                    if has_more {
                        if look == Look::Shortly {
                            std::thread::sleep(Duration::from_millis(1));
                        }
                        continue;
                    }
                    let quiet = busy_at.elapsed() > Duration::from_millis(200);
                    std::thread::park_timeout(Duration::from_millis(if quiet { 25 } else { 2 }));
                }
            })
            .expect("spawn network thread");

        Self {
            shared,
            stop_poller,
            active_flows_hint,
            pings: Arc::default(),
            dns: Arc::default(),
            sent,
            poller: Some(poller),
        }
    }

    pub fn set_wake_callback(&self, wake_cb: Arc<dyn Fn() + Send + Sync>) {
        self.shared.lock().unwrap().wake_cb = Some(wake_cb);
    }

    pub fn set_sim_config(&self, sim: NetSimConfig) {
        let mut s = self.shared.lock().unwrap();
        // The old ones first: a port that stays is taken until then.
        s.tcp_listeners.clear();
        s.tcp_listeners = bind_port_forwards(&sim.port_forwards);
        s.sim = sim;
        let active = (s.tcp_flows.len()
            + s.udp_flows.len()
            + s.rx_delayed.len()
            + s.tcp_listeners.len()) as u64;
        self.active_flows_hint.store(active, Ordering::Relaxed);
    }

    pub fn active_port_forwards(&self) -> Vec<PortForwardSpec> {
        let s = self.shared.lock().unwrap();
        s.tcp_listeners
            .iter()
            .map(|(_, host_port, guest_port)| PortForwardSpec {
                host_port: *host_port,
                guest_port: *guest_port,
            })
            .collect()
    }

    pub fn stats(&self) -> NetStats {
        let s = self.shared.lock().unwrap();
        NetStats {
            tx_packets: s.tx_packets,
            tx_bytes: s.tx_bytes,
            rx_packets: s.rx_packets,
            rx_bytes: s.rx_bytes,
            dropped_packets: s.dropped_packets,
            dhcp_leases: s.dhcp_leases,
            dns_queries: s.dns_queries,
            tcp_connections_opened: s.tcp_connections_opened,
            active_tcp_flows: s.tcp_flows.len(),
            active_udp_flows: s.udp_flows.len(),
        }
    }

    /// Forget every NAT flow and queued frame (e.g. after a guest snapshot restore).
    ///
    /// Dropping the flows closes their host sockets; the restored guest never saw those
    /// connections, so keeping them would only leak sockets and inject stray packets.
    /// Port-forward listeners and statistics are preserved.
    pub fn reset_flows(&self) {
        let mut s = self.shared.lock().unwrap();
        s.tcp_flows.clear();
        s.udp_flows.clear();
        s.rx_ready.clear();
        s.rx_delayed.clear();
        let active = s.tcp_listeners.len() as u64;
        self.active_flows_hint.store(active, Ordering::Relaxed);
    }

    pub fn push_rx_raw(&self, frame: Vec<u8>) {
        self.shared.lock().unwrap().enqueue_rx(frame);
    }

    pub fn pop_rx_ready(&self) -> Option<Vec<u8>> {
        let mut s = self.shared.lock().unwrap();
        s.flush_delayed_and_rate_limit();
        s.rx_ready.pop_front()
    }

    pub fn has_rx_ready(&self) -> bool {
        let mut s = self.shared.lock().unwrap();
        s.flush_delayed_and_rate_limit();
        !s.rx_ready.is_empty()
    }

    /// Poll active TCP/UDP sockets, port-forward listeners & delayed simulation queue synchronously.
    pub fn poll_once(&self) {
        let _ = poll_nat_shared(&self.shared);
        let s = self.shared.lock().unwrap();
        let active = (s.tcp_flows.len()
            + s.udp_flows.len()
            + s.rx_delayed.len()
            + s.tcp_listeners.len()) as u64;
        self.active_flows_hint.store(active, Ordering::Relaxed);
    }

    /// Handle an outbound Ethernet frame transmitted by the guest OS.
    pub fn handle_guest_tx(&self, eth: &[u8]) {
        self.process_guest_tx(eth);
        self.sent.fetch_add(1, Ordering::Release);
        self.wake_poller();
    }

    fn wake_poller(&self) {
        if let Some(poller) = &self.poller {
            poller.thread().unpark();
        }
    }

    fn process_guest_tx(&self, eth: &[u8]) {
        if eth.len() < 14 {
            return;
        }
        let mut s = self.shared.lock().unwrap();
        s.tx_packets += 1;
        s.tx_bytes += eth.len() as u64;
        if s.should_drop() {
            return;
        }
        let src_mac: [u8; 6] = eth[6..12].try_into().unwrap();
        if src_mac != [0; 6] && src_mac != [0xFF; 6] {
            s.guest_mac = src_mac;
        }
        let ethertype = u16::from_be_bytes([eth[12], eth[13]]);
        match ethertype {
            0x0806 => handle_arp(&mut s, eth),
            0x0800 => {
                drop(s);
                self.handle_ipv4(eth, src_mac);
            }
            _ => {}
        }
    }

    fn handle_ipv4(&self, eth: &[u8], src_mac: [u8; 6]) {
        if eth.len() < 34 {
            return;
        }
        let ihl = ((eth[14] & 0x0F) as usize) * 4;
        if ihl < 20 || eth.len() < 14 + ihl {
            return;
        }
        let total_len = u16::from_be_bytes([eth[16], eth[17]]) as usize;
        let ip_end = (14 + total_len).min(eth.len());
        if ip_end < 14 + ihl {
            return;
        }
        if u16::from_be_bytes([eth[20], eth[21]]) & 0x3FFF != 0 {
            // A piece of a larger packet: half a packet is worse than none.
            self.shared.lock().unwrap().dropped_packets += 1;
            return;
        }
        let proto = eth[14 + 9];
        let src_ip: [u8; 4] = eth[14 + 12..14 + 16].try_into().unwrap();
        let dst_ip: [u8; 4] = eth[14 + 16..14 + 20].try_into().unwrap();
        let l4 = &eth[14 + ihl..ip_end];

        match proto {
            1 => self.handle_icmp(&eth[..ip_end], ihl, dst_ip),
            17 => self.handle_udp(src_mac, src_ip, dst_ip, l4),
            6 => self.handle_tcp(src_mac, src_ip, dst_ip, l4),
            _ => {}
        }
    }

    /// Answer `ping`: the gateway and the DNS server are right here, others are asked.
    fn handle_icmp(&self, eth: &[u8], ihl: usize, dst_ip: [u8; 4]) {
        const REQUEST: u8 = 8;
        const HEADER: usize = 8;
        /// Every question waits in a thread of its own.
        const MOST_AT_ONCE: u64 = 16;
        const PATIENCE: Duration = Duration::from_secs(4);
        let icmp = 14 + ihl;
        if eth.len() < icmp + HEADER || eth[icmp] != REQUEST {
            return;
        }
        let mut s = self.shared.lock().unwrap();
        if dst_ip == GATEWAY_IP || dst_ip == DNS_IP {
            if s.rx_ready.len() < RX_MOST {
                s.enqueue_rx(echo_reply(eth, ihl));
            }
            return;
        }
        let host = s.sim.host_target(dst_ip).filter(|_| s.sim.enable_nat);
        let (Some(host), true) = (host, self.pings.load(Ordering::Relaxed) < MOST_AT_ONCE) else {
            s.dropped_packets += 1;
            return;
        };
        drop(s);
        let (shared, hint, pings) =
            (Arc::clone(&self.shared), Arc::clone(&self.active_flows_hint), Arc::clone(&self.pings));
        let request = eth.to_vec();
        hint.fetch_add(1, Ordering::Relaxed);
        pings.fetch_add(1, Ordering::Relaxed);
        std::thread::spawn(move || {
            let data = &request[icmp + HEADER..];
            if super::ping::echo(host, data, PATIENCE).is_some_and(|answer| answer == data) {
                shared.lock().unwrap().enqueue_rx(echo_reply(&request, ihl));
            }
            pings.fetch_sub(1, Ordering::Relaxed);
            hint.fetch_sub(1, Ordering::Relaxed);
        });
    }

    fn handle_udp(&self, src_mac: [u8; 6], src_ip: [u8; 4], dst_ip: [u8; 4], udp: &[u8]) {
        if udp.len() < 8 {
            return;
        }
        let src_port = u16::from_be_bytes([udp[0], udp[1]]);
        let dst_port = u16::from_be_bytes([udp[2], udp[3]]);
        let udp_len = u16::from_be_bytes([udp[4], udp[5]]) as usize;
        let payload_end = udp_len;
        if payload_end < 8 || payload_end > udp.len() {
            return;
        }
        let payload = &udp[8..payload_end];

        // 1. Built-in DHCP Server (guest port 68 -> port 67)
        if dst_port == 67 && src_port == 68 {
            let mut s = self.shared.lock().unwrap();
            handle_dhcp(&mut s, src_mac, payload);
            return;
        }

        let nat_enabled = self.shared.lock().unwrap().sim.enable_nat;
        if !nat_enabled {
            return;
        }

        // 2. Built-in Host-Backed DNS Proxy (port 53 to virtual DNS 10.0.2.3 or any DNS)
        if dst_port == 53 && (dst_ip == DNS_IP || dst_ip == GATEWAY_IP) {
            {
                let mut s = self.shared.lock().unwrap();
                s.dns_queries += 1;
                if payload.len() > UDP_MOST || self.dns.load(Ordering::Relaxed) >= DNS_MOST {
                    s.dropped_packets += 1;
                    return;
                }
            }
            let waiting = Arc::clone(&self.dns);
            waiting.fetch_add(1, Ordering::Relaxed);
            let query = payload.to_vec();
            let shared_dns = Arc::clone(&self.shared);
            let hint_dns = Arc::clone(&self.active_flows_hint);
            hint_dns.fetch_add(1, Ordering::Relaxed);
            let asked = std::thread::Builder::new().spawn(move || {
                if let Some(resp) = resolve_dns_query(&query) {
                    let mut s = shared_dns.lock().unwrap();
                    let frame = s.build_ipv4_udp_frame(
                        src_mac, dst_ip, src_ip, dst_port, src_port, &resp,
                    );
                    s.enqueue_rx(frame);
                }
                hint_dns.fetch_sub(1, Ordering::Relaxed);
                waiting.fetch_sub(1, Ordering::Relaxed);
            });
            if asked.is_err() {
                self.dns.fetch_sub(1, Ordering::Relaxed);
                self.active_flows_hint.fetch_sub(1, Ordering::Relaxed);
            }
            return;
        }

        // 3. General UDP NAT flow via host non-blocking UdpSocket
        let key = UdpFlowKey {
            guest_ip: src_ip,
            guest_port: src_port,
            dst_ip,
            dst_port,
        };
        let mut s = self.shared.lock().unwrap();
        let Some(target_ip) = s.sim.host_target(dst_ip) else {
            s.dropped_packets += 1;
            return;
        };
        let target = SocketAddr::V4(SocketAddrV4::new(target_ip, dst_port));
        if let Some(flow) = s.udp_flows.get_mut(&key) {
            flow.last_activity = Instant::now();
            // An error may be about an earlier packet; then this one has not gone yet.
            let _ = flow.socket.send(payload).or_else(|_| flow.socket.send(payload));
        } else if let Ok(sock) = UdpSocket::bind("0.0.0.0:0").and_then(|sock| {
            // Only `target` may answer.
            sock.connect(target)?;
            sock.set_nonblocking(true)?;
            Ok(sock)
        }) {
            let _ = sock.send(payload);
            if s.udp_flows.len() >= UDP_FLOWS_MOST {
                let oldest = s.udp_flows.iter().min_by_key(|(_, flow)| flow.last_activity).map(|(key, _)| *key);
                oldest.and_then(|key| s.udp_flows.remove(&key));
            }
            s.udp_flows.insert(
                key,
                UdpFlow {
                    guest_mac: src_mac,
                    socket: sock,
                    last_activity: Instant::now(),
                },
            );
            let active = (s.tcp_flows.len()
                + s.udp_flows.len()
                + s.rx_delayed.len()
                + s.tcp_listeners.len()) as u64;
            self.active_flows_hint.store(active, Ordering::Relaxed);
        }
    }

    fn handle_tcp(&self, src_mac: [u8; 6], src_ip: [u8; 4], dst_ip: [u8; 4], tcp: &[u8]) {
        if tcp.len() < 20 {
            return;
        }
        let src_port = u16::from_be_bytes([tcp[0], tcp[1]]);
        let dst_port = u16::from_be_bytes([tcp[2], tcp[3]]);
        let seq = u32::from_be_bytes([tcp[4], tcp[5], tcp[6], tcp[7]]);
        let ack = u32::from_be_bytes([tcp[8], tcp[9], tcp[10], tcp[11]]);
        let data_off = ((tcp[12] >> 4) as usize) * 4;
        if data_off < 20 || tcp.len() < data_off {
            return;
        }
        let flags = tcp[13];
        let window = u16::from_be_bytes([tcp[14], tcp[15]]) as u32;
        let payload = &tcp[data_off..];

        let key = TcpFlowKey {
            guest_ip: src_ip,
            guest_port: src_port,
            dst_ip,
            dst_port,
        };

        let mut s = self.shared.lock().unwrap();
        if !s.sim.enable_nat && !s.tcp_flows.contains_key(&key) {
            // Send RST when NAT is disabled (unless this is an active port-forwarded flow).
            if (flags & TCP_FLAG_RST) == 0 {
                let rst = s.build_ipv4_tcp_frame(
                    src_mac,
                    dst_ip,
                    src_ip,
                    dst_port,
                    src_port,
                    ack,
                    seq.wrapping_add(1),
                    TCP_FLAG_RST | TCP_FLAG_ACK,
                    0,
                    &[],
                    &[],
                );
                s.enqueue_rx(rst);
            }
            return;
        }

        // RST closes flow immediately.
        if (flags & TCP_FLAG_RST) != 0 {
            s.tcp_flows.remove(&key);
            return;
        }

        // New SYN -> asynchronous non-blocking host TCP connect!
        if (flags & TCP_FLAG_SYN) != 0 && (flags & TCP_FLAG_ACK) == 0 {
            // Ignore duplicate SYN if already connecting/established.
            if let Some(existing) = s.tcp_flows.get(&key) {
                if existing.state == TcpState::SynSent {
                    let srv_isn = existing.srv_next_seq.wrapping_sub(1);
                    let g_next = existing.guest_next_seq;
                    let mss_opt = [0x02, 0x04, (TCP_MSS >> 8) as u8, (TCP_MSS & 0xFF) as u8];
                    let synack = s.build_ipv4_tcp_frame(
                        src_mac,
                        dst_ip,
                        src_ip,
                        dst_port,
                        src_port,
                        srv_isn,
                        g_next,
                        TCP_FLAG_SYN | TCP_FLAG_ACK,
                        65535,
                        &mss_opt,
                        &[],
                    );
                    s.enqueue_rx(synack);
                }
                if existing_is_this(&s, &key, seq) {
                    return;
                }
                // The guest has forgotten the old connection, for example because it was reset.
                s.tcp_flows.remove(&key);
            }

            // 10.0.2.2 maps to host 127.0.0.1 only when explicitly allowed (SLIRP convention).
            let connecting = s.tcp_flows.values().filter(|flow| flow.state == TcpState::Connecting).count();
            let full = s.tcp_flows.len() >= TCP_FLOWS_MOST || connecting >= CONNECTS_MOST;
            let Some(connect_ip) = s.sim.host_target(dst_ip).filter(|_| !full) else {
                let rst = s.build_ipv4_tcp_frame(
                    src_mac,
                    dst_ip,
                    src_ip,
                    dst_port,
                    src_port,
                    0,
                    seq.wrapping_add(1),
                    TCP_FLAG_RST | TCP_FLAG_ACK,
                    0,
                    &[],
                    &[],
                );
                s.enqueue_rx(rst);
                s.dropped_packets += 1;
                return;
            };

            let isn = s.next_isn;
            s.next_isn = s.next_isn.wrapping_add(0x0010_0000);
            s.tcp_connections_opened += 1;

            let result_slot: Arc<Mutex<Option<Result<TcpStream, String>>>> =
                Arc::new(Mutex::new(None));
            let slot_bg = Arc::clone(&result_slot);
            let wake_bg = s.wake_cb.clone();
            let target = SocketAddr::V4(SocketAddrV4::new(connect_ip, dst_port));
            let failed = Arc::clone(&result_slot);
            let started = std::thread::Builder::new().spawn(move || {
                let res = TcpStream::connect_timeout(&target, Duration::from_secs(5))
                    .and_then(|st| {
                        st.set_nonblocking(true)?;
                        let _ = st.set_nodelay(true);
                        Ok(st)
                    })
                    .map_err(|e| e.to_string());
                *slot_bg.lock().unwrap() = Some(res);
                if let Some(cb) = wake_bg {
                    cb();
                }
            });
            if let Err(e) = started {
                *failed.lock().unwrap() = Some(Err(e.to_string()));
            }

            s.tcp_flows.insert(
                key,
                TcpFlow {
                    guest_mac: src_mac,
                    state: TcpState::Connecting,
                    stream: None,
                    guest_next_seq: seq.wrapping_add(1),
                    srv_next_seq: isn,
                    srv_acked_seq: isn,
                    guest_rwnd: window.max(1460),
                    told_window: WINDOW as u16,
                    mss: mss_of(&tcp[20..data_off]),
                    guest_fin: false,
                    host_shut: false,
                    host_fin: false,
                    host_tx_buf: VecDeque::new(),
                    last_activity: Instant::now(),
                    syn_retries: 0,
                    last_syn_sent: Instant::now(),
                    connect_result: Some(result_slot),
                },
            );
            let active = (s.tcp_flows.len()
                + s.udp_flows.len()
                + s.rx_delayed.len()
                + s.tcp_listeners.len()) as u64;
            self.active_flows_hint.store(active, Ordering::Relaxed);
            return;
        }

        // Guest SYN+ACK completing an inbound Host -> Guest port-forward 3-way handshake!
        if (flags & TCP_FLAG_SYN) != 0 && (flags & TCP_FLAG_ACK) != 0 {
            let mut reply_ack: Option<(u32, u32)> = None;
            if let Some(flow) = s.tcp_flows.get_mut(&key) {
                if flow.state == TcpState::InboundSynSent && ack == flow.srv_next_seq {
                    flow.guest_mac = src_mac;
                    flow.guest_next_seq = seq.wrapping_add(1);
                    flow.srv_acked_seq = ack;
                    flow.guest_rwnd = window;
                    flow.mss = mss_of(&tcp[20..data_off]);
                    flow.state = TcpState::Established;
                    flow.last_activity = Instant::now();
                    reply_ack = Some((flow.srv_next_seq, flow.guest_next_seq));
                } else if flow.state == TcpState::Established {
                    // Duplicate SYN+ACK from guest -> re-ACK!
                    reply_ack = Some((flow.srv_next_seq, flow.guest_next_seq));
                }
            }
            if let Some((s_seq, g_ack)) = reply_ack {
                let f = s.build_ipv4_tcp_frame(
                    src_mac,
                    dst_ip,
                    src_ip,
                    dst_port,
                    src_port,
                    s_seq,
                    g_ack,
                    TCP_FLAG_ACK,
                    65535,
                    &[],
                    &[],
                );
                s.enqueue_rx(f);
            }
            return;
        }

        // Existing TCP flow packet (ACK / data / FIN).
        let mut send_ack: Option<(u32, u32, u16)> = None;

        if let Some(flow) = s.tcp_flows.get_mut(&key) {
            flow.last_activity = Instant::now();
            // 0 as well: the guest takes nothing until it says otherwise, and nothing is sent twice.
            flow.guest_rwnd = window;
            if (flags & TCP_FLAG_ACK) != 0 {
                // Only what was sent can be acknowledged.
                let diff = ack.wrapping_sub(flow.srv_acked_seq);
                if diff > 0 && diff <= flow.srv_next_seq.wrapping_sub(flow.srv_acked_seq) {
                    flow.srv_acked_seq = ack;
                }
                if flow.state == TcpState::SynSent && ack == flow.srv_next_seq {
                    flow.state = TcpState::Established;
                }
            }

            if flow.state == TcpState::Established {
                let fin = (flags & TCP_FLAG_FIN) != 0;
                // Anything but a plain "I have got it" is answered: data, a question whether this side
                // is still there, and what came twice or too early.
                let mut answer = !payload.is_empty() || fin || seq != flow.guest_next_seq;
                let room = WINDOW - flow.host_tx_buf.len().min(WINDOW);
                if seq == flow.guest_next_seq && !flow.guest_fin && payload.len() <= room {
                    flow.guest_next_seq = flow.guest_next_seq.wrapping_add(payload.len() as u32);
                    flow.host_tx_buf.extend(payload);
                    if fin {
                        flow.guest_next_seq = flow.guest_next_seq.wrapping_add(1);
                        flow.guest_fin = true;
                    }
                    if let Some(st) = &mut flow.stream {
                        // What goes wrong here is seen again, and told, at the next poll.
                        let _ = flush_host_tx(st, &mut flow.host_tx_buf);
                    }
                } else if payload.is_empty() && !fin && flow.guest_fin {
                    answer = seq != flow.guest_next_seq;
                }
                if answer {
                    send_ack = Some((flow.srv_next_seq, flow.guest_next_seq, flow.window()));
                }
            }
        } else if (flags & TCP_FLAG_ACK) != 0 {
            // Unknown flow -> politely reset.
            let rst = s.build_ipv4_tcp_frame(
                src_mac,
                dst_ip,
                src_ip,
                dst_port,
                src_port,
                ack,
                0,
                TCP_FLAG_RST,
                0,
                &[],
                &[],
            );
            s.enqueue_rx(rst);
        }

        if let Some((s_seq, g_ack, room)) = send_ack {
            let f = s.build_ipv4_tcp_frame(
                src_mac,
                dst_ip,
                src_ip,
                dst_port,
                src_port,
                s_seq,
                g_ack,
                TCP_FLAG_ACK,
                room,
                &[],
                &[],
            );
            s.enqueue_rx(f);
        }
    }
}

impl Drop for NatEngine {
    fn drop(&mut self) {
        self.stop_poller.store(true, Ordering::Release);
        self.wake_poller();
        if let Some(h) = self.poller.take() {
            let _ = h.join();
        }
    }
}

/// Fails when the other side takes nothing any more.
fn flush_host_tx(stream: &mut TcpStream, buf: &mut VecDeque<u8>) -> std::io::Result<()> {
    while !buf.is_empty() {
        match stream.write(buf.as_slices().0) {
            Ok(0) => break,
            Ok(n) => drop(buf.drain(..n)),
            Err(e) if e.kind() == ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// When there may be something to do again.
#[derive(PartialEq)]
enum Look {
    AtOnce,
    /// Frames wait for their time.
    Shortly,
    Later,
}

/// Poll all pending TCP connects, readable TCP/UDP sockets, and delayed frames.
fn poll_nat_shared(shared: &Arc<Mutex<NatShared>>) -> Look {
    let mut s = shared.lock().unwrap();
    let mut did_work = false;
    let now = Instant::now();

    let ready = s.rx_ready.len();
    s.flush_delayed_and_rate_limit();
    if s.rx_ready.len() > ready {
        if let Some(cb) = &s.wake_cb {
            cb();
        }
    }

    // 0. Accept incoming Host -> Guest TCP port-forward connections on 127.0.0.1:<host_port>
    let mut accepted_inbound: Vec<(TcpStream, u16)> = Vec::new();
    for (listener, _host_port, guest_port) in &s.tcp_listeners {
        loop {
            match listener.accept() {
                Ok((stream, _peer)) => {
                    let _ = stream.set_nonblocking(true);
                    let _ = stream.set_nodelay(true);
                    accepted_inbound.push((stream, *guest_port));
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
    }
    let mut frames_to_enqueue: Vec<Vec<u8>> = Vec::new();
    for (stream, guest_port) in accepted_inbound {
        if s.tcp_flows.len() >= TCP_FLOWS_MOST {
            continue; // the connection is closed
        }
        // There are more numbers than connections, so one is free.
        let ephem_port = loop {
            let port = s.next_host_ephemeral_port;
            s.next_host_ephemeral_port = if port >= 60000 { 40000 } else { port + 1 };
            let key = TcpFlowKey { guest_ip: GUEST_DEFAULT_IP, guest_port, dst_ip: GATEWAY_IP, dst_port: port };
            if !s.tcp_flows.contains_key(&key) {
                break port;
            }
        };
        let isn = s.next_isn;
        s.next_isn = s.next_isn.wrapping_add(0x0010_0000);
        s.tcp_connections_opened += 1;
        let g_mac = s.guest_mac;

        let key = TcpFlowKey {
            guest_ip: GUEST_DEFAULT_IP,
            guest_port,
            dst_ip: GATEWAY_IP,
            dst_port: ephem_port,
        };
        s.tcp_flows.insert(
            key,
            TcpFlow {
                guest_mac: g_mac,
                state: TcpState::InboundSynSent,
                stream: Some(stream),
                guest_next_seq: 0,
                srv_next_seq: isn.wrapping_add(1),
                srv_acked_seq: isn,
                guest_rwnd: 65535,
                told_window: WINDOW as u16,
                mss: TCP_MSS,
                guest_fin: false,
                host_shut: false,
                host_fin: false,
                host_tx_buf: VecDeque::new(),
                last_activity: now,
                syn_retries: 0,
                last_syn_sent: now,
                connect_result: None,
            },
        );
        let mss_opt = [0x02, 0x04, (TCP_MSS >> 8) as u8, (TCP_MSS & 0xFF) as u8];
        let syn = s.build_ipv4_tcp_frame(
            g_mac,
            GATEWAY_IP,
            GUEST_DEFAULT_IP,
            ephem_port,
            guest_port,
            isn,
            0,
            TCP_FLAG_SYN,
            65535,
            &mss_opt,
            &[],
        );
        frames_to_enqueue.push(syn);
        did_work = true;
    }

    // 1. Poll TCP flows
    let keys: Vec<TcpFlowKey> = s.tcp_flows.keys().copied().collect();
    let mut to_remove = Vec::new();
    let full = s.rx_ready.len() + s.rx_delayed.len() >= RX_MOST;

    for key in keys {
        let mut next_frame: Option<(bool, u8, u32, u32, Vec<u8>, Vec<u8>, [u8; 6])> = None;
        let mut data_chunks: Vec<(u32, u32, Vec<u8>, [u8; 6])> = Vec::new();
        let mut room = WINDOW as u16;

        if let Some(flow) = s.tcp_flows.get_mut(&key) {
            // Keep interactive Established RDP/SSH sessions alive up to 1 hour; short timeout for handshakes.
            if flow.guest_fin && flow.host_shut && flow.host_fin && flow.srv_acked_seq == flow.srv_next_seq {
                to_remove.push(key);
                continue;
            }
            let max_idle = if flow.state == TcpState::Established && !(flow.guest_fin && flow.host_fin) {
                Duration::from_secs(3600)
            } else {
                Duration::from_secs(30)
            };
            if now.duration_since(flow.last_activity) > max_idle {
                to_remove.push(key);
                continue;
            }

            // Retransmit inbound SYN up to 4 times if guest ARP/TCP stack was still warming up.
            if flow.state == TcpState::InboundSynSent
                && now.duration_since(flow.last_syn_sent) >= Duration::from_millis(400)
            {
                if flow.syn_retries >= 4 {
                    to_remove.push(key);
                    continue;
                }
                flow.syn_retries += 1;
                flow.last_syn_sent = now;
                let mss_opt = vec![0x02, 0x04, (TCP_MSS >> 8) as u8, (TCP_MSS & 0xFF) as u8];
                next_frame = Some((
                    false,
                    TCP_FLAG_SYN,
                    flow.srv_next_seq.wrapping_sub(1),
                    0,
                    mss_opt,
                    Vec::new(),
                    flow.guest_mac,
                ));
            }

            // A) Check async connect completion
            if flow.state == TcpState::Connecting {
                let done = flow
                    .connect_result
                    .as_ref()
                    .and_then(|slot| slot.lock().unwrap().take());
                if let Some(res) = done {
                    flow.connect_result = None;
                    did_work = true;
                    match res {
                        Ok(stream) => {
                            flow.stream = Some(stream);
                            let syn_seq = flow.srv_next_seq;
                            flow.srv_next_seq = flow.srv_next_seq.wrapping_add(1);
                            flow.state = TcpState::SynSent;
                            let mss_opt =
                                vec![0x02, 0x04, (TCP_MSS >> 8) as u8, (TCP_MSS & 0xFF) as u8];
                            next_frame = Some((
                                false,
                                TCP_FLAG_SYN | TCP_FLAG_ACK,
                                syn_seq,
                                flow.guest_next_seq,
                                mss_opt,
                                Vec::new(),
                                flow.guest_mac,
                            ));
                        }
                        Err(_) => {
                            next_frame = Some((
                                true,
                                TCP_FLAG_RST | TCP_FLAG_ACK,
                                flow.srv_next_seq,
                                flow.guest_next_seq,
                                Vec::new(),
                                Vec::new(),
                                flow.guest_mac,
                            ));
                        }
                    }
                }
            }

            // B) Flush buffered guest TX and read incoming host RX for ESTABLISHED flows
            if flow.state == TcpState::Established {
                if let Some(st) = &mut flow.stream {
                    let waiting = flow.host_tx_buf.len();
                    let broken = waiting > 0 && flush_host_tx(st, &mut flow.host_tx_buf).is_err();
                    did_work |= flow.host_tx_buf.len() < waiting;
                    if broken {
                        to_remove.push(key);
                    }
                    if flow.guest_fin && !flow.host_shut && flow.host_tx_buf.is_empty() {
                        let _ = st.shutdown(std::net::Shutdown::Write);
                        flow.host_shut = true;
                    }
                    if broken || (usize::from(flow.told_window) < WINDOW / 2 && flow.host_tx_buf.len() < WINDOW / 4) {
                        // Not possible any more, or there is room again.
                        let flags = if broken { TCP_FLAG_RST | TCP_FLAG_ACK } else { TCP_FLAG_ACK };
                        next_frame = Some((false, flags, flow.srv_next_seq, flow.guest_next_seq, Vec::new(), Vec::new(), flow.guest_mac));
                        flow.told_window = WINDOW as u16;
                    }
                    // Send up to 32 segments (~46 KiB) per poll for smooth 60 FPS RDP/HTTP throughput
                    room = (WINDOW - flow.host_tx_buf.len().min(WINDOW)) as u16;
                    flow.told_window = room;
                    let segments = if broken || flow.host_fin || full { 0 } else { 32 };
                    for _ in 0..segments {
                        let in_flight = flow.srv_next_seq.wrapping_sub(flow.srv_acked_seq);
                        let avail_win = flow.guest_rwnd.saturating_sub(in_flight) as usize;
                        if avail_win == 0 {
                            break;
                        }
                        let cap = avail_win.min(flow.mss);
                        let mut buf = vec![0u8; cap];
                        match st.read(&mut buf) {
                            Ok(0) => {
                                // Remote closed -> send FIN | ACK
                                let fin_seq = flow.srv_next_seq;
                                flow.srv_next_seq = flow.srv_next_seq.wrapping_add(1);
                                flow.host_fin = true;
                                flow.last_activity = now;
                                did_work = true;
                                next_frame = Some((
                                    false,
                                    TCP_FLAG_FIN | TCP_FLAG_ACK,
                                    fin_seq,
                                    flow.guest_next_seq,
                                    Vec::new(),
                                    Vec::new(),
                                    flow.guest_mac,
                                ));
                                break;
                            }
                            Ok(n) => {
                                buf.truncate(n);
                                let seg_seq = flow.srv_next_seq;
                                flow.srv_next_seq = flow.srv_next_seq.wrapping_add(n as u32);
                                flow.last_activity = now;
                                did_work = true;
                                data_chunks.push((seg_seq, flow.guest_next_seq, buf, flow.guest_mac));
                            }
                            Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                            Err(_) => {
                                did_work = true;
                                next_frame = Some((
                                    true,
                                    TCP_FLAG_RST | TCP_FLAG_ACK,
                                    flow.srv_next_seq,
                                    flow.guest_next_seq,
                                    Vec::new(),
                                    Vec::new(),
                                    flow.guest_mac,
                                ));
                                break;
                            }
                        }
                    }
                }
            }
        }

        for (seg_seq, g_ack, data, g_mac) in data_chunks {
            let f = s.build_ipv4_tcp_frame(
                g_mac,
                key.dst_ip,
                key.guest_ip,
                key.dst_port,
                key.guest_port,
                seg_seq,
                g_ack,
                TCP_FLAG_PSH | TCP_FLAG_ACK,
                room,
                &[],
                &data,
            );
            frames_to_enqueue.push(f);
        }
        if let Some((remove_after, flags, seq, ack, opts, data, g_mac)) = next_frame {
            let f = s.build_ipv4_tcp_frame(
                g_mac,
                key.dst_ip,
                key.guest_ip,
                key.dst_port,
                key.guest_port,
                seq,
                ack,
                flags,
                room,
                &opts,
                &data,
            );
            frames_to_enqueue.push(f);
            if remove_after {
                to_remove.push(key);
            }
        }
    }

    for k in to_remove {
        s.tcp_flows.remove(&k);
    }

    // 2. Poll UDP flows
    let udp_keys: Vec<UdpFlowKey> = s.udp_flows.keys().copied().collect();
    let mut udp_remove = Vec::new();
    let mut udp_replies = Vec::new();
    let mut room = RX_MOST.saturating_sub(s.rx_ready.len() + frames_to_enqueue.len());
    for key in udp_keys {
        if let Some(flow) = s.udp_flows.get_mut(&key) {
            if now.duration_since(flow.last_activity) > Duration::from_secs(30) {
                udp_remove.push(key);
                continue;
            }
            let mut buf = [0u8; UDP_MOST];
            while let (true, Ok(n)) = (room > 0, flow.socket.recv(&mut buf)) {
                room -= 1;
                flow.last_activity = now;
                did_work = true;
                udp_replies.push((flow.guest_mac, key, buf[..n].to_vec()));
            }
        }
    }
    for k in udp_remove {
        s.udp_flows.remove(&k);
    }
    for (g_mac, key, payload) in udp_replies {
        let f = s.build_ipv4_udp_frame(
            g_mac,
            key.dst_ip,
            key.guest_ip,
            key.dst_port,
            key.guest_port,
            &payload,
        );
        frames_to_enqueue.push(f);
    }

    for f in frames_to_enqueue {
        s.enqueue_rx(f);
    }

    if !s.rx_delayed.is_empty() {
        return Look::Shortly;
    }
    if did_work { Look::AtOnce } else { Look::Later }
}

fn handle_arp(s: &mut NatShared, eth: &[u8]) {
    if eth.len() < 42 {
        return;
    }
    let oper = u16::from_be_bytes([eth[20], eth[21]]);
    let target_ip: [u8; 4] = eth[38..42].try_into().unwrap();
    if oper == 1 && (target_ip == GATEWAY_IP || target_ip == DNS_IP) {
        let mut reply = vec![0u8; 42];
        reply[0..6].copy_from_slice(&eth[6..12]);
        reply[6..12].copy_from_slice(&GATEWAY_MAC);
        reply[12..14].copy_from_slice(&0x0806u16.to_be_bytes());
        reply[14..16].copy_from_slice(&1u16.to_be_bytes());
        reply[16..18].copy_from_slice(&0x0800u16.to_be_bytes());
        reply[18] = 6;
        reply[19] = 4;
        reply[20..22].copy_from_slice(&2u16.to_be_bytes());
        reply[22..28].copy_from_slice(&GATEWAY_MAC);
        reply[28..32].copy_from_slice(&target_ip);
        reply[32..38].copy_from_slice(&eth[22..28]);
        reply[38..42].copy_from_slice(&eth[28..32]);
        s.enqueue_rx(reply);
    }
}

/// The answer to the `ping` in `eth`, whose IP header has `ihl` bytes: the same packet, sent back.
fn echo_reply(eth: &[u8], ihl: usize) -> Vec<u8> {
    let icmp_off = 14 + ihl;
    let mut reply = eth.to_vec();
    reply[0..6].copy_from_slice(&eth[6..12]);
    reply[6..12].copy_from_slice(&GATEWAY_MAC);
    reply[14 + 12..14 + 16].copy_from_slice(&eth[14 + 16..14 + 20]);
    reply[14 + 16..14 + 20].copy_from_slice(&eth[14 + 12..14 + 16]);
    reply[14 + 10] = 0;
    reply[14 + 11] = 0;
    let ip_csum = ipv4_checksum(&reply[14..14 + ihl]);
    reply[14 + 10..14 + 12].copy_from_slice(&ip_csum.to_be_bytes());
    reply[icmp_off] = 0;
    reply[icmp_off + 2] = 0;
    reply[icmp_off + 3] = 0;
    let icmp_csum = ipv4_checksum(&reply[icmp_off..]);
    reply[icmp_off + 2..icmp_off + 4].copy_from_slice(&icmp_csum.to_be_bytes());
    reply
}

/// Built-in RFC 2131 DHCP Server handing out `10.0.2.15/24`, gw `10.0.2.2`, dns `10.0.2.3`.
fn handle_dhcp(s: &mut NatShared, src_mac: [u8; 6], bootp: &[u8]) {
    if bootp.len() < 240 {
        return;
    }
    // Check magic cookie 99.130.83.99
    if bootp[236..240] != [99, 130, 83, 99] {
        return;
    }
    let mut msg_type = 0u8;
    let mut i = 240;
    while i < bootp.len() {
        let opt = bootp[i];
        if opt == 255 {
            break;
        }
        if opt == 0 {
            i += 1;
            continue;
        }
        if i + 1 >= bootp.len() {
            break;
        }
        let len = bootp[i + 1] as usize;
        if opt == 53 && len >= 1 && i + 2 < bootp.len() {
            msg_type = bootp[i + 2];
        }
        i += 2 + len;
    }

    let reply_type = match msg_type {
        1 => 2u8, // DISCOVER -> OFFER
        3 => {
            s.dhcp_leases += 1;
            5u8 // REQUEST -> ACK
        }
        _ => return,
    };

    let mut resp = vec![0u8; 300];
    resp[0] = 2; // BOOTREPLY
    resp[1] = 1; // Ethernet
    resp[2] = 6; // MAC len
    resp[4..8].copy_from_slice(&bootp[4..8]); // xid
    resp[10..12].copy_from_slice(&bootp[10..12]); // flags
    resp[16..20].copy_from_slice(&GUEST_DEFAULT_IP); // yiaddr
    resp[20..24].copy_from_slice(&GATEWAY_IP); // siaddr
    resp[28..34].copy_from_slice(&bootp[28..34]); // chaddr
    resp[236..240].copy_from_slice(&[99, 130, 83, 99]);

    let mut o = 240;
    let mut push_opt = |code: u8, data: &[u8]| {
        resp[o] = code;
        resp[o + 1] = data.len() as u8;
        resp[o + 2..o + 2 + data.len()].copy_from_slice(data);
        o += 2 + data.len();
    };
    push_opt(53, &[reply_type]);
    push_opt(54, &GATEWAY_IP);
    push_opt(51, &86_400u32.to_be_bytes());
    push_opt(1, &SUBNET_MASK);
    push_opt(3, &GATEWAY_IP);
    push_opt(6, &DNS_IP);
    resp[o] = 255;
    o += 1;
    resp.truncate(o);

    let frame = s.build_ipv4_udp_frame(src_mac, GATEWAY_IP, [255, 255, 255, 255], 67, 68, &resp);
    s.enqueue_rx(frame);
}

/// Resolve a raw DNS wire query using the host OS resolver for A records (works behind any firewall/VPN)
/// with direct upstream UDP fallback (`1.1.1.1:53`, `8.8.8.8:53`) for non-A records.
pub fn resolve_dns_query(query: &[u8]) -> Option<Vec<u8>> {
    if query.len() < 12 {
        return None;
    }
    // Parse single question QNAME + QTYPE + QCLASS
    let qdcount = u16::from_be_bytes([query[4], query[5]]);
    if qdcount >= 1 {
        let mut labels = Vec::new();
        let mut pos = 12;
        while pos < query.len() {
            let len = query[pos] as usize;
            pos += 1;
            if len == 0 {
                break;
            }
            if pos + len > query.len() {
                break;
            }
            if let Ok(s) = std::str::from_utf8(&query[pos..pos + len]) {
                labels.push(s.to_string());
            }
            pos += len;
        }
        if pos + 4 <= query.len() {
            let qtype = u16::from_be_bytes([query[pos], query[pos + 1]]);
            let qclass = u16::from_be_bytes([query[pos + 2], query[pos + 3]]);
            let question_end = pos + 4;
            let host = labels.join(".");

            // Handle A record (1) via host OS resolver so corporate/ISP DNS & /etc/hosts work seamlessly.
            if qtype == 1 && qclass == 1 && !host.is_empty() {
                if let Ok(addrs) = (host.as_str(), 0u16).to_socket_addrs() {
                    let v4s: Vec<[u8; 4]> = addrs
                        .filter_map(|sa| match sa.ip() {
                            IpAddr::V4(v4) => Some(v4.octets()),
                            _ => None,
                        })
                        .take(4)
                        .collect();
                    if !v4s.is_empty() {
                        let mut resp = Vec::with_capacity(question_end + v4s.len() * 16);
                        resp.extend_from_slice(&query[..question_end]);
                        // QR=1, RD=1, RA=1, RCODE=0
                        resp[2] = 0x81;
                        resp[3] = 0x80;
                        resp[6..8].copy_from_slice(&(v4s.len() as u16).to_be_bytes()); // ANCOUNT
                        resp[8..10].copy_from_slice(&0u16.to_be_bytes());
                        resp[10..12].copy_from_slice(&0u16.to_be_bytes());
                        for ip in v4s {
                            resp.extend_from_slice(&[0xC0, 0x0C]); // Name ptr -> offset 12
                            resp.extend_from_slice(&1u16.to_be_bytes()); // TYPE A
                            resp.extend_from_slice(&1u16.to_be_bytes()); // CLASS IN
                            resp.extend_from_slice(&60u32.to_be_bytes()); // TTL 60s
                            resp.extend_from_slice(&4u16.to_be_bytes()); // RDLENGTH 4
                            resp.extend_from_slice(&ip);
                        }
                        return Some(resp);
                    }
                }
            }
            // For AAAA (28) return clean NODATA so IPv4-only guest stacks fall back immediately.
            if qtype == 28 && qclass == 1 {
                let mut resp = query[..question_end].to_vec();
                resp[2] = 0x81;
                resp[3] = 0x80;
                resp[6..12].fill(0);
                return Some(resp);
            }
        }
    }

    // Fallback: direct upstream UDP DNS forwarder.
    for upstream in ["1.1.1.1:53", "8.8.8.8:53"] {
        if let Ok(sock) = UdpSocket::bind("0.0.0.0:0") {
            let _ = sock.set_read_timeout(Some(Duration::from_millis(1500)));
            if sock.connect(upstream).is_ok() && sock.send(query).is_ok() {
                let mut buf = [0u8; 1500];
                if let Some(n) = sock.recv(&mut buf).ok().filter(|n| *n >= 12 && buf[..2] == query[..2]) {
                    return Some(buf[..n].to_vec());
                }
            }
        }
    }
    None
}

/// Standard RFC 1071 Internet checksum.
pub fn ipv4_checksum(data: &[u8]) -> u16 {
    let mut sum = 0u32;
    let mut chunks = data.chunks_exact(2);
    for c in &mut chunks {
        sum += u16::from_be_bytes([c[0], c[1]]) as u32;
    }
    if let Some(&rem) = chunks.remainder().first() {
        sum += (rem as u32) << 8;
    }
    while (sum >> 16) != 0 {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    !(sum as u16)
}

/// IPv4 pseudo-header + TCP/UDP transport checksum.
pub fn transport_checksum(src_ip: [u8; 4], dst_ip: [u8; 4], proto: u8, l4: &[u8]) -> u16 {
    let mut sum = 0u32;
    sum += u16::from_be_bytes([src_ip[0], src_ip[1]]) as u32;
    sum += u16::from_be_bytes([src_ip[2], src_ip[3]]) as u32;
    sum += u16::from_be_bytes([dst_ip[0], dst_ip[1]]) as u32;
    sum += u16::from_be_bytes([dst_ip[2], dst_ip[3]]) as u32;
    sum += proto as u32;
    sum += l4.len() as u32;

    let mut chunks = l4.chunks_exact(2);
    for c in &mut chunks {
        sum += u16::from_be_bytes([c[0], c[1]]) as u32;
    }
    if let Some(&rem) = chunks.remainder().first() {
        sum += (rem as u32) << 8;
    }
    while (sum >> 16) != 0 {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    !(sum as u16)
}
