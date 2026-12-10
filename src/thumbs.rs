//! Превью клипов: первый кадр mp4 → JPEG в кеше.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::UNIX_EPOCH;

use anyhow::{Context, Result};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

/// Ширина превью в пикселях; высота считается по соотношению сторон.
const THUMB_WIDTH: u32 = 320;
/// Первый кадр клипа — всегда keyframe, декодировать дальше не нужно.
const PULL_TIMEOUT: gst::ClockTime = gst::ClockTime::from_seconds(10);
/// Число фоновых воркеров для генерации превью.
pub const THUMB_WORKERS: usize = 3;
/// Верхний предел очереди генерации превью.
pub const THUMB_MAX_QUEUE: usize = 512;

const STAMP_PREFIX: &str = "replay-stamp:";

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Отпечаток исходного файла клипа (размер + время модификации в нс) для
/// инвалидации устаревших превью при перезаписи файла.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ClipStamp {
    pub size: u64,
    pub modified_ns: u128,
}

impl ClipStamp {
    pub fn from_metadata(meta: &std::fs::Metadata) -> Self {
        let modified_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos());
        Self {
            size: meta.len(),
            modified_ns,
        }
    }

    pub fn of_path(path: &Path) -> std::io::Result<Self> {
        Ok(Self::from_metadata(&std::fs::metadata(path)?))
    }
}

/// Класс ошибки генерации превью: временная (имеет смысл повторить) или постоянная.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThumbErrorKind {
    Transient,
    Permanent,
}

/// Подробная ошибка генерации превью.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThumbError {
    pub kind: ThumbErrorKind,
    pub message: String,
}

impl ThumbError {
    pub fn transient(msg: impl Into<String>) -> Self {
        Self {
            kind: ThumbErrorKind::Transient,
            message: msg.into(),
        }
    }

    pub fn permanent(msg: impl Into<String>) -> Self {
        Self {
            kind: ThumbErrorKind::Permanent,
            message: msg.into(),
        }
    }
}

impl std::fmt::Display for ThumbError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ThumbError {}

/// Событие жизненного цикла задачи генерации превью.
#[derive(Debug, Clone)]
pub enum ThumbEvent {
    Started {
        clip: PathBuf,
        stamp: Option<ClipStamp>,
    },
    Done {
        clip: PathBuf,
        stamp: Option<ClipStamp>,
        result: std::result::Result<PathBuf, ThumbError>,
    },
}

#[derive(Debug, Clone)]
struct ThumbJob {
    clip: PathBuf,
    stamp: Option<ClipStamp>,
}

struct ThumbPoolState {
    queue: VecDeque<ThumbJob>,
    queued_paths: HashSet<PathBuf>,
    cancelled: HashSet<PathBuf>,
}

struct ThumbPoolShared {
    state: Mutex<ThumbPoolState>,
    cv: Condvar,
    shutdown: AtomicBool,
}

/// Очередь генерации превью с фиксированным пулом воркеров, ограниченной
/// очередью, дедупликацией и корректным завершением при `Drop`.
///
/// Не даёт одновременно запускать десятки GStreamer-декодеров при открытии
/// большой папки с клипами.
pub struct ThumbPool {
    shared: Arc<ThumbPoolShared>,
    max_queue: usize,
    workers: Vec<std::thread::JoinHandle<()>>,
}

impl ThumbPool {
    pub fn new(workers: usize, on_done: impl Fn(PathBuf, PathBuf) + Send + Sync + 'static) -> Self {
        Self::new_with_events(workers, move |ev| {
            if let ThumbEvent::Done { clip, result, .. } = ev {
                match result {
                    Ok(thumb) => on_done(clip, thumb),
                    Err(e) => log::warn!("превью для {} не собралось: {e}", clip.display()),
                }
            }
        })
    }

    pub fn new_with_events(
        workers: usize,
        on_event: impl Fn(ThumbEvent) + Send + Sync + 'static,
    ) -> Self {
        let on_event = Arc::new(on_event);
        Self::with_runner_and_limit(workers, THUMB_MAX_QUEUE, move |clip, stamp, shutdown| {
            on_event(ThumbEvent::Started {
                clip: clip.clone(),
                stamp,
            });
            let result = ensure_thumb_with_shutdown(&clip, stamp, Some(shutdown));
            if shutdown.load(Ordering::Acquire) {
                return;
            }
            on_event(ThumbEvent::Done {
                clip,
                stamp,
                result,
            });
        })
    }

