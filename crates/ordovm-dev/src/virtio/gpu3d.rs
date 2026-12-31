//! The thread that carries out a guest's graphics commands on the host's graphics card.
//!
//! OpenGL belongs to one thread, and drawing takes time that no vCPU should wait for. All commands
//! of the guest go there, also those that need no graphics card: a finished command means that
//! everything before it is finished too.

use std::collections::HashSet;
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

use ordovm_gpu::virgl::{CAPSET_VIRGL, CAPSET_VIRGL2, Description, Layout, Region, Renderer};
use ordovm_mem::GuestMemory;

use crate::virtio::gpu::{CTRL_HDR_LEN, DisplayHandle, Rect, Surfaces, header, nodata};
use crate::virtio::mmio::DeviceState;
use crate::virtio::queue::{DescriptorChain, VirtQueue};

const CMD_RESOURCE_UNREF: u32 = 0x0102;
const CMD_RESOURCE_FLUSH: u32 = 0x0104;
const CMD_RESOURCE_ATTACH_BACKING: u32 = 0x0106;
const CMD_RESOURCE_DETACH_BACKING: u32 = 0x0107;
const CMD_GET_CAPSET_INFO: u32 = 0x0108;
const CMD_GET_CAPSET: u32 = 0x0109;
const CMD_CTX_CREATE: u32 = 0x0200;
const CMD_CTX_DESTROY: u32 = 0x0201;
const CMD_CTX_ATTACH_RESOURCE: u32 = 0x0202;
const CMD_CTX_DETACH_RESOURCE: u32 = 0x0203;
const CMD_RESOURCE_CREATE_3D: u32 = 0x0204;
const CMD_TRANSFER_TO_HOST_3D: u32 = 0x0205;
const CMD_TRANSFER_FROM_HOST_3D: u32 = 0x0206;
const CMD_SUBMIT_3D: u32 = 0x0207;

const RESP_OK_CAPSET_INFO: u32 = 0x1102;
const RESP_OK_CAPSET: u32 = 0x1103;
const RESP_ERR_UNSPEC: u32 = 0x1200;
const RESP_ERR_INVALID_PARAMETER: u32 = 0x1205;

const FLAG_FENCE: u32 = 1;

/// The guest hears of finished commands at the latest after this many.
const MOST_SILENT: usize = 16;

/// Kinds of capabilities on offer, with their versions.
pub const CAPSETS: [(u32, u32); 2] = [(CAPSET_VIRGL, 1), (CAPSET_VIRGL2, 2)];

pub type Wake = Arc<dyn Fn() + Send + Sync>;

enum Job {
    Command(DescriptorChain),
    /// A request about the mouse pointer. It takes its turn: the picture of it comes as a command.
    Cursor(Vec<u8>),
    Reset,
    Save(Sender<DeviceState>),
    Restore(Box<DeviceState>),
}

#[derive(Default)]
struct Progress {
    /// Jobs that were sent and are not finished.
    pending: usize,
    /// First descriptor and answer length of finished commands.
    finished: Vec<(u16, u32)>,
}

type Shared = Arc<(Mutex<Progress>, Condvar)>;

pub struct Accelerator {
    jobs: Option<Sender<Job>>,
    shared: Shared,
    thread: Option<JoinHandle<()>>,
}

impl Accelerator {
    /// `wake` is called when there is something for [`Self::deliver`]. It must not wait for
    /// anything that waits for this device.
    pub fn new(display: DisplayHandle, mem: Arc<GuestMemory>, wake: Wake) -> Result<Self, String> {
        let (jobs, inbox) = channel();
        let (ready, started) = channel();
        let shared = Shared::default();
        let theirs = shared.clone();
        let run = move || match Renderer::new(mem.clone()) {
            Ok(renderer) => {
                let info = renderer.info();
                tracing::info!("graphics on {} (OpenGL {}.{})", info.renderer, info.version.0, info.version.1);
                let _ = ready.send(Ok(()));
                let surfaces = Surfaces::new(display);
                Worker { renderer, surfaces, resources: HashSet::new(), recoveries: 0, mem }.run(&inbox, &theirs, &wake);
            }
            Err(e) => {
                let _ = ready.send(Err(e.to_string()));
            }
        };
        let thread = std::thread::Builder::new().name("ordovm-gpu".into()).spawn(run).map_err(|e| e.to_string())?;
        started.recv().map_err(|_| "the graphics thread did not start".to_string())??;
        Ok(Self { jobs: Some(jobs), shared, thread: Some(thread) })
    }

