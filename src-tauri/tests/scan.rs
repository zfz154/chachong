mod common;

use std::fs;
use std::os::windows::fs::OpenOptionsExt;
use std::sync::Arc;
use std::time::Duration;

use chachong_lib::control::{Control, Progress};
use chachong_lib::model::Mode;
use chachong_lib::scan::{check_roots, scan, Failure, Request};
use chachong_lib::view::{self, build, Prefs};
use chachong_lib::winfs::{verbatim, Reason};
use common::*;

#[test]
fn excluded_alias_never_displaces_a_selected_physical_root() {
    use chachong_lib::scan::check_roots_excluding;
    let lab = Lab::new("exclude-before-merge");
    lab.write("real/child/a.dat", b"same");
    lab.write("other/b.dat", b"same");
    lab.write("skip/info", b"unused");
    lab.junction("skip/alias", "real");
    for paths in [["skip/alias", "real"], ["real", "skip/alias"], ["skip/alias", "real/child"]] {
        let roots = vec![lab.path(paths[0]), lab.path(paths[1]), lab.path("other")];
        let exclude = vec![lab.path("skip")];
        let accepted = check_roots_excluding(Mode::Find, &roots, &exclude).unwrap();
        assert_eq!(accepted.len(), 2);
        assert!(!accepted.contains(&lab.path("skip/alias")));
        let req = Request { mode: Mode::Find, roots, exclude, images: false, videos: false, clips: false,
            docs: false, ai: false, songs: false, setups: false };
        let s = scan(&req, &memory(), &Control::default(), &Progress::default()).unwrap();
        assert_eq!(s.roots, accepted);
        assert_eq!(view(&s).groups.len(), 1);
    }
}

#[test]
fn shared_hardlink_does_not_hide_an_independent_copy_in_compare() {
    let lab = Lab::new("compare-shared");
    let file = lab.write("a/x.dat", b"data");
    fs::create_dir(verbatim(&lab.path("b"))).unwrap();
    fs::hard_link(verbatim(&file), verbatim(&lab.path("b/link.dat"))).unwrap();
    let same = lab.compare("a", "b");
    assert_eq!(same.stats.sides.map(|s| s.matched), [1, 1]);
    assert!(view(&same).groups.is_empty());
    lab.write("a/y.dat", b"data");
    for (a, b, saving) in [("a", "b", 0), ("b", "a", 4)] {
        let v = view(&lab.compare(a, b));
        assert_eq!(v.groups.len(), 1);
        let g = &v.groups[0];
        assert_eq!(g.saving, saving);
        assert_eq!(g.items.len(), 2);
        assert_eq!(g.items.iter().map(|i| i.side).sum::<u8>(), 1);
        assert!(g.items.iter().all(|i| !i.tick || i.side == 1 && i.flags & view::FLAG_HARD_LINK == 0));
    }
}

#[test]
fn trash_names_and_portable_configurations_do_not_supply_default_targets() {
    let lab = Lab::new("recycle-extra");
    lab.write("real/work.txt", b"kept");
    for folder in ["@RecycleBin", "RECYCLER", "Recycled", "Trash/files"] {
        lab.write(&format!("{folder}/work.txt"), b"kept");
        assert!(check_roots(Mode::Find, &[lab.path(folder)]).is_err());
    }
    assert_eq!(lab.scan(&["."]).stats.files, 1);
    for (i, name) in ["settings.xml", "storage.dat", "prefs.ini", "settings.json"].iter().enumerate() {
        let base = format!("portable{i}");
        lab.write(&format!("{base}/reader.exe"), b"fixture");
        lab.write(&format!("{base}/{name}"), b"settings");
        lab.write(&format!("{base}/cache/work.txt"), b"kept");
        for root in [&base, &format!("{base}/cache")] {
            let v = view(&lab.compare("real", root));
            assert_eq!(v.groups.len(), 1);
            assert!(v.groups[0].items.iter().all(|i| !i.tick));
        }
    }
    lab.write("downloads/setup.exe", b"unused");
    lab.write("downloads/work.txt", b"kept");
    lab.write("downloads/random.dat", b"random");
    assert!(view(&lab.compare("real", "downloads")).groups[0].items.iter().any(|i| i.tick));
}

