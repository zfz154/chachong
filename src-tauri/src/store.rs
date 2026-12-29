//! 存盘：设置、上次的结果、勾选状态。都先写到旁边再换名，断电也不会留下半个文件。

use std::fs;
use std::io::{self, BufReader, BufWriter, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{de::DeserializeOwned, Deserialize, Serialize};

use crate::model::{Mode, Snapshot, SNAPSHOT_VERSION};
use crate::view::Level;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub mode: Mode,
    pub roots: Vec<String>,
    /// 对比的两个文件夹：前一个保留，后一个是要清理的
    pub compare: [String; 2],
    pub priority: Vec<String>,
    pub exclude: Vec<String>,
    /// 扫描时要不要找相似的图片、视频
    pub images: bool,
    pub videos: bool,
    /// 看视频时要不要顺便找片段
    pub clips: bool,
    /// 要不要用 AI 找裁过、翻转、调过色的图片和视频
    pub ai: bool,
    /// 扫描时要不要比文档里的文字
    pub docs: bool,
    /// 要不要听音乐，找同一首歌的不同版本
    pub songs: bool,
    /// 要不要找同一个软件的新旧安装包
    pub setups: bool,
    pub level: Level,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            mode: Mode::Find,
            roots: vec![],
            compare: Default::default(),
            priority: vec![],
            exclude: vec![],
            images: true,
            videos: true,
            clips: true,
            ai: true,
            docs: true,
            songs: true,
            setups: true,
            level: Level::Normal,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Ticks {
    /// 属于哪次扫描（完成时间），对不上就作废
    pub finished: i64,
    /// 几个列表的勾选互不影响。相似的几份空着，表示还没存过，用默认的
    pub keys: Vec<u32>,
    #[serde(default)]
    pub images: Option<Vec<u32>>,
    #[serde(default)]
    pub videos: Option<Vec<u32>>,
    #[serde(default)]
    pub clips: Option<Vec<u32>>,
    #[serde(default)]
    pub ai: Option<Vec<u32>>,
    #[serde(default)]
    pub docs: Option<Vec<u32>>,
    #[serde(default)]
    pub songs: Option<Vec<u32>>,
    #[serde(default)]
    pub setups: Option<Vec<u32>>,
    /// 手工取消勾选的编号。切换相似度时，暂时不显示的也要记住。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kept: Option<std::collections::HashMap<String, Vec<u32>>>,
    /// 手动勾选与自动建议分别保存，优先目录改变时只恢复明确的选择。
    /// 旧记录缺少映射时由界面按原勾选恢复，不能当作明确的空映射。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checked: Option<std::collections::HashMap<String, Vec<u32>>>,
}

pub struct Store {
    pub dir: PathBuf,
}

impl Store {
    pub fn new(dir: PathBuf) -> Result<Store, String> {
        fs::create_dir_all(&dir).map_err(|e| format!("建不了数据文件夹 {}：{e}", dir.display()))?;
        Ok(Store { dir })
    }

    fn save<T: Serialize>(&self, name: &str, value: &T) -> Result<(), String> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = self.dir.join(name);
        let write = || -> std::io::Result<()> {
            // 旧的临时名可能是其他文件的硬链接。仅写入这一次独占新建的文件。
            let (temporary, file) = loop {
                let id = NEXT.fetch_add(1, Ordering::Relaxed);
                let tmp = self.dir.join(format!("{name}.{}-{id}.tmp", std::process::id()));
                match fs::OpenOptions::new().write(true).create_new(true).share_mode(0).open(&tmp) {
                    Ok(f) => break (tmp, f),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(e) => return Err(e),
                }
            };
            let saved = (|| {
                let mut out = BufWriter::new(file);
                serde_json::to_writer(&mut out, value)?;
                out.flush()?;
                out.get_ref().sync_all()?;
                drop(out);
                fs::rename(&temporary, &path)
            })();
            if saved.is_err() { let _ = fs::remove_file(temporary); }
            saved
        };
        write().map_err(|e| format!("保存 {} 失败：{e}", path.display()))
    }

    /// 只有不存在才表示还没存过。占用、权限错误和损坏都保留原件，供用户重试。
    fn load<T: DeserializeOwned>(&self, name: &str) -> io::Result<Option<T>> {
        let file = match fs::File::open(self.dir.join(name)) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        Ok(Some(serde_json::from_reader(BufReader::new(file))?))
    }

    pub fn settings(&self) -> Result<Settings, String> {
        let name = "settings.json";
        Ok(self.load(name).map_err(|e| format!("读取设置失败（{}）：{e}", self.dir.join(name).display()))?.unwrap_or_default())
    }

    pub fn save_settings(&self, settings: &Settings) -> Result<(), String> {
        self.save("settings.json", settings)
    }

    /// 查重和对比的结果各存各的，来回切换不会互相冲掉
    pub fn snapshot(&self, mode: Mode) -> Option<Snapshot> {
        let name = file_name("result", mode);
        match self.load::<Snapshot>(&name) {
            Ok(s) => s.filter(|s| s.version == SNAPSHOT_VERSION && s.mode == mode),
            Err(e) => {
                // 损坏的旧结果仍可重新扫描。临时读不到时不要移动原件。
                if matches!(e.kind(), io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof) {
                    let _ = self.archive_bad(&name);
                }
                None
            }
        }
    }

    pub fn save_snapshot(&self, snapshot: &Snapshot) -> Result<(), String> {
        self.save(&file_name("result", snapshot.mode), snapshot)
    }

    pub fn ticks(&self, mode: Mode, finished: i64) -> Result<Option<Ticks>, String> {
        let name = file_name("ticks", mode);
        let saved = self.load::<Ticks>(&name).map_err(|e| format!("读取勾选失败（{}）：{e}", self.dir.join(name).display()))?;
        Ok(saved.filter(|t| t.finished == finished))
    }

    pub fn save_ticks(&self, mode: Mode, ticks: &Ticks) -> Result<(), String> {
        self.save(&file_name("ticks", mode), ticks)
    }

    /// 重新扫描成功后才移开损坏的勾选。读取重试、切换模式、取消扫描都不改原件。
    pub fn preserve_bad_ticks(&self, mode: Mode) -> Result<(), String> {
        let name = file_name("ticks", mode);
        let path = self.dir.join(&name);
        let file = match fs::File::open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(format!("读取勾选失败（{}）：{e}", path.display())),
        };
        match serde_json::from_reader::<_, Ticks>(BufReader::new(file)) {
            Ok(_) => return Ok(()),
            Err(e) if e.is_io() => return Err(format!("读取勾选失败（{}）：{e}", path.display())),
            Err(_) => {}
        }
        self.archive_bad(&name).map_err(|e| format!("无法保留损坏的勾选文件（{}）：{e}", path.display()))
    }

    // MoveFileW 不覆盖目标。即便另一个窗口刚保存了同名备份，也只能换下一个编号。
    fn archive_bad(&self, name: &str) -> io::Result<()> {
        use windows::{core::HSTRING, Win32::Storage::FileSystem::MoveFileW};
        let path = |name: &str| HSTRING::from(crate::winfs::verbatim(&self.dir.join(name).to_string_lossy()).as_os_str());
        let source = path(name);
        let mut n = 0u64;
        loop {
            let dest = path(&format!("{name}.{n}.bad"));
            match unsafe { MoveFileW(&source, &dest) } {
                Ok(()) => return Ok(()),
                Err(e) => {
                    let err = io::Error::from_raw_os_error((e.code().0 & 0xffff) as i32);
                    if err.kind() != io::ErrorKind::AlreadyExists { return Err(err); }
                    n += 1;
                }
            }
        }
    }

    pub fn cache_path(&self) -> PathBuf {
        self.dir.join("cache.db")
    }

    pub fn log_path(&self) -> PathBuf {
        self.dir.join("删除记录.csv")
    }

    /// Excel 占用主表时会写入带日期的分表。重启后也打开最近写入的那份。
    pub fn latest_log(&self) -> PathBuf {
        let last = fs::read_dir(&self.dir).into_iter().flatten().flatten().filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let stamp = name.strip_prefix("删除记录.")?.strip_suffix("csv")?;
            if !stamp.is_empty() && !stamp.strip_suffix('.').is_some_and(|n|
                !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit() || b == b'-')) { return None; }
            let meta = entry.metadata().ok()?;
            if !meta.is_file() || meta.len() == 0 { return None; }
            Some((meta.modified().ok()?, entry.path()))
        }).max();
        last.map_or_else(|| self.log_path(), |(_, path)| path)
    }
}

fn file_name(what: &str, mode: Mode) -> String {
    let mode = if mode == Mode::Find { "find" } else { "compare" };
    format!("{what}-{mode}.json")
}

/// 数据放在哪：平时是系统给每个软件的数据文件夹，测试时可以用环境变量换地方
pub fn data_dir(default: PathBuf) -> PathBuf {
    std::env::var_os("CHACHONG_DATA_DIR").map_or(default, |d| Path::new(&d).to_path_buf())
}
