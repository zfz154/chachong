//! 扫描：先清点文件，再按“大小 → 抽样 → 完整内容”逐级比对。
//! 只有整个文件从头到尾读过、内容编号一致，才算相同。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::windows::fs::{FileExt, MetadataExt};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::Mutex;

use rayon::prelude::*;

use crate::cache::{Cache, Known, Row, Writer};
use crate::ai;
use crate::clips;
use crate::control::{Cancelled, Control, Phase, Progress};
use crate::look::{self, Kind};
use crate::model::*;
use crate::places::*;
use crate::setups;
use crate::songs;
use crate::texts;
use crate::winfs::{self, handle_info, join, verbatim, Identity, Reason, Volume};

/// 这么小的文件直接整个读，不用先抽样
pub(crate) const SMALL: u64 = 128 * 1024;
/// 抽样时在开头、中间、结尾各读这么多
const SAMPLE: usize = 16 * 1024;
const CHUNK: usize = 1024 * 1024;
/// “没能检查”的清单最多存这么多条，总数另外计
const MAX_SKIPS: usize = 20_000;
/// 两秒以内的时间差当作相同：U 盘和网络盘记录的时间没有那么精确
pub const SAME_TIME: u64 = 2 * 10_000_000;

const ATTR_OFFLINE: u32 = 0x1000;
const ATTR_RECALL_ON_OPEN: u32 = 0x4_0000;
const ATTR_RECALL_ON_DATA_ACCESS: u32 = 0x40_0000;
pub(crate) const GUARDED_ATTRIBUTES: u32 = 0x1 | 0x2 | 0x4; // 只读、隐藏、系统

pub struct Request {
    pub mode: Mode,
    pub roots: Vec<String>,
    pub exclude: Vec<String>,
    /// 要不要找看着像的图片、视频（对比两个文件夹时不找）
    pub images: bool,
    pub videos: bool,
    /// 要不要找从长视频里剪出来的片段；要先看过视频，所以 `videos` 也得开着
    pub clips: bool,
    /// 用 AI 找裁过、翻转、调过色的；只看开了比较的图片、视频
    pub ai: bool,
    /// 要不要比文档里的文字
    pub docs: bool,
    /// 要不要听音乐，找同一首歌的不同版本
    pub songs: bool,
    /// 要不要找同一个软件的新旧安装包
    pub setups: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Failure {
    Cancelled,
    Message(String),
}

impl From<Cancelled> for Failure {
    fn from(_: Cancelled) -> Self {
        Failure::Cancelled
    }
}

// ---------- 起点 ----------

/// 检查并整理要扫的文件夹：去掉重复的和被别的包含的
pub fn check_roots(mode: Mode, roots: &[String]) -> Result<Vec<String>, String> {
    check_roots_excluding(mode, roots, &[])
}

pub fn check_roots_excluding(mode: Mode, roots: &[String], exclude: &[String]) -> Result<Vec<String>, String> {
    let mut selected = select_roots(mode, roots, &exclusion_rules(roots, exclude))?;
    selected.roots.extend(selected.projects.into_iter().map(|(path, _)| path));
    Ok(selected.roots)
}

struct Selection {
    roots: Vec<String>,
    skipped: u64,
    // 已被上级覆盖的项目资料入口，保留选择意图，但不重复遍历。
    projects: Vec<(String, String)>,
}

fn select_roots(mode: Mode, roots: &[String], rules: &Exclusions) -> Result<Selection, String> {
    let mut list = Vec::new();
    let mut actual = Vec::new();
    let mut skipped = 0;
    let system = Exclusions::new([]);
    for input in roots {
        let root = winfs::normalize(input)?;
        if !winfs::is_dir(&root) {
            return Err(format!("打不开这个文件夹：{root}"));
        }
        if is_system_dir(&root) {
            return Err(format!("这是 Windows 系统文件夹，不扫描：{root}"));
        }
        let resolved = winfs::resolved(&root).map_err(|_| format!("无法确定文件夹的实际位置：{root}"))?;
        if system.skips_root(&root) || system.skips_root(&resolved) {
            return Err(format!("这是回收站或系统保留目录，不扫描：{root}"));
        }
        // 已排除的联接不能代表另一个有效起点。先排除，再合并重叠路径。
        if rules.skips_root(&root) || rules.skips_root(&resolved) {
            skipped += 1;
            continue;
        }
        actual.push(resolved);
        list.push(root);
    }
    if skipped != 0 && (mode == Mode::Compare || list.is_empty()) {
        return Err("选中的文件夹已被排除，请检查设置里的“不扫描的文件夹”".into());
    }
    if mode == Mode::Compare {
        let [a, b] = list.as_slice() else {
            return Err("请选好两个文件夹".into());
        };
        let same = winfs::folder_identity(a).zip(winfs::folder_identity(b)).is_some_and(|(x, y)| x == y);
        if same_path(a, b) || same || same_path(&actual[0], &actual[1]) {
            return Err("两边选的是同一个文件夹".into());
        }
        if is_inside(a, b) || is_inside(b, a) || is_inside(&actual[0], &actual[1]) || is_inside(&actual[1], &actual[0]) {
            return Err("一个文件夹在另一个里面，没法对比".into());
        }
        return Ok(Selection { roots: list, skipped, projects: vec![] });
    }
    let mut kept: Vec<String> = Vec::new();
    let mut projects = Vec::new();
    let shared = SharedPlaces::load();
    let identities: Vec<_> = list.iter().map(|r| winfs::folder_identity(r)).collect();
    for (i, root) in list.iter().enumerate() {
        let duplicate = actual.iter().enumerate().any(|(j, other)| {
            // 优先使用显式选中的真实入口。联接在前也不能挤掉它。
            let rank = |n: usize| (!same_path(&list[n], &actual[n]), n);
            rank(j) < rank(i) && same_path(&actual[i], other)
                && identities[i].zip(identities[j]).is_none_or(|(a, b)| a == b)
        });
        if duplicate { continue; }
        if !actual.iter().any(|other| is_inside(&actual[i], other)) {
            kept.push(root.clone());
        } else if protect_parents(&join(&actual[i], ""), &shared).0 == Some(Protect::Project)
            // 已选项目本身就会比正文，下面的联接或子目录不能再多一个入口。
            && !actual.iter().any(|other| is_inside(&actual[i], other)
                && protect_parents(&join(other, ""), &shared).0 == Some(Protect::Project))
        {
            projects.push((root.clone(), actual[i].clone()));
        }
    }
    if kept.is_empty() {
        return Err("先添加要查的文件夹".into());
    }
    Ok(Selection { roots: kept, skipped, projects })
}

// ---------- 清点 ----------

struct RawFile {
    compared: bool,
    dir: u32,
    name: String,
    size: u64,
    mtime: u64,
    ctime: u64,
    attributes: u32,
}

#[derive(Default)]
struct Listing {
    files: Vec<(String, u64, u64, u64, u32)>,
    folders: Vec<(String, u32)>,
    skips: Vec<Skip>,
    markers: Markers,
    links: u64,
    excluded: u64,
}

fn list_dir(path: &str, rules: &Exclusions) -> Listing {
    let mut out = Listing::default();
    let fail = |out: &mut Listing, path: String, reason: Reason, dir: bool| {
        out.skips.push(Skip { path, reason, dir });
    };
    let entries = match fs::read_dir(verbatim(path)) {
        Ok(entries) => entries,
        Err(e) => {
            fail(&mut out, path.to_string(), Reason::of(&e), true);
            return out;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                fail(&mut out, path.to_string(), Reason::of(&e), true);
                break;
            }
        };
        let raw_name = entry.file_name();
        let Some(name) = raw_name.to_str() else {
            fail(&mut out, join(path, &raw_name.to_string_lossy()), Reason::BadName, false);
            continue;
        };
        let meta = match entry.metadata() {
            Ok(meta) => meta,
            Err(e) => {
                fail(&mut out, join(path, name), Reason::of(&e), false);
                continue;
            }
        };
        out.markers.observe(name, meta.file_type().is_file());
        if meta.file_type().is_symlink() {
            // 链接指向的内容在别处，进去会重复计数，删错就是删原件
            out.links += 1;
        } else if meta.is_dir() {
            if rules.skips_dir(path, name) {
                out.excluded += 1;
            } else {
                out.folders.push((name.to_string(), meta.file_attributes() & DIRECTORY_ATTRIBUTES));
            }
        } else {
            if is_junk(name) || rules.skips_file(path, name) {
                continue;
            }
            if meta.file_attributes() & (ATTR_OFFLINE | ATTR_RECALL_ON_OPEN | ATTR_RECALL_ON_DATA_ACCESS) != 0 {
                // 读它会触发下载，所以不碰
                fail(&mut out, join(path, name), Reason::OnlineOnly, false);
            } else {
                out.files.push((name.to_string(), meta.file_size(), meta.last_write_time(), meta.creation_time(),
                    meta.file_attributes() & GUARDED_ATTRIBUTES));
            }
        }
    }
    out
}

