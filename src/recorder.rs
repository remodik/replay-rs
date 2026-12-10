//! Склейка буфера и сохранения: снимок последних N секунд → mp4.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use anyhow::{Context, Result};

use crate::audio::{AudioCodec, AudioSource, SourceMeters, TrackKind};
use crate::config::Config;
use crate::encoders::{Discovery, EncoderSpec, VideoCodec};
use crate::pipeline::{SharedAudio, SharedBuffer};
use crate::ringbuf::{GopRingBuffer, Stats};
use crate::saver;

/// Запас звукового буфера сверх видеоокна.
///
/// Видео хранится целыми GOP'ами и потому тянется чуть дальше запрошенного
/// окна. Без запаса начало клипа осталось бы без звука.
fn audio_window(cfg: &Config) -> f64 {
    cfg.seconds + cfg.gop + 1.0
}

/// Сколько сохранение ждёт, пока звук догонит видео.
const AUDIO_CATCH_UP: std::time::Duration = std::time::Duration::from_millis(400);

/// Лимит звукового буфера в байтах — с двукратным запасом к битрейту.
fn audio_bytes(cfg: &Config) -> usize {
    let per_sec = cfg.audio.bitrate as usize * 1000 / 8;
    (per_sec as f64 * audio_window(cfg) * 2.0) as usize
}

/// Что известно о кодировщике видео: итоги обнаружения и чем пишем сейчас.
#[derive(Debug, Clone, Default)]
pub struct EncoderStatus {
    /// `None`, пока поток захвата не закончил обнаружение.
    pub discovery: Option<Arc<Discovery>>,
    /// Кодировщик текущего конвейера.
    pub active: Option<EncoderSpec>,
    /// Почему пишем не тем, что выбрано, — причина отката.
    pub note: Option<String>,
}

/// Пустые буферы под дорожки плана.
fn make_tracks(cfg: &Config, plan: &[crate::audio::TrackPlan]) -> Vec<SharedAudio> {
    plan.iter()
        .map(|t| SharedAudio::new(t.kind, audio_window(cfg), audio_bytes(cfg)))
        .collect()
}

/// Чем закончилась попытка сохранения.
///
/// Раньше всё это было `Option<PathBuf>`, и «буфер пуст» было не отличить от
/// «предыдущее сохранение ещё идёт» — окно показывало про пустой буфер, когда
/// на самом деле сохранение залипло.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveOutcome {
    Saved(PathBuf),
    /// В кольцевом буфере нет кадров: захват не идёт или только начался.
    BufferEmpty,
    /// Предыдущее сохранение ещё не закончилось.
    AlreadySaving,
}

/// Сбрасывает флаг сохранения, чем бы ни кончилось — ошибкой, ранним
/// возвратом или паникой. Иначе одно зависшее сохранение навсегда запирает
/// все последующие.
struct SavingGuard<'a>(&'a AtomicBool);

impl Drop for SavingGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Согласованное состояние одного поколения конвейера захвата.
///
/// Все поля поколения (видеокодек, fps, аудиокодек, звуковые буферы и флаг
/// закрытия поколения) обновляются атомарно под одной блокировкой, чтобы
/// сохранение никогда не смешивало данные разных поколений.
struct GenerationState {
    id: u64,
    video_codec: VideoCodec,
    fps: u32,
    audio_codec: Option<AudioCodec>,
    audio: Vec<SharedAudio>,
    /// Становится `true`, когда поколение завершено (перезапуск, пересборка,
    /// падение или остановка конвейера), чтобы `wait_for_audio` не ждал
    /// бессмысленно 400 мс.
    closed: Arc<AtomicBool>,
}

/// Зафиксированная дорожка звука в снимке сохранения: ссылка на буфер поколения
/// плюс уже снятый префикс кадров (защита от вытеснения во время `wait_for_audio`).
struct TrackSnapshot {
    track: SharedAudio,
    initial_frames: Vec<crate::ringbuf::Frame>,
    initial_caps: Option<String>,
}

/// Согласованный снимок одного поколения конвейера для сохранения.
struct SaveSnapshot {
    #[allow(dead_code)]
    generation_id: u64,
    frames: Vec<crate::ringbuf::Frame>,
    video_codec: VideoCodec,
    fps: u32,
    audio_tracks: Vec<TrackSnapshot>,
    closed: Arc<AtomicBool>,
}

