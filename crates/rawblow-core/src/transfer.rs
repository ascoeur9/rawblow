//! 셀렉 파일 전송 (F6, RawPull copier 이식·확장).
//!
//! 분류 라벨 기준으로 대상 파일을 복사/이동한다. 동반 범위(RAW/이미지/모두),
//! 라벨별 하위폴더, 충돌 시 자동 일련번호(덮어쓰기 금지)를 지원한다.
//! 파일번호(stem) 매칭(점프/필터)도 RawPull 방식으로 제공한다.

use crate::model::{kind_of, ColorTag, Entry, Kind, Label, MatchMode};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

// 옵션 enum들의 serde 파생: 전송/정리 다이얼로그의 마지막 사용 옵션을 설정에 저장(#57).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum Action {
    Copy,
    Move,
}

/// 분류 기반 파일명 변경 규칙(#26). 전송(Copy/Move) 시에만 새 이름을 부여한다(원본 무손상).
#[derive(Clone, Debug)]
pub struct RenameRule {
    /// 토큰 템플릿. 지원: `{seq}`(`{seq:03}` 패딩), `{grade}`(A=5★…E=1★), `{gradeseq}`(A1,B2…),
    /// `{stars}`, `{label}`, `{tag}`, `{orig}`(원본 stem). RAW+이미지 페어는 같은 새 stem을 공유.
    pub template: String,
    pub numbering: Numbering,
}

/// 순번 부여 방식(#26).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum Numbering {
    /// 선택/정렬 순서대로 1,2,3…
    Order,
    /// 별점 등급별로 묶어 A1,A2,…,B1,…(별점 내림차순). 0★(무별점)은 리네임 제외(원본명 유지).
    GradeGrouped,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum Companions {
    /// RAW + 이미지 모두(기본).
    Both,
    RawOnly,
    ImageOnly,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum ConflictPolicy {
    /// `_001`, `_002` … 자동 증가(기본). 덮어쓰기는 PRD §F6에 의해 금지.
    AutoIncrement,
    Skip,
}

/// 전송 파일을 dest 아래에 어떻게 나눌지(#113/#89). 한 축만 고른다(라벨·태그 동시 분기 없음).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize, Default)]
pub enum TransferSplit {
    /// 한 폴더로. dest가 지금 열린 폴더와 같으면 기본값은 `{원본}/selected`이며, 원본 폴더 자체는 고를 수 없다.
    #[default]
    None,
    /// QWER 라벨별 (`pick`/`hold`/`reject`/`unrated`, 별점만 있으면 `Nstar`).
    Label,
    /// 별점별 (`1star`…`5star`, 무별점은 `unrated`).
    Stars,
    /// 색 태그별 (`@teal` …, 무태그는 `@untagged`).
    Tag,
}

pub struct TransferRequest<'a> {
    pub entries: &'a [Entry],
    pub labels: Vec<Label>,
    /// 전송 대상 별점 집합(1~5). 라벨·태그와 **합집합(OR)**으로 묶인다(#23):
    /// 항목의 라벨이 선택됐거나 별점·태그가 이 집합에 들면 전송 대상.
    pub stars: Vec<u8>,
    /// 전송 대상 컬러 태그 집합(#27). 라벨·별점과 합집합(OR). `None`(무태그)은 매칭 대상 아님.
    pub tags: Vec<ColorTag>,
    pub action: Action,
    pub companions: Companions,
    pub dest: PathBuf,
    /// 하위폴더 분기 축. `None`이면 dest 한 폴더에 모두 둔다.
    pub split: TransferSplit,
    pub conflict: ConflictPolicy,
    /// 분류 기반 파일명 변경(#26). `None`이면 원본 이름 유지.
    pub rename: Option<RenameRule>,
}

