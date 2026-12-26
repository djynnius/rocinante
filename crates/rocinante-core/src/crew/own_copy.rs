//! A writer's job in its own copy of the project (`[crew] copies`): a crew
//! member's, or a one-off subagent's (`[crew] persistent = false`). The
//! work runs alongside everyone else's, and only bringing the changes into
//! the project takes the write gate. Changes made in the project meanwhile
//! are combined with the member's by a three-way merge. Where both changed
//! the same lines, fred picks what stays; what he hands back or can't
//! decide, the member makes again on top of the project's lines, still
//! under the gate, before those changes go in. When files changed on both
//! sides fall under the same check, the combined files are checked again
//! first.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};

use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;

use super::copy::{Brought, Kept, Landed, ProjectCopy, cannot_clone};
use super::merge::{self, Clash, Keep};
use super::{
    Job, MemberRun, dropped, finish, hold_gate, job_dropped, pick_up, run_job, take_turns, work_on,
};
use crate::agent::Agent;
use crate::agent::checks;
use crate::agent::decide::{DecideTool, Kind, Question};
use crate::agent::events::{AgentEvent, EventSender, MemberStatus, ReplyRouter};
use crate::agent::subagent::write_wait_text;
use crate::agent::write_gate::{WriteGate, WriteHold};
use crate::config::{Config, FRED, Mode};
use crate::tools::ToolCtx;

/// How long fred may take over a member's clashes before the member redoes
/// them itself.
const FRED_TIMEOUT: Duration = Duration::from_secs(120);
/// A clash bigger than this on any side goes back to the member: too much
/// to weigh as a choice.
const MAX_CLASH_LINES: usize = 40;
const MAX_CLASH_BYTES: usize = 3000;
/// Lines of each side the member is shown when it redoes a change.
const MAX_REDO_LINES: usize = 80;

/// Where writers' own copies of the project go.
pub(crate) struct Copies {
    root: PathBuf,
    /// A copy failed because this filesystem can't clone: from then on the
    /// crew takes turns.
    off: AtomicBool,
    decider: OnceLock<Weak<DecideTool>>,
}

impl Copies {
    /// `~/.rocinante/copies`, cleared of copies earlier sessions left.
    /// None where the system can't clone files at all (Windows): there the
    /// crew takes turns without saying so every session.
    pub(crate) fn in_home() -> Option<Arc<Self>> {
        if !cfg!(any(target_os = "macos", target_os = "linux")) {
            return None;
        }
        Some(Self::at(
            dirs::home_dir()?.join(".rocinante").join("copies"),
        ))
    }

    pub(crate) fn at(root: PathBuf) -> Arc<Self> {
        let leftovers = root.clone();
        std::thread::spawn(move || clear_leftovers(&leftovers));
        Arc::new(Self {
            root,
            off: AtomicBool::new(false),
            decider: OnceLock::new(),
        })
    }

    pub(crate) fn on(&self) -> bool {
        !self.off.load(Ordering::SeqCst)
    }

    pub(crate) fn set_decider(&self, decider: &Arc<DecideTool>) {
        let _ = self.decider.set(Arc::downgrade(decider));
    }

    fn decider(&self) -> Option<Arc<DecideTool>> {
        self.decider.get().and_then(Weak::upgrade)
    }

    /// A copy of `project` here, as `folder`. A failure that will last (the
    /// filesystem can't clone, the project is too big) turns copies off:
    /// the error, and whether it lasts.
    async fn make(&self, folder: String, project: &Path) -> Result<ProjectCopy, (io::Error, bool)> {
        let dir = self.root.join(folder);
        let from = project.to_path_buf();
        let made = tokio::task::spawn_blocking(move || ProjectCopy::make(&from, &dir))
            .await
            .unwrap_or_else(|e| Err(io::Error::other(e.to_string())));
        made.map_err(|e| {
            let lasting = cannot_clone(&e);
            if lasting {
                self.off.store(true, Ordering::SeqCst);
            }
            (e, lasting)
        })
    }
}

/// Who brings a copy's changes into the project, a crew member or a
/// one-off subagent: what settling them needs from each.
pub(crate) trait Bringer {
    /// As the report and fred's questions name it.
    fn name(&self) -> &str;
    fn config(&self) -> &Config;
    fn decider(&self) -> Option<Arc<DecideTool>>;
    /// What `decide` runs with.
    fn fred_ctx(&self) -> ToolCtx;
    /// Show it at `step`.
    fn working(&self, step: &str);
    /// Stopped or cancelled.
    fn dropped(&self) -> bool;
    /// A turn of its agent on `prompt`.
    async fn redo(&self, agent: &mut Agent, prompt: &str);
    /// Its agent's check over `files`: the checks still failing.
    async fn recheck(&self, agent: &mut Agent, files: BTreeSet<PathBuf>) -> Option<String>;
}

