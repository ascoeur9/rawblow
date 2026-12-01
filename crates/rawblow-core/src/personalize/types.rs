//! AI 컬링 개인화(취향 학습) 공용 도메인 타입·벡터 수학·콜드스타트 프라이어.
//!
//! 설계 기준: `docs/plan-ai-culling-personalization.md`.
//! 이 모듈은 순수 Rust(`std` + `serde`)만 사용하며 `ai`(ort) 피처 없이도 완전히 동작한다.

use crate::config::ClipIqaBackbone;
use crate::model::Label;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// 콜드스타트 프라이어 JSON 포맷 버전.
pub const COLDSTART_FORMAT_VERSION: u32 = 1;

/// 임베딩 추출에 사용한 CLIP 백본 식별자.
///
/// 백본이 바뀌면 임베딩 차원과 의미 공간이 달라지므로, 캐시·영구 라벨 창고·학습된 헤드는
/// 모두 `BackboneId`를 키로 분리해 섞임을 막는다.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum BackboneId {
    #[serde(rename = "clip_rn50")]
    ClipRn50,
    #[default]
    #[serde(rename = "clip_vit_b32")]
    ClipViTB32,
    #[serde(rename = "clip_vit_l14")]
    ClipViTL14,
    /// 테스트·향후 커스텀 백본용.
    #[serde(rename = "custom")]
    Custom(String),
}

impl BackboneId {
    /// 파일명·캐시 키·직렬화에 쓰는 안정적인 식별 문자열.
    pub fn id_str(&self) -> &str {
        match self {
            BackboneId::ClipRn50 => "clip-rn50-openai",
            BackboneId::ClipViTB32 => "clip-vit-b-32-openai",
            BackboneId::ClipViTL14 => "clip-vit-l-14-openai",
            BackboneId::Custom(s) => s.as_str(),
        }
    }

    /// 알려진 OpenAI CLIP 백본의 기대 임베딩 차원. 커스텀 백본은 `None`.
    pub fn expected_dim(&self) -> Option<usize> {
        match self {
            BackboneId::ClipRn50 => Some(1024),
            BackboneId::ClipViTB32 => Some(512),
            BackboneId::ClipViTL14 => Some(768),
            BackboneId::Custom(_) => None,
        }
    }

    /// 기본 int8 ONNX 임베딩 모델 파일명(`scripts/export_clip_embed.py` 출력과 일치).
    pub fn embed_onnx_filename(&self) -> Option<&'static str> {
        match self {
            BackboneId::ClipRn50 => Some("clip-embed-RN50.int8.onnx"),
            BackboneId::ClipViTB32 => Some("clip-embed-ViT-B-32.int8.onnx"),
            BackboneId::ClipViTL14 => Some("clip-embed-ViT-L-14.int8.onnx"),
            BackboneId::Custom(_) => None,
        }
    }

    /// 동반 콜드스타트 메타데이터 JSON 파일명.
    pub fn coldstart_filename(&self) -> Option<&'static str> {
        match self {
            BackboneId::ClipRn50 => Some("clip-embed-RN50.coldstart.json"),
            BackboneId::ClipViTB32 => Some("clip-embed-ViT-B-32.coldstart.json"),
            BackboneId::ClipViTL14 => Some("clip-embed-ViT-L-14.coldstart.json"),
            BackboneId::Custom(_) => None,
        }
    }
}

impl From<ClipIqaBackbone> for BackboneId {
    fn from(value: ClipIqaBackbone) -> Self {
        match value {
            ClipIqaBackbone::RN50 => BackboneId::ClipRn50,
            ClipIqaBackbone::ViTB32 => BackboneId::ClipViTB32,
            ClipIqaBackbone::ViTL14 => BackboneId::ClipViTL14,
        }
    }
}

/// 학습 신호의 극성(긍정 / 부정 / 중립).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignalPolarity {
    Positive,
    Negative,
    Neutral,
}

