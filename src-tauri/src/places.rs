//! 哪些文件夹不扫，哪些扫了但不自动勾选。

use std::fs;
use std::os::windows::fs::MetadataExt;

use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::{
    FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads, FOLDERID_Music, FOLDERID_Pictures, FOLDERID_Profile,
    FOLDERID_PublicDesktop, FOLDERID_Videos, SHGetKnownFolderPath, KF_FLAG_DEFAULT,
};

use crate::model::Protect;
use crate::winfs::{is_dir, is_drive_root, join, plain, verbatim};

/// 根目录先按文件句柄解析。只折叠 ASCII 大小写，不把磁盘上独立的 K、K 等合并。
pub fn is_inside(path: &str, folder: &str) -> bool {
    let path = path.trim_end_matches('\\').as_bytes();
    let folder = folder.trim_end_matches('\\').as_bytes();
    path.get(folder.len()) == Some(&b'\\') && path[..folder.len()].eq_ignore_ascii_case(folder)
}

pub fn same_path(a: &str, b: &str) -> bool {
    a.trim_end_matches('\\').eq_ignore_ascii_case(b.trim_end_matches('\\'))
}

fn system_root() -> String {
    std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into())
}

/// Windows 自己的文件夹，永远不扫
pub fn is_system_dir(path: &str) -> bool {
    let root = system_root();
    if same_path(path, &root) || is_inside(path, &root) {
        return true;
    }
    // 其他盘上装着的另一套 Windows
    let mut parts = path.splitn(3, '\\');
    let (drive, first) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    drive.ends_with(':') && first.eq_ignore_ascii_case("windows") && is_dir(&format!(r"{drive}\{first}\System32"))
}

/// 用户设置里要跳过的文件夹，加上系统文件夹和各种回收站
pub struct Exclusions {
    folders: Vec<String>,
}

impl Exclusions {
    pub fn new(folders: impl IntoIterator<Item = String>) -> Self {
        Exclusions { folders: folders.into_iter().collect() }
    }

    /// 起点自身及其所有上级，也必须和遍历子目录时遵守相同的排除规则。
    pub fn skips_root(&self, root: &str) -> bool {
        if self.folders.iter().any(|p| same_path(root, p) || is_inside(root, p)) {
            return true;
        }
        let mut at = root.trim_end_matches('\\');
        while !is_drive_root(at) {
            let Some((parent, name)) = at.rsplit_once('\\') else { break };
            if self.skips_dir(parent, name) {
                return true;
            }
            at = parent;
        }
        false
    }

    pub fn skips_dir(&self, parent: &str, name: &str) -> bool {
        // 回收站要跳过：里面的文件随时会被清空，不能当成“还留着一份”
        const ANYWHERE: &[&str] = &[
            "$recycle.bin",
            "system volume information",
            "#recycle",
            "@recycle",
            "@recyclebin",
            "recycler",
            "recycled",
            "@recently-snapshot",
            "@eadir",
            ".trash",
            ".trashes",
            ".recycle",
        ];
        const AT_ROOT: [&str; 7] =
            ["$winreagent", "$sysreset", "$windows.~bt", "$windows.~ws", "config.msi", "recovery", "windows.old"];
        let lower = name.to_lowercase();
        let trash_files = lower == "files"
            && parent.trim_end_matches('\\').rsplit('\\').next().is_some_and(|s| s.eq_ignore_ascii_case("trash"));
        if ANYWHERE.contains(&lower.as_str()) || lower.starts_with(".trash-") || trash_files {
            return true;
        }
        if is_drive_root(parent) && AT_ROOT.contains(&lower.as_str()) {
            return true;
        }
        let path = join(parent, name);
        is_system_dir(&path) || self.folders.iter().any(|f| same_path(&path, f) || is_inside(&path, f))
    }

    pub fn skips_file(&self, parent: &str, name: &str) -> bool {
        const AT_ROOT: [&str; 5] =
            ["pagefile.sys", "hiberfil.sys", "swapfile.sys", "dumpstack.log", "dumpstack.log.tmp"];
        is_drive_root(parent) && AT_ROOT.contains(&name.to_lowercase().as_str())
    }
}

/// 系统自动生成的小文件：不算重复，也不影响两个文件夹是否相同
pub fn is_junk(name: &str) -> bool {
    ["thumbs.db", "desktop.ini", ".ds_store"].contains(&name.to_lowercase().as_str())
}

pub fn extension(name: &str) -> String {
    match name.rfind('.') {
        Some(dot) if dot > 0 => name[dot + 1..].to_lowercase(),
        _ => String::new(),
    }
}

