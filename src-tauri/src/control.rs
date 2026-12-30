//! 长任务的暂停、继续、停止，以及进度计数。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;

/// 用户点了“停止”
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cancelled;

#[derive(Default)]
pub struct Control {
    cancelled: AtomicBool,
    paused: AtomicBool,
    lock: Mutex<()>,
    wake: Condvar,
}

impl Control {
    /// 每读一小块就调用一次：暂停时停在这里，点了停止就返回错误
    pub fn checkpoint(&self) -> Result<(), Cancelled> {
        if self.paused.load(Relaxed) && !self.cancelled.load(Relaxed) {
            let mut guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            while self.paused.load(Relaxed) && !self.cancelled.load(Relaxed) {
                guard = self.wake.wait_timeout(guard, Duration::from_millis(500)).unwrap_or_else(|e| e.into_inner()).0;
            }
        }
        if self.cancelled.load(Relaxed) {
            Err(Cancelled)
        } else {
            Ok(())
        }
    }

    pub fn pause(&self) {
        self.paused.store(true, Relaxed);
    }

    pub fn resume(&self) {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        self.paused.store(false, Relaxed);
        self.wake.notify_all();
    }

    pub fn cancel(&self) {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        self.cancelled.store(true, Relaxed);
        self.wake.notify_all();
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Relaxed) && !self.cancelled.load(Relaxed)
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Relaxed)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
pub enum Phase {
    /// 清点文件
    Listing = 0,
    /// 抽样比对
    Sampling = 1,
    /// 完整比对
    Hashing = 2,
    /// 整理结果
    Grouping = 3,
    /// 核对并删除
    Removing = 4,
    /// 看图片的画面
    Images = 5,
    /// 看视频的画面
    Videos = 6,
    /// 逐对细比
    Matching = 7,
    /// 读文档里的文字
    Documents = 8,
    /// 听视频的声音，找片段
    Sounds = 9,
    /// AI 看图片和视频
    Ai = 10,
    /// 听音乐
    Songs = 11,
    /// 认安装包的版本
    Setups = 12,
}

impl Phase {
    /// 按编号排。加了新的阶段要在这里也加上
    const ALL: [Phase; 13] = [
        Phase::Listing,
        Phase::Sampling,
        Phase::Hashing,
        Phase::Grouping,
        Phase::Removing,
        Phase::Images,
        Phase::Videos,
        Phase::Matching,
        Phase::Documents,
        Phase::Sounds,
        Phase::Ai,
        Phase::Songs,
        Phase::Setups,
    ];
}

struct Stage {
    phase: Phase,
    step: Phase,
    started: f64,
    steps: Option<Vec<Phase>>,
    preparing: bool,
}

pub struct Progress {
    stage: Mutex<Stage>,
    pub files_found: AtomicU64,
    pub bytes_found: AtomicU64,
    pub done: AtomicU64,
    pub total: AtomicU64,
    pub done_bytes: AtomicU64,
    pub total_bytes: AtomicU64,
    current: Mutex<String>,
    clock: Mutex<(Instant, Duration, Option<Instant>)>,
}

impl Default for Progress {
    fn default() -> Self {
        Progress {
            stage: Mutex::new(Stage { phase: Phase::Listing, step: Phase::Listing, started: 0.0, steps: None, preparing: false }),
            files_found: AtomicU64::new(0),
            bytes_found: AtomicU64::new(0),
            done: AtomicU64::new(0),
            total: AtomicU64::new(0),
            done_bytes: AtomicU64::new(0),
            total_bytes: AtomicU64::new(0),
            current: Mutex::new(String::new()),
            clock: Mutex::new((Instant::now(), Duration::ZERO, None)),
        }
    }
}

#[derive(Serialize, Clone, Debug)]
pub struct ProgressView {
    pub phase: Phase,
    pub step: Phase,
    pub steps: Option<Vec<Phase>>,
    pub preparing: bool,
    pub stage_seconds: f64,
    pub files_found: u64,
    pub bytes_found: u64,
    pub done: u64,
    pub total: u64,
    pub done_bytes: u64,
    pub total_bytes: u64,
    pub current: String,
    pub seconds: f64,
}

impl Progress {
    pub fn plan(&self, steps: Vec<Phase>) {
        self.stage.lock().unwrap_or_else(|e| e.into_inner()).steps = Some(steps);
    }

