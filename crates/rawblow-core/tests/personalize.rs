//! Public-API workflow tests with deterministic embeddings and no source images.
use rawblow_core::cull_ext::{GroupCullParams, MetaFilter, PhotoMeta};
use rawblow_core::personalize::SignalKind::{Exported, FolderCompletedUnpicked, Pick, Reject};
use rawblow_core::personalize::*;
use rawblow_core::quality::{CullCriteria, ExposureReport, FocusReport, QualityReport, TiltReport};
use std::io::Write;

fn backbone() -> BackboneId {
    BackboneId::Custom("fixture".into())
}

fn entry(key: impl Into<String>, embedding: &[f32], signal: SignalKind) -> VaultEntry {
    VaultEntry {
        photo_key: key.into(),
        backbone: backbone(),
        embedding: embedding.to_vec(),
        signal,
        labeled_at_secs: 0,
        folder_id: None,
        shot_time: None,
        dhash: None,
        burst_group: None,
        genre_portrait: None,
    }
}

fn photo(key: &str, embedding: &[f32]) -> FolderPhotoRef {
    FolderPhotoRef {
        photo_key: key.into(),
        embedding: embedding.to_vec(),
        shot_time: None,
        dhash: None,
        burst_group: None,
        genre_portrait: None,
    }
}

fn train(vault: &LabelVault, now: i64, cfg: &TrainConfig) -> TasteModel {
    TasteModel::train(
        &vault.entries_for_backbone(&backbone()),
        backbone(),
        now,
        None,
        cfg,
    )
    .unwrap()
}

fn score(model: &TasteModel, embedding: &[f32]) -> f32 {
    model.score(embedding, None).unwrap()
}

#[test]
fn e2e_multi_folder_vault_crash_recovery_undo_and_retrain() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("label-vault.jsonl");
    let mut vault = LabelVault::new();
    for (folder, key, signal, x) in [
        ("A", "a-pick", Pick, 1.),
        ("A", "delivery", Exported, 1.),
        ("A", "bad", Reject, -1.),
        ("B", "b-pick", Pick, 1.),
        ("B", "noise", Pick, -1.),
    ] {
        let mut e = entry(key, &[x, 0.], signal);
        e.folder_id = Some(folder.into());
        vault.upsert_and_append(&path, e).unwrap();
    }
    let previous = vault.get(&backbone(), "b-pick").unwrap().clone();
    assert_eq!(
        vault
            .ingest_folder_completion_and_append(
                &path,
                "B",
                &backbone(),
                &[photo("b-pick", &[-1., 0.]), photo("unpicked", &[-1., 0.])],
                20
            )
            .unwrap(),
        1
    );
    assert_eq!(vault.get(&backbone(), "b-pick"), Some(&previous));
    assert!(vault
        .remove_and_append(&path, &backbone(), "noise")
        .unwrap());
    let expected = vault.entries_for_backbone(&backbone());
    std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(br#"{"event":"upsert","entry":"#)
        .unwrap();
    let mut recovered = LabelVault::load(&path).unwrap();
    assert_eq!(recovered.corrupt_lines_skipped(), 1);
    recovered.compact(&path).unwrap();
    let clean = LabelVault::load(&path).unwrap();
    assert_eq!(clean.corrupt_lines_skipped(), 0);
    assert_eq!(clean.folder_completed_at("B"), Some(20));
    assert!(clean.get(&backbone(), "noise").is_none());
    assert_eq!(
        clean.get(&backbone(), "unpicked").unwrap().signal,
        FolderCompletedUnpicked
    );
    assert_eq!(clean.entries_for_backbone(&backbone()), expected);
    let model = train(
        &clean,
        20,
        &TrainConfig {
            min_pos_for_linear: 2,
            min_neg_for_linear: 2,
            ..Default::default()
        },
    );
    let path = dir.path().join("taste.json");
    model.save(&path).unwrap();
    let loaded = TasteModel::load(&path, &backbone()).unwrap();
    assert_eq!(loaded.stage, HeadStage::Linear);
    for (x, liked) in [([0.95, 0.2], true), ([-0.95, 0.2], false)] {
        let s = score(&loaded, &x);
        assert_eq!(s, score(&model, &x));
        assert!(if liked { s > 0.75 } else { s < 0.3 }, "{s}");
    }
}

