//! Иконка в трее через StatusNotifierItem.
//!
//! На KDE за SNI отвечает `org.kde.StatusNotifierWatcher` (kded6), поэтому
//! берём ksni напрямую, без GTK-прослойки, которую тянет tray-icon.

use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use ksni::blocking::TrayMethods;
use ksni::menu::{MenuItem, StandardItem};

use crate::recorder::Recorder;

/// Как часто обновлять подсказку и меню трея в фоне, чтобы KDE Plasma 6
/// не держала в кеше устаревший размер буфера и статус кодировщика.
const REFRESH_INTERVAL: Duration = Duration::from_secs(2);

pub struct ReplayTray {
    rec: Arc<Recorder>,
}

impl ReplayTray {
    fn save(&self) {
        let rec = self.rec.clone();
        // Сохранение не должно блокировать поток трея.
        std::thread::spawn(move || {
            if let Err(e) = rec.save(None) {
                log::error!("сохранение из трея не удалось: {e:#}");
            }
        });
    }

    fn open_folder(&self) {
        crate::platform::open_or_warn(&self.rec.config().output);
    }
}

impl ksni::Tray for ReplayTray {
    fn id(&self) -> String {
        "replay-rs".into()
    }

    fn title(&self) -> String {
        "replay-rs".into()
    }

    fn icon_name(&self) -> String {
        // Иконка из темы: своей пока нет, эта есть в Breeze.
        "media-record".into()
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        let s = self.rec.stats();
        let cfg = self.rec.config();
        let mut lines = vec![format!(
            "буфер {:.0} / {:.0} с · {:.0} МБ",
            s.seconds(),
            cfg.seconds,
            s.bytes as f64 / 1e6
        )];
        if let Some(enc) = self.rec.encoder_status().active {
            lines.push(enc.label());
        }
        if cfg.audio.mic {
            lines.push(format!(
                "микрофон: {}",
                self.rec
                    .meters
                    .get(crate::audio::AudioSource::Mic)
                    .status()
                    .label()
            ));
        }
        if let Some(r) = self.rec.last_save() {
            let at = crate::overlay::format_saved_at(r.at);
            lines.push(match r.result {
                Ok(p) => format!(
                    "{at} сохранён {}",
                    p.file_name().unwrap_or_default().to_string_lossy()
                ),
                Err(e) => format!("{at} не сохранено: {e}"),
            });
        }
        ksni::ToolTip {
            title: "replay-rs".into(),
            description: lines.join("\n"),
            icon_name: self.icon_name(),
            icon_pixmap: Vec::new(),
        }
    }

    // activate (левый клик) намеренно не переопределяем: поднять окно с
    // Wayland нельзя (focus_window у winit — пустая заглушка), а открывать
    // вместо этого что-то своё неожиданно. Пусть KDE показывает меню.

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let save_seconds = self.rec.config().save_seconds;
        vec![
            StandardItem {
                label: format!("Сохранить последние {save_seconds:.0} с"),
                icon_name: "media-record".into(),
                activate: Box::new(|t: &mut Self| t.save()),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "Папка с клипами".into(),
                icon_name: "folder-videos".into(),
                activate: Box::new(|t: &mut Self| t.open_folder()),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "Выход".into(),
                icon_name: "application-exit".into(),
                activate: Box::new(|_: &mut Self| {
                    // SAFETY: raise лишь ставит сигнал нашему же процессу.
                    if unsafe { libc::raise(libc::SIGTERM) } != 0 {
                        log::warn!("не удалось отправить сигнал завершения replay-rs");
                    }
                }),
                ..Default::default()
            }
            .into(),
        ]
    }
}

/// Живой дескриптор иконки в трее с фоновым и принудительным обновлением.
///
/// KDE Plasma 6 кеширует `ToolTip` и `menu` до прихода сигнала об изменении
/// свойств SNI. Фоновый поток периодически вызывает `handle.update(|_| {})`,
/// а `refresh()` будит его немедленно — не блокируя GUI и поток сохранения.
pub struct Tray {
    wake: Option<mpsc::SyncSender<()>>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl Tray {
    /// Запрашивает внеочередное обновление подсказки и меню трея.
    pub fn refresh(&self) {
        if let Some(tx) = &self.wake {
            // Канал на 1 элемент: несколько событий подряд схлопываются в один update.
            let _ = tx.try_send(());
        }
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        self.wake.take();
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

fn run_refresh_loop(rx: mpsc::Receiver<()>, interval: Duration, mut on_tick: impl FnMut() -> bool) {
    while let Ok(()) | Err(RecvTimeoutError::Timeout) = rx.recv_timeout(interval) {
        if !on_tick() {
            break;
        }
    }
}

/// Поднимает иконку в трее. Возвращает `Tray` — его нужно держать живым.
pub fn spawn(rec: Arc<Recorder>) -> Result<Tray> {
    let handle = ReplayTray { rec }
        .spawn()
        .context("не удалось зарегистрировать иконку в трее")?;
    let (tx, rx) = mpsc::sync_channel(1);
    let worker = std::thread::Builder::new()
        .name("tray-refresh".into())
        .spawn(move || {
            run_refresh_loop(rx, REFRESH_INTERVAL, || handle.update(|_| {}).is_some());
            let _ = handle.shutdown();
        })
        .context("не удалось запустить поток обновления трея")?;
    Ok(Tray {
        wake: Some(tx),
        worker: Some(worker),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn refresh_loop_handles_wakes_periodic_ticks_and_shutdown() {
        let (tx, rx) = mpsc::sync_channel(1);
        let ticks = Arc::new(AtomicUsize::new(0));
        let counter = ticks.clone();

        let worker = std::thread::spawn(move || {
            run_refresh_loop(rx, Duration::from_millis(30), || {
                counter.fetch_add(1, Ordering::AcqRel);
                true
            });
        });

        // Немедленное пробуждение при изменении настроек или после сохранения.
        tx.try_send(()).unwrap();
        // Подождём хотя бы один периодический тик вдобавок к немедленному.
        std::thread::sleep(Duration::from_millis(80));
        drop(tx);
        worker.join().unwrap();

        assert!(
            ticks.load(Ordering::Acquire) >= 2,
            "ожидалось немедленное и периодическое обновление трея, было {}",
            ticks.load(Ordering::Acquire)
        );
    }

    #[test]
    fn refresh_loop_stops_when_tray_closes() {
        let (_tx, rx) = mpsc::sync_channel(1);
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();

        run_refresh_loop(rx, Duration::from_millis(10), || {
            counter.fetch_add(1, Ordering::AcqRel);
            false
        });

        assert_eq!(calls.load(Ordering::Acquire), 1);
    }
}
