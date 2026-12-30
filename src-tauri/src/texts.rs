//! 比较文档：谁的文字包含了谁的，各自有多少对方没有的字。
//!
//! 先给每份文档抽一把记号，记号有重合的才拿全文细比。细比时按连续 8 个字词找位置，
//! 向前后逐字核对，每一处文字只能用一次，避免同一条款覆盖其他几期的金额。
//! 对方在一句话中间插了字（“三千元”变成“三千五百元”），这句话就不是原来那句了，插口两边的字也算没有。

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Read;
use std::sync::Mutex;

use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::cache::Cache;
use crate::control::{Cancelled, Control, Phase, Progress};
use crate::look::{Found, Seen};
use crate::model::{Hash, Pair, Skip};
use crate::scan::{run_tasks, Candidate, SAME_TIME};
use crate::winfs::{self, handle_info, HandleInfo, Reason, Volume};
use crate::words::{self, format_of, mix, Format, TextFail, Token};

/// 一个片段有几个字词
pub const SPAN: usize = 8;
/// 比这还短的没有比较的意义
pub const SHORTEST: usize = 50;
/// 低于这个分数的不记
pub const LOWEST: f32 = 30.0;
/// 记号最少留这么多，长文档按比例少抽
const MARKS: usize = 512;
const COARSEST: u32 = 8;
/// 细比时同时留在内存里的全文，最多占这么多
const ROOM: usize = 400 * 1024 * 1024;

/// 读一份文档得到的信息，会存进缓存
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Gist {
    pub hash: Hash,
    /// 规整后的全部字词和断句。只用于合并文档比较，删除始终核对原文件的 hash。
    normalized: Hash,
    pub links: u32,
    pub identity: Option<(u64, u128)>,
    /// 多少个字（英文按单词算）；0 表示太短，不比
    pub chars: u32,
    /// 记号的疏密：每 2 的几次方个片段留一个
    level: u32,
    /// 同长文本的分段采样，只负责补充候选，不用于计算差异或分数。
    #[serde(default)]
    aligned: Vec<u16>,
    /// 短行补查用的两端指纹，独立于正文候选门槛。
    #[serde(default)]
    short_rows: Vec<u64>,
    /// 记号另外存，不放进这段文字里
    #[serde(skip)]
    pub marks: Vec<u64>,
}

fn aligned_sample(tokens: &[Token]) -> Vec<u16> {
    // 同长度使用相同位置。分段内错开取样，避免每隔几字改一处时固定踩在改动上。
    let n = tokens.len().min(64);
    (0..n).map(|i| {
        let from = i * tokens.len() / n;
        let width = (i + 1) * tokens.len() / n - from;
        let at = from + mix((i + tokens.len()) as u64) as usize % width;
        mix(tokens[at].hash) as u16
    }).collect()
}

fn normalized(tokens: &[Token]) -> Hash {
    let mut h = blake3::Hasher::new();
    // 同一摘要共用一份候选和细比结果，所以凡是影响分行的边界都要一致。
    // 纯文字的折行不参与，两句之间有无换行也不影响分行。
    let rows = has_rows(tokens) || !short_row_marks(tokens).is_empty();
    let mut buffer = [0u8; 11 * 1024];
    for block in tokens.chunks(1024) {
        for (t, dst) in block.iter().zip(buffer.chunks_exact_mut(11)) {
            dst[..8].copy_from_slice(&t.hash.to_le_bytes());
            dst[8..].copy_from_slice(&[t.ends as u8, t.table_end as u8, (rows && row_end(t)) as u8]);
        }
        h.update(&buffer[..block.len() * 11]);
    }
    *h.finalize().as_bytes()
}

/// 每个位置开始的片段的编号
pub fn spans(tokens: &[Token]) -> Vec<u64> {
    windows(tokens, SPAN)
}

fn windows(tokens: &[Token], len: usize) -> Vec<u64> {
    const BASE: u64 = 0x9E37_79B9_7F4A_7C15;
    let top = (1..len).fold(1u64, |p, _| p.wrapping_mul(BASE));
    let mut rolling = 0u64;
    let mut out = Vec::with_capacity(tokens.len());
    for (i, t) in tokens.iter().enumerate() {
        if i >= len {
            rolling = rolling.wrapping_sub(tokens[i - len].hash.wrapping_mul(top));
        }
        rolling = rolling.wrapping_mul(BASE).wrapping_add(t.hash);
        if i + 1 >= len {
            out.push(mix(rolling));
        }
    }
    out
}

fn sketch(spans: &[u64]) -> (u32, Vec<u64>) {
    let level = (spans.len() / MARKS).max(1).ilog2().min(COARSEST);
    let mut marks: Vec<u64> = spans.iter().copied().filter(|h| *h <= u64::MAX >> level).collect();
    marks.sort_unstable();
    marks.dedup();
    (level, marks)
}

fn has_rows(tokens: &[Token]) -> bool {
    tokens.iter().any(|t| t.numeric || t.table_end)
}

fn row_end(t: &Token) -> bool {
    t.line_end || t.ends
}

// 编号可以是序号或含数字的型号。仅用它找可能对应的同长行，不能把整行直接计作相同。
fn numbered_row(row: &[Token]) -> Option<u64> {
    (row.len() >= 3 && row[0].numeric).then(|| mix(row[0].hash ^ mix(row.len() as u64) ^ 0x524F57))
}

