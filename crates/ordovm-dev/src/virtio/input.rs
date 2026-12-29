//! VirtIO-Input (`DeviceID = 18`): a touchscreen with keys for Android, or a mouse with a keyboard
//! for a Linux desktop. Whatever is put into an [`InputInjector`] arrives in the guest at once.

use crate::virtio::gpu::DisplayHandle;
use crate::virtio::mmio::{DeviceState, VirtioDevice};
use crate::virtio::queue::VirtQueue;
use ordovm_mem::GuestMemory;
use std::collections::{BTreeSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

pub const VIRTIO_ID_INPUT: u32 = 18;

// VirtIO Input config select constants (VirtIO Spec 1.2 Section 5.8.4)
const VIRTIO_INPUT_CFG_UNSET: u8 = 0x00;
const VIRTIO_INPUT_CFG_ID_NAME: u8 = 0x01;
const VIRTIO_INPUT_CFG_ID_SERIAL: u8 = 0x02;
const VIRTIO_INPUT_CFG_ID_DEVIDS: u8 = 0x03;
const VIRTIO_INPUT_CFG_PROP_BITS: u8 = 0x10;
const VIRTIO_INPUT_CFG_EV_BITS: u8 = 0x11;
const VIRTIO_INPUT_CFG_ABS_INFO: u8 = 0x12;

// Linux evdev event types & codes
pub const EV_SYN: u16 = 0x00;
pub const EV_KEY: u16 = 0x01;
pub const EV_REL: u16 = 0x02;
pub const EV_ABS: u16 = 0x03;

pub const SYN_REPORT: u16 = 0x00;
pub const BTN_TOUCH: u16 = 0x14A;
pub const BTN_LEFT: u16 = 0x110;
pub const BTN_RIGHT: u16 = 0x111;
pub const BTN_MIDDLE: u16 = 0x112;
pub const BTN_SIDE: u16 = 0x113;
pub const BTN_EXTRA: u16 = 0x114;
pub const REL_HWHEEL: u16 = 0x06;
pub const REL_WHEEL: u16 = 0x08;
pub const KEY_LEFTSHIFT: u16 = 42;
pub const KEY_BACK: u16 = 158;
pub const KEY_HOMEPAGE: u16 = 172;
pub const KEY_APPSELECT: u16 = 580;
pub const ABS_X: u16 = 0x00;
pub const ABS_Y: u16 = 0x01;
pub const ABS_MT_SLOT: u16 = 0x2F;
pub const ABS_MT_TRACKING_ID: u16 = 0x39;
pub const ABS_MT_POSITION_X: u16 = 0x35;
pub const ABS_MT_POSITION_Y: u16 = 0x36;

/// The mouse says where it is in parts of the screen, so that it stays right when the guest changes
/// the size of its screen.
const POINTER_RANGE: u32 = 0x7FFF;
/// The keys of a keyboard: all codes below the buttons.
const KEYBOARD_BYTES: usize = 32;

/// Standard 8-byte `virtio_input_event` wire struct.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputEvent {
    pub ev_type: u16,
    pub code: u16,
    pub value: u32,
}

impl InputEvent {
    pub fn to_bytes(self) -> [u8; 8] {
        let mut out = [0u8; 8];
        out[0..2].copy_from_slice(&self.ev_type.to_le_bytes());
        out[2..4].copy_from_slice(&self.code.to_le_bytes());
        out[4..8].copy_from_slice(&self.value.to_le_bytes());
        out
    }
}

/// Thread-safe handle allowing live GUI and Stage 2 AI agents to inject real-time touch,
/// drag, and key events directly into the guest `virtio-input` touchscreen (< 1 ms latency).
#[derive(Clone)]
pub struct InputInjector {
    events: Arc<Mutex<VecDeque<InputEvent>>>,
    width: u32,
    height: u32,
    touch_active: Arc<AtomicBool>,
    next_tracking_id: Arc<AtomicU32>,
    /// A mouse on this screen instead of a touchscreen.
    pointer_on: Option<DisplayHandle>,
    /// Keys and buttons that are down.
    held: Arc<Mutex<BTreeSet<u16>>>,
}

