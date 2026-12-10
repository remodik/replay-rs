//! Платформенные мелочи, общие для захвата, GUI и файловых конвейеров.
use anyhow::{Context, Result};
use gstreamer::prelude::*;
use std::path::Path;

/// Явные caps в системной памяти — так программный кодировщик работает везде.
pub fn windows_source(monitor: i32) -> String {
    format!("d3d11screencapturesrc capture-api=dxgi monitor-index={monitor} show-cursor=true ! video/x-raw,format=BGRA")
}

/// Путь задаём свойством GObject, а не подставляем в описание конвейера.
/// Так работают и буквы дисков Windows, и обратные слеши, и пробелы в именах.
pub fn set_file_location(pipeline: &gstreamer::Pipeline, name: &str, path: &Path) -> Result<()> {
    let element = pipeline
        .by_name(name)
        .context("в конвейере нет файлового элемента")?;
    set_location(&element, path)
}

/// То же для отдельного элемента (filesrc/filesink).
pub fn set_location(element: &gstreamer::Element, path: &Path) -> Result<()> {
    let location = path.to_str().context("путь к файлу не в UTF-8")?;
    anyhow::ensure!(!location.contains('\0'), "путь содержит NUL");
    element.set_property("location", location);
    Ok(())
}

pub fn open_path(path: &Path) -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        let child = std::process::Command::new("xdg-open").arg(path).spawn()?;
        reap(child);
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};
        let path: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let verb: Vec<u16> = "open\0".encode_utf16().collect();
        // SAFETY: буферы UTF-16 завершены NUL и живут всё время вызова.
        let result = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                verb.as_ptr(),
                path.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        anyhow::ensure!(
            result as isize > 32,
            "не удалось открыть файл (ShellExecuteW: {})",
            result as isize
        );
    }
    Ok(())
}

/// `open_path` для кнопок «открыть»: результата ждать некому, но отказ
/// хотя бы попадает в лог, а не пропадает.
pub fn open_or_warn(path: &Path) {
    if let Err(e) = open_path(path) {
        log::warn!("не удалось открыть {}: {e:#}", path.display());
    }
}

/// Дожидается дочернего процесса в фоне.
///
/// Брошенный `Child` никто не ждёт, и каждый открытый клип оставлял зомби
/// до выхода рекордера, а он работает сутками.
#[cfg(target_os = "linux")]
pub fn reap(mut child: std::process::Child) {
    let spawned = std::thread::Builder::new()
        .name("reap".into())
        .spawn(move || {
            if let Err(e) = child.wait() {
                log::debug!("не удалось дождаться дочернего процесса: {e}");
            }
        });
    if let Err(e) = spawned {
        log::debug!("не удалось запустить поток ожидания: {e}");
    }
}

/// Копирует UTF-8 строку в фиксированный UTF-16 буфер Win32 с завершающим NUL.
///
/// Не разрывает суррогатные пары (эмодзи и т. п.) и никогда не выходит за
/// пределы буфера.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn copy_wide_truncated(text: &str, dst: &mut [u16]) {
    if dst.is_empty() {
        return;
    }
    dst.fill(0);
    let limit = dst.len() - 1;
    let mut pos = 0;
    let mut buf = [0u16; 2];
    for ch in text.chars() {
        let units = ch.encode_utf16(&mut buf);
        if pos + units.len() > limit {
            break;
        }
        dst[pos..pos + units.len()].copy_from_slice(units);
        pos += units.len();
    }
    dst[pos] = 0;
}