/// A crew member at its job.
struct Member<'a> {
    ctx: &'a MemberRun,
    job: &'a Job,
}

impl Bringer for Member<'_> {
    fn name(&self) -> &str {
        &self.ctx.shared.name
    }

    fn config(&self) -> &Config {
        &self.ctx.config
    }

    fn decider(&self) -> Option<Arc<DecideTool>> {
        self.ctx.copies.as_ref().and_then(|c| c.decider())
    }

    fn fred_ctx(&self) -> ToolCtx {
        fred_ctx(
            &self.ctx.project,
            &self.ctx.router,
            self.job.cancel.clone().unwrap_or_default(),
        )
    }

    fn working(&self, step: &str) {
        working(self.ctx, self.job, step);
    }

    fn dropped(&self) -> bool {
        job_dropped(self.ctx, self.job)
    }

    async fn redo(&self, agent: &mut Agent, prompt: &str) {
        let (ctx, job) = (self.ctx, self.job);
        let _ = run_job(
            agent,
            ctx,
            prompt,
            job.progress.clone(),
            job.cancel.as_ref(),
        )
        .await;
    }

    async fn recheck(&self, agent: &mut Agent, files: BTreeSet<PathBuf>) -> Option<String> {
        // Outside a job's turn the member's events reach no task card.
        let shared = &self.ctx.shared;
        shared.in_turn.store(true, Ordering::SeqCst);
        *shared.sink.lock().unwrap() = self.job.progress.clone();
        let failing = recheck_cancellable(agent, files, self.job.cancel.as_ref()).await;
        *shared.sink.lock().unwrap() = None;
        shared.in_turn.store(false, Ordering::SeqCst);
        failing
    }
}

/// A one-off subagent (`task` without a crew) at its task. Its events
/// already reach its task card.
pub(crate) struct Once<'a> {
    pub name: &'a str,
    pub config: &'a Config,
    pub copies: &'a Copies,
    /// The delegating call's: its folder is the project.
    pub ctx: &'a ToolCtx,
    /// Its task card.
    pub tag: &'a str,
}

impl Once<'_> {
    /// Its own copy of the project; None when one can't be made (it was
    /// told why, and takes turns).
    pub(crate) async fn copy(&self) -> Option<ProjectCopy> {
        let id = uuid::Uuid::new_v4().simple().to_string();
        let folder = format!("{}-{}-{}", std::process::id(), self.name, &id[..8]);
        match self.copies.make(folder, &self.ctx.cwd).await {
            Ok(copy) => Some(copy),
            Err((e, lasting)) => {
                self.ctx.events.send(AgentEvent::Notice {
                    message: format!(
                        "{} can't work in its own copy of the project ({e}), so it takes turns \
                         changing the project itself{}.",
                        self.name,
                        if lasting {
                            ", and so do the subagents after it"
                        } else {
                            ""
                        }
                    ),
                });
                None
            }
        }
    }

    /// Bring `copy`'s changes in under `gate` once it is free, and settle
    /// them: what became of them, for the reply. Err when the task was
    /// cancelled first.
    pub(crate) async fn bring_in(
        &self,
        agent: &mut Agent,
        copy: ProjectCopy,
        asked: &str,
        gate: &Arc<WriteGate>,
    ) -> Result<String, String> {
        let (copy, mine) = blocking(copy, |c| c.mine()).await;
        match mine {
            Ok(mine) if mine.is_empty() => {
                copy.discard();
                return Ok(String::new());
            }
            Ok(_) => {}
            Err(e) => {
                copy.discard();
                return Ok(format!("Its changes could not be read from its copy: {e}."));
            }
        }
        let wait = gate.hold(self.name, |holder| {
            self.ctx.events.send(AgentEvent::ToolProgress {
                call_id: self.tag.to_string(),
                chunk: write_wait_text(holder),
            });
        });
        let hold = tokio::select! {
            hold = wait => hold,
            () = self.ctx.cancel.cancelled() => {
                copy.discard();
                return Err(
                    "subagent cancelled before its changes were brought into the project".into(),
                );
            }
        };
        Ok(settle(agent, self, copy, asked, &hold).await)
    }
}

