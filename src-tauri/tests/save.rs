mod common;

use std::fs;
use std::os::windows::fs::OpenOptionsExt;
use std::path::PathBuf;

use chachong_lib::export;
use chachong_lib::model::Mode;
use chachong_lib::remove::{self, Action, Log};
use chachong_lib::store::{Settings, Store, Ticks};
use common::*;

#[test]
fn repeated_corrupt_snapshots_never_replace_an_earlier_backup() {
    let lab = Lab::new("snapshot-history");
    let store = Store::new(PathBuf::from(lab.path("data"))).unwrap();
    for (mode, name) in [(Mode::Find, "result-find.json"), (Mode::Compare, "result-compare.json")] {
        let path = store.dir.join(name);
        let old = store.dir.join(format!("{name}.bad"));
        fs::write(&old, b"earlier").unwrap();
        for data in [b"{", b"["] {
            fs::write(&path, data).unwrap();
            assert!(store.snapshot(mode).is_none());
            assert!(!path.exists());
        }
        assert_eq!(fs::read(old).unwrap(), b"earlier");
        assert_eq!(fs::read(store.dir.join(format!("{name}.0.bad"))).unwrap(), b"{");
        assert_eq!(fs::read(store.dir.join(format!("{name}.1.bad"))).unwrap(), b"[");
    }
}

#[test]
fn results_survive_closing_the_program() {
    let lab = Lab::new("store");
    for side in ["甲", "乙"] {
        lab.write(&format!("{side}/照片😀.jpg"), &bytes(1, 9000));
        lab.write(&format!("{side}/空.txt"), b"");
    }
    lab.write("丙/照片.jpg", &bytes(1, 9000));
    lab.write("丙/独有.jpg", &bytes(2, 9000));
    let snap = lab.scan(&["."]);
    let store = Store::new(PathBuf::from(lab.path("数据"))).unwrap();
    assert!(store.snapshot(Mode::Find).is_none() && store.settings().unwrap().roots.is_empty());
    assert!(store.ticks(Mode::Find, snap.finished).unwrap().is_none());

    store.save_snapshot(&snap).unwrap();
    assert!(store.snapshot(Mode::Compare).is_none(), "两种结果各存各的");
    let back = store.snapshot(Mode::Find).unwrap();
    assert_eq!(describe(&lab, &view(&back)), describe(&lab, &view(&snap)));
    assert_eq!(back.finished, snap.finished);

    let kept = Some(std::collections::HashMap::from([("images".to_string(), vec![3, 7])]));
    store.save_ticks(Mode::Find, &Ticks { finished: snap.finished, keys: vec![1, 5], kept: kept.clone(), ..Default::default() }).unwrap();
    let hold = fs::OpenOptions::new().read(true).share_mode(0).open(store.dir.join("ticks-find.json")).unwrap();
    assert!(store.ticks(Mode::Find, snap.finished).unwrap_err().contains("读取勾选失败"));
    drop(hold);
    let saved = store.ticks(Mode::Find, snap.finished).unwrap().unwrap();
    assert_eq!(saved.keys, vec![1, 5]);
    assert_eq!(saved.kept, kept);
    assert!(store.ticks(Mode::Find, snap.finished + 1).unwrap().is_none(), "别的扫描留下的勾选不能用");

    let settings = Settings {
        mode: Mode::Compare,
        roots: vec!["D:\\视频".into()],
        compare: ["D:\\a".into(), "E:\\b".into()],
        priority: vec!["D:\\视频\\精选".into()],
        ..Default::default()
    };
    store.save_settings(&settings).unwrap();
    let hold = fs::OpenOptions::new().read(true).share_mode(0).open(store.dir.join("settings.json")).unwrap();
    assert!(store.settings().unwrap_err().contains("读取设置失败"));
    drop(hold);
    let back = store.settings().unwrap();
    assert_eq!((back.mode, back.roots, back.compare, back.priority), (settings.mode, settings.roots, settings.compare, settings.priority));

    // 文件坏了：原地保留，再次启动也不能误作首次使用。
    for name in ["settings.json", "ticks-find.json"] {
        fs::write(store.dir.join(name), "{ 坏了").unwrap();
    }
    for _ in 0..2 {
        assert!(store.settings().is_err());
        assert!(store.ticks(Mode::Find, snap.finished).is_err());
    }
    for name in ["settings.json", "ticks-find.json"] {
        assert_eq!(fs::read_to_string(store.dir.join(name)).unwrap(), "{ 坏了");
    }
}

