//! 把结果导出成 Excel 表格。

use std::collections::{HashMap, HashSet};
use std::path::Path;

use chrono::{Local, TimeZone};
use rust_xlsxwriter::{Format, FormatAlign, Workbook, Worksheet, XlsxError};

use crate::model::{Mode, Part, Snapshot};
use crate::store::Ticks;
use crate::view::*;

/// Excel 一张表最多 1048576 行，留出表头
const ROWS_PER_SHEET: u32 = 1_000_000;

pub fn size_text(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.2} {}", UNITS[unit])
    }
}

/// Excel 用“1900 年起的天数”存日期，按本地时间换算
fn excel_date(millis: i64) -> Option<f64> {
    let local = Local.timestamp_millis_opt(millis).single()?;
    let naive = local.naive_local().and_utc().timestamp_millis();
    let days = naive as f64 / 86_400_000.0 + 25_569.0;
    (days >= 1.0).then_some(days)
}

fn note(item: &Item) -> String {
    let mut notes = Vec::new();
    if let Some(warning) = item.media_warning.as_deref() {
        notes.push(warning);
    }
    for (flag, text) in [
        (FLAG_PROGRAM, "在程序文件夹里"),
        (FLAG_PROJECT, "在项目文件夹里"),
        (FLAG_APP_DATA, "在软件数据文件夹里"),
        (FLAG_HARD_LINK, "硬链接，删了不省空间"),
        (FLAG_STREAM, "有附加数据流或未能核实，不自动勾选"),
        (FLAG_FORMAT, "副本的文件格式不一致，请先检查"),
        (FLAG_RUNS, "可执行文件，不自动勾选"),
        (FLAG_MAYBE_SAME, "可能是同一个文件的两条路径"),
        (FLAG_NO_RECYCLE, "所在的盘没有回收站"),
        (FLAG_PRIORITY, "在优先文件夹里"),
    ] {
        if item.flags & flag != 0 {
            notes.push(text);
        }
    }
    notes.join("；")
}

/// 片段在长视频里的位置：“12:30 到 14:05”
fn places(parts: &[Part]) -> String {
    let clock = |s: f32| {
        let s = s.max(0.0).round() as u32;
        if s >= 3600 {
            format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
        } else {
            format!("{}:{:02}", s / 60, s % 60)
        }
    };
    parts.iter().map(|p| format!("{} 到 {}", clock(p.at), clock(p.at + p.seconds))).collect::<Vec<_>>().join("；")
}

/// AI 找到的一份和留下的那份有什么不同
fn changes(facts: &AiFacts) -> String {
    let mut out = Vec::new();
    if let Some(share) = facts.part {
        out.push(format!("只是留下那份里的一块，约占 {share:.0}%"));
    }
    if let Some(share) = facts.more {
        out.push(format!("画面比留下的更全，留下的约占它 {share:.0}%"));
    }
    if facts.mirrored {
        out.push("翻转过".into());
    }
    if facts.turned {
        out.push("转了方向".into());
    }
    if out.is_empty() {
        out.push("画面一样全，颜色或细节不同".into());
    }
    out.join("；")
}

fn song_notes(s: &SongFacts) -> String {
    let mut out = Vec::new();
    if let Some(warning) = &s.track_warning {
        out.push(warning.clone());
    }
    if s.other {
        out.push("曲子一样，录音不同（伴奏、现场、翻唱之类）".into());
    }
    if s.only > 0.0 {
        out.push(format!("约 {:.0} 秒留下的那份没有", s.only));
    }
    if s.lacks > 0.0 {
        out.push(format!("比留下的那份少约 {:.0} 秒", s.lacks));
    }
    if s.better {
        out.push("音质比留下的那份好".into());
    }
    if out.is_empty() {
        out.push("整首都在留下的那份里".into());
    }
    out.join("；")
}

fn setup_notes(s: &SetupFacts) -> String {
    let mut out = vec![match s.age {
        Age::Older => "比留下的旧",
        Age::Same => "版本相同，文件不同",
        Age::Newer => "比留下的新",
        Age::Unknown => "看不出新旧",
    }];
    if s.major {
        out.push("主版本不同，可能要一起留着");
    }
    if s.renamed {
        out.push("文件名不一样");
    }
    out.join("；")
}

struct Styles {
    head: Format,
    date: Format,
    number: Format,
    shade: Format,
    shade_date: Format,
    shade_number: Format,
}

