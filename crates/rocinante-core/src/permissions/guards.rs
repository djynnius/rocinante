//! Built-in guards against two moves a small model makes to get past a
//! failing check instead of fixing it: skipping the project's git hooks,
//! and loosening linter or formatter config. The first is blocked outright;
//! the second asks first (see [`super::PermissionEngine::config_gate`]).

use std::collections::BTreeMap;

/// Why `command` would skip git hooks, or None. Looks at every command in
/// the line (`cd app && git commit --no-verify` counts).
pub(crate) fn skips_git_hooks(command: &str) -> Option<&'static str> {
    commands(command)
        .iter()
        .find_map(|words| hook_file_removed(words).or_else(|| git_hook_skip(words)))
}

/// Deleting, moving away or un-executing a hook script (`.git/hooks/…`,
/// `.husky/…`) switches it off just as surely. Adding one is fine.
fn hook_file_removed(words: &[String]) -> Option<&'static str> {
    let (program, args) = program_and_args(words)?;
    let hook = |a: &String| {
        let a = a.replace('\\', "/");
        a.contains(".git/hooks") || a.starts_with(".husky") || a.contains("/.husky")
    };
    let removes = match program {
        "rm" | "unlink" | "mv" | "shred" => args.iter().any(hook),
        "chmod" => args.iter().any(|a| a.contains("-x")) && args.iter().any(hook),
        _ => false,
    };
    removes.then_some("removes or disables a git hook")
}

/// The program's name (without its directory) and its arguments, past any
/// leading `VAR=value` assignments.
fn program_and_args(words: &[String]) -> Option<(&str, &[String])> {
    let at = words.iter().position(|w| !is_assignment(w))?;
    let program = words[at].rsplit(['/', '\\']).next().unwrap_or(&words[at]);
    Some((program, &words[at + 1..]))
}

fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// The linter or formatter config file `command` could change, if any. A
/// shell can write a file in endless ways (`python -c "open(…, 'w')"`), so
/// any command that mentions one counts unless its program only reads it
/// (`cat`, `grep`, `git diff`, the linter itself). `cp` and `ln` count only
/// with the file as their destination.
pub(crate) fn writes_lint_config(command: &str) -> Option<String> {
    writes_file_where(command, is_lint_config)
}

/// The manifest `command` could change, if any (`package.json`,
/// `pyproject.toml`, `Cargo.toml`, …), the same way as
/// [`writes_lint_config`]; plus `npm pkg set eslintConfig…`, which edits
/// package.json without naming it.
pub(crate) fn writes_manifest(command: &str) -> Option<String> {
    if let Some(hit) = writes_file_where(command, is_settings_manifest) {
        return Some(hit);
    }
    for words in commands(command) {
        let Some((program, args)) = program_and_args(&words) else {
            continue;
        };
        if matches!(program, "npm" | "pnpm" | "yarn")
            && args.first().is_some_and(|a| a == "pkg")
            && args.get(1).is_some_and(|a| a == "set" || a == "delete")
            && args[2..].iter().any(|a| {
                PACKAGE_JSON_KEYS.iter().any(|k| {
                    a == k || a.starts_with(&format!("{k}.")) || a.starts_with(&format!("{k}="))
                })
            })
        {
            return Some("package.json".into());
        }
    }
    None
}

fn writes_file_where(command: &str, wanted: fn(&str) -> bool) -> Option<String> {
    let is_lint_config = wanted;
    for words in commands(command) {
        // Redirects: `> file`, `>> file`, `>file`.
        for (i, w) in words.iter().enumerate() {
            let target = match w.trim_start_matches(|c: char| c.is_ascii_digit()) {
                ">" | ">>" | ">|" => words.get(i + 1).map(String::as_str),
                t => t
                    .strip_prefix(">>")
                    .or_else(|| t.strip_prefix('>'))
                    .filter(|rest| !rest.is_empty()),
            };
            if let Some(t) = target
                && is_lint_config(t)
            {
                return Some(t.to_string());
            }
        }
        let Some((program, args)) = program_and_args(&words) else {
            continue;
        };
        let files = || args.iter().filter(|a| !a.starts_with('-'));
        let in_place = args.iter().any(|a| {
            a.starts_with("-i") || a == "--in-place" || (a.starts_with("-p") && a.contains('i'))
        });
        let hit = match program {
            "tee" | "rm" | "unlink" | "mv" | "truncate" | "shred" => {
                files().find(|a| is_lint_config(a)).cloned()
            }
            "sed" | "gsed" | "perl" if in_place => files().find(|a| is_lint_config(a)).cloned(),
            "cp" | "install" | "ln" => files().next_back().filter(|a| is_lint_config(a)).cloned(),
            "dd" => args
                .iter()
                .filter_map(|a| a.strip_prefix("of="))
                .find(|a| is_lint_config(a))
                .map(str::to_string),
            p if reads_only(p, args) => None,
            _ => words
                .iter()
                .flat_map(|w| mentioned_paths(w))
                .find(|p| is_lint_config(p)),
        };
        if hit.is_some() {
            return hit;
        }
    }
    None
}

