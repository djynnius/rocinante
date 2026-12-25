//! The end-of-turn project check. After a turn that edited files, Rocinante
//! runs the project's check itself (`cargo check`, `go vet`, `tsc`, a Python
//! syntax check, or the user's `[checks] command`) and hands any errors back
//! to the model to fix. Small models forget to build, or say the build
//! passed when it never ran; this does not depend on them. A check that
//! could not run is reported as not run, never as a pass.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;

use crate::config::{ChecksConfig, Config};

/// What an agent needs to run its checks: the `[checks]` settings and
/// whether the project is trusted.
#[derive(Debug, Clone)]
pub struct Checks {
    pub(crate) config: ChecksConfig,
    pub(crate) trusted: bool,
}

impl Checks {
    /// `None` when `[checks] enabled = false`.
    pub fn from_config(config: &Config) -> Option<Self> {
        config.checks.enabled.then(|| Self {
            config: config.checks.clone(),
            trusted: config.project_trusted,
        })
    }

    pub(crate) fn timeout(&self) -> Duration {
        Duration::from_secs(self.config.timeout_secs.max(1))
    }
}

/// One check to run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Check {
    /// What the user and the model see: `cargo check (in crates/core)`.
    pub label: String,
    /// The command line permission rules are matched against, as if the
    /// agent had typed it into `bash`.
    pub command_line: String,
    pub how: How,
    pub dir: PathBuf,
    /// A build runs the project's own code (build scripts, a project-local
    /// `tsc`); the Python syntax check only reads files.
    pub runs_project_code: bool,
    /// Leave warnings out of what the model is sent (cargo prints them
    /// alongside the errors).
    pub errors_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum How {
    /// A program and its arguments, started directly: no shell, no quoting.
    Program { program: PathBuf, args: Vec<String> },
    /// The user's own command line, through the shell `bash` uses.
    Shell(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Outcome {
    Passed,
    /// The errors, trimmed to fit.
    Failed(String),
    /// Why it never ran to the end.
    NotRun(String),
}

/// Lines and bytes of failing output the model is sent per check.
const MAX_LINES: usize = 60;
const MAX_BYTES: usize = 6000;
/// How far up from an edited file to look for its project's manifest.
const MAX_LEVELS: usize = 12;

/// Reads each file given and prints every syntax error as `file:line:col:`.
/// Nothing is executed or written (`py_compile` would write `__pycache__`).
const PYTHON_SYNTAX: &str = r#"import ast, sys
bad = 0
for f in sys.argv[1:]:
    try:
        ast.parse(open(f, 'rb').read(), f)
    except SyntaxError as e:
        bad = 1
        print(f'{f}:{e.lineno}:{e.offset}: {type(e).__name__}: {e.msg}')
sys.exit(bad)
"#;

/// The checks a turn's edits call for. With a `command` configured, that
/// one runs for any edit; otherwise each edited file picks its language's
/// check, once per project directory.
pub(crate) fn plan(edited: &BTreeSet<PathBuf>, cwd: &Path, command: Option<&str>) -> Vec<Check> {
    plan_with(edited, cwd, command, &|name| which(name))
}

fn plan_with(
    edited: &BTreeSet<PathBuf>,
    cwd: &Path,
    command: Option<&str>,
    find: &dyn Fn(&str) -> Option<PathBuf>,
) -> Vec<Check> {
    if edited.is_empty() {
        return Vec::new();
    }
    if let Some(cmd) = command.map(str::trim).filter(|c| !c.is_empty()) {
        return vec![Check {
            label: cmd.to_string(),
            command_line: cmd.to_string(),
            how: How::Shell(cmd.to_string()),
            dir: cwd.to_path_buf(),
            runs_project_code: true,
            errors_only: false,
        }];
    }
    let mut checks: Vec<Check> = Vec::new();
    let mut python: Vec<String> = Vec::new();
    for file in edited {
        let ext = file
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let check = match ext.as_str() {
            "rs" => nearest(file, "Cargo.toml").and_then(|dir| {
                program(
                    find("cargo")?,
                    "cargo",
                    &[
                        "check",
                        "--quiet",
                        "--all-targets",
                        "--message-format",
                        "short",
                    ],
                    "cargo check",
                    &dir,
                    cwd,
                    true,
                )
            }),
            "go" => nearest(file, "go.mod").and_then(|dir| {
                program(
                    find("go")?,
                    "go",
                    &["vet", "./..."],
                    "go vet",
                    &dir,
                    cwd,
                    false,
                )
            }),
            "ts" | "tsx" | "mts" | "cts" => nearest(file, "tsconfig.json").and_then(|dir| {
                // Only the project's own compiler: `npx tsc` could download one.
                let tsc = local_tsc(&dir)?;
                program(
                    tsc,
                    "tsc",
                    &["--noEmit", "--pretty", "false"],
                    "tsc --noEmit",
                    &dir,
                    cwd,
                    false,
                )
            }),
            "py" | "pyi" => {
                if file.is_file() {
                    python.push(shown(file, cwd));
                }
                None
            }
            _ => None,
        };
        if let Some(check) = check
            && !checks
                .iter()
                .any(|c| c.label == check.label && c.dir == check.dir)
        {
            checks.push(check);
        }
    }
    if !python.is_empty()
        && let Some(py) = python_program(find)
    {
        let name = py
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("python3")
            .to_string();
        let mut args = vec!["-c".to_string(), PYTHON_SYNTAX.to_string()];
        args.extend(python.iter().cloned());
        checks.push(Check {
            label: "Python syntax check".into(),
            command_line: format!("{name} -c <syntax check> {}", python.join(" ")),
            how: How::Program { program: py, args },
            dir: cwd.to_path_buf(),
            runs_project_code: false,
            errors_only: false,
        });
    }
    checks
}

/// A build-tool check run in `dir`, labelled with the directory when it
/// isn't the working directory.
#[allow(clippy::too_many_arguments)]
fn program(
    program: PathBuf,
    name: &str,
    args: &[&str],
    label: &str,
    dir: &Path,
    cwd: &Path,
    errors_only: bool,
) -> Option<Check> {
    let label = if dir == cwd {
        label.to_string()
    } else {
        format!("{label} (in {})", shown(dir, cwd))
    };
    Some(Check {
        label,
        command_line: format!("{name} {}", args.join(" ")),
        how: How::Program {
            program,
            args: args.iter().map(|a| (*a).to_string()).collect(),
        },
        dir: dir.to_path_buf(),
        runs_project_code: true,
        errors_only,
    })
}

/// The closest directory at or above `file` holding `marker`, stopping at
/// the repository root.
fn nearest(file: &Path, marker: &str) -> Option<PathBuf> {
    let mut dir = file.parent();
    for _ in 0..MAX_LEVELS {
        let d = dir?;
        if d.join(marker).is_file() {
            return Some(d.to_path_buf());
        }
        if d.join(".git").exists() {
            return None;
        }
        dir = d.parent();
    }
    None
}

/// The project's own `tsc`, in `node_modules/.bin` at or above `dir`.
fn local_tsc(dir: &Path) -> Option<PathBuf> {
    let names: &[&str] = if cfg!(windows) {
        &["tsc.cmd", "tsc.exe"]
    } else {
        &["tsc"]
    };
    let mut d = Some(dir);
    for _ in 0..MAX_LEVELS {
        let here = d?;
        for name in names {
            let tsc = here.join("node_modules").join(".bin").join(name);
            if tsc.is_file() {
                return Some(tsc);
            }
        }
        if here.join(".git").exists() {
            return None;
        }
        d = here.parent();
    }
    None
}

fn python_program(find: &dyn Fn(&str) -> Option<PathBuf>) -> Option<PathBuf> {
    let names: &[&str] = if cfg!(windows) {
        &["python", "py"]
    } else {
        &["python3", "python"]
    };
    names.iter().find_map(|n| find(n))
}

/// `path` relative to `cwd` when it's inside it.
fn shown(path: &Path, cwd: &Path) -> String {
    path.strip_prefix(cwd)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned()
}

/// A program on PATH. On Windows the Store's `python` stand-in (which only
/// offers to install Python) doesn't count.
fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let exts: &[&str] = if cfg!(windows) {
        &[".exe", ".cmd", ".bat"]
    } else {
        &[""]
    };
    std::env::split_paths(&path)
        .filter(|dir| !(cfg!(windows) && dir.to_string_lossy().contains("WindowsApps")))
        .flat_map(|dir| exts.iter().map(move |ext| dir.join(format!("{name}{ext}"))))
        .find(|p| p.is_file())
}

/// Run one check to the end, bounded by `timeout` and `cancel`.
pub(crate) async fn run(check: &Check, timeout: Duration, cancel: &CancellationToken) -> Outcome {
    let mut cmd = match &check.how {
        How::Program { program, args } => {
            let mut c = tokio::process::Command::new(program);
            c.args(args);
            c
        }
        How::Shell(line) => crate::tools::shell_command(line),
    };
    cmd.current_dir(&check.dir)
        .env("PATH", crate::toolbox::path_with_toolbox())
        .env("CARGO_TERM_COLOR", "never")
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return Outcome::NotRun(format!("it could not start ({e})")),
    };
    let stdout = read_all(child.stdout.take());
    let stderr = read_all(child.stderr.take());
    let status = tokio::select! {
        status = child.wait() => status,
        () = tokio::time::sleep(timeout) => {
            crate::tools::kill_tree(&mut child).await;
            return Outcome::NotRun(format!("it ran out of time after {}s", timeout.as_secs()));
        }
        () = cancel.cancelled() => {
            crate::tools::kill_tree(&mut child).await;
            return Outcome::NotRun("the turn was cancelled".into());
        }
    };
    let mut output = stdout.await.unwrap_or_default();
    output.push_str(&stderr.await.unwrap_or_default());
    match status {
        Ok(s) if s.success() => Outcome::Passed,
        // The shell's "command not found".
        Ok(s) if s.code() == Some(127) && matches!(check.how, How::Shell(_)) => {
            Outcome::NotRun("the command was not found".into())
        }
        Ok(s) => Outcome::Failed(errors(&output, check.errors_only, s.code())),
        Err(e) => Outcome::NotRun(format!("it could not be waited on ({e})")),
    }
}

