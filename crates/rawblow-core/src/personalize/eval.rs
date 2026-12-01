//! Recent-label holdouts, ranking metrics, and cumulative taste-head ablations.

use super::{
    BackboneId, ColdStartPrior, HeadStage, SignalPolarity, TasteModel, TrainConfig, TrainStats,
    VaultEntry, WeightConfig,
};
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, PartialEq)]
pub struct HoldoutSplit {
    pub train: Vec<VaultEntry>,
    pub test: Vec<VaultEntry>,
}

/// Both partitions are newest first. In folder mode a quota can be exceeded.
/// Neutral labels in held-out folders are omitted from both partitions to avoid leakage.
pub fn split_recent_holdout(
    entries: &[VaultEntry],
    holdout_positives: usize,
    holdout_negatives: usize,
    group_by_folder: bool,
) -> HoldoutSplit {
    let mut ordered: Vec<_> = entries.iter().collect();
    ordered.sort_by_key(|e| Reverse((e.labeled_at_secs, &e.photo_key)));
    let mut pos_needed = holdout_positives;
    let mut neg_needed = holdout_negatives;
    let mut held_folders = HashSet::new();
    let mut remaining_pos = ordered
        .iter()
        .filter(|e| e.signal.polarity() == SignalPolarity::Positive)
        .count();
    let mut reserve_positive = false;
    if group_by_folder {
        // The first entry encountered for each folder supplies its latest label time.
        let mut folders = HashMap::new();
        for e in &ordered {
            if let Some(id) = e.folder_id.as_deref() {
                let (_, pos, neg) =
                    folders
                        .entry(id)
                        .or_insert((e.labeled_at_secs, 0usize, 0usize));
                match e.signal.polarity() {
                    SignalPolarity::Positive => *pos += 1,
                    SignalPolarity::Negative => *neg += 1,
                    SignalPolarity::Neutral => {}
                }
            }
        }
        let mut folders: Vec<_> = folders.into_iter().collect();
        folders.sort_unstable_by_key(|&(id, (latest, _, _))| Reverse((latest, id)));
        reserve_positive = folders.iter().filter(|(_, (_, pos, _))| *pos > 0).count() >= 2;
        for (id, (_, pos, neg)) in folders {
            if pos_needed == 0 && neg_needed == 0 {
                break;
            }
            if (pos == 0 && neg == 0) || (reserve_positive && pos == remaining_pos) {
                continue;
            }
            held_folders.insert(id);
            remaining_pos -= pos;
            pos_needed = pos_needed.saturating_sub(pos);
            neg_needed = neg_needed.saturating_sub(neg);
        }
    }

    let mut split = HoldoutSplit {
        train: Vec::new(),
        test: Vec::new(),
    };
    for e in ordered {
        let polarity = e.signal.polarity();
        let held = if let Some(id) = e.folder_id.as_deref().filter(|_| group_by_folder) {
            held_folders.contains(id)
        } else {
            match polarity {
                SignalPolarity::Positive
                    if pos_needed > 0 && (!reserve_positive || remaining_pos > 1) =>
                {
                    pos_needed -= 1;
                    remaining_pos -= 1;
                    true
                }
                SignalPolarity::Negative if neg_needed > 0 => {
                    neg_needed -= 1;
                    true
                }
                _ => false,
            }
        };
        if !held {
            split.train.push(e.clone());
        } else if polarity != SignalPolarity::Neutral {
            split.test.push(e.clone());
        }
    }
    split
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalMetrics {
    pub auc_roc: Option<f64>,
    pub precision_at_k: Vec<(usize, f64)>,
    pub recall_at_k: Vec<(usize, f64)>,
    pub mrr: Option<f64>,
    pub mean_positive_rank: Option<f64>,
    pub positive_mean_score: Option<f64>,
    pub negative_mean_score: Option<f64>,
    pub score_gap: Option<f64>,
    pub scored_pos: usize,
    pub scored_neg: usize,
    pub unscored: usize,
}

struct Scored<'a> {
    score: f64,
    key: &'a str,
    positive: bool,
}

/// Evaluate labeled, scorable examples. Photo keys break cutoff ties, while AUC
/// and positive ranks use midranks. MRR averages over all scored positives.
pub fn evaluate_model(
    model: &TasteModel,
    test_entries: &[VaultEntry],
    ks: &[usize],
) -> EvalMetrics {
    let mut items = Vec::new();
    let mut unscored = 0;
    for e in test_entries {
        let positive = match e.signal.polarity() {
            SignalPolarity::Positive => true,
            SignalPolarity::Negative => false,
            SignalPolarity::Neutral => continue,
        };
        if let Some(score) = model
            .score(&e.embedding, e.genre_portrait)
            .filter(|s| s.is_finite() && e.backbone == model.backbone)
        {
            items.push(Scored {
                score: score.into(),
                key: &e.photo_key,
                positive,
            });
        } else {
            unscored += 1;
        }
    }
    ranking_metrics(items, ks, unscored)
}

