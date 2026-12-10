//! Плеер и обрезка: разбор клипа, быстрая и точная обрезка, отмена,
//! устойчивость к битым файлам.
//!
//! Нужен кодировщик H.264 (на CI — x264enc) и звука (avenc_aac/opusenc).
//! Запуск: `cargo test --test trim_player -- --include-ignored --nocapture`

mod common;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gstreamer as gst;

use common::{
    audio_tones, decode_audio_pcm, decode_video_frames, goertzel, inspect_mp4, make_clip,
    tone_label,
};
use replay_rs::encoders::VideoCodec;
use replay_rs::ringbuf::NS;
use replay_rs::trim::{self, AudioMix, Progress, TrimMode, TrimRequest};
use replay_rs::{media, player};

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("replay-trim-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn secs(s: f64) -> gst::ClockTime {
    gst::ClockTime::from_nseconds((s * NS as f64) as u64)
}

fn tones(path: &Path) -> Vec<&'static str> {
    audio_tones(path)
        .unwrap()
        .into_iter()
        .map(tone_label)
        .collect()
}

fn request(input: &Path, start: f64, end: f64, mode: TrimMode) -> TrimRequest {
    TrimRequest {
        input: input.to_path_buf(),
        output: trim::output_path(input, secs(start), secs(end)),
        start: secs(start),
        end: secs(end),
        mode,
        bitrate_kbps: 1500,
        audio_bitrate_kbps: 128,
        encoder: None,
        mix_audio: None,
        max_height: None,
        max_bytes: None,
    }
}

/// Клип 10 с с двумя дорожками: 440 Гц (как системный звук) и 880 Гц.
fn two_track_clip(dir: &Path) -> PathBuf {
    let clip = dir.join("replay_src.mp4");
    make_clip(&clip, 10, &[440.0, 880.0]).expect("исходный клип не записался");
    clip
}