/// Строгий глобальный порядок захвата блокировок `Recorder` (нарушать запрещено,
/// чтобы исключить deadlock):
/// 1. `cfg`
/// 2. `ring`
/// 3. `generation`
/// 4. `encoder`
/// 5. `track.buffer`
/// 6. `track.caps`
pub struct Recorder {
    /// GUI меняет настройки на ходу, поток захвата их читает.
    cfg: RwLock<Config>,
    pub ring: SharedBuffer,
    /// Текущее поколение конвейера (видеокодек, fps, аудиокодек и звуковые дорожки).
    generation: Mutex<GenerationState>,
    /// Состояние источников звука для GUI, трея и оверлея.
    pub meters: SourceMeters,
    /// Итоги обнаружения кодировщиков и тот, которым пишем сейчас.
    encoder: RwLock<EncoderStatus>,
    /// Второе одновременное сохранение пропускаем, а не ставим в очередь:
    /// хоткей легко нажать дважды.
    saving: AtomicBool,
    last_save: Mutex<Option<SaveRecord>>,
    last_rotation_warning: Mutex<Option<String>>,
    save_count: std::sync::atomic::AtomicU64,
    on_saved: Mutex<Vec<SaveHook>>,
}

type SaveHook = Box<dyn Fn(&SaveRecord) + Send + Sync>;

/// Чем кончилось завершённое сохранение (не «уже идёт»).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaveRecord {
    pub at: std::time::SystemTime,
    pub result: Result<PathBuf, String>,
}

impl Recorder {
    /// `codec` определяет вызывающий код: для этого нужен инициализированный
    /// GStreamer, а конструктор не должен этого втихую требовать. Поток
    /// захвата перевыбирает кодек при каждой пересборке конвейера.
    pub fn new(cfg: Config, codec: Option<AudioCodec>) -> Self {
        let ring = Arc::new(Mutex::new(GopRingBuffer::new(cfg.seconds, cfg.max_bytes())));
        let audio = match codec {
            Some(_) => make_tracks(&cfg, &cfg.audio.track_plan(&[])),
            None => Vec::new(),
        };
        let generation = GenerationState {
            id: 1,
            video_codec: VideoCodec::H264,
            fps: cfg.fps.max(1),
            audio_codec: codec,
            audio,
            closed: Arc::new(AtomicBool::new(false)),
        };
        Self {
            cfg: RwLock::new(cfg),
            ring,
            generation: Mutex::new(generation),
            meters: SourceMeters::default(),
            encoder: RwLock::new(EncoderStatus::default()),
            saving: AtomicBool::new(false),
            last_save: Mutex::new(None),
            last_rotation_warning: Mutex::new(None),
            save_count: std::sync::atomic::AtomicU64::new(0),
            on_saved: Mutex::new(Vec::new()),
        }
    }

    /// Что известно о кодировщике видео.
    pub fn encoder_status(&self) -> EncoderStatus {
        self.encoder
            .read()
            .expect("состояние кодировщика отравлено")
            .clone()
    }

    /// Добавляет результаты проверки к уже известным и возвращает итог.
    ///
    /// Проверки идут двумя потоками — нужный кодек сразу, остальные в
    /// фоне, — поэтому результаты сливаются, а не заменяют друг друга.
    pub fn merge_discovery(&self, fresh: Discovery) -> Arc<Discovery> {
        let mut st = self
            .encoder
            .write()
            .expect("состояние кодировщика отравлено");
        let mut merged = st.discovery.as_deref().cloned().unwrap_or_default();
        merged.millis += fresh.millis;
        for p in fresh.probed {
            let existing = merged
                .probed
                .iter_mut()
                .find(|q| q.spec.element == p.spec.element);
            match existing {
                Some(q) => *q = p,
                None => merged.probed.push(p),
            }
        }
        let merged = Arc::new(merged);
        st.discovery = Some(merged.clone());
        merged
    }

    /// Поток захвата сообщает, каким кодировщиком собран текущий конвейер.
    ///
    /// При сбросе (`None`) кодек и буферы уже накопленных кадров сохраняются,
    /// чтобы попытка сохранения после остановки/сбоя ремьюксировала их верно;
    /// при этом поколение помечается закрытым, чтобы `wait_for_audio` не ждал
    /// несуществующих новых кадров.
    pub fn set_active_encoder(&self, spec: Option<EncoderSpec>, note: Option<String>) {
        // Порядок блокировок: ring (2) → generation (3) → encoder (4).
        let _ring = self.ring.lock().expect("кольцевой буфер отравлен");
        {
            let mut gen = self
                .generation
                .lock()
                .expect("поколение конвейера отравлено");
            if let Some(s) = &spec {
                gen.video_codec = s.codec;
            } else {
                gen.closed.store(true, Ordering::Release);
            }
        }
        let mut st = self
            .encoder
            .write()
            .expect("состояние кодировщика отравлено");
        st.active = spec;
        st.note = note;
    }

    pub fn config(&self) -> Config {
        self.cfg.read().expect("конфиг отравлен").clone()
    }

    /// Кодек звука, которым пишет текущий конвейер.
    pub fn codec(&self) -> Option<AudioCodec> {
        self.generation
            .lock()
            .expect("поколение конвейера отравлено")
            .audio_codec
    }

    /// Дорожки текущего конвейера. Клонируются только `Arc`, не кадры.
    pub fn audio_tracks(&self) -> Vec<SharedAudio> {
        self.generation
            .lock()
            .expect("поколение конвейера отравлено")
            .audio
            .clone()
    }

