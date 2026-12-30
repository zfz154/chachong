//! Windows 文件系统的底层封装：原样路径、文件的物理身份、盘的类型、按句柄删除、回收站。

use std::collections::HashMap;
use std::ffi::c_void;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::mem::size_of;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use serde::{Deserialize, Serialize};
use windows::core::{implement, Ref, HRESULT, HSTRING, PCWSTR};
use windows::Win32::Foundation::{E_ABORT, FILETIME, HANDLE};
use windows::Win32::Storage::FileSystem::{
    FindClose, FindFirstStreamW, FindNextStreamW, FindStreamInfoStandard, WIN32_FIND_STREAM_DATA,
    GetFinalPathNameByHandleW, GETFINALPATHNAMEBYHANDLE_FLAGS, VOLUME_NAME_DOS, VOLUME_NAME_NT,
    GetLogicalDrives, GetVolumeInformationByHandleW, QueryDosDeviceW,
    FileBasicInfo, FILE_BASIC_INFO, FileDispositionInfo, FileDispositionInfoEx, FileIdInfo, GetDriveTypeW, GetFileInformationByHandle,
    GetFileInformationByHandleEx, GetVolumeNameForVolumeMountPointW, GetVolumePathNameW,
    SetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_DISPOSITION_FLAG_DELETE,
    FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE, FILE_DISPOSITION_INFO, FILE_DISPOSITION_INFO_EX,
    FILE_DISPOSITION_INFO_EX_FLAGS, FILE_ID_INFO,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL, COINIT_APARTMENTTHREADED,
    COINIT_DISABLE_OLE1DDE,
};
use windows::Win32::System::Ioctl::{
    PropertyStandardQuery, StorageDeviceSeekPenaltyProperty, DEVICE_SEEK_PENALTY_DESCRIPTOR,
    IOCTL_STORAGE_QUERY_PROPERTY, STORAGE_PROPERTY_QUERY, FSCTL_READ_FILE_USN_DATA, USN_RECORD_V2, USN_RECORD_V3,
};
use windows::Win32::System::Registry::{RegGetValueW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD};
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::UI::Shell::{
    FileOperation, IFileOperation, IFileOperationProgressSink, IFileOperationProgressSink_Impl, IShellItem,
    SHCreateItemFromParsingName, SIGDN_FILESYSPATH, FOFX_EARLYFAILURE, FOFX_RECYCLEONDELETE, FOF_ALLOWUNDO, FOF_NO_UI,
    TSF_DELETE_RECYCLE_IF_POSSIBLE,
};

pub const SHARE_READ: u32 = 0x1;
pub const SHARE_WRITE: u32 = 0x2;
pub const SHARE_DELETE: u32 = 0x4;
const GENERIC_READ: u32 = 0x8000_0000;
const DELETE_ACCESS: u32 = 0x0001_0000;
const FLAG_SEQUENTIAL: u32 = 0x0800_0000;
const FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;

// ---------- 路径 ----------

/// 加上 `\\?\` 前缀，让 Windows 按原样访问：路径可以超过 260 个字符，
/// 结尾带点或空格的名字也不会被悄悄改成旁边的另一个文件。
pub fn verbatim(path: &str) -> PathBuf {
    if path.starts_with(r"\\?\") {
        PathBuf::from(path)
    } else if let Some(rest) = path.strip_prefix(r"\\") {
        PathBuf::from(format!(r"\\?\UNC\{rest}"))
    } else {
        PathBuf::from(format!(r"\\?\{path}"))
    }
}

/// 去掉 `\\?\` 前缀，用于显示和交给资源管理器
pub fn plain(path: &str) -> String {
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else {
        path.strip_prefix(r"\\?\").unwrap_or(path).to_string()
    }
}

pub fn join(dir: &str, name: &str) -> String {
    if dir.ends_with('\\') {
        format!("{dir}{name}")
    } else {
        format!("{dir}\\{name}")
    }
}

/// 盘符根目录（`D:\`）或共享根目录（`\\主机\共享`）
pub fn is_drive_root(path: &str) -> bool {
    if let Some(rest) = path.strip_prefix(r"\\") {
        return rest.trim_end_matches('\\').split('\\').count() <= 2;
    }
    path.trim_end_matches('\\').len() <= 2
}

/// 把用户给的路径整理成统一写法：绝对路径、反斜杠、结尾不带反斜杠（盘符根目录除外）
pub fn normalize(input: &str) -> Result<String, String> {
    let input = input.trim_start();
    let input = input.strip_prefix('"').and_then(|s| s.trim_end().strip_suffix('"')).unwrap_or(input);
    if input.is_empty() {
        return Err("路径是空的".into());
    }
    let raw = plain(input).replace('/', "\\");
    // GetFullPathName 会把选中的“B.”和“B ”改写成旁边的“B”。
    // 对特殊名字只接受明确的完整路径，随后一律按原样打开。
    let special = raw.split('\\').any(|s| !matches!(s, "." | "..") && s.ends_with(['.', ' ']));
    let mut text = if special {
        if !std::path::Path::new(&raw).is_absolute() || raw.split('\\').any(|s| matches!(s, "." | "..")) {
            return Err("结尾有点或空格的文件夹请使用完整路径".into());
        }
        raw
    } else {
        let full = std::path::absolute(&raw).map_err(|e| format!("路径无效：{e}"))?;
        full.to_str().ok_or("路径里有无法识别的字符")?.to_string()
    };
    while text.ends_with('\\') && !is_drive_root(&text) {
        text.pop();
    }
    if text.len() == 2 && text.ends_with(':') {
        text.push('\\');
    }
    Ok(text)
}

/// 资源管理器（回收站）会按旧规则改写某些名字；改写后就不是同一个文件了，这类路径不能交给它
fn shell_keeps_name(path: &str) -> bool {
    path.encode_utf16().count() < 260
        && !path.split('\\').any(|part| part.ends_with('.') || part.ends_with(' '))
        && std::path::absolute(path).is_ok_and(|p| p.as_os_str() == path)
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn from_wide(buffer: &[u16]) -> String {
    let end = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..end])
}