#[test]
fn e2e_backbone_switch_invalidates_vault_cache_and_model() {
    let dir = tempfile::tempdir().unwrap();
    let cache = EmbeddingCache::new(dir.path().join("cache"));
    let path = dir.path().join("vault.jsonl");
    let (small, large) = (BackboneId::ClipViTB32, BackboneId::ClipViTL14);
    let mut x = vec![0.; 512];
    x[0] = 1.;
    let mut e = entry("same-photo", &x, Pick);
    e.backbone = small.clone();
    cache.store(&small, &e.photo_key, &x).unwrap();
    LabelVault::new().upsert_and_append(&path, e).unwrap();
    let vault = LabelVault::load(&path).unwrap();
    let model = TasteModel::train(
        &vault.entries_for_backbone(&small),
        small.clone(),
        1,
        None,
        &TrainConfig::default(),
    )
    .unwrap();
    let path = dir.path().join("head.json");
    model.save(&path).unwrap();
    assert!(TasteModel::load(&path, &large).is_err());
    assert!(vault.entries_for_backbone(&large).is_empty());
    assert!(cache.load(&large, "same-photo").is_none());
    let mut y = vec![0.; 768];
    y[1] = 1.;
    cache.store(&large, "same-photo", &y).unwrap();
    assert_eq!(cache.load(&large, "same-photo"), Some(y));
    assert_eq!(cache.load(&small, "same-photo"), Some(x));
    assert!(TasteModel::load(&path, &small).is_ok());
}

#[test]
fn e2e_cold_start_to_centroid_to_linear_progression() {
    let prior = ColdStartPrior::from_good_bad(backbone(), vec![-1., 0.], vec![1., 0.], 1.).unwrap();
    let cfg = TrainConfig::default();
    let mut vault = LabelVault::new();
    let fit = |v: &LabelVault| {
        TasteModel::train(
            &v.entries_for_backbone(&backbone()),
            backbone(),
            1,
            Some(&prior),
            &cfg,
        )
        .unwrap()
    };
    let cold = fit(&vault);
    assert_eq!(cold.stage, HeadStage::ColdStart);
    let held = [
        entry("liked", &[0.95, 0.2], Pick),
        entry("disliked", &[-0.95, 0.2], Reject),
    ];
    for e in &held {
        assert!(
            (score(&cold, &e.embedding) - prior.zero_shot_score(&e.embedding).unwrap()).abs()
                < 1e-6
        );
    }
    for i in 0..4 {
        let mut keep = entry(format!("pick-{i}"), &[1., 0.], Pick);
        keep.folder_id = Some("done".into());
        keep.burst_group = Some(format!("burst-{i}"));
        vault.upsert(keep).unwrap();
    }
    let centroid = fit(&vault);
    assert_eq!(centroid.stage, HeadStage::Centroid);
    let mut weak = Vec::new();
    for i in 0..4 {
        let mut drop = entry(format!("reject-{i}"), &[-1., 0.], Reject);
        drop.folder_id = Some("done".into());
        drop.burst_group = Some(format!("burst-{i}"));
        let mut unpicked = photo(&format!("weak-{i}"), &[-1., 0.]);
        unpicked.burst_group = drop.burst_group.clone();
        weak.push(unpicked);
        vault.upsert(drop).unwrap();
    }
    vault
        .ingest_folder_completion("done", &backbone(), &weak, 1)
        .unwrap();
    let linear = fit(&vault);
    assert_eq!(linear.stage, HeadStage::Linear);
    let auc = |m| evaluate_model(m, &held, &[1]).auc_roc.unwrap();
    eprintln!(
        "Progression AUC: cold {}, centroid {}, linear {}",
        auc(&cold),
        auc(&centroid),
        auc(&linear)
    );
    assert_eq!((auc(&cold), auc(&centroid)), (0., 1.));
    assert!(auc(&linear) > 0.95);
}

#[test]
fn e2e_ablation_time_decay_recomputable_on_same_vault() {
    let now = 400 * 86400;
    let mut vault = LabelVault::new();
    for age in [360, 5] {
        for i in 0..12 {
            for (axis, x) in [[1., 0.], [0., 1.]].iter().enumerate() {
                let liked = (age == 360) == (axis == 0);
                let mut e = entry(
                    format!("{age}-{i}-{axis}"),
                    x,
                    if liked { Pick } else { Reject },
                );
                e.labeled_at_secs = now - age * 86400;
                vault.upsert(e).unwrap();
            }
        }
    }
    let fit = |days| {
        train(
            &vault,
            now,
            &TrainConfig {
                weights: WeightConfig {
                    half_life_days: days,
                    ..WeightConfig::plain()
                },
                ..Default::default()
            },
        )
    };
    let scores = |m: &TasteModel| (score(m, &[1., 0.]), score(m, &[0., 1.]));
    let (old, recent) = scores(&fit(Some(30.)));
    let (flat_old, flat_recent) = scores(&fit(None));
    eprintln!("Time decay (old style, recent style): 30 days ({old:.6}, {recent:.6}), disabled ({flat_old:.6}, {flat_recent:.6})");
    assert!(recent - old > 0.5);
    assert!((flat_old - flat_recent).abs() < 1e-6);
}

