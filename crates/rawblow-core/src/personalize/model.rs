//! Cold-start, positive centroid, and regularized pairwise/absolute taste heads.
use super::types::*;
use super::weights::{prepare_dataset, PreparedDataset, WeightConfig};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};

pub const MODEL_FORMAT_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HeadStage {
    ColdStart,
    Centroid,
    Linear,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CentroidHead {
    pub centroid: Vec<f32>,
    pub cosine_center: f32,
    pub temperature: f32,
    pub pos_count: usize,
}

fn sample_embedding(entries: &[VaultEntry], index: usize, dim: usize) -> Result<Vec<f32>, String> {
    entries
        .get(index)
        .filter(|e| e.embedding.len() == dim)
        .and_then(|e| l2_normalize(&e.embedding))
        .ok_or_else(|| {
            format!("invalid embedding for sample at index {index} (expected dim {dim})")
        })
}

impl CentroidHead {
    pub fn fit(
        entries: &[VaultEntry],
        dataset: &PreparedDataset,
        prior: Option<&ColdStartPrior>,
        prior_weight: f64,
    ) -> Result<Self, String> {
        let positives = dataset.samples.iter().filter(|s| s.is_positive);
        let dim = positives
            .clone()
            .next()
            .and_then(|s| entries.get(s.entry_index))
            .ok_or("centroid requires a positive sample")?
            .embedding
            .len();
        let mut sum = vec![0.0; dim];
        let mut mass = 0.0;
        let mut pos_count = 0;
        for sample in positives {
            let x = sample_embedding(entries, sample.entry_index, dim)?;
            if !sample.weight.is_finite() || sample.weight <= 0.0 {
                return Err("invalid centroid sample weight".into());
            }
            for (v, x) in sum.iter_mut().zip(x) {
                *v += sample.weight * f64::from(x);
            }
            mass += sample.weight;
            pos_count += 1;
        }
        let mut direction = sum.clone();
        if let Some(p) = prior.filter(|p| p.dim == dim && prior_weight > 0.0) {
            if let Some(axis) = l2_normalize(&p.initial_weights()) {
                for (v, x) in direction.iter_mut().zip(axis) {
                    *v += prior_weight * f64::from(x);
                }
            }
        }
        let length = dot(&direction, &direction).sqrt();
        if length == 0.0 || !length.is_finite() {
            return Err("positive centroid has no finite direction".into());
        }
        let centroid: Vec<f32> = direction.iter().map(|x| (x / length) as f32).collect();
        // Linearity: mean cosine to a unit axis is its dot with the mean of the unit inputs.
        let mean_cos = sum
            .iter()
            .zip(&centroid)
            .map(|(s, &c)| s * f64::from(c))
            .sum::<f64>()
            / mass;
        let cosine_center = if pos_count >= 3 {
            (mean_cos - 0.15).clamp(0.15, 0.75) as f32
        } else {
            0.5
        };
        Ok(Self {
            centroid,
            cosine_center,
            temperature: 6.0,
            pos_count,
        })
    }
    pub fn raw_cosine(&self, embedding: &[f32]) -> Option<f32> {
        cosine_similarity(&self.centroid, embedding).map(|c| c as f32)
    }
    pub fn score(&self, embedding: &[f32]) -> Option<f32> {
        let cos = f64::from(self.raw_cosine(embedding)?);
        Some(
            sigmoid_f64(f64::from(self.temperature) * (cos - f64::from(self.cosine_center))) as f32,
        )
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LinearTrainParams {
    pub l2_lambda: f64,
    pub bias_lambda: f64,
    pub prior_strength: f64,
    pub pairwise_weight_ratio: f64,
    pub max_iters: usize,
    pub grad_tol: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct OptStats {
    pub iterations: usize,
    pub final_loss: f64,
    pub grad_norm: f64,
    pub converged: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LinearHead {
    pub weights: Vec<f32>,
    pub bias: f32,
}

fn dot(a: &[f64], b: &[f64]) -> f64 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

fn add_scaled(dest: &mut [f64], scale: f64, src: &[f64]) {
    for (a, b) in dest.iter_mut().zip(src) {
        *a += scale * b;
    }
}

struct Objective {
    samples: Vec<(Vec<f64>, f64, f64)>,
    pairs: Vec<(Vec<f64>, f64)>,
    prior: Vec<f64>,
    lambda: f64,
    bias_lambda: f64,
}

impl Objective {
    fn evaluate(&self, theta: &[f64]) -> (f64, Vec<f64>) {
        let dim = self.prior.len();
        let bias = theta[dim];
        let mut loss = 0.5 * self.bias_lambda * bias * bias;
        let mut grad = vec![0.0; dim + 1];
        grad[dim] = self.bias_lambda * bias;
        for j in 0..dim {
            let delta = theta[j] - self.prior[j];
            grad[j] = self.lambda * delta;
            loss += 0.5 * grad[j] * delta;
        }
        for (x, y, nw) in &self.samples {
            let z = dot(theta, x) + bias;
            loss += nw * (softplus_f64(z) - y * z);
            let err = nw * (sigmoid_f64(z) - y);
            add_scaled(&mut grad[..dim], err, x);
            grad[dim] += err;
        }
        for (diff, pw) in &self.pairs {
            let z = dot(theta, diff);
            loss += pw * softplus_f64(-z);
            add_scaled(&mut grad[..dim], pw * (sigmoid_f64(z) - 1.0), diff);
        }
        (loss, grad)
    }
}

struct Correction {
    step: Vec<f64>,
    grad_change: Vec<f64>,
    rho: f64,
}

fn lbfgs_direction(history: &VecDeque<Correction>, grad: &[f64]) -> Vec<f64> {
    let mut q = grad.to_vec();
    let mut alphas = Vec::with_capacity(history.len());
    for c in history.iter().rev() {
        let alpha = c.rho * dot(&c.step, &q);
        alphas.push(alpha);
        add_scaled(&mut q, -alpha, &c.grad_change);
    }
    if let Some(last) = history.back() {
        let gamma = dot(&last.step, &last.grad_change) / dot(&last.grad_change, &last.grad_change);
        for v in &mut q {
            *v *= gamma;
        }
    }
    for (c, alpha) in history.iter().zip(alphas.into_iter().rev()) {
        let beta = c.rho * dot(&c.grad_change, &q);
        add_scaled(&mut q, alpha - beta, &c.step);
    }
    q.into_iter().map(|x| -x).collect()
}

fn optimize(
    objective: &Objective,
    params: &LinearTrainParams,
) -> Result<(Vec<f64>, OptStats), String> {
    let mut theta = objective.prior.clone();
    theta.push(0.0);
    let (mut loss, mut grad) = objective.evaluate(&theta);
    let mut history = VecDeque::new();
    let mut iterations = 0;
    loop {
        let grad_norm = dot(&grad, &grad).sqrt();
        if !loss.is_finite() || !grad_norm.is_finite() {
            return Err("non-finite logistic loss or gradient".into());
        }
        let stats = OptStats {
            iterations,
            final_loss: loss,
            grad_norm,
            converged: grad_norm <= params.grad_tol,
        };
        if stats.converged || iterations >= params.max_iters {
            return Ok((theta, stats));
        }
        let mut direction = lbfgs_direction(&history, &grad);
        let mut slope = dot(&direction, &grad);
        if !slope.is_finite() || slope >= 0.0 {
            history.clear();
            direction = grad.iter().map(|g| -g).collect();
            slope = -dot(&grad, &grad);
        }
        let mut alpha = if history.is_empty() {
            1.0 / (1.0 + grad_norm)
        } else {
            1.0
        };
        let accepted = (0..30).find_map(|_| {
            let mut trial = theta.clone();
            add_scaled(&mut trial, alpha, &direction);
            let (trial_loss, trial_grad) = objective.evaluate(&trial);
            if trial_loss.is_finite()
                && trial_loss < loss
                && trial_loss <= loss + 1e-4 * alpha * slope
            {
                Some((trial, trial_loss, trial_grad))
            } else {
                alpha *= 0.5;
                None
            }
        });
        let Some((next, next_loss, next_grad)) = accepted else {
            return Ok((theta, stats));
        };
        let step: Vec<_> = next.iter().zip(&theta).map(|(a, b)| a - b).collect();
        let grad_change: Vec<_> = next_grad.iter().zip(&grad).map(|(a, b)| a - b).collect();
        let curvature = dot(&step, &grad_change);
        if curvature > 1e-12 * dot(&step, &step).sqrt() * dot(&grad_change, &grad_change).sqrt() {
            if history.len() == 10 {
                history.pop_front();
            }
            history.push_back(Correction {
                step,
                grad_change,
                rho: 1.0 / curvature,
            });
        }
        theta = next;
        loss = next_loss;
        grad = next_grad;
        iterations += 1;
    }
}

impl LinearHead {
    pub fn from_cold_start(prior: &ColdStartPrior) -> Self {
        Self {
            weights: prior.initial_weights(),
            bias: 0.0,
        }
    }
    pub fn fit(
        entries: &[VaultEntry],
        dataset: &PreparedDataset,
        dim: usize,
        prior: Option<&ColdStartPrior>,
        params: &LinearTrainParams,
    ) -> Result<(Self, OptStats), String> {
        if dim == 0 {
            return Err("linear head requires a nonzero dimension".into());
        }
        let prior = prior.filter(|p| p.dim == dim);
        let initial = if let Some(p) = prior {
            p.validate()?;
            Self::from_cold_start(p)
        } else {
            Self {
                weights: vec![0.0; dim],
                bias: 0.0,
            }
        };
        if !initial.weights.iter().all(|v| v.is_finite()) {
            return Err("non-finite prior weights".into());
        }
        let sum_abs: f64 = dataset.samples.iter().map(|s| s.weight).sum();
        let sum_pair: f64 = dataset.pairs.iter().map(|p| p.weight).sum();
        if sum_abs <= 0.0 && sum_pair <= 0.0 {
            return Ok((
                initial,
                OptStats {
                    converged: true,
                    ..OptStats::default()
                },
            ));
        }
        if ![
            sum_abs,
            sum_pair,
            params.l2_lambda,
            params.bias_lambda,
            params.prior_strength,
            params.pairwise_weight_ratio,
            params.grad_tol,
        ]
        .iter()
        .all(|&v| v.is_finite() && v >= 0.0)
        {
            return Err("invalid regularization, tolerance, or training weights".into());
        }
        let lambda = if prior.is_some() {
            params.l2_lambda * (1.0 + params.prior_strength / (dataset.samples.len() as f64 + 1.0))
        } else {
            params.l2_lambda.max(1e-8)
        };
        let mut objective = Objective {
            samples: Vec::with_capacity(dataset.samples.len()),
            pairs: Vec::with_capacity(dataset.pairs.len()),
            prior: initial.weights.into_iter().map(f64::from).collect(),
            lambda,
            bias_lambda: params.bias_lambda,
        };
        for s in &dataset.samples {
            if !(0.0..=1.0).contains(&s.target) || s.weight < 0.0 {
                return Err("invalid absolute sample".into());
            }
            if s.weight == 0.0 {
                continue;
            }
            let x = sample_embedding(entries, s.entry_index, dim)?;
            objective.samples.push((
                x.into_iter().map(f64::from).collect(),
                s.target,
                s.weight / sum_abs,
            ));
        }
        for p in &dataset.pairs {
            if p.diff.len() != dim || !p.diff.iter().all(|x| x.is_finite()) || p.weight < 0.0 {
                return Err("invalid pairwise sample".into());
            }
            if p.weight == 0.0 || params.pairwise_weight_ratio == 0.0 {
                continue;
            }
            objective.pairs.push((
                p.diff.iter().copied().map(f64::from).collect(),
                params.pairwise_weight_ratio * (p.weight / sum_pair),
            ));
        }
        let (theta, stats) = optimize(&objective, params)?;
        let mut weights: Vec<_> = theta.into_iter().map(|v| v as f32).collect();
        if !weights.iter().all(|v| v.is_finite()) {
            return Err("non-finite fitted parameters".into());
        }
        let bias = weights.pop().unwrap();
        Ok((Self { weights, bias }, stats))
    }
    pub fn logit(&self, embedding: &[f32]) -> Option<f32> {
        if embedding.len() != self.weights.len() {
            return None;
        }
        Some((dot_f64(&self.weights, &l2_normalize(embedding)?) + f64::from(self.bias)) as f32)
    }
    pub fn score(&self, embedding: &[f32]) -> Option<f32> {
        self.logit(embedding)
            .map(|z| sigmoid_f64(f64::from(z)) as f32)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TasteHead {
    ColdStart(LinearHead),
    Centroid(CentroidHead),
    Linear(LinearHead),
}

impl TasteHead {
    pub fn score(&self, embedding: &[f32]) -> Option<f32> {
        match self {
            Self::ColdStart(h) | Self::Linear(h) => h.score(embedding),
            Self::Centroid(h) => h.score(embedding),
        }
    }
    pub fn stage(&self) -> HeadStage {
        match self {
            Self::ColdStart(_) => HeadStage::ColdStart,
            Self::Centroid(_) => HeadStage::Centroid,
            Self::Linear(_) => HeadStage::Linear,
        }
    }
    fn validate(&self, dim: usize) -> Result<(), String> {
        let (v, valid): (&[f32], bool) = match self {
            Self::ColdStart(h) | Self::Linear(h) => (&h.weights, h.bias.is_finite()),
            Self::Centroid(h) => (
                &h.centroid,
                h.cosine_center.is_finite()
                    && h.temperature.is_finite()
                    && h.temperature > 0.0
                    && l2_norm(&h.centroid) >= 1e-12,
            ),
        };
        if !valid || v.len() != dim || !v.iter().all(|x| x.is_finite()) {
            return Err("invalid taste head dimensions or parameters".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TrainConfig {
    pub weights: WeightConfig,
    pub l2_lambda: f64,
    pub bias_lambda: f64,
    pub prior_strength: f64,
    pub max_iters: usize,
    pub grad_tol: f64,
    pub centroid_prior_weight: f64,
    pub min_positives_for_centroid: usize,
    pub min_pos_for_linear: usize,
    pub min_neg_for_linear: usize,
    pub min_pairs_for_linear: usize,
    pub force_stage: Option<HeadStage>,
    pub enable_genre_split: bool,
    pub genre_portrait_threshold: f32,
    pub min_samples_per_genre: usize,
}

impl Default for TrainConfig {
    fn default() -> Self {
        Self {
            weights: WeightConfig::default(),
            l2_lambda: 1e-2,
            bias_lambda: 1e-4,
            prior_strength: 5.0,
            max_iters: 200,
            grad_tol: 1e-6,
            centroid_prior_weight: 0.0,
            min_positives_for_centroid: 1,
            min_pos_for_linear: 5,
            min_neg_for_linear: 5,
            min_pairs_for_linear: 5,
            force_stage: None,
            enable_genre_split: true,
            genre_portrait_threshold: 0.5,
            min_samples_per_genre: 16,
        }
    }
}

impl From<&TrainConfig> for LinearTrainParams {
    fn from(cfg: &TrainConfig) -> Self {
        Self {
            l2_lambda: cfg.l2_lambda,
            bias_lambda: cfg.bias_lambda,
            prior_strength: cfg.prior_strength,
            pairwise_weight_ratio: cfg.weights.pairwise_weight_ratio,
            max_iters: cfg.max_iters,
            grad_tol: cfg.grad_tol,
        }
    }
}

impl Default for LinearTrainParams {
    fn default() -> Self {
        Self::from(&TrainConfig::default())
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct TrainStats {
    pub total_entries: usize,
    pub pos_count: usize,
    pub neg_count: usize,
    pub skipped_neutral: usize,
    pub pair_count: usize,
    pub portrait_entries: usize,
    pub non_portrait_entries: usize,
    pub has_portrait_head: bool,
    pub has_non_portrait_head: bool,
    pub iterations: usize,
    pub final_loss: f64,
    pub grad_norm: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TasteModel {
    pub format_version: u32,
    pub backbone: BackboneId,
    pub dim: usize,
    pub trained_at_secs: i64,
    pub stage: HeadStage,
    pub global: TasteHead,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub portrait_head: Option<TasteHead>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub non_portrait_head: Option<TasteHead>,
    pub genre_portrait_threshold: f32,
    pub stats: TrainStats,
}

fn fit_head(
    entries: &[VaultEntry],
    ds: &PreparedDataset,
    dim: usize,
    stage: HeadStage,
    prior: Option<&ColdStartPrior>,
    cfg: &TrainConfig,
) -> Result<(TasteHead, OptStats), String> {
    let head = match stage {
        HeadStage::ColdStart => TasteHead::ColdStart(LinearHead::from_cold_start(
            prior.ok_or("cold start requires a prior")?,
        )),
        HeadStage::Centroid => TasteHead::Centroid(CentroidHead::fit(
            entries,
            ds,
            prior,
            cfg.centroid_prior_weight,
        )?),
        HeadStage::Linear => {
            if ds.samples.is_empty() && ds.pairs.is_empty() {
                return Err("linear stage requires training data".into());
            }
            let (head, stats) = LinearHead::fit(entries, ds, dim, prior, &cfg.into())?;
            return Ok((TasteHead::Linear(head), stats));
        }
    };
    head.validate(dim)?;
    Ok((head, OptStats::default()))
}

impl TasteModel {
    pub fn train(
        entries: &[VaultEntry],
        backbone: BackboneId,
        now_secs: i64,
        prior: Option<&ColdStartPrior>,
        cfg: &TrainConfig,
    ) -> Result<Self, String> {
        if let Some(p) = prior {
            if p.backbone != backbone {
                return Err("cold-start prior backbone mismatch".into());
            }
            p.validate()?;
        }
        if !cfg.genre_portrait_threshold.is_finite() {
            return Err("genre threshold must be finite".into());
        }
        let matching: Vec<_> = entries
            .iter()
            .filter(|e| e.backbone == backbone)
            .cloned()
            .collect();
        let dim = prior
            .map(|p| p.dim)
            .or_else(|| matching.first().map(|e| e.embedding.len()))
            .ok_or("not enough labeled samples and no cold-start prior")?;
        for e in &matching {
            e.validate()?;
            if e.embedding.len() != dim {
                return Err(format!("embedding dimension mismatch for {}", e.photo_key));
            }
        }
        let ds = prepare_dataset(&matching, now_secs, &cfg.weights);
        let stage = if let Some(stage) = cfg.force_stage {
            stage
        } else if (ds.pos_count >= cfg.min_pos_for_linear && ds.neg_count >= cfg.min_neg_for_linear)
            || (ds.pos_count >= 1 && ds.pairs.len() >= cfg.min_pairs_for_linear)
        {
            HeadStage::Linear
        } else if ds.pos_count >= cfg.min_positives_for_centroid {
            HeadStage::Centroid
        } else if prior.is_some() {
            HeadStage::ColdStart
        } else {
            return Err("not enough labeled samples and no cold-start prior".into());
        };
        let (global, opt) = fit_head(&matching, &ds, dim, stage, prior, cfg)?;
        let mut stats = TrainStats {
            total_entries: matching.len(),
            pos_count: ds.pos_count,
            neg_count: ds.neg_count,
            skipped_neutral: ds.skipped_neutral,
            pair_count: ds.pairs.len(),
            iterations: opt.iterations,
            final_loss: opt.final_loss,
            grad_norm: opt.grad_norm,
            ..TrainStats::default()
        };
        drop(ds);
        let mut portrait = Vec::new();
        let mut non_portrait = Vec::new();
        for e in matching {
            if let Some(g) = e.genre_portrait {
                if g >= cfg.genre_portrait_threshold {
                    portrait.push(e);
                } else {
                    non_portrait.push(e);
                }
            }
        }
        let fit_bucket = |bucket: &[VaultEntry]| -> Result<Option<TasteHead>, String> {
            if !cfg.enable_genre_split
                || stage == HeadStage::ColdStart
                || bucket.len() < cfg.min_samples_per_genre
            {
                return Ok(None);
            }
            let ds = prepare_dataset(bucket, now_secs, &cfg.weights);
            let eligible = match stage {
                HeadStage::Linear => {
                    ds.pos_count >= cfg.min_pos_for_linear
                        && (ds.neg_count >= cfg.min_neg_for_linear
                            || ds.pairs.len() >= cfg.min_pairs_for_linear)
                }
                HeadStage::Centroid => ds.pos_count >= cfg.min_positives_for_centroid,
                HeadStage::ColdStart => false,
            };
            if eligible {
                Ok(Some(fit_head(bucket, &ds, dim, stage, prior, cfg)?.0))
            } else {
                Ok(None)
            }
        };
        let portrait_head = fit_bucket(&portrait)?;
        let non_portrait_head = fit_bucket(&non_portrait)?;
        stats.portrait_entries = portrait.len();
        stats.non_portrait_entries = non_portrait.len();
        stats.has_portrait_head = portrait_head.is_some();
        stats.has_non_portrait_head = non_portrait_head.is_some();
        Ok(Self {
            format_version: MODEL_FORMAT_VERSION,
            backbone,
            dim,
            trained_at_secs: now_secs,
            stage,
            global,
            portrait_head,
            non_portrait_head,
            genre_portrait_threshold: cfg.genre_portrait_threshold,
            stats,
        })
    }
    pub fn score(&self, embedding: &[f32], genre_portrait: Option<f32>) -> Option<f32> {
        if embedding.len() != self.dim {
            return None;
        }
        let head = match genre_portrait.filter(|g| g.is_finite()) {
            Some(g) if g >= self.genre_portrait_threshold => self.portrait_head.as_ref(),
            Some(_) => self.non_portrait_head.as_ref(),
            None => None,
        };
        head.unwrap_or(&self.global).score(embedding)
    }
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)?;
        }
        crate::fsio::write_atomic(
            path,
            &serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?,
        )
    }
    pub fn load(path: &Path, expected_backbone: &BackboneId) -> Result<Self, String> {
        let bytes =
            std::fs::read(path).map_err(|e| format!("read taste model {}: {e}", path.display()))?;
        let model: Self = serde_json::from_slice(&bytes)
            .map_err(|e| format!("parse taste model {}: {e}", path.display()))?;
        if model.format_version != MODEL_FORMAT_VERSION {
            return Err(format!(
                "unsupported taste model version {}",
                model.format_version
            ));
        }
        if &model.backbone != expected_backbone {
            return Err(format!(
                "taste model backbone mismatch: expected {}, found {}",
                expected_backbone.id_str(),
                model.backbone.id_str()
            ));
        }
        if model.dim == 0
            || model
                .backbone
                .expected_dim()
                .is_some_and(|d| d != model.dim)
        {
            return Err("invalid taste model dimension".into());
        }
        for h in std::iter::once(&model.global)
            .chain(model.portrait_head.iter())
            .chain(model.non_portrait_head.iter())
        {
            h.validate(model.dim)?;
            if h.stage() != model.stage {
                return Err("inconsistent taste head stage".into());
            }
        }
        Ok(model)
    }
    pub fn default_path(backbone: &BackboneId) -> PathBuf {
        personalize_dir().join(format!("taste-head-{}.json", backbone.id_str()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn backbone() -> BackboneId {
        BackboneId::Custom("unit".into())
    }
    fn prior(dim: usize) -> ColdStartPrior {
        let mut good = vec![0.; dim];
        good[0] = -1.;
        let mut bad = vec![0.; dim];
        bad[0] = 1.;
        ColdStartPrior::from_good_bad(backbone(), good, bad, 1.5).unwrap()
    }
    fn entry(i: usize, positive: bool, x: Vec<f32>) -> VaultEntry {
        VaultEntry {
            photo_key: i.to_string(),
            backbone: backbone(),
            embedding: x,
            signal: if positive {
                SignalKind::Pick
            } else {
                SignalKind::Reject
            },
            labeled_at_secs: 0,
            folder_id: None,
            shot_time: None,
            dhash: None,
            burst_group: None,
            genre_portrait: None,
        }
    }

    #[test]
    fn cold_start_reproduces_zero_shot() {
        let p = prior(2);
        let model =
            TasteModel::train(&[], backbone(), 10, Some(&p), &TrainConfig::default()).unwrap();
        assert_eq!(model.stage, HeadStage::ColdStart);
        for x in [[1., 0.], [0.4, 0.7], [-1., 0.]] {
            assert!((model.score(&x, None).unwrap() - p.zero_shot_score(&x).unwrap()).abs() < 1e-5);
        }
        assert_eq!(model.stats.total_entries, 0);
        assert!(TasteModel::train(&[], backbone(), 10, None, &TrainConfig::default()).is_err());
    }

    #[test]
    fn positive_centroid_is_monotonic_and_calibrated() {
        let entries: Vec<_> = (0..5).map(|i| entry(i, true, vec![2., 0.])).collect();
        let model =
            TasteModel::train(&entries, backbone(), 0, None, &TrainConfig::default()).unwrap();
        let TasteHead::Centroid(ref head) = model.global else {
            panic!("expected centroid");
        };
        assert_eq!(head.pos_count, 5);
        assert_eq!(head.cosine_center, 0.75);
        let scores = [[3., 0.], [0., 1.], [-2., 0.]].map(|x| model.score(&x, None).unwrap());
        assert!(scores[0] > scores[1] && scores[1] > scores[2]);
        let ds = prepare_dataset(&entries[..1], 0, &WeightConfig::plain());
        let head = CentroidHead::fit(&entries, &ds, Some(&prior(2)), 2.).unwrap();
        assert_eq!(head.cosine_center, 0.5);
        assert!(head.raw_cosine(&[-1., 0.]).unwrap() > 0.999);
    }

    #[test]
    fn deterministic_linear_fit_overrides_opposing_prior_512d() {
        let mut state = 1234567_u32;
        let mut entries = Vec::new();
        for i in 0..220 {
            let mut x: Vec<_> = (0..512)
                .map(|_| {
                    state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                    (state as f32 / u32::MAX as f32 - 0.5) * 0.09
                })
                .collect();
            x[0] += if i % 2 == 0 { 1.0 } else { -1.0 };
            entries.push(entry(i, i % 2 == 0, x));
        }
        let p = prior(512);
        let cfg = TrainConfig::default();
        let start = std::time::Instant::now();
        let model = TasteModel::train(&entries[..200], backbone(), 0, Some(&p), &cfg).unwrap();
        let elapsed = start.elapsed();
        assert_eq!(model.stage, HeadStage::Linear);
        let ds = prepare_dataset(&entries[..200], 0, &cfg.weights);
        let start = std::time::Instant::now();
        let (repeat, opt) =
            LinearHead::fit(&entries[..200], &ds, 512, Some(&p), &(&cfg).into()).unwrap();
        eprintln!(
            "512d x 200: full train {elapsed:?}, linear fit {:?}, {opt:?}",
            start.elapsed()
        );
        assert_eq!(TasteHead::Linear(repeat), model.global);
        assert!(opt.converged && opt.iterations > 0 && opt.iterations < cfg.max_iters);
        assert!(opt.grad_norm <= cfg.grad_tol && opt.final_loss.is_finite());
        for e in &entries[200..] {
            let positive = e.signal == SignalKind::Pick;
            assert_eq!(model.score(&e.embedding, None).unwrap() > 0.5, positive);
            assert_ne!(p.zero_shot_score(&e.embedding).unwrap() > 0.5, positive);
        }
    }

    #[test]
    fn pair_only_training_recovers_taste_delta() {
        let mut entries = Vec::new();
        for scene in 0..10 {
            for keep in [true, false] {
                let mut x = vec![0.; 11];
                x[scene + 1] = 10.;
                x[0] = if keep { 1. } else { -1. };
                let mut e = entry(entries.len(), keep, x);
                e.burst_group = Some(scene.to_string());
                entries.push(e);
            }
        }
        let mut ds = prepare_dataset(&entries, 0, &WeightConfig::full());
        assert_eq!(ds.pairs.len(), 10);
        ds.samples.clear();
        let (head, stats) =
            LinearHead::fit(&entries, &ds, 11, None, &LinearTrainParams::default()).unwrap();
        assert!(stats.converged);
        assert!(head.weights[0] > 0.0);
        assert!(head.weights[1..].iter().all(|&x| x == 0.0));
        assert_eq!(head.bias, 0.0);
        for scene in entries.as_chunks::<2>().0 {
            assert!(
                head.score(&scene[0].embedding).unwrap() > head.score(&scene[1].embedding).unwrap()
            );
        }
    }

    #[test]
    fn mixed_objective_gradient_matches_central_differences() {
        let objective = Objective {
            samples: vec![(vec![0.6, -0.8], 0.85, 0.6), (vec![0.0, 1.0], 0.02, 0.4)],
            pairs: vec![(vec![0.1, 0.3], 0.5)],
            prior: vec![0.25, -0.7],
            lambda: 0.01,
            bias_lambda: 0.003,
        };
        let theta = [0.4, -1.2, 0.75];
        let (_, gradient) = objective.evaluate(&theta);
        for (i, analytic) in gradient.iter().enumerate() {
            let mut plus = theta;
            let mut minus = theta;
            plus[i] += 1e-5;
            minus[i] -= 1e-5;
            let numerical = (objective.evaluate(&plus).0 - objective.evaluate(&minus).0) / 2e-5;
            assert!((numerical - analytic).abs() < 1e-9);
        }
    }

    #[test]
    fn enough_burst_pairs_promote_single_keep_to_linear() {
        let entries: Vec<_> = (0..6)
            .map(|i| {
                let mut e = entry(i, i == 0, vec![5.0, i as f32]);
                e.burst_group = Some("burst".into());
                e
            })
            .collect();
        let cfg = TrainConfig::default();
        let sparse = TasteModel::train(&entries[..5], backbone(), 0, None, &cfg).unwrap();
        assert_eq!(sparse.stage, HeadStage::Centroid);
        let promoted = TasteModel::train(&entries, backbone(), 0, None, &cfg).unwrap();
        assert_eq!(
            (promoted.stats.pos_count, promoted.stats.pair_count),
            (1, 5)
        );
        assert_eq!(promoted.stage, HeadStage::Linear);
    }

    #[test]
    fn conflicting_genres_route_at_threshold_and_fall_back() {
        let entries: Vec<_> = (0..40)
            .map(|i| {
                let portrait = i < 20;
                let positive = i % 2 == 0;
                let mut e = entry(
                    i,
                    positive,
                    vec![if portrait == positive { 1. } else { -1. }, 0.],
                );
                e.genre_portrait = Some(if portrait { 0.5 } else { 0.49 });
                e
            })
            .collect();
        let train = |n| {
            TasteModel::train(&entries[..n], backbone(), 0, None, &TrainConfig::default()).unwrap()
        };
        let both = train(40);
        assert!(both.stats.has_portrait_head && both.stats.has_non_portrait_head);
        for (g, sign) in [(0.5, 1.), (0.49, -1.)] {
            assert!(both.score(&[sign, 0.], Some(g)).unwrap() > 0.7);
            assert!(both.score(&[-sign, 0.], Some(g)).unwrap() < 0.3);
        }
        let sparse = train(25);
        assert!(sparse.stats.has_portrait_head && !sparse.stats.has_non_portrait_head);
        assert_eq!(sparse.stats.non_portrait_entries, 5);
        for g in [Some(0.0), None, Some(f32::NAN)] {
            assert_eq!(sparse.score(&[1., 0.], g), sparse.global.score(&[1., 0.]));
        }
    }

    #[test]
    fn persistence_rejects_stale_or_malformed_heads() {
        let model = TasteModel::train(&[], backbone(), 7, Some(&prior(2)), &TrainConfig::default())
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/head.json");
        model.save(&path).unwrap();
        assert_eq!(TasteModel::load(&path, &backbone()).unwrap(), model);
        assert!(TasteModel::load(&path, &BackboneId::ClipRn50)
            .unwrap_err()
            .contains("backbone mismatch"));
        assert_eq!(model.score(&[1.], None), None);
        assert_eq!(model.score(&[f32::NAN, 0.], None), None);
        let mut broken = model.clone();
        broken.dim = 3;
        broken.save(&path).unwrap();
        assert!(TasteModel::load(&path, &backbone()).is_err());
        broken = model;
        broken.format_version = 999;
        broken.save(&path).unwrap();
        assert!(TasteModel::load(&path, &backbone())
            .unwrap_err()
            .contains("version"));
    }

    #[test]
    fn training_filters_backbones_and_checks_forced_stages() {
        let mut entries = [entry(0, true, vec![1., 0.]), entry(1, false, vec![])];
        entries[1].backbone = BackboneId::ClipRn50;
        let mut cfg = TrainConfig {
            force_stage: Some(HeadStage::Linear),
            ..TrainConfig::default()
        };
        let model = TasteModel::train(&entries, backbone(), 0, None, &cfg).unwrap();
        assert_eq!(model.stats.total_entries, 1);
        assert_eq!(model.stage, HeadStage::Linear);
        cfg.force_stage = Some(HeadStage::ColdStart);
        assert!(TasteModel::train(&entries, backbone(), 0, None, &cfg).is_err());
        entries[1].backbone = backbone();
        assert!(TasteModel::train(&entries, backbone(), 0, Some(&prior(2)), &cfg).is_err());
        entries[1].embedding = vec![1.];
        assert!(TasteModel::train(&entries, backbone(), 0, Some(&prior(2)), &cfg).is_err());
        cfg.force_stage = Some(HeadStage::Linear);
        assert!(TasteModel::train(&[], backbone(), 0, Some(&prior(2)), &cfg).is_err());
    }
}
