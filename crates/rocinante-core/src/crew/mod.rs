//! The crew: persistent subagents. A member is a long-lived `Agent` built
//! from its `[agents.<name>]` profile, spawned lazily on its first `task`
//! delegation or first `@name` message, that keeps its context between
//! messages. Each member owns an inbox and runs one turn at a time;
//! messages that arrive while it works queue in order. Status is published
//! from the member's own event stream (never by asking the model) as
//! `CrewEvent`s on the frontend channel.
//!
//! Manager pattern (CONTRIBUTING): session-lifetime handle held by the
//! frontends and the `task` tool, lazy spawn, idle reaping, and members end
//! when the manager is dropped (their inboxes close).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::agent::events::{
    Addr, AgentEvent, CrewEvent, EventSender, MemberStatus, ReplyRouter, SLOT_WAIT_TAG,
};
use crate::agent::subagent::{
    EMPTY_REPORT_NUDGE, build_subagent, main_model_ref, model_ref_of, profile_writes,
    relay_progress, resolve_subagent_model, write_wait_text,
};
use crate::agent::write_gate::{WriteGate, WriteHold};
use crate::agent::{Agent, Interrupter};
use crate::config::Config;
use crate::permissions::PermissionEngine;
use crate::provider_factory;
use crate::scheduler::Scheduler;

/// Asked of a member by `@name report`: its summary goes to the main agent.
pub const REPORT_PROMPT: &str = "Summarize for the main agent, in a few bullet points, what you found or did in this conversation so far and anything it should know or decide. Plain text only.";

/// One message to a member.
pub struct CrewMsg {
    pub id: Uuid,
    pub from: Addr,
    pub text: String,
    pub thread: Uuid,
    /// Answered with the member's reply when the sender awaits it (`task`).
    pub reply: Option<oneshot::Sender<Result<String, String>>>,
}

/// Internal envelope: the message plus how to handle it.
struct Job {
    msg: CrewMsg,
    /// Where tool progress goes while this job runs (a task card).
    progress: Option<(EventSender, String)>,
    /// Cancels this job (the delegating turn was cancelled).
    cancel: Option<CancellationToken>,
    /// Deliver the reply to the main agent's report queue.
    report_to_main: bool,
    /// `!stop` generation at enqueue; stale jobs are dropped.
    generation: u64,
    /// Sent by the holder of the write gate (the main agent mid-edit):
    /// the job runs under that hold, on its delegates gate, ahead of any
    /// job of this member's still waiting for the gate.
    lent: Option<Arc<WriteGate>>,
}

enum Envelope {
    Job(Box<Job>),
    /// Hand the transcript over and stop (model respawn).
    Handover(oneshot::Sender<Vec<rocinante_providers::Message>>),
}

/// Shared between a member's handle, its run loop, and its event relay.
struct MemberShared {
    name: String,
    status: watch::Sender<MemberStatus>,
    queued: AtomicU32,
    tokens: AtomicU64,
    generation: AtomicU64,
    /// A turn is running. The event relay lags behind the run loop, so a
    /// late event from a finished turn must not overwrite what the loop
    /// set since (idle, or waiting for the write gate).
    in_turn: AtomicBool,
    /// Progress sink of the running job.
    sink: Mutex<Option<(EventSender, String)>>,
    frontend: EventSender,
}

impl MemberShared {
    fn set_status(&self, status: MemberStatus) {
        self.status.send_replace(status.clone());
        self.frontend.send(AgentEvent::Crew(CrewEvent::Status {
            name: self.name.clone(),
            status,
            queued: self.queued.load(Ordering::SeqCst),
        }));
    }

    fn republish(&self) {
        let status = self.status.borrow().clone();
        self.set_status(status);
    }
}

/// A member's inbox, its lane for jobs lent a hold, and its shared state.
type MemberChannels = (
    mpsc::UnboundedSender<Envelope>,
    mpsc::UnboundedSender<Box<Job>>,
    Arc<MemberShared>,
);

struct MemberHandle {
    inbox: mpsc::UnboundedSender<Envelope>,
    /// Jobs from the write gate's holder (see `Job::lent`).
    lent: mpsc::UnboundedSender<Box<Job>>,
    /// `provider/model` the member was spawned on.
    model_key: String,
    interrupter: Interrupter,
    shared: Arc<MemberShared>,
}

pub struct CrewManager {
    config: Arc<Config>,
    permissions: Arc<PermissionEngine>,
    scheduler: Option<Arc<Scheduler>>,
    router: Arc<ReplyRouter>,
    /// Frontend channel: crew events and members' permission asks.
    events: EventSender,
    cwd: PathBuf,
    max_idle: Duration,
    /// `/submodel` pin, shared with the frontend and the `task` tool.
    pinned_model: Arc<std::sync::Mutex<Option<String>>>,
    /// Main model tag, shared with the frontend (residency decisions).
    main_model: Arc<std::sync::Mutex<String>>,
    write_gate: Arc<WriteGate>,
    members: Mutex<HashMap<String, MemberHandle>>,
    /// Reports waiting for the main agent's next turn: (member, text).
    main_reports: Arc<Mutex<Vec<(String, String)>>>,
    /// Test seam: run every member on this provider.
    provider_override: Option<Arc<dyn rocinante_providers::Provider>>,
}

