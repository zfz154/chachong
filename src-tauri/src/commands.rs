//! 界面能调用的全部操作。任何时候只有一个长任务（扫描或删除）在跑。

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager, State};
use windows::Win32::System::Power::{SetThreadExecutionState, ES_CONTINUOUS, ES_SYSTEM_REQUIRED};

use crate::cache::Cache;
use crate::control::{Control, Progress, ProgressView};
use crate::model::{Media, Mode, Snapshot, Stats};
use crate::places::{is_executable, own_folder, same_path};
use crate::remove::{self, Action, Log, Plan, Problem, Summary};
use crate::scan::{self, Failure, Request};
use crate::store::{Settings, Store, Ticks};
use crate::view::{build, clip_warning, setup_facts, Prefs, SetupFacts, View};
use crate::video::{self, VideoFail};
use crate::difference::{self, Difference};
use crate::words::TextFail;
use crate::export::{self, MediaCheck, MediaList};
use crate::{picture, texts, winfs};

/// 一次最多给界面看这么多条，全部内容在导出的表格里
const SHOWN_SKIPS: usize = 2000;
const SHOWN_PROBLEMS: usize = 500;

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum JobKind {
    Scan,
    Remove,
}

struct Job {
    kind: JobKind,
    ctl: Arc<Control>,
    prog: Arc<Progress>,
}

#[derive(Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Finished {
    Scanned { seconds: f64 },
    ScanStopped,
    ScanFailed { message: String },
    Removed {
        action: Action,
        files: u64,
        bytes: u64,
        stopped: bool,
        problems: Vec<Problem>,
        problem_count: u64,
        no_recycle: u64,
    },
    RemoveFailed { message: String },
}

pub struct App {
    pub store: Store,
    cache: Cache,
    settings: Mutex<Option<Settings>>,
    snapshot: Mutex<Option<Arc<Snapshot>>>,
    /// 每次结果有变化就加一，界面靠它知道要不要重新取
    result_id: AtomicU64,
    job: Mutex<Option<Job>>,
    finished: Mutex<Option<(u64, Finished)>>,
    next_job: AtomicU64,
    plan: Mutex<Option<(u64, u64, Arc<Snapshot>, Plan)>>,
    next_plan: AtomicU64,
    /// 预览时临时查到的视频信息
    probed: Mutex<HashMap<String, Media>>,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    /// 内容相同的
    Files,
    /// 看着像的
    Images,
    Videos,
    Clips,
    Ai,
    /// 文字有很多相同的
    Docs,
    /// 同一首歌
    Songs,
    /// 同一个软件的安装包
    Setups,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl App {
    pub fn new(store: Store) -> Result<App, String> {
        let cache = Cache::open(&store.cache_path())?;
        Ok(App {
            store,
            cache,
            settings: Mutex::new(None),
            result_id: AtomicU64::new(0),
            snapshot: Mutex::new(None),
            job: Mutex::new(None),
            finished: Mutex::new(None),
            next_job: AtomicU64::new(1),
            plan: Mutex::new(None),
            next_plan: AtomicU64::new(1),
            probed: Mutex::default(),
        })
    }

    /// 首次读取和失败后的重试走同一条路径。未读成功时不能按空设置扫描或写回。
    fn settings(&self) -> Result<Settings, String> {
        let mut current = lock(&self.settings);
        if let Some(s) = current.as_ref() { return Ok(s.clone()); }
        let settings = self.store.settings()?;
        let snapshot = self.store.snapshot(settings.mode).map(Arc::new);
        self.result_id.store(snapshot.is_some() as u64, Relaxed);
        *lock(&self.snapshot) = snapshot;
        *current = Some(settings.clone());
        Ok(settings)
    }

    /// 结果编号、分组设置和文件编号必须来自同一时刻。
    fn selection(&self) -> Option<(u64, Arc<Snapshot>, Prefs)> {
        let settings = lock(&self.settings);
        let settings = settings.as_ref()?;
        let current = lock(&self.snapshot);
        let snapshot = current.as_ref()?;
        let input = match settings.mode { Mode::Find => settings.roots.as_slice(), Mode::Compare => &settings.compare };
        let same_list = |a: &[String], b: &[String]| a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same_path(a, b));
        if snapshot.mode != settings.mode || !same_list(&snapshot.input_roots, input)
            || !same_list(&snapshot.exclude, &settings.exclude) {
            return None;
        }
        let prefs = Prefs { priority: settings.priority.clone(), level: settings.level };
        Some((self.result_id.load(Relaxed), snapshot.clone(), prefs))
    }

