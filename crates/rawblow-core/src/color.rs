//! 표시용 색 변환(#122).
//!
//! 기본은 임베디드 ICC를 sRGB로 바꾼다. 광색역 표시가 켜지면 목적지가 OS별로 바뀐다.
//! macOS는 Display P3, Windows는 모니터 ICC, Linux와 실패는 sRGB.
//! `color` 피처가 없으면 픽셀을 바꾸지 않는다.

/// 입력 색. 임베디드 ICC가 있으면 그것이 우선이다.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputColor<'a> {
    Icc(&'a [u8]),
    /// EXIF `ColorSpace` 0xFFFF + `InteroperabilityIndex` R03. ICC 바이트는 없다.
    AdobeRgb,
    Srgb,
}

/// 표시 목적지. 모니터 ICC 파싱이 실패하면 sRGB로 다시 변환한다.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OutputColor {
    Srgb,
    DisplayP3,
    Icc(Vec<u8>),
}

/// 이 창에서 쓸 수 있는 출력. 앱이 OS를 조사해 넘긴다.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OsColor {
    Linux,
    MacOs { layer_ok: bool },
    Windows { icc: Option<Vec<u8>>, acm_or_hdr: bool },
}

/// 화면에 알릴 출력 종류. 판정은 `effective_output`과 같지만 ICC 바이트를 복제하지 않는다.
/// `Srgb`와 `SrgbFallback`은 픽셀이 같아도(캐시 태그 0) 사용자에게 알릴 내용이 다르다.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputKind {
    /// 광색역 끔.
    Srgb,
    /// 켰지만 이 창에서 못 씀(맥 레이어 실패, 윈도우 ACM/HDR·프로파일 없음, 리눅스).
    SrgbFallback,
    DisplayP3,
    MonitorIcc,
}

/// 단일 보기 배지와 설정 「현재 출력」이 함께 쓰는 판정. 윈도우 probe는 `wide`와 상관없이
/// ICC를 돌려주므로 `os`만 보면 안 되고 `wide_gamut`을 먼저 본다.
pub fn output_kind(wide_gamut: bool, os: &OsColor) -> OutputKind {
    if !wide_gamut {
        return OutputKind::Srgb;
    }
    match os {
        OsColor::MacOs { layer_ok: true } => OutputKind::DisplayP3,
        OsColor::Windows { icc: Some(bytes), acm_or_hdr: false } if !bytes.is_empty() => {
            OutputKind::MonitorIcc
        }
        _ => OutputKind::SrgbFallback,
    }
}

/// 임베디드 ICC, 없으면 R03(Adobe RGB), 그 외 sRGB.
pub fn choose_input<'a>(
    icc: Option<&'a [u8]>,
    color_space: Option<u16>,
    interop: Option<&str>,
) -> InputColor<'a> {
    if let Some(profile) = icc.filter(|p| !p.is_empty()) {
        return InputColor::Icc(profile);
    }
    if color_space == Some(0xFFFF) && interop_is_r03(interop) {
        return InputColor::AdobeRgb;
    }
    InputColor::Srgb
}

fn interop_is_r03(interop: Option<&str>) -> bool {
    let Some(raw) = interop else { return false };
    let s = raw.trim().trim_matches('\0').trim();
    s.eq_ignore_ascii_case("R03")
}

/// 설정과 OS 상태를 표시 목적지로 접는다. 끄거나 폴백이면 sRGB.
pub fn effective_output(wide_gamut: bool, os: &OsColor) -> OutputColor {
    if !wide_gamut {
        return OutputColor::Srgb;
    }
    match os {
        OsColor::Linux => OutputColor::Srgb,
        OsColor::MacOs { layer_ok: false } => OutputColor::Srgb,
        OsColor::MacOs { layer_ok: true } => OutputColor::DisplayP3,
        OsColor::Windows { acm_or_hdr: true, .. } => OutputColor::Srgb,
        OsColor::Windows { icc: Some(bytes), acm_or_hdr: false } if !bytes.is_empty() => {
            OutputColor::Icc(bytes.clone())
        }
        OsColor::Windows { .. } => OutputColor::Srgb,
    }
}

