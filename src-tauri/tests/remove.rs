mod common;

use std::fs;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use chachong_lib::control::{Control, Progress};
use chachong_lib::model::{Mode, Snapshot};
use chachong_lib::remove::{self, Action, Log, Outcome};
use chachong_lib::view;
use chachong_lib::winfs::{self, verbatim, DriveKind};
use common::*;

#[test]
fn stale_archive_cannot_silently_fall_back_to_app_data() {
    let lab = Lab::new("stale-archive");
    for file in [".data/cache.bin", "working/data.bin", "archive/original.bin"] {
        lab.write(file, b"original");
    }
    lab.age("archive/original.bin", 10);
    let s = lab.scan(&["."]);
    let v = view(&s);
    let selected: Vec<_> = v.groups[0].items.iter().filter(|x| x.tick).map(|x| x.key).collect();
    assert_eq!(selected, [key(&lab, &s, "working/data.bin")]);
    for action in [Action::Recycle, Action::Delete] {
        let p = remove::plan(&s, &selected, action);
        lab.write("archive/original.bin", b"modified");
        let out = remove::execute(&s, &p, &Control::default(), &Progress::default(), &mut Log::open(Path::new(&lab.path("log.csv"))));
        assert_eq!(out.files, 0);
        assert_eq!(fs::read(lab.path("working/data.bin")).unwrap(), b"original");
        lab.write("archive/original.bin", b"original");
    }
}

#[test]
fn changed_guard_type_and_new_read_only_attribute_invalidate_confirmation() {
    for project in [false, true] {
        let lab = Lab::new("protection-change");
        lab.write("a/archive.bin", b"data");
        let target = lab.write("b/current.bin", b"data");
        if project {
            lab.write("b/app.exe", b"fixture");
            lab.write("b/settings.xml", b"configuration");
        }
        let s = lab.compare("a", "b");
        let selected = key(&lab, &s, "b/current.bin");
        let p = remove::plan(&s, &[selected], Action::Delete);
        assert_eq!(p.keys(), [selected]);
        if project {
            lab.write("b/Cargo.toml", b"[workspace]");
        } else {
            let mut permissions = fs::metadata(&target).unwrap().permissions();
            permissions.set_readonly(true);
            fs::set_permissions(&target, permissions).unwrap();
        }
        let out = remove::execute(&s, &p, &Control::default(), &Progress::default(), &mut Log::open(Path::new(&lab.path("log.csv"))));
        assert_eq!(out.files, 0);
        assert!(out.problems[0].reason.contains("重新扫描"));
        assert!(lab.exists("b/current.bin"));
        assert!(view(&lab.compare("a", "b")).groups[0].items.iter().all(|x| !x.tick));
    }
}

#[test]
fn attached_data_uses_actual_stream_access_and_bytes() {
    for (n, data) in [("Annotation", "memo"), ("Annotation", "diff"), ("Foreign", "memo")] {
        let lab = Lab::new("stream-case");
        for name in ["a/one.bin", "b/two.bin"] { lab.write(name, b"payload"); }
        lab.write(&format!("a/one.bin:{n}"), data.as_bytes());
        lab.write("b/two.bin:annotation", b"memo");
        let mut s = lab.compare("a", "b");
        let readable = fs::read(lab.path("a/one.bin:annotation")).is_ok_and(|b| b == b"memo");
        let out = run(&lab, &mut s, &["b/two.bin"], Action::Delete);
        assert_eq!(out.files, readable as u64);
        assert_eq!(lab.exists("b/two.bin"), !readable);
        assert_eq!(fs::read(lab.path(&format!("a/one.bin:{n}"))).unwrap(), data.as_bytes());
    }
}

#[test]
fn last_copy_warning_is_per_file_even_when_main_bytes_match() {
    for marked in ["a.jpg", "b.jpg"] {
        let lab = Lab::new("per-target-backup");
        let photo = jpg(5, 600, 450);
        for name in ["a.jpg", "b.jpg", "c.jpg"] { lab.write(name, &photo); }
        lab.write("large.jpg", &jpg(5, 1200, 900));
        lab.write(&format!("{marked}:label"), b"memo");
        lab.write("large.jpg:label", b"memo");
        let s = lab.scan(&["."]);
        let v = view(&s);
        let ids = [key(&lab, &s, "a.jpg"), key(&lab, &s, "b.jpg")];
        for action in [Action::Delete, Action::Recycle] {
            let p = remove::plan_similar(&s, &v.images, &ids, action);
            assert_eq!(p.keys().len(), 2);
            assert_eq!(p.last_copies(&s), [key(&lab, &s, marked)]);
        }
    }
}