fn ranking_metrics(mut items: Vec<Scored<'_>>, ks: &[usize], unscored: usize) -> EvalMetrics {
    items.sort_unstable_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.key.cmp(b.key))
            .then(a.positive.cmp(&b.positive))
    });
    let mut hits = vec![0usize];
    let mut pos_score = 0.0;
    let mut neg_score = 0.0;
    for item in &items {
        hits.push(hits[hits.len() - 1] + usize::from(item.positive));
        if item.positive {
            pos_score += item.score;
        } else {
            neg_score += item.score;
        }
    }
    let scored_pos = hits[items.len()];
    let scored_neg = items.len() - scored_pos;
    let p = scored_pos as f64;
    let n = scored_neg as f64;
    let mut descending_rank_sum = 0.0;
    let mut reciprocal_rank_sum = 0.0;
    let mut ascending_rank_sum = 0.0;
    let mut start = 0;
    while start < items.len() {
        let mut end = start + 1;
        while end < items.len() && items[start].score - items[end].score <= 1e-12 {
            end += 1;
        }
        let positives = (hits[end] - hits[start]) as f64;
        let midrank = (start as f64 + 1.0 + end as f64) / 2.0;
        descending_rank_sum += positives * midrank;
        reciprocal_rank_sum += positives / midrank;
        ascending_rank_sum += positives * (items.len() as f64 + 1.0 - midrank);
        start = end;
    }
    let mut precision_at_k = Vec::new();
    let mut recall_at_k = Vec::new();
    for &k in ks.iter().filter(|&&k| k > 0) {
        let depth = k.min(items.len());
        precision_at_k.push((k, hits[depth] as f64 / depth.max(1) as f64));
        recall_at_k.push((k, hits[depth] as f64 / scored_pos.max(1) as f64));
    }
    let positive_mean_score = (scored_pos > 0).then(|| pos_score / p);
    let negative_mean_score = (scored_neg > 0).then(|| neg_score / n);
    EvalMetrics {
        auc_roc: (scored_pos > 0 && scored_neg > 0)
            .then(|| (ascending_rank_sum - p * (p + 1.0) / 2.0) / (p * n)),
        precision_at_k,
        recall_at_k,
        mrr: (scored_pos > 0).then(|| reciprocal_rank_sum / p),
        mean_positive_rank: (scored_pos > 0).then(|| descending_rank_sum / p),
        positive_mean_score,
        negative_mean_score,
        score_gap: positive_mean_score
            .zip(negative_mean_score)
            .map(|(a, b)| a - b),
        scored_pos,
        scored_neg,
        unscored,
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AblationStep {
    pub name: String,
    pub stage: HeadStage,
    pub metrics: EvalMetrics,
    pub stats: TrainStats,
}

/// Fit independent heads on the same training set and evaluate each trainable stage.
/// Stage presets select the features, and the caller supplies their hyperparameters.
pub fn run_ablation(
    train_entries: &[VaultEntry],
    test_entries: &[VaultEntry],
    backbone: BackboneId,
    now_secs: i64,
    prior: Option<&ColdStartPrior>,
    base_cfg: &TrainConfig,
    ks: &[usize],
) -> Result<Vec<AblationStep>, String> {
    if backbone.id_str().trim().is_empty() {
        return Err("empty backbone identifier".into());
    }
    let mut steps = Vec::new();
    let mut last_error = String::new();
    for (name, stage, preset) in [
        ("cold_start", HeadStage::ColdStart, WeightConfig::plain()),
        (
            "centroid",
            HeadStage::Centroid,
            WeightConfig::with_time_and_signal(),
        ),
        ("linear_plain", HeadStage::Linear, WeightConfig::plain()),
        (
            "linear_time_signal",
            HeadStage::Linear,
            WeightConfig::with_time_and_signal(),
        ),
        (
            "linear_hard_neg_c1",
            HeadStage::Linear,
            WeightConfig::with_hard_neg_c1(),
        ),
        (
            "linear_dup_downweight_d",
            HeadStage::Linear,
            WeightConfig::with_dup_downweight_d(),
        ),
        (
            "linear_full_pairwise_c2",
            HeadStage::Linear,
            WeightConfig::full(),
        ),
    ] {
        if stage == HeadStage::ColdStart && prior.is_none() {
            continue;
        }
        let cfg = TrainConfig {
            force_stage: Some(stage),
            weights: WeightConfig {
                half_life_days: preset.half_life_days.and(base_cfg.weights.half_life_days),
                use_signal_strength: preset.use_signal_strength,
                use_soft_labels: preset.use_soft_labels,
                use_hard_neg_c1: preset.use_hard_neg_c1,
                use_dup_downweight_d: preset.use_dup_downweight_d,
                use_pairwise_c2: preset.use_pairwise_c2,
                ..base_cfg.weights.clone()
            },
            ..base_cfg.clone()
        };
        match TasteModel::train(train_entries, backbone.clone(), now_secs, prior, &cfg) {
            Ok(model) => steps.push(AblationStep {
                name: name.into(),
                stage,
                metrics: evaluate_model(&model, test_entries, ks),
                stats: model.stats,
            }),
            Err(error) => last_error = error,
        }
    }
    if steps.is_empty() {
        Err(last_error)
    } else {
        Ok(steps)
    }
}

#[cfg(test)]
mod tests {
    use super::super::SignalKind::{self, Hold, Pick, Reject};
    use super::*;

    fn backbone() -> BackboneId {
        BackboneId::Custom("fixture".into())
    }

    fn entry(key: &str, time: i64, signal: SignalKind, folder: Option<&str>) -> VaultEntry {
        VaultEntry {
            photo_key: key.into(),
            backbone: backbone(),
            embedding: vec![1., 0.],
            signal,
            labeled_at_secs: time,
            folder_id: folder.map(str::to_owned),
            shot_time: None,
            dhash: None,
            burst_group: None,
            genre_portrait: None,
        }
    }

    fn metrics(scores: &[(f64, &str, bool)]) -> EvalMetrics {
        ranking_metrics(
            scores
                .iter()
                .map(|&(score, key, positive)| Scored {
                    score,
                    key,
                    positive,
                })
                .collect(),
            &[0, 1, 2, 5],
            0,
        )
    }

    #[test]
    fn auc_perfect_tied_and_reversed() {
        for (pos, neg, auc) in [
            (1., 0., 1.),
            (0.5, 0.5, 0.5),
            (0., 1., 0.),
            (1e-13, 0., 0.5),
        ] {
            assert_eq!(
                metrics(&[(neg, "b", false), (pos, "a", true)]).auc_roc,
                Some(auc)
            );
        }
    }

    #[test]
    fn tied_cutoff_uses_keys_and_ranks_use_midranks() {
        // Positive ranks 1 and 2.5. Of four pos/neg pairs, three win and one ties.
        let mut scores = [
            (1., "a", true),
            (0.5, "z", true),
            (0.5, "b", false),
            (0., "c", false),
        ];
        let m = metrics(&scores);
        scores.reverse();
        assert_eq!(m, metrics(&scores));
        assert_eq!(m.auc_roc, Some(0.875));
        assert_eq!(m.precision_at_k, [(1, 1.), (2, 0.5), (5, 0.5)]);
        assert_eq!(m.recall_at_k, [(1, 0.5), (2, 0.5), (5, 1.)]);
        assert_eq!(m.mrr, Some(0.7));
        assert_eq!(m.mean_positive_rank, Some(1.75));
        assert_eq!(
            (m.positive_mean_score, m.negative_mean_score, m.score_gap),
            (Some(0.75), Some(0.25), Some(0.5))
        );
    }

    #[test]
    fn missing_scores_and_neutrals() {
        let mut entries = vec![
            entry("p", 1, Pick, None),
            entry("n", 2, Reject, None),
            entry("h", 3, Hold, None),
        ];
        let model =
            TasteModel::train(&entries, backbone(), 3, None, &TrainConfig::default()).unwrap();
        entries[0].embedding.clear();
        let m = evaluate_model(&model, &entries, &[1]);
        assert_eq!((m.scored_pos, m.scored_neg, m.unscored), (0, 1, 1));
        assert_eq!(
            (m.auc_roc, m.mean_positive_rank, m.mrr, m.score_gap),
            (None, None, None, None)
        );
        entries[1].embedding.clear();
        let m = evaluate_model(&model, &entries, &[0, 3]);
        assert_eq!(m.precision_at_k, [(3, 0.)]);
        assert_eq!(m.recall_at_k, [(3, 0.)]);
        assert_eq!(m.unscored, 2);
    }

    fn keys(entries: &[VaultEntry]) -> Vec<&str> {
        entries.iter().map(|e| e.photo_key.as_str()).collect()
    }

    #[test]
    fn split_orders_by_label_time_then_key() {
        let entries = [
            entry("z", 2, Pick, None),
            entry("a", 2, Pick, None),
            entry("hold", 4, Hold, None),
            entry("new", 3, Reject, None),
            entry("old", 1, Reject, None),
        ];
        let s = split_recent_holdout(&entries, 1, 1, false);
        assert_eq!(keys(&s.test), ["new", "z"]);
        assert_eq!(keys(&s.train), ["hold", "a", "old"]);
    }

    #[test]
    fn split_preserves_folders_and_training_positive() {
        let entries = [
            entry("keep", 8, Pick, Some("b")),
            entry("drop", 1, Reject, Some("b")),
            entry("neutral", 9, Hold, Some("b")),
            entry("reserve", 9, Pick, Some("a")),
            entry("loose", 2, Reject, None),
        ];
        let s = split_recent_holdout(&entries, 3, 2, true);
        assert_eq!(keys(&s.test), ["keep", "loose", "drop"]);
        assert_eq!(keys(&s.train), ["reserve"]);
        let s = split_recent_holdout(&entries, 0, 0, true);
        assert!(s.test.is_empty());
        assert_eq!(s.train.len(), entries.len());
    }

    #[test]
    fn folder_quotas_allow_overshoot_and_loose_positives_follow_folders() {
        let entries = [
            entry("loose", 5, Pick, None),
            entry("p", 4, Pick, Some("new")),
            entry("p2", 3, Pick, Some("new")),
            entry("old", 2, Pick, Some("old")),
            entry("n", 1, Reject, None),
        ];
        let s = split_recent_holdout(&entries, 1, 0, true);
        assert_eq!(keys(&s.test), ["p", "p2"]);
        let s = split_recent_holdout(&entries, 5, 1, true);
        assert_eq!(keys(&s.test), ["p", "p2", "old", "n"]);
        assert_eq!(keys(&s.train), ["loose"]);
    }

    #[test]
    fn ablation_retains_caller_hyperparameters() {
        let mut entries = vec![
            entry("old", 0, Pick, None),
            entry("recent", 100 * 86400, Pick, None),
            entry("neg", 0, Reject, None),
        ];
        entries[1].embedding = vec![0., 1.];
        entries[2].embedding = vec![-1., 0.];
        let cfg = TrainConfig {
            weights: WeightConfig {
                half_life_days: Some(7.0),
                small_data_threshold: 0,
                use_class_balance: false,
                min_time_weight: 0.01,
                ..WeightConfig::full()
            },
            l2_lambda: 0.4,
            max_iters: 3,
            enable_genre_split: false,
            ..TrainConfig::default()
        };
        let now = 100 * 86400;
        let baseline = TasteModel::train(
            &entries,
            backbone(),
            now,
            None,
            &TrainConfig {
                force_stage: Some(HeadStage::Linear),
                ..cfg.clone()
            },
        )
        .unwrap();
        let steps = run_ablation(&entries, &entries, backbone(), now, None, &cfg, &[1]).unwrap();
        let full = steps.last().unwrap();
        assert_eq!(full.stats, baseline.stats);
        assert_eq!(full.metrics, evaluate_model(&baseline, &entries, &[1]));
    }

    #[test]
    fn ablation_includes_trainable_stages_in_order() {
        let entries = [entry("p", 0, Pick, None), entry("n", 0, Reject, None)];
        let prior =
            ColdStartPrior::from_good_bad(backbone(), vec![1., 0.], vec![-1., 0.], 1.).unwrap();
        let run = |p| {
            run_ablation(
                &entries,
                &entries,
                backbone(),
                0,
                p,
                &TrainConfig::default(),
                &[1],
            )
            .unwrap()
        };
        let seven = run(Some(&prior));
        let names = [
            "cold_start",
            "centroid",
            "linear_plain",
            "linear_time_signal",
            "linear_hard_neg_c1",
            "linear_dup_downweight_d",
            "linear_full_pairwise_c2",
        ];
        assert_eq!(
            seven.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            names
        );
        assert_eq!(
            run(None)
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>(),
            names[1..]
        );
        let cfg = TrainConfig::default();
        let only_prior =
            run_ablation(&[], &entries, backbone(), 0, Some(&prior), &cfg, &[]).unwrap();
        assert_eq!(only_prior.len(), 1);
        assert_eq!(only_prior[0].stage, HeadStage::ColdStart);
        assert!(run_ablation(&[], &[], backbone(), 0, None, &cfg, &[]).is_err());
        assert!(run_ablation(
            &entries,
            &[],
            BackboneId::ClipViTB32,
            0,
            Some(&prior),
            &cfg,
            &[]
        )
        .is_err());
    }
}