    fn require_result(&self, id: u64) -> Result<(Arc<Snapshot>, Prefs), String> {
        self.selection().filter(|(current, _, _)| *current == id)
            .map(|(_, snap, prefs)| (snap, prefs))
            .ok_or_else(|| "结果已经有变化，请重新确认".into())
    }

    fn invalidate(&self) {
        self.result_id.fetch_add(1, Relaxed);
        *lock(&self.plan) = None;
    }

    fn dismiss(&self, id: u64) {
        let mut finished = lock(&self.finished);
        if finished.as_ref().is_some_and(|(current, _)| *current == id) {
            *finished = None;
        }
    }

    fn current(&self) -> Result<Arc<Snapshot>, String> {
        self.selection().map(|(_, snapshot, _)| snapshot).ok_or_else(|| "扫描范围已变化，请重新扫描".into())
    }

    fn set_snapshot(&self, snapshot: Snapshot) -> Result<(), String> {
        let saved = self.store.save_snapshot(&snapshot);
        let mut current = lock(&self.snapshot);
        *current = Some(Arc::new(snapshot));
        self.invalidate();
        lock(&self.probed).clear();
        saved
    }

    /// 在后台线程里跑一个长任务
    fn start(
        app: &AppHandle,
        kind: JobKind,
        expected: Option<u64>,
        work: impl FnOnce(&App, &Control, &Progress) -> Finished + Send + 'static,
    ) -> Result<(), String> {
        let state = app.state::<App>();
        let id = state.next_job.fetch_add(1, Relaxed);
        let (ctl, prog) = (Arc::new(Control::default()), Arc::new(Progress::default()));
        {
            let mut job = lock(&state.job);
            if job.is_some() {
                return Err("上一个任务还没结束".into());
            }
            if expected.is_some_and(|id| state.result_id.load(Relaxed) != id) {
                return Err("结果已经有变化，请重新确认".into());
            }
            *lock(&state.plan) = None;
            *job = Some(Job { kind, ctl: ctl.clone(), prog: prog.clone() });
            *lock(&state.finished) = None;
        }
        keep_awake(app.clone(), ctl.clone(), prog.clone());
        let app = app.clone();
        std::thread::spawn(move || {
            let state = app.state::<App>();
            let run = std::panic::AssertUnwindSafe(|| work(&state, &ctl, &prog));
            let finished = std::panic::catch_unwind(run).unwrap_or_else(|_| {
                let message = "软件内部出错，任务停下了。详情在数据文件夹的“错误记录.log”里".to_string();
                match kind {
                    JobKind::Scan => Finished::ScanFailed { message },
                    JobKind::Remove => Finished::RemoveFailed { message },
                }
            });
            let mut job = lock(&state.job);
            *lock(&state.finished) = Some((id, finished));
            *job = None;
        });
        Ok(())
    }
}

/// 任务进行时不让电脑自动睡眠；暂停时允许
fn keep_awake(app: AppHandle, ctl: Arc<Control>, prog: Arc<Progress>) {
    std::thread::spawn(move || {
        let state = app.state::<App>();
        while lock(&state.job).as_ref().is_some_and(|j| Arc::ptr_eq(&j.ctl, &ctl)) {
            let paused = ctl.is_paused();
            prog.mark_paused(paused);
            unsafe { SetThreadExecutionState(if paused { ES_CONTINUOUS } else { ES_CONTINUOUS | ES_SYSTEM_REQUIRED }) };
            std::thread::sleep(Duration::from_millis(300));
        }
        unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
    });
}

// ---------- 设置 ----------

#[tauri::command(async)]
pub fn get_settings(app: State<App>) -> Result<Settings, String> {
    app.settings()
}

