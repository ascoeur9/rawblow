//! Absolute and pairwise training examples for the personal taste heads.
use super::types::*;
use crate::cull_ext::{cluster_near_dups, group_bursts};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WeightConfig {
    pub half_life_days: Option<f64>,
    pub small_data_threshold: usize,
    pub min_time_weight: f64,
    pub use_signal_strength: bool,
    pub use_soft_labels: bool,
    pub signal_profile: SignalProfile,
    pub use_hard_neg_c1: bool,
    pub hard_neg_cos_threshold: f64,
    pub hard_neg_max_bonus: f64,
    pub use_dup_downweight_d: bool,
    pub burst_gap_secs: i64,
    pub dedup_hamming: u32,
    pub topic_cos_threshold: f64,
    pub min_dup_weight: f64,
    pub use_class_balance: bool,
    pub max_class_balance_ratio: f64,
    pub use_pairwise_c2: bool,
    pub pairwise_weight_ratio: f64,
}

impl Default for WeightConfig {
    fn default() -> Self {
        Self {
            half_life_days: Some(180.0),
            small_data_threshold: 20,
            min_time_weight: 0.15,
            use_signal_strength: true,
            use_soft_labels: true,
            signal_profile: SignalProfile::default(),
            use_hard_neg_c1: true,
            hard_neg_cos_threshold: 0.75,
            hard_neg_max_bonus: 2.5,
            use_dup_downweight_d: true,
            burst_gap_secs: 2,
            dedup_hamming: 6,
            topic_cos_threshold: 0.85,
            min_dup_weight: 0.2,
            use_class_balance: true,
            max_class_balance_ratio: 10.0,
            use_pairwise_c2: true,
            pairwise_weight_ratio: 0.5,
        }
    }
}

