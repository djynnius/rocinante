//! Shared agent/session construction for both frontends (REPL and TUI),
//! so their wiring can't drift. Must be called from within a tokio runtime
//! (channel_pair spawns the reply dispatcher).

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use tokio::sync::broadcast;

use rocinante_core::agent::events::{AgentEvent, EventSender, FrontendHandle, channel_pair};
use rocinante_core::agent::subagent::TaskTool;
use rocinante_core::agent::{Agent, AgentSettings};
use rocinante_core::brainbox::{self, Brainbox};
use rocinante_core::config::{Config, Mode};
use rocinante_core::crew::CrewManager;
use rocinante_core::loops::LoopManager;
use rocinante_core::lsp::{LspManager, LspTool};
use rocinante_core::mcp::{McpManager, TOOL_COUNT_WARNING};
use rocinante_core::permissions::PermissionEngine;
use rocinante_core::prompt;
use rocinante_core::provider_factory;
use rocinante_core::scheduler::{ModelRef, Scheduler};
use rocinante_core::scrutiny::Scrutiny;
use rocinante_core::session::{SessionStore, ends_mid_turn};
use rocinante_core::skills::{self, SkillTool};
use rocinante_core::tools::ToolRegistry;

pub enum SessionChoice {
    New,
    /// `--continue`: most recent session in this project.
    Continue,
}

pub struct ResumeInfo {
    pub session_id: String,
    pub message_count: usize,
    pub mid_turn: bool,
}

pub struct FrontendSetup {
    pub agent: Agent,
    pub frontend: FrontendHandle,
    /// Clone of the agent's event sender, for frontend-synthesized events.
    pub events: broadcast::Sender<AgentEvent>,
    pub model: String,
    pub cwd: PathBuf,
    pub resume: Option<ResumeInfo>,
    /// Switchable models for `/model` (aliases + discovered Ollama tags).
    pub catalog: Arc<provider_factory::ModelCatalog>,
    pub config: Arc<Config>,
    /// Current main model as a resolvable name, shared with the task tool
    /// (its VRAM gate, and agents that pin no model). Update on every
    /// `/model` switch (see [`switch_model`]).
    pub main_model: Arc<std::sync::Mutex<String>>,
    /// `/submodel` pin shared with the task tool: when Some, every subagent
    /// runs on this model regardless of profiles or per-call overrides.
    pub subagent_model: Arc<std::sync::Mutex<Option<String>>>,
    /// Running MCP server connections; kept alive for the session. Servers
    /// also exit with the process (their stdio closes), so dropping this
    /// without an explicit shutdown is safe.
    pub mcp: Option<McpManager>,
    /// Language-server clients, spawned lazily and kept for the session.
    /// Call `shutdown()` on exit so no server processes are orphaned.
    pub lsp: Arc<LspManager>,
    /// Setup-time metadata for the TUI landing screen and sidebar.
    pub session_info: rocinante_tui::SessionInfo,
    /// Project files+dirs (relative paths) for the TUI `@` autocomplete,
    /// gathered once at startup (gitignore-aware).
    pub project_files: Vec<String>,
    /// Startup notice when PILOT.md predates a build manifest ("run /init").
    pub pilot_stale: Option<String>,
    /// Startup notice when an untrusted project config had keys stripped.
    pub trust_notice: Option<String>,
    /// Other startup notices (critic unavailable, Ollama Cloud 429 hint).
    pub notices: Vec<String>,
    /// Persistent subagents (`[crew] persistent`); None when off or no
    /// profiles exist.
    pub crew: Option<Arc<CrewManager>>,
    /// The user's background loops (`/loop`, `@ashford`).
    pub loops: Arc<LoopManager>,
}

