//! 找同一个软件的不同版本的安装包：读文件里写的软件名和版本号，再看文件名。
//!
//! 只读文件里的说明信息，不运行它。拿不准的宁可不列：32 位和 64 位、不同系统的不算同一种。
//! 主版本号不同的常常要一起装（运行库、Python），所以只标出来，不说哪个多余。

use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap};
use std::ffi::c_void;
use std::io::{Read, Seek, SeekFrom};
use std::sync::Mutex;

use quick_xml::events::Event;
use serde::{Deserialize, Serialize};
use windows::core::{HSTRING, PCWSTR, PWSTR};
use windows::Win32::Storage::FileSystem::{GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW};
use windows::Win32::System::ApplicationInstallationAndServicing::*;

use crate::cache::Cache;
use crate::control::{Cancelled, Control, Phase, Progress};
use crate::look::{Found, Seen};
use crate::model::{Hash, Setup, Skip};
use crate::places::extension;
use crate::scan::{hash_whole, run_tasks, Candidate, ReadFail, SAME_TIME};
use crate::winfs::{self, handle_info, HandleInfo, Reason, Volume};

/// 会存进缓存
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Note {
    pub hash: Hash,
    pub sampled: bool,
    pub links: u32,
    pub identity: Option<(u64, u128)>,
    pub setup: Setup,
}

/// 文件里写的软件名、说明、公司、版本号
#[derive(Clone, Debug, Default)]
pub struct Written {
    pub product: String,
    pub about: String,
    pub company: String,
    pub version: String,
}

// ---------- 读文件里写的 ----------

// 只读 DOS 头和 PE 签名后的 Machine。不能用启动程序的架构推定它实际安装的内容。
fn pe_machine(mut file: impl Read + Seek) -> Option<u16> {
    let mut dos = [0; 64];
    file.rewind().ok()?;
    file.read_exact(&mut dos).ok()?;
    if &dos[..2] != b"MZ" { return None; }
    let off = u32::from_le_bytes(dos[60..64].try_into().ok()?);
    if off < 64 { return None; }
    file.seek(SeekFrom::Start(off.into())).ok()?;
    let mut pe = [0; 6];
    file.read_exact(&mut pe).ok()?;
    let machine = u16::from_le_bytes([pe[4], pe[5]]);
    (&pe[..4] == b"PE\0\0" && machine != 0).then_some(machine)
}

pub(crate) fn machine_warning(item: &Setup, kept: &Setup) -> Option<String> {
    let (a, b) = (item.machine?, kept.machine?);
    let label = |code| match code {
        0x014c => "x86".to_string(),
        0x8664 => "x64".to_string(),
        0xaa64 => "ARM64".to_string(),
        0xa641 => "ARM64EC".to_string(),
        0x01c4 => "ARM".to_string(),
        other => format!("0x{other:04X}"),
    };
    (a != b).then(|| format!("启动程序架构不同（{}，保留件 {}），请核对安装目标", label(a), label(b)))
}

fn version_info(path: &str) -> Option<Written> {
    let path = HSTRING::from(winfs::verbatim(path).as_os_str());
    unsafe {
        let size = GetFileVersionInfoSizeW(&path, None);
        if size == 0 || size > 4 * 1024 * 1024 {
            return None;
        }
        let mut data = vec![0u8; size as usize];
        GetFileVersionInfoW(&path, None, size, data.as_mut_ptr().cast()).ok()?;
        let query = |what: &str| -> Option<(*const c_void, u32)> {
            let (mut at, mut len) = (std::ptr::null_mut(), 0u32);
            (VerQueryValueW(data.as_ptr().cast(), &HSTRING::from(what), &mut at, &mut len).as_bool() && !at.is_null() && len > 0).then_some((at.cast_const(), len))
        };
        // 写了哪几种语言。有的写错了，所以常见的几种也试一遍
        let mut tables: Vec<String> = Vec::new();
        if let Some((at, len)) = query("\\VarFileInfo\\Translation") {
            let list = std::slice::from_raw_parts(at.cast::<u16>(), len as usize / 2);
            tables.extend(list.chunks_exact(2).map(|p| format!("{:04x}{:04x}", p[0], p[1])));
        }
        tables.extend(["040904b0", "080404b0", "040904e4", "000004b0", "080403a8"].map(String::from));
        let text = |name: &str| -> String {
            tables
                .iter()
                .find_map(|table| {
                    let (at, len) = query(&format!("\\StringFileInfo\\{table}\\{name}"))?;
                    let wide = std::slice::from_raw_parts(at.cast::<u16>(), len as usize);
                    let end = wide.iter().position(|c| *c == 0).unwrap_or(wide.len());
                    Some(String::from_utf16_lossy(&wide[..end]).trim().to_string()).filter(|s| !s.is_empty())
                })
                .unwrap_or_default()
        };
        let mut version = text("ProductVersion");
        if numbers(&version).iter().all(|n| *n == 0) {
            version = text("FileVersion");
        }
        Some(Written { product: text("ProductName"), about: text("FileDescription"), company: text("CompanyName"), version })
    }
}

/// 只读方式打开 .msi 里的数据表，不会触发安装
fn msi_info(path: &str) -> Option<Written> {
    struct Handle(MSIHANDLE);
    impl Drop for Handle {
        fn drop(&mut self) {
            unsafe { MsiCloseHandle(self.0) };
        }
    }
    unsafe {
        let mut raw = MSIHANDLE::default();
        let open = |path: &HSTRING, raw: &mut MSIHANDLE| MsiOpenDatabaseW(path, PCWSTR::null(), raw) == 0;
        // 它不一定认得加长写法的路径
        if !open(&HSTRING::from(path), &mut raw) && !open(&HSTRING::from(winfs::verbatim(path).as_os_str()), &mut raw) {
            return None;
        }
        let base = Handle(raw);
        let text = |name: &str| -> String {
            let read = || -> Option<String> {
                let sql = HSTRING::from(format!("SELECT `Value` FROM `Property` WHERE `Property` = '{name}'"));
                let mut raw = MSIHANDLE::default();
                (MsiDatabaseOpenViewW(base.0, &sql, &mut raw) == 0).then_some(())?;
                let view = Handle(raw);
                (MsiViewExecute(view.0, MSIHANDLE::default()) == 0).then_some(())?;
                let mut raw = MSIHANDLE::default();
                (MsiViewFetch(view.0, &mut raw) == 0).then_some(())?;
                let row = Handle(raw);
                let mut wide = vec![0u16; 1024];
                let mut len = wide.len() as u32;
                (MsiRecordGetStringW(row.0, 1, Some(PWSTR(wide.as_mut_ptr())), Some(&mut len)) == 0).then_some(())?;
                Some(String::from_utf16_lossy(&wide[..len as usize]).trim().to_string())
            };
            read().unwrap_or_default()
        };
        Some(Written { product: text("ProductName"), about: String::new(), company: text("Manufacturer"), version: text("ProductVersion") })
    }
}

// ---------- 认出是哪个软件、哪个版本 ----------