/// 每次遮住一个词。若序号、单价、总价同时存在，再用各数值分别充当行标识。
/// 用可抵消的逐项散列，避免每换一列就重读整行。
fn row_keys(row: &[Token]) -> Vec<u64> {
    if row.len() < 3 || !has_rows(row) && !short_row(row) {
        return vec![];
    }
    let part = |i: usize, t: &Token| mix(t.hash ^ mix(i as u64));
    let full = row.iter().enumerate().fold(mix(row.len() as u64), |s, (i, t)| s ^ part(i, t));
    let mut keys = Vec::new();
    let mut template = full;
    let mut count = 0;
    for (i, t) in row.iter().enumerate() {
        if t.numeric || row.len() <= SPAN || short_row(row) {
            keys.push(mix(full ^ part(i, t) ^ i as u64));
        }
        if t.numeric {
            template ^= part(i, t);
            count += 1;
        }
    }
    if count >= 3 {
        for (i, t) in row.iter().enumerate().filter(|(_, t)| t.numeric) {
            keys.push(mix(template ^ part(i, t) ^ !(i as u64)));
        }
    }
    // 材料和价格也可能同时改变，遮掉数字后没有共同模板。优先使用上面更具体的记号。
    keys.extend(numbered_row(row));
    keys
}

fn short_row(row: &[Token]) -> bool {
    (7..=16).contains(&row.len())
}

fn short_row_marks(tokens: &[Token]) -> Vec<u64> {
    let rows: Vec<_> = tokens.split_inclusive(row_end).filter(|r| short_row(r)).collect();
    // 清单或密集短句才开补查，避免正文中几个常用短语送入全文细比。
    if rows.len() < 6 || rows.iter().map(|r| r.len()).sum::<usize>() * 2 < tokens.len() {
        return Vec::new();
    }
    let mut marks = Vec::with_capacity(rows.len() * 2);
    for row in rows {
        let mid = row.len() / 2;
        for (side, part) in [&row[..mid], &row[mid..]].into_iter().enumerate() {
            let seed = mix((2 * row.len() + side) as u64);
            marks.push(part.iter().fold(seed, |h, t| mix(h.rotate_left(7) ^ t.hash)));
        }
    }
    marks.sort_unstable();
    marks.dedup();
    marks.truncate(MARKS);
    marks
}

/// 正文沿用细比的八词窗口，避免长文仅凭大量常用四字短语进入全文核验。
/// 报价、条款中的密集修改另用下方的分行、编号和数值模板定位。
/// 长文另取每个最短可查区间中的最小记号。这样即使全局抽样没有抽到短条款，
/// 完整嵌入的条款也会在两边产生一致的局部记号，无需把长文的所有片段留在缓存。
fn candidate_marks(tokens: &[Token]) -> (u32, Vec<u64>) {
    const SEED: usize = SPAN;
    const WIDTH: usize = SHORTEST - SEED + 1;
    let mut ids = windows(tokens, SEED);
    // 重复模板的共同文字去重后可能只剩十几个记号。按出现次数编号，
    // 同一行出现一百次的两份报价仍会有一百个共同记号。
    let mut rows = Vec::new();
    for row in tokens.split_inclusive(row_end) {
        if row.len() < 3 || !has_rows(row) && !short_row(row) { continue; }
        if let Some(id) = numbered_row(row) {
            // 相别、材料列与金额一起变化时，仍可按编号和两端定位。
            rows.push(id);
            rows.push(mix(id.rotate_left(7) ^ row.last().unwrap().hash));
        }
        // 句号、分号也能分隔付款条款。短行分三段留记号，改了材料或状态仍有两段可定位。
        if row.len() <= SPAN {
            for i in 0..3 {
                let part = &row[i * row.len() / 3..(i + 1) * row.len() / 3];
                rows.push(part.iter().fold(17 + i as u64, |s, t| mix(s.rotate_left(7) ^ t.hash)));
            }
        }
        // 遮住数值的模板能召回单价和总价同时变化的整行。长句分段取，避免仅有的记号被抽掉。
        for part in row.chunks(SPAN) {
            rows.push(part.iter().fold(41u64, |s, t| mix(s.rotate_left(7) ^ if t.numeric { 0 } else { t.hash })));
        }
    }
    rows.sort_unstable();
    for group in rows.chunk_by(|a, b| a == b) {
        ids.extend((0..group.len()).map(|n| mix(group[0] ^ n as u64)));
    }
    drop(rows);
    let (level, mut marks) = sketch(&ids);
    if level == 0 { return (level, marks); }
    let mut queue = VecDeque::<usize>::with_capacity(WIDTH);
    let mut previous = None;
    for (i, &id) in ids.iter().enumerate() {
        if queue.front().is_some_and(|&start| start + WIDTH <= i) { queue.pop_front(); }
        while queue.back().is_some_and(|&j| ids[j] >= id) { queue.pop_back(); }
        queue.push_back(i);
        if i + 1 >= WIDTH {
            let minimum = ids[queue[0]];
            if previous != Some(minimum) && minimum > u64::MAX >> level { marks.push(minimum); }
            previous = Some(minimum);
        }
    }
    marks.sort_unstable();
    marks.dedup();
    (level, marks)
}

