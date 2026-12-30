//! 删除：先定方案，再逐份核对，最后才动手。
//!
//! 相同文件：动手之前，必须有另一份内容相同、不会被一起删掉的文件，
//! 而且刚刚把它从头到尾读过一遍。核对和删除期间那一份一直开着，谁也改不了它。
//!
//! 看着像的图片和视频：同一组里必须有一份会留下，刚刚确认过它还在、和扫描时一样，
//! 要删的那份也和扫描时一样。期间留下的那份同样一直开着。

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Seek, SeekFrom, Write};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::atomic::Ordering::Relaxed;

use serde::{Deserialize, Serialize};

use crate::control::{Cancelled, Control, Phase, Progress};
use crate::model::*;
use crate::places::{same_path, is_inside};
use crate::scan::{hash_whole, ReadFail};
use crate::view::Group;
use crate::winfs::{self, handle_info, verbatim, volume_of, DriveKind, HandleInfo, Reason, Volume};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Recycle,
    Delete,
}

#[derive(Clone, Debug, Serialize)]
pub struct Problem {
    pub path: String,
    pub reason: String,
}

/// 某一块盘上要处理多少
#[derive(Clone, Debug, Serialize)]
pub struct Place {
    pub root: String,
    pub files: u64,
    pub bytes: u64,
    pub remote: bool,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Summary {
    pub files: u64,
    pub bytes: u64,
    pub places: Vec<Place>,
    /// 选了“移到回收站”，但所在的盘没有回收站，这次不处理的文件数
    pub no_recycle: u64,
    /// 本次处理依赖受保护位置中的保留件，须在确认时单独提示。
    pub guarded_only: u64,
    /// 不能处理的，比如一组全勾上了
    pub blocked: Vec<Problem>,
}

pub struct Plan {
    pub action: Action,
    pub summary: Summary,
    /// 这次会消失的全部文件
    files: BTreeSet<u32>,
    /// 每个要删的文件属于哪一组
    group_of: HashMap<u32, u32>,
    /// 每一组的全部成员，要删的和要留的都在里面
    groups: Vec<Vec<u32>>,
    /// 相似项逐份绑定已直接比中的保留文件，执行时不能换成另一份。
    pub(crate) keepers: HashMap<u32, u32>,
    /// 手选相同文件时唯一可依赖的是受保护位置。禁止确认后再临时改用它。
    guarded_keepers: HashMap<u32, u32>,
    /// 每个目标各自对应的完整备份。同一主内容的不同文件可能带有不同附加数据。
    backups: HashMap<u32, u32>,
}

impl Plan {
    pub fn keys(&self) -> Vec<u32> {
        self.files.iter().copied().collect()
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// 只承认生成方案时已核实的保留件。执行时必须仍能核实它。
    pub fn last_copies(&self, _snap: &Snapshot) -> Vec<u32> {
        if self.keepers.is_empty() { return Vec::new(); }
        self.files.iter().copied().filter(|id| !self.backups.contains_key(id)).collect()
    }
}

#[derive(Debug, Default)]
pub struct Outcome {
    pub files: u64,
    pub bytes: u64,
    pub problems: Vec<Problem>,
    pub cancelled: bool,
    pub gone_files: Vec<u32>,
    /// 移进回收站之后各自的位置
    pub in_bin: Vec<String>,
    /// 打开时发现找不到的，最后再确认是真的没了还是盘断开了
    missing: Vec<u32>,
}

/// 每种内容现在还有哪几份
fn by_content(snap: &Snapshot) -> Vec<Vec<u32>> {
    let mut index = vec![Vec::new(); snap.contents.len()];
    for (i, file) in snap.files.iter().enumerate().filter(|(_, f)| !f.gone) {
        index[file.content as usize].push(i as u32);
    }
    index
}

fn root_of(snap: &Snapshot, file: u32) -> usize {
    snap.dirs[snap.files[file as usize].dir as usize].root as usize
}

fn streams_match(v: &FileRec, k: &FileRec) -> bool {
    // 名称是否指向同一个流由文件系统决定。这里仅预筛，随后用目标的流名实际打开并逐字节核对。
    v.ea != EaState::Unknown && (v.ea == EaState::Empty || v.ea == k.ea)
        && v.streams.as_ref().is_some_and(|names| names.is_empty()
        || k.streams.as_ref().is_some_and(|other| other.len() >= names.len()))
}

pub(crate) fn guarded(snap: &Snapshot, id: u32) -> bool {
    let record = &snap.files[id as usize];
    let dir = &snap.dirs[record.dir as usize];
    record.attributes != 0 || dir.attributes != 0 || dir.protect.is_some()
}

fn exclusions(snap: &Snapshot) -> Vec<String> {
    snap.exclude.iter().cloned().chain(snap.exclude.iter().filter_map(|p| winfs::resolved(p).ok())).collect()
}

fn actual_path(snap: &Snapshot, key: u32, path: &str) -> String {
    let root = root_of(snap, key);
    winfs::join(&snap.actual_roots[root], path[snap.roots[root].len()..].trim_start_matches('\\'))
}

fn excluded(snap: &Snapshot, key: u32, excluded: &[String]) -> bool {
    if excluded.is_empty() { return false; }
    let path = snap.file_path(key);
    let actual = actual_path(snap, key, &path);
    excluded.iter().any(|root| is_inside(&actual, root) || is_inside(&path, root))
}

fn checked_path(snap: &Snapshot, key: u32, file: &File) -> io::Result<String> {
    let (path, device) = winfs::verified_path(file)?;
    let expected = snap.mount_devices.get(root_of(snap, key)).and_then(Option::as_ref);
    if device.as_ref() != expected { return Err(io::ErrorKind::InvalidData.into()); }
    Ok(path)
}

fn verify_backup(snap: &Snapshot, key: u32) -> bool {
    let path = snap.file_path(key);
    let f = &snap.files[key as usize];
    let content = &snap.contents[f.content as usize];
    if content.sampled || winfs::is_link(&path).unwrap_or(true) { return false; }
    let Ok(mut file) = winfs::open_guard(&path) else { return false };
    let Ok(info) = handle_info(&file) else { return false };
    info.size == content.size && info.identity == f.identity
        && f.ea != EaState::Unknown && winfs::extended_attributes(&file) == f.ea
        && checked_path(snap, key, &file).is_ok_and(|p| same_path(&p, &actual_path(snap, key, &path)))
        && hash_whole(&mut file, info.size, &Control::default(), &|_| ()).is_ok_and(|h| h == content.hash)
}

/// `keeper` 能不能证明删掉 `victim` 之后内容还在
fn can_vouch(snap: &Snapshot, volumes: &[Volume], victim: u32, keeper: u32) -> bool {
    let (v, k) = (&snap.files[victim as usize], &snap.files[keeper as usize]);
    if victim == keeper || v.phys == k.phys || k.gone || !streams_match(v, k) || (snap.mode == Mode::Compare && root_of(snap, keeper) != 0) {
        return false;
    }
    // 有多个同内容文件时，同名附加流不一定同内容，继续找真正可用的候选。
    if v.streams.as_ref().is_some_and(|s| !s.is_empty())
        && check_streams(snap, victim, keeper, &Control::default()).is_err() { return false; }
    let (a, b) = (&volumes[root_of(snap, victim)], &volumes[root_of(snap, keeper)]);
    // 两个不同的网络盘上名字一样的文件，可能是同一个文件的两条路径，不能互相证明
    v.content != k.content
        || !(a.kind == DriveKind::Remote
        && b.kind == DriveKind::Remote
        && a.root != b.root
        && v.name.to_lowercase() == k.name.to_lowercase())
}

const ALL_TICKED: &str = "这一组的每一份都勾上了，至少要留一份";
const MAYBE_SAME: &str = "两份在不同的网络盘上，名字也一样，可能是同一个文件";

/// 处理内容相同的文件
pub fn plan(snap: &Snapshot, keys: &[u32], action: Action) -> Plan {
    make_plan(snap, by_content(snap), None, keys, action)
}

/// 查重模式不能任挑一份当备份。优先保留不释放空间的硬链接及附加数据较全的副本，
/// 对不兼容的流各自留一份，再用实际删除方案复核可释放量。
pub(crate) fn find_saving(snap: &Snapshot, groups: &[Group]) -> u64 {
    let volumes: Vec<_> = snap.roots.iter().map(|r| volume_of(r)).collect();
    let omitted = exclusions(snap);
    let mut candidates = Vec::new();
    for group in groups {
        let mut ids: Vec<_> = group.items.iter().map(|i| i.key)
            .filter(|&id| !excluded(snap, id, &omitted)).collect();
        ids.sort_by_key(|&id| {
            let f = &snap.files[id as usize];
            (f.links == 1, std::cmp::Reverse(f.streams.as_ref().map(Vec::len)), f.ea == EaState::Empty)
        });
        let mut keep = Vec::new();
        for id in ids {
            if snap.files[id as usize].links == 1 && keep.iter().any(|&k| can_vouch(snap, &volumes, id, k)) {
                candidates.push(id);
            } else {
                keep.push(id);
            }
        }
    }
    plan(snap, &candidates, Action::Delete).summary.bytes
}

/// 处理看着像的图片或视频；`groups` 是界面上看到的分组
pub fn plan_similar(snap: &Snapshot, groups: &[Group], keys: &[u32], action: Action) -> Plan {
    make_plan(snap, groups.iter().map(|g| g.items.iter().map(|i| i.key).collect()).collect(), Some(groups), keys, action)
}

fn make_plan(snap: &Snapshot, groups: Vec<Vec<u32>>, similar: Option<&[Group]>, keys: &[u32], action: Action) -> Plan {
    let volumes: Vec<Volume> = snap.roots.iter().map(|r| volume_of(r)).collect();
    let omitted = exclusions(snap);
    let mut summary = Summary::default();
    let wanted: HashSet<u32> = keys.iter().copied().collect();
    let group_of: HashMap<u32, u32> = groups
        .iter()
        .enumerate()
        .flat_map(|(g, list)| list.iter().filter(|f| wanted.contains(f)).map(move |&f| (f, g as u32)))
        .collect();
    let mut files: BTreeSet<u32> = group_of.keys().copied().filter(|&f| !snap.files[f as usize].gone).collect();

    if snap.mode == Mode::Compare {
        files.retain(|&key| {
            if root_of(snap, key) == 1 { return true; }
            summary.blocked.push(Problem { path: snap.file_path(key), reason: "A 是保留的一边，不能删除".into() });
            false
        });
    }

    // 没有回收站的盘，这次不动
    if action == Action::Recycle {
        let all = files.len();
        files.retain(|&f| volumes[root_of(snap, f)].recycle);
        summary.no_recycle = (all - files.len()) as u64;
    }

    // 只用当前档位的直接比对关系。正文完全一致的文档共享相同的比对结果，
    // 但各自仍用扫描时自己的完整文件摘要校验。
    let mut keepers = HashMap::new();
    let mut guarded_keepers = HashMap::new();
    let mut normalized = HashMap::new();
    if let Some(item) = similar.and_then(|gs| gs.first()).and_then(|g| g.items.first()) {
        let sets = if item.text.is_some() { &snap.normalized } else { &snap.pixel_groups };
        for set in sets {
            normalized.extend(set.iter().map(|&id| (id, set[0])));
        }
    }
    let content = |key: u32| {
        let id = snap.files[key as usize].content;
        normalized.get(&id).copied().unwrap_or(id)
    };
    let blocked: Vec<_> = files.iter().filter_map(|&f| {
        let index = group_of[&f] as usize;
        if excluded(snap, f, &omitted) { return Some((f, "文件当前已在排除范围内，请重新扫描")); }
        let mut left = groups[index].iter().copied().filter(|k| !files.contains(k) && !excluded(snap, *k, &omitted));
        let reason = if !left.clone().any(|k| snap.files[k as usize].phys != snap.files[f as usize].phys) {
            ALL_TICKED
        } else if !left.clone().any(|k| streams_match(&snap.files[f as usize], &snap.files[k as usize])) {
            "保留文件缺少对应的附加数据流或扩展属性，或附加数据无法核实"
        } else if let Some(visible) = similar {
            let g = &visible[index];
            let a = content(f);
            let direct = |&k: &u32| {
                let b = content(k);
                (a == b || g.direct.contains(&(a.min(b), a.max(b)))) && can_vouch(snap, &volumes, f, k)
            };
            // 对同一目标存在多个直接匹配时优先依靠未受保护的保留件。
            if let Some(k) = left.clone().find(|&k| !guarded(snap, k) && direct(&k)).or_else(|| left.find(direct)) {
                keepers.insert(f, k);
                return None;
            }
            "和实际留下的文件没有直接匹配，不能删除"
        } else if left.clone().any(|k| !guarded(snap, k) && can_vouch(snap, &volumes, f, k)) {
            return None;
        } else if let Some(k) = left.find(|&k| guarded(snap, k) && can_vouch(snap, &volumes, f, k)) {
            guarded_keepers.insert(f, k);
            return None;
        } else if snap.files[f as usize].streams.as_ref().is_some_and(|s| !s.is_empty()) {
            "没有同名同内容的附加数据流，或附加数据无法核实"
        } else if snap.mode == Mode::Compare && !groups[index].iter().any(|&k| root_of(snap, k) == 0) {
            "A 中没有可保留的文件"
        } else {
            MAYBE_SAME
        };
        Some((f, reason))
    }).collect();
    for (f, why) in blocked {
        summary.blocked.push(Problem { path: snap.file_path(f), reason: why.into() });
        files.remove(&f);
    }

    summary.files = files.len() as u64;
    summary.guarded_only = (guarded_keepers.len() + keepers.values().filter(|&&k| guarded(snap, k)).count()) as u64;
    let mut places: BTreeMap<&str, Place> = BTreeMap::new();
    for &f in &files {
        let volume = &volumes[root_of(snap, f)];
        let size = snap.file_size(&snap.files[f as usize]);
        summary.bytes += size;
        let place = places.entry(&volume.root).or_insert_with(|| Place {
            root: volume.root.clone(),
            files: 0,
            bytes: 0,
            remote: volume.kind == DriveKind::Remote,
        });
        place.files += 1;
        place.bytes += size;
    }
    summary.places = places.into_values().collect();
    let mut backups = HashMap::new();
    if !keepers.is_empty() {
        let copies = by_content(snap);
        let mut verified = HashMap::new();
        for &victim in &files {
            let content = snap.files[victim as usize].content as usize;
            for &key in &copies[content] {
                if files.contains(&key) || guarded(snap, key) || excluded(snap, key, &omitted) { continue; }
                if can_vouch(snap, &volumes, victim, key)
                    && *verified.entry(key).or_insert_with(|| verify_backup(snap, key)) {
                    backups.insert(victim, key);
                    break;
                }
            }
        }
    }
    Plan { action, summary, files, group_of, groups, keepers, guarded_keepers, backups }
}

// ---------- 记录 ----------

/// 每删一份记一行：时间、方式、原来的位置、大小、留下的那份在哪
pub struct Log {
    file: Option<File>,
    error: Option<String>,
}

impl Log {
    /// 记录正被 Excel 打开时写不进去，就在旁边另起一个带时间的文件。
    pub fn open(path: &Path) -> Log {
        let other = path.with_extension(format!("{}.csv", chrono::Local::now().format("%Y%m%d-%H%M%S-%3f")));
        let mut error = String::new();
        for (i, path) in [path, &other].into_iter().enumerate() {
            let open = || -> io::Result<File> {
                let mut file = fs::OpenOptions::new().create(true).create_new(i != 0).truncate(false).write(true)
                    .custom_flags(windows::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT.0)
                    .share_mode(winfs::SHARE_READ).open(path)?;
                if !file.metadata()?.is_file() || handle_info(&file)?.links != 1 {
                    return Err(io::Error::other("记录文件存在其他链接，不能写入"));
                }
                if file.metadata()?.len() == 0 {
                    file.write_all("\u{feff}时间,方式,原来的位置,大小（字节）,留下的那份\r\n".as_bytes())?;
                    file.sync_data()?;
                }
                Ok(file)
            };
            match open() {
                Ok(file) => return Log { file: Some(file), error: None },
                Err(e) => error = format!("无法写入删除记录，已停止处理（{}：{e}）", path.display()),
            }
        }
        Log { file: None, error: Some(error) }
    }

