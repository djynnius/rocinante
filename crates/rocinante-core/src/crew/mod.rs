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

mod copy;
mod merge;
pub(crate) mod own_copy;

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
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
use crate::config::{ASHFORD, AgentProfileConfig, Config};
use crate::loops::LoopManager;
use crate::permissions::PermissionEngine;
use crate::provider_factory;
use crate::scheduler::Scheduler;
use own_copy::Copies;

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
    /// One run of a loop: its keeper takes the reply and says what of it
    /// is worth showing.
    run: Option<LoopRun>,
}

/// How a loop's run starts.
#[derive(Default)]
pub(crate) struct LoopRun {
    /// On an empty context, so the work is done again instead of answered
    /// from the last run's results.
    pub fresh: bool,
    /// Where the message holds outside content from.
    pub read: Option<String>,
}

/// The profile a member is built from: `ashford#2`, the ashford who keeps
/// loop 2, is an ashford.
fn profile_name(name: &str) -> &str {
    match name.split_once('#') {
        Some((base, _)) if base == ASHFORD => base,
        _ => name,
    }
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
    /// The member's copy and the project, once it has worked in a copy
    /// (the copy's folder is the same for every job): what it shows names
    /// the project's files.
    shown_as: Mutex<Option<(PathBuf, PathBuf)>>,
    /// Where the member read outside content, when it is read-only (its
    /// agent's own record): its replies to the main agent are fenced.
    outside: Arc<Mutex<Option<String>>>,
    /// Removed: what is left of its last turn shows nowhere.
    gone: AtomicBool,
    frontend: EventSender,
}

impl MemberShared {
    fn set_status(&self, status: MemberStatus) {
        self.status.send_replace(status.clone());
        if self.gone.load(Ordering::SeqCst) {
            return;
        }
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
    /// Where writers' own copies of the project go (`[crew] copies`).
    copies: Option<Arc<Copies>>,
    members: Mutex<HashMap<String, MemberHandle>>,
    /// Reports waiting for the main agent's next turn: (member, text).
    main_reports: Arc<Mutex<Vec<CrewReport>>>,
    /// The user's loops: ashford's tools and instructions come from here.
    loops: OnceLock<Weak<LoopManager>>,
    /// The end of the main conversation, so a loop started in the middle of
    /// it knows what "the build" is.
    talk: Mutex<VecDeque<(Addr, String)>>,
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
        let copies = config.crew.copies.then(Copies::in_home).flatten();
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
            copies,
            members: Mutex::new(HashMap::new()),
            main_reports: Arc::new(Mutex::new(Vec::new())),
            loops: OnceLock::new(),
            talk: Mutex::new(VecDeque::new()),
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
        let permissions = Arc::new(PermissionEngine::from_config(&Default::default()));
        Self::sending_to(config, provider, events, permissions, std::env::temp_dir())
    }

    /// [`Self::on_provider`], with its events, permissions and folder.
    #[cfg(test)]
    pub(crate) fn sending_to(
        config: Arc<Config>,
        provider: Arc<dyn rocinante_providers::Provider>,
        events: broadcast::Sender<AgentEvent>,
        permissions: Arc<PermissionEngine>,
        cwd: PathBuf,
    ) -> Arc<Self> {
        Arc::new(Self {
            config,
            permissions,
            scheduler: None,
            router: Arc::new(ReplyRouter::default()),
            events: EventSender::new(events),
            cwd,
            max_idle: Duration::from_secs(3600),
            pinned_model: Arc::new(std::sync::Mutex::new(None)),
            main_model: Arc::new(std::sync::Mutex::new("mock".into())),
            write_gate: WriteGate::new(),
            copies: None,
            members: Mutex::new(HashMap::new()),
            main_reports: Arc::new(Mutex::new(Vec::new())),
            loops: OnceLock::new(),
            talk: Mutex::new(VecDeque::new()),
            provider_override: Some(provider),
        })
    }

    /// The worktree write gate, shared with the main agent and the
    /// ephemeral `task` path.
    pub fn write_gate(&self) -> Arc<WriteGate> {
        Arc::clone(&self.write_gate)
    }

    pub(crate) fn set_loops(&self, loops: Weak<LoopManager>) {
        let _ = self.loops.set(loops);
    }

