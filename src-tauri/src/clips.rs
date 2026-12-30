//! 找视频片段：短的那段是不是从长的里剪出来的，或者只有片头长短不同、中间剪掉了一段。
//!
//! 先听声音：两段视频的声音记号（`sound.rs`）在同一个时间差上连续对得上，才算候选。
//! 再看画面：两边在对应的时刻各取几幅来比。配乐相同、画面不同的在这一步去掉。
//! 所以没有声音、或者换过配音的，这里找不到。

use std::collections::HashMap;
use std::sync::Mutex;

use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::cache::Cache;
use crate::control::{Cancelled, Control, Phase, Progress};
use crate::look::{Seen, VIDEO_THREADS};
use crate::model::{Clip, Pair, Part};
use crate::scan::{run_tasks, Candidate};
use crate::similar::{self, Detail};
use crate::sound::{Listener, Mark, KINDS, TICK};
use crate::video::{self, VideoFail};
use crate::winfs::Volume;

/// 比这还短的不找
const SHORTEST: f32 = 8.0;
/// 短的那段至少有这么多在长的里，才记下来；界面上最宽松的一档不能低于它
pub const LEAST: f32 = 50.0;
/// 一段视频最多和这么多段更长的比画面：很多视频用同一首配乐，所以不能太少
const MOST: usize = 30;
/// 确认在这么多段更长的里，就不用再找了
const ENOUGH: usize = 3;
/// 一截里的画面平均不到这个分，就是只有声音一样
const HOPELESS: f32 = 60.0;
/// 同一段声音在长的里出现过好几次时，最多换这么多次位置
const TRIES: usize = 6;
/// 同一段视频里反复出现的记号（嗡嗡声、铃声）没有用
const COMMON: usize = 60;
/// 连续对上这么多个记号才算数
const HITS: usize = 7;
/// 中间连着这么多个记号都对不上，就当这里断开了
const BROKEN: usize = 25;
/// 一次连续对上的至少有这么多秒
const STRETCH: f32 = 3.0;
/// 每对视频大约比这么多个时刻的画面，每一截至少两个
const FRAMES: usize = 8;
/// 一次取几个时刻。画面太大的一次只取一个，免得占太多内存
const AT_ONCE: usize = 4;
const LARGE: u64 = 1920 * 1200;

/// 以前比过的一对
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Checked {
    pub score: f32,
    pub parts: Vec<Part>,
}

#[derive(Default)]
pub(crate) struct Found {
    pub clips: Vec<Clip>,
    /// 听过的，和其中没有声音的
    pub heard: u64,
    pub silent: u64,
}

/// 从对上的记号里理出一截一截。每个记号是短的里的时刻，和长的里比它晚多少个片刻
pub(crate) fn ranges(short: &[Mark], hits: &mut Vec<(u32, i32)>, seconds: f32) -> Vec<Part> {
    let mut parts: Vec<Part> = Vec::new();
    // 每次取对上最多的那个时间差，剩下的再找别的：中间剪掉过一段的，前后两截的时间差不同
    for _ in 0..40 {
        hits.sort_unstable_by_key(|h| (h.1, h.0));
        let (mut best, mut from) = (0..0, 0);
        for to in 0..hits.len() {
            while hits[to].1 - hits[from].1 > 2 {
                from += 1;
            }
            if to + 1 - from > best.len() {
                best = from..to + 1;
            }
        }
        if best.len() < HITS {
            break;
        }
        let shift = hits[best.start + best.len() / 2].1;
        let mut times: Vec<u32> = hits.drain(best).map(|h| h.0).collect();
        times.sort_unstable();
        let mut run = 0;
        for i in 1..=times.len() {
            let between = |x: u32, y: u32| short.partition_point(|m| m.at < y).saturating_sub(short.partition_point(|m| m.at <= x));
            if i < times.len() && between(times[i - 1], times[i]) < BROKEN {
                continue;
            }
            let (first, last) = (times[run] as f32 * TICK, times[i - 1] as f32 * TICK);
            if i - run >= HITS && last - first >= STRETCH {
                // 一个记号管它后面一小段；开头结尾各放宽一点
                let begin = (first - 0.7).max(0.0).max(-shift as f32 * TICK);
                parts.push(Part { from: begin, at: begin + shift as f32 * TICK, seconds: (last + 1.5).min(seconds) - begin });
            }
            run = i;
        }
        // 已经有着落的地方不再找
        hits.retain(|h| !parts.iter().any(|p| (p.from..p.from + p.seconds).contains(&(h.0 as f32 * TICK))));
    }
    parts.retain(|p| p.seconds > 0.0);
    parts.sort_by(|a, b| a.from.total_cmp(&b.from));
    // 首尾相接、时间差也一样的，其实是一截
    parts.dedup_by(|next, p| {
        let same = (next.at - next.from - (p.at - p.from)).abs() < 0.25 && next.from - (p.from + p.seconds) < 0.5;
        if same {
            p.seconds = p.seconds.max(next.from + next.seconds - p.from);
        }
        same
    });
    // 放宽的那一点不能互相重叠
    for i in 1..parts.len() {
        let end = parts[i].from;
        let before = &mut parts[i - 1];
        before.seconds = before.seconds.min(end - before.from);
    }
    parts
}

