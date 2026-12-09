//! Превью клипов: первый кадр mp4 → JPEG в кеше.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};

use anyhow::{bail, Context, Result};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

/// Ширина превью в пикселях; высота считается по соотношению сторон.
const THUMB_WIDTH: u32 = 320;
/// Первый кадр клипа — всегда keyframe, декодировать дальше не нужно.
const PULL_TIMEOUT: gst::ClockTime = gst::ClockTime::from_seconds(10);
/// Число фоновых воркеров для генерации превью.
pub const THUMB_WORKERS: usize = 3;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Очередь генерации превью с фиксированным пулом воркеров.
///
/// Не даёт одновременно запускать десятки GStreamer-декодеров при открытии
/// большой папки с клипами.
pub struct ThumbPool {
    tx: mpsc::Sender<PathBuf>,
}

impl ThumbPool {
    pub fn new(workers: usize, on_done: impl Fn(PathBuf, PathBuf) + Send + Sync + 'static) -> Self {
        Self::with_runner(workers, move |path| match ensure_thumb(&path) {
            Ok(thumb) => on_done(path, thumb),
            Err(e) => log::warn!("превью для {} не собралось: {e:#}", path.display()),
        })
    }

    fn with_runner(workers: usize, run: impl Fn(PathBuf) + Send + Sync + 'static) -> Self {
        let (tx, rx) = mpsc::channel::<PathBuf>();
        let rx = Arc::new(Mutex::new(rx));
        let run = Arc::new(run);
        for i in 0..workers.max(1) {
            let rx = rx.clone();
            let run = run.clone();
            let _ = std::thread::Builder::new()
                .name(format!("thumb-{i}"))
                .spawn(move || loop {
                    let job = rx.lock().expect("очередь превью отравлена").recv();
                    match job {
                        Ok(path) => run(path),
                        Err(_) => break,
                    }
                });
        }
        Self { tx }
    }

    pub fn submit(&self, clip: PathBuf) {
        let _ = self.tx.send(clip);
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

fn is_valid_thumb(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() > 0)
}

/// Возвращает путь к уже существующему непустому превью.
pub fn existing_thumb(clip: &Path) -> Option<PathBuf> {
    let path = thumb_path(clip);
    is_valid_thumb(&path).then_some(path)
}

/// Возвращает путь к превью, создавая его при первом обращении.
pub fn ensure_thumb(clip: &Path) -> Result<PathBuf> {
    let out = thumb_path(clip);
    if is_valid_thumb(&out) {
        return Ok(out);
    }
    let jpeg = grab_first_frame(clip)?;
    if jpeg.is_empty() {
        bail!("кодировщик превью вернул пустой JPEG");
    }
    write_thumb_atomic(&out, &jpeg)?;
    Ok(out)
}

/// Атомарно записывает JPEG через временный файл и `rename`, чтобы GUI не
/// увидел полузаписанный или пустой файл.
fn write_thumb_atomic(out: &Path, jpeg: &[u8]) -> Result<()> {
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
        let _ = std::fs::remove_file(&tmp);
        // На Windows rename поверх уже появившегося файла от другого воркера
        // может отказать — если валидный кеш уже на месте, считаем успехом.
        if is_valid_thumb(out) {
            return Ok(());
        }
        return Err(e).with_context(|| format!("не удалось переименовать в {}", out.display()));
    }
    Ok(())
}

/// Декодирует первый кадр и кодирует его в JPEG.
fn grab_first_frame(clip: &Path) -> Result<Vec<u8>> {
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
        .context("не удалось собрать конвейер превью")?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow::anyhow!("parse::launch вернул не Pipeline"))?;

    crate::platform::set_file_location(&pipeline, "input", clip)?;

    let sink = pipeline
        .by_name("out")
        .context("в конвейере превью нет appsink")?
        .downcast::<gst_app::AppSink>()
        .map_err(|_| anyhow::anyhow!("элемент out не является appsink"))?;

    pipeline
        .set_state(gst::State::Playing)
        .context("конвейер превью не запустился")?;

    let pulled = sink.try_pull_sample(PULL_TIMEOUT);
    let _ = pipeline.set_state(gst::State::Null);

    let sample = pulled.context("не удалось получить кадр для превью")?;
    let buffer = sample.buffer().context("в кадре превью нет буфера")?;
    let map = buffer
        .map_readable()
        .map_err(|_| anyhow::anyhow!("не удалось прочитать кадр превью"))?;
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

        write_thumb_atomic(&out, b"\xFF\xD8\xFF\xD9").unwrap();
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
    fn thumb_pool_limits_concurrency() {
        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_seen = Arc::new(AtomicUsize::new(0));
        let completed = Arc::new(AtomicUsize::new(0));
        let (done_tx, done_rx) = mpsc::channel();

        let (inf, max, comp) = (in_flight.clone(), max_seen.clone(), completed.clone());
        let pool = ThumbPool::with_runner(2, move |_| {
            let cur = inf.fetch_add(1, Ordering::AcqRel) + 1;
            max.fetch_max(cur, Ordering::AcqRel);
            std::thread::sleep(std::time::Duration::from_millis(15));
            inf.fetch_sub(1, Ordering::AcqRel);
            if comp.fetch_add(1, Ordering::AcqRel) + 1 == 12 {
                let _ = done_tx.send(());
            }
        });

        for i in 0..12 {
            pool.submit(PathBuf::from(format!("/tmp/clip_{i}.mp4")));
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
    fn move_thumb_relocates_cached_jpeg() {
        let dir = std::env::temp_dir().join(format!("replay-thumb-move-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let old_clip = dir.join("replay_old.mp4");
        let new_clip = dir.join("replay_new.mp4");
        std::fs::write(&old_clip, b"dummy").unwrap();

        let old_thumb = thumb_path(&old_clip);
        write_thumb_atomic(&old_thumb, b"\xFF\xD8\xFF\xD9").unwrap();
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
