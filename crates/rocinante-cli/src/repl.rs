//! Plain-terminal REPL frontend: the debug harness and `--no-tui` mode.
//! Drives the agent purely through the AgentEvent/FrontendReply channels —
//! exactly the surface the TUI and a future server use.
//!
//! Stdin discipline: the main loop reads a line only between turns; while a
//! turn runs, stdin is free, so the event task can read the answer to a
//! permission prompt without contention.

use std::io::Write as _;
use std::sync::Arc;

use rocinante_core::agent::events::{
    Addr, AgentEvent, AskedQuestion, CrewEvent, FrontendReply, PermissionDecision, QuestionAnswer,
    SLOT_WAIT_TAG, ScrutinyKind,
};
use rocinante_core::config::{AnswerScrutiny, Config, Mode, ScrutinyShow};
use rocinante_core::interval;

use crate::setup::{self, SessionChoice};

/// One recurring `/loop` prompt; at most one per session.
struct LoopState {
    prompt: String,
    every: std::time::Duration,
    next_due: tokio::time::Instant,
}

pub async fn run(
    config: &Config,
    model: &str,
    mode: Mode,
    session_choice: SessionChoice,
) -> anyhow::Result<()> {
    let setup::FrontendSetup {
        mut agent,
        frontend,
        model,
        cwd,
        resume,
        catalog,
        main_model,
        subagent_model,
        mcp,
        lsp,
        pilot_stale,
        trust_notice,
        notices,
        crew,
        ..
    } = setup::build(config, model, mode, session_choice).await?;
    // Mutable working copies so /model can hot-reload config + catalog:
    // aliases added mid-session (e.g. via /config) appear without a restart.
    // Everything else (task tool, skills, permissions) keeps the startup config.
    let mut config: Config = config.clone();
    let mut catalog = catalog;
    // MCP server connections must outlive the session: dropping the manager
    // drops the transports, which kills the child servers mid-conversation.
    let _mcp_keepalive = mcp;
    // LSP clients likewise live for the session; shut down gracefully at
    // the end of run() so no server processes are orphaned.
    let _lsp_keepalive = Arc::clone(&lsp);
    if let Some(r) = &resume {
        println!(
            "resuming session {} ({} messages)",
            r.session_id, r.message_count
        );
        if r.mid_turn {
            println!(
                "\x1b[33mnote: previous session ended mid-turn; the model will pick up from the last completed step\x1b[0m"
            );
        }
    }

    // Ctrl+C cancels the running turn instead of killing the process.
    let interrupter = agent.interrupter();
    tokio::spawn(async move {
        loop {
            if tokio::signal::ctrl_c().await.is_err() {
                break;
            }
            interrupter.interrupt();
        }
    });

    // The printer needs the live `/scrutiny show` level.
    let show = Arc::new(std::sync::Mutex::new(
        agent.scrutiny().map_or(ScrutinyShow::Badge, |s| s.show),
    ));
    spawn_event_printer(frontend.events, frontend.replies.clone(), Arc::clone(&show));
    // What the next `/thinking` turns on: what `/thinking off` switched off,
    // or at first the `[scrutiny]` levels.
    let mut thinking_restore: Option<(AnswerScrutiny, bool)> =
        Some(config.scrutiny.thinking_levels());

    println!(
        "rocinante · {model} · {mode:?} mode · {} (Ctrl+D or /quit to exit)",
        cwd.display()
    );
    if let Some(stale) = &pilot_stale {
        println!("\x1b[33m{stale}\x1b[0m");
    }
    if let Some(trust) = &trust_notice {
        println!("\x1b[33m{trust}\x1b[0m");
    }
    for notice in &notices {
        println!("\x1b[33m{notice}\x1b[0m");
    }
    if agent.mode() == Mode::Turbo {
        println!("{}", turbo_warning());
    }

    let mut loop_state: Option<LoopState> = None;
    loop {
        // One blocking read per prompt display. When an armed loop fires we
        // keep selecting on this same handle (polling a JoinHandle is
        // cancel-safe), so a partially-typed line is never lost and the
        // prompt is not re-printed.
        let mut pending = spawn_read_line(if agent.mode() == Mode::Turbo {
            TURBO_PROMPT
        } else {
            "\x1b[1m> \x1b[0m"
        });
        let line = loop {
            let deadline = loop_state.as_ref().map(|l| l.next_due);
            tokio::select! {
                read = &mut pending => break read?,
                _ = tokio::time::sleep_until(deadline.unwrap_or_else(tokio::time::Instant::now)),
                    if deadline.is_some() =>
                {
                    let armed = loop_state.as_mut().expect("deadline implies armed loop");
                    armed.next_due = tokio::time::Instant::now() + armed.every;
                    let prompt = armed.prompt.clone();
                    println!("\x1b[36m⟳ {prompt}\x1b[0m");
                    // Submitting runs the whole turn, exactly like typed
                    // input; stdin stays free for permission prompts.
                    if let Err(e) = agent.submit(&prompt).await {
                        eprintln!("\x1b[31merror: {e}\x1b[0m");
                    }
                }
            }
        };
        let Some(line) = line else {
            break;
        };
        let line = line.trim().to_string();
        if line.is_empty() {
            continue;
        }
        if line == "/quit" || line == "/exit" {
            break;
        }
        // `@name …` talks to a crew member; the reply prints when it lands.
        if let Some(rest) = line.strip_prefix('@') {
            let (name, body) = match rest.split_once(char::is_whitespace) {
                Some((n, b)) => (n, b.trim()),
                None => (rest, ""),
            };
            if let Some(crew) = crew.as_ref().filter(|c| c.is_member(name)) {
                match body {
                    "" | "status" | "?" => println!("\x1b[90m{}\x1b[0m", crew.status_line(name)),
                    "!stop" => println!("\x1b[90m{}\x1b[0m", crew.stop(name)),
                    "report" | "report to main" => match crew.request_report(name) {
                        Ok(()) => {
                            println!("\x1b[90m{name} is writing a report for the main agent\x1b[0m")
                        }
                        Err(e) => eprintln!("\x1b[31m{e}\x1b[0m"),
                    },
                    text => {
                        if let Err(e) = crew.send_from_user(name, text) {
                            eprintln!("\x1b[31m{e}\x1b[0m");
                        }
                    }
                }
                continue;
            }
        }
        // Split "/cmd arg" on the first whitespace so /mode can't swallow /model.
        let (cmd, arg) = match line.split_once(char::is_whitespace) {
            Some((c, a)) => (c, a.trim()),
            None => (line.as_str(), ""),
        };
        match cmd {
            "/mode" | "/turbo" => {
                let was = agent.mode();
                match (cmd, arg) {
                    ("/turbo", "") if was == Mode::Turbo => agent.set_mode(Mode::Normal),
                    ("/turbo", "") | ("/turbo", "on") | (_, "turbo") => agent.set_mode(Mode::Turbo),
                    ("/turbo", "off") => agent.set_mode(Mode::Normal),
                    ("/mode", "normal") => agent.set_mode(Mode::Normal),
                    ("/mode", "auto") => agent.set_mode(Mode::Auto),
                    ("/mode", "plan") => agent.set_mode(Mode::Plan),
                    ("/mode", "") => {}
                    (_, other) => {
                        eprintln!("unknown mode `{other}` (normal | auto | plan | turbo)");
                        continue;
                    }
                }
                if agent.mode() == Mode::Turbo && was != Mode::Turbo {
                    println!("{}", turbo_warning());
                }
                println!("mode: {:?}", agent.mode());
                continue;
            }
            "/model" => {
                match rocinante_core::config::load(&cwd) {
                    Ok(fresh) => {
                        catalog = Arc::new(rocinante_core::provider_factory::catalog(&fresh).await);
                        config = fresh;
                    }
                    Err(e) => eprintln!(
                        "\x1b[33mconfig reload failed ({e:#}) — using startup config\x1b[0m"
                    ),
                }
                if arg.is_empty() {
                    println!("{}", catalog.listing(agent.model()));
                } else {
                    match setup::switch_model(&config, &main_model, catalog.pick(arg)).await {
                        Ok(target) => {
                            agent.set_model(
                                target.provider,
                                target.model,
                                target.display,
                                target.params,
                            );
                            refresh_sub_model(&mut agent, &config, &main_model, &subagent_model);
                        }
                        Err(e) => eprintln!("\x1b[31m{e:#}\x1b[0m"),
                    }
                }
                continue;
            }
            "/ram" => {
                use rocinante_core::ram;
                if arg.is_empty() {
                    println!("{}", ram::listing(ram::profile(&config)));
                } else {
                    match ram::RamProfile::parse(arg) {
                        Some(profile) => {
                            println!("{}", ram::save(profile));
                            config.defaults.ram_profile = Some(profile);
                        }
                        None => eprintln!(
                            "unknown memory profile `{arg}` (low | medium | high | xhigh | ultra)"
                        ),
                    }
                }
                continue;
            }
            "/localmodel" => {
                if let Ok(fresh) = rocinante_core::config::load(&cwd) {
                    config = fresh;
                }
                localmodel_command(&mut agent, &mut config, &main_model, arg).await;
                refresh_sub_model(&mut agent, &config, &main_model, &subagent_model);
                continue;
            }
            "/loop" => {
                match arg {
                    "" => match &loop_state {
                        Some(l) => {
                            let left = l
                                .next_due
                                .saturating_duration_since(tokio::time::Instant::now());
                            println!(
                                "loop: every {} — {} (next in {})",
                                interval::display(l.every),
                                l.prompt,
                                interval::display(std::time::Duration::from_secs(
                                    left.as_secs().max(1)
                                ))
                            );
                        }
                        None => println!("no loop armed"),
                    },
                    "stop" => {
                        if loop_state.take().is_some() {
                            println!("loop stopped");
                        } else {
                            println!("no loop armed");
                        }
                    }
                    _ => {
                        let (spec, prompt) = match arg.split_once(char::is_whitespace) {
                            Some((s, p)) => (s, p.trim()),
                            None => (arg, ""),
                        };
                        if prompt.is_empty() {
                            eprintln!("usage: /loop <interval> <prompt> | /loop stop | /loop");
                            continue;
                        }
                        match interval::parse(spec) {
                            Ok(every) => {
                                println!(
                                    "loop armed: every {} — {prompt}",
                                    interval::display(every)
                                );
                                loop_state = Some(LoopState {
                                    prompt: prompt.to_string(),
                                    every,
                                    next_due: tokio::time::Instant::now() + every,
                                });
                            }
                            Err(e) => eprintln!("\x1b[31m{e}\x1b[0m"),
                        }
                    }
                }
                continue;
            }
            "/config" => {
                if let Err(e) = agent
                    .submit(&rocinante_core::prompt::config_prompt(arg))
                    .await
                {
                    eprintln!("\x1b[31merror: {e}\x1b[0m");
                }
                continue;
            }
            "/init" => {
                if !rocinante_core::config::trust::is_trusted(&cwd) {
                    println!(
                        "\x1b[33m{}\x1b[0m",
                        rocinante_core::prompt::INIT_UNTRUSTED_NOTE
                    );
                }
                if let Err(e) = agent.submit(rocinante_core::prompt::init_prompt()).await {
                    eprintln!("\x1b[31merror: {e}\x1b[0m");
                }
                continue;
            }
            "/commit" => {
                if let Err(e) = agent.submit(rocinante_core::prompt::commit_prompt()).await {
                    eprintln!("\x1b[31merror: {e}\x1b[0m");
                }
                continue;
            }
            "/compact" => {
                // Success prints via the ContextCompacted event.
                if let Err(e) = agent.compact_now().await {
                    eprintln!("\x1b[33m{e:#}\x1b[0m");
                }
                continue;
            }
            "/clear" => {
                let all = arg == "--all";
                if !arg.is_empty() && !all {
                    eprintln!("usage: /clear | /clear --all");
                    continue;
                }
                agent.clear_context(all);
                println!(
                    "\x1b[90m{}\x1b[0m",
                    if all {
                        "context and BRAINBOX.md cleared"
                    } else {
                        "context cleared"
                    }
                );
                continue;
            }
            "/update" => {
                self_update().await;
                continue;
            }
            "/uninstall" => {
                let confirmed = arg.split_whitespace().any(|t| t == "confirm");
                let purge = arg.split_whitespace().any(|t| t == "--purge");
                if !confirmed {
                    for line in rocinante_core::selfupdate::uninstall_preview(purge) {
                        println!("\x1b[33m{line}\x1b[0m");
                    }
                } else {
                    match rocinante_core::selfupdate::uninstall_apply(purge) {
                        Ok(outcome) => {
                            for line in outcome.lines {
                                println!("{line}");
                            }
                            if outcome.removed {
                                rocinante_core::provider_factory::exit_now(0);
                            }
                        }
                        Err(e) => eprintln!("\x1b[31muninstall failed: {e:#}\x1b[0m"),
                    }
                }
                continue;
            }
            "/remember" => {
                if arg.is_empty() {
                    eprintln!("usage: /remember <a preference or rule to record>");
                } else if let Err(e) = agent
                    .submit(&rocinante_core::prompt::remember_prompt(arg))
                    .await
                {
                    eprintln!("\x1b[31merror: {e}\x1b[0m");
                }
                continue;
            }
            "/verify" => {
                agent.verify_last().await;
                continue;
            }
            "/scrutiny" => {
                scrutiny_command(&mut agent, &config, arg, &show);
                continue;
            }
            "/thinking" => {
                thinking_command(&mut agent, arg, &mut thinking_restore);
                continue;
            }
            "/toolbox" => {
                println!(
                    "\x1b[90mtoolbox {}…\x1b[0m",
                    if arg.is_empty() { "status" } else { arg }
                );
                for line in rocinante_core::toolbox::user_command(&config, arg).await {
                    println!("{line}");
                }
                continue;
            }
            "/pane" | "/collaborate" | "/collaboration" => {
                println!("panes are part of the TUI; here crew replies print as [crew] lines");
                continue;
            }
            "/trust" => {
                match rocinante_core::config::trust::trust(&cwd) {
                    Ok(true) => println!(
                        "\x1b[32mproject trusted — restart rocinante to apply its config\x1b[0m"
                    ),
                    Ok(false) => println!("project is already trusted"),
                    Err(e) => eprintln!("\x1b[31mcould not record trust: {e}\x1b[0m"),
                }
                continue;
            }
            "/think" => {
                match arg {
                    "on" => agent.set_think(true),
                    "off" => agent.set_think(false),
                    "" => {}
                    other => {
                        eprintln!("unknown /think arg `{other}` (on | off)");
                        continue;
                    }
                }
                println!("thinking: {}", if agent.think() { "on" } else { "off" });
                continue;
            }
            "/submodel" => {
                match arg {
                    "" => {
                        let pin = subagent_model.lock().unwrap().clone();
                        println!(
                            "subagent model: {}",
                            pin.as_deref().unwrap_or("none (profiles decide)")
                        );
                    }
                    "clear" | "off" => {
                        *subagent_model.lock().unwrap() = None;
                        println!("subagent pin cleared — profiles decide again");
                    }
                    name => {
                        let name = catalog.pick(name).to_string();
                        match rocinante_core::provider_factory::resolve(&config, &name) {
                            Ok(_) => {
                                *subagent_model.lock().unwrap() = Some(name.clone());
                                println!("subagents pinned to {name}");
                            }
                            Err(e) => eprintln!("cannot pin subagents to `{name}`: {e}"),
                        }
                    }
                }
                refresh_sub_model(&mut agent, &config, &main_model, &subagent_model);
                continue;
            }
            "/effort" => {
                if !arg.is_empty() {
                    match arg.parse::<rocinante_providers::Effort>() {
                        Ok(e) => agent.set_effort(e),
                        Err(e) => {
                            eprintln!("{e}");
                            continue;
                        }
                    }
                }
                println!("effort: {}", agent.effort());
                continue;
            }
            _ => {}
        }
        if let Err(e) = agent.submit(&line).await {
            eprintln!("\x1b[31merror: {e}\x1b[0m");
        }
        // Plan-mode exit flow: the plan is on screen — offer to run it.
        if agent.mode() == Mode::Plan {
            let answer = spawn_read_line(
                "\x1b[33mplan ready — [e]xecute (normal) · [a]uto · Enter to stay in plan: \x1b[0m",
            )
            .await?;
            let switched = match answer.as_deref().map(str::trim) {
                Some("e") | Some("E") => {
                    agent.set_mode(Mode::Normal);
                    true
                }
                Some("a") | Some("A") => {
                    agent.set_mode(Mode::Auto);
                    true
                }
                _ => false,
            };
            if switched {
                println!("mode: {:?}", agent.mode());
                if let Err(e) = agent
                    .submit("Proceed with the plan you just presented.")
                    .await
                {
                    eprintln!("\x1b[31merror: {e}\x1b[0m");
                }
            }
        }
    }
    lsp.shutdown().await;
    println!();
    Ok(())
}

