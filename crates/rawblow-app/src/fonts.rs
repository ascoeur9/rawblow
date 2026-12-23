//! CJK 폰트 런타임 로드. egui 기본 폰트는 라틴만 포함하므로, OS 폰트
//! 디렉토리에서 한국어/일본어 폰트를 찾아 등록한다(임베드 대신 → 빌드 단순).

use egui::{FontData, FontDefinitions, FontFamily};
use rawblow_core::config::Lang;

/// 플랫폼별 CJK 폰트 후보 경로(우선순위 순). **활성 언어의 폰트를 맨 앞(primary)으로** 둔다.
/// 한 폰트가 그 언어 글리프를 모두 가지면 폴백이 일어나지 않아, 폰트마다 다른 세로 메트릭이
/// 섞여 글자가 위/아래로 어긋나는 문제(#32 후속)가 사라진다. 폴백은 타 언어 stray 글자용.
fn cjk_candidates(lang: Lang) -> Vec<&'static str> {
    let _ = lang;
    #[cfg(target_os = "windows")]
    {
        let malgun = r"C:\Windows\Fonts\malgun.ttf"; // 한국어
        let ja = [
            r"C:\Windows\Fonts\YuGothM.ttc",
            r"C:\Windows\Fonts\meiryo.ttc",
            r"C:\Windows\Fonts\msgothic.ttc",
        ];
        match lang {
            // 일본어 UI: 일본어 폰트를 primary로 → 가나·한자·라틴이 한 폰트에서 일관 렌더.
            Lang::Ja => vec![ja[0], ja[1], ja[2], malgun],
            // 한국어/영어 UI: 한국어 폰트를 primary로(한글·한자·라틴 일관), 일본어는 폴백.
            _ => vec![malgun, ja[0], ja[1], ja[2]],
        }
    }
    #[cfg(target_os = "macos")]
    {
        vec![
            "/System/Library/Fonts/AppleSDGothicNeo.ttc",
            "/System/Library/Fonts/Hiragino Sans GB.ttc",
            "/Library/Fonts/Arial Unicode.ttf",
        ]
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        vec![
            // 변수폰트(VF) 패키지: 최신 Fedora/RHEL 기본 구성에 흔함(고정 Regular .ttc가 없을 수 있음).
            "/usr/share/fonts/google-noto-sans-cjk-vf-fonts/NotoSansCJK-VF.ttc",
            "/usr/share/fonts/google-noto-sans-cjk-vf-fonts/NotoSansCJKkr-VF.ttf",
            "/usr/share/fonts/google-noto-sans-cjk-fonts/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/google-noto-cjk/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/NotoSansKR-Regular.otf",
            "/usr/share/fonts/google-noto/NotoSansKR-Regular.ttf",
        ]
    }
}

/// 존재하는 CJK 폰트를 **여러 개**(폴백 체인용) (이름, 바이트)로 반환한다(최대 4개). 활성 언어의
/// 폰트가 primary(첫 번째)가 되어 그 언어 글리프를 모두 커버하므로 폴백이 거의 안 일어나
/// 글자 어긋남이 없다. 단일 폰트만 쓰면 한국어 폰트(Windows malgun)에 일본어 신자체(黄/緑/青)가
/// 없어 두부(□)로 깨지므로, 폴백 체인은 그대로 둔다(타 언어 stray 글자 대비).
///
/// 상한이 4인 이유: 일본어 UI 후보가 [YuGoth, meiryo, msgothic, malgun]로 한국어 폰트(malgun)가
/// 맨 뒤다. 상한이 3이면 일본어 폰트 3개에서 잘려 malgun이 안 실리고, 설정 언어 메뉴의
/// "한국어"(native_name)가 두부(□)로 깨졌다. 4로 올려 일본어 UI에서도 한국어 글리프를 커버한다.
fn load_cjk_fonts(lang: Lang) -> Vec<(String, FontData)> {
    let mut out: Vec<(String, FontData)> = Vec::new();
    for path in cjk_candidates(lang) {
        if let Ok(bytes) = std::fs::read(path) {
            if !bytes.is_empty() && !out.iter().any(|(_, f)| f.font.len() == bytes.len()) {
                out.push((format!("cjk{}", out.len()), FontData::from_owned(bytes)));
                if out.len() >= 4 {
                    break;
                }
            }
        }
    }
    // 리눅스: 한·일 글자를 모두 담은 Noto CJK가 위 경로에 없을 때만 언어별로 찾는다(#149).
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    if out.is_empty() {
        for font in linux_fallback::fonts(lang) {
            out.push((format!("cjk{}", out.len()), font));
        }
    }
    out
}

