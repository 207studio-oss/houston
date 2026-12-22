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
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = fs::metadata(path)?;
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
    #[cfg(windows)]
    {
        windows_file_stamp(path)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let meta = fs::metadata(path)?;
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

pub fn try_clone_new_inode(src: &Path, staged_dst: &Path) -> io::Result<Option<PlacementKind>> {
    #[cfg(target_os = "macos")]
    {
        if macos_clonefile(src, staged_dst).is_ok() {
            return Ok(Some(PlacementKind::Clonefile));
        }
        let _ = fs::remove_file(staged_dst);
    }
    #[cfg(target_os = "linux")]
    {
        if linux_ficlone(src, staged_dst).is_ok() {
            return Ok(Some(PlacementKind::Ficlone));
        }
        let _ = fs::remove_file(staged_dst);
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let _ = (src, staged_dst);
    Ok(None)
}

pub fn clone_or_copy_new_inode(src: &Path, staged_dst: &Path) -> io::Result<PlacementKind> {
    if let Some(kind) = try_clone_new_inode(src, staged_dst)? {
        return Ok(kind);
    }
    fs::copy(src, staged_dst)?;
    Ok(PlacementKind::Copy)
}

pub fn available_disk_bytes(path: &Path) -> io::Result<u64> {
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let dir = existing_dir_ancestor(path);
        let cpath = CString::new(dir.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))?;
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(cpath.as_ptr(), &mut st) } != 0 {
            return Err(io::Error::last_os_error());
        }
        #[allow(clippy::unnecessary_cast)]
        let bavail = st.f_bavail as u64;
        #[allow(clippy::unnecessary_cast)]
        let frsize = if st.f_frsize != 0 {
            st.f_frsize as u64
        } else {
            st.f_bsize as u64
        };
        Ok(bavail.saturating_mul(frsize))
    }
    #[cfg(windows)]
    {
        windows_available_disk_bytes(path)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "available_disk_bytes unsupported on this platform",
        ))
    }
}

