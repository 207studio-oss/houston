use std::io;
use std::path::{Component, Path, PathBuf};

use hstn_core::MemoryPressure;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemorySnapshot {
    pub total_bytes: u64,
    pub limit_bytes: Option<u64>,
    pub available_bytes: u64,
    pub swap_used_bytes: u64,
    pub pressure: MemoryPressure,
}

pub fn memory_snapshot() -> io::Result<MemorySnapshot> {
    #[cfg(target_os = "macos")]
    {
        macos_snapshot()
    }
    #[cfg(target_os = "linux")]
    {
        linux_snapshot()
    }
    #[cfg(windows)]
    {
        windows_snapshot()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "memory snapshot unsupported on this platform",
        ))
    }
}

pub fn parse_linux_meminfo(text: &str) -> Option<(u64, u64, u64)> {
    let mut total_kib = None;
    let mut avail_kib = None;
    let mut swap_total_kib = 0u64;
    let mut swap_free_kib = 0u64;
    for line in text.lines() {
        let Some((k, rest)) = line.split_once(':') else {
            continue;
        };
        let val = rest
            .split_whitespace()
            .next()
            .and_then(|s| s.parse::<u64>().ok());
        match (k, val) {
            ("MemTotal", Some(v)) => total_kib = Some(v),
            ("MemAvailable", Some(v)) => avail_kib = Some(v),
            ("SwapTotal", Some(v)) => swap_total_kib = v,
            ("SwapFree", Some(v)) => swap_free_kib = v,
            _ => {}
        }
    }
    let total = total_kib?.saturating_mul(1024);
    let avail = avail_kib?.saturating_mul(1024);
    let swap_used = swap_total_kib
        .saturating_sub(swap_free_kib)
        .saturating_mul(1024);
    Some((total, avail, swap_used))
}

pub fn parse_linux_psi(text: &str) -> MemoryPressure {
    let mut some_avg10 = 0.0f64;
    let mut full_avg10 = 0.0f64;
    for line in text.lines() {
        let avg10 = line
            .split_whitespace()
            .find_map(|tok| tok.strip_prefix("avg10="))
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(0.0);
        if line.starts_with("some ") {
            some_avg10 = avg10;
        } else if line.starts_with("full ") {
            full_avg10 = avg10;
        }
    }
    if full_avg10 >= 5.0 || some_avg10 >= 30.0 {
        MemoryPressure::Critical
    } else if some_avg10 >= 10.0 {
        MemoryPressure::Warn
    } else {
        MemoryPressure::Normal
    }
}

pub fn parse_cgroup_limit(text: &str) -> io::Result<Option<u64>> {
    match text.trim() {
        "max" => Ok(None),
        bytes => parse_cgroup_bytes(bytes).map(Some),
    }
}

pub fn parse_cgroup_bytes(text: &str) -> io::Result<u64> {
    text.trim().parse::<u64>().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unparseable cgroup byte count {text:?}"),
        )
    })
}

pub fn parse_cgroup_inactive_file(memory_stat: &str) -> io::Result<u64> {
    memory_stat
        .lines()
        .find_map(|line| line.strip_prefix("inactive_file "))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "cgroup memory.stat has no inactive_file",
            )
        })
        .and_then(parse_cgroup_bytes)
}

pub fn cgroup_v2_dirs(mount: &Path, proc_self_cgroup: &str) -> io::Result<Vec<PathBuf>> {
    let Some(cgroup) = proc_self_cgroup
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
    else {
        return Ok(Vec::new());
    };
    let relative = Path::new(cgroup)
        .strip_prefix("/")
        .ok()
        .filter(|rel| rel.components().all(|c| matches!(c, Component::Normal(_))))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("cgroup v2 path {cgroup:?} is not rooted in this namespace"),
            )
        })?;
    let depth = relative.components().count();
    Ok(mount
        .join(relative)
        .ancestors()
        .take(depth + 1)
        .map(Path::to_path_buf)
        .collect())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CgroupMemoryLevel {
    pub max_bytes: u64,
    pub current_bytes: u64,
    pub inactive_file_bytes: u64,
}

