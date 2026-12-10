//! Окно просмотра клипа и редактор диапазона для обрезки.
//!
//! Всё тяжёлое — вне потока окна: открытие плеера (первый кадр может
//! ждать инициализации аппаратного декодера), поиск ключевого кадра и
//! экспорт идут в своих потоках и возвращаются через каналы.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::time::Duration;

use eframe::egui;
use gstreamer as gst;

use crate::encoders::EncoderSpec;
use crate::player::{Event, Player};
use crate::trim::{
    self, AudioMix, ExportBudget, Progress, SizePreset, TrimMode, TrimOutcome, TrimRequest,
};

/// Что окно просмотра просит у приложения.
pub enum ViewAction {
    None,
    Close,
    /// Фрагмент сохранён — обновить библиотеку.
    Exported(TrimOutcome),
    /// Сообщение для строки состояния.
    Notice(String, bool),
}

enum State {
    Loading(Receiver<anyhow::Result<Player>>),
    Ready(Box<Player>),
    Failed(String),
}

/// Идущий экспорт.
struct Export {
    progress: Arc<Progress>,
    rx: Receiver<anyhow::Result<TrimOutcome>>,
    /// Длительность диапазона, с — для полосы прогресса.
    total: f64,
}

/// Какой маркер таймлайна сейчас тянет пользователь.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TimelineDrag {
    Playhead,
    Start,
    End,
}

/// Горячее действие встроенного плеера.
#[derive(Debug, Clone, Copy, PartialEq)]
enum PlayerHotkey {
    TogglePlay,
    SeekDelta(f64),
    SetStart,
    SetEnd,
    Close,
}

pub struct PlayerView {
    pub path: PathBuf,
    _clip_guard: crate::saver::ClipGuard,
    state: State,
    texture: Option<egui::TextureHandle>,
    volume: f64,
    /// Длительность клипа, с.
    duration: f64,
    /// Позиция, которую тянут по таймлайну, — пока не отпустили.
    scrub: Option<f64>,
    /// Активное перетаскивание на таймлайне.
    drag: Option<TimelineDrag>,
    start: f64,
    end: f64,
    mode: TrimMode,
    /// Пресет ограничения размера файла при экспорте (Discord 10 МБ / 25 МБ).
    size_preset: SizePreset,
    /// Фактическое начало быстрой обрезки (ключевой кадр) для `start`.
    key_start: Option<(f64, f64)>,
    key_rx: Option<Receiver<(f64, Option<f64>)>>,
    /// Сводить две звуковые дорожки в одну при экспорте (Discord/Telegram/браузеры).
    mix_audio: bool,
    /// Громкость дорожки 1 (системный звук) при сведении.
    mix_track1_volume: f64,
    /// Громкость дорожки 2 (микрофон) при сведении.
    mix_track2_volume: f64,
    export: Option<Export>,
}

impl PlayerView {
    /// Начинает открывать клип в фоне.
    pub fn open(path: &Path, ctx: &egui::Context) -> Self {
        let clip_guard = crate::saver::protect_clip(path);
        let (tx, rx) = mpsc::channel();
        let p = path.to_path_buf();
        let repaint = ctx.clone();
        let wake = ctx.clone();
        let spawned = std::thread::Builder::new()
            .name("player-open".into())
            .spawn(move || {
                let r = Player::open(&p, move || repaint.request_repaint());
                let _ = tx.send(r);
                wake.request_repaint();
            });
        let state = match spawned {
            Ok(_) => State::Loading(rx),
            Err(e) => State::Failed(format!("не удалось запустить поток: {e}")),
        };
        Self {
            path: path.to_path_buf(),
            _clip_guard: clip_guard,
            state,
            texture: None,
            volume: 1.0,
            duration: 0.0,
            scrub: None,
            drag: None,
            start: 0.0,
            end: 0.0,
            mode: TrimMode::Fast,
            size_preset: SizePreset::Original,
            key_start: None,
            key_rx: None,
            mix_audio: false,
            mix_track1_volume: 1.0,
            mix_track2_volume: 1.0,
            export: None,
        }
    }

    pub fn is_exporting(&self) -> bool {
        self.export.is_some()
    }

