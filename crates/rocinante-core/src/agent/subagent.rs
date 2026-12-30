//! The `task` tool: lets the main agent delegate a self-contained task to a
//! subagent running a different (or the same) model. Profiles come from
//! config `[agents.*]`. With `[crew] persistent = true` the main agent's
//! delegations go to long-lived crew members (see `crate::crew`) that keep
//! their context between tasks; otherwise each call builds a fresh agent and
//! drops it, and one that changes files works in its own copy of the
//! project (`[crew] copies`, see `crate::crew::own_copy`). Subagent activity
//! streams back as ToolProgress; permission asks bubble to the parent's
//! frontend through the shared ReplyRouter.

use std::path::Path;
use std::sync::Arc;

use super::write_gate::WriteGate;
use async_trait::async_trait;
use rocinante_providers::GenParams;
use serde::Deserialize;
use serde_json::json;

use crate::config::{ASHFORD, AgentProfileConfig, Config};
use crate::crew::own_copy::{self, Copies, Once};
use crate::permissions::PermissionEngine;
use crate::provider_factory::{self, ResolvedModel};
use crate::scheduler::{ModelRef, Scheduler};
use crate::tools::{Tool, ToolCtx, ToolKind, ToolOutput, ToolRegistry};

use super::agent::{Agent, AgentSettings};
use super::events::{AgentEvent, EventSender, ReplyRouter, SLOT_WAIT_TAG};

/// Maximum agent nesting: main (0) -> subagent (1) -> subagent (2).
const MAX_DEPTH: u8 = 2;

/// The task result when a subagent ends without saying anything.
pub(crate) const NO_REPORT: &str = "subagent finished without a report";

/// Sent once when a subagent ends its turn with no text (thinking models
/// sometimes leave everything in the reasoning channel).
pub(crate) const EMPTY_REPORT_NUDGE: &str =
    "Your last message had no content. State your findings now as plain text.";

pub struct TaskTool {
    config: Arc<Config>,
    permissions: Arc<PermissionEngine>,
    /// Model-call budget shared with the main agent: subagents draw a slot
    /// per request, and different-model local runs pass its residency gate.
    scheduler: Option<Arc<Scheduler>>,
    /// Model the main agent currently runs, as a name that resolves through
    /// config (see `provider_factory::canonical_name`). Shared with the
    /// frontend so `/model` switches keep it current; profiles that pin no
    /// model run on it.
    main_model: Arc<std::sync::Mutex<String>>,
    /// `/submodel` pin shared with the frontend: when Some, EVERY subagent
    /// runs on this model — beats profile models and per-call overrides.
    pinned_model: Arc<std::sync::Mutex<Option<String>>>,
    /// Serializes subagents whose profiles can mutate state (edit/write/
    /// bash) with each other and with the main agent's edits: parallel
    /// writers on one worktree conflict. Read-only scouts bypass and run
    /// truly parallel. Shared with the crew and the main agent; a call made
    /// while the main agent holds it brings the hold's delegates gate.
    write_gate: Arc<WriteGate>,
    /// Persistent members for the main agent's delegations.
    crew: Option<Arc<crate::crew::CrewManager>>,
    /// Without a crew, ashford still persists: he keeps the user's loops.
    keeper: Option<Arc<crate::crew::CrewManager>>,
    /// Where a one-off writer's own copy of the project goes (the crew's,
    /// when there is one); None takes turns in the project.
    copies: Option<Arc<Copies>>,
    /// Test seam: run every one-off subagent on this provider.
    provider_override: Option<Arc<dyn rocinante_providers::Provider>>,
    /// Leaked once at construction — the Tool trait wants &'static str.
    description: &'static str,
}

#[derive(Deserialize)]
struct Args {
    agent: String,
    prompt: String,
    /// Optional model override (alias or catalog name); falls back to the
    /// profile's configured model.
    #[serde(default)]
    model: Option<String>,
}

impl TaskTool {
    pub fn new(
        config: Arc<Config>,
        permissions: Arc<PermissionEngine>,
        scheduler: Option<Arc<Scheduler>>,
        main_model: Arc<std::sync::Mutex<String>>,
        pinned_model: Arc<std::sync::Mutex<Option<String>>>,
    ) -> Self {
        let description = Box::leak(describe(&config, false).into_boxed_str());
        Self {
            config,
            permissions,
            scheduler,
            main_model,
            pinned_model,
            write_gate: WriteGate::new(),
            crew: None,
            keeper: None,
            copies: None,
            provider_override: None,
            description,
        }
    }

