//! 同一首歌：换了格式的找得到，伴奏、别的歌不混进来，不自动勾选，删的时候守规矩。曲子都是现造的。
mod common;

use std::fs;
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;
use std::process::{Command, Stdio};

use chachong_lib::cache::Cache;
use chachong_lib::control::{Control, Progress};
use chachong_lib::export;
use chachong_lib::model::{Mode, Snapshot};
use chachong_lib::remove::{self, Action, Log};
use chachong_lib::store::Ticks;
use chachong_lib::video;
use chachong_lib::view::{build, Item, Level, Prefs, View, Why};
use chachong_lib::winfs::verbatim;
use common::*;

const RATE: usize = 22_050;

/// 伴奏加一条“人声”；`voice` 为空就只有伴奏
fn tune(back: u64, voice: Option<u64>, seconds: usize) -> Vec<u8> {
    let sing = |seed: u64, step: usize, low: f32, loud: f32, out: &mut Vec<f32>| {
        let dice = bytes(seed, seconds * RATE / step + 1);
        let mut phase = [0f32; 3];
        for (i, v) in out.iter_mut().enumerate() {
            let n = dice[i / step];
            let hz = low * 2f32.powf((n % 24) as f32 / 12.0);
            let fade = 1.0 - (i % step) as f32 / step as f32 * 0.7;
            for (k, p) in phase.iter_mut().enumerate() {
                *p = (*p + hz * (k + 1) as f32 / RATE as f32).fract();
                *v += (*p * std::f32::consts::TAU).sin() * loud * fade / (k + 1) as f32;
            }
        }
    };
    let mut out = vec![0f32; seconds * RATE];
    sing(back, RATE / 4, 220.0, 3500.0, &mut out);
    sing(back + 1, RATE / 2, 330.0, 3000.0, &mut out);
    if let Some(voice) = voice {
        sing(voice, RATE / 7, 500.0, 6000.0, &mut out);
    }
    out.iter().flat_map(|v| (v.clamp(-32000.0, 32000.0) as i16).to_le_bytes()).collect()
}

fn save(lab: &Lab, rel: &str, back: u64, voice: Option<u64>, seconds: usize, how: &[&str]) {
    let raw = lab.write(&format!("{rel}.raw"), &tune(back, voice, seconds));
    let to = lab.path(rel);
    let ok = Command::new(video::tool().expect("测试要用 ffmpeg"))
        .args(["-v", "error", "-y", "-f", "s16le", "-ar", "22050", "-ac", "1", "-i", &raw])
        .args(how)
        .arg(&to)
        .stdin(Stdio::null())
        .status()
        .unwrap();
    assert!(ok.success(), "{rel}");
    fs::remove_file(verbatim(&raw)).unwrap();
}

fn names(v: &View) -> Vec<Vec<String>> {
    v.songs
        .iter()
        .map(|g| {
            let mut l: Vec<String> = g.items.iter().map(|i| i.name.clone()).collect();
            l[1..].sort();
            l
        })
        .collect()
}

fn item<'a>(v: &'a View, name: &str) -> &'a Item {
    v.songs.iter().flat_map(|g| &g.items).find(|i| i.name == name).unwrap_or_else(|| panic!("没有 {name}：{:?}", names(v)))
}

fn delete(snap: &mut Snapshot, v: &View, keys: &[u32]) -> remove::Outcome {
    let plan = remove::plan_similar(snap, &v.songs, keys, Action::Delete);
    let out = remove::execute(snap, &plan, &Control::default(), &Progress::default(), &mut Log::open(&test_log_path(snap)));
    remove::apply(snap, &out);
    out
}

fn make(lab: &Lab) {
    std::thread::scope(|s| {
        s.spawn(|| save(lab, "歌/原版.flac", 1, Some(50), 60, &[]));
        s.spawn(|| save(lab, "歌/压缩.mp3", 1, Some(50), 60, &["-b:a", "96k", "-af", "volume=-6dB"]));
        s.spawn(|| save(lab, "歌/试听.m4a", 1, Some(50), 60, &["-ss", "15", "-t", "25", "-c:a", "aac", "-b:a", "96k"]));
        s.spawn(|| save(lab, "歌/伴奏.mp3", 1, None, 60, &["-b:a", "192k"]));
        s.spawn(|| save(lab, "歌/同伴奏别的歌.mp3", 1, Some(70), 60, &["-b:a", "192k"]));
        s.spawn(|| save(lab, "歌/别的.mp3", 9, Some(90), 55, &["-b:a", "192k"]));
        s.spawn(|| save(lab, "歌/铃声.mp3", 1, Some(50), 12, &["-b:a", "192k"]));
    });
    lab.write("歌/坏的.mp3", &bytes(3, 5000));
}

