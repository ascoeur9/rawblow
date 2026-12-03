//! 폴더 공통 표시 조정(#130).
//!
//! 디코드된 RGBA8에 노출·색온도·대비·그레인을 입힌다. 네 값이 모두 0이거나
//! 비교 키를 누르고 있으면 입력 바이트를 그대로 돌려준다. 알파와 4바이트에
//! 못 미치는 꼬리는 건드리지 않는다.
//!
//! 적용 순서: 노출(EV 게인) → 색온도(켈빈 차이) → 대비(0.5 기준) → 그레인.
//! 그레인은 픽셀 인덱스로 정해지는 값이라 같은 버퍼는 항상 같은 결과가 된다.
//!
//! 색온도는 촬영 당시 값을 모르므로 켈빈 **차이**로 받는다. 기준 [`TEMP_REF_K`](주광)로 찍힌
//! 화이트밸런스를 `기준 + 차이`로 다시 맞춘 것처럼 R·B를 곱한다. 카메라 WB처럼 값이 클수록
//! 따뜻해진다(+500K는 주황 쪽, −500K는 파랑 쪽).

use serde::{Deserialize, Serialize};

/// 폴더에 공통으로 거는 표시 조정. 사진마다 다른 값은 두지 않는다.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[serde(default)]
pub struct Adjust {
    /// −2~+2 EV. 양수는 밝게.
    pub exposure: f32,
    /// 켈빈 차이 −2500~+2500K. 양수는 따뜻하게(R↑ B↓), 음수는 차갑게.
    /// 키 이름을 바꿔 옛(−1~+1) 값은 읽지 않는다.
    pub temp_k: f32,
    /// −1~+1. 0.5를 축으로 벌리거나 모은다.
    pub contrast: f32,
    /// 0~1. 0이면 그레인 없음.
    pub grain: f32,
}

impl Default for Adjust {
    fn default() -> Self {
        Self {
            exposure: 0.0,
            temp_k: 0.0,
            contrast: 0.0,
            grain: 0.0,
        }
    }
}

impl Adjust {
    /// 네 값이 모두 정확히 0이면 픽셀을 바꾸지 않는다.
    pub fn is_neutral(self) -> bool {
        self.exposure == 0.0
            && self.temp_k == 0.0
            && self.contrast == 0.0
            && self.grain == 0.0
    }

    /// 슬라이더 범위 밖·비정상 값은 범위 안으로 모은다. 비정상은 0.
    pub fn clamped(self) -> Self {
        Self {
            exposure: finite(self.exposure, -2.0, 2.0),
            temp_k: finite(self.temp_k, -TEMP_RANGE_K, TEMP_RANGE_K),
            contrast: finite(self.contrast, -1.0, 1.0),
            grain: finite(self.grain, 0.0, 1.0),
        }
    }
}

/// 색온도 기준(주광). 차이 0이면 배율 1.
pub const TEMP_REF_K: f32 = 5500.0;
/// 색온도 차이 한계(K). 기준 5500K에서 3000K(텅스텐)~8000K(그늘).
pub const TEMP_RANGE_K: f32 = 2500.0;

/// 흑체 색온도 `t`(K)의 백색점을 선형 sRGB로. Kim et al.(2002) 플랑크 궤적 근사(1667~25000K).
fn planck_rgb(t: f32) -> [f32; 3] {
    let t = t.clamp(1667.0, 25000.0) as f64;
    let (t2, t3) = (t * t, t * t * t);
    let x = if t <= 4000.0 {
        -0.2661239e9 / t3 - 0.2343589e6 / t2 + 0.8776956e3 / t + 0.179910
    } else {
        -3.0258469e9 / t3 + 2.1070379e6 / t2 + 0.2226347e3 / t + 0.240390
    };
    let y = if t <= 2222.0 {
        -1.1063814 * x * x * x - 1.34811020 * x * x + 2.18555832 * x - 0.20219683
    } else if t <= 4000.0 {
        -0.9549476 * x * x * x - 1.37418593 * x * x + 2.09137015 * x - 0.16748867
    } else {
        3.0817580 * x * x * x - 5.87338670 * x * x + 3.75112997 * x - 0.37001483
    };
    let (xx, zz) = (x / y, (1.0 - x - y) / y);
    [
        (3.2404542 * xx - 1.5371385 - 0.4985314 * zz) as f32,
        (-0.9692660 * xx + 1.8760108 + 0.0415560 * zz) as f32,
        (0.0556434 * xx - 0.2040259 + 1.0572252 * zz) as f32,
    ]
}