impl CgroupMemoryLevel {
    pub fn available_bytes(&self) -> u64 {
        self.max_bytes
            .saturating_sub(self.current_bytes.saturating_sub(self.inactive_file_bytes))
    }
}

pub fn cgroup_memory_bounds(
    levels: &[CgroupMemoryLevel],
    host_available_bytes: u64,
) -> (Option<u64>, u64) {
    let limit_bytes = levels.iter().map(|level| level.max_bytes).min();
    let available_bytes = levels
        .iter()
        .map(CgroupMemoryLevel::available_bytes)
        .fold(host_available_bytes, u64::min);
    (limit_bytes, available_bytes)
}

#[cfg(target_os = "macos")]
fn macos_snapshot() -> io::Result<MemorySnapshot> {
    Ok(MemorySnapshot {
        total_bytes: sysctl_u64("hw.memsize")?,
        limit_bytes: None,
        available_bytes: macos_reclaimable_bytes()?,
        swap_used_bytes: macos_swap_used_bytes()?,
        pressure: macos_pressure_level(sysctl_i32("kern.memorystatus_vm_pressure_level")?),
    })
}

#[cfg(target_os = "macos")]
fn macos_pressure_level(level: libc::c_int) -> MemoryPressure {
    if level >= 4 {
        MemoryPressure::Critical
    } else if level >= 2 {
        MemoryPressure::Warn
    } else {
        MemoryPressure::Normal
    }
}

#[cfg(target_os = "macos")]
fn query_error(query: &str, err: io::Error) -> io::Error {
    io::Error::new(err.kind(), format!("{query} failed: {err}"))
}

#[cfg(target_os = "macos")]
fn sysctl_read<T>(key: &str, value: &mut T) -> io::Result<()> {
    use std::ffi::CString;
    let name = CString::new(key).map_err(|err| query_error(key, err.into()))?;
    let mut len = std::mem::size_of::<T>();
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            (value as *mut T).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        let err = io::Error::last_os_error();
        return Err(query_error(&format!("sysctl {key}"), err));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn sysctl_u64(key: &str) -> io::Result<u64> {
    let mut val = 0u64;
    sysctl_read(key, &mut val)?;
    Ok(val)
}

#[cfg(target_os = "macos")]
fn sysctl_i32(key: &str) -> io::Result<libc::c_int> {
    let mut val: libc::c_int = 0;
    sysctl_read(key, &mut val)?;
    Ok(val)
}

#[cfg(target_os = "macos")]
#[allow(deprecated)]
fn macos_reclaimable_bytes() -> io::Result<u64> {
    let mut stats: libc::vm_statistics64 = unsafe { std::mem::zeroed() };
    let mut count = libc::HOST_VM_INFO64_COUNT;
    let rc = unsafe {
        libc::host_statistics64(
            libc::mach_host_self(),
            libc::HOST_VM_INFO64,
            (&raw mut stats).cast(),
            &mut count,
        )
    };
    if rc != libc::KERN_SUCCESS {
        return Err(io::Error::other(format!(
            "host_statistics64 HOST_VM_INFO64 failed: kern_return {rc}"
        )));
    }
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if page <= 0 {
        let err = io::Error::last_os_error();
        return Err(query_error("sysconf _SC_PAGESIZE", err));
    }
    let pages = (stats.free_count as u64)
        .saturating_add(stats.purgeable_count as u64)
        .saturating_add((stats.inactive_count as u64).min(stats.external_page_count as u64));
    Ok(pages.saturating_mul(page as u64))
}

#[cfg(target_os = "macos")]
fn macos_swap_used_bytes() -> io::Result<u64> {
    let mut usage: libc::xsw_usage = unsafe { std::mem::zeroed() };
    sysctl_read("vm.swapusage", &mut usage)?;
    Ok(usage.xsu_used)
}

#[cfg(target_os = "linux")]
fn linux_snapshot() -> io::Result<MemorySnapshot> {
    let meminfo = std::fs::read_to_string("/proc/meminfo")?;
    let (total_bytes, host_available_bytes, swap_used_bytes) = parse_linux_meminfo(&meminfo)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "unparseable /proc/meminfo"))?;
    let cgroup_dirs = match read_if_present(Path::new("/proc/self/cgroup"))? {
        Some(text) => cgroup_v2_dirs(Path::new("/sys/fs/cgroup"), &text)?,
        None => Vec::new(),
    };
    let mut levels = Vec::new();
    for dir in &cgroup_dirs {
        if let Some(level) = linux_cgroup_level(dir)? {
            levels.push(level);
        }
    }
    let (limit_bytes, available_bytes) = cgroup_memory_bounds(&levels, host_available_bytes);
    let mut pressure = linux_pressure(Path::new("/proc/pressure/memory"))?;
    if let Some(leaf) = cgroup_dirs.first() {
        pressure = pressure.max(linux_pressure(&leaf.join("memory.pressure"))?);
    }
    Ok(MemorySnapshot {
        total_bytes,
        limit_bytes,
        available_bytes,
        swap_used_bytes,
        pressure,
    })
}