/// 有这些字样的是不同的种类，不能互相替代。越长的越先找
const VARIANTS: &[(&str, &str)] = &[
    ("linux64", "linux64"), ("linux32", "linux32"),
    ("windows11", "win11"), ("windows10", "win10"), ("windows8.1", "win8.1"), ("windows8", "win8"), ("windows7", "win7"),
    ("windows 11", "win11"), ("windows 10", "win10"), ("windows 8.1", "win8.1"), ("windows 8", "win8"), ("windows 7", "win7"), ("windows xp", "xp"),
    ("win8.1", "win8.1"), ("win11", "win11"), ("win10", "win10"), ("win8", "win8"), ("win7", "win7"), ("winxp", "xp"),
    ("win 8.1", "win8.1"), ("win 11", "win11"), ("win 10", "win10"), ("win 8", "win8"), ("win 7", "win7"), ("win xp", "xp"),
    ("server2016", "winserver2016"), ("server2019", "winserver2019"), ("server2022", "winserver2022"), ("server2025", "winserver2025"),
    ("server 2016", "winserver2016"), ("server 2019", "winserver2019"), ("server 2022", "winserver2022"), ("server 2025", "winserver2025"),
    ("arm64-v8a", "arm64"), ("aarch64", "arm64"), ("arm64ec", "arm64ec"), ("arm64", "arm64"),
    ("armeabi-v7a", "arm"), ("armv7a", "arm"), ("armv8a", "arm64"), ("armv7", "arm"), ("arm32", "arm"),
    ("x86_64", "64"), ("x86-64", "64"), ("amd64", "64"), ("win64", "64"), ("64-bit", "64"), ("64 bit", "64"), ("64bit", "64"), ("64位", "64"), ("64 位", "64"), ("x64", "64"),
    ("win32", "32"), ("32-bit", "32"), ("32 bit", "32"), ("32bit", "32"), ("32位", "32"), ("32 位", "32"), ("ia32", "32"), ("i386", "32"), ("i686", "32"), ("x86", "32"),
    ("universal", "universal"), ("portable", "portable"), ("便携版", "portable"), ("绿色版", "portable"), ("单文件版", "portable"),
    ("offline", "offline"), ("离线", "offline"), ("online", "online"), ("在线", "online"),
];
/// 和是哪个软件无关的词
const NOISE: &[&str] = &[
    "installer", "installation", "install", "setup", "安装程序", "安装包", "安装", "version", "release", "stable", "latest", "final", "正式版", "最新版", "官方版", "build", "windows", "版本", "版",
];
/// 只剩这些，说明不了是哪个软件
const NOBODY: &[&str] = &[
    "", "app", "application", "program", "software", "bootstrapper", "wrapper", "launcher", "update", "updater", "googleupdate", "google", "inno", "nsis", "nullsoft", "installshield", "sfx", "zipsfx",
    "winrarsfx", "winrar自解压文件", "selfextractingarchive", "internetexplorer", "microsoftoperatingsystem", "microsoft®®operatingsystem", "electron", "microsoft", "下载", "软件", "程序", "download", "downloader", "v", "test", "main", "demo", "new",
];

/// 后面跟着版本号的字样
const VERSION_MARKS: &[&str] = &["v", "ver", "r", "rc", "alpha", "beta", "preview", "sp"];

pub fn numbers(text: &str) -> Vec<u64> {
    let mut out: Vec<u64> = text.split(|c: char| !c.is_ascii_digit()).filter(|p| !p.is_empty()).map(|p| p.parse().unwrap_or(u64::MAX)).collect();
    // 1.2 和 1.2.0 是同一个版本
    while out.len() > 1 && out.last() == Some(&0) {
        out.pop();
    }
    out
}

/// 取出种类，剩下的文字留在 `text` 里
fn take_variants(text: &mut String) -> Vec<String> {
    let mut out = Vec::new();
    for (word, kind) in VARIANTS {
        let mut start = 0;
        while let Some(offset) = text[start..].find(word) {
            let at = start + offset;
            // 架构标记常紧贴产品名，如 ToolkitWin64、Toolx86；linux64 里的 x 属于 linux。
            let before = text[..at].chars().next_back().is_some_and(|c| c.is_ascii_alphabetic());
            let rest = &text[at + word.len()..];
            let after = rest.chars().next().is_some_and(|c| c.is_ascii_alphanumeric());
            let arch = matches!(*kind, "32" | "64" | "arm" | "arm64")
                && !(word.starts_with('x') && text[..at].ends_with("linu"));
            let platform = kind.starts_with("win") || kind.starts_with("linux") || *kind == "xp";
            let followed_by_setup = (arch || platform) && (NOISE.iter().any(|s| rest.starts_with(s))
                || arch && rest.starts_with(|c: char| c.is_ascii_alphabetic())
                || platform && VARIANTS.iter().any(|(label, ty)| matches!(*ty, "32" | "64" | "arm" | "arm64" | "arm64ec") && rest.starts_with(label))
                || rest.strip_prefix('v').is_some_and(|s| s.starts_with(|c: char| c.is_ascii_digit())));
            if (before && !arch && !platform && word.starts_with(|c: char| c.is_ascii_alphabetic()) && !text[..at].ends_with("setup"))
                || (after && !followed_by_setup && word.ends_with(|c: char| c.is_ascii_digit())) {
                start = at + word.len();
                continue;
            }
            text.replace_range(at..at + word.len(), " ");
            if !kind.is_empty() {
                out.push(kind.to_string());
            }
        }
    }
    // 独立词可位于版本号前后，也可只出现在安装说明。不要把 Product、HomeWise 拆开。
    for word in text.split(|c: char| !c.is_ascii_alphanumeric()) {
        if matches!(word, "home" | "pro" | "professional" | "enterprise" | "education" | "standard" | "lite"
            | "server" | "client" | "driver" | "sdk" | "full" | "patch"
            | "english" | "japanese" | "chinese" | "french" | "german" | "spanish" | "korean" | "russian"
            | "linux" | "arm") {
            out.push(word.to_string());
        }
    }
    // 语言包名称常带地区后缀。只读取独立的语言-地区标志。
    for word in text.split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_') {
        let mut previous = "";
        for piece in word.split(['-', '_']) {
            if matches!(previous, "zh" | "en" | "ja" | "ko" | "fr" | "de" | "es" | "ru" | "pt" | "it")
                && (piece.len() == 2 || matches!(piece, "hans" | "hant")) && piece.bytes().all(|b| b.is_ascii_alphabetic()) {
                out.push(format!("{previous}-{piece}"));
            }
            previous = piece;
        }
    }
    out
}

/// 点分版本号后的 +metadata 不参与版本排序，产品名中的 C++ 等文字则原样保留。
fn without_build(text: &str) -> &str {
    for (at, _) in text.match_indices('+') {
        let prefix = &text[..at];
        if prefix.ends_with(|c: char| c.is_ascii_digit()) && !dotted(prefix).is_empty() {
            return prefix;
        }
    }
    text
}

/// 文字里最长的一串“3.11.0”，没有就是空的
fn dotted(text: &str) -> String {
    text.split(|c: char| !c.is_ascii_digit() && c != '.')
        .map(|p| p.trim_matches('.'))
        .filter(|p| p.contains('.') && !p.contains(".."))
        .max_by_key(|p| p.split('.').count())
        .unwrap_or("")
        .to_string()
}