#[derive(Default)]
struct Tree {
    project_docs: HashSet<u32>,
    dirs: Vec<DirRec>,
    // 入口上级只增加删除保护。实际目录决定内容是否参与比对，避免联接遮挡显式起点。
    aliases: Vec<(Option<Protect>, u32)>,
    files: Vec<RawFile>,
    skips: Vec<Skip>,
    stats: Stats,
    /// 有候选在读取时失败。另一侧同大小且未找到匹配的文件也不能断定是独有的。
    unread: HashSet<u32>,
    unread_sizes: [HashSet<u64>; 2],
    incomplete_listing: [bool; 2],
}

fn add_skips(list: &mut Vec<Skip>, stats: &mut Stats, new: Vec<Skip>) {
    stats.skipped += new.len() as u64;
    let room = MAX_SKIPS.saturating_sub(list.len());
    list.extend(new.into_iter().take(room));
}

fn walk(roots: &[String], actual: &[String], projects: &[(String, String)], volumes: &[Volume], rules: &Exclusions, ctl: &Control, prog: &Progress) -> Result<Tree, Failure> {
    let shared = SharedPlaces::load();
    let threads = if volumes.iter().any(|v| v.spinning) { 4 } else { 8 };
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build()
        .map_err(|e| Failure::Message(format!("启动扫描失败：{e}")))?;

    let mut tree = Tree::default();
    let mut level: Vec<(u32, String)> = Vec::new();
    for (i, root) in roots.iter().enumerate() {
        let (protect, attributes) = protect_from_above(&actual[i], &shared);
        tree.aliases.push(if same_path(root, &actual[i]) { (None, 0) } else { protect_from_above(root, &shared) });
        tree.dirs.push(DirRec {
            parent: NO_PARENT,
            name: root.clone(),
            root: i as u16,
            protect,
            attributes,
            loose_program: false,
        });
        level.push((i as u32, root.clone()));
    }

    while !level.is_empty() {
        let listings: Vec<Result<Listing, Cancelled>> = pool.install(|| {
            level
                .par_iter()
                .map(|(_, path)| {
                    ctl.checkpoint()?;
                    prog.set_current(path);
                    let listing = list_dir(path, rules);
                    prog.files_found.fetch_add(listing.files.len() as u64, Relaxed);
                    prog.bytes_found.fetch_add(listing.files.iter().map(|f| f.1).sum(), Relaxed);
                    Ok(listing)
                })
                .collect()
        });
        let mut next = Vec::new();
        for ((id, path), listing) in level.into_iter().zip(listings) {
            let listing = listing?;
            let dir = &mut tree.dirs[id as usize];
            let index = dir.root as usize;
            if shared.contains(&path) || (dir.parent == NO_PARENT && shared.contains(&actual[index])) {
                dir.loose_program = listing.markers.program;
            } else {
                dir.protect = stronger(dir.protect, listing.markers.protection());
            }
            let (root, protect, attributes) = (dir.root, dir.protect, dir.attributes);
            if protect == Some(Protect::Project) && (dir.parent == NO_PARENT
                || tree.project_docs.contains(&dir.parent)
                || (!projects.is_empty() && {
                    let real = join(&actual[index], path[roots[index].len()..].trim_start_matches('\\'));
                    projects.iter().any(|(_, folder)| same_path(folder, &real))
                }))
            {
                tree.project_docs.insert(id);
            }
            tree.stats.folders += listing.folders.len() as u64;
            tree.stats.links += listing.links;
            tree.stats.excluded += listing.excluded;
            let side = &mut tree.stats.sides[root.min(1) as usize];
            if roots.len() == 2 && !listing.skips.is_empty() {
                tree.incomplete_listing[root as usize] = true;
            }
            for skip in &listing.skips {
                if skip.dir { side.unknown_dirs += 1; }
                else { side.files += 1; side.unchecked += 1; }
            }
            add_skips(&mut tree.skips, &mut tree.stats, listing.skips);
            for (name, size, mtime, ctime, attributes) in listing.files {
                tree.stats.files += 1;
                tree.stats.bytes += size;
                tree.files.push(RawFile { dir: id, name, size, mtime, ctime, attributes, compared: false });
            }
            for (name, child_attrs) in listing.folders {
                let child = tree.dirs.len() as u32;
                next.push((child, join(&path, &name)));
                tree.dirs.push(DirRec {
                    parent: id,
                    protect: stronger(protect, protect_by_name(&name)),
                    attributes: attributes | child_attrs,
                    name,
                    root,
                    loose_program: false,
                });
            }
        }
        level = next;
    }
    Ok(tree)
}