#[test]
fn distinct_unicode_roots_are_not_dropped_or_given_the_same_priority() {
    let lab = Lab::new("unicode-roots");
    for (one,two) in [("K", "K"), ("Å", "Å"), ("İ", "i\u{307}")] {
        lab.write(&format!("{one}/original.bin"), b"one");
        lab.write(&format!("{two}/backup.bin"), b"one");
        let a = chachong_lib::winfs::folder_identity(&lab.path(one));
        let b = chachong_lib::winfs::folder_identity(&lab.path(two));
        if a == b { continue; } // 卷本身不区分时仍应视为同一目录
        let s = lab.scan(&[one,two]);
        assert_eq!(s.roots.len(), 2);
        let v = build(&s, &Prefs { priority: vec![lab.path(two)], ..Default::default() });
        assert_eq!(v.groups[0].items.iter().find(|i| i.tick).unwrap().name, "original.bin");
        let r = lab.compare(one,two);
        assert_eq!(view(&r).groups.len(),1);
    }
}

#[test]
fn temporary_aliases_and_portable_data_are_not_preselected() {
    let lab = Lab::new("temporary-alias");
    for (n, suffix) in ["tmp","bak","zip","dat","crdownload"].into_iter().enumerate() {
        lab.write(&format!("copies/{n}.xlsx"), &[n as u8]);
        lab.write(&format!("copies/{n}.{suffix}"), &[n as u8]);
        lab.age(&format!("copies/{n}.{suffix}"),10);
    }
    let v = view(&lab.scan(&["copies"]));
    assert_eq!(v.groups.len(), 5);
    assert!(v.groups.iter().flat_map(|g| &g.items).all(|i| !i.tick));
    lab.write("app/editor.exe", b"placeholder");
    lab.write("app/settings.ini", b"configuration");
    lab.write("app/db/recent.db", b"records");
    lab.write("backup/settings.ini", b"configuration");
    lab.write("backup/recent.db", b"records");
    for root in ["app","app/db"] {
        let v = view(&lab.compare("backup",root));
        assert!(!v.groups.is_empty());
        assert!(v.groups.iter().flat_map(|g| &g.items).all(|i| !i.tick));
    }
    // 有配置文件只影响自动勾选，仍允许查看独立安装包的版本。
    lab.write("app/PowerSetup-1.0.exe", b"inert v1");
    lab.write("app/PowerSetup-1.1.exe", b"inert v2");
    let s = lab.scan(&["app"]);
    assert_eq!(view(&s).setups.len(), 1);
}

#[test]
fn writable_handles_prevent_reusing_the_old_cache() {
    let lab = Lab::new("writer");
    let cache = memory();
    lab.write("a.dat", b"data");
    let b = lab.write("b.dat", b"data");
    let scan_now = || lab.try_scan(Mode::Find, &["."], &cache).unwrap();
    assert_eq!(scan_now().stats.reused, 0);
    assert_eq!(scan_now().stats.reused, 2);
    let _writer = fs::OpenOptions::new().write(true).share_mode(7).open(b).unwrap();
    let current = scan_now();
    assert_eq!((current.stats.reused, current.stats.read_bytes), (1,4));
    assert_eq!(view(&current).groups.len(), 1);
}

#[test]
fn phase_list_only_contains_enabled_and_eligible_inputs() {
    use chachong_lib::control::Phase::*;
    let lab = Lab::new("phase-list");
    lab.write("root/readme.txt", "技术文件".repeat(80).as_bytes());
    lab.write("root/empty.exe", b"");
    lab.write("root/.cache/unused.jpg", b"cache");
    let mut req = Request { roots: vec![lab.path("root")], mode: Mode::Find, exclude: vec![],
        images: true, videos: true, ai: true, docs: true, setups: true, songs: true, clips: true };
    let run = |r: &Request| {
        let p = Progress::default();
        let s = scan(r, &memory(), &Control::default(), &p).unwrap();
        assert_eq!(s.stats.skipped, 0);
        p.view().steps.unwrap()
    };
    assert_eq!(run(&req), [Listing, Documents, Grouping]);
    req.docs = false;
    assert_eq!(run(&req), [Listing, Grouping]);
    lab.write("root/other.dat", b"cache");
    assert_eq!(run(&req), [Listing, Sampling, Grouping]);
}