    /// 先持久化路径和待核实状态。若中途断电，不能把尚未完成的操作记成成功。
    fn begin(&mut self, action: Action, path: &str, size: u64, keeper: &str) -> Result<u64, Stop> {
        if let Some(e) = &self.error { return Err(Stop::Halt(e.clone())); }
        let file = self.file.as_mut().ok_or_else(|| Stop::Halt("未打开删除记录".into()))?;
        let quote = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
        let pending = match action { Action::Recycle => "回收待核实", Action::Delete => "删除待核" };
        let when = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
        let row = format!("{when},{pending},{},{size},{}\r\n", quote(path), quote(keeper));
        let start = file.seek(SeekFrom::End(0)).map_err(log_error)?;
        file.write_all(row.as_bytes()).and_then(|_| file.sync_data()).map_err(log_error)?;
        Ok(start)
    }

    fn finish(&mut self, start: u64, action: Action, success: bool) -> Result<(), Stop> {
        let file = self.file.as_mut().ok_or_else(|| Stop::Halt("未打开删除记录".into()))?;
        if success {
            let how = match action { Action::Recycle => "移到回收站", Action::Delete => "永久删除" };
            // 时间加逗号共 20 个 ASCII 字节，待核实状态和最终状态字节数相同。
            file.seek(SeekFrom::Start(start + 20)).map_err(log_error)?;
            file.write_all(how.as_bytes()).map_err(log_error)?;
        } else {
            file.set_len(start).map_err(log_error)?;
        }
        file.sync_data().map_err(log_error)
    }
}

fn log_error(error: io::Error) -> Stop {
    Stop::Halt(format!("删除记录写入失败，已停止处理，请核查记录中的待核实项（{error}）"))
}

// ---------- 动手 ----------

enum Stop {
    /// 这一项不处理，接着下一项
    Skip(String),
    Cancelled,
    /// 情况不对，后面的全都不再碰
    Halt(String),
}

impl From<Cancelled> for Stop {
    fn from(_: Cancelled) -> Self {
        Stop::Cancelled
    }
}

fn skip(reason: Reason) -> Stop {
    Stop::Skip(reason.text().into())
}

const CHANGED: &str = "内容和扫描时不一样了，请重新扫描";

struct Worker<'a> {
    snap: &'a Snapshot,
    plan: &'a Plan,
    volumes: Vec<Volume>,
    ctl: &'a Control,
    prog: &'a Progress,
    log: &'a mut Log,
    shared: crate::places::SharedPlaces,
    /// 只复用一直开着、没有释放过的保留文件。
    verified: Option<(u32, Held)>,
    /// 同一方案先前已成功永久删除的硬链接名称，按磁盘文件累计。
    removed_links: HashMap<u32, u32>,
    out: Outcome,
}

/// 核对过的一份：文件一直开着
struct Held {
    file: File,
    info: HandleInfo,
}

/// 逐一核实额外数据。保留同名同内容的流，并持有句柄直到主文件处理完毕。
fn check_streams(snap: &Snapshot, victim: u32, keeper: u32, ctl: &Control) -> Result<Vec<File>, Stop> {
    let path = snap.file_path(victim);
    let missing = || Stop::Skip("附加数据流发生变化、无法读取或在保留文件中不存在，没有删除".into());
    let names = winfs::named_streams(&path).ok_or_else(missing)?;
    if Some(&names) != snap.files[victim as usize].streams.as_ref() { return Err(missing()); }
    let mut handles = Vec::new();
    for name in names {
        let mut keep = winfs::open_guard(&format!("{}{name}", snap.file_path(keeper))).map_err(|_| missing())?;
        let mut remove = winfs::open_to_recycle(&format!("{path}{name}")).map_err(|_| missing())?;
        let read = |file: &mut File| {
            let size = file.metadata().map_err(|_| missing())?.len();
            hash_whole(file, size, ctl, &|_| ()).map_err(|e| match e {
                ReadFail::Cancelled => Stop::Cancelled, _ => missing(),
            })
        };
        if read(&mut keep)? != read(&mut remove)? { return Err(missing()); }
        handles.extend([keep, remove]);
    }
    Ok(handles)
}

impl Worker<'_> {
    fn check_handle(&self, file: &File, path: &str, id: u32, keeper: Option<&HandleInfo>, final_check: bool) -> Result<HandleInfo, Stop> {
        let record = &self.snap.files[id as usize];
        let expect = &self.snap.contents[record.content as usize];
        if winfs::is_link(path).unwrap_or(true) {
            return Err(Stop::Skip("已经变成了指向别处的链接".into()));
        }
        // 目录联接或盘符可能在扫描后被重新指向别处。核对已经打开的实际文件。
        let root = root_of(self.snap, id);
        let expected = actual_path(self.snap, id, path);
        let actual = checked_path(self.snap, id, file).map_err(|_| Stop::Skip("无法核实实际目录或挂载设备已改变，请重新扫描".into()))?;
        if !crate::places::same_path(&actual, &expected) ||
            (self.snap.mode == Mode::Compare && root == 1 && crate::places::is_inside(&actual, &self.snap.actual_roots[0])) {
            return Err(Stop::Skip("文件的实际位置已改变，请重新扫描".into()));
        }
        let info = handle_info(file).map_err(|e| skip(Reason::of(&e)))?;
        if let Some(kept) = keeper {
            self.distinct(&info, kept)?;
        }
        if record.identity.is_some() && info.identity != record.identity {
            return Err(Stop::Skip("同一路径的文件已被替换，请重新扫描".into()));
        }
        if (keeper.is_some() || record.ea != EaState::Empty)
            && (record.ea == EaState::Unknown || winfs::extended_attributes(file) != record.ea) {
            return Err(Stop::Skip("扩展属性已改变或无法核实，请重新扫描".into()));
        }
        let attrs = file.metadata().map_err(|e| skip(Reason::of(&e)))?.file_attributes();
        if attrs & crate::scan::GUARDED_ATTRIBUTES != record.attributes {
            return Err(Stop::Skip("只读、隐藏或系统属性已改变，请重新扫描".into()));
        }
        let removed = self.removed_links.get(&record.phys).copied().unwrap_or(0);
        // 先比较目标和保留件身份，优先报告两者变成同一文件。最终复核再查所有句柄。
        if (keeper.is_some() || final_check) && record.links.checked_sub(removed) != Some(info.links) {
            return Err(Stop::Skip("硬链接数量发生变化，请重新扫描".into()));
        }
        let dir = &self.snap.dirs[record.dir as usize];
        let (mut kind, mut attrs) = crate::places::protect_parents(&actual, &self.shared);
        if !same_path(path, &actual) {
            let (alias, extra) = crate::places::protect_parents(path, &self.shared);
            kind = crate::places::stronger(kind, alias);
            attrs |= extra;
        }
        if attrs != dir.attributes {
            return Err(Stop::Skip("上级目录的隐藏或系统属性已改变，请重新扫描".into()));
        }
        if kind != dir.protect {
            return Err(Stop::Skip("程序、项目或软件数据目录的保护类型已改变，请重新扫描".into()));
        }
        if info.size != expect.size {
            return Err(Stop::Skip(CHANGED.into()));
        }
        Ok(info)
    }

