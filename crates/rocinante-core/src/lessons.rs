//! LESSONS.md: the user's *global* preferences and do/don't rules at
//! `~/.rocinante/LESSONS.md`, injected into every session's system prompt so
//! the agent follows them across all projects. Populated explicitly by
//! `/remember` and by a conservative periodic background signal-capture pass
//! that records a rule ONLY when the user stated a preference, corrected the
//! agent, or a mistake recurred — never from the model's own guesses.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use futures::StreamExt;
use rocinante_providers::{ChatDelta, ChatRequest, GenParams, Message, Provider};

use crate::brainbox::{render_transcript, write_atomic};

pub const FILE_NAME: &str = "LESSONS.md";
/// Standing-context cap; a runaway lessons file must not eat the prompt.
const LOAD_CAP_BYTES: usize = 3072;
/// The size the lessons pass and `/remember` are told to stay under,
/// leaving room below the cap.
pub const BUDGET_CHARS: usize = 2500;

/// `~/.rocinante/LESSONS.md` — global, not project-scoped.
pub fn path() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(".rocinante").join(FILE_NAME))
}

/// What goes into the system prompt, and what didn't fit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Loaded {
    pub text: String,
    /// Lessons left out because the file is over the cap.
    pub left_out: usize,
    /// The sections they came from (`Preferences`, say).
    pub left_out_from: Vec<String>,
}

impl Loaded {
    /// The startup notice when lessons were left out.
    pub fn notice(&self) -> Option<String> {
        if self.left_out == 0 {
            return None;
        }
        Some(format!(
            "LESSONS.md is over its {} KB limit, so {} lesson{} under {} {} not sent to the \
             model. Rules always go first. Shorten or merge lessons in ~/.rocinante/LESSONS.md.",
            LOAD_CAP_BYTES / 1024,
            self.left_out,
            if self.left_out == 1 { "" } else { "s" },
            self.left_out_from.join(" and "),
            if self.left_out == 1 { "is" } else { "are" },
        ))
    }
}

/// The lessons for system-prompt injection and the `/context` panel. They
/// must be followed every turn, so there's no lazy head like BRAINBOX's:
/// all of it goes in, unless it's over the cap (see [`fit`]).
pub fn load() -> Option<Loaded> {
    let content = std::fs::read_to_string(path()?).ok()?;
    if content.trim().is_empty() {
        return None;
    }
    let loaded = fit(&content, LOAD_CAP_BYTES);
    if loaded.left_out > 0 {
        tracing::warn!(left_out = loaded.left_out, "LESSONS.md is over its cap");
    }
    Some(loaded)
}

/// Fit `content` into `cap` bytes. Over the cap, the Rules section goes
/// first, so a growing Preferences list can't push a hard rule out, and
/// lessons are left out whole from the end, never cut mid-sentence.
fn fit(content: &str, cap: usize) -> Loaded {
    if content.len() <= cap {
        return Loaded {
            text: content.to_string(),
            left_out: 0,
            left_out_from: Vec::new(),
        };
    }
    // The title, then each `## ` section with its lessons. A lesson is a
    // `-` or `*` line and the lines that continue it.
    let mut title = String::new();
    let mut sections: Vec<(String, Vec<String>)> = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim_start();
        if line.starts_with("## ") {
            sections.push((line.to_string(), Vec::new()));
        } else if let Some((_, items)) = sections.last_mut() {
            let starts_item = trimmed.starts_with("- ") || trimmed.starts_with("* ");
            match items.last_mut() {
                Some(item) if !starts_item && !line.trim().is_empty() => {
                    item.push('\n');
                    item.push_str(line);
                }
                _ if line.trim().is_empty() => {}
                _ => items.push(line.to_string()),
            }
        } else if !line.trim().is_empty() {
            title.push_str(line);
            title.push('\n');
        }
    }
    sections.sort_by_key(|(heading, _)| !heading.to_ascii_lowercase().contains("rule"));
    let mut text = title;
    let mut left_out = 0;
    let mut left_out_from = Vec::new();
    for (heading, items) in sections {
        let mut kept = String::new();
        let mut dropped = 0;
        for item in items {
            let room = cap.saturating_sub(text.len() + heading.len() + 1 + kept.len());
            if left_out + dropped == 0 && item.len() < room {
                kept.push_str(&item);
                kept.push('\n');
            } else {
                dropped += 1;
            }
        }
        if !kept.is_empty() {
            text.push_str(&heading);
            text.push('\n');
            text.push_str(&kept);
        }
        if dropped > 0 {
            left_out += dropped;
            left_out_from.push(heading.trim_start_matches('#').trim().to_string());
        }
    }
    Loaded {
        text,
        left_out,
        left_out_from,
    }
}

