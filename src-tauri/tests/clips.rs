//! 视频片段：找得对、位置对、不误报、不自动勾选，删的时候守规矩。视频和声音都是现造的。
mod common;

use std::fs;
use std::io::Write;
use std::os::windows::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use chachong_lib::cache::Cache;
use chachong_lib::control::{Control, Progress};
use chachong_lib::export;
use chachong_lib::model::{Mode, Snapshot};
use chachong_lib::remove::{self, Action, Log, Outcome};
use chachong_lib::store::Ticks;
use chachong_lib::video;
use chachong_lib::view::{build, Item, Level, Prefs, View, Why};
use chachong_lib::winfs::verbatim;
use common::*;

const RATE: usize = 16_000;

fn ffmpeg(args: &[&str]) {
    let ok = Command::new(video::tool().expect("测试要用 ffmpeg")).args(["-v", "error", "-y"]).args(args).stdin(Stdio::null()).status().unwrap();
    assert!(ok.success(), "{args:?}");
}

/// 一段随便编的曲子：每 0.2 秒换一组音，带一点杂音
fn tune(seed: u64, seconds: usize) -> Vec<u8> {
    let step = RATE / 5;
    let dice = bytes(seed, seconds * 5 * 4);
    let noise = bytes(seed + 1, RATE);
    let mut out = Vec::with_capacity(seconds * RATE * 2);
    for i in 0..seconds * RATE {
        let notes = &dice[i / step * 4..][..3];
        let fade = 1.0 - (i % step) as f32 / step as f32 * 0.8;
        let sum: f32 = notes
            .iter()
            .map(|n| (i as f32 / RATE as f32 * 300.0 * 2f32.powf((*n % 36) as f32 / 12.0) * 2.0 * std::f32::consts::PI).sin() * 6000.0 * fade)
            .sum();
        out.extend(((sum + noise[i % RATE] as f32 * 4.0) as i16).to_le_bytes());
    }
    out
}

/// 造一段视频：每两秒换一个场景；`sound` 为空就没有声音
fn film(lab: &Lab, rel: &str, seed: u64, seconds: usize, sound: Option<u64>) {
    let path = lab.path(rel);
    fs::create_dir_all(verbatim(&path[..path.rfind('\\').unwrap()])).unwrap();
    let raw = format!("{path}.raw");
    if let Some(sound) = sound {
        fs::write(verbatim(&raw), tune(sound, seconds)).unwrap();
    }
    let mut child = Command::new(video::tool().expect("测试要用 ffmpeg"));
    child.args(["-v", "error", "-y", "-f", "rawvideo", "-pix_fmt", "bgr24", "-s", "320x180", "-r", "5", "-i", "-"]);
    if sound.is_some() {
        child.args(["-f", "s16le", "-ar", "16000", "-ac", "1", "-i", &raw, "-c:a", "aac", "-b:a", "128k"]);
    }
    let mut child = child.args(["-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p", "-crf", "20", &path]).stdin(Stdio::piped()).spawn().unwrap();
    let mut pipe = child.stdin.take().unwrap();
    for i in 0..seconds * 5 {
        pipe.write_all(&scene(seed * 1000 + i as u64 / 10, 320, 180, (i % 10) as f32 / 10.0)).unwrap();
    }
    drop(pipe);
    assert!(child.wait().unwrap().success());
    let _ = fs::remove_file(verbatim(&raw));
}

const SMALLER: &[&str] = &["-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p", "-crf", "30", "-vf", "scale=240:-2", "-c:a", "aac", "-b:a", "64k"];

/// 从 `from` 里剪一段出来，重新压缩
fn cut(lab: &Lab, from: &str, start: f32, seconds: f32, to: &str, how: &[&str]) {
    let (from, to) = (lab.path(from), lab.path(to));
    fs::create_dir_all(verbatim(&to[..to.rfind('\\').unwrap()])).unwrap();
    let (start, seconds) = (start.to_string(), seconds.to_string());
    ffmpeg(&[&["-ss", &start, "-t", &seconds, "-i", &from], how, &[&to]].concat());
}

/// 两段接起来
fn join_up(lab: &Lab, (a, a_from, a_len): (&str, &str, &str), (b, b_from, b_len): (&str, &str, &str), to: &str) {
    let graph = "[0:v][0:a][1:v][1:a]concat=n=2:v=1:a=1[v][a]";
    ffmpeg(&[
        "-ss", a_from, "-t", a_len, "-i", &lab.path(a), "-ss", b_from, "-t", b_len, "-i", &lab.path(b), "-filter_complex", graph,
        "-map", "[v]", "-map", "[a]", "-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p", &lab.path(to),
    ]);
}

