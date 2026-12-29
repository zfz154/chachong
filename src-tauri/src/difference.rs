//! 两份文档并排看：哪些文字只有一边有，多了哪几章。

use std::time::{Duration, Instant};

use serde::Serialize;
use textdiff::{Algorithm, DiffOp};

use crate::texts::{covered, Sheet};
use crate::words::{mix, tokens, Token};

/// 界面上最多列这么多处，每处每边最多这么多字
const MOST_PLACES: usize = 400;
const MOST_CHARS: usize = 1500;
const CONTEXT: usize = 60;

#[derive(Debug, Serialize)]
pub struct Piece {
    pub text: String,
    /// 对方没有的字
    pub only: bool,
}

#[derive(Debug, Default, Serialize)]
pub struct Side {
    pub pieces: Vec<Piece>,
    /// 太长没列出来的字数
    pub more: usize,
}

/// 一处不同
#[derive(Debug, Serialize)]
pub struct Place {
    /// 在哪一章
    pub chapter: String,
    /// 前面紧挨着的、两边都有的一句
    pub before: String,
    pub a: Side,
    pub b: Side,
}

#[derive(Debug, Default, Serialize)]
pub struct Whole {
    pub chars: usize,
    /// 对方没有的字数
    pub only: usize,
    /// 对方没有的章节
    pub chapters: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct Difference {
    pub a: Whole,
    pub b: Whole,
    pub places: Vec<Place>,
    pub more_places: usize,
    /// 文字都有，只是先后顺序不同的地方
    pub moved: usize,
}

/// 一句话：文字的范围、字词的范围
struct Unit {
    text: (usize, usize),
    words: (usize, usize),
    key: u64,
}

struct Doc {
    text: String,
    tokens: Vec<Token>,
    units: Vec<Unit>,
    /// 章节标题在第几句
    headings: Vec<usize>,
    covered: Vec<bool>,
}

fn is_heading(line: &str) -> bool {
    let line = line.trim();
    if line.is_empty() || line.chars().count() > 40 || line.ends_with(['。', '，', '”']) {
        return false;
    }
    let number = |s: &str| s.chars().take_while(|c| c.is_ascii_digit() || ('０'..='９').contains(c) || "零〇一二两三四五六七八九十百千".contains(*c) || *c == ' ').count();
    if let Some(rest) = line.strip_prefix('第') {
        let n = number(rest);
        return n > 0 && rest.chars().nth(n).is_some_and(|c| "章节回卷集部篇".contains(c));
    }
    let lower = line.to_lowercase();
    lower.strip_prefix("chapter ").is_some_and(|r| !r.trim().is_empty())
        || ["序章", "楔子", "番外", "尾声", "后记", "引子"].iter().any(|h| line.starts_with(h))
}

impl Doc {
    fn new(text: String) -> Doc {
        let tokens = tokens(&text);
        let mut units: Vec<Unit> = Vec::new();
        let mut headings = Vec::new();
        let mut word = 0;
        let mut start = 0;
        for line in text.split_inclusive('\n') {
            let end_of_line = start + line.len();
            let heading = is_heading(line);
            let mut from = start;
            let mut chars = line.char_indices().peekable();
            while let Some((i, c)) = chars.next() {
                let next = chars.peek().map(|n| n.1);
                let ends = "。！？!?…；".contains(c) && !next.is_some_and(|n| "。！？!?…；”’」』）".contains(n))
                    || "”」』".contains(c) && line[..i].ends_with(['。', '！', '？', '…']);
                if !(ends && !heading) && next.is_some() {
                    continue;
                }
                let to = start + i + c.len_utf8();
                let first = word;
                while word < tokens.len() && (tokens[word].end as usize) <= to {
                    word += 1;
                }
                if first == word {
                    // 只有标点，跟着上一句
                    if let Some(last) = units.last_mut() {
                        last.text.1 = to;
                    }
                } else {
                    if heading {
                        headings.push(units.len());
                    }
                    let key = tokens[first..word].iter().fold(3, |k: u64, t| mix(k.rotate_left(7) ^ t.hash));
                    units.push(Unit { text: (from, to), words: (first, word), key });
                }
                from = to;
            }
            start = end_of_line;
        }
        Doc { text, tokens, units, headings, covered: vec![] }
    }

    fn only(&self, words: (usize, usize)) -> usize {
        self.covered[words.0..words.1].iter().filter(|c| !**c).count()
    }