impl CrewManager {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: Arc<Config>,
        permissions: Arc<PermissionEngine>,
        scheduler: Option<Arc<Scheduler>>,
        router: Arc<ReplyRouter>,
        events: broadcast::Sender<AgentEvent>,
        cwd: PathBuf,
        pinned_model: Arc<std::sync::Mutex<Option<String>>>,
        main_model: Arc<std::sync::Mutex<String>>,
    ) -> Arc<Self> {
        let max_idle = crate::interval::parse(&config.crew.max_idle).unwrap_or_else(|e| {
            tracing::warn!(error = %e, "bad [crew] max_idle; using 30m");
            Duration::from_secs(30 * 60)
        });
        Arc::new(Self {
            config,
            permissions,
            scheduler,
            router,
            events: EventSender::new(events),
            cwd,
            max_idle,
            pinned_model,
            main_model,
            write_gate: WriteGate::new(),
            members: Mutex::new(HashMap::new()),
            main_reports: Arc::new(Mutex::new(Vec::new())),
            provider_override: None,
        })
    }

    /// A crew whose members all run on `provider`, for tests elsewhere in
    /// the crate (the `decide` tool's).
    #[cfg(test)]
    pub(crate) fn on_provider(
        config: Arc<Config>,
        provider: Arc<dyn rocinante_providers::Provider>,
    ) -> Arc<Self> {
        let (events, _) = broadcast::channel(1024);
        Arc::new(Self {
            config,
            permissions: Arc::new(PermissionEngine::from_config(&Default::default())),
            scheduler: None,
            router: Arc::new(ReplyRouter::default()),
            events: EventSender::new(events),
            cwd: std::env::temp_dir(),
            max_idle: Duration::from_secs(3600),
            pinned_model: Arc::new(std::sync::Mutex::new(None)),
            main_model: Arc::new(std::sync::Mutex::new("mock".into())),
            write_gate: WriteGate::new(),
            members: Mutex::new(HashMap::new()),
            main_reports: Arc::new(Mutex::new(Vec::new())),
            provider_override: Some(provider),
        })
    }

    /// The worktree write gate, shared with the main agent and the
    /// ephemeral `task` path.
    pub fn write_gate(&self) -> Arc<WriteGate> {
        Arc::clone(&self.write_gate)
    }

    /// Profile names a user may address with `@name`.
    pub fn profiles(&self) -> Vec<String> {
        self.config.agents.keys().cloned().collect()
    }

    pub fn is_member(&self, name: &str) -> bool {
        self.config.agents.contains_key(name)
    }

    /// The member's status, from its published state (no model call).
    pub fn status(&self, name: &str) -> Option<(MemberStatus, u32)> {
        let members = self.members.lock().unwrap();
        let handle = members.get(name).filter(|h| !h.inbox.is_closed())?;
        Some((
            handle.shared.status.borrow().clone(),
            handle.shared.queued.load(Ordering::SeqCst),
        ))
    }

    /// `@name status` answered from published state.
    pub fn status_line(&self, name: &str) -> String {
        if !self.is_member(name) {
            return format!("no crew member `{name}`");
        }
        match self.status(name) {
            None => format!("{name}: not started (no context yet)"),
            Some((status, queued)) => {
                let mut line = format!("{name}: {}", describe_status(&status));
                if queued > 0 {
                    line.push_str(&format!(" · {queued} queued"));
                }
                line
            }
        }
    }

    /// The user talks to a member (`@name text`). Returns at once; the reply
    /// arrives as a `CrewEvent::Message`.
    pub fn send_from_user(&self, name: &str, text: &str) -> Result<(), String> {
        let thread = Uuid::new_v4();
        self.events.send(AgentEvent::Crew(CrewEvent::Message {
            from: Addr::User,
            to: Addr::Member(name.to_string()),
            text: text.to_string(),
            thread,
        }));
        self.enqueue(
            name,
            None,
            CrewMsg {
                id: Uuid::new_v4(),
                from: Addr::User,
                text: text.to_string(),
                thread,
                reply: None,
            },
            None,
            None,
            false,
            None,
        )
    }

    /// `@name report`: the member summarizes its conversation for the main
    /// agent; the summary is injected before the main agent's next turn.
    pub fn request_report(&self, name: &str) -> Result<(), String> {
        let thread = Uuid::new_v4();
        self.events.send(AgentEvent::Crew(CrewEvent::Message {
            from: Addr::User,
            to: Addr::Member(name.to_string()),
            text: "report to main".into(),
            thread,
        }));
        self.enqueue(
            name,
            None,
            CrewMsg {
                id: Uuid::new_v4(),
                from: Addr::User,
                text: REPORT_PROMPT.into(),
                thread,
                reply: None,
            },
            None,
            None,
            true,
            None,
        )
    }

    /// `@name !stop`: interrupt the current turn and drop queued messages.
    pub fn stop(&self, name: &str) -> String {
        let members = self.members.lock().unwrap();
        match members.get(name).filter(|h| !h.inbox.is_closed()) {
            Some(handle) => {
                handle.shared.generation.fetch_add(1, Ordering::SeqCst);
                handle.shared.queued.store(0, Ordering::SeqCst);
                handle.interrupter.interrupt();
                handle.shared.republish();
                format!("{name}: stopped, queue cleared")
            }
            None => format!("{name} is not running"),
        }
    }

    /// The main agent delegates (`task`): queue to the member and await its
    /// reply. Progress shows on the delegating task card under `tag`.
    /// `gate` is the one the call's writer takes: a gate other than the
    /// shared one is the main agent's hold, lent to this job.
    #[allow(clippy::too_many_arguments)]
    pub async fn ask_from_main(
        &self,
        name: &str,
        model_override: Option<&str>,
        prompt: &str,
        progress: EventSender,
        tag: String,
        cancel: CancellationToken,
        gate: Option<Arc<WriteGate>>,
    ) -> Result<String, String> {
        let lent = gate.filter(|g| !Arc::ptr_eq(g, &self.write_gate));
        self.size_member(name, model_override).await?;
        let thread = Uuid::new_v4();
        self.events.send(AgentEvent::Crew(CrewEvent::Message {
            from: Addr::Main,
            to: Addr::Member(name.to_string()),
            text: prompt.to_string(),
            thread,
        }));
        let (tx, rx) = oneshot::channel();
        self.enqueue(
            name,
            model_override,
            CrewMsg {
                id: Uuid::new_v4(),
                from: Addr::Main,
                text: prompt.to_string(),
                thread,
                reply: Some(tx),
            },
            Some((progress, tag)),
            Some(cancel.clone()),
            false,
            lent,
        )?;
        tokio::select! {
            r = rx => r.unwrap_or_else(|_| Err("subagent stopped".into())),
            () = cancel.cancelled() => Err("subagent cancelled".into()),
        }
    }

    /// Fit the member's model's context to memory before it runs (see
    /// `ram::size_context`); a local model too big even with a small
    /// context is refused with the reason.
    async fn size_member(&self, name: &str, model_override: Option<&str>) -> Result<(), String> {
        // A stand-in provider (tests) doesn't run on the configured one.
        if self.provider_override.is_some() {
            return Ok(());
        }
        let Some(profile) = self.config.agents.get(name).cloned() else {
            return Ok(()); // ensure_member names the problem
        };
        let pinned = self.pinned_model.lock().unwrap().clone();
        let main = self.main_model.lock().unwrap().clone();
        let Ok(resolved) = resolve_subagent_model(
            &self.config,
            pinned.as_deref(),
            model_override,
            profile.pinned_model(&self.config).unwrap_or(&main),
        ) else {
            return Ok(());
        };
        let sized = crate::ram::size_context(
            &self.config,
            &resolved.model.provider,
            &resolved.model.model,
            provider_factory::requested_ctx(&self.config, &resolved.model),
        )
        .await;
        let shown =
            provider_factory::display_name(&self.config, &resolved.model.model, &resolved.model);
        match sized.fit.too_big_message(&shown) {
            Some(why) => Err(format!("cannot start agent `{name}`: {why}")),
            None => Ok(()),
        }
    }

    /// Reports queued for the main agent, oldest first (drained).
    pub fn take_main_reports(&self) -> Vec<(String, String)> {
        std::mem::take(&mut *self.main_reports.lock().unwrap())
    }

    #[allow(clippy::too_many_arguments)]
    fn enqueue(
        &self,
        name: &str,
        model_override: Option<&str>,
        msg: CrewMsg,
        progress: Option<(EventSender, String)>,
        cancel: Option<CancellationToken>,
        report_to_main: bool,
        lent: Option<Arc<WriteGate>>,
    ) -> Result<(), String> {
        let (inbox, lent_inbox, shared) = self.ensure_member(name, model_override)?;
        let job = Box::new(Job {
            msg,
            progress,
            cancel,
            report_to_main,
            generation: shared.generation.load(Ordering::SeqCst),
            lent,
        });
        shared.queued.fetch_add(1, Ordering::SeqCst);
        if !matches!(*shared.status.borrow(), MemberStatus::Idle) {
            shared.republish();
        }
        let sent = if job.lent.is_some() {
            lent_inbox.send(job).is_ok()
        } else {
            inbox.send(Envelope::Job(job)).is_ok()
        };
        if sent {
            Ok(())
        } else {
            Err(format!("crew member `{name}` stopped"))
        }
    }

    /// The live member for `name`, spawning on first use, after idle
    /// reaping, or when the pin/override names a different model (the old
    /// member hands its transcript to the new one, which carries a summary
    /// into its first message).
    fn ensure_member(
        &self,
        name: &str,
        model_override: Option<&str>,
    ) -> Result<MemberChannels, String> {
        let profile = self
            .config
            .agents
            .get(name)
            .ok_or_else(|| {
                format!(
                    "no crew member `{name}` — members: {}",
                    self.profiles().join(", ")
                )
            })?
            .clone();
        // Same priority as a one-off subagent on every message: pin, then
        // the call's override, then the profile. A different answer than the
        // running member's model respawns it.
        let pinned = self.pinned_model.lock().unwrap().clone();
        let main = self.main_model.lock().unwrap().clone();
        let mut resolved = resolve_subagent_model(
            &self.config,
            pinned.as_deref(),
            model_override,
            profile.pinned_model(&self.config).unwrap_or(&main),
        )
        .map_err(|e| format!("cannot start agent `{name}`: {e}"))?;
        let wanted_key = format!("{}/{}", resolved.model.provider, resolved.model.model);
        let mut members = self.members.lock().unwrap();
        if let Some(handle) = members.get(name)
            && !handle.inbox.is_closed()
            && handle.model_key == wanted_key
        {
            return Ok((
                handle.inbox.clone(),
                handle.lent.clone(),
                Arc::clone(&handle.shared),
            ));
        }
        let old = members.remove(name);
        let reaped = old.as_ref().is_some_and(|h| h.inbox.is_closed());
        if let Some(provider) = &self.provider_override {
            resolved.provider = Arc::clone(provider);
        }
        let model_key = wanted_key;
        let model_tag = resolved.model.model.clone();
        let params = provider_factory::gen_params(&self.config, &resolved.model, resolved.is_local);
        let sub_ref = model_ref_of(&resolved, &params);
        let summarizer = (
            Arc::clone(&resolved.provider),
            resolved.model.model.clone(),
            params.clone(),
        );
        let (tx, rx) = broadcast::channel::<AgentEvent>(1024);
        let agent = build_subagent(
            &self.config,
            &self.permissions,
            name,
            &profile,
            resolved,
            params,
            &self.cwd,
            1,
            tx,
            Arc::clone(&self.router),
            self.scheduler.as_ref(),
        );
        let (status_tx, _) = watch::channel(MemberStatus::Idle);
        let shared = Arc::new(MemberShared {
            name: name.to_string(),
            status: status_tx,
            queued: AtomicU32::new(0),
            tokens: AtomicU64::new(
                old.as_ref()
                    .map_or(0, |h| h.shared.tokens.load(Ordering::SeqCst)),
            ),
            generation: AtomicU64::new(0),
            in_turn: AtomicBool::new(false),
            sink: Mutex::new(None),
            frontend: self.events.clone(),
        });
        // A model change: the old member hands its transcript over once
        // its current job ends.
        let carry = old.filter(|h| !h.inbox.is_closed()).and_then(|h| {
            let (htx, hrx) = oneshot::channel();
            h.inbox.send(Envelope::Handover(htx)).ok().map(|()| hrx)
        });
        let (inbox_tx, inbox_rx) = mpsc::unbounded_channel();
        let (lent_tx, lent_rx) = mpsc::unbounded_channel();
        let interrupter = agent.interrupter();
        tokio::spawn(relay_member_events(rx, Arc::clone(&shared)));
        tokio::spawn(member_loop(
            agent,
            inbox_rx,
            lent_rx,
            MemberRun {
                shared: Arc::clone(&shared),
                frontend: self.events.clone(),
                max_idle: self.max_idle,
                writes: profile_writes(&profile),
                write_gate: Arc::clone(&self.write_gate),
                scheduler: self.scheduler.clone(),
                sub_ref,
                config: Arc::clone(&self.config),
                main_model: Arc::clone(&self.main_model),
                main_reports: Arc::clone(&self.main_reports),
                carry,
                summarizer,
            },
        ));
        self.events.send(AgentEvent::Crew(CrewEvent::MemberSpawned {
            name: name.to_string(),
            model: model_tag,
        }));
        if reaped {
            self.events.send(AgentEvent::Notice {
                message: format!(
                    "{name} starts fresh: its earlier context was dropped after {} idle",
                    crate::interval::display(self.max_idle)
                ),
            });
        }
        members.insert(
            name.to_string(),
            MemberHandle {
                inbox: inbox_tx.clone(),
                lent: lent_tx.clone(),
                model_key,
                interrupter,
                shared: Arc::clone(&shared),
            },
        );
        Ok((inbox_tx, lent_tx, shared))
    }
}

