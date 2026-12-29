//! 随机造文件夹、随机勾选、真的删除，然后检查几条绝不能破的规矩。
//! 失败时会打印种子，照着种子就能重现。
mod common;

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;

use chachong_lib::control::{Control, Progress};
use chachong_lib::model::Mode;
use chachong_lib::remove::{self, Action, Log};
use chachong_lib::view::View;
use chachong_lib::winfs::{join, verbatim};
use common::*;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }
}

/// 一棵小树：相对路径和内容编号（0 表示空文件）
fn small_tree(rng: &mut Rng) -> Vec<(String, u64)> {
    let names = ["a.jpg", "b.txt", "说明.docx", "c.mp4", "d"];
    let folders = ["", "子/", "子/孙/", "另/"];
    let mut tree = BTreeMap::new();
    for _ in 0..1 + rng.below(6) {
        let path = format!("{}{}", folders[rng.below(folders.len())], names[rng.below(names.len())]);
        tree.insert(path, rng.below(14) as u64);
    }
    tree.into_iter().collect()
}

fn write_tree(lab: &Lab, at: &str, tree: &[(String, u64)]) {
    for (path, id) in tree {
        // 内容编号决定大小，好让不少文件大小相同、内容不同
        let size = if *id == 0 { 0 } else { [900, 900, 5000, 140_000][*id as usize % 4] };
        lab.write(&format!("{at}/{path}"), &bytes(*id, size));
    }
}

/// 盘上现在有什么：路径 → 内容
fn contents(root: &str) -> BTreeMap<String, [u8; 32]> {
    let mut out = BTreeMap::new();
    let mut stack = vec![root.to_string()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(verbatim(&dir)).unwrap().map(Result::unwrap) {
            let path = join(&dir, &entry.file_name().to_string_lossy());
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                stack.push(path);
            } else if kind.is_file() {
                out.insert(path.clone(), *blake3::hash(&fs::read(verbatim(&path)).unwrap()).as_bytes());
            }
        }
    }
    out
}