/// Read a pipe to the end in the background.
fn read_all<R>(pipe: Option<R>) -> tokio::task::JoinHandle<String>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut bytes = Vec::new();
        if let Some(mut p) = pipe {
            let _ = p.read_to_end(&mut bytes).await;
        }
        String::from_utf8_lossy(&bytes).into_owned()
    })
}

/// What the model is sent: the failing output without warnings when asked,
/// trimmed to fit.
fn errors(output: &str, errors_only: bool, code: Option<i32>) -> String {
    let kept: Vec<&str> = output
        .lines()
        .filter(|l| {
            !errors_only || !(l.contains(": warning:") || l.trim_start().starts_with("warning:"))
        })
        .collect();
    let text = kept.join("\n");
    let text = text.trim();
    if text.is_empty() {
        return match code {
            Some(c) => format!("(no output; exit code {c})"),
            None => "(no output; stopped by a signal)".into(),
        };
    }
    crate::tools::truncate_output(text, MAX_LINES, MAX_BYTES)
}

/// The same failure looks the same after unrelated edits move its line
/// numbers, so they don't count.
pub(crate) fn fingerprint(failures: &[(Check, String)]) -> String {
    let mut out = String::new();
    for (check, errors) in failures {
        out.push_str(&check.label);
        out.push('\n');
        let mut digits = false;
        for c in errors.chars() {
            if c.is_ascii_digit() {
                if !digits {
                    out.push('#');
                }
                digits = true;
            } else {
                digits = false;
                out.push(c);
            }
        }
        out.push('\n');
    }
    out
}

