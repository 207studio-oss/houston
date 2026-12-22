pub mod fs_ops;
pub mod lock;
pub mod memory;
pub mod platform;
pub mod process;

pub use fs_ops::{
    FileStamp, PlacementKind, available_disk_bytes, clone_or_copy_new_inode, file_stamp,
    install_new_inode_atomic, is_executable_file, os_bytes_to_path, path_to_os_bytes,
    remove_read_only_file, set_owner_writable, set_read_only, try_clone_new_inode,
    unique_staging_path, write_atomic,
};
pub use lock::FileLock;
pub use memory::{
    MemorySnapshot, memory_snapshot, parse_cgroup_limit, parse_linux_meminfo, parse_linux_psi,
};
pub use platform::{DebugFormat, HostProfile, ObjectFormat, PinnedLinker, host_profile};
pub use process::{
    ChildResult, configure_driver_environment, prepend_env_search_dirs, wait_with_maxrss,
};

#[cfg(test)]
mod tests {
    use std::fs;
    use std::process::Command;

    use hstn_core::MemoryPressure;

    use super::*;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("hstn-sys-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn install_new_inode_replaces_atomically_and_changes_inode() {
        let dir = temp_dir("inode");
        let blob1 = dir.join("blob1");
        let blob2 = dir.join("blob2");
        let dst = dir.join("out/bin");
        fs::write(&blob1, b"first-payload").unwrap();
        fs::write(&blob2, b"second-payload").unwrap();
        set_read_only(&blob1).unwrap();
        set_read_only(&blob2).unwrap();

        install_new_inode_atomic(&blob1, &dst, true).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), b"first-payload");
        #[cfg(unix)]
        let ino1 = {
            use std::os::unix::fs::MetadataExt;
            let src_ino = fs::metadata(&blob1).unwrap().ino();
            let dst_ino = fs::metadata(&dst).unwrap().ino();
            assert_ne!(src_ino, dst_ino);
            dst_ino
        };

        install_new_inode_atomic(&blob2, &dst, true).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), b"second-payload");
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let ino2 = fs::metadata(&dst).unwrap().ino();
            assert_ne!(ino1, ino2);
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn exclusive_and_shared_locks_enforce_contention() {
        let dir = temp_dir("locks");
        let lock_path = dir.join("probe.lock");

        fs::write(&lock_path, b"lease-payload").unwrap();
        let ex = FileLock::acquire_exclusive(&lock_path).unwrap();
        assert!(FileLock::is_held_by_other(&lock_path));
        assert_eq!(fs::read(&lock_path).unwrap(), b"lease-payload");
        assert!(FileLock::try_exclusive(&lock_path).unwrap().is_none());
        assert!(FileLock::try_shared(&lock_path).unwrap().is_none());
        drop(ex);

        assert!(!FileLock::is_held_by_other(&lock_path));
        let sh1 = FileLock::acquire_shared(&lock_path).unwrap();
        let sh2 = FileLock::try_shared(&lock_path).unwrap();
        assert!(sh2.is_some());
        assert!(FileLock::try_exclusive(&lock_path).unwrap().is_none());
        drop(sh1);
        drop(sh2);

        assert!(FileLock::try_exclusive(&lock_path).unwrap().is_some());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn host_memory_snapshot_and_linux_parsers_work() {
        let snap = memory_snapshot().unwrap();
        assert!(snap.total_bytes > 0);
        assert!(snap.available_bytes <= snap.total_bytes);

        let meminfo = "MemTotal:       16384000 kB\nMemAvailable:    8192000 kB\nSwapTotal:       2097152 kB\nSwapFree:        1048576 kB\n";
        let (total, avail, swap) = parse_linux_meminfo(meminfo).unwrap();
        assert_eq!(total, 16_384_000 * 1024);
        assert_eq!(avail, 8_192_000 * 1024);
        assert_eq!(swap, 1_048_576 * 1024);

        assert_eq!(
            parse_linux_psi("some avg10=0.50 avg60=0.20 avg300=0.05 total=100\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n"),
            MemoryPressure::Normal
        );
        assert_eq!(
            parse_linux_psi("some avg10=12.40 avg60=3.20 avg300=1.00 total=100\nfull avg10=0.10 avg60=0.00 avg300=0.00 total=0\n"),
            MemoryPressure::Warn
        );
        assert_eq!(
            parse_linux_psi("some avg10=20.00 avg60=10.00 avg300=5.00 total=100\nfull avg10=6.20 avg60=1.00 avg300=0.00 total=0\n"),
            MemoryPressure::Critical
        );
        assert_eq!(parse_cgroup_limit("max\n"), None);
        assert_eq!(parse_cgroup_limit("4294967296\n"), Some(4_294_967_296));
    }

    #[test]
    fn wait_with_maxrss_captures_real_child_exit_and_memory() {
        #[cfg(unix)]
        let child = Command::new("/usr/bin/true").spawn().unwrap();
        #[cfg(windows)]
        let child = Command::new("cmd").args(["/C", "exit 0"]).spawn().unwrap();

        let res = wait_with_maxrss(child).unwrap();
        assert!(res.status.success());
        assert!(res.max_rss_bytes > 0);
    }

    #[test]
    fn host_profile_matches_current_platform() {
        let p = host_profile();
        assert!(!p.os.is_empty());
        assert!(!p.arch.is_empty());
    }

    #[test]
    fn file_stamp_detects_in_place_and_replacement_changes() {
        let dir = temp_dir("stamp");
        let path = dir.join("sample.rlib");
        fs::write(&path, b"aaaa").unwrap();
        let s1 = file_stamp(&path).unwrap();
        assert_eq!(s1.size, 4);

        std::thread::sleep(std::time::Duration::from_millis(25));
        fs::write(&path, b"bbbb").unwrap();
        let s2 = file_stamp(&path).unwrap();
        assert_ne!(s1, s2);

        std::thread::sleep(std::time::Duration::from_millis(25));
        let staged = dir.join("staged.rlib");
        fs::write(&staged, b"cccc").unwrap();
        fs::rename(&staged, &path).unwrap();
        let s3 = file_stamp(&path).unwrap();
        assert_ne!(s2, s3);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn available_disk_bytes_reports_positive_for_existing_and_missing_nested_paths() {
        let dir = temp_dir("disk-free");
        let existing = available_disk_bytes(&dir).unwrap();
        assert!(existing > 0);
        let nested = dir.join("missing/a/b/c");
        let via_ancestor = available_disk_bytes(&nested).unwrap();
        assert!(via_ancestor > 0);
        let _ = fs::remove_dir_all(&dir);
    }
}