// ---------- 读取内容 ----------

#[derive(Debug)]
pub enum ReadFail {
    Cancelled,
    Reason(Reason),
}

impl From<io::Error> for ReadFail {
    fn from(e: io::Error) -> Self {
        ReadFail::Reason(Reason::of(&e))
    }
}

impl From<Cancelled> for ReadFail {
    fn from(_: Cancelled) -> Self {
        ReadFail::Cancelled
    }
}

/// 从头到尾读完整个文件，算出内容编号
pub fn hash_whole(file: &mut File, size: u64, ctl: &Control, on_read: &dyn Fn(u64)) -> Result<Hash, ReadFail> {
    thread_local!(static BUFFER: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) });
    BUFFER.with_borrow_mut(|buffer| {
        buffer.resize(CHUNK, 0);
        let mut hasher = blake3::Hasher::new();
        let mut total = 0u64;
        loop {
            ctl.checkpoint()?;
            let n = file.read(buffer)?;
            if n == 0 {
                break;
            }
            hasher.update(&buffer[..n]);
            total += n as u64;
            on_read(n as u64);
        }
        if total != size {
            return Err(ReadFail::Reason(Reason::Changed));
        }
        Ok(*hasher.finalize().as_bytes())
    })
}

pub(crate) fn sample(file: &File, size: u64) -> io::Result<Hash> {
    let mut hasher = blake3::Hasher::new();
    let mut buffer = [0u8; SAMPLE];
    for start in [0, (size - SAMPLE as u64) / 2, size - SAMPLE as u64] {
        let mut filled = 0;
        while filled < SAMPLE {
            let n = file.seek_read(&mut buffer[filled..], start + filled as u64)?;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            filled += n;
        }
        hasher.update(&buffer);
    }
    Ok(*hasher.finalize().as_bytes())
}

#[derive(Clone)]
pub(crate) struct Candidate {
    pub file: u32,
    pub root: u16,
    pub path: String,
    pub size: u64,
    pub mtime: u64,
    pub cache_stamp: u64,
}

/// 打开一个文件读取内容；读的过程中有变化就不算数。第二个返回值表示能不能记进缓存
fn examine(c: &Candidate, whole: bool, ctl: &Control, on_read: &dyn Fn(u64)) -> Result<(Known, bool), ReadFail> {
    let mut file = winfs::open_for_scan(&c.path)?;
    let before = handle_info(&file)?;
    if before.size != c.size {
        return Err(ReadFail::Reason(Reason::Changed));
    }
    let mut known = Known { identity: before.identity, links: before.links, ..Default::default() };
    if whole {
        known.full = Some(hash_whole(&mut file, c.size, ctl, on_read)?);
    } else {
        known.partial = Some(sample(&file, c.size)?);
        on_read(3 * SAMPLE as u64);
    }
    let after = handle_info(&file)?;
    if after.size != before.size || after.mtime != before.mtime {
        return Err(ReadFail::Reason(Reason::Changed));
    }
    Ok((known, before.mtime.abs_diff(c.mtime) < SAME_TIME))
}

