//! Maximus MECCA source artwork (.MEC), including Imperator's `v4color`.

use crate::ans_io::Document;
use crate::canvas::{Canvas, Cell, Color, DEFAULT_WIDTH, MAX_CELLS};
use crate::encoding::{decode_cp437, encode_cp437};
use crate::sauce::{self, Sauce};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

/// Imperator limits input to 2 MiB.
const MAX_SOURCE_BYTES: usize = 2 * 1024 * 1024;
const DOS_NAMES: [&str; 16] = [
    "black",
    "blue",
    "green",
    "cyan",
    "red",
    "magenta",
    "brown",
    "gray",
    "darkgray",
    "lightblue",
    "lightgreen",
    "lightcyan",
    "lightred",
    "lightmagenta",
    "yellow",
    "white",
];
const DOS_TO_ANSI: [u8; 16] = [0, 4, 2, 6, 1, 5, 3, 7, 8, 12, 10, 14, 9, 13, 11, 15];

pub fn matches_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("mec"))
}

fn dos_index(name: &str) -> Option<usize> {
    match name {
        "grey" => Some(7),
        "darkgrey" | "lightgray" | "lightgrey" => Some(8),
        _ => DOS_NAMES.iter().position(|&candidate| name == candidate),
    }
}

fn source_size(bytes: &[u8]) -> Result<(), String> {
    if bytes.len() > MAX_SOURCE_BYTES {
        return Err("MECCA source exceeds the 2 MiB limit".into());
    }
    Ok(())
}

enum Directive {
    Graphics,
    EndColor,
    NamedColor(usize),
    Foreground(usize),
    Background {
        color: usize,
        after_color: bool,
    },
    Bright,
    Dim,
    Steady,
    Save,
    Restore {
        emit: bool,
    },
    Blink,
    Extended {
        fg: Color,
        bg: Color,
    },
    Locate {
        row: u8,
        column: u8,
    },
    Up,
    Down,
    Left,
    Right,
    ClearToEndOfLine,
    Repeat {
        pattern: [u8; 24],
        len: usize,
        count: u8,
    },
    Byte(u8),
}

// Parse the whole bracket before rendering so a literal tag cannot partly execute.
fn parse_bracket(bytes: &[u8]) -> Result<Option<Vec<Directive>>, String> {
    use Directive::*;

    let text: String = bytes
        .iter()
        .filter(|&&byte| byte != b'\r')
        .map(|&byte| {
            if byte.is_ascii() {
                char::from(byte)
            } else {
                decode_cp437(byte)
            }
        })
        .collect();
    let text = text.to_ascii_lowercase();
    let mut words = text
        .split(|c: char| c.is_ascii_whitespace() || matches!(c, ',' | ';'))
        .filter(|word| !word.is_empty());
    let mut directives = Vec::new();
    while let Some(word) = words.next() {
        let mut operand = || {
            words
                .next()
                .ok_or_else(|| format!("missing [{word}] operand"))
        };
        let directive = match word {
            "comment" => break,
            "color" | "colour" => Graphics,
            "endcolor" | "endcolour" => EndColor,
            "fg" | "bg" | "on" => {
                let name = operand()?;
                let color = dos_index(name).ok_or_else(|| format!("unknown DOS color `{name}`"))?;
                if word == "fg" {
                    Foreground(color)
                } else {
                    Background {
                        color,
                        after_color: word == "on",
                    }
                }
            }
            "bright" => Bright,
            "dim" => Dim,
            "steady" => Steady,
            "save" => Save,
            "load" | "restore" => Restore {
                emit: word == "load",
            },
            "blink" => Blink,
            "v4color" => Extended {
                fg: extended_color(operand()?)?,
                bg: extended_color(operand()?)?,
            },
            "locate" => Locate {
                row: decimal_byte(operand()?)?,
                column: decimal_byte(operand()?)?,
            },
            "up" => Up,
            "down" => Down,
            "left" => Left,
            "right" => Right,
            "cleol" => ClearToEndOfLine,
            "repeat" | "repeatseq" => {
                let mut pattern = [0; 24];
                let len = if word == "repeat" {
                    1
                } else {
                    usize::from(decimal_byte(operand()?)?)
                };
                if !(1..=pattern.len()).contains(&len) {
                    return Err("[repeatseq] requires 1 to 24 pattern bytes".into());
                }
                for byte in &mut pattern[..len] {
                    *byte = decimal_byte(operand()?)?;
                }
                let count = decimal_byte(operand()?)?;
                if pattern[..len].iter().any(|&byte| byte < 32) {
                    return Err(format!("[{word}] requires printable CP437 bytes"));
                }
                Repeat {
                    pattern,
                    len,
                    count,
                }
            }
            "cls" => Byte(12),
            "cr" => Byte(b'\r'),
            "lf" => Byte(b'\n'),
            "bs" => Byte(8),
            "tab" => Byte(b'\t'),
            _ => {
                if let Some(color) = dos_index(word) {
                    NamedColor(color)
                } else if word.bytes().all(|byte| byte.is_ascii_digit()) {
                    Byte(decimal_byte(word)?)
                } else {
                    return Ok(None);
                }
            }
        };
        directives.push(directive);
    }
    Ok(Some(directives))
}