#[tauri::command(async)]
pub fn save_settings(app: State<App>, settings: Settings) -> Result<(), String> {
    let job = lock(&app.job);
    let mut previous = lock(&app.settings);
    let previous = previous.as_mut().ok_or("尚未成功读取设置，请重试")?;
    let switched = previous.mode != settings.mode;
    let changed = switched || previous.priority != settings.priority || previous.level != settings.level
        || previous.exclude != settings.exclude || (settings.mode == Mode::Find && previous.roots != settings.roots)
        || (settings.mode == Mode::Compare && previous.compare != settings.compare);
    if changed && job.is_some() {
        return Err("任务结束后再切换".into());
    }
    app.store.save_settings(&settings)?;
    if switched {
        *lock(&app.snapshot) = app.store.snapshot(settings.mode).map(Arc::new);
        lock(&app.probed).clear();
    }
    if changed { app.invalidate(); }
    *previous = settings;
    Ok(())
}

/// 检查用户选的或拖进来的文件夹，返回统一写法
#[tauri::command(async)]
pub fn check_folder(path: String) -> Result<String, String> {
    Ok(scan::check_roots(Mode::Find, &[path])?.remove(0))
}

#[tauri::command(async)]
pub fn check_folders(app: State<App>, paths: Vec<String>) -> Result<Vec<String>, String> {
    let mut exclude = app.settings()?.exclude;
    exclude.push(own_folder(&app.store.dir));
    scan::check_roots_excluding(Mode::Find, &paths, &exclude)
}

#[tauri::command(async)]
pub fn clear_cache(app: State<App>) -> Result<(), String> {
    if lock(&app.job).is_some() {
        return Err("任务结束后再清".into());
    }
    app.cache.clear()
}

// ---------- 任务 ----------

#[tauri::command(async)]
pub fn start_scan(handle: AppHandle, app: State<App>) -> Result<(), String> {
    let settings = app.settings()?;
    let roots = match settings.mode {
        Mode::Find => settings.roots,
        Mode::Compare => settings.compare.to_vec(),
    };
    let mut exclude = settings.exclude;
    exclude.push(own_folder(&app.store.dir));
    // 先检查一遍，有问题马上告诉用户，不用等任务启动
    scan::check_roots_excluding(settings.mode, &roots, &exclude)?;
    let request = Request { mode: settings.mode, roots, exclude, images: settings.images, videos: settings.videos, clips: settings.clips, ai: settings.ai, docs: settings.docs, songs: settings.songs, setups: settings.setups };
    App::start(&handle, JobKind::Scan, None, move |app, ctl, prog| match scan::scan(&request, &app.cache, ctl, prog) {
        Ok(mut snapshot) => {
            // 程序数据目录是内部排除项，界面校验的是用户当时选中的目录。
            snapshot.exclude.pop();
            let seconds = snapshot.stats.seconds;
            match app.store.preserve_bad_ticks(snapshot.mode).and_then(|()| app.set_snapshot(snapshot)) {
                Ok(()) => Finished::Scanned { seconds },
                Err(message) => Finished::ScanFailed { message },
            }
        }
        Err(Failure::Cancelled) => Finished::ScanStopped,
        Err(Failure::Message(message)) => Finished::ScanFailed { message },
    })
}

#[derive(Serialize)]
pub struct Status {
    busy: Option<JobKind>,
    paused: bool,
    stopping: bool,
    progress: Option<ProgressView>,
    finished: Option<Finished>,
    finished_id: Option<u64>,
    result_id: u64,
}

#[tauri::command(async)]
pub fn job_status(app: State<App>) -> Status {
    let job = lock(&app.job);
    let finished = lock(&app.finished);
    Status {
        busy: job.as_ref().map(|j| j.kind),
        paused: job.as_ref().is_some_and(|j| j.ctl.is_paused()),
        stopping: job.as_ref().is_some_and(|j| j.ctl.is_cancelled()),
        progress: job.as_ref().map(|j| j.prog.view()),
        finished: finished.as_ref().map(|(_, done)| done.clone()),
        finished_id: finished.as_ref().map(|(id, _)| *id),
        result_id: app.result_id.load(Relaxed),
    }
}