/// Percent-encoding для байтов пути внутри `file://` URI (RFC 3986).
///
/// Кодирует `%`, `#`, `?`, пробелы, управляющие, не-ASCII и произвольные
/// не-UTF-8 байты; разделитель `/` и двоеточие диска Windows (`C:`) остаются
/// как есть.
fn percent_encode_bytes(bytes: &[u8], keep_drive_colon: bool) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(bytes.len());
    for (i, &b) in bytes.iter().enumerate() {
        let drive_colon = keep_drive_colon && i == 1 && b == b':' && bytes[0].is_ascii_alphabetic();
        let unreserved = b.is_ascii_alphanumeric()
            || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/')
            || drive_colon;
        if unreserved {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

fn percent_decode_bytes(s: &str) -> Vec<u8> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push(((h << 4) | l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

fn resolve_for_uri(path: &Path) -> std::borrow::Cow<'_, Path> {
    if path.is_relative() {
        if let Ok(cwd) = std::env::current_dir() {
            return std::borrow::Cow::Owned(cwd.join(path));
        }
    }
    std::borrow::Cow::Borrowed(path)
}

/// Строит `file://` URI с RFC 3986 percent-encoding.
///
/// Относительные пути при наличии `current_dir` предварительно приводятся к
/// абсолютным, чтобы не путать первый сегмент с именем хоста в `file://host/...`.
/// На Unix кодируются сырые байты `OsStr` без lossy UTF-8 преобразования.
pub fn file_uri(path: &Path) -> String {
    let resolved = resolve_for_uri(path);
    #[cfg(windows)]
    {
        windows_file_uri(&resolved.to_string_lossy())
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        unix_file_uri_bytes(resolved.as_os_str().as_bytes())
    }
    #[cfg(not(any(unix, windows)))]
    {
        unix_file_uri_bytes(resolved.to_string_lossy().as_bytes())
    }
}

#[cfg_attr(windows, allow(dead_code))]
fn unix_file_uri_bytes(bytes: &[u8]) -> String {
    format!("file://{}", percent_encode_bytes(bytes, false))
}

fn strip_ascii_prefix_ignore_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    if head.eq_ignore_ascii_case(prefix) {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
fn is_windows_drive_path(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

#[cfg_attr(not(windows), allow(dead_code))]
fn windows_file_uri(path: &str) -> String {
    let normalized = path.replace('\\', "/");
    if normalized.starts_with("//?/") {
        return format!(
            "file:///{}",
            percent_encode_bytes(normalized.as_bytes(), false)
        );
    }
    if let Some(rest) = normalized.strip_prefix("//") {
        format!("file://{}", percent_encode_bytes(rest.as_bytes(), false))
    } else {
        let keep_drive = is_windows_drive_path(&normalized);
        format!(
            "file:///{}",
            percent_encode_bytes(normalized.as_bytes(), keep_drive)
        )
    }
}

fn strip_file_scheme(uri: &str) -> Result<&str, eframe::egui::load::LoadError> {
    let rest = uri
        .strip_prefix("file://")
        .ok_or(eframe::egui::load::LoadError::NotSupported)?;
    if let Some(after_localhost) = strip_ascii_prefix_ignore_case(rest, "localhost/") {
        return Ok(&rest[rest.len() - after_localhost.len() - 1..]);
    }
    Ok(rest)
}

#[cfg_attr(windows, allow(dead_code))]
fn unix_uri_to_path_bytes(uri: &str) -> Result<Vec<u8>, eframe::egui::load::LoadError> {
    let rest = strip_file_scheme(uri)?;
    if rest.is_empty() {
        return Err(eframe::egui::load::LoadError::Loading(
            "пустой file:// URI".into(),
        ));
    }
    Ok(percent_decode_bytes(rest))
}

#[cfg_attr(not(windows), allow(dead_code))]
fn windows_uri_to_path_string(uri: &str) -> Result<String, eframe::egui::load::LoadError> {
    let rest = strip_file_scheme(uri)?;
    if rest.is_empty() {
        return Err(eframe::egui::load::LoadError::Loading(
            "пустой file:// URI".into(),
        ));
    }
    let decoded = percent_decode_bytes(rest);
    let s = String::from_utf8(decoded)
        .map_err(|e| eframe::egui::load::LoadError::Loading(e.to_string()))?;
    if let Some(stripped) = s.strip_prefix('/') {
        if stripped.is_empty() {
            return Err(eframe::egui::load::LoadError::Loading(
                "пустой file:/// URI".into(),
            ));
        }
        Ok(stripped.replace('/', "\\"))
    } else {
        Ok(format!("\\\\{}", s.replace('/', "\\")))
    }
}

fn file_uri_to_path(uri: &str) -> Result<std::path::PathBuf, eframe::egui::load::LoadError> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        let decoded = unix_uri_to_path_bytes(uri)?;
        Ok(std::path::PathBuf::from(std::ffi::OsString::from_vec(
            decoded,
        )))
    }
    #[cfg(windows)]
    {
        let s = windows_uri_to_path_string(uri)?;
        Ok(std::path::PathBuf::from(s))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let decoded = unix_uri_to_path_bytes(uri)?;
        let s = String::from_utf8(decoded)
            .map_err(|e| eframe::egui::load::LoadError::Loading(e.to_string()))?;
        Ok(std::path::PathBuf::from(s))
    }
}

const DEFAULT_LOADER_WORKERS: usize = 4;
const DEFAULT_LOADER_MAX_QUEUE: usize = 256;

type ReadFn =
    std::sync::Arc<dyn Fn(&Path) -> Result<std::sync::Arc<[u8]>, String> + Send + Sync + 'static>;

#[derive(Clone)]
struct CacheSlot {
    gen: u64,
    state: std::task::Poll<Result<std::sync::Arc<[u8]>, String>>,
}

struct LoadJob {
    uri: String,
    path: std::path::PathBuf,
    gen: u64,
    ctx: eframe::egui::Context,
}

struct LoaderPoolState {
    cache: std::collections::HashMap<String, CacheSlot>,
    queue: std::collections::VecDeque<LoadJob>,
    next_gen: u64,
    in_flight: usize,
    shutdown: bool,
    backpressure_ctx: Option<eframe::egui::Context>,
}

struct LoaderShared {
    state: std::sync::Mutex<LoaderPoolState>,
    cv: std::sync::Condvar,
}

const DECODED_FILE_LOADER_ID: &str = "replay_rs::platform::DecodedFileLoader";

/// Загрузчик `file://` с percent-decoding и ограниченным пулом рабочих потоков:
/// встроенный `egui_extras::FileLoader` не декодирует `%XX`, поэтому пути с
/// пробелами, `%`, `#`, `?` и кириллицей в percent-encoded URI не открывались бы.
struct DecodedFileLoader {
    shared: std::sync::Arc<LoaderShared>,
    max_queue: usize,
    worker_count: usize,
    workers: Vec<std::thread::JoinHandle<()>>,
}

impl Default for DecodedFileLoader {
    fn default() -> Self {
        Self::with_limits(DEFAULT_LOADER_WORKERS, DEFAULT_LOADER_MAX_QUEUE)
    }
}

impl DecodedFileLoader {
    fn with_limits(workers: usize, max_queue: usize) -> Self {
        let reader: ReadFn = std::sync::Arc::new(|path: &Path| {
            std::fs::read(path)
                .map(std::sync::Arc::<[u8]>::from)
                .map_err(|e| e.to_string())
        });
        Self::with_reader(workers, max_queue, reader)
    }

    fn with_reader(workers: usize, max_queue: usize, reader: ReadFn) -> Self {
        let shared = std::sync::Arc::new(LoaderShared {
            state: std::sync::Mutex::new(LoaderPoolState {
                cache: std::collections::HashMap::new(),
                queue: std::collections::VecDeque::new(),
                next_gen: 0,
                in_flight: 0,
                shutdown: false,
                backpressure_ctx: None,
            }),
            cv: std::sync::Condvar::new(),
        });
        let mut handles = Vec::with_capacity(workers);
        for idx in 0..workers {
            let shared_w = shared.clone();
            let reader_w = reader.clone();
            let spawned = std::thread::Builder::new()
                .name(format!("file-loader-{idx}"))
                .spawn(move || loader_worker(shared_w, reader_w));
            match spawned {
                Ok(h) => handles.push(h),
                Err(e) => {
                    log::warn!("не удалось запустить поток загрузчика изображений #{idx}: {e}");
                }
            }
        }
        let worker_count = handles.len();
        Self {
            shared,
            max_queue: max_queue.max(1),
            worker_count,
            workers: handles,
        }
    }
}

fn loader_worker(shared: std::sync::Arc<LoaderShared>, reader: ReadFn) {
    loop {
        let (job, bp_ctx) = {
            let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if state.shutdown {
                    return;
                }
                if let Some(job) = state.queue.pop_front() {
                    let bp = state.backpressure_ctx.take();
                    let still_current = state
                        .cache
                        .get(&job.uri)
                        .is_some_and(|slot| slot.gen == job.gen);
                    if !still_current {
                        drop(state);
                        if let Some(ctx) = bp {
                            ctx.request_repaint();
                        }
                        state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                        continue;
                    }
                    state.in_flight += 1;
                    break (job, bp);
                }
                state = shared.cv.wait(state).unwrap_or_else(|e| e.into_inner());
            }
        };

        if let Some(ctx) = bp_ctx {
            ctx.request_repaint();
        }

        let res = reader(&job.path);

        let repaint = {
            let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            state.in_flight = state.in_flight.saturating_sub(1);
            if let Some(slot) = state.cache.get_mut(&job.uri) {
                if slot.gen == job.gen {
                    slot.state = std::task::Poll::Ready(res);
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };

        if repaint {
            job.ctx.request_repaint();
        }
    }
}

impl Drop for DecodedFileLoader {
    fn drop(&mut self) {
        {
            let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            state.shutdown = true;
            state.queue.clear();
            state.backpressure_ctx = None;
        }
        self.shared.cv.notify_all();
        for handle in self.workers.drain(..) {
            let _ = handle.join();
        }
    }
}

impl eframe::egui::load::BytesLoader for DecodedFileLoader {
    fn id(&self) -> &str {
        DECODED_FILE_LOADER_ID
    }

    fn load(&self, ctx: &eframe::egui::Context, uri: &str) -> eframe::egui::load::BytesLoadResult {
        use eframe::egui::load::{Bytes, BytesPoll, LoadError};
        use std::task::Poll;

        let path = file_uri_to_path(uri)?;
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = state.cache.get(uri) {
            return match &slot.state {
                Poll::Ready(Ok(bytes)) => Ok(BytesPoll::Ready {
                    size: None,
                    bytes: Bytes::Shared(bytes.clone()),
                    mime: None,
                }),
                Poll::Ready(Err(err)) => Err(LoadError::Loading(err.clone())),
                Poll::Pending => Ok(BytesPoll::Pending { size: None }),
            };
        }

        if state.shutdown || self.worker_count == 0 {
            return Err(LoadError::Loading(
                "пул потоков загрузчика изображений недоступен".into(),
            ));
        }

        if state.queue.len() >= self.max_queue {
            // Backpressure без блокировки GUI и без залипания кеша в Pending:
            // запись не вставляется в cache, а при освобождении слота в очереди
            // рабочий поток запросит перерисовку.
            state.backpressure_ctx = Some(ctx.clone());
            return Ok(BytesPoll::Pending { size: None });
        }

        state.next_gen = state.next_gen.wrapping_add(1);
        let gen = state.next_gen;
        state.cache.insert(
            uri.to_owned(),
            CacheSlot {
                gen,
                state: Poll::Pending,
            },
        );
        state.queue.push_back(LoadJob {
            uri: uri.to_owned(),
            path,
            gen,
            ctx: ctx.clone(),
        });
        drop(state);
        self.shared.cv.notify_one();

        Ok(BytesPoll::Pending { size: None })
    }

    fn forget(&self, uri: &str) {
        let bp = {
            let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            state.cache.remove(uri);
            let before = state.queue.len();
            state.queue.retain(|j| j.uri != uri);
            if state.queue.len() < before {
                state.backpressure_ctx.take()
            } else {
                None
            }
        };
        if let Some(ctx) = bp {
            ctx.request_repaint();
        }
    }

    fn forget_all(&self) {
        let bp = {
            let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            state.cache.clear();
            state.queue.clear();
            state.backpressure_ctx.take()
        };
        if let Some(ctx) = bp {
            ctx.request_repaint();
        }
    }

    fn byte_size(&self) -> usize {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cache
            .values()
            .map(|slot| match &slot.state {
                std::task::Poll::Ready(Ok(b)) => b.len(),
                std::task::Poll::Ready(Err(s)) => s.len(),
                std::task::Poll::Pending => 0,
            })
            .sum()
    }

    fn has_pending(&self) -> bool {
        let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.backpressure_ctx.is_some() || state.cache.values().any(|slot| slot.state.is_pending())
    }
}

/// Устанавливает загрузчики изображений egui с поддержкой percent-encoded `file://`.
pub fn install_image_loaders(ctx: &eframe::egui::Context) {
    egui_extras::install_image_loaders(ctx);
    let loaders = ctx.loaders();
    let mut bytes = loaders.bytes.lock();
    if !bytes
        .iter()
        .any(|loader| loader.id() == DECODED_FILE_LOADER_ID)
    {
        bytes.push(std::sync::Arc::new(DecodedFileLoader::default()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::load::{BytesLoader, BytesPoll};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier, Condvar, Mutex};

    #[test]
    fn file_properties_preserve_windows_and_special_paths() {
        gstreamer::init().unwrap();
        let pipeline = gstreamer::parse::launch("filesrc name=input ! filesink name=output")
            .unwrap()
            .downcast::<gstreamer::Pipeline>()
            .unwrap();
        for location in [
            r"C:\Users\Имя пользователя\Videos\clip ! 1.mp4",
            "/tmp/a \"quoted\" clip.mp4",
        ] {
            for element in ["input", "output"] {
                set_file_location(&pipeline, element, Path::new(location)).unwrap();
                assert_eq!(
                    pipeline
                        .by_name(element)
                        .unwrap()
                        .property::<String>("location"),
                    location
                );
            }
        }
        assert!(set_file_location(&pipeline, "input", Path::new("bad\0path")).is_err());
    }

    #[test]
    fn install_image_loaders_is_idempotent() {
        let ctx = eframe::egui::Context::default();
        for _ in 0..2 {
            install_image_loaders(&ctx);
        }
        let count = ctx
            .loaders()
            .bytes
            .lock()
            .iter()
            .filter(|loader| loader.id() == DECODED_FILE_LOADER_ID)
            .count();
        assert_eq!(count, 1);
    }

    #[cfg(windows)]
    #[test]
    fn decoded_extended_uri_opens_a_real_long_windows_path() {
        let root = std::env::temp_dir().join(format!("replay-long-uri-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        let dir = (0..20).fold(root.clone(), |path, _| path.join("long directory"));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("превью #1.jpg");
        std::fs::write(&file, b"thumbnail bytes").unwrap();

        let decoded = file_uri_to_path(&file_uri(&file)).unwrap();
        assert_eq!(decoded.as_os_str(), file.as_os_str());
        assert_eq!(std::fs::read(&decoded).unwrap(), b"thumbnail bytes");

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn windows_drive_unc_and_extended_length_uris_round_trip() {
        let drive_uri = windows_file_uri(r"C:\Users\User Name\preview.jpg");
        assert_eq!(drive_uri, "file:///C:/Users/User%20Name/preview.jpg");
        assert_eq!(
            windows_uri_to_path_string(&drive_uri).unwrap(),
            r"C:\Users\User Name\preview.jpg"
        );

        let unc_uri = windows_file_uri(r"\\server\share\preview #1?a=100%.jpg");
        assert_eq!(
            unc_uri,
            "file://server/share/preview%20%231%3Fa%3D100%25.jpg"
        );
        assert_eq!(
            windows_uri_to_path_string(&unc_uri).unwrap(),
            r"\\server\share\preview #1?a=100%.jpg"
        );

        // Extended-length local drive path: \\?\C:\...
        let ext_drive = r"\\?\C:\Users\Имя\日本語\clip #1?50%.jpg";
        let ext_drive_uri = windows_file_uri(ext_drive);
        assert!(ext_drive_uri.contains("%3F"), "{ext_drive_uri}");
        assert_eq!(
            windows_uri_to_path_string(&ext_drive_uri).unwrap(),
            ext_drive
        );

        // Extended-length UNC path.
        let ext_unc = r"\\?\UNC\fileserver\clips\тест #2.jpg";
        let ext_unc_uri = windows_file_uri(ext_unc);
        assert!(ext_unc_uri.contains("%3F"), "{ext_unc_uri}");
        assert_eq!(windows_uri_to_path_string(&ext_unc_uri).unwrap(), ext_unc);

        let long = format!(r"\\?\C:\{}clip.jpg", r"long directory\".repeat(25));
        assert!(long.len() > 260);
        assert_eq!(
            windows_uri_to_path_string(&windows_file_uri(&long)).unwrap(),
            long
        );

        // localhost authority форма тоже поддерживается.
        assert_eq!(
            windows_uri_to_path_string("file://localhost/C:/Users/test.jpg").unwrap(),
            r"C:\Users\test.jpg"
        );

        // Относительный Windows-путь тоже декодируется обратно без превращения в UNC.
        let rel_uri = windows_file_uri(r"clips\sub\thumb #1.jpg");
        assert_eq!(rel_uri, "file:///clips/sub/thumb%20%231.jpg");
        assert_eq!(
            windows_uri_to_path_string(&rel_uri).unwrap(),
            r"clips\sub\thumb #1.jpg"
        );
    }

    #[test]
    fn unix_file_uri_percent_encodes_special_chars_unicode_and_round_trips() {
        let raw = "/tmp/my clips/100% #1?foo&bar путь 日本語.jpg";
        let uri = unix_file_uri_bytes(raw.as_bytes());
        assert_eq!(
            uri,
            "file:///tmp/my%20clips/100%25%20%231%3Ffoo%26bar%20%D0%BF%D1%83%D1%82%D1%8C%20%E6%97%A5%E6%9C%AC%E8%AA%9E.jpg"
        );
        assert_eq!(unix_uri_to_path_bytes(&uri).unwrap(), raw.as_bytes());
        #[cfg(unix)]
        assert_eq!(file_uri_to_path(&uri).unwrap(), Path::new(raw));

        assert_eq!(
            unix_uri_to_path_bytes("file://localhost/tmp/a%20b.jpg").unwrap(),
            b"/tmp/a b.jpg"
        );
    }

    #[cfg(unix)]
    #[test]
    fn unix_non_utf8_path_round_trips_losslessly() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let raw_bytes: &[u8] = b"/tmp/replay_non_utf8_\xFF\xFE_\x80_#1?50%.jpg";
        let path = Path::new(OsStr::from_bytes(raw_bytes));
        let uri = file_uri(path);
        assert!(
            uri.contains("%FF%FE"),
            "ожидали raw percent-encoding: {uri}"
        );
        assert!(uri.contains("%80"), "{uri}");
        assert!(uri.contains("%23") && uri.contains("%3F") && uri.contains("%25"));
        let decoded = file_uri_to_path(&uri).unwrap();
        assert_eq!(decoded.as_os_str().as_bytes(), raw_bytes);
    }

    #[test]
    fn relative_path_file_uri_resolves_to_existing_absolute_path() {
        let rel = Path::new("Cargo.toml");
        let uri = file_uri(rel);
        let decoded = file_uri_to_path(&uri).unwrap();
        assert!(
            decoded.is_absolute(),
            "ожидали абсолютный путь: {decoded:?}"
        );
        assert_eq!(decoded.file_name().unwrap(), "Cargo.toml");
    }

    #[test]
    fn copy_wide_truncated_respects_limit_and_surrogate_pairs() {
        let mut buf = [0xFFFFu16; 6];
        copy_wide_truncated("abcdefghi", &mut buf);
        assert_eq!(String::from_utf16(&buf[..5]).unwrap(), "abcde");
        assert_eq!(buf[5], 0);

        // Эмодзи занимает 2 UTF-16 code units: на границе буфера не должно
        // остаться одинокого ведущего суррогата.
        let mut sbuf = [0xFFFFu16; 3]; // место под 2 code units + NUL
        copy_wide_truncated("a🎬b", &mut sbuf);
        assert_eq!(sbuf[0], b'a' as u16);
        assert_eq!(sbuf[1], 0);
        assert_eq!(sbuf[2], 0);
        assert_eq!(String::from_utf16(&sbuf[..1]).unwrap(), "a");

        // Точно помещается: "🎬" = 2 units + NUL = 3.
        copy_wide_truncated("🎬", &mut sbuf);
        assert_eq!(String::from_utf16(&sbuf[..2]).unwrap(), "🎬");
        assert_eq!(sbuf[2], 0);

        // Пустой буфер и буфер из одного NUL не паникуют.
        copy_wide_truncated("test", &mut []);
        let mut one = [1u16; 1];
        copy_wide_truncated("test", &mut one);
        assert_eq!(one, [0]);
    }

    fn wait_ready(loader: &DecodedFileLoader, ctx: &eframe::egui::Context, uri: &str) -> Arc<[u8]> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let poll = loader
                .load(ctx, uri)
                .expect("загрузка должна завершиться успешно");
            match poll {
                BytesPoll::Ready { bytes, .. } => return bytes.as_ref().into(),
                BytesPoll::Pending { .. } => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "ожидание {uri} зависло"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
            }
        }
    }

    #[test]
    fn loader_bounds_concurrency_and_deduplicates_requests() {
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let calls = Arc::new(AtomicUsize::new(0));
        let active_c = active.clone();
        let max_c = max_active.clone();
        let calls_c = calls.clone();

        let loader = DecodedFileLoader::with_reader(
            2,
            64,
            Arc::new(move |p: &Path| {
                let cur = active_c.fetch_add(1, Ordering::SeqCst) + 1;
                max_c.fetch_max(cur, Ordering::SeqCst);
                calls_c.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(10));
                active_c.fetch_sub(1, Ordering::SeqCst);
                Ok(Arc::from(p.to_string_lossy().as_bytes()))
            }),
        );
        let ctx = eframe::egui::Context::default();

        // 20 уникальных URI + повторные запросы тех же URI.
        let uris: Vec<String> = (0..20)
            .map(|i| format!("file:///tmp/dedup-thumb-{i}.jpg"))
            .collect();
        for _ in 0..3 {
            for u in &uris {
                let _ = loader.load(&ctx, u).unwrap();
            }
        }

        for u in &uris {
            let bytes = wait_ready(&loader, &ctx, u);
            assert!(!bytes.is_empty());
        }
        assert!(
            max_active.load(Ordering::SeqCst) <= 2,
            "превышено число параллельных потоков: {}",
            max_active.load(Ordering::SeqCst)
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            20,
            "дублирующиеся запросы должны дедуплицироваться"
        );
    }

    #[test]
    fn loader_backpressure_does_not_block_or_poison_cache() {
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let entered = Arc::new(Barrier::new(2));
        let first_done = Arc::new(AtomicUsize::new(0));

        let gate_w = gate.clone();
        let entered_w = entered.clone();
        let first_w = first_done.clone();
        let loader = DecodedFileLoader::with_reader(
            1,
            2,
            Arc::new(move |p: &Path| {
                if first_w.fetch_add(1, Ordering::SeqCst) == 0 {
                    entered_w.wait();
                    let (m, cv) = &*gate_w;
                    let mut open = m.lock().unwrap();
                    while !*open {
                        open = cv.wait(open).unwrap();
                    }
                }
                Ok(Arc::from(p.to_string_lossy().as_bytes()))
            }),
        );
        let ctx = eframe::egui::Context::default();

        // URI 0 захватывает единственный worker.
        assert!(matches!(
            loader.load(&ctx, "file:///tmp/bp-0.jpg").unwrap(),
            BytesPoll::Pending { .. }
        ));
        entered.wait();

        // URI 1 и URI 2 заполняют очередь (max_queue = 2).
        assert!(matches!(
            loader.load(&ctx, "file:///tmp/bp-1.jpg").unwrap(),
            BytesPoll::Pending { .. }
        ));
        assert!(matches!(
            loader.load(&ctx, "file:///tmp/bp-2.jpg").unwrap(),
            BytesPoll::Pending { .. }
        ));

        // URI 3 попадает под backpressure: возвращается сразу, не блокируя GUI
        // и не оставляя «вечный» Pending в кеше.
        let t0 = std::time::Instant::now();
        assert!(matches!(
            loader.load(&ctx, "file:///tmp/bp-3.jpg").unwrap(),
            BytesPoll::Pending { .. }
        ));
        assert!(t0.elapsed() < std::time::Duration::from_millis(100));
        assert!(
            !loader
                .shared
                .state
                .lock()
                .unwrap()
                .cache
                .contains_key("file:///tmp/bp-3.jpg"),
            "переполнение очереди не должно оставлять в кеше «мёртвый» Pending"
        );

        {
            let (m, cv) = &*gate;
            *m.lock().unwrap() = true;
            cv.notify_all();
        }
        for i in 0..=3 {
            let uri = format!("file:///tmp/bp-{i}.jpg");
            let data = wait_ready(&loader, &ctx, &uri);
            assert!(String::from_utf8_lossy(&data).ends_with(&format!("bp-{i}.jpg")));
        }
    }

    #[test]
    fn loader_forget_and_forget_all_ignore_stale_in_flight_results() {
        let started_old = Arc::new(Barrier::new(2));
        let release_old = Arc::new((Mutex::new(false), Condvar::new()));
        let call_num = Arc::new(AtomicUsize::new(0));

        let started_w = started_old.clone();
        let release_w = release_old.clone();
        let call_w = call_num.clone();

        let loader = DecodedFileLoader::with_reader(
            2,
            16,
            Arc::new(move |_| {
                let n = call_w.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    started_w.wait();
                    let (m, cv) = &*release_w;
                    let mut open = m.lock().unwrap();
                    while !*open {
                        open = cv.wait(open).unwrap();
                    }
                    Ok(Arc::from(b"stale-v1".as_slice()))
                } else {
                    Ok(Arc::from(b"fresh-v2".as_slice()))
                }
            }),
        );
        let ctx = eframe::egui::Context::default();
        let uri = "file:///tmp/forget-race.jpg";

        assert!(matches!(
            loader.load(&ctx, uri).unwrap(),
            BytesPoll::Pending { .. }
        ));
        started_old.wait();

        // Забываем запись, пока старый поток ещё читает файл, и запускаем новое чтение.
        loader.forget(uri);
        let fresh = wait_ready(&loader, &ctx, uri);
        assert_eq!(fresh.as_ref(), b"fresh-v2");

        // Теперь отпускаем старое чтение — оно НЕ должно перезаписать свежее.
        {
            let (m, cv) = &*release_old;
            *m.lock().unwrap() = true;
            cv.notify_all();
        }
        // Ждём завершения in_flight == 0.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while loader.shared.state.lock().unwrap().in_flight > 0 {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let still_fresh = wait_ready(&loader, &ctx, uri);
        assert_eq!(still_fresh.as_ref(), b"fresh-v2");

        // forget_all очищает кеш и не оставляет has_pending.
        loader.forget_all();
        assert!(!loader.has_pending());
        assert_eq!(loader.byte_size(), 0);
    }

    #[test]
    fn loader_errors_do_not_leave_pending_and_zero_workers_fails_cleanly() {
        let ctx = eframe::egui::Context::default();

        // Нулевой пул (имитация невозможности запустить потоки) не залипает в Pending.
        let broken = DecodedFileLoader::with_limits(0, 4);
        assert!(broken.load(&ctx, "file:///tmp/any.jpg").is_err());
        assert!(!broken.has_pending());

        // Ошибка чтения файла возвращается как Err, а не вечный Pending.
        let failing =
            DecodedFileLoader::with_reader(1, 4, Arc::new(|_| Err("simulated io error".into())));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            match failing.load(&ctx, "file:///tmp/missing.jpg") {
                Ok(BytesPoll::Pending { .. }) => {
                    assert!(std::time::Instant::now() < deadline);
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                Err(err) => {
                    assert!(err.to_string().contains("simulated io error"), "{err}");
                    break;
                }
                Ok(BytesPoll::Ready { .. }) => panic!("ожидали ошибку чтения"),
            }
        }
        assert!(!failing.has_pending());
    }
}