/// 双击会直接运行的文件：在本软件里不提供“打开”，只能定位
pub fn is_executable(name: &str) -> bool {
    [
        "exe", "com", "bat", "cmd", "ps1", "vbs", "vbe", "js", "jse", "wsf", "wsh", "hta", "msi", "msp", "msix", "appx",
        "scr", "pif", "cpl", "reg", "lnk", "url", "jar", "py", "pyw", "application", "appref-ms", "chm",
        "msixbundle", "appxbundle", "apk", "xapk",
    ]
    .contains(&extension(name).as_str())
}

/// 程序的零件（动态库等），有它就说明这个文件夹属于某个程序
pub fn is_program_part(name: &str) -> bool {
    ["dll", "pyd", "ocx", "sys", "drv", "so", "dylib", "node"].contains(&extension(name).as_str())
}

/// 单独一个安装包不足以保护整个文件夹。程序和配置文件一起出现时按便携软件处理。
#[derive(Default)]
pub struct Portable {
    exe: bool,
    data: bool,
}

impl Portable {
    pub fn observe(&mut self, name: &str) -> bool {
        let ext = extension(name);
        self.exe |= matches!(ext.as_str(), "exe" | "com");
        let config = name.rsplit_once('.').map_or("", |(stem, _)| stem).to_ascii_lowercase();
        self.data |= name.eq_ignore_ascii_case(".env")
            || (matches!(ext.as_str(), "xml" | "dat")
                && matches!(config.as_str(), "settings" | "config" | "options" | "preferences" | "prefs" | "storage" | "userdata" | "user.config"))
            || matches!(ext.as_str(),
            "ini" | "conf" | "cfg" | "config" | "toml" | "json" | "yaml" | "yml" |
            "sqlite" | "sqlite3" | "db" | "psm1" | "psd1");
        self.exe && self.data
    }
}

pub fn is_project_marker(name: &str) -> bool {
    const NAMES: [&str; 19] = [
        "package.json",
        "cargo.toml",
        "pyproject.toml",
        "setup.py",
        "requirements.txt",
        "go.mod",
        "pom.xml",
        "build.gradle",
        "build.gradle.kts",
        "cmakelists.txt",
        "makefile",
        "composer.json",
        "gemfile",
        "pubspec.yaml",
        ".git",
        ".gitignore",
        ".svn",
        ".hg",
        "project.godot",
    ];
    const EXTENSIONS: [&str; 8] = ["sln", "slnx", "csproj", "vbproj", "fsproj", "vcxproj", "xcodeproj", "uproject"];
    NAMES.contains(&name.to_lowercase().as_str()) || EXTENSIONS.contains(&extension(name).as_str())
}

/// 光看名字就能认出来的程序、项目和软件数据文件夹
pub fn protect_by_name(name: &str) -> Option<Protect> {
    let lower = name.to_lowercase();
    match lower.as_str() {
        "program files" | "program files (x86)" | "windowsapps" | "_internal" | "site-packages" => {
            Some(Protect::Program)
        }
        "node_modules" | "venv" | "__pycache__" | "bower_components" => Some(Protect::Project),
        "programdata" | "appdata" | "application data" | "msocache" => Some(Protect::AppData),
        _ if lower.starts_with('.') && lower.len() > 1 => Some(Protect::AppData),
        _ => None,
    }
}

/// 盘符根目录、下载、桌面这些公共位置：散落一个 dll 不代表整个位置都是程序
pub struct SharedPlaces(Vec<String>);

impl SharedPlaces {
    pub fn load() -> Self {
        let ids = [
            &FOLDERID_Profile,
            &FOLDERID_Desktop,
            &FOLDERID_PublicDesktop,
            &FOLDERID_Downloads,
            &FOLDERID_Documents,
            &FOLDERID_Pictures,
            &FOLDERID_Videos,
            &FOLDERID_Music,
        ];
        SharedPlaces(
            ids.iter()
                .filter_map(|id| unsafe {
                    let raw = SHGetKnownFolderPath(*id, KF_FLAG_DEFAULT, None).ok()?;
                    let path = raw.to_string().ok();
                    CoTaskMemFree(Some(raw.0 as *const _));
                    path
                })
                .collect(),
        )
    }

    pub fn contains(&self, path: &str) -> bool {
        is_drive_root(path) || self.0.iter().any(|p| same_path(p, path))
    }
}

/// 只读目录通常只是 Windows 的自定义文件夹标志，只继承隐藏和系统属性。
pub const DIRECTORY_ATTRIBUTES: u32 = 0x2 | 0x4;