pub struct Lessons {
    path: PathBuf,
    provider: Arc<dyn Provider>,
    model: String,
    params: GenParams,
    /// Periodic capture cadence; 0 disables automatic capture
    /// (`/remember` still writes the file).
    update_every_turns: u32,
    turns_since_update: u32,
    in_flight: Arc<AtomicBool>,
    /// Model-call budget; the update holds one slot while it runs.
    scheduler: Option<Arc<crate::scheduler::Scheduler>>,
}

impl Lessons {
    pub fn with_scheduler(mut self, scheduler: Arc<crate::scheduler::Scheduler>) -> Self {
        self.scheduler = Some(scheduler);
        self
    }

    pub fn new(
        provider: Arc<dyn Provider>,
        model: String,
        params: GenParams,
        update_every_turns: u32,
    ) -> Self {
        Self {
            path: path().unwrap_or_else(|| PathBuf::from(FILE_NAME)),
            provider,
            model,
            params,
            update_every_turns,
            turns_since_update: 0,
            in_flight: Arc::new(AtomicBool::new(false)),
            scheduler: None,
        }
    }

    /// After each turn. Runs a periodic background capture every
    /// `update_every_turns` turns; 0 disables automatic capture entirely.
    pub fn note_turn(&mut self, messages: &[Message]) {
        if self.update_every_turns == 0 {
            return;
        }
        self.turns_since_update += 1;
        if self.turns_since_update < self.update_every_turns {
            return;
        }
        if self
            .in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        self.turns_since_update = 0;
        let job = self.job(messages, "periodic");
        tokio::spawn(async move {
            if let Err(e) = job.run().await {
                tracing::warn!(error = %e, "background lessons capture failed");
            }
        });
    }

    fn job(&self, messages: &[Message], reason: &str) -> CaptureJob {
        CaptureJob {
            path: self.path.clone(),
            provider: Arc::clone(&self.provider),
            model: self.model.clone(),
            params: self.params.clone(),
            transcript: render_transcript(messages),
            reason: reason.to_string(),
            in_flight: Arc::clone(&self.in_flight),
            scheduler: self.scheduler.clone(),
        }
    }
}

struct CaptureJob {
    path: PathBuf,
    provider: Arc<dyn Provider>,
    model: String,
    params: GenParams,
    transcript: String,
    reason: String,
    in_flight: Arc<AtomicBool>,
    scheduler: Option<Arc<crate::scheduler::Scheduler>>,
}

impl CaptureJob {
    async fn run(self) -> anyhow::Result<()> {
        let _release = ReleaseOnDrop(Arc::clone(&self.in_flight));

        let old = std::fs::read_to_string(&self.path).unwrap_or_default();
        let req = ChatRequest {
            model: self.model.clone(),
            messages: vec![
                Message::system(
                    "You maintain a user's global preferences file. You are extremely conservative. Respond with ONLY the file content, no preamble or code fences.",
                ),
                Message::user(capture_prompt(&old, &self.transcript)),
            ],
            tools: vec![],
            params: self.params.clone(),
            format: None,
        };
        let _slot = match &self.scheduler {
            Some(s) => Some(
                s.acquire(&crate::scheduler::ModelRef::new(
                    self.provider.as_ref(),
                    &self.model,
                    self.params.num_ctx,
                ))
                .await,
            ),
            None => None,
        };
        let mut stream = self.provider.chat(req).await?;
        let mut text = String::new();
        while let Some(delta) = stream.next().await {
            match delta? {
                ChatDelta::Text(t) => text.push_str(&t),
                ChatDelta::Done(_) => break,
                _ => {}
            }
        }

        let Some(content) = sanitize(&text) else {
            anyhow::bail!("model produced unusable lessons content; keeping previous file");
        };
        // Don't rewrite an unchanged file (the conservative common case).
        if content.trim() != old.trim() {
            write_atomic(&self.path, &content)?;
            tracing::info!(reason = %self.reason, bytes = content.len(), "lessons updated");
        }
        Ok(())
    }
}