pub fn covered(parts: &[Part]) -> f32 {
    parts.iter().fold(0.0, |sum, p| sum + p.seconds)
}

/// 每一截里均匀取几个时刻：第几截、短的里在哪、长的里在哪
fn moments(parts: &[Part]) -> Vec<(usize, f32, f32)> {
    let all = covered(parts);
    let mut out = Vec::new();
    for (n, p) in parts.iter().enumerate() {
        let count = ((FRAMES as f32 * p.seconds / all).round() as usize).max(2);
        // 离两头远一点，免得正好落在剪接的地方
        let edge = (p.seconds / 4.0).min(0.8);
        for i in 0..count {
            let into = (p.seconds * (i as f32 + 0.5) / count as f32).clamp(edge, p.seconds - edge);
            out.push((n, p.from + into, p.at + into));
        }
    }
    out
}

fn listen(path: &str, tracks: usize, ctl: &Control) -> Result<Vec<Mark>, VideoFail> {
    let mut marks = Vec::new();
    let mut readable = tracks == 0;
    for n in 0..tracks {
        let mut listener = Listener::default();
        let mut pcm = crate::sound::PcmMarks::default();
        match video::sound(path, n as u32, ctl, &mut |bytes| {
            listener.feed(bytes);
            pcm.feed(bytes);
        }) {
            Ok(_) => {
                readable = true;
                marks.extend(listener.finish());
                marks.extend(pcm.finish());
            }
            Err(VideoFail::Cancelled) => return Err(VideoFail::Cancelled),
            Err(_) => {}
        }
    }
    if !readable { return Err(VideoFail::Unreadable); }
    marks.sort_unstable_by_key(|m| (m.at, m.kind));
    marks.dedup();
    Ok(marks)
}

/// 一处原片只能对应一次，并且两边都要有实际可用的画面。
fn within(parts: Vec<Part>, seconds: f32) -> Vec<Part> {
    let mut parts = crate::songs::in_order(parts);
    let mut end = 0.0_f32;
    for p in &mut parts {
        let overlap = (end - p.at).max(0.0);
        p.from += overlap;
        p.at += overlap;
        p.seconds = (p.seconds - overlap).min(seconds - p.at).max(0.0);
        end = p.at + p.seconds;
    }
    parts.retain(|p| p.seconds > 0.001);
    parts
}

/// 一段视频的位置和它的声音
struct Heard<'a> {
    path: &'a str,
    seconds: f32,
    marks: &'a [Mark],
}