#[test]
fn export_replaces_a_single_name_and_never_truncates_a_linked_workbook() {
    let lab = Lab::new("export-linked");
    let first = lab.write("original.xlsx", b"original bytes");
    let report = lab.path("report.xlsx");
    fs::hard_link(&first, &report).unwrap();
    let s = lab.scan(&["."]);
    let write = || chachong_lib::export::write(Path::new(&report), &s, &view(&s), &Default::default());
    let lock = fs::OpenOptions::new().read(true).share_mode(0).open(&report).unwrap();
    assert!(write().is_err());
    drop(lock);
    assert_eq!(fs::read(&report).unwrap(), b"original bytes");
    write().unwrap();
    assert!(fs::read(&report).unwrap().starts_with(b"PK"));
    assert_eq!(fs::read(&first).unwrap(), b"original bytes");
}

/// 按“相对路径”找到要勾的那一项
fn key(lab: &Lab, snap: &Snapshot, rel: &str) -> u32 {
    let path = lab.path(rel);
    (0..snap.files.len() as u32).find(|&i| snap.file_path(i) == path).unwrap_or_else(|| panic!("没有 {rel}"))
}

fn run(lab: &Lab, snap: &mut Snapshot, rels: &[&str], action: Action) -> Outcome {
    let keys: Vec<u32> = rels.iter().map(|r| key(lab, snap, r)).collect();
    run_keys(lab, snap, &keys, action)
}

fn run_keys(lab: &Lab, snap: &mut Snapshot, keys: &[u32], action: Action) -> Outcome {
    let plan = remove::plan(snap, keys, action);
    let mut log = Log::open(Path::new(&lab.path("记录.csv")));
    let out = remove::execute(snap, &plan, &Control::default(), &Progress::default(), &mut log);
    remove::apply(snap, &out);
    out
}

fn reasons(out: &Outcome) -> Vec<&str> {
    out.problems.iter().map(|p| p.reason.as_str()).collect()
}

/// 把测试放进回收站的东西清掉（只清自己这几个）
fn empty_own(out: &Outcome) {
    for place in &out.in_bin {
        let path = PathBuf::from(place);
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("$R") && place.contains("$Recycle.Bin"), "{place}");
        fs::remove_file(&path).unwrap();
        fs::remove_file(path.with_file_name(name.replacen("$R", "$I", 1))).unwrap();
    }
}

#[test]
fn permanent_delete_removes_only_the_ticked_copy_and_logs_it() {
    let lab = Lab::new("delete");
    for name in ["原件.mp4", "副本1.mp4", "副本2.mp4"] {
        lab.write(name, &bytes(1, 300_000));
    }
    let mut snap = lab.scan(&["."]);
    let out = run(&lab, &mut snap, &["副本1.mp4"], Action::Delete);
    assert_eq!((out.files, out.bytes, out.problems.len()), (1, 300_000, 0));
    assert!(lab.exists("原件.mp4") && !lab.exists("副本1.mp4") && lab.exists("副本2.mp4"));
    let log = fs::read_to_string(lab.path("记录.csv")).unwrap();
    assert!(log.starts_with('\u{feff}') && log.contains("永久删除") && log.contains("副本1.mp4") && log.lines().count() == 2);
    // 结果列表跟着更新，不用重新扫描
    assert_eq!(view(&snap).groups[0].items.len(), 2);
    let out = run(&lab, &mut snap, &["副本2.mp4"], Action::Delete);
    assert_eq!(out.files, 1);
    assert!(view(&snap).groups.is_empty() && lab.exists("原件.mp4"));
}

#[test]
fn recycle_bin_really_receives_files() {
    let lab = Lab::new("recycle");
    lab.write("留/旅行.mp4", &bytes(2, 200_000));
    lab.write("删/旅行 (1).mp4", &bytes(2, 200_000));
    let mut snap = lab.scan(&["."]);
    let out = run(&lab, &mut snap, &["删/旅行 (1).mp4"], Action::Recycle);
    assert_eq!((out.files, out.in_bin.len()), (1, 1), "{:?}", out.problems);
    assert!(!lab.exists("删/旅行 (1).mp4") && lab.exists("留/旅行.mp4"));
    // 内容完整地躺在回收站里
    assert_eq!(fs::read(&out.in_bin[0]).unwrap(), bytes(2, 200_000));
    empty_own(&out);
}

#[test]
fn the_last_copy_is_never_removed() {
    let lab = Lab::new("last");
    for name in ["a.txt", "b.txt", "c.txt"] {
        lab.write(name, &bytes(5, 4000));
    }
    for name in ["d.txt", "e.txt"] {
        lab.write(name, &bytes(6, 4000));
    }
    let mut snap = lab.scan(&["."]);
    for action in [Action::Delete, Action::Recycle] {
        let out = run(&lab, &mut snap, &["a.txt", "b.txt", "c.txt"], action);
        assert_eq!((out.files, out.problems.len()), (0, 3));
        assert!(reasons(&out)[0].contains("至少要留一份"));
    }
    // 别的组照常处理
    let out = run(&lab, &mut snap, &["a.txt", "b.txt", "c.txt", "e.txt"], Action::Delete);
    assert_eq!(out.files, 1);
    assert!(["a.txt", "b.txt", "c.txt", "d.txt"].iter().all(|f| lab.exists(f)));
}

