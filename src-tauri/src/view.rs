//! 把快照整理成界面上的一组一组：决定默认留哪份、哪些不自动勾选。

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::look::Kind;
use crate::model::*;
use crate::places::{is_executable, is_inside, is_program_part, same_path};
use crate::scan::SAME_TIME;
use crate::setups;
use crate::winfs::{join, volume_of, DriveKind, Volume};

pub const FLAG_PROGRAM: u32 = 1;
pub const FLAG_PROJECT: u32 = 2;
pub const FLAG_APP_DATA: u32 = 4;
pub const FLAG_HARD_LINK: u32 = 8;
pub const FLAG_NO_RECYCLE: u32 = 16;
pub const FLAG_PRIORITY: u32 = 32;
pub const FLAG_MAYBE_SAME: u32 = 64;
pub const FLAG_RUNS: u32 = 128;
pub const FLAG_STREAM: u32 = 256;
pub const FLAG_FORMAT: u32 = 512;
pub const FLAG_ATTRIBUTES: u32 = 1024;
pub const FLAG_DIR_ATTRIBUTES: u32 = 2048;
/// 有这些标记的不自动勾选
const NOT_AUTOMATIC: u32 = FLAG_PROGRAM | FLAG_PROJECT | FLAG_APP_DATA | FLAG_HARD_LINK | FLAG_MAYBE_SAME
    | FLAG_RUNS | FLAG_STREAM | FLAG_FORMAT | FLAG_ATTRIBUTES | FLAG_DIR_ATTRIBUTES;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Why {
    Priority,
    /// 画面最大、压缩最少（只用于相似图片和视频）
    BestQuality,
    /// 画面尺寸最大（只用于 AI 找到的：裁过再放大的也可能最大，不能叫画质最好）
    Largest,
    /// 文字最多、最新（只用于文档）
    MostText,
    Newest,
    /// 最长的（只用于视频片段）
    Longest,
    /// 完整的里音质最好（只用于音乐）
    BestSound,
    /// 版本最新（只用于安装包）
    NewestVersion,
    Oldest,
    PlainName,
    CreatedFirst,
    ShortestPath,
    SideA,
    /// 没有自动勾选任何一份
    Nothing,
}

#[derive(Clone, Debug, Serialize)]
pub struct Item {
    /// 文件在快照里的编号
    pub key: u32,
    pub dir: u32,
    pub name: String,
    pub mtime: i64,
    pub flags: u32,
    pub side: u8,
    pub tick: bool,
    /// 按规则应该留下的那一份
    pub keep: bool,
    pub size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media: Option<Media>,
    /// 与默认保留项相比，需要逐页或逐轨确认的差异
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media_warning: Option<String>,
    /// 和要留的那份有多像；要留的那份、内容相同的组没有
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<TextFacts>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clip: Option<ClipFacts>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ai: Option<AiFacts>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub song: Option<SongFacts>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub setup: Option<SetupFacts>,
}

/// 一首歌的音质，和要留的那份比差在哪
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SongFacts {
    pub tracks: u32,
    pub track_warning: Option<String>,
    pub seconds: f32,
    pub kbps: f32,
    pub codec: String,
    pub lossless: bool,
    /// 有几秒是要留的那份没有的，和反过来
    pub only: f32,
    pub lacks: f32,
    /// 音质比要留的那份好，删了可惜
    pub better: bool,
    /// 曲子一样，录音不一样：伴奏、现场、翻唱之类
    pub other: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Age {
    Older,
    Same,
    Newer,
    /// 看不出新旧
    Unknown,
}

/// 一个安装包的版本，和要留的那份比是新是旧
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SetupFacts {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub machine_warning: Option<String>,
    pub name: String,
    pub version: String,
    pub age: Age,
    /// 主版本号不同，可能要一起留着
    pub major: bool,
    /// 文件名对不上，靠里面写的软件名认出来的
    pub renamed: bool,
}

/// AI 找到的一份和要留的那份比，画面有什么不同
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct AiFacts {
    pub mirrored: bool,
    /// 转了方向
    pub turned: bool,
    /// 只是留下那份里的一块，占它百分之几
    pub part: Option<f32>,
    /// 反过来：留下的只是它的一块，占它百分之几。删了会丢画面
    pub more: Option<f32>,
}

/// 一段短视频在要留的那段长视频里的什么位置
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ClipFacts {
    pub parts: Vec<Part>,
    /// 大约有几秒是长的里找不到的
    pub missing: f32,
    /// 画面比长的更清楚，删了可惜
    pub sharper: bool,
}

/// 一份文档和要留的那份比，文字上差在哪
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct TextFacts {
    pub chars: u32,
    /// 这份有、要留的那份没有的字数；0 就是内容全在那份里
    pub only: u32,
    /// 要留的那份多出来的字数
    pub lacks: u32,
}

#[derive(Clone, Debug, Serialize)]
pub struct Related {
    pub via: u32,
    pub item: Item,
    pub score: f32,
}

#[derive(Clone, Debug, Serialize)]
pub struct Group {
    /// 这份只与某个组员直接匹配，不参加本组的勾选或删除。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub related: Vec<Related>,
    /// 每一份的大小；看着像的一组是最大那份的大小
    pub size: u64,
    pub items: Vec<Item>,
    pub saving: u64,
    pub why: Why,
    /// 当前分类、当前分数线内真正比中的内容对。只给删除方案使用。
    #[serde(skip)]
    pub(crate) direct: HashSet<(u32, u32)>,
}

fn direct_pairs(ids: impl Iterator<Item = u32>, neighbors: impl Fn(u32) -> Vec<u32>) -> HashSet<(u32, u32)> {
    let members: HashSet<_> = ids.collect();
    let mut pairs = HashSet::new();
    for &a in &members {
        for b in neighbors(a) {
            if members.contains(&b) {
                pairs.insert((a.min(b), a.max(b)));
            }
        }
    }
    pairs
}

#[derive(Clone, Debug, Serialize)]
pub struct View {
    pub dirs: Vec<String>,
    /// 内容完全相同的
    pub groups: Vec<Group>,
    /// 内容不同但看着像的
    pub images: Vec<Group>,
    pub videos: Vec<Group>,
    /// 短的内容在长的里，长的排在最前
    pub clips: Vec<Group>,
    /// AI 认为像的图片和视频
    pub ai: Vec<Group>,
    /// 文字有很多相同的文档
    pub docs: Vec<Group>,
    /// 同一首歌的不同版本
    pub songs: Vec<Group>,
    /// 同一个软件的新旧安装包
    pub setups: Vec<Group>,
}

/// 多像才算相似
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    /// 基本只有改过尺寸、压缩过、换过格式的
    Strict,
    /// 加了水印、调过亮度、连拍的也算
    #[default]
    Normal,
    Loose,
}

impl Level {
    /// 分数线。版式相同、文字不同的两页能到 80 分，所以平时的线定在它上面
    pub fn lowest(self) -> f32 {
        match self {
            Level::Strict => 93.0,
            Level::Normal => 83.0,
            Level::Loose => crate::similar::LOWEST,
        }
    }

    /// 文档：短的那份至少有百分之几的字，另一份里也有
    pub fn lowest_text(self) -> f32 {
        match self {
            Level::Strict => 95.0,
            Level::Normal => 60.0,
            Level::Loose => crate::texts::LOWEST,
        }
    }

    /// AI 找到的，按核对位置的分数。重复花纹、渐变色最多到过 78 分，平时的线定在它上面
    pub fn lowest_ai(self) -> f32 {
        match self {
            Level::Strict => 92.0,
            Level::Normal => 82.0,
            Level::Loose => crate::ai::LOWEST,
        }
    }

