//! 相似文档：文本、Word、PDF 用同一套规则。文件都是现造的。
mod common;

use std::collections::HashSet;
use std::fs;
use std::io::{Cursor, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use chachong_lib::cache::Cache;
use chachong_lib::control::{Control, Progress};
use chachong_lib::model::{Mode, Snapshot};
use chachong_lib::remove::{self, Action, Log, Outcome};
use chachong_lib::store::Ticks;
use chachong_lib::view::{build, Group, Item, Level, Prefs, TextFacts, Why};
use chachong_lib::winfs::{verbatim, Reason};
use chachong_lib::{difference, export, texts};
use common::*;

const WORDS: &str = "山川河流城市夜色风雨少年剑客江湖长街灯火故人远方书信马车客栈掌柜月光清晨黄昏将军士兵王府丫鬟公子姑娘老者医馆药材竹林小路大门院子房间窗外雪花春天秋天";

/// 一章：标题和十二段，同一个编号内容相同
fn chapter(book: u64, n: u32) -> Vec<String> {
    let words: Vec<char> = WORDS.chars().collect();
    let mut dice = bytes(book * 1000 + n as u64, 40_000).into_iter();
    let mut out = vec![format!("第{n}章 {}", (0..4).map(|_| words[dice.next().unwrap() as usize % words.len()]).collect::<String>())];
    for _ in 0..12 {
        let mut line = String::new();
        for _ in 0..4 {
            let len = 8 + dice.next().unwrap() as usize % 20;
            line.extend((0..len).map(|_| words[dice.next().unwrap() as usize % words.len()]));
            line.push(if dice.next().unwrap() % 2 == 0 { '，' } else { '。' });
        }
        out.push(line + "。");
    }
    out
}

fn book(id: u64, chapters: impl Iterator<Item = u32>) -> Vec<String> {
    chapters.flat_map(|n| chapter(id, n)).collect()
}

fn gbk(text: &str) -> Vec<u8> {
    encoding_rs::GB18030.encode(text).0.into_owned()
}

fn docx(lines: &[String]) -> Vec<u8> {
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let body: String = lines
        .iter()
        .map(|l| {
            // Word 常把一句话拆成好几截存
            let cut = l.char_indices().nth(l.chars().count() / 2).map_or(0, |c| c.0);
            format!("<w:p><w:r><w:t>{}</w:t></w:r><w:r><w:rPr><w:b/></w:rPr><w:t xml:space=\"preserve\">{}</w:t></w:r></w:p>", &l[..cut], &l[cut..])
        })
        .collect();
    zip.start_file("word/document.xml", zip::write::SimpleFileOptions::default()).unwrap();
    write!(zip, "<?xml version=\"1.0\" encoding=\"UTF-8\"?><w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\"><w:body>{body}</w:body></w:document>").unwrap();
    zip.finish().unwrap().into_inner()
}

/// 每行 36 个字硬换行，页首和页尾带页码的 PDF。另有专门测试核对有意义的页眉。
fn pdf(lines: &[String]) -> Vec<u8> {
    let mut rows: Vec<String> = Vec::new();
    for line in lines {
        rows.extend(line.chars().collect::<Vec<_>>().chunks(36).map(|c| c.iter().collect::<String>()));
    }
    let pages: Vec<&[String]> = rows.chunks(40).collect();
    let mut objects: Vec<Vec<u8>> = vec![
        b"<</Type/Catalog/Pages 2 0 R>>".to_vec(),
        format!("<</Type/Pages/Count {}/Kids[{}]>>", pages.len(), (0..pages.len()).map(|i| format!("{} 0 R ", 6 + i * 2)).collect::<String>()).into_bytes(),
        b"<</Type/Font/Subtype/Type0/BaseFont/STSong-Light/Encoding/UniGB-UCS2-H/DescendantFonts[4 0 R]>>".to_vec(),
        b"<</Type/Font/Subtype/CIDFontType0/BaseFont/STSong-Light/CIDSystemInfo<</Registry(Adobe)/Ordering(GB1)/Supplement 2>>/DW 1000/FontDescriptor 5 0 R>>".to_vec(),
        b"<</Type/FontDescriptor/FontName/STSong-Light/Flags 6/FontBBox[-25 -254 1000 880]/ItalicAngle 0/Ascent 880/Descent -120/CapHeight 880/StemV 93>>".to_vec(),
    ];
    for (i, page) in pages.iter().enumerate() {
        let mut text = String::from("BT /F1 13 Tf 40 810 Td 18 TL ");
        for row in std::iter::once(&format!("Page {}", i + 1)).chain(page.iter()).chain(std::iter::once(&format!("第 {} 页", i + 1))) {
            text += &format!("<{}> Tj T* ", row.encode_utf16().map(|u| format!("{u:04x}")).collect::<String>());
        }
        text += "ET";
        objects.push(format!("<</Type/Page/Parent 2 0 R/MediaBox[0 0 595 842]/Resources<</Font<</F1 3 0 R>>>>/Contents {} 0 R>>", 7 + i * 2).into_bytes());
        objects.push(format!("<</Length {}>>stream\n{text}\nendstream", text.len()).into_bytes());
    }
    let mut out = b"%PDF-1.5\n".to_vec();
    let mut places = Vec::new();
    for (i, object) in objects.iter().enumerate() {
        places.push(out.len());
        out.extend(format!("{} 0 obj\n", i + 1).bytes().chain(object.iter().copied()).chain(*b"\nendobj\n"));
    }
    let start = out.len();
    out.extend(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).bytes());
    out.extend(places.iter().flat_map(|p| format!("{p:010} 00000 n \n").into_bytes()));
    out.extend(format!("trailer<</Size {}/Root 1 0 R>>\nstartxref\n{start}\n%%EOF", objects.len() + 1).bytes());
    out
}