/// 사용자 행동 사다리 기반 학습 신호 종류(설계 §4-①-A).
///
/// 방향(긍정/부정)과 세기(신뢰도 가중 및 소프트 라벨)를 분리한다.
/// "아무 행동 없음"은 결측이므로 이 enum에 넣지 않는다 — 컬링을 끝까지 마친 폴더의
/// 미선택만 `FolderCompletedUnpicked`로 약한 부정 신호를 만든다.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignalKind {
    /// 내보내기·납품 완료(최강 긍정, downstream-confirmed).
    Exported,
    /// 보정·리터칭 진행(최강 긍정).
    Edited,
    /// 별점 5점.
    Star5,
    /// 선택(Pick) 라벨.
    Pick,
    /// 별점 4점.
    Star4,
    /// 별점 3점(약 긍정).
    Star3,
    /// 보류(Hold) — 긍/부정 미확정(기본적으로 학습에서 제외).
    Hold,
    /// 컬링 완료로 표시된 폴더에서 선택되지 않은 사진(약 부정).
    FolderCompletedUnpicked,
    /// 별점 2점(약 부정).
    Star2,
    /// 별점 1점(중 부정).
    Star1,
    /// 제외(Reject) 라벨.
    Reject,
    /// 명시적 삭제(최강 부정).
    Deleted,
}

impl SignalKind {
    /// 이 신호가 긍정·부정·중립 중 어디에 속하는지.
    pub fn polarity(self) -> SignalPolarity {
        match self {
            SignalKind::Exported
            | SignalKind::Edited
            | SignalKind::Star5
            | SignalKind::Pick
            | SignalKind::Star4
            | SignalKind::Star3 => SignalPolarity::Positive,
            SignalKind::Hold => SignalPolarity::Neutral,
            SignalKind::FolderCompletedUnpicked
            | SignalKind::Star2
            | SignalKind::Star1
            | SignalKind::Reject
            | SignalKind::Deleted => SignalPolarity::Negative,
        }
    }

    /// 기본 소프트 라벨 목표 확률(0..1). 설계 §4-①-A 기준.
    pub fn default_soft_target(self) -> f64 {
        match self {
            SignalKind::Exported => 0.95,
            SignalKind::Edited => 0.92,
            SignalKind::Star5 => 0.90,
            SignalKind::Pick => 0.85,
            SignalKind::Star4 => 0.80,
            SignalKind::Star3 => 0.70,
            SignalKind::Hold => 0.50,
            SignalKind::FolderCompletedUnpicked => 0.30,
            SignalKind::Star2 => 0.25,
            SignalKind::Star1 => 0.15,
            SignalKind::Reject => 0.10,
            SignalKind::Deleted => 0.02,
        }
    }

    /// 기본 신호 세기 가중치(거친 3/2/1 사다리). `Hold`는 0.0.
    pub fn default_strength(self) -> f64 {
        match self {
            SignalKind::Exported | SignalKind::Edited | SignalKind::Star5 | SignalKind::Deleted => {
                3.0
            }
            SignalKind::Pick | SignalKind::Star4 | SignalKind::Reject | SignalKind::Star1 => 2.0,
            SignalKind::Star3 | SignalKind::FolderCompletedUnpicked | SignalKind::Star2 => 1.0,
            SignalKind::Hold => 0.0,
        }
    }

    /// 하드 라벨(1.0 / 0.0). 중립은 `None`.
    pub fn hard_target(self) -> Option<f64> {
        match self.polarity() {
            SignalPolarity::Positive => Some(1.0),
            SignalPolarity::Negative => Some(0.0),
            SignalPolarity::Neutral => None,
        }
    }

