//! AI 看图：裁过、翻转、转向、调色的找得到，不同的画面不混进来，一律不自动勾选。
//! 要用项目里 `ai` 文件夹的模型和运行组件。图片和视频都是现造的。
mod common;

use std::collections::BTreeMap;
use std::fs;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use chachong_lib::cache::Cache;
use chachong_lib::control::{Control, Progress};
use chachong_lib::eye::Eye;
use chachong_lib::export;
use chachong_lib::model::{Mode, Snapshot};
use chachong_lib::remove::{self, Action, Log, Outcome};
use chachong_lib::scan::{scan, Request};
use chachong_lib::store::Ticks;
use chachong_lib::video;
use chachong_lib::view::{build, AiFacts, Item, Level, Prefs, View};
use chachong_lib::winfs::verbatim;
use common::*;
use windows::Win32::Graphics::Imaging::GUID_ContainerFormatJpeg;

fn parts() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().join("ai")
}

fn prepare() {
    std::env::set_var("CHACHONG_AI_DIR", parts());
    std::env::set_var("CHACHONG_EYE", env!("CARGO_BIN_EXE_chachong"));
}

fn look(lab: &Lab, cache: &Cache) -> Snapshot {
    prepare();
    let request = Request { mode: Mode::Find, roots: vec![lab.root.clone()], exclude: vec![], images: true, videos: true, clips: false, ai: true, docs: false, songs: false, setups: false };
    scan(&request, cache, &Control::default(), &Progress::default()).unwrap()
}

type Pixels = (Vec<u8>, usize, usize);

fn part((p, w, _): &Pixels, x: usize, y: usize, cw: usize, ch: usize) -> Pixels {
    ((y..y + ch).flat_map(|r| p[(r * w + x) * 3..(r * w + x + cw) * 3].to_vec()).collect(), cw, ch)
}

/// 新画面的每个点从原画面的哪里来
fn remap((p, w, _): &Pixels, nw: usize, nh: usize, from: impl Fn(usize, usize) -> (usize, usize)) -> Pixels {
    let mut out = Vec::new();
    for y in 0..nh {
        for x in 0..nw {
            let (sx, sy) = from(x, y);
            out.extend(&p[(sy * w + sx) * 3..][..3]);
        }
    }
    (out, nw, nh)
}

fn save(lab: &Lab, rel: &str, (p, w, h): &Pixels) {
    lab.write(rel, &encode_picture(&GUID_ContainerFormatJpeg, *w as u32, *h as u32, p).unwrap());
}

fn names(v: &View) -> Vec<Vec<String>> {
    let mut out: Vec<Vec<String>> = v
        .ai
        .iter()
        .map(|g| {
            let mut l: Vec<String> = g.items.iter().map(|i| i.name.clone()).collect();
            l[1..].sort();
            l
        })
        .collect();
    out.sort();
    out
}

fn item<'a>(v: &'a View, name: &str) -> &'a Item {
    v.ai.iter().flat_map(|g| &g.items).find(|i| i.name == name).unwrap_or_else(|| panic!("没有 {name}：{:?}", names(v)))
}

fn facts(v: &View, name: &str) -> AiFacts {
    item(v, name).ai.unwrap()
}

fn delete(snap: &mut Snapshot, v: &View, keys: &[u32]) -> Outcome {
    let plan = remove::plan_similar(snap, &v.ai, keys, Action::Delete);
    let out = remove::execute(snap, &plan, &Control::default(), &Progress::default(), &mut Log::open(&test_log_path(snap)));
    remove::apply(snap, &out);
    out
}

#[test]
fn it_refuses_to_start_unless_reporting_is_switched_off() {
    // 微软的组件默认会发使用统计，没看到关掉的开关就不能加载它
    let run = |value: Option<&str>| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_chachong"));
        c.arg("--eye").arg(parts().join("dinov2-small.onnx")).arg(parts().join("onnxruntime.dll")).arg("1").stdin(Stdio::null()).env_remove("ORT_DISABLE_TELEMETRY");
        if let Some(value) = value {
            c.env("ORT_DISABLE_TELEMETRY", value);
        }
        c.output().unwrap().stdout
    };
    assert!(run(None).is_empty());
    assert!(run(Some("0")).is_empty());
    assert_eq!(run(Some("1")), b"eye1");
    prepare();
    let mut eye = Eye::open(2).unwrap();
    let blank = vec![90u8; 224 * 224 * 3];
    let seen = eye.see(&[&blank, &blank]).unwrap();
    assert!(seen.len() == 2 && seen[0] == seen[1] && (seen[0].iter().map(|v| v * v).sum::<f32>() - 1.0).abs() < 1e-3);
}

