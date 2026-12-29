//! `ordovm gpu`: what the graphics card of this computer can do.

use anyhow::Result;
use ordovm_gpu::Gpu;

pub fn run() -> Result<()> {
    let gpu = Gpu::new()?;
    let info = gpu.info();
    let kind = if info.is_software() { "draws with the CPU" } else { "graphics card" };
    println!("{} ({}, {kind})", info.renderer, info.vendor);
    println!("OpenGL {}.{}, textures up to {}", info.version.0, info.version.1, info.max_texture_size);
    for (width, height) in [(720, 1280), (1080, 1920)] {
        let speed = gpu.measure(width, height)?;
        let ms = |d: std::time::Duration| d.as_secs_f64() * 1000.0;
        println!("{width}x{height}: a frame in {:.2} ms, {:.2} ms with reading it back", ms(speed.draw), ms(speed.draw_and_read));
    }
    println!("Android does not use it yet: it draws with its virtual CPUs.");
    Ok(())
}
