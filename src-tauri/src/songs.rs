//! 找同一首歌的不同版本：换过格式、压缩过、调过音量、只有一段试听的。
//!
//! 先靠声音记号（`sound.rs`）找出两首在哪里对得上，再在对上的地方逐刻比起伏。
//! 只靠记号不行：伴奏和原唱、同一首曲子的翻唱，记号也能对上不少，起伏却差得远。

use std::collections::HashSet;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Mutex;

use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::cache::Cache;
use crate::clips::{covered, ranges, Index};
use crate::control::{Cancelled, Control, Phase, Progress};
use crate::look::{Found, Seen, VIDEO_THREADS};
use crate::model::{Hash, Part, Skip, Song, Twin};
use crate::scan::{hash_whole, run_tasks, Candidate, ReadFail, SAME_TIME};
use crate::sound::{Listener, Mark, RATE, TICK, WAVE_TICKS};
use crate::video::{self, VideoFail};
use crate::winfs::{self, handle_info, HandleInfo, Reason, Volume};

/// 比这还短的是铃声、音效
pub const SHORTEST: f32 = 20.0;
/// 短的那首至少有这么多在长的里，才记下来；界面上最宽松的一档不能低于它
pub const LEAST: f32 = 50.0;
/// 起伏对得上这么多分以上，才算同一段录音。实测换格式、调音量的不低于 78，伴奏、翻唱、现场不高于 66
pub const SAME: f32 = 72.0;
/// 比这还低的不是同一首曲子
pub const LOWEST: f32 = 30.0;
/// 比这还长的多半是整张专辑或串烧，里面有某首歌很正常，不拿来当那首歌的另一个版本
const ALBUM: f32 = 900.0;
/// 同一个时间差上，至少有短的那首百分之几的记号对得上，才值得细比
const PROMISING: usize = 3;
/// 一首歌最多和这么多首细比
const MOST: usize = 200;
/// 每 5 秒算一个分
const PIECE: usize = 78;

/// 听一首歌得到的信息，会存进缓存；记号另外存
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Note {
    pub hash: Hash,
    pub sampled: bool,
    pub links: u32,
    pub identity: Option<(u64, u128)>,
    pub song: Song,
    /// 同起点的无损版本用每八分之一秒的解码块复核局部改动。
    #[serde(default)]
    pub(crate) pcm: Vec<(u64, u16, bool)>,
    #[serde(skip)]
    pub marks: Vec<Mark>,
    #[serde(skip)]
    pub waves: Vec<u32>,
}

enum Fail {
    Cancelled,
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
            _ => Fail::Reason(Reason::NoSound),
        }
    }
}

fn listen(c: &Candidate, ctl: &Control) -> Result<(Note, HandleInfo), Fail> {
    let mut file = winfs::open_for_scan(&c.path)?;
    let info = handle_info(&file)?;
    if info.size != c.size {
        return Err(Fail::Reason(Reason::Changed));
    }
    let sampled = false;
    let hash = hash_whole(&mut file, c.size, ctl, &|_| ())?;
    let mut song = video::probe_song(&c.path, c.size, ctl)?;
    let mut marks;
    let mut waves;
    let mut pcm;
    const BLOCK: usize = RATE as usize / 4;
    loop {
        pcm = Vec::new();
        let mut pending = Vec::with_capacity(BLOCK);
        let record = |list: &mut Vec<_>, block: &[u8]| {
            if block.is_empty() { return; }
            let hash = blake3::hash(block);
            list.push((u64::from_le_bytes(hash.as_bytes()[..8].try_into().unwrap()),
                (block.len() / 2) as u16, block.iter().any(|&x| x != 0)));
        };
        let (mut listener, mut bytes) = (Listener::default(), 0u64);
        song.side_signal = video::sound(&c.path, song.track, ctl, &mut |some| {
            bytes += some.len() as u64;
            listener.feed(some);
            if !song.lossless || pcm.len() >= (ALBUM * 8.0) as usize { return; }
            pending.extend_from_slice(some);
            let complete = pending.len() / BLOCK * BLOCK;
            for block in pending[..complete].chunks_exact(BLOCK) { record(&mut pcm, block); }
            pending.drain(..complete);
        })?;
        record(&mut pcm, &pending);
        // 文件里写的时长常常不准，以真正放出来的为准。
        song.seconds = bytes as f32 / 2.0 / RATE as f32;
        (marks, waves) = if song.seconds >= SHORTEST { listener.finish_both() } else { Default::default() };
        // 首轨静音或过短时补听声明的默认轨。记号、起伏、时长、编码和左右声道都必须来自同一轨。
        let Some(track) = song.default_track.filter(|&n| n != song.track && marks.is_empty()) else { break };
        song = video::probe_song_track(&c.path, c.size, track, ctl)?;
    }
    if song.multichannel && song.seconds >= SHORTEST {
        song.channel_hash = match video::channel_hash(&c.path, song.track, ctl) {
            Ok(hash) => hash,
            Err(VideoFail::Cancelled) => return Err(Fail::Cancelled),
            Err(_) => None,
        };
    }
    // 歌比视频多得多，记号少留一些也够用
    marks.retain(|m| m.kind.wrapping_mul(0x85EB_CA6B).rotate_left(13) % 3 == 0);
    let after = handle_info(&file)?;
    if after.size != info.size || after.mtime != info.mtime {
        return Err(Fail::Reason(Reason::Changed));
    }
    Ok((Note { hash, sampled, links: info.links, identity: info.identity.map(|i| (i.volume, i.id)), song, pcm, marks, waves }, info))
}

