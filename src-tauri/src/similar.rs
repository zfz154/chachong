//! 比较两幅画面像不像。先用 255 位的“指纹”快速挑出可能像的，再把画面切成小块逐块对。
//!
//! 只看缩小后的画面，所以改过尺寸、压缩过、换过格式的都认得出；
//! 裁掉一大块、转了方向或左右翻转的认不出。

use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::control::{Cancelled, Control};

/// 画面都拉伸成这么大再比
pub const SIDE: usize = 128;
const BLOCK: usize = 16;
const BLOCKS: usize = SIDE / BLOCK;
const COLOR: usize = 16;
/// 每个小块允许错开这么多：连拍时手会晃
const SHIFT: isize = 4;
/// 指纹差这么多位以内才值得细比
const FAR: u32 = 92;
/// 翻转、转了方向的，指纹差这么多位以内才算
const TURNED: u32 = 72;
/// 明暗变化比这还小的画面（纯色、全黑）没有可比的东西
const PLAIN: f32 = 4.0;
/// 一张图最多和这么多张细比，免得几千张几乎一样的截图没完没了
const MOST: usize = 200;
/// 低于这个分数的不记下来；界面上最宽松的一档不能低于它
pub const LOWEST: f32 = 70.0;

/// 一幅画面的指纹
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct Mark {
    bits: [u64; 4],
    /// 明暗变化有多大
    spread: f32,
}

impl Mark {
    pub fn plain(&self) -> bool {
        self.spread < PLAIN
    }

    fn distance(&self, other: &Mark) -> u32 {
        self.bits.iter().zip(&other.bits).map(|(a, b)| (a ^ b).count_ones()).sum()
    }

    /// 左右翻转以后的指纹：横向波动数是单数的，明暗正好反过来
    fn mirrored(&self) -> Mark {
        Mark { bits: self.bits.map(|b| b ^ 0xAAAA_AAAA_AAAA_AAAA), ..*self }
    }

    /// 沿对角线翻转以后的指纹：横竖对调
    fn flipped(&self) -> Mark {
        let mut bits = [0u64; 4];
        for i in 0..256 {
            let j = i % 16 * 16 + i / 16;
            bits[j / 64] |= (self.bits[i / 64] >> (i % 64) & 1) << (j % 64);
        }
        Mark { bits, ..*self }
    }

    fn near(&self, other: &Mark) -> bool {
        self.distance(other) <= FAR
    }
}

/// 细比用的画面：明暗 128 × 128，颜色 16 × 16
pub struct Detail {
    gray: Vec<f32>,
    color: Vec<[f32; 2]>,
    rgb: Vec<u8>,
}

impl Detail {
    pub const BYTES: usize = SIDE * SIDE * 7 + COLOR * COLOR * 8;

    pub fn image(pixels: Vec<u8>) -> Detail {
        let mut d = Self::new(&pixels);
        d.rgb = pixels;
        d
    }

    /// `pixels` 是 128 × 128 的画面，每像素三个字节
    pub fn new(pixels: &[u8]) -> Detail {
        let mut gray = Vec::with_capacity(SIDE * SIDE);
        let mut color = vec![[0f32; 2]; COLOR * COLOR];
        let cell = SIDE / COLOR;
        for (i, p) in pixels.chunks_exact(3).enumerate() {
            let [r, g, b] = [p[0] as f32, p[1] as f32, p[2] as f32];
            let y = 0.299 * r + 0.587 * g + 0.114 * b;
            gray.push(y);
            let c = &mut color[i / SIDE / cell * COLOR + i % SIDE / cell];
            c[0] += (b - y) * 0.564 / (cell * cell) as f32;
            c[1] += (r - y) * 0.713 / (cell * cell) as f32;
        }
        Detail { gray, color, rgb: Vec::new() }
    }

    /// 只有明暗、没有颜色的画面，明暗拉到一样的范围，好和调过色的比
    pub fn plain_gray(mut gray: Vec<f32>) -> Detail {
        let n = gray.len() as f32;
        let mean = gray.iter().sum::<f32>() / n;
        let spread = (gray.iter().map(|v| (v - mean).powi(2)).sum::<f32>() / n).sqrt().max(1.0);
        gray.iter_mut().for_each(|v| *v = 128.0 + (*v - mean) * 50.0 / spread);
        Detail { gray, color: Vec::new(), rgb: Vec::new() }
    }