#[derive(Default, Debug, Clone)]
pub struct TransferReport {
    pub raw_count: usize,
    pub image_count: usize,
    pub transferred: usize,
    pub skipped: usize,
    /// 이미 대상 폴더에 같은 이름으로 있어 그대로 둔 파일 수(나누기 모드 재실행 등).
    /// 전송·건너뜀과 따로 센다.
    pub in_place: usize,
    pub failed: Vec<(PathBuf, String)>,
    /// (원래 파일명 → 변경된 파일명)
    pub renamed: Vec<(String, String)>,
    /// 실제로 전송되었거나 이미 대상 폴더에 있던 최종 파일 경로·라벨·별점 목록(Lightroom 연동 등).
    pub outputs: Vec<(PathBuf, Label, u8)>,
    pub bytes: u64,
    /// 사용자가 진행 중 취소해 도중에 멈췄으면 true(#35). 이미 옮긴 파일은 그대로 둔다.
    pub canceled: bool,
    /// Move에서 대상 복사는 성공했으나 원본 삭제가 실패해 **원본이 그대로 남은** 파일들(#63).
    /// 전송 자체는 성공(transferred에 포함)으로 세되, 사용자에게 원본 잔존을 정직하게 알리려고 기록한다.
    pub remove_failed: Vec<PathBuf>,
}

/// 전송/정리 진행 상황(#35). 백그라운드 스레드가 파일마다 콜백으로 보고하고,
/// UI는 이를 받아 프로그레스바·현재 파일명을 표시한다.
#[derive(Default, Debug, Clone)]
pub struct Progress {
    /// 처리(성공·건너뜀·실패) 완료한 파일 수.
    pub done: usize,
    /// 전체 대상 파일 수(분모).
    pub total: usize,
    /// 누적 전송 바이트.
    pub bytes: u64,
    /// 현재 처리 중인 파일명.
    pub current: String,
}

/// 동반 범위에 따라 항목에서 전송할 멤버를 고른다.
pub fn select_members(entry: &Entry, companions: Companions) -> Vec<&PathBuf> {
    match companions {
        Companions::Both => entry.members.iter().collect(),
        Companions::RawOnly => entry.members_of_kind(Kind::Raw),
        Companions::ImageOnly => entry.members_of_kind(Kind::Image),
    }
}

/// 전송 대상 여부.
///
/// 한 폴더 모드(`split == None`): 라벨 OR 별점 OR 태그(합집합). 무별점(0)·무태그(None)는
/// 매칭 대상이 아니다(#23/#27).
/// 나누기 모드: 범위 안 항목을 전부 보낸다. 라벨/별점/태그는 폴더를 나누는 축이지
/// 전송 여부를 고르는 필터가 아니다.
fn is_selected(req: &TransferRequest, e: &Entry) -> bool {
    if req.split != TransferSplit::None {
        return true;
    }
    let label_hit = req.labels.contains(&e.label);
    let star_hit = e.stars >= 1 && req.stars.contains(&e.stars);
    let tag_hit = e.tag != ColorTag::None && req.tags.contains(&e.tag);
    label_hit || star_hit || tag_hit
}

/// 전송 대상 (소스 파일, 소속 라벨, 별점) 목록을 만든다(실행 전 미리보기 카운트에 사용).
pub fn plan(req: &TransferRequest) -> Vec<(PathBuf, Label, u8)> {
    let mut out = Vec::new();
    for e in req.entries {
        if !is_selected(req, e) {
            continue;
        }
        for m in select_members(e, req.companions) {
            out.push((m.clone(), e.label, e.stars));
        }
    }
    out
}