    fn send(&self, job: Job) {
        self.shared.0.lock().unwrap().pending += 1;
        let sent = self.jobs.as_ref().is_some_and(|jobs| jobs.send(job).is_ok());
        if !sent {
            // The thread is gone; nobody must wait for it.
            self.shared.0.lock().unwrap().pending = 0;
        }
    }

    pub fn command(&self, chain: DescriptorChain) {
        self.send(Job::Command(chain));
    }

    pub fn cursor(&self, request: Vec<u8>) {
        self.send(Job::Cursor(request));
    }

    /// Give finished commands back to the guest.
    pub fn deliver(&self, queue: &mut VirtQueue, mem: &GuestMemory) -> bool {
        let finished = std::mem::take(&mut self.shared.0.lock().unwrap().finished);
        finished.iter().for_each(|&(head, written)| queue.add_used(mem, head, written));
        !finished.is_empty()
    }

    /// Wait until nothing is under way.
    pub fn finish(&self) {
        let mut progress = self.shared.0.lock().unwrap();
        while progress.pending > 0 && self.thread.as_ref().is_some_and(|t| !t.is_finished()) {
            let limit = std::time::Duration::from_millis(100);
            progress = self.shared.1.wait_timeout(progress, limit).unwrap().0;
        }
    }

    /// Forget everything, answers to the guest too.
    pub fn reset(&self) {
        self.finish();
        self.shared.0.lock().unwrap().finished.clear();
        self.send(Job::Reset);
    }

    pub fn save(&self) -> DeviceState {
        let (reply, state) = channel();
        self.send(Job::Save(reply));
        state.recv().unwrap_or_default()
    }

    pub fn restore(&self, state: &DeviceState) {
        self.finish();
        self.shared.0.lock().unwrap().finished.clear();
        self.send(Job::Restore(Box::new(state.clone())));
        self.finish();
    }
}

impl Drop for Accelerator {
    fn drop(&mut self) {
        self.jobs = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Of a picture, whatever its size.
const EVERYTHING: Rect = Rect { x: 0, y: 0, width: u32::MAX, height: u32::MAX };

struct Worker {
    renderer: Renderer,
    surfaces: Surfaces,
    /// Resources of the renderer; all others are plain surfaces.
    resources: HashSet<u32>,
    /// How many losses of the graphics card the screen has seen.
    recoveries: u32,
    mem: Arc<GuestMemory>,
}

/// A command of the guest; what is missing reads as zero.
struct Request<'a>(&'a [u8]);

impl Request<'_> {
    fn u32(&self, at: usize) -> u32 {
        self.0.get(at..at + 4).map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn u64(&self, at: usize) -> u64 {
        u64::from(self.u32(at)) | u64::from(self.u32(at + 4)) << 32
    }

    /// Guest memory of a resource: address and length.
    fn pages(&self) -> Vec<(u64, u32)> {
        let count = (self.u32(28) as usize).min(self.0.len() / 16);
        (0..count).map(|i| (self.u64(32 + i * 16), self.u32(40 + i * 16))).collect()
    }
}

impl Worker {
    fn run(&mut self, inbox: &Receiver<Job>, shared: &Shared, wake: &Wake) {
        let mut silent = 0;
        loop {
            let job = match inbox.try_recv() {
                Ok(job) => job,
                Err(TryRecvError::Disconnected) => return,
                Err(TryRecvError::Empty) => {
                    if silent > 0 {
                        silent = 0;
                        wake();
                    }
                    self.renderer.flush();
                    let Ok(job) = inbox.recv() else { return };
                    job
                }
            };
            let mut fence = false;
            let finished = match job {
                Job::Command(chain) => {
                    let request = chain.read_all(&self.mem).unwrap_or_default();
                    fence = Request(&request).u32(4) & FLAG_FENCE != 0;
                    let answer = self.command(&request);
                    Some((chain.head_index, chain.write_all(&self.mem, &answer).unwrap_or(0)))
                }
                Job::Cursor(request) => {
                    self.surfaces.cursor(&request);
                    None
                }
                Job::Reset => {
                    self.restore(&DeviceState::None);
                    None
                }
                Job::Save(reply) => {
                    let _ = reply.send(self.save());
                    None
                }
                Job::Restore(state) => {
                    self.restore(&state);
                    None
                }
            };
            if std::mem::replace(&mut self.recoveries, self.renderer.recoveries()) != self.renderer.recoveries() {
                self.show(self.surfaces.shown(), EVERYTHING);
            }
            silent += usize::from(finished.is_some());
            {
                let mut progress = shared.0.lock().unwrap();
                progress.finished.extend(finished);
                progress.pending = progress.pending.saturating_sub(1);
                shared.1.notify_all();
            }
            if silent > 0 && (fence || silent >= MOST_SILENT) {
                silent = 0;
                wake();
            }
        }
    }