    fn read_and_check(&self, mut file: File, path: &str, id: u32, keeper: Option<&HandleInfo>) -> Result<Held, Stop> {
        let info = self.check_handle(&file, path, id, keeper, false)?;
        let expect = &self.snap.contents[self.snap.files[id as usize].content as usize];
        self.prog.set_current(path);
        if expect.sampled {
            return Err(Stop::Skip("上次只做了抽样，请重新扫描后再处理".into()));
        }
        let hash = hash_whole(&mut file, info.size, self.ctl, &|n| _ = self.prog.done_bytes.fetch_add(n, Relaxed));
        match hash {
            Ok(hash) if hash == expect.hash => Ok(Held { file, info }),
            Ok(_) | Err(ReadFail::Reason(Reason::Changed)) => Err(Stop::Skip(CHANGED.into())),
            Err(ReadFail::Reason(reason)) => Err(skip(reason)),
            Err(ReadFail::Cancelled) => Err(Stop::Cancelled),
        }
    }

    /// 找一份能留下的、完好的，并一直开着它：别的程序这时改不了也删不了它
    fn hold_keeper(&mut self, victim: u32) -> Result<(u32, Held), Stop> {
        let omitted = exclusions(self.snap);
        if excluded(self.snap, victim, &omitted) {
            return Err(Stop::Skip("排除范围已变化，请重新扫描".into()));
        }
        let pinned = self.plan.keepers.get(&victim).or_else(|| self.plan.guarded_keepers.get(&victim));
        let mut options = if let Some(&chosen) = pinned {
            vec![chosen]
        } else {
            self.plan.groups[self.plan.group_of[&victim] as usize]
                .iter().copied()
                .filter(|k| !self.plan.files.contains(k) && !guarded(self.snap, *k)
                    && can_vouch(self.snap, &self.volumes, victim, *k))
                .collect()
        };
        options.retain(|&k| !excluded(self.snap, k, &omitted));
        if let Some((keeper, held)) = self.verified.take() {
            if options.contains(&keeper) {
                return Ok((keeper, held));
            }
        }
        options.sort_by_key(|k| (self.volumes[root_of(self.snap, *k)].kind != DriveKind::Local, *k));
        let mut last = String::from("没有可以留下的那份");
        for keeper in options {
            let path = self.snap.file_path(keeper);
            let file = match winfs::open_guard(&path) {
                Ok(file) => file,
                Err(e) => {
                    let reason = Reason::of(&e);
                    if reason == Reason::Missing {
                        self.out.missing.push(keeper);
                    }
                    last = reason.text().into();
                    continue;
                }
            };
            match self.read_and_check(file, &path, keeper, None) {
                Ok(held) => return Ok((keeper, held)),
                Err(Stop::Skip(reason)) => last = reason,
                Err(stop) => return Err(stop),
            }
        }
        Err(Stop::Skip(format!("没找到可以留下的另一份，所以没有删（{last}）")))
    }