/// Read one answer from stdin after `prompt`; None at end of input.
async fn read_answer(prompt: &'static str) -> Option<String> {
    tokio::task::spawn_blocking(move || {
        print!("\x1b[1m{prompt}\x1b[0m");
        std::io::stdout().flush().ok();
        let mut buf = String::new();
        match std::io::stdin().read_line(&mut buf) {
            Ok(0) => None,
            Ok(_) => Some(buf),
            Err(_) => None,
        }
    })
    .await
    .unwrap_or(None)
}

/// The NVIDIA question for `--no-tui` (Ollama unusable, `NVIDIA_API_KEY`
/// set): an empty answer takes the default model, `local` moves on to the
/// models on this machine (None), and a model that doesn't answer is asked
/// for again.
async fn pick_nvidia_model(
    choices: &rocinante_core::first_run::Choices,
    provider: &str,
    config: &Config,
) -> anyhow::Result<Option<String>> {
    use rocinante_core::first_run;
    if let Some(banner) = choices.nvidia_banner() {
        println!("\x1b[33m{banner}\x1b[0m");
    }
    println!(
        "  A bare name is NVIDIA's own (nemotron-3.5-super-vl-120b-a12b); other publishers' \
         models take their prefix (meta/llama-3.3-70b-instruct). build.nvidia.com lists them."
    );
    println!("  Type `local` to use a model on this machine instead.");
    loop {
        let Some(line) = read_answer("nvidia model> ").await else {
            anyhow::bail!(first_run::NO_MODEL);
        };
        let typed = line.trim();
        if typed.eq_ignore_ascii_case("local") {
            return Ok(None);
        }
        let model = first_run::nvidia_choice(config, provider, typed);
        let shown = first_run::nvidia_shown(config, &model);
        println!("\x1b[90mconnecting to {shown} on NVIDIA…\x1b[0m");
        match first_run::check_nvidia_model(config, &model).await {
            Ok(()) => return Ok(Some(model)),
            Err(why) => eprintln!(
                "\x1b[31mCouldn't connect: {why}. Type the NVIDIA model you want to connect to.\x1b[0m"
            ),
        }
    }
}