impl InputInjector {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            events: Arc::new(Mutex::new(VecDeque::new())),
            width,
            height,
            touch_active: Arc::new(AtomicBool::new(false)),
            next_tracking_id: Arc::new(AtomicU32::new(1)),
            pointer_on: None,
            held: Arc::default(),
        }
    }

    /// A mouse and a keyboard. Touches become movements with the left button.
    pub fn mouse_and_keyboard(screen: DisplayHandle) -> Self {
        let (width, height) = screen.dimensions();
        Self { pointer_on: Some(screen), ..Self::new(width, height) }
    }

    pub fn is_mouse(&self) -> bool {
        self.pointer_on.is_some()
    }

    fn send(&self, events: &[(u16, u16, u32)]) {
        let mut q = self.events.lock().unwrap();
        q.extend(events.iter().map(|&(ev_type, code, value)| InputEvent { ev_type, code, value }));
        q.push_back(InputEvent { ev_type: EV_SYN, code: SYN_REPORT, value: 0 });
    }

    fn position(&self, x: i32, y: i32) -> [(u16, u16, u32); 2] {
        let (width, height) = self.pointer_on.as_ref().map_or((self.width, self.height), DisplayHandle::dimensions);
        let part = |v: i32, size: u32| {
            let last = u64::from(size.max(2) - 1);
            let v = (v.max(0) as u64).min(last);
            // The middle of the pixel, so that the guest does not round to the one before.
            ((v * 2 + 1) * u64::from(POINTER_RANGE) / (last * 2 + 2)) as u32
        };
        [(EV_ABS, ABS_X, part(x, width)), (EV_ABS, ABS_Y, part(y, height))]
    }

    /// Move the mouse to a pixel of the screen.
    pub fn pointer_move(&self, x: i32, y: i32) {
        if !self.is_mouse() {
            return;
        }
        // A guest that is busy for a moment needs only the newest position.
        let mut q = self.events.lock().unwrap();
        let n = q.len();
        let waiting = n >= 6
            && [n - 6, n - 3].iter().all(|&i| {
                q[i].ev_type == EV_ABS && q[i + 1].ev_type == EV_ABS && q[i + 2].ev_type == EV_SYN
            });
        if waiting {
            q.truncate(n - 3);
        }
        drop(q);
        self.send(&self.position(x, y));
    }

    /// A position that the guest must not miss.
    fn pointer_step(&self, x: i32, y: i32) {
        self.send(&self.position(x, y));
    }

    /// Press or release a key or a mouse button. Repeating is up to the guest.
    pub fn key(&self, code: u16, down: bool) {
        let known = (code as usize) < KEYBOARD_BYTES * 8 || (BTN_LEFT..=BTN_EXTRA).contains(&code);
        let mut held = self.held.lock().unwrap();
        if known && code != 0 && if down { held.insert(code) } else { held.remove(&code) } {
            self.send(&[(EV_KEY, code, u32::from(down))]);
        }
    }

    /// Turn the wheel: up and to the right are positive.
    pub fn wheel(&self, right: i32, up: i32) {
        let turns = [(REL_HWHEEL, right), (REL_WHEEL, up)];
        let turns: Vec<_> = turns.iter().filter(|t| t.1 != 0).map(|t| (EV_REL, t.0, t.1 as u32)).collect();
        if self.is_mouse() && !turns.is_empty() {
            self.send(&turns);
        }
    }

    /// Let go of everything, for when nobody is there any more who could.
    pub fn release_all(&self) {
        self.touch_up();
        let held: Vec<u16> = self.held.lock().unwrap().iter().copied().collect();
        held.into_iter().for_each(|code| self.key(code, false));
    }

    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn is_touch_active(&self) -> bool {
        self.touch_active.load(Ordering::Acquire)
    }

    pub fn push(&self, ev: InputEvent) {
        self.events.lock().unwrap().push_back(ev);
    }

    fn alloc_tracking_id(&self) -> u32 {
        let id = self.next_tracking_id.fetch_add(1, Ordering::Relaxed);
        (id % 65530) + 1
    }

    /// Press a finger down at device pixel `(x, y)` in real time.
    pub fn touch_down(&self, x: i32, y: i32) {
        if self.is_mouse() {
            self.touch_active.store(true, Ordering::Release);
            self.pointer_move(x, y);
            return self.key(BTN_LEFT, true);
        }
        let cx = x.clamp(0, self.width as i32) as u32;
        let cy = y.clamp(0, self.height as i32) as u32;
        let tid = self.alloc_tracking_id();
        self.touch_active.store(true, Ordering::Release);
        let mut q = self.events.lock().unwrap();
        q.push_back(InputEvent { ev_type: EV_ABS, code: ABS_MT_SLOT, value: 0 });
        q.push_back(InputEvent { ev_type: EV_ABS, code: ABS_MT_TRACKING_ID, value: tid });
        q.push_back(InputEvent { ev_type: EV_ABS, code: ABS_MT_POSITION_X, value: cx });
        q.push_back(InputEvent { ev_type: EV_ABS, code: ABS_MT_POSITION_Y, value: cy });
        q.push_back(InputEvent { ev_type: EV_ABS, code: ABS_X, value: cx });
        q.push_back(InputEvent { ev_type: EV_ABS, code: ABS_Y, value: cy });
        q.push_back(InputEvent { ev_type: EV_KEY, code: BTN_TOUCH, value: 1 });
        q.push_back(InputEvent { ev_type: EV_SYN, code: SYN_REPORT, value: 0 });
    }

    /// Move an already-pressed finger to `(x, y)` in real time (smooth live drag/scroll).
    pub fn touch_move(&self, x: i32, y: i32) {
        if !self.touch_active.load(Ordering::Acquire) {
            return;
        }
        if self.is_mouse() {
            return self.pointer_move(x, y);
        }
        let cx = x.clamp(0, self.width as i32) as u32;
        let cy = y.clamp(0, self.height as i32) as u32;
        let mut q = self.events.lock().unwrap();
        // Avoid unbounded buildup if the guest is briefly busy.
        if q.len() > 256 {
            return;
        }
        q.push_back(InputEvent { ev_type: EV_ABS, code: ABS_MT_POSITION_X, value: cx });
        q.push_back(InputEvent { ev_type: EV_ABS, code: ABS_MT_POSITION_Y, value: cy });
        q.push_back(InputEvent { ev_type: EV_ABS, code: ABS_X, value: cx });
        q.push_back(InputEvent { ev_type: EV_ABS, code: ABS_Y, value: cy });
        q.push_back(InputEvent { ev_type: EV_SYN, code: SYN_REPORT, value: 0 });
    }

    /// Lift the currently pressed finger off the touchscreen.
    pub fn touch_up(&self) {
        if !self.touch_active.swap(false, Ordering::AcqRel) {
            return;
        }
        if self.is_mouse() {
            return self.key(BTN_LEFT, false);
        }
        let mut q = self.events.lock().unwrap();
        q.push_back(InputEvent { ev_type: EV_ABS, code: ABS_MT_TRACKING_ID, value: u32::MAX });
        q.push_back(InputEvent { ev_type: EV_KEY, code: BTN_TOUCH, value: 0 });
        q.push_back(InputEvent { ev_type: EV_SYN, code: SYN_REPORT, value: 0 });
    }

    /// Inject a clean touch tap (down + sync + up + sync) at `(x, y)`.
    pub fn inject_tap(&self, x: i32, y: i32) {
        self.touch_down(x, y);
        self.touch_up();
    }

    /// Inject an interpolated multi-step swipe gesture from `(x1, y1)` to `(x2, y2)`.
    pub fn inject_swipe(&self, x1: i32, y1: i32, x2: i32, y2: i32, steps: u32) {
        let steps = steps.clamp(2, 32);
        if self.is_mouse() {
            self.touch_down(x1, y1);
            for i in 1..=steps as i32 {
                let at = |a: i32, b: i32| a + (b - a) * i / steps as i32;
                self.pointer_step(at(x1, x2), at(y1, y2));
            }
            return self.touch_up();
        }
        let tid = self.alloc_tracking_id();
        self.touch_active.store(false, Ordering::Release);
        let mut q = self.events.lock().unwrap();
        q.push_back(InputEvent { ev_type: EV_ABS, code: ABS_MT_SLOT, value: 0 });
        q.push_back(InputEvent { ev_type: EV_ABS, code: ABS_MT_TRACKING_ID, value: tid });
        q.push_back(InputEvent { ev_type: EV_KEY, code: BTN_TOUCH, value: 1 });
        for i in 0..=steps {
            let x = (x1 + ((x2 - x1) * i as i32) / steps as i32).clamp(0, self.width as i32) as u32;
            let y = (y1 + ((y2 - y1) * i as i32) / steps as i32).clamp(0, self.height as i32) as u32;
            q.push_back(InputEvent { ev_type: EV_ABS, code: ABS_MT_POSITION_X, value: x });
            q.push_back(InputEvent { ev_type: EV_ABS, code: ABS_MT_POSITION_Y, value: y });
            q.push_back(InputEvent { ev_type: EV_ABS, code: ABS_X, value: x });
            q.push_back(InputEvent { ev_type: EV_ABS, code: ABS_Y, value: y });
            q.push_back(InputEvent { ev_type: EV_SYN, code: SYN_REPORT, value: 0 });
        }
        q.push_back(InputEvent { ev_type: EV_ABS, code: ABS_MT_TRACKING_ID, value: u32::MAX });
        q.push_back(InputEvent { ev_type: EV_KEY, code: BTN_TOUCH, value: 0 });
        q.push_back(InputEvent { ev_type: EV_SYN, code: SYN_REPORT, value: 0 });
    }

    /// Inject a key press + release using Linux `evdev` keycode.
    pub fn inject_key(&self, evdev_code: u16) {
        let mut q = self.events.lock().unwrap();
        q.push_back(InputEvent { ev_type: EV_KEY, code: evdev_code, value: 1 });
        q.push_back(InputEvent { ev_type: EV_SYN, code: SYN_REPORT, value: 0 });
        q.push_back(InputEvent { ev_type: EV_KEY, code: evdev_code, value: 0 });
        q.push_back(InputEvent { ev_type: EV_SYN, code: SYN_REPORT, value: 0 });
    }

    pub fn pending_count(&self) -> usize {
        self.events.lock().unwrap().len()
    }

    /// Drop all queued, not yet delivered events.
    pub fn clear(&self) {
        self.touch_active.store(false, Ordering::Release);
        self.held.lock().unwrap().clear();
        self.events.lock().unwrap().clear();
    }
}