#[test]
fn e2e_ablation_dup_downweight_d_prevents_topic_monopoly() {
    let mut vault = LabelVault::new();
    for i in 0..40 {
        vault
            .upsert(entry(
                format!("beach-{i}"),
                &[1., 0., i as f32 * 0.001, 0., 0., 0., 0., 0.],
                Pick,
            ))
            .unwrap();
    }
    for i in 0..6 {
        let mut x = [0.; 8];
        x[1] = 0.85;
        x[2 + i] = 0.52;
        vault.upsert(entry(format!("other-{i}"), &x, Pick)).unwrap();
    }
    for i in 0..8 {
        for (kind, x, y, z) in [
            ("a", -1., 0., 0.),
            ("b", 0., -1., 0.),
            ("ordinary-beach", 0.5, 0., 0.866),
        ] {
            vault
                .upsert(entry(
                    format!("{kind}-{i}"),
                    &[x, y, z, 0., 0., 0., 0., 0.],
                    Reject,
                ))
                .unwrap();
        }
    }
    let fit = |d| {
        train(
            &vault,
            0,
            &TrainConfig {
                weights: WeightConfig {
                    use_dup_downweight_d: d,
                    ..WeightConfig::with_time_and_signal()
                },
                ..Default::default()
            },
        )
    };
    let plain = fit(false);
    let diverse = fit(true);
    let other = [0., 1., 0., 0., 0., 0., 0., 0.];
    let beach = [1., 0., 0., 0., 0., 0., 0., 0.];
    let ordinary = [0.5, 0., 0.866, 0., 0., 0., 0., 0.];
    eprintln!(
        "D off/on non-beach {:.6}/{:.6}, D on beach keep/drop {:.6}/{:.6}",
        score(&plain, &other),
        score(&diverse, &other),
        score(&diverse, &beach),
        score(&diverse, &ordinary)
    );
    assert!(score(&diverse, &other) > score(&plain, &other));
    assert!(score(&diverse, &beach) > score(&diverse, &ordinary));
}

#[test]
fn e2e_ablation_pairwise_c2_learns_subtle_burst_preference() {
    // Each burst has a distinct background axis. A small, alternating framing
    // shift along e2 is unrelated to the keep decision. The training scenes
    // share more of e2, so their positive centroid also captures scenery.
    let mut rows = Vec::new();
    for scene in 0..12 {
        let common: f32 = if scene < 8 {
            0.85
        } else if scene % 2 == 0 {
            0.2
        } else {
            -0.2
        };
        for (sign, signal) in [(1., Pick), (-1., Reject)] {
            let mut x = vec![0.; 16];
            x[0] = sign * 0.35;
            x[2] = common + sign * if scene % 2 == 0 { 0.22 } else { -0.22 };
            x[3 + scene] = (1. - common * common).sqrt();
            let mut e = entry(format!("{scene}-{signal:?}"), &x, signal);
            e.folder_id = Some(format!("scene-{scene}"));
            e.burst_group = e.folder_id.clone();
            e.labeled_at_secs = scene as i64;
            rows.push(e);
        }
    }
    let split = split_recent_holdout(&rows, 4, 4, true);
    assert_eq!((split.train.len(), split.test.len()), (16, 8));
    let mut style = vec![0.; 16];
    style[1] = 1.;
    let prior = ColdStartPrior::from_good_bad(
        backbone(),
        style.clone(),
        style.iter().map(|x| -x).collect(),
        1.,
    )
    .unwrap();
    let run = |held: &[VaultEntry]| {
        run_ablation(
            &split.train,
            held,
            backbone(),
            12,
            Some(&prior),
            &TrainConfig::default(),
            &[1, 4],
        )
        .unwrap()
    };
    let steps = run(&split.test);
    assert_eq!(steps.len(), 7);
    for step in &steps {
        eprintln!(
            "Burst {}: AUC {:.4}, P@4 {:.4}, MRR {:.4}, gap {:.6}, training pairs {}",
            step.name,
            step.metrics.auc_roc.unwrap(),
            step.metrics.precision_at_k[1].1,
            step.metrics.mrr.unwrap(),
            step.metrics.score_gap.unwrap(),
            step.stats.pair_count
        );
    }
    let full = &steps[6];
    assert_eq!(full.name, "linear_full_pairwise_c2");
    assert_eq!(full.stats.pair_count, 8);
    assert!(full.metrics.score_gap.unwrap() > steps[5].metrics.score_gap.unwrap());
    let auc = full.metrics.auc_roc.unwrap();
    assert!(
        auc >= 0.9
            && auc > steps[0].metrics.auc_roc.unwrap()
            && auc > steps[1].metrics.auc_roc.unwrap()
    );
    // AUC on a single keep/drop pair gives one win, half a win for a tie, or zero.
    let mut wins = [0.; 3];
    for pair in split.test.as_chunks::<2>().0 {
        assert_eq!(pair[0].burst_group, pair[1].burst_group);
        let result = run(pair);
        for (total, i) in wins.iter_mut().zip([0, 1, 6]) {
            *total += result[i].metrics.auc_roc.unwrap();
        }
    }
    eprintln!(
        "Unseen burst wins (of 4): cold {}, centroid {}, full {}",
        wins[0], wins[1], wins[2]
    );
    assert!(wins[2] == 4. && wins[2] > wins[1] && wins[2] > wins[0]);
}

