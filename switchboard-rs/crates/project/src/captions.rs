use std::ops::Range;

use serde::{Deserialize, Serialize};

use crate::{TextSize, uuid};

pub const MAX_CAPTION_LINES: usize = 5000;
const LINE_CHARS: usize = 30;
const LINE_WORDS: usize = 7;
const LINE_PAUSE_MS: i64 = 600;
const LINE_HOLD_MS: i64 = 350;
const SHORTEST_LINE_MS: i64 = 300;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum CaptionStyle {
    #[default]
    Highlight,
    Outline,
    Box,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Speaker {
    You,
    Friends,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CaptionWord {
    pub start_ms: i64,
    pub end_ms: i64,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CaptionLine {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speaker: Option<Speaker>,
    pub words: Vec<CaptionWord>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Captions {
    pub style: CaptionStyle,
    pub size: TextSize,
    pub y: f64,
    #[serde(default)]
    pub uppercase: bool,
    pub lines: Vec<CaptionLine>,
}

impl Default for Captions {
    fn default() -> Self {
        Captions { style: CaptionStyle::default(), size: TextSize::Medium, y: 0.8, uppercase: false, lines: Vec::new() }
    }
}

impl CaptionLine {
    pub fn start_ms(&self) -> i64 {
        self.words.first().map_or(0, |w| w.start_ms)
    }

    pub fn end_ms(&self) -> i64 {
        self.words.last().map_or(0, |w| w.end_ms)
    }

    pub fn text(&self) -> String {
        self.words.iter().map(|w| w.text.as_str()).collect::<Vec<_>>().join(" ")
    }

    pub fn set_text(&mut self, text: &str) {
        let fresh: Vec<&str> = text.split_whitespace().collect();
        if fresh.len() == self.words.len() {
            for (w, t) in self.words.iter_mut().zip(fresh) {
                w.text = t.to_string();
            }
            return;
        }
        let (start, end) = (self.start_ms(), self.end_ms());
        let total: usize = fresh.iter().map(|w| w.chars().count() + 1).sum();
        let mut at = 0;
        let time = |chars: usize| start + (end - start) * chars as i64 / total.max(1) as i64;
        self.words = fresh
            .iter()
            .map(|t| {
                let from = at;
                at += t.chars().count() + 1;
                CaptionWord { start_ms: time(from), end_ms: time(at), text: t.to_string() }
            })
            .collect();
    }

    pub fn spoken_word(&self, ms: f64) -> usize {
        self.words.iter().rposition(|w| w.start_ms as f64 <= ms).unwrap_or(0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CaptionLayout {
    pub em: f64,
    pub max_width: f64,
    pub row: f64,
    pub center_x: f64,
    pub center_y: f64,
}

fn glyph_ems(c: char) -> f64 {
    match c {
        'i' | 'j' | 'l' | '!' | '\'' | '.' | ',' | ':' | ';' | '|' | 'I' => 0.34,
        'm' | 'w' | 'M' | 'W' | '@' | '%' => 0.98,
        'f' | 't' | 'r' | '-' | '(' | ')' => 0.46,
        c if c.is_ascii_uppercase() || c.is_ascii_digit() => 0.72,
        c if c.is_ascii() => 0.61,
        c if c as u32 >= 0x1100 => 1.0,
        _ => 0.64,
    }
}

fn text_ems(text: &str) -> f64 {
    text.chars().map(glyph_ems).sum()
}

pub fn caption_rows(words: &[String], max_ems: f64) -> Vec<Range<usize>> {
    const SPACE: f64 = 0.28;
    let widths: Vec<f64> = words.iter().map(|w| text_ems(w)).collect();
    let fill = |limit: f64| {
        let mut rows: Vec<Range<usize>> = Vec::new();
        let mut width = 0.0;
        for (i, w) in widths.iter().enumerate() {
            match rows.last_mut() {
                Some(r) if width + SPACE + w <= limit => {
                    r.end = i + 1;
                    width += SPACE + w;
                }
                _ => {
                    rows.push(i..i + 1);
                    width = *w;
                }
            }
        }
        rows
    };
    let greedy = fill(max_ems);
    if greedy.len() < 2 {
        return greedy;
    }
    let total: f64 = widths.iter().sum::<f64>() + SPACE * (words.len() - 1) as f64;
    let mut limit = total / greedy.len() as f64;
    while limit < max_ems {
        let rows = fill(limit);
        if rows.len() <= greedy.len() {
            return rows;
        }
        limit += 0.5;
    }
    greedy
}

impl Captions {
    pub fn active(&self, ms: f64) -> impl Iterator<Item = &CaptionLine> {
        self.lines.iter().filter(move |l| ms >= l.start_ms() as f64 && ms < l.end_ms() as f64)
    }

    pub fn raised(&self, line: &CaptionLine) -> bool {
        line.speaker == Some(Speaker::Friends)
            && self.lines.iter().any(|o| o.speaker != line.speaker && o.start_ms() < line.end_ms() && o.end_ms() > line.start_ms())
    }

    pub fn em(&self, width: f64, height: f64) -> f64 {
        height.min(width * 1.25) * self.size.fraction()
    }

    pub fn layout(&self, line: &CaptionLine, width: f64, height: f64) -> CaptionLayout {
        let max_width = width * 0.86;
        let longest = line.words.iter().map(|w| text_ems(&self.cased(&w.text))).fold(1.0, f64::max);
        let em = self.em(width, height).min(max_width / longest);
        let row = em * if self.style == CaptionStyle::Box { 1.45 } else { 1.25 };
        let center_y = self.y * height - if self.raised(line) { row * 2.3 } else { 0.0 };
        CaptionLayout { em, max_width, row, center_x: width / 2.0, center_y: center_y.max(row) }
    }

    pub fn cased(&self, text: &str) -> String {
        if self.uppercase { text.to_uppercase() } else { text.to_string() }
    }

    pub fn shift(&mut self, delta_ms: i64) {
        for w in self.lines.iter_mut().flat_map(|l| &mut l.words) {
            w.start_ms += delta_ms;
            w.end_ms += delta_ms;
        }
    }

    pub fn replace(&mut self, from_ms: i64, to_ms: i64, fresh: Vec<CaptionLine>) {
        self.lines.retain(|l| l.end_ms() <= from_ms || l.start_ms() >= to_ms);
        self.lines.extend(fresh);
        self.lines.sort_by_key(CaptionLine::start_ms);
    }

    pub(crate) fn sanitize(&mut self) {
        self.y = self.y.clamp(0.05, 0.95);
        self.lines.truncate(MAX_CAPTION_LINES);
        for l in &mut self.lines {
            l.words.truncate(100);
            for w in &mut l.words {
                w.text.retain(|c| !c.is_control());
                w.end_ms = w.end_ms.max(w.start_ms + 1);
            }
            l.words.retain(|w| !w.text.trim().is_empty());
        }
        self.lines.retain(|l| !l.words.is_empty());
        self.lines.sort_by_key(CaptionLine::start_ms);
    }
}

pub fn caption_lines(words: Vec<CaptionWord>, speaker: Option<Speaker>) -> Vec<CaptionLine> {
    let mut lines: Vec<CaptionLine> = Vec::new();
    for w in words {
        let fits = lines.last().is_some_and(|l| {
            let ends_sentence = l.words.last().is_some_and(|p| p.text.ends_with(['.', '?', '!']));
            !ends_sentence
                && l.words.len() < LINE_WORDS
                && l.text().chars().count() + 1 + w.text.chars().count() <= LINE_CHARS
                && w.start_ms - l.end_ms() < LINE_PAUSE_MS
        });
        match lines.last_mut() {
            Some(l) if fits => l.words.push(w),
            _ => lines.push(CaptionLine { id: uuid(), speaker, words: vec![w] }),
        }
    }
    for i in 0..lines.len() {
        let next = lines.get(i + 1).map_or(i64::MAX, CaptionLine::start_ms);
        let start = lines[i].start_ms();
        if let Some(w) = lines[i].words.last_mut() {
            w.end_ms = (w.end_ms + LINE_HOLD_MS).max(start + SHORTEST_LINE_MS).min(next).max(w.start_ms + 1);
        }
    }
    lines
}
