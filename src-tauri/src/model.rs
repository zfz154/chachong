//! 扫描结果的数据结构。整份快照会存盘，关掉软件后还能接着处理。

use serde::{Deserialize, Serialize};

use crate::winfs::{join, Reason};

/// 没有上级文件夹（扫描的起点）
pub const NO_PARENT: u32 = u32::MAX;
/// 快照格式版本，结构有不兼容的改动时加一
pub const SNAPSHOT_VERSION: u32 = 9;

pub type Hash = [u8; 32];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// 在所有文件夹里找重复
    #[default]
    Find,
    /// 只找两个文件夹里都有的
    Compare,
}

/// 这里的文件属于某个程序或项目，删掉可能让它坏掉，所以不自动勾选
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Protect {
    Program,
    /// 同时有 EXE 和配置文件，保护默认勾选，但仍允许识别安装包版本。
    Portable,
    Project,
    AppData,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DirRec {
    pub parent: u32,
    /// 起点存完整路径，其余只存自己的名字
    pub name: String,
    pub root: u16,
    pub protect: Option<Protect>,
    /// 所在目录及其上级、联接入口和真实位置的隐藏与系统属性。
    #[serde(default)]
    pub attributes: u32,
    /// 下载、桌面这类公共位置里散放着程序文件：只保护程序文件本身
    pub loose_program: bool,
}

/// NTFS 扩展属性独立于具名流。只保存摘要，不保存属性原文。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, Default)]
pub enum EaState {
    Empty,
    Present(Hash),
    #[default]
    Unknown,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FileRec {
    pub dir: u32,
    pub name: String,
    pub mtime: u64,
    pub ctime: u64,
    /// 只读、隐藏、系统属性，执行前须和用户看到的一致。
    #[serde(default)]
    pub attributes: u32,
    pub content: u32,
    /// 路径本身参与过相似检查。相同内容的其他名字不能代替它取得资格。
    #[serde(default)]
    pub compared: bool,
    /// 硬链接的个数，1 表示普通文件
    pub links: u32,
    /// 编号相同就是同一份数据的不同名字
    pub phys: u32,
    /// 扫描时读取的卷号及文件编号，防止同路径换成同字节的新文件。
    #[serde(default)]
    pub identity: Option<crate::winfs::Identity>,
    /// 有附加数据流或无法确认时不自动勾选，删除时重新逐流核验。
    #[serde(default)]
    pub streams: Option<Vec<String>>,
    #[serde(default)]
    pub ea: EaState,
    #[serde(default)]
    pub gone: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Content {
    pub size: u64,
    #[serde(with = "hex_hash")]
    pub hash: Hash,
    /// 旧版中的抽样摘要不能作为删除依据
    #[serde(default)]
    pub sampled: bool,
    #[serde(default)]
    pub media: Option<Media>,
    /// 文档的字数
    #[serde(default)]
    pub chars: Option<u32>,
    #[serde(default)]
    pub song: Option<Song>,
    #[serde(default)]
    pub setup: Option<Setup>,
}

/// 图片或视频的画面信息
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Media {
    pub width: u32,
    pub height: u32,
    /// 图片为 0
    pub seconds: f32,
    pub kbps: f32,
    pub fps: f32,
    pub codec: String,
    #[serde(default)]
    pub frames: u32,
    #[serde(default)]
    pub unverified_frames: bool,
    #[serde(default)]
    pub resolution: Option<Hash>,
    /// 浮点原图转为显示像素前的数值摘要。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub float_pixels: Option<Hash>,
    /// 独立的静态封面也占一页。动画每帧停留时间以毫秒计。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub frame_ms: Vec<u32>,
    #[serde(default)]
    pub cover: bool,
    #[serde(default)]
    pub loops: Option<u32>,
    #[serde(default)]
    pub color_profile: Option<Hash>,
    /// 只存说明、EXIF 等元数据的摘要。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotation: Option<Hash>,
    #[serde(default)]
    pub motion: bool,
    #[serde(default)]
    pub chapters: bool,
    #[serde(default)]
    pub flat_graphic: bool,
    /// 单帧图非全不透明时，完整透明度通道的摘要
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alpha: Option<Hash>,
    #[serde(default)]
    pub video_tracks: u32,
    #[serde(default)]
    pub video_alpha: bool,
    #[serde(default)]
    pub attachments: bool,
    #[serde(default)]
    pub audio: Vec<String>,
    #[serde(default)]
    pub subtitles: Vec<String>,
    #[serde(default)]
    pub track_hashes: Vec<String>,
    #[serde(default)]
    pub playback: Option<Hash>,
    #[serde(default)]
    pub audio_seconds: Option<f32>,
    #[serde(default)]
    pub tail_signal: Option<bool>,
}

/// 两份内容有多像，0 到 100
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct Pair {
    pub a: u32,
    pub b: u32,
    pub score: f32,
    /// 只有文档才有：a、b 各有多少字是对方没有的
    #[serde(default)]
    pub missing: Option<(u32, u32)>,
    /// 八个采样时刻中有差异或无法比对的，最低位为第一个
    #[serde(default)]
    pub differing_frames: u8,
}

/// 短视频里的一截，在长视频的什么位置，单位都是秒
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Part {
    /// 在短的里从哪开始
    pub from: f32,
    /// 在长的里从哪开始
    pub at: f32,
    pub seconds: f32,
}

/// 视频 a 的内容在更长的视频 b 里
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Clip {
    pub a: u32,
    pub b: u32,
    /// 对应时刻的画面有多像
    pub score: f32,
    pub parts: Vec<Part>,
}

/// 一首歌的声音信息
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Song {
    pub seconds: f32,
    pub kbps: f32,
    pub codec: String,
    pub lossless: bool,
    #[serde(default)]
    pub tracks: u32,
    /// 实际分析的音轨，从 0 起。
    #[serde(default)]
    pub track: u32,
    #[serde(default)]
    pub default_track: Option<u32>,
    /// 实际分析轨的左右差分信号。单声道和左右声道相同的文件不含此项。
    #[serde(default)]
    pub side_signal: Option<Hash>,
    /// 超过双声道或布局未知时，另核对未混音的整轨解码数据。
    #[serde(default)]
    pub multichannel: bool,
    #[serde(default)]
    pub channel_hash: Option<Hash>,
}

/// 短的那首 a 和长的那首 b 有很多一样的
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct Twin {
    pub a: u32,
    pub b: u32,
    /// 对上的地方有多像。低于 `songs::SAME` 的是同一首曲子、不同的录音
    pub score: f32,
    /// 声音少的那首，有百分之几在另一首里
    pub share: f32,
    /// a、b 各有几秒是对方没有的
    pub gone: (f32, f32),
    /// 只在校正两份的播放速度后才对得上。
    #[serde(default)]
    pub speed_adjusted: bool,
}

/// 从安装包里和文件名上认出来的
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Setup {
    /// PE 的启动程序架构，只用于提醒，未必等于安装目标。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<u16>,
    /// 文件里写的软件名，给人看的
    pub name: String,
    pub version: String,
    /// Android 清单中的整数版本号，独立于用户可见的 versionName。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_code: Option<u64>,
    /// 公司加软件名、文件名去掉版本号，用来认是不是同一个软件
    pub product: Option<String>,
    pub stem: Option<String>,
    /// 64 位、便携版之类，不同的不能互相替代
    pub variant: String,
    /// 是安装包，不是单独的程序
    pub installs: bool,
    /// 版本号：软件名里带的、文件里写的、文件名里带点的、文件名里所有的数字
    pub titled: Vec<u64>,
    pub inside: Vec<u64>,
    pub dotted: Vec<u64>,
    pub digits: Vec<u64>,
}

/// AI 认为像、位置也对得上的两份内容
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct Alike {
    pub a: u32,
    pub b: u32,
    pub score: f32,
    /// 真：a 整张在 b 里；假：反过来
    pub first_inside: bool,
    pub place: crate::fit::Place,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Skip {
    pub path: String,
    pub reason: Reason,
    pub dir: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Stats {
    pub files: u64,
    /// 本轮扫描后已经处理或已确认缺失的文件。
    #[serde(default)]
    pub removed: u64,
    pub folders: u64,
    pub bytes: u64,
    pub seconds: f64,
    /// 沿用上次结果、不用重新读的文件数
    pub reused: u64,
    pub read_bytes: u64,
    /// 没进去看的快捷链接（符号链接、目录联接）
    pub links: u64,
    /// 按设置跳过的文件夹
    pub excluded: u64,
    /// 对比时：两边各有多少文件，其中多少在另一边有相同的
    pub sides: [SideStats; 2],
    /// 没能检查的总数（清单只存前面一部分）
    pub skipped: u64,
    /// 比过画面的图片和视频各有多少；没开就是空的
    #[serde(default)]
    pub images: Option<u64>,
    #[serde(default)]
    pub videos: Option<u64>,
    /// 比过文字的文档
    #[serde(default)]
    pub docs: Option<u64>,
    #[serde(default)]
    pub excluded_docs: u64,
    /// 找片段时听过声音的视频，和其中没有声音、没法找的
    #[serde(default)]
    pub clips: Option<u64>,
    #[serde(default)]
    pub silent: u64,
    /// AI 看过的图片和视频；没开就是空的
    #[serde(default)]
    pub ai: Option<u64>,
    /// 听过的音乐，和认过的安装包
    #[serde(default)]
    pub songs: Option<u64>,
    #[serde(default)]
    pub setups: Option<u64>,
    /// 想用 AI，但是模型或运行组件用不了
    #[serde(default)]
    pub no_ai: bool,
    /// 想比视频或听音乐，但是没有 ffmpeg
    #[serde(default)]
    pub no_video_tool: bool,
    #[serde(default)]
    pub limited: bool,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct SideStats {
    pub files: u64,
    pub matched: u64,
    #[serde(default)]
    pub streams: u64,
    #[serde(default)]
    pub unchecked: u64,
    #[serde(default)]
    pub unknown_dirs: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Snapshot {
    pub version: u32,
    pub mode: Mode,
    pub roots: Vec<String>,
    #[serde(default)]
    pub input_roots: Vec<String>,
    #[serde(default)]
    pub exclude: Vec<String>,
    #[serde(default)]
    pub actual_roots: Vec<String>,
    /// 无 DOS 卷名的挂载按本次设备名绑定，换盘后不能沿用旧结果。
    #[serde(default)]
    pub mount_devices: Vec<Option<String>>,
    pub dirs: Vec<DirRec>,
    pub files: Vec<FileRec>,
    pub contents: Vec<Content>,
    /// 看着像的内容，两两一条
    #[serde(default)]
    pub pairs: Vec<Pair>,
    /// 规整后字词和断句完全一致的文档。每组第一份代表整组参与文字比对。
    #[serde(default)]
    pub normalized: Vec<Vec<u32>>,
    #[serde(default)]
    pub pixel_groups: Vec<Vec<u32>>,
    /// 哪些视频是从更长的里剪出来的
    #[serde(default)]
    pub clips: Vec<Clip>,
    /// AI 认为像的
    #[serde(default)]
    pub ai: Vec<Alike>,
    /// 同一首歌的不同版本
    #[serde(default)]
    pub songs: Vec<Twin>,
    /// 同一个软件的不同安装包，两两一条
    #[serde(default)]
    pub setups: Vec<(u32, u32)>,
    pub skips: Vec<Skip>,
    pub stats: Stats,
    /// 未进入重复组的文件中，原本就无法核实的数量。删除后重算其余文件的状态。
    #[serde(default)]
    pub base_unchecked: [u64; 2],
    #[serde(default)]
    pub unread_sizes: [std::collections::HashSet<u64>; 2],
    #[serde(default)]
    pub incomplete_listing: [bool; 2],
    /// 完成时间，1970 年以来的毫秒数
    pub finished: i64,
}

impl Snapshot {
    pub fn dir_path(&self, id: u32) -> String {
        dir_path(&self.dirs, id)
    }

    pub fn file_path(&self, id: u32) -> String {
        let file = &self.files[id as usize];
        join(&self.dir_path(file.dir), &file.name)
    }

    pub fn file_size(&self, file: &FileRec) -> u64 {
        self.contents[file.content as usize].size
    }
}

pub fn dir_path(dirs: &[DirRec], id: u32) -> String {
    let mut chain = vec![id];
    let mut at = &dirs[id as usize];
    while at.parent != NO_PARENT {
        chain.push(at.parent);
        at = &dirs[at.parent as usize];
    }
    let mut path = String::new();
    for &id in chain.iter().rev() {
        path = if path.is_empty() { dirs[id as usize].name.clone() } else { join(&path, &dirs[id as usize].name) };
    }
    path
}

pub fn hex(hash: &Hash) -> String {
    hash.iter().map(|b| format!("{b:02x}")).collect()
}

mod hex_hash {
    use serde::{de::Error, Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(hash: &super::Hash, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&super::hex(hash))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<super::Hash, D::Error> {
        let text = String::deserialize(d)?;
        let mut hash = [0u8; 32];
        if text.len() != 64 || !text.is_ascii() {
            return Err(D::Error::custom("内容编号长度不对"));
        }
        for (i, byte) in hash.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).map_err(D::Error::custom)?;
        }
        Ok(hash)
    }
}