impl Bringer for Once<'_> {
    fn name(&self) -> &str {
        self.name
    }

    fn config(&self) -> &Config {
        self.config
    }

    fn decider(&self) -> Option<Arc<DecideTool>> {
        self.copies.decider()
    }

    fn fred_ctx(&self) -> ToolCtx {
        fred_ctx(&self.ctx.cwd, &self.ctx.router, self.ctx.cancel.clone())
    }

    fn working(&self, step: &str) {
        self.ctx.events.send(AgentEvent::ToolProgress {
            call_id: self.tag.to_string(),
            chunk: format!("{step}\n"),
        });
    }

    fn dropped(&self) -> bool {
        self.ctx.cancel.is_cancelled()
    }

    async fn redo(&self, agent: &mut Agent, prompt: &str) {
        let interrupter = agent.interrupter();
        tokio::select! {
            _ = agent.submit(prompt) => {}
            () = self.ctx.cancel.cancelled() => interrupter.interrupt(),
        }
    }

    async fn recheck(&self, agent: &mut Agent, files: BTreeSet<PathBuf>) -> Option<String> {
        recheck_cancellable(agent, files, Some(&self.ctx.cancel)).await
    }
}

/// Remove copies left by sessions that ended without cleaning up (a crash,
/// a kill): each copy's folder starts with its session's process id.
fn clear_leftovers(root: &Path) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let pid = name.split('-').next().and_then(|p| p.parse::<u32>().ok());
        let stale = name.starts_with(".trash-")
            || pid.is_some_and(|p| p != std::process::id() && !alive(p));
        if stale {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(unix)]
fn alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 sends nothing; it only asks whether `pid` exists.
    let rc = unsafe { libc::kill(pid, 0) };
    rc == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(not(unix))]
fn alive(_pid: u32) -> bool {
    true
}

/// Run `job` in the member's own copy of the project. A job lent its
/// holder's hold that arrives while this one waits to bring its changes in
/// comes back, to run next.
pub(super) async fn run(
    agent: &mut Agent,
    ctx: &mut MemberRun,
    mut job: Job,
    lent: &mut mpsc::UnboundedReceiver<Box<Job>>,
) -> Option<Job> {
    let Some(copies) = ctx.copies.clone() else {
        take_turns(agent, ctx, job, lent).await;
        return None;
    };
    let name = ctx.shared.name.clone();
    let project = ctx.project.clone();
    let folder = format!("{}-{name}", std::process::id());
    let copy = match copies.make(folder, &project).await {
        Ok(copy) => copy,
        Err((e, lasting)) => {
            ctx.frontend.send(AgentEvent::Notice {
                message: format!(
                    "{name} can't work in its own copy of the project ({e}), so it takes turns \
                     changing the project itself{}.",
                    if lasting {
                        ", and so does the rest of the crew"
                    } else {
                        ""
                    }
                ),
            });
            take_turns(agent, ctx, job, lent).await;
            return None;
        }
    };
    let work = copy.work().to_path_buf();
    agent.set_cwd(work.clone());
    *ctx.shared.shown_as.lock().unwrap() = Some((work.clone(), project.clone()));
    let asked = job.msg.text.clone();
    job.msg.text = in_copy_terms(&job.msg.text, &project, &work);
    let result = work_on(agent, ctx, &mut job)
        .await
        .map(|t| swap_root(&t, &work, &project));
    if job_dropped(ctx, &job) {
        copy.discard();
        finish(ctx, job, result);
        return None;
    }
    let (copy, mine) = blocking(copy, |c| c.mine()).await;
    match mine {
        Ok(mine) if mine.is_empty() => {
            copy.discard();
            finish(ctx, job, result);
            return None;
        }
        Ok(_) => {}
        Err(e) => {
            copy.discard();
            let note = format!("Its changes could not be read from its copy: {e}.");
            finish(ctx, job, with_report(result, &note));
            return None;
        }
    }
    let (hold, next) = hold_to_bring_in(ctx, &job, lent).await;
    let Some(hold) = hold else {
        copy.discard();
        dropped(
            ctx,
            job,
            "subagent cancelled before its changes were brought into the project",
        );
        return next;
    };
    let report = settle(agent, &Member { ctx, job: &job }, copy, &asked, &hold).await;
    drop(hold);
    finish(ctx, job, with_report(result, &report));
    next
}

