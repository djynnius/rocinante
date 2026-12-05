//! Syntax highlighting for code blocks in the transcript, in Monokai.
//!
//! The transcript is laid out again on every frame, so highlighting is
//! cached: a block already seen costs a lookup, and a block still being
//! streamed picks up from the parser state at its last complete line
//! instead of starting over for every token.

use std::sync::{Arc, LazyLock, Mutex};

use ratatui::style::{Color, Modifier, Style};
use syntect::highlighting::{FontStyle, HighlightIterator, HighlightState, Highlighter, Theme};
use syntect::parsing::{ParseState, ScopeStack, SyntaxReference, SyntaxSet};

/// Monokai's background, painted behind every code line.
pub const BACKGROUND: Color = Color::Rgb(0x27, 0x28, 0x22);
/// Monokai's plain text.
pub const FOREGROUND: Color = Color::Rgb(0xF8, 0xF8, 0xF2);
/// Line numbers and their rule: Monokai's comment grey.
pub const GUTTER: Color = Color::Rgb(0x75, 0x71, 0x5E);

/// Indent guides: the theme's own guide colour, else a grey just above
/// the background.
pub fn guide() -> Color {
    THEME
        .settings
        .guide
        .map(|c| Color::Rgb(c.r, c.g, c.b))
        .unwrap_or(Color::Rgb(0x48, 0x49, 0x3E))
}

/// One source line as styled runs.
pub type Runs = Vec<(String, Style)>;

static SYNTAXES: LazyLock<SyntaxSet> = LazyLock::new(two_face::syntax::extra_newlines);
static THEME: LazyLock<Theme> = LazyLock::new(|| {
    two_face::theme::extra()
        .get(two_face::theme::EmbeddedThemeName::MonokaiExtended)
        .clone()
});

/// The syntax for a fence's language tag ("rust", "rs", "py", "ts"…);
/// plain text when the tag is missing or unknown.
fn syntax(lang: &str) -> &'static SyntaxReference {
    let lang = lang.trim();
    let alias = match lang.to_ascii_lowercase().as_str() {
        "shell" | "console" | "zsh" | "sh" => "bash",
        "ts" | "typescript" => "ts",
        "js" | "javascript" | "jsx" => "js",
        "py" | "python3" => "py",
        "yml" => "yaml",
        _ => "",
    };
    let token = if alias.is_empty() { lang } else { alias };
    (!token.is_empty())
        .then(|| SYNTAXES.find_syntax_by_token(token))
        .flatten()
        .unwrap_or_else(|| SYNTAXES.find_syntax_plain_text())
}

/// A highlighted prefix of a block: its complete lines and the parser
/// state after them.
struct Entry {
    lang: String,
    /// The complete lines, each ending in '\n'.
    text: String,
    lines: Arc<Vec<Runs>>,
    parse: ParseState,
    state: HighlightState,
    used: u64,
}

struct Cache {
    entries: Vec<Entry>,
    clock: u64,
}

/// Entries kept: every block in the transcript (all of it is laid out each
/// frame), plus prefixes of the one being streamed, which are the least
/// recently used and so go first.
const KEEP: usize = 256;

static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(|| {
    Mutex::new(Cache {
        entries: Vec::new(),
        clock: 0,
    })
});

/// `code` in `lang`, one entry of runs per line. A last line without a
/// newline (a block still streaming in) is included.
pub fn highlight(lang: &str, code: &str) -> Vec<Runs> {
    let code = code.replace('\t', "    ");
    let (complete, partial) = match code.rfind('\n') {
        Some(i) => code.split_at(i + 1),
        None => ("", code.as_str()),
    };
    let highlighter = Highlighter::new(&THEME);
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache.clock += 1;
    let now = cache.clock;
    let best = cache
        .entries
        .iter()
        .enumerate()
        .filter(|(_, e)| e.lang == lang && complete.starts_with(e.text.as_str()))
        .max_by_key(|(_, e)| e.text.len())
        .map(|(i, _)| i);
    let at = match best {
        Some(i) if cache.entries[i].text.len() == complete.len() => i,
        _ => {
            let (mut lines, mut parse, mut state, from) = match best {
                Some(i) => {
                    let e = &cache.entries[i];
                    (
                        e.lines.as_ref().clone(),
                        e.parse.clone(),
                        e.state.clone(),
                        e.text.len(),
                    )
                }
                None => (
                    Vec::new(),
                    ParseState::new(syntax(lang)),
                    HighlightState::new(&highlighter, ScopeStack::new()),
                    0,
                ),
            };
            for line in complete[from..].split_inclusive('\n') {
                lines.push(runs(line, &mut parse, &mut state, &highlighter));
            }
            if cache.entries.len() >= KEEP
                && let Some(oldest) = cache
                    .entries
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, e)| e.used)
                    .map(|(i, _)| i)
            {
                cache.entries.swap_remove(oldest);
            }
            cache.entries.push(Entry {
                lang: lang.to_string(),
                text: complete.to_string(),
                lines: Arc::new(lines),
                parse,
                state,
                used: now,
            });
            cache.entries.len() - 1
        }
    };
    let entry = &mut cache.entries[at];
    entry.used = now;
    let mut out = entry.lines.as_ref().clone();
    if !partial.is_empty() {
        let (mut parse, mut state) = (entry.parse.clone(), entry.state.clone());
        out.push(runs(
            &format!("{partial}\n"),
            &mut parse,
            &mut state,
            &highlighter,
        ));
    }
    out
}

