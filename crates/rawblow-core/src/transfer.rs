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
    pub bytes: u64,
    /// 사용자가 진행 중 취소해 도중에 멈췄으면 true(#35). 이미 옮긴 파일은 그대로 둔다.
    pub canceled: bool,
    /// Move에서 대상 복사는 성공했으나 원본 삭제가 실패해 **원본이 그대로 남은** 파일들(#63).
    /// 전송 자체는 성공(transferred에 포함)으로 세되, 사용자에게 원본 잔존을 정직하게 알리려고 기록한다.
    pub remove_failed: Vec<PathBuf>,
    /// Move로 자리를 옮긴 파일(원래 경로 → 새 경로). 원본이 남은 파일은 `remove_failed`에만 든다.
    /// 앱이 분류 기록을 새 경로로 이어 붙이는 데 쓴다.
    pub moved: Vec<(PathBuf, PathBuf)>,
}

impl TransferReport {
    /// 이동에 성공한 파일을 기록한다. 원본이 지워지지 않았으면 원본 잔존으로 센다(#63).
    pub(crate) fn note_moved(&mut self, src: &Path, dst: &Path, progress: &mut Progress) {
        if src.exists() {
            self.remove_failed.push(src.to_path_buf());
        } else {
            let pair = (src.to_path_buf(), dst.to_path_buf());
            progress.moved.push(pair.clone());
            self.moved.push(pair);
        }
    }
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
    /// 방금 옮긴 파일(원래 경로 → 새 경로). 한 번만 싣는다. 작업이 끝나기를 다 기다리지 못하고 앱을
    /// 닫을 때, 그때까지 옮긴 파일의 분류를 이어 붙이는 데 쓴다.
    pub moved: Vec<(PathBuf, PathBuf)>,
}