    /// Рисует окно. `bitrate`, `audio_bitrate` и `encoder` — для точной обрезки.
    /// `view_height` — высота видимой области панели: прокрутка внутри неё
    /// делает доступную высоту бесконечной, а видео должно оставить место
    /// управлению на экране.
    pub fn ui(
        &mut self,
        ui: &mut egui::Ui,
        view_height: f32,
        bitrate: u32,
        audio_bitrate: u32,
        encoder: Option<EncoderSpec>,
    ) -> ViewAction {
        let mut action = ViewAction::None;
        self.advance_loading();
        if let Some(a) = self.poll_export() {
            action = a;
        }
        self.poll_keyframe();

        let hotkey = poll_player_hotkey(ui.ctx(), self.is_exporting());
        if matches!(hotkey, Some(PlayerHotkey::Close)) {
            return ViewAction::Close;
        }

        ui.horizontal(|ui| {
            let close = ui.add_enabled(!self.is_exporting(), egui::Button::new("К библиотеке"));
            if close.clicked() {
                action = ViewAction::Close;
            }
            ui.add(
                egui::Label::new(egui::RichText::new(file_name(&self.path)).strong()).truncate(),
            );
        });
        ui.add_space(8.0);

        let player = match &mut self.state {
            State::Loading(_) => {
                ui.spinner();
                ui.label("Открываю клип…");
                return action;
            }
            State::Failed(e) => {
                ui.colored_label(
                    egui::Color32::from_rgb(255, 151, 155),
                    format!("Не открылся: {e}"),
                );
                return action;
            }
            State::Ready(p) => p,
        };

        for ev in player.poll() {
            if let Event::Error(e) = ev {
                // Например, файл удалили во время просмотра.
                action = ViewAction::Notice(format!("воспроизведение остановлено: {e}"), true);
            }
        }
        if let Some(frame) = player.take_frame() {
            let image =
                egui::ColorImage::from_rgba_unmultiplied([frame.width, frame.height], &frame.rgba);
            match &mut self.texture {
                Some(t) => t.set(image, egui::TextureOptions::LINEAR),
                None => {
                    self.texture = Some(ui.ctx().load_texture(
                        "player-frame",
                        image,
                        egui::TextureOptions::LINEAR,
                    ))
                }
            }
        }
        if let Some(d) = player.duration() {
            self.duration = secs(d);
            if self.end <= 0.0 {
                self.end = self.duration;
            }
        }

        let mut pos = player.position().map(secs).unwrap_or(0.0);
        let mut start_changed = false;
        let busy = self.export.is_some();

        // Горячие клавиши плеера (когда фокус не в текстовом поле).
        if let Some(hk) = hotkey {
            match hk {
                PlayerHotkey::TogglePlay => {
                    if player.is_playing() {
                        player.pause();
                    } else {
                        player.play();
                    }
                }
                PlayerHotkey::SeekDelta(delta) => {
                    let target = (pos + delta).clamp(0.0, self.duration.max(0.0));
                    player.seek(clock(target), true);
                    pos = target;
                }
                PlayerHotkey::SetStart if !busy => {
                    self.start = pos.clamp(0.0, self.duration.max(0.0));
                    if self.end < self.start {
                        self.end = self.start;
                    }
                    start_changed = true;
                }
                PlayerHotkey::SetEnd if !busy => {
                    self.end = pos.clamp(0.0, self.duration.max(0.0));
                    if self.start > self.end {
                        self.start = self.end;
                        start_changed = true;
                    }
                }
                PlayerHotkey::SetStart | PlayerHotkey::SetEnd | PlayerHotkey::Close => {}
            }
        }

        // Видео — по ширине, но не выше половины окна.
        if let Some(t) = &self.texture {
            let size = t.size_vec2();
            let max = egui::vec2(ui.available_width(), video_height(view_height));
            let scale = (max.x / size.x).min(max.y / size.y);
            ui.vertical_centered(|ui| {
                ui.image((t.id(), size * scale));
            });
        }
        ui.add_space(6.0);

        ui.horizontal_wrapped(|ui| {
            let label = if player.is_playing() {
                "Пауза"
            } else {
                "Играть"
            };
            if ui.button(label).clicked() {
                if player.is_playing() {
                    player.pause();
                } else {
                    player.play();
                }
            }
            ui.label(format!("{} / {}", fmt_time(pos), fmt_time(self.duration)));
            ui.separator();
            ui.label("Громкость");
            ui.spacing_mut().slider_width = 110.0;
            let slider = ui.add(egui::Slider::new(&mut self.volume, 0.0..=1.5).show_value(false));
            if slider.changed() {
                player.set_volume(self.volume);
            }
            let tracks = player.audio_tracks();
            if tracks > 1 {
                ui.separator();
                ui.label("Дорожка");
                let mut sel = player.selected_audio();
                egui::ComboBox::from_id_salt("player_track")
                    .selected_text(track_label(sel, tracks))
                    .show_ui(ui, |ui| {
                        for i in 0..tracks {
                            ui.selectable_value(&mut sel, i, track_label(i, tracks));
                        }
                    });
                if sel != player.selected_audio() {
                    player.set_audio(sel);
                }
            }
        });

        let audio_tracks = player.audio_tracks();
        let source_size = player.info.video().and_then(|v| v.width.zip(v.height));
        if audio_tracks == 2 {
            ui.label(
                egui::RichText::new(
                    "В раздельном режиме replay-rs дорожка 1 — системный звук, 2 — микрофон.",
                )
                .small()
                .weak(),
            );
        }

        // Фактическое начало для отображения метки ключевого кадра на таймлайне.
        let actual_start = match self.mode {
            TrimMode::Fast => self
                .key_start
                .filter(|(req, _)| (*req - self.start).abs() < 1e-6)
                .map(|(_, k)| k),
            TrimMode::Precise => Some(self.start),
        };

        // Единый визуальный таймлайн: позиция + диапазон [start, end] + метка keyframe.
        let tl = draw_timeline(
            ui,
            TimelineState {
                duration: self.duration.max(0.01),
                pos: self.scrub.unwrap_or(pos),
                start: self.start,
                end: self.end,
                actual_start: if self.mode == TrimMode::Fast {
                    actual_start
                } else {
                    None
                },
                can_edit_trim: !busy,
            },
            &mut self.drag,
        );
        if let Some(new_start) = tl.start {
            self.start = new_start;
            start_changed = true;
        }
        if let Some(new_end) = tl.end {
            self.end = new_end;
        }
        if let Some((seek_pos, accurate)) = tl.seek {
            if accurate {
                player.seek(clock(seek_pos), true);
                self.scrub = None;
            } else {
                self.scrub = Some(seek_pos);
                player.seek(clock(seek_pos), false);
            }
        }
        if self.end < self.start {
            self.end = self.start;
        }

        ui.add_space(6.0);
        ui.separator();
        if let Some(a) = self.trim_editor(
            ui,
            pos,
            audio_tracks,
            source_size,
            start_changed,
            bitrate,
            audio_bitrate,
            encoder,
        ) {
            action = a;
        }
        if self.export.is_some() || self.key_rx.is_some() {
            ui.ctx().request_repaint_after(Duration::from_millis(100));
        } else if matches!(&self.state, State::Ready(p) if p.is_playing()) {
            // Позиция и playhead движутся и между кадрами.
            ui.ctx().request_repaint_after(Duration::from_millis(250));
        }
        action
    }

