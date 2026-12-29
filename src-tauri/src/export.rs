//! 把结果导出成 Excel 表格。

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{Local, TimeZone};
use rust_xlsxwriter::{Format, FormatAlign, Workbook, Worksheet, XlsxError};

use crate::model::{Alike, Mode, Pair, Part, Snapshot, Twin};
use crate::remove::{plan_similar, Action, Plan};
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
        (FLAG_STREAM, "有附加数据流、扩展属性或未能核实，不自动勾选"),
        (FLAG_FORMAT, "副本的文件格式不一致，请先检查"),
        (FLAG_ATTRIBUTES, "只读、隐藏或系统文件，不自动勾选"),
        (FLAG_DIR_ATTRIBUTES, "位于隐藏或系统目录中，不自动勾选"),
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

/// 位置检测有约一秒的边缘误差。反向对比也只能计入两份视频中实际存在的重叠区间。
fn clip_comparison(parts: &[Part], reverse: bool, seconds: f32, kept_seconds: f32) -> ClipFacts {
    let mut intervals: Vec<Part> = parts.iter().filter_map(|p| {
        let (from, at) = if reverse { (p.at, p.from) } else { (p.from, p.at) };
        let length = p.seconds.min(seconds - from).min(kept_seconds - at);
        (length > 0.0).then_some(Part { from, at, seconds: length })
    }).collect();
    intervals.sort_by(|x, y| x.from.total_cmp(&y.from));
    let (mut end, mut covered) = (0.0_f32, 0.0_f32);
    for p in &intervals {
        covered += (p.from + p.seconds - end.max(p.from)).max(0.0);
        end = end.max(p.from + p.seconds);
    }
    ClipFacts { parts: intervals, missing: (seconds - covered).max(0.0), sharper: false }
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
    if let Some(warning) = &s.machine_warning {
        out.push(warning.as_str());
    }
    if s.renamed {
        out.push("文件名不一样");
    }
    out.join("；")
}

#[derive(Clone, Copy, PartialEq)]
pub enum MediaList { Images, Videos, Ai, Songs }

#[derive(serde::Serialize)]
pub struct MediaCheck {
    pub score: f32,
    pub media_warning: Option<String>,
    pub ai: Option<AiFacts>,
    pub song: Option<SongFacts>,
}

fn key(a: u32, b: u32) -> (u32, u32) { (a.min(b), a.max(b)) }

/// 导出表和确认页共用。像素相同的图片共用画面比对结果，元数据仍取实际两份。
struct MediaPairs<'a> {
    snap: &'a Snapshot,
    list: MediaList,
    pixels: HashMap<u32, u32>,
    pairs: HashMap<(u32, u32), &'a Pair>,
    ai: HashMap<(u32, u32), &'a Alike>,
    songs: HashMap<(u32, u32), &'a Twin>,
}

impl<'a> MediaPairs<'a> {
    fn new(snap: &'a Snapshot, list: MediaList) -> Self {
        let mut result = Self {
            snap, list, pixels: HashMap::new(), pairs: HashMap::new(), ai: HashMap::new(), songs: HashMap::new(),
        };
        if matches!(list, MediaList::Images | MediaList::Ai) {
            for set in &snap.pixel_groups {
                for &id in set { result.pixels.insert(id, set[0]); }
            }
        }
        match list {
            MediaList::Songs => result.songs.extend(snap.songs.iter().map(|t| (key(t.a, t.b), t))),
            MediaList::Ai => result.ai.extend(snap.ai.iter().map(|p| (key(p.a, p.b), p))),
            _ => result.pairs.extend(snap.pairs.iter().filter(|p| p.missing.is_none()).map(|p| (key(p.a, p.b), p))),
        }
        result
    }

    fn content(&self, id: u32) -> u32 {
        self.pixels.get(&id).copied().unwrap_or(id)
    }