    /// 현재 항목 상태(`Label`, `stars`, 내보내기 여부, 폴더 컬링 완료 여부)를 학습 신호로 변환한다.
    ///
    /// 핵심 규칙: **미완료 폴더의 무행동(`Unrated`, `stars == 0`)은 결측(`None`)**이며
    /// negative로 취급하지 않는다. `Hold` 역시 모호하므로 `None`을 반환한다.
    pub fn from_entry_state(
        label: Label,
        stars: u8,
        exported: bool,
        folder_completed: bool,
    ) -> Option<Self> {
        if exported {
            return Some(SignalKind::Exported);
        }
        if label == Label::Reject {
            return Some(SignalKind::Reject);
        }
        match stars {
            5 => return Some(SignalKind::Star5),
            4 => return Some(SignalKind::Star4),
            _ => {}
        }
        if label == Label::Pick {
            return Some(SignalKind::Pick);
        }
        match stars {
            3 => return Some(SignalKind::Star3),
            2 => return Some(SignalKind::Star2),
            1 => return Some(SignalKind::Star1),
            _ => {}
        }
        if label == Label::Hold {
            return None;
        }
        if folder_completed {
            Some(SignalKind::FolderCompletedUnpicked)
        } else {
            None
        }
    }
}

/// 신호별 소프트 라벨과 가중 세기 배율 설정.
/// 기본값은 [`SignalKind::default_soft_target`] / [`SignalKind::default_strength`]와 같다.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SignalProfile {
    pub exported_target: f64,
    pub edited_target: f64,
    pub star5_target: f64,
    pub pick_target: f64,
    pub star4_target: f64,
    pub star3_target: f64,
    pub folder_unpicked_target: f64,
    pub star2_target: f64,
    pub star1_target: f64,
    pub reject_target: f64,
    pub deleted_target: f64,

    pub strong_weight: f64,
    pub medium_weight: f64,
    pub weak_weight: f64,
}

impl Default for SignalProfile {
    fn default() -> Self {
        Self {
            exported_target: SignalKind::Exported.default_soft_target(),
            edited_target: SignalKind::Edited.default_soft_target(),
            star5_target: SignalKind::Star5.default_soft_target(),
            pick_target: SignalKind::Pick.default_soft_target(),
            star4_target: SignalKind::Star4.default_soft_target(),
            star3_target: SignalKind::Star3.default_soft_target(),
            folder_unpicked_target: SignalKind::FolderCompletedUnpicked.default_soft_target(),
            star2_target: SignalKind::Star2.default_soft_target(),
            star1_target: SignalKind::Star1.default_soft_target(),
            reject_target: SignalKind::Reject.default_soft_target(),
            deleted_target: SignalKind::Deleted.default_soft_target(),
            strong_weight: 3.0,
            medium_weight: 2.0,
            weak_weight: 1.0,
        }
    }
}

impl SignalProfile {
    /// 해당 신호의 소프트 목표 확률(0..1). `Hold`는 `None`.
    pub fn soft_target(&self, kind: SignalKind) -> Option<f64> {
        let v = match kind {
            SignalKind::Exported => self.exported_target,
            SignalKind::Edited => self.edited_target,
            SignalKind::Star5 => self.star5_target,
            SignalKind::Pick => self.pick_target,
            SignalKind::Star4 => self.star4_target,
            SignalKind::Star3 => self.star3_target,
            SignalKind::Hold => return None,
            SignalKind::FolderCompletedUnpicked => self.folder_unpicked_target,
            SignalKind::Star2 => self.star2_target,
            SignalKind::Star1 => self.star1_target,
            SignalKind::Reject => self.reject_target,
            SignalKind::Deleted => self.deleted_target,
        };
        if v.is_finite() {
            Some(v.clamp(0.0, 1.0))
        } else {
            None
        }
    }