/// 한 항목의 동반 파일이 같은 새 이름을 공유하도록 충돌을 한 번에 피한다(#103).
/// 한쪽만 `_001`이 되면 RAW+JPG 페어가 깨진다. Skip이면 묶음 전체를 건너뛴다.
///
/// 폴더 무관 페어링으로 한 항목에 동명 파일(대소문자 무시)이 여럿 들 수 있다(cam1·cam2의
/// DSC_0001). 같은 이름의 k번째 등장끼리 한 묶음으로 보고 묶음마다 이름을 정한다 — cam2의
/// NEF·JPG가 함께 `_001`이 된다. 앞 묶음이 차지한 이름도 충돌로 본다(그룹 안 덮어쓰기 방지).
/// 결과는 입력 순서대로이며, 건너뛸 멤버는 None.
pub(crate) fn unique_group(
    dir: &Path,
    file_names: &[String],
    policy: ConflictPolicy,
) -> Vec<Option<(PathBuf, Option<String>)>> {
    let mut seen: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let slot_of: Vec<usize> = file_names
        .iter()
        .map(|n| {
            let k = seen.entry(n.to_lowercase()).or_insert(0);
            *k += 1;
            *k - 1
        })
        .collect();
    let slots = slot_of.iter().max().map_or(0, |m| m + 1);
    let mut out: Vec<Option<(PathBuf, Option<String>)>> = vec![None; file_names.len()];
    let mut taken: std::collections::HashSet<String> = std::collections::HashSet::new(); // 소문자
    for slot in 0..slots {
        let idx: Vec<usize> = (0..file_names.len()).filter(|&i| slot_of[i] == slot).collect();
        let free = |names: &[String], taken: &std::collections::HashSet<String>| {
            let mut mine = std::collections::HashSet::new();
            names.iter().all(|n| {
                let low = n.to_lowercase();
                !taken.contains(&low) && mine.insert(low) && !dir.join(n).exists()
            })
        };
        let originals: Vec<String> = idx.iter().map(|&i| file_names[i].clone()).collect();
        let chosen: Option<Vec<(String, bool)>> = if free(&originals, &taken) {
            Some(originals.into_iter().map(|n| (n, false)).collect())
        } else {
            match policy {
                ConflictPolicy::Skip => None,
                ConflictPolicy::AutoIncrement => (1..100_000u32).find_map(|n| {
                    let names: Vec<String> = originals
                        .iter()
                        .map(|name| {
                            let p = Path::new(name);
                            let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or(name);
                            match p.extension().and_then(|s| s.to_str()) {
                                Some(e) => format!("{stem}_{n:03}.{e}"),
                                None => format!("{stem}_{n:03}"),
                            }
                        })
                        .collect();
                    free(&names, &taken).then(|| names.into_iter().map(|n| (n, true)).collect())
                }),
            }
        };
        if let Some(names) = chosen {
            for (i, (name, renamed)) in idx.into_iter().zip(names) {
                taken.insert(name.to_lowercase());
                out[i] = Some((dir.join(&name), renamed.then_some(name)));
            }
        }
    }
    out
}

/// 별점(0~5) → 등급 문자(A=5★ … E=1★, 0★은 빈 문자)(#26).
fn grade_letter(stars: u8) -> &'static str {
    match stars {
        5 => "A",
        4 => "B",
        3 => "C",
        2 => "D",
        1 => "E",
        _ => "",
    }
}

/// 파일명 템플릿 치환 컨텍스트(#26).
struct NameCtx<'a> {
    order_seq: usize, // 전체 전송 순서(1-기반)
    grade_seq: usize, // 같은 별점 등급 안에서의 순서(1-기반)
    grade: &'a str,   // 등급 문자
    stars: u8,
    label: &'a str, // 라벨 슬러그(pick/hold/…)
    tag: &'a str,   // 태그 슬러그(red/…/untagged)
    orig: &'a str,  // 원본 stem
    numbering: Numbering,
}

impl NameCtx<'_> {
    fn resolve(&self, token: &str) -> String {
        // "seq:03" → name="seq", pad=Some(3). 숫자 토큰을 0패딩.
        let (name, pad) = match token.split_once(':') {
            Some((n, spec)) => (n, spec.trim().parse::<usize>().ok()),
            None => (token, None),
        };
        let num = |v: usize| match pad {
            Some(w) => format!("{:0width$}", v, width = w),
            None => v.to_string(),
        };
        // {seq}는 번호 방식에 따라: Order=전체순서, GradeGrouped=등급내순서.
        let primary = if self.numbering == Numbering::GradeGrouped {
            self.grade_seq
        } else {
            self.order_seq
        };
        match name {
            "seq" => num(primary),
            "order" => num(self.order_seq),
            "grade" => self.grade.to_string(),
            "gradeseq" => format!("{}{}", self.grade, num(self.grade_seq)),
            "stars" => self.stars.to_string(),
            "label" => self.label.to_string(),
            "tag" => self.tag.to_string(),
            "orig" => self.orig.to_string(),
            _ => String::new(), // 알 수 없는 토큰 → 빈 문자.
        }
    }
}