struct Artwork {
    canvas: Canvas,
    max_height: usize,
    used_height: usize,
    work_left: usize,
    x: usize,
    y: usize,
    style: Cell,
    style_before_v4: Option<Cell>,
    classic: (usize, usize),
    last_classic: Option<(usize, usize)>,
    saved: (usize, usize),
    tags: BTreeMap<(usize, usize), Vec<u8>>,
}

fn tab_stop(x: usize, width: usize) -> usize {
    ((x / 8 + 1) * 8).min(width - 1)
}

impl Artwork {
    fn charge(&mut self, cells: usize) -> Result<(), String> {
        self.work_left = self
            .work_left
            .checked_sub(cells)
            .ok_or("MECCA drawing exceeds the rendering work limit")?;
        Ok(())
    }

    fn ensure_row(&mut self) -> Result<(), String> {
        let needed = self.y + 1;
        if needed > self.max_height {
            return Err(format!("MECCA artwork exceeds the canvas at row {needed}"));
        }
        if needed > self.canvas.height() {
            let height = needed.max(self.canvas.height() * 2).min(self.max_height);
            self.canvas
                .resize(self.canvas.width(), height)
                .map_err(|error| error.to_string())?;
        }
        self.used_height = self.used_height.max(needed);
        Ok(())
    }

    fn source_byte(&mut self, byte: u8) -> Result<(), String> {
        if byte == b'\r' {
            Ok(())
        } else {
            self.byte(byte)
        }
    }

    fn byte(&mut self, byte: u8) -> Result<(), String> {
        let width = self.canvas.width();
        self.last_classic = None;
        match byte {
            b'\r' => self.x = 0,
            b'\n' => {
                self.x = 0;
                self.y += 1;
            }
            8 => self.x = self.x.saturating_sub(1),
            b'\t' => self.x = tab_stop(self.x, width),
            12 => {
                self.charge(width * self.canvas.height())?;
                self.canvas.clear(Cell::default());
                self.tags.clear();
                (self.x, self.y, self.used_height) = (0, 0, 1);
            }
            0..=31 => return Err(format!("unsupported MECCA control byte 0x{byte:02X}")),
            _ => {
                if self.x == width {
                    self.x = 0;
                    self.y += 1;
                }
                self.charge(1)?;
                self.ensure_row()?;
                self.tags.remove(&(self.y, self.x));
                self.canvas.set(
                    self.x,
                    self.y,
                    Cell {
                        ch: decode_cp437(byte),
                        ..self.style
                    },
                );
                self.x += 1;
            }
        }
        Ok(())
    }

    fn set_classic(&mut self) {
        let (fg, bg) = self.classic;
        self.style = Cell {
            fg: Color::Ansi(DOS_TO_ANSI[fg]),
            bg: Color::Ansi(DOS_TO_ANSI[bg]),
            ..Cell::default()
        };
        self.style_before_v4 = None;
        self.last_classic = Some(self.classic);
    }

