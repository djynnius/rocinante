//! Pure terminal-markdown renderer for the transcript. Turns a source string
//! into styled [`Line`]s with a style-preserving greedy word-wrap. No terminal
//! I/O, so every rule is unit-testable.
//!
//! Supported: fenced code blocks, ATX headers, `-`/`*`/`N.` lists, blockquotes,
//! and inline **bold**, *italic*, `code`, `[link](url)` and `$math$` (LaTeX
//! turned into Unicode: `$\approx 5\text{ GB}$` → `≈ 5 GB`). Unmatched or
//! half-typed markers render literally, so streaming partial output is fine.
//! Underscores inside a word (`Q4_K_M`, `snake_case`) are never emphasis.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use crate::highlight;

/// Inline code color.
const CODE: Color = Color::Rgb(0x35, 0xA7, 0xFF);
/// Bold emphasis color.
const BOLD: Color = Color::Rgb(0xFF, 0x59, 0x64);
/// Link label color.
const LINK: Color = Color::Rgb(0x00, 0xB4, 0xD8);
/// Emphasis color where the terminal can't draw italic.
const EMPHASIS: Color = Color::Rgb(0xE6, 0xDB, 0x74);

/// Whether the terminal draws italic. `screen` and its variants (tmux's
/// long-standing default `TERM`) have no italic and show it as reverse
/// video, which reads as a highlighted block, not emphasis.
fn italic_supported() -> bool {
    static SUPPORTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *SUPPORTED.get_or_init(|| italic_ok_for(std::env::var("TERM").ok().as_deref()))
}

fn italic_ok_for(term: Option<&str>) -> bool {
    !term.is_some_and(|t| t == "screen" || t.starts_with("screen-") || t.starts_with("screen."))
}

/// `*x*` / `_x_`: italic, or a colour where italic would show as a block.
fn emphasis(base: Style) -> Style {
    if italic_supported() {
        base.add_modifier(Modifier::ITALIC)
    } else {
        base.fg(EMPHASIS)
    }
}

/// Render `text` to styled lines wrapped to `width`. `base` styles unstyled
/// runs (default for assistant text, dim for notices). Empty input → no lines.
pub fn render(text: &str, width: usize, base: Style) -> Vec<Line<'static>> {
    if text.is_empty() {
        return Vec::new();
    }
    let width = width.max(1);
    let mut out = Vec::new();
    // An open code fence: its language tag and lines so far.
    let mut fence: Option<(&str, Vec<&str>)> = None;
    // Consecutive `|`-lines are buffered and flushed as an aligned table.
    let mut table: Vec<&str> = Vec::new();
    for raw in text.split('\n') {
        let trimmed = raw.trim_start();

        // Fenced code: the fence lines are dropped and what is between
        // them is highlighted as a block, with line numbers.
        if trimmed.starts_with("```") {
            match fence.take() {
                Some((lang, lines)) => out.extend(code_block(lang, &lines, true, width)),
                None => {
                    if !table.is_empty() {
                        out.extend(render_table(&table, width, base));
                        table.clear();
                    }
                    fence = Some((trimmed.trim_start_matches('`').trim(), Vec::new()));
                }
            }
            continue;
        }
        if let Some((_, lines)) = &mut fence {
            lines.push(raw);
            continue;
        }

        // Table rows accumulate until a non-table line (or end of input).
        if trimmed.starts_with('|') {
            table.push(raw);
            continue;
        }
        if !table.is_empty() {
            out.extend(render_table(&table, width, base));
            table.clear();
        }

        if let Some(rest) = strip_header(trimmed) {
            let content = inline(rest, base.add_modifier(Modifier::BOLD));
            out.extend(wrap_styled(content, width, 0, base));
        } else if let Some(rest) = strip_list(trimmed) {
            let mut content = vec![('•', base), (' ', base)];
            content.extend(inline(rest, base));
            out.extend(wrap_styled(content, width, 2, base));
        } else if let Some(rest) = strip_blockquote(trimmed) {
            let dim = base.add_modifier(Modifier::DIM).fg(Color::DarkGray);
            let content = inline(rest, dim);
            out.extend(wrap_styled(content, width, 0, dim));
        } else {
            let content = inline(raw, base);
            out.extend(wrap_styled(content, width, 0, base));
        }
    }
    // A table that runs to the end of the message still flushes, and so
    // does a code block still streaming in.
    if !table.is_empty() {
        out.extend(render_table(&table, width, base));
    }
    if let Some((lang, lines)) = fence {
        out.extend(code_block(lang, &lines, false, width));
    }
    out
}

/// A fenced code block: highlighted in Monokai on its background, each
/// line numbered in a gutter; long lines wrap under the gutter. `closed`
/// is false while the block is still streaming, so its last line may be
/// partial (and is left out while empty).
fn code_block(lang: &str, lines: &[&str], closed: bool, width: usize) -> Vec<Line<'static>> {
    let mut code = lines.join("\n");
    if closed && !lines.is_empty() {
        code.push('\n');
    }
    code_lines(&highlight::highlight(lang, &code), width)
}