impl OutputColor {
    /// 디스크 캐시 키에 섞을 값. sRGB는 0이라 기존 캐시 키를 유지한다.
    pub fn cache_tag(&self) -> u64 {
        match self {
            OutputColor::Srgb => 0,
            OutputColor::DisplayP3 => 1,
            OutputColor::Icc(bytes) => {
                let mut h = 0xcbf2_9ce4_8422_2325u64;
                for &b in bytes {
                    h ^= b as u64;
                    h = h.wrapping_mul(0x0000_0100_0000_01b3);
                }
                h | 0x8000_0000_0000_0000
            }
        }
    }
}

/// 모니터 변환 전 버퍼의 RGB 히스토그램(채널당 64칸). 앱의 기존 계산과 같다.
pub fn source_histogram(rgba: &[u8]) -> [[u32; 64]; 3] {
    let mut bins = [[0u32; 64]; 3];
    let px = rgba.len() / 4;
    if px == 0 {
        return bins;
    }
    let step = (px / 200_000).max(1);
    let mut i = 0;
    while i < px {
        let o = i * 4;
        bins[0][rgba[o] as usize >> 2] += 1;
        bins[1][rgba[o + 1] as usize >> 2] += 1;
        bins[2][rgba[o + 2] as usize >> 2] += 1;
        i += step;
    }
    bins
}

/// RGBA8을 표시 색으로 바꾼다. 바꿨으면 true. 실패·항등이면 false이고 버퍼는 그대로다.
pub fn convert_display(rgba: &mut [u8], input: InputColor<'_>, output: &OutputColor) -> bool {
    convert_display_inner(rgba, input, output, true)
}

/// RGBA8을 임베디드 ICC 기준으로 sRGB로 바꾼다. 수행했으면 true.
pub fn convert_to_srgb(rgba: &mut [u8], icc: &[u8]) -> bool {
    convert_display(rgba, InputColor::Icc(icc), &OutputColor::Srgb)
}

#[cfg(feature = "color")]
fn convert_display_inner(
    rgba: &mut [u8],
    input: InputColor<'_>,
    output: &OutputColor,
    fallback_output: bool,
) -> bool {
    if rgba.len() < 4 || !rgba.len().is_multiple_of(4) {
        return false;
    }
    // 픽셀은 이미 RGB로 풀려 있다. 회색조 프로파일은 RGB 입력 변환에 넣으면 채널이 어긋나므로
    // 한 채널로 따로 바꾸고, CMYK 등 RGB가 아닌 프로파일은 이 픽셀에 맞지 않으니 쓰지 않는다.
    let input = match input {
        InputColor::Icc(bytes) => match bytes.get(16..20) {
            Some(b"GRAY") if is_gray(rgba) => {
                return convert_gray(rgba, bytes, output)
                    || (fallback_output
                        && !matches!(output, OutputColor::Srgb)
                        && convert_gray(rgba, bytes, &OutputColor::Srgb));
            }
            Some(space) if space != b"RGB " => InputColor::Srgb,
            _ => input,
        },
        _ => input,
    };
    if matches!(input, InputColor::Srgb) && matches!(output, OutputColor::Srgb) {
        return false;
    }
    let mut input_profile = match input_profile(input) {
        Some(p) => p,
        None => return false,
    };
    let mut output_profile = match output_profile(output) {
        Some(p) => p,
        None if fallback_output && !matches!(output, OutputColor::Srgb) => {
            return convert_display_inner(rgba, input, &OutputColor::Srgb, false);
        }
        None => return false,
    };
    output_profile.precache_output_transform();
    input_profile.precache_output_transform();
    let transform = match qcms::Transform::new(
        &input_profile,
        &output_profile,
        qcms::DataType::RGBA8,
        qcms::Intent::Perceptual,
    ) {
        Some(t) => t,
        None if fallback_output && !matches!(output, OutputColor::Srgb) => {
            return convert_display_inner(rgba, input, &OutputColor::Srgb, false);
        }
        None => return false,
    };
    transform.apply(rgba);
    true
}