/// The corrective message: what failed, then three plain steps.
pub(crate) fn fix_prompt(failures: &[(Check, String)]) -> String {
    let mut s =
        String::from("Rocinante ran the project check after your changes, and it failed.\n");
    for (check, errors) in failures {
        s.push_str(&format!(
            "\nCheck: {}\nErrors:\n{}\n",
            check.label,
            errors.trim_end()
        ));
    }
    s.push_str(
        "\nDo this now:\n\
         1. Fix the errors your changes caused.\n\
         2. If an error was there before your changes, leave it alone and say so in one line.\n\
         3. Then stop. Rocinante runs the check again.",
    );
    s
}

/// The labels of `checks`, joined for a notice.
pub(crate) fn labels(failures: &[(Check, String)]) -> String {
    failures
        .iter()
        .map(|(c, _)| c.label.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(paths: &[&Path]) -> BTreeSet<PathBuf> {
        paths.iter().map(|p| p.to_path_buf()).collect()
    }

    fn tools(name: &str) -> Option<PathBuf> {
        ["cargo", "go", "python3", "python"]
            .contains(&name)
            .then(|| PathBuf::from(format!("/usr/bin/{name}")))
    }

    /// A temp project: `.git` at the root so the search stops there.
    fn project(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        for (path, body) in files {
            let p = dir.path().join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        }
        dir
    }

    #[test]
    fn each_edited_language_picks_its_check_once_per_project() {
        let dir = project(&[
            ("Cargo.toml", ""),
            ("src/a.rs", ""),
            ("src/b.rs", ""),
            ("svc/go.mod", ""),
            ("svc/main.go", ""),
            ("web/tsconfig.json", "{}"),
            ("web/node_modules/.bin/tsc", ""),
            ("web/node_modules/.bin/tsc.cmd", ""), // what Windows looks for
            ("web/app.ts", ""),
            ("tool.py", "x = 1\n"),
            ("README.md", ""),
        ]);
        let root = dir.path();
        let edited = set(&[
            &root.join("src/a.rs"),
            &root.join("src/b.rs"),
            &root.join("svc/main.go"),
            &root.join("web/app.ts"),
            &root.join("tool.py"),
            &root.join("README.md"),
        ]);
        let checks = plan_with(&edited, root, None, &tools);
        let labels: Vec<&str> = checks.iter().map(|c| c.label.as_str()).collect();
        assert_eq!(
            labels,
            [
                "cargo check",
                "go vet (in svc)",
                "tsc --noEmit (in web)",
                "Python syntax check"
            ]
        );
        assert_eq!(
            checks[0].command_line,
            "cargo check --quiet --all-targets --message-format short"
        );
        assert!(checks[0].runs_project_code && checks[0].errors_only);
        assert_eq!(checks[1].dir, root.join("svc"));
        let python = &checks[3];
        assert!(
            !python.runs_project_code,
            "a syntax check runs no project code"
        );
        assert!(
            python.command_line.ends_with("tool.py"),
            "{}",
            python.command_line
        );
    }

    #[test]
    fn nothing_runs_without_edits_a_manifest_or_the_tool() {
        let dir = project(&[
            ("src/a.rs", ""),
            ("web/tsconfig.json", "{}"),
            ("web/a.ts", ""),
        ]);
        let root = dir.path();
        assert!(plan_with(&BTreeSet::new(), root, None, &tools).is_empty());
        // No Cargo.toml up to the repository root, and no project-local tsc.
        let edited = set(&[&root.join("src/a.rs"), &root.join("web/a.ts")]);
        assert!(plan_with(&edited, root, None, &tools).is_empty());
        // Cargo.toml there, but cargo isn't installed.
        std::fs::write(root.join("Cargo.toml"), "").unwrap();
        assert!(plan_with(&edited, root, None, &|_| None).is_empty());
        assert_eq!(plan_with(&edited, root, None, &tools).len(), 1);
    }

    #[test]
    fn a_configured_command_replaces_the_detected_checks() {
        let dir = project(&[("Cargo.toml", ""), ("notes.txt", "")]);
        let root = dir.path();
        let edited = set(&[&root.join("notes.txt")]);
        let checks = plan_with(&edited, root, Some(" make test "), &tools);
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].how, How::Shell("make test".into()));
        assert_eq!(checks[0].label, "make test");
        assert!(checks[0].runs_project_code);
        assert!(plan_with(&edited, root, Some("  "), &tools).is_empty());
    }

    #[test]
    fn the_model_gets_errors_without_warnings_and_a_plain_order() {
        let out = "src/a.rs:1:5: warning: unused import\n\
                   src/a.rs:3:9: error[E0425]: cannot find value `y` in this scope\n\
                   warning: `a` (lib) generated 1 warning\n\
                   error: could not compile `a` (lib) due to 1 previous error\n";
        let kept = errors(out, true, Some(101));
        assert!(!kept.contains("warning"), "{kept}");
        assert!(kept.contains("E0425") && kept.contains("could not compile"));
        assert_eq!(errors("", false, Some(2)), "(no output; exit code 2)");
        let check = Check {
            label: "cargo check".into(),
            command_line: String::new(),
            how: How::Shell(String::new()),
            dir: PathBuf::new(),
            runs_project_code: true,
            errors_only: true,
        };
        let failures = vec![(check, kept)];
        let prompt = fix_prompt(&failures);
        assert!(prompt.contains("Check: cargo check\nErrors:\nsrc/a.rs:3:9"));
        assert!(prompt.contains("1. Fix the errors your changes caused."));
        // Moved line numbers are the same failure.
        let moved = vec![(failures[0].0.clone(), failures[0].1.replace("3:9", "17:9"))];
        assert_eq!(fingerprint(&failures), fingerprint(&moved));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_check_passes_fails_or_never_runs() {
        let dir = tempfile::tempdir().unwrap();
        let shell = |line: &str| Check {
            label: line.into(),
            command_line: line.into(),
            how: How::Shell(line.into()),
            dir: dir.path().to_path_buf(),
            runs_project_code: true,
            errors_only: false,
        };
        let cancel = CancellationToken::new();
        let t = Duration::from_secs(10);
        assert_eq!(run(&shell("true"), t, &cancel).await, Outcome::Passed);
        assert_eq!(
            run(&shell("echo oops >&2; exit 3"), t, &cancel).await,
            Outcome::Failed("oops".into())
        );
        assert_eq!(
            run(&shell("no-such-checker-xyz"), t, &cancel).await,
            Outcome::NotRun("the command was not found".into())
        );
        let slow = run(&shell("sleep 5"), Duration::from_millis(200), &cancel).await;
        assert_eq!(slow, Outcome::NotRun("it ran out of time after 0s".into()));
        let missing = Check {
            how: How::Program {
                program: dir.path().join("missing"),
                args: Vec::new(),
            },
            ..shell("missing")
        };
        assert!(
            matches!(run(&missing, t, &cancel).await, Outcome::NotRun(r) if r.starts_with("it could not start"))
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_python_check_finds_syntax_errors_without_writing_files() {
        let Some(py) = which("python3") else {
            return; // no Python on this machine
        };
        let dir = project(&[("good.py", "x = 1\n"), ("bad.py", "def f(:\n    pass\n")]);
        let root = dir.path();
        let edited = set(&[&root.join("good.py"), &root.join("bad.py")]);
        let checks = plan_with(&edited, root, None, &|n| {
            (n == "python3").then(|| py.clone())
        });
        assert_eq!(checks.len(), 1);
        let outcome = run(
            &checks[0],
            Duration::from_secs(20),
            &CancellationToken::new(),
        )
        .await;
        let Outcome::Failed(text) = outcome else {
            panic!("expected a failure, got {outcome:?}");
        };
        assert!(text.starts_with("bad.py:1:"), "{text}");
        assert!(!text.contains("good.py"));
        assert!(!root.join("__pycache__").exists(), "nothing was written");
    }
}
