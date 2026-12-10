//! Обрезка клипа в отдельный файл. Оригинал не трогается.
//!
//! Оба режима устроены одинаково: qtdemux читает файл, пробы на его
//! выходах отбрасывают всё вне диапазона, а `set_offset` сдвигает шкалу
//! так, что результат начинается с нуля. Все дорожки — видео и каждая
//! звуковая — идут в mp4mux в исходном порядке; дорожку, которую не на чем
//! пересобрать, мы не выбрасываем молча, а отказываемся резать.
//!
//! * Быстрый режим — без перекодирования. Начало выравнивается по ключевому
//!   кадру не позже запрошенного: иначе первые кадры не декодировать.
//!   Фактические границы возвращаются вызывающему.
//! * Точный режим — видео и звук перекодируются. Декодирование начинается
//!   с того же ключевого кадра, а кадры до начала диапазона выбрасываются
//!   уже после декодера. Звук начинается с первого звукового кадра не
//!   раньше начала — расхождение меньше длительности кадра (~21 мс), и
//!   синхронность сохраняется: шкала у дорожек общая.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{bail, Context, Result};
use gstreamer as gst;
use gstreamer::prelude::*;

use crate::audio::AudioCodec;
use crate::config::Config;
use crate::encoders::{Backend, EncoderSpec, VideoCodec};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrimMode {
    /// Без перекодирования, начало — по ключевому кадру.
    Fast,
    /// С перекодированием, начало — по кадру.
    Precise,
}

/// Пресет целевого размера файла при экспорте фрагмента.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SizePreset {
    /// Исходное качество (текущее поведение: выбор Быстро/Точно, исходный битрейт).
    #[default]
    Original,
    /// До 10 МБ — Discord.
    Mb10,
    /// До 25 МБ.
    Mb25,
}

impl SizePreset {
    pub const ALL: [SizePreset; 3] = [SizePreset::Original, SizePreset::Mb10, SizePreset::Mb25];

    pub fn label(self) -> &'static str {
        match self {
            SizePreset::Original => "Исходное качество",
            SizePreset::Mb10 => "До 10 МБ — Discord",
            SizePreset::Mb25 => "До 25 МБ",
        }
    }

    /// Целевой лимит размера файла в байтах (`None` для `Original`).
    pub fn target_bytes(self) -> Option<u64> {
        match self {
            SizePreset::Original => None,
            SizePreset::Mb10 => Some(10_000_000),
            SizePreset::Mb25 => Some(25_000_000),
        }
    }

    /// Целевой аудиобитрейт на дорожку для пресета, кбит/с.
    pub fn audio_bitrate_kbps(self) -> Option<u32> {
        match self {
            SizePreset::Original => None,
            SizePreset::Mb10 => Some(96),
            SizePreset::Mb25 => Some(128),
        }
    }
}

/// Минимальный видеобитрейт для первичного планирования пресета, кбит/с.
pub const MIN_VIDEO_BITRATE_KBPS: u32 = 300;
/// Максимальное число попыток уложить экспорт в заданный лимит размера.
pub const MAX_SIZE_ATTEMPTS: u32 = 4;
/// Минимальный видеобитрейт при повторных попытках сжатия (пол качества), кбит/с.
pub const MIN_RETRY_VIDEO_BITRATE_KBPS: u32 = 150;
/// Минимальный аудиобитрейт на дорожку при повторных попытках сжатия, кбит/с.
pub const MIN_RETRY_AUDIO_BITRATE_KBPS: u32 = 48;
/// Минимальная высота видео при ступенчатом снижении разрешения на повторах.
const MIN_RETRY_HEIGHT: u32 = 240;
/// Дополнительный запас при пересчёте битрейта после превышения лимита.
const RETRY_SAFETY_FACTOR: f64 = 0.88;
/// Доля целевого размера, отводимая под медиапотоки (~10% запаса на MP4 `moov` и VBR).
const BUDGET_OVERHEAD_FACTOR: f64 = 0.90;
/// Ниже этого видеобитрейта уменьшаем высоту до 720p (если исходник выше).
const SCALE_720_THRESHOLD_KBPS: u32 = 2500;
/// Ниже этого видеобитрейта уменьшаем высоту до 480p (если исходник выше) и предупреждаем.
const SCALE_480_THRESHOLD_KBPS: u32 = 1500;

/// Расчётные параметры экспорта для выбранного пресета размера.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExportBudget {
    /// Целевой видеобитрейт, кбит/с.
    pub video_bitrate_kbps: u32,
    /// Целевой аудиобитрейт на одну дорожку, кбит/с (`0`, если без звука или `Original`).
    pub audio_bitrate_kbps: u32,
    /// Целевой предел высоты (например `Some(720)` или `Some(480)`), если нужно масштабирование.
    pub max_height: Option<u32>,
    /// Фрагмент слишком длинный для выбранного лимита — качество будет заметно снижено.
    pub quality_warning: bool,
    /// Даже при минимальном видеобитрейте файл может превысить выбранный лимит.
    pub exceeds_limit: bool,
}

/// Рассчитывает видео-/аудиобитрейт и авто-масштабирование под целевой размер.
///
/// Чистая функция: закладывает ~10% запаса на контейнер MP4 (`moov`/заголовки)
/// и колебания VBR (`target_bytes * 0.90`), удерживает видеобитрейт в пределах
/// `[MIN_VIDEO_BITRATE_KBPS, max_video_bitrate_kbps]` и при нехватке битрейта
/// снижает высоту до 720p / 480p (только если исходник выше этого лимита).
pub fn plan_size_budget(
    preset: SizePreset,
    duration_secs: f64,
    source_height: Option<u32>,
    audio_tracks: usize,
    max_video_bitrate_kbps: u32,
) -> ExportBudget {
    let Some(target_bytes) = preset.target_bytes() else {
        return ExportBudget {
            video_bitrate_kbps: max_video_bitrate_kbps,
            audio_bitrate_kbps: 0,
            max_height: None,
            quality_warning: false,
            exceeds_limit: false,
        };
    };

    let dur = if duration_secs.is_finite() && duration_secs > 0.0 {
        duration_secs.max(0.1)
    } else {
        1.0
    };
    let usable_bytes = target_bytes as f64 * BUDGET_OVERHEAD_FACTOR;
    let total_kbps = (usable_bytes * 8.0) / (dur * 1000.0);

    let audio_bitrate_kbps = if audio_tracks == 0 {
        0
    } else {
        preset.audio_bitrate_kbps().unwrap_or(128)
    };
    let audio_total_kbps = audio_bitrate_kbps as f64 * audio_tracks as f64;
    let raw_video_kbps = total_kbps - audio_total_kbps;

    let max_vid = max_video_bitrate_kbps.max(MIN_VIDEO_BITRATE_KBPS);
    let exceeds_limit = raw_video_kbps < MIN_VIDEO_BITRATE_KBPS as f64;
    let video_bitrate_kbps = if raw_video_kbps <= MIN_VIDEO_BITRATE_KBPS as f64 {
        MIN_VIDEO_BITRATE_KBPS
    } else {
        (raw_video_kbps.floor() as u32).min(max_vid)
    };

    let desired_limit = if video_bitrate_kbps < SCALE_480_THRESHOLD_KBPS {
        Some(480)
    } else if video_bitrate_kbps < SCALE_720_THRESHOLD_KBPS {
        Some(720)
    } else {
        None
    };
    let max_height = desired_limit.filter(|&limit| source_height.is_none_or(|h| h > limit));
    let quality_warning = exceeds_limit || raw_video_kbps < SCALE_480_THRESHOLD_KBPS as f64;

    ExportBudget {
        video_bitrate_kbps,
        audio_bitrate_kbps,
        max_height,
        quality_warning,
        exceeds_limit,
    }
}