/// 扫描和删除复核都汇总全部标记，不能由目录枚举顺序决定保护类型。
pub fn stronger(a: Option<Protect>, b: Option<Protect>) -> Option<Protect> {
    let rank = |p: &Protect| match p {
        Protect::AppData => 4, Protect::Project => 3, Protect::Program => 2, Protect::Portable => 1,
    };
    a.into_iter().chain(b).max_by_key(rank)
}

#[derive(Default)]
pub struct Markers {
    project: bool,
    pub program: bool,
    portable: Portable,
}

impl Markers {
    pub fn observe(&mut self, name: &str, file: bool) {
        self.project |= is_project_marker(name);
        if file {
            self.program |= is_program_part(name);
            self.portable.observe(name);
        }
    }

    pub fn protection(&self) -> Option<Protect> {
        if self.project { Some(Protect::Project) }
        else if self.program { Some(Protect::Program) }
        else if self.portable.exe && self.portable.data { Some(Protect::Portable) }
        else { None }
    }
}

/// 起点自身的名称和属性及上级目录。起点内的标记由清点文件时收集。
pub fn protect_from_above(root: &str, shared: &SharedPlaces) -> (Option<Protect>, u32) {
    if is_drive_root(root) { return (None, 0); }
    let (kind, attrs) = protect_parents(root, shared);
    let own = fs::symlink_metadata(verbatim(root)).map_or(0, |m| m.file_attributes() & DIRECTORY_ATTRIBUTES);
    (stronger(kind, root.rsplit('\\').next().and_then(protect_by_name)), attrs | own)
}

pub fn protect_parents(path: &str, shared: &SharedPlaces) -> (Option<Protect>, u32) {
    let mut at = path;
    let (mut kind, mut attrs) = (None, 0);
    while let Some((parent, _)) = at.rsplit_once('\\') {
        if is_drive_root(parent) { break; }
        at = parent;
        kind = stronger(kind, at.rsplit('\\').next().and_then(protect_by_name));
        if let Ok(meta) = fs::symlink_metadata(verbatim(at)) {
            attrs |= meta.file_attributes() & DIRECTORY_ATTRIBUTES;
        }
        if shared.contains(at) { continue; }
        let Ok(entries) = fs::read_dir(verbatim(at)) else { continue };
        let mut markers = Markers::default();
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            markers.observe(name, entry.file_type().is_ok_and(|t| t.is_file()));
        }
        kind = stronger(kind, markers.protection());
    }
    (kind, attrs)
}

/// 自己存数据的文件夹不扫（里面的数据库一直在变）
pub fn own_folder(path: &std::path::Path) -> String {
    plain(&path.to_string_lossy())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inside_is_by_whole_folder_names() {
        assert!(is_inside(r"D:\照片\2024", r"d:\照片"));
        assert!(is_inside(r"D:\照片", r"D:\"));
        assert!(!is_inside(r"D:\照片2", r"D:\照片"));
        assert!(!is_inside(r"D:\", r"D:\"));
        assert!(same_path(r"D:\A\", r"d:\a"));
    }

    #[test]
    fn system_and_recycle_folders_are_skipped() {
        let rules = Exclusions::new([r"D:\不要扫".to_string()]);
        assert!(rules.skips_dir(r"C:\", "Windows"));
        assert!(rules.skips_dir(r"D:\", "$RECYCLE.BIN"));
        assert!(rules.skips_dir(r"\\nas\照片", "#recycle"));
        assert!(rules.skips_dir(r"D:\", "不要扫"));
        assert!(!rules.skips_dir(r"D:\照片", "Recovery"));
        assert!(!rules.skips_dir(r"D:\照片", "Windows"));
        assert!(rules.skips_file(r"C:\", "pagefile.sys") && !rules.skips_file(r"D:\a", "pagefile.sys"));
    }

    #[test]
    fn program_and_project_folders_are_recognized() {
        assert_eq!(protect_by_name("Program Files"), Some(Protect::Program));
        assert_eq!(protect_by_name("node_modules"), Some(Protect::Project));
        assert_eq!(protect_by_name(".vscode"), Some(Protect::AppData));
        assert_eq!(protect_by_name("照片"), None);
        assert!(is_project_marker("App.csproj") && is_project_marker("package.json") && !is_project_marker("a.jpg"));
        assert!(is_program_part("Qt6Core.DLL") && !is_program_part("说明.txt"));
        assert!(is_executable("安装.EXE") && !is_executable("旅行.mp4"));
    }

    #[test]
    fn downloads_and_drive_roots_are_shared_places() {
        let shared = SharedPlaces::load();
        assert!(shared.contains(r"D:\"));
        assert!(shared.0.len() >= 5, "常用文件夹没有全部取到");
    }
}