#[test]
fn selected_root_preserves_trailing_dot_and_space() {
    let lab = Lab::new("literal-roots");
    lab.write("A/original.dat", b"data");
    lab.write("B/outside.dat", b"data");
    for folder in ["B.", "B "] {
        lab.write(&format!("{folder}/inside.dat"), b"data");
        let s = lab.compare("A", folder);
        assert_eq!(s.roots[1], lab.path(folder));
        let g = &view(&s).groups[0];
        assert_eq!(g.items.iter().find(|i| i.tick).unwrap().name, "inside.dat");
    }
}

#[test]
fn project_and_priority_protection_follow_real_ancestors() {
    let lab = Lab::new("real-ancestors");
    lab.write("other/copy.dat", b"same");
    lab.age("other/copy.dat", 10);
    lab.write("actual/assets/file.dat", b"same");
    lab.junction("entry", "actual/assets");
    let s = lab.scan(&["entry", "other"]);
    let p = Prefs { priority: vec![lab.path("actual")], ..Default::default() };
    let v = build(&s, &p);
    assert_eq!(v.groups[0].items.iter().find(|i| i.tick).unwrap().name, "copy.dat");
    lab.write("actual/Cargo.toml", b"test");
    let s = lab.compare("other", "entry");
    assert!(view(&s).groups[0].items.iter().all(|i| !i.tick));
    let roots = check_roots(Mode::Find, &[lab.path("entry"), lab.path("actual")]).unwrap();
    assert_eq!(roots, [lab.path("actual")]);
}

#[test]
fn warm_cache_cannot_confirm_locked_copies_on_either_side() {
    let lab = Lab::new("warm-locked");
    let cache = memory();
    let a = lab.write("A/a.dat", b"data");
    let b = lab.write("B/b.dat", b"data");
    let run = || lab.try_scan(Mode::Compare, &["A", "B"], &cache).unwrap();
    assert_eq!(run().stats.sides[1].matched, 1);
    for path in [a,b] {
        let _held = fs::OpenOptions::new().read(true).share_mode(0).open(path).unwrap();
        let s = run();
        assert_eq!(s.stats.skipped, 1);
        assert_eq!((s.stats.sides[1].matched, s.stats.sides[1].unchecked), (0, 1));
        assert!(view(&s).groups.is_empty());
    }
}

#[test]
fn all_recognized_setup_extensions_are_manual() {
    let lab = Lab::new("setup-manual");
    for ext in ["exe", "msi", "msix", "msixbundle", "appx", "appxbundle", "apk", "xapk"] {
        for side in ["A", "B"] {
            lab.write(&format!("{side}/installer.{ext}"), ext.as_bytes());
        }
    }
    let v = view(&lab.compare("A","B"));
    assert_eq!(v.groups.len(), 8);
    assert!(v.groups.iter().flat_map(|g| &g.items).all(|i| !i.tick));
}