fn names(v: &View) -> Vec<Vec<String>> {
    v.clips
        .iter()
        .map(|g| {
            let mut l: Vec<String> = g.items.iter().map(|i| i.name.clone()).collect();
            l[1..].sort();
            l
        })
        .collect()
}

fn item<'a>(v: &'a View, name: &str) -> &'a Item {
    v.clips.iter().flat_map(|g| &g.items).find(|i| i.name == name).unwrap_or_else(|| panic!("没有 {name}：{:?}", names(v)))
}

fn delete(snap: &mut Snapshot, v: &View, keys: &[u32]) -> Outcome {
    let plan = remove::plan_similar(snap, &v.clips, keys, Action::Delete);
    let out = remove::execute(snap, &plan, &Control::default(), &Progress::default(), &mut Log::open(&test_log_path(snap)));
    remove::apply(snap, &out);
    out
}

#[test]
fn an_only_audio_track_can_have_a_silent_or_audible_tail() {
    for (tail, signal) in [("anullsrc=r=8000:cl=mono:d=7", false), ("sine=f=980:r=8000:d=7", true)] {
        let lab = Lab::new("sound-tail");
        film(&lab, "original.mp4", 120, 23, Some(121));
        ffmpeg(&["-ss", "4", "-t", "12", "-i", &lab.path("original.mp4"), "-f", "lavfi", "-i", tail,
            "-filter_complex_threads", "1", "-filter_complex", "[0:a][1:a]concat=n=2:v=0:a=1[s]",
            "-map", "0:v", "-map", "[s]", "-c:v", "ffv1", "-c:a", "pcm_s16le", "-threads", "1", &lab.path("part.mkv")]);
        let snap = lab.scan(&["."]);
        let v = view(&snap);
        let part = item(&v, "part.mkv");
        let m = part.media.as_ref().unwrap();
        assert!(snap.skips.is_empty() && !part.tick);
        assert!((m.seconds - 12.).abs() < 0.1 && (m.audio_seconds.unwrap() - 19.).abs() < 0.1);
        assert!(part.clip.as_ref().unwrap().parts.iter().map(|p| p.seconds).sum::<f32>() <= 12.01);
        assert_eq!(m.tail_signal, Some(signal));
        assert!(part.media_warning.as_ref().unwrap().contains(if signal { "含声音信号" } else { "静音" }));
    }
}

#[test]
fn silent_first_track_and_a_brief_visual_change() {
    let lab = Lab::new("default-audio-and-gap");
    film(&lab, "original.mp4", 73, 36, Some(141));
    ffmpeg(&["-ss", "5", "-t", "16", "-i", &lab.path("original.mp4"), "-f", "lavfi",
        "-i", "anullsrc=r=8000:cl=mono:d=16", "-map", "0:v", "-map", "1:a", "-map", "0:a",
        "-disposition:a:0", "0", "-disposition:a:1", "default",
        "-vf", "negate=enable='between(n,38,42)'", "-c:v", "ffv1", "-c:a", "pcm_s16le", "-threads", "1", &lab.path("part.mkv")]);
    let cache = memory();
    for _ in 0..2 {
        let snap = lab.try_scan(Mode::Find, &["."], &cache).unwrap();
        let v = view(&snap);
        let part = item(&v, "part.mkv");
        let facts = part.clip.as_ref().unwrap();
        assert!(!part.tick && part.media_warning.as_ref().unwrap().contains("默认轨"));
        assert!((facts.missing - 1.0).abs() < 0.3, "{facts:?}");
    }
}

#[test]
fn extra_audio_and_subtitle_tails_do_not_extend_the_picture() {
    let lab = Lab::new("extra-tracks");
    film(&lab, "original.mp4", 120, 23, Some(121));
    let sub = lab.write("after.srt", b"1\n00:00:14,000 --> 00:00:18,000\nCREDITS\n");
    ffmpeg(&["-ss", "4", "-t", "12", "-i", &lab.path("original.mp4"), "-f", "lavfi",
        "-i", "anullsrc=r=8000:cl=mono:d=25", "-i", &sub,
        "-map", "0:v", "-map", "0:a", "-map", "1:a", "-map", "2:s",
        "-c:v", "ffv1", "-c:a", "pcm_s16le", "-c:s", "srt", "-threads", "1", &lab.path("part.mkv")]);
    let cache = memory();
    for _ in 0..2 {
        let snap = lab.try_scan(Mode::Find, &["."], &cache).unwrap();
        let v = view(&snap);
        assert!(snap.skips.is_empty(), "{:?}", snap.skips);
        let part = item(&v, "part.mkv");
        assert!(!part.tick && (part.media.as_ref().unwrap().seconds - 12.).abs() < 0.1);
        let warning = part.media_warning.as_deref().unwrap();
        assert!(warning.contains("音轨") && warning.contains("字幕"));
    }
}

