//! 把一段声音变成一串“记号”，用来找出一段声音是不是从另一段里剪出来的。
//!
//! 做法：把声音切成很短的片刻，找出每个片刻里最响的几个音高，再把前后相邻的两个连成一对。
//! 一对音高加上间隔就是一个记号。换过格式、压缩过、调过音量，大部分记号都还在。

/// 每秒多少个采样，单声道
pub const RATE: u32 = 8000;
/// 每次看这么多个采样，约八分之一秒
const SIZE: usize = 1024;
const HOP: usize = 256;
/// 记号的时间以它为单位，单位是秒
pub const TICK: f32 = HOP as f32 / RATE as f32;
/// 只看 250 到 3750 赫兹：压得再狠也会留下这一段
const LOW: usize = 32;
const HIGH: usize = 480;
const BINS: usize = HIGH - LOW;
/// 一个音高要比周围这么大一圈都响，才算数
const NEAR_BINS: usize = 14;
const NEAR_TICKS: usize = 6;
/// 每个音高和后面这么多个配对
const PARTNERS: usize = 5;
const FARTHEST: u32 = 48;
/// 每这么多个记号只留一个。留哪些由记号本身决定，所以两段相同的声音留的也一样
const SPARSE: u32 = 5;
/// 记号的取值范围：两个音高各 8 位，间隔 5 位
const SPECTRAL_KINDS: usize = 1 << 21;
const PCM_KINDS: usize = 1 << 16;
pub const KINDS: usize = SPECTRAL_KINDS + PCM_KINDS;

/// 从解码后的声音补取与解码分块、FFT 起点无关的短窗口记号。
/// 只用于找视频片段的位置，最后仍核对画面。
#[derive(Default)]
pub(crate) struct PcmMarks {
    window: [u16; 32],
    hash: u64,
    samples: u64,
    marks: Vec<Mark>,
}

impl PcmMarks {
    pub fn feed(&mut self, pcm: &[u8]) {
        const BASE: u64 = 0x9E37_79B9_7F4A_7C15;
        for pair in pcm.chunks_exact(2) {
            let sample = u16::from_le_bytes([pair[0], pair[1]]);
            let position = (self.samples % self.window.len() as u64) as usize;
            self.hash = self.hash.wrapping_mul(BASE).wrapping_add(u64::from(sample))
                .wrapping_sub(u64::from(self.window[position]).wrapping_mul(BASE.wrapping_pow(32)));
            self.window[position] = sample;
            self.samples += 1;
            if self.samples < 32 || sample == 0 { continue; }
            let hash = crate::words::mix(self.hash);
            if hash & 1023 == 0 {
                self.marks.push(Mark {
                    kind: (SPECTRAL_KINDS + ((hash >> 10) as usize & (PCM_KINDS - 1))) as u32,
                    at: ((self.samples - 32 + HOP as u64 / 2) / HOP as u64) as u32,
                });
            }
        }
    }

    pub fn finish(self) -> Vec<Mark> { self.marks }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mark {
    pub kind: u32,
    /// 在第几个片刻
    pub at: u32,
}

struct Wave {
    turns: Vec<(f32, f32)>,
    window: Vec<f32>,
    order: Vec<usize>,
}

impl Wave {
    fn new() -> Wave {
        let angle = |i: usize| 2.0 * std::f32::consts::PI * i as f32 / SIZE as f32;
        let bits = SIZE.trailing_zeros();
        Wave {
            turns: (0..SIZE / 2).map(|i| (angle(i).cos(), -angle(i).sin())).collect(),
            window: (0..SIZE).map(|i| 0.5 - 0.5 * angle(i).cos()).collect(),
            order: (0..SIZE).map(|i| i.reverse_bits() >> (usize::BITS - bits)).collect(),
        }
    }

