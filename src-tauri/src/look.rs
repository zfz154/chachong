//! 扫描的后半段：看图片和视频的画面，找出内容不同但看着像的。文档在 `texts.rs`。
//! 每份内容只看一次，看过的记在缓存里；同一份文件的几个副本算同一份内容。

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::Read;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::Mutex;

use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::cache::Cache;
use crate::control::{Cancelled, Control, Phase, Progress};
use crate::model::*;
use crate::scan::{hash_whole, run_tasks, Candidate, ReadFail, SAME_TIME};
use crate::similar::{self, Detail, Mark, Subject};
use crate::video::{self, VideoFail};
use crate::winfs::{self, handle_info, Identity, Reason, Volume};
use crate::{picture, winfs::HandleInfo};

/// 相机原片（RAW）和它的 JPG 是故意成对存的，不比；图标、矢量图也不比
const IMAGES: &str = "jpg jpeg jfif mpo png apng gif bmp webp heic heif avif tif tiff";
const SONGS: &str = "mp3 flac wav aac m4a ogg oga ape wma opus dsf dff aiff aif wv tta tak mka";
const SETUPS: &str = "exe msi msix msixbundle appx appxbundle apk xapk";
const VIDEOS: &str = "mp4 mkv avi mov wmv flv ts m2ts mts webm m4v mpg mpeg rmvb rm 3gp vob f4v";
/// 比这还小的是图标、表情之类
const TINY: u32 = 48;
/// 每段视频均匀取这么多个时刻
pub(crate) const MOMENTS: usize = 8;
/// 同时最多跑几个 ffmpeg
pub(crate) const VIDEO_THREADS: usize = 6;
/// 看过的画面留在内存里，细比时不用再读；最多占这么多
const ROOM: usize = 400 * 1024 * 1024;
/// 两段视频的时长差在这以内，各自取的时刻就对得上
const IN_STEP: f32 = 0.2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Image,
    Video,
    Document,
    Song,
    Setup,
}

pub fn kind_of(name: &str) -> Option<Kind> {
    let extension = name.rsplit_once('.')?.1.to_ascii_lowercase();
    let has = |list: &str| list.split(' ').any(|e| e == extension);
    if has(IMAGES) {
        Some(Kind::Image)
    } else if has(SONGS) {
        Some(Kind::Song)
    } else if has(SETUPS) {
        Some(Kind::Setup)
    } else {
        has(VIDEOS).then_some(Kind::Video).or_else(|| crate::words::format_of(name).map(|_| Kind::Document))
    }
}

/// 看一份内容得到的全部信息，会存进缓存
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Look {
    pub hash: Hash,
    pub pixel_hash: Option<Hash>,
    pub sampled: bool,
    pub links: u32,
    pub identity: Option<(u64, u128)>,
    pub media: Media,
    marks: Vec<Mark>,
}

/// 看过的一份内容，各种文件都用它往下传
#[derive(Default)]
pub(crate) struct Seen {
    pub hash: Hash,
    pub pixel_hash: Option<Hash>,
    pub sampled: bool,
    pub links: u32,
    pub identity: Option<(u64, u128)>,
    pub media: Option<Media>,
    pub chars: Option<u32>,
    pub song: Option<Song>,
    pub setup: Option<Setup>,
    pub marks: Vec<Mark>,
}

impl Seen {
    pub fn identity(&self) -> Option<Identity> {
        self.identity.map(|(volume, id)| Identity { volume, id })
    }
}

impl Look {
    fn subject(&self) -> Subject {
        Subject {
            marks: self.marks.clone(),
            aspect: self.media.width as f32 / self.media.height as f32,
            seconds: self.media.seconds,
            frames: self.media.frames,
        }
    }
}

enum Fail {
    Cancelled,
    /// 不是图片或视频，或者小得没有比较的意义
    Ignore,
    Reason(Reason),
}