    /// 音乐：短的那首至少有百分之几的时间在长的里
    pub fn lowest_song(self) -> f32 {
        match self {
            Level::Strict => 95.0,
            Level::Normal => 80.0,
            Level::Loose => crate::songs::LEAST,
        }
    }

    /// 视频片段：短的那段至少有百分之几在长的里
    pub fn lowest_clip(self) -> f32 {
        match self {
            Level::Strict => 95.0,
            Level::Normal => 80.0,
            Level::Loose => crate::clips::LEAST,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Prefs {
    /// 优先保留这些文件夹里的，排在前面的更优先
    pub priority: Vec<String>,
    pub level: Level,
}

/// Windows 时间（1601 年起，每单位 100 纳秒）换成 1970 年起的毫秒
pub fn to_millis(ticks: u64) -> i64 {
    (ticks as i64 - 116_444_736_000_000_000) / 10_000
}

// ---------- 默认留哪份 ----------

/// 名字像是复制出来的：“旅行 (1)”“旅行 - 副本”“Copy of 旅行”
fn looks_copied(name: &str) -> bool {
    let stem = match name.rfind('.') {
        Some(dot) if dot > 0 => &name[..dot],
        _ => name,
    };
    let lower = stem.trim_end().to_lowercase();
    let without_number = match (lower.ends_with([')', '）']), lower.rfind(['(', '（'])) {
        (true, Some(open)) => {
            let inside = lower[open..].trim_matches(['(', ')', '（', '）']);
            if !inside.is_empty() && inside.len() <= 3 && inside.bytes().all(|b| b.is_ascii_digit()) {
                return true;
            }
            lower.as_str()
        }
        _ => lower.as_str(),
    };
    let tail = without_number.trim_end_matches(|c: char| c.is_ascii_digit() || c == ' ');
    tail.ends_with("副本") || tail.ends_with(" copy") || tail.ends_with("-copy") || lower.starts_with("copy of ")
}

struct Contender<'a> {
    index: usize,
    path: &'a str,
    name: &'a str,
    mtime: u64,
    ctime: u64,
}

fn priority_rank(path: &str, priority: &[String]) -> usize {
    priority.iter().position(|p| same_path(path, p) || is_inside(path, p)).unwrap_or(usize::MAX)
}

/// 按约定的顺序选出要留的那一份：优先文件夹 → 修改日期最早 → 名字不像副本 → 创建最早 → 路径最短
fn choose_keeper(all: &[Contender], priority: &[String]) -> Option<(usize, Why)> {
    let mut left: Vec<&Contender> = all.iter().collect();
    let mut why = Why::Priority;
    let mut decided = left.len() == 1;
    let mut narrow = |left: &mut Vec<&Contender>, reason: Why, keep: &dyn Fn(&Contender) -> bool| {
        let next: Vec<&Contender> = left.iter().copied().filter(|c| keep(c)).collect();
        if !decided && !next.is_empty() && next.len() < left.len() {
            why = reason;
            *left = next;
            decided = left.len() == 1;
        }
    };
    let rank = all.iter().map(|c| priority_rank(c.path, priority)).min()?;
    narrow(&mut left, Why::Priority, &|c| priority_rank(c.path, priority) == rank);
    let oldest = left.iter().map(|c| c.mtime).min()?;
    narrow(&mut left, Why::Oldest, &|c| c.mtime <= oldest.saturating_add(SAME_TIME));
    narrow(&mut left, Why::PlainName, &|c| !looks_copied(c.name));
    let first = left.iter().map(|c| c.ctime).min()?;
    narrow(&mut left, Why::CreatedFirst, &|c| c.ctime <= first.saturating_add(SAME_TIME));
    left.sort_by_key(|c| (c.path.chars().count(), c.path));
    if left.len() > 1 {
        why = Why::ShortestPath;
    }
    Some((left.first()?.index, why))
}

/// 对比两个文件夹时，只要两边都有的
fn spans(snap: &Snapshot, roots: impl Iterator<Item = u16>) -> bool {
    snap.mode == Mode::Find || roots.fold(0u8, |s, r| s | 1 << r.min(1)) == 0b11
}

// ---------- 组装 ----------

struct Builder<'a> {
    mixed_format: HashSet<u32>,
    snap: &'a Snapshot,
    prefs: &'a Prefs,
    volumes: Vec<Volume>,
    paths: Vec<String>,
    path_index: HashMap<String, u32>,
}

fn protect_flag(protect: Option<Protect>) -> u32 {
    match protect {
        Some(Protect::Program | Protect::Portable) => FLAG_PROGRAM,
        Some(Protect::Project) => FLAG_PROJECT,
        Some(Protect::AppData) => FLAG_APP_DATA,
        None => 0,
    }
}

impl Builder<'_> {
    fn path_id(&mut self, path: String) -> u32 {
        let next = self.paths.len() as u32;
        *self.path_index.entry(path).or_insert_with_key(|path| {
            self.paths.push(path.clone());
            next
        })
    }

    fn place_flags(&self, path: &str, root: u16) -> u32 {
        let mut flags = 0;
        if !self.volumes[root as usize].recycle {
            flags |= FLAG_NO_RECYCLE;
        }
        if priority_rank(path, &self.prefs.priority) != usize::MAX {
            flags |= FLAG_PRIORITY;
        }
        flags
    }

    fn item(&mut self, f: u32) -> Item {
        let file = &self.snap.files[f as usize];
        let dir = &self.snap.dirs[file.dir as usize];
        let content = &self.snap.contents[file.content as usize];
        let folder = self.snap.dir_path(file.dir);
        let mut flags = protect_flag(dir.protect) | self.place_flags(&folder, dir.root);
        if dir.protect.is_none()
            && dir.loose_program
            && (is_program_part(&file.name) || file.name.to_lowercase().ends_with(".exe"))
        {
            flags |= FLAG_PROGRAM;
        }
        if file.links > 1 {
            flags |= FLAG_HARD_LINK;
        }
        if file.attributes != 0 {
            flags |= FLAG_ATTRIBUTES;
        }
        if dir.attributes != 0 {
            flags |= FLAG_DIR_ATTRIBUTES;
        }
        if file.ea != EaState::Empty || file.streams.as_ref().is_none_or(|names| !names.is_empty()) {
            flags |= FLAG_STREAM;
        }
        if self.mixed_format.contains(&file.content) {
            flags |= FLAG_FORMAT;
        }
        if is_executable(&file.name) {
            flags |= FLAG_RUNS;
        }
        Item {
            key: f,
            dir: self.path_id(folder),
            name: file.name.clone(),
            mtime: to_millis(file.mtime),
            flags,
            side: dir.root.min(1) as u8,
            tick: false,
            keep: false,
            size: content.size,
            media: content.media.clone(),
            media_warning: None,
            score: None,
            text: None,
            clip: None,
            ai: None,
            song: None,
            setup: None,
        }
    }

    /// 内容相同的几份里，有两份在不同的网络盘上、名字也一样：可能是同一个文件的两条路径
    fn mark_two_paths(&self, items: &mut [Item]) {
        let place = |i: &Item| {
            let dir = self.snap.files[i.key as usize].dir;
            &self.volumes[self.snap.dirs[dir as usize].root as usize]
        };
        let risky: Vec<bool> = items
            .iter()
            .map(|a| {
                place(a).kind == DriveKind::Remote
                    && items.iter().any(|b| {
                        a.key != b.key
                            && place(b).kind == DriveKind::Remote
                            && place(a).root != place(b).root
                            && a.name.to_lowercase() == b.name.to_lowercase()
                    })
            })
            .collect();
        for (item, _) in items.iter_mut().zip(risky).filter(|(_, risky)| *risky) {
            item.flags |= FLAG_MAYBE_SAME;
        }
    }