/// The first-launch picker for `--no-tui`: a numbered list of Ollama's
/// models — or, when Ollama is down or empty, one of NVIDIA's hosted models
/// if `NVIDIA_API_KEY` is set, else the GGUF files in the model folder
/// (asking for a folder or a model file when there is none). An empty
/// answer warns once, then quits.
pub async fn pick_model(
    choices: rocinante_core::first_run::Choices,
    config: &Config,
) -> anyhow::Result<String> {
    use rocinante_core::first_run::{self, PathAnswer};

    println!("\x1b[1mSelect a model\x1b[0m (remembered for next time):");
    if let Some(provider) = choices.nvidia.clone()
        && let Some(model) = pick_nvidia_model(&choices, &provider, config).await?
    {
        return Ok(model);
    }

    let print_list = |models: &[rocinante_core::provider_factory::ModelEntry]| {
        for (i, m) in models.iter().enumerate() {
            println!("  {:>2}. {}", i + 1, m.label);
        }
    };
    if let Some(banner) = choices.banner() {
        println!("\x1b[33m{banner}\x1b[0m");
    }
    let mut models = choices.models.clone();
    print_list(&models);
    if !choices.providers.is_empty() {
        println!("  or type a full model for a configured API provider:");
        for p in &choices.providers {
            println!("      {p}/<model>");
        }
    }
    // The banner already asks for a folder when there is nothing to list.
    if first_run::EMBEDDED_LLAMA && !choices.ask_path() {
        println!("  or type a folder of GGUF models, or the path to a .gguf file.");
    }
    if choices.takes_ollama_names() {
        println!("  or type any provider/model or tag.");
    }

    let mut warned = false;
    loop {
        let Some(line) = read_answer("model> ").await else {
            anyhow::bail!(first_run::NO_MODEL);
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if warned {
                anyhow::bail!(first_run::NO_MODEL);
            }
            warned = true;
            println!(
                "\x1b[33mNo model chosen. Rocinante can't run without one and will quit: \
                 press Enter again to quit, or pick a model.\x1b[0m"
            );
            continue;
        }
        warned = false;
        // A number selects a listed model; out-of-range re-prompts.
        if let Ok(n) = trimmed.parse::<usize>() {
            match models.get(n.wrapping_sub(1)) {
                Some(m) => return Ok(m.value.clone()),
                None => {
                    eprintln!("\x1b[31mno option {n}\x1b[0m");
                    continue;
                }
            }
        }
        if first_run::is_fs_path(trimmed) {
            match first_run::answer_path(trimmed, config) {
                PathAnswer::Model(m) => return Ok(m),
                PathAnswer::Folder {
                    dir,
                    models: found,
                    saved,
                } => {
                    match saved {
                        Ok(path) => println!(
                            "\x1b[90mmodel folder remembered in {} — /localmodel lists it\x1b[0m",
                            path.display()
                        ),
                        Err(e) => {
                            eprintln!("\x1b[33mcould not remember the folder: {e}\x1b[0m")
                        }
                    }
                    println!("models in {}:", dir.display());
                    print_list(&found);
                    models = found;
                }
                PathAnswer::Retry(why) => eprintln!("\x1b[31m{why}\x1b[0m"),
            }
            continue;
        }
        if !trimmed.contains('/') && !choices.takes_ollama_names() {
            eprintln!(
                "\x1b[31m`{trimmed}` isn't a folder or a .gguf file, and Ollama isn't there to run it\x1b[0m"
            );
            continue;
        }
        // Otherwise take it as a literal model name (tag or provider/model).
        return Ok(trimmed.to_string());
    }
}