    fn distinct(&self, victim: &HandleInfo, keeper: &HandleInfo) -> Result<(), Stop> {
        match (victim.identity, keeper.identity) {
            (Some(a), Some(b)) if a == b => Err(Stop::Skip("和要留下的那份其实是同一个文件".into())),
            _ => Ok(()),
        }
    }

    fn fits_in_bin(&self, root: usize, size: u64) -> Result<(), Stop> {
        match self.volumes[root].recycle_limit {
            Some(limit) if size > limit => Err(Stop::Skip("比回收站的容量还大，放不进去".into())),
            _ => Ok(()),
        }
    }

    /// 网络盘上删完一份，马上看留下的那份还在不在；不在就立刻停手
    fn keeper_survived(&self, victim: u32, keeper: u32) -> Result<(), Stop> {
        if self.volumes[root_of(self.snap, victim)].kind != DriveKind::Remote {
            return Ok(());
        }
        let path = self.snap.file_path(keeper);
        let size = self.snap.file_size(&self.snap.files[keeper as usize]);
        match fs::metadata(verbatim(&path)) {
            Ok(meta) if meta.len() == size => Ok(()),
            _ => Err(Stop::Halt(format!("删掉一份后，留下的那份也打不开了，已经停手：{path}"))),
        }
    }