    /// 해당 신호의 세기 가중치.
    pub fn strength(&self, kind: SignalKind) -> f64 {
        let raw = match kind {
            SignalKind::Exported | SignalKind::Edited | SignalKind::Star5 | SignalKind::Deleted => {
                self.strong_weight
            }
            SignalKind::Pick | SignalKind::Star4 | SignalKind::Reject | SignalKind::Star1 => {
                self.medium_weight
            }
            SignalKind::Star3 | SignalKind::FolderCompletedUnpicked | SignalKind::Star2 => {
                self.weak_weight
            }
            SignalKind::Hold => 0.0,
        };
        if raw.is_finite() && raw >= 0.0 {
            raw
        } else {
            0.0
        }
    }
}

/// 영구 라벨 창고에 보관되는 학습 예제 1건(설계 §2).
///
/// 원본 파일이 닫히거나 이동되어도 임베딩과 메타만으로 전체 재학습이 가능하도록
/// 자족적으로 저장한다. `labeled_at_secs`는 EXIF 촬영시각(`shot_time`)과 분리된
/// **셀렉(라벨링) 시각**이다.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VaultEntry {
    /// 사진 고유 식별자(같은 백본 내 중복 업서트 키).
    pub photo_key: String,
    /// 이 임베딩을 만든 CLIP 백본.
    pub backbone: BackboneId,
    /// L2 정규화된 이미지 임베딩 벡터(512d/768d/1024d 등).
    pub embedding: Vec<f32>,
    /// 사용자 행동 신호.
    pub signal: SignalKind,
    /// 사용자가 이 라벨/행동을 기록한 시각(Unix epoch seconds). 시간 감쇠 기준.
    pub labeled_at_secs: i64,
    /// 속한 폴더/세션 식별자(폴더 단위 완료 처리 및 홀드아웃 분할에 사용).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_id: Option<String>,
    /// EXIF 촬영 시각(Unix epoch seconds). 연사 묶기(`group_bursts`)에 사용.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shot_time: Option<i64>,
    /// 시각적 근접중복 해시(`cull_ext::dhash`). 근접중복 묶기(`cluster_near_dups`)에 사용.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dhash: Option<u64>,
    /// 사전 계산된 연사/그룹 ID(선택). 지정되면 `shot_time`/`dhash`와 함께 하드네거티브 쌍에 활용.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub burst_group: Option<String>,
    /// 인물↔풍경 확률(0..1, `AXIS_GENRE_PORTRAIT`). 장르별 헤드 분리에 사용.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub genre_portrait: Option<f32>,
}

impl VaultEntry {
    /// 항목 유효성 검사(키·차원·유한성·영벡터 금지).
    pub fn validate(&self) -> Result<(), String> {
        if self.photo_key.trim().is_empty() {
            return Err("photo_key must not be empty".into());
        }
        if self.embedding.is_empty() {
            return Err("embedding must not be empty".into());
        }
        if let Some(expected) = self.backbone.expected_dim() {
            if self.embedding.len() != expected {
                return Err(format!(
                    "embedding dim {} does not match backbone {} (expected {})",
                    self.embedding.len(),
                    self.backbone.id_str(),
                    expected
                ));
            }
        }
        if !self.embedding.iter().all(|v| v.is_finite()) {
            return Err("embedding contains non-finite values".into());
        }
        if l2_norm(&self.embedding) < 1e-12 {
            return Err("embedding norm is zero".into());
        }
        if let Some(gp) = self.genre_portrait {
            if !gp.is_finite() {
                return Err("genre_portrait must be finite".into());
            }
        }
        Ok(())
    }

    /// 임베딩을 L2 정규화하고 `genre_portrait`를 `0..=1`로 정리한 사본을 반환한다.
    pub fn normalized(&self) -> Result<Self, String> {
        self.validate()?;
        let mut out = self.clone();
        out.embedding = l2_normalize(&self.embedding)
            .ok_or_else(|| "failed to L2-normalize embedding".to_string())?;
        if let Some(gp) = out.genre_portrait {
            out.genre_portrait = Some(gp.clamp(0.0, 1.0));
        }
        Ok(out)
    }
}

