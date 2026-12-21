use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlacementKind {
    Clonefile,
    Ficlone,
    Copy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FileStamp {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub mtime_ns: u128,
    pub ctime_ns: u128,
    pub coarse_time: bool,
}

pub fn file_stamp(path: &Path) -> io::Result<FileStamp> {
    let meta = fs::metadata(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let mtime_ns = (meta.mtime() as i128 * 1_000_000_000 + meta.mtime_nsec() as i128).max(0)
            as u128;
        let ctime_ns = (meta.ctime() as i128 * 1_000_000_000 + meta.ctime_nsec() as i128).max(0)
            as u128;
        let coarse_time = meta.mtime_nsec() == 0 && meta.ctime_nsec() == 0;
        Ok(FileStamp {
            dev: meta.dev(),
            ino: meta.ino(),
            size: meta.size(),
            mtime_ns,
            ctime_ns,
            coarse_time,
        })
    }
    #[cfg(not(unix))]
    {
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        Ok(FileStamp {
            dev: 0,
            ino: 0,
            size: meta.len(),
            mtime_ns,
            ctime_ns: 0,
            coarse_time: true,
        })
    }
}

pub fn unique_staging_path(dir: &Path) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = NEXT.fetch_add(1, Ordering::Relaxed);
    dir.join(format!(".hstn-stage-{}-{seq}-{nanos}", std::process::id()))
}

pub fn write_atomic(dst: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = dst.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let staged = unique_staging_path(parent);
    if let Err(err) = fs::write(&staged, bytes) {
        let _ = fs::remove_file(&staged);
        return Err(err);
    }
    replace_atomic(&staged, dst).inspect_err(|_| {
        let _ = fs::remove_file(&staged);
    })
}

pub fn clone_or_copy_new_inode(src: &Path, staged_dst: &Path) -> io::Result<PlacementKind> {
    #[cfg(target_os = "macos")]
    {
        if macos_clonefile(src, staged_dst).is_ok() {
            return Ok(PlacementKind::Clonefile);
        }
        let _ = fs::remove_file(staged_dst);
    }
    #[cfg(target_os = "linux")]
    {
        if linux_ficlone(src, staged_dst).is_ok() {
            return Ok(PlacementKind::Ficlone);
        }
        let _ = fs::remove_file(staged_dst);
    }
    fs::copy(src, staged_dst)?;
    Ok(PlacementKind::Copy)
}

pub fn install_new_inode_atomic(
    src: &Path,
    dst: &Path,
    executable: bool,
) -> io::Result<PlacementKind> {
    let parent = dst.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let staged = unique_staging_path(parent);
    let kind = clone_or_copy_new_inode(src, &staged).inspect_err(|_| {
        let _ = fs::remove_file(&staged);
    })?;
    if let Err(err) = set_staged_permissions(&staged, executable) {
        let _ = fs::remove_file(&staged);
        return Err(err);
    }
    replace_atomic(&staged, dst).inspect_err(|_| {
        let _ = fs::remove_file(&staged);
    })?;
    Ok(kind)
}

pub fn set_read_only(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o444))
    }
    #[cfg(not(unix))]
    {
        let mut perms = fs::metadata(path)?.permissions();
        perms.set_readonly(true);
        fs::set_permissions(path, perms)
    }
}

pub fn set_owner_writable(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o644))
    }
    #[cfg(not(unix))]
    {
        let mut perms = fs::metadata(path)?.permissions();
        if perms.readonly() {
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            fs::set_permissions(path, perms)?;
        }
        Ok(())
    }
}

pub fn remove_read_only_file(path: &Path) -> io::Result<()> {
    if fs::remove_file(path).is_ok() {
        return Ok(());
    }
    let _ = set_owner_writable(path);
    fs::remove_file(path)
}

pub fn is_executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        path.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("exe") || e.eq_ignore_ascii_case("dll"))
    }
}

pub fn path_to_os_bytes(path: &Path) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        path.as_os_str().to_string_lossy().as_bytes().to_vec()
    }
}

pub fn os_bytes_to_path(bytes: &[u8]) -> io::Result<PathBuf> {
    #[cfg(unix)]
    {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        Ok(PathBuf::from(OsStr::from_bytes(bytes)))
    }
    #[cfg(not(unix))]
    {
        let text = std::str::from_utf8(bytes)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-UTF-8 path bytes"))?;
        Ok(PathBuf::from(text))
    }
}

fn set_staged_permissions(path: &Path, executable: bool) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if executable { 0o755 } else { 0o644 };
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
    }
    #[cfg(not(unix))]
    {
        let _ = executable;
        set_owner_writable(path)
    }
}

fn replace_atomic(staged: &Path, dst: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        windows_replace_file(staged, dst)
    }
    #[cfg(not(windows))]
    {
        fs::rename(staged, dst)
    }
}

#[cfg(target_os = "macos")]
fn macos_clonefile(src: &Path, dst: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let s = CString::new(src.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in source path"))?;
    let d = CString::new(dst.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in destination path"))?;
    if unsafe { libc::clonefile(s.as_ptr(), d.as_ptr(), 0) } == 0 {
        return Ok(());
    }
    Err(io::Error::last_os_error())
}

#[cfg(target_os = "linux")]
fn linux_ficlone(src: &Path, dst: &Path) -> io::Result<()> {
    use std::fs::{File, OpenOptions};
    use std::os::fd::AsRawFd;

    const FICLONE: libc::c_ulong = 0x4004_9409;
    let src_file = File::open(src)?;
    let dst_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dst)?;
    let rc = unsafe { libc::ioctl(dst_file.as_raw_fd(), FICLONE as _, src_file.as_raw_fd()) };
    if rc == 0 {
        return Ok(());
    }
    Err(io::Error::last_os_error())
}

#[cfg(windows)]
fn windows_replace_file(staged: &Path, dst: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    unsafe extern "system" {
        fn MoveFileExW(existing: *const u16, new_name: *const u16, flags: u32) -> i32;
    }
    let s: Vec<u16> = staged.as_os_str().encode_wide().chain(Some(0)).collect();
    let d: Vec<u16> = dst.as_os_str().encode_wide().chain(Some(0)).collect();
    if unsafe { MoveFileExW(s.as_ptr(), d.as_ptr(), MOVEFILE_REPLACE_EXISTING) } != 0 {
        return Ok(());
    }
    Err(io::Error::last_os_error())
}