    pub fn mark(&self) -> Mark {
        const N: usize = 32;
        const LOW: usize = 16;
        let cell = SIDE / N;
        let mut small = [0f32; N * N];
        for (i, y) in self.gray.iter().enumerate() {
            small[i / SIDE / cell * N + i % SIDE / cell] += y / (cell * cell) as f32;
        }
        let mean = small.iter().sum::<f32>() / small.len() as f32;
        let spread = (small.iter().map(|v| (v - mean).powi(2)).sum::<f32>() / small.len() as f32).sqrt();
        // 离散余弦变换：只留低频，也就是大致的明暗布局
        let wave = |k: usize, n: usize| ((2 * n + 1) as f32 * k as f32 * std::f32::consts::PI / (2 * N) as f32).cos();
        let mut rows = [0f32; N * LOW];
        for y in 0..N {
            for k in 0..LOW {
                rows[y * LOW + k] = (0..N).map(|x| (small[y * N + x] - mean) * wave(k, x)).sum();
            }
        }
        let mut waves = [0f32; LOW * LOW];
        for v in 0..LOW {
            for k in 0..LOW {
                waves[v * LOW + k] = (0..N).map(|y| rows[y * LOW + k] * wave(v, y)).sum();
            }
        }
        let mut sorted = waves[1..].to_vec();
        sorted.sort_by(f32::total_cmp);
        let middle = sorted[sorted.len() / 2];
        let mut bits = [0u64; 4];
        for (i, w) in waves.iter().enumerate().skip(1) {
            bits[i / 64] |= ((*w > middle) as u64) << (i % 64);
        }
        Mark { bits, spread }
    }
}

/// 一小块的平均值和起伏
fn stats(gray: &[f32], x: usize, y: usize) -> (f32, f32) {
    let n = (BLOCK * BLOCK) as f32;
    let (mut sum, mut squares) = (0f32, 0f32);
    for row in y..y + BLOCK {
        for v in &gray[row * SIDE + x..][..BLOCK] {
            sum += v;
            squares += v * v;
        }
    }
    let mean = sum / n;
    (mean, (squares / n - mean * mean).max(0.0).sqrt())
}

/// 两小块的花纹有多一致：1 是一模一样，0 是没关系。整体变亮变暗不影响
fn match_block(a: &Detail, b: &Detail, x: usize, y: usize, (mean, dev): (f32, f32), dx: isize, dy: isize) -> f32 {
    let (bx, by) = (x as isize + dx, y as isize + dy);
    let edge = (SIDE - BLOCK) as isize;
    if bx < 0 || by < 0 || bx > edge || by > edge {
        return 0.0;
    }
    let (bx, by) = (bx as usize, by as usize);
    let (other, other_dev) = stats(&b.gray, bx, by);
    if dev < 1.0 || other_dev < 1.0 {
        return 0.0;
    }
    let mut product = 0f32;
    for row in 0..BLOCK {
        let p = &a.gray[(y + row) * SIDE + x..][..BLOCK];
        let q = &b.gray[(by + row) * SIDE + bx..][..BLOCK];
        product += p.iter().zip(q).map(|(p, q)| p * q).sum::<f32>();
    }
    (product / (BLOCK * BLOCK) as f32 - mean * other) / (dev * other_dev)
}

/// 亮度相近的标记可能只改变一个颜色通道。允许缩放导致的边缘插值，
/// 但若存在超过另一张图邻域颜色范围的突变，交给用户核对。
pub(crate) fn local_change(a: &Detail, b: &Detail) -> bool {
    let excess = |pixels: &[u8], x: usize, y: usize, c: usize, v: u8| {
        let (mut lo, mut hi) = (255, 0);
        for j in y.saturating_sub(1)..=(y+1).min(SIDE-1) {
            for i in x.saturating_sub(1)..=(x+1).min(SIDE-1) {
                let n = pixels[3*(j*SIDE+i)+c];
                lo = lo.min(n);
                hi = hi.max(n);
            }
        }
        v.abs_diff(v.clamp(lo, hi))
    };
    let mut changed = 0;
    for (i, (&v, &w)) in a.rgb.iter().zip(&b.rgb).enumerate() {
        if v.abs_diff(w) < 36 { continue; }
        let (x, y, c) = (i/3%SIDE, i/3/SIDE, i%3);
        let d = excess(&b.rgb, x, y, c, v).max(excess(&a.rgb, x, y, c, w));
        changed += usize::from(d >= 36);
        if d >= 80 || changed >= 6 { return true; }
    }
    false
}