/// 제로샷 의미 축 하나(예: `genre_portrait`, `sharp`, `compose`)의 텍스트 임베딩 쌍.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AxisTextPair {
    pub name: String,
    pub positive_prompt: String,
    pub negative_prompt: String,
    pub positive_emb: Vec<f32>,
    pub negative_emb: Vec<f32>,
}

/// 콜드스타트 프라이어(`scripts/export_clip_embed.py`가 생성하는 `.coldstart.json`).
///
/// CLIP-IQA의 `softmax(logit_scale * [f·t_good, f·t_bad])[0]`은
/// `sigmoid(logit_scale * f·(t_good - t_bad))`와 수학적으로 정확히 같다.
/// 따라서 `w0 = logit_scale * (t_good - t_bad), b0 = 0`을 선형 헤드의 초기값·L2 중심으로
/// 쓰면 라벨 0개일 때 기존 제로샷 CLIP-IQA와 동일하게 동작하고, 라벨이 쌓일수록
/// 개인 취향 방향으로 자연스럽게 휜다.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ColdStartPrior {
    pub format_version: u32,
    pub backbone: BackboneId,
    pub dim: usize,
    pub logit_scale: f32,
    pub good_prompt: String,
    pub bad_prompt: String,
    pub good_text_emb: Vec<f32>,
    pub bad_text_emb: Vec<f32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub axes: Vec<AxisTextPair>,
}

impl ColdStartPrior {
    /// Good/Bad 텍스트 임베딩으로부터 프라이어를 생성한다(입력 벡터는 L2 정규화).
    pub fn from_good_bad(
        backbone: BackboneId,
        good_text_emb: Vec<f32>,
        bad_text_emb: Vec<f32>,
        logit_scale: f32,
    ) -> Result<Self, String> {
        if good_text_emb.is_empty() || good_text_emb.len() != bad_text_emb.len() {
            return Err("good/bad text embeddings must be non-empty and equal length".into());
        }
        if !logit_scale.is_finite() || logit_scale <= 0.0 {
            return Err("logit_scale must be positive and finite".into());
        }
        if let Some(expected) = backbone.expected_dim() {
            if good_text_emb.len() != expected {
                return Err(format!(
                    "cold-start dim {} does not match backbone {} (expected {})",
                    good_text_emb.len(),
                    backbone.id_str(),
                    expected
                ));
            }
        }
        let good = l2_normalize(&good_text_emb).ok_or("invalid good_text_emb")?;
        let bad = l2_normalize(&bad_text_emb).ok_or("invalid bad_text_emb")?;
        let dim = good.len();
        Ok(Self {
            format_version: COLDSTART_FORMAT_VERSION,
            backbone,
            dim,
            logit_scale,
            good_prompt: "Good photo.".into(),
            bad_prompt: "Bad photo.".into(),
            good_text_emb: good,
            bad_text_emb: bad,
            axes: Vec::new(),
        })
    }

    /// 구조 유효성 검사.
    pub fn validate(&self) -> Result<(), String> {
        if self.dim == 0
            || self.good_text_emb.len() != self.dim
            || self.bad_text_emb.len() != self.dim
        {
            return Err("cold-start embedding dimensions are inconsistent".into());
        }
        if let Some(expected) = self.backbone.expected_dim() {
            if self.dim != expected {
                return Err(format!(
                    "cold-start dim {} does not match backbone {} (expected {})",
                    self.dim,
                    self.backbone.id_str(),
                    expected
                ));
            }
        }
        if !self.logit_scale.is_finite() || self.logit_scale <= 0.0 {
            return Err("cold-start logit_scale must be positive and finite".into());
        }
        if !self.good_text_emb.iter().all(|v| v.is_finite())
            || !self.bad_text_emb.iter().all(|v| v.is_finite())
        {
            return Err("cold-start embeddings contain non-finite values".into());
        }
        for ax in &self.axes {
            if ax.positive_emb.len() != self.dim || ax.negative_emb.len() != self.dim {
                return Err(format!("axis '{}' dim mismatch", ax.name));
            }
            if !ax.positive_emb.iter().all(|v| v.is_finite())
                || !ax.negative_emb.iter().all(|v| v.is_finite())
            {
                return Err(format!("axis '{}' contains non-finite values", ax.name));
            }
        }
        Ok(())
    }

