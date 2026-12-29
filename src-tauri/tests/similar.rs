//! 相似图片和视频：找得对、默认勾得对、删的时候守规矩。图片和视频都是现造的。
mod common;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use chachong_lib::cache::Cache;
use chachong_lib::control::{Control, Progress};
use chachong_lib::export;
use chachong_lib::model::{Mode, Snapshot};
use chachong_lib::remove::{self, Action, Log, Outcome};
use chachong_lib::store::Ticks;
use chachong_lib::video;
use chachong_lib::view::{build, Group, Level, Prefs, View, Why};
use chachong_lib::winfs::{join, verbatim};
use common::*;
use windows::Win32::Graphics::Imaging::{GUID_ContainerFormatHeif, GUID_ContainerFormatPng};

/// 每组写成相对路径，留的在最前面，勾上的带 x
fn list(lab: &Lab, v: &View, groups: &[Group]) -> Vec<Vec<String>> {
    let mut out: Vec<Vec<String>> = groups
        .iter()
        .map(|g| {
            let mut l: Vec<String> = g.items.iter().map(|i| format!("{}{}", if i.tick { "x " } else { "" }, rel(lab, v, i.dir, &i.name))).collect();
            l[1..].sort();
            l
        })
        .collect();
    out.sort();
    out
}

fn rel(lab: &Lab, v: &View, dir: u32, name: &str) -> String {
    join(&v.dirs[dir as usize], name)[lab.root.len() + 1..].replace('\\', "/")
}

fn key(lab: &Lab, snap: &Snapshot, rel: &str) -> u32 {
    let path = lab.path(rel);
    (0..snap.files.len() as u32).find(|&i| snap.file_path(i) == path).unwrap_or_else(|| panic!("没有 {rel}"))
}

fn delete(snap: &mut Snapshot, groups: &[Group], keys: &[u32]) -> Outcome {
    let plan = remove::plan_similar(snap, groups, keys, Action::Delete);
    let out = remove::execute(snap, &plan, &Control::default(), &Progress::default(), &mut Log::open(&test_log_path(snap)));
    remove::apply(snap, &out);
    out
}

fn ticked(groups: &[Group]) -> Vec<u32> {
    groups.iter().flat_map(|g| &g.items).filter(|i| i.tick).map(|i| i.key).collect()
}

#[test]
fn local_changes_to_same_size_images_are_not_preselected() {
    let lab = Lab::new("small-mark");
    let mut pixels = scene(5, 480, 480, 0.0);
    lab.write("old.png", &encode_picture(&GUID_ContainerFormatPng, 480, 480, &pixels).unwrap());
    for y in 60..72 {
        for x in 300..312 {
            let pos = (y * 480 + x) * 3;
            pixels[pos..pos+3].copy_from_slice(&[0, 0, 255]);
        }
    }
    lab.write("marked.png", &encode_picture(&GUID_ContainerFormatPng, 480, 480, &pixels).unwrap());
    let snap = lab.scan(&["."]);
    assert!(snap.pixel_groups.is_empty());
    for level in [Level::Normal, Level::Strict, Level::Loose] {
        let v = build(&snap, &Prefs { level, ..Default::default() });
        assert_eq!(v.images.len(), 1);
        assert!(ticked(&v.images).is_empty());
        assert!(v.images[0].items[1].media_warning.as_deref().unwrap().contains("标记"));
    }
}

#[test]
fn floating_tiff_and_appended_motion_video_require_review() {
    let lab = Lab::new("float-range");
    // 32 位灰度浮点 TIFF，两处超白数值在无符号图中都变成纯白。
    let values = scene(2, 320, 240, 0.0);
    for (name, bright) in [("a.tif", 2.0f32), ("b.tif", 18.0f32)] {
        let mut data = b"II*\0\x08\0\0\0\x0a\0".to_vec();
        for (tag,kind,value) in [(256u16,4u16,320u32),(257,4,240),(258,3,32),(259,3,1),(262,3,1),
            (273,4,134),(277,3,1),(278,4,240),(279,4,320*240*4),(339,3,3)] {
            data.extend(tag.to_le_bytes());
            data.extend(kind.to_le_bytes());
            data.extend(1u32.to_le_bytes());
            data.extend(value.to_le_bytes());
        }
        data.extend(0u32.to_le_bytes());
        for (i, pixel) in values.chunks_exact(3).enumerate() {
            let val = if i < 320 { bright } else { pixel[1] as f32 / 255.0 };
            data.extend(val.to_le_bytes());
        }
        lab.write(name, &data);
    }
    let snap = lab.scan(&["."]);
    assert!(snap.pixel_groups.is_empty());
    let v = view(&snap);
    assert_eq!(v.images.len(), 1);
    assert!(ticked(&v.images).is_empty());
    assert!(v.images[0].items[1].media_warning.as_deref().unwrap().contains("浮点"));

    let lab = Lab::new("jpeg-tail");
    let original = jpg(3, 320, 240);
    lab.write("plain.jpg", &original);
    lab.write("motion.jpg", &[&original[..], b"MotionPhoto_Data\0\0\0\x10ftypisom\0\0\0\0"].concat());
    let v = view(&lab.scan(&["."]));
    assert_eq!(v.images.len(), 1);
    assert!(ticked(&v.images).is_empty());
    assert!(v.images[0].items[1].media_warning.as_deref().unwrap().contains("动态照片"));
}