pub struct VirtioInput {
    injector: InputInjector,
    select: u8,
    subsel: u8,
    queue_sizes: [u16; 2],
}

impl VirtioInput {
    pub fn new(injector: InputInjector) -> Self {
        Self {
            injector,
            select: 0,
            subsel: 0,
            queue_sizes: [128, 16],
        }
    }

    pub fn injector(&self) -> InputInjector {
        self.injector.clone()
    }

    fn build_config_payload(&self) -> (u8, [u8; 128]) {
        let mut buf = [0u8; 128];
        match self.select {
            VIRTIO_INPUT_CFG_ID_NAME => {
                let s: &[u8] = match self.injector.is_mouse() {
                    true => b"OrdoVM Mouse and Keyboard",
                    false => b"OrdoVM Virtual Touchscreen",
                };
                buf[..s.len()].copy_from_slice(s);
                (s.len() as u8, buf)
            }
            VIRTIO_INPUT_CFG_ID_SERIAL => {
                let s = b"ORDOVM-INPUT-0";
                buf[..s.len()].copy_from_slice(s);
                (s.len() as u8, buf)
            }
            VIRTIO_INPUT_CFG_ID_DEVIDS => {
                // bustype=0x06 (BUS_VIRTUAL), vendor=0x1AF4, product=0x0012, version=1
                buf[0..2].copy_from_slice(&0x0006u16.to_le_bytes());
                buf[2..4].copy_from_slice(&0x1AF4u16.to_le_bytes());
                buf[4..6].copy_from_slice(&0x0012u16.to_le_bytes());
                buf[6..8].copy_from_slice(&0x0001u16.to_le_bytes());
                (8, buf)
            }
            VIRTIO_INPUT_CFG_EV_BITS | VIRTIO_INPUT_CFG_PROP_BITS | VIRTIO_INPUT_CFG_ABS_INFO
                if self.injector.is_mouse() =>
            {
                (self.mouse_config(&mut buf), buf)
            }
            VIRTIO_INPUT_CFG_PROP_BITS => {
                // INPUT_PROP_DIRECT (bit 1) -> touchscreen
                buf[0] = 1 << 1;
                (1, buf)
            }
            VIRTIO_INPUT_CFG_EV_BITS => match self.subsel {
                0x01 => {
                    // EV_KEY: standard keyboard codes (0..127) + Android navigation keys + BTN_TOUCH
                    for b in &mut buf[..16] {
                        *b = 0xFF;
                    }
                    let mut max_byte = 15usize;
                    for code in [KEY_BACK, KEY_HOMEPAGE, BTN_TOUCH, KEY_APPSELECT] {
                        let byte = (code / 8) as usize;
                        if byte < buf.len() {
                            buf[byte] |= 1 << (code % 8);
                            max_byte = max_byte.max(byte);
                        }
                    }
                    ((max_byte + 1) as u8, buf)
                }
                0x03 => {
                    // EV_ABS: ABS_X, ABS_Y, ABS_MT_SLOT, ABS_MT_POSITION_X/Y, ABS_MT_TRACKING_ID
                    for code in [
                        ABS_X,
                        ABS_Y,
                        ABS_MT_SLOT,
                        ABS_MT_POSITION_X,
                        ABS_MT_POSITION_Y,
                        ABS_MT_TRACKING_ID,
                    ] {
                        buf[(code / 8) as usize] |= 1 << (code % 8);
                    }
                    (8, buf)
                }
                _ => (0, buf),
            },
            VIRTIO_INPUT_CFG_ABS_INFO => {
                let max_val = match self.subsel as u16 {
                    ABS_X | ABS_MT_POSITION_X => self.injector.width,
                    ABS_Y | ABS_MT_POSITION_Y => self.injector.height,
                    ABS_MT_SLOT => 10,
                    ABS_MT_TRACKING_ID => 65535,
                    _ => return (0, buf),
                };
                // virtio_input_absinfo: min(u32), max(u32), fuzz(u32), flat(u32), res(u32)
                buf[4..8].copy_from_slice(&max_val.to_le_bytes());
                (20, buf)
            }
            VIRTIO_INPUT_CFG_UNSET | _ => (0, buf),
        }
    }