impl WeightConfig {
    pub fn plain() -> Self {
        Self {
            half_life_days: None,
            use_signal_strength: false,
            use_soft_labels: false,
            use_hard_neg_c1: false,
            use_dup_downweight_d: false,
            use_pairwise_c2: false,
            ..Self::default()
        }
    }
    pub fn with_time_and_signal() -> Self {
        Self {
            half_life_days: Some(180.0),
            use_signal_strength: true,
            use_soft_labels: true,
            ..Self::plain()
        }
    }
    pub fn with_hard_neg_c1() -> Self {
        Self {
            use_hard_neg_c1: true,
            ..Self::with_time_and_signal()
        }
    }
    pub fn with_dup_downweight_d() -> Self {
        Self {
            use_dup_downweight_d: true,
            ..Self::with_hard_neg_c1()
        }
    }
    pub fn full() -> Self {
        Self::default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WeightBreakdown {
    pub time_decay: f64,
    pub signal_strength: f64,
    pub hard_neg_bonus: f64,
    pub dup_factor: f64,
    pub class_balance: f64,
    pub burst_dup_cluster_size: usize,
    pub topic_density_size: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WeightedSample {
    pub entry_index: usize,
    pub target: f64,
    pub is_positive: bool,
    pub weight: f64,
    pub breakdown: WeightBreakdown,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PairwiseSample {
    pub keep_index: usize,
    pub drop_index: usize,
    pub diff: Vec<f32>,
    pub weight: f64,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct PreparedDataset {
    pub samples: Vec<WeightedSample>,
    pub pairs: Vec<PairwiseSample>,
    pub pos_count: usize,
    pub neg_count: usize,
    pub skipped_neutral: usize,
}

struct Active<'a> {
    entry: &'a VaultEntry,
    index: usize,
    norm: Vec<f32>,
    length: f64,
    positive: bool,
}

struct Groups(Vec<usize>);

impl Groups {
    fn root(&mut self, mut i: usize) -> usize {
        while self.0[i] != i {
            self.0[i] = self.0[self.0[i]];
            i = self.0[i];
        }
        i
    }
    fn join(&mut self, a: usize, b: usize) {
        let (a, b) = (self.root(a), self.root(b));
        self.0[a.max(b)] = a.min(b);
    }
    fn join_groups(&mut self, indices: &[usize], groups: Vec<Vec<usize>>) {
        for group in groups {
            if let Some((&first, rest)) = group.split_first() {
                for &j in rest {
                    self.join(indices[first], indices[j]);
                }
            }
        }
    }
}

fn burst_groups(active: &[Active<'_>], cfg: &WeightConfig) -> BTreeMap<usize, Vec<usize>> {
    let mut groups = Groups((0..active.len()).collect());
    let mut named = BTreeMap::new();
    let mut folders = BTreeMap::<_, Vec<usize>>::new();
    let mut hash_indices = Vec::new();
    let mut hashes = Vec::new();
    for (i, a) in active.iter().enumerate() {
        if let Some(name) = a.entry.burst_group.as_deref().filter(|s| !s.is_empty()) {
            if let Some(first) = named.insert(name, i) {
                groups.join(first, i);
            }
        }
        if a.entry.shot_time.is_some() {
            folders
                .entry(a.entry.folder_id.as_deref())
                .or_default()
                .push(i);
        }
        if let Some(hash) = a.entry.dhash {
            hashes.push(hash);
            hash_indices.push(i);
        }
    }
    for indices in folders.values_mut() {
        indices.sort_unstable_by_key(|&i| (active[i].entry.shot_time, active[i].index));
        // A gap exceeding i64::MAX can never be a burst; keep the signed
        // subtraction inside group_bursts representable even for imported dates.
        for chunk in indices.chunk_by(|&a, &b| {
            active[b]
                .entry
                .shot_time
                .unwrap()
                .checked_sub(active[a].entry.shot_time.unwrap())
                .is_some()
        }) {
            let times: Vec<_> = chunk.iter().map(|&i| active[i].entry.shot_time).collect();
            groups.join_groups(chunk, group_bursts(&times, cfg.burst_gap_secs));
        }
    }
    groups.join_groups(&hash_indices, cluster_near_dups(&hashes, cfg.dedup_hamming));
    let mut members = BTreeMap::<_, Vec<_>>::new();
    for i in 0..active.len() {
        members.entry(groups.root(i)).or_default().push(i);
    }
    members
}

fn apply_balance(data: &mut PreparedDataset, cfg: &WeightConfig) {
    if !cfg.use_class_balance || data.pos_count == 0 || data.neg_count == 0 {
        return;
    }
    // Common scaling cancels in the ratios and avoids overflowing either sum.
    let scale = data.samples.iter().map(|s| s.weight).fold(0.0, f64::max);
    let mut sums = [0.0; 2];
    for s in &data.samples {
        sums[s.is_positive as usize] += s.weight / scale;
    }
    let half = 0.5 * (sums[0] + sums[1]);
    let limit = cfg.max_class_balance_ratio.clamp(1.0, f64::MAX).max(1.0);
    for s in &mut data.samples {
        let factor = (half / sums[s.is_positive as usize]).clamp(1.0 / limit, limit);
        s.breakdown.class_balance = factor;
        s.weight = (s.weight * factor).clamp(f64::MIN_POSITIVE, f64::MAX);
    }
}

pub fn prepare_dataset(
    entries: &[VaultEntry],
    now_secs: i64,
    cfg: &WeightConfig,
) -> PreparedDataset {
    let mut data = PreparedDataset::default();
    let active: Vec<_> = entries
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| {
            let positive = match entry.signal.polarity() {
                SignalPolarity::Positive => true,
                SignalPolarity::Negative => false,
                SignalPolarity::Neutral => {
                    data.skipped_neutral += 1;
                    return None;
                }
            };
            let norm = l2_normalize(&entry.embedding)?;
            Some(Active {
                entry,
                index,
                length: l2_norm(&norm),
                norm,
                positive,
            })
        })
        .collect();
    data.pos_count = active.iter().filter(|a| a.positive).count();
    data.neg_count = active.len() - data.pos_count;

    let groups = burst_groups(&active, cfg);
    let mut cluster_sizes = vec![1; active.len()];
    let mut has_keep = vec![false; active.len()];
    for group in groups.values() {
        let keeps = group.iter().filter(|&&i| active[i].positive).count();
        for &i in group {
            cluster_sizes[i] = if active[i].positive {
                keeps
            } else {
                group.len() - keeps
            };
            has_keep[i] = keeps > 0;
        }
    }
    let alpha = if active.len() < cfg.small_data_threshold {
        active.len() as f64 / cfg.small_data_threshold as f64
    } else {
        1.0
    };
    let attenuate = |raw: f64| (1.0 - alpha) + alpha * raw;
    let max_bonus = cfg.hard_neg_max_bonus.clamp(1.0, f64::MAX).max(1.0);
    let mut density = vec![1; active.len()];
    let mut nearest = vec![-1.0_f64; active.len()];
    if cfg.use_dup_downweight_d || cfg.use_hard_neg_c1 {
        for (i, a) in active.iter().enumerate() {
            for j in i + 1..active.len() {
                let b = &active[j];
                let same = a.positive == b.positive;
                let negative = if a.positive { j } else { i };
                if a.norm.len() != b.norm.len()
                    || (same && !cfg.use_dup_downweight_d)
                    || (!same && (!cfg.use_hard_neg_c1 || has_keep[negative]))
                {
                    continue;
                }
                let cos = (dot_f64(&a.norm, &b.norm) / (a.length * b.length)).clamp(-1.0, 1.0);
                if same {
                    if cos >= cfg.topic_cos_threshold {
                        density[i] += 1;
                        density[j] += 1;
                    }
                } else {
                    nearest[negative] = nearest[negative].max(cos);
                }
            }
        }
    }
    for (i, a) in active.iter().enumerate() {
        let signal = a.entry.signal;
        let age =
            (i128::from(now_secs) - i128::from(a.entry.labeled_at_secs)).max(0) as f64 / 86400.0;
        let time_decay = cfg
            .half_life_days
            .filter(|hl| hl.is_finite() && *hl > 0.0)
            .map_or(1.0, |hl| {
                attenuate(
                    0.5_f64
                        .powf(age / hl)
                        .max(cfg.min_time_weight.clamp(0.0, 1.0)),
                )
            })
            .max(f64::MIN_POSITIVE);
        let signal_strength = if cfg.use_signal_strength {
            cfg.signal_profile.strength(signal).max(1e-6)
        } else {
            1.0
        };
        let hard = f64::from(a.positive);
        let target = if cfg.use_soft_labels {
            cfg.signal_profile.soft_target(signal).unwrap_or(hard)
        } else {
            hard
        };
        let threshold = cfg.hard_neg_cos_threshold;
        let hard_neg_bonus = if a.positive || !cfg.use_hard_neg_c1 || data.pos_count == 0 {
            1.0
        } else if has_keep[i] {
            max_bonus
        } else if threshold.is_finite() && threshold < 1.0 && nearest[i] > threshold {
            1.0 + ((nearest[i] - threshold) / (1.0 - threshold)).clamp(0.0, 1.0) * (max_bonus - 1.0)
        } else {
            1.0
        };
        let dup_factor = if cfg.use_dup_downweight_d {
            attenuate(
                (1.0 / (cluster_sizes[i].max(density[i]) as f64).sqrt())
                    .max(cfg.min_dup_weight.clamp(0.0, 1.0)),
            )
        } else {
            1.0
        };
        let breakdown = WeightBreakdown {
            time_decay,
            signal_strength,
            hard_neg_bonus,
            dup_factor,
            class_balance: 1.0,
            burst_dup_cluster_size: cluster_sizes[i],
            topic_density_size: density[i],
        };
        let weight = (time_decay * signal_strength * hard_neg_bonus * dup_factor)
            .clamp(f64::MIN_POSITIVE, f64::MAX);
        data.samples.push(WeightedSample {
            entry_index: a.index,
            target,
            is_positive: a.positive,
            weight,
            breakdown,
        });
    }
    apply_balance(&mut data, cfg);
    if cfg.use_pairwise_c2 {
        for group in groups.values() {
            let (keeps, drops): (Vec<_>, Vec<_>) =
                group.iter().copied().partition(|&i| active[i].positive);
            let denominator = (keeps.len() as f64 * drops.len() as f64).sqrt();
            for k in keeps {
                for &d in &drops {
                    if active[k].norm.len() != active[d].norm.len() {
                        continue;
                    }
                    let diff: Vec<_> = active[k]
                        .norm
                        .iter()
                        .zip(&active[d].norm)
                        .map(|(a, b)| a - b)
                        .collect();
                    if l2_norm(&diff) < 1e-12 {
                        continue;
                    }
                    let base = |i: usize| {
                        let b = data.samples[i].breakdown;
                        (b.time_decay * b.signal_strength).sqrt()
                    };
                    data.pairs.push(PairwiseSample {
                        keep_index: active[k].index,
                        drop_index: active[d].index,
                        diff,
                        weight: ((base(k) / denominator) * base(d)).max(f64::MIN_POSITIVE),
                    });
                }
            }
        }
    }
    data
}

#[cfg(test)]
mod tests {
    use super::*;
    use SignalKind::*;

    fn entry(key: usize, signal: SignalKind, x: &[f32]) -> VaultEntry {
        VaultEntry {
            photo_key: key.to_string(),
            backbone: BackboneId::Custom("test".into()),
            embedding: x.to_vec(),
            signal,
            labeled_at_secs: 0,
            shot_time: None,
            folder_id: None,
            burst_group: None,
            dhash: None,
            genre_portrait: None,
        }
    }
    fn close(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-10, "{a} != {b}");
    }

    #[test]
    fn label_clock_and_small_data_attenuation() {
        let now = 180 * 86400;
        let mut old = entry(0, Pick, &[1.0]);
        old.shot_time = Some(now);
        let mut future = entry(1, Pick, &[1.0]);
        future.labeled_at_secs = now + 200;
        future.shot_time = Some(0);
        let entries = [old, future];
        let mut cfg = WeightConfig {
            small_data_threshold: 0,
            ..WeightConfig::full()
        };
        let factors = |cfg: &WeightConfig| {
            prepare_dataset(&entries, now, cfg)
                .samples
                .into_iter()
                .map(|s| s.breakdown)
                .collect::<Vec<_>>()
        };
        close(factors(&cfg)[0].time_decay, 0.5);
        close(factors(&cfg)[1].time_decay, 1.0);
        cfg.small_data_threshold = 20;
        close(factors(&cfg)[0].time_decay, 0.95);
        close(factors(&cfg)[0].dup_factor, 0.9 + 0.1 / 2f64.sqrt());
        cfg.half_life_days = None;
        close(factors(&cfg)[0].time_decay, 1.0);
    }

    #[test]
    fn signal_ladders_skip_invalid_and_neutral_and_keep_indices() {
        let mut entries: Vec<_> = [
            Exported,
            Hold,
            Pick,
            Star3,
            Deleted,
            Reject,
            FolderCompletedUnpicked,
            Pick,
        ]
        .into_iter()
        .enumerate()
        .map(|(i, s)| entry(i, s, &[1.0]))
        .collect();
        entries[7].embedding = vec![f32::NAN];
        let ds = prepare_dataset(&entries, 0, &WeightConfig::with_time_and_signal());
        assert_eq!((ds.pos_count, ds.neg_count, ds.skipped_neutral), (3, 3, 1));
        assert_eq!(
            ds.samples.iter().map(|s| s.entry_index).collect::<Vec<_>>(),
            [0, 2, 3, 4, 5, 6]
        );
        let s = &ds.samples;
        for i in [0, 1, 3, 4] {
            assert!(s[i].weight > s[i + 1].weight);
        }
        assert!(s[0].target > s[1].target && s[1].target > s[2].target);
        assert!(s[3].target < s[4].target && s[4].target < s[5].target);
        let plain = prepare_dataset(&entries, 0, &WeightConfig::plain());
        assert!(plain
            .samples
            .iter()
            .all(|s| s.target == f64::from(s.is_positive)));
    }

    #[test]
    fn hard_negatives_use_cosine_or_group_membership() {
        let mut entries = [
            entry(0, Pick, &[1., 0.]),
            entry(1, Reject, &[0.9, 0.43589]),
            entry(2, Reject, &[-1., 0.]),
            entry(3, Reject, &[-1., 0.]),
        ];
        entries[0].burst_group = Some("roll".into());
        entries[3].burst_group = entries[0].burst_group.clone();
        let ds = prepare_dataset(&entries, 0, &WeightConfig::with_hard_neg_c1());
        let bonus: Vec<_> = ds
            .samples
            .iter()
            .map(|s| s.breakdown.hard_neg_bonus)
            .collect();
        assert_eq!((bonus[0], bonus[2], bonus[3]), (1.0, 1.0, 2.5));
        assert!((bonus[1] - 1.9).abs() < 1e-4);
    }

    #[test]
    fn duplicate_groups_preserve_unique_keep_and_link_dates_and_hashes() {
        let mut entries: Vec<_> = (0..8)
            .map(|i| {
                let mut x = vec![0.; 9];
                x[i] = 1.;
                entry(i, if i == 0 { Pick } else { Reject }, &x)
            })
            .collect();
        // Unsorted time links 0..4, then a dHash links 4..7.
        for (i, e) in entries.iter_mut().enumerate() {
            if i <= 4 {
                e.shot_time = Some(8 - 2 * i as i64);
            }
            if i >= 4 {
                e.dhash = Some(100 + (i % 2) as u64);
            }
        }
        let mut other = entries[4].clone();
        other.folder_id = Some("other".into());
        other.dhash = None;
        entries.push(other);
        let cfg = WeightConfig {
            small_data_threshold: 0,
            topic_cos_threshold: 1.1,
            ..WeightConfig::with_dup_downweight_d()
        };
        let ds = prepare_dataset(&entries, 0, &cfg);
        close(ds.samples[0].breakdown.dup_factor, 1.0);
        for s in &ds.samples[1..8] {
            assert_eq!(s.breakdown.burst_dup_cluster_size, 7);
            close(s.breakdown.dup_factor, 1. / 7f64.sqrt());
        }
        assert_eq!(ds.samples[8].breakdown.burst_dup_cluster_size, 1);
    }

    #[test]
    fn multi_day_topic_density_respects_floor() {
        let entries: Vec<_> = (0..10)
            .map(|i| {
                let mut e = entry(i, Pick, &[1., 0.01 * i as f32]);
                e.shot_time = Some(86400 * i as i64);
                e
            })
            .collect();
        for floor in [0.2, 0.6] {
            let cfg = WeightConfig {
                small_data_threshold: 0,
                min_dup_weight: floor,
                ..WeightConfig::with_dup_downweight_d()
            };
            for s in prepare_dataset(&entries, 0, &cfg).samples {
                assert_eq!(
                    (
                        s.breakdown.burst_dup_cluster_size,
                        s.breakdown.topic_density_size
                    ),
                    (1, 10)
                );
                close(s.breakdown.dup_factor, (1. / 10f64.sqrt()).max(floor));
            }
        }
    }

    #[test]
    fn class_balance_equalizes_mass_up_to_cap() {
        let entries: Vec<_> = (0..10)
            .map(|i| entry(i, if i == 0 { Pick } else { Reject }, &[1.]))
            .collect();
        let mut cfg = WeightConfig::plain();
        let ds = prepare_dataset(&entries, 0, &cfg);
        close(
            ds.samples[0].weight,
            ds.samples[1..].iter().map(|s| s.weight).sum(),
        );
        cfg.max_class_balance_ratio = 2.0;
        let ds = prepare_dataset(&entries, 0, &cfg);
        close(ds.samples[0].breakdown.class_balance, 2.);
        close(ds.samples[1].breakdown.class_balance, 5. / 9.);
    }

    #[test]
    fn pairs_are_only_ordered_keep_drop_differences() {
        let mut entries: Vec<_> = (0..10)
            .map(|i| {
                let mut e = if i < 2 {
                    entry(i, Pick, &[2., 0.])
                } else {
                    entry(i, Reject, &[0., 4.])
                };
                e.burst_group = Some("set".into());
                e
            })
            .collect();
        entries.insert(0, entry(11, Hold, &[1., 0.]));
        let ds = prepare_dataset(&entries, 0, &WeightConfig::full());
        assert_eq!(ds.pairs.len(), 16);
        for (i, p) in ds.pairs.iter().enumerate() {
            assert_eq!((p.keep_index, p.drop_index), (1 + i / 8, 3 + i % 8));
            assert_eq!(p.diff, [1., -1.]);
            close(p.weight, 0.5);
        }
        entries[3].embedding = vec![4., 0.];
        assert_eq!(
            prepare_dataset(&entries, 0, &WeightConfig::full())
                .pairs
                .len(),
            14
        );
    }
}
