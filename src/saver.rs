//! Сохранение клипа: кадры из буфера → mp4 без перекодирования.
//!
//! Порт `Recorder._mux` из `reference/replay.py`. Кадры уже закодированы
//! (H.264, HEVC или AV1), поэтому мы только ремьюксируем их через
//! appsrc → парсер → mp4mux.

use std::path::{Path, PathBuf};
use std::str::FromStr;

use anyhow::{bail, Context, Result};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

use crate::encoders::VideoCodec;
use crate::ringbuf::{Frame, NS};

/// Сколько ждём завершения мьюксинга.
const MUX_TIMEOUT: gst::ClockTime = gst::ClockTime::from_seconds(30);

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

/// Наш ли это клип: `replay_*.mp4`. Чужие `.mp4` в папке трогать нельзя.
fn is_own_clip(name: &str) -> bool {
    name.starts_with("replay_") && name.ends_with(".mp4")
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
        if is_part && entry.file_type().is_ok_and(|t| t.is_file()) {
            match std::fs::remove_file(&path) {
                Ok(()) => log::info!("убран недописанный файл {}", path.display()),
                Err(e) => log::warn!("не удалось убрать {}: {e}", path.display()),
            }
        }
    }
}

/// Удаляет самые старые `replay_*.mp4` (вместе с их превью), пока суммарный
/// размер `replay_*.mp4` в `dir` превышает `max_gb` ГБ.
///
/// Если `max_gb <= 0.0` (или не конечное число), ничего не делает.
/// Никогда не удаляет `keep` (только что сохранённый клип) и чужие `.mp4`.
pub fn enforce_clips_limit(dir: &Path, max_gb: f64, keep: &Path) -> Vec<PathBuf> {
    if !max_gb.is_finite() || max_gb <= 0.0 {
        return Vec::new();
    }
    let bytes = max_gb * (1024.0 * 1024.0 * 1024.0);
    let limit_bytes = if bytes >= u64::MAX as f64 {
        u64::MAX
    } else {
        bytes.round() as u64
    };
    if limit_bytes == 0 {
        return Vec::new();
    }
    enforce_clips_limit_bytes(dir, limit_bytes, keep)
}

/// Внутренняя реализация авторотации с точным лимитом в байтах.
pub fn enforce_clips_limit_bytes(dir: &Path, limit_bytes: u64, keep: &Path) -> Vec<PathBuf> {
    if limit_bytes == 0 {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let keep_canon = std::fs::canonicalize(keep).ok();
    let is_keep = |p: &Path| {
        if p == keep {
            return true;
        }
        if let (Some(kc), Ok(pc)) = (&keep_canon, std::fs::canonicalize(p)) {
            return *kc == pc;
        }
        false
    };

    let mut total: u64 = 0;
    let mut removable: Vec<(std::time::SystemTime, PathBuf, u64)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let own = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(is_own_clip);
        if !own || !entry.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let size = meta.len();
        total = total.saturating_add(size);
        if !is_keep(&path) {
            let modified = meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            removable.push((modified, path, size));
        }
    }

    if total <= limit_bytes {
        return Vec::new();
    }
    // Сначала самые старые по времени изменения; при равном mtime — по имени.
    removable.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    let mut removed = Vec::new();
    for (_, path, size) in removable {
        if total <= limit_bytes {
            break;
        }
        match std::fs::remove_file(&path) {
            Ok(()) => {
                crate::thumbs::remove_thumb(&path);
                total = total.saturating_sub(size);
                log::info!(
                    "авторотация: удалён старый клип {} ({:.1} МБ)",
                    path.display(),
                    size as f64 / 1e6
                );
                removed.push(path);
            }
            Err(e) => log::warn!("авторотация: не удалось удалить {}: {e}", path.display()),
        }
    }
    removed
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

    #[test]
    fn clips_limit_removes_oldest_and_thumbs_keeps_newest_and_foreign() {
        use std::time::{Duration, SystemTime};
        let dir = std::env::temp_dir().join(format!("replay-rot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let mk = |name: &str, bytes: usize, age_secs: u64| {
            let p = dir.join(name);
            let f = std::fs::File::create(&p).unwrap();
            std::io::Write::write_all(&mut &f, &vec![0xAA; bytes]).unwrap();
            f.set_modified(base + Duration::from_secs(age_secs))
                .unwrap();
            p
        };

        // 3 своих клипа по 400 Б (итого 1200 Б) + чужой mp4 на 5000 Б.
        let oldest = mk("replay_2026-01-01_00-00-01.mp4", 400, 10);
        let middle = mk("replay_2026-01-01_00-00-02.mp4", 400, 20);
        let newest = mk("replay_2026-01-01_00-00-03.mp4", 400, 30);
        let foreign = mk("movie.mp4", 5000, 1);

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
        assert!(foreign.exists(), "чужой .mp4 удалён");

        // Даже если лимит меньше самого `keep`, `keep` никогда не удаляется.
        let removed2 = enforce_clips_limit_bytes(&dir, 100, &newest);
        assert_eq!(removed2, vec![middle.clone()]);
        assert!(!middle.exists());
        assert!(
            newest.exists(),
            "только что сохранённый файл нельзя удалять"
        );
        assert!(foreign.exists(), "чужой .mp4 нельзя удалять");

        std::fs::remove_dir_all(&dir).ok();
    }
}