fn win_err(e: windows::core::Error) -> io::Error {
    let code = e.code().0 as u32;
    if code & 0xFFFF_0000 == 0x8007_0000 {
        io::Error::from_raw_os_error((code & 0xFFFF) as i32)
    } else {
        io::Error::other(format!("0x{code:08X}"))
    }
}

// ---------- 出错原因 ----------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    InUse,
    Denied,
    Missing,
    OnlineOnly,
    Network,
    Antivirus,
    Changed,
    BadName,
    ReadError,
    NoPicture,
    NoFrames,
    NoSound,
    NoText,
    OldWord,
    TooLong,
}

impl Reason {
    pub fn of(e: &io::Error) -> Reason {
        match e.raw_os_error() {
            Some(32 | 33) => Reason::InUse,
            Some(5 | 65 | 1307 | 1314) => Reason::Denied,
            Some(2 | 3) => Reason::Missing,
            Some(361..=404) => Reason::OnlineOnly,
            Some(51..=59 | 64 | 67 | 121 | 1219 | 1222 | 1231 | 1232 | 1236 | 2250) => Reason::Network,
            Some(225 | 226) => Reason::Antivirus,
            _ => Reason::ReadError,
        }
    }

    pub fn text(self) -> &'static str {
        match self {
            Reason::InUse => "正在被其他程序使用",
            Reason::Denied => "没有权限",
            Reason::Missing => "文件已经不在了",
            Reason::OnlineOnly => "只在云端，还没下载到本地",
            Reason::Network => "网络连接断了",
            Reason::Antivirus => "被杀毒软件拦下了",
            Reason::Changed => "内容在读取时有变化",
            Reason::BadName => "名字里有无法识别的字符",
            Reason::ReadError => "读取出错",
            Reason::NoPicture => "图片打不开，没法比画面",
            Reason::NoFrames => "视频打不开，没法比画面",
            Reason::NoSound => "声音打不开（文件损坏，或者加了密），没法比",
            Reason::NoText => "读不出文字（扫描件、加了密码或文件损坏），没法比文字",
            Reason::OldWord => "旧版 Word 格式（.doc），没法比文字",
            Reason::TooLong => "文件太大，没有比文字",
        }
    }
}

// ---------- 打开文件 ----------

/// 扫描时用：允许别的程序同时读写和删除，不妨碍正常使用
pub fn open_for_scan(path: &str) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .share_mode(SHARE_READ | SHARE_WRITE | SHARE_DELETE)
        .custom_flags(FLAG_SEQUENTIAL)
        .open(verbatim(path))
}

/// 核对要保留的那份：打开期间，谁都不能改写或删除它
pub fn open_guard(path: &str) -> io::Result<File> {
    OpenOptions::new().read(true).share_mode(SHARE_READ).custom_flags(FLAG_SEQUENTIAL).open(verbatim(path))
}

/// 打开要永久删除的那份：带删除权限，期间别人不能改写它
pub fn open_to_delete(path: &str) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(GENERIC_READ | DELETE_ACCESS)
        .share_mode(SHARE_READ)
        .custom_flags(FLAG_SEQUENTIAL)
        .open(verbatim(path))
}

/// 打开要移到回收站的那份：别人不能改写，但允许把它移走
pub fn open_to_recycle(path: &str) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .share_mode(SHARE_READ | SHARE_DELETE)
        .custom_flags(FLAG_SEQUENTIAL)
        .open(verbatim(path))
}

/// 路径本身是不是快捷链接（符号链接、目录联接）
pub fn is_link(path: &str) -> io::Result<bool> {
    Ok(fs::symlink_metadata(verbatim(path))?.file_type().is_symlink())
}

