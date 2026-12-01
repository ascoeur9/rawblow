//! AI 컬링(#50~#53)(분해 7/8): 설정 다이얼로그·채점 파이프라인(start/pump/apply)·
//! 확인 모달·모델 다운로드·컬링 캐시·메타 수집. app.rs에서 순수 이동 — 동작 변경 없음.

use super::*;
use rawblow_core::personalize::{
    self, BackboneId, ColdStartPrior, EmbeddingCache, FolderPhotoRef, HeadStage, LabelVault, SignalKind,
    SignalPolarity, TasteModel, TrainConfig, VaultEntry,
};

pub(super) fn embed_model_path(backbone: &BackboneId) -> Option<PathBuf> {
    let filename = backbone.embed_onnx_filename()?;
    let models = config::config_dir().join("models");
    let int8 = models.join(filename);
    let fp32 = models.join(filename.replace(".int8.onnx", ".onnx"));
    Some(if !int8.is_file() && fp32.is_file() { fp32 } else { int8 })
}

pub(super) fn embed_model_existing_path(backbone: &BackboneId) -> Option<PathBuf> {
    embed_model_path(backbone).filter(|path| path.is_file())
}

pub(super) fn coldstart_prior_path(backbone: &BackboneId) -> Option<PathBuf> {
    Some(config::config_dir().join("models").join(backbone.coldstart_filename()?))
}

fn load_prior(backbone: &BackboneId) -> Option<ColdStartPrior> {
    ColdStartPrior::load(&coldstart_prior_path(backbone)?).ok().filter(|p| &p.backbone == backbone)
}

pub(super) struct TasteSummary {
    backbone: BackboneId,
    embed_model_ready: bool,
    has_coldstart: bool,
    vault_pos: usize,
    vault_neg: usize,
    stage: Option<HeadStage>,
    has_portrait_head: bool,
    has_non_portrait_head: bool,
    trained_at_secs: Option<i64>,
    folder_completed: bool,
    last_holdout_auc: Option<f64>,
}

#[derive(Clone)]
pub(super) struct LearningItemInput {
    path: PathBuf,
    label: Label,
    stars: u8,
    shot_time: Option<i64>,
}

pub(super) struct LearningPlanItem {
    path: PathBuf,
    signal: SignalKind,
    shot_time: Option<i64>,
}

pub(super) fn collect_learning_candidates(
    items: &[LearningItemInput],
    folder_completed: bool,
) -> (Vec<LearningPlanItem>, Vec<LearningItemInput>) {
    let mut explicit = Vec::new();
    let mut unpicked = Vec::new();
    for item in items {
        if let Some(signal) = SignalKind::from_entry_state(item.label, item.stars, false, false) {
            explicit.push(LearningPlanItem { path: item.path.clone(), signal, shot_time: item.shot_time });
        } else if folder_completed
            && item.stars == 0
            && SignalKind::from_entry_state(item.label, item.stars, false, true)
                == Some(SignalKind::FolderCompletedUnpicked)
        {
            unpicked.push(item.clone());
        }
    }
    (explicit, unpicked)
}

pub(super) struct TasteTrainOutcome {
    added_explicit: usize,
    added_unpicked: usize,
    skipped_decode: usize,
    stage: HeadStage,
    pos_count: usize,
    neg_count: usize,
    has_portrait_head: bool,
    has_non_portrait_head: bool,
    holdout_auc: Option<f64>,
    trained_at_secs: i64,
}

pub(super) fn train_and_persist_from_vault(
    vault: &mut LabelVault,
    vault_path: &Path,
    model_path: &Path,
    backbone: BackboneId,
    now_secs: i64,
    prior: Option<&ColdStartPrior>,
    train_cfg: &TrainConfig,
) -> Result<(TasteModel, Option<f64>), String> {
    if vault.needs_compaction() {
        vault.compact(vault_path).map_err(|e| e.to_string())?;
    }
    let entries = vault.entries_for_backbone(&backbone);
    let model = TasteModel::train(&entries, backbone.clone(), now_secs, prior, train_cfg)?;
    model.save(model_path).map_err(|e| e.to_string())?;
    let pos = model.stats.pos_count;
    let neg = model.stats.neg_count;
    let auc = if pos >= 10 && neg >= 10 {
        let split =
            personalize::split_recent_holdout(&entries, (pos / 4).clamp(1, 5), (neg / 4).clamp(1, 5), false);
        TasteModel::train(&split.train, backbone, now_secs, prior, train_cfg)
            .ok()
            .and_then(|tmp| personalize::evaluate_model(&tmp, &split.test, &[5]).auc_roc)
    } else {
        None
    };
    Ok((model, auc))
}

pub(super) struct TasteTrainJob {
    rx: crossbeam_channel::Receiver<TasteTrainMsg>,
    backbone: BackboneId,
    progress: Arc<AtomicUsize>,
    cancel: Arc<AtomicBool>,
    total: usize,
}

enum TasteTrainMsg {
    Done(Result<TasteTrainOutcome, String>),
    Canceled,
}

// Each worker opens its ONNX session only on its first embedding cache miss.
struct PhotoEmbeddings {
    cache: EmbeddingCache,
    backbone: BackboneId,
    #[cfg(feature = "ai")]
    path: Option<PathBuf>,
    #[cfg(feature = "ai")]
    model: std::cell::OnceCell<Result<personalize::EmbedModel, String>>,
}

impl PhotoEmbeddings {
    fn new(backbone: BackboneId) -> Self {
        Self {
            cache: EmbeddingCache::default_cache(),
            #[cfg(feature = "ai")]
            path: embed_model_existing_path(&backbone),
            #[cfg(feature = "ai")]
            model: Default::default(),
            backbone,
        }
    }

    #[cfg(feature = "ai")]
    fn extract(&self, key: &str, img: &rawblow_core::decode::DecodedImage) -> Result<Vec<f32>, String> {
        let model = self
            .model
            .get_or_init(|| {
                let path = self.path.as_deref().ok_or_else(|| "Missing embedding model".to_owned())?;
                personalize::EmbedModel::load_tuned(
                    path,
                    self.backbone.clone(),
                    rawblow_core::quality::Accel::Cpu,
                    Some(1),
                )
            })
            .as_ref()
            .map_err(Clone::clone)?;
        let embedding = model.embed(img)?;
        self.cache.store(&self.backbone, key, &embedding)?;
        Ok(embedding)
    }

    fn training_photo(
        &self,
        path: &Path,
        shot_time: Option<i64>,
        prior: Option<&ColdStartPrior>,
    ) -> Result<Option<FolderPhotoRef>, String> {
        let Some(key) = personalize::photo_key_for_path(path) else { return Ok(None) };
        let (embedding, dhash) = match self.cache.load(&self.backbone, &key) {
            Some(emb) => (emb, None),
            None => {
                #[cfg(not(feature = "ai"))]
                return Ok(None);
                #[cfg(feature = "ai")]
                {
                    let Ok(img) = rawblow_core::decode::decode_file(
                        path,
                        rawblow_core::decode::DecodeOptions { full_raw: false, max_edge: Some(320) },
                    ) else {
                        return Ok(None);
                    };
                    (self.extract(&key, &img)?, Some(rawblow_core::cull_ext::dhash(&img)))
                }
            }
        };
        let genre_portrait = prior.and_then(|p| p.score_axis(&embedding, "genre_portrait"));
        let shot_time = shot_time.or_else(|| {
            read_exif(path).and_then(|e| rawblow_core::cull_ext::PhotoMeta::from_exif(&e).datetime_secs)
        });
        Ok(Some(FolderPhotoRef {
            photo_key: key,
            embedding,
            shot_time,
            dhash,
            burst_group: None,
            genre_portrait,
        }))
    }
}

struct TasteTraining {
    backbone: BackboneId,
    config: TrainConfig,
    folder: Option<String>,
    completed: bool,
    explicit: Vec<LearningPlanItem>,
    unpicked: Vec<LearningItemInput>,
}

impl TasteTraining {
    fn run(self, progress: &AtomicUsize, cancel: &AtomicBool) -> Result<Option<TasteTrainOutcome>, String> {
        let vault_path = LabelVault::default_path();
        let mut vault = LabelVault::load(&vault_path)?;
        let model_path = TasteModel::default_path(&self.backbone);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|e| e.to_string())?
            .as_secs() as i64;
        let prior = load_prior(&self.backbone);
        let source = PhotoEmbeddings::new(self.backbone.clone());
        let mut entries = Vec::new();
        let mut refs = Vec::new();
        let mut skipped_decode = 0;
        let photos = self
            .explicit
            .into_iter()
            .map(|i| (i.path, i.shot_time, Some(i.signal)))
            .chain(self.unpicked.into_iter().map(|i| (i.path, i.shot_time, None)));
        for (path, time, signal) in photos {
            if cancel.load(Ordering::Relaxed) {
                return Ok(None);
            }
            if let Some(photo) = source.training_photo(&path, time, prior.as_ref())? {
                if let Some(signal) = signal {
                    let existing = vault.get(&self.backbone, &photo.photo_key);
                    entries.push(VaultEntry {
                        dhash: photo.dhash.or_else(|| existing.and_then(|e| e.dhash)),
                        labeled_at_secs: existing
                            .filter(|e| e.signal == signal)
                            .map_or(now, |e| e.labeled_at_secs),
                        photo_key: photo.photo_key,
                        backbone: self.backbone.clone(),
                        embedding: photo.embedding,
                        signal,
                        folder_id: self.folder.clone(),
                        shot_time: photo.shot_time,
                        burst_group: None,
                        genre_portrait: photo.genre_portrait,
                    });
                } else {
                    refs.push(photo);
                }
            } else {
                skipped_decode += 1;
            }
            progress.fetch_add(1, Ordering::Relaxed);
        }
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let added_explicit = entries.len();
        for entry in entries {
            vault.upsert_and_append(&vault_path, entry)?;
        }
        let added_unpicked = match self.folder.filter(|_| self.completed) {
            Some(id) => {
                vault.ingest_folder_completion_and_append(&vault_path, &id, &self.backbone, &refs, now)?
            }
            None => 0,
        };
        let (model, holdout_auc) = train_and_persist_from_vault(
            &mut vault,
            &vault_path,
            &model_path,
            self.backbone,
            now,
            prior.as_ref(),
            &self.config,
        )?;
        Ok(Some(TasteTrainOutcome {
            added_explicit,
            added_unpicked,
            skipped_decode,
            stage: model.stage,
            pos_count: model.stats.pos_count,
            neg_count: model.stats.neg_count,
            has_portrait_head: model.portrait_head.is_some(),
            has_non_portrait_head: model.non_portrait_head.is_some(),
            holdout_auc,
            trained_at_secs: now,
        }))
    }
}

/// 컬링 캐시 서명의 세대. **디코딩 결과 픽셀의 의미가 바뀌면** 올려서 디스크에 남은
/// cull-cache.json을 무효화한다(파일 mtime·설정은 그대로라 그것만으로는 안 걸러진다).
/// 2: CR3(ISO BMFF) Orientation 검출 — 세로 컷이 이제 바로 선 채로 채점된다. dhash는
///    회전 불변이 아니고(cull_ext.rs `dhash`), 얼굴·미적·CLIP 모델 입력도 정사각 리사이즈라
///    회전 전후 점수가 달라진다 → 한 폴더에 옛 점수와 새 점수가 섞이는 것을 막는다.
const CULL_SIG_EPOCH: u32 = 2;

/// AF 측거점 모드 전용 세대. 이 모드에서만 서명에 섞어 AF를 끈 사용자의 캐시는 그대로 둔다.
/// 1: 합초 측거점이 없는 사진의 초점이 0으로 캐시되던 버그 수정(전체 프레임 폴백) — 옛 0점 보고서 폐기.
const AF_FOCUS_EPOCH: u32 = 1;

/// AI 컬링(#50) 백그라운드 채점 완료 메시지. 진행률은 공유 원자 카운터(`AiCullJob::progress`)로
/// 전달하므로(워커가 여러 개라 메시지 순서가 뒤섞이지 않게), 채널은 최종 결과만 보낸다.
pub(super) enum AiCullMsg {
    /// 채점 완료. (원본 items 인덱스, CV 판정, CLIP-IQA P(good)) 목록 + 그룹 컬링용 부가정보.
    Done(
        Vec<(usize, rawblow_core::quality::Verdict, Option<f32>)>,
        std::collections::HashMap<usize, CullExtra>,
    ),
}

/// 그룹 컬링(메타·연사·중복)용 컷별 부가정보. 본 판정 흐름과 분리해 워커가 부가 수집한다.
#[derive(Clone, Default)]
pub(super) struct CullExtra {
    /// 그룹 베스트의 선명도. 미적이 같거나 없거나 유한하지 않으면 이 값으로 순위를 가른다.
    pub(super) taste_score: Option<f32>,
    pub(super) fused_score: Option<f32>,
    pub(super) sharp: f32,
    pub(super) dhash: Option<u64>,
    pub(super) shot_time: Option<i64>,
    pub(super) meta: rawblow_core::cull_ext::PhotoMeta,
    /// 얼굴 존재(YuNet). "얼굴 있는 컷"·"장르 인물/풍경" 하드필터에 사용. 미검사면 None.
    pub(super) face: Option<bool>,
    /// CLIP sharp 축 P(sharp). "AI 선명도" 하드필터에 사용. 미검사면 None.
    pub(super) sharp_ai: Option<f32>,
    /// 설정 객체 클래스 포함 여부(YOLO). "객체 포함" 하드필터에 사용. 미검사면 None.
    pub(super) object_match: Option<bool>,
    /// 채점 보고서 전체(#91 판정 근거 — 초점·노출·기울기·미적 실제 값).
    pub(super) report: Option<rawblow_core::quality::QualityReport>,
}