#[test]
#[ignore = "нужны кодировщики H.264 и звука"]
fn probe_reports_streams_and_keyframes() {
    gst::init().unwrap();
    let dir = temp_dir("probe");
    let clip = two_track_clip(&dir);
    let info = media::probe(&clip).unwrap();
    assert_eq!(info.audio_count(), 2);
    let video = info.video().unwrap();
    assert_eq!(video.media, "video/x-h264");
    assert_eq!(video.width, Some(320));
    assert_eq!(video.height, Some(240));
    let d = info.duration.unwrap().nseconds() as f64 / NS as f64;
    assert!((d - 10.0).abs() < 0.1, "{d}");
    // GOP 1 с: ключевой кадр не позже 3,5 с — ровно 3 с.
    for (t, k) in [(3.5, 3.0), (3.0, 3.0), (0.2, 0.0), (9.99, 9.0)] {
        let got = media::keyframe_at_or_before(&clip, secs(t)).unwrap();
        let got = got.nseconds() as f64 / NS as f64;
        assert!((got - k).abs() < 0.02, "{t} → {got}, ожидалось {k}");
    }
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
#[ignore = "нужны кодировщики H.264 и звука"]
fn fast_trim_keeps_tracks_and_starts_on_keyframe() {
    gst::init().unwrap();
    let dir = temp_dir("fast");
    let clip = two_track_clip(&dir);
    let before = std::fs::read(&clip).unwrap();
    let req = request(&clip, 3.5, 7.2, TrimMode::Fast);
    let out = trim::trim(&req, &Arc::new(Progress::default())).expect("быстрая обрезка");
    // Честные границы: начало выровнено по ключевому кадру.
    assert_eq!(out.start, secs(3.0));
    assert_eq!(out.end, secs(7.2));
    assert_eq!(out.audio_tracks, 2);
    let streams = inspect_mp4(&out.output).unwrap();
    assert_eq!(streams.len(), 3, "{streams:#?}");
    assert!(streams[0].starts_with_key);
    let d = streams[0].duration_s();
    assert!((d - 4.2).abs() < 0.05, "видео {d:.3} с вместо 4,2");
    for a in streams.iter().filter(|s| s.is_audio()) {
        assert!(
            (a.first_pts - streams[0].first_pts).abs() < 30_000_000,
            "{a:?}"
        );
        assert!((a.end - streams[0].end).abs() < 60_000_000, "{a:?}");
    }
    assert_eq!(tones(&out.output), ["440", "880"], "дорожки перепутаны");
    assert_eq!(decode_video_frames(&out.output).unwrap(), streams[0].count);
    assert_eq!(std::fs::read(&clip).unwrap(), before, "оригинал изменился");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
#[ignore = "нужны кодировщики H.264 и звука"]
fn precise_trim_cuts_at_the_frame() {
    gst::init().unwrap();
    let dir = temp_dir("precise");
    let clip = two_track_clip(&dir);
    let req = request(&clip, 3.5, 7.2, TrimMode::Precise);
    let out = trim::trim(&req, &Arc::new(Progress::default())).expect("точная обрезка");
    assert_eq!(out.start, secs(3.5));
    let streams = inspect_mp4(&out.output).unwrap();
    assert_eq!(streams.len(), 3, "{streams:#?}");
    let video = &streams[0];
    assert!(video.starts_with_key);
    let d = video.duration_s();
    assert!((d - 3.7).abs() < 0.05, "видео {d:.3} с вместо 3,7");
    for a in streams.iter().filter(|s| s.is_audio()) {
        assert!((a.first_pts - video.first_pts).abs() < 30_000_000, "{a:?}");
        assert!(
            (a.end - video.end).abs() < 60_000_000,
            "{a:?} против {video:?}"
        );
    }
    assert_eq!(tones(&out.output), ["440", "880"]);
    assert_eq!(decode_video_frames(&out.output).unwrap(), video.count);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
#[ignore = "нужны кодировщики H.264 и звука"]
fn single_and_no_audio_clips_trim_too() {
    gst::init().unwrap();
    let dir = temp_dir("few");
    for tones_in in [&[][..], &[440.0][..]] {
        let clip = dir.join(format!("replay_{}.mp4", tones_in.len()));
        make_clip(&clip, 5, tones_in).unwrap();
        for mode in [TrimMode::Fast, TrimMode::Precise] {
            let out = trim::trim(
                &request(&clip, 1.2, 3.0, mode),
                &Arc::new(Progress::default()),
            )
            .unwrap_or_else(|e| panic!("{} дорожек, {mode:?}: {e:#}", tones_in.len()));
            let streams = inspect_mp4(&out.output).unwrap();
            assert_eq!(streams.len(), 1 + tones_in.len(), "{mode:?}");
        }
    }
    std::fs::remove_dir_all(&dir).ok();
}

/// Отмена оставляет папку как была: ни результата, ни огрызка.
#[test]
#[ignore = "нужны кодировщики H.264 и звука"]
fn cancelled_export_leaves_nothing() {
    gst::init().unwrap();
    let dir = temp_dir("cancel");
    let clip = dir.join("replay_long.mp4");
    make_clip(&clip, 30, &[440.0]).unwrap();
    let req = request(&clip, 1.0, 29.0, TrimMode::Precise);
    let progress = Arc::new(Progress::default());
    progress.cancel.store(true, Ordering::Release);
    let err = trim::trim(&req, &progress).unwrap_err();
    assert!(format!("{err:#}").contains("отменено"), "{err:#}");
    assert!(!req.output.exists());
    assert!(!replay_rs::saver::part_path(&req.output).exists());
    std::fs::remove_dir_all(&dir).ok();
}

/// Пустой, обрезанный, случайный и несуществующий файл — ошибка, а не
/// зависание, и у разбора, и у плеера, и у обрезки.
#[test]
fn broken_files_fail_fast() {
    gst::init().unwrap();
    let dir = temp_dir("broken");
    let empty = dir.join("empty.mp4");
    std::fs::write(&empty, b"").unwrap();
    let random = dir.join("random.mp4");
    std::fs::write(
        &random,
        (0..200_000u32)
            .map(|i| (i.wrapping_mul(2654435761) >> 13) as u8)
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let missing = dir.join("missing.mp4");
    let mut cases = vec![empty, random, missing];
    // Недописанный клип (без moov) — если есть чем его сделать.
    let full = dir.join("full.mp4");
    if make_clip(&full, 3, &[]).is_ok() {
        let bytes = std::fs::read(&full).unwrap();
        // faststart: moov в начале, mdat обрезан.
        let cut = dir.join("cut.mp4");
        std::fs::write(&cut, &bytes[..bytes.len() / 2]).unwrap();
        // А без moov вовсе — только хвост mdat.
        let tail = dir.join("tail.mp4");
        std::fs::write(&tail, &bytes[bytes.len() / 2..]).unwrap();
        cases.push(tail);
        // Обрезанный посередине файл может открыться: проверяем только,
        // что разбор не виснет.
        let started = Instant::now();
        let _ = media::probe(&cut);
        assert!(started.elapsed() < Duration::from_secs(12));
    }
    for path in cases {
        let started = Instant::now();
        assert!(
            media::probe(&path).is_err(),
            "{} разобрался",
            path.display()
        );
        assert!(
            player::Player::open(&path, || {}).is_err(),
            "{} открылся",
            path.display()
        );
        let r = trim::trim(
            &request(&path, 0.5, 1.0, TrimMode::Fast),
            &Arc::new(Progress::default()),
        );
        assert!(r.is_err());
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "{} разбирался {:?}",
            path.display(),
            started.elapsed()
        );
    }
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
#[ignore = "нужны кодировщики H.264 и звука"]
fn player_plays_seeks_switches_tracks_and_releases() {
    gst::init().unwrap();
    let dir = temp_dir("player");
    let clip = two_track_clip(&dir);
    // Открыть и закрыть несколько клипов подряд — ресурсы освобождаются.
    for _ in 0..5 {
        let p = player::Player::open(&clip, || {}).unwrap();
        drop(p);
    }
    let frames = Arc::new(AtomicUsize::new(0));
    let f = frames.clone();
    let mut p = player::Player::open(&clip, move || {
        f.fetch_add(1, Ordering::Relaxed);
    })
    .unwrap();
    // На паузе виден первый кадр.
    let deadline = Instant::now() + Duration::from_secs(5);
    let first = loop {
        if let Some(fr) = p.take_frame() {
            break fr;
        }
        assert!(Instant::now() < deadline, "нет первого кадра");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!((first.width, first.height), (320, 240));
    assert_eq!(first.rgba.len(), 320 * 240 * 4);
    assert_eq!(p.audio_tracks(), 2);
    p.set_audio(1);
    assert_eq!(p.selected_audio(), 1);
    p.set_volume(0.0);
    p.play();
    std::thread::sleep(Duration::from_millis(1200));
    // Выбор применяется, когда пошли данные.
    assert_eq!(p.current_audio(), 1, "вторая дорожка не включилась");
    let pos = p.position().unwrap().nseconds() as f64 / NS as f64;
    assert!(pos > 0.5, "позиция {pos}");
    assert!(frames.load(Ordering::Relaxed) > 10, "кадры не идут");
    p.seek(secs(8.0), true);
    std::thread::sleep(Duration::from_millis(300));
    let pos = p.position().unwrap().nseconds() as f64 / NS as f64;
    assert!(pos >= 7.9, "после перехода {pos}");
    // Предпросмотр диапазона кончается сам.
    p.play_range(secs(2.0), secs(2.5));
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if p.poll().contains(&player::Event::Finished) {
            break;
        }
        assert!(Instant::now() < deadline, "диапазон не закончился");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!p.is_playing());
    p.play();
    // POSIX разрешает удалить имя открытого файла. На Windows GStreamer
    // может держать дескриптор без FILE_SHARE_DELETE до остановки плеера.
    #[cfg(unix)]
    {
        std::fs::remove_file(&clip).unwrap();
        std::thread::sleep(Duration::from_millis(500));
        let _ = p.poll();
    }
    let started = Instant::now();
    drop(p);
    assert!(started.elapsed() < Duration::from_secs(3));
    #[cfg(windows)]
    std::fs::remove_file(&clip).expect("плеер должен освободить файл при закрытии");
    assert!(!clip.exists());
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Длинный клип: быстрая обрезка конца не перекодирует и укладывается
/// в секунды.
#[test]
#[ignore = "нужны кодировщики H.264 и звука"]
fn fast_trim_of_long_clip_is_quick() {
    gst::init().unwrap();
    let dir = temp_dir("longcut");
    let clip = dir.join("replay_long.mp4");
    make_clip(&clip, 300, &[440.0, 880.0]).unwrap();
    let started = Instant::now();
    let out = trim::trim(
        &request(&clip, 280.0, 295.0, TrimMode::Fast),
        &Arc::new(Progress::default()),
    )
    .unwrap();
    println!("обрезка 5-минутного клипа: {:?}", started.elapsed());
    assert!(started.elapsed() < Duration::from_secs(20));
    let streams = inspect_mp4(&out.output).unwrap();
    assert_eq!(streams.len(), 3);
    assert!((streams[0].duration_s() - 15.0).abs() < 0.1);
    std::fs::remove_dir_all(&dir).ok();
}

/// Сведение двух дорожек при экспорте: в Fast-режиме видео ремьюксируется
/// без перекодирования, а звук сводится в 1 дорожку с учётом громкостей.
#[test]
#[ignore = "нужны кодировщики H.264 и звука"]
fn mix_audio_downmixes_two_tracks_in_fast_and_precise_modes() {
    gst::init().unwrap();
    let dir = temp_dir("mix");
    let clip = two_track_clip(&dir);

    let cases = [(TrimMode::Fast, 3.0, 4.2), (TrimMode::Precise, 3.5, 3.7)];
    for (mode, expected_start, expected_dur) in cases {
        // Обе дорожки по 1.0 -> в единственной дорожке слышны оба тона (440 + 880).
        let mut req = request(&clip, 3.5, 7.2, mode);
        req.mix_audio = Some(AudioMix {
            track1_volume: 1.0,
            track2_volume: 1.0,
        });
        let out = trim::trim(&req, &Arc::new(Progress::default()))
            .unwrap_or_else(|e| panic!("{mode:?} mix: {e:#}"));
        assert_eq!(out.start, secs(expected_start), "{mode:?}");
        assert_eq!(out.audio_tracks, 1, "{mode:?}");

        let streams = inspect_mp4(&out.output).unwrap();
        assert_eq!(streams.len(), 2, "{mode:?}: {streams:#?}");
        assert!(streams[0].is_video() && streams[0].starts_with_key);
        assert!(streams[1].is_audio());
        let d = streams[0].duration_s();
        assert!(
            (d - expected_dur).abs() < 0.08,
            "{mode:?}: видео {d:.3} с вместо {expected_dur}"
        );
        assert!(
            (streams[1].first_pts - streams[0].first_pts).abs() < 50_000_000,
            "{mode:?}: рассинхрон старта {:?}",
            streams[1]
        );
        assert!(
            (streams[1].end - streams[0].end).abs() < 80_000_000,
            "{mode:?}: рассинхрон конца {:?} против {:?}",
            streams[1],
            streams[0]
        );
        assert_eq!(tones(&out.output), ["оба"], "{mode:?}: дорожки не свелись");
        assert_eq!(decode_video_frames(&out.output).unwrap(), streams[0].count);
    }

    // Проверка громкостей при сведении: глушим микрофон -> слышен только 440 Гц.
    let mut only_sys = request(&clip, 3.5, 6.0, TrimMode::Fast);
    only_sys.mix_audio = Some(AudioMix {
        track1_volume: 1.0,
        track2_volume: 0.0,
    });
    let out_sys = trim::trim(&only_sys, &Arc::new(Progress::default())).unwrap();
    assert_eq!(tones(&out_sys.output), ["440"]);

    // Глушим системный звук -> слышен только 880 Гц.
    let mut only_mic = request(&clip, 3.5, 6.0, TrimMode::Fast);
    only_mic.mix_audio = Some(AudioMix {
        track1_volume: 0.0,
        track2_volume: 1.0,
    });
    let out_mic = trim::trim(&only_mic, &Arc::new(Progress::default())).unwrap();
    assert_eq!(tones(&out_mic.output), ["880"]);

    std::fs::remove_dir_all(&dir).ok();
}

/// Строит 10-секундный 2-дорожечный клип (GOP 1 с), где оба тона (440 и 880 Гц)
/// звучат ТОЛЬКО внутри окна `[window_start, window_end)`, а в остальное время — тишина.
fn make_windowed_two_track_clip(
    path: &Path,
    window_start_ns: u64,
    window_end_ns: u64,
) -> anyhow::Result<()> {
    use gstreamer::prelude::*;
    use replay_rs::config::Config;

    let cfg = Config {
        fps: 30,
        gop: 1.0,
        bitrate: 1500,
        ..Config::default()
    };
    let enc = replay_rs::encoders::resolve_quick(&cfg)
        .ok_or_else(|| anyhow::anyhow!("нет кодировщика H.264"))?;
    let codec = replay_rs::audio::choose_codec(replay_rs::audio::CodecPreference::Auto)
        .codec()
        .ok_or_else(|| anyhow::anyhow!("нет кодировщика звука"))?;
    let parser = codec
        .parser()
        .map(|p| format!("{p} ! "))
        .unwrap_or_default();
    let seconds = 10u64;
    let frames = seconds * 30;
    let audio_bufs = (seconds * 48_000).div_ceil(1024);
    let desc = format!(
        "videotestsrc num-buffers={frames} pattern=ball ! video/x-raw,width=320,height=240,framerate=30/1 \
         ! {conv} ! {enc} ! h264parse ! mp4mux name=mux faststart=true ! filesink name=out \
         audiotestsrc name=a0 freq=440 num-buffers={audio_bufs} samplesperbuffer=1024 \
         ! audio/x-raw,format=F32LE,rate=48000,channels=2 ! audioconvert ! {aenc} ! {parser}mux. \
         audiotestsrc name=a1 freq=880 num-buffers={audio_bufs} samplesperbuffer=1024 \
         ! audio/x-raw,format=F32LE,rate=48000,channels=2 ! audioconvert ! {aenc} ! {parser}mux.",
        conv = enc.convert(),
        enc = enc.encoder_desc(&cfg),
        aenc = codec.encoder_desc(128),
    );
    let pipeline = gst::parse::launch(&desc)?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow::anyhow!("не Pipeline"))?;
    replay_rs::platform::set_file_location(&pipeline, "out", path)?;

    for name in ["a0", "a1"] {
        let pad = pipeline.by_name(name).unwrap().static_pad("src").unwrap();
        pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            if let Some(buf) = info.buffer_mut() {
                let pts = buf.pts().map_or(0, |t| t.nseconds());
                if pts < window_start_ns || pts >= window_end_ns {
                    let b = buf.make_mut();
                    if let Ok(mut map) = b.map_writable() {
                        map.as_mut_slice().fill(0);
                    }
                }
            }
            gst::PadProbeReturn::Ok
        });
    }

    pipeline.set_state(gst::State::Playing)?;
    let bus = pipeline.bus().unwrap();
    let msg = bus.timed_pop_filtered(
        gst::ClockTime::from_seconds(120),
        &[gst::MessageType::Eos, gst::MessageType::Error],
    );
    pipeline.set_state(gst::State::Null)?;
    match msg.as_ref().map(|m| m.view()) {
        Some(gst::MessageView::Eos(_)) => Ok(()),
        Some(gst::MessageView::Error(e)) => anyhow::bail!("{} ({:?})", e.error(), e.debug()),
        _ => anyhow::bail!("клип не записался за 120 с"),
    }
}

/// Регрессия синхронизации `Fast` + `mix_audio` не с начала клипа (между ключевыми кадрами):
/// сведённый звук должен начинаться строго с `key` (как и видео), без сдвига на `start - key`.
#[test]
#[ignore = "нужны кодировщики H.264 и звука"]
fn fast_mix_audio_mid_clip_starts_strictly_at_keyframe() {
    gst::init().unwrap();
    let dir = temp_dir("fast-mix-sync");
    let clip = dir.join("replay_windowed.mp4");
    // Тон 440 + 880 Гц присутствует ТОЛЬКО в `[3.0 с, 3.7 с)` — ровно в промежутке
    // между ключевым кадром `key = 3.0 с` и запрошенным `start = 3.7 с`.
    make_windowed_two_track_clip(&clip, 3_000_000_000, 3_700_000_000)
        .expect("оконный клип не записался");

    let mut req = request(&clip, 3.7, 7.2, TrimMode::Fast);
    req.mix_audio = Some(AudioMix::default());
    let out = trim::trim(&req, &Arc::new(Progress::default())).expect("Fast + mix_audio");

    assert_eq!(out.start, secs(3.0));
    assert_eq!(out.end, secs(7.2));
    assert_eq!(out.audio_tracks, 1);

    let streams = inspect_mp4(&out.output).unwrap();
    assert_eq!(streams.len(), 2, "{streams:#?}");
    assert!(streams[0].is_video() && streams[0].starts_with_key);
    assert!(streams[1].is_audio());
    assert!(
        (streams[0].duration_s() - 4.2).abs() < 0.08,
        "видео {:.3} с вместо 4.2",
        streams[0].duration_s()
    );
    assert!(
        (streams[1].duration_s() - 4.2).abs() < 0.12,
        "звук {:.3} с вместо 4.2 (возможен сдвиг на start - key)",
        streams[1].duration_s()
    );
    assert!(
        (streams[1].first_pts - streams[0].first_pts).abs() < 50_000_000,
        "рассинхрон старта: audio={:?}, video={:?}",
        streams[1],
        streams[0]
    );
    assert!(
        (streams[1].end - streams[0].end).abs() < 80_000_000,
        "рассинхрон конца: audio={:?}, video={:?}",
        streams[1],
        streams[0]
    );

    // Проверяем содержимое сведённой дорожки по времени:
    // в начале результата `[0.05 с, 0.60 с)` (исходные `[3.05 с, 3.60 с)`)
    // должны звучать оба тона; в `[0.85 с, 3.50 с)` — тишина.
    let pcms = decode_audio_pcm(&out.output).unwrap();
    assert_eq!(pcms.len(), 1);
    let pcm = &pcms[0];
    let head = &pcm[(0.05 * 48_000.0) as usize..(0.60 * 48_000.0) as usize];
    let tail = &pcm[(0.85 * 48_000.0) as usize..(3.50 * 48_000.0) as usize];
    assert_eq!(
        tone_label((goertzel(head, 440.0), goertzel(head, 880.0))),
        "оба",
        "звук из [key, start) потерялся или сдвинулся вперёд"
    );
    assert_eq!(
        tone_label((goertzel(tail, 440.0), goertzel(tail, 880.0))),
        "тишина",
        "звук после start не совпадает с исходным (возможен сдвиг)"
    );

    std::fs::remove_dir_all(&dir).ok();
}

/// Масштабирование по `max_height` в `TrimMode::Precise`: сохраняет пропорции
/// и чётные стороны, и не увеличивает видео, если исходник уже ниже лимита.
#[test]
#[ignore = "нужны кодировщики H.264 и звука"]
fn precise_trim_scales_height_preserving_aspect_and_even_size() {
    gst::init().unwrap();
    let dir = temp_dir("scale");
    let clip = two_track_clip(&dir);

    // 320×240 с max_height=160 -> 214×160 (чётная ширина, 320*160/240 = 213.33 -> 214).
    let mut down = request(&clip, 1.0, 3.0, TrimMode::Precise);
    down.output = dir.join("scaled_160.mp4");
    down.max_height = Some(160);
    down.bitrate_kbps = 600;
    down.audio_bitrate_kbps = 96;
    down.mix_audio = Some(AudioMix::default());
    let out_down = trim::trim(&down, &Arc::new(Progress::default())).expect("масштабирование");
    assert_eq!(out_down.audio_tracks, 1);
    let info_down = media::probe(&out_down.output).unwrap();
    let v_down = info_down.video().unwrap();
    assert_eq!((v_down.width, v_down.height), (Some(214), Some(160)));
    assert!(decode_video_frames(&out_down.output).unwrap() > 40);

    // 320×240 с max_height=720 -> без апскейла (остаётся 320×240).
    let mut keep = request(&clip, 1.0, 3.0, TrimMode::Precise);
    keep.output = dir.join("keep_240.mp4");
    keep.max_height = Some(720);
    let out_keep = trim::trim(&keep, &Arc::new(Progress::default())).expect("без апскейла");
    let info_keep = media::probe(&out_keep.output).unwrap();
    let v_keep = info_keep.video().unwrap();
    assert_eq!((v_keep.width, v_keep.height), (Some(320), Some(240)));

    std::fs::remove_dir_all(&dir).ok();
}

/// Строит сложный высокодинамичный клип с белым шумом (`pattern=snow`) и звуком.
fn make_noisy_clip(
    path: &Path,
    seconds: u64,
    freqs: &[f64],
    codec: VideoCodec,
) -> anyhow::Result<()> {
    use gstreamer::prelude::*;
    use replay_rs::config::Config;

    let cfg = Config {
        fps: 30,
        gop: 1.0,
        bitrate: 2500,
        ..Config::default()
    };
    let enc = if codec == VideoCodec::H265 {
        replay_rs::encoders::resolve_quick(&Config {
            encoder: replay_rs::config::Encoder::Element("x265enc".into()),
            video_codec: codec,
            ..Config::default()
        })
    } else {
        replay_rs::encoders::resolve_bitrate_controlled(codec)
    }
    .ok_or_else(|| anyhow::anyhow!("нет кодировщика {} с управлением битрейтом", codec.label()))?;
    let frames = seconds * 30;
    let mut desc = format!(
        "videotestsrc num-buffers={frames} pattern=snow ! video/x-raw,width=640,height=360,framerate=30/1 \
         ! {conv} ! {enc} ! {parser} ! mp4mux name=mux faststart=true ! filesink name=out",
        conv = enc.convert(),
        enc = enc.encoder_desc(&cfg),
        parser = codec.mux_parser(),
    );
    if !freqs.is_empty() {
        let codec = replay_rs::audio::choose_codec(replay_rs::audio::CodecPreference::Auto)
            .codec()
            .ok_or_else(|| anyhow::anyhow!("нет кодировщика звука"))?;
        let parser = codec
            .parser()
            .map(|p| format!("{p} ! "))
            .unwrap_or_default();
        let audio_bufs = (seconds * 48_000).div_ceil(1024);
        for &freq in freqs {
            desc.push_str(&format!(
                " audiotestsrc freq={freq} num-buffers={audio_bufs} samplesperbuffer=1024 \
                  ! audio/x-raw,format=F32LE,rate=48000,channels=2 ! audioconvert ! {} ! {parser}mux.",
                codec.encoder_desc(128)
            ));
        }
    }
    let pipeline = gst::parse::launch(&desc)?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow::anyhow!("не Pipeline"))?;
    replay_rs::platform::set_file_location(&pipeline, "out", path)?;
    pipeline.set_state(gst::State::Playing)?;
    let bus = pipeline.bus().unwrap();
    let msg = bus.timed_pop_filtered(
        gst::ClockTime::from_seconds(120),
        &[gst::MessageType::Eos, gst::MessageType::Error],
    );
    pipeline.set_state(gst::State::Null)?;
    match msg.as_ref().map(|m| m.view()) {
        Some(gst::MessageView::Eos(_)) => Ok(()),
        Some(gst::MessageView::Error(e)) => anyhow::bail!("{} ({:?})", e.error(), e.debug()),
        _ => anyhow::bail!("шумный клип не записался за 120 с"),
    }
}

/// Проверка строгого соблюдения лимита размера:
/// 1) `Original` (`max_bytes: None`) — 1 проход;
/// 2) укладывается с 1-й попытки и регистрируется в реестре;
/// 3) при перелёте в 1-м проходе срабатывает повторная подстройка и итог <= лимита;
/// 4) невозможный лимит завершается ошибкой, не публикует файл и не оставляет `.part`.
#[test]
#[ignore = "нужны кодировщики H.264 и звука"]
fn size_limit_enforces_actual_file_size_with_retries_and_clean_failure() {
    gst::init().unwrap();
    let dir = temp_dir("size-limit");
    let clip = dir.join("replay_snow.mp4");
    make_noisy_clip(&clip, 6, &[440.0], VideoCodec::H264).expect("шумный клип");
    let orig_bytes = std::fs::read(&clip).unwrap();

    // 1) Original (без лимита): 1 попытка, регистрируется в реестре.
    let mut orig_req = request(&clip, 0.5, 4.5, TrimMode::Precise);
    orig_req.output = dir.join("out_original.mp4");
    orig_req.max_bytes = None;
    let p_orig = Arc::new(Progress::default());
    let out_orig = trim::trim(&orig_req, &p_orig).expect("Original");
    assert_eq!(p_orig.attempt_info(), (1, 1));
    assert!(replay_rs::saver::is_managed_clip(&out_orig.output));

    // 2) Щедрый лимит — укладывается с 1-й попытки.
    let mut easy_req = request(&clip, 0.5, 4.5, TrimMode::Precise);
    easy_req.output = dir.join("out_easy.mp4");
    easy_req.bitrate_kbps = 800;
    easy_req.max_bytes = Some(2_000_000);
    let p_easy = Arc::new(Progress::default());
    let out_easy = trim::trim(&easy_req, &p_easy).expect("укладывается с 1-й попытки");
    assert_eq!(p_easy.attempt_info().0, 1);
    assert!(std::fs::metadata(&out_easy.output).unwrap().len() <= 2_000_000);
    assert!(replay_rs::saver::is_managed_clip(&out_easy.output));

    // 3) Жёсткий лимит с завышенным начальным битрейтом на шумном видео:
    // 1-я попытка (2500 кбит/с на 4 с ≈ 1.3 МБ) гарантированно перелетит 320 КБ,
    // а повторная подстройка должна уложить итог <= 320 КБ.
    let mut retry_req = request(&clip, 0.5, 4.5, TrimMode::Precise);
    retry_req.output = dir.join("out_retry.mp4");
    retry_req.bitrate_kbps = 2500;
    retry_req.audio_bitrate_kbps = 128;
    retry_req.max_bytes = Some(320_000);
    let p_retry = Arc::new(Progress::default());
    let out_retry = trim::trim(&retry_req, &p_retry).expect("повторная подстройка под лимит");
    let final_size = std::fs::metadata(&out_retry.output).unwrap().len();
    assert!(
        final_size <= 320_000,
        "итоговый размер {final_size} превысил лимит 320000"
    );
    assert!(
        p_retry.attempt_info().0 >= 2,
        "ожидался повторный проход, попытка: {:?}",
        p_retry.attempt_info()
    );
    assert!(replay_rs::saver::is_managed_clip(&out_retry.output));
    assert!(!replay_rs::saver::part_path(&retry_req.output).exists());

    // 4) Невозможный лимит (15 КБ для 4 с клипа): явная ошибка, файла и `.part` нет.
    let mut impossible = request(&clip, 0.5, 4.5, TrimMode::Precise);
    impossible.output = dir.join("out_impossible.mp4");
    impossible.bitrate_kbps = 500;
    impossible.max_bytes = Some(15_000);
    let p_imp = Arc::new(Progress::default());
    let err = trim::trim(&impossible, &p_imp).unwrap_err();
    let msg = format!("{err:#}");
    assert!(msg.contains("не удалось уложить экспорт в лимит"), "{msg}");
    assert!(!impossible.output.exists());
    assert!(!replay_rs::saver::part_path(&impossible.output).exists());

    // Оригинал остался полностью нетронутым.
    assert_eq!(std::fs::read(&clip).unwrap(), orig_bytes);

    std::fs::remove_dir_all(&dir).ok();
}

/// Лимит размера корректно работает с 0, 1 и 2 звуковыми дорожками (со сведением и без).
#[test]
#[ignore = "нужны кодировщики H.264 и звука"]
fn size_limit_handles_zero_one_and_two_audio_tracks() {
    gst::init().unwrap();
    let dir = temp_dir("size-audio");

    for (tag, freqs, mix) in [
        ("0tracks", &[][..], false),
        ("1track", &[440.0][..], false),
        ("2tracks_sep", &[440.0, 880.0][..], false),
        ("2tracks_mix", &[440.0, 880.0][..], true),
    ] {
        let clip = dir.join(format!("src_{tag}.mp4"));
        make_noisy_clip(&clip, 4, freqs, VideoCodec::H264).expect(tag);
        let mut req = request(&clip, 0.5, 3.5, TrimMode::Fast);
        req.output = dir.join(format!("out_{tag}.mp4"));
        req.bitrate_kbps = 2000;
        req.audio_bitrate_kbps = 128;
        req.mix_audio = mix.then(AudioMix::default);
        req.max_bytes = Some(350_000);

        let out = trim::trim(&req, &Arc::new(Progress::default()))
            .unwrap_or_else(|e| panic!("{tag}: {e:#}"));
        let size = std::fs::metadata(&out.output).unwrap().len();
        assert!(size <= 350_000, "{tag}: размер {size} > 350000");
        let expected_audio = if mix && freqs.len() >= 2 {
            1
        } else {
            freqs.len()
        };
        assert_eq!(out.audio_tracks, expected_audio, "{tag}");
        assert!(replay_rs::saver::is_managed_clip(&out.output), "{tag}");
    }

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
#[ignore = "нужен x265enc и декодер HEVC"]
fn hevc_export_with_size_limit_preserves_codec() {
    gst::init().unwrap();
    if gst::ElementFactory::find("x265enc").is_none()
        || gst::ElementFactory::find("avdec_h265").is_none()
    {
        eprintln!("HEVC-тест требует x265enc и avdec_h265");
        return;
    }
    let dir = temp_dir("size-hevc");
    let source = dir.join("noisy-hevc.mp4");
    make_noisy_clip(&source, 4, &[], VideoCodec::H265).unwrap();

    let mut req = request(&source, 0.5, 3.5, TrimMode::Precise);
    req.bitrate_kbps = 2000;
    req.max_bytes = Some(350_000);
    let out = trim::trim(&req, &Arc::new(Progress::default())).unwrap();

    assert!(std::fs::metadata(&out.output).unwrap().len() <= 350_000);
    assert_eq!(
        media::probe(&out.output).unwrap().video().unwrap().media,
        "video/x-h265"
    );
    assert!(decode_video_frames(&out.output).unwrap() >= 85);
    assert!(!replay_rs::saver::part_path(&req.output).exists());

    std::fs::remove_dir_all(dir).unwrap();
}