/// 可能有不少相同文字的，两两一对
fn candidates(gists: &[&Gist], ctl: &Control) -> Result<(Vec<(u32, u32)>, bool), Cancelled> {
    let mut all: Vec<(u64, u32)> =
        gists.iter().enumerate().flat_map(|(i, g)| g.marks.iter().map(move |&m| (m, i as u32))).collect();
    all.par_sort_unstable();
    // 模板常有上百个片段指向同一批文件。相同名单只展开一次，计数仍按片段数累加。
    let mut postings = HashMap::<Vec<u32>, u32>::new();
    for (n, group) in all.chunk_by(|a, b| a.0 == b.0).enumerate() {
        if n % 4096 == 0 {
            ctl.checkpoint()?;
        }
        if group.len() >= 2 {
            *postings.entry(group.iter().map(|p| p.1).collect()).or_default() += 1;
        }
    }
    drop(all);
    // 一般规模完整展开，不再截掉名单尾部或限制每份文档的候选数。
    // 只有极密集的索引才按内存预算稀疏化。每份仍对比两端代表和邻近项，并通知界面。
    let mut shared = HashMap::<(u32, u32), u32>::new();
    let mut limited = false;
    let mut lists: Vec<_> = postings.into_iter().collect();
    lists.sort_unstable_by(|(a, _), (b, _)| b.len().cmp(&a.len()).then(a.cmp(b)));
    let budget = ROOM / 256;
    for (n, (group, count)) in lists.into_iter().enumerate() {
        if n % 512 == 0 { ctl.checkpoint()?; }
        let dense = group.len().saturating_mul(group.len() - 1) / 2 > budget || shared.len() >= budget;
        limited |= dense && group.len() > 4;
        for (i, &a) in group.iter().enumerate() {
            if i % 256 == 0 { ctl.checkpoint()?; }
            let rest = &group[i + 1..];
            if dense && i != 0 && rest.len() > 2 {
                *shared.entry((a, rest[0])).or_default() += count;
                *shared.entry((a, *rest.last().unwrap())).or_default() += count;
            } else {
                for &b in rest {
                    *shared.entry((a, b)).or_default() += count;
                }
            }
        }
    }
    let mut near: Vec<_> = shared
        .into_iter()
        .filter_map(|((a, b), n)| {
            let (x, y) = (gists[a as usize], gists[b as usize]);
            // 两类记号都参与了共同数 n。分母也要计入局部最小值，否则长文的
            // 抽样间隔越大，越容易把几个常用短语当成全文相似。两边抽样密度
            // 不同时只计双方都有机会保留的区间，短文包含在长文中仍按短文判断。
            let limit = u64::MAX >> x.level.max(y.level);
            let upper = u64::MAX >> x.level.min(y.level);
            let count = |g: &Gist| {
                if limit == upper { return g.marks.len(); }
                g.marks.partition_point(|m| *m <= limit)
                    + (g.marks.len() - g.marks.partition_point(|m| *m <= upper))
            };
            let available = count(x).min(count(y));
            // 短条款在长文抽样密度下可能只分到一个局部最小值，仍送去逐字核实。
            (available <= 1 || n >= 2 && n as f32 >= 0.15 * available as f32).then_some((a, b))
        })
        .collect();
    // 等长文档的原位比对还能发现连续相同文字不足八词的密集修订。
    // 只在相同字数桶内补充。最终仍按 covered 逐词核实，不能用抽样估算缺字。
    let mut lengths: HashMap<u32, Vec<usize>> = HashMap::new();
    for (i, g) in gists.iter().enumerate() {
        if g.aligned.is_empty() { continue; }
        let bucket = lengths.entry(g.chars).or_default();
        for (k, &j) in bucket.iter().enumerate() {
            if k % 1024 == 0 { ctl.checkpoint()?; }
            if near.len() >= budget { limited = true; break; }
            let matches = g.aligned.iter().zip(&gists[j].aligned).filter(|(x, y)| x == y).count();
            if matches * 4 >= g.aligned.len() { near.push((j as u32, i as u32)); }
        }
        bucket.push(i);
    }
    // 短行补查先按两个有重合的半行建立候选，再要求有足够比例的共同半行。
    // 只对相近长度的清单展开，正文内嵌条款仍交给原有的局部最小值索引。
    let mut row_index = HashMap::<u64, Vec<usize>>::new();
    for (i, g) in gists.iter().enumerate() {
        if g.short_rows.len() < 4 { continue; }
        ctl.checkpoint()?;
        let mut counts = HashMap::<usize, usize>::new();
        for &key in &g.short_rows {
            let previous = row_index.entry(key).or_default();
            for &j in previous.iter() {
                let other = gists[j];
                if g.chars.max(other.chars) - g.chars.min(other.chars) <= (g.chars.min(other.chars) / 4).max(16) {
                    *counts.entry(j).or_default() += 1;
                }
            }
            previous.push(i);
        }
        for (j, count) in counts {
            if count >= 4 && count * 3 >= g.short_rows.len().min(gists[j].short_rows.len()) {
                if near.len() >= budget { limited = true; break; }
                near.push((j as u32, i as u32));
            }
        }
    }
    near.sort_unstable();
    near.dedup();
    Ok((near, limited))
}

/// 全文的片段，按编号排好，带着各自的位置
pub struct Sheet {
    /// 每个字后面是不是句末
    ends: Vec<bool>,
    words: Vec<u64>,
    spans: Vec<(u64, u32)>,
    rows: Vec<(std::ops::Range<usize>, Vec<u64>)>,
}

impl Sheet {
    pub fn new(tokens: &[Token]) -> Sheet {
        let mut spans: Vec<(u64, u32)> = spans(tokens).into_iter().zip(0..).collect();
        spans.sort_unstable();
        let mut rows = Vec::new();
        let mut first = 0;
        if has_rows(tokens) || !short_row_marks(tokens).is_empty() {
            for row in tokens.split_inclusive(row_end) {
                rows.push((first..first + row.len(), row_keys(row)));
                first += row.len();
            }
        }
        Sheet { ends: tokens.iter().map(|t| t.ends || t.table_end).collect(), words: tokens.iter().map(|t| t.hash).collect(), spans, rows }
    }
}