#[test]
fn save_uses_new_files_and_rescan_preserves_bad_ticks() {
    let lab = Lab::new("safe-store");
    lab.write("files/a", b"same");
    lab.write("files/b", b"same");
    let snap = lab.scan(&["files"]);
    let store = Store::new(lab.path("data").into()).unwrap();
    let backup = store.dir.join("backup");
    fs::write(&backup, b"unchanged").unwrap();
    for name in ["settings.json", "result-find.json", "ticks-find.json"] {
        fs::hard_link(&backup, store.dir.join(format!("{name}.tmp"))).unwrap();
        fs::hard_link(&backup, store.dir.join(format!("{name}.{}-0.tmp", std::process::id()))).unwrap();
    }
    store.save_settings(&Settings::default()).unwrap();
    store.save_snapshot(&snap).unwrap();
    store.save_ticks(Mode::Find, &Ticks { finished: snap.finished, ..Default::default() }).unwrap();
    assert_eq!(fs::read(&backup).unwrap(), b"unchanged");

    let path = store.dir.join("ticks-find.json");
    for suffix in ["", r#","kept":{}"#, r#","checked":{}"#, r#","checked":{},"kept":{}"#] {
        fs::write(&path, format!(r#"{{"finished":1,"keys":[0]{suffix}}}"#)).unwrap();
        let saved = store.ticks(Mode::Find, 1).unwrap().unwrap();
        assert_eq!(saved.keys, [0]);
        let json = serde_json::to_value(saved).unwrap();
        for field in ["kept", "checked"] {
            assert_eq!(json.get(field).is_some(), suffix.contains(field));
        }
    }
    fs::write(&path, b"{").unwrap();
    fs::write(store.dir.join("ticks-find.json.0.bad"), b"older").unwrap();
    assert!(store.ticks(Mode::Find, 1).is_err());
    store.preserve_bad_ticks(Mode::Compare).unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"{");
    store.preserve_bad_ticks(Mode::Find).unwrap();
    assert_eq!(fs::read(store.dir.join("ticks-find.json.0.bad")).unwrap(), b"older");
    assert_eq!(fs::read(store.dir.join("ticks-find.json.1.bad")).unwrap(), b"{");
    assert!(store.ticks(Mode::Find, 2).unwrap().is_none());
}

#[test]
fn export_works_and_explains_a_locked_file() {
    let lab = Lab::new("export");
    for side in ["甲", "乙"] {
        lab.write(&format!("{side}/=1+1.txt"), &bytes(3, 900));
        lab.write(&format!("{side}/b.txt"), &bytes(4, 800));
    }
    lab.write("丙/c.txt", &bytes(4, 800));
    lab.write("丙/独有.txt", &bytes(5, 100));
    let snap = lab.scan(&["."]);
    let shown = view(&snap);
    let keys = shown.groups.iter().flat_map(|g| &g.items).filter(|i| i.tick).map(|i| i.key).collect();
    let ticked = Ticks { finished: snap.finished, keys, ..Default::default() };
    let path = PathBuf::from(lab.path("清单.xlsx"));
    export::write(&path, &snap, &shown, &ticked).unwrap();
    assert_eq!(&fs::read(&path).unwrap()[..2], b"PK");
    let hold = fs::OpenOptions::new().read(true).share_mode(1).open(&path).unwrap();
    let error = export::write(&path, &snap, &shown, &ticked).unwrap_err();
    assert!(error.contains("正在 Excel 里打开"), "{error}");
    drop(hold);

    // 没有重复时也能导出，不会报错
    let empty = lab.scan(&["丙"]);
    export::write(&PathBuf::from(lab.path("空清单.xlsx")), &empty, &view(&empty), &Ticks::default()).unwrap();
}

#[test]
fn deletion_stops_if_no_log_can_be_written() {
    let lab = Lab::new("no-log");
    lab.write("a.bin", b"repeat");
    lab.write("b.bin", b"repeat");
    let snap = lab.scan(&["."]);
    for action in [Action::Delete, Action::Recycle] {
        let plan = remove::plan(&snap, &[1], action);
        assert_eq!(plan.summary.files, 1);
        let out = remove::execute(&snap, &plan, &Default::default(), &Default::default(),
            &mut Log::open(&PathBuf::from(lab.path("missing/log.csv"))));
        assert_eq!(out.files, 0);
        assert!(out.problems[0].reason.contains("删除记录"));
        assert!(lab.exists("a.bin") && lab.exists("b.bin"));
    }
}

#[test]
fn the_delete_log_moves_aside_when_excel_has_it_open() {
    let lab = Lab::new("log");
    for name in ["a.txt", "b.txt", "c.txt"] {
        lab.write(&format!("文件/{name}"), &bytes(6, 700));
    }
    let snap = lab.scan(&["文件"]);
    let log = PathBuf::from(lab.path("记录/删除记录.csv"));
    fs::create_dir_all(log.parent().unwrap()).unwrap();
    fs::write(&log, "旧的").unwrap();
    let hold = fs::OpenOptions::new().read(true).share_mode(1).open(&log).unwrap();
    let plan = remove::plan(&snap, &[1], Action::Delete);
    let out = remove::execute(
        &snap,
        &plan,
        &chachong_lib::control::Control::default(),
        &chachong_lib::control::Progress::default(),
        &mut Log::open(&log),
    );
    assert_eq!(out.files, 1, "{:?}", out.problems);
    drop(hold);
    let logs: Vec<PathBuf> = fs::read_dir(log.parent().unwrap()).unwrap().map(|e| e.unwrap().path()).collect();
    assert_eq!(logs.len(), 2);
    let new = logs.iter().find(|p| **p != log).unwrap();
    let store = Store::new(log.parent().unwrap().to_path_buf()).unwrap();
    assert_eq!(&store.latest_log(), new);
    assert!(fs::read_to_string(new).unwrap().contains("永久删除"));
    assert_eq!(fs::read_to_string(&log).unwrap(), "旧的");
}