/// Highlighted lines drawn as a code block `width` wide: Monokai's
/// background, a numbered gutter, indent guides, long lines wrapped under
/// the gutter.
pub fn code_lines(highlighted: &[highlight::Runs], width: usize) -> Vec<Line<'static>> {
    let digits = highlighted.len().max(1).to_string().len();
    // "  12 │ ": numbers only when the code keeps a sensible width.
    let gutter = digits + 4;
    let numbered = width >= gutter + 20;
    let room = if numbered { width - gutter } else { width };
    let bg = Style::new().bg(highlight::BACKGROUND);
    let number = bg.fg(highlight::GUTTER);
    let guide = bg.fg(highlight::guide());
    let levels = indent_levels(highlighted);
    let mut out = Vec::new();
    for (n, runs) in highlighted.iter().enumerate() {
        let runs = with_guides(runs, levels.depth[n], levels.unit, guide);
        for (i, chunk) in wrap_runs(&runs, room).into_iter().enumerate() {
            let mut spans = Vec::new();
            if numbered {
                let label = if i == 0 {
                    format!(" {:>digits$} │ ", n + 1)
                } else {
                    format!(" {:>digits$} │ ", "")
                };
                spans.push(Span::styled(label, number));
            }
            let used: usize = chunk.iter().map(|(t, _)| t.chars().count()).sum();
            spans.extend(
                chunk
                    .into_iter()
                    .map(|(t, s)| Span::styled(t, s.bg(highlight::BACKGROUND))),
            );
            if used < room {
                spans.push(Span::styled(" ".repeat(room - used), bg));
            }
            out.push(Line::from(spans));
        }
    }
    out
}

/// How a block is indented: its unit (the smallest indent of two or more
/// spaces, else four) and, per line, the columns of leading space that
/// get guides. A blank line takes the shallower of its neighbours, so
/// guides run unbroken through gaps inside a function.
struct Levels {
    unit: usize,
    depth: Vec<usize>,
}

fn indent_levels(lines: &[highlight::Runs]) -> Levels {
    let lead: Vec<Option<usize>> = lines
        .iter()
        .map(|runs| {
            let text: String = runs.iter().map(|(t, _)| t.as_str()).collect();
            let rest = text.trim_start_matches(' ');
            (!rest.is_empty()).then(|| text.len() - rest.len())
        })
        .collect();
    let unit = lead
        .iter()
        .flatten()
        .copied()
        .filter(|&n| n >= 2)
        .min()
        .unwrap_or(4);
    let depth = (0..lines.len())
        .map(|i| match lead[i] {
            Some(n) => n,
            None => {
                let before = lead[..i].iter().rev().flatten().next();
                let after = lead[i + 1..].iter().flatten().next();
                match (before, after) {
                    (Some(&a), Some(&b)) => a.min(b),
                    _ => 0,
                }
            }
        })
        .collect();
    Levels { unit, depth }
}

/// `runs` with a guide in place of the leading space at each indent level
/// that `depth` columns of indentation fully cover ("        x" with a
/// unit of four: guides at columns 0 and 4). A blank line is padded out to
/// `depth` so its guides show.
fn with_guides(
    runs: &[(String, Style)],
    depth: usize,
    unit: usize,
    guide: Style,
) -> Vec<(String, Style)> {
    let unit = unit.max(1);
    let text: String = runs.iter().map(|(t, _)| t.as_str()).collect();
    let lead = text.len() - text.trim_start_matches(' ').len();
    let blank = lead == text.len();
    let span = if blank { depth } else { lead.min(depth) };
    if span < unit {
        return runs.to_vec();
    }
    let mut out: Vec<(String, Style)> = Vec::new();
    for col in 0..span {
        if col % unit == 0 && col + unit <= span {
            out.push(("│".to_string(), guide));
        } else {
            match out.last_mut() {
                Some((t, s)) if *s == guide.fg(highlight::FOREGROUND) => t.push(' '),
                _ => out.push((" ".to_string(), guide.fg(highlight::FOREGROUND))),
            }
        }
    }
    // The rest of the line, less the columns the guides took.
    let mut skip = span.min(lead);
    for (t, s) in runs {
        let n = t.chars().count();
        if skip >= n {
            skip -= n;
            continue;
        }
        out.push((t.chars().skip(skip).collect(), *s));
        skip = 0;
    }
    out
}

/// Styled runs cut into lines of at most `width` characters; an empty
/// line stays one (empty) line.
fn wrap_runs(runs: &[(String, Style)], width: usize) -> Vec<Vec<(String, Style)>> {
    let mut out: Vec<Vec<(String, Style)>> = vec![Vec::new()];
    let mut used = 0;
    for (text, style) in runs {
        let mut piece = String::new();
        for c in text.chars() {
            if used == width {
                if !piece.is_empty() {
                    out.last_mut()
                        .unwrap()
                        .push((std::mem::take(&mut piece), *style));
                }
                out.push(Vec::new());
                used = 0;
            }
            piece.push(c);
            used += 1;
        }
        if !piece.is_empty() {
            out.last_mut().unwrap().push((piece, *style));
        }
    }
    out
}

/// Column separator / rule color.
const RULE: Style = Style::new().fg(Color::DarkGray).add_modifier(Modifier::DIM);
/// Minimum column width when shrinking a table to fit.
const COL_FLOOR: usize = 3;

