pub mod digest_cache;
pub mod leases;
pub mod oracle;
pub mod session;
pub mod singleflight;
pub mod store;

pub use digest_cache::DigestCache;
pub use leases::{LeaseGuard, LeaseTable, RssStore, live_host_budget};
pub use oracle::{FsOracle, RootBindings, hash_tree};
pub use session::{
    SessionForkRecord, hydrate_best_fork_session, hydrate_fork_session_with_files,
    prune_incremental_sessions, snapshot_incremental_session,
};
pub use singleflight::{ProducerGuard, SingleflightOutcome, enter_singleflight, lookup_validated};
pub use store::{
    CasStore, GcReport, IntegrityReport, StoreUsage, hash_file_streaming, scan_file_streaming,
};

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};
    use std::thread;
    use std::time::Duration;

    use hstn_core::{
        AdmissionDecision, AdmissionRequest, ArchiveMember, ArgToken, Body, Budget, CrateType,
        Digest, ExternMap, Generation, Interface, MemoryPressure, Phase, ProbeSpec, RPath, Read,
        Root, RssKey, Session, TargetKind, UnitSpec, View, ViewEntry, Warmth,
    };

    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hstn-rt-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_unit(pkg: &str, kind: TargetKind) -> UnitSpec {
        UnitSpec {
            pkg: pkg.into(),
            target_kind: kind,
            demanded_crate_types: [CrateType::Rlib].into_iter().collect(),
            profile: "dev".into(),
            features: Default::default(),
            target_spec: "aarch64-apple-darwin".into(),
        }
    }

    #[test]
    fn cas_fs_oracle_validates_and_catches_real_mutations() {
        let dir = temp_dir("oracle");
        let ws = dir.join("ws");
        let target = dir.join("target");
        fs::create_dir_all(ws.join("src")).unwrap();
        fs::create_dir_all(ws.join("macros")).unwrap();
        fs::write(ws.join("src/lib.rs"), b"pub fn answer() -> u32 { 42 }\n").unwrap();
        fs::write(ws.join("macros/lib.rs"), b"pub fn derive() {}\n").unwrap();

        let store = CasStore::open(dir.join("store")).unwrap();
        let rmeta = store.put_bytes(b"rmeta-bytes").unwrap();
        let obj = store.put_bytes(b"obj-bytes").unwrap();
        let spans = store.put_bytes(b"spans-bytes").unwrap();
        let dbg = store.put_bytes(b"dbg-bytes").unwrap();
        let diag = store.put_bytes(b"").unwrap();
        let dbg_root = store.put_bytes(b"dbg-root-bytes").unwrap();

        let src_rpath = RPath::from_utf8(Root::Ws, "src/lib.rs").unwrap();
        let absent_rpath = RPath::from_utf8(Root::Ws, "src/extra.rs").unwrap();
        let tree_rpath = RPath::from_utf8(Root::Ws, "macros").unwrap();

        let src_digest = hash_file_streaming(&ws.join("src/lib.rs")).unwrap();
        let tree_digest = hash_tree(&ws.join("macros")).unwrap();

        let probe = ProbeSpec {
            bundle: Digest::hash_bytes(b"bundle"),
            host: "test-host".into(),
            linker_id: Digest::hash_bytes(b"lld"),
            unit_id: sample_unit("demo", TargetKind::Lib).unit_id(),
            args: vec![ArgToken::Path(src_rpath.clone())],
            externs: ExternMap::default(),
        }
        .probe_id();

        let generation = Generation {
            probe,
            reads: vec![
                Read::File {
                    path: src_rpath.clone(),
                    digest: src_digest,
                },
                Read::Absent {
                    path: absent_rpath.clone(),
                },
                Read::Env {
                    name: "HSTN_TEST_FLAG".into(),
                    value: Some(Digest::hash_bytes(b"1")),
                },
                Read::Tree {
                    path: tree_rpath,
                    digest: tree_digest,
                },
            ],
            interface: Interface { rmeta },
            body: Body {
                members: vec![ArchiveMember {
                    name: "cgu.0.o".into(),
                    digest: obj,
                }],
                spans,
                debug: vec![dbg],
            },
            diagnostics: diag,
            session: None,
            debug_roots: vec![dbg_root],
        };
        store.publish_generation(&generation).unwrap();

        let bindings = RootBindings::new()
            .with_root(Root::Ws, &ws)
            .with_root(Root::Target, &target);
        let env_ok: BTreeMap<String, Vec<u8>> =
            [("HSTN_TEST_FLAG".into(), b"1".to_vec())].into_iter().collect();
        let oracle = FsOracle::new(bindings.clone(), &store).with_env_overrides(env_ok.clone());
        assert!(lookup_validated(&store, probe, &oracle).unwrap().is_some());

        fs::write(ws.join("src/extra.rs"), b"mod extra;\n").unwrap();
        assert!(lookup_validated(&store, probe, &oracle).unwrap().is_none());
        fs::remove_file(ws.join("src/extra.rs")).unwrap();
        assert!(lookup_validated(&store, probe, &oracle).unwrap().is_some());

        fs::write(ws.join("macros/lib.rs"), b"pub fn derive_v2() {}\n").unwrap();
        assert!(lookup_validated(&store, probe, &oracle).unwrap().is_none());
        fs::write(ws.join("macros/lib.rs"), b"pub fn derive() {}\n").unwrap();

        let env_bad: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        let oracle_bad_env = FsOracle::new(bindings, &store).with_env_overrides(env_bad);
        assert!(lookup_validated(&store, probe, &oracle_bad_env).unwrap().is_none());

        let report = store.verify_integrity().unwrap();
        assert_eq!(report.corrupt_blobs.len(), 0);
        assert_eq!(report.corrupt_generations.len(), 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn roots_only_view_materializes_and_gc_protects_pinned_debug_roots() {
        let dir = temp_dir("view-gc");
        let target = dir.join("target");
        let store = CasStore::open(dir.join("store")).unwrap();

        let bin_blob = store.put_bytes(&vec![0xAA; 8192]).unwrap();
        let dbg_blob = store.put_bytes(&vec![0xBB; 4096]).unwrap();
        let old_blob = store.put_bytes(&vec![0xCC; 16384]).unwrap();
        let diag = store.put_bytes(b"").unwrap();
        let spans = store.put_bytes(b"s").unwrap();

        let view = View::new(vec![ViewEntry {
            target_rel: RPath::from_utf8(Root::Target, "debug/demo").unwrap(),
            blob: bin_blob,
            executable: true,
        }])
        .unwrap();
        store.save_view("demo", &view).unwrap();
        store.materialize_view(&target, &view).unwrap();
        assert_eq!(fs::read(target.join("debug/demo")).unwrap(), vec![0xAA; 8192]);

        let pinned_gen = Generation {
            probe: ProbeSpec {
                bundle: Digest::hash_bytes(b"b"),
                host: "h".into(),
                linker_id: Digest::hash_bytes(b"l"),
                unit_id: sample_unit("pinned", TargetKind::Bin).unit_id(),
                args: vec![],
                externs: ExternMap::default(),
            }
            .probe_id(),
            reads: vec![],
            interface: Interface { rmeta: bin_blob },
            body: Body {
                members: vec![],
                spans,
                debug: vec![],
            },
            diagnostics: diag,
            session: None,
            debug_roots: vec![dbg_blob],
        };
        let evictable_gen = Generation {
            probe: ProbeSpec {
                bundle: Digest::hash_bytes(b"b"),
                host: "h".into(),
                linker_id: Digest::hash_bytes(b"l"),
                unit_id: sample_unit("evict", TargetKind::Lib).unit_id(),
                args: vec![],
                externs: ExternMap::default(),
            }
            .probe_id(),
            reads: vec![],
            interface: Interface { rmeta: old_blob },
            body: Body {
                members: vec![],
                spans,
                debug: vec![],
            },
            diagnostics: diag,
            session: None,
            debug_roots: vec![],
        };
        store.publish_generation(&pinned_gen).unwrap();
        store.publish_generation(&evictable_gen).unwrap();

        let report = store.gc(1024, &[]).unwrap();
        assert_eq!(report.removed_generations, 1);
        assert!(store.has_blob(&bin_blob));
        assert!(store.has_blob(&dbg_blob));
        assert!(!store.has_blob(&old_blob));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn five_concurrent_misses_run_producer_exactly_once() {
        let dir = temp_dir("singleflight");
        let store = Arc::new(CasStore::open(dir.join("store")).unwrap());
        let probe = ProbeSpec {
            bundle: Digest::hash_bytes(b"b"),
            host: "h".into(),
            linker_id: Digest::hash_bytes(b"l"),
            unit_id: sample_unit("shared_dep", TargetKind::Lib).unit_id(),
            args: vec![],
            externs: ExternMap::default(),
        }
        .probe_id();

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
                    match enter_singleflight(&store, probe, &oracle).unwrap() {
                        SingleflightOutcome::Produce(guard) => {
                            produced.fetch_add(1, Ordering::SeqCst);
                            thread::sleep(Duration::from_millis(60));
                            let rmeta = store.put_bytes(b"rmeta").unwrap();
                            let spans = store.put_bytes(b"spans").unwrap();
                            let diag = store.put_bytes(b"").unwrap();
                            let generation = Generation {
                                probe,
                                reads: vec![],
                                interface: Interface { rmeta },
                                body: Body {
                                    members: vec![],
                                    spans,
                                    debug: vec![],
                                },
                                diagnostics: diag,
                                session: None,
                                debug_roots: vec![],
                            };
                            store.publish_generation(&generation).unwrap();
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
            package_family: "monolith".into(),
            phase: Phase::Front,
            predicted_bytes: 6 << 30,
            threads: 1,
            priority: true,
        };
        let test_req = AdmissionRequest {
            unit: test_unit,
            package_family: "monolith".into(),
            phase: Phase::Front,
            predicted_bytes: 7 << 30,
            threads: 1,
            priority: true,
        };

        let (lib_guard, dec1) = table.try_admit(&lib_req, &budget).unwrap().unwrap();
        assert_eq!(dec1, AdmissionDecision::Admit);
        let err = table.try_admit(&test_req, &budget).unwrap().err();
        assert!(matches!(err, Some(AdmissionDecision::Wait(_))));
        drop(lib_guard);

        let (_test_guard, dec2) = table.try_admit(&test_req, &budget).unwrap().unwrap();
        assert_eq!(dec2, AdmissionDecision::Admit);

        let rss = RssStore::open(&dir).unwrap();
        let warm_key = RssKey {
            unit: test_unit,
            phase: Phase::Front,
            warmth: Warmth::Warm { dirty_cgu_bucket: 1 },
        };
        let link_key = RssKey {
            unit: lib_unit,
            phase: Phase::Link,
            warmth: Warmth::Cold,
        };
        rss.record(warm_key, 5_800 << 20).unwrap();
        rss.record(link_key, 1_760 << 20).unwrap();
        let loaded = rss.load();
        assert_eq!(loaded.predict(warm_key, 0), 5_800 << 20);
        assert_eq!(loaded.predict(link_key, 0), 1_760 << 20);

        let store = CasStore::open(dir.clone()).unwrap();
        let dg = store.put_bytes(b"dg").unwrap();
        let qc = store.put_bytes(b"qc").unwrap();
        let sess = Session {
            base: None,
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

        let inc_a = dir.join("inc-a");
        let sess_a1 = inc_a.join("demo-abc123-main").join("s-0000000001-aaaaaaa-final");
        fs::create_dir_all(&sess_a1).unwrap();
        fs::write(sess_a1.join("dep-graph.bin"), b"dg-v1").unwrap();
        fs::write(sess_a1.join("query-cache.bin"), b"qc-v1").unwrap();
        fs::write(sess_a1.join("work-products.bin"), b"wp-v1").unwrap();
        fs::write(sess_a1.join("cgu0.o"), b"obj-v1").unwrap();
        fs::write(inc_a.join("demo-abc123-main").join("s-0000000001-aaaaaaa.lock"), b"").unwrap();

        let fa = RPath::from_utf8(Root::Ws, "src/a.rs").unwrap();
        let fb = RPath::from_utf8(Root::Ws, "src/b.rs").unwrap();
        let fc = RPath::from_utf8(Root::Ws, "src/c.rs").unwrap();
        let files_v1: BTreeMap<_, _> = [
            (fa.clone(), Digest::hash_bytes(b"a1")),
            (fb.clone(), Digest::hash_bytes(b"b0")),
            (fc.clone(), Digest::hash_bytes(b"c0")),
        ]
        .into_iter()
        .collect();
        let sid1 = snapshot_incremental_session(&store, &inc_a, "demo", unit, files_v1)
            .unwrap()
            .unwrap();

        let sess_a2 = inc_a.join("demo-abc123-main").join("s-0000000002-bbbbbbb-final");
        fs::create_dir_all(&sess_a2).unwrap();
        fs::write(sess_a2.join("dep-graph.bin"), b"dg-v2").unwrap();
        fs::write(sess_a2.join("query-cache.bin"), b"qc-v2").unwrap();
        fs::write(sess_a2.join("work-products.bin"), b"wp-v2").unwrap();
        fs::write(sess_a2.join("cgu0.o"), b"obj-v2").unwrap();
        fs::write(inc_a.join("demo-abc123-main").join("s-0000000002-bbbbbbb.lock"), b"").unwrap();

        let files_v2: BTreeMap<_, _> = [
            (fa.clone(), Digest::hash_bytes(b"a1")),
            (fb.clone(), Digest::hash_bytes(b"b1")),
            (fc.clone(), Digest::hash_bytes(b"c1")),
        ]
        .into_iter()
        .collect();
        let sid2 = snapshot_incremental_session(&store, &inc_a, "demo", unit, files_v2)
            .unwrap()
            .unwrap();
        assert_ne!(sid1, sid2);

        let inc_b = dir.join("inc-b");
        fs::create_dir_all(&inc_b).unwrap();
        let current_b: BTreeMap<_, _> = [
            (fa, Digest::hash_bytes(b"a1")),
            (fb, Digest::hash_bytes(b"b1")),
            (fc, Digest::hash_bytes(b"c2")),
        ]
        .into_iter()
        .collect();
        let hydrated = hydrate_fork_session_with_files(&store, &inc_b, unit, &current_b)
            .unwrap()
            .unwrap();
        assert_eq!(hydrated, sid2);
        let target_dg = inc_b
            .join("demo-abc123-main")
            .join("s-0000000002-bbbbbbb-final")
            .join("dep-graph.bin");
        assert_eq!(fs::read(&target_dg).unwrap(), b"dg-v2");
        assert!(
            hydrate_fork_session_with_files(&store, &inc_b, unit, &current_b)
                .unwrap()
                .is_none()
        );

        let held_lock = hstn_sys::FileLock::acquire_exclusive(
            &inc_a.join("demo-abc123-main").join("s-0000000001-aaaaaaa.lock"),
        )
        .unwrap();
        assert_eq!(prune_incremental_sessions(&inc_a, "demo", 1), 0);
        drop(held_lock);
        assert_eq!(prune_incremental_sessions(&inc_a, "demo", 1), 1);
        assert!(!sess_a1.exists());
        assert!(sess_a2.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn put_file_and_scan_catches_chunk_boundary_taint_and_gc_pins_sessions() {
        let dir = temp_dir("cow-scan");
        let store = CasStore::open(dir.join("store")).unwrap();
        let needle = b"hstn-boundary-secret-root-path";
        let mut payload = vec![b'x'; 64 * 1024 - 10];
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

        let dg = store.put_bytes(b"session-dg").unwrap();
        let qc = store.put_bytes(b"session-qc").unwrap();
        let sess = Session {
            base: None,
            depgraph: dg,
            qcache: qc,
            products: vec![digest],
        };
        store.publish_session(&sess).unwrap();
        let report = store.gc(0, &[]).unwrap();
        assert_eq!(report.removed_blobs, 0);
        assert!(store.has_blob(&digest));
        assert!(store.has_blob(&dg));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn digest_cache_invalidates_same_size_and_inode_replacement() {
        let dir = temp_dir("digest-cache");
        let cache = DigestCache::open(&dir.join("store"));
        let target = dir.join("libdep.rlib");
        fs::write(&target, b"12345678").unwrap();
        let d1 = cache.hash_file(&target).unwrap();
        assert_eq!(d1, Digest::hash_bytes(b"12345678"));

        thread::sleep(Duration::from_millis(25));
        fs::write(&target, b"abcdefgh").unwrap();
        let d2 = cache.hash_file(&target).unwrap();
        assert_eq!(d2, Digest::hash_bytes(b"abcdefgh"));
        assert_ne!(d1, d2);

        let staged = dir.join("libdep.new");
        fs::write(&staged, b"ABCDEFGH").unwrap();
        fs::rename(&staged, &target).unwrap();
        let d3 = cache.hash_file(&target).unwrap();
        assert_eq!(d3, Digest::hash_bytes(b"ABCDEFGH"));
        assert_ne!(d2, d3);

        let _ = fs::remove_dir_all(&dir);
    }
}
