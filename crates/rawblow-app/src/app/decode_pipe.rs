//! 디코드 파이프라인 글루(분해 6/8): 워커 요청(프리뷰·썸네일·프리로드·프리페치 윈도우)·
//! 결과 드레인(GPU 업로드 상한)·백그라운드 메타 로더. app.rs에서 순수 이동 — 동작 변경 없음.

use super::*;

impl RawBlowApp {
    /// 현재 위치 주변의 **제한된 윈도우**만 백그라운드(최저 우선순위)로 디스크 캐시에 미리
    /// 디코딩한다(#perf). 폴더 전체(수천 장)를 한꺼번에 큐에 넣으면 느린 디스크가 포화돼
    /// 보이는 셀(prio)이 진행 중인 배경 읽기 뒤에서 굶어, 썸네일이 수십 초~수 분 지연됐다.
    /// 진행 방향(전방 편향) 일정 개수만 데우고, 윈도우는 이동에 따라 슬라이드한다. GPU 업로드
    /// 없이 디스크 저장만 하므로 VRAM·메인 스레드 부담은 없다. 이미 캐시/대기 중인 건 건너뛴다.
    pub(super) fn request_prefetch_window(&mut self) {
        const AHEAD: usize = 80; // 진행 방향으로 데울 개수
        const BEHIND: usize = 16; // 되돌아가기 대비 소량
        let f = self.filtered();
        if f.is_empty() {
            return;
        }
        let cur = self.index.min(f.len() - 1);
        let lo = cur.saturating_sub(BEHIND);
        let hi = (cur + AHEAD).min(f.len() - 1);
        for &real in &f[lo..=hi] {
            // 이미 GPU 캐시에 있거나, 곧 prio로 처리되거나, 이미 프리페치 대기면 건너뛴다.
            // 전경에서 실패한/죽은 파일은 백그라운드가 무한 재시도하지 않는다(#100).
            let display = &self.items[real].entry.display;
            if self.thumbs.contains(real)
                || self.pending_thumb.contains(&real)
                || self.failed_thumb.contains(&real)
                || self.decode_dead(real)
                || rawblow_core::heif::is_heic_path(display)
                || self.prefetched.contains(&real)
                || !self.pending_prefetch.insert(real)
            {
                continue;
            }
            let path = display.clone();
            self.worker.request_background(DecodeRequest {
                id: real,
                path,
                full_raw: false,
                max_edge: Some(THUMB_EDGE),
                thumb: true,
                prefetch: true,
                generation: self.generation,
            });
        }
    }