/// Render buffered `| … |` rows as a fully bordered box table: an outer
/// border, `│` column dividers, and a `─` rule between every row, each cell
/// padded to its column's max width (one space of padding per side). Falls
/// back to plain text if the block has no `|---|` separator row (so a stray
/// pipe line is never mangled). Always fits within `width`.
fn render_table(rows: &[&str], width: usize, base: Style) -> Vec<Line<'static>> {
    let parsed: Vec<Vec<String>> = rows.iter().map(|r| split_row(r)).collect();
    let Some(sep) = parsed.iter().position(|r| is_separator_row(r)) else {
        // Not a real table — render the raw lines as ordinary text.
        return rows
            .iter()
            .flat_map(|r| wrap_styled(inline(r, base), width, 0, base))
            .collect();
    };

    // Data rows (header + body) with the separator row removed, each cell
    // rendered so inline styling inside a cell survives.
    let data: Vec<Vec<Vec<(char, Style)>>> = parsed
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != sep)
        .map(|(_, r)| r.iter().map(|c| inline(c, base)).collect())
        .collect();
    if data.is_empty() {
        return Vec::new();
    }

    let ncols = data.iter().map(Vec::len).max().unwrap_or(0);
    let mut col: Vec<usize> = (0..ncols)
        .map(|c| {
            data.iter()
                .filter_map(|row| row.get(c))
                .map(Vec::len)
                .max()
                .unwrap_or(0)
        })
        .collect();

    // Shrink the widest columns until the box fits. Overhead per line is a
    // leading `│`, then `│` + two padding spaces per column: `3*ncols + 1`.
    // A final per-line cap guarantees fit even past the floor.
    let overhead = 3 * ncols + 1;
    while col.iter().sum::<usize>() + overhead > width
        && let Some(max) = col.iter().copied().max()
        && max > COL_FLOOR
    {
        if let Some(i) = col.iter().position(|w| *w == max) {
            col[i] -= 1;
        }
    }

    // A horizontal border line with the given junction glyphs; each segment
    // spans a column's inner width (content + two padding spaces).
    let border = |left: char, mid: char, right: char| -> Line<'static> {
        let mut line = vec![(left, RULE)];
        for (c, w) in col.iter().enumerate() {
            if c > 0 {
                line.push((mid, RULE));
            }
            line.extend(std::iter::repeat_n(('─', RULE), w + 2));
        }
        line.push((right, RULE));
        line_from_styled(cap_width(line, width))
    };

    let mut out = Vec::with_capacity(data.len() * 2 + 2);
    let empty = Vec::new();
    out.push(border('┌', '┬', '┐'));
    for (ri, row) in data.iter().enumerate() {
        let mut line = vec![('│', RULE)];
        for (c, w) in col.iter().enumerate() {
            line.push((' ', base));
            push_padded(&mut line, row.get(c).unwrap_or(&empty), *w, base);
            line.push((' ', base));
            line.push(('│', RULE));
        }
        out.push(line_from_styled(cap_width(line, width)));
        // A rule between every row (and under the header), then the bottom.
        if ri + 1 < data.len() {
            out.push(border('├', '┼', '┤'));
        }
    }
    out.push(border('└', '┴', '┘'));
    out
}

/// Split one table row into trimmed cells (drop one leading/trailing `|`).
fn split_row(row: &str) -> Vec<String> {
    let t = row.trim();
    let t = t.strip_prefix('|').unwrap_or(t);
    let t = t.strip_suffix('|').unwrap_or(t);
    t.split('|').map(|c| c.trim().to_string()).collect()
}

/// A GFM separator row: every cell is dashes with optional alignment colons.
fn is_separator_row(cells: &[String]) -> bool {
    !cells.is_empty()
        && cells
            .iter()
            .all(|c| !c.is_empty() && c.contains('-') && c.chars().all(|ch| ch == '-' || ch == ':'))
}

/// Append `cell` to `line`, truncated with `…` past `w`, else space-padded to `w`.
fn push_padded(line: &mut Vec<(char, Style)>, cell: &[(char, Style)], w: usize, base: Style) {
    if w == 0 {
        return;
    }
    if cell.len() > w {
        line.extend(cell.iter().take(w - 1).copied());
        line.push(('…', base));
    } else {
        line.extend(cell.iter().copied());
        line.extend(std::iter::repeat_n((' ', base), w - cell.len()));
    }
}

/// Hard-cap a styled line to `width` characters, marking a cut with `…`.
fn cap_width(mut line: Vec<(char, Style)>, width: usize) -> Vec<(char, Style)> {
    if line.len() > width && width > 0 {
        line.truncate(width - 1);
        line.push(('…', RULE));
    }
    line
}

/// Coalesce a styled char run into a `Line`, merging adjacent equal styles.
fn line_from_styled(chars: Vec<(char, Style)>) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut buf = String::new();
    let mut cur: Option<Style> = None;
    for (ch, style) in chars {
        if cur != Some(style) {
            if let Some(s) = cur {
                spans.push(Span::styled(std::mem::take(&mut buf), s));
            }
            cur = Some(style);
        }
        buf.push(ch);
    }
    if let Some(s) = cur {
        spans.push(Span::styled(buf, s));
    }
    Line::from(spans)
}

/// `#`..`######` header → text after the hashes (and one space).
fn strip_header(line: &str) -> Option<&str> {
    let hashes = line.chars().take_while(|c| *c == '#').count();
    if (1..=6).contains(&hashes) {
        let rest = &line[hashes..];
        if rest.is_empty() {
            return Some("");
        }
        if let Some(stripped) = rest.strip_prefix(' ') {
            return Some(stripped.trim_start());
        }
    }
    None
}

