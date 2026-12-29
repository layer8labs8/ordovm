//! Full 16550A Serial UART emulation (COM1 at `0x3F8`, GSI 4).

use crate::ioapic::IrqRouter;
use ordovm_mem::layout;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::io::Write;

const IER_RX_DATA: u8 = 1 << 0;
const IER_THRE: u8 = 1 << 1;

const IIR_NO_INT: u8 = 0x01;
const IIR_THRE: u8 = 0x02;
const IIR_RX_DATA: u8 = 0x04;
const IIR_FIFO_ENABLED: u8 = 0xC0;

const LCR_DLAB: u8 = 0x80;
const LSR_DATA_READY: u8 = 0x01;
const LSR_TX_EMPTY: u8 = 0x20;
const LSR_TX_IDLE: u8 = 0x40;

const MCR_LOOPBACK: u8 = 0x10;

/// Output kept for readers; a VM may print for weeks.
const TX_LOG_MAX: usize = 4 << 20;

/// Serializable snapshot of UART 16550A register state.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UartState {
    pub dll: u8,
    pub dlm: u8,
    pub ier: u8,
    pub lcr: u8,
    pub mcr: u8,
    pub scr: u8,
    pub thre_pending: bool,
    pub rx_fifo: VecDeque<u8>,
}

/// 16550A UART device.
pub struct Uart16550 {
    dll: u8,
    dlm: u8,
    ier: u8,
    lcr: u8,
    mcr: u8,
    scr: u8,
    thre_pending: bool,
    rx_fifo: VecDeque<u8>,
    tx_log: Vec<u8>,
    /// Bytes that were removed from the front of `tx_log`.
    tx_dropped: u64,
    echo_stdout: bool,
    irq_router: Option<IrqRouter>,
    gsi: u32,
}

impl Uart16550 {
    pub fn new(irq_router: Option<IrqRouter>, echo_stdout: bool) -> Self {
        Self {
            dll: 0x0C, // 9600 baud default
            dlm: 0x00,
            ier: 0x00,
            lcr: 0x03, // 8N1
            mcr: 0x00,
            scr: 0x00,
            thre_pending: false,
            rx_fifo: VecDeque::new(),
            tx_log: Vec::new(),
            tx_dropped: 0,
            echo_stdout,
            irq_router,
            gsi: layout::COM1_IRQ,
        }
    }

    pub fn snapshot(&self) -> UartState {
        UartState {
            dll: self.dll,
            dlm: self.dlm,
            ier: self.ier,
            lcr: self.lcr,
            mcr: self.mcr,
            scr: self.scr,
            thre_pending: self.thre_pending,
            rx_fifo: self.rx_fifo.clone(),
        }
    }

    pub fn restore(&mut self, state: &UartState) {
        self.dll = state.dll;
        self.dlm = state.dlm;
        self.ier = state.ier;
        self.lcr = state.lcr;
        self.mcr = state.mcr;
        self.scr = state.scr;
        self.thre_pending = state.thre_pending;
        self.rx_fifo = state.rx_fifo.clone();
    }