/// What a member's run loop needs besides its agent and inbox.
struct MemberRun {
    shared: Arc<MemberShared>,
    frontend: EventSender,
    max_idle: Duration,
    writes: bool,
    write_gate: Arc<WriteGate>,
    scheduler: Option<Arc<Scheduler>>,
    sub_ref: crate::scheduler::ModelRef,
    config: Arc<Config>,
    main_model: Arc<std::sync::Mutex<String>>,
    main_reports: Arc<Mutex<Vec<(String, String)>>>,
    /// The predecessor's transcript (model change), summarized into the
    /// first job.
    carry: Option<oneshot::Receiver<Vec<rocinante_providers::Message>>>,
    summarizer: (
        Arc<dyn rocinante_providers::Provider>,
        String,
        rocinante_providers::GenParams,
    ),
}

/// A member's life: take jobs in order, one turn each, until the inbox
/// closes, a handover is requested, or it idles past `max_idle`. Jobs lent
/// the write gate's hold come first.
async fn member_loop(
    mut agent: Agent,
    mut inbox: mpsc::UnboundedReceiver<Envelope>,
    mut lent: mpsc::UnboundedReceiver<Box<Job>>,
    mut ctx: MemberRun,
) {
    let name = ctx.shared.name.clone();
    loop {
        let envelope = tokio::select! {
            biased;
            Some(job) = lent.recv() => Some(Envelope::Job(job)),
            e = inbox.recv() => e,
            () = tokio::time::sleep(ctx.max_idle) => {
                let reason = format!(
                    "context dropped after {} idle",
                    crate::interval::display(ctx.max_idle)
                );
                ctx.frontend.send(AgentEvent::Crew(CrewEvent::MemberDropped {
                    name: name.clone(),
                    reason,
                }));
                break;
            }
        };
        let job = match envelope {
            None => break,
            Some(Envelope::Handover(tx)) => {
                let _ = tx.send(agent.messages().to_vec());
                ctx.frontend
                    .send(AgentEvent::Crew(CrewEvent::MemberDropped {
                        name: name.clone(),
                        reason: "model changed".into(),
                    }));
                break;
            }
            Some(Envelope::Job(job)) => *job,
        };
        let Some(job) = pick_up(&ctx, job) else {
            continue;
        };
        // A writer holds the write gate for its whole job.
        let hold = if !ctx.writes {
            None
        } else if let Some(gate) = job.lent.clone() {
            hold_gate(&gate, &ctx, &job).await
        } else {
            // While this waits for the shared gate, a job lent its holder's
            // hold runs first: the holder is waiting for that job, and so
            // would never let go.
            loop {
                let first = tokio::select! {
                    biased;
                    Some(first) = lent.recv() => first,
                    hold = hold_gate(&ctx.write_gate, &ctx, &job) => break hold,
                };
                if let Some(first) = pick_up(&ctx, *first) {
                    let gate = first.lent.clone().unwrap_or_else(WriteGate::new);
                    let hold = hold_gate(&gate, &ctx, &first).await;
                    run_picked(&mut agent, &mut ctx, first, hold).await;
                }
            }
        };
        run_picked(&mut agent, &mut ctx, job, hold).await;
    }
}