#[test]
fn resized_local_marks_and_nonvisual_jpeg_data_are_not_preselected() {
    // 纯渐变可能没有足够的纹理进入候选。另用有纹理的底图，确保真正走到局部核对。
    for textured in [false, true] {
        let lab = Lab::new("resized-note");
        let base = if textured {
            let mut img=image::RgbImage::from_raw(660,480,scene(8,660,480,0.0)).unwrap();
            for y in 125..180 {
                for x in 125..180 { img.put_pixel(x,y,image::Rgb([25,90,160])); }
            }
            img
        } else {
            image::RgbImage::from_fn(660, 480, |x, y| image::Rgb([(x/3) as u8, (y/2) as u8, (x/6+y/5) as u8]))
        };
        base.save(lab.path("base.png")).unwrap();
        let mut marked = image::imageops::resize(&base, 440, 320, image::imageops::FilterType::Triangle);
        for x in 100..105 {
            for y in 100..105 { marked.put_pixel(x, y, image::Rgb([255, 0, 0])); }
        }
        marked.save(lab.path("signed.png")).unwrap();
        let v = view(&lab.scan(&["."]));
        assert!(ticked(&v.images).is_empty());
        if textured {
            assert_eq!(v.images.len(), 1);
            assert!(v.images[0].items[1].media_warning.as_deref().unwrap().contains("标记"));
        }
    }

    let lab = Lab::new("photo-metadata");
    let original = jpg(8, 640, 480);
    for (name, marker, data) in [
        ("a.jpg", 0xfe, "APPROVED"),
        ("b.jpg", 0xfe, "REJECTED - revised"),
        ("motion.jpg", 0xe1, "http://ns.adobe.com/xap/1.0/\0GCamera:MicroVideoOffset=\"120\""),
    ] {
        let mut bytes = vec![0xff, 0xd8, 0xff, marker];
        bytes.extend_from_slice(&((data.len()+2) as u16).to_be_bytes());
        bytes.extend_from_slice(data.as_bytes());
        bytes.extend_from_slice(&original[2..]);
        lab.write(name, &bytes);
    }
    let v = view(&lab.scan(&["."]));
    assert_eq!(v.images[0].items.len(), 3);
    assert!(ticked(&v.images).is_empty());
    assert!(v.images[0].items.iter().any(|i| i.media_warning.as_deref().is_some_and(|n| n.contains("动态照片"))));
}

#[test]
fn tiny_equal_luminance_marks_are_not_preselected_after_resizing() {
    let lab = Lab::new("resized-colour");
    let mut image = image::RgbImage::from_raw(1600, 1200, scene(8, 1600, 1200, 0.0)).unwrap();
    for y in 368..480 {
        for x in 600..800 { image.put_pixel(x, y, image::Rgb([232; 3])); }
    }
    for (path, size, rgb) in [("red.png", 3, [255, 0, 0]), ("green.png", 2, [0, 130, 0])] {
        let mut copy = image::imageops::resize(&image, 800 * size, 600 * size, image::imageops::FilterType::Triangle);
        for y in 200 * size..203 * size {
            for x in 320 * size..323 * size { copy.put_pixel(x, y, image::Rgb(rgb)); }
        }
        copy.save(lab.path(path)).unwrap();
    }
    let snap = lab.scan(&["."]);
    assert_ne!(snap.pairs[0].differing_frames, 0);
    assert!(ticked(&view(&snap).images).is_empty());
}

#[test]
fn low_contrast_strokes_survive_the_resized_image_check() {
    let lab = Lab::new("resized-glyph");
    let mut original = image::RgbImage::from_raw(1600, 1200, scene(8, 1600, 1200, 0.0)).unwrap();
    for y in 400..468 {
        for x in 600..798 { original.put_pixel(x, y, image::Rgb([128; 3])); }
    }
    for x in 626..650 {
        for y in 430..434 { original.put_pixel(x, y, image::Rgb([90; 3])); }
    }
    original.save(lab.path("minus.png")).unwrap();
    for x in 636..640 {
        for y in 420..444 { original.put_pixel(x, y, image::Rgb([90; 3])); }
    }
    image::imageops::resize(&original, 2400, 1800, image::imageops::FilterType::Triangle)
        .save(lab.path("plus.png")).unwrap();
    let cache = memory();
    for _ in 0..2 {
        let snap = lab.try_scan(Mode::Find, &["."], &cache).unwrap();
        assert!(snap.skips.is_empty());
        assert_ne!(snap.pairs[0].differing_frames, 0);
        let v = view(&snap);
        assert!(ticked(&v.images).is_empty());
        assert!(v.images[0].items[1].media_warning.as_deref().unwrap().contains("金额"));
    }
}