    /// 给一组里的每一份打上默认勾选
    fn suggest(&self, items: &mut [Item], times: &[(u64, u64)]) -> Why {
        let full: Vec<String> = items.iter().map(|i| join(&self.paths[i.dir as usize], &i.name)).collect();
        let free: Vec<usize> = (0..items.len()).filter(|&i| items[i].flags & NOT_AUTOMATIC == 0).collect();
        if self.snap.mode == Mode::Compare {
            let ordinary = items.iter().any(|i| i.side == 0 && i.flags
                & (FLAG_ATTRIBUTES | FLAG_DIR_ATTRIBUTES | FLAG_PROGRAM | FLAG_PROJECT | FLAG_APP_DATA) == 0);
            for &i in &free {
                items[i].tick = ordinary && items[i].side == 1;
            }
            for item in items.iter_mut() {
                item.keep = item.side == 0;
            }
            return if items.iter().any(|i| i.tick) { Why::SideA } else { Why::Nothing };
        }
        let contenders: Vec<Contender> = free
            .iter()
            .map(|&i| Contender {
                index: i,
                path: &full[i],
                name: &items[i].name,
                mtime: times[i].0,
                ctime: times[i].1,
            })
            .collect();
        let Some((keeper, why)) = choose_keeper(&contenders, &self.prefs.priority) else {
            return Why::Nothing;
        };
        items[keeper].keep = true;
        for &i in &free {
            items[i].tick = i != keeper;
        }
        if free.len() > 1 {
            why
        } else {
            Why::Nothing
        }
    }

    /// 两份分别在两个不同的网络盘上、名字又一样：可能是同一个文件的两条路径，不敢自动勾
    fn mark_maybe_same(&self, items: &mut [Item], roots: &[u16]) {
        let place = |i: usize| &self.volumes[roots[i] as usize];
        let risky: Vec<usize> = (0..items.len())
            .filter(|&i| {
                place(i).kind == DriveKind::Remote
                    && (0..items.len()).filter(|&j| j != i).all(|j| {
                        place(j).kind == DriveKind::Remote
                            && place(j).root != place(i).root
                            && items[j].name.to_lowercase() == items[i].name.to_lowercase()
                    })
            })
            .collect();
        for i in risky {
            items[i].flags |= FLAG_MAYBE_SAME;
        }
    }
}

/// 画质的高低，越大越好。像素数差不多的（差 7% 以内）再看压缩得狠不狠
fn quality(media: &Media, size: u64) -> (i64, i64) {
    let pixels = ((media.width as f64 * media.height as f64).log2() * 10.0).round() as i64;
    if media.seconds == 0.0 {
        return (pixels, size as i64);
    }
    // 新编码同样码率下更清楚
    let worth = match media.codec.as_str() {
        "av1" => 2.0,
        "hevc" | "vp9" => 1.6,
        "h264" => 1.0,
        _ => 0.6,
    };
    (pixels, (media.kbps as f64 * worth) as i64)
}

pub(crate) fn media_warning(current: &Media, kept: &Media, different: u8, same_pixels: bool) -> Option<String> {
    if current.seconds == 0.0 {
        let mut notes = Vec::new();
        if current.cover || kept.cover { notes.push("包含独立封面，请连同动画核对".into()); }
        if current.motion || kept.motion { notes.push("动态照片内嵌视频未核实".into()); }
        if current.unverified_frames || kept.unverified_frames { notes.push("多视图或动画未完整解码，其他画面和停留时间未核实".into()); }
        if current.annotation != kept.annotation { notes.push("拍摄信息、图片说明、作者或其他元数据不同".into()); }
        if current.resolution != kept.resolution { notes.push("打印分辨率（DPI）、单位、像素比例或画布位置不同".into()); }
        if current.float_pixels != kept.float_pixels { notes.push("浮点图像原始数值不同，请核对亮度和细节".into()); }
        if u64::from(current.width) * u64::from(current.height) > u64::from(kept.width) * u64::from(kept.height) {
            notes.push(format!("保留图分辨率较低（{}×{} → {}×{}），可能丢失细节", current.width, current.height, kept.width, kept.height));
        }
        if current.frame_ms != kept.frame_ms { notes.push("各帧停留时间不同".into()); }
        if current.loops != kept.loops { notes.push("动画循环次数不同".into()); }
        if current.frames > 1 || kept.frames > 1 {
            notes.push(format!("共 {} 帧或页，请逐一确认", current.frames));
        }
        if current.alpha != kept.alpha { notes.push("透明度不同，请核对透明背景和图层边缘".into()); }
        if current.color_profile != kept.color_profile { notes.push("色彩配置不同，显示颜色可能不同".into()); }
        if notes.is_empty() && !same_pixels && (different != 0 || current.flat_graphic || kept.flat_graphic
            || (current.width, current.height) == (kept.width, kept.height)) {
            notes.push("请放大核对文字、金额和局部标记".into());
        }
        return (!notes.is_empty()).then(|| notes.join("，"));
    }
    let mut warnings = Vec::new();
    if current.color_profile != kept.color_profile { warnings.push("视频色彩范围、原色或传递曲线不同，显示效果可能不同"); }
    if current.playback != kept.playback { warnings.push("立体布局、左右眼顺序、默认播放、强制字幕或评论轨等播放属性不同"); }
    if current.annotation != kept.annotation { warnings.push("视频标题、轨道标题、语言、批注、作者、版权或创建时间等信息不同"); }
    if current.chapters || kept.chapters { warnings.push("包含章节，标题和时间未核实"); }
    if current.attachments || kept.attachments { warnings.push("含附件、封面或数据轨，未核实内容"); }
    if current.video_alpha || kept.video_alpha { warnings.push("视频含透明通道，透明度未逐帧核实"); }
    if current.seconds.max(kept.seconds) > 60.0 { warnings.push("长视频仅抽样比对，未逐帧核实"); }
    if (current.fps - kept.fps).abs() > 0.001 { warnings.push("帧率不同"); }
    if current.video_tracks > 1 || kept.video_tracks > 1 {
        warnings.push("包含多条视频轨，只核对了第一条画面");
    }
    let complete = |m: &Media| m.track_hashes.len() == m.audio.len() + m.subtitles.len();
    if !complete(current) || !complete(kept) {
        warnings.push("音轨或字幕未核对完整");
    }
    if current.audio.len() != kept.audio.len() {
        warnings.push("音轨数量不同");
    } else if current.audio != kept.audio {
        warnings.push("音轨语言不同");
    } else if complete(current) && complete(kept) && current.track_hashes[..current.audio.len()] != kept.track_hashes[..kept.audio.len()] {
        warnings.push("音轨内容、编码或时间不同");
    }
    if current.subtitles.len() != kept.subtitles.len() {
        warnings.push("字幕轨数量不同");
    } else if current.subtitles != kept.subtitles {
        warnings.push("字幕语言不同");
    } else if complete(current) && complete(kept) && current.track_hashes[current.audio.len()..] != kept.track_hashes[kept.audio.len()..] {
        warnings.push("字幕内容、编码或时间不同");
    }
    let mut notes: Vec<_> = warnings.into_iter().map(String::from).collect();
    if current.width > kept.width || current.height > kept.height {
        notes.push(format!("保留视频分辨率较低（{}×{} → {}×{}），可能丢失画面细节",
            current.width, current.height, kept.width, kept.height));
    }
    let gap = (current.seconds - kept.seconds).abs();
    let shorter = current.seconds.min(kept.seconds);
    if gap > 0.001 {
        notes.push(format!("较长版本多 {gap:.3} 秒，尾段未核实"));
    }
    if different == u8::MAX {
        notes.push("多处画面差异、显示时刻不同或未能完成逐帧核对".into());
    } else if different != 0 {
        let times = (0..crate::look::MOMENTS).filter(|&i| different & (1 << i) != 0)
            .map(|i| format!("{:.2}", (i as f32 + 0.5) * shorter / crate::look::MOMENTS as f32))
            .collect::<Vec<_>>().join("、");
        notes.push(format!("约 {times} 秒处画面差异、显示时刻不同或无法比对"));
    }
    if different != 0 && (current.width, current.height) != (kept.width, kept.height) {
        notes.push("分辨率不同，请放大核对文字、金额和局部标记".into());
    }
    (!notes.is_empty()).then(|| notes.join("，"))
}