#[test]
fn finds_identical_files_of_every_type() {
    let lab = Lab::new("types");
    let names = [
        "a.txt", "合同.docx", "表格.xlsx", "演示.pptx", "说明.pdf", "照片.jpg", "图.png", "手机.heic", "设计.psd",
        "电影.mp4", "剧集.mkv", "录像.ts", "歌.mp3", "无损.flac", "包.zip", "包.rar", "包.7z", "镜像.iso", "安装.exe",
        "库.apk", "字体.ttf", "图纸.dwg", "数据.db", "脚本.py", "奇怪.zzz", "没有扩展名", "表情😀.txt", "a.b.c.tar.gz",
        "空 格.bin", "UPPER.JPG", "很小.txt", "结尾有点.", "a'b&c%d.txt",
    ];
    for (i, name) in names.iter().enumerate() {
        // 从 1 字节到 3 MB，跨过“整个读”和“抽样”的分界
        let size = [1, 700, 16_000, 131_072, 131_073, 400_000, 3_000_000][i % 7];
        let data = bytes(i as u64, size);
        lab.write(&format!("甲/{name}"), &data);
        lab.write(&format!("乙/{i}/换了名字{i}"), &data);
    }
    lab.write("甲/独一份.txt", &bytes(999, 5000));
    let snap = lab.scan(&["."]);
    let view = view(&snap);
    assert_eq!(view.groups.len(), names.len());
    assert!(view.groups.iter().all(|g| g.items.len() == 2));
    // 这些图片、视频、音乐和文档是乱写的内容，打不开；但内容相同照样找得到
    assert!(snap.skips.iter().all(|s| [Reason::NoPicture, Reason::NoFrames, Reason::NoSound, Reason::NoText].contains(&s.reason)), "{:?}", snap.skips);
    assert_eq!(snap.stats.files, names.len() as u64 * 2 + 1);
}

#[test]
fn lookalikes_are_not_reported() {
    let lab = Lab::new("traps");
    let base = bytes(1, 3_000_000);
    lab.write("原件.mp4", &base);
    // 开头、中间、结尾的抽样位置都一样，只有别处差一个字节
    let mut hidden = base.clone();
    hidden[700_000] ^= 1;
    lab.write("暗中不同.mp4", &hidden);
    let mut start = base.clone();
    start[36..].fill(7);
    lab.write("只有开头36字节一样.mp4", &start);
    let mut unfinished = base.clone();
    unfinished[2_000_000..].fill(0);
    lab.write("没下载完.mp4", &unfinished);
    lab.write("少一个字节.mp4", &base[..base.len() - 1]);
    let mut small = bytes(2, 5000);
    lab.write("小1.txt", &small);
    small[2500] ^= 1;
    lab.write("小2.txt", &small);
    lab.write("空1.txt", b"");
    lab.write("空2.txt", b"");
    assert_eq!(describe(&lab, &view(&lab.scan(&["."]))), Vec::<Vec<String>>::new());
}

#[test]
fn hard_links_and_junctions_are_not_duplicates() {
    let lab = Lab::new("links");
    let data = bytes(3, 200_000);
    let original = lab.write("a/片子.mp4", &data);
    fs::create_dir_all(verbatim(&lab.path("b"))).unwrap();
    fs::hard_link(verbatim(&original), verbatim(&lab.path("b/硬链接.mp4"))).unwrap();
    lab.junction("联接", "a");
    let snap = lab.scan(&["."]);
    assert_eq!(view(&snap).groups.len(), 0);
    assert_eq!(snap.stats.links, 1);

    // 再加一份真正的副本：硬链接只算一份，而且不会被自动勾选
    lab.write("c/真副本.mp4", &data);
    lab.age("c/真副本.mp4", 30);
    let view = view(&lab.scan(&["."]));
    assert_eq!(view.groups.len(), 1);
    assert_eq!(view.groups[0].items.len(), 2);
    assert_eq!(view.groups[0].saving, 200_000);
    assert!(view.groups[0].items.iter().all(|i| !i.tick));
    assert!(view.groups[0].items.iter().any(|i| i.flags & view::FLAG_HARD_LINK != 0));
}

#[test]
fn the_same_folder_through_a_junction_is_counted_once() {
    let lab = Lab::new("alias");
    lab.write("真/片子.mp4", &bytes(4, 300_000));
    lab.write("真/合同.docx", &bytes(5, 3000));
    lab.junction("别名", "真");
    assert_eq!(view(&lab.scan(&["真", "别名"])).groups.len(), 0);
    let same = lab.try_scan(Mode::Compare, &["真", "别名"], &memory()).unwrap_err();
    assert_eq!(same, Failure::Message("两边选的是同一个文件夹".into()));
}