/// `event` as the user should see it: paths in the member's copy name the
/// project's files.
pub(crate) fn in_project_terms(event: AgentEvent, work: &Path, project: &Path) -> AgentEvent {
    match event {
        AgentEvent::ToolCallStarted {
            call_id,
            name,
            summary,
        } => AgentEvent::ToolCallStarted {
            call_id,
            name,
            summary: swap_root(&summary, work, project),
        },
        AgentEvent::ToolFinished {
            call_id,
            output_preview,
            is_error,
        } => AgentEvent::ToolFinished {
            call_id,
            output_preview: swap_root(&output_preview, work, project),
            is_error,
        },
        AgentEvent::ToolProgress { call_id, chunk } => AgentEvent::ToolProgress {
            call_id,
            chunk: swap_root(&chunk, work, project),
        },
        AgentEvent::Notice { message } => AgentEvent::Notice {
            message: swap_root(&message, work, project),
        },
        AgentEvent::PermissionRequested {
            request_id,
            summary,
            tool_name,
            detail,
        } => AgentEvent::PermissionRequested {
            request_id,
            summary: swap_root(&summary, work, project),
            tool_name,
            detail: detail.map(|d| swap_root(&d, work, project)),
        },
        other => other,
    }
}

/// Wait for the write gate to bring `job`'s changes in: the hold it was
/// lent, else the shared gate. A job lent its holder's hold that arrives
/// meanwhile comes back with a hold on that lent gate: the holder waits for
/// that job, so it would never let go of the shared one.
async fn hold_to_bring_in(
    ctx: &MemberRun,
    job: &Job,
    lent: &mut mpsc::UnboundedReceiver<Box<Job>>,
) -> (Option<WriteHold>, Option<Job>) {
    if let Some(gate) = job.lent.clone() {
        return (hold_gate(&gate, ctx, job).await, None);
    }
    loop {
        tokio::select! {
            biased;
            Some(first) = lent.recv() => {
                if let Some(first) = pick_up(ctx, *first) {
                    let gate = first.lent.clone().unwrap_or_else(WriteGate::new);
                    return (hold_gate(&gate, ctx, job).await, Some(first));
                }
            }
            hold = hold_gate(&ctx.write_gate, ctx, job) => return (hold, None),
        }
    }
}

/// A job for `project` as an agent working in its copy `work` gets it: what
/// the copy is for, then the job with its paths pointed into the copy.
pub(crate) fn in_copy_terms(job: &str, project: &Path, work: &Path) -> String {
    format!("{}\n\n{}", copy_note(work), swap_root(job, project, work))
}

/// What to tell the member about its copy, ahead of the job.
fn copy_note(work: &Path) -> String {
    format!(
        "You work in your own copy of the project, {}, so that you and the other agents never \
         change the same files at once. Change files only there. When you finish, your changes \
         are brought into the project for you. Don't commit them with git: commits made in the \
         copy are not kept. In your reply, name files by their path in the project (like \
         src/main.rs) and leave the copy out of it.",
        work.display()
    )
}

/// `text` with paths under `from` pointed under `to`.
pub(crate) fn swap_root(text: &str, from: &Path, to: &Path) -> String {
    let (from, to) = (from.to_string_lossy(), to.to_string_lossy());
    if from.is_empty() {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(from.as_ref()) {
        let after = &rest[at + from.len()..];
        // `/a/project2` is not under `/a/project`.
        let whole = after
            .chars()
            .next()
            .is_none_or(|c| !(c.is_alphanumeric() || c == '-' || c == '_'));
        out.push_str(&rest[..at]);
        out.push_str(if whole { &to } else { &from });
        rest = after;
    }
    out.push_str(rest);
    out
}

/// `result` with what became of the changes after it.
pub(crate) fn with_report(result: Result<String, String>, report: &str) -> Result<String, String> {
    if report.is_empty() {
        return result;
    }
    match result {
        Ok(text) if text.trim().is_empty() => Ok(report.to_string()),
        Ok(text) => Ok(format!("{}\n\n{report}", text.trim_end())),
        Err(e) => Err(format!("{e}\n\n{report}")),
    }
}

/// Run `f` on the copy away from the async workers (file work over the
/// whole project), and hand the copy back with its answer.
async fn blocking<T: Send + 'static>(
    mut copy: ProjectCopy,
    f: impl FnOnce(&mut ProjectCopy) -> T + Send + 'static,
) -> (ProjectCopy, T) {
    tokio::task::spawn_blocking(move || {
        let out = f(&mut copy);
        (copy, out)
    })
    .await
    .expect("work on an agent's copy panicked")
}

/// A change of the member's that didn't go in as it was.
enum Redo {
    Lines { rel: PathBuf, clash: Clash },
    Whole { rel: PathBuf, kept: Kept },
}

impl Redo {
    fn rel(&self) -> &Path {
        match self {
            Redo::Lines { rel, .. } | Redo::Whole { rel, .. } => rel,
        }
    }
}