impl From<ReadFail> for Fail {
    fn from(e: ReadFail) -> Self {
        match e {
            ReadFail::Cancelled => Fail::Cancelled,
            ReadFail::Reason(reason) => Fail::Reason(reason),
        }
    }
}
impl From<std::io::Error> for Fail {
    fn from(e: std::io::Error) -> Self {
        Fail::Reason(Reason::of(&e))
    }
}
impl From<VideoFail> for Fail {
    fn from(e: VideoFail) -> Self {
        match e {
            VideoFail::Cancelled => Fail::Cancelled,
            _ => Fail::Reason(Reason::NoFrames),
        }
    }
}

fn unchanged(before: &HandleInfo, after: &HandleInfo) -> Result<(), Fail> {
    if after.size != before.size || after.mtime != before.mtime {
        return Err(Fail::Reason(Reason::Changed));
    }
    Ok(())
}

fn look_at_image(c: &Candidate) -> Result<(Look, Vec<Detail>, HandleInfo), Fail> {
    let mut file = winfs::open_for_scan(&c.path)?;
    let info = handle_info(&file)?;
    if info.size != c.size {
        return Err(Fail::Reason(Reason::Changed));
    }
    if c.size > picture::LARGEST {
        return Err(Fail::Reason(Reason::NoPicture));
    }
    let mut bytes = Vec::with_capacity(c.size as usize);
    file.read_to_end(&mut bytes)?;
    unchanged(&info, &handle_info(&file)?)?;
    drop(file);
    let picture::ScanImage { pixels, full: (width, height), frames, pixel_hash, float_pixels, alpha, cover, frame_ms, loops, color_profile, flat_graphic, motion, annotation, resolution, unverified_frames } =
        picture::inspect(&bytes, similar::SIDE as u32).ok_or(Fail::Reason(Reason::NoPicture))?;
    if width.min(height) < TINY {
        return Err(Fail::Ignore);
    }
    let detail = Detail::image(pixels);
    let look = Look {
        hash: *blake3::hash(&bytes).as_bytes(),
        pixel_hash,
        sampled: false,
        links: info.links,
        identity: info.identity.map(|i| (i.volume, i.id)),
        media: Media { width, height, frames, float_pixels, alpha, cover, frame_ms, loops, color_profile, flat_graphic, motion, annotation, resolution, unverified_frames, ..Default::default() },
        marks: vec![detail.mark()],
    };
    Ok((look, vec![detail], info))
}

/// 按总时长 `seconds` 均匀取几个时刻的画面
fn moments(path: &str, seconds: f32, ctl: &Control) -> Result<Vec<Detail>, VideoFail> {
    let side = similar::SIDE as u32;
    let mut details = (0..MOMENTS)
        .map(|i| {
            ctl.checkpoint().map_err(|_| VideoFail::Cancelled)?;
            let at = seconds as f64 * (i as f64 + 0.5) / MOMENTS as f64;
            Ok(Detail::new(&video::frame(path, at, side, side, ctl)?))
        })
        .collect::<Result<Vec<_>, VideoFail>>()?;
    // 固定采样恰好落在黑场时，在对应区间另选位置，让初筛仍有机会找回候选。
    if details.iter().filter(|d| !d.mark().plain()).count() < 3 {
        for (i, d) in details.iter_mut().enumerate() {
            if !d.mark().plain() { continue; }
            ctl.checkpoint().map_err(|_| VideoFail::Cancelled)?;
            let at = seconds as f64 * (i as f64 + 0.25) / MOMENTS as f64;
            *d = Detail::new(&video::frame(path, at, side, side, ctl)?);
        }
    }
    Ok(details)
}

