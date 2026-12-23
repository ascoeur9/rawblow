//! 앱 동작 회귀 가드(v0.7.2 검토에서 나온 문제). 화면은 실제 프레임을 돌려 확인한다.

use super::*;
use rawblow_core::model::Label;

fn item(path: impl Into<PathBuf>) -> Item {
    let path = path.into();
    let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
    Item {
        entry: Entry::from_members(stem, vec![path]),
        exif: None,
        exif_loaded: true,
        af: None,
        af_loaded: true,
        orient: None,
        orig_long: None,
        cull_note: None,
    }
}

/// 분류 없는 사진 n장을 연 앱.
fn app(n: usize) -> RawBlowApp {
    RawBlowApp::settings_qa_begin();
    let mut app = RawBlowApp::for_settings_qa();
    app.items = (0..n).map(|i| item(format!("Z:/photos/IMG_{i:04}.JPG"))).collect();
    app.folder = Some("Z:/photos".into());
    app.filter = Filter::All;
    app.cfg.auto_advance = false;
    app.grid_cols = 4;
    app.show_settings = false; // for_settings_qa는 설정 창을 연 채로 시작한다
    app.show_map = false;
    assert!(!app.has_modal());
    app
}

/// 이름만 남기고 끝나면 지우는 임시 폴더.
struct TempDir(PathBuf);
impl TempDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("rb_reg_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn ctx() -> egui::Context {
    let c = egui::Context::default();
    theme::apply(&c);
    crate::fonts::install(&c, Lang::Ko);
    c
}

fn key(key: egui::Key, pressed: bool) -> egui::Event {
    egui::Event::Key { key, physical_key: None, pressed, repeat: false, modifiers: egui::Modifiers::NONE }
}

/// 눌렀다 뗀다. 떼지 않고 또 누르면 egui가 반복 입력으로 본다.
fn tap(k: egui::Key) -> Vec<egui::Event> {
    vec![key(k, true), key(k, false)]
}

fn input(events: Vec<egui::Event>) -> egui::RawInput {
    egui::RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1440.0, 900.0))),
        events,
        ..Default::default()
    }
}

fn frame(c: &egui::Context, a: &mut RawBlowApp, events: Vec<egui::Event>) {
    let _ = c.run(input(events), |c| {
        if !a.has_modal() {
            a.handle_keys(c);
        }
        a.ui_screen(c);
        if a.jump_open {
            a.ui_jump(c);
        }
    });
}

fn picked(a: &RawBlowApp) -> Vec<usize> {
    a.items.iter().enumerate().filter(|(_, i)| i.entry.label == Label::Pick).map(|(i, _)| i).collect()
}

// ── 키 입력 · 선택 ─────────────────────────────────────────────

#[test]
fn fullscreen_after_grid_selection_labels_only_the_shown_photo() {
    let (c, mut a) = (ctx(), app(30));
    a.view = ViewMode::Grid;
    frame(&c, &mut a, vec![]);
    a.selected = (0..10).collect();
    a.index = 9;
    frame(&c, &mut a, tap(egui::Key::F11));
    assert!(a.fullscreen);
    frame(&c, &mut a, tap(egui::Key::Q));
    assert_eq!(picked(&a), vec![9], "전체화면에 보이는 한 장만 분류된다");
}

#[test]
fn jump_in_grid_clears_the_old_selection() {
    let (c, mut a) = (ctx(), app(400));
    a.view = ViewMode::Grid;
    frame(&c, &mut a, vec![]);
    a.selected = (0..5).collect();
    frame(&c, &mut a, tap(egui::Key::G));
    assert!(a.jump_open);
    a.jump_by_number = true;
    a.jump_text = "300".into();
    frame(&c, &mut a, tap(egui::Key::Enter));
    assert_eq!(a.index, 299);
    frame(&c, &mut a, tap(egui::Key::Q));
    assert_eq!(picked(&a), vec![299], "점프한 사진만 분류된다");
}

/// 분류 키를 누르고 있어도 한 번만 적용된다(자동 이동이 켜져 있으면 줄줄이 분류되던 문제).
#[test]
fn holding_a_label_key_labels_one_photo() {
    let (c, mut a) = (ctx(), app(10));
    a.view = ViewMode::Single;
    a.cfg.auto_advance = true;
    for _ in 0..5 {
        frame(&c, &mut a, vec![key(egui::Key::Q, true)]);
    }
    assert_eq!(picked(&a), vec![0]);
    frame(&c, &mut a, vec![key(egui::Key::Q, false)]);
    frame(&c, &mut a, tap(egui::Key::Q));
    assert_eq!(picked(&a), vec![0, 1], "떼고 다시 누르면 다음 사진에 적용된다");
}

