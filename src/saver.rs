//! Сохранение клипа: кадры из буфера → mp4 без перекодирования.
//!
//! Порт `Recorder._mux` из `reference/replay.py`. Кадры уже закодированы
//! (H.264, HEVC или AV1), поэтому мы только ремьюксируем их через
//! appsrc → парсер → mp4mux.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::UNIX_EPOCH;

use anyhow::{bail, Context, Result};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use serde::{Deserialize, Serialize};

use crate::encoders::VideoCodec;
use crate::ringbuf::{Frame, NS};

/// Сколько ждём завершения мьюксинга.
const MUX_TIMEOUT: gst::ClockTime = gst::ClockTime::from_seconds(30);

/// Имя файла персистентного реестра управляемых клипов в папке клипов.
pub const CLIPS_REGISTRY_FILE: &str = ".replay-rs-clips.json";
const REGISTRY_VERSION: u32 = 1;
const FINGERPRINT_CHUNK: usize = 4096;

static REG_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RegistryFile {
    version: u32,
    clips: Vec<ManagedClip>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct ManagedClip {
    /// Одно имя файла без разделителей пути (только внутри управляемой папки).
    name: String,
    size: u64,
    modified_ns: u128,
    fingerprint: u64,
    #[serde(default)]
    unix_dev: Option<u64>,
    #[serde(default)]
    unix_ino: Option<u64>,
}

enum RegistryLoad {
    Missing,
    Loaded(RegistryFile),
    Corrupt(String),
}

/// Итог авторотации: что удалили, сколько осталось и почему лимит не удалось
/// соблюсти (если остался превышен или реестр повреждён).
#[derive(Debug, Clone, Default)]
pub struct RotationReport {
    pub removed: Vec<PathBuf>,
    pub remaining_bytes: u64,
    pub limit_bytes: u64,
    pub limit_exceeded: bool,
    pub warning: Option<String>,
}

/// Блокировка на каталог: сериализует чтение/изменение реестра и ротацию
/// внутри одной папки между потоками сохранения, экспорта и GUI.
fn dir_lock(dir: &Path) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    let key = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let mut map = LOCKS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    map.entry(key)
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

fn protected_map() -> &'static Mutex<HashMap<PathBuf, usize>> {
    static PROTECTED: OnceLock<Mutex<HashMap<PathBuf, usize>>> = OnceLock::new();
    PROTECTED.get_or_init(|| Mutex::new(HashMap::new()))
}

fn canonical_or_raw(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
        if let Ok(cp) = std::fs::canonicalize(parent) {
            return cp.join(name);
        }
    }
    path.to_path_buf()
}

/// RAII-защита клипа от авторотации, пока он открыт в плеере, используется
/// активным экспортом или переименовывается.
#[derive(Debug)]
pub struct ClipGuard {
    key: PathBuf,
}

impl Drop for ClipGuard {
    fn drop(&mut self) {
        let mut map = protected_map().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cnt) = map.get_mut(&self.key) {
            *cnt = cnt.saturating_sub(1);
            if *cnt == 0 {
                map.remove(&self.key);
            }
        }
    }
}

/// Помечает клип как занятый на время жизни возвращённого `ClipGuard`.
pub fn protect_clip(path: &Path) -> ClipGuard {
    let key = canonical_or_raw(path);
    let mut map = protected_map().lock().unwrap_or_else(|e| e.into_inner());
    *map.entry(key.clone()).or_insert(0) += 1;
    ClipGuard { key }
}

/// Защищён ли клип активной операцией (экспорт, просмотр, переименование).
pub fn is_clip_protected(path: &Path) -> bool {
    is_canonical_clip_protected(&canonical_or_raw(path))
}

fn is_canonical_clip_protected(path: &Path) -> bool {
    let map = protected_map().lock().unwrap_or_else(|e| e.into_inner());
    map.get(path).copied().unwrap_or(0) > 0
}

fn is_single_safe_filename(name: &str) -> bool {
    if name.is_empty() || name == "." || name == ".." || name == CLIPS_REGISTRY_FILE {
        return false;
    }
    if name.contains('/') || name.contains('\\') || name.contains('\0') {
        return false;
    }
    let mut comps = Path::new(name).components();
    matches!(comps.next(), Some(Component::Normal(_))) && comps.next().is_none()
}

fn modified_ns(meta: &std::fs::Metadata) -> u128 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos())
}

fn unix_dev_ino(meta: &std::fs::Metadata) -> (Option<u64>, Option<u64>) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (Some(meta.dev()), Some(meta.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        (None, None)
    }
}

/// Быстрый стабильный отпечаток файла (FNV-1a по длине, первым и последним 4 КиБ).
/// Позволяет распознать внешнюю подмену/перезапись файла без хеширования гигабайтов.
fn compute_fingerprint(path: &Path, size: u64) -> std::io::Result<u64> {
    let mut f = std::fs::File::open(path)?;
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut mix = |bytes: &[u8]| {
        for &b in bytes {
            hash ^= b as u64;
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    };
    mix(&size.to_le_bytes());
    let mut buf = [0u8; FINGERPRINT_CHUNK];
    let n = f.read(&mut buf)?;
    mix(&buf[..n]);
    if size > FINGERPRINT_CHUNK as u64 {
        let tail_start = size - FINGERPRINT_CHUNK as u64;
        f.seek(SeekFrom::Start(tail_start))?;
        let n2 = f.read(&mut buf)?;
        mix(&buf[..n2]);
    }
    Ok(hash)
}

/// Строит запись реестра для обычного файла строго внутри `dir`.
fn build_managed_entry(dir: &Path, path: &Path) -> Result<ManagedClip> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .context("имя файла клипа не в UTF-8")?;
    if !is_single_safe_filename(name) {
        bail!("небезопасное имя файла для реестра: {name:?}");
    }
    let canon_dir = std::fs::canonicalize(dir)
        .with_context(|| format!("не удалось канонизировать {}", dir.display()))?;
    let meta = std::fs::symlink_metadata(path)
        .with_context(|| format!("не удалось прочитать метаданные {}", path.display()))?;
    if !meta.file_type().is_file() {
        bail!(
            "в реестр можно добавлять только обычный файл: {}",
            path.display()
        );
    }
    let canon_file = std::fs::canonicalize(path)
        .with_context(|| format!("не удалось канонизировать {}", path.display()))?;
    if canon_file.parent() != Some(canon_dir.as_path()) {
        bail!(
            "файл {} находится за пределами каталога {}",
            path.display(),
            dir.display()
        );
    }
    let size = meta.len();
    let fp = compute_fingerprint(&canon_file, size)
        .with_context(|| format!("не удалось вычислить отпечаток {}", path.display()))?;
    let (unix_dev, unix_ino) = unix_dev_ino(&meta);
    Ok(ManagedClip {
        name: name.to_owned(),
        size,
        modified_ns: modified_ns(&meta),
        fingerprint: fp,
        unix_dev,
        unix_ino,
    })
}