    fn open_victim(&self, path: &str) -> Result<File, Stop> {
        let opened = match self.plan.action {
            Action::Delete => winfs::open_to_delete(path),
            Action::Recycle => winfs::open_to_recycle(path),
        };
        opened.map_err(|e| skip(Reason::of(&e)))
    }

    fn remove_file(&mut self, victim: u32) -> Result<(), Stop> {
        let file = &self.snap.files[victim as usize];
        let path = self.snap.file_path(victim);
        let size = self.snap.file_size(file);
        if self.plan.action == Action::Recycle {
            self.fits_in_bin(root_of(self.snap, victim), size)?;
        }
        let (keeper, kept) = self.hold_keeper(victim)?;
        let opened = self.open_victim(&path)?;
        let held = self.read_and_check(opened, &path, victim, Some(&kept.info))?;
        self.ctl.checkpoint()?;
        let _streams = check_streams(self.snap, victim, keeper, self.ctl)?;
        // 确认时曾依赖一个未选中的相同副本。若它已失效，不能继续按旧的风险提示删除。
        let backup = self.plan.backups.get(&victim).copied();
        let held_backup = if let Some(id) = backup.filter(|&id| id != keeper) {
            let copy = self.snap.file_path(id);
            let changed = || Stop::Skip("确认后同内容备份已失效，可能只剩最后一份，请重新扫描并确认".into());
            let open = winfs::open_guard(&copy).map_err(|_| changed())?;
            match self.read_and_check(open, &copy, id, Some(&held.info)) {
                Ok(h) => Some((h, check_streams(self.snap, victim, id, self.ctl)?)),
                Err(Stop::Cancelled) => return Err(Stop::Cancelled),
                Err(_) => return Err(changed()),
            }
        } else { None };
        self.ctl.checkpoint()?;
        let kept_path = self.snap.file_path(keeper);
        let start = self.log.begin(self.plan.action, &path, size, &kept_path)?;
        // 主内容和已核对的流仍持有句柄。暂停、核验备份或同步日志期间，目录、
        // 链接数和新增的流依然可能变化。最后一次可暂停操作之后才做最终复核。
        let final_check = || -> Result<(), Stop> {
            self.ctl.checkpoint()?;
            let omitted = exclusions(self.snap);
            if [Some(victim), Some(keeper), backup].into_iter().flatten().any(|id| excluded(self.snap, id, &omitted)) {
                return Err(Stop::Skip("排除范围已变化，请重新扫描".into()));
            }
            if let (Some(id), Some((copy, _))) = (backup, &held_backup) {
                self.check_handle(&copy.file, &self.snap.file_path(id), id, Some(&held.info), true)?;
            }
            self.check_handle(&kept.file, &kept_path, keeper, None, true)?;
            self.check_handle(&held.file, &path, victim, Some(&kept.info), true)?;
            if file.streams.is_none() || winfs::named_streams(&path) != file.streams {
                return Err(Stop::Skip("附加数据流在核对期间发生变化或无法读取，没有删除".into()));
            }
            Ok(())
        };
        let checked = final_check();
        let removed = checked.and_then(|_| match self.plan.action {
            Action::Delete => winfs::delete_open_file(held.file).map_err(|e| skip(Reason::of(&e))),
            Action::Recycle => winfs::recycle_checked(&path, held.info).map(|place| {
                self.out.in_bin.push(place);
                drop(held);
            }).map_err(Stop::Skip),
        });
        if let Err(reason) = removed {
            self.log.finish(start, self.plan.action, false)?;
            return Err(reason);
        }
        self.out.files += 1;
        self.out.bytes += size;
        self.out.gone_files.push(victim);
        if self.plan.action == Action::Delete && file.links > 1 {
            *self.removed_links.entry(file.phys).or_default() += 1;
        }
        self.log.finish(start, self.plan.action, true)?;
        let survived = self.keeper_survived(victim, keeper);
        self.verified = Some((keeper, kept));
        survived
    }

}