#[test]
fn versions_of_a_song_are_grouped_and_others_are_not() {
    let lab = Lab::new("songs");
    make(&lab);
    // 两份 MP3 同码率同大小，不能让并行编码的完成顺序决定哪份是比较基准。
    lab.age("歌/伴奏.mp3", 3);
    let cache = Cache::open(Path::new(&lab.path("../")).join(format!("{}.db", lab.root.rsplit('\\').next().unwrap())).as_path()).unwrap();
    let snap = lab.try_scan(Mode::Find, &["歌"], &cache).unwrap();
    let v = view(&snap);
    assert_eq!(names(&v), [["原版.flac", "压缩.mp3", "试听.m4a"]]);
    let g = &v.songs[0];
    assert!(g.why == Why::BestSound && g.items[0].keep && g.items.iter().all(|i| !i.tick));
    let (small, part) = (item(&v, "压缩.mp3").song.clone().unwrap(), item(&v, "试听.m4a").song.clone().unwrap());
    assert!(small.only == 0.0 && small.lacks == 0.0 && !small.better && !small.other, "{small:?}");
    assert!(part.only == 0.0 && (part.lacks - 35.0).abs() < 3.0, "{part:?}");
    assert_eq!(snap.stats.songs, Some(8));
    assert!(snap.skips.iter().any(|s| s.path.ends_with("坏的.mp3")), "{:?}", snap.skips);
    assert!(v.videos.is_empty() && v.clips.is_empty() && v.groups.is_empty());

    // 宽松时，伴奏也列出来，但说清楚录音不一样
    let loose = build(&snap, &Prefs { level: Level::Loose, ..Default::default() });
    assert!(item(&loose, "伴奏.mp3").song.clone().unwrap().other);
    // 调换这两份的时间顺序，录音差异仍应标在非基准文件上。
    let mut reversed = snap.clone();
    let backing = item(&loose, "伴奏.mp3").key as usize;
    let other = item(&loose, "同伴奏别的歌.mp3").key as usize;
    let old = reversed.files[backing].mtime;
    reversed.files[backing].mtime = reversed.files[other].mtime;
    reversed.files[other].mtime = old;
    let switched = build(&reversed, &Prefs { level: Level::Loose, ..Default::default() });
    let group = switched.songs.iter().find(|g| g.items.iter().any(|i| i.key == backing as u32)).unwrap();
    assert!(group.items.iter().any(|i| !i.keep && i.song.as_ref().unwrap().other));
    assert!(loose.songs.iter().flat_map(|g| &g.items).all(|i| i.name != "别的.mp3" && !i.tick));

    // 优先文件夹里只有试听的那段：留它，但要说别的更全、更好
    fs::create_dir_all(verbatim(&lab.path("歌/优先"))).unwrap();
    fs::rename(verbatim(&lab.path("歌/试听.m4a")), verbatim(&lab.path("歌/优先/试听.m4a"))).unwrap();
    // 独占期间不采用旧记录，解锁后恢复对照。
    let locks: Vec<_> = ["原版.flac", "压缩.mp3", "伴奏.mp3"].iter().map(|n| fs::OpenOptions::new().read(true).share_mode(0).open(verbatim(&lab.path(&format!("歌/{n}")))).unwrap()).collect();
    let locked = lab.try_scan(Mode::Find, &["歌"], &cache).unwrap();
    assert_eq!(locked.skips.iter().filter(|s| s.reason == chachong_lib::winfs::Reason::InUse).count(), locks.len());
    assert!(view(&locked).songs.iter().flat_map(|g| &g.items)
        .all(|i| !matches!(i.name.as_str(), "原版.flac" | "压缩.mp3" | "伴奏.mp3")));
    drop(locks);
    let again = lab.try_scan(Mode::Find, &["歌"], &cache).unwrap();
    let v = build(&again, &Prefs { priority: vec![lab.path("歌/优先")], ..Default::default() });
    assert_eq!(v.songs[0].items[0].name, "试听.m4a");
    assert_eq!(v.songs[0].why, Why::Priority);
    let full = item(&v, "原版.flac").song.clone().unwrap();
    assert!(full.better && (full.only - 35.0).abs() < 3.0, "{full:?}");
    let ticks = Ticks { finished: again.finished, songs: Some(vec![item(&v, "压缩.mp3").key]), ..Default::default() };
    export::write(Path::new(&lab.path("清单.xlsx")), &again, &v, &ticks).unwrap();
    drop(cache);
    for end in ["", "-wal", "-shm"] {
        let _ = fs::remove_file(verbatim(&format!("{}.db{end}", lab.root)));
    }
}

