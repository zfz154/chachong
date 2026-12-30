mod common;

use std::fs;
use std::path::Path;

use chachong_lib::{
    control::{Control, Progress}, export, model::Snapshot,
    remove::{self, Action, Log}, store::Ticks, view::FLAG_DIR_ATTRIBUTES, winfs::verbatim,
};
use common::*;
use windows::core::HSTRING;
use windows::Win32::Storage::FileSystem::{SetFileAttributesW, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_SYSTEM};

fn execute(lab: &Lab, snap: &Snapshot, plan: &remove::Plan) -> remove::Outcome {
    let mut log = Log::open(Path::new(&lab.path("records.csv")));
    remove::execute(snap, plan, &Control::default(), &Progress::default(), &mut log)
}

#[test]
fn different_mount_after_confirmation_cannot_serve_as_backup_or_target() {
    for side in 0..2 {
        let lab = Lab::new("mount-change");
        lab.write("a/keep.bin", b"same data");
        lab.write("b/duplicate.bin", b"same data");
        let mut snap = lab.compare("a", "b");
        let target = view(&snap).groups[0].items.iter().find(|i| i.tick).unwrap().key;
        let plan = remove::plan(&snap, &[target], Action::Delete);
        assert_eq!(plan.keys(), [target]);
        // 模拟扫描时记录的挂载已被别的设备替换，文件路径和内容仍完全相同。
        snap.mount_devices[side] = Some(r"\Device\Volume{previous}".into());
        let done = execute(&lab, &snap, &plan);
        assert_eq!(done.files, 0);
        assert!(done.problems.iter().any(|p| p.reason.contains("挂载设备")));
        assert!(lab.exists("a/keep.bin") && lab.exists("b/duplicate.bin"));
    }
}

#[test]
fn new_protection_on_the_junction_entrance_stops_an_old_plan() {
    for marker in ["Cargo.toml", "widget.dll"] {
        let lab = Lab::new("junction-protect");
        lab.write("original/backup.dat", b"file");
        lab.write("physical/work.dat", b"file");
        lab.write("logical/marker", b"fixture");
        lab.junction("logical/entry", "physical");
        let snap = lab.compare("original", "logical/entry");
        let v = view(&snap);
        let victim = v.groups[0].items.iter().find(|i| i.tick).unwrap().key;
        let plans = [Action::Recycle, Action::Delete].map(|a| remove::plan(&snap, &[victim], a));
        lab.write(&format!("logical/{marker}"), b"marker");
        for plan in plans {
            assert_eq!(plan.keys(), [victim]);
            let out = execute(&lab, &snap, &plan);
            assert_eq!(out.files, 0);
            assert!(out.problems[0].reason.contains("保护类型"));
        }
        assert!(lab.exists("physical/work.dat"));
        assert!(view(&lab.compare("original", "logical/entry")).groups[0].items.iter().all(|i| !i.tick));
    }
}

#[test]
fn hidden_directory_on_either_side_affects_defaults_and_execution() {
    for side in ["a", "b"] {
        let lab = Lab::new("hidden-parent");
        for name in ["a", "b"] { lab.write(&format!("{name}/docs/name.dat"), b"same"); }
        let snap = lab.compare("a/docs", "b/docs");
        let victim = view(&snap).groups[0].items.iter().find(|i| i.tick).unwrap().key;
        let plan = remove::plan(&snap, &[victim], Action::Delete);
        let path = verbatim(&lab.path(side));
        unsafe {
            SetFileAttributesW(&HSTRING::from(path.as_os_str()), FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM).unwrap();
        }
        assert_eq!(execute(&lab, &snap, &plan).files, 0);
        for s in [lab.scan(&["."]), lab.compare("a/docs", "b/docs")] {
            let g = &view(&s).groups[0];
            assert!(g.items.iter().any(|i| i.flags & FLAG_DIR_ATTRIBUTES != 0));
            assert!(g.items.iter().all(|i| !i.tick));
        }
    }
}

#[test]
fn a_protected_reference_only_allows_an_explicit_choice() {
    for dir in ["node_modules", "venv", "__pycache__", "_internal", "Program Files", ".cache", "AppData"] {
        let lab = Lab::new("protected-reference");
        lab.write(&format!("a/{dir}/only.dat"), b"payload");
        lab.write("b/work.dat", b"payload");
        let s = lab.compare("a", "b");
        let v = view(&s);
        assert!(v.groups[0].items.iter().all(|i| !i.tick), "{dir}");
        let id = v.groups[0].items.iter().find(|i| i.side == 1).unwrap().key;
        for action in [Action::Recycle, Action::Delete] {
            let plan = remove::plan(&s, &[id], action);
            assert_eq!(plan.summary.guarded_only, 1);
        }
    }
}

