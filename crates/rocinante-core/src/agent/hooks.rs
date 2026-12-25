//! `[[hooks]]`: the user's own commands, run at three points of a turn.
//!
//! - `before_tool`: before a tool call runs (after the deny rules). A
//!   non-zero exit blocks the call, and what the command printed goes to
//!   the model as the reason. A hook that can't finish blocks it too.
//! - `after_edit`: after `edit` or `write` changed a file, e.g. a formatter.
//!   A failure goes back to the model with the tool result; a hook that
//!   changed the file tells the model to read it again.
//! - `turn_end`: when the user's turn ends (e.g. a desktop notification).
//!   Only failures are shown.
//!
//! Each runs through the shell in the project folder, with the details in
//! `ROCINANTE_*` variables and as JSON on stdin. They run in every mode,
//! turbo included: they're the user's, not the model's.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use globset::{GlobBuilder, GlobMatcher};
use serde::Serialize;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

use crate::agent::events::{AgentEvent, EventSender};
use crate::config::{Config, HookConfig, HookEvent};

/// What a model is sent of a hook's output, at most.
const MAX_LINES: usize = 40;
const MAX_BYTES: usize = 4000;

pub struct Hooks {
    hooks: Vec<Hook>,
}

struct Hook {
    on: HookEvent,
    command: String,
    matcher: Option<GlobMatcher>,
    timeout: Duration,
}

/// What a hook run came to.
#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    /// Exit 0, with what it printed.
    Passed(String),
    /// A non-zero exit, with what it printed.
    Failed(String),
    /// It didn't finish: why.
    NotRun(String),
}

/// What a hook is told, as JSON on stdin.
#[derive(Serialize, Default)]
struct Details<'a> {
    hook: &'static str,
    project: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    args: Option<&'a Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    turn: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reply: Option<&'a str>,
}

impl Hooks {
    /// The configured hooks, or `None` when there are none. One whose
    /// `match` isn't a valid glob is left out (see [`Hooks::notices`]).
    pub fn from_config(config: &Config) -> Option<Arc<Self>> {
        Self::from_list(&config.hooks)
    }

    pub(crate) fn from_list(list: &[HookConfig]) -> Option<Arc<Self>> {
        let hooks: Vec<Hook> = list
            .iter()
            .filter_map(|h| {
                let matcher = match &h.matches {
                    Some(pattern) => Some(glob(pattern).ok()?),
                    None => None,
                };
                Some(Hook {
                    on: h.on,
                    command: h.command.trim().to_string(),
                    matcher,
                    timeout: Duration::from_secs(h.timeout_secs.max(1)),
                })
            })
            .filter(|h| !h.command.is_empty())
            .collect();
        (!hooks.is_empty()).then(|| Arc::new(Self { hooks }))
    }

    /// Startup notices: hooks left out, and the hooks a trusted project's
    /// config adds (they run its commands, so they're named).
    pub fn notices(config: &Config) -> Vec<String> {
        notices_for(&config.hooks)
    }
}

fn notices_for(list: &[HookConfig]) -> Vec<String> {
    let mut out = Vec::new();
    for h in list {
        if let Some(pattern) = &h.matches
            && let Err(e) = glob(pattern)
        {
            out.push(format!(
                "hook `{}` not used: its match `{pattern}` isn't a valid glob ({e})",
                h.command
            ));
        }
    }
    let project: Vec<String> = list
        .iter()
        .filter(|h| h.from_project)
        .map(|h| format!("{}: `{}`", h.on.name(), h.command))
        .collect();
    if !project.is_empty() {
        out.push(format!(
            "this project's config adds {} hook{}: {}",
            project.len(),
            if project.len() == 1 { "" } else { "s" },
            project.join(", ")
        ));
    }
    out
}

impl Hooks {
    fn of(&self, on: HookEvent) -> impl Iterator<Item = &Hook> {
        self.hooks.iter().filter(move |h| h.on == on)
    }