    #[allow(clippy::too_many_arguments)]
    fn trim_editor(
        &mut self,
        ui: &mut egui::Ui,
        pos: f64,
        audio_tracks: i32,
        source_size: Option<(u32, u32)>,
        mut start_changed: bool,
        bitrate: u32,
        audio_bitrate: u32,
        encoder: Option<EncoderSpec>,
    ) -> Option<ViewAction> {
        if !matches!(self.state, State::Ready(_)) {
            return None;
        }
        let dur = self.duration.max(0.01);
        let busy = self.export.is_some();

        ui.add_enabled_ui(!busy, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new("Обрезка").strong());
                ui.separator();
                ui.label(format!("Начало: {}", fmt_time(self.start)));
                if ui
                    .small_button("= позиция")
                    .on_hover_text("Установить начало на текущую позицию (I)")
                    .clicked() {
                    self.start = pos.clamp(0.0, dur);
                    if self.end < self.start {
                        self.end = self.start;
                    }
                    start_changed = true;
                }
                ui.separator();
                ui.label(format!("Конец: {}", fmt_time(self.end)));
                if ui
                    .small_button("= позиция")
                    .on_hover_text("Установить конец на текущую позицию (O)")
                    .clicked() {
                    self.end = pos.clamp(0.0, dur);
                    if self.start > self.end {
                        self.start = self.end;
                        start_changed = true;
                    }
                }
            });

            let prev_preset = self.size_preset;
            ui.horizontal_wrapped(|ui| {
                let fast_allowed = self.size_preset == SizePreset::Original;
                ui.add_enabled_ui(fast_allowed, |ui| {
                    ui.radio_value(&mut self.mode, TrimMode::Fast, "Быстро")
                        .on_hover_text(
                            "Без перекодирования видео: мгновенно и без потери качества, \
                             но начало сдвигается к ключевому кадру",
                        )
                        .on_disabled_hover_text(
                            "Пресеты ограничения размера всегда перекодируют видео (точный режим)",
                        );
                });
                ui.radio_value(&mut self.mode, TrimMode::Precise, "Точно")
                    .on_hover_text(
                        "С перекодированием видео и звука: начало точно в кадр, \
                         дольше и с небольшой потерей качества",
                    );
                ui.separator();
                ui.label("Размер");
                egui::ComboBox::from_id_salt("trim_size_preset")
                    .selected_text(self.size_preset.label())
                    .show_ui(ui, |ui| {
                        for p in SizePreset::ALL {
                            ui.selectable_value(&mut self.size_preset, p, p.label());
                        }
                    });
            });
            if self.size_preset != prev_preset && self.size_preset != SizePreset::Original {
                self.mode = TrimMode::Precise;
                if audio_tracks >= 2 {
                    self.mix_audio = true;
                }
            }
            if self.size_preset != SizePreset::Original {
                self.mode = TrimMode::Precise;
            }

            if audio_tracks == 2 {
                ui.checkbox(&mut self.mix_audio, "Свести дорожки в одну при экспорте")
                    .on_hover_text(
                        "Объединяет системный звук и микрофон в одну дорожку; \
                         в быстром режиме видео остаётся без перекодирования",
                    );
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(
                            "Нужно для Discord, Telegram и браузеров — они играют только первую дорожку.",
                        )
                        .small()
                        .weak(),
                    )
                    .wrap(),
                );
                if self.mix_audio {
                    ui.spacing_mut().slider_width = 130.0;
                    ui.horizontal_wrapped(|ui| {
                        ui.label("Системный");
                        ui.add(
                            egui::Slider::new(&mut self.mix_track1_volume, 0.0..=2.0)
                                .fixed_decimals(2),
                        );
                        ui.separator();
                        ui.label("Микрофон");
                        ui.add(
                            egui::Slider::new(&mut self.mix_track2_volume, 0.0..=2.0)
                                .fixed_decimals(2),
                        );
                    });
                }
            }
        });

        if start_changed {
            self.key_start = None;
        }
        if self.mode == TrimMode::Fast && self.key_start.is_none() && self.key_rx.is_none() {
            self.request_keyframe();
        }

        let selected = (self.end - self.start).max(0.0);
        let actual_start = match self.mode {
            TrimMode::Fast => self
                .key_start
                .filter(|(req, _)| (*req - self.start).abs() < 1e-6)
                .map(|(_, k)| k),
            TrimMode::Precise => Some(self.start),
        };
        let text = match actual_start {
            Some(k) if (k - self.start).abs() > 0.001 => format!(
                "Выбрано {:.1} с. Фактически: {} – {} ({:.1} с) — начало сдвинуто к ключевому кадру",
                selected,
                fmt_time(k),
                fmt_time(self.end),
                self.end - k
            ),
            Some(_) => format!(
                "Выбрано {selected:.1} с: {} – {}",
                fmt_time(self.start),
                fmt_time(self.end)
            ),
            None => format!("Выбрано {selected:.1} с, ищу ключевой кадр…"),
        };
        ui.add(egui::Label::new(egui::RichText::new(text).small()).wrap());

        if self.size_preset != SizePreset::Original && selected > 0.05 {
            let out_audio_tracks = if audio_tracks >= 2 && self.mix_audio {
                1
            } else {
                audio_tracks.max(0) as usize
            };
            let budget = trim::plan_size_budget(
                self.size_preset,
                selected,
                source_size.map(|(_, h)| h),
                out_audio_tracks,
                bitrate,
            );
            let summary = format_budget_summary(budget, source_size, out_audio_tracks);
            ui.add(egui::Label::new(egui::RichText::new(summary).small().weak()).wrap());
            if budget.quality_warning {
                let warn = if budget.exceeds_limit {
                    "Фрагмент слишком длинный для выбранного лимита — файл может превысить лимит, качество будет сильно снижено."
                } else {
                    "Фрагмент длинный для выбранного лимита — качество и разрешение будут заметно снижены."
                };
                ui.add(
                    egui::Label::new(egui::RichText::new(warn).small().color(TL_WARNING)).wrap(),
                );
            }
        }

        let mut action = None;
        let mut preview = None;
        ui.horizontal_wrapped(|ui| {
            let preview_btn = ui
                .add_enabled(selected > 0.05 && !busy, egui::Button::new("Предпросмотр"))
                .on_hover_text("Проиграть выбранный фрагмент");
            if preview_btn.clicked() {
                preview = Some((actual_start.unwrap_or(self.start), self.end));
            }
            if busy {
                if ui.button("Отменить сохранение").clicked() {
                    if let Some(e) = &self.export {
                        e.progress
                            .cancel
                            .store(true, std::sync::atomic::Ordering::Release);
                    }
                }
            } else {
                let save_btn = ui
                    .add_enabled(selected > 0.05, egui::Button::new("Сохранить фрагмент"))
                    .on_hover_text("Новый файл рядом с оригиналом; оригинал не меняется");
                if save_btn.clicked() {
                    action = Some(self.start_export(
                        bitrate,
                        audio_bitrate,
                        encoder.clone(),
                        actual_start,
                        audio_tracks,
                        source_size,
                    ));
                }
            }
        });
        ui.add(
            egui::Label::new(
                egui::RichText::new(
                    "Клавиши: Пробел — пауза · ←/→ — ±1 с (Shift ±5 с) · I/O — начало/конец · Esc — назад",
                )
                .small()
                .weak(),
            )
            .wrap(),
        );

        if let (Some((from, to)), State::Ready(player)) = (preview, &mut self.state) {
            player.play_range(clock(from), clock(to));
        }
        if let Some(e) = &self.export {
            let done_ns = e
                .progress
                .done_ns
                .load(std::sync::atomic::Ordering::Relaxed);
            let (attempt, max_attempts) = e.progress.attempt_info();
            let mut bar = egui::ProgressBar::new(export_progress_fraction(done_ns, e.total))
                .show_percentage();
            if attempt > 1 {
                bar = bar.text(format!(
                    "Попытка {attempt} из {max_attempts} — сжимаю под лимит…"
                ));
            }
            ui.add(bar);
        }
        action
    }

    fn start_export(
        &mut self,
        bitrate: u32,
        audio_bitrate: u32,
        encoder: Option<EncoderSpec>,
        actual_start: Option<f64>,
        audio_tracks: i32,
        source_size: Option<(u32, u32)>,
    ) -> ViewAction {
        let (start, end) = (clock(self.start), clock(self.end));
        let mix_audio = (audio_tracks >= 2 && self.mix_audio).then_some(AudioMix {
            track1_volume: self.mix_track1_volume,
            track2_volume: self.mix_track2_volume,
        });
        let out_audio_tracks = if mix_audio.is_some() {
            1
        } else {
            audio_tracks.max(0) as usize
        };
        let (mode, bitrate_kbps, audio_bitrate_kbps, max_height) =
            if self.size_preset != SizePreset::Original {
                let budget = trim::plan_size_budget(
                    self.size_preset,
                    (self.end - self.start).max(0.0),
                    source_size.map(|(_, h)| h),
                    out_audio_tracks,
                    bitrate,
                );
                (
                    TrimMode::Precise,
                    budget.video_bitrate_kbps,
                    budget.audio_bitrate_kbps,
                    budget.max_height,
                )
            } else {
                (self.mode, bitrate, audio_bitrate, None)
            };
        let req = TrimRequest {
            input: self.path.clone(),
            output: trim::output_path(&self.path, start, end),
            start,
            end,
            mode,
            bitrate_kbps,
            audio_bitrate_kbps,
            encoder,
            mix_audio,
            max_height,
            max_bytes: self.size_preset.target_bytes(),
        };
        let progress = Arc::new(Progress::default());
        let (tx, rx) = mpsc::channel();
        let p = progress.clone();
        let spawned = std::thread::Builder::new()
            .name("export".into())
            .spawn(move || {
                let _ = tx.send(trim::trim(&req, &p));
            });
        match spawned {
            Ok(_) => {
                self.export = Some(Export {
                    progress,
                    rx,
                    total: export_total_secs(mode, self.start, self.end, actual_start),
                });
                ViewAction::None
            }
            Err(e) => ViewAction::Notice(format!("экспорт не запустился: {e}"), true),
        }
    }

    fn poll_export(&mut self) -> Option<ViewAction> {
        let e = self.export.as_ref()?;
        let result = match e.rx.try_recv() {
            Ok(r) => r,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => Err(anyhow::anyhow!("поток экспорта упал")),
        };
        self.export = None;
        Some(match result {
            Ok(out) => ViewAction::Exported(out),
            Err(e) if format!("{e:#}").contains("отменено") => {
                ViewAction::Notice("сохранение фрагмента отменено".into(), false)
            }
            Err(e) => ViewAction::Notice(format!("фрагмент не сохранился: {e:#}"), true),
        })
    }

    fn request_keyframe(&mut self) {
        let (tx, rx) = mpsc::channel();
        let path = self.path.clone();
        let t = self.start;
        let spawned = std::thread::Builder::new()
            .name("keyframe".into())
            .spawn(move || {
                let k = crate::media::keyframe_at_or_before(&path, clock(t))
                    .ok()
                    .map(secs);
                let _ = tx.send((t, k));
            });
        if spawned.is_ok() {
            self.key_rx = Some(rx);
        }
    }

    fn poll_keyframe(&mut self) {
        let Some(rx) = &self.key_rx else {
            return;
        };
        match rx.try_recv() {
            Ok((req, k)) => {
                self.key_rx = None;
                // Пока искали, начало могли передвинуть — тогда спросим снова.
                if (req - self.start).abs() < 1e-6 {
                    self.key_start = Some((req, k.unwrap_or(req)));
                }
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => self.key_rx = None,
        }
    }

    fn advance_loading(&mut self) {
        let State::Loading(rx) = &self.state else {
            return;
        };
        match rx.try_recv() {
            Ok(Ok(p)) => self.state = State::Ready(Box::new(p)),
            Ok(Err(e)) => self.state = State::Failed(format!("{e:#}")),
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.state = State::Failed("поток открытия упал".into())
            }
        }
    }
}