/// 토큰 템플릿을 새 stem으로 치환(#26). `{name}`/`{name:0N}`. 파일명에 위험한 문자는 `_`로,
/// 결과가 비면 원본 stem으로 폴백.
fn render_name(template: &str, ctx: &NameCtx) -> String {
    let mut out = String::new();
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        if let Some(close) = after.find('}') {
            out.push_str(&ctx.resolve(&after[..close]));
            rest = &after[close + 1..];
        } else {
            out.push_str(&rest[open..]);
            rest = "";
            break;
        }
    }
    out.push_str(rest);
    let cleaned: String = out
        .chars()
        .map(|c| if "/\\:*?\"<>|".contains(c) { '_' } else { c })
        .collect();
    let trimmed = cleaned.trim().trim_matches('.').trim();
    if trimmed.is_empty() {
        ctx.orig.to_string()
    } else {
        trimmed.to_string()
    }
}

/// 전송을 실행한다. 항목(엔트리) 단위로 순회하며 #26 리네임(페어 동일 stem)·#27 태그 분기를 반영.
pub fn execute(req: &TransferRequest) -> TransferReport {
    execute_with_progress(req, &mut |_| true)
}

/// 진행 보고·취소를 받는 전송 실행(#35). `on_progress`는 파일을 처리하기 직전 호출되며,
/// `false`를 반환하면 그 시점에서 중단한다(이미 옮긴 파일은 유지, `report.canceled=true`).
/// 큰 폴더·느린 드라이브에서 UI가 멈춘 것처럼 보이지 않도록 백그라운드 스레드에서 호출한다.
pub fn execute_with_progress(
    req: &TransferRequest,
    on_progress: &mut dyn FnMut(&Progress) -> bool,
) -> TransferReport {
    let mut report = TransferReport::default();
    let mut grade_counter = [0usize; 6]; // 별점 0~5별 등급 내 순번
    let mut order = 0usize; // 전체 전송 순서
    let total = plan(req).len();
    let mut progress = Progress {
        done: 0,
        total,
        bytes: 0,
        current: String::new(),
    };

    for e in req.entries {
        if !is_selected(req, e) {
            continue;
        }
        let members = select_members(e, req.companions);
        if members.is_empty() {
            continue;
        }
        order += 1;
        let gi = e.stars.min(5) as usize;
        grade_counter[gi] += 1;

        // 새 stem(#26): 항목 1개당 한 번 계산 → 모든 동반 멤버가 같은 stem을 공유(페어 유지).
        // GradeGrouped + 0★(무별점)은 리네임 제외(원본명 유지).
        let new_stem = req.rename.as_ref().and_then(|rule| {
            if rule.numbering == Numbering::GradeGrouped && e.stars == 0 {
                return None;
            }
            let ctx = NameCtx {
                order_seq: order,
                grade_seq: grade_counter[gi],
                grade: grade_letter(e.stars),
                stars: e.stars,
                label: label_folder(e.label),
                tag: e.tag.slug(),
                orig: &e.stem,
                numbering: rule.numbering,
            };
            Some(render_name(&rule.template, &ctx))
        });

        let target_dir = split_dir(&req.dest, req.split, e);
        if let Err(err) = std::fs::create_dir_all(&target_dir) {
            for src in &members {
                report.failed.push(((*src).clone(), err.to_string()));
            }
            progress.done += members.len();
            continue;
        }

        let mut planned: Vec<(PathBuf, String, String)> = Vec::new(); // src, original file_name, out_name
        for src in members {
            let file_name = match src.file_name().and_then(|s| s.to_str()) {
                Some(n) => n.to_string(),
                None => {
                    report.failed.push((src.clone(), "invalid filename".into()));
                    progress.done += 1;
                    continue;
                }
            };
            let out_name = match &new_stem {
                Some(stem) => match src.extension().and_then(|s| s.to_str()) {
                    Some(ext) => format!("{stem}.{ext}"),
                    None => stem.clone(),
                },
                None => file_name.clone(),
            };
            // 이미 대상 폴더에 같은 이름으로 있으면 그대로 둔다(나누기 모드 기본 dest = 원본 폴더,
            // 재귀 스캔 재실행). 보내면 복사는 `_001` 중복본, 이동은 제자리 리네임이 된다.
            if out_name == file_name && src.parent().is_some_and(|p| crate::config::same_folder(p, &target_dir)) {
                report.outputs.push((src.clone(), e.label, e.stars));
                report.in_place += 1;
                progress.done += 1;
                continue;
            }
            planned.push((src.clone(), file_name, out_name));
        }
        let names: Vec<String> = planned.iter().map(|(_, _, n)| n.clone()).collect();
        let resolved = unique_group(&target_dir, &names, req.conflict);

        for ((src, file_name, out_name), slot) in planned.into_iter().zip(resolved) {
            let Some((dst, conflict_renamed)) = slot else {
                report.skipped += 1;
                progress.done += 1;
                continue;
            };
            progress.current = file_name.clone();
            if !on_progress(&progress) {
                report.canceled = true;
                return report;
            }

            let size = std::fs::metadata(&src).map(|m| m.len()).unwrap_or(0);
            let result = match req.action {
                Action::Copy => copy_file(&src, &dst),
                Action::Move => move_file(&src, &dst),
            };

            match result {
                Ok(()) => {
                    report.outputs.push((dst, e.label, e.stars));
                    report.transferred += 1;
                    report.bytes += size;
                    match kind_of(&src) {
                        Some(Kind::Raw) => report.raw_count += 1,
                        Some(Kind::Image) => report.image_count += 1,
                        None => {}
                    }
                    if req.action == Action::Move && src.exists() {
                        report.remove_failed.push(src.clone());
                    }
                    let final_name = conflict_renamed.unwrap_or(out_name);
                    if final_name != file_name {
                        report.renamed.push((file_name, final_name));
                    }
                }
                Err(err) => report.failed.push((src, err.to_string())),
            }
            progress.done += 1;
            progress.bytes = report.bytes;
        }
    }

    report
}