#[test]
fn all_single_frame_pixel_copies_survive_candidate_limits() {
    let lab = Lab::new("pixel-pool");
    let png = encode_picture(&GUID_ContainerFormatPng, 128, 128, &scene(8, 128, 128, 0.0)).unwrap();
    for n in 0..229 {
        let mut data = png.clone();
        data.extend(vec![0; n]);
        lab.write(&format!("photo-{n}.png"), &data);
    }
    let cache = memory();
    for _ in 0..2 {
        let mut snap = lab.try_scan(Mode::Find, &["."], &cache).unwrap();
        assert!(snap.skips.is_empty() && !snap.stats.limited);
        assert_eq!(snap.pixel_groups.len(), 1);
        assert_eq!(snap.pixel_groups[0].len(), 229);
        let v = view(&snap);
        assert!(v.groups.is_empty());
        assert_eq!(v.images.len(), 1);
        assert_eq!(v.images[0].items.len(), 229);
        assert_eq!(v.images[0].items[0].name, "photo-228.png");
        let keys = ticked(&v.images);
        assert_eq!(keys.len(), 228);
        let plan = remove::plan_similar(&snap, &v.images, &keys, Action::Delete);
        assert_eq!(plan.keys().len(), 228);
        assert!(remove::plan(&snap, &keys, Action::Delete).is_empty());
        let representative = snap.pixel_groups[0][0];
        snap.files.iter_mut().find(|f| f.content == representative).unwrap().gone = true;
        assert_eq!(view(&snap).images[0].items.len(), 228);
    }
}

#[test]
fn resized_and_converted_pictures_are_found_and_the_best_is_kept() {
    let lab = Lab::new("images");
    lab.write("相机/大.jpg", &jpg(1, 1600, 1200));
    lab.write("微信/小.jpg", &jpg(1, 640, 480));
    lab.write("微信/小 (1).jpg", &jpg(1, 640, 480));
    lab.write("转换/图.png", &encode_picture(&GUID_ContainerFormatPng, 800, 600, &scene(1, 800, 600, 0.0)).unwrap());
    let heic = encode_picture(&GUID_ContainerFormatHeif, 1200, 900, &scene(1, 1200, 900, 0.0)).ok();
    eprintln!("HEIC 参加测试：{}", heic.is_some());
    if let Some(heic) = &heic {
        lab.write("手机/IMG_1.HEIC", heic);
    }
    for seed in 2..12 {
        lab.write(&format!("别的/{seed}.jpg"), &jpg(seed, 800, 600));
    }
    // 比例不同、纯色、太小、打不开的都不凑进来
    lab.write("别的/拉长.jpg", &jpg(1, 1600, 700));
    lab.write("别的/纯色1.png", &encode_picture(&GUID_ContainerFormatPng, 300, 300, &[200; 270_000]).unwrap());
    lab.write("别的/纯色2.png", &encode_picture(&GUID_ContainerFormatPng, 400, 400, &[200; 480_000]).unwrap());
    lab.write("别的/图标.jpg", &jpg(1, 40, 30));
    lab.write("别的/坏的.jpg", &bytes(9, 5000));

    let snap = lab.scan(&["."]);
    let v = view(&snap);
    let mut want: Vec<String> = ["相机/大.jpg", "x 微信/小 (1).jpg", "x 微信/小.jpg", "x 转换/图.png"].map(String::from).to_vec();
    if heic.is_some() {
        want.push("x 手机/IMG_1.HEIC".into());
        want[1..].sort();
    }
    assert_eq!(list(&lab, &v, &v.images), vec![want]);
    let g = &v.images[0];
    assert_eq!(g.why, Why::BestQuality);
    assert!(g.items[0].keep && g.items[0].score.is_none() && g.items[1..].iter().all(|i| i.score.unwrap() > 93.0), "{g:?}");
    assert_eq!(g.items[0].media.as_ref().map(|m| (m.width, m.height)), Some((1600, 1200)));
    assert_eq!(g.saving, g.items[1..].iter().map(|i| i.size).sum::<u64>());
    // 相同文件那一栏不受影响：只有两张一模一样的小图
    assert_eq!(describe(&lab, &v), vec![vec!["x 微信/小 (1).jpg".to_string(), "微信/小.jpg".into()]]);
    assert!(v.videos.is_empty());
    assert_eq!((snap.stats.skipped, snap.skips[0].path.ends_with("坏的.jpg")), (1, true));

    // 优先文件夹决定推荐保留件，但不能据此自动舍弃更高分辨率的原图。
    let prefs = Prefs { priority: vec![lab.path("微信")], ..Default::default() };
    let v = build(&snap, &prefs);
    assert_eq!(v.images[0].why, Why::Priority);
    let items = &v.images[0].items;
    assert_eq!(items.iter().filter(|i| i.keep).map(|i| i.name.as_str()).collect::<Vec<_>>(), ["小.jpg"]);
    assert_eq!(items.iter().filter(|i| i.tick).map(|i| i.name.as_str()).collect::<Vec<_>>(), ["小 (1).jpg"]);
    for item in items.iter().filter(|i| i.media.as_ref().unwrap().width > 640) {
        assert!(!item.tick && item.media_warning.as_deref().unwrap().contains("分辨率较低"));
    }

    // 导出时三张表都在
    let keys = Ticks { finished: snap.finished, images: Some(ticked(&v.images)), ..Default::default() };
    export::write(&PathBuf::from(lab.path("清单.xlsx")), &snap, &v, &keys).unwrap();
    // 存盘再读回来，结果不变
    let text = serde_json::to_string(&snap).unwrap();
    let back: Snapshot = serde_json::from_str(&text).unwrap();
    assert_eq!(list(&lab, &view(&back), &view(&back).images).len(), 1);
    // 对比两个文件夹时不找相似的
    assert!(view(&lab.compare("相机", "微信")).images.is_empty());
}

