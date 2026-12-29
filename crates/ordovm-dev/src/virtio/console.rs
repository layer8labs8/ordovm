//! VirtIO-Console (`DeviceID = 3`) bidirectional Host <-> Guest RPC transport (`hvc0`).

use crate::virtio::mmio::VirtioDevice;
use crate::virtio::queue::VirtQueue;
use ordovm_mem::GuestMemory;
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

pub const VIRTIO_ID_CONSOLE: u32 = 3;

/// What is kept of what the guest says while nobody listens: more than the longest answer of the
/// agent. Not every system has one, and others print their messages there.
const MOST_UNHEARD: usize = 32 << 20;

const VIRTIO_CONSOLE_F_SIZE: u64 = 1 << 0;

/// Thread-safe handle shared with Host VMM / CI / AI engine to exchange raw or framed RPC
/// bytes with `ordovm-guestd` over VirtIO-Console (`hvc0`).
#[derive(Clone, Default)]
pub struct ConsoleChannel {
    /// Bytes waiting to be delivered from Host -> Guest (RX queue 0).
    host_to_guest: Arc<Mutex<VecDeque<u8>>>,
    /// Bytes received from Guest -> Host (TX queue 1).
    guest_to_host: Arc<Mutex<VecDeque<u8>>>,
    /// Signaled whenever the guest transmits bytes.
    guest_data_ready: Arc<Condvar>,
}

impl ConsoleChannel {
    pub fn new() -> Self {
        Self::default()
    }

    /// Append guest-transmitted bytes and wake any host waiter.
    fn push_from_guest(&self, bytes: &[u8]) {
        let mut unheard = self.guest_to_host.lock().unwrap();
        let room = MOST_UNHEARD.saturating_sub(unheard.len());
        unheard.extend(&bytes[..bytes.len().min(room)]);
        drop(unheard);
        self.guest_data_ready.notify_all();
    }

    /// Block until the guest has transmitted bytes or `timeout` elapses.
    ///
    /// Event driven, so a reply is picked up immediately instead of after the next
    /// polling tick (Windows sleep granularity is ~15.6 ms).
    pub fn wait_for_guest_data(&self, timeout: Duration) -> bool {
        let q = self.guest_to_host.lock().unwrap();
        if !q.is_empty() {
            return true;
        }
        let (q, _) = self
            .guest_data_ready
            .wait_timeout_while(q, timeout, |q| q.is_empty())
            .unwrap();
        !q.is_empty()
    }

    /// Queue bytes to be sent to the guest over VirtIO-Console RX queue 0.
    pub fn send_to_guest(&self, data: &[u8]) {
        let mut q = self.host_to_guest.lock().unwrap();
        q.extend(data);
    }

    /// Drain all currently available bytes transmitted by the guest.
    pub fn drain_from_guest(&self) -> Vec<u8> {
        let mut q = self.guest_to_host.lock().unwrap();
        q.drain(..).collect()
    }

    /// Read up to `max` bytes received from the guest.
    pub fn read_from_guest(&self, out: &mut [u8]) -> usize {
        let mut q = self.guest_to_host.lock().unwrap();
        let n = out.len().min(q.len());
        for slot in out.iter_mut().take(n) {
            *slot = q.pop_front().unwrap();
        }
        n
    }

    pub fn guest_tx_available(&self) -> usize {
        self.guest_to_host.lock().unwrap().len()
    }

    pub fn clear(&self) {
        self.host_to_guest.lock().unwrap().clear();
        self.guest_to_host.lock().unwrap().clear();
    }
}

/// VirtIO Console device (`receiveq = 0`, `transmitq = 1`).
pub struct VirtioConsole {
    channel: ConsoleChannel,
    cols: u16,
    rows: u16,
    queue_sizes: [u16; 2],
}

impl VirtioConsole {
    pub fn new(channel: ConsoleChannel) -> Self {
        Self {
            channel,
            cols: 120,
            rows: 40,
            queue_sizes: [64, 64],
        }
    }

    pub fn channel(&self) -> ConsoleChannel {
        self.channel.clone()
    }

    fn pump_rx(&mut self, rx_queue: &mut VirtQueue, mem: &GuestMemory) -> bool {
        let mut used_any = false;
        loop {
            let pending = self.channel.host_to_guest.lock().unwrap().len();
            if pending == 0 {
                break;
            }
            let Some(chain) = rx_queue.pop(mem) else {
                break;
            };
            let mut h2g = self.channel.host_to_guest.lock().unwrap();
            let mut total_written = 0u32;
            for d in &chain.descriptors {
                if d.is_write_only() && !h2g.is_empty() {
                    let take = (d.len as usize).min(h2g.len());
                    let chunk: Vec<u8> = h2g.drain(..take).collect();
                    if mem.write_slice(d.addr, &chunk).is_ok() {
                        total_written += take as u32;
                    }
                }
            }
            drop(h2g);
            rx_queue.add_used(mem, chain.head_index, total_written);
            used_any = true;
        }
        used_any
    }
}

impl VirtioDevice for VirtioConsole {
    fn device_id(&self) -> u32 {
        VIRTIO_ID_CONSOLE
    }

    fn features(&self) -> u64 {
        VIRTIO_CONSOLE_F_SIZE
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &self.queue_sizes
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        let mut cfg = [0u8; 16];
        cfg[0..2].copy_from_slice(&self.cols.to_le_bytes());
        cfg[2..4].copy_from_slice(&self.rows.to_le_bytes());
        cfg[4..8].copy_from_slice(&1u32.to_le_bytes()); // max_nr_ports = 1
        let off = offset as usize;
        for (i, b) in data.iter_mut().enumerate() {
            *b = cfg.get(off + i).copied().unwrap_or(0);
        }
    }

    fn process_queue(&mut self, queue_idx: usize, queue: &mut VirtQueue, mem: &GuestMemory) -> bool {
        match queue_idx {
            // Queue 0: receiveq (driver posted buffers for Host -> Guest data)
            0 => self.pump_rx(queue, mem),
            // Queue 1: transmitq (Guest -> Host data)
            1 => {
                let mut used_any = false;
                while let Some(chain) = queue.pop(mem) {
                    if let Some(bytes) = chain.read_all(mem) {
                        if !bytes.is_empty() {
                            self.channel.push_from_guest(&bytes);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_guest_that_nobody_listens_to_is_not_kept_whole() {
        let channel = ConsoleChannel::new();
        let piece = vec![7; 1 << 20];
        (0..40).for_each(|_| channel.push_from_guest(&piece));
        assert_eq!(channel.guest_tx_available(), MOST_UNHEARD);
        // Whoever listens hears what comes from now on.
        assert_eq!(channel.drain_from_guest().len(), MOST_UNHEARD);
        channel.push_from_guest(b"PONG");
        assert_eq!(channel.drain_from_guest(), b"PONG");
    }
}
