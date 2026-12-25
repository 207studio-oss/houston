pub mod codec;
pub mod digest;
pub mod model;
pub mod path;
pub mod sched;
pub mod validate;

pub use codec::{CodecError, decode_generation, decode_session, encode_generation, encode_session};
pub use digest::{CanonicalHasher, Digest, DigestError, decode_hex, encode_hex};
pub use model::{
    ArchiveMember, Body, CrateType, ExternMap, Generation, InterfaceId, MemberKind,
    PackageIdentity, ProbeId, ProbeSpec, Read, SCHEMA_VERSION, Session, SessionId, TargetKind,
    UnitId, UnitSpec,
};
pub use path::{ArgToken, RPath, RPathError, Root};
pub use sched::{
    AdmissionDecision, AdmissionRequest, Budget, Lease, MemoryPressure, Phase, RssKey,
    RssPredictor, WaitReason, Warmth, evaluate_admission,
};
pub use validate::{
    InputOracle, SessionForkCandidate, ValidatedGeneration, ValidationError, select_fork_base,
    validate, validate_inputs,
};

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use super::*;

    #[derive(Default)]
    struct MockOracle {
        files: BTreeMap<RPath, Digest>,
        existing: BTreeSet<RPath>,
        envs: BTreeMap<String, Digest>,
        roots: BTreeMap<Root, Digest>,
        blobs: BTreeSet<Digest>,
    }

    impl InputOracle for MockOracle {
        fn read_file(&self, path: &RPath) -> Option<Digest> {
            self.files.get(path).copied()
        }

        fn exists(&self, path: &RPath) -> bool {
            self.existing.contains(path) || self.files.contains_key(path)
        }

        fn env_digest(&self, name: &str) -> Option<Digest> {
            self.envs.get(name).copied()
        }

        fn root_value_digest(&self, root: Root) -> Option<Digest> {
            self.roots.get(&root).copied()
        }

        fn has_blob(&self, digest: &Digest) -> bool {
            self.blobs.contains(digest)
        }
    }

    fn d(tag: &str) -> Digest {
        Digest::hash_bytes(tag.as_bytes())
    }

    fn cargo_package(name: &str, version: &str) -> PackageIdentity {
        PackageIdentity::Cargo {
            name: name.into(),
            version: version.into(),
        }
    }

    fn sample_unit(kind: TargetKind, crate_types: &[CrateType]) -> UnitSpec {
        UnitSpec {
            pkg: "demo".into(),
            package: cargo_package("demo", "1.0.0"),
            target_kind: kind,
            demanded_crate_types: crate_types.iter().copied().collect(),
            profile: "dev".into(),
            features: ["default".into()].into_iter().collect(),
            target_spec: "aarch64-apple-darwin".into(),
        }
    }

    fn sample_generation_and_oracle() -> (Generation, MockOracle) {
        let src = RPath::from_utf8(Root::Ws, "src/lib.rs").unwrap();
        let absent = RPath::from_utf8(Root::Ws, "src/foo.rs").unwrap();
        let dep_iface = InterfaceId(d("dep-rmeta"));
        let rmeta = d("rmeta");
        let object = d("cgu-0");
        let diag = d("diag");

        let mut externs = ExternMap::default();
        externs.insert("dep", dep_iface);
        let probe = ProbeSpec {
            bundle: d("bundle"),
            host: "aarch64-apple-darwin".into(),
            linker_id: d("ld"),
            unit_id: sample_unit(TargetKind::Lib, &[CrateType::Rlib]).unit_id(),
            args: vec![
                ArgToken::literal("--edition=2024"),
                ArgToken::Path(src.clone()),
            ],
            externs,
        }
        .probe_id();

        let reads = vec![
            Read::File {
                path: src.clone(),
                digest: d("src-v1"),
            },
            Read::Absent { path: absent },
            Read::Env {
                name: "DEMO_FLAG".into(),
                value: None,
            },
            Read::Env {
                name: "DEMO_EMPTY".into(),
                value: Some(Digest::hash_bytes(b"")),
            },
            Read::RootValue {
                root: Root::Ws,
                digest: d("ws-root-a"),
            },
        ];

        let generation = Generation {
            probe,
            reads,
            body: Body {
                members: vec![
                    ArchiveMember {
                        name: "debug/deps/libdemo.rmeta".into(),
                        digest: rmeta,
                        kind: MemberKind::Data,
                    },
                    ArchiveMember {
                        name: "debug/deps/demo.cgu.0.rcgu.o".into(),
                        digest: object,
                        kind: MemberKind::Data,
                    },
                ],
            },
            diagnostics: diag,
        };

        let mut oracle = MockOracle::default();
        oracle.files.insert(src, d("src-v1"));
        oracle
            .envs
            .insert("DEMO_EMPTY".into(), Digest::hash_bytes(b""));
        oracle.roots.insert(Root::Ws, d("ws-root-a"));
        for blob in generation.required_blobs() {
            oracle.blobs.insert(blob);
        }
        (generation, oracle)
    }

    #[test]
    fn rpath_rejects_traversal_absolute_and_nul() {
        assert!(RPath::from_utf8(Root::Ws, "src/lib.rs").is_ok());
        assert!(RPath::from_utf8(Root::Ws, "").is_ok());
        assert_eq!(
            RPath::from_utf8(Root::Ws, "/abs/path"),
            Err(RPathError::AbsolutePath)
        );
        assert_eq!(
            RPath::from_utf8(Root::Ws, "C:\\work\\lib.rs"),
            Err(RPathError::AbsolutePath)
        );
        assert_eq!(
            RPath::from_utf8(Root::Ws, "src/../secret"),
            Err(RPathError::ParentTraversal)
        );
        assert_eq!(
            RPath::from_utf8(Root::Ws, "src//lib.rs"),
            Err(RPathError::EmptyComponent)
        );
        assert_eq!(
            RPath::new(Root::Ws, b"src/\0lib.rs".to_vec()),
            Err(RPathError::InteriorNul)
        );
    }

    #[test]
    fn validate_accepts_matching_inputs_and_rejects_every_single_mutation() {
        let (generation, oracle) = sample_generation_and_oracle();
        assert!(validate(generation.clone(), &oracle).is_ok());

        let mut m = sample_generation_and_oracle();
        m.1.files.insert(
            RPath::from_utf8(Root::Ws, "src/lib.rs").unwrap(),
            d("src-v2"),
        );
        assert!(matches!(
            validate(m.0, &m.1),
            Err(ValidationError::FileMismatch(_))
        ));

        let mut m = sample_generation_and_oracle();
        m.1.existing
            .insert(RPath::from_utf8(Root::Ws, "src/foo.rs").unwrap());
        assert!(matches!(
            validate(m.0, &m.1),
            Err(ValidationError::UnexpectedFile(_))
        ));

        let mut m = sample_generation_and_oracle();
        m.1.envs.insert("DEMO_FLAG".into(), Digest::hash_bytes(b""));
        assert!(
            matches!(validate(m.0, &m.1), Err(ValidationError::EnvMismatch(ref k)) if k == "DEMO_FLAG")
        );

        let mut m = sample_generation_and_oracle();
        m.1.envs.remove("DEMO_EMPTY");
        assert!(
            matches!(validate(m.0, &m.1), Err(ValidationError::EnvMismatch(ref k)) if k == "DEMO_EMPTY")
        );

        let mut m = sample_generation_and_oracle();
        m.1.roots.insert(Root::Ws, d("ws-root-b"));
        assert_eq!(
            validate(m.0, &m.1),
            Err(ValidationError::RootValueMismatch(Root::Ws))
        );

        let mut m = sample_generation_and_oracle();
        m.1.blobs.remove(&d("cgu-0"));
        assert_eq!(
            validate(m.0, &m.1),
            Err(ValidationError::MissingBlob(d("cgu-0")))
        );
    }

    #[test]
    fn required_blobs_lists_diagnostics_and_each_member_digest_once() {
        let (mut generation, _) = sample_generation_and_oracle();
        generation
            .body
            .members
            .push(generation.body.members[0].clone());
        let blobs: Vec<Digest> = generation.required_blobs().into_iter().collect();
        let mut expected = vec![d("rmeta"), d("cgu-0"), d("diag")];
        expected.sort();
        assert_eq!(blobs, expected);
    }

    #[test]
    fn demanded_crate_types_distinguish_unit_ids() {
        let rlib_only = sample_unit(TargetKind::Lib, &[CrateType::Rlib]).unit_id();
        let with_staticlib =
            sample_unit(TargetKind::Lib, &[CrateType::Rlib, CrateType::Staticlib]).unit_id();
        assert_ne!(rlib_only, with_staticlib);
    }

    #[test]
    fn package_identity_distinguishes_unit_ids_of_one_crate_name() {
        let packages = [
            cargo_package("demo", "1.0.0"),
            cargo_package("demo", "2.0.0"),
            cargo_package("demo-fork", "1.0.0"),
            PackageIdentity::Raw { metadata: None },
            PackageIdentity::Raw {
                metadata: Some(String::new()),
            },
            PackageIdentity::Raw {
                metadata: Some("a".into()),
            },
            PackageIdentity::Raw {
                metadata: Some("b".into()),
            },
        ];
        let ids: BTreeSet<UnitId> = packages
            .iter()
            .map(|package| {
                UnitSpec {
                    package: package.clone(),
                    ..sample_unit(TargetKind::Lib, &[CrateType::Rlib])
                }
                .unit_id()
            })
            .collect();
        assert_eq!(ids.len(), packages.len());
    }

    #[test]
    fn fork_base_picks_highest_file_digest_overlap() {
        let unit = sample_unit(TargetKind::Lib, &[CrateType::Rlib]).unit_id();
        let other = sample_unit(TargetKind::Bin, &[CrateType::Bin]).unit_id();
        let a = RPath::from_utf8(Root::Ws, "src/a.rs").unwrap();
        let b = RPath::from_utf8(Root::Ws, "src/b.rs").unwrap();
        let c = RPath::from_utf8(Root::Ws, "src/c.rs").unwrap();

        let current: BTreeMap<_, _> = [
            (a.clone(), d("a1")),
            (b.clone(), d("b1")),
            (c.clone(), d("c2")),
        ]
        .into_iter()
        .collect();

        let s1 = SessionId(d("s1"));
        let s2 = SessionId(d("s2"));
        let s3 = SessionId(d("s3"));
        let candidates = vec![
            SessionForkCandidate {
                id: s1,
                unit,
                files: [(a.clone(), d("a1")), (b.clone(), d("b0"))]
                    .into_iter()
                    .collect(),
            },
            SessionForkCandidate {
                id: s2,
                unit,
                files: [(a.clone(), d("a1")), (b.clone(), d("b1"))]
                    .into_iter()
                    .collect(),
            },
            SessionForkCandidate {
                id: s3,
                unit: other,
                files: current.clone(),
            },
        ];
        assert_eq!(select_fork_base(unit, &current, &candidates), Some(s2));
    }

    #[test]
    fn admission_bounds_reserved_bytes_and_threads_and_admits_oversized_solo() {
        let lib_unit = sample_unit(TargetKind::Lib, &[CrateType::Rlib]).unit_id();
        let test_unit = sample_unit(TargetKind::Test, &[CrateType::Bin]).unit_id();

        let budget = Budget {
            total_bytes: 16 << 30,
            limit_bytes: None,
            available_bytes: 10 << 30,
            headroom_bytes: 4 << 30,
            swap_used_bytes: 0,
            swap_ceiling_bytes: 4 << 30,
            pressure: MemoryPressure::Normal,
            cpu_slots: 4,
        };

        let huge_req = AdmissionRequest {
            unit: test_unit,
            phase: Phase::Front,
            predicted_bytes: 14 << 30,
            threads: 1,
        };
        assert_eq!(
            evaluate_admission(&budget, &[], &huge_req),
            AdmissionDecision::AdmitOversizedSolo
        );

        let active = vec![Lease {
            unit: lib_unit,
            phase: Phase::Front,
            bytes: 6 << 30,
            threads: 1,
        }];
        let fills_limit = AdmissionRequest {
            predicted_bytes: 6 << 30,
            ..huge_req
        };
        assert_eq!(
            evaluate_admission(&budget, &active, &fills_limit),
            AdmissionDecision::Admit
        );
        let exceeds_limit = AdmissionRequest {
            predicted_bytes: (6 << 30) + 1,
            ..fills_limit
        };
        assert_eq!(
            evaluate_admission(&budget, &active, &exceeds_limit),
            AdmissionDecision::Wait(WaitReason::MemoryBudget)
        );
        let too_wide = AdmissionRequest {
            threads: 4,
            ..fills_limit
        };
        assert_eq!(
            evaluate_admission(&budget, &active, &too_wide),
            AdmissionDecision::Wait(WaitReason::CpuSlotsFull)
        );
    }

    #[test]
    fn codec_round_trips_and_rejects_corruption() {
        let (generation, _) = sample_generation_and_oracle();
        let encoded = encode_generation(&generation);
        assert_eq!(decode_generation(&encoded), Ok(generation));
        assert_eq!(
            decode_generation(&encoded[..encoded.len() - 1]),
            Err(CodecError::Truncated)
        );
        let mut with_extra = encoded.clone();
        with_extra.push(0x99);
        assert_eq!(
            decode_generation(&with_extra),
            Err(CodecError::TrailingBytes(1))
        );

        let sess = Session {
            depgraph: d("dg"),
            qcache: d("qc"),
            products: vec![d("p1"), d("p2")],
        };
        let mut encoded_session = encode_session(&sess);
        assert_eq!(decode_session(&encoded_session), Ok(sess));
        encoded_session[4] = b'3';
        assert_eq!(decode_session(&encoded_session), Err(CodecError::BadMagic));
    }

    #[test]
    fn codec_keeps_every_member_kind_and_rejects_unknown_kind_and_empty_body() {
        let (mut generation, _) = sample_generation_and_oracle();
        generation.body.members = [MemberKind::Data, MemberKind::Text, MemberKind::Executable]
            .map(|kind| ArchiveMember {
                name: format!("debug/{kind:?}"),
                digest: d("member"),
                kind,
            })
            .to_vec();
        let mut encoded = encode_generation(&generation);
        assert_eq!(decode_generation(&encoded), Ok(generation.clone()));

        let last_kind_offset = encoded.len() - 32 - 1;
        encoded[last_kind_offset] = 3;
        assert_eq!(decode_generation(&encoded), Err(CodecError::InvalidEnum(3)));

        generation.body.members.clear();
        assert_eq!(
            decode_generation(&encode_generation(&generation)),
            Err(CodecError::EmptyMembers)
        );
    }

    #[test]
    fn decode_generation_rejects_retired_tags_and_previous_magic() {
        const MAGIC_VERSION_OFFSET: usize = 4;
        const FIRST_READ_OFFSET: usize = 6 + 1 + 32 + 4;
        let (generation, _) = sample_generation_and_oracle();
        let encoded = encode_generation(&generation);
        let with_byte = |offset: usize, value: u8| {
            let mut patched = encoded.clone();
            patched[offset] = value;
            decode_generation(&patched)
        };

        assert_eq!(with_byte(FIRST_READ_OFFSET, 0), Ok(generation));
        for tag in [3, 5] {
            assert_eq!(
                with_byte(FIRST_READ_OFFSET, tag),
                Err(CodecError::InvalidEnum(tag))
            );
        }
        for root in [4, 5] {
            assert_eq!(
                with_byte(FIRST_READ_OFFSET + 1, root),
                Err(CodecError::InvalidEnum(root))
            );
        }
        assert_eq!(
            with_byte(MAGIC_VERSION_OFFSET, b'3'),
            Err(CodecError::BadMagic)
        );
    }

    #[test]
    fn hex_round_trips_and_rejects_malformed_input() {
        let bytes: Vec<u8> = (0..=u8::MAX).collect();
        assert_eq!(decode_hex(&encode_hex(&bytes)), Ok(bytes));
        assert_eq!(encode_hex(&[0x00, 0x0f, 0xa0, 0xff]), "000fa0ff");
        assert_eq!(decode_hex("A0fF"), Ok(vec![0xa0, 0xff]));
        assert_eq!(decode_hex("abc"), Err(DigestError::InvalidLength(3)));
        assert_eq!(decode_hex("0g"), Err(DigestError::InvalidHexByte(b'g')));
    }

    #[test]
    fn digest_hex_round_trip() {
        let h = d("houston");
        assert_eq!(Digest::from_hex(&h.to_hex()), Ok(h));
        assert_eq!(Digest::from_hex("abcd"), Err(DigestError::InvalidLength(4)));
        assert_eq!(
            Digest::from_hex(&"z".repeat(64)),
            Err(DigestError::InvalidHexByte(b'z'))
        );
    }

    #[test]
    fn rss_predictor_tracks_link_phase_and_warm_exceeding_cold() {
        let unit = sample_unit(TargetKind::Test, &[CrateType::Bin]).unit_id();
        let mut pred = RssPredictor::default();
        let cold_front = RssKey {
            unit,
            phase: Phase::Front,
            warmth: Warmth::Cold,
        };
        let warm_front = RssKey {
            unit,
            phase: Phase::Front,
            warmth: Warmth::Warm,
        };
        let link_key = RssKey {
            unit,
            phase: Phase::Link,
            warmth: Warmth::Warm,
        };

        pred.record(cold_front, 4_830 << 20);
        pred.record(warm_front, 5_800 << 20);
        pred.record(link_key, 1_760 << 20);

        assert!(pred.predict(warm_front, 0) > pred.predict(cold_front, 0));
        assert_eq!(pred.predict(link_key, 0), 1_760 << 20);
    }

    #[test]
    fn idle_swap_with_normal_pressure_and_free_ram_does_not_serialize_builds() {
        let unit_a = sample_unit(TargetKind::Lib, &[CrateType::Rlib]).unit_id();
        let unit_b = UnitSpec {
            pkg: "other".into(),
            ..sample_unit(TargetKind::Lib, &[CrateType::Rlib])
        }
        .unit_id();
        let active = vec![Lease {
            unit: unit_a,
            phase: Phase::Front,
            bytes: 256 << 20,
            threads: 1,
        }];
        let req = AdmissionRequest {
            unit: unit_b,
            phase: Phase::Front,
            predicted_bytes: 256 << 20,
            threads: 1,
        };
        let idle_swap_budget = Budget {
            total_bytes: 16 << 30,
            limit_bytes: None,
            available_bytes: 5 << 30,
            headroom_bytes: 2 << 30,
            swap_used_bytes: 6 << 30,
            swap_ceiling_bytes: 4 << 30,
            pressure: MemoryPressure::Normal,
            cpu_slots: 10,
        };
        assert_eq!(
            evaluate_admission(&idle_swap_budget, &active, &req),
            AdmissionDecision::Admit
        );
        let low_ram_swap_budget = Budget {
            available_bytes: 1 << 30,
            ..idle_swap_budget
        };
        assert_eq!(
            evaluate_admission(&low_ram_swap_budget, &active, &req),
            AdmissionDecision::Wait(WaitReason::PressureSqueeze)
        );
        let warn_budget = Budget {
            pressure: MemoryPressure::Warn,
            available_bytes: 3 << 30,
            swap_used_bytes: 0,
            ..idle_swap_budget
        };
        assert_eq!(warn_budget.admission_cpu_slots(), 5);
        assert_eq!(
            evaluate_admission(&warn_budget, &active, &req),
            AdmissionDecision::Admit
        );
        let critical_budget = Budget {
            pressure: MemoryPressure::Critical,
            ..warn_budget
        };
        assert_eq!(
            evaluate_admission(&critical_budget, &active, &req),
            AdmissionDecision::Wait(WaitReason::PressureSqueeze)
        );
    }
}