#[test]
fn appdata_alias_does_not_hide_similar_documents() {
    let lab = Lab::new("alias-eligibility");
    let body = "第八条到货及付款条件，甲方应在验收合格后五日内支付约定款项。".repeat(10);
    lab.write("real/child/left.txt", body.as_bytes());
    lab.write("other/right.txt", format!("{body}补充说明").as_bytes());
    lab.write(".cache/marker", b"temporary");
    lab.junction(".cache/link", "real");
    for roots in [["real", ".cache/link", "other"], [".cache/link", "real", "other"],
        [".cache/link", "real/child", "other"]] {
        let s = lab.scan(&roots);
        assert_eq!(s.stats.docs, Some(2));
        assert_eq!(view(&s).docs.len(), 1);
    }
}

#[test]
fn keeper_link_counts_distinguish_our_own_names_from_external_changes() {
    for external in [false, true] {
        let lab = Lab::new("links-rechecked");
        for dir in ["left", "right"] {
            let file = lab.write(&format!("{dir}/keep.bin"), b"same bytes");
            fs::hard_link(verbatim(&file), verbatim(&lab.path(&format!("{dir}/copy.bin")))).unwrap();
        }
        let s = lab.scan(&["."]);
        let mut keys: Vec<_> = s.files.iter().enumerate().filter(|(_, f)| f.name == "copy.bin")
            .map(|(i, _)| i as u32).collect();
        assert_eq!(keys.len(), 2);
        if external { keys.truncate(1); }
        let plan = remove::plan(&s, &keys, Action::Delete);
        assert_eq!(plan.keys(), keys);
        if external {
            let keep = s.files.iter().enumerate().find(|(_, f)| f.phys != s.files[keys[0] as usize].phys).unwrap().0;
            fs::hard_link(verbatim(&s.file_path(keep as u32)), verbatim(&lab.path("new-name.bin"))).unwrap();
        }
        let out = execute(&lab, &s, &plan);
        assert_eq!(out.files, if external { 0 } else { 2 }, "{:?}", out.problems);
        for dir in ["left", "right"] {
            assert!(lab.exists(&format!("{dir}/keep.bin")));
            assert_eq!(lab.exists(&format!("{dir}/copy.bin")), external);
        }
    }
}

#[test]
fn nested_project_selection_preserves_only_explicit_document_scope() {
    use chachong_lib::{model::Mode, scan::check_roots};
    let lab = Lab::new("project-nested");
    let words = "按合同约定，收到材料验收合格后，甲方于五日内完成工程款支付。".repeat(10);
    lab.write("root/project/Cargo.toml", b"# test");
    lab.write("root/project/selected/one.txt", words.as_bytes());
    lab.write("root/project/selected/sub/two.txt", format!("{words}尾款另计").as_bytes());
    lab.write("root/project/not-selected/other.txt", format!("{words}款项结清").as_bytes());
    for roots in [["root", "root/project/selected"], ["root/project/selected", "root"]] {
        assert_eq!(check_roots(Mode::Find, &roots.map(|r| lab.path(r))).unwrap().len(), 2);
        let snap = lab.scan(&roots);
        assert_eq!(snap.roots.len(), 1);
        assert_eq!(snap.stats.files, 4);
        assert_eq!(snap.stats.docs, Some(2));
        assert_eq!(snap.stats.excluded_docs, 1);
        assert_eq!(view(&snap).docs[0].items.len(), 2);
    }
    assert!(view(&lab.scan(&["root"])).docs.is_empty());
}

#[test]
fn exact_clone_cannot_reintroduce_uncompared_documents_after_delete() {
    for dir in [".cache", "project"] {
        let lab = Lab::new("private-clone");
        let words = "工程材料验收通过后，承包方负责设备调试并保证配件质量。".repeat(12);
        lab.write(&format!("{dir}/backup.txt"), words.as_bytes());
        if dir == "project" { lab.write("project/Cargo.toml", b"# test"); }
        lab.write("ordinary/one.txt", words.as_bytes());
        lab.write("ordinary/two.txt", format!("{words}另附结算清单").as_bytes());
        let mut s = lab.scan(&["."]);
        let v = view(&s);
        let g = &v.docs[0];
        assert_eq!(g.items.len(), 2);
        let all: Vec<_> = g.items.iter().map(|i| i.key).collect();
        assert!(remove::plan_similar(&s, &v.docs, &all, Action::Delete).is_empty());
        let key = g.items.iter().find(|i| i.name == "one.txt").unwrap().key;
        let p = remove::plan(&s, &[key], Action::Delete);
        assert_eq!(p.summary.guarded_only, 1);
        let done = execute(&lab, &s, &p);
        assert_eq!(done.files, 1);
        remove::apply(&mut s, &done);
        assert!(view(&s).docs.is_empty());
        assert!(view(&lab.scan(&["."])).docs.is_empty());
        assert!(lab.exists("ordinary/two.txt") && lab.exists(&format!("{dir}/backup.txt")));
    }
}

