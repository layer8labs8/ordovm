use crate::core::image as raster;
use crate::core::{Rectangle, Size};
use crate::graphics;

use rustc_hash::{FxHashMap, FxHashSet};
use std::cell::RefCell;
use std::collections::hash_map;

#[derive(Debug)]
pub struct Pipeline {
    cache: RefCell<Cache>,
}

impl Pipeline {
    pub fn new() -> Self {
        Self {
            cache: RefCell::new(Cache::default()),
        }
    }

    pub fn load(
        &self,
        handle: &raster::Handle,
    ) -> Result<raster::Allocation, raster::Error> {
        let mut cache = self.cache.borrow_mut();
        let image = cache.allocate(handle)?;

        #[allow(unsafe_code)]
        Ok(unsafe {
            raster::allocate(handle, Size::new(image.width(), image.height()))
        })
    }

    pub fn dimensions(&self, handle: &raster::Handle) -> Option<Size<u32>> {
        let mut cache = self.cache.borrow_mut();
        let image = cache.allocate(handle).ok()?;

        Some(Size::new(image.width(), image.height()))
    }

    pub fn draw(
        &mut self,
        handle: &raster::Handle,
        filter_method: raster::FilterMethod,
        bounds: Rectangle,
        opacity: f32,
        pixels: &mut tiny_skia::PixmapMut<'_>,
        transform: tiny_skia::Transform,
        clip_mask: Option<&tiny_skia::Mask>,
    ) {
        let mut cache = self.cache.borrow_mut();

        let Ok(image) = cache.allocate(handle) else {
            return;
        };

        let width_scale = bounds.width / image.width() as f32;
        let height_scale = bounds.height / image.height() as f32;

        let transform = transform.pre_scale(width_scale, height_scale);

        let quality = match filter_method {
            raster::FilterMethod::Linear => tiny_skia::FilterQuality::Bilinear,
            raster::FilterMethod::Nearest => tiny_skia::FilterQuality::Nearest,
        };

        pixels.draw_pixmap(
            (bounds.x / width_scale) as i32,
            (bounds.y / height_scale) as i32,
            image,
            &tiny_skia::PixmapPaint {
                quality,
                opacity,
                ..Default::default()
            },
            transform,
            clip_mask,
        );
    }

    /// Draws a picture without transparency by copying it, and only where it is asked for: the
    /// general way above takes many times as long. Returns `false` if there is transparency.
    pub fn draw_opaque(
        &mut self,
        handle: &raster::Handle,
        filter_method: raster::FilterMethod,
        bounds: Rectangle,
        clip_bounds: Rectangle,
        pixels: &mut tiny_skia::PixmapMut<'_>,
    ) -> bool {
        let mut cache = self.cache.borrow_mut();

        if cache.allocate(handle).is_err() {
            return true;
        }

        let Some(Some(image)) = cache.entries.get(&handle.id()) else {
            return true;
        };

        if !image.is_opaque {
            return false;
        }

        let (width, height) = (pixels.width(), pixels.height());

        // Pixels whose middle is inside, as `tiny_skia` has it without anti-aliasing.
        let range = |start: f32, length: f32, clip: f32, clip_length: f32, size: u32| {
            let first = (start.max(clip) - 0.5).ceil().max(0.0) as usize;
            let end = ((start + length).min(clip + clip_length) - 0.5).ceil();

            first..(end.clamp(0.0, size as f32) as usize).max(first)
        };

        let columns = range(
            bounds.x,
            bounds.width,
            clip_bounds.x,
            clip_bounds.width,
            width,
        );
        let rows = range(
            bounds.y,
            bounds.height,
            clip_bounds.y,
            clip_bounds.height,
            height,
        );

        if columns.is_empty() || rows.is_empty() {
            return true;
        }

        let linear = filter_method == raster::FilterMethod::Linear;
        let across =
            samples(columns.clone(), bounds.x, bounds.width, image.width, linear);
        let down =
            samples(rows.clone(), bounds.y, bounds.height, image.height, linear);

        let source = |row: u32| {
            let start = row as usize * image.width as usize;

            &image.pixels[start..start + image.width as usize]
        };

        // The same size at whole pixels is a copy.
        let is_copy = across.iter().all(|sample| sample.part == 0)
            && across.windows(2).all(|two| two[0].first + 1 == two[1].first);

        let target: &mut [u32] = bytemuck::cast_slice_mut(pixels.data_mut());
        let (left, right) = (across[0].first, across[across.len() - 1].second);
        let mut mixed = Vec::new();

        for (y, sample) in rows.zip(down) {
            let line = &mut target[y * width as usize..][columns.clone()];
            let first = source(sample.first);

            let row = if sample.part == 0 {
                &first[left as usize..=right as usize]
            } else {
                let second = source(sample.second);

                mixed.clear();
                mixed.extend(
                    first[left as usize..=right as usize]
                        .iter()
                        .zip(&second[left as usize..=right as usize])
                        .map(|(&a, &b)| mix(a, b, sample.part)),
                );

                &mixed[..]
            };

            if is_copy {
                line.copy_from_slice(&row[..line.len()]);
            } else {
                for (pixel, sample) in line.iter_mut().zip(&across) {
                    *pixel = mix(
                        row[(sample.first - left) as usize],
                        row[(sample.second - left) as usize],
                        sample.part,
                    );
                }
            }
        }

        true
    }