    fn bracket(&mut self, source: &[u8]) -> Result<(), String> {
        if let Some(directives) = parse_bracket(&source[1..source.len() - 1])? {
            for directive in directives {
                self.apply(directive)?;
            }
        } else {
            self.byte(b'[')?;
            let start = (self.y, self.x - 1);
            for &byte in &source[1..] {
                self.source_byte(byte)?;
            }
            self.tags.insert(start, source.to_vec());
        }
        Ok(())
    }

    fn apply(&mut self, directive: Directive) -> Result<(), String> {
        use Directive::*;

        match directive {
            Graphics => self.last_classic = None,
            EndColor => {
                if let Some(style) = self.style_before_v4.take() {
                    self.style = style;
                }
                self.last_classic = None;
            }
            NamedColor(color) => {
                self.classic = (color, 0);
                self.set_classic();
            }
            Foreground(color) => {
                self.classic.0 = color;
                self.set_classic();
            }
            Background { color, after_color } => {
                if after_color && self.last_classic != Some(self.classic) {
                    return Err("[on] must immediately follow a classic color".into());
                }
                self.classic.1 = color & 7;
                self.set_classic();
            }
            Bright | Dim | Steady => {
                match directive {
                    Bright => self.classic.0 |= 8,
                    Dim => self.classic.0 &= 7,
                    _ => {}
                }
                self.set_classic();
            }
            Save => self.saved = self.classic,
            Restore { emit } => {
                self.classic = self.saved;
                if emit {
                    self.set_classic();
                }
            }
            Blink => {
                if !matches!(
                    (self.style.fg, self.style.bg),
                    (Color::Ansi(_), Color::Ansi(_))
                ) {
                    return Err(
                        "[blink] after [v4color] depends on the BBS terminal's color mode".into(),
                    );
                }
                self.style.attrs.blink = true;
                self.last_classic = None;
            }
            Extended { fg, bg } => {
                self.style_before_v4.get_or_insert(self.style);
                self.style = Cell {
                    fg,
                    bg,
                    ..Cell::default()
                };
                self.last_classic = None;
            }
            Locate { row, column } => {
                self.y = usize::from(row).saturating_sub(1);
                self.x = usize::from(column)
                    .saturating_sub(1)
                    .min(self.canvas.width() - 1);
                self.last_classic = None;
                if self.y >= self.max_height {
                    return Err(format!("MECCA cursor exceeds the canvas at row {row}"));
                }
            }
            Up | Down | Left | Right => {
                match directive {
                    Up => self.y = self.y.saturating_sub(1),
                    Down => self.y += 1,
                    Left => self.x = self.x.saturating_sub(1),
                    _ => self.x = (self.x + 1).min(self.canvas.width() - 1),
                }
                self.last_classic = None;
            }
            ClearToEndOfLine => {
                let width = self.canvas.width();
                self.charge(width - self.x)?;
                self.ensure_row()?;
                for x in self.x..width {
                    self.tags.remove(&(self.y, x));
                    self.canvas.set(x, self.y, self.style);
                }
                self.last_classic = None;
            }
            Repeat {
                pattern,
                len,
                count,
            } => {
                for _ in 0..count {
                    for &byte in &pattern[..len] {
                        self.byte(byte)?;
                    }
                }
            }
            Byte(byte) => self.byte(byte)?,
        }
        Ok(())
    }
}

fn decimal_byte(word: &str) -> Result<u8, String> {
    word.parse::<u8>()
        .ok()
        .filter(|_| word.bytes().all(|byte| byte.is_ascii_digit()))
        .ok_or_else(|| format!("expected a decimal byte (0-255), got `{word}`"))
}

fn extended_color(word: &str) -> Result<Color, String> {
    if let Some(index) = word.strip_prefix("idx:") {
        return decimal_byte(index).map(Color::Indexed);
    }
    if let Some(hex) = word.strip_prefix("rgb:") {
        if hex.len() == 6 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            if let Ok(value) = u32::from_str_radix(hex, 16) {
                let [_, r, g, b] = value.to_be_bytes();
                return Ok(Color::Rgb(r, g, b));
            }
        }
    }
    Err(format!("expected idx:NN or rgb:RRGGBB, got `{word}`"))
}