#[test]
fn rotated_animation_requires_a_match_on_every_frame() {
    let lab = Lab::new("turn-animation");
    for (name, filter) in [
        ("original", "null"),
        ("turned", "hflip,vflip"),
        ("different", "hflip,vflip,drawbox=color=blue:t=fill:enable='gte(n,1)'"),
    ] {
        let target = lab.path(&format!("{name}.png"));
        assert!(Command::new(video::tool().unwrap())
            .args(["-nostdin", "-v", "error", "-f", "lavfi", "-i", "testsrc=size=192x128:rate=2:duration=1",
                "-vf", filter, "-threads", "1", "-f", "apng", &target])
            .status().unwrap().success());
    }
    let cache = memory();
    for _ in 0..2 {
        let snap = look(&lab, &cache);
        assert!(snap.skips.is_empty() && !snap.stats.no_ai);
        assert_eq!(snap.stats.ai, Some(3));
        let v = build(&snap, &Prefs { level: Level::Strict, ..Default::default() });
        assert_eq!(v.ai.len(), 1);
        let items = &v.ai[0].items;
        assert_eq!(items.len(), 2);
        assert!(items.iter().all(|i| !i.tick && i.name != "different.png"));
        assert!(items[1].ai.unwrap().turned);
    }
}

#[test]
fn changed_pictures_are_found_and_described() {
    let lab = Lab::new("ai-images");
    let picture = |seed: u64, w: usize, h: usize| -> Pixels { (scene(seed, w as u32, h as u32, 0.0), w, h) };
    let one = picture(1, 1600, 1200);
    save(&lab, "原图.jpg", &one);
    lab.age("原图.jpg", 30);
    save(&lab, "改/裁.jpg", &part(&one, 300, 200, 1040, 800));
    save(&lab, "改/翻转.jpg", &remap(&one, 1600, 1200, |x, y| (1599 - x, y)));
    save(&lab, "改/转.jpg", &remap(&one, 1200, 1600, |x, y| (y, 1199 - x)));
    // 蓝、绿、红换位，再调暗
    let toned: Vec<u8> = one.0.chunks_exact(3).flat_map(|c| [c[1], c[1] / 2 + c[0] / 4, c[2] / 2].map(|v| (v as f32 * 0.8) as u8)).collect();
    save(&lab, "改/调色.jpg", &(toned, 1600, 1200));
    // 局部放大得比原图还清楚
    let two = picture(2, 900, 700);
    save(&lab, "第二张.jpg", &two);
    let zoomed = picture(2, 2250, 1750);
    save(&lab, "改/放大.jpg", &part(&zoomed, 350, 250, 1500, 1200));
    // 普通的缩小版归“相似图片”，不在这里重复列
    save(&lab, "改/缩小.jpg", &picture(1, 800, 600));
    for seed in 3..23 {
        save(&lab, &format!("别的/{seed}.jpg"), &picture(seed, 800, 600));
    }
    // 同样的东西，摆的位置变了
    lab.write("别的/挪动过.jpg", &encode_picture(&GUID_ContainerFormatJpeg, 1000, 750, &scene(1, 1000, 750, 0.6)).unwrap());

    let cache = Cache::open(&PathBuf::from(lab.path("记录.db"))).unwrap();
    let mut snap = look(&lab, &cache);
    let v = view(&snap);
    let want = vec![vec!["原图.jpg", "翻转.jpg", "裁.jpg", "调色.jpg", "转.jpg"], vec!["放大.jpg", "第二张.jpg"]];
    let mut want: Vec<Vec<String>> = want.into_iter().map(|g| g.into_iter().map(String::from).collect()).collect();
    want.iter_mut().for_each(|g| g[1..].sort());
    want.sort();
    assert_eq!(names(&v), want);
    assert_eq!((snap.stats.ai, snap.stats.no_ai), (snap.stats.images, false));
    assert!(v.ai.iter().flat_map(|g| &g.items).all(|i| !i.tick), "一律不自动勾选");
    assert_eq!(v.images.len(), 1, "缩小版在相似图片里");

    let cut = facts(&v, "裁.jpg");
    assert!(!cut.mirrored && !cut.turned && cut.more.is_none() && (cut.part.unwrap() - 43.3).abs() < 3.0, "{cut:?}");
    assert_eq!(facts(&v, "翻转.jpg"), AiFacts { mirrored: true, turned: false, part: None, more: None });
    assert!(facts(&v, "转.jpg").turned && !facts(&v, "转.jpg").mirrored);
    assert_eq!(facts(&v, "调色.jpg"), AiFacts { mirrored: false, turned: false, part: None, more: None });
    // 留下的更大，但只是另一张的一块：要提醒
    let whole = facts(&v, "第二张.jpg");
    assert!(whole.part.is_none() && (whole.more.unwrap() - 45.7).abs() < 4.0, "{whole:?}");

    let ticks = Ticks { finished: snap.finished, ai: Some(vec![item(&v, "裁.jpg").key]), ..Default::default() };
    export::write(&PathBuf::from(lab.path("清单.xlsx")), &snap, &v, &ticks).unwrap();
    let back: Snapshot = serde_json::from_str(&serde_json::to_string(&snap).unwrap()).unwrap();
    assert_eq!(names(&view(&back)), names(&v));
    let strict = build(&snap, &Prefs { level: Level::Strict, ..Default::default() });
    assert!(names(&strict).concat().contains(&"翻转.jpg".to_string()));

    // 缓存中的独占文件也不能当成已核验。解锁后恢复原有匹配。
    let all: Vec<String> = names(&v).concat();
    let locks: Vec<_> = snap.files.iter().enumerate().filter(|(_, f)| all.contains(&f.name)).map(|(i, _)| fs::OpenOptions::new().read(true).share_mode(0).open(verbatim(&snap.file_path(i as u32))).unwrap()).collect();
    assert_eq!(locks.len(), all.len());
    let locked = look(&lab, &cache);
    assert!(view(&locked).ai.is_empty());
    assert_eq!(locked.skips.iter().filter(|s| s.reason == chachong_lib::winfs::Reason::InUse).count(), all.len());
    drop(locks);
    assert_eq!(names(&view(&look(&lab, &cache))), names(&v));

    // 真删：全勾上时一个不删；只勾裁过的，就只删它
    let group = v.ai.iter().find(|g| g.items[0].name == "原图.jpg").unwrap();
    let every: Vec<u32> = group.items.iter().map(|i| i.key).collect();
    assert_eq!(delete(&mut snap, &v, &every).files, 0);
    let key = item(&v, "裁.jpg").key;
    assert_eq!(delete(&mut snap, &v, &[key]).files, 1);
    assert!(!lab.exists("改/裁.jpg") && lab.exists("原图.jpg") && lab.exists("改/翻转.jpg"));
}