/// AI 컬링 한 장의 판정 근거(#91). 시스템이 실제로 산출한 점수·규칙·순위만 담는다.
/// 결과 토스트를 닫아도 사진마다 남아 HUD에서 다시 볼 수 있다(폴더를 다시 열면 사라짐).
#[derive(Clone, Debug, PartialEq)]
pub(super) struct CullNote {
    pub(super) outcome: CullOutcome,
    /// 판정을 만든 핵심 사유(탈락 사유). 좋음이면 비어 있다.
    pub(super) primary: Vec<CullFact>,
    /// 참고 사유 — 통과한 검사 점수, 그룹 내 순위 등.
    pub(super) secondary: Vec<CullFact>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum CullOutcome {
    Good,
    Bad,
    /// 촬영 정보 조건(메타 필터) 밖이라 판정하지 않고 분류를 건드리지 않았다.
    Excluded,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum CullFact {
    Check(rawblow_core::quality::CriterionCheck),
    /// 상위 N장 모드. `rank=None`은 미적 점수가 없어 순위에 못 든 경우.
    TopN { rank: Option<usize>, n: usize },
    Burst(rawblow_core::cull_ext::GroupRank),
    Dedup(rawblow_core::cull_ext::GroupRank),
    Taste { taste: f32, fused: f32, min: Option<f32>, fail: bool },
    FusedRank { rank: usize, n: usize },
    TechnicalOnly { fused: f32, min: Option<f32> },
    FaceMissing,
    FaceInLandscape,
    SharpAi { score: f32, min: f32 },
    ObjectMissing,
}

/// 한 장의 판정 근거를 만든다(#91). `apply_cull_verdicts`와 같은 입력·같은 규칙으로 계산하므로
/// 표시되는 사유가 실제 판정과 일치한다. 확인할 수 없는 값(점수 없음)은 넣지 않는다.
pub(super) fn build_cull_note(
    c: &config::AiCullConfig,
    ex: Option<&CullExtra>,
    aesthetic_rank: Option<usize>,
    group: Option<rawblow_core::cull_ext::GroupOutcome>,
    is_good: bool,
) -> CullNote {
    let mut primary = Vec::new();
    let mut secondary = Vec::new();
    if group.is_some_and(|g| !g.included) {
        return CullNote { outcome: CullOutcome::Excluded, primary, secondary };
    }
    let top_n_mode = c.use_aesthetic && c.top_n > 0;
    if top_n_mode {
        let n = c.top_n;
        let fact = CullFact::TopN { rank: aesthetic_rank, n };
        if aesthetic_rank.is_some_and(|r| r <= n) {
            secondary.push(fact);
        } else {
            primary.push(fact);
        }
    }
    if let Some(report) = ex.and_then(|e| e.report.as_ref()) {
        for chk in c.criteria().checks(report) {
            // 상위 N 모드에선 미적 임계값이 판정에 쓰이지 않는다 — "미달"로 보이면 오해를 산다.
            if top_n_mode && chk.kind == rawblow_core::quality::CheckKind::Aesthetic {
                continue;
            }
            // 상위 N 모드는 CV 판정을 순위로 덮어쓰므로 검사 결과는 참고로만 보인다.
            if chk.fail && !top_n_mode {
                primary.push(CullFact::Check(chk));
            } else {
                secondary.push(CullFact::Check(chk));
            }
        }
    }
    if let Some(g) = group {
        if let Some(r) = g.burst {
            if r.demoted() {
                primary.push(CullFact::Burst(r));
            } else {
                secondary.push(CullFact::Burst(r));
            }
        }
        if let Some(r) = g.dedup {
            if r.demoted() {
                primary.push(CullFact::Dedup(r));
            } else {
                secondary.push(CullFact::Dedup(r));
            }
        }
    }
    if let Some(ex) = ex {
        if let Some(has) = ex.face {
            if (c.use_face || (c.use_genre && c.genre_portrait)) && !has {
                primary.push(CullFact::FaceMissing);
            }
            if c.use_genre && !c.genre_portrait && has {
                primary.push(CullFact::FaceInLandscape);
            }
        }
        if c.use_sharp_ai {
            if let Some(s) = ex.sharp_ai {
                let f = CullFact::SharpAi { score: s, min: c.sharp_min };
                if s < c.sharp_min {
                    primary.push(f);
                } else {
                    secondary.push(f);
                }
            }
        }
        if c.use_object && ex.object_match == Some(false) {
            primary.push(CullFact::ObjectMissing);
        }
    }
    if is_good {
        // 좋음인데 탈락 사유가 남는 경우는 없어야 하지만, 있더라도 참고로 내린다(허위 탈락 사유 방지).
        let moved = std::mem::take(&mut primary);
        secondary.splice(0..0, moved);
    }
    let outcome = if is_good { CullOutcome::Good } else { CullOutcome::Bad };
    CullNote { outcome, primary, secondary }
}

/// 판정 근거(#91)의 값·기준 숫자. 따로 반올림하면 경계에서 "0.45 < 0.45"처럼 판정과 어긋나 보인다 —
/// 판정이 `value`가 `limit`보다 엄격히 `ord`(Less/Greater)라고 했으면 표시도 그렇게 보일 때까지
/// `decimals`부터 4자리까지 늘린다. 4자리로도 같으면 값은 판정 쪽으로, 기준은 반대쪽으로 자른다.
pub(super) fn cmp_nums(value: f32, limit: f32, decimals: usize, ord: std::cmp::Ordering) -> (String, String) {
    const MAX: usize = 4;
    let num = |s: &str| s.parse::<f64>().unwrap_or(f64::NAN);
    for d in decimals..=MAX {
        let (a, b) = (format!("{value:.d$}"), format!("{limit:.d$}"));
        if num(&a).partial_cmp(&num(&b)) == Some(ord) {
            return (a, b);
        }
    }
    let p = 10f64.powi(MAX as i32);
    let (v, l) = (value as f64 * p, limit as f64 * p);
    let (v, l) = if ord == std::cmp::Ordering::Less { (v.floor(), l.ceil()) } else { (v.ceil(), l.floor()) };
    (format!("{:.MAX$}", v / p), format!("{:.MAX$}", l / p))
}

/// 판정 근거 한 줄 텍스트(#91).
pub(super) fn cull_fact_text(lang: Lang, f: &CullFact) -> String {
    use rawblow_core::quality::CheckKind;
    let f2 = |v: f32| format!("{v:.2}");
    // 반올림하면 0이 되는 작은 음수가 "-0.0°"로 찍히지 않게 +0.0을 더한다.
    let f1 = |v: f32| format!("{:.1}", (v * 10.0).round() / 10.0 + 0.0);
    match *f {
        CullFact::Check(chk) => {
            // 미달·초과는 판정과 같은 방향으로 보이게(cmp_nums). 기울기 초과는 막대 안에 크기만.
            let (a, b) = match (chk.kind, chk.fail) {
                (CheckKind::Tilt, true) => cmp_nums(chk.value.abs(), chk.limit, 1, std::cmp::Ordering::Greater),
                (CheckKind::Tilt, false) => (f1(chk.value), f1(chk.limit)),
                (_, true) => cmp_nums(chk.value, chk.limit, 2, std::cmp::Ordering::Less),
                (_, false) => (f2(chk.value), f2(chk.limit)),
            };
            let tpl = match (chk.kind, chk.fail) {
                (CheckKind::Focus, true) => "초점 미달 ({} < {})",
                (CheckKind::Focus, false) => "초점 {} (기준 {})",
                (CheckKind::Exposure, true) => "노출 미달 ({} < {})",
                (CheckKind::Exposure, false) => "노출 {} (기준 {})",
                (CheckKind::Tilt, true) => "기울기 초과 (|{}°| > {}°)",
                (CheckKind::Tilt, false) => "기울기 {}° (허용 {}°)",
                (CheckKind::Aesthetic, true) => "미적 점수 미달 ({} < {})",
                (CheckKind::Aesthetic, false) => "미적 점수 {} (기준 {})",
            };
            trf(lang, tpl, &[&a, &b])
        }
        CullFact::TopN { rank: Some(r), n } if r <= n => {
            trf(lang, "미적 순위 {}위 (상위 {}장 안)", &[&r.to_string(), &n.to_string()])
        }
        CullFact::TopN { rank: Some(r), n } => {
            trf(lang, "미적 순위 {}위 — 상위 {}장 밖", &[&r.to_string(), &n.to_string()])
        }
        CullFact::TopN { rank: None, n } => {
            trf(lang, "미적 점수 없음 — 상위 {}장 순위에서 빠짐", &[&n.to_string()])
        }
        CullFact::Burst(r) | CullFact::Dedup(r) => {
            let burst = matches!(f, CullFact::Burst(_));
            let tpl = match (burst, r.demoted()) {
                (true, true) => "연사 {}장 중 {}위 — 상위 {}장만 유지",
                (true, false) => "연사 {}장 중 {}위 (상위 {}장 유지)",
                (false, true) => "유사 사진 {}장 중 {}위 — 상위 {}장만 유지",
                (false, false) => "유사 사진 {}장 중 {}위 (상위 {}장 유지)",
            };
            trf(lang, tpl, &[&r.size.to_string(), &r.rank.to_string(), &r.keep.to_string()])
        }
        CullFact::Taste { taste, fused, min: Some(min), fail: true } => {
            let (score, limit) = cmp_nums(fused, min, 2, std::cmp::Ordering::Less);
            trf(lang, "취향 {} · 종합 점수 미달 ({} < {})", &[&f2(taste), &score, &limit])
        }
        CullFact::Taste { taste, fused, min: Some(min), .. } =>
            trf(lang, "취향 {} · 종합 {} (기준 {})", &[&f2(taste), &f2(fused), &f2(min)]),
        CullFact::Taste { taste, fused, .. } =>
            trf(lang, "취향 {} · 종합 {}", &[&f2(taste), &f2(fused)]),
        CullFact::TechnicalOnly { fused, min: Some(min) } =>
            trf(lang, "취향 점수 없음 · 기술 점수 {} (기준 {})", &[&f2(fused), &f2(min)]),
        CullFact::TechnicalOnly { fused, min: None } =>
            trf(lang, "취향 점수 없음 · 기술 점수 {}", &[&f2(fused)]),
        CullFact::FusedRank { rank, n } =>
            trf(lang, "종합 순위 {}위 (상위 {}장 유지)", &[&rank.to_string(), &n.to_string()]),
        CullFact::FaceMissing => tr(lang, "얼굴 없음 (얼굴 조건)").to_string(),
        CullFact::FaceInLandscape => tr(lang, "얼굴 있음 (풍경 장르)").to_string(),
        CullFact::SharpAi { score, min } if score < min => {
            let (a, b) = cmp_nums(score, min, 2, std::cmp::Ordering::Less);
            trf(lang, "AI 선명도 미달 ({} < {})", &[&a, &b])
        }
        CullFact::SharpAi { score, min } => trf(lang, "AI 선명도 {} (기준 {})", &[&f2(score), &f2(min)]),
        CullFact::ObjectMissing => tr(lang, "지정 객체 없음").to_string(),
    }
}

/// HUD용 판정 근거 줄(#91). 첫 줄은 판정, 이어서 핵심 사유, `detail`이면 참고 사유까지.
pub(super) fn cull_note_lines(lang: Lang, note: &CullNote, detail: bool) -> Vec<String> {
    let head = match note.outcome {
        CullOutcome::Good => tr(lang, "AI 제안: 좋음"),
        CullOutcome::Bad => tr(lang, "AI 제안: 탈락"),
        CullOutcome::Excluded => tr(lang, "AI 컬링: 촬영 정보 조건 밖이라 판정하지 않음"),
    };
    let mut out = vec![head.to_string()];
    if note.outcome == CullOutcome::Excluded {
        return out;
    }
    if note.outcome == CullOutcome::Bad && note.primary.is_empty() {
        out.push(tr(lang, "상세 근거를 산출하지 못했습니다").to_string());
    }
    out.extend(note.primary.iter().map(|f| format!("• {}", cull_fact_text(lang, f))));
    if detail {
        out.extend(note.secondary.iter().map(|f| format!("· {}", cull_fact_text(lang, f))));
    }
    out
}

/// (판정 목록, real→부가정보) — AiCullMsg::Done 페이로드와 동일 형태.
pub(super) type CullDone = (Vec<(usize, Verdict, Option<f32>)>, std::collections::HashMap<usize, CullExtra>);

/// 진행 중인 AI 컬링 채점(#50). 워커 풀(여러 스레드)이 디코딩+채점을 병렬로 수행하고,
/// 코디네이터 스레드가 전원 합류 후 결과를 한 번에 보낸다. 진행 개수는 `progress` 원자로 읽는다.
/// 백그라운드 비차단 실행: 채점 중에도 앱은 조작 가능하되, 결과가 덮어쓸 분류축(`target`)은
/// 잠그고, 폴더가 바뀌면(`generation` 불일치) 어긋난 인덱스의 결과를 폐기한다.
pub(super) struct AiCullJob {
    pub(super) rx: crossbeam_channel::Receiver<AiCullMsg>,
    pub(super) cancel: Arc<AtomicBool>,
    /// 완료한 이미지 수(워커들이 fetch_add로 증가, 메인이 매 프레임 읽어 프로그레스바에 표시).
    pub(super) progress: Arc<std::sync::atomic::AtomicUsize>,
    /// 캐시에서 재사용한 장 수(디코드/추론 생략). 완료 토스트에 표시 — 캐시 동작 확인용.
    pub(super) cache_hits: Arc<AtomicUsize>,
    pub(super) total: usize,
    /// 작업 시작 시점의 폴더 세대. 완료 시 현재 세대와 다르면 인덱스가 무효 → 결과 폐기.
    /// 같은 폴더의 재정렬(#56)은 reorder_items가 현재 세대로 올리고 `remap`을 이어 붙인다.
    pub(super) generation: u64,
    /// 시작 때 real → 지금 real. None=시작 뒤 재정렬 없음(그대로).
    pub(super) remap: Option<Vec<usize>>,
    /// 이 작업이 결과를 배정할 분류축. 채점 중 이 축의 수동 편집을 막는다.
    pub(super) target: AiCullTarget,
    /// 작업 시작 시점의 컬링 설정 스냅샷. 채점은 이 설정으로 했으므로 최종 판정·판정 근거(#91)도
    /// 같은 설정으로 계산한다 — 진행 중 설정 화면에서 임계값을 바꿔도 근거가 판정과 어긋나지 않게.
    pub(super) cfg: config::AiCullConfig,
}

/// 컬링 결과 캐시 항목(#50). 같은 파일을 같은 설정으로 재컬링할 때 디코드+채점을 건너뛴다.
/// `sig`는 (검사 신호 on/off + AF + 모델 식별자)의 해시 — 임계값(focus_thresh 등)은 제외하므로
/// **임계값만 바꿔 재실행하면 전부 캐시 적중**해 즉시 재판정된다(신호/모델을 바꾸면 미스→재계산).
#[derive(Clone)]
pub(super) struct CullCacheEntry {
    pub(super) mtime: std::time::SystemTime,
    pub(super) sig: u64,
    pub(super) report: rawblow_core::quality::QualityReport,
    /// dHash(시각중복용). 미적/CV만 돌린 옛 캐시엔 없을 수 있음(None) → dedup 필요 시 재디코드.
    pub(super) dhash: Option<u64>,
}

/// 이번 실행에서 이 컷의 미적 점수가 필요한가. 상위 N 모드는 점수 없으면 탈락이라 전부 필요하고,
/// 임계 모드는 CV 통과 컷만 채점한다(CLIP-skip). `criteria.use_aesthetic`은 모델이 있을 때만 켜진다.
pub(super) fn needs_aesthetic(
    criteria: rawblow_core::quality::CullCriteria,
    top_n: usize,
    cv: rawblow_core::quality::Verdict,
) -> bool {
    criteria.use_aesthetic && (top_n > 0 || matches!(cv, rawblow_core::quality::Verdict::Good))
}

/// 캐시 항목을 이번 실행에 재사용할 수 있는가. 같은 파일(mtime)·같은 설정(sig)이고 필요한 dHash가
/// 있어야 하며, 이번에 미적 점수가 필요한 컷이면 점수도 있어야 한다 — 임계 모드의 CV 탈락 컷은
/// 점수 없이 저장되므로, 임계를 완화하거나 상위 N으로 바꾼 실행에서 그대로 쓰면 점수 없음으로 오판한다.
pub(super) fn cull_cache_usable(
    e: &CullCacheEntry,
    mtime: std::time::SystemTime,
    sig: u64,
    need_dhash: bool,
    criteria: rawblow_core::quality::CullCriteria,
    top_n: usize,
) -> bool {
    if e.mtime != mtime || e.sig != sig || (need_dhash && e.dhash.is_none()) {
        return false;
    }
    let mut cv_only = criteria;
    cv_only.use_aesthetic = false;
    e.report.aesthetic.is_some() || !needs_aesthetic(criteria, top_n, cv_only.verdict(&e.report))
}

/// 디스크 직렬화용 미러(세션 간 재컬링 즉시화). SystemTime은 UNIX epoch 나노초로 저장.
#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct CullCacheDisk {
    pub(super) path: String,
    pub(super) mtime_nanos: u64,
    pub(super) sig: u64,
    pub(super) report: rawblow_core::quality::QualityReport,
    #[serde(default)]
    pub(super) dhash: Option<u64>,
}

/// 컬링 캐시 파일 경로(`config_dir/cull-cache.json`).
pub(super) fn cull_cache_file() -> PathBuf {
    config::config_dir().join("cull-cache.json")
}

/// 디스크에서 캐시 로드(없거나 손상 시 빈 맵 — 안전: 적중은 mtime+sig로만 발생).
pub(super) fn load_cull_cache() -> std::collections::HashMap<PathBuf, CullCacheEntry> {
    load_cull_cache_from(&cull_cache_file())
}

pub(super) fn load_cull_cache_from(path: &std::path::Path) -> std::collections::HashMap<PathBuf, CullCacheEntry> {
    use std::time::{Duration, UNIX_EPOCH};
    let mut map = std::collections::HashMap::new();
    let Ok(s) = std::fs::read_to_string(path) else { return map };
    let Ok(list) = serde_json::from_str::<Vec<CullCacheDisk>>(&s) else { return map };
    for d in list {
        map.insert(
            PathBuf::from(d.path),
            CullCacheEntry { mtime: UNIX_EPOCH + Duration::from_nanos(d.mtime_nanos), sig: d.sig, report: d.report, dhash: d.dhash },
        );
    }
    map
}

/// 캐시를 디스크에 저장(최대 50k 항목으로 상한 — 파일 크기 ~7MB 이하 유지).
pub(super) fn save_cull_cache(map: &std::collections::HashMap<PathBuf, CullCacheEntry>) {
    let _ = std::fs::create_dir_all(config::config_dir());
    save_cull_cache_to(&cull_cache_file(), map);
}

pub(super) fn save_cull_cache_to(path: &std::path::Path, map: &std::collections::HashMap<PathBuf, CullCacheEntry>) {
    use std::time::UNIX_EPOCH;
    let mut list: Vec<CullCacheDisk> = map
        .iter()
        .filter_map(|(p, e)| {
            let nanos = e.mtime.duration_since(UNIX_EPOCH).ok()?.as_nanos() as u64;
            Some(CullCacheDisk { path: p.to_string_lossy().into_owned(), mtime_nanos: nanos, sig: e.sig, report: e.report, dhash: e.dhash })
        })
        .collect();
    list.sort_by_key(|c| std::cmp::Reverse(c.mtime_nanos));
    list.truncate(50_000);
    if let Ok(s) = serde_json::to_string(&list) {
        // 원자적 교체: 저장 도중 크래시에도 기존 캐시가 잘린 채 남지 않는다(재컬링 방지).
        let _ = rawblow_core::fsio::write_atomic(path, s.as_bytes());
    }
}

/// 그룹 컬링용 컷별 부가정보 구성. need_meta면 EXIF(헤더만, 저렴)를 읽어 촬영시각·메타를 채운다.
pub(super) fn cull_extra(
    report: &rawblow_core::quality::QualityReport,
    dhash: Option<u64>,
    path: &std::path::Path,
    need_meta: bool,
) -> CullExtra {
    let (shot_time, meta) = if need_meta {
        match read_exif(path) {
            Some(e) => {
                let m = rawblow_core::cull_ext::PhotoMeta::from_exif(&e);
                (m.datetime_secs, m)
            }
            None => (None, Default::default()),
        }
    } else {
        (None, Default::default())
    };
    CullExtra {
        taste_score: None,
        fused_score: None,
        sharp: report.focus.sharpness,
        dhash,
        shot_time,
        meta,
        face: report.face,
        sharp_ai: report.sharp_ai,
        object_match: report.object_match,
        report: Some(*report),
    }
}

/// CLIP-IQA 모델 자동 다운로드(#50) 진행 메시지.
#[cfg(feature = "model-download")]
pub(super) enum ModelDlMsg {
    /// (다운로드된 바이트, 전체 바이트 — 0이면 미확인).
    Progress(u64, u64),
    /// 다운로드+검증 완료. Err이면 오류 메시지.
    Done(Result<(), String>),
    /// 사용자 취소(#71). 스레드가 부분 파일(.tmp)을 지운 뒤 보낸다 — 수신 시 다이얼로그 복귀.
    Canceled,
}

/// 진행 중인 모델 다운로드.
#[cfg(feature = "model-download")]
pub(super) struct ModelDlJob {
    pub(super) rx: crossbeam_channel::Receiver<ModelDlMsg>,
    /// 취소 요청 플래그(#71). 모달의 취소 버튼·Esc가 켜고, 다운로드 루프가 청크마다 확인한다.
    pub(super) cancel: Arc<AtomicBool>,
    pub(super) label: String,
    pub(super) done: u64,
    pub(super) total: u64,
    /// 속도 표시용 직전 샘플(시각, 그 시점 누적 바이트)(#71). UI 스레드에서만 읽고 쓴다.
    pub(super) last_sample: (Instant, u64),
    /// 지수평활(EMA)한 다운로드 속도(bytes/s)(#71). 0이면 아직 표본 없음.
    pub(super) speed_bps: f64,
}

/// AI 컬링 메타 수집 결과(카메라/렌즈 distinct, 정렬됨).
pub(super) struct CullMetaResult {
    pub(super) generation: u64,
    pub(super) cameras: Vec<String>,
    pub(super) lenses: Vec<String>,
}

fn taste_status(
    lang: Lang,
    stage: Option<HeadStage>,
    pos: usize,
    neg: usize,
    split: bool,
    auc: Option<f64>,
) -> String {
    let mut s = match stage {
        None => tr(lang, "미학습").to_owned(),
        Some(HeadStage::ColdStart) => tr(lang, "콜드스타트 준비됨").to_owned(),
        Some(HeadStage::Centroid) => trf(lang, "1단계 Centroid · 긍정 {}", &[&pos.to_string()]),
        Some(HeadStage::Linear) => {
            trf(lang, "2단계 선형 헤드 · 긍정 {} · 부정 {}", &[&pos.to_string(), &neg.to_string()])
        }
    };
    if split {
        s.push_str(tr(lang, " (장르 분리)"));
    }
    if let Some(auc) = auc {
        s.push_str(&format!(" · AUC {auc:.2}"));
    }
    s
}

impl RawBlowApp {
    fn refresh_taste_summary(&mut self) {
        let backbone = self.cfg.ai_cull.personalize_backbone();
        let vault = LabelVault::load(&LabelVault::default_path());
        let model = TasteModel::load(&TasteModel::default_path(&backbone), &backbone).ok();
        let mut pos = 0;
        let mut neg = 0;
        if let Ok(vault) = &vault {
            for e in vault.entries_for_backbone(&backbone) {
                match e.signal.polarity() {
                    SignalPolarity::Positive => pos += 1,
                    SignalPolarity::Negative => neg += 1,
                    SignalPolarity::Neutral => {}
                }
            }
        }
        let folder_completed = self
            .folder
            .as_ref()
            .zip(vault.as_ref().ok())
            .is_some_and(|(p, v)| v.is_folder_completed(&p.to_string_lossy()));
        let trained_at_secs = model.as_ref().map(|m| m.trained_at_secs);
        self.taste_summary = Some(TasteSummary {
            embed_model_ready: embed_model_existing_path(&backbone).is_some(),
            has_coldstart: load_prior(&backbone).is_some(),
            vault_pos: pos,
            vault_neg: neg,
            folder_completed,
            stage: model.as_ref().map(|m| m.stage),
            has_portrait_head: model.as_ref().is_some_and(|m| m.portrait_head.is_some()),
            has_non_portrait_head: model.as_ref().is_some_and(|m| m.non_portrait_head.is_some()),
            trained_at_secs,
            last_holdout_auc: self
                .taste_holdout
                .as_ref()
                .filter(|(b, time, _)| *b == backbone && Some(*time) == trained_at_secs)
                .map(|(_, _, a)| *a),
            backbone,
        });
    }

    fn start_taste_training(&mut self) {
        if self.taste_train.is_some() {
            return;
        }
        let inputs: Vec<_> = self
            .items
            .iter()
            .map(|it| LearningItemInput {
                path: it.entry.display.clone(),
                label: it.entry.label,
                stars: it.entry.stars,
                shot_time: it
                    .exif
                    .as_ref()
                    .and_then(|e| e.datetime.as_deref())
                    .and_then(rawblow_core::cull_ext::parse_exif_datetime),
            })
            .collect();
        let completed = self.taste_mark_folder_done;
        let (explicit, unpicked) = collect_learning_candidates(&inputs, completed);
        let total = explicit.len() + unpicked.len();
        let backbone = self.cfg.ai_cull.personalize_backbone();
        let task = TasteTraining {
            backbone: backbone.clone(),
            config: self.cfg.ai_cull.personalize_train_config(),
            folder: self.folder.as_ref().map(|p| p.to_string_lossy().into_owned()),
            completed,
            explicit,
            unpicked,
        };
        let (tx, rx) = crossbeam_channel::bounded(1);
        let progress = Arc::new(AtomicUsize::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        self.taste_train =
            Some(TasteTrainJob { rx, backbone, progress: progress.clone(), cancel: cancel.clone(), total });
        std::thread::spawn(move || {
            let msg = match task.run(&progress, &cancel) {
                Ok(None) => TasteTrainMsg::Canceled,
                Ok(Some(outcome)) => TasteTrainMsg::Done(Ok(outcome)),
                Err(error) => TasteTrainMsg::Done(Err(error)),
            };
            let _ = tx.send(msg);
        });
    }

    pub(super) fn pump_taste_train(&mut self, ctx: &egui::Context) {
        let Some(job) = self.taste_train.as_ref() else { return };
        match job.rx.try_recv() {
            Err(crossbeam_channel::TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(100));
                return;
            }
            Err(_) => self.toast_error(tr(self.lang, "학습 작업이 중단되었습니다").into()),
            Ok(TasteTrainMsg::Canceled) => self.toast_info(tr(self.lang, "학습을 취소했습니다").into()),
            Ok(TasteTrainMsg::Done(Err(e))) => self.toast_error(trf(self.lang, "취향 학습 실패 · {}", &[&e])),
            Ok(TasteTrainMsg::Done(Ok(o))) => {
                self.taste_holdout = o.holdout_auc.map(|a| (job.backbone.clone(), o.trained_at_secs, a));
                let status = taste_status(
                    self.lang,
                    Some(o.stage),
                    o.pos_count,
                    o.neg_count,
                    o.has_portrait_head || o.has_non_portrait_head,
                    o.holdout_auc,
                );
                self.toast_notice(trf(
                    self.lang,
                    "{} · 학습 {}장 · 미선택 {}장 · 건너뜀 {}장",
                    &[
                        &status,
                        &o.added_explicit.to_string(),
                        &o.added_unpicked.to_string(),
                        &o.skipped_decode.to_string(),
                    ],
                ));
            }
        }
        self.taste_train = None;
        self.refresh_taste_summary();
    }

