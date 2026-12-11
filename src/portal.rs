//! Захват экрана через xdg-desktop-portal ScreenCast (Wayland).
//!
//! Порт `portal_start_screencast` из `reference/replay.py` на ashpd плюс то,
//! чего в прототипе не было: `persist_mode` + `restore_token`, чтобы диалог
//! выбора экрана появлялся только один раз.

use std::os::fd::{AsRawFd, OwnedFd};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result};
use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
use ashpd::desktop::{PersistMode, Session};

/// Живой сеанс захвата.
///
/// Держит и fd, и сессию: если уронить любое из них, PipeWire-поток закроется.
pub struct ScreenCastSession {
    _proxy: Screencast,
    _session: Session<Screencast>,
    fd: OwnedFd,
    node_id: u32,
    /// Токен для следующего запуска — портал выдаёт новый на каждый сеанс.
    pub restore_token: Option<String>,
}

impl ScreenCastSession {
    /// Описание источника для `gst::parse::launch`.
    pub fn source_desc(&self) -> String {
        format!(
            "pipewiresrc fd={} path={} do-timestamp=true keepalive-time=1000",
            self.fd.as_raw_fd(),
            self.node_id
        )
    }

    pub fn node_id(&self) -> u32 {
        self.node_id
    }
}

/// Открывает сеанс ScreenCast. С валидным `restore_token` KDE не показывает
/// диалог выбора экрана.
pub async fn start(restore_token: Option<&str>) -> Result<ScreenCastSession> {
    log::debug!("портал: подключаюсь к ScreenCast");
    let proxy = Screencast::new()
        .await
        .context("портал ScreenCast недоступен")?;

    log::debug!("портал: CreateSession");
    let session = proxy
        .create_session(Default::default())
        .await
        .context("не удалось создать сеанс портала")?;

    log::debug!("портал: SelectSources");
    proxy
        .select_sources(
            &session,
            SelectSourcesOptions::default()
                .set_sources(Some(SourceType::Monitor.into()))
                .set_multiple(false)
                // Курсор рисуется внутри кадра — как в прототипе (cursor_mode=2).
                .set_cursor_mode(CursorMode::Embedded)
                // Разрешение действует до явного отзыва пользователем.
                .set_persist_mode(PersistMode::ExplicitlyRevoked)
                .set_restore_token(restore_token),
        )
        .await
        .context("SelectSources не удался")?;

    log::debug!("портал: Start (здесь появляется диалог)");
    let streams = proxy
        .start(&session, None, Default::default())
        .await
        .context("Start не удался")?
        .response()
        .context("выбор экрана отменён пользователем")?;

    let node_id = streams
        .streams()
        .first()
        .context("портал не вернул ни одного потока")?
        .pipe_wire_node_id();
    let restore_token = streams.restore_token().map(str::to_owned);

    log::debug!("портал: OpenPipeWireRemote, node_id={node_id}");
    let fd = proxy
        .open_pipe_wire_remote(&session, Default::default())
        .await
        .context("OpenPipeWireRemote не удался")?;

    Ok(ScreenCastSession {
        _proxy: proxy,
        _session: session,
        fd,
        node_id,
        restore_token,
    })
}

/// Синхронная обёртка: рекордер живёт в glib MainLoop, своего рантайма у него нет.
pub fn start_blocking(restore_token: Option<&str>) -> Result<ScreenCastSession> {
    async_io::block_on(start(restore_token))
}

// ------------------------------------------------------------- токен на диске

fn token_path() -> PathBuf {
    crate::config::config_dir().join("restore-token")
}

pub fn load_token() -> Option<String> {
    let t = std::fs::read_to_string(token_path()).ok()?;
    let t = t.trim().to_string();
    (!t.is_empty()).then_some(t)
}

pub fn save_token(token: &str) -> Result<()> {
    save_token_to(&token_path(), token)
}

/// Атомарно записывает `restore-token` с правами `0o600` (только владелец).
fn save_token_to(path: &std::path::Path, token: &str) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    static TOKEN_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    let dir = path
        .parent()
        .with_context(|| format!("у {} нет каталога", path.display()))?;
    std::fs::create_dir_all(dir)
        .with_context(|| format!("не удалось создать {}", dir.display()))?;

    let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
    let seq = TOKEN_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    tmp_name.push(format!(".{}.{seq}.tmp", std::process::id()));
    let tmp = dir.join(tmp_name);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .with_context(|| format!("не удалось создать {}", tmp.display()))?;

    let written = (|| -> Result<()> {
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("не удалось выставить права {}", tmp.display()))?;
        file.write_all(token.as_bytes())
            .with_context(|| format!("не удалось записать {}", tmp.display()))?;
        file.sync_all()
            .with_context(|| format!("не удалось сбросить на диск {}", tmp.display()))?;
        drop(file);
        std::fs::rename(&tmp, path).with_context(|| {
            format!(
                "не удалось заменить {} на {}",
                path.display(),
                tmp.display()
            )
        })
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

/// Токен протух (экран отключили, разрешение отозвали) — забываем его,
/// следующий запуск снова покажет диалог.
pub fn forget_token() {
    let _ = std::fs::remove_file(token_path());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn token_path_uses_config_dir() {
        assert_eq!(
            token_path(),
            crate::config::config_dir().join("restore-token")
        );
    }

    #[test]
    fn save_token_is_atomic_and_sets_0600_mode() {
        let dir = std::env::temp_dir().join(format!("replay-token-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("restore-token");

        // Существующий файл с более широкими правами должен замениться файлом 0o600.
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&path, "old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        save_token_to(&path, "secret-token").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "secret-token");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "права restore-token должны быть 0o600");
        let entries: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(entries, ["restore-token"]);

        std::fs::remove_dir_all(&dir).ok();
    }
}