/// The `/update` flow, printing progress live. The binary swap never touches
/// the running process, so this is safe mid-session; `rocinante --update`
/// runs the same flow without starting a session.
pub(crate) async fn self_update() {
    use rocinante_core::selfupdate::{self, UpdateCheck};
    println!("checking for updates…");
    let (exe, guard) = match selfupdate::current_exe_classified() {
        Ok(v) => v,
        Err(e) => {
            eprintln!("\x1b[31mupdate failed: {e:#}\x1b[0m");
            return;
        }
    };
    if let Some(g) = guard
        && g.blocks_update()
    {
        println!("\x1b[33m{}\x1b[0m", g.advice());
        return;
    }
    match selfupdate::check().await {
        Ok(UpdateCheck::UpToDate { current }) => {
            println!("already up to date (v{current})");
        }
        Ok(UpdateCheck::Available {
            current,
            latest,
            tag,
        }) => {
            if let Some(g) = guard {
                println!("\x1b[33m{}\x1b[0m", g.advice());
            }
            println!("downloading v{latest}…");
            match selfupdate::apply(&tag, &exe).await {
                Ok(()) => println!(
                    "\x1b[32mupdated v{current} → v{latest} — the new version runs the next time rocinante starts\x1b[0m"
                ),
                Err(e) => eprintln!("\x1b[31mupdate failed: {e:#}\x1b[0m"),
            }
        }
        Err(e) => eprintln!("\x1b[31mupdate failed: {e:#}\x1b[0m"),
    }
}

