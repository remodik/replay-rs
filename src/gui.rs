//! Окно настроек и список клипов на egui.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use eframe::egui;

use crate::config::Config;
use crate::recorder::{Recorder, SaveOutcome};
use crate::service::{CaptureService, CaptureState};
use crate::shortcuts::Shortcuts;
use crate::thumbs;

/// Как часто обновляем статус буфера.
const TICK: Duration = Duration::from_millis(500);
/// Чаще перерисовываемся на вкладке «Звук», чтобы VU-метр двигался плавно.
const VU_TICK: Duration = Duration::from_millis(150);
/// Сколько держим сообщение об успехе/ошибке.
const TOAST_LIFETIME: Duration = Duration::from_secs(6);
/// Как часто перечитываем папку: клип мог сохраниться по хоткею, мимо GUI.
const RESCAN_EVERY: Duration = Duration::from_secs(2);
/// Максимальное число попыток генерации превью при временных ошибках.
const THUMB_MAX_RETRIES: u8 = 3;

/// Экспоненциальная пауза перед повтором временной ошибки превью: 1 с, 2 с, 4 с.
fn thumb_retry_delay(attempt: u8) -> Duration {
    Duration::from_secs(1u64 << attempt.saturating_sub(1).min(4))
}

/// Состояние генерации превью для конкретного клипа.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ThumbState {
    Pending,
    Running,
    Ready(PathBuf),
    Failed {
        kind: thumbs::ThumbErrorKind,
        next_retry: Option<Instant>,
        last_error: String,
    },
}

/// Запись состояния превью, привязанная к отпечатку файла (`ClipStamp`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct ThumbEntry {
    stamp: thumbs::ClipStamp,
    attempts: u8,
    state: ThumbState,
}

/// Вкладки левой панели настроек.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum SettingsTab {
    #[default]
    Record,
    Audio,
    Overlay,
    Hotkey,
}

impl SettingsTab {
    const ALL: [Self; 4] = [Self::Record, Self::Audio, Self::Overlay, Self::Hotkey];

    fn label(self) -> &'static str {
        match self {
            Self::Record => "Запись",
            Self::Audio => "Звук",
            Self::Overlay => "Оверлей",
            Self::Hotkey => "Хоткей",
        }
    }
}

#[derive(Debug, Clone)]
struct Clip {
    path: PathBuf,
    size: u64,
    modified: SystemTime,
    stamp: thumbs::ClipStamp,
    thumb: Option<PathBuf>,
}

/// Результаты фоновых задач (сохранение, превью, сканирование папки, устройства звука).
enum Msg {
    Saved(anyhow::Result<SaveOutcome>),
    ThumbEvent(thumbs::ThumbEvent),
    Scanned { dir: PathBuf, clips: Vec<Clip> },
    AudioDevices(crate::audio::AudioDevices),
}

pub struct App {
    rec: Arc<Recorder>,
    service: Arc<CaptureService>,
    shortcuts: Arc<Shortcuts>,
    /// Редактируемая копия; применяется кнопкой.
    draft: Config,
    /// Активная вкладка панели настроек.
    settings_tab: SettingsTab,
    /// Найденные в системе аудиоустройства (сканируются в фоновом потоке).
    audio_devices: crate::audio::AudioDevices,
    /// Идёт фоновое перечисление аудиоустройств.
    audio_devices_scanning: bool,
    clips: Vec<Clip>,
    /// Строка фильтрации клипов по имени файла.
    clip_filter: String,
    /// Активное переименование клипа: `(текущий путь, черновик нового имени)`.
    renaming: Option<(PathBuf, String)>,
    /// Один раз перевести фокус в поле переименования сразу после нажатия кнопки.
    rename_focus: bool,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    toast: Option<(String, bool, Instant)>,
    /// Клип, для которого ждём подтверждения удаления.
    pending_delete: Option<PathBuf>,
    saving: bool,
    /// Состояние генерации превью по пути клипа (повторы, кэш, инвалидация по stamp).
    thumb_tasks: HashMap<PathBuf, ThumbEntry>,
    /// Фиксированный пул воркеров для генерации превью.
    thumb_pool: Option<thumbs::ThumbPool>,
    last_scan: Instant,
    /// Фоновый поток уже сканирует папку клипов.
    scan_in_flight: bool,
    /// Поступил новый запрос на пересканирование, пока текущее ещё не завершилось.
    rescan_queued: bool,
    /// Открытый просмотр клипа. Пока он есть, плеер декодирует; закрыли —
    /// конвейер плеера освобождается.
    viewer: Option<crate::player_view::PlayerView>,
    /// Поток оверлея: состояние для настроек и пробуждение по «Применить».
    overlay: Option<Arc<crate::overlay::Overlay>>,
    /// Дескриптор иконки в трее Linux — для обновления подсказки и меню.
    #[cfg(target_os = "linux")]
    tray: Option<Arc<crate::tray::Tray>>,
    /// Окно невысокое: шапка ужимается, чтобы оставить место содержимому.
    compact: bool,
}