/// One line (ending in '\n') as runs, without the newline. A line the
/// grammar can't parse comes out plain rather than failing the block.
fn runs(
    line: &str,
    parse: &mut ParseState,
    state: &mut HighlightState,
    highlighter: &Highlighter,
) -> Runs {
    let plain = || {
        vec![(
            line.trim_end_matches('\n').to_string(),
            Style::new().fg(FOREGROUND),
        )]
    };
    let Ok(ops) = parse.parse_line(line, &SYNTAXES) else {
        return plain();
    };
    let mut out: Runs = Vec::new();
    for (style, text) in HighlightIterator::new(state, &ops, line, highlighter) {
        let text = text.trim_end_matches('\n');
        if text.is_empty() {
            continue;
        }
        let fg = style.foreground;
        let mut s = Style::new().fg(Color::Rgb(fg.r, fg.g, fg.b));
        if style.font_style.contains(FontStyle::BOLD) {
            s = s.add_modifier(Modifier::BOLD);
        }
        // No italic: Monokai sets it on parameters, string prefixes and
        // flags, and terminals without italics (tmux on `screen-256color`)
        // draw it as reverse video, a block of colour behind the word.
        if style.font_style.contains(FontStyle::UNDERLINE) {
            s = s.add_modifier(Modifier::UNDERLINED);
        }
        match out.last_mut() {
            Some((t, prev)) if *prev == s => t.push_str(text),
            _ => out.push((text.to_string(), s)),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn color_of(lines: &[Runs], word: &str) -> Option<Color> {
        lines
            .iter()
            .flatten()
            .find(|(t, _)| t.contains(word))
            .and_then(|(_, s)| s.fg)
    }

    #[test]
    fn keywords_and_names_differ() {
        let lines = highlight("rust", "fn main() {\n    let x = \"hi\";\n}\n");
        assert_eq!(lines.len(), 3);
        let text: Vec<String> = lines
            .iter()
            .map(|l| l.iter().map(|(t, _)| t.as_str()).collect())
            .collect();
        assert_eq!(text, ["fn main() {", "    let x = \"hi\";", "}"]);
        assert_ne!(color_of(&lines, "fn"), color_of(&lines, "\"hi\""));
    }

    #[test]
    fn aliases_and_unknown_tags() {
        for lang in [
            "rs", "py", "ts", "toml", "sh", "json", "yaml", "go", "r", "html", "sql", "md", "rb",
            "pl", "php", "lua", "js", "bash",
        ] {
            assert_ne!(syntax(lang).name, "Plain Text", "{lang}");
        }
        assert_eq!(syntax("").name, "Plain Text");
        assert_eq!(syntax("no-such-language").name, "Plain Text");
        let lines = highlight("no-such-language", "just text");
        assert_eq!(
            lines,
            vec![vec![("just text".to_string(), Style::new().fg(FOREGROUND))]]
        );
    }

    #[test]
    fn streaming_matches_a_finished_block() {
        let code = "def f(x):\n    \"\"\"doc\n    more\"\"\"\n    return x + 1\n";
        let whole = highlight("python", code);
        // Token by token, as a reply streams in: each step agrees with the
        // finished block on the lines it has.
        for end in 1..code.len() {
            if !code.is_char_boundary(end) {
                continue;
            }
            let part = highlight("python", &code[..end]);
            let full_lines = code[..end].matches('\n').count();
            assert_eq!(part[..full_lines], whole[..full_lines], "at {end}");
        }
        assert_eq!(highlight("python", code), whole);
    }

    #[test]
    fn nothing_is_italic() {
        // Parameters, an r-string prefix and shell flags: italic in Monokai.
        for (lang, code) in [
            (
                "py",
                "def page(fname, title):\n    return re.findall(r'<t>', s)\n",
            ),
            ("bash", "curl -s -o /dev/null -w '%{http_code}' x\n"),
            // Property names and custom properties.
            ("css", ".menu{display:block;background:var(--paper-2)}\n"),
            ("html", "<a class=\"btn\" href=\"x\">GitHub</a>\n"),
        ] {
            for (text, style) in highlight(lang, code).iter().flatten() {
                assert!(
                    !style.add_modifier.contains(Modifier::ITALIC),
                    "{text:?} in {lang}"
                );
            }
        }
    }

    #[test]
    fn tabs_become_spaces() {
        let lines = highlight("go", "func f() {\n\treturn\n}\n");
        let second: String = lines[1].iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(second, "    return");
    }
}