/// Strip terminal control characters from untrusted text (model output, tool
/// results, fetched web content) before printing. Keeps newline and tab;
/// drops ESC and every other C0/C1 control, so a page containing `\x1b]52;…`
/// (OSC 52 clipboard write), title-set sequences, or cursor tricks can't
/// drive the user's terminal. The TUI is already safe (ratatui renders cells).
fn sanitize_terminal(s: &str) -> String {
    s.chars()
        .filter(|&c| c == '\n' || c == '\t' || !c.is_control())
        .collect()
}

/// Blocking line read off the runtime. Resolves to None on EOF. Returns the
/// JoinHandle so the caller can select against it repeatedly without losing
/// a partially-typed line.
/// Ask `ask_user`'s questions one by one at the prompt: a number picks an
/// option, Enter alone the recommended one, `-` skips, anything else is the
/// user's own answer. End of input skips the rest.
fn ask_in_line_mode(questions: &[AskedQuestion]) -> Vec<QuestionAnswer> {
    let mut answers = Vec::new();
    let total = questions.len();
    for (n, q) in questions.iter().enumerate() {
        let of = if total > 1 {
            format!(" \x1b[90m(question {} of {total})\x1b[0m", n + 1)
        } else {
            String::new()
        };
        println!(
            "\x1b[1;35m?\x1b[0m \x1b[1m{}\x1b[0m{of}",
            sanitize_terminal(&q.question)
        );
        for (i, option) in q.options.iter().enumerate() {
            let mut line = format!("  {}. {}", i + 1, sanitize_terminal(option));
            if i == 0 && q.recommended {
                line.push_str("  \x1b[1;32mRecommended\x1b[0m");
                if let Some(note) = &q.note {
                    line.push_str(&format!(" \x1b[90m— {}\x1b[0m", sanitize_terminal(note)));
                }
            }
            println!("{line}");
        }
        let how = match (q.options.len(), q.recommended) {
            (0, _) => "Write your answer; '-' skips: ".to_string(),
            (n, true) => format!("1–{n}, or write your own (Enter = 1, '-' skips): "),
            (n, false) => format!("1–{n}, or write your own ('-' skips): "),
        };
        print!("\x1b[90m{how}\x1b[0m");
        std::io::stdout().flush().ok();
        let mut buf = String::new();
        if std::io::stdin().read_line(&mut buf).unwrap_or(0) == 0 {
            println!();
            answers.resize(total, QuestionAnswer::Skipped);
            return answers;
        }
        answers.push(line_answer(buf.trim(), q));
    }
    answers
}

/// One typed reply to a question: see [`ask_in_line_mode`].
fn line_answer(typed: &str, q: &AskedQuestion) -> QuestionAnswer {
    match typed {
        "" if q.recommended && !q.options.is_empty() => QuestionAnswer::Picked(0),
        "" | "-" => QuestionAnswer::Skipped,
        t => match t.parse::<usize>() {
            Ok(n) if (1..=q.options.len()).contains(&n) => QuestionAnswer::Picked(n - 1),
            _ => QuestionAnswer::Wrote(t.to_string()),
        },
    }
}

/// The prompt while turbo is on: the mode in white on red before `> `.
const TURBO_PROMPT: &str = "\x1b[1;97;41m TURBO \x1b[0m \x1b[1m> \x1b[0m";

/// Shown when turbo comes on (the TUI keeps it under the input box).
fn turbo_warning() -> String {
    format!(
        "\x1b[1;97;41m {} /turbo leaves it. \x1b[0m",
        rocinante_core::config::TURBO_WARNING
    )
}

fn spawn_read_line(prompt_text: &'static str) -> tokio::task::JoinHandle<Option<String>> {
    tokio::task::spawn_blocking(move || {
        print!("{prompt_text}");
        std::io::stdout().flush().ok();
        let mut buf = String::new();
        match std::io::stdin().read_line(&mut buf) {
            Ok(0) => None,
            Ok(_) => Some(buf),
            Err(_) => None,
        }
    })
}

/// Tell the agent which model its subagents run on by default: the
/// `/submodel` pin, else what the profiles say — the main model for every
/// profile that pins none, so this follows `/model`.
fn refresh_sub_model(
    agent: &mut rocinante_core::agent::Agent,
    config: &Config,
    main_model: &Arc<std::sync::Mutex<String>>,
    subagent_model: &Arc<std::sync::Mutex<Option<String>>>,
) {
    let pin = subagent_model.lock().unwrap().clone();
    let main = main_model.lock().unwrap().clone();
    agent.set_sub_model(rocinante_core::provider_factory::default_sub_model(
        config,
        pin.as_deref(),
        &main,
    ));
}