fn look_at_video(c: &Candidate, ctl: &Control) -> Result<(Look, Vec<Detail>, HandleInfo), Fail> {
    let mut file = winfs::open_for_scan(&c.path)?;
    let info = handle_info(&file)?;
    if info.size != c.size {
        return Err(Fail::Reason(Reason::Changed));
    }
    if c.path.to_ascii_lowercase().ends_with(".ts") {
        // 仅 .ts 可能是 TypeScript。还要兼顾扩展名不符的 MP4 和 Matroska。
        let mut start = [0u8; 12];
        if file.read(&mut start)? < 5 || (start[0] != 0x47 && start[4] != 0x47
            && !start.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) && &start[4..8] != b"ftyp") {
            return Err(Fail::Ignore);
        }
        file = winfs::open_for_scan(&c.path)?;
    }
    let hash = hash_whole(&mut file, c.size, ctl, &|_| ())?;
    let media = video::probe(&c.path, c.size, ctl)?;
    let details = moments(&c.path, media.seconds, ctl)?;
    unchanged(&info, &handle_info(&file)?)?;
    let look = Look {
        hash,
        pixel_hash: None,
        sampled: false,
        links: info.links,
        identity: info.identity.map(|i| (i.volume, i.id)),
        media,
        marks: details.iter().map(Detail::mark).collect(),
    };
    Ok((look, details, info))
}