    /// Run the `before_tool` hooks for this call. `Some(reason)` blocks it:
    /// the text the model gets instead of the tool's result.
    pub(crate) async fn before_tool(
        &self,
        tool: &str,
        args: &Value,
        cwd: &Path,
        cancel: &CancellationToken,
    ) -> Option<String> {
        let path = arg_path(args, cwd);
        for hook in self.of(HookEvent::BeforeTool) {
            if hook.matcher.as_ref().is_some_and(|m| !m.is_match(tool)) {
                continue;
            }
            let details = Details {
                hook: "before_tool",
                tool: Some(tool),
                args: Some(args),
                path: path.clone(),
                ..Details::default()
            };
            let said = match hook.run(&details, cwd, cancel).await {
                Outcome::Passed(_) => continue,
                Outcome::Failed(output) => output,
                Outcome::NotRun(why) => format!("(the hook didn't finish: {why})"),
            };
            return Some(format!(
                "The user's before_tool hook blocked this call, so it did NOT run.\n\
                 Hook: {}\n\
                 It said:\n{said}\n\n\
                 Do what the hook says. If it doesn't say what to do instead, tell the user \
                 the call was blocked and why.",
                hook.command
            ));
        }
        None
    }

    /// Run the `after_edit` hooks for a file `edit` or `write` just changed.
    /// Returns notes for the model: a hook that failed, or one that changed
    /// the file. Each run shows as a `hook` step.
    pub(crate) async fn after_edit(
        &self,
        tool: &str,
        args: &Value,
        cwd: &Path,
        cancel: &CancellationToken,
        events: &EventSender,
    ) -> Vec<String> {
        let mut notes = Vec::new();
        let Some(path) = arg_path(args, cwd) else {
            return notes;
        };
        let file = cwd.join(&path);
        for hook in self.of(HookEvent::AfterEdit) {
            if let Some(m) = &hook.matcher {
                let name = Path::new(&path)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                if !m.is_match(&path) && !m.is_match(&name) {
                    continue;
                }
            }
            let call_id = format!("hook-{}", uuid::Uuid::new_v4());
            events.send(AgentEvent::ToolCallStarted {
                call_id: call_id.clone(),
                name: "hook".into(),
                summary: format!("hook: {}", hook.line(Some(&path))),
            });
            let before = std::fs::read(&file).ok();
            let details = Details {
                hook: "after_edit",
                tool: Some(tool),
                args: Some(args),
                path: Some(path.clone()),
                ..Details::default()
            };
            let outcome = hook.run(&details, cwd, cancel).await;
            let changed = std::fs::read(&file).ok() != before;
            let (preview, is_error) = match &outcome {
                Outcome::Passed(_) if changed => (format!("changed {path}"), false),
                Outcome::Passed(_) => ("ok".to_string(), false),
                Outcome::Failed(output) => (output.chars().take(200).collect(), true),
                Outcome::NotRun(why) => (format!("not run: {why}"), true),
            };
            events.send(AgentEvent::ToolFinished {
                call_id,
                output_preview: preview,
                is_error,
            });
            if let Outcome::Failed(output) = &outcome {
                notes.push(format!(
                    "[Rocinante: the user's after_edit hook failed on {path}.\n\
                     Hook: {}\n\
                     It said:\n{output}\n\
                     Fix what it reports.]",
                    hook.line(Some(&path))
                ));
            }
            if changed {
                notes.push(format!(
                    "[Rocinante: the user's after_edit hook `{}` changed {path} after your \
                     edit. Read {path} again before you edit it.]",
                    hook.line(Some(&path))
                ));
            }
        }
        notes
    }

    /// Run the `turn_end` hooks. `status` is `done`, `cancelled` or
    /// `failed`. Failures become notices. Not cut short by the turn's own
    /// cancel: a cancelled turn still ends.
    pub(crate) async fn turn_end(
        &self,
        status: &str,
        reply: &str,
        cwd: &Path,
        events: &EventSender,
    ) {
        let cancel = CancellationToken::new();
        for hook in self.of(HookEvent::TurnEnd) {
            let details = Details {
                hook: "turn_end",
                turn: Some(status),
                reply: Some(reply),
                ..Details::default()
            };
            let why = match hook.run(&details, cwd, &cancel).await {
                Outcome::Passed(_) => continue,
                Outcome::Failed(output) => output.lines().next().unwrap_or_default().to_string(),
                Outcome::NotRun(why) => why,
            };
            events.send(AgentEvent::Notice {
                message: format!("turn_end hook `{}` failed: {why}", hook.command),
            });
        }
    }
}