/// Resolve a `/model` argument and keep the shared gate model in sync.
/// The caller applies the returned target with `Agent::set_model`.
pub async fn switch_model(
    config: &Config,
    main_model: &Arc<std::sync::Mutex<String>>,
    name: &str,
) -> anyhow::Result<provider_factory::SwitchTarget> {
    let mut target = provider_factory::resolve_switch(config, name)
        .with_context(|| format!("cannot switch to `{name}`"))?;
    // A local model's context is fitted to memory; one too big even with a
    // small context is not loaded.
    let sized = rocinante_core::ram::size_context(
        config,
        target.provider.id(),
        &target.model,
        target.requested_ctx,
    )
    .await;
    if let Some(why) = sized.fit.too_big_message(&target.display) {
        anyhow::bail!("{why}. /ram <profile> changes the memory profile");
    }
    target.params.num_ctx = Some(sized.num_ctx);
    if let Some(note) = &sized.note {
        println!("\x1b[90m{note}\x1b[0m");
    }
    let previous = std::mem::replace(&mut *main_model.lock().unwrap(), target.name.clone());
    // Free the previous model's memory now, not when its keep-alive runs out.
    let (config, provider, model) = (
        config.clone(),
        target.provider.id().to_string(),
        target.model.clone(),
    );
    tokio::spawn(async move {
        rocinante_core::ram::free_previous(&config, &previous, &provider, &model).await;
    });
    // Remember the picked name (not the wire tag) so an alias — and its
    // num_ctx etc. — survives the next launch.
    rocinante_core::state::save_last_model(name);
    Ok(target)
}