const STAGES: [&str; 4] = ["alpha", "beta", "preview", "rc"];

/// 预发布号可以有多段，各段分别比较，不能吞掉 2.1 中的 1 或 2.0 的 0。
fn stage_label(text: &str) -> Option<(u8, Vec<u64>, String)> {
    for (rank, label) in STAGES.iter().enumerate() {
        let Some(rest) = text.strip_prefix(label) else { continue };
        if rest.starts_with(|c: char| c.is_ascii_alphabetic()) { continue; }
        let digits = rest.trim_start_matches(['.', '-', '_', ' '])
            .split(|c: char| !c.is_ascii_digit() && c != '.').next()?.trim_end_matches('.');
        let parts = digits.split('.').filter(|s| !s.is_empty()).map(|s| s.parse().unwrap_or(u64::MAX)).collect();
        let dot = if rest.starts_with('.') && !digits.is_empty() { "." } else { "" };
        return Some((rank as u8, parts, format!("-{label}{dot}{digits}")));
    }
    None
}

/// 只认紧连版本的预发布标记，不把产品名称中的 beta 等字样当版本。
fn preview(text: &str, version: &str) -> Option<(u8, Vec<u64>, String)> {
    if version.is_empty() { return None; }
    let (head, tail) = text.split_once(version)?;
    let suffix = tail.trim_start_matches(['-', '_', ' ', '.']);
    if let Some(stage) = stage_label(suffix) { return Some(stage); }
    let prefix = head.trim_end_matches(['-', '_', ' ', '.']);
    if prefix.len() != head.len() {
        let last = prefix.rsplit(['-', '_', ' ', '.']).next()?;
        return stage_label(last);
    }
    None
}

/// 单段数字只在带明确预发布后缀时作为版本。普通文件名中的数字沿用原有规则。
fn stage_base(text: &str) -> String {
    // 先定位阶段边界，再找基础版本。否则 1.2.3-beta.2.3.4 会取到后面的 2.3.4。
    for label in STAGES {
        for (at, _) in text.match_indices(label) {
            if stage_label(&text[at..]).is_none() { continue; }
            let head = text[..at].trim_end_matches(['-', '_', ' ', '.']);
            let digits = head.rsplit(|c: char| !c.is_ascii_digit() && c != '.').next().unwrap_or("").trim_start_matches('.');
            if digits.is_empty() || digits.contains("..") { continue; }
            let prefix = head[..head.len() - digits.len()].trim_end_matches('v');
            if digits.contains('.') || prefix.is_empty() || prefix.ends_with(['-', '_', ' ']) {
                return digits.to_string();
            }
        }
    }
    dotted(text)
}

/// 阶段号不是修订号。1.2.3-beta2 的基础版本是 1.2.3，不能算作 1.2.3.2。
fn version_numbers(version: &str) -> Vec<u64> {
    let version = without_build(version);
    let lower = version.to_ascii_lowercase();
    let base = stage_base(&lower);
    if preview(&lower, &base).is_some() { numbers(&base) } else { numbers(version) }
}

fn without_noise(text: &str) -> String {
    NOISE.iter().fold(text.to_string(), |text, word| text.replace(word, " "))
}

/// 去掉版本号、标点和没用的词，只剩软件的名字
fn bare(text: &str) -> String {
    without_noise(text).split(|c: char| !c.is_alphabetic()).filter(|w| !w.is_empty() && !VERSION_MARKS.contains(w)).collect()
}

/// 同上，但紧跟在字母后面的数字留着：“net6”“net8”是两个不同的软件。只用在文件里写的软件名上，文件名没这么讲究
fn bare_title(text: &str) -> String {
    let text = without_noise(text);
    let words = text.split(|c: char| !c.is_alphanumeric()).filter(|w| w.starts_with(char::is_alphabetic));
    words.filter(|w| !VERSION_MARKS.contains(&w.trim_end_matches(|c: char| c.is_ascii_digit()))).collect()
}

fn known(name: &str) -> Option<String> {
    (!NOBODY.contains(&name)).then(|| name.to_string())
}

/// 去掉“(1)”“ - 副本”这类尾巴
fn without_copy_mark(stem: &str) -> &str {
    let mut stem = stem.trim_end();
    if let Some(open) = stem.rfind(['(', '（']).filter(|_| stem.ends_with([')', '）'])) {
        let inside = stem[open..].trim_matches(['(', ')', '（', '）']);
        if !inside.is_empty() && inside.len() <= 2 && inside.bytes().all(|b| b.is_ascii_digit()) {
            stem = stem[..open].trim_end();
        }
    }
    for tail in [" - 副本", "- 副本", "副本", " - copy"] {
        stem = stem.strip_suffix(tail).unwrap_or(stem);
    }
    stem
}

/// 不是安装包：卸载程序之类
pub(crate) fn unwanted(name: &str) -> bool {
    let name = name.to_lowercase();
    ["unins", "uninst", "卸载"].iter().any(|w| name.contains(w))
}

pub fn recognize(name: &str, written: Option<&Written>) -> Setup {
    let blank = Written::default();
    let w = written.unwrap_or(&blank);
    let lower = name.to_lowercase();
    let kind = extension(name);
    let stem_text = lower.strip_suffix(&format!(".{kind}")).unwrap_or(&lower);
    let mut stem_text = without_copy_mark(stem_text).to_string();
    let mut variants = take_variants(&mut stem_text);
    let mut product_text = w.product.to_lowercase();
    variants.extend(take_variants(&mut product_text));
    let mut about_text = w.about.to_lowercase();
    variants.extend(take_variants(&mut about_text));
    variants.sort_unstable();
    variants.dedup();
    // 没写的多半就是 32 位；和别的写在一起的（x64_x86）是另一种
    if !variants.iter().any(|v| ["64", "arm", "arm64"].contains(&v.as_str())) {
        variants.retain(|v| v != "32");
    }
    let family = match kind.as_str() {
        "msixbundle" | "appx" | "appxbundle" => "msix",
        "xapk" => "apk",
        other => other,
    };
    variants.push(family.to_string());

    let stem_text = without_build(&stem_text);
    let product_text = without_build(&product_text);
    let company = bare(&w.company.to_lowercase());
    let titled = known(&bare_title(product_text));
    let product = titled.clone().or_else(|| known(&bare_title(&about_text)));
    let installs = ["setup", "install", "安装"].iter().any(|s| lower.contains(s) || w.about.to_lowercase().contains(s) || w.product.to_lowercase().contains(s)) || family != "exe";
    let title = stage_base(product_text);
    let from_name = stage_base(stem_text);
    let digits = if !from_name.is_empty() && !from_name.contains('.') { numbers(&from_name) } else { numbers(stem_text) };
    let inside = Some(w.version.replace(", ", ".")).filter(|v| numbers(v).iter().any(|n| *n > 0)).unwrap_or_default();
    let internal = version_numbers(&inside);
    let shown = |v: &str| v.split([' ', '+']).next().unwrap_or("").chars().take(24).collect::<String>();
    let mut version = if !title.is_empty() && !internal.starts_with(&numbers(&title)) {
        title.clone()
    } else if !inside.is_empty() { shown(&inside) } else { from_name.clone() };
    // 资源经常只给四段数字，1.2.3.0 与文件名 1.2.3 的阶段信息可以合并。
    let base = version_numbers(&version);
    let lower_inside = without_build(&inside).to_ascii_lowercase();
    for (source, number) in [(lower_inside.as_str(), stage_base(&lower_inside)), (product_text, title.clone()), (stem_text, from_name.clone())] {
        if numbers(&number) != base { continue; }
        if let Some((_, _, suffix)) = preview(source, &number) {
            let preferred = stage_base(&version.to_ascii_lowercase());
            version = if preferred.is_empty() { number } else { preferred } + &suffix;
            break;
        }
    }
    Setup {
        machine: None,
        name: if titled.is_some() { w.product.clone() } else if product.is_some() { w.about.clone() } else { String::new() },
        product: product.map(|p| format!("{company}/{p}")),
        stem: known(&bare(stem_text)),
        variant: variants.join(" "),
        installs,
        version_code: None,
        // 文件里写的常常更细：软件名里是 3.2，里面是 3.2.5
        version,
        titled: if title.is_empty() { vec![] } else { numbers(&title) },
        inside: internal.into_iter().take(8).collect(),
        dotted: if from_name.is_empty() { vec![] } else { numbers(&from_name) },
        digits,
    }
}