impl Hook {
    /// The command line, `{path}` filled in.
    fn line(&self, path: Option<&str>) -> String {
        if !self.command.contains("{path}") {
            return self.command.clone();
        }
        self.command
            .replace("{path}", &crate::tools::shell_quote(path.unwrap_or("")))
    }

    async fn run(&self, details: &Details<'_>, cwd: &Path, cancel: &CancellationToken) -> Outcome {
        let mut details_json = serde_json::to_value(details).unwrap_or_default();
        details_json["project"] = Value::String(cwd.display().to_string());
        let mut cmd = crate::tools::shell_command(&self.line(details.path.as_deref()));
        cmd.current_dir(cwd)
            .env("PATH", crate::toolbox::path_with_toolbox())
            .env("ROCINANTE_HOOK", details.hook)
            .env("ROCINANTE_PROJECT", cwd)
            .env("NO_COLOR", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(tool) = details.tool {
            cmd.env("ROCINANTE_TOOL", tool);
        }
        if let Some(path) = &details.path {
            cmd.env("ROCINANTE_PATH", path);
        }
        if let Some(command) = details
            .args
            .and_then(|a| a.get("command"))
            .and_then(Value::as_str)
        {
            cmd.env("ROCINANTE_COMMAND", command);
        }
        if let Some(turn) = details.turn {
            cmd.env("ROCINANTE_TURN", turn);
        }
        #[cfg(unix)]
        cmd.process_group(0);
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => return Outcome::NotRun(format!("it could not start ({e})")),
        };
        // In the background: a hook that never reads stdin must not stall
        // a large write (the content of a `write` call).
        if let Some(mut stdin) = child.stdin.take() {
            let body = details_json.to_string();
            tokio::spawn(async move {
                let _ = stdin.write_all(body.as_bytes()).await;
            });
        }
        let stdout = read_all(child.stdout.take());
        let stderr = read_all(child.stderr.take());
        let status = tokio::select! {
            status = child.wait() => status,
            () = tokio::time::sleep(self.timeout) => {
                crate::tools::kill_tree(&mut child).await;
                return Outcome::NotRun(format!("it ran out of time after {}s", self.timeout.as_secs()));
            }
            () = cancel.cancelled() => {
                crate::tools::kill_tree(&mut child).await;
                return Outcome::NotRun("the turn was cancelled".into());
            }
        };
        let mut output = stderr.await.unwrap_or_default();
        let out = stdout.await.unwrap_or_default();
        if !out.trim().is_empty() {
            if !output.trim().is_empty() {
                output.push('\n');
            }
            output.push_str(&out);
        }
        let output = output.trim();
        match status {
            Ok(s) if s.success() => Outcome::Passed(output.to_string()),
            Ok(s) if s.code() == Some(127) => Outcome::NotRun("the command was not found".into()),
            Ok(s) => Outcome::Failed(if output.is_empty() {
                match s.code() {
                    Some(c) => format!("(no output; exit code {c})"),
                    None => "(no output; stopped by a signal)".into(),
                }
            } else {
                crate::tools::truncate_output(output, MAX_LINES, MAX_BYTES)
            }),
            Err(e) => Outcome::NotRun(format!("it could not be waited on ({e})")),
        }
    }
}

fn glob(pattern: &str) -> Result<GlobMatcher, globset::Error> {
    Ok(GlobBuilder::new(pattern)
        .literal_separator(false)
        .build()?
        .compile_matcher())
}