    fn whole(&self) -> Whole {
        let mut chapters = Vec::new();
        for (i, &at) in self.headings.iter().enumerate() {
            let end = self.headings.get(i + 1).map_or(self.units.len(), |&n| n);
            let words = (self.units[at].words.0, self.units[end - 1].words.1);
            // 目录里的标题后面没有正文，不算
            if end - at > 1 && self.only(words) * 5 >= (words.1 - words.0) * 4 {
                let (a, b) = self.units[at].text;
                chapters.push(self.text[a..b].trim().to_string());
            }
        }
        Whole { chars: self.tokens.len(), only: self.only((0, self.tokens.len())), chapters }
    }

    fn chapter(&self, unit: usize) -> &str {
        let n = self.headings.partition_point(|&h| h <= unit);
        let Some(&at) = n.checked_sub(1).and_then(|n| self.headings.get(n)) else { return "" };
        self.text[self.units[at].text.0..self.units[at].text.1].trim()
    }

    /// 长段落以不同字词为锚点，每个片段留出上下文，不能把末尾改价截掉。
    fn sides(&self, units: std::ops::Range<usize>) -> Vec<Side> {
        if units.is_empty() { return vec![]; }
        let origin = self.units[units.start].text.0;
        let end = self.units[units.end - 1].text.1;
        let mut cursor = origin;
        let mut parts = Vec::new();
        while cursor < end && parts.len() <= MOST_PLACES {
            let first = self.tokens.partition_point(|t| t.end as usize <= cursor);
            let last = self.units[units.end - 1].words.1;
            let changed = (first..last).find(|&i| !self.covered[i]);
            if changed.is_none() && !parts.is_empty() { break; }
            let mut start = cursor;
            if self.text[cursor..end].chars().nth(MOST_CHARS).is_some() {
                if let Some(i) = changed {
                    let at = cursor.max(self.tokens[i].start as usize);
                    if let Some((offset, _)) = self.text[cursor..at].char_indices().rev().nth(CONTEXT) {
                        start += offset;
                    }
                }
            }
            cursor = self.text[start..end].char_indices().nth(MOST_CHARS).map_or(end, |(i, _)| start + i);
            let mut side = self.side(start, cursor);
            if start > origin {
                side.pieces.insert(0, Piece { text: "……".into(), only: false });
            }
            parts.push(side);
        }
        if let Some(last) = parts.last_mut() {
            last.more = self.text[cursor..end].chars().filter(|c| !c.is_whitespace()).count();
        }
        parts
    }