#[test]
fn ntfs_attributes_do_not_disappear_with_the_main_stream() {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::System::IO::IO_STATUS_BLOCK;
    #[link(name = "ntdll")]
    extern "system" {
        fn NtSetEaFile(handle: std::os::windows::io::RawHandle, status: *mut IO_STATUS_BLOCK, data: *const u8, length: u32) -> i32;
    }
    let lab = Lab::new("extended-attribute");
    lab.write("A/a.dat", b"main data");
    let b = lab.write("B/b.dat", b"main data");
    let s = lab.compare("A", "B");
    let p = remove::plan(&s,&[key(&lab,&s,"B/b.dat")],Action::Delete);
    assert_eq!(p.summary.files,1);
    {
        let file = fs::OpenOptions::new().write(true).open(&b).unwrap();
        let mut status = IO_STATUS_BLOCK::default();
        // 一项自造的 FILE_FULL_EA_INFORMATION，属性名 TEST，值为 note。
        let ea = b"\0\0\0\0\0\x04\x04\0TEST\0note";
        let rc = unsafe { NtSetEaFile(file.as_raw_handle(), &mut status, ea.as_ptr(), ea.len() as u32) };
        assert_eq!(rc,0);
    }
    let out = remove::execute(&s,&p,&Control::default(),&Progress::default(),&mut Log::open(Path::new(&lab.path("test.csv"))));
    assert!(out.files == 0 && lab.exists("B/b.dat"));
    let s = lab.compare("A", "B");
    assert_eq!(s.stats.sides[1].streams,1);
    assert!(view(&s).groups[0].items.iter().all(|i| !i.tick));
    for action in [Action::Delete,Action::Recycle] {
        assert!(remove::plan(&s,&[key(&lab,&s,"B/b.dat")],action).is_empty());
    }
}

#[test]
fn stale_backup_is_warned_at_confirmation_and_guarded_afterwards() {
    let lab = Lab::new("last-copy");
    let photo=jpg(5,600,450);
    let a=lab.write("current.jpg",&photo);
    let b=lab.write("backup.jpg",&photo);
    lab.write("large.jpg",&jpg(5,1200,900));
    let s=lab.scan(&["."]);
    let v=view(&s);
    let chosen=key(&lab,&s,"current.jpg");
    let prepare=|action| remove::plan_similar(&s,&v.images,&[chosen],action);
    for action in [Action::Recycle,Action::Delete] {
        let p=prepare(action);
        assert_eq!(p.keys(),[chosen]);
        assert!(p.last_copies(&s).is_empty());
        let mut wrong=photo.clone();
        wrong[100]^=1;
        fs::write(&b,&wrong).unwrap();
        let new_plan=prepare(action);
        assert_eq!(new_plan.last_copies(&s),[chosen]);
        let out=remove::execute(&s,&p,&Control::default(),&Progress::default(),&mut Log::open(Path::new(&lab.path("test.csv"))));
        assert_eq!(out.files,0);
        assert!(out.problems[0].reason.contains("最后一份"));
        assert_eq!(fs::read(&a).unwrap(),photo);
        fs::write(&b,&photo).unwrap();
    }
}

#[test]
fn resumed_exclusion_is_checked_before_planning_and_before_deleting() {
    use chachong_lib::scan::{scan,Request};
    let lab=Lab::new("restored-exclusion");
    lab.write("A/file.bin",b"data");
    lab.write("B/file.bin",b"data");
    let req=Request { mode:Mode::Compare, roots:vec![lab.path("A"),lab.path("B")],exclude:vec![lab.path("skip")],
        images:false,videos:false,docs:false,clips:false,songs:false,ai:false,setups:false };
    let s=scan(&req,&memory(),&Control::default(),&Progress::default()).unwrap();
    let id=key(&lab,&s,"B/file.bin");
    let p=remove::plan(&s,&[id],Action::Delete);
    assert_eq!(p.keys(),[id]);
    lab.junction("skip","B");
    assert!(remove::plan(&s,&[id],Action::Delete).is_empty());
    let out=remove::execute(&s,&p,&Control::default(),&Progress::default(),&mut Log::open(Path::new(&lab.path("test.csv"))));
    assert_eq!(out.files,0);
    assert!(out.problems[0].reason.contains("排除"));
    assert!(lab.exists("B/file.bin"));
}