    pub fn trim_cache(&mut self) {
        self.cache.borrow_mut().trim();
    }
}

#[derive(Debug, Default)]
struct Cache {
    entries: FxHashMap<raster::Id, Option<Entry>>,
    hits: FxHashSet<raster::Id>,
    /// The memory of a picture that is gone, for the next one: a screen brings many.
    spare: Vec<u32>,
}

impl Cache {
    pub fn allocate(
        &mut self,
        handle: &raster::Handle,
    ) -> Result<tiny_skia::PixmapRef<'_>, raster::Error> {
        let id = handle.id();

        if let hash_map::Entry::Vacant(entry) = self.entries.entry(id) {
            let image = match graphics::image::load(handle) {
                Ok(image) => image,
                Err(error) => {
                    let _ = entry.insert(None);

                    return Err(error);
                }
            };

            if image.width() == 0 || image.height() == 0 {
                return Err(raster::Error::Empty);
            }

            let mut buffer = std::mem::take(&mut self.spare);
            let mut alpha = u8::MAX;

            buffer.clear();
            buffer.extend(image.as_raw().chunks_exact(4).map(|pixel| {
                alpha &= pixel[3];

                u32::from_ne_bytes([pixel[2], pixel[1], pixel[0], pixel[3]])
            }));

            if alpha != u8::MAX {
                for pixel in &mut buffer {
                    let [b, g, r, a] = pixel.to_ne_bytes();

                    *pixel = bytemuck::cast(
                        tiny_skia::ColorU8::from_rgba(b, g, r, a).premultiply(),
                    );
                }
            }

            let _ = entry.insert(Some(Entry {
                is_opaque: alpha == u8::MAX,
                width: image.width(),
                height: image.height(),
                pixels: buffer,
            }));
        }

        let _ = self.hits.insert(id);

        Ok(self
            .entries
            .get(&id)
            .unwrap()
            .as_ref()
            .map(|entry| {
                tiny_skia::PixmapRef::from_bytes(
                    bytemuck::cast_slice(&entry.pixels),
                    entry.width,
                    entry.height,
                )
                .expect("Build pixmap from image bytes")
            })
            .expect("Image should be allocated"))
    }

    fn trim(&mut self) {
        self.entries.retain(|key, entry| {
            let is_used = self.hits.contains(key);

            if let Some(entry) = entry.as_mut().filter(|entry| {
                !is_used && entry.pixels.capacity() > self.spare.capacity()
            }) {
                self.spare = std::mem::take(&mut entry.pixels);
            }

            is_used
        });

        // Nobody draws pictures at the moment.
        if self.entries.is_empty() {
            self.spare = Vec::new();
        }

        self.hits.clear();
    }
}

#[derive(Debug)]
struct Entry {
    is_opaque: bool,
    width: u32,
    height: u32,
    pixels: Vec<u32>,
}

/// Which two pixels of the picture one of the screen shows, and how much of the second in 256ths.
#[derive(Debug, Clone, Copy)]
struct Sample {
    first: u32,
    second: u32,
    part: u32,
}