/// The call's `path` argument, relative to the project when it's inside.
fn arg_path(args: &Value, cwd: &Path) -> Option<String> {
    let raw = args.get("path").and_then(Value::as_str)?.trim();
    if raw.is_empty() {
        return None;
    }
    let full: PathBuf = if Path::new(raw).is_absolute() {
        PathBuf::from(raw)
    } else {
        cwd.join(raw)
    };
    let shown = full
        .strip_prefix(cwd)
        .map(Path::to_path_buf)
        .unwrap_or(full);
    Some(
        shown
            .to_string_lossy()
            .trim_start_matches("./")
            .replace('\\', "/"),
    )
}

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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn hook(on: HookEvent, command: &str, matches: Option<&str>, timeout_secs: u64) -> HookConfig {
        HookConfig {
            on,
            command: command.into(),
            matches: matches.map(String::from),
            timeout_secs,
            from_project: false,
        }
    }

    #[cfg(unix)] // only the tests that run a shell
    fn events() -> (EventSender, tokio::sync::broadcast::Receiver<AgentEvent>) {
        let (tx, rx) = tokio::sync::broadcast::channel(64);
        (EventSender::new(tx), rx)
    }

    #[test]
    fn a_bad_match_is_left_out_and_project_hooks_are_named() {
        let mut from_project = hook(HookEvent::TurnEnd, "./notify.sh", None, 30);
        from_project.from_project = true;
        let list = [
            hook(HookEvent::AfterEdit, "fmt", Some("src/[a-"), 30),
            hook(HookEvent::AfterEdit, "  ", None, 30),
            from_project,
        ];
        let hooks = Hooks::from_list(&list).unwrap();
        assert_eq!(
            hooks.hooks.len(),
            1,
            "the bad glob and the empty command are left out"
        );
        let notices = notices_for(&list);
        assert_eq!(notices.len(), 2, "{notices:?}");
        assert!(
            notices[0].starts_with("hook `fmt` not used: its match `src/[a-`"),
            "{notices:?}"
        );
        assert_eq!(
            notices[1],
            "this project's config adds 1 hook: turn_end: `./notify.sh`"
        );
        assert!(Hooks::from_list(&[]).is_none());
    }

    #[test]
    fn paths_are_shown_relative_to_the_project_and_quoted_for_the_shell() {
        let cwd = Path::new("/work/app");
        assert_eq!(
            arg_path(&json!({"path": "src/a.ts"}), cwd).unwrap(),
            "src/a.ts"
        );
        assert_eq!(
            arg_path(&json!({"path": "./src/a.ts"}), cwd).unwrap(),
            "src/a.ts"
        );
        assert_eq!(
            arg_path(&json!({"path": "/work/app/b.rs"}), cwd).unwrap(),
            "b.rs"
        );
        assert_eq!(
            arg_path(&json!({"path": "/etc/hosts"}), cwd).unwrap(),
            "/etc/hosts"
        );
        assert_eq!(arg_path(&json!({"command": "ls"}), cwd), None);
        let h = Hooks::from_list(&[hook(
            HookEvent::AfterEdit,
            "fmt {path} && log {path}",
            None,
            30,
        )])
        .unwrap();
        #[cfg(unix)]
        assert_eq!(
            h.hooks[0].line(Some("a b'c.txt")),
            r"fmt 'a b'\''c.txt' && log 'a b'\''c.txt'"
        );
        assert_eq!(h.hooks[0].line(None), "fmt '' && log ''");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_before_tool_hook_blocks_with_its_reason_and_only_where_it_matches() {
        let dir = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        let guard = r#"case "$ROCINANTE_COMMAND" in npm*) echo "use pnpm here, not npm" >&2; exit 1;; esac"#;
        let hooks = Hooks::from_list(&[
            hook(HookEvent::BeforeTool, guard, Some("bash"), 30),
            // Reads the JSON on stdin.
            hook(
                HookEvent::BeforeTool,
                r#"grep -q '"path":"secret.txt"' && exit 1 || exit 0"#,
                Some("{read,edit}"),
                30,
            ),
        ])
        .unwrap();
        let blocked = hooks
            .before_tool(
                "bash",
                &json!({"command": "npm install"}),
                dir.path(),
                &cancel,
            )
            .await
            .expect("blocked");
        assert!(
            blocked.contains("blocked this call, so it did NOT run"),
            "{blocked}"
        );
        assert!(
            blocked.contains("It said:\nuse pnpm here, not npm"),
            "{blocked}"
        );
        for (tool, args) in [
            ("bash", json!({"command": "pnpm install"})),
            ("read", json!({"path": "src/main.rs"})),
            ("grep", json!({"path": "secret.txt"})),
        ] {
            assert_eq!(
                hooks.before_tool(tool, &args, dir.path(), &cancel).await,
                None,
                "{tool} {args}"
            );
        }
        let secret = hooks
            .before_tool("read", &json!({"path": "secret.txt"}), dir.path(), &cancel)
            .await;
        assert!(secret.is_some_and(|r| r.contains("(no output; exit code 1)")));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_before_tool_hook_that_cannot_finish_holds_the_call_back() {
        let dir = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        for (command, why) in [
            ("no-such-hook-program", "the command was not found"),
            ("sleep 5", "it ran out of time after 1s"),
        ] {
            let hooks = Hooks::from_list(&[hook(HookEvent::BeforeTool, command, None, 1)]).unwrap();
            let started = std::time::Instant::now();
            let blocked = hooks
                .before_tool("read", &json!({"path": "a"}), dir.path(), &cancel)
                .await
                .expect("held back");
            assert!(
                blocked.contains(&format!("(the hook didn't finish: {why})")),
                "{blocked}"
            );
            assert!(started.elapsed() < Duration::from_secs(4));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn after_edit_hooks_report_changes_and_failures_to_the_model() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a b.txt"), "messy").unwrap();
        let cancel = CancellationToken::new();
        let (tx, mut rx) = events();
        let hooks = Hooks::from_list(&[
            hook(
                HookEvent::AfterEdit,
                "printf tidy > {path}",
                Some("*.txt"),
                30,
            ),
            hook(
                HookEvent::AfterEdit,
                "echo \"lint: $ROCINANTE_PATH has a problem\"; exit 2",
                Some("*.txt"),
                30,
            ),
            hook(
                HookEvent::AfterEdit,
                "printf rust > {path}",
                Some("*.rs"),
                30,
            ),
        ])
        .unwrap();
        let notes = hooks
            .after_edit(
                "write",
                &json!({"path": "a b.txt"}),
                dir.path(),
                &cancel,
                &tx,
            )
            .await;
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a b.txt")).unwrap(),
            "tidy"
        );
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert!(
            notes[0].contains(
                "`printf tidy > 'a b.txt'` changed a b.txt after your edit. Read a b.txt again"
            ),
            "{notes:?}"
        );
        assert!(
            notes[1].contains("It said:\nlint: a b.txt has a problem\nFix what it reports."),
            "{notes:?}"
        );
        let steps: Vec<(String, String, bool)> = std::iter::from_fn(|| rx.try_recv().ok())
            .filter_map(|e| match e {
                AgentEvent::ToolCallStarted { summary, .. } => {
                    Some((summary, String::new(), false))
                }
                AgentEvent::ToolFinished {
                    output_preview,
                    is_error,
                    ..
                } => Some((String::new(), output_preview, is_error)),
                _ => None,
            })
            .collect();
        assert_eq!(steps[0].0, "hook: printf tidy > 'a b.txt'");
        assert_eq!(
            (steps[1].1.as_str(), steps[1].2),
            ("changed a b.txt", false)
        );
        assert!(steps[3].2, "the failing hook shows as failed: {steps:?}");
        assert_eq!(
            steps.len(),
            4,
            "the .rs hook doesn't run on a .txt file: {steps:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn turn_end_hooks_get_the_status_and_report_only_failures() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, mut rx) = events();
        let hooks = Hooks::from_list(&[
            hook(
                HookEvent::TurnEnd,
                "echo \"$ROCINANTE_TURN\" > turn.txt; cat > reply.json",
                None,
                30,
            ),
            hook(
                HookEvent::TurnEnd,
                "echo 'no notifier here' >&2; exit 1",
                None,
                30,
            ),
        ])
        .unwrap();
        hooks
            .turn_end("cancelled", "half done", dir.path(), &tx)
            .await;
        assert_eq!(
            std::fs::read_to_string(dir.path().join("turn.txt")).unwrap(),
            "cancelled\n"
        );
        let sent: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join("reply.json")).unwrap())
                .unwrap();
        assert_eq!(sent["hook"], "turn_end");
        assert_eq!(sent["reply"], "half done");
        let notices: Vec<String> = std::iter::from_fn(|| rx.try_recv().ok())
            .filter_map(|e| match e {
                AgentEvent::Notice { message } => Some(message),
                _ => None,
            })
            .collect();
        assert_eq!(
            notices,
            ["turn_end hook `echo 'no notifier here' >&2; exit 1` failed: no notifier here"]
        );
    }
}
