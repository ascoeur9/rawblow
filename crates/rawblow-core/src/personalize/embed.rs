//! CLIP preprocessing and inference for exported image embedding models.

use crate::decode::DecodedImage;

pub const CLIP_INPUT_SIDE: usize = 224;
pub const CLIP_MEAN: [f32; 3] = [0.481_454_66, 0.457_827_5, 0.408_210_73];
pub const CLIP_STD: [f32; 3] = [0.268_629_54, 0.261_302_6, 0.275_777_1];

/// Resize RGBA to a square and lay out normalized RGB channels in separate planes.
pub fn preprocess_clip_224(img: &DecodedImage) -> Option<Vec<f32>> {
    let bytes = (img.width as usize)
        .checked_mul(img.height as usize)?
        .checked_mul(4)?;
    if bytes == 0 {
        return None;
    }
    let rgba = image::RgbaImage::from_raw(img.width, img.height, img.rgba.get(..bytes)?.to_vec())?;
    let side = CLIP_INPUT_SIDE as u32;
    let rgb = image::DynamicImage::ImageRgba8(rgba)
        .resize_exact(side, side, image::imageops::FilterType::CatmullRom)
        .to_rgb8();
    let plane = CLIP_INPUT_SIDE * CLIP_INPUT_SIDE;
    let mut chw = vec![0.0; 3 * plane];
    for (i, pixel) in rgb.pixels().enumerate() {
        for c in 0..3 {
            chw[c * plane + i] = (pixel[c] as f32 / 255.0 - CLIP_MEAN[c]) / CLIP_STD[c];
        }
    }
    Some(chw)
}

#[cfg(feature = "ai")]
pub use detail::EmbedModel;

#[cfg(feature = "ai")]
mod detail {
    use super::{preprocess_clip_224, DecodedImage, CLIP_INPUT_SIDE};
    use crate::personalize::types::{l2_normalize, BackboneId};
    use crate::quality::Accel;
    use ort::{session::Session, value::Tensor};
    use std::{path::Path, sync::Mutex};

    pub struct EmbedModel {
        session: Mutex<Session>,
        backbone: BackboneId,
    }

    impl EmbedModel {
        pub fn load(path: &Path, backbone: BackboneId) -> Result<Self, String> {
            Self::load_tuned(path, backbone, Accel::Auto, None)
        }

        pub fn load_tuned(
            path: &Path,
            backbone: BackboneId,
            accel: Accel,
            intra: Option<usize>,
        ) -> Result<Self, String> {
            let mut builder = Session::builder().map_err(|e| format!("ort builder: {e}"))?;
            // 인자 > 환경변수(RB_INTRA, 벤치용) 순으로 intra-op 스레드 수를 정한다.
            let intra =
                intra.or_else(|| std::env::var("RB_INTRA").ok().and_then(|s| s.parse().ok()));
            if let Some(n) = intra {
                builder = builder
                    .with_intra_threads(n)
                    .map_err(|e| format!("ort intra: {e}"))?;
            }
            if matches!(accel, Accel::Gpu) {
                #[cfg(target_os = "macos")]
                {
                    // 벤치용: RB_GPU_EP=webgpu로 WebGPU, 기본은 CoreML(MLProgram+ANE+FastPrediction).
                    if std::env::var("RB_GPU_EP").as_deref() == Ok("webgpu") {
                        builder = builder
                            .with_execution_providers([ort::ep::WebGPU::default().build()])
                            .map_err(|e| format!("ort webgpu ep: {e}"))?;
                    } else {
                        use ort::ep::coreml::{ComputeUnits, ModelFormat, SpecializationStrategy};
                        // MLProgram = 더 많은 op 지원(트랜스포머 분할 감소) + fp16. ANE 우선.
                        let cu = match std::env::var("RB_CU").as_deref() {
                            Ok("ane") => ComputeUnits::CPUAndNeuralEngine,
                            Ok("gpu") => ComputeUnits::CPUAndGPU,
                            Ok("cpu") => ComputeUnits::CPUOnly,
                            _ => ComputeUnits::All,
                        };
                        let fmt = if std::env::var("RB_FMT").as_deref() == Ok("nn") {
                            ModelFormat::NeuralNetwork
                        } else {
                            ModelFormat::MLProgram
                        };
                        // 컴파일된 CoreML 모델을 캐시 → 재실행 시 ~2s 컴파일 생략(작은 컬링에서 큰 차이).
                        let cache_dir = crate::config::config_dir().join("coreml-cache");
                        let _ = std::fs::create_dir_all(&cache_dir);
                        let coreml = ort::ep::CoreML::default()
                            .with_model_format(fmt)
                            .with_compute_units(cu)
                            .with_specialization_strategy(SpecializationStrategy::FastPrediction)
                            .with_model_cache_dir(cache_dir.to_string_lossy())
                            .build();
                        builder = builder
                            .with_execution_providers([coreml])
                            .map_err(|e| format!("ort coreml ep: {e}"))?;
                    }
                }
                #[cfg(target_os = "windows")]
                {
                    builder = builder
                        .with_execution_providers([ort::ep::WebGPU::default().build()])
                        .map_err(|e| format!("ort webgpu ep: {e}"))?;
                }
            }
            let session = builder
                .commit_from_file(path)
                .map_err(|e| format!("ort load {}: {e}", path.display()))?;
            Ok(Self {
                session: Mutex::new(session),
                backbone,
            })
        }

        pub fn backbone(&self) -> &BackboneId {
            &self.backbone
        }