    fn side(&self, start: usize, end: usize) -> Side {
        let mut side = Side::default();
        let mut at = start;
        let mut push = |from: usize, to: usize, only: bool| {
            if from < to {
                match side.pieces.last_mut() {
                    Some(last) if last.only == only => last.text.push_str(&self.text[from..to]),
                    _ => side.pieces.push(Piece { text: self.text[from..to].to_string(), only }),
                }
            }
        };
        let first = self.tokens.partition_point(|t| t.end as usize <= start);
        let mut before = None;
        for (t, covered) in self.tokens[first..].iter().zip(&self.covered[first..]) {
            let (from, to) = ((t.start as usize).max(start), (t.end as usize).min(end));
            if from >= end {
                break;
            }
            // 夹在中间的标点，跟着两边走
            push(at, from, before == Some(true) && !covered);
            push(from, to, !covered);
            before = Some(!covered);
            at = to;
        }
        push(at, end, before == Some(true));
        // 连续制表符对应空列，显示分界，否则金额虽已标亮，却看不出换到了哪一列。
        for piece in &mut side.pieces {
            if piece.text.contains('\t') { piece.text = piece.text.replace('\t', " │ "); }
        }
        side
    }
}

pub fn compare(a: String, b: String) -> Difference {
    let (mut a, mut b) = (Doc::new(a), Doc::new(b));
    (a.covered, b.covered) = covered(&Sheet::new(&a.tokens), &Sheet::new(&b.tokens));
    // 逐句对齐必须尊重逐词覆盖。重复句删去一份时，不能将已判为独有的那份再配给另一边。
    let keys = |d: &Doc, side: u8| d.units.iter().map(|u|
        (u.key, if d.only(u.words) == 0 { 0 } else { side })
    ).collect::<Vec<_>>();
    let deadline = Instant::now() + Duration::from_secs(3);
    let ops = textdiff::capture_diff_slices_deadline(Algorithm::Patience, &keys(&a, 1), &keys(&b, 2), Some(deadline));
    let mut out = Difference { a: a.whole(), b: b.whole(), places: vec![], more_places: 0, moved: 0 };
    for op in ops.iter().filter(|op| !matches!(op, DiffOp::Equal { .. })) {
        let (x, y) = (op.old_range(), op.new_range());
        let only = |d: &Doc, r: &std::ops::Range<usize>| r.clone().map(|u| d.only(d.units[u].words)).sum::<usize>();
        if only(&a, &x) + only(&b, &y) == 0 {
            out.moved += 1;
            continue;
        }
        if out.places.len() == MOST_PLACES {
            out.more_places += 1;
            continue;
        }
        // Markdown 表头和首行之间还有一行 |---|---|，此处需要的是付款方等列名。
        let before = a.units[..x.start].iter().rev().map(|u| a.text[u.text.0..u.text.1].trim())
            .find(|s| !(s.contains('|') && s.chars().all(|c| c.is_whitespace() || "|:-".contains(c))))
            .unwrap_or("");
        let skip = before.chars().count().saturating_sub(CONTEXT);
        let chapter = if y.is_empty() { a.chapter(x.start) } else { b.chapter(y.start) };
        let (left, right) = (a.sides(x), b.sides(y));
        let n = left.len().max(right.len());
        let mut left = left.into_iter();
        let mut right = right.into_iter();
        for page in 0..n {
            if out.places.len() == MOST_PLACES {
                out.more_places += n - page;
                break;
            }
            out.places.push(Place {
                chapter: chapter.to_string(),
                before: if page == 0 { before.chars().skip(skip).collect::<String>().replace('\t', " │ ") } else { String::new() },
                a: left.next().unwrap_or_default(),
                b: right.next().unwrap_or_default(),
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chapter(n: u32) -> String {
        let line = |k: u32| (0..30).map(|i| char::from_u32(0x4E00 + (n * 977 + k * 131 + i * 7) % 19_000).unwrap()).collect::<String>();
        format!("第{n}章 标题{n}\n{}。{}！\n“{}。”\n", line(1), line(2), line(3))
    }
    fn only(side: &Side) -> String {
        side.pieces.iter().filter(|p| p.only).map(|p| p.text.as_str()).collect()
    }

    #[test]
    fn extra_chapters_are_named() {
        let book = |r: std::ops::RangeInclusive<u32>| r.map(chapter).collect::<String>();
        let d = compare(book(1..=10), book(1..=12));
        assert_eq!((d.a.only, d.a.chapters.len()), (0, 0));
        assert_eq!(d.b.chapters, ["第11章 标题11", "第12章 标题12"]);
        assert_eq!((d.places.len(), d.moved), (1, 0), "{:?}", d.places);
        assert!(d.places[0].a.pieces.is_empty() && only(&d.places[0].b).starts_with("第11章"));
        let d = compare(book(1..=10), book(5..=12));
        assert_eq!((d.a.chapters.len(), d.b.chapters.len()), (4, 2));
    }

    #[test]
    fn only_the_changed_words_are_marked() {
        let a = "甲方应当在收到发票之后的三十日之内付清全部货款。乙方负责把货物送到甲方指定的仓库门口。";
        let d = compare(a.into(), a.replace("三十", "六十"));
        assert_eq!(d.places.len(), 1);
        assert_eq!((only(&d.places[0].a).as_str(), only(&d.places[0].b).as_str()), ("三", "六"));
        // 换行、标点、顺序不同，都不算少了文字
        let (x, y) = a.split_once('。').unwrap();
        let d = compare(a.into(), format!("{}\n\n{x}", y.trim_end_matches('。')));
        assert_eq!((d.a.only, d.b.only, d.places.len()), (0, 0, 0));
        assert!(d.moved > 0);
    }

    #[test]
    fn markdown_payment_change_shows_the_column_names() {
        let row = |a, b| format!("| 项目 | 甲方支付 | 乙方支付 |\n|:---|---:|---:|\n|违约金|{a}|{b}|\n");
        let d = compare(row("3000", "-"), row("-", "3000"));
        assert_eq!((d.a.only, d.b.only), (1, 1));
        assert!(d.places[0].before.contains("甲方支付 | 乙方支付"));
    }
}