/// 错的不到这么多，就算这一小段声音一样。毫不相干的错一半左右
const CLOSE: f32 = 0.25;
/// 细比零碎地方时，前后各看这么多个，合起来约 1 秒
const AROUND: usize = 8;

/// a 的第 i 个起伏和 b 的第 i + shift 个差几位
fn wrong(a: &[u32], b: &[u32], i: i32, shift: i32) -> Option<u32> {
    let (x, y) = (a.get(usize::try_from(i).ok()?)?, b.get(usize::try_from(i + shift).ok()?)?);
    Some((x ^ y).count_ones())
}

/// 记号的位置只准到几十毫秒，前后挪一点取最好的
fn exact_shift(a: &[u32], b: &[u32], p: &Part) -> i32 {
    let step = WAVE_TICKS as f32 * TICK;
    let (from, to) = ((p.from / step) as i32, ((p.from + p.seconds) / step) as i32);
    let near = ((p.at - p.from) / step).round() as i32;
    (near - 2..=near + 2).min_by_key(|&s| (from..to).map(|i| wrong(a, b, i, s).unwrap_or(16) as u64).sum::<u64>()).unwrap_or(near)
}

/// 从对上的各截里挑出先后顺序一致、互不重叠、加起来最长的。
/// 副歌反复的歌，后面的副歌会对到前面那次上；不挑掉的话，后半首没了也看不出来
pub(crate) fn in_order(mut parts: Vec<Part>) -> Vec<Part> {
    parts.sort_by(|a, b| a.from.total_cmp(&b.from));
    let slack = 1.5;
    let mut best: Vec<(f32, Option<usize>)> = Vec::new();
    for (i, p) in parts.iter().enumerate() {
        let before = (0..i).filter(|&j| {
            let q = &parts[j];
            q.from + q.seconds <= p.from + slack && q.at + q.seconds <= p.at + slack
        });
        let last = before.max_by(|&x, &y| best[x].0.total_cmp(&best[y].0));
        best.push((p.seconds + last.map_or(0.0, |j| best[j].0), last));
    }
    let mut keep = vec![false; parts.len()];
    let mut at = (0..parts.len()).max_by(|&x, &y| best[x].0.total_cmp(&best[y].0));
    while let Some(i) = at {
        keep[i] = true;
        at = best[i].1;
    }
    let mut keep = keep.into_iter();
    parts.retain(|_| keep.next().unwrap());
    parts
}

