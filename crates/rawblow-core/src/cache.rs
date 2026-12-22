//! 썸네일 디스크 캐시 (#22).
//!
//! 그리드/필름스트립 썸네일을 OS 캐시 폴더에 JPEG로 보관해, 폴더를 닫았다 다시 열어도
//! 재디코딩 없이 즉시 표시한다. 캐시 키는 `(포맷버전 + 절대경로 + 파일크기 + 수정시각 +
//! 최대변)`의 해시 — 원본 파일이 바뀌면 키가 달라져 자동으로 재디코딩된다(stale 방지).
//! 저장은 임시파일 → rename 으로 원자적이라, 동시 디코딩/중도 종료에도 깨진 파일이 안 남는다.
//!
//! 캐시는 best-effort다: 읽기/쓰기 실패는 모두 무시하고 정상 디코딩 경로로 폴백한다.

use crate::decode::DecodedImage;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// 캐시 포맷 버전. 썸네일 생성 방식이 바뀌면 올려서 기존 캐시를 무효화한다.
///
/// 2: CR3(ISO BMFF) Orientation 검출 추가. 캐시에는 **회전이 적용된 픽셀**이 들어가는데
///    (decode.rs `finish()`가 저장 전에 회전) 키는 경로·크기·mtime만 쓴다 — 원본 파일은
///    그대로이므로 버전을 올리지 않으면 이미 캐시된 CR3 썸네일·프리뷰가 영영 눕혀진 채로
///    남고 ORIG만 바로 서는 불일치가 생긴다.
/// 3: 회색조·CMYK 프로파일 사진의 색, 깨진 EXIF 항목이 있는 사진의 회전, 4000px대 임베디드
///    프리뷰의 크기를 바로잡았다. 모두 캐시에 저장되는 픽셀이 달라지는 수정이다.
const CACHE_VERSION: u32 = 3;
/// HEIC/HEIF 키에만 섞는 염. v0.6.1은 HEIC 썸네일을 **회전 없이** 저장했다(컨테이너 JPEG를
/// orient=1로 디코딩). v0.6.2가 회전을 고쳐도 키가 같으면 그 눕힌 썸네일이 계속 뜬다 —
/// CACHE_VERSION을 올리면 모든 포맷 캐시가 날아가므로 HEIC만 무효화한다.
const HEIC_KEY_SALT: &[u8] = b"heic-orient-1";
/// 저장 JPEG 품질(썸네일이라 85면 충분히 작고 깨끗하다). env `RB_CACHE_Q`로 스윕 가능.
fn jpeg_quality() -> u8 {
    static C: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *C.get_or_init(|| {
        std::env::var("RB_CACHE_Q")
            .ok()
            .and_then(|s| s.parse::<u8>().ok())
            .filter(|&q| (1..=100).contains(&q))
            .unwrap_or(85)
    })
}

/// 임시파일 이름 충돌 방지용 전역 시퀀스(같은 키를 여러 스레드가 동시에 쓰는 경우 대비).
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
/// 정리(trim)가 동시에 여러 번 도는 것을 막는 플래그(중복 삭제·과다 제거 방지).
static TRIM_RUNNING: AtomicBool = AtomicBool::new(false);

/// FNV-1a(64비트) 누산. std DefaultHasher와 달리 알고리즘이 코드에 고정돼 있어,
/// Rust 툴체인/표준라이브러리 버전이 바뀌어도 같은 입력은 항상 같은 키를 낸다(재시작·업그레이드 후에도 캐시 유지).
fn fnv1a(h: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *h ^= b as u64;
        *h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
}

/// 파일 신원(경로+크기+수정시각)과 썸네일 변 길이로부터 안정적인 캐시 키(16진수)를 만든다.
/// 메타데이터를 못 읽으면 None → 캐시 비활성(정상 디코딩).
pub fn thumb_key(path: &Path, max_edge: u32) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    let len = meta.len();
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    fnv1a(&mut h, &CACHE_VERSION.to_le_bytes());
    fnv1a(&mut h, path.to_string_lossy().as_bytes());
    fnv1a(&mut h, &len.to_le_bytes());
    fnv1a(&mut h, &mtime.to_le_bytes());
    fnv1a(&mut h, &max_edge.to_le_bytes());
    if crate::heif::is_heic_path(path) {
        fnv1a(&mut h, HEIC_KEY_SALT);
    }
    Some(format!("{h:016x}"))
}

/// sRGB(태그 0)는 기존 키를 그대로 둔다. 다른 출력은 접미사를 붙여 캐시가 섞이지 않게 한다.
pub fn with_output_tag(key: String, tag: u64) -> String {
    if tag == 0 {
        key
    } else {
        format!("{key}-{tag:016x}")
    }
}