impl App {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        rec: Arc<Recorder>,
        service: Arc<CaptureService>,
        shortcuts: Arc<Shortcuts>,
        overlay: Arc<crate::overlay::Overlay>,
        #[cfg(target_os = "linux")] tray: Option<Arc<crate::tray::Tray>>,
    ) -> Self {
        crate::platform::install_image_loaders(&cc.egui_ctx);
        configure_style(&cc.egui_ctx);
        let (tx, rx) = mpsc::channel();
        let thumb_tx = std::sync::Mutex::new(tx.clone());
        let repaint = cc.egui_ctx.clone();
        let thumb_pool = thumbs::ThumbPool::new_with_events(thumbs::THUMB_WORKERS, move |ev| {
            if let Ok(tx) = thumb_tx.lock() {
                let _ = tx.send(Msg::ThumbEvent(ev));
            }
            repaint.request_repaint();
        });
        let draft = rec.config();
        let mut app = Self {
            rec,
            service,
            shortcuts,
            draft,
            settings_tab: SettingsTab::Record,
            audio_devices: crate::audio::AudioDevices::default(),
            audio_devices_scanning: false,
            clips: Vec::new(),
            clip_filter: String::new(),
            renaming: None,
            rename_focus: false,
            tx,
            rx,
            toast: None,
            pending_delete: None,
            saving: false,
            thumb_tasks: HashMap::new(),
            thumb_pool: Some(thumb_pool),
            last_scan: Instant::now(),
            scan_in_flight: false,
            rescan_queued: false,
            viewer: None,
            overlay: Some(overlay),
            #[cfg(target_os = "linux")]
            tray,
            compact: false,
        };
        app.start_scan(Some(cc.egui_ctx.clone()));
        app.start_audio_device_scan(Some(cc.egui_ctx.clone()));
        app
    }

    /// Перечисляет аудиоустройства в фоновом потоке, чтобы не блокировать GUI.
    fn start_audio_device_scan(&mut self, ctx: Option<egui::Context>) {
        if self.audio_devices_scanning {
            return;
        }
        self.audio_devices_scanning = true;
        let tx = self.tx.clone();
        let spawn = std::thread::Builder::new()
            .name("audio-devices".into())
            .spawn(move || {
                let devices = crate::audio::enumerate_devices();
                let _ = tx.send(Msg::AudioDevices(devices));
                if let Some(ctx) = ctx {
                    ctx.request_repaint();
                }
            });
        if let Err(e) = spawn {
            log::warn!("не удалось запустить поток поиска аудиоустройств: {e}");
            self.audio_devices_scanning = false;
        }
    }

    /// Запускает сканирование папки клипов в фоновом потоке, чтобы чтение
    /// диска и `metadata` не тормозили рендер GUI.
    fn start_scan(&mut self, ctx: Option<egui::Context>) {
        if self.scan_in_flight {
            self.rescan_queued = true;
            return;
        }
        self.scan_in_flight = true;
        self.last_scan = Instant::now();
        let dir = self.rec.config().output;
        let tx = self.tx.clone();
        let spawn = std::thread::Builder::new()
            .name("clips-scan".into())
            .spawn(move || {
                let clips = scan_clips_dir(&dir);
                let _ = tx.send(Msg::Scanned { dir, clips });
                if let Some(ctx) = ctx {
                    ctx.request_repaint();
                }
            });
        if let Err(e) = spawn {
            log::warn!("не удалось запустить поток сканирования папки: {e}");
            self.scan_in_flight = false;
        }
    }

    fn submit_thumb_job(&mut self, path: &Path, stamp: thumbs::ClipStamp, attempts: u8) -> bool {
        let Some(pool) = &self.thumb_pool else {
            return false;
        };
        if pool.submit_with_stamp(path.to_path_buf(), Some(stamp)) {
            self.thumb_tasks.insert(
                path.to_path_buf(),
                ThumbEntry {
                    stamp,
                    attempts,
                    state: ThumbState::Pending,
                },
            );
            true
        } else {
            false
        }
    }

    fn handle_thumb_event(
        &mut self,
        ev: thumbs::ThumbEvent,
        ctx: Option<&egui::Context>,
        now: Instant,
    ) {
        match ev {
            thumbs::ThumbEvent::Started { clip, stamp } => {
                let Some(c) = self.clips.iter().find(|c| c.path == clip) else {
                    return;
                };
                if stamp.is_some_and(|s| s != c.stamp) {
                    return;
                }
                let entry = self.thumb_tasks.entry(clip).or_insert(ThumbEntry {
                    stamp: c.stamp,
                    attempts: 0,
                    state: ThumbState::Pending,
                });
                if entry.stamp == c.stamp {
                    entry.state = ThumbState::Running;
                }
            }
            thumbs::ThumbEvent::Done {
                clip,
                stamp,
                result,
            } => {
                let current_stamp = self.clips.iter().find(|c| c.path == clip).map(|c| c.stamp);
                let stale = match current_stamp {
                    None => true,
                    Some(cur) => stamp.is_some_and(|s| s != cur),
                };
                if stale {
                    if let Ok(thumb) = result {
                        let _ = std::fs::remove_file(&thumb);
                        if let Some(ctx) = ctx {
                            ctx.forget_image(&crate::platform::file_uri(&thumb));
                        }
                    }
                    return;
                }
                let cur_stamp = current_stamp.expect("checked non-stale above");
                match result {
                    Ok(thumb) => {
                        if let Some(ctx) = ctx {
                            ctx.forget_image(&crate::platform::file_uri(&thumb));
                        }
                        if let Some(c) = self.clips.iter_mut().find(|c| c.path == clip) {
                            c.thumb = Some(thumb.clone());
                        }
                        self.thumb_tasks.insert(
                            clip,
                            ThumbEntry {
                                stamp: cur_stamp,
                                attempts: 0,
                                state: ThumbState::Ready(thumb),
                            },
                        );
                    }
                    Err(err) => {
                        let prev_attempts = self
                            .thumb_tasks
                            .get(&clip)
                            .filter(|e| e.stamp == cur_stamp)
                            .map_or(0, |e| e.attempts);
                        let attempts = prev_attempts.saturating_add(1);
                        let next_retry = (err.kind == thumbs::ThumbErrorKind::Transient
                            && attempts < THUMB_MAX_RETRIES)
                            .then(|| now + thumb_retry_delay(attempts));
                        if next_retry.is_none() {
                            log::warn!(
                                "превью для {} не собралось ({:?}, попытка {attempts}): {}",
                                clip.display(),
                                err.kind,
                                err.message
                            );
                        }
                        self.thumb_tasks.insert(
                            clip,
                            ThumbEntry {
                                stamp: cur_stamp,
                                attempts,
                                state: ThumbState::Failed {
                                    kind: err.kind,
                                    next_retry,
                                    last_error: err.message,
                                },
                            },
                        );
                    }
                }
            }
        }
    }

    /// Ставит в очередь повторные попытки генерации превью после истечения backoff.
    fn schedule_due_thumb_retries(&mut self, now: Instant) {
        let due: Vec<(PathBuf, thumbs::ClipStamp, u8)> = self
            .clips
            .iter()
            .filter(|c| c.thumb.is_none())
            .filter_map(|c| {
                let entry = self.thumb_tasks.get(&c.path)?;
                if entry.stamp != c.stamp {
                    return None;
                }
                match &entry.state {
                    ThumbState::Failed {
                        kind: thumbs::ThumbErrorKind::Transient,
                        next_retry: Some(at),
                        ..
                    } if now >= *at => Some((c.path.clone(), c.stamp, entry.attempts)),
                    _ => None,
                }
            })
            .collect();
        for (path, stamp, attempts) in due {
            let _ = self.submit_thumb_job(&path, stamp, attempts);
        }
    }

    /// Применяет список клипов, пришедший из фонового сканирования, и
    /// догоняет недостающие превью.
    fn apply_scanned_clips(&mut self, dir: PathBuf, clips: Vec<Clip>, ctx: Option<&egui::Context>) {
        self.scan_in_flight = false;
        self.last_scan = Instant::now();
        // Пока поток читал старую папку, пользователь мог переключиться на другую.
        if dir != self.rec.config().output {
            return;
        }
        let present: HashSet<&PathBuf> = clips.iter().map(|c| &c.path).collect();
        let removed: Vec<(PathBuf, Option<PathBuf>)> = self
            .thumb_tasks
            .iter()
            .filter(|(p, _)| !present.contains(*p))
            .map(|(p, e)| {
                let t = match &e.state {
                    ThumbState::Ready(t) => Some(t.clone()),
                    _ => None,
                };
                (p.clone(), t)
            })
            .collect();
        for (p, thumb) in removed {
            if let Some(pool) = &self.thumb_pool {
                pool.cancel(&p);
            }
            if let (Some(ctx), Some(t)) = (ctx, thumb) {
                ctx.forget_image(&crate::platform::file_uri(&t));
            }
            self.thumb_tasks.remove(&p);
        }
        if let Some((renaming_path, _)) = &self.renaming {
            if !present.contains(renaming_path) {
                self.renaming = None;
            }
        }

        let now = Instant::now();
        for clip in &clips {
            if let Some(existing) = self.thumb_tasks.get(&clip.path) {
                if existing.stamp != clip.stamp {
                    if let Some(pool) = &self.thumb_pool {
                        pool.cancel(&clip.path);
                    }
                    if let Some(ctx) = ctx {
                        ctx.forget_image(&crate::platform::file_uri(&thumbs::thumb_path(
                            &clip.path,
                        )));
                    }
                    self.thumb_tasks.remove(&clip.path);
                }
            }
            if let Some(thumb) = &clip.thumb {
                self.thumb_tasks.insert(
                    clip.path.clone(),
                    ThumbEntry {
                        stamp: clip.stamp,
                        attempts: 0,
                        state: ThumbState::Ready(thumb.clone()),
                    },
                );
                continue;
            }
            match self.thumb_tasks.get(&clip.path) {
                None => {
                    let _ = self.submit_thumb_job(&clip.path, clip.stamp, 0);
                }
                Some(entry) => match &entry.state {
                    ThumbState::Pending | ThumbState::Running => {}
                    ThumbState::Ready(_) => {
                        // Кэш превью удалили извне — перегенерируем.
                        let _ = self.submit_thumb_job(&clip.path, clip.stamp, 0);
                    }
                    ThumbState::Failed {
                        kind: thumbs::ThumbErrorKind::Transient,
                        next_retry: Some(at),
                        ..
                    } if now >= *at => {
                        let attempts = entry.attempts;
                        let _ = self.submit_thumb_job(&clip.path, clip.stamp, attempts);
                    }
                    ThumbState::Failed { .. } => {}
                },
            }
        }
        self.clips = clips;
    }

    /// Папка могла измениться мимо GUI — клип сохранён хоткеем или удалён извне.
    fn rescan_if_stale(&mut self, ctx: &egui::Context) {
        if self.scan_in_flight || self.last_scan.elapsed() < RESCAN_EVERY {
            return;
        }
        self.start_scan(Some(ctx.clone()));
    }

    fn drain_messages(&mut self, ctx: &egui::Context) {
        let mut refresh = false;
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Saved(result) => {
                    self.saving = false;
                    match result {
                        Ok(SaveOutcome::Saved(path)) => {
                            if let Some(warn) = self.rec.take_rotation_warning() {
                                self.toast(
                                    format!("сохранено: {} · {warn}", file_name(&path)),
                                    true,
                                );
                            } else {
                                self.toast(format!("сохранено: {}", file_name(&path)), false);
                            }
                            refresh = true;
                        }
                        Ok(SaveOutcome::BufferEmpty) => {
                            self.toast("буфер пуст — запись ещё не идёт".into(), true)
                        }
                        Ok(SaveOutcome::AlreadySaving) => {
                            self.toast("предыдущее сохранение ещё идёт".into(), true)
                        }
                        Err(e) => self.toast(format!("не сохранилось: {e:#}"), true),
                    }
                }
                Msg::ThumbEvent(ev) => {
                    self.handle_thumb_event(ev, Some(ctx), Instant::now());
                }
                Msg::Scanned { dir, clips } => {
                    self.apply_scanned_clips(dir, clips, Some(ctx));
                }
                Msg::AudioDevices(devices) => {
                    self.audio_devices = devices;
                    self.audio_devices_scanning = false;
                }
            }
        }
        self.schedule_due_thumb_retries(Instant::now());
        if (refresh || self.rescan_queued) && !self.scan_in_flight {
            self.rescan_queued = false;
            self.start_scan(Some(ctx.clone()));
        }
    }

    fn toast(&mut self, text: String, is_error: bool) {
        if is_error {
            log::warn!("{text}");
        }
        self.toast = Some((text, is_error, Instant::now()));
    }

    fn trigger_save(&mut self) {
        if self.saving {
            return;
        }
        self.saving = true;
        let rec = self.rec.clone();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(Msg::Saved(rec.save(None)));
        });
    }

    fn apply_settings(&mut self, ctx: Option<egui::Context>) {
        self.draft.sanitize();
        let prev = self.rec.config();
        let volumes_changed = prev.volumes_changed(&self.draft);
        let needs_restart = self.rec.update_config(self.draft.clone());
        if needs_restart {
            self.service.restart();
        } else if volumes_changed {
            self.service.update_volume();
        }
        if let Some(o) = &self.overlay {
            o.wake();
        }
        #[cfg(target_os = "linux")]
        if let Some(t) = &self.tray {
            t.refresh();
        }
        if let Err(e) = self.draft.store() {
            self.toast(
                format!("настройки применены, но не сохранились на диск: {e:#}"),
                true,
            );
            return;
        }
        if needs_restart {
            self.toast("настройки применены, конвейер пересобирается".into(), false);
        } else if volumes_changed {
            self.toast("громкость применена без перезапуска записи".into(), false);
        } else {
            self.toast("настройки применены".into(), false);
        }
        self.start_scan(ctx);
    }

    fn start_rename(&mut self, path: PathBuf) {
        let stem = path
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        self.renaming = Some((path, stem));
        self.rename_focus = true;
    }

    fn rename_clip(&mut self, old_path: &PathBuf, raw_name: &str, ctx: Option<&egui::Context>) {
        let new_path = match validate_rename_target(old_path, raw_name) {
            Ok(p) => p,
            Err(msg) => {
                self.toast(format!("нельзя переименовать: {msg}"), true);
                return;
            }
        };
        if new_path == *old_path {
            self.renaming = None;
            return;
        }
        // Защищаем клип от фоновой авторотации на время переименования.
        let _guard = crate::saver::protect_clip(old_path);
        // Путь старого превью вычисляем до rename, чтобы canonical_key совпал
        // с исходным файлом.
        let old_thumb = thumbs::thumb_path(old_path);
        match rename_no_clobber(old_path, &new_path) {
            Ok(()) => {
                if let Err(e) = crate::saver::rename_managed_clip(old_path, &new_path) {
                    log::warn!(
                        "не удалось обновить реестр при переименовании {}: {e:#}",
                        new_path.display()
                    );
                }
                if let Some(pool) = &self.thumb_pool {
                    pool.cancel(old_path);
                }
                if let Some(ctx) = ctx {
                    ctx.forget_image(&crate::platform::file_uri(&old_thumb));
                }
                let moved_thumb = thumbs::move_thumb_from(&old_thumb, &new_path);
                let stamp = thumbs::ClipStamp::of_path(&new_path).unwrap_or(thumbs::ClipStamp {
                    size: 0,
                    modified_ns: 0,
                });
                self.thumb_tasks.remove(old_path);
                if let Some(ref thumb) = moved_thumb {
                    if let Some(ctx) = ctx {
                        ctx.forget_image(&crate::platform::file_uri(thumb));
                    }
                    self.thumb_tasks.insert(
                        new_path.clone(),
                        ThumbEntry {
                            stamp,
                            attempts: 0,
                            state: ThumbState::Ready(thumb.clone()),
                        },
                    );
                } else {
                    let _ = self.submit_thumb_job(&new_path, stamp, 0);
                }
                if let Some(c) = self.clips.iter_mut().find(|c| &c.path == old_path) {
                    c.path = new_path.clone();
                    c.stamp = stamp;
                    c.thumb = moved_thumb;
                }
                if self.pending_delete.as_ref() == Some(old_path) {
                    self.pending_delete = Some(new_path.clone());
                }
                self.renaming = None;
                self.toast(format!("переименовано: {}", file_name(&new_path)), false);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                self.toast(
                    "нельзя переименовать: файл с таким именем уже существует".into(),
                    true,
                );
            }
            Err(e) => self.toast(format!("не удалось переименовать: {e}"), true),
        }
    }

    fn delete_clip(&mut self, path: &PathBuf, ctx: Option<egui::Context>) {
        let _guard = crate::saver::protect_clip(path);
        let old_thumb = thumbs::thumb_path(path);
        match std::fs::remove_file(path) {
            Ok(()) => {
                crate::saver::unregister_managed_clip(path);
                if let Some(pool) = &self.thumb_pool {
                    pool.cancel(path);
                }
                thumbs::remove_thumb(path);
                if let Some(ctx) = &ctx {
                    ctx.forget_image(&crate::platform::file_uri(&old_thumb));
                }
                self.thumb_tasks.remove(path);
                if self.renaming.as_ref().is_some_and(|(p, _)| p == path) {
                    self.renaming = None;
                }
                self.clips.retain(|c| &c.path != path);
                self.toast(format!("удалён: {}", file_name(path)), false);
                self.start_scan(ctx);
            }
            Err(e) => self.toast(format!("не удалось удалить: {e}"), true),
        }
    }
}

/// Сканирует папку клипов и сортирует `.mp4` по времени изменения (новые сверху).
fn scan_clips_dir(dir: &std::path::Path) -> Vec<Clip> {
    let mut clips: Vec<Clip> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            e.path()
                .extension()
                .and_then(|x| x.to_str())
                .is_some_and(|x| x.eq_ignore_ascii_case("mp4"))
        })
        .filter_map(|e| {
            let meta = e.metadata().ok()?;
            let path = e.path();
            let stamp = thumbs::ClipStamp::from_metadata(&meta);
            Some(Clip {
                thumb: thumbs::existing_thumb_for_stamp(&path, Some(stamp)),
                path,
                size: meta.len(),
                modified: meta.modified().ok()?,
                stamp,
            })
        })
        .collect();
    clips.sort_by_key(|c| std::cmp::Reverse(c.modified));
    clips
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.draw(ui);
    }
}

impl App {
    /// Всё окно. Вынесено из `eframe::App::ui`, чтобы раскладку можно было
    /// проверять в тестах без настоящего окна и `eframe::Frame`.
    fn draw(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        self.drain_messages(&ctx);
        self.rescan_if_stale(&ctx);
        #[cfg(target_os = "linux")]
        self.minimize_instead_of_closing(&ctx);
        #[cfg(windows)]
        if self.shortcuts.should_quit() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        // Статус буфера живой, поэтому перерисовываемся по таймеру. На вкладке
        // «Звук» при активном захвате аудио чаще, чтобы VU-метр был плавным.
        let repaint_every =
            if self.settings_tab == SettingsTab::Audio && self.rec.config().audio.any_enabled() {
                VU_TICK
            } else {
                TICK
            };
        ctx.request_repaint_after(repaint_every);

        // Невысокое окно — не развёрнутое на весь экран ноутбука: шапка
        // становится плотнее, и библиотеке с плеером остаётся место.
        self.compact = ui.max_rect().height() < COMPACT_HEIGHT;
        let margin = if self.compact { 12 } else { 20 };
        egui::Panel::top("status")
            .frame(egui::Frame::new().fill(SURFACE).inner_margin(margin))
            .show(ui, |ui| self.status_bar(ui));
        // Ширина фиксирована: несжимаемая панель egui подстраивается под самую
        // широкую строку содержимого. Длинная ошибка портала в ряду хоткея
        // раздувала её на всё окно, и библиотеку сжимало в узкую полосу.
        egui::Panel::left("settings")
            .exact_size(SETTINGS_WIDTH)
            .frame(egui::Frame::new().fill(SURFACE).inner_margin(18))
            .show(ui, |ui| {
                self.settings_header(ui);
                // Закреплённый футер вне ScrollArea: кнопки «Применить» / «Отменить»
                // и статус несохранённых изменений всегда на виду при прокрутке.
                egui::Panel::bottom("settings_footer")
                    .frame(egui::Frame::NONE)
                    .show_separator_line(false)
                    .show(ui, |ui| self.settings_footer(ui));
                egui::ScrollArea::vertical()
                    .id_salt("settings_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| self.settings_panel(ui));
            });
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(BACKGROUND).inner_margin(22))
            .show(ui, |ui| {
                if self.viewer.is_some() {
                    self.viewer_panel(ui);
                } else {
                    self.clips_panel(ui);
                }
            });

        self.confirm_delete_window(&ctx);
    }
}

impl App {
    /// Крестик сворачивает окно, а не закрывает.
    ///
    /// Закрытое окно на Wayland не вернуть: цикл событий завершается, а
    /// поднять его заново нельзя. Свёрнутое остаётся в панели задач, откуда
    /// пользователь его и разворачивает. Запись при этом идёт, выход — через
    /// меню в трее или `replay-rs --quit`.
    #[cfg(target_os = "linux")]
    fn minimize_instead_of_closing(&self, ctx: &egui::Context) {
        if ctx.input(|i| i.viewport().close_requested()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
        }
    }

