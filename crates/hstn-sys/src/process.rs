use std::io;
use std::process::{Child, ExitStatus};

#[derive(Debug)]
pub struct ChildResult {
    pub status: ExitStatus,
    pub max_rss_bytes: u64,
}

pub fn wait_with_maxrss(child: Child) -> io::Result<ChildResult> {
    #[cfg(unix)]
    {
        unix_wait_with_maxrss(child)
    }
    #[cfg(windows)]
    {
        windows_wait_with_maxrss(child)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let mut child = child;
        let status = child.wait()?;
        Ok(ChildResult {
            status,
            max_rss_bytes: 0,
        })
    }
}

#[cfg(unix)]
fn unix_wait_with_maxrss(child: Child) -> io::Result<ChildResult> {
    use std::os::unix::process::ExitStatusExt;

    let pid = child.id() as libc::pid_t;
    let mut raw_status: libc::c_int = 0;
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    loop {
        let rc = unsafe { libc::wait4(pid, &mut raw_status, 0, &mut usage) };
        if rc == pid {
            break;
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
    let raw_rss = usage.ru_maxrss.max(0) as u64;
    #[cfg(target_os = "macos")]
    let max_rss_bytes = raw_rss;
    #[cfg(not(target_os = "macos"))]
    let max_rss_bytes = raw_rss.saturating_mul(1024);

    Ok(ChildResult {
        status: ExitStatus::from_raw(raw_status),
        max_rss_bytes,
    })
}

#[cfg(windows)]
fn windows_wait_with_maxrss(mut child: Child) -> io::Result<ChildResult> {
    use std::os::windows::io::AsRawHandle;

    #[repr(C)]
    struct ProcessMemoryCounters {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
    }

    #[link(name = "psapi")]
    unsafe extern "system" {
        fn GetProcessMemoryInfo(
            process: *mut core::ffi::c_void,
            counters: *mut ProcessMemoryCounters,
            cb: u32,
        ) -> i32;
    }

    let status = child.wait()?;
    let mut counters = ProcessMemoryCounters {
        cb: std::mem::size_of::<ProcessMemoryCounters>() as u32,
        page_fault_count: 0,
        peak_working_set_size: 0,
        working_set_size: 0,
        quota_peak_paged_pool_usage: 0,
        quota_paged_pool_usage: 0,
        quota_peak_non_paged_pool_usage: 0,
        quota_non_paged_pool_usage: 0,
        pagefile_usage: 0,
        peak_pagefile_usage: 0,
    };
    let ok = unsafe {
        GetProcessMemoryInfo(
            child.as_raw_handle(),
            &mut counters,
            std::mem::size_of::<ProcessMemoryCounters>() as u32,
        )
    };
    let max_rss_bytes = if ok != 0 {
        counters.peak_working_set_size as u64
    } else {
        0
    };
    Ok(ChildResult {
        status,
        max_rss_bytes,
    })
}
