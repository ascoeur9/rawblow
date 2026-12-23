//! 디코딩 회귀 가드: 색(회색조·CMYK), 깨진 EXIF, 확장자가 다른 파일, 프리뷰 크기, 큰 TIFF.
//! 자료는 모두 합성이다. `data/cmyk_adobe.jpg`는 왼쪽 흰 종이·오른쪽 빨강인 128×64 CMYK JPEG.

use image::codecs::jpeg::JpegEncoder;
use image::{ExtendedColorType, ImageEncoder};
use rawblow_core::color::{convert_display, InputColor, OutputColor};
use rawblow_core::decode::{decode_file, orig_long_edge, DecodeOptions, DecodedImage};
use rawblow_core::meta;
use std::path::{Path, PathBuf};

const CMYK_ADOBE: &[u8] = include_bytes!("data/cmyk_adobe.jpg");

fn write(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let p = dir.join(name);
    std::fs::write(&p, bytes).unwrap();
    p
}

fn decode(p: &Path, max_edge: u32) -> DecodedImage {
    decode_file(p, DecodeOptions { full_raw: false, max_edge: Some(max_edge) }).unwrap()
}

fn px(img: &DecodedImage, x: u32, y: u32) -> [u8; 3] {
    let o = ((y * img.width + x) * 4) as usize;
    [img.rgba[o], img.rgba[o + 1], img.rgba[o + 2]]
}

/// 감마 1.0(선형) 톤 곡선 하나만 가진 ICC. `space`는 헤더의 색 공간 칸(예: `GRAY`).
fn gray_icc(space: &[u8; 4]) -> Vec<u8> {
    let mut b = vec![0u8; 128 + 4 + 12 + 12];
    let len = b.len() as u32;
    let mut put = |at: usize, v: &[u8]| b[at..at + v.len()].copy_from_slice(v);
    put(0, &len.to_be_bytes());
    put(8, &[2, 0x40]);
    put(12, b"mntr");
    put(16, space);
    put(20, b"XYZ ");
    put(36, b"acsp");
    for (at, v) in [(68, 0.9642f64), (72, 1.0), (76, 0.8249)] {
        put(at, &((v * 65536.0).round() as u32).to_be_bytes());
    }
    put(128, &1u32.to_be_bytes());
    put(132, b"kTRC");
    put(136, &144u32.to_be_bytes());
    put(140, &12u32.to_be_bytes());
    put(144, b"curv"); // 항목 수 0 = 선형
    b
}

fn gray_ramp() -> Vec<u8> {
    (0..=255u8).flat_map(|v| [v, v, v, 200]).collect()
}

#[cfg(feature = "color")]
#[test]
fn gray_profile_is_applied_as_one_channel() {
    for output in [OutputColor::Srgb, OutputColor::DisplayP3] {
        let mut buf = gray_ramp();
        assert!(convert_display(&mut buf, InputColor::Icc(&gray_icc(b"GRAY")), &output));
        for (i, p) in buf.as_chunks::<4>().0.iter().enumerate() {
            let spread = p[..3].iter().max().unwrap() - p[..3].iter().min().unwrap();
            assert!(spread <= 2, "{output:?} 값 {i}: 회색이 물들었다 {p:?}");
            assert_eq!(p[3], 200, "알파는 그대로");
        }
        let levels: Vec<u8> = buf.as_chunks::<4>().0.iter().map(|p| p[1]).collect();
        assert!(levels.windows(2).all(|w| w[0] <= w[1]), "밝기 순서가 뒤집혔다");
        assert!(levels[0] <= 2 && levels[255] >= 253, "{} {}", levels[0], levels[255]);
        // 선형 0.5는 sRGB·감마 2.2에서 188 근처다.
        assert!((184..=192).contains(&levels[128]), "{output:?} 중간값 {}", levels[128]);
    }
}