    fn status_bar(&mut self, ui: &mut egui::Ui) {
        let stats = self.rec.stats();
        let cfg = self.rec.config();
        let compact = self.compact;
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label(
                    egui::RichText::new("replay-rs")
                        .size(if compact { 20.0 } else { 26.0 })
                        .strong(),
                );
                if !compact {
                    ui.weak("Сохраняйте моменты, которые уже случились");
                }
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let label = if self.saving {
                    "Сохранение…".to_owned()
                } else {
                    format!("Сохранить {:.0} с", cfg.save_seconds)
                };
                let btn = egui::Button::new(egui::RichText::new(label).strong().color(BACKGROUND))
                    .fill(ACCENT)
                    .min_size([174.0, if compact { 34.0 } else { 42.0 }].into());
                if ui.add_enabled(!self.saving, btn).clicked() {
                    self.trigger_save();
                }
            });
        });
        ui.add_space(if compact { 8.0 } else { 16.0 });
        ui.horizontal_wrapped(|ui| {
            let (label, color) = match self.service.state() {
                CaptureState::Running => ("Запись идёт", ACCENT),
                CaptureState::WaitingForPortal => (
                    if cfg!(windows) {
                        "Запуск захвата"
                    } else {
                        "Выберите экран"
                    },
                    WARNING,
                ),
                CaptureState::Stopped => ("Остановлено", MUTED),
                CaptureState::Failed(_) => ("Ошибка записи", DANGER),
            };
            status_dot(ui, color);
            ui.colored_label(color, label);
            ui.separator();
            let fill = if cfg.seconds > 0.0 {
                (stats.seconds() / cfg.seconds).clamp(0.0, 1.0)
            } else {
                0.0
            };
            ui.add(
                // Без текста внутри: светлые цифры поверх бирюзовой заливки
                // не читались, заполненная часть их съедала.
                egui::ProgressBar::new(fill as f32)
                    .fill(ACCENT)
                    .desired_width(180.0),
            );
            ui.label(format!("{:.1} / {:.0} с", stats.seconds(), cfg.seconds));
            ui.separator();
            ui.weak(format!(
                "{:.1} / {} МиБ",
                stats.bytes as f64 / 1_048_576.0,
                cfg.max_mb
            ))
            .on_hover_text(format!("{} групп кадров в видеобуфере", stats.gops));
            let audio = self.rec.audio_stats();
            if let Some((_, st)) = audio.first() {
                ui.separator();
                let text = match audio.len() {
                    1 => format!("Звук  {:.0} с", st.seconds()),
                    n => format!("Звук  {n} дорожки · {:.0} с", st.seconds()),
                };
                ui.weak(text).on_hover_text(
                    audio
                        .iter()
                        .map(|(kind, st)| format!("{}: {:.1} с", kind.label(), st.seconds()))
                        .collect::<Vec<_>>()
                        .join("\n"),
                );
            }
            // В той же строке, а не отдельной: отдельная съедала высоту окна.
            if let Some(spec) = self.rec.encoder_status().active {
                ui.separator();
                ui.weak(format!(
                    "{} · {}",
                    spec.codec.label(),
                    if spec.hardware {
                        spec.backend.label()
                    } else {
                        "программно"
                    }
                ))
                .on_hover_text(spec.label());
            }
        });

        if let CaptureState::Failed(err) = self.service.state() {
            ui.colored_label(egui::Color32::from_rgb(220, 100, 100), err);
        }
        if let Some((text, is_error, at)) = &self.toast {
            if at.elapsed() < TOAST_LIFETIME {
                let color = if *is_error {
                    egui::Color32::from_rgb(220, 140, 100)
                } else {
                    egui::Color32::from_rgb(140, 190, 140)
                };
                ui.colored_label(color, text);
            } else {
                self.toast = None;
            }
        }
        ui.add_space(6.0);
    }

    /// Заголовок и компактная панель вкладок, закреплённые над прокруткой настроек.
    fn settings_header(&mut self, ui: &mut egui::Ui) {
        ui.heading("Параметры записи");
        if !self.compact {
            ui.weak("Настройте свой следующий реплей");
        }
        ui.add_space(6.0);
        ui.scope(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            ui.spacing_mut().button_padding = egui::vec2(6.0, 4.0);
            ui.horizontal_wrapped(|ui| {
                for tab in SettingsTab::ALL {
                    let selected = self.settings_tab == tab;
                    let text = egui::RichText::new(tab.label()).size(13.0);
                    let resp = ui.selectable_label(selected, text);
                    if resp.clicked() {
                        self.settings_tab = tab;
                    }
                }
            });
        });
        ui.add_space(4.0);
        ui.separator();
    }

    /// Закреплённый нижний блок панели настроек: кнопки применения и индикатор изменений.
    fn settings_footer(&mut self, ui: &mut egui::Ui) {
        ui.add_space(4.0);
        ui.separator();
        ui.add_space(6.0);
        let dirty = self.draft != self.rec.config();
        let ctx = ui.ctx().clone();
        ui.horizontal(|ui| {
            let mut apply = egui::Button::new(if dirty {
                egui::RichText::new("Применить").strong().color(BACKGROUND)
            } else {
                egui::RichText::new("Применить")
            })
            .min_size([130.0, 34.0].into());
            if dirty {
                apply = apply.fill(ACCENT);
            }
            if ui.add_enabled(dirty, apply).clicked() {
                self.apply_settings(Some(ctx));
            }
            let cancel = ui.add_enabled(dirty, egui::Button::new("Отменить"));
            if cancel.clicked() {
                self.draft = self.rec.config();
            }
        });
        if dirty {
            ui.label(
                egui::RichText::new("есть несохранённые изменения")
                    .small()
                    .weak(),
            );
        }
    }

    fn settings_panel(&mut self, ui: &mut egui::Ui) {
        match self.settings_tab {
            SettingsTab::Record => self.record_section(ui),
            SettingsTab::Audio => {
                section_title(ui, "Звук");
                self.audio_section(ui);
            }
            SettingsTab::Overlay => {
                section_title(ui, "Оверлей и уведомления");
                self.overlay_section(ui);
            }
            SettingsTab::Hotkey => {
                ui.add_space(6.0);
                self.shortcut_section(ui);
            }
        }
        ui.add_space(8.0);
    }

    fn record_section(&mut self, ui: &mut egui::Ui) {
        section_title(ui, "Буфер");
        ui.label("Длина буфера");
        ui.add(egui::Slider::new(&mut self.draft.seconds, 5.0..=300.0).suffix(" с"));
        let max_save = clamp_save_seconds(&mut self.draft);
        ui.label("Сохранять последние");
        ui.add(egui::Slider::new(&mut self.draft.save_seconds, 5.0..=max_save).suffix(" с"));

        ui.add_space(8.0);
        ui.separator();
        section_title(ui, "Качество видео");
        ui.label(
            egui::RichText::new("Изменения перезапустят запись")
                .small()
                .weak(),
        );
        #[cfg(windows)]
        {
            ui.label("Монитор (-1 — основной)");
            ui.add(egui::DragValue::new(&mut self.draft.monitor).range(-1..=64));
        }
        self.encoder_section(ui);
        ui.label("Битрейт");
        ui.add(egui::Slider::new(&mut self.draft.bitrate, 1000..=100_000).suffix(" кбит/с"));
        ui.label("Кадров в секунду");
        ui.add(egui::Slider::new(&mut self.draft.fps, 24..=144));

        ui.add_space(8.0);
        ui.separator();
        section_title(ui, "Хранение");
        ui.label("Папка для клипов");
        let mut dir = self.draft.output.to_string_lossy().to_string();
        if ui.text_edit_singleline(&mut dir).changed() {
            self.draft.output = PathBuf::from(dir);
        }
        if ui.button("Открыть папку").clicked() {
            crate::platform::open_or_warn(&self.draft.output);
        }
        ui.add_space(4.0);
        ui.label("Лимит папки клипов");
        ui.add(
            egui::Slider::new(&mut self.draft.max_clips_gb, 0.0..=500.0)
                .step_by(0.5)
                .suffix(" ГБ"),
        );
        ui.add(
            egui::Label::new(
                egui::RichText::new(
                    "0 = без лимита · удаляются самые старые клипы replay-rs (сторонние файлы не трогаются)",
                )
                .small()
                .weak(),
            )
            .wrap(),
        );

        ui.add_space(8.0);
        ui.separator();
        egui::CollapsingHeader::new("Дополнительно")
            .id_salt("record_advanced")
            .show(ui, |ui| {
                ui.label("Интервал ключевых кадров");
                ui.add(egui::Slider::new(&mut self.draft.gop, 0.5..=5.0).suffix(" с"));
                ui.label("Лимит памяти");
                ui.add(egui::Slider::new(&mut self.draft.max_mb, 50..=4096).suffix(" МиБ"));
            });
    }

    /// Кодек и кодировщик: в списке только то, что прошло проверку на
    /// этой машине. Пока проверка идёт, доступен «Автоматически».
    fn encoder_section(&mut self, ui: &mut egui::Ui) {
        use crate::config::Encoder;
        use crate::encoders::VideoCodec;

        let status = self.rec.encoder_status();
        let found = status.discovery.clone();
        let working_codecs = found.as_ref().map(|d| d.codecs()).unwrap_or_default();

        ui.label("Видеокодек");
        let current_codec = crate::encoders::codec_for(&self.draft);
        let mut codec = current_codec;
        egui::ComboBox::from_id_salt("video_codec")
            .truncate()
            .selected_text(codec.label())
            .width(ui.available_width())
            .show_ui(ui, |ui| {
                for c in VideoCodec::ALL {
                    // AV1 показываем, только если его уже выбрали из командной
                    // строки: в окне он не предлагается как рабочая функция.
                    if !c.in_ui() && c != current_codec {
                        continue;
                    }
                    let works = working_codecs.contains(&c);
                    let label = if works || found.is_none() {
                        c.label().to_owned()
                    } else {
                        format!("{} — нет кодировщика", c.label())
                    };
                    ui.add_enabled_ui(works || c == current_codec, |ui| {
                        ui.selectable_value(&mut codec, c, label);
                    });
                }
            });
        if codec != current_codec {
            self.draft.video_codec = codec;
            // Ручной выбор другого кодека теряет смысл — возвращаемся к авто.
            self.draft.encoder = Encoder::Auto;
        }
        if codec == VideoCodec::H265 {
            ui.add(
                egui::Label::new(
                    egui::RichText::new(
                        "HEVC меньше по размеру, но открывается не везде: часть \
                         браузеров и старые плееры его не играют.",
                    )
                    .small()
                    .weak(),
                )
                .wrap(),
            );
        }

        ui.label("Кодировщик");
        let selected = match &self.draft.encoder {
            Encoder::Auto => "Автоматически".to_owned(),
            Encoder::Element(e) => found
                .as_ref()
                .and_then(|d| d.find(e))
                .map(|p| p.spec.label())
                .unwrap_or_else(|| e.clone()),
        };
        egui::ComboBox::from_id_salt("video_encoder")
            .truncate()
            .selected_text(selected)
            .width(ui.available_width())
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut self.draft.encoder, Encoder::Auto, "Автоматически");
                if let Some(d) = &found {
                    for spec in d.working(codec) {
                        ui.selectable_value(
                            &mut self.draft.encoder,
                            Encoder::Element(spec.element.clone()),
                            spec.label(),
                        )
                        .on_hover_text(spec.rank_reason());
                    }
                }
            });

        match &status.active {
            Some(spec) => {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(format!("сейчас: {}", spec.label()))
                            .small()
                            .weak(),
                    )
                    .wrap(),
                );
            }
            None if found.is_none() => {
                ui.label(egui::RichText::new("проверяю кодировщики…").small().weak());
            }
            None => {}
        }
        if let Some(note) = &status.note {
            ui.add(egui::Label::new(egui::RichText::new(note).small().color(WARNING)).wrap());
        }
        if let Some(d) = &found {
            egui::CollapsingHeader::new(egui::RichText::new("Диагностика кодировщиков").small())
                .id_salt("encoder_diag")
                .show(ui, |ui| {
                    for p in &d.probed {
                        let color = if p.outcome.works() { ACCENT } else { MUTED };
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(format!(
                                    "{} · {}",
                                    p.spec.element,
                                    p.outcome.label()
                                ))
                                .small()
                                .color(color),
                            )
                            .wrap(),
                        );
                    }
                    ui.label(
                        egui::RichText::new("Полный отчёт: replay-rs --list-encoders")
                            .small()
                            .weak(),
                    );
                });
        }
    }

    fn audio_section(&mut self, ui: &mut egui::Ui) {
        use crate::audio::{AudioCodec, AudioSource, CodecPreference};
        use crate::config::AudioMode;

        ui.label("Режим записи");
        let mut mode = self.draft.audio.mode();
        egui::ComboBox::from_id_salt("audio_mode")
            .truncate()
            .selected_text(mode.label())
            .width(ui.available_width())
            .show_ui(ui, |ui| {
                for m in AudioMode::ALL {
                    ui.selectable_value(&mut mode, m, m.label());
                }
            });
        if mode != self.draft.audio.mode() {
            self.draft.audio.set_mode(mode);
        }
        if mode == AudioMode::Separate {
            ui.add(
                egui::Label::new(
                    egui::RichText::new(
                        "В клипе две звуковые дорожки: 1 — системный звук, 2 — микрофон. \
                         Плееры обычно играют первую, вторую выбирают в меню дорожек.",
                    )
                    .small()
                    .weak(),
                )
                .wrap(),
            );
        }
        if mode == AudioMode::Off {
            return;
        }

        let codec = self.rec.codec();
        ui.horizontal(|ui| {
            ui.label("Кодек");
            egui::ComboBox::from_id_salt("audio_codec")
                .truncate()
                .width(ui.available_width())
                .selected_text(self.draft.audio.codec.label())
                .show_ui(ui, |ui| {
                    for p in [
                        CodecPreference::Auto,
                        CodecPreference::Aac,
                        CodecPreference::Opus,
                    ] {
                        ui.selectable_value(&mut self.draft.audio.codec, p, p.label());
                    }
                });
        });
        match codec {
            Some(c) => {
                ui.label(
                    egui::RichText::new(format!("сейчас пишется: {}", c.as_str()))
                        .small()
                        .weak(),
                );
                // Запрошенный AAC мог подмениться на Opus — это видно только
                // здесь, в логе строка уже уехала.
                if self.draft.audio.codec == CodecPreference::Aac && c != AudioCodec::Aac {
                    ui.colored_label(
                        WARNING,
                        if cfg!(windows) {
                            "AAC недоступен — установите GStreamer Complete"
                        } else {
                            "AAC недоступен — поставьте gst-libav"
                        },
                    );
                }
            }
            // Звук в применённых настройках выключен — кодек ещё не выбирали.
            None if !self.rec.config().audio.any_enabled() => {
                let label = match crate::audio::choose_codec(self.draft.audio.codec).codec() {
                    Some(c) => format!("будет писаться: {} — после «Применить»", c.as_str()),
                    None => "кодировщика звука нет".to_owned(),
                };
                ui.label(egui::RichText::new(label).small().weak());
            }
            None => {
                ui.colored_label(WARNING, "кодировщика звука нет");
                ui.label(
                    egui::RichText::new(if cfg!(windows) {
                        "Установите GStreamer Complete с AAC или Opus"
                    } else {
                        "поставьте gst-libav (AAC) — opusenc тоже подойдёт"
                    })
                    .small()
                    .weak(),
                );
            }
        }

        ui.add_space(4.0);
        let mut refresh_devices = false;
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Устройства").small().weak());
            let btn_label = if self.audio_devices_scanning {
                "Поиск устройств…"
            } else {
                "Обновить устройства"
            };
            ui.add_enabled_ui(!self.audio_devices_scanning, |ui| {
                let refresh_btn = ui
                    .small_button(btn_label)
                    .on_hover_text("Повторно перечислить аудиоустройства в фоне");
                if refresh_btn.clicked() {
                    refresh_devices = true;
                }
            });
        });
        if refresh_devices {
            self.start_audio_device_scan(Some(ui.ctx().clone()));
        }

        for source in AudioSource::ALL {
            let enabled = match source {
                AudioSource::System => self.draft.audio.system,
                AudioSource::Mic => self.draft.audio.mic,
            };
            if !enabled {
                continue;
            }
            ui.add_space(4.0);
            let status = self.rec.meters.get(source).status();
            let mut retry = false;
            ui.horizontal_wrapped(|ui| {
                ui.label(source.label());
                source_indicator(ui, &status);
                if matches!(status, crate::audio::SourceStatus::Failed(_)) {
                    let retry_btn = ui
                        .small_button("Повторить")
                        .on_hover_text("Пересобрать запись и снова открыть источник");
                    if retry_btn.clicked() {
                        retry = true;
                    }
                }
            });
            if retry {
                // Пересборка без изменения настроек: поток захвата забывает
                // отказавшие источники и открывает их заново.
                self.service.restart();
                self.toast(format!("{}: пробую открыть снова", source.label()), false);
            }
            let devices = self.audio_devices.for_source(source);
            let selected_id = self.draft.audio.device(source).map(str::to_owned);
            let selected_label = device_combo_label(selected_id.as_deref(), devices);
            let is_disconnected = selected_id
                .as_deref()
                .is_some_and(|id| !devices.iter().any(|(d, _)| d == id));
            let mut next_device = selected_id.clone();
            egui::ComboBox::from_id_salt(("audio_device", source.tag()))
                .truncate()
                .selected_text(selected_label)
                .width(ui.available_width())
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut next_device, None, "По умолчанию");
                    if is_disconnected {
                        if let Some(id) = &selected_id {
                            ui.selectable_value(
                                &mut next_device,
                                Some(id.clone()),
                                format!("{id} (отключено)"),
                            );
                        }
                    }
                    for (id, name) in devices {
                        ui.selectable_value(&mut next_device, Some(id.clone()), name);
                    }
                });
            if next_device != selected_id {
                *self.draft.audio.device_mut(source) = next_device;
            }
            let volume = match source {
                AudioSource::System => &mut self.draft.audio.system_volume,
                AudioSource::Mic => &mut self.draft.audio.mic_volume,
            };
            ui.add(egui::Slider::new(volume, 0.0..=2.0).text("громкость"));
        }
        ui.add(
            egui::Label::new(
                egui::RichText::new("Громкость меняется на лету, без перезапуска записи")
                    .small()
                    .weak(),
            )
            .wrap(),
        );
        ui.add_space(6.0);
        egui::CollapsingHeader::new("Дополнительно")
            .id_salt("audio_advanced")
            .show(ui, |ui| {
                ui.label("Битрейт дорожки");
                ui.add(
                    egui::Slider::new(&mut self.draft.audio.bitrate, 64..=320).suffix(" кбит/с"),
                );
            });
    }

    fn overlay_section(&mut self, ui: &mut egui::Ui) {
        use crate::config::{OverlayCorner, OverlayShow};
        let o = &mut self.draft.overlay;
        ui.checkbox(&mut o.enabled, "Оверлей поверх игры");
        if o.enabled {
            egui::ComboBox::from_id_salt("overlay_corner")
                .truncate()
                .selected_text(o.corner.label())
                .width(ui.available_width())
                .show_ui(ui, |ui| {
                    for c in OverlayCorner::ALL {
                        ui.selectable_value(&mut o.corner, c, c.label());
                    }
                });
            egui::ComboBox::from_id_salt("overlay_show")
                .truncate()
                .selected_text(match o.show {
                    OverlayShow::Always => "показывать всегда",
                    OverlayShow::AfterSave => "только после сохранения",
                })
                .width(ui.available_width())
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut o.show, OverlayShow::Always, "показывать всегда");
                    ui.selectable_value(
                        &mut o.show,
                        OverlayShow::AfterSave,
                        "только после сохранения",
                    );
                });
            ui.checkbox(&mut o.compact, "Компактный — одна строка");
            ui.checkbox(&mut o.interactive, "Кнопка «Сохранить» в оверлее")
                .on_hover_text(
                    "Выключите, чтобы оверлей не принимал мышь и клики проходили в игру",
                );
            ui.add(
                egui::Slider::new(&mut o.opacity, 0.3..=1.0)
                    .text("непрозрачность")
                    .show_value(false),
            );
            if let Some(ov) = &self.overlay {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(format!("сейчас: {}", ov.availability().label()))
                            .small()
                            .weak(),
                    )
                    .wrap(),
                );
            }
            ui.add(
                egui::Label::new(
                    egui::RichText::new(if cfg!(windows) {
                        "Поверх игр в окне без рамки; поверх эксклюзивного \
                         полноэкранного режима не показывается."
                    } else {
                        "Поверх полноэкранных игр в KDE Plasma и композиторах на \
                         wlroots; в GNOME и gamescope — обычным окном."
                    })
                    .small()
                    .weak(),
                )
                .wrap(),
            );
        }
        ui.checkbox(&mut o.notify_on_save, "Уведомление после сохранения");
    }

    /// Хоткей назначает композитор, а не мы: на Wayland клавиши раздаёт он.
    /// Показываем текущую привязку и открываем системный редактор.
    fn shortcut_section(&mut self, ui: &mut egui::Ui) {
        let st = self.shortcuts.state();
        ui.label(egui::RichText::new("Хоткей сохранения").strong());
        // Отдельной строкой и с переносом: в горизонтальном ряду текст не
        // переносится, и полный текст ошибки D-Bus растягивал всю панель.
        match &st.error {
            Some(err) => {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new("портал хоткеев недоступен")
                            .color(egui::Color32::from_rgb(220, 140, 100)),
                    )
                    .wrap(),
                )
                .on_hover_text(err);
                if err.contains("app id") {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(
                                "Запустите replay-rs из меню приложений: при запуске \
                                 из файлового менеджера портал не знает, чей это хоткей.",
                            )
                            .small()
                            .weak(),
                        )
                        .wrap(),
                    );
                }
            }
            None => {
                let color = if st.trigger.is_some() {
                    egui::Color32::from_rgb(140, 190, 140)
                } else {
                    egui::Color32::from_rgb(220, 180, 80)
                };
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(format!("комбинация: {}", st.summary())).color(color),
                    )
                    .wrap(),
                );
            }
        }

        let shortcut_btn = ui
            .add_enabled(
                st.error.is_none(),
                egui::Button::new(if cfg!(windows) {
                    "О сочетании клавиш…"
                } else {
                    "Настроить комбинацию…"
                }),
            )
            .on_hover_text(if cfg!(windows) {
                "Информация о Ctrl+Alt+S"
            } else {
                "Откроет системный редактор KDE для действий replay-rs"
            });
        if shortcut_btn.clicked() {
            self.shortcuts.open_settings();
        }

        if cfg!(target_os = "linux") && st.trigger.is_none() && st.registered {
            ui.label(
                egui::RichText::new(
                    "Клавишу назначает композитор — нажмите «Настроить комбинацию…»",
                )
                .small()
                .weak(),
            );
        }

        ui.add_space(4.0);
        ui.label(
            egui::RichText::new("Работает всегда, без портала:")
                .small()
                .weak(),
        );
        ui.horizontal(|ui| {
            ui.code("replay-rs --save");
            if ui.small_button("копировать").clicked() {
                let exe = std::env::current_exe()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|_| "replay-rs".into());
                ui.ctx().copy_text(save_command_line(&exe));
            }
        });
    }

    fn clips_panel(&mut self, ui: &mut egui::Ui) {
        // На узкой панели кнопки уходят на свою строку: right_to_left в
        // горизонтальном ряду не переносится и рисует их поверх заголовка.
        let narrow = ui.available_width() < 380.0;
        let mut refresh = false;
        let mut open_folder = false;
        let buttons = |ui: &mut egui::Ui, refresh: &mut bool, open_folder: &mut bool| {
            if ui.button("Обновить").clicked() {
                *refresh = true;
            }
            if ui.button("Папка").clicked() {
                *open_folder = true;
            }
        };
        let filter_active = !self.clip_filter.trim().is_empty();
        let visible_indices: Vec<usize> = self
            .clips
            .iter()
            .enumerate()
            .filter(|(_, c)| clip_matches_filter(&c.path, &self.clip_filter))
            .map(|(i, _)| i)
            .collect();
        let count_label = if filter_active {
            format!("{} из {}", visible_indices.len(), self.clips.len())
        } else {
            clips_count(self.clips.len())
        };
        ui.horizontal(|ui| {
            ui.heading("Библиотека");
            ui.weak(&count_label);
            if !narrow {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    buttons(ui, &mut refresh, &mut open_folder)
                });
            }
        });
        if narrow {
            ui.horizontal(|ui| buttons(ui, &mut refresh, &mut open_folder));
        }
        if refresh {
            self.start_scan(Some(ui.ctx().clone()));
        }
        if open_folder {
            crate::platform::open_or_warn(&self.rec.config().output);
        }
        ui.weak("Последние сохранённые моменты · новые сверху");
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            let clear_w = if self.clip_filter.is_empty() {
                0.0
            } else {
                34.0
            };
            let edit_w = (ui.available_width() - clear_w).clamp(120.0, 320.0);
            ui.add(
                egui::TextEdit::singleline(&mut self.clip_filter)
                    .hint_text("Поиск по имени файла…")
                    .desired_width(edit_w),
            );
            if !self.clip_filter.is_empty() {
                let clear = ui.small_button("×").on_hover_text("Очистить поиск");
                if clear.clicked() {
                    self.clip_filter.clear();
                }
            }
        });
        ui.add_space(12.0);

        if self.clips.is_empty() {
            card().show(ui, |ui| {
                ui.set_min_width((ui.available_width() - 2.0).max(0.0));
                ui.add_space(42.0);
                ui.vertical_centered(|ui| {
                    ui.label(
                        egui::RichText::new("Ваш первый реплей — впереди")
                            .size(21.0)
                            .strong(),
                    );
                    ui.add_space(8.0);
                    ui.weak("Дождитесь наполнения буфера и нажмите «Сохранить».");
                    ui.weak("Здесь появятся клипы с превью.");
                });
                ui.add_space(42.0);
            });
            return;
        }

        if visible_indices.is_empty() {
            card().show(ui, |ui| {
                ui.set_min_width((ui.available_width() - 2.0).max(0.0));
                ui.add_space(24.0);
                ui.vertical_centered(|ui| {
                    ui.label(egui::RichText::new("Ничего не найдено").size(18.0).strong());
                    ui.add_space(6.0);
                    ui.weak("Попробуйте другой запрос или очистите поиск.");
                    ui.add_space(8.0);
                    if ui.button("Сбросить поиск").clicked() {
                        self.clip_filter.clear();
                    }
                });
                ui.add_space(24.0);
            });
            return;
        }

        let mut request = None;
        let focus_rename = std::mem::take(&mut self.rename_focus);
        let clips = &self.clips;
        let renaming = &mut self.renaming;
        egui::ScrollArea::vertical()
            .id_salt("clips_scroll")
            .show(ui, |ui| {
                for idx in visible_indices {
                    let clip = &clips[idx];
                    let edit_buf = renaming
                        .as_mut()
                        .filter(|(p, _)| p == &clip.path)
                        .map(|(_, name)| name);
                    let focus_this = edit_buf.is_some() && focus_rename;
                    clip_row(ui, clip, edit_buf, focus_this, &mut request);
                    ui.add_space(10.0);
                }
            });
        match request {
            Some(ClipAction::Delete(p)) => self.pending_delete = Some(p),
            Some(ClipAction::View(p)) => {
                self.renaming = None;
                self.viewer = Some(crate::player_view::PlayerView::open(&p, ui.ctx()))
            }
            Some(ClipAction::StartRename(p)) => self.start_rename(p),
            Some(ClipAction::CommitRename(p, name)) => self.rename_clip(&p, &name, Some(ui.ctx())),
            Some(ClipAction::CancelRename) => self.renaming = None,
            None => {}
        }
    }

    fn viewer_panel(&mut self, ui: &mut egui::Ui) {
        let cfg = self.rec.config();
        let encoder = self.rec.encoder_status().active;
        let Some(viewer) = &mut self.viewer else {
            return;
        };
        use crate::player_view::ViewAction;
        let view_height = ui.available_height();
        let action = egui::ScrollArea::vertical()
            .id_salt("viewer_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                viewer.ui(ui, view_height, cfg.bitrate, cfg.audio.bitrate, encoder)
            })
            .inner;
        match action {
            ViewAction::None => {}
            ViewAction::Close => self.viewer = None,
            ViewAction::Exported(out) => {
                let mut rotation_warning = None;
                if cfg.max_clips_gb > 0.0 {
                    let dir = out.output.parent().unwrap_or(&cfg.output);
                    let report = crate::saver::enforce_clips_limit_report(
                        dir,
                        cfg.max_clips_gb,
                        &out.output,
                    );
                    rotation_warning = report.warning;
                }
                let base_msg = format!(
                    "фрагмент сохранён: {} ({} – {})",
                    file_name(&out.output),
                    crate::player_view::fmt_time(out.start.nseconds() as f64 / 1e9),
                    crate::player_view::fmt_time(out.end.nseconds() as f64 / 1e9),
                );
                if let Some(warn) = rotation_warning {
                    self.toast(format!("{base_msg} · {warn}"), true);
                } else {
                    self.toast(base_msg, false);
                }
                self.start_scan(Some(ui.ctx().clone()));
            }
            ViewAction::Notice(text, is_error) => self.toast(text, is_error),
        }
    }

    /// Удаление файла необратимо, поэтому спрашиваем подтверждение.
    fn confirm_delete_window(&mut self, ctx: &egui::Context) {
        let Some(path) = self.pending_delete.clone() else {
            return;
        };
        let mut open = true;
        egui::Window::new("Удалить клип?")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .open(&mut open)
            .show(ctx, |ui| {
                ui.label(file_name(&path));
                ui.label(
                    egui::RichText::new("Файл будет удалён безвозвратно.")
                        .small()
                        .weak(),
                );
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("Удалить").clicked() {
                        self.delete_clip(&path, Some(ctx.clone()));
                        self.pending_delete = None;
                    }
                    if ui.button("Отмена").clicked() {
                        self.pending_delete = None;
                    }
                });
            });
        if !open {
            self.pending_delete = None;
        }
    }
}