    /// What a mouse with a keyboard can do; returns the size of the answer.
    fn mouse_config(&self, buf: &mut [u8; 128]) -> u8 {
        let mut offer = |codes: &[u16]| {
            codes.iter().for_each(|code| buf[(code / 8) as usize] |= 1 << (code % 8));
            codes.iter().max().map_or(0, |last| last / 8 + 1) as u8
        };
        match (self.select, u16::from(self.subsel)) {
            (VIRTIO_INPUT_CFG_EV_BITS, EV_KEY) => {
                let size = offer(&[BTN_LEFT, BTN_RIGHT, BTN_MIDDLE, BTN_SIDE, BTN_EXTRA]);
                buf[..KEYBOARD_BYTES].fill(0xFF);
                buf[0] &= !1; // There is no key 0.
                size
            }
            (VIRTIO_INPUT_CFG_EV_BITS, EV_REL) => offer(&[REL_HWHEEL, REL_WHEEL]),
            (VIRTIO_INPUT_CFG_EV_BITS, EV_ABS) => offer(&[ABS_X, ABS_Y]),
            (VIRTIO_INPUT_CFG_ABS_INFO, ABS_X | ABS_Y) => {
                buf[4..8].copy_from_slice(&POINTER_RANGE.to_le_bytes());
                20
            }
            _ => 0,
        }
    }