#[test]
fn another_keeper_can_cover_the_named_stream_and_totals_follow_deletion() {
    let lab=Lab::new("second-stream-copy");
    for (name, note) in [("A/1.dat","different"),("A/2.dat","same"),("B/3.dat","same")] {
        let p=lab.write(name,b"data");
        fs::write(verbatim(&format!("{p}:annotation")),note).unwrap();
    }
    let mut s=lab.compare("A","B");
    let out=run(&lab,&mut s,&["B/3.dat"],Action::Delete);
    assert_eq!(out.files,1,"{out:?}");
    assert_eq!(fs::read(verbatim(&lab.path("A/2.dat:annotation"))).unwrap(),b"same");
    assert_eq!((s.stats.files,s.stats.bytes,s.stats.removed),(2,8,1));
    assert_eq!(s.stats.sides[1].files,0);
    assert!(s.stats.sides.iter().all(|side|side.matched==0 && side.streams==0));
    remove::apply(&mut s,&out);
    assert_eq!(s.stats.removed,1);
}

#[test]
fn media_backups_are_not_similar_targets_and_last_copies_are_reported() {
    let lab = Lab::new("mixed-alias");
    let data = jpg(4, 480, 360);
    for name in ["one.jpg", "copy.jpg", "one.bak", "cache.dat"] {
        lab.write(name, &data);
    }
    lab.write("other.jpg", &jpg(4, 800, 600));
    let s = lab.scan(&["."]);
    let v = view(&s);
    assert_eq!(v.groups[0].items.len(), 4);
    assert!(v.groups[0].items.iter().all(|i| !i.tick));
    let items = &v.images[0].items;
    assert_eq!(items.len(), 3);
    assert!(items.iter().all(|i| !i.tick && i.name.ends_with(".jpg")));
    let keys: Vec<_> = s.files.iter().enumerate().map(|(k, _)| k as u32).collect();
    let other = key(&lab, &s, "other.jpg");
    let requested: Vec<_> = keys.into_iter().filter(|&k| k != other).collect();
    let p = remove::plan_similar(&s, &v.images, &requested, Action::Delete);
    assert_eq!(p.keys().len(), 2);
    assert!(p.last_copies(&s).is_empty());
    let p = remove::plan_similar(&s, &v.images, &[other], Action::Recycle);
    assert_eq!(p.last_copies(&s), [other]);
}

#[test]
fn replacement_new_link_or_project_after_confirmation_is_left_untouched() {
    for change in ["replacement", "new-link", "new-project"] {
        let lab = Lab::new(change);
        lab.write("A/a.dat", b"same");
        let b = lab.write("B/b.dat", b"same");
        let s = lab.compare("A", "B");
        let id = key(&lab, &s, "B/b.dat");
        let plans = [Action::Delete, Action::Recycle].map(|action| remove::plan(&s, &[id], action));
        match change {
            "replacement" => {
                fs::rename(&b, lab.path("old.dat")).unwrap();
                lab.write("B/b.dat", b"same");
            }
            "new-link" => fs::hard_link(&b, lab.path("link.dat")).unwrap(),
            _ => { lab.write("B/Cargo.toml", b"[package]"); }
        }
        for p in plans {
            assert_eq!(p.summary.files, 1);
            let mut log = Log::open(Path::new(&lab.path("test.csv")));
            let out = remove::execute(&s, &p, &Control::default(), &Progress::default(), &mut log);
            assert_eq!(out.files, 0, "{change}: {out:?}");
            assert_eq!(out.problems.len(), 1);
            assert!(lab.exists("B/b.dat") && lab.exists("A/a.dat"));
        }
    }
}

#[test]
fn data_streams_must_have_an_intact_counterpart() {
    let lab = Lab::new("ads");
    let a = lab.write("A/file.bin", b"same");
    let b = lab.write("B/file.bin", b"same");
    let note = |p: &str| verbatim(&format!("{p}:annotation"));
    fs::write(note(&b), b"unique").unwrap();
    let mut s = lab.compare("A", "B");
    assert_eq!((s.stats.sides[0].streams, s.stats.sides[1].streams), (0, 1));
    let shown = view(&s);
    assert!(shown.groups[0].items.iter().all(|i| !i.tick));
    let victim = key(&lab, &s, "B/file.bin");
    for action in [Action::Delete, Action::Recycle] {
        let p = remove::plan(&s, &[victim], action);
        assert!(p.is_empty() && p.summary.blocked[0].reason.contains("附加数据"));
    }
    fs::write(note(&a), b"change").unwrap();
    s = lab.compare("A", "B");
    let out = run(&lab, &mut s, &["B/file.bin"], Action::Delete);
    assert!(out.files == 0 && out.problems[0].reason.contains("附加数据"), "{out:?}");
    assert_eq!(fs::read(note(&b)).unwrap(), b"unique");
    fs::write(note(&a), b"unique").unwrap();
    s = lab.compare("A", "B");
    let out = run(&lab, &mut s, &["B/file.bin"], Action::Delete);
    assert_eq!(out.files, 1, "{out:?}");
    assert_eq!(fs::read(note(&a)).unwrap(), b"unique");
}