    fn check(&self, victim: u32, keeper: u32) -> Option<MediaCheck> {
        let id = |f: u32| self.snap.files[f as usize].content;
        let (a, b) = (self.content(id(victim)), self.content(id(keeper)));
        let current = &self.snap.contents[id(victim) as usize];
        let kept = &self.snap.contents[id(keeper) as usize];
        let ids = key(a, b);
        let mut check = MediaCheck { score: 100.0, media_warning: None, ai: None, song: None };
        if self.list == MediaList::Songs {
            let (only, lacks) = if a == b { (0.0, 0.0) } else {
                let t = self.songs.get(&ids)?;
                check.score = t.score;
                if a == t.a { t.gone } else { (t.gone.1, t.gone.0) }
            };
            check.song = Some(song_facts(current.song.as_ref()?, kept.song.as_ref()?, only, lacks, check.score < crate::songs::SAME,
                a != b && self.songs.get(&ids).is_some_and(|t| t.speed_adjusted)));
            return Some(check);
        }
        let mut mask = 0;
        if a == b && self.list == MediaList::Ai {
            check.ai = Some(AiFacts { mirrored: false, turned: false, part: None, more: None });
        } else if a != b {
            if self.list == MediaList::Ai {
                let p = self.ai.get(&ids)?;
                let share = Some(p.place.w * p.place.h * 100.0).filter(|s| *s < 96.0);
                let inside = (p.a == a) == p.first_inside;
                check.score = p.score;
                check.ai = Some(AiFacts { mirrored: p.place.mirrored, turned: p.place.turns != 0,
                    part: share.filter(|_| inside), more: share.filter(|_| !inside) });
            } else {
                let p = self.pairs.get(&ids)?;
                check.score = p.score;
                mask = p.differing_frames;
            }
        }
        check.media_warning = media_warning(current.media.as_ref()?, kept.media.as_ref()?, mask, a == b);
        if victim != keeper && crate::remove::guarded(self.snap, keeper) {
            let notes = check.media_warning.get_or_insert_with(String::new);
            if !notes.is_empty() { notes.push('，'); }
            notes.push_str("实际保留文件受保护，请另行核实备份");
        }
        Some(check)
    }
}

