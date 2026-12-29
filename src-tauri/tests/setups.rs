//! 新旧安装包：真的写上版本信息再读出来，分得清新旧，不自动勾选，删的时候守规矩。
mod common;

use std::path::Path;

use chachong_lib::control::{Control, Progress};
use chachong_lib::export;
use chachong_lib::remove::{self, Action, Log};
use chachong_lib::view::{build, Age, Item, Level, Prefs, View, Why};
use common::*;
use windows::core::{HSTRING, PCWSTR};
use windows::Win32::System::ApplicationInstallationAndServicing::*;
use windows::Win32::System::LibraryLoader::{BeginUpdateResourceW, EndUpdateResourceW, UpdateResourceW};

/// 版本信息的一个节点：长度、值的长度、类型、名字、值、下级
fn node(name: &str, value: &[u8], words: u16, text: bool, children: &[Vec<u8>]) -> Vec<u8> {
    let pad = |v: &mut Vec<u8>| v.resize(v.len().next_multiple_of(4), 0);
    let mut out = [0, 0].to_vec();
    out.extend(words.to_le_bytes());
    out.extend((text as u16).to_le_bytes());
    out.extend(name.encode_utf16().chain([0]).flat_map(u16::to_le_bytes));
    pad(&mut out);
    out.extend(value);
    for child in children {
        pad(&mut out);
        out.extend(child);
    }
    let len = (out.len() as u16).to_le_bytes();
    out[..2].copy_from_slice(&len);
    out
}

/// 拿系统自带的小程序当壳，换上想要的版本信息
fn exe(lab: &Lab, rel: &str, product: &str, about: &str, version: &str) {
    let shell = std::fs::read(r"C:\Windows\System32\where.exe").unwrap();
    let path = lab.write(rel, &shell);
    let line = |name: &str, value: &str| {
        let wide: Vec<u8> = value.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect();
        node(name, &wide, wide.len() as u16 / 2, true, &[])
    };
    let table = node("080404b0", &[], 0, true, &[line("CompanyName", "测试公司"), line("ProductName", product), line("FileDescription", about), line("ProductVersion", version)]);
    let mut fixed = vec![0u8; 52];
    fixed[..4].copy_from_slice(&0xFEEF_04BDu32.to_le_bytes());
    fixed[4..8].copy_from_slice(&0x1_0000u32.to_le_bytes());
    let language = node("VarFileInfo", &[], 0, true, &[node("Translation", &[0x04, 0x08, 0xB0, 0x04], 4, false, &[])]);
    let data = node("VS_VERSION_INFO", &fixed, 52, false, &[node("StringFileInfo", &[], 0, true, &[table]), language]);
    unsafe {
        let h = BeginUpdateResourceW(&HSTRING::from(&path), true).unwrap();
        UpdateResourceW(h, PCWSTR(16 as _), PCWSTR(1 as _), 0x0804, Some(data.as_ptr().cast()), data.len() as u32).unwrap();
        EndUpdateResourceW(h, false).unwrap();
    }
}

fn msi(lab: &Lab, rel: &str, product: &str, version: &str) {
    let path = lab.write(rel, b"");
    std::fs::remove_file(&path).unwrap();
    unsafe {
        let mut db = MSIHANDLE::default();
        // 3 表示新建
        assert_eq!(MsiOpenDatabaseW(&HSTRING::from(&path), PCWSTR(3 as _), &mut db), 0);
        let run = |sql: &str| {
            let mut view = MSIHANDLE::default();
            assert_eq!(MsiDatabaseOpenViewW(db, &HSTRING::from(sql), &mut view), 0, "{sql}");
            assert_eq!(MsiViewExecute(view, MSIHANDLE::default()), 0, "{sql}");
            MsiCloseHandle(view);
        };
        run("CREATE TABLE `Property` (`Property` CHAR(72) NOT NULL, `Value` LONGCHAR NOT NULL PRIMARY KEY `Property`)");
        for (name, value) in [("ProductName", product), ("ProductVersion", version), ("Manufacturer", "Test Company")] {
            run(&format!("INSERT INTO `Property` (`Property`, `Value`) VALUES ('{name}', '{value}')"));
        }
        assert_eq!(MsiDatabaseCommit(db), 0);
        MsiCloseHandle(db);
    }
}

fn names(v: &View) -> Vec<Vec<String>> {
    let mut out: Vec<Vec<String>> = v.setups.iter().map(|g| g.items.iter().map(|i| i.name.clone()).collect()).collect();
    out.sort();
    out
}

fn item<'a>(v: &'a View, name: &str) -> &'a Item {
    v.setups.iter().flat_map(|g| &g.items).find(|i| i.name == name).unwrap_or_else(|| panic!("没有 {name}：{:?}", names(v)))
}

