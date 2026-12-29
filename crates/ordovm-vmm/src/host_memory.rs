//! Memory of the host computer.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostMemory {
    pub total_mib: usize,
    /// Physical memory that can be used without swapping.
    pub available_mib: usize,
    /// Memory that can still be allocated, page file included.
    pub allocatable_mib: usize,
}

/// `None` if the system does not tell.
pub fn host_memory() -> Option<HostMemory> {
    #[cfg(windows)]
    {
        #[repr(C)]
        struct MemoryStatusEx {
            length: u32,
            memory_load: u32,
            total_phys: u64,
            avail_phys: u64,
            total_page_file: u64,
            avail_page_file: u64,
            total_virtual: u64,
            avail_virtual: u64,
            avail_extended_virtual: u64,
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GlobalMemoryStatusEx(status: *mut MemoryStatusEx) -> i32;
        }
        // SAFETY: all fields are integers, for which zero is valid.
        let mut status: MemoryStatusEx = unsafe { std::mem::zeroed() };
        status.length = std::mem::size_of::<MemoryStatusEx>() as u32;
        // SAFETY: `status` is a correctly sized MEMORYSTATUSEX with `length` set.
        let ok = unsafe { GlobalMemoryStatusEx(&mut status) };
        (ok != 0).then(|| HostMemory {
            total_mib: (status.total_phys >> 20) as usize,
            available_mib: (status.avail_phys >> 20) as usize,
            allocatable_mib: (status.avail_page_file >> 20) as usize,
        })
    }
    #[cfg(not(windows))]
    {
        let text = std::fs::read_to_string("/proc/meminfo").ok()?;
        let field = |name: &str| -> Option<usize> {
            let line = text.lines().find(|l| l.starts_with(name))?;
            Some(line.split_whitespace().nth(1)?.parse::<usize>().ok()? / 1024)
        };
        let available = field("MemAvailable:")?;
        Some(HostMemory {
            total_mib: field("MemTotal:")?,
            available_mib: available,
            allocatable_mib: available + field("SwapFree:").unwrap_or(0),
        })
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn host_memory_is_plausible() {
        let m = super::host_memory().expect("host memory");
        assert!(m.total_mib >= 512 && m.available_mib <= m.total_mib && m.allocatable_mib > 0, "{m:?}");
    }
}