/// 只取本次获准处理的项目，并按方案指定的保留文件确定方向。
pub fn media_checks(snap: &Snapshot, list: MediaList, plan: &Plan) -> HashMap<u32, MediaCheck> {
    let media = MediaPairs::new(snap, list);
    plan.keepers.iter().filter_map(|(&victim, &keeper)| Some((victim, media.check(victim, keeper)?))).collect()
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
    // 实际能作保留依据的文件由删除方案决定，不能直接沿用自动建议的方向。
    let keepers = if similar && !ticked.is_empty() {
        plan_similar(snap, groups, ticked, Action::Delete).keepers
    } else { HashMap::new() };
    let ticked: HashSet<u32> = ticked.iter().copied().collect();
    let compare = snap.mode == Mode::Compare;
    let mut columns = vec![("组号", 7.0), ("处理", 9.0)];
    if compare {
        columns.push(("在哪边", 8.0));
    }
    columns.extend([("名称", 38.0), ("所在文件夹", 60.0), ("大小", 11.0), ("字节数", 16.0), ("修改日期", 17.0)]);
    let docs = title == "相似文档";
    let mut normal = HashMap::new();
    let clips = title == "视频片段";
    let ai = title == "AI 认为像";
    let songs = title == "同一首歌";
    let setups = title == "新旧安装包";
    let media = match title {
        "相似图片" => Some(MediaList::Images),
        "相似视频" => Some(MediaList::Videos),
        "AI 认为像" => Some(MediaList::Ai),
        "同一首歌" => Some(MediaList::Songs),
        _ => None,
    }.map(|list| MediaPairs::new(snap, list));
    if docs {
        for set in &snap.normalized {
            for &id in set { normal.insert(id, set[0]); }
        }
    }
    let content = |key: u32| {
        let id = snap.files[key as usize].content;
        media.as_ref().map_or_else(|| normal.get(&id).copied().unwrap_or(id), |m| m.content(id))
    };
    let mut pairs = HashMap::new();
    let mut clips_by_key = HashMap::new();
    if clips {
        clips_by_key.extend(snap.clips.iter().map(|p| (key(p.a, p.b), p)));
    } else if docs {
        pairs.extend(snap.pairs.iter().filter(|p| p.missing.is_some()).map(|p| (key(p.a, p.b), p)));
    }
    if docs {
        columns.extend([("字数", 11.0), ("留下的那份没有的字数", 20.0), ("留下的那份多出的字数", 20.0)]);
    } else if clips {
        columns.extend([("在参照视频中的位置", 30.0), ("本片未匹配秒数（约）", 22.0), ("画面", 13.0), ("时长（秒）", 11.0)]);
    } else if ai {
        columns.extend([("位置对得上的程度", 17.0), ("画面有什么不同", 34.0), ("画面", 13.0), ("时长（秒）", 11.0)]);
    } else if songs {
        columns.extend([("和留下的比", 44.0), ("音质", 20.0), ("时长（秒）", 11.0)]);
    } else if setups {
        columns.extend([("和留下的比", 30.0), ("软件名", 30.0), ("版本", 16.0)]);
    } else if similar {
        columns.extend([("和留下的有多像", 15.0), ("画面", 13.0), ("时长（秒）", 11.0)]);
    }
    if similar { columns.push(("实际参照文件", 64.0)); }
    columns.push(("备注", 44.0));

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
        let first = group.items.iter().find(|i| !ticked.contains(&i.key));
        for item in &group.items {
            let a = content(item.key);
            let reference = if ticked.contains(&item.key) {
                keepers.get(&item.key).copied()
            } else {
                // 未勾选的行也保留其直接对比结果。不能与第一份直接比较时仅列自身。
                first.filter(|r| content(r.key) == a || group.direct.contains(&key(a, content(r.key))))
                    .map(|r| r.key).or(Some(item.key))
            };
            let b = reference.map(content).unwrap_or(a);
            let ids = key(a, b);
            let current = &snap.contents[a as usize];
            let kept = &snap.contents[b as usize];
            let own = reference == Some(item.key);
            let mut verified = reference.is_some();
            let mut details;
            let item = if similar {
                details = item.clone();
                details.media_warning = None;
                details.score = None;
                details.clip = None;
                details.ai = None;
                if let Some(keeper) = reference.filter(|_| !own) {
                    if let Some(media) = &media {
                        if let Some(check) = media.check(item.key, keeper) {
                            details.score = Some(check.score);
                            details.ai = check.ai;
                            details.song = check.song;
                            details.media_warning = check.media_warning;
                        } else { verified = false; }
                    } else if a == b {
                        details.score = Some(100.0);
                    } else if setups {
                        details.setup = Some(setup_facts(current.setup.as_ref().unwrap(), kept.setup.as_ref().unwrap(), false));
                    } else if clips {
                        if let Some(c) = clips_by_key.get(&ids) {
                            details.media_warning = clip_warning(current.media.as_ref().unwrap(), kept.media.as_ref().unwrap());
                            details.clip = Some(clip_comparison(&c.parts, a != c.a, current.media.as_ref().unwrap().seconds,
                                kept.media.as_ref().unwrap().seconds));
                        } else { verified = false; }
                    } else if let Some(p) = pairs.get(&ids) {
                        details.score = Some(p.score);
                    } else { verified = false; }
                }
                &details
            } else { item };
            let no_data = if verified { "—" } else { "未核验" };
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
                if verified {
                    let (only, lacks) = if a == b { (0, 0) } else {
                        let p = pairs[&ids];
                        let (x, y) = p.missing.unwrap();
                        if a == p.a { (x, y) } else { (y, x) }
                    };
                    for n in [only, lacks] {
                        sheet.write_number_with_format(row, next(), n as f64, number)?;
                    }
                } else {
                    for _ in 0..2 { sheet.write_string_with_format(row, next(), "未核验", text)?; }
                }
            } else if let Some(s) = &item.song {
                sheet.write_string_with_format(row, next(), if !verified || own { no_data.into() } else if a == b { "主内容相同".into() } else { song_notes(s) }, text)?;
                sheet.write_string_with_format(row, next(), format!("{}{}，{:.0} kbps", s.codec, if s.lossless { " 无损" } else { "" }, s.kbps), text)?;
                sheet.write_number_with_format(row, next(), s.seconds.round() as f64, number)?;
            } else if let Some(s) = &item.setup {
                sheet.write_string_with_format(row, next(), if !verified || own { no_data.into() } else if a == b { "主内容相同".into() } else { setup_notes(s) }, text)?;
                sheet.write_string_with_format(row, next(), &s.name, text)?;
                sheet.write_string_with_format(row, next(), &s.version, text)?;
            } else if similar {
                let like = item.score.map_or(no_data.to_string(), |s| format!("{}%", s.floor()));
                let media = item.media.clone().unwrap_or_default();
                if clips {
                    sheet.write_string_with_format(row, next(), item.clip.as_ref().map_or(no_data.into(), |c| places(&c.parts)), text)?;
                    if verified && !own {
                        sheet.write_number_with_format(row, next(), item.clip.as_ref().map_or(0.0, |c| c.missing as f64), number)?;
                    } else {
                        sheet.write_string_with_format(row, next(), no_data, text)?;
                    }
                } else {
                    sheet.write_string_with_format(row, next(), like, text)?;
                }
                if ai {
                    sheet.write_string_with_format(row, next(), item.ai.as_ref().map_or(no_data.into(), changes), text)?;
                }
                sheet.write_string_with_format(row, next(), format!("{} × {}", media.width, media.height), text)?;
                if media.seconds > 0.0 {
                    sheet.write_number_with_format(row, next(), media.seconds.round() as f64, number)?;
                } else {
                    sheet.write_string_with_format(row, next(), "", text)?;
                }
            }
            if similar {
                let path = reference.filter(|_| verified).map(|id| snap.file_path(id))
                    .unwrap_or_else(|| "未核验，缺少可用的直接匹配保留件".into());
                sheet.write_string_with_format(row, next(), path, text)?;
            }
            sheet.write_string_with_format(row, next(), note(item), text)?;
            row += 1;
        }
        sheet.autofilter(0, 0, row - 1, columns.len() as u16 - 1)?;
    }
    Ok(())
}

