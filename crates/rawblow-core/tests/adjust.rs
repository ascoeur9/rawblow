//! 표시 조정(#130). 앱이 텍스처를 만들 때 부르는 `display_rgba`를 그대로 검사한다.

use rawblow_core::adjust::{display_rgba, Adjust};
use rawblow_core::config::Config;
use rawblow_core::model::{ColorTag, Label};
use rawblow_core::sidecar::ItemRec;

fn px(rgb: [u8; 3], a: u8) -> Vec<u8> {
    vec![rgb[0], rgb[1], rgb[2], a]
}

#[test]
fn zero_adjustment_keeps_every_byte() {
    let src = vec![0, 1, 2, 3, 128, 64, 200, 7, 255, 255, 255, 255, 9];
    let out = display_rgba(&src, Adjust::default(), false);
    assert_eq!(out, src);
}

#[test]
fn compare_hold_ignores_a_nonzero_adjustment() {
    let src = px([128, 128, 128], 200);
    let adj = Adjust { exposure: 1.0, ..Default::default() };
    assert_eq!(display_rgba(&src, adj, true), src);
}

#[test]
fn exposure_plus_one_stops_lifts_mid_gray_to_white() {
    let src = px([128, 128, 128], 200);
    let adj = Adjust { exposure: 1.0, ..Default::default() };
    let out = display_rgba(&src, adj, false);
    assert_eq!(&out[..3], &[255, 255, 255]);
    assert_eq!(out[3], 200, "알파는 그대로");
}

#[test]
fn exposure_above_the_slider_matches_plus_two() {
    let src = px([128, 40, 20], 255);
    let hi = Adjust { exposure: 9.0, ..Default::default() };
    let cap = Adjust { exposure: 2.0, ..Default::default() };
    assert_eq!(display_rgba(&src, hi, false), display_rgba(&src, cap, false));
}

#[test]
fn temperature_in_kelvin_warms_when_raised_and_cools_when_lowered() {
    let src = px([128, 128, 128], 255);
    let warm = display_rgba(&src, Adjust { temp_k: 1000.0, ..Default::default() }, false);
    assert!(warm[0] > 128 && warm[2] < 128, "+1000K는 따뜻하게: {warm:?}");
    assert_eq!(warm[1], 128, "G는 그대로");
    let cold = display_rgba(&src, Adjust { temp_k: -1000.0, ..Default::default() }, false);
    assert!(cold[0] < 128 && cold[2] > 128, "−1000K는 차갑게: {cold:?}");
    assert_eq!(cold[1], 128);
    // 차이가 클수록 더 많이 바뀐다.
    let more = display_rgba(&src, Adjust { temp_k: 2500.0, ..Default::default() }, false);
    assert!(more[0] > warm[0] && more[2] < warm[2]);
}

#[test]
fn temperature_steps_are_monotonic_and_small_steps_are_gentle() {
    use rawblow_core::adjust::temp_gains;
    assert_eq!(temp_gains(0.0), (1.0, 1.0));
    let (r50, b50) = temp_gains(50.0);
    assert!(r50 > 1.0 && r50 < 1.01 && b50 < 1.0 && b50 > 0.99, "+50K는 아주 조금: {r50} {b50}");
    let mut prev = temp_gains(-2500.0);
    for k in (-2400..=2500).step_by(100) {
        let g = temp_gains(k as f32);
        assert!(g.0 > prev.0 && g.1 < prev.1, "{k}K에서 단조 증가가 깨짐");
        prev = g;
    }
    assert_eq!(temp_gains(9000.0), temp_gains(2500.0), "범위 밖은 한계값");
}

#[test]
fn contrast_pivots_around_mid_gray() {
    let adj = Adjust { contrast: 1.0, ..Default::default() };
    let dark = display_rgba(&px([64, 64, 64], 1), adj, false);
    assert_eq!(dark[0], 1, "어두운 픽셀은 더 어두워진다");
    assert_eq!(dark[3], 1);
    let flat = Adjust { contrast: -1.0, ..Default::default() };
    let mid = display_rgba(&px([10, 200, 40], 9), flat, false);
    assert_eq!(&mid[..3], &[128, 128, 128]);
    assert_eq!(mid[3], 9);
}

#[test]
fn grain_is_deterministic_and_leaves_alpha() {
    let src = vec![128u8; 64];
    let mut adj = Adjust { grain: 1.0, ..Default::default() };
    let a = display_rgba(&src, adj, false);
    let b = display_rgba(&src, adj, false);
    assert_eq!(a, b);
    assert_ne!(a, src, "그레인 1은 중간의 회색을 움직인다");
    for px in a.as_chunks::<4>().0 {
        assert_eq!(px[3], 128);
    }
    adj.grain = 0.0;
    assert_eq!(display_rgba(&src, adj, false), src);
}

#[test]
fn non_finite_adjustment_matches_the_original() {
    let src = px([40, 50, 60], 255);
    let adj = Adjust {
        exposure: f32::NAN,
        temp_k: f32::INFINITY,
        contrast: f32::NEG_INFINITY,
        grain: f32::NAN,
    };
    assert_eq!(display_rgba(&src, adj, false), src);
}

#[test]
fn missing_config_field_is_neutral_and_roundtrips() {
    let cfg: Config = serde_json::from_str("{}").expect("빈 설정");
    assert!(cfg.adjust.is_neutral());
    let mut cfg = Config::default();
    cfg.adjust.exposure = -1.5;
    cfg.adjust.temp_k = -350.0;
    cfg.adjust.contrast = 0.5;
    cfg.adjust.grain = 0.3;
    let back: Config = serde_json::from_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
    assert_eq!(back.adjust, cfg.adjust);
}

#[test]
fn old_unitless_temperature_is_dropped() {
    // v0.7.1 시험판은 −1~+1 「temperature」를 저장했다. 켈빈 값으로 잘못 읽지 않는다.
    let cfg: Config = serde_json::from_str(r#"{"adjust":{"exposure":0.5,"temperature":0.9}}"#).unwrap();
    assert_eq!(cfg.adjust.exposure, 0.5);
    assert_eq!(cfg.adjust.temp_k, 0.0);
}

#[test]
fn session_record_has_no_per_photo_adjustment() {
    let rec = ItemRec {
        label: Label::Pick,
        stars: 2,
        tag: ColorTag::None,
        members: vec!["IMG_0001.NEF".into()],
    };
    let v = serde_json::to_value(&rec).unwrap();
    let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(|k| k.as_str()).collect();
    keys.sort();
    assert_eq!(keys, ["label", "members", "stars", "tag"]);
}