/// 在较小一份的原尺寸上逐通道核对。色度更容易受压缩和色度抽样影响，容差高于亮度。
/// 只统计超出对方邻域范围、又集中在一小块的变化。
pub(crate) fn resized_change(a: &[u8], b: &[u8], width: usize, height: usize, required: u8, chroma: bool) -> bool {
    let threshold = if chroma { 48 } else { 24 };
    let mut blocks = vec![0u8; width.div_ceil(16) * height.div_ceil(16)];
    for (i, (&p, &q)) in a.iter().zip(b).enumerate() {
        if p.abs_diff(q) < threshold { continue; }
        let (x, y) = (i % width, i / width);
        let excess = |v: u8, other: &[u8]| {
            let (mut lo, mut hi) = (255, 0);
            for row in y.saturating_sub(3)..=(y + 3).min(height - 1) {
                let at = row * width;
                for &c in &other[at + x.saturating_sub(3)..at + (x + 4).min(width)] {
                    lo = lo.min(c);
                    hi = hi.max(c);
                }
                if v.abs_diff(v.clamp(lo, hi)) < threshold { return false; }
            }
            true
        };
        if excess(p, b) || excess(q, a) {
            let n = &mut blocks[y / 16 * width.div_ceil(16) + x / 16];
            *n += 1;
            if *n >= required { return true; }
        }
    }
    false
}

/// 两幅画面有多像，0 到 100
pub fn compare(a: &Detail, b: &Detail) -> f32 {
    let average = |d: &Detail| d.gray.iter().sum::<f32>() / d.gray.len() as f32;
    let brighter = average(b) - average(a);
    let tint = a.color.iter().zip(&b.color).map(|(p, q)| (p[0] - q[0]).abs() + (p[1] - q[1]).abs()).sum::<f32>()
        / a.color.len() as f32;
    let score = compare_shapes(a, b) - 2.0 * (tint - 5.0).max(0.0) - 0.4 * (brighter.abs() - 30.0).max(0.0);
    score.clamp(0.0, 100.0)
}

/// 只比花纹，不管颜色和整体明暗，0 到 100
pub fn compare_shapes(a: &Detail, b: &Detail) -> f32 {
    let average = |d: &Detail| d.gray.iter().sum::<f32>() / d.gray.len() as f32;
    let brighter = average(b) - average(a);
    let (mut total, mut weights) = (0f32, 0f32);
    for by in 0..BLOCKS {
        for bx in 0..BLOCKS {
            let (x, y) = (bx * BLOCK, by * BLOCK);
            let one = stats(&a.gray, x, y);
            let two = stats(&b.gray, x, y);
            let busy = one.1.max(two.1);
            let (score, weight) = if busy < 3.0 {
                // 平坦的地方只看明暗对不对得上
                (1.0 - ((two.0 - one.0 - brighter).abs() - 6.0).max(0.0) / 24.0, 3.0)
            } else {
                let mut best = match_block(a, b, x, y, one, 0, 0);
                'search: for reach in 1..=SHIFT {
                    for dy in -reach..=reach {
                        for dx in -reach..=reach {
                            if best > 0.93 {
                                break 'search;
                            }
                            if dx.abs().max(dy.abs()) == reach {
                                // 错开越远越不可信
                                best = best.max(match_block(a, b, x, y, one, dx, dy) - 0.015 * reach as f32);
                            }
                        }
                    }
                }
                (best, busy.min(30.0))
            };
            total += score.clamp(0.0, 1.0) * weight;
            weights += weight;
        }
    }
    100.0 * total / weights
}

