//! What this process costs the host computer.

use serde::{Deserialize, Serialize};

/// Processor time a thread has used since it started.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadLoad {
    pub id: u32,
    /// Empty for threads without a name.
    pub name: String,
    pub cpu_us: u64,
}

/// All threads of this process; empty if the system does not tell.
pub fn thread_loads() -> Vec<ThreadLoad> {
    imp::thread_loads()
}

/// Physical memory this process occupies right now, in MiB.
pub fn resident_memory_mib() -> Option<usize> {
    imp::resident_memory_mib()
}

/// Memory reserved for this process alone, in MiB. It need not be in use yet.
pub fn private_memory_mib() -> Option<usize> {
    imp::private_memory_mib()
}

#[cfg(windows)]
mod imp {
    use super::ThreadLoad;
    use std::ffi::c_void;

    type Handle = *mut c_void;

    #[repr(C)]
    struct ThreadEntry32 {
        size: u32,
        usage: u32,
        thread_id: u32,
        owner_process_id: u32,
        base_priority: i32,
        delta_priority: i32,
        flags: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct ProcessMemoryCountersEx {
        size: u32,
        page_faults: u32,
        /// Peak and current working set, pool sizes, page file use, in this order.
        sizes: [usize; 8],
        private_usage: usize,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateToolhelp32Snapshot(flags: u32, process: u32) -> Handle;
        fn Thread32First(snapshot: Handle, entry: *mut ThreadEntry32) -> i32;
        fn Thread32Next(snapshot: Handle, entry: *mut ThreadEntry32) -> i32;
        fn OpenThread(access: u32, inherit: i32, id: u32) -> Handle;
        fn CloseHandle(handle: Handle) -> i32;
        fn GetThreadTimes(thread: Handle, created: *mut u64, exited: *mut u64, kernel: *mut u64, user: *mut u64) -> i32;
        fn GetThreadDescription(thread: Handle, text: *mut *mut u16) -> i32;
        fn LocalFree(memory: *mut c_void) -> *mut c_void;
        fn GetCurrentProcess() -> Handle;
        fn K32GetProcessMemoryInfo(process: Handle, counters: *mut ProcessMemoryCountersEx, size: u32) -> i32;
    }

    pub fn thread_loads() -> Vec<ThreadLoad> {
        const TH32CS_SNAPTHREAD: u32 = 4;
        const THREAD_QUERY_LIMITED_INFORMATION: u32 = 0x800;
        let mut out = Vec::new();
        // SAFETY: plain calls with correctly sized structures; every handle is closed once.
        unsafe {
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
            if snapshot as isize == -1 {
                return out;
            }
            let mut entry: ThreadEntry32 = std::mem::zeroed();
            entry.size = std::mem::size_of::<ThreadEntry32>() as u32;
            let mut more = Thread32First(snapshot, &mut entry);
            while more != 0 {
                if entry.owner_process_id == std::process::id() {
                    let thread = OpenThread(THREAD_QUERY_LIMITED_INFORMATION, 0, entry.thread_id);
                    if !thread.is_null() {
                        let (mut created, mut exited, mut kernel, mut user) = (0, 0, 0, 0);
                        if GetThreadTimes(thread, &mut created, &mut exited, &mut kernel, &mut user) != 0 {
                            out.push(ThreadLoad {
                                id: entry.thread_id,
                                name: description(thread),
                                cpu_us: (kernel + user) / 10,
                            });
                        }
                        CloseHandle(thread);
                    }
                }
                more = Thread32Next(snapshot, &mut entry);
            }
            CloseHandle(snapshot);
        }
        out
    }

    unsafe fn description(thread: Handle) -> String {
        let mut text: *mut u16 = std::ptr::null_mut();
        // SAFETY: on success `text` is a zero-terminated string that LocalFree releases.
        unsafe {
            if GetThreadDescription(thread, &mut text) < 0 || text.is_null() {
                return String::new();
            }
            let len = (0..).take_while(|&i| *text.add(i) != 0).count();
            let name = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
            LocalFree(text.cast());
            name
        }
    }

    fn memory_counters() -> Option<ProcessMemoryCountersEx> {
        let size = std::mem::size_of::<ProcessMemoryCountersEx>() as u32;
        let mut counters = ProcessMemoryCountersEx { size, ..Default::default() };
        // SAFETY: `counters` is a correctly sized PROCESS_MEMORY_COUNTERS_EX.
        let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, size) };
        (ok != 0).then_some(counters)
    }

    pub fn private_memory_mib() -> Option<usize> {
        Some(memory_counters()?.private_usage >> 20)
    }

    pub fn resident_memory_mib() -> Option<usize> {
        Some(memory_counters()?.sizes[1] >> 20)
    }
}

#[cfg(not(windows))]
mod imp {
    use super::ThreadLoad;

    pub fn thread_loads() -> Vec<ThreadLoad> {
        let Ok(tasks) = std::fs::read_dir("/proc/self/task") else { return Vec::new() };
        tasks
            .flatten()
            .filter_map(|task| {
                let id = task.file_name().to_str()?.parse().ok()?;
                let name = std::fs::read_to_string(task.path().join("comm")).ok()?;
                // Nanoseconds on the CPU, waiting time, time slices.
                let stat = std::fs::read_to_string(task.path().join("schedstat")).ok()?;
                let cpu_ns: u64 = stat.split_whitespace().next()?.parse().ok()?;
                Some(ThreadLoad { id, name: name.trim().into(), cpu_us: cpu_ns / 1000 })
            })
            .collect()
    }

    fn status_mib(field: &str) -> Option<usize> {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        let line = status.lines().find(|l| l.starts_with(field))?;
        Some(line.split_whitespace().nth(1)?.parse::<usize>().ok()? / 1024)
    }

    pub fn private_memory_mib() -> Option<usize> {
        status_mib("RssAnon:")
    }

    pub fn resident_memory_mib() -> Option<usize> {
        status_mib("VmRSS:")
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    #[test]
    fn busy_threads_show_up_by_name() {
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
        let busy = std::thread::Builder::new()
            .name("busy-test".into())
            .spawn(move || while stopped.try_recv().is_err() {})
            .unwrap();
        let used = || super::thread_loads().into_iter().find(|t| t.name == "busy-test").map_or(0, |t| t.cpu_us);
        let deadline = Instant::now() + Duration::from_secs(10);
        while used() < 30_000 {
            assert!(Instant::now() < deadline, "{:?}", super::thread_loads());
            std::thread::sleep(Duration::from_millis(20));
        }
        stop.send(()).unwrap();
        busy.join().unwrap();
        assert!(super::private_memory_mib().is_some());
        assert!(super::resident_memory_mib().is_some_and(|mib| mib > 0));
    }
}