/// 不同的盘同时进行；同一块盘按它能承受的数量并行，但不超过 `most`
pub(crate) fn run_tasks(
    tasks: Vec<usize>,
    candidates: &[Candidate],
    volumes: &[Volume],
    most: usize,
    ctl: &Control,
    work: &(dyn Fn(usize) -> Result<(), Cancelled> + Sync),
) -> Result<(), Cancelled> {
    let mut queues: BTreeMap<&str, (usize, Vec<usize>)> = BTreeMap::new();
    for task in tasks {
        let volume = &volumes[candidates[task].root as usize];
        queues.entry(&volume.root).or_insert_with(|| (volume.threads().min(most), Vec::new())).1.push(task);
    }
    let positions: Vec<AtomicUsize> = queues.iter().map(|_| AtomicUsize::new(0)).collect();
    std::thread::scope(|scope| {
        for ((threads, queue), position) in queues.values().zip(&positions) {
            for _ in 0..(*threads).min(queue.len()) {
                scope.spawn(move || {
                    while let Some(&task) = queue.get(position.fetch_add(1, Relaxed)) {
                        if ctl.checkpoint().is_err() || work(task).is_err() {
                            break;
                        }
                    }
                });
            }
        }
    });
    ctl.checkpoint()
}

// ---------- 比对 ----------

/// 数一数有几份真正独立的数据（硬链接只算一份）
fn independent_copies(group: &[usize], known: &[Option<Known>]) -> usize {
    let mut seen = HashSet::new();
    let mut unknown = 0;
    for &i in group {
        match known[i].as_ref().and_then(|k| k.identity) {
            Some(identity) => {
                seen.insert(identity);
            }
            None => unknown += 1,
        }
    }
    seen.len() + unknown
}

/// 有的网络盘给不同的文件报同一个身份；发现这种盘就不采信它的身份
fn drop_false_identities(candidates: &[Candidate], known: &mut [Option<Known>]) {
    let mut sizes: HashMap<Identity, u64> = HashMap::new();
    let mut liars = HashSet::new();
    for (c, k) in candidates.iter().zip(known.iter()) {
        if let Some(identity) = k.as_ref().and_then(|k| k.identity) {
            if *sizes.entry(identity).or_insert(c.size) != c.size {
                liars.insert(identity.volume);
            }
        }
    }
    if !liars.is_empty() {
        for k in known.iter_mut().flatten() {
            if k.identity.is_some_and(|i| liars.contains(&i.volume)) {
                k.identity = None;
            }
        }
    }
}

fn exclusion_rules(roots: &[String], exclude: &[String]) -> Exclusions {
    let mut excluded = exclude.to_vec();
    excluded.extend(exclude.iter().filter_map(|p| winfs::resolved(p).ok()));
    // 既检查排除目录的真实位置，也要能在别名起点下面按相对位置跳过它。
    for path in roots {
        let Ok(base) = winfs::resolved(path) else { continue };
        let aliases: Vec<_> = excluded.iter().filter(|e| is_inside(e, &base)).filter_map(|e| {
            let tail = std::path::Path::new(e).components().skip(std::path::Path::new(&base).components().count());
            Some(join(path, tail.collect::<std::path::PathBuf>().to_str()?))
        }).collect();
        excluded.extend(aliases);
    }
    Exclusions::new(excluded)
}