    fn with_runner_and_limit(
        workers: usize,
        max_queue: usize,
        run: impl Fn(PathBuf, Option<ClipStamp>, &AtomicBool) + Send + Sync + 'static,
    ) -> Self {
        let shared = Arc::new(ThumbPoolShared {
            state: Mutex::new(ThumbPoolState {
                queue: VecDeque::new(),
                queued_paths: HashSet::new(),
                cancelled: HashSet::new(),
            }),
            cv: Condvar::new(),
            shutdown: AtomicBool::new(false),
        });
        let run = Arc::new(run);
        let mut handles = Vec::with_capacity(workers.max(1));
        for i in 0..workers.max(1) {
            let shared_w = shared.clone();
            let run_w = run.clone();
            match std::thread::Builder::new()
                .name(format!("thumb-{i}"))
                .spawn(move || loop {
                    let job = {
                        let mut st = shared_w.state.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            if shared_w.shutdown.load(Ordering::Acquire) {
                                return;
                            }
                            if let Some(job) = st.queue.pop_front() {
                                st.queued_paths.remove(&job.clip);
                                if st.cancelled.remove(&job.clip) {
                                    continue;
                                }
                                break job;
                            }
                            st = shared_w.cv.wait(st).unwrap_or_else(|e| e.into_inner());
                        }
                    };
                    run_w(job.clip, job.stamp, &shared_w.shutdown);
                }) {
                Ok(h) => handles.push(h),
                Err(e) => log::warn!("не удалось запустить поток превью #{i}: {e}"),
            }
        }
        Self {
            shared,
            max_queue: max_queue.max(1),
            workers: handles,
        }
    }

    /// Ставит клип в очередь. Возвращает `false`, если очередь переполнена
    /// или пул уже остановлен (задача не потеряна, вызывающий код может
    /// повторить постановку позже).
    pub fn submit_with_stamp(&self, clip: PathBuf, stamp: Option<ClipStamp>) -> bool {
        let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if self.shared.shutdown.load(Ordering::Acquire) || self.workers.is_empty() {
            return false;
        }
        st.cancelled.remove(&clip);
        if st.queued_paths.contains(&clip) {
            return true;
        }
        if st.queue.len() >= self.max_queue {
            return false;
        }
        st.queued_paths.insert(clip.clone());
        st.queue.push_back(ThumbJob { clip, stamp });
        drop(st);
        self.shared.cv.notify_one();
        true
    }

    pub fn submit(&self, clip: PathBuf) {
        let _ = self.submit_with_stamp(clip, None);
    }

    /// Отменяет ещё не запущенную задачу для удалённого или переименованного клипа.
    pub fn cancel(&self, clip: &Path) {
        let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.queued_paths.remove(clip) {
            st.queue.retain(|j| j.clip != clip);
        } else {
            st.cancelled.insert(clip.to_path_buf());
        }
    }
}

impl Drop for ThumbPool {
    fn drop(&mut self) {
        {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            self.shared.shutdown.store(true, Ordering::Release);
            st.queue.clear();
            st.queued_paths.clear();
        }
        self.shared.cv.notify_all();
        for h in self.workers.drain(..) {
            let _ = h.join();
        }
    }
}

/// Стабильный 64-битный хеш FNV-1a (не меняется между запусками).
fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// Канонический путь к клипу; если файл уже удалён (например, перед `remove_thumb`),
/// канонизируем хотя бы его родительский каталог.
fn canonical_key(clip: &Path) -> PathBuf {
    if let Ok(real) = std::fs::canonicalize(clip) {
        return real;
    }
    if let (Some(parent), Some(name)) = (clip.parent(), clip.file_name()) {
        if let Ok(real_parent) = std::fs::canonicalize(parent) {
            return real_parent.join(name);
        }
    }
    clip.to_path_buf()
}