    /// Забирает последнее предупреждение авторотации (например, если лимит папки
    /// не удалось соблюсти из-за защищённых клипов или повреждённого реестра).
    pub fn take_rotation_warning(&self) -> Option<String> {
        self.last_rotation_warning
            .lock()
            .expect("предупреждение авторотации отравлено")
            .take()
    }

    /// Готовит новые буферы дорожек под новое поколение конвейера и возвращает их.
    ///
    /// Старые `SharedAudio` не очищаются: если параллельно идёт сохранение
    /// предыдущего поколения, оно продолжает безопасно читать свои буферы.
    pub fn prepare_audio(
        &self,
        cfg: &Config,
        codec: Option<AudioCodec>,
        unavailable: &[AudioSource],
    ) -> Vec<SharedAudio> {
        let plan = match codec {
            Some(_) => cfg.audio.track_plan(unavailable),
            None => Vec::new(),
        };
        for source in AudioSource::ALL {
            let meter = self.meters.get(source);
            if plan.iter().any(|t| t.sources.contains(&source)) {
                meter.activate();
            } else if !unavailable.contains(&source) {
                // Отказ источника показываем, пока не попробуем открыть его снова.
                meter.deactivate();
                meter.clear_failure();
            }
        }
        // Порядок блокировок: cfg (1) → ring (2) → generation (3).
        let live = self.cfg.read().expect("конфиг отравлен");
        let _ring = self.ring.lock().expect("кольцевой буфер отравлен");
        let tracks = make_tracks(&live, &plan);
        let mut gen = self
            .generation
            .lock()
            .expect("поколение конвейера отравлено");
        gen.closed.store(true, Ordering::Release);
        gen.id = gen.id.wrapping_add(1);
        gen.fps = cfg.fps.max(1);
        gen.audio_codec = codec;
        gen.audio = tracks.clone();
        gen.closed = Arc::new(AtomicBool::new(false));
        drop(gen);
        drop(_ring);
        drop(live);
        tracks
    }

    /// Применяет новые настройки. Возвращает `true`, если для них нужно
    /// пересобрать конвейер захвата (fps, битрейт, GOP, кодировщик, размер).
    pub fn update_config(&self, new: Config) -> bool {
        // Порядок блокировок: cfg (1) → ring (2) → generation (3) → track.buffer (5).
        let mut guard = self.cfg.write().expect("конфиг отравлен");
        let restart = guard.needs_restart(&new);
        // Длина буфера и лимит по байтам применяются сразу, без перезапуска.
        if guard.seconds != new.seconds || guard.max_mb != new.max_mb {
            self.ring
                .lock()
                .expect("кольцевой буфер отравлен")
                .set_limits(new.seconds, new.max_bytes());
            let tracks = self
                .generation
                .lock()
                .expect("поколение конвейера отравлено")
                .audio
                .clone();
            for a in &tracks {
                a.buffer
                    .lock()
                    .expect("звуковой буфер отравлен")
                    .set_limits(audio_window(&new), audio_bytes(&new));
            }
        }
        *guard = new;
        restart
    }

    /// Сбрасывает буферы перед пересборкой конвейера, открывая новое поколение.
    ///
    /// Вместо очистки существующих `SharedAudio` (которые может читать активное
    /// сохранение) создаёт свежие пустые буферы и помечает старое поколение
    /// закрытым — гонка очистки аудио исключена.
    pub fn reset_buffers(&self) {
        // Порядок блокировок: cfg (1) → ring (2) → generation (3).
        let live = self.cfg.read().expect("конфиг отравлен");
        let mut ring = self.ring.lock().expect("кольцевой буфер отравлен");
        let mut gen = self
            .generation
            .lock()
            .expect("поколение конвейера отравлено");
        ring.clear();
        gen.closed.store(true, Ordering::Release);
        gen.id = gen.id.wrapping_add(1);
        gen.audio = gen
            .audio
            .iter()
            .map(|old| SharedAudio::new(old.kind, audio_window(&live), audio_bytes(&live)))
            .collect();
        gen.closed = Arc::new(AtomicBool::new(false));
    }

    /// Сколько звука накоплено в каждой дорожке.
    pub fn audio_stats(&self) -> Vec<(TrackKind, Stats)> {
        let tracks = self.audio_tracks();
        tracks
            .iter()
            .map(|a| {
                (
                    a.kind,
                    a.buffer.lock().expect("звуковой буфер отравлен").stats(),
                )
            })
            .collect()
    }

    pub fn stats(&self) -> Stats {
        self.ring.lock().expect("кольцевой буфер отравлен").stats()
    }

    /// Идёт ли сейчас сохранение. Нужно при выходе: оборванный мьюксинг
    /// оставляет в папке клип без moov.
    pub fn is_saving(&self) -> bool {
        self.saving.load(Ordering::Acquire)
    }