/// 核对画面，定下短的每一截到底在长的哪里。画面读不出来的返回空的，下次再试
fn settle(short: &Heard, long: &str, seconds: f32, mut hits: Vec<(u32, i32)>, large: bool, ctl: &Control) -> Result<Option<Checked>, Cancelled> {
    // 看过的时刻不用再看：换位置时，没问题的那几截还是原来的
    let mut known: HashMap<(i32, i32), (f32, bool)> = HashMap::new();
    let place = |x: f32, y: f32| ((x * 100.0) as i32, (y * 100.0) as i32);
    let mut overviews = None;
    let mut read_overviews = false;
    for _ in 0..TRIES {
        let mut parts = within(ranges(short.marks, &mut hits.clone(), short.seconds), seconds);
        if covered(&parts) * 100.0 < short.seconds * LEAST {
            break;
        }
        if seconds <= 60.0 {
            if !read_overviews {
                read_overviews = true;
                match video::overview(short.path, ctl).and_then(|a| video::overview(long, ctl).map(|b| (a, b))) {
                    Ok(pair) => overviews = Some(pair),
                    Err(VideoFail::Cancelled) => return Err(Cancelled),
                    Err(_) => {} // 长帧序列或读不到完整画面时仍可抽样提示。
                }
            }
            if let Some((short_frames, long_frames)) = &overviews {
                for p in &parts {
                    if let Some(exact) = video::exact_clip(short_frames, long_frames, p.at - p.from, short.seconds) {
                        return Ok(Some(Checked { score: 100.0, parts: vec![exact] }));
                    }
                }
            }
        }
        let list = moments(&parts);
        let fresh: Vec<(f32, f32)> = list.iter().map(|m| (m.1, m.2)).filter(|m| !known.contains_key(&place(m.0, m.1))).collect();
        for some in fresh.chunks(if large { 1 } else { AT_ONCE }) {
            ctl.checkpoint()?;
            let wanted: Vec<(&str, f64)> = some.iter().flat_map(|&(x, y)| [(short.path, x as f64), (long, y as f64)]).collect();
            match video::frames(&wanted, similar::SIDE as u32, ctl) {
                Ok(pictures) => {
                    for (pair, &(x, y)) in pictures.chunks_exact(2).zip(some) {
                        let (a, b) = (Detail::new(&pair[0]), Detail::new(&pair[1]));
                        // 两边都是黑场或纯色，看不出什么
                        let blank = a.mark().plain() && b.mark().plain();
                        known.insert(place(x, y), (similar::compare(&a, &b), blank));
                    }
                }
                Err(VideoFail::Cancelled) => return Err(Cancelled),
                Err(_) => return Ok(None),
            }
        }
        let scores = |n: Option<usize>| -> Vec<f32> {
            list.iter().filter(|m| n.is_none_or(|n| n == m.0)).map(|m| known[&place(m.1, m.2)]).filter(|k| !k.1).map(|k| k.0).collect()
        };
        let wrong: Vec<Part> = (0..parts.len()).filter(|&n| similar::most(scores(Some(n))).is_some_and(|s| s < HOPELESS)).map(|n| parts[n]).collect();
        if wrong.is_empty() {
            let all = scores(None);
            let score = if all.len() < 3 { 0.0 } else { similar::most(all).unwrap_or(0.0) };
            if score >= similar::LOWEST {
                if let Some((short, long)) = &overviews {
                    parts = video::clip_frames(short, long, &parts);
                }
                if covered(&parts) * 100.0 < short.seconds * LEAST { break; }
            }
            return Ok(Some(Checked { score, parts }));
        }
        // 这几截的画面不对：不许再用这个位置，看看别处还有没有
        hits.retain(|h| {
            let time = h.0 as f32 * TICK;
            !wrong.iter().any(|p| (p.from - 1.0..p.from + p.seconds + 1.0).contains(&time) && (h.1 as f32 * TICK - (p.at - p.from)).abs() < 0.2)
        });
    }
    Ok(Some(Checked::default()))
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// 全部记号按种类排好，查起来快
pub(crate) struct Index {
    start: Vec<u32>,
    /// 哪段视频、哪个片刻
    list: Vec<(u32, u32)>,
}

impl Index {
    pub fn new(sounds: &[&[Mark]]) -> Index {
        let useful: Vec<Vec<Mark>> = sounds
            .par_iter()
            .map(|marks| {
                let mut times: HashMap<u32, usize> = HashMap::new();
                marks.iter().for_each(|m| *times.entry(m.kind).or_default() += 1);
                marks.iter().copied().filter(|m| times[&m.kind] <= COMMON).collect()
            })
            .collect();
        let mut start = vec![0u32; KINDS + 1];
        useful.iter().flatten().for_each(|m| start[m.kind as usize + 1] += 1);
        for i in 0..KINDS {
            start[i + 1] += start[i];
        }
        let mut next = start.clone();
        let mut list = vec![(0, 0); start[KINDS] as usize];
        for (file, marks) in useful.iter().enumerate() {
            for m in marks {
                let at = &mut next[m.kind as usize];
                list[*at as usize] = (file as u32, m.at);
                *at += 1;
            }
        }
        Index { start, list }
    }

    /// 和第 `file` 段视频对上的记号：短的里的时刻，长的里晚多少
    pub fn hits(&self, short: &[Mark], file: u32) -> Vec<(u32, i32)> {
        let mut out = Vec::new();
        for m in short {
            let list = self.get(m.kind);
            let from = list.partition_point(|e| e.0 < file);
            out.extend(list[from..].iter().take_while(|e| e.0 == file).map(|e| (m.at, e.1 as i32 - m.at as i32)));
        }
        out
    }

    /// 排在第 `n` 段前面的里，哪些在同一个时间差上对得上至少 `least` 个记号；对得上多的在前
    pub fn near(&self, short: &[Mark], n: usize, least: usize) -> Vec<u32> {
        let mut votes: HashMap<(u32, i32), u32> = HashMap::new();
        for m in short {
            for &(file, at) in self.get(m.kind).iter().filter(|e| (e.0 as usize) < n) {
                *votes.entry((file, (at as i32 - m.at as i32).div_euclid(4))).or_default() += 1;
            }
        }
        let mut best: HashMap<u32, u32> = HashMap::new();
        for (&(file, shift), &count) in &votes {
            let count = count + votes.get(&(file, shift + 1)).copied().unwrap_or(0);
            if count as usize >= HITS.max(least) {
                let top = best.entry(file).or_default();
                *top = (*top).max(count);
            }
        }
        let mut best: Vec<(u32, u32)> = best.into_iter().collect();
        best.sort_unstable_by_key(|b| (std::cmp::Reverse(b.1), b.0));
        best.into_iter().map(|b| b.0).collect()
    }

    pub(crate) fn get(&self, kind: u32) -> &[(u32, u32)] {
        &self.list[self.start[kind as usize] as usize..self.start[kind as usize + 1] as usize]
    }
}

pub(crate) fn find(
    list: &[Candidate],
    seen: &[Option<Seen>],
    alike: &[Pair],
    volumes: &[Volume],
    cache: &Cache,
    ctl: &Control,
    prog: &Progress,
) -> Result<Found, Cancelled> {
    let media = |i: usize| seen[i].as_ref().and_then(|s| s.media.as_ref());
    let seconds = |i: usize| media(i).map_or(0.0, |m| m.seconds);
    let hash = |i: usize| seen[i].as_ref().unwrap().hash;
    // 从长到短排好：后面的可能是前面的片段
    let mut ids: Vec<usize> = (0..list.len()).filter(|&i| seconds(i) >= SHORTEST).collect();
    ids.sort_by(|&a, &b| seconds(b).total_cmp(&seconds(a)).then(hash(a).cmp(&hash(b))));
    let mut found = Found { heard: ids.len() as u64, ..Default::default() };
    if ids.len() < 2 {
        prog.omit(Phase::Sounds);
        return Ok(found);
    }

    prog.prepare(Phase::Sounds);
    let mut sounds = cache.sounds(ids.iter().map(|&i| (list[i].path.as_str(), list[i].size, list[i].cache_stamp)), || ctl.is_cancelled());
    ctl.checkpoint()?;
    let todo: Vec<usize> = (0..ids.len()).filter(|&n| sounds[n].is_none()).collect();
    let targets: Vec<Candidate> = todo.iter().map(|&n| list[ids[n]].clone()).collect();
    prog.start(Phase::Sounds, todo.len() as u64, 0);
    let fresh: Mutex<Vec<(usize, Vec<Mark>)>> = Mutex::default();
    run_tasks((0..targets.len()).collect(), &targets, volumes, VIDEO_THREADS, ctl, &|t| {
        let c = &targets[t];
        prog.set_current(&c.path);
        let tracks = media(ids[todo[t]]).map_or(0, |m| m.audio.len());
        match listen(&c.path, tracks, ctl) {
            Ok(marks) => {
                cache.save_sound(&c.path, c.size, c.cache_stamp, &marks);
                lock(&fresh).push((todo[t], marks));
            }
            Err(VideoFail::Cancelled) => return Err(Cancelled),
            // 画面看得了、声音读不出来的，当作没有声音，下次再试
            Err(_) => {}
        }
        prog.done.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    })?;
    for (n, marks) in fresh.into_inner().unwrap_or_else(|e| e.into_inner()) {
        sounds[n] = Some(marks);
    }
    cache.touch_sounds(ids.iter().map(|&i| list[i].path.as_str()));
    // 画面结束后的声音不能用于定位画面，长片和片段两边都按各自的画面终点截断。
    let sounds: Vec<Vec<Mark>> = sounds.into_iter().enumerate().map(|(n, marks)| {
        let mut marks = marks.unwrap_or_default();
        marks.retain(|m| m.at as f32 * TICK < seconds(ids[n]));
        marks
    }).collect();
    found.silent = sounds.iter().filter(|m| m.is_empty()).count() as u64;

    prog.start(Phase::Matching, 0, 0);
    let index = Index::new(&sounds.iter().map(Vec::as_slice).collect::<Vec<_>>());
    // 哪一档都会当成相似视频的，不用再当片段
    let sure: std::collections::HashSet<(u32, u32)> =
        alike.iter().filter(|p| p.score >= 93.0).flat_map(|p| [(p.a, p.b), (p.b, p.a)]).collect();
    let near: Result<Vec<Vec<u32>>, Cancelled> = (0..ids.len())
        .into_par_iter()
        .map(|n| {
            ctl.checkpoint()?;
            let short = &sounds[n];
            let length = seconds(ids[n]);
            let mut out: Vec<(u32, bool)> = Vec::new();
            for file in index.near(short, n, 0).into_iter().filter(|&f| !sure.contains(&(ids[n] as u32, ids[f as usize] as u32))) {
                let share = covered(&within(ranges(short, &mut index.hits(short, file), length), seconds(ids[file as usize])));
                if share * 100.0 >= length * LEAST {
                    out.push((file, share + 2.5 >= length));
                }
            }
            // 先看整段都在里面的，再看最长的（编号小的更长）：同一段常常还在别的片段里，要找到最完整的那个
            out.sort_by_key(|&(file, whole)| (!whole, file));
            out.truncate(MOST);
            let out = out.into_iter().map(|p| p.0).collect();
            Ok(out)
        })
        .collect();
    let near = near?;

    let todo: Vec<usize> = (0..ids.len()).filter(|&n| !near[n].is_empty()).collect();
    let targets: Vec<Candidate> = todo.iter().map(|&n| list[ids[n]].clone()).collect();
    prog.start(Phase::Matching, todo.len() as u64, 0);
    let clips: Mutex<Vec<Clip>> = Mutex::default();
    run_tasks((0..targets.len()).collect(), &targets, volumes, VIDEO_THREADS, ctl, &|t| {
        let short = ids[todo[t]];
        prog.set_current(&list[short].path);
        let mut sure = 0;
        for at in &near[todo[t]] {
            let long = ids[*at as usize];
            let known = cache.clips(std::iter::once((&hash(short), &hash(long)))).remove(0);
            let done = match known {
                Some(done) => done,
                None => {
                    let large = [short, long].iter().any(|&i| media(i).is_some_and(|m| m.width as u64 * m.height as u64 > LARGE));
                    let heard = Heard { path: &list[short].path, seconds: seconds(short), marks: &sounds[todo[t]] };
                    let Some(done) = settle(&heard, &list[long].path, seconds(long), index.hits(heard.marks, *at), large, ctl)? else { continue };
                    cache.save_clip(&hash(short), &hash(long), &done);
                    done
                }
            };
            if done.score >= similar::LOWEST {
                lock(&clips).push(Clip { a: short as u32, b: long as u32, score: done.score, parts: done.parts });
                sure += 1;
                if sure == ENOUGH {
                    break;
                }
            }
        }
        prog.done.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    })?;
    found.clips = clips.into_inner().unwrap_or_else(|e| e.into_inner());
    found.clips.sort_by_key(|c| (c.a, c.b));
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 每个片刻一个记号的假声音
    fn marks(from: u32, to: u32) -> Vec<Mark> {
        (from..to).map(|t| Mark { kind: t, at: t - from }).collect()
    }

    fn match_up(short: &[Mark], long: &[Mark]) -> Vec<Part> {
        let mut hits = Vec::new();
        for s in short {
            hits.extend(long.iter().filter(|l| l.kind == s.kind).map(|l| (s.at, l.at as i32 - s.at as i32)));
        }
        ranges(short, &mut hits, (short.last().unwrap().at + 1) as f32 * TICK)
    }

    #[test]
    fn a_middle_piece_is_located() {
        let parts = match_up(&marks(1000, 2000), &marks(0, 5000));
        assert_eq!(parts.len(), 1);
        assert!((parts[0].at - 32.0).abs() < 0.1 && (covered(&parts) - 32.0).abs() < 0.1, "{parts:?}");
        assert!(match_up(&marks(6000, 7000), &marks(0, 5000)).is_empty());
        // 同一个片刻里常有好几个记号
        let double = |from, to| -> Vec<Mark> { marks(from, to).into_iter().flat_map(|m| [m, Mark { kind: m.kind + 100_000, ..m }]).collect() };
        let parts = match_up(&double(1000, 2000), &double(0, 5000));
        assert!(parts.len() == 1 && covered(&parts) > 31.0, "{parts:?}");
    }

    #[test]
    fn a_cut_in_the_middle_leaves_two_pieces() {
        // 长的里 1000 到 2000 被剪掉了
        let mut short = marks(0, 1000);
        short.extend(marks(2000, 3000).into_iter().map(|m| Mark { at: m.at + 1000, ..m }));
        let parts = match_up(&short, &marks(0, 5000));
        assert_eq!(parts.len(), 2, "{parts:?}");
        assert!((covered(&parts) - 64.0).abs() < 0.5 && (parts[1].at - 64.0).abs() < 1.0, "{parts:?}");
        // 片头不一样：前 300 个片刻对不上，不能算进去
        let mut other = marks(9000, 9300);
        other.extend(marks(0, 1000).into_iter().map(|m| Mark { at: m.at + 300, ..m }));
        let parts = match_up(&other, &marks(0, 5000));
        assert_eq!(parts.len(), 1);
        assert!(parts[0].at == 0.0 && (parts[0].from - 9.6).abs() < 0.1, "{parts:?}");
    }

    #[test]
    fn repeated_or_out_of_range_reference_time_cannot_count_twice() {
        let repeated = vec![Part { from: 0.0, at: 5.0, seconds: 16.0 }, Part { from: 16.0, at: 5.0, seconds: 16.0 }];
        assert_eq!(covered(&within(repeated, 40.0)), 16.0);
        let clipped = within(vec![Part { from: 0.0, at: 24.0, seconds: 16.8 }], 40.0);
        assert_eq!(covered(&clipped), 16.0);
        let overlap = within(vec![Part { from: 0.0, at: 0.0, seconds: 10.0 }, Part { from: 10.0, at: 9.5, seconds: 10.0 }], 40.0);
        assert_eq!(covered(&overlap), 19.5);
        assert_eq!((overlap[1].at, overlap[1].from), (10.0, 10.5));
    }

    #[test]
    fn every_piece_gets_its_own_frames() {
        let parts = [Part { from: 0.0, at: 100.0, seconds: 60.0 }, Part { from: 70.0, at: 200.0, seconds: 4.0 }];
        let list = moments(&parts);
        assert_eq!(list.iter().filter(|m| m.0 == 1).count(), 2);
        for (n, x, y) in list {
            let p = parts[n];
            assert!(x > p.from && x < p.from + p.seconds && (y - x - (p.at - p.from)).abs() < 0.01, "{x} {y}");
        }
    }
}
