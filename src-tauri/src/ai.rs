//! 用 AI 找裁过、翻转、转了方向、大幅调过色的图片和视频：这些 `similar.rs` 认不出。
//!
//! 每幅画面先由 `eye.rs` 变成一串数，挑出数最接近的；再由 `fit.rs` 核对其中一张是不是真的在另一张里。
//! 只有对得上位置的才算，所以同一场景的两张不同照片不会混进来。

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::Read;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex};

use rayon::prelude::*;

use crate::cache::Cache;
use crate::control::{Cancelled, Control, Phase, Progress};
use crate::eye::{self, Eye, Sight};
use crate::fit::{self, Fit, Shape};
use crate::look::{Kind, Seen, MOMENTS, VIDEO_THREADS};
use crate::model::*;
use crate::picture;
use crate::scan::{run_tasks, Candidate};
use crate::similar;
use crate::video::{self, VideoFail};
use crate::winfs::{self, handle_info, Volume};

/// AI 觉得有这么像才去核对位置。裁得只剩四分之一的也多半在这之上
const FLOOR: f32 = 0.5;
/// 每一份最多和最接近的这么多份核对
const MOST: usize = 24;
/// 核对的分数低于这个就不记；界面上最宽松的一档不能低于它
pub const LOWEST: f32 = 72.0;
/// 看过的画面留在内存里，核对时不用再读；最多占这么多
const ROOM: usize = 300 * 1024 * 1024;
const PICTURE: usize = fit::SIDE * fit::SIDE;
/// 视频一次取这么多幅；大画面的一幅一幅取，免得占太多内存
const AT_ONCE: usize = 4;
const LARGE: u64 = 1920 * 1200;
/// 头几幅都不到这个分，这段视频就不用再比
const HOPELESS: f32 = 50.0;

