# Libraries that are changed for OrdoVM

- `iced_tiny_skia` 0.14.1 from <https://github.com/iced-rs/iced>, under the MIT licence that is next to it. It draws the
  windows with the processor. New: `Pipeline::draw_opaque` in `src/raster.rs`, which `src/engine.rs` takes for pictures
  without transparency, such as the screen of a machine. A whole screen is drawn three times as fast, and a mouse
  pointer that moves over it costs next to nothing. The lints of its own project are left out.