/// RGB가 아닌 프로파일이 이미 RGB로 푼 픽셀에 붙어 있으면 sRGB로 본다.
#[test]
fn profile_that_does_not_match_the_pixels_is_ignored() {
    let color: Vec<u8> = (0..64u8).flat_map(|v| [v * 4, 10, 200, 255]).collect();
    for space in [b"GRAY", b"CMYK"] {
        let mut buf = color.clone();
        assert!(!convert_display(&mut buf, InputColor::Icc(&gray_icc(space)), &OutputColor::Srgb));
        assert_eq!(buf, color);
        let (mut got, mut want) = (color.clone(), color.clone());
        convert_display(&mut got, InputColor::Icc(&gray_icc(space)), &OutputColor::DisplayP3);
        convert_display(&mut want, InputColor::Srgb, &OutputColor::DisplayP3);
        assert_eq!(got, want, "모니터 색 변환은 그대로 받아야 한다");
    }
}

#[test]
fn gray_jpeg_with_a_gray_profile_stays_gray() {
    let t = tempfile::tempdir().unwrap();
    let pixels: Vec<u8> = (0..64).flat_map(|_| 0..=255u8).collect();
    let mut jpeg = Vec::new();
    let mut enc = JpegEncoder::new_with_quality(&mut jpeg, 95);
    enc.set_icc_profile(gray_icc(b"GRAY")).unwrap();
    enc.write_image(&pixels, 256, 64, ExtendedColorType::L8).unwrap();
    let img = decode(&write(t.path(), "gray.jpg", &jpeg), 1920);
    for x in [0, 64, 128, 192, 255] {
        let [r, g, b] = px(&img, x, 32);
        assert!(r.abs_diff(g) <= 2 && g.abs_diff(b) <= 2, "x={x}: {:?}", [r, g, b]);
    }
    assert!(px(&img, 255, 32)[1] > px(&img, 128, 32)[1] && px(&img, 128, 32)[1] > px(&img, 20, 32)[1]);
}

/// 흰 종이가 희게, 빨강이 빨갛게 나온다. Adobe 마커를 뺀 같은 파일은 저장값의 뜻이 반대다.
#[test]
fn cmyk_jpeg_follows_the_adobe_marker() {
    let t = tempfile::tempdir().unwrap();
    let img = decode(&write(t.path(), "adobe.jpg", CMYK_ADOBE), 1920);
    let (paper, red) = (px(&img, 20, 32), px(&img, 100, 32));
    assert!(paper.iter().all(|&v| v > 245), "흰 종이 {paper:?}");
    assert!(red[0] > 240 && red[1] < 15 && red[2] < 15, "빨강 {red:?}");

    // SOI(2) 바로 뒤가 Adobe APP14(표식 2 + 길이 14)다.
    assert_eq!((&CMYK_ADOBE[2..4], &CMYK_ADOBE[6..11]), (&[0xFFu8, 0xEE][..], &b"Adobe"[..]));
    let plain = [&CMYK_ADOBE[..2], &CMYK_ADOBE[18..]].concat();
    let img = decode(&write(t.path(), "plain.jpg", &plain), 1920);
    let paper = px(&img, 20, 32);
    assert!(paper.iter().all(|&v| v < 10), "잉크 100%는 검정이다 {paper:?}");
}

/// Orientation=6과 기종명을 담은 EXIF JPEG. `broken`이면 값 위치가 파일 밖인 항목을 하나 더 넣는다.
fn exif_jpeg(broken: bool) -> Vec<u8> {
    let mut entries: Vec<(u16, u16, u32, u32)> = vec![(0x0110, 2, 8, 0), (0x0112, 3, 1, 6)];
    if broken {
        entries.push((0x0131, 2, 40, 0x00FF_FFF0));
    }
    let text_at = 8 + 2 + 12 * entries.len() as u32 + 4;
    entries[0].3 = text_at;
    let mut tiff = b"II*\0\x08\0\0\0".to_vec();
    tiff.extend((entries.len() as u16).to_le_bytes());
    for (tag, ty, count, value) in entries {
        tiff.extend(tag.to_le_bytes());
        tiff.extend(ty.to_le_bytes());
        tiff.extend(count.to_le_bytes());
        tiff.extend(value.to_le_bytes());
    }
    tiff.extend([0; 4]);
    tiff.extend(b"TESTCAM\0");

    let mut jpeg = Vec::new();
    JpegEncoder::new(&mut jpeg).write_image(&[90; 120 * 80 * 3], 120, 80, ExtendedColorType::Rgb8).unwrap();
    let mut out = vec![0xFF, 0xD8, 0xFF, 0xE1];
    out.extend(((2 + 6 + tiff.len()) as u16).to_be_bytes());
    out.extend(b"Exif\0\0");
    out.extend(tiff);
    out.extend(&jpeg[2..]);
    out
}