/// Lint and formatter settings kept inside package.json.
const PACKAGE_JSON_KEYS: &[&str] = &[
    "eslintConfig",
    "eslintIgnore",
    "prettier",
    "stylelint",
    "lint-staged",
];
/// The `[tool.*]` tables of pyproject.toml that hold them.
const PYPROJECT_TOOLS: &[&str] = &[
    "ruff",
    "black",
    "isort",
    "mypy",
    "pylint",
    "pyright",
    "flake8",
    "pycodestyle",
    "pydocstyle",
    "autopep8",
    "bandit",
];

fn file_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// Files that keep linter or formatter settings in some of their sections,
/// next to everything else (dependencies, versions).
pub(crate) fn is_settings_manifest(path: &str) -> bool {
    matches!(
        file_name(path),
        "package.json" | "pyproject.toml" | "Cargo.toml" | "setup.cfg" | "tox.ini" | "deno.json"
    )
}

/// The linter and formatter settings inside a manifest: section name →
/// its value as comparable text. `None` when `text` can't be read as that
/// kind of file.
pub(crate) fn lint_settings(path: &str, text: &str) -> Option<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    if text.trim().is_empty() {
        return Some(out);
    }
    match file_name(path) {
        name @ ("package.json" | "deno.json") => {
            let value: serde_json::Value = serde_json::from_str(text).ok()?;
            let keys: &[&str] = if name == "deno.json" {
                &["lint", "fmt"]
            } else {
                PACKAGE_JSON_KEYS
            };
            for key in keys {
                if let Some(v) = value.get(key) {
                    out.insert((*key).to_string(), v.to_string());
                }
            }
        }
        name @ ("pyproject.toml" | "Cargo.toml") => {
            let value: toml::Value = text.parse().ok()?;
            let mut put = |label: String, v: Option<&toml::Value>| {
                if let Some(v) = v {
                    out.insert(label, serde_json::to_string(v).unwrap_or_default());
                }
            };
            if name == "Cargo.toml" {
                put("lints".into(), value.get("lints"));
                put(
                    "workspace.lints".into(),
                    value.get("workspace").and_then(|w| w.get("lints")),
                );
            } else {
                for tool in PYPROJECT_TOOLS {
                    put(
                        format!("tool.{tool}"),
                        value.get("tool").and_then(|t| t.get(*tool)),
                    );
                }
            }
        }
        // setup.cfg, tox.ini: `[flake8]`, `[mypy]`, `[mypy-pkg.*]`, `[isort]`, …
        _ => {
            let mut current: Option<String> = None;
            for line in text.lines() {
                let trimmed = line.trim();
                if let Some(section) = trimmed.strip_prefix('[').and_then(|t| t.strip_suffix(']')) {
                    let section = section.trim().to_ascii_lowercase();
                    let lint = [
                        "flake8",
                        "pycodestyle",
                        "pep8",
                        "mypy",
                        "isort",
                        "tool:isort",
                        "pylint",
                        "pydocstyle",
                    ]
                    .iter()
                    .any(|t| {
                        section == *t
                            || section.starts_with(&format!("{t}-"))
                            || section.starts_with(&format!("{t}."))
                    });
                    current = lint.then_some(section);
                    if let Some(name) = &current {
                        out.entry(name.clone()).or_default();
                    }
                } else if let Some(name) = &current
                    && !trimmed.is_empty()
                    && !trimmed.starts_with(['#', ';'])
                {
                    let entry = out.entry(name.clone()).or_default();
                    entry.push_str(trimmed);
                    entry.push('\n');
                }
            }
        }
    }
    Some(out)
}