/// 전송하지 않고 (원본 파일명 → 새 파일명) 미리보기를 만든다(#26 다이얼로그 프리뷰).
/// 충돌(_001) 회피는 반영하지 않는다(대상 폴더 상태와 무관한 순수 이름 미리보기). `limit`개까지.
pub fn rename_preview(req: &TransferRequest, limit: usize) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut grade_counter = [0usize; 6];
    let mut order = 0usize;
    for e in req.entries {
        if !is_selected(req, e) {
            continue;
        }
        let members = select_members(e, req.companions);
        if members.is_empty() {
            continue;
        }
        order += 1;
        let gi = e.stars.min(5) as usize;
        grade_counter[gi] += 1;
        let new_stem = req.rename.as_ref().and_then(|rule| {
            if rule.numbering == Numbering::GradeGrouped && e.stars == 0 {
                return None;
            }
            let ctx = NameCtx {
                order_seq: order,
                grade_seq: grade_counter[gi],
                grade: grade_letter(e.stars),
                stars: e.stars,
                label: label_folder(e.label),
                tag: e.tag.slug(),
                orig: &e.stem,
                numbering: rule.numbering,
            };
            Some(render_name(&rule.template, &ctx))
        });
        for src in members {
            let file_name = src.file_name().and_then(|s| s.to_str()).unwrap_or("").to_string();
            let new_name = match &new_stem {
                Some(stem) => match src.extension().and_then(|s| s.to_str()) {
                    Some(ext) => format!("{stem}.{ext}"),
                    None => stem.clone(),
                },
                None => file_name.clone(),
            };
            out.push((file_name, new_name));
            if out.len() >= limit {
                return out;
            }
        }
    }
    out
}