#[test]
fn a_stream_added_after_confirmation_is_protected() {
    let lab = Lab::new("new-ads");
    lab.write("A/file.bin", b"same");
    let b = lab.write("B/file.bin", b"same");
    let s = lab.compare("A", "B");
    let p = remove::plan(&s, &[key(&lab, &s, "B/file.bin")], Action::Delete);
    assert!(!p.is_empty());
    fs::write(verbatim(&format!("{b}:note")), b"added").unwrap();
    let out = remove::execute(&s, &p, &Control::default(), &Progress::default(), &mut Log::open(Path::new(&lab.path("log.csv"))));
    assert_eq!(out.files, 0);
    assert_eq!(fs::read(verbatim(&format!("{b}:note"))).unwrap(), b"added");
}

#[test]
fn moving_a_root_to_a_different_directory_invalidates_the_target() {
    let lab = Lab::new("changed-root");
    lab.write("A/original.bin", b"same");
    lab.write("A/sub/copy.bin", b"same");
    lab.write("B/copy.bin", b"same");
    let s = lab.compare("A", "B");
    let plan = remove::plan(&s, &[key(&lab, &s, "B/copy.bin")], Action::Delete);
    fs::rename(lab.path("B"), lab.path("B-old")).unwrap();
    lab.junction("B", "A/sub");
    let out = remove::execute(&s, &plan, &Control::default(), &Progress::default(), &mut Log::open(Path::new(&lab.path("log.csv"))));
    assert_eq!(out.files, 0);
    assert!(lab.exists("A/sub/copy.bin") && lab.exists("B-old/copy.bin"));
}

#[test]
fn comparing_never_deletes_side_a_or_uses_b_instead_of_a() {
    let lab = Lab::new("compare-safety");
    for name in ["A/original.bin", "B/first.bin", "B/second.bin"] {
        lab.write(name, &bytes(71, 150_000));
    }
    let mut snap = lab.compare("A", "B");
    let out = run(&lab, &mut snap, &["A/original.bin"], Action::Delete);
    assert_eq!(out.files, 0);
    assert!(lab.exists("A/original.bin") && out.problems[0].reason.contains("A 是保留"));
    lab.write("A/original.bin", &bytes(72, 150_000));
    let out = run(&lab, &mut snap, &["B/first.bin"], Action::Delete);
    assert_eq!(out.files, 0);
    assert!(lab.exists("B/first.bin") && lab.exists("B/second.bin"));
}

#[test]
fn indirect_matches_cannot_replace_the_real_keeper() {
    let lab = Lab::new("direct-only");
    let a = "本工程范围包含变电站二次设备和监控系统。施工前应核对间隔名称、端子编号及现有图纸，核对完成后交付项目负责人签字。站内设备按运行要求逐项核查，记录提交甲方。";
    let c = "学校图书馆将在六月中旬举办文学作品交流会。参加活动的读者应在开场前十分钟入座，并将个人借阅证放在指定位置，夏季假期的开放安排请关注学校另行发布的通知。";
    lab.write("A.txt", a.as_bytes());
    lab.write("B.txt", format!("{a}\n{c}").as_bytes());
    lab.write("C.txt", c.as_bytes());
    let snap = lab.scan(&["."]);
    let v = view(&snap);
    assert_eq!(snap.pairs.len(), 2);
    assert_eq!(v.docs[0].items[0].name, "B.txt");
    let (b, c) = (key(&lab, &snap, "B.txt"), key(&lab, &snap, "C.txt"));
    let plan = remove::plan_similar(&snap, &v.docs, &[b, c], Action::Delete);
    assert_eq!(plan.keys(), [b]);
    assert_eq!(plan.summary.blocked[0].path, lab.path("C.txt"));
    let only_c = remove::plan_similar(&snap, &v.docs, &[c], Action::Delete);
    let mut log = Log::open(Path::new(&lab.path("log.csv")));
    fs::rename(lab.path("B.txt"), lab.path("moved.txt")).unwrap();
    let execute = |p: &remove::Plan, log: &mut Log| remove::execute(&snap, p, &Control::default(), &Progress::default(), log);
    assert_eq!(execute(&only_c, &mut log).files, 0, "不能换用无关的 A 来删 C");
    fs::rename(lab.path("moved.txt"), lab.path("B.txt")).unwrap();
    assert_eq!(execute(&plan, &mut log).files, 1);
    assert!(lab.exists("A.txt") && !lab.exists("B.txt") && lab.exists("C.txt"));
}