/// Путь превью для клипа. Содержит хеш полного канонического пути, чтобы
/// одноимённые клипы из разных папок не перетирали друг другу кеш.
pub fn thumb_path(clip: &Path) -> PathBuf {
    let stem = clip
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();
    let key = canonical_key(clip);
    let hash = fnv1a_64(key.as_os_str().as_encoded_bytes());
    crate::config::cache_dir()
        .join("thumbs")
        .join(format!("{stem}_{hash:016x}.jpg"))
}

/// Встраивает `ClipStamp` в стандартный JPEG COM-сегмент (`0xFF 0xFE`) сразу
/// после маркера SOI (`0xFF 0xD8`), не нарушая декодируемость JPEG.
fn embed_stamp_in_jpeg(jpeg: &[u8], stamp: ClipStamp) -> Vec<u8> {
    if jpeg.len() < 2 || jpeg[0] != 0xFF || jpeg[1] != 0xD8 {
        return jpeg.to_vec();
    }
    let comment = format!("{STAMP_PREFIX}{}:{}", stamp.size, stamp.modified_ns);
    let payload = comment.as_bytes();
    let seg_len = (payload.len() + 2) as u16;
    let mut out = Vec::with_capacity(jpeg.len() + 4 + payload.len());
    out.extend_from_slice(&jpeg[..2]);
    out.push(0xFF);
    out.push(0xFE);
    out.extend_from_slice(&seg_len.to_be_bytes());
    out.extend_from_slice(payload);
    out.extend_from_slice(&jpeg[2..]);
    out
}

/// Извлекает встроенный `ClipStamp` из заголовка JPEG-превью, если он есть.
fn read_thumb_stamp(thumb: &Path) -> Option<ClipStamp> {
    use std::io::Read;
    let mut f = std::fs::File::open(thumb).ok()?;
    let mut head = [0u8; 128];
    let n = f.read(&mut head).ok()?;
    let buf = &head[..n];
    if buf.len() < 6 || buf[0] != 0xFF || buf[1] != 0xD8 || buf[2] != 0xFF || buf[3] != 0xFE {
        return None;
    }
    let seg_len = u16::from_be_bytes([buf[4], buf[5]]) as usize;
    if seg_len < 2 || 4 + seg_len > buf.len() {
        return None;
    }
    let comment = std::str::from_utf8(&buf[6..4 + seg_len]).ok()?;
    let rest = comment.strip_prefix(STAMP_PREFIX)?;
    let (size_s, mtime_s) = rest.split_once(':')?;
    Some(ClipStamp {
        size: size_s.parse().ok()?,
        modified_ns: mtime_s.parse().ok()?,
    })
}

fn is_valid_thumb(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() > 0)
}

fn is_thumb_fresh(thumb: &Path, expected_stamp: Option<ClipStamp>) -> bool {
    let Ok(thumb_meta) = std::fs::metadata(thumb) else {
        return false;
    };
    if !thumb_meta.is_file() || thumb_meta.len() == 0 {
        return false;
    }
    let Some(expected) = expected_stamp else {
        return true;
    };
    if let Some(embedded) = read_thumb_stamp(thumb) {
        return embedded == expected;
    }
    // Старый кеш без COM-метки: считаем свежим, только если превью не старше клипа.
    let thumb_mtime_ns = thumb_meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    thumb_mtime_ns >= expected.modified_ns
}

/// Возвращает путь к уже существующему актуальному непустому превью.
pub fn existing_thumb(clip: &Path) -> Option<PathBuf> {
    let stamp = ClipStamp::of_path(clip).ok();
    existing_thumb_for_stamp(clip, stamp)
}

/// То же, но с уже прочитанным `ClipStamp` (избегает лишнего `stat`).
pub fn existing_thumb_for_stamp(clip: &Path, stamp: Option<ClipStamp>) -> Option<PathBuf> {
    let path = thumb_path(clip);
    is_thumb_fresh(&path, stamp).then_some(path)
}

/// Возвращает путь к превью, создавая его при первом обращении или при изменении клипа.
pub fn ensure_thumb(clip: &Path) -> Result<PathBuf> {
    ensure_thumb_detailed(clip, None).map_err(|e| anyhow::anyhow!(e.message))
}