fn names(groups: &[Group]) -> Vec<Vec<String>> {
    let mut out: Vec<Vec<String>> = groups
        .iter()
        .map(|g| {
            let mut l: Vec<String> = g.items.iter().map(|i| i.name.clone()).collect();
            l[1..].sort();
            l
        })
        .collect();
    out.sort();
    out
}
fn item<'a>(groups: &'a [Group], name: &str) -> &'a Item {
    groups.iter().flat_map(|g| &g.items).find(|i| i.name == name).unwrap_or_else(|| panic!("没有 {name}"))
}
fn facts(groups: &[Group], name: &str) -> TextFacts {
    item(groups, name).text.unwrap()
}
fn delete(snap: &mut Snapshot, groups: &[Group], keys: &[u32]) -> Outcome {
    let plan = remove::plan_similar(snap, groups, keys, Action::Delete);
    let out = remove::execute(snap, &plan, &Control::default(), &Progress::default(), &mut Log::open(&test_log_path(snap)));
    remove::apply(snap, &out);
    out
}

#[test]
fn line_wraps_do_not_split_the_same_text_into_many_candidates() {
    let lab = Lab::new("line-wraps");
    let body = WORDS.repeat(7);
    for n in 1..=305 {
        let mut split = body.clone();
        split.insert(n * 3, '\n');
        lab.write(&format!("{n}.txt"), split.as_bytes());
    }
    let s = lab.scan(&["."]);
    assert!(s.pairs.is_empty() && s.skips.is_empty());
    assert_eq!(s.normalized[0].len(), 305);
    let v = view(&s);
    assert_eq!(v.docs[0].items.len(), 305);
    assert!(v.docs[0].items.iter().all(|i| !i.tick && i.text.unwrap().only == 0));
}

#[test]
fn every_quote_has_direct_matches_even_after_changing_the_preferred_document() {
    let lab = Lab::new("many-quotes");
    for n in 0..501 {
        let dir = if n == 401 { "优先" } else { "其余" };
        lab.write(&format!("{dir}/{n}.txt"), format!("{WORDS}本次报价为人民币{}元整。", 15000 + n).as_bytes());
    }
    let mut s = lab.scan(&["."]);
    let prefs = Prefs { priority: vec![lab.path("优先")], ..Default::default() };
    let v = build(&s, &prefs);
    assert_eq!(s.pairs.len(), 501 * 500 / 2);
    assert!(s.skips.is_empty() && !s.stats.limited);
    assert_eq!((v.docs.len(), v.docs[0].items.len()), (1, 501));
    assert_eq!(v.docs[0].items[0].name, "401.txt");
    assert!(v.docs[0].items[1..].iter().all(|i| !i.tick && i.text.is_some_and(|f| (f.only, f.lacks) == (1, 1))));
    s.files[v.docs[0].items[0].key as usize].gone = true;
    assert_eq!(view(&s).docs[0].items.len(), 500);
}