    fn save(&mut self) -> DeviceState {
        let mut state = self.surfaces.save();
        if let DeviceState::Gpu { graphics, .. } = &mut state {
            *graphics = Some(self.renderer.save());
        }
        state
    }

    fn restore(&mut self, state: &DeviceState) {
        self.surfaces.restore(state, &self.mem);
        let nothing = Default::default();
        let graphics = match state {
            DeviceState::Gpu { graphics: Some(graphics), .. } => graphics,
            _ => &nothing,
        };
        self.renderer.restore(graphics);
        self.resources = graphics.resources().collect();
        // The guest draws again only when something changes.
        self.show(self.surfaces.shown(), EVERYTHING);
    }

    /// Bring what has changed in a picture to the screen, if it is there.
    fn show(&mut self, resource: u32, changed: Rect) {
        if !self.resources.contains(&resource) || !self.surfaces.shows(resource) {
            return;
        }
        let Some(size) = self.renderer.size(resource) else { return };
        let Some(rect) = self.surfaces.needs(resource, size, changed) else { return };
        if let Some(pixels) = self.renderer.picture(resource, [rect.x, rect.y, rect.width, rect.height]) {
            self.surfaces.show(resource, size, rect, pixels);
        }
    }

    fn command(&mut self, request: &[u8]) -> Vec<u8> {
        let r = Request(request);
        if request.len() < CTRL_HDR_LEN {
            return header(RESP_ERR_UNSPEC, request).to_vec();
        }
        let (context, resource) = (r.u32(16), r.u32(24));
        let fine = match r.u32(0) {
            CMD_GET_CAPSET_INFO => {
                let mut answer = header(RESP_OK_CAPSET_INFO, request).to_vec();
                let (id, version) = CAPSETS.get(r.u32(24) as usize).copied().unwrap_or_default();
                let size = self.renderer.capset(id).map_or(0, |c| c.len()) as u32;
                [id, version, size, 0].iter().for_each(|v| answer.extend_from_slice(&v.to_le_bytes()));
                return answer;
            }
            CMD_GET_CAPSET => {
                let Some(capset) = self.renderer.capset(r.u32(24)) else {
                    return header(RESP_ERR_INVALID_PARAMETER, request).to_vec();
                };
                let mut answer = header(RESP_OK_CAPSET, request).to_vec();
                answer.extend_from_slice(&capset);
                return answer;
            }
            CMD_CTX_CREATE => {
                self.renderer.create_context(context);
                true
            }
            CMD_CTX_DESTROY => {
                self.renderer.destroy_context(context);
                true
            }
            CMD_CTX_ATTACH_RESOURCE | CMD_CTX_DETACH_RESOURCE => {
                self.renderer.attach_resource(context, resource, r.u32(0) == CMD_CTX_ATTACH_RESOURCE);
                true
            }
            CMD_RESOURCE_CREATE_3D => {
                let description = Description {
                    target: r.u32(28),
                    format: r.u32(32),
                    bind: r.u32(36),
                    width: r.u32(40),
                    height: r.u32(44),
                    depth: r.u32(48),
                    layers: r.u32(52),
                    last_level: r.u32(56),
                    samples: r.u32(60),
                };
                self.resources.insert(resource);
                self.surfaces.forget(resource);
                self.renderer.create_resource(resource, description)
            }
            CMD_TRANSFER_TO_HOST_3D | CMD_TRANSFER_FROM_HOST_3D => {
                let region = Region {
                    x: r.u32(24),
                    y: r.u32(28),
                    z: r.u32(32),
                    width: r.u32(36),
                    height: r.u32(40),
                    depth: r.u32(44),
                };
                let layout = Layout { offset: r.u64(48), stride: r.u32(64), layer_stride: r.u32(68) };
                self.renderer.transfer(r.u32(56), r.u32(0) == CMD_TRANSFER_TO_HOST_3D, r.u32(60), region, layout)
            }
            CMD_SUBMIT_3D => {
                let size = r.u32(24) as usize;
                let words = request.get(32..).unwrap_or_default().as_chunks::<4>().0;
                let words: Vec<u32> = words.iter().take(size / 4).map(|b| u32::from_le_bytes(*b)).collect();
                self.renderer.submit(context, &words)
            }
            CMD_RESOURCE_UNREF if self.resources.remove(&resource) => {
                self.renderer.destroy_resource(resource);
                self.surfaces.forget(resource);
                true
            }
            CMD_RESOURCE_ATTACH_BACKING if self.resources.contains(&resource) => {
                self.renderer.attach_pages(resource, &r.pages());
                true
            }
            CMD_RESOURCE_DETACH_BACKING if self.resources.contains(&resource) => {
                self.renderer.attach_pages(resource, &[]);
                true
            }
            CMD_RESOURCE_FLUSH if self.resources.contains(&r.u32(40)) => {
                self.show(r.u32(40), Rect::read(request, 24));
                true
            }
            _ => return self.surfaces.command(request, &self.mem),
        };
        if fine { nodata(request) } else { header(RESP_ERR_UNSPEC, request).to_vec() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtio::gpu::VirtioGpu;
    use crate::virtio::mmio::VirtioDevice;
    use crate::virtio::queue::VIRTIO_F_INDIRECT_DESC;

    const DESCRIPTORS: u64 = 0x1000;
    const AVAILABLE: u64 = 0x2000;
    const USED: u64 = 0x3000;
    const REQUEST: u64 = 0x10000;
    const ANSWER: u64 = 0x20000;
    const PIXELS: u64 = 0x30000;

    struct Guest {
        device: VirtioGpu,
        queues: Vec<VirtQueue>,
        mem: Arc<GuestMemory>,
        sent: u16,
    }

    impl Guest {
        fn new() -> Option<Self> {
            let mem = Arc::new(GuestMemory::with_mib(4).unwrap());
            let wake: Wake = Arc::new(|| {});
            let device = match VirtioGpu::accelerated(DisplayHandle::new(8, 8), mem.clone(), wake) {
                Ok(device) => device,
                Err(e) => {
                    eprintln!("skipped: {e}");
                    return None;
                }
            };
            let mut queue = VirtQueue::new(256);
            (queue.ready, queue.desc_addr, queue.driver_addr, queue.device_addr) = (true, DESCRIPTORS, AVAILABLE, USED);
            Some(Self { device, queues: vec![queue], mem, sent: 0 })
        }

        /// Send a command with a fence and wait for the answer.
        fn ask(&mut self, command: u32, context: u32, body: &[u32]) -> Vec<u32> {
            let fence = u32::from(self.sent) + 1;
            let words = [&[command, FLAG_FENCE, fence, 0, context, 0], body].concat();
            for (i, word) in words.iter().enumerate() {
                self.mem.write_u32(REQUEST + i as u64 * 4, *word).unwrap();
            }
            let descriptors = [(REQUEST, words.len() as u32 * 4, 1u16, 1u16), (ANSWER, 4096, 2, 0)];
            for (i, (address, len, flags, next)) in descriptors.into_iter().enumerate() {
                let at = DESCRIPTORS + i as u64 * 16;
                self.mem.write_u64(at, address).unwrap();
                self.mem.write_u32(at + 8, len).unwrap();
                self.mem.write_u16(at + 12, flags).unwrap();
                self.mem.write_u16(at + 14, next).unwrap();
            }
            self.mem.write_u16(AVAILABLE + 4 + u64::from(self.sent % 256) * 2, 0).unwrap();
            self.sent += 1;
            self.mem.write_u16(AVAILABLE + 2, self.sent).unwrap();
            assert!(!self.device.process_queue(0, &mut self.queues[0], &self.mem), "answers come later");
            self.device.finish_work();
            assert!(self.device.poll_host_events(&mut self.queues, &self.mem));
            assert_eq!(self.mem.read_u16(USED + 2).unwrap(), self.sent);
            let written = self.mem.read_u32(USED + 8 + u64::from((self.sent - 1) % 256) * 8).unwrap();
            let answer: Vec<u32> = (0..u64::from(written) / 4).map(|i| self.mem.read_u32(ANSWER + i * 4).unwrap()).collect();
            assert_eq!(answer[1..3], [FLAG_FENCE, fence]);
            answer
        }

        fn fine(&mut self, command: u32, context: u32, body: &[u32]) {
            assert_eq!(self.ask(command, context, body)[0], 0x1100, "command {command:#x}");
        }

        fn read_back(&mut self) -> u32 {
            self.mem.write_slice(PIXELS, &[0; 8 * 8 * 4]).unwrap();
            self.fine(CMD_TRANSFER_FROM_HOST_3D, 1, &[0, 0, 0, 8, 8, 1, 0, 0, 7, 0, 32, 0]);
            self.mem.read_u32(PIXELS + 8 * 8 * 4 - 4).unwrap()
        }
    }

    #[test]
    fn a_guest_draws_and_goes_on_after_a_restore() {
        let Some(mut g) = Guest::new() else { return };
        assert_eq!(g.device.features(), VIRTIO_F_INDIRECT_DESC | 1);
        let info = g.ask(CMD_GET_CAPSET_INFO, 0, &[1, 0]);
        assert_eq!(info[0], RESP_OK_CAPSET_INFO);
        assert_eq!(info[6..8], [2, 2]);
        let capset = g.ask(CMD_GET_CAPSET, 0, &[2, 2]);
        assert_eq!((capset[0], capset.len()), (RESP_OK_CAPSET, 6 + info[8] as usize / 4));

        g.fine(CMD_CTX_CREATE, 1, &[0, 0]);
        // An 8x8 picture that is shown on the screen, and a surface to draw on it.
        g.fine(CMD_RESOURCE_CREATE_3D, 1, &[7, 2, 1, 2, 8, 8, 1, 1, 0, 0, 0, 0]);
        g.fine(CMD_RESOURCE_ATTACH_BACKING, 0, &[7, 1, PIXELS as u32, 0, 4096, 0]);
        g.fine(CMD_CTX_ATTACH_RESOURCE, 1, &[7, 0]);
        g.fine(0x0103, 0, &[0, 0, 8, 8, 0, 7]);
        let one = 1f32.to_bits();
        let clear = |red, blue| [7 | 8 << 16, 4, red, 0, blue, one, 0, 0, 0];
        let setup = [1 | 8 << 8 | 5 << 16, 9, 7, 1, 0, 0, 5 | 3 << 16, 1, 0, 9];
        let commands = [&setup[..], &clear(one, 0)].concat();
        g.fine(CMD_SUBMIT_3D, 1, &[&[commands.len() as u32 * 4, 0], &commands[..]].concat());
        assert_eq!(g.read_back(), 0xffff_0000, "blue comes first in this format");
        g.fine(CMD_RESOURCE_FLUSH, 0, &[0, 0, 8, 8, 7, 0]);
        let (width, height, screen) = g.device.display_handle().get_rgba_frame().unwrap();
        assert_eq!((width, height, &screen[..4]), (8, 8, &[255, 0, 0, 255][..]));

        // Only the part that has changed is taken over.
        g.fine(CMD_SUBMIT_3D, 1, &[&[36, 0], &clear(0, one)[..]].concat());
        g.fine(CMD_RESOURCE_FLUSH, 0, &[3, 2, 9, 1, 7, 0]);
        let (_, _, screen) = g.device.display_handle().get_rgba_frame().unwrap();
        let blue: Vec<usize> = (0..64).filter(|p| screen[p * 4..p * 4 + 4] == [0, 0, 255, 255]).collect();
        assert_eq!(blue, (19..24).collect::<Vec<_>>());
        g.fine(CMD_SUBMIT_3D, 1, &[&[36, 0], &clear(one, 0)[..]].concat());

        let saved = g.device.save_state();
        g.fine(CMD_SUBMIT_3D, 1, &[&[36, 0], &clear(0, one)[..]].concat());
        assert_eq!(g.read_back(), 0xff00_00ff);
        g.device.reset();
        assert_eq!(g.ask(CMD_SUBMIT_3D, 1, &[&[36, 0], &clear(0, one)[..]].concat())[0], RESP_ERR_UNSPEC);
        g.device.restore_state(&saved, &g.mem);
        assert_eq!(g.read_back(), 0xffff_0000, "the picture is back");
        let (_, _, screen) = g.device.display_handle().get_rgba_frame().unwrap();
        assert!(screen.as_chunks::<4>().0.iter().all(|p| *p == [255, 0, 0, 255]), "on the screen as well");
        g.fine(CMD_SUBMIT_3D, 1, &[&[36, 0], &clear(0, one)[..]].concat());
        assert_eq!(g.read_back(), 0xff00_00ff, "and the surface on it too");
        g.fine(CMD_RESOURCE_UNREF, 0, &[7, 0]);
    }
}