#[cfg(target_os = "linux")]
fn read_if_present(path: &Path) -> io::Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

#[cfg(target_os = "linux")]
fn linux_cgroup_level(dir: &Path) -> io::Result<Option<CgroupMemoryLevel>> {
    let Some(max_text) = read_if_present(&dir.join("memory.max"))? else {
        return Ok(None);
    };
    let Some(max_bytes) = parse_cgroup_limit(&max_text)? else {
        return Ok(None);
    };
    Ok(Some(CgroupMemoryLevel {
        max_bytes,
        current_bytes: parse_cgroup_bytes(&std::fs::read_to_string(dir.join("memory.current"))?)?,
        inactive_file_bytes: parse_cgroup_inactive_file(&std::fs::read_to_string(
            dir.join("memory.stat"),
        )?)?,
    }))
}

#[cfg(target_os = "linux")]
fn linux_pressure(path: &Path) -> io::Result<MemoryPressure> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(parse_linux_psi(&text)),
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::Unsupported
            ) =>
        {
            Ok(MemoryPressure::Normal)
        }
        Err(err) => Err(err),
    }
}

#[cfg(windows)]
fn windows_snapshot() -> io::Result<MemorySnapshot> {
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
    unsafe extern "system" {
        fn GlobalMemoryStatusEx(status: *mut MemoryStatusEx) -> i32;
    }
    let mut st = MemoryStatusEx {
        length: std::mem::size_of::<MemoryStatusEx>() as u32,
        memory_load: 0,
        total_phys: 0,
        avail_phys: 0,
        total_page_file: 0,
        avail_page_file: 0,
        total_virtual: 0,
        avail_virtual: 0,
        avail_extended_virtual: 0,
    };
    if unsafe { GlobalMemoryStatusEx(&mut st) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let pressure = if st.memory_load >= 92 {
        MemoryPressure::Critical
    } else if st.memory_load >= 85 {
        MemoryPressure::Warn
    } else {
        MemoryPressure::Normal
    };
    let commit_used = st.total_page_file.saturating_sub(st.avail_page_file);
    let phys_used = st.total_phys.saturating_sub(st.avail_phys);
    Ok(MemorySnapshot {
        total_bytes: st.total_phys,
        limit_bytes: None,
        available_bytes: st.avail_phys,
        swap_used_bytes: commit_used.saturating_sub(phys_used),
        pressure,
    })
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    #[test]
    fn failed_sysctl_is_an_error_naming_the_query() {
        for err in [
            sysctl_u64("hstn.no_such_u64").unwrap_err(),
            sysctl_i32("hstn.no_such_i32").unwrap_err(),
        ] {
            assert_eq!(err.kind(), io::ErrorKind::NotFound);
            assert!(err.to_string().contains("sysctl hstn.no_such_"), "{err}");
        }
    }

    #[test]
    fn pressure_levels_map_to_memory_pressure() {
        assert_eq!(macos_pressure_level(1), MemoryPressure::Normal);
        assert_eq!(macos_pressure_level(2), MemoryPressure::Warn);
        assert_eq!(macos_pressure_level(4), MemoryPressure::Critical);
    }
}