    /// 快速傅里叶变换。两个片刻一起算，省一半时间
    fn powers(&self, first: &[f32], second: &[f32]) -> [Vec<f32>; 2] {
        let mut v: Vec<(f32, f32)> = self.order.iter().map(|&i| (first[i] * self.window[i], second[i] * self.window[i])).collect();
        let mut half = 1;
        while half < SIZE {
            let step = SIZE / 2 / half;
            for block in v.chunks_exact_mut(half * 2) {
                let (a, b) = block.split_at_mut(half);
                for (i, (p, q)) in a.iter_mut().zip(b).enumerate() {
                    let (c, s) = self.turns[i * step];
                    let t = (q.0 * c - q.1 * s, q.0 * s + q.1 * c);
                    *q = (p.0 - t.0, p.1 - t.1);
                    *p = (p.0 + t.0, p.1 + t.1);
                }
            }
            half *= 2;
        }
        let split = |sign: f32| {
            (LOW..HIGH)
                .map(|k| {
                    let (x, y) = (v[k], v[SIZE - k]);
                    // 把混在一起算的两个片刻拆开
                    let (re, im) = if sign > 0.0 { (x.0 + y.0, x.1 - y.1) } else { (x.1 + y.1, y.0 - x.0) };
                    re * re + im * im
                })
                .collect()
        };
        [split(1.0), split(-1.0)]
    }
}

/// 一个片刻：每个音高有多响，以及它左右一圈里最响的有多响
struct Moment {
    power: Vec<f32>,
    around: Vec<f32>,
    loudest: f32,
}

/// 起伏：33 个音区，相邻两个之间谁涨得多，记成 32 个“是”或“否”。调过音量、音色，大部分不会变
const ZONES: usize = 33;
/// 每个音区的响度取这么多个片刻的平均，和这么多个片刻以前比
const SMOOTH: usize = 12;
const BEFORE: usize = 8;
/// 每这么多个片刻记一次起伏
pub const WAVE_TICKS: usize = 2;

#[derive(Default)]
struct Waves {
    edges: Vec<usize>,
    recent: std::collections::VecDeque<[f32; ZONES]>,
    seen: usize,
    out: Vec<u32>,
}

impl Waves {
    fn add(&mut self, power: &[f32]) {
        if self.edges.is_empty() {
            let wide = (HIGH as f32 / LOW as f32).powf(1.0 / ZONES as f32);
            self.edges = (0..=ZONES).map(|i| (LOW as f32 * wide.powi(i as i32)).round() as usize - LOW).collect();
        }
        let mut zones = [0f32; ZONES];
        for (z, e) in zones.iter_mut().zip(self.edges.windows(2)) {
            *z = power[e[0]..e[1].min(BINS)].iter().sum();
        }
        self.recent.push_back(zones);
        if self.recent.len() > SMOOTH + BEFORE {
            self.recent.pop_front();
        }
        self.seen += 1;
        if self.seen % WAVE_TICKS != 0 {
            return;
        }
        let full = self.recent.len() == SMOOTH + BEFORE;
        let level = |from: usize, z: usize| (self.recent.iter().skip(from).take(SMOOTH).map(|m| m[z]).sum::<f32>() + 1e7).ln();
        let rise: Vec<f32> = if full { (0..ZONES).map(|z| level(BEFORE, z) - level(0, z)).collect() } else { vec![0.0; ZONES] };
        self.out.push((0..32).fold(0, |bits, i| bits << 1 | (rise[i] > rise[i + 1] + 1e-4) as u32));
    }
}

/// 边解码边听，不把整段声音放进内存
pub struct Listener {
    wave: Wave,
    samples: Vec<f32>,
    /// 没凑成一个采样的半个
    odd: Option<u8>,
    recent: std::collections::VecDeque<Moment>,
    /// 已经算过多少个片刻
    seen: u32,
    peaks: Vec<(u32, u32)>,
    waves: Waves,
}

impl Default for Listener {
    fn default() -> Self {
        Listener { wave: Wave::new(), samples: Vec::new(), odd: None, recent: Default::default(), seen: 0, peaks: Vec::new(), waves: Waves::default() }
    }
}

impl Listener {
    /// 接着听下去；`bytes` 是 16 位单声道的声音
    pub fn feed(&mut self, bytes: &[u8]) {
        let mut bytes = bytes;
        if let (Some(low), Some(&high)) = (self.odd, bytes.first()) {
            self.samples.push(i16::from_le_bytes([low, high]) as f32);
            self.odd = None;
            bytes = &bytes[1..];
        }
        let pairs = bytes.chunks_exact(2);
        if let [last] = pairs.remainder() {
            self.odd = Some(*last);
        }
        self.samples.extend(pairs.map(|p| i16::from_le_bytes([p[0], p[1]]) as f32));
        let mut at = 0;
        while at + SIZE + HOP <= self.samples.len() {
            let both = self.wave.powers(&self.samples[at..at + SIZE], &self.samples[at + HOP..at + HOP + SIZE]);
            for power in both {
                self.add(power);
            }
            at += HOP * 2;
        }
        self.samples.drain(..at);
    }