#[tauri::command(async)]
pub fn pause_job(app: State<App>, paused: bool) {
    if let Some(job) = lock(&app.job).as_ref() {
        if paused {
            job.ctl.pause();
        } else {
            job.ctl.resume();
        }
        job.prog.mark_paused(paused);
    }
}

#[tauri::command(async)]
pub fn stop_job(app: State<App>) {
    if let Some(job) = lock(&app.job).as_ref() {
        job.ctl.cancel();
    }
}

#[tauri::command(async)]
pub fn dismiss_finished(app: State<App>, id: u64) {
    app.dismiss(id);
}

// ---------- 结果 ----------

#[derive(Serialize)]
pub struct ResultView {
    id: u64,
    mode: Mode,
    roots: Vec<String>,
    input_roots: Vec<String>,
    exclude: Vec<String>,
    finished: i64,
    stats: Stats,
    /// 没能检查的，只给前面一部分
    skips: Vec<Problem>,
    #[serde(flatten)]
    view: View,
    ticks: Option<Ticks>,
}

#[tauri::command(async)]
pub fn get_result(app: State<App>) -> Result<Option<ResultView>, String> {
    let Some((id, snapshot, prefs)) = app.selection() else { return Ok(None) };
    let ticks = app.store.ticks(snapshot.mode, snapshot.finished).inspect_err(|_| {
        *lock(&app.plan) = None;
    })?;
    let view = build(&snapshot, &prefs);
    Ok(Some(ResultView {
        id,
        mode: snapshot.mode,
        roots: snapshot.roots.clone(),
        input_roots: snapshot.input_roots.clone(),
        exclude: snapshot.exclude.clone(),
        finished: snapshot.finished,
        stats: snapshot.stats.clone(),
        skips: snapshot
            .skips
            .iter()
            .take(SHOWN_SKIPS)
            .map(|s| Problem { path: s.path.clone(), reason: s.reason.text().into() })
            .collect(),
        ticks,
        view,
    }))
}

#[tauri::command(async)]
pub fn save_ticks(app: State<App>, ticks: Ticks) -> Result<(), String> {
    // 存的时候结果可能已经换了，对不上就不存
    match lock(&app.snapshot).as_ref().filter(|s| s.finished == ticks.finished).map(|s| s.mode) {
        Some(mode) => app.store.save_ticks(mode, &ticks),
        None => Ok(()),
    }
}

#[tauri::command(async)]
pub fn export_result(app: State<App>, path: String, ticks: Ticks) -> Result<(), String> {
    let (_, snapshot, prefs) = app.selection().filter(|(_, s, _)| s.finished == ticks.finished)
        .ok_or("结果已经有变化，请重新导出")?;
    let view = build(&snapshot, &prefs);
    export::write(Path::new(&path), &snapshot, &view, &ticks)
}

fn item_path(snapshot: &Snapshot, key: u32) -> Result<String, String> {
    ((key as usize) < snapshot.files.len()).then(|| snapshot.file_path(key)).ok_or_else(|| "列表已经更新，请再点一次".into())
}

/// 图片预览，长边不超过 `edge`。每一份都读它自己的文件，不拿别的副本顶替
#[tauri::command(async)]
pub fn load_picture(app: State<App>, key: u32, edge: u32, frame: Option<u32>) -> Result<tauri::ipc::Response, String> {
    let path = item_path(&*app.current()?, key)?;
    Ok(tauri::ipc::Response::new(picture::load_frame(&path, edge, frame.unwrap_or(0))?.to_bytes()))
}