    /// Сохраняет последние `seconds` секунд (по умолчанию `save_seconds`).
    pub fn save(&self, seconds: Option<f64>) -> Result<SaveOutcome> {
        let already_saving = self
            .saving
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err();
        if already_saving {
            log::warn!("сохранение уже идёт");
            return Ok(SaveOutcome::AlreadySaving);
        }
        let result = {
            let _guard = SavingGuard(&self.saving);
            let cfg = self.config();
            self.save_inner(&cfg, seconds.unwrap_or(cfg.save_seconds))
        };
        let record = SaveRecord {
            at: std::time::SystemTime::now(),
            result: match &result {
                Ok(SaveOutcome::Saved(p)) => Ok(p.clone()),
                Ok(SaveOutcome::BufferEmpty) => Err("буфер пуст — запись ещё не идёт".into()),
                Ok(SaveOutcome::AlreadySaving) => unreachable!("отсечено выше"),
                Err(e) => Err(format!("{e:#}")),
            },
        };
        *self
            .last_save
            .lock()
            .expect("последнее сохранение отравлено") = Some(record.clone());
        self.save_count.fetch_add(1, Ordering::AcqRel);
        // Подписчики — уведомления и т. п. — не должны задерживать ответ.
        for f in self.on_saved.lock().expect("подписчики отравлены").iter() {
            f(&record);
        }
        result
    }

    /// Итог последнего сохранения — для оверлея и трея.
    pub fn last_save(&self) -> Option<SaveRecord> {
        self.last_save
            .lock()
            .expect("последнее сохранение отравлено")
            .clone()
    }

    /// Сколько сохранений завершилось: по изменению видно новое.
    pub fn save_count(&self) -> u64 {
        self.save_count.load(Ordering::Acquire)
    }

    /// Вызывается после каждого завершённого сохранения, в потоке сохранения.
    pub fn on_saved(&self, f: impl Fn(&SaveRecord) + Send + Sync + 'static) {
        self.on_saved
            .lock()
            .expect("подписчики отравлены")
            .push(Box::new(f));
    }