    /// 선형 헤드 초기 가중치 `w0 = logit_scale * (t_good - t_bad)`.
    pub fn initial_weights(&self) -> Vec<f32> {
        let s = self.logit_scale as f64;
        self.good_text_emb
            .iter()
            .zip(&self.bad_text_emb)
            .map(|(&g, &b)| (s * (g as f64 - b as f64)) as f32)
            .collect()
    }

    /// 이미지 임베딩에 대한 제로샷 `P(good)`(0..1).
    pub fn zero_shot_score(&self, img_emb: &[f32]) -> Option<f32> {
        if img_emb.len() != self.dim {
            return None;
        }
        let f = l2_normalize(img_emb)?;
        let logit = (self.logit_scale as f64)
            * (dot_f64(&f, &self.good_text_emb) - dot_f64(&f, &self.bad_text_emb));
        Some(sigmoid_f64(logit) as f32)
    }

    /// 동봉된 의미 축(`axes`, 예: `"genre_portrait"`, `"sharp"`)의 제로샷 `P(positive)`(0..1).
    pub fn score_axis(&self, img_emb: &[f32], axis_name: &str) -> Option<f32> {
        if img_emb.len() != self.dim {
            return None;
        }
        let ax = self.axes.iter().find(|a| a.name == axis_name)?;
        if ax.positive_emb.len() != self.dim || ax.negative_emb.len() != self.dim {
            return None;
        }
        let f = l2_normalize(img_emb)?;
        let logit = (self.logit_scale as f64)
            * (dot_f64(&f, &ax.positive_emb) - dot_f64(&f, &ax.negative_emb));
        Some(sigmoid_f64(logit) as f32)
    }

    /// JSON 파일에서 로드하고 유효성을 검증한다.
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("read coldstart {}: {e}", path.display()))?;
        let prior: Self = serde_json::from_str(&text)
            .map_err(|e| format!("parse coldstart {}: {e}", path.display()))?;
        prior.validate()?;
        Ok(prior)
    }

    /// JSON 파일로 원자적으로 저장한다.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        crate::fsio::write_atomic(path, json.as_bytes())
    }
}

// ───────────────────────── 공용 벡터 수학 · 경로 헬퍼 ─────────────────────────

/// L2 노름(`f64` 누산). 비유한 값이 있으면 `NaN`을 반환.
pub fn l2_norm(v: &[f32]) -> f64 {
    let mut sum = 0.0f64;
    for &x in v {
        let xf = x as f64;
        sum += xf * xf;
    }
    sum.sqrt()
}

/// L2 정규화된 사본을 반환한다. 빈 벡터·비유한 값·영벡터(`norm < 1e-12`)면 `None`.
pub fn l2_normalize(v: &[f32]) -> Option<Vec<f32>> {
    if v.is_empty() || !v.iter().all(|x| x.is_finite()) {
        return None;
    }
    let norm = l2_norm(v);
    if !norm.is_finite() || norm < 1e-12 {
        return None;
    }
    let inv = 1.0 / norm;
    Some(v.iter().map(|&x| (x as f64 * inv) as f32).collect())
}

/// 제자리 L2 정규화. 실패(빈 벡터·비유한·영벡터)면 `false`이고 버퍼를 건드리지 않는다.
pub fn l2_normalize_in_place(v: &mut [f32]) -> bool {
    if v.is_empty() || !v.iter().all(|x| x.is_finite()) {
        return false;
    }
    let norm = l2_norm(v);
    if !norm.is_finite() || norm < 1e-12 {
        return false;
    }
    let inv = 1.0 / norm;
    for x in v.iter_mut() {
        *x = (*x as f64 * inv) as f32;
    }
    true
}