fn registry_path(dir: &Path) -> PathBuf {
    dir.join(CLIPS_REGISTRY_FILE)
}

fn load_registry(dir: &Path) -> RegistryLoad {
    let reg_path = registry_path(dir);
    let meta = match std::fs::symlink_metadata(&reg_path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return RegistryLoad::Missing,
        Err(e) => return RegistryLoad::Corrupt(format!("не удалось прочитать реестр: {e}")),
    };
    if !meta.file_type().is_file() {
        return RegistryLoad::Corrupt("файл реестра клипов не является обычным файлом".into());
    }
    let raw = match std::fs::read(&reg_path) {
        Ok(b) => b,
        Err(e) => return RegistryLoad::Corrupt(format!("ошибка чтения реестра: {e}")),
    };
    match serde_json::from_slice::<RegistryFile>(&raw) {
        Ok(file) if file.version == REGISTRY_VERSION => RegistryLoad::Loaded(file),
        Ok(file) => {
            RegistryLoad::Corrupt(format!("неподдерживаемая версия реестра: {}", file.version))
        }
        Err(e) => RegistryLoad::Corrupt(format!("реестр клипов повреждён: {e}")),
    }
}

fn store_registry_atomic(dir: &Path, reg: &RegistryFile) -> Result<()> {
    std::fs::create_dir_all(dir)
        .with_context(|| format!("не удалось создать {}", dir.display()))?;
    let reg_path = registry_path(dir);
    // Отказываемся писать, если на месте реестра подсунули symlink/junction.
    if let Ok(meta) = std::fs::symlink_metadata(&reg_path) {
        if !meta.file_type().is_file() {
            bail!(
                "путь реестра {} не является обычным файлом",
                reg_path.display()
            );
        }
    }
    let payload =
        serde_json::to_vec_pretty(reg).context("не удалось сериализовать реестр клипов")?;
    let seq = REG_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(
        "{CLIPS_REGISTRY_FILE}.{}.{seq}.tmp",
        std::process::id()
    ));
    let write_res = (|| -> Result<()> {
        let mut f = std::fs::File::create(&tmp)
            .with_context(|| format!("не удалось создать {}", tmp.display()))?;
        f.write_all(&payload)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, &reg_path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| {
            format!("не удалось атомарно обновить реестр {}", reg_path.display())
        });
    }
    Ok(())
}

/// Регистрирует успешно сохранённый или экспортированный клип в реестре его папки.
///
/// Если реестр повреждён, намеренно не перезаписывает его (fail-safe).
pub fn register_managed_clip(path: &Path) -> Result<()> {
    let dir = path
        .parent()
        .context("у пути клипа нет родительского каталога")?;
    let lock = dir_lock(dir);
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());

    let entry = build_managed_entry(dir, path)?;
    let mut reg = match load_registry(dir) {
        RegistryLoad::Missing => RegistryFile {
            version: REGISTRY_VERSION,
            clips: Vec::new(),
        },
        RegistryLoad::Loaded(r) => r,
        RegistryLoad::Corrupt(reason) => {
            log::warn!(
                "реестр клипов в {} повреждён ({reason}); регистрация пропущена",
                dir.display()
            );
            bail!("{reason}");
        }
    };
    reg.clips.retain(|c| c.name != entry.name);
    reg.clips.push(entry);
    store_registry_atomic(dir, &reg)
}

/// Обновляет запись в реестре после переименования `old_path` → `new_path`.
///
/// Если `old_path` не был зарегистрирован (сторонний файл), `new_path` тоже
/// не регистрируется.
pub fn rename_managed_clip(old_path: &Path, new_path: &Path) -> Result<()> {
    let Some(old_dir) = old_path.parent() else {
        return Ok(());
    };
    let Some(new_dir) = new_path.parent() else {
        return Ok(());
    };
    let Some(old_name) = old_path.file_name().and_then(|n| n.to_str()) else {
        return Ok(());
    };

    let same_dir = std::fs::canonicalize(old_dir)
        .ok()
        .zip(std::fs::canonicalize(new_dir).ok())
        .map_or(old_dir == new_dir, |(a, b)| a == b);

    if same_dir {
        let lock = dir_lock(old_dir);
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut reg = match load_registry(old_dir) {
            RegistryLoad::Loaded(r) => r,
            RegistryLoad::Missing => return Ok(()),
            RegistryLoad::Corrupt(reason) => {
                log::warn!("реестр клипов повреждён ({reason}); переименование не записано");
                return Ok(());
            }
        };
        let existed = reg.clips.iter().any(|c| c.name == old_name);
        if !existed {
            return Ok(());
        }
        let updated = build_managed_entry(new_dir, new_path)?;
        reg.clips
            .retain(|c| c.name != old_name && c.name != updated.name);
        reg.clips.push(updated);
        store_registry_atomic(old_dir, &reg)
    } else {
        let was_managed = {
            let lock = dir_lock(old_dir);
            let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            match load_registry(old_dir) {
                RegistryLoad::Loaded(mut reg) => {
                    let before = reg.clips.len();
                    reg.clips.retain(|c| c.name != old_name);
                    let removed = reg.clips.len() < before;
                    if removed {
                        let _ = store_registry_atomic(old_dir, &reg);
                    }
                    removed
                }
                _ => false,
            }
        };
        if was_managed {
            register_managed_clip(new_path)?;
        }
        Ok(())
    }
}

/// Убирает клип из реестра после явного удаления пользователем.
pub fn unregister_managed_clip(path: &Path) {
    let Some(dir) = path.parent() else {
        return;
    };
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    let lock = dir_lock(dir);
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    if let RegistryLoad::Loaded(mut reg) = load_registry(dir) {
        let before = reg.clips.len();
        reg.clips.retain(|c| c.name != name);
        if reg.clips.len() < before {
            if let Err(e) = store_registry_atomic(dir, &reg) {
                log::warn!("не удалось обновить реестр после удаления: {e:#}");
            }
        }
    }
}