/// a、b 的每一刻在对方那里有没有。记号稀的地方会漏，所以照着已经对上的位置，往两头和中间再比一遍
fn shared(a: &[u32], b: &[u32], parts: &[Part]) -> (Vec<bool>, Vec<bool>) {
    let step = WAVE_TICKS as f32 * TICK;
    let (mut in_a, mut in_b) = (vec![false; a.len()], vec![false; b.len()]);
    for (n, p) in parts.iter().enumerate() {
        let shift = exact_shift(a, b, p);
        let (from, to) = ((p.from / step) as usize, ((p.from + p.seconds) / step) as usize);
        // 只补到前后两截为止，两边都是
        let (start, start_b) = n.checked_sub(1).map_or((0.0, 0.0), |n| (parts[n].from + parts[n].seconds, parts[n].at + parts[n].seconds));
        let (end, end_b) = parts.get(n + 1).map_or((f32::MAX, f32::MAX), |q| (q.from, q.at));
        let room = |i: usize, j: usize| (start..end).contains(&(i as f32 * step)) && (start_b..end_b).contains(&(j as f32 * step));
        let errors: Vec<Option<u32>> = (0..a.len()).map(|i| wrong(a, b, i as i32, shift)).collect();
        for i in 0..a.len() {
            let Some(j) = errors[i].map(|_| (i as i32 + shift) as usize) else { continue };
            let near: Vec<u32> = errors[i.saturating_sub(AROUND)..(i + AROUND).min(a.len())].iter().flatten().copied().collect();
            let close = near.len() >= AROUND && near.iter().sum::<u32>() as f32 / near.len() as f32 / 32.0 <= CLOSE;
            if (from..to).contains(&i) || close && room(i, j) && !in_b[j] {
                in_a[i] = true;
                in_b[j] = true;
            }
        }
    }
    (in_a, in_b)
}

/// 在对上的地方逐刻比起伏，0 到 100
fn likeness(a: &[u32], b: &[u32], parts: &[Part]) -> f32 {
    let step = WAVE_TICKS as f32 * TICK;
    let mut pieces: Vec<f32> = Vec::new();
    for p in parts {
        let (from, to) = ((p.from / step) as i32, ((p.from + p.seconds) / step) as i32);
        let shift = exact_shift(a, b, p);
        let list: Vec<u32> = (from..to).filter_map(|i| wrong(a, b, i, shift)).collect();
        pieces.extend(list.chunks(PIECE).filter(|c| c.len() * 4 > PIECE).map(|c| c.iter().sum::<u32>() as f32 / c.len() as f32 / 32.0));
    }
    if pieces.is_empty() {
        return 0.0;
    }
    (100.0 - 200.0 * pieces.iter().sum::<f32>() / pieces.len() as f32).max(0.0)
}

/// 对上的地方以外还有几秒有声音；静音不算。位置只能算到一两秒，差这么点当作没有
fn left_over(waves: &[u32], inside: &[bool]) -> f32 {
    let left = waves.iter().zip(inside).filter(|(w, inside)| **w != 0 && !**inside).count() as f32 * WAVE_TICKS as f32 * TICK;
    if left < 2.5 {
        0.0
    } else {
        left
    }
}

/// 有声音的部分里，对方也有的占多少
fn found(waves: &[u32], inside: &[bool]) -> f32 {
    let loud = || waves.iter().zip(inside).filter(|(w, _)| **w != 0);
    loud().filter(|(_, inside)| **inside).count() as f32 / loud().count().max(1) as f32
}