impl Drop for PlayerView {
    fn drop(&mut self) {
        // Закрытое окно не оставляет фоновую работу: экспорт отменяется,
        // недописанный файл убирает сам экспорт.
        if let Some(e) = &self.export {
            e.progress
                .cancel
                .store(true, std::sync::atomic::Ordering::Release);
        }
    }
}

/// Параметры отрисовки единого таймлайна.
struct TimelineState {
    duration: f64,
    pos: f64,
    start: f64,
    end: f64,
    /// Фактический ключевой кадр в `Fast`-режиме (если отличается от `start`).
    actual_start: Option<f64>,
    can_edit_trim: bool,
}

/// Изменения, запрошенные пользователем на таймлайне за кадр.
#[derive(Default)]
struct TimelineOutput {
    start: Option<f64>,
    end: Option<f64>,
    /// `(новая_позиция, accurate_seek)`.
    seek: Option<(f64, bool)>,
}

const TIMELINE_HEIGHT: f32 = 42.0;
const TIMELINE_PAD_X: f32 = 8.0;
const HANDLE_HIT_RADIUS: f32 = 12.0;

const TL_TRACK: egui::Color32 = egui::Color32::from_rgb(36, 47, 62);
const TL_ACCENT: egui::Color32 = egui::Color32::from_rgb(99, 224, 193);
const TL_ACCENT_FILL: egui::Color32 = egui::Color32::from_rgba_premultiplied(30, 82, 72, 130);
const TL_WARNING: egui::Color32 = egui::Color32::from_rgb(244, 199, 112);
const TL_WARNING_FILL: egui::Color32 = egui::Color32::from_rgba_premultiplied(95, 76, 38, 120);
const TL_PLAYHEAD: egui::Color32 = egui::Color32::from_rgb(235, 242, 250);