// 优先配完全相同的行。剩下的要求同长且过半字词原位相同，逐词核对，每行只配一次。
fn table_coverage(a: &Sheet, b: &Sheet) -> (Vec<bool>, Vec<bool>) {
    let (mut left, mut right) = (vec![false; a.words.len()], vec![false; b.words.len()]);
    let mut exact: HashMap<&[u64], VecDeque<usize>> = HashMap::new();
    let mut by_key = HashMap::<u64, (usize, VecDeque<usize>)>::new();
    let mut used = vec![false; b.rows.len()];
    for (i, (row, keys)) in b.rows.iter().enumerate() {
        exact.entry(&b.words[row.clone()]).or_default().push_back(i);
        for &k in keys { by_key.entry(k).or_default().1.push_back(i); }
    }
    for (row, keys) in &a.rows {
        for k in keys {
            if let Some((count, _)) = by_key.get_mut(k) { *count += 1; }
        }
        if let Some(i) = exact.get_mut(&a.words[row.clone()]).and_then(VecDeque::pop_front) {
            used[i] = true;
            left[row.clone()].fill(true);
            right[b.rows[i].0.clone()].fill(true);
        }
    }
    for (row, keys) in &a.rows {
        if left[row.start] { continue; }
        for key in keys {
            let Some((count, matches)) = by_key.get_mut(key) else { continue };
            // 同一数量可能出现在每一行，不能充当序号抢走另一条记录。
            let unique = *count == 1 && matches.len() == 1;
            while matches.front().is_some_and(|&i| used[i]) { matches.pop_front(); }
            let Some(i) = matches.pop_front() else { continue };
            let other = &b.rows[i].0;
            if row.len() != other.len() { continue; }
            let pairs = row.clone().zip(other.clone());
            let changes = pairs.clone().filter(|&(p, q)| a.words[p] != b.words[q]).count();
            if changes * 2 >= row.len() || changes > 1 && !unique { continue; }
            used[i] = true;
            for (p, q) in pairs {
                left[p] = a.words[p] == b.words[q];
                right[q] = left[p];
            }
            break;
        }
    }
    (left, right)
}

/// 0 未匹配，1 匹配段开头，2 匹配段内部。
fn mark(marks: &mut [u8]) {
    if let Some((first, rest)) = marks.split_first_mut() {
        *first = 1;
        rest.fill(2);
    }
}

fn finish(marks: &[u8], ends: &[bool]) -> Vec<bool> {
    let mut out: Vec<_> = marks.iter().map(|&m| m != 0).collect();
    for i in 1..marks.len() {
        // 两段在这里相接，在另一份里却不连续；句中插字时标明插口。
        if marks[i] == 1 && marks[i - 1] != 0 && !ends[i - 1] {
            (out[i - 1], out[i]) = (false, false);
        }
    }
    out
}

/// 每个片段在两份文档内各取一次。先用带有上下文的唯一片段定位，
/// 再配剩余的重复片段；挪过位置的整章一样能找到。
pub fn covered(a: &Sheet, b: &Sheet) -> (Vec<bool>, Vec<bool>) {
    let (x, y) = (&a.words, &b.words);
    let (mut left, mut right) = (vec![0; x.len()], vec![0; y.len()]);
    let short = x.len().min(y.len());
    let mut head = x.iter().zip(y).take_while(|(p, q)| p == q).count();
    let tail = if head == short { 0 } else { x.iter().rev().zip(y.iter().rev()).take_while(|(p, q)| p == q).count() };
    // “第 3 章”到末尾完整出现在另一份里时，开头的“第”不能和“第 1 章”先配上。
    head = head.min(short - tail);
    // 常见的单处增删、改字。首尾即使不足八字也能准确定位。
    if short - head - tail <= 1 {
        mark(&mut left[..head]);
        mark(&mut right[..head]);
        mark(&mut left[x.len() - tail..]);
        mark(&mut right[y.len() - tail..]);
        return (finish(&left, &a.ends), finish(&right, &b.ends));
    }
    for repeated in [false, true] {
        let mut aa = a.spans.chunk_by(|p, q| p.0 == q.0).peekable();
        let mut bb = b.spans.chunk_by(|p, q| p.0 == q.0).peekable();
        while let (Some(&u), Some(&v)) = (aa.peek(), bb.peek()) {
            if u[0].0 <= v[0].0 {
                aa.next();
            }
            if u[0].0 >= v[0].0 {
                bb.next();
            }
            if u[0].0 != v[0].0 || (u.len() > 1 || v.len() > 1) != repeated {
                continue;
            }
            let mut other = v.iter().map(|p| p.1 as usize);
            for (_, pos) in u {
                let mut i = *pos as usize;
                if !left[i..i + SPAN].iter().all(|&m| m == 0) {
                    continue;
                }
                let Some(mut j) = other.find(|&j| right[j..j + SPAN].iter().all(|&m| m == 0)) else { break };
                if x[i..i + SPAN] != y[j..j + SPAN] {
                    continue;
                }
                let (mut end_i, mut end_j) = (i + SPAN, j + SPAN);
                while i != 0 && j != 0 && left[i - 1] == 0 && right[j - 1] == 0 && x[i - 1] == y[j - 1] {
                    i -= 1;
                    j -= 1;
                }
                while end_i < x.len() && end_j < y.len() && left[end_i] == 0 && right[end_j] == 0 && x[end_i] == y[end_j] {
                    end_i += 1;
                    end_j += 1;
                }
                mark(&mut left[i..end_i]);
                mark(&mut right[j..end_j]);
            }
        }
    }
    let (left, right) = (finish(&left, &a.ends), finish(&right, &b.ends));
    if x.len() != y.len() && !a.rows.is_empty() && !b.rows.is_empty() {
        let (l, r) = table_coverage(a, b);
        let count = |v: &[bool]| v.iter().filter(|&&x| x).count();
        if count(&l) > count(&left) && count(&r) > count(&right) {
            return (l, r);
        }
    }
    // 等长表格的数值密集变化，或两处改字之间不足八个词，会令共同短语无法定位。
    // 只在逐位置精确相同的字词占多数、且两边都比片段法覆盖得更多时采用这一对齐。
    // 仍优先保留片段法找到的整章移动或句中插入。
    if x.len() == y.len() {
        let matches = x.iter().zip(y).filter(|(p, q)| p == q).count();
        if matches * 2 > x.len()
            && matches > left.iter().filter(|&&v| v).count()
            && matches > right.iter().filter(|&&v| v).count() {
            let common: Vec<_> = x.iter().zip(y).map(|(p, q)| p == q).collect();
            return (common.clone(), common);
        }
    }
    (left, right)
}