/// Ниже этой высоты окна шапка становится компактной.
const COMPACT_HEIGHT: f32 = 900.0;

/// Точка состояния. Кругом, а не глифом «●»: во встроенных шрифтах egui
/// его нет, и вместо точки рисовался пустой квадрат.
fn status_dot(ui: &mut egui::Ui, color: egui::Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(10.0, 16.0), egui::Sense::hover());
    ui.painter().circle_filled(rect.center(), 4.0, color);
}

/// Ширина панели настроек.
const SETTINGS_WIDTH: f32 = 310.0;

/// Высота превью в списке клипов; ширина — под 16:9.
const THUMB_SIZE: egui::Vec2 = egui::vec2(160.0, 90.0);

/// Что попросили сделать с клипом из карточки.
enum ClipAction {
    View(PathBuf),
    Delete(PathBuf),
    StartRename(PathBuf),
    CommitRename(PathBuf, String),
    CancelRename,
}

/// Карточка одного клипа: превью, имя, метаданные, кнопки.
fn clip_row(
    ui: &mut egui::Ui,
    clip: &Clip,
    rename_buf: Option<&mut String>,
    focus_rename: bool,
    request: &mut Option<ClipAction>,
) -> egui::Rect {
    let rect = card()
        .show(ui, |ui| {
            ui.set_min_width((ui.available_width() - 2.0).max(0.0));
            // На узком окне метаданные переходят под превью.
            let compact = ui.available_width() < 460.0;
            if compact {
                ui.vertical(|ui| clip_row_contents(ui, clip, rename_buf, focus_rename, request));
            } else {
                // Высоту ряда ограничиваем высотой превью. with_layout с
                // горизонтальной раскладкой внутри вертикальной панели забирает
                // всю оставшуюся высоту: карточка раздувалась на всё окно, а
                // превью центрировалось посреди этой пустоты, далеко под текстом.
                ui.allocate_ui_with_layout(
                    egui::vec2(ui.available_width(), THUMB_SIZE.y),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| clip_row_contents(ui, clip, rename_buf, focus_rename, request),
                );
            }
        })
        .response
        .rect;
    ui.add_space(10.0);
    rect
}