#[test]
fn odd_paths_and_attributes_work() {
    let lab = Lab::new("odd");
    let long = vec!["很长的文件夹名字".repeat(6); 6].join("/");
    let deep = lab.write(&format!("{long}/深处.bin"), &bytes(6, 9000));
    assert!(deep.encode_utf16().count() > 260);
    lab.write("浅处.bin", &bytes(6, 9000));
    // 去掉结尾的点就是旁边另一个文件，两者内容不同，不能认错
    lab.write("成对/名字", &bytes(7, 9001));
    lab.write("成对/名字.", &bytes(8, 9001));
    lab.write("另存/名字", &bytes(8, 9001));
    let readonly = lab.write("只读.txt", &bytes(9, 777));
    let mut p = fs::metadata(&readonly).unwrap().permissions();
    p.set_readonly(true);
    fs::set_permissions(&readonly, p).unwrap();
    lab.write("只读的副本.txt", &bytes(9, 777));
    let hidden = lab.write("隐藏.txt", &bytes(10, 778));
    std::process::Command::new("attrib").args(["+h", "+s", &hidden]).status().unwrap();
    lab.write("隐藏的副本.txt", &bytes(10, 778));

    let groups = describe(&lab, &view(&lab.scan(&["."])));
    assert_eq!(groups.len(), 4, "{groups:?}");
    assert!(groups.iter().any(|g| g.iter().any(|p| p.ends_with("成对/名字.")) && g.iter().any(|p| p.ends_with("另存/名字"))));
}

#[test]
fn busy_and_cloud_only_files_are_listed_as_unchecked() {
    let lab = Lab::new("busy");
    let data = bytes(11, 50_000);
    let busy = lab.write("占用.db", &data);
    lab.write("副本.db", &data);
    let cloud = lab.write("云端.jpg", &bytes(12, 4000));
    lab.write("云端的副本.jpg", &bytes(12, 4000));
    assert!(std::process::Command::new("attrib").args(["+o", &cloud]).status().unwrap().success());
    let _hold = fs::OpenOptions::new().read(true).write(true).share_mode(0).open(&busy).unwrap();
    let snap = lab.scan(&["."]);
    assert_eq!(view(&snap).groups.len(), 0);
    let mut reasons: Vec<_> = snap.skips.iter().map(|s| s.reason).collect();
    reasons.sort_by_key(|r| *r as u8);
    assert_eq!(reasons, [Reason::InUse, Reason::OnlineOnly, Reason::NoPicture]);
}

#[test]
fn identical_folders_are_listed_file_by_file() {
    let lab = Lab::new("folders");
    for side in ["照片", "备份/照片"] {
        lab.write(&format!("{side}/2024/海边.jpg"), &bytes(20, 300_000));
        lab.write(&format!("{side}/2024/山上.jpg"), &bytes(21, 5000));
        lab.write(&format!("{side}/说明.txt"), &bytes(22, 400));
        lab.write(&format!("{side}/空文件.txt"), b"");
        lab.age(&format!("{side}/2024/海边.jpg"), if side == "照片" { 300 } else { 10 });
    }
    lab.write("桌面/海边.jpg", &bytes(20, 300_000));
    let found = describe(&lab, &view(&lab.scan(&["."])));
    assert_eq!(found.len(), 3, "{found:?}");
    assert!(found.contains(&vec!["x 备份/照片/2024/海边.jpg".into(), "x 桌面/海边.jpg".into(), "照片/2024/海边.jpg".into()]), "{found:?}");
    // 列出来的都是文件，没有文件夹
    assert!(found.iter().flatten().all(|p| p.ends_with(".jpg") || p.ends_with(".txt")), "{found:?}");
}