/// 文件在磁盘上的身份。同一个身份就是同一份数据，只是名字或路径不同
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Identity {
    pub volume: u64,
    pub id: u128,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HandleInfo {
    /// 有些网络盘不提供身份，这时是 None
    pub identity: Option<Identity>,
    pub links: u32,
    pub size: u64,
    pub mtime: u64,
}

fn ticks(t: FILETIME) -> u64 {
    (t.dwHighDateTime as u64) << 32 | t.dwLowDateTime as u64
}

pub fn handle_info(file: &File) -> io::Result<HandleInfo> {
    let handle = HANDLE(file.as_raw_handle());
    let mut basic = BY_HANDLE_FILE_INFORMATION::default();
    unsafe { GetFileInformationByHandle(handle, &mut basic) }.map_err(win_err)?;
    let mut id = FILE_ID_INFO::default();
    let extended = unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileIdInfo,
            &mut id as *mut _ as *mut c_void,
            size_of::<FILE_ID_INFO>() as u32,
        )
    };
    let identity = if extended.is_ok() {
        Identity { volume: id.VolumeSerialNumber, id: u128::from_le_bytes(id.FileId.Identifier) }
    } else {
        Identity {
            volume: basic.dwVolumeSerialNumber as u64,
            id: (basic.nFileIndexHigh as u128) << 32 | basic.nFileIndexLow as u128,
        }
    };
    Ok(HandleInfo {
        identity: (identity.id != 0).then_some(identity),
        links: basic.nNumberOfLinks,
        size: (basic.nFileSizeHigh as u64) << 32 | basic.nFileSizeLow as u64,
        mtime: ticks(basic.ftLastWriteTime),
    })
}

/// 文件映射写入可能不改变修改时间和变更时间。读不到文件变更序号时重新比对。
fn change_number(file: &File) -> Option<i64> {
    let mut record = [0u8; 1024];
    let mut returned = 0;
    unsafe {
        DeviceIoControl(HANDLE(file.as_raw_handle()), FSCTL_READ_FILE_USN_DATA, None, 0,
            Some(record.as_mut_ptr().cast()), record.len() as u32, Some(&mut returned), None)
    }.ok()?;
    let bytes = record.get(..returned as usize)?;
    let start = match u16::from_le_bytes(bytes.get(4..6)?.try_into().ok()?) {
        2 => std::mem::offset_of!(USN_RECORD_V2, Usn),
        3 => std::mem::offset_of!(USN_RECORD_V3, Usn),
        _ => return None,
    };
    let usn = i64::from_le_bytes(bytes.get(start..start+8)?.try_into().ok()?);
    (usn > 0).then_some(usn)
}

pub(crate) fn cache_stamp(path: &str) -> u64 {
    let read = || -> Option<u64> {
        // 写句柄或可写映射尚未刷新时，USN 也可能没变。此时不复用旧缓存；
        // 真正扫描仍允许共享写入，不长时间占用文件。
        let file = OpenOptions::new().read(true).share_mode(SHARE_READ | SHARE_DELETE)
            .open(verbatim(path)).ok()?;
        let id = handle_info(&file).ok()?.identity?;
        let usn = change_number(&file)?;
        let mut basic = FILE_BASIC_INFO::default();
        unsafe {
            GetFileInformationByHandleEx(
                HANDLE(file.as_raw_handle()), FileBasicInfo,
                &mut basic as *mut _ as *mut c_void, size_of::<FILE_BASIC_INFO>() as u32,
            )
        }.ok()?;
        if basic.ChangeTime <= 0 { return None; }
        let mut stamp = blake3::Hasher::new();
        stamp.update(&id.volume.to_le_bytes());
        stamp.update(&id.id.to_le_bytes());
        stamp.update(&usn.to_le_bytes());
        stamp.update(&basic.LastWriteTime.to_le_bytes());
        stamp.update(&basic.ChangeTime.to_le_bytes());
        Some(u64::from_le_bytes(stamp.finalize().as_bytes()[..8].try_into().unwrap()))
    };
    read().unwrap_or(0)
}

/// 文件夹的身份，用来发现“两个文件夹其实是同一个”
pub fn folder_identity(path: &str) -> Option<Identity> {
    handle_info(&open_directory(path).ok()?).ok()?.identity
}

fn open_directory(path: &str) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(0)
        .share_mode(SHARE_READ | SHARE_WRITE | SHARE_DELETE)
        .custom_flags(FLAG_BACKUP_SEMANTICS)
        .open(verbatim(path))
}

/// 保留输入路径供界面显示，另用 Windows 解析后的路径检查目录联接和盘符别名。
pub fn resolved(path: &str) -> io::Result<String> {
    resolved_root(path).map(|(path, _)| path)
}