/// Переводит время в координату X на дорожке таймлайна.
fn time_to_x(t: f64, duration: f64, min_x: f32, max_x: f32) -> f32 {
    let dur = duration.max(1e-6);
    let frac = (t / dur).clamp(0.0, 1.0) as f32;
    min_x + frac * (max_x - min_x).max(0.0)
}

/// Переводит координату X на дорожке таймлайна обратно во время.
fn x_to_time(x: f32, duration: f64, min_x: f32, max_x: f32) -> f64 {
    let span = (max_x - min_x).max(1e-3);
    let frac = ((x - min_x) / span).clamp(0.0, 1.0) as f64;
    frac * duration.max(0.0)
}

/// Выбирает, какой элемент таймлайна захватит нажатие/перетаскивание в точке `pointer_x`.
fn pick_timeline_target(
    pointer_x: f32,
    start_x: f32,
    end_x: f32,
    can_edit_trim: bool,
) -> TimelineDrag {
    if !can_edit_trim {
        return TimelineDrag::Playhead;
    }
    let ds = (pointer_x - start_x).abs();
    let de = (pointer_x - end_x).abs();
    let hit_s = ds <= HANDLE_HIT_RADIUS;
    let hit_e = de <= HANDLE_HIT_RADIUS;
    match (hit_s, hit_e) {
        (true, true) => {
            if (ds - de).abs() < 0.5 {
                // Ручки совпали: тянем правую, если клик правее центра, иначе левую.
                if pointer_x >= end_x {
                    TimelineDrag::End
                } else {
                    TimelineDrag::Start
                }
            } else if ds < de {
                TimelineDrag::Start
            } else {
                TimelineDrag::End
            }
        }
        (true, false) => TimelineDrag::Start,
        (false, true) => TimelineDrag::End,
        (false, false) => TimelineDrag::Playhead,
    }
}

/// Рисует единый таймлайн на `egui::Painter`: общая дорожка, подсветка
/// выбранного диапазона `[start, end]`, две перетаскиваемые ручки, playhead
/// и метка ключевого кадра `actual_start` в `Fast`-режиме.
fn draw_timeline(
    ui: &mut egui::Ui,
    st: TimelineState,
    drag: &mut Option<TimelineDrag>,
) -> TimelineOutput {
    let mut out = TimelineOutput::default();
    let width = ui.available_width().max(120.0);
    let (rect, resp) = ui.allocate_exact_size(
        egui::vec2(width, TIMELINE_HEIGHT),
        egui::Sense::click_and_drag(),
    );

    let min_x = rect.left() + TIMELINE_PAD_X;
    let max_x = (rect.right() - TIMELINE_PAD_X).max(min_x + 1.0);
    let cy = rect.center().y;

    let start_x = time_to_x(st.start, st.duration, min_x, max_x);
    let end_x = time_to_x(st.end, st.duration, min_x, max_x);
    let pos_x = time_to_x(st.pos, st.duration, min_x, max_x);

    // Обработка взаимодействия мыши.
    if resp.drag_started() {
        if let Some(pointer) = resp.interact_pointer_pos() {
            *drag = Some(pick_timeline_target(
                pointer.x,
                start_x,
                end_x,
                st.can_edit_trim,
            ));
        }
    }
    if resp.dragged() {
        if let (Some(kind), Some(pointer)) = (*drag, resp.interact_pointer_pos()) {
            let t = x_to_time(pointer.x, st.duration, min_x, max_x);
            match kind {
                TimelineDrag::Start if st.can_edit_trim => {
                    out.start = Some(t.clamp(0.0, st.end));
                }
                TimelineDrag::End if st.can_edit_trim => {
                    out.end = Some(t.clamp(st.start, st.duration));
                }
                TimelineDrag::Playhead | TimelineDrag::Start | TimelineDrag::End => {
                    out.seek = Some((t, false));
                }
            }
        }
    }
    if resp.drag_stopped() {
        if let Some(TimelineDrag::Playhead) = *drag {
            let t = resp
                .interact_pointer_pos()
                .map(|p| x_to_time(p.x, st.duration, min_x, max_x))
                .unwrap_or(st.pos);
            out.seek = Some((t, true));
        }
        *drag = None;
    } else if resp.clicked() {
        if let Some(pointer) = resp.interact_pointer_pos() {
            let t = x_to_time(pointer.x, st.duration, min_x, max_x);
            out.seek = Some((t, true));
        }
    }

    // Курсор при наведении.
    let hovered_target = resp
        .hover_pos()
        .map(|p| pick_timeline_target(p.x, start_x, end_x, st.can_edit_trim));
    if let Some(target) = (*drag).or(hovered_target) {
        let icon = match target {
            TimelineDrag::Start | TimelineDrag::End => egui::CursorIcon::ResizeHorizontal,
            TimelineDrag::Playhead => egui::CursorIcon::PointingHand,
        };
        ui.ctx().set_cursor_icon(icon);
    }

    // Отрисовка.
    let painter = ui.painter_at(rect);
    let track_rect =
        egui::Rect::from_min_max(egui::pos2(min_x, cy - 5.0), egui::pos2(max_x, cy + 5.0));
    painter.rect_filled(track_rect, 4.0, TL_TRACK);

    // Метка фактического ключевого кадра в Fast-режиме (если сдвинут относительно start).
    if let Some(k) = st.actual_start {
        if (st.start - k).abs() > 0.001 {
            let key_x = time_to_x(k, st.duration, min_x, max_x);
            let key_band = egui::Rect::from_min_max(
                egui::pos2(key_x.min(start_x), cy - 8.0),
                egui::pos2(start_x.max(key_x), cy + 8.0),
            );
            painter.rect_filled(key_band, 2.0, TL_WARNING_FILL);
            painter.line_segment(
                [egui::pos2(key_x, cy - 13.0), egui::pos2(key_x, cy + 13.0)],
                egui::Stroke::new(2.0, TL_WARNING),
            );
            // Небольшой ромб наверху метки ключевого кадра.
            let tip = egui::pos2(key_x, cy - 14.0);
            painter.add(egui::Shape::convex_polygon(
                vec![
                    tip + egui::vec2(0.0, -3.5),
                    tip + egui::vec2(3.5, 0.0),
                    tip + egui::vec2(0.0, 3.5),
                    tip + egui::vec2(-3.5, 0.0),
                ],
                TL_WARNING,
                egui::Stroke::NONE,
            ));
        }
    }

    // Полупрозрачная подсветка выбранного диапазона [start, end].
    let range_rect = egui::Rect::from_min_max(
        egui::pos2(start_x.min(end_x), cy - 10.0),
        egui::pos2(end_x.max(start_x), cy + 10.0),
    );
    painter.rect_filled(range_rect, 3.0, TL_ACCENT_FILL);
    painter.line_segment(
        [range_rect.left_top(), range_rect.right_top()],
        egui::Stroke::new(1.5, TL_ACCENT),
    );
    painter.line_segment(
        [range_rect.left_bottom(), range_rect.right_bottom()],
        egui::Stroke::new(1.5, TL_ACCENT),
    );

    // Ручки начала и конца диапазона.
    let handle_color = |kind: TimelineDrag| {
        if !st.can_edit_trim {
            egui::Color32::from_rgb(100, 120, 130)
        } else if *drag == Some(kind) || hovered_target == Some(kind) {
            egui::Color32::from_rgb(148, 245, 220)
        } else {
            TL_ACCENT
        }
    };
    for (hx, kind) in [(start_x, TimelineDrag::Start), (end_x, TimelineDrag::End)] {
        let hr = egui::Rect::from_center_size(egui::pos2(hx, cy), egui::vec2(9.0, 26.0));
        painter.rect_filled(hr, 3.0, handle_color(kind));
        painter.line_segment(
            [egui::pos2(hx, cy - 6.0), egui::pos2(hx, cy + 6.0)],
            egui::Stroke::new(1.5, egui::Color32::from_rgb(15, 20, 29)),
        );
    }

    // Playhead — текущая позиция воспроизведения.
    painter.line_segment(
        [
            egui::pos2(pos_x, rect.top() + 5.0),
            egui::pos2(pos_x, rect.bottom() - 3.0),
        ],
        egui::Stroke::new(2.0, TL_PLAYHEAD),
    );
    let head = egui::pos2(pos_x, rect.top() + 5.0);
    painter.add(egui::Shape::convex_polygon(
        vec![
            head + egui::vec2(-4.5, -4.0),
            head + egui::vec2(4.5, -4.0),
            head + egui::vec2(0.0, 3.0),
        ],
        TL_PLAYHEAD,
        egui::Stroke::NONE,
    ));

    if let Some(hover) = resp.hover_pos() {
        let hover_t = x_to_time(hover.x, st.duration, min_x, max_x);
        resp.on_hover_text(fmt_time(hover_t));
    }

    out
}