#[derive(Default)]
pub(crate) struct Found {
    pub limited: bool,
    /// 和传进来的一一对应；没看成的是空的
    pub seen: Vec<Option<Seen>>,
    /// 看着像的，编号是传进来的位置
    pub pairs: Vec<Pair>,
    /// 正文一致的文档或所有像素完全相同的单帧图片，按内容归组
    pub normalized: Vec<Vec<u32>>,
    pub skips: Vec<Skip>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// 一份内容在某个总时长下取的画面；图片的时长是 0
type Key = (u32, u32);

fn key(id: u32, seconds: f32) -> Key {
    (id, (seconds * 1000.0) as u32)
}

/// 首页只挑候选，所有页必须在同一个方向下达标。某一页解不开就不保存这次评分。
pub(crate) fn check_pages(
    paths: [&str; 2], frames: u32, covers: [bool; 2], rotated: bool, ctl: &Control, skips: &Mutex<Vec<Skip>>,
) -> Result<Option<(f32, u8)>, Cancelled> {
    let unreadable = |path: &str| {
        let mut list = lock(skips);
        if !list.iter().any(|s| s.path == path) {
            list.push(Skip { path: path.to_string(), reason: Reason::NoPicture, dir: false });
        }
        Ok(None)
    };
    let side = similar::SIDE as u32;
    let Some(mut left) = picture::Pages::open(paths[0], frames, covers[0], side) else { return unreadable(paths[0]) };
    let Some(mut right) = picture::Pages::open(paths[1], frames, covers[1], side) else { return unreadable(paths[1]) };
    let ways = if rotated { 1u8..8 } else { 0..1 };
    let mut scores = [100f32; 8];
    for i in 0..frames {
        ctl.checkpoint()?;
        let Some((a, (w, h))) = left.square(i, side) else { return unreadable(paths[0]) };
        let Some((b, (x, y))) = right.square(i, side) else { return unreadable(paths[1]) };
        for way in ways.clone() {
            let score = &mut scores[way as usize];
            if *score < similar::LOWEST { continue; }
            let (w, h) = if way % 2 == 0 { (w, h) } else { (h, w) };
            if ((w as f32 / h as f32).ln() - (x as f32 / y as f32).ln()).abs() > 0.05 {
                *score = 0.0;
                continue;
            }
            let turned;
            let page = if way == 0 { &a } else { turned = crate::fit::turn_page(&a, way); &turned };
            if *page != b {
                *score = score.min(similar::compare(&Detail::new(page), &Detail::new(&b))).min(99.0);
            }
        }
        if ways.clone().all(|way| scores[way as usize] < similar::LOWEST) { break; }
    }
    Ok(ways.map(|way| (scores[way as usize], way)).max_by(|a, b| a.0.total_cmp(&b.0)))
}

fn resized_image_change(paths: [&str; 2], a: &Media, b: &Media) -> Option<bool> {
    let w = a.width.min(b.width);
    let h = a.height.min(b.height);
    let edge = w.max(h);
    if edge > 4096 { return None; }
    let read = |path: &str| {
        let image = picture::load(path, edge).ok()?;
        if (image.width, image.height) != (w, h) { return None; }
        let mut planes = [(); 3].map(|_| Vec::with_capacity((w * h) as usize));
        for p in image.pixels.chunks_exact(4) {
            let y = (299 * p[0] as i32 + 587 * p[1] as i32 + 114 * p[2] as i32 + 500) / 1000;
            planes[0].push(y as u8);
            planes[1].push((128 + (p[0] as i32 - y) / 2) as u8);
            planes[2].push((128 + (p[2] as i32 - y) / 2) as u8);
        }
        Some(planes)
    };
    let (left, right) = (read(paths[0])?, read(paths[1])?);
    // 单个显著孤点也可能是图纸上的标记。两边都用对方邻域排除缩放产生的边缘位移。
    let isolated = (2..(h as usize).saturating_sub(2)).any(|y| (2..(w as usize).saturating_sub(2)).any(|x| {
        let stride = w as usize;
        let i = y * stride + x;
        left[0][i].abs_diff(right[0][i]) >= 48
            && [(&left[0], &right[0]), (&right[0], &left[0])].into_iter().any(|(a, b)| {
                (-2..=2).all(|dy| (-2..=2).all(|dx| {
                    let j = (i as isize + dy * stride as isize + dx) as usize;
                    b[i].abs_diff(b[j]) <= 20 && a[i].abs_diff(b[j]) >= 48
                        && (j == i || a[j].abs_diff(b[j]) <= 16)
                }))
            })
    }));
    Some(isolated || (0..3).any(|i| similar::resized_change(&left[i], &right[i], w as usize, h as usize, 8, i != 0)))
}

pub(crate) fn look(kind: Kind, list: &[Candidate], volumes: &[Volume], cache: &Cache, ctl: &Control, prog: &Progress) -> Result<Found, Cancelled> {
    let most = if kind == Kind::Video { VIDEO_THREADS } else { usize::MAX };
    let known = cache.looks(list.iter().map(|c| (c.path.as_str(), c.size, c.cache_stamp)), || ctl.is_cancelled());
    ctl.checkpoint()?;
    let todo: Vec<usize> = (0..list.len()).filter(|&i| known[i].is_none()).collect();
    prog.start(if kind == Kind::Image { Phase::Images } else { Phase::Videos }, todo.len() as u64, 0);

    let fresh: Mutex<Vec<(usize, Look)>> = Mutex::default();
    let skips: Mutex<Vec<Skip>> = Mutex::default();
    let details: Mutex<HashMap<Key, Vec<Detail>>> = Mutex::default();
    let used = AtomicUsize::new(0);
    run_tasks(todo, list, volumes, most, ctl, &|i| {
        let c = &list[i];
        prog.set_current(&c.path);
        let seen = if kind == Kind::Image { look_at_image(c) } else { look_at_video(c, ctl) };
        match seen {
            Ok((look, detail, info)) => {
                if info.mtime.abs_diff(c.mtime) < SAME_TIME {
                    cache.save_look(&c.path, c.size, c.cache_stamp, &look);
                }
                if used.fetch_add(detail.len() * Detail::BYTES, Relaxed) < ROOM {
                    lock(&details).insert(key(i as u32, look.media.seconds), detail);
                }
                lock(&fresh).push((i, look));
            }
            Err(Fail::Cancelled) => return Err(Cancelled),
            Err(Fail::Ignore) => {}
            Err(Fail::Reason(reason)) => lock(&skips).push(Skip { path: c.path.clone(), reason, dir: false }),
        }
        prog.done.fetch_add(1, Relaxed);
        Ok(())
    })?;
    let mut looks = known;
    for (i, look) in fresh.into_inner().unwrap_or_else(|e| e.into_inner()) {
        looks[i] = Some(look);
    }
    cache.touch_looks(list.iter().map(|c| c.path.as_str()));

    // 先用指纹挑，再看以前细比过没有
    // 全分辨率 RGBA 相同的一组只比较一次，不占用其他候选名额。
    let mut pixels: HashMap<Hash, Vec<u32>> = HashMap::new();
    let mut ids = Vec::new();
    for (at, look) in looks.iter().enumerate() {
        let Some(look) = look else { continue };
        if let Some(hash) = look.pixel_hash {
            let group = pixels.entry(hash).or_default();
            group.push(at as u32);
            if group.len() > 1 { continue; }
        }
        ids.push(at as u32);
    }
    let mut normalized: Vec<_> = pixels.into_values().filter(|group| group.len() > 1).collect();
    normalized.sort_unstable_by_key(|g| g[0]);
    let of = |id: u32| looks[id as usize].as_ref().unwrap();
    let subjects: Vec<Subject> = ids.iter().map(|&i| of(i).subject()).collect();
    prog.start(Phase::Matching, 0, 0);
    let (candidates, limited) = similar::candidates_with_limit(&subjects, ctl)?;
    let near: Vec<(u32, u32)> = candidates
        .into_iter()
        .map(|(a, b)| (ids[a as usize], ids[b as usize]))
        // 完整内容一样，归“相同文件”管
        .filter(|&(a, b)| of(a).hash != of(b).hash)
        .collect();
    let old = cache.scores(near.iter().map(|&(a, b)| (&of(a).hash, &of(b).hash)));
    let mut pairs: Vec<(u32, u32, f32, u8)> = Vec::new();
    let mut left = Vec::new();
    for (&(a, b), score) in near.iter().zip(old) {
        match score {
            Some((score, different)) => pairs.push((a, b, score, different)),
            None => left.push((a, b)),
        }
    }

    // 时长略有出入的视频，两边都按短的那个取时刻，画面才对得上
    let keys = |&(a, b): &(u32, u32)| {
        let (s, t) = (of(a).media.seconds, of(b).media.seconds);
        if (s - t).abs() <= IN_STEP {
            (key(a, s), key(b, t))
        } else {
            (key(a, s.min(t)), key(b, s.min(t)))
        }
    };
    let mut details = details.into_inner().unwrap_or_else(|e| e.into_inner());
    prog.start(Phase::Matching, left.len() as u64, 0);
    let batch = ROOM / Detail::BYTES / if kind == Kind::Video { MOMENTS } else { 1 };
    let mut rest = left.as_slice();
    let mut overview = HashMap::<u32, video::Overview>::new();
    while !rest.is_empty() {
        // 一批只读内存放得下的那么多
        let mut missing: BTreeSet<Key> = BTreeSet::new();
        let mut take = 0;
        while take < rest.len() && missing.len() < batch {
            let (a, b) = keys(&rest[take]);
            missing.extend([a, b].into_iter().filter(|k| !details.contains_key(k)));
            take += 1;
        }
        let (now, later) = rest.split_at(take);
        rest = later;
        let missing: Vec<Key> = missing.into_iter().collect();
        let targets: Vec<Candidate> = missing.iter().map(|k| list[k.0 as usize].clone()).collect();
        let loaded: Mutex<Vec<(Key, Vec<Detail>)>> = Mutex::default();
        run_tasks((0..targets.len()).collect(), &targets, volumes, most, ctl, &|n| {
            let c = &targets[n];
            prog.set_current(&c.path);
            let detail = match kind {
                Kind::Image => look_at_image(c).ok().map(|(_, d, _)| d),
                _ => match moments(&c.path, missing[n].1 as f32 / 1000.0, ctl) {
                    Err(VideoFail::Cancelled) => return Err(Cancelled),
                    other => other.ok(),
                },
            };
            if let Some(detail) = detail {
                lock(&loaded).push((missing[n], detail));
            }
            Ok(())
        })?;
        let loaded = loaded.into_inner().unwrap_or_else(|e| e.into_inner());
        let extra: HashSet<Key> = loaded.iter().map(|(k, _)| *k).collect();
        details.extend(loaded);
        let scored: Result<Vec<Option<(u32, u32, f32, u8)>>, Cancelled> = now
            .par_iter()
            .map(|pair| {
                ctl.checkpoint()?;
                let (a, b) = keys(pair);
                let mut score = details.get(&a).zip(details.get(&b)).map(|(a, b)| match kind {
                    Kind::Image => (similar::compare(&a[0], &b[0]), u8::from(similar::local_change(&a[0], &b[0]))),
                    _ => similar::compare_frames(a, b),
                });
                if score.is_some_and(|(s, _)| s >= similar::LOWEST && of(pair.0).media.frames > 1) {
                    let paths = [&list[pair.0 as usize].path[..], &list[pair.1 as usize].path[..]];
                    let covers = [of(pair.0).media.cover, of(pair.1).media.cover];
                    score = check_pages(paths, of(pair.0).media.frames, covers, false, ctl, &skips)?;
                }
                prog.done.fetch_add(1, Relaxed);
                Ok(score.map(|(s, d)| (pair.0, pair.1, s, d)))
            })
            .collect();
        let mut scored: Vec<_> = scored?.into_iter().flatten().collect();
        if kind == Kind::Image {
            for (a, b, score, mask) in &mut scored {
                let (x, y) = (&of(*a).media, &of(*b).media);
                if *score < similar::LOWEST || *mask != 0 || x.frames != 1 || x.unverified_frames || y.unverified_frames
                    || x.flat_graphic || y.flat_graphic || (x.width, x.height) == (y.width, y.height) { continue; }
                ctl.checkpoint()?;
                let paths = [list[*a as usize].path.as_str(), list[*b as usize].path.as_str()];
                *mask = u8::from(resized_image_change(paths, x, y).unwrap_or(true));
            }
        } else if kind == Kind::Video {
            for (a, b, score, mask) in &mut scored {
                ctl.checkpoint()?;
                if *score < similar::LOWEST || *mask != 0 || of(*a).media.seconds > 60.0
                    || of(*b).media.seconds > 60.0 || (of(*a).media.seconds - of(*b).media.seconds).abs() > 0.001 { continue; }
                // 最多保留约 64 MB 的补验画面。每对只存差异位置，复扫无需再解码。
                if overview.len() > 30 { overview.clear(); }
                for id in [*a, *b] {
                    if let std::collections::hash_map::Entry::Vacant(entry) = overview.entry(id) {
                        match video::overview(&list[id as usize].path, ctl) {
                            Ok(data) => { entry.insert(data); }
                            Err(VideoFail::Cancelled) => return Err(Cancelled),
                            Err(_) => { entry.insert(video::Overview::default()); }
                        }
                    }
                }
                let (x, y) = (&of(*a).media, &of(*b).media);
                let same_size = (x.width, x.height) == (y.width, y.height);
                *mask = video::different_intervals(&overview[a], &overview[b], same_size);
                if *mask == 0 && !same_size {
                    let paths = [list[*a as usize].path.as_str(), list[*b as usize].path.as_str()];
                    let dims = (x.width.min(y.width), x.height.min(y.height));
                    *mask = match video::resized_intervals(paths, dims, &overview[a], ctl) {
                        Ok(mask) => mask,
                        Err(VideoFail::Cancelled) => return Err(Cancelled),
                        Err(_) => u8::MAX,
                    };
                }
            }
        }
        cache.save_scores(scored.iter().map(|&(a, b, score, d)| (&of(a).hash, &of(b).hash, score, d)));
        pairs.extend(scored);
        details.retain(|k, _| !extra.contains(k));
    }
    pairs.retain(|p| p.2 >= similar::LOWEST);
    pairs.sort_unstable_by_key(|p| (p.0, p.1));
    let pairs = pairs.into_iter().map(|(a, b, score, differing_frames)| Pair { a, b, score, missing: None, differing_frames }).collect();
    let seen = looks
        .into_iter()
        .map(|l| {
            l.map(|l| Seen {
                hash: l.hash,
                pixel_hash: l.pixel_hash,
                sampled: l.sampled,
                links: l.links,
                identity: l.identity,
                media: Some(l.media),
                marks: l.marks,
                ..Default::default()
            })
        })
        .collect();
    Ok(Found { seen, pairs, normalized, limited, skips: skips.into_inner().unwrap_or_else(|e| e.into_inner()) })
}