/// Вычисляет чётные `(width, height)` для уменьшения до `max_height` с
/// сохранением пропорций. Возвращает `None`, если исходник уже не выше лимита.
pub fn scaled_dimensions(src_w: u32, src_h: u32, max_height: u32) -> Option<(u32, u32)> {
    let limit = (max_height & !1).max(2);
    if src_w == 0 || src_h == 0 || src_h <= limit {
        return None;
    }
    let even_w =
        (((src_w as f64) * (limit as f64) / (src_h as f64) / 2.0).round() as u32 * 2).max(2);
    Some((even_w, limit))
}

/// Параметры сведения двух звуковых дорожек в одну при экспорте.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioMix {
    /// Громкость первой дорожки (системный звук), `0.0..=2.0`.
    pub track1_volume: f64,
    /// Громкость второй дорожки (микрофон), `0.0..=2.0`.
    pub track2_volume: f64,
}

impl Default for AudioMix {
    fn default() -> Self {
        Self {
            track1_volume: 1.0,
            track2_volume: 1.0,
        }
    }
}

impl AudioMix {
    /// Громкость дорожки по индексу (`0` — системный звук, `1` — микрофон).
    pub fn volume_for(&self, track_index: usize) -> f64 {
        let v = match track_index {
            0 => self.track1_volume,
            1 => self.track2_volume,
            _ => 1.0,
        };
        if v.is_finite() {
            v.clamp(0.0, 2.0)
        } else {
            1.0
        }
    }
}

#[derive(Debug, Clone)]
pub struct TrimRequest {
    pub input: PathBuf,
    pub output: PathBuf,
    pub start: gst::ClockTime,
    pub end: gst::ClockTime,
    pub mode: TrimMode,
    /// Битрейт видео при перекодировании, кбит/с.
    pub bitrate_kbps: u32,
    /// Битрейт звука при перекодировании, кбит/с (`0` — значение по умолчанию 128).
    pub audio_bitrate_kbps: u32,
    /// Кодировщик для точного режима. `None` — выбрать по кодеку исходника.
    pub encoder: Option<EncoderSpec>,
    /// Свести звуковые дорожки в одну с заданными громкостями.
    /// Работает при 2+ звуковых дорожках; при 0–1 дорожках игнорируется.
    pub mix_audio: Option<AudioMix>,
    /// Ограничение высоты видео при перекодировании (`TrimMode::Precise`).
    /// Применяется, только если исходник выше указанной высоты; пропорции и
    /// чётность сторон сохраняются.
    pub max_height: Option<u32>,
    /// Строгий лимит размера итогового файла в байтах (`None` для `SizePreset::Original`).
    ///
    /// Если задан, результат проверяется после записи `.part`; при превышении
    /// выполняются ограниченные повторные проходы с понижением битрейта и
    /// разрешения. Если уложиться невозможно, итоговый файл не публикуется.
    pub max_bytes: Option<u64>,
}

/// Фактический результат: границы могут отличаться от запрошенных.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrimOutcome {
    pub output: PathBuf,
    pub start: gst::ClockTime,
    pub end: gst::ClockTime,
    pub audio_tracks: usize,
}

/// Прогресс и отмена — разделяются между потоком экспорта и окном.
#[derive(Debug, Default)]
pub struct Progress {
    /// Сколько наносекунд диапазона уже обработано в текущей попытке.
    pub done_ns: AtomicU64,
    pub cancel: AtomicBool,
    /// Номер текущей попытки (1-индексация; 0 до запуска).
    pub attempt: AtomicU32,
    /// Максимальное число попыток (0 до запуска).
    pub max_attempts: AtomicU32,
}

impl Progress {
    /// Возвращает `(текущая_попытка, максимум_попыток)` с нижней границей `1`.
    pub fn attempt_info(&self) -> (u32, u32) {
        let cur = self.attempt.load(Ordering::Acquire).max(1);
        let max = self.max_attempts.load(Ordering::Acquire).max(cur);
        (cur, max)
    }
}

/// Имя файла результата рядом с оригиналом.
///
/// Начинается с `replay_`, чтобы недописанный `*.mp4.part` после падения
/// убрала уборка при старте (`saver::remove_stale_parts`).
pub fn output_path(input: &Path, start: gst::ClockTime, end: gst::ClockTime) -> PathBuf {
    let stem = input
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();
    let stem = if stem.starts_with("replay_") {
        stem
    } else {
        format!("replay_{stem}")
    };
    let mark = |t: gst::ClockTime| {
        let ms = t.mseconds();
        format!(
            "{}m{:02}.{}s",
            ms / 60_000,
            (ms / 1000) % 60,
            (ms % 1000) / 100
        )
    };
    let dir = input.parent().unwrap_or(Path::new("."));
    let base = format!("{stem}_cut_{}-{}", mark(start), mark(end));
    let mut out = dir.join(format!("{base}.mp4"));
    let mut n = 1;
    while out.exists() {
        out = dir.join(format!("{base}_{n}.mp4"));
        n += 1;
    }
    out
}

/// Парсер перед mp4mux для потока с такими caps.
fn parser_for(media: &str) -> Option<&'static str> {
    match media {
        "video/x-h264" => Some("h264parse"),
        "video/x-h265" => Some("h265parse"),
        "video/x-av1" => Some("av1parse"),
        "audio/mpeg" => Some("aacparse"),
        // opusparse есть не во всех сборках, а mp4mux принимает выход
        // qtdemux напрямую.
        "audio/x-opus" => Some("identity"),
        _ => None,
    }
}

fn video_codec(media: &str) -> Option<VideoCodec> {
    match media {
        "video/x-h264" => Some(VideoCodec::H264),
        "video/x-h265" => Some(VideoCodec::H265),
        "video/x-av1" => Some(VideoCodec::Av1),
        _ => None,
    }
}

fn audio_codec(media: &str) -> Option<AudioCodec> {
    match media {
        "audio/mpeg" => Some(AudioCodec::Aac),
        "audio/x-opus" => Some(AudioCodec::Opus),
        _ => None,
    }
}

/// Сколько ждать между проверками отмены.
const POLL: gst::ClockTime = gst::ClockTime::from_mseconds(100);
/// Сколько можно не получать данных, прежде чем счесть экспорт зависшим.
const STALL: std::time::Duration = std::time::Duration::from_secs(30);

/// Ограничивает `end` длительностью клипа и проверяет, что диапазон не пуст.
fn clamp_range(
    start: gst::ClockTime,
    end: gst::ClockTime,
    duration: Option<gst::ClockTime>,
) -> Result<gst::ClockTime> {
    let end = match duration {
        Some(d) => end.min(d),
        None => end,
    };
    if end <= start {
        bail!("конец диапазона раньше начала");
    }
    Ok(end)
}

/// Частота кадров и аудиобитрейт для точной обрезки с безопасным откатом.
fn resolve_precise_params(info: &crate::media::MediaInfo, req: &TrimRequest) -> (u32, u32) {
    let fps = info
        .video()
        .and_then(|v| v.fps)
        .filter(|&f| f > 0)
        .unwrap_or(60);
    let audio_bitrate = if req.audio_bitrate_kbps > 0 {
        req.audio_bitrate_kbps
    } else {
        128
    };
    (fps, audio_bitrate)
}

