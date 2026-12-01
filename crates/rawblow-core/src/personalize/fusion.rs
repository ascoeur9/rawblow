//! Personal taste ranks the candidates that survive technical and group culling.

use crate::cull_ext::{explain_group_culling, CullItem, GroupCullParams, GroupOutcome, PhotoMeta};
use crate::quality::{finite_score, score_desc, CheckKind, CullCriteria, QualityReport, Verdict};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FusionConfig {
    pub taste_weight: f32,
    pub tech_weight: f32,
    pub focus_subweight: f32,
    pub exposure_subweight: f32,
    pub tilt_subweight: f32,
    pub tilt_max_ref_deg: f32,
    pub tilt_min_confidence: f32,
    pub use_hard_tech_gates: bool,
    pub require_face: bool,
    pub require_eyes_open: bool,
    pub sharp_ai_min: Option<f32>,
    pub require_object_match: bool,
}

impl Default for FusionConfig {
    fn default() -> Self {
        Self {
            taste_weight: 0.7,
            tech_weight: 0.3,
            focus_subweight: 0.50,
            exposure_subweight: 0.35,
            tilt_subweight: 0.15,
            tilt_max_ref_deg: 12.0,
            tilt_min_confidence: 0.2,
            use_hard_tech_gates: true,
            require_face: false,
            require_eyes_open: false,
            sharp_ai_min: None,
            require_object_match: false,
        }
    }
}

fn unit_score(value: Option<f32>) -> Option<f32> {
    finite_score(value).map(|v| v.clamp(0.0, 1.0))
}

// Ignore invalid weights and accumulate in f64 so even f32::MAX weights are usable.
fn weight(value: f32) -> f64 {
    finite_score(Some(value)).unwrap_or(0.0).max(0.0) as f64
}

pub fn tech_quality_score(report: &QualityReport, cfg: &FusionConfig) -> f32 {
    let focus = weight(cfg.focus_subweight);
    let exposure = weight(cfg.exposure_subweight);
    let mut total = focus + exposure;
    let mut sum = focus * unit_score(Some(report.focus.sharpness)).unwrap_or(0.0) as f64
        + exposure * unit_score(Some(report.exposure.score)).unwrap_or(0.0) as f64;
    let tilt = weight(cfg.tilt_subweight);
    if tilt > 0.0
        && report.tilt.confidence.is_finite()
        && report.tilt.confidence >= cfg.tilt_min_confidence
        && report.tilt.degrees.is_finite()
    {
        let fraction = report.tilt.degrees.abs() / cfg.tilt_max_ref_deg.max(1e-3);
        sum += tilt * (1.0 - fraction.clamp(0.0, 1.0)) as f64;
        total += tilt;
    }
    if total > 0.0 {
        (sum / total).clamp(0.0, 1.0) as f32
    } else {
        0.0
    }
}

fn blend(taste: Option<f32>, tech: f32, cfg: &FusionConfig) -> f32 {
    let Some(taste) = taste else { return tech };
    let a = weight(cfg.taste_weight);
    let b = weight(cfg.tech_weight);
    if a + b > 0.0 {
        ((a * taste as f64 + b * tech as f64) / (a + b)).clamp(0.0, 1.0) as f32
    } else {
        taste
    }
}

pub fn fuse_score(taste: Option<f32>, report: &QualityReport, cfg: &FusionConfig) -> f32 {
    blend(unit_score(taste), tech_quality_score(report, cfg), cfg)
}

