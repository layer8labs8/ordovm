//! VirtIO-Net (`DeviceID = 1`) backed by OrdoVM's Pure-Rust User-Mode NAT Engine
//! (DHCP, ARP, ICMP, DNS Proxy, Real TCP/UDP NAT Internet, and VMware-style Network Simulation).

use crate::virtio::mmio::{DeviceState, VirtioDevice};
use crate::virtio::nat::{NatEngine, NetSimConfig, NetStats, PortForwardSpec};
use crate::virtio::queue::VirtQueue;
use ordovm_mem::GuestMemory;
use std::collections::VecDeque;
use std::sync::Arc;

pub const VIRTIO_ID_NET: u32 = 1;
const VIRTIO_NET_F_MAC: u64 = 1 << 5;
const VIRTIO_NET_F_STATUS: u64 = 1 << 16;
const VIRTIO_NET_S_LINK_UP: u16 = 1;
const VIRTIO_NET_HDR_LEN: usize = 12;

/// Thread-safe control handle to inspect live VirtIO-Net traffic & reconfigure simulation at runtime.
#[derive(Clone)]
pub struct NetHandle {
    nat: Arc<NatEngine>,
}

impl NetHandle {
    pub fn stats(&self) -> NetStats {
        self.nat.stats()
    }

    pub fn active_port_forwards(&self) -> Vec<PortForwardSpec> {
        self.nat.active_port_forwards()
    }

    pub fn set_sim_config(&self, sim: NetSimConfig) {
        self.nat.set_sim_config(sim);
    }

    pub fn push_rx_ethernet_frame(&self, frame: Vec<u8>) {
        self.nat.push_rx_raw(frame);
    }
}

pub struct VirtioNet {
    mac: [u8; 6],
    nat: Arc<NatEngine>,
    tx_captured: VecDeque<Vec<u8>>,
    queue_sizes: [u16; 2],
}

impl VirtioNet {
    pub fn new(mac: [u8; 6]) -> Self {
        Self::with_config(mac, NetSimConfig::internet_default(), None)
    }

    pub fn with_config(
        mac: [u8; 6],
        sim: NetSimConfig,
        wake_cb: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
        Self {
            mac,
            nat: Arc::new(NatEngine::new(mac, sim, wake_cb)),
            tx_captured: VecDeque::new(),
            queue_sizes: [256, 256],
        }
    }

    pub fn handle(&self) -> NetHandle {
        NetHandle {
            nat: Arc::clone(&self.nat),
        }
    }

    pub fn stats(&self) -> NetStats {
        self.nat.stats()
    }

    pub fn active_port_forwards(&self) -> Vec<PortForwardSpec> {
        self.nat.active_port_forwards()
    }

    pub fn push_rx_ethernet_frame(&mut self, frame: Vec<u8>) {
        self.nat.push_rx_raw(frame);
    }

    pub fn pop_tx_ethernet_frame(&mut self) -> Option<Vec<u8>> {
        self.tx_captured.pop_front()
    }

    fn pump_rx(&mut self, rx_queue: &mut VirtQueue, mem: &GuestMemory) -> bool {
        self.nat.poll_once();
        let mut used_any = false;
        while self.nat.has_rx_ready() {
            let Some(chain) = rx_queue.pop(mem) else {
                break;
            };
            let Some(frame) = self.nat.pop_rx_ready() else {
                break;
            };
            let mut pkt = Vec::with_capacity(VIRTIO_NET_HDR_LEN + frame.len());
            pkt.extend_from_slice(&[0u8; VIRTIO_NET_HDR_LEN]);
            pkt.extend_from_slice(&frame);
            let written = chain.write_all(mem, &pkt).unwrap_or(0);
            rx_queue.add_used(mem, chain.head_index, written);
            used_any = true;
        }
        used_any
    }
}

impl VirtioDevice for VirtioNet {
    fn device_id(&self) -> u32 {
        VIRTIO_ID_NET
    }

    fn restore_state(&mut self, _state: &DeviceState, _mem: &GuestMemory) {
        self.nat.reset_flows();
        self.tx_captured.clear();
    }

    fn features(&self) -> u64 {
        VIRTIO_NET_F_MAC | VIRTIO_NET_F_STATUS
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &self.queue_sizes
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        let mut cfg = [0u8; 16];
        cfg[0..6].copy_from_slice(&self.mac);
        cfg[6..8].copy_from_slice(&VIRTIO_NET_S_LINK_UP.to_le_bytes());
        let off = offset as usize;
        for (i, b) in data.iter_mut().enumerate() {
            *b = cfg.get(off + i).copied().unwrap_or(0);
        }
    }

    fn process_queue(&mut self, queue_idx: usize, queue: &mut VirtQueue, mem: &GuestMemory) -> bool {
        match queue_idx {
            0 => self.pump_rx(queue, mem),
            1 => {
                let mut used_any = false;
                while let Some(chain) = queue.pop(mem) {
                    if let Some(raw) = chain.read_all(mem) {
                        if raw.len() > VIRTIO_NET_HDR_LEN {
                            let eth = &raw[VIRTIO_NET_HDR_LEN..];
                            self.nat.handle_guest_tx(eth);
                            if self.tx_captured.len() < 256 {
                                self.tx_captured.push_back(eth.to_vec());
                            }
                        }
                    }
                    queue.add_used(mem, chain.head_index, 0);
                    used_any = true;
                }
                used_any
            }
            _ => false,
        }
    }

    fn poll_host_events(&mut self, queues: &mut [VirtQueue], mem: &GuestMemory) -> bool {
        if let Some(rx_q) = queues.get_mut(0) {
            self.pump_rx(rx_q, mem)
        } else {
            false
        }
    }
}