/// `/localmodel` for the REPL: list the GGUF folder (asking for it the first
/// time), `<number|name|path>` switches, `dir [path]`, `alias <a> <model>`.
async fn localmodel_command(
    agent: &mut rocinante_core::agent::Agent,
    config: &mut Config,
    main_model: &Arc<std::sync::Mutex<String>>,
    arg: &str,
) {
    use rocinante_core::local_models as lm;
    let absolute = |raw: &str| {
        let p = lm::expand_tilde(raw);
        if p.is_relative() {
            std::env::current_dir().map(|d| d.join(&p)).unwrap_or(p)
        } else {
            p
        }
    };
    let (first, rest) = match arg.split_once(char::is_whitespace) {
        Some((f, r)) => (f, r.trim()),
        None => (arg, ""),
    };
    let ask_dir =
        matches!(first, "dir" | "folder") || (arg.is_empty() && lm::model_dir(config).is_none());
    if ask_dir {
        let raw = if rest.is_empty() {
            let Ok(Some(answer)) = spawn_read_line(
                "\x1b[33mWhere are your GGUF models? Folder (Enter cancels): \x1b[0m",
            )
            .await
            else {
                return;
            };
            answer.trim().to_string()
        } else {
            rest.to_string()
        };
        if raw.is_empty() {
            println!("no model folder set — `/localmodel /path/to/model.gguf` still works");
            return;
        }
        let dir = absolute(&raw);
        if !dir.is_dir() {
            eprintln!("\x1b[31m{} is not a folder\x1b[0m", dir.display());
            return;
        }
        match lm::save_model_dir(&dir) {
            Ok(path) => println!(
                "model folder: {} — saved to {}",
                dir.display(),
                path.display()
            ),
            Err(e) => eprintln!(
                "\x1b[33mcould not save the folder ({e}) — using it for this session\x1b[0m"
            ),
        }
        config.defaults.local_model_dir = Some(dir.display().to_string());
    }
    let listing = |config: &Config| -> Vec<lm::LocalModel> {
        lm::model_dir(config)
            .map(|d| lm::list(&d, config))
            .unwrap_or_default()
    };
    if arg.is_empty() || ask_dir {
        let Some(dir) = lm::model_dir(config) else {
            return;
        };
        let models = listing(config);
        if models.is_empty() {
            println!("no GGUF models in {}", dir.display());
            return;
        }
        println!(
            "local models in {} (switch with /localmodel <number|name|path>):",
            dir.display()
        );
        for (i, m) in models.iter().enumerate() {
            let current = if agent.model() == m.path.display().to_string() {
                " ← current"
            } else {
                ""
            };
            println!("  {:>2}. {}{current}", i + 1, m.label());
        }
        return;
    }
    if first == "alias" {
        let Some((alias, model)) = rest.split_once(char::is_whitespace) else {
            eprintln!("usage: /localmodel alias <alias> <model name or path>");
            return;
        };
        let file = if lm::is_path_like(model.trim()) {
            let p = absolute(model.trim());
            if p.is_file() {
                Ok(p)
            } else {
                Err(format!("no model file at {}", p.display()))
            }
        } else {
            lm::resolve(model.trim(), lm::model_dir(config).as_deref())
        };
        match file.and_then(|f| lm::save_alias(alias, &f).map(|cfg| (f, cfg))) {
            Ok((f, cfg)) => println!(
                "alias {alias} → {} (saved to {}) — /model {alias} switches to it",
                f.display(),
                cfg.display()
            ),
            Err(e) => eprintln!("\x1b[31malias not saved: {e}\x1b[0m"),
        }
        return;
    }
    let name = if let Ok(n) = arg.parse::<usize>() {
        match listing(config).get(n.wrapping_sub(1)) {
            Some(m) => m.switch_name(),
            None => {
                eprintln!("no local model #{n} — /localmodel lists them");
                return;
            }
        }
    } else if lm::is_path_like(arg) {
        format!("{}/{}", lm::PROVIDER, absolute(arg).display())
    } else if config.models.contains_key(arg) {
        arg.to_string()
    } else {
        format!("{}/{arg}", lm::PROVIDER)
    };
    match setup::switch_model(config, main_model, &name).await {
        Ok(target) => {
            agent.set_model(target.provider, target.model, target.display, target.params);
            println!(
                "\x1b[90mruns in Rocinante's embedded llama.cpp — the first reply loads the model\x1b[0m"
            );
        }
        Err(e) => eprintln!("\x1b[31m{e:#}\x1b[0m"),
    }
}

/// `/thinking [on|off|status]`: answer + work review as one switch. A bare
/// `/thinking` toggles; turning it back on restores what `off` switched off.
fn thinking_command(
    agent: &mut rocinante_core::agent::Agent,
    arg: &str,
    restore: &mut Option<(AnswerScrutiny, bool)>,
) {
    if agent.scrutiny().is_none() {
        eprintln!("critical thinking needs [scrutiny] — it is not configured");
        return;
    }
    let on = match arg {
        "" => !agent.thinking(),
        "on" => true,
        "off" => false,
        "status" | "?" => agent.thinking(),
        other => {
            eprintln!("unknown /thinking arg `{other}` (on | off | status)");
            return;
        }
    };
    if !matches!(arg, "status" | "?") {
        if on && !agent.thinking() {
            let (answers, work) = restore
                .take()
                .unwrap_or((AnswerScrutiny::Substantial, true));
            agent.update_scrutiny(|s| {
                s.answers = answers;
                s.work = work;
            });
        } else if !on && agent.thinking() {
            if let Some(s) = agent.scrutiny() {
                *restore = Some((s.answers, s.work));
            }
            agent.update_scrutiny(|s| {
                s.answers = AnswerScrutiny::Off;
                s.work = false;
            });
        }
    }
    if agent.thinking() {
        println!(
            "\x1b[35mcritical thinking: on\x1b[0m — a critic reviews answers and work before you see them (/thinking turns it off)"
        );
    } else {
        println!(
            "\x1b[90mcritical thinking: off\x1b[0m — answers and work arrive unreviewed (/thinking turns it on)"
        );
    }
}