    /// Даёт звуку догнать видео перед добором хвоста.
    ///
    /// Выходит досрочно, если все дорожки дошли до `video_end` или поколение
    /// конвейера закрыто (перезапуск/падение/остановка), и ограничено `AUDIO_CATCH_UP`,
    /// чтобы отключённый или молчащий микрофон не подвешивал сохранение.
    fn wait_for_audio(&self, snap: &SaveSnapshot, video_end: i64) {
        let deadline = std::time::Instant::now() + AUDIO_CATCH_UP;
        loop {
            if snap.closed.load(Ordering::Acquire) {
                return;
            }
            let behind = snap.audio_tracks.iter().any(|ts| {
                let latest = ts
                    .track
                    .buffer
                    .lock()
                    .expect("звуковой буфер отравлен")
                    .last_pts()
                    .or_else(|| ts.initial_frames.last().map(|f| f.pts));
                latest.is_none_or(|last| last < video_end)
            });
            if !behind || std::time::Instant::now() >= deadline {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// Согласованно снимает видеокадры, метаданные поколения (`video_codec`,
    /// `fps`, `closed`, `audio_tracks`) и начальный префикс звука.
    ///
    /// Блокировки видео (`ring`) и поколения (`generation`) держатся минимальное
    /// время; копирования байтов кадров не происходит (`Frame.data` — `Arc<[u8]>`).
    fn snapshot_for_save(&self, seconds: f64) -> SaveSnapshot {
        // Порядок блокировок: ring (2) → generation (3), затем отпускаем обе
        // и снимаем начальный срез аудио под track.buffer (5) / track.caps (6).
        let (frames, generation_id, video_codec, fps, tracks, closed) = {
            let ring = self.ring.lock().expect("кольцевой буфер отравлен");
            let frames = ring.snapshot_last(seconds);
            let gen = self
                .generation
                .lock()
                .expect("поколение конвейера отравлено");
            (
                frames,
                gen.id,
                gen.video_codec,
                gen.fps,
                gen.audio.clone(),
                gen.closed.clone(),
            )
        };

        let audio_tracks = if frames.is_empty() {
            tracks
                .into_iter()
                .map(|track| TrackSnapshot {
                    track,
                    initial_frames: Vec::new(),
                    initial_caps: None,
                })
                .collect()
        } else {
            let first_pts = frames[0].pts;
            let last_pts = frames[frames.len() - 1].pts;
            tracks
                .into_iter()
                .map(|track| {
                    let initial_frames = track
                        .buffer
                        .lock()
                        .expect("звуковой буфер отравлен")
                        .snapshot_range(first_pts, last_pts);
                    let initial_caps = track.caps.lock().expect("caps звука отравлены").clone();
                    TrackSnapshot {
                        track,
                        initial_frames,
                        initial_caps,
                    }
                })
                .collect()
        };

        SaveSnapshot {
            generation_id,
            frames,
            video_codec,
            fps,
            audio_tracks,
            closed,
        }
    }

    /// Ждёт догоняющий хвост аудио и склеивает его с начальным срезом,
    /// защищая клип и от `reset_buffers`, и от вытеснения из кольцевого буфера.
    fn finalize_audio(
        &self,
        snap: &SaveSnapshot,
        first_pts: i64,
        last_pts: i64,
    ) -> Vec<(TrackKind, Vec<crate::ringbuf::Frame>, Option<String>)> {
        self.wait_for_audio(snap, last_pts);
        snap.audio_tracks
            .iter()
            .map(|ts| {
                let frames = {
                    let buf = ts.track.buffer.lock().expect("звуковой буфер отравлен");
                    if ts.initial_frames.is_empty() {
                        buf.snapshot_range(first_pts, last_pts)
                    } else {
                        let mut merged = ts.initial_frames.clone();
                        let after = merged.last().expect("непустой префикс").pts;
                        merged.extend(buf.snapshot_after(after, last_pts));
                        merged
                    }
                };
                let caps = ts
                    .initial_caps
                    .clone()
                    .or_else(|| ts.track.caps.lock().expect("caps звука отравлены").clone());
                (ts.track.kind, frames, caps)
            })
            .collect()
    }

    fn save_inner(&self, cfg: &Config, seconds: f64) -> Result<SaveOutcome> {
        let snap = self.snapshot_for_save(seconds);
        if snap.frames.is_empty() {
            log::warn!("буфер пуст — нечего сохранять");
            return Ok(SaveOutcome::BufferEmpty);
        }

        std::fs::create_dir_all(&cfg.output)
            .with_context(|| format!("не удалось создать {}", cfg.output.display()))?;
        let stamp = chrono::Local::now().format("%Y-%m-%d_%H-%M-%S").to_string();
        let out = saver::clip_path(&cfg.output, &stamp);

        // Звук режем по границам видеоклипа: часы у всех дорожек общие.
        let first_pts = snap.frames[0].pts;
        let last_pts = snap.frames[snap.frames.len() - 1].pts;
        let snapshots = self.finalize_audio(&snap, first_pts, last_pts);
        let mut tracks = Vec::with_capacity(snapshots.len());
        for (kind, f, caps) in &snapshots {
            match caps {
                Some(c) if !f.is_empty() => tracks.push(saver::AudioTrack { frames: f, caps: c }),
                _ => log::warn!("в дорожке «{}» нет кадров — сохраняю без неё", kind.label()),
            }
        }
        if tracks.is_empty() && cfg.audio.any_enabled() {
            log::warn!("звук включён, но в буферах нет кадров — сохраняю без звука");
        }

        saver::write_clip_as(snap.video_codec, &snap.frames, snap.fps, &tracks, &out)?;

        if let Err(e) = saver::register_managed_clip(&out) {
            log::warn!(
                "не удалось зарегистрировать клип {} в реестре: {e:#}",
                out.display()
            );
        }

        let dur = (last_pts - first_pts) as f64 / crate::ringbuf::NS as f64;
        let mb = std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0) as f64 / 1e6;
        log::info!(
            "сохранено: {} (~{dur:.1} с, {mb:.1} МБ, звуковых дорожек: {})",
            out.display(),
            tracks.len()
        );
        if cfg.max_clips_gb > 0.0 {
            let report = saver::enforce_clips_limit_report(&cfg.output, cfg.max_clips_gb, &out);
            *self
                .last_rotation_warning
                .lock()
                .expect("предупреждение авторотации отравлено") = report.warning;
        } else {
            *self
                .last_rotation_warning
                .lock()
                .expect("предупреждение авторотации отравлено") = None;
        }
        Ok(SaveOutcome::Saved(out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoders::{EncoderSpec, VideoCodec};
    use crate::ringbuf::{Frame, NS};
    use std::sync::Barrier;

    fn dummy_spec(element: &str, codec: VideoCodec) -> EncoderSpec {
        gstreamer::init().unwrap();
        let cfg = Config {
            encoder: crate::config::Encoder::Element(element.into()),
            video_codec: codec,
            ..Config::default()
        };
        crate::encoders::resolve_quick(&cfg).unwrap()
    }

    fn push_audio_frames(track: &SharedAudio, caps: &str, pts_list: &[i64], tag: u8) {
        *track.caps.lock().unwrap() = Some(caps.to_owned());
        let mut buf = track.buffer.lock().unwrap();
        for &pts in pts_list {
            buf.add(Frame::new(vec![tag; 16], pts, true));
        }
    }

    #[test]
    fn empty_buffer_is_distinguishable_from_busy() {
        assert_ne!(SaveOutcome::BufferEmpty, SaveOutcome::AlreadySaving);
    }

    #[test]
    fn saving_flag_resets_even_on_error() {
        let rec = Recorder::new(Config::default(), None);
        assert_eq!(rec.save(None).unwrap(), SaveOutcome::BufferEmpty);
        assert_eq!(rec.save(None).unwrap(), SaveOutcome::BufferEmpty);
        assert_eq!(rec.save_count(), 2);
        assert!(rec.last_save().unwrap().result.is_err());
        assert!(
            !rec.saving.load(Ordering::Acquire),
            "флаг сохранения залип — следующие попытки будут молча отвергаться"
        );
    }

    #[test]
    fn live_settings_apply_without_restart() {
        let rec = Recorder::new(Config::default(), None);
        let mut cfg = rec.config();
        cfg.seconds = 5.0;
        cfg.output = PathBuf::from("/tmp/other");
        cfg.max_clips_gb = 10.0;
        cfg.audio.system_volume = 0.7;
        cfg.audio.mic_volume = 1.4;
        assert!(
            !rec.update_config(cfg),
            "длина буфера, папка, лимит клипов и громкости меняются на лету"
        );
    }

    #[test]
    fn encoder_settings_require_restart() {
        let rec = Recorder::new(Config::default(), None);
        let mut cfg = rec.config();
        cfg.fps = 30;
        assert!(
            rec.update_config(cfg),
            "смена fps требует пересборки конвейера"
        );
    }

    #[test]
    fn shrinking_buffer_applies_to_ring_immediately() {
        let rec = Recorder::new(
            Config {
                seconds: 60.0,
                ..Config::default()
            },
            None,
        );
        let mut cfg = rec.config();
        cfg.seconds = 2.0;
        rec.update_config(cfg);
        let mut ring = rec.ring.lock().unwrap();
        for i in 0..600i64 {
            ring.add(Frame::new(vec![0u8; 10], i * (NS / 60), i % 60 == 0));
        }
        let span = ring.stats().nanos;
        assert!(span <= 3 * NS, "{span}");
    }

    #[test]
    fn save_snapshot_preserves_codec_fps_and_audio_contents_across_rebuild_and_reset() {
        let mut cfg = Config {
            fps: 30,
            ..Config::default()
        };
        cfg.audio.system = true;
        let rec = Recorder::new(cfg.clone(), Some(AudioCodec::Aac));

        // Поколение 1: H.265 / 30 fps / AAC с реальными кадрами и caps.
        rec.set_active_encoder(Some(dummy_spec("x265enc", VideoCodec::H265)), None);
        let orig_tracks = rec.prepare_audio(&cfg, Some(AudioCodec::Aac), &[]);
        {
            let mut ring = rec.ring.lock().unwrap();
            ring.add(Frame::new(vec![1, 2, 3], 0, true));
            ring.add(Frame::new(vec![4, 5, 6], NS, false));
        }
        push_audio_frames(
            &orig_tracks[0],
            "audio/mpeg,mpegversion=4",
            &[0, NS / 2, NS],
            0xA1,
        );

        let mut next_cfg = cfg.clone();
        next_cfg.fps = 120;
        rec.update_config(next_cfg.clone());

        let snap = rec.snapshot_for_save(10.0);
        assert_eq!(snap.video_codec, VideoCodec::H265);
        assert_eq!(snap.fps, 30);
        assert_eq!(snap.audio_tracks.len(), 1);
        assert!(Arc::ptr_eq(
            &snap.audio_tracks[0].track.buffer,
            &orig_tracks[0].buffer
        ));

        // Сброс и пересборка конвейера на AV1 / 120 fps / Opus.
        rec.reset_buffers();
        rec.set_active_encoder(Some(dummy_spec("svtav1enc", VideoCodec::Av1)), None);
        let new_tracks = rec.prepare_audio(&next_cfg, Some(AudioCodec::Opus), &[]);
        push_audio_frames(&new_tracks[0], "audio/x-opus", &[0, NS / 2], 0xB2);

        // Снимок сохранил не только Arc, но и всё содержимое и caps поколения 1!
        let finalized = rec.finalize_audio(&snap, 0, NS);
        assert_eq!(finalized.len(), 1);
        assert_eq!(finalized[0].1.len(), 3);
        assert!(finalized[0].1.iter().all(|f| f.data[0] == 0xA1));
        assert_eq!(finalized[0].2.as_deref(), Some("audio/mpeg,mpegversion=4"));
        assert!(!Arc::ptr_eq(
            &snap.audio_tracks[0].track.buffer,
            &new_tracks[0].buffer
        ));
    }

    #[test]
    fn concurrent_reset_and_restart_during_save_preserves_audio_without_mixing() {
        let mut cfg = Config {
            fps: 60,
            ..Config::default()
        };
        cfg.audio.system = true;
        cfg.audio.mic = true;
        cfg.audio.separate_tracks = true;
        let rec = Arc::new(Recorder::new(cfg.clone(), Some(AudioCodec::Aac)));
        rec.set_active_encoder(Some(dummy_spec("x264enc", VideoCodec::H264)), None);
        let tracks_g1 = rec.prepare_audio(&cfg, Some(AudioCodec::Aac), &[]);
        {
            let mut ring = rec.ring.lock().unwrap();
            ring.add(Frame::new(vec![1], 0, true));
            ring.add(Frame::new(vec![2], 2 * NS, false));
        }
        // Дорожки поколения 1 отстают от последнего видеокадра (до 1.5s из 2.0s).
        push_audio_frames(
            &tracks_g1[0],
            "audio/mpeg,rate=48000",
            &[0, NS / 2, NS, 3 * NS / 2],
            0x11,
        );
        push_audio_frames(
            &tracks_g1[1],
            "audio/mpeg,rate=48000",
            &[0, NS / 2, NS],
            0x22,
        );

        let snap_taken = Arc::new(Barrier::new(2));
        let restart_done = Arc::new(Barrier::new(2));

        let rec_saver = rec.clone();
        let b1_s = snap_taken.clone();
        let b2_s = restart_done.clone();
        let saver = std::thread::spawn(move || {
            let snap = rec_saver.snapshot_for_save(10.0);
            b1_s.wait();
            b2_s.wait();
            let t0 = std::time::Instant::now();
            let audio = rec_saver.finalize_audio(&snap, 0, 2 * NS);
            (snap.video_codec, snap.fps, audio, t0.elapsed())
        });

        snap_taken.wait();
        // Поток захвата перезапускается: меняет устройство, число дорожек (2 → 1),
        // видеокодек (H264 → H265) и fps (60 → 30), вызывает reset_buffers!
        rec.reset_buffers();
        let mut cfg2 = cfg.clone();
        cfg2.fps = 30;
        cfg2.audio.mic = false;
        cfg2.audio.separate_tracks = false;
        cfg2.audio.system_device = Some("new_device.monitor".into());
        rec.update_config(cfg2.clone());
        rec.set_active_encoder(Some(dummy_spec("x265enc", VideoCodec::H265)), None);
        let tracks_g2 = rec.prepare_audio(&cfg2, Some(AudioCodec::Opus), &[]);
        push_audio_frames(&tracks_g2[0], "audio/x-opus", &[0, NS, 2 * NS], 0x99);
        restart_done.wait();

        let (codec, fps, audio, elapsed) = saver.join().unwrap();
        assert_eq!(codec, VideoCodec::H264);
        assert_eq!(fps, 60);
        // Поколение 1 закрыто — wait_for_audio должен выйти сразу, без ожидания 400 мс.
        assert!(
            elapsed < std::time::Duration::from_millis(200),
            "wait_for_audio не вышел досрочно после закрытия поколения: {elapsed:?}"
        );
        // Обе дорожки поколения 1 сохранились целиком, без примеси 0x99 из поколения 2.
        assert_eq!(audio.len(), 2);
        assert_eq!(audio[0].1.len(), 4);
        assert!(audio[0].1.iter().all(|f| f.data[0] == 0x11));
        assert_eq!(audio[1].1.len(), 3);
        assert!(audio[1].1.iter().all(|f| f.data[0] == 0x22));
    }

    #[test]
    fn ring_buffer_eviction_and_limit_shrink_during_wait_do_not_drop_audio_prefix() {
        let mut cfg = Config {
            seconds: 10.0,
            fps: 60,
            ..Config::default()
        };
        cfg.audio.system = true;
        let rec = Arc::new(Recorder::new(cfg.clone(), Some(AudioCodec::Aac)));
        let tracks = rec.prepare_audio(&cfg, Some(AudioCodec::Aac), &[]);
        {
            let mut ring = rec.ring.lock().unwrap();
            ring.add(Frame::new(vec![1], 0, true));
            ring.add(Frame::new(vec![2], 5 * NS, false));
        }
        // Начальные кадры 0..4s (последняя секунда 4..5s ещё в пути).
        push_audio_frames(
            &tracks[0],
            "audio/mpeg",
            &[0, NS, 2 * NS, 3 * NS, 4 * NS],
            0x44,
        );

        let snap_taken = Arc::new(Barrier::new(2));
        let mutated = Arc::new(Barrier::new(2));

        let rec_s = rec.clone();
        let b1 = snap_taken.clone();
        let b2 = mutated.clone();
        let saver = std::thread::spawn(move || {
            let snap = rec_s.snapshot_for_save(10.0);
            b1.wait();
            b2.wait();
            rec_s.finalize_audio(&snap, 0, 5 * NS)
        });

        snap_taken.wait();
        // Пока сохранение ждёт хвост, пользователь ужимает буфер до 1 с и
        // прилетает догоняющий кадр 5s + более поздние кадры, вытесняющие 0..3s.
        let mut small = cfg.clone();
        small.seconds = 1.0;
        small.gop = 0.5;
        rec.update_config(small);
        push_audio_frames(&tracks[0], "audio/mpeg", &[5 * NS, 6 * NS, 8 * NS], 0x55);
        mutated.wait();

        let audio = saver.join().unwrap();
        let pts: Vec<i64> = audio[0].1.iter().map(|f| f.pts).collect();
        // Все кадры от 0 до 5s на месте, включая вытесненное начало 0..4s и добранный 5s!
        assert_eq!(pts, vec![0, NS, 2 * NS, 3 * NS, 4 * NS, 5 * NS]);
    }

    #[test]
    fn mic_disconnect_during_save_keeps_system_catchup_and_existing_mic_frames() {
        let mut cfg = Config {
            fps: 60,
            ..Config::default()
        };
        cfg.audio.system = true;
        cfg.audio.mic = true;
        cfg.audio.separate_tracks = true;
        let rec = Arc::new(Recorder::new(cfg.clone(), Some(AudioCodec::Aac)));
        let tracks = rec.prepare_audio(&cfg, Some(AudioCodec::Aac), &[]);
        {
            let mut ring = rec.ring.lock().unwrap();
            ring.add(Frame::new(vec![1], 0, true));
            ring.add(Frame::new(vec![2], 2 * NS, false));
        }
        push_audio_frames(&tracks[0], "audio/mpeg", &[0, NS], 0xAA);
        push_audio_frames(&tracks[1], "audio/mpeg", &[0, NS / 2], 0xBB);

        let snap_ready = Arc::new(Barrier::new(2));
        let rec_s = rec.clone();
        let b_s = snap_ready.clone();
        let saver = std::thread::spawn(move || {
            let snap = rec_s.snapshot_for_save(10.0);
            b_s.wait();
            rec_s.finalize_audio(&snap, 0, 2 * NS)
        });

        snap_ready.wait();
        // Системный звук догоняет до 2*NS, а микрофон отключился и больше не шлёт кадров.
        push_audio_frames(&tracks[0], "audio/mpeg", &[2 * NS], 0xAA);
        rec.meters
            .get(AudioSource::Mic)
            .fail("устройство отключено".into());

        let audio = saver.join().unwrap();
        assert_eq!(
            audio[0].1.iter().map(|f| f.pts).collect::<Vec<_>>(),
            vec![0, NS, 2 * NS]
        );
        assert_eq!(
            audio[1].1.iter().map(|f| f.pts).collect::<Vec<_>>(),
            vec![0, NS / 2]
        );
    }

    #[test]
    fn clearing_active_encoder_seals_generation_and_keeps_buffered_media() {
        let mut cfg = Config::default();
        cfg.audio.system = true;
        let rec = Recorder::new(cfg.clone(), Some(AudioCodec::Aac));
        rec.set_active_encoder(Some(dummy_spec("x265enc", VideoCodec::H265)), None);
        let tracks = rec.prepare_audio(&cfg, Some(AudioCodec::Aac), &[]);
        rec.ring
            .lock()
            .unwrap()
            .add(Frame::new(vec![1, 2, 3], 0, true));
        rec.ring
            .lock()
            .unwrap()
            .add(Frame::new(vec![4, 5, 6], NS, false));
        push_audio_frames(&tracks[0], "audio/mpeg", &[0, NS / 2], 0x77);

        // Падение/остановка конвейера: active=None, но буфер и кодек сохранны.
        rec.set_active_encoder(None, None);
        assert!(rec.encoder_status().active.is_none());

        let snap = rec.snapshot_for_save(10.0);
        assert_eq!(snap.video_codec, VideoCodec::H265);
        let t0 = std::time::Instant::now();
        let audio = rec.finalize_audio(&snap, 0, NS);
        assert!(
            t0.elapsed() < std::time::Duration::from_millis(150),
            "после падения конвейера ожидание звука должно завершаться сразу"
        );
        assert_eq!(audio[0].1.len(), 2);
    }

    #[test]
    fn sequential_restarts_never_mix_generations() {
        let mut cfg = Config::default();
        cfg.audio.system = true;
        let rec = Recorder::new(cfg.clone(), Some(AudioCodec::Aac));

        let mut snapshots = Vec::new();
        for gen_idx in 1u8..=4 {
            rec.reset_buffers();
            cfg.fps = 30 * u32::from(gen_idx);
            let tracks = rec.prepare_audio(&cfg, Some(AudioCodec::Aac), &[]);
            rec.ring
                .lock()
                .unwrap()
                .add(Frame::new(vec![gen_idx], 0, true));
            push_audio_frames(
                &tracks[0],
                &format!("audio/mpeg,gen={gen_idx}"),
                &[0, NS / 2],
                gen_idx,
            );
            snapshots.push((gen_idx, rec.snapshot_for_save(10.0)));
        }

        for (gen_idx, snap) in snapshots {
            assert_eq!(snap.fps, 30 * u32::from(gen_idx));
            assert_eq!(snap.frames[0].data[0], gen_idx);
            let audio = rec.finalize_audio(&snap, 0, NS);
            assert_eq!(audio[0].1.len(), 2);
            assert!(audio[0].1.iter().all(|f| f.data[0] == gen_idx));
            assert_eq!(
                audio[0].2.as_deref(),
                Some(format!("audio/mpeg,gen={gen_idx}").as_str())
            );
        }
    }
}
