use switchboard_project::{CaptionLine, CaptionStyle, Captions, Segment, Speaker, caption_rows};

pub const FONT: &str = "Segoe UI Black";
const FONT_HEIGHT: f64 = 1.33;
const YOU: &str = "&H40DDFF&";
const FRIENDS: &str = "&HFFD65E&";

fn time(ms: i64) -> String {
    let cs = ms.max(0) / 10;
    format!("{}:{:02}:{:02}.{:02}", cs / 360_000, cs / 6000 % 60, cs / 100 % 60, cs % 100)
}

fn escaped(text: &str) -> String {
    text.replace(['\r', '\n'], " ").replace('\\', "\u{29F5}").replace('{', "\\{").replace('}', "\\}")
}

fn events(c: &Captions, line: &CaptionLine, seg: &Segment, (w, h): (f64, f64), out: &mut String) {
    let at = c.layout(line, w, h);
    let shrunk = if at.em < c.em(w, h) { format!("\\fs{:.2}", at.em * FONT_HEIGHT) } else { String::new() };
    let words: Vec<String> = line.words.iter().map(|w| c.cased(&w.text)).collect();
    let rows = caption_rows(&words, at.max_width / at.em);
    let top = at.center_y - rows.len() as f64 * at.row / 2.0;
    let accent = if line.speaker == Some(Speaker::Friends) { FRIENDS } else { YOU };
    let highlight = c.style == CaptionStyle::Highlight;
    let moments: Vec<(i64, i64, usize)> = if highlight {
        let start = |i: usize| if i == 0 { line.start_ms() } else { line.words[i].start_ms };
        (0..words.len()).map(|i| (start(i), if i + 1 < words.len() { start(i + 1) } else { line.end_ms() }, i)).collect()
    } else {
        vec![(line.start_ms(), line.end_ms(), usize::MAX)]
    };
    for (from, to, spoken) in moments {
        let (from, to) = (from.max(seg.trim_start_ms) - seg.trim_start_ms, to.min(seg.trim_end_ms) - seg.trim_start_ms);
        if to <= from {
            continue;
        }
        for (n, row) in rows.iter().enumerate() {
            let text: Vec<String> = row
                .clone()
                .map(|i| {
                    let word = escaped(&words[i]);
                    if i == spoken { format!("{{\\1c{accent}}}{word}{{\\1c&HFFFFFF&}}") } else { word }
                })
                .collect();
            let edge = if c.style == CaptionStyle::Box { "\\h" } else { "" };
            out.push_str(&format!(
                "Dialogue: 0,{},{},Caption,,0,0,0,,{{\\an5\\q2\\pos({:.1},{:.1}){shrunk}}}{edge}{}{edge}\n",
                time(from),
                time(to),
                at.center_x,
                top + (n as f64 + 0.5) * at.row,
                text.join(" "),
            ));
        }
    }
}

pub fn ass(seg: &Segment, width: u32, height: u32) -> Option<String> {
    let c = seg.edits()?.captions.as_ref()?;
    let size = (width as f64, height as f64);
    let mut lines = String::new();
    for line in c.lines.iter().filter(|l| l.end_ms() > seg.trim_start_ms && l.start_ms() < seg.trim_end_ms) {
        events(c, line, seg, size, &mut lines);
    }
    if lines.is_empty() {
        return None;
    }
    let em = c.em(size.0, size.1);
    let (border, edge) = if c.style == CaptionStyle::Box { (3, 0.06) } else { (1, 0.085) };
    Some(format!(
        "[Script Info]\nScriptType: v4.00+\nPlayResX: {width}\nPlayResY: {height}\nScaledBorderAndShadow: yes\nWrapStyle: 2\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Caption,{FONT},{:.2},&H00FFFFFF,&H00FFFFFF,&H00100D0C,&H00100D0C,0,0,0,0,100,100,0,0,{border},{:.2},0,5,0,0,0,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n{lines}",
        em * FONT_HEIGHT,
        em * edge,
    ))
}