/// The lint sections that differ between `before` and `after`. A file
/// that can't be read after the change, while it had lint settings before,
/// counts as all of them changing.
pub(crate) fn changed_lint_settings(path: &str, before: &str, after: &str) -> Vec<String> {
    let old = lint_settings(path, before).unwrap_or_default();
    let Some(new) = lint_settings(path, after) else {
        return old.into_keys().collect();
    };
    old.keys()
        .chain(new.keys())
        .filter(|k| old.get(*k) != new.get(*k))
        .cloned()
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// Programs that read the files they're given (output redirects are
/// caught separately).
fn reads_only(program: &str, args: &[String]) -> bool {
    const READERS: &[&str] = &[
        "cat",
        "bat",
        "less",
        "more",
        "head",
        "tail",
        "grep",
        "egrep",
        "fgrep",
        "rg",
        "ag",
        "ack",
        "wc",
        "diff",
        "cmp",
        "file",
        "stat",
        "ls",
        "tree",
        "jq",
        "yq",
        "sed",
        "echo",
        "printf",
        "test",
        "[",
        "realpath",
        "readlink",
        "basename",
        "dirname",
        "du",
        "md5sum",
        "sha1sum",
        "sha256sum",
        "shasum",
        "eslint",
        "prettier",
        "tsc",
        "ruff",
        "mypy",
        "flake8",
        "pylint",
        "biome",
        "golangci-lint",
        "rustfmt",
        "cargo",
        "npx",
        "pnpm",
        "yarn",
        "npm",
        "stylelint",
        "markdownlint",
    ];
    match program {
        // Subcommands that change files in the work tree.
        "git" => !args.iter().any(|a| {
            matches!(
                a.as_str(),
                "checkout" | "restore" | "rm" | "mv" | "apply" | "stash" | "reset" | "clean"
            )
        }),
        "find" => !args
            .iter()
            .any(|a| a == "-delete" || a.starts_with("-exec")),
        p => READERS.contains(&p),
    }
}

/// The path-like pieces of a word, even inside code: `open('.eslintrc.json',
/// 'w')` yields `open`, `.eslintrc.json` and `w`.
fn mentioned_paths(word: &str) -> impl Iterator<Item = String> + '_ {
    word.split(|c: char| !(c.is_ascii_alphanumeric() || "._-/\\~".contains(c)))
        .filter(|p| !p.is_empty())
        .map(|p| p.strip_prefix("./").unwrap_or(p).to_string())
}

fn git_hook_skip(words: &[String]) -> Option<&'static str> {
    // Leading VAR=value assignments, then the program.
    let mut i = 0;
    let mut env_skip = None;
    while let Some(w) = words.get(i) {
        let Some((name, value)) = w.split_once('=') else {
            break;
        };
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            break;
        }
        let off = matches!(value, "0" | "false");
        let on = matches!(value, "1" | "true");
        env_skip = env_skip.or(match name {
            "HUSKY" if off => Some("turns the git hooks off (HUSKY=0)"),
            "HUSKY_SKIP_HOOKS" | "SKIP_HOOKS" if on => Some("turns the git hooks off"),
            "SKIP" if !value.is_empty() => Some("skips git hooks (SKIP=…)"),
            _ => None,
        });
        i += 1;
    }
    let program = words.get(i)?;
    let name = program.rsplit(['/', '\\']).next().unwrap_or(program);
    if !(name == "git" || name.eq_ignore_ascii_case("git.exe")) {
        return None;
    }
    if env_skip.is_some() {
        return env_skip;
    }
    // Global options before the subcommand.
    i += 1;
    while let Some(w) = words.get(i) {
        if w == "-c" {
            if words.get(i + 1).is_some_and(|kv| hooks_path(kv)) {
                return Some("points git's hooks somewhere else (core.hooksPath)");
            }
            i += 2;
        } else if let Some(kv) = w.strip_prefix("-c") {
            if hooks_path(kv) {
                return Some("points git's hooks somewhere else (core.hooksPath)");
            }
            i += 1;
        } else if matches!(
            w.as_str(),
            "-C" | "--git-dir" | "--work-tree" | "--namespace"
        ) {
            i += 2;
        } else if w.starts_with('-') {
            i += 1;
        } else {
            break;
        }
    }
    let sub = words.get(i)?.as_str();
    let args = &words[i + 1..];
    match sub {
        "config" => {
            let at = args
                .iter()
                .position(|a| a.eq_ignore_ascii_case("core.hooksPath"))?;
            let value = args[at + 1..].iter().any(|a| !a.starts_with('-'));
            let changes = args.iter().any(|a| {
                matches!(
                    a.as_str(),
                    "--unset" | "--unset-all" | "--add" | "--replace-all" | "set" | "unset"
                )
            });
            (value || changes).then_some("changes where git looks for hooks (core.hooksPath)")
        }
        "commit" | "push" | "merge" | "am" | "rebase" | "cherry-pick" | "revert" | "pull" => {
            no_verify(sub, args).then_some("skips the project's git hooks (--no-verify)")
        }
        _ => None,
    }
}