    /// One-off subagents that change files work in their own copies of the
    /// project (`[crew] copies`), where the system can clone files.
    pub fn with_own_copies(mut self) -> Self {
        if self.config.crew.copies {
            self.copies = Copies::in_home();
        }
        self
    }

    /// The `decide` tool, so fred settles lines a subagent's copy and the
    /// project both changed (the crew's copies included: they are shared).
    pub fn set_decider(&self, decider: &Arc<super::decide::DecideTool>) {
        if let Some(copies) = &self.copies {
            copies.set_decider(decider);
        }
    }

    /// The model a call to `agent` will run on, by the same rules as
    /// `run`: the `/submodel` pin, then `call_override`, then the
    /// profile's model (the session's model when it pins none).
    pub fn planned_model(&self, agent: &str, call_override: Option<&str>) -> String {
        let pinned = self.pinned_model.lock().unwrap().clone();
        let main = self.main_model.lock().unwrap().clone();
        let profile = self
            .config
            .agents
            .get(agent)
            .and_then(|p| p.pinned_model(&self.config))
            .unwrap_or(&main);
        pick_model_ref(pinned.as_deref(), call_override, profile).to_string()
    }

    /// The project's write gate, for the main agent to take as well.
    pub fn write_gate(&self) -> Arc<WriteGate> {
        Arc::clone(&self.write_gate)
    }

    /// Without a crew: send tasks for ashford to `keeper`, where he and the
    /// loops live. Its write gate is everyone's.
    pub fn with_keeper(mut self, keeper: Arc<crate::crew::CrewManager>) -> Self {
        self.write_gate = keeper.write_gate();
        self.keeper = Some(keeper);
        self
    }

    /// Route the main agent's delegations to persistent crew members.
    pub fn with_crew(mut self, crew: Arc<crate::crew::CrewManager>) -> Self {
        self.write_gate = crew.write_gate();
        self.copies = crew.copies();
        self.description = Box::leak(describe(&self.config, true).into_boxed_str());
        self.crew = Some(crew);
        self
    }
}

/// The tool description: the profile list baked in so the model knows its
/// options without a second lookup.
fn describe(config: &Config, persistent: bool) -> String {
    let mut description =
        String::from("Delegate a self-contained task to a specialist subagent. Available agents: ");
    let profiles: Vec<String> = config
        .agents
        .iter()
        .map(|(name, p)| format!("`{name}` ({})", p.description))
        .collect();
    description.push_str(&profiles.join(", "));
    if persistent {
        description.push_str(
            ". Each agent is one persistent crew member: it remembers its earlier tasks in this session, so follow-ups can be brief, but it works on one task at a time — parallel work needs different members. Give the full task in `prompt`; members cannot see this conversation.",
        );
    } else {
        description.push_str(
            ". Give the full task in `prompt` — the subagent cannot see this conversation.",
        );
    }
    description
}

/// Which model name a subagent run should resolve, in priority order:
/// the user's `/submodel` pin, then the call's `model` override, then the
/// profile's model (the main model when the profile pins none).
fn pick_model_ref<'a>(
    pinned: Option<&'a str>,
    call_override: Option<&'a str>,
    profile: &'a str,
) -> &'a str {
    pinned.or(call_override).unwrap_or(profile)
}

/// Resolve the model for a subagent: pin > override > profile. A candidate
/// that fails to resolve falls back to the profile model rather than
/// killing the task.
pub(crate) fn resolve_subagent_model(
    config: &Config,
    pinned: Option<&str>,
    call_override: Option<&str>,
    profile_model: &str,
) -> Result<ResolvedModel, String> {
    let candidate = pick_model_ref(pinned, call_override, profile_model);
    match provider_factory::resolve(config, candidate) {
        Ok(r) => Ok(r),
        Err(e) if candidate == profile_model => Err(e.to_string()),
        Err(_) => {
            tracing::warn!(model = %candidate, "subagent model did not resolve; using profile model");
            provider_factory::resolve(config, profile_model).map_err(|e| e.to_string())
        }
    }
}

/// A writer's wait for the write gate, on its task card.
pub(crate) fn write_wait_text(holder: &str) -> String {
    format!("⏳ waits for {holder} to finish changing files")
}

/// Whether a profile's tools can change the worktree.
pub(crate) fn profile_writes(profile: &AgentProfileConfig) -> bool {
    profile
        .tools
        .iter()
        .any(|t| matches!(t.as_str(), "edit" | "write" | "bash" | "task"))
}