pub(crate) fn resolved_root(path: &str) -> io::Result<(String, Option<String>)> {
    match fs::canonicalize(verbatim(path)) {
        Ok(full) => Ok((plain(full.to_str().ok_or(io::ErrorKind::InvalidData)?), None)),
        Err(e) if e.raw_os_error() == Some(1005) => verified_path(&open_directory(path)?),
        Err(e) => Err(e),
    }
}

fn handle_path(file: &File, flags: GETFINALPATHNAMEBYHANDLE_FLAGS) -> io::Result<String> {
    let mut buf = vec![0u16; 512];
    loop {
        let n = unsafe { GetFinalPathNameByHandleW(HANDLE(file.as_raw_handle()), &mut buf, flags) } as usize;
        if n == 0 { return Err(io::Error::last_os_error()); }
        if n < buf.len() {
            let text = String::from_utf16(&buf[..n]).map_err(|_| io::ErrorKind::InvalidData)?;
            return Ok(text);
        }
        buf.resize(n + 1, 0);
    }
}

// WinFsp 的 rclone 卷可能没有 DOS 卷名。只接受句柄解析出的规范 NT 路径，
// 再与系统当前盘符映射整段匹配。多个盘符指向同一卷时统一用最前一个。
fn drive_path(nt: &str, drive: char, device: &str) -> Option<String> {
    if !device.starts_with(r"\Device\") || device[r"\Device\".len()..].is_empty()
        || device[r"\Device\".len()..].contains('\\')
        || !nt.get(..device.len())?.eq_ignore_ascii_case(device) { return None; }
    let tail = nt.get(device.len()..)?;
    if !tail.starts_with('\\') || tail.split('\\').any(|p| matches!(p, "." | "..")) { return None; }
    Some(format!("{drive}:{tail}"))
}

pub(crate) fn verified_path(file: &File) -> io::Result<(String, Option<String>)> {
    let original = match handle_path(file, VOLUME_NAME_DOS) {
        Ok(path) => return Ok((plain(&path), None)),
        Err(e) if e.raw_os_error() == Some(1005) => e,
        Err(e) => return Err(e),
    };
    let mut fs_name = [0; 128];
    unsafe { GetVolumeInformationByHandleW(HANDLE(file.as_raw_handle()), None, None, None, None, Some(&mut fs_name)) }
        .map_err(win_err)?;
    if !from_wide(&fs_name).eq_ignore_ascii_case("FUSE-rclone") { return Err(original); }
    let nt = handle_path(file, VOLUME_NAME_NT)?;
    let mask = unsafe { GetLogicalDrives() };
    let mut target = [0; 4096];
    for (bit, drive) in ('A'..='Z').enumerate() {
        if mask & (1 << bit) == 0 { continue; }
        let name = HSTRING::from(format!("{drive}:"));
        let n = unsafe { QueryDosDeviceW(&name, Some(&mut target)) };
        if n == 0 { continue; }
        let device = from_wide(&target[..n as usize]);
        if let Some(path) = drive_path(&nt, drive, &device) {
            return Ok((path, Some(device)));
        }
    }
    Err(original)
}

pub fn final_path(file: &File) -> io::Result<String> {
    verified_path(file).map(|(path, _)| path)
}

// Win32 的 FindFirstStreamW 不返回扩展属性，需另外查询 FILE_FULL_EA_INFORMATION。
#[link(name = "ntdll")]
extern "system" {
    fn NtQueryEaFile(file: HANDLE, status: *mut windows::Win32::System::IO::IO_STATUS_BLOCK,
        buffer: *mut c_void, length: u32, single: u8, list: *const c_void,
        list_length: u32, index: *const u32, restart: u8) -> i32;
}

pub fn extended_attributes(file: &File) -> crate::model::EaState {
    use crate::model::EaState;
    let query = |buf: &mut [u8]| {
        let mut status = windows::Win32::System::IO::IO_STATUS_BLOCK::default();
        // 仅传入本程序以同步方式打开的文件。缓冲区在查询完成前始终有效。
        let code = unsafe {
            NtQueryEaFile(HANDLE(file.as_raw_handle()), &mut status, buf.as_mut_ptr().cast(),
                buf.len() as u32, 0, std::ptr::null(), 0, std::ptr::null(), 1)
        };
        (code as u32, status.Information)
    };
    let mut small = [0u8; 256];
    let (code, size) = query(&mut small);
    match code {
        // STATUS_NO_EAS_ON_FILE, STATUS_EAS_NOT_SUPPORTED, STATUS_NO_MORE_EAS
        0xc0000052 | 0xc000004f | 0x80000012 => EaState::Empty,
        0 if size == 0 => EaState::Empty,
        0 if size <= small.len() => EaState::Present(*blake3::hash(&small[..size]).as_bytes()),
        // STATUS_BUFFER_OVERFLOW 或 STATUS_BUFFER_TOO_SMALL，重新从第一条查询。
        0x80000005 | 0xc0000023 => {
            let mut all = vec![0u8; 65536];
            match query(&mut all) {
                (0, n) if n > 0 && n <= all.len() => EaState::Present(*blake3::hash(&all[..n]).as_bytes()),
                _ => EaState::Unknown,
            }
        }
        _ => EaState::Unknown,
    }
}

/// 只列附加的具名数据流，默认流由完整文件摘要负责。None 表示未能核实。
pub fn named_streams(path: &str) -> Option<Vec<String>> {
    let mut data = WIN32_FIND_STREAM_DATA::default();
    let name = HSTRING::from(verbatim(path).as_os_str());
    let handle = match unsafe { FindFirstStreamW(&name, FindStreamInfoStandard, (&mut data as *mut WIN32_FIND_STREAM_DATA).cast(), None) } {
        Ok(handle) => handle,
        // 不支持命名流的文件系统、没有流的数据文件。
        Err(e) if matches!(win_err(e.clone()).raw_os_error(), Some(1 | 38 | 50 | 87)) => return Some(Vec::new()),
        Err(_) => return None,
    };
    let mut streams = Vec::new();
    let result = loop {
        let len = data.cStreamName.iter().position(|&c| c == 0).unwrap_or(data.cStreamName.len());
        let Ok(stream) = String::from_utf16(&data.cStreamName[..len]) else { break None };
        if stream != "::$DATA" {
            streams.push(stream);
        }
        if let Err(e) = unsafe { FindNextStreamW(handle, (&mut data as *mut WIN32_FIND_STREAM_DATA).cast()) } {
            streams.sort_unstable();
            break (win_err(e).raw_os_error() == Some(38)).then_some(streams);
        }
    };
    unsafe { let _ = FindClose(handle); }
    result
}

/// 删除已经打开并核对过的文件。直接对句柄操作，删的一定是刚核对的那一份
pub fn delete_open_file(file: File) -> io::Result<()> {
    let handle = HANDLE(file.as_raw_handle());
    let modern = FILE_DISPOSITION_INFO_EX {
        Flags: FILE_DISPOSITION_INFO_EX_FLAGS(
            FILE_DISPOSITION_FLAG_DELETE.0 | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE.0,
        ),
    };
    let result = unsafe {
        SetFileInformationByHandle(
            handle,
            FileDispositionInfoEx,
            &modern as *const _ as *const c_void,
            size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
        )
    };
    if let Err(e) = result {
        // 网络盘等不认识新接口（无效参数 / 不支持 / 无效功能），退回旧接口
        let e = win_err(e);
        if !matches!(e.raw_os_error(), Some(1 | 50 | 87 | 124)) {
            return Err(e);
        }
        let old = FILE_DISPOSITION_INFO { DeleteFile: true };
        unsafe {
            SetFileInformationByHandle(
                handle,
                FileDispositionInfo,
                &old as *const _ as *const c_void,
                size_of::<FILE_DISPOSITION_INFO>() as u32,
            )
        }
        .map_err(win_err)?;
    }
    drop(file);
    Ok(())
}

// ---------- 盘的类型 ----------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DriveKind {
    Local,
    Removable,
    /// 网络盘，以及极空间这类把自己伪装成本地盘的虚拟盘
    Remote,
}

#[derive(Clone, Debug)]
pub struct Volume {
    pub root: String,
    pub kind: DriveKind,
    /// 机械硬盘：同时读多个文件反而更慢
    pub spinning: bool,
    /// 有没有可靠的回收站
    pub recycle: bool,
    /// 回收站的容量上限（字节），更大的文件放不进去
    pub recycle_limit: Option<u64>,
}

impl Volume {
    /// 同时读几个文件最合适
    pub fn threads(&self) -> usize {
        let cpus = std::thread::available_parallelism().map_or(4, |n| n.get());
        match self.kind {
            DriveKind::Local if self.spinning => 1,
            DriveKind::Local => cpus.clamp(2, 8),
            DriveKind::Removable => 2,
            DriveKind::Remote => 4,
        }
    }
}

fn volume_root(path: &str) -> String {
    let mut buffer = [0u16; 1024];
    let input = HSTRING::from(verbatim(path).as_os_str());
    if unsafe { GetVolumePathNameW(&input, &mut buffer) }.is_ok() {
        let root = plain(&from_wide(&buffer));
        if !root.is_empty() {
            return root;
        }
    }
    if let Some(rest) = path.strip_prefix(r"\\") {
        let mut parts = rest.split('\\');
        return format!(r"\\{}\{}\", parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    }
    path.chars().take(2).chain(std::iter::once('\\')).collect()
}

fn registry_number(hive: HKEY, key: &str, value: &str) -> Option<u32> {
    let mut data = 0u32;
    let mut size = size_of::<u32>() as u32;
    let result = unsafe {
        RegGetValueW(
            hive,
            &HSTRING::from(key),
            &HSTRING::from(value),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut data as *mut _ as *mut c_void),
            Some(&mut size),
        )
    };
    result.is_ok().then_some(data)
}

fn is_spinning(root: &str) -> bool {
    let device = format!(r"\\.\{}", root.trim_end_matches('\\'));
    let Ok(file) = OpenOptions::new().access_mode(0).share_mode(SHARE_READ | SHARE_WRITE).open(device) else {
        return false;
    };
    let query = STORAGE_PROPERTY_QUERY {
        PropertyId: StorageDeviceSeekPenaltyProperty,
        QueryType: PropertyStandardQuery,
        ..Default::default()
    };
    let mut answer = DEVICE_SEEK_PENALTY_DESCRIPTOR::default();
    let mut returned = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            HANDLE(file.as_raw_handle()),
            IOCTL_STORAGE_QUERY_PROPERTY,
            Some(&query as *const _ as *const c_void),
            size_of::<STORAGE_PROPERTY_QUERY>() as u32,
            Some(&mut answer as *mut _ as *mut c_void),
            size_of::<DEVICE_SEEK_PENALTY_DESCRIPTOR>() as u32,
            Some(&mut returned),
            None,
        )
    };
    ok.is_ok() && answer.IncursSeekPenalty
}