    pub fn omit(&self, phase: Phase) {
        if let Some(steps) = &mut self.stage.lock().unwrap_or_else(|e| e.into_inner()).steps {
            steps.retain(|&p| p != phase);
        }
    }

    pub fn prepare(&self, phase: Phase) {
        self.begin(phase, 0, 0, true);
    }

    pub fn start(&self, phase: Phase, total: u64, total_bytes: u64) {
        self.begin(phase, total, total_bytes, false);
    }

    fn begin(&self, phase: Phase, total: u64, total_bytes: u64, preparing: bool) {
        let mut stage = self.stage.lock().unwrap_or_else(|e| e.into_inner());
        if !matches!(phase, Phase::Matching | Phase::Ai) {
            stage.step = phase;
        }
        stage.started = self.seconds();
        stage.preparing = preparing;
        stage.phase = Phase::ALL[phase as usize];
        self.done.store(0, Relaxed);
        self.done_bytes.store(0, Relaxed);
        self.total.store(total, Relaxed);
        self.total_bytes.store(total_bytes, Relaxed);
        self.set_current("");
    }

    pub fn set_current(&self, path: &str) {
        let mut current = self.current.lock().unwrap_or_else(|e| e.into_inner());
        current.clear();
        current.push_str(path);
    }

    /// 记录暂停的时间，用时只算真正在干活的部分
    pub fn mark_paused(&self, paused: bool) {
        let mut clock = self.clock.lock().unwrap_or_else(|e| e.into_inner());
        match (paused, clock.2) {
            (true, None) => clock.2 = Some(Instant::now()),
            (false, Some(since)) => {
                clock.1 += since.elapsed();
                clock.2 = None;
            }
            _ => {}
        }
    }

    pub fn seconds(&self) -> f64 {
        let clock = self.clock.lock().unwrap_or_else(|e| e.into_inner());
        let paused = clock.1 + clock.2.map_or(Duration::ZERO, |since| since.elapsed());
        clock.0.elapsed().saturating_sub(paused).as_secs_f64()
    }

    pub fn view(&self) -> ProgressView {
        let stage = self.stage.lock().unwrap_or_else(|e| e.into_inner());
        let seconds = self.seconds();
        ProgressView {
            phase: stage.phase,
            step: stage.step,
            steps: stage.steps.clone(),
            preparing: stage.preparing,
            stage_seconds: (seconds - stage.started).max(0.0),
            files_found: self.files_found.load(Relaxed),
            bytes_found: self.bytes_found.load(Relaxed),
            done: self.done.load(Relaxed),
            total: self.total.load(Relaxed),
            done_bytes: self.done_bytes.load(Relaxed),
            total_bytes: self.total_bytes.load(Relaxed),
            current: self.current.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            seconds,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matching_keeps_the_right_step_and_resets_its_clock() {
        let p = Progress::default();
        p.prepare(Phase::Documents);
        assert!(p.view().preparing);
        p.start(Phase::Documents, 3, 120);
        p.done.store(2, Relaxed);
        p.done_bytes.store(99, Relaxed);
        p.set_current("sample");
        std::thread::sleep(Duration::from_millis(10));
        p.start(Phase::Matching, 1, 0);
        let v = p.view();
        assert_eq!(v.step, Phase::Documents);
        assert_eq!((v.done, v.done_bytes, v.total, v.total_bytes), (0, 0, 1, 0));
        assert!(v.current.is_empty() && !v.preparing && v.stage_seconds < v.seconds);
        p.start(Phase::Videos, 4, 0);
        p.start(Phase::Ai, 1, 0);
        p.start(Phase::Matching, 0, 0);
        assert_eq!(p.view().step, Phase::Videos);
        p.start(Phase::Sounds, 2, 0);
        p.start(Phase::Matching, 1, 0);
        assert_eq!(p.view().step, Phase::Sounds);
    }

    #[test]
    fn every_phase_reaches_the_screen() {
        // 编号对不上，界面就会显示成别的阶段
        let progress = Progress::default();
        for phase in Phase::ALL {
            progress.start(phase, 1, 0);
            assert_eq!(progress.view().phase, phase);
        }
        assert_eq!(Phase::Setups as usize + 1, Phase::ALL.len());
    }
}