#[test]
fn word_columns_headers_and_footers_are_text_too() {
    let package = |qty: &str, price: &str, title: &str, total: &str| {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (part, xml) in [
            ("document", format!("<w:p><w:r><w:t>{WORDS}检测仪</w:t><w:tab/><w:t>{qty}</w:t><w:tab/><w:t>{price}</w:t></w:r></w:p>")),
            ("header1", format!("<w:p><w:r><w:t>金额为{title}元</w:t></w:r></w:p>")),
            ("footer1", format!("<w:p><w:r><w:t>合计{total}元</w:t></w:r></w:p>")),
        ] {
            zip.start_file(format!("word/{part}.xml"), zip::write::SimpleFileOptions::default()).unwrap();
            write!(zip, "{xml}").unwrap();
        }
        zip.finish().unwrap().into_inner()
    };
    let lab = Lab::new("word-table");
    let doc = package("1", "2345", "3000", "100");
    let a = lab.write("A.docx", &doc);
    let renamed = lab.write("0.doc", &doc);
    let text = |path: &str| texts::open(path, &Control::default()).unwrap().0;
    assert_eq!(text(&a), text(&renamed));
    assert!(text(&a).contains("1\t2345"));
    for (n, other) in [
        package("12", "345", "3000", "100"),
        package("1", "2345", "3500", "100"),
        package("1", "2345", "3000", "200"),
    ].into_iter().enumerate() {
        let b = lab.write(&format!("B{n}.docx"), &other);
        let d = difference::compare(text(&a), text(&b));
        assert!(d.a.only > 0 && d.b.only > 0 && !d.places.is_empty(), "{d:?}");
    }
    let v = view(&lab.scan(&["."]));
    assert_eq!(v.docs[0].items.len(), 5);
    assert!(v.docs[0].items.iter().all(|i| !i.tick));
}

#[test]
fn signs_and_unmarked_chinese_utf16_survive_document_loading() {
    let lab = Lab::new("pricing");
    for (n, (a, b)) in [("-3000元", "+3000元"), ("-20℃", "+20℃"), ("1.200", "1,200"), ("100%", "100")].into_iter().enumerate() {
        let make = |value: &str| format!("{WORDS}本次调整为{value}。");
        let d = difference::compare(make(a), make(b));
        assert_eq!((d.a.only, d.b.only, d.places.len()), (1, 1, 1), "{n}");
    }
    let body: String = WORDS.repeat(2).chars().filter(|c| !(*c as u16).to_le_bytes().contains(&0)).collect();
    lab.write("有编码标记对照.txt", body.as_bytes());
    for (i, bytes) in [u16::to_le_bytes, u16::to_be_bytes].into_iter().enumerate() {
        let p = lab.write(&format!("{i}.txt"), &body.encode_utf16().flat_map(bytes).collect::<Vec<_>>());
        assert_eq!(texts::open(&p, &Control::default()).unwrap().0.trim(), body);
    }
    let s = lab.scan(&["."]);
    assert_eq!(s.normalized[0].len(), 3);
}

#[test]
fn short_quote_rows_are_candidates_even_with_extra_rows() {
    for material in ["电缆", "熔断器", "Fuse\tpcs"] {
        let lab = Lab::new("short-row");
        let quote = |count: usize, base: usize| (1..=count)
            .map(|n| format!("{n}\t{material}\t{}\n", base+n)).collect::<String>();
        lab.write("A.txt", quote(30, 100).as_bytes());
        for rows in [30, 31] {
            lab.write("B.txt", quote(rows, 200).as_bytes());
            let snap = lab.scan(&["."]);
            let v = view(&snap);
            assert_eq!(v.docs.len(), 1, "{material} {rows}");
            assert!(v.docs[0].items.iter().all(|i| !i.tick));
            let price = facts(&v.docs, "A.txt");
            let diff = difference::compare(quote(30, 100), quote(rows, 200));
            assert_eq!(diff.a.only, 30);
            assert_eq!(diff.b.only, 30 + (rows-30) * if material == "熔断器" {5} else {4});
            if rows == 31 { assert_eq!(price.only, 30); }
        }
    }
}

#[test]
fn duplicate_clauses_and_changes_at_end_of_long_paragraph_are_visible() {
    let sentence = "主变低压侧断路器一台。";
    for n in 2..=7 {
        let a = format!("合同清单。{}{WORDS}", sentence.repeat(n));
        let b = format!("合同清单。{}{WORDS}", sentence.repeat(n-1));
        let d = difference::compare(a,b);
        assert_eq!((d.a.only, d.b.only, d.places.len(), d.moved), (10,0,1,0));
        assert!(d.places[0].a.pieces.iter().any(|p| p.only && p.text.contains("断路器")));
    }
    let paragraph = "本工程设备采购范围由甲乙双方最终确认".repeat(120);
    let d = difference::compare(format!("{paragraph}总计18000元"), format!("{paragraph}总计38000元"));
    let changed = |side: &difference::Side| side.pieces.iter().filter(|p| p.only).map(|p|p.text.as_str()).collect::<String>();
    assert_eq!(changed(&d.places[0].a),"18000");
    assert_eq!(changed(&d.places[0].b),"38000");
}