/// 第二个返回值表示这块盘现在是否连着；没连着时的判断不能记住
fn detect_volume(root: String) -> (Volume, bool) {
    const FIXED: u32 = 3;
    const REMOVABLE: u32 = 2;
    let kind = unsafe { GetDriveTypeW(PCWSTR(wide(&root).as_ptr())) };
    // 真正的本地盘在系统里登记过卷名；极空间的 Z 盘、subst 出来的盘都没有
    let mut name = [0u16; 64];
    let volume_name = unsafe { GetVolumeNameForVolumeMountPointW(PCWSTR(wide(&root).as_ptr()), &mut name) }
        .is_ok()
        .then(|| from_wide(&name));
    let connected = kind > 1;
    let (kind, guid) = match (kind, volume_name) {
        (FIXED, Some(guid)) => (DriveKind::Local, Some(guid)),
        (REMOVABLE, _) => (DriveKind::Removable, None),
        _ => (DriveKind::Remote, None),
    };
    let mut recycle = guid.is_some();
    let mut recycle_limit = None;
    if let Some(id) = guid.as_deref().and_then(|g| Some(&g[g.find('{')?..=g.find('}')?])) {
        let key = format!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\BitBucket\Volume\{id}");
        let policy = r"Software\Microsoft\Windows\CurrentVersion\Policies\Explorer";
        let off = registry_number(HKEY_CURRENT_USER, &key, "NukeOnDelete") == Some(1)
            || registry_number(HKEY_CURRENT_USER, policy, "NoRecycleFiles") == Some(1)
            || registry_number(HKEY_LOCAL_MACHINE, policy, "NoRecycleFiles") == Some(1);
        recycle = !off;
        recycle_limit = registry_number(HKEY_CURRENT_USER, &key, "MaxCapacity").map(|mb| mb as u64 * 1024 * 1024);
    }
    let spinning = kind == DriveKind::Local && is_spinning(&root);
    (Volume { root, kind, spinning, recycle, recycle_limit }, connected)
}