/// What became of the member's changes.
#[derive(Default)]
struct Report {
    landed: Vec<(PathBuf, Landed)>,
    /// Clashes fred settled: file, line, what stayed.
    settled: Vec<(PathBuf, usize, Keep)>,
    /// Changes handed back: what, and whether the member's redo went in.
    redone: Vec<(String, bool)>,
    /// Checks still failing after the changes were combined.
    failing: Option<String>,
    notes: Vec<String>,
}

impl Report {
    fn land(&mut self, landed: &[(PathBuf, Landed)]) {
        for (rel, how) in landed {
            match self.landed.iter_mut().find(|(r, _)| r == rel) {
                Some(entry) => entry.1 = *how,
                None => self.landed.push((rel.clone(), *how)),
            }
        }
    }

    fn render(&self, name: &str) -> String {
        let mut lines = Vec::new();
        if !self.landed.is_empty() {
            let files: Vec<String> = self
                .landed
                .iter()
                .map(|(rel, how)| {
                    let shown = format!("`{}`", rel.display());
                    match how {
                        Landed::Changed => shown,
                        Landed::New => format!("{shown} (new)"),
                        Landed::Deleted => format!("{shown} (deleted)"),
                        Landed::Merged => format!("{shown} (combined with changes made meanwhile)"),
                    }
                })
                .collect();
            lines.push(format!("Brought into the project: {}.", files.join(", ")));
        }
        for (rel, line, keep) in &self.settled {
            let kept = match keep {
                Keep::Ours => "the project's lines".to_string(),
                Keep::Theirs => format!("{name}'s lines"),
                Keep::OursThenTheirs => "both, the project's lines first".to_string(),
                Keep::TheirsThenOurs => format!("both, {name}'s lines first"),
            };
            lines.push(format!(
                "`{}` line {line} had changed in the project too: {FRED} kept {kept}.",
                rel.display()
            ));
        }
        for (what, went_in) in &self.redone {
            lines.push(if *went_in {
                format!("{what} had changed in the project too: {name} redid its change on top.")
            } else {
                format!("{what} had changed in the project too: the project's version stayed.")
            });
        }
        if let Some(failing) = &self.failing {
            lines.push(format!(
                "After the changes were combined, {failing} still fails."
            ));
        }
        lines.extend(self.notes.iter().cloned());
        lines.join("\n")
    }
}

/// Bring the copy's changes in (`_hold` is the write gate's), settle the
/// clashes, and when needed have the member redo changes or check the
/// combined files on top of the project's; the copy is gone after. What
/// became of the changes, for the reply.
async fn settle(
    agent: &mut Agent,
    who: &impl Bringer,
    copy: ProjectCopy,
    asked: &str,
    _hold: &WriteHold,
) -> String {
    let name = who.name().to_string();
    who.working("bringing its changes into the project");
    let (copy, first) = blocking(copy, |c| {
        let others = c.others()?;
        let brought = c.bring_in(&c.mine()?)?;
        Ok::<_, io::Error>((others, brought))
    })
    .await;
    let (others, brought) = match first {
        Ok(got) => got,
        Err(e) => {
            copy.discard();
            return format!("Its changes could not be brought into the project: {e}.");
        }
    };
    let mut report = Report::default();
    report.land(&brought.landed);
    let (writes, redo) = settle_clashes(who, asked, &brought, &mut report).await;
    let (mut copy, wrote) = blocking(copy, move |c| {
        writes.iter().try_for_each(|(rel, text)| c.write(rel, text))
    })
    .await;
    if let Err(e) = wrote {
        report.notes.push(format!(
            "Lines that clashed could not be written to the project: {e}."
        ));
    }
    let touched: BTreeSet<PathBuf> = brought
        .landed
        .iter()
        .map(|(rel, _)| rel.clone())
        .chain(brought.clashes.iter().map(|(rel, _)| rel.clone()))
        .collect();
    let recheck =
        !others.is_empty() && checks_overlap(who.config(), copy.work(), &touched, &others);
    if redo.is_empty() && !recheck {
        copy.discard();
        return report.render(&name);
    }

    // A second pass in the copy, made to match the project first. The
    // gate is held, so the project stays as it is and what the member
    // does here goes straight in.
    let refreshed;
    (copy, refreshed) = blocking(copy, |c| c.refresh()).await;
    if let Err(e) = refreshed {
        copy.discard();
        report.notes.push(format!(
            "Its copy could not be updated for a second pass: {e}."
        ));
        return report.render(&name);
    }
    if !redo.is_empty() {
        who.working("redoing changes that clashed");
        who.redo(agent, &redo_prompt(&redo)).await;
    }
    if recheck && !who.dropped() {
        who.working("checking the combined files");
        let files = touched.iter().map(|rel| copy.work().join(rel)).collect();
        report.failing = who.recheck(agent, files).await;
    }
    let second;
    (copy, second) = blocking(copy, |c| c.bring_in(&c.mine()?)).await;
    match second {
        Ok(second) => {
            report.land(&second.landed);
            let went_in: BTreeSet<&Path> =
                second.landed.iter().map(|(rel, _)| rel.as_path()).collect();
            for item in &redo {
                let what = match item {
                    Redo::Lines { rel, clash } => {
                        format!("`{}` line {}", rel.display(), clash.line)
                    }
                    Redo::Whole { rel, .. } => format!("`{}`", rel.display()),
                };
                report.redone.push((what, went_in.contains(item.rel())));
            }
            let late: Vec<String> = second
                .clashes
                .iter()
                .map(|(rel, _)| rel.clone())
                .chain(second.kept.iter().map(|(rel, _)| rel.clone()))
                .map(|rel| format!("`{}`", rel.display()))
                .collect();
            if !late.is_empty() {
                report.notes.push(format!(
                    "{} changed again while {name} worked on it, outside Rocinante; the \
                     project's version stayed.",
                    late.join(", ")
                ));
            }
        }
        Err(e) => report.notes.push(format!(
            "Its second pass could not be brought into the project: {e}."
        )),
    }
    copy.discard();
    report.render(&name)
}

