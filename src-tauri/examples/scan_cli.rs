//! 命令行版扫描，只读不删，用来和别的查重软件对账：
//!
//! cargo run --release --example scan_cli -- [--compare] [--similar] [--export 表格.xlsx] 文件夹...
//!
//! 结果以 JSON 打印：每组内容相同的文件一条，另附界面上看到的分组。

use std::collections::BTreeMap;
use std::path::Path;

use chachong_lib::cache::Cache;
use chachong_lib::control::{Control, Progress};
use chachong_lib::model::{hex, Mode};
use chachong_lib::scan::{scan, Request};
use chachong_lib::store::Ticks;
use chachong_lib::view::{build, Group, Prefs};
use chachong_lib::{export, scan::Failure};

fn main() {
    if chachong_lib::eye::serve_if_asked() {
        return;
    }
    let mut roots = Vec::new();
    let mut mode = Mode::Find;
    let mut table = None;
    let mut similar = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--compare" => mode = Mode::Compare,
            "--similar" => similar = true,
            "--export" => table = args.next(),
            _ => roots.push(arg),
        }
    }
    let cache = Cache::open(Path::new(":memory:")).expect("内存缓存");
    let request = Request { mode, roots, exclude: vec![], images: similar, videos: similar, clips: similar, ai: similar, docs: similar, songs: similar, setups: similar };
    let snap = match scan(&request, &cache, &Control::default(), &Progress::default()) {
        Ok(snap) => snap,
        Err(Failure::Message(message)) => {
            eprintln!("{message}");
            std::process::exit(1);
        }
        Err(Failure::Cancelled) => unreachable!(),
    };
    let view = build(&snap, &Prefs::default());
    if let Some(path) = table {
        let ticked = |groups: &[Group]| groups.iter().flat_map(|g| &g.items).filter(|i| i.tick).map(|i| i.key).collect();
        let ticks = Ticks {
            finished: snap.finished,
            keys: ticked(&view.groups),
            images: Some(ticked(&view.images)),
            videos: Some(ticked(&view.videos)),
            clips: Some(ticked(&view.clips)),
            ai: Some(ticked(&view.ai)),
            docs: Some(ticked(&view.docs)),
            songs: Some(ticked(&view.songs)),
            setups: Some(ticked(&view.setups)),
            kept: Default::default(),
            checked: Default::default(),
        };
        export::write(Path::new(&path), &snap, &view, &ticks).expect("导出");
    }
    let mut groups: BTreeMap<u32, Vec<String>> = BTreeMap::new();
    for (i, file) in snap.files.iter().enumerate() {
        groups.entry(file.content).or_default().push(snap.file_path(i as u32));
    }
    let same: Vec<_> = groups
        .into_iter()
        // 只因为看着像才记下来的，不算内容相同
        .filter(|(_, files)| files.len() > 1)
        .map(|(id, files)| {
            let content = &snap.contents[id as usize];
            serde_json::json!({ "size": content.size, "hash": hex(&content.hash), "files": files })
        })
        .collect();
    let out = serde_json::json!({ "stats": snap.stats, "skips": snap.skips, "same": same, "view": view });
    println!("{out}");
}
