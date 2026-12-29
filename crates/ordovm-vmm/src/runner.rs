//! Always-on vCPU execution threads.
//!
//! Every vCPU (BSP and APs) runs on its own thread for the whole lifetime of a `MicroVm`,
//! so the guest keeps executing between host API calls (timers, networking, rendering)
//! and SMP guests never wait on a frozen CPU. A small device-poller thread pumps
//! host-originated events (console RX, input, delayed network frames) into the guest.
//!
//! Host operations that need a consistent view of guest state (snapshot capture/restore,
//! register access, kernel loading) call [`VcpuRunner::pause`], which cancels every vCPU
//! and waits until all participants are parked.

use ordovm_dev::bus::SharedDeviceBus;
use ordovm_hv::{HvError, VcpuBackend, VcpuExit, VmControl};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tracing::{debug, warn};

/// How long `pause` waits for all vCPUs to park before giving up.
const PAUSE_TIMEOUT: Duration = Duration::from_secs(5);
/// Period of the host-event poller while there are events.
const POLL_INTERVAL: Duration = Duration::from_millis(2);
/// Period once nothing has happened for [`POLL_BUSY`]. Senders of events kick the VM, so this
/// only catches what could not be delivered then.
const POLL_INTERVAL_QUIET: Duration = Duration::from_millis(20);
const POLL_BUSY: Duration = Duration::from_millis(100);

/// Why the boot processor stopped executing on its own.
#[derive(Debug)]
pub enum BspStop {
    Halt,
    Shutdown { reason: String, rip: u64 },
    Error(HvError),
}

struct State {
    /// One entry per vCPU plus a final entry for the device poller.
    parked: Vec<bool>,
    bsp_stop: Option<BspStop>,
}

struct Shared {
    want_run: AtomicBool,
    stop: AtomicBool,
    /// vCPUs that stopped themselves (HLT without LAPIC, shutdown, error) until cleared.
    halted: Vec<AtomicBool>,
    exits: AtomicU64,
    state: Mutex<State>,
    cv: Condvar,
}

impl Shared {
    fn notify(&self) {
        let _guard = self.state.lock().unwrap();
        self.cv.notify_all();
    }

    /// Park participant `idx` until `runnable()` holds or the runner stops.
    fn park_until(&self, idx: usize, runnable: impl Fn(&Shared) -> bool) {
        let mut st = self.state.lock().unwrap();
        st.parked[idx] = true;
        self.cv.notify_all();
        while !runnable(self) && !self.stop.load(Ordering::Acquire) {
            st = self.cv.wait(st).unwrap();
        }
        st.parked[idx] = false;
    }
}

pub struct VcpuRunner {
    vcpus: Vec<Arc<Mutex<Box<dyn VcpuBackend>>>>,
    shared: Arc<Shared>,
    control: Arc<dyn VmControl>,
    bus: SharedDeviceBus,
    threads: Vec<JoinHandle<()>>,
}

impl VcpuRunner {
    pub fn new(
        vcpus: Vec<Box<dyn VcpuBackend>>,
        control: Arc<dyn VmControl>,
        bus: SharedDeviceBus,
    ) -> Self {
        let n = vcpus.len();
        Self {
            vcpus: vcpus.into_iter().map(|v| Arc::new(Mutex::new(v))).collect(),
            shared: Arc::new(Shared {
                want_run: AtomicBool::new(false),
                stop: AtomicBool::new(false),
                halted: (0..n).map(|_| AtomicBool::new(false)).collect(),
                exits: AtomicU64::new(0),
                state: Mutex::new(State {
                    parked: vec![false; n + 1],
                    bsp_stop: None,
                }),
                cv: Condvar::new(),
            }),
            control,
            bus,
            threads: Vec::new(),
        }
    }

    pub fn vcpu_count(&self) -> usize {
        self.vcpus.len()
    }

