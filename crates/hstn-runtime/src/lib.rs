mod config;
pub mod digest_cache;
mod events;
pub mod leases;
pub mod oracle;
mod protocol;
pub mod remote;
pub mod script;
pub mod server;
pub mod session;
pub mod singleflight;
pub mod store;

pub use config::{
    cargo_home, configured_auto_gc, configured_cap_bytes, configured_fast_linker,
    configured_min_free_disk_bytes, configured_no_reuse, configured_tail_threads, hstn_home,
    parse_byte_size, resolve_compiler_driver,
};
pub use digest_cache::DigestCache;
pub use events::RunEvent;
pub use leases::{LeaseGuard, LeaseTable, RssStore, live_host_budget};
pub use oracle::{FsOracle, RootBindings, hash_tree};
pub use protocol::BearerToken;
pub use remote::{RemoteCas, RemoteConfig, RemoteEndpoint, RemoteHealth, RemoteHost};
pub use script::{ScriptEntry, ScriptKey, ScriptOutput, ScriptResult, WatchDigest};
pub use server::{CasServerConfig, RunningCasServer, serve_cas_blocking, spawn_cas_server};
pub use session::{
    SessionForkRecord, crate_dir_has_active_lock, find_updated_crate_dir, has_active_unit_lock,
    hydrate_best_fork_session_cached, prune_incremental_crate_dir, prune_unit_fork_records,
    snapshot_crate_dir_stamps, snapshot_incremental_session_for_dir,
};
pub use singleflight::{
    ProducerGuard, SingleflightOutcome, enter_singleflight_with_remote, lookup_validated,
};
pub use store::{
    CasStore, GcReport, IntegrityReport, StoreUsage, hash_file_streaming, scan_file_streaming,
};

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::ffi::{OsStr, OsString};
    use std::fs;
    use std::io::{Read as _, Write as _};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};
    use std::thread;
    use std::time::Duration;

    use hstn_core::{
        AdmissionDecision, AdmissionRequest, ArchiveMember, ArgToken, Body, Budget,
        CanonicalHasher, CrateType, Digest, ExternMap, Generation, MemberKind, MemoryPressure,
        PackageIdentity, Phase, ProbeId, ProbeSpec, RPath, Read, Root, RssKey, Session, TargetKind,
        UnitSpec, Warmth,
    };

    use super::*;
    use crate::protocol::ProbeIndex;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hstn-rt-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_unit(pkg: &str, kind: TargetKind) -> UnitSpec {
        UnitSpec {
            pkg: pkg.into(),
            package: PackageIdentity::Cargo {
                name: pkg.into(),
                version: "0.1.0".into(),
            },
            target_kind: kind,
            demanded_crate_types: [CrateType::Rlib].into_iter().collect(),
            profile: "dev".into(),
            features: Default::default(),
            target_spec: "aarch64-apple-darwin".into(),
        }
    }

    fn sample_probe(pkg: &str) -> ProbeId {
        ProbeSpec {
            bundle: Digest::hash_bytes(b"bundle"),
            host: "test-host".into(),
            linker_id: Digest::hash_bytes(b"lld"),
            unit_id: sample_unit(pkg, TargetKind::Lib).unit_id(),
            args: vec![ArgToken::literal("--crate-name"), ArgToken::literal(pkg)],
            externs: ExternMap::default(),
        }
        .probe_id()
    }

    fn rlib_generation(probe: ProbeId, rmeta: Digest, diagnostics: Digest) -> Generation {
        Generation {
            probe,
            reads: vec![],
            body: Body {
                members: vec![ArchiveMember {
                    name: "lib.rmeta".into(),
                    digest: rmeta,
                    kind: MemberKind::Data,
                }],
            },
            diagnostics,
        }
    }

    fn token(raw: &str) -> Option<BearerToken> {
        Some(BearerToken::parse(raw).unwrap())
    }

    fn raw_http(addr: SocketAddr, request: &str) -> String {
        let mut stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream.write_all(request.as_bytes()).unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).unwrap();
        String::from_utf8_lossy(&response).into_owned()
    }

    fn commit_session(inc: &Path, crate_dir: &str, stem: &str, files: &[(&str, &[u8])]) -> PathBuf {
        let session_dir = inc.join(crate_dir).join(format!("{stem}-final"));
        fs::create_dir_all(&session_dir).unwrap();
        for (name, bytes) in files {
            fs::write(session_dir.join(name), bytes).unwrap();
        }
        fs::write(inc.join(crate_dir).join(format!("{stem}.lock")), b"").unwrap();
        session_dir
    }

    #[test]
    fn cas_fs_oracle_validates_and_catches_real_mutations() {
        let dir = temp_dir("oracle");
        let ws = dir.join("ws");
        let target = dir.join("target");
        fs::create_dir_all(ws.join("src")).unwrap();
        fs::write(ws.join("src/lib.rs"), b"pub fn answer() -> u32 { 42 }\n").unwrap();

        let store = CasStore::open(dir.join("store")).unwrap();
        let obj = store.put_bytes(b"obj-bytes").unwrap();
        let diag = store.put_bytes(b"").unwrap();

        let src_rpath = RPath::from_utf8(Root::Ws, "src/lib.rs").unwrap();
        let absent_rpath = RPath::from_utf8(Root::Ws, "src/extra.rs").unwrap();
        let src_digest = hash_file_streaming(&ws.join("src/lib.rs")).unwrap();
        let bindings = RootBindings::new()
            .with_root(Root::Ws, &ws)
            .with_root(Root::Target, &target);

        let set_name = "CARGO_MANIFEST_DIR";
        let set_value = std::env::var_os(set_name).unwrap();
        let set_digest = bindings.normalize_env_digest(set_name, Path::new(&set_value));
        let unset_name = "HSTN_RT_TEST_NEVER_SET";
        assert!(std::env::var_os(unset_name).is_none());

        let generation_with_env = |pkg: &str, name: &str, value: Option<Digest>| Generation {
            probe: sample_probe(pkg),
            reads: vec![
                Read::File {
                    path: src_rpath.clone(),
                    digest: src_digest,
                },
                Read::Absent {
                    path: absent_rpath.clone(),
                },
                Read::Env {
                    name: name.into(),
                    value,
                },
                Read::RootValue {
                    root: Root::Ws,
                    digest: bindings.root_value_digest(Root::Ws).unwrap(),
                },
            ],
            body: Body {
                members: vec![ArchiveMember {
                    name: "cgu.0.o".into(),
                    digest: obj,
                    kind: MemberKind::Data,
                }],
            },
            diagnostics: diag,
        };
        let matching = generation_with_env("set", set_name, Some(set_digest));
        let unset_matching = generation_with_env("unset", unset_name, None);
        let stale_value =
            generation_with_env("stale", set_name, Some(Digest::hash_bytes(b"stale")));
        let stale_unset =
            generation_with_env("appeared", unset_name, Some(Digest::hash_bytes(b"1")));
        let removed = generation_with_env("removed", set_name, None);
        for generation in [
            &matching,
            &unset_matching,
            &stale_value,
            &stale_unset,
            &removed,
        ] {
            store.publish_generation(generation).unwrap();
        }

        let oracle = FsOracle::new(bindings.clone(), &store);
        let hit = |generation: &Generation| {
            lookup_validated(&store, generation.probe, &oracle)
                .unwrap()
                .is_some()
        };
        assert!(hit(&matching));
        assert!(hit(&unset_matching));
        assert!(!hit(&stale_value));
        assert!(!hit(&stale_unset));
        assert!(!hit(&removed));

        fs::write(ws.join("src/extra.rs"), b"mod extra;\n").unwrap();
        assert!(!hit(&matching));
        fs::remove_file(ws.join("src/extra.rs")).unwrap();
        assert!(hit(&matching));

        fs::write(ws.join("src/lib.rs"), b"pub fn answer() -> u32 { 43 }\n").unwrap();
        assert!(!hit(&matching));

        let report = store.verify_integrity().unwrap();
        assert_eq!(report.corrupt_blobs.len(), 0);
        assert_eq!(report.corrupt_generations.len(), 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn normalize_env_digest_relocates_out_dir_only_under_a_virtual_workspace_root() {
        let out_a = Path::new("/builds/a/target/debug/build/demo-1/out");
        let out_b = Path::new("/builds/b/target/debug/build/demo-1/out");
        let plain_a = RootBindings::new().with_root(Root::Target, "/builds/a/target");
        let virt_a = plain_a.clone().with_virtual_ws_root(b"/virtual".to_vec());
        let virt_b = RootBindings::new()
            .with_root(Root::Target, "/builds/b/target")
            .with_virtual_ws_root(b"/virtual".to_vec());

        assert_eq!(
            plain_a.normalize_env_digest("OUT_DIR", out_a),
            Digest::hash_bytes(&hstn_sys::path_to_os_bytes(out_a))
        );
        assert_eq!(
            virt_a.normalize_env_digest("OUT_DIR", out_a),
            virt_b.normalize_env_digest("OUT_DIR", out_b)
        );
        assert_ne!(
            virt_a.normalize_env_digest("OUT_DIR", out_a),
            plain_a.normalize_env_digest("OUT_DIR", out_a)
        );
        assert_eq!(
            virt_a.normalize_env_digest("CC", out_a),
            Digest::hash_bytes(&hstn_sys::path_to_os_bytes(out_a))
        );
    }

    #[test]
    fn hash_tree_keeps_its_encoding_and_rejects_entries_it_cannot_hash() {
        let dir = temp_dir("hash-tree");
        let tree = dir.join("tree");
        fs::create_dir_all(tree.join("sub")).unwrap();
        fs::write(tree.join("b.txt"), b"bee").unwrap();
        fs::write(tree.join("sub").join("a.txt"), b"ay").unwrap();

        let mut expected = CanonicalHasher::new("hstn-tree-1");
        expected.u64(2);
        for (rel, bytes) in [
            (Path::new("b.txt").to_path_buf(), b"bee".as_slice()),
            (Path::new("sub").join("a.txt"), b"ay".as_slice()),
        ] {
            expected
                .bytes(&hstn_sys::path_to_os_bytes(&rel))
                .digest(&Digest::hash_bytes(bytes));
        }
        assert_eq!(hash_tree(&tree).unwrap(), expected.finalize());

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(tree.join("b.txt"), tree.join("link.txt")).unwrap();
            assert!(hash_tree(&tree).is_err());
            fs::remove_file(tree.join("link.txt")).unwrap();
            std::os::unix::fs::symlink(tree.join("missing"), tree.join("sub").join("dangling"))
                .unwrap();
            assert!(hash_tree(&tree).is_err());
        }
        assert!(hash_tree(&dir.join("absent")).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn gc_keeps_a_recently_hit_old_generation_over_a_newer_unused_one() {
        let dir = temp_dir("gc-recency");
        let store = CasStore::open(dir.join("store")).unwrap();
        let diag = store.put_bytes(b"").unwrap();
        let old_blob = store.put_bytes(&vec![0xA1; 32 * 1024]).unwrap();
        let new_blob = store.put_bytes(&vec![0xB2; 32 * 1024]).unwrap();
        let old_gen = rlib_generation(sample_probe("old_but_used"), old_blob, diag);
        let new_gen = rlib_generation(sample_probe("new_but_unused"), new_blob, diag);

        store.publish_generation(&old_gen).unwrap();
        thread::sleep(Duration::from_millis(30));
        store.publish_generation(&new_gen).unwrap();
        thread::sleep(Duration::from_millis(30));

        let oracle = FsOracle::new(RootBindings::new(), &store);
        assert!(
            lookup_validated(&store, old_gen.probe, &oracle)
                .unwrap()
                .is_some()
        );

        let report = store.gc(48 * 1024).unwrap();
        assert_eq!(report.removed_generations, 1);
        assert!(store.has_blob(&old_blob));
        assert!(!store.has_blob(&new_blob));
        assert!(
            lookup_validated(&store, old_gen.probe, &oracle)
                .unwrap()
                .is_some()
        );
        assert!(
            lookup_validated(&store, new_gen.probe, &oracle)
                .unwrap()
                .is_none()
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn five_concurrent_misses_run_producer_exactly_once() {
        let dir = temp_dir("singleflight");
        let store = Arc::new(CasStore::open(dir.join("store")).unwrap());
        let probe = sample_probe("shared_dep");

        let produced = Arc::new(AtomicUsize::new(0));
        let replayed = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Barrier::new(5));

        let handles: Vec<_> = (0..5)
            .map(|_| {
                let store = Arc::clone(&store);
                let produced = Arc::clone(&produced);
                let replayed = Arc::clone(&replayed);
                let barrier = Arc::clone(&barrier);
                thread::spawn(move || {
                    let oracle = FsOracle::new(RootBindings::new(), &store);
                    barrier.wait();
                    match enter_singleflight_with_remote(&store, probe, &oracle, None).unwrap() {
                        SingleflightOutcome::Produce(guard) => {
                            produced.fetch_add(1, Ordering::SeqCst);
                            thread::sleep(Duration::from_millis(60));
                            let rmeta = store.put_bytes(b"rmeta").unwrap();
                            let diag = store.put_bytes(b"").unwrap();
                            store
                                .publish_generation(&rlib_generation(probe, rmeta, diag))
                                .unwrap();
                            drop(guard);
                        }
                        SingleflightOutcome::Replayed(valid) => {
                            assert_eq!(valid.generation().probe, probe);
                            replayed.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                })
            })
            .collect();

        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(produced.load(Ordering::SeqCst), 1);
        assert_eq!(replayed.load(Ordering::SeqCst), 4);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn lease_table_serializes_heavy_siblings_and_rss_store_persists_warm_and_link() {
        let dir = temp_dir("leases");
        let table = LeaseTable::open(&dir).unwrap();
        let budget = Budget {
            total_bytes: 16 << 30,
            limit_bytes: None,
            available_bytes: 12 << 30,
            headroom_bytes: 4 << 30,
            swap_used_bytes: 0,
            swap_ceiling_bytes: 4 << 30,
            pressure: MemoryPressure::Normal,
            cpu_slots: 4,
        };
        let lib_unit = sample_unit("monolith", TargetKind::Lib).unit_id();
        let test_unit = sample_unit("monolith", TargetKind::Test).unit_id();

        let lib_req = AdmissionRequest {
            unit: lib_unit,
            phase: Phase::Front,
            predicted_bytes: 6 << 30,
            threads: 1,
        };
        let test_req = AdmissionRequest {
            unit: test_unit,
            phase: Phase::Front,
            predicted_bytes: 7 << 30,
            threads: 1,
        };

        let (lib_guard, dec1) = table.try_admit(&lib_req, &budget).unwrap().unwrap();
        assert_eq!(dec1, AdmissionDecision::Admit);
        assert_eq!(table.active_leases().unwrap().len(), 1);
        let err = table.try_admit(&test_req, &budget).unwrap().err();
        assert!(matches!(err, Some(AdmissionDecision::Wait(_))));
        drop(lib_guard);

        let (_test_guard, dec2) = table.try_admit(&test_req, &budget).unwrap().unwrap();
        assert_eq!(dec2, AdmissionDecision::Admit);

        let rss = RssStore::open(&dir).unwrap();
        let warm_key = RssKey {
            unit: test_unit,
            phase: Phase::Front,
            warmth: Warmth::Warm,
        };
        let link_key = RssKey {
            unit: lib_unit,
            phase: Phase::Link,
            warmth: Warmth::Cold,
        };
        rss.record(warm_key, 5_800 << 20).unwrap();
        rss.record(link_key, 1_760 << 20).unwrap();
        assert_eq!(rss.predict(warm_key, 0), 5_800 << 20);
        assert_eq!(rss.predict(link_key, 0), 1_760 << 20);
        assert_eq!(rss.entry_count(), 2);

        let store = CasStore::open(dir.clone()).unwrap();
        let dg = store.put_bytes(b"dg").unwrap();
        let qc = store.put_bytes(b"qc").unwrap();
        let sess = Session {
            depgraph: dg,
            qcache: qc,
            products: vec![],
        };
        let sid = store.publish_session(&sess).unwrap();
        assert_eq!(store.load_session(sid).unwrap(), sess);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn incremental_session_snapshots_hydrates_best_fork_and_prunes_safely() {
        let dir = temp_dir("session-fork");
        let store = CasStore::open(dir.join("store")).unwrap();
        let unit = sample_unit("demo", TargetKind::Lib).unit_id();
        let ws = dir.join("ws");
        fs::create_dir_all(ws.join("src")).unwrap();
        fs::write(ws.join("src/a.rs"), b"a1").unwrap();
        fs::write(ws.join("src/b.rs"), b"b1").unwrap();
        fs::write(ws.join("src/c.rs"), b"c2").unwrap();
        let bindings = RootBindings::new().with_root(Root::Ws, &ws);
        let recorded = |a: &[u8], b: &[u8], c: &[u8]| -> BTreeMap<RPath, Digest> {
            [("src/a.rs", a), ("src/b.rs", b), ("src/c.rs", c)]
                .into_iter()
                .map(|(rel, bytes)| {
                    (
                        RPath::from_utf8(Root::Ws, rel).unwrap(),
                        Digest::hash_bytes(bytes),
                    )
                })
                .collect()
        };

        let inc_a = dir.join("inc-a");
        let sess_a1 = commit_session(
            &inc_a,
            "demo-abc123-main",
            "s-0000000001-aaaaaaa",
            &[
                ("dep-graph.bin", b"dg-v1"),
                ("query-cache.bin", b"qc-v1"),
                ("cgu0.o", b"obj-v1"),
            ],
        );
        let sid1 = snapshot_incremental_session_for_dir(
            &store,
            &inc_a,
            "demo",
            None,
            unit,
            recorded(b"a1", b"b0", b"c0"),
        )
        .unwrap()
        .unwrap();

        thread::sleep(Duration::from_millis(30));
        let sess_a2 = commit_session(
            &inc_a,
            "demo-abc123-main",
            "s-0000000002-bbbbbbb",
            &[
                ("dep-graph.bin", b"dg-v2"),
                ("query-cache.bin", b"qc-v2"),
                ("cgu0.o", b"obj-v2"),
            ],
        );
        let sid2 = snapshot_incremental_session_for_dir(
            &store,
            &inc_a,
            "demo",
            None,
            unit,
            recorded(b"a1", b"b1", b"c1"),
        )
        .unwrap()
        .unwrap();
        assert_ne!(sid1, sid2);

        thread::sleep(Duration::from_millis(30));
        let other_unit = sample_unit("other", TargetKind::Lib).unit_id();
        let inc_other = dir.join("inc-other");
        commit_session(
            &inc_other,
            "other-fff000-main",
            "s-0000000003-ccccccc",
            &[("dep-graph.bin", &[0x5A; 16 * 1024])],
        );
        let sid_other = snapshot_incremental_session_for_dir(
            &store,
            &inc_other,
            "other",
            None,
            other_unit,
            BTreeMap::new(),
        )
        .unwrap()
        .unwrap();

        thread::sleep(Duration::from_millis(30));
        let inc_b = dir.join("inc-b");
        fs::create_dir_all(&inc_b).unwrap();
        let hydrated = hydrate_best_fork_session_cached(&store, &inc_b, unit, &bindings, None)
            .unwrap()
            .unwrap();
        assert_eq!(hydrated, sid2);
        let target_dg = inc_b
            .join("demo-abc123-main")
            .join("s-0000000002-bbbbbbb-final")
            .join("dep-graph.bin");
        assert_eq!(fs::read(&target_dg).unwrap(), b"dg-v2");
        assert!(
            hydrate_best_fork_session_cached(&store, &inc_b, unit, &bindings, None)
                .unwrap()
                .is_none()
        );

        let held_lock = hstn_sys::FileLock::acquire_exclusive(
            &inc_a
                .join("demo-abc123-main")
                .join("s-0000000001-aaaaaaa.lock"),
        )
        .unwrap();
        assert_eq!(
            prune_incremental_crate_dir(&inc_a, "demo-abc123-main", 1),
            0
        );
        drop(held_lock);
        assert_eq!(
            prune_incremental_crate_dir(&inc_a, "demo-abc123-main", 1),
            1
        );
        assert!(!sess_a1.exists());
        assert!(sess_a2.exists());

        let report = store.gc(8 * 1024).unwrap();
        assert!(report.removed_sessions >= 1);
        assert!(store.load_session(sid_other).is_err());
        assert!(store.load_session(sid2).is_ok());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn put_file_and_scan_catches_chunk_boundary_taint_and_gc_pins_sessions() {
        let dir = temp_dir("cow-scan");
        let store = CasStore::open(dir.join("store")).unwrap();
        let needle = b"hstn-boundary-secret-root-path";
        let mut payload = vec![b'x'; 256 * 1024 - 10];
        payload.extend_from_slice(needle);
        payload.extend_from_slice(&vec![b'y'; 4096]);
        let src = dir.join("big.rlib");
        fs::write(&src, &payload).unwrap();

        let (digest, tainted) = store
            .put_file_and_scan(&src, &[(Root::Target, needle.to_vec())])
            .unwrap();
        assert_eq!(digest, Digest::hash_bytes(&payload));
        assert_eq!(tainted, vec![Root::Target]);
        assert!(store.verify_blob(&digest));

        let blob_path = store.blob_path(&digest);
        hstn_sys::set_owner_writable(&blob_path).unwrap();
        fs::write(&blob_path, b"truncated").unwrap();
        assert!(!store.verify_blob(&digest));
        assert_eq!(store.put_file(&src).unwrap(), digest);
        assert!(store.verify_blob(&digest));

        let dg = store.put_bytes(b"session-dg").unwrap();
        let qc = store.put_bytes(b"session-qc").unwrap();
        let sess = Session {
            depgraph: dg,
            qcache: qc,
            products: vec![digest],
        };
        store.publish_session(&sess).unwrap();
        let orphan = store.put_bytes(b"unreferenced-orphan").unwrap();
        let under_cap = store.gc(1 << 20).unwrap();
        assert_eq!(under_cap.removed_sessions, 0);
        assert_eq!(under_cap.removed_blobs, 1);
        assert!(!store.has_blob(&orphan));
        assert!(store.has_blob(&digest));
        assert!(store.has_blob(&dg));

        let over_cap = store.gc(0).unwrap();
        assert_eq!(over_cap.removed_sessions, 1);
        assert!(!store.has_blob(&digest));
        assert!(!store.has_blob(&dg));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn script_model_round_trips_the_golden_bytes_buildscripts_write() {
        let entry_golden: &[u8] = include_bytes!("../fixtures/script_entry.json");
        let result_golden: &[u8] = include_bytes!("../fixtures/script_result.json");
        let digest = |byte: u8| Digest::from_bytes([byte; 32]);

        let entry = ScriptEntry {
            files: vec![
                ("$WS/build.rs".into(), WatchDigest::File(digest(0x44))),
                ("$WS/assets".into(), WatchDigest::Dir(digest(0x55))),
                ("$WS/gone".into(), WatchDigest::Missing),
            ],
            env: vec![
                ("CC".into(), Some("$WS/bin/cc".into())),
                ("UNSET_VAR".into(), None),
            ],
            scan: Some(digest(0x22)),
            pinned: vec![("$TARGET".into(), "/abs/target".into())],
            result: digest(0x11),
        };
        let result = ScriptResult {
            out: vec![
                ScriptOutput {
                    rel: "gen/bindings.rs".into(),
                    blob: digest(0x33),
                    executable: true,
                },
                ScriptOutput {
                    rel: "empty.stamp".into(),
                    blob: digest(0x66),
                    executable: false,
                },
            ],
            stdout: "cargo:rustc-cfg=fast\n".into(),
            stderr: "warning: \"quoted\"\n".into(),
        };

        assert_eq!(entry.encode(), entry_golden);
        assert_eq!(ScriptEntry::parse(entry_golden).unwrap(), entry);
        assert_eq!(result.encode(), result_golden);
        assert_eq!(ScriptResult::parse(result_golden).unwrap(), result);
        assert_eq!(
            entry.required_blobs(&result),
            [digest(0x11), digest(0x33), digest(0x66)]
                .into_iter()
                .collect()
        );

        let registry_entry = ScriptEntry {
            scan: None,
            ..entry.clone()
        };
        assert_eq!(
            ScriptEntry::parse(&registry_entry.encode()).unwrap(),
            registry_entry
        );

        let escaping = String::from_utf8(result_golden.to_vec())
            .unwrap()
            .replace("gen/bindings.rs", "../escape.rs");
        assert!(ScriptResult::parse(escaping.as_bytes()).is_err());
        assert!(ScriptEntry::parse(result_golden).is_err());
        assert!(ScriptResult::parse(entry_golden).is_err());
    }

    #[test]
    fn gc_evicts_old_sessions_buildscripts_and_generations_sharing_empty_blob() {
        let dir = temp_dir("gc-lru-all-roots");
        let store = CasStore::open(dir.join("store")).unwrap();
        let unit = sample_unit("demo", TargetKind::Lib).unit_id();

        let empty_blob = store.put_bytes(b"").unwrap();
        let sess_big = Digest::hash_bytes(&[0x11; 32 * 1024]);
        let inc = dir.join("inc");
        commit_session(
            &inc,
            "demo-hash",
            "s-0001-aaaa",
            &[
                ("dep-graph.bin", b"dg-old"),
                ("query-cache.bin", b"qc-old"),
                ("big.o", &[0x11; 32 * 1024]),
                ("empty.bin", b""),
            ],
        );
        let sid =
            snapshot_incremental_session_for_dir(&store, &inc, "demo", None, unit, BTreeMap::new())
                .unwrap()
                .unwrap();
        assert!(store.has_blob(&sess_big));

        let bs_big = store.put_bytes(&vec![0x22; 32 * 1024]).unwrap();
        let bs_result = ScriptResult {
            out: vec![
                ScriptOutput {
                    rel: "generated.rs".into(),
                    blob: bs_big,
                    executable: false,
                },
                ScriptOutput {
                    rel: "empty.stamp".into(),
                    blob: empty_blob,
                    executable: false,
                },
            ],
            stdout: String::new(),
            stderr: String::new(),
        };
        let bs_entry = ScriptEntry {
            files: vec![],
            env: vec![],
            scan: None,
            pinned: vec![],
            result: store.put_bytes(&bs_result.encode()).unwrap(),
        };
        let bs_key = ScriptKey(Digest::hash_bytes(b"bs-key"));
        let dangling = ScriptEntry {
            result: Digest::hash_bytes(b"result-that-was-never-stored"),
            ..bs_entry.clone()
        };
        assert!(store.publish_script_entry(bs_key, &dangling).is_err());
        let bs_id = store.publish_script_entry(bs_key, &bs_entry).unwrap();
        assert_eq!(
            store.load_script_entries(bs_key),
            vec![(bs_id, bs_entry.clone())]
        );
        assert_eq!(store.load_script_result(&bs_entry).unwrap(), bs_result);

        let old_gen_blob = store.put_bytes(&vec![0x33; 32 * 1024]).unwrap();
        let old_diag = store.put_bytes(b"old-diag").unwrap();
        let old_gen = rlib_generation(sample_probe("old_crate"), old_gen_blob, old_diag);
        store.publish_generation(&old_gen).unwrap();

        thread::sleep(Duration::from_millis(30));

        let new_gen_blob = store.put_bytes(&vec![0x44; 8 * 1024]).unwrap();
        let new_gen = rlib_generation(sample_probe("new_crate"), new_gen_blob, empty_blob);
        store.publish_generation(&new_gen).unwrap();

        let roomy = store.gc(1 << 30).unwrap();
        assert_eq!(roomy.removed_blobs, 0);
        assert_eq!(roomy.removed_buildscripts, 0);
        assert!(store.has_blob(&bs_big));
        assert!(store.has_blob(&bs_entry.result));

        let cap = 16 * 1024;
        let report = store.gc(cap).unwrap();
        assert!(
            report.bytes_after <= cap,
            "bytes_after={} exceeded cap={cap}",
            report.bytes_after
        );
        assert_eq!(report.removed_sessions, 1);
        assert_eq!(report.removed_buildscripts, 1);
        assert_eq!(report.removed_generations, 1);
        assert!(!store.has_blob(&sess_big));
        assert!(!store.has_blob(&bs_big));
        assert!(!store.has_blob(&old_gen_blob));
        assert!(store.has_blob(&new_gen_blob));
        assert!(store.has_blob(&empty_blob));
        assert!(store.load_script_entries(bs_key).is_empty());
        let fork_json = store
            .root()
            .join("sessions")
            .join("index")
            .join(&unit.0.to_hex()[..2])
            .join(unit.0.to_hex())
            .join(format!("{}.json", sid.0.to_hex()));
        assert!(!fork_json.exists());

        let integrity = store.verify_integrity().unwrap();
        assert!(integrity.corrupt_blobs.is_empty());
        assert!(integrity.corrupt_generations.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn gc_keeps_a_replayed_script_entry_over_a_newer_unused_one() {
        let dir = temp_dir("gc-script-recency");
        let store = CasStore::open(dir.join("store")).unwrap();
        let publish = |tag: u8| {
            let blob = store.put_bytes(&vec![tag; 32 * 1024]).unwrap();
            let result = ScriptResult {
                out: vec![ScriptOutput {
                    rel: "out.bin".into(),
                    blob,
                    executable: false,
                }],
                stdout: String::new(),
                stderr: String::new(),
            };
            let entry = ScriptEntry {
                files: vec![],
                env: vec![],
                scan: None,
                pinned: vec![],
                result: store.put_bytes(&result.encode()).unwrap(),
            };
            let key = ScriptKey(Digest::hash_bytes(&[tag]));
            (key, store.publish_script_entry(key, &entry).unwrap(), blob)
        };

        let (old_key, old_id, old_blob) = publish(0x01);
        thread::sleep(Duration::from_millis(30));
        let (new_key, _, new_blob) = publish(0x02);
        thread::sleep(Duration::from_millis(30));
        store.mark_script_used(old_key, old_id).unwrap();

        let report = store.gc(48 * 1024).unwrap();
        assert_eq!(report.removed_buildscripts, 1);
        assert!(store.has_blob(&old_blob));
        assert!(!store.has_blob(&new_blob));
        assert_eq!(store.load_script_entries(old_key).len(), 1);
        assert!(store.load_script_entries(new_key).is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn digest_cache_returns_the_new_digest_for_an_immediate_same_size_rewrite() {
        let dir = temp_dir("digest-cache");
        let cache = DigestCache::open(&dir.join("store"));
        let target = dir.join("libdep.rlib");
        fs::write(&target, b"12345678").unwrap();
        let d1 = cache.hash_file(&target).unwrap();
        assert_eq!(d1, Digest::hash_bytes(b"12345678"));

        fs::write(&target, b"abcdefgh").unwrap();
        let d2 = cache.hash_file(&target).unwrap();
        assert_eq!(d2, Digest::hash_bytes(b"abcdefgh"));

        let staged = dir.join("libdep.new");
        fs::write(&staged, b"ABCDEFGH").unwrap();
        fs::rename(&staged, &target).unwrap();
        let d3 = cache.hash_file(&target).unwrap();
        assert_eq!(d3, Digest::hash_bytes(b"ABCDEFGH"));

        cache.seed(&target, d1);
        assert_eq!(cache.hash_file(&target).unwrap(), d3);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn remote_cas_file_and_http_round_trip_singleflight_and_reject_corruption() {
        use std::collections::HashMap;
        use std::sync::Mutex;

        let dir = temp_dir("remote-cas");
        let store_a = CasStore::open(dir.join("store-a")).unwrap();
        let store_b = CasStore::open(dir.join("store-b")).unwrap();
        let store_c = CasStore::open(dir.join("store-c")).unwrap();
        let file_remote_dir = dir.join("file-remote");
        fs::create_dir_all(&file_remote_dir).unwrap();

        let blob = store_a.put_bytes(b"remote-rmeta-payload").unwrap();
        let diag = store_a
            .put_bytes(b"{\"stdout\":\"\",\"stderr\":\"\",\"outputs\":[]}")
            .unwrap();
        let probe = sample_probe("rem_crate");
        let generation = rlib_generation(probe, blob, diag);
        store_a.publish_generation(&generation).unwrap();

        let file_url = format!("file://{}", file_remote_dir.display());
        let file_cfg_rw = RemoteConfig::parse_url(&file_url, true, None).unwrap();
        let file_remote_rw = RemoteCas::new(file_cfg_rw).with_local_home(&dir.join("store-a"));
        file_remote_rw
            .push_generation(&store_a, &generation)
            .unwrap();

        let remote_blob = file_remote_dir.join("v1").join("blobs").join(blob.to_hex());
        assert_eq!(fs::read(&remote_blob).unwrap(), b"remote-rmeta-payload");
        hstn_sys::set_owner_writable(&remote_blob).unwrap();
        fs::write(&remote_blob, b"remote-rmeta").unwrap();
        file_remote_rw
            .push_generation(&store_a, &generation)
            .unwrap();
        assert_eq!(fs::read(&remote_blob).unwrap(), b"remote-rmeta-payload");

        let file_cfg_ro = RemoteConfig::parse_url(&file_url, false, None).unwrap();
        let file_remote_ro = RemoteCas::new(file_cfg_ro).with_local_home(&dir.join("store-b"));
        let oracle_b = FsOracle::new(RootBindings::new(), &store_b);
        match enter_singleflight_with_remote(&store_b, probe, &oracle_b, Some(&file_remote_ro))
            .unwrap()
        {
            SingleflightOutcome::Replayed(valid) => {
                assert_eq!(valid.generation().probe, probe);
                assert_eq!(store_b.read_blob(&blob).unwrap(), b"remote-rmeta-payload");
            }
            SingleflightOutcome::Produce(_) => panic!("expected file:// remote CAS hit"),
        }

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let db: Arc<Mutex<HashMap<String, Vec<u8>>>> = Arc::new(Mutex::new(HashMap::new()));
        let req_count = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let corrupt_blob = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let db_srv = Arc::clone(&db);
        let req_srv = Arc::clone(&req_count);
        let stop_srv = Arc::clone(&stop);
        let corrupt_srv = Arc::clone(&corrupt_blob);

        listener.set_nonblocking(true).unwrap();
        let srv = thread::spawn(move || {
            while !stop_srv.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = Vec::new();
                        let mut tmp = [0u8; 4096];
                        let header_end = loop {
                            if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                break Some(p);
                            }
                            match stream.read(&mut tmp) {
                                Ok(0) | Err(_) => break None,
                                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                            }
                        };
                        let Some(end) = header_end else { continue };
                        let head = String::from_utf8_lossy(&buf[..end]).to_string();
                        let mut lines = head.split("\r\n");
                        let first = lines.next().unwrap_or_default();
                        let mut parts = first.split_whitespace();
                        let method = parts.next().unwrap_or_default().to_string();
                        let path = parts.next().unwrap_or_default().to_string();
                        let mut cl = 0usize;
                        let mut auth_ok = false;
                        for l in lines {
                            if let Some((k, v)) = l.split_once(':') {
                                if k.eq_ignore_ascii_case("content-length") {
                                    cl = v.trim().parse().unwrap_or(0);
                                }
                                if k.eq_ignore_ascii_case("authorization")
                                    && v.trim() == "Bearer secret-tok"
                                {
                                    auth_ok = true;
                                }
                            }
                        }
                        let mut body = buf[end + 4..].to_vec();
                        while body.len() < cl {
                            match stream.read(&mut tmp) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => body.extend_from_slice(&tmp[..n]),
                            }
                        }
                        body.truncate(cl);
                        req_srv.fetch_add(1, Ordering::SeqCst);
                        if !auth_ok {
                            let _ = stream.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                            continue;
                        }
                        if method == "GET" && path == "/houston/v1/health" {
                            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                        } else if method == "HEAD" {
                            if let Some(bytes) = db_srv.lock().unwrap().get(&path) {
                                let hdr = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    bytes.len()
                                );
                                let _ = stream.write_all(hdr.as_bytes());
                            } else {
                                let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                            }
                        } else if method == "PUT" {
                            db_srv.lock().unwrap().insert(path, body);
                            let _ = stream.write_all(b"HTTP/1.1 201 Created\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                        } else if method == "GET" {
                            let val = db_srv.lock().unwrap().get(&path).cloned();
                            match val {
                                Some(mut bytes) => {
                                    if corrupt_srv.load(Ordering::Relaxed)
                                        && path.contains("/v1/blobs/")
                                    {
                                        bytes = b"poisoned-remote-bytes".to_vec();
                                    }
                                    let hdr = format!(
                                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                        bytes.len()
                                    );
                                    let _ = stream.write_all(hdr.as_bytes());
                                    let _ = stream.write_all(&bytes);
                                }
                                None => {
                                    let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                                }
                            }
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let http_url = format!("http://{addr}/houston");
        let cfg_rw = RemoteConfig::parse_url(&http_url, true, token("secret-tok")).unwrap();
        assert!(!format!("{cfg_rw:?}").contains("secret-tok"));
        let remote_rw = RemoteCas::new(cfg_rw).with_local_home(&dir.join("store-a"));
        assert_eq!(remote_rw.probe_health(), RemoteHealth::Reachable);
        remote_rw.push_generation(&store_a, &generation).unwrap();

        let cfg_ro = RemoteConfig::parse_url(&http_url, false, token("secret-tok")).unwrap();
        let remote_ro = RemoteCas::new(cfg_ro).with_local_home(&dir.join("store-c"));
        let oracle_c = FsOracle::new(RootBindings::new(), &store_c);
        match enter_singleflight_with_remote(&store_c, probe, &oracle_c, Some(&remote_ro)).unwrap()
        {
            SingleflightOutcome::Replayed(valid) => {
                assert_eq!(valid.generation().probe, probe);
                assert_eq!(store_c.read_blob(&blob).unwrap(), b"remote-rmeta-payload");
            }
            SingleflightOutcome::Produce(_) => panic!("expected http:// remote CAS hit"),
        }
        assert!(store_c.verify_integrity().unwrap().corrupt_blobs.is_empty());

        corrupt_blob.store(true, Ordering::SeqCst);
        let store_d = CasStore::open(dir.join("store-d")).unwrap();
        let oracle_d = FsOracle::new(RootBindings::new(), &store_d);
        match enter_singleflight_with_remote(&store_d, probe, &oracle_d, Some(&remote_ro)).unwrap()
        {
            SingleflightOutcome::Produce(_) => {
                assert!(!store_d.has_blob(&blob));
            }
            SingleflightOutcome::Replayed(_) => {
                panic!("corrupted remote blob must NEVER be accepted");
            }
        }

        stop.store(true, Ordering::SeqCst);
        let _ = srv.join();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn remote_config_rejects_injection_relative_file_and_untrusted_plaintext_token() {
        let parse = |url: &str, token: Option<BearerToken>, allow_insecure: bool| {
            RemoteConfig::parse_url_with_policy(url, false, token, allow_insecure)
        };
        assert!(parse("file://relative/path", None, false).is_err());
        assert!(parse("http://127.0.0.1:8080/a\r\nX: y", None, false).is_err());
        assert!(parse("http://127.0.0.1:8080/a?q=1", None, false).is_err());
        assert!(parse("http://127.0.0.1:8080/../x", None, false).is_err());
        assert!(parse("http://[::1", None, false).is_err());
        assert!(parse("http://[not-an-address]:8080", None, false).is_err());
        assert!(parse("http://bad_host:8080", None, false).is_err());

        for refused in [
            "http://cache.example.com:8080",
            "http://127.cache.example.com:8080",
            "http://127.0.0.1.example.com",
            "http://localhost.example.com:8080",
            "http://10.0.0.7:8080",
            "http://[2001:db8::1]:8080",
        ] {
            let err = parse(refused, token("tok"), false).unwrap_err();
            assert_eq!(
                err.kind(),
                std::io::ErrorKind::PermissionDenied,
                "{refused}"
            );
            assert!(parse(refused, token("tok"), true).is_ok(), "{refused}");
            assert!(parse(refused, None, false).is_ok(), "{refused}");
        }
        for loopback in [
            "http://127.0.0.1:8080",
            "http://127.8.9.10",
            "http://localhost:8080",
            "http://LOCALHOST",
            "http://[::1]:8080",
        ] {
            let cfg = parse(loopback, token("tok"), false).unwrap();
            assert!(cfg.has_token(), "{loopback}");
        }

        let v6 = parse("http://[0:0:0:0:0:0:0:1]:9000/cache", None, false).unwrap();
        assert_eq!(v6.endpoint.display_sanitized(), "http://[::1]:9000/cache");
        assert!(matches!(
            v6.endpoint,
            RemoteEndpoint::Http { ref host, port: 9000, .. } if host.is_loopback()
        ));
    }

    #[test]
    fn bearer_token_rejects_empty_and_control_characters() {
        assert!(BearerToken::parse("").is_err());
        assert!(BearerToken::parse("bad\ntok").is_err());
        assert!(BearerToken::parse("bad\rtok").is_err());
        assert!(BearerToken::parse("bad\u{7f}tok").is_err());
        assert!(BearerToken::parse("bad\u{0}tok").is_err());
        let secret = BearerToken::parse("warp-secret").unwrap();
        assert!(!format!("{secret:?}").contains("warp-secret"));
    }

    #[test]
    fn probe_index_round_trips_and_merge_caps_at_the_entry_limit() {
        let digest = |n: u8| Digest::hash_bytes(&[n]);
        let head = ProbeIndex::from(digest(0));
        assert_eq!(
            ProbeIndex::parse(head.encode().as_bytes()),
            Some(head.clone())
        );
        assert_eq!(
            head.encode(),
            format!("HSTN-INDEX-1\n{}\n", digest(0).to_hex())
        );

        let mut older = ProbeIndex::default();
        for n in (0..40u8).rev() {
            older = ProbeIndex::from(digest(n)).merge(&older);
        }
        assert_eq!(older.entries().len(), 16);
        assert_eq!(older.entries()[0], digest(0));
        assert_eq!(older.entries()[15], digest(15));

        let merged = ProbeIndex::from(digest(15)).merge(&older);
        assert_eq!(merged.entries().len(), 16);
        assert_eq!(merged.entries()[0], digest(15));
        assert_eq!(merged.entries()[1], digest(0));
        assert_eq!(merged.entries()[15], digest(14));
        assert_eq!(ProbeIndex::parse(merged.encode().as_bytes()), Some(merged));

        assert_eq!(ProbeIndex::parse(b"HSTN-INDEX-0\n"), None);
        assert_eq!(ProbeIndex::parse(&[0xFF, 0xFE]), None);
        let oversized = format!("HSTN-INDEX-1\n{}", " \n".repeat(4 * 1024));
        assert_eq!(ProbeIndex::parse(oversized.as_bytes()), None);
        assert_eq!(
            ProbeIndex::parse(b"HSTN-INDEX-1\n"),
            Some(ProbeIndex::default())
        );
    }

    #[test]
    fn cas_server_keep_alive_atomic_index_parallel_fetch_and_scripts_work() {
        let dir = temp_dir("cas-server");
        let srv = spawn_cas_server(
            CasServerConfig::new("127.0.0.1:0", dir.join("srv-data"), token("warp-secret"))
                .unwrap(),
        )
        .unwrap();

        let store_a = CasStore::open(dir.join("home-a")).unwrap();
        let store_b = CasStore::open(dir.join("home-b")).unwrap();
        let mut blobs = Vec::new();
        for idx in 0..6u8 {
            blobs.push(
                store_a
                    .put_bytes(&vec![idx.wrapping_add(1); 16 * 1024])
                    .unwrap(),
            );
        }
        let diag = store_a
            .put_bytes(b"{\"stdout\":\"\",\"stderr\":\"\",\"outputs\":[]}")
            .unwrap();
        let probe = sample_probe("srv_crate");
        let generation = Generation {
            probe,
            reads: vec![],
            body: Body {
                members: blobs
                    .iter()
                    .enumerate()
                    .map(|(i, &d)| ArchiveMember {
                        name: format!("m{i}.o"),
                        digest: d,
                        kind: MemberKind::Data,
                    })
                    .collect(),
            },
            diagnostics: diag,
        };
        store_a.publish_generation(&generation).unwrap();

        let cfg_rw = RemoteConfig::parse_url(&srv.url(), true, token("warp-secret")).unwrap();
        let remote_rw = RemoteCas::new(cfg_rw).with_local_home(&dir.join("home-a"));
        assert_eq!(remote_rw.probe_health(), RemoteHealth::Reachable);
        remote_rw.push_generation(&store_a, &generation).unwrap();
        remote_rw.push_generation(&store_a, &generation).unwrap();

        let script_key = ScriptKey(Digest::hash_bytes(b"bs-key-1"));
        let script_result = ScriptResult {
            out: blobs
                .iter()
                .enumerate()
                .map(|(i, &blob)| ScriptOutput {
                    rel: format!("out/{i}.bin"),
                    blob,
                    executable: false,
                })
                .collect(),
            stdout: "cargo:rerun-if-changed=build.rs\n".into(),
            stderr: String::new(),
        };
        let script_entry = ScriptEntry {
            files: vec![(
                "$WS/build.rs".into(),
                WatchDigest::File(Digest::hash_bytes(b"build")),
            )],
            env: vec![("CC".into(), None)],
            scan: None,
            pinned: vec![],
            result: store_a.put_bytes(&script_result.encode()).unwrap(),
        };
        store_a
            .publish_script_entry(script_key, &script_entry)
            .unwrap();
        remote_rw
            .push_script_entry(&store_a, script_key, &script_entry)
            .unwrap();

        let cfg_ro = RemoteConfig::parse_url(&srv.url(), false, token("warp-secret")).unwrap();
        let remote_ro = RemoteCas::new(cfg_ro).with_local_home(&dir.join("home-b"));
        let oracle_b = FsOracle::new(RootBindings::new(), &store_b);
        match enter_singleflight_with_remote(&store_b, probe, &oracle_b, Some(&remote_ro)).unwrap()
        {
            SingleflightOutcome::Replayed(valid) => {
                assert_eq!(valid.generation().probe, probe);
                for (i, b) in blobs.iter().enumerate() {
                    assert_eq!(
                        store_b.read_blob(b).unwrap(),
                        vec![(i as u8).wrapping_add(1); 16 * 1024]
                    );
                }
            }
            SingleflightOutcome::Produce(_) => panic!("expected hit from built-in CasServer"),
        }

        assert_eq!(
            remote_ro.pull_script_candidates(script_key),
            vec![script_entry.clone()]
        );
        assert!(remote_ro.fetch_blobs_into_store(&store_b, &[script_entry.result]));
        assert_eq!(
            store_b.load_script_result(&script_entry).unwrap(),
            script_result
        );
        store_b
            .publish_script_entry(script_key, &script_entry)
            .unwrap();

        let store_c = CasStore::open(dir.join("home-c")).unwrap();
        assert!(remote_ro.fetch_blobs_into_store(&store_c, &blobs));
        for b in &blobs {
            assert!(store_c.verify_blob(b));
        }

        srv.stop().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cas_server_rejects_before_reading_any_body_byte() {
        let dir = temp_dir("cas-server-auth-order");
        let srv = spawn_cas_server(
            CasServerConfig::new("127.0.0.1:0", dir.join("srv-data"), token("warp-secret"))
                .unwrap(),
        )
        .unwrap();
        let blob_hex = Digest::hash_bytes(b"never-sent").to_hex();
        let huge = 400 * 1024 * 1024;

        let unauthenticated = raw_http(
            srv.addr(),
            &format!(
                "PUT /v1/blobs/{blob_hex} HTTP/1.1\r\nHost: cas\r\nContent-Length: {huge}\r\n\r\n"
            ),
        );
        assert!(
            unauthenticated.starts_with("HTTP/1.1 401 "),
            "{unauthenticated}"
        );
        assert!(
            unauthenticated.contains("Connection: close"),
            "{unauthenticated}"
        );

        let wrong_method = raw_http(
            srv.addr(),
            &format!(
                "POST /v1/blobs/{blob_hex} HTTP/1.1\r\nHost: cas\r\nAuthorization: Bearer warp-secret\r\nContent-Length: {huge}\r\n\r\n"
            ),
        );
        assert!(wrong_method.starts_with("HTTP/1.1 405 "), "{wrong_method}");
        assert!(wrong_method.contains("Connection: close"), "{wrong_method}");

        let unknown_route = raw_http(
            srv.addr(),
            &format!(
                "PUT /v1/nowhere/{blob_hex} HTTP/1.1\r\nHost: cas\r\nAuthorization: Bearer warp-secret\r\nContent-Length: {huge}\r\n\r\n"
            ),
        );
        assert!(
            unknown_route.starts_with("HTTP/1.1 404 "),
            "{unknown_route}"
        );
        assert!(
            unknown_route.contains("Connection: close"),
            "{unknown_route}"
        );

        let mut pipelined = TcpStream::connect(srv.addr()).unwrap();
        pipelined
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        pipelined
            .write_all(
                b"GET /v1/health HTTP/1.1\r\nHost: cas\r\n\r\nGET /v1/health HTTP/1.1\r\nHost: cas\r\nAuthorization: Bearer warp-secret\r\nConnection: close\r\n\r\n",
            )
            .unwrap();
        let mut both = String::new();
        pipelined.read_to_string(&mut both).unwrap();
        assert!(both.starts_with("HTTP/1.1 401 "), "{both}");
        assert!(both.contains("Connection: keep-alive"), "{both}");
        assert!(
            both.ends_with("HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\nok\n"),
            "{both}"
        );

        assert!(!dir.join("srv-data").join("v1").exists());
        srv.stop().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cas_server_evicts_a_truncated_blob_on_get_and_accepts_its_replacement() {
        let dir = temp_dir("cas-server-verify");
        let srv = spawn_cas_server(
            CasServerConfig::new("127.0.0.1:0", dir.join("srv-data"), None).unwrap(),
        )
        .unwrap();
        let store = CasStore::open(dir.join("home")).unwrap();
        let payload = vec![0x5C; 64 * 1024];
        let blob = store.put_bytes(&payload).unwrap();
        let diag = store.put_bytes(b"").unwrap();
        let generation = rlib_generation(sample_probe("verified"), blob, diag);
        store.publish_generation(&generation).unwrap();

        let remote = RemoteCas::new(RemoteConfig::parse_url(&srv.url(), true, None).unwrap());
        remote.push_generation(&store, &generation).unwrap();

        let hex = blob.to_hex();
        let on_disk = dir
            .join("srv-data")
            .join("v1")
            .join("blobs")
            .join(&hex[..2])
            .join(&hex);
        assert_eq!(fs::read(&on_disk).unwrap(), payload);
        hstn_sys::set_owner_writable(&on_disk).unwrap();
        fs::write(&on_disk, &payload[..1024]).unwrap();

        let get = format!("GET /v1/blobs/{hex} HTTP/1.1\r\nHost: cas\r\nConnection: close\r\n\r\n");
        let evicted = raw_http(srv.addr(), &get);
        assert!(evicted.starts_with("HTTP/1.1 404 "), "{evicted}");
        assert!(!on_disk.exists());

        let puller = CasStore::open(dir.join("puller")).unwrap();
        assert!(!remote.fetch_blobs_into_store(&puller, &[blob]));

        remote.push_generation(&store, &generation).unwrap();
        assert_eq!(fs::read(&on_disk).unwrap(), payload);
        assert!(remote.fetch_blobs_into_store(&puller, &[blob]));
        assert_eq!(puller.read_blob(&blob).unwrap(), payload);

        hstn_sys::set_owner_writable(&on_disk).unwrap();
        fs::write(&on_disk, &payload[..1024]).unwrap();
        remote.push_generation(&store, &generation).unwrap();
        assert_eq!(fs::read(&on_disk).unwrap(), payload);

        let head = raw_http(
            srv.addr(),
            &format!("HEAD /v1/blobs/{hex} HTTP/1.1\r\nHost: cas\r\nConnection: close\r\n\r\n"),
        );
        assert!(
            head.starts_with("HTTP/1.1 200 OK\r\nContent-Length: 65536\r\n"),
            "{head}"
        );

        let mismatched = raw_http(
            srv.addr(),
            &format!(
                "PUT /v1/blobs/{hex} HTTP/1.1\r\nHost: cas\r\nContent-Length: 5\r\nConnection: close\r\n\r\nwrong"
            ),
        );
        assert!(mismatched.starts_with("HTTP/1.1 400 "), "{mismatched}");
        assert_eq!(fs::read(&on_disk).unwrap(), payload);

        srv.stop().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rolling_session_cap_evicts_oldest_fork_and_fast_usage_tracks_gc() {
        let dir = temp_dir("rolling-sessions");
        let store = CasStore::open(dir.join("store")).unwrap();
        let unit = sample_unit("demo", TargetKind::Lib).unit_id();
        let inc = dir.join("inc");
        let mut sids = Vec::new();
        for idx in 1..=5u8 {
            let stem = format!("s-000000000{idx}-aaaaaaa");
            let sdir = inc.join("demo-unit1").join(format!("{stem}-final"));
            fs::create_dir_all(&sdir).unwrap();
            fs::write(sdir.join("dep-graph.bin"), format!("dg-{idx}")).unwrap();
            fs::write(sdir.join("query-cache.bin"), format!("qc-{idx}")).unwrap();
            fs::write(sdir.join("obj.o"), vec![idx; 4096]).unwrap();
            thread::sleep(Duration::from_millis(15));
            let sid = snapshot_incremental_session_for_dir(
                &store,
                &inc,
                "demo",
                Some("demo-unit1"),
                unit,
                BTreeMap::new(),
            )
            .unwrap()
            .unwrap();
            sids.push(sid);
        }

        let index_dir = store
            .root()
            .join("sessions")
            .join("index")
            .join(&unit.0.to_hex()[..2])
            .join(unit.0.to_hex());
        let json_count = fs::read_dir(&index_dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("json"))
            .count();
        assert_eq!(json_count, 3);
        assert!(store.load_session(sids[0]).is_err());
        assert!(store.load_session(sids[1]).is_err());
        assert!(store.load_session(sids[4]).is_ok());

        let fast = store.usage_fast().unwrap();
        assert!(fast.blob_bytes >= 5 * 4096);
        assert_eq!(fast.session_count, 3);

        let lease = store.shared_gc_lease().unwrap();
        assert!(store.try_gc_nonblocking(0).unwrap().is_none());
        drop(lease);

        let report = store.try_gc_nonblocking(0).unwrap().unwrap();
        assert_eq!(report.bytes_after, 0);
        let after = store.usage_fast().unwrap();
        assert_eq!(after.blob_bytes, 0);
        assert_eq!(after.blob_count, 0);
        assert_eq!(after.session_count, 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn incremental_session_skips_active_locks_and_isolates_sibling_crate_dirs() {
        let dir = temp_dir("inc-lock-isolation");
        let store = CasStore::open(dir.join("store")).unwrap();
        let unit = sample_unit("demo", TargetKind::Lib).unit_id();
        let inc = dir.join("inc");
        let ws = dir.join("ws");
        fs::create_dir_all(ws.join("src")).unwrap();
        fs::write(ws.join("src/lib.rs"), b"v1").unwrap();
        let bindings = RootBindings::new().with_root(Root::Ws, &ws);

        let lib_dir = inc.join("demo-lib111");
        let test_dir = inc.join("demo-test222");
        let lib_s1 = lib_dir.join("s-0000000001-aaaaaaa-final");
        let test_s1 = test_dir.join("s-0000000001-bbbbbbb-final");
        let test_s2 = test_dir.join("s-0000000002-ccccccc-final");
        fs::create_dir_all(&lib_s1).unwrap();
        fs::create_dir_all(&test_s1).unwrap();
        fs::create_dir_all(&test_s2).unwrap();
        fs::write(lib_s1.join("dep-graph.bin"), b"lib-dg-1").unwrap();
        fs::write(test_s1.join("dep-graph.bin"), b"test-dg-1").unwrap();
        fs::write(test_s2.join("dep-graph.bin"), b"test-dg-2").unwrap();

        let before = snapshot_crate_dir_stamps(&inc, "demo");
        thread::sleep(Duration::from_millis(15));
        let lib_s2 = lib_dir.join("s-0000000002-ddddddd-final");
        fs::create_dir_all(&lib_s2).unwrap();
        fs::write(lib_s2.join("dep-graph.bin"), b"lib-dg-2").unwrap();

        let updated = find_updated_crate_dir(&inc, "demo", &before);
        assert_eq!(updated.as_deref(), Some("demo-lib111"));

        let tracked_files: BTreeMap<_, _> = [(
            RPath::from_utf8(Root::Ws, "src/lib.rs").unwrap(),
            Digest::hash_bytes(b"v1"),
        )]
        .into_iter()
        .collect();
        let sid = snapshot_incremental_session_for_dir(
            &store,
            &inc,
            "demo",
            updated.as_deref(),
            unit,
            tracked_files.clone(),
        )
        .unwrap()
        .unwrap();
        assert!(store.load_session(sid).is_ok());

        assert_eq!(prune_incremental_crate_dir(&inc, "demo-lib111", 1), 1);
        assert!(!lib_s1.exists());
        assert!(lib_s2.exists());
        assert!(test_s1.exists());
        assert!(test_s2.exists());

        let inc_b = dir.join("inc-b");
        let target_dir = inc_b.join("demo-lib111");
        fs::create_dir_all(&target_dir).unwrap();
        let active_lock =
            hstn_sys::FileLock::acquire_exclusive(&target_dir.join("s-9999999999-active.lock"))
                .unwrap();
        assert!(crate_dir_has_active_lock(&target_dir));
        assert!(has_active_unit_lock(&store, &inc_b, unit));
        assert!(
            hydrate_best_fork_session_cached(&store, &inc_b, unit, &bindings, None)
                .unwrap()
                .is_none()
        );
        assert!(
            snapshot_incremental_session_for_dir(
                &store,
                &inc_b,
                "demo",
                Some("demo-lib111"),
                unit,
                tracked_files.clone(),
            )
            .unwrap()
            .is_none()
        );
        drop(active_lock);
        assert!(!has_active_unit_lock(&store, &inc_b, unit));
        assert_eq!(
            hydrate_best_fork_session_cached(&store, &inc_b, unit, &bindings, None).unwrap(),
            Some(sid)
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stats_delta_accumulates_subtracts_compacts_and_gc_cleans_staging() {
        let dir = temp_dir("stats-delta");
        let store = CasStore::open(dir.join("store")).unwrap();
        let delta_path = store.root().join("stats.delta");
        assert!(!delta_path.exists());

        let b1 = store.put_bytes(&vec![0x11; 1024]).unwrap();
        let b2 = store.put_bytes(&vec![0x22; 2048]).unwrap();
        assert!(delta_path.is_file());

        let sess = Session {
            depgraph: b1,
            qcache: b2,
            products: vec![],
        };
        let sid = store.publish_session(&sess).unwrap();
        let u1 = store.usage_fast().unwrap();
        assert_eq!(u1.blob_bytes, 3072);
        assert_eq!(u1.blob_count, 2);
        assert_eq!(u1.session_count, 1);

        assert!(store.remove_session_file(sid));
        let u2 = store.usage_fast().unwrap();
        assert_eq!(u2.session_count, 0);
        assert_eq!(u2.blob_bytes, 3072);
        assert_eq!(store.estimated_blob_bytes(), Some(3072));

        let exact = store.usage().unwrap();
        assert_eq!(exact, u2);
        assert!(!delta_path.exists());

        store.put_bytes(&vec![0x33; 512]).unwrap();
        assert!(delta_path.is_file());
        let recorded = fs::read(&delta_path).unwrap();
        let mut foreign = recorded.clone();
        foreign.extend_from_slice(b"0 0 0 0 0\n");
        fs::write(&delta_path, &foreign).unwrap();
        assert_eq!(store.estimated_blob_bytes(), None);

        let mut big_delta = recorded;
        while big_delta.len() <= 64 * 1024 {
            big_delta.extend_from_slice(b"0 0 0 0\n");
        }
        fs::write(&delta_path, &big_delta).unwrap();
        assert_eq!(store.estimated_blob_bytes(), Some(3584));
        let compacted = store.usage_fast().unwrap();
        assert_eq!(compacted.blob_bytes, 3584);
        assert_eq!(compacted.blob_count, 3);
        assert!(!delta_path.exists());

        let staging_dir = store.root().join("blobs").join(".staging");
        fs::create_dir_all(&staging_dir).unwrap();
        let stale_stage = staging_dir.join(".hstn-stage-9999-0-1");
        fs::write(&stale_stage, b"leftover").unwrap();
        hstn_sys::set_read_only(&stale_stage).unwrap();

        let report = store.gc(0).unwrap();
        assert_eq!(report.bytes_after, 0);
        assert!(!stale_stage.exists());
        assert!(!delta_path.exists());
        assert_eq!(store.usage_fast().unwrap().blob_count, 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn copy_and_scan_streaming_copies_hashes_and_catches_256k_boundary() {
        let dir = temp_dir("single-pass-copy");
        let needle = b"hstn-256k-boundary-marker";
        let mut payload = vec![b'a'; 256 * 1024 - 8];
        payload.extend_from_slice(needle);
        payload.extend_from_slice(&vec![b'b'; 8192]);
        let src = dir.join("src.rlib");
        let dst = dir.join("dst.rlib");
        fs::write(&src, &payload).unwrap();

        let (digest, matched, written) =
            store::copy_and_scan_streaming(&src, &dst, &[(Root::Ws, needle.to_vec())]).unwrap();
        assert_eq!(digest, Digest::hash_bytes(&payload));
        assert_eq!(matched, vec![Root::Ws]);
        assert_eq!(written, payload.len() as u64);
        assert_eq!(fs::read(&dst).unwrap(), payload);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn digest_cache_oracle_and_fork_hydration_validate_and_detect_corruption() {
        let dir = temp_dir("oracle-digest-cache");
        let ws = dir.join("ws");
        let target = dir.join("target");
        fs::create_dir_all(ws.join("src")).unwrap();
        let src_file = ws.join("src/lib.rs");
        fs::write(&src_file, b"pub fn x() -> u32 { 1 }\n").unwrap();

        let store = CasStore::open(dir.join("store")).unwrap();
        let cache = DigestCache::open(store.root());
        let rmeta = store.put_bytes(b"rmeta-cached-payload").unwrap();
        let diag = store.put_bytes(b"{}").unwrap();
        cache.seed(&store.blob_path(&rmeta), rmeta);
        cache.seed(&store.blob_path(&diag), diag);

        let src_rpath = RPath::from_utf8(Root::Ws, "src/lib.rs").unwrap();
        let src_digest = cache.hash_file(&src_file).unwrap();
        let unit = sample_unit("cached_demo", TargetKind::Lib).unit_id();
        let generation = Generation {
            reads: vec![Read::File {
                path: src_rpath.clone(),
                digest: src_digest,
            }],
            ..rlib_generation(sample_probe("cached_demo"), rmeta, diag)
        };
        let probe = generation.probe;
        store.publish_generation(&generation).unwrap();

        let bindings = RootBindings::new()
            .with_root(Root::Ws, &ws)
            .with_root(Root::Target, &target);
        let oracle = FsOracle::new(bindings.clone(), &store).with_digest_cache(&cache);
        assert!(lookup_validated(&store, probe, &oracle).unwrap().is_some());

        let blob_path = store.blob_path(&rmeta);
        hstn_sys::set_owner_writable(&blob_path).unwrap();
        fs::write(&blob_path, b"corrupted-bytes-here").unwrap();
        assert!(lookup_validated(&store, probe, &oracle).unwrap().is_none());

        let inc_a = dir.join("inc-a");
        commit_session(
            &inc_a,
            "cached_demo-111",
            "s-0001-aaa",
            &[
                ("dep-graph.bin", b"dg-cached"),
                ("query-cache.bin", b"qc-cached"),
            ],
        );
        let files_map: BTreeMap<_, _> = [(src_rpath, src_digest)].into_iter().collect();
        let sid = snapshot_incremental_session_for_dir(
            &store,
            &inc_a,
            "cached_demo",
            None,
            unit,
            files_map,
        )
        .unwrap()
        .unwrap();

        let inc_b = dir.join("inc-b");
        fs::create_dir_all(&inc_b).unwrap();
        let hydrated =
            hydrate_best_fork_session_cached(&store, &inc_b, unit, &bindings, Some(&cache))
                .unwrap();
        assert_eq!(hydrated, Some(sid));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn env_settings_default_when_unset_or_empty_and_reject_everything_else() {
        let dir = temp_dir("disk-parse");
        assert!(hstn_sys::available_disk_bytes(&dir).unwrap() > 0);
        assert_eq!(parse_byte_size("0"), Some(0));
        assert_eq!(parse_byte_size("1G"), Some(1 << 30));
        assert_eq!(parse_byte_size("512MiB"), Some(512 << 20));
        assert_eq!(parse_byte_size("bad"), None);

        let os = |raw: &'static str| Some(OsStr::new(raw));
        assert_eq!(config::CAP.parse(None).unwrap(), None);
        assert_eq!(config::CAP.parse(os("")).unwrap(), None);
        assert_eq!(config::CAP.parse(os("20G")).unwrap(), Some(20 << 30));
        let cap_err = config::CAP.parse(os("1T")).unwrap_err();
        assert_eq!(cap_err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(cap_err.to_string().contains("HSTN_CAP"), "{cap_err}");

        let disk_err = config::MIN_FREE_DISK.parse(os("lots")).unwrap_err();
        assert!(
            disk_err.to_string().contains("HSTN_MIN_FREE_DISK"),
            "{disk_err}"
        );
        assert_eq!(
            config::MIN_FREE_DISK.parse(os("512M")).unwrap(),
            Some(512 << 20)
        );

        assert_eq!(config::MAX_UNIT_SESSIONS.parse(os("5")).unwrap(), Some(5));
        let sessions_err = config::MAX_UNIT_SESSIONS.parse(os("-1")).unwrap_err();
        assert!(
            sessions_err.to_string().contains("HSTN_MAX_UNIT_SESSIONS"),
            "{sessions_err}"
        );

        assert_eq!(config::REMOTE_WRITE.parse(os("1")).unwrap(), Some(true));
        assert_eq!(
            config::REMOTE_WRITE.parse(os("false")).unwrap(),
            Some(false)
        );
        let write_err = config::REMOTE_WRITE.parse(os("yes")).unwrap_err();
        assert!(
            write_err.to_string().contains("HSTN_REMOTE_WRITE"),
            "{write_err}"
        );

        for setting in [&config::NO_REUSE, &config::FAST_LINKER, &config::AUTO_GC] {
            assert_eq!(setting.parse(os("1")).unwrap(), Some(true));
            assert_eq!(setting.parse(os("0")).unwrap(), Some(false));
            assert!(setting.parse(os("on")).is_err());
        }
        assert_eq!(config::TAIL_THREADS.parse(os("1")).unwrap(), Some(1));
        assert_eq!(config::TAIL_THREADS.parse(os("16")).unwrap(), Some(16));
        for raw in ["0", "17", "many"] {
            let err = config::TAIL_THREADS.parse(os(raw)).unwrap_err();
            assert!(err.to_string().contains("HSTN_TAIL_THREADS"), "{err}");
        }

        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let url_err = config::REMOTE_URL
                .parse(Some(OsStr::from_bytes(b"http://\xFF")))
                .unwrap_err();
            assert!(url_err.to_string().contains("HSTN_REMOTE_URL"), "{url_err}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hstn_home_is_always_absolute_and_never_guesses_a_base() {
        let resolve = |explicit: Option<&str>, user: &str| {
            config::resolve_home_dir(
                "HSTN_HOME",
                explicit.map(OsString::from),
                Some(user.into()),
                &[".cache", "hstn"],
            )
        };
        let explicit = resolve(Some("relative/home"), "/users/x").unwrap();
        assert_eq!(explicit, std::path::absolute("relative/home").unwrap());

        let derived = resolve(Some(""), "relative-user").unwrap();
        assert_eq!(
            derived,
            std::path::absolute("relative-user/.cache/hstn").unwrap()
        );

        let missing = resolve(None, "").unwrap_err();
        assert_eq!(missing.kind(), std::io::ErrorKind::NotFound);
        assert!(hstn_home().unwrap().is_absolute());
        assert!(cargo_home().unwrap().is_absolute());
    }

    #[test]
    fn compiler_driver_resolves_the_override_then_the_sibling_and_requires_a_file() {
        let dir = temp_dir("driver-resolve");
        let bin = dir.join("bin");
        let elsewhere = dir.join("elsewhere");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(&elsewhere).unwrap();
        let driver_name = format!("hstn-rustc-driver{}", std::env::consts::EXE_SUFFIX);
        let shim = bin.join("hstn-rustc");
        let sibling = bin.join(&driver_name);
        let custom = elsewhere.join("custom-driver");

        let missing = config::select_compiler_driver(None, &shim).unwrap_err();
        assert_eq!(missing.kind(), std::io::ErrorKind::NotFound);

        fs::write(&shim, b"shim").unwrap();
        let missing = config::select_compiler_driver(None, &shim).unwrap_err();
        assert_eq!(missing.kind(), std::io::ErrorKind::NotFound);

        fs::write(&sibling, b"driver").unwrap();
        let canonical_sibling = fs::canonicalize(&sibling).unwrap();
        assert_eq!(
            config::select_compiler_driver(None, &shim).unwrap(),
            canonical_sibling
        );
        assert_eq!(
            config::select_compiler_driver(Some(OsString::new()), &shim).unwrap(),
            canonical_sibling
        );
        #[cfg(unix)]
        {
            let linked_shim = elsewhere.join("hstn-rustc");
            std::os::unix::fs::symlink(&shim, &linked_shim).unwrap();
            assert_eq!(
                config::select_compiler_driver(None, &linked_shim).unwrap(),
                canonical_sibling
            );
        }

        let dangling =
            config::select_compiler_driver(Some(custom.clone().into()), &shim).unwrap_err();
        assert_eq!(dangling.kind(), std::io::ErrorKind::NotFound);
        assert!(
            dangling.to_string().contains("HSTN_RUSTC_DRIVER"),
            "{dangling}"
        );

        fs::write(&custom, b"driver").unwrap();
        assert_eq!(
            config::select_compiler_driver(Some(custom.clone().into()), &shim).unwrap(),
            custom
        );

        let _ = fs::remove_dir_all(&dir);
    }

    fn rendezvous_index_reads(upstream: SocketAddr) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let reads = Arc::new(Barrier::new(2));
        thread::spawn(move || {
            for client in listener.incoming() {
                let mut client = client.unwrap();
                let reads = Arc::clone(&reads);
                thread::spawn(move || {
                    let mut request = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let (head, body) = loop {
                        if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                            let head = String::from_utf8_lossy(&request[..end]).into_owned();
                            let length = head
                                .lines()
                                .find_map(|line| line.strip_prefix("Content-Length: "))
                                .map_or(0, |value| value.parse::<usize>().unwrap());
                            if request.len() >= end + 4 + length {
                                break (head, request[end + 4..].to_vec());
                            }
                        }
                        let read = client.read(&mut chunk).unwrap();
                        if read == 0 {
                            return;
                        }
                        request.extend_from_slice(&chunk[..read]);
                    };
                    let forwarded: Vec<&str> = head
                        .split("\r\n")
                        .filter(|line| !line.starts_with("Connection:"))
                        .chain(["Connection: close", "", ""])
                        .collect();
                    let mut server = TcpStream::connect(upstream).unwrap();
                    server.write_all(forwarded.join("\r\n").as_bytes()).unwrap();
                    server.write_all(&body).unwrap();
                    let mut response = Vec::new();
                    server.read_to_end(&mut response).unwrap();
                    if head.starts_with("GET ") && head.contains("/index ") {
                        reads.wait();
                    }
                    let _ = client.write_all(&response);
                });
            }
        });
        addr
    }

    #[test]
    fn interleaved_http_writers_both_stay_among_the_fetched_index_entries() {
        let dir = temp_dir("interleaved-writers");
        let data = dir.join("srv-data");
        let srv =
            spawn_cas_server(CasServerConfig::new("127.0.0.1:0", &data, None).unwrap()).unwrap();
        let store = CasStore::open(dir.join("home")).unwrap();
        let probe = sample_probe("interleaved");
        let generation = |tag: &str| {
            let blob = store.put_bytes(tag.as_bytes()).unwrap();
            let generation = rlib_generation(probe, blob, blob);
            store.publish_generation(&generation).unwrap();
            generation
        };
        let writer = |url: &str| RemoteCas::new(RemoteConfig::parse_url(url, true, None).unwrap());
        for tag in ["seed-1", "seed-2", "seed-3"] {
            writer(&srv.url())
                .push_generation(&store, &generation(tag))
                .unwrap();
        }

        let proxy = format!("http://{}", rendezvous_index_reads(srv.addr()));
        let racers = [generation("writer-a"), generation("writer-b")];
        thread::scope(|scope| {
            for racer in &racers {
                scope.spawn(|| writer(&proxy).push_generation(&store, racer).unwrap());
            }
        });

        let probe_hex = probe.0.to_hex();
        let index_path = data
            .join("v1/probes")
            .join(&probe_hex[..2])
            .join(probe_hex)
            .join("index");
        let index = ProbeIndex::parse(&fs::read(index_path).unwrap()).unwrap();
        let fetched: Vec<Digest> = index.entries().iter().copied().take(4).collect();
        for racer in &racers {
            let digest = Digest::hash_bytes(&hstn_core::encode_generation(racer));
            assert!(fetched.contains(&digest), "{fetched:?}");
        }

        srv.stop().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn blob_installs_stage_in_the_directory_gc_cleans() {
        let dir = temp_dir("blob-staging");
        let store = CasStore::open(dir.join("store")).unwrap();
        let staging = store.root().join("blobs").join(".staging");
        fs::write(&staging, b"not a directory").unwrap();
        let needles: [((), Vec<u8>); 0] = [];
        assert!(store.put_bytes(b"one").is_err());
        assert!(
            store
                .put_verified_blob_bytes(&Digest::hash_bytes(b"two"), b"two")
                .is_err()
        );
        assert!(store.put_bytes_and_scan(b"three", &needles).is_err());

        fs::remove_file(&staging).unwrap();
        let blob = store.put_bytes(b"one").unwrap();
        assert!(store.verify_blob(&blob));
        let orphan = staging.join(".hstn-stage-9999-0-1");
        fs::write(&orphan, b"interrupted install").unwrap();
        store.gc(u64::MAX).unwrap();
        assert!(!orphan.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn gc_evicts_newer_sessions_before_older_generations() {
        let dir = temp_dir("gc-sessions-before-generations");
        let store = CasStore::open(dir.join("store")).unwrap();
        let unit = sample_unit("demo", TargetKind::Lib).unit_id();

        let gen_blob = store.put_bytes(&vec![0x33; 24 * 1024]).unwrap();
        let diag_blob = store.put_bytes(b"gen-diag").unwrap();
        let generation = rlib_generation(sample_probe("exact_hit"), gen_blob, diag_blob);
        store.publish_generation(&generation).unwrap();

        thread::sleep(Duration::from_millis(30));

        let sess_blob = Digest::hash_bytes(&[0x11; 32 * 1024]);
        let inc = dir.join("inc");
        commit_session(
            &inc,
            "demo-hash",
            "s-0001-aaaa",
            &[
                ("dep-graph.bin", b"dg-new"),
                ("query-cache.bin", b"qc-new"),
                ("big.o", &[0x11; 32 * 1024]),
            ],
        );
        let _sid =
            snapshot_incremental_session_for_dir(&store, &inc, "demo", None, unit, BTreeMap::new())
                .unwrap()
                .unwrap();
        assert!(store.has_blob(&sess_blob));

        let cap = 36 * 1024;
        let report = store.gc(cap).unwrap();
        assert!(report.bytes_after <= cap);
        assert_eq!(report.removed_sessions, 1);
        assert_eq!(report.removed_generations, 0);
        assert!(!store.has_blob(&sess_blob));
        assert!(store.has_blob(&gen_blob));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_gc_runs_only_above_the_cap_plus_a_quarter() {
        let dir = temp_dir("gc-threshold");
        let store = CasStore::open(dir.join("store")).unwrap();
        let blob = store.put_bytes(&[7u8; 1000]).unwrap();
        assert_eq!(store.gc_if_over_cap(800).unwrap(), None);
        assert!(store.has_blob(&blob));
        assert!(store.gc_if_over_cap(799).unwrap().is_some());
        assert!(!store.has_blob(&blob));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn health_probe_separates_bad_tokens_from_non_http_listeners() {
        let dir = temp_dir("health");
        let srv = spawn_cas_server(
            CasServerConfig::new("127.0.0.1:0", dir.join("srv-data"), token("right")).unwrap(),
        )
        .unwrap();
        let health = |url: &str, secret: &str| {
            RemoteCas::new(RemoteConfig::parse_url(url, false, token(secret)).unwrap())
                .probe_health()
        };
        let prefixed = format!("{}/team/cache", srv.url());
        assert_eq!(health(&prefixed, "right"), RemoteHealth::Reachable);
        assert_eq!(health(&prefixed, "wrong"), RemoteHealth::Unauthorized);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let banner = format!("http://{}", listener.local_addr().unwrap());
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.read(&mut [0u8; 1024]);
            let _ = stream.write_all(b"SSH-2.0-not-http\r\n\r\n");
        });
        assert_eq!(health(&banner, "right"), RemoteHealth::Unreachable);

        srv.stop().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn serving_beyond_loopback_requires_a_token() {
        let config = |bind: &str, secret| CasServerConfig::new(bind, "unused", secret);
        for bind in ["0.0.0.0:0", "[::]:0", "192.0.2.1:0"] {
            let denied = config(bind, None).err().unwrap();
            assert_eq!(denied.kind(), std::io::ErrorKind::PermissionDenied);
        }
        assert!(config("127.0.0.1:0", None).is_ok());
        assert!(config("[::1]:0", None).is_ok());
        assert!(config("0.0.0.0:0", token("secret")).is_ok());
    }

    #[test]
    fn watch_digests_accept_only_their_wire_forms() {
        let digest = Digest::hash_bytes(b"watched");
        for watch in [
            WatchDigest::File(digest),
            WatchDigest::Dir(digest),
            WatchDigest::Missing,
        ] {
            assert_eq!(WatchDigest::parse(&watch.encode()), Some(watch));
        }
        let shouted = digest.to_hex().to_uppercase();
        for raw in ["", "garbage", "dir:", "dir:missing", "Missing", &shouted] {
            assert_eq!(WatchDigest::parse(raw), None, "{raw:?}");
        }
        let entry = format!(
            r#"{{"env":[],"files":[["$WS/a","garbage"]],"pinned":[],"result":"{}","scan":null}}"#,
            digest.to_hex()
        );
        assert!(ScriptEntry::parse(entry.as_bytes()).is_err());
    }

    #[test]
    fn run_events_round_trip_through_the_log() {
        let events = [
            (RunEvent::Probe, "probe"),
            (RunEvent::Hit("a".into()), "hit a"),
            (RunEvent::Miss("a".into()), "miss a"),
            (RunEvent::ForkHit("a".into()), "fork-hit a"),
            (RunEvent::ScriptHit("a-b".into()), "script-hit a-b"),
            (RunEvent::ScriptMiss("a-b".into()), "script-miss a-b"),
            (
                RunEvent::Private {
                    crate_name: "a".into(),
                    reason: "store-error".into(),
                },
                "private a store-error",
            ),
            (
                RunEvent::Unleased {
                    crate_name: "a".into(),
                    reason: "sysctl hw.memsize failed".into(),
                },
                "unleased a sysctl hw.memsize failed",
            ),
        ];
        let dir = temp_dir("run-events");
        let log = dir.join("run.log");
        for (event, line) in &events {
            assert_eq!(event.encode(), *line);
            event.append(&log).unwrap();
        }
        let parsed: Vec<_> = fs::read_to_string(&log)
            .unwrap()
            .lines()
            .map(|line| RunEvent::parse(line).unwrap())
            .collect();
        assert_eq!(parsed, events.map(|(event, _)| event));

        let wrapped = RunEvent::Private {
            crate_name: "a".into(),
            reason: "first\nhit forged".into(),
        };
        assert_eq!(wrapped.encode(), "private a first hit forged");
        for line in ["", "hit", "hit ", "hit a b", "unknown a"] {
            assert_eq!(RunEvent::parse(line), None, "{line:?}");
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