    fn pump_events(&mut self, eventq: &mut VirtQueue, mem: &GuestMemory) -> bool {
        let mut used_any = false;
        loop {
            let next_ev = self.injector.events.lock().unwrap().front().copied();
            let Some(ev) = next_ev else { break };
            let Some(chain) = eventq.pop(mem) else { break };
            let bytes = ev.to_bytes();
            let written = chain.write_all(mem, &bytes).unwrap_or(0);
            eventq.add_used(mem, chain.head_index, written);
            self.injector.events.lock().unwrap().pop_front();
            used_any = true;
        }
        used_any
    }
}

impl VirtioDevice for VirtioInput {
    fn device_id(&self) -> u32 {
        VIRTIO_ID_INPUT
    }

    fn restore_state(&mut self, _state: &DeviceState, _mem: &GuestMemory) {
        // Events queued after the snapshot belong to a timeline the guest no longer has.
        self.injector.clear();
    }

    fn features(&self) -> u64 {
        0
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &self.queue_sizes
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        let (size, payload) = self.build_config_payload();
        let mut cfg = [0u8; 136];
        cfg[0] = self.select;
        cfg[1] = self.subsel;
        cfg[2] = size;
        cfg[8..136].copy_from_slice(&payload);
        let off = offset as usize;
        for (i, b) in data.iter_mut().enumerate() {
            *b = cfg.get(off + i).copied().unwrap_or(0);
        }
    }