/// Проверяет, числится ли файл в реестре управляемых клипов своей папки
/// с подтверждённой целостностью метаданных и отпечатка.
pub fn is_managed_clip(path: &Path) -> bool {
    let Some(dir) = path.parent() else {
        return false;
    };
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let Ok(canon_dir) = std::fs::canonicalize(dir) else {
        return false;
    };
    let lock = dir_lock(dir);
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let RegistryLoad::Loaded(reg) = load_registry(dir) else {
        return false;
    };
    reg.clips
        .iter()
        .find(|c| c.name == name)
        .is_some_and(|entry| verify_managed_entry(&canon_dir, entry).is_some())
}

/// Подтверждает, что запись реестра всё ещё указывает на тот же самый обычный
/// файл строго внутри `canon_dir` (не symlink/junction, не изменён извне).
fn verify_managed_entry(
    canon_dir: &Path,
    entry: &ManagedClip,
) -> Option<(PathBuf, std::time::SystemTime, u64)> {
    let (path, modified, size) = check_managed_metadata(canon_dir, entry)?;
    (compute_fingerprint(&path, size).ok()? == entry.fingerprint).then_some((path, modified, size))
}

/// Проверяет метаданные записи без чтения содержимого клипа.
fn check_managed_metadata(
    canon_dir: &Path,
    entry: &ManagedClip,
) -> Option<(PathBuf, std::time::SystemTime, u64)> {
    if !is_single_safe_filename(&entry.name) {
        return None;
    }
    let candidate = canon_dir.join(&entry.name);
    let meta = std::fs::symlink_metadata(&candidate).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let canon_file = std::fs::canonicalize(&candidate).ok()?;
    if canon_file.parent() != Some(canon_dir) {
        return None;
    }
    if meta.len() != entry.size || modified_ns(&meta) != entry.modified_ns {
        return None;
    }
    let (dev, ino) = unix_dev_ino(&meta);
    if entry.unix_dev.is_some() && entry.unix_dev != dev {
        return None;
    }
    if entry.unix_ino.is_some() && entry.unix_ino != ino {
        return None;
    }
    let modified = meta.modified().unwrap_or(UNIX_EPOCH);
    Some((canon_file, modified, meta.len()))
}

/// Подбирает свободное имя вида `replay_2026-09-21_00-14-37.mp4`.
pub fn clip_path(dir: &Path, stamp: &str) -> PathBuf {
    let mut out = dir.join(format!("replay_{stamp}.mp4"));
    let mut n = 1;
    // Не затираем клипы, сохранённые в ту же секунду.
    while out.exists() {
        out = dir.join(format!("replay_{stamp}_{n}.mp4"));
        n += 1;
    }
    out
}

/// Звуковая дорожка клипа: кадры плюс caps, с которыми их отдал кодировщик.
pub struct AudioTrack<'a> {
    pub frames: &'a [Frame],
    pub caps: &'a str,
}

/// Ремьюксирует кадры в mp4. `frames` должен начинаться с keyframe.
pub fn write_clip(frames: &[Frame], fps: u32, out: &Path) -> Result<()> {
    write_clip_with_tracks(frames, fps, &[], out)
}

/// То же, но с одной дорожкой звука. Ни видео, ни звук не перекодируются.
pub fn write_clip_with_audio(
    frames: &[Frame],
    fps: u32,
    audio: Option<AudioTrack<'_>>,
    out: &Path,
) -> Result<()> {
    let tracks: Vec<AudioTrack<'_>> = audio.into_iter().collect();
    write_clip_with_tracks(frames, fps, &tracks, out)
}

/// Временное имя, под которым клип пишется до успешного завершения.
///
/// mp4mux дописывает moov только в самом конце. Пока запись идёт под этим
/// именем, библиотека клипов её не видит (расширение не .mp4), а падение
/// процесса посреди записи не оставляет в папке битый клип.
pub fn part_path(out: &Path) -> PathBuf {
    let mut name = out.file_name().unwrap_or_default().to_os_string();
    name.push(".part");
    out.with_file_name(name)
}

/// Наш ли это недописанный файл: `replay_*.mp4.part` — клип или экспорт.
///
/// Папку клипов выбирает пользователь, и там могут лежать чужие `.part`
/// (недокачанные файлы браузера, yt-dlp) — их трогать нельзя.
fn is_own_part(name: &str) -> bool {
    name.starts_with("replay_") && name.ends_with(".mp4.part")
}

/// Убирает огрызки `replay_*.mp4.part`, оставшиеся от прошлого запуска.
///
/// Вызывать до начала записи и экспорта: экземпляр у нас один, так что
/// нашей незаконченной записи от живого процесса здесь быть не может.
pub fn remove_stale_parts(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_part = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(is_own_part);
        if is_part && std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_file()) {
            match std::fs::remove_file(&path) {
                Ok(()) => log::info!("убран недописанный файл {}", path.display()),
                Err(e) => log::warn!("не удалось убрать {}: {e}", path.display()),
            }
        }
    }
}

/// Удаляет самые старые управляемые клипы из реестра (вместе с их превью),
/// пока их суммарный размер в `dir` превышает `max_gb` ГБ.
///
/// Если `max_gb <= 0.0` (или не конечное число), ничего не делает.
/// Никогда не удаляет `keep`, защищённые активными операциями клипы,
/// сторонние файлы (даже с префиксом `replay_`), симлинки и изменённые извне файлы.
pub fn enforce_clips_limit(dir: &Path, max_gb: f64, keep: &Path) -> Vec<PathBuf> {
    enforce_clips_limit_report(dir, max_gb, keep).removed
}

/// То же, что `enforce_clips_limit`, но с отчётом (включая предупреждение, если
/// лимит не удалось соблюсти или реестр повреждён).
pub fn enforce_clips_limit_report(dir: &Path, max_gb: f64, keep: &Path) -> RotationReport {
    if !max_gb.is_finite() || max_gb <= 0.0 {
        return RotationReport::default();
    }
    let bytes = max_gb * (1024.0 * 1024.0 * 1024.0);
    let limit_bytes = if bytes >= u64::MAX as f64 {
        u64::MAX
    } else {
        bytes.round() as u64
    };
    if limit_bytes == 0 {
        return RotationReport::default();
    }
    enforce_clips_limit_bytes_report(dir, limit_bytes, keep)
}

/// Внутренняя реализация авторотации с точным лимитом в байтах.
pub fn enforce_clips_limit_bytes(dir: &Path, limit_bytes: u64, keep: &Path) -> Vec<PathBuf> {
    enforce_clips_limit_bytes_report(dir, limit_bytes, keep).removed
}