    /// 현재 항목의 메타(EXIF, show_af면 AF·orientation까지)를 백그라운드로 요청한다.
    /// UI 스레드에서 파일을 읽지 않는다 — NAS에서 프리픽스 read가 수백 ms 걸려도
    /// 사진 넘김이 멈추지 않게(표시 먼저, 오버레이는 도착하는 대로). 동시 1건만 띄워
    /// 빠른 연속 넘김 때 건너뛴 항목들이 큐로 쌓여 현재 항목을 막는 일을 차단한다.
    pub(super) fn request_meta(&mut self, ctx: &egui::Context) {
        if self.meta_inflight {
            return;
        }
        let Some(real) = self.current_real() else { return };
        let Some(it) = self.items.get(real) else { return };
        let need_exif = !it.exif_loaded;
        let need_af = self.show_af && !it.af_loaded;
        if !need_exif && !need_af {
            return;
        }
        self.meta_inflight = true;
        let tx = self.meta_tx.clone();
        let path = it.entry.display.clone();
        let generation = self.generation;
        std::thread::spawn(move || {
            // 파서가 패닉해도(손상 파일 등) 결과를 보내 inflight 고착을 막는다.
            let parsed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let exif = need_exif.then(|| read_exif(&path));
                // 표시 배율의 기준이 되는 원본 크기(#48). EXIF와 같은 시점에 한 번만 구한다 —
                // IFD + 블롭당 64KB head probe라 EXIF 읽기와 비슷한 비용이고, 여기서 얻어 두면
                // 텍스처가 프리뷰↔ORIG로 바뀌어도 기준이 흔들리지 않는다.
                let orig_long = need_exif.then(|| rawblow_core::decode::orig_long_edge(&path));
                let af = need_af.then(|| {
                    (
                        rawblow_core::af::parse_af(&path),
                        rawblow_core::meta::orientation(&path),
                    )
                });
                (exif, orig_long, af)
            }));
            let (exif, orig_long, af) = parsed.unwrap_or((
                need_exif.then_some(None),
                need_exif.then_some(None),
                need_af.then_some((None, 1)),
            ));
            let _ = tx.send(MetaResult { generation, real, exif, orig_long, af });
        });
        // 워커 스레드는 egui를 못 깨우므로 결과 수신을 짧은 리페인트로 폴링.
        ctx.request_repaint_after(Duration::from_millis(80));
    }

    /// 메타 로더 결과 반영. 폴더가 바뀐(generation 불일치) 결과는 버린다.
    pub(super) fn drain_meta(&mut self, ctx: &egui::Context) {
        while let Ok(res) = self.meta_rx.try_recv() {
            self.meta_inflight = false;
            if res.generation != self.generation {
                continue;
            }
            if let Some(it) = self.items.get_mut(res.real) {
                if let Some(exif) = res.exif {
                    it.exif = exif;
                    it.exif_loaded = true;
                }
                if let Some(orig_long) = res.orig_long {
                    it.orig_long = orig_long;
                }
                if let Some((af, orient)) = res.af {
                    it.af = af;
                    it.af_loaded = true;
                    it.orient = Some(orient);
                }
            }
        }
        if self.meta_inflight {
            ctx.request_repaint_after(Duration::from_millis(80));
        }
    }

    /// 현재 위치 기준 전방 편향 윈도우를 선디코딩 요청한다.
    /// 현재 장은 우선 레인, 이웃은 일반 레인. update가 깨어 있는 한(=keep-alive)
    /// 유휴 상태에서도 윈도우를 끝까지 채운다.
    pub(super) fn request_preload(&mut self) {
        let f = self.filtered();
        if f.is_empty() {
            return;
        }
        let cur = self.index.min(f.len() - 1);
        let real = f[cur];

        // 현재 장 썸네일(즉시 열화 표시용)은 항상.
        self.request_thumb(real, true);

        // 프리뷰는 단일/전체화면에서만 디코딩한다. 그리드에서는 썸네일만 보이므로 프리뷰가
        // 불필요한데, 키보드 ↓로 빠르게 이동하면 인덱스가 매 프레임 바뀌어 프리뷰 윈도우가
        // 격하게 churn(텍스처 대량 생성/파괴)되고, 그 와중에 wgpu가 "Texture destroyed"로
        // 크래시했다. 그리드 내비 중에는 프리뷰를 만들지 않아 churn을 없앤다(전환 시 로드).
        if self.view == ViewMode::Single || self.fullscreen {
            // ORIG(full_raw)면 원본 크기(GPU 한계 내 ORIG_EDGE)로, 아니면 빠른 프리뷰 크기로.
            let want_full = self.full_raw;
            let cur_edge = if self.full_raw { Some(ORIG_EDGE) } else { Some(PREVIEW_EDGE) };
            self.request_preview(real, cur_edge, want_full, true);
            // 전방 편향 윈도우 프리뷰(일반 레인). 윈도우 폭은 사용자 설정(cfg.preload)을 따른다
            // — 이전엔 상수(8)를 써서 설정값이 표시·저장만 되고 실제로 무시됐다(연결 누락 수정).
            let ahead = (self.cfg.preload.max(0) as usize).min(64);
            let behind = if ahead == 0 { 0 } else { (ahead / 3).max(1) };
            let lo = cur.saturating_sub(behind);
            let hi = (cur + ahead).min(f.len() - 1);
            for (fi, &real) in f.iter().enumerate().take(hi + 1).skip(lo) {
                if fi != cur {
                    self.request_preview(real, Some(PREVIEW_EDGE), false, false);
                }
            }
        }

        // 썸네일은 보이는 셀에 대해서만 주문형으로 디코딩한다(그리드·필름스트립이 직접
        // 가시 범위를 우선 요청). 폴더 전체를 미리 GPU 텍스처로 올리면 VRAM이 수GB로 폭증해
        // 업로드 도중 메인 스레드가 GPU에서 멈추는(행) 문제가 있어 사전 일괄 채우기는 폐지.
    }

    /// 프리뷰 디코딩 요청(캐시/진행/실패 가드 포함).
    pub(super) fn request_preview(&mut self, real: usize, max_edge: Option<u32>, full: bool, prio: bool) {
        if prio && !self.decode_dead(real) {
            // 현재 보고 있는 이미지: 일시적으로 실패 마킹됐어도 항상 재시도(디코딩은 사실상 100%).
            // 단, 누적 3회 실패(decode_dead)면 영구 손상으로 보고 재시도를 멈춘다(#64).
            self.failed_preview.remove(&real);
        }
        if self.failed_preview.contains(&real)
            || self.cache.contains_full(real, full)
            // ORIG를 요청했지만 원본이 없어 프리뷰로 받은 항목은 다시 요청하지 않는다(#109).
            || (full && self.orig_fallback.contains(&real) && self.cache.contains(real))
            || self.pending_preview.contains(&real)
        {
            return;
        }
        if let Some(it) = self.items.get(real) {
            self.pending_preview.insert(real);
            let req = DecodeRequest {
                id: real,
                path: it.entry.display.clone(),
                full_raw: full,
                max_edge,
                thumb: false,
                prefetch: false,
                generation: self.generation,
            };
            if prio {
                self.worker.request_preview(req);
            } else {
                self.worker.request_normal(req);
            }
        }
    }

    /// 썸네일 디코딩 요청(캐시/진행/실패 가드 포함). `prio`면 우선 레인.
    pub(super) fn request_thumb(&mut self, real: usize, prio: bool) {
        if self.thumbs.contains(real) {
            return; // 이미 캐시됨
        }
        if prio {
            // 누적 3회 실패(decode_dead)면 영구 손상으로 보고 재시도를 멈춘다(#64).
            if self.decode_dead(real) {
                return;
            }
            // 보이는 셀: 실패했어도 재시도하고, 일반 레인에 묶여 있어도 우선 레인으로
            // "한 번" 승격 요청한다(pending_thumb_prio로 중복/플러드 차단) → 절대 고착 안 됨.
            self.failed_thumb.remove(&real);
            if self.pending_thumb_prio.contains(&real) {
                return;
            }
        } else if self.failed_thumb.contains(&real) || self.pending_thumb.contains(&real) {
            return;
        }
        if let Some(it) = self.items.get(real) {
            self.pending_thumb.insert(real);
            let req = DecodeRequest {
                id: real,
                path: it.entry.display.clone(),
                full_raw: false,
                max_edge: Some(THUMB_EDGE),
                thumb: true,
                prefetch: false,
                generation: self.generation,
            };
            if prio {
                self.pending_thumb_prio.insert(real);
            }
            // 썸네일은 모두 Thumb 레인(최신 우선)으로 보낸다 — 현재 화면이 먼저 디코딩된다.
            self.worker.request_thumb(req);
        }
    }

    /// HEIC 디코드 실패 시 같은 항목의 RAW로 한 번 재시도(#97).
    fn retry_heic_as_raw(&mut self, real: usize, thumb: bool) -> bool {
        let Some(it) = self.items.get(real) else { return false };
        if !rawblow_core::heif::is_heic_path(&it.entry.display) {
            return false;
        }
        let Some(raw) = it
            .entry
            .members
            .iter()
            .find(|p| rawblow_core::model::kind_of(p) == Some(rawblow_core::model::Kind::Raw))
            .cloned()
        else {
            return false;
        };
        if thumb {
            self.pending_thumb.insert(real);
            self.worker.request_thumb(DecodeRequest {
                id: real,
                path: raw,
                full_raw: false,
                max_edge: Some(THUMB_EDGE),
                thumb: true,
                prefetch: false,
                generation: self.generation,
            });
        } else {
            self.pending_preview.insert(real);
            self.worker.request_preview(DecodeRequest {
                id: real,
                path: raw,
                full_raw: self.full_raw,
                max_edge: if self.full_raw { Some(ORIG_EDGE) } else { Some(PREVIEW_EDGE) },
                thumb: false,
                prefetch: false,
                generation: self.generation,
            });
        }
        true
    }

    /// 워커 결과를 텍스처로 업로드.
    pub(super) fn drain_results(&mut self, ctx: &egui::Context) {
        // 프레임당 GPU 업로드 수를 제한해 버스트로 메인 스레드가 멈추는 것을 방지.
        // 남은 결과는 다음 프레임으로 미루고 즉시 재페인트해 곧바로 이어 비운다.
        let mut uploads = 0usize;
        while uploads < THUMB_UPLOADS_PER_FRAME {
            let res = match self.worker.rx.try_recv() {
                Ok(res) => res,
                Err(_) => break,
            };
            // 큐 상한 초과로 버려진 요청: 해당 pending만 풀어 필요하면(아직 보이면) 재요청되게 한다.
            // **현재 세대일 때만** 푼다: 폴더 전환 직후 도착한 옛 세대 dropped가 새 폴더의 동일 id
            // pending(라이브)을 잘못 지워 중복 디코딩시키지 않게(프리페치·정상 결과 경로와 대칭).
            if res.dropped {
                if res.generation == self.generation {
                    if res.prefetch {
                        self.pending_prefetch.remove(&res.id);
                    } else if res.thumb {
                        self.pending_thumb.remove(&res.id);
                        self.pending_thumb_prio.remove(&res.id);
                    } else {
                        self.pending_preview.remove(&res.id);
                    }
                }
                continue;
            }
            // 프리페치 완료 통지: 디스크 캐시만 채웠으므로 GPU 업로드 없이 pending만 정리한다.
            // (업로드 상한 uploads를 소비하지 않아 보이는 셀 업로드를 막지 않는다.)
            if res.prefetch {
                if res.generation == self.generation {
                    self.pending_prefetch.remove(&res.id);
                    if res.image.is_ok() {
                        self.prefetched.insert(res.id);
                    } else {
                        self.failed_thumb.insert(res.id);
                        let n = self.decode_fails.entry(res.id).or_insert(0);
                        *n = n.saturating_add(1);
                    }
                }
                continue;
            }
            if res.thumb {
                self.pending_thumb.remove(&res.id);
                self.pending_thumb_prio.remove(&res.id);
            } else {
                self.pending_preview.remove(&res.id);
            }
            if res.generation != self.generation {
                continue; // 오래된 결과
            }
            if let Ok(img) = res.image {
                // 성공 디코드 → 누적 실패 카운터·실패 마킹 리셋(#75). 일시적(NAS 끊김 등) 실패가
                // 성공 사이에 쌓여 정상 파일이 영구 손상(decode_dead)으로 오판되지 않게, 임계는
                // "연속" 실패에 가깝게 유지한다(성공하면 0으로).
                self.decode_fails.remove(&res.id);
                self.failed_thumb.remove(&res.id);
                self.failed_preview.remove(&res.id);
                if res.thumb {
                    // 이미 캐시돼 있으면 중복 결과는 버린다(우선-승격으로 같은 썸네일이
                    // 두 번 디코딩될 수 있는데, 사용 중인 텍스처 핸들을 드롭하면 wgpu가
                    // 파괴된 텍스처를 참조해 크래시함 → 재삽입 금지).
                    if !self.thumbs.contains(res.id) {
                        let color = egui::ColorImage::from_rgba_unmultiplied(
                            [img.width as usize, img.height as usize],
                            &img.rgba,
                        );
                        let handle = ctx.load_texture(
                            format!("thumb{}", res.id),
                            color,
                            egui::TextureOptions::LINEAR,
                        );
                        self.thumbs.insert(res.id, handle, false);
                        uploads += 1;
                    }
                } else {
                    // 히스토그램은 표시 조정 전(#130)·LUT 전(#125)·모니터 변환 전(#122). 텍스처만 조정과 룩을 입힌다.
                    // 썸네일 분기는 위쪽.
                    self.upload_look_preview(
                        ctx,
                        res.id,
                        &img.rgba,
                        img.width,
                        img.height,
                        res.full_raw,
                        img.source_histo,
                    );
                    uploads += 1;
                    if res.full_raw {
                        self.orig_fallback.remove(&res.id); // 원본을 받았으면 폴백 표시 해제
                    }
                    // ORIG 요청이 프리뷰 폴백으로 온 경우(#109): 기록해 재요청을 막고, 토스트는 한 번만.
                    // 요청 자체가 ORIG였는지로 판단한다 — 이웃 프리로드(일반 프리뷰)는 해당 없음.
                    if res.requested_full && !res.full_raw && self.orig_fallback.insert(res.id)
                        && self.full_raw
                        && self.current_real() == Some(res.id)
                    {
                        self.toast_info(tr(self.lang, "원본 해상도를 못 구해 프리뷰로 표시합니다").into());
                    }
                }
            } else if res.thumb {
                let n = self.decode_fails.entry(res.id).or_insert(0);
                *n = n.saturating_add(1);
                if *n == 1 && self.retry_heic_as_raw(res.id, true) {
                    continue;
                }
                self.failed_thumb.insert(res.id);
            } else {
                let n = self.decode_fails.entry(res.id).or_insert(0);
                *n = n.saturating_add(1);
                if *n == 1 && self.retry_heic_as_raw(res.id, false) {
                    continue;
                }
                self.failed_preview.insert(res.id);
            }
        }
        // 업로드 상한에 걸려 남은 결과가 있으면 곧바로 다음 프레임에서 이어 비운다.
        if !self.worker.rx.is_empty() {
            ctx.request_repaint();
        }
    }

    /// 프리뷰 RGBA를 보관하고, 지금 표시 조정(#130)과 룩으로 만든 텍스처만 올린다(#125).
    /// 히스토그램은 디코더가 준 모니터 변환 전 값(#122)을 쓰고, 없으면 `rgba` 원본으로 계산한다.
    /// 워커에 다시 요청하지 않는다.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn upload_look_preview(
        &mut self,
        ctx: &egui::Context,
        id: usize,
        rgba: &[u8],
        width: u32,
        height: u32,
        full: bool,
        source_histo: Option<[[u32; 64]; 3]>,
    ) {
        let histo = match source_histo {
            Some(bins) => histo_from_bins(bins),
            None => compute_histo(rgba),
        };
        self.histo.insert(id, histo);
        self.look_src.insert(
            id,
            LookSrc {
                rgba: rgba.to_vec(),
                width: width as usize,
                height: height as usize,
                full,
                graded: self.look_gen,
            },
        );
        self.reupload_look(ctx, id);
    }

    pub(super) fn set_look_name(&mut self, name: &str, ctx: &egui::Context) {
        self.cfg.look.name = name.to_string();
        self.persist_cfg();
        self.look_changed(ctx);
    }

    /// `cfg.look`을 바꾼 뒤 부른다: 캐시를 버리고 화면 텍스처를 새 룩으로 다시 칠한다.
    /// (설정 기본값 복원처럼 set_look_name을 거치지 않고 룩을 바꾸는 곳도 쓴다.)
    pub(super) fn look_changed(&mut self, ctx: &egui::Context) {
        self.look_cache = None;
        self.look_gen = self.look_gen.wrapping_add(1);
        self.regrade_looks(ctx, 4);
    }

    /// 조정 슬라이더가 바뀐 뒤(#130). 값을 범위에 맞추고 설정에만 남긴 다음, 보관 중인 버퍼로 텍스처를 다시 만든다.
    /// 룩 캐시는 그대로 둔다(LUT 파일을 다시 읽지 않는다).
    pub(super) fn note_adjust_changed(&mut self, ctx: &egui::Context, dragging: bool) {
        self.cfg.adjust = self.cfg.adjust.clamped();
        self.look_gen = self.look_gen.wrapping_add(1);
        self.adjust_drag_pending = dragging;
        if !dragging {
            self.persist_cfg();
        }
        self.regrade_looks(ctx, 4);
    }

    pub(super) fn finish_adjust_drag(&mut self, ctx: &egui::Context) {
        self.adjust_drag_pending = false;
        self.persist_cfg();
        self.regrade_looks(ctx, 4);
    }

    /// `.cube` 경로를 룩으로 둔다. 읽거나 파싱하지 못하면 이전 룩을 그대로 두고 토스트를 띄운다.
    /// 그 경로는 저장하지 않는다.
    pub(super) fn set_cube_path(&mut self, path: &std::path::Path, ctx: &egui::Context) -> bool {
        let pref = rawblow_core::lut::LookPref {
            name: "file".into(),
            cube_path: path.display().to_string(),
        };
        let Some(lut) = resolve_look(&pref) else {
            self.toast_error(tr(self.lang, "LUT를 읽지 못했습니다").into());
            return false;
        };
        self.look_cache = Some((look_key(&pref), Some(lut)));
        self.cfg.look = pref;
        self.persist_cfg();
        self.look_gen = self.look_gen.wrapping_add(1);
        self.regrade_looks(ctx, 4);
        true
    }

    /// 저장된 `.cube`를 읽지 못하면 한 번 알리고 룩을 없음으로 되돌려 저장한다.
    /// 되돌린 뒤에는 `name`이 비어 다시 울리지 않는다.
    fn drop_unreadable_cube(&mut self, ctx: &egui::Context) {
        if self.cfg.look.name != "file" || self.cached_lut().is_some() {
            return;
        }
        self.cfg.look = rawblow_core::lut::LookPref::default();
        self.look_cache = None;
        self.persist_cfg();
        self.look_gen = self.look_gen.wrapping_add(1);
        self.regrade_looks(ctx, 4);
        self.toast_error(tr(self.lang, "LUT를 읽지 못했습니다").into());
    }

    pub(super) fn poll_look_compare(&mut self, ctx: &egui::Context) {
        self.drop_unreadable_cube(ctx);
        // 키는 저장된 단축키(#123, 기본 `\`). 수식키까지 같아야 한다 — ⇧\ 같은 다른 동작과 겹치지 않게.
        let keys = self.cfg.shortcuts.chords(ShortcutAction::LookCompare);
        let held = !self.has_modal()
            && !text_input_focused(ctx)
            && ctx.input(|i| {
                !has_unsupported_macos_ctrl(i.modifiers) && keys.iter().any(|c| {
                    egui_key(&c.key).is_some_and(|k| i.key_down(k))
                        && i.modifiers.command == c.command
                        && i.modifiers.shift == c.shift
                        && i.modifiers.alt == c.alt
                })
            });
        if held != self.look_compare {
            self.look_compare = held;
            self.look_gen = self.look_gen.wrapping_add(1);
            self.regrade_looks(ctx, 4);
        } else if self.look_src.values().any(|s| s.graded != self.look_gen) {
            self.regrade_looks(ctx, 2);
        }
    }

    fn cached_lut(&mut self) -> Option<&rawblow_core::lut::Lut3d> {
        let key = look_key(&self.cfg.look);
        let fresh = matches!(self.look_cache.as_ref(), Some((k, _)) if k == &key);
        if !fresh {
            let lut = resolve_look(&self.cfg.look);
            self.look_cache = Some((key, lut));
        }
        self.look_cache.as_ref().and_then(|(_, lut)| lut.as_ref())
    }

    fn regrade_looks(&mut self, ctx: &egui::Context, budget: usize) {
        let cur = self.current_real();
        if self.adjust_drag_pending {
            if let Some(id) = cur.filter(|id| self.look_src.get(id).is_some_and(|s| s.graded != self.look_gen)) {
                self.reupload_look(ctx, id);
            }
            return;
        }
        let mut stale: Vec<usize> = self
            .look_src
            .iter()
            .filter(|(_, s)| s.graded != self.look_gen)
            .map(|(id, _)| *id)
            .collect();
        stale.sort_by_key(|id| match cur {
            Some(c) if *id == c => 0,
            _ => 1,
        });
        for id in stale.into_iter().take(budget) {
            self.reupload_look(ctx, id);
        }
    }

    /// 텍스처 = 디코드 버퍼 → 표시 조정(#130) → 룩(#125). `\`를 누르는 동안은 둘 다 끈다.
    /// 노출·색온도는 입력 보정이라 룩 앞에 둔다(룩은 보정된 사진을 받는다).
    fn reupload_look(&mut self, ctx: &egui::Context, id: usize) {
        let Some(src) = self.look_src.get(&id) else { return };
        let compare = self.look_compare;
        let rgba = rawblow_core::adjust::display_rgba(&src.rgba, self.cfg.adjust, compare);
        let w = src.width;
        let h = src.height;
        let full = src.full;
        let pixels = match self.cached_lut() {
            Some(lut) if !compare => rawblow_core::lut::display_rgba(&rgba, Some(lut), false),
            _ => rgba,
        };
        let color = egui::ColorImage::from_rgba_unmultiplied([w, h], &pixels);
        let handle = ctx.load_texture(format!("tex{id}"), color, egui::TextureOptions::LINEAR);
        self.cache.insert(id, handle, full);
        if let Some(s) = self.look_src.get_mut(&id) {
            s.graded = self.look_gen;
        }
        self.prune_look_src();
    }

    fn prune_look_src(&mut self) {
        let live: std::collections::HashSet<usize> = self.cache.ids().into_iter().collect();
        self.look_src.retain(|id, _| live.contains(id));
    }
}