    /// Push input bytes from host into guest RX FIFO and raise COM1 IRQ if enabled.
    pub fn push_rx_bytes(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.rx_fifo.push_back(b);
        }
        if !self.rx_fifo.is_empty() && (self.ier & IER_RX_DATA) != 0 {
            self.trigger_irq();
        }
    }

    /// Return all bytes transmitted by guest on COM1 so far.
    pub fn tx_bytes(&self) -> &[u8] {
        &self.tx_log
    }

    /// Return transmitted guest console bytes decoded lossily as UTF-8.
    pub fn tx_string(&self) -> String {
        String::from_utf8_lossy(&self.tx_log).into_owned()
    }

    /// Output since `position`, which counts all bytes ever sent, or what is still kept of it.
    /// Moves `position` to the end.
    pub fn tx_since(&self, position: &mut u64) -> &[u8] {
        let start = position.saturating_sub(self.tx_dropped).min(self.tx_log.len() as u64) as usize;
        *position = self.tx_dropped + self.tx_log.len() as u64;
        &self.tx_log[start..]
    }

    /// Put `output`, from before the machine was suspended, in front of what it prints now.
    pub fn printed_before(&mut self, output: &[u8]) {
        self.tx_log.splice(..0, output.iter().copied());
    }

    pub fn clear_tx_log(&mut self) {
        self.tx_dropped += self.tx_log.len() as u64;
        self.tx_log.clear();
    }

    fn trigger_irq(&self) {
        if let Some(router) = &self.irq_router {
            router.raise_gsi(self.gsi);
        }
    }

    pub fn pio_read(&mut self, offset: u16) -> u8 {
        match offset {
            0 => {
                if (self.lcr & LCR_DLAB) != 0 {
                    self.dll
                } else {
                    self.rx_fifo.pop_front().unwrap_or(0)
                }
            }
            1 => {
                if (self.lcr & LCR_DLAB) != 0 {
                    self.dlm
                } else {
                    self.ier
                }
            }
            2 => {
                // IIR: prioritize RX data ready over THRE.
                if !self.rx_fifo.is_empty() && (self.ier & IER_RX_DATA) != 0 {
                    IIR_FIFO_ENABLED | IIR_RX_DATA
                } else if self.thre_pending && (self.ier & IER_THRE) != 0 {
                    self.thre_pending = false;
                    IIR_FIFO_ENABLED | IIR_THRE
                } else {
                    IIR_FIFO_ENABLED | IIR_NO_INT
                }
            }
            3 => self.lcr,
            4 => self.mcr,
            5 => {
                let mut lsr = LSR_TX_EMPTY | LSR_TX_IDLE;
                if !self.rx_fifo.is_empty() {
                    lsr |= LSR_DATA_READY;
                }
                lsr
            }
            6 => 0xB0, // MSR: DCD | DSR | CTS
            7 => self.scr,
            _ => 0,
        }
    }

    pub fn pio_write(&mut self, offset: u16, val: u8) {
        match offset {
            0 => {
                if (self.lcr & LCR_DLAB) != 0 {
                    self.dll = val;
                } else if (self.mcr & MCR_LOOPBACK) != 0 {
                    self.rx_fifo.push_back(val);
                    if (self.ier & IER_RX_DATA) != 0 {
                        self.trigger_irq();
                    }
                } else {
                    self.tx_log.push(val);
                    if self.tx_log.len() > TX_LOG_MAX {
                        self.tx_log.drain(..TX_LOG_MAX / 2);
                        self.tx_dropped += (TX_LOG_MAX / 2) as u64;
                    }
                    if self.echo_stdout {
                        let _ = std::io::stdout().write_all(&[val]);
                        let _ = std::io::stdout().flush();
                    }
                    self.thre_pending = true;
                    if (self.ier & IER_THRE) != 0 {
                        self.trigger_irq();
                    }
                }
            }
            1 => {
                if (self.lcr & LCR_DLAB) != 0 {
                    self.dlm = val;
                } else {
                    let prev_ier = self.ier;
                    self.ier = val & 0x0F;
                    if (self.ier & IER_THRE) != 0 && (prev_ier & IER_THRE) == 0 {
                        self.thre_pending = true;
                        self.trigger_irq();
                    }
                    if (self.ier & IER_RX_DATA) != 0 && !self.rx_fifo.is_empty() {
                        self.trigger_irq();
                    }
                }
            }
            2 => {
                // FCR: clear FIFOs on bits 1/2
                if (val & 0x02) != 0 {
                    self.rx_fifo.clear();
                }
            }
            3 => self.lcr = val,
            4 => self.mcr = val,
            7 => self.scr = val,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readers_follow_the_output_at_their_own_pace() {
        let mut uart = Uart16550::new(None, false);
        let mut position = 0;
        let send = |uart: &mut Uart16550, bytes: &[u8]| bytes.iter().for_each(|&b| uart.pio_write(0, b));
        send(&mut uart, b"login:");
        assert_eq!(uart.tx_since(&mut position), b"login:");
        assert_eq!(uart.tx_since(&mut position), b"");
        send(&mut uart, b" root");
        uart.clear_tx_log();
        send(&mut uart, b"#");
        assert_eq!(uart.tx_since(&mut position), b"#");
        // The oldest output goes when there is too much.
        send(&mut uart, &vec![b'x'; TX_LOG_MAX]);
        assert!(uart.tx_bytes().len() <= TX_LOG_MAX);
        assert_eq!(uart.tx_since(&mut 0).len(), uart.tx_bytes().len());
        assert_eq!(uart.tx_since(&mut position).len(), uart.tx_bytes().len());
        assert_eq!(uart.tx_since(&mut position), b"");
    }
}