#[test]
fn clips_are_found_with_their_place_and_nothing_else() {
    let lab = Lab::new("clips");
    std::thread::scope(|s| {
        s.spawn(|| film(&lab, "原片.mp4", 1, 90, Some(10)));
        s.spawn(|| film(&lab, "别的.mp4", 2, 80, Some(20)));
        // 配乐一样、画面不同
        s.spawn(|| film(&lab, "同配乐.mp4", 3, 40, Some(10)));
        // 画面一样、没有声音，和换了配音
        s.spawn(|| film(&lab, "没声音.mp4", 1, 40, None));
        s.spawn(|| film(&lab, "换配音.mp4", 1, 42, Some(30)));
    });
    std::thread::scope(|s| {
        s.spawn(|| cut(&lab, "原片.mp4", 30.3, 20.0, "下载/中间.mp4", SMALLER));
        s.spawn(|| cut(&lab, "原片.mp4", 5.0, 12.0, "下载/短.mkv", &["-c:v", "libx265", "-x265-params", "log-level=error", "-crf", "30", "-af", "volume=-12dB", "-c:a", "libopus", "-b:a", "32k"]));
        s.spawn(|| cut(&lab, "原片.mp4", 60.0, 15.0, "下载/更清楚.mp4", &["-c:v", "libx264", "-pix_fmt", "yuv420p", "-vf", "scale=640:-2", "-c:a", "aac"]));
        s.spawn(|| cut(&lab, "原片.mp4", 40.0, 5.0, "下载/太短.mp4", SMALLER));
        s.spawn(|| join_up(&lab, ("别的.mp4", "50", "10"), ("原片.mp4", "0", "45"), "换片头.mp4"));
        s.spawn(|| join_up(&lab, ("原片.mp4", "0", "30"), ("原片.mp4", "55", "30"), "剪掉中间.mp4"));
        // 大半是别的：不到一半在原片里
        s.spawn(|| join_up(&lab, ("别的.mp4", "10", "30"), ("原片.mp4", "20", "14"), "拼的.mp4"));
    });
    let snap = lab.scan(&["."]);
    let v = view(&snap);
    let want = ["原片.mp4", "下载/中间.mp4", "下载/更清楚.mp4", "下载/短.mkv", "剪掉中间.mp4", "换片头.mp4"].map(|n| n.trim_start_matches("下载/").to_string());
    let mut got = names(&v);
    got.iter_mut().for_each(|g| g[1..].sort());
    let mut want = want.to_vec();
    want[1..].sort();
    assert_eq!(got.iter().find(|g| g[0] == "原片.mp4"), Some(&want), "{got:?}");
    assert!(got.iter().flatten().all(|n| !["同配乐.mp4", "没声音.mp4", "换配音.mp4", "太短.mp4"].contains(&n.as_str())), "{got:?}");
    // 用掉的“别的.mp4”那 30 秒占拼的 44 秒不到七成，普通一档不列
    assert!(got.iter().flatten().all(|n| n != "拼的.mp4"), "{got:?}");
    assert_eq!((snap.stats.clips, snap.stats.silent), (Some(12 - 1), 1), "太短的不听");
    assert!(v.clips.iter().flat_map(|g| &g.items).all(|i| !i.tick), "一律不自动勾选");
    assert_eq!(v.clips.iter().find(|g| g.items[0].name == "原片.mp4").unwrap().why, Why::Longest);

    let place = |name: &str| item(&v, name).clip.clone().unwrap();
    let at = place("中间.mp4");
    assert!(at.parts.len() == 1 && (at.parts[0].at - at.parts[0].from - 30.3).abs() < 0.3 && at.missing == 0.0 && !at.sharper, "{at:?}");
    let at = place("短.mkv");
    assert!((at.parts[0].at - at.parts[0].from - 5.0).abs() < 0.3 && at.missing == 0.0, "{at:?}");
    assert!(place("更清楚.mp4").sharper);
    let at = place("换片头.mp4");
    assert!((at.missing - 10.0).abs() < 2.0 && (at.parts[0].from - 10.0).abs() < 1.5, "{at:?}");
    let at = place("剪掉中间.mp4");
    assert!(at.parts.len() == 2 && at.missing == 0.0 && (at.parts[1].at - at.parts[1].from - 25.0).abs() < 0.3, "{at:?}");

    // 严格一档：缺了片头的不算；宽松一档：多一些
    let level = |level| names(&build(&snap, &Prefs { level, ..Default::default() })).concat();
    assert!(!level(Level::Strict).contains(&"换片头.mp4".to_string()) && level(Level::Strict).contains(&"中间.mp4".to_string()));
    assert!(level(Level::Loose).contains(&"拼的.mp4".to_string()));

    // 导出、存盘再读回来
    let ticks = Ticks { finished: snap.finished, clips: Some(vec![item(&v, "中间.mp4").key]), ..Default::default() };
    export::write(&PathBuf::from(lab.path("清单.xlsx")), &snap, &v, &ticks).unwrap();
    let back: Snapshot = serde_json::from_str(&serde_json::to_string(&snap).unwrap()).unwrap();
    assert_eq!(names(&view(&back)), names(&v));
}