pub fn scan(request: &Request, cache: &Cache, ctl: &Control, prog: &Progress) -> Result<Snapshot, Failure> {
    let rules = exclusion_rules(&request.roots, &request.exclude);
    let Selection { roots, skipped, projects } = select_roots(request.mode, &request.roots, &rules).map_err(Failure::Message)?;
    let compare = request.mode == Mode::Compare;
    let (actual_roots, mount_devices): (Vec<_>, Vec<_>) = roots.iter()
        .map(|r| winfs::resolved_root(r).map_err(|_| Failure::Message(format!("找不到实际目录：{r}"))))
        .collect::<Result<Vec<_>, _>>()?.into_iter().unzip();
    let volumes: Vec<Volume> = roots.iter().map(|r| winfs::volume_of(r)).collect();

    prog.start(Phase::Listing, 0, 0);
    let mut tree = walk(&roots, &actual_roots, &projects, &volumes, &rules, ctl, prog)?;
    tree.stats.excluded += skipped;
    // 清点后只安排实际存在且允许比对的类别。受保护的正文仍需计入未比较数。
    let mut jobs = Vec::new();
    if !compare {
        for (kind, enabled, phase) in [
            (Kind::Image, request.images, Phase::Images),
            (Kind::Video, request.videos, Phase::Videos),
            (Kind::Song, request.songs, Phase::Songs),
            (Kind::Setup, request.setups, Phase::Setups),
            (Kind::Document, request.docs, Phase::Documents),
        ] {
            if !enabled { continue; }
            let mut ids = Vec::new();
            for (i, f) in tree.files.iter().enumerate() {
                if f.size == 0 || look::kind_of(&f.name) != Some(kind) { continue; }
                let dir = &tree.dirs[f.dir as usize];
                let private = dir.protect == Some(Protect::AppData)
                    || kind == Kind::Document && dir.protect == Some(Protect::Project) && !tree.project_docs.contains(&f.dir)
                    || kind == Kind::Setup && !matches!(dir.protect, None | Some(Protect::Portable));
                if private {
                    if kind == Kind::Document { tree.stats.excluded_docs += 1; }
                } else {
                    ids.push(i);
                }
            }
            if ids.is_empty() {
                if kind == Kind::Document { tree.stats.docs = Some(0); }
                continue;
            }
            if matches!(kind, Kind::Video | Kind::Song) && crate::video::tool().is_none() {
                tree.stats.no_video_tool = true;
                continue;
            }
            jobs.push((kind, phase, ids));
        }
    }

    // 大小独一无二的文件不可能有重复；对比时还要求两边都有这个大小
    let mut sizes: HashMap<u64, (u32, u8)> = HashMap::new();
    for file in &tree.files {
        let entry = sizes.entry(file.size).or_default();
        entry.0 += 1;
        entry.1 |= 1 << (tree.dirs[file.dir as usize].root.min(1));
    }
    let spans = |sides: u8| !compare || sides == 0b11;
    let mut candidates: Vec<Candidate> = tree
        .files
        .iter()
        .enumerate()
        .filter(|(_, f)| f.size > 0 && sizes[&f.size].0 > 1 && spans(sizes[&f.size].1))
        .map(|(i, f)| Candidate {
            file: i as u32,
            root: tree.dirs[f.dir as usize].root,
            path: join(&dir_path(&tree.dirs, f.dir), &f.name),
            size: f.size,
            mtime: f.mtime,
            cache_stamp: 0,
        })
        .collect();
    let mut steps = vec![Phase::Listing];
    if !candidates.is_empty() { steps.extend([Phase::Sampling, Phase::Hashing]); }
    for &(kind, phase, _) in &jobs {
        steps.push(phase);
        if kind == Kind::Video && request.clips { steps.push(Phase::Sounds); }
    }
    steps.push(Phase::Grouping);
    prog.plan(steps);
    if !candidates.is_empty() { prog.prepare(Phase::Sampling); }
    candidates.par_iter_mut().try_for_each(|c| {
        ctl.checkpoint()?;
        if mount_devices[c.root as usize].is_none() { c.cache_stamp = winfs::cache_stamp(&c.path); }
        Ok::<_, Cancelled>(())
    })?;
    let mut known =
        cache.lookup(candidates.iter().map(|c| (c.path.as_str(), c.size, c.cache_stamp)), || ctl.checkpoint().is_err());
    ctl.checkpoint()?;
    let reused = known.iter().flatten().count() as u64;

    let writer = Writer::new(cache);
    let found: Mutex<Vec<(usize, Known)>> = Mutex::new(Vec::new());
    let failed: Mutex<Vec<Skip>> = Mutex::new(Vec::new());
    let read = AtomicU64::new(0);

    // 第一轮：小文件整个读，大文件抽样
    let todo: Vec<usize> = (0..candidates.len()).filter(|&i| known[i].is_none()).collect();
    if !candidates.is_empty() { prog.start(Phase::Sampling, todo.len() as u64, 0); }
    run_tasks(todo, &candidates, &volumes, usize::MAX, ctl, &|i| {
        let c = &candidates[i];
        prog.set_current(&c.path);
        match examine(c, c.size <= SMALL, ctl, &|n| _ = read.fetch_add(n, Relaxed)) {
            Ok((info, cacheable)) => {
                if cacheable {
                    writer.push(Row { path: c.path.clone(), size: c.size, stamp: c.cache_stamp, known: info.clone() });
                }
                found.lock().unwrap_or_else(|e| e.into_inner()).push((i, info));
            }
            Err(ReadFail::Cancelled) => return Err(Cancelled),
            Err(ReadFail::Reason(reason)) => failed
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(Skip { path: c.path.clone(), reason, dir: false }),
        }
        prog.done.fetch_add(1, Relaxed);
        Ok(())
    })?;
    for (i, info) in std::mem::take(&mut *found.lock().unwrap_or_else(|e| e.into_inner())) {
        known[i] = Some(info);
    }
    drop_false_identities(&candidates, &mut known);

    let worth_it = |group: &[usize], known: &[Option<Known>]| {
        let sides = group.iter().fold(0u8, |s, &i| s | 1 << candidates[i].root.min(1));
        // 只有同一文件的两条路径也要计入跨侧主内容匹配，但不生成可删组。
        spans(sides) && (compare || independent_copies(group, known) > 1)
    };

    // 第二轮：抽样一致的大文件，从头到尾读完
    let mut samples: HashMap<(u64, Hash), Vec<usize>> = HashMap::new();
    for (i, k) in known.iter().enumerate() {
        if let Some(partial) = k.as_ref().and_then(|k| k.partial) {
            samples.entry((candidates[i].size, partial)).or_default().push(i);
        }
    }
    let mut todo: Vec<usize> = samples
        .values()
        .filter(|group| worth_it(group, &known))
        .flatten()
        .copied()
        .filter(|&i| known[i].as_ref().is_some_and(|k| k.full.is_none()))
        .collect();
    todo.sort_unstable();
    if todo.is_empty() {
        prog.omit(Phase::Hashing);
    } else {
        prog.start(Phase::Hashing, todo.len() as u64, todo.iter().map(|&i| candidates[i].size).sum());
    }
    run_tasks(todo, &candidates, &volumes, usize::MAX, ctl, &|i| {
        let c = &candidates[i];
        prog.set_current(&c.path);
        let counted = AtomicU64::new(0);
        let on_read = |n| {
            read.fetch_add(n, Relaxed);
            counted.fetch_add(n, Relaxed);
            prog.done_bytes.fetch_add(n, Relaxed);
        };
        match examine(c, true, ctl, &on_read) {
            Ok((info, cacheable)) => {
                let merged = Known { partial: known[i].as_ref().and_then(|k| k.partial), ..info };
                if cacheable {
                    writer.push(Row { path: c.path.clone(), size: c.size, stamp: c.cache_stamp, known: merged.clone() });
                }
                found.lock().unwrap_or_else(|e| e.into_inner()).push((i, merged));
            }
            Err(ReadFail::Cancelled) => return Err(Cancelled),
            Err(ReadFail::Reason(reason)) => {
                // 没读完的部分也算过去了，进度条才能走到头
                prog.done_bytes.fetch_add(c.size.saturating_sub(counted.load(Relaxed)), Relaxed);
                failed.lock().unwrap_or_else(|e| e.into_inner()).push(Skip {
                    path: c.path.clone(),
                    reason,
                    dir: false,
                });
            }
        }
        prog.done.fetch_add(1, Relaxed);
        Ok(())
    })?;
    writer.flush();

    for (i, info) in found.into_inner().unwrap_or_else(|e| e.into_inner()) {
        known[i] = Some(info);
    }
    drop_false_identities(&candidates, &mut known);
    let _ = cache.touch(candidates.iter().map(|c| c.path.as_str()));

    let mut same: HashMap<(u64, Hash), Vec<usize>> = HashMap::new();
    for (i, k) in known.iter().enumerate() {
        if let Some(full) = k.as_ref().and_then(|k| k.full) {
            same.entry((candidates[i].size, full)).or_default().push(i);
        }
    }
    let mut groups: Vec<((u64, Hash), Vec<usize>)> =
        same.into_iter().filter(|(_, group)| worth_it(group, &known)).collect();
    groups.sort_unstable_by_key(|(_, group)| group[0]);

    let failed = failed.into_inner().unwrap_or_else(|e| e.into_inner());
    let bad: HashSet<String> = failed.iter().map(|s| s.path.clone()).collect();
    for c in &candidates {
        if bad.contains(&c.path) {
            tree.stats.sides[c.root.min(1) as usize].unchecked += 1;
            if compare {
                tree.unread.insert(c.file);
                tree.unread_sizes[c.root as usize].insert(c.size);
            }
        }
    }
    add_skips(&mut tree.skips, &mut tree.stats, failed);
    tree.stats.reused = reused;
    let mut contents: Vec<Unit> = groups
        .into_iter()
        .map(|((size, hash), group)| Unit {
            content: Content { size, hash, sampled: false, media: None, chars: None, song: None, setup: None },
            files: group
                .into_iter()
                .map(|i| (candidates[i].file, known[i].as_ref().map_or((1, None), |k| (k.links, k.identity))))
                .collect(),
        })
        .collect();
    let mut links = Links::default();
    if !jobs.is_empty() {
        let identities = candidates.iter().zip(&known).filter_map(|(c, k)| Some((c.file, k.as_ref()?.identity?))).collect();
        for (kind, phase, ids) in jobs {
            prog.prepare(phase);
            find_similar(kind, &ids, &mount_devices, request, &mut tree, &mut contents, &mut links, &identities, &bad, &volumes, cache, ctl, prog)?;
        }
    }
    prog.start(Phase::Grouping, 0, 0);
    tree.stats.read_bytes = read.load(Relaxed);
    tree.stats.seconds = prog.seconds();
    let mut snap = assemble(request, roots, actual_roots, tree, contents, links, ctl)?;
    snap.mount_devices = mount_devices;
    Ok(snap)
}