#[test]
fn package_architecture_and_identity_do_not_depend_on_the_download_name() {
    use std::io::{Cursor, Write};
    let lab = Lab::new("package-ids");
    let package = |file: &str, part: &str, data: &str| {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        zip.start_file(part, zip::write::SimpleFileOptions::default()).unwrap();
        zip.write_all(data.as_bytes()).unwrap();
        lab.write(file, &zip.finish().unwrap().into_inner());
    };
    for (n, (a, b)) in [
        ("ToolkitWin32_4.15.exe", "ToolkitWin64_4.11.exe"),
        ("Toolx64_1.2.exe", "Toolx86_1.1.exe"),
        ("FooArm64_1.0.exe", "Foox64_1.1.exe"),
    ].iter().enumerate() {
        lab.write(a, &bytes(n as u64 + 50, 2100));
        lab.write(b, &bytes(n as u64 + 60, 2100));
    }
    for (file, arch, version) in [("setup.msix", "x64", "1.0.0.0"), ("setup (1).appx", "x64", "1.1.0.0"), ("setup (2).msix", "x86", "1.2.0.0")] {
        package(file, "AppxManifest.xml", &format!(r#"<Package><Identity Name="Acme.Tools" Publisher="CN=Example" Version="{version}" ProcessorArchitecture="{arch}"/></Package>"#));
    }
    for n in [1, 2] {
        package(&format!("bundle-{n}.msixbundle"), "AppxMetadata/AppxBundleManifest.xml",
            &format!(r#"<Bundle><Identity Name="Acme.Tools" Publisher="CN=Example" Version="2.{n}.0.0"/><Packages><Package Type="application" Architecture="x64"/></Packages></Bundle>"#));
        package(&format!("mobile-{n}.apk"), "AndroidManifest.xml",
            &format!(r#"<manifest xmlns:android="http://schemas.android.com/apk/res/android" package="com.acme.app" android:versionName="3.{n}"/>"#));
        package(&format!("export-{n}.xapk"), "manifest.json",
            &format!(r#"{{"version_name":"4.{n}","package_name":"com.acme.app","split_configs":["config.arm64_v8a"]}}"#));
    }
    let v = view(&lab.scan(&["."]));
    assert_eq!(names(&v), [
        ["bundle-2.msixbundle", "bundle-1.msixbundle"], ["export-2.xapk", "export-1.xapk"],
        ["mobile-2.apk", "mobile-1.apk"], ["setup (1).appx", "setup.msix"],
    ]);
    let facts = item(&v, "setup (1).appx").setup.as_ref().unwrap();
    assert_eq!((facts.name.as_str(), facts.version.as_str()), ("Acme.Tools", "1.1.0.0"));
    assert!(v.setups.iter().flat_map(|g| &g.items).all(|i| !i.tick));
}

#[test]
fn android_version_codes_take_precedence_and_msix_resources_stay_separate() {
    use std::io::{Cursor, Write};
    let lab = Lab::new("manifest-version");
    let package = |file: &str, part: &str, data: &str| {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        zip.start_file(part, zip::write::SimpleFileOptions::default()).unwrap();
        zip.write_all(data.as_bytes()).unwrap();
        lab.write(file, &zip.finish().unwrap().into_inner());
    };
    for (n, version, language) in [(100,"1.2.3-rc1","en-US"),(101,"1.2.3","de-DE"),(102,"1.2.3","fr-FR")] {
        package(&format!("{n}.apk"),"AndroidManifest.xml",
            &format!(r#"<manifest xmlns:android="http://schemas.android.com/apk/res/android" package="org.sample" android:versionName="{version}" android:versionCode="{n}"/>"#));
        package(&format!("{language}.msix"),"AppxManifest.xml",
            &format!(r#"<Package><Identity Name="Sample" Version="1.0.0.{n}" Publisher="CN=Test" ResourceId="{language}"/></Package>"#));
    }
    let v = view(&lab.scan(&["."]));
    assert_eq!(v.setups.len(), 1);
    assert_eq!(v.setups[0].items.len(), 3);
    assert!(item(&v, "102.apk").keep);
    for name in ["100.apk", "101.apk"] {
        assert_eq!(item(&v, name).setup.as_ref().unwrap().age, Age::Older);
    }
}

#[test]
fn a_renamed_copy_with_no_version_does_not_hide_an_installer() {
    let lab = Lab::new("renamed-installer");
    lab.write("0.apk", &bytes(0, 700));
    lab.write("Product_2.0.apk", &bytes(0, 700));
    lab.write("Product_2.1.apk", &bytes(1, 800));
    let v = view(&lab.scan(&["."]));
    assert_eq!(v.groups.len(), 1);
    assert_eq!(v.setups.len(), 1);
    assert_eq!(item(&v, "Product_2.0.apk").setup.as_ref().unwrap().version, "2.0");
    assert!(item(&v, "Product_2.1.apk").keep);
}

#[test]
fn a_large_installer_modified_away_from_samples_is_preserved() {
    let lab = Lab::new("full-hash");
    let mut old = bytes(22, 400_000);
    let path = lab.write("地图_5.0.apk", &old);
    lab.write("地图_5.1.apk", &bytes(23, 401_000));
    let snap = lab.scan(&["."]);
    let v = view(&snap);
    assert!(snap.contents.iter().all(|c| !c.sampled));
    let key = item(&v, "地图_5.0.apk").key;
    let plan = remove::plan_similar(&snap, &v.setups, &[key], Action::Delete);
    assert_eq!(plan.keys(), [key]);
    let stamp = std::fs::metadata(&path).unwrap().modified().unwrap();
    old[40_000..140_000].fill(0);
    lab.write("地图_5.0.apk", &old);
    std::fs::File::options().write(true).open(&path).unwrap().set_modified(stamp).unwrap();
    let out = remove::execute(&snap, &plan, &Control::default(), &Progress::default(), &mut Log::open(Path::new(&lab.path("log.csv"))));
    assert_eq!(out.files, 0);
    assert!(out.problems[0].reason.contains("内容和扫描时不一样"));
    assert_eq!(std::fs::read(path).unwrap(), old);
}

#[test]
fn old_and_new_installers_are_told_apart() {
    let lab = Lab::new("setups");
    exe(&lab, "下载/画图助手安装包.exe", "画图助手", "画图助手 安装程序", "2.4.0");
    exe(&lab, "下载/画图助手安装包 (1).exe", "画图助手", "画图助手 安装程序", "2.10.1");
    exe(&lab, "下载/huatu_setup.exe", "画图助手", "画图助手 安装程序", "1.9.0");
    exe(&lab, "下载/画图助手-x64.exe", "画图助手", "画图助手 安装程序", "2.11.0");
    exe(&lab, "下载/别的安装包.exe", "记账助手", "记账助手 安装程序", "3.0");
    msi(&lab, "下载/notes-1.2.msi", "Quick Notes", "1.2.0");
    msi(&lab, "下载/x7.msi", "Quick Notes", "1.3.0");
    lab.write("下载/地图_5.1.apk", &bytes(1, 3000));
    lab.write("下载/地图_5.0.apk", &bytes(2, 3000));
    // 装好的程序里的不算
    exe(&lab, "程序/某程序1.0.exe", "某程序", "某程序", "1.0");
    exe(&lab, "程序/某程序2.0.exe", "某程序", "某程序", "2.0");
    lab.write("程序/core.dll", b"x");

    let mut snap = lab.scan(&["下载", "程序"]);
    let v = view(&snap);
    assert_eq!(names(&v), [
        vec!["x7.msi", "notes-1.2.msi"],
        vec!["地图_5.1.apk", "地图_5.0.apk"],
        vec!["画图助手安装包 (1).exe", "画图助手安装包.exe", "huatu_setup.exe"],
    ]);
    assert!(v.setups.iter().all(|g| g.why == Why::NewestVersion && g.items.iter().all(|i| !i.tick)));
    let (old, older) = (item(&v, "画图助手安装包.exe").setup.clone().unwrap(), item(&v, "huatu_setup.exe").setup.clone().unwrap());
    assert!(old.age == Age::Older && old.version == "2.4.0" && old.name == "画图助手" && !old.major && !old.renamed, "{old:?}");
    assert!(older.age == Age::Older && older.major && older.renamed, "{older:?}");
    // 严格：主版本不同的不列
    let strict = build(&snap, &Prefs { level: Level::Strict, ..Default::default() });
    assert!(strict.setups.iter().flat_map(|g| &g.items).all(|i| i.name != "huatu_setup.exe"));
    // 优先文件夹是同一个时，还是留新的；优先的是旧的，就说另一个更新
    lab.write("留着/地图_4.0.apk", &bytes(4, 3000));
    let more = lab.scan(&["下载", "留着"]);
    let v2 = build(&more, &Prefs { priority: vec![lab.path("留着")], ..Default::default() });
    let map = v2.setups.iter().find(|g| g.items[0].name == "地图_4.0.apk").unwrap();
    assert!(map.why == Why::Priority && map.items[1..].iter().all(|i| i.setup.as_ref().unwrap().age == Age::Newer));
    export::write(Path::new(&lab.path("清单.xlsx")), &snap, &v, &Default::default()).unwrap();

    let mut delete = |keys: &[u32]| {
        let plan = remove::plan_similar(&snap, &v.setups, keys, Action::Delete);
        let out = remove::execute(&snap, &plan, &Control::default(), &Progress::default(), &mut Log::open(&test_log_path(&snap)));
        remove::apply(&mut snap, &out);
        out.files
    };
    assert_eq!(delete(&[item(&v, "x7.msi").key, item(&v, "notes-1.2.msi").key]), 0, "整组都勾，一个都不删");
    assert_eq!(delete(&[item(&v, "画图助手安装包.exe").key, item(&v, "地图_5.0.apk").key]), 2);
    assert!(!lab.exists("下载/画图助手安装包.exe") && !lab.exists("下载/地图_5.0.apk"));
    assert!(lab.exists("下载/画图助手安装包 (1).exe") && lab.exists("下载/huatu_setup.exe") && lab.exists("下载/地图_5.1.apk"));
}