/// `- `/`* `/`+ `/`N. ` list marker → the item text.
fn strip_list(line: &str) -> Option<&str> {
    for m in ["- ", "* ", "+ "] {
        if let Some(rest) = line.strip_prefix(m) {
            return Some(rest);
        }
    }
    let digits = line.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits > 0
        && let Some(rest) = line[digits..].strip_prefix(". ")
    {
        return Some(rest);
    }
    None
}

/// `> ` (or bare `>`) blockquote → the quoted text.
fn strip_blockquote(line: &str) -> Option<&str> {
    line.strip_prefix("> ").or_else(|| line.strip_prefix('>'))
}

/// Inline pass: source → a per-char `(char, Style)` stream, so the wrapper can
/// break anywhere and still carry styles into spans.
fn inline(text: &str, base: Style) -> Vec<(char, Style)> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];

        // Backslash escape: the next marker renders literally.
        if c == '\\' && i + 1 < chars.len() && "*_`[]()\\".contains(chars[i + 1]) {
            out.push((chars[i + 1], base));
            i += 2;
            continue;
        }

        // Math `$…$` / `$$…$$` holding a LaTeX command: shown as Unicode.
        // A `$` with no backslash before the next one (`$5 and $10`) is money.
        if c == '$'
            && let Some((end, math)) = find_math(&chars, i)
        {
            out.extend(latex_to_unicode(&math).chars().map(|ch| (ch, base)));
            i = end;
            continue;
        }

        // `_` emphasis only opens before a word and after a non-word char:
        // `Q4_K_M` and `snake_case` stay as typed.
        let opens_here = c == '*' || (c == '_' && !(i > 0 && is_word(chars[i - 1])));
        if c == '_' && !opens_here {
            // The whole run is literal (`x__y`), not just its first `_`.
            while chars.get(i) == Some(&'_') {
                out.push(('_', base));
                i += 1;
            }
            continue;
        }

        // Bold `**x**` / `__x__` (match doubles before singles).
        if opens_here
            && i + 2 < chars.len()
            && chars[i + 1] == c
            && chars[i + 2] != ' '
            && let Some(close) = find_double(&chars, i + 2, c)
            && close > i + 2
        {
            let style = base.fg(BOLD).add_modifier(Modifier::BOLD);
            out.extend(chars[i + 2..close].iter().map(|&ch| (ch, style)));
            i = close + 2;
            continue;
        }

        // Italic `*x*` / `_x_`.
        if opens_here
            && i + 1 < chars.len()
            && chars[i + 1] != ' '
            && let Some(close) = find_single(&chars, i + 1, c)
            && close > i + 1
        {
            let style = emphasis(base);
            out.extend(chars[i + 1..close].iter().map(|&ch| (ch, style)));
            i = close + 1;
            continue;
        }

        // Inline code `x`.
        if c == '`'
            && let Some(close) = find_char(&chars, i + 1, '`')
        {
            let style = base.fg(CODE);
            out.extend(chars[i + 1..close].iter().map(|&ch| (ch, style)));
            i = close + 1;
            continue;
        }

        // Link `[label](url)` → label styled, url dropped.
        if c == '['
            && let Some((label_end, url_end)) = find_link(&chars, i)
        {
            let style = base.fg(LINK).add_modifier(Modifier::UNDERLINED);
            out.extend(chars[i + 1..label_end].iter().map(|&ch| (ch, style)));
            i = url_end + 1;
            continue;
        }

        out.push((c, base));
        i += 1;
    }
    out
}

fn find_char(chars: &[char], from: usize, target: char) -> Option<usize> {
    (from..chars.len()).find(|&j| chars[j] == target)
}

/// First index `j >= from` of two consecutive `marker` chars.
fn find_double(chars: &[char], from: usize, marker: char) -> Option<usize> {
    (from..chars.len().saturating_sub(1))
        .find(|&j| chars[j] == marker && chars[j + 1] == marker && closes(chars, j, 2, marker))
}

/// First index `j >= from` of a single `marker`, but not one that opens a `**`.
fn find_single(chars: &[char], from: usize, marker: char) -> Option<usize> {
    (from..chars.len()).find(|&j| chars[j] == marker && closes(chars, j, 1, marker))
}

/// A `_` run closes only at the end of a word (not followed by a letter or
/// digit); `*` closes anywhere.
fn closes(chars: &[char], at: usize, len: usize, marker: char) -> bool {
    marker != '_' || !chars.get(at + len).is_some_and(|&c| is_word(c))
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric()
}

/// `$…$` or `$$…$$` at `i` whose body holds a LaTeX command: (index past the
/// closing dollars, body).
fn find_math(chars: &[char], i: usize) -> Option<(usize, String)> {
    let fence = if chars.get(i + 1) == Some(&'$') { 2 } else { 1 };
    let start = i + fence;
    if chars.get(start).is_none_or(|c| c.is_whitespace()) {
        return None;
    }
    let close = (start..chars.len()).find(|&j| {
        chars[j] == '$' && chars[j - 1] != '\\' && (fence == 1 || chars.get(j + 1) == Some(&'$'))
    })?;
    let body: String = chars[start..close].iter().collect();
    if close == start || !body.contains('\\') || body.ends_with(char::is_whitespace) {
        return None;
    }
    Some((close + fence, body))
}