struct ReleaseOnDrop(Arc<AtomicBool>);
impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn capture_prompt(old: &str, transcript: &str) -> String {
    let old_section = if old.trim().is_empty() {
        "(no existing file — create it only if a rule qualifies below)".to_string()
    } else {
        old.to_string()
    };
    format!(
        r#"Review the recent session transcript for signals about how THIS USER wants an AI coding agent to behave — across all their projects, not just this one.

Update the file ONLY when the transcript clearly shows one of these:
1. The user EXPLICITLY stated a preference ("always use X", "I prefer Y", "don't do Z").
2. The user CORRECTED the agent's behavior or output in a way that generalizes beyond this one task.
3. The SAME mistake recurred and the user pushed back on it more than once.

Do NOT infer preferences from ordinary task instructions, one-off requests, or the agent's own guesses. If nothing in the transcript qualifies, output the CURRENT FILE UNCHANGED, byte for byte. Never invent preferences.

Keep exactly these headings, each a short bulleted list. Merge duplicates; never repeat a rule. Keep the whole file under {budget} characters: if a new lesson would push it past that, shorten or merge bullets, dropping the least useful Preferences first. Never drop a Rule to make room.

# LESSONS
## Preferences
## Rules

CURRENT FILE:
{old_section}

RECENT TRANSCRIPT:
{transcript}

Respond with only the new file content."#,
        budget = BUDGET_CHARS,
    )
}