/// То же, с подробным `RotationReport`.
pub fn enforce_clips_limit_bytes_report(
    dir: &Path,
    limit_bytes: u64,
    keep: &Path,
) -> RotationReport {
    let mut report = RotationReport {
        limit_bytes,
        ..RotationReport::default()
    };
    if limit_bytes == 0 {
        return report;
    }
    let Ok(canon_dir) = std::fs::canonicalize(dir) else {
        return report;
    };

    let lock = dir_lock(dir);
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());

    let mut reg = match load_registry(dir) {
        RegistryLoad::Missing => return report,
        RegistryLoad::Loaded(r) => r,
        RegistryLoad::Corrupt(reason) => {
            log::warn!(
                "авторотация пропущена (fail-safe): {reason} в {}",
                dir.display()
            );
            report.warning = Some(format!(
                "реестр клипов повреждён — авторотация пропущена для безопасности ({reason})"
            ));
            return report;
        }
    };

    let keep_canon = canonical_or_raw(keep);
    let is_keep = |canon_p: &Path, orig_p: &Path| {
        canon_p == keep_canon || orig_p == keep || orig_p == keep_canon
    };

    let mut total: u64 = 0;
    let mut removable = Vec::new();
    let mut valid_names: Vec<ManagedClip> = Vec::with_capacity(reg.clips.len());
    let mut registry_dirty = false;
    let mut skipped_protected = 0usize;

    for entry in reg.clips.drain(..) {
        let Some((canon_path, modified, size)) = check_managed_metadata(&canon_dir, &entry) else {
            // Симлинк, выход за границы папки, удаление или изменение файла.
            registry_dirty = true;
            continue;
        };

        total = total.saturating_add(size);
        let raw_path = dir.join(&entry.name);
        if is_keep(&canon_path, &raw_path) || is_canonical_clip_protected(&canon_path) {
            skipped_protected += 1;
        } else {
            removable.push((modified, raw_path, valid_names.len()));
        }
        valid_names.push(entry);
    }

    reg.clips = valid_names;

    if total > limit_bytes {
        // Сначала самые старые по времени изменения; при равном mtime — по имени.
        removable.sort_unstable();
        let mut obsolete = std::collections::HashSet::new();
        for (_, path, index) in removable {
            if total <= limit_bytes {
                break;
            }
            if is_clip_protected(&path) {
                skipped_protected += 1;
                continue;
            }

            // Перепроверяем метаданные и читаем отпечаток только перед удалением.
            let entry = &reg.clips[index];
            let Some((canon_path, _, size)) = verify_managed_entry(&canon_dir, entry) else {
                log::warn!(
                    "авторотация: файл {} изменён извне или не прошёл проверку безопасности — пропущен",
                    path.display()
                );
                obsolete.insert(index);
                total = total.saturating_sub(entry.size);
                continue;
            };
            if is_keep(&canon_path, &path) || is_canonical_clip_protected(&canon_path) {
                skipped_protected += 1;
                continue;
            }

            // Отпечаток читается с диска: после чтения ещё раз проверяем путь.
            if !check_managed_metadata(&canon_dir, entry)
                .is_some_and(|(current_path, _, _)| current_path == canon_path)
            {
                log::warn!(
                    "авторотация: путь {} изменился перед удалением",
                    path.display()
                );
                continue;
            }

            match std::fs::remove_file(&canon_path) {
                Ok(()) => {
                    crate::thumbs::remove_thumb(&canon_path);
                    obsolete.insert(index);
                    total = total.saturating_sub(size);
                    log::info!(
                        "авторотация: удалён старый клип {} ({:.1} МБ)",
                        path.display(),
                        size as f64 / 1e6
                    );
                    report.removed.push(path);
                }
                Err(e) => log::warn!("авторотация: не удалось удалить {}: {e}", path.display()),
            }
        }
        if !obsolete.is_empty() {
            registry_dirty = true;
            let mut index = 0;
            reg.clips.retain(|_| {
                let keep = !obsolete.contains(&index);
                index += 1;
                keep
            });
        }
    }

    if registry_dirty {
        if let Err(e) = store_registry_atomic(dir, &reg) {
            log::warn!("авторотация: не удалось сохранить реестр клипов: {e:#}");
        }
    }

    report.remaining_bytes = total;
    if total > limit_bytes {
        report.limit_exceeded = true;
        let msg = if skipped_protected > 0 {
            format!(
                "лимит папки клипов ({}) превышен ({}): активные или только что сохранённые клипы не удалены",
                fmt_bytes_short(limit_bytes),
                fmt_bytes_short(total),
            )
        } else {
            format!(
                "не удалось уложиться в лимит папки клипов ({}): осталось {}",
                fmt_bytes_short(limit_bytes),
                fmt_bytes_short(total),
            )
        };
        log::warn!("авторотация: {msg}");
        report.warning = Some(msg);
    }
    report
}

fn fmt_bytes_short(bytes: u64) -> String {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    if bytes as f64 >= GIB {
        format!("{:.2} ГБ", bytes as f64 / GIB)
    } else if bytes as f64 >= MIB {
        format!("{:.1} МБ", bytes as f64 / MIB)
    } else {
        format!("{bytes} Б")
    }
}