// 不能截断原表，其他硬链接可能仍是用户的原件。写好后只替换选中的目录项。
fn save_workbook(book: &mut Workbook, path: &Path) -> Result<(), XlsxError> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let path = if path.is_absolute() { crate::winfs::verbatim(&path.to_string_lossy()) }
        else { std::path::absolute(path)? };
    let name = format!(".chachong-{}-{}-{}.tmp", std::process::id(), chrono::Utc::now().timestamp_millis(),
        NEXT.fetch_add(1, Ordering::Relaxed));
    let tmp = path.with_file_name(name);
    let file = File::create_new(&tmp)?;
    let result = (|| {
        let mut writer = BufWriter::new(file);
        book.save_to_writer(&mut writer)?;
        writer.flush()?;
        writer.get_ref().sync_all()?;
        drop(writer);
        // 替换目录项不会保留原表的 NTFS 附加数据。发现此类数据时保留原件并提示另存。
        let name = path.to_string_lossy();
        let _existing = match crate::winfs::open_to_recycle(&name) {
            Ok(old) => {
                if crate::winfs::extended_attributes(&old) != crate::model::EaState::Empty
                    || crate::winfs::named_streams(&name).is_none_or(|s| !s.is_empty()) {
                    return Err(std::io::Error::other("原表含附加数据或无法核实，请使用新文件名另存，原表已保留").into());
                }
                Some(old)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        fs::rename(&tmp, &path)?;
        Ok(())
    })();
    if result.is_err() { let _ = fs::remove_file(&tmp); }
    result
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
        let theoretical: u64 = view.groups.iter().map(|g| g.saving).sum();
        // 对比只统计可以由 A 侧完整保留的独立文件。复用正式方案的附加数据核验。
        let saving = if compare {
            let candidates: Vec<_> = view.groups.iter().flat_map(|g| &g.items)
                .filter(|item| item.side == 1 && item.flags & FLAG_HARD_LINK == 0)
                .map(|item| item.key).collect();
            crate::remove::plan(snap, &candidates, Action::Delete).summary.bytes
        } else { crate::remove::find_saving(snap, &view.groups) };
        let mut lines = vec![
            ("扫描完成时间", time.map_or(String::new(), |t| t.format("%Y-%m-%d %H:%M").to_string())),
            ("扫描的文件夹", snap.roots.join("\n")),
            ("清单剩余文件", snap.stats.files.to_string()),
            ("扫描后已从清单移除", snap.stats.removed.to_string()),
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
        lines.push((if compare { "B 侧理论重复量" } else { "理论重复量" }, size_text(theoretical)));
        lines.push(("可省空间口径", "按导出时可制定的删除方案统计，实际处理前仍须核对文件内容和位置。".into()));
        if snap.stats.excluded_docs > 0 {
            lines.push(("受保护目录中未比较正文的文档", snap.stats.excluded_docs.to_string()));
        }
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
                    format!("清单现剩 {} 个，主内容匹配 {} 个，其中 {} 个含附加数据流、扩展属性或无法确认。未匹配 {} 个，未核验 {} 个，另有 {} 个目录未能检查",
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
        save_workbook(&mut book, path)
    };
    run().map_err(|e| match e {
        // Windows 替换被占用的目录项可能返回拒绝访问，也可能返回共享冲突。
        XlsxError::IoError(io) if matches!(io.raw_os_error(), Some(5 | 32)) => {
            "表格可能正在 Excel 里打开，或没有替换权限。请先关闭表格，或者换个位置和文件名。".to_string()
        }
        other => format!("导出失败：{other}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_export_uses_actual_reference_and_clips_overlapping_intervals() {
        let parts = [
            Part { from: 0.0, at: 24.0, seconds: 86.972 },
            Part { from: 85.0, at: 109.0, seconds: 2.0 },
        ];
        let forward = clip_comparison(&parts, false, 100.0, 110.0);
        let reverse = clip_comparison(&parts, true, 110.0, 100.0);
        assert_eq!((forward.missing, reverse.missing), (14.0, 24.0));
        assert_eq!((forward.parts[0].at, reverse.parts[0].at), (24.0, 0.0));
    }
}
