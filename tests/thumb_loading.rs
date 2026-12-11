//! Регрессия: превью генерировались, но окно их не показывало.
//!
//! `egui_extras::install_image_loaders` ставит декодер картинок под фичей
//! `image`, а читать `file://` умеет отдельный `FileLoader` под фичей `file`.
//! С одной только `image` список клипов показывал на месте превью ошибку
//! «No matching BytesLoader».
//!
//! Тесты этого не видели: они проверяли, что JPEG создан и корректен, но
//! никогда — что его удаётся загрузить так, как это делает окно.

use eframe::egui;

struct TempDirGuard(std::path::PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).ok();
    }
}

/// Путь берём настоящий: загрузчику нужно что-то прочитать.
///
/// На Windows символ `?` запрещён в именах каталогов и файлов (`ERROR_INVALID_NAME`),
/// поэтому его проверяем в интеграционном тесте только на поддерживающих его ФС,
/// а пробелы, кириллицу, `#` и `%` — на всех платформах.
fn sample_jpeg() -> (TempDirGuard, std::path::PathBuf) {
    #[cfg(windows)]
    let dir_name = format!("replay thumb #1 100% путь-{}", std::process::id());
    #[cfg(not(windows))]
    let dir_name = format!("replay thumb #1?100% путь-{}", std::process::id());

    let dir = std::env::temp_dir().join(dir_name);
    let guard = TempDirGuard(dir.clone());
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("thumb.jpg");
    // Минимальный валидный JPEG 1x1.
    const JPEG_1X1: &[u8] = &[
        0xFF, 0xD8, 0xFF, 0xDB, 0x00, 0x43, 0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
        0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
        0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
        0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
        0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
        0xC9, 0x00, 0x0B, 0x08, 0x00, 0x01, 0x00, 0x01, 0x01, 0x01, 0x11, 0x00, 0xFF, 0xCC, 0x00,
        0x06, 0x00, 0x10, 0x10, 0x05, 0xFF, 0xDA, 0x00, 0x08, 0x01, 0x01, 0x00, 0x00, 0x3F, 0x00,
        0xD2, 0xCF, 0x20, 0xFF, 0xD9,
    ];
    std::fs::write(&path, JPEG_1X1).unwrap();
    (guard, path)
}

#[test]
fn file_uri_has_a_bytes_loader() {
    let (_guard, path) = sample_jpeg();
    let ctx = egui::Context::default();
    replay_rs::platform::install_image_loaders(&ctx);

    // Ровно тот же URI, что строит список клипов.
    let uri = replay_rs::platform::file_uri(&path);
    assert!(
        uri.contains("%20") && uri.contains("%23") && uri.contains("%25"),
        "ожидали percent-encoding пробела, '#' и '%': {uri}"
    );
    #[cfg(not(windows))]
    assert!(
        uri.contains("%3F"),
        "ожидали percent-encoding '?' на Unix: {uri}"
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let poll = ctx
            .try_load_bytes(&uri)
            .expect("превью должно читаться по URI");
        match poll {
            egui::load::BytesPoll::Ready { bytes, .. } => {
                assert_eq!(bytes.as_ref(), std::fs::read(&path).unwrap());
                break;
            }
            egui::load::BytesPoll::Pending { .. } => {
                assert!(
                    std::time::Instant::now() < deadline,
                    "загрузка превью зависла"
                );
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    }
}

#[test]
fn file_uri_percent_encodes_question_mark_on_all_platforms() {
    // Отдельная проверка кодирования `?` без создания такого файла на диске:
    // работает и на Windows, и на Unix.
    let synthetic = std::path::Path::new("/tmp/replay?query#1 100%.jpg");
    let uri = replay_rs::platform::file_uri(synthetic);
    assert!(uri.contains("%3F"), "{uri}");
    assert!(uri.contains("%23"), "{uri}");
    assert!(uri.contains("%25"), "{uri}");
    assert!(uri.contains("%20"), "{uri}");
}