/// LaTeX as plain Unicode, for the forms models write in prose: `\approx`,
/// arrows, comparisons, Greek, `\text{…}`, `\frac{a}{b}`, `^2`, `\%`.
/// Unknown commands lose their backslash.
pub fn latex_to_unicode(src: &str) -> String {
    let chars: Vec<char> = src.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\\' => {
                let Some(&next) = chars.get(i + 1) else {
                    i += 1;
                    continue;
                };
                if !next.is_ascii_alphabetic() {
                    // `\%`, `\$`, `\{`, `\,` (thin space), `\ ` (space).
                    match next {
                        ',' | ';' | ':' | ' ' | '!' => {
                            if next != '!' {
                                out.push(' ');
                            }
                        }
                        other => out.push(other),
                    }
                    i += 2;
                    continue;
                }
                let mut j = i + 1;
                while j < chars.len() && chars[j].is_ascii_alphabetic() {
                    j += 1;
                }
                let name: String = chars[i + 1..j].iter().collect();
                i = j;
                match name.as_str() {
                    "text" | "mathrm" | "textbf" | "mathbf" | "textit" | "mathit"
                    | "operatorname" | "mbox" | "texttt" | "boldsymbol" => {
                        if let Some((arg, end)) = group(&chars, i) {
                            out.push_str(&latex_to_unicode(&arg));
                            i = end;
                        }
                    }
                    "frac" | "dfrac" | "tfrac" => {
                        if let Some((num, end)) = group(&chars, i)
                            && let Some((den, end)) = group(&chars, end)
                        {
                            let wrap = |s: String| {
                                if s.chars().count() > 1
                                    && s.contains(|c: char| !c.is_alphanumeric())
                                {
                                    format!("({s})")
                                } else {
                                    s
                                }
                            };
                            out.push_str(&wrap(latex_to_unicode(&num)));
                            out.push('/');
                            out.push_str(&wrap(latex_to_unicode(&den)));
                            i = end;
                        }
                    }
                    "sqrt" => {
                        out.push('√');
                        if let Some((arg, end)) = group(&chars, i) {
                            let arg = latex_to_unicode(&arg);
                            if arg.chars().count() > 1 {
                                out.push_str(&format!("({arg})"));
                            } else {
                                out.push_str(&arg);
                            }
                            i = end;
                        }
                    }
                    "left" | "right" | "big" | "Big" | "displaystyle" | "quad" | "qquad" => {
                        if name.ends_with("quad") {
                            out.push(' ');
                        }
                    }
                    other => match symbol(other) {
                        Some(sym) => out.push_str(sym),
                        None => out.push_str(other),
                    },
                }
            }
            '^' | '_' => {
                let (arg, end) = match group(&chars, i + 1) {
                    Some(g) => g,
                    None => match chars.get(i + 1) {
                        Some(&ch) => (ch.to_string(), i + 2),
                        None => {
                            out.push(c);
                            i += 1;
                            continue;
                        }
                    },
                };
                let arg = latex_to_unicode(&arg);
                let mapped: Option<String> = arg
                    .chars()
                    .map(|ch| {
                        if c == '^' {
                            superscript(ch)
                        } else {
                            subscript(ch)
                        }
                    })
                    .collect();
                match mapped {
                    Some(m) => out.push_str(&m),
                    None => {
                        out.push(c);
                        out.push_str(&arg);
                    }
                }
                i = end;
            }
            '{' | '}' => i += 1,
            '~' => {
                out.push(' ');
                i += 1;
            }
            _ => {
                out.push(c);
                i += 1;
            }
        }
    }
    out
}

/// `{…}` starting at `i` (after optional spaces): (contents, index past `}`).
fn group(chars: &[char], mut i: usize) -> Option<(String, usize)> {
    while chars.get(i) == Some(&' ') {
        i += 1;
    }
    if chars.get(i) != Some(&'{') {
        return None;
    }
    let mut depth = 0;
    for j in i..chars.len() {
        match chars[j] {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some((chars[i + 1..j].iter().collect(), j + 1));
                }
            }
            _ => {}
        }
    }
    None
}

fn symbol(name: &str) -> Option<&'static str> {
    Some(match name {
        "approx" => "≈",
        "sim" => "~",
        "simeq" => "≃",
        "equiv" => "≡",
        "ne" | "neq" => "≠",
        "le" | "leq" => "≤",
        "ge" | "geq" => "≥",
        "ll" => "≪",
        "gg" => "≫",
        "pm" => "±",
        "mp" => "∓",
        "times" => "×",
        "cdot" => "·",
        "div" => "÷",
        "ast" => "∗",
        "infty" => "∞",
        "propto" => "∝",
        "partial" => "∂",
        "nabla" => "∇",
        "sum" => "∑",
        "prod" => "∏",
        "int" => "∫",
        "in" => "∈",
        "notin" => "∉",
        "subset" => "⊂",
        "subseteq" => "⊆",
        "cup" => "∪",
        "cap" => "∩",
        "emptyset" | "varnothing" => "∅",
        "forall" => "∀",
        "exists" => "∃",
        "neg" | "lnot" => "¬",
        "land" | "wedge" => "∧",
        "lor" | "vee" => "∨",
        "to" | "rightarrow" => "→",
        "leftarrow" | "gets" => "←",
        "leftrightarrow" => "↔",
        "Rightarrow" | "implies" => "⇒",
        "Leftarrow" => "⇐",
        "Leftrightarrow" | "iff" => "⇔",
        "longrightarrow" => "⟶",
        "mapsto" => "↦",
        "uparrow" => "↑",
        "downarrow" => "↓",
        "ldots" | "dots" | "cdots" => "…",
        "circ" | "degree" => "°",
        "checkmark" => "✓",
        "star" => "⋆",
        "prime" => "′",
        "alpha" => "α",
        "beta" => "β",
        "gamma" => "γ",
        "delta" => "δ",
        "epsilon" | "varepsilon" => "ε",
        "zeta" => "ζ",
        "eta" => "η",
        "theta" => "θ",
        "kappa" => "κ",
        "lambda" => "λ",
        "mu" => "μ",
        "nu" => "ν",
        "xi" => "ξ",
        "pi" => "π",
        "rho" => "ρ",
        "sigma" => "σ",
        "tau" => "τ",
        "phi" | "varphi" => "φ",
        "chi" => "χ",
        "psi" => "ψ",
        "omega" => "ω",
        "Gamma" => "Γ",
        "Delta" => "Δ",
        "Theta" => "Θ",
        "Lambda" => "Λ",
        "Pi" => "Π",
        "Sigma" => "Σ",
        "Phi" => "Φ",
        "Psi" => "Ψ",
        "Omega" => "Ω",
        _ => return None,
    })
}