/// 路径所在的盘。结果会记住，不反复查询
pub fn volume_of(path: &str) -> Volume {
    static KNOWN: OnceLock<Mutex<HashMap<String, Volume>>> = OnceLock::new();
    let root = volume_root(path);
    let known = KNOWN.get_or_init(Default::default);
    if let Some(v) = known.lock().unwrap_or_else(|e| e.into_inner()).get(&root) {
        return v.clone();
    }
    let (volume, connected) = detect_volume(root.clone());
    if connected {
        known.lock().unwrap_or_else(|e| e.into_inner()).insert(root, volume.clone());
    }
    volume
}

// ---------- 回收站 ----------

/// 回收站接口要求所在线程先初始化 COM，离开时自动收尾
pub struct ComThread(bool);

impl ComThread {
    pub fn enter() -> ComThread {
        ComThread(unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) }.is_ok())
    }
}

impl Drop for ComThread {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() }
        }
    }
}

#[derive(Default)]
struct SinkState {
    refused: bool,
    expected: Option<HandleInfo>,
    changed: bool,
    result: Option<HRESULT>,
    /// 进了回收站之后的位置
    in_bin: Option<String>,
}

/// 盯着每一次删除：只要系统打算跳过回收站直接删，就当场叫停
#[implement(IFileOperationProgressSink)]
struct RecycleSink(Arc<Mutex<SinkState>>);