/// Count a job off the queue; None when it was stopped or cancelled while
/// it waited (its sender hears so).
fn pick_up(ctx: &MemberRun, job: Job) -> Option<Job> {
    let _ = ctx
        .shared
        .queued
        .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
            Some(n.saturating_sub(1))
        });
    if job_dropped(ctx, &job) {
        if let Some(tx) = job.msg.reply {
            let _ = tx.send(Err("subagent cancelled".into()));
        }
        ctx.shared.republish();
        return None;
    }
    Some(job)
}

/// `!stop` since the job was queued, or its delegating turn cancelled.
fn job_dropped(ctx: &MemberRun, job: &Job) -> bool {
    job.generation < ctx.shared.generation.load(Ordering::SeqCst)
        || job.cancel.as_ref().is_some_and(|c| c.is_cancelled())
}

/// Wait for `gate` for `job`, showing whom the member waits for (roster
/// and task card); None if the job is stopped or cancelled meanwhile.
async fn hold_gate(gate: &Arc<WriteGate>, ctx: &MemberRun, job: &Job) -> Option<WriteHold> {
    let shared = &ctx.shared;
    let wait = gate.hold(&shared.name, |holder| {
        shared.set_status(MemberStatus::WaitingWrite {
            holder: holder.to_string(),
        });
        if let Some((events, tag)) = &job.progress {
            events.send(AgentEvent::ToolProgress {
                call_id: tag.clone(),
                chunk: write_wait_text(holder),
            });
        }
    });
    tokio::pin!(wait);
    // `!stop` bumps a counter rather than signalling: look every so often.
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    loop {
        tokio::select! {
            hold = &mut wait => return Some(hold),
            _ = tick.tick() => {
                if job_dropped(ctx, job) {
                    return None;
                }
            }
        }
    }
}

