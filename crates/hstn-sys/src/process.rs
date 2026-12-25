use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};

pub fn prepend_env_search_dirs(current: Option<&OsStr>, dirs: &[PathBuf]) -> io::Result<OsString> {
    let mut entries: Vec<PathBuf> = Vec::new();
    for dir in dirs {
        if !dir.as_os_str().is_empty() && !entries.contains(dir) {
            entries.push(dir.clone());
        }
    }
    if let Some(raw) = current {
        for existing in std::env::split_paths(raw) {
            if !existing.as_os_str().is_empty() && !entries.contains(&existing) {
                entries.push(existing);
            }
        }
    }
    std::env::join_paths(entries).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))
}

pub fn configure_driver_environment(cmd: &mut Command, sysroot: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        let extra = [sysroot.join("bin"), sysroot.join("lib")];
        let joined = prepend_env_search_dirs(std::env::var_os("PATH").as_deref(), &extra)?;
        cmd.env("PATH", joined);
    }
    #[cfg(target_os = "linux")]
    {
        let extra = [sysroot.join("lib")];
        let joined =
            prepend_env_search_dirs(std::env::var_os("LD_LIBRARY_PATH").as_deref(), &extra)?;
        cmd.env("LD_LIBRARY_PATH", joined);
    }
    #[cfg(target_os = "macos")]
    {
        let extra = [sysroot.join("lib")];
        let joined =
            prepend_env_search_dirs(std::env::var_os("DYLD_LIBRARY_PATH").as_deref(), &extra)?;
        cmd.env("DYLD_LIBRARY_PATH", joined);
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = (cmd, sysroot);
    }
    Ok(())
}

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
    let _forwarding = signal_forward::SignalForward::start(pid)?;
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

#[cfg(unix)]
mod signal_forward {
    use std::io;
    use std::sync::atomic::{AtomicI32, Ordering};
    use std::sync::{Mutex, MutexGuard, PoisonError};

    const FORWARDED_SIGNALS: [libc::c_int; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];
    const MAX_CHILDREN: usize = 64;

    static CHILDREN: [AtomicI32; MAX_CHILDREN] = [const { AtomicI32::new(0) }; MAX_CHILDREN];
    static INSTALLED: Mutex<Option<Installed>> = Mutex::new(None);

    struct Installed {
        waiters: usize,
        previous: [libc::sigaction; FORWARDED_SIGNALS.len()],
    }

    pub(super) struct SignalForward {
        child: &'static AtomicI32,
    }

    impl SignalForward {
        pub(super) fn start(pid: libc::pid_t) -> io::Result<Self> {
            let mut installed = lock_installed();
            let child = CHILDREN
                .iter()
                .find(|slot| {
                    slot.compare_exchange(0, pid, Ordering::SeqCst, Ordering::SeqCst)
                        .is_ok()
                })
                .ok_or_else(|| io::Error::other("too many concurrently waited children"))?;
            match installed.as_mut() {
                Some(state) => state.waiters += 1,
                None => match install_handlers() {
                    Ok(previous) => {
                        *installed = Some(Installed {
                            waiters: 1,
                            previous,
                        });
                    }
                    Err(err) => {
                        child.store(0, Ordering::SeqCst);
                        return Err(err);
                    }
                },
            }
            Ok(Self { child })
        }
    }

    impl Drop for SignalForward {
        fn drop(&mut self) {
            self.child.store(0, Ordering::SeqCst);
            let mut installed = lock_installed();
            if let Some(state) = installed.as_mut() {
                state.waiters -= 1;
                if state.waiters == 0 {
                    restore_handlers(&state.previous);
                    *installed = None;
                }
            }
        }
    }

    fn lock_installed() -> MutexGuard<'static, Option<Installed>> {
        INSTALLED.lock().unwrap_or_else(PoisonError::into_inner)
    }

    extern "C" fn forward_signal(signal: libc::c_int) {
        for slot in &CHILDREN {
            let pid = slot.load(Ordering::SeqCst);
            if pid > 0 {
                unsafe {
                    libc::kill(pid, signal);
                }
            }
        }
    }

    fn install_handlers() -> io::Result<[libc::sigaction; FORWARDED_SIGNALS.len()]> {
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_sigaction = forward_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
        action.sa_flags = libc::SA_RESTART;
        unsafe {
            libc::sigemptyset(&mut action.sa_mask);
        }
        let mut previous: [libc::sigaction; FORWARDED_SIGNALS.len()] =
            unsafe { std::mem::zeroed() };
        for (index, signal) in FORWARDED_SIGNALS.iter().enumerate() {
            if unsafe { libc::sigaction(*signal, &action, &mut previous[index]) } != 0 {
                let err = io::Error::last_os_error();
                restore_handlers(&previous[..index]);
                return Err(err);
            }
        }
        Ok(previous)
    }

    fn restore_handlers(previous: &[libc::sigaction]) {
        for (signal, action) in FORWARDED_SIGNALS.iter().zip(previous) {
            unsafe {
                libc::sigaction(*signal, action, std::ptr::null_mut());
            }
        }
    }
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
    if ok == 0 {
        let err = io::Error::last_os_error();
        return Err(io::Error::new(
            err.kind(),
            format!("GetProcessMemoryInfo failed: {err}"),
        ));
    }
    Ok(ChildResult {
        status,
        max_rss_bytes: counters.peak_working_set_size as u64,
    })
}