/// 按方案执行。出问题的单独列出，其余照常处理
pub fn execute(snap: &Snapshot, plan: &Plan, ctl: &Control, prog: &Progress, log: &mut Log) -> Outcome {
    let _com = (plan.action == Action::Recycle).then(winfs::ComThread::enter);
    // 进度按要读的字节数算：每份要删的读一遍，每组留下的读一遍
    let cost = |f: u32| snap.file_size(&snap.files[f as usize]);
    let touched: HashSet<u32> = plan.files.iter().filter(|f| !plan.keepers.contains_key(f)).map(|f| plan.group_of[f]).collect();
    let mut required: HashSet<u32> = plan.keepers.values().copied().collect();
    required.extend(touched.iter().filter_map(|&g| plan.groups[g as usize].iter().copied().find(|f| !plan.files.contains(f))));
    let keepers: u64 = required.into_iter().map(cost).sum();
    let backups: u64 = plan.backups.iter().filter(|(f, id)| plan.keepers.get(*f) != Some(*id))
        .map(|(_, &id)| cost(id)).sum();
    prog.start(Phase::Removing, plan.files.len() as u64, plan.files.iter().map(|&f| cost(f)).sum::<u64>() + keepers + backups);

    let mut worker = Worker {
        shared: crate::places::SharedPlaces::load(),
        snap,
        plan,
        volumes: snap.roots.iter().map(|r| volume_of(r)).collect(),
        ctl,
        prog,
        log,
        verified: None,
        removed_links: HashMap::new(),
        out: Outcome::default(),
    };
    worker.out.problems = plan.summary.blocked.clone();
    let mut ordered = plan.keys();
    ordered.sort_by_key(|id| (plan.group_of[id], plan.keepers.get(id).copied()));
    for id in ordered {
        let result = ctl.checkpoint().map_err(Stop::from).and_then(|_| worker.remove_file(id));
        let path = snap.file_path(id);
        match result {
            Ok(()) => {}
            Err(Stop::Skip(reason)) => {
                if reason == Reason::Missing.text() {
                    worker.out.missing.push(id);
                }
                worker.out.problems.push(Problem { path, reason });
            }
            Err(Stop::Cancelled) => {
                worker.out.cancelled = true;
                break;
            }
            Err(Stop::Halt(reason)) => {
                worker.out.problems.push(Problem { path, reason });
                break;
            }
        }
        prog.done.fetch_add(1, Relaxed);
    }
    // 整块盘断开时每个文件都会“找不到”，那不算已经删掉
    let online: Vec<bool> = snap.roots.iter().map(|r| winfs::is_dir(r)).collect();
    let mut out = worker.out;
    let missing = std::mem::take(&mut out.missing);
    out.gone_files.extend(missing.into_iter().filter(|&f| online[root_of(snap, f)]));
    out
}