pub async fn build(
    config: &Config,
    model: &str,
    mode: Mode,
    session_choice: SessionChoice,
) -> anyhow::Result<FrontendSetup> {
    let cwd = std::env::current_dir()?;
    // `model` is the already-resolved startup choice (flag / remembered /
    // picker) — no config default is consulted here.
    let mut alias = model.to_string();

    // `--model <provider-name>`: pick that provider's first model and let
    // /model show the rest. Only enumerable (Ollama) providers qualify.
    if let Some(provider) = config.providers.get(&alias) {
        use rocinante_core::config::ProviderConfig;
        if matches!(provider, ProviderConfig::Ollama { .. }) {
            alias = provider_factory::first_ollama_model(config, &alias)
                .await
                .with_context(|| format!("no models available from provider `{alias}`"))?;
        } else {
            anyhow::bail!(
                "cloud providers can't be enumerated — use `--model {alias}/<model-name>`"
            );
        }
    }

    let resolved = provider_factory::resolve(config, &alias)
        .with_context(|| format!("cannot start model `{alias}`"))?;
    let model = resolved.model.clone();
    // Work-interface name: the alias when the choice was a [models] key.
    let display_model = provider_factory::display_name(config, &alias, &model);
    // Memory: the profile is picked on first launch, and the main model's
    // context is fitted to it before anything builds its parameters (they
    // read the fitted size). One too big even with a small context is named
    // now, before its first reply fails.
    let mut memory_notices = Vec::new();
    if let Some(line) = rocinante_core::ram::first_pick(config) {
        memory_notices.push(line);
    }
    let sized = rocinante_core::ram::size_context(
        config,
        &model.provider,
        &model.model,
        provider_factory::requested_ctx(config, &model),
    )
    .await;
    memory_notices.extend(sized.note.clone());
    if let Some(msg) = sized.fit.too_big_message(&display_model) {
        memory_notices.push(format!(
            "⚠ {msg}. /ram changes the memory profile; /model or /localmodel picks another model"
        ));
    }
    let catalog = Arc::new(provider_factory::catalog(config).await);
    // The resolvable name, not the wire tag: agents that pin no model
    // resolve it to run on the main model.
    let main_name = provider_factory::canonical_name(config, &alias, &model);
    let main_model = Arc::new(std::sync::Mutex::new(main_name.clone()));
    let subagent_model = Arc::new(std::sync::Mutex::new(None));
    rocinante_core::toolbox::configure(config);
    rocinante_tui::enable_voice_notes(&cwd, config);
    let shared_config = Arc::new(config.clone());

    // The channel pair comes first: the scheduler and the crew report on it.
    let (channels, frontend) = channel_pair();
    let events = channels.events.clone();
    let scheduler = Scheduler::new(config);
    scheduler.set_events(EventSender::new(channels.events.clone()));
    let main_ref = ModelRef {
        provider: model.provider.clone(),
        ollama: resolved.is_local,
        model: model.model.clone(),
        num_ctx: provider_factory::gen_params(config, &model, resolved.is_local).num_ctx,
    };
    scheduler.set_main(&main_ref);

    let permissions = Arc::new(PermissionEngine::from_config(&config.permissions));
    // Always there: ashford keeps the loops on it. The rest of the crew is
    // on it only when members persist.
    let members = CrewManager::new(
        Arc::clone(&shared_config),
        Arc::clone(&permissions),
        Some(Arc::clone(&scheduler)),
        Arc::clone(&channels.router),
        channels.events.clone(),
        cwd.clone(),
        Arc::clone(&subagent_model),
        Arc::clone(&main_model),
    );
    let loops = LoopManager::new(
        Arc::clone(&members),
        Arc::clone(&permissions),
        channels.events.clone(),
        cwd.clone(),
    );
    let crew = (config.crew.persistent && !config.agents.is_empty()).then(|| Arc::clone(&members));
    let mut tools = ToolRegistry::core();
    let mut decider = None;
    // Shared by the main agent, its `task` delegations and the crew, so
    // only one of them changes files at a time.
    let write_gate = members.write_gate();
    if !config.agents.is_empty() {
        let mut task = TaskTool::new(
            Arc::clone(&shared_config),
            Arc::clone(&permissions),
            Some(Arc::clone(&scheduler)),
            Arc::clone(&main_model),
            Arc::clone(&subagent_model),
        );
        // Writers work in their own copies of the project: the crew's
        // members, or each one-off subagent when there is no crew.
        task = match &crew {
            Some(crew) => task.with_crew(Arc::clone(crew)),
            None => task.with_own_copies().with_keeper(Arc::clone(&members)),
        };
        let task = Arc::new(task);
        tools.register(Arc::clone(&task) as Arc<dyn rocinante_core::tools::Tool>);
        // Decisions go to fred through `task`, so `decide` needs both.
        if config.agents.contains_key(rocinante_core::config::FRED) {
            let decide = Arc::new(rocinante_core::agent::decide::DecideTool::new(
                Arc::clone(&task),
                Arc::clone(&shared_config),
            ));
            tools.register(Arc::clone(&decide) as Arc<dyn rocinante_core::tools::Tool>);
            // fred also settles lines a writer's copy and the project both
            // changed (the crew shares the task tool's copies).
            task.set_decider(&decide);
            decider = Some(decide);
        }
    }
    // Clarifying questions for the user (plan mode's), fred recommending.
    tools.register(Arc::new(rocinante_core::agent::ask::AskTool::new(decider)));
    tools.register(Arc::new(rocinante_core::toolbox::ToolboxTool::new(config)));
    // This project's pages in Rocinante's own Chrome window, when a
    // Chrome-family browser is installed.
    if let Some(browser) = rocinante_core::browser::tool(config) {
        tools.register(Arc::new(browser));
    }

    let skills = skills::discover(config, &cwd);
    // User-created names for the sidebar (built-ins stay usable but hidden),
    // captured before the vector moves into SkillTool.
    let skill_names: Vec<String> = skills
        .iter()
        .filter(|s| !s.is_builtin())
        .map(|s| s.name.clone())
        .collect();
    // Assemble the system prompt fragment by fragment, sizing each for the
    // `/context` dashboard as we go (token estimate via the shared estimator).
    use rocinante_providers::tokens::estimate_text;
    let mut breakdown = rocinante_tui::ContextBreakdown::default();

    let base = prompt::system_prompt(&cwd.display().to_string(), mode, std::env::consts::OS);
    breakdown.system_base = estimate_text(&base);
    let mut system_prompt = base;

    if !skills.is_empty() {
        let pre = skills::preamble(&skills);
        breakdown.skills_preamble = estimate_text(&pre);
        breakdown.per_skill = skills
            .iter()
            .map(|s| (s.name.clone(), estimate_text(&skills::index_line(s))))
            .collect();
        breakdown
            .per_skill
            .sort_by_key(|(_, tok)| std::cmp::Reverse(*tok));
        system_prompt.push_str(&pre);
    }
    // Model inventory: lets the main agent delegate each subtask to the
    // cheapest adequate model via the task tool's `model` parameter.
    let mut deleg = catalog.delegation_briefing(&model.model);
    let sub_ref = provider_factory::default_sub_model(config, None, &main_name);
    if !config.agents.is_empty() {
        deleg.push('\n');
        deleg.push_str(&scheduler.parallelism_note(&main_ref, sub_ref.as_ref()));
    }
    breakdown.delegation = estimate_text(&deleg);
    system_prompt.push_str(&deleg);
    // Registered even with an empty catalog: the rescan lets skills
    // installed or created mid-session activate without a restart.
    tools.register(Arc::new(SkillTool::with_rescan(
        Arc::new(skills),
        Arc::new(config.clone()),
        cwd.clone(),
    )));
    // PILOT.md, AGENTS.md and friends are read only in a trusted project:
    // a cloned repo can ship any of them to steer the model.
    let mut unread: Vec<String> = Vec::new();
    if let Some(pilot) = load_pilot(&cwd) {
        if config.project_trusted {
            let section = prompt::pilot_section(&pilot);
            breakdown.pilot = estimate_text(&section);
            system_prompt.push_str(&section);
        } else {
            unread.push("PILOT.md".into());
        }
    }
    match load_instruction_files(
        &cwd,
        &config.defaults.instruction_files,
        config.project_trusted,
    ) {
        InstructionFiles::Read(files) => {
            for (name, text) in &files {
                let section = prompt::instructions_section(name, text);
                breakdown.instructions += estimate_text(&section);
                system_prompt.push_str(&section);
            }
            breakdown.instruction_names = files
                .iter()
                .map(|(n, _)| n.as_str())
                .collect::<Vec<_>>()
                .join(", ");
        }
        InstructionFiles::Untrusted(names) => unread.extend(names),
        InstructionFiles::None => {}
    }
    let instructions_notice = untrusted_instructions_notice(&unread);
    // Global learned rules/preferences, injected in full (small, must be
    // followed every turn). Before BRAINBOX so a project `/clear --all`
    // leaves them intact.
    let mut lessons_notice = None;
    if let Some(loaded) = rocinante_core::lessons::load() {
        let section = prompt::lessons_section(&loaded.text);
        breakdown.lessons = estimate_text(&section);
        lessons_notice = loaded.notice();
        breakdown.lessons_preview = Some(loaded.text);
        system_prompt.push_str(&section);
    }
    // Only the compact head (goals + next steps) is injected; the model reads
    // the full BRAINBOX.md on demand. The full text is loaded separately for
    // the dashboard's memory panel (display only, never sent).
    // In an untrusted project only the copy Rocinante wrote itself counts.
    let brainbox_standing = brainbox::standing(&cwd, config.project_trusted);
    let brainbox_notice = (brainbox_standing == brainbox::Standing::NotOurs)
        .then(|| brainbox::NOT_OURS_NOTICE.to_string());
    if brainbox_standing == brainbox::Standing::Usable {
        if let Some(head) = brainbox::load_head(&cwd) {
            let section = prompt::brainbox_section(&head);
            breakdown.brainbox = estimate_text(&section);
            system_prompt.push_str(&section);
        }
        breakdown.memory_preview = brainbox::load(&cwd).map(|full| {
            let mut cut = full.len().min(2000);
            while !full.is_char_boundary(cut) {
                cut -= 1;
            }
            full[..cut].to_string()
        });
    }

    // Construction is cheap (no server spawns); the tool is only worth its
    // schema cost when some server's binary is actually installed.
    let lsp = Arc::new(LspManager::new(config));
    if lsp.any_available() {
        tools.register(Arc::new(LspTool::new(Arc::clone(&lsp))));
    }

    // Toolbox tools with `mcp = true` (pixelox) register their server
    // once installed.
    let toolbox_mcp = rocinante_core::toolbox::mcp_servers(config, &cwd);
    let mcp_config = if toolbox_mcp.is_empty() {
        None
    } else {
        let mut c = config.clone();
        for (name, server) in toolbox_mcp {
            c.mcp.entry(name).or_insert(server);
        }
        Some(c)
    };
    let mcp_source = mcp_config.as_ref().unwrap_or(config);
    let (mcp, mcp_tool_count) = if mcp_source.mcp.is_empty() {
        (None, 0)
    } else {
        let (manager, mcp_tools) = McpManager::connect_all(mcp_source).await;
        let count = mcp_tools.len();
        for tool in mcp_tools {
            tools.register(Arc::new(tool));
        }
        (Some(manager), count)
    };
    // All tools registered now (core + skill + lsp + mcp); size their schemas.
    breakdown.tools = rocinante_providers::tokens::estimate_messages(&[], &tools.schemas());
    let tool_count = tools.names().len();
    if tool_count > TOOL_COUNT_WARNING {
        tracing::warn!(
            tool_count,
            "many tools registered — every schema costs context and tool-calling accuracy; consider [mcp.<name>] include filters"
        );
    }

    let settings = AgentSettings {
        model: model.model.clone(),
        params: provider_factory::gen_params(config, &model, resolved.is_local),
        system_prompt,
        cwd: cwd.clone(),
        mode,
        max_iterations: 40,
        depth: 0,
        keep_tool_turns: config.context.keep_tool_turns,
    };

    let (session, resumed) = match session_choice {
        SessionChoice::New => (SessionStore::create(&cwd, &model.model)?, None),
        SessionChoice::Continue => {
            let path = SessionStore::latest(&cwd)?;
            let (store, messages) = SessionStore::resume(&path)?;
            let session_id = store.id.to_string();
            (store, Some((session_id, messages)))
        }
    };

    let mut agent = Agent::new(
        Arc::clone(&resolved.provider),
        tools,
        permissions,
        settings,
        Some(session),
        channels.events,
        channels.router,
    )
    .with_lsp(Arc::clone(&lsp))
    .with_scheduler(Arc::clone(&scheduler))
    .with_checks(rocinante_core::agent::checks::Checks::from_config(config))
    .with_hooks(rocinante_core::agent::hooks::Hooks::from_config(config))
    // Reports from side conversations, a loop's included.
    .with_crew(members)
    .with_write_gate(write_gate, "main");
    agent.set_sub_model(sub_ref);
    // Providers switched off because their API key isn't set.
    let mut notices = config.keyless_notices();
    notices.extend(instructions_notice);
    notices.extend(lessons_notice);
    notices.extend(rocinante_core::agent::hooks::Hooks::notices(config));
    notices.extend(brainbox_notice);
    // A one-shot aux prompt (brainbox/lessons/verifier) is ≤ ~6k tokens, so
    // an 8k window fits with room while shrinking the KV allocation 4×.
    const AUX_NUM_CTX: u32 = 8192;
    // Auxiliary-model resolution: config override, else the session's main
    // model (also the fallback when the override can't be resolved).
    // `clamp`: cap num_ctx at AUX_NUM_CTX for small one-shot prompts — but
    // ONLY for a model distinct from the main one (changing num_ctx for the
    // loaded main model would force an Ollama runner reload per aux call)
    // and only when the alias doesn't pin its own num_ctx.
    let resolve_aux_model = |alias: Option<&String>, what: &str, clamp: bool| match alias {
        Some(alias) => match provider_factory::resolve(config, alias) {
            Ok(r) => {
                let mut params = provider_factory::gen_params(config, &r.model, r.is_local);
                if clamp
                    && r.model.model != model.model
                    && r.model.num_ctx.is_none()
                    && let Some(c) = params.num_ctx
                {
                    params.num_ctx = Some(c.min(AUX_NUM_CTX));
                }
                (r.provider, r.model.model, params)
            }
            Err(e) => {
                tracing::warn!(alias, error = %e, "{what} model unavailable; using main model");
                (
                    Arc::clone(&resolved.provider),
                    model.model.clone(),
                    provider_factory::gen_params(config, &model, resolved.is_local),
                )
            }
        },
        None => (
            Arc::clone(&resolved.provider),
            model.model.clone(),
            provider_factory::gen_params(config, &model, resolved.is_local),
        ),
    };
    if config.brainbox.enabled {
        let (bb_provider, bb_model, bb_params) =
            resolve_aux_model(config.brainbox.model.as_ref(), "brainbox", true);
        agent = agent.with_brainbox(
            Brainbox::new(
                &cwd,
                bb_provider,
                bb_model,
                bb_params,
                config.brainbox.update_every_turns,
            )
            .with_trust(config.project_trusted)
            .with_scheduler(Arc::clone(&scheduler)),
        );
    }
    if config.context.model.is_some() {
        let (provider, model, params) =
            // Never clamp the summarizer: its input is a large transcript.
            resolve_aux_model(config.context.model.as_ref(), "context summary", false);
        agent = agent.with_summarizer(rocinante_core::agent::Summarizer {
            provider,
            model,
            params,
        });
    }
    if config.learning.enabled {
        let (provider, model, params) =
            resolve_aux_model(config.learning.model.as_ref(), "learning", true);
        agent = agent.with_lessons(
            rocinante_core::lessons::Lessons::new(
                provider,
                model,
                params,
                config.learning.update_every_turns,
            )
            .with_scheduler(Arc::clone(&scheduler)),
        );
    }
    // The critic: pinned by `[scrutiny] model`, else the main model reviews
    // itself (and follows /model).
    let critic = match &config.scrutiny.model {
        Some(name) => match provider_factory::critic_model(config, name, &model.model) {
            Ok(c) => Some(c),
            Err(e) => {
                tracing::warn!(error = %e, "critic model unavailable");
                notices.push(format!("critic {name} unavailable; self-scrutiny"));
                None
            }
        },
        None => None,
    };
    let critic_display = critic.as_ref().map(|c| c.display.clone());
    agent = agent.with_scrutiny(
        Scrutiny::from_config(&config.scrutiny, critic, cwd.clone())
            .with_scheduler(Arc::clone(&scheduler)),
    );
    if let Some(hint) = cloud_429_hint(config, &main_ref) {
        notices.push(hint);
    }
    notices.extend(memory_notices);
    let resume = match resumed {
        None => None,
        Some((session_id, messages)) => {
            let info = ResumeInfo {
                session_id,
                message_count: messages.len(),
                mid_turn: ends_mid_turn(&messages),
            };
            agent = agent.with_resumed_messages(messages);
            Some(info)
        }
    };

    // An agent whose profile is byte-identical to the injected built-in was
    // injected (injection is `or_insert`, so user definitions always differ
    // or win outright); everything else is user-created. Built-ins stay
    // invocable but only surface in the sidebar while in use.
    let injected: std::collections::HashSet<&str> =
        rocinante_core::config::builtin_agents_for(config)
            .into_iter()
            .filter(|(name, profile)| config.agents.get(*name) == Some(profile))
            .map(|(name, _)| name)
            .collect();
    let (builtin_agent_names, agent_names): (Vec<String>, Vec<String>) = config
        .agents
        .keys()
        .cloned()
        .partition(|name| injected.contains(name.as_str()));

    let session_info = rocinante_tui::SessionInfo {
        agents: agent_names,
        builtin_agents: builtin_agent_names,
        skills: skill_names,
        mcp_tools: mcp_tool_count,
        lsp_available: lsp.any_available(),
        num_ctx: model.num_ctx.unwrap_or(config.defaults.num_ctx),
        version: env!("CARGO_PKG_VERSION"),
        resumed: resume.is_some(),
        breakdown,
        scrutiny: rocinante_tui::ScrutinyView {
            answers: agent
                .scrutiny()
                .map_or(rocinante_core::config::AnswerScrutiny::Off, |s| s.answers),
            work: agent.scrutiny().is_some_and(|s| s.work),
            show: config.scrutiny.show,
            critic: critic_display,
            when_on: config.scrutiny.thinking_levels(),
        },
        crew: if crew.is_some() {
            config.agents.keys().cloned().collect()
        } else {
            Vec::new()
        },
    };

    // No point calling a PILOT.md stale when it isn't read.
    let pilot_stale = config
        .project_trusted
        .then(|| pilot_staleness(&cwd))
        .flatten();
    let trust_notice = (!config.untrusted_stripped.is_empty()).then(|| {
        format!(
            "this project's config set {} — ignored because the project isn't trusted. Run /trust to allow them (restart after).",
            // Code quotes keep keys like `local_model_dir` intact in Markdown.
            config
                .untrusted_stripped
                .iter()
                .map(|k| format!("`{k}`"))
                .collect::<Vec<_>>()
                .join(", ")
        )
    });
    // Snapshot the project's files+dirs once for the TUI `@` autocomplete
    // (gitignore-aware, capped). Best-effort — an empty list just disables it.
    let project_files = rocinante_core::tools::list_project_paths(&cwd, 10_000);
    Ok(FrontendSetup {
        agent,
        frontend,
        events,
        model: display_model,
        cwd,
        resume,
        catalog,
        config: shared_config,
        main_model,
        subagent_model,
        mcp,
        lsp,
        session_info,
        project_files,
        pilot_stale,
        trust_notice,
        notices,
        crew,
        loops,
    })
}