    /// Lock vCPU `idx` for register access. Callers must [`pause`](Self::pause) first,
    /// otherwise this blocks until the vCPU's current run slice ends.
    pub fn vcpu(&self, idx: usize) -> MutexGuard<'_, Box<dyn VcpuBackend>> {
        self.vcpus[idx].lock().unwrap()
    }

    pub fn is_running(&self) -> bool {
        self.shared.want_run.load(Ordering::Acquire)
    }

    /// `false` until the vCPUs were started for the first time.
    pub fn has_run(&self) -> bool {
        !self.threads.is_empty()
    }

    /// Total VM exits handled since creation.
    pub fn exits(&self) -> u64 {
        self.shared.exits.load(Ordering::Relaxed)
    }

    /// Start (or continue) executing all vCPUs, spawning their threads on first use.
    pub fn start(&mut self) {
        if self.threads.is_empty() {
            self.spawn_threads();
        }
        self.resume();
    }

    /// Continue execution after [`pause`](Self::pause). No-op before [`start`](Self::start).
    pub fn resume(&self) {
        if self.threads.is_empty() {
            return;
        }
        self.shared.want_run.store(true, Ordering::Release);
        self.shared.notify();
    }

    /// Stop all vCPUs and the device poller and wait until every one of them is parked.
    pub fn pause(&self) -> Result<(), String> {
        self.shared.want_run.store(false, Ordering::Release);
        if self.threads.is_empty() {
            return Ok(());
        }
        let deadline = Instant::now() + PAUSE_TIMEOUT;
        let mut st = self.shared.state.lock().unwrap();
        loop {
            let pending: Vec<usize> = st
                .parked
                .iter()
                .enumerate()
                .filter(|(_, parked)| !**parked)
                .map(|(i, _)| i)
                .collect();
            if pending.is_empty() {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(format!("vCPU threads {pending:?} did not pause within {PAUSE_TIMEOUT:?}"));
            }
            // Cancellation may not be sticky on every backend, so keep re-issuing it.
            for &i in &pending {
                if i < self.vcpus.len() {
                    let _ = self.control.cancel_vcpu(i as u32);
                }
            }
            st = self.shared.cv.wait_timeout(st, Duration::from_millis(2)).unwrap().0;
        }
    }

    /// Forget self-stops (HLT/shutdown/error) so every vCPU runs again on the next resume.
    pub fn clear_stops(&self) {
        for h in &self.shared.halted {
            h.store(false, Ordering::Release);
        }
        self.shared.state.lock().unwrap().bsp_stop = None;
        self.shared.notify();
    }

    pub fn has_bsp_stop(&self) -> bool {
        self.shared.state.lock().unwrap().bsp_stop.is_some()
    }

    pub fn take_bsp_stop(&self) -> Option<BspStop> {
        self.shared.state.lock().unwrap().bsp_stop.take()
    }

    /// Wait up to `timeout` for a runner event (vCPU stop, park, ...).
    pub fn wait_event(&self, timeout: Duration) {
        let st = self.shared.state.lock().unwrap();
        let _ = self.shared.cv.wait_timeout(st, timeout).unwrap();
    }

    /// Pump host events into the guest now and nudge the BSP out of its current run slice.
    pub fn kick(&self) {
        self.bus.poll_host_events();
        let _ = self.control.cancel_vcpu(0);
    }

    fn spawn_threads(&mut self) {
        for (idx, vcpu) in self.vcpus.iter().enumerate() {
            let vcpu = Arc::clone(vcpu);
            let bus = self.bus.clone();
            let shared = Arc::clone(&self.shared);
            let handle = std::thread::Builder::new()
                .name(format!("ordovm-vcpu{idx}"))
                .spawn(move || vcpu_thread(idx, vcpu, bus, shared))
                .expect("spawn vCPU thread");
            self.threads.push(handle);
        }
        let poller_idx = self.vcpus.len();
        let bus = self.bus.clone();
        let shared = Arc::clone(&self.shared);
        let handle = std::thread::Builder::new()
            .name("ordovm-devpoll".into())
            .spawn(move || poller_thread(poller_idx, bus, shared))
            .expect("spawn device poller thread");
        self.threads.push(handle);
    }
}

impl Drop for VcpuRunner {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        self.shared.want_run.store(false, Ordering::Release);
        self.shared.notify();
        let deadline = Instant::now() + PAUSE_TIMEOUT;
        while self.threads.iter().any(|t| !t.is_finished()) && Instant::now() < deadline {
            for i in 0..self.vcpus.len() {
                let _ = self.control.cancel_vcpu(i as u32);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        for t in self.threads.drain(..) {
            if t.is_finished() {
                let _ = t.join();
            } else {
                warn!("vCPU thread did not exit in time; detaching it");
            }
        }
    }
}

fn vcpu_thread(
    idx: usize,
    vcpu: Arc<Mutex<Box<dyn VcpuBackend>>>,
    mut bus: SharedDeviceBus,
    sh: Arc<Shared>,
) {
    let runnable = move |s: &Shared| {
        s.want_run.load(Ordering::Acquire) && !s.halted[idx].load(Ordering::Acquire)
    };
    loop {
        if sh.stop.load(Ordering::Acquire) {
            break;
        }
        if !runnable(&sh) {
            sh.park_until(idx, runnable);
            continue;
        }
        let result = {
            let mut v = vcpu.lock().unwrap();
            v.run_once(&mut bus)
        };
        let stop = match result {
            Ok(VcpuExit::Continue | VcpuExit::ApicEoi { .. }) => {
                sh.exits.fetch_add(1, Ordering::Relaxed);
                None
            }
            Ok(VcpuExit::Canceled) => {
                if idx == 0 {
                    // Cancellations from device wake callbacks mean host events are waiting.
                    bus.poll_host_events();
                }
                None
            }
            Ok(VcpuExit::Halt) => {
                sh.exits.fetch_add(1, Ordering::Relaxed);
                Some(BspStop::Halt)
            }
            Ok(VcpuExit::Shutdown { reason, rip }) => Some(BspStop::Shutdown { reason, rip }),
            Err(e) => Some(BspStop::Error(e)),
        };
        if let Some(stop) = stop {
            sh.halted[idx].store(true, Ordering::Release);
            let mut st = sh.state.lock().unwrap();
            if idx == 0 {
                st.bsp_stop = Some(stop);
            } else {
                match stop {
                    BspStop::Halt => debug!("AP vCPU {idx} halted"),
                    other => warn!("AP vCPU {idx} stopped: {other:?}"),
                }
            }
            sh.cv.notify_all();
        }
    }
    let mut st = sh.state.lock().unwrap();
    st.parked[idx] = true;
    sh.cv.notify_all();
}

fn poller_thread(idx: usize, bus: SharedDeviceBus, sh: Arc<Shared>) {
    let runnable = |s: &Shared| s.want_run.load(Ordering::Acquire);
    let mut busy_at = Instant::now();
    loop {
        if sh.stop.load(Ordering::Acquire) {
            break;
        }
        if !runnable(&sh) {
            sh.park_until(idx, runnable);
            continue;
        }
        if bus.poll_host_events() {
            busy_at = Instant::now();
        }
        let quiet = busy_at.elapsed() > POLL_BUSY;
        std::thread::sleep(if quiet { POLL_INTERVAL_QUIET } else { POLL_INTERVAL });
    }
    let mut st = sh.state.lock().unwrap();
    st.parked[idx] = true;
    sh.cv.notify_all();
}
