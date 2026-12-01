//! AI 컬링 개인화(취향 학습) 코어 엔진.
//!
//! 설계 기준: `docs/plan-ai-culling-personalization.md`.
//! - `types`: 백본 식별자, 행동 사다리 신호, 영구 창고 항목, 콜드스타트 프라이어, 벡터 수학
//! - `vault`: 영구 라벨 창고(append-friendly JSONL + 압축) 및 임베딩 디스크 캐시
//! - `weights`: 통합 예제 가중치(시간감쇠·신호세기 A·하드네거티브 C-1·중복 다운가중 D·클래스 보정·쌍 차이 C-2)
//! - `model`: 1단계 Centroid + 2단계 L2 정규화 로지스틱 선형 헤드(콜드스타트·장르 분리)
//! - `fusion`: 하드 기술 게이트 + `α·취향 + β·기술품질` 융합 + 연사/근접중복·Top-N 랭킹
//! - `embed`: 동결된 CLIP 임베딩 추출기(`#[cfg(feature = "ai")]`) 및 전처리
//! - `eval`: 최근 셀렉 홀드아웃 평가(AUC-ROC·Precision/Recall@K·MRR) 및 7단계 어블레이션

pub mod embed;
pub mod eval;
pub mod fusion;
pub mod model;
pub mod types;
pub mod vault;
pub mod weights;

#[cfg(feature = "ai")]
pub use embed::EmbedModel;
pub use embed::{preprocess_clip_224, CLIP_INPUT_SIDE, CLIP_MEAN, CLIP_STD};
pub use eval::{
    evaluate_model, run_ablation, split_recent_holdout, AblationStep, EvalMetrics, HoldoutSplit,
};
pub use fusion::{
    evaluate_hard_gates, fuse_score, rank_and_cull, tech_quality_score, to_finalize_tuples,
    FusionConfig, GateFailReason, PersonalizedCandidate, PersonalizedOutcome,
};
pub use model::{
    CentroidHead, HeadStage, LinearHead, LinearTrainParams, OptStats, TasteHead, TasteModel,
    TrainConfig, TrainStats, MODEL_FORMAT_VERSION,
};
pub use types::{
    cosine_similarity, dot_f64, embed_cache_dir, l2_norm, l2_normalize, l2_normalize_in_place,
    personalize_dir, photo_key_for_path, sigmoid_f64, softplus_f64, AxisTextPair, BackboneId,
    ColdStartPrior, SignalKind, SignalPolarity, SignalProfile, VaultEntry,
    COLDSTART_FORMAT_VERSION,
};
pub use vault::{
    EmbeddingCache, FolderPhotoRef, LabelVault, VaultEvent, EMBED_CACHE_MAGIC, EMBED_CACHE_VERSION,
    VAULT_FORMAT_VERSION,
};
pub use weights::{
    prepare_dataset, PairwiseSample, PreparedDataset, WeightBreakdown, WeightConfig, WeightedSample,
};
