//! 核对一张图是不是真的来自另一张：找出它在另一张里的位置，再逐块比。
//!
//! AI 会把同一场景的两张不同照片也说成很像，所以它只负责挑，算不算由这里定。
//! 裁过的、左右翻转的、转了方向的、调过颜色的都能对上；两张各裁掉一边、只有中间相同的对不上。

use serde::{Deserialize, Serialize};

use crate::similar::{self, Detail};

/// 画面都先拉伸成这么大，每像素三个字节
pub const SIDE: usize = 256;
/// 先在这么小的画面上找大概位置
const COARSE: usize = 40;
const FINE: usize = 48;
/// 挪位置时在这么大的画面上取
const HALF: usize = 128;
/// 粗找时小图从这么大的画面上缩，不用每次都从头缩
const MIDDLE: usize = 64;
/// 小的那张至少要占大的这么多面积
const LEAST: f32 = 0.12;
/// 大概位置上，花纹一致到这个程度才值得细看
const HOPEFUL: f32 = 0.55;
/// 挪准以后还不到这个程度，就肯定不是
const SURE: f32 = 0.65;
/// 比最好的差这么多的位置不用再看
const BEHIND: f32 = 0.12;
/// 位置不同的几个都细看一下，取最好的
const KEEP: usize = 4;