#[test]
fn one_broken_exif_entry_keeps_the_rest() {
    let t = tempfile::tempdir().unwrap();
    for (name, broken) in [("ok.jpg", false), ("broken.jpg", true)] {
        let p = write(t.path(), name, &exif_jpeg(broken));
        assert_eq!(meta::orientation(&p), 6, "{name}");
        assert_eq!(meta::read_exif(&p).and_then(|e| e.camera).as_deref(), Some("TESTCAM"), "{name}");
        let img = decode(&p, 1920);
        assert_eq!((img.width, img.height), (80, 120), "{name}: 세로로 서야 한다");
    }
}

/// 확장자만 .jpg인 다른 형식의 파일도 그리드·본 화면·원본 보기에서 열린다.
#[test]
fn misnamed_jpg_is_decoded_by_content() {
    let t = tempfile::tempdir().unwrap();
    let src = image::RgbImage::from_pixel(120, 80, image::Rgb([10, 200, 30]));
    for (name, format) in [
        ("png.jpg", image::ImageFormat::Png),
        ("webp.jpeg", image::ImageFormat::WebP),
        ("tiff.JPG", image::ImageFormat::Tiff),
    ] {
        let mut bytes = std::io::Cursor::new(Vec::new());
        src.write_to(&mut bytes, format).unwrap();
        let p = write(t.path(), name, bytes.get_ref());
        for (max_edge, full_raw) in [(320, false), (1920, false), (8192, true)] {
            let img = decode_file(&p, DecodeOptions { full_raw, max_edge: Some(max_edge) }).unwrap();
            assert_eq!((img.width, img.height, img.full_raw), (120, 80, full_raw), "{name}");
            assert_eq!(px(&img, 60, 40), [10, 200, 30], "{name}");
        }
        assert_eq!(orig_long_edge(&p), Some(120), "{name}: 1:1 배율의 기준");
    }
    // HEIC는 컨테이너에 적힌 크기를 쓴다.
    let mut heic = b"\0\0\0\x10ftypheic\0\0\0\0\0\0\0\x14ispe\0\0\0\0".to_vec();
    heic.extend(4032u32.to_be_bytes());
    heic.extend(3024u32.to_be_bytes());
    assert_eq!(orig_long_edge(&write(t.path(), "phone.jpg", &heic)), Some(4032));
    // 반대로 이름만 .heic인 JPEG(Dropbox 카메라 업로드).
    let mut jpeg = Vec::new();
    JpegEncoder::new(&mut jpeg).write_image(&[90; 120 * 80 * 3], 120, 80, ExtendedColorType::Rgb8).unwrap();
    assert_eq!(orig_long_edge(&write(t.path(), "camera.heic", &jpeg)), Some(120));
    let junk = write(t.path(), "junk.jpg", b"not an image at all");
    assert!(decode_file(&junk, DecodeOptions { full_raw: false, max_edge: Some(320) }).is_err());
}

/// 긴 변 `long`인 임베디드 JPEG 하나를 가리키는 TIFF 구조 RAW.
fn raw_with_embedded(long: u32) -> Vec<u8> {
    let mut jpeg = Vec::new();
    JpegEncoder::new(&mut jpeg)
        .write_image(&vec![90; (long * 64 * 3) as usize], long, 64, ExtendedColorType::Rgb8)
        .unwrap();
    let at = 8 + 2 + 24 + 4u32;
    let mut b = b"II*\0\x08\0\0\0\x02\0".to_vec();
    for (tag, value) in [(0x0201u16, at), (0x0202, jpeg.len() as u32)] {
        b.extend(tag.to_le_bytes());
        b.extend(4u16.to_le_bytes());
        b.extend(1u32.to_le_bytes());
        b.extend(value.to_le_bytes());
    }
    b.extend([0; 4]);
    b.extend(jpeg);
    b
}