/// rename 우선, 교차 디바이스면 copy+remove로 이동. 부분 실패 시 상태를 정리한다:
/// - copy 실패(디스크풀 등) → 대상의 불완전 사본을 제거하고 오류 반환(잘린 파일 잔존 방지).
/// - copy 성공 후 원본 삭제 실패 → **성공으로 처리**. 파일은 이미 대상에 온전히 있으므로,
///   실패로 보고하면 재시도가 `_001` 중복본을 만든다(원본 잔존이 중복 생성보다 안전).
///   Windows에서 흔한 원인인 읽기전용 속성(메모리카드에서 온 파일)은 해제 후 1회 재시도한다.
/// - 대상이 이미 있으면 아무것도 건드리지 않고 실패(덮어쓰기 금지 — rename은 대상을 조용히 대체한다).
pub(crate) fn move_file(src: &Path, dst: &Path) -> std::io::Result<()> {
    ensure_absent(dst)?;
    if std::fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    copy_then_remove(src, dst)
}

/// 덮어쓰지 않는 복사. 대상이 이미 있으면 실패하고, 복사 도중 실패하면 불완전 사본을 지운다
/// (대상은 직전까지 없었으므로 지워도 남의 파일이 아니다).
pub(crate) fn copy_file(src: &Path, dst: &Path) -> std::io::Result<()> {
    ensure_absent(dst)?;
    if let Err(e) = std::fs::copy(src, dst) {
        let _ = std::fs::remove_file(dst);
        return Err(e);
    }
    Ok(())
}

/// 전송·정리의 마지막 방어선: 대상 경로에 무엇이든 있으면 AlreadyExists.
/// 이 앱에 덮어쓰기 정책은 없다(ConflictPolicy는 Skip/AutoIncrement뿐).
fn ensure_absent(dst: &Path) -> std::io::Result<()> {
    if std::fs::symlink_metadata(dst).is_ok() {
        return Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, "destination already exists"));
    }
    Ok(())
}

/// 교차 디바이스 이동 폴백 본체(위 계약 참조). move_file에서 분리해 직접 테스트한다.
fn copy_then_remove(src: &Path, dst: &Path) -> std::io::Result<()> {
    ensure_absent(dst)?; // 아래 정리 remove_file이 기존 파일을 지우지 않게 먼저 막는다.
    if let Err(e) = std::fs::copy(src, dst) {
        let _ = std::fs::remove_file(dst); // 불완전 사본 정리(없으면 무시)
        return Err(e);
    }
    if std::fs::remove_file(src).is_err() {
        retry_remove_readonly(src);
    }
    Ok(())
}

/// Windows: 읽기전용 속성 때문에 삭제가 거부된 파일을 속성 해제 후 1회 재시도(best-effort).
/// Unix에선 파일 삭제가 파일 자체 권한과 무관(디렉토리 권한 문제)해 재시도가 무의미하다.
#[cfg(windows)]
// Windows에서 읽기전용 속성 해제는 의도된 동작(Unix의 world-writable 경고는 여기 무관).
#[allow(clippy::permissions_set_readonly_false)]
fn retry_remove_readonly(src: &Path) {
    if let Ok(meta) = std::fs::metadata(src) {
        let mut perm = meta.permissions();
        perm.set_readonly(false);
        if std::fs::set_permissions(src, perm).is_ok() {
            let _ = std::fs::remove_file(src);
        }
    }
}

#[cfg(not(windows))]
fn retry_remove_readonly(_src: &Path) {}

fn label_folder(label: Label) -> &'static str {
    match label {
        Label::Pick => "pick",
        Label::Hold => "hold",
        Label::Reject => "reject",
        Label::Unrated => "unrated",
    }
}