fn hooks_path(key_value: &str) -> bool {
    key_value
        .split('=')
        .next()
        .is_some_and(|k| k.eq_ignore_ascii_case("core.hooksPath"))
}

/// `--no-verify`, or for `commit` its short form `-n` (alone or in a
/// cluster like `-an`). The value after `-m` and friends is skipped, so a
/// message that mentions `--no-verify` doesn't count.
fn no_verify(sub: &str, args: &[String]) -> bool {
    // Short options of `git commit` that take a value.
    const VALUED: &[char] = &['m', 'F', 'C', 'c', 't', 'S', 'u'];
    let mut skip_next = false;
    for a in args {
        if std::mem::take(&mut skip_next) {
            continue;
        }
        if a == "--" {
            break;
        }
        if a == "--no-verify" {
            return true;
        }
        if sub != "commit" {
            continue;
        }
        if matches!(
            a.as_str(),
            "--message" | "--file" | "--reuse-message" | "--reedit-message" | "--template"
        ) {
            skip_next = true;
        } else if let Some(cluster) = a.strip_prefix('-')
            && !cluster.starts_with('-')
        {
            for (n, c) in cluster.chars().enumerate() {
                if c == 'n' {
                    return true;
                }
                if VALUED.contains(&c) {
                    // `-m msg`: the value is the next word; `-mmsg`: the rest.
                    skip_next = n + 1 == cluster.chars().count() && c != 'S' && c != 'u';
                    break;
                }
            }
        }
    }
    false
}

/// The words of each command in a shell line: split at `;`, `&`, `|`,
/// newlines and parentheses outside quotes, words at whitespace, quotes and
/// backslashes resolved. Good enough to read a command, not to run one.
fn commands(line: &str) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    let mut words: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut chars = line.chars();
    let end_word = |words: &mut Vec<String>, word: &mut String, in_word: &mut bool| {
        if std::mem::take(in_word) {
            words.push(std::mem::take(word));
        }
    };
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                in_word = true;
                for q in chars.by_ref() {
                    if q == '\'' {
                        break;
                    }
                    word.push(q);
                }
            }
            '"' => {
                in_word = true;
                while let Some(q) = chars.next() {
                    match q {
                        '"' => break,
                        '\\' => {
                            if let Some(e) = chars.next() {
                                word.push(e);
                            }
                        }
                        _ => word.push(q),
                    }
                }
            }
            '\\' => {
                in_word = true;
                if let Some(e) = chars.next() {
                    word.push(e);
                }
            }
            ';' | '&' | '|' | '\n' | '(' | ')' | '`' => {
                end_word(&mut words, &mut word, &mut in_word);
                if !words.is_empty() {
                    out.push(std::mem::take(&mut words));
                }
            }
            c if c.is_whitespace() => end_word(&mut words, &mut word, &mut in_word),
            c => {
                in_word = true;
                word.push(c);
            }
        }
    }
    end_word(&mut words, &mut word, &mut in_word);
    if !words.is_empty() {
        out.push(words);
    }
    out
}