/// 1/4 축소가 요청보다 너무 작아지는 크기(4256 → 1064)는 요청 크기를 채우고, 빠른 1/4 축소로
/// 충분한 크기(5616 → 1404)는 그대로 둔다.
#[test]
fn raw_preview_is_not_shrunk_far_below_the_request() {
    let t = tempfile::tempdir().unwrap();
    for (long, want) in [(4256, 1920), (4608, 1920), (5616, 1404), (8640, 1920)] {
        let p = write(t.path(), &format!("{long}.nef"), &raw_with_embedded(long));
        // 시험용 그림이 가늘고 길어(높이 64) 비율을 맞추느라 폭이 몇 px 줄 수 있다.
        let got = decode(&p, 1920).width;
        assert!((want - 40..=want).contains(&got), "임베디드 {long}px → {got}px (기대 {want})");
    }
}

/// 한 줄짜리 스트립으로 된 16비트 RGB TIFF의 머리말. 픽셀은 희소 파일의 0으로 둔다.
fn sparse_tiff16(path: &Path, w: u32, h: u32) {
    use std::io::Write;
    let tags = 9u16;
    let bits_at = 8 + 2 + 12 * tags as u32 + 4;
    let data_at = bits_at + 6;
    let size = w * h * 6;
    let mut b = b"II*\0\x08\0\0\0".to_vec();
    b.extend(tags.to_le_bytes());
    for (tag, ty, count, value) in [
        (256u16, 4u16, 1u32, w),
        (257, 4, 1, h),
        (258, 3, 3, bits_at),
        (259, 3, 1, 1),
        (262, 3, 1, 2),
        (273, 4, 1, data_at),
        (277, 3, 1, 3),
        (278, 4, 1, h),
        (279, 4, 1, size),
    ] {
        b.extend(tag.to_le_bytes());
        b.extend(ty.to_le_bytes());
        b.extend(count.to_le_bytes());
        b.extend(value.to_le_bytes());
    }
    b.extend([0; 4]);
    b.extend([16, 0, 16, 0, 16, 0]);
    let mut f = std::fs::File::create(path).unwrap();
    f.write_all(&b).unwrap();
    f.set_len(data_at as u64 + size as u64).unwrap();
}

/// 1억 화소(11648×8736) 16비트 TIFF. 약 610MB를 풀어 메모리·시간이 들어 직접 부를 때만 돈다:
/// `cargo test -p rawblow-core --release --test decode_regressions -- --ignored`
#[test]
#[ignore]
fn hundred_megapixel_tiff16_opens() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path().join("tiff16_102mp.tif");
    sparse_tiff16(&p, 11648, 8736);
    let img = decode(&p, 1920);
    assert_eq!((img.width, img.height), (1920, 1440));
}

/// TIFF 구조 파일은 촬영 정보 IFD가 파일 어디에 있든(니콘은 앞, 포토샵·libtiff는 뒤) 그 자리만
/// 읽는다. 4GB짜리 희소 파일이라 통째로 읽으면 바로 티가 난다.
#[test]
fn tiff_metadata_is_read_without_loading_the_file() {
    let t = tempfile::tempdir().unwrap();
    for be in [false, true] {
        for ifd_at in [8u32, 3_900_000_000] {
            let p = t.path().join(format!("{be}_{ifd_at}.tif"));
            tiff_with_exif(&p, be, ifd_at);
            let e = meta::read_exif(&p).expect("exif");
            let label = format!("be={be} ifd_at={ifd_at}");
            assert_eq!(e.camera.as_deref(), Some("TESTCAM MARK II"), "{label}");
            assert_eq!(e.lens.as_deref(), Some("TEST 24-70mm F2.8"), "{label}");
            assert_eq!(e.shutter.as_deref(), Some("1/250 s"), "{label}");
            assert_eq!((e.orientation, e.color_space), (8, Some(65535)), "{label}");
            assert_eq!(e.interop_index.as_deref(), Some("R03"), "{label}");
            let gps = e.gps.expect("gps");
            assert!((gps.lat - 37.5).abs() < 1e-6 && (gps.lon - 127.25).abs() < 1e-6, "{label}");
            assert_eq!(meta::orientation(&p), 8, "{label}");
            assert_eq!(meta::color_hint(&p), (Some(65535), Some("R03".into())), "{label}");
        }
    }
}