/// 라벨 분기 폴더명. 라벨이 있으면 라벨 폴더, 라벨 없이 별점만 매긴 항목은
/// `5star` 같은 별점 폴더로 보낸다(#23/#24 함정 방지: 별점-only 베스트컷이 `unrated/`로 가지 않게).
fn split_folder(label: Label, stars: u8) -> String {
    if label != Label::Unrated {
        label_folder(label).to_string()
    } else if stars >= 1 {
        format!("{}star", stars.min(5))
    } else {
        "unrated".to_string()
    }
}

fn stars_folder(stars: u8) -> String {
    if stars >= 1 {
        format!("{}star", stars.min(5))
    } else {
        "unrated".to_string()
    }
}

fn split_dir(dest: &Path, split: TransferSplit, e: &Entry) -> PathBuf {
    match split {
        TransferSplit::None => dest.to_path_buf(),
        TransferSplit::Label => dest.join(split_folder(e.label, e.stars)),
        TransferSplit::Stars => dest.join(stars_folder(e.stars)),
        TransferSplit::Tag => dest.join(format!("@{}", e.tag.slug())),
    }
}

// ── 파일번호 매칭 (RawPull 점프/필터 계승) ──────────────────────────

/// 입력 텍스트를 구분자(`, ; 탭 줄바꿈`)로 쪼개 중복 제거한 검색어 목록.
pub fn parse_terms(text: &str) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for raw in text.split([',', ';', '\t', '\n', '\r']) {
        let t = raw.trim();
        if !t.is_empty() && seen.insert(t.to_ascii_lowercase()) {
            out.push(t.to_string());
        }
    }
    out
}