/// Startup hint after Ollama Cloud rejected a request (429) in an earlier
/// session, while `cloud_concurrency` is still the conservative default.
fn cloud_429_hint(config: &Config, main: &ModelRef) -> Option<String> {
    use rocinante_core::config::ProviderConfig;
    if !rocinante_core::state::load().cloud_429_seen {
        return None;
    }
    let default_cap = config.providers.values().any(|p| {
        matches!(p, ProviderConfig::Ollama { cloud_concurrency, .. } if *cloud_concurrency <= 3)
    });
    (default_cap && main.ollama).then(|| {
        "Ollama Cloud rejected a request for concurrency (429) in an earlier session. \
         If your plan allows more (Max and Team: 10 at once), run /config set cloud_concurrency 10"
            .to_string()
    })
}

/// Root-level files whose change usually invalidates PILOT.md's guidance
/// (build commands, architecture, description).
const PILOT_INPUTS: &[&str] = &[
    "README.md",
    "Cargo.toml",
    "package.json",
    "pyproject.toml",
    "setup.py",
    "go.mod",
    "pom.xml",
    "build.gradle",
    "Makefile",
    "CMakeLists.txt",
    "Gemfile",
    "composer.json",
    "mix.exs",
];

/// A notice when PILOT.md predates a build manifest or the README: the
/// project has moved since /init last wrote it. Purely advisory — mtime
/// comparison only, no file contents read.
fn pilot_staleness(cwd: &std::path::Path) -> Option<String> {
    let pilot = std::fs::metadata(cwd.join(".rocinante/PILOT.md"))
        .and_then(|m| m.modified())
        .ok()?;
    let changed: Vec<&str> = PILOT_INPUTS
        .iter()
        .copied()
        .filter(|name| {
            std::fs::metadata(cwd.join(name))
                .and_then(|m| m.modified())
                .is_ok_and(|t| t > pilot)
        })
        .collect();
    if changed.is_empty() {
        None
    } else {
        Some(format!(
            "PILOT.md may be stale — {} changed since it was written; run /init to refresh",
            changed.join(", ")
        ))
    }
}