/// 相似的一组：先定要留的，再把和它直接比过、够像的归到它名下。
/// 不会出现“甲像乙、乙像丙，就把丙当成甲的副本”
/// `ai` 为真时用 AI 找到的那些，一律不自动勾选
fn similar_groups(b: &mut Builder, by_content: &[Vec<u32>], kind: Kind, ai: bool) -> Vec<Group> {
    struct Unit {
        content: u32,
        keeper: u32,
        order: (bool, usize, (i64, i64), u64, u64, String),
    }
    let snap = b.snap;
    let docs = kind == Kind::Document;
    // 正文或完整像素一致的只比较一次。保留每个文件自己的内容编号和摘要。
    let identical: &[Vec<u32>] = match kind {
        Kind::Document => &snap.normalized,
        Kind::Image => &snap.pixel_groups,
        _ => &[],
    };
    let mut combined;
    let mut multiple = HashSet::new();
    let by_content = if !identical.is_empty() {
        combined = by_content.to_vec();
        for set in identical {
            let head = set[0] as usize;
            if !ai && set.iter().filter(|&&id| !by_content[id as usize].is_empty()).take(2).count() == 2 {
                multiple.insert(set[0]);
            }
            for &id in &set[1..] {
                combined[head].extend_from_slice(&by_content[id as usize]);
            }
        }
        combined.as_slice()
    } else { by_content };
    let lowest = if docs { b.prefs.level.lowest_text() } else { b.prefs.level.lowest() };
    let is_kind = |p: &Pair| match p.missing {
        Some(_) => docs,
        None => snap.contents[p.a as usize].media.as_ref().is_some_and(|m| !docs && (m.seconds > 0.0) == (kind == Kind::Video)),
    };
    let mut near: HashMap<u32, Vec<(u32, f32)>> = HashMap::new();
    for &id in &multiple {
        near.insert(id, Vec::new());
    }
    let mut gone: HashMap<(u32, u32), u32> = HashMap::new();
    let mut different = HashMap::new();
    let mut like: HashMap<(u32, u32), &Alike> = HashMap::new();
    let listed: Vec<Pair> = if ai {
        // 已经列在“相似图片”“相似视频”里的不再列一遍
        let shown: HashSet<(u32, u32)> =
            snap.pairs.iter().filter(|p| p.missing.is_none() && p.score >= lowest).map(|p| (p.a.min(p.b), p.a.max(p.b))).collect();
        let list = snap.ai.iter().filter(|p| p.score >= b.prefs.level.lowest_ai() && !shown.contains(&(p.a.min(p.b), p.a.max(p.b))));
        list.map(|p| {
            like.insert((p.a, p.b), p);
            Pair { a: p.a, b: p.b, score: p.score, missing: None, differing_frames: 0 }
        })
        .collect()
    } else {
        snap.pairs.iter().filter(|p| p.score >= lowest).copied().collect()
    };
    for p in listed.iter().filter(|p| is_kind(p)) {
        if !by_content[p.a as usize].is_empty() && !by_content[p.b as usize].is_empty() {
            near.entry(p.a).or_default().push((p.b, p.score));
            near.entry(p.b).or_default().push((p.a, p.score));
            if p.differing_frames != 0 {
                different.insert((p.a.min(p.b), p.a.max(p.b)), p.differing_frames);
            }
            if let Some((x, y)) = p.missing {
                gone.insert((p.a, p.b), x);
                gone.insert((p.b, p.a), y);
            }
        }
    }
    let mut items: HashMap<u32, Vec<Item>> = HashMap::new();
    let mut units = Vec::new();
    for &content in near.keys() {
        let mut seen = HashSet::new();
        let mut list = Vec::new();
        for &f in by_content[content as usize].iter().filter(|&&f| seen.insert(snap.files[f as usize].phys)) {
            list.push(b.item(f));
        }
        b.mark_two_paths(&mut list);
        let full: Vec<String> = list.iter().map(|i| join(&b.paths[i.dir as usize], &i.name)).collect();
        let free: Vec<usize> = (0..list.len()).filter(|&i| list[i].flags & NOT_AUTOMATIC == 0).collect();
        let pool: Vec<usize> = if free.is_empty() { (0..list.len()).collect() } else { free.clone() };
        let contenders: Vec<Contender> = pool
            .iter()
            .map(|&i| {
                let file = &snap.files[list[i].key as usize];
                Contender { index: i, path: &full[i], name: &list[i].name, mtime: file.mtime, ctime: file.ctime }
            })
            .collect();
        let best = if docs {
            contenders.iter().min_by_key(|c| (priority_rank(c.path, &b.prefs.priority), std::cmp::Reverse(c.mtime), c.path)).unwrap().index
        } else if multiple.contains(&content) {
            contenders.iter().min_by_key(|c| (priority_rank(c.path, &b.prefs.priority),
                std::cmp::Reverse(list[c.index].size), c.mtime, c.path)).unwrap().index
        } else {
            let Some((best, _)) = choose_keeper(&contenders, &b.prefs.priority) else { continue };
            best
        };
        let file = &snap.files[list[best].key as usize];
        let c = &snap.contents[content as usize];
        // 文档先看字数，一样多的留最新的
        let (first, mut second) = if docs { (c.chars.unwrap_or(0) as i64, 0) } else { quality(c.media.as_ref().unwrap(), list[best].size) };
        if ai {
            // 翻转、调色后重新存的，文件大一点不代表更清楚；一样大时留最早的，更可能是原图
            second = 0;
        }
        let time = if docs { u64::MAX - file.mtime } else { file.mtime };
        units.push(Unit {
            content,
            keeper: list[best].key,
            // 程序和项目里的排最后：别的能留就不靠它们
            order: (free.is_empty(), priority_rank(&full[best], &b.prefs.priority), (-first, -second), time, file.ctime, full[best].clone()),
        });
        items.insert(content, list);
    }
    units.sort_by(|a, b| a.order.cmp(&b.order));
    let rank: HashMap<u32, usize> = units.iter().map(|u| (u.content, u.order.1)).collect();

    let mut taken: HashSet<u32> = HashSet::new();
    let mut groups = Vec::new();
    let mut owner = HashMap::new();
    for unit in &units {
        if taken.contains(&unit.content) {
            continue;
        }
        let mut members: Vec<(u32, f32)> =
            near[&unit.content].iter().copied().filter(|(c, _)| !taken.contains(c) && items.contains_key(c)).collect();
        if members.is_empty() && !multiple.contains(&unit.content) {
            continue;
        }
        members.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        let direct = direct_pairs(std::iter::once(unit.content).chain(members.iter().map(|m| m.0)),
            |id| near[&id].iter().map(|m| m.0).collect());
        let mut all = Vec::new();
        for (content, score) in std::iter::once((unit.content, None)).chain(members.iter().map(|m| (m.0, Some(m.1)))) {
            taken.insert(content);
            owner.insert(content, groups.len());
            for mut item in items.remove(&content).unwrap() {
                item.keep = item.key == unit.keeper;
                if !docs && !item.keep {
                    let mask = different.get(&(content.min(unit.content), content.max(unit.content))).copied().unwrap_or(0);
                    let keeper = snap.files[unit.keeper as usize].content;
                    item.media_warning = item.media.as_ref().zip(snap.contents[keeper as usize].media.as_ref())
                        .and_then(|(m, kept)| media_warning(m, kept, mask, content == unit.content));
                }
                // 多页图片和音轨、字幕有差异的视频，由用户看过再定。
                item.tick = !docs && !ai && !item.keep && item.flags & NOT_AUTOMATIC == 0 && item.media_warning.is_none();
                item.score = if item.keep { None } else { Some(score.unwrap_or(100.0)) };
                if docs {
                    let part = |from, to| gone.get(&(from, to)).copied().unwrap_or(0);
                    let chars = snap.contents[content as usize].chars.unwrap_or(0);
                    let facts = TextFacts { chars, only: part(content, unit.content), lacks: part(unit.content, content) };
                    item.score = item.score.map(|_| 100.0 * (chars - facts.only.min(chars)) as f32 / chars.max(1) as f32);
                    item.text = Some(facts);
                }
                if let Some(p) = like.get(&(content, unit.content)).or(like.get(&(unit.content, content))) {
                    // 占满了就是整张都在，不算裁过
                    let share = Some(p.place.w * p.place.h * 100.0).filter(|s| *s < 96.0);
                    let inside = (p.a == content) == p.first_inside;
                    item.ai = Some(AiFacts {
                        mirrored: p.place.mirrored,
                        turned: p.place.turns != 0,
                        part: share.filter(|_| inside),
                        more: share.filter(|_| !inside),
                    });
                }
                all.push(item);
            }
        }
        all.sort_by_key(|i| !i.keep);
        let why = if !docs && !ai && !all.iter().any(|i| i.tick) {
            Why::Nothing
        } else if members.iter().any(|m| rank[&m.0] > unit.order.1) {
            Why::Priority
        } else if docs {
            let less = |i: &Item| i.text.is_some_and(|t| t.chars as i64 != -unit.order.2 .0);
            if all.iter().any(less) { Why::MostText } else { Why::Newest }
        } else if ai {
            Why::Largest
        } else {
            Why::BestQuality
        };
        let saving = all.iter().filter(|i| !i.keep && i.flags & FLAG_HARD_LINK == 0).map(|i| i.size).sum();
        groups.push(Group { related: vec![], size: all.iter().map(|i| i.size).max().unwrap_or(0), items: all, saving, why, direct });
    }
    // A 与 B、B 与 C 达标而 A 与 C 未达标时，显示 B–C，但不让 C 以 A 为删除依据。
    let representatives: HashMap<_, _> = units.iter().map(|u| (u.content, u.keeper)).collect();
    for u in units.iter().filter(|u| !taken.contains(&u.content)) {
        let Some(&(via, score)) = near[&u.content].iter().filter(|(id, _)| owner.contains_key(id))
            .max_by(|a, b| a.1.total_cmp(&b.1).then(b.0.cmp(&a.0))) else { continue };
        for item in items.remove(&u.content).unwrap_or_default() {
            groups[owner[&via]].related.push(Related { via: representatives[&via], item, score });
        }
    }
    groups.sort_by(|a, b| b.saving.cmp(&a.saving).then(a.items[0].key.cmp(&b.items[0].key)));
    groups
}