/// 是不是同一个软件的同一种安装包
pub fn same(a: &Setup, b: &Setup) -> bool {
    if a.variant != b.variant {
        return false;
    }
    let named = a.stem.is_some() && a.stem == b.stem;
    match (&a.product, &b.product) {
        // 名字不一样时，得两个都是安装包：同一套软件里的几个小程序，写的软件名也一样
        (Some(x), Some(y)) => x == y && (named || a.installs && b.installs),
        _ => named,
    }
}

/// 哪个版本新。看不出来就是空的
pub fn newer(a: &Setup, b: &Setup) -> Option<Ordering> {
    if let (Some(x), Some(y)) = (a.version_code, b.version_code) {
        return Some(x.cmp(&y));
    }
    let differ = |x: &[u64], y: &[u64]| (!x.is_empty() && !y.is_empty()).then(|| x.cmp(y));
    // 有的安装包里写的版本号是乱的，软件名里带的才准
    if let Some(title) = differ(&a.titled, &b.titled).filter(|o| *o != Ordering::Equal) {
        return Some(title);
    }
    let (inside, name) = (differ(&a.inside, &b.inside), differ(&a.dotted, &b.dotted));
    let stage = |s: &Setup| {
        let version = s.version.to_ascii_lowercase();
        preview(&version, &stage_base(&version)).map_or((u8::MAX, Vec::new()), |(rank, number, _)| (rank, number))
    };
    match (inside, name) {
        (Some(x), Some(y)) if x != Ordering::Equal && y != Ordering::Equal => (x == y).then_some(x),
        (Some(Ordering::Equal) | None, Some(y)) if y != Ordering::Equal => Some(y),
        (Some(x), _) if x != Ordering::Equal => Some(x),
        // 只有“701”“20240501”这种数字，个数一样才比得了
        (x, None) if a.stem.is_some() && a.stem == b.stem && a.digits.len() == b.digits.len() && !a.digits.is_empty() && a.digits != b.digits => {
            x.map_or(true, |x| x == Ordering::Equal).then(|| a.digits.cmp(&b.digits))
        }
        (None, None) if a.stem.is_some() && a.stem == b.stem && a.digits.len() == 1 && a.digits == b.digits
            && [a, b].iter().any(|s| stage(s).0 != u8::MAX) => Some(stage(a).cmp(&stage(b))),
        (x, y) => x.or(y).map(|order| order.then_with(|| stage(a).cmp(&stage(b)))),
    }
}

/// 主版本号不同，可能要一起留着
pub fn other_major(a: &Setup, b: &Setup) -> bool {
    let first = |x: &[u64], y: &[u64]| x.first().zip(y.first()).map(|(x, y)| x != y);
    first(&a.titled, &b.titled).or_else(|| first(&a.dotted, &b.dotted)).or_else(|| first(&a.inside, &b.inside)).unwrap_or(false)
}

// ---------- 扫描 ----------

/// Android 编译后的 AndroidManifest.xml 只取根元素属性，不加载包内代码或资源。
fn android_attributes(bytes: &[u8]) -> Option<HashMap<String, String>> {
    let word = |b: &[u8], i: usize| Some(u16::from_le_bytes(b.get(i..i + 2)?.try_into().ok()?) as usize);
    let dword = |b: &[u8], i: usize| Some(u32::from_le_bytes(b.get(i..i + 4)?.try_into().ok()?) as usize);
    let string = |pool: &[u8], id: usize| -> Option<String> {
        if id >= dword(pool, 8)? { return None; }
        let offset = dword(pool, 20)? + dword(pool, word(pool, 2)? + 4 * id)?;
        let data = pool.get(offset..)?;
        if dword(pool, 16)? & 0x100 != 0 {
            // UTF-8 字符串有字符数和字节数两个长度。
            let mut i = 1 + (data.first()? & 0x80 != 0) as usize;
            let mut len = *data.get(i)? as usize;
            i += 1;
            if len & 0x80 != 0 {
                len = ((len & 0x7f) << 8) | *data.get(i)? as usize;
                i += 1;
            }
            std::str::from_utf8(data.get(i..i + len)?).ok().map(str::to_owned)
        } else {
            let len = word(data, 0)?;
            let (i, len) = if len & 0x8000 != 0 { (4, ((len & 0x7fff) << 16) | word(data, 2)?) } else { (2, len) };
            let wide = data.get(i..i + len * 2)?.chunks_exact(2).map(|p| u16::from_le_bytes([p[0], p[1]])).collect::<Vec<_>>();
            String::from_utf16(&wide).ok()
        }
    };
    let mut pool = &[][..];
    let mut offset = word(bytes, 2)?;
    while offset < bytes.len() {
        let size = dword(bytes, offset + 4)?;
        if size < 8 { return None; }
        let block = bytes.get(offset..offset + size)?;
        match word(block, 0)? {
            0x0001 => pool = block,
            0x0102 => {
                let ext = block.get(word(block, 2)?..)?;
                if string(pool, dword(ext, 4)?)? != "manifest" { return None; }
                let (start, stride, count) = (word(ext, 8)?, word(ext, 10)?, word(ext, 12)?);
                if stride < 20 || count > 1024 { return None; }
                let mut attrs = HashMap::new();
                for n in 0..count {
                    let attr = ext.get(start + n * stride..)?;
                    let key = string(pool, dword(attr, 4)?)?;
                    if !matches!(key.as_str(), "package" | "versionName" | "versionCode" | "versionCodeMajor" | "split") { continue; }
                    let value = dword(attr, 16)?;
                    if let Some(text) = string(pool, dword(attr, 8)?).or_else(|| match attr[15] {
                        3 => string(pool, value),
                        16 | 17 => Some(value.to_string()),
                        _ => None,
                    }) {
                        attrs.insert(key, text);
                    }
                }
                return Some(attrs);
            }
            _ => {}
        }
        offset += size;
    }
    None
}