/// The scheduling identity of a resolved subagent model.
pub(crate) fn model_ref_of(resolved: &ResolvedModel, params: &GenParams) -> ModelRef {
    ModelRef {
        provider: resolved.model.provider.clone(),
        ollama: resolved.is_local,
        model: resolved.model.model.clone(),
        num_ctx: params.num_ctx,
    }
}

/// The main agent's model for residency decisions: the scheduler's record,
/// else the shared tag resolved through config.
pub(crate) fn main_model_ref(
    config: &Config,
    scheduler: &Scheduler,
    main_name: &std::sync::Mutex<String>,
) -> Option<ModelRef> {
    scheduler.main_model().or_else(|| {
        let name = main_name.lock().unwrap().clone();
        provider_factory::resolve(config, &name)
            .ok()
            .map(|r| ModelRef {
                provider: r.model.provider,
                ollama: r.is_local,
                model: r.model.model,
                num_ctx: None,
            })
    })
}

/// Build the agent a profile describes: restricted tools, its system
/// prompt, `Mode::Normal` (subagents never auto-approve more than the
/// parent; in auto and turbo they follow the main agent, see
/// [`PermissionEngine::effective_mode`]), no session (transcripts live in
/// the parent's).
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_subagent(
    config: &Arc<Config>,
    permissions: &Arc<PermissionEngine>,
    name: &str,
    profile: &AgentProfileConfig,
    resolved: ResolvedModel,
    params: GenParams,
    cwd: &Path,
    depth: u8,
    events: tokio::sync::broadcast::Sender<AgentEvent>,
    router: Arc<ReplyRouter>,
    scheduler: Option<&Arc<Scheduler>>,
) -> Agent {
    // Restricted toolset. `task` itself is never in core(), so nesting
    // stops here unless a frontend registers it.
    let mut tools = ToolRegistry::for_profiles().subset(&profile.tools);
    let mut system_prompt = profile.system_prompt.clone().unwrap_or_else(|| {
        format!(
            "You are the `{name}` subagent: {}. Complete the task and report your findings as plain text. Your final message is returned to the main agent.",
            profile.description
        )
    });
    system_prompt.push_str("\n\n");
    system_prompt.push_str(crate::outside::DATA_RULE);
    system_prompt.push_str(&crew_context(config, name));
    // Profiles listing `skill` get the skill tool plus a names-only index,
    // discovered fresh — the described index would cost ~1.5k tokens per
    // subagent request.
    if profile.tools.iter().any(|t| t == "skill") {
        let skills = Arc::new(crate::skills::discover(config, cwd));
        system_prompt.push_str(&crate::skills::preamble_compact(&skills));
        tools.register(Arc::new(crate::skills::SkillTool::with_rescan(
            skills,
            Arc::clone(config),
            cwd.to_path_buf(),
        )));
    }
    if profile.tools.iter().any(|t| t == "toolbox") {
        tools.register(Arc::new(crate::toolbox::ToolboxTool::new(config)));
    }
    let settings = AgentSettings {
        model: resolved.model.model.clone(),
        params,
        system_prompt,
        cwd: cwd.to_path_buf(),
        mode: crate::config::Mode::Normal,
        max_iterations: profile.max_turns,
        depth,
        keep_tool_turns: 3,
    };
    // Crew members and subagents check their own edits.
    let mut agent = Agent::new(
        resolved.provider,
        tools,
        Arc::clone(permissions),
        settings,
        None,
        events,
        router,
    )
    .with_checks(super::checks::Checks::from_config(config))
    .with_hooks(super::hooks::Hooks::from_config(config));
    if let Some(s) = scheduler {
        agent = agent.with_scheduler(Arc::clone(s));
    }
    agent
}