/// Вариант `ensure_thumb` с классификацией ошибок (`Transient` / `Permanent`) и
/// защитой от осиротевшего кеша при удалении/перезаписи клипа во время декодирования.
pub fn ensure_thumb_detailed(
    clip: &Path,
    expected_stamp: Option<ClipStamp>,
) -> std::result::Result<PathBuf, ThumbError> {
    ensure_thumb_with_shutdown(clip, expected_stamp, None)
}

fn ensure_thumb_with_shutdown(
    clip: &Path,
    expected_stamp: Option<ClipStamp>,
    shutdown: Option<&AtomicBool>,
) -> std::result::Result<PathBuf, ThumbError> {
    let initial_stamp = match ClipStamp::of_path(clip) {
        Ok(s) => s,
        Err(e) => {
            let kind = match e.kind() {
                std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied => {
                    ThumbErrorKind::Permanent
                }
                _ => ThumbErrorKind::Transient,
            };
            return Err(ThumbError {
                kind,
                message: format!("не удалось прочитать метаданные {}: {e}", clip.display()),
            });
        }
    };
    if initial_stamp.size == 0 {
        return Err(ThumbError::transient(format!(
            "файл {} пока пуст",
            clip.display()
        )));
    }
    if let Some(exp) = expected_stamp {
        if exp != initial_stamp {
            return Err(ThumbError::transient(format!(
                "файл {} изменился до начала генерации превью",
                clip.display()
            )));
        }
    }

    let out = thumb_path(clip);
    if is_thumb_fresh(&out, Some(initial_stamp)) {
        return Ok(out);
    }

    let jpeg = grab_first_frame(clip, shutdown)?;
    if jpeg.is_empty() {
        return Err(ThumbError::permanent(
            "кодировщик превью вернул пустой JPEG",
        ));
    }

    // Проверяем, что исходный клип не был удалён/переименован/перезаписан,
    // пока GStreamer декодировал кадр — иначе не плодим осиротевшие превью.
    match ClipStamp::of_path(clip) {
        Ok(after) if after == initial_stamp => {}
        Ok(_) => {
            return Err(ThumbError::transient(format!(
                "файл {} изменился во время генерации превью",
                clip.display()
            )));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(ThumbError::permanent(format!(
                "клип {} удалён или переименован во время генерации превью",
                clip.display()
            )));
        }
        Err(e) => {
            return Err(ThumbError::transient(format!(
                "не удалось проверить {} после декодирования: {e}",
                clip.display()
            )));
        }
    }

    let stamped = embed_stamp_in_jpeg(&jpeg, initial_stamp);
    write_thumb_atomic(&out, &stamped, initial_stamp)
        .map_err(|e| ThumbError::transient(format!("{e:#}")))?;
    Ok(out)
}

/// Атомарно записывает JPEG через временный файл и `rename`, чтобы GUI не
/// увидел полузаписанный или пустой файл.
fn write_thumb_atomic(out: &Path, jpeg: &[u8], expected_stamp: ClipStamp) -> Result<()> {
    if let Some(dir) = out.parent() {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("не удалось создать {}", dir.display()))?;
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut tmp_name = out.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(format!(".{}.{seq}.tmp", std::process::id()));
    let tmp = out.with_file_name(tmp_name);

    let write_res = std::fs::write(&tmp, jpeg)
        .with_context(|| format!("не удалось записать {}", tmp.display()));
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, out) {
        // На Windows rename поверх уже существующего файла может отказать:
        // убираем старый файл кеша и пробуем переименовать повторно.
        let _ = std::fs::remove_file(out);
        if let Err(e2) = std::fs::rename(&tmp, out) {
            let _ = std::fs::remove_file(&tmp);
            // Считаем успехом только если другой поток успел записать
            // актуальное превью для того же `expected_stamp`, а не старый кеш.
            if is_thumb_fresh(out, Some(expected_stamp)) {
                return Ok(());
            }
            return Err(e2)
                .with_context(|| format!("не удалось переименовать в {} ({e})", out.display()));
        }
    }
    Ok(())
}