#[test]
fn a_silent_first_track_uses_the_default_track_and_its_codec() {
    let lab = Lab::new("fallback-track");
    for (name, maps) in [("ref.wav", &["-map", "0:a"][..]), ("multi.mka", &["-map", "1:a", "-map", "0:a",
        "-c:a:1", "flac", "-disposition:a:0", "0", "-disposition:a:1", "default"][..])] {
        assert!(Command::new(video::tool().unwrap()).args(["-v", "error", "-nostdin", "-filter_threads", "1",
            "-f", "lavfi", "-i", "anoisesrc=color=pink:sample_rate=8000:duration=26:seed=1047",
            "-f", "lavfi", "-i", "anullsrc=r=8000:cl=mono:d=26", "-c:a:0", "pcm_s16le", "-threads", "1"])
            .args(maps).arg(lab.path(name)).status().unwrap().success());
    }
    let cache = memory();
    for _ in 0..2 {
        let snap = lab.try_scan(Mode::Find, &["."], &cache).unwrap();
        let v = view(&snap);
        let facts = item(&v, "multi.mka").song.as_ref().unwrap();
        assert_eq!(facts.codec, "flac");
        assert!(facts.track_warning.as_ref().unwrap().contains("第 2 条"));
        assert!(v.songs[0].items.iter().all(|i| !i.tick));
    }
}

#[test]
fn a_low_frequency_channel_is_checked_before_recommending_a_copy() {
    let lab = Lab::new("surround");
    for (name, effect) in [("a.wav", "anullsrc=r=8000:cl=mono:d=26"), ("b.wav", "sine=f=70:r=8000:d=26")] {
        assert!(Command::new(video::tool().unwrap()).args(["-v", "error", "-nostdin", "-filter_complex_threads", "1",
            "-f", "lavfi", "-i", "anoisesrc=color=pink:sample_rate=8000:duration=26:seed=1047",
            "-f", "lavfi", "-i", effect, "-filter_complex", "[0:a][1:a]join=inputs=2:channel_layout=stereo:map=0.0-FL|1.0-FR,pan=5.1|FC=c0|LFE=c1[a]",
            "-map", "[a]", "-c:a", "pcm_s16le", "-threads", "1"]).arg(lab.path(name)).status().unwrap().success());
    }
    let snap = lab.scan(&["."]);
    let v = view(&snap);
    let other = v.songs[0].items.iter().find(|i| !i.keep).unwrap();
    assert!(other.score.is_none() && !other.tick);
    assert!(other.song.as_ref().unwrap().track_warning.as_ref().unwrap().contains("低频"));
}

#[test]
fn additional_audio_tracks_are_kept_and_reported() {
    let lab = Lab::new("music-tracks");
    for name in ["brief", "full"] {
        let mut ff = Command::new(video::tool().unwrap());
        ff.args(["-v", "error", "-nostdin", "-f", "lavfi", "-i", "anoisesrc=color=pink:sample_rate=8000:duration=26:seed=1047",
            "-f", "lavfi", "-i", "anoisesrc=color=white:sample_rate=8000:duration=26:seed=2905", "-map", "0:a"]);
        if name == "full" {
            ff.args(["-map", "1:a"]);
        }
        assert!(ff.args(["-c:a", "flac", &lab.path(&format!("{name}.mka"))]).status().unwrap().success());
    }
    let snap = lab.scan(&["."]);
    let v = view(&snap);
    let full = item(&v, "full.mka");
    assert!(full.keep && !full.tick);
    assert_eq!(full.song.as_ref().unwrap().tracks, 2);
    let brief = item(&v, "brief.mka");
    assert!(!brief.tick);
    assert!(brief.song.as_ref().unwrap().track_warning.as_ref().unwrap().contains("其他音轨未核对"));
}

#[test]
fn deleting_songs_keeps_the_rules() {
    let lab = Lab::new("songs-delete");
    make(&lab);
    let mut snap = lab.scan(&["歌"]);
    let v = view(&snap);
    let key = |n: &str| item(&v, n).key;
    // 全勾：一个都不删
    let out = delete(&mut snap, &v, &[key("原版.flac"), key("压缩.mp3"), key("试听.m4a")]);
    assert_eq!(out.files, 0);
    // 扫描以后变过的不删
    let mut data = fs::read(verbatim(&lab.path("歌/试听.m4a"))).unwrap();
    data.extend(b"more");
    lab.write("歌/试听.m4a", &data);
    let out = delete(&mut snap, &v, &[key("压缩.mp3"), key("试听.m4a")]);
    assert_eq!(out.files, 1, "{:?}", out.problems);
    assert!(!lab.exists("歌/压缩.mp3") && lab.exists("歌/试听.m4a") && lab.exists("歌/原版.flac") && lab.exists("歌/伴奏.mp3"));
}