/// 검색어에 매칭되는 항목 인덱스 목록(stem 기준 contains/exact).
pub fn match_indices(entries: &[Entry], terms: &[String], mode: MatchMode) -> Vec<usize> {
    let lowered: Vec<String> = terms.iter().map(|t| t.to_ascii_lowercase()).collect();
    let mut out = Vec::new();
    for (i, e) in entries.iter().enumerate() {
        let stem = e.stem.to_ascii_lowercase();
        let hit = lowered.iter().any(|t| match mode {
            MatchMode::Exact => &stem == t,
            MatchMode::Contains => stem.contains(t.as_str()),
        });
        if hit {
            out.push(i);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outputs_include_only_final_transferred_and_in_place_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("out");
        std::fs::create_dir(&dest).unwrap();
        let source = tmp.path().join("camera.NEF");
        let kept = dest.join("keep.JPG");
        for path in [&source, &kept, &dest.join("A1.NEF")] {
            std::fs::write(path, b"photo").unwrap();
        }
        let mut camera = Entry::from_members("camera".into(), vec![source]);
        camera.label = Label::Pick;
        camera.stars = 5;
        let entries = [
            camera,
            Entry::from_members("keep".into(), vec![kept.clone()]),
            Entry::from_members("missing".into(), vec![tmp.path().join("missing.JPG")]),
        ];
        let mut req = TransferRequest {
            entries: &entries, labels: vec![Label::Pick, Label::Unrated], stars: vec![],
            tags: vec![], action: Action::Copy, companions: Companions::Both, dest: dest.clone(),
            split: TransferSplit::None, conflict: ConflictPolicy::AutoIncrement,
            rename: Some(RenameRule { template: "{gradeseq}".into(), numbering: Numbering::GradeGrouped }),
        };
        let report = execute(&req);
        assert_eq!(report.failed.len(), 1);
        assert_eq!(report.in_place, 1);
        assert_eq!(report.outputs, vec![
            (dest.join("A1_001.NEF"), Label::Pick, 5),
            (kept.clone(), Label::Unrated, 0),
        ]);

        req.conflict = ConflictPolicy::Skip;
        let report = execute(&req);
        assert_eq!(report.skipped, 1);
        assert_eq!(report.outputs, vec![(kept, Label::Unrated, 0)]);
    }

    #[test]
    fn copy_then_remove_moves_content() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("a.jpg");
        let dst = tmp.path().join("b.jpg");
        std::fs::write(&src, b"payload").unwrap();
        copy_then_remove(&src, &dst).unwrap();
        assert!(!src.exists());
        assert_eq!(std::fs::read(&dst).unwrap(), b"payload");
    }

    #[test]
    fn copy_then_remove_copy_failure_leaves_no_partial() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("a.jpg");
        std::fs::write(&src, b"payload").unwrap();
        let dst = tmp.path().join("no-such-dir").join("b.jpg");
        assert!(copy_then_remove(&src, &dst).is_err());
        assert!(src.exists(), "실패 시 원본은 보존");
        assert!(!dst.exists(), "대상에 불완전 사본이 남지 않음");
    }

    /// 덮어쓰기 금지: 대상이 이미 있으면 세 경로(복사·이동·교차 디바이스 폴백) 모두 실패하고
    /// 원본과 기존 대상 둘 다 그대로 남는다.
    #[test]
    fn file_ops_never_overwrite_existing_destination() {
        type Op = fn(&Path, &Path) -> std::io::Result<()>;
        let ops: [(&str, Op); 3] = [("copy_file", copy_file), ("move_file", move_file), ("copy_then_remove", copy_then_remove)];
        for (name, op) in ops {
            let tmp = tempfile::tempdir().unwrap();
            let src = tmp.path().join("a.jpg");
            let dst = tmp.path().join("b.jpg");
            std::fs::write(&src, b"new").unwrap();
            std::fs::write(&dst, b"old").unwrap();
            let err = op(&src, &dst).expect_err(name);
            assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists, "{name}");
            assert_eq!(std::fs::read(&src).unwrap(), b"new", "{name}: 원본 보존");
            assert_eq!(std::fs::read(&dst).unwrap(), b"old", "{name}: 기존 대상 보존");
        }
    }

    #[test]
    fn unique_group_separates_same_names_inside_group() {
        let tmp = tempfile::tempdir().unwrap();
        let names: Vec<String> = ["X.JPG", "X.NEF", "x.jpg", "X.NEF"].iter().map(|s| s.to_string()).collect();
        let got: Vec<Option<String>> = unique_group(tmp.path(), &names, ConflictPolicy::AutoIncrement)
            .into_iter()
            .map(|r| r.map(|(p, _)| p.file_name().unwrap().to_string_lossy().into_owned()))
            .collect();
        let want = ["X.JPG", "X.NEF", "x_001.jpg", "X_001.NEF"];
        assert_eq!(got, want.map(|s| Some(s.to_string())), "k번째 동명 파일끼리 같은 접미사");
        // Skip: 원래 이름을 쓸 수 없는 두 번째 묶음만 건너뛴다.
        let got = unique_group(tmp.path(), &names, ConflictPolicy::Skip);
        assert_eq!(got.iter().map(|r| r.is_some()).collect::<Vec<_>>(), [true, true, false, false]);
    }

    /// copy 성공 후 원본 삭제가 거부돼도 성공으로 처리(재시도발 `_001` 중복 방지 계약).
    /// Unix에서 부모 디렉토리 쓰기 권한을 빼앗아 remove_file 실패를 재현한다.
    #[cfg(unix)]
    #[test]
    fn copy_then_remove_remove_denied_counts_as_success() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let src_dir = tmp.path().join("locked");
        std::fs::create_dir_all(&src_dir).unwrap();
        let src = src_dir.join("a.jpg");
        let dst = tmp.path().join("b.jpg");
        std::fs::write(&src, b"payload").unwrap();
        std::fs::set_permissions(&src_dir, std::fs::Permissions::from_mode(0o555)).unwrap();

        let result = copy_then_remove(&src, &dst);

        // tempdir 정리를 위해 권한 원복(검증 전에 해도 무방 — 결과는 이미 확정).
        std::fs::set_permissions(&src_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(result.is_ok(), "대상에 온전히 복사됐으면 성공으로 보고");
        assert_eq!(std::fs::read(&dst).unwrap(), b"payload");
        assert!(src.exists(), "삭제 거부된 원본은 잔존(중복 생성보다 안전)");
    }
}