#[derive(Debug, Clone)]
pub struct PersonalizedCandidate {
    pub report: QualityReport,
    pub taste_score: Option<f32>,
    pub eyes_open: Option<bool>,
    pub dhash: Option<u64>,
    pub shot_time: Option<i64>,
    pub meta: PhotoMeta,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateFailReason {
    Focus,
    Exposure,
    Tilt,
    FaceMissing,
    EyesClosed,
    SharpAiLow,
    ObjectMissing,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PersonalizedOutcome {
    pub included: bool,
    pub good: bool,
    pub gate_failures: Vec<GateFailReason>,
    pub taste_score: Option<f32>,
    pub tech_score: f32,
    pub fused_score: f32,
    /// One-based rank among group survivors, before the final selection.
    pub rank: Option<usize>,
    pub group: GroupOutcome,
}

pub fn evaluate_hard_gates(
    candidate: &PersonalizedCandidate,
    criteria: &CullCriteria,
    cfg: &FusionConfig,
) -> Vec<GateFailReason> {
    let mut failures = Vec::new();
    if !cfg.use_hard_tech_gates {
        return failures;
    }
    let report = &candidate.report;
    let tech_criteria = CullCriteria {
        use_aesthetic: false,
        ..*criteria
    };
    for check in tech_criteria.checks(report).into_iter().filter(|c| c.fail) {
        failures.push(match check.kind {
            CheckKind::Focus => GateFailReason::Focus,
            CheckKind::Exposure => GateFailReason::Exposure,
            CheckKind::Tilt => GateFailReason::Tilt,
            CheckKind::Aesthetic => continue,
        });
    }
    if cfg.require_face && report.face == Some(false) {
        failures.push(GateFailReason::FaceMissing);
    }
    if cfg.require_eyes_open && candidate.eyes_open == Some(false) {
        failures.push(GateFailReason::EyesClosed);
    }
    if let (Some(min), Some(actual)) = (
        finite_score(cfg.sharp_ai_min),
        finite_score(report.sharp_ai),
    ) {
        if actual < min {
            failures.push(GateFailReason::SharpAiLow);
        }
    }
    if cfg.require_object_match && report.object_match == Some(false) {
        failures.push(GateFailReason::ObjectMissing);
    }
    failures
}

/// Supply candidates in shooting order for time-based burst grouping. Results retain input order.
pub fn rank_and_cull(
    candidates: &[PersonalizedCandidate],
    criteria: &CullCriteria,
    group_params: &GroupCullParams,
    fusion_cfg: &FusionConfig,
    top_n: usize,
    min_fused_score: Option<f32>,
) -> Vec<PersonalizedOutcome> {
    let mut items = Vec::with_capacity(candidates.len());
    let mut scores = Vec::with_capacity(candidates.len());
    for c in candidates {
        let gate_failures = evaluate_hard_gates(c, criteria, fusion_cfg);
        let taste_score = unit_score(c.taste_score);
        let tech_score = tech_quality_score(&c.report, fusion_cfg);
        let fused_score = blend(taste_score, tech_score, fusion_cfg);
        items.push(CullItem {
            good: gate_failures.is_empty(),
            rank: fused_score,
            aesthetic: Some(fused_score),
            sharp: Some(c.report.focus.sharpness),
            dhash: c.dhash,
            shot_time: c.shot_time,
            meta: c.meta.clone(),
        });
        scores.push((gate_failures, taste_score, tech_score, fused_score));
    }
    let groups = explain_group_culling(&items, group_params);
    let mut outcomes: Vec<_> = scores
        .into_iter()
        .zip(groups)
        .map(
            |((gate_failures, taste_score, tech_score, fused_score), group)| PersonalizedOutcome {
                included: group.included,
                good: group.good,
                gate_failures,
                taste_score,
                tech_score,
                fused_score,
                rank: None,
                group,
            },
        )
        .collect();
    let mut survivors: Vec<_> = (0..outcomes.len())
        .filter(|&i| outcomes[i].included && outcomes[i].good)
        .collect();
    survivors.sort_unstable_by(|&a, &b| {
        score_desc(outcomes[a].fused_score, outcomes[b].fused_score)
            .then_with(|| {
                score_desc(
                    candidates[a].report.focus.sharpness,
                    candidates[b].report.focus.sharpness,
                )
            })
            .then(a.cmp(&b))
    });
    let min = finite_score(min_fused_score);
    for (pos, i) in survivors.into_iter().enumerate() {
        let outcome = &mut outcomes[i];
        outcome.rank = Some(pos + 1);
        outcome.good = if top_n > 0 {
            pos < top_n
        } else {
            min.is_none_or(|s| outcome.fused_score >= s)
        };
    }
    outcomes
}

/// Included failures retain their scores for display. Keep legacy top-N disabled
/// when finalizing these already-ranked verdicts, since it ranks every scored tuple.
pub fn to_finalize_tuples(outcomes: &[PersonalizedOutcome]) -> Vec<(usize, Verdict, Option<f32>)> {
    outcomes
        .iter()
        .enumerate()
        .map(|(i, o)| {
            let verdict = if o.included && o.good {
                Verdict::Good
            } else {
                Verdict::Bad
            };
            (i, verdict, o.included.then_some(o.fused_score))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cull_ext::MetaFilter;
    use crate::quality::{finalize_cull_verdicts, ExposureReport, FocusReport, TiltReport};

    fn shot(taste: f32) -> PersonalizedCandidate {
        PersonalizedCandidate {
            report: QualityReport {
                focus: FocusReport {
                    sharpness: 0.8,
                    acutance: 0.0,
                    in_focus: true,
                },
                exposure: ExposureReport {
                    score: 0.8,
                    mean: 0.5,
                    highlight_clip: 0.0,
                    shadow_clip: 0.0,
                    dynamic_range: 0.9,
                },
                tilt: TiltReport {
                    degrees: 0.0,
                    confidence: 0.0,
                },
                aesthetic: Some(0.0),
                face: None,
                sharp_ai: None,
                object_match: None,
            },
            eyes_open: None,
            taste_score: Some(taste),
            dhash: None,
            shot_time: None,
            meta: PhotoMeta::default(),
        }
    }

    fn groups() -> GroupCullParams {
        GroupCullParams {
            use_meta: false,
            meta_filter: MetaFilter::default(),
            use_burst: false,
            burst_gap_secs: 1,
            burst_keep: 1,
            use_dedup: false,
            dedup_hamming: 1,
            dedup_keep: 1,
        }
    }

    #[test]
    fn tech_score_renormalizes_only_active_measurements() {
        let cfg = FusionConfig::default();
        let mut q = shot(0.7).report;
        q.exposure.score = 0.6;
        q.tilt.degrees = -6.0;
        q.tilt.confidence = 0.2;
        assert!((tech_quality_score(&q, &cfg) - 0.685).abs() < 1e-6);
        q.tilt.confidence = 0.19;
        assert!((tech_quality_score(&q, &cfg) - 0.61 / 0.85).abs() < 1e-6);
        q.focus.sharpness = f32::NAN;
        q.tilt.degrees = f32::NAN;
        q.tilt.confidence = 1.0;
        assert!((tech_quality_score(&q, &cfg) - 0.21 / 0.85).abs() < 1e-6);
        q.exposure.score = f32::INFINITY;
        assert_eq!(tech_quality_score(&q, &cfg), 0.0);
        let disabled = FusionConfig {
            focus_subweight: -1.0,
            exposure_subweight: f32::NAN,
            tilt_subweight: 0.0,
            ..cfg
        };
        assert_eq!(tech_quality_score(&shot(0.7).report, &disabled), 0.0);
    }

    #[test]
    fn fusion_blends_or_falls_back_to_available_score() {
        let cfg = FusionConfig::default();
        let q = shot(0.2).report;
        assert!((fuse_score(Some(0.2), &q, &cfg) - 0.38).abs() < 1e-6);
        for missing in [None, Some(f32::NAN)] {
            assert_eq!(fuse_score(missing, &q, &cfg), 0.8);
        }
        let disabled = FusionConfig {
            taste_weight: -1.0,
            tech_weight: 0.0,
            ..cfg
        };
        assert_eq!(fuse_score(Some(1.5), &q, &disabled), 1.0);
    }

    #[test]
    fn hard_failures_cannot_take_a_top_slot() {
        let cfg = FusionConfig {
            require_eyes_open: true,
            ..FusionConfig::default()
        };
        let criteria = CullCriteria {
            use_aesthetic: true,
            ..CullCriteria::default()
        };
        let mut shots = vec![shot(0.99), shot(0.99), shot(0.99), shot(0.60)];
        shots[0].report.focus.sharpness = 0.0;
        shots[1].report.exposure.score = 0.0;
        shots[2].eyes_open = Some(false);
        let outcomes = rank_and_cull(&shots, &criteria, &groups(), &cfg, 1, None);
        for (o, reason) in outcomes.iter().zip([
            GateFailReason::Focus,
            GateFailReason::Exposure,
            GateFailReason::EyesClosed,
        ]) {
            assert!(o.included && !o.good);
            assert_eq!(o.gate_failures, [reason]);
            assert_eq!(o.rank, None);
            assert!(o.fused_score > outcomes[3].fused_score);
        }
        assert!(outcomes[3].good);
        assert_eq!(outcomes[3].rank, Some(1));
    }

    #[test]
    fn optional_gates_only_reject_measured_failures() {
        let mut c = shot(1.0);
        let criteria = CullCriteria::default();
        let cfg = FusionConfig {
            require_face: true,
            sharp_ai_min: Some(0.5),
            require_object_match: true,
            ..FusionConfig::default()
        };
        c.report.sharp_ai = Some(f32::NAN);
        assert!(evaluate_hard_gates(&c, &criteria, &cfg).is_empty());
        c.report.face = Some(false);
        c.report.sharp_ai = Some(0.3);
        c.report.object_match = Some(false);
        c.report.tilt = TiltReport {
            degrees: 9.0,
            confidence: 0.8,
        };
        assert_eq!(
            evaluate_hard_gates(&c, &criteria, &cfg),
            [
                GateFailReason::Tilt,
                GateFailReason::FaceMissing,
                GateFailReason::SharpAiLow,
                GateFailReason::ObjectMissing
            ]
        );
        let off = FusionConfig {
            use_hard_tech_gates: false,
            ..cfg
        };
        assert!(evaluate_hard_gates(&c, &criteria, &off).is_empty());
    }

    #[test]
    fn meta_exclusion_keeps_group_verdict_but_has_no_rank() {
        let mut shots = [shot(1.0), shot(0.1)];
        shots[0].meta.iso = Some(3200);
        let params = GroupCullParams {
            use_meta: true,
            meta_filter: MetaFilter {
                iso_max: Some(800),
                ..Default::default()
            },
            ..groups()
        };
        let out = rank_and_cull(
            &shots,
            &CullCriteria::default(),
            &params,
            &FusionConfig::default(),
            1,
            None,
        );
        assert!(!out[0].included && out[0].good);
        assert_eq!(out[0].rank, None);
        assert_eq!(out[1].rank, Some(1));
        assert!(out[1].good);
        assert_eq!(to_finalize_tuples(&out)[0], (0, Verdict::Bad, None));
    }

    #[test]
    fn burst_and_duplicate_winners_follow_taste_before_final_selection() {
        let mut shots = [shot(0.5), shot(0.8), shot(0.9), shot(0.6)];
        shots[0].shot_time = Some(100);
        shots[1].shot_time = Some(101);
        shots[1].dhash = Some(0);
        shots[2].dhash = Some(1);
        let params = GroupCullParams {
            use_burst: true,
            use_dedup: true,
            ..groups()
        };
        let run = |n, min| {
            rank_and_cull(
                &shots,
                &CullCriteria::default(),
                &params,
                &FusionConfig::default(),
                n,
                min,
            )
        };
        let out = run(1, Some(1.0));
        assert!(out[0].group.burst.unwrap().demoted());
        assert!(out[1].group.dedup.unwrap().demoted());
        assert_eq!(
            out.iter().map(|o| o.rank).collect::<Vec<_>>(),
            vec![None, None, Some(1), Some(2)]
        );
        assert!(out[2].good && !out[3].good);
        assert_eq!(out, run(0, Some(out[2].fused_score)));
        assert!(run(0, Some(f32::NAN))[3].good);
    }

    #[test]
    fn ties_use_sharpness_then_input_order() {
        let mut shots = [shot(0.5), shot(0.5), shot(0.5), shot(0.5), shot(f32::NAN)];
        shots[0].report.focus.sharpness = f32::NAN;
        shots[1].report.focus.sharpness = 0.6;
        shots[4].report.focus.sharpness = 0.0;
        let cfg = FusionConfig {
            tech_weight: 0.0,
            use_hard_tech_gates: false,
            ..Default::default()
        };
        let out = rank_and_cull(&shots, &CullCriteria::default(), &groups(), &cfg, 1, None);
        assert_eq!(
            out.iter().map(|o| o.rank).collect::<Vec<_>>(),
            vec![Some(4), Some(3), Some(1), Some(2), Some(5)]
        );
        assert_eq!(out[4].taste_score, None);
        assert!(out[2].good && !out[3].good);
    }

    #[test]
    fn finalized_tuples_keep_gate_failures_bad_and_scores_available() {
        let mut shots = [shot(0.99), shot(0.6)];
        shots[0].report.focus.sharpness = 0.0;
        let out = rank_and_cull(
            &shots,
            &CullCriteria::default(),
            &groups(),
            &FusionConfig::default(),
            1,
            None,
        );
        let mut tuples = to_finalize_tuples(&out);
        finalize_cull_verdicts(&mut tuples, true, 0, 0.5);
        assert_eq!(
            tuples,
            [
                (0, Verdict::Bad, Some(out[0].fused_score)),
                (1, Verdict::Good, Some(out[1].fused_score))
            ]
        );
    }
}