/// 视频在 `part`（0 到 1，按时长算）处的画面
#[tauri::command(async)]
pub fn load_frame(app: State<App>, key: u32, part: f64, edge: u32) -> Result<tauri::ipc::Response, String> {
    let snapshot = app.current()?;
    let path = item_path(&snapshot, key)?;
    let ctl = Control::default();
    let explain = |e: VideoFail| match e {
        VideoFail::NoTool => "没找到 ffmpeg.exe，看不了视频画面".to_string(),
        _ if !winfs::exists(&path) => "文件已经不在了".into(),
        _ => "这个视频打不开，没法预览".into(),
    };
    let file = &snapshot.files[key as usize];
    let known = snapshot.contents[file.content as usize].media.clone().or_else(|| lock(&app.probed).get(&path).cloned());
    let media = match known {
        Some(media) => media,
        None => {
            let media = video::probe(&path, snapshot.file_size(file), &ctl).map_err(explain)?;
            lock(&app.probed).insert(path.clone(), media.clone());
            media
        }
    };
    let at = media.seconds as f64 * part.clamp(0.0, 0.995);
    let picture = video::preview(&path, &media, at, edge.clamp(16, 2048), &ctl).map_err(explain)?;
    Ok(tauri::ipc::Response::new(picture.to_bytes()))
}

/// 两份文档并排看差别，每次都重新读文件
#[tauri::command(async)]
pub fn compare_texts(app: State<App>, a: u32, b: u32) -> Result<Difference, String> {
    let snapshot = app.current()?;
    let read = |key: u32| -> Result<String, String> {
        let path = item_path(&snapshot, key)?;
        texts::open(&path, &Control::default()).map(|t| t.0).map_err(|e| match e {
            TextFail::Reason(reason) => format!("{}：{path}", reason.text()),
            TextFail::Cancelled => "已经停下".into(),
        })
    };
    Ok(difference::compare(read(a)?, read(b)?))
}

#[tauri::command(async)]
pub fn open_item(app: State<App>, key: u32) -> Result<(), String> {
    let path = item_path(&*app.current()?, key)?;
    if is_executable(&path) {
        return Err("这是会直接运行的程序，为安全起见只能打开它所在的文件夹".into());
    }
    if !winfs::exists(&path) {
        return Err("文件已经不在了".into());
    }
    tauri_plugin_opener::open_path(&path, None::<&str>).map_err(|e| format!("打不开：{e}"))
}

#[tauri::command(async)]
pub fn reveal_item(app: State<App>, key: u32) -> Result<(), String> {
    let path = item_path(&*app.current()?, key)?;
    if !winfs::exists(&path) {
        return Err("文件已经不在了".into());
    }
    tauri_plugin_opener::reveal_item_in_dir(&path).map_err(|e| format!("打不开所在文件夹：{e}"))
}

// ---------- 删除 ----------

#[derive(Serialize)]
pub struct PlanView {
    token: u64,
    keys: Vec<u32>,
    last_copies: Vec<u32>,
    keepers: HashMap<u32, u32>,
    #[serde(flatten)]
    checks: PlanChecks,
    /// 不能处理的总数，清单只给前面一部分
    blocked_count: u64,
    summary: Summary,
}

#[derive(Default, Serialize)]
struct PlanChecks {
    setup_checks: HashMap<u32, SetupFacts>,
    clip_warnings: HashMap<u32, String>,
    media_checks: HashMap<u32, MediaCheck>,
}

/// 方案可能因附加流等条件改用其他保留件。确认时只展示与实际保留件的比较。
fn plan_checks(snapshot: &Snapshot, category: Category, plan: &Plan) -> PlanChecks {
    let mut checks = PlanChecks::default();
    if plan.keepers.is_empty() { return checks; }
    let media = match category {
        Category::Images => Some(MediaList::Images),
        Category::Videos => Some(MediaList::Videos),
        Category::Ai => Some(MediaList::Ai),
        Category::Songs => Some(MediaList::Songs),
        _ => None,
    };
    if let Some(list) = media {
        checks.media_checks = export::media_checks(snapshot, list, plan);
        return checks;
    }
    let content = |key: u32| snapshot.files[key as usize].content as usize;
    for (&victim, &keeper) in &plan.keepers {
        let (a, b) = (content(victim), content(keeper));
        let (current, kept) = (&snapshot.contents[a], &snapshot.contents[b]);
        if category == Category::Setups {
            if let Some((s, k)) = current.setup.as_ref().zip(kept.setup.as_ref()) {
                checks.setup_checks.insert(victim, setup_facts(s, k, a == b));
            }
        } else if category == Category::Clips {
            let warning = match current.media.as_ref().zip(kept.media.as_ref()) {
                Some((m, k)) => clip_warning(m, k),
                None => Some("未核对音轨和字幕，请检查两份原件".into()),
            };
            if let Some(warning) = warning { checks.clip_warnings.insert(victim, warning); }
        }
    }
    checks
}