fn histo_path(cache_dir: &Path, key: &str) -> PathBuf {
    cache_dir.join(format!("{key}.histo"))
}

/// 변환 전 히스토그램(채널 3 × 64칸, little-endian u32). 없거나 길이가 다르면 None.
fn read_histo(cache_dir: &Path, key: &str) -> Option<[[u32; 64]; 3]> {
    let bytes = std::fs::read(histo_path(cache_dir, key)).ok()?;
    if bytes.len() != 64 * 3 * 4 {
        return None;
    }
    let mut bins = [[0u32; 64]; 3];
    for (ch, row) in bins.iter_mut().enumerate() {
        for (i, bin) in row.iter_mut().enumerate() {
            let o = (ch * 64 + i) * 4;
            *bin = u32::from_le_bytes(bytes[o..o + 4].try_into().ok()?);
        }
    }
    Some(bins)
}

fn write_histo(cache_dir: &Path, key: &str, bins: &[[u32; 64]; 3]) {
    let mut bytes = Vec::with_capacity(64 * 3 * 4);
    for bin in bins.iter().flatten() {
        bytes.extend_from_slice(&bin.to_le_bytes());
    }
    let _ = std::fs::write(histo_path(cache_dir, key), bytes);
}

fn entry_path(cache_dir: &Path, key: &str) -> PathBuf {
    cache_dir.join(format!("{key}.jpg"))
}

/// 캐시에 해당 키 항목이 존재하는지 메타데이터만으로 확인한다(디코딩 없음).
/// 백그라운드 프리페치(#1·#2)에서 이미 캐시된 썸네일의 재디코딩을 건너뛰는 데 쓴다.
pub fn exists(cache_dir: &Path, key: &str) -> bool {
    std::fs::metadata(entry_path(cache_dir, key))
        .map(|m| m.is_file())
        .unwrap_or(false)
}

/// 캐시에서 썸네일을 읽는다(없거나 파손 시 None).
pub fn load(cache_dir: &Path, key: &str) -> Option<DecodedImage> {
    let bytes = std::fs::read(entry_path(cache_dir, key)).ok()?;
    let rgba = image::load_from_memory(&bytes).ok()?.to_rgba8();
    let (width, height) = (rgba.width(), rgba.height());
    if width == 0 || height == 0 {
        return None;
    }
    Some(DecodedImage {
        width,
        height,
        rgba: rgba.into_raw(),
        color_managed: true, // 저장 시점에 이미 표시 색으로 매니징됨
        full_raw: false,
        source_histo: read_histo(cache_dir, key),
    })
}

/// 썸네일을 캐시에 JPEG로 저장한다(임시파일 → rename, 원자적). 실패는 무시한다.
pub fn store(cache_dir: &Path, key: &str, img: &DecodedImage) {
    if img.width == 0 || img.height == 0 {
        return;
    }
    let expected = (img.width as usize) * (img.height as usize) * 4;
    if img.rgba.len() != expected {
        return; // 손상된 버퍼는 저장하지 않는다.
    }
    if std::fs::create_dir_all(cache_dir).is_err() {
        return;
    }
    // RGBA → RGB. 썸네일은 불투명 사진이라 알파 제거는 무손실 의미다.
    let mut rgb = Vec::with_capacity((img.width as usize) * (img.height as usize) * 3);
    for px in img.rgba.as_chunks::<4>().0 {
        rgb.extend_from_slice(&px[..3]);
    }
    let mut buf = Vec::new();
    {
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, jpeg_quality());
        if enc
            .encode(&rgb, img.width, img.height, image::ExtendedColorType::Rgb8)
            .is_err()
        {
            return;
        }
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = cache_dir.join(format!(".tmp-{}-{}", std::process::id(), seq));
    if std::fs::write(&tmp_path, &buf).is_err() {
        return;
    }
    if std::fs::rename(&tmp_path, entry_path(cache_dir, key)).is_err() {
        let _ = std::fs::remove_file(&tmp_path); // rename 실패 시 임시파일 청소.
        return;
    }
    if let Some(bins) = &img.source_histo {
        write_histo(cache_dir, key, bins);
    } else {
        let _ = std::fs::remove_file(histo_path(cache_dir, key));
    }
}

/// 캐시 폴더의 총 바이트 수(파일 합). 폴더가 없으면 0.
pub fn dir_size(cache_dir: &Path) -> u64 {
    let mut total = 0u64;
    if let Ok(rd) = std::fs::read_dir(cache_dir) {
        for e in rd.flatten() {
            if let Ok(m) = e.metadata() {
                if m.is_file() {
                    total += m.len();
                }
            }
        }
    }
    total
}