/// Чистое сопоставление нажатой клавиши и модификаторов в действие плеера.
fn map_player_hotkey(
    key: egui::Key,
    modifiers: egui::Modifiers,
    is_exporting: bool,
) -> Option<PlayerHotkey> {
    if modifiers.ctrl || modifiers.alt || modifiers.command {
        return None;
    }
    let step = if modifiers.shift { 5.0 } else { 1.0 };
    match key {
        egui::Key::Space => Some(PlayerHotkey::TogglePlay),
        egui::Key::ArrowLeft => Some(PlayerHotkey::SeekDelta(-step)),
        egui::Key::ArrowRight => Some(PlayerHotkey::SeekDelta(step)),
        egui::Key::I if !is_exporting => Some(PlayerHotkey::SetStart),
        egui::Key::O if !is_exporting => Some(PlayerHotkey::SetEnd),
        egui::Key::Escape if !is_exporting => Some(PlayerHotkey::Close),
        _ => None,
    }
}

/// Сопоставление символа из `Event::Text` (включая русскую раскладку Ш/Щ).
fn map_text_hotkey(
    text: &str,
    modifiers: egui::Modifiers,
    is_exporting: bool,
) -> Option<PlayerHotkey> {
    if is_exporting || modifiers.ctrl || modifiers.alt || modifiers.command {
        return None;
    }
    match text {
        "i" | "I" | "ш" | "Ш" => Some(PlayerHotkey::SetStart),
        "o" | "O" | "щ" | "Щ" => Some(PlayerHotkey::SetEnd),
        _ => None,
    }
}

/// Разбирает события кадра egui в горячее действие плеера.
///
/// Поддерживает как логическую клавишу, так и `physical_key` плюс `Event::Text`,
/// чтобы `I`/`O` (начало/конец обрезки) работали на латинской и русской (`Ш`/`Щ`)
/// раскладках на X11, Wayland и Windows.
fn hotkey_from_events(
    events: &[egui::Event],
    modifiers: egui::Modifiers,
    is_exporting: bool,
) -> Option<PlayerHotkey> {
    for ev in events {
        let egui::Event::Key {
            key,
            physical_key,
            pressed: true,
            repeat,
            modifiers: ev_mods,
        } = ev
        else {
            continue;
        };
        let hk = map_player_hotkey(*key, *ev_mods, is_exporting)
            .or_else(|| physical_key.and_then(|pk| map_player_hotkey(pk, *ev_mods, is_exporting)));
        if let Some(hk) = hk {
            if !*repeat || matches!(hk, PlayerHotkey::SeekDelta(_)) {
                return Some(hk);
            }
        }
    }
    for ev in events {
        if let egui::Event::Text(text) = ev {
            if let Some(hk) = map_text_hotkey(text, modifiers, is_exporting) {
                return Some(hk);
            }
        }
    }
    None
}

/// Читает горячие клавиши, когда клавиатура свободна от полей ввода и меню.
fn poll_player_hotkey(ctx: &egui::Context, is_exporting: bool) -> Option<PlayerHotkey> {
    if ctx.egui_wants_keyboard_input() || egui::Popup::is_any_open(ctx) || ctx.any_popup_open() {
        return None;
    }
    ctx.input(|i| hotkey_from_events(&i.events, i.modifiers, is_exporting))
}

/// Форматирует сводку расчётного бюджета для показа пользователю до экспорта.
fn format_budget_summary(
    budget: ExportBudget,
    source_size: Option<(u32, u32)>,
    audio_tracks: usize,
) -> String {
    let res = match (budget.max_height, source_size) {
        (Some(limit), Some((w, h))) => match trim::scaled_dimensions(w, h, limit) {
            Some((sw, sh)) => format!("{sw}×{sh}"),
            None => format!("{w}×{h}"),
        },
        (Some(limit), None) => format!("до {limit}p"),
        (None, Some((w, h))) => format!("{w}×{h}"),
        (None, None) => "исходное".into(),
    };
    let audio = if audio_tracks == 0 || budget.audio_bitrate_kbps == 0 {
        "без звука".into()
    } else if audio_tracks == 1 {
        format!("{} кбит/с", budget.audio_bitrate_kbps)
    } else {
        format!("{audio_tracks}×{} кбит/с", budget.audio_bitrate_kbps)
    };
    format!(
        "План сжатия: видео ~{} кбит/с · звук {} · разрешение {}",
        budget.video_bitrate_kbps, audio, res
    )
}