/// 两边各有多少字是对方没有的
fn missing(a: &Sheet, b: &Sheet) -> (u32, u32) {
    let (x, y) = covered(a, b);
    let count = |c: &[bool]| c.iter().filter(|c| !**c).count() as u32;
    (count(&x), count(&y))
}

/// 多像：短的（或者说重合得更多的）那份，有百分之几在对方里也有
pub fn score(chars: (u32, u32), missing: (u32, u32)) -> f32 {
    let part = |all: u32, gone: u32| 100.0 * (all.saturating_sub(gone)) as f32 / all.max(1) as f32;
    part(chars.0, missing.0).max(part(chars.1, missing.1))
}

/// 打开一份文档，取出文字
pub fn open(path: &str, ctl: &Control) -> Result<(String, Hash, HandleInfo), TextFail> {
    let io = |e: std::io::Error| TextFail::Reason(Reason::of(&e));
    let name = path.rsplit('\\').next().unwrap_or(path);
    let format = format_of(name).ok_or(TextFail::Reason(Reason::NoText))?;
    let mut file = winfs::open_for_scan(path).map_err(io)?;
    let before = handle_info(&file).map_err(io)?;
    if before.size > if format == Format::Plain { words::LARGEST_TEXT } else { words::LARGEST_FILE } {
        return Err(TextFail::Reason(Reason::TooLong));
    }
    let mut bytes = Vec::with_capacity(before.size as usize);
    file.read_to_end(&mut bytes).map_err(io)?;
    let after = handle_info(&file).map_err(io)?;
    if after.size != before.size || after.mtime != before.mtime || bytes.len() as u64 != before.size {
        return Err(TextFail::Reason(Reason::Changed));
    }
    drop(file);
    // 窗口里每个副本都读自己的内容。扩展名被改过的 DOCX/PDF 按实际容器解码。
    let format = if bytes.starts_with(b"PK\x03\x04") {
        Format::Word
    } else if bytes.starts_with(b"%PDF-") {
        Format::Pdf
    } else if format == Format::OldWord {
        return Err(TextFail::Reason(Reason::OldWord));
    } else {
        format
    };
    let hash = *blake3::hash(&bytes).as_bytes();
    Ok((words::read(bytes, format, ctl)?, hash, before))
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// 读文档的主要工夫花在处理器上，不能比核心数开得更多
fn threads() -> usize {
    std::thread::available_parallelism().map_or(4, |n| n.get()).min(12)
}

pub(crate) fn look(list: &[Candidate], volumes: &[Volume], cache: &Cache, ctl: &Control, prog: &Progress) -> Result<Found, Cancelled> {
    let known = cache.gists(list.iter().map(|c| (c.path.as_str(), c.size, c.cache_stamp)), || ctl.is_cancelled());
    ctl.checkpoint()?;
    let todo: Vec<usize> = (0..list.len()).filter(|&i| known[i].is_none()).collect();
    prog.start(Phase::Documents, todo.len() as u64, todo.iter().map(|&i| list[i].size).sum());
    let fresh: Mutex<Vec<(usize, Gist)>> = Mutex::default();
    let skips: Mutex<Vec<Skip>> = Mutex::default();
    run_tasks(todo, list, volumes, threads(), ctl, &|i| {
        let c = &list[i];
        prog.set_current(&c.path);
        match open(&c.path, ctl) {
            Ok((text, hash, info)) => {
                let tokens = words::tokens(&text);
                let long = tokens.len() >= SHORTEST;
                let (level, marks) = if long { candidate_marks(&tokens) } else { (0, vec![]) };
                let gist = Gist {
                    hash,
                    aligned: if long { aligned_sample(&tokens) } else { Vec::new() },
                    normalized: normalized(&tokens),
                    short_rows: if long { short_row_marks(&tokens) } else { Vec::new() },
                    links: info.links,
                    identity: info.identity.map(|i| (i.volume, i.id)),
                    chars: if long { tokens.len() as u32 } else { 0 },
                    level,
                    marks,
                };
                if tokens.is_empty() && info.size > 1024 && format_of(&c.path) == Some(Format::Pdf) {
                    lock(&skips).push(Skip { path: c.path.clone(), reason: Reason::NoText, dir: false });
                } else {
                    if c.cache_stamp != 0 && info.mtime.abs_diff(c.mtime) < SAME_TIME && info.size == c.size {
                        cache.save_gist(&c.path, c.size, c.cache_stamp, &gist);
                    }
                    lock(&fresh).push((i, gist));
                }
            }
            Err(TextFail::Cancelled) => return Err(Cancelled),
            Err(TextFail::Reason(reason)) => lock(&skips).push(Skip { path: c.path.clone(), reason, dir: false }),
        }
        prog.done_bytes.fetch_add(c.size, std::sync::atomic::Ordering::Relaxed);
        prog.done.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    })?;
    let mut gists = known;
    for (i, gist) in fresh.into_inner().unwrap_or_else(|e| e.into_inner()) {
        gists[i] = Some(gist);
    }
    cache.touch_gists(list.iter().filter(|c| c.cache_stamp != 0).map(|c| c.path.as_str()));

    prog.start(Phase::Matching, 0, 0);
    // 相同正文无需竞争候选名额。每种正文只取一份参与细比，保留全部文件编号供分组。
    let mut same: HashMap<Hash, Vec<u32>> = HashMap::new();
    for (i, g) in gists.iter().enumerate() {
        if let Some(g) = g.as_ref().filter(|g| g.chars > 0) {
            same.entry(g.normalized).or_default().push(i as u32);
        }
    }
    let mut ids: Vec<_> = same.values().map(|g| g[0]).collect();
    ids.sort_unstable();
    let mut normalized: Vec<_> = same.into_values().filter(|g| g.len() > 1).collect();
    normalized.sort_unstable_by_key(|g| g[0]);
    let of = |id: u32| gists[id as usize].as_ref().unwrap();
    let (selected, limited) = candidates(&ids.iter().map(|&i| of(i)).collect::<Vec<_>>(), ctl)?;
    let mut near: Vec<(u32, u32)> = selected
        .into_iter()
        .map(|(a, b)| (ids[a as usize], ids[b as usize]))
        .filter(|&(a, b)| of(a).hash != of(b).hash)
        .collect();
    near.sort_unstable();
    let old = cache.overlaps(near.iter().map(|&(a, b)| (&of(a).hash, &of(b).hash)));
    let mut found: Vec<(u32, u32, (u32, u32))> = Vec::new();
    let mut left: Vec<(u32, u32)> = Vec::new();
    for (&(a, b), gone) in near.iter().zip(old) {
        match gone {
            Some(gone) => found.push((a, b, gone)),
            None => left.push((a, b)),
        }
    }

    // 长短文档的细比成本相差很大。按本轮需要核对的两侧文件大小加权。
    let work = |a: u32, b: u32| list[a as usize].size + list[b as usize].size;
    prog.start(Phase::Matching, left.len() as u64, left.iter().map(|&(a,b)| work(a,b)).sum());
    let weight = |id: u32| of(id).chars as usize * (std::mem::size_of::<(u64, u32)>() + 16);
    let mut sheets: HashMap<u32, Sheet> = HashMap::new();
    let mut rest = left.as_slice();
    while !rest.is_empty() {
        // 一批只读内存放得下的那么多；按顺序排过，前后两批常有共用的
        let mut need = HashSet::new();
        let (mut take, mut used) = (0, 0);
        for &(a, b) in rest {
            let more: usize = [a, b].into_iter().filter(|id| !need.contains(id)).map(weight).sum();
            if take > 0 && used + more > ROOM {
                break;
            }
            used += more;
            need.extend([a, b]);
            take += 1;
        }
        let (now, later) = rest.split_at(take);
        rest = later;
        sheets.retain(|id, _| need.contains(id));
        let mut need: Vec<_> = need.into_iter().filter(|id| !sheets.contains_key(id)).collect();
        need.sort_unstable();
        let targets: Vec<Candidate> = need.iter().map(|&id| list[id as usize].clone()).collect();
        let loaded: Mutex<Vec<(u32, Sheet)>> = Mutex::default();
        run_tasks((0..targets.len()).collect(), &targets, volumes, threads(), ctl, &|n| {
            prog.set_current(&targets[n].path);
            match open(&targets[n].path, ctl) {
                Err(TextFail::Cancelled) => return Err(Cancelled),
                // 刚刚还不是这个内容，这一对就不比了
                Ok((text, hash, _)) if hash == of(need[n]).hash => {
                    lock(&loaded).push((need[n], Sheet::new(&words::tokens(&text))));
                }
                _ => {}
            }
            Ok(())
        })?;
        sheets.extend(loaded.into_inner().unwrap_or_else(|e| e.into_inner()));
        let compared: Result<Vec<_>, Cancelled> = now
            .par_iter()
            .map(|&(a, b)| {
                ctl.checkpoint()?;
                let gone = sheets.get(&a).zip(sheets.get(&b)).map(|(x, y)| missing(x, y));
                prog.done_bytes.fetch_add(work(a, b), std::sync::atomic::Ordering::Relaxed);
                prog.done.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Ok(gone.map(|gone| (a, b, gone)))
            })
            .collect();
        let compared: Vec<_> = compared?.into_iter().flatten().collect();
        cache.save_overlaps(compared.iter().map(|&(a, b, gone)| (&of(a).hash, &of(b).hash, gone)));
        found.extend(compared);
    }

    let mut pairs: Vec<Pair> = found
        .into_iter()
        .map(|(a, b, gone)| Pair { a, b, score: score((of(a).chars, of(b).chars), gone), missing: Some(gone), differing_frames: 0 })
        .filter(|p| p.score >= LOWEST)
        .collect();
    pairs.sort_unstable_by_key(|p| (p.a, p.b));
    let seen = gists
        .into_iter()
        .map(|g| {
            g.map(|g| Seen {
                hash: g.hash,
                sampled: false,
                links: g.links,
                identity: g.identity,
                chars: (g.chars > 0).then_some(g.chars),
                ..Default::default()
            })
        })
        .collect();
    Ok(Found { seen, pairs, normalized, limited, skips: skips.into_inner().unwrap_or_else(|e| e.into_inner()) })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 不重样的字
    fn line(from: u32, len: u32) -> String {
        (from..from + len).map(|i| char::from_u32(0x4E00 + i * 7 % 19_000).unwrap()).collect()
    }
    fn gone(a: &str, b: &str) -> (u32, u32) {
        missing(&Sheet::new(&words::tokens(a)), &Sheet::new(&words::tokens(b)))
    }

    #[test]
    fn missing_words_are_counted_one_by_one() {
        let (x, y, z) = (line(0, 100), line(200, 100), line(400, 100));
        assert_eq!(gone(&x, &x), (0, 0));
        assert_eq!(gone(&format!("{x}。{y}"), &format!("{x}{y}\n{z}")), (0, 100));
        // 中间少了一段、顺序不同，都算“有”
        assert_eq!(gone(&format!("{x}。{z}"), &format!("{x}{y}{z}")), (0, 100));
        assert_eq!(gone(&format!("{z}。{x}"), &format!("{x}{y}{z}")), (0, 100));
        // 两句之间插了东西不算；一句话中间插了字，这句话就变了
        let sentence = |price: &str| format!("{x}。每月租金为人民币{price}元整，乙方应当在每月五日之前付清。{y}");
        assert_eq!(gone(&sentence("三千"), &sentence("三千五百")), (2, 2));
        assert_eq!(gone("Please pay the total amount within thirty days. The goods will be sent to the front door of the house.", "Please pay the total amount within thirty days. Thanks. The goods will be sent to the front door of the house."), (0, 1));
        // 改了一个字，就是差一个字
        let changed = x.replacen(x.chars().nth(50).unwrap(), "龘", 1);
        assert_eq!(gone(&x, &changed), (1, 1));
        assert_eq!(gone(&x, &y), (100, 100));
        assert_eq!(score((100, 200), (0, 100)), 100.0);
    }

    #[test]
    fn repeated_quotes_survive_sampling_and_insertions() {
        let compare = |a: &str, b: &str, expected| {
            let gist = |text: &str| {
                let tokens = words::tokens(text);
                let (level, marks) = candidate_marks(&tokens);
                Gist { hash: [0; 32], short_rows: vec![], normalized: normalized(&tokens), aligned: vec![], links: 1, identity: None, chars: tokens.len() as u32, level, marks }
            };
            assert_eq!(candidates(&[&gist(a), &gist(b)], &Control::default()).unwrap(), (vec![(0, 1)], false));
            assert_eq!(gone(a, b), expected);
            assert_eq!(gone(b, a), (expected.1, expected.0));
        };
        for count in [30, 100, 300] {
            let row = |material, base: u32| (1..=count).map(|n| format!("K{n}\t{material}\t电缆\t{}\t元\n", base+n)).collect::<String>();
            compare(&row("铝", 1000), &row("铜", 4000), (2*count, 2*count));
            let phase = |value, base: u32| (1..=count).map(|n| format!("YJV{n}\t{value}\t相\t{}\t元\n", base+n)).collect::<String>();
            compare(&phase("B", 1000), &phase("A", 4000), (2*count, 2*count));
            let bill = |material, base: u32| (1..=count).map(|n| format!("{n}\t电缆\t{material}\t米\t2\t{}\t{}\t元\n", base+n, (base+n)*2)).collect::<String>();
            let inserted = bill("铜", 4000).replace("\n11\t电缆", "\nX1\t铜排\t铜\t米\t3\t5000\t15000\t元\n11\t电缆");
            compare(&bill("铝", 1000), &inserted, (3*count, 3*count+9));
            for suffix in ["元整。", "元整，须按施工进度节点足额支付给甲方，未经签字不得变更。"] {
                let text = |base: u32| (1..=count).map(|n| format!("本期应付工程合同含税金额人民币{}{suffix}\n", base+n)).collect::<String>();
                compare(&text(1000), &text(4000), (count, count));
            }
        }
        for sep in ["\t", " ", " | "] {
            for pos in 0..=2 {
                let quote = |base: u32, insert| {
                    let mut rows = (1..=30).map(|n| {
                        let mut row = vec![n.to_string(), "电缆".to_string()];
                        row.insert(pos, (base+n).to_string());
                        row.join(sep)
                    }).collect::<Vec<_>>();
                    if insert { rows.insert(11, ["31", "熔断器", "5001"].join(sep)); }
                    rows.join("\n")
                };
                compare(&quote(1000, false), &quote(4000, false), (30, 30));
                compare(&quote(1000, false), &quote(4000, true), (30, 35));
            }
        }
        let quote = |base: u32| (1..=30).map(|n| format!("{n}\t电缆\t{}\t元\n", base+n)).collect::<String>();
        compare(&quote(1000), &quote(4000).replace("12\t电缆", "31\t熔断器\t5001\n12\t电缆"), (30, 35));
        for delimiter in ["\n", "；", "。"] {
            for separator in ["\t", " ", " | "] {
                let rows = |item: &str| (1..=100).map(|n| format!("{n}{separator}电缆{separator}{item}{separator}米{delimiter}")).collect::<String>();
                compare(&rows("铝"), &rows("铜"), (100, 100));
                let state = |value: &str| (1..=100).map(|n| format!("{n}{separator}合闸{separator}{value}{delimiter}")).collect::<String>();
                compare(&state("否"), &state("是"), (100, 100));
            }
        }
        let bill = |base: u32| (1..=100).map(|n| format!("{n}\t电缆\t米\t2\t{}\t{}\n", base+n, 2*(base+n))).collect::<String>();
        compare(&bill(1000), &bill(4000).replace("12\t电缆", "101\t铜排\t米\t3\t5001\t15003\n12\t电缆"), (200, 207));
        compare(&bill(1000), &bill(4000).replace("12\t电缆", "101\t电缆\t米\t2\t5001\t10002\n12\t电缆"), (200, 207));
    }

    #[test]
    fn equivalent_payment_paragraphs_have_the_same_candidates() {
        let contract = |amount: u32, newline: &str| (1..=300).map(|n|
            format!("为保证工程质量，交工验收时采购方按合同支付尾款，实际付款额度为{}元。{newline}", amount + n)
        ).collect::<String>();
        let a = words::tokens(&contract(1000, ""));
        let b = words::tokens(&contract(1000, "\n"));
        assert_eq!(normalized(&a), normalized(&b));
        assert_eq!(candidate_marks(&a), candidate_marks(&b));
        let gist = |tokens: &[Token]| {
            let (level, marks) = candidate_marks(tokens);
            Gist { hash: [0; 32], short_rows: vec![], normalized: normalized(tokens), aligned: vec![], links: 1, identity: None, chars: tokens.len() as u32, level, marks }
        };
        let c = words::tokens(&contract(4000, "\n"));
        assert_eq!(candidates(&[&gist(&a), &gist(&c)], &Control::default()).unwrap(), (vec![(0, 1)], false));
        assert_eq!(missing(&Sheet::new(&a), &Sheet::new(&c)), (300, 300));
    }

    #[test]
    fn long_prose_separates_common_phrases_but_keeps_containment_and_dense_edits() {
        let gist = |text: &str| {
            let tokens = words::tokens(text);
            let (level, marks) = candidate_marks(&tokens);
            Gist { hash: [0; 32], short_rows: vec![], normalized: normalized(&tokens), aligned: aligned_sample(&tokens),
                links: 1, identity: None, chars: tokens.len() as u32, level, marks }
        };
        let a = line(0, 12000);
        let b: String = a.chars().enumerate().map(|(i,c)| if i % 7 == 2 { '龘' } else { c }).collect();
        let clause = line(3000, 3200);
        let matches = |x: &str, y: &str| candidates(&[&gist(x), &gist(y)], &Control::default()).unwrap().0;
        assert_eq!(matches(&a, &b), [(0, 1)]);
        assert_eq!(gone(&a, &b), (1714, 1714));
        assert_eq!(matches(&clause, &a), [(0, 1)]);
        let mixed = |base| (0..4000).map(|i| format!("{}{}",line(i * 4, 4),line(base + i * 4, 4))).collect::<String>();
        let (x, y) = (mixed(1), mixed(2));
        // 一半原位相同的两篇等长文本会触发保守的同长补查，细比必须全部判为不同。
        assert_eq!(gone(&x, &y), (32000, 32000));
        // 将原位补查单独隔离，验证普通短语不再令正文索引本身产生候选。
        let (mut gx, mut gy) = (gist(&x), gist(&y));
        gx.aligned.clear();
        gy.aligned.clear();
        assert!(candidates(&[&gx, &gy], &Control::default()).unwrap().0.is_empty());
        assert!(matches(&x, &format!("{y}末")).is_empty());
    }

    #[test]
    fn dense_short_rows_with_an_added_line_are_found() {
        for length in [6, 7, 8] {
            let doc = |phase| (0..30).map(|i| format!("{}{phase}。", line(i * length, length))).collect::<String>();
            let a = doc('甲');
            let b = doc('乙') + "补充说明。";
            let gist = |text: &str| {
                let tokens = words::tokens(text);
                let (level, marks) = candidate_marks(&tokens);
                Gist { hash: [0; 32], short_rows: short_row_marks(&tokens), normalized: normalized(&tokens),
                    aligned: aligned_sample(&tokens), links: 1, identity: None, chars: tokens.len() as u32, level, marks }
            };
            assert_eq!(candidates(&[&gist(&a), &gist(&b)], &Control::default()).unwrap().0, [(0, 1)]);
            assert_eq!(gone(&a, &b), (30, 34));
            assert_eq!(gone(&b, &a), (34, 30));
        }
    }

    #[test]
    fn short_piece_inside_a_long_text_is_a_candidate() {
        let gist = |text: &str| {
            let tokens = words::tokens(text);
            let (level, marks) = sketch(&spans(&tokens));
            Gist { hash: [0; 32], short_rows: vec![], normalized: normalized(&tokens), aligned: vec![], links: 1, identity: None, chars: tokens.len() as u32, level, marks }
        };
        // 二十万字里的三千字
        let numbers = |from: u32, to: u32| (from..to).map(|i| format!("w{i} ")).collect::<String>();
        let (long, part, other) = (gist(&numbers(0, 200_000)), gist(&numbers(70_000, 73_000)), gist(&numbers(300_000, 303_000)));
        assert!(long.level > part.level && long.marks.len() < 2000);
        assert_eq!(candidates(&[&long, &part, &other], &Control::default()).unwrap(), (vec![(0, 1)], false));
    }
}