/// Windows 包的 Identity 或未编译 Android 清单的根元素。多架构包保留完整架构集合。
fn manifest_attributes(xml: &[u8], arch: &mut BTreeSet<String>) -> Option<HashMap<String, String>> {
    let mut reader = quick_xml::Reader::from_reader(xml);
    let mut identity = None;
    loop {
        match reader.read_event().ok()? {
            Event::Start(e) | Event::Empty(e) => {
                let name = e.local_name();
                if !matches!(name.as_ref(), "Identity" | "Package" | "Resource" | "TargetDeviceFamily" | "manifest") { continue; }
                let mut attrs = HashMap::new();
                for attr in e.attributes() {
                    let attr = attr.ok()?;
                    let value = attr.normalized_value(quick_xml::XmlVersion::Implicit1_0).ok()?;
                    attrs.insert(attr.key.local_name().as_ref().to_string(), value.into_owned());
                }
                if matches!(name.as_ref(), "Identity" | "manifest") {
                    if let Some(cpu) = attrs.get("ProcessorArchitecture") { arch.insert(cpu.to_ascii_lowercase()); }
                    identity = Some(attrs);
                } else if name.as_ref() == "TargetDeviceFamily" {
                    if let Some(family) = attrs.get("Name") { arch.insert(format!("device={}", family.to_ascii_lowercase())); }
                } else if attrs.get("Type").is_some_and(|t| t == "application") {
                    if let Some(cpu) = attrs.get("Architecture") { arch.insert(cpu.to_ascii_lowercase()); }
                } else if attrs.get("Type").is_some_and(|t| t == "resource") || name.as_ref() == "Resource" {
                    for key in ["ResourceId", "Language", "Scale", "DXFeatureLevel"] {
                        if let Some(value) = attrs.get(key) {
                            arch.insert(format!("{key}={}", value.to_lowercase()));
                        }
                    }
                }
            }
            Event::Eof => return identity,
            _ => {}
        }
    }
}

fn apk_variants<R: Read + std::io::Seek>(zip: &mut zip::ZipArchive<R>, arch: &mut BTreeSet<String>) {
    for p in zip.file_names().flatten() {
        if let Some((abi, _)) = p.strip_prefix("lib/").and_then(|s| s.split_once('/')) {
            arch.insert(abi.to_string());
        }
    }
}

const MAX_MANIFEST: u64 = 4 * 1024 * 1024;