/// Tab으로 버튼에 포커스가 간 뒤에도 Space는 창맞춤 전환에만 쓰인다.
#[test]
fn space_is_consumed_by_the_shortcut() {
    let (c, mut a) = (ctx(), app(3));
    a.view = ViewMode::Single;
    frame(&c, &mut a, vec![]);
    frame(&c, &mut a, tap(egui::Key::Tab));
    let fit = a.fit;
    let mut left = true;
    let _ = c.run(input(tap(egui::Key::Space)), |c| {
        a.handle_keys(c);
        left = c.input(|i| i.key_pressed(egui::Key::Space));
    });
    assert_ne!(a.fit, fit, "창맞춤은 전환되고");
    assert!(!left, "포커스가 있는 버튼에는 Space가 남지 않는다");
}

/// 원본 크기를 읽는 중에 1:1 → 창맞춤으로 되돌리면, 크기가 도착해도 창맞춤으로 남는다.
#[test]
fn toggling_fit_twice_cancels_the_pending_one_to_one() {
    let (c, mut a) = (ctx(), app(1));
    a.view = ViewMode::Single;
    a.items[0].exif_loaded = false;
    let img = egui::ColorImage::new([1920, 1280], Color32::GRAY);
    a.thumbs.insert(0, c.load_texture("p", img, egui::TextureOptions::LINEAR), false);
    frame(&c, &mut a, vec![]);
    frame(&c, &mut a, tap(egui::Key::Space));
    frame(&c, &mut a, tap(egui::Key::Space));
    assert!(a.fit);
    a.items[0].orig_long = Some(8256);
    a.items[0].exif_loaded = true;
    frame(&c, &mut a, vec![]);
    assert!(a.fit);
}

#[test]
fn opening_settings_keeps_the_exif_toggle() {
    let (c, mut a) = (ctx(), app(3));
    frame(&c, &mut a, vec![]);
    let before = a.show_exif;
    frame(&c, &mut a, tap(egui::Key::I));
    assert_eq!(a.show_exif, !before);
    a.show_settings = true;
    frame(&c, &mut a, vec![]);
    assert_eq!(a.show_exif, !before, "설정을 열기만 했는데 되돌아가면 안 된다");
}

// ── 그리드 스크롤 ──────────────────────────────────────────────

#[test]
fn switching_to_grid_scrolls_to_the_current_photo() {
    let (c, mut a) = (ctx(), app(1000));
    a.view = ViewMode::Single;
    a.index = 500;
    frame(&c, &mut a, vec![]);
    frame(&c, &mut a, tap(egui::Key::T));
    frame(&c, &mut a, vec![]);
    assert!(a.view == ViewMode::Grid);
    let row = 500 / a.grid_cols.clamp(4, 12);
    assert!(a.grid_visible_rows.contains(&row), "현재 줄 {row}, 보이는 줄 {:?}", a.grid_visible_rows);
}

/// ↓로 내려가는 동안 지금 사진 칸의 강조 테두리가 늘 화면 안에 온전히 그려진다.
#[test]
fn current_cell_stays_fully_on_screen_when_moving_down() {
    for cols in [4usize, 8] {
        let (c, mut a) = (ctx(), app(400));
        a.view = ViewMode::Grid;
        a.cfg.grid_cols = cols;
        a.grid_cols = cols;
        let mut hidden = vec![];
        for row in 0..400 / cols {
            let mut shown = false;
            for pass in 0..3 {
                let ev = if pass == 0 && row > 0 { tap(egui::Key::ArrowDown) } else { vec![] };
                let out = c.run(input(ev), |c| {
                    a.handle_keys(c);
                    egui::CentralPanel::default().frame(egui::Frame::none()).show(c, |ui| {
                        ui.set_max_height(760.0);
                        a.ui_grid(ui);
                    });
                });
                shown = out.shapes.iter().any(|s| match &s.shape {
                    egui::Shape::Rect(r) => {
                        r.stroke.color == theme::ACCENT
                            && r.stroke.width > 0.0
                            && s.clip_rect.expand(1.0).contains_rect(r.rect)
                    }
                    _ => false,
                });
            }
            assert_eq!(a.index / cols, row);
            if !shown {
                hidden.push(row);
            }
        }
        assert!(hidden.is_empty(), "{cols}열: 강조 테두리가 잘리거나 안 보인 줄 {hidden:?}");
    }
}