impl Progress {
    /// 옮긴 파일이 있으면 바로 보고한다. 다음 파일을 준비하다 멈춰도(정리의 촬영 정보 읽기 등) 이미
    /// 옮긴 기록은 전해져 있게. 취소는 다음 파일 직전의 보고가 받는다.
    pub(crate) fn report_moved(&mut self, on_progress: &mut dyn FnMut(&Progress) -> bool) {
        if !self.moved.is_empty() {
            on_progress(self);
            self.moved.clear();
        }
    }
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
/// 이동은 파일을 옮긴 직후에도 알리려고 한 번 더 부르며([`Progress::moved`]), 그 반환값은 보지 않는다.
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
        moved: Vec::new(),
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
                    report.transferred += 1;
                    report.bytes += size;
                    match kind_of(&src) {
                        Some(Kind::Raw) => report.raw_count += 1,
                        Some(Kind::Image) => report.image_count += 1,
                        None => {}
                    }
                    if req.action == Action::Move {
                        report.note_moved(&src, &dst, &mut progress);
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
            progress.report_moved(on_progress);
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
/// - copy 실패(디스크풀 등)·크기 불일치 → 임시 사본을 제거하고 오류 반환(원본은 그대로).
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

/// 덮어쓰지 않는 복사. 대상이 이미 있으면 실패하고, 복사 도중 실패하면 임시 사본을 지운다.
pub(crate) fn copy_file(src: &Path, dst: &Path) -> std::io::Result<()> {
    copy_via_temp(src, dst, false)
}

/// 대상 폴더의 임시 이름에 복사하고, 크기가 원본과 같은 것을 확인한 뒤 최종 이름으로 바꾼다.
/// 복사 도중 앱이 꺼지거나 전원이 나가도 **최종 이름에는 온전한 파일만** 있다 — 예전엔 최종 이름에
/// 바로 써서, 잘린 사본이 남고 다시 실행하면 온전한 사본이 `_001`이 됐다.
/// `durable`이면 디스크에 닿은 것까지 확인한다. 원본을 지우는 이동에서만 쓴다(복사는 원본이 남는다).
fn copy_via_temp(src: &Path, dst: &Path, durable: bool) -> std::io::Result<()> {
    copy_via_temp_with(src, dst, durable, |src, tmp| std::fs::copy(src, tmp))
}

/// [`copy_via_temp`] 본체. 바이트를 옮기는 부분만 받아, 복사 도중과 실패를 테스트한다.
fn copy_via_temp_with(
    src: &Path,
    dst: &Path,
    durable: bool,
    copy_bytes: impl FnOnce(&Path, &Path) -> std::io::Result<u64>,
) -> std::io::Result<()> {
    ensure_absent(dst)?;
    let tmp = part_path_for(dst);
    let copy = || -> std::io::Result<()> {
        copy_bytes(src, &tmp)?;
        let (want, got) = (std::fs::metadata(src)?.len(), std::fs::metadata(&tmp)?.len());
        if want != got {
            return Err(std::io::Error::other(format!("size mismatch after copy: {got} of {want} bytes")));
        }
        if durable {
            flush_to_disk(&tmp)?;
        }
        ensure_absent(dst)?; // 복사하는 사이 같은 이름이 생겼으면 덮어쓰지 않는다(rename은 조용히 대체).
        rename_part(&tmp, dst)
    };
    copy().inspect_err(|_| remove_part(&tmp))
}

/// 복사 중에만 쓰는 이름. 지원 확장자가 아니라서 앱이 스캔하지 않는다. 원래 파일명을 넣으면
/// 이름이 긴 파일에서 길이 제한(255바이트)을 넘을 수 있어 넣지 않는다.
fn part_path_for(dst: &Path) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    dst.with_file_name(format!(".rawblow-{}-{seq}.part", std::process::id()))
}

#[cfg(not(target_os = "macos"))]
fn rename_part(tmp: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::rename(tmp, dst)
}

/// 맥 Finder의 「잠금」(uchg)은 사본에도 따라오고, 잠긴 파일은 이름을 바꿀 수 없다.
/// 잠시 풀고 이름을 바꾼 뒤 원래대로 잠근다.
#[cfg(target_os = "macos")]
fn rename_part(tmp: &Path, dst: &Path) -> std::io::Result<()> {
    let locked = mac_unlock(tmp);
    std::fs::rename(tmp, dst)?;
    if let Some(flags) = locked {
        let _ = mac_set_flags(dst, flags);
    }
    Ok(())
}

/// 잠긴 파일이면 풀고 원래 플래그를 돌려준다. 안 잠겼으면 None.
#[cfg(target_os = "macos")]
fn mac_unlock(path: &Path) -> Option<u32> {
    use std::os::macos::fs::MetadataExt;
    const LOCKED: u32 = 0x2 | 0x4; // UF_IMMUTABLE | UF_APPEND
    let flags = std::fs::symlink_metadata(path).ok()?.st_flags();
    (flags & LOCKED != 0 && mac_set_flags(path, flags & !LOCKED).is_ok()).then_some(flags)
}

#[cfg(target_os = "macos")]
fn mac_set_flags(path: &Path, flags: u32) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    extern "C" {
        fn chflags(path: *const std::ffi::c_char, flags: std::ffi::c_uint) -> std::ffi::c_int;
    }
    let c = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: c는 호출이 끝날 때까지 살아 있는 NUL 종료 문자열이다.
    match unsafe { chflags(c.as_ptr(), flags) } {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}

/// 임시 사본을 지운다. 읽기 전용 원본의 사본은 윈도우에서 읽기 전용이라 한 번에 안 지워진다.
fn remove_part(tmp: &Path) {
    #[cfg(target_os = "macos")]
    mac_unlock(tmp);
    if std::fs::remove_file(tmp).is_err() {
        retry_remove_readonly(tmp);
    }
}

/// 파일 내용을 디스크까지 내려보낸다. 디스크 오류·용량 부족만 실패로 본다 — 네트워크 드라이브처럼
/// 이 동작을 지원하지 않는 곳에서 이동 자체가 막히지 않게.
fn flush_to_disk(path: &Path) -> std::io::Result<()> {
    // 윈도우는 쓰기로 연 파일만 내려보낼 수 있다. 읽기 전용 사본이면 건너뛴다(크기 확인은 이미 했다).
    let file = std::fs::OpenOptions::new().write(true).open(path).or_else(|_| std::fs::File::open(path))?;
    match file.sync_all() {
        Err(e) if is_media_error(&e) => Err(e),
        _ => Ok(()),
    }
}

fn is_media_error(e: &std::io::Error) -> bool {
    #[cfg(unix)]
    const EIO: i32 = 5;
    #[cfg(windows)]
    const EIO: i32 = 1117; // ERROR_IO_DEVICE
    e.raw_os_error() == Some(EIO)
        || matches!(e.kind(), std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded)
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
    copy_via_temp(src, dst, true)?; // 크기 확인·디스크 기록까지 끝난 뒤에만 원본을 지운다.
    if std::fs::remove_file(src).is_err() {
        retry_remove_readonly(src);
    }
    Ok(())
}

/// Windows: 읽기전용 속성 때문에 삭제가 거부된 파일을 속성 해제 후 1회 재시도(best-effort).
/// Unix에선 파일 삭제가 파일 자체 권한과 무관(디렉토리 권한 문제)해 재시도가 무의미하다.
#[cfg(windows)]
fn retry_remove_readonly(src: &Path) {
    retry_remove_readonly_with(src, |path| std::fs::remove_file(path));
}

#[cfg(any(windows, test))]
#[allow(clippy::permissions_set_readonly_false)] // Windows 파일 속성을 다룬다.
fn retry_remove_readonly_with(src: &Path, remove: impl FnOnce(&Path) -> std::io::Result<()>) {
    let Ok(meta) = std::fs::metadata(src) else { return };
    let original = meta.permissions();
    if !original.readonly() {
        return;
    }
    let mut writable = original.clone();
    writable.set_readonly(false);
    if std::fs::set_permissions(src, writable).is_ok() && remove(src).is_err() {
        let _ = std::fs::set_permissions(src, original);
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
    #[test]
    fn failed_removal_restores_readonly_source() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("protected.nef");
        std::fs::write(&src, b"photo").unwrap();
        let initial = std::fs::metadata(&src).unwrap().permissions();
        let mut protected = initial.clone();
        protected.set_readonly(true);
        std::fs::set_permissions(&src, protected).unwrap();

        let mut retried = false;
        super::retry_remove_readonly_with(&src, |path| {
            retried = true;
            assert!(!path.metadata()?.permissions().readonly());
            Err(std::io::ErrorKind::PermissionDenied.into())
        });
        assert!(retried);
        assert!(src.metadata().unwrap().permissions().readonly());
        std::fs::set_permissions(src, initial).unwrap();
    }

    use super::*;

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

    /// 복사하는 동안 최종 이름은 비어 있다. 도중에 실패하거나 크기가 모자라면 아무것도 남기지 않고
    /// 원본을 지키며, 다 쓴 뒤에만 최종 이름이 생긴다.
    #[test]
    fn final_name_appears_only_after_a_complete_copy() {
        let names = |dir: &Path| -> Vec<String> {
            std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect()
        };
        // (쓴 내용, 복사 함수의 결과, 끝까지 성공해야 하는지)
        let cases: [(&[u8], std::io::Result<u64>, bool); 3] = [
            (b"payload", Ok(7), true),
            (b"pay", Ok(3), false),
            (b"pay", Err(std::io::ErrorKind::StorageFull.into()), false),
        ];
        for (written, result, ok) in cases {
            let tmp = tempfile::tempdir().unwrap();
            let (src, out) = (tmp.path().join("a.jpg"), tmp.path().join("out"));
            std::fs::write(&src, b"payload").unwrap();
            std::fs::create_dir(&out).unwrap();
            let dst = out.join("a.jpg");
            let got = copy_via_temp_with(&src, &dst, true, |_, part| {
                std::fs::write(part, written).unwrap();
                assert!(!dst.exists(), "쓰는 동안 최종 이름은 비어 있다");
                assert_eq!(names(&out).len(), 1);
                result
            });
            assert_eq!(got.is_ok(), ok, "{got:?}");
            let want: &[&str] = if ok { &["a.jpg"] } else { &[] };
            assert_eq!(names(&out), want);
            assert_eq!(std::fs::read(&src).unwrap(), b"payload");
        }
    }

    /// 복사가 끝나면 임시 파일이 남지 않고, 읽기 전용 원본도 옮겨진다(복사는 원본을 남긴다).
    #[test]
    fn copy_leaves_only_the_final_name() {
        type Op = fn(&Path, &Path) -> std::io::Result<()>;
        let ops: [(&str, Op); 2] = [("copy_file", copy_file), ("copy_then_remove", copy_then_remove)];
        for (name, op) in ops {
            let tmp = tempfile::tempdir().unwrap();
            let src = tmp.path().join("a.jpg");
            let out = tmp.path().join("out");
            std::fs::create_dir(&out).unwrap();
            std::fs::write(&src, b"payload").unwrap();
            let mut perm = src.metadata().unwrap().permissions();
            perm.set_readonly(true);
            std::fs::set_permissions(&src, perm).unwrap();
            op(&src, &out.join("a.jpg")).unwrap();
            let names: Vec<_> = std::fs::read_dir(&out).unwrap().map(|e| e.unwrap().file_name()).collect();
            assert_eq!(names, ["a.jpg"], "{name}");
            assert_eq!(std::fs::read(out.join("a.jpg")).unwrap(), b"payload", "{name}");
            assert_eq!(src.exists(), name == "copy_file", "{name}: 원본");
        }
    }

    /// 임시 이름은 지원 확장자가 아니어야 한다 — 복사 도중 폴더를 열어도 잘린 사진이 목록에 안 뜬다.
    #[test]
    fn part_name_is_never_scanned() {
        let a = part_path_for(Path::new("/out/DSC_0001.NEF"));
        let b = part_path_for(Path::new("/out/DSC_0001.NEF"));
        assert_ne!(a, b);
        assert_eq!(a.parent(), Some(Path::new("/out")));
        assert!(crate::model::kind_of(&a).is_none());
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