fn clip_row_contents(
    ui: &mut egui::Ui,
    clip: &Clip,
    rename_buf: Option<&mut String>,
    focus_rename: bool,
    request: &mut Option<ClipAction>,
) {
    // На узкой карточке превью сжимается под её ширину с сохранением 16:9:
    // превью фиксированной ширины само вылезало за правый край.
    let thumb = if ui.available_width() < THUMB_SIZE.x {
        let w = ui.available_width().max(1.0);
        egui::vec2(w, w * THUMB_SIZE.y / THUMB_SIZE.x)
    } else {
        THUMB_SIZE
    };
    let (rect, _) = ui.allocate_exact_size(thumb, egui::Sense::hover());
    ui.painter().rect_filled(rect, 8.0, BACKGROUND);
    if let Some(t) = &clip.thumb {
        ui.put(
            rect,
            egui::Image::new(crate::platform::file_uri(t))
                .max_size(thumb)
                .corner_radius(8.0),
        );
    } else {
        ui.painter().text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            "Нет превью",
            egui::FontId::proportional(13.0),
            MUTED,
        );
    }
    let is_renaming = rename_buf.is_some();
    ui.vertical(|ui| {
        if let Some(buf) = rename_buf {
            ui.horizontal_wrapped(|ui| {
                let edit_w = (ui.available_width() - 120.0).clamp(110.0, 280.0);
                let resp = ui.add(
                    egui::TextEdit::singleline(buf)
                        .id_salt(("clip_rename", &clip.path))
                        .desired_width(edit_w),
                );
                if focus_rename {
                    resp.request_focus();
                }
                let enter = (resp.has_focus() || resp.lost_focus())
                    && ui.input(|i| i.key_pressed(egui::Key::Enter));
                let esc = ui.input(|i| i.key_pressed(egui::Key::Escape));
                if enter || ui.small_button("ОК").clicked() {
                    *request = Some(ClipAction::CommitRename(clip.path.clone(), buf.clone()));
                } else if esc || ui.small_button("Отмена").clicked() {
                    *request = Some(ClipAction::CancelRename);
                }
            });
        } else {
            ui.add(egui::Label::new(egui::RichText::new(file_name(&clip.path)).strong()).wrap());
        }
        let date: chrono::DateTime<chrono::Local> = clip.modified.into();
        ui.weak(format!(
            "{} · {:.1} МБ · MP4",
            date.format("%d.%m.%Y  %H:%M"),
            clip.size as f64 / 1e6
        ));
        ui.add_space(6.0);
        // С переносом: на узкой карточке «Удалить» вылезал за правый край.
        ui.horizontal_wrapped(|ui| {
            let view_btn = ui
                .button("Смотреть")
                .on_hover_text("Просмотр и обрезка внутри replay-rs");
            if view_btn.clicked() {
                *request = Some(ClipAction::View(clip.path.clone()));
            }
            let open_btn = ui.button("Открыть").on_hover_text("Во внешнем плеере");
            if open_btn.clicked() {
                crate::platform::open_or_warn(&clip.path);
            }
            if !is_renaming {
                let rename_btn = ui
                    .button("Переименовать")
                    .on_hover_text("Быстро переименовать файл клипа");
                if rename_btn.clicked() {
                    *request = Some(ClipAction::StartRename(clip.path.clone()));
                }
            }
            let del_btn = ui.button(egui::RichText::new("Удалить").color(DANGER));
            if del_btn.clicked() {
                *request = Some(ClipAction::Delete(clip.path.clone()));
            }
        });
    });
}

/// Индикатор источника звука: при наличии сигнала рисует компактный VU-метр
/// (`-60..=0 дБ`), а для остальных состояний — точку и текстовый статус.
fn source_indicator(ui: &mut egui::Ui, status: &crate::audio::SourceStatus) {
    use crate::audio::{LevelZone, SourceStatus};
    match status {
        SourceStatus::Signal { peak_db } => {
            vu_meter(ui, *peak_db);
            let color = match crate::audio::peak_db_zone(*peak_db) {
                LevelZone::Normal => ACCENT,
                LevelZone::High => WARNING,
                LevelZone::Peak => DANGER,
            };
            ui.label(
                egui::RichText::new(format!("{peak_db:.0} дБ"))
                    .color(color)
                    .small(),
            );
        }
        _ => {
            let color = match status {
                SourceStatus::Signal { .. } => ACCENT,
                SourceStatus::Failed(_) => DANGER,
                SourceStatus::NoData => WARNING,
                SourceStatus::Silent | SourceStatus::Off => MUTED,
            };
            status_dot(ui, color);
            let resp = ui.label(egui::RichText::new(status.label()).color(color).small());
            match status {
                SourceStatus::Failed(reason) => {
                    resp.on_hover_text(format!(
                        "{reason}\nЗапись идёт без этого источника. «Повторить» откроет его снова."
                    ));
                }
                SourceStatus::NoData => {
                    resp.on_hover_text("Источник открыт, но буферов от него нет: например, ничего не играет. В клип пойдёт тишина.");
                }
                _ => {}
            }
        }
    }
}

/// Компактная горизонтальная полоска уровня сигнала (`-60..=0 дБ`):
/// до `-12 дБ` акцентная, до `-3 дБ` жёлтая, выше `-3 дБ` красная.
fn vu_meter(ui: &mut egui::Ui, peak_db: f32) {
    let size = egui::vec2(82.0, 9.0);
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, 3.0, BACKGROUND);
    painter.rect_stroke(
        rect,
        3.0,
        egui::Stroke::new(1.0, egui::Color32::from_rgb(43, 55, 71)),
        egui::StrokeKind::Inside,
    );

    let frac = crate::audio::peak_db_normalized(peak_db);
    if frac > 0.0 {
        let warn_f = crate::audio::peak_db_normalized(crate::audio::WARN_DB);
        let peak_f = crate::audio::peak_db_normalized(crate::audio::PEAK_DB);
        let inner = rect.shrink(1.0);
        let x_at = |t: f32| inner.left() + inner.width() * t.clamp(0.0, 1.0);

        let segments = [
            (0.0, frac.min(warn_f), ACCENT),
            (warn_f, frac.min(peak_f), WARNING),
            (peak_f, frac, DANGER),
        ];
        for (a, b, color) in segments {
            if b > a {
                let seg = egui::Rect::from_min_max(
                    egui::pos2(x_at(a), inner.top()),
                    egui::pos2(x_at(b), inner.bottom()),
                );
                painter.rect_filled(seg, 2.0, color);
            }
        }
    }
    resp.on_hover_text(format!("Уровень сигнала: {peak_db:.1} дБ"));
}

/// Проверяет, подходит ли имя файла клипа под строку поиска (без учёта регистра).
fn clip_matches_filter(path: &std::path::Path, query: &str) -> bool {
    let q = query.trim();
    if q.is_empty() {
        return true;
    }
    file_name(path).to_lowercase().contains(&q.to_lowercase())
}

/// Снимает суффикс `.mp4` без учёта регистра.
fn strip_mp4_suffix_ci(s: &str) -> &str {
    if s.len() >= 4 && s[s.len() - 4..].eq_ignore_ascii_case(".mp4") {
        &s[..s.len() - 4]
    } else {
        s
    }
}

/// Является ли имя (до первой точки, без хвостовых пробелов) зарезервированным
/// именем устройства Windows (`CON`, `PRN`, `AUX`, `NUL`, `COM0`–`COM9`,
/// `LPT0`–`LPT9`, включая надстрочные `¹²³`, `CONIN$`, `CONOUT$`).
fn is_windows_reserved_name(stem: &str) -> bool {
    let base = stem.split('.').next().unwrap_or("").trim_end_matches(' ');
    if base.is_empty() {
        return false;
    }
    let upper = base.to_ascii_uppercase();
    if matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return true;
    }
    let rest = upper
        .strip_prefix("COM")
        .or_else(|| upper.strip_prefix("LPT"));
    if let Some(rest) = rest {
        let mut chars = rest.chars();
        if let (Some(ch), None) = (chars.next(), chars.next()) {
            return ch.is_ascii_digit() || matches!(ch, '\u{00B9}' | '\u{00B2}' | '\u{00B3}');
        }
    }
    false
}