/// Accept the model's output only if it looks like a real lessons file (has a
/// Preferences or Rules heading); otherwise a refusal must not wipe the file.
fn sanitize(text: &str) -> Option<String> {
    let mut cleaned = text.trim();
    if cleaned.starts_with("```") {
        cleaned = cleaned
            .trim_start_matches("```markdown")
            .trim_start_matches("```md")
            .trim_start_matches("```");
        if let Some(end) = cleaned.rfind("```") {
            cleaned = &cleaned[..end];
        }
        cleaned = cleaned.trim();
    }
    if cleaned.is_empty() || !(cleaned.contains("## Preferences") || cleaned.contains("## Rules")) {
        return None;
    }
    Some(format!("{cleaned}\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use rocinante_providers::{Capabilities, ChatStream, ProviderError, StopReason, ToolSchema};
    use std::sync::atomic::AtomicUsize;

    struct CountingProvider {
        calls: AtomicUsize,
    }
    #[async_trait]
    impl Provider for CountingProvider {
        fn id(&self) -> &str {
            "mock"
        }
        fn caps(&self) -> Capabilities {
            Capabilities {
                native_tools: false,
                structured_output: false,
                is_local: false,
            }
        }
        async fn chat(&self, _req: ChatRequest) -> Result<ChatStream, ProviderError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let deltas: Vec<Result<ChatDelta, ProviderError>> = vec![
                Ok(ChatDelta::Text("# LESSONS\n## Rules\n- x\n".into())),
                Ok(ChatDelta::Done(StopReason::EndTurn)),
            ];
            Ok(Box::pin(futures::stream::iter(deltas)))
        }
        fn count_tokens(&self, _m: &[Message], _t: &[ToolSchema]) -> usize {
            10
        }
    }

    fn lessons_in(dir: &std::path::Path, provider: Arc<CountingProvider>, every: u32) -> Lessons {
        let mut l = Lessons::new(provider, "mock".into(), GenParams::default(), every);
        l.path = dir.join(FILE_NAME); // redirect off the real home dir
        l
    }

    #[tokio::test]
    async fn note_turn_captures_at_cadence() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(CountingProvider {
            calls: AtomicUsize::new(0),
        });
        let mut l = lessons_in(dir.path(), Arc::clone(&provider), 2);
        l.note_turn(&[Message::user("always use tabs")]);
        assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
        l.note_turn(&[Message::user("always use tabs")]);
        // Background job: poll until the capture ran (bounded).
        for _ in 0..500 {
            if provider.calls.load(Ordering::SeqCst) == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(
            provider.calls.load(Ordering::SeqCst),
            1,
            "one capture per cadence tick"
        );
    }

    #[tokio::test]
    async fn note_turn_is_noop_when_periodic_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(CountingProvider {
            calls: AtomicUsize::new(0),
        });
        let mut l = lessons_in(dir.path(), Arc::clone(&provider), 0);
        for _ in 0..20 {
            l.note_turn(&[Message::user("hi")]);
        }
        assert_eq!(
            provider.calls.load(Ordering::SeqCst),
            0,
            "0 = automatic capture disabled"
        );
    }

    #[test]
    fn sanitize_accepts_lessons_rejects_refusal() {
        assert!(sanitize("# LESSONS\n## Rules\n- always run fmt\n").is_some());
        assert!(sanitize("# LESSONS\n## Preferences\n- concise replies\n").is_some());
        assert!(sanitize("Sorry, I can't help with that.").is_none());
        assert!(sanitize("").is_none());
    }

    #[test]
    fn sanitize_strips_code_fence() {
        let out = sanitize("```markdown\n# LESSONS\n## Rules\n- x\n```").unwrap();
        assert!(out.starts_with("# LESSONS"));
        assert!(!out.contains("```"));
    }

    #[test]
    fn lessons_over_the_cap_keep_every_rule_and_whole_bullets() {
        let pref = |n: usize| format!("- Preference {n}: {}", "words ".repeat(30));
        let mut file = String::from("# LESSONS\n## Preferences\n");
        for n in 1..=8 {
            file.push_str(&pref(n));
            file.push('\n');
        }
        // A rule that runs onto a second line, the way a model wraps one.
        file.push_str(
            "## Rules\n- Never delete, move, or overwrite a file without asking first.\n  (asked to always remember)\n- Confirm results before claiming success.\n",
        );
        let small = fit(&file, 10_000);
        assert_eq!(
            (small.text.as_str(), small.left_out),
            (file.as_str(), 0),
            "under the cap: untouched"
        );

        let loaded = fit(&file, 900);
        assert!(loaded.text.len() <= 900, "{}", loaded.text.len());
        assert!(
            loaded.text.starts_with("# LESSONS\n## Rules\n- Never delete, move, or overwrite a file without asking first.\n  (asked to always remember)\n- Confirm results"),
            "rules first, kept whole:\n{}",
            loaded.text
        );
        assert!(loaded.text.contains("## Preferences\n- Preference 1:"));
        for line in loaded
            .text
            .lines()
            .filter(|l| l.starts_with("- Preference"))
        {
            assert!(line.ends_with("words "), "no bullet is cut mid-way: {line}");
        }
        let kept = loaded.text.matches("- Preference").count();
        assert_eq!(kept + loaded.left_out, 8);
        assert!(loaded.left_out > 0);
        assert_eq!(loaded.left_out_from, ["Preferences"]);
        let notice = loaded.notice().unwrap();
        assert!(
            notice.starts_with(&format!(
                "LESSONS.md is over its 3 KB limit, so {} lessons under Preferences are not sent",
                loaded.left_out
            )),
            "{notice}"
        );
        assert_eq!(small.notice(), None);
    }

    #[test]
    fn the_user_file_from_today_fits_the_new_cap() {
        // Eight lessons of about 190 characters, as in a real file.
        let mut file = String::from("# LESSONS\n## Preferences\n");
        for n in 1..=5 {
            file.push_str(&format!("- Preference {n} {}\n", "x".repeat(180)));
        }
        file.push_str("## Rules\n");
        for n in 1..=3 {
            file.push_str(&format!("- Rule {n} {}\n", "y".repeat(180)));
        }
        assert!(file.len() > 1500 && file.len() < BUDGET_CHARS);
        assert_eq!(fit(&file, LOAD_CAP_BYTES).left_out, 0);
    }

    #[test]
    fn capture_prompt_is_conservative() {
        let p = capture_prompt("", "USER: hi");
        assert!(p.contains("output the CURRENT FILE UNCHANGED"));
        assert!(p.contains("Never invent preferences"));
        assert!(p.contains("## Preferences") && p.contains("## Rules"));
        assert!(
            p.contains("under 2500 characters") && p.contains("Never drop a Rule"),
            "{p}"
        );
    }
}
