//! 取出文本、Word、PDF 里的文字，切成一个个字词。
//! 比文字、数值符号和单位，忽略普通标点、空格、换行、普通单词大小写、全角半角、图片和排版。

use std::io::{Cursor, Read};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use encoding_rs::{Encoding, BIG5, GB18030, UTF_16BE, UTF_16LE, UTF_8};
use quick_xml::events::Event;

use crate::control::Control;
use crate::winfs::Reason;

/// 再大的多半是数据，不是给人看的文字
pub const LARGEST_TEXT: u64 = 100 * 1024 * 1024;
pub const LARGEST_FILE: u64 = 300 * 1024 * 1024;
/// PDF 里一页读了这么久还没读完，就不等了
const PAGE_LIMIT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Plain,
    Word,
    Pdf,
    /// 2003 以前的 .doc，读不了
    OldWord,
}

pub fn format_of(name: &str) -> Option<Format> {
    // Word 打开文档时在旁边放的临时文件
    if name.starts_with("~$") {
        return None;
    }
    match name.rsplit_once('.')?.1.to_ascii_lowercase().as_str() {
        "txt" | "md" => Some(Format::Plain),
        "docx" => Some(Format::Word),
        "pdf" => Some(Format::Pdf),
        "doc" => Some(Format::OldWord),
        _ => None,
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum TextFail {
    Cancelled,
    Reason(Reason),
}

const NO_TEXT: TextFail = TextFail::Reason(Reason::NoText);

/// 取出全部文字，每段一行
pub fn read(bytes: Vec<u8>, format: Format, ctl: &Control) -> Result<String, TextFail> {
    let raw = match format {
        Format::Plain => plain(&bytes).ok_or(NO_TEXT)?,
        Format::Word => word(&bytes).ok_or(NO_TEXT)?,
        Format::Pdf => pdf(bytes, ctl)?,
        Format::OldWord => return Err(TextFail::Reason(Reason::OldWord)),
    };
    Ok(join_wrapped(&raw))
}

// ---------- 文本 ----------

/// 解码，同时数一数有多少处解不开
fn decode(bytes: &[u8], encoding: &'static Encoding) -> (String, usize) {
    let (text, _) = encoding.decode_without_bom_handling(bytes);
    let bad = text.matches('\u{FFFD}').count();
    (text.into_owned(), bad)
}

/// 无 BOM 的中文 UTF-16 不一定有 NUL。汉字的高字节集中在 0x4e..0x9f，
/// 低字节则分散得多。要求明显的奇偶差，再核对解码结果，避免把 GBK 误认成 UTF-16。
fn chinese_utf16(bytes: &[u8]) -> Option<&'static Encoding> {
    if bytes.len() < 32 || bytes.len() % 2 != 0 || bytes.iter().all(|b| b.is_ascii_graphic() || b.is_ascii_whitespace()) {
        return None;
    }
    let high = |b: u8| (0x4e..=0x9f).contains(&b) || matches!(b, 0x30 | 0xff);
    let head = &bytes[..bytes.len().min(8192)];
    let count = |at: usize| head.chunks_exact(2).filter(|p| high(p[at])
        || p[at] == 0 && (p[1-at].is_ascii_graphic() || p[1-at].is_ascii_whitespace())).count();
    let (even, odd) = (count(0), count(1));
    let n = head.len() / 2;
    if even.max(odd) * 10 < n * 8 || even.abs_diff(odd) * 4 < n {
        return None;
    }
    Some(if odd > even { UTF_16LE } else { UTF_16BE })
}

fn plain(bytes: &[u8]) -> Option<String> {
    if let Some((encoding, skip)) = Encoding::for_bom(bytes) {
        return Some(decode(&bytes[skip..], encoding).0);
    }
    // “一”的低字节就是 0。先根据整段文字判断字节序，不能由几个零字节直接决定。
    if let Some(enc) = chinese_utf16(bytes) {
        let (text, bad) = decode(bytes, enc);
        if bad == 0 && !text.contains('\0') && text.chars().filter(|c| ('\u{4E00}'..='\u{9FFF}').contains(c)).count() * 6 >= bytes.len() {
            return Some(text);
        }
    }
    // 纯英文的 UTF-16 也能解成夹着 NUL 的 UTF-8，所以还要看隔字节的 0。
    let head = &bytes[..bytes.len().min(4096)];
    let zeros = |odd: usize| head.iter().skip(odd).step_by(2).filter(|b| **b == 0).count();
    let (even, odd) = (zeros(0), zeros(1));
    if even + odd > 0 {
        if bytes.len() % 2 != 0 || even == odd {
            return None;
        }
        let (text, bad) = decode(bytes, if odd > even { UTF_16LE } else { UTF_16BE });
        return (bad * 100 < text.chars().count() && !text.contains('\0')).then_some(text);
    }
    if let Ok(text) = std::str::from_utf8(bytes) {
        return (!text.contains('\0')).then(|| text.to_string());
    }
    let high = bytes.iter().filter(|b| **b >= 0x80).count();
    // 个别字节坏了的不影响整体，坏得多就不是这种编码
    let fits = |bad: usize| bad * 200 <= high.max(200);
    let (text, bad) = decode(bytes, UTF_8);
    if fits(bad) {
        return Some(text);
    }
    let mut detector = chardetng::EncodingDetector::new(chardetng::Iso2022JpDetection::Deny);
    detector.feed(bytes, true);
    let guess = detector.guess(None, chardetng::Utf8Detection::Deny);
    let first = if [GB18030, encoding_rs::GBK, BIG5].contains(&guess) || !guess.is_single_byte() { guess } else { GB18030 };
    for encoding in [first, GB18030, guess] {
        let (text, bad) = decode(bytes, encoding);
        if fits(bad) {
            return Some(text);
        }
    }
    None
}

// ---------- Word ----------

fn word(bytes: &[u8]) -> Option<String> {
    let mut zip = zip::ZipArchive::new(Cursor::new(bytes)).ok()?;
    let names: Vec<String> = zip.file_names().filter_map(|n| Some(n.ok()?.into_owned())).collect();
    let main = names.iter().find(|n| n.starts_with("word/document") && n.ends_with(".xml"))?.clone();
    let mut out = String::new();
    let mut margins: Vec<_> = names.iter().map(String::as_str).filter(|name| {
        (name.starts_with("word/header") || name.starts_with("word/footer")) && name.ends_with(".xml")
    }).collect();
    margins.sort_unstable();
    for part in [main.as_str(), "word/footnotes.xml", "word/endnotes.xml"].into_iter().chain(margins) {
        let Ok(file) = zip.by_name(part) else { continue };
        let mut xml = Vec::new();
        file.take(LARGEST_FILE).read_to_end(&mut xml).ok()?;
        word_part(&xml, &mut out)?;
    }
    Some(out)
}

fn word_part(xml: &[u8], out: &mut String) -> Option<()> {
    let mut reader = quick_xml::Reader::from_reader(xml);
    // 文本框会存两遍，后一遍是给旧版 Word 看的
    let mut fallback = 0;
    let mut inside = false;
    let mut cells = Vec::new();
    let mut math = false;
    let mut checkbox = None;
    // 仅保留当前文字段直接指定的、有语义的格式。相邻同格式文字段合并标记。
    let (mut strike, mut script) = (false, "");
    let mut style = (false, "");
    let change_style = |out: &mut String, old: &mut (bool, &str), new: (bool, &'static str)| {
        if *old == new { return; }
        if !old.1.is_empty() { out.push(')'); }
        if old.0 { out.push_str("~~"); }
        if new.0 { out.push_str("~~"); }
        out.push_str(new.1);
        *old = new;
    };
    loop {
        let event = reader.read_event().ok()?;
        if let Event::Start(e) | Event::Empty(e) = &event {
            if fallback == 0 {
                match e.local_name().as_ref() {
                    "r" => { strike = false; script = ""; }
                    "strike" | "dstrike" => {
                        strike = e.attributes().flatten().find(|a| a.key.local_name().as_ref() == "val")
                            .is_none_or(|a| !matches!(a.value.as_ref(), "0" | "false" | "off"));
                    }
                    "vertAlign" => {
                        if let Some(a) = e.attributes().flatten().find(|a| a.key.local_name().as_ref() == "val") {
                            script = match a.value.as_ref() {
                                "superscript" => "^(",
                                "subscript" => "_(",
                                _ => "",
                            };
                        }
                    }
                    "t" if matches!(&event, Event::Start(_)) => change_style(out, &mut style, (strike, script)),
                    "tab" | "br" | "cr" | "p" | "oMath" | "sym" => change_style(out, &mut style, (false, "")),
                    "gridSpan" if !cells.is_empty() => {
                        // 横向合并占用多个网格列。Word 表格最多 63 列。
                        if let Some(n) = e.attributes().flatten().find(|a| a.key.local_name().as_ref() == "val") {
                            *cells.last_mut()? = n.value.parse::<usize>().ok()?.clamp(1, 63);
                        }
                    }
                    "checkBox" => {
                        change_style(out, &mut style, (false, ""));
                        checkbox = Some((false, None));
                    }
                    "checked" | "default" if checkbox.is_some() => {
                        let on = e.attributes().flatten().find(|a| a.key.local_name().as_ref() == "val")
                            .is_none_or(|a| !matches!(a.value.as_ref(), "0" | "false" | "off"));
                        let (initial, checked) = checkbox.as_mut()?;
                        if e.local_name().as_ref() == "checked" { *checked = Some(on); } else { *initial = on; }
                    }
                    _ => {}
                }
            }
            if fallback == 0 && e.local_name().as_ref() == "sym" {
                let mut font = String::new();
                let mut code = None;
                for attr in e.attributes().flatten() {
                    match attr.key.local_name().as_ref() {
                        "font" => font = attr.value.to_ascii_lowercase(),
                        "char" => code = u32::from_str_radix(&attr.value, 16).ok(),
                        _ => {}
                    }
                }
                if let Some(code) = code {
                    let c = match (font.as_str(), code) {
                        ("wingdings", 0xF0FE | 0xFE) => '☑',
                        ("wingdings", 0xF0A8 | 0xA8) => '□',
                        ("wingdings", 0xF0FC | 0xFC) => '✓',
                        _ => char::from_u32(code)?,
                    };
                    out.push(c);
                }
            }
        }
        match event {
            Event::Start(e) => match e.local_name().as_ref() {
                "Fallback" => fallback += 1,
                "tc" if fallback == 0 => cells.push(1),
                // 用可直接在“看差别”中阅读的算式保留 OMML 层次，不能把分子分母连成整数。
                "oMath" if fallback == 0 => math = true,
                "num" | "e" if math && fallback == 0 => out.push('('),
                "den" if math && fallback == 0 => out.push_str("/("),
                "rad" if math && fallback == 0 => out.push('√'),
                "deg" if math && fallback == 0 => out.push('['),
                "sup" if math && fallback == 0 => out.push_str("^("),
                "sub" if math && fallback == 0 => out.push_str("_("),
                "tab" if fallback == 0 => out.push('\t'),
                "t" => inside = true,
                _ => {}
            },
            Event::End(e) => match e.local_name().as_ref() {
                "Fallback" => fallback -= 1,
                "t" => inside = false,
                "oMath" if fallback == 0 => math = false,
                "num" | "den" | "e" | "sup" | "sub" if math && fallback == 0 => out.push(')'),
                "deg" if math && fallback == 0 => out.push(']'),
                "checkBox" if fallback == 0 => {
                    let (initial, checked) = checkbox.take()?;
                    out.push(if checked.unwrap_or(initial) { '☑' } else { '☐' });
                }
                "p" if fallback == 0 => {
                    change_style(out, &mut style, (false, ""));
                    out.push(if cells.is_empty() { '\n' } else { ' ' });
                }
                "tc" if fallback == 0 => {
                    if out.ends_with(' ') { out.pop(); }
                    out.extend(std::iter::repeat_n('\t', cells.pop()?));
                }
                "tr" if fallback == 0 => {
                    if out.ends_with('\t') { out.pop(); }
                    out.push('\n');
                }
                _ => {}
            },
            Event::Empty(e) if fallback == 0 => match e.local_name().as_ref() {
                "tab" => out.push('\t'),
                "tc" => out.push('\t'),
                "checkBox" => { checkbox = None; out.push('☐'); }
                "br" | "cr" | "p" => out.push(if cells.is_empty() { '\n' } else { ' ' }),
                "noBreakHyphen" => out.push('-'),
                _ => {}
            },
            Event::Text(e) if inside && fallback == 0 => out.push_str(&e),
            Event::GeneralRef(e) if inside && fallback == 0 => match &*e {
                "amp" => out.push('&'),
                "lt" => out.push('<'),
                "gt" => out.push('>'),
                "quot" => out.push('"'),
                "apos" => out.push('\''),
                _ => out.extend(e.resolve_char_ref().ok().flatten()),
            },
            Event::Eof => return Some(()),
            _ => {}
        }
    }
}

// ---------- PDF ----------

/// 坏掉的 PDF 可能让组件出错或卡住，所以放在单独的线程里读，读不动就放弃
fn pdf(bytes: Vec<u8>, ctl: &Control) -> Result<String, TextFail> {
    let (send, receive) = mpsc::channel();
    let pages_done = Arc::new(AtomicUsize::new(0));
    let give_up = Arc::new(AtomicBool::new(false));
    let (done, stop) = (pages_done.clone(), give_up.clone());
    let work = move || {
        let run = || -> Option<Vec<String>> {
            let doc = pdf_oxide::PdfDocument::from_bytes(bytes).ok()?;
            let mut pages = Vec::new();
            for page in 0..doc.page_count().ok()? {
                if stop.load(Relaxed) {
                    return None;
                }
                // 读失败的一页不能当成空白页，否则可能把两份不同的文档说成相同。
                pages.push(doc.extract_text(page).ok()?);
                done.fetch_add(1, Relaxed);
            }
            Some(pages)
        };
        let _ = send.send(run());
    };
    std::thread::Builder::new().stack_size(64 << 20).spawn(work).map_err(|_| TextFail::Reason(Reason::ReadError))?;
    let step = Duration::from_millis(50);
    let (mut waited, mut last) = (Duration::ZERO, 0);
    let pages = loop {
        match receive.recv_timeout(step) {
            Ok(pages) => break pages,
            Err(mpsc::RecvTimeoutError::Disconnected) => break None,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        if ctl.checkpoint().is_err() {
            give_up.store(true, Relaxed);
            return Err(TextFail::Cancelled);
        }
        let now = pages_done.load(Relaxed);
        waited = if now == last { waited + step } else { Duration::ZERO };
        last = now;
        if waited > PAGE_LIMIT {
            give_up.store(true, Relaxed);
            break None;
        }
    };
    let text = without_headers(&pages.ok_or(NO_TEXT)?);
    // 字体没带对照表的，读出来是一堆认不出的符号
    let (mut all, mut bad) = (0, 0);
    for c in text.chars().filter(|c| !c.is_whitespace()) {
        all += 1;
        bad += (c == '\u{FFFD}' || ('\u{E000}'..='\u{F8FF}').contains(&c) || c.is_control()) as usize;
    }
    if all == 0 || bad * 5 > all {
        return Err(NO_TEXT);
    }
    Ok(text)
}

/// 页码省略，固定的首尾文字各保留一次，防止重复的审批结论被当成装饰。
fn without_headers(pages: &[String]) -> String {
    // 只识别位置固定的首尾行。数字可能是合同金额、日期或条款号，
    // 只有符合页码格式且与当前页相符时才能省略。
    let header = |line: &str, page: usize| -> Option<String> {
        let bare = line.split_whitespace().collect::<String>();
        let number = bare.trim_matches(['-', '–', '—']);
        let n = number.strip_prefix('第').and_then(|s| s.strip_suffix('页'))
            .or_else(|| number.strip_prefix("Page"))
            .or_else(|| number.strip_prefix("page"))
            .unwrap_or(number);
        if n.parse::<usize>() == Ok(page + 1) {
            return Some(String::new());
        }
        (!bare.chars().any(|c| c.is_numeric() || "零〇一二三四五六七八九十百千万亿壹贰叁肆伍陆柒捌玖拾佰仟".contains(c))).then_some(bare)
    };
    let pages: Vec<Vec<&str>> = pages.iter().map(|p| p.lines().filter(|l| !l.trim().is_empty()).collect()).collect();
    let repeated = |bottom: bool| -> Option<String> {
        if pages.len() < 3 { return None; }
        let mut labels = pages.iter().enumerate().map(|(n, page)| {
            let line = if bottom { page.last() } else { page.first() };
            line.and_then(|line| header(line, n))
        });
        let first = labels.next()??;
        labels.all(|s| s.as_ref() == Some(&first)).then_some(first)
    };
    let (top, bottom) = (repeated(false), repeated(true));
    let mut out = String::new();
    for (n, page) in pages.iter().enumerate() {
        for (i, line) in page.iter().enumerate() {
            let omit_top = i == 0 && top.as_ref().is_some_and(|s| s.is_empty() || n != 0);
            let omit_bottom = i + 1 == page.len() && bottom.as_ref().is_some_and(|s| s.is_empty() || n + 1 < pages.len());
            if omit_top || (omit_bottom && page.len() > 1) {
                continue;
            }
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

// ---------- 整理 ----------

/// 这些字一个就是一个词；别的文字按连着的一串算
fn stands_alone(c: char) -> bool {
    matches!(c, '\u{2E80}'..='\u{A4CF}' | '\u{AC00}'..='\u{D7FF}' | '\u{F900}'..='\u{FAFF}' | '\u{20000}'..='\u{3FFFF}' | '\u{0E00}'..='\u{0EFF}')
}

/// 按固定宽度硬换行的（PDF 都这样），把一句话接回来；空行去掉
fn join_wrapped(text: &str) -> String {
    let width = |l: &str| l.chars().map(|c| if stands_alone(c) || ('\u{FF00}'..='\u{FFEF}').contains(&c) { 2 } else { 1 }).sum::<usize>();
    let text = text.replace("\r\n", "\n").replace(['\r', '\u{000B}', '\u{000C}', '\u{2028}', '\u{2029}'], "\n").replace(['\u{FEFF}', '\u{200B}', '\u{00AD}', '\0'], "");
    // 不能把首尾的空列当成缩进或行末空白。
    let space = |c: char| c != '\t' && c.is_whitespace();
    let lines: Vec<&str> = text.lines().map(|l| l.trim_end_matches(space)).filter(|l| !l.trim().is_empty()).collect();
    let mut widths: Vec<usize> = lines.iter().map(|l| width(l)).collect();
    let at = widths.len() * 95 / 100;
    let full = if widths.is_empty() { 0 } else { *widths.clone().select_nth_unstable(at).1 };
    let wraps = (30..=160).contains(&full);
    let mut out = String::with_capacity(text.len());
    for (i, line) in lines.iter().enumerate() {
        out.push_str(if i == 0 { line } else { line.trim_start_matches(space) });
        let next = lines.get(i + 1);
        let ended = line.ends_with(['。', '！', '？', '…', '”', '」', '』', '.', '!', '?', ':', '：', ';', '；', '"']);
        let new_paragraph = next.is_none_or(|n| n.starts_with('\u{3000}') || n.contains(['\t', '|']) || n.starts_with("  "));
        if wraps && !ended && !new_paragraph && !line.contains(['\t', '|']) && widths[i] * 5 >= full * 4 {
            let (a, b) = (line.chars().last().unwrap(), next.unwrap().trim_start().chars().next().unwrap());
            if a == '-' && b.is_lowercase() {
                out.pop();
            } else if !stands_alone(a) || !stands_alone(b) {
                out.push(' ');
            }
        } else {
            out.push('\n');
        }
        widths[i] = 0;
    }
    out
}

/// 一个字词，和它在文字里的位置（字节）
#[derive(Clone, Copy, Debug)]
pub struct Token {
    pub hash: u64,
    pub start: u32,
    pub end: u32,
    /// 后面有句末标点或独立段落。行内折行不改变句子。
    pub ends: bool,
    /// 制表符分隔的行结束，避免把相邻条目的价格和序号拼在一起。
    pub table_end: bool,
    pub line_end: bool,
    pub numeric: bool,
}

pub fn mix(mut h: u64) -> u64 {
    h ^= h >> 33;
    h = h.wrapping_mul(0xFF51_AFD7_ED55_8CCD);
    h ^= h >> 33;
    h = h.wrapping_mul(0xC4CE_B9FE_1A85_EC53);
    h ^ (h >> 33)
}

/// 识别独立单位和数值后的单位。普通的 "12 Items" 与 "12 items" 仍等价。
fn measurement(rest: &str) -> bool {
    let symbol = |s: &str| matches!(s,
        "W" | "Wh" | "V" | "VA" | "VAh" | "var" | "varh" | "Var" | "Varh" | "VAR" | "A" | "Ah" | "Hz" | "Ω" | "Ω" |
        "m" | "g" | "s" | "L" | "K" | "Pa" | "N" | "J" | "C" | "F" | "S" | "H" | "T" |
        "Wb" | "B" | "b" | "bit" | "bps" | "mol" | "cd" | "lm" | "lx" | "dB");
    let word: String = rest.chars().take(6).map(half_width)
        .take_while(|&c| c.is_ascii_alphabetic() || matches!(c, 'Ω' | 'Ω' | 'μ' | 'µ')).collect();
    let mut chars = word.chars();
    symbol(&word) || chars.next().is_some_and(|p| "qryzafpnμµumcdhkKMGTPEZYRQ".contains(p))
        && symbol(chars.as_str())
}

fn half_width(c: char) -> char {
    if ('\u{FF01}'..='\u{FF5E}').contains(&c) { char::from_u32(c as u32 - 0xFEE0).unwrap() } else { c }
}

/// 算符前后及算式内部的括号参与比较，普通解释性括号仍按标点处理。
fn formula_brackets(text: &str) -> Vec<usize> {
    let mut stack = Vec::new();
    let mut brackets = Vec::new();
    let mut operator = false;
    if !text.contains(['(', '（', '[', '［']) { return brackets; }
    for (i, c) in text.char_indices() {
        if matches!(c, '\n' | '\t' | '|') {
            stack.clear();
            operator = false;
            continue;
        }
        if c.is_whitespace() { continue; }
        let op = |v: char| "+-−±×÷*/^_=√·⋅∧∨∈∉".contains(half_width(v));
        match half_width(c) {
            open @ ('(' | '[') => stack.push((i, operator, open)),
            close @ (')' | ']') => {
                if let Some((start, has_op, open)) = stack.pop() {
                    if (open == '(') != (close == ')') { continue; }
                    if has_op || text[i + c.len_utf8()..].trim_start_matches(|v: char| v == ' ' || v == '\u{3000}').starts_with(op) {
                        brackets.extend([start, i]);
                    }
                }
            }
            v if op(v) => {
                if let Some((_, has_op, _)) = stack.last_mut() { *has_op = true; }
            }
            _ => {}
        }
        operator = op(c);
    }
    brackets.sort_unstable();
    brackets
}

fn end_row(row: &mut [Token], line: &str, offset: usize) {
    let Some(last) = row.last_mut() else { return };
    last.line_end = true;
    let (line, separator, mut start) = if line.contains('\t') {
        (line, '\t', offset)
    } else if line.contains('|') {
        // Markdown 表格最外侧的竖线不代表额外的空列。
        let trimmed = line.trim_start();
        let body = trimmed.strip_prefix('|').unwrap_or(trimmed);
        let start = offset + line.len() - body.len();
        let body = body.trim_end();
        (body.strip_suffix('|').unwrap_or(body), '|', start)
    } else {
        return;
    };
    last.table_end = true;
    // 即使每列都有内容，移动分隔符也会改变付款方。把列号计入原词，不虚增“独有字词”。
    let mut tokens = row.iter_mut().peekable();
    for (column, cell) in line.split(separator).enumerate() {
        let end = start + cell.len();
        while tokens.peek().is_some_and(|t| (t.start as usize) < end) {
            let t = tokens.next().unwrap();
            if column > 0 { t.hash = mix(t.hash ^ mix(column as u64)); }
        }
        start = end + 1;
    }
}

pub fn tokens(text: &str) -> Vec<Token> {
    let mut out: Vec<Token> = Vec::with_capacity(text.len() / 3);
    let mut brackets = formula_brackets(text).into_iter().peekable();
    let mut open = false;
    let mut unit = false;
    let (mut first, mut start) = (0, 0);
    let horizontal = |c: char| c.is_whitespace() && !matches!(c, '\n' | '\r' | '\t');
    let decimal = |s: &str| s.strip_prefix(['.', '．']).is_some_and(|r| r.starts_with(char::is_numeric));
    for (at, c) in text.char_indices() {
        // 常用汉字一定独立成词，不必为每个字遍历一遍运算符、货币和标点集合。
        if ('\u{4e00}'..='\u{9fff}').contains(&c) {
            out.push(Token { hash: mix(c as u64 + 1), start: at as u32, end: (at + 3) as u32,
                ends: false, table_end: false, line_end: false, numeric: false });
            open = false;
            continue;
        }
        if c == '\n' {
            end_row(&mut out[first..], &text[start..at], start);
            first = out.len();
            start = at + 1;
        }
        let period = c == '.' && text[at + 1..].chars().next().is_none_or(char::is_whitespace);
        let paragraph = c == '\n' && text[at + 1..].starts_with('\n');
        if period || paragraph || "。！？!?；;…".contains(c) {
            if let Some(last) = out.last_mut() {
                last.ends = true;
            }
        }
        // 全角字母和数字按半角算
        let end = (at + c.len_utf8()) as u32;
        let c = match half_width(c) { '−' => '-', '￥' => '¥', c => c };
        // 符号和数字间允许排版空格，不跨表格列合并。
        if horizontal(c) && open {
            let previous_end = out.last().unwrap().end as usize;
            if previous_end != at { continue; }
            let previous = text[..at].chars().next_back();
            let rest = text[end as usize..].trim_start_matches(horizontal);
            let next = rest.chars().next();
            if (previous.is_some_and(|v| "+-−±＋－≤≥≠<>=＜＞＝￥¥$＄€£（(".contains(v))
                    && (next.is_some_and(char::is_numeric) || decimal(rest)))
                || (previous.is_some_and(char::is_numeric) && next.is_some_and(|n| "%％‰‱".contains(n))) {
                continue;
            }
        }
        let next_number = || text[end as usize..].chars().next().is_some_and(char::is_numeric);
        let after_number = open && text[..at].chars().next_back().is_some_and(char::is_numeric);
        // 比较符、选框、算式运算符具有独立语义，即使后面接的是变量或负号。
        let symbol = "☑☒☐□■✓✔✅✗✘○●◯◉◎🔘◆◇◈◊☀☁☂☃★☆√×÷℃℉°′″≦≧≈≡≮≯∶→←↔⇒⇐⇔∧∨∈∉⎓~·⋅".contains(c)
            || brackets.next_if_eq(&at).is_some()
            || "/*^".contains(c) && text[..at].trim_end_matches(horizontal).ends_with(|n: char| n.is_alphanumeric() || ")]）］".contains(n))
                && text[end as usize..].trim_start_matches(horizontal).starts_with(|n: char| n.is_alphanumeric() || "+-−±(（[［√".contains(n))
            || matches!(c, '_' | '^') && text[end as usize..].starts_with('(')
            || "%‰‱".contains(c) && text[..at].trim_end_matches(horizontal).ends_with(|v| "零〇一二三四五六七八九十百千万亿壹贰叁肆伍陆柒捌玖拾佰仟".contains(v))
            || matches!(c, '\u{e000}'..='\u{f8ff}' | '\u{1f300}'..='\u{1faff}');
        let sign = "+-±≤≥≠<>=¥$€£∠(".contains(c) && {
            let rest = &text[end as usize..];
            let value = if matches!(c, '<' | '>') { rest.strip_prefix(['=', '＝']).unwrap_or(rest) } else { rest };
            let value = value.trim_start_matches(horizontal);
            let next = value.chars().next().map(half_width);
            "≤≥≠<>=".contains(c)
                || decimal(value)
                || next.is_some_and(|n| n.is_numeric() || "+-−±¥￥$€£".contains(n)
                    || "+-±∠".contains(c) && (n.is_alphabetic() || "([√".contains(n)))
                || "¥$€£".contains(c) && after_number
        };
        let separator = (c == '.' || c == ',' && after_number) && next_number();
        let suffix = open && (matches!(c, '%' | '‰' | '‱')
            && text[..at].trim_end_matches(horizontal).chars().next_back().is_some_and(char::is_numeric)
            || "+-".contains(c) && after_number && !sign
            || c == ')' && after_number && text[out.last().unwrap().start as usize..].starts_with(['(', '（']));
        if !c.is_alphanumeric() && !sign && !separator && !suffix && !symbol {
            open = false;
        } else if stands_alone(c) || symbol {
            out.push(Token { hash: mix(c as u64 + 1), start: at as u32, end, ends: false, table_end: false, line_end: false, numeric: false });
            open = false;
        } else {
            if !open || sign {
                out.push(Token { hash: 7, start: at as u32, end, ends: false, table_end: false, line_end: false, numeric: false });
                // 单位也可能只写在表头或“元/MWh”这样的分母中。普通单字母词仍忽略大小写。
                unit = c.is_alphabetic()
                    && (text[..at].trim_end_matches(horizontal).ends_with(|v: char| v.is_numeric() || "/／".contains(v))
                        || text[end as usize..].starts_with(|v: char| v.is_alphabetic() && !stands_alone(v)))
                    && measurement(&text[at..]);
                open = true;
            }
            let last = out.last_mut().unwrap();
            last.numeric |= c.is_numeric();
            // SI 前缀区分大小写，20 MW 与 20 mW 不等价。
            if c.is_alphabetic() && after_number { unit = measurement(&text[at..]); }
            if unit {
                last.hash = mix(last.hash.rotate_left(5) ^ c as u64);
            } else {
                for c in c.to_lowercase() {
                    last.hash = mix(last.hash.rotate_left(5) ^ c as u64);
                }
            }
            last.end = end;
            if suffix { open = false; }
        }
    }
    end_row(&mut out[first..], &text[start..], start);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(text: &str) -> Vec<&str> {
        tokens(text).iter().map(|t| &text[t.start as usize..t.end as usize]).collect()
    }

    #[test]
    fn punctuation_case_and_width_do_not_count() {
        assert_eq!(words("第10章，Hello World！。"), ["第", "10", "章", "Hello", "World"]);
        let same = |a: &str, b: &str| tokens(a).iter().map(|t| t.hash).eq(tokens(b).iter().map(|t| t.hash));
        assert!(same("第１０章 ＡＢＣ", "第10章，\r\nabc。"));
        assert!(same("12 Items", "12 items"));
        assert!(!same("20 MW", "20 mW"));
        assert!(same("２０ＭＷ", "20MW"));
        assert!(!same("第10章", "第1 0章"));
    }

    #[test]
    fn prices_and_operators_survive_tokenization() {
        for (a, b) in [(".5%", "5%"), ("-.5V", "+.5V"), ("±U", "U"), ("P=U+I", "P=U-I"),
            ("基价+调整额", "基价-调整额"), ("+叁仟元", "-叁仟元"), ("(3500)", "3500")] {
            let d = crate::difference::compare(format!("按{a}结算。"), format!("按{b}结算。"));
            assert_eq!((d.a.only, d.b.only, d.places.len()), (1, 1, 1), "{a} {b}");
        }
        assert_eq!(words("-.5V + .5％ （3500）元"), ["-.5V", "+ .5％", "（3500）", "元"]);
    }

    #[test]
    fn visual_choice_symbols_are_preserved() {
        let d = crate::difference::compare("选项◆合格◇不合格，启用🟢禁用🔴".into(),
            "选项◇合格◆不合格，启用🔴禁用🟢".into());
        assert_eq!((d.a.only, d.b.only), (4, 4));
    }

    #[test]
    fn legacy_checkbox_uses_current_value_or_initial_state() {
        for (current, expected) in [("", "☑"), ("<w:checked w:val='0'/>", "☐"), ("<w:checked/>", "☑")] {
            let xml = format!("<w:p><w:checkBox><w:default w:val='1'/>{current}</w:checkBox><w:t>验收合格</w:t></w:p>");
            let mut out = String::new();
            word_part(xml.as_bytes(), &mut out).unwrap();
            assert_eq!(out, format!("{expected}验收合格\n"));
        }
    }

    #[test]
    fn word_table_and_tabbed_text_keep_empty_payment_columns() {
        let read = |cells: [&str; 3]| {
            let mut out = String::new();
            let row = cells.map(|s| format!("<w:tc><w:p><w:t>{s}</w:t></w:p></w:tc>")).join("");
            word_part(format!("<w:tbl><w:tr>{row}</w:tr></w:tbl>").as_bytes(), &mut out).unwrap();
            assert_eq!(join_wrapped(&out), format!("{}\n", cells.join("\t")));
            out
        };
        for (a, b) in [(["违约金", "3000", ""], ["违约金", "", "3000"]), (["3000", "", "元"], ["", "3000", "元"])] {
            let d = crate::difference::compare(read(a), read(b));
            assert_eq!((d.a.only, d.b.only, d.places.len()), (1, 1, 1));
            let side = &d.places[0].b;
            assert!(side.pieces.iter().any(|p| p.only && p.text.contains("3000")));
            assert_eq!(side.pieces.iter().map(|p| p.text.matches('│').count()).sum::<usize>(), 2);
        }
        for blank in ["", "-", "—", "/"] {
            for sep in ["\t", " | "] {
                let row = |a: &str, b: &str| format!("违约金{sep}{a}{sep}{b}");
                let d = crate::difference::compare(row("3000", blank), row(blank, "3000"));
                assert_eq!((d.a.only, d.b.only), (1, 1));
            }
            let d = crate::difference::compare(read(["违约金", "3000", blank]), read(["违约金", blank, "3000"]));
            assert_eq!((d.a.only, d.b.only), (1, 1));
        }
        let merged = |n| {
            let mut out = String::new();
            let xml = format!("<w:tr><w:tc><w:tcPr><w:gridSpan w:val='{n}'/></w:tcPr><w:t>违约金</w:t></w:tc><w:tc><w:t>3000</w:t></w:tc><w:tc/></w:tr>");
            word_part(xml.as_bytes(), &mut out).unwrap();
            out
        };
        let d = crate::difference::compare(merged(1), merged(2));
        assert_eq!((d.a.only, d.b.only), (1, 1));
    }

    #[test]
    fn column_changes_are_detected_without_empty_cells() {
        for sep in ["\t", " | "] {
            for (first, second, n) in [("采购、运输\t安装", "采购\t运输、安装", 2),
                ("1000元、3000元\t5000元", "1000元\t3000元、5000元", 2)] {
                let row = |s: &str| format!("分工{sep}{}", s.replace('\t', sep));
                let d = crate::difference::compare(row(first), row(second));
                assert_eq!((d.a.only, d.b.only), (n, n));
            }
        }
    }

    #[test]
    fn semantic_run_properties_survive_extraction_and_reset() {
        let read = |prop| {
            let xml = format!("<w:p><w:r><w:t>I</w:t></w:r><w:r><w:rPr>{prop}</w:rPr><w:t>2</w:t></w:r><w:r><w:t>=20A</w:t></w:r></w:p>");
            let mut out = String::new();
            word_part(xml.as_bytes(), &mut out).unwrap();
            out
        };
        let up = read("<w:vertAlign w:val='superscript'/>");
        let down = read("<w:vertAlign w:val='subscript'/>");
        assert_eq!(up, "I^(2)=20A\n");
        assert_eq!(down, "I_(2)=20A\n");
        assert!(!crate::difference::compare(up, down).places.is_empty());
        assert_eq!(read("<w:strike/>"), "I~~2~~=20A\n");
        assert_eq!(read("<w:strike w:val='false'/>"), read(""));
    }

    #[test]
    fn unit_headers_grouping_and_choices_keep_their_meaning() {
        for (x, y) in [
            ("[材料费+运费]×3", "材料费+运费×3"), ("费用×［1-税率］", "费用×1-税率"),
            ("U=10/√3", "U=10√3"), ("甲方→乙方", "甲方←乙方"), ("A∧B", "A∨B"),
            ("U∈[0,10]", "U∉[0,10]"), ("220V⎓", "220V~"), ("U·I", "U I"),
            ("额定容量（MVA）", "额定容量（mVA）"), ("元/MWh", "元/mWh"), ("绝缘电阻 MΩ", "绝缘电阻 mΩ"),
            ("I=U/(R+X)", "I=U/R+X"), ("基价-（运费+保费）", "基价+（运费+保费）"),
            ("（基价+运费）×税率", "基价+运费×税率"), ("3500-。", "3500。"),
            ("○同意 ●不同意", "●同意 ○不同意"),
        ] {
            let d = crate::difference::compare(format!("约定按{x}执行。"), format!("约定按{y}执行。"));
            assert!(d.a.only > 0 && d.b.only > 0 && !d.places.is_empty(), "{x} {y}");
        }
    }

    #[test]
    fn native_equations_keep_operands_and_structure() {
        let formula = |inner: &str| {
            let mut out = String::new();
            word_part(format!("<w:p><m:oMath>{inner}</m:oMath></w:p>").as_bytes(), &mut out).unwrap();
            out
        };
        let fraction = |p, q| formula(&format!("<m:f><m:num><m:t>{p}</m:t></m:num><m:den><m:t>{q}</m:t></m:den></m:f>"));
        assert_eq!(fraction(1, 23), "(1)/(23)\n");
        let d = crate::difference::compare(fraction(1, 23), fraction(12, 3));
        assert_eq!((d.a.only, d.b.only), (2, 2));
        for (eq, plain) in [
            (fraction(2, 5), "25"),
            (formula("<m:rad><m:deg/><m:e><m:t>25</m:t></m:e></m:rad>"), "25"),
            (formula("<m:sSup><m:e><m:t>10</m:t></m:e><m:sup><m:t>3</m:t></m:sup></m:sSup>"), "103"),
            (formula("<m:sSub><m:e><m:t>x</m:t></m:e><m:sub><m:t>2</m:t></m:sub></m:sSub>"), "x2"),
        ] {
            let d = crate::difference::compare(eq, plain.to_string());
            assert!(d.a.only > 0 && d.b.only > 0 && !d.places.is_empty(), "{plain}");
        }
    }

    #[test]
    fn every_common_encoding_is_understood() {
        let text = "第一章 风雪夜归人\r\n他说：“今晚的雪真大啊。”掌柜点了点头，把门关上了。\r\n".repeat(20);
        let old = "第一章 風雪夜歸人\r\n他說：「今晚的雪真大啊。」掌櫃點了點頭，把門關上了。\r\n".repeat(20);
        assert_eq!(plain(text.as_bytes()).unwrap(), text);
        assert_eq!(plain(&GB18030.encode(&text).0).unwrap(), text);
        assert_eq!(plain(&BIG5.encode(&old).0).unwrap(), old);
        let wide: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert_eq!(plain(&wide).unwrap(), text);
        let english = "A plain English sentence without any non-ASCII characters.\r\n";
        for endian in [u16::to_le_bytes, u16::to_be_bytes] {
            let bytes = english.encode_utf16().flat_map(endian).collect::<Vec<_>>();
            assert_eq!(plain(&bytes).unwrap(), english);
        }
        assert_eq!(plain(&[&[0xFF, 0xFE][..], &wide].concat()).unwrap(), text);
        assert_eq!(plain(&[&[0xEF, 0xBB, 0xBF][..], text.as_bytes()].concat()).unwrap(), text);
        // 坏了一个字节，其余照样读
        let mut broken = GB18030.encode(&text).0.into_owned();
        broken[101] = 0xFF;
        let read = plain(&broken).unwrap();
        assert!(read.contains("掌柜点了点头") && read.matches("风雪夜归人").count() >= 19);
        assert_eq!(plain(&[0, 1, 2, 0, 0, 0, 200, 201, 0, 0, 0, 5].repeat(50)), None);
    }

    #[test]
    fn wrapped_lines_are_joined_again() {
        let wrapped = "天色渐渐暗下来，路上的行人越来越少，只剩下几盏\n昏黄的灯。他加快了脚步。\n　　第二段从这里开始，和上面的不是同一段，不该接\n在一起。\n短句\n";
        let joined = join_wrapped(wrapped);
        assert!(joined.contains("几盏昏黄的灯") && joined.contains("不该接在一起"), "{joined}");
        assert_eq!(joined.lines().count(), 3, "{joined}");
        assert!(join_wrapped("the quick brown fox jumps over the exam-\nple sentence and continues on the next\nline of text.").contains("example"));
    }

    #[test]
    fn repeated_page_headers_are_kept_once_and_page_numbers_removed() {
        let pages: Vec<String> = (1..=6).map(|n| format!("某某公司文件\n正文第{}段的内容\n更多{}\n还有{}\n— {n} —\n", n * 7, "甲乙丙丁戊己".chars().nth(n - 1).unwrap(), "子丑寅卯辰巳".chars().nth(n - 1).unwrap())).collect();
        let text = without_headers(&pages);
        assert!(text.matches("某某公司").count() == 1 && !text.contains('—') && text.contains("更多己") && text.contains("还有子"), "{text}");
    }

    #[test]
    fn opposite_decisions_at_page_edges_are_not_discarded() {
        let report = |decision: &str| without_headers(&(1..=3).map(|n| {
            format!("Inspection result {decision}\nBody of section {n}\nChecked by technician\n")
        }).collect::<Vec<_>>());
        let a = report("APPROVED");
        let b = report("REJECTED");
        assert_eq!(a.matches("APPROVED").count(), 1);
        assert_eq!(b.matches("REJECTED").count(), 1);
        let d = crate::difference::compare(a, b);
        assert_eq!((d.a.only, d.b.only, d.places.len()), (1, 1, 1));
    }

    #[test]
    fn numbers_at_page_edges_are_not_page_numbers() {
        let pages: Vec<_> = [1000, 2000, 3000].map(|price| {
            format!("Total charge USD {price}\n每月租金三千元\n交付明细\n第 36 条\n5000\n")
        }).into();
        let text = without_headers(&pages);
        assert!(text.contains("Total charge USD 2000"));
        assert_eq!(text.matches("5000").count(), 3);
        assert_eq!(text.matches("第 36 条").count(), 3);
        assert_eq!(text.matches("每月租金三千元").count(), 3);
    }
}