    fn reset_taste_for_backbone(&mut self) {
        if self.taste_train.is_some() {
            return;
        }
        let backbone = self.cfg.ai_cull.personalize_backbone();
        let result = (|| -> Result<(), String> {
            let path = LabelVault::default_path();
            let mut vault = LabelVault::load(&path)?;
            vault.clear_backbone_and_append(&path, &backbone)?;
            vault.compact(&path).map_err(|e| e.to_string())?;
            match std::fs::remove_file(TasteModel::default_path(&backbone)) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string()),
                _ => Ok(()),
            }
        })();
        self.taste_reset_confirm = false;
        self.refresh_taste_summary();
        match result {
            Ok(()) => self.toast_info(tr(self.lang, "취향을 초기화했습니다").into()),
            Err(e) => self.toast_error(trf(self.lang, "취향 초기화 실패 · {}", &[&e])),
        }
    }

    fn ui_taste_training(&mut self, ui: &mut egui::Ui) {
        let lang = self.lang;
        if self.taste_summary.as_ref().is_none_or(|s| s.backbone != self.cfg.ai_cull.personalize_backbone()) {
            self.taste_reset_confirm = false;
            self.refresh_taste_summary();
        }
        let Some(s) = &self.taste_summary else { return };
        #[cfg(not(feature = "ai"))]
        ui.label(tr(lang, "이 빌드에서는 저장된 임베딩만 학습할 수 있습니다"));
        if !s.embed_model_ready {
            ui.colored_label(
                theme::REJECT,
                trf(
                    lang,
                    "임베딩 모델 없음 — models/{} 필요",
                    &[s.backbone.embed_onnx_filename().unwrap_or_default()],
                ),
            );
        }
        let stage = s.stage.or(s.has_coldstart.then_some(HeadStage::ColdStart));
        ui.label(taste_status(
            lang,
            stage,
            s.vault_pos,
            s.vault_neg,
            s.has_portrait_head || s.has_non_portrait_head,
            s.last_holdout_auc,
        ));
        let mut train = false;
        let mut reset = false;
        ui.horizontal_wrapped(|ui| {
            if let Some(job) = &self.taste_train {
                let done = job.progress.load(Ordering::Relaxed);
                ui.label(trf(lang, "학습 중 {} / {}", &[&done.to_string(), &job.total.to_string()]));
                if ui.add_enabled(done < job.total, egui::Button::new(tr(lang, "취소"))).clicked() {
                    job.cancel.store(true, Ordering::Relaxed);
                }
            } else {
                train = ui
                    .add_enabled(
                        s.embed_model_ready && !self.items.is_empty(),
                        egui::Button::new(tr(lang, "셀렉한 파일 학습하기")),
                    )
                    .clicked();
            }
            let response = ui
                .checkbox(&mut self.taste_mark_folder_done, tr(lang, "폴더 컬링 완료"))
                .on_hover_text(tr(lang, "미선택 사진도 약한 비선호로 함께 학습합니다"));
            if s.folder_completed {
                response.on_hover_text(tr(lang, "이전에 완료한 폴더입니다"));
            }
            if self.taste_train.is_none() && s.vault_pos + s.vault_neg > 0 {
                let label =
                    if self.taste_reset_confirm { "다시 눌러 초기화" } else { "취향 초기화" };
                if ui.small_button(tr(lang, label)).clicked() {
                    reset = self.taste_reset_confirm;
                    self.taste_reset_confirm = true;
                }
            }
        });
        if train {
            self.start_taste_training();
        }
        if reset {
            self.reset_taste_for_backbone();
        }
    }

    /// AI 컬링 카메라/렌즈 리스트박스용 distinct 목록을 백그라운드로 한 번 수집한다(#51 후속).
    /// 현재 generation에 대해 아직 수집을 시작하지 않았을 때만 띄운다 — 폴더가 바뀌면 generation이
    /// 올라가 자동 재수집. EXIF prefix read를 워커 스레드에서 돌려 UI(특히 NAS)를 막지 않는다.
    pub(super) fn ensure_cull_meta_scan(&mut self, ctx: &egui::Context) {
        if self.cull_meta_gen == Some(self.generation) {
            return; // 이번 폴더는 이미 수집(또는 진행 중).
        }
        self.cull_meta_gen = Some(self.generation);
        self.cull_meta_cameras.clear();
        self.cull_meta_lenses.clear();
        // 이미 로드된 EXIF는 재독 없이 바로 쓰고, 나머지만 워커에서 prefix read.
        let mut have_cam: std::collections::BTreeSet<String> = Default::default();
        let mut have_lens: std::collections::BTreeSet<String> = Default::default();
        let mut paths: Vec<PathBuf> = Vec::new();
        for it in &self.items {
            if it.exif_loaded {
                if let Some(e) = &it.exif {
                    if let Some(c) = e.camera.as_ref().map(|s| s.trim()).filter(|s| !s.is_empty()) {
                        have_cam.insert(c.to_string());
                    }
                    if let Some(l) = e.lens.as_ref().map(|s| s.trim()).filter(|s| !s.is_empty()) {
                        have_lens.insert(l.to_string());
                    }
                }
            } else {
                paths.push(it.entry.display.clone());
            }
        }
        self.cull_meta_cameras = have_cam.iter().cloned().collect();
        self.cull_meta_lenses = have_lens.iter().cloned().collect();
        if paths.is_empty() {
            return; // 전부 캐시에 있었음 — 워커 불필요.
        }
        let (tx, rx) = crossbeam_channel::unbounded();
        self.cull_meta_rx = Some(rx);
        let gen = self.generation;
        std::thread::spawn(move || {
            let mut cams = have_cam;
            let mut lenses = have_lens;
            for p in paths {
                if let Some(e) = read_exif(&p) {
                    if let Some(c) = e.camera.as_ref().map(|s| s.trim()).filter(|s| !s.is_empty()) {
                        cams.insert(c.to_string());
                    }
                    if let Some(l) = e.lens.as_ref().map(|s| s.trim()).filter(|s| !s.is_empty()) {
                        lenses.insert(l.to_string());
                    }
                }
            }
            let _ = tx.send(CullMetaResult {
                generation: gen,
                cameras: cams.into_iter().collect(),
                lenses: lenses.into_iter().collect(),
            });
        });
        ctx.request_repaint_after(Duration::from_millis(120));
    }

    /// 카메라/렌즈 수집 결과 반영(폴더가 바뀐 결과는 버린다).
    pub(super) fn drain_cull_meta(&mut self, ctx: &egui::Context) {
        if let Some(rx) = &self.cull_meta_rx {
            match rx.try_recv() {
                Ok(res) => {
                    if res.generation == self.generation {
                        self.cull_meta_cameras = res.cameras;
                        self.cull_meta_lenses = res.lenses;
                    }
                    self.cull_meta_rx = None;
                }
                Err(crossbeam_channel::TryRecvError::Disconnected) => self.cull_meta_rx = None,
                Err(crossbeam_channel::TryRecvError::Empty) => {
                    ctx.request_repaint_after(Duration::from_millis(120));
                }
            }
        }
    }

    /// 진행 중인 컬링이 결과를 배정할 분류축(잠긴 축). 그 축의 수동 편집을 막는다(#50).
    pub(super) fn cull_locked_target(&self) -> Option<AiCullTarget> {
        self.ai_cull.as_ref().map(|j| j.target)
    }

    /// 잠긴 축 편집 시도 시 토스트로 안내. true면 호출부가 편집을 건너뛴다.
    pub(super) fn cull_axis_locked(&mut self, axis: AiCullTarget) -> bool {
        if self.cull_locked_target() == Some(axis) {
            let msg = match axis {
                AiCullTarget::Label => tr(self.lang, "AI 컬링 중 — 선택(라벨)이 잠겨 있습니다"),
                AiCullTarget::Stars => tr(self.lang, "AI 컬링 중 — 별점이 잠겨 있습니다"),
                AiCullTarget::Tag => tr(self.lang, "AI 컬링 중 — 색 태그가 잠겨 있습니다"),
            };
            self.toast_info(msg.into());
            return true;
        }
        false
    }

    /// AI 컬링(#50) 모델 파일의 로컬 경로(config_dir()/models/…). 모델은 번들하지 않고
    /// 처음 쓸 때 자동 다운로드한다(sha256 검증).
    pub(super) fn model_path(spec: config::ModelSpec) -> std::path::PathBuf {
        config::config_dir().join("models").join(spec.file)
    }

    /// 모델 파일이 다운로드되어 있는지 확인.
    pub(super) fn model_present(spec: config::ModelSpec) -> bool {
        Self::model_path(spec).exists()
    }

    /// 모델 다운로드용 HTTP 에이전트. 기본 에이전트는 읽기 제한이 없어 연결이 멈추면(와이파이
    /// 끊김·절전 복귀·프록시) 읽기에서 영원히 막혀 진행 모달이 닫히지 않는다. 제한은 읽기
    /// **한 번**마다라 큰 파일도 받는 동안은 끊기지 않는다. 테스트는 `read`를 짧게 준다.
    #[cfg(feature = "model-download")]
    pub(super) fn model_dl_agent(read: Duration) -> ureq::Agent {
        ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(15))
            .timeout_read(read)
            .build()
    }

    /// 모델 파일을 백그라운드 스레드로 다운로드(#50). ureq 스트리밍 + sha256 검증.
    #[cfg(feature = "model-download")]
    pub(super) fn start_model_download(&mut self, spec: config::ModelSpec, label: String) {
        let dest = Self::model_path(spec);
        let url = spec.url.to_string();
        let sha = spec.sha256.to_string();
        let expected = spec.bytes;
        let (tx, rx) = crossbeam_channel::unbounded::<ModelDlMsg>();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_t = cancel.clone();
        let lang = self.lang; // 오류 메시지가 토스트로 사용자에게 노출되므로 번역해 보낸다.
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            if let Some(parent) = dest.parent() {
                if let Err(e) = std::fs::create_dir_all(parent) {
                    let _ = tx.send(ModelDlMsg::Done(Err(trf(lang, "폴더 생성 실패: {}", &[&e.to_string()]))));
                    return;
                }
            }
            let resp = match Self::model_dl_agent(Duration::from_secs(30)).get(&url).call() {
                Ok(r) => r,
                // 응답을 기다리다 시간 초과로 끝났는데 그사이 취소했으면 실패가 아니라 취소로 알린다.
                Err(_) if cancel_t.load(Ordering::Relaxed) => {
                    let _ = tx.send(ModelDlMsg::Canceled);
                    return;
                }
                Err(e) => {
                    let _ = tx.send(ModelDlMsg::Done(Err(trf(lang, "HTTP 오류: {}", &[&e.to_string()]))));
                    return;
                }
            };
            let tmp = dest.with_extension("onnx.tmp");
            let mut file = match std::fs::File::create(&tmp) {
                Ok(f) => f,
                Err(e) => {
                    let _ = tx.send(ModelDlMsg::Done(Err(trf(lang, "파일 생성: {}", &[&e.to_string()]))));
                    return;
                }
            };
            let mut reader = resp.into_reader();
            let mut buf = vec![0u8; 1 << 16];
            let mut downloaded = 0u64;
            loop {
                // 취소(#71): 청크마다 확인. 파일 핸들을 닫고(Windows 삭제 요건) 부분 파일을
                // 지운 뒤 별도 결과로 알린다 — 실패와 구분해 토스트/복귀 처리가 다르다.
                if cancel_t.load(Ordering::Relaxed) {
                    drop(file);
                    let _ = std::fs::remove_file(&tmp);
                    let _ = tx.send(ModelDlMsg::Canceled);
                    return;
                }
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if let Err(e) = file.write_all(&buf[..n]) {
                            let _ = tx.send(ModelDlMsg::Done(Err(trf(lang, "쓰기 오류: {}", &[&e.to_string()]))));
                            return;
                        }
                        downloaded += n as u64;
                        let _ = tx.send(ModelDlMsg::Progress(downloaded, expected));
                    }
                    // 멈춘 연결이 읽기 시간 초과로 풀렸는데 그사이 취소했으면 위의 취소 정리로.
                    Err(_) if cancel_t.load(Ordering::Relaxed) => continue,
                    Err(e) => {
                        let _ = tx.send(ModelDlMsg::Done(Err(trf(lang, "읽기 오류: {}", &[&e.to_string()]))));
                        return;
                    }
                }
            }
            drop(file);
            // sha256 검증.
            let actual = {
                use sha2::{Digest, Sha256};
                use std::io::BufReader;
                let f = match std::fs::File::open(&tmp) {
                    Ok(f) => f,
                    Err(e) => {
                        let _ = tx.send(ModelDlMsg::Done(Err(trf(lang, "검증 열기: {}", &[&e.to_string()]))));
                        return;
                    }
                };
                let mut hasher = Sha256::new();
                let mut r = BufReader::new(f);
                let mut b = [0u8; 1 << 16];
                loop {
                    match r.read(&mut b) {
                        Ok(0) => break,
                        Ok(n) => hasher.update(&b[..n]),
                        Err(e) => {
                            let _ = tx.send(ModelDlMsg::Done(Err(trf(lang, "해시 읽기: {}", &[&e.to_string()]))));
                            return;
                        }
                    }
                }
                format!("{:x}", hasher.finalize())
            };
            if actual != sha {
                let _ = std::fs::remove_file(&tmp);
                let _ = tx.send(ModelDlMsg::Done(Err(trf(
                    lang,
                    "sha256 불일치 — 다시 시도해주세요\n예상: {}\n실제: {}",
                    &[&sha, &actual],
                ))));
                return;
            }
            if let Err(e) = std::fs::rename(&tmp, &dest) {
                let _ = tx.send(ModelDlMsg::Done(Err(trf(lang, "파일 이동: {}", &[&e.to_string()]))));
                return;
            }
            let _ = tx.send(ModelDlMsg::Done(Ok(())));
        });
        self.model_dl = Some(ModelDlJob {
            rx,
            cancel,
            label,
            done: 0,
            total: expected,
            last_sample: (Instant::now(), 0),
            speed_bps: 0.0,
        });
    }

    /// 모델 다운로드 진행 모달(#50). 취소 버튼·Esc, 퍼센트·속도 표시(#71).
    #[cfg(feature = "model-download")]
    pub(super) fn ui_model_dl_progress(&mut self, ctx: &egui::Context) {
        let lang = self.lang;
        let mut job = self.model_dl.take().unwrap();
        let mut done_result: Option<Result<(), String>> = None;
        let mut canceled = false;
        loop {
            match job.rx.try_recv() {
                Ok(ModelDlMsg::Progress(d, t)) => { job.done = d; job.total = t; }
                Ok(ModelDlMsg::Done(r)) => { done_result = Some(r); break; }
                Ok(ModelDlMsg::Canceled) => { canceled = true; break; }
                Err(crossbeam_channel::TryRecvError::Empty) => break,
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    done_result = Some(Err(tr(lang, "연결 끊김").into())); break;
                }
            }
        }
        if canceled {
            // 스레드가 부분 파일(.tmp)을 정리하고 보낸 취소 확인(#71). 성공/실패와 같은 복귀 흐름.
            self.toast_info(tr(lang, "모델 다운로드를 취소했습니다").into());
            self.ai_cull_open = true;
            return;
        }
        if let Some(result) = done_result {
            match result {
                Ok(()) => {
                    self.toast_info(tr(lang, "모델 다운로드 완료").into());
                    // 다운로드 완료 후 다이얼로그 다시 열기.
                    self.ai_cull_open = true;
                }
                Err(e) => {
                    self.toast_error(trf(lang, "다운로드 실패: {}", &[&e]));
                    self.ai_cull_open = true;
                }
            }
            return;
        }
        ctx.request_repaint_after(Duration::from_millis(100));
        let frac = if job.total > 0 {
            (job.done as f32 / job.total as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        // 속도(#71): UI 샘플 간 (증가 바이트 ÷ 경과 시간)을 EMA(0.3)로 평활해 요동을 줄인다.
        // 다운로드 스레드는 누적 바이트만 보내고 표본화·평활은 UI 쪽에서 한다.
        let now = Instant::now();
        let dt = now.duration_since(job.last_sample.0).as_secs_f64();
        if dt >= 0.25 {
            let inst = job.done.saturating_sub(job.last_sample.1) as f64 / dt;
            job.speed_bps = if job.speed_bps > 0.0 { job.speed_bps * 0.7 + inst * 0.3 } else { inst };
            job.last_sample = (now, job.done);
        }
        let mb_done = job.done as f32 / 1_000_000.0;
        let mb_total = job.total as f32 / 1_000_000.0;
        let screen = ctx.screen_rect();
        egui::Area::new(egui::Id::new("model_dl_dim"))
            .order(egui::Order::Middle)
            .fixed_pos(Pos2::ZERO)
            .show(ctx, |ui| {
                ui.painter().with_clip_rect(screen).rect_filled(screen, 0.0, Color32::from_black_alpha(180));
                let _ = ui.allocate_rect(screen, Sense::click_and_drag());
            });
        let mut do_cancel = false;
        egui::Window::new("model_dl_modal")
            .title_bar(false)
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .fixed_size(Vec2::new(440.0, 0.0))
            .frame(modal_frame())
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                modal_header(ui, tr(lang, "모델 다운로드"), &job.label);
                ui.add(egui::ProgressBar::new(frac).fill(theme::ACCENT).desired_height(10.0));
                ui.add_space(10.0);
                ui.label(
                    egui::RichText::new(format!(
                        "{:.1} / {:.1} MB · {:.0}% · {:.1} MB/s",
                        mb_done,
                        mb_total,
                        frac * 100.0,
                        job.speed_bps / 1e6
                    ))
                    .font(mono(11.0))
                    .color(theme::INK3),
                );
                ui.add_space(12.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if toggle_btn(ui, tr(lang, "취소"), false).clicked() {
                        do_cancel = true;
                    }
                    ui.add_space(5.0);
                    kbd(ui, "Esc");
                });
            });
        if do_cancel || ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            // 플래그만 켠다 — 루프가 다음 청크에서 확인해 .tmp 정리 후 Canceled를 보내면 닫힌다.
            job.cancel.store(true, Ordering::Relaxed);
        }
        self.model_dl = Some(job);
    }

    pub(super) fn ui_ai_cull_dialog(&mut self, ctx: &egui::Context) {
        // 카메라/렌즈 리스트박스용 목록을 (필요하면) 백그라운드로 수집 시작 + 클로저용 복제.
        self.ensure_cull_meta_scan(ctx);
        let cull_cameras = self.cull_meta_cameras.clone();
        let cull_lenses = self.cull_meta_lenses.clone();
        let cull_meta_loading = self.cull_meta_rx.is_some();

        let lang = self.lang;
        let mut c = self.cfg.ai_cull.clone();
        // 메뉴에서 제외된 미동작 옵션(#53)은 강제 해제 — 옛 설정의 잔류 true가 any_enabled를
        // 무의미하게 켜거나 보이지 않는 필터로 작동하지 않게 한다(저장 시 함께 꺼짐).
        if c.use_personalize { c.use_aesthetic = false; }
        c.use_eyes_open = false;
        c.use_custom_prompt = false;
        let mut do_start = false;
        let mut do_cancel = false;
        // model-download 기능이 켜진 빌드에서만 다운로드 버튼이 값을 채운다.
        #[cfg_attr(not(feature = "model-download"), allow(unused_mut))]
        let mut do_download: Option<config::ModelSpec> = None;

        // 채점 대상 수(scope에 따라). 미리 계산(클로저 안에서 self 차용 회피).
        let total_items = self.items.len();
        let filtered_count = self.filtered().len();
        // 바디 프로텍트 보기 필터(#138): 좌측 레일과 같은 상태. 칩은 보기 필터만 바꾼다.
        let protected_on = self.protected_only;
        let mut toggle_protected = false;

        let screen = ctx.screen_rect();
        egui::Area::new(egui::Id::new("aicull_dim"))
            .order(egui::Order::Middle)
            .fixed_pos(Pos2::ZERO)
            .show(ctx, |ui| {
                ui.painter().with_clip_rect(screen).rect_filled(screen, 0.0, Color32::from_black_alpha(180));
                let _ = ui.allocate_rect(screen, Sense::click_and_drag());
            });

        let tag_col = |t: ColorTag| {
            t.color_rgb()
                .map(|[r, g, b]| Color32::from_rgb(r, g, b))
                .unwrap_or(theme::INK3)
        };

        // 전송 다이얼로그와 동일한 구조로 통일(#53): Area+Frame 카드 → 고정 HEADER →
        // 본문만 스크롤 → 고정 FOOTER(시작/취소). 취소·시작이 항상 보여 스크롤 불필요.
        let card_w = 560.0;
        let card_pos = egui::Pos2::new(screen.center().x - card_w / 2.0, (screen.center().y - 320.0).max(8.0));
        let inner_w = card_w - 44.0;
        egui::Area::new(egui::Id::new("aicull_card"))
            .order(egui::Order::Foreground)
            .fixed_pos(card_pos)
            .show(ctx, |ui| {
                egui::Frame::none()
                    .fill(theme::BG2)
                    .stroke(Stroke::new(1.0_f32, theme::LINE2))
                    .rounding(10.0)
                    .show(ui, |ui| {
                        ui.set_min_width(card_w);
                        ui.set_max_width(card_w);
                        // ── HEADER (고정) ──
                        egui::Frame::none()
                            .inner_margin(egui::Margin { left: 22.0, right: 22.0, top: 18.0, bottom: 14.0 })
                            .show(ui, |ui| {
                                ui.set_width(inner_w);
                                ui.horizontal(|ui| {
                                    ui.vertical(|ui| {
                                        ui.label(egui::RichText::new(tr(lang, "AI 컬링")).font(prop(15.0)).color(theme::INK));
                                        // 부제는 실제 기능 범위(#70): 기본 검사부터 고급(미적 AI·연사·중복)까지.
                                        ui.label(egui::RichText::new(tr(lang, "사진을 분석해 자동 분류 — 초점·노출·수평부터 미적 AI·연사 베스트·중복 정리까지 · 전부 로컬 처리")).font(mono(10.5)).color(theme::INK3));
                                    });
                                    ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
                                        let (xr, xresp) = ui.allocate_exact_size(Vec2::splat(22.0), Sense::click());
                                        let cc = xr.center();
                                        let col = if xresp.hovered() { theme::INK } else { theme::INK3 };
                                        ui.painter().line_segment([cc + Vec2::new(-4.0, -4.0), cc + Vec2::new(4.0, 4.0)], Stroke::new(1.5_f32, col));
                                        ui.painter().line_segment([cc + Vec2::new(4.0, -4.0), cc + Vec2::new(-4.0, 4.0)], Stroke::new(1.5_f32, col));
                                        if xresp.clicked() { do_cancel = true; }
                                        if xresp.hovered() { ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand); }
                                    });
                                });
                            });
                        hline_full(ui);
                        // ── BODY (본문만 스크롤) ──
                        let body_max = (screen.height() - card_pos.y - 8.0 - 132.0).max(160.0);
                        egui::ScrollArea::vertical()
                            .id_salt("aicull_body_scroll")
                            .max_height(body_max)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                egui::Frame::none()
                                    .inner_margin(egui::Margin::symmetric(22.0, 16.0))
                                    .show(ui, |ui| {
                                        ui.set_width(inner_w);
                // 본문 위젯 높이를 칩(약 28px)에 맞춰 통일 — 콤보·드래그값·슬라이더·버튼이
                // 칩과 같은 높이로 정렬되도록(#53 레이아웃 정리). 행 간격도 일정하게.
                ui.spacing_mut().interact_size.y = 26.0;
                ui.spacing_mut().button_padding = Vec2::new(8.0, 5.0);
                ui.spacing_mut().item_spacing = Vec2::new(6.0, 8.0);

                section_label(ui, tr(lang, "검사"));
                ui.horizontal_wrapped(|ui| {
                    // 검사 칩 툴팁(#70): ML 용어 없이 무엇을 걸러내는지 한 줄로.
                    if check_chip_resp(ui, tr(lang, "초점(선명도)"), None, theme::ACCENT, c.use_focus)
                        .on_hover_text(tr(lang, "흐린 사진(핀이 나간 컷)을 걸러냅니다"))
                        .clicked()
                    {
                        c.use_focus = !c.use_focus;
                    }
                    if check_chip_resp(ui, tr(lang, "노출"), None, theme::ACCENT, c.use_exposure)
                        .on_hover_text(tr(lang, "심하게 어둡거나 하얗게 날아간 사진을 걸러냅니다"))
                        .clicked()
                    {
                        c.use_exposure = !c.use_exposure;
                    }
                    if check_chip_resp(ui, tr(lang, "수평 기울기"), None, theme::ACCENT, c.use_tilt)
                        .on_hover_text(tr(lang, "수평이 기울어진 사진을 걸러냅니다"))
                        .clicked()
                    {
                        c.use_tilt = !c.use_tilt;
                    }
                    if check_chip_resp(ui, tr(lang, "미적(구도) AI"), None, theme::ACCENT, c.use_aesthetic)
                        .on_hover_text(tr(lang, "AI가 구도·분위기를 채점해 잘 나온 컷을 고릅니다 (모델 필요)"))
                        .clicked()
                    {
                        c.use_aesthetic = !c.use_aesthetic;
                        if c.use_aesthetic { c.use_personalize = false; }
                    }
                    if check_chip(ui, tr(lang, "내 취향 AI"), None, theme::ACCENT, c.use_personalize) {
                        c.use_personalize = !c.use_personalize;
                        if c.use_personalize { c.use_aesthetic = false; }
                    }
                });
                // 미적 모델 상태는 칩 바로 아래(#70): OPTIONS(고급 접힘) 안에 숨기면 기본
                // 모드에서 미적 AI를 켠 새 설치가 시작 버튼이 왜 비활성인지 알 수 없다.
                if c.use_personalize { self.ui_taste_training(ui); }
                let opt_spec = c.model_spec();
                let opt_model_ok = c.use_aesthetic && Self::model_present(opt_spec);
                if c.use_aesthetic {
                    if opt_model_ok {
                        ui.label(egui::RichText::new(tr(lang, "✓ 미적 모델 준비됨")).font(mono(9.5)).color(theme::ACCENT));
                    } else {
                        // 다운로드 버튼이 없는 빌드에선 '아래 버튼으로'가 막다른 안내(#70) — 문구 분기.
                        ui.label(egui::RichText::new({
                            #[cfg(feature = "model-download")]
                            { tr(lang, "미적 모델 없음 — 아래 버튼으로 받으세요") }
                            #[cfg(not(feature = "model-download"))]
                            { tr(lang, "이 빌드에는 모델 다운로드가 포함되지 않았습니다") }
                        }).font(mono(10.0)).color(theme::WARN));
                        #[cfg(feature = "model-download")]
                        if ui.add(egui::Button::new(
                            egui::RichText::new(format!("  {} ({:.0} MB)  ", tr(lang, "미적 모델 다운로드"), opt_spec.bytes as f64 / 1e6))
                                .color(Color32::from_rgb(0x0a, 0x14, 0x20))
                        ).fill(theme::ACCENT)).clicked() {
                            do_download = Some(opt_spec);
                        }
                    }
                }
                ui.add_space(16.0);

                // ── 고급 옵션 접기(#70) ── 기본 모드는 검사·할당·범위만 보여 진입장벽을 낮춘다.
                // 세부 섹션(OPTIONS·METADATA·DEDUP·AI AXES·DETECT)은 이 줄로 펼치고, 상태는
                // cfg.ai_cull에 저장돼 다음에 열 때 유지된다.
                let fold = egui::Frame::none()
                    .fill(theme::BG1)
                    .stroke(Stroke::new(1.0_f32, theme::LINE2))
                    .rounding(6.0)
                    .inner_margin(egui::Margin::symmetric(10.0, 7.0))
                    .show(ui, |ui| {
                        ui.set_width(inner_w - 20.0);
                        ui.horizontal(|ui| {
                            let arrow = if c.advanced_open { "▾" } else { "▸" };
                            ui.label(egui::RichText::new(format!("{arrow} {}", tr(lang, "고급 옵션"))).font(prop(12.0)).color(theme::INK2));
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.label(egui::RichText::new(tr(lang, "메타 필터·연사·중복·AI 축·검출")).font(mono(9.5)).color(theme::INK4));
                            });
                        });
                    });
                let fold_resp = fold.response.interact(Sense::click());
                if fold_resp.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                if fold_resp.clicked() {
                    c.advanced_open = !c.advanced_open;
                }
                // 접힌 동안에도 켜 둔 고급 옵션(메타 필터·연사·중복·AI 축·검출)은 계속 적용된다 —
                // 보이지 않는 필터로 결과 수가 줄어드는 혼란을 막기 위해 경고 한 줄을 남긴다.
                let adv_active = c.filter_orientation != config::OrientationFilter::Any
                    || c.use_iso_max
                    || c.use_focal_range
                    || c.use_aperture_max
                    || c.use_shutter_min
                    || !c.camera_contains.trim().is_empty()
                    || !c.lens_contains.trim().is_empty()
                    || c.use_burst
                    || c.use_dedup
                    || c.use_genre
                    || c.use_sharp_ai
                    || c.use_face
                    || c.use_object;
                if !c.advanced_open && adv_active {
                    ui.label(egui::RichText::new(tr(lang, "고급 옵션이 적용 중입니다")).font(mono(9.5)).color(theme::WARN));
                }
                ui.add_space(16.0);

                if c.advanced_open {
                // ── OPTIONS ── 켠 검사의 세부값. METADATA와 동일 위계: [이름/토글 | 값].
                if c.use_focus || c.use_exposure || c.use_tilt || c.use_aesthetic || c.use_personalize {
                    section_label(ui, tr(lang, "옵션"));
                }
                egui::Grid::new("aicull_options_grid")
                    .num_columns(2)
                    .min_col_width(140.0)
                    .spacing([14.0, 8.0])
                    .show(ui, |ui| {
                        if c.use_focus {
                            ui.label(egui::RichText::new(tr(lang, "흐림 임계")).font(mono(11.0)).color(theme::INK3));
                            ui.add(egui::Slider::new(&mut c.focus_thresh, 0.2..=0.8).fixed_decimals(2))
                                .on_hover_text(tr(lang, "높일수록 더 엄격하게 흐림으로 판정합니다"));
                            ui.end_row();
                            if check_chip_resp(ui, tr(lang, "AF 측거점만"), None, theme::ACCENT, c.use_af_focus)
                                .on_hover_text(tr(lang, "초점을 사진 전체가 아니라 카메라가 맞춘 AF 지점에서만 봅니다. 합초 AF 지점 기록이 없으면(수동 초점 등) 사진 전체로 봅니다"))
                                .clicked()
                            {
                                c.use_af_focus = !c.use_af_focus;
                            }
                            ui.label("");
                            ui.end_row();
                        }
                        if c.use_exposure {
                            ui.label(egui::RichText::new(tr(lang, "노출 하한")).font(mono(11.0)).color(theme::INK3));
                            ui.add(egui::Slider::new(&mut c.exposure_min, 0.2..=0.9).fixed_decimals(2));
                            ui.end_row();
                        }
                        if c.use_tilt {
                            ui.label(egui::RichText::new(tr(lang, "허용 기울기")).font(mono(11.0)).color(theme::INK3));
                            ui.add(egui::Slider::new(&mut c.tilt_max_deg, 0.5..=10.0).suffix("°").fixed_decimals(1));
                            ui.end_row();
                        }
                        if c.use_personalize {
                            ui.label(tr(lang, "백본"));
                            ui.horizontal(|ui| {
                                for b in ClipIqaBackbone::ALL {
                                    if ui.selectable_label(c.backbone == b, b.label()).clicked() && c.backbone != b {
                                        c.backbone = b;
                                        self.cfg.ai_cull.backbone = b;
                                        self.taste_reset_confirm = false;
                                        self.refresh_taste_summary();
                                    }
                                }
                            });
                            ui.end_row();
                            ui.label(tr(lang, "선택 기준"));
                            ui.horizontal(|ui| {
                                if ui.selectable_label(c.top_n > 0, tr(lang, "상위 N장")).clicked() && c.top_n == 0 { c.top_n = 20; }
                                if ui.selectable_label(c.top_n == 0, tr(lang, "임계값")).clicked() { c.top_n = 0; }
                                if c.top_n > 0 {
                                    ui.add(egui::DragValue::new(&mut c.top_n).range(1..=9999).suffix(tr(lang, "장")));
                                } else { ui.add(egui::Slider::new(&mut c.personalize_min, 0.0..=1.0)); }
                            });
                            ui.end_row();
                            ui.label(tr(lang, "취향 비중"));
                            ui.add(egui::Slider::new(&mut c.personalize_taste_weight, 0.0..=1.0));
                            ui.end_row();
                            ui.label(tr(lang, "반감기 (일)"));
                            ui.horizontal(|ui| {
                                ui.add(egui::DragValue::new(&mut c.personalize_half_life_days).range(0..=3650));
                                ui.label(tr(lang, "0=전체 기억"));
                            });
                            ui.end_row();
                            ui.checkbox(&mut c.personalize_genre_split, tr(lang, "장르별 헤드 분리"));
                            ui.end_row();
                        }
                        if c.use_aesthetic {
                            if check_chip_resp(ui, tr(lang, "⚡ GPU 고속 모드"), None, theme::ACCENT, c.use_gpu)
                                .on_hover_text(tr(lang, "그래픽카드로 미적 채점을 가속합니다"))
                                .clicked()
                            {
                                c.use_gpu = !c.use_gpu;
                            }
                            ui.label("");
                            ui.end_row();
                            if !c.use_gpu {
                                ui.label(egui::RichText::new(tr(lang, "백본")).font(mono(11.0)).color(theme::INK3))
                                    .on_hover_text(tr(lang, "미적 채점에 쓸 AI 모델 — 클수록 정확하지만 느립니다"));
                                ui.horizontal(|ui| {
                                    for b in ClipIqaBackbone::ALL {
                                        let sel = c.backbone == b;
                                        let present = Self::model_present(b.spec());
                                        let col = if present { theme::ACCENT } else { theme::INK3 };
                                        if check_chip(ui, b.label(), None, col, sel) {
                                            c.backbone = b;
                                        }
                                    }
                                });
                                ui.end_row();
                            }
                            if opt_model_ok {
                                ui.label(egui::RichText::new(tr(lang, "선택 기준")).font(mono(11.0)).color(theme::INK3));
                                let topn_sel = if c.top_n > 0 { 0 } else { 1 };
                                if let Some(i) = segmented(
                                    ui,
                                    &[
                                        (tr(lang, "상위 N장"), tr(lang, "최고 점수")),
                                        // 사진가 용어(#70): "P(good) 하한" → "미적 점수 하한".
                                        (tr(lang, "임계값"), tr(lang, "미적 점수 하한")),
                                    ],
                                    topn_sel,
                                ) {
                                    c.top_n = if i == 0 { c.top_n.max(20) } else { 0 };
                                }
                                ui.end_row();
                                if c.top_n > 0 {
                                    ui.label(egui::RichText::new(tr(lang, "최고 N장")).font(mono(11.0)).color(theme::INK3));
                                    ui.add(egui::DragValue::new(&mut c.top_n).range(1..=9999).suffix(tr(lang, "장")));
                                } else {
                                    // 라벨은 짧게 유지(P(good) ≥), 뜻은 툴팁으로(#70).
                                    ui.label(egui::RichText::new(tr(lang, "P(good) ≥")).font(mono(11.0)).color(theme::INK3));
                                    ui.add(egui::Slider::new(&mut c.aesthetic_min, 0.1..=0.9).fixed_decimals(2))
                                        .on_hover_text(tr(lang, "AI 미적 점수(0~1) 하한 — 이보다 낮으면 탈락합니다"));
                                }
                                ui.end_row();
                            }
                        }
                    });
                ui.add_space(16.0);

                // ── METADATA FILTER (Tier1, 모델 불필요) ── 2열 Grid로 줄맞춤:
                //   왼쪽=항목 토글/이름, 오른쪽=값/콤보. 값들이 같은 x에서 시작해 정렬된다(#53).
                section_label(ui, tr(lang, "메타 필터"));
                let all_label = tr(lang, "(전체)");
                egui::Grid::new("aicull_meta_grid")
                    .num_columns(2)
                    .min_col_width(140.0)
                    .spacing([14.0, 8.0])
                    .show(ui, |ui| {
                        // 방향(택1).
                        ui.label(egui::RichText::new(tr(lang, "방향")).font(mono(11.0)).color(theme::INK3));
                        ui.horizontal(|ui| {
                            for (lbl, o) in [
                                (tr(lang, "전체"), config::OrientationFilter::Any),
                                (tr(lang, "세로"), config::OrientationFilter::Portrait),
                                (tr(lang, "가로"), config::OrientationFilter::Landscape),
                            ] {
                                if check_chip(ui, lbl, None, theme::ACCENT, c.filter_orientation == o) {
                                    c.filter_orientation = o;
                                }
                            }
                        });
                        ui.end_row();
                        // ISO 상한.
                        if check_chip(ui, tr(lang, "ISO 상한"), None, theme::ACCENT, c.use_iso_max) {
                            c.use_iso_max = !c.use_iso_max;
                        }
                        if c.use_iso_max {
                            ui.add(egui::DragValue::new(&mut c.iso_max).range(50..=409600).speed(50));
                        } else {
                            ui.label("");
                        }
                        ui.end_row();
                        // 초점거리(범위).
                        if check_chip(ui, tr(lang, "초점거리"), None, theme::ACCENT, c.use_focal_range) {
                            c.use_focal_range = !c.use_focal_range;
                        }
                        if c.use_focal_range {
                            ui.horizontal(|ui| {
                                ui.add(egui::DragValue::new(&mut c.focal_min_mm).range(0.0..=2000.0).suffix("mm"));
                                ui.label(egui::RichText::new("~").color(theme::INK3));
                                ui.add(egui::DragValue::new(&mut c.focal_max_mm).range(0.0..=2000.0).suffix("mm"));
                            });
                        } else {
                            ui.label("");
                        }
                        ui.end_row();
                        // 조리개 상한.
                        if check_chip(ui, tr(lang, "조리개 ≤"), None, theme::ACCENT, c.use_aperture_max) {
                            c.use_aperture_max = !c.use_aperture_max;
                        }
                        if c.use_aperture_max {
                            ui.add(egui::DragValue::new(&mut c.aperture_max).range(0.7..=32.0).speed(0.1).prefix("f/"));
                        } else {
                            ui.label("");
                        }
                        ui.end_row();
                        // 셔터 하한.
                        if check_chip(ui, tr(lang, "셔터 하한"), None, theme::ACCENT, c.use_shutter_min) {
                            c.use_shutter_min = !c.use_shutter_min;
                        }
                        if c.use_shutter_min {
                            ui.horizontal(|ui| {
                                let mut denom = (1.0 / c.shutter_min_secs.max(1e-6)).round() as u32;
                                if ui.add(egui::DragValue::new(&mut denom).range(1..=8000).prefix("1/")).changed() {
                                    c.shutter_min_secs = 1.0 / denom.max(1) as f32;
                                }
                                ui.label(egui::RichText::new(tr(lang, "초 (손떨림)")).font(mono(9.0)).color(theme::INK4));
                            });
                        } else {
                            ui.label("");
                        }
                        ui.end_row();
                        // 카메라/렌즈는 현재 폴더에 실재하는 값에서 고른다(#51). "(전체)"=필터 없음.
                        for (id, label, opts, val) in [
                            ("cull_camera_sel", tr(lang, "카메라"), &cull_cameras, &mut c.camera_contains),
                            ("cull_lens_sel", tr(lang, "렌즈"), &cull_lenses, &mut c.lens_contains),
                        ] {
                            ui.label(egui::RichText::new(label).font(mono(11.0)).color(theme::INK3));
                            let shown = if val.trim().is_empty() { all_label } else { val.as_str() };
                            egui::ComboBox::from_id_salt(id)
                                .selected_text(egui::RichText::new(shown).font(mono(11.0)))
                                .width(300.0)
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(val, String::new(), all_label);
                                    for opt in opts {
                                        ui.selectable_value(val, opt.clone(), opt.as_str());
                                    }
                                });
                            ui.end_row();
                        }
                    });
                if cull_meta_loading {
                    ui.label(egui::RichText::new(tr(lang, "메타 수집 중… (잠시 후 목록이 채워집니다)")).font(mono(9.0)).color(theme::INK4));
                }
                ui.add_space(16.0);

                // ── DEDUP / BEST-OF (Tier2+3a) ── METADATA와 동일 위계: [토글 | 값(오른쪽)].
                section_label(ui, tr(lang, "중복 정리"));
                egui::Grid::new("aicull_dedup_grid")
                    .num_columns(2)
                    .min_col_width(140.0)
                    .spacing([14.0, 8.0])
                    .show(ui, |ui| {
                        if check_chip_resp(ui, tr(lang, "연사 베스트-N"), None, theme::ACCENT, c.use_burst)
                            .on_hover_text(tr(lang, "짧은 간격으로 찍힌 연사를 묶어 그룹당 베스트 N장만 남깁니다"))
                            .clicked()
                        {
                            c.use_burst = !c.use_burst;
                        }
                        if c.use_burst {
                            ui.horizontal(|ui| {
                                ui.label(egui::RichText::new(tr(lang, "간격 ≤")).font(mono(11.0)).color(theme::INK3));
                                ui.add(egui::DragValue::new(&mut c.burst_gap_secs).range(1..=30).suffix(tr(lang, "초")));
                                ui.add_space(10.0);
                                ui.label(egui::RichText::new(tr(lang, "그룹당")).font(mono(11.0)).color(theme::INK3));
                                ui.add(egui::DragValue::new(&mut c.burst_keep).range(1..=20).suffix(tr(lang, "장")));
                            });
                        } else {
                            ui.label("");
                        }
                        ui.end_row();
                        if check_chip_resp(ui, tr(lang, "시각적 중복 묶기"), None, theme::ACCENT, c.use_dedup)
                            .on_hover_text(tr(lang, "거의 같은 장면을 묶어 베스트만 남깁니다"))
                            .clicked()
                        {
                            c.use_dedup = !c.use_dedup;
                        }
                        if c.use_dedup {
                            ui.horizontal(|ui| {
                                // 사진가 용어(#70): "해밍 ≤" → "차이 허용 ≤" (dHash 해밍거리).
                                ui.label(egui::RichText::new(tr(lang, "차이 허용 ≤")).font(mono(11.0)).color(theme::INK3));
                                ui.add(egui::DragValue::new(&mut c.dedup_hamming).range(2..=16));
                                ui.add_space(10.0);
                                ui.label(egui::RichText::new(tr(lang, "클러스터당")).font(mono(11.0)).color(theme::INK3));
                                ui.add(egui::DragValue::new(&mut c.dedup_keep).range(1..=20).suffix(tr(lang, "장")));
                            });
                        } else {
                            ui.label("");
                        }
                        ui.end_row();
                    });
                if c.use_burst || c.use_dedup {
                    ui.label(egui::RichText::new(tr(lang, "그룹 내 베스트는 점수(미적>선명도) 기준 선택")).font(mono(9.0)).color(theme::INK4));
                }
                ui.add_space(16.0);

                // ── AI AXES ── 장르=YuNet, AI 선명도=CLIP sharp. [토글 | 값] 위계 통일.
                // (커스텀 프롬프트는 텍스트 인코더 필요로 메뉴 제외 — #53. config 필드는 유지.)
                section_label(ui, tr(lang, "AI 축"));
                egui::Grid::new("aicull_aiaxes_grid")
                    .num_columns(2)
                    .min_col_width(140.0)
                    .spacing([14.0, 8.0])
                    .show(ui, |ui| {
                        if check_chip(ui, tr(lang, "장르 픽"), None, theme::ACCENT, c.use_genre) {
                            c.use_genre = !c.use_genre;
                        }
                        if c.use_genre {
                            let gsel = if c.genre_portrait { 0 } else { 1 };
                            if let Some(i) = segmented(
                                ui,
                                &[
                                    (tr(lang, "인물"), tr(lang, "얼굴 있음")),
                                    (tr(lang, "풍경"), tr(lang, "얼굴 없음")),
                                ],
                                gsel,
                            ) {
                                c.genre_portrait = i == 0;
                            }
                        } else {
                            ui.label("");
                        }
                        ui.end_row();
                        if check_chip(ui, tr(lang, "AI 선명도"), None, theme::ACCENT, c.use_sharp_ai) {
                            c.use_sharp_ai = !c.use_sharp_ai;
                        }
                        if c.use_sharp_ai {
                            ui.horizontal(|ui| {
                                ui.label(egui::RichText::new(tr(lang, "P(sharp) ≥")).font(mono(11.0)).color(theme::INK3));
                                ui.add(egui::Slider::new(&mut c.sharp_min, 0.1..=0.9).fixed_decimals(2));
                            });
                        } else {
                            ui.label("");
                        }
                        ui.end_row();
                    });
                if c.use_genre {
                    ui.label(egui::RichText::new(tr(lang, "장르 픽: 얼굴 검출(YuNet) 기반")).font(mono(9.0)).color(theme::INK4));
                }
                if c.use_sharp_ai {
                    if !Self::model_present(config::CLIP_AXES_MODEL) {
                        ui.label(egui::RichText::new({
                            #[cfg(feature = "model-download")]
                            { tr(lang, "CLIP 다축 모델(89MB) 없음 — 아래 버튼으로 받으세요") }
                            #[cfg(not(feature = "model-download"))]
                            { tr(lang, "이 빌드에는 모델 다운로드가 포함되지 않았습니다") }
                        }).font(mono(10.0)).color(theme::WARN));
                        #[cfg(feature = "model-download")]
                        if ui.add(egui::Button::new(
                            egui::RichText::new(format!("  {} (CLIP 다축 89MB)  ", tr(lang, "AI 선명도 모델 다운로드")))
                                .color(Color32::from_rgb(0x0a, 0x14, 0x20))
                        ).fill(theme::ACCENT)).clicked() {
                            do_download = Some(config::CLIP_AXES_MODEL);
                        }
                    } else {
                        ui.label(egui::RichText::new(tr(lang, "✓ CLIP 다축 모델 준비됨")).font(mono(10.0)).color(theme::ACCENT));
                    }
                }
                ui.add_space(16.0);

                // ── DETECT ── 얼굴(YuNet)·객체(YOLOv10n) 실동작.
                // (눈 뜬 컷은 눈감음 분류기가 필요해 메뉴에서 제외 — #53. config 필드는 유지.)
                section_label(ui, tr(lang, "검출"));
                egui::Grid::new("aicull_detect_grid")
                    .num_columns(2)
                    .min_col_width(140.0)
                    .spacing([14.0, 8.0])
                    .show(ui, |ui| {
                        if check_chip(ui, tr(lang, "얼굴 있는 컷만"), None, theme::ACCENT, c.use_face) {
                            c.use_face = !c.use_face;
                        }
                        ui.label("");
                        ui.end_row();
                        if check_chip(ui, tr(lang, "객체 포함"), None, theme::ACCENT, c.use_object) {
                            c.use_object = !c.use_object;
                        }
                        if c.use_object {
                            ui.horizontal(|ui| {
                                ui.add(egui::TextEdit::singleline(&mut c.object_class).desired_width(120.0).hint_text(tr(lang, "person")));
                                // 클래스 해석 결과 안내.
                                match rawblow_core::object_detect::coco_index(&c.object_class) {
                                    Some(idx) => {
                                        ui.label(egui::RichText::new(trf(lang, "→ {}", &[rawblow_core::object_detect::COCO_NAMES[idx as usize]])).font(mono(9.5)).color(theme::INK4));
                                    }
                                    None => {
                                        // 사진가 용어(#70): "COCO 클래스명" → 예시가 있는 안내.
                                        ui.label(egui::RichText::new(tr(lang, "객체 이름(영문) — 예: person, dog")).font(mono(9.0)).color(theme::WARN));
                                    }
                                }
                            });
                        } else {
                            ui.label("");
                        }
                        ui.end_row();
                    });
                if c.use_object && !Self::model_present(config::OBJECT_MODEL) {
                    ui.label(egui::RichText::new({
                        #[cfg(feature = "model-download")]
                        { tr(lang, "객체 모델(YOLOv10n, 9MB) 없음 — 아래 버튼으로 받으세요") }
                        #[cfg(not(feature = "model-download"))]
                        { tr(lang, "이 빌드에는 모델 다운로드가 포함되지 않았습니다") }
                    }).font(mono(10.0)).color(theme::WARN));
                    #[cfg(feature = "model-download")]
                    if ui.add(egui::Button::new(
                        egui::RichText::new(format!("  {} (YOLOv10n 9MB)  ", tr(lang, "객체 모델 다운로드")))
                            .color(Color32::from_rgb(0x0a, 0x14, 0x20))
                    ).fill(theme::ACCENT)).clicked() {
                        do_download = Some(config::OBJECT_MODEL);
                    }
                } else if c.use_object {
                    ui.label(egui::RichText::new(tr(lang, "✓ 객체 모델 준비됨 (YOLOv10n)")).font(mono(10.0)).color(theme::ACCENT));
                }
                // 얼굴 모델 상태(장르·얼굴 공용). 없으면 다운로드 버튼.
                if (c.use_face || c.use_genre) && !Self::model_present(config::FACE_MODEL) {
                    ui.label(egui::RichText::new({
                        #[cfg(feature = "model-download")]
                        { tr(lang, "얼굴 모델(YuNet, 0.2MB) 없음 — 아래 버튼으로 받으세요") }
                        #[cfg(not(feature = "model-download"))]
                        { tr(lang, "이 빌드에는 모델 다운로드가 포함되지 않았습니다") }
                    }).font(mono(10.0)).color(theme::WARN));
                    #[cfg(feature = "model-download")]
                    if ui.add(egui::Button::new(
                        egui::RichText::new(format!("  {} (YuNet 0.2MB)  ", tr(lang, "얼굴 모델 다운로드")))
                            .color(Color32::from_rgb(0x0a, 0x14, 0x20))
                    ).fill(theme::ACCENT)).clicked() {
                        do_download = Some(config::FACE_MODEL);
                    }
                } else if c.use_face || c.use_genre {
                    ui.label(egui::RichText::new(tr(lang, "✓ 얼굴 모델 준비됨 (YuNet)")).font(mono(10.0)).color(theme::ACCENT));
                }
                ui.add_space(16.0);
                } // if c.advanced_open — 고급 옵션 접기 끝(#70)

                if !c.any_enabled() {
                    ui.label(egui::RichText::new(tr(lang, "검사 항목을 하나 이상 켜세요.")).font(mono(10.0)).color(theme::WARN));
                }
                ui.add_space(16.0);

                section_label(ui, tr(lang, "결과 지정"));
                let tgt_sel = match c.target {
                    AiCullTarget::Label => 0,
                    AiCullTarget::Stars => 1,
                    AiCullTarget::Tag => 2,
                };
                if let Some(i) = segmented(
                    ui,
                    &[
                        (tr(lang, "선택"), tr(lang, "Pick / Reject")),
                        (tr(lang, "별점"), tr(lang, "높음 / 낮음")),
                        (tr(lang, "색 태그"), tr(lang, "두 색")),
                    ],
                    tgt_sel,
                ) {
                    c.target = match i {
                        0 => AiCullTarget::Label,
                        1 => AiCullTarget::Stars,
                        _ => AiCullTarget::Tag,
                    };
                }
                ui.add_space(8.0);
                match c.target {
                    AiCullTarget::Label => {
                        ui.label(egui::RichText::new(tr(lang, "좋음 → 선택(Pick) · 탈락 → 제외(Reject)")).font(mono(10.5)).color(theme::INK4));
                    }
                    AiCullTarget::Stars => {
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new(tr(lang, "좋음")).font(mono(11.0)).color(theme::INK3));
                            ui.add(egui::Slider::new(&mut c.good_stars, 0..=5).suffix("★"));
                        });
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new(tr(lang, "탈락")).font(mono(11.0)).color(theme::INK3));
                            ui.add(egui::Slider::new(&mut c.bad_stars, 0..=5).suffix("★"));
                        });
                    }
                    AiCullTarget::Tag => {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(egui::RichText::new(tr(lang, "좋음")).font(mono(11.0)).color(theme::INK3));
                            for t in ColorTag::ALL {
                                if check_chip(ui, " ", None, tag_col(t), c.good_tag == t) {
                                    c.good_tag = t;
                                }
                            }
                        });
                        ui.horizontal_wrapped(|ui| {
                            ui.label(egui::RichText::new(tr(lang, "탈락")).font(mono(11.0)).color(theme::INK3));
                            for t in ColorTag::ALL {
                                if check_chip(ui, " ", None, tag_col(t), c.bad_tag == t) {
                                    c.bad_tag = t;
                                }
                            }
                        });
                    }
                }
                ui.add_space(16.0);

                section_label(ui, tr(lang, "범위"));
                let scope_sel = if c.scope_all { 0 } else { 1 };
                let all_lbl = trf(lang, "{} 항목", &[&total_items.to_string()]);
                let filt_lbl = trf(lang, "{} 항목", &[&filtered_count.to_string()]);
                if let Some(i) = segmented(
                    ui,
                    &[
                        (tr(lang, "전체"), all_lbl.as_str()),
                        (tr(lang, "현재 필터"), filt_lbl.as_str()),
                    ],
                    scope_sel,
                ) {
                    c.scope_all = i == 0;
                }
                // 읽기 전용(프로텍트)만(#138): 보기 필터 토글일 뿐 — 컬링 시작·범위 계산·다른 옵션은 그대로.
                ui.horizontal_wrapped(|ui| {
                    if check_chip_resp(ui, tr(lang, "읽기 전용(프로텍트)만"), None, theme::ACCENT, protected_on)
                        .on_hover_text(tr(lang, "니콘 바디 프로텍트(파일 읽기 전용)만 보여 줍니다"))
                        .clicked()
                    {
                        toggle_protected = true;
                    }
                });

                                    }); // body inner Frame
                            }); // body ScrollArea
                        hline_full(ui);
                        // ── FOOTER (고정) ── 전송 다이얼로그와 동일: 통계 + 시작/취소가 항상 보임.
                        let count = if c.scope_all { total_items } else { filtered_count };
                        // 모드별 대략 처리량(디코드 병목이라 미적 GPU/CPU 차이는 작다).
                        let rate = if c.use_aesthetic {
                            if c.use_gpu { "~100장/초 내외 (GPU)" } else { "~90장/초 내외 (CPU)" }
                        } else {
                            "~200장/초+ (모델 불필요·가장 빠름)"
                        };
                        egui::Frame::none()
                            .fill(theme::BG1)
                            .rounding(egui::Rounding { nw: 0.0, ne: 0.0, sw: 10.0, se: 10.0 })
                            .inner_margin(egui::Margin::symmetric(22.0, 14.0))
                            .show(ui, |ui| {
                                ui.set_width(inner_w);
                                ui.horizontal(|ui| {
                                    ui.label(egui::RichText::new(tr(lang, "분석 대상")).font(prop(10.0)).color(theme::INK3));
                                    ui.add_space(8.0);
                                    ui.label(egui::RichText::new(count.to_string()).font(mono(13.0)).color(theme::ACCENT));
                                    ui.label(egui::RichText::new(tr(lang, "장")).font(mono(10.0)).color(theme::INK3));
                                    ui.add_space(8.0);
                                    ui.label(egui::RichText::new(tr(lang, rate)).font(mono(9.5)).color(theme::INK4));
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        let aesthetic_blocks = c.use_aesthetic && !Self::model_present(c.model_spec());
                                        let face_blocks = (c.use_face || c.use_genre) && !Self::model_present(config::FACE_MODEL);
                                        let sharp_blocks = c.use_sharp_ai && !Self::model_present(config::CLIP_AXES_MODEL);
                                        let object_blocks = c.use_object
                                            && (!Self::model_present(config::OBJECT_MODEL)
                                                || rawblow_core::object_detect::coco_index(&c.object_class).is_none());
                                        let personalize_blocks = c.use_personalize && !self.taste_summary.as_ref().is_some_and(|s|
                                            cfg!(feature = "ai") && s.embed_model_ready && (s.trained_at_secs.is_some() || s.has_coldstart));
                                        let can_start = !personalize_blocks && c.any_enabled() && count > 0 && !aesthetic_blocks && !face_blocks && !sharp_blocks && !object_blocks;
                                        if ui.add_enabled(can_start, egui::Button::new(egui::RichText::new(format!("  {}  ", tr(lang, "컬링 시작"))).color(Color32::from_rgb(0x0a, 0x14, 0x20))).fill(theme::ACCENT)).clicked() {
                                            do_start = true;
                                        }
                                        ui.add_space(8.0);
                                        if toggle_btn(ui, tr(lang, "취소"), false).clicked() {
                                            do_cancel = true;
                                        }
                                        ui.add_space(5.0);
                                        kbd(ui, "Esc");
                                    });
                                });
                                // 처리량 각주(#70): 위 수치는 모델·모드 기준의 대략치일 뿐임을 명시.
                                ui.label(egui::RichText::new(tr(lang, "실제 속도는 디코딩·디스크 속도에 따라 다릅니다")).font(mono(8.5)).color(theme::INK4));
                            });
                    }); // card Frame
            }); // card Area

        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            do_cancel = true;
        }
        // 편집한 설정은 매 프레임 cfg에 반영(영속화는 시작/취소 시).
        self.cfg.ai_cull = c;
        if toggle_protected {
            self.apply_protected_filter(!self.protected_only);
        }
        if do_cancel || do_start || do_download.is_some() {
            self.taste_summary = None;
            self.taste_reset_confirm = false;
        }
        if do_cancel {
            let _ = config::save(&self.cfg);
            self.ai_cull_open = false;
        } else if do_start {
            let _ = config::save(&self.cfg);
            self.ai_cull_open = false;
            self.start_ai_cull();
        } else if let Some(spec) = do_download {
            let _ = config::save(&self.cfg);
            self.ai_cull_open = false;
            #[cfg(feature = "model-download")]
            {
                let label = if spec.file == config::FACE_MODEL.file {
                    tr(lang, "YuNet (얼굴)").to_string()
                } else if spec.file == config::CLIP_AXES_MODEL.file {
                    tr(lang, "CLIP 다축 (AI 선명도)").to_string()
                } else if spec.file == config::OBJECT_MODEL.file {
                    tr(lang, "YOLOv10n (객체)").to_string()
                } else if self.cfg.ai_cull.use_gpu {
                    tr(lang, "RN50 (GPU 고속)").to_string()
                } else {
                    self.cfg.ai_cull.backbone.label().to_string()
                };
                self.start_model_download(spec, label);
            }
            #[cfg(not(feature = "model-download"))]
            let _ = spec;
        }
    }

    /// 모델 복사본이 차지할 메모리(~2GB 예산)와 논리 코어 수로 워커 풀 크기를 정한다.
    /// 각 워커는 자기 ONNX 세션(intra=1)을 들고 디코딩+채점을 병렬 수행한다.
    pub(super) fn cull_worker_count(model_bytes: Option<u64>) -> usize {
        let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
        let cap = match model_bytes {
            Some(sz) if sz > 0 => (2_000_000_000u64 / sz).max(1) as usize,
            _ => usize::MAX, // CV 전용(모델 없음)은 메모리 부담 작음 → 코어 수만 제한.
        };
        cores.min(cap).clamp(1, 12)
    }

    /// AI 컬링 채점을 백그라운드 **워커 풀**에서 시작(#50). 각 항목을 작은 해상도로 디코딩해
    /// 노출·초점·기울기를 채점하고(AF 옵션 시 합초 측거점 영역), `ai`+모델이 있으면 CLIP-IQA
    /// 미적 점수도 낸다. 워커마다 자기 세션(intra=1)을 써서 코어를 꽉 채우는 게 최고 처리량
    /// (M1 Max 실측: ViT-B/32 55→190 img/s, ViT-L/14 5.6→12.5 img/s). 진행률은 원자 카운터로.
    pub(super) fn start_ai_cull(&mut self) {
        let cfg = self.cfg.ai_cull.clone();
        let personal = cfg.use_personalize;
        let backbone = cfg.personalize_backbone();
        let prior = personal.then(|| load_prior(&backbone)).flatten();
        let taste_model = personal.then(|| {
            TasteModel::load(&TasteModel::default_path(&backbone), &backbone).ok().or_else(|| {
                TasteModel::train(&[], backbone.clone(), 0, Some(prior.as_ref()?), &cfg.personalize_train_config()).ok()
            })
        }).flatten();
        let fusion = cfg.personalize_fusion_config();
        let make_extra = move |q: &rawblow_core::quality::QualityReport, dh, path: &Path, need_meta| {
            let mut extra = cull_extra(q, dh, path, need_meta);
            if personal {
                extra.taste_score = q.aesthetic;
                extra.fused_score = q.aesthetic.map(|_| personalize::fuse_score(q.aesthetic, q, &fusion));
            }
            extra
        };
        let mut criteria = cfg.criteria();
        let use_af = cfg.use_af_focus && cfg.use_focus;
        // top_n: 미적 채점 대상과 캐시 재사용 판단(점수가 필요한 컷인지)에 쓴다.
        let top_n = cfg.top_n;
        let targets: Vec<(usize, PathBuf)> = if cfg.scope_all {
            self.items.iter().enumerate().map(|(i, it)| (i, it.entry.display.clone())).collect()
        } else {
            self.filtered().into_iter().map(|r| (r, self.items[r].entry.display.clone())).collect()
        };
        let total = targets.len();

        // 미적 모델: GPU 모드면 RN50 fp32 + CoreML/WebGPU, 아니면 선택 백본 int8 + CPU.
        let spec = cfg.model_spec();
        #[cfg(feature = "ai")]
        let model_path: Option<PathBuf> =
            if !personal && cfg.use_aesthetic && Self::model_present(spec) { Some(Self::model_path(spec)) } else { None };
        #[cfg(not(feature = "ai"))]
        let model_path: Option<PathBuf> = None;

        // 모델 파일이 없으면 미적 판정을 꺼 둔다(오판 방지).
        if model_path.is_none() {
            criteria.use_aesthetic = false;
        }

        // 얼굴 검출(YuNet): "얼굴 있는 컷"·"장르 인물/풍경"에 필요. 모델 없으면 비활성(오판 방지).
        #[cfg(feature = "ai")]
        let face_model_path: Option<PathBuf> = if (cfg.use_face || cfg.use_genre)
            && Self::model_present(config::FACE_MODEL)
        {
            Some(Self::model_path(config::FACE_MODEL))
        } else {
            None
        };
        #[cfg(not(feature = "ai"))]
        let face_model_path: Option<PathBuf> = None;
        let need_face = face_model_path.is_some();

        // CLIP 다축(AI 선명도): sharp 축 사용. 모델 없으면 비활성.
        #[cfg(feature = "ai")]
        let axes_model_path: Option<PathBuf> = if cfg.use_sharp_ai
            && Self::model_present(config::CLIP_AXES_MODEL)
        {
            Some(Self::model_path(config::CLIP_AXES_MODEL))
        } else {
            None
        };
        #[cfg(not(feature = "ai"))]
        let axes_model_path: Option<PathBuf> = None;
        let need_sharp = axes_model_path.is_some();

        // 객체 검출(YOLO): "객체 포함". 클래스 텍스트를 COCO 인덱스로 해석, 모델·인덱스 둘 다 있어야.
        #[cfg(feature = "ai")]
        let object_class_idx: Option<u8> =
            if cfg.use_object { rawblow_core::object_detect::coco_index(&cfg.object_class) } else { None };
        #[cfg(not(feature = "ai"))]
        let object_class_idx: Option<u8> = None;
        #[cfg(feature = "ai")]
        let object_model_path: Option<PathBuf> = if cfg.use_object
            && object_class_idx.is_some()
            && Self::model_present(config::OBJECT_MODEL)
        {
            Some(Self::model_path(config::OBJECT_MODEL))
        } else {
            None
        };
        #[cfg(not(feature = "ai"))]
        let object_model_path: Option<PathBuf> = None;
        let need_object = object_model_path.is_some();
        // 디코드 해상도는 실제로 돌릴 검사(모델이 있는 검출기 포함)에 맞춘다 — cull_decode_edge.
        let cull_edge = cull_decode_edge(cfg.use_focus || personal, cfg.use_tilt, need_face, need_sharp, need_object);
        // GPU 모드: CoreML/WebGPU EP, intra 무관. 워커는 동시 세션으로 GPU 처리량을 채운다(메모리 ≈ N×모델).
        // CPU 모드: intra=1 세션을 코어 수만큼.
        let use_gpu = cfg.use_gpu && model_path.is_some();
        #[cfg(feature = "ai")]
        let accel = if use_gpu { rawblow_core::quality::Accel::Gpu } else { rawblow_core::quality::Accel::Cpu };
        #[cfg(feature = "ai")]
        let intra = if use_gpu { None } else { Some(1usize) };
        let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
        let embed_path = personal.then(|| embed_model_existing_path(&backbone)).flatten();
        let model_bytes = embed_path.as_ref().or(model_path.as_ref()).and_then(|p| std::fs::metadata(p).ok().map(|m| m.len()));
        // GPU는 한 워커가 chunk를 모아 배치 추론, CPU는 1장씩.
        // **WebGPU(Windows)는 동시 세션이 크래시**('command encoder already encoding')하므로 워커들이
        // 세션 하나를 공유(Mutex가 추론을 직렬화, 디코드+CV는 병렬). CoreML(mac)은 동시 세션 OK라 워커별.
        let share_session = (use_gpu && cfg!(target_os = "windows")) || std::env::var("RB_SHARE").is_ok();
        let batch_size = if use_gpu { if share_session { 32 } else { 8 } } else { 1usize };
        let n_workers = if use_gpu {
            if share_session {
                // WebGPU 공유 세션: 워커는 디코드+CV 병렬화용(추론은 1세션에 직렬). 코어만큼
                // (세션은 1개라 메모리 부담 없음).
                cores.min(8).min(total.max(1))
            } else {
                // CoreML 동시 세션(실측 8워커×배치8 ≈ 421 img/s). 워커마다 모델 사본을 들므로
                // cull_worker_count로 메모리(~2GB 예산)를 존중하고, GPU 경합 방지로 8 상한·배치 수 상한.
                let batches = total.div_ceil(batch_size);
                Self::cull_worker_count(model_bytes).min(8).min(batches.max(1))
            }
        } else {
            Self::cull_worker_count(model_bytes).min(total.max(1))
        };

        // 공유 세션 모드: 모델을 한 번만 로드해 모든 워커가 Arc로 공유(WebGPU 동시성 크래시 방지).
        #[cfg(feature = "ai")]
        let shared_model: Option<std::sync::Arc<rawblow_core::quality::AestheticModel>> = if share_session {
            model_path
                .as_ref()
                .and_then(|p| rawblow_core::quality::AestheticModel::load_tuned(p, accel, intra).ok())
                .map(std::sync::Arc::new)
        } else {
            None
        };

        let (tx, rx) = crossbeam_channel::bounded::<AiCullMsg>(1);
        let cancel = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(AtomicUsize::new(0));
        let next = Arc::new(AtomicUsize::new(0));
        let results = std::sync::Arc::new(std::sync::Mutex::new(
            Vec::<(usize, Verdict, Option<f32>)>::with_capacity(total),
        ));
        // 그룹 컬링(메타·연사·중복) 부가정보. 필요할 때만 EXIF/dHash를 수집(없으면 비용 0).
        let extras = std::sync::Arc::new(std::sync::Mutex::new(
            std::collections::HashMap::<usize, CullExtra>::with_capacity(total),
        ));
        let need_dhash = cfg.use_dedup;
        let need_meta = cfg.use_burst
            || cfg.filter_orientation != config::OrientationFilter::Any
            || cfg.use_iso_max
            || cfg.use_focal_range
            || cfg.use_aperture_max
            || cfg.use_shutter_min
            || !cfg.camera_contains.trim().is_empty()
            || !cfg.lens_contains.trim().is_empty();
        let targets = std::sync::Arc::new(targets);

        // 캐시 서명: 검사 신호 + AF + 디코드 해상도 + 모델 식별자(임계값은 제외 → 임계만 바꿔
        // 재실행 시 전부 적중). 모델 미사용이면 "none".
        let model_id: String = if cfg.use_aesthetic { spec.file.to_string() } else { "none".into() };
        let sig: u64 = {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            CULL_SIG_EPOCH.hash(&mut h);
            (criteria.use_focus, criteria.use_exposure, criteria.use_tilt, use_af, cull_edge).hash(&mut h);
            if use_af {
                AF_FOCUS_EPOCH.hash(&mut h);
            }
            model_id.hash(&mut h);
            if personal {
                (personal, backbone.id_str(), taste_model.as_ref().map(|m| m.trained_at_secs),
                    cfg.personalize_taste_weight.to_bits()).hash(&mut h);
                // Distinguish successive models saved within the same second, including cold-start updates.
                for path in [Some(TasteModel::default_path(&backbone)), coldstart_prior_path(&backbone)] {
                    path.and_then(|p| std::fs::metadata(p).ok()?.modified().ok()).hash(&mut h);
                }
            }
            // 얼굴·sharp·객체 검사 여부는 보고서를 바꾸므로 캐시 네임스페이스를 분리한다.
            need_face.hash(&mut h);
            need_sharp.hash(&mut h);
            (need_object, object_class_idx).hash(&mut h);
            h.finish()
        };
        let cache = self.cull_cache.clone();
        let cache_hits = Arc::new(AtomicUsize::new(0));

        #[cfg(feature = "ai")]
        let taste_model = taste_model.map(Arc::new);
        #[cfg(feature = "ai")]
        let prior = prior.map(Arc::new);
        let mut handles = Vec::with_capacity(n_workers);
        for _ in 0..n_workers {
            let targets = targets.clone();
            let next = next.clone();
            let progress = progress.clone();
            let cancel_w = cancel.clone();
            let results = results.clone();
            let extras = extras.clone();
            let cache = cache.clone();
            let cache_hits = cache_hits.clone();
            #[cfg(feature = "ai")]
            let model_path = model_path.clone();
            #[cfg(feature = "ai")]
            let shared_model = shared_model.clone();
            #[cfg(feature = "ai")]
            let face_model_path = face_model_path.clone();
            #[cfg(feature = "ai")]
            let axes_model_path = axes_model_path.clone();
            #[cfg(feature = "ai")]
            let object_model_path = object_model_path.clone();
            let make_extra = make_extra.clone();
            #[cfg(feature = "ai")]
            let taste_model = taste_model.clone();
            #[cfg(feature = "ai")]
            let prior = prior.clone();
            #[cfg(feature = "ai")]
            let source = taste_model.as_ref().map(|_| PhotoEmbeddings::new(backbone.clone()));
            handles.push(std::thread::spawn(move || {
                // 공유 세션 모드면 Arc 클론, 아니면 워커 전용 세션 로드(CPU=intra1, CoreML=동시).
                // 로드 실패 시 CV-only 폴백.
                #[cfg(feature = "ai")]
                let model: Option<std::sync::Arc<rawblow_core::quality::AestheticModel>> = if share_session {
                    shared_model
                } else {
                    model_path
                        .as_ref()
                        .and_then(|p| rawblow_core::quality::AestheticModel::load_tuned(p, accel, intra).ok())
                        .map(std::sync::Arc::new)
                };
                // 얼굴 모델은 가벼워 워커별 CPU 로드(YuNet ~232KB). 로드 실패면 얼굴 검사 생략.
                #[cfg(feature = "ai")]
                let face_model: Option<std::sync::Arc<rawblow_core::face_detect::FaceModel>> = face_model_path
                    .as_ref()
                    .and_then(|p| rawblow_core::face_detect::FaceModel::load(p).ok())
                    .map(std::sync::Arc::new);
                // CLIP 다축 모델(AI 선명도). 워커별 CPU 로드. 실패면 sharp 검사 생략.
                #[cfg(feature = "ai")]
                let axes_model: Option<std::sync::Arc<rawblow_core::axes::AxesModel>> = axes_model_path
                    .as_ref()
                    .and_then(|p| rawblow_core::axes::AxesModel::load(p).ok())
                    .map(std::sync::Arc::new);
                // YOLO 객체 모델(객체 포함). 워커별 CPU 로드. 실패면 객체 검사 생략.
                #[cfg(feature = "ai")]
                let object_model: Option<std::sync::Arc<rawblow_core::object_detect::ObjectModel>> = object_model_path
                    .as_ref()
                    .and_then(|p| rawblow_core::object_detect::ObjectModel::load(p).ok())
                    .map(std::sync::Arc::new);
                loop {
                    if cancel_w.load(Ordering::Relaxed) {
                        break;
                    }
                    let start = next.fetch_add(batch_size, Ordering::Relaxed);
                    if start >= targets.len() {
                        break;
                    }
                    let end = (start + batch_size).min(targets.len());
                    // CV 판정용(미적 제외) — 캐시 적중 시 보고서로부터 판정 재도출.
                    let mut cv_only = criteria;
                    cv_only.use_aesthetic = false;
                    // 1단계: 각 장을 캐시 조회. 적중(파일·설정 동일)이면 디코드+추론 생략하고 즉시 적재.
                    // 미스만 디코드+CV해 두고(미적 추론은 2단계 배치), 캐시 키(경로·mtime)도 보관.
                    let mut imgs: Vec<rawblow_core::decode::DecodedImage> = Vec::with_capacity(end - start);
                    let mut metas: Vec<(usize, rawblow_core::quality::QualityReport, Verdict)> =
                        Vec::with_capacity(end - start);
                    let mut miss_keys: Vec<(PathBuf, Option<std::time::SystemTime>)> = Vec::with_capacity(end - start);
                    for idx in start..end {
                        // 배치(최대 32)가 클 수 있으니 장마다 취소를 확인해 즉시 멈춘다.
                        if cancel_w.load(Ordering::Relaxed) {
                            break;
                        }
                        let (real, path) = &targets[idx];
                        let mtime = std::fs::metadata(path).and_then(|m| m.modified()).ok();
                        // 캐시 적중: 같은 파일(mtime)·같은 설정(sig)이면 보고서 재사용(디코드/추론 생략).
                        // 이번에 필요한 미적 점수가 빠진 보고서는 미스로 본다(cull_cache_usable).
                        let cached = mtime.and_then(|mt| {
                            cache.lock().ok().and_then(|c| {
                                c.get(path)
                                    .filter(|e| !personal || e.report.aesthetic.is_some())
                                    .filter(|e| cull_cache_usable(e, mt, sig, need_dhash, criteria, top_n))
                                    .map(|e| (e.report, e.dhash))
                            })
                        });
                        if let Some((report, dh)) = cached {
                            let cv = cv_only.verdict(&report);
                            if let Ok(mut g) = results.lock() {
                                g.push((*real, cv, report.aesthetic));
                            }
                            // 판정 근거(#91)에 보고서가 필요하므로 항상 기록한다(need_meta 아니면 EXIF 안 읽음).
                            let ex = make_extra(&report, dh, path, need_meta);
                            if let Ok(mut m) = extras.lock() {
                                m.insert(*real, ex);
                            }
                            cache_hits.fetch_add(1, Ordering::Relaxed);
                            progress.fetch_add(1, Ordering::Relaxed);
                            continue;
                        }
                        // 미스: 디코드+CV(패닉 격리). 미적 추론은 2단계에서.
                        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            let mut measure = criteria;
                            if personal {
                                measure.use_focus = true;
                                measure.use_tilt = true;
                                measure.use_exposure = true;
                            }
                            cull_decode_cv(path, measure, use_af, cull_edge)
                        }))
                        .ok()
                        .flatten();
                        if let Some((img, q, cv)) = r {
                            // ai 빌드에서만 얼굴/객체 검사 결과를 q에 써 넣는다(off 빌드에선 불변).
                            #[cfg(feature = "ai")]
                            let mut q = q;
                            // 얼굴 검사(YuNet): 디코드된 이미지에서 존재만 판정해 보고서에 기록(캐시됨).
                            #[cfg(feature = "ai")]
                            if let Some(fm) = face_model.as_ref() {
                                q.face = fm
                                    .face_score(&img)
                                    .map(|s| s >= rawblow_core::face_detect::FACE_SCORE_THRESH);
                            }
                            // AI 선명도(CLIP sharp 축): 보고서에 기록(캐시됨).
                            #[cfg(feature = "ai")]
                            if let Some(am) = axes_model.as_ref() {
                                q.sharp_ai = rawblow_core::quality::finite_score(
                                    am.scores(&img).map(|s| s[rawblow_core::axes::AXIS_SHARP]),
                                );
                            }
                            // 객체 포함(YOLO): 설정 클래스 포함 여부를 보고서에 기록(캐시됨).
                            #[cfg(feature = "ai")]
                            if let (Some(om), Some(idx)) = (object_model.as_ref(), object_class_idx) {
                                q.object_match = om.detected(&img).map(|set| set.contains(&idx));
                            }
                            #[cfg(feature = "ai")]
                            if let (Some(source), Some(model)) = (&source, &taste_model) {
                                q.aesthetic = rawblow_core::quality::finite_score((|| {
                                    let key = personalize::photo_key_for_path(path)?;
                                    let emb = source.cache.load(&source.backbone, &key)
                                        .or_else(|| source.extract(&key, &img).ok())?;
                                    let genre = prior.as_ref().and_then(|p| p.score_axis(&emb, "genre_portrait"));
                                    model.score(&emb, genre)
                                })());
                            }
                            imgs.push(img);
                            metas.push((*real, q, cv));
                            miss_keys.push((path.clone(), mtime));
                        }
                        progress.fetch_add(1, Ordering::Relaxed);
                    }
                    // 2단계: 미적 추론. GPU=배치, CPU=1장씩(threshold면 CV 통과자만 — CLIP-skip).
                    #[cfg(feature = "ai")]
                    if criteria.use_aesthetic {
                        if let Some(m) = model.as_ref() {
                            if batch_size > 1 {
                                let refs: Vec<&rawblow_core::decode::DecodedImage> = imgs.iter().collect();
                                let scores = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    m.score_batch(&refs)
                                }))
                                .ok()
                                .and_then(|r| r.ok());
                                if let Some(scores) = scores {
                                    // NaN·무한대는 점수 없음으로(정렬·캐시를 깨지 않게).
                                    for (meta, s) in metas.iter_mut().zip(scores) {
                                        meta.1.aesthetic = rawblow_core::quality::finite_score(Some(s));
                                    }
                                }
                            } else {
                                for (i, meta) in metas.iter_mut().enumerate() {
                                    if top_n > 0 || matches!(meta.2, Verdict::Good) {
                                        meta.1.aesthetic = rawblow_core::quality::finite_score(
                                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                                m.score(&imgs[i]).ok()
                                            }))
                                            .ok()
                                            .flatten(),
                                        );
                                    }
                                }
                            }
                        }
                    }
                    // 3단계: 미스 결과 적재(CV 판정 + 미적 점수). 최종 조합은 apply_cull_verdicts가 한다.
                    // dHash(시각중복 필요 시) — 디코드된 이미지에서. imgs[k] ↔ metas[k] ↔ miss_keys[k].
                    let dhashes: Vec<Option<u64>> = if need_dhash {
                        imgs.iter().map(|im| Some(rawblow_core::cull_ext::dhash(im))).collect()
                    } else {
                        vec![None; metas.len()]
                    };
                    if let Ok(mut g) = results.lock() {
                        for (real, q, cv) in &metas {
                            g.push((*real, *cv, q.aesthetic));
                        }
                    }
                    // 판정 근거(#91)용으로 항상 기록한다.
                    if let Ok(mut m) = extras.lock() {
                        for (k, (real, q, _)) in metas.iter().enumerate() {
                            let path = &miss_keys[k].0;
                            m.insert(*real, make_extra(q, dhashes.get(k).copied().flatten(), path, need_meta));
                        }
                    }
                    // 4단계: 미스 보고서를 캐시에 저장(다음 재컬링에서 디코드/추론 생략).
                    // 필요한 미적 채점이 실패한 보고서는 저장하지 않는다(다음 실행에서 다시 채점).
                    if let Ok(mut c) = cache.lock() {
                        for (k, ((_, q, cv), (path, mtime))) in metas.iter().zip(miss_keys.iter()).enumerate() {
                            if q.aesthetic.is_none() && (personal || needs_aesthetic(criteria, top_n, *cv)) {
                                continue;
                            }
                            if let Some(mt) = mtime {
                                c.insert(
                                    path.clone(),
                                    CullCacheEntry { mtime: *mt, sig, report: *q, dhash: dhashes.get(k).copied().flatten() },
                                );
                            }
                        }
                    }
                }
            }));
        }

        // 코디네이터: 워커 전원 합류 후 결과를 한 번에 전송.
        std::thread::spawn(move || {
            for h in handles {
                let _ = h.join();
            }
            let out = match std::sync::Arc::try_unwrap(results) {
                Ok(m) => m.into_inner().unwrap_or_default(),
                Err(arc) => arc.lock().map(|g| g.clone()).unwrap_or_default(),
            };
            let ex = match std::sync::Arc::try_unwrap(extras) {
                Ok(m) => m.into_inner().unwrap_or_default(),
                Err(arc) => arc.lock().map(|g| g.clone()).unwrap_or_default(),
            };
            let _ = tx.send(AiCullMsg::Done(out, ex));
        });

        self.ai_cull = Some(AiCullJob {
            rx,
            cancel,
            progress,
            cache_hits,
            total,
            generation: self.generation,
            remap: None,
            target: cfg.target,
            cfg: cfg.clone(),
        });
    }

    /// 진행 중인 컬링의 진행률을 펌프하고(매 프레임, 비차단) 완료 시 결과를 적용한다(#50).
    /// 폴더가 바뀌었으면(generation 불일치) 인덱스가 무효이므로 결과를 폐기한다.
    pub(super) fn pump_ai_cull(&mut self, ctx: &egui::Context) {
        let Some(job) = self.ai_cull.take() else { return };

        let mut done_results: Option<CullDone> = None;
        let mut disconnected = false;
        match job.rx.try_recv() {
            Ok(AiCullMsg::Done(v, ex)) => done_results = Some((v, ex)),
            Err(crossbeam_channel::TryRecvError::Empty) => {}
            Err(crossbeam_channel::TryRecvError::Disconnected) => disconnected = true,
        }

        if let Some((v, ex)) = done_results {
            self.ai_cull = None;
            self.ai_cull_cancel_confirm = false;
            // 폴더가 바뀌면 캡처한 real 인덱스가 다른 사진을 가리킨다 → 결과 폐기(오염 방지).
            if let Some((v, ex)) = self.cull_done_for_items(&job, (v, ex)) {
                let hits = job.cache_hits.load(Ordering::Relaxed);
                self.apply_cull_verdicts(v, ex, hits, job.cfg.clone());
                // 갱신된 캐시를 디스크에 저장(다음 세션 재컬링 즉시화). 메인 스레드 I/O 히치를 피해
                // 스냅샷만 잠금 안에서 뜨고(빠른 memcpy) 직렬화·쓰기는 백그라운드에서.
                let cache = self.cull_cache.clone();
                std::thread::spawn(move || {
                    let snapshot = cache.lock().map(|c| c.clone()).unwrap_or_default();
                    save_cull_cache(&snapshot);
                });
            } else {
                self.toast_notice(
                    tr(self.lang, "폴더가 바뀌어 AI 컬링 결과를 버렸습니다").into(),
                );
            }
            return;
        }
        if disconnected {
            self.ai_cull = None;
            self.ai_cull_cancel_confirm = false;
            return;
        }

        // 진행 중에는 빠른 리페인트로 진행률을 갱신(레일 버튼의 프로그레스바).
        ctx.request_repaint_after(Duration::from_millis(120));
        self.ai_cull = Some(job);
    }

    /// 완료된 컬링 결과를 지금 items 인덱스 기준으로 돌려준다. 폴더가 바뀌었으면 None(폐기).
    /// 시작 뒤 재정렬(#56)만 있었으면 `remap`으로 같은 사진의 새 인덱스에 붙인다.
    pub(super) fn cull_done_for_items(&self, job: &AiCullJob, (v, ex): CullDone) -> Option<CullDone> {
        if job.generation != self.generation {
            return None;
        }
        let Some(map) = job.remap.as_deref() else { return Some((v, ex)) };
        let v = v.into_iter().filter_map(|(r, verdict, a)| Some((*map.get(r)?, verdict, a))).collect();
        let ex = ex.into_iter().filter_map(|(r, e)| Some((*map.get(r)?, e))).collect();
        Some((v, ex))
    }

    /// 진행 중 컬링을 취소한다(부분 결과는 적용하지 않음).
    pub(super) fn cancel_ai_cull(&mut self) {
        if let Some(job) = self.ai_cull.take() {
            job.cancel.store(true, Ordering::Relaxed);
        }
        self.ai_cull_cancel_confirm = false;
    }

    /// 컬링 버튼(프로그레스바) 재클릭 시 뜨는 취소 확인 모달(#50).
    pub(super) fn ui_ai_cull_cancel_confirm(&mut self, ctx: &egui::Context) {
        let lang = self.lang;
        // 확인 도중 컬링이 끝나면 취소할 대상이 없으므로 닫는다.
        if self.ai_cull.is_none() {
            self.ai_cull_cancel_confirm = false;
            return;
        }
        let (done, total) = self.ai_cull.as_ref().map(|j| (j.progress.load(Ordering::Relaxed), j.total)).unwrap_or((0, 0));
        let mut keep = false; // 계속 진행(닫기)
        let mut stop = false; // 컬링 취소

        let screen = ctx.screen_rect();
        egui::Area::new(egui::Id::new("aicull_cancel_dim"))
            .order(egui::Order::Middle)
            .fixed_pos(Pos2::ZERO)
            .show(ctx, |ui| {
                ui.painter().with_clip_rect(screen).rect_filled(screen, 0.0, Color32::from_black_alpha(180));
                let _ = ui.allocate_rect(screen, Sense::click_and_drag());
            });

        egui::Window::new("aicull_cancel_modal")
            .title_bar(false)
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .fixed_size(Vec2::new(420.0, 0.0))
            .frame(modal_frame())
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                modal_header(ui, tr(lang, "AI 컬링 진행 중"), tr(lang, "분석을 멈추시겠어요?"));
                let frac = if total > 0 { (done as f32 / total as f32).clamp(0.0, 1.0) } else { 0.0 };
                ui.add(egui::ProgressBar::new(frac).fill(theme::ACCENT).desired_height(10.0));
                ui.add_space(8.0);
                ui.label(
                    egui::RichText::new(trf(lang, "{} / {} 장", &[&done.to_string(), &total.to_string()]))
                        .font(mono(11.0)).color(theme::INK3),
                );
                ui.add_space(12.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.add(egui::Button::new(
                        egui::RichText::new(format!("  {}  ", tr(lang, "컬링 취소"))).color(Color32::from_rgb(0x0a, 0x14, 0x20))
                    ).fill(theme::REJECT)).clicked() {
                        stop = true;
                    }
                    ui.add_space(8.0);
                    if toggle_btn(ui, tr(lang, "계속 진행"), false).clicked() {
                        keep = true;
                    }
                });
            });

        if stop {
            self.cancel_ai_cull();
            self.toast_info(tr(lang, "AI 컬링을 취소했습니다").into());
        } else if keep || ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.ai_cull_cancel_confirm = false;
        }
    }

    /// 컬링 중 폴더 전환을 시도하면 뜨는 확인 모달(#50). 예 → 컬링 취소 후 그 폴더를 연다.
    pub(super) fn ui_ai_cull_folder_confirm(&mut self, ctx: &egui::Context) {
        let lang = self.lang;
        // 확인 도중 컬링이 끝났으면 더 막을 이유가 없으니 바로 연다.
        if self.ai_cull.is_none() {
            if let Some(folder) = self.ai_cull_folder_confirm.take() {
                self.open_folder(folder);
            }
            return;
        }
        let mut go = false;     // 폴더 전환(컬링 취소)
        let mut cancel = false; // 폴더 전환 취소(컬링 유지)

        let screen = ctx.screen_rect();
        egui::Area::new(egui::Id::new("aicull_folder_dim"))
            .order(egui::Order::Middle)
            .fixed_pos(Pos2::ZERO)
            .show(ctx, |ui| {
                ui.painter().with_clip_rect(screen).rect_filled(screen, 0.0, Color32::from_black_alpha(180));
                let _ = ui.allocate_rect(screen, Sense::click_and_drag());
            });

        egui::Window::new("aicull_folder_modal")
            .title_bar(false)
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .fixed_size(Vec2::new(440.0, 0.0))
            .frame(modal_frame())
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                modal_header(
                    ui,
                    tr(lang, "컬링이 진행 중입니다"),
                    tr(lang, "폴더를 바꾸면 진행 중인 AI 컬링이 취소됩니다."),
                );
                ui.add_space(8.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.add(egui::Button::new(
                        egui::RichText::new(format!("  {}  ", tr(lang, "폴더 바꾸기"))).color(Color32::from_rgb(0x0a, 0x14, 0x20))
                    ).fill(theme::ACCENT)).clicked() {
                        go = true;
                    }
                    ui.add_space(8.0);
                    if toggle_btn(ui, tr(lang, "계속 컬링"), false).clicked() {
                        cancel = true;
                    }
                });
            });

        if go {
            self.cancel_ai_cull();
            if let Some(folder) = self.ai_cull_folder_confirm.take() {
                self.open_folder(folder);
            }
        } else if cancel || ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.ai_cull_folder_confirm = None;
        }
    }

    /// AI 컬링 판정을 선택한 분류축에 적용(#50). "양쪽 다 표시" — 좋음/탈락 모두 표시.
    /// `cache_hits`: 캐시에서 재사용해 디코드/추론을 건너뛴 장 수(토스트 표시).
    pub(super) fn apply_cull_verdicts(
        &mut self,
        mut results: Vec<(usize, Verdict, Option<f32>)>,
        extras: std::collections::HashMap<usize, CullExtra>,
        cache_hits: usize,
        mut c: config::AiCullConfig,
    ) {
        let lang = self.lang;
        if c.use_personalize {
            c.use_aesthetic = false;
            if !results.iter().any(|(i, _, a)| {
                let ex = extras.get(i);
                [*a, ex.and_then(|e| e.taste_score), ex.and_then(|e| e.fused_score)]
                    .into_iter().flatten().any(f32::is_finite)
            }) {
                self.toast_error(tr(lang, "취향 점수를 계산하지 못했습니다").into());
                return;
            }
        }
        // 지난 실행의 근거는 지운다(#91) — 이번에 판정하지 않은 사진(디코드 실패·범위 밖)에
        // 다른 설정으로 낸 옛 근거가 남아 보이지 않게.
        for it in &mut self.items {
            it.cull_note = None;
        }

        // 워커는 끝낸 순서대로 결과를 쌓는다 — 촬영 순서(시각 없는 컷은 뒤, 같으면 items 순서)로
        // 정렬해야 연사 묶기(인접 컷)와 순위 동점 처리가 실행마다 같다.
        results.sort_by_key(|(real, ..)| {
            let t = extras.get(real).and_then(|e| e.shot_time);
            (t.is_none(), t, *real)
        });

        // 판정 근거(#91)용 미적 순위 — finalize와 같은 정렬.
        let aesthetic_ranks = rawblow_core::quality::aesthetic_ranks(&results);
        // 미적 설정에 따른 최종 Good/Bad 조합(top-N 랭킹 또는 임계). 코어의 테스트된 함수에 위임.
        rawblow_core::quality::finalize_cull_verdicts(&mut results, c.use_aesthetic, c.top_n, c.aesthetic_min);

        // 점수 범위 수집(진단용 토스트).
        let scores: Vec<f32> = results.iter().filter_map(|(_, _, a)| *a).collect();
        let score_info = if scores.is_empty() {
            String::new()
        } else {
            let min = scores.iter().cloned().fold(f32::INFINITY, f32::min);
            let max = scores.iter().cloned().fold(f32::NEG_INFINITY, f32::max);
            format!(" (P(good) {:.2}–{:.2})", min, max)
        };

        // 얼굴/장르 하드필터(YuNet): 조건 불충족이면 탈락으로 강등(미적·CV 점수와 무관, #51 후속).
        //   얼굴 있는 컷만 → 얼굴 없으면 탈락 / 장르 인물 → 얼굴 없으면 탈락 / 장르 풍경 → 얼굴 있으면 탈락.
        //   face=None(모델 없음·미검출)은 안전하게 제외하지 않는다.
        //   그룹 컬링 전에 반영해, 이 필터로 탈락할 컷이 연사·중복 유지 슬롯을 차지하지 않게 한다.
        let face_excluded = |real: &usize| -> bool {
            let ex = extras.get(real);
            // 얼굴/장르(YuNet).
            let face_bad = if c.use_face || c.use_genre {
                match ex.and_then(|e| e.face) {
                    Some(has) => {
                        (c.use_face && !has)
                            || (c.use_genre && c.genre_portrait && !has)
                            || (c.use_genre && !c.genre_portrait && has)
                    }
                    None => false,
                }
            } else {
                false
            };
            // AI 선명도(CLIP sharp 축): P(sharp) < sharp_min이면 탈락.
            let sharp_bad = c.use_sharp_ai
                && ex.and_then(|e| e.sharp_ai).map(|s| s < c.sharp_min).unwrap_or(false);
            // 객체 포함(YOLO): 설정 클래스가 없으면 탈락.
            let object_bad = c.use_object
                && ex.and_then(|e| e.object_match).map(|has| !has).unwrap_or(false);
            face_bad || sharp_bad || object_bad
        };

        // 그룹 컬링(메타 제외 → 연사 베스트 → 시각중복). 활성 시에만. None=제외(손대지 않음).
        let meta_active = c.filter_orientation != config::OrientationFilter::Any
            || c.use_iso_max
            || c.use_focal_range
            || c.use_aperture_max
            || c.use_shutter_min
            || !c.camera_contains.trim().is_empty()
            || !c.lens_contains.trim().is_empty();
        let group_active = meta_active || c.use_burst || c.use_dedup;
        let group_params = rawblow_core::cull_ext::GroupCullParams {
            use_meta: meta_active, meta_filter: c.meta_filter(),
            use_burst: c.use_burst, burst_gap_secs: i64::from(c.burst_gap_secs), burst_keep: c.burst_keep as usize,
            use_dedup: c.use_dedup, dedup_hamming: c.dedup_hamming, dedup_keep: c.dedup_keep as usize,
        };
        let min_fused = (c.top_n == 0).then_some(c.personalize_min);
        let mut personal_outcomes = std::collections::HashMap::new();
        let group_verdicts: Vec<rawblow_core::cull_ext::GroupOutcome> = if c.use_personalize {
            // Only genre-eligible shots compete for burst, duplicate and global slots.
            let mut candidates = Vec::new();
            let mut indices = Vec::new();
            let mut groups = Vec::with_capacity(results.len());
            for (real, _, a) in &results {
                let ex = extras.get(real);
                let included = ex.is_some_and(|e| group_params.meta_filter.passes(&e.meta));
                groups.push(rawblow_core::cull_ext::GroupOutcome { included, good: false, burst: None, dedup: None });
                if let Some((e, report)) = ex.and_then(|e| Some((e, e.report?))) {
                    if c.use_genre && e.face.is_some_and(|has| has != c.genre_portrait) { continue; }
                    indices.push((groups.len() - 1, *real));
                    candidates.push(personalize::PersonalizedCandidate {
                        report, taste_score: e.taste_score.or(*a), eyes_open: None,
                        dhash: e.dhash, shot_time: e.shot_time, meta: e.meta.clone(),
                    });
                }
            }
            let outcomes = personalize::fusion::rank_and_cull(&candidates, &c.criteria(), &group_params,
                &c.personalize_fusion_config(), c.top_n, min_fused);
            for ((i, real), outcome) in indices.into_iter().zip(outcomes) {
                groups[i] = outcome.group;
                groups[i].good = outcome.good;
                personal_outcomes.insert(real, outcome);
            }
            groups
        } else if group_active {
            use rawblow_core::cull_ext::CullItem;
            let items: Vec<CullItem> = results
                .iter()
                .map(|(real, v, a)| {
                    let ex = extras.get(real);
                    CullItem {
                        good: matches!(v, Verdict::Good) && !face_excluded(real),
                        rank: 0.0,
                        aesthetic: *a,
                        sharp: Some(ex.map(|e| e.sharp).unwrap_or(0.0)),
                        dhash: ex.and_then(|e| e.dhash),
                        shot_time: ex.and_then(|e| e.shot_time),
                        meta: ex.map(|e| e.meta.clone()).unwrap_or_default(),
                    }
                })
                .collect();
            rawblow_core::cull_ext::explain_group_culling(&items, &group_params)
        } else {
            Vec::new()
        };

        let (mut good, mut bad, mut skipped) = (0usize, 0usize, 0usize);

        // 이번 실행이 덮어쓸 사진들을 한 번에 스냅샷 — Ctrl+Z 한 번으로 실행 전 분류로 되돌린다(#78).
        // 메타 조건 밖(included=false) 컷은 손대지 않으므로 뺀다.
        let touched: Vec<usize> = results
            .iter()
            .enumerate()
            .filter(|(i, _)| group_verdicts.get(*i).is_none_or(|g| g.included))
            .map(|(_, (real, ..))| *real)
            .collect();
        self.push_undo(&touched);

        for (i, (real, v, _)) in results.iter().enumerate() {
            // 그룹 컬링 결과가 본 판정을 덮어쓴다(None=제외, 손대지 않음).
            // 그룹 컬링 결과가 본 판정을 덮어쓴다(included=false는 메타 제외 — 손대지 않음).
            let group = group_verdicts.get(i).copied();
            let is_good = match group {
                Some(g) if !g.included => {
                    skipped += 1;
                    if let Some(it) = self.items.get_mut(*real) {
                        it.cull_note = Some(build_cull_note(&c, None, None, group, false));
                    }
                    continue;
                }
                Some(g) => g.good,
                None => matches!(v, Verdict::Good),
            };
            // 얼굴/장르 하드필터로 강등.
            let is_good = is_good && !face_excluded(real);
            let mut note = build_cull_note(&c, extras.get(real), aesthetic_ranks.get(real).copied(), group, is_good);
            if let Some(o) = personal_outcomes.get(real) {
                let min = min_fused.filter(|_| o.rank.is_some() && o.gate_failures.is_empty());
                let fail = min.is_some_and(|cut| o.fused_score < cut);
                let fact = match o.taste_score {
                    Some(taste) => CullFact::Taste { taste, fused: o.fused_score, min, fail },
                    None => CullFact::TechnicalOnly { fused: o.fused_score, min },
                };
                if fail { note.primary.push(fact); } else { note.secondary.push(fact); }
                if let Some(rank) = o.rank.filter(|_| c.top_n > 0) {
                    let fact = CullFact::FusedRank { rank, n: c.top_n };
                    if rank > c.top_n { note.primary.push(fact); } else { note.secondary.push(fact); }
                }
            } else if c.use_personalize {
                if let Some((taste, fused)) = extras.get(real).and_then(|e| e.taste_score.zip(e.fused_score)) {
                    note.secondary.push(CullFact::Taste { taste, fused, min: None, fail: false });
                }
            }
            let Some(it) = self.items.get_mut(*real) else { continue };
            it.cull_note = Some(note);
            if is_good { good += 1; } else { bad += 1; }
            match c.target {
                AiCullTarget::Label => {
                    it.entry.label = if is_good { Label::Pick } else { Label::Reject };
                }
                AiCullTarget::Stars => {
                    it.entry.stars = if is_good { c.good_stars.min(5) } else { c.bad_stars.min(5) };
                }
                AiCullTarget::Tag => {
                    it.entry.tag = if is_good { c.good_tag } else { c.bad_tag };
                }
            }
        }
        self.sidecar_dirty = true;
        let cache_info = if cache_hits > 0 { trf(lang, " · 캐시 {}장", &[&cache_hits.to_string()]) } else { String::new() };
        let skip_info = if skipped > 0 { trf(lang, " · 제외 {}장", &[&skipped.to_string()]) } else { String::new() };
        self.toast_notice(format!(
            "{}{}{}{}",
            trf(lang, "AI 컬링 완료 · 좋음 {} · 탈락 {}", &[&good.to_string(), &bad.to_string()]),
            score_info,
            skip_info,
            cache_info
        ));
    }
}