#[allow(non_snake_case)]
impl IFileOperationProgressSink_Impl for RecycleSink_Impl {
    fn StartOperations(&self) -> windows::core::Result<()> {
        Ok(())
    }
    fn FinishOperations(&self, _: HRESULT) -> windows::core::Result<()> {
        Ok(())
    }
    fn PreRenameItem(&self, _: u32, _: Ref<IShellItem>, _: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }
    fn PostRenameItem(
        &self,
        _: u32,
        _: Ref<IShellItem>,
        _: &PCWSTR,
        _: HRESULT,
        _: Ref<IShellItem>,
    ) -> windows::core::Result<()> {
        Ok(())
    }
    fn PreMoveItem(&self, _: u32, _: Ref<IShellItem>, _: Ref<IShellItem>, _: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }
    fn PostMoveItem(
        &self,
        _: u32,
        _: Ref<IShellItem>,
        _: Ref<IShellItem>,
        _: &PCWSTR,
        _: HRESULT,
        _: Ref<IShellItem>,
    ) -> windows::core::Result<()> {
        Ok(())
    }
    fn PreCopyItem(&self, _: u32, _: Ref<IShellItem>, _: Ref<IShellItem>, _: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }
    fn PostCopyItem(
        &self,
        _: u32,
        _: Ref<IShellItem>,
        _: Ref<IShellItem>,
        _: &PCWSTR,
        _: HRESULT,
        _: Ref<IShellItem>,
    ) -> windows::core::Result<()> {
        Ok(())
    }
    fn PreDeleteItem(&self, flags: u32, item: Ref<IShellItem>) -> windows::core::Result<()> {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if flags & TSF_DELETE_RECYCLE_IF_POSSIBLE.0 as u32 == 0 {
            state.refused = true;
            return Err(E_ABORT.into());
        }
        // Shell 依靠路径操作，动手前还要检查一次 Shell 实际解析出的目标。
        let path = item.as_ref().and_then(|it| unsafe {
            let raw = it.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
            let path = raw.to_string().ok();
            CoTaskMemFree(Some(raw.0 as *const _));
            path
        });
        if !path.zip(state.expected).is_some_and(|(path, expected)| same_recycle_target(&path, expected)) {
            state.changed = true;
            return Err(E_ABORT.into());
        }
        Ok(())
    }
    fn PostDeleteItem(
        &self,
        _: u32,
        _: Ref<IShellItem>,
        result: HRESULT,
        created: Ref<IShellItem>,
    ) -> windows::core::Result<()> {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        state.result = Some(result);
        state.in_bin = created.as_ref().map(|item| unsafe {
            item.GetDisplayName(SIGDN_FILESYSPATH)
                .ok()
                .and_then(|raw| {
                    let path = raw.to_string().ok();
                    CoTaskMemFree(Some(raw.0 as *const _));
                    path
                })
                .unwrap_or_default()
        });
        Ok(())
    }
    fn PreNewItem(&self, _: u32, _: Ref<IShellItem>, _: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }
    fn PostNewItem(
        &self,
        _: u32,
        _: Ref<IShellItem>,
        _: &PCWSTR,
        _: &PCWSTR,
        _: u32,
        _: HRESULT,
        _: Ref<IShellItem>,
    ) -> windows::core::Result<()> {
        Ok(())
    }
    fn UpdateProgress(&self, _: u32, _: u32) -> windows::core::Result<()> {
        Ok(())
    }
    fn ResetTimer(&self) -> windows::core::Result<()> {
        Ok(())
    }
    fn PauseTimer(&self) -> windows::core::Result<()> {
        Ok(())
    }
    fn ResumeTimer(&self) -> windows::core::Result<()> {
        Ok(())
    }
}

fn same_recycle_target(path: &str, expected: HandleInfo) -> bool {
    expected.identity.is_some()
        && fs::symlink_metadata(verbatim(path)).is_ok_and(|meta| meta.is_file())
        && open_to_recycle(path).and_then(|f| handle_info(&f)).is_ok_and(|now| now == expected)
}

/// 只把文件移到回收站。进不了回收站就报错，绝不改成永久删除。
/// 调用前所在线程要先 `ComThread::enter()`。返回它在回收站里的位置。
pub fn recycle(path: &str) -> Result<String, String> {
    let file = open_to_recycle(path).map_err(|e| Reason::of(&e).text().to_string())?;
    recycle_checked(path, handle_info(&file).map_err(|e| Reason::of(&e).text().to_string())?)
}