/// Проверяет новое имя клипа с явным переключением правил Windows (удобно для
/// кроссплатформенных тестов).
fn validate_rename_target_for(
    old_path: &Path,
    raw_input: &str,
    windows_rules: bool,
) -> Result<PathBuf, String> {
    let trimmed = raw_input.trim();
    if trimmed.is_empty() {
        return Err("имя не может быть пустым".into());
    }
    let stem = strip_mp4_suffix_ci(trimmed).trim();
    if stem.is_empty() || stem == "." || stem == ".." {
        return Err("укажите корректное имя файла".into());
    }
    let bad_char = |c: char| {
        c.is_control()
            || matches!(
                c,
                '/' | '\\' | '\0' | '<' | '>' | ':' | '"' | '|' | '?' | '*'
            )
    };
    if stem.chars().any(bad_char) {
        return Err("имя содержит недопустимые символы".into());
    }
    if windows_rules {
        if stem.chars().all(|c| c == '.' || c == ' ') {
            return Err("укажите корректное имя файла".into());
        }
        if is_windows_reserved_name(stem) {
            return Err("имя зарезервировано системой Windows".into());
        }
    }

    let final_name = format!("{stem}.mp4");
    let target = old_path.with_file_name(&final_name);
    if target == old_path {
        return Ok(target);
    }

    let old_name = old_path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let is_case_only = old_name.to_lowercase() == final_name.to_lowercase();

    if windows_rules {
        // Смена только регистра того же самого файла на Windows разрешена.
        if !is_case_only {
            let final_lower = final_name.to_lowercase();
            if let Some(parent) = old_path.parent() {
                if let Ok(entries) = std::fs::read_dir(parent) {
                    for entry in entries.flatten() {
                        let name = entry.file_name();
                        let Some(name_str) = name.to_str() else {
                            continue;
                        };
                        let name_lower = name_str.to_lowercase();
                        if name_lower == final_lower && name_lower != old_name.to_lowercase() {
                            return Err("файл с таким именем уже существует".into());
                        }
                    }
                }
            }
            if std::fs::symlink_metadata(&target).is_ok() {
                return Err("файл с таким именем уже существует".into());
            }
        }
    } else if std::fs::symlink_metadata(&target).is_ok() {
        return Err("файл с таким именем уже существует".into());
    }
    Ok(target)
}

/// Проверяет новое имя клипа: сохраняет расширение `.mp4`, запрещает пути и
/// недопустимые символы, учитывает правила платформы и не даёт перезаписать
/// существующий файл.
fn validate_rename_target(old_path: &Path, raw_input: &str) -> Result<PathBuf, String> {
    validate_rename_target_for(old_path, raw_input, cfg!(windows))
}

/// Переименовывает файл без риска молча перезаписать существующий целевой файл
/// (устраняет TOCTOU между проверкой существования и `rename`).
fn rename_no_clobber(old_path: &Path, new_path: &Path) -> std::io::Result<()> {
    if old_path == new_path {
        return Ok(());
    }
    let old_name = old_path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let new_name = new_path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let same_dir = old_path.parent() == new_path.parent();
    let case_only = same_dir && old_name.to_lowercase() == new_name.to_lowercase();

    // На регистронезависимой ФС (Windows / casefold) переименование одного и
    // того же файла со сменой регистра безопасно выполняется через rename.
    if case_only {
        if cfg!(windows) {
            return std::fs::rename(old_path, new_path);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if let (Ok(m1), Ok(m2)) = (
                std::fs::symlink_metadata(old_path),
                std::fs::symlink_metadata(new_path),
            ) {
                if m1.dev() == m2.dev() && m1.ino() == m2.ino() {
                    return std::fs::rename(old_path, new_path);
                }
            }
        }
    }

    // Атомарная публикация без перезаписи: hard_link гарантированно вернёт
    // AlreadyExists, если целевой файл появился конкурентно.
    match std::fs::hard_link(old_path, new_path) {
        Ok(()) => {
            if let Err(e) = std::fs::remove_file(old_path) {
                let _ = std::fs::remove_file(new_path);
                return Err(e);
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(e),
        Err(e) if e.kind() == std::io::ErrorKind::Unsupported => {
            // Запасной путь для ФС без жёстких ссылок (например FAT32/exFAT).
            if std::fs::symlink_metadata(new_path).is_ok() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "target already exists",
                ));
            }
            std::fs::rename(old_path, new_path)
        }
        Err(e) => Err(e),
    }
}

/// «1 клип», «3 клипа», «11 клипов».
fn clips_count(n: usize) -> String {
    let word = match (n % 10, n % 100) {
        (_, 11..=14) => "клипов",
        (1, _) => "клип",
        (2..=4, _) => "клипа",
        _ => "клипов",
    };
    format!("{n} {word}")
}

/// Ограничивает `draft.save_seconds` сверху значением `draft.seconds` и
/// возвращает верхнюю границу ползунка «Сохранять последние».
fn clamp_save_seconds(draft: &mut Config) -> f64 {
    let max_save = draft.seconds.max(5.0);
    if draft.save_seconds > max_save {
        draft.save_seconds = max_save;
    }
    max_save
}

/// Команда для кнопки «копировать»: путь с пробелами берётся в кавычки.
fn save_command_line(exe: &str) -> String {
    if exe.chars().any(char::is_whitespace) {
        format!("\"{exe}\" --save")
    } else {
        format!("{exe} --save")
    }
}

fn file_name(p: &std::path::Path) -> String {
    p.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string()
}

const BACKGROUND: egui::Color32 = egui::Color32::from_rgb(15, 20, 29);
const SURFACE: egui::Color32 = egui::Color32::from_rgb(23, 30, 41);
const ACCENT: egui::Color32 = egui::Color32::from_rgb(99, 224, 193);
const MUTED: egui::Color32 = egui::Color32::from_rgb(159, 174, 192);
const WARNING: egui::Color32 = egui::Color32::from_rgb(244, 199, 112);
const DANGER: egui::Color32 = egui::Color32::from_rgb(255, 151, 155);

fn card() -> egui::Frame {
    egui::Frame::new()
        .fill(SURFACE)
        .corner_radius(12)
        .stroke(egui::Stroke::new(1.0, egui::Color32::from_rgb(43, 55, 71)))
        .inner_margin(14)
}

fn section_title(ui: &mut egui::Ui, title: &str) {
    ui.add_space(8.0);
    ui.label(egui::RichText::new(title).color(ACCENT).strong());
    ui.add_space(4.0);
}

fn configure_style(ctx: &egui::Context) {
    ctx.set_theme(egui::Theme::Dark);
    let mut style = (*ctx.style_of(egui::Theme::Dark)).clone();
    style.spacing.item_spacing = egui::vec2(10.0, 8.0);
    style.spacing.button_padding = egui::vec2(12.0, 7.0);
    style.spacing.interact_size.y = 30.0;
    style.spacing.slider_width = 160.0;
    style
        .text_styles
        .insert(egui::TextStyle::Body, egui::FontId::proportional(14.0));
    style
        .text_styles
        .insert(egui::TextStyle::Button, egui::FontId::proportional(14.0));
    style
        .text_styles
        .insert(egui::TextStyle::Heading, egui::FontId::proportional(22.0));
    let visuals = &mut style.visuals;
    visuals.panel_fill = BACKGROUND;
    visuals.window_fill = SURFACE;
    visuals.extreme_bg_color = BACKGROUND;
    visuals.weak_text_color = Some(MUTED);
    visuals.selection.bg_fill = egui::Color32::from_rgb(37, 94, 85);
    visuals.selection.stroke = egui::Stroke::new(1.0, ACCENT);
    visuals.hyperlink_color = ACCENT;
    for widget in [
        &mut visuals.widgets.inactive,
        &mut visuals.widgets.hovered,
        &mut visuals.widgets.active,
    ] {
        widget.corner_radius = egui::CornerRadius::same(7);
        widget.fg_stroke = egui::Stroke::new(1.0, egui::Color32::from_rgb(231, 238, 246));
    }
    visuals.widgets.inactive.bg_fill = egui::Color32::from_rgb(36, 47, 62);
    visuals.widgets.hovered.bg_fill = egui::Color32::from_rgb(49, 66, 82);
    visuals.widgets.active.bg_fill = egui::Color32::from_rgb(37, 94, 85);
    ctx.set_style_of(egui::Theme::Dark, style);
}