#[test]
fn a_lower_scoring_pair_cannot_vouch_at_a_stricter_level() {
    let lab = Lab::new("score-boundary");
    for (name, width) in [("center.jpg", 640), ("left.jpg", 400), ("right.jpg", 320)] {
        lab.write(name, &jpg(5, width, width * 3 / 4));
    }
    let mut snap = lab.scan(&["."]);
    let center = key(&lab, &snap, "center.jpg");
    let right = key(&lab, &snap, "right.jpg");
    let main = snap.files[center as usize].content;
    assert_eq!(snap.pairs.len(), 3);
    for p in &mut snap.pairs {
        p.score = if p.a == main || p.b == main { 99.0 } else { 88.0 };
    }
    let strict = view::build(&snap, &view::Prefs { level: view::Level::Strict, ..Default::default() });
    let keys = [center, right];
    assert_eq!(remove::plan_similar(&snap, &strict.images, &keys, Action::Delete).keys(), [center]);
    assert_eq!(remove::plan_similar(&snap, &view(&snap).images, &keys, Action::Delete).keys().len(), 2);
}

#[test]
fn anything_changed_since_the_scan_is_left_alone() {
    let lab = Lab::new("changed");
    let pair = |n: u64| {
        lab.write(&format!("{n}/留.bin"), &bytes(100 + n, 300_000));
        lab.write(&format!("{n}/删.bin"), &bytes(100 + n, 300_000));
    };
    (0..6).for_each(pair);
    let mut snap = lab.scan(&["."]);
    let mut other = bytes(100, 300_000);
    other[150_123] ^= 1;
    // 0：要删的那份改了一个字节，连修改时间都改回去；1：要留的那份改了；2：要留的没了；3：要删的没了
    let stamp = fs::metadata(lab.path("0/删.bin")).unwrap().modified().unwrap();
    lab.write("0/删.bin", &other);
    fs::OpenOptions::new().write(true).open(lab.path("0/删.bin")).unwrap().set_modified(stamp).unwrap();
    lab.write("1/留.bin", &bytes(777, 300_000));
    fs::remove_file(lab.path("2/留.bin")).unwrap();
    fs::remove_file(lab.path("3/删.bin")).unwrap();
    // 4：要删的换成了指向要留那份的硬链接；5：要删的被别的程序占着
    fs::remove_file(lab.path("4/删.bin")).unwrap();
    fs::hard_link(lab.path("4/留.bin"), lab.path("4/删.bin")).unwrap();
    let hold = fs::OpenOptions::new().read(true).write(true).share_mode(3).open(lab.path("5/删.bin")).unwrap();

    let rels: Vec<String> = (0..6).map(|n| format!("{n}/删.bin")).collect();
    let out = run(&lab, &mut snap, &rels.iter().map(String::as_str).collect::<Vec<_>>(), Action::Delete);
    assert_eq!(out.files, 0, "一个都不该删");
    let why = reasons(&out);
    for part in ["内容和扫描时不一样", "没找到可以留下的另一份", "文件已经不在了", "其实是同一个文件", "正在被其他程序使用"] {
        assert!(why.iter().any(|w| w.contains(part)), "缺少“{part}”：{why:?}");
    }
    drop(hold);
    for n in [0, 1, 2, 4, 5] {
        assert!(lab.exists(&format!("{n}/删.bin")), "{n}");
    }
}

#[test]
fn another_intact_copy_steps_in_when_the_first_is_damaged() {
    let lab = Lab::new("standin");
    for name in ["1.bin", "2.bin", "3.bin"] {
        lab.write(name, &bytes(7, 150_000));
    }
    let mut snap = lab.scan(&["."]);
    lab.write("1.bin", b"\xe5\x9d\x8f\xe4\xba\x86");
    let out = run(&lab, &mut snap, &["3.bin"], Action::Delete);
    assert_eq!(out.files, 1, "{:?}", out.problems);
    assert!(lab.exists("2.bin") && !lab.exists("3.bin"));
}

#[test]
fn awkward_names_delete_exactly_the_right_file() {
    let lab = Lab::new("names");
    let long = vec!["很长的文件夹名字".repeat(6); 6].join("/");
    lab.write(&format!("{long}/深处.bin"), &bytes(8, 9000));
    lab.write("浅处.bin", &bytes(8, 9000));
    lab.write("成对/名字", &bytes(9, 9001));
    lab.write("成对/名字.", &bytes(10, 9001));
    lab.write("另存/名字", &bytes(10, 9001));
    let readonly = lab.write("只读.txt", &bytes(11, 777));
    lab.write("只读的原件.txt", &bytes(11, 777));
    let mut p = fs::metadata(&readonly).unwrap().permissions();
    p.set_readonly(true);
    fs::set_permissions(&readonly, p).unwrap();
    let mut snap = lab.scan(&["."]);

    // 回收站处理不了的名字：明说，不动它
    let long_file = format!("{long}/深处.bin");
    let out = run(&lab, &mut snap, &[&long_file, "成对/名字."], Action::Recycle);
    assert_eq!((out.files, out.problems.len()), (0, 2));
    assert!(reasons(&out).iter().all(|r| r.contains("回收站放不了")));
    assert!(lab.exists(&long_file) && lab.exists("成对/名字."));

    let out = run(&lab, &mut snap, &[&long_file, "成对/名字.", "只读.txt"], Action::Delete);
    assert_eq!(out.files, 3, "{:?}", out.problems);
    assert!(!lab.exists("成对/名字.") && lab.exists("成对/名字"), "旁边那个名字相近的文件不能受影响");
    assert_eq!(fs::read(lab.path("成对/名字")).unwrap(), bytes(9, 9001));
    assert!(!lab.exists(&long_file) && !lab.exists("只读.txt") && lab.exists("浅处.bin"));
}