/// 截取片段时整轨摘要不能证明所选时间段内的轨道一致。
pub(crate) fn clip_warning(current: &Media, kept: &Media) -> Option<String> {
    let mut notes = vec!["片段按声音定位和画面抽样判断，可能漏掉短暂变化，请核对原片".to_string()];
    for (label, m) in [("本段", current), ("保留件", kept)] {
        if let Some(end) = m.audio_seconds.filter(|s| s - m.seconds > 0.001) {
            let sound = match m.tail_signal {
                Some(true) => "含声音信号，另一份是否保留了这段声音尚未核实",
                Some(false) => "解码为静音",
                None => "声音未核实",
            };
            notes.push(format!("{label}画面至 {:.3} 秒，首条音轨至 {end:.3} 秒，画面覆盖不含末尾 {:.3} 秒音轨（{sound}）",
                m.seconds, end - m.seconds));
        }
    }
    if current.color_profile != kept.color_profile { notes.push("视频色彩范围、原色或传递曲线不同".into()); }
    if current.playback != kept.playback { notes.push("立体布局、眼序、默认播放、强制字幕或评论轨等播放属性不同".into()); }
    if current.annotation != kept.annotation { notes.push("视频标题、轨道语言、批注、作者、版权或拍摄时间等信息不同".into()); }
    if current.audio.len().max(kept.audio.len()) > 1 || current.audio != kept.audio {
        notes.push(format!("音轨分别为 {} 和 {} 条，使用首轨和可读取的默认轨定位，未逐轨核实内容和语言",
            current.audio.len(), kept.audio.len()));
    }
    if !current.subtitles.is_empty() || !kept.subtitles.is_empty() {
        notes.push(format!("字幕分别为 {} 和 {} 条，内容未核实", current.subtitles.len(), kept.subtitles.len()));
    }
    if current.video_tracks.max(kept.video_tracks) > 1 || current.attachments || kept.attachments
        || current.chapters || kept.chapters {
        notes.push("额外画面、附件或章节未核实".into());
    }
    (!notes.is_empty()).then(|| notes.join("，"))
}

