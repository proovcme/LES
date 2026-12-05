//! Match the application's admission floor using native OS counters.
pub fn available() -> Result<u64, &'static str> {
    #[cfg(windows)]
    {
        #[repr(C)]
        struct Status {
            length: u32,
            load: u32,
            total: u64,
            available: u64,
            total_page: u64,
            available_page: u64,
            total_virtual: u64,
            available_virtual: u64,
            available_extended: u64,
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GlobalMemoryStatusEx(status: *mut Status) -> i32;
        }
        let mut value = Status {
            length: std::mem::size_of::<Status>() as u32,
            load: 0,
            total: 0,
            available: 0,
            total_page: 0,
            available_page: 0,
            total_virtual: 0,
            available_virtual: 0,
            available_extended: 0,
        };
        if unsafe { GlobalMemoryStatusEx(&mut value) } == 0 {
            return Err("MEMORY_STATUS_UNAVAILABLE");
        }
        Ok(value.available)
    }
    #[cfg(target_os = "linux")]
    {
        let value =
            std::fs::read_to_string("/proc/meminfo").map_err(|_| "MEMORY_STATUS_UNAVAILABLE")?;
        value
            .lines()
            .find_map(|v| v.strip_prefix("MemAvailable:"))
            .and_then(|v| v.split_whitespace().next())
            .and_then(|v| v.parse::<u64>().ok())
            .and_then(|v| v.checked_mul(1024))
            .ok_or("MEMORY_STATUS_UNAVAILABLE")
    }
    #[cfg(target_os = "macos")]
    {
        use std::{mem::MaybeUninit, sync::OnceLock};
        static HOST: OnceLock<libc::mach_port_t> = OnceLock::new();
        #[allow(deprecated)]
        let host = *HOST.get_or_init(|| unsafe { libc::mach_host_self() });
        let mut stats = MaybeUninit::<libc::vm_statistics64>::zeroed();
        let mut count = libc::HOST_VM_INFO64_COUNT;
        // The kernel fills this fixed-size structure and reports the number of words.
        let result = unsafe {
            libc::host_statistics64(
                host,
                libc::HOST_VM_INFO64,
                stats.as_mut_ptr().cast(),
                &mut count,
            )
        };
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        // Older kernels return only the prefix they implement.
        let required = std::mem::offset_of!(libc::vm_statistics64, external_page_count) + 4;
        if result != 0 || (count as usize) * 4 < required || page_size <= 0 {
            return Err("MEMORY_STATUS_UNAVAILABLE");
        }
        let stats = unsafe { stats.assume_init() };
        // Restrict the estimate to free and reclaimable file-backed inactive pages.
        let reclaimable = stats.inactive_count.min(stats.external_page_count);
        Ok((u64::from(stats.free_count) + u64::from(reclaimable)) * page_size as u64)
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        Err("MEMORY_STATUS_UNAVAILABLE")
    }
}