/// 켈빈 차이를 감마 인코딩된 R·B 배율로(G는 1). 화이트밸런스를 기준에서 `기준+dk`로 다시
/// 맞춘 것: 선형 배율 = 기준 백색 / 새 백색, 이를 G로 나눠 밝기를 두고 인코딩 공간(감마 2.2)으로.
pub fn temp_gains(dk: f32) -> (f32, f32) {
    let dk = finite(dk, -TEMP_RANGE_K, TEMP_RANGE_K);
    if dk == 0.0 {
        return (1.0, 1.0);
    }
    let a = planck_rgb(TEMP_REF_K);
    let w = planck_rgb(TEMP_REF_K + dk);
    let g = a[1] / w[1];
    let enc = |lin: f32| (lin / g).max(0.0).powf(1.0 / 2.2);
    (enc(a[0] / w[0]), enc(a[2] / w[2]))
}

/// 화면에 올릴 RGBA. `compare_held`이거나 조정이 0이면 `src`와 바이트가 같다.
pub fn display_rgba(src: &[u8], adj: Adjust, compare_held: bool) -> Vec<u8> {
    if compare_held || adj.is_neutral() {
        return src.to_vec();
    }
    let adj = adj.clamped();
    if adj.is_neutral() {
        return src.to_vec();
    }
    let mut out = src.to_vec();
    apply_pixels(&mut out, adj);
    out
}

fn finite(x: f32, lo: f32, hi: f32) -> f32 {
    if x.is_finite() {
        x.clamp(lo, hi)
    } else {
        0.0
    }
}

fn to_u8(c: f32) -> u8 {
    (c.clamp(0.0, 1.0) * 255.0).round() as u8
}

/// 그레인 진폭(0..1 공간). 1일 때 약 ±0.12.
const GRAIN_AMP: f32 = 0.12;

fn grain_signed(pixel: u32) -> f32 {
    let mut x = pixel.wrapping_mul(0x9E37_79B1).wrapping_add(0xA5A5_A5A5);
    x ^= x >> 16;
    x = x.wrapping_mul(0x7FEB_352D);
    let u = (x & 0xFFFF) as f32 / 65535.0;
    u * 2.0 - 1.0
}

fn apply_pixels(buf: &mut [u8], adj: Adjust) {
    let exp = finite(adj.exposure, -2.0, 2.0);

    let contrast = finite(adj.contrast, -1.0, 1.0);
    let grain = finite(adj.grain, 0.0, 1.0);
    let gain = 2f32.powf(exp);
    let (rk, bk) = temp_gains(adj.temp_k);
    let ck = 1.0 + contrast;
    let n = buf.len() / 4;
    for i in 0..n {
        let o = i * 4;
        let mut r = buf[o] as f32 / 255.0 * gain * rk;
        let mut g = buf[o + 1] as f32 / 255.0 * gain;
        let mut b = buf[o + 2] as f32 / 255.0 * gain * bk;
        r = (r - 0.5) * ck + 0.5;
        g = (g - 0.5) * ck + 0.5;
        b = (b - 0.5) * ck + 0.5;
        if grain > 0.0 {
            let off = grain_signed(i as u32) * grain * GRAIN_AMP;
            r += off;
            g += off;
            b += off;
        }
        buf[o] = to_u8(r);
        buf[o + 1] = to_u8(g);
        buf[o + 2] = to_u8(b);
    }
}