/// Run a picked-up job under `hold` (a writer's), reply, and settle the
/// status. A writer with no hold was stopped while it waited.
async fn run_picked(agent: &mut Agent, ctx: &mut MemberRun, mut job: Job, hold: Option<WriteHold>) {
    let name = ctx.shared.name.clone();
    if ctx.writes && hold.is_none() {
        if let Some(tx) = job.msg.reply {
            let _ = tx.send(Err("subagent cancelled".into()));
        }
        let queued = ctx.shared.queued.load(Ordering::SeqCst);
        ctx.shared.set_status(if queued > 0 {
            MemberStatus::Queued(queued)
        } else {
            MemberStatus::Idle
        });
        return;
    }
    if let Some(rx) = ctx.carry.take()
        && let Some(summary) = carried_summary(rx, ctx).await
    {
        job.msg.text = format!(
            "Context carried over from your earlier work this session (summarized):\n{summary}\n\n---\n\n{}",
            job.msg.text
        );
    }
    let result = run_job(agent, ctx, &job.msg.text, job.progress, job.cancel.as_ref()).await;
    drop(hold);
    let reply = match &result {
        Ok(t) => t.clone(),
        Err(e) => format!("(failed: {e})"),
    };
    let to = if job.report_to_main {
        if result.is_ok() {
            ctx.main_reports
                .lock()
                .unwrap()
                .push((name.clone(), reply.clone()));
        }
        Addr::Main
    } else {
        job.msg.from.clone()
    };
    ctx.frontend.send(AgentEvent::Crew(CrewEvent::Message {
        from: Addr::Member(name.clone()),
        to,
        text: reply,
        thread: job.msg.thread,
    }));
    if let Some(tx) = job.msg.reply {
        let _ = tx.send(result);
    }
    let queued = ctx.shared.queued.load(Ordering::SeqCst);
    ctx.shared.set_status(if queued > 0 {
        MemberStatus::Queued(queued)
    } else {
        MemberStatus::Idle
    });
}

/// Summarize a predecessor's transcript with this member's model; the
/// plain digest stands in when the summary call fails.
async fn carried_summary(
    rx: oneshot::Receiver<Vec<rocinante_providers::Message>>,
    ctx: &MemberRun,
) -> Option<String> {
    let messages = tokio::time::timeout(Duration::from_secs(600), rx)
        .await
        .ok()?
        .ok()?;
    let digest = transcript_digest(&messages);
    if digest.trim().is_empty() {
        return None;
    }
    let goal = messages
        .iter()
        .find(|m| m.role == rocinante_providers::Role::User)
        .map(|m| m.content.clone())
        .unwrap_or_default();
    let (provider, model, params) = ctx.summarizer.clone();
    let prompt = crate::context::ContextManager::summarize_prompt(&goal, &digest);
    match crate::agent::one_shot_call(
        provider,
        model,
        params,
        "You summarize a subagent's work precisely. Keep exact paths, commands, findings.",
        &prompt,
        ctx.scheduler.as_ref(),
    )
    .await
    {
        Ok(out) if !out.text.trim().is_empty() => Some(out.text),
        _ => Some(digest),
    }
}

/// One turn for one job, holding the residency gate it needs (the write
/// gate is the caller's).
async fn run_job(
    agent: &mut Agent,
    ctx: &MemberRun,
    text: &str,
    progress: Option<(EventSender, String)>,
    cancel: Option<&CancellationToken>,
) -> Result<String, String> {
    let residency = match &ctx.scheduler {
        Some(s) => {
            let main = main_model_ref(&ctx.config, s, &ctx.main_model);
            s.residency(main.as_ref(), &ctx.sub_ref).await
        }
        None => None,
    };
    agent.set_keep_alive(
        residency
            .as_ref()
            .is_some_and(|r| r.evict)
            .then(|| "0".to_string()),
    );
    *ctx.shared.sink.lock().unwrap() = progress;
    ctx.shared.in_turn.store(true, Ordering::SeqCst);
    ctx.shared.set_status(MemberStatus::Working {
        step: "thinking".into(),
        since: Instant::now(),
    });
    let mut result = submit_cancellable(agent, text, cancel).await;
    if matches!(&result, Ok(t) if t.trim().is_empty()) {
        result = submit_cancellable(agent, EMPTY_REPORT_NUDGE, cancel).await;
    }
    ctx.shared.in_turn.store(false, Ordering::SeqCst);
    *ctx.shared.sink.lock().unwrap() = None;
    result
}