fn samples(
    range: std::ops::Range<usize>,
    start: f32,
    length: f32,
    size: u32,
    linear: bool,
) -> Vec<Sample> {
    let step = f64::from(size) / f64::from(length);
    let last = size - 1;

    range
        .map(|at| {
            let middle = (at as f64 + 0.5 - f64::from(start)) * step;

            if !linear {
                let first = (middle.max(0.0) as u32).min(last);

                return Sample {
                    first,
                    second: first,
                    part: 0,
                };
            }

            let parts = ((middle - 0.5).max(0.0) * 256.0).round() as u32;
            let first = (parts / 256).min(last);

            Sample {
                first,
                second: (first + 1).min(last),
                part: parts % 256,
            }
        })
        .collect()
}

/// Two channels at a time.
#[inline(always)]
fn mix(a: u32, b: u32, part: u32) -> u32 {
    const HALF: u32 = 0x00FF_00FF;

    let rest = 256 - part;
    let low = ((a & HALF) * rest + (b & HALF) * part) >> 8;
    let high = ((a >> 8) & HALF) * rest + ((b >> 8) & HALF) * part;

    (low & HALF) | (high & !HALF)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The fast way shows what the general one does, wherever it is asked to.
    #[test]
    fn opaque_pictures_look_the_same() {
        let (width, height) = (61u32, 47u32);
        let content: Vec<u8> = (0..width * height)
            .flat_map(|i| {
                let (x, y) = (i % width, i / width);

                [(x * 4) as u8, (y * 5) as u8, ((x + y) * 2) as u8, 255]
            })
            .collect();
        let handle = raster::Handle::from_rgba(width, height, content);
        let whole = Rectangle::with_size(Size::new(150.0, 120.0));
        let part = Rectangle {
            x: 13.0,
            y: 21.0,
            width: 40.0,
            height: 9.0,
        };

        for (x, y, scale) in
            [(0.0, 0.0, 1.0), (7.0, 5.0, 1.0), (4.0, 3.0, 2.0), (3.0, 9.0, 1.25), (0.0, 0.0, 0.7)]
        {
            for clip in [whole, part] {
                for filter in
                    [raster::FilterMethod::Nearest, raster::FilterMethod::Linear]
                {
                    let bounds = Rectangle {
                        x,
                        y,
                        width: width as f32 * scale,
                        height: height as f32 * scale,
                    };
                    let mut mask = tiny_skia::Mask::new(150, 120).unwrap();
                    crate::engine::adjust_clip_mask(&mut mask, clip);

                    let mut pipeline = Pipeline::new();
                    let mut expected = tiny_skia::Pixmap::new(150, 120).unwrap();
                    // At its place by the transformation, not in whole pixels of the picture.
                    pipeline.draw(
                        &handle,
                        filter,
                        Rectangle::with_size(bounds.size()),
                        1.0,
                        &mut expected.as_mut(),
                        tiny_skia::Transform::from_translate(x, y),
                        Some(&mask),
                    );

                    let mut fast = tiny_skia::Pixmap::new(150, 120).unwrap();
                    assert!(pipeline.draw_opaque(
                        &handle,
                        filter,
                        bounds,
                        clip,
                        &mut fast.as_mut()
                    ));

                    let far = fast
                        .data()
                        .iter()
                        .zip(expected.data())
                        .filter(|(a, b)| a.abs_diff(**b) > 6)
                        .count();
                    assert!(far == 0, "{far} at {x} {y} {scale} {filter:?} {clip:?}");
                }
            }
        }
    }

    #[test]
    fn transparency_takes_the_general_way() {
        let handle = raster::Handle::from_rgba(1, 2, vec![9, 9, 9, 255, 9, 9, 9, 80]);
        let bounds = Rectangle::with_size(Size::new(1.0, 2.0));
        let mut pixels = tiny_skia::Pixmap::new(1, 2).unwrap();

        assert!(!Pipeline::new().draw_opaque(
            &handle,
            raster::FilterMethod::Nearest,
            bounds,
            bounds,
            &mut pixels.as_mut()
        ));
    }
}