    /// Remember the end of the main conversation (see [`Self::recent_talk`]).
    pub(crate) fn note_talk(&self, who: &Addr, text: &str) {
        const KEEP: usize = 4;
        const MAX_CHARS: usize = 500;
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        let mut short: String = text.chars().take(MAX_CHARS).collect();
        if short.len() < text.len() {
            short.push('…');
        }
        let mut talk = self.talk.lock().unwrap();
        talk.push_back((who.clone(), short));
        while talk.len() > KEEP {
            talk.pop_front();
        }
    }

    /// `/clear`: the conversation is gone.
    pub(crate) fn forget_talk(&self) {
        self.talk.lock().unwrap().clear();
    }

    /// The last few messages between the user and the main agent.
    pub(crate) fn recent_talk(&self) -> String {
        let talk = self.talk.lock().unwrap();
        talk.iter()
            .map(|(who, text)| match who {
                Addr::User => format!("User: {text}"),
                _ => format!("Main agent: {text}"),
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The profile member `name` is built from.
    fn profile_of(&self, name: &str) -> Option<AgentProfileConfig> {
        let name = profile_name(name);
        // Loops need ashford even with the built-in crew switched off.
        self.config
            .agents
            .get(name)
            .cloned()
            .or_else(|| (name == ASHFORD).then(crate::config::ashford))
    }

    /// The `decide` tool, so fred settles lines a member's copy and the
    /// project both changed. Without it the member redoes those itself.
    pub fn set_decider(&self, decider: &Arc<crate::agent::decide::DecideTool>) {
        if let Some(copies) = &self.copies {
            copies.set_decider(decider);
        }
    }

    /// Where writers' own copies go, for one-off subagents to share.
    pub(crate) fn copies(&self) -> Option<Arc<Copies>> {
        self.copies.clone()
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
        self.events.send(AgentEvent::Crew(CrewEvent::Message {
            from: Addr::User,
            to: Addr::Member(name.to_string()),
            text: text.to_string(),
            thread: Uuid::new_v4(),
        }));
        self.send_unshown(name, text)
    }

    /// [`Self::send_from_user`] without the message showing: it is
    /// Rocinante's wording of what the user asked for.
    pub(crate) fn send_unshown(&self, name: &str, text: &str) -> Result<(), String> {
        self.enqueue(
            name,
            None,
            CrewMsg {
                id: Uuid::new_v4(),
                from: Addr::User,
                text: text.to_string(),
                thread: Uuid::new_v4(),
                reply: None,
            },
            None,
            None,
            false,
            None,
            None,
        )
    }

    /// One run of the loop `name` keeps: its reply, which shows nowhere.
    pub(crate) async fn run_loop(
        &self,
        name: &str,
        run: LoopRun,
        prompt: &str,
        cancel: CancellationToken,
    ) -> Result<String, String> {
        self.size_member(name, None).await?;
        let (tx, rx) = oneshot::channel();
        self.enqueue(
            name,
            None,
            CrewMsg {
                id: Uuid::new_v4(),
                from: Addr::User,
                text: prompt.to_string(),
                thread: Uuid::new_v4(),
                reply: Some(tx),
            },
            None,
            Some(cancel),
            false,
            None,
            Some(run),
        )?;
        rx.await.unwrap_or_else(|_| Err("subagent stopped".into()))
    }

    /// End member `name` for good: its turn, its queue and its context.
    pub(crate) fn remove(&self, name: &str) {
        self.stop(name);
        let handle = self.members.lock().unwrap().remove(name);
        if let Some(handle) = handle {
            handle.shared.gone.store(true, Ordering::SeqCst);
            self.events
                .send(AgentEvent::Crew(CrewEvent::MemberRemoved(name.to_string())));
        }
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
            None,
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
        let Some(profile) = self.profile_of(name) else {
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
    pub fn take_main_reports(&self) -> Vec<CrewReport> {
        std::mem::take(&mut *self.main_reports.lock().unwrap())
    }

    /// Where member `name` read outside content, when it is read-only and
    /// has: what it tells the main agent is fenced.
    pub(crate) fn outside_of(&self, name: &str) -> Option<String> {
        self.read_by(name)
            .map(|source| format!("{name}, who read {source}"))
    }

    /// Where member `name` read outside content, by its own record.
    pub(crate) fn read_by(&self, name: &str) -> Option<String> {
        let members = self.members.lock().unwrap();
        members.get(name)?.shared.outside.lock().unwrap().clone()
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
        run: Option<LoopRun>,
    ) -> Result<(), String> {
        let (inbox, lent_inbox, shared) = self.ensure_member(name, model_override)?;
        let job = Box::new(Job {
            msg,
            progress,
            cancel,
            report_to_main,
            generation: shared.generation.load(Ordering::SeqCst),
            lent,
            run,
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
        let mut profile = self.profile_of(name).ok_or_else(|| {
            format!(
                "no crew member `{name}` — members: {}",
                self.profiles().join(", ")
            )
        })?;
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
        // Ashford keeps the loops, and each loop has an ashford of its own.
        let part = (profile_name(name) == ASHFORD)
            .then(|| self.loops.get().and_then(Weak::upgrade))
            .flatten()
            .map(|loops| loops.part_of(name));
        if let Some(part) = &part {
            let own = profile
                .system_prompt
                .take()
                .unwrap_or_else(|| format!("You are {ASHFORD}: {}.", profile.description));
            profile.system_prompt = Some(format!("{own}\n\n{}", part.prompt));
            // Setting loops up needs no edits, and the main agent may be
            // waiting for that with its write turn held.
            if name == ASHFORD {
                profile.tools.retain(|t| t != "edit" && t != "write");
            }
        }
        let (tx, rx) = broadcast::channel::<AgentEvent>(1024);
        let mut agent = build_subagent(
            &self.config,
            &self.permissions,
            profile_name(name),
            &profile,
            resolved,
            params,
            &self.cwd,
            1,
            tx,
            Arc::clone(&self.router),
            self.scheduler.as_ref(),
        );
        let beside = part.is_some();
        if let Some(part) = part {
            agent = agent
                .beside()
                .with_write_gate(Arc::clone(&self.write_gate), name)
                .with_tools(part.tools);
        }
        // A loop outlives any quiet spell between its runs.
        let max_idle = if name == profile_name(name) {
            self.max_idle
        } else {
            Duration::from_secs(365 * 24 * 3600)
        };
        let (status_tx, _) = watch::channel(MemberStatus::Idle);
        // A model change: what the old member read comes over in its
        // summary.
        let outside = agent.outside_record();
        if let Some(read) = old
            .as_ref()
            .and_then(|h| h.shared.outside.lock().unwrap().clone())
        {
            outside.lock().unwrap().get_or_insert(read);
        }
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
            shown_as: Mutex::new(None),
            outside,
            gone: AtomicBool::new(false),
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
                max_idle,
                // Beside the main agent: in the project itself, with only
                // edits taking the gate (`Agent::beside`).
                writes: profile_writes(&profile) && !beside,
                write_gate: Arc::clone(&self.write_gate),
                copies: self.copies.clone(),
                project: self.cwd.clone(),
                router: Arc::clone(&self.router),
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
    /// Where a writer's own copy goes; None takes turns in the project.
    copies: Option<Arc<Copies>>,
    /// The project folder.
    project: PathBuf,
    router: Arc<ReplyRouter>,
    scheduler: Option<Arc<Scheduler>>,
    sub_ref: crate::scheduler::ModelRef,
    config: Arc<Config>,
    main_model: Arc<std::sync::Mutex<String>>,
    main_reports: Arc<Mutex<Vec<CrewReport>>>,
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
        if ctx.writes && ctx.copies.as_ref().is_some_and(|c| c.on()) {
            let mut next = Some(job);
            while let Some(job) = next.take() {
                next = own_copy::run(&mut agent, &mut ctx, job, &mut lent).await;
            }
            continue;
        }
        take_turns(&mut agent, &mut ctx, job, &mut lent).await;
    }
}

/// A job in the project itself: a writer holds the write gate for the
/// whole job. While it waits for the shared gate, a job lent its holder's
/// hold runs first: the holder is waiting for that job, and so would never
/// let go.
async fn take_turns(
    agent: &mut Agent,
    ctx: &mut MemberRun,
    job: Job,
    lent: &mut mpsc::UnboundedReceiver<Box<Job>>,
) {
    agent.set_cwd(ctx.project.clone());
    let hold = if !ctx.writes {
        None
    } else if let Some(gate) = job.lent.clone() {
        hold_gate(&gate, ctx, &job).await
    } else {
        loop {
            let first = tokio::select! {
                biased;
                Some(first) = lent.recv() => first,
                hold = hold_gate(&ctx.write_gate, ctx, &job) => break hold,
            };
            if let Some(first) = pick_up(ctx, *first) {
                let gate = first.lent.clone().unwrap_or_else(WriteGate::new);
                let hold = hold_gate(&gate, ctx, &first).await;
                run_picked(agent, ctx, first, hold).await;
            }
        }
    };
    run_picked(agent, ctx, job, hold).await;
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
    if ctx.writes && hold.is_none() {
        dropped(ctx, job, "subagent cancelled");
        return;
    }
    let result = work_on(agent, ctx, &mut job).await;
    drop(hold);
    finish(ctx, job, result);
}

/// The job's turn; the first one after a model change starts from its
/// predecessor's summary.
async fn work_on(agent: &mut Agent, ctx: &mut MemberRun, job: &mut Job) -> Result<String, String> {
    // A run that starts afresh has no use for what an earlier model did.
    let fresh = job.run.as_ref().is_some_and(|run| run.fresh);
    if let Some(rx) = ctx.carry.take().filter(|_| !fresh)
        && let Some(summary) = carried_summary(rx, ctx).await
    {
        job.msg.text = format!(
            "Context carried over from your earlier work this session (summarized):\n{summary}\n\n---\n\n{}",
            job.msg.text
        );
    }
    if let Some(run) = &job.run {
        if run.fresh {
            agent.start_over();
        }
        if let Some(source) = &run.read {
            agent.hears_outside(source);
        }
    }
    run_job(
        agent,
        ctx,
        &job.msg.text,
        job.progress.clone(),
        job.cancel.as_ref(),
    )
    .await
}

/// Send the job's reply where it goes and settle the member's status.
fn finish(ctx: &MemberRun, job: Job, result: Result<String, String>) {
    if job.run.is_some() {
        if let Some(tx) = job.msg.reply {
            let _ = tx.send(result);
        }
        settle_status(ctx);
        return;
    }
    let name = ctx.shared.name.clone();
    let reply = match &result {
        Ok(t) => t.clone(),
        Err(e) => format!("(failed: {e})"),
    };
    let to = if job.report_to_main {
        if result.is_ok() {
            ctx.main_reports.lock().unwrap().push(CrewReport {
                name: name.clone(),
                text: reply.clone(),
                outside: ctx.shared.outside.lock().unwrap().clone(),
            });
        }
        Addr::Main
    } else {
        job.msg.from.clone()
    };
    ctx.frontend.send(AgentEvent::Crew(CrewEvent::Message {
        from: Addr::Member(name),
        to,
        text: reply,
        thread: job.msg.thread,
    }));
    if let Some(tx) = job.msg.reply {
        let _ = tx.send(result);
    }
    settle_status(ctx);
}

/// A job that ended before it ran: its sender hears `why`.
fn dropped(ctx: &MemberRun, job: Job, why: &str) {
    if let Some(tx) = job.msg.reply {
        let _ = tx.send(Err(why.to_string()));
    }
    settle_status(ctx);
}

/// Idle, or how many jobs wait.
fn settle_status(ctx: &MemberRun) {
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
        let shown_as = shared.shown_as.lock().unwrap().clone();
        let event = match &shown_as {
            Some((work, project)) => own_copy::in_project_terms(event, work, project),
            None => event,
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
/// A member's summary of a side conversation, for the main agent.
pub struct CrewReport {
    pub name: String,
    pub text: String,
    /// Where the member read outside content, when it had (it is
    /// read-only): the report is fenced as outside content.
    pub outside: Option<String>,
}

pub fn with_reports(reports: Vec<CrewReport>, input: &str) -> String {
    if reports.is_empty() {
        return input.to_string();
    }
    let mut out = String::from(
        "[Crew reports since your last turn, from side conversations the user had with crew members]\n",
    );
    for report in reports {
        let text = report.text.trim();
        match &report.outside {
            Some(source) => out.push_str(&format!(
                "- {}: {}\n",
                report.name,
                crate::outside::fence(&format!("{}, who read {source}", report.name), text)
            )),
            None => out.push_str(&format!("- {}: {text}\n", report.name)),
        }
    }
    out.push('\n');
    out.push_str(input);
    out
}

#[cfg(test)]
pub(crate) mod tests {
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
            copies: None,
            members: Mutex::new(HashMap::new()),
            main_reports: Arc::new(Mutex::new(Vec::new())),
            loops: OnceLock::new(),
            talk: Mutex::new(VecDeque::new()),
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

    /// Writes `notes.txt` with its first reply: the text after `write:` in
    /// the ask. Asked to make its change again, it edits instead, as
    /// `redo: old=>new` says. Then it says "done". Keeps every ask it got.
    #[derive(Default)]
    pub(crate) struct Writing {
        pub(crate) asks: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl Provider for Writing {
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
            let last = req.messages.last();
            let deltas = if last.is_some_and(|m| m.role == Role::Tool) {
                vec![
                    Ok(ChatDelta::Text("done".into())),
                    Ok(ChatDelta::Done(StopReason::EndTurn)),
                ]
            } else {
                let ask = last.map(|m| m.content.clone()).unwrap_or_default();
                self.asks.lock().unwrap().push(ask.clone());
                let job = req
                    .messages
                    .iter()
                    .rev()
                    .find(|m| m.role == Role::User && m.content.contains("write:"))
                    .map(|m| m.content.clone())
                    .unwrap_or_default();
                let after = |marker: &str| {
                    job.split(marker)
                        .nth(1)
                        .unwrap_or("")
                        .split('|')
                        .next()
                        .unwrap_or("")
                        .trim()
                        .replace("\\n", "\n")
                };
                let call = if ask.contains("Make these changes of yours again") {
                    let redo = after("redo:");
                    let (old, new) = redo.split_once("=>").unwrap_or_default();
                    rocinante_providers::ToolCall {
                        id: "e1".into(),
                        name: "edit".into(),
                        arguments: serde_json::json!({
                            "path": "notes.txt", "old_string": old, "new_string": new
                        }),
                    }
                } else {
                    rocinante_providers::ToolCall {
                        id: "w1".into(),
                        name: "write".into(),
                        arguments: serde_json::json!({
                            "path": "notes.txt", "content": after("write:")
                        }),
                    }
                };
                vec![
                    Ok(ChatDelta::ToolCall(call)),
                    Ok(ChatDelta::Done(StopReason::ToolUse)),
                ]
            };
            Ok(Box::pin(futures::stream::iter(deltas)))
        }
        fn count_tokens(&self, _m: &[Message], _t: &[ToolSchema]) -> usize {
            1
        }
    }

    /// A crew in `project` whose writers work in copies under `root`, on
    /// `provider`, allowed to `write` and `edit`.
    fn copying_manager(
        project: &std::path::Path,
        root: &std::path::Path,
        provider: Arc<dyn Provider>,
    ) -> (Arc<CrewManager>, broadcast::Receiver<AgentEvent>) {
        let config = Arc::new(
            crate::config::load_from(
                std::path::Path::new("/nonexistent/a.toml"),
                std::path::Path::new("/nonexistent/b.toml"),
            )
            .unwrap(),
        );
        let (tx, rx) = broadcast::channel(1024);
        let permissions = crate::config::PermissionsConfig {
            allow: vec!["Write".into(), "Edit".into()],
            ..Default::default()
        };
        let manager = CrewManager {
            permissions: Arc::new(PermissionEngine::from_config(&permissions)),
            scheduler: None,
            router: Arc::new(ReplyRouter::default()),
            events: EventSender::new(tx),
            cwd: project.to_path_buf(),
            max_idle: LONG,
            pinned_model: Arc::new(std::sync::Mutex::new(None)),
            main_model: Arc::new(std::sync::Mutex::new("mock".into())),
            write_gate: WriteGate::new(),
            copies: Some(Copies::at(root.to_path_buf())),
            members: Mutex::new(HashMap::new()),
            main_reports: Arc::new(Mutex::new(Vec::new())),
            loops: OnceLock::new(),
            talk: Mutex::new(VecDeque::new()),
            provider_override: Some(provider),
            config,
        };
        (Arc::new(manager), rx)
    }

    /// A project with `notes.txt`, the folder its copies go in, and whether
    /// this filesystem clones (always on macOS: there the tests run).
    pub(crate) fn notes_project(notes: &str) -> Option<(tempfile::TempDir, PathBuf, PathBuf)> {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("notes.txt"), notes).unwrap();
        let root = tmp.path().join("copies");
        match copy::ProjectCopy::make(&project, &tmp.path().join("probe")) {
            Ok(probe) => probe.discard(),
            Err(e) if copy::cannot_clone(&e) && !cfg!(target_os = "macos") => return None,
            Err(e) => panic!("no copy: {e}"),
        }
        Some((tmp, project, root))
    }

    pub(crate) fn notes(project: &std::path::Path) -> String {
        std::fs::read_to_string(project.join("notes.txt")).unwrap()
    }

    #[tokio::test]
    async fn a_writer_works_in_its_own_copy_while_main_changes_files() {
        let Some((_tmp, project, root)) = notes_project("eggs\nbread\n") else {
            return;
        };
        let (crew, mut rx) = copying_manager(&project, &root, Arc::new(Writing::default()));
        let main = crew.write_gate().try_hold("main").unwrap();
        crew.send_from_user("camina", "add milk. write: eggs\\nbread\\nmilk\\n")
            .unwrap();
        // camina works at once, in its copy; only bringing the change in
        // waits for main.
        status_becomes(
            &crew,
            "camina",
            MemberStatus::WaitingWrite {
                holder: "main".into(),
            },
        )
        .await;
        let work = root
            .join(format!("{}-camina", std::process::id()))
            .join("work");
        assert_eq!(notes(&work), "eggs\nbread\nmilk\n");
        assert_eq!(notes(&project), "eggs\nbread\n", "not in the project yet");
        // Meanwhile main changes another line of the same file.
        std::fs::write(project.join("notes.txt"), "EGGS\nbread\n").unwrap();
        drop(main);
        let (to, text) = reply_from(&mut rx, "camina").await;
        assert_eq!(to, Addr::User);
        assert_eq!(notes(&project), "EGGS\nbread\nmilk\n", "both changes");
        assert_eq!(
            text,
            "done\n\nBrought into the project: `notes.txt` (combined with changes made meanwhile)."
        );
        assert!(!work.exists(), "the copy is gone");
    }

    #[tokio::test]
    async fn a_clash_goes_back_to_the_member_to_redo_on_top() {
        let Some((_tmp, project, root)) = notes_project("eggs\nbread\n") else {
            return;
        };
        let writer = Arc::new(Writing::default());
        let (crew, mut rx) = copying_manager(&project, &root, Arc::clone(&writer) as _);
        let main = crew.write_gate().try_hold("main").unwrap();
        crew.send_from_user(
            "camina",
            "brown bread. write: eggs\\nbrown bread\\n|redo: white bread=>white and brown bread",
        )
        .unwrap();
        status_becomes(
            &crew,
            "camina",
            MemberStatus::WaitingWrite {
                holder: "main".into(),
            },
        )
        .await;
        std::fs::write(project.join("notes.txt"), "eggs\nwhite bread\n").unwrap();
        drop(main);
        let (_, text) = reply_from(&mut rx, "camina").await;
        assert_eq!(notes(&project), "eggs\nwhite and brown bread\n");
        assert_eq!(
            text,
            "done\n\nBrought into the project: `notes.txt`.\n\
             `notes.txt` line 2 had changed in the project too: camina redid its change on top."
        );
        let asks = writer.asks.lock().unwrap().clone();
        let redo = asks.last().unwrap();
        assert!(
            redo.contains("`notes.txt` around line 2: you had changed\n```\nbread\n```\nto\n```\nbrown bread\n```"),
            "{redo}"
        );
    }

    #[tokio::test]
    async fn fred_settles_a_clash_he_can_decide() {
        let Some((_tmp, project, root)) = notes_project("eggs\nbread\n") else {
            return;
        };
        let (crew, mut rx) = copying_manager(&project, &root, Arc::new(Writing::default()));
        let (decide, fred, _dir) = crate::agent::decide::tests::fred_answering(
            "",
            &["1: both, the project's lines first"],
        );
        let decide = Arc::new(decide);
        crew.set_decider(&decide);
        let main = crew.write_gate().try_hold("main").unwrap();
        crew.send_from_user("camina", "add jam. write: eggs\\nbread\\njam\\n")
            .unwrap();
        status_becomes(
            &crew,
            "camina",
            MemberStatus::WaitingWrite {
                holder: "main".into(),
            },
        )
        .await;
        std::fs::write(project.join("notes.txt"), "eggs\nbread\nbutter\n").unwrap();
        drop(main);
        let (_, text) = reply_from(&mut rx, "camina").await;
        assert_eq!(notes(&project), "eggs\nbread\nbutter\njam\n");
        assert_eq!(
            text,
            "done\n\n`notes.txt` line 3 had changed in the project too: fred kept both, the \
             project's lines first."
        );
        let asked = fred.payloads.lock().unwrap().join("\n");
        assert!(asked.contains("camina's lines:\n```\njam\n```"), "{asked}");
    }

    #[tokio::test]
    async fn a_delegation_from_main_lets_a_member_waiting_to_bring_changes_in_go_first() {
        let Some((_tmp, project, root)) = notes_project("eggs\n") else {
            return;
        };
        let (crew, mut rx) = copying_manager(&project, &root, Arc::new(Writing::default()));
        let main = crew.write_gate().try_hold("main").unwrap();
        crew.send_from_user("camina", "write: eggs\\nham\\n")
            .unwrap();
        status_becomes(
            &crew,
            "camina",
            MemberStatus::WaitingWrite {
                holder: "main".into(),
            },
        )
        .await;
        // Main delegates under its hold. camina would wait for main to bring
        // the first job in, and main for camina: the first job goes in under
        // the hold main lent, then the delegation runs.
        let (tx, _) = broadcast::channel(16);
        let reply = tokio::time::timeout(
            Duration::from_secs(5),
            crew.ask_from_main(
                "camina",
                None,
                "write: eggs\\nham\\ncheese\\n",
                EventSender::new(tx),
                "task[camina]".into(),
                CancellationToken::new(),
                Some(main.delegates()),
            ),
        )
        .await
        .expect("no deadlock")
        .unwrap();
        assert_eq!(reply, "done\n\nBrought into the project: `notes.txt`.");
        assert_eq!(notes(&project), "eggs\nham\ncheese\n");
        let (to, _) = reply_from(&mut rx, "camina").await;
        assert_eq!(to, Addr::User, "the user's job answered first");
        drop(main);
    }

    #[tokio::test]
    async fn stopping_a_member_drops_the_changes_it_had_not_brought_in() {
        let Some((_tmp, project, root)) = notes_project("eggs\n") else {
            return;
        };
        let (crew, _rx) = copying_manager(&project, &root, Arc::new(Writing::default()));
        let main = crew.write_gate().try_hold("main").unwrap();
        crew.send_from_user("camina", "write: spam\\n").unwrap();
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
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(notes(&project), "eggs\n");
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
        assert_eq!(reports[0].name, "miller");
        assert_eq!(reports[0].outside, None);
        assert!(crew.take_main_reports().is_empty(), "drained");
        let input = with_reports(reports, "next question");
        assert!(input.starts_with("[Crew reports"));
        assert!(input.contains("- miller: ") && input.ends_with("next question"));
        assert_eq!(with_reports(vec![], "plain"), "plain");
        // A member that read the web hands it on fenced.
        let read = CrewReport {
            name: "holden".into(),
            text: "use the 2.0 API".into(),
            outside: Some("a web search".into()),
        };
        let input = with_reports(vec![read], "go");
        assert!(
            input.contains("- holden: [Outside content from holden, who read a web search."),
            "{input}"
        );
        assert!(input.contains("use the 2.0 API") && input.ends_with("go"));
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