/// Who else is aboard, and where the answers about Rocinante itself live.
/// Every subagent gets it: crew members can point the user at the right
/// crewmate, and anyone can answer "how do I … in Rocinante?" from the guide.
pub(crate) fn crew_context(config: &Config, name: &str) -> String {
    let mut out = String::new();
    let roster: Vec<String> = config
        .agents
        .iter()
        .map(|(member, p)| format!("{member} ({})", short_role(&p.description)))
        .collect();
    if config.agents.contains_key(name) && !roster.is_empty() {
        out.push_str(&format!(
            "\n\nYou are {name}, one of the crew of the Rocinante — the terminal coding agent you \
             run inside. The crew: {}. The captain is holden. The user can talk to any of you \
             directly with @name; when a request belongs to a crewmate, say who to ask \
             (e.g. \"ask @naomi\").",
            roster.join(", ")
        ));
    }
    match crate::skills::rocinante_guide_path() {
        Some(path) => out.push_str(&format!(
            "\n\nQuestions about Rocinante itself (its commands, config, models, crew): grep its \
             user guide at {} and read the matching section, then answer from it — never invent \
             a command or setting. If it is unclear whether a question is about Rocinante or the \
             user's project, ask which they mean.",
            path.display()
        )),
        None => out.push_str(
            "\n\nQuestions about Rocinante itself: say the answer is in its user guide \
             (docs/GUIDE.md); if it is unclear whether a question is about Rocinante or the \
             user's project, ask which they mean.",
        ),
    }
    out
}

/// "Explorer — fast read-only …" → "explorer": the description up to its
/// first dash or clause break, lowercased and capped, so the roster stays one
/// short line.
fn short_role(description: &str) -> String {
    let head = description
        .split(['\u{2014}', '-', '.', ':', ',', ';'])
        .next()
        .unwrap_or("")
        .trim();
    head.chars().take(28).collect::<String>().to_lowercase()
}

/// Relay a subagent's activity to `parent` under `tag`, the way task cards
/// show it: tool starts/finishes, errors, slot waits, and permission asks
/// (unchanged: the shared router delivers the answer straight back).
pub(crate) fn relay_progress(parent: &EventSender, tag: &str, event: &AgentEvent) {
    match event {
        AgentEvent::ToolCallStarted { summary, .. } => parent.send(AgentEvent::ToolProgress {
            call_id: tag.to_string(),
            chunk: format!("→ {summary}"),
        }),
        AgentEvent::ToolFinished {
            output_preview,
            is_error,
            ..
        } => {
            let mark = if *is_error { "✗" } else { "✓" };
            parent.send(AgentEvent::ToolProgress {
                call_id: tag.to_string(),
                chunk: format!("{mark} {}", output_preview.lines().next().unwrap_or("")),
            });
        }
        AgentEvent::Error { message, .. } => parent.send(AgentEvent::ToolProgress {
            call_id: tag.to_string(),
            chunk: format!("! {message}"),
        }),
        AgentEvent::ToolProgress { call_id, chunk } if call_id == SLOT_WAIT_TAG => {
            parent.send(AgentEvent::ToolProgress {
                call_id: tag.to_string(),
                chunk: chunk.clone(),
            })
        }
        _ => {}
    }
}