/// 只算清楚会动哪些、有什么问题，不动任何文件。界面拿它给用户确认
#[tauri::command(async)]
pub fn plan_remove(app: State<App>, category: Category, keys: Vec<u32>, action: Action, result_id: u64) -> Result<PlanView, String> {
    let (snapshot, prefs) = app.require_result(result_id)?;
    let plan = match category {
        Category::Files => remove::plan(&snapshot, &keys, action),
        Category::Images => remove::plan_similar(&snapshot, &build(&snapshot, &prefs).images, &keys, action),
        Category::Videos => remove::plan_similar(&snapshot, &build(&snapshot, &prefs).videos, &keys, action),
        Category::Clips => remove::plan_similar(&snapshot, &build(&snapshot, &prefs).clips, &keys, action),
        Category::Ai => remove::plan_similar(&snapshot, &build(&snapshot, &prefs).ai, &keys, action),
        Category::Docs => remove::plan_similar(&snapshot, &build(&snapshot, &prefs).docs, &keys, action),
        Category::Songs => remove::plan_similar(&snapshot, &build(&snapshot, &prefs).songs, &keys, action),
        Category::Setups => remove::plan_similar(&snapshot, &build(&snapshot, &prefs).setups, &keys, action),
    };
    let token = app.next_plan.fetch_add(1, Relaxed);
    let mut summary = plan.summary.clone();
    let blocked_count = summary.blocked.len() as u64;
    summary.blocked.truncate(SHOWN_PROBLEMS);
    let job = lock(&app.job);
    if job.is_some() || app.result_id.load(Relaxed) != result_id {
        return Err("结果已经有变化，请重新确认".into());
    }
    let keys = plan.keys();
    let last_copies = plan.last_copies(&snapshot);
    let keepers = plan.keepers.clone();
    let checks = plan_checks(&snapshot, category, &plan);
    *lock(&app.plan) = Some((token, result_id, snapshot, plan));
    Ok(PlanView { token, keys, last_copies, keepers, checks, blocked_count, summary })
}

/// 执行用户刚刚确认过的那份方案；方案只能用一次
#[tauri::command(async)]
pub fn start_remove(handle: AppHandle, app: State<App>, token: u64) -> Result<(), String> {
    let expired = || "结果已经有变化，请重新确认".to_string();
    let (saved, id, snapshot, plan) = lock(&app.plan).take().ok_or_else(expired)?;
    if saved != token || !Arc::ptr_eq(&snapshot, &app.current()?) {
        return Err(expired());
    }
    if plan.is_empty() {
        return Err("没有能处理的文件".into());
    }
    App::start(&handle, JobKind::Remove, Some(id), move |app, ctl, prog| {
        let mut log = Log::open(&app.store.log_path());
        let mut outcome = remove::execute(&snapshot, &plan, ctl, prog, &mut log);
        let mut updated = Snapshot::clone(&snapshot);
        remove::apply(&mut updated, &outcome);
        if let Err(message) = app.set_snapshot(updated) {
            outcome.problems.push(Problem { path: String::new(), reason: message });
        }
        let problem_count = outcome.problems.len() as u64;
        outcome.problems.truncate(SHOWN_PROBLEMS);
        Finished::Removed {
            action: plan.action,
            files: outcome.files,
            bytes: outcome.bytes,
            stopped: outcome.cancelled,
            problems: outcome.problems,
            problem_count,
            no_recycle: plan.summary.no_recycle,
        }
    })
}