/// Noto CJK가 없는 리눅스의 한국어·일본어 글꼴(#149).
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
mod linux_fallback {
    use egui::FontData;
    use rawblow_core::config::Lang;
    use std::path::{Path, PathBuf};

    /// Ubuntu·Debian `fonts-nanum`.
    const NANUM: &str = "/usr/share/fonts/truetype/nanum/NanumGothic.ttf";

    /// 활성 언어의 글꼴을 앞에, 나머지 언어를 뒤에 둔다. 나눔고딕에는 일본 한자(黄·図 등)가 없어
    /// 일본어 UI에서 앞에 두면 두부(□)가 된다.
    pub fn fonts(lang: Lang) -> Vec<FontData> {
        let order = if lang == Lang::Ja { ["ja", "ko"] } else { ["ko", "ja"] };
        pick(order.map(|l| {
            let nanum = (l == "ko").then(|| (PathBuf::from(NANUM), 0));
            nanum.into_iter().chain(std::iter::once_with(move || query(l)).flatten())
        }))
    }

    /// 언어마다 후보를 앞에서부터 보고 처음 읽히는 것을 쓴다. 앞 언어에서 이미 읽은 파일이면 다시
    /// 읽지 않는다. Noto CJK처럼 언어별 번호만 다르고 글자는 다 담은 묶음 파일(수십 MB)이 답으로 온다.
    pub(super) fn pick<C: Iterator<Item = (PathBuf, u32)>>(langs: impl IntoIterator<Item = C>) -> Vec<FontData> {
        let mut used: Vec<PathBuf> = Vec::new();
        let mut out = Vec::new();
        for candidates in langs {
            for (path, index) in candidates {
                if used.contains(&path) {
                    break;
                }
                if let Some(data) = load(&path, index) {
                    used.push(path);
                    out.push(data);
                    break;
                }
            }
        }
        out
    }

    /// fontconfig에 그 언어를 지원하는 글꼴(파일, 글꼴 번호)을 묻는다. `fc-match`가 없으면 None.
    fn query(lang: &str) -> Option<(PathBuf, u32)> {
        let out = std::process::Command::new("fc-match")
            .args(["-f", "%{file}\n%{index}\n%{lang}", &format!(":lang={lang}")])
            .output()
            .ok()?;
        parse(&String::from_utf8_lossy(&out.stdout), lang)
    }

    /// `fc-match`는 지원하는 글꼴이 없어도 가장 가까운 것을 답하므로 지원 언어를 확인한다.
    /// 변수폰트는 index 상위 16비트에 인스턴스 번호가 있어 하위 16비트(글꼴 번호)만 쓴다.
    pub(super) fn parse(out: &str, lang: &str) -> Option<(PathBuf, u32)> {
        let mut lines = out.lines();
        let path = lines.next().filter(|p| !p.is_empty())?;
        let index: u32 = lines.next()?.trim().parse().ok()?;
        lines.next()?.split('|').any(|l| l.trim() == lang).then(|| (path.into(), index & 0xFFFF))
    }

    /// egui는 TrueType·OpenType이 아닌 파일(Type 1·비트맵 등)이나 파일에 없는 글꼴 번호를 받으면
    /// 패닉하므로 머리말을 확인한다.
    pub(super) fn load(path: &Path, index: u32) -> Option<FontData> {
        let bytes = std::fs::read(path).ok()?;
        let count = match bytes.get(..4)? {
            [0, 1, 0, 0] | b"OTTO" | b"true" => 1,
            b"ttcf" => u32::from_be_bytes(bytes.get(8..12)?.try_into().ok()?),
            _ => return None,
        };
        if index >= count {
            return None;
        }
        Some(FontData { index, ..FontData::from_owned(bytes) })
    }
}

/// CJK 폰트를 egui에 설치한다(활성 언어의 폰트를 primary로). 없으면 기본 폰트만(라틴) 사용.
/// 언어 변경 시 다시 호출하면 폰트도 그 언어에 맞게 교체된다(#32 후속: 일본어 세로 어긋남 해결).
pub fn install(ctx: &egui::Context, lang: Lang) {
    ctx.set_fonts(definitions(lang));
}