pub(crate) fn recycle_checked(path: &str, expected: HandleInfo) -> Result<String, String> {
    const NO_BIN: &str = "这个位置没有回收站，没有删除";
    const CHANGED: &str = "无法确认回收站处理的还是刚刚核对过的文件，没有删除";
    if !shell_keeps_name(path) {
        return Err("路径太长或名字特殊，Windows 回收站放不了，没有删除".into());
    }
    if !volume_of(path).recycle {
        return Err(NO_BIN.into());
    }
    if !same_recycle_target(path, expected) {
        return Err(CHANGED.into());
    }
    let state = Arc::new(Mutex::new(SinkState { expected: Some(expected), ..Default::default() }));
    let sink: IFileOperationProgressSink = RecycleSink(state.clone()).into();
    let run = || -> windows::core::Result<bool> {
        unsafe {
            let operation: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_ALL)?;
            operation
                .SetOperationFlags(FOF_NO_UI | FOF_ALLOWUNDO | FOFX_RECYCLEONDELETE | FOFX_EARLYFAILURE)?;
            let item: IShellItem = SHCreateItemFromParsingName(&HSTRING::from(path), None)?;
            operation.DeleteItem(&item, &sink)?;
            operation.PerformOperations()?;
            Ok(operation.GetAnyOperationsAborted()?.as_bool())
        }
    };
    let outcome = run();
    let state = state.lock().unwrap_or_else(|e| e.into_inner());
    if state.changed {
        return Err(CHANGED.into());
    }
    if state.refused {
        return Err(NO_BIN.into());
    }
    match (outcome, state.result) {
        (Err(e), _) => Err(shell_error(e)),
        (_, Some(code)) if code.is_err() => Err(shell_error(code.into())),
        (Ok(true), _) | (_, None) => Err("系统中止了这次操作，没有删除".into()),
        (Ok(false), Some(_)) => {
            state.in_bin.clone().ok_or_else(|| "系统没有把它放进回收站，请到回收站里确认".into())
        }
    }
}

fn shell_error(e: windows::core::Error) -> String {
    let code = e.code().0 as u32;
    match code {
        // 共享冲突：资源管理器有自己的一套错误码
        0x8027_0020..=0x8027_0024 | 0x8007_0020 => Reason::InUse.text().into(),
        _ => {
            let io = win_err(e);
            match Reason::of(&io) {
                Reason::ReadError => format!("Windows 回收站报错（0x{code:08X}），没有删除"),
                reason => reason.text().into(),
            }
        }
    }
}

/// 路径上现在有没有东西（不跟随链接）
pub fn exists(path: &str) -> bool {
    fs::symlink_metadata(verbatim(path)).is_ok()
}

pub fn is_dir(path: &str) -> bool {
    fs::metadata(verbatim(path)).is_ok_and(|m| m.is_dir())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_normalized() {
        assert_eq!(normalize("d:/a/b/").unwrap(), r"d:\a\b");
        assert_eq!(normalize("D:").map(|p| p.starts_with("D:\\")).unwrap(), true);
        assert_eq!(normalize(r"D:\").unwrap(), r"D:\");
        assert_eq!(normalize("\"D:\\照片\"").unwrap(), r"D:\照片");
        assert!(normalize("  ").is_err());
        assert!(is_drive_root(r"D:\") && is_drive_root(r"\\nas\照片") && !is_drive_root(r"D:\a"));
        assert_eq!(verbatim(r"\\nas\照片\a").to_str().unwrap(), r"\\?\UNC\nas\照片\a");
        assert_eq!(plain(r"\\?\UNC\nas\照片\a"), r"\\nas\照片\a");
    }

    #[test]
    fn virtual_drive_requires_the_complete_device_and_preserves_names() {
        let device = r"\Device\Volume{abc}";
        assert_eq!(drive_path(r"\Device\Volume{ABC}\", 'R', device).as_deref(), Some(r"R:\"));
        assert_eq!(drive_path(r"\Device\Volume{abc}\子目录\file. ", 'M', device).as_deref(),
            Some(r"M:\子目录\file. "));
        for invalid in [r"\Device\Volume{abc}2\x", r"\Device\Volume{other}\x",
            r"\Device\Volume{abc}\..\x", r"\Device\Volume{abc}"] {
            assert!(drive_path(invalid, 'M', device).is_none());
        }
        assert!(drive_path(r"\Device\Volume{abc}\dir\x", 'M', r"\Device\Volume{abc}\dir").is_none());
    }

    #[test]
    fn shell_refuses_names_it_would_rewrite() {
        assert!(shell_keeps_name(r"D:\照片\旅行 (1).jpg"));
        assert!(!shell_keeps_name(r"D:\照片\结尾有点."));
        assert!(!shell_keeps_name(r"D:\照片\结尾空格 "));
        assert!(!shell_keeps_name(&format!(r"D:\{}\a.txt", "很长".repeat(140))));
    }

    #[test]
    fn local_system_drive_has_a_recycle_bin_and_identity() {
        let system = std::env::var("SystemRoot").unwrap();
        let volume = volume_of(&system);
        assert_eq!(volume.kind, DriveKind::Local);
        assert!(volume.recycle);
        assert!(folder_identity(&system).is_some());
    }
}