/// What the project keeps for coding agents in general.
#[derive(Debug, PartialEq)]
enum InstructionFiles {
    None,
    /// (file name, text) for each file read, within the size cap.
    Read(Vec<(String, String)>),
    /// Found, but the project isn't trusted.
    Untrusted(Vec<String>),
}

/// Read `[defaults] instruction_files` (AGENTS.md, CLAUDE.md) from the
/// project root. Plain file names only. A file that is the same as one
/// already read (a symlink, the same text) or holds only `@file` pointers
/// (a CLAUDE.md that imports AGENTS.md) is left out. All of them together
/// are capped, like PILOT.md.
fn load_instruction_files(
    cwd: &std::path::Path,
    names: &[String],
    trusted: bool,
) -> InstructionFiles {
    const CAP: usize = 8192;
    let mut found: Vec<(String, std::path::PathBuf, String)> = Vec::new();
    for name in names {
        let name = name.trim();
        if name.is_empty() || name.contains(['/', '\\']) || name == "." || name == ".." {
            continue;
        }
        let path = cwd.join(name);
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let real = path.canonicalize().unwrap_or(path);
        let only_pointers = text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .all(|l| l.trim_start().starts_with('@'));
        let seen = found
            .iter()
            .any(|(_, p, t)| *p == real || t.trim() == text.trim());
        if !only_pointers && !seen {
            found.push((name.to_string(), real, text));
        }
    }
    if found.is_empty() {
        return InstructionFiles::None;
    }
    if !trusted {
        return InstructionFiles::Untrusted(found.into_iter().map(|(n, _, _)| n).collect());
    }
    let mut left = CAP;
    let mut read = Vec::new();
    for (name, _, text) in found {
        if left == 0 {
            tracing::warn!("{name} not read: the instruction files are over {CAP} bytes");
            break;
        }
        if text.len() <= left {
            left -= text.len();
            read.push((name, text));
        } else {
            let mut cut = left;
            while !text.is_char_boundary(cut) {
                cut -= 1;
            }
            left = 0;
            let kept = format!(
                "{}\n[{name} is cut short here; read the file for the rest]",
                &text[..cut]
            );
            read.push((name, kept));
        }
    }
    InstructionFiles::Read(read)
}