/// 视频片段：每段短的归到一段比它长、直接比中过的名下。都不自动勾选
fn clip_groups(b: &mut Builder, by_content: &[Vec<u32>]) -> Vec<Group> {
    let snap = b.snap;
    let level = b.prefs.level;
    let media = |c: u32| snap.contents[c as usize].media.as_ref();
    let seconds = |c: u32| media(c).map_or(0.0, |m| m.seconds);
    // 已经列在“相似视频”里的不再列一遍
    let alike: HashSet<(u32, u32)> =
        snap.pairs.iter().filter(|p| p.missing.is_none() && p.score >= level.lowest()).flat_map(|p| [(p.a, p.b), (p.b, p.a)]).collect();
    let mut inside: BTreeMap<u32, Vec<&Clip>> = BTreeMap::new();
    for c in &snap.clips {
        let enough = crate::clips::covered(&c.parts) * 100.0 >= seconds(c.a) * level.lowest_clip() || missing(c, seconds(c.a)) == 0.0;
        if enough && !alike.contains(&(c.a, c.b)) && !by_content[c.a as usize].is_empty() && !by_content[c.b as usize].is_empty() {
            inside.entry(c.a).or_default().push(c);
        }
    }
    // 一份内容有几个副本时，用哪个文件代表它
    let keeper = |b: &Builder, c: u32| -> (usize, u32) {
        let paths: Vec<(u32, String)> = by_content[c as usize].iter().map(|&f| (f, snap.file_path(f))).collect();
        let list: Vec<Contender> = paths
            .iter()
            .enumerate()
            .map(|(index, (f, path))| {
                let file = &snap.files[*f as usize];
                Contender { index, path, name: &file.name, mtime: file.mtime, ctime: file.ctime }
            })
            .collect();
        let at = choose_keeper(&list, &b.prefs.priority).map_or(0, |k| k.0);
        (priority_rank(&paths[at].1, &b.prefs.priority), paths[at].0)
    };
    let mut shorts: Vec<u32> = inside.keys().copied().collect();
    // 从长到短：轮到一段时，比它长的都已经有着落
    shorts.sort_by(|&x, &y| seconds(y).total_cmp(&seconds(x)).then(x.cmp(&y)));
    let mut taken: HashSet<u32> = HashSet::new();
    let mut heads: BTreeMap<u32, Vec<&Clip>> = BTreeMap::new();
    let mut preferred: HashSet<u32> = HashSet::new();
    for short in shorts {
        let mut options: Vec<(usize, i64, (i64, i64), u32, &Clip)> = inside[&short]
            .iter()
            .filter(|c| !taken.contains(&c.b))
            .map(|&c| {
                let (rank, file) = keeper(b, c.b);
                let (pixels, bits) = quality(media(c.b).unwrap(), snap.contents[c.b as usize].size);
                (rank, -(seconds(c.b).round() as i64), (-pixels, -bits), file, c)
            })
            .collect();
        options.sort_by(|x, y| (x.0, x.1, x.2, x.3).cmp(&(y.0, y.1, y.2, y.3)));
        let Some(best) = options.first() else { continue };
        if options.iter().any(|o| o.0 > best.0) {
            preferred.insert(best.4.b);
        }
        taken.insert(short);
        heads.entry(best.4.b).or_default().push(best.4);
    }
    // 短片 C 只出现在已归入 A 的 B 中时，将 B/C 作为独立只读关系显示。
    // 只读短片不加入 items 或 direct，不能拿 A 当作 C 的保留依据。
    let mut related_to: HashMap<u32, Vec<&Clip>> = HashMap::new();
    for (&short, matches) in &inside {
        if !taken.contains(&short) && !heads.contains_key(&short) {
            if let Some(&clip) = matches.iter().filter(|c| taken.contains(&c.b))
                .max_by(|x, y| x.score.total_cmp(&y.score).then(y.b.cmp(&x.b))) {
                related_to.entry(clip.b).or_default().push(clip);
            }
        }
    }
    let mut groups = Vec::new();
    for (long, mut clips) in heads {
        let mut head = b.item(keeper(b, long).1);
        head.keep = true;
        let sharp = |c: u32| quality(media(c).unwrap(), 0).0;
        // 按在长视频里出现的先后排
        clips.sort_by(|x, y| x.parts[0].at.total_cmp(&y.parts[0].at).then(x.a.cmp(&y.a)));
        let mut items = vec![head];
        let mut related = Vec::new();
        let direct = direct_pairs(std::iter::once(long).chain(clips.iter().map(|c| c.a)),
            |id| inside.get(&id).into_iter().flatten().map(|c| c.b).collect());
        for c in clips {
            let via = items.len();
            let mut seen = HashSet::new();
            for &f in by_content[c.a as usize].iter().filter(|&&f| seen.insert(snap.files[f as usize].phys)) {
                let mut item = b.item(f);
                item.score = Some(c.score);
                item.media_warning = clip_warning(media(c.a).unwrap(), media(long).unwrap());
                item.clip = Some(ClipFacts { parts: c.parts.clone(), missing: missing(c, seconds(c.a)), sharper: sharp(c.a) > sharp(long) });
                items.push(item);
            }
            for extra in related_to.get(&c.a).into_iter().flatten() {
                let mut seen = HashSet::new();
                for &f in by_content[extra.a as usize].iter().filter(|&&f| seen.insert(snap.files[f as usize].phys)) {
                    let mut item = b.item(f);
                    item.score = Some(extra.score);
                    item.media_warning = clip_warning(media(extra.a).unwrap(), media(extra.b).unwrap());
                    item.clip = Some(ClipFacts { parts: extra.parts.clone(), missing: missing(extra, seconds(extra.a)), sharper: sharp(extra.a) > sharp(extra.b) });
                    related.push(Related { via: items[via].key, item, score: extra.score });
                }
            }
        }
        let saving = items.iter().filter(|i| !i.keep && i.flags & FLAG_HARD_LINK == 0).map(|i| i.size).sum();
        let why = if preferred.contains(&long) { Why::Priority } else { Why::Longest };
        groups.push(Group { related, size: items.iter().map(|i| i.size).max().unwrap_or(0), items, saving, why, direct });
    }
    groups.sort_by(|a, b| b.saving.cmp(&a.saving).then(a.items[0].key.cmp(&b.items[0].key)));
    groups
}

/// 以一份为准，把和它直接有关系的归到它名下；一律不自动勾选。
/// `order` 越小越该留，优先文件夹排在它前面。`facts` 填上每一份和要留的那份差在哪，后一个编号是要留的那份
fn star_groups<K: Ord + Clone>(
    b: &mut Builder,
    by_content: &[Vec<u32>],
    near: &BTreeMap<u32, BTreeSet<u32>>,
    order: impl Fn(u32) -> K,
    facts: impl Fn(&mut Item, u32, u32),
    why: Why,
) -> Vec<Group> {
    let snap = b.snap;
    let mut units: Vec<_> = near
        .keys()
        .filter_map(|&content| {
            // 一份内容有几个副本时，用哪个文件代表它
            let paths: Vec<(u32, String)> = by_content[content as usize].iter().map(|&f| (f, snap.file_path(f))).collect();
            let list: Vec<Contender> = paths
                .iter()
                .enumerate()
                .map(|(index, (f, path))| {
                    let file = &snap.files[*f as usize];
                    Contender { index, path, name: &file.name, mtime: file.mtime, ctime: file.ctime }
                })
                .collect();
            let at = choose_keeper(&list, &b.prefs.priority)?.0;
            let (keeper, path) = &paths[at];
            let guarded = b.item(*keeper).flags & NOT_AUTOMATIC & !FLAG_PROGRAM != 0;
            let time = u64::MAX - snap.files[*keeper as usize].mtime;
            Some(((guarded, priority_rank(path, &b.prefs.priority), order(content), time, path.clone()), content, *keeper))
        })
        .collect();
    units.sort();
    let rank: HashMap<u32, usize> = units.iter().map(|u| (u.1, u.0 .1)).collect();
    let position: HashMap<u32, usize> = units.iter().enumerate().map(|(i, u)| (u.1, i)).collect();
    let mut taken: HashSet<u32> = HashSet::new();
    let mut groups = Vec::new();
    let mut owner = HashMap::new();
    for (place, content, keeper) in &units {
        if !taken.insert(*content) {
            continue;
        }
        let mut members: Vec<u32> = near[content].iter().copied().filter(|c| !taken.contains(c) && position.contains_key(c)).collect();
        members.sort_unstable_by_key(|c| position[c]);
        let direct = direct_pairs(std::iter::once(*content).chain(members.iter().copied()),
            |id| near[&id].iter().copied().collect());
        if members.is_empty() {
            continue;
        }
        let mut items = Vec::new();
        for &c in std::iter::once(content).chain(&members) {
            taken.insert(c);
            owner.insert(c, groups.len());
            let mut seen = HashSet::new();
            for &f in by_content[c as usize].iter().filter(|&&f| seen.insert(snap.files[f as usize].phys)) {
                let mut item = b.item(f);
                item.keep = f == *keeper;
                item.score = (!item.keep).then_some(100.0);
                facts(&mut item, c, *content);
                items.push(item);
            }
        }
        items.sort_by_key(|i| !i.keep);
        let saving = items.iter().filter(|i| !i.keep && i.flags & FLAG_HARD_LINK == 0).map(|i| i.size).sum();
        let why = if members.iter().any(|m| rank[m] > place.1) { Why::Priority } else { why };
        groups.push(Group { related: vec![], size: items.iter().map(|i| i.size).max().unwrap_or(0), items, saving, why, direct });
    }
    for (_, content, _) in &units {
        if owner.contains_key(content) { continue; }
        let Some(via) = near[content].iter().find(|&v| owner.contains_key(v)) else { continue };
        let mut seen = HashSet::new();
        for &key in &by_content[*content as usize] {
            if seen.insert(snap.files[key as usize].phys) {
                groups[owner[via]].related.push(Related { via: units[position[via]].2, item: b.item(key), score: 0.0 });
            }
        }
    }
    groups.sort_by(|a, b| b.saving.cmp(&a.saving).then(a.items[0].key.cmp(&b.items[0].key)));
    groups
}

