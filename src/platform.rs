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

/// Percent-encoding для пути внутри `file://` URI (RFC 3986).
///
/// Кодирует `%`, `#`, `?`, пробелы, управляющие и не-ASCII символы;
/// разделитель `/` и двоеточие диска Windows (`C:`) остаются как есть.
fn percent_encode_path(path: &str, keep_drive_colon: bool) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let bytes = path.as_bytes();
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

/// egui_extras ждёт ведущий слеш перед буквой диска Windows, в отличие от Unix.
pub fn file_uri(path: &Path) -> String {
    if cfg!(windows) {
        windows_file_uri(&path.to_string_lossy())
    } else {
        unix_file_uri(&path.to_string_lossy())
    }
}

fn unix_file_uri(path: &str) -> String {
    format!("file://{}", percent_encode_path(path, false))
}

fn windows_file_uri(path: &str) -> String {
    let path = path.replace('\\', "/");
    if let Some(rest) = path.strip_prefix("//") {
        format!("file://{}", percent_encode_path(rest, false))
    } else {
        format!("file:///{}", percent_encode_path(&path, true))
    }
}

fn file_uri_to_path(uri: &str) -> Result<std::path::PathBuf, eframe::egui::load::LoadError> {
    let rest = uri
        .strip_prefix("file://")
        .ok_or(eframe::egui::load::LoadError::NotSupported)?;
    let decoded = percent_decode_bytes(rest);
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Ok(std::path::PathBuf::from(std::ffi::OsString::from_vec(
            decoded,
        )))
    }
    #[cfg(windows)]
    {
        let s = String::from_utf8(decoded)
            .map_err(|e| eframe::egui::load::LoadError::Loading(e.to_string()))?;
        if let Some(stripped) = s.strip_prefix('/') {
            Ok(std::path::PathBuf::from(stripped))
        } else {
            Ok(std::path::PathBuf::from(format!("\\\\{s}")))
        }
    }
}

type LoaderEntry = std::task::Poll<Result<std::sync::Arc<[u8]>, String>>;
type LoaderCache = std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, LoaderEntry>>>;

/// Загрузчик `file://` с percent-decoding: встроенный `egui_extras::FileLoader`
/// не декодирует `%XX`, поэтому пути с пробелами, `%`, `#`, `?` и кириллицей
/// в percent-encoded URI не открывались бы.
#[derive(Default)]
struct DecodedFileLoader {
    cache: LoaderCache,
}

impl eframe::egui::load::BytesLoader for DecodedFileLoader {
    fn id(&self) -> &str {
        "replay_rs::platform::DecodedFileLoader"
    }

    fn load(&self, ctx: &eframe::egui::Context, uri: &str) -> eframe::egui::load::BytesLoadResult {
        use eframe::egui::load::{Bytes, BytesPoll, LoadError};
        use std::task::Poll;

        let path = file_uri_to_path(uri)?;
        let mut cache = self.cache.lock().expect("кеш загрузчика отравлен");
        if let Some(entry) = cache.get(uri).cloned() {
            return match entry {
                Poll::Ready(Ok(bytes)) => Ok(BytesPoll::Ready {
                    size: None,
                    bytes: Bytes::Shared(bytes),
                    mime: None,
                }),
                Poll::Ready(Err(err)) => Err(LoadError::Loading(err)),
                Poll::Pending => Ok(BytesPoll::Pending { size: None }),
            };
        }
        cache.insert(uri.to_owned(), Poll::Pending);
        drop(cache);

        let ctx = ctx.clone();
        let cache = self.cache.clone();
        let key = uri.to_owned();
        std::thread::Builder::new()
            .name("thumb-read".into())
            .spawn(move || {
                let res = std::fs::read(&path)
                    .map(std::sync::Arc::<[u8]>::from)
                    .map_err(|e| e.to_string());
                let repaint = {
                    let mut cache = cache.lock().expect("кеш загрузчика отравлен");
                    if let Some(slot) = cache.get_mut(&key) {
                        *slot = Poll::Ready(res);
                        true
                    } else {
                        false
                    }
                };
                if repaint {
                    ctx.request_repaint();
                }
            })
            .map_err(|e| LoadError::Loading(e.to_string()))?;

        Ok(BytesPoll::Pending { size: None })
    }

    fn forget(&self, uri: &str) {
        self.cache
            .lock()
            .expect("кеш загрузчика отравлен")
            .remove(uri);
    }

    fn forget_all(&self) {
        self.cache.lock().expect("кеш загрузчика отравлен").clear();
    }

    fn byte_size(&self) -> usize {
        self.cache
            .lock()
            .expect("кеш загрузчика отравлен")
            .values()
            .map(|e| match e {
                std::task::Poll::Ready(Ok(b)) => b.len(),
                std::task::Poll::Ready(Err(s)) => s.len(),
                std::task::Poll::Pending => 0,
            })
            .sum()
    }

    fn has_pending(&self) -> bool {
        self.cache
            .lock()
            .expect("кеш загрузчика отравлен")
            .values()
            .any(|e| e.is_pending())
    }
}

/// Устанавливает загрузчики изображений egui с поддержкой percent-encoded `file://`.
pub fn install_image_loaders(ctx: &eframe::egui::Context) {
    egui_extras::install_image_loaders(ctx);
    ctx.add_bytes_loader(std::sync::Arc::new(DecodedFileLoader::default()));
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn windows_drive_and_network_uris() {
        assert_eq!(
            windows_file_uri(r"C:\Users\User Name\preview.jpg"),
            "file:///C:/Users/User%20Name/preview.jpg"
        );
        assert_eq!(
            windows_file_uri(r"\\server\share\preview #1?a=100%.jpg"),
            "file://server/share/preview%20%231%3Fa%3D100%25.jpg"
        );
    }

    #[test]
    fn unix_file_uri_percent_encodes_special_chars_and_round_trips() {
        let raw = "/tmp/my clips/100% #1?foo&bar путь.jpg";
        let uri = unix_file_uri(raw);
        assert_eq!(
            uri,
            "file:///tmp/my%20clips/100%25%20%231%3Ffoo%26bar%20%D0%BF%D1%83%D1%82%D1%8C.jpg"
        );
        #[cfg(unix)]
        assert_eq!(file_uri_to_path(&uri).unwrap(), Path::new(raw));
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
}