#[test]
fn alike_is_not_passed_on() {
    let lab = Lab::new("chain");
    // 画质甲 > 乙 > 丙，都互相像，再把“甲像丙”这条去掉
    for (name, w) in [("甲", 1600), ("乙", 1200), ("丙", 800)] {
        lab.write(&format!("{name}.jpg"), &jpg(5, w, w * 3 / 4));
    }
    let mut snap = lab.scan(&["."]);
    assert_eq!(snap.pairs.len(), 3);
    let content = |name: &str, snap: &Snapshot| snap.files[key(&lab, snap, name) as usize].content;
    let (a, c) = (content("甲.jpg", &snap), content("丙.jpg", &snap));
    snap.pairs.retain(|p| (p.a.min(p.b), p.a.max(p.b)) != (a.min(c), a.max(c)));
    let v = view(&snap);
    assert_eq!(list(&lab, &v, &v.images), vec![vec!["甲.jpg".to_string(), "x 乙.jpg".into()]], "丙没和甲直接比中，不能跟着删");
    let related = &v.images[0].related;
    assert_eq!(related.len(), 1);
    assert_eq!(related[0].item.name, "丙.jpg");
    assert_eq!(related[0].via, key(&lab, &snap, "乙.jpg"));
    assert!(!related[0].item.tick);
    let p = remove::plan_similar(&snap, &v.images, &[related[0].item.key], Action::Delete);
    assert!(p.is_empty(), "只能查看的匹配不能加入删除方案");
    // 调严之后，分数不够的不算
    for p in &mut snap.pairs {
        p.score = 85.0;
    }
    assert!(build(&snap, &Prefs { level: Level::Strict, ..Default::default() }).images.is_empty());
    assert_eq!(build(&snap, &Prefs { level: Level::Loose, ..Default::default() }).images.len(), 1);
}

#[test]
fn program_and_hard_linked_pictures_are_not_ticked() {
    let lab = Lab::new("protect");
    lab.write("软件/a.dll", &bytes(1, 900));
    lab.write("软件/大.jpg", &jpg(3, 1600, 1200));
    lab.write("照片/中.jpg", &jpg(3, 1200, 900));
    lab.write("照片/小.jpg", &jpg(3, 800, 600));
    let v = view(&lab.scan(&["."]));
    // 软件里的虽然最大，也不拿它当“留下的那份”去删别的
    assert_eq!(list(&lab, &v, &v.images), vec![vec!["照片/中.jpg".to_string(), "x 照片/小.jpg".into(), "软件/大.jpg".into()]]);

    let lab = Lab::new("links");
    let one = lab.write("一.jpg", &jpg(4, 800, 600));
    fs::hard_link(verbatim(&one), verbatim(&lab.path("二.jpg"))).unwrap();
    let v = view(&lab.scan(&["."]));
    assert!(v.images.is_empty() && v.groups.is_empty(), "同一份数据的两个名字，不是两张图");
    lab.write("三.jpg", &jpg(4, 1600, 1200));
    let v = view(&lab.scan(&["."]));
    assert_eq!((v.images.len(), v.images[0].items.len(), ticked(&v.images).len()), (1, 2, 0));
}