fn connect(near: &mut BTreeMap<u32, BTreeSet<u32>>, by_content: &[Vec<u32>], a: u32, b: u32) {
    if !by_content[a as usize].is_empty() && !by_content[b as usize].is_empty() {
        near.entry(a).or_default().insert(b);
        near.entry(b).or_default().insert(a);
    }
}

/// 音质的高低，越大越好。无损的再看码率；有损的，新编码同样码率下更好
fn sound_quality(song: &Song) -> (bool, i64) {
    let worth = match song.codec.as_str() {
        _ if song.lossless => return (true, 0),
        "opus" => 1.6,
        "aac" | "vorbis" => 1.3,
        _ => 1.0,
    };
    (false, (song.kbps * worth / 16.0).round() as i64)
}

pub(crate) fn song_facts(s: &Song, kept: &Song, only: f32, lacks: f32, other: bool, speed_adjusted: bool) -> SongFacts {
    let mut warnings = Vec::new();
    if s.tracks.max(kept.tracks) > 1 {
        let track = |song: &Song| {
            let mut text = format!("第 {} 条", song.track + 1);
            if let Some(default) = song.default_track {
                if default == song.track { text.push_str("（默认）"); }
                else { text.push_str(&format!("（默认第 {} 条）", default + 1)); }
            }
            text
        };
        warnings.push(format!("本份比对{}音轨，保留件比对{}音轨，其他音轨未核对", track(s), track(kept)));
    }
    if s.side_signal != kept.side_signal {
        warnings.push("左右声道差分不同，请核对立体声内容".into());
    }
    if s.multichannel || kept.multichannel {
        if s.multichannel && s.channel_hash.is_none() || kept.multichannel && kept.channel_hash.is_none() {
            warnings.push("未能完整核对多声道录音，请逐声道检查".into());
        } else if s.channel_hash != kept.channel_hash {
            warnings.push("多声道原始录音或声道布局不同，请核对低频等各声道".into());
        }
    }
    if speed_adjusted {
        warnings.push("经小幅变速校正后匹配，请核对播放速度和录音内容".into());
    }
    SongFacts {
        tracks: s.tracks,
        track_warning: (!warnings.is_empty()).then(|| warnings.join("，")),
        seconds: s.seconds,
        kbps: s.kbps,
        codec: s.codec.clone(),
        lossless: s.lossless,
        only,
        lacks,
        better: sound_quality(s) > sound_quality(kept),
        other,
    }
}

fn song_groups(b: &mut Builder, by_content: &[Vec<u32>]) -> Vec<Group> {
    let snap = b.snap;
    let level = b.prefs.level;
    let song = |c: u32| snap.contents[c as usize].song.as_ref();
    let mut near = BTreeMap::new();
    let mut twins: HashMap<(u32, u32), (&Twin, (f32, f32))> = HashMap::new();
    // 比谁少一截的，不能当“完整的那份”
    let mut partial: HashSet<u32> = HashSet::new();
    for t in &snap.songs {
        let whole = t.share >= level.lowest_song() || t.gone.0 == 0.0;
        if song(t.a).is_none() || song(t.b).is_none() || !whole || t.score < crate::songs::SAME && level != Level::Loose {
            continue;
        }
        connect(&mut near, by_content, t.a, t.b);
        twins.insert((t.a, t.b), (t, t.gone));
        twins.insert((t.b, t.a), (t, (t.gone.1, t.gone.0)));
        if t.gone.1 > t.gone.0 + 5.0 {
            partial.insert(t.a);
        } else if t.gone.0 > t.gone.1 + 5.0 {
            partial.insert(t.b);
        }
    }
    let order = |c: u32| (partial.contains(&c), std::cmp::Reverse(song(c).unwrap().tracks), song(c).unwrap().side_signal.is_none(),
        std::cmp::Reverse(sound_quality(song(c).unwrap())), snap.contents[c as usize].size);
    let facts = |item: &mut Item, c: u32, keep: u32| {
        let s = song(c).unwrap();
        let twin = twins.get(&(c, keep));
        item.score = item.score.map(|s| twin.map_or(s, |t| t.0.score));
        let (only, lacks) = twin.map_or((0.0, 0.0), |t| t.1);
        let kept = song(keep).unwrap();
        if s.side_signal != kept.side_signal || s.channel_hash != kept.channel_hash
            || s.multichannel && s.channel_hash.is_none() || kept.multichannel && kept.channel_hash.is_none() {
            item.score = None;
        }
        item.song = Some(song_facts(s, kept, only, lacks, twin.is_some_and(|t| t.0.score < crate::songs::SAME),
            twin.is_some_and(|t| t.0.speed_adjusted)));
    };
    star_groups(b, by_content, &near, order, facts, Why::BestSound)
}

pub(crate) fn setup_facts(s: &Setup, k: &Setup, same: bool) -> SetupFacts {
    let age = match setups::newer(s, k) {
        _ if same => Age::Same,
        Some(Ordering::Less) => Age::Older,
        Some(Ordering::Equal) => Age::Same,
        Some(Ordering::Greater) => Age::Newer,
        None => Age::Unknown,
    };
    SetupFacts { name: s.name.clone(), version: s.version.clone(), age, major: setups::other_major(s, k),
        renamed: s.stem != k.stem, machine_warning: setups::machine_warning(s, k) }
}

fn setup_groups(b: &mut Builder, by_content: &[Vec<u32>]) -> Vec<Group> {
    let snap = b.snap;
    let setup = |c: u32| snap.contents[c as usize].setup.as_ref();
    let mut near = BTreeMap::new();
    // 比几个新、比几个旧。直接按“谁比谁新”排不行：有的两两之间看不出新旧
    let mut wins: HashMap<u32, i64> = HashMap::new();
    for &(x, y) in &snap.setups {
        let (Some(a), Some(c)) = (setup(x), setup(y)) else { continue };
        if b.prefs.level == Level::Strict && setups::other_major(a, c) || by_content[x as usize].is_empty() || by_content[y as usize].is_empty() {
            continue;
        }
        connect(&mut near, by_content, x, y);
        let up = setups::newer(a, c).map_or(0, |o| o as i64);
        *wins.entry(x).or_default() += up;
        *wins.entry(y).or_default() -= up;
    }
    let order = |c: u32| std::cmp::Reverse(wins.get(&c).copied().unwrap_or(0));
    let facts = |item: &mut Item, c: u32, keep: u32| {
        let (s, k) = (setup(c).unwrap(), setup(keep).unwrap());
        item.setup = Some(setup_facts(s, k, c == keep));
    };
    star_groups(b, by_content, &near, order, facts, Why::NewestVersion)
}

/// 保留短于一秒的缺口，只消除浮点计算产生的微小误差。
fn missing(clip: &Clip, seconds: f32) -> f32 {
    let left = seconds - crate::clips::covered(&clip.parts);
    if left < 0.001 {
        0.0
    } else {
        left
    }
}

// 各列表仍用用户选中的路径显示。把实际优先目录展开到它在各扫描根中的别名，
// 同一优先级的所有路径排在下一优先级之前。
fn priority_paths(snap: &Snapshot, priority: &[String]) -> Vec<String> {
    let mut paths = Vec::new();
    for p in priority {
        paths.push(p.clone());
        let actual = crate::winfs::resolved(p).unwrap_or_else(|_| p.clone());
        for (root, base) in snap.roots.iter().zip(&snap.actual_roots) {
            if same_path(base, &actual) || is_inside(base, &actual) {
                paths.push(root.clone());
            } else if is_inside(&actual, base) {
                let tail = std::path::Path::new(&actual).components()
                    .skip(std::path::Path::new(base).components().count()).collect::<std::path::PathBuf>();
                if let Some(s) = tail.to_str() { paths.push(join(root, s)); }
            }
        }
    }
    paths
}