/// Текст выбранного пункта в `ComboBox` выбора аудиоустройства.
fn device_combo_label(selected: Option<&str>, devices: &[(String, String)]) -> String {
    match selected {
        None => "По умолчанию".into(),
        Some(id) => devices
            .iter()
            .find(|(dev_id, _)| dev_id == id)
            .map(|(_, name)| name.clone())
            .unwrap_or_else(|| format!("{id} (отключено)")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_app(shortcut: crate::shortcuts::ShortcutState, output: PathBuf) -> App {
        let cfg = Config {
            output,
            ..Config::default()
        };
        let (tx, rx) = mpsc::channel();
        App {
            draft: cfg.clone(),
            settings_tab: SettingsTab::Record,
            audio_devices: crate::audio::AudioDevices::default(),
            audio_devices_scanning: false,
            rec: Arc::new(Recorder::new(cfg, Some(crate::audio::AudioCodec::Aac))),
            service: Arc::new(CaptureService::inert()),
            shortcuts: Arc::new(Shortcuts::inert(shortcut)),
            clips: vec![Clip {
                path: PathBuf::from("/tmp/replay_2026-09-24_08-15-49.mp4"),
                size: 7_500_000,
                modified: std::time::SystemTime::UNIX_EPOCH,
                stamp: thumbs::ClipStamp {
                    size: 7_500_000,
                    modified_ns: 0,
                },
                thumb: None,
            }],
            clip_filter: String::new(),
            renaming: None,
            rename_focus: false,
            tx,
            rx,
            toast: None,
            pending_delete: None,
            saving: false,
            thumb_tasks: HashMap::new(),
            thumb_pool: None,
            last_scan: Instant::now(),
            scan_in_flight: false,
            rescan_queued: false,
            viewer: None,
            overlay: None,
            #[cfg(target_os = "linux")]
            tray: None,
            compact: false,
        }
    }

    /// Прогоняет несколько кадров окна заданного размера и возвращает
    /// ширину панели настроек. Кадров несколько: несжимаемая панель egui
    /// подстраивается под содержимое прошлого кадра и может «расползаться».
    fn settings_width(app: &mut App, ctx: &egui::Context, size: [f32; 2]) -> f32 {
        for _ in 0..8 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size.into())),
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| app.draw(ui));
            out.textures_delta.clear();
        }
        egui::containers::panel::PanelState::load(ctx, egui::Id::new("settings"))
            .map(|s| s.outer_rect.width())
            .unwrap_or(f32::NAN)
    }

    /// Регрессия: несжимаемая панель настроек раздувалась под самую широкую
    /// строку. На живой машине это была ошибка портала «An app id is
    /// required» в ряду хоткея — панель заняла ~900 px, библиотеку сжало.
    #[test]
    fn settings_panel_keeps_its_width() {
        use crate::shortcuts::ShortcutState;
        let tmp = std::env::temp_dir().join("replay-gui");
        let cases = [
            (
                "норма",
                ShortcutState {
                    registered: true,
                    ..Default::default()
                },
                tmp.clone(),
            ),
            (
                "ошибка портала",
                ShortcutState {
                    error: Some(
                        "не удалось создать сеанс хоткеев: Portal request failed: \
                         org.freedesktop.portal.Error.NotAllowed: An app id is required"
                            .into(),
                    ),
                    ..Default::default()
                },
                tmp.clone(),
            ),
            (
                "длинная привязка",
                ShortcutState {
                    registered: true,
                    trigger: Some("Ctrl+Alt+Shift+Meta+S, Ctrl+Alt+Shift+Meta+R".into()),
                    ..Default::default()
                },
                tmp.clone(),
            ),
            (
                "длинный путь",
                ShortcutState {
                    registered: true,
                    ..Default::default()
                },
                PathBuf::from("/home/user/Videos/replays/очень/длинный/путь/к/папке/с/клипами"),
            ),
        ];
        for (name, st, out) in cases {
            for tab in SettingsTab::ALL {
                for size in [[1130.0, 815.0], [760.0, 480.0], [1600.0, 900.0]] {
                    let ctx = egui::Context::default();
                    let mut app = test_app(st.clone(), out.clone());
                    app.settings_tab = tab;
                    let w = settings_width(&mut app, &ctx, size);
                    assert!(
                        w <= SETTINGS_WIDTH + 1.0,
                        "{name}, вкладка {tab:?}, окно {size:?}: панель настроек {w:.0} px вместо {SETTINGS_WIDTH}"
                    );
                }
            }
        }
    }

    /// Секция звука во всех режимах — включая VU-метр и отказ микрофона с
    /// длинной причиной — не раздувает панель настроек.
    #[test]
    fn audio_section_fits_in_every_mode() {
        use crate::audio::AudioSource;
        use crate::config::AudioMode;
        let tmp = std::env::temp_dir().join("replay-gui-audio");
        for mode in AudioMode::ALL {
            let ctx = egui::Context::default();
            let mut app = test_app(
                crate::shortcuts::ShortcutState {
                    registered: true,
                    ..Default::default()
                },
                tmp.clone(),
            );
            app.settings_tab = SettingsTab::Audio;
            app.draft.audio.set_mode(mode);
            let sys_meter = app.rec.meters.get(AudioSource::System);
            sys_meter.activate();
            sys_meter.record_peak(-6.0);
            app.rec.meters.get(AudioSource::Mic).fail(
                "Failed to connect: No such entity — очень длинная причина отказа \
                 микрофона, которая не должна растягивать панель"
                    .into(),
            );
            let w = settings_width(&mut app, &ctx, [1130.0, 815.0]);
            assert!(
                w <= SETTINGS_WIDTH + 1.0,
                "{mode:?}: панель настроек {w:.0} px вместо {SETTINGS_WIDTH}"
            );
        }
    }

    /// Просмотр битого клипа показывает ошибку, а не виснет и не падает;
    /// «К библиотеке» возвращает список.
    #[test]
    fn viewer_of_broken_clip_reports_error_and_closes() {
        gstreamer::init().unwrap();
        let dir = std::env::temp_dir().join(format!("replay-gui-view-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let broken = dir.join("replay_broken.mp4");
        std::fs::write(&broken, b"not an mp4 at all").unwrap();
        let ctx = egui::Context::default();
        let mut app = test_app(
            crate::shortcuts::ShortcutState {
                registered: true,
                ..Default::default()
            },
            dir.clone(),
        );
        app.viewer = Some(crate::player_view::PlayerView::open(&broken, &ctx));
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut text = String::new();
        while Instant::now() < deadline {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    [1130.0, 815.0].into(),
                )),
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| app.draw(ui));
            out.textures_delta.clear();
            text = format!("{:?}", out.shapes);
            if text.contains("Не открылся") {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(text.contains("Не открылся"), "нет сообщения об ошибке");
        assert!(app.viewer.is_some());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Раздел оверлея со всеми настройками не раздувает панель.
    #[test]
    fn overlay_section_fits() {
        let ctx = egui::Context::default();
        let mut app = test_app(
            crate::shortcuts::ShortcutState {
                registered: true,
                ..Default::default()
            },
            std::env::temp_dir().join("replay-gui-overlay"),
        );
        app.settings_tab = SettingsTab::Overlay;
        app.draft.overlay.enabled = true;
        app.draft.overlay.notify_on_save = true;
        let w = settings_width(&mut app, &ctx, [760.0, 480.0]);
        assert!(w <= SETTINGS_WIDTH + 1.0, "панель настроек {w:.0} px");
    }

    /// Футер с кнопками «Применить» / «Отменить» и предупреждением о
    /// несохранённых изменениях закреплён внизу панели и виден без прокрутки
    /// даже в компактном окне 760×480.
    #[test]
    fn settings_footer_is_pinned_in_compact_window() {
        let size = [760.0, 480.0];
        for tab in SettingsTab::ALL {
            let ctx = egui::Context::default();
            let mut app = test_app(
                crate::shortcuts::ShortcutState {
                    registered: true,
                    ..Default::default()
                },
                std::env::temp_dir().join("replay-gui-footer"),
            );
            app.settings_tab = tab;
            app.draft.seconds += 10.0;
            let mut shapes = Vec::new();
            for _ in 0..5 {
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size.into())),
                    ..Default::default()
                };
                let mut out = ctx.run_ui(input, |ui| app.draw(ui));
                out.textures_delta.clear();
                shapes = out.shapes;
            }
            let labels = ["Применить", "Отменить", "есть несохранённые изменения"];
            for label in labels {
                let rect = find_text(&shapes, label)
                    .unwrap_or_else(|| panic!("{tab:?}: не найдена надпись «{label}»"));
                assert!(
                    rect.bottom() <= size[1],
                    "{tab:?}: «{label}» ушла за нижний край окна (y={:.0} > {})",
                    rect.bottom(),
                    size[1]
                );
            }
        }
    }

    /// Ищет на кадре надпись `text` и возвращает её прямоугольник.
    fn find_text(shapes: &[egui::epaint::ClippedShape], text: &str) -> Option<egui::Rect> {
        fn walk(shape: &egui::Shape, text: &str) -> Option<egui::Rect> {
            match shape {
                egui::Shape::Text(t) if t.galley.job.text.contains(text) => {
                    Some(t.galley.rect.translate(t.pos.to_vec2()))
                }
                egui::Shape::Vec(v) => v.iter().find_map(|s| walk(s, text)),
                _ => None,
            }
        }
        shapes.iter().find_map(|c| walk(&c.shape, text))
    }

    /// Клип из одних IDR-кадров 64×64 — его декодирует любой H.264-декодер.
    fn tiny_clip(path: &std::path::Path) {
        const IDR: &[u8] = &[
            0x00, 0x00, 0x00, 0x01, 0x09, 0xF0, 0x00, 0x00, 0x00, 0x01, 0x27, 0x64, 0x00, 0x0A,
            0xAC, 0x56, 0x41, 0x09, 0xBF, 0xF0, 0x00, 0x10, 0x00, 0x11, 0x00, 0x00, 0x03, 0x00,
            0x01, 0x00, 0x00, 0x03, 0x00, 0x3C, 0x9D, 0xA0, 0x80, 0x42, 0x58, 0x00, 0x00, 0x00,
            0x01, 0x28, 0xEE, 0x3C, 0xB0, 0x00, 0x00, 0x00, 0x01, 0x25, 0xB8, 0x10, 0x06, 0x42,
            0x7F, 0xDE, 0x08, 0xE5, 0xF1, 0x03, 0xCD, 0xFF, 0x9B, 0x80, 0x3A, 0xDC, 0x95, 0xBE,
            0x3D, 0x1B, 0x16, 0x02, 0x62, 0xBA, 0xD8, 0x4C, 0xC5, 0xF0, 0xCA, 0xC6, 0xAC, 0x0B,
            0x7C,
        ];
        let frames: Vec<crate::ringbuf::Frame> = (0..90)
            .map(|i| crate::ringbuf::Frame::new(IDR, i * crate::ringbuf::NS / 30, true))
            .collect();
        crate::saver::write_clip(&frames, 30, path).unwrap();
    }

    /// Регрессия: в окне 1127×888 (не развёрнутом) кнопки обрезки уходили
    /// за нижний край просмотра, и до них было не добраться. В обычном
    /// окне они видны без прокрутки, в минимальном — достижимы прокруткой.
    #[test]
    fn viewer_controls_fit_a_windowed_app() {
        gstreamer::init().unwrap();
        let has_decoder = ["avdec_h264", "openh264dec", "vah264dec"]
            .into_iter()
            .any(|name| gstreamer::ElementFactory::find(name).is_some());
        if !has_decoder {
            return;
        }
        let dir = std::env::temp_dir().join(format!("replay-gui-fit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let clip = dir.join("replay_fit.mp4");
        tiny_clip(&clip);
        for (size, must_be_visible) in [([1127.0, 888.0], true), ([760.0, 480.0], false)] {
            let ctx = egui::Context::default();
            let mut app = test_app(
                crate::shortcuts::ShortcutState {
                    registered: true,
                    ..Default::default()
                },
                dir.clone(),
            );
            app.viewer = Some(crate::player_view::PlayerView::open(&clip, &ctx));
            let frame = |app: &mut App, scroll: f32| {
                let mut input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size.into())),
                    ..Default::default()
                };
                if scroll != 0.0 {
                    input.events.push(egui::Event::PointerMoved(egui::pos2(
                        size[0] - 200.0,
                        size[1] - 60.0,
                    )));
                    input.events.push(egui::Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Point,
                        delta: egui::vec2(0.0, scroll),
                        phase: egui::TouchPhase::Move,
                        modifiers: egui::Modifiers::NONE,
                    });
                }
                let mut out = ctx.run_ui(input, |ui| app.draw(ui));
                out.textures_delta.clear();
                out.shapes
            };
            // Ждём, пока плеер откроется и придёт первый кадр.
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut shapes = frame(&mut app, 0.0);
            while find_text(&shapes, "Играть").is_none() {
                assert!(Instant::now() < deadline, "{size:?}: просмотр не открылся");
                std::thread::sleep(Duration::from_millis(30));
                shapes = frame(&mut app, 0.0);
            }
            for _ in 0..4 {
                shapes = frame(&mut app, 0.0);
            }
            if !must_be_visible {
                for _ in 0..10 {
                    shapes = frame(&mut app, -400.0);
                }
            }
            let button = find_text(&shapes, "Сохранить фрагмент")
                .unwrap_or_else(|| panic!("{size:?}: «Сохранить фрагмент» не видна"));
            assert!(
                button.bottom() <= size[1],
                "{size:?}: «Сохранить фрагмент» на y={:.0} — за краем окна",
                button.bottom()
            );
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Длинное имя кодировщика в списке не раздувает панель настроек.
    #[test]
    fn long_encoder_label_is_truncated() {
        gstreamer::init().unwrap();
        let ctx = egui::Context::default();
        let mut app = test_app(
            crate::shortcuts::ShortcutState {
                registered: true,
                ..Default::default()
            },
            std::env::temp_dir().join("replay-gui-enc"),
        );
        let spec = crate::encoders::resolve_quick(&Config {
            encoder: crate::config::Encoder::Element("varenderD129h264lpenc".into()),
            ..Config::default()
        })
        .unwrap();
        app.rec.merge_discovery(crate::encoders::Discovery {
            probed: vec![crate::encoders::Probed {
                spec: spec.clone(),
                outcome: crate::encoders::ProbeOutcome::Works { millis: 1 },
            }],
            millis: 1,
        });
        app.rec.set_active_encoder(Some(spec), None);
        app.draft.encoder = crate::config::Encoder::Element("varenderD129h264lpenc".into());
        for size in [[1127.0, 888.0], [760.0, 480.0]] {
            let w = settings_width(&mut app, &ctx, size);
            assert!(
                w <= SETTINGS_WIDTH + 1.0,
                "{size:?}: панель настроек {w:.0} px"
            );
        }
    }

    /// Регрессия: на узкой панели кнопки карточки вылезали за правый край.
    #[test]
    fn clip_card_fits_a_narrow_panel() {
        let ctx = egui::Context::default();
        let clip = Clip {
            path: PathBuf::from("/tmp/replay_2026-09-24_08-15-49.mp4"),
            size: 7_500_000,
            modified: std::time::SystemTime::UNIX_EPOCH,
            stamp: thumbs::ClipStamp {
                size: 7_500_000,
                modified_ns: 0,
            },
            thumb: None,
        };
        // Как на живом скриншоте: панель библиотеки ~220 px, содержимое уже.
        let width = 190.0;
        let mut card = egui::Rect::NOTHING;
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                [width, 700.0].into(),
            )),
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let mut del = None;
                card = clip_row(ui, &clip, None, false, &mut del);
            });
        });
        out.textures_delta.clear();
        assert!(
            card.right() <= width,
            "карточка до x={:.0} при ширине окна {width}",
            card.right()
        );
    }

    #[test]
    fn clips_count_declines() {
        assert_eq!(clips_count(0), "0 клипов");
        assert_eq!(clips_count(1), "1 клип");
        assert_eq!(clips_count(3), "3 клипа");
        assert_eq!(clips_count(5), "5 клипов");
        assert_eq!(clips_count(11), "11 клипов");
        assert_eq!(clips_count(12), "12 клипов");
        assert_eq!(clips_count(21), "21 клип");
        assert_eq!(clips_count(104), "104 клипа");
    }

    /// Регрессия: карточка раздувалась на всю высоту окна, а превью
    /// оказывалось посреди пустоты, далеко под названием клипа.
    #[test]
    fn clip_card_hugs_its_thumbnail() {
        let ctx = egui::Context::default();
        let clip = Clip {
            path: PathBuf::from("/tmp/replay_2026-01-01_00-00-00.mp4"),
            size: 7_500_000,
            modified: std::time::SystemTime::UNIX_EPOCH,
            stamp: thumbs::ClipStamp {
                size: 7_500_000,
                modified_ns: 0,
            },
            thumb: None,
        };
        let mut card_rect = egui::Rect::NOTHING;
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                [900.0, 700.0].into(),
            )),
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let top = ui.cursor().min.y;
                let mut del = None;
                clip_row(ui, &clip, None, false, &mut del);
                card_rect = egui::Rect::from_min_max(
                    egui::pos2(0.0, top),
                    egui::pos2(900.0, ui.cursor().min.y),
                );
            });
        });
        out.textures_delta.clear();

        // Превью 90 px плюс поля и отступ — никак не пол-окна.
        assert!(
            card_rect.height() < THUMB_SIZE.y + 60.0,
            "карточка клипа высотой {:.0} px при превью {:.0} px",
            card_rect.height(),
            THUMB_SIZE.y
        );
    }

    #[test]
    fn save_command_line_quotes_paths_with_spaces() {
        assert_eq!(
            save_command_line("/usr/bin/replay-rs"),
            "/usr/bin/replay-rs --save"
        );
        assert_eq!(
            save_command_line(r"C:\Program Files\replay-rs\replay-rs.exe"),
            "\"C:\\Program Files\\replay-rs\\replay-rs.exe\" --save"
        );
    }

    #[test]
    fn shrinking_buffer_seconds_clamps_save_seconds() {
        let mut draft = Config {
            seconds: 60.0,
            save_seconds: 50.0,
            ..Config::default()
        };
        draft.seconds = 20.0;
        let max_save = clamp_save_seconds(&mut draft);
        assert_eq!(max_save, 20.0);
        assert_eq!(draft.save_seconds, 20.0);
    }

    #[test]
    fn clip_filter_matches_case_insensitively() {
        let p = PathBuf::from("/clips/Босс_Фаза2_2026.mp4");
        assert!(clip_matches_filter(&p, ""));
        assert!(clip_matches_filter(&p, "   "));
        assert!(clip_matches_filter(&p, "босс"));
        assert!(clip_matches_filter(&p, "ФАЗА2"));
        assert!(clip_matches_filter(&p, "2026.MP4"));
        assert!(!clip_matches_filter(&p, "clutch"));
    }

    #[test]
    fn validate_rename_target_checks_extension_chars_and_collisions() {
        let dir = std::env::temp_dir().join(format!("replay-gui-val-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("replay_a.mp4");
        let b = dir.join("replay_b.mp4");
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();

        assert_eq!(
            validate_rename_target(&a, "my_clutch").unwrap(),
            dir.join("my_clutch.mp4")
        );
        assert_eq!(
            validate_rename_target(&a, "  my_clutch.mp4  ").unwrap(),
            dir.join("my_clutch.mp4")
        );
        assert_eq!(
            validate_rename_target(&a, "my_clutch.Mp4").unwrap(),
            dir.join("my_clutch.mp4")
        );
        // То же самое имя допустимо (превратится в no-op).
        assert_eq!(validate_rename_target(&a, "replay_a").unwrap(), a);

        // Коллизия с существующим файлом запрещена.
        assert!(validate_rename_target(&a, "replay_b").is_err());
        assert!(validate_rename_target(&a, "replay_b.mp4").is_err());

        // Пустые, спец-имена и разделители пути запрещены.
        for bad in [
            "", "   ", ".mp4", ".", "..", "a/b", r"a\b", "bad:name", "a*b",
        ] {
            assert!(
                validate_rename_target(&a, bad).is_err(),
                "должно отклонить {bad:?}"
            );
        }

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn validate_rename_target_handles_windows_reserved_names_and_case_only_renames() {
        let dir = std::env::temp_dir().join(format!("replay-gui-winval-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("clip.mp4");
        let b = dir.join("Other.mp4");
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();

        // Windows-резервированные имена устройств (с регистром, расширениями и пробелами).
        for reserved in [
            "CON",
            "con",
            "PRN",
            "aux",
            "NUL",
            "nul.mp4",
            "CON.clip",
            "AUX .mp4",
            "COM0",
            "COM1",
            "com9",
            "LPT0",
            "lpt1",
            "LPT9.extra",
            "COM\u{00B9}",
            "LPT\u{00B2}",
            "CONIN$",
            "conout$",
        ] {
            assert!(
                validate_rename_target_for(&a, reserved, true).is_err(),
                "Windows-правила должны отклонить {reserved:?}"
            );
        }

        // На Unix (windows_rules=false) CON/NUL допустимы — лишних запретов нет.
        assert_eq!(
            validate_rename_target_for(&a, "CON", false).unwrap(),
            dir.join("CON.mp4")
        );
        assert_eq!(
            validate_rename_target_for(&a, "NUL", false).unwrap(),
            dir.join("NUL.mp4")
        );

        // Обычные имена, лишь начинающиеся с CON/COM, разрешены и на Windows.
        assert_eq!(
            validate_rename_target_for(&a, "console_clutch", true).unwrap(),
            dir.join("console_clutch.mp4")
        );
        assert_eq!(
            validate_rename_target_for(&a, "COM10", true).unwrap(),
            dir.join("COM10.mp4")
        );

        // Коллизия без учёта регистра с другим файлом запрещена по правилам Windows.
        assert!(validate_rename_target_for(&a, "other", true).is_err());
        assert!(validate_rename_target_for(&a, "OTHER.MP4", true).is_err());

        // Смена только регистра того же файла разрешена на обеих платформах!
        assert_eq!(
            validate_rename_target_for(&a, "Clip", true).unwrap(),
            dir.join("Clip.mp4")
        );
        assert_eq!(
            validate_rename_target_for(&a, "Clip", false).unwrap(),
            dir.join("Clip.mp4")
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn rename_no_clobber_refuses_to_overwrite_existing_target() {
        let dir = std::env::temp_dir().join(format!("replay-gui-nocl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("src.mp4");
        let existing = dir.join("existing.mp4");
        let fresh = dir.join("fresh.mp4");
        std::fs::write(&src, b"source-data").unwrap();
        std::fs::write(&existing, b"precious-data").unwrap();

        let err = rename_no_clobber(&src, &existing).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&src).unwrap(), b"source-data");
        assert_eq!(std::fs::read(&existing).unwrap(), b"precious-data");

        rename_no_clobber(&src, &fresh).unwrap();
        assert!(!src.exists());
        assert_eq!(std::fs::read(&fresh).unwrap(), b"source-data");

        // Смена только регистра того же файла работает.
        let upper = dir.join("Fresh.mp4");
        rename_no_clobber(&fresh, &upper).unwrap();
        assert_eq!(std::fs::read(&upper).unwrap(), b"source-data");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn rename_clip_moves_file_thumbnail_and_updates_registry() {
        let dir = std::env::temp_dir().join(format!("replay-gui-ren-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let old_clip = dir.join("replay_old.mp4");
        let taken = dir.join("taken.mp4");
        std::fs::write(&old_clip, b"video").unwrap();
        std::fs::write(&taken, b"other").unwrap();
        crate::saver::register_managed_clip(&old_clip).unwrap();

        let old_thumb = thumbs::thumb_path(&old_clip);
        std::fs::create_dir_all(old_thumb.parent().unwrap()).unwrap();
        std::fs::write(&old_thumb, b"jpeg").unwrap();

        let stamp = thumbs::ClipStamp::of_path(&old_clip).unwrap();
        let mut app = test_app(crate::shortcuts::ShortcutState::default(), dir.clone());
        app.clips = vec![Clip {
            path: old_clip.clone(),
            size: 5,
            modified: SystemTime::UNIX_EPOCH,
            stamp,
            thumb: Some(old_thumb.clone()),
        }];

        // Попытка перезаписать существующий файл отклоняется.
        app.rename_clip(&old_clip, "taken", None);
        assert!(old_clip.exists());
        assert_eq!(app.clips[0].path, old_clip);
        assert!(crate::saver::is_managed_clip(&old_clip));

        // Корректное переименование переносит файл, превью и запись в реестре.
        app.rename_clip(&old_clip, "highlight", None);
        let new_clip = dir.join("highlight.mp4");
        assert!(!old_clip.exists());
        assert!(new_clip.exists());
        assert_eq!(app.clips[0].path, new_clip);
        assert!(crate::saver::is_managed_clip(&new_clip));
        let new_thumb = app.clips[0].thumb.clone().expect("превью должно переехать");
        assert!(new_thumb.exists());
        assert!(!old_thumb.exists());

        // Удаление клипа убирает запись из реестра и состояние превью.
        app.delete_clip(&new_clip, None);
        assert!(!new_clip.exists());
        assert!(!crate::saver::is_managed_clip(&new_clip));
        assert!(!app.thumb_tasks.contains_key(&new_clip));

        thumbs::remove_thumb(&new_clip);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn thumb_state_machine_retries_transient_stops_on_permanent_and_cleans_stale() {
        let dir = std::env::temp_dir().join(format!("replay-gui-thumbsm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let clip_a = dir.join("a.mp4");
        let clip_b = dir.join("b.mp4");
        let orphan_thumb = dir.join("orphan.jpg");
        std::fs::write(&orphan_thumb, b"jpg").unwrap();

        let stamp1 = thumbs::ClipStamp {
            size: 100,
            modified_ns: 1000,
        };
        let stamp2 = thumbs::ClipStamp {
            size: 200,
            modified_ns: 2000,
        };

        let mut app = test_app(crate::shortcuts::ShortcutState::default(), dir.clone());
        app.clips = vec![
            Clip {
                path: clip_a.clone(),
                size: 100,
                modified: SystemTime::UNIX_EPOCH,
                stamp: stamp1,
                thumb: None,
            },
            Clip {
                path: clip_b.clone(),
                size: 100,
                modified: SystemTime::UNIX_EPOCH,
                stamp: stamp1,
                thumb: None,
            },
        ];

        let t0 = Instant::now();
        // 1) Transient ошибки получают backoff и ограничены THUMB_MAX_RETRIES.
        app.handle_thumb_event(
            thumbs::ThumbEvent::Started {
                clip: clip_a.clone(),
                stamp: Some(stamp1),
            },
            None,
            t0,
        );
        assert_eq!(app.thumb_tasks[&clip_a].state, ThumbState::Running);

        for attempt in 1..=THUMB_MAX_RETRIES {
            app.handle_thumb_event(
                thumbs::ThumbEvent::Done {
                    clip: clip_a.clone(),
                    stamp: Some(stamp1),
                    result: Err(thumbs::ThumbError::transient("файл ещё пишется")),
                },
                None,
                t0,
            );
            let entry = &app.thumb_tasks[&clip_a];
            assert_eq!(entry.attempts, attempt);
            match &entry.state {
                ThumbState::Failed {
                    kind, next_retry, ..
                } => {
                    assert_eq!(*kind, thumbs::ThumbErrorKind::Transient);
                    if attempt < THUMB_MAX_RETRIES {
                        assert!(
                            next_retry.is_some(),
                            "попытка {attempt} должна ждать повтор"
                        );
                    } else {
                        assert!(
                            next_retry.is_none(),
                            "после {THUMB_MAX_RETRIES} попыток повторы должны прекратиться"
                        );
                    }
                }
                other => panic!("неожиданное состояние: {other:?}"),
            }
        }

        // 2) Permanent ошибка НЕ повторяется, пока stamp не изменился.
        app.handle_thumb_event(
            thumbs::ThumbEvent::Done {
                clip: clip_b.clone(),
                stamp: Some(stamp1),
                result: Err(thumbs::ThumbError::permanent("битый файл")),
            },
            None,
            t0,
        );
        assert!(matches!(
            &app.thumb_tasks[&clip_b].state,
            ThumbState::Failed {
                kind: thumbs::ThumbErrorKind::Permanent,
                next_retry: None,
                ..
            }
        ));

        // При смене stamp (перезапись файла) запись сбрасывается.
        app.apply_scanned_clips(
            dir.clone(),
            vec![Clip {
                path: clip_b.clone(),
                size: 200,
                modified: SystemTime::UNIX_EPOCH,
                stamp: stamp2,
                thumb: None,
            }],
            None,
        );
        assert!(
            !app.thumb_tasks.contains_key(&clip_b),
            "устаревший Permanent должен сброситься при изменении файла"
        );
        assert!(
            !app.thumb_tasks.contains_key(&clip_a),
            "удалённый клип должен исчезнуть из thumb_tasks"
        );

        // 3) Опоздавший результат для удалённого клипа/старого stamp удаляет сиротское превью.
        app.handle_thumb_event(
            thumbs::ThumbEvent::Done {
                clip: clip_a.clone(),
                stamp: Some(stamp1),
                result: Ok(orphan_thumb.clone()),
            },
            None,
            t0,
        );
        assert!(
            !orphan_thumb.exists(),
            "сиротское превью от удалённого клипа должно быть удалено"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn background_scan_updates_clips_and_ignores_stale_dir() {
        let dir = std::env::temp_dir().join(format!("replay-gui-scan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let clip_path = dir.join("replay_bg.mp4");
        std::fs::write(&clip_path, b"12345").unwrap();

        let ctx = egui::Context::default();
        let mut app = test_app(crate::shortcuts::ShortcutState::default(), dir.clone());
        app.clips.clear();
        app.start_scan(None);

        let deadline = Instant::now() + Duration::from_secs(5);
        while app.clips.is_empty() && Instant::now() < deadline {
            app.drain_messages(&ctx);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(app.clips.len(), 1);
        assert_eq!(app.clips[0].path, clip_path);
        assert!(!app.scan_in_flight);

        // Устаревшее сообщение из другой папки не должно затирать текущий список.
        app.apply_scanned_clips(PathBuf::from("/nonexistent/other"), Vec::new(), None);
        assert_eq!(app.clips.len(), 1);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn device_combo_label_handles_default_known_and_disconnected() {
        let devices = vec![(
            "alsa_output.pci.analog-stereo.monitor".to_owned(),
            "Monitor of Built-in Audio".to_owned(),
        )];
        assert_eq!(device_combo_label(None, &devices), "По умолчанию");
        assert_eq!(
            device_combo_label(Some("alsa_output.pci.analog-stereo.monitor"), &devices),
            "Monitor of Built-in Audio"
        );
        assert_eq!(
            device_combo_label(Some("usb_headset_missing.monitor"), &devices),
            "usb_headset_missing.monitor (отключено)"
        );
    }

    /// Длинные названия найденных и отключённых аудиоустройств обрезаются
    /// и не растягивают панель настроек `SETTINGS_WIDTH`.
    #[test]
    fn long_audio_device_names_do_not_widen_settings_panel() {
        use crate::config::AudioMode;
        let tmp = std::env::temp_dir().join("replay-gui-audio-dev");
        let long_sys_id = "alsa_output.usb-Very_Long_Vendor_Name_Pro_Audio_Interface_32bit_384kHz-00.analog-surround-71.monitor";
        let long_sys_name = "Monitor of Very Long Vendor Name Pro Audio Interface 32-bit 384kHz Surround 7.1 Analog Output";
        let long_missing_mic = "{0.0.1.00000000}.{disconnected-extremely-long-microphone-device-identifier-that-must-be-truncated}";

        for mode in [
            AudioMode::SystemOnly,
            AudioMode::MicOnly,
            AudioMode::Separate,
        ] {
            for size in [[1130.0, 815.0], [760.0, 480.0]] {
                let ctx = egui::Context::default();
                let mut app = test_app(
                    crate::shortcuts::ShortcutState {
                        registered: true,
                        ..Default::default()
                    },
                    tmp.clone(),
                );
                app.settings_tab = SettingsTab::Audio;
                app.draft.audio.set_mode(mode);
                app.audio_devices.system = vec![(long_sys_id.into(), long_sys_name.into())];
                app.draft.audio.system_device = Some(long_sys_id.into());
                app.draft.audio.mic_device = Some(long_missing_mic.into());

                let w = settings_width(&mut app, &ctx, size);
                assert!(
                    w <= SETTINGS_WIDTH + 1.0,
                    "{mode:?}, {size:?}: панель настроек {w:.0} px вместо {SETTINGS_WIDTH}"
                );
            }
        }
    }
}