/// `f64` 정밀도 내적. 길이가 다르면 짧은 쪽까지만 합산한다.
#[inline]
pub fn dot_f64(a: &[f32], b: &[f32]) -> f64 {
    a.iter()
        .zip(b)
        .map(|(&x, &y)| (x as f64) * (y as f64))
        .sum()
}

/// 코사인 유사도(`-1.0..=1.0`). 차원 불일치·빈 벡터·비유한·영벡터면 `None`.
pub fn cosine_similarity(a: &[f32], b: &[f32]) -> Option<f64> {
    if a.is_empty() || a.len() != b.len() {
        return None;
    }
    if !a.iter().all(|x| x.is_finite()) || !b.iter().all(|x| x.is_finite()) {
        return None;
    }
    let na = l2_norm(a);
    let nb = l2_norm(b);
    if !na.is_finite() || !nb.is_finite() || na < 1e-12 || nb < 1e-12 {
        return None;
    }
    Some((dot_f64(a, b) / (na * nb)).clamp(-1.0, 1.0))
}

/// 수치 안정 시그모이드 `1 / (1 + exp(-z))`.
#[inline]
pub fn sigmoid_f64(z: f64) -> f64 {
    if !z.is_finite() {
        return if z.is_sign_positive() { 1.0 } else { 0.0 };
    }
    if z >= 0.0 {
        let ez = (-z).exp();
        1.0 / (1.0 + ez)
    } else {
        let ez = z.exp();
        ez / (1.0 + ez)
    }
}

/// 수치 안정 softplus `ln(1 + exp(z))`.
#[inline]
pub fn softplus_f64(z: f64) -> f64 {
    if z > 0.0 {
        z + (-z).exp().ln_1p()
    } else {
        z.exp().ln_1p()
    }
}

/// FNV-1a 64비트 해시 누산(`cache.rs`와 동일 알고리즘 — 툴체인 독립).
fn fnv1a(h: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *h ^= b as u64;
        *h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
}

/// 파일 신원(경로 + 크기 + 수정시각)으로부터 안정적인 16진수 `photo_key`를 만든다.
/// 메타데이터를 읽을 수 없으면 `None`.
pub fn photo_key_for_path(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    let len = meta.len();
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let norm = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    fnv1a(&mut h, b"rb-photo-v1:");
    fnv1a(&mut h, norm.to_string_lossy().as_bytes());
    fnv1a(&mut h, &len.to_le_bytes());
    fnv1a(&mut h, &mtime.to_le_bytes());
    Some(format!("{h:016x}"))
}

/// 영구 라벨 창고·학습된 취향 헤드의 기본 디렉토리(`config_dir()/personalize`).
/// 사용자 취향 데이터는 OS 캐시 정리에 휘말리면 안 되므로 설정 디렉토리에 보관한다.
pub fn personalize_dir() -> PathBuf {
    crate::config::config_dir().join("personalize")
}