pub fn build(snap: &Snapshot, prefs: &Prefs) -> View {
    let resolved = Prefs { priority: priority_paths(snap, &prefs.priority), level: prefs.level };
    let prefs = &resolved;
    let mut b = Builder {
        mixed_format: HashSet::new(),
        snap,
        prefs,
        volumes: snap.roots.iter().map(|r| volume_of(r)).collect(),
        paths: Vec::new(),
        path_index: HashMap::new(),
    };
    let mut groups = Vec::new();

    let mut by_content: Vec<Vec<u32>> = vec![Vec::new(); snap.contents.len()];
    for (i, file) in snap.files.iter().enumerate() {
        if !file.gone {
            by_content[file.content as usize].push(i as u32);
        }
    }
    for (content, files) in snap.contents.iter().zip(&by_content) {
        // 删除副本后文件类型的组合会变，须按仍然存在的文件重新判断。
        if files.len() > 1 {
            let ext = |&key: &u32| crate::places::extension(&snap.files[key as usize].name);
            let first = ext(&files[0]);
            if files.iter().skip(1).any(|key| ext(key) != first) {
                b.mixed_format.insert(snap.files[files[0] as usize].content);
            }
        }
        // 同一份数据的几个名字只列一个
        let mut seen = HashSet::new();
        let mut real: Vec<u32> = files.iter().copied().filter(|&f| seen.insert(snap.files[f as usize].phys)).collect();
        let root = |f: u32| snap.dirs[snap.files[f as usize].dir as usize].root;
        if real.len() < 2 || !spans(snap, files.iter().copied().map(root)) {
            continue;
        }
        // 同一文件跨侧有硬链接时，避免所有代表路径都来自一侧。
        if !spans(snap, real.iter().copied().map(root)) {
            if let Some(&other) = files.iter().find(|&&k| root(k) != root(real[0])) {
                if let Some(slot) = real.iter_mut().find(|k| snap.files[**k as usize].phys == snap.files[other as usize].phys) {
                    *slot = other;
                }
            }
        }
        let mut items = Vec::new();
        let mut times = Vec::new();
        let mut roots = Vec::new();
        for &f in &real {
            let file = &snap.files[f as usize];
            items.push(b.item(f));
            times.push((file.mtime, file.ctime));
            roots.push(snap.dirs[file.dir as usize].root);
        }
        b.mark_maybe_same(&mut items, &roots);
        let why = b.suggest(&mut items, &times);
        // 有硬链接的删了也不腾空间，不计入
        let single = items.iter().filter(|i| i.flags & FLAG_HARD_LINK == 0
            && (snap.mode == Mode::Find || i.side == 1)).count();
        let extra = single.min(items.len() - 1);
        groups.push(Group { related: vec![], size: content.size, items, saving: content.size * extra as u64, why, direct: HashSet::new() });
    }
    // 要留的那份排在最前面，其余按位置排
    for group in &mut groups {
        group.items.sort_by_cached_key(|i| (!i.keep, i.side, join(&b.paths[i.dir as usize], &i.name).to_lowercase()));
    }
    groups.sort_by(|a, b| b.saving.cmp(&a.saving));
    // 删除后重建视图也只使用本次实际参与相似检查的路径，不能借普通件带入保护区副本。
    for files in &mut by_content {
        files.retain(|&id| snap.files[id as usize].compared);
    }
    // 每一类各用自己的副本名，防止视频筛选把同字节的音乐别名替换掉。
    let mut song_files = vec![Vec::new(); by_content.len()];
    for (id, c) in snap.contents.iter().enumerate() {
        if c.song.is_some() {
            song_files[id].extend(by_content[id].iter().copied().filter(|&key|
                crate::look::kind_of(&snap.files[key as usize].name) == Some(Kind::Song)));
        }
    }
    let songs = song_groups(&mut b, &song_files);
    drop(song_files);
    // 同字节的备份名只进相同文件列表，不能代替能实际查看的文档或安装包。
    for (files, c) in by_content.iter_mut().zip(&snap.contents) {
        let kind = if let Some(media) = &c.media {
            if media.seconds > 0.0 { Kind::Video } else { Kind::Image }
        } else if c.chars.is_some() { Kind::Document }
        else if c.setup.is_some() { Kind::Setup }
        else { continue };
        files.retain(|&id| crate::look::kind_of(&snap.files[id as usize].name) == Some(kind));
    }
    let images = similar_groups(&mut b, &by_content, Kind::Image, false);
    let videos = similar_groups(&mut b, &by_content, Kind::Video, false);
    let clips = clip_groups(&mut b, &by_content);
    let docs = similar_groups(&mut b, &by_content, Kind::Document, false);
    let mut ai = similar_groups(&mut b, &by_content, Kind::Image, true);
    ai.extend(similar_groups(&mut b, &by_content, Kind::Video, true));
    ai.sort_by(|a, b| b.saving.cmp(&a.saving).then(a.items[0].key.cmp(&b.items[0].key)));
    let setups = setup_groups(&mut b, &by_content);
    View { dirs: b.paths, groups, images, videos, clips, ai, docs, songs, setups }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c<'a>(index: usize, path: &'a str, mtime: u64, ctime: u64) -> Contender<'a> {
        Contender { index, path, name: path.rsplit('\\').next().unwrap(), mtime, ctime }
    }
    const DAY: u64 = 864_000_000_000;

    #[test]
    fn copied_names_are_recognized() {
        for name in ["旅行 (1).mp4", "旅行(2).mp4", "旅行 - 副本.mp4", "旅行 - 副本 (3).mp4", "Copy of a.txt", "a - Copy.txt", "旅行（1）.mp4"] {
            assert!(looks_copied(name), "{name}");
        }
        for name in ["旅行.mp4", "合同(2024).docx", "copyright.txt", "IMG_2031.HEIC", "说明(终稿).txt", ".gitignore"] {
            assert!(!looks_copied(name), "{name}");
        }
    }

    #[test]
    fn keeper_follows_the_agreed_order() {
        let list = [c(0, r"D:\下载\a.mp4", DAY, 0), c(1, r"D:\视频\a.mp4", 9 * DAY, 0)];
        assert_eq!(choose_keeper(&list, &[]), Some((0, Why::Oldest)));
        assert_eq!(choose_keeper(&list, &[r"D:\视频".into()]), Some((1, Why::Priority)));
        let order = [r"D:\没有".into(), r"D:\下载".into(), r"D:\视频".into()];
        assert_eq!(choose_keeper(&list, &order), Some((0, Why::Priority)));
    }

    #[test]
    fn equal_dates_fall_back_to_name_then_creation_then_path() {
        let t = 5 * DAY;
        let list = [c(0, r"D:\a (1).jpg", t, 1), c(1, r"D:\a.jpg", t + 10_000_000, 9 * DAY)];
        assert_eq!(choose_keeper(&list, &[]), Some((1, Why::PlainName)), "差一秒算同一时间");
        let list = [c(0, r"D:\x\a.jpg", t, 9 * DAY), c(1, r"D:\y\a.jpg", t, DAY)];
        assert_eq!(choose_keeper(&list, &[]), Some((1, Why::CreatedFirst)));
        let list = [c(0, r"D:\很深\的\位置\a.jpg", t, t), c(1, r"D:\浅\a.jpg", t, t)];
        assert_eq!(choose_keeper(&list, &[]), Some((1, Why::ShortestPath)));
        assert_eq!(choose_keeper(&[], &[]), None);
    }
}