/// [`install`]이 넣는 글꼴 정의. 테스트는 여기에 크기 조정(FontTweak)을 걸어 글자가 넓은
/// 윈도우 글꼴(맑은 고딕·Yu Gothic)을 흉내 낸다.
pub fn definitions(lang: Lang) -> FontDefinitions {
    let mut fonts = FontDefinitions::default();
    let loaded = load_cjk_fonts(lang);
    let names: Vec<String> = loaded.iter().map(|(n, _)| n.clone()).collect();
    for (name, data) in loaded {
        // `Arc<T>: From<T>` 이므로 `.into()`가 egui 버전과 무관하게 동작(0.29는 FontData,
        // 0.30+는 Arc<FontData>를 받음 — 업그레이드 대비 의도적 유지).
        #[allow(clippy::useless_conversion)]
        fonts.font_data.insert(name, data.into());
    }
    if !names.is_empty() {
        // Proportional: CJK 폰트들을 선두에 순서대로(앞이 우선, 뒤가 폴백) → 그다음 egui 기본(라틴).
        let prop = fonts.families.entry(FontFamily::Proportional).or_default();
        for (i, name) in names.iter().enumerate() {
            prop.insert(i, name.clone());
        }
        // Monospace: 라틴은 기본 고정폭, CJK 문자는 뒤의 cjk 폰트들로 폴백.
        let mono = fonts.families.entry(FontFamily::Monospace).or_default();
        for name in &names {
            mono.push(name.clone());
        }
    }
    fonts
}

#[cfg(all(test, not(any(target_os = "windows", target_os = "macos"))))]
mod tests {
    use super::linux_fallback::{load, parse, pick};
    use std::path::PathBuf;

    #[test]
    fn fc_match_answer_is_used_only_when_the_font_supports_the_language() {
        assert_eq!(parse("/f/a.ttc\n262145\nen|ko|ja", "ko"), Some(("/f/a.ttc".into(), 1)), "변수폰트 인스턴스 번호는 뺀다");
        assert_eq!(parse("/f/DejaVuSans.ttf\n0\nen|kok|ru", "ko"), None, "지원하지 않는 언어(kok은 콘칸어)");
        assert_eq!(parse("", "ko"), None);
    }

    fn font_file(name: &str, bytes: &[u8]) -> PathBuf {
        let p = std::env::temp_dir().join(format!("rb_font_{}_{name}", std::process::id()));
        std::fs::write(&p, bytes).unwrap();
        p
    }

    /// egui가 패닉하는 형식과 파일에 없는 글꼴 번호는 넘기지 않는다.
    #[test]
    fn fonts_egui_would_panic_on_are_skipped() {
        let bitmap = font_file("a.pcf", b"\x01fcp0000");
        let single = font_file("a.ttf", b"\0\x01\0\0rest");
        let two = font_file("a.ttc", b"ttcf\0\x01\0\0\0\0\0\x02");
        let got = [(&bitmap, 0), (&single, 0), (&single, 1), (&two, 1), (&two, 2)].map(|(p, i)| load(p, i).is_some());
        for p in [&bitmap, &single, &two] {
            let _ = std::fs::remove_file(p);
        }
        assert_eq!(got, [false, true, false, true, false]);
    }

    /// 두 언어에 같은 파일이 답으로 오면 번호가 달라도 한 번만 넣고, 못 읽는 후보는 건너뛴다.
    #[test]
    fn a_font_shared_by_both_languages_is_loaded_once() {
        let a = font_file("shared.ttc", b"ttcf\0\x01\0\0\0\0\0\x02");
        let b = font_file("other.ttf", b"\0\x01\0\0bbbb");
        let missing = PathBuf::from("/no/such/font.ttf");
        let n = |langs: [Vec<(PathBuf, u32)>; 2]| pick(langs.map(Vec::into_iter)).len();
        let shared = n([vec![(missing.clone(), 0), (a.clone(), 1)], vec![(a.clone(), 0)]]);
        let separate = n([vec![(a.clone(), 0)], vec![(b.clone(), 0)]]);
        let _ = (std::fs::remove_file(&a), std::fs::remove_file(&b));
        assert_eq!((shared, separate), (1, 2));
    }
}