#[test]
fn deleting_similar_pictures_needs_a_survivor() {
    let lab = Lab::new("delete");
    for (name, w) in [("大", 1600), ("中", 1200), ("小", 800)] {
        lab.write(&format!("{name}.jpg"), &jpg(6, w, w * 3 / 4));
    }
    lab.write("副本/小.jpg", &jpg(6, 800, 600));
    let mut snap = lab.scan(&["."]);
    let v = view(&snap);
    let all: Vec<u32> = v.images[0].items.iter().map(|i| i.key).collect();

    // 四份全勾：一个都不动
    let out = delete(&mut snap, &v.images, &all);
    assert_eq!((out.files, out.problems.len()), (0, 4));
    // 在“相同文件”里删，看着像不能当成证据
    let plan = remove::plan(&snap, &[key(&lab, &snap, "大.jpg"), key(&lab, &snap, "中.jpg")], Action::Delete);
    assert!(plan.is_empty());

    // 要留的被改过、要删的也被改过，都不删
    let good = fs::read(verbatim(&lab.path("大.jpg"))).unwrap();
    let mut bad = good.clone();
    *bad.last_mut().unwrap() ^= 1;
    lab.write("大.jpg", &bad);
    let others: Vec<u32> = all.iter().copied().filter(|&k| k != key(&lab, &snap, "大.jpg")).collect();
    let out = delete(&mut snap, &v.images, &others);
    assert_eq!((out.files, out.problems.len()), (0, 3), "{:?}", out.problems);
    let hold = fs::OpenOptions::new().read(true).share_mode(0).open(verbatim(&lab.path("大.jpg"))).unwrap();
    assert_eq!(delete(&mut snap, &v.images, &others).files, 0);
    drop(hold);
    lab.write("大.jpg", &good);
    let middle = fs::read(verbatim(&lab.path("中.jpg"))).unwrap();
    lab.write("中.jpg", &jpg(7, 1200, 900));
    let out = delete(&mut snap, &v.images, &others);
    assert_eq!((out.files, out.problems.len()), (2, 1), "{:?}", out.problems);
    assert!(lab.exists("大.jpg") && lab.exists("中.jpg") && !lab.exists("小.jpg") && !lab.exists("副本/小.jpg"));

    // 用户改主意只留小的一张，也可以
    lab.write("中.jpg", &middle);
    let v = view(&snap);
    let big = key(&lab, &snap, "大.jpg");
    assert_eq!(delete(&mut snap, &v.images, &[big]).files, 1);
    assert!(!lab.exists("大.jpg") && lab.exists("中.jpg") && view(&snap).images.is_empty());
}

#[test]
fn second_scan_reuses_what_was_seen() {
    let lab = Lab::new("again");
    for seed in 0..6 {
        lab.write(&format!("大/{seed}.jpg"), &jpg(seed, 1200, 900));
        lab.write(&format!("小/{seed}.jpg"), &jpg(seed, 600, 450));
    }
    let cache = Cache::open(&PathBuf::from(lab.path("记录.db"))).unwrap();
    let first = lab.try_scan(Mode::Find, &["大", "小"], &cache).unwrap();
    // 独占时不能仅凭缓存显示结果，解锁后仍应找到原来的图片。
    let locks: Vec<_> = (0..6)
        .flat_map(|s| [format!("大/{s}.jpg"), format!("小/{s}.jpg")])
        .map(|r| fs::OpenOptions::new().read(true).share_mode(0).open(verbatim(&lab.path(&r))).unwrap())
        .collect();
    let locked = lab.try_scan(Mode::Find, &["大", "小"], &cache).unwrap();
    assert_eq!(locked.skips.iter().filter(|s| s.reason == chachong_lib::winfs::Reason::InUse).count(), locks.len());
    assert!(view(&locked).images.is_empty());
    drop(locks);
    let second = lab.try_scan(Mode::Find, &["大", "小"], &cache).unwrap();
    assert_eq!(second.stats.skipped, 0, "{:?}", second.skips);
    let (a, b) = (view(&first), view(&second));
    assert_eq!((a.images.len(), list(&lab, &a, &a.images)), (6, list(&lab, &b, &b.images)));
    // 换了内容就要重新看
    lab.write("小/0.jpg", &jpg(77, 600, 450));
    assert_eq!(view(&lab.try_scan(Mode::Find, &["大", "小"], &cache).unwrap()).images.len(), 5);
}