#[test]
fn only_files_are_deleted_never_folders() {
    let lab = Lab::new("folder");
    for side in ["照片", "备份"] {
        for i in 0..5 {
            lab.write(&format!("{side}/{}/{i}.jpg", i % 2), &bytes(200 + i, 4000 + i as usize));
        }
        lab.write(&format!("{side}/空.txt"), b"");
    }
    let mut snap = lab.scan(&["."]);
    let rels: Vec<String> = (0..5).map(|i| format!("备份/{}/{i}.jpg", i % 2)).collect();
    let out = run(&lab, &mut snap, &rels.iter().map(String::as_str).collect::<Vec<_>>(), Action::Delete);
    assert_eq!(out.files, 5, "{:?}", out.problems);
    assert!((0..5).all(|i| lab.exists(&format!("照片/{}/{i}.jpg", i % 2)) && !lab.exists(&format!("备份/{}/{i}.jpg", i % 2))));
    // 文件夹和空文件原样留着
    assert!(lab.exists("备份/0") && lab.exists("备份/1") && lab.exists("备份/空.txt"));
    assert!(view(&snap).groups.is_empty());
}

#[test]
fn stopping_leaves_the_rest_untouched() {
    let lab = Lab::new("cancel");
    for i in 0..4 {
        lab.write(&format!("{i}/a"), &bytes(300 + i, 50_000));
        lab.write(&format!("{i}/b"), &bytes(300 + i, 50_000));
    }
    let snap = lab.scan(&["."]);
    let keys: Vec<u32> = (0..4).map(|i| key(&lab, &snap, &format!("{i}/b"))).collect();
    let plan = remove::plan(&snap, &keys, Action::Delete);
    let ctl = Control::default();
    ctl.cancel();
    let out = remove::execute(&snap, &plan, &ctl, &Progress::default(), &mut Log::open(Path::new(&lab.path("l.csv"))));
    assert!(out.cancelled && out.files == 0);
    assert!((0..4).all(|i| lab.exists(&format!("{i}/b"))));
}

// ---------- 网络盘和虚拟盘 ----------

/// 临时盘符，用完自动撤掉。系统把它当成没有回收站的盘，和极空间的 Z 盘一样
struct Letter(String);

/// 用过的盘符不再用：几项测试同时跑，一项刚撤掉，另一项就占上，前一项会以为盘还在
static USED: std::sync::Mutex<Vec<char>> = std::sync::Mutex::new(Vec::new());

impl Letter {
    fn new(target: &str) -> Letter {
        let mut used = USED.lock().unwrap_or_else(|e| e.into_inner());
        for letter in ('G'..='Y').rev().filter(|l| !used.contains(l)).collect::<Vec<_>>() {
            let drive = format!("{letter}:");
            if !Path::new(&format!("{drive}\\")).exists()
                && Command::new("subst").args([&drive, target]).status().unwrap().success()
            {
                used.push(letter);
                return Letter(drive);
            }
        }
        panic!("没有空闲的盘符");
    }
    fn at(&self, rel: &str) -> String {
        format!("{}\\{rel}", self.0)
    }
}

impl Drop for Letter {
    fn drop(&mut self) {
        let _ = Command::new("subst").args([&self.0, "/D"]).status();
    }
}

fn scan_paths(mode: Mode, roots: &[String]) -> Snapshot {
    let request = chachong_lib::scan::Request { mode, roots: roots.to_vec(), exclude: vec![], images: false, videos: false, clips: false, ai: false, docs: false, songs: false, setups: false };
    chachong_lib::scan::scan(&request, &memory(), &Control::default(), &Progress::default()).unwrap()
}