fn compare(short: &Note, long: &Note, mut hits: Vec<(u32, i32)>) -> Option<Twin> {
    let parts = in_order(ranges(&short.marks, &mut hits, short.song.seconds));
    if covered(&parts) * 100.0 < short.song.seconds * LEAST {
        return None;
    }
    let mut score = likeness(&short.waves, &long.waves, &parts);
    let (in_short, in_long) = shared(&short.waves, &long.waves, &parts);
    let mut gone = (left_over(&short.waves, &in_short), left_over(&long.waves, &in_long));
    let (a, b) = (&short.pcm, &long.pcm);
    if !a.is_empty() && !b.is_empty() && short.song.seconds <= ALBUM && long.song.seconds <= ALBUM {
        let same = a.iter().zip(b).filter(|(x,y)| x == y && x.2).count();
        let signal = |blocks: &[(u64, u16, bool)]| blocks.iter().filter(|b| b.2).count();
        if same >= 8 && same * 5 >= signal(a).min(signal(b)) * 4 {
            let unmatched = |this: &[(u64, u16, bool)], other: &[(u64, u16, bool)]| {
                this.iter().enumerate().filter(|(i, x)| x.2 && Some(*x) != other.get(*i))
                    .map(|(_, x)| u32::from(x.1)).sum::<u32>() as f32 / RATE as f32
            };
            let (extra_a, extra_b) = (unmatched(a, b), unmatched(b, a));
            gone = (gone.0.max(extra_a), gone.1.max(extra_b));
            score = score.min(100.0 * (1.0 - (extra_a / short.song.seconds).max(extra_b / long.song.seconds)));
        }
    }
    // 文件短的不一定声音少：有的后面是一大段静音。所以两边都算，取高的
    let share = 100.0 * found(&short.waves, &in_short).max(found(&long.waves, &in_long));
    (score >= LOWEST).then_some(Twin { a: 0, b: 0, score, share, gone, speed_adjusted: false })
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// 约 1% 的等比例变速会让原本同一时间差的记号散开。只在时长附近、
/// 按时长比校正后仍有跨越半首的多个独立锚点时才补做逐刻核对。
fn shifted(index: &Index, short: &Note, longer: &[f32]) -> Vec<usize> {
    let seconds = short.song.seconds;
    let start = longer.partition_point(|&s| s > seconds * 1.015);
    let end = longer.partition_point(|&s| s >= seconds * 1.005);
    if start >= end { return vec![]; }
    let mut anchors = std::collections::HashMap::new();
    for m in &short.marks {
        let hits = index.get(m.kind);
        let from = hits.partition_point(|&(f, _)| (f as usize) < start);
        for &(f, at) in hits[from..].iter().take_while(|(f, _)| (*f as usize) < end) {
            let file = f as usize;
            let expected = m.at as f32 * longer[file] / seconds;
            if (at as f32 - expected).abs() > 2.5 { continue; }
            let (count, _, last) = anchors.entry(file).or_insert((1, m.at, m.at));
            if m.at > *last {
                *count += 1;
                *last = m.at;
            }
        }
    }
    let mut candidates: Vec<_> = anchors.into_iter().filter_map(|(f, (count, first, last))|
        (count >= 6 && (last - first) as f32 * TICK >= seconds / 2.0).then_some((std::cmp::Reverse(count), f))).collect();
    candidates.sort_unstable();
    candidates.into_iter().take(MOST).map(|(_, f)| f).collect()
}

/// 每个起伏按时间顺序最多用一次，静音不贡献分数。只接受全程相符的录音。
fn compare_shifted(short: &Note, long: &Note) -> Option<Twin> {
    let ratio = long.song.seconds / short.song.seconds;
    let mut errors = Vec::new();
    for (i, x) in short.waves.iter().enumerate() {
        let j = (i as f32 * ratio).round() as usize;
        let y = long.waves.get(j).copied().unwrap_or(0);
        if *x != 0 || y != 0 { errors.push((*x ^ y).count_ones()); }
    }
    if errors.len() < PIECE * 2 { return None; }
    let same = |chunk: &[u32]| chunk.iter().sum::<u32>() as f32 <= chunk.len() as f32 * 32.0 * CLOSE;
    if !errors.chunks(PIECE).all(same) { return None; }
    let score = 100.0 - 200.0 * errors.iter().sum::<u32>() as f32 / (errors.len() as f32 * 32.0);
    let unmatched = errors.chunks(AROUND * 2).filter(|c| !same(c)).map(|c| c.len()).sum::<usize>();
    let share = 100.0 * (errors.len() - unmatched) as f32 / errors.len() as f32;
    let seconds = unmatched as f32 * WAVE_TICKS as f32 * TICK;
    (score >= SAME && share >= 95.0).then_some(Twin { a: 0, b: 0, score, share, gone: (seconds, seconds * ratio), speed_adjusted: true })
}

pub(crate) fn look(list: &[Candidate], volumes: &[Volume], cache: &Cache, ctl: &Control, prog: &Progress) -> Result<(Found, Vec<Twin>), Cancelled> {
    let mut notes = cache.songs(list.iter().map(|c| (c.path.as_str(), c.size, c.cache_stamp)), || ctl.is_cancelled());
    ctl.checkpoint()?;
    let todo: Vec<usize> = (0..list.len()).filter(|&i| notes[i].is_none()).collect();
    prog.start(Phase::Songs, todo.len() as u64, 0);
    let fresh: Mutex<Vec<(usize, Note)>> = Mutex::default();
    let skips: Mutex<Vec<Skip>> = Mutex::default();
    run_tasks(todo, list, volumes, VIDEO_THREADS * 2, ctl, &|i| {
        let c = &list[i];
        prog.set_current(&c.path);
        match listen(c, ctl) {
            Ok((note, info)) => {
                if info.mtime.abs_diff(c.mtime) < SAME_TIME {
                    cache.save_song(&c.path, c.size, c.cache_stamp, &note);
                }
                lock(&fresh).push((i, note));
            }
            Err(Fail::Cancelled) => return Err(Cancelled),
            Err(Fail::Reason(reason)) => lock(&skips).push(Skip { path: c.path.clone(), reason, dir: false }),
        }
        prog.done.fetch_add(1, Relaxed);
        Ok(())
    })?;
    for (i, note) in fresh.into_inner().unwrap_or_else(|e| e.into_inner()) {
        notes[i] = Some(note);
    }
    cache.touch_notes("songs", list.iter().map(|c| c.path.as_str()));

    // 从长到短排好：后面的可能在前面的里
    let of = |i: usize| notes[i].as_ref().unwrap();
    let mut ids: Vec<usize> = (0..list.len()).filter(|&i| notes[i].as_ref().is_some_and(|n| n.song.seconds >= SHORTEST)).collect();
    ids.sort_by(|&a, &b| of(b).song.seconds.total_cmp(&of(a).song.seconds).then(of(a).hash.cmp(&of(b).hash)));
    let sounds: Vec<&[Mark]> = ids.iter().map(|&i| of(i).marks.as_slice()).collect();
    let lengths: Vec<_> = ids.iter().map(|&i| of(i).song.seconds).collect();
    prog.start(Phase::Matching, ids.len() as u64, 0);
    let index = Index::new(&sounds);
    let twins: Result<Vec<Vec<Twin>>, Cancelled> = (0..ids.len())
        .into_par_iter()
        .map(|n| {
            ctl.checkpoint()?;
            let short = of(ids[n]);
            let mut out = Vec::new();
            let least = short.marks.len() * PROMISING / 100;
            for file in index.near(&short.marks, n, least).into_iter().take(MOST) {
                let long = of(ids[file as usize]);
                let album = long.song.seconds > ALBUM && short.song.seconds * 2.0 < long.song.seconds;
                if album || long.hash == short.hash {
                    continue;
                }
                let found = compare(short, long, index.hits(&short.marks, file));
                out.extend(found.map(|t| Twin { a: ids[n] as u32, b: ids[file as usize] as u32, ..t }));
            }
            for file in shifted(&index, short, &lengths[..n]) {
                ctl.checkpoint()?;
                let b = ids[file] as u32;
                if out.iter().any(|t| t.b == b && t.score >= SAME && t.share >= 95.0) { continue; }
                if let Some(twin) = compare_shifted(short, of(ids[file])) {
                    out.retain(|t| t.b != b);
                    out.push(Twin { a: ids[n] as u32, b, ..twin });
                }
            }
            prog.done.fetch_add(1, Relaxed);
            Ok(out)
        })
        .collect();
    let twins: Vec<Twin> = twins?.into_iter().flatten().collect();
    let used: HashSet<u32> = twins.iter().flat_map(|t| [t.a, t.b]).collect();
    let seen = notes
        .into_iter()
        .enumerate()
        .map(|(i, n)| {
            // 太短的没有比，不算看过；但有人和它内容相同的话，信息还是带上
            n.map(|n| Seen {
                hash: n.hash,
                sampled: n.sampled,
                links: n.links,
                identity: n.identity,
                song: used.contains(&(i as u32)).then_some(n.song),
                ..Default::default()
            })
        })
        .collect();
    Ok((Found { seen, skips: skips.into_inner().unwrap_or_else(|e| e.into_inner()), ..Default::default() }, twins))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dice(seed: u8, n: usize) -> Vec<u32> {
        let mut out = vec![0u8; n * 4];
        blake3::Hasher::new().update(&[seed]).finalize_xof().fill(&mut out);
        out.chunks(4).map(|b| u32::from_le_bytes(b.try_into().unwrap()) | 1).collect()
    }

    #[test]
    fn likeness_follows_the_waves() {
        let step = WAVE_TICKS as f32 * TICK;
        let long = dice(1, 2000);
        let parts = [Part { from: 0.0, at: 500.0 * step + 0.05, seconds: 1000.0 * step }];
        assert_eq!(likeness(&long[500..1500], &long, &parts), 100.0, "差几十毫秒也要找回来");
        assert!(likeness(&dice(2, 1000), &long, &parts) < 10.0);
        // 每个数错 4 位，就是错八分之一
        let worse: Vec<u32> = long[500..1500].iter().map(|w| w ^ 0x0101_0101).collect();
        assert!((likeness(&worse, &long, &parts) - 75.0).abs() < 0.1);
    }

    #[test]
    fn silence_is_not_missing_content() {
        let step = WAVE_TICKS as f32 * TICK;
        let mut waves = vec![0u32; 200];
        waves.extend(dice(3, 1000));
        let from = |n: usize| (0..waves.len()).map(|i| i >= n).collect::<Vec<bool>>();
        assert_eq!(left_over(&waves, &from(200)), 0.0);
        assert!((left_over(&waves, &from(700)) - 500.0 * step).abs() < 0.2);
        assert_eq!((found(&waves, &from(200)), found(&waves, &from(700))), (1.0, 0.5));
    }

    #[test]
    fn a_repeated_chorus_counts_once() {
        let part = |from: f32, at: f32, seconds: f32| Part { from, at, seconds };
        // 整首对到 147 秒为止；后面的副歌又对回前面去了
        let parts = in_order(vec![part(0.0, 3.0, 147.0), part(149.0, 86.0, 25.0), part(178.0, 115.0, 13.0)]);
        assert_eq!(parts.iter().map(|p| p.seconds).collect::<Vec<_>>(), [147.0]);
        // 中间剪掉一段的，前后两截都算
        assert_eq!(in_order(vec![part(60.0, 90.0, 50.0), part(0.0, 0.0, 60.0)]).len(), 2);
        assert!(in_order(vec![]).is_empty());
    }

    #[test]
    fn speed_correction_needs_aligned_marks_and_matching_waves() {
        let note = |seconds: f32, waves, marks| Note {
            pcm: Vec::new(),
            song: Song { seconds, ..Default::default() }, hash: [0; 32], sampled: false, links: 1, identity: None, waves, marks,
        };
        let waves = dice(11, 630);
        let ratio = 40.4_f32 / 40.0;
        let stretch = |i: usize| (i as f32 * ratio).round() as usize;
        let marks = |long| (1..10).map(|n| Mark { kind: n, at: if long { stretch(n as usize * 120) as u32 } else { n * 120 } }).collect();
        let short = note(40.0, waves.clone(), marks(false));
        let mut stretched = vec![0; 650];
        for (i, v) in waves.iter().enumerate() { stretched[stretch(i)] = *v; }
        let mut long = note(40.4, stretched, marks(true));
        let index = Index::new(&[&long.marks]);
        assert_eq!(shifted(&index, &short, &[40.4]), [0]);
        assert!(compare_shifted(&short, &long).unwrap().speed_adjusted);
        long.waves.reverse();
        assert!(compare_shifted(&short, &long).is_none());
    }

    #[test]
    fn places_without_marks_are_compared_again() {
        let step = WAVE_TICKS as f32 * TICK;
        let long = dice(4, 2000);
        // 短的：长的 300 到 1500，但第 900 到 1000 个换成了别的；记号只对上了中间一截
        let mut short = long[300..1500].to_vec();
        short[600..700].copy_from_slice(&dice(5, 100));
        let parts = [Part { from: 200.0 * step, at: 500.0 * step, seconds: 300.0 * step }];
        let (a, b) = shared(&short, &long, &parts);
        let missing = |v: &[bool]| v.iter().filter(|x| !**x).count() as i32;
        assert!((missing(&a) - 100).abs() < 12, "{}", missing(&a));
        assert!((missing(&b) - 900).abs() < 12, "{}", missing(&b));
    }
}