#[test]
fn compare_resolves_an_alias_of_a_nested_directory_in_both_orders() {
    let lab = Lab::new("nested-alias");
    lab.write("A/top.bin", b"same");
    lab.write("A/sub/copy.bin", b"same");
    lab.junction("B", "A/sub");
    for pair in [["A", "B"], ["B", "A"]] {
        let e = lab.try_scan(Mode::Compare, &pair, &memory()).unwrap_err();
        assert!(matches!(e, Failure::Message(s) if s.contains("在另一个里面")));
    }
    let s = lab.scan(&["A", "B"]);
    assert_eq!((s.roots.len(), s.stats.files), (1, 2));
    assert!(lab.exists("A/top.bin") && lab.exists("A/sub/copy.bin"));
}

#[test]
fn exclusions_apply_to_the_actual_target_and_to_children_below_an_alias() {
    let lab = Lab::new("exclude-real");
    for dir in ["files", "files/private", "normal", "#recycle/data"] {
        lab.write(&format!("{dir}/copy.bin"), b"same");
    }
    lab.junction("archive", "#recycle/data");
    lab.junction("alias", "files");
    lab.junction("private-alias", "files/private");
    assert!(check_roots(Mode::Find, &[lab.path("archive")]).is_err());
    for (root, excluded) in [("alias", "files/private"), ("files", "private-alias"), ("private-alias", "files")] {
        let request = Request { mode: Mode::Find, roots: vec![lab.path(root),lab.path("normal")],
            exclude: vec![lab.path(excluded)], images: false, videos: false, clips: false, ai: false,
            docs: false, songs: false, setups: false };
        let s = scan(&request, &memory(), &Control::default(), &Progress::default()).unwrap();
        assert_eq!(s.stats.files, if root == "private-alias" {1} else {2}, "{root}");
        assert_eq!(s.stats.excluded, 1);
    }
}

#[test]
fn side_totals_distinguish_unchecked_empty_and_unavailable_files() {
    let lab = Lab::new("compare-incomplete");
    lab.write("A/a.dat", b"test");
    lab.write("B/b.dat", b"test");
    lab.write("B/empty.dat", b"");
    let offline = lab.write("B/online.dat", b"cloud");
    assert!(std::process::Command::new("attrib").args(["+o", &offline]).status().unwrap().success());
    let locked = lab.write("B/busy.dat", b"test");
    let _lock = fs::OpenOptions::new().read(true).share_mode(0).open(locked).unwrap();
    let s = lab.compare("A", "B");
    let b = s.stats.sides[1];
    assert_eq!((b.files, b.matched, b.unchecked, b.unknown_dirs), (4, 1, 3, 0));
    assert_eq!(s.stats.skipped, 2);
}

#[test]
fn standalone_programs_and_scripts_are_never_ticked() {
    let lab = Lab::new("portable");
    for ext in ["exe", "cmd", "bat", "ps1", "msi"] {
        for i in 1..=2 {
            lab.write(&format!("standalone-{i}.{ext}"), format!("placeholder {ext}").as_bytes());
        }
    }
    let s = lab.scan(&["."]);
    let v = view(&s);
    assert_eq!(v.groups.len(), 5);
    assert!(v.groups.iter().flat_map(|g| &g.items).all(|i| !i.tick && i.flags & view::FLAG_RUNS != 0));
}

#[test]
fn compare_only_reports_what_both_sides_have() {
    let lab = Lab::new("compare");
    lab.write("A/共有.txt", &bytes(40, 5000));
    lab.write("B/子/共有的副本.txt", &bytes(40, 5000));
    lab.write("A/只在A里重复1.txt", &bytes(41, 6000));
    lab.write("A/只在A里重复2.txt", &bytes(41, 6000));
    lab.write("B/只在B.txt", &bytes(42, 7000));
    lab.age("B/子/共有的副本.txt", 100);
    let snap = lab.compare("A", "B");
    assert_eq!(describe(&lab, &view(&snap)), [["A/共有.txt", "x B/子/共有的副本.txt"]]);
    assert_eq!((snap.stats.sides[0].files, snap.stats.sides[0].matched), (3, 1));
    assert_eq!((snap.stats.sides[1].files, snap.stats.sides[1].matched), (2, 1));
    let nested = lab.try_scan(Mode::Compare, &["A", "."], &memory()).unwrap_err();
    assert_eq!(nested, Failure::Message("一个文件夹在另一个里面，没法对比".into()));
}