#[test]
fn strict_level_shows_ai_hits_that_only_pass_the_normal_picture_level() {
    use windows::Win32::Graphics::Imaging::GUID_ContainerFormatPng;
    let lab = Lab::new("ai-strict");
    let pixels = bytes(1234, 128 * 128);
    for (name, delta) in [("原图.png", 0), ("提亮.png", 58)] {
        let data: Vec<u8> = pixels.iter().flat_map(|c| [*c % 180 + delta; 3]).collect();
        lab.write(name, &encode_picture(&GUID_ContainerFormatPng, 128, 128, &data).unwrap());
    }
    let snap = look(&lab, &memory());
    assert!((83.0..93.0).contains(&snap.pairs[0].score));
    let normal = view(&snap);
    let strict = build(&snap, &Prefs { level: Level::Strict, ..Default::default() });
    assert_eq!((normal.images.len(), normal.ai.len()), (1, 0));
    assert_eq!((strict.images.len(), strict.ai.len()), (0, 1), "{:?}", snap.ai);
    assert!(strict.ai[0].items.iter().all(|i| !i.tick));
}

#[test]
fn changed_videos_are_found() {
    let lab = Lab::new("ai-videos");
    let make = |rel: &str, seed: u64, filter: &str| {
        let path = lab.path(rel);
        let mut child = Command::new(video::tool().expect("测试要用 ffmpeg"))
            .args(["-v", "error", "-y", "-f", "rawvideo", "-pix_fmt", "bgr24", "-s", "480x270", "-r", "2", "-i", "-", "-vf", filter])
            .args(["-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p", "-crf", "24", &path])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let mut pipe = child.stdin.take().unwrap();
        for i in 0..32u64 {
            std::io::Write::write_all(&mut pipe, &scene(seed * 100 + i / 4, 480, 270, (i % 4) as f32 / 8.0)).unwrap();
        }
        drop(pipe);
        assert!(child.wait().unwrap().success());
    };
    std::thread::scope(|s| {
        for (rel, seed, filter) in [
            ("原片.mp4", 1, "scale=960:-2"),
            ("翻转.mp4", 1, "hflip"),
            ("裁过.mp4", 1, "crop=336:188:96:26"),
            ("调色.mp4", 1, "hue=h=100:s=1.5,eq=brightness=-0.1"),
            ("别的一.mp4", 2, "null"),
            ("别的二.mp4", 3, "null"),
            ("别的三.mp4", 4, "null"),
        ] {
            let make = &make;
            s.spawn(move || make(rel, seed, filter));
        }
    });
    let snap = look(&lab, &memory());
    let v = view(&snap);
    let found: BTreeMap<String, Option<AiFacts>> = v.ai.iter().chain(&v.videos).flat_map(|g| &g.items).map(|i| (i.name.clone(), i.ai)).collect();
    assert_eq!(found.keys().cloned().collect::<Vec<_>>().len(), 4, "{found:?}");
    assert!(found.keys().all(|k| !k.starts_with("别的")), "{found:?}");
    assert!(facts(&v, "翻转.mp4").mirrored);
    assert!((facts(&v, "裁过.mp4").part.unwrap() - 49.0).abs() < 5.0, "{found:?}");
    assert!(v.ai.iter().flat_map(|g| &g.items).all(|i| !i.tick));
}