#[tauri::command(async)]
pub fn open_log(app: State<App>) -> Result<(), String> {
    let path = app.store.latest_log();
    if !path.exists() {
        return Err("还没有删除过文件".into());
    }
    tauri_plugin_opener::open_path(&path, None::<&str>).map_err(|e| format!("打不开：{e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::windows::fs::OpenOptionsExt;

    #[test]
    fn confirm_compares_media_to_the_bound_keeper_in_both_directions() {
        use crate::model::{Alike, Pair, Song, Twin};
        let dir = std::env::temp_dir().join(format!("chachong-media-checks-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        for n in 0..3 {
            for suffix in ["first", "backup"] {
                let path = dir.join(format!("{n}-{suffix}.dat"));
                fs::write(&path, [n as u8; 32]).unwrap();
                if n != 0 { fs::write(format!("{}:mark", path.display()), "mark").unwrap(); }
            }
        }
        let request = Request {
            mode: Mode::Find, roots: vec![dir.to_string_lossy().into_owned()], exclude: vec![],
            images: false, videos: false, docs: false, clips: false, songs: false, ai: false, setups: false,
        };
        let cache = Cache::open(Path::new(":memory:")).unwrap();
        let mut snap = scan::scan(&request, &cache, &Control::default(), &Progress::default()).unwrap();
        let view = build(&snap, &Prefs::default());
        let mut group = view.groups[0].clone();
        group.items = view.groups.iter().flat_map(|g| &g.items).filter(|i| i.name.ends_with("first.dat")).cloned().collect();
        group.items.sort_by_key(|i| i.name.clone());
        let (full, crop) = (group.items[1].key, group.items[2].key);
        let (a, b) = (snap.files[full as usize].content, snap.files[crop as usize].content);
        for x in &group.items {
            for y in &group.items {
                group.direct.insert((snap.files[x.key as usize].content, snap.files[y.key as usize].content));
            }
        }
        for (id, seconds) in [(a, 52.0), (b, 26.0)] {
            let content = &mut snap.contents[id as usize];
            content.media = Some(Media { width: 480, height: 360, ..Default::default() });
            content.song = Some(Song { seconds, tracks: 1, ..Default::default() });
        }
        snap.pairs.push(Pair { a, b, score: 99.0, differing_frames: 0, missing: None });
        snap.ai.push(Alike { a, b, score: 99.0, first_inside: false,
            place: crate::fit::Place { w: 0.7, h: 0.7, x: 0.1, y: 0.2, turns: 2, mirrored: true } });
        snap.songs.push(Twin { a, b, score: 100.0, share: 100.0, gone: (26.0, 0.0), speed_adjusted: false });
        for action in [Action::Recycle, Action::Delete] {
            for (victim, keeper) in [(full, crop), (crop, full)] {
                let plan = remove::plan_similar(&snap, std::slice::from_ref(&group), &[victim], action);
                assert_eq!(plan.keepers[&victim], keeper);
                let image = plan_checks(&snap, Category::Images, &plan);
                assert!(image.media_checks[&victim].media_warning.as_ref().unwrap().contains("局部标记"));
                let ai = plan_checks(&snap, Category::Ai, &plan).media_checks[&victim].ai.unwrap();
                assert!(ai.turned && ai.mirrored);
                assert_eq!(ai.more.map(f32::round), (victim == full).then_some(49.0));
                assert_eq!(ai.part.map(f32::round), (victim == crop).then_some(49.0));
                let songs = plan_checks(&snap, Category::Songs, &plan);
                let song = songs.media_checks[&victim].song.as_ref().unwrap();
                assert_eq!((song.only, song.lacks), if victim == full { (26.0, 0.0) } else { (0.0, 26.0) });
            }
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn setup_warning_uses_the_keeper_with_the_matching_stream() {
        use std::io::Write;
        // 系统临时文件夹通常位于 AppData，扫描器按规则不在其中识别安装包。
        let dir = Path::new(&std::env::var_os("USERPROFILE").unwrap()).join(format!("chachong-plan-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        for n in 1..=3 {
            let path = dir.join(format!("package-1.{n}.apk"));
            let mut zip = zip::ZipWriter::new(fs::File::create(&path).unwrap());
            zip.start_file("AndroidManifest.xml", zip::write::SimpleFileOptions::default()).unwrap();
            write!(zip, r#"<manifest xmlns:android="http://schemas.android.com/apk/res/android" package="org.sensor.tool" android:versionCode="10{n}" android:versionName="1.{n}"/>"#).unwrap();
            zip.finish().unwrap();
            if n <= 2 { fs::write(format!("{}:marker", path.display()), "marker").unwrap(); }
        }
        let request = Request {
            mode: Mode::Find, roots: vec![dir.to_string_lossy().into_owned()], exclude: vec![],
            images: false, videos: false, docs: false, clips: false, songs: false, ai: false, setups: true,
        };
        let cache = Cache::open(Path::new(":memory:")).unwrap();
        let snap = scan::scan(&request, &cache, &Control::default(), &Progress::default()).unwrap();
        let groups = build(&snap, &Prefs::default()).setups;
        let mid = groups[0].items.iter().find(|i| i.name.contains("1.2")).unwrap();
        assert_eq!(mid.setup.as_ref().unwrap().age, crate::view::Age::Older);
        let plan = remove::plan_similar(&snap, &groups, &[mid.key], Action::Delete);
        assert!(snap.file_path(plan.keepers[&mid.key]).ends_with("1.1.apk"));
        let checks = plan_checks(&snap, Category::Setups, &plan);
        assert_eq!(checks.setup_checks[&mid.key].age, crate::view::Age::Newer);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn result_ids_bind_the_selection_to_the_displayed_snapshot() {
        let dir = std::env::temp_dir().join(format!("chachong-result-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let app = App::new(Store::new(dir.join("store")).unwrap()).unwrap();
        let data = dir.join("files");
        fs::create_dir(&data).unwrap();
        let request = Request {
            mode: Mode::Find, roots: vec![data.to_string_lossy().into_owned()], exclude: vec![],
            images: false, videos: false, docs: false, clips: false, songs: false, ai: false, setups: false,
        };
        for name in ["a.dat", "b.dat"] {
            fs::write(data.join(name), b"test").unwrap();
        }
        let scan = || scan::scan(&request, &app.cache, &Control::default(), &Progress::default()).unwrap();
        *lock(&app.settings) = Some(Settings { roots: request.roots.clone(), ..Default::default() });
        app.set_snapshot(scan()).unwrap();
        let (old, snapshot, _) = app.selection().unwrap();
        let plan = remove::plan(&snapshot, &[1], Action::Delete);
        *lock(&app.plan) = Some((1, old, snapshot, plan));
        fs::rename(data.join("b.dat"), data.join("c.dat")).unwrap();
        app.set_snapshot(scan()).unwrap();
        assert!(app.require_result(old).is_err());
        assert!(lock(&app.plan).is_none());
        let (latest, current, _) = app.selection().unwrap();
        assert_eq!(current.files[1].name, "c.dat");
        assert!(app.require_result(latest).is_ok());
        lock(&app.settings).as_mut().unwrap().roots.clear();
        assert!(app.selection().is_none() && app.require_result(latest).is_err());
        lock(&app.settings).as_mut().unwrap().roots = request.roots.clone();
        lock(&app.settings).as_mut().unwrap().exclude = request.roots.clone();
        let rejected = Request { exclude: request.roots.clone(), ..request };
        assert!(scan::scan(&rejected, &app.cache, &Control::default(), &Progress::default()).is_err());
        assert!(app.selection().is_none() && app.require_result(latest).is_err());
        app.store.save_settings(&app.settings().unwrap()).unwrap();
        app.invalidate();
        assert!(app.require_result(latest).is_err());
        drop(app);
        let hold = fs::OpenOptions::new().read(true).share_mode(0).open(dir.join("store/settings.json")).unwrap();
        let reopened = App::new(Store::new(dir.join("store")).unwrap()).unwrap();
        assert!(reopened.settings().is_err() && lock(&reopened.settings).is_none());
        drop(hold);
        assert_eq!(reopened.settings().unwrap().exclude, rejected.exclude);
        assert!(reopened.selection().is_none() && reopened.current().is_err());
        *lock(&reopened.finished) = Some((3, Finished::ScanStopped));
        reopened.dismiss(2);
        assert_eq!(lock(&reopened.finished).as_ref().unwrap().0, 3);
        reopened.dismiss(3);
        assert!(lock(&reopened.finished).is_none());
        drop(reopened);
        fs::remove_dir_all(dir).unwrap();
    }
}