/// Render static, CP437 MECCA source without executing BBS commands or includes.
pub fn load(bytes: &[u8]) -> Result<Document, String> {
    source_size(bytes)?;
    let (source, sauce) = sauce::parse(bytes)?;
    let source = source
        .split(|&byte| byte == 0x1a)
        .next()
        .unwrap_or_default();
    let width = sauce
        .as_ref()
        .and_then(Sauce::width)
        .unwrap_or(DEFAULT_WIDTH);
    let height = sauce.as_ref().and_then(Sauce::height);
    let canvas = Canvas::new(width, height.unwrap_or(1)).map_err(|error| error.to_string())?;
    let mut art = Artwork {
        canvas,
        max_height: height.unwrap_or(MAX_CELLS / width),
        used_height: 1,
        work_left: MAX_CELLS * 8,
        x: 0,
        y: 0,
        style: Cell::default(),
        style_before_v4: None,
        classic: (7, 0),
        last_classic: None,
        saved: (0, 0),
        tags: BTreeMap::new(),
    };
    let mut line = 1;
    let mut remaining = source;
    while let Some((&byte, rest)) = remaining.split_first() {
        let (result, tail) = match byte {
            b'[' if rest.first() == Some(&b'[') => (art.byte(b'['), &rest[1..]),
            b'[' => {
                let end = rest
                    .iter()
                    .position(|&byte| byte == b']')
                    .ok_or_else(|| format!("MECCA line {line}: unterminated bracket"))?;
                (art.bracket(&remaining[..end + 2]), &rest[end + 1..])
            }
            _ => (art.source_byte(byte), rest),
        };
        result.map_err(|error| format!("MECCA line {line}: {error}"))?;
        line += remaining[..remaining.len() - tail.len()]
            .iter()
            .filter(|&&byte| byte == b'\n')
            .count();
        remaining = tail;
    }
    if height.is_none() && art.canvas.height() != art.used_height {
        art.canvas
            .resize(width, art.used_height)
            .map_err(|error| error.to_string())?;
    }
    Ok(Document {
        canvas: art.canvas,
        sauce,
        mecca_tags: art.tags,
    })
}

fn classic_dos_index(color: Color) -> Option<usize> {
    let (Color::Ansi(index) | Color::Indexed(index)) = color else {
        return None;
    };
    DOS_TO_ANSI.iter().position(|&ansi| ansi == index)
}

fn color_operand(color: Color) -> Result<String, String> {
    match color {
        Color::Ansi(index @ 0..=15) | Color::Indexed(index) => Ok(format!("idx:{index}")),
        Color::Rgb(r, g, b) => Ok(format!("rgb:{r:02x}{g:02x}{b:02x}")),
        Color::Ansi(_) => Err("ANSI color must be in 0..=15".into()),
    }
}

fn write_style(out: &mut Vec<u8>, cell: Cell) -> Result<bool, String> {
    if cell.attrs.bold || cell.attrs.inverse || cell.attrs.underline {
        return Err("MECCA cannot save bold, inverse, or underline; save as ANSI instead".into());
    }
    match (classic_dos_index(cell.fg), classic_dos_index(cell.bg)) {
        (Some(fg), Some(bg @ 0..=7)) => {
            let (fg, bg) = (DOS_NAMES[fg], DOS_NAMES[bg]);
            write!(out, "[fg {fg} bg {bg}]").expect("writing to Vec");
            if cell.attrs.blink {
                out.extend_from_slice(b"[blink]");
            }
            Ok(false)
        }
        _ => {
            if cell.attrs.blink {
                return Err(
                    "MECCA cannot combine blink with extended colors; save as ANSI instead".into(),
                );
            }
            let (fg, bg) = (color_operand(cell.fg)?, color_operand(cell.bg)?);
            write!(out, "[v4color {fg} {bg}]").expect("writing to Vec");
            Ok(true)
        }
    }
}