/// `/scrutiny …` for the REPL: state, mode, critic, visibility.
fn scrutiny_command(
    agent: &mut rocinante_core::agent::Agent,
    config: &Config,
    arg: &str,
    show: &std::sync::Mutex<ScrutinyShow>,
) {
    let mut words = arg.split_whitespace();
    let (first, second) = (words.next().unwrap_or(""), words.next());
    let on = |a: AnswerScrutiny| {
        if a == AnswerScrutiny::Off {
            AnswerScrutiny::Substantial
        } else {
            a
        }
    };
    match (first, second) {
        ("", _) => {}
        ("off", None) => agent.update_scrutiny(|s| {
            s.answers = AnswerScrutiny::Off;
            s.work = false;
        }),
        ("answers", level) => {
            let level = match level {
                Some("all") => Some(AnswerScrutiny::All),
                Some("substantial") => Some(AnswerScrutiny::Substantial),
                None => None,
                Some(other) => {
                    eprintln!("unknown answers level `{other}` (substantial | all)");
                    return;
                }
            };
            agent.update_scrutiny(|s| {
                s.answers = level.unwrap_or_else(|| on(s.answers));
                s.work = false;
            });
        }
        ("work", None) => agent.update_scrutiny(|s| {
            s.answers = AnswerScrutiny::Off;
            s.work = true;
        }),
        ("all", None) => agent.update_scrutiny(|s| {
            s.answers = on(s.answers);
            s.work = true;
        }),
        ("model", Some("clear")) => agent.update_scrutiny(|s| s.set_critic(None)),
        ("model", Some(name)) => {
            match rocinante_core::provider_factory::critic_model(config, name, agent.model()) {
                Ok(critic) => agent.update_scrutiny(|s| s.set_critic(Some(critic))),
                Err(e) => {
                    eprintln!("\x1b[31mcannot use `{name}` as critic: {e}\x1b[0m");
                    return;
                }
            }
        }
        ("show", Some(level)) => {
            let level = match level {
                "hidden" => ScrutinyShow::Hidden,
                "badge" => ScrutinyShow::Badge,
                "findings" => ScrutinyShow::Findings,
                other => {
                    eprintln!("unknown show level `{other}` (hidden | badge | findings)");
                    return;
                }
            };
            *show.lock().unwrap() = level;
            agent.update_scrutiny(|s| s.show = level);
        }
        _ => {
            eprintln!(
                "usage: /scrutiny [off|answers|work|all] · /scrutiny model <name>|clear · /scrutiny show hidden|badge|findings"
            );
            return;
        }
    }
    match agent.scrutiny() {
        Some(s) => println!(
            "scrutiny: answers {:?}, work {} · critic: {} · show: {:?}",
            s.answers,
            if s.work { "on" } else { "off" },
            s.critic_display().unwrap_or("main model (self-scrutiny)"),
            s.show
        ),
        None => println!("scrutiny is not configured"),
    }
}