/// Детектор зависания: учитывает и прогресс внутри диапазона (`done_ns`), и
/// прохождение буферов при сканировании до ключевого кадра (`activity`).
struct StallWatch {
    last_done: u64,
    last_activity: u64,
    last_change: std::time::Instant,
}

impl StallWatch {
    fn new(now: std::time::Instant) -> Self {
        Self {
            last_done: 0,
            last_activity: 0,
            last_change: now,
        }
    }

    fn is_stalled(
        &mut self,
        done: u64,
        activity: u64,
        now: std::time::Instant,
        limit: std::time::Duration,
    ) -> bool {
        if done != self.last_done || activity != self.last_activity {
            self.last_done = done;
            self.last_activity = activity;
            self.last_change = now;
            false
        } else {
            now.saturating_duration_since(self.last_change) > limit
        }
    }
}

/// Ожидаемое число потоков (всего, звуковых) в результате обрезки.
fn expected_output_counts(info: &crate::media::MediaInfo, mix_active: bool) -> (usize, usize) {
    let in_audio = info.audio_count();
    if mix_active && in_audio >= 2 {
        (info.streams.len() - in_audio + 1, 1)
    } else {
        (info.streams.len(), in_audio)
    }
}

/// Индекс звуковой дорожки по имени пэда `qtdemux` (`audio_0` → `0`, `audio_1` → `1`).
fn audio_track_index(pad_name: &str, fallback: usize) -> usize {
    pad_name
        .strip_prefix("audio_")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(fallback)
}

/// Аудиокодек для сведения дорожек: предпочитаем кодек первой дорожки исходника,
/// иначе любой доступный (AAC или Opus).
fn resolve_mix_codec(info: &crate::media::MediaInfo) -> Result<AudioCodec> {
    let preferred = info
        .streams
        .iter()
        .filter(|s| s.is_audio())
        .find_map(|s| audio_codec(&s.media));
    let pref = match preferred {
        Some(AudioCodec::Aac) => crate::audio::CodecPreference::Aac,
        Some(AudioCodec::Opus) => crate::audio::CodecPreference::Opus,
        None => crate::audio::CodecPreference::Auto,
    };
    crate::audio::choose_codec(pref)
        .codec()
        .or_else(|| crate::audio::choose_codec(crate::audio::CodecPreference::Auto).codec())
        .context("для сведения звуковых дорожек нужен avenc_aac или opusenc")
}

/// Параметры одной попытки перекодирования под лимит размера.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryParams {
    pub video_bitrate_kbps: u32,
    pub audio_bitrate_kbps: u32,
    pub max_height: Option<u32>,
}

/// Подбирает параметры для следующей попытки сжатия после превышения `max_bytes`.
///
/// Возвращает `None`, если файл уже укладывается в лимит либо достигнут пол
/// качества (видеобитрейт, аудиобитрейт и разрешение дальше снижать нельзя).
pub fn adjust_retry_params(
    current: RetryParams,
    actual_bytes: u64,
    max_bytes: u64,
    duration_secs: f64,
    source_height: Option<u32>,
    out_audio_tracks: usize,
) -> Option<RetryParams> {
    if actual_bytes <= max_bytes {
        return None;
    }

    let ratio =
        ((max_bytes as f64 / actual_bytes.max(1) as f64) * RETRY_SAFETY_FACTOR).clamp(0.15, 0.90);

    let audio_bitrate_kbps = if out_audio_tracks == 0 {
        0
    } else if current.video_bitrate_kbps <= 600 || ratio < 0.75 {
        if current.audio_bitrate_kbps > 96 {
            96
        } else if current.audio_bitrate_kbps > 64 {
            64
        } else if current.audio_bitrate_kbps > MIN_RETRY_AUDIO_BITRATE_KBPS {
            MIN_RETRY_AUDIO_BITRATE_KBPS
        } else {
            current.audio_bitrate_kbps
        }
    } else {
        current.audio_bitrate_kbps
    };

    let dur = if duration_secs.is_finite() && duration_secs > 0.0 {
        duration_secs.max(0.1)
    } else {
        1.0
    };
    let scaled_vid = ((current.video_bitrate_kbps as f64) * ratio).floor() as u32;
    let total_budget_kbps = (max_bytes as f64 * 0.85 * 8.0) / (dur * 1000.0);
    let budget_vid = (total_budget_kbps - (audio_bitrate_kbps as f64 * out_audio_tracks as f64))
        .max(0.0)
        .floor() as u32;
    let mut video_bitrate_kbps = scaled_vid.min(budget_vid).max(MIN_RETRY_VIDEO_BITRATE_KBPS);
    if current.video_bitrate_kbps > MIN_RETRY_VIDEO_BITRATE_KBPS {
        video_bitrate_kbps = video_bitrate_kbps.min(current.video_bitrate_kbps.saturating_sub(1));
    } else {
        video_bitrate_kbps = current.video_bitrate_kbps.min(MIN_RETRY_VIDEO_BITRATE_KBPS);
    }

    let effective_h = match (current.max_height, source_height) {
        (Some(m), Some(s)) => Some(m.min(s)),
        (Some(m), None) => Some(m),
        (None, Some(s)) => Some(s),
        (None, None) => None,
    };
    let low_bitrate =
        video_bitrate_kbps <= 400 || current.video_bitrate_kbps <= MIN_RETRY_VIDEO_BITRATE_KBPS;
    let desired_h = if low_bitrate {
        match effective_h {
            Some(h) if h > 720 => Some(720),
            Some(h) if h > 480 => Some(480),
            Some(h) if h > 360 => Some(360),
            Some(h) if h > MIN_RETRY_HEIGHT => Some(MIN_RETRY_HEIGHT),
            _ => current.max_height,
        }
    } else if video_bitrate_kbps < SCALE_480_THRESHOLD_KBPS {
        source_height.is_none_or(|h| h > 480).then_some(480)
    } else if video_bitrate_kbps < SCALE_720_THRESHOLD_KBPS {
        source_height.is_none_or(|h| h > 720).then_some(720)
    } else {
        current.max_height
    };
    let max_height = match (current.max_height, desired_h) {
        (Some(c), Some(d)) => Some(c.min(d)),
        (Some(c), None) => Some(c),
        (None, d) => d.filter(|&limit| source_height.is_none_or(|h| h > limit)),
    };

    let next = RetryParams {
        video_bitrate_kbps,
        audio_bitrate_kbps,
        max_height,
    };
    (next != current).then_some(next)
}

fn format_bytes_human(bytes: u64) -> String {
    if bytes >= 1_000_000 {
        format!("{:.2} МБ", bytes as f64 / 1_000_000.0)
    } else if bytes >= 1_000 {
        format!("{:.1} КБ", bytes as f64 / 1_000.0)
    } else {
        format!("{bytes} Б")
    }
}

/// RAII-страж для временного `.part`: гарантированно удаляет его при ошибке,
/// отмене или панике, пока не будет явно снят после успешного `rename`.
struct PartGuard {
    path: PathBuf,
    armed: bool,
}