/// Show the member at `step`, on the roster and its task card.
fn working(ctx: &MemberRun, job: &Job, step: &str) {
    ctx.shared.set_status(MemberStatus::Working {
        step: step.to_string(),
        since: Instant::now(),
    });
    if let Some((events, tag)) = &job.progress {
        events.send(AgentEvent::ToolProgress {
            call_id: tag.clone(),
            chunk: format!("{step}\n"),
        });
    }
}

/// The agent's check over `files`, stopped with its job.
async fn recheck_cancellable(
    agent: &mut Agent,
    files: BTreeSet<PathBuf>,
    cancel: Option<&CancellationToken>,
) -> Option<String> {
    let interrupter = agent.interrupter();
    let check = agent.recheck(files);
    tokio::pin!(check);
    let cancelled = async {
        match cancel {
            Some(c) => c.cancelled().await,
            None => std::future::pending().await,
        }
    };
    let (_, failing) = tokio::select! {
        r = &mut check => r,
        () = cancelled => {
            interrupter.interrupt();
            check.await
        }
    };
    failing
}

/// Whether files changed in the project meanwhile fall under a check that
/// also covers the member's: then the combined files may fail where each
/// side alone passed.
fn checks_overlap(
    config: &Config,
    work: &Path,
    mine: &BTreeSet<PathBuf>,
    others: &[PathBuf],
) -> bool {
    if !config.checks.enabled {
        return false;
    }
    let command = config.checks.command.as_deref();
    let in_copy = |rels: &mut dyn Iterator<Item = &PathBuf>| -> BTreeSet<PathBuf> {
        rels.map(|rel| work.join(rel)).collect()
    };
    let ours = checks::plan(&in_copy(&mut mine.iter()), work, command);
    let theirs = checks::plan(&in_copy(&mut others.iter()), work, command);
    ours.iter()
        .any(|a| theirs.iter().any(|b| a.label == b.label && a.dir == b.dir))
}

/// The answers fred can give about one clash.
struct Choices {
    ours: String,
    theirs: String,
    ours_first: String,
    theirs_first: String,
    redo: String,
}

impl Choices {
    fn new(name: &str) -> Self {
        Self {
            ours: "the project's lines".into(),
            theirs: format!("{name}'s lines"),
            ours_first: "both, the project's lines first".into(),
            theirs_first: format!("both, {name}'s lines first"),
            redo: format!("neither: {name} redoes its change on top of the project's lines"),
        }
    }

    fn all(&self) -> Vec<String> {
        [
            &self.ours,
            &self.theirs,
            &self.ours_first,
            &self.theirs_first,
            &self.redo,
        ]
        .into_iter()
        .cloned()
        .collect()
    }

    /// What stays for fred's answer; None hands the clash back.
    fn keep(&self, answer: &str) -> Option<Keep> {
        let answer = answer.trim();
        [
            (&self.ours, Keep::Ours),
            (&self.theirs, Keep::Theirs),
            (&self.ours_first, Keep::OursThenTheirs),
            (&self.theirs_first, Keep::TheirsThenOurs),
        ]
        .into_iter()
        .find(|(text, _)| text.as_str() == answer)
        .map(|(_, keep)| keep)
    }
}