/// 一份内容和它所在的文件：文件编号、硬链接个数、身份
struct Unit {
    content: Content,
    files: Vec<(u32, (u32, Option<Identity>))>,
}

/// 内容不同、但是有关系的，两两一条
#[derive(Default)]
struct Links {
    pairs: Vec<Pair>,
    normalized: Vec<Vec<u32>>,
    pixel_groups: Vec<Vec<u32>>,
    clips: Vec<Clip>,
    ai: Vec<Alike>,
    songs: Vec<Twin>,
    setups: Vec<(u32, u32)>,
}

/// 看画面、读文字、听声音或认版本，把有关系的记进 `links`；涉及的内容补进 `contents`
#[allow(clippy::too_many_arguments)]
fn find_similar(
    kind: Kind,
    ids: &[usize],
    mount_devices: &[Option<String>],
    request: &Request,
    tree: &mut Tree,
    contents: &mut Vec<Unit>,
    links: &mut Links,
    identities: &HashMap<u32, Identity>,
    bad: &HashSet<String>,
    volumes: &[Volume],
    cache: &Cache,
    ctl: &Control,
    prog: &Progress,
) -> Result<(), Failure> {
    let mut content_of: HashMap<u32, usize> = HashMap::new();
    for (id, unit) in contents.iter().enumerate() {
        content_of.extend(unit.files.iter().map(|f| (f.0, id)));
    }
    // 同一份内容只看一次：已经分好组的算一份，同一个文件的几个硬链接也算一份
    let mut list: Vec<Candidate> = Vec::new();
    let mut members: Vec<Vec<u32>> = Vec::new();
    let mut place: HashMap<(bool, u128, u64), usize> = HashMap::new();
    // 相同字节可能另存为其他后缀或备份名。若只能靠安装包名识别，
    // 优先采用在本次扫描中有其他版本的产品名。
    let mut versions: HashMap<String, HashSet<Vec<u64>>> = HashMap::new();
    if kind == Kind::Setup {
        for f in &tree.files {
            if look::kind_of(&f.name) == Some(kind) && !setups::unwanted(&f.name) {
                let meta = setups::recognize(&f.name, None);
                if let Some(stem) = meta.stem {
                    versions.entry(stem).or_default().insert(meta.digits);
                }
            }
        }
    }
    let mut looked = 0;
    for &i in ids {
        let f = &tree.files[i];
        let dir = &tree.dirs[f.dir as usize];
        let path = join(&dir_path(&tree.dirs, f.dir), &f.name);
        if bad.contains(&path) {
            continue;
        }
        looked += 1;
        let file = i as u32;
        let same = match (content_of.get(&file), identities.get(&file)) {
            (Some(&id), _) => Some((true, id as u128, 0)),
            (None, Some(identity)) => Some((false, identity.id, identity.volume)),
            _ => None,
        };
        if let Some(&at) = same.and_then(|key| place.get(&key)) {
            // 同一份内容的文件名不一定都能提供正确的格式或版本号。
            let rank = |name: &str, source: &str| -> u8 {
                let ext = extension(name);
                match kind {
                    Kind::Document => match ext.as_str() {
                        "docx" | "pdf" => {
                            let mut header = [0; 5];
                            let good = winfs::open_for_scan(source).and_then(|mut file| file.read_exact(&mut header)).is_ok()
                                && (header.starts_with(b"PK\x03\x04") || &header == b"%PDF-");
                            if good { 4 } else { 2 }
                        }
                        "txt" | "md" => 3,
                        _ => 1,
                    },
                    Kind::Video => if matches!(ext.as_str(), "ts" | "mts" | "m2ts") { 1 } else { 2 },
                    Kind::Setup => {
                        if setups::unwanted(name) { return 0; }
                        if !matches!(ext.as_str(), "exe" | "msi")
                            && winfs::open_for_scan(source).ok().and_then(|f| setups::package_info(&f, &ext)).is_some() {
                            return 32;
                        }
                        let meta = setups::recognize(name, None);
                        let other = meta.stem.as_ref().and_then(|key| versions.get(key)).is_some_and(|set| set.len() > 1);
                        1 + 8 * other as u8 + 4 * meta.stem.is_some() as u8
                            + 2 * !meta.dotted.is_empty() as u8 + !meta.digits.is_empty() as u8
                    }
                    _ => 0,
                }
            };
            if rank(&f.name, &path) > rank(&tree.files[list[at].file as usize].name, &list[at].path) {
                list[at] = Candidate { file, root: dir.root, path, size: f.size, mtime: f.mtime, cache_stamp: 0 };
            }
            members[at].push(file);
            continue;
        }
        if let Some(key) = same {
            place.insert(key, list.len());
        }
        list.push(Candidate { file, root: dir.root, path, size: f.size, mtime: f.mtime, cache_stamp: 0 });
        members.push(vec![file]);
    }
    list.par_iter_mut().try_for_each(|c| {
        ctl.checkpoint()?;
        // FUSE-rclone 没有可靠的 NTFS 变更序号。直接读原件，不预先逐份打开查询 USN。
        if mount_devices[c.root as usize].is_none() { c.cache_stamp = winfs::cache_stamp(&c.path); }
        Ok::<_, Cancelled>(())
    })?;
    let (mut twins, mut upgrades) = (Vec::new(), Vec::new());
    let found = match kind {
        Kind::Document => texts::look(&list, volumes, cache, ctl, prog)?,
        Kind::Song => {
            let (found, list) = songs::look(&list, volumes, cache, ctl, prog)?;
            twins = list;
            found
        }
        Kind::Setup => {
            let (found, list) = setups::look(&list, volumes, cache, ctl, prog)?;
            upgrades = list;
            found
        }
        Kind::Image | Kind::Video => look::look(kind, &list, volumes, cache, ctl, prog)?,
    };
    *match kind {
        Kind::Image => &mut tree.stats.images,
        Kind::Video => &mut tree.stats.videos,
        Kind::Document => &mut tree.stats.docs,
        Kind::Song => &mut tree.stats.songs,
        Kind::Setup => &mut tree.stats.setups,
    } = Some(looked);
    tree.stats.limited |= found.limited;
    add_skips(&mut tree.skips, &mut tree.stats, found.skips);
    let mut same = ai::Found::default();
    if matches!(kind, Kind::Image | Kind::Video) && request.ai {
        same = ai::find(kind, &list, &found.seen, &found.pairs, volumes, cache, ctl, prog)?;
        tree.stats.limited |= same.limited;
        if same.failed {
            tree.stats.no_ai = true;
        } else {
            *tree.stats.ai.get_or_insert(0) += found.seen.iter().zip(&members)
                .filter(|(seen, _)| seen.as_ref().and_then(|s| s.media.as_ref()).is_some_and(|m| !m.unverified_frames))
                .map(|(_, group)| group.len() as u64).sum::<u64>();
        }
    }

    // AI 仍属于图片或视频步骤，结束后再进入片段步骤，避免进度倒退。
    let mut cut = clips::Found::default();
    if kind == Kind::Video && request.clips {
        cut = clips::find(&list, &found.seen, &found.pairs, volumes, cache, ctl, prog)?;
        tree.stats.clips = Some(cut.heard);
        tree.stats.silent = cut.silent;
    }

    // 有相似的，或者本来就有相同副本的，才需要记下来
    let mut wanted: HashSet<u32> = found.pairs.iter().flat_map(|p| [p.a, p.b]).collect();
    wanted.extend(found.normalized.iter().flatten().copied());
    wanted.extend(cut.clips.iter().flat_map(|c| [c.a, c.b]));
    wanted.extend(same.alike.iter().flat_map(|p| [p.a, p.b]));
    wanted.extend(twins.iter().flat_map(|t| [t.a, t.b]));
    wanted.extend(upgrades.iter().flat_map(|p| [p.0, p.1]));
    wanted.extend((0..list.len() as u32).filter(|&i| content_of.contains_key(&list[i as usize].file)));
    let mut wanted: Vec<u32> = wanted.into_iter().collect();
    wanted.sort_unstable();
    let mut id_of: HashMap<u32, u32> = HashMap::new();
    for at in wanted {
        let Some(look) = &found.seen[at as usize] else { continue };
        for &member in &members[at as usize] {
            tree.files[member as usize].compared = true;
        }
        let id = match content_of.get(&list[at as usize].file) {
            Some(&id) => id,
            None => {
                contents.push(Unit {
                    content: Content { size: list[at as usize].size, hash: look.hash, sampled: look.sampled, media: None, chars: None, song: None, setup: None },
                    files: members[at as usize].iter().map(|&f| (f, (look.links, look.identity()))).collect(),
                });
                contents.len() - 1
            }
        };
        let content = &mut contents[id].content;
        content.media = look.media.clone().or(content.media.take());
        content.chars = look.chars.or(content.chars);
        content.song = look.song.clone().or(content.song.take());
        content.setup = look.setup.clone().or(content.setup.take());
        id_of.insert(at, id as u32);
    }
    links.pairs.extend(found.pairs.iter().map(|p| Pair { a: id_of[&p.a], b: id_of[&p.b], ..*p }));
    let sets = if kind == Kind::Image { &mut links.pixel_groups } else { &mut links.normalized };
    sets.extend(found.normalized.iter().map(|set| set.iter().map(|i| id_of[i]).collect()));
    links.clips.extend(cut.clips.into_iter().map(|c| Clip { a: id_of[&c.a], b: id_of[&c.b], ..c }));
    links.ai.extend(same.alike.into_iter().map(|p| Alike { a: id_of[&p.a], b: id_of[&p.b], ..p }));
    links.songs.extend(twins.into_iter().map(|t| Twin { a: id_of[&t.a], b: id_of[&t.b], ..t }));
    links.setups.extend(upgrades.into_iter().map(|p| (id_of[&p.0], id_of[&p.1])));
    Ok(())
}