        pub fn embed(&self, img: &DecodedImage) -> Result<Vec<f32>, String> {
            self.embed_batch(&[img])?
                .pop()
                .ok_or_else(|| "missing embedding".to_string())
        }

        pub fn embed_batch(&self, imgs: &[&DecodedImage]) -> Result<Vec<Vec<f32>>, String> {
            let Some((first, rest)) = imgs.split_first() else {
                return Ok(Vec::new());
            };
            let mut chw = preprocess_clip_224(first).ok_or("invalid image at batch index 0")?;
            let extra = chw
                .len()
                .checked_mul(rest.len())
                .ok_or("CLIP batch too large")?;
            chw.try_reserve_exact(extra)
                .map_err(|e| format!("CLIP batch allocation: {e}"))?;
            for (i, img) in rest.iter().enumerate() {
                chw.extend(
                    preprocess_clip_224(img)
                        .ok_or_else(|| format!("invalid image at batch index {}", i + 1))?,
                );
            }
            let batch = imgs.len();
            let tensor = Tensor::from_array(([batch, 3, CLIP_INPUT_SIDE, CLIP_INPUT_SIDE], chw))
                .map_err(|e| format!("ort tensor: {e}"))?;
            let mut session = self.session.lock().map_err(|_| "ort session poisoned")?;
            let input = session
                .inputs()
                .first()
                .ok_or("missing CLIP image input")?
                .name()
                .to_string();
            let outputs = session
                .run(ort::inputs![input => tensor])
                .map_err(|e| format!("ort run: {e}"))?;
            let output = outputs
                .values()
                .next()
                .ok_or("missing CLIP embedding output")?;
            let (shape, data) = output
                .try_extract_tensor::<f32>()
                .map_err(|e| format!("ort extract: {e}"))?;
            let &[rows, dim] = &shape[..] else {
                return Err(format!("expected [batch, dim] embedding, got {shape:?}"));
            };
            let dim = usize::try_from(dim).map_err(|_| "invalid embedding dimension")?;
            if rows != batch as i64 || dim == 0 || batch.checked_mul(dim) != Some(data.len()) {
                return Err(format!(
                    "invalid embedding shape {shape:?} for batch {batch}"
                ));
            }
            if let Some(expected) = self.backbone.expected_dim() {
                if dim != expected {
                    return Err(format!(
                        "expected embedding dimension {expected}, got {dim}"
                    ));
                }
            }
            data.chunks_exact(dim)
                .enumerate()
                .map(|(i, row)| {
                    l2_normalize(row).ok_or_else(|| {
                        format!("invalid embedding norm or non-finite value at batch index {i}")
                    })
                })
                .collect()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::personalize::types::{BackboneId, ColdStartPrior};
    use serde_json::json;

    #[test]
    fn preprocess_validates_dimensions_and_buffer() {
        let mut img = image(0, 2, vec![]);
        assert!(preprocess_clip_224(&img).is_none());
        img.width = 2;
        img.rgba = vec![0; 15];
        assert!(preprocess_clip_224(&img).is_none());
        img.width = u32::MAX;
        img.height = u32::MAX;
        assert!(preprocess_clip_224(&img).is_none());
    }

    fn image(width: u32, height: u32, rgba: Vec<u8>) -> DecodedImage {
        DecodedImage {
            width,
            height,
            rgba,
            color_managed: false,
            full_raw: false,
            source_histo: None,
        }
    }

    #[test]
    fn preprocess_normalizes_each_rgb_plane() {
        let pixel = [0, 128, 255, 255];
        let chw = preprocess_clip_224(&image(3, 2, pixel.repeat(6))).unwrap();
        assert_eq!(chw.len(), 3 * 224 * 224);
        for (c, plane) in chw.as_chunks::<{ 224 * 224 }>().0.iter().enumerate() {
            let expected = (pixel[c] as f32 / 255.0 - CLIP_MEAN[c]) / CLIP_STD[c];
            assert!(plane.iter().all(|&v| v.is_finite() && v == expected));
        }
    }

    #[test]
    fn exported_prior_scores_good_and_portrait_independently() {
        let mut x = vec![0.0_f32; 512];
        let mut y = x.clone();
        x[0] = 1.0;
        y[1] = 1.0;
        let axes: Vec<_> = [
            ("quality", "a high quality photo", "a low quality photo"),
            ("genre_portrait", "a portrait of a person", "a landscape scenery without people"),
            ("sharp", "a sharp in-focus photo", "a blurry out-of-focus photo"),
            ("compose", "a well composed photo", "a poorly composed snapshot"),
        ].iter().map(|(name, pos, neg)| json!({
            "name": name, "positive_prompt": pos, "negative_prompt": neg, "positive_emb": y, "negative_emb": x
        })).collect();
        let prior: ColdStartPrior = serde_json::from_value(json!({
            "format_version": 1, "backbone": "clip_vit_b32", "dim": 512, "logit_scale": 2.0,
            "good_prompt": "Good photo.", "bad_prompt": "Bad photo.", "good_text_emb": x, "bad_text_emb": y, "axes": axes
        })).unwrap();
        prior.validate().unwrap();
        assert_eq!(prior.backbone, BackboneId::ClipViTB32);
        assert!((prior.zero_shot_score(&x).unwrap() - 0.880797).abs() < 1e-6);
        assert!((prior.score_axis(&x, "genre_portrait").unwrap() - 0.119203).abs() < 1e-6);
    }
}