fn start_sheet<'a>(book: &'a mut Workbook, name: &str, columns: &[(&str, f64)], head: &Format) -> Result<&'a mut Worksheet, XlsxError> {
    let sheet = book.add_worksheet().set_name(name)?;
    for (i, (title, width)) in columns.iter().enumerate() {
        sheet.write_string_with_format(0, i as u16, *title, head)?;
        sheet.set_column_width(i as u16, *width)?;
    }
    sheet.set_freeze_panes(1, 0)?;
    Ok(sheet)
}

/// 一类结果写成一张表；行数超过 Excel 的上限就接着写到下一张
#[allow(clippy::too_many_arguments)]
fn write_groups(
    book: &mut Workbook,
    title: &str,
    groups: &[Group],
    view: &View,
    ticked: &[u32],
    snap: &Snapshot,
    similar: bool,
    styles: &Styles,
) -> Result<(), XlsxError> {
    let ticked: HashSet<u32> = ticked.iter().copied().collect();
    let compare = snap.mode == Mode::Compare;
    let mut columns = vec![("组号", 7.0), ("处理", 9.0)];
    if compare {
        columns.push(("在哪边", 8.0));
    }
    columns.extend([("名称", 38.0), ("所在文件夹", 60.0), ("大小", 11.0), ("字节数", 16.0), ("修改日期", 17.0)]);
    let docs = title == "相似文档";
    let mut normal = HashMap::new();
    let mut differences = HashMap::new();
    if docs {
        for set in &snap.normalized {
            for &id in set { normal.insert(id, set[0]); }
        }
        for pair in &snap.pairs {
            if let Some((left, right)) = pair.missing {
                differences.insert((pair.a, pair.b), (left, right));
            }
        }
    }
    let content = |item: &Item| {
        let id = snap.files[item.key as usize].content;
        normal.get(&id).copied().unwrap_or(id)
    };
    let clips = title == "视频片段";
    let ai = title == "AI 认为像";
    let songs = title == "同一首歌";
    let setups = title == "新旧安装包";
    if docs {
        columns.extend([("字数", 11.0), ("留下的那份没有的字数", 20.0), ("留下的那份多出的字数", 20.0), ("实际参照文件", 64.0)]);
    } else if clips {
        columns.extend([("在长视频的什么位置", 30.0), ("找不到的秒数", 13.0), ("画面", 13.0), ("时长（秒）", 11.0)]);
    } else if ai {
        columns.extend([("位置对得上的程度", 17.0), ("画面有什么不同", 34.0), ("画面", 13.0), ("时长（秒）", 11.0)]);
    } else if songs {
        columns.extend([("和留下的比", 44.0), ("音质", 20.0), ("时长（秒）", 11.0)]);
    } else if setups {
        columns.extend([("和留下的比", 30.0), ("软件名", 30.0), ("版本", 16.0)]);
    } else if similar {
        columns.extend([("和留下的有多像", 15.0), ("画面", 13.0), ("时长（秒）", 11.0)]);
    }
    columns.push(("备注", 30.0));

    let plain = Format::new();
    let first = book.worksheets().len();
    let name = |n: usize| if n == 0 { title.to_string() } else { format!("{title} {}", n + 1) };
    start_sheet(book, &name(0), &columns, &styles.head)?;
    let mut row = 1;
    for (index, group) in groups.iter().enumerate() {
        if row + group.items.len() as u32 > ROWS_PER_SHEET {
            let done = book.worksheets().len() - first;
            start_sheet(book, &name(done), &columns, &styles.head)?;
            row = 1;
        }
        let at = book.worksheets().len() - 1;
        let sheet = book.worksheet_from_index(at)?;
        // 相邻两组深浅交替，一眼能看出哪些是一组
        let (text, date, number) = if index % 2 == 1 {
            (&styles.shade, &styles.shade_date, &styles.shade_number)
        } else {
            (&plain, &styles.date, &styles.number)
        };
        let remaining: Vec<_> = group.items.iter().filter(|i| !ticked.contains(&i.key)).collect();
        for item in &group.items {
            let mut col = 0;
            let mut next = || {
                col += 1;
                col - 1
            };
            sheet.write_number_with_format(row, next(), (index + 1) as f64, number)?;
            let state = if ticked.contains(&item.key) { "已勾选" } else { "保留" };
            sheet.write_string_with_format(row, next(), state, text)?;
            if compare {
                sheet.write_string_with_format(row, next(), if item.side == 0 { "A" } else { "B" }, text)?;
            }
            sheet.write_string_with_format(row, next(), &item.name, text)?;
            sheet.write_string_with_format(row, next(), &view.dirs[item.dir as usize], text)?;
            sheet.write_string_with_format(row, next(), size_text(item.size), text)?;
            sheet.write_number_with_format(row, next(), item.size as f64, number)?;
            match excel_date(item.mtime) {
                Some(days) => sheet.write_number_with_format(row, next(), days, date)?,
                None => sheet.write_string_with_format(row, next(), "", text)?,
            };
            if let (true, Some(text_facts)) = (docs, item.text) {
                sheet.write_number_with_format(row, next(), text_facts.chars as f64, number)?;
                // 与删除方案一样，按组内顺序找实际保留、且直接匹配的一份。
                let a = content(item);
                let comparison = remaining.iter().find_map(|reference| {
                    let b = content(reference);
                    let (only, lacks) = if a == b { (0, 0) } else {
                        if !group.direct.contains(&(a.min(b), a.max(b))) { return None; }
                        differences.get(&(a, b)).copied()
                            .or_else(|| differences.get(&(b, a)).map(|&(x, y)| (y, x)))?
                    };
                    Some((only, lacks, reference.key))
                });
                if let Some((only, lacks, reference)) = comparison {
                    for n in [only, lacks] {
                        sheet.write_number_with_format(row, next(), n as f64, number)?;
                    }
                    sheet.write_string_with_format(row, next(), snap.file_path(reference), text)?;
                } else {
                    for _ in 0..2 { sheet.write_string_with_format(row, next(), "未核验", text)?; }
                    sheet.write_string_with_format(row, next(), "没有直接匹配的保留文件", text)?;
                }
            } else if let Some(s) = &item.song {
                sheet.write_string_with_format(row, next(), if item.keep { "—".into() } else { song_notes(s) }, text)?;
                sheet.write_string_with_format(row, next(), format!("{}{}，{:.0} kbps", s.codec, if s.lossless { " 无损" } else { "" }, s.kbps), text)?;
                sheet.write_number_with_format(row, next(), s.seconds.round() as f64, number)?;
            } else if let Some(s) = &item.setup {
                sheet.write_string_with_format(row, next(), if item.keep { "—".into() } else { setup_notes(s) }, text)?;
                sheet.write_string_with_format(row, next(), &s.name, text)?;
                sheet.write_string_with_format(row, next(), &s.version, text)?;
            } else if similar {
                let like = item.score.map_or("—".to_string(), |s| format!("{}%", s.floor()));
                let media = item.media.clone().unwrap_or_default();
                if clips {
                    sheet.write_string_with_format(row, next(), item.clip.as_ref().map_or("—".into(), |c| places(&c.parts)), text)?;
                    sheet.write_number_with_format(row, next(), item.clip.as_ref().map_or(0.0, |c| c.missing.round() as f64), number)?;
                } else {
                    sheet.write_string_with_format(row, next(), like, text)?;
                }
                if ai {
                    sheet.write_string_with_format(row, next(), item.ai.as_ref().map_or("—".into(), changes), text)?;
                }
                sheet.write_string_with_format(row, next(), format!("{} × {}", media.width, media.height), text)?;
                if media.seconds > 0.0 {
                    sheet.write_number_with_format(row, next(), media.seconds.round() as f64, number)?;
                } else {
                    sheet.write_string_with_format(row, next(), "", text)?;
                }
            }
            sheet.write_string_with_format(row, next(), note(item), text)?;
            row += 1;
        }
        sheet.autofilter(0, 0, row - 1, columns.len() as u16 - 1)?;
    }
    Ok(())
}