/// 모든 픽셀이 무채색(R=G=B)인가.
#[cfg(feature = "color")]
fn is_gray(rgba: &[u8]) -> bool {
    rgba.as_chunks::<4>().0.iter().all(|p| p[0] == p[1] && p[1] == p[2])
}

/// 회색조 프로파일을 가진 무채색 픽셀을 표시 색으로 바꾼다. 알파는 그대로 둔다.
#[cfg(feature = "color")]
fn convert_gray(rgba: &mut [u8], icc: &[u8], output: &OutputColor) -> bool {
    let (Some(input_profile), Some(mut output_profile)) =
        (qcms::Profile::new_from_slice(icc, false), output_profile(output))
    else {
        return false;
    };
    output_profile.precache_output_transform();
    let Some(transform) = qcms::Transform::new_to(
        &input_profile,
        &output_profile,
        qcms::DataType::Gray8,
        qcms::DataType::RGBA8,
        qcms::Intent::Perceptual,
    ) else {
        return false;
    };
    // 회색 값은 256가지뿐이라 표를 한 번 만들어 쓴다.
    let levels: Vec<u8> = (0..=255u8).collect();
    let mut table = vec![0u8; 256 * 4];
    transform.convert(&levels, &mut table);
    for p in rgba.as_chunks_mut::<4>().0 {
        let o = p[0] as usize * 4;
        p[..3].copy_from_slice(&table[o..o + 3]);
    }
    true
}

#[cfg(not(feature = "color"))]
fn convert_display_inner(
    _rgba: &mut [u8],
    _input: InputColor<'_>,
    _output: &OutputColor,
    _fallback_output: bool,
) -> bool {
    false
}

#[cfg(feature = "color")]
fn input_profile(input: InputColor<'_>) -> Option<Box<qcms::Profile>> {
    match input {
        InputColor::Srgb => Some(qcms::Profile::new_sRGB()),
        InputColor::AdobeRgb => adobe_rgb(),
        InputColor::Icc(bytes) => qcms::Profile::new_from_slice(bytes, false),
    }
}

#[cfg(feature = "color")]
fn output_profile(output: &OutputColor) -> Option<Box<qcms::Profile>> {
    match output {
        OutputColor::Srgb => Some(qcms::Profile::new_sRGB()),
        OutputColor::DisplayP3 => display_p3(),
        OutputColor::Icc(bytes) => qcms::Profile::new_from_slice(bytes, false),
    }
}

#[cfg(feature = "color")]
fn xy(x: f64, y: f64) -> qcms::CIE_xyY {
    qcms::CIE_xyY { x, y, Y: 1.0 }
}

/// Display P3 프라이머리. qcms는 감마 곡선만 공개라 전달 특성은 2.2로 둔다.
#[cfg(feature = "color")]
fn display_p3() -> Option<Box<qcms::Profile>> {
    qcms::Profile::new_rgb_with_gamma_set(
        xy(0.3127, 0.3290),
        qcms::CIE_xyYTRIPLE {
            red: xy(0.680, 0.320),
            green: xy(0.265, 0.690),
            blue: xy(0.150, 0.060),
        },
        2.2,
        2.2,
        2.2,
    )
}

/// Adobe RGB (1998). D65, 감마 2.2.
#[cfg(feature = "color")]
fn adobe_rgb() -> Option<Box<qcms::Profile>> {
    qcms::Profile::new_rgb_with_gamma_set(
        xy(0.3127, 0.3290),
        qcms::CIE_xyYTRIPLE {
            red: xy(0.6400, 0.3300),
            green: xy(0.2100, 0.7100),
            blue: xy(0.1500, 0.0600),
        },
        2.2,
        2.2,
        2.2,
    )
}