fn superscript(c: char) -> Option<char> {
    Some(match c {
        '0' => '⁰',
        '1' => '¹',
        '2' => '²',
        '3' => '³',
        '4' => '⁴',
        '5' => '⁵',
        '6' => '⁶',
        '7' => '⁷',
        '8' => '⁸',
        '9' => '⁹',
        '+' => '⁺',
        '-' | '−' => '⁻',
        '=' => '⁼',
        '(' => '⁽',
        ')' => '⁾',
        'n' => 'ⁿ',
        'i' => 'ⁱ',
        '°' => '°',
        _ => return None,
    })
}

fn subscript(c: char) -> Option<char> {
    Some(match c {
        '0' => '₀',
        '1' => '₁',
        '2' => '₂',
        '3' => '₃',
        '4' => '₄',
        '5' => '₅',
        '6' => '₆',
        '7' => '₇',
        '8' => '₈',
        '9' => '₉',
        '+' => '₊',
        '-' | '−' => '₋',
        '=' => '₌',
        '(' => '₍',
        ')' => '₎',
        _ => return None,
    })
}

/// `[label](url)` starting at `i` → `(index of ']', index of ')')`.
fn find_link(chars: &[char], i: usize) -> Option<(usize, usize)> {
    let close_br = find_char(chars, i + 1, ']')?;
    if chars.get(close_br + 1) != Some(&'(') {
        return None;
    }
    let close_paren = find_char(chars, close_br + 2, ')')?;
    Some((close_br, close_paren))
}

/// Style-preserving greedy word-wrap. `indent` left-pads continuation lines.
fn wrap_styled(
    content: Vec<(char, Style)>,
    width: usize,
    indent: usize,
    base: Style,
) -> Vec<Line<'static>> {
    if content.is_empty() {
        return vec![Line::default()];
    }
    let width = width.max(1);
    let n = content.len();
    let mut out = Vec::new();
    let mut start = 0;
    let mut first = true;
    while start < n {
        let avail = if first {
            width
        } else {
            width.saturating_sub(indent)
        }
        .max(1);
        let end = (start + avail).min(n);
        let brk = if end < n {
            content[start..end]
                .iter()
                .rposition(|(c, _)| *c == ' ')
                .map(|p| start + p + 1)
                .unwrap_or(end)
        } else {
            end
        };
        let mut seg_end = brk;
        while seg_end > start && content[seg_end - 1].0 == ' ' {
            seg_end -= 1;
        }
        let lead = if first { 0 } else { indent };
        out.push(assemble(&content[start..seg_end], lead, base));
        start = brk;
        while start < n && content[start].0 == ' ' {
            start += 1;
        }
        first = false;
    }
    out
}