#[derive(Default)]
pub(crate) struct Found {
    pub alike: Vec<Alike>,
    pub limited: bool,
    /// 模型或运行组件用不了，什么都没做
    pub failed: bool,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// 一份内容在某个总时长下的几幅画面，只留明暗；图片只有一幅，时长是 0
type Key = (u32, u32);
type Grays = Arc<Vec<Vec<u8>>>;

fn key(id: usize, seconds: f32) -> Key {
    (id as u32, (seconds * 1000.0) as u32)
}

/// 拉伸成 256 × 256 的画面，每像素三个字节。读不出来的返回空的，不影响别的
fn pictures(c: &Candidate, media: &Media, seconds: f32, ctl: &Control) -> Result<Option<Vec<Vec<u8>>>, Cancelled> {
    let side = fit::SIDE as u32;
    if media.seconds == 0.0 {
        let read = || -> std::io::Result<Option<Vec<u8>>> {
            let mut file = winfs::open_for_scan(&c.path)?;
            if handle_info(&file)?.size != c.size || c.size > picture::LARGEST {
                return Ok(None);
            }
            let mut bytes = Vec::with_capacity(c.size as usize);
            file.read_to_end(&mut bytes)?;
            Ok(picture::square(&bytes, side).map(|p| p.0))
        };
        ctl.checkpoint()?;
        return Ok(read().ok().flatten().map(|p| vec![p]));
    }
    let list: Vec<(&str, f64)> = (0..MOMENTS).map(|i| (c.path.as_str(), seconds as f64 * (i as f64 + 0.5) / MOMENTS as f64)).collect();
    let large = media.width as u64 * media.height as u64 > LARGE;
    let mut out = Vec::new();
    for some in list.chunks(if large { 1 } else { AT_ONCE }) {
        ctl.checkpoint()?;
        match video::frames(some, side, ctl) {
            Ok(pictures) => out.extend(pictures),
            Err(VideoFail::Cancelled) => return Err(Cancelled),
            Err(_) => return Ok(None),
        }
    }
    Ok(Some(out))
}

/// 256 × 256 缩成模型要的 224 × 224
fn shrink(pixels: &[u8]) -> Vec<u8> {
    let (from, to) = (fit::SIDE, eye::SIDE);
    let steps: Vec<(usize, usize, u32)> = (0..to)
        .map(|i| {
            let at = ((i as f32 + 0.5) * from as f32 / to as f32 - 0.5).max(0.0);
            let low = at as usize;
            (low, (low + 1).min(from - 1), ((at - low as f32) * 256.0) as u32)
        })
        .collect();
    let mut out = Vec::with_capacity(to * to * 3);
    for &(top, bottom, down) in &steps {
        for &(left, right, over) in &steps {
            for c in 0..3 {
                let p = |x: usize, y: usize| pixels[(y * from + x) * 3 + c] as u32;
                let a = p(left, top) * (256 - over) + p(right, top) * over;
                let b = p(left, bottom) * (256 - over) + p(right, bottom) * over;
                out.push(((a * (256 - down) + b * down + (1 << 15)) >> 16) as u8);
            }
        }
    }
    out
}

/// 模型只开一个，用到时才启动；坏了再启动一次，还不行就算了
#[derive(Default)]
struct Looker {
    eye: Option<Eye>,
    broken: bool,
}

impl Looker {
    fn see(&mut self, pictures: &[Vec<u8>]) -> Option<Vec<Sight>> {
        let small: Vec<Vec<u8>> = pictures.iter().map(|p| shrink(p)).collect();
        let list: Vec<&[u8]> = small.iter().map(Vec::as_slice).collect();
        for _ in 0..2 {
            if self.broken {
                return None;
            }
            if self.eye.is_none() {
                let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
                self.eye = Eye::open((threads / 2).clamp(1, 8));
            }
            if let Some(seen) = self.eye.as_mut().and_then(|e| e.see(&list).ok()) {
                return Some(seen);
            }
            self.eye = None;
        }
        self.broken = true;
        None
    }
}

/// 两份内容大约有多像。视频要一半以上的时刻都像
fn near(a: &[Sight], b: &[Sight]) -> Option<f32> {
    let scores: Vec<f32> = a.iter().zip(b).map(|(a, b)| eye::alike(a, b)).collect();
    let good = scores.iter().filter(|s| **s >= FLOOR).count();
    (good * 2 >= scores.len() && good > 0).then(|| scores.iter().sum::<f32>() / scores.len() as f32)
}

/// 核对一对：图片比一次；视频每个时刻各比一次
fn check(kind: Kind, a: &[Vec<u8>], b: &[Vec<u8>], (x, y): (&Media, &Media)) -> Option<Fit> {
    let aspect = |m: &Media| m.width as f32 / m.height as f32;
    let one = |i: usize| fit::fit(&Shape::new(&a[i], aspect(x)), &Shape::new(&b[i], aspect(y)));
    if kind == Kind::Image {
        return one(0);
    }
    let plain = |p: &[u8]| {
        let mean = p.iter().map(|v| *v as f32).sum::<f32>() / p.len() as f32;
        p.iter().map(|v| (*v as f32 - mean).powi(2)).sum::<f32>() / (p.len() as f32) < 16.0
    };
    let usable: Vec<usize> = (0..a.len().min(b.len())).filter(|&i| !plain(&a[i]) && !plain(&b[i])).collect();
    if usable.len() < 3 {
        return None;
    }
    let mut fits = Vec::new();
    // 先看隔得远的几幅
    for (n, i) in usable.iter().step_by(2).chain(usable.iter().skip(1).step_by(2)).enumerate() {
        fits.push(one(*i));
        if n == 2 && fits.iter().all(|f| f.is_none_or(|f| f.score < HOPELESS)) {
            return None;
        }
    }
    let score = similar::most(fits.iter().map(|f| f.map_or(0.0, |f| f.score)).collect())?;
    let best = fits.into_iter().flatten().max_by(|a, b| a.score.total_cmp(&b.score))?;
    Some(Fit { score, ..best })
}

pub(crate) fn find(
    kind: Kind,
    list: &[Candidate],
    seen: &[Option<Seen>],
    known: &[Pair],
    volumes: &[Volume],
    cache: &Cache,
    ctl: &Control,
    prog: &Progress,
) -> Result<Found, Cancelled> {
    if !eye::ready() {
        return Ok(Found { failed: true, ..Default::default() });
    }
    let most = if kind == Kind::Video { VIDEO_THREADS } else { usize::MAX };
    // 多帧图片只用首页挑候选，结论由 check_pages 逐帧核对。
    let mut pixels = HashSet::new();
    let ids: Vec<usize> = (0..list.len())
        .filter(|&i| seen[i].as_ref().is_some_and(|s| s.media.as_ref().is_some_and(|m| !m.unverified_frames)
            && s.pixel_hash.is_none_or(|h| pixels.insert(h))))
        .collect();
    let hash = |i: usize| &seen[i].as_ref().unwrap().hash;
    let media = |i: usize| seen[i].as_ref().unwrap().media.as_ref().unwrap();

    // 每一份变成数，看过的不用再看
    let old = cache.sights(ids.iter().map(|&i| hash(i)), || ctl.is_cancelled());
    ctl.checkpoint()?;
    let mut sights: HashMap<usize, Vec<Sight>> = HashMap::new();
    let mut todo = Vec::new();
    for (&i, old) in ids.iter().zip(old) {
        match old {
            Some(old) => drop(sights.insert(i, old)),
            None => todo.push(i),
        }
    }
    prog.start(Phase::Ai, todo.len() as u64, 0);
    let looker: Mutex<Looker> = Mutex::default();
    let fresh: Mutex<Vec<(usize, Vec<Sight>)>> = Mutex::default();
    let kept: Mutex<HashMap<Key, Grays>> = Mutex::default();
    let room = ROOM / PICTURE / if kind == Kind::Video { MOMENTS } else { 1 };
    run_tasks(todo, list, volumes, most, ctl, &|i| {
        if lock(&looker).broken {
            return Ok(());
        }
        prog.set_current(&list[i].path);
        if let Some(pictures) = pictures(&list[i], media(i), media(i).seconds, ctl)? {
            let seen = lock(&looker).see(&pictures);
            if let Some(seen) = seen {
                cache.save_sight(hash(i), &seen);
                lock(&fresh).push((i, seen));
                let grays = Arc::new(pictures.iter().map(|p| fit::gray(p)).collect());
                let mut kept = lock(&kept);
                if kept.len() < room {
                    kept.insert(key(i, media(i).seconds), grays);
                }
            }
        }
        prog.done.fetch_add(1, Relaxed);
        Ok(())
    })?;
    // 模型用完就关，把内存还回去
    if looker.into_inner().unwrap_or_else(|e| e.into_inner()).broken {
        return Ok(Found { failed: true, ..Default::default() });
    }
    sights.extend(fresh.into_inner().unwrap_or_else(|e| e.into_inner()));

    // 挑出最接近的
    prog.start(Phase::Matching, 0, 0);
    let ids: Vec<usize> = ids.into_iter().filter(|i| sights.contains_key(i)).collect();
    // 只有最严格的一档也会列出的普通匹配才能在此略过，其余按当前档位在 view 中去重。
    let strict = crate::view::Level::Strict.lowest();
    let limited = std::sync::atomic::AtomicBool::new(false);
    let skip: HashSet<(usize, usize)> = known.iter().filter(|p| p.score >= strict).map(|p| (p.a.min(p.b) as usize, p.a.max(p.b) as usize)).collect();
    let pairs: Result<Vec<Vec<(usize, usize)>>, Cancelled> = ids
        .par_iter()
        .map(|&i| {
            ctl.checkpoint()?;
            let marks = &seen[i].as_ref().unwrap().marks;
            let mine = &sights[&i];
            let mut best: Vec<(f32, usize)> = ids
                .iter()
                .filter(|&&j| j != i && media(i).frames == media(j).frames && hash(i) != hash(j)
                    && similar::same_length(media(i).seconds, media(j).seconds) && !skip.contains(&(i.min(j), i.max(j))))
                .filter_map(|&j| {
                    // 只是翻转或转了方向的，用指纹就能认出来，不靠 AI
                    let turned = kind == Kind::Image && similar::turned(marks, &seen[j].as_ref().unwrap().marks);
                    if turned { Some((2.0, j)) } else { near(mine, &sights[&j]).map(|s| (s, j)) }
                })
                .collect();
            best.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
            if best.len() > MOST {
                limited.store(true, Relaxed);
                best.truncate(MOST);
            }
            Ok(best.into_iter().map(|(_, j)| (i.min(j), i.max(j))).collect())
        })
        .collect();
    let mut pairs: Vec<(usize, usize)> = pairs?.into_iter().flatten().collect();
    pairs.par_sort_unstable();
    pairs.dedup();

    // 核对位置，核对过的不用再来
    let mut found = Found { limited: limited.load(Relaxed), ..Default::default() };
    let mut keep = |a: usize, b: usize, fit: Option<Fit>| {
        if let Some(f) = fit.filter(|f| f.score >= LOWEST) {
            found.alike.push(Alike { a: a as u32, b: b as u32, score: f.score, first_inside: f.first_inside, place: f.place });
        }
    };
    let old = cache.fits(pairs.iter().map(|&(a, b)| (hash(a), hash(b))));
    let mut left = Vec::new();
    for (&(a, b), old) in pairs.iter().zip(old) {
        match old {
            Some(fit) => keep(a, b, fit),
            None => left.push((a, b)),
        }
    }
    prog.start(Phase::Matching, left.len() as u64, 0);
    let mut kept = kept.into_inner().unwrap_or_else(|e| e.into_inner());
    // 时长略有出入的视频，两边都按短的那个取时刻
    let keys = |&(a, b): &(usize, usize)| {
        let (s, t) = (media(a).seconds, media(b).seconds);
        if (s - t).abs() <= 0.2 { (key(a, s), key(b, t)) } else { (key(a, s.min(t)), key(b, s.min(t))) }
    };
    let mut rest = left.as_slice();
    let unreadable = Mutex::new(Vec::new());
    while !rest.is_empty() {
        // 一批只读内存放得下的那么多
        let mut missing: BTreeSet<Key> = BTreeSet::new();
        let mut take = 0;
        while take < rest.len() && missing.len() < room && take < 20_000 {
            let (a, b) = keys(&rest[take]);
            missing.extend([a, b].into_iter().filter(|k| !kept.contains_key(k)));
            take += 1;
        }
        let (now, later) = rest.split_at(take);
        rest = later;
        let missing: Vec<Key> = missing.into_iter().collect();
        let targets: Vec<Candidate> = missing.iter().map(|k| list[k.0 as usize].clone()).collect();
        let loaded: Mutex<Vec<(Key, Grays)>> = Mutex::default();
        run_tasks((0..targets.len()).collect(), &targets, volumes, most, ctl, &|n| {
            prog.set_current(&targets[n].path);
            let (id, seconds) = missing[n];
            if let Some(p) = pictures(&targets[n], media(id as usize), seconds as f32 / 1000.0, ctl)? {
                lock(&loaded).push((missing[n], Arc::new(p.iter().map(|p| fit::gray(p)).collect())));
            }
            Ok(())
        })?;
        kept.extend(loaded.into_inner().unwrap_or_else(|e| e.into_inner()));
        let checked: Result<Vec<Option<(usize, usize, Option<Fit>)>>, Cancelled> = now
            .par_iter()
            .map(|pair| {
                ctl.checkpoint()?;
                let (a, b) = keys(pair);
                let (x, y) = (media(pair.0), media(pair.1));
                let fit = if x.frames > 1 {
                    let paths = [list[pair.0].path.as_str(), list[pair.1].path.as_str()];
                    crate::look::check_pages(paths, x.frames, [x.cover, y.cover], true, ctl, &unreadable)?
                        .map(|(score, way)| (score >= LOWEST).then_some(Fit {
                            score, first_inside: true,
                            place: fit::Place { mirrored: way >= 4, turns: way % 4, x: 0.0, y: 0.0, w: 1.0, h: 1.0 },
                        }))
                } else {
                    kept.get(&a).zip(kept.get(&b)).map(|(a, b)| check(kind, a, b, (x, y)))
                };
                prog.done.fetch_add(1, Relaxed);
                Ok(fit.map(|f| (pair.0, pair.1, f)))
            })
            .collect();
        let checked: Vec<_> = checked?.into_iter().flatten().collect();
        cache.save_fits(checked.iter().map(|(a, b, f)| (hash(*a), hash(*b), *f)));
        for (a, b, f) in checked {
            keep(a, b, f);
        }
        // 后面用不到的放掉
        let needed: HashSet<Key> = rest.iter().flat_map(|p| { let (a, b) = keys(p); [a, b] }).collect();
        kept.retain(|k, _| needed.contains(k));
        while kept.len() > room {
            let Some(k) = kept.keys().next().copied() else { break };
            kept.remove(&k);
        }
    }
    cache.touch_sights(ids.iter().map(|&i| hash(i)));
    found.limited |= !lock(&unreadable).is_empty();
    found.alike.sort_unstable_by_key(|p| (p.a, p.b));
    Ok(found)
}