/// 把处理结果记回快照：删掉的、已经不在的都不再列出
pub fn apply(snap: &mut Snapshot, outcome: &Outcome) {
    let mut relinked = HashSet::new();
    for &f in &outcome.gone_files {
        let record = &snap.files[f as usize];
        if record.gone { continue; }
        if record.links > 1 { relinked.insert(record.phys); }
        let side = root_of(snap, f).min(1);
        snap.stats.files = snap.stats.files.saturating_sub(1);
        snap.stats.bytes = snap.stats.bytes.saturating_sub(snap.file_size(record));
        snap.stats.removed += 1;
        snap.stats.sides[side].files = snap.stats.sides[side].files.saturating_sub(1);
        snap.files[f as usize].gone = true;
    }
    // B 的最后一份消失后，A 的对应项也不再是跨目录匹配。
    if outcome.gone_files.is_empty() { return; }
    // 回收站可能只是移动了目录项。核实同一磁盘文件的实际链接数，不直接减一。
    if !relinked.is_empty() {
        for id in 0..snap.files.len() {
            let f = &snap.files[id];
            if f.gone || !relinked.contains(&f.phys) || f.identity.is_none() { continue; }
            let path = snap.file_path(id as u32);
            let Ok(file) = winfs::open_for_scan(&path) else { continue };
            if let Ok(info) = handle_info(&file) {
                if info.identity == f.identity && info.links > 0 && info.links < f.links {
                    snap.files[id].links = info.links;
                }
            }
        }
    }
    for (index, s) in snap.stats.sides.iter_mut().enumerate() {
        s.matched = 0;
        s.streams = 0;
        s.unchecked = snap.base_unchecked[index];
    }
    for group in by_content(snap) {
        if group.is_empty() { continue; }
        let first = &snap.files[group[0] as usize];
        if snap.mode == Mode::Compare {
            let side = root_of(snap, group[0]);
            if !group.iter().any(|&id| root_of(snap, id) != side) {
                if snap.incomplete_listing[1-side] || snap.unread_sizes[1-side].contains(&snap.file_size(first)) {
                    snap.stats.sides[side].unchecked += group.len() as u64;
                }
                continue;
            }
        } else if !group.iter().any(|&id| snap.files[id as usize].phys != first.phys) {
            continue;
        }
        for id in group {
            let record = &snap.files[id as usize];
            let side = root_of(snap, id).min(1);
            snap.stats.sides[side].matched += 1;
            if record.ea != EaState::Empty || record.streams.as_ref().is_none_or(|s| !s.is_empty()) {
                snap.stats.sides[side].streams += 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{cache::Cache, scan::{scan, Request}};

    #[test]
    fn keeper_stays_open_between_deletions_and_is_read_again_after_release() {
        let dir = std::env::temp_dir().join(format!("chachong-keeper-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        for name in ["a", "b", "c"] {
            fs::write(dir.join(name), b"same").unwrap();
        }
        let request = Request {
            mode: Mode::Find, roots: vec![dir.to_string_lossy().into_owned()], exclude: vec![],
            images: false, videos: false, docs: false, clips: false, songs: false, ai: false, setups: false,
        };
        let (ctl, prog) = (Control::default(), Progress::default());
        let snap = scan(&request, &Cache::open(Path::new(":memory:")).unwrap(), &ctl, &prog).unwrap();
        let plan = plan(&snap, &[1, 2], Action::Delete);
        let keeper = verbatim(&snap.file_path(0));
        let stamp = fs::metadata(&keeper).unwrap().modified().unwrap();
        let mut test_log = Log::open(&dir.join("test.csv"));
        let mut worker = Worker {
            shared: crate::places::SharedPlaces::load(),
            snap: &snap, plan: &plan, volumes: snap.roots.iter().map(|r| volume_of(r)).collect(),
            ctl: &ctl, prog: &prog, log: &mut test_log, verified: None, removed_links: HashMap::new(), out: Outcome::default(),
        };
        assert!(worker.remove_file(1).is_ok());
        assert!(fs::OpenOptions::new().write(true).open(&keeper).is_err());
        // 即便保留句柄中途释放，也不能凭修改时间和文件编号复用之前的结论。
        drop(worker.verified.take());
        fs::write(&keeper, b"diff").unwrap();
        fs::OpenOptions::new().write(true).open(&keeper).unwrap().set_modified(stamp).unwrap();
        assert!(matches!(worker.remove_file(2), Err(Stop::Skip(_))));
        assert_eq!(fs::read(verbatim(&snap.file_path(2))).unwrap(), b"same");
        drop(test_log);
        fs::remove_dir_all(dir).unwrap();
    }
}