#[test]
fn drives_without_a_recycle_bin() {
    let lab = Lab::new("virtual");
    lab.write("一/片子.mp4", &bytes(12, 30_000));
    lab.write("一/片子的副本.mp4", &bytes(12, 30_000));
    let drive = Letter::new(&lab.path("一"));
    assert_eq!(winfs::volume_of(&drive.at("")).kind, DriveKind::Remote);

    let mut snap = scan_paths(Mode::Find, &[drive.at("")]);
    let shown = view(&snap);
    assert!(shown.groups[0].items.iter().all(|i| i.flags & view::FLAG_NO_RECYCLE != 0));
    let keys: Vec<u32> = shown.groups[0].items.iter().filter(|i| i.tick).map(|i| i.key).collect();
    assert_eq!(keys.len(), 1);

    // 移到回收站：不处理，也绝不变成永久删除
    let plan = remove::plan(&snap, &keys, Action::Recycle);
    assert!(plan.is_empty() && plan.summary.no_recycle == 1);
    winfs::ComThread::enter();
    assert!(winfs::recycle(&drive.at("片子的副本.mp4")).is_err());
    assert!(lab.exists("一/片子.mp4") && lab.exists("一/片子的副本.mp4"));

    let out = run_keys(&lab, &mut snap, &keys, Action::Delete);
    assert_eq!(out.files, 1, "{:?}", out.problems);
    assert!(lab.exists("一/片子.mp4") && !lab.exists("一/片子的副本.mp4"));
}

#[test]
fn one_place_reached_by_two_paths_is_not_a_duplicate() {
    let lab = Lab::new("twopaths");
    let file = lab.write("片子.mp4", &bytes(13, 200_000));
    let drive = Letter::new(&lab.root);
    assert!(view(&scan_paths(Mode::Find, &[lab.root.clone(), drive.at("")])).groups.is_empty());

    let network = file.replacen("C:\\", "\\\\localhost\\C$\\", 1);
    if winfs::exists(&network) {
        let root = lab.root.replacen("C:\\", "\\\\localhost\\C$\\", 1);
        assert_eq!(winfs::volume_of(&root).kind, DriveKind::Remote);
        assert!(view(&scan_paths(Mode::Find, &[lab.root.clone(), root])).groups.is_empty(), "网络路径指向同一个文件");
    } else {
        println!("跳过：本机的管理共享没有打开");
    }
}

#[test]
fn same_names_on_two_network_drives_cannot_vouch_for_each_other() {
    let lab = Lab::new("twonets");
    for (side, name) in [("一", "同名.mp4"), ("二", "同名.mp4"), ("一", "甲.mp4"), ("二", "乙.mp4")] {
        let seed = if name == "同名.mp4" { 14 } else { 15 };
        lab.write(&format!("{side}/{name}"), &bytes(seed, 40_000 + seed as usize));
    }
    let (one, two) = (Letter::new(&lab.path("一")), Letter::new(&lab.path("二")));
    let mut snap = scan_paths(Mode::Find, &[one.at(""), two.at("")]);
    let shown = view(&snap);
    assert_eq!(shown.groups.len(), 2);
    let same = shown.groups.iter().find(|g| g.items[0].name == "同名.mp4").unwrap();
    assert!(same.items.iter().all(|i| !i.tick && i.flags & view::FLAG_MAYBE_SAME != 0));
    let out = run_keys(&lab, &mut snap, &[same.items[0].key], Action::Delete);
    assert_eq!(out.files, 0);
    assert!(reasons(&out)[0].contains("可能是同一个文件"));
    let differ = shown.groups.iter().find(|g| g.items[0].name != "同名.mp4").unwrap();
    let ticked: Vec<u32> = differ.items.iter().filter(|i| i.tick).map(|i| i.key).collect();
    assert_eq!(run_keys(&lab, &mut snap, &ticked, Action::Delete).files, 1);
}

#[test]
fn a_disconnected_drive_does_not_empty_the_list() {
    let lab = Lab::new("offline");
    lab.write("盘/a.bin", &bytes(16, 5000));
    lab.write("盘/b.bin", &bytes(16, 5000));
    let drive = Letter::new(&lab.path("盘"));
    let mut snap = scan_paths(Mode::Find, &[drive.at("")]);
    let keys: Vec<u32> = view(&snap).groups[0].items.iter().filter(|i| i.tick).map(|i| i.key).collect();
    drop(drive);
    let out = run_keys(&lab, &mut snap, &keys, Action::Delete);
    assert_eq!((out.files, out.problems.len()), (0, 1));
    assert_eq!(view(&snap).groups.len(), 1, "盘断开了，列表要原样留着");
}

#[test]
fn a_missing_file_is_dropped_from_the_list() {
    let lab = Lab::new("missing");
    for name in ["a.bin", "b.bin", "c.bin"] {
        lab.write(name, &bytes(17, 5000));
    }
    let mut snap = lab.scan(&["."]);
    fs::remove_file(verbatim(&lab.path("b.bin"))).unwrap();
    let out = run(&lab, &mut snap, &["b.bin"], Action::Delete);
    assert_eq!(out.files, 0);
    assert_eq!(view(&snap).groups[0].items.len(), 2);
}