/// AF 측거점 모드의 초점 측정 영역(표시 좌표). 합초 표시된 측거점만 — 비어 있으면(수동 초점,
/// MF 렌즈, AF를 기록하지 않는 바디, 합초 실패로 기록된 컷) 호출부가 전체 프레임으로 잰다.
pub(super) fn af_focus_regions(af: &rawblow_core::af::AfInfo, orient: u16) -> Vec<(f32, f32, f32, f32)> {
    af.points
        .iter()
        .filter(|p| p.in_focus)
        .map(|p| {
            let (cx, cy, w, h) = af_display_coords(p, orient);
            (cx as f32, cy as f32, w as f32, h as f32)
        })
        .collect()
}

/// 얼굴(YuNet)·객체(YOLO) 검출기의 고정 입력 변(face_detect.rs·object_detect.rs `SIDE`).
const AI_DETECT_EDGE: u32 = 640;

/// 컬링 디코드 해상도. 디코드가 실파이프라인 병목이라 켜진 검사 중 가장 디테일이 필요한 것에 맞춘다:
///   초점 → 1024(블러 판별 디테일) / 얼굴·객체·AI 선명도 → 640(검출기 입력) / 기울기 → 512(엣지 방향) /
///   그 외 256(노출은 해상도 무관, 미적은 224만 필요). 256은 썸네일(≤384) 경로라 EXIF 썸네일(~160px)이
///   쓰여 검출기가 작은 얼굴·객체를 놓치고 탈락시킨다. AI 선명도(CLIP 224)도 썸네일 확대본이면 흐리게 잰다.
///   640이면 HEIC도 요청의 75% 미만인 작은 썸네일 항목(heif.rs)을 건너뛴다.
pub(super) fn cull_decode_edge(focus: bool, tilt: bool, face: bool, sharp_ai: bool, object: bool) -> u32 {
    if focus {
        AI_CULL_EDGE
    } else if face || sharp_ai || object {
        AI_DETECT_EDGE
    } else if tilt {
        512
    } else {
        256
    }
}