/// fred settles the clashes he can. The text each clashing file gets (the
/// project's lines where a clash goes back), and what goes back to the
/// member: clashes fred handed back or didn't answer, and whole files only
/// one version of could stay.
async fn settle_clashes(
    who: &impl Bringer,
    asked: &str,
    brought: &Brought,
    report: &mut Report,
) -> (Vec<(PathBuf, String)>, Vec<Redo>) {
    let name = who.name().to_string();
    let choices = Choices::new(&name);
    let mut questions = Vec::new();
    let mut asked_about = Vec::new();
    for (f, (rel, pieces)) in brought.clashes.iter().enumerate() {
        for (n, clash) in merge::clashes(pieces).into_iter().enumerate() {
            if let Some(text) = question(&name, rel, clash) {
                questions.push(Question {
                    text,
                    kind: Kind::Choice(choices.all()),
                });
                asked_about.push((f, n));
            }
        }
    }
    let mut keeps: Vec<Vec<Option<Keep>>> = brought
        .clashes
        .iter()
        .map(|(_, pieces)| vec![None; merge::clashes(pieces).len()])
        .collect();
    if let Some(decider) = who.decider().filter(|_| !questions.is_empty()) {
        who.working(&format!("{FRED} settles lines that changed on both sides"));
        let context = format!(
            "{name} was asked: {}",
            asked.chars().take(800).collect::<String>()
        );
        let tool_ctx = who.fred_ctx();
        let picks = tokio::time::timeout(
            FRED_TIMEOUT,
            decider.picks(&questions, Some(&context), &tool_ctx),
        )
        .await;
        if let Ok(Ok(picks)) = picks {
            for ((f, n), pick) in asked_about.into_iter().zip(picks) {
                keeps[f][n] = pick.and_then(|p| choices.keep(&p.value));
            }
        }
    }
    let mut writes = Vec::new();
    let mut redo = Vec::new();
    for ((rel, pieces), keeps) in brought.clashes.iter().zip(&keeps) {
        let picked: Vec<Keep> = keeps.iter().map(|k| k.unwrap_or(Keep::Ours)).collect();
        writes.push((rel.clone(), merge::text(pieces, &picked)));
        for (clash, keep) in merge::clashes(pieces).into_iter().zip(keeps) {
            match keep {
                Some(keep) => report.settled.push((rel.clone(), clash.line, *keep)),
                None => redo.push(Redo::Lines {
                    rel: rel.clone(),
                    clash: clash.clone(),
                }),
            }
        }
    }
    for (rel, kept) in &brought.kept {
        redo.push(Redo::Whole {
            rel: rel.clone(),
            kept: *kept,
        });
    }
    (writes, redo)
}

/// What fred is asked about one clash; None when a side is too big to
/// weigh as a choice.
fn question(name: &str, rel: &Path, clash: &Clash) -> Option<String> {
    let block = |text: &str| {
        (text.lines().count() <= MAX_CLASH_LINES && text.len() <= MAX_CLASH_BYTES)
            .then(|| fenced(text, MAX_CLASH_LINES))
    };
    Some(format!(
        "While {name} worked in its own copy of the project, the same lines of `{}` (line {}) \
         changed in the project too. Which should the file keep?\n\nThe lines before either \
         change:\n{}\nThe lines in the project now:\n{}\n{name}'s lines:\n{}",
        rel.display(),
        clash.line,
        block(&clash.base)?,
        block(&clash.ours)?,
        block(&clash.theirs)?,
    ))
}

/// What `decide` runs with: fred is reached as the main agent reaches him.
fn fred_ctx(project: &Path, router: &Arc<ReplyRouter>, cancel: CancellationToken) -> ToolCtx {
    let (events, _) = broadcast::channel(16);
    ToolCtx {
        cwd: project.to_path_buf(),
        events: EventSender::new(events),
        cancel,
        depth: 0,
        router: Arc::clone(router),
        lsp: None,
        mode: Mode::Normal,
        seen: Default::default(),
        write_gate: None,
    }
}

/// `text` in a fence, cut to `max` lines.
fn fenced(text: &str, max: usize) -> String {
    if text.is_empty() {
        return "(no lines)\n".into();
    }
    let lines: Vec<&str> = text.lines().collect();
    let mut out = String::from("```\n");
    for line in lines.iter().take(max) {
        out.push_str(line);
        out.push('\n');
    }
    if lines.len() > max {
        out.push_str(&format!("… ({} more lines)\n", lines.len() - max));
    }
    out.push_str("```\n");
    out
}