    fn write_config(&mut self, offset: u64, data: &[u8]) {
        for (i, &b) in data.iter().enumerate() {
            match offset + i as u64 {
                0 => self.select = b,
                1 => self.subsel = b,
                _ => {}
            }
        }
    }

    fn process_queue(&mut self, queue_idx: usize, queue: &mut VirtQueue, mem: &GuestMemory) -> bool {
        match queue_idx {
            0 => self.pump_events(queue, mem),
            1 => {
                // Status queue (LEDs etc.) — consume cleanly
                let mut used = false;
                while let Some(chain) = queue.pop(mem) {
                    queue.add_used(mem, chain.head_index, 0);
                    used = true;
                }
                used
            }
            _ => false,
        }
    }

    fn poll_host_events(&mut self, queues: &mut [VirtQueue], mem: &GuestMemory) -> bool {
        if let Some(eq) = queues.get_mut(0) {
            self.pump_events(eq, mem)
        } else {
            false
        }
    }
}

/// The key of an American keyboard that writes `c`, and whether Shift is held.
pub fn key_of(c: char) -> Option<(u16, bool)> {
    // The rows of the keyboard, with the code of their first key.
    let rows = [
        (2, "1234567890-=", "!@#$%^&*()_+"),
        (16, "qwertyuiop[]", "QWERTYUIOP{}"),
        (30, "asdfghjkl;'`", "ASDFGHJKL:\"~"),
        (43, "\\zxcvbnm,./", "|ZXCVBNM<>?"),
        (57, " ", ""),
        (28, "\n", ""),
        (15, "\t", ""),
    ];
    rows.iter().find_map(|(first, plain, shifted)| {
        let at = |row: &str| row.chars().position(|k| k == c).map(|n| first + n as u16);
        at(plain).map(|code| (code, false)).or_else(|| at(shifted).map(|code| (code, true)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sent(inj: &InputInjector) -> Vec<(u16, u16, u32)> {
        let events: Vec<_> = inj.events.lock().unwrap().drain(..).map(|e| (e.ev_type, e.code, e.value)).collect();
        assert_eq!(events.last().map_or(EV_SYN, |e| e.0), EV_SYN);
        events.into_iter().filter(|e| e.0 != EV_SYN).collect()
    }

    #[test]
    fn a_mouse_follows_the_size_of_the_screen() {
        let screen = DisplayHandle::new(1280, 800);
        let inj = InputInjector::mouse_and_keyboard(screen.clone());
        // As the guest turns it back into pixels.
        let pixel = |part: u32, size: u32| u64::from(part) * u64::from(size) / u64::from(POINTER_RANGE + 1);
        for (width, height) in [(1280, 800), (1920, 1080), (1366, 768)] {
            screen.set_rgba_frame(width, height, Vec::new());
            for x in 0..width {
                inj.pointer_move(x as i32, 5);
                let events = sent(&inj);
                assert_eq!((pixel(events[0].2, width), pixel(events[1].2, height)), (u64::from(x), 5));
            }
        }
        inj.pointer_move(-5, i32::MAX);
        assert!(sent(&inj).iter().all(|e| e.2 <= POINTER_RANGE));
        // Movements that nobody has fetched are replaced, but none around a click is lost.
        (0..100).for_each(|i| inj.pointer_move(i, i));
        inj.touch_down(7, 7);
        (0..100).for_each(|i| inj.touch_move(i, i));
        inj.touch_up();
        let clicks: Vec<_> = sent(&inj).into_iter().map(|e| (e.0, e.1)).collect();
        let moves = |n| [(EV_ABS, ABS_X), (EV_ABS, ABS_Y)].repeat(n);
        assert_eq!(clicks, [moves(2), vec![(EV_KEY, BTN_LEFT)], moves(2), vec![(EV_KEY, BTN_LEFT)]].concat());
    }

    #[test]
    fn nothing_stays_pressed() {
        let inj = InputInjector::mouse_and_keyboard(DisplayHandle::new(1280, 800));
        inj.key(29, true);
        inj.key(29, true); // Repeating is up to the guest.
        inj.key(30, false); // Was never down.
        inj.key(BTN_RIGHT, true);
        inj.key(580, true); // Does not exist here.
        inj.wheel(0, -2);
        inj.wheel(0, 0);
        inj.release_all();
        inj.release_all();
        let up = [(EV_KEY, 29, 0), (EV_KEY, BTN_RIGHT, 0)];
        let down = [(EV_KEY, 29, 1), (EV_KEY, BTN_RIGHT, 1), (EV_REL, REL_WHEEL, -2i32 as u32)];
        assert_eq!(sent(&inj), [&down[..], &up[..]].concat());

        let mut dev = VirtioInput::new(inj);
        let mut bits = |event: u16| {
            dev.write_config(0, &[VIRTIO_INPUT_CFG_EV_BITS, event as u8]);
            let mut cfg = [0u8; 136];
            dev.read_config(0, &mut cfg);
            (0..cfg[2] as u16 * 8).filter(|b| cfg[8 + *b as usize / 8] & (1 << (b % 8)) != 0).collect::<Vec<_>>()
        };
        assert_eq!(bits(EV_ABS), [ABS_X, ABS_Y]);
        assert_eq!(bits(EV_REL), [REL_HWHEEL, REL_WHEEL]);
        let keys = bits(EV_KEY);
        assert!(keys.contains(&BTN_LEFT) && keys.contains(&1) && !keys.contains(&0) && !keys.contains(&BTN_TOUCH));
    }

    #[test]
    fn live_touch_down_move_up_and_nav_key_bits_work() {
        let inj = InputInjector::new(720, 1280);
        assert!(!inj.is_touch_active());
        inj.touch_down(100, 200);
        assert!(inj.is_touch_active());
        assert_eq!(inj.pending_count(), 8);
        inj.touch_move(150, 400);
        assert_eq!(inj.pending_count(), 13);
        inj.touch_up();
        assert!(!inj.is_touch_active());
        assert_eq!(inj.pending_count(), 16);
        // Second touch_up is a clean no-op
        inj.touch_up();
        assert_eq!(inj.pending_count(), 16);

        // Verify EV_KEY config exposes KEY_BACK (158), KEY_HOMEPAGE (172), BTN_TOUCH (330), KEY_APPSELECT (580)
        let mut dev = VirtioInput::new(inj);
        dev.write_config(0, &[VIRTIO_INPUT_CFG_EV_BITS, 0x01]);
        let mut cfg = [0u8; 136];
        dev.read_config(0, &mut cfg);
        let size = cfg[2] as usize;
        assert!(size >= (KEY_APPSELECT / 8) as usize + 1);
        for code in [KEY_BACK, KEY_HOMEPAGE, BTN_TOUCH, KEY_APPSELECT] {
            let b = cfg[8 + (code / 8) as usize];
            assert_ne!(b & (1 << (code % 8)), 0, "missing evdev key bit for {code}");
        }
    }

    #[test]
    fn letters_are_found_on_the_keyboard() {
        assert_eq!([key_of('1'), key_of('='), key_of('0')], [Some((2, false)), Some((13, false)), Some((11, false))]);
        assert_eq!([key_of('P'), key_of('}')], [Some((25, true)), Some((27, true))]);
        assert_eq!([key_of('\''), key_of('~'), key_of('|')], [Some((40, false)), Some((41, true)), Some((43, true))]);
        assert_eq!([key_of('z'), key_of('?'), key_of(' ')], [Some((44, false)), Some((53, true)), Some((57, false))]);
        assert_eq!([key_of('\n'), key_of('\t'), key_of('\u{259}')], [Some((28, false)), Some((15, false)), None]);
    }
}