/// 컬링 1장: 디코딩 + 켜진 CV 신호 채점(+AF 영역 초점) + CV 판정(미적 제외)(#50).
/// 디코드 이미지를 함께 돌려줘 호출부가 단장/배치 미적 추론에 재사용한다. 손상·실패 시 None.
pub(super) fn cull_decode_cv(
    path: &std::path::Path,
    criteria: rawblow_core::quality::CullCriteria,
    use_af: bool,
    max_edge: u32,
) -> Option<(
    rawblow_core::decode::DecodedImage,
    rawblow_core::quality::QualityReport,
    Verdict,
)> {
    let img = rawblow_core::decode::decode_file(
        path,
        rawblow_core::decode::DecodeOptions { full_raw: false, max_edge: Some(max_edge) },
    )
    .ok()?;
    // 켜진 신호만 계산. AF 영역 초점을 쓸 땐 전체 프레임 초점은 건너뛴다(중복 제거).
    let want_whole_focus = criteria.use_focus && !use_af;
    let mut q = rawblow_core::quality::analyze_selective(
        &img,
        criteria.use_exposure,
        want_whole_focus,
        criteria.use_tilt,
    );
    if use_af {
        let regions: Vec<(f32, f32, f32, f32)> = rawblow_core::af::parse_af(path)
            .map(|af| af_focus_regions(&af, rawblow_core::meta::orientation(path)))
            .unwrap_or_default();
        q.focus = if regions.is_empty() {
            // 합초 측거점 정보가 없으면(수동 초점·MF 렌즈·AF 기록 없는 바디) 전체 프레임으로 잰다.
            // 예전엔 초점 점수가 0으로 남아, 초점이 맞은 수동 초점 사진까지 전부 "초점 미달"이었다.
            rawblow_core::quality::focus_report(&img)
        } else {
            rawblow_core::quality::focus_report_regions(&img, &regions)
        };
    }
    let mut cv_only = criteria;
    cv_only.use_aesthetic = false;
    let cv = cv_only.verdict(&q);
    Some((img, q, cv))
}

