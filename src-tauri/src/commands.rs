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
use crate::view::{build, Prefs, View};
use crate::video::{self, VideoFail};
use crate::difference::{self, Difference};
use crate::words::TextFail;
use crate::{export, picture, texts, winfs};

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
    settings: Mutex<Settings>,
    snapshot: Mutex<Option<Arc<Snapshot>>>,
    /// 每次结果有变化就加一，界面靠它知道要不要重新取
    result_id: AtomicU64,
    job: Mutex<Option<Job>>,
    finished: Mutex<Option<Finished>>,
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
        let settings = store.settings();
        let snapshot = store.snapshot(settings.mode).map(Arc::new);
        Ok(App {
            store,
            cache,
            settings: Mutex::new(settings),
            result_id: AtomicU64::new(snapshot.is_some() as u64),
            snapshot: Mutex::new(snapshot),
            job: Mutex::new(None),
            finished: Mutex::new(None),
            plan: Mutex::new(None),
            next_plan: AtomicU64::new(1),
            probed: Mutex::default(),
        })
    }

    /// 结果编号、分组设置和文件编号必须来自同一时刻。
    fn selection(&self) -> Option<(u64, Arc<Snapshot>, Prefs)> {
        let settings = lock(&self.settings);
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
            *lock(&state.finished) = Some(finished);
            *lock(&state.job) = None;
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
pub fn get_settings(app: State<App>) -> Settings {
    lock(&app.settings).clone()
}

#[tauri::command(async)]
pub fn save_settings(app: State<App>, settings: Settings) -> Result<(), String> {
    let job = lock(&app.job);
    let mut previous = lock(&app.settings);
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
pub fn check_folders(paths: Vec<String>) -> Result<Vec<String>, String> {
    scan::check_roots(Mode::Find, &paths)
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
    let settings = lock(&app.settings).clone();
    let roots = match settings.mode {
        Mode::Find => settings.roots,
        Mode::Compare => settings.compare.to_vec(),
    };
    // 先检查一遍，有问题马上告诉用户，不用等任务启动
    scan::check_roots(settings.mode, &roots)?;
    let mut exclude = settings.exclude;
    exclude.push(own_folder(&app.store.dir));
    let request = Request { mode: settings.mode, roots, exclude, images: settings.images, videos: settings.videos, clips: settings.clips, ai: settings.ai, docs: settings.docs, songs: settings.songs, setups: settings.setups };
    App::start(&handle, JobKind::Scan, None, move |app, ctl, prog| match scan::scan(&request, &app.cache, ctl, prog) {
        Ok(mut snapshot) => {
            // 程序数据目录是内部排除项，界面校验的是用户当时选中的目录。
            snapshot.exclude.pop();
            let seconds = snapshot.stats.seconds;
            match app.set_snapshot(snapshot) {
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
    result_id: u64,
}

#[tauri::command(async)]
pub fn job_status(app: State<App>) -> Status {
    let job = lock(&app.job);
    Status {
        busy: job.as_ref().map(|j| j.kind),
        paused: job.as_ref().is_some_and(|j| j.ctl.is_paused()),
        stopping: job.as_ref().is_some_and(|j| j.ctl.is_cancelled()),
        progress: job.as_ref().map(|j| j.prog.view()),
        finished: lock(&app.finished).clone(),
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
pub fn dismiss_finished(app: State<App>) {
    *lock(&app.finished) = None;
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
pub fn get_result(app: State<App>) -> Option<ResultView> {
    let (id, snapshot, prefs) = app.selection()?;
    let view = build(&snapshot, &prefs);
    Some(ResultView {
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
        ticks: app.store.ticks(snapshot.mode, snapshot.finished),
        view,
    })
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
    /// 不能处理的总数，清单只给前面一部分
    blocked_count: u64,
    summary: Summary,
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
    *lock(&app.plan) = Some((token, result_id, snapshot, plan));
    Ok(PlanView { token, keys, last_copies, keepers, blocked_count, summary })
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
        lock(&app.settings).roots = request.roots.clone();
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
        lock(&app.settings).roots.clear();
        assert!(app.selection().is_none() && app.require_result(latest).is_err());
        lock(&app.settings).roots = request.roots.clone();
        lock(&app.settings).exclude = request.roots.clone();
        let rejected = Request { exclude: request.roots.clone(), ..request };
        assert!(scan::scan(&rejected, &app.cache, &Control::default(), &Progress::default()).is_err());
        assert!(app.selection().is_none() && app.require_result(latest).is_err());
        app.store.save_settings(&lock(&app.settings)).unwrap();
        app.invalidate();
        assert!(app.require_result(latest).is_err());
        drop(app);
        let reopened = App::new(Store::new(dir.join("store")).unwrap()).unwrap();
        assert!(reopened.selection().is_none() && reopened.current().is_err());
        drop(reopened);
        fs::remove_dir_all(dir).unwrap();
    }
}