/// 为了找齐相似视频允许部分画面对不上，但不能丢掉这些时刻的风险信息。
pub fn compare_frames(a: &[Detail], b: &[Detail]) -> (f32, u8) {
    let mut scores = Vec::new();
    let mut different = 0;
    for (i, (x, y)) in a.iter().zip(b).enumerate().take(crate::look::MOMENTS) {
        if x.mark().plain() || y.mark().plain() {
            different |= 1 << i;
            continue;
        }
        let score = compare(x, y);
        if score < crate::view::Level::Normal.lowest() {
            different |= 1 << i;
        }
        scores.push(score);
    }
    (if scores.len() < 3 { 0.0 } else { most(scores).unwrap_or(0.0) }, different)
}

/// 去掉最差的四分之一，剩下的平均
pub fn most(mut scores: Vec<f32>) -> Option<f32> {
    scores.sort_by(|a, b| b.total_cmp(a));
    scores.truncate((scores.len() * 3).div_ceil(4));
    (!scores.is_empty()).then(|| scores.iter().sum::<f32>() / scores.len() as f32)
}

/// 参加比较的一张图或一段视频
pub struct Subject {
    pub marks: Vec<Mark>,
    /// 宽除以高
    pub aspect: f32,
    /// 图片为 0
    pub seconds: f32,
    /// 动图的帧数；帧数不同的不比
    pub frames: u32,
}

/// 两张图是不是翻转或转了方向的关系。只看指纹，所以卡得比平时紧
pub fn turned(a: &[Mark], b: &[Mark]) -> bool {
    let ([a], [b]) = (a, b) else { return false };
    if a.plain() || b.plain() {
        return false;
    }
    // 三种基本翻转组合起来就是全部七种
    let mut one = *a;
    (0..7).any(|i| {
        one = if i % 2 == 0 { one.mirrored() } else { one.flipped() };
        one.distance(b) <= TURNED
    })
}

/// 时长差多少以内才可能是同一段视频
pub fn same_length(a: f32, b: f32) -> bool {
    (a - b).abs() <= (a.max(b) * 0.02).max(1.5)
}

fn worth_comparing(a: &Subject, b: &Subject) -> Option<u32> {
    if (a.aspect.ln() - b.aspect.ln()).abs() > 0.05 || a.frames != b.frames || !same_length(a.seconds, b.seconds) {
        return None;
    }
    if a.marks.len() == 1 && b.marks.len() == 1 {
        // 封面可能都是白纸、动图也可能从黑场开始，余下各页由细比逐一核对。
        if a.frames > 1 && a.marks[0].plain() && b.marks[0].plain() {
            return Some(0);
        }
        let far = a.marks[0].distance(&b.marks[0]);
        return (far <= FAR && !a.marks[0].plain() && !b.marks[0].plain()).then_some(far);
    }
    let usable = a.marks.iter().zip(&b.marks).filter(|(a, b)| !a.plain() && !b.plain());
    let (mut near, mut all, mut sum) = (0, 0, 0);
    for (a, b) in usable {
        all += 1;
        near += a.near(b) as u32;
        sum += a.distance(b);
    }
    (all >= 3 && near * 2 >= all).then(|| sum / all)
}

/// 挑出值得细比的，每对只出现一次，小号在前
pub fn candidates(list: &[Subject], ctl: &Control) -> Result<Vec<(u32, u32)>, Cancelled> {
    candidates_with_limit(list, ctl).map(|(pairs, _)| pairs)
}

pub(crate) fn candidates_with_limit(list: &[Subject], ctl: &Control) -> Result<(Vec<(u32, u32)>, bool), Cancelled> {
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
    let limited = AtomicBool::new(false);
    let found: Result<Vec<Vec<(u32, u32)>>, Cancelled> = (0..list.len())
        .into_par_iter()
        .map(|i| {
            ctl.checkpoint()?;
            let mut near: Vec<(u32, u32)> = (0..list.len())
                .filter(|&j| j != i)
                .filter_map(|j| Some((worth_comparing(&list[i], &list[j])?, j as u32)))
                .collect();
            near.sort_unstable();
            if near.len() > MOST {
                limited.store(true, Relaxed);
                near.truncate(MOST);
            }
            Ok(near.into_iter().map(|(_, j)| ((i as u32).min(j), (i as u32).max(j))).collect())
        })
        .collect();
    let mut pairs: Vec<(u32, u32)> = found?.into_iter().flatten().collect();
    pairs.par_sort_unstable();
    pairs.dedup();
    Ok((pairs, limited.load(Relaxed)))
}