#[async_trait]
impl Tool for TaskTool {
    fn name(&self) -> &'static str {
        "task"
    }
    fn description(&self) -> &'static str {
        self.description
    }
    fn schema(&self) -> serde_json::Value {
        let names: Vec<&String> = self.config.agents.keys().collect();
        json!({
            "type": "object",
            "properties": {
                "agent": { "type": "string", "enum": names, "description": "Which subagent profile to use" },
                "prompt": { "type": "string", "description": "Complete, self-contained task description" },
                "model": { "type": "string", "description": "Optional model override — an alias or any model listed for delegation. Pick the smallest adequate model; omit to use the profile default." }
            },
            "required": ["agent", "prompt"]
        })
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Spawn
    }
    fn describe_call(&self, args: &serde_json::Value) -> String {
        let agent = args.get("agent").and_then(|v| v.as_str()).unwrap_or("?");
        let prompt = args.get("prompt").and_then(|v| v.as_str()).unwrap_or("");
        let head: String = prompt.chars().take(60).collect();
        match args.get("model").and_then(|v| v.as_str()) {
            Some(model) => format!("task[{agent} @ {model}]: {head}"),
            None => format!("task[{agent}]: {head}"),
        }
    }

    async fn run(&self, args: serde_json::Value, ctx: &ToolCtx) -> ToolOutput {
        let args: Args = match serde_json::from_value(args) {
            Ok(a) => a,
            Err(e) => return ToolOutput::error(format!("bad arguments: {e}")),
        };
        if ctx.depth >= MAX_DEPTH {
            return ToolOutput::error("subagent nesting limit reached; do this task yourself");
        }
        let Some(profile) = self.config.agents.get(&args.agent) else {
            return ToolOutput::error(format!(
                "unknown agent `{}`. Available: {}",
                args.agent,
                self.config
                    .agents
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        };
        let tag = format!("task[{}]", args.agent);

        // The main agent's delegations go to persistent crew members.
        let keeper = self.keeper.as_ref().filter(|_| args.agent == ASHFORD);
        if ctx.depth == 0
            && let Some(crew) = self.crew.as_ref().or(keeper)
        {
            return match crew
                .ask_from_main(
                    &args.agent,
                    args.model.as_deref(),
                    &args.prompt,
                    ctx.events.clone(),
                    tag,
                    ctx.cancel.clone(),
                    ctx.write_gate.clone(),
                )
                .await
            {
                Ok(text) if text.trim().is_empty() => ToolOutput::error(NO_REPORT),
                Ok(text) => ToolOutput::ok(text).with_outside(crew.outside_of(&args.agent)),
                Err(e) => ToolOutput::error(e),
            };
        }

        let pinned = self.pinned_model.lock().unwrap().clone();
        let main = self.main_model.lock().unwrap().clone();
        let mut resolved = match resolve_subagent_model(
            &self.config,
            pinned.as_deref(),
            args.model.as_deref(),
            profile.pinned_model(&self.config).unwrap_or(&main),
        ) {
            Ok(r) => r,
            Err(e) => {
                return ToolOutput::error(format!("cannot start agent `{}`: {e}", args.agent));
            }
        };
        if let Some(provider) = &self.provider_override {
            resolved.provider = Arc::clone(provider);
        } else {
            // Fit a local model's context to memory (the main model's own
            // is already fitted); one too big even with a small context is
            // refused.
            let sized = crate::ram::size_context(
                &self.config,
                &resolved.model.provider,
                &resolved.model.model,
                provider_factory::requested_ctx(&self.config, &resolved.model),
            )
            .await;
            let shown = provider_factory::display_name(
                &self.config,
                &resolved.model.model,
                &resolved.model,
            );
            if let Some(why) = sized.fit.too_big_message(&shown) {
                return ToolOutput::error(format!(
                    "cannot start agent `{}`: {why}. Delegate this to a cloud model or a smaller local one.",
                    args.agent
                ));
            }
        }
        let mut params =
            provider_factory::gen_params(&self.config, &resolved.model, resolved.is_local);
        // Residency gate: a local model other than the main one waits for
        // room for the whole run and, unless it is known to fit next to the
        // main model, unloads after each call (keep_alive 0).
        let residency = match &self.scheduler {
            Some(s) => {
                let main = main_model_ref(&self.config, s, &self.main_model);
                s.residency(main.as_ref(), &model_ref_of(&resolved, &params))
                    .await
            }
            None => None,
        };
        if residency.as_ref().is_some_and(|r| r.evict) {
            params.keep_alive = Some("0".into());
        }
        // A write-capable subagent works in its own copy of the project
        // and takes the write gate only to bring its changes in; without
        // copies it takes turns with the other writers and the main agent's
        // edits for the whole task. Read-only scouts (no edit/write/bash)
        // run truly parallel. The gate is the hold's when the main agent
        // holds it: it waits for this task, so it would never let go.
        let writes = profile_writes(profile);
        let gate = ctx
            .write_gate
            .clone()
            .unwrap_or_else(|| Arc::clone(&self.write_gate));
        let once = self
            .copies
            .as_deref()
            .filter(|c| writes && c.on())
            .map(|copies| Once {
                name: &args.agent,
                config: &self.config,
                copies,
                ctx,
                tag: &tag,
            });
        let copy = match &once {
            Some(once) => once.copy().await,
            None => None,
        };
        let project = ctx.cwd.clone();
        let work = copy.as_ref().map(|c| c.work().to_path_buf());
        let _write_hold = if writes && copy.is_none() {
            tracing::debug!(agent = args.agent, "write-capable subagent serialized");
            let wait = gate.hold(&args.agent, |holder| {
                ctx.events.send(AgentEvent::ToolProgress {
                    call_id: tag.clone(),
                    chunk: write_wait_text(holder),
                });
            });
            tokio::select! {
                hold = wait => Some(hold),
                () = ctx.cancel.cancelled() => return ToolOutput::error("subagent cancelled"),
            }
        } else {
            None
        };

        // Fresh event channel for the subagent; forward as ToolProgress,
        // paths in its copy shown as the project's.
        let (sub_tx, mut sub_rx) = tokio::sync::broadcast::channel::<AgentEvent>(1024);
        let parent_events = ctx.events.clone();
        let forward_tag = tag.clone();
        let shown_as = work.clone().map(|work| (work, project.clone()));
        let forwarder = tokio::spawn(async move {
            let mut usage_total = rocinante_providers::Usage::default();
            while let Ok(event) = sub_rx.recv().await {
                let event = match &shown_as {
                    Some((work, project)) => own_copy::in_project_terms(event, work, project),
                    None => event,
                };
                match event {
                    AgentEvent::PermissionRequested {
                        request_id,
                        summary,
                        tool_name,
                        detail,
                    } => {
                        parent_events.send(AgentEvent::PermissionRequested {
                            request_id,
                            summary: format!("[{forward_tag}] {summary}"),
                            tool_name,
                            detail,
                        });
                    }
                    AgentEvent::Usage(u) => {
                        usage_total.prompt_tokens += u.prompt_tokens;
                        usage_total.completion_tokens += u.completion_tokens;
                    }
                    other => relay_progress(&parent_events, &forward_tag, &other),
                }
            }
            usage_total
        });

        let mut agent = build_subagent(
            &self.config,
            &self.permissions,
            &args.agent,
            profile,
            resolved,
            params,
            &ctx.cwd,
            ctx.depth + 1,
            sub_tx,
            Arc::clone(&ctx.router),
            self.scheduler.as_ref(),
        );
        let prompt = match &work {
            Some(work) => {
                agent.set_cwd(work.clone());
                own_copy::in_copy_terms(&args.prompt, &project, work)
            }
            None => args.prompt.clone(),
        };

        let interrupter = agent.interrupter();
        let ran = async {
            let mut result = agent.submit(&prompt).await;
            if matches!(&result, Ok(turn) if turn.final_text.trim().is_empty()) {
                tracing::info!(
                    agent = args.agent,
                    "subagent returned empty text; nudging once"
                );
                result = agent.submit(EMPTY_REPORT_NUDGE).await;
            }
            result
        };
        let result = tokio::select! {
            r = ran => r,
            () = ctx.cancel.cancelled() => {
                interrupter.interrupt();
                if let Some(copy) = copy {
                    copy.discard();
                }
                return ToolOutput::error("subagent cancelled");
            }
        };
        let mut result = match result {
            Ok(turn) => Ok(turn.final_text),
            Err(e) => Err(format!("subagent failed: {e}")),
        };
        if let (Some(once), Some(copy), Some(work)) = (&once, copy, &work) {
            result = result.map(|text| own_copy::swap_root(&text, work, &project));
            match once.bring_in(&mut agent, copy, &args.prompt, &gate).await {
                Ok(report) => result = own_copy::with_report(result, &report),
                Err(e) => return ToolOutput::error(e),
            }
        }
        // A read-only subagent that read outside content hands it back.
        let read = agent
            .own_outside()
            .map(|source| format!("{}, who read {source}", args.agent));
        drop(agent); // closes sub event channel so the forwarder finishes
        let usage = forwarder.await.unwrap_or_default();
        tracing::info!(
            agent = args.agent,
            prompt_tokens = usage.prompt_tokens,
            completion_tokens = usage.completion_tokens,
            "subagent finished"
        );

        match result {
            Ok(text) if text.trim().is_empty() => ToolOutput::error(NO_REPORT),
            Ok(text) => ToolOutput::ok(text).with_outside(read),
            Err(e) => ToolOutput::error(e).with_outside(read),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crew::tests::{Writing, notes, notes_project};
    use std::time::Duration;

    /// A `task` tool without a crew whose writers work in copies under
    /// `root`, on `provider`, allowed to `write` and `edit`.
    fn copying_task(root: &Path, provider: Arc<dyn rocinante_providers::Provider>) -> TaskTool {
        let config = crate::config::load_from(
            Path::new("/nonexistent/a.toml"),
            Path::new("/nonexistent/b.toml"),
        )
        .unwrap();
        let permissions = crate::config::PermissionsConfig {
            allow: vec!["Write".into(), "Edit".into()],
            ..Default::default()
        };
        let mut task = TaskTool::new(
            Arc::new(config),
            Arc::new(PermissionEngine::from_config(&permissions)),
            None,
            Arc::new(std::sync::Mutex::new("mock".into())),
            Arc::new(std::sync::Mutex::new(None)),
        );
        task.copies = Some(Copies::at(root.to_path_buf()));
        task.provider_override = Some(provider);
        task
    }

    /// The main agent's call context in `project`, and its events.
    fn main_ctx(project: &Path) -> (ToolCtx, tokio::sync::broadcast::Receiver<AgentEvent>) {
        let (tx, rx) = tokio::sync::broadcast::channel(1024);
        let ctx = ToolCtx {
            cwd: project.to_path_buf(),
            events: EventSender::new(tx),
            cancel: tokio_util::sync::CancellationToken::new(),
            depth: 0,
            router: Arc::new(ReplyRouter::default()),
            lsp: None,
            mode: crate::config::Mode::Normal,
            seen: Default::default(),
            write_gate: None,
        };
        (ctx, rx)
    }

    /// Wait for the task card to say the subagent waits for `holder`: what
    /// the card showed until then.
    async fn waits_for(
        rx: &mut tokio::sync::broadcast::Receiver<AgentEvent>,
        holder: &str,
    ) -> Vec<String> {
        let wanted = write_wait_text(holder);
        let mut shown = Vec::new();
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if let Ok(AgentEvent::ToolProgress { chunk, .. }) = rx.recv().await {
                    if chunk == wanted {
                        return;
                    }
                    shown.push(chunk);
                }
            }
        })
        .await
        .expect("the subagent never waited for the write gate");
        shown
    }

    /// The copies a session left under `root`, the ones being removed aside.
    fn copies_left(root: &Path) -> Vec<String> {
        std::fs::read_dir(root)
            .map(|dir| {
                dir.flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .filter(|name| !name.starts_with(".trash-"))
                    .collect()
            })
            .unwrap_or_default()
    }

    #[tokio::test]
    async fn a_one_off_writer_works_in_its_own_copy_while_the_project_changes() {
        let Some((_tmp, project, root)) = notes_project("eggs\nbread\n") else {
            return;
        };
        let task = Arc::new(copying_task(&root, Arc::new(Writing::default())));
        // Someone else is changing files: the subagent works anyway.
        let other = task.write_gate().try_hold("naomi").unwrap();
        let (ctx, mut rx) = main_ctx(&project);
        let ctx = Arc::new(ctx);
        let run = tokio::spawn({
            let (task, ctx) = (Arc::clone(&task), Arc::clone(&ctx));
            async move {
                task.run(
                    json!({"agent": "camina", "prompt": "add milk. write: eggs\\nbread\\nmilk\\n"}),
                    &ctx,
                )
                .await
            }
        });
        let shown = waits_for(&mut rx, "naomi").await;
        assert_eq!(notes(&project), "eggs\nbread\n", "nothing came in yet");
        let copies = root.to_string_lossy();
        assert!(shown.iter().any(|c| c.starts_with("→ write")), "{shown:?}");
        assert!(
            !shown.iter().any(|c| c.contains(copies.as_ref())),
            "{shown:?}"
        );
        std::fs::write(project.join("notes.txt"), "EGGS\nbread\n").unwrap();
        drop(other);
        let out = run.await.unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(notes(&project), "EGGS\nbread\nmilk\n");
        assert_eq!(
            out.content,
            "done\n\nBrought into the project: `notes.txt` (combined with changes made meanwhile)."
        );
        assert!(copies_left(&root).is_empty(), "{:?}", copies_left(&root));
    }

    #[tokio::test]
    async fn fred_settles_a_one_off_writers_clash() {
        let Some((_tmp, project, root)) = notes_project("eggs\nbread\n") else {
            return;
        };
        let task = copying_task(&root, Arc::new(Writing::default()));
        let (decide, fred, _dir) = crate::agent::decide::tests::fred_answering(
            "",
            &["1: both, the project's lines first"],
        );
        let decide = Arc::new(decide);
        task.set_decider(&decide);
        let task = Arc::new(task);
        let other = task.write_gate().try_hold("naomi").unwrap();
        let (ctx, mut rx) = main_ctx(&project);
        let ctx = Arc::new(ctx);
        let run = tokio::spawn({
            let (task, ctx) = (Arc::clone(&task), Arc::clone(&ctx));
            async move {
                task.run(
                    json!({"agent": "camina", "prompt": "add jam. write: eggs\\nbread\\njam\\n"}),
                    &ctx,
                )
                .await
            }
        });
        waits_for(&mut rx, "naomi").await;
        std::fs::write(project.join("notes.txt"), "eggs\nbread\nbutter\n").unwrap();
        drop(other);
        let out = run.await.unwrap();
        assert_eq!(notes(&project), "eggs\nbread\nbutter\njam\n");
        assert_eq!(
            out.content,
            "done\n\n`notes.txt` line 3 had changed in the project too: fred kept both, the \
             project's lines first."
        );
        let asked = fred.payloads.lock().unwrap().join("\n");
        assert!(asked.contains("camina's lines:\n```\njam\n```"), "{asked}");
    }

    #[tokio::test]
    async fn a_one_off_writer_cancelled_before_its_changes_came_in_leaves_the_project_alone() {
        let Some((_tmp, project, root)) = notes_project("eggs\n") else {
            return;
        };
        let task = Arc::new(copying_task(&root, Arc::new(Writing::default())));
        let other = task.write_gate().try_hold("naomi").unwrap();
        let (ctx, mut rx) = main_ctx(&project);
        let ctx = Arc::new(ctx);
        let run = tokio::spawn({
            let (task, ctx) = (Arc::clone(&task), Arc::clone(&ctx));
            async move {
                task.run(json!({"agent": "camina", "prompt": "write: ham\\n"}), &ctx)
                    .await
            }
        });
        waits_for(&mut rx, "naomi").await;
        ctx.cancel.cancel();
        let out = run.await.unwrap();
        drop(other);
        assert!(out.is_error);
        assert_eq!(
            out.content,
            "subagent cancelled before its changes were brought into the project"
        );
        assert_eq!(notes(&project), "eggs\n");
        assert!(copies_left(&root).is_empty(), "{:?}", copies_left(&root));
    }

    #[tokio::test]
    async fn a_delegation_made_holding_the_write_gate_brings_its_changes_in_under_the_hold() {
        let Some((_tmp, project, root)) = notes_project("eggs\n") else {
            return;
        };
        let task = copying_task(&root, Arc::new(Writing::default()));
        let main = task.write_gate().try_hold("main").unwrap();
        let (mut ctx, _rx) = main_ctx(&project);
        ctx.write_gate = Some(main.delegates());
        let out = tokio::time::timeout(
            Duration::from_secs(20),
            task.run(
                json!({"agent": "camina", "prompt": "write: eggs\\nham\\n"}),
                &ctx,
            ),
        )
        .await
        .expect("the subagent waited for the hold it was lent");
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(notes(&project), "eggs\nham\n");
        assert_eq!(
            out.content,
            "done\n\nBrought into the project: `notes.txt`."
        );
        drop(main);
    }

    #[test]
    fn model_priority_pin_then_override_then_profile() {
        assert_eq!(
            pick_model_ref(Some("pinned"), Some("override"), "profile"),
            "pinned"
        );
        assert_eq!(
            pick_model_ref(None, Some("override"), "profile"),
            "override"
        );
        assert_eq!(pick_model_ref(None, None, "profile"), "profile");
    }

    #[test]
    fn persistent_description_explains_one_member_one_task() {
        let config = crate::config::load_from(
            Path::new("/nonexistent/a.toml"),
            Path::new("/nonexistent/b.toml"),
        )
        .unwrap();
        assert!(describe(&config, true).contains("parallel work needs different members"));
        assert!(!describe(&config, false).contains("parallel work needs different members"));
    }

    #[test]
    fn crew_context_names_the_crew_and_the_captain() {
        let config = crate::config::load_from(
            Path::new("/nonexistent/a.toml"),
            Path::new("/nonexistent/b.toml"),
        )
        .unwrap();
        let ctx = crew_context(&config, "holden");
        assert!(
            ctx.contains("You are holden, one of the crew of the Rocinante"),
            "{ctx}"
        );
        assert!(ctx.contains("naomi (explorer)"), "{ctx}");
        assert!(ctx.contains("camina (ml engineer)"), "{ctx}");
        assert!(ctx.contains("The captain is holden"), "{ctx}");
        assert!(ctx.contains("Questions about Rocinante itself"), "{ctx}");
        // Not a crew member: no roster, still the guide.
        let other = crew_context(&config, "stranger");
        assert!(!other.contains("one of the crew"), "{other}");
        assert!(
            other.contains("Questions about Rocinante itself"),
            "{other}"
        );
    }

    #[test]
    fn short_role_takes_the_head_of_the_description() {
        assert_eq!(short_role("Explorer — fast read-only search"), "explorer");
        assert_eq!(short_role("ML engineer — preprocessing"), "ml engineer");
        assert_eq!(short_role("my own helper"), "my own helper");
    }

    #[test]
    fn holden_knows_he_is_captain() {
        let holden = crate::config::builtin_agents()
            .into_iter()
            .find(|(n, _)| *n == "holden")
            .unwrap()
            .1;
        let prompt = holden.system_prompt.unwrap();
        assert!(prompt.contains("captain of the Rocinante"), "{prompt}");
        assert!(prompt.contains("crew"), "{prompt}");
    }
}
