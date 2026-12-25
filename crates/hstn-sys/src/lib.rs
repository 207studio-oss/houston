pub mod fs_ops;
pub mod lock;
pub mod memory;
pub mod platform;
pub mod process;

pub use fs_ops::{
    FileStamp, available_disk_bytes, file_stamp, install_executable_alias,
    install_new_inode_atomic, is_executable_file, os_bytes_to_path, path_to_os_bytes,
    remove_read_only_file, set_owner_writable, set_read_only, stamp_is_racy, try_clone_new_inode,
    unique_staging_path, walk_regular_files, write_atomic,
};
pub use lock::FileLock;
pub use memory::{
    CgroupMemoryLevel, MemorySnapshot, cgroup_memory_bounds, cgroup_v2_dirs, memory_snapshot,
    parse_cgroup_bytes, parse_cgroup_inactive_file, parse_cgroup_limit, parse_linux_meminfo,
    parse_linux_psi,
};
pub use platform::{HostProfile, ObjectFormat, host_profile};
pub use process::{
    ChildResult, configure_driver_environment, prepend_env_search_dirs, wait_with_maxrss,
};

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::{Mutex, PoisonError};

    use hstn_core::MemoryPressure;

    use super::*;

    static SIGNAL_DISPOSITION_TESTS: Mutex<()> = Mutex::new(());

    fn temp_dir(name: &str) -> PathBuf {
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
    fn try_clone_reports_success_only_for_a_new_inode_with_the_source_content() {
        let dir = temp_dir("try-clone");
        let src = dir.join("src");
        let dst = dir.join("dst");
        fs::write(&src, b"clone-payload").unwrap();

        if try_clone_new_inode(&src, &dst) {
            assert_eq!(fs::read(&dst).unwrap(), b"clone-payload");
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                assert_ne!(
                    fs::metadata(&src).unwrap().ino(),
                    fs::metadata(&dst).unwrap().ino()
                );
            }
        } else {
            assert!(!dst.exists());
        }
        assert!(!try_clone_new_inode(
            &dir.join("missing"),
            &dir.join("none")
        ));
        assert!(!dir.join("none").exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn exclusive_and_shared_locks_enforce_contention() {
        let dir = temp_dir("locks");
        let lock_path = dir.join("probe.lock");

        fs::write(&lock_path, b"lease-payload").unwrap();
        let ex = FileLock::acquire_exclusive(&lock_path).unwrap();
        assert!(FileLock::is_held_by_other(&lock_path).unwrap());
        assert_eq!(fs::read(&lock_path).unwrap(), b"lease-payload");
        assert!(FileLock::try_exclusive(&lock_path).unwrap().is_none());
        drop(ex);

        assert!(!FileLock::is_held_by_other(&lock_path).unwrap());
        let sh1 = FileLock::acquire_shared(&lock_path).unwrap();
        let sh2 = FileLock::acquire_shared(&lock_path).unwrap();
        assert!(FileLock::is_held_by_other(&lock_path).unwrap());
        assert!(FileLock::try_exclusive(&lock_path).unwrap().is_none());
        drop(sh1);
        drop(sh2);

        assert!(FileLock::try_exclusive(&lock_path).unwrap().is_some());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn lock_probe_reports_missing_as_free_and_unopenable_as_error() {
        let dir = temp_dir("lock-probe");

        let missing = dir.join("absent/probe.lock");
        assert!(!FileLock::is_held_by_other(&missing).unwrap());
        assert!(!missing.exists());
        assert!(!dir.join("absent").exists());

        let unopenable = dir.join("unopenable.lock");
        fs::create_dir(&unopenable).unwrap();
        assert!(FileLock::is_held_by_other(&unopenable).is_err());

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
            parse_linux_psi(
                "some avg10=0.50 avg60=0.20 avg300=0.05 total=100\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n"
            ),
            MemoryPressure::Normal
        );
        assert_eq!(
            parse_linux_psi(
                "some avg10=12.40 avg60=3.20 avg300=1.00 total=100\nfull avg10=0.10 avg60=0.00 avg300=0.00 total=0\n"
            ),
            MemoryPressure::Warn
        );
        assert_eq!(
            parse_linux_psi(
                "some avg10=20.00 avg60=10.00 avg300=5.00 total=100\nfull avg10=6.20 avg60=1.00 avg300=0.00 total=0\n"
            ),
            MemoryPressure::Critical
        );
        assert_eq!(parse_cgroup_limit("max\n").unwrap(), None);
        assert_eq!(
            parse_cgroup_limit("4294967296\n").unwrap(),
            Some(4_294_967_296)
        );
        assert!(parse_cgroup_limit("").is_err());
        assert!(parse_cgroup_limit("lots\n").is_err());
    }

    #[test]
    fn cgroup_v2_dirs_walk_leaf_to_mount_and_reject_escaping_paths() {
        let mount = Path::new("/sys/fs/cgroup");
        let nested = "12:memory:/legacy\n0::/user.slice/user-1000.slice/session-3.scope\n";
        assert_eq!(
            cgroup_v2_dirs(mount, nested).unwrap(),
            [
                mount.join("user.slice/user-1000.slice/session-3.scope"),
                mount.join("user.slice/user-1000.slice"),
                mount.join("user.slice"),
                mount.to_path_buf(),
            ]
        );
        assert_eq!(
            cgroup_v2_dirs(mount, "0::/\n").unwrap(),
            [mount.to_path_buf()]
        );
        assert!(
            cgroup_v2_dirs(mount, "12:memory:/legacy\n")
                .unwrap()
                .is_empty()
        );
        assert!(cgroup_v2_dirs(mount, "0::/../../outside\n").is_err());
        assert!(cgroup_v2_dirs(mount, "0::relative\n").is_err());
    }

    #[test]
    fn cgroup_memory_bounds_take_tightest_limit_and_headroom_across_levels() {
        let stat = "anon 734003200\nfile 524288000\ninactive_anon 0\ninactive_file 209715200\nactive_file 314572800\n";
        assert_eq!(parse_cgroup_inactive_file(stat).unwrap(), 209_715_200);
        assert!(parse_cgroup_inactive_file("anon 1\nactive_file 2\n").is_err());
        assert!(parse_cgroup_inactive_file("inactive_file many\n").is_err());
        assert_eq!(parse_cgroup_bytes("1258291200\n").unwrap(), 1_258_291_200);
        assert!(parse_cgroup_bytes("max\n").is_err());

        let leaf = CgroupMemoryLevel {
            max_bytes: 2_147_483_648,
            current_bytes: parse_cgroup_bytes("1258291200\n").unwrap(),
            inactive_file_bytes: parse_cgroup_inactive_file(stat).unwrap(),
        };
        assert_eq!(leaf.available_bytes(), 1_098_907_648);
        let parent = CgroupMemoryLevel {
            max_bytes: 1_073_741_824,
            current_bytes: 1_000_000_000,
            inactive_file_bytes: 0,
        };
        assert_eq!(parent.available_bytes(), 73_741_824);
        let overcommitted = CgroupMemoryLevel {
            max_bytes: 100,
            current_bytes: 500,
            inactive_file_bytes: 50,
        };
        assert_eq!(overcommitted.available_bytes(), 0);

        let host_available = 8_000_000_000;
        assert_eq!(
            cgroup_memory_bounds(&[], host_available),
            (None, host_available)
        );
        assert_eq!(
            cgroup_memory_bounds(&[leaf], host_available),
            (Some(2_147_483_648), 1_098_907_648)
        );
        assert_eq!(
            cgroup_memory_bounds(&[leaf, parent], host_available),
            (Some(1_073_741_824), 73_741_824)
        );
        assert_eq!(
            cgroup_memory_bounds(&[leaf], 500_000_000),
            (Some(2_147_483_648), 500_000_000)
        );
    }

    #[test]
    fn wait_with_maxrss_captures_real_child_exit_and_memory() {
        let _serial = SIGNAL_DISPOSITION_TESTS
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        #[cfg(unix)]
        let child = Command::new("/usr/bin/true").spawn().unwrap();
        #[cfg(windows)]
        let child = Command::new("cmd").args(["/C", "exit 0"]).spawn().unwrap();

        let res = wait_with_maxrss(child).unwrap();
        assert!(res.status.success());
        assert!(res.max_rss_bytes > 0);
    }

    #[cfg(unix)]
    fn sigterm_disposition() -> libc::sighandler_t {
        let mut current: libc::sigaction = unsafe { std::mem::zeroed() };
        assert_eq!(
            unsafe { libc::sigaction(libc::SIGTERM, std::ptr::null(), &mut current) },
            0
        );
        current.sa_sigaction
    }

    #[cfg(unix)]
    #[test]
    fn wait_with_maxrss_forwards_sigterm_to_child_and_parent_survives() {
        use std::os::unix::process::ExitStatusExt;
        use std::time::{Duration, Instant};

        let _serial = SIGNAL_DISPOSITION_TESTS
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let before = sigterm_disposition();
        let child = Command::new("sleep").arg("60").spawn().unwrap();
        let child_pid = child.id() as libc::pid_t;
        let waiter = std::thread::spawn(move || wait_with_maxrss(child));

        let deadline = Instant::now() + Duration::from_secs(10);
        while sigterm_disposition() == before {
            if Instant::now() >= deadline {
                unsafe { libc::kill(child_pid, libc::SIGKILL) };
                panic!("wait_with_maxrss never installed a SIGTERM disposition");
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(unsafe { libc::kill(libc::getpid(), libc::SIGTERM) }, 0);

        let res = waiter.join().unwrap().unwrap();
        assert_eq!(res.status.signal(), Some(libc::SIGTERM));
        assert_eq!(sigterm_disposition(), before);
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
    fn racy_stamp_window_covers_recent_and_future_timestamps() {
        const SEC: u128 = 1_000_000_000;
        let now = 1_000 * SEC;
        let table = [
            (now - 5 * SEC, now - 5 * SEC, false),
            (now - SEC, now - SEC, false),
            (now - SEC + 1, now - 5 * SEC, true),
            (now - 5 * SEC, now - SEC + 1, true),
            (now, now - 5 * SEC, true),
            (now - 5 * SEC, now, true),
            (now + 60 * SEC, now - 5 * SEC, true),
            (now - 5 * SEC, now + 60 * SEC, true),
            (u128::MAX, 0, true),
            (0, 0, false),
        ];
        for (mtime_ns, ctime_ns, racy) in table {
            assert_eq!(
                stamp_is_racy(mtime_ns, ctime_ns, now),
                racy,
                "mtime={mtime_ns} ctime={ctime_ns}"
            );
        }
        assert!(stamp_is_racy(0, 0, 0));
    }

    #[test]
    fn just_written_file_stamp_is_not_cacheable() {
        let dir = temp_dir("racy-stamp");
        let path = dir.join("fresh.rlib");
        fs::write(&path, b"fresh").unwrap();
        let stamp = file_stamp(&path).unwrap();
        assert_eq!(stamp.size, 5);
        assert!(!stamp.cacheable);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn settled_file_stamp_is_cacheable() {
        let exe = std::env::current_exe().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut stamp = file_stamp(&exe).unwrap();
        while !stamp.cacheable && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(100));
            stamp = file_stamp(&exe).unwrap();
        }
        assert!(stamp.cacheable, "{stamp:?}");
    }

    #[test]
    fn walk_regular_files_returns_name_sorted_files_and_honours_skip() {
        let dir = temp_dir("walk-sorted");
        for rel in ["b/z.rs", "b/a.rs", "a.rs", "c/deep/x.rs", "skipped/y.rs"] {
            let path = dir.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, rel).unwrap();
        }
        fs::create_dir_all(dir.join("empty")).unwrap();

        let skip = |path: &Path| path.file_name().is_some_and(|name| name == "skipped");
        let walked = walk_regular_files(&dir, &skip).unwrap();
        let expected: Vec<PathBuf> = ["a.rs", "b/a.rs", "b/z.rs", "c/deep/x.rs"]
            .iter()
            .map(|rel| dir.join(rel))
            .collect();
        assert_eq!(walked, expected);

        let all = walk_regular_files(&dir, &|_| false).unwrap();
        assert_eq!(all.len(), 5);
        assert_eq!(all.last().unwrap(), &dir.join("skipped/y.rs"));

        assert!(walk_regular_files(&dir.join("missing"), &|_| false).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn walk_regular_files_rejects_symlinks_and_special_files() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::symlink;

        type PlantFn = fn(&Path);
        let cases: [(&str, PlantFn); 5] = [
            ("file-link", |tree| {
                symlink(tree.join("real.rs"), tree.join("link")).unwrap()
            }),
            ("dir-link", |tree| {
                symlink(tree.join("sub"), tree.join("link")).unwrap()
            }),
            ("dangling-link", |tree| {
                symlink(tree.join("gone"), tree.join("link")).unwrap()
            }),
            ("nested-link", |tree| {
                symlink(tree.join("real.rs"), tree.join("sub/link")).unwrap()
            }),
            ("fifo", |tree| {
                let fifo =
                    std::ffi::CString::new(tree.join("link").as_os_str().as_bytes()).unwrap();
                assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
            }),
        ];
        for (name, plant) in cases {
            let tree = temp_dir(&format!("walk-{name}"));
            fs::create_dir_all(tree.join("sub")).unwrap();
            fs::write(tree.join("real.rs"), b"real").unwrap();
            fs::write(tree.join("sub/inner.rs"), b"inner").unwrap();
            assert_eq!(
                walk_regular_files(&tree, &|_| false).unwrap().len(),
                2,
                "{name}"
            );

            plant(&tree);
            let err = walk_regular_files(&tree, &|_| false).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "{name}");
            let _ = fs::remove_dir_all(&tree);
        }
    }

    #[test]
    fn install_executable_alias_is_idempotent_and_repoints_atomically() {
        let dir = temp_dir("alias");
        let first = dir.join("first-driver");
        let second = dir.join("second-driver");
        fs::write(&first, b"first").unwrap();
        fs::write(&second, b"second").unwrap();
        let alias = dir.join("bin/rustc");

        install_executable_alias(&first, &alias).unwrap();
        assert_eq!(fs::read(&alias).unwrap(), b"first");
        install_executable_alias(&first, &alias).unwrap();
        assert_eq!(fs::read(&alias).unwrap(), b"first");
        #[cfg(unix)]
        assert_eq!(fs::read_link(&alias).unwrap(), first);

        install_executable_alias(&second, &alias).unwrap();
        assert_eq!(fs::read(&alias).unwrap(), b"second");
        assert_eq!(fs::read(&first).unwrap(), b"first");

        let names: Vec<_> = fs::read_dir(dir.join("bin"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, ["rustc"]);

        assert!(install_executable_alias(Path::new("relative-driver"), &alias).is_err());
        assert_eq!(fs::read(&alias).unwrap(), b"second");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn path_bytes_round_trip_without_loss() {
        let path = Path::new("target")
            .join("d\u{e9}bug")
            .join("lib\u{1f980}.rlib");
        assert_eq!(os_bytes_to_path(&path_to_os_bytes(&path)).unwrap(), path);
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let raw = std::ffi::OsStr::from_bytes(b"lib\xff\xfe.rlib");
            assert_eq!(path_to_os_bytes(Path::new(raw)), b"lib\xff\xfe.rlib");
        }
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