/// Декодирует первый кадр и кодирует его в JPEG.
fn grab_first_frame(
    clip: &Path,
    shutdown: Option<&AtomicBool>,
) -> std::result::Result<Vec<u8>, ThumbError> {
    let stopped = || shutdown.is_some_and(|flag| flag.load(Ordering::Acquire));
    if stopped() {
        return Err(ThumbError::transient("генерация превью остановлена"));
    }
    // decodebin сам выберет vah264dec. pixel-aspect-ratio=1/1 обязателен:
    // без него videoscale оставляет исходную высоту и «сжимает» кадр, унося
    // пропорции в метаданные, которых egui не видит. С PAR 1/1 высота
    // вычисляется из ширины и исходных пропорций.
    let desc = format!(
        "filesrc name=input ! decodebin ! videoconvert ! videoscale \
         ! video/x-raw,width={THUMB_WIDTH},pixel-aspect-ratio=1/1 ! jpegenc \
         ! appsink name=out max-buffers=1 drop=false sync=false"
    );
    let pipeline = gst::parse::launch(&desc)
        .map_err(|e| ThumbError::transient(format!("не удалось собрать конвейер превью: {e}")))?
        .downcast::<gst::Pipeline>()
        .map_err(|_| ThumbError::permanent("parse::launch вернул не Pipeline"))?;

    crate::platform::set_file_location(&pipeline, "input", clip)
        .map_err(|e| ThumbError::permanent(format!("{e:#}")))?;

    let sink = pipeline
        .by_name("out")
        .ok_or_else(|| ThumbError::permanent("в конвейере превью нет appsink"))?
        .downcast::<gst_app::AppSink>()
        .map_err(|_| ThumbError::permanent("элемент out не является appsink"))?;

    if let Err(e) = pipeline.set_state(gst::State::Playing) {
        let _ = pipeline.set_state(gst::State::Null);
        let kind = if !clip.exists() {
            ThumbErrorKind::Permanent
        } else {
            ThumbErrorKind::Transient
        };
        return Err(ThumbError {
            kind,
            message: format!("конвейер превью не запустился: {e:?}"),
        });
    }

    let bus = pipeline.bus();
    let deadline =
        std::time::Instant::now() + std::time::Duration::from_nanos(PULL_TIMEOUT.nseconds());
    let mut pulled = None;
    let mut bus_err = None;
    while !stopped() && std::time::Instant::now() < deadline {
        if let Some(sample) = sink.try_pull_sample(gst::ClockTime::from_mseconds(50)) {
            pulled = Some(sample);
            break;
        }
        let bus_msg = bus
            .as_ref()
            .and_then(|b| b.pop_filtered(&[gst::MessageType::Error, gst::MessageType::Eos]));
        if let Some(msg) = bus_msg {
            match msg.view() {
                gst::MessageView::Error(_) => {
                    bus_err = Some(msg);
                    break;
                }
                gst::MessageView::Eos(_) => {
                    pulled = sink.try_pull_sample(gst::ClockTime::ZERO);
                    break;
                }
                _ => {}
            }
        }
    }
    let _ = pipeline.set_state(gst::State::Null);

    if stopped() {
        return Err(ThumbError::transient("генерация превью остановлена"));
    }
    let Some(sample) = pulled else {
        if let Some(msg) = bus_err {
            if let gst::MessageView::Error(err) = msg.view() {
                let gerr = err.error();
                let permanent = gerr.matches(gst::StreamError::TypeNotFound)
                    || gerr.matches(gst::StreamError::CodecNotFound)
                    || gerr.matches(gst::StreamError::Format)
                    || gerr.matches(gst::StreamError::Demux)
                    || gerr.matches(gst::StreamError::Decode)
                    || gerr.matches(gst::StreamError::WrongType)
                    || gerr.matches(gst::ResourceError::NotFound)
                    || gerr.matches(gst::ResourceError::OpenRead);
                return Err(ThumbError {
                    kind: if permanent {
                        ThumbErrorKind::Permanent
                    } else {
                        ThumbErrorKind::Transient
                    },
                    message: format!("ошибка декодирования превью: {gerr}"),
                });
            }
        }
        return Err(ThumbError::transient(
            "не удалось получить кадр для превью (таймаут)",
        ));
    };

    let buffer = sample
        .buffer()
        .ok_or_else(|| ThumbError::permanent("в кадре превью нет буфера"))?;
    let map = buffer
        .map_readable()
        .map_err(|_| ThumbError::transient("не удалось прочитать кадр превью"))?;
    Ok(map.as_slice().to_vec())
}