/// 캐시가 `max_bytes`를 초과하면 mtime이 오래된 `.jpg`부터 지워 상한 이하로 맞춘다(best-effort).
pub fn trim(cache_dir: &Path, max_bytes: u64) {
    trim_ext(cache_dir, max_bytes, "jpg")
}

/// 확장자 `ext`인 파일만 대상으로 trim(#112 지도 PNG).
pub fn trim_ext(cache_dir: &Path, max_bytes: u64, ext: &str) {
    if max_bytes == 0 {
        return; // 무제한.
    }
    if TRIM_RUNNING.swap(true, Ordering::AcqRel) {
        return; // 이미 정리 중.
    }
    let mut files: Vec<(PathBuf, u64, std::time::SystemTime)> = Vec::new();
    let mut total: u64 = 0;
    if let Ok(rd) = std::fs::read_dir(cache_dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().and_then(|s| s.to_str()).map(|s| s.eq_ignore_ascii_case(ext)) != Some(true) {
                continue;
            }
            if let Ok(m) = e.metadata() {
                if m.is_file() {
                    total += m.len();
                    files.push((p, m.len(), m.modified().unwrap_or(std::time::UNIX_EPOCH)));
                }
            }
        }
    }
    if total > max_bytes {
        files.sort_by_key(|(_, _, t)| *t); // 오래된 것 먼저.
        for (p, sz, _) in files {
            if total <= max_bytes {
                break;
            }
            if std::fs::remove_file(&p).is_ok() {
                total = total.saturating_sub(sz);
                if p.extension().and_then(|s| s.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("jpg"))
                {
                    let mut side = p.clone();
                    side.set_extension("histo");
                    let _ = std::fs::remove_file(side);
                }
            }
        }
    }
    TRIM_RUNNING.store(false, Ordering::Release);
}

/// 캐시 파일을 모두 지운다(폴더 자체는 남긴다). 폴더가 없어도 Ok.
pub fn clear(cache_dir: &Path) -> std::io::Result<()> {
    if let Ok(rd) = std::fs::read_dir(cache_dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_file() {
                let _ = std::fs::remove_file(p);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// v0.6.1 키 공식 그대로(염 없음).
    fn old_key(path: &Path, max_edge: u32) -> String {
        let meta = std::fs::metadata(path).unwrap();
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        fnv1a(&mut h, &CACHE_VERSION.to_le_bytes());
        fnv1a(&mut h, path.to_string_lossy().as_bytes());
        fnv1a(&mut h, &meta.len().to_le_bytes());
        fnv1a(&mut h, &mtime.to_le_bytes());
        fnv1a(&mut h, &max_edge.to_le_bytes());
        format!("{h:016x}")
    }

    #[test]
    fn heic_keys_change_other_keys_stay() {
        // v0.6.1이 회전 없이 저장한 HEIC 썸네일만 버리고, 다른 포맷 캐시는 그대로 쓴다.
        let dir = tempfile::tempdir().unwrap();
        for name in ["a.heic", "b.HEIF"] {
            let p = dir.path().join(name);
            std::fs::write(&p, b"x").unwrap();
            assert_ne!(thumb_key(&p, 320).unwrap(), old_key(&p, 320), "{name}");
        }
        for name in ["a.jpg", "b.CR3"] {
            let p = dir.path().join(name);
            std::fs::write(&p, b"x").unwrap();
            assert_eq!(thumb_key(&p, 320).unwrap(), old_key(&p, 320), "{name}");
        }
    }

    #[test]
    fn output_tag_zero_keeps_the_key() {
        assert_eq!(with_output_tag("abcd".into(), 0), "abcd");
        assert_eq!(with_output_tag("abcd".into(), 1), "abcd-0000000000000001");
    }

    #[test]
    fn histo_sidecar_roundtrips_and_missing_is_none() {
        let dir = tempfile::tempdir().unwrap();
        let cdir = dir.path();
        let mut bins = [[0u32; 64]; 3];
        bins[0][32] = 7;
        let img = DecodedImage {
            width: 2,
            height: 2,
            rgba: vec![255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255],
            color_managed: true,
            full_raw: false,
            source_histo: Some(bins),
        };
        store(cdir, "k", &img);
        let got = load(cdir, "k").unwrap();
        assert_eq!(got.source_histo, Some(bins));
        let bare = DecodedImage { source_histo: None, ..img };
        store(cdir, "k", &bare);
        assert_eq!(load(cdir, "k").unwrap().source_histo, None);
    }
}