/// 把比对结果整理成快照：只留有重复或相似的文件，和它们所在的目录
fn assemble(request: &Request, roots: Vec<String>, actual_roots: Vec<String>, mut tree: Tree,
    units: Vec<Unit>, links: Links, ctl: &Control) -> Result<Snapshot, Failure> {
    const NOTHING: u32 = u32::MAX;
    let mut content_of = vec![NOTHING; tree.files.len()];
    let mut detail: HashMap<u32, (u32, Option<Identity>)> = HashMap::new();
    let mut contents = Vec::with_capacity(units.len());
    for unit in units {
        for (file, info) in unit.files {
            content_of[file as usize] = contents.len() as u32;
            detail.insert(file, info);
        }
        contents.push(unit.content);
    }

    for (i, file) in tree.files.iter().enumerate() {
        let root = tree.dirs[file.dir as usize].root.min(1) as usize;
        tree.stats.sides[root].files += 1;
        if content_of[i] != NOTHING {
            tree.stats.sides[root].matched += 1;
        } else if file.size == 0 || (request.mode == Mode::Compare && !tree.unread.contains(&(i as u32))
            && (tree.incomplete_listing[1-root] || tree.unread_sizes[1-root].contains(&file.size))) {
            tree.stats.sides[root].unchecked += 1;
        }
    }
    let mut needed: Vec<bool> = tree.dirs.iter().map(|d| d.parent == NO_PARENT).collect();
    for (i, file) in tree.files.iter().enumerate() {
        if content_of[i] != NOTHING {
            needed[file.dir as usize] = true;
        }
    }
    for i in (0..tree.dirs.len()).rev() {
        if needed[i] && tree.dirs[i].parent != NO_PARENT {
            needed[tree.dirs[i].parent as usize] = true;
        }
    }

    let mut new_dir = vec![NO_PARENT; tree.dirs.len()];
    let mut dirs = Vec::new();
    for (i, mut dir) in std::mem::take(&mut tree.dirs).into_iter().enumerate() {
        if needed[i] {
            let (alias, attrs) = tree.aliases[dir.root as usize];
            dir.protect = stronger(dir.protect, alias);
            dir.attributes |= attrs;
            new_dir[i] = dirs.len() as u32;
            if dir.parent != NO_PARENT {
                dir.parent = new_dir[dir.parent as usize];
            }
            dirs.push(dir);
        }
    }

    let mut files: Vec<FileRec> = Vec::new();
    let mut first_name: HashMap<(u32, Identity), u32> = HashMap::new();
    for (i, file) in tree.files.into_iter().enumerate() {
        if content_of[i] == NOTHING {
            continue;
        }
        let id = files.len() as u32;
        let (links, identity) = detail.get(&(i as u32)).copied().unwrap_or((1, None));
        let phys = identity.map_or(id, |identity| *first_name.entry((content_of[i], identity)).or_insert(id));
        ctl.checkpoint()?;
        let dir = new_dir[file.dir as usize];
        let full = join(&dir_path(&dirs, dir), &file.name);
        let streams = winfs::named_streams(&full);
        let ea = winfs::open_for_scan(&full).map(|f| winfs::extended_attributes(&f)).unwrap_or(EaState::Unknown);
        if request.mode == Mode::Compare && (ea != EaState::Empty || streams.as_ref().is_none_or(|s| !s.is_empty())) {
            tree.stats.sides[dirs[dir as usize].root as usize].streams += 1;
        }
        files.push(FileRec {
            compared: file.compared,
            identity,
            ea,
            streams,
            dir,
            name: file.name,
            mtime: file.mtime,
            ctime: file.ctime,
            attributes: file.attributes,
            content: content_of[i],
            links: links.max(1),
            phys,
            gone: false,
        });
    }

    Ok(Snapshot {
        version: SNAPSHOT_VERSION,
        mode: request.mode,
        actual_roots,
        mount_devices: Vec::new(),
        input_roots: request.roots.clone(),
        exclude: request.exclude.clone(),
        roots,
        dirs,
        files,
        contents,
        pairs: links.pairs,
        normalized: links.normalized,
        pixel_groups: links.pixel_groups,
        clips: links.clips,
        ai: links.ai,
        songs: links.songs,
        setups: links.setups,
        skips: tree.skips,
        base_unchecked: tree.stats.sides.map(|side| side.unchecked),
        unread_sizes: tree.unread_sizes,
        incomplete_listing: tree.incomplete_listing,
        stats: tree.stats,
        finished: chrono::Utc::now().timestamp_millis(),
    })
}