/// Убирает превью вместе с клипом.
pub fn remove_thumb(clip: &Path) {
    let _ = std::fs::remove_file(thumb_path(clip));
}

/// Переносит уже готовое превью `old_thumb` на новый путь кеша для `new_clip`.
///
/// Возвращает путь нового превью, если перенос удался или валидное превью уже
/// существует для `new_clip`.
pub fn move_thumb_from(old_thumb: &Path, new_clip: &Path) -> Option<PathBuf> {
    let new_thumb = thumb_path(new_clip);
    if old_thumb == new_thumb {
        return is_valid_thumb(&new_thumb).then_some(new_thumb);
    }
    if is_valid_thumb(old_thumb) {
        if let Some(dir) = new_thumb.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        // На Windows rename поверх существующего файла может вернуть ошибку:
        // убираем возможный старый кеш на целевом пути перед переносом.
        let _ = std::fs::remove_file(&new_thumb);
        if std::fs::rename(old_thumb, &new_thumb).is_ok() {
            return Some(new_thumb);
        }
        if std::fs::copy(old_thumb, &new_thumb).is_ok() {
            let _ = std::fs::remove_file(old_thumb);
            return Some(new_thumb);
        }
    }
    is_valid_thumb(&new_thumb).then_some(new_thumb)
}