/// IFD0 → Exif(→ Interop) · GPS로 이어지는 TIFF. 큰 MakerNote와 파일 밖을 가리키는 항목도 넣는다.
fn tiff_with_exif(path: &Path, be: bool, at: u32) {
    use std::io::{Seek, SeekFrom, Write};
    let u16b = |v: u16| if be { v.to_be_bytes() } else { v.to_le_bytes() };
    let u32b = |v: u32| if be { v.to_be_bytes() } else { v.to_le_bytes() };
    let rationals = |v: &[(u32, u32)]| v.iter().flat_map(|r| [u32b(r.0), u32b(r.1)]).flatten().collect::<Vec<u8>>();
    // (태그, 형식, 개수, 값): 4바이트 이하는 값 칸에, 나머지는 IFD 뒤에 둔다.
    let ifd = |start: u32, entries: &[(u16, u16, u32, Vec<u8>)]| {
        let mut table = u16b(entries.len() as u16).to_vec();
        let mut tail: Vec<u8> = Vec::new();
        let tail_at = start + 2 + entries.len() as u32 * 12 + 4;
        for (tag, ty, n, value) in entries {
            table.extend(u16b(*tag));
            table.extend(u16b(*ty));
            table.extend(u32b(*n));
            if value.len() <= 4 {
                let mut v = value.clone();
                v.resize(4, 0);
                table.extend(v);
            } else {
                table.extend(u32b(tail_at + tail.len() as u32));
                tail.extend(value);
            }
        }
        table.extend([0; 4]);
        table.extend(tail);
        table
    };
    let long = |tag: u16, v: u32| (tag, 4u16, 1u32, u32b(v).to_vec());
    let short = |tag: u16, v: u16| (tag, 3u16, 1u32, u16b(v).to_vec());
    let ascii = |tag: u16, s: &str| (tag, 2u16, s.len() as u32 + 1, [s.as_bytes(), &[0]].concat());

    let (exif_at, gps_at, interop_at) = (at + 1000, at + 2000, at + 3000);
    let mut ifd0 = ifd(at, &[
        ascii(0x0110, "TESTCAM MARK II"),
        short(0x0112, 8),
        ascii(0x0131, "gone"),
        long(0x8769, exif_at),
        long(0x8825, gps_at),
    ]);
    // Software 항목의 값 위치를 파일 밖으로 돌려 깨뜨린다(개수 40, 위치 4GB 직전).
    let broken = 2 + 2 * 12;
    ifd0[broken + 4..broken + 8].copy_from_slice(&u32b(40));
    ifd0[broken + 8..broken + 12].copy_from_slice(&u32b(u32::MAX - 8));
    let mut exif = ifd(exif_at, &[
        (0x829A, 5, 1, rationals(&[(1, 250)])),
        (0x927C, 7, 60_000_000, vec![0; 4]), // MakerNote: 60MB라고 적힌 큰 값
        short(0xA001, 65535),
        long(0xA005, interop_at),
        ascii(0xA434, "TEST 24-70mm F2.8"),
    ]);
    exif[2 + 12 + 8..2 + 12 + 12].copy_from_slice(&u32b(100_000));
    let gps = ifd(gps_at, &[
        ascii(1, "N"),
        (2, 5, 3, rationals(&[(37, 1), (30, 1), (0, 1)])),
        ascii(3, "E"),
        (4, 5, 3, rationals(&[(127, 1), (15, 1), (0, 1)])),
    ]);
    let interop = ifd(interop_at, &[ascii(1, "R03")]);

    let mut f = std::fs::File::create(path).unwrap();
    f.set_len(4_000_000_000).unwrap();
    f.write_all(if be { b"MM\0*" } else { b"II*\0" }).unwrap();
    f.write_all(&u32b(at)).unwrap();
    for (at, block) in [(at, &ifd0), (exif_at, &exif), (gps_at, &gps), (interop_at, &interop)] {
        f.seek(SeekFrom::Start(at as u64)).unwrap();
        f.write_all(block).unwrap();
    }
}

/// 한도(2GiB)를 넘는 크기를 적어 둔 파일은 메모리를 잡기 전에 거절한다.
#[test]
fn absurdly_large_tiff_is_refused() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path().join("huge.tif");
    sparse_tiff16(&p, 26000, 26000);
    assert!(decode_file(&p, DecodeOptions { full_raw: false, max_edge: Some(1920) }).is_err());
}