pub fn write(path: &Path, snap: &Snapshot, view: &View, ticks: &Ticks) -> Result<(), String> {
    let run = || -> Result<(), XlsxError> {
        let mut book = Workbook::new();
        let gray = 0xF3F3F3;
        let styles = Styles {
            head: Format::new().set_bold().set_background_color(0xDDEBE6).set_align(FormatAlign::Left),
            date: Format::new().set_num_format("yyyy-mm-dd hh:mm"),
            number: Format::new().set_num_format("#,##0"),
            shade: Format::new().set_background_color(gray),
            shade_date: Format::new().set_num_format("yyyy-mm-dd hh:mm").set_background_color(gray),
            shade_number: Format::new().set_num_format("#,##0").set_background_color(gray),
        };
        let compare = snap.mode == Mode::Compare;
        write_groups(&mut book, "重复文件", &view.groups, view, &ticks.keys, snap, false, &styles)?;
        for (name, groups, keys) in [("相似图片", &view.images, &ticks.images), ("相似视频", &view.videos, &ticks.videos), ("视频片段", &view.clips, &ticks.clips), ("AI 认为像", &view.ai, &ticks.ai), ("相似文档", &view.docs, &ticks.docs), ("同一首歌", &view.songs, &ticks.songs), ("新旧安装包", &view.setups, &ticks.setups)] {
            if !groups.is_empty() {
                write_groups(&mut book, name, groups, view, keys.as_deref().unwrap_or(&[]), snap, true, &styles)?;
            }
        }

        let related = [("图片", &view.images), ("视频", &view.videos), ("视频片段", &view.clips), ("文档", &view.docs), ("AI", &view.ai),
            ("音乐", &view.songs), ("安装包", &view.setups)];
        if related.iter().any(|(_, gs)| gs.iter().any(|g| !g.related.is_empty())) {
            let sheet = start_sheet(&mut book, "其他直接匹配（仅供核对）",
                &[("分类", 12.0), ("文件", 65.0), ("直接匹配的文件", 65.0), ("分数", 14.0)], &styles.head)?;
            let mut row = 1;
            for (kind, groups) in related {
                for other in groups.iter().flat_map(|g| &g.related) {
                    sheet.write_string(row, 0, kind)?;
                    sheet.write_string(row, 1, snap.file_path(other.item.key))?;
                    sheet.write_string(row, 2, snap.file_path(other.via))?;
                    if other.score > 0.0 { sheet.write_number(row, 3, other.score as f64)?; }
                    row += 1;
                }
            }
        }
        let sheet = start_sheet(&mut book, "汇总", &[("项目", 26.0), ("内容", 80.0)], &styles.head)?;
        let time = Local.timestamp_millis_opt(snap.finished).single();
        let saving: u64 = view.groups.iter().map(|g| g.saving).sum();
        let mut lines = vec![
            ("扫描完成时间", time.map_or(String::new(), |t| t.format("%Y-%m-%d %H:%M").to_string())),
            ("扫描的文件夹", snap.roots.join("\n")),
            ("检查的文件", snap.stats.files.to_string()),
            ("重复的组数", view.groups.len().to_string()),
            ("最多能省出", size_text(saving)),
            ("相似图片的组数", view.images.len().to_string()),
            ("相似视频的组数", view.videos.len().to_string()),
            ("视频片段的组数", view.clips.len().to_string()),
            ("AI 认为像的组数", view.ai.len().to_string()),
            ("相似文档的组数", view.docs.len().to_string()),
            ("同一首歌的组数", view.songs.len().to_string()),
            ("新旧安装包的组数", view.setups.len().to_string()),
            ("没能检查的", snap.stats.skipped.to_string()),
        ];
        if snap.stats.limited {
            lines.push(("相似比对范围", "部分候选未逐一核对，请缩小范围复查".to_string()));
        }
        if snap.stats.skipped > snap.skips.len() as u64 {
            lines.push(("未完成的检查", format!("本表仅列出前 {} 条，请分目录复查。", snap.skips.len())));
        }
        if compare {
            for (side, stats) in ["A", "B"].iter().zip(&snap.stats.sides) {
                lines.push((
                    if *side == "A" { "A 里的文件" } else { "B 里的文件" },
                    format!("发现 {} 个，主内容匹配 {} 个，其中 {} 个含附加数据或附加数据未知。未匹配 {} 个，未核验 {} 个，另有 {} 个目录未能检查",
                        stats.files, stats.matched, stats.streams, stats.files.saturating_sub(stats.matched + stats.unchecked), stats.unchecked, stats.unknown_dirs),
                ));
            }
        }
        let wrap = Format::new().set_text_wrap().set_align(FormatAlign::Top);
        for (i, (label, value)) in lines.iter().enumerate() {
            sheet.write_string_with_format(i as u32 + 1, 0, *label, &wrap)?;
            sheet.write_string_with_format(i as u32 + 1, 1, value, &wrap)?;
        }

        if !snap.skips.is_empty() {
            let sheet = start_sheet(&mut book, "没能检查", &[("位置", 90.0), ("原因", 30.0)], &styles.head)?;
            for (i, skip) in snap.skips.iter().enumerate() {
                sheet.write_string(i as u32 + 1, 0, &skip.path)?;
                sheet.write_string(i as u32 + 1, 1, skip.reason.text())?;
            }
        }
        book.save(path)
    };
    run().map_err(|e| match e {
        XlsxError::IoError(io) if io.raw_os_error() == Some(32) => {
            "这个表格正在 Excel 里打开，请先关掉它，或者换个文件名".to_string()
        }
        other => format!("导出失败：{other}"),
    })
}