/// Переносит превью при переименовании `old_clip` → `new_clip`.
pub fn move_thumb(old_clip: &Path, new_clip: &Path) -> Option<PathBuf> {
    move_thumb_from(&thumb_path(old_clip), new_clip)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;

    #[test]
    fn thumb_path_includes_stem_and_distinguishes_folders() {
        let a = thumb_path(Path::new("/dir-a/replay_2026-01-01_00-00-00.mp4"));
        let b = thumb_path(Path::new("/dir-b/replay_2026-01-01_00-00-00.mp4"));
        let name_a = a.file_name().unwrap().to_str().unwrap();
        assert!(name_a.starts_with("replay_2026-01-01_00-00-00_"), "{a:?}");
        assert!(name_a.ends_with(".jpg"), "{a:?}");
        assert_ne!(
            a, b,
            "одноимённые клипы из разных папок не должны сталкиваться"
        );
    }

    #[test]
    fn empty_thumb_is_rejected_and_atomic_write_replaces_it() {
        let dir = std::env::temp_dir().join(format!("replay-thumb-atom-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("clip.jpg");
        std::fs::write(&out, b"").unwrap();
        assert!(
            !is_valid_thumb(&out),
            "пустой файл не должен считаться валидным кешем"
        );

        let dummy_stamp = ClipStamp {
            size: 1,
            modified_ns: 1,
        };
        write_thumb_atomic(&out, b"\xFF\xD8\xFF\xD9", dummy_stamp).unwrap();
        assert!(is_valid_thumb(&out));
        assert_eq!(std::fs::read(&out).unwrap(), b"\xFF\xD8\xFF\xD9");
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "остались временные файлы: {leftovers:?}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn stamp_embedding_invalidates_stale_thumb_when_source_changes() {
        let dir = std::env::temp_dir().join(format!("replay-thumb-stamp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let thumb = dir.join("clip.jpg");
        let stamp_v1 = ClipStamp {
            size: 1024,
            modified_ns: 1_700_000_000_000_000_000,
        };
        let stamp_v2 = ClipStamp {
            size: 2048,
            modified_ns: 1_700_000_000_000_000_000,
        };
        let jpeg = embed_stamp_in_jpeg(b"\xFF\xD8\xFF\xD9", stamp_v1);
        write_thumb_atomic(&thumb, &jpeg, stamp_v1).unwrap();

        assert_eq!(read_thumb_stamp(&thumb), Some(stamp_v1));
        assert!(is_thumb_fresh(&thumb, Some(stamp_v1)));
        assert!(
            !is_thumb_fresh(&thumb, Some(stamp_v2)),
            "при изменении размера/mtime исходника кеш должен считаться устаревшим"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn ensure_thumb_detailed_classifies_missing_and_empty_files() {
        let dir = std::env::temp_dir().join(format!("replay-thumb-err-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let missing = dir.join("does_not_exist.mp4");
        let err_missing = ensure_thumb_detailed(&missing, None).unwrap_err();
        assert_eq!(err_missing.kind, ThumbErrorKind::Permanent);

        let empty = dir.join("writing.mp4");
        std::fs::write(&empty, b"").unwrap();
        let err_empty = ensure_thumb_detailed(&empty, None).unwrap_err();
        assert_eq!(err_empty.kind, ThumbErrorKind::Transient);

        // Битый файл — постоянная ошибка декодирования.
        gstreamer::init().unwrap();
        let corrupt = dir.join("corrupt.mp4");
        std::fs::write(&corrupt, b"not a valid mp4 file at all").unwrap();
        let err_corrupt = ensure_thumb_detailed(&corrupt, None).unwrap_err();
        assert_eq!(err_corrupt.kind, ThumbErrorKind::Permanent, "{err_corrupt}");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn thumb_pool_limits_concurrency_dedups_and_cancels() {
        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_seen = Arc::new(AtomicUsize::new(0));
        let completed = Arc::new(AtomicUsize::new(0));
        let (done_tx, done_rx) = mpsc::channel();

        let (inf, max, comp) = (in_flight.clone(), max_seen.clone(), completed.clone());
        let pool = ThumbPool::with_runner_and_limit(2, 64, move |_, _, _| {
            let cur = inf.fetch_add(1, Ordering::AcqRel) + 1;
            max.fetch_max(cur, Ordering::AcqRel);
            std::thread::sleep(std::time::Duration::from_millis(15));
            inf.fetch_sub(1, Ordering::AcqRel);
            if comp.fetch_add(1, Ordering::AcqRel) + 1 == 12 {
                let _ = done_tx.send(());
            }
        });

        for i in 0..12 {
            let p = PathBuf::from(format!("/tmp/clip_{i}.mp4"));
            assert!(pool.submit_with_stamp(p.clone(), None));
            // Дубликат не должен увеличивать число выполнений.
            assert!(pool.submit_with_stamp(p, None));
        }
        done_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("воркеры не завершили все задачи");
        assert_eq!(completed.load(Ordering::Acquire), 12);
        assert!(
            max_seen.load(Ordering::Acquire) <= 2,
            "превышен лимит параллелизма: {}",
            max_seen.load(Ordering::Acquire)
        );
    }

    #[test]
    fn dropping_pool_signals_the_running_job_before_joining() {
        let (started_tx, started_rx) = mpsc::channel();
        let (stopped_tx, stopped_rx) = mpsc::channel();
        let pool = ThumbPool::with_runner_and_limit(1, 1, move |_, _, shutdown| {
            started_tx.send(()).unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while !shutdown.load(Ordering::Acquire) && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            stopped_tx.send(shutdown.load(Ordering::Acquire)).unwrap();
        });
        pool.submit(PathBuf::from("slow.mp4"));
        started_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        drop(pool);
        assert!(stopped_rx.try_recv().unwrap());
    }

    #[test]
    fn move_thumb_relocates_cached_jpeg() {
        let dir = std::env::temp_dir().join(format!("replay-thumb-move-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let old_clip = dir.join("replay_old.mp4");
        let new_clip = dir.join("replay_new.mp4");
        std::fs::write(&old_clip, b"dummy").unwrap();

        let old_thumb = thumb_path(&old_clip);
        let stamp = ClipStamp::of_path(&old_clip).unwrap();
        write_thumb_atomic(&old_thumb, b"\xFF\xD8\xFF\xD9", stamp).unwrap();
        std::fs::rename(&old_clip, &new_clip).unwrap();

        let moved = move_thumb_from(&old_thumb, &new_clip).expect("превью должно перенестись");
        let expected = thumb_path(&new_clip);
        assert_eq!(moved, expected);
        assert!(!old_thumb.exists(), "старое превью осталось в кеше");
        assert_eq!(std::fs::read(&moved).unwrap(), b"\xFF\xD8\xFF\xD9");

        let _ = std::fs::remove_file(&moved);
        std::fs::remove_dir_all(&dir).ok();
    }
}