fn look_key(pref: &rawblow_core::lut::LookPref) -> String {
    format!("{}\n{}", pref.name, pref.cube_path)
}

fn resolve_look(pref: &rawblow_core::lut::LookPref) -> Option<rawblow_core::lut::Lut3d> {
    if pref.name.is_empty() {
        None
    } else if let Some(lut) = rawblow_core::lut::builtin(&pref.name) {
        Some(lut)
    } else if pref.name == "file" {
        std::fs::read_to_string(&pref.cube_path)
            .ok()
            .and_then(|text| rawblow_core::lut::parse_cube(&text).ok())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx_run(mut f: impl FnMut(&mut RawBlowApp, &egui::Context)) {
        RawBlowApp::settings_qa_begin();
        let mut app = RawBlowApp::for_settings_qa();
        let ctx = egui::Context::default();
        let _ = ctx.run(egui::RawInput::default(), |ctx| f(&mut app, ctx));
    }

    #[test]
    fn look_change_keeps_source_histogram_and_does_not_queue_decode() {
        let rgba = [128u8, 128, 128, 255];
        ctx_run(|app, ctx| {
            app.pending_preview.insert(7);
            app.upload_look_preview(ctx, 3, &rgba, 1, 1, false, None);
            assert_eq!(app.histo.get(&3).map(|h| h.bins[0][32]), Some(1));
            let pending = app.pending_preview.clone();
            app.set_look_name("Rawblow-Warm", ctx);
            assert_eq!(app.pending_preview, pending);
            assert!(!app.pending_preview.contains(&3));
            assert_eq!(app.look_src.get(&3).map(|s| s.rgba.as_slice()), Some(rgba.as_slice()));
            assert_eq!(app.cfg.look.name, "Rawblow-Warm");
            assert!(RawBlowApp::settings_qa_persist_count() > 0);
            // 히스토그램은 룩을 입힌 뒤에도 원본 128이다.
            assert_eq!(app.histo.get(&3).map(|h| h.bins[0][32]), Some(1));
        });
    }

    #[test]
    fn bad_cube_does_not_become_a_look_and_good_cube_does() {
        let dir = std::env::temp_dir().join(format!("rb_lut_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let bad = dir.join("bad.cube");
        let good = dir.join("good.cube");
        std::fs::write(&bad, "LUT_1D_SIZE 2\n0 0 0\n").unwrap();
        std::fs::write(&good, "LUT_3D_SIZE 2\n1 0 0\n1 0 0\n1 0 0\n1 0 0\n1 0 0\n1 0 0\n1 0 0\n1 0 0\n").unwrap();
        ctx_run(|app, ctx| {
            assert!(!app.set_cube_path(&bad, ctx));
            assert!(app.toast.as_ref().is_some());
            assert_eq!(app.cfg.look.name, "");
            assert!(app.set_cube_path(&good, ctx));
            assert_eq!(app.cfg.look.name, "file");
            assert!(app.cached_lut().is_some());
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bad_cube_keeps_previous_look_and_is_not_saved() {
        let dir = std::env::temp_dir().join(format!("rb_lut_keep_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let bad = dir.join("bad.cube");
        let good = dir.join("good.cube");
        std::fs::write(&bad, "LUT_1D_SIZE 2\n0 0 0\n").unwrap();
        std::fs::write(&good, "LUT_3D_SIZE 2\n1 0 0\n1 0 0\n1 0 0\n1 0 0\n1 0 0\n1 0 0\n1 0 0\n1 0 0\n").unwrap();
        ctx_run(|app, ctx| {
            // 빌트인 룩에서 실패하면 빌트인이 남는다.
            app.set_look_name("Rawblow-Warm", ctx);
            let persisted = RawBlowApp::settings_qa_persist_count();
            assert!(!app.set_cube_path(&bad, ctx));
            assert_eq!(app.cfg.look.name, "Rawblow-Warm");
            assert!(app.cfg.look.cube_path.is_empty());
            assert_eq!(RawBlowApp::settings_qa_persist_count(), persisted);
            assert!(app.cached_lut().is_some());
            // 읽은 파일 룩에서 실패하면 그 파일이 남는다.
            assert!(app.set_cube_path(&good, ctx));
            let prev = app.cfg.look.clone();
            assert!(!app.set_cube_path(&dir.join("missing.cube"), ctx));
            assert_eq!(app.cfg.look, prev);
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unreadable_saved_cube_resets_to_none_once() {
        let missing = std::env::temp_dir().join(format!("rb_lut_gone_{}.cube", std::process::id()));
        let _ = std::fs::remove_file(&missing);
        ctx_run(|app, ctx| {
            app.cfg.look = rawblow_core::lut::LookPref {
                name: "file".into(),
                cube_path: missing.display().to_string(),
            };
            let persisted = RawBlowApp::settings_qa_persist_count();
            app.poll_look_compare(ctx);
            assert_eq!(app.cfg.look, rawblow_core::lut::LookPref::default());
            assert!(app.toast.as_ref().is_some());
            assert_eq!(RawBlowApp::settings_qa_persist_count(), persisted + 1);
            // 다음 프레임에는 다시 울리지 않는다.
            app.toast = None;
            app.poll_look_compare(ctx);
            assert!(app.toast.is_none());
            assert_eq!(RawBlowApp::settings_qa_persist_count(), persisted + 1);
        });
    }

    #[test]
    fn preview_histogram_uses_source_and_slider_does_not_queue_decode() {
        let rgba = [128u8, 128, 128, 255];
        ctx_run(|app, ctx| {
            app.cfg.adjust.exposure = 1.0;
            app.pending_preview.insert(7);
            app.upload_look_preview(ctx, 3, &rgba, 1, 1, false, None);
            assert_eq!(app.histo.get(&3).map(|h| h.bins[0][32]), Some(1), "히스토그램은 조정 전 128");
            assert_eq!(app.histo.get(&3).map(|h| h.bins[0][63]), Some(0), "255로 올린 뒤의 통이 아니어야 한다");
            assert!(app.pending_preview.contains(&7));
            assert!(!app.pending_preview.contains(&3), "프리뷰 업로드가 디코드를 다시 걸면 안 된다");
            assert_eq!(app.look_src.get(&3).map(|s| s.rgba.as_slice()), Some(rgba.as_slice()));
            let pending = app.pending_preview.clone();
            let thumb_pending = app.pending_thumb.clone();
            app.cfg.adjust.exposure = 0.0;
            app.note_adjust_changed(ctx, false);
            assert_eq!(app.pending_preview, pending);
            assert_eq!(app.pending_thumb, thumb_pending);
            assert_eq!(app.look_src.get(&3).map(|s| s.rgba.as_slice()), Some(rgba.as_slice()));
            assert!(app.cfg.adjust.is_neutral());
            assert!(RawBlowApp::settings_qa_persist_count() > 0, "마지막 조정은 앱 설정에 남긴다");
        });
    }

    #[test]
    fn note_adjust_clamps_to_the_slider_range() {
        ctx_run(|app, ctx| {
            app.cfg.adjust.exposure = 9.0;
            app.cfg.adjust.temp_k = -9000.0;
            app.cfg.adjust.grain = -1.0;
            app.note_adjust_changed(ctx, false);
            assert_eq!(app.cfg.adjust.exposure, 2.0);
            assert_eq!(app.cfg.adjust.temp_k, -2500.0);
            assert_eq!(app.cfg.adjust.grain, 0.0);
        });
    }

    /// 텍스처는 표시 조정(#130) 다음 룩(#125)이고, `\`를 누르는 동안은 둘 다 꺼진다.
    #[test]
    fn texture_is_adjust_then_look_and_backslash_turns_both_off() {
        let dir = std::env::temp_dir().join(format!("rb_adjust_look_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let red = dir.join("red.cube");
        // 어떤 입력이든 (1, 0, 0)으로 보내는 LUT.
        std::fs::write(&red, "LUT_3D_SIZE 2\n1 0 0\n1 0 0\n1 0 0\n1 0 0\n1 0 0\n1 0 0\n1 0 0\n1 0 0\n").unwrap();
        RawBlowApp::settings_qa_begin();
        let mut app = RawBlowApp::for_settings_qa();
        app.show_settings = false;
        let ctx = egui::Context::default();
        let rgba = [128u8, 128, 128, 255];
        let pixel = |out: &egui::FullOutput| -> Option<[u8; 3]> {
            out.textures_delta.set.iter().rev().find_map(|(_, d)| match &d.image {
                egui::ImageData::Color(img) => img.pixels.first().map(|c| [c.r(), c.g(), c.b()]),
                _ => None,
            })
        };
        let out = ctx.run(egui::RawInput::default(), |ctx| {
            assert!(app.set_cube_path(&red, ctx));
            app.cfg.adjust.exposure = -1.0;
            app.upload_look_preview(ctx, 3, &rgba, 1, 1, false, None);
        });
        // 조정을 룩 뒤에 두면 빨강의 절반(128, 0, 0)이 된다.
        assert_eq!(pixel(&out), Some([255, 0, 0]), "조정 다음 룩");
        let held = egui::RawInput {
            events: vec![egui::Event::Key {
                key: egui::Key::Backslash,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        };
        let out = ctx.run(held, |ctx| app.poll_look_compare(ctx));
        assert!(app.look_compare);
        assert_eq!(pixel(&out), Some([128, 128, 128]), "누르는 동안 조정과 룩을 둘 다 끈다");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
