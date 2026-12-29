//! Small helpers kept free of GUI types so they can be unit tested.

/// Map a point on the displayed screen image (`display_w` x `display_h` pixels) to device
/// pixels, clamped to the screen.
pub fn to_device(x: f32, y: f32, display_w: f32, display_h: f32, device_w: u32, device_h: u32) -> (i32, i32) {
    let sx = device_w as f32 / display_w.max(1.0);
    let sy = device_h as f32 / display_h.max(1.0);
    let dx = (x * sx).round().clamp(0.0, device_w.saturating_sub(1) as f32);
    let dy = (y * sy).round().clamp(0.0, device_h.saturating_sub(1) as f32);
    (dx as i32, dy as i32)
}

/// Pointer travel (in display pixels) below which a press and release count as a tap.
pub const TAP_SLOP: f32 = 8.0;

/// What a press at `from` released at `to` means.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Gesture {
    Tap { x: f32, y: f32 },
    Swipe { from: (f32, f32), to: (f32, f32) },
}

pub fn gesture(from: (f32, f32), to: (f32, f32)) -> Gesture {
    let (dx, dy) = (to.0 - from.0, to.1 - from.1);
    if (dx * dx + dy * dy).sqrt() < TAP_SLOP {
        Gesture::Tap { x: from.0, y: from.1 }
    } else {
        Gesture::Swipe { from, to }
    }
}

/// Size at which a device screen is shown: as large as possible within `max_h` pixels of
/// height (and `max_w` of width), never upscaled.
pub fn display_size(device_w: u32, device_h: u32, max_w: f32, max_h: f32) -> (f32, f32) {
    let scale = (max_w / device_w as f32).min(max_h / device_h as f32).min(1.0);
    ((device_w as f32 * scale).floor(), (device_h as f32 * scale).floor())
}

/// Rough host memory a device needs, in MiB. The reset snapshot of AI testing mode stays on
/// disk, but the disk changes since then are kept in memory. Drawing on the graphics card
/// takes memory for its driver and the pictures on the way.
pub fn host_memory_estimate_mib(ram_mib: usize, ai_testing: bool, host_graphics: bool) -> usize {
    let changes = if ai_testing { 64 } else { 0 };
    let graphics = if host_graphics { 110 } else { 0 };
    ram_mib + changes + graphics + 64
}

/// `2048` -> `"2.0 GB"`.
pub fn gib(mib: usize) -> String {
    if mib < 1024 {
        return format!("{mib} MB");
    }
    format!("{:.1} GB", mib as f64 / 1024.0)
}

/// Logical processors of this computer.
pub fn host_threads() -> u32 {
    std::thread::available_parallelism().map(|n| n.get() as u32).unwrap_or(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_points_map_to_device_pixels() {
        // 720x1280 shown at 405x720 (scale 0.5625).
        assert_eq!(to_device(0.0, 0.0, 405.0, 720.0, 720, 1280), (0, 0));
        assert_eq!(to_device(202.5, 360.0, 405.0, 720.0, 720, 1280), (360, 640));
        assert_eq!(to_device(405.0, 720.0, 405.0, 720.0, 720, 1280), (719, 1279));
        assert_eq!(to_device(-5.0, 900.0, 405.0, 720.0, 720, 1280), (0, 1279));
    }

    #[test]
    fn short_moves_are_taps_and_long_ones_swipes() {
        assert_eq!(gesture((10.0, 10.0), (13.0, 14.0)), Gesture::Tap { x: 10.0, y: 10.0 });
        assert_eq!(
            gesture((100.0, 600.0), (100.0, 200.0)),
            Gesture::Swipe { from: (100.0, 600.0), to: (100.0, 200.0) }
        );
    }

    #[test]
    fn screens_fit_without_upscaling() {
        assert_eq!(display_size(720, 1280, 1000.0, 720.0), (405.0, 720.0));
        assert_eq!(display_size(1280, 800, 640.0, 720.0), (640.0, 400.0));
        assert_eq!(display_size(320, 480, 1000.0, 1000.0), (320.0, 480.0));
    }

    #[test]
    fn memory_estimates_and_formatting() {
        assert_eq!(host_memory_estimate_mib(2048, false, false), 2112);
        assert_eq!(host_memory_estimate_mib(2048, true, false), 2176);
        assert_eq!(host_memory_estimate_mib(1536, true, true), 1774); // measured: 1771
        assert_eq!(gib(2048), "2.0 GB");
        assert!(host_threads() >= 1);
    }
}
