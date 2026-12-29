//! Minimal MC146818 CMOS/RTC (`0x70`/`0x71`) and reset/poweroff ports (`0x64`, `0xCF9`, `0xF4`).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Minimal CMOS RTC returning host UTC time in BCD so Linux `rtc_cmos` initializes cleanly.
pub struct CmosRtc {
    index: u8,
    reg_a: u8,
    reg_b: u8,
    nvram: [u8; 128],
}

impl Default for CmosRtc {
    fn default() -> Self {
        Self {
            index: 0,
            reg_a: 0x26, // 32.768 kHz timebase, UIP=0
            reg_b: 0x02, // 24-hour mode, BCD
            nvram: [0u8; 128],
        }
    }
}

fn to_bcd(v: u32) -> u8 {
    (((v / 10) % 10) << 4 | (v % 10)) as u8
}

/// Pure-Rust Howard Hinnant civil-from-days UTC breakdown (zero external dependencies).
fn utc_ymdhms() -> (u32, u32, u32, u32, u32, u32, u32) {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let sec = (secs % 60) as u32;
    let min = ((secs / 60) % 60) as u32;
    let hour = ((secs / 3600) % 24) as u32;
    let days = (secs / 86_400) as i64;
    let weekday = ((days + 4).rem_euclid(7) + 1) as u32; // 1 = Sunday .. 7 = Saturday

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u32;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = (y + if month <= 2 { 1 } else { 0 }) as u32;
    (year, month, day, weekday, hour, min, sec)
}

impl CmosRtc {
    pub fn write_index(&mut self, val: u8) {
        self.index = val & 0x7F;
    }

    pub fn write_data(&mut self, val: u8) {
        match self.index {
            0x0A => self.reg_a = val & 0x7F, // UIP bit 7 is read-only
            0x0B => self.reg_b = val,
            idx if (idx as usize) < self.nvram.len() => self.nvram[idx as usize] = val,
            _ => {}
        }
    }

    pub fn read_data(&self) -> u8 {
        let (year, month, day, weekday, hour, min, sec) = utc_ymdhms();
        match self.index {
            0x00 => to_bcd(sec),
            0x02 => to_bcd(min),
            0x04 => to_bcd(hour),
            0x06 => to_bcd(weekday),
            0x07 => to_bcd(day),
            0x08 => to_bcd(month),
            0x09 => to_bcd(year % 100),
            0x0A => self.reg_a & 0x7F,
            0x0B => self.reg_b,
            0x0C => 0x00,
            0x0D => 0x80, // Valid RAM and time
            0x32 => to_bcd(year / 100),
            idx if (idx as usize) < self.nvram.len() => self.nvram[idx as usize],
            _ => 0x00,
        }
    }
}

/// Notices that the guest switched itself off, or asked for a restart.
#[derive(Clone, Default)]
pub struct ResetSignal {
    pub shutdown: Arc<AtomicBool>,
    restart: Arc<AtomicBool>,
}

impl ResetSignal {
    pub fn trigger(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
    }

    /// The guest is done, and wants to start again.
    pub fn trigger_restart(&self) {
        self.restart.store(true, Ordering::SeqCst);
        self.trigger();
    }

    pub fn wants_restart(&self) -> bool {
        self.restart.load(Ordering::SeqCst)
    }

    pub fn is_triggered(&self) -> bool {
        self.shutdown.load(Ordering::SeqCst)
    }

    pub fn clear(&self) {
        self.shutdown.store(false, Ordering::SeqCst);
        self.restart.store(false, Ordering::SeqCst);
    }
}