async fn submit_cancellable(
    agent: &mut Agent,
    text: &str,
    cancel: Option<&CancellationToken>,
) -> Result<String, String> {
    let interrupter = agent.interrupter();
    let watch_cancel = async {
        match cancel {
            Some(c) => c.cancelled().await,
            None => std::future::pending().await,
        }
    };
    let submit = agent.submit(text);
    tokio::pin!(submit);
    let result = tokio::select! {
        r = &mut submit => r,
        () = watch_cancel => {
            interrupter.interrupt();
            submit.await
        }
    };
    match result {
        Ok(turn) => Ok(turn.final_text),
        Err(e) => Err(e.to_string()),
    }
}

/// Turn a member's agent events into status updates, token totals, task-card
/// progress, and bubbled permission asks.
async fn relay_member_events(mut rx: broadcast::Receiver<AgentEvent>, shared: Arc<MemberShared>) {
    loop {
        let event = match rx.recv().await {
            Ok(e) => e,
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(broadcast::error::RecvError::Closed) => break,
        };
        let sink = shared.sink.lock().unwrap().clone();
        if let Some((events, tag)) = &sink {
            relay_progress(events, tag, &event);
        }
        let in_turn = shared.in_turn.load(Ordering::SeqCst);
        match event {
            AgentEvent::ToolCallStarted { summary, .. } if in_turn => {
                shared.set_status(MemberStatus::Working {
                    step: summary,
                    since: Instant::now(),
                });
            }
            AgentEvent::ToolProgress { call_id, .. } if in_turn && call_id == SLOT_WAIT_TAG => {
                shared.set_status(MemberStatus::WaitingSlot);
            }
            AgentEvent::PermissionRequested {
                request_id,
                summary,
                tool_name,
                detail,
            } => {
                if in_turn {
                    shared.set_status(MemberStatus::WaitingPermission);
                }
                shared.frontend.send(AgentEvent::PermissionRequested {
                    request_id,
                    summary: format!("[{}] {summary}", shared.name),
                    tool_name,
                    detail,
                });
            }
            AgentEvent::DraftText { .. } | AgentEvent::AssistantText { .. } if in_turn => {
                if !matches!(*shared.status.borrow(), MemberStatus::Working { .. }) {
                    shared.set_status(MemberStatus::Working {
                        step: "writing".into(),
                        since: Instant::now(),
                    });
                }
            }
            AgentEvent::Usage(u) => {
                let total = shared
                    .tokens
                    .fetch_add(u.prompt_tokens + u.completion_tokens, Ordering::SeqCst)
                    + u.prompt_tokens
                    + u.completion_tokens;
                shared.frontend.send(AgentEvent::Crew(CrewEvent::Tokens {
                    name: shared.name.clone(),
                    total,
                }));
            }
            _ => {}
        }
    }
}

/// A compact view of a member's transcript to seed its successor.
fn transcript_digest(messages: &[rocinante_providers::Message]) -> String {
    use rocinante_providers::Role;
    let mut out = String::new();
    for m in messages.iter().filter(|m| m.role != Role::System) {
        let who = match m.role {
            Role::User => "task",
            Role::Assistant if !m.content.trim().is_empty() => "you",
            _ => continue,
        };
        let text: String = m.content.trim().chars().take(600).collect();
        out.push_str(&format!("[{who}] {text}\n"));
    }
    // Keep the most recent part when long.
    let chars: Vec<char> = out.chars().collect();
    if chars.len() > 4_000 {
        chars[chars.len() - 4_000..].iter().collect()
    } else {
        out
    }
}

/// Human-readable status for `@name status` and the REPL.
pub fn describe_status(status: &MemberStatus) -> String {
    match status {
        MemberStatus::Idle => "idle".into(),
        MemberStatus::Working { step, since } => {
            format!("working: {step} ({}s)", since.elapsed().as_secs())
        }
        MemberStatus::WaitingPermission => "waiting for your permission".into(),
        MemberStatus::Queued(n) => format!("{n} message(s) queued"),
        MemberStatus::WaitingSlot => "waiting for a model slot".into(),
        MemberStatus::WaitingWrite { holder } => {
            format!("waits for {holder} to finish changing files")
        }
    }
}