// ── 스캔 · 디코딩 요청 · 모니터 조사 ──────────────────────────────

/// 스캔하는 사이 표시 색이 바뀌어도(모니터 이동·광색역 토글) 스캔 결과를 버리지 않는다.
#[test]
fn scan_result_survives_a_display_color_change() {
    let mut a = app(0);
    a.folder = Some("/x".into());
    a.scanning = true;
    let (tx, rx) = crossbeam_channel::bounded(1);
    a.scan_rx = Some(rx);
    tx.send(FolderScan { folder: "/x".into(), items: vec![item("/x/a.jpg")], sidecar_error: None }).unwrap();
    a.restart_decodes();
    let _ = egui::Context::default().run(egui::RawInput::default(), |c| a.drain_folder_scan(c));
    assert!(!a.scanning);
    assert_eq!(a.items.len(), 1);
}

/// 목록이 모두 디스크 캐시에 들어가면 더 요청하지 않는다(예전에는 유휴 상태에서도 계속 디코딩했다).
#[test]
fn prefetch_goes_idle_when_everything_is_cached() {
    let dir = TempDir::new("prefetch");
    let mut a = app(0);
    a.worker = Worker::new(1, dir.0.join("cache"));
    for i in 0..20u8 {
        let p = dir.0.join(format!("{i:03}.jpg"));
        image::RgbImage::from_pixel(8, 8, image::Rgb([i, 9, 9])).save(&p).unwrap();
        a.items.push(item(p));
    }
    let mut requested = 0;
    let _ = egui::Context::default().run(egui::RawInput::default(), |c| {
        for _ in 0..30 {
            a.request_prefetch_window();
            requested += a.pending_prefetch.len();
            let t = Instant::now();
            while !a.pending_prefetch.is_empty() && t.elapsed() < Duration::from_secs(5) {
                a.drain_results(c);
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    });
    assert_eq!(requested, 20, "사진마다 한 번씩만 요청한다");
}

#[test]
fn monitor_is_probed_only_when_something_changed_or_time_passed() {
    let at = |x: f32| Some(Rect::from_min_size(Pos2::new(x, 0.0), Vec2::new(800.0, 600.0)));
    let ms = Duration::from_millis;
    let key = (Lang::Ko, at(0.0));
    assert!(color_probe_due(None, key), "첫 조사");
    assert!(!color_probe_due(Some((key, ms(500))), key), "그대로면 1초 안에는 다시 하지 않는다");
    assert!(color_probe_due(Some((key, ms(1100))), key), "프로파일만 바뀐 경우도 1초 뒤에는 잡는다");
    assert!(!color_probe_due(Some((key, ms(50))), (Lang::Ko, at(9.0))), "창을 끄는 중");
    assert!(color_probe_due(Some((key, ms(150))), (Lang::Ko, at(9.0))), "창을 옮긴 뒤");
    assert!(color_probe_due(Some((key, ms(0))), (Lang::En, at(0.0))), "언어가 바뀌면 이름을 새로 만든다");
}

// ── 분류 기록 ──────────────────────────────────────────────────

fn write_photos(dir: &Path, n: usize) {
    for i in 0..n {
        std::fs::write(dir.join(format!("IMG_{i:04}.JPG")), b"x").unwrap();
    }
}

fn open_items(a: &mut RawBlowApp, dir: &Path) {
    a.folder = Some(dir.to_path_buf());
    a.items = rawblow_core::scan::scan_folder(dir, false, SortOrder::Name)
        .into_iter()
        .map(|e| item(e.display))
        .collect();
}

/// 열 때 기록을 못 읽었으면(NAS 끊김) 저장할 때 다시 읽어, 그사이 새로 매긴 것만 얹는다.
#[test]
fn late_sidecar_is_merged_before_saving() {
    let dir = TempDir::new("late_sidecar");
    write_photos(&dir.0, 4);
    let mut a = app(0);
    open_items(&mut a, &dir.0);
    for it in &mut a.items {
        it.entry.label = Label::Pick;
        it.entry.stars = 4;
    }
    a.write_sidecar().unwrap();

    open_items(&mut a, &dir.0);
    a.sidecar_unread = true;
    a.items[0].entry.label = Label::Reject;
    a.write_sidecar().unwrap();
    assert!(!a.sidecar_unread);
    let labels: Vec<_> = a.items.iter().map(|i| (i.entry.label, i.entry.stars)).collect();
    assert_eq!(labels[0], (Label::Reject, 4));
    assert!(labels[1..].iter().all(|l| *l == (Label::Pick, 4)), "{labels:?}");

    // 저장할 것이 없어도 일정 시간 뒤 스스로 다시 읽는다.
    open_items(&mut a, &dir.0);
    a.sidecar_unread = true;
    a.sidecar_dirty = false;
    let Some(past) = Instant::now().checked_sub(Duration::from_secs(10)) else { return };
    a.last_save = past;
    let t = Instant::now();
    while a.sidecar_unread && t.elapsed() < Duration::from_secs(5) {
        let _ = egui::Context::default().run(egui::RawInput::default(), |c| a.retry_unread_sidecar(c));
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(a.items[1].entry.label, Label::Pick);
}

/// 이 폴더 안으로 옮긴 파일의 분류는 새 자리로 따라가 다시 열어도 남는다. 밖으로 나간 것은 그대로 둔다.
#[test]
fn moved_files_keep_their_labels() {
    let dir = TempDir::new("moved");
    write_photos(&dir.0, 2);
    let mut a = app(0);
    open_items(&mut a, &dir.0);
    a.scan_recursive = true;
    a.items[0].entry.label = Label::Pick;
    let (from, to) = (dir.0.join("IMG_0000.JPG"), dir.0.join("JPG/IMG_0000.JPG"));
    std::fs::create_dir(dir.0.join("JPG")).unwrap();
    std::fs::rename(&from, &to).unwrap();
    a.follow_moved(&[(from, to.clone()), (dir.0.join("IMG_0001.JPG"), "/elsewhere/IMG_0001.JPG".into())]);
    assert!(a.sidecar_dirty);
    assert_eq!(a.items[0].entry.display, to);
    assert_eq!(a.items[1].entry.display, dir.0.join("IMG_0001.JPG"));
    a.write_sidecar().unwrap();

    let mut entries = rawblow_core::scan::scan_folder(&dir.0, true, SortOrder::Name);
    let session = sidecar::try_load(&dir.0).unwrap().unwrap();
    sidecar::apply(&session, &mut entries, &dir.0);
    let moved = entries.iter().find(|e| e.display == to).unwrap();
    assert_eq!(moved.label, Label::Pick);
}

/// 대상 경로의 글자가 연 폴더와 달라도(윈도우·맥의 대소문자, 여기서는 심볼릭 링크) 같은 폴더 안이면
/// 분류가 따라간다. 원래 하위 폴더에 있던 사진은 파일명만으로 되찾지 못해 여기에 기댄다.
#[cfg(unix)]
#[test]
fn moved_files_keep_labels_when_the_path_is_spelled_differently() {
    let dir = TempDir::new("spelling");
    let folder = dir.0.join("Photos");
    std::fs::create_dir_all(folder.join("day1")).unwrap();
    std::fs::create_dir_all(folder.join("JPG")).unwrap();
    write_photos(&folder.join("day1"), 1);
    let alias = dir.0.join("alias");
    std::os::unix::fs::symlink(&folder, &alias).unwrap();
    let mut a = app(0);
    a.folder = Some(folder.clone());
    a.scan_recursive = true;
    let from = folder.join("day1/IMG_0000.JPG");
    a.items = vec![item(from.clone())];
    a.items[0].entry.label = Label::Pick;
    std::fs::rename(&from, folder.join("JPG/IMG_0000.JPG")).unwrap();
    a.follow_moved(&[(from, alias.join("JPG/IMG_0000.JPG"))]);
    a.write_sidecar().unwrap();

    let mut entries = rawblow_core::scan::scan_folder(&folder, true, SortOrder::Name);
    sidecar::apply(&sidecar::try_load(&folder).unwrap().unwrap(), &mut entries, &folder);
    assert_eq!(entries[0].label, Label::Pick);
}

/// 기록을 못 읽은 폴더에서는 이동을 시작하지 않는다 — 옮긴 뒤에는 옛 기록과 짝을 맞출 수 없어 덮어쓴다.
/// 시작할 때 다시 읽히면 되살린다. 라벨로 고르는 전송은 목록이 달라졌으므로 한 번 멈춘다.
#[test]
fn moving_waits_until_the_marks_are_readable() {
    let dir = TempDir::new("move_gate");
    write_photos(&dir.0, 2);
    let mut a = app(0);
    open_items(&mut a, &dir.0);
    assert!(a.ready_to_move(true) && a.ready_to_move(false), "읽은 폴더는 그대로");
    a.items[1].entry.label = Label::Pick;
    a.write_sidecar().unwrap();

    // session.json 자리에 폴더가 있으면 어느 OS에서나 「있는데 못 읽음」이다.
    let (file, aside) = (sidecar::sidecar_path(&dir.0), dir.0.join("aside.json"));
    std::fs::rename(&file, &aside).unwrap();
    std::fs::create_dir(&file).unwrap();
    open_items(&mut a, &dir.0);
    a.sidecar_unread = true;
    for by_marks in [true, false] {
        a.toast = None;
        assert!(!a.ready_to_move(by_marks));
        assert!(a.sidecar_unread && matches!(a.toast.as_ref().map(|t| t.kind), Some(ToastKind::Error)));
    }

    std::fs::remove_dir(&file).unwrap();
    std::fs::rename(&aside, &file).unwrap();
    assert!(!a.ready_to_move(true), "옮길 목록이 바뀌었다");
    assert_eq!(a.items[1].entry.label, Label::Pick);
    assert!(a.ready_to_move(true));
    open_items(&mut a, &dir.0);
    a.sidecar_unread = true;
    assert!(a.ready_to_move(false), "폴더 정리는 라벨과 무관하다");
    assert_eq!(a.items[1].entry.label, Label::Pick);
}

/// 저장하다가 기록이 다시 읽혀도 알린다.
#[test]
fn restoring_marks_while_saving_is_announced() {
    let dir = TempDir::new("restore_toast");
    write_photos(&dir.0, 2);
    let mut a = app(0);
    open_items(&mut a, &dir.0);
    a.items[1].entry.label = Label::Pick;
    a.write_sidecar().unwrap();
    open_items(&mut a, &dir.0);
    a.sidecar_unread = true;
    a.toast = None;
    a.items[0].entry.stars = 5;
    a.write_sidecar().unwrap();
    assert_eq!(a.items[1].entry.label, Label::Pick);
    assert!(a.toast.is_some());
}

/// 기록을 못 읽어 저장을 미루는 것은 저장 실패로 알리지 않는다. 기록이 읽힌 뒤의 저장 실패는 알린다.
#[test]
fn postponed_saves_are_not_reported_as_write_failures() {
    let dir = TempDir::new("postponed");
    write_photos(&dir.0, 1);
    let mut a = app(0);
    open_items(&mut a, &dir.0);
    std::fs::create_dir_all(sidecar::sidecar_path(&dir.0)).unwrap(); // 있는데 못 읽고, 쓸 수도 없다
    a.sidecar_unread = true;
    a.toast = None;
    let ctx = egui::Context::default();
    let save = |a: &mut RawBlowApp| {
        a.sidecar_dirty = true;
        a.last_save = Instant::now() - Duration::from_secs(60);
        a.save_sidecar_if_due(&ctx);
    };
    save(&mut a);
    save(&mut a);
    assert!(a.sidecar_dirty && a.save_error.is_none() && a.toast.is_none());

    a.merge_late_session(None, &dir.0);
    save(&mut a);
    assert!(a.save_error.is_some() && matches!(a.toast.as_ref().map(|t| t.kind), Some(ToastKind::Error)));
}

/// 그리드에서 여러 장을 고르고 전체화면에서 되돌리기를 해도 고른 사진은 그대로다.
#[test]
fn undo_in_fullscreen_keeps_the_grid_selection() {
    let mut a = app(12);
    a.view = ViewMode::Grid;
    a.selected = (0..10).collect();
    a.fullscreen = true;
    a.index = 3;
    a.set_label(Label::Pick);
    a.undo();
    assert_eq!(a.items[3].entry.label, Label::Unrated);
    assert_eq!(a.selected.len(), 10);
    a.fullscreen = false;
    a.redo();
    assert!(a.selected.is_empty(), "그리드에서는 되돌린 사진으로 옮겨 간다");
}

// ── AI 컬링 ────────────────────────────────────────────────────

fn run_cull(a: &mut RawBlowApp) {
    a.start_ai_cull();
    let c = egui::Context::default();
    let t = Instant::now();
    while a.ai_cull.is_some() && t.elapsed() < Duration::from_secs(30) {
        let _ = c.run(egui::RawInput::default(), |c| a.pump_ai_cull(c));
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(a.ai_cull.is_none(), "30초 안에 끝나야 한다");
}

fn labels(a: &RawBlowApp) -> Vec<Label> {
    a.items.iter().map(|i| i.entry.label).collect()
}

/// 미적 점수만 켠, 라벨로 결과를 매기는 설정.
fn aesthetic_only(top_n: usize) -> config::AiCullConfig {
    let mut cfg = config::AiCullConfig::default();
    cfg.clear_all_checks();
    cfg.use_aesthetic = true;
    cfg.top_n = top_n;
    cfg.target = AiCullTarget::Label;
    cfg
}

/// 시각적 중복 묶기만 켜도 선명도로 순위를 매겨 또렷한 컷을 남긴다.
#[test]
fn dedup_only_keeps_the_sharper_shot() {
    let dir = TempDir::new("dedup");
    let sharp = image::RgbImage::from_fn(640, 480, |x, y| {
        let base = (x * 200 / 640) as u8;
        let v = if (x / 4 + y / 4) % 2 == 0 { base.saturating_add(40) } else { base };
        image::Rgb([v, v, v])
    });
    let (blurry, clear) = (dir.0.join("a_blur.png"), dir.0.join("b_sharp.png"));
    image::imageops::blur(&sharp, 6.0).save(&blurry).unwrap();
    sharp.save(&clear).unwrap();
    let mut a = app(0);
    a.items = vec![item(blurry), item(clear)];
    let mut cfg = config::AiCullConfig::default();
    cfg.clear_all_checks();
    cfg.use_dedup = true;
    cfg.dedup_hamming = 20;
    cfg.dedup_keep = 1;
    cfg.scope_all = true;
    cfg.target = AiCullTarget::Label;
    a.cfg.ai_cull = cfg;
    a.cull_cache = Default::default();
    run_cull(&mut a);
    assert_eq!(labels(&a), vec![Label::Reject, Label::Pick]);
}

/// 상위 N장은 촬영 정보 조건을 통과한 컷 중에서 센다.
#[test]
fn top_n_counts_only_shots_inside_the_meta_filter() {
    let mut a = app(2);
    let cfg = config::AiCullConfig { use_iso_max: true, iso_max: 800, ..aesthetic_only(1) };
    let extra = |iso: u32| CullExtra {
        sharp: 0.0,
        dhash: None,
        shot_time: None,
        meta: rawblow_core::cull_ext::PhotoMeta { iso: Some(iso), ..Default::default() },
        face: None,
        sharp_ai: None,
        object_match: None,
        report: None,
    };
    let extras = [(0, extra(6400)), (1, extra(100))].into_iter().collect();
    a.apply_cull_verdicts(vec![(0, Verdict::Good, Some(0.9)), (1, Verdict::Good, Some(0.6))], extras, 0, cfg);
    assert_eq!(labels(&a), vec![Label::Unrated, Label::Pick]);
}

/// 미적 점수를 한 장도 못 냈으면(모델 로드·추론 실패) 결과를 적용하지 않고 오류를 알린다.
#[test]
fn total_scoring_failure_changes_nothing() {
    let mut a = app(3);
    a.items[1].entry.label = Label::Pick;
    let before = labels(&a);
    a.apply_cull_verdicts((0..3).map(|i| (i, Verdict::Good, None)).collect(), Default::default(), 0, aesthetic_only(2));
    assert_eq!(labels(&a), before);
    assert!(a.toast.is_some());
}

/// 필터를 건 채 컬링이 끝나도 보던 사진을 그대로 보여 준다.
#[test]
fn current_photo_stays_after_cull_under_a_filter() {
    let mut a = app(5);
    for it in &mut a.items[..4] {
        it.entry.label = Label::Pick;
    }
    a.filter = Filter::Pick;
    a.index = 3;
    let before = a.current_real();
    let mut cfg = config::AiCullConfig::default();
    cfg.clear_all_checks();
    cfg.target = AiCullTarget::Label;
    let verdicts = (0..5).map(|i| (i, if i == 0 { Verdict::Bad } else { Verdict::Good }, None)).collect();
    a.apply_cull_verdicts(verdicts, Default::default(), 0, cfg);
    assert_eq!(a.current_real(), before);
}