/// Сколько места под элементами управления держать на экране: перемотка,
/// громкость, дорожка, обрезка и её кнопки.
const CONTROLS_RESERVE: f32 = 340.0;

/// Высота видео для панели высотой `view_height`: не больше 60 % и не
/// меньше 140 px — в совсем низком окне выручает прокрутка.
fn video_height(view_height: f32) -> f32 {
    (view_height - CONTROLS_RESERVE).clamp(140.0, (view_height * 0.6).max(140.0))
}

fn track_label(i: i32, tracks: i32) -> String {
    match (tracks, i) {
        (2, 0) => "1 — системный звук".into(),
        (2, 1) => "2 — микрофон".into(),
        _ => format!("{}", i + 1),
    }
}

fn secs(t: gst::ClockTime) -> f64 {
    t.nseconds() as f64 / 1e9
}

fn clock(s: f64) -> gst::ClockTime {
    gst::ClockTime::from_nseconds((s.max(0.0) * 1e9) as u64)
}

fn export_total_secs(mode: TrimMode, start: f64, end: f64, actual_start: Option<f64>) -> f64 {
    let effective_start = match mode {
        TrimMode::Fast => actual_start.unwrap_or(start).min(start),
        TrimMode::Precise => start,
    };
    (end - effective_start).max(0.01)
}

fn export_progress_fraction(done_ns: u64, total_secs: f64) -> f32 {
    let done = done_ns as f64 / 1e9;
    (done / total_secs.max(0.01)).clamp(0.0, 1.0) as f32
}

/// «1:05.3».
pub fn fmt_time(s: f64) -> String {
    if !s.is_finite() || s <= 0.0 {
        return "0:00.0".into();
    }
    // Округляем до десятых секунды целиком, чтобы 59.96 стало «1:00.0», а не «0:60.0».
    let tenths = (s * 10.0).round() as u64;
    let mins = tenths / 600;
    let secs = (tenths % 600) / 10;
    let frac = tenths % 10;
    format!("{mins}:{secs:02}.{frac}")
}