#[cfg(test)]
mod tests {
    use super::{load_cull_cache_from, save_cull_cache_to, CullCacheEntry};

    /// 응답 헤더와 본문 일부만 보내고 멈춘 서버(와이파이 끊김·절전 복귀 흉내). 반환한 송신단을
    /// 드롭할 때까지 연결을 붙잡아 둔다 — 끊으면 EOF라 "멈춤"이 아니게 된다.
    #[cfg(feature = "model-download")]
    fn stalled_server() -> (String, std::sync::mpsc::Sender<()>) {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/model.onnx", listener.local_addr().unwrap());
        let (hold_tx, hold_rx) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            let Ok((mut s, _)) = listener.accept() else { return };
            let mut req = [0u8; 1024];
            let _ = std::io::Read::read(&mut s, &mut req);
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1000000\r\n\r\nabc");
            let _ = s.flush();
            let _ = hold_rx.recv(); // 송신단이 드롭될 때까지 아무것도 보내지 않는다.
        });
        (url, hold_tx)
    }

    #[cfg(feature = "model-download")]
    #[test]
    fn model_download_read_fails_when_the_connection_stalls() {
        use std::io::Read;
        use std::time::{Duration, Instant};
        let (url, _hold) = stalled_server();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let started = Instant::now();
            let agent = super::RawBlowApp::model_dl_agent(Duration::from_millis(300));
            let res = agent.get(&url).call().map_err(|e| e.to_string()).and_then(|resp| {
                let mut reader = resp.into_reader();
                let mut buf = [0u8; 4096];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => return Ok(()),
                        Ok(_) => {}
                        Err(e) => return Err(e.to_string()),
                    }
                }
            });
            let _ = tx.send((res, started.elapsed()));
        });
        // 기본 에이전트는 읽기 제한이 없어 여기서 영원히 기다린다(진행 모달이 닫히지 않던 원인).
        let (res, took) = rx.recv_timeout(Duration::from_secs(10)).expect("멈춘 연결에서 읽기가 끝나지 않음");
        assert!(res.is_err(), "멈춘 연결은 기존 오류 경로로 실패해야 한다");
        assert!(took < Duration::from_secs(5), "읽기 한 번 제한 안에 실패: {took:?}");
    }

    #[test]
    fn cull_cache_disk_round_trips() {
        use std::collections::HashMap;
        use std::path::PathBuf;
        use std::time::{Duration, UNIX_EPOCH};
        let dir = std::env::temp_dir().join(format!("rb_cull_cache_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("cull-cache.json");

        let mut report = rawblow_core::quality::QualityReport {
            exposure: rawblow_core::quality::ExposureReport { mean: 0.5, highlight_clip: 0.0, shadow_clip: 0.0, dynamic_range: 0.8, score: 0.9 },
            focus: rawblow_core::quality::FocusReport { sharpness: 0.7, acutance: 12.0, in_focus: true },
            tilt: rawblow_core::quality::TiltReport { degrees: 1.5, confidence: 0.6 },
            aesthetic: Some(0.42),
            face: None,
            sharp_ai: None,
            object_match: None,
        };
        let mtime = UNIX_EPOCH + Duration::from_nanos(1_700_000_000_123_456_789);
        let mut map = HashMap::new();
        map.insert(
            PathBuf::from("/photos/IMG_0001.CR2"),
            CullCacheEntry { mtime, sig: 0xABCD, report, dhash: Some(0x0123_4567_89AB_CDEF) },
        );

        save_cull_cache_to(&file, &map);
        let loaded = load_cull_cache_from(&file);
        let e = loaded.get(&PathBuf::from("/photos/IMG_0001.CR2")).expect("entry survives round-trip");
        assert_eq!(e.sig, 0xABCD);
        assert_eq!(e.mtime, mtime, "mtime 나노초 왕복 보존");
        assert_eq!(e.report.aesthetic, Some(0.42));
        assert_eq!(e.report.focus.sharpness, 0.7);
        assert_eq!(e.dhash, Some(0x0123_4567_89AB_CDEF), "dhash 왕복 보존");

        // 손상/부재 파일 → 빈 맵(안전 폴백).
        report.aesthetic = None; // (사용 안 함, 경고 회피)
        let _ = report;
        let missing = load_cull_cache_from(&dir.join("nope.json"));
        assert!(missing.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 테스트용 최소 QualityReport(전부 0, 옵션 None). QualityReport는 Default 미구현이라
    /// 필드를 명시 구성한다(round-trip 테스트와 동일 방식).
    fn sample_report() -> rawblow_core::quality::QualityReport {
        rawblow_core::quality::QualityReport {
            exposure: rawblow_core::quality::ExposureReport { mean: 0.5, highlight_clip: 0.0, shadow_clip: 0.0, dynamic_range: 0.8, score: 0.9 },
            focus: rawblow_core::quality::FocusReport { sharpness: 0.73, acutance: 12.0, in_focus: true },
            tilt: rawblow_core::quality::TiltReport { degrees: 1.5, confidence: 0.6 },
            aesthetic: Some(0.42),
            face: Some(true),
            sharp_ai: Some(0.61),
            object_match: Some(false),
        }
    }

    #[test]
    fn cull_worker_count_bounds_and_formula() {
        use super::RawBlowApp;
        // None → 코어 수만 제한(cores.clamp(1,12)). 코어 수는 머신마다 다르므로 코드와 동일하게
        // 계산해 비교하고, 결과 범위(1..=12)도 검사한다.
        let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
        let expected_none = cores.clamp(1, 12);
        let got_none = RawBlowApp::cull_worker_count(None);
        assert_eq!(got_none, expected_none, "None은 코어 수만으로 제한");
        assert!((1..=12).contains(&got_none), "결과는 1..=12 범위");

        // Some(0) → sz>0 가드 실패 → None 경로와 동일.
        assert_eq!(RawBlowApp::cull_worker_count(Some(0)), expected_none, "sz=0은 None과 동일");

        // Some(1)(초소형 모델) → cap이 거대(20억) → clamp(1,12)이 상한을 눌러 ≤12.
        let got_tiny = RawBlowApp::cull_worker_count(Some(1));
        assert_eq!(got_tiny, expected_none, "초소형 모델도 cap이 커서 코어 제한과 동일");
        assert!(got_tiny <= 12);

        // Some(4e9)(초거대 모델) → 20억/40억 = 0 → .max(1)로 바닥 1 → 결과 정확히 1.
        assert_eq!(RawBlowApp::cull_worker_count(Some(4_000_000_000)), 1, "예산보다 큰 모델은 워커 1");
    }

    #[test]
    fn cull_extra_no_meta_passes_through() {
        use super::cull_extra;
        let report = sample_report();
        // need_meta=false면 파일 I/O가 없어야 하므로 존재하지 않는 더미 경로를 준다.
        let dummy = std::path::Path::new("Z:/definitely/does/not/exist/IMG_9999.RW2");
        let extra = cull_extra(&report, Some(0xDEAD_BEEF), dummy, false);

        // 메타는 읽지 않음 → 기본값·None.
        assert_eq!(extra.shot_time, None, "need_meta=false면 촬영시각 None");
        assert_eq!(extra.meta, rawblow_core::cull_ext::PhotoMeta::default(), "메타는 기본값");
        // 나머지 필드는 report/인자에서 그대로 통과.
        assert_eq!(extra.sharp, report.focus.sharpness);
        assert_eq!(extra.dhash, Some(0xDEAD_BEEF));
        assert_eq!(extra.face, report.face);
        assert_eq!(extra.sharp_ai, report.sharp_ai);
        assert_eq!(extra.object_match, report.object_match);
    }

    #[test]
    fn model_path_ends_with_models_and_file() {
        use super::{config, RawBlowApp};
        let spec = config::ModelSpec { file: "unit-test-model.onnx", url: "", sha256: "", bytes: 0 };
        let p = RawBlowApp::model_path(spec);
        // config_dir()/models/<file> — 마지막 두 컴포넌트만 검사(config_dir은 환경 의존).
        assert!(
            p.ends_with(std::path::Path::new("models").join("unit-test-model.onnx")),
            "경로가 models/<file>로 끝나야 함: {}",
            p.display()
        );
    }

    // ── #91 판정 근거 ──
    fn note_cfg() -> rawblow_core::config::AiCullConfig {
        rawblow_core::config::AiCullConfig {
            use_focus: true,
            use_exposure: true,
            use_tilt: true,
            use_aesthetic: false,
            top_n: 0,
            use_face: false,
            use_genre: false,
            use_sharp_ai: false,
            use_object: false,
            ..Default::default()
        }
    }

    fn extra_with(report: rawblow_core::quality::QualityReport) -> super::CullExtra {
        super::cull_extra(&report, None, std::path::Path::new("Z:/none.JPG"), false)
    }

    #[test]
    fn cull_note_bad_lists_failed_check_as_primary() {
        use super::{build_cull_note, CullFact, CullOutcome};
        let mut c = note_cfg();
        c.focus_thresh = 0.9; // 0.73 < 0.9 → 초점 탈락
        let mut r = sample_report();
        r.face = None;
        let note = build_cull_note(&c, Some(&extra_with(r)), None, None, false);
        assert_eq!(note.outcome, CullOutcome::Bad);
        assert!(matches!(note.primary.as_slice(), [CullFact::Check(chk)] if chk.fail
            && chk.kind == rawblow_core::quality::CheckKind::Focus));
        // 통과한 노출·기울기는 참고 사유로만.
        assert_eq!(note.secondary.len(), 2);
    }

    #[test]
    fn cull_note_top_n_rank_is_the_only_primary_reason() {
        use super::{build_cull_note, CullFact};
        let mut c = note_cfg();
        c.use_aesthetic = true;
        c.top_n = 3;
        c.focus_thresh = 0.9; // CV 실패여도 상위 N 모드는 순위가 판정 — 검사는 참고로만
        let note = build_cull_note(&c, Some(&extra_with(sample_report())), Some(7), None, false);
        assert_eq!(note.primary, vec![CullFact::TopN { rank: Some(7), n: 3 }]);
        assert!(note.secondary.iter().all(|f| matches!(f, CullFact::Check(_))));
        let none = build_cull_note(&c, Some(&extra_with(sample_report())), None, None, false);
        assert_eq!(none.primary, vec![CullFact::TopN { rank: None, n: 3 }], "점수 없음은 정직하게");
    }

    #[test]
    fn cull_note_group_demotion_and_exclusion() {
        use super::{build_cull_note, CullFact, CullOutcome};
        use rawblow_core::cull_ext::{GroupOutcome, GroupRank};
        let c = note_cfg();
        let r = GroupRank { rank: 2, size: 4, keep: 1 };
        let g = GroupOutcome { included: true, good: false, burst: Some(r), dedup: None };
        let note = build_cull_note(&c, Some(&extra_with(sample_report())), None, Some(g), false);
        assert_eq!(note.primary, vec![CullFact::Burst(r)]);
        let ex = GroupOutcome { included: false, good: true, burst: None, dedup: None };
        let note = build_cull_note(&c, None, None, Some(ex), false);
        assert_eq!(note.outcome, CullOutcome::Excluded);
        assert!(note.primary.is_empty() && note.secondary.is_empty());
    }

    #[test]
    fn cull_note_good_has_no_rejection_reasons_and_lines_are_honest() {
        use super::{build_cull_note, cull_note_lines, CullOutcome};
        use rawblow_core::config::Lang;
        let c = note_cfg();
        let good = build_cull_note(&c, Some(&extra_with(sample_report())), None, None, true);
        assert_eq!(good.outcome, CullOutcome::Good);
        assert!(good.primary.is_empty());
        // 근거가 없는 탈락은 지어내지 않고 "산출하지 못함"으로 표시.
        let bare = build_cull_note(&c, None, None, None, false);
        let lines = cull_note_lines(Lang::Ko, &bare, true);
        assert_eq!(lines, vec!["AI 제안: 탈락".to_string(), "상세 근거를 산출하지 못했습니다".to_string()]);
        // 간략 모드는 참고 사유를 숨긴다.
        assert_eq!(cull_note_lines(Lang::Ko, &good, false).len(), 1);
        assert_eq!(cull_note_lines(Lang::Ko, &good, true).len(), 1 + good.secondary.len());
    }
    #[test]
    fn af_mode_without_af_points_falls_back_to_whole_frame_focus() {
        // 수동 초점·AF 기록 없는 사진: AF 측거점 모드여도 초점이 0점이면 안 된다(초점 맞은 MF 사진이
        // 전부 탈락하던 버그). 전체 프레임 초점과 같은 값이어야 한다.
        let dir = std::env::temp_dir().join(format!("rb_af_fallback_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("mf_sharp.jpg");
        let img = image::RgbImage::from_fn(640, 480, |x, y| {
            if (x / 4 + y / 4) % 2 == 0 { image::Rgb([240, 240, 240]) } else { image::Rgb([15, 15, 15]) }
        });
        img.save(&p).unwrap();
        let crit = rawblow_core::quality::CullCriteria::default();
        let (_, af, _) = super::cull_decode_cv(&p, crit, true, 1024).expect("decode");
        let (_, whole, _) = super::cull_decode_cv(&p, crit, false, 1024).expect("decode");
        assert!(af.focus.sharpness > 0.0, "AF 정보 없으면 0점이 되면 안 됨");
        assert_eq!(af.focus, whole.focus);
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn af_regions_only_in_focus_points_and_empty_means_whole_frame() {
        use rawblow_core::af::{AfInfo, AfPoint};
        let pt = |in_focus| AfPoint { cx: 0.5, cy: 0.5, w: 0.1, h: 0.1, in_focus, selected: true };
        // 측거점은 기록됐지만 합초 표시가 하나도 없음(MF·합초 실패) → 영역 없음 → 전체 프레임 폴백 대상.
        let none = AfInfo { points: vec![pt(false), pt(false)], source: "test" };
        assert!(super::af_focus_regions(&none, 1).is_empty());
        let one = AfInfo { points: vec![pt(false), pt(true)], source: "test" };
        assert_eq!(super::af_focus_regions(&one, 1).len(), 1);
    }
    // ── 판정 적용(apply_cull_verdicts) ──
    #[test]
    fn learning_requires_explicit_signals_or_a_completed_folder() {
        use super::{collect_learning_candidates, Label, LearningItemInput, SignalKind};
        let items: Vec<_> = [
            (Label::Pick, 0),
            (Label::Reject, 0),
            (Label::Unrated, 4),
            (Label::Unrated, 0),
            (Label::Hold, 0),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, (label, stars))| LearningItemInput {
            path: i.to_string().into(),
            label,
            stars,
            shot_time: Some(i as i64),
        })
        .collect();
        for done in [false, true] {
            let (selected, unpicked) = collect_learning_candidates(&items, done);
            assert_eq!(
                selected.iter().map(|i| i.signal).collect::<Vec<_>>(),
                [SignalKind::Pick, SignalKind::Reject, SignalKind::Star4]
            );
            assert_eq!(unpicked.len(), usize::from(done));
            if done {
                assert_eq!(unpicked[0].path, items[3].path);
            }
        }
    }

    #[test]
    fn train_compacts_vault_saves_model_and_evaluates_holdout() {
        use super::{BackboneId, LabelVault, SignalKind, TasteModel, VaultEntry};
        let dir = std::env::temp_dir().join(format!(
            "rawblow-train-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("vault.jsonl");
        let model_path = dir.join("taste.json");
        std::fs::write(&path, b"damaged record\n").unwrap();
        let mut v = LabelVault::load(&path).unwrap();
        let backbone = BackboneId::Custom("fixture".into());
        for i in 0..24 {
            let positive = i % 2 == 0;
            v.upsert_and_append(
                &path,
                VaultEntry {
                    photo_key: i.to_string(),
                    backbone: backbone.clone(),
                    embedding: vec![if positive { 1.0 } else { -1.0 }, 0.1],
                    signal: if positive { SignalKind::Pick } else { SignalKind::Reject },
                    labeled_at_secs: i,
                    folder_id: None,
                    shot_time: None,
                    dhash: None,
                    burst_group: None,
                    genre_portrait: None,
                },
            )
            .unwrap();
        }
        assert!(v.needs_compaction());
        let (model, auc) = super::train_and_persist_from_vault(
            &mut v,
            &path,
            &model_path,
            backbone.clone(),
            25,
            None,
            &Default::default(),
        )
        .unwrap();
        assert_eq!(auc, Some(1.0));
        let saved = TasteModel::load(&model_path, &backbone).unwrap();
        assert_eq!(saved.global, model.global);
        assert_eq!((saved.stats.pos_count, saved.stats.neg_count), (12, 12));
        assert_eq!(saved.score(&[1.0, 0.1], None), model.score(&[1.0, 0.1], None));
        let v = LabelVault::load(&path).unwrap();
        assert_eq!((v.len(), v.corrupt_lines_skipped()), (24, 0));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn personal_top_one_preserves_hard_gate_and_undo() {
        use super::{CullFact, Label, Verdict};
        let mut app = cull_app(2);
        let mut blur = sample_report();
        blur.focus.sharpness = 0.05;
        let mut a = extra_with(blur);
        a.taste_score = Some(0.99);
        let mut b = extra_with(sample_report());
        b.taste_score = Some(0.65);
        let cfg =
            super::config::AiCullConfig { use_personalize: true, focus_thresh: 0.5, top_n: 1, ..note_cfg() };
        app.apply_cull_verdicts(
            vec![(0, Verdict::Good, None), (1, Verdict::Good, None)],
            [(0, a), (1, b)].into(),
            0,
            cfg,
        );
        assert_eq!(app.items[0].entry.label, Label::Reject);
        assert_eq!(app.items[1].entry.label, Label::Pick);
        let blur = app.items[0].cull_note.as_ref().unwrap();
        assert!(blur.primary.iter().any(|f| matches!(f, CullFact::Check(chk) if chk.fail)));
        assert!(blur.secondary.iter().any(|f| matches!(f, CullFact::Taste { taste: 0.99, fail: false, .. })));
        let sharp = app.items[1].cull_note.as_ref().unwrap();
        assert!(sharp.secondary.contains(&CullFact::FusedRank { rank: 1, n: 1 }));
        assert!(sharp.secondary.iter().any(|f| matches!(f, CullFact::Taste { taste: 0.65, .. })));
        app.undo();
        assert!(app.items.iter().all(|it| it.entry.label == Label::Unrated));
    }

    #[test]
    fn taste_fact_uses_localized_scores_and_cutoff() {
        use super::{cull_fact_text, CullFact, Lang};
        let f = CullFact::Taste { taste: 0.7, fused: 0.54, min: Some(0.55), fail: true };
        for (lang, prefix) in [(Lang::Ko, "취향"), (Lang::En, "Taste"), (Lang::Ja, "好み")] {
            let line = cull_fact_text(lang, &f);
            assert!(line.starts_with(prefix));
            assert!(line.contains("0.70") && line.contains("0.54 < 0.55"));
        }
    }

    fn cull_app(n: usize) -> super::RawBlowApp {
        let mut app = super::RawBlowApp::for_settings_qa();
        app.items = (0..n)
            .map(|i| super::Item {
                entry: rawblow_core::model::Entry::from_members(
                    format!("IMG_{i:04}"),
                    vec![std::path::PathBuf::from(format!("Z:/cull/IMG_{i:04}.JPG"))],
                ),
                exif: None,
                exif_loaded: false,
                af: None,
                af_loaded: false,
                orient: None,
                orig_long: None,
                cull_note: None,
            })
            .collect();
        app
    }

    fn timed_extra(t: Option<i64>) -> super::CullExtra {
        super::CullExtra { shot_time: t, ..Default::default() }
    }

    #[test]
    fn cull_verdicts_do_not_depend_on_worker_completion_order() {
        use rawblow_core::quality::Verdict;
        // 연사 0·1·2(100~102초) + 떨어진 3 + 시각 없는 4. 연사는 rank 최고(1)만 유지.
        let times = [Some(100), Some(101), Some(102), Some(500), None];
        let scores = [0.5f32, 0.9, 0.4, 0.3, 0.8];
        let extras: std::collections::HashMap<usize, super::CullExtra> =
            times.iter().enumerate().map(|(i, &t)| (i, timed_extra(t))).collect();
        let cfg = rawblow_core::config::AiCullConfig { use_burst: true, burst_gap_secs: 2, burst_keep: 1, ..note_cfg() };
        let run = |order: &[usize]| {
            let mut app = cull_app(5);
            let results = order.iter().map(|&i| (i, Verdict::Good, Some(scores[i]))).collect();
            app.apply_cull_verdicts(results, extras.clone(), 0, cfg.clone());
            app.items.iter().map(|it| (it.entry.label, it.cull_note.clone())).collect::<Vec<_>>()
        };
        let sorted = run(&[0, 1, 2, 3, 4]);
        let labels: Vec<_> = sorted.iter().map(|s| s.0).collect();
        use rawblow_core::model::Label::{Pick, Reject};
        assert_eq!(labels, vec![Reject, Pick, Reject, Pick, Pick]);
        // 워커가 끝낸 순서가 달라도(연사 사이에 다른 컷이 끼어도) 판정·근거가 같아야 한다.
        for order in [[2, 3, 0, 4, 1], [4, 3, 2, 1, 0], [1, 4, 0, 3, 2]] {
            assert_eq!(run(&order), sorted, "결과 순서 {order:?}");
        }
    }

    #[test]
    fn hard_filtered_shot_does_not_take_burst_slot() {
        use super::{CullFact, CullOutcome};
        use rawblow_core::model::Label::{Pick, Reject};
        use rawblow_core::quality::Verdict;
        // 연사 2장: 0은 rank가 높지만 얼굴이 없어(얼굴 조건) 탈락 — 유지 슬롯은 얼굴 있는 1에게.
        let extras: std::collections::HashMap<usize, super::CullExtra> = [
            (0, super::CullExtra { face: Some(false), ..timed_extra(Some(100)) }),
            (1, super::CullExtra { face: Some(true), ..timed_extra(Some(101)) }),
        ]
        .into_iter()
        .collect();
        let cfg = rawblow_core::config::AiCullConfig {
            use_burst: true, burst_gap_secs: 2, burst_keep: 1, use_face: true, ..note_cfg()
        };
        let mut app = cull_app(2);
        let results = vec![(0, Verdict::Good, Some(0.9)), (1, Verdict::Good, Some(0.5))];
        app.apply_cull_verdicts(results, extras, 0, cfg);
        assert_eq!(app.items.iter().map(|it| it.entry.label).collect::<Vec<_>>(), vec![Reject, Pick]);
        let n0 = app.items[0].cull_note.clone().unwrap();
        assert_eq!(n0.primary, vec![CullFact::FaceMissing], "탈락 사유는 얼굴 조건뿐(연사 순위 아님)");
        assert_eq!(app.items[1].cull_note.as_ref().unwrap().outcome, CullOutcome::Good);
    }

    #[test]
    fn cull_verdicts_are_one_undo_step() {
        use rawblow_core::model::Label;
        use rawblow_core::quality::Verdict;
        let mut app = cull_app(3);
        app.items[0].entry.label = Label::Hold;
        app.items[2].entry.label = Label::Pick;
        let before: Vec<Label> = app.items.iter().map(|it| it.entry.label).collect();
        let results = vec![(0, Verdict::Good, None), (1, Verdict::Bad, None), (2, Verdict::Bad, None)];
        app.apply_cull_verdicts(results, Default::default(), 0, note_cfg());
        let after: Vec<Label> = app.items.iter().map(|it| it.entry.label).collect();
        assert_eq!(after, vec![Label::Pick, Label::Reject, Label::Reject]);
        assert_eq!(app.undo_stack.len(), 1, "컬링 한 번 = 되돌리기 한 단계");
        app.undo();
        let undone: Vec<Label> = app.items.iter().map(|it| it.entry.label).collect();
        assert_eq!(undone, before, "Ctrl+Z 한 번으로 실행 전 분류 전부 복원");
        app.redo();
        let redone: Vec<Label> = app.items.iter().map(|it| it.entry.label).collect();
        assert_eq!(redone, after);
    }

    #[test]
    fn cull_cache_without_needed_aesthetic_is_a_miss() {
        use rawblow_core::quality::{CullCriteria, Verdict};
        use std::time::{Duration, UNIX_EPOCH};
        let mtime = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let mut report = sample_report();
        report.aesthetic = None;
        let e = CullCacheEntry { mtime, sig: 7, report, dhash: None };
        let crit = CullCriteria { use_aesthetic: true, ..CullCriteria::default() };
        let cv = { let mut c = crit; c.use_aesthetic = false; c.verdict(&report) };
        assert_eq!(cv, Verdict::Good, "샘플 보고서는 CV 통과");
        // 미적 점수가 필요한 실행(임계 모드 CV 통과 / 상위 N)이면 점수 없는 보고서는 재사용하지 않는다.
        assert!(!super::cull_cache_usable(&e, mtime, 7, false, crit, 0));
        assert!(!super::cull_cache_usable(&e, mtime, 7, false, crit, 20));
        // 미적을 쓰지 않으면 그대로 적중.
        let no_ae = CullCriteria { use_aesthetic: false, ..crit };
        assert!(super::cull_cache_usable(&e, mtime, 7, false, no_ae, 0));
        // 점수가 있으면 적중, mtime·sig·dHash 조건은 그대로.
        let scored = CullCacheEntry { report: sample_report(), ..e.clone() };
        assert!(super::cull_cache_usable(&scored, mtime, 7, false, crit, 20));
        assert!(!super::cull_cache_usable(&scored, mtime, 8, false, crit, 20));
        assert!(!super::cull_cache_usable(&scored, mtime + Duration::from_secs(1), 7, false, crit, 20));
        assert!(!super::cull_cache_usable(&scored, mtime, 7, true, crit, 20));
        // 임계 모드에서 CV 탈락 컷은 점수가 필요 없다(CLIP-skip) → 점수 없이도 적중.
        let strict = CullCriteria { focus_thresh: 0.99, ..crit };
        assert!(super::cull_cache_usable(&e, mtime, 7, false, strict, 0));
        // …하지만 상위 N 모드에선 모든 컷에 점수가 필요하다.
        assert!(!super::cull_cache_usable(&e, mtime, 7, false, strict, 20));
    }

    #[test]
    fn tilt_text_never_shows_negative_zero() {
        use rawblow_core::config::Lang;
        use rawblow_core::quality::{CheckKind, CriterionCheck};
        let f = super::CullFact::Check(CriterionCheck { kind: CheckKind::Tilt, value: -0.04, limit: 3.0, fail: false });
        assert_eq!(super::cull_fact_text(Lang::Ko, &f), "기울기 0.0° (허용 3.0°)");
    }

    #[test]
    fn reason_numbers_agree_with_the_comparison_near_the_threshold() {
        use super::{cull_fact_text, CullFact};
        use rawblow_core::config::Lang;
        use rawblow_core::quality::{CheckKind, CriterionCheck};
        let chk = |kind, value, limit, fail| CullFact::Check(CriterionCheck { kind, value, limit, fail });
        let t = |f: CullFact| cull_fact_text(Lang::Ko, &f);
        // 반올림하면 같아 보이는 값은 자릿수를 늘려 판정 방향이 보이게.
        assert_eq!(t(chk(CheckKind::Focus, 0.449, 0.45, true)), "초점 미달 (0.449 < 0.450)");
        assert_eq!(t(chk(CheckKind::Exposure, 0.4499, 0.45, true)), "노출 미달 (0.4499 < 0.4500)");
        // 기울기는 막대 안에 크기(부호 없이)를, 경계면 자릿수를 늘려서.
        assert_eq!(t(chk(CheckKind::Tilt, 3.04, 3.0, true)), "기울기 초과 (|3.04°| > 3.00°)");
        assert_eq!(t(chk(CheckKind::Tilt, -3.04, 3.0, true)), "기울기 초과 (|3.04°| > 3.00°)");
        assert_eq!(t(chk(CheckKind::Tilt, -4.2, 3.0, true)), "기울기 초과 (|4.2°| > 3.0°)");
        assert_eq!(
            t(CullFact::SharpAi { score: 0.2999, min: 0.3 }),
            "AI 선명도 미달 (0.2999 < 0.3000)"
        );
        // 경계에서 멀면 예전 자릿수 그대로, 통과 문구도 그대로.
        assert_eq!(t(chk(CheckKind::Focus, 0.3, 0.45, true)), "초점 미달 (0.30 < 0.45)");
        assert_eq!(t(chk(CheckKind::Focus, 0.4504, 0.45, false)), "초점 0.45 (기준 0.45)");
        assert_eq!(t(chk(CheckKind::Tilt, -2.96, 3.0, false)), "기울기 -3.0° (허용 3.0°)");
    }

    #[test]
    fn cmp_nums_keeps_the_strict_direction() {
        use super::cmp_nums;
        use std::cmp::Ordering::{Greater, Less};
        assert_eq!(cmp_nums(0.30, 0.45, 2, Less), ("0.30".to_string(), "0.45".to_string()));
        assert_eq!(cmp_nums(0.449, 0.45, 2, Less), ("0.449".to_string(), "0.450".to_string()));
        assert_eq!(cmp_nums(3.04, 3.0, 1, Greater), ("3.04".to_string(), "3.00".to_string()));
        // 4자리로도 같아 보이면 값을 판정 쪽으로 내림·올림해 방향을 지킨다.
        assert_eq!(cmp_nums(0.449_999_96, 0.45, 2, Less), ("0.4499".to_string(), "0.4500".to_string()));
        assert_eq!(cmp_nums(3.000_001, 3.0, 1, Greater), ("3.0001".to_string(), "3.0000".to_string()));
        // 표시된 두 수의 대소가 항상 판정 방향과 같다(경계 주변 촘촘히).
        for k in 0..2000 {
            let limit = 0.45f32;
            let v = limit - (k as f32) * 1e-6 - f32::EPSILON;
            let (a, b) = cmp_nums(v, limit, 2, Less);
            assert!(a.parse::<f64>().unwrap() < b.parse::<f64>().unwrap(), "{v}: {a} < {b}");
        }
    }

    #[test]
    fn full_reason_line_near_threshold_matches_verdict() {
        use super::{build_cull_note, cull_note_lines};
        use rawblow_core::config::Lang;
        let mut c = note_cfg();
        c.focus_thresh = 0.45;
        c.tilt_max_deg = 3.0;
        let mut r = sample_report();
        r.face = None;
        r.focus.sharpness = 0.449;
        r.tilt = rawblow_core::quality::TiltReport { degrees: -3.04, confidence: 0.6 };
        let note = build_cull_note(&c, Some(&extra_with(r)), None, None, false);
        let lines = cull_note_lines(Lang::Ko, &note, false);
        assert_eq!(
            lines,
            vec![
                "AI 제안: 탈락".to_string(),
                "• 초점 미달 (0.449 < 0.450)".to_string(),
                "• 기울기 초과 (|3.04°| > 3.00°)".to_string(),
            ]
        );
    }

    #[test]
    fn nan_scores_do_not_crash_apply_and_count_as_missing() {
        use super::CullFact;
        use rawblow_core::model::Label;
        use rawblow_core::quality::Verdict;
        // 25장 연사(20장 넘음 — 정렬이 패닉할 수 있는 경로) + 상위 3장 모드. 4장마다 NaN 점수.
        let n = 25;
        let extras: std::collections::HashMap<usize, super::CullExtra> =
            (0..n).map(|i| (i, timed_extra(Some(100 + i as i64)))).collect();
        let cfg = rawblow_core::config::AiCullConfig {
            use_aesthetic: true, top_n: 3, use_burst: true, burst_gap_secs: 2, burst_keep: 2, ..note_cfg()
        };
        let score = |i: usize| if i % 4 == 1 { f32::NAN } else { (i * 7 % 25) as f32 / 25.0 };
        let results = (0..n).map(|i| (i, Verdict::Good, Some(score(i)))).collect();
        let mut app = cull_app(n);
        app.apply_cull_verdicts(results, extras, 0, cfg);
        let picks = app.items.iter().filter(|it| it.entry.label == Label::Pick).count();
        assert_eq!(picks, 2, "상위 3장 중 연사 유지 2장");
        for i in (0..n).filter(|i| i % 4 == 1) {
            assert_eq!(app.items[i].entry.label, Label::Reject);
            let note = app.items[i].cull_note.clone().unwrap();
            assert!(note.primary.contains(&CullFact::TopN { rank: None, n: 3 }), "NaN은 점수 없음: {i}");
        }
    }

    #[test]
    fn cull_edge_follows_the_most_demanding_enabled_check() {
        use super::cull_decode_edge;
        // (초점, 기울기, 얼굴, AI 선명도, 객체)
        assert_eq!(cull_decode_edge(false, false, false, false, false), 256);
        assert_eq!(cull_decode_edge(false, true, false, false, false), 512);
        assert_eq!(cull_decode_edge(true, true, true, true, true), super::AI_CULL_EDGE);
        // 검출기·AI 선명도는 모델 입력(640) 이상으로 디코드 — 256(EXIF 썸네일)로 재면 작은 얼굴을 놓친다.
        for (face, sharp, object) in [(true, false, false), (false, true, false), (false, false, true)] {
            assert_eq!(cull_decode_edge(false, false, face, sharp, object), 640);
            assert_eq!(cull_decode_edge(false, true, face, sharp, object), 640);
            assert_eq!(cull_decode_edge(true, false, face, sharp, object), super::AI_CULL_EDGE);
        }
        // HEIC는 요청의 75% 이상인 썸네일 항목만 쓴다(heif.rs) — 640의 75%=480이라 iPhone thmb(~320)로
        // 떨어지지 않고, 256처럼 썸네일(≤384) 경로를 타지도 않는다.
        assert!(cull_decode_edge(false, false, true, false, false) > 384);
    }

    /// 진행 중인 컬링 작업(채널만 있는 껍데기) — 시작 시점 세대를 담는다.
    fn idle_job(generation: u64) -> super::AiCullJob {
        let (_tx, rx) = crossbeam_channel::unbounded();
        super::AiCullJob {
            rx,
            cancel: Default::default(),
            progress: Default::default(),
            cache_hits: Default::default(),
            total: 4,
            generation,
            remap: None,
            target: rawblow_core::config::AiCullTarget::Label,
            cfg: note_cfg(),
        }
    }

    /// 시작 때 인덱스 기준 결과: 0·1 좋음, 2·3 탈락.
    fn done_by_start_index() -> super::CullDone {
        use rawblow_core::quality::Verdict;
        let v = (0..4).map(|i| (i, if i < 2 { Verdict::Good } else { Verdict::Bad }, None)).collect();
        let ex = (0..4).map(|i| (i, timed_extra(None))).collect();
        (v, ex)
    }

    #[test]
    fn ai_cull_results_follow_the_same_photos_after_capture_resort() {
        use rawblow_core::model::Label;
        let mut app = cull_app(4);
        app.ai_cull = Some(idle_job(app.generation));
        // 컬링 도중 촬영시간순 정렬이 끝나 같은 폴더의 순서만 바뀜.
        app.reorder_items(&[2, 0, 3, 1]);
        let job = app.ai_cull.take().unwrap();
        let (v, ex) = app.cull_done_for_items(&job, done_by_start_index()).expect("재정렬만 했으면 결과를 쓴다");
        app.apply_cull_verdicts(v, ex, 0, job.cfg.clone());
        let labels: Vec<(String, Label)> = app.items.iter().map(|it| (it.entry.stem.clone(), it.entry.label)).collect();
        let want = |s: &str, l| (s.to_string(), l);
        assert_eq!(
            labels,
            vec![
                want("IMG_0002", Label::Reject),
                want("IMG_0000", Label::Pick),
                want("IMG_0003", Label::Reject),
                want("IMG_0001", Label::Pick),
            ]
        );
        // 판정 근거(#91)도 같은 사진에.
        assert!(app.items.iter().all(|it| it.cull_note.is_some()));
    }

    #[test]
    fn ai_cull_results_are_still_dropped_when_the_folder_changes() {
        // open_folder는 세대만 올리고 작업은 그대로 둔다(config 저장 때문에 테스트에선 세대만 올린다).
        let mut app = cull_app(4);
        let job = idle_job(app.generation);
        app.generation += 1;
        assert!(app.cull_done_for_items(&job, done_by_start_index()).is_none());

        // 폴더를 바꾼 뒤 새 폴더의 촬영시간순 재정렬이 와도 옛 폴더 결과는 되살아나지 않는다.
        let mut app = cull_app(4);
        app.ai_cull = Some(idle_job(app.generation));
        app.generation += 1;
        app.reorder_items(&[3, 2, 1, 0]);
        let job = app.ai_cull.take().unwrap();
        assert!(app.cull_done_for_items(&job, done_by_start_index()).is_none());
    }
}