/// Coalesce a `(char, Style)` slice into spans of like style, with `lead`
/// leading spaces in `base` style.
fn assemble(seg: &[(char, Style)], lead: usize, base: Style) -> Line<'static> {
    let mut spans = Vec::new();
    if lead > 0 {
        spans.push(Span::styled(" ".repeat(lead), base));
    }
    let mut i = 0;
    while i < seg.len() {
        let style = seg[i].1;
        let mut text = String::new();
        while i < seg.len() && seg[i].1 == style {
            text.push(seg[i].0);
            i += 1;
        }
        spans.push(Span::styled(text, style));
    }
    if spans.is_empty() {
        Line::default()
    } else {
        Line::from(spans)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// (text, fg, modifiers) per span, flattened across all lines.
    fn spans(lines: &[Line]) -> Vec<(String, Option<Color>, Modifier)> {
        lines
            .iter()
            .flat_map(|l| {
                l.spans
                    .iter()
                    .map(|s| (s.content.to_string(), s.style.fg, s.style.add_modifier))
            })
            .collect()
    }

    fn text_of(lines: &[Line]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    #[test]
    fn renders_table_aligned() {
        let md = "\
| File | Type |
|---|---|
| a.rs | Rust |
| readme.md | Docs |";
        let lines = text_of(&render(md, 80, Style::new()));
        // Boxed grid: top, header, rule, row, rule, row, bottom.
        assert_eq!(lines.len(), 7, "{lines:?}");
        assert!(lines[0].starts_with('┌') && lines[0].contains('┬'));
        assert!(lines[2].contains('┼'), "header rule: {:?}", lines[2]);
        assert!(lines[6].starts_with('└') && lines[6].ends_with('┘'));
        // Column dividers line up across every content row.
        let bars = |s: &str| -> Vec<usize> {
            s.char_indices()
                .filter(|(_, c)| *c == '│')
                .map(|(i, _)| i)
                .collect()
        };
        assert_eq!(bars(&lines[1]), bars(&lines[3]), "header vs row 1");
        assert_eq!(bars(&lines[1]), bars(&lines[5]), "header vs row 2");
        // Cells keep their text.
        assert!(lines[1].contains("File"));
        assert!(lines[3].contains("a.rs"));
        assert!(lines[5].contains("readme.md"));
    }

    #[test]
    fn non_table_pipe_line_falls_back() {
        // No `|---|` separator ⇒ treated as plain text, not a table.
        let lines = text_of(&render("| not a real table", 80, Style::new()));
        assert_eq!(lines, vec!["| not a real table".to_string()]);
    }

    #[test]
    fn table_fits_narrow_width() {
        let md = "\
| Filename | Description |
|---|---|
| some-really-long-filename.md | a fairly long description here |";
        let lines = render(md, 20, Style::new());
        for l in &lines {
            let w: usize = l.spans.iter().map(|s| s.content.chars().count()).sum();
            assert!(w <= 20, "line exceeds width: {w}");
        }
    }

    #[test]
    fn bold_is_coral_and_bold() {
        let s = spans(&render("**hi**", 80, Style::new()));
        assert_eq!(s, vec![("hi".into(), Some(BOLD), Modifier::BOLD)]);
    }

    #[test]
    fn underscores_inside_words_are_literal() {
        for text in [
            "a 4-bit (Q4_K_M) model",
            "use snake_case_names here",
            "x__y__z",
        ] {
            let lines = render(text, 80, Style::new());
            assert_eq!(text_of(&lines), vec![text.to_string()], "{text}");
            assert!(spans(&lines).iter().all(|(_, _, m)| m.is_empty()), "{text}");
        }
        // At word edges it is still emphasis; `*` works inside words.
        assert_eq!(
            text_of(&render("an _odd_ one", 80, Style::new())),
            vec!["an odd one"]
        );
        assert_eq!(
            text_of(&render("__bold__ x", 80, Style::new())),
            vec!["bold x"]
        );
        assert_eq!(
            text_of(&render("un*frigging*believable", 80, Style::new())),
            vec!["unfriggingbelievable"]
        );
    }

    #[test]
    fn latex_math_reads_as_unicode() {
        let t = |s: &str| text_of(&render(s, 120, Style::new())).join("\n");
        assert_eq!(
            t(r"Q4_K_M 8B: $\approx 5\text{ GB}$ RAM"),
            "Q4_K_M 8B: ≈ 5 GB RAM"
        );
        assert_eq!(t(r"2-bit $\rightarrow$ 4-bit"), "2-bit → 4-bit");
        assert_eq!(t(r"quality $\approx 99.9\%$"), "quality ≈ 99.9%");
        assert_eq!(t(r"$100\%$ of it"), "100% of it");
        assert_eq!(t(r"$$E = mc^2 \times \frac{1}{2}$$"), "E = mc² × 1/2");
        assert_eq!(t(r"$\sqrt{x^2 + 1} \le \alpha_1$"), "√(x² + 1) ≤ α₁");
        // Money is not math: no backslash, or a space after the opening $.
        assert_eq!(t("costs $5 and $10"), "costs $5 and $10");
        assert_eq!(t(r"$ \approx$ stays"), r"$ \approx$ stays");
        // Half-streamed math waits for its closing $.
        assert_eq!(t(r"about $\approx 5"), r"about $\approx 5");
    }

    #[test]
    fn math_in_a_table_cell_is_converted() {
        let t = text_of(&render(
            "| Quant | Quality |\n|---|---|\n| Q2 | $\\approx 60\\%$ |",
            80,
            Style::new(),
        ));
        assert!(t.iter().any(|l| l.contains("≈ 60%")), "{t:?}");
        assert!(t.iter().all(|l| !l.contains('$')), "{t:?}");
    }

    #[test]
    fn italic_falls_back_to_colour_on_screen_terminals() {
        assert!(!italic_ok_for(Some("screen-256color")));
        assert!(!italic_ok_for(Some("screen")));
        assert!(italic_ok_for(Some("tmux-256color")));
        assert!(italic_ok_for(Some("xterm-256color")));
        assert!(italic_ok_for(None));
    }

    #[test]
    fn italic_is_italic_modifier() {
        let s = spans(&render("*hi*", 80, Style::new()));
        let expected = if italic_supported() {
            ("hi".into(), None, Modifier::ITALIC)
        } else {
            ("hi".into(), Some(EMPHASIS), Modifier::empty())
        };
        assert_eq!(s, vec![expected]);
    }

    #[test]
    fn code_is_blue_not_bold() {
        let s = spans(&render("`x`", 80, Style::new()));
        assert_eq!(s, vec![("x".into(), Some(CODE), Modifier::empty())]);
    }

    #[test]
    fn link_is_underlined_cyan_with_url_dropped() {
        let s = spans(&render("[docs](https://example.com)", 80, Style::new()));
        assert_eq!(s, vec![("docs".into(), Some(LINK), Modifier::UNDERLINED)]);
        assert!(
            !text_of(&render("[docs](https://example.com)", 80, Style::new()))
                .join("")
                .contains("example")
        );
    }

    #[test]
    fn header_is_bold() {
        let s = spans(&render("# Title", 80, Style::new()));
        assert_eq!(s, vec![("Title".into(), None, Modifier::BOLD)]);
    }

    #[test]
    fn fenced_block_is_numbered_and_highlighted_not_inline_parsed() {
        let lines = render(
            "```rust\nlet x = 1; // **x**\nfn f() {}\n```",
            40,
            Style::new(),
        );
        let t = text_of(&lines);
        assert_eq!(t.len(), 2);
        assert!(t[0].starts_with(" 1 │ let x = 1; // **x**"), "{:?}", t[0]);
        assert!(t[1].starts_with(" 2 │ fn f() {}"), "{:?}", t[1]);
        // Painted to the full width on Monokai's background.
        for line in &lines {
            assert_eq!(line.width(), 40);
            assert!(
                line.spans
                    .iter()
                    .all(|s| s.style.bg == Some(highlight::BACKGROUND))
            );
        }
        // Highlighted: more than one colour in the code.
        let colours: std::collections::HashSet<_> = lines
            .iter()
            .flat_map(|l| &l.spans)
            .skip(1)
            .filter_map(|s| s.style.fg)
            .collect();
        assert!(colours.len() > 2, "{colours:?}");
    }

    #[test]
    fn long_code_lines_wrap_under_the_gutter() {
        let code = format!("```\n{}\n```", "x".repeat(60));
        let t = text_of(&render(&code, 30, Style::new()));
        assert_eq!(t.len(), 3);
        assert!(t[0].starts_with(" 1 │ xxxx"));
        assert!(t[1].starts_with("   │ xxxx"));
        assert_eq!(t.iter().map(|l| l.matches('x').count()).sum::<usize>(), 60);
    }

    #[test]
    fn a_block_still_streaming_shows_what_has_arrived() {
        let t = text_of(&render("Here:\n```py\nprint(1)\npri", 40, Style::new()));
        assert_eq!(t[0], "Here:");
        assert!(t[1].starts_with(" 1 │ print(1)"));
        assert!(t[2].starts_with(" 2 │ pri"));
        // Right after a newline: no empty numbered line yet.
        assert_eq!(
            text_of(&render("```py\nprint(1)\n", 40, Style::new())).len(),
            1
        );
        // Text after the block is markdown again.
        let t = text_of(&render("```\na\n```\n**b**", 40, Style::new()));
        assert_eq!(t.last().unwrap(), "b");
    }

    #[test]
    fn indentation_gets_guides() {
        let code =
            "```py\ndef f(x):\n    if x:\n        return 1\n\n        pass\n    return 2\n```";
        let t = text_of(&render(code, 40, Style::new()));
        let body: Vec<&str> = t.iter().map(|l| l[" 1 │ ".len()..].trim_end()).collect();
        assert_eq!(
            body,
            [
                "def f(x):",
                "│   if x:",
                "│   │   return 1",
                "│   │",
                "│   │   pass",
                "│   return 2",
            ]
        );
        // Two-space code: a guide every two columns; one stray space is no level.
        let t = text_of(&render("```\na\n  b\n    c\n * d\n```", 40, Style::new()));
        let body: Vec<&str> = t.iter().map(|l| l[" 1 │ ".len()..].trim_end()).collect();
        assert_eq!(body, ["a", "│ b", "│ │ c", " * d"]);
        // Guides are drawn in the guide colour.
        let lines = render("```\nx\n    y\n```", 40, Style::new());
        let g = lines[1].spans.iter().find(|s| s.content == "│").unwrap();
        assert_eq!(g.style.fg, Some(highlight::guide()));
    }

    #[test]
    fn narrow_screens_drop_the_numbers() {
        let t = text_of(&render("```\nabc\n```", 12, Style::new()));
        assert!(t[0].starts_with("abc"), "{:?}", t[0]);
    }

    #[test]
    fn wrap_preserves_bold_across_break() {
        let lines = render("**alpha beta gamma**", 8, Style::new());
        assert!(lines.len() > 1, "expected a wrap");
        for line in &lines {
            for span in &line.spans {
                if !span.content.trim().is_empty() {
                    assert!(
                        span.style.add_modifier.contains(Modifier::BOLD),
                        "lost bold on {:?}",
                        span.content
                    );
                }
            }
        }
    }

    #[test]
    fn stray_single_star_is_literal() {
        let t = text_of(&render("a * b", 80, Style::new()));
        assert_eq!(t, vec!["a * b".to_string()]);
    }

    #[test]
    fn adjacent_bold_runs() {
        let lines = render("**a****b**", 80, Style::new());
        let s = spans(&lines);
        // Both letters are bold; no literal asterisks survive.
        assert!(text_of(&lines).join("").chars().all(|c| c != '*'));
        assert!(
            s.iter()
                .all(|(_, fg, m)| *fg == Some(BOLD) && m.contains(Modifier::BOLD))
        );
        assert_eq!(text_of(&lines).join(""), "ab");
    }

    #[test]
    fn empty_input_is_empty_vec() {
        assert!(render("", 80, Style::new()).is_empty());
    }

    #[test]
    fn list_item_gets_bullet_and_inline() {
        let t = text_of(&render("- do **it**", 80, Style::new()));
        assert_eq!(t, vec!["• do it".to_string()]);
    }

    #[test]
    fn escaped_marker_is_literal() {
        let t = text_of(&render("a \\*b\\* c", 80, Style::new()));
        assert_eq!(t, vec!["a *b* c".to_string()]);
    }
}