fn split_apk<R: Read + std::io::Seek>(reader: R, arch: &mut BTreeSet<String>) -> Option<()> {
    let mut apk = zip::ZipArchive::new(reader).ok()?;
    apk_variants(&mut apk, arch);
    let mut bytes = Vec::new();
    apk.by_name("AndroidManifest.xml").ok()?.take(MAX_MANIFEST + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() > MAX_MANIFEST as usize { return None; }
    let mut attrs = if bytes.starts_with(&[0x03, 0x00]) {
        android_attributes(&bytes)?
    } else {
        manifest_attributes(&bytes, arch)?
    };
    if let Some(split) = attrs.remove("split").filter(|v| !v.is_empty()) { arch.insert(split); }
    Some(())
}

/// XAPK 可以只有 split_apks。另查包内实际文件名和可随机读取的 APK 清单，避免只认外层描述。
fn split_variants<R: Read + std::io::Seek>(data: &serde_json::Value, zip: &mut zip::ZipArchive<R>, arch: &mut BTreeSet<String>) {
    let mut add = |value: &str| {
        let id = value.strip_suffix(".apk").unwrap_or(value);
        if !id.is_empty() && id != "base" { arch.insert(id.to_string()); }
    };
    for value in data["split_configs"].as_array().into_iter().flatten().filter_map(|v| v.as_str()) {
        add(value);
    }
    for part in data["split_apks"].as_array().into_iter().flatten() {
        if let Some(id) = part["id"].as_str().or_else(|| part.as_str()).or_else(|| part["file"].as_str()) {
            add(id);
        }
        if let Some(file) = part["file"].as_str().filter(|p| p.starts_with("config.")) { add(file); }
    }
    let names: Vec<_> = zip.file_names().flatten().filter(|p| p.ends_with(".apk")).map(|p| p.into_owned()).collect();
    for name in names {
        let stem = name.rsplit('/').next().unwrap().trim_end_matches(".apk");
        if stem.starts_with("config.") { arch.insert(stem.to_string()); }
        // 未压缩的内层 APK 可直接定位，压缩过的只读小型拆分包，不把整套应用展开到内存。
        if let Ok(file) = zip.by_name_seek(&name) {
            split_apk(file, arch);
            continue;
        }
        let Ok(file) = zip.by_name(&name) else { continue };
        if file.size() > MAX_MANIFEST { continue; }
        let mut bytes = Vec::new();
        if file.take(MAX_MANIFEST + 1).read_to_end(&mut bytes).is_ok() && bytes.len() <= MAX_MANIFEST as usize {
            split_apk(std::io::Cursor::new(bytes), arch);
        }
    }
}

/// 只按名称读取包内清单。产品标识中的数字属于标识本身，不能像解析文件名那样去掉。
pub(crate) fn package_info(file: &std::fs::File, extension: &str) -> Option<Setup> {
    let (manifest, family) = match extension {
        "msix" | "appx" => ("AppxManifest.xml", "msix"),
        "msixbundle" | "appxbundle" => ("AppxMetadata/AppxBundleManifest.xml", "msixbundle"),
        "apk" => ("AndroidManifest.xml", "apk"),
        "xapk" => ("manifest.json", "xapk"),
        _ => return None,
    };
    let mut zip = zip::ZipArchive::new(file).ok()?;
    let mut bytes = Vec::new();
    zip.by_name(manifest).ok()?.take(MAX_MANIFEST + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() > MAX_MANIFEST as usize { return None; }
    let mut arch = BTreeSet::new();
    let attrs = if family == "xapk" {
        let data: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
        split_variants(&data, &mut zip, &mut arch);
        [("package", "package_name"), ("versionName", "version_name"), ("versionCode", "version_code")].into_iter()
            .filter_map(|(k, key)| data.get(key).and_then(|v| v.as_str().map(str::to_owned).or_else(|| v.as_u64().map(|n| n.to_string()))).map(|v| (k.to_string(), v)))
            .collect()
    } else if family == "apk" && bytes.starts_with(&[0x03, 0x00]) {
        android_attributes(&bytes)?
    } else {
        manifest_attributes(&bytes, &mut arch)?
    };
    let android = matches!(family, "apk" | "xapk");
    let read = |key: &str| attrs.get(key).map_or("", |v| v.trim());
    let name = read(if android { "package" } else { "Name" });
    if name.is_empty() { return None; }
    if android {
        if !read("split").is_empty() { arch.insert(read("split").to_string()); }
        apk_variants(&mut zip, &mut arch);
    }
    let mut version = read(if android { "versionName" } else { "Version" });
    if version.is_empty() || version.starts_with('@') { version = read("versionCode"); }
    let mut variant = format!("{family}:{}", arch.into_iter().collect::<Vec<_>>().join("+"));
    if !android && !read("ResourceId").is_empty() {
        variant.push_str(":resource=");
        variant.push_str(read("ResourceId"));
    }
    let version_code = if android {
        let code = |s: &str| s.strip_prefix("0x").map_or_else(|| s.parse::<u32>().ok(), |h| u32::from_str_radix(h, 16).ok());
        let major = if read("versionCodeMajor").is_empty() { Some(0) } else { code(read("versionCodeMajor")) };
        code(read("versionCode")).zip(major).map(|(low, high)| (high as u64) << 32 | low as u64)
    } else { None };
    let product = Some(format!("{}/{}", read("Publisher"), name));
    Some(Setup {
        name: name.to_string(), product, installs: true, variant,
        version: version.to_string(), inside: version_numbers(version), version_code,
        ..Default::default()
    })
}

fn examine(c: &Candidate, ctl: &Control) -> Result<(Note, HandleInfo), ReadFail> {
    let mut file = winfs::open_for_scan(&c.path)?;
    let info = handle_info(&file)?;
    if info.size != c.size {
        return Err(ReadFail::Reason(Reason::Changed));
    }
    let sampled = false;
    let hash = hash_whole(&mut file, c.size, ctl, &|_| ())?;
    let name = c.path.rsplit('\\').next().unwrap_or(&c.path);
    let written = match extension(name).as_str() {
        "exe" => version_info(&c.path),
        "msi" => msi_info(&c.path),
        _ => None,
    };
    let mut setup = package_info(&file, &extension(name)).unwrap_or_else(|| recognize(name, written.as_ref()));
    if extension(name) == "exe" { setup.machine = pe_machine(&file); }
    let after = handle_info(&file)?;
    if after.size != info.size || after.mtime != info.mtime {
        return Err(ReadFail::Reason(Reason::Changed));
    }
    Ok((Note { hash, sampled, links: info.links, identity: info.identity.map(|i| (i.volume, i.id)), setup }, info))
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn look(list: &[Candidate], volumes: &[Volume], cache: &Cache, ctl: &Control, prog: &Progress) -> Result<(Found, Vec<(u32, u32)>), Cancelled> {
    let mut notes = cache.setups(list.iter().map(|c| (c.path.as_str(), c.size, c.cache_stamp)), || ctl.is_cancelled());
    ctl.checkpoint()?;
    let todo: Vec<usize> = (0..list.len()).filter(|&i| notes[i].is_none()).collect();
    prog.start(Phase::Setups, todo.len() as u64, 0);
    let fresh: Mutex<Vec<(usize, Note)>> = Mutex::default();
    let skips: Mutex<Vec<Skip>> = Mutex::default();
    run_tasks(todo, list, volumes, usize::MAX, ctl, &|i| {
        let c = &list[i];
        prog.set_current(&c.path);
        match examine(c, ctl) {
            Ok((note, info)) => {
                if info.mtime.abs_diff(c.mtime) < SAME_TIME {
                    cache.save_setup(&c.path, c.size, c.cache_stamp, &note);
                }
                lock(&fresh).push((i, note));
            }
            Err(ReadFail::Cancelled) => return Err(Cancelled),
            Err(ReadFail::Reason(reason)) => lock(&skips).push(Skip { path: c.path.clone(), reason, dir: false }),
        }
        prog.done.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    })?;
    for (i, note) in fresh.into_inner().unwrap_or_else(|e| e.into_inner()) {
        notes[i] = Some(note);
    }
    cache.touch_notes("setups", list.iter().map(|c| c.path.as_str()));

    let mut pairs = Vec::new();
    let ids: Vec<usize> = (0..list.len()).filter(|&i| notes[i].is_some() && !unwanted(&list[i].path[list[i].path.rfind('\\').map_or(0, |s| s + 1)..])).collect();
    for (n, &a) in ids.iter().enumerate() {
        if n % 64 == 0 {
            ctl.checkpoint()?;
        }
        let x = notes[a].as_ref().unwrap();
        for &b in &ids[n + 1..] {
            let y = notes[b].as_ref().unwrap();
            if x.hash != y.hash && same(&x.setup, &y.setup) {
                pairs.push((a as u32, b as u32));
            }
        }
    }
    let seen = notes
        .into_iter()
        .map(|n| n.map(|n| Seen { hash: n.hash, sampled: n.sampled, links: n.links, identity: n.identity, setup: Some(n.setup), ..Default::default() }))
        .collect();
    Ok((Found { seen, skips: skips.into_inner().unwrap_or_else(|e| e.into_inner()), ..Default::default() }, pairs))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(product: &str, about: &str, version: &str) -> Written {
        Written { product: product.into(), about: about.into(), company: "某公司".into(), version: version.into() }
    }
    fn by_name(name: &str) -> Setup {
        recognize(name, None)
    }

    #[test]
    fn compiled_android_manifest_attributes_and_truncated_input() {
        // 二进制 XML 的字符串池与 manifest 开始标签；不含应用代码。
        let mut data = Vec::new();
        let mut offsets = Vec::new();
        for s in ["manifest", "package", "com.acme.app", "versionCode", "versionName", "1.2.0"] {
            offsets.push(data.len() as u32);
            data.extend([s.len() as u8; 2]);
            data.extend(s.as_bytes());
            data.push(0);
        }
        let start = 28 + offsets.len() as u32 * 4;
        let pool_size = start + data.len() as u32;
        let mut xml = Vec::new();
        let append = |xml: &mut Vec<u8>, values: &[u32]| xml.extend(values.iter().flat_map(|n| n.to_le_bytes()));
        let none = u32::MAX;
        append(&mut xml, &[0x00080003, 8 + pool_size + 96, 0x001c0001, pool_size, offsets.len() as u32, 0, 0x100, start, 0]);
        append(&mut xml, &offsets);
        xml.extend(data);
        append(&mut xml, &[0x00100102, 96, 1, none, none, 0, 0x00140014, 3, 0]);
        append(&mut xml, &[none, 1, 2, 0x03000008, 2, none, 3, none, 0x10000008, 42, none, 4, none, 0x03000008, 5]);
        let result = android_attributes(&xml).unwrap();
        assert_eq!(result["package"], "com.acme.app");
        assert_eq!(result["versionName"], "1.2.0");
        assert_eq!(result["versionCode"], "42");
        for end in 0..xml.len() {
            assert!(android_attributes(&xml[..end]).is_none());
        }
    }

    #[test]
    fn attached_architecture_and_prerelease_are_kept_distinct() {
        for (a, b) in [("PowerSetup-x86v1.1.exe","PowerSetup-x64v1.2.exe"),
                       ("Power-x86Pro-1.1.exe","Power-x64Pro-1.2.exe"),
                       ("PowerLinux32-1.1.exe","PowerLinux64-1.2.exe")] {
            assert!(!same(&by_name(a), &by_name(b)), "{a} {b}");
        }
        let stage=|s:&str| by_name(&format!("PowerSetup-1.2.3{s}.exe"));
        for (a,b) in [("-rc1",""),("-beta4",""),("-beta4","-rc1"),("-rc1","-rc2")] {
            assert!(same(&stage(a), &stage(b)));
            assert_eq!(newer(&stage(a),&stage(b)), Some(Ordering::Less));
        }
        let bundle=|lang:&str| {
            let mut ids = BTreeSet::new();
            let xml=format!(r#"<Bundle><Identity Name="Acme"/><Package Type="resource" ResourceId="{lang}"><Resource Language="{lang}"/></Package></Bundle>"#);
            manifest_attributes(xml.as_bytes(), &mut ids).unwrap();
            ids
        };
        assert_ne!(bundle("zh-CN"),bundle("en-US"));
    }

    #[test]
    fn device_family_and_split_packages_affect_compatibility() {
        use std::io::{Cursor, Write};
        let windows = |family| {
            let mut variants = BTreeSet::new();
            let xml = format!(r#"<Package><Identity Name="Suite"/><Dependencies><TargetDeviceFamily Name="{family}"/></Dependencies></Package>"#);
            manifest_attributes(xml.as_bytes(), &mut variants).unwrap();
            variants
        };
        assert_ne!(windows("Windows.Desktop"), windows("Windows.Xbox"));
        let archive = |name: &str, data: &[u8], method| {
            let mut out = zip::ZipWriter::new(Cursor::new(Vec::new()));
            out.start_file(name, zip::write::SimpleFileOptions::default().compression_method(method)).unwrap();
            out.write_all(data).unwrap();
            out.finish().unwrap().into_inner()
        };
        for method in [zip::CompressionMethod::Stored, zip::CompressionMethod::Deflated] {
            let inner = archive("AndroidManifest.xml", br#"<manifest split="config.arm64_v8a"/>"#, method);
            let mut zip = zip::ZipArchive::new(Cursor::new(archive("data.apk", &inner, method))).unwrap();
            let mut variants = BTreeSet::new();
            let data = serde_json::json!({"split_apks": [{"id":"base"}, {"id":"config.zh"}, {"file":"config.x86_64.apk"}]});
            split_variants(&data, &mut zip, &mut variants);
            assert_eq!(variants, ["config.arm64_v8a", "config.x86_64", "config.zh"].map(String::from).into());
        }
    }

    #[test]
    fn resource_stage_is_separate_from_the_release_version() {
        let setup = |file: &str, resource: &str| {
            recognize(&format!("GridDeskSetup-1.2.3{file}.exe"), Some(&w("GridDesk", "Setup", resource)))
        };
        let stable = setup("", "1.2.3");
        for beta in [setup("", "1.2.3-Beta2"), setup("-rc3", "1.2.3-rc3"), setup("-beta2", "1.2.3.0")] {
            assert_eq!(beta.inside, [1, 2, 3]);
            assert!(same(&stable, &beta));
            assert_eq!(newer(&stable, &beta), Some(Ordering::Greater));
            assert_eq!(newer(&beta, &stable), Some(Ordering::Less));
        }
        assert_eq!(newer(&setup("", "1.2.3-beta2"), &setup("", "1.2.3-beta10")), Some(Ordering::Less));
        assert_eq!(newer(&setup("", "1.2.3-beta10"), &setup("", "1.2.3-rc1")), Some(Ordering::Less));
        let stable = by_name("GridDeskSetup-2.exe");
        let rc = by_name("GridDeskSetup-2-rc1.exe");
        assert!(same(&stable, &rc));
        assert_eq!(newer(&rc, &stable), Some(Ordering::Less));
        assert_eq!(newer(&by_name("GridDeskSetup-2-beta5.exe"), &rc), Some(Ordering::Less));
        assert_eq!(newer(&by_name("GridDeskSetup-2.exe"), &by_name("GridDeskSetup-2 (1).exe")), None);
        let stage = |version: &str| by_name(&format!("GridDeskSetup-{version}.exe"));
        for suffix in ["-beta.2.3.4", "-alpha.4.5.6.7", "-rc.1.9"] {
            let version = format!("1.2.3{suffix}");
            let beta = stage(&version);
            assert_eq!(beta.version, version);
            assert_eq!(beta.dotted, [1, 2, 3]);
            assert!(!other_major(&beta, &stage("1.2.3")));
            assert_eq!(newer(&beta, &stage("1.2.3")), Some(Ordering::Less));
            assert_eq!(newer(&setup("", &version), &setup("", "1.2.3")), Some(Ordering::Less));
        }
        assert_eq!(newer(&stage("1.2-beta.3.9"), &stage("1.2-beta.3.10")), Some(Ordering::Less));
        assert_eq!(newer(&stage("v2-rc1"), &stage("v2")), Some(Ordering::Less));
    }

    #[test]
    fn build_metadata_cannot_promote_a_previous_version() {
        let release = by_name("GridDeskSetup-1.2.4.exe");
        for build in ["build.1.3.5", "build.2.3.5", "20261229.2", "ci.2.4.9.1"] {
            let version = format!("1.2.3+{build}");
            for old in [by_name(&format!("GridDeskSetup-{version}.exe")),
                recognize("GridDeskSetup.exe", Some(&w("GridDesk", "Setup", &version)))] {
                assert_eq!(old.version, "1.2.3");
                assert!(same(&old, &release));
                assert!(!other_major(&old, &release));
            }
            assert_eq!(newer(&by_name(&format!("GridDeskSetup-{version}.exe")), &release), Some(Ordering::Less));
        }
    }

    #[test]
    fn pe_headers_are_advisory_and_never_executed() {
        let mut bytes = [0u8; 70];
        bytes[..2].copy_from_slice(b"MZ");
        bytes[60] = 64;
        bytes[64..].copy_from_slice(b"PE\0\0\x64\x86");
        for n in 0..70 { assert_eq!(pe_machine(std::io::Cursor::new(&bytes[..n])), None); }
        let mut a = by_name("GridSetup-1.2.exe");
        a.machine = pe_machine(std::io::Cursor::new(bytes));
        assert_eq!(a.machine, Some(0x8664));
        let mut b = by_name("GridSetup-1.3.exe");
        assert!(machine_warning(&a, &b).is_none());
        b.machine = a.machine;
        assert!(machine_warning(&a, &b).is_none());
        b.machine = Some(0xaa64);
        assert!(same(&a, &b));
        let msg = machine_warning(&a, &b).unwrap();
        assert!(msg.contains("x64") && msg.contains("ARM64"));
    }

    #[test]
    fn file_description_and_attached_architecture_identify_the_package() {
        let setup = |arch| recognize("GridDeskSetup.exe", Some(&w("GridDesk", &format!("Setup {arch}"), "1.2.3")));
        assert!(!same(&setup("X86"), &setup("X64")));
        for (a, b) in [("Server", "Client"), ("Driver", "SDK"), ("Full", "Patch"),
            ("zh_CN", "en_US"), ("zh-Hans", "zh-Hant"), ("English", "Japanese")] {
            assert!(!same(&setup(a), &setup(b)), "{a} {b}");
        }
        assert!(same(&setup("zh_CN"), &setup("zh-CN")));
        for suffix in ["Enterprise", "Lite", "zh-CN"] {
            let app = |arch| by_name(&format!("GridDeskSetup-{arch}{suffix}-1.2.exe"));
            assert!(!same(&app("x86"), &app("x64")));
        }
        assert!(!same(&by_name("GridDeskSetup-Win10x64-1.2.exe"), &by_name("GridDeskSetup-Win11x64-1.3.exe")));
        assert!(same(&by_name("GridDeskSetup-Win10x64-1.2.exe"), &by_name("GridDeskSetup-Win10-x64-1.3.exe")));
        let edition = |label| recognize(&format!("GridDeskSetup-1.2-{label}.exe"), Some(&w("GridDesk", &format!("Setup {label}"), "1.2")));
        assert!(!same(&edition("Home"), &edition("Pro")));
        assert!(same(&edition("HomeWise"), &edition("Product")));
        let marked = |label| recognize(&format!("GridDeskSetup-{label}-1.2.exe"), Some(&w("GridDesk", &format!("Setup {label}"), "1.2")));
        for (a, b) in [("Windows Server 2019", "Windows Server 2022"), ("Win 10", "Win 11"),
            ("Home", "Pro"), ("Enterprise", "Home"), ("ARM", "x86"), ("Pro en-US", "Pro zh-CN")] {
            assert!(!same(&marked(a), &marked(b)), "{a} {b}");
        }
        assert!(same(&marked("Windows Server 2019"), &marked("Server2019")));
        assert!(same(&marked("Win 10"), &marked("Windows10")));
    }

    #[test]
    fn versions_in_file_names_are_compared() {
        let order = |a: &str, b: &str| {
            let (a, b) = (by_name(a), by_name(b));
            assert!(same(&a, &b), "{a:?}\n{b:?}");
            newer(&a, &b)
        };
        use Ordering::*;
        assert_eq!(order("WeChatSetup_3.9.12.exe", "WeChat_Setup-v4.0.0.exe"), Some(Less));
        assert_eq!(order("python-3.9.10-amd64.exe", "python-3.12.1-amd64 (1).exe"), Some(Less));
        assert_eq!(order("winrar-x64-701.exe", "winrar-x64-620.exe"), Some(Greater));
        assert_eq!(order("7z2301-x64.exe", "7z1900-x64.exe"), Some(Greater));
        assert_eq!(order("QQ_9.9.15_240808_x64_01.exe", "QQ_9.9.9_240422_x64_01.exe"), Some(Greater));
        assert_eq!(order("微信安装包1.2.exe", "微信 1.2.0 最新版.exe"), Some(Equal));
        assert_eq!(order("剪映_5.0.apk", "剪映_5.1.apk"), Some(Less));
        assert_eq!(order("foo.exe", "foo - 副本.exe"), None);
    }

    #[test]
    fn different_kinds_are_not_mixed() {
        for (a, b) in [
            ("SensorWin10_1.0.exe", "SensorWin11_1.1.exe"),
            ("Sensor_x64Setup_1.0.exe", "Sensor_x86Setup_1.1.exe"),
            ("SensorWindows10Setup_1.0.exe", "SensorWindows11Setup_1.1.exe"),
            ("python-3.12.1-amd64.exe", "python-3.12.2.exe"),
            ("Foo-1.0-arm64.exe", "Foo-1.1-x64.exe"),
            ("driver-win7-1.0.exe", "driver-win10-1.1.exe"),
            ("Foo 1.0 portable.exe", "Foo 1.1.exe"),
            ("Foo-1.0.exe", "Foo-1.1.msi"),
            ("setup.exe", "setup (1).exe"),
            ("Setup-1.0.exe", "Installer-2.0.exe"),
            ("相机助手1.0.exe", "相册助手1.1.exe"),
        ] {
            assert!(!same(&by_name(a), &by_name(b)), "{a} {b}");
        }
        assert!(unwanted("unins000.exe") && !unwanted("Install.exe"));
    }

    /// 这几个都是真的安装包里写的
    #[test]
    fn real_world_oddities() {
        let msi = |name: &str, product: &str, version: &str| recognize(name, Some(&w(product, "", version)));
        // 里面的版本号是乱的
        let old = msi("Microsoft.NET.Sdk.iOS.Manifest-6.0.300.15.4.303-x64.msi", "Microsoft.NET.Sdk.iOS.Manifest-6.0.300", "125.191.42208");
        let new = msi("6e010c63a2deb0bfd6117f4ad1c15b7f-x64.msi", "Microsoft.NET.Sdk.iOS.Manifest-10.0.100 (x64)", "26.0.11017");
        assert!(same(&old, &new) && newer(&old, &new) == Some(Ordering::Less) && other_major(&old, &new));
        assert_eq!((old.version.as_str(), new.version.as_str()), ("6.0.300", "10.0.100"));
        // 名字里的数字不是版本；乱起的文件名里的数字也不是
        let net = |name: &str, n: u8| msi(name, &format!("Microsoft.NET.Workload.Mono.Toolchain.net{n}.Manifest-10.0.100"), "81.188.56884");
        assert!(!same(&net("9b2fbdea.msi", 6), &net("aaf052ab.msi", 8)));
        assert_eq!(newer(&net("9b2f3.msi", 6), &net("aa52b1.msi", 6)), Some(Ordering::Equal));
        // 写着两种的是另一种
        let pack = |arch: &str| msi(&format!("dotnet-apphost-pack-6.0.36-win-{arch}.msi"), &format!("Microsoft .NET AppHost Pack - 6.0.36 ({arch})"), "48.144.23141");
        assert!(!same(&pack("x64"), &pack("x64_x86")) && !same(&pack("x64"), &pack("x86")));
        assert!(same(&by_name("Foo-1.0-x86.exe"), &by_name("Foo-1.1.exe")));
    }

    #[test]
    fn what_is_written_inside_counts_first() {
        let a = recognize("下载.exe", Some(&w("某软件 3.2", "某软件 Setup", "3.2.0.0")));
        let b = recognize("a8f3.exe", Some(&w("某软件", "某软件 安装程序", "4.1.0.0")));
        assert!(same(&a, &b) && newer(&a, &b) == Some(Ordering::Less) && other_major(&a, &b));
        assert_eq!((a.name.as_str(), a.version.as_str()), ("某软件 3.2", "3.2.0.0"));
        // 同一套软件里的两个小程序
        let tool = |name: &str| recognize(name, Some(&w("某套件", name, "1.0")));
        assert!(!same(&tool("表格.exe"), &tool("文字.exe")));
        // 文件名一样，里面写的是不同的软件
        let (x, y) = (recognize("tool.exe", Some(&w("甲工具", "", "1.0"))), recognize("tool.exe", Some(&w("乙工具", "", "2.0"))));
        assert!(!same(&x, &y));
        // 打包工具自己的名字不算
        let (x, y) = (recognize("甲.exe", Some(&w("Setup", "Setup", "1.0"))), recognize("乙.exe", Some(&w("Setup", "Setup", "2.0"))));
        assert!(!same(&x, &y));
        // 里面的版本号没变，靠文件名；两边说法相反就不猜
        let v = |name: &str, inside: &str| recognize(name, Some(&w("某软件", "", inside)));
        assert_eq!(newer(&v("某软件1.5.exe", "1.0"), &v("某软件1.6.exe", "1.0")), Some(Ordering::Less));
        assert_eq!(newer(&v("某软件1.5.exe", "2.0"), &v("某软件1.6.exe", "1.0")), None);
        assert!(!other_major(&by_name("winrar-701.exe"), &by_name("winrar-620.exe")));
    }
}
