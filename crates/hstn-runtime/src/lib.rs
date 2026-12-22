pub mod digest_cache;
pub mod leases;
pub mod oracle;
pub mod remote;
pub mod server;
pub mod session;
pub mod singleflight;
pub mod store;

pub use digest_cache::DigestCache;
pub use leases::{LeaseGuard, LeaseTable, RssStore, live_host_budget};
pub use oracle::{FsOracle, RootBindings, hash_tree};
pub use remote::{RemoteCas, RemoteConfig, RemoteEndpoint, RemoteHealth};
pub use server::{CasServerConfig, RunningCasServer, serve_cas_blocking, spawn_cas_server};
pub use session::{
    SessionForkRecord, crate_dir_has_active_lock, find_updated_crate_dir, has_active_unit_lock,
    hydrate_best_fork_session, hydrate_best_fork_session_cached, hydrate_fork_session_with_files,
    prune_incremental_crate_dir, prune_incremental_sessions, prune_unit_fork_records,
    snapshot_crate_dir_stamps, snapshot_incremental_session, snapshot_incremental_session_for_dir,
};
pub use singleflight::{
    ProducerGuard, SingleflightOutcome, enter_singleflight, enter_singleflight_with_remote,
    lookup_validated,
};
pub use store::{
    CasStore, DEFAULT_CAP_BYTES, DEFAULT_MIN_FREE_DISK_BYTES, GcReport, IntegrityReport,
    StoreUsage, configured_cap_bytes, configured_min_free_disk_bytes, hash_file_streaming,
    parse_byte_size, scan_file_streaming,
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

        let dg = store.put_bytes(b"session-dg").unwrap();
        let qc = store.put_bytes(b"session-qc").unwrap();
        let sess = Session {
            base: None,
            depgraph: dg,
            qcache: qc,
            products: vec![digest],
        };
        store.publish_session(&sess).unwrap();
        let orphan = store.put_bytes(b"unreferenced-orphan").unwrap();
        let under_cap = store.gc(1 << 20, &[]).unwrap();
        assert_eq!(under_cap.removed_sessions, 0);
        assert_eq!(under_cap.removed_blobs, 1);
        assert!(!store.has_blob(&orphan));
        assert!(store.has_blob(&digest));
        assert!(store.has_blob(&dg));

        let over_cap = store.gc(0, &[]).unwrap();
        assert_eq!(over_cap.removed_sessions, 1);
        assert!(!store.has_blob(&digest));
        assert!(!store.has_blob(&dg));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn gc_evicts_old_sessions_buildscripts_and_generations_sharing_empty_blob() {
        let dir = temp_dir("gc-lru-all-roots");
        let store = CasStore::open(dir.join("store")).unwrap();
        let unit = sample_unit("demo", TargetKind::Lib).unit_id();

        let empty_blob = store.put_bytes(b"").unwrap();
        let sess_big = store.put_bytes(&vec![0x11; 32 * 1024]).unwrap();
        let sess_dg = store.put_bytes(b"dg-old").unwrap();
        let sess_qc = store.put_bytes(b"qc-old").unwrap();
        let inc = dir.join("inc");
        let sdir = inc.join("demo-hash").join("s-0001-aaaa-final");
        fs::create_dir_all(&sdir).unwrap();
        fs::write(sdir.join("dep-graph.bin"), b"dg-old").unwrap();
        fs::write(sdir.join("query-cache.bin"), b"qc-old").unwrap();
        fs::write(sdir.join("big.o"), vec![0x11; 32 * 1024]).unwrap();
        fs::write(sdir.join("empty.bin"), b"").unwrap();
        let sid = snapshot_incremental_session(&store, &inc, "demo", unit, BTreeMap::new())
            .unwrap()
            .unwrap();
        assert!(store.has_blob(&sess_big));
        assert!(store.has_blob(&sess_dg));
        assert!(store.has_blob(&sess_qc));

        let bs_big = store.put_bytes(&vec![0x22; 32 * 1024]).unwrap();
        let bs_res_doc = serde_json::json!({
            "out": [
                { "blob": bs_big.to_hex() },
                { "blob": empty_blob.to_hex() }
            ]
        });
        let bs_res = store
            .put_bytes(&serde_json::to_vec(&bs_res_doc).unwrap())
            .unwrap();
        let bs_key_dir = store.root().join("buildscripts").join("aa").join("key1");
        fs::create_dir_all(&bs_key_dir).unwrap();
        let bs_json = bs_key_dir.join("entry.json");
        fs::write(
            &bs_json,
            serde_json::to_vec(&serde_json::json!({ "result": bs_res.to_hex() })).unwrap(),
        )
        .unwrap();

        let old_gen_blob = store.put_bytes(&vec![0x33; 32 * 1024]).unwrap();
        let old_diag = store.put_bytes(b"old-diag").unwrap();
        let old_gen = Generation {
            probe: ProbeSpec {
                bundle: Digest::hash_bytes(b"b"),
                host: "h".into(),
                linker_id: Digest::hash_bytes(b"l"),
                unit_id: sample_unit("old_crate", TargetKind::Lib).unit_id(),
                args: vec![],
                externs: ExternMap::default(),
            }
            .probe_id(),
            reads: vec![],
            interface: Interface { rmeta: old_gen_blob },
            body: Body {
                members: vec![ArchiveMember {
                    name: "libold.rmeta".into(),
                    digest: old_gen_blob,
                }],
                spans: empty_blob,
                debug: vec![],
            },
            diagnostics: old_diag,
            session: Some(sid),
            debug_roots: vec![],
        };
        store.publish_generation(&old_gen).unwrap();

        thread::sleep(Duration::from_millis(30));

        let new_gen_blob = store.put_bytes(&vec![0x44; 8 * 1024]).unwrap();
        let new_diag = store.put_bytes(b"new-diag").unwrap();
        let new_gen = Generation {
            probe: ProbeSpec {
                bundle: Digest::hash_bytes(b"b"),
                host: "h".into(),
                linker_id: Digest::hash_bytes(b"l"),
                unit_id: sample_unit("new_crate", TargetKind::Lib).unit_id(),
                args: vec![],
                externs: ExternMap::default(),
            }
            .probe_id(),
            reads: vec![],
            interface: Interface { rmeta: new_gen_blob },
            body: Body {
                members: vec![ArchiveMember {
                    name: "libnew.rmeta".into(),
                    digest: new_gen_blob,
                }],
                spans: empty_blob,
                debug: vec![],
            },
            diagnostics: new_diag,
            session: None,
            debug_roots: vec![],
        };
        store.publish_generation(&new_gen).unwrap();

        let cap = 16 * 1024;
        let report = store.gc(cap, &[]).unwrap();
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
        assert!(!bs_json.exists());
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

    #[test]
    fn remote_cas_file_and_http_round_trip_singleflight_and_reject_corruption() {
        use std::collections::HashMap;
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;
        use std::sync::Mutex;

        let dir = temp_dir("remote-cas");
        let store_a = CasStore::open(dir.join("store-a")).unwrap();
        let store_b = CasStore::open(dir.join("store-b")).unwrap();
        let store_c = CasStore::open(dir.join("store-c")).unwrap();
        let file_remote_dir = dir.join("file-remote");
        fs::create_dir_all(&file_remote_dir).unwrap();

        let blob = store_a.put_bytes(b"remote-rmeta-payload").unwrap();
        let spans = store_a.put_bytes(b"").unwrap();
        let diag = store_a.put_bytes(b"{\"stdout\":\"\",\"stderr\":\"\",\"outputs\":[]}").unwrap();
        let unit = sample_unit("rem_crate", TargetKind::Lib).unit_id();
        let probe = ProbeSpec {
            bundle: Digest::hash_bytes(b"bundle"),
            host: "test-host".into(),
            linker_id: Digest::hash_bytes(b"no-link"),
            unit_id: unit,
            args: vec![ArgToken::literal("--crate-name"), ArgToken::literal("rem_crate")],
            externs: ExternMap::default(),
        }
        .probe_id();
        let generation = Generation {
            probe,
            reads: vec![],
            interface: Interface { rmeta: blob },
            body: Body {
                members: vec![ArchiveMember {
                    name: "librem_crate.rmeta".into(),
                    digest: blob,
                }],
                spans,
                debug: vec![],
            },
            diagnostics: diag,
            session: Some(hstn_core::SessionId(Digest::hash_bytes(b"local-only"))),
            debug_roots: vec![],
        };
        store_a.publish_generation(&generation).unwrap();

        let file_url = format!("file://{}", file_remote_dir.display());
        let file_cfg_rw = RemoteConfig::parse_url(&file_url, true, None).unwrap();
        let file_remote_rw = RemoteCas::new(file_cfg_rw).with_local_home(&dir.join("store-a"));
        file_remote_rw.push_generation(&store_a, &generation).unwrap();

        let file_cfg_ro = RemoteConfig::parse_url(&file_url, false, None).unwrap();
        let file_remote_ro = RemoteCas::new(file_cfg_ro).with_local_home(&dir.join("store-b"));
        let oracle_b = FsOracle::new(RootBindings::new(), &store_b);
        match enter_singleflight_with_remote(&store_b, probe, &oracle_b, Some(&file_remote_ro))
            .unwrap()
        {
            SingleflightOutcome::Replayed(valid) => {
                assert_eq!(valid.generation().probe, probe);
                assert!(valid.generation().session.is_none());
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
                        if method == "HEAD" {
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
                                    if corrupt_srv.load(Ordering::Relaxed) && path.contains("/v1/blobs/") {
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
        let cfg_rw =
            RemoteConfig::parse_url(&http_url, true, Some("secret-tok".into())).unwrap();
        assert!(!format!("{cfg_rw:?}").contains("secret-tok"));
        let remote_rw = RemoteCas::new(cfg_rw).with_local_home(&dir.join("store-a"));
        assert_eq!(remote_rw.probe_health(), RemoteHealth::Reachable);
        remote_rw.push_generation(&store_a, &generation).unwrap();

        let cfg_ro =
            RemoteConfig::parse_url(&http_url, false, Some("secret-tok".into())).unwrap();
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
        assert!(RemoteConfig::parse_url_with_policy("file://relative/path", false, None, false).is_err());
        assert!(RemoteConfig::parse_url_with_policy("http://127.0.0.1:8080/a\r\nX: y", false, None, false).is_err());
        assert!(RemoteConfig::parse_url_with_policy("http://127.0.0.1:8080/a?q=1", false, None, false).is_err());
        assert!(RemoteConfig::parse_url_with_policy("http://127.0.0.1:8080/../x", false, None, false).is_err());
        assert!(RemoteConfig::parse_url_with_policy("http://127.0.0.1:8080", false, Some("bad\ntok".into()), false).is_err());
        assert!(RemoteConfig::parse_url_with_policy("http://cache.example.com:8080", false, Some("tok".into()), false).is_err());
        assert!(RemoteConfig::parse_url_with_policy("http://cache.example.com:8080", false, Some("tok".into()), true).is_ok());
        assert!(RemoteConfig::parse_url_with_policy("http://127.0.0.1:8080", false, Some("tok".into()), false).is_ok());
    }

    #[test]
    fn cas_server_keep_alive_atomic_index_parallel_fetch_and_scripts_work() {
        let dir = temp_dir("cas-server");
        let srv = spawn_cas_server(
            CasServerConfig::new("127.0.0.1:0", dir.join("srv-data"))
                .with_token(Some("warp-secret".into())),
        )
        .unwrap();

        let store_a = CasStore::open(dir.join("home-a")).unwrap();
        let store_b = CasStore::open(dir.join("home-b")).unwrap();
        let mut blobs = Vec::new();
        for idx in 0..6u8 {
            blobs.push(store_a.put_bytes(&vec![idx.wrapping_add(1); 16 * 1024]).unwrap());
        }
        let spans = store_a.put_bytes(b"").unwrap();
        let diag = store_a.put_bytes(b"{\"stdout\":\"\",\"stderr\":\"\",\"outputs\":[]}").unwrap();
        let probe = ProbeSpec {
            bundle: Digest::hash_bytes(b"bundle"),
            host: "test-host".into(),
            linker_id: Digest::hash_bytes(b"no-link"),
            unit_id: sample_unit("srv_crate", TargetKind::Lib).unit_id(),
            args: vec![ArgToken::literal("--crate-name"), ArgToken::literal("srv_crate")],
            externs: ExternMap::default(),
        }
        .probe_id();
        let generation = Generation {
            probe,
            reads: vec![],
            interface: Interface { rmeta: blobs[0] },
            body: Body {
                members: blobs
                    .iter()
                    .enumerate()
                    .map(|(i, &d)| ArchiveMember {
                        name: format!("m{i}.o"),
                        digest: d,
                    })
                    .collect(),
                spans,
                debug: vec![],
            },
            diagnostics: diag,
            session: None,
            debug_roots: vec![],
        };
        store_a.publish_generation(&generation).unwrap();

        let cfg_rw =
            RemoteConfig::parse_url(&srv.url(), true, Some("warp-secret".into())).unwrap();
        let remote_rw = RemoteCas::new(cfg_rw).with_local_home(&dir.join("home-a"));
        assert_eq!(remote_rw.probe_health(), RemoteHealth::Reachable);
        remote_rw.push_generation(&store_a, &generation).unwrap();
        remote_rw.push_generation(&store_a, &generation).unwrap();

        let script_key = Digest::hash_bytes(b"bs-key-1").to_hex();
        let script_entry = b"{\"result\":\"dummy\",\"files\":[]}";
        remote_rw
            .push_script_entry(&store_a, &script_key, script_entry, &blobs)
            .unwrap();

        let cfg_ro =
            RemoteConfig::parse_url(&srv.url(), false, Some("warp-secret".into())).unwrap();
        let remote_ro = RemoteCas::new(cfg_ro).with_local_home(&dir.join("home-b"));
        let oracle_b = FsOracle::new(RootBindings::new(), &store_b);
        match enter_singleflight_with_remote(&store_b, probe, &oracle_b, Some(&remote_ro)).unwrap()
        {
            SingleflightOutcome::Replayed(valid) => {
                assert_eq!(valid.generation().probe, probe);
                for (i, b) in blobs.iter().enumerate() {
                    assert_eq!(store_b.read_blob(b).unwrap(), vec![(i as u8).wrapping_add(1); 16 * 1024]);
                }
            }
            SingleflightOutcome::Produce(_) => panic!("expected hit from built-in CasServer"),
        }

        let candidates = remote_ro.pull_script_candidates(&script_key);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].1, script_entry);

        let store_c = CasStore::open(dir.join("home-c")).unwrap();
        assert!(remote_ro.fetch_blobs_into_store(&store_c, &blobs));
        for b in &blobs {
            assert!(store_c.verify_blob(b));
        }

        srv.stop();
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
        assert!(store.try_gc_nonblocking(0, &[]).unwrap().is_none());
        drop(lease);

        let report = store.try_gc_nonblocking(0, &[]).unwrap().unwrap();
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
        let active_lock = hstn_sys::FileLock::acquire_exclusive(
            &target_dir.join("s-9999999999-active.lock"),
        )
        .unwrap();
        assert!(crate_dir_has_active_lock(&target_dir));
        assert!(has_active_unit_lock(&store, &inc_b, unit));
        assert!(
            hydrate_fork_session_with_files(&store, &inc_b, unit, &tracked_files)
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
        assert!(
            hydrate_fork_session_with_files(&store, &inc_b, unit, &tracked_files)
                .unwrap()
                .is_some()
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
            base: None,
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

        let b3 = store.put_bytes(&vec![0x33; 512]).unwrap();
        assert!(delta_path.is_file());
        let pad_line = "0 0 0 0 0\n";
        let mut big_delta = fs::read(&delta_path).unwrap();
        while big_delta.len() <= 64 * 1024 {
            big_delta.extend_from_slice(pad_line.as_bytes());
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

        let _ = b3;
        let report = store.gc(0, &[]).unwrap();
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
        let spans = store.put_bytes(b"").unwrap();
        let diag = store.put_bytes(b"{}").unwrap();
        cache.seed(&store.blob_path(&rmeta), rmeta);
        cache.seed(&store.blob_path(&spans), spans);
        cache.seed(&store.blob_path(&diag), diag);

        let src_rpath = RPath::from_utf8(Root::Ws, "src/lib.rs").unwrap();
        let src_digest = cache.hash_file(&src_file).unwrap();
        let unit = sample_unit("cached_demo", TargetKind::Lib).unit_id();
        let probe = ProbeSpec {
            bundle: Digest::hash_bytes(b"b"),
            host: "h".into(),
            linker_id: Digest::hash_bytes(b"l"),
            unit_id: unit,
            args: vec![],
            externs: ExternMap::default(),
        }
        .probe_id();
        let generation = Generation {
            probe,
            reads: vec![Read::File {
                path: src_rpath.clone(),
                digest: src_digest,
            }],
            interface: Interface { rmeta },
            body: Body {
                members: vec![ArchiveMember {
                    name: "lib.rmeta".into(),
                    digest: rmeta,
                }],
                spans,
                debug: vec![],
            },
            diagnostics: diag,
            session: None,
            debug_roots: vec![],
        };
        store.publish_generation(&generation).unwrap();

        let bindings = RootBindings::new()
            .with_root(Root::Ws, &ws)
            .with_root(Root::Target, &target);
        let oracle = FsOracle::new(bindings.clone(), &store).with_digest_cache(&cache);
        assert!(lookup_validated(&store, probe, &oracle).unwrap().is_some());

        thread::sleep(Duration::from_millis(25));
        let blob_path = store.blob_path(&rmeta);
        hstn_sys::set_owner_writable(&blob_path).unwrap();
        fs::write(&blob_path, b"corrupted-bytes").unwrap();
        assert!(lookup_validated(&store, probe, &oracle).unwrap().is_none());

        let inc_a = dir.join("inc-a");
        let sess_dir = inc_a.join("cached_demo-111").join("s-0001-aaa-final");
        fs::create_dir_all(&sess_dir).unwrap();
        fs::write(sess_dir.join("dep-graph.bin"), b"dg-cached").unwrap();
        fs::write(sess_dir.join("query-cache.bin"), b"qc-cached").unwrap();
        let files_map: BTreeMap<_, _> = [(src_rpath, src_digest)].into_iter().collect();
        let sid = snapshot_incremental_session(&store, &inc_a, "cached_demo", unit, files_map)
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
    fn available_disk_bytes_and_byte_size_parser_work() {
        let dir = temp_dir("disk-parse");
        assert!(hstn_sys::available_disk_bytes(&dir).unwrap() > 0);
        assert_eq!(parse_byte_size("0"), Some(0));
        assert_eq!(parse_byte_size("1G"), Some(1 << 30));
        assert_eq!(parse_byte_size("512MiB"), Some(512 << 20));
        assert_eq!(parse_byte_size("bad"), None);
        let _ = fs::remove_dir_all(&dir);
    }
}