/// 用 ffmpeg 造视频：画面从 `from` 秒开始，共 `seconds` 秒
fn film(lab: &Lab, rel: &str, seed: u64, (w, h): (u32, u32), from: f32, seconds: f32, codec: &[&str]) {
    const FPS: f32 = 10.0;
    let path = lab.path(rel);
    fs::create_dir_all(verbatim(&path[..path.rfind('\\').unwrap()])).unwrap();
    let mut child = Command::new(video::tool().expect("测试要用 ffmpeg"))
        .args(["-v", "error", "-y", "-f", "rawvideo", "-pix_fmt", "bgr24", "-s", &format!("{w}x{h}"), "-r", "10", "-i", "-"])
        .args(codec)
        .arg(&path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut pipe = child.stdin.take().unwrap();
    for i in 0..(seconds * FPS) as u32 {
        let t = from + i as f32 / FPS;
        // 每三秒换一个场景
        pipe.write_all(&scene(seed * 100 + (t / 3.0) as u64, w, h, t % 3.0 / 3.0)).unwrap();
    }
    drop(pipe);
    assert!(child.wait().unwrap().success());
}

#[test]
fn recompressed_videos_are_found_and_deleted_safely() {
    let lab = Lab::new("videos");
    let h264: &[&str] = &["-c:v", "libx264", "-pix_fmt", "yuv420p", "-crf", "18"];
    let small: &[&str] = &["-c:v", "libx264", "-pix_fmt", "yuv420p", "-crf", "34", "-g", "15"];
    std::thread::scope(|s| {
        let lab = &lab;
        s.spawn(|| film(lab, "原片/旅行.mp4", 1, (640, 360), 0.0, 24.0, h264));
        s.spawn(|| film(lab, "压缩/旅行.mp4", 1, (320, 180), 0.0, 24.0, small));
        s.spawn(|| film(lab, "压缩/旅行.mkv", 1, (480, 270), 0.0, 24.0, &["-c:v", "libx265", "-x265-params", "log-level=error", "-crf", "30"]));
        s.spawn(|| film(lab, "剪过/少一秒.mp4", 1, (320, 180), 0.0, 23.0, small));
        s.spawn(|| film(lab, "别的/同样长.mp4", 2, (640, 360), 0.0, 24.0, h264));
        s.spawn(|| film(lab, "别的/只有前半.mp4", 1, (320, 180), 0.0, 12.0, small));
        s.spawn(|| film(lab, "别的/太短.mp4", 3, (320, 180), 0.0, 1.0, small));
    });
    lab.write("别的/坏的.mp4", &bytes(5, 300_000));
    lab.write("别的/代码.ts", "export const a = 1;\n".repeat(20_000).as_bytes());

    let mut snap = lab.scan(&["."]);
    let v = view(&snap);
    assert_eq!(
        list(&lab, &v, &v.videos),
        vec![vec!["原片/旅行.mp4".to_string(), "x 压缩/旅行.mkv".into(), "x 压缩/旅行.mp4".into(), "剪过/少一秒.mp4".into()]],
        "{:?}",
        snap.pairs
    );
    let media = v.videos[0].items[0].media.clone().unwrap();
    assert_eq!((media.width, media.height, media.codec.as_str(), media.seconds.round()), (640, 360, "h264", 24.0));
    assert_eq!(snap.skips.iter().map(|s| s.path.rsplit('\\').next().unwrap()).collect::<Vec<_>>(), ["坏的.mp4"]);
    // 预览的画面和造的时候一样
    let shown = video::preview(&lab.path("原片/旅行.mp4"), &media, 10.0, 64, &Control::default()).unwrap();
    let real = scene(103, 64, 36, 1.0 / 3.0);
    let off: u32 = shown.pixels.chunks_exact(4).zip(real.chunks_exact(3)).map(|(a, b)| a[0].abs_diff(b[2]) as u32 + a[1].abs_diff(b[1]) as u32).sum();
    assert!((shown.width, shown.height) == (64, 36) && off / (64 * 36 * 2) < 12, "差 {}", off / (64 * 36 * 2));

    // 中间被改了一段、大小没变：不能删
    let path = lab.path("压缩/旅行.mp4");
    let mut data = fs::read(verbatim(&path)).unwrap();
    let middle = data.len() / 2;
    data[middle] ^= 0xFF;
    lab.write("压缩/旅行.mp4", &data);
    let cut = v.videos[0].items.iter().find(|i| i.name == "少一秒.mp4").unwrap();
    assert!(!cut.tick && cut.media_warning.as_deref().unwrap().contains("尾段"));
    let mut manual = ticked(&v.videos);
    manual.push(cut.key); // 用户核实尾段后手动勾选
    let out = delete(&mut snap, &v.videos, &manual);
    assert_eq!((out.files, out.problems.len()), (2, 1), "{:?}", out.problems);
    assert!(lab.exists("原片/旅行.mp4") && lab.exists("压缩/旅行.mp4") && !lab.exists("压缩/旅行.mkv") && !lab.exists("剪过/少一秒.mp4"));
}

#[test]
fn a_single_equal_luminance_colour_change_has_a_frame_warning() {
    let lab = Lab::new("resized-colour-frame");
    for (width, rgb) in [(960, "0xff0000"), (640, "0x008200")] {
        let filter = format!("drawbox=x=168:y=124:w=160:h=160:color=white:t=fill,drawbox=x=192:y=144:w=8:h=8:color={rgb}:t=fill:enable='eq(n,10)',scale={width}:-1:flags=neighbor");
        assert!(Command::new(video::tool().unwrap()).args([
            "-nostdin", "-v", "error", "-filter_threads", "1", "-f", "lavfi", "-i", "testsrc2=size=640x480:rate=5:duration=4",
            "-vf", &filter, "-threads", "1", "-c:v", "ffv1", &lab.path(&format!("{width}.mkv")),
        ]).status().unwrap().success());
    }
    let snap = lab.scan(&["."]);
    assert_eq!(snap.pairs[0].differing_frames, 1 << 4);
    assert!(ticked(&view(&snap).videos).is_empty());
}

#[test]
fn resized_video_checks_strokes_between_sample_points() {
    let lab = Lab::new("resized-sign");
    for (n, width) in [960, 640].into_iter().enumerate() {
        let mut filter = String::from("drawbox=x=185:y=144:w=96:h=80:color=black:t=fill,drawbox=x=220:y=182:w=24:h=3:color=white:t=fill");
        if n == 0 {
            filter.push_str(",drawbox=x=230:y=172:w=3:h=23:color=white:t=fill:enable='eq(n,10)'");
        }
        filter.push_str(&format!(",scale={width}:-1"));
        assert!(Command::new(video::tool().unwrap()).args([
            "-nostdin", "-v", "error", "-f", "lavfi", "-i", "testsrc2=size=640x480:rate=5:duration=4",
            "-vf", &filter, "-threads", "1", "-c:v", "ffv1", &lab.path(&format!("{n}.mkv")),
        ]).status().unwrap().success());
    }
    let snap = lab.scan(&["."]);
    assert!(snap.skips.is_empty());
    let v = view(&snap);
    assert_eq!(v.videos.len(), 1);
    assert!(ticked(&v.videos).is_empty());
    assert_ne!(snap.pairs[0].differing_frames & (1 << 4), 0);
    assert!(v.videos[0].items[1].media_warning.as_deref().unwrap().contains("金额"));
}

#[test]
fn unmatched_tails_scene_changes_and_extra_video_streams_require_review() {
    for case in ["tail", "middle", "tracks", "between", "alpha", "attachment", "small-sign", "timing", "black"] {
        let lab = Lab::new(case);
        for n in 0..2 {
            let seconds = match (case, n) { ("tail", 0) => "1", ("tail", 1) => "2.5", _ => "8" };
            let mut ff = Command::new(video::tool().unwrap());
            ff.args(["-nostdin", "-v", "error", "-f", "lavfi", "-i",
                &format!("testsrc2=size=160x120:rate=8:duration={seconds}")]);
            match (case, n) {
                ("tail", 1) => { ff.args(["-vf", "drawbox=color=red:t=fill:enable='gte(t,1)'"]); }
                ("middle", 1) => { ff.args(["-vf", "negate=enable='between(t,3,4.99)'"]); }
                ("between", 1) => { ff.args(["-vf", "negate=enable='between(t,3.6,4.4)'"]); }
                ("small-sign", 1) => { ff.args(["-vf","drawbox=x=80:y=40:w=1:h=5:color=white:t=fill"]); }
                ("timing", 1) => { ff.args(["-vf","settb=1/1000,setpts='if(eq(N,25),PTS+50,PTS)'",
                    "-fps_mode","passthrough","-enc_time_base","1/1000"]); }
                ("black", _) => { ff.args(["-vf", r"drawbox=color=black:t=fill:enable=eq(mod(n\,8)\,4)",
                    "-metadata", &format!("title=Demo{n}")]); }
                ("alpha", _) => { ff.args(["-vf", if n == 0 { "format=yuva420p" } else { "format=yuva420p,lut=a=80" }]); }
                ("attachment", _) => {
                    let note = lab.write(&format!("{n}.txt"), if n == 0 { b"APPROVAL" } else { b"REJECTION" });
                    ff.args(["-attach", &note, "-metadata:s:t", "mimetype=text/plain"]);
                }
                ("tracks", _) => {
                    let color = if n == 0 { "blue" } else { "red" };
                    ff.args(["-f", "lavfi", "-i", &format!("color=c={color}:size=160x120:rate=8:duration={seconds}"),
                        "-map", "0:v", "-map", "1:v"]);
                }
                _ => {}
            }
            assert!(ff.args(["-c:v", "ffv1", "-threads", "1", &lab.path(&format!("{n}.mkv"))]).status().unwrap().success());
        }
        let cache = memory();
        for _ in 0..2 {
            let snap = lab.try_scan(Mode::Find, &["."], &cache).unwrap();
            for level in [Level::Normal, Level::Strict] {
                let v = build(&snap, &Prefs { level, ..Default::default() });
                assert!(snap.skips.is_empty());
                assert_eq!(v.videos.len(), 1, "{case}");
                if case == "black" { continue; }
                let warning = v.videos[0].items[1].media_warning.as_deref().unwrap();
                assert!(warning.contains(match case {
                    "tail" => "尾段", "middle" | "between" | "small-sign" => "画面差异", "alpha" => "透明通道",
                    "timing" => "显示时刻",
                    "attachment" => "附件", _ => "多条视频轨"
                }), "{case}: {warning}");
                assert!(ticked(&v.videos).is_empty(), "{case}");
            }
        }
    }
}

#[test]
fn track_differences_require_review_and_video_hash_covers_unsampled_bytes() {
    let lab = Lab::new("tracks");
    let first = lab.write("first.srt", b"1\n00:00:00,000 --> 00:00:01,000\nhello\n");
    let second = lab.write("second.srt", b"1\n00:00:00,000 --> 00:00:01,000\nother\n");
    fs::create_dir(verbatim(&lab.path("原件"))).unwrap();
    for (name, tone, lang, sub, extra) in [
        ("原件/原片", 330, "eng", &first, false),
        ("同轨", 330, "eng", &first, false),
        ("改标题", 330, "eng", &first, false),
        ("配音", 880, "eng", &first, false),
        ("语言", 330, "fra", &first, false),
        ("字幕", 330, "eng", &second, false),
        ("双音轨", 330, "eng", &first, true),
    ] {
        let mut ff = Command::new(video::tool().unwrap());
        ff.args(["-v", "error", "-f", "lavfi", "-i", "testsrc2=size=320x240:rate=12:duration=4",
            "-f", "lavfi", "-i", &format!("sine=frequency={tone}:duration=4"), "-i", sub,
            "-map", "0:v", "-map", "1:a"]);
        if extra {
            ff.args(["-map", "1:a"]);
        }
        let ok = ff.args(["-map", "2:s", "-c:v", "libx264", "-preset", "ultrafast", "-crf", "15",
            "-c:a", "aac", "-c:s", "srt", "-metadata:s:a:0", &format!("language={lang}"), "-metadata:s:s:0",
            "language=chi", "-metadata", if name == "改标题" { "title=新版" } else { "title=原版" },
            &lab.path(&format!("{name}.mkv"))]).status().unwrap();
        assert!(ok.success());
    }
    let mut snap = lab.scan(&["."]);
    let v = build(&snap, &Prefs { priority: vec![lab.path("原件")], ..Default::default() });
    assert_eq!(v.videos.len(), 1, "{:?}", snap.skips);
    let items = &v.videos[0].items;
    assert_eq!(items.len(), 7);
    let item = |name: &str| items.iter().find(|i| i.name == name).unwrap();
    assert!(item("同轨.mkv").tick, "{items:?}");
    assert_eq!(ticked(&v.videos).len(), 1);
    for (name, expected) in [("改标题.mkv", "标题"), ("配音.mkv", "音轨内容"), ("语言.mkv", "音轨语言"), ("字幕.mkv", "字幕内容"), ("双音轨.mkv", "音轨数量")] {
        assert!(item(name).media_warning.as_deref().unwrap().contains(expected), "{:?}", item(name));
    }

    // 保留大小和修改时间，改动原本三段抽样都覆盖不到的位置。
    let path = verbatim(&lab.path("同轨.mkv"));
    let stamp = fs::metadata(&path).unwrap().modified().unwrap();
    let mut bytes = fs::read(&path).unwrap();
    assert!(bytes.len() > 128 * 1024);
    bytes[32 * 1024] ^= 1;
    fs::write(&path, bytes).unwrap();
    fs::OpenOptions::new().write(true).open(&path).unwrap().set_modified(stamp).unwrap();
    let out = delete(&mut snap, &v.videos, &ticked(&v.videos));
    assert_eq!((out.files, out.problems.len()), (0, 1));
    assert!(lab.exists("同轨.mkv"));
}

/// 随机造、随机勾、真的删：每组至少剩一份，没勾的一个都不能少
#[test]
fn random_similar_deletes_never_empty_a_group() {
    let mut deleted = 0;
    let mut stopped = 0;
    for round in 0..12u64 {
        let lab = Lab::new("random");
        let dice = bytes(1000 + round, 400);
        let sizes = [(320, 240), (480, 360), (640, 480), (800, 600)];
        for (i, d) in dice[..64].chunks_exact(4).enumerate() {
            let (w, h) = sizes[d[1] as usize % 4];
            lab.write(&format!("{}/{i}.jpg", ["甲", "乙", "丙/深"][d[2] as usize % 3]), &jpg(round * 10 + d[0] as u64 % 5, w, h));
        }
        let mut snap = lab.scan(&["."]);
        let v = view(&snap);
        let mut chosen = HashSet::new();
        for (n, item) in v.images.iter().flat_map(|g| &g.items).enumerate() {
            if if round % 2 == 0 { item.tick } else { dice[64 + n] < 170 } {
                chosen.insert(item.key);
            }
        }
        let paths: HashMap<u32, String> = (0..snap.files.len() as u32).map(|k| (k, snap.file_path(k))).collect();
        let keys: Vec<u32> = chosen.iter().copied().collect();
        let out = delete(&mut snap, &v.images, &keys);
        for g in &v.images {
            let left = g.items.iter().filter(|i| Path::new(&verbatim(&paths[&i.key])).exists()).count();
            assert!(left >= 1, "第 {round} 轮：一组全没了");
            let full = g.items.iter().all(|i| chosen.contains(&i.key));
            assert_eq!(left, if full { g.items.len() } else { g.items.iter().filter(|i| !chosen.contains(&i.key)).count() });
        }
        assert!(paths.iter().all(|(k, p)| chosen.contains(k) || Path::new(&verbatim(p)).exists()), "第 {round} 轮：没勾的被删了");
        if round % 2 == 0 {
            assert!(out.problems.is_empty() && view(&snap).images.is_empty(), "第 {round} 轮：{:?}", out.problems);
        }
        deleted += out.files;
        stopped += out.problems.len();
    }
    assert!(deleted > 60 && stopped > 0, "删了 {deleted}，挡下 {stopped}");
}