/// 재생성 가능한 임베딩 디스크 캐시의 기본 디렉토리(`cache_dir()/embed-cache`).
pub fn embed_cache_dir() -> PathBuf {
    crate::config::cache_dir().join("embed-cache")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_action_in_incomplete_folder_is_missing_not_negative() {
        assert_eq!(
            SignalKind::from_entry_state(Label::Unrated, 0, false, false),
            None
        );
        assert_eq!(
            SignalKind::from_entry_state(Label::Hold, 0, false, true),
            None
        );
        assert_eq!(
            SignalKind::from_entry_state(Label::Unrated, 0, false, true),
            Some(SignalKind::FolderCompletedUnpicked)
        );
        assert_eq!(
            SignalKind::from_entry_state(Label::Pick, 0, false, false),
            Some(SignalKind::Pick)
        );
        assert_eq!(
            SignalKind::from_entry_state(Label::Unrated, 5, false, false),
            Some(SignalKind::Star5)
        );
        assert_eq!(
            SignalKind::from_entry_state(Label::Pick, 5, true, false),
            Some(SignalKind::Exported)
        );
        assert_eq!(
            SignalKind::from_entry_state(Label::Reject, 5, false, false),
            Some(SignalKind::Reject)
        );
    }

    #[test]
    fn cold_start_matches_clip_iqa_softmax_identity() {
        // softmax(scale * [f·t_good, f·t_bad])[0] == sigmoid(scale * f·(t_good - t_bad))
        let prior = ColdStartPrior::from_good_bad(
            BackboneId::Custom("test-3d".into()),
            vec![1.0, 0.0, 0.0],
            vec![0.0, 1.0, 0.0],
            10.0,
        )
        .unwrap();
        let img = l2_normalize(&[0.8, 0.2, 0.5]).unwrap();
        let lg = 10.0 * dot_f64(&img, &prior.good_text_emb);
        let lb = 10.0 * dot_f64(&img, &prior.bad_text_emb);
        let m = lg.max(lb);
        let softmax_good = (lg - m).exp() / ((lg - m).exp() + (lb - m).exp());
        let got = prior.zero_shot_score(&img).unwrap() as f64;
        assert!((got - softmax_good).abs() < 1e-6, "got={got} softmax={softmax_good}");
        // w0 내적과도 일치해야 한다.
        let w0 = prior.initial_weights();
        let linear = sigmoid_f64(dot_f64(&w0, &img));
        assert!((linear - softmax_good).abs() < 1e-6);
    }

    #[test]
    fn vector_math_handles_edge_cases_safely() {
        assert_eq!(l2_normalize(&[]), None);
        assert_eq!(l2_normalize(&[0.0, 0.0]), None);
        assert_eq!(l2_normalize(&[1.0, f32::NAN]), None);
        let n = l2_normalize(&[3.0, 4.0]).unwrap();
        assert!((n[0] - 0.6).abs() < 1e-6);
        assert!((n[1] - 0.8).abs() < 1e-6);
        assert!((cosine_similarity(&[3.0, 4.0], &[6.0, 8.0]).unwrap() - 1.0).abs() < 1e-9);
        assert!((cosine_similarity(&[1.0, 0.0], &[-1.0, 0.0]).unwrap() + 1.0).abs() < 1e-9);
        assert_eq!(cosine_similarity(&[1.0], &[1.0, 2.0]), None);
        assert!((sigmoid_f64(1000.0) - 1.0).abs() < 1e-12);
        assert!(sigmoid_f64(-1000.0).abs() < 1e-12);
        assert!((softplus_f64(500.0) - 500.0).abs() < 1e-9);
        assert!(softplus_f64(-500.0).abs() < 1e-12);
    }

    #[test]
    fn backbone_conversion_and_dims() {
        assert_eq!(BackboneId::from(ClipIqaBackbone::ViTB32), BackboneId::ClipViTB32);
        assert_eq!(BackboneId::ClipViTB32.expected_dim(), Some(512));
        assert_eq!(BackboneId::ClipViTL14.expected_dim(), Some(768));
        assert_eq!(BackboneId::ClipRn50.expected_dim(), Some(1024));
        assert_eq!(BackboneId::Custom("x".into()).expected_dim(), None);
        assert_eq!(serde_json::to_string(&BackboneId::ClipRn50).unwrap(), "\"clip_rn50\"");
        assert_eq!(serde_json::to_string(&BackboneId::ClipViTB32).unwrap(), "\"clip_vit_b32\"");
        assert_eq!(serde_json::to_string(&BackboneId::ClipViTL14).unwrap(), "\"clip_vit_l14\"");
    }
}