/// The member's second pass: its changes that didn't go in as they were.
fn redo_prompt(redo: &[Redo]) -> String {
    let mut out = String::from(
        "Your other changes are in the project now. These clashed with changes made in the \
         project while you worked, so the project's version stayed. Your copy now holds the \
         project as it is, those changes included. Make these changes of yours again on top of \
         what is there now, keeping the changes made meanwhile. Change nothing else, then reply \
         in one line.\n",
    );
    for (n, item) in redo.iter().enumerate() {
        let n = n + 1;
        out.push('\n');
        match item {
            Redo::Lines { rel, clash } => out.push_str(&format!(
                "{n}. `{}` around line {}: you had changed\n{}to\n{}but meanwhile the project \
                 changed them to\n{}",
                rel.display(),
                clash.line,
                fenced(&clash.base, MAX_REDO_LINES),
                fenced(&clash.theirs, MAX_REDO_LINES),
                fenced(&clash.ours, MAX_REDO_LINES),
            )),
            Redo::Whole { rel, kept } => out.push_str(&match kept {
                Kept::Deleted => format!(
                    "{n}. You deleted `{}`, but it changed in the project meanwhile, so it is \
                     still there. Delete it again only if that is still right.\n",
                    rel.display()
                ),
                Kept::Gone => format!(
                    "{n}. You changed `{}`, but it was deleted in the project meanwhile. Add it \
                     back only if your change still needs it.\n",
                    rel.display()
                ),
                Kept::Whole => format!(
                    "{n}. `{}` changed in the project too and can't be combined line by line \
                     (it isn't text, or it is very large), so the project's version stayed. \
                     Make your change to it again if it is still needed.\n",
                    rel.display()
                ),
            }),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_into_the_project_point_into_the_copy_and_back() {
        let project = Path::new("/home/u/proj");
        let work = Path::new("/home/u/.rocinante/copies/1-camina/work");
        let text = "edit /home/u/proj/src/a.rs, not /home/u/proj2/b.rs; run in /home/u/proj.";
        let swapped = swap_root(text, project, work);
        assert_eq!(
            swapped,
            "edit /home/u/.rocinante/copies/1-camina/work/src/a.rs, not /home/u/proj2/b.rs; \
             run in /home/u/.rocinante/copies/1-camina/work."
        );
        assert_eq!(swap_root(&swapped, work, project), text);
    }

    #[test]
    fn what_a_member_shows_names_the_projects_files() {
        let (work, project) = (Path::new("/c/1-camina/work"), Path::new("/p"));
        let started = AgentEvent::ToolCallStarted {
            call_id: "1".into(),
            name: "read".into(),
            summary: "read: /c/1-camina/work/notes.txt".into(),
        };
        match in_project_terms(started, work, project) {
            AgentEvent::ToolCallStarted { summary, .. } => {
                assert_eq!(summary, "read: /p/notes.txt");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn fred_is_offered_every_way_out_and_his_answer_maps_back() {
        let choices = Choices::new("camina");
        assert_eq!(choices.all().len(), 5);
        assert_eq!(choices.keep("camina's lines"), Some(Keep::Theirs));
        assert_eq!(
            choices.keep(" both, the project's lines first "),
            Some(Keep::OursThenTheirs)
        );
        assert_eq!(choices.keep(&choices.redo), None);
        let clash = Clash {
            line: 7,
            base: "a\n".into(),
            ours: "b\n".into(),
            theirs: "c\n".into(),
        };
        let q = question("camina", Path::new("src/x.rs"), &clash).unwrap();
        assert!(q.contains("`src/x.rs` (line 7)") && q.contains("camina's lines:\n```\nc\n```"));
        let huge = Clash {
            theirs: "x\n".repeat(MAX_CLASH_LINES + 1),
            ..clash
        };
        assert_eq!(question("camina", Path::new("src/x.rs"), &huge), None);
    }

    #[test]
    fn the_report_says_where_each_change_went() {
        let mut report = Report::default();
        report.land(&[
            (PathBuf::from("a.rs"), Landed::Changed),
            (PathBuf::from("b.rs"), Landed::New),
        ]);
        report.land(&[(PathBuf::from("a.rs"), Landed::Merged)]);
        report
            .settled
            .push((PathBuf::from("c.rs"), 40, Keep::OursThenTheirs));
        report.redone.push(("`d.rs` line 9".into(), true));
        report.redone.push(("`pic.png`".into(), false));
        report.failing = Some("cargo check".into());
        assert_eq!(
            report.render("camina"),
            "Brought into the project: `a.rs` (combined with changes made meanwhile), `b.rs` (new).\n\
             `c.rs` line 40 had changed in the project too: fred kept both, the project's lines first.\n\
             `d.rs` line 9 had changed in the project too: camina redid its change on top.\n\
             `pic.png` had changed in the project too: the project's version stayed.\n\
             After the changes were combined, cargo check still fails."
        );
    }
}