#[cfg(any(unix, windows))]
fn existing_dir_ancestor(path: &Path) -> PathBuf {
    let mut cur = path;
    loop {
        if cur.is_dir() {
            return cur.to_path_buf();
        }
        match cur.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => cur = parent,
            _ => return PathBuf::from("."),
        }
    }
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
fn windows_file_stamp(path: &Path) -> io::Result<FileStamp> {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;

    const FILE_READ_ATTRIBUTES: u32 = 0x0080;
    const FILE_SHARE_ALL: u32 = 0x0000_0007;
    const OPEN_EXISTING: u32 = 3;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_BASIC_INFO_CLASS: i32 = 0;
    const DRIVE_FIXED: u32 = 3;
    const UNIX_EPOCH_TICKS: i128 = 116_444_736_000_000_000;

    #[repr(C)]
    #[allow(dead_code)]
    struct FileTime {
        low: u32,
        high: u32,
    }

    #[repr(C)]
    #[allow(dead_code)]
    struct ByHandleFileInformation {
        file_attributes: u32,
        creation_time: FileTime,
        last_access_time: FileTime,
        last_write_time: FileTime,
        volume_serial_number: u32,
        file_size_high: u32,
        file_size_low: u32,
        number_of_links: u32,
        file_index_high: u32,
        file_index_low: u32,
    }

    #[repr(C)]
    #[allow(dead_code)]
    struct FileBasicInfo {
        creation_time: i64,
        last_access_time: i64,
        last_write_time: i64,
        change_time: i64,
        file_attributes: u32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateFileW(
            name: *const u16,
            desired_access: u32,
            share_mode: u32,
            security_attributes: *mut c_void,
            creation_disposition: u32,
            flags_and_attributes: u32,
            template_file: *mut c_void,
        ) -> *mut c_void;
        fn GetFileInformationByHandle(
            file: *mut c_void,
            info: *mut ByHandleFileInformation,
        ) -> i32;
        fn GetFileInformationByHandleEx(
            file: *mut c_void,
            class: i32,
            info: *mut c_void,
            size: u32,
        ) -> i32;
        fn GetVolumeInformationByHandleW(
            file: *mut c_void,
            volume_name_buf: *mut u16,
            volume_name_size: u32,
            volume_serial_number: *mut u32,
            max_component_len: *mut u32,
            fs_flags: *mut u32,
            fs_name_buf: *mut u16,
            fs_name_size: u32,
        ) -> i32;
        fn GetFinalPathNameByHandleW(
            file: *mut c_void,
            path_buf: *mut u16,
            path_len: u32,
            flags: u32,
        ) -> u32;
        fn GetDriveTypeW(root_path: *const u16) -> u32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }

    struct HandleGuard(*mut c_void);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    if wide[..wide.len() - 1].contains(&0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"));
    }
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            FILE_READ_ATTRIBUTES,
            FILE_SHARE_ALL,
            std::ptr::null_mut(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            std::ptr::null_mut(),
        )
    };
    if handle.is_null() || handle == (-1isize as *mut c_void) {
        return Err(io::Error::last_os_error());
    }
    let _guard = HandleGuard(handle);

    let mut info: ByHandleFileInformation = unsafe { std::mem::zeroed() };
    if unsafe { GetFileInformationByHandle(handle, &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let dev = info.volume_serial_number as u64;
    let ino = ((info.file_index_high as u64) << 32) | (info.file_index_low as u64);
    let size = ((info.file_size_high as u64) << 32) | (info.file_size_low as u64);

    let filetime_to_ns = |ticks: i64| -> u128 {
        (((ticks as i128) - UNIX_EPOCH_TICKS).max(0) as u128).saturating_mul(100)
    };

    let mut basic: FileBasicInfo = unsafe { std::mem::zeroed() };
    let basic_ok = unsafe {
        GetFileInformationByHandleEx(
            handle,
            FILE_BASIC_INFO_CLASS,
            (&mut basic as *mut FileBasicInfo).cast::<c_void>(),
            std::mem::size_of::<FileBasicInfo>() as u32,
        )
    } != 0;

    let (mtime_ns, ctime_ns) = if basic_ok {
        (
            filetime_to_ns(basic.last_write_time),
            if basic.change_time > UNIX_EPOCH_TICKS as i64 {
                filetime_to_ns(basic.change_time)
            } else {
                0
            },
        )
    } else {
        let lw = ((info.last_write_time.high as i64) << 32) | (info.last_write_time.low as i64);
        (filetime_to_ns(lw), 0)
    };

    let mut fs_name = [0u16; 32];
    let is_ntfs = unsafe {
        GetVolumeInformationByHandleW(
            handle,
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            fs_name.as_mut_ptr(),
            fs_name.len() as u32,
        )
    } != 0
        && {
            let len = fs_name.iter().position(|&c| c == 0).unwrap_or(fs_name.len());
            String::from_utf16_lossy(&fs_name[..len]).eq_ignore_ascii_case("NTFS")
        };

    let is_fixed_drive = {
        let needed = unsafe { GetFinalPathNameByHandleW(handle, std::ptr::null_mut(), 0, 0) };
        if (6..32_768).contains(&needed) {
            let mut final_buf = vec![0u16; needed as usize + 1];
            let n = unsafe {
                GetFinalPathNameByHandleW(
                    handle,
                    final_buf.as_mut_ptr(),
                    final_buf.len() as u32,
                    0,
                )
            } as usize;
            if n >= 6
                && final_buf[0..4] == [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16]
                && final_buf[5] == b':' as u16
            {
                let root = [final_buf[4], b':' as u16, b'\\' as u16, 0];
                unsafe { GetDriveTypeW(root.as_ptr()) == DRIVE_FIXED }
            } else {
                false
            }
        } else {
            false
        }
    };

    let coarse_time = !is_ntfs
        || !is_fixed_drive
        || dev == 0
        || ino == 0
        || ctime_ns == 0
        || (mtime_ns % 1_000_000_000 == 0 && ctime_ns % 1_000_000_000 == 0);

    Ok(FileStamp {
        dev,
        ino,
        size,
        mtime_ns,
        ctime_ns,
        coarse_time,
    })
}

#[cfg(windows)]
fn windows_available_disk_bytes(path: &Path) -> io::Result<u64> {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetDiskFreeSpaceExW(
            directory_name: *const u16,
            free_bytes_available_to_caller: *mut u64,
            total_number_of_bytes: *mut u64,
            total_number_of_free_bytes: *mut u64,
        ) -> i32;
    }

    let dir = existing_dir_ancestor(path);
    let wide: Vec<u16> = dir.as_os_str().encode_wide().chain(Some(0)).collect();
    if wide[..wide.len() - 1].contains(&0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"));
    }
    let mut free_avail: u64 = 0;
    let mut total: u64 = 0;
    let mut total_free: u64 = 0;
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free_avail,
            &mut total,
            &mut total_free,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(free_avail)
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