/// Ремьюксирует H.264 и любое число звуковых дорожек в один mp4.
pub fn write_clip_with_tracks(
    frames: &[Frame],
    fps: u32,
    audio: &[AudioTrack<'_>],
    out: &Path,
) -> Result<()> {
    write_clip_as(VideoCodec::H264, frames, fps, audio, out)
}

/// Ремьюксирует видео кодека `codec` и любое число звуковых дорожек в mp4.
///
/// Дорожки идут в файл в порядке `audio`, каждая — отдельным потоком mp4
/// со своими caps. Ни видео, ни звук не перекодируются.
pub fn write_clip_as(
    codec: VideoCodec,
    frames: &[Frame],
    fps: u32,
    audio: &[AudioTrack<'_>],
    out: &Path,
) -> Result<()> {
    if frames.is_empty() {
        bail!("буфер пуст — нечего сохранять");
    }
    debug_assert!(frames[0].keyframe, "клип обязан начинаться с keyframe");

    // Звук без кадров — не ошибка: источник мог быть выключен или молчать.
    let audio: Vec<&AudioTrack<'_>> = audio.iter().filter(|a| !a.frames.is_empty()).collect();
    let audio_desc: String = (0..audio.len())
        .map(|i| format!(" appsrc name=asrc{i} is-live=false format=time block=true ! mux."))
        .collect();
    let desc = format!(
        "appsrc name=src is-live=false format=time block=true caps={caps} ! \
         {parser} ! mp4mux name=mux faststart=true ! \
         filesink name=output{audio_desc}",
        caps = codec.mux_caps(fps),
        parser = codec.mux_parser(),
    );
    let pipeline = gst::parse::launch(&desc)
        .context("не удалось собрать конвейер мьюксинга")?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow::anyhow!("parse::launch вернул не Pipeline"))?;

    let part = part_path(out);
    crate::platform::set_file_location(&pipeline, "output", &part)?;

    let src = pipeline
        .by_name("src")
        .context("в конвейере нет элемента с name=src")?
        .downcast::<gst_app::AppSrc>()
        .map_err(|_| anyhow::anyhow!("элемент src не является appsrc"))?;

    // Caps звука ставим объектом, а не строкой в описании: у Opus там
    // заголовок, который нельзя терять при склейке описания конвейера.
    let mut asrcs = Vec::with_capacity(audio.len());
    for (i, track) in audio.iter().enumerate() {
        let name = format!("asrc{i}");
        let asrc = pipeline
            .by_name(&name)
            .with_context(|| format!("в конвейере нет элемента с name={name}"))?
            .downcast::<gst_app::AppSrc>()
            .map_err(|_| anyhow::anyhow!("элемент {name} не является appsrc"))?;
        let caps = gst::Caps::from_str(track.caps)
            .with_context(|| format!("не разобрать caps звука: {}", track.caps))?;
        asrc.set_caps(Some(&caps));
        asrcs.push(asrc);
    }

    pipeline
        .set_state(gst::State::Playing)
        .context("конвейер мьюксинга не запустился")?;

    // Дорожки заполняются параллельно, и это обязательно.
    //
    // appsrc держит в очереди 200 КБ и при block=true засыпает на
    // push_buffer, когда очередь полна. mp4mux выравнивает дорожки по
    // времени и не забирает видео вперёд звука. Если сложить всё видео
    // сначала, на клипе крупнее очереди push_buffer блокируется навсегда:
    // звук в мультиплексор так и не попадёт. У каждой дорожки — своя очередь
    // и свой поток, поэтому мультиплексор движется при любом их числе.
    let base = frames[0].pts;
    let bus = pipeline.bus().context("у конвейера мьюксинга нет шины")?;
    let result = std::thread::scope(|scope| {
        let video = scope.spawn(|| push_frames(&src, frames, fps));
        // Видео и звук режутся из одного конвейера, поэтому базу времени
        // берём общую — по первому видеокадру.
        let sounds: Vec<_> = asrcs
            .iter()
            .zip(&audio)
            .map(|(asrc, track)| scope.spawn(move || push_audio(asrc, track.frames, base)))
            .collect();
        // Пока дорожки заливаются, шину нужно слушать.
        //
        // Если mp4mux падает посреди записи, поток appsrc встаёт, очередь
        // больше не разбирается, и push_buffer с block=true засыпает навсегда.
        // Ошибка при этом уже лежит на шине; join без её чтения не вернётся.
        // Перевод конвейера в NULL будит заблокированные push_buffer.
        let event = watch_bus(&bus, || {
            video.is_finished() && sounds.iter().all(|h| h.is_finished())
        });
        if let BusEvent::Error(_) = event {
            let _ = pipeline.set_state(gst::State::Null);
        }
        let video = video
            .join()
            .map_err(|_| anyhow::anyhow!("поток видео упал"))?;
        let mut sound = Ok(());
        for h in sounds {
            let r = h.join().map_err(|_| anyhow::anyhow!("поток звука упал"))?;
            sound = sound.and(r);
        }
        // Ошибка шины первична: потоки после NULL сообщают лишь «flushing».
        match event {
            BusEvent::Error(e) => Err(e),
            BusEvent::Eos => video.and(sound),
            BusEvent::Nothing => video.and(sound).and_then(|()| wait_for_eos(&pipeline)),
        }
    });
    // Состояние сбрасываем в любом случае, иначе останется висеть filesink.
    let _ = pipeline.set_state(gst::State::Null);
    let result = result.and_then(|()| {
        std::fs::rename(&part, out).with_context(|| {
            format!(
                "не удалось переименовать {} в {}",
                part.display(),
                out.display()
            )
        })
    });
    if let Err(e) = result {
        // mp4mux уже создал файл, но не дописал moov — такой огрызок не нужен.
        match std::fs::remove_file(&part) {
            Ok(()) => {}
            Err(rm) if rm.kind() == std::io::ErrorKind::NotFound => {}
            Err(rm) => log::warn!("не удалось удалить недописанный {}: {rm}", part.display()),
        }
        return Err(e);
    }
    Ok(())
}

/// Что пришло на шину, пока заливались дорожки.
enum BusEvent {
    Nothing,
    /// Мультиплексор успел закончить раньше, чем мы заметили конец заливки.
    Eos,
    Error(anyhow::Error),
}

/// Слушает шину, пока `done()` не скажет, что заливка закончена.
///
/// EOS тоже ловим здесь: `timed_pop_filtered` выбрасывает сообщения, не
/// попавшие в фильтр, и потерянный EOS превратился бы в ложный таймаут.
fn watch_bus(bus: &gst::Bus, done: impl Fn() -> bool) -> BusEvent {
    while !done() {
        let Some(msg) = bus.timed_pop_filtered(
            gst::ClockTime::from_mseconds(50),
            &[gst::MessageType::Eos, gst::MessageType::Error],
        ) else {
            continue;
        };
        return match msg.view() {
            gst::MessageView::Eos(_) => BusEvent::Eos,
            gst::MessageView::Error(e) => BusEvent::Error(anyhow::anyhow!(
                "ошибка мьюксинга: {} ({:?})",
                e.error(),
                e.debug()
            )),
            _ => unreachable!("шина отфильтрована на EOS и ERROR"),
        };
    }
    BusEvent::Nothing
}

/// Вычитает базу времени с защитой от отрицательной разницы (аномальный/fallback PTS),
/// чтобы преобразование в `u64` не оборачивалось в гигантский timestamp.
fn relative_pts(pts: i64, base: i64) -> gst::ClockTime {
    gst::ClockTime::from_nseconds(pts.saturating_sub(base).max(0) as u64)
}

fn push_frames(src: &gst_app::AppSrc, frames: &[Frame], fps: u32) -> Result<()> {
    let base = frames[0].pts;
    let frame_ns = NS / fps.max(1) as i64;

    for (i, f) in frames.iter().enumerate() {
        let mut gbuf = gst::Buffer::from_slice(f.data.clone());
        {
            let b = gbuf
                .get_mut()
                .expect("буфер только что создан, ссылка одна");
            let pts = relative_pts(f.pts, base);
            b.set_pts(pts);
            b.set_dts(pts);
            // Длительность — до следующего кадра, для последнего берём 1/fps.
            let next = frames
                .get(i + 1)
                .map_or(f.pts.saturating_add(frame_ns), |n| n.pts);
            b.set_duration(gst::ClockTime::from_nseconds(
                next.saturating_sub(f.pts).max(0) as u64,
            ));
            if !f.keyframe {
                b.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }
        src.push_buffer(gbuf)
            .map_err(|e| anyhow::anyhow!("appsrc отверг кадр {i}: {e:?}"))?;
    }
    src.end_of_stream()
        .map_err(|e| anyhow::anyhow!("не удалось закрыть поток: {e:?}"))?;
    Ok(())
}

/// Кладёт звуковые кадры, выравнивая их по той же базе, что и видео.
fn push_audio(src: &gst_app::AppSrc, frames: &[Frame], base: i64) -> Result<()> {
    for (i, f) in frames.iter().enumerate() {
        let mut gbuf = gst::Buffer::from_slice(f.data.clone());
        {
            let b = gbuf
                .get_mut()
                .expect("буфер только что создан, ссылка одна");
            // Кадр мог начаться до начала клипа — прижимаем его к нулю,
            // иначе mp4mux получит отрицательный timestamp.
            let pts = relative_pts(f.pts, base);
            b.set_pts(pts);
            b.set_dts(pts);
            if let Some(next) = frames.get(i + 1) {
                b.set_duration(gst::ClockTime::from_nseconds(
                    next.pts.saturating_sub(f.pts).max(0) as u64,
                ));
            }
        }
        src.push_buffer(gbuf)
            .map_err(|e| anyhow::anyhow!("appsrc отверг звуковой кадр {i}: {e:?}"))?;
    }
    src.end_of_stream()
        .map_err(|e| anyhow::anyhow!("не удалось закрыть звуковой поток: {e:?}"))?;
    Ok(())
}

/// Ждём EOS на шине — только после него mp4mux дописал moov.
///
/// Шину берём у конвейера, а не у элемента: у элементной шины не заведён
/// poll, и `timed_pop_filtered` на ней падает с GStreamer-CRITICAL.
fn wait_for_eos(pipeline: &gst::Pipeline) -> Result<()> {
    let bus = pipeline.bus().context("у конвейера мьюксинга нет шины")?;
    match bus.timed_pop_filtered(
        MUX_TIMEOUT,
        &[gst::MessageType::Eos, gst::MessageType::Error],
    ) {
        None => bail!("мьюксинг не завершился за {} с", MUX_TIMEOUT.seconds()),
        Some(msg) => match msg.view() {
            gst::MessageView::Eos(_) => Ok(()),
            gst::MessageView::Error(e) => {
                bail!("ошибка мьюксинга: {} ({:?})", e.error(), e.debug())
            }
            _ => unreachable!("шина отфильтрована на EOS и ERROR"),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_pts_clamps_negative_delta_to_zero() {
        assert_eq!(relative_pts(1_000, 1_500), gst::ClockTime::ZERO);
        assert_eq!(relative_pts(i64::MIN, 100), gst::ClockTime::ZERO);
        assert_eq!(
            relative_pts(2_500, 1_000),
            gst::ClockTime::from_nseconds(1_500)
        );
    }

    #[test]
    fn clip_path_avoids_collisions() {
        let dir = std::env::temp_dir().join(format!("replay-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let first = clip_path(&dir, "2026-01-01_00-00-00");
        assert!(first.ends_with("replay_2026-01-01_00-00-00.mp4"));
        std::fs::write(&first, b"x").unwrap();
        let second = clip_path(&dir, "2026-01-01_00-00-00");
        assert!(
            second.ends_with("replay_2026-01-01_00-00-00_1.mp4"),
            "{second:?}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn part_path_hides_clip_from_library() {
        let part = part_path(Path::new("/x/replay_2026-01-01_00-00-00.mp4"));
        assert_eq!(part, Path::new("/x/replay_2026-01-01_00-00-00.mp4.part"));
        assert_ne!(part.extension().and_then(|e| e.to_str()), Some("mp4"));
    }

    #[test]
    fn stale_parts_are_removed_and_clips_kept() {
        let dir = std::env::temp_dir().join(format!("replay-parts-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let clip = dir.join("replay_a.mp4");
        let part = dir.join("replay_b.mp4.part");
        let other = dir.join("notes.part");
        let foreign = dir.join("talk.mp4.part");
        for p in [&clip, &part, &other, &foreign] {
            std::fs::write(p, b"x").unwrap();
        }
        remove_stale_parts(&dir);
        assert!(clip.exists(), "готовый клип удалён");
        assert!(!part.exists(), "огрызок остался");
        assert!(other.exists(), "чужой файл удалён");
        assert!(foreign.exists(), "чужая недокачка удалена");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn empty_frames_rejected() {
        let e = write_clip(&[], 60, Path::new("/tmp/none.mp4")).unwrap_err();
        assert!(e.to_string().contains("буфер пуст"), "{e}");
    }

    fn make_timed_file(dir: &Path, name: &str, bytes: usize, age_secs: u64, fill: u8) -> PathBuf {
        use std::time::{Duration, SystemTime};
        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let p = dir.join(name);
        let f = std::fs::File::create(&p).unwrap();
        std::io::Write::write_all(&mut &f, &vec![fill; bytes]).unwrap();
        f.set_modified(base + Duration::from_secs(age_secs))
            .unwrap();
        p
    }

    #[test]
    fn clips_limit_removes_oldest_and_thumbs_keeps_newest_and_foreign() {
        let dir = std::env::temp_dir().join(format!("replay-rot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // 3 зарегистрированных клипа по 400 Б (итого 1200 Б) +
        // 2 сторонних mp4, включая файл с префиксом `replay_`!
        let oldest = make_timed_file(&dir, "replay_2026-01-01_00-00-01.mp4", 400, 10, 0xAA);
        let middle = make_timed_file(&dir, "replay_2026-01-01_00-00-02.mp4", 400, 20, 0xBB);
        let newest = make_timed_file(&dir, "replay_2026-01-01_00-00-03.mp4", 400, 30, 0xCC);
        let foreign_movie = make_timed_file(&dir, "movie.mp4", 5000, 1, 0x11);
        let foreign_replay_prefix =
            make_timed_file(&dir, "replay_user_vacation.mp4", 5000, 2, 0x22);

        register_managed_clip(&oldest).unwrap();
        register_managed_clip(&middle).unwrap();
        register_managed_clip(&newest).unwrap();

        // Кладём фейковое превью для самого старого клипа — оно должно удалиться.
        let old_thumb = crate::thumbs::thumb_path(&oldest);
        if let Some(parent) = old_thumb.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&old_thumb, b"\xFF\xD8\xFF\xD9").unwrap();

        // При лимите 0.0 ничего не удаляется.
        assert!(enforce_clips_limit(&dir, 0.0, &newest).is_empty());
        assert!(oldest.exists());

        // При лимите 900 Б удаляется только самый старый (1200 -> 800 <= 900).
        let removed = enforce_clips_limit_bytes(&dir, 900, &newest);
        assert_eq!(removed, vec![oldest.clone()]);
        assert!(!oldest.exists(), "самый старый клип должен быть удалён");
        assert!(!old_thumb.exists(), "превью удалённого клипа осталось");
        assert!(middle.exists(), "средний клип не должен был удалиться");
        assert!(newest.exists(), "только что сохранённый клип удалён");
        assert!(foreign_movie.exists(), "чужой .mp4 удалён");
        assert!(
            foreign_replay_prefix.exists(),
            "сторонний replay_*.mp4 без регистрации НЕ должен удаляться"
        );

        // Даже если лимит меньше самого `keep`, `keep` никогда не удаляется,
        // а отчёт предупреждает о превышении лимита.
        let report2 = enforce_clips_limit_bytes_report(&dir, 100, &newest);
        assert_eq!(report2.removed, vec![middle.clone()]);
        assert!(report2.limit_exceeded);
        assert!(report2.warning.is_some());
        assert!(!middle.exists());
        assert!(
            newest.exists(),
            "только что сохранённый файл нельзя удалять"
        );
        assert!(foreign_movie.exists(), "чужой .mp4 нельзя удалять");
        assert!(foreign_replay_prefix.exists());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn renamed_and_exported_clips_remain_managed_while_foreign_rename_stays_unmanaged() {
        let dir = std::env::temp_dir().join(format!("replay-rot-ren-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let clip1 = make_timed_file(&dir, "replay_01.mp4", 400, 10, 0x10);
        let exported = make_timed_file(&dir, "boss_cut.mp4", 400, 20, 0x20);
        let newest = make_timed_file(&dir, "replay_03.mp4", 400, 30, 0x30);
        let foreign = make_timed_file(&dir, "external.mp4", 2000, 1, 0x40);

        register_managed_clip(&clip1).unwrap();
        register_managed_clip(&exported).unwrap();
        register_managed_clip(&newest).unwrap();

        // Пользователь переименовал клип из replay_*.mp4 в highlight.mp4.
        let renamed = dir.join("highlight.mp4");
        std::fs::rename(&clip1, &renamed).unwrap();
        rename_managed_clip(&clip1, &renamed).unwrap();
        assert!(is_managed_clip(&renamed));

        // Переименование стороннего файла НЕ делает его управляемым.
        let foreign_renamed = dir.join("replay_still_foreign.mp4");
        std::fs::rename(&foreign, &foreign_renamed).unwrap();
        rename_managed_clip(&foreign, &foreign_renamed).unwrap();
        assert!(!is_managed_clip(&foreign_renamed));

        // Лимит 850 Б: 1200 Б → должен удалиться самый старый (`highlight.mp4`).
        let removed = enforce_clips_limit_bytes(&dir, 850, &newest);
        assert_eq!(removed, vec![renamed.clone()]);
        assert!(!renamed.exists());
        assert!(exported.exists());
        assert!(newest.exists());
        assert!(foreign_renamed.exists());

        // Лимит 450 Б: удаляется и экспортированный `boss_cut.mp4`.
        let removed2 = enforce_clips_limit_bytes(&dir, 450, &newest);
        assert_eq!(removed2, vec![exported.clone()]);
        assert!(!exported.exists());
        assert!(newest.exists());
        assert!(foreign_renamed.exists());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn corrupt_registry_is_fail_safe_and_deletes_nothing() {
        let dir = std::env::temp_dir().join(format!("replay-rot-corrupt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let clip = make_timed_file(&dir, "replay_01.mp4", 500, 10, 0xAA);
        let newest = make_timed_file(&dir, "replay_02.mp4", 500, 20, 0xBB);
        register_managed_clip(&clip).unwrap();
        register_managed_clip(&newest).unwrap();

        // Портим файл реестра.
        std::fs::write(registry_path(&dir), b"{not valid json!!!").unwrap();

        let report = enforce_clips_limit_bytes_report(&dir, 100, &newest);
        assert!(
            report.removed.is_empty(),
            "при битом реестре нельзя удалять"
        );
        assert!(report.warning.is_some());
        assert!(clip.exists());
        assert!(newest.exists());

        // Неподдерживаемая версия реестра — тоже fail-safe.
        std::fs::write(
            registry_path(&dir),
            br#"{"version": 999, "clips": [{"name":"replay_01.mp4","size":500,"modified_ns":0,"fingerprint":0}]}"#,
        )
        .unwrap();
        let report2 = enforce_clips_limit_bytes_report(&dir, 100, &newest);
        assert!(report2.removed.is_empty());
        assert!(report2.warning.is_some());
        assert!(clip.exists());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn externally_modified_and_missing_files_are_handled_safely() {
        let dir = std::env::temp_dir().join(format!("replay-rot-ext-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let modified_clip = make_timed_file(&dir, "replay_mod.mp4", 500, 10, 0xAA);
        let gone_clip = make_timed_file(&dir, "replay_gone.mp4", 500, 15, 0xBB);
        let newest = make_timed_file(&dir, "replay_new.mp4", 500, 30, 0xCC);
        register_managed_clip(&modified_clip).unwrap();
        register_managed_clip(&gone_clip).unwrap();
        register_managed_clip(&newest).unwrap();

        // Пользователь перезаписал файл другим видео (размер/содержимое изменились).
        std::fs::write(&modified_clip, vec![0x55; 700]).unwrap();
        // Второй файл пользователь перенёс/удалил сам.
        std::fs::remove_file(&gone_clip).unwrap();

        let report = enforce_clips_limit_bytes_report(&dir, 100, &newest);
        assert!(report.removed.is_empty());
        assert!(
            modified_clip.exists(),
            "изменённый извне файл не должен удаляться авторотацией"
        );
        assert!(newest.exists());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn rotation_checks_fingerprint_only_when_a_clip_becomes_a_delete_candidate() {
        let dir =
            std::env::temp_dir().join(format!("replay-rot-fingerprint-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let oldest = make_timed_file(&dir, "oldest.mp4", 400, 10, 0x11);
        let middle = make_timed_file(&dir, "middle.mp4", 400, 20, 0x22);
        let newest = make_timed_file(&dir, "newest.mp4", 400, 30, 0x33);
        for clip in [&oldest, &middle, &newest] {
            register_managed_clip(clip).unwrap();
        }

        // Подменяем содержимое, сохраняя размер, inode и время изменения.
        let modified = std::fs::metadata(&oldest).unwrap().modified().unwrap();
        let changed = vec![0x55; 400];
        std::fs::write(&oldest, &changed).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&oldest)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        assert!(!is_managed_clip(&oldest));

        let reg = registry_path(&dir);
        let original_registry = std::fs::read(&reg).unwrap();
        let within_limit = enforce_clips_limit_bytes_report(&dir, 1200, &newest);
        assert!(within_limit.removed.is_empty());
        assert_eq!(std::fs::read(&reg).unwrap(), original_registry);

        let over_limit = enforce_clips_limit_bytes_report(&dir, 400, &newest);
        assert_eq!(over_limit.removed, [middle]);
        assert_eq!(over_limit.remaining_bytes, 400);
        assert_eq!(std::fs::read(&oldest).unwrap(), changed);
        assert!(newest.exists());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn protected_active_clip_is_skipped_and_warns_if_limit_unmet() {
        let dir = std::env::temp_dir().join(format!("replay-rot-guard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let oldest = make_timed_file(&dir, "replay_01.mp4", 400, 10, 0x11);
        let middle = make_timed_file(&dir, "replay_02.mp4", 400, 20, 0x22);
        let newest = make_timed_file(&dir, "replay_03.mp4", 400, 30, 0x33);
        register_managed_clip(&oldest).unwrap();
        register_managed_clip(&middle).unwrap();
        register_managed_clip(&newest).unwrap();

        // Защищаем самый старый клип (имитация активного экспорта / просмотра).
        let guard = protect_clip(&oldest);

        // Лимит 500 Б (сумма 1200): `oldest` защищён, `newest` — keep,
        // удаляется `middle`, остаётся 800 > 500 → предупреждение!
        let report = enforce_clips_limit_bytes_report(&dir, 500, &newest);
        assert_eq!(report.removed, vec![middle.clone()]);
        assert!(oldest.exists(), "защищённый клип не должен удаляться");
        assert!(!middle.exists());
        assert!(newest.exists());
        assert!(report.limit_exceeded);
        assert!(report.warning.is_some());

        // После снятия защиты `oldest` успешно ротируется.
        drop(guard);
        let report2 = enforce_clips_limit_bytes_report(&dir, 500, &newest);
        assert_eq!(report2.removed, vec![oldest.clone()]);
        assert!(!oldest.exists());
        assert!(!report2.limit_exceeded);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_and_path_traversal_entries_are_never_deleted() {
        let root = std::env::temp_dir().join(format!("replay-rot-sym-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join("clips");
        std::fs::create_dir_all(&dir).unwrap();

        let outside = root.join("important.mp4");
        std::fs::write(&outside, vec![0x99; 500]).unwrap();

        let link = dir.join("replay_link.mp4");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        // Регистрация симлинка отклоняется.
        assert!(register_managed_clip(&link).is_err());

        // Даже если кто-то подменил уже зарегистрированный файл на симлинк или
        // подложил `../important.mp4` в JSON реестра — авторотация его не тронет.
        let real = make_timed_file(&dir, "replay_real.mp4", 400, 10, 0x11);
        let newest = make_timed_file(&dir, "replay_new.mp4", 400, 20, 0x22);
        register_managed_clip(&real).unwrap();
        register_managed_clip(&newest).unwrap();

        // Подменяем `real` на симлинк, указывающий на `outside`.
        std::fs::remove_file(&real).unwrap();
        std::os::unix::fs::symlink(&outside, &real).unwrap();

        // Дополнительно вписываем path-traversal в JSON.
        let RegistryLoad::Loaded(mut reg) = load_registry(&dir) else {
            panic!("реестр должен читаться");
        };
        reg.clips.push(ManagedClip {
            name: "../important.mp4".into(),
            size: 500,
            modified_ns: 0,
            fingerprint: 0,
            unix_dev: None,
            unix_ino: None,
        });
        store_registry_atomic(&dir, &reg).unwrap();

        let removed = enforce_clips_limit_bytes(&dir, 100, &newest);
        assert!(removed.is_empty());
        assert!(outside.exists(), "файл за пределами папки нельзя удалять");
        assert!(
            std::fs::symlink_metadata(&real).is_ok(),
            "симлинк нельзя удалять авторотацией"
        );

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn concurrent_registry_updates_and_rotations_stay_consistent() {
        let dir = std::env::temp_dir().join(format!("replay-rot-conc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let barrier = Arc::new(std::sync::Barrier::new(4));
        std::thread::scope(|s| {
            for t in 0..4u64 {
                let d = dir.clone();
                let b = barrier.clone();
                s.spawn(move || {
                    b.wait();
                    for i in 0..8u64 {
                        let p = make_timed_file(
                            &d,
                            &format!("replay_t{t}_{i}.mp4"),
                            300,
                            t * 100 + i + 1,
                            (t as u8) + 1,
                        );
                        register_managed_clip(&p).unwrap();
                        let _ = enforce_clips_limit_bytes_report(&d, 1500, &p);
                    }
                });
            }
        });

        // После конкурентных операций реестр обязан оставаться валидным JSON,
        // без оставшихся `.tmp`-файлов.
        assert!(matches!(load_registry(&dir), RegistryLoad::Loaded(_)));
        let tmps: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "tmp"))
            .collect();
        assert!(
            tmps.is_empty(),
            "остались временные файлы реестра: {tmps:?}"
        );

        std::fs::remove_dir_all(&dir).ok();
    }
}