impl PartGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PartGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Режет клип. Блокирует поток — вызывать не из GUI.
pub fn trim(req: &TrimRequest, progress: &Arc<Progress>) -> Result<TrimOutcome> {
    if progress.cancel.load(Ordering::Acquire) {
        bail!("отменено");
    }
    if req.end <= req.start {
        bail!("конец диапазона раньше начала");
    }
    // Защищаем исходник и целевой путь от авторотации на всё время экспорта.
    let _input_guard = crate::saver::protect_clip(&req.input);
    let _output_guard = crate::saver::protect_clip(&req.output);

    let info = crate::media::probe(&req.input)?;
    let video = info.video().context("в клипе нет видео")?.clone();
    for s in &info.streams {
        if parser_for(&s.media).is_none() {
            // Молча выбросить дорожку нельзя — лучше отказаться.
            bail!("не умею пересобрать поток {} ({})", s.pad, s.media);
        }
    }
    let end = clamp_range(req.start, req.end, info.duration)?;
    // Ограничение размера всегда требует перекодирования с управлением битрейтом.
    let effective_mode = if req.max_bytes.is_some() {
        TrimMode::Precise
    } else {
        req.mode
    };
    // С ключевого кадра начинается и быстрый режим, и декодирование точного.
    let key = crate::media::keyframe_at_or_before(&req.input, req.start)?;
    let start = match effective_mode {
        TrimMode::Fast => key,
        TrimMode::Precise => req.start,
    };

    let mix_req = req.mix_audio.as_ref().filter(|_| info.audio_count() >= 2);
    let mix_plan = match mix_req {
        Some(mix) => Some((mix, resolve_mix_codec(&info)?)),
        None => None,
    };

    let venc = match effective_mode {
        TrimMode::Fast => None,
        TrimMode::Precise => {
            let codec = video_codec(&video.media).context("неизвестный видеокодек")?;
            let need_bitrate = req.max_bytes.is_some();
            let spec = match &req.encoder {
                Some(s) if s.codec == codec && (!need_bitrate || s.supports_bitrate_control()) => {
                    Some(s.clone())
                }
                _ if need_bitrate => crate::encoders::resolve_bitrate_controlled(codec),
                // Автовыбор под кодек исходника явно: значение по умолчанию
                // на Windows — x264enc, то есть H.264 при любом исходнике.
                _ => crate::encoders::resolve_quick(&Config {
                    encoder: crate::config::Encoder::Auto,
                    video_codec: codec,
                    ..Config::default()
                }),
            };
            let err_msg = if need_bitrate {
                format!("нет кодировщика {} с управлением битрейтом", codec.label())
            } else {
                format!("нет кодировщика {}", codec.label())
            };
            let spec = spec.context(err_msg)?;
            // Media Foundation can overshoot tight targets even in CBR mode.
            // Keep normal exports on the selected encoder and prefer x264 for
            // this bounded H.264 export when the plugin is installed.
            let spec = if need_bitrate
                && spec.backend == Backend::MediaFoundation
                && codec == VideoCodec::H264
                && gst::ElementFactory::find("x264enc").is_some()
            {
                crate::encoders::resolve_quick(&Config {
                    encoder: crate::config::Encoder::Element("x264enc".into()),
                    video_codec: codec,
                    ..Config::default()
                })
                .unwrap_or(spec)
            } else {
                spec
            };
            Some(spec)
        }
    };
    if effective_mode == TrimMode::Precise && mix_plan.is_none() {
        for s in info.streams.iter().filter(|s| s.is_audio()) {
            let c = audio_codec(&s.media).context("неизвестный аудиокодек")?;
            let name = match c {
                AudioCodec::Aac => "avenc_aac",
                AudioCodec::Opus => "opusenc",
            };
            if gst::ElementFactory::find(name).is_none() {
                bail!("для точной обрезки нужен {name}");
            }
        }
    }

    let (expected_streams, expected_audio) = expected_output_counts(&info, mix_plan.is_some());
    let max_attempts = if req.max_bytes.is_some() {
        MAX_SIZE_ATTEMPTS
    } else {
        1
    };
    progress.max_attempts.store(max_attempts, Ordering::Release);

    let duration_secs =
        end.nseconds().saturating_sub(start.nseconds()) as f64 / crate::ringbuf::NS as f64;
    let initial_audio = if expected_audio == 0 {
        0
    } else if req.audio_bitrate_kbps > 0 {
        req.audio_bitrate_kbps
    } else {
        128
    };
    let mut params = RetryParams {
        video_bitrate_kbps: req.bitrate_kbps.max(MIN_RETRY_VIDEO_BITRATE_KBPS),
        audio_bitrate_kbps: initial_audio,
        max_height: req.max_height,
    };

    let part = crate::saver::part_path(&req.output);
    let mut part_guard = PartGuard::new(part.clone());

    for attempt in 1..=max_attempts {
        if progress.cancel.load(Ordering::Acquire) {
            bail!("отменено");
        }
        progress.attempt.store(attempt, Ordering::Release);
        progress.done_ns.store(0, Ordering::Release);
        let _ = std::fs::remove_file(&part);

        let mut attempt_req = req.clone();
        attempt_req.mode = effective_mode;
        attempt_req.bitrate_kbps = params.video_bitrate_kbps;
        attempt_req.audio_bitrate_kbps = params.audio_bitrate_kbps;
        attempt_req.max_height = params.max_height;

        run(
            &attempt_req,
            &info,
            key,
            start,
            end,
            venc.as_ref(),
            mix_plan,
            &part,
            progress,
        )?;

        // Проверяем результат, а не верим конвейеру: число дорожек совпадает с ожидаемым.
        let got = crate::media::probe(&part).context("результат не читается")?;
        if got.streams.len() != expected_streams || got.audio_count() != expected_audio {
            bail!(
                "в результате {} потоков (звуковых: {}) вместо {} (звуковых: {})",
                got.streams.len(),
                got.audio_count(),
                expected_streams,
                expected_audio
            );
        }

        if let Some(max_bytes) = req.max_bytes {
            let actual_bytes = std::fs::metadata(&part)
                .context("не удалось узнать размер результата")?
                .len();
            if actual_bytes <= max_bytes {
                break;
            }
            let _ = std::fs::remove_file(&part);
            if attempt == max_attempts {
                bail!(
                    "не удалось уложить экспорт в лимит {} за {} попыток (получилось {}): \
                     сократите фрагмент или выберите другой пресет",
                    format_bytes_human(max_bytes),
                    max_attempts,
                    format_bytes_human(actual_bytes),
                );
            }
            match adjust_retry_params(
                params,
                actual_bytes,
                max_bytes,
                duration_secs,
                video.height,
                expected_audio,
            ) {
                Some(next) => params = next,
                None => {
                    bail!(
                        "не удалось уложить экспорт в лимит {} (получилось {} даже на минимальных настройках): \
                         сократите фрагмент или выберите другой пресет",
                        format_bytes_human(max_bytes),
                        format_bytes_human(actual_bytes),
                    );
                }
            }
        } else {
            break;
        }
    }

    if progress.cancel.load(Ordering::Acquire) {
        bail!("отменено");
    }
    std::fs::rename(&part, &req.output)
        .with_context(|| format!("не удалось записать {}", req.output.display()))?;
    part_guard.disarm();
    if let Err(e) = crate::saver::register_managed_clip(&req.output) {
        eprintln!(
            "replay-rs: не удалось зарегистрировать экспорт {}: {e:#}",
            req.output.display()
        );
    }
    Ok(TrimOutcome {
        output: req.output.clone(),
        start,
        end,
        audio_tracks: expected_audio,
    })
}