#[test]
fn defaults_keep_the_oldest_and_spare_programs_and_projects() {
    let lab = Lab::new("defaults");
    let photo = bytes(50, 9000);
    for (path, days) in [("手机/a.jpg", 10), ("相册/a.jpg", 300), ("下载/a (1).jpg", 2)] {
        lab.write(path, &photo);
        lab.age(path, days);
    }
    let icon = bytes(51, 9100);
    for (path, days) in [("项目/图标.png", 900), ("素材/图标.png", 5), ("素材/图标2.png", 3)] {
        lab.write(path, &icon);
        lab.age(path, days);
    }
    lab.write("项目/package.json", b"{}");
    let part = bytes(52, 9200);
    for side in ["软件/主程序", "软件备份/主程序"] {
        lab.write(&format!("{side}/核心.dll"), &part);
    }
    let snap = lab.scan(&["."]);
    let found = describe(&lab, &view(&snap));
    assert!(found.contains(&vec!["x 下载/a (1).jpg".into(), "x 手机/a.jpg".into(), "相册/a.jpg".into()]), "{found:?}");
    assert!(found.contains(&vec!["x 素材/图标2.png".into(), "素材/图标.png".into(), "项目/图标.png".into()]), "{found:?}");
    assert!(found.contains(&vec!["软件/主程序/核心.dll".into(), "软件备份/主程序/核心.dll".into()]), "程序文件不自动勾：{found:?}");

    let prefs = Prefs { priority: vec![lab.path("手机")], ..Default::default() };
    let found = describe(&lab, &build(&snap, &prefs));
    assert!(found.contains(&vec!["x 下载/a (1).jpg".into(), "x 相册/a.jpg".into(), "手机/a.jpg".into()]), "{found:?}");
}

#[test]
fn second_scan_reads_nothing_until_a_file_changes() {
    let lab = Lab::new("cache");
    let cache = memory();
    let data = bytes(60, 2_000_000);
    lab.write("a.mp4", &data);
    lab.write("b.mp4", &data);
    lab.write("c.txt", &bytes(61, 3000));
    lab.write("d.txt", &bytes(61, 3000));
    let first = lab.try_scan(Mode::Find, &["."], &cache).unwrap();
    assert!(first.stats.read_bytes > 4_000_000 && first.stats.reused == 0);
    let second = lab.try_scan(Mode::Find, &["."], &cache).unwrap();
    assert_eq!((second.stats.read_bytes, second.stats.reused), (0, 4));
    assert_eq!(describe(&lab, &view(&first)), describe(&lab, &view(&second)));

    let mut changed = data.clone();
    changed[1_000_000 - 1] ^= 1;
    lab.write("b.mp4", &changed);
    lab.age("b.mp4", 3);
    let third = lab.try_scan(Mode::Find, &["."], &cache).unwrap();
    assert_eq!(view(&third).groups.len(), 1);
    assert_eq!(third.stats.reused, 3);
}

#[test]
fn scan_rejects_recycle_roots_and_respects_excluded_ancestors() {
    let lab = Lab::new("excluded-root");
    for folder in ["#recycle", "#recycle/sub", "ignored", "ignored/sub", "ordinary"] {
        lab.write(&format!("{folder}/file.bin"), b"test data");
    }
    for root in ["#recycle", "#recycle/sub"] {
        assert!(check_roots(Mode::Find, &[lab.path(root)]).unwrap_err().contains("回收站"));
    }
    let mut request = Request { mode: Mode::Find, roots: vec![lab.path("ordinary"), lab.path("ignored/sub")],
        exclude: vec![lab.path("ignored")], images: false, videos: false, clips: false, ai: false,
        docs: false, songs: false, setups: false };
    let run = |r: &Request| scan(r, &memory(), &Control::default(), &Progress::default());
    let s = run(&request).unwrap();
    assert_eq!((s.stats.files, s.stats.excluded), (1, 1));
    assert!(view(&s).groups.is_empty());
    request.mode = Mode::Compare;
    assert!(run(&request).is_err());
    request.mode = Mode::Find;
    request.roots = request.exclude.clone();
    assert!(run(&request).is_err());
}