fn file_name(p: &Path) -> String {
    p.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_is_formatted_for_people() {
        assert_eq!(fmt_time(0.0), "0:00.0");
        assert_eq!(fmt_time(65.34), "1:05.3");
        assert_eq!(fmt_time(-1.0), "0:00.0");
        assert_eq!(fmt_time(f64::NAN), "0:00.0");
        assert_eq!(fmt_time(f64::INFINITY), "0:00.0");
        // Переход через границу минуты при округлении десятых долей секунды.
        assert_eq!(fmt_time(59.94), "0:59.9");
        assert_eq!(fmt_time(59.96), "1:00.0");
        assert_eq!(fmt_time(119.95), "2:00.0");
    }

    #[test]
    fn fast_export_total_uses_actual_start_and_progress_is_clamped() {
        // В Fast-режиме фактический старт сдвинут на keyframe 2.0 при выбранном 3.5.
        let total = export_total_secs(TrimMode::Fast, 3.5, 6.0, Some(2.0));
        assert!((total - 4.0).abs() < 1e-9, "{total}");
        assert!((export_progress_fraction(2_000_000_000, total) - 0.5).abs() < 1e-6);
        assert_eq!(export_progress_fraction(5_000_000_000, total), 1.0);

        // В Precise-режиме total считается ровно от выбранного start.
        let precise_total = export_total_secs(TrimMode::Precise, 3.5, 6.0, Some(2.0));
        assert!((precise_total - 2.5).abs() < 1e-9, "{precise_total}");
    }

    #[test]
    fn timeline_coordinates_round_trip_and_clamp() {
        let (min_x, max_x, dur) = (10.0, 210.0, 20.0);
        assert_eq!(time_to_x(0.0, dur, min_x, max_x), 10.0);
        assert_eq!(time_to_x(10.0, dur, min_x, max_x), 110.0);
        assert_eq!(time_to_x(20.0, dur, min_x, max_x), 210.0);
        assert_eq!(time_to_x(-5.0, dur, min_x, max_x), 10.0);
        assert_eq!(time_to_x(99.0, dur, min_x, max_x), 210.0);

        assert!((x_to_time(110.0, dur, min_x, max_x) - 10.0).abs() < 1e-6);
        assert_eq!(x_to_time(0.0, dur, min_x, max_x), 0.0);
        assert_eq!(x_to_time(500.0, dur, min_x, max_x), 20.0);
    }

    #[test]
    fn timeline_hit_test_picks_handles_overlapping_and_playhead() {
        assert_eq!(
            pick_timeline_target(102.0, 100.0, 300.0, true),
            TimelineDrag::Start
        );
        assert_eq!(
            pick_timeline_target(295.0, 100.0, 300.0, true),
            TimelineDrag::End
        );
        assert_eq!(
            pick_timeline_target(200.0, 100.0, 300.0, true),
            TimelineDrag::Playhead
        );
        // Во время экспорта ручки обрезки заблокированы — двигается только playhead.
        assert_eq!(
            pick_timeline_target(100.0, 100.0, 300.0, false),
            TimelineDrag::Playhead
        );
        // Совпавшие ручки можно развести в обе стороны.
        assert_eq!(
            pick_timeline_target(152.0, 150.0, 150.0, true),
            TimelineDrag::End
        );
        assert_eq!(
            pick_timeline_target(148.0, 150.0, 150.0, true),
            TimelineDrag::Start
        );
    }

    #[test]
    fn player_hotkeys_map_playback_seek_trim_and_escape() {
        let none = egui::Modifiers::NONE;
        let shift = egui::Modifiers {
            shift: true,
            ..Default::default()
        };
        let ctrl = egui::Modifiers {
            ctrl: true,
            ..Default::default()
        };

        assert_eq!(
            map_player_hotkey(egui::Key::Space, none, false),
            Some(PlayerHotkey::TogglePlay)
        );
        assert_eq!(
            map_player_hotkey(egui::Key::ArrowLeft, none, false),
            Some(PlayerHotkey::SeekDelta(-1.0))
        );
        assert_eq!(
            map_player_hotkey(egui::Key::ArrowRight, none, false),
            Some(PlayerHotkey::SeekDelta(1.0))
        );
        assert_eq!(
            map_player_hotkey(egui::Key::ArrowLeft, shift, false),
            Some(PlayerHotkey::SeekDelta(-5.0))
        );
        assert_eq!(
            map_player_hotkey(egui::Key::ArrowRight, shift, false),
            Some(PlayerHotkey::SeekDelta(5.0))
        );
        assert_eq!(
            map_player_hotkey(egui::Key::I, none, false),
            Some(PlayerHotkey::SetStart)
        );
        assert_eq!(
            map_player_hotkey(egui::Key::O, none, false),
            Some(PlayerHotkey::SetEnd)
        );
        assert_eq!(
            map_player_hotkey(egui::Key::Escape, none, false),
            Some(PlayerHotkey::Close)
        );

        // Во время экспорта I/O/Escape заблокированы, но пауза и перемотка работают.
        assert_eq!(map_player_hotkey(egui::Key::I, none, true), None);
        assert_eq!(map_player_hotkey(egui::Key::O, none, true), None);
        assert_eq!(map_player_hotkey(egui::Key::Escape, none, true), None);
        assert_eq!(
            map_player_hotkey(egui::Key::Space, none, true),
            Some(PlayerHotkey::TogglePlay)
        );

        // Модификаторы Ctrl/Alt игнорируются.
        assert_eq!(map_player_hotkey(egui::Key::I, ctrl, false), None);
    }

    #[test]
    fn player_hotkeys_support_russian_layout_via_text_and_physical_key() {
        let none = egui::Modifiers::NONE;
        let ctrl = egui::Modifiers {
            ctrl: true,
            ..Default::default()
        };

        // Кириллические символы Ш/Щ через Event::Text (оба регистра).
        for ch in ["ш", "Ш", "i", "I"] {
            assert_eq!(
                hotkey_from_events(&[egui::Event::Text(ch.into())], none, false),
                Some(PlayerHotkey::SetStart),
                "text={ch}"
            );
        }
        for ch in ["щ", "Щ", "o", "O"] {
            assert_eq!(
                hotkey_from_events(&[egui::Event::Text(ch.into())], none, false),
                Some(PlayerHotkey::SetEnd),
                "text={ch}"
            );
        }

        // Physical key (когда логическая клавиша отличается на другой раскладке).
        let phys_i = egui::Event::Key {
            key: egui::Key::Questionmark,
            physical_key: Some(egui::Key::I),
            pressed: true,
            repeat: false,
            modifiers: none,
        };
        assert_eq!(
            hotkey_from_events(&[phys_i], none, false),
            Some(PlayerHotkey::SetStart)
        );
        let phys_o = egui::Event::Key {
            key: egui::Key::Questionmark,
            physical_key: Some(egui::Key::O),
            pressed: true,
            repeat: false,
            modifiers: none,
        };
        assert_eq!(
            hotkey_from_events(&[phys_o], none, false),
            Some(PlayerHotkey::SetEnd)
        );

        // Во время экспорта и с модификаторами Ctrl/Alt горячие клавиши не срабатывают.
        assert_eq!(
            hotkey_from_events(&[egui::Event::Text("ш".into())], none, true),
            None
        );
        assert_eq!(
            hotkey_from_events(&[egui::Event::Text("щ".into())], ctrl, false),
            None
        );

        // Проверка через egui::Context: когда текст не в фокусе — срабатывает,
        // когда текстовое поле в фокусе — игнорируется.
        let ctx = egui::Context::default();
        let mut got = None;
        let input = egui::RawInput {
            events: vec![egui::Event::Text("ш".into())],
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ui| {
            got = poll_player_hotkey(ui.ctx(), false);
        });
        out.textures_delta.clear();
        assert_eq!(got, Some(PlayerHotkey::SetStart));

        let ctx_focus = egui::Context::default();
        let mut buf = String::new();
        let mut out = ctx_focus.run_ui(egui::RawInput::default(), |ui| {
            let r = ui.text_edit_singleline(&mut buf);
            r.request_focus();
        });
        out.textures_delta.clear();
        let mut got_focused = None;
        let input_focused = egui::RawInput {
            events: vec![egui::Event::Text("щ".into())],
            ..Default::default()
        };
        let mut out = ctx_focus.run_ui(input_focused, |ui| {
            let _ = ui.text_edit_singleline(&mut buf);
            got_focused = poll_player_hotkey(ui.ctx(), false);
        });
        out.textures_delta.clear();
        assert_eq!(got_focused, None);
    }

    #[test]
    fn escape_only_closes_player_when_no_popup_is_open() {
        let ctx = egui::Context::default();
        let popup = egui::Id::new("export-presets");
        let input = |pressed| egui::RawInput {
            events: vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: Some(egui::Key::Escape),
                pressed,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        };
        let mut out = ctx.run_ui(input(true), |ui| {
            egui::Popup::open_id(ui.ctx(), popup);
            assert_eq!(poll_player_hotkey(ui.ctx(), false), None);
        });
        out.textures_delta.clear();
        egui::Popup::close_id(&ctx, popup);
        let mut out = ctx.run_ui(input(false), |_| {});
        out.textures_delta.clear();
        let mut out = ctx.run_ui(input(true), |ui| {
            assert_eq!(
                poll_player_hotkey(ui.ctx(), false),
                Some(PlayerHotkey::Close)
            );
        });
        out.textures_delta.clear();
    }

    #[test]
    fn budget_summary_displays_bitrates_and_target_resolution() {
        let b = trim::plan_size_budget(SizePreset::Mb10, 40.0, Some(1080), 1, 15_000);
        let text = format_budget_summary(b, Some((1920, 1080)), 1);
        assert!(text.contains(&format!("~{} кбит/с", b.video_bitrate_kbps)));
        assert!(text.contains("96 кбит/с"));
        assert!(text.contains("1280×720"), "{text}");

        let no_audio = trim::plan_size_budget(SizePreset::Mb25, 10.0, Some(720), 0, 15_000);
        let text2 = format_budget_summary(no_audio, Some((1280, 720)), 0);
        assert!(text2.contains("без звука"), "{text2}");
        assert!(text2.contains("1280×720"), "{text2}");
    }
}