/// 一张图在另一张里的位置，都是占大图宽高的比例
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Place {
    /// 小的先左右翻转
    pub mirrored: bool,
    /// 再顺时针转几个 90 度
    pub turns: u8,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

/// 只留明暗的画面，宽高比另外记
pub struct Shape {
    gray: Vec<f32>,
    half: Vec<f32>,
    aspect: f32,
}

/// 从 `side` × `side` 的画面里取一块，缩放成 `w` × `h`，每个点取覆盖到的平均
fn cut(gray: &[f32], side: usize, (x, y, cw, ch): (f32, f32, f32, f32), w: usize, h: usize) -> Vec<f32> {
    let edges = |from: f32, size: f32, n: usize| -> Vec<(usize, usize)> {
        (0..n)
            .map(|i| {
                let a = ((from + size * i as f32 / n as f32) * side as f32).round().max(0.0) as usize;
                let b = ((from + size * (i + 1) as f32 / n as f32) * side as f32).round() as usize;
                let a = a.min(side - 1);
                (a, b.clamp(a + 1, side))
            })
            .collect()
    };
    let (columns, rows) = (edges(x, cw, w), edges(y, ch, h));
    let mut out = Vec::with_capacity(w * h);
    for &(top, bottom) in &rows {
        for &(left, right) in &columns {
            let sum: f32 = (top..bottom).map(|r| gray[r * side + left..r * side + right].iter().sum::<f32>()).sum();
            out.push(sum / ((bottom - top) * (right - left)) as f32);
        }
    }
    out
}

const ALL: (f32, f32, f32, f32) = (0.0, 0.0, 1.0, 1.0);

/// 每像素三个字节的画面，只留明暗
pub fn gray(pixels: &[u8]) -> Vec<u8> {
    pixels.chunks_exact(3).map(|p| ((299 * p[0] as u32 + 587 * p[1] as u32 + 114 * p[2] as u32 + 500) / 1000) as u8).collect()
}

/// 去掉四周的黑边、白边后剩下的范围：左、上、宽、高，都是比例
fn inside(gray: &[u8]) -> (f32, f32, f32, f32) {
    // 一行或一列几乎全黑、全白才算边；允许百分之二的杂点（压缩后边上会花）
    let flat = |line: &mut dyn Iterator<Item = u8>| {
        let (mut dark, mut light) = (0, 0);
        for v in line {
            dark += (v <= 24) as usize;
            light += (v >= 240) as usize;
        }
        dark.max(light) * 100 >= SIDE * 98
    };
    let row = |y: usize| flat(&mut gray[y * SIDE..][..SIDE].iter().copied());
    let column = |x: usize| flat(&mut (0..SIDE).map(|y| gray[y * SIDE + x]));
    let ends = |edge: &dyn Fn(usize) -> bool| {
        let from = (0..SIDE).take_while(|&i| edge(i)).count();
        let to = SIDE - (0..SIDE).rev().take_while(|&i| edge(i)).count();
        // 剩得太少的不是加了边，是画面本来就黑或白
        if from >= to || (to - from) * 5 < SIDE * 2 {
            return (0, SIDE);
        }
        // 边和画面之间常有一条过渡
        (if from > 0 { from + 1 } else { 0 }, if to < SIDE { to - 1 } else { SIDE })
    };
    let ((top, bottom), (left, right)) = (ends(&row), ends(&column));
    let part = |n: usize| n as f32 / SIDE as f32;
    (part(left), part(top), part(right - left), part(bottom - top))
}

impl Shape {
    /// `gray` 是拉伸成 256 × 256 的明暗，`aspect` 是原来的宽除以高
    pub fn new(gray: &[u8], aspect: f32) -> Shape {
        let (x, y, w, h) = inside(gray);
        let mut gray: Vec<f32> = gray.iter().map(|v| *v as f32).collect();
        if (w, h) != (1.0, 1.0) {
            gray = stretch(&gray, x, y, w, h);
        }
        let aspect = aspect * w / h;
        let half = cut(&gray, SIDE, ALL, HALF, HALF);
        Shape { gray, half, aspect }
    }
}

/// 取出一块，放大回原来的大小
fn stretch(gray: &[f32], x: f32, y: f32, w: f32, h: f32) -> Vec<f32> {
    let steps = |from: f32, size: f32| -> Vec<(usize, usize, f32)> {
        (0..SIDE)
            .map(|i| {
                let at = ((from + size * (i as f32 + 0.5) / SIDE as f32) * SIDE as f32 - 0.5).clamp(0.0, (SIDE - 1) as f32);
                (at as usize, (at as usize + 1).min(SIDE - 1), at.fract())
            })
            .collect()
    };
    let (columns, rows) = (steps(x, w), steps(y, h));
    let mut out = Vec::with_capacity(SIDE * SIDE);
    for &(top, bottom, down) in &rows {
        for &(left, right, over) in &columns {
            let line = |r: usize| gray[r * SIDE + left] * (1.0 - over) + gray[r * SIDE + right] * over;
            out.push(line(top) * (1.0 - down) + line(bottom) * down);
        }
    }
    out
}

/// 翻转、旋转以后的样子
fn turned<T: Copy>(gray: &[T], side: usize, mirrored: bool, turns: u8) -> Vec<T> {
    let last = side - 1;
    let mut out = Vec::with_capacity(side * side);
    for y in 0..side {
        for x in 0..side {
            let (sx, sy) = match turns {
                0 => (x, y),
                1 => (y, last - x),
                2 => (last - x, last - y),
                _ => (last - y, x),
            };
            out.push(gray[sy * side + if mirrored { last - sx } else { sx }]);
        }
    }
    out
}

/// 多帧图的每一页都按同一种方式摆正。这里保留颜色，防止把不同色的纯色帧算作相同。
pub(crate) fn turn_page(rgb: &[u8], way: u8) -> Vec<u8> {
    turned(rgb.as_chunks::<3>().0, similar::SIDE, way >= 4, way % 4).into_flattened()
}

/// 减去平均，再把长度变成 1；没有花纹的返回空的
fn level(mut v: Vec<f32>) -> Option<Vec<f32>> {
    let mean = v.iter().sum::<f32>() / v.len() as f32;
    v.iter_mut().for_each(|x| *x -= mean);
    let length = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if length < 2.0 * (v.len() as f32).sqrt() {
        return None;
    }
    v.iter_mut().for_each(|x| *x /= length);
    Some(v)
}

/// 大图缩小后的样子，附带能快速算出任一块平均值的累加表
struct Board {
    gray: Vec<f32>,
    sums: Vec<(f64, f64)>,
}

impl Board {
    fn new(whole: &Shape) -> Board {
        let gray = cut(&whole.half, HALF, ALL, COARSE, COARSE);
        let mut sums = vec![(0f64, 0f64); (COARSE + 1) * (COARSE + 1)];
        for y in 0..COARSE {
            for x in 0..COARSE {
                let v = gray[y * COARSE + x] as f64;
                let at = |x: usize, y: usize| sums[y * (COARSE + 1) + x];
                let (l, t, c) = (at(x, y + 1), at(x + 1, y), at(x, y));
                sums[(y + 1) * (COARSE + 1) + x + 1] = (v + l.0 + t.0 - c.0, v * v + l.1 + t.1 - c.1);
            }
        }
        Board { gray, sums }
    }

    /// 这一块和 `piece` 的花纹有多一致
    fn agree(&self, piece: &[f32], w: usize, h: usize, x: usize, y: usize) -> f32 {
        let at = |x: usize, y: usize| self.sums[y * (COARSE + 1) + x];
        let (a, b, c, d) = (at(x, y), at(x + w, y), at(x, y + h), at(x + w, y + h));
        let (sum, squares) = (d.0 - b.0 - c.0 + a.0, d.1 - b.1 - c.1 + a.1);
        let n = (w * h) as f64;
        let spread = (squares - sum * sum / n).max(0.0);
        if spread < 4.0 * n {
            return 0.0;
        }
        let product: f32 = (0..h).map(|r| {
            let row = &self.gray[(y + r) * COARSE + x..][..w];
            piece[r * w..][..w].iter().zip(row).map(|(p, q)| p * q).sum::<f32>()
        }).sum();
        product / spread.sqrt() as f32
    }
}

/// 某个位置上，两边的花纹有多一致；`small` 是缩成 `FINE` 大小的小图
fn agree(small: &[f32], whole: &Shape, x: f32, y: f32, w: f32, h: f32) -> f32 {
    let b = level(cut(&whole.half, HALF, (x, y, w, h), FINE, FINE));
    b.map_or(0.0, |b| small.iter().zip(&b).map(|(p, q)| p * q).sum())
}

/// `piece` 整张在 `whole` 里的什么位置，附带逐块比的分数（0 到 100）
fn within(piece: &Shape, whole: &Shape) -> Option<(f32, Place)> {
    let board = Board::new(whole);
    let small = cut(&piece.half, HALF, ALL, MIDDLE, MIDDLE);
    let mut best: Vec<(f32, Place)> = Vec::new();
    for way in 0..8u8 {
        let (mirrored, turns) = (way >= 4, way % 4);
        let middle = turned(&small, MIDDLE, mirrored, turns);
        let aspect = if turns % 2 == 1 { 1.0 / piece.aspect } else { piece.aspect };
        let ratio = whole.aspect / aspect;
        // 宽占这么多时，高占 宽 × ratio；两个都不能超过 1
        let most = (1.0f32).min(1.0 / ratio);
        let mut w = most;
        let mut here: Vec<(f32, Place)> = Vec::new();
        while w * w * ratio >= LEAST {
            let h = w * ratio;
            let (pw, ph) = (((w * COARSE as f32).round() as usize).clamp(4, COARSE), ((h * COARSE as f32).round() as usize).clamp(4, COARSE));
            if let Some(tiny) = level(cut(&middle, MIDDLE, ALL, pw, ph)) {
                let mut top = (0f32, 0, 0);
                for y in 0..=COARSE - ph {
                    for x in 0..=COARSE - pw {
                        let s = board.agree(&tiny, pw, ph, x, y);
                        if s > top.0 {
                            top = (s, x, y);
                        }
                    }
                }
                if top.0 >= HOPEFUL {
                    let place = Place { mirrored, turns, x: (top.1 as f32 / COARSE as f32).min(1.0 - w), y: (top.2 as f32 / COARSE as f32).min(1.0 - h), w, h };
                    here.push((top.0, place));
                }
            }
            w *= 0.95;
        }
        here.sort_by(|a, b| b.0.total_cmp(&a.0));
        here.truncate(2);
        best.extend(here);
    }
    best.sort_by(|a, b| b.0.total_cmp(&a.0));
    best.truncate(KEEP);
    let first = best.first()?.0;
    best.retain(|b| b.0 >= first - BEHIND);
    let mut answer: Option<(f32, Place)> = None;
    for (_, mut p) in best {
        let ratio = p.h / p.w;
        let Some(small) = level(cut(&turned(&piece.half, HALF, p.mirrored, p.turns), HALF, ALL, FINE, FINE)) else { continue };
        let mut score = agree(&small, whole, p.x, p.y, p.w, p.h);
        // 一点点挪，越挪越细
        let mut step = 1.0 / COARSE as f32;
        while step > 0.002 {
            let mut moved = false;
            for (dx, dy, dw) in [(1, 0, 0), (-1, 0, 0), (0, 1, 0), (0, -1, 0), (0, 0, 1), (0, 0, -1)] {
                let w = p.w + dw as f32 * step;
                let h = w * ratio;
                // 变大变小时中心不动
                let x = p.x + dx as f32 * step - (w - p.w) / 2.0;
                let y = p.y + dy as f32 * step - (h - p.h) / 2.0;
                if w > 1.0005 || h > 1.0005 || w * h < LEAST {
                    continue;
                }
                let (x, y) = (x.clamp(0.0, (1.0 - w).max(0.0)), y.clamp(0.0, (1.0 - h).max(0.0)));
                let s = agree(&small, whole, x, y, w, h);
                if s > score + 0.0005 {
                    (score, moved) = (s, true);
                    p = Place { x, y, w, h, ..p };
                }
            }
            if !moved {
                step /= 2.0;
            }
        }
        if score < SURE {
            continue;
        }
        let side = similar::SIDE;
        debug_assert_eq!(side, HALF);
        let a = turned(&piece.half, HALF, p.mirrored, p.turns);
        let b = cut(&whole.gray, SIDE, (p.x, p.y, p.w, p.h), side, side);
        let s = similar::compare_shapes(&Detail::plain_gray(a), &Detail::plain_gray(b));
        if answer.is_none_or(|best| s > best.0) {
            answer = Some((s, p));
        }
    }
    answer
}

/// 两张图对得上的结果
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Fit {
    /// 0 到 100
    pub score: f32,
    /// 真：第一张在第二张里；假：反过来
    pub first_inside: bool,
    pub place: Place,
}

pub fn fit(a: &Shape, b: &Shape) -> Option<Fit> {
    let one = within(a, b).map(|(score, place)| Fit { score, first_inside: true, place });
    if one.is_some_and(|f| f.score >= 90.0) {
        return one;
    }
    let two = within(b, a).map(|(score, place)| Fit { score, first_inside: false, place });
    [one, two].into_iter().flatten().max_by(|x, y| x.score.total_cmp(&y.score))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 随便画些圆的画面，`u`、`v` 是 0 到 1 的位置
    fn paint(at: impl Fn(f32, f32) -> Option<(f32, f32)>) -> Vec<u8> {
        let mut out = Vec::new();
        for y in 0..SIDE {
            for x in 0..SIDE {
                let spot = at((x as f32 + 0.5) / SIDE as f32, (y as f32 + 0.5) / SIDE as f32);
                out.push(spot.map_or(0, |(u, v)| {
                    let mut c = 60.0 + 90.0 * u + 40.0 * v;
                    for i in 0..14 {
                        let r = |k: i32| ((i * 7 + k) as f32 * 12.9898).sin().abs();
                        if ((u - r(1)) / (0.05 + 0.12 * r(2))).powi(2) + ((v - r(3)) / (0.05 + 0.12 * r(4))).powi(2) < 1.0 {
                            c = 255.0 * r(5);
                        }
                    }
                    c as u8
                }));
            }
        }
        out
    }

    #[test]
    fn a_mirrored_piece_with_black_bars_is_placed() {
        let whole = Shape::new(&paint(|u, v| Some((u, v))), 1.6);
        // 取左上 (0.2, 0.1) 起、宽高各七成的一块，左右翻转，上下各加两成黑边
        let piece = paint(|u, v| {
            let v = (v - 0.2) / 0.6;
            (0.0..1.0).contains(&v).then_some((0.2 + 0.7 * (1.0 - u), 0.1 + 0.7 * v))
        });
        let f = fit(&Shape::new(&piece, 1.6 * 0.6), &whole).unwrap();
        assert!(f.score > 85.0 && f.first_inside && f.place.mirrored && f.place.turns == 0, "{f:?}");
        let p = f.place;
        assert!((p.x - 0.2).abs() < 0.02 && (p.y - 0.1).abs() < 0.02 && (p.w - 0.7).abs() < 0.03 && (p.h - 0.7).abs() < 0.03, "{p:?}");
    }

    #[test]
    fn a_dark_picture_is_not_taken_for_bars() {
        let mut night = vec![5u8; SIDE * SIDE];
        night[100 * SIDE + 90..100 * SIDE + 130].fill(200);
        assert_eq!(inside(&night), (0.0, 0.0, 1.0, 1.0));
        assert_eq!(inside(&vec![120; SIDE * SIDE]), (0.0, 0.0, 1.0, 1.0), "纯灰的不是边");
    }
}