#[test]
fn combined_signs_units_and_checkbox_symbols_cannot_silently_disappear() {
    for (a,b) in [("≤-10℃","≥-10℃"), ("R≤R0","R≥R0"), ("-￥3,000","+￥3,000"),
                  ("100×20","100÷20"),("20℃","20℉"),("10MVar","10mVar"),("☑合格 □不合格","□合格 ☑不合格")] {
        let d=difference::compare(format!("{WORDS}{a}。"),format!("{WORDS}{b}。"));
        assert!(d.a.only>0 && d.b.only>0 && !d.places.is_empty(), "{a} {b}");
    }
    let sym = |code:&str| {
        let mut zip=zip::ZipWriter::new(Cursor::new(Vec::new()));
        zip.start_file("word/document.xml",zip::write::SimpleFileOptions::default()).unwrap();
        write!(zip,r#"<w:p><w:r><w:t>{WORDS}验收</w:t><w:sym w:font="Wingdings" w:char="{code}"/><w:t>合格</w:t></w:r></w:p>"#).unwrap();
        zip.finish().unwrap().into_inner()
    };
    let lab=Lab::new("symbol");
    let a=lab.write("A.docx",&sym("F0FE"));
    let b=lab.write("B.docx",&sym("F0A8"));
    let text=|p:&str|texts::open(p,&Control::default()).unwrap().0;
    assert!(text(&a).contains("☑合格") && text(&b).contains("□合格"));
}

#[test]
fn contract_symbols_and_units_reach_the_difference_view() {
    let lab = Lab::new("units");
    let make = |v:&str| format!("{WORDS}接地保护装置的技术指标为{v}。");
    for (a, b) in [
        ("≤4Ω", "≥4Ω"), ("+ 3000元", "- 3000元"), ("5 %", "5 ‰"),
        ("￥3000", "$3000"), ("20MW", "20mW"), ("20 MW", "20 mW"),
    ] {
        let d = difference::compare(make(a), make(b));
        assert_eq!((d.a.only, d.b.only, d.places.len()), (1, 1, 1), "{a} {b}");
    }
    let d = difference::compare(make("+ 3000"), make("+3000"));
    assert_eq!((d.a.only, d.b.only), (0, 0));
    let body = "甲方提供一套合同文本。乙方提供一张发票。".repeat(6);
    lab.write("对照.txt", body.as_bytes());
    for (n, endian) in [u16::to_le_bytes, u16::to_be_bytes].into_iter().enumerate() {
        lab.write(&format!("{n}.txt"), &body.encode_utf16().flat_map(endian).collect::<Vec<_>>());
    }
    let v = view(&lab.scan(&["."]));
    assert_eq!(v.docs[0].items.len(), 3);
    assert!(v.docs[0].items.iter().all(|i| !i.tick && i.text.unwrap().only == 0));
}

#[test]
fn dense_price_edits_only_mark_the_changed_tokens() {
    let lab = Lab::new("price-edits");
    let rows = |start: u32| (0..30).map(|n| format!("编号{n}单价为{}元。",start+n)).collect::<String>();
    lab.write("报价一.txt", rows(155).as_bytes());
    lab.write("报价二.txt", rows(255).as_bytes());
    let v = view(&lab.scan(&["."]));
    let item = &v.docs[0].items[1];
    assert_eq!((item.text.unwrap().only, item.text.unwrap().lacks), (30, 30));
    assert_eq!(item.score, Some(87.5));
    let contract = |who:&str,price:&str| format!("报价为人民币{who}需付{price}元。{WORDS}");
    let d = difference::compare(contract("甲方", "5000"), contract("乙方", "3000"));
    assert_eq!((d.a.only, d.b.only), (2, 2));
}

#[test]
fn a_short_complete_clause_in_a_long_document_is_not_lost() {
    let lab = Lab::new("short-clause");
    let clause = "甲方应在收到发票后五个工作日内付清全部合同款。若本项目设备存在质量缺陷，乙方负责承担更换及运输费用。所有替换件质保期另行计算。";
    let block = WORDS.repeat(1300);
    lab.write("条款.txt", clause.as_bytes());
    lab.write("正文.txt", format!("{block}{clause}{block}").as_bytes());
    let cache = memory();
    for _ in 0..2 {
        let s = lab.try_scan(Mode::Find, &["."], &cache).unwrap();
        let v = view(&s);
        assert_eq!(v.docs[0].items.len(), 2);
        assert_eq!(facts(&v.docs,"条款.txt").only, 0);
        assert!(s.skips.is_empty() && !s.stats.limited);
    }
}

#[test]
fn repeated_contract_terms_do_not_hide_a_price_change() {
    let lab = Lab::new("contract-price");
    let contract = |price: &str| {
        [("一", "三千"), ("二", price), ("三", "三千五百")].into_iter()
            .map(|(n, p)| format!("第{n}期每月租金为人民币{p}元整，乙方应当在每月五日之前付清。"))
            .collect::<String>()
    };
    let (a, b) = (contract("三千"), contract("三千五百"));
    lab.write("原件.txt", a.as_bytes());
    lab.write("修订.docx", &docx(std::slice::from_ref(&b)));
    let v = view(&lab.scan(&["."]));
    let f = facts(&v.docs, "原件.txt");
    assert_eq!((f.only, f.lacks), (2, 2));
    assert!(v.docs[0].items.iter().all(|i| !i.tick));
    let d = difference::compare(a, b);
    assert_eq!((d.a.only, d.b.only, d.places.len(), d.moved), (2, 2, 1, 0));
    let changed: String = d.places[0].b.pieces.iter().filter(|p| p.only).map(|p| p.text.as_str()).collect();
    assert_eq!(changed, "五百");
}

#[test]
fn repeated_amount_rows_at_pdf_page_edges_are_compared() {
    let lab = Lab::new("pdf-price");
    let bills = |second: u32| {
        let rows: Vec<String> = (0..120).map(|n| {
            if n % 40 == 0 {
                format!("本期应付金额为人民币{}元整", if n == 40 { second } else { 1000 + n * 50 })
            } else {
                format!("第{n}项材料验收记录已整理完毕。")
            }
        }).collect();
        pdf(&rows)
    };
    let a = lab.write("原件.pdf", &bills(2000));
    let b = lab.write("修订.pdf", &bills(9000));
    let read = |path: &str| texts::open(path, &Control::default()).unwrap().0;
    let d = difference::compare(read(&a), read(&b));
    assert_eq!((d.a.only, d.b.only, d.places.len()), (1, 1, 1));
    let v = view(&lab.scan(&["."]));
    let f = v.docs[0].items[1].text.unwrap();
    assert_eq!((f.only, f.lacks), (1, 1));
}

#[test]
fn large_normalized_group_is_not_limited_by_the_candidate_budget() {
    let lab = Lab::new("many-docs");
    for n in 0..305 {
        let dir = if n == 302 { "指定" } else { "普通" };
        lab.write(&format!("{dir}/{n}.txt"), format!("{WORDS}{}", " ".repeat(n)).as_bytes());
    }
    let cache = memory();
    for _ in 0..2 {
        let mut snap = lab.try_scan(Mode::Find, &["."], &cache).unwrap();
        let prefs = Prefs { priority: vec![lab.path("指定")], ..Default::default() };
        let v = build(&snap, &prefs);
        assert_eq!(snap.stats.docs, Some(305));
        assert_eq!(snap.normalized.len(), 1);
        assert_eq!(snap.normalized[0].len(), 305);
        assert!(snap.pairs.is_empty());
        assert!(v.groups.is_empty());
        assert_eq!((v.docs.len(), v.docs[0].items.len()), (1, 305));
        assert_eq!(v.docs[0].items[0].name, "302.txt");
        assert!(v.docs[0].items.iter().all(|i| !i.tick && i.text.is_some_and(|t| t.only == 0 && t.lacks == 0)));
        let keys = [item(&v.docs, "0.txt").key];
        assert_eq!(remove::plan_similar(&snap, &v.docs, &keys, Action::Delete).summary.files, 1);
        assert!(remove::plan(&snap, &keys, Action::Delete).is_empty());
        // 删掉最初的代表后，其余成员仍应能分组。
        let representative = snap.normalized[0][0];
        snap.files.iter_mut().find(|f| f.content == representative).unwrap().gone = true;
        assert_eq!(build(&snap, &prefs).docs[0].items.len(), 304);
    }
}

#[test]
fn shorter_novel_is_recognised_as_part_of_the_longer_one() {
    let lab = Lab::new("novel");
    lab.write("小说/全集.txt", book(1, 1..=12).join("\r\n").as_bytes());
    lab.write("小说/前十章.txt", &gbk(&book(1, 1..=10).join("\n\n　　")));
    lab.write("小说/后半.txt", book(1, 5..=14).join("\n").as_bytes());
    lab.write("小说/带广告.txt", (book(1, 1..=8).join("\n") + "\n更多好书请到某某书屋下载").as_bytes());
    lab.write("小说/另一本.txt", book(2, 1..=12).join("\n").as_bytes());
    lab.write("小说/太短.txt", "只有这么几个字".as_bytes());
    let snap = lab.scan(&["."]);
    let v = view(&snap);
    assert_eq!(names(&v.docs), [["全集.txt", "前十章.txt", "后半.txt", "带广告.txt"]]);
    let g = &v.docs[0];
    assert_eq!(g.why, Why::MostText);
    assert!(g.items[0].keep && g.items.iter().all(|i| !i.tick), "文档一律不自动勾选");
    assert_eq!(snap.stats.docs, Some(6));
    // 前十章：一个字不少，全在全集里；全集多两章
    let (short, tail, ad) = (facts(&v.docs, "前十章.txt"), facts(&v.docs, "后半.txt"), facts(&v.docs, "带广告.txt"));
    let two: usize = book(1, 11..=12).iter().map(|l| chachong_lib::words::tokens(l).len()).sum();
    assert_eq!((short.only, short.lacks as usize), (0, two));
    assert_eq!(item(&v.docs, "前十章.txt").score, Some(100.0));
    // 后半：13、14 两章全集没有，要如实说
    let extra: usize = book(1, 13..=14).iter().map(|l| chachong_lib::words::tokens(l).len()).sum();
    assert_eq!(tail.only as usize, extra);
    assert!(item(&v.docs, "后半.txt").score.unwrap() < 85.0);
    assert_eq!(ad.only, 12);

    // 优先文件夹里的先留，字数多的也如实标出缺多少
    lab.write("收藏/前九章.txt", book(1, 1..=9).join("\n").as_bytes());
    let snap = lab.scan(&["."]);
    let v = build(&snap, &Prefs { priority: vec![lab.path("收藏")], ..Default::default() });
    assert_eq!((v.docs[0].items[0].name.as_str(), v.docs[0].why), ("前九章.txt", Why::Priority));
    assert!(facts(&v.docs, "全集.txt").only > 0 && facts(&v.docs, "全集.txt").lacks == 0);
    // 严格一档只留下几乎全包含的
    let v = build(&snap, &Prefs { level: Level::Strict, ..Default::default() });
    assert_eq!(names(&v.docs), [["全集.txt", "前九章.txt", "前十章.txt", "带广告.txt"]]);
}

#[test]
fn text_word_and_pdf_are_compared_with_each_other() {
    let lab = Lab::new("formats");
    let (long, short) = (book(3, 1..=12), book(3, 1..=10));
    lab.write("稿子.docx", &docx(&long));
    lab.write("稿子.pdf", &pdf(&long));
    lab.write("稿子.txt", &gbk(&long.join("\r\n")));
    lab.write("旧稿.docx", &docx(&short));
    lab.write("旧稿.pdf", &pdf(&short));
    lab.age("稿子.docx", 1);
    lab.age("稿子.pdf", 9);
    lab.age("稿子.txt", 5);
    lab.write("~$稿子.docx", &bytes(1, 162));
    lab.write("很旧.doc", &bytes(2, 9000));
    lab.write("坏的.docx", &bytes(3, 9000));
    lab.write("坏的.pdf", &[b"%PDF-1.4\n", bytes(4, 9000).as_slice()].concat());
    lab.write("扫描件.pdf", &pdf(&[]));
    let snap = lab.scan(&["."]);
    let v = view(&snap);
    assert_eq!(names(&v.docs).len(), 1, "{:?}", names(&v.docs));
    // 字数一样多时留日期最新的
    assert_eq!(v.docs[0].items[0].name, "稿子.docx");
    for name in ["稿子.pdf", "稿子.txt"] {
        assert_eq!((facts(&v.docs, name).only, facts(&v.docs, name).lacks), (0, 0), "{name}");
    }
    for name in ["旧稿.docx", "旧稿.pdf"] {
        assert_eq!(facts(&v.docs, name).only, 0, "{name}");
        assert!(facts(&v.docs, name).lacks > 500);
    }
    let mut skips: Vec<(String, Reason)> = snap.skips.iter().map(|s| (s.path.rsplit('\\').next().unwrap().into(), s.reason)).collect();
    skips.sort();
    let want = [("坏的.docx", Reason::NoText), ("坏的.pdf", Reason::NoText), ("很旧.doc", Reason::OldWord), ("扫描件.pdf", Reason::NoText)];
    let mut want: Vec<(String, Reason)> = want.map(|(n, r)| (n.to_string(), r)).to_vec();
    want.sort();
    assert_eq!(skips, want);

    // 只剩格式不同的几份时，理由是“最新”
    let d = difference::compare(texts::open(&lab.path("旧稿.pdf"), &Control::default()).unwrap().0, texts::open(&lab.path("稿子.docx"), &Control::default()).unwrap().0);
    // 追加的两章超过单页上限，续页也必须显示，不能在 1,500 字处把后文截掉。
    assert_eq!((d.a.only, d.b.chapters.len(), d.places.len(), d.more_places), (0, 2, 2, 0));
    assert!(d.places.iter().all(|p| p.a.pieces.is_empty() && p.b.more == 0 && p.b.pieces.iter().any(|t| t.only)));
    let shown: String = d.places.iter().flat_map(|p| &p.b.pieces)
        .map(|piece| piece.text.as_str()).collect::<String>().replace("……", "");
    assert!(shown.contains("第11章") && shown.contains("第12章"));
    assert!(shown.trim_end().ends_with(long.last().unwrap().trim_end()));
    export::write(&PathBuf::from(lab.path("清单.xlsx")), &snap, &v, &Ticks { finished: snap.finished, ..Default::default() }).unwrap();
}

#[test]
fn cached_documents_are_unverified_while_locked_and_restored_after_unlock() {
    let lab = Lab::new("docs-again");
    for n in 0..4 {
        lab.write(&format!("甲/{n}.txt"), book(10 + n, 1..=6).join("\n").as_bytes());
        lab.write(&format!("乙/{n}.docx"), &docx(&book(10 + n, 1..=5)));
    }
    let cache = Cache::open(&PathBuf::from(lab.path("记录.db"))).unwrap();
    let first = view(&lab.try_scan(Mode::Find, &["甲", "乙"], &cache).unwrap());
    let locks: Vec<_> = (0..4)
        .flat_map(|n| [format!("甲/{n}.txt"), format!("乙/{n}.docx")])
        .map(|r| fs::OpenOptions::new().read(true).share_mode(0).open(verbatim(&lab.path(&r))).unwrap())
        .collect();
    let locked = lab.try_scan(Mode::Find, &["甲", "乙"], &cache).unwrap();
    assert_eq!(locked.skips.iter().filter(|s| s.reason == chachong_lib::winfs::Reason::InUse).count(), locks.len());
    assert!(view(&locked).docs.is_empty());
    drop(locks);
    let snap = lab.try_scan(Mode::Find, &["甲", "乙"], &cache).unwrap();
    let second = view(&snap);
    assert_eq!(snap.stats.skipped, 0, "{:?}", snap.skips);
    assert_eq!((first.docs.len(), names(&first.docs)), (4, names(&second.docs)));
    for n in 0..4 {
        assert_eq!(facts(&first.docs, &format!("{n}.docx")), facts(&second.docs, &format!("{n}.docx")));
    }
    // 对比两个文件夹时不比文字
    assert!(view(&lab.compare("甲", "乙")).docs.is_empty());
}

#[test]
fn deleting_documents_is_as_careful_as_pictures() {
    let lab = Lab::new("docs-delete");
    lab.write("全.txt", book(20, 1..=9).join("\n").as_bytes());
    lab.write("少.txt", book(20, 1..=7).join("\n").as_bytes());
    lab.write("少.docx", &docx(&book(20, 1..=7)));
    lab.write("软件/a.dll", &bytes(1, 900));
    lab.write("软件/少.pdf", &pdf(&book(20, 1..=7)));
    let mut snap = lab.scan(&["."]);
    let v = view(&snap);
    assert_eq!(v.docs[0].items.len(), 4);
    let all: Vec<u32> = v.docs[0].items.iter().map(|i| i.key).collect();
    assert_eq!(delete(&mut snap, &v.docs, &all).files, 0, "全勾上一个都不能删");
    // “相同文件”里不能拿它当证据
    assert!(remove::plan(&snap, &all[..2], Action::Delete).is_empty());
    // 要留的那份改了一个字，就不删
    let good = fs::read(verbatim(&lab.path("全.txt"))).unwrap();
    lab.write("全.txt", &[good.as_slice(), b"."].concat());
    let picked = [item(&v.docs, "少.txt").key, item(&v.docs, "少.docx").key, item(&v.docs, "少.pdf").key];
    assert_eq!(delete(&mut snap, &v.docs, &picked).files, 0);
    lab.write("全.txt", &good);
    lab.write("少.docx", &docx(&book(20, 1..=6)));
    let out = delete(&mut snap, &v.docs, &picked[..2]);
    assert_eq!((out.files, out.problems.len()), (1, 1), "{:?}", out.problems);
    assert!(lab.exists("全.txt") && lab.exists("少.docx") && !lab.exists("少.txt") && lab.exists("软件/少.pdf"));
}

/// 随机造、随机勾、真的删：每组至少剩一份，没勾的一个都不能少；说“全在里面”的必须真的全在
#[test]
fn random_document_deletes_never_empty_a_group() {
    let (mut deleted, mut stopped, mut contained) = (0, 0, 0);
    for round in 0..10u64 {
        let lab = Lab::new("docs-random");
        let dice = bytes(7000 + round, 400);
        let mut ranges = std::collections::HashMap::new();
        for (i, d) in dice[..70].chunks_exact(5).enumerate() {
            let (id, from) = (round * 10 + d[0] as u64 % 3 + 100, 1 + d[1] as u32 % 3);
            let to = from + 3 + d[2] as u32 % 5;
            let lines = book(id, from..=to);
            let (name, data) = match d[3] % 3 {
                0 => (format!("{i}.txt"), if d[4] % 2 == 0 { gbk(&lines.join("\n")) } else { lines.join("\r\n").into_bytes() }),
                1 => (format!("{i}.docx"), docx(&lines)),
                _ => (format!("{i}.pdf"), pdf(&lines)),
            };
            lab.write(&format!("{}/{name}", ["甲", "乙/深"][d[4] as usize % 2]), &data);
            ranges.insert(name, (id, from, to));
        }
        let mut snap = lab.scan(&["."]);
        let v = view(&snap);
        for g in &v.docs {
            let keep = ranges[&g.items[0].name];
            for i in &g.items[1..] {
                let (id, from, to) = ranges[&i.name];
                assert_eq!(id, keep.0, "不是同一本书");
                let inside = from >= keep.1 && to <= keep.2;
                assert_eq!(i.text.unwrap().only == 0, inside, "{} {:?} {keep:?}", i.name, ranges[&i.name]);
                contained += inside as usize;
            }
        }
        let paths: Vec<String> = (0..snap.files.len() as u32).map(|k| snap.file_path(k)).collect();
        let chosen: HashSet<u32> =
            v.docs.iter().flat_map(|g| &g.items).enumerate().filter(|(n, _)| dice[80 + n] < 190).map(|(_, i)| i.key).collect();
        let out = delete(&mut snap, &v.docs, &chosen.iter().copied().collect::<Vec<_>>());
        let there = |k: u32| Path::new(&verbatim(&paths[k as usize])).exists();
        let canonical = |i: &Item| {
            let c = snap.files[i.key as usize].content;
            snap.normalized.iter().find(|s| s.contains(&c)).map_or(c, |s| s[0])
        };
        let direct = |i: &Item, j: &Item| {
            let (a, b) = (canonical(i), canonical(j));
            a == b || snap.pairs.iter().any(|p| p.missing.is_some() && p.score >= Level::Normal.lowest_text()
                && ((a, b) == (p.a, p.b) || (a, b) == (p.b, p.a)))
        };
        for g in &v.docs {
            assert!(g.items.iter().any(|i| there(i.key)));
            for i in &g.items {
                let can_delete = chosen.contains(&i.key) && g.items.iter().any(|j| !chosen.contains(&j.key) && direct(i, j));
                assert_eq!(!there(i.key), can_delete, "只能删除与保留文档直接比中的文件：{}", i.name);
            }
        }
        assert!((0..paths.len() as u32).all(|k| chosen.contains(&k) || there(k)), "没勾的被删了");
        deleted += out.files;
        stopped += out.problems.len();
    }
    assert!(deleted > 40 && contained > 20, "删了 {deleted}，挡下 {stopped}，包含 {contained}");
}