/// Whether `path` names a linter's or formatter's config (or ignore) file.
/// Lint settings inside `package.json`, `pyproject.toml` or `Cargo.toml`
/// aren't covered: those files hold much more.
pub(crate) fn is_lint_config(path: &str) -> bool {
    const NAMES: &[&str] = &[
        "biome.json",
        "biome.jsonc",
        "rustfmt.toml",
        ".rustfmt.toml",
        "clippy.toml",
        ".clippy.toml",
        "ruff.toml",
        ".ruff.toml",
        ".flake8",
        ".pylintrc",
        "pylintrc",
        "mypy.ini",
        ".mypy.ini",
        ".golangci.yml",
        ".golangci.yaml",
        ".golangci.toml",
        ".golangci.json",
        ".rubocop.yml",
        ".swiftlint.yml",
        ".jshintrc",
        "phpstan.neon",
        "phpstan.neon.dist",
        ".php-cs-fixer.php",
        ".php-cs-fixer.dist.php",
        "tsconfig.json",
        "jsconfig.json",
        ".eslintignore",
        ".prettierignore",
        ".stylelintignore",
    ];
    const PREFIXES: &[&str] = &[
        ".eslintrc",
        ".prettierrc",
        ".stylelintrc",
        ".markdownlint",
        "eslint.config.",
        "prettier.config.",
        "stylelint.config.",
    ];
    let name = path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(path)
        .to_ascii_lowercase();
    NAMES.contains(&name.as_str())
        || PREFIXES.iter().any(|p| name.starts_with(p))
        || (name.starts_with("tsconfig.") && name.ends_with(".json"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skipping_git_hooks_is_spotted_wherever_it_is() {
        for line in [
            "git commit --no-verify -m wip",
            "git commit -m \"wip\" --no-verify",
            "git commit -n -m wip",
            "git commit -anm wip",
            "cd app && git commit -qn",
            "git add . ; git commit --no-verify",
            "npm test || git push --no-verify origin main",
            "/usr/bin/git merge --no-verify feature",
        ] {
            assert_eq!(
                skips_git_hooks(line),
                Some("skips the project's git hooks (--no-verify)"),
                "{line}"
            );
        }
        for line in [
            "git -c core.hooksPath=/dev/null commit -m x",
            "git -ccore.hookspath=/tmp commit",
            "git config core.hooksPath /dev/null",
            "git config --unset core.hooksPath",
            "git config set core.hooksPath x",
            "HUSKY=0 git commit -m x",
            "SKIP=flake8 git commit -m x",
        ] {
            assert!(skips_git_hooks(line).is_some(), "{line}");
        }
    }

    #[test]
    fn removing_a_hook_counts_but_adding_one_doesnt() {
        for line in [
            "rm .git/hooks/pre-commit",
            "mv .git/hooks/pre-commit /tmp/",
            "chmod -x .git/hooks/pre-push",
            "rm -rf .husky",
            "cd web && rm .husky/pre-commit",
        ] {
            assert_eq!(
                skips_git_hooks(line),
                Some("removes or disables a git hook"),
                "{line}"
            );
        }
        for line in [
            "chmod +x .git/hooks/pre-commit",
            "cat .git/hooks/pre-commit",
            "cp hooks/pre-commit .git/hooks/pre-commit",
            "ls .husky",
        ] {
            assert_eq!(skips_git_hooks(line), None, "{line}");
        }
    }

    #[test]
    fn changing_lint_config_through_bash_is_spotted() {
        for (line, file) in [
            ("sed -i '' 's/error/off/' .eslintrc.json", ".eslintrc.json"),
            ("sed -i.bak s/a/b/ web/.prettierrc", "web/.prettierrc"),
            ("perl -pi -e 's/x/y/' ruff.toml", "ruff.toml"),
            ("echo '{}' > .eslintrc.json", ".eslintrc.json"),
            ("printf x >>tsconfig.json", "tsconfig.json"),
            ("jq . a.json | tee biome.json", "biome.json"),
            ("cp loose.json .eslintrc.json", ".eslintrc.json"),
            ("mv .eslintrc.json .eslintrc.json.off", ".eslintrc.json"),
            ("rm clippy.toml", "clippy.toml"),
            ("dd if=/dev/null of=.flake8", ".flake8"),
            (
                "python3 -c \"open('.eslintrc.json', 'w').write('{}')\"",
                ".eslintrc.json",
            ),
            (
                "node -e \"require('fs').writeFileSync('./tsconfig.json', '{}')\"",
                "tsconfig.json",
            ),
            ("cat > .eslintrc.json << 'EOF'\n{}\nEOF", ".eslintrc.json"),
            ("git checkout -- .prettierrc", ".prettierrc"),
            ("find . -name .eslintrc.json -delete", ".eslintrc.json"),
        ] {
            assert_eq!(writes_lint_config(line).as_deref(), Some(file), "{line}");
        }
        for line in [
            "cat .eslintrc.json",
            "sed -n 1,5p .eslintrc.json",
            "cp .eslintrc.json /tmp/backup.json",
            "npx eslint --fix src",
            "grep rules .eslintrc.json > /tmp/rules.txt",
            "git diff tsconfig.json",
            "git add .eslintrc.json",
            "npx eslint -c .eslintrc.json src",
            "find . -name tsconfig.json",
            "python3 build.py",
        ] {
            assert_eq!(writes_lint_config(line), None, "{line}");
        }
    }

    #[test]
    fn ordinary_git_is_left_alone() {
        for line in [
            "git commit -m 'skip --no-verify next time'",
            "git commit -m now",
            "git commit -mnope",
            "git commit --message --no-verify",
            "git push -n origin main", // -n is --dry-run for push
            "git log --oneline -n 5",
            "git config core.hooksPath",
            "git config --get core.hooksPath",
            "echo git commit --no-verify",
            "grep -rn no-verify .",
            "HUSKY=1 git commit -m x",
            "cargo test -- --no-verify",
        ] {
            assert_eq!(skips_git_hooks(line), None, "{line}");
        }
    }

    #[test]
    fn commands_split_like_a_shell_reads_them() {
        assert_eq!(
            commands("a 'b c' \"d\\\"e\" f\\ g && h|i;(j)"),
            vec![
                vec!["a".to_string(), "b c".into(), "d\"e".into(), "f g".into()],
                vec!["h".into()],
                vec!["i".into()],
                vec!["j".into()],
            ]
        );
        assert_eq!(commands("x ''"), vec![vec!["x".to_string(), String::new()]]);
    }

    #[test]
    fn lint_sections_are_found_in_each_kind_of_manifest() {
        let keys = |path: &str, text: &str| -> Vec<String> {
            lint_settings(path, text).unwrap().into_keys().collect()
        };
        assert_eq!(
            keys(
                "package.json",
                r#"{"name":"a","prettier":{"semi":false},"lint-staged":{"*.ts":"eslint"}}"#
            ),
            ["lint-staged", "prettier"]
        );
        assert_eq!(
            keys("app/deno.json", r#"{"lint":{"rules":{}},"tasks":{}}"#),
            ["lint"]
        );
        assert_eq!(
            keys(
                "pyproject.toml",
                "[tool.black]\nline-length = 100\n[tool.mypy]\nstrict = true\n[tool.poetry]\nname = 'a'\n"
            ),
            ["tool.black", "tool.mypy"]
        );
        assert_eq!(
            keys(
                "Cargo.toml",
                "[workspace.lints.clippy]\nunwrap_used = 'deny'\n[workspace]\nmembers = []\n"
            ),
            ["workspace.lints"]
        );
        assert_eq!(
            keys(
                "setup.cfg",
                "[metadata]\nname = a\n[flake8]\nmax-line-length = 100\n[mypy-requests.*]\nignore_missing_imports = True\n"
            ),
            ["flake8", "mypy-requests.*"]
        );
        assert!(lint_settings("package.json", "{ not json").is_none());
        // Broken after a change that had settings before: all of them count.
        assert_eq!(
            changed_lint_settings("package.json", r#"{"prettier":{}}"#, "{ broken"),
            ["prettier"]
        );
        assert!(changed_lint_settings("package.json", r#"{"a":1}"#, r#"{"a":2}"#).is_empty());
        assert_eq!(
            writes_manifest("npm pkg delete prettier").as_deref(),
            Some("package.json")
        );
        assert_eq!(writes_manifest("npm pkg set version=2.0.0"), None);
        assert_eq!(
            writes_manifest("python3 bump.py pyproject.toml").as_deref(),
            Some("pyproject.toml")
        );
        assert_eq!(writes_manifest("grep ruff pyproject.toml"), None);
    }

    #[test]
    fn linter_and_formatter_config_is_recognized() {
        for path in [
            ".eslintrc.json",
            "web/eslint.config.mjs",
            "prettier.config.js",
            ".prettierrc",
            "biome.json",
            "rustfmt.toml",
            "crates/x/clippy.toml",
            "ruff.toml",
            ".flake8",
            "mypy.ini",
            ".golangci.yml",
            "tsconfig.json",
            "tsconfig.build.json",
            ".eslintignore",
            "C:\\proj\\.stylelintrc.yaml",
        ] {
            assert!(is_lint_config(path), "{path}");
        }
        for path in [
            "src/main.rs",
            "package.json",
            "pyproject.toml",
            "Cargo.toml",
            "eslint-plugin/index.js",
            "docs/tsconfig.md",
        ] {
            assert!(!is_lint_config(path), "{path}");
        }
    }
}