#[test]
fn mixed_program_and_project_markers_are_order_independent() {
    for dll in ["aaa.dll", "zzz.dll"] {
        let lab = Lab::new("multiple-markers");
        lab.write("a/source.dat", b"payload");
        lab.write("b/copy.dat", b"payload");
        lab.write(&format!("b/{dll}"), b"library");
        lab.write("b/Cargo.toml", b"project");
        let s = lab.compare("a", "b");
        let v = view(&s);
        let b = v.groups[0].items.iter().find(|i| i.side == 1).unwrap();
        assert!(!b.tick);
        let plan = remove::plan(&s, &[b.key], Action::Delete);
        assert_eq!(execute(&lab, &s, &plan).files, 1);
        assert!(lab.exists("a/source.dat"));
    }
}

#[test]
fn ordinary_copy_without_stream_does_not_hide_the_only_complete_protected_copy() {
    let lab = Lab::new("protected-keeper");
    lab.write("a/project/Cargo.toml", b"marker");
    for path in ["a/project/keeper", "a/incomplete", "b/target"] { lab.write(path, b"payload"); }
    for path in ["a/project/keeper:label", "b/target:label"] { lab.write(path, b"label"); }
    let snap = lab.compare("a", "b");
    let v = view(&snap);
    assert!(v.groups[0].items.iter().all(|i| !i.tick));
    let id = v.groups[0].items.iter().find(|i| i.side == 1).unwrap().key;
    let plan = remove::plan(&snap, &[id], Action::Delete);
    assert_eq!(plan.summary.guarded_only, 1);
    assert_eq!(execute(&lab, &snap, &plan).files, 1);
    assert_eq!(fs::read(lab.path("a/project/keeper:label")).unwrap(), b"label");
}

#[test]
fn deleting_one_link_refreshes_the_surviving_name() {
    let lab = Lab::new("refresh-links");
    lab.write("a/file.dat", b"data");
    let b = lab.write("b/first.dat", b"data");
    fs::hard_link(b, lab.path("b/second.dat")).unwrap();
    let mut snap = lab.compare("a", "b");
    for amount in [0, 4] {
        let v = view(&snap);
        let g = &v.groups[0];
        assert_eq!(g.saving, amount);
        let victim = g.items.iter().find(|i| i.side == 1).unwrap();
        assert_eq!(victim.tick, amount == 4);
        let out = execute(&lab, &snap, &remove::plan(&snap, &[victim.key], Action::Delete));
        assert_eq!(out.files, 1);
        remove::apply(&mut snap, &out);
    }
    assert!(view(&snap).groups.is_empty());
    assert!(lab.exists("a/file.dat"));
}

#[test]
fn archive_names_are_not_documents_and_explicit_project_subfolders_are_checked() {
    let lab = Lab::new("project-docs");
    let text = "第十二条施工人员须提供真实完整的验收记录以及运行维护资料，甲乙双方应在收到合同后七日内完成核对。".repeat(5);
    lab.write("project/requirements.txt", b"marker");
    lab.write("project/client/a.txt", text.as_bytes());
    lab.write("project/client/b.txt", format!("{text}补充要求").as_bytes());
    lab.write("project/client/c.bak", text.as_bytes());
    let snap = lab.scan(&["project/client"]);
    let v = view(&snap);
    assert_eq!(snap.stats.docs, Some(2));
    assert_eq!(v.docs[0].items.len(), 2);
    assert!(v.docs[0].items.iter().all(|i| i.name.ends_with(".txt") && !i.tick));
    assert_eq!(v.groups[0].items.len(), 2);
    assert!(lab.scan(&["."]).stats.excluded_docs >= 2);
}

#[test]
fn excel_keeps_the_existing_workbook_and_its_stream() {
    let lab = Lab::new("export-attached");
    lab.write("a/x", b"same");
    lab.write("b/y", b"same");
    let snap = lab.compare("a", "b");
    let original = lab.write("audit.xlsx", b"original");
    let review = lab.write("audit.xlsx:review", b"approved");
    let err = export::write(Path::new(&original), &snap, &view(&snap), &Ticks::default()).unwrap_err();
    assert!(err.contains("另存"));
    assert_eq!(fs::read(original).unwrap(), b"original");
    assert_eq!(fs::read(review).unwrap(), b"approved");
    assert!(export::write(Path::new(&lab.path("new.xlsx")), &snap, &view(&snap), &Ticks::default()).is_ok());
}
