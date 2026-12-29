//! What to do when the graphics card gets stuck.
//!
//! A program can ask for a drawing that takes forever. After two seconds, Windows starts the
//! graphics card again. Some drivers say so, and nothing works any more. Others (Intel's) keep it
//! to themselves: every call seems to work, but pictures stay as they are. So the work that is
//! under way is watched, and after anything that took suspiciously long a small picture shows
//! whether the card still draws. Whose work it was is known, and only that program has to stop.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::rc::Rc;
use std::time::{Duration, Instant};

use super::context::Name;
use super::resource::{TEXTURE_2D, Texture};
use crate::gl::{self, Gl};

const SYNC_GPU_COMMANDS_COMPLETE: u32 = 0x9117;
const SYNC_FLUSH_COMMANDS: u32 = 1;
const TIMEOUT_EXPIRED: u32 = 0x911B;

/// Longer than anything sensible takes.
const PATIENCE: Duration = Duration::from_millis(500);
/// Windows waits for two seconds.
const SUSPICIOUS: Duration = Duration::from_millis(1500);
/// Windows itself gives up, with a blue screen, when the card gets stuck five times in a minute.
const MOST_LOSSES: usize = 3;
const REST: Duration = Duration::from_secs(60);

/// The largest drawing of some commands, for the log.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Heaviest {
    pub mode: u32,
    pub count: u32,
    pub instances: u32,
    pub indexed: bool,
}

impl Heaviest {
    fn size(&self) -> u64 {
        u64::from(self.count) * u64::from(self.instances)
    }
}

pub type Culprit = (u32, Heaviest);

struct Work {
    context: u32,
    heaviest: Heaviest,
    /// The graphics card passes this when it is done with the work.
    end: *const c_void,
}

pub struct Watch {
    gl: Rc<Gl>,
    under_way: VecDeque<Work>,
    /// When it was the turn of the first one, at the earliest.
    begin: Instant,
    heaviest: Heaviest,
    suspect: Option<Culprit>,
    losses: VecDeque<Instant>,
    /// A picture of one pixel, and how to draw on it.
    framebuffer: Name,
    pixel: Texture,
    shade: u8,
}

impl Watch {
    pub fn new(gl: &Rc<Gl>) -> Self {
        let (mut pixel, mut framebuffer) = (0, 0);
        // SAFETY: the renderer lives on the thread of its context, here and below.
        unsafe {
            (gl.create_textures)(TEXTURE_2D, 1, &mut pixel);
            (gl.texture_storage_2d)(pixel, 1, gl::RGBA8, 1, 1);
            (gl.create_framebuffers)(1, &mut framebuffer);
            (gl.framebuffer_texture)(framebuffer, gl::COLOR_ATTACHMENT0, pixel, 0);
        }
        Self {
            gl: gl.clone(),
            under_way: VecDeque::new(),
            begin: Instant::now(),
            heaviest: Heaviest::default(),
            suspect: None,
            losses: VecDeque::new(),
            framebuffer: Name::new(gl, framebuffer, |gl| gl.delete_framebuffers),
            pixel: Texture::new(gl, pixel, TEXTURE_2D),
            shade: 0,
        }
    }

    /// Whether the driver says that everything is gone.
    pub fn is_lost(&self) -> bool {
        // SAFETY: see `new`.
        unsafe { (self.gl.reset_status)() != 0 }
    }

    /// Whether what is drawn now can be seen. Nothing may limit drawing.
    pub fn draws(&mut self) -> bool {
        self.shade = self.shade.wrapping_add(85) | 1;
        let colour = [f32::from(self.shade) / 255.0; 4];
        let mut seen = [0u8; 4];
        // SAFETY: see `new`; a colour has four values, and the pixel has room for four bytes.
        unsafe {
            (self.gl.clear_float)(self.framebuffer.name, 0x1800, 0, colour.as_ptr());
            let to = seen.as_mut_ptr().cast();
            (self.gl.get_texture_sub_image)(self.pixel.name, 0, 0, 0, 0, 1, 1, 1, gl::RGBA, gl::UNSIGNED_BYTE, 4, to);
        }
        seen == [self.shade; 4]
    }

    pub fn drawing(&mut self, drawing: Heaviest) {
        if drawing.size() >= self.heaviest.size() {
            self.heaviest = drawing;
        }
    }

    /// The commands so far are those of `context`.
    pub fn sent(&mut self, context: u32) {
        // SAFETY: see `new`. The driver would collect the work of several programs, and Windows
        // takes a card that is busy for too long with one delivery for a card that is stuck.
        let end = unsafe {
            let end = (self.gl.fence_sync)(SYNC_GPU_COMMANDS_COMPLETE, 0);
            (self.gl.flush)();
            end
        };
        if self.under_way.is_empty() {
            self.begin = Instant::now();
        }
        self.under_way.push_back(Work { context, heaviest: std::mem::take(&mut self.heaviest), end });
        self.look();
    }

    /// Whether `work` is done, after waiting for it. A card that was lost says "yes" to everything.
    fn wait(&self, work: &Work, limit: Duration) -> bool {
        if work.end.is_null() {
            return true;
        }
        let flags = if limit.is_zero() { 0 } else { SYNC_FLUSH_COMMANDS };
        // SAFETY: see `new`; what is in the list has not been deleted.
        unsafe { (self.gl.client_wait_sync)(work.end, flags, limit.as_nanos() as u64) != TIMEOUT_EXPIRED }
    }

    fn done(&mut self) {
        let Some(work) = self.under_way.pop_front() else { return };
        // SAFETY: as in `wait`. Null is fine, too.
        unsafe { (self.gl.delete_sync)(work.end) };
        if std::mem::replace(&mut self.begin, Instant::now()).elapsed() > SUSPICIOUS && self.suspect.is_none() {
            self.suspect = Some((work.context, work.heaviest));
        }
    }

    /// Strike off what is finished, without waiting.
    pub fn look(&mut self) {
        while self.under_way.front().is_some_and(|w| self.wait(w, Duration::ZERO)) {
            self.done();
        }
    }

    /// Before something that waits for the graphics card: wait here, where it can be seen who
    /// does not get done.
    pub fn settle(&mut self) {
        self.look();
        if self.under_way.back().is_some_and(|w| self.wait(w, PATIENCE)) {
            while !self.under_way.is_empty() {
                self.done();
            }
        }
        // One after the other, until Windows has had enough of the one that is stuck.
        while let Some(work) = self.under_way.front() {
            if self.wait(work, PATIENCE) {
                self.done();
            }
        }
    }

    /// Whose work took so long that the graphics card may have been started again since.
    pub fn suspect(&mut self) -> Option<Culprit> {
        self.suspect.take()
    }

    /// The card is there again: go on with a new list, but remember how often that was needed.
    pub fn after_loss(&mut self, before: &Self) {
        self.losses.clone_from(&before.losses);
        self.losses.push_back(Instant::now());
    }

    /// Whether nobody may draw for a while.
    pub fn rests(&mut self) -> bool {
        while self.losses.front().is_some_and(|at| at.elapsed() > REST) {
            self.losses.pop_front();
        }
        self.losses.len() >= MOST_LOSSES
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        while !self.under_way.is_empty() {
            self.done();
        }
    }
}