fn spawn_event_printer(
    mut events: tokio::sync::broadcast::Receiver<AgentEvent>,
    replies: tokio::sync::mpsc::Sender<FrontendReply>,
    show: Arc<std::sync::Mutex<ScrutinyShow>>,
) {
    tokio::spawn(async move {
        let mut mid_text = false;
        let end_text = |mid: &mut bool| {
            if *mid {
                println!();
                *mid = false;
            }
        };
        while let Ok(event) = events.recv().await {
            match event {
                AgentEvent::AssistantText { delta } => {
                    mid_text = true;
                    print!("{}", sanitize_terminal(&delta));
                    std::io::stdout().flush().ok();
                }
                AgentEvent::Thinking { delta } => {
                    // Dim; shares the streaming-text line discipline.
                    mid_text = true;
                    print!("\x1b[2m{}\x1b[0m", sanitize_terminal(&delta));
                    std::io::stdout().flush().ok();
                }
                AgentEvent::ToolCallStarted { summary, .. } => {
                    end_text(&mut mid_text);
                    println!("\x1b[36m⏺ {}\x1b[0m", sanitize_terminal(&summary));
                }
                AgentEvent::ToolFinished {
                    output_preview,
                    is_error,
                    ..
                } => {
                    end_text(&mut mid_text);
                    let (mark, color) = if is_error {
                        ("✗", "\x1b[31m")
                    } else {
                        ("✓", "\x1b[32m")
                    };
                    let first = output_preview.lines().next().unwrap_or("(no output)");
                    println!("{color}  {mark} {}\x1b[0m", sanitize_terminal(first));
                }
                AgentEvent::ToolProgress { call_id, chunk } => {
                    // Subagent activity and streaming bash output, indented
                    // under the running tool call.
                    if call_id == SLOT_WAIT_TAG {
                        end_text(&mut mid_text);
                        println!("\x1b[90m{chunk}\x1b[0m");
                    } else if call_id.starts_with("task[") {
                        end_text(&mut mid_text);
                        println!("\x1b[90m    {call_id} {}\x1b[0m", sanitize_terminal(&chunk));
                    }
                }
                AgentEvent::ContextCompacted {
                    before_tokens,
                    after_tokens,
                } => {
                    end_text(&mut mid_text);
                    println!(
                        "\x1b[90m[context compacted: ~{before_tokens} → ~{after_tokens} tokens]\x1b[0m"
                    );
                }
                AgentEvent::VerificationReport { ok, findings } => {
                    end_text(&mut mid_text);
                    if ok {
                        println!("\x1b[90m[verification: matches the ask]\x1b[0m");
                    } else {
                        println!("\x1b[33m⚠ verification found gaps:\x1b[0m");
                        println!("\x1b[33m{}\x1b[0m", sanitize_terminal(findings.trim()));
                    }
                }
                AgentEvent::ModelChanged { display, .. } => {
                    end_text(&mut mid_text);
                    println!("\x1b[90m[model: {display} — context preserved]\x1b[0m");
                }
                AgentEvent::PermissionRequested {
                    request_id,
                    summary,
                    detail,
                    ..
                } => {
                    end_text(&mut mid_text);
                    if let Some(detail) = detail {
                        for line in detail.lines() {
                            let color = match line.as_bytes().first() {
                                Some(b'+') => "\x1b[32m",
                                Some(b'-') => "\x1b[31m",
                                Some(b'@') => "\x1b[36m",
                                _ => "\x1b[90m",
                            };
                            println!("{color}{}\x1b[0m", sanitize_terminal(line));
                        }
                    }
                    let summary = sanitize_terminal(&summary);
                    let decision = tokio::task::spawn_blocking(move || {
                        print!("\x1b[33m? {summary}\x1b[0m — allow? [y]es / [a]lways / [n]o: ");
                        std::io::stdout().flush().ok();
                        let mut buf = String::new();
                        std::io::stdin().read_line(&mut buf).ok();
                        match buf.trim().to_ascii_lowercase().as_str() {
                            "y" | "yes" => PermissionDecision::Allow,
                            "a" | "always" => PermissionDecision::AlwaysAllow,
                            _ => PermissionDecision::Deny,
                        }
                    })
                    .await
                    .unwrap_or(PermissionDecision::Deny);
                    let _ = replies
                        .send(FrontendReply::Permission {
                            request_id,
                            decision,
                        })
                        .await;
                }
                AgentEvent::QuestionsAsked {
                    request_id,
                    questions,
                } => {
                    end_text(&mut mid_text);
                    let answers = tokio::task::spawn_blocking(move || ask_in_line_mode(&questions))
                        .await
                        .unwrap_or_default();
                    let _ = replies
                        .send(FrontendReply::Answers {
                            request_id,
                            answers,
                        })
                        .await;
                }
                AgentEvent::Usage(u) => {
                    tracing::info!(u.prompt_tokens, u.completion_tokens, "usage");
                }
                AgentEvent::AuxUsage(u) => {
                    tracing::info!(u.prompt_tokens, u.completion_tokens, "critic usage");
                }
                AgentEvent::DraftText { delta } => {
                    // Drafts print only when the user asked to see findings.
                    if *show.lock().unwrap() == ScrutinyShow::Findings {
                        mid_text = true;
                        print!("\x1b[2m{}\x1b[0m", sanitize_terminal(&delta));
                        std::io::stdout().flush().ok();
                    }
                }
                AgentEvent::ScrutinyVerdict {
                    kind,
                    approved,
                    revisions,
                    findings,
                } => {
                    let level = *show.lock().unwrap();
                    if level == ScrutinyShow::Hidden {
                        continue;
                    }
                    end_text(&mut mid_text);
                    match kind {
                        ScrutinyKind::Answer if revisions > 0 => {
                            let times = if revisions == 1 {
                                "once".to_string()
                            } else {
                                format!("{revisions} times")
                            };
                            let open = if approved {
                                ""
                            } else {
                                " (open findings remain)"
                            };
                            println!("\x1b[90m[scrutiny] revised {times}{open}\x1b[0m");
                        }
                        ScrutinyKind::Action if !approved => {
                            println!("\x1b[33m[scrutiny] action blocked\x1b[0m");
                        }
                        _ => {}
                    }
                    if level == ScrutinyShow::Findings && !findings.trim().is_empty() {
                        println!("\x1b[90m{}\x1b[0m", sanitize_terminal(findings.trim()));
                    }
                }
                AgentEvent::Notice { message } => {
                    end_text(&mut mid_text);
                    println!("\x1b[90m{}\x1b[0m", sanitize_terminal(&message));
                }
                // The embedded llama.cpp loading or reading a long prompt:
                // one dim line, rewritten in place, cleared when it is done.
                AgentEvent::PromptProgress { done, total } => {
                    if total == 0 {
                        eprint!("\r\x1b[90mloading model…\x1b[0m\x1b[K");
                    } else if done < total {
                        eprint!("\r\x1b[90mreading prompt {done}/{total}\x1b[0m\x1b[K");
                    } else {
                        eprint!("\r\x1b[K");
                    }
                }
                AgentEvent::Crew(CrewEvent::Message { from, to, text, .. }) => {
                    // The user's own side of crew conversations; delegations
                    // already show under their task call.
                    if matches!(to, Addr::User) || matches!(from, Addr::User) {
                        end_text(&mut mid_text);
                        println!(
                            "\x1b[36m[crew] {from} → {to}:\x1b[0m {}",
                            sanitize_terminal(text.trim())
                        );
                    }
                }
                AgentEvent::Crew(CrewEvent::MemberDropped { name, reason }) => {
                    end_text(&mut mid_text);
                    println!("\x1b[90m[crew] {name}: {reason}\x1b[0m");
                }
                AgentEvent::Error { message, .. } => {
                    end_text(&mut mid_text);
                    eprintln!("\x1b[31m! {message}\x1b[0m");
                }
                AgentEvent::TurnFinished { .. } => end_text(&mut mid_text),
                _ => {}
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::sanitize_terminal;

    #[test]
    fn a_typed_reply_picks_writes_or_skips() {
        use super::{QuestionAnswer as A, line_answer};
        use rocinante_core::agent::events::AskedQuestion;
        let q = AskedQuestion {
            question: "DB?".into(),
            options: vec!["Postgres".into(), "SQLite".into()],
            recommended: true,
            note: None,
        };
        assert_eq!(
            line_answer("", &q),
            A::Picked(0),
            "Enter takes the recommended"
        );
        assert_eq!(line_answer("2", &q), A::Picked(1));
        assert_eq!(line_answer("3", &q), A::Wrote("3".into()), "not an option");
        assert_eq!(line_answer("-", &q), A::Skipped);
        assert_eq!(
            line_answer("Redis, it's there", &q),
            A::Wrote("Redis, it's there".into())
        );
        let open = AskedQuestion {
            options: vec![],
            recommended: false,
            ..q
        };
        assert_eq!(line_answer("", &open), A::Skipped);
        assert_eq!(line_answer("1", &open), A::Wrote("1".into()));
    }

    #[test]
    fn strips_escapes_keeps_text_and_whitespace() {
        // OSC 52 clipboard write + a title-set sequence must not survive.
        let evil = "hi\x1b]52;c;ZXZpbA==\x07there\x1b]0;pwned\x07\ndone\t!";
        let clean = sanitize_terminal(evil);
        assert!(!clean.contains('\x1b'));
        assert!(!clean.contains('\x07'));
        // ESC and BEL are gone; the surrounding printable bytes remain inert.
        assert_eq!(clean, "hi]52;c;ZXZpbA==there]0;pwned\ndone\t!");
    }

    #[test]
    fn plain_text_is_unchanged() {
        assert_eq!(sanitize_terminal("normal output 123"), "normal output 123");
    }
}