/// Prefix the main agent's next input with crew reports, if any.
pub fn with_reports(reports: Vec<(String, String)>, input: &str) -> String {
    if reports.is_empty() {
        return input.to_string();
    }
    let mut out = String::from(
        "[Crew reports since your last turn, from side conversations the user had with crew members]\n",
    );
    for (name, text) in reports {
        out.push_str(&format!("- {name}: {}\n", text.trim()));
    }
    out.push('\n');
    out.push_str(input);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use rocinante_providers::{
        Capabilities, ChatDelta, ChatRequest, ChatStream, Message, Provider, ProviderError, Role,
        StopReason, ToolSchema,
    };

    /// Replies "<n> asks; last: <text>" after `delay`: the count shows
    /// whether context persisted.
    struct Counting {
        delay: Duration,
    }

    #[async_trait]
    impl Provider for Counting {
        fn id(&self) -> &str {
            "mock"
        }
        fn caps(&self) -> Capabilities {
            Capabilities {
                native_tools: true,
                structured_output: false,
                is_local: false,
            }
        }
        async fn chat(&self, req: ChatRequest) -> Result<ChatStream, ProviderError> {
            tokio::time::sleep(self.delay).await;
            let asks: Vec<&Message> = req
                .messages
                .iter()
                .filter(|m| m.role == Role::User)
                .collect();
            let reply = format!(
                "{} asks; last: {}",
                asks.len(),
                asks.last().map(|m| m.content.as_str()).unwrap_or("")
            );
            Ok(Box::pin(futures::stream::iter(vec![
                Ok(ChatDelta::Text(reply)),
                Ok(ChatDelta::Done(StopReason::EndTurn)),
            ])))
        }
        fn count_tokens(&self, _m: &[Message], _t: &[ToolSchema]) -> usize {
            1
        }
    }

    fn manager(
        delay: Duration,
        max_idle: Duration,
    ) -> (Arc<CrewManager>, broadcast::Receiver<AgentEvent>) {
        let config = Arc::new(
            crate::config::load_from(
                std::path::Path::new("/nonexistent/a.toml"),
                std::path::Path::new("/nonexistent/b.toml"),
            )
            .unwrap(),
        );
        let (tx, rx) = broadcast::channel(1024);
        let manager = CrewManager {
            permissions: Arc::new(PermissionEngine::from_config(&Default::default())),
            scheduler: None,
            router: Arc::new(ReplyRouter::default()),
            events: EventSender::new(tx),
            cwd: std::env::temp_dir(),
            max_idle,
            pinned_model: Arc::new(std::sync::Mutex::new(None)),
            main_model: Arc::new(std::sync::Mutex::new("mock".into())),
            write_gate: WriteGate::new(),
            members: Mutex::new(HashMap::new()),
            main_reports: Arc::new(Mutex::new(Vec::new())),
            provider_override: Some(Arc::new(Counting { delay })),
            config,
        };
        (Arc::new(manager), rx)
    }

    /// Wait for the next crew reply from `name`.
    async fn reply_from(rx: &mut broadcast::Receiver<AgentEvent>, name: &str) -> (Addr, String) {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(AgentEvent::Crew(CrewEvent::Message { from, to, text, .. })) =
                    rx.recv().await
                    && from == Addr::Member(name.into())
                {
                    return (to, text);
                }
            }
        })
        .await
        .expect("a reply")
    }

    const LONG: Duration = Duration::from_secs(3600);

    #[tokio::test]
    async fn spawns_on_first_message_and_replies_to_the_user() {
        let (crew, mut rx) = manager(Duration::ZERO, LONG);
        assert!(crew.status("naomi").is_none(), "not started yet");
        crew.send_from_user("naomi", "what are you working on?")
            .unwrap();
        let (to, text) = reply_from(&mut rx, "naomi").await;
        assert_eq!(to, Addr::User);
        assert_eq!(text, "1 asks; last: what are you working on?");
        assert!(crew.status("naomi").is_some());
        assert!(crew.status_line("naomi").starts_with("naomi: "));
    }

    #[tokio::test]
    async fn context_persists_across_delegations() {
        let (crew, _rx) = manager(Duration::ZERO, LONG);
        let ask = |p: &'static str| {
            let crew = Arc::clone(&crew);
            async move {
                let (tx, _) = broadcast::channel(16);
                crew.ask_from_main(
                    "naomi",
                    None,
                    p,
                    EventSender::new(tx),
                    "task[naomi]".into(),
                    CancellationToken::new(),
                    None,
                )
                .await
            }
        };
        assert_eq!(
            ask("find the parser").await.unwrap(),
            "1 asks; last: find the parser"
        );
        assert_eq!(
            ask("and its tests").await.unwrap(),
            "2 asks; last: and its tests",
            "second task sees the first"
        );
    }

    /// Poll until `name`'s status is `want`.
    async fn status_becomes(crew: &CrewManager, name: &str, want: MemberStatus) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while crew.status(name).map(|(s, _)| s) != Some(want.clone()) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{name} never became {want:?}: {:?}", crew.status(name)));
    }

    #[tokio::test]
    async fn a_delegation_from_the_gate_holder_runs_ahead_of_a_member_waiting_for_it() {
        let (crew, mut rx) = manager(Duration::ZERO, LONG);
        // The main agent is mid-edit: it holds the write gate.
        let main = crew.write_gate().try_hold("main").unwrap();
        // The user's own message to camina (who edits) waits for main.
        crew.send_from_user("camina", "tidy the parser").unwrap();
        let waiting = MemberStatus::WaitingWrite {
            holder: "main".into(),
        };
        status_becomes(&crew, "camina", waiting.clone()).await;
        assert_eq!(
            crew.status_line("camina"),
            "camina: waits for main to finish changing files"
        );
        // Main delegates to camina under its hold: that runs now. Queued
        // behind the user's message, it would wait for main, and main for it.
        let (tx, _) = broadcast::channel(16);
        let reply = tokio::time::timeout(
            Duration::from_secs(5),
            crew.ask_from_main(
                "camina",
                None,
                "add a test",
                EventSender::new(tx),
                "task[camina]".into(),
                CancellationToken::new(),
                Some(main.delegates()),
            ),
        )
        .await
        .expect("no deadlock")
        .unwrap();
        assert_eq!(reply, "1 asks; last: add a test");
        status_becomes(&crew, "camina", waiting).await;
        drop(main);
        let users = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let (to, text) = reply_from(&mut rx, "camina").await;
                if to == Addr::User {
                    return text;
                }
            }
        })
        .await
        .expect("the user's message runs once main is done");
        assert_eq!(users, "2 asks; last: tidy the parser");
    }

    #[tokio::test]
    async fn a_member_waiting_for_the_write_gate_can_be_stopped() {
        let (crew, mut rx) = manager(Duration::ZERO, LONG);
        let main = crew.write_gate().try_hold("main").unwrap();
        crew.send_from_user("camina", "tidy the parser").unwrap();
        status_becomes(
            &crew,
            "camina",
            MemberStatus::WaitingWrite {
                holder: "main".into(),
            },
        )
        .await;
        crew.stop("camina");
        status_becomes(&crew, "camina", MemberStatus::Idle).await;
        drop(main);
        // Nothing ran: the next message is the first camina answers.
        crew.send_from_user("camina", "now this").unwrap();
        let (_, text) = reply_from(&mut rx, "camina").await;
        assert_eq!(text, "1 asks; last: now this");
    }

    #[tokio::test]
    async fn messages_queue_while_a_member_works() {
        let (crew, mut rx) = manager(Duration::from_millis(150), LONG);
        crew.send_from_user("holden", "first").unwrap();
        crew.send_from_user("holden", "second").unwrap();
        let (_, a) = reply_from(&mut rx, "holden").await;
        let (_, b) = reply_from(&mut rx, "holden").await;
        assert_eq!(a, "1 asks; last: first");
        assert_eq!(b, "2 asks; last: second", "in order, one turn at a time");
    }

    #[tokio::test]
    async fn stop_interrupts_and_drops_the_queue() {
        let (crew, mut rx) = manager(Duration::from_secs(30), LONG);
        crew.send_from_user("amos", "long job").unwrap();
        let (tx, _) = broadcast::channel(16);
        let queued = {
            let crew = Arc::clone(&crew);
            tokio::spawn(async move {
                crew.ask_from_main(
                    "amos",
                    None,
                    "queued task",
                    EventSender::new(tx),
                    "task[amos]".into(),
                    CancellationToken::new(),
                    None,
                )
                .await
            })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(crew.stop("amos").contains("stopped"));
        let (_, text) = reply_from(&mut rx, "amos").await;
        assert!(text.contains("failed"), "interrupted turn: {text}");
        let queued = tokio::time::timeout(Duration::from_secs(5), queued)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(queued, Err("subagent cancelled".into()), "queue cleared");
    }

    #[tokio::test]
    async fn idle_members_are_reaped_and_respawn_fresh() {
        let (crew, mut rx) = manager(Duration::ZERO, Duration::from_millis(200));
        crew.send_from_user("bobbie", "one").unwrap();
        reply_from(&mut rx, "bobbie").await;
        let dropped = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(AgentEvent::Crew(CrewEvent::MemberDropped { name, reason })) =
                    rx.recv().await
                    && name == "bobbie"
                {
                    return reason;
                }
            }
        })
        .await
        .unwrap();
        assert!(dropped.contains("idle"));
        tokio::time::sleep(Duration::from_millis(50)).await;
        crew.send_from_user("bobbie", "two").unwrap();
        let (_, text) = reply_from(&mut rx, "bobbie").await;
        assert_eq!(text, "1 asks; last: two", "fresh context after reaping");
    }

    #[tokio::test]
    async fn a_different_model_respawns_with_carried_context() {
        let (crew, mut rx) = manager(Duration::ZERO, LONG);
        let ask = |model: Option<&'static str>, p: &'static str| {
            let crew = Arc::clone(&crew);
            async move {
                let (tx, _) = broadcast::channel(16);
                crew.ask_from_main(
                    "naomi",
                    model,
                    p,
                    EventSender::new(tx),
                    "task[naomi]".into(),
                    CancellationToken::new(),
                    None,
                )
                .await
                .unwrap()
            }
        };
        assert_eq!(ask(Some("qwen3:8b"), "first").await, "1 asks; last: first");
        // No override now: the profile model, not the override, is wanted.
        let second = ask(None, "second").await;
        assert!(
            second.starts_with("1 asks; last: Context carried over"),
            "fresh member seeded with a summary: {second}"
        );
        assert!(second.ends_with("second"));
        // Same model again: the member is reused.
        assert_eq!(ask(None, "third").await.split(';').next(), Some("2 asks"));
        let mut spawned = 0;
        while let Ok(ev) = rx.try_recv() {
            if matches!(ev, AgentEvent::Crew(CrewEvent::MemberSpawned { .. })) {
                spawned += 1;
            }
        }
        assert_eq!(spawned, 2);
    }

    #[tokio::test]
    async fn reports_reach_the_main_agent() {
        let (crew, mut rx) = manager(Duration::ZERO, LONG);
        crew.request_report("miller").unwrap();
        let (to, _) = reply_from(&mut rx, "miller").await;
        assert_eq!(to, Addr::Main);
        let reports = crew.take_main_reports();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].0, "miller");
        assert!(crew.take_main_reports().is_empty(), "drained");
        let input = with_reports(reports, "next question");
        assert!(input.starts_with("[Crew reports"));
        assert!(input.contains("- miller: ") && input.ends_with("next question"));
        assert_eq!(with_reports(vec![], "plain"), "plain");
    }

    #[test]
    fn unknown_member_lists_the_crew() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let (crew, _rx) = manager(Duration::ZERO, LONG);
            let err = crew.send_from_user("julie", "hi").unwrap_err();
            assert!(
                err.contains("no crew member `julie`") && err.contains("naomi"),
                "{err}"
            );
        });
    }
}
