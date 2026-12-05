//! The languages inside a multi-line shell command, so the transcript can
//! colour a `bash` call's script as what it is: `Rscript -e "…"` as R,
//! `cat > page.html <<'EOF' … EOF` as HTML, `python3 - <<'PY'` as Python,
//! and the rest as shell.

/// Interpreters that take a script inline, and the language tag of what
/// they run.
fn interpreter(word: &str) -> Option<&'static str> {
    let name = word.rsplit('/').next().unwrap_or(word);
    let name = name.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.');
    Some(match name {
        "python" | "py" => "py",
        "node" | "deno" | "bun" => "js",
        "ruby" => "rb",
        "perl" => "pl",
        "php" => "php",
        "Rscript" | "R" => "r",
        "psql" | "sqlite" | "mysql" | "duckdb" => "sql",
        "lua" => "lua",
        "bash" | "sh" | "zsh" => "bash",
        _ => return None,
    })
}

/// The command's lines after the first (`first` is shown as the call's
/// heading), as runs of (language tag, code) in order. Each code ends with
/// a newline.
pub fn segments(first: &str, rest: &str) -> Vec<(String, String)> {
    let lines: Vec<&str> = rest.lines().collect();
    let mut out: Vec<(String, String)> = Vec::new();
    let push = |out: &mut Vec<(String, String)>, lang: &str, lines: &[&str]| {
        if lines.is_empty() {
            return;
        }
        let code = lines.iter().map(|l| format!("{l}\n")).collect::<String>();
        match out.last_mut() {
            Some((l, c)) if l == lang => c.push_str(&code),
            _ => out.push((lang.to_string(), code)),
        }
    };
    let (lang, end) = if let Some((lang, terminator)) = heredoc(first) {
        let end = lines
            .iter()
            .position(|l| l.trim() == terminator)
            .unwrap_or(lines.len());
        (lang, end)
    } else if let Some((lang, quote)) = inline_script(first) {
        // The script runs to the line that closes the quote: a lone quote
        // (`"`, `" | head`) ends before it, `print(x)"` ends on it.
        let end = lines
            .iter()
            .position(|l| l.trim_start().starts_with(quote))
            .or_else(|| {
                lines
                    .iter()
                    .position(|l| l.trim_end().ends_with(quote))
                    .map(|i| i + 1)
            })
            .unwrap_or(lines.len());
        (lang, end)
    } else {
        ("bash".to_string(), 0)
    };
    push(&mut out, &lang, &lines[..end]);
    push(&mut out, "bash", &lines[end..]);
    out
}

/// `… <<'EOF'` at the end of the first line: the body's language (from the
/// interpreter reading it, else the file it is written to) and the
/// terminator.
fn heredoc(first: &str) -> Option<(String, String)> {
    let at = first.rfind("<<")?;
    if first[..at].ends_with('<') {
        return None; // `<<<` is a here-string
    }
    let tag = first[at + 2..].trim_start_matches('-').trim_start();
    let terminator: String = tag
        .trim_start_matches(['\'', '"'])
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect();
    if terminator.is_empty() {
        return None;
    }
    let before = &first[..at];
    let words: Vec<&str> = before
        .split(|c: char| c.is_whitespace() || c == ';' || c == '&' || c == '|')
        .filter(|w| !w.is_empty())
        .collect();
    let lang = words
        .iter()
        .find_map(|w| interpreter(w))
        .map(str::to_string)
        .or_else(|| target_file(&words).and_then(extension))
        .unwrap_or_default();
    Some((lang, terminator))
}

/// The file a heredoc is written to: after `>`/`>>` or `tee`.
fn target_file<'a>(words: &[&'a str]) -> Option<&'a str> {
    words.iter().enumerate().find_map(|(i, w)| {
        if let Some(path) = w.strip_prefix(">>").or_else(|| w.strip_prefix('>'))
            && !path.is_empty()
        {
            return Some(path);
        }
        if *w == ">" || *w == ">>" {
            return words.get(i + 1).copied();
        }
        if *w == "tee" {
            return words[i + 1..].iter().find(|a| !a.starts_with('-')).copied();
        }
        None
    })
}

fn extension(path: &str) -> Option<String> {
    let path = path.trim_matches(['\'', '"']);
    let name = path.rsplit('/').next()?;
    let (_, ext) = name.rsplit_once('.')?;
    (!ext.is_empty()).then(|| ext.to_string())
}

/// `Rscript -e "`, `python3 -c '`… with the quote left open at the end of
/// the first line: the language and the quote.
fn inline_script(first: &str) -> Option<(String, char)> {
    let trimmed = first.trim_end();
    let quote = trimmed.chars().last().filter(|c| *c == '"' || *c == '\'')?;
    let words: Vec<&str> = trimmed[..trimmed.len() - 1].split_whitespace().collect();
    let flag = words.last()?;
    if !matches!(*flag, "-e" | "-c" | "--eval" | "-E") {
        return None;
    }
    let lang = interpreter(words.get(words.len().checked_sub(2)?)?)?;
    Some((lang.to_string(), quote))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn langs(first: &str, rest: &str) -> Vec<(String, usize)> {
        segments(first, rest)
            .into_iter()
            .map(|(l, c)| (l, c.lines().count()))
            .collect()
    }

    #[test]
    fn inline_scripts_take_the_interpreters_language() {
        assert_eq!(
            langs("bash: Rscript -e \"", "library(dplyr)\nx <- 1\n\""),
            [("r".to_string(), 2), ("bash".to_string(), 1)]
        );
        assert_eq!(
            langs("bash: cd data && python3 -c '", "import sys\nprint(1)'"),
            [("py".to_string(), 2)]
        );
        assert_eq!(
            langs("bash: /usr/bin/node -e \"", "console.log(1)\n\" | head"),
            [("js".to_string(), 1), ("bash".to_string(), 1)]
        );
    }

    #[test]
    fn heredocs_take_the_files_or_readers_language() {
        assert_eq!(
            langs(
                "bash: cat > site/index.html <<'EOF'",
                "<html>\n</html>\nEOF\nls site"
            ),
            [("html".to_string(), 2), ("bash".to_string(), 2)]
        );
        assert_eq!(
            langs("bash: cd x && python3 - <<'PY'", "print(1)\nPY"),
            [("py".to_string(), 1), ("bash".to_string(), 1)]
        );
        assert_eq!(
            langs("bash: tee -a notes.md <<EOF", "# Title\nEOF"),
            [("md".to_string(), 1), ("bash".to_string(), 1)]
        );
        // Unknown target: plain text, still separate from the shell after.
        assert_eq!(
            langs("bash: cat <<-END", "hello\nEND"),
            [(String::new(), 1), ("bash".to_string(), 1)]
        );
    }

    #[test]
    fn anything_else_is_shell() {
        assert_eq!(
            langs("bash: set -e", "cargo build\ncargo test"),
            [("bash".to_string(), 2)]
        );
        assert_eq!(
            langs("bash: grep x <<< \"$y\" &&", "echo done"),
            [("bash".to_string(), 1)]
        );
        // A quote at the end that is not an interpreter's script.
        assert_eq!(langs("bash: echo \"", "hi\""), [("bash".to_string(), 1)]);
    }
}