/// The startup notice for project instructions left unread because the
/// project isn't trusted.
fn untrusted_instructions_notice(names: &[String]) -> Option<String> {
    let (these, them) = match names {
        [] => return None,
        [one] => (one.clone(), "it"),
        [rest @ .., last] => (format!("{} and {last}", rest.join(", ")), "them"),
    };
    Some(format!(
        "{these} not read: this project isn't trusted, and a cloned repo's instructions \
         could steer the model. Run /trust to read {them} (restart after)."
    ))
}

/// Read `.rocinante/PILOT.md` for system-prompt injection, capped so a
/// runaway file can't eat the context budget.
fn load_pilot(cwd: &std::path::Path) -> Option<String> {
    const CAP: usize = 8192;
    let content = std::fs::read_to_string(cwd.join(".rocinante/PILOT.md")).ok()?;
    if content.trim().is_empty() {
        return None;
    }
    if content.len() > CAP {
        let mut cut = CAP;
        while !content.is_char_boundary(cut) {
            cut -= 1;
        }
        tracing::warn!("PILOT.md exceeds {CAP} bytes; truncated for context");
        Some(format!("{}\n[PILOT.md truncated]", &content[..cut]))
    } else {
        Some(content)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    fn set_mtime(path: &std::path::Path, time: SystemTime) {
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(time)
            .unwrap();
    }

    #[test]
    fn pilot_staleness_flags_newer_manifests() {
        let dir = tempfile::tempdir().unwrap();
        let pilot = dir.path().join(".rocinante/PILOT.md");
        std::fs::create_dir_all(pilot.parent().unwrap()).unwrap();
        std::fs::write(&pilot, "# guide").unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "[package]").unwrap();

        // Manifest older than PILOT.md → fresh.
        set_mtime(
            &dir.path().join("Cargo.toml"),
            SystemTime::now() - Duration::from_secs(3600),
        );
        assert!(pilot_staleness(dir.path()).is_none());

        // PILOT.md older than the manifest → stale, naming the file.
        set_mtime(&pilot, SystemTime::now() - Duration::from_secs(7200));
        let notice = pilot_staleness(dir.path()).unwrap();
        assert!(notice.contains("Cargo.toml"), "{notice}");
        assert!(notice.contains("/init"), "{notice}");
    }

    #[test]
    fn agent_instruction_files_are_read_only_when_trusted() {
        let dir = tempfile::tempdir().unwrap();
        let names = vec!["AGENTS.md".to_string(), "CLAUDE.md".to_string()];
        let load = |trusted| load_instruction_files(dir.path(), &names, trusted);
        assert_eq!(load(true), InstructionFiles::None);
        std::fs::write(
            dir.path().join("AGENTS.md"),
            "Run `make test` before you finish.\n",
        )
        .unwrap();
        // A CLAUDE.md that only imports AGENTS.md adds nothing.
        std::fs::write(dir.path().join("CLAUDE.md"), "@AGENTS.md\n").unwrap();
        assert_eq!(
            load(true),
            InstructionFiles::Read(vec![(
                "AGENTS.md".into(),
                "Run `make test` before you finish.\n".into()
            )])
        );
        assert_eq!(
            load(false),
            InstructionFiles::Untrusted(vec!["AGENTS.md".into()])
        );
        // Its own text: both are read.
        std::fs::write(dir.path().join("CLAUDE.md"), "Use pnpm.\n").unwrap();
        let InstructionFiles::Read(files) = load(true) else {
            panic!("expected both files");
        };
        assert_eq!(files.len(), 2);
        // Only plain names in the project root.
        let outside = vec!["../secret.md".to_string(), "sub/AGENTS.md".to_string()];
        assert_eq!(
            load_instruction_files(dir.path(), &outside, true),
            InstructionFiles::None
        );
        // Over the cap, the rest is cut with a pointer to the file.
        std::fs::write(dir.path().join("AGENTS.md"), "x".repeat(10_000)).unwrap();
        let InstructionFiles::Read(files) = load(true) else {
            panic!("expected AGENTS.md");
        };
        assert_eq!(files.len(), 1, "nothing left for CLAUDE.md");
        assert!(
            files[0]
                .1
                .ends_with("[AGENTS.md is cut short here; read the file for the rest]")
        );
    }

    #[test]
    fn the_untrusted_notice_names_every_file_left_unread() {
        let names = |n: &[&str]| n.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(untrusted_instructions_notice(&[]), None);
        let one = untrusted_instructions_notice(&names(&["PILOT.md"])).unwrap();
        assert!(
            one.starts_with("PILOT.md not read: ") && one.contains("to read it "),
            "{one}"
        );
        let three =
            untrusted_instructions_notice(&names(&["PILOT.md", "AGENTS.md", "CLAUDE.md"])).unwrap();
        assert!(
            three.starts_with("PILOT.md, AGENTS.md and CLAUDE.md not read: ")
                && three.contains("to read them "),
            "{three}"
        );
    }

    #[test]
    fn pilot_staleness_none_without_pilot() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "[package]").unwrap();
        assert!(pilot_staleness(dir.path()).is_none());
    }
}