/// 返回删掉的文件数和被挡下的个数
fn round(seed: u64) -> [u64; 2] {
    let mut rng = Rng(seed);
    let lab = Lab::new(&format!("random{seed}"));
    let compare = rng.chance(25);
    let links = rng.chance(40);
    let sides = if compare { vec!["甲", "乙"] } else { vec!["甲", "乙", "丙/深", "丁"] };
    let trees: Vec<_> = (0..4).map(|_| small_tree(&mut rng)).collect();
    for i in 0..4 + rng.below(8) {
        let mut tree = trees[rng.below(trees.len())].clone();
        // 有的副本改掉一点，不再是整个相同
        if rng.chance(30) {
            let at = rng.below(tree.len());
            tree[at].1 = 20 + rng.below(5) as u64;
        }
        let at = format!("{}/夹{i}", sides[rng.below(sides.len())]);
        write_tree(&lab, &at, &tree);
        if rng.chance(15) {
            lab.write(&format!("{at}/Thumbs.db"), &bytes(seed ^ i as u64, 300));
        }
        if rng.chance(10) {
            fs::create_dir_all(verbatim(&lab.path(&format!("{at}/空夹")))).unwrap();
        }
    }
    for side in &sides {
        lab.write(&format!("{side}/散.jpg"), &bytes(1 + rng.below(5) as u64, 900));
    }
    if links {
        let all: Vec<String> = contents(&lab.root).into_keys().collect();
        for i in 0..3 {
            let from = &all[rng.below(all.len())];
            let to = lab.path(&format!("{}/硬链接{i}", sides[rng.below(sides.len())]));
            fs::hard_link(verbatim(from), verbatim(&to)).unwrap();
        }
    }

    let before = contents(&lab.root);
    let roots: Vec<&str> = if compare { vec!["甲", "乙"] } else { vec!["."] };
    let mode = if compare { Mode::Compare } else { Mode::Find };
    let mut snap = lab.try_scan(mode, &roots, &memory()).unwrap();
    let shown = view(&snap);

    // 一半用默认勾选，一半乱勾（可能整组全勾上）
    let defaults = rng.chance(50);
    let mut keys = Vec::new();
    let mut allowed = HashSet::new();
    for group in &shown.groups {
        assert!(!group.items.iter().all(|i| i.tick), "种子 {seed}：默认把整组都勾上了");
        for item in &group.items {
            if if defaults { item.tick } else { rng.chance(60) } {
                keys.push(item.key);
                allowed.insert(join(&shown.dirs[item.dir as usize], &item.name));
            }
        }
    }
    let plan = remove::plan(&snap, &keys, Action::Delete);
    let promised = plan.summary.files;
    let mut log = Log::open(Path::new(&format!("{}-记录.csv", verbatim(&lab.root).display())));
    let out = remove::execute(&snap, &plan, &Control::default(), &Progress::default(), &mut log);
    drop(log);
    let logged = fs::read_to_string(format!("{}-记录.csv", verbatim(&lab.root).display())).unwrap();
    fs::remove_file(format!("{}-记录.csv", verbatim(&lab.root).display())).unwrap();
    remove::apply(&mut snap, &out);

    let after = contents(&lab.root);
    // 一、每种内容至少还剩一份
    let left: HashSet<_> = after.values().collect();
    for (path, hash) in &before {
        assert!(left.contains(hash), "种子 {seed}：{path} 的内容一份都没了");
    }
    // 二、没了的都是勾过的
    let gone: Vec<&String> = before.keys().filter(|p| !after.contains_key(*p)).collect();
    for path in &gone {
        assert!(allowed.contains(*path), "种子 {seed}：没勾却删了 {path}");
    }
    // 三、留下的一个字节都没变
    assert!(after.iter().all(|(p, h)| before[p] == *h), "种子 {seed}：留下的文件变了");
    // 四、删的数量和确认时说的一样，每一个都有记录
    assert_eq!(gone.len() as u64, promised, "种子 {seed}：{:?}", out.problems);
    assert_eq!(logged.lines().count() as u64, promised + 1, "种子 {seed}：记录的条数不对");
    assert_eq!(out.problems.len(), plan.summary.blocked.len(), "种子 {seed}：{:?}", out.problems);
    if defaults {
        assert!(plan.summary.blocked.is_empty(), "种子 {seed}：默认勾选不该有删不了的 {:?}", plan.summary.blocked);
    }
    // 对比时，任何勾选都不能碰保留的那一边
    if compare {
        assert!(gone.iter().all(|p| p.starts_with(&lab.path("乙"))), "种子 {seed}：动了保留的那边");
    }
    // 五、更新后的列表和重新扫描一遍看到的相同（有硬链接时，重新扫描能多认出一些，不比）
    if !links {
        let fresh = lab.try_scan(mode, &roots, &memory()).unwrap();
        let tidy = |v: &View| describe(&lab, v);
        assert_eq!(tidy(&view(&snap)), tidy(&view(&fresh)), "种子 {seed}：列表和重新扫描的不一样");
    }
    assert!(snap.files.iter().any(|f| !f.gone) || snap.contents.is_empty());
    [out.files, plan.summary.blocked.len() as u64]
}

fn rounds(seeds: std::ops::Range<u64>) {
    let sum = seeds.map(round).fold([0; 2], |s, r| [s[0] + r[0], s[1] + r[1]]);
    println!("删了 {} 个文件，挡下 {} 个", sum[0], sum[1]);
    // 确认真的删过、也真的挡过，不是空跑
    assert!(sum[0] > 300 && sum[1] > 10, "{sum:?}");
}

// 混合后缀默认不勾选后，扩大样本量，仍要求每批真的删除至少 300 份。
#[test]
fn random_deletes_1() {
    rounds(0..60);
}
#[test]
fn random_deletes_2() {
    rounds(100..160);
}
#[test]
fn random_deletes_3() {
    rounds(200..260);
}
#[test]
fn random_deletes_4() {
    rounds(300..360);
}