// Replay the tag's text layout to check that saving its raw bytes won't replace artwork.
fn matching_tag_end(
    canvas: &Canvas,
    row_ends: &[usize],
    source: &[u8],
    (mut y, mut x): (usize, usize),
    style: Cell,
) -> Option<(usize, usize)> {
    let width = canvas.width();
    for &byte in source {
        match byte {
            b'\r' => {}
            b'\n' => {
                if x < *row_ends.get(y)? {
                    return None;
                }
                x = 0;
                y += 1;
            }
            b'\t' => {
                let next = tab_stop(x, width);
                if (x..next).any(|column| canvas.get(column, y) != Some(&Cell::default())) {
                    return None;
                }
                x = next;
            }
            0..=31 => return None,
            _ => {
                if x == width {
                    x = 0;
                    y += 1;
                }
                let expected = Cell {
                    ch: decode_cp437(byte),
                    ..style
                };
                if canvas.get(x, y) != Some(&expected) {
                    return None;
                }
                x += 1;
            }
        }
    }
    Some((y, x))
}

/// Write compilable MECCA source, using Imperator syntax only for extended colors.
pub fn save(document: &Document) -> Result<Vec<u8>, String> {
    let canvas = &document.canvas;
    let width = canvas.width();
    let row_ends = if document.mecca_tags.is_empty() {
        Vec::new()
    } else {
        (0..canvas.height())
            .map(|y| {
                (0..width)
                    .rfind(|&x| canvas.get(x, y) != Some(&Cell::default()))
                    .map_or(0, |x| x + 1)
            })
            .collect()
    };
    let mut tags = document.mecca_tags.iter().peekable();
    let mut out = Vec::new();
    let mut style = None;
    let mut v4_open = false;
    let (mut y, mut x) = (0, 0);
    while y < canvas.height() {
        if x == width {
            y += 1;
            x = 0;
            if y < canvas.height() {
                out.extend_from_slice(b"\r\n");
            }
            continue;
        }
        while tags.peek().is_some_and(|(start, _)| **start < (y, x)) {
            tags.next();
        }
        let cell = *canvas.get(x, y).unwrap();
        let location = |error| format!("MECCA cell ({}, {}): {error}", x + 1, y + 1);
        let key = (cell.fg, cell.bg, cell.attrs);
        if style != Some(key) {
            if v4_open {
                out.extend_from_slice(b"[endcolor]");
            }
            v4_open = write_style(&mut out, cell).map_err(location)?;
            style = Some(key);
        }
        if let Some((&start, source)) = tags.next_if(|(start, _)| **start == (y, x)) {
            if let Some(end) = matching_tag_end(canvas, &row_ends, source, start, cell) {
                out.extend_from_slice(source);
                (y, x) = end;
                source_size(&out)?;
                continue;
            }
        }
        let byte = encode_cp437(cell.ch)
            .filter(|&byte| byte >= 32)
            .ok_or_else(|| {
                location(format!(
                    "'{}' is not printable CP437; save as UTF-8 ANSI instead",
                    cell.ch
                ))
            })?;
        let limit = tags.peek().map_or(width, |(start, _)| {
            let (row, col) = **start;
            if row == y {
                col
            } else {
                width
            }
        });
        let count = (x + 1..limit)
            .take(254)
            .take_while(|&next| canvas.get(next, y) == Some(&cell))
            .count()
            + 1;
        // Explicit bounded runs avoid the compiler's wrapping 8-bit run counter.
        if count >= 4 {
            write!(out, "[repeat {byte} {count}]").expect("writing to Vec");
        } else {
            for _ in 0..count {
                out.push(byte);
                if byte == b'[' {
                    out.push(byte);
                }
            }
        }
        x += count;
        source_size(&out)?;
    }
    if v4_open {
        out.extend_from_slice(b"[endcolor]");
    }
    out.extend_from_slice(b"[gray]");
    if let Some(metadata) = &document.sauce {
        sauce::append(&mut out, metadata, canvas.width(), canvas.height())?;
    } else if canvas.width() != DEFAULT_WIDTH {
        sauce::append(&mut out, &Sauce::default(), canvas.width(), canvas.height())?;
    }
    source_size(&out)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_io;

    #[test]
    fn loads_maximus_artwork_commands_and_cp437() {
        let input = b"[cls LIGHTRED,\ton blue;blink]A[[\xdb\r\n\
            [locate 2 3 fg green steady repeat 176 3 repeatseq 2 65 66 2][comment \x82 ignored]\x1a[nonsense]";
        let document = file_io::load(
            Path::new("screen.MEC"),
            input,
            crate::encoding::Encoding::Utf8,
        )
        .unwrap();
        let canvas = document.canvas;
        assert_eq!((canvas.width(), canvas.height()), (80, 2));
        let cell = |x, y| *canvas.get(x, y).unwrap();
        assert_eq!(cell(0, 0).fg, Color::Ansi(9));
        assert_eq!(cell(0, 0).bg, Color::Ansi(4));
        assert!(cell(0, 0).attrs.blink);
        assert_eq!(cell(1, 0).ch, '[');
        assert_eq!(cell(2, 0).ch, '\u{2588}');
        assert_eq!(cell(1, 1), Cell::default());
        assert_eq!(cell(2, 1).fg, Color::Ansi(2));
        assert_eq!(cell(2, 1).bg, Color::Ansi(4));
        assert!(!cell(2, 1).attrs.blink);
        assert_eq!(cell(4, 1).ch, '\u{2591}');
        assert_eq!((cell(5, 1).ch, cell(8, 1).ch), ('A', 'B'));
    }

    #[test]
    fn graphics_section_markers_preserve_the_active_color() {
        let document = load(b"[colour lightred]A[ENDCOLOR]B[color]C[endcolour blue]D").unwrap();
        let canvas = document.canvas;
        for (x, ch) in "ABCD".chars().enumerate() {
            let cell = canvas.get(x, 0).unwrap();
            assert_eq!(cell.ch, ch);
            assert_eq!(cell.fg, Color::Ansi(if x < 3 { 9 } else { 4 }));
        }
    }

    #[test]
    fn endcolor_restores_the_style_from_before_v4color() {
        let canvas = load(b"[v4color rgb:028cff idx:236]Title[endcolor]\r\nBody")
            .unwrap()
            .canvas;
        assert_eq!(
            canvas.get(0, 0),
            Some(&Cell {
                ch: 'T',
                fg: Color::Rgb(2, 140, 255),
                bg: Color::Indexed(236),
                ..Cell::default()
            })
        );
        assert_eq!(
            canvas.get(0, 1),
            Some(&Cell {
                ch: 'B',
                ..Cell::default()
            })
        );

        let canvas = load(
            b"[fg lightred bg blue blink]A[v4color idx:32 idx:16]B\
                [v4color idx:42 rgb:0001ff]C[endcolour]D[v4color idx:12 idx:15]EF",
        )
        .unwrap()
        .canvas;
        let cell = |x| *canvas.get(x, 0).unwrap();
        assert_eq!(cell(1).fg, Color::Indexed(32));
        assert_eq!(cell(2).bg, Color::Rgb(0, 1, 255));
        assert_eq!(cell(3), Cell { ch: 'D', ..cell(0) });
        assert_eq!(cell(5).fg, Color::Indexed(12));
        assert_eq!(cell(5).bg, Color::Indexed(15));
    }

    #[test]
    fn unsupported_tags_are_literal_and_do_not_apply_partial_commands() {
        let document = load(
            b"[v4color rgb:028cff idx:236]A[SyS_Name Caf\x82][cls include other.mec][endcolor][green]B",
        )
        .unwrap();
        let expected = "A[SyS_Name Caf\u{e9}][cls include other.mec]B";
        for (x, ch) in expected.chars().enumerate() {
            let cell = document.canvas.get(x, 0).unwrap();
            assert_eq!(cell.ch, ch);
            assert_eq!(
                cell.fg,
                if ch == 'B' {
                    Color::Ansi(2)
                } else {
                    Color::Rgb(2, 140, 255)
                }
            );
        }

        let saved = save(&document).unwrap();
        let tags = b"A[SyS_Name Caf\x82][cls include other.mec][endcolor]";
        assert!(saved.windows(tags.len()).any(|bytes| bytes == tags));
        assert_eq!(load(&saved).unwrap().canvas, document.canvas);
    }

    #[test]
    fn multiline_tags_preserve_whitespace_and_round_trip() {
        let original = b"A[Unknown\r\n\tCaf\x82]B";
        let document = load(original).unwrap();
        let escaped = load(b"A[[Unknown\r\n\tCaf\x82]B").unwrap();
        assert_eq!(document.canvas, escaped.canvas);
        let saved = save(&document).unwrap();
        assert!(saved.windows(original.len()).any(|bytes| bytes == original));
        assert_eq!(load(&saved).unwrap().canvas, document.canvas);
    }

    #[test]
    fn only_unchanged_source_tags_are_written_unescaped() {
        let mut document = load(b"[[Sys_Name][Sys_Name][Sys_Name]X").unwrap();
        document.canvas.set(
            21,
            0,
            Cell {
                ch: 'Y',
                ..Cell::default()
            },
        );
        document.canvas.set(
            30,
            0,
            Cell {
                ch: 'Z',
                ..Cell::default()
            },
        );
        let saved = save(&document).unwrap();
        assert!(saved.starts_with(b"[fg gray bg black][[Sys_Name][Sys_Name][[Yys_Name]Z"));
        assert_eq!(load(&saved).unwrap().canvas, document.canvas);

        let overwritten = load(b"[Sys_Name][cr][[Sys_Name]").unwrap();
        let saved = save(&overwritten).unwrap();
        assert!(saved.starts_with(b"[fg gray bg black][[Sys_Name]"));
    }

    #[test]
    fn wrapped_source_tag_saves_without_an_inserted_line_break() {
        let document = load(b"[repeat 65 77][Sys_Name]B").unwrap();
        let saved = save(&document).unwrap();
        assert!(saved.starts_with(b"[fg gray bg black][repeat 65 77][Sys_Name]B"));
        assert_eq!(load(&saved).unwrap().canvas, document.canvas);

        let document = load(b"[repeat 91 5][Sys_Name]B").unwrap();
        let saved = save(&document).unwrap();
        assert!(saved.starts_with(b"[fg gray bg black][repeat 91 5][Sys_Name]B"));
        assert_eq!(load(&saved).unwrap().canvas, document.canvas);
    }

    #[test]
    fn saves_all_classic_palette_pairs_with_standard_color_tags() {
        let mut canvas = Canvas::new(16, 8).unwrap();
        for bg in 0..8 {
            for fg in 0..16 {
                canvas.set(
                    usize::from(fg),
                    usize::from(bg),
                    Cell {
                        ch: char::from(b'A' + fg),
                        fg: if bg % 2 == 0 {
                            Color::Indexed(fg)
                        } else {
                            Color::Ansi(fg)
                        },
                        bg: if fg % 2 == 0 {
                            Color::Indexed(bg)
                        } else {
                            Color::Ansi(bg)
                        },
                        ..Cell::default()
                    },
                );
            }
        }
        let document = Document::new(canvas, None);
        let bytes = save(&document).unwrap();
        let (source, _) = sauce::parse(&bytes).unwrap();
        assert!(source.starts_with(b"[fg black bg black]A[fg red bg black]B"));
        assert!(!source
            .windows(b"[v4color".len())
            .any(|bytes| bytes == b"[v4color"));

        let loaded = load(&bytes).unwrap();
        for bg in 0..8 {
            for fg in 0..16 {
                let cell = loaded.canvas.get(usize::from(fg), usize::from(bg)).unwrap();
                assert_eq!((cell.fg, cell.bg), (Color::Ansi(fg), Color::Ansi(bg)));
                assert_eq!(cell.ch, char::from(b'A' + fg));
            }
        }
    }

    #[test]
    fn keeps_bright_backgrounds_and_nonclassic_colors_extended() {
        let mut canvas = Canvas::new(3, 1).unwrap();
        for (x, (fg, bg)) in [
            (Color::Ansi(1), Color::Indexed(8)),
            (Color::Indexed(16), Color::Ansi(0)),
            (Color::Rgb(170, 0, 0), Color::Ansi(0)),
        ]
        .into_iter()
        .enumerate()
        {
            canvas.set(
                x,
                0,
                Cell {
                    ch: 'X',
                    fg,
                    bg,
                    ..Cell::default()
                },
            );
        }
        let bytes = save(&Document::new(canvas, None)).unwrap();
        let (source, _) = sauce::parse(&bytes).unwrap();
        assert_eq!(
            source,
            b"[v4color idx:1 idx:8]X[endcolor][v4color idx:16 idx:0]X[endcolor][v4color rgb:aa0000 idx:0]X[endcolor][gray]"
        );
    }

    #[test]
    fn saves_compilable_styles_and_round_trips_sauce_and_long_runs() {
        let mut canvas = Canvas::new(300, 2).unwrap();
        canvas.clear(Cell {
            ch: '[',
            ..Cell::default()
        });
        canvas.set(
            0,
            0,
            Cell {
                ch: '\u{2588}',
                fg: Color::Rgb(2, 140, 255),
                bg: Color::Indexed(236),
                ..Cell::default()
            },
        );
        canvas.set(
            1,
            0,
            Cell {
                ch: ']',
                fg: Color::Indexed(17),
                bg: Color::Rgb(255, 0, 1),
                ..Cell::default()
            },
        );
        canvas.set(
            299,
            1,
            Cell {
                ch: 'X',
                fg: Color::Indexed(36),
                bg: Color::Indexed(0),
                ..Cell::default()
            },
        );
        let mut metadata = Sauce::default();
        metadata.title = "MECCA test".into();
        metadata.comments.push("Keep these credits".into());
        let document = Document::new(canvas, Some(metadata));
        let bytes = save(&document).unwrap();
        assert!(bytes.starts_with(
            b"[v4color rgb:028cff idx:236]\xdb[endcolor][v4color idx:17 rgb:ff0001]][endcolor][fg gray bg black]"
        ));
        let (source, _) = sauce::parse(&bytes).unwrap();
        assert!(source.ends_with(b"[v4color idx:36 idx:0]X[endcolor][gray]"));
        assert!(bytes
            .windows(b"[repeat 91 255]".len())
            .any(|run| run == b"[repeat 91 255]"));
        let loaded = load(&bytes).unwrap();
        assert_eq!(loaded.canvas, document.canvas);
        let metadata = loaded.sauce.unwrap();
        assert_eq!(metadata.title, "MECCA test");
        assert_eq!(metadata.comments, ["Keep these credits"]);
        assert_eq!(metadata.dimensions(), Some((300, 2)));
    }

    #[test]
    fn rejects_bad_commands_and_unrepresentable_cells() {
        for (source, message) in [
            ("OK\n[fg bogus]", "line 2: unknown DOS color"),
            ("[locate 2]", "missing [locate] operand"),
            ("[repeatseq 25]", "1 to 24 pattern bytes"),
            ("[v4color idx:256 rgb:000000]", "decimal byte"),
            ("[v4color rgb:ABC idx:0]", "rgb:RRGGBB"),
            ("[comment", "unterminated bracket"),
        ] {
            assert!(load(source.as_bytes()).err().unwrap().contains(message));
        }
        let too_tall = "[down]".repeat(MAX_CELLS / DEFAULT_WIDTH) + "X";
        assert!(load(too_tall.as_bytes())
            .err()
            .unwrap()
            .contains("exceeds the canvas"));
        let mut document = Document::new(Canvas::new(1, 1).unwrap(), None);
        for (cell, message) in [
            (
                Cell {
                    ch: '\u{03bb}',
                    ..Cell::default()
                },
                "not printable CP437",
            ),
            (
                Cell {
                    attrs: crate::canvas::Attributes {
                        underline: true,
                        ..Default::default()
                    },
                    ..Cell::default()
                },
                "underline",
            ),
            (
                Cell {
                    fg: Color::Rgb(1, 2, 3),
                    attrs: crate::canvas::Attributes {
                        blink: true,
                        ..Default::default()
                    },
                    ..Cell::default()
                },
                "blink with extended colors",
            ),
        ] {
            document.canvas.set(0, 0, cell);
            assert!(save(&document).unwrap_err().contains(message));
        }
    }
}