/// Строит и крутит конвейер обрезки до EOS, ошибки или отмены.
#[allow(clippy::too_many_arguments)]
fn run(
    req: &TrimRequest,
    info: &crate::media::MediaInfo,
    key: gst::ClockTime,
    start: gst::ClockTime,
    end: gst::ClockTime,
    venc: Option<&EncoderSpec>,
    mix_plan: Option<(&AudioMix, AudioCodec)>,
    part: &Path,
    progress: &Arc<Progress>,
) -> Result<()> {
    let pipeline = gst::Pipeline::new();
    let src = gst::ElementFactory::make("filesrc").build()?;
    crate::platform::set_location(&src, &req.input)?;
    let demux = gst::ElementFactory::make("qtdemux").build()?;
    let mux = gst::ElementFactory::make("mp4mux")
        .property("faststart", true)
        .build()?;
    let sink = gst::ElementFactory::make("filesink").build()?;
    crate::platform::set_location(&sink, part)?;
    pipeline.add_many([&src, &demux, &mux, &sink])?;
    src.link(&demux)?;
    mux.link(&sink)?;

    let failure: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let linked = Arc::new(AtomicUsize::new(0));
    let activity = Arc::new(AtomicU64::new(0));
    let (fps, audio_bitrate) = resolve_precise_params(info, req);
    let cfg = Config {
        bitrate: req.bitrate_kbps.max(MIN_RETRY_VIDEO_BITRATE_KBPS),
        fps,
        gop: 1.0,
        ..Config::default()
    };
    let target_size = req.max_height.and_then(|mh| {
        let v = info.video()?;
        scaled_dimensions(v.width?, v.height?, mh)
    });

    // При сведении дорожек заранее собираем общую выходную ветку:
    // audiomixer → audioconvert → audioresample → stereo 48 кГц → кодек → mp4mux.
    // Входные пэды микшера запрашиваем до PLAYING, чтобы audiomixer дождался
    // всех дорожек и не отправил преждевременный EOS.
    let mix_state = match mix_plan {
        Some((mix, mix_codec)) => {
            let amix = gst::ElementFactory::make("audiomixer")
                .name("amix")
                .build()
                .context("нет audiomixer (gst-plugins-base)")?;
            let enc_chain = match mix_codec.parser() {
                Some(p) => format!("{} ! {p}", mix_codec.encoder_desc(audio_bitrate)),
                None => mix_codec.encoder_desc(audio_bitrate),
            };
            let out_desc = format!(
                "audioconvert name=in ! audioresample ! audio/x-raw,channels=2,rate=48000 \
                 ! {enc_chain} ! queue name=out"
            );
            let mix_out = gst::parse::bin_from_description(&out_desc, false)
                .with_context(|| format!("не собрать выход сведения звука: {out_desc}"))?;
            let in_pad = mix_out
                .by_name("in")
                .and_then(|e| e.static_pad("sink"))
                .context("нет входа ветки сведения")?;
            mix_out.add_pad(&gst::GhostPad::with_target(&in_pad)?)?;
            let out_pad = mix_out
                .by_name("out")
                .and_then(|e| e.static_pad("src"))
                .context("нет выхода ветки сведения")?;
            mix_out.add_pad(&gst::GhostPad::with_target(&out_pad)?)?;

            pipeline.add_many([&amix, mix_out.upcast_ref()])?;
            amix.link(&mix_out)
                .context("audiomixer не подключился к кодировщику")?;
            // Запрашиваем video_%u раньше audio_%u, чтобы в выходном MP4
            // видеодорожка всегда шла первой (track 1), как в обычных клипах.
            let mux_video = mux
                .request_pad_simple("video_%u")
                .context("mp4mux не дал видеопэд")?;
            let mux_audio = mux
                .request_pad_simple("audio_%u")
                .context("mp4mux не дал звуковой пэд")?;
            mix_out
                .static_pad("src")
                .context("нет выхода ветки сведения")?
                .link(&mux_audio)
                .context("сведённый звук не подключился к mp4mux")?;

            let mut pads = Vec::with_capacity(info.audio_count());
            for _ in 0..info.audio_count() {
                pads.push(Some(
                    amix.request_pad_simple("sink_%u")
                        .context("audiomixer не дал входной пэд")?,
                ));
            }
            Some(MixState {
                mix: mix.clone(),
                video_pad: Mutex::new(Some(mux_video)),
                pads: Mutex::new(pads),
                next_audio: AtomicUsize::new(0),
            })
        }
        None => None,
    };

    let ctx = Arc::new(StreamCtx {
        mode: req.mode,
        key: key.nseconds(),
        start: start.nseconds(),
        end: end.nseconds(),
        venc: venc.map(|s| {
            let mut desc = s.encoder_desc(&cfg);
            if req.max_bytes.is_some()
                && s.backend == Backend::MediaFoundation
                && s.codec == VideoCodec::H264
            {
                // mfh264enc defaults to unconstrained VBR, which can overshoot
                // the requested bitrate even on the final size-limit retry.
                desc.push_str(" rc-mode=cbr");
            }
            (s.convert_scaled(target_size), desc)
        }),
        audio_bitrate,
        mix_audio: mix_state,
        activity: activity.clone(),
    });

    let weak = pipeline.downgrade();
    let mux_ref = mux.clone();
    let (fail, link) = (failure.clone(), linked.clone());
    let prog = progress.clone();
    demux.connect_pad_added(move |_, pad| {
        let Some(pipeline) = weak.upgrade() else {
            return;
        };
        if let Err(e) = attach_stream(&pipeline, &mux_ref, pad, &ctx, &prog) {
            *fail.lock().expect("ошибка экспорта отравлена") = Some(format!("{e:#}"));
        } else {
            link.fetch_add(1, Ordering::AcqRel);
        }
    });

    pipeline
        .set_state(gst::State::Playing)
        .context("экспорт не запустился")?;
    let bus = pipeline.bus().context("нет шины")?;
    let mut watch = StallWatch::new(std::time::Instant::now());
    let outcome = loop {
        if progress.cancel.load(Ordering::Acquire) {
            break Err(anyhow::anyhow!("отменено"));
        }
        let failed = failure.lock().expect("ошибка экспорта отравлена").take();
        if let Some(e) = failed {
            break Err(anyhow::anyhow!(e));
        }
        let done = progress.done_ns.load(Ordering::Relaxed);
        let act = activity.load(Ordering::Relaxed);
        if watch.is_stalled(done, act, std::time::Instant::now(), STALL) {
            break Err(anyhow::anyhow!(
                "экспорт завис: нет данных {} с",
                STALL.as_secs()
            ));
        }
        let Some(msg) =
            bus.timed_pop_filtered(POLL, &[gst::MessageType::Eos, gst::MessageType::Error])
        else {
            continue;
        };
        match msg.view() {
            gst::MessageView::Eos(_) => break Ok(()),
            gst::MessageView::Error(e) => {
                break Err(anyhow::anyhow!("{} ({:?})", e.error(), e.debug()))
            }
            _ => unreachable!("шина отфильтрована"),
        }
    };
    let _ = pipeline.set_state(gst::State::Null);
    outcome?;
    let n = linked.load(Ordering::Acquire);
    if n != info.streams.len() {
        bail!("подключено {n} потоков из {}", info.streams.len());
    }
    Ok(())
}

struct MixState {
    mix: AudioMix,
    /// Предзапрошенный видеопэд `mp4mux` (чтобы видео шло первой дорожкой).
    video_pad: Mutex<Option<gst::Pad>>,
    /// Предзапрошенные входные пэды `audiomixer` по индексу дорожки.
    pads: Mutex<Vec<Option<gst::Pad>>>,
    next_audio: AtomicUsize,
}

impl MixState {
    fn take_video_pad(&self) -> Option<gst::Pad> {
        self.video_pad
            .lock()
            .expect("видеопэд мультиплексора отравлен")
            .take()
    }