    fn add(&mut self, power: Vec<f32>) {
        self.waves.add(&power);
        let around: Vec<f32> =
            (0..BINS).map(|b| power[b.saturating_sub(NEAR_BINS)..(b + NEAR_BINS + 1).min(BINS)].iter().fold(0f32, |m, v| m.max(*v))).collect();
        let loudest = around.iter().fold(0f32, |m, v| m.max(*v));
        self.recent.push_back(Moment { power, around, loudest });
        self.seen += 1;
        if self.recent.len() > NEAR_TICKS * 2 + 1 {
            self.recent.pop_front();
        }
        if self.recent.len() < NEAR_TICKS * 2 + 1 {
            return;
        }
        // 太轻的多半是压缩留下的杂音
        let loudest = self.recent.iter().fold(0f32, |m, v| m.max(v.loudest));
        let floor = (loudest * 1e-4).max(4e7);
        let middle = &self.recent[NEAR_TICKS];
        let at = self.seen - 1 - NEAR_TICKS as u32;
        for b in 0..BINS {
            let p = middle.power[b];
            if p > floor && p >= middle.around[b] && self.recent.iter().enumerate().all(|(i, m)| i == NEAR_TICKS || m.around[b] < p) {
                self.peaks.push((at, b as u32));
            }
        }
    }

    /// 记号和起伏都要
    pub fn finish_both(mut self) -> (Vec<Mark>, Vec<u32>) {
        let waves = std::mem::take(&mut self.waves.out);
        (self.finish(), waves)
    }

    pub fn finish(self) -> Vec<Mark> {
        let mut marks = Vec::new();
        for (i, &(at, low)) in self.peaks.iter().enumerate() {
            let partners = self.peaks[i + 1..]
                .iter()
                .take_while(|p| p.0 - at <= FARTHEST)
                .filter(|p| p.0 - at >= 2 && p.1.abs_diff(low) <= 80)
                .take(PARTNERS);
            for &(then, other) in partners {
                let kind = (low / 2) << 13 | (other / 2) << 5 | (then - at) / 2;
                if kind.wrapping_mul(0x9E37_79B1).rotate_left(11) % SPARSE == 0 {
                    marks.push(Mark { kind, at });
                }
            }
        }
        marks
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_moments_at_once_equal_each_alone() {
        let tone = |hz: f32| -> Vec<f32> { (0..SIZE).map(|i| (i as f32 * hz * 2.0 * std::f32::consts::PI / RATE as f32).sin() * 9000.0).collect() };
        let wave = Wave::new();
        let [a, b] = wave.powers(&tone(1000.0), &tone(2000.0));
        let top = |v: &[f32]| (0..BINS).max_by(|x, y| v[*x].total_cmp(&v[*y])).unwrap() + LOW;
        assert_eq!((top(&a), top(&b)), (128, 256));
        let [alone, silent] = wave.powers(&tone(1000.0), &[0.0; SIZE]);
        assert!(alone.iter().zip(&a).all(|(x, y)| (x - y).abs() <= a[96] * 1e-3));
        assert!(silent.iter().all(|v| *v <= alone[96] * 1e-6));
    }

    #[test]
    fn listening_in_pieces_changes_nothing() {
        let mut noise = vec![0u8; 80_001];
        blake3::Hasher::new().update(b"x").finalize_xof().fill(&mut noise);
        let mut whole = Listener::default();
        whole.feed(&noise);
        let mut parts = Listener::default();
        noise.chunks(777).for_each(|c| parts.feed(c));
        let whole = whole.finish();
        assert!(whole.len() > 10 && whole == parts.finish());
        assert!(whole.iter().all(|m| (m.kind as usize) < KINDS));
        let mut silence = Listener::default();
        silence.feed(&[0; 80_000]);
        assert!(silence.finish().is_empty());
    }
}