#[test]
fn cache_detects_a_same_size_rewrite_with_restored_modification_time() {
    let lab = Lab::new("restored-mtime");
    let cache = memory();
    let original = bytes(101, 300_000);
    lab.write("a.bin", &original);
    let path = lab.write("b.bin", &original);
    let stamp = fs::metadata(&path).unwrap().modified().unwrap();
    let run = || lab.try_scan(Mode::Find, &["."], &cache).unwrap();
    assert_eq!(view(&run()).groups.len(), 1);
    assert_eq!(run().stats.reused, 2);
    let mut changed = original.clone();
    changed[80_000] ^= 1;
    lab.write("b.bin", &changed);
    fs::File::options().write(true).open(&path).unwrap().set_modified(stamp).unwrap();
    let s = run();
    assert_eq!(s.stats.reused, 1);
    assert!(view(&s).groups.is_empty());
    let replacement = lab.write("new.bin", &original);
    fs::File::options().write(true).open(&replacement).unwrap().set_modified(stamp).unwrap();
    fs::rename(replacement, path).unwrap();
    assert_eq!(view(&run()).groups.len(), 1);
}

#[test]
fn stopping_keeps_finished_work_and_pausing_really_waits() {
    let lab = Lab::new("stop");
    for i in 0..60 {
        let data = bytes(i / 2, 8_000_000);
        lab.write(&format!("{i}.bin"), &data);
    }
    let cache = Arc::new(memory());
    let run = |ctl: Arc<Control>, prog: Arc<Progress>| {
        let request = Request { mode: Mode::Find, roots: vec![lab.root.clone()], exclude: vec![], images: false, videos: false, clips: false, ai: false, docs: false, songs: false, setups: false };
        let cache = cache.clone();
        std::thread::spawn(move || scan(&request, &cache, &ctl, &prog))
    };
    let (ctl, prog) = (Arc::new(Control::default()), Arc::new(Progress::default()));
    let job = run(ctl.clone(), prog.clone());
    // 八个线程同时在读，读够这么多才保证有文件已经读完
    while prog.view().done_bytes < 160_000_000 {
        assert!(!job.is_finished(), "扫得太快，没赶上暂停");
        std::thread::sleep(Duration::from_millis(1));
    }
    ctl.pause();
    std::thread::sleep(Duration::from_millis(200));
    let frozen = prog.view().done_bytes;
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(prog.view().done_bytes, frozen, "暂停后不该再读");
    ctl.cancel();
    assert_eq!(job.join().unwrap().unwrap_err(), Failure::Cancelled);

    let snap = run(Arc::new(Control::default()), Arc::new(Progress::default())).join().unwrap().unwrap();
    assert_eq!(view(&snap).groups.len(), 30);
    assert!(snap.stats.reused >= 60, "抽样结果应该全部沿用");
    assert!(snap.stats.read_bytes < 480_000_000, "停止前读完的不该重读");
}

#[test]
fn starting_folders_are_checked_and_merged() {
    let lab = Lab::new("roots");
    lab.write("a/b/x.txt", b"x");
    let p = |r: &str| lab.path(r);
    assert_eq!(check_roots(Mode::Find, &[p("a/b"), p("a"), p("A"), p("a\\")]).unwrap(), [p("a")]);
    assert!(check_roots(Mode::Find, &[]).is_err());
    assert!(check_roots(Mode::Find, &[p("不存在")]).unwrap_err().starts_with("打不开这个文件夹"));
    assert!(check_roots(Mode::Find, &[r"C:\Windows\Fonts".into()]).unwrap_err().contains("系统文件夹"));
    assert!(check_roots(Mode::Compare, &[p("a")]).is_err());
}