#[test]
fn e2e_genre_split_with_fusion_hard_gates_and_burst_culling() {
    let mut vault = LabelVault::new();
    for (genre, preferred) in [(0.9, 1.), (0.1, -1.)] {
        for (signal, x) in [(Pick, preferred), (Reject, -preferred)] {
            for i in 0..8 {
                let mut e = entry(format!("{genre}-{signal:?}-{i}"), &[x, 0.], signal);
                e.genre_portrait = Some(genre);
                vault.upsert(e).unwrap();
            }
        }
    }
    let model = train(&vault, 0, &TrainConfig::default());
    assert!(model.stats.has_portrait_head && model.stats.has_non_portrait_head);
    let candidate = |time, x, genre, sharp, eyes, iso| PersonalizedCandidate {
        report: QualityReport {
            focus: FocusReport {
                sharpness: sharp,
                acutance: sharp,
                in_focus: sharp > 0.5,
            },
            exposure: ExposureReport {
                mean: 0.5,
                highlight_clip: 0.,
                shadow_clip: 0.,
                dynamic_range: 0.9,
                score: 0.9,
            },
            tilt: TiltReport {
                degrees: 0.,
                confidence: 1.,
            },
            aesthetic: None,
            face: Some(genre > 0.5),
            sharp_ai: None,
            object_match: None,
        },
        taste_score: Some(model.score(&[x, 0.], Some(genre)).unwrap()),
        eyes_open: eyes,
        dhash: None,
        shot_time: Some(time),
        meta: PhotoMeta {
            iso: Some(iso),
            ..Default::default()
        },
    };
    let candidates = [
        candidate(0, 1., 0.9, 0.05, Some(true), 100),
        candidate(10, 1., 0.9, 0.9, Some(false), 100),
        candidate(20, -1., 0.9, 0.9, Some(true), 100),
        candidate(21, 1., 0.9, 0.9, Some(true), 100),
        candidate(22, -1., 0.9, 0.9, Some(true), 100),
        candidate(40, -1., 0.1, 0.9, None, 100),
        candidate(50, -1., 0.1, 0.9, None, 6400),
        candidate(60, 1., 0.1, 0.9, None, 100),
    ];
    for i in [0, 1, 3, 5] {
        assert!(candidates[i].taste_score.unwrap() > 0.75);
    }
    let out = fusion::rank_and_cull(
        &candidates,
        &CullCriteria::default(),
        &GroupCullParams {
            use_meta: true,
            meta_filter: MetaFilter {
                iso_max: Some(800),
                ..Default::default()
            },
            use_burst: true,
            burst_gap_secs: 2,
            burst_keep: 1,
            use_dedup: false,
            dedup_hamming: 0,
            dedup_keep: 1,
        },
        &FusionConfig {
            require_eyes_open: true,
            ..Default::default()
        },
        2,
        None,
    );
    assert_eq!(out[0].gate_failures, [GateFailReason::Focus]);
    assert_eq!(out[1].gate_failures, [GateFailReason::EyesClosed]);
    assert!(!out[6].included);
    assert_eq!(out[3].group.burst.unwrap().rank, 1);
    for i in [2, 4] {
        assert!(out[i].group.burst.unwrap().demoted());
    }
    assert_eq!(out[7].rank, Some(3));
    assert_eq!(
        out.iter()
            .enumerate()
            .filter_map(|(i, o)| (o.included && o.good).then_some(i))
            .collect::<Vec<_>>(),
        [3, 5]
    );
}