#[test]
fn deleting_a_clip_needs_the_long_one_and_memory_is_reused() {
    let lab = Lab::new("clip-delete");
    film(&lab, "长.mp4", 5, 60, Some(50));
    std::thread::scope(|s| {
        s.spawn(|| cut(&lab, "长.mp4", 10.0, 15.0, "一.mp4", SMALLER));
        s.spawn(|| cut(&lab, "长.mp4", 30.0, 20.0, "二.mp4", SMALLER));
        s.spawn(|| cut(&lab, "长.mp4", 0.0, 60.0, "压缩.mp4", SMALLER));
    });
    fs::copy(verbatim(&lab.path("一.mp4")), verbatim(&lab.path("一 (1).mp4"))).unwrap();
    let cache = Cache::open(&PathBuf::from(lab.path("记录.db"))).unwrap();
    let mut snap = lab.try_scan(Mode::Find, &["."], &cache).unwrap();
    let v = view(&snap);
    // 整部的压缩版归“相似视频”，不在这里重复列；相同的两份都列出来
    assert_eq!(names(&v), vec![vec!["长.mp4", "一 (1).mp4", "一.mp4", "二.mp4"]]);
    assert_eq!(v.videos.len(), 1);

    // 独占期间所有视频都应标为无法读取，解锁后再核对同一缓存的结果。
    let all = ["长.mp4", "一.mp4", "一 (1).mp4", "二.mp4", "压缩.mp4"];
    let locks: Vec<_> = all.iter().map(|n| fs::OpenOptions::new().read(true).share_mode(0).open(verbatim(&lab.path(n))).unwrap()).collect();
    let locked = lab.try_scan(Mode::Find, &["."], &cache).unwrap();
    assert_eq!(locked.skips.iter().filter(|s| s.reason == chachong_lib::winfs::Reason::InUse).count(), all.len());
    assert!(view(&locked).clips.is_empty());
    drop(locks);
    let again = lab.try_scan(Mode::Find, &["."], &cache).unwrap();
    assert_eq!((again.stats.skipped, names(&view(&again))), (0, names(&v)));

    let key = |name: &str| item(&v, name).key;
    let every: Vec<u32> = v.clips[0].items.iter().map(|i| i.key).collect();
    assert_eq!(delete(&mut snap, &v, &every).files, 0, "全勾上时一个都不删");
    // 长的被改过：片段不能删
    let good = fs::read(verbatim(&lab.path("长.mp4"))).unwrap();
    let mut bad = good.clone();
    *bad.last_mut().unwrap() ^= 1;
    lab.write("长.mp4", &bad);
    let only = remove::plan_similar(&snap, &v.clips, &[key("一.mp4"), key("一 (1).mp4"), key("二.mp4")], Action::Delete);
    let out = remove::execute(&snap, &only, &Control::default(), &Progress::default(), &mut Log::open(&test_log_path(&snap)));
    assert_eq!((out.files, out.problems.len()), (0, 3), "{:?}", out.problems);
    lab.write("长.mp4", &good);
    let time = snap.files[key("长.mp4") as usize].mtime;
    let file = fs::OpenOptions::new().write(true).open(verbatim(&lab.path("长.mp4"))).unwrap();
    file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_nanos((time - 116_444_736_000_000_000) * 100)).unwrap();
    drop(file);
    let out = delete(&mut snap, &v, &[key("一.mp4"), key("二.mp4")]);
    assert_eq!((out.files, out.problems.len()), (2, 0), "{:?}", out.problems);
    assert!(lab.exists("长.mp4") && lab.exists("压缩.mp4") && lab.exists("一 (1).mp4") && !lab.exists("一.mp4") && !lab.exists("二.mp4"));
    assert_eq!(names(&view(&snap)), vec![vec!["长.mp4", "一 (1).mp4"]]);
}