    fn take_pad(&self, track_index: usize) -> Result<gst::Pad> {
        let mut pads = self.pads.lock().expect("пэды микшера отравлены");
        if let Some(slot) = pads.get_mut(track_index) {
            if let Some(p) = slot.take() {
                return Ok(p);
            }
        }
        pads.iter_mut()
            .find_map(Option::take)
            .context("для звуковой дорожки не осталось входного пэда audiomixer")
    }
}

/// Параметры, общие для всех потоков одного экспорта.
struct StreamCtx {
    mode: TrimMode,
    key: u64,
    start: u64,
    end: u64,
    /// Преобразование и кодировщик видео для точного режима.
    venc: Option<(String, String)>,
    audio_bitrate: u32,
    /// Состояние общего микшера при сведении звуковых дорожек.
    mix_audio: Option<MixState>,
    /// Счётчик буферов, прошедших через демультиплексор/декодер (включая
    /// сканирование до `key`), чтобы длинный клип не ловил ложный `STALL`.
    activity: Arc<AtomicU64>,
}

/// Подключает поток qtdemux к mp4mux (или к `audiomixer` при сведении) и ставит пробы диапазона.
fn attach_stream(
    pipeline: &gst::Pipeline,
    mux: &gst::Element,
    pad: &gst::Pad,
    ctx: &Arc<StreamCtx>,
    progress: &Arc<Progress>,
) -> Result<()> {
    let media = pad
        .current_caps()
        .and_then(|c| c.structure(0).map(|s| s.name().to_string()))
        .context("у потока нет caps")?;
    let is_video = media.starts_with("video/");
    let parser = parser_for(&media).with_context(|| format!("неизвестный поток {media}"))?;
    let mix_this_audio = !is_video && ctx.mix_audio.is_some();
    let reencode_this = match (ctx.mode, is_video, mix_this_audio) {
        (TrimMode::Precise, _, _) => true,
        (TrimMode::Fast, false, true) => true,
        (TrimMode::Fast, _, _) => false,
    };

    let mut mix_target_pad: Option<gst::Pad> = None;
    let desc = if mix_this_audio {
        let mix_state = ctx.mix_audio.as_ref().expect("проверено выше");
        let fallback = mix_state.next_audio.fetch_add(1, Ordering::AcqRel);
        let idx = audio_track_index(pad.name().as_str(), fallback);
        let vol = mix_state.mix.volume_for(idx);
        mix_target_pad = Some(mix_state.take_pad(idx)?);
        format!(
            "queue name=in ! decodebin ! audioconvert name=vup ! audioresample \
             ! audio/x-raw,channels=2,rate=48000 ! volume volume={vol} ! queue name=out"
        )
    } else {
        match (ctx.mode, is_video) {
            (TrimMode::Fast, _) => format!("queue name=in ! {parser} name=out"),
            (TrimMode::Precise, true) => {
                let (convert, enc) = ctx.venc.as_ref().context("нет кодировщика видео")?;
                let codec = video_codec(&media).context("неизвестный видеокодек")?;
                format!(
                    "queue name=in ! decodebin ! {convert} ! {enc} ! {} name=out",
                    codec.mux_parser()
                )
            }
            (TrimMode::Precise, false) => {
                let codec = audio_codec(&media).context("неизвестный аудиокодек")?;
                format!(
                    "queue name=in ! decodebin ! audioconvert name=vup ! audioresample \
                     ! audio/x-raw,channels=2,rate=48000 ! {}",
                    match codec.parser() {
                        Some(p) =>
                            format!("{} ! {p} name=out", codec.encoder_desc(ctx.audio_bitrate)),
                        None => format!("{} name=out", codec.encoder_desc(ctx.audio_bitrate)),
                    }
                )
            }
        }
    };
    let bin = gst::parse::bin_from_description(&desc, false)
        .with_context(|| format!("не собрать ветку {media}: {desc}"))?;
    // Ghost-пэды вручную: при автоматических вход элемента за decodebin
    // (он подключится позже) тоже стал бы ghost-пэдом.
    let input = bin
        .by_name("in")
        .and_then(|q| q.static_pad("sink"))
        .context("нет входа ветки")?;
    bin.add_pad(&gst::GhostPad::with_target(&input)?)?;
    let output = bin
        .by_name("out")
        .and_then(|e| e.static_pad("src"))
        .context("нет выхода ветки")?;
    bin.add_pad(&gst::GhostPad::with_target(&output)?)?;

    pipeline.add(&bin)?;
    let downstream_pad = match mix_target_pad {
        Some(p) => p,
        None => {
            let pre_video = is_video
                .then(|| ctx.mix_audio.as_ref().and_then(MixState::take_video_pad))
                .flatten();
            match pre_video {
                Some(p) => p,
                None => {
                    let template = if is_video { "video_%u" } else { "audio_%u" };
                    mux.request_pad_simple(template)
                        .context("mp4mux не дал пэд")?
                }
            }
        }
    };
    bin.static_pad("src")
        .context("нет выхода")?
        .link(&downstream_pad)
        .context("ветка не подключилась к выходному элементу")?;
    bin.sync_state_with_parent()?;

    // Проба на выходе qtdemux: диапазон по закодированным кадрам.
    let eos_sent = Arc::new(AtomicBool::new(false));
    let c = ctx.clone();
    let sent = eos_sent.clone();
    let progress = progress.clone();
    pad.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
        let Some(buf) = info.buffer() else {
            return gst::PadProbeReturn::Ok;
        };
        if sent.load(Ordering::Acquire) {
            return gst::PadProbeReturn::Drop;
        }
        // Любой буфер до конца диапазона (включая сканирование до `key`)
        // подтверждает, что конвейер жив и продвигается вперёд.
        c.activity.fetch_add(1, Ordering::Relaxed);
        let pts = buf.pts().map_or(0, |t| t.nseconds());
        // Конец: дальше этот поток не нужен. Перекодируемый звук — с
        // запасом, его хвост дорежет проба после декодера.
        let tail = if !is_video && reencode_this {
            100_000_000
        } else {
            0
        };
        if pts >= c.end + tail {
            sent.store(true, Ordering::Release);
            if let Some(peer) = pad.peer() {
                peer.send_event(gst::event::Eos::new());
            }
            return gst::PadProbeReturn::Drop;
        }
        let keep = match (is_video, reencode_this) {
            // Видео — с ключевого кадра: с него декодируется всё остальное.
            (true, _) => pts >= c.key,
            // Звук без перекодирования: кадр, начатый раньше, дал бы
            // отрицательное время в результате.
            (false, false) => pts >= c.key,
            // Перекодируемый звук (Precise или сведение): немного раньше
            // начала диапазона (`c.start` = `key` в Fast, `req.start` в Precise)
            // — декодеру AAC/Opus нужен разгон.
            (false, true) => pts + 300_000_000 >= c.start,
        };
        if !keep {
            return gst::PadProbeReturn::Drop;
        }
        if is_video {
            let base = match c.mode {
                TrimMode::Fast => c.key,
                TrimMode::Precise => c.start,
            };
            progress
                .done_ns
                .store(pts.saturating_sub(base), Ordering::Relaxed);
        }
        gst::PadProbeReturn::Ok
    });

    if !reencode_this {
        // Шкала результата начинается с ключевого кадра (Fast без перекодирования).
        pad.set_offset(-(ctx.key as i64));
    } else {
        // После декодера: точный диапазон `[start, end)` и шкала от `start`
        // (`key` для Fast+сведение, `req.start` для Precise).
        let conv = bin.by_name("vup").context("нет преобразователя")?;
        let sink = conv
            .static_pad("sink")
            .context("нет входа преобразователя")?;
        let (start, end) = (ctx.start, ctx.end);
        let act = ctx.activity.clone();
        sink.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            let Some(buf) = info.buffer() else {
                return gst::PadProbeReturn::Ok;
            };
            act.fetch_add(1, Ordering::Relaxed);
            let pts = buf.pts().map_or(0, |t| t.nseconds());
            if pts < start || pts >= end {
                gst::PadProbeReturn::Drop
            } else {
                gst::PadProbeReturn::Ok
            }
        });
        sink.set_offset(-(start as i64));
    }
    let target = bin.static_pad("sink").context("нет входа")?;
    pad.link(&target).context("поток не подключился")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::{MediaInfo, StreamInfo};

    #[test]
    fn output_name_is_cleanable_and_unique() {
        let dir = std::env::temp_dir().join(format!("replay-trim-name-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let input = dir.join("clip.mp4");
        let a = output_path(
            &input,
            gst::ClockTime::from_mseconds(3500),
            gst::ClockTime::from_mseconds(72_100),
        );
        let name = a.file_name().unwrap().to_str().unwrap();
        assert_eq!(name, "replay_clip_cut_0m03.5s-1m12.1s.mp4");
        std::fs::write(&a, b"x").unwrap();
        let b = output_path(
            &input,
            gst::ClockTime::from_mseconds(3500),
            gst::ClockTime::from_mseconds(72_100),
        );
        assert_ne!(a, b, "существующий файл затёрся бы");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn unknown_streams_have_no_parser() {
        assert!(parser_for("video/x-h264").is_some());
        assert!(parser_for("audio/x-opus").is_some());
        assert!(parser_for("application/x-subtitle").is_none());
    }

    #[test]
    fn clamp_range_rejects_start_past_clip_duration() {
        let start = gst::ClockTime::from_seconds(12);
        let end = gst::ClockTime::from_seconds(15);
        let duration = Some(gst::ClockTime::from_seconds(10));
        assert!(
            clamp_range(start, end, duration).is_err(),
            "после ограничения end до duration диапазон оказался пустым"
        );
        // start == duration тоже пустой диапазон.
        assert!(clamp_range(
            gst::ClockTime::from_seconds(10),
            gst::ClockTime::from_seconds(12),
            duration
        )
        .is_err());
        // Корректный диапазон ограничивается сверху длительностью.
        assert_eq!(
            clamp_range(
                gst::ClockTime::from_seconds(5),
                gst::ClockTime::from_seconds(15),
                duration
            )
            .unwrap(),
            gst::ClockTime::from_seconds(10)
        );
    }

    #[test]
    fn precise_params_use_source_fps_and_audio_bitrate_with_fallbacks() {
        let req = TrimRequest {
            input: PathBuf::from("in.mp4"),
            output: PathBuf::from("out.mp4"),
            start: gst::ClockTime::ZERO,
            end: gst::ClockTime::from_seconds(5),
            mode: TrimMode::Precise,
            bitrate_kbps: 8000,
            audio_bitrate_kbps: 192,
            encoder: None,
            mix_audio: None,
            max_height: None,
            max_bytes: None,
        };
        let info = MediaInfo {
            duration: Some(gst::ClockTime::from_seconds(10)),
            streams: vec![StreamInfo {
                pad: "video_0".into(),
                media: "video/x-h264".into(),
                fps: Some(144),
                width: Some(1920),
                height: Some(1080),
            }],
        };
        assert_eq!(resolve_precise_params(&info, &req), (144, 192));

        // Если fps не определился и аудиобитрейт не задан — безопасные значения.
        let mut fallback_req = req;
        fallback_req.audio_bitrate_kbps = 0;
        let fallback_info = MediaInfo {
            duration: None,
            streams: vec![StreamInfo {
                pad: "video_0".into(),
                media: "video/x-h264".into(),
                fps: None,
                width: None,
                height: None,
            }],
        };
        assert_eq!(
            resolve_precise_params(&fallback_info, &fallback_req),
            (60, 128)
        );
    }

    #[test]
    fn stall_watch_allows_long_scan_while_activity_grows_and_catches_real_stall() {
        let t0 = std::time::Instant::now();
        let limit = std::time::Duration::from_secs(30);
        let mut watch = StallWatch::new(t0);

        // Пока сканируем длинный клип до keyframe, done_ns == 0, но буферы идут.
        assert!(!watch.is_stalled(0, 100, t0 + std::time::Duration::from_secs(20), limit));
        assert!(!watch.is_stalled(0, 200, t0 + std::time::Duration::from_secs(45), limit));
        assert!(!watch.is_stalled(0, 300, t0 + std::time::Duration::from_secs(70), limit));

        // Когда перестали идти и done_ns, и буферы — после limit ловим зависание.
        assert!(!watch.is_stalled(0, 300, t0 + std::time::Duration::from_secs(95), limit));
        assert!(watch.is_stalled(0, 300, t0 + std::time::Duration::from_secs(101), limit));
    }

    #[test]
    fn expected_counts_reflect_audio_mixing() {
        let two_tracks = MediaInfo {
            duration: Some(gst::ClockTime::from_seconds(10)),
            streams: vec![
                StreamInfo {
                    pad: "video_0".into(),
                    media: "video/x-h264".into(),
                    fps: Some(60),
                    width: Some(1920),
                    height: Some(1080),
                },
                StreamInfo {
                    pad: "audio_0".into(),
                    media: "audio/mpeg".into(),
                    fps: None,
                    width: None,
                    height: None,
                },
                StreamInfo {
                    pad: "audio_1".into(),
                    media: "audio/mpeg".into(),
                    fps: None,
                    width: None,
                    height: None,
                },
            ],
        };
        assert_eq!(expected_output_counts(&two_tracks, false), (3, 2));
        assert_eq!(expected_output_counts(&two_tracks, true), (2, 1));

        let one_track = MediaInfo {
            duration: Some(gst::ClockTime::from_seconds(10)),
            streams: two_tracks.streams[..2].to_vec(),
        };
        assert_eq!(expected_output_counts(&one_track, true), (2, 1));
    }

    #[test]
    fn audio_mix_clamps_volumes_and_maps_pad_indices() {
        let mix = AudioMix {
            track1_volume: -0.5,
            track2_volume: 3.5,
        };
        assert_eq!(mix.volume_for(0), 0.0);
        assert_eq!(mix.volume_for(1), 2.0);
        assert_eq!(mix.volume_for(2), 1.0);

        let nan_mix = AudioMix {
            track1_volume: f64::NAN,
            track2_volume: f64::INFINITY,
        };
        assert_eq!(nan_mix.volume_for(0), 1.0);
        assert_eq!(nan_mix.volume_for(1), 1.0);

        assert_eq!(audio_track_index("audio_0", 9), 0);
        assert_eq!(audio_track_index("audio_1", 9), 1);
        assert_eq!(audio_track_index("unexpected", 3), 3);
    }

    #[test]
    fn plan_size_budget_respects_headroom_bounds_and_auto_scaling() {
        // Original: без ограничений и предупреждений.
        let orig = plan_size_budget(SizePreset::Original, 60.0, Some(1080), 1, 15_000);
        assert_eq!(orig.video_bitrate_kbps, 15_000);
        assert_eq!(orig.audio_bitrate_kbps, 0);
        assert_eq!(orig.max_height, None);
        assert!(!orig.quality_warning);
        assert!(!orig.exceeds_limit);

        // Короткий клип 3 с под 10 МБ: потолок ограничен cfg.bitrate (15000), без масштабирования.
        let short = plan_size_budget(SizePreset::Mb10, 3.0, Some(1080), 1, 15_000);
        assert_eq!(short.video_bitrate_kbps, 15_000);
        assert_eq!(short.audio_bitrate_kbps, 96);
        assert_eq!(short.max_height, None);
        assert!(!short.quality_warning);
        assert!(!short.exceeds_limit);

        // 30 с под 10 МБ (1 дорожка): 9_000_000 * 8 / 30 / 1000 = 2400 - 96 = 2304 кбит/с → 720p.
        let mid = plan_size_budget(SizePreset::Mb10, 30.0, Some(1080), 1, 15_000);
        assert_eq!(mid.audio_bitrate_kbps, 96);
        assert_eq!(mid.video_bitrate_kbps, 2304);
        assert_eq!(mid.max_height, Some(720));
        assert!(!mid.quality_warning);
        assert!(!mid.exceeds_limit);

        // Если исходник уже 720p — масштабирование до 720p не включается.
        let already_720 = plan_size_budget(SizePreset::Mb10, 30.0, Some(720), 1, 15_000);
        assert_eq!(already_720.max_height, None);

        // 60 с под 10 МБ (1 дорожка): 1200 - 96 = 1104 кбит/с → 480p + предупреждение.
        let tight = plan_size_budget(SizePreset::Mb10, 60.0, Some(1080), 1, 15_000);
        assert_eq!(tight.video_bitrate_kbps, 1104);
        assert_eq!(tight.max_height, Some(480));
        assert!(tight.quality_warning);
        assert!(!tight.exceeds_limit);

        // Если исходник 480p — 480p не масштабируется, но предупреждение остаётся.
        let tight_480 = plan_size_budget(SizePreset::Mb10, 60.0, Some(480), 1, 15_000);
        assert_eq!(tight_480.max_height, None);
        assert!(tight_480.quality_warning);

        // Очень длинный клип (300 с под 10 МБ): упираемся в минимум 300 кбит/с + exceeds_limit.
        let too_long = plan_size_budget(SizePreset::Mb10, 300.0, Some(1080), 1, 15_000);
        assert_eq!(too_long.video_bitrate_kbps, MIN_VIDEO_BITRATE_KBPS);
        assert_eq!(too_long.max_height, Some(480));
        assert!(too_long.quality_warning);
        assert!(too_long.exceeds_limit);

        // 25 МБ: аудио 128 кбит/с, при 2 дорожках вычитаются обе.
        let mb25_two = plan_size_budget(SizePreset::Mb25, 60.0, Some(1080), 2, 15_000);
        assert_eq!(mb25_two.audio_bitrate_kbps, 128);
        // 22_500_000 * 8 / 60 / 1000 = 3000 - 256 = 2744 кбит/с (>= 2500 → без масштабирования).
        assert_eq!(mb25_two.video_bitrate_kbps, 2744);
        assert_eq!(mb25_two.max_height, None);
        assert!(!mb25_two.quality_warning);

        // Без звука аудиобитрейт = 0.
        let no_audio = plan_size_budget(SizePreset::Mb10, 30.0, Some(1080), 0, 15_000);
        assert_eq!(no_audio.audio_bitrate_kbps, 0);
        assert_eq!(no_audio.video_bitrate_kbps, 2400);
    }

    #[test]
    fn scaled_dimensions_preserves_aspect_ratio_and_even_sides() {
        assert_eq!(scaled_dimensions(1920, 1080, 720), Some((1280, 720)));
        assert_eq!(scaled_dimensions(1920, 1080, 480), Some((854, 480)));
        assert_eq!(scaled_dimensions(2560, 1440, 720), Some((1280, 720)));
        assert_eq!(scaled_dimensions(3440, 1440, 720), Some((1720, 720)));
        assert_eq!(scaled_dimensions(320, 240, 160), Some((214, 160)));
        // Нечётный лимит округляется вниз до чётного.
        assert_eq!(scaled_dimensions(320, 240, 161), Some((214, 160)));
        // Не увеличивает, если исходник уже не выше лимита.
        assert_eq!(scaled_dimensions(1280, 720, 720), None);
        assert_eq!(scaled_dimensions(640, 480, 720), None);
        // Защита от нулей.
        assert_eq!(scaled_dimensions(0, 1080, 720), None);
        assert_eq!(scaled_dimensions(1920, 0, 720), None);
    }

    #[test]
    fn adjust_retry_params_scales_down_and_stops_at_quality_floor() {
        let start = RetryParams {
            video_bitrate_kbps: 2800,
            audio_bitrate_kbps: 128,
            max_height: None,
        };
        // Уже в пределах лимита — повтор не нужен.
        assert_eq!(
            adjust_retry_params(start, 9_500_000, 10_000_000, 30.0, Some(1080), 1),
            None
        );

        // Перелёт на 25% — битрейт снижается с запасом (~1971 кбит/с), включается 720p.
        let p2 = adjust_retry_params(start, 12_500_000, 10_000_000, 30.0, Some(1080), 1)
            .expect("должен предложить более компактные параметры");
        assert!(p2.video_bitrate_kbps < start.video_bitrate_kbps);
        assert_eq!(p2.max_height, Some(720));

        // Повторный перелёт — битрейт падает ниже 1500 кбит/с и включается 480p.
        let p3 = adjust_retry_params(p2, 12_500_000, 10_000_000, 30.0, Some(1080), 1)
            .expect("должен снизить до 480p");
        assert!(p3.video_bitrate_kbps < p2.video_bitrate_kbps);
        assert_eq!(p3.max_height, Some(480));

        // Итеративное снижение при невозможном лимите в конце концов упирается в пол и возвращает None.
        let mut cur = RetryParams {
            video_bitrate_kbps: 1000,
            audio_bitrate_kbps: 128,
            max_height: Some(720),
        };
        let mut steps = 0;
        while let Some(next) = adjust_retry_params(cur, 5_000_000, 50_000, 60.0, Some(1080), 2) {
            assert_ne!(next, cur);
            assert!(next.video_bitrate_kbps <= cur.video_bitrate_kbps);
            assert!(next.audio_bitrate_kbps <= cur.audio_bitrate_kbps);
            cur = next;
            steps += 1;
            assert!(steps <= 10, "слишком много шагов снижения: {cur:?}");
        }
        assert_eq!(cur.video_bitrate_kbps, MIN_RETRY_VIDEO_BITRATE_KBPS);
        assert_eq!(cur.audio_bitrate_kbps, MIN_RETRY_AUDIO_BITRATE_KBPS);
        assert_eq!(cur.max_height, Some(MIN_RETRY_HEIGHT));
    }

    #[test]
    fn part_guard_cleans_up_unless_disarmed() {
        let dir = std::env::temp_dir().join(format!("replay-part-guard-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.mp4.part");
        let b = dir.join("b.mp4.part");
        std::fs::write(&a, b"tmp").unwrap();
        std::fs::write(&b, b"keep").unwrap();
        {
            let _ga = PartGuard::new(a.clone());
            let mut gb = PartGuard::new(b.clone());
            gb.disarm();
        }
        assert!(!a.exists(), "PartGuard обязан удалить .part при Drop");
        assert!(b.exists(), "снятый PartGuard не должен удалять файл");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn progress_attempt_info_clamps_defaults_and_tracks_retries() {
        let p = Progress::default();
        assert_eq!(p.attempt_info(), (1, 1));
        p.max_attempts.store(MAX_SIZE_ATTEMPTS, Ordering::Release);
        p.attempt.store(2, Ordering::Release);
        assert_eq!(p.attempt_info(), (2, MAX_SIZE_ATTEMPTS));
    }
}
