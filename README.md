# Rocinante

An ironman suit for local models. Rocinante is a terminal coding agent that
runs an Ollama model or a GGUF file on your machine — or, with no Ollama and
an `NVIDIA_API_KEY`, one of NVIDIA's hosted models (picked on first launch,
remembered thereafter) as its
main brain and lets it **delegate subtasks to other models** — local or cloud — through
configurable subagent profiles. Claude Code-style operation (tools, skills,
permission modes, sessions), Opencode-style terminal experience, written in
Rust.

> *Rocinante: Don Quixote's horse — an ordinary steed carrying outsized
> ambitions, which is exactly the point.*

## Screenshots

The landing screen — a two-tone wordmark over one prominent input box:

![Rocinante landing screen](rocinante-landing.png)

The chat view, with the live right sidebar (model, mode, tokens, agents,
skills, session):

![Rocinante chat view with sidebar](rocinante-inner.png)

The mouse wheel scrolls whatever is under the pointer — the conversation, the
right pane, or your earlier prompts over the input box. Select text with
Shift+drag (Option+drag on macOS) and copy it with your OS shortcut, or turn
mouse capture off with `/mouse off` for plain click-drag selection. Pastes
(including multi-line) arrive in the input box intact and don't submit until
you press Enter.

Full documentation: **[djynnius.github.io/rocinante](https://djynnius.github.io/rocinante/)**.

## Features

- **Agent loop** with core tools: `read`, `write`, `edit`, `bash`, `grep`,
  `glob` (ripgrep engine built in, `.gitignore`-aware), `web_search` and
  `web_fetch`
- **Delegation**: a `task` tool exposing subagent profiles from your config —
  the main agent decides when to hand work to a scout model, a cloud
  heavyweight, or any other configured specialist. A startup model inventory
  (sizes, parameter counts, local vs cloud cost) is briefed into the prompt
  so it delegates each subtask to the cheapest adequate model — or pin every
  subagent to one model with `/submodel`
- **Effort tiers**: `/effort low|medium|high` (default high) maps to each
  provider's reasoning knob — Anthropic thinking budgets, OpenAI
  `reasoning_effort`, Ollama think levels
- **Providers**: Ollama (native API: `num_ctx`, `keep_alive`, structured
  outputs), plus OpenAI-compatible (OpenAI, xAI's Grok, OpenRouter, NVIDIA,
  …), Anthropic, Gemini and Amazon Bedrock (Converse) for subagents or as the
  main model
- **Embedded llama.cpp**: GGUF models run inside Rocinante, with nothing else
  to install. `/localmodel` lists your model folder (it asks for it the first
  time), `/localmodel /path/to/model.gguf` uses any file, and local models
  take aliases like any other. Tool calls use llama.cpp's own per-model
  template and parser, and the KV cache carries over between turns
- **Memory profiles**: a local model gets the largest context that fits a
  profile from Low (2 GB) to Ultra (32 GB+), picked from your machine on
  first launch, so a big `num_ctx` means "as much as fits" instead of
  running out of memory mid-reply. A model too big even with a small context
  opens the `/ram` slider; switching models frees the old one's memory
- **Talk to it**: `/talk` listens hands-free — say “Roci”, speak, pause,
  and what you said is sent as your message — and reads replies aloud in
  your pick of four voices (`/talk voices`), or any ElevenLabs voice
  with `[voice] tts = "elevenlabs"`. Say “Roci” to interrupt a reply, even
  without headphones (what it plays is taken out of what it hears);
  `/talk wake <word>` teaches your own wake word. `/talk Donald` tells the
  model who it is talking to. Both run locally and are built in:
  whisper.cpp hears you, Phonon (Gradium's 31M-parameter voice, ~10× faster
  than real time on one CPU core) answers; ~117 MB of models download on
  first use. `/talk` says plainly why it can't start over SSH or on a
  machine without a microphone
- **Sees your pages**: the `browser` tool opens the project's pages in
  Rocinante's own Chrome window (no extension; your profile is never
  touched), takes screenshots for models that can see and a text snapshot
  for those that can't, and clicks, types and scrolls to find layout bugs —
  and it stays on the project's own site
- **Modes**: `normal` (ask before edits/commands), `auto` (hands-off — only
  deny rules block), `plan` (read-only deep analysis that anticipates issues
  and their solutions, and asks up to 5 clarifying questions once before
  presenting a plan) — with allow/deny rules like `Bash(cargo test:*)`
- **Tool-call repair**: local models drift; malformed calls are scraped from
  prose, schema-validated, bounced back with errors, and as a last resort
  forced through Ollama's constrained decoding
- **Sessions**: append-only JSONL transcripts, `-c/--continue` to resume,
  and continuous context hygiene — old tool outputs collapse to one-line
  stubs, background summarization kicks in at 60% of budget (no mid-turn
  stalls), and structured summaries keep paths/commands/errors verbatim.
  Standing context stays lean too: the skills index is a short trigger line
  per skill, tool output caps are sized to the context window, and BRAINBOX
  injects only its head (read in full on demand).
  `/context` opens a live grid of what fills the window, by category;
  `/clear` resets the conversation (`/clear --all` also wipes BRAINBOX.md)
- **Skills**: 50 built-ins plus SKILL.md-compatible discovery of your Claude
  Code skills (`~/.claude/skills`, `~/.claude/plugins`, project
  `.claude/skills`) with zero config; the `skill-maker` built-in can create
  new skills or install them from git, usable in the same session
- **Web pages that work offline**: three.js and Vue ship inside the binary —
  the `threejs` skill builds 3D scenes and charts, `vuejs` builds
  single-page apps and tools; both open with a double-click, need no
  internet, and are checked in a headless browser before the agent reports
- **Web research**: `web_search` and `web_fetch` are built in (no key
  needed), so the main agent searches the web, reads pages and names its
  sources; `miller` (the researcher) does it inside deep-research fan-outs
- **Data science & ML, not just code**: EDA, statistical modeling, SQL/
  DuckDB analytics, data wrangling, medallion lakehouses (bronze → silver
  star schemas → DuckLake), a full supervised-ML workflow (preprocessing →
  modeling/tuning → evaluation/calibration/SHAP), NLP (spaCy/NLTK),
  recommender systems, Quarto reports, and office/PDF deliverables (docx,
  xlsx, pptx, pdf) ship as built-in skills, with
  `avasarala` (data scientist) and `camina` (ML engineer) on the crew to
  run them
- **Self-configuring**: `/config add alias kimiko for kimi-k2.7-code:cloud
  with num_ctx 256000` — the agent edits `~/.rocinante/config.toml` for you
  (model aliases, providers, permissions, MCP/LSP servers), and new aliases
  appear in `/model` immediately, no restart
- **Self-improving**: `/remember` (and a conservative background capture)
  build a global `~/.rocinante/LESSONS.md` of your preferences and do/don't
  rules, followed across every project
- **Checks its own edits**: after a turn that edits files, Rocinante runs
  the project's check itself (`cargo check`, `go vet`, the project's `tsc`,
  a Python syntax check, or your own command) and hands the errors back to
  the model to fix, so a small model can't skip the build or claim it
  passed. A model going round in circles (the same call, the same result)
  gets told so, then stopped
- **Guards against shortcuts**: skipping git hooks (`--no-verify` and the
  like) is blocked, and loosening linter or formatter config asks first,
  even in auto mode
- **Reads AGENTS.md and CLAUDE.md** in projects you trust, so a repo's own
  agent instructions apply
- **Hooks**: run your own commands before a tool call (and block it),
  after an edit (a formatter), or when a turn ends (a notification)
- **Scrutiny**: before a substantial answer reaches you, a critic (the main
  model, or a stronger one you pin with `/scrutiny model`) checks it against
  your ask and the evidence in tool results and sends concrete defects back
  for a silent revision; only the final answer stays in your history. After
  edits or commands it also checks the work and has the agent fix gaps — up
  to 3 tries — before certifying done (`/verify` on demand, optional
  `check_command` runs your tests)
- **Audio and image work, no install step**: the ferraus (audio) and
  pixelox (image) skills ship built in; when one is needed, the `toolbox`
  tool fetches the CLI from its GitHub release, verifies its SHA-256, and
  installs it into `~/.rocinante/bin` after you approve (`/toolbox` for
  status, update, remove)
- **Decisions on the model you choose**: ask Rocinante to decide and the
  built-in `decisions` skill hands every question to `fred`, the crew's
  decider: multiple choice, pick-several, scores, true/false, yes/no,
  numbers and short answers in one request, up to 16 per payload (or your
  `[decisions] batch_size`). Decision models answer through TypeSafe's
  System One API and give their odds: a local decision GGUF (Julia-1, kev)
  runs inside Rocinante's own llama.cpp with nothing to install; hosted
  jev, OpenJev, Ollama (clef, Nemotron Decision), NVIDIA's API or
  llama-server are reached over HTTP; and Google's Gemini Decision 2 works
  with just `GEMINI_API_KEY` set. Any chat model
  works too, with every answer checked against its question. Choose one
  with `[decisions] model`
- **Crew pane**: `/collaborate` shows your persistent subagents — who is
  working on what, who is waiting for a slot — and a message feed; talk to
  any member mid-task with `@naomi …` (`/collaborate` again closes it). Each
  member you talk to gets their own colour, the crew know each other (holden
  is the captain), and any of them can answer "how do I … in Rocinante?"
  from the built-in guide. Members remember earlier delegations, so
  follow-up tasks skip re-exploration
- **Critical thinking on tap**: `/thinking` switches answer and work review
  on or off in one go (off at start, for speed); the status line always shows
  which
- **Type-ahead**: reference files with `@` (gitignore-aware autocomplete),
  queue a follow-up question mid-turn (you're asked before each runs), and
  press Esc to stop a running turn
- **Slot-aware**: every model call draws from a per-backend budget (Ollama
  Cloud's plan concurrency, a local runner's `num_parallel`, a provider's
  limit), so fan-outs queue instead of failing with 429s; the agent is told
  how many delegations can run at once, and different-model local subagents
  are serialized so two big models don't evict each other

## Install

Linux and macOS:

```sh
curl -fsSL https://raw.githubusercontent.com/djynnius/rocinante/main/install.sh | sh
```

Windows (PowerShell):

```powershell
powershell -c "irm https://raw.githubusercontent.com/djynnius/rocinante/main/install.ps1 | iex"
```

Windows on Arm gets a native Arm64 build. A release from before there was
one (pinned with `ROCINANTE_VERSION`) installs the x64 build instead,
which Windows 11 runs through its x64 emulation; its local models need
Windows 11 24H2 or later, whose emulation supports AVX2.

Both verify SHA-256 checksums against the GitHub release before installing,
never need sudo, and support `ROCINANTE_VERSION=v0.3.0` to pin a version and
`ROCINANTE_INSTALL_DIR` to choose the destination. Once installed, `/update`
inside rocinante — or `rocinante --update` from the shell, no session
needed — checks the latest release and replaces the binary in place
(same checksum verification; brew/scoop installs are pointed at their
package manager instead). Only ever runs when you invoke it. To remove
Rocinante, `/uninstall` (two-step: `/uninstall confirm` deletes the binary,
`--purge` also wipes `~/.rocinante`).

Package managers:

```sh
brew install djynnius/tap/rocinante                # macOS and Linux
scoop install https://raw.githubusercontent.com/djynnius/rocinante/main/scoop/rocinante.json
```

From source: `cargo build --release` (Rust 1.96+, plus CMake, a C++17
compiler and libclang for the embedded llama.cpp — see CONTRIBUTING.md). See
`docs/INSTALL_HOSTING.md` for the release pipeline and custom-domain setup.

## Quick start

```sh
# Prereq: Ollama running with a tool-capable model (or a cloud API key)
rocinante ask "hello"     # one-shot smoke test
rocinante                 # interactive agent in the current project
rocinante -c              # resume where you left off
```

## MCP servers

Rocinante is an MCP client (spec 2025-11-25, via the official `rmcp` SDK).
Configured servers' tools appear to the agent as `mcp__<server>__<tool>`,
behind the same permission system as everything else — allow specific ones
with rules like `allow = ["mcp__github__search_repositories"]`. Subagent
profiles can list MCP tool names too.

```toml
[mcp.github]                      # stdio: spawn a child process
command = "npx"
args = ["-y", "@modelcontextprotocol/server-github"]
env_from = { GITHUB_PERSONAL_ACCESS_TOKEN = "GITHUB_TOKEN" }  # child var ← host env var
include = ["search_repositories", "get_issue"]                # optional tool filter

[mcp.docs]                        # streamable HTTP
url = "https://example.com/mcp"
```

A server that fails to start is skipped with a warning; a hung call times
out at 60s. Keep total tool count modest (a warning fires above 25) — every
schema costs context and calling accuracy on a local main model.

## Language servers (LSP)

Rocinante speaks LSP. Servers spawn lazily per project (built-in defaults:
rust-analyzer, typescript-language-server, basedpyright/pyright, gopls —
whichever is on your PATH and matches the project), and **every edit gets
automatic diagnostics**: type errors and warnings from the language server
appear inline in the edit result within ~3 seconds, so the agent sees its
mistakes without running a build. An `lsp` tool adds
definition/references/hover/symbols lookups. Override or add servers:

```toml
[lsp.rust]
command = "rust-analyzer"
filetypes = ["rs"]
root_markers = ["Cargo.toml"]
# disabled = true    # opt out of a builtin
```

## Reviewing and committing

Edits and file writes show a **colored unified diff** in the permission
prompt before you approve them (y/allow, a/always, n/deny) — in both the
REPL and the TUI modal. `/commit` has the agent review `git status`/`git
diff`, stage exactly the related files, and write an atomic imperative
commit message.

## Extended thinking

`/think on` enables reasoning mode — Ollama's `think` flag for local
thinking models, Anthropic's thinking budget for Claude — streamed dim in
the transcript and never stored in context or sessions. In the TUI the
grey reasoning is **transient**: it shows while the model thinks, then
disappears the moment the answer begins, so it never clutters the
scrollback. `/think off` disables; `[defaults] think = true` in config
makes it the default.

## Parallel execution

When the model issues several tool calls in one message, read-only calls and
subagent delegations run **concurrently**; edits and commands stay
sequential in call order, and results always land in the transcript in the
original order. They also start early: each one runs as soon as the model
has finished emitting it, while the rest of the message is still streaming.
Write-capable subagents serialize among themselves;
read-only scouts fan out truly in parallel. Every model request takes a slot
in its backend's lane (`cloud_concurrency = 3` for Ollama Cloud by default;
set 10 on Max/Team plans), so a fan-out larger than the backend serves waits
its turn — `⏳ waiting for a model slot` — instead of being rejected.

## Loops: /loop and @ashford

A loop does something again and again, or whenever something arrives, in the
background: each one is run by an agent of its own (`ashford#1`, `ashford#2`),
so it never gets in the way of your conversation. Say it in your own words:

```
/loop 5m check git status and summarize new changes
/loop i want you to check https://example.com every 5 mins
/loop listen on localhost port 8082 for any new message
/loop listen to signal cli for new messages
```

`/loop` (or `@ashford show active loops`) lists them by number, and
`/loop stop 2` (or `@ashford cancel loop 2`) ends one. For loops you leave
alone, pair with `--mode auto` or allow rules so they don't sit waiting for a
permission. See [Loops](docs/GUIDE.md#loops) in the guide.

## Project memory: PILOT.md and BRAINBOX.md

Both live in `.rocinante/` and are injected into every session:

- **`PILOT.md`** — project instructions (Rocinante's CLAUDE.md). Run `/init`
  and the agent explores the project and writes it: what the project is,
  build/test commands, architecture map, conventions. Edit it by hand any
  time; it's loaded at startup — and if the README or a build manifest is
  newer than PILOT.md, a startup notice suggests re-running `/init`.
- **`BRAINBOX.md`** — living session memory: goals, state, decisions,
  gotchas, next steps. Refreshed **in the background** every 5 turns
  (configurable, never blocks a turn) and once more when you quit — skipped
  entirely when the background refresh already covers the session, so quit
  is usually instant.

```toml
[brainbox]
enabled = true            # default
update_every_turns = 5
model = "scout"           # optional: use a cheaper model for updates
```

## Switching models

Any model can be the main agent — local or cloud:

```sh
rocinante --model glm-5.2:cloud                      # bare Ollama tag
rocinante --model ollama                          # auto-pick from your Ollama server
rocinante --model anthropic/claude-opus-4-8       # cloud, zero config needed*
rocinante --model oracle                          # an alias from [models]
rocinante --model local/Qwen3.5-4B-Q4_0           # a GGUF from your model folder (embedded llama.cpp)
```

\* Cloud providers activate automatically when their key is in the
environment — `ANTHROPIC_API_KEY`, `GEMINI_API_KEY`, `OPENAI_API_KEY`,
`XAI_API_KEY` (Grok: `xai/…`), `NVIDIA_API_KEY` (NVIDIA's hosted models:
`nvidia/<publisher>/<model>`) or AWS credentials (Bedrock: `bedrock/…`,
with `AWS_REGION` set) — no config file required.

**No Ollama? Start on NVIDIA.** With `NVIDIA_API_KEY` set (a key is free at
[build.nvidia.com](https://build.nvidia.com)) and Ollama not running, the
first launch asks which NVIDIA model to use. Enter alone takes the
built-in `nemotron` alias (today `nvidia/nemotron-3.5-super-vl-120b-a12b`;
each release points it at NVIDIA's current Nemotron, and it is always in
`/model` while the key is set); type another name to choose
(`nemotron-3.5-lightning-30b-a3b`, `meta/llama-3.3-70b-instruct`).
Rocinante checks that the model answers before starting on it and asks
again if it doesn't; Tab goes to the GGUF files on your machine instead.
If NVIDIA later retires the model you're on, the next launch says so and
asks for another.
NVIDIA's free tier is for trying models and has request limits, and what
you send goes to NVIDIA.

Mid-session, `/model` opens a **picker overlay** listing everything
switchable (config aliases, every tag your Ollama server reports,
including signed-in `:cloud` models, and the models you used before by
their own name, such as the NVIDIA model picked at the first launch) — arrow keys to move, Enter to switch
with **conversation context preserved**, Esc to close. The current model is
preselected and tagged. `/model <number|name|provider/model>` still
switches directly without the picker. Aliased models are listed as
`kimi-k3:cloud  (kimiko)` — the real model first, alias in parens — and the
raw tag is hidden so the list isn't duplicated; while a session runs, the
sidebar and status show the **alias**. Filtering matches either name.
Ollama lists a `:cloud` tag only after it's been used once on that machine —
on a fresh install (signed in via `ollama signin`), free-type the tag and
Rocinante auto-pulls its tiny stub; it appears in the picker afterward.

## Configuration

Layered: built-in defaults → `~/.rocinante/config.toml` →
`<project>/.rocinante/config.toml` → `ROCINANTE_*` env vars. API keys are
**never** stored in config — only env-var names. You don't have to hand-edit
any of it: `/config <what you want>` has the agent write the user-wide file
for you, and bare `/config` summarizes what's currently set.

A project-local config is **untrusted by default**: its security-relevant
keys (`providers`, `mcp`, `lsp`, `agents`, `browser`, `permissions.allow`,
`skills.extra_dirs`, `defaults.mode`, `defaults.model`) are ignored so a cloned repo can't
spawn processes, redirect providers, or auto-approve tool calls at startup.
Run `/trust` to opt a project in (see the [guide](docs/GUIDE.md)); your
user-wide config is always trusted.

Web pages, API responses and MCP results are treated as **data, never
instructions**: they reach the model fenced and labelled, with HTML comments
and invisible characters removed, and once a session has read any, auto mode
asks before running commands until `/clear`. A prompt injection can steer
what the model wants to do, not what happens without you seeing it.
(`/turbo` switches all of this off, crew included, for when you want no
prompts at all: only deny rules still block, and a red warning stays under
the input box while it is on.)

```toml
[defaults]
# model = "qwen3:8b"    # start here when no model is remembered (optional)
mode = "normal"         # normal | auto | plan | turbo (no permission checks)
num_ctx = 131072        # most context wanted; local models get what fits in memory
keep_alive = "10m"

[providers.ollama]
type = "ollama"
base_url = "http://localhost:11434"

[providers.anthropic]
type = "anthropic"
api_key_env = "ANTHROPIC_API_KEY"

[providers.openrouter]
type = "openai"                       # any OpenAI-compatible endpoint
base_url = "https://openrouter.ai/api/v1"
api_key_env = "OPENROUTER_API_KEY"

[models]
glm    = { provider = "ollama", model = "glm-5.2:cloud" }
scout  = { provider = "ollama", model = "qwen3:8b", num_ctx = 16384 }
oracle = { provider = "anthropic", model = "claude-sonnet-4-5" }

# Subagent profiles the main agent can delegate to via the `task` tool
[agents.explorer]
description = "Fast read-only codebase exploration and summarization."
model = "scout"
tools = ["read", "grep", "glob"]
max_turns = 15

[agents.oracle]
description = "Escalation target for hard reasoning and design questions."
model = "oracle"
tools = ["read", "grep", "glob"]
max_turns = 10

[permissions]
allow = ["Bash(cargo check:*)", "Bash(cargo test:*)", "Bash(git status)"]
deny  = ["Bash(rm -rf:*)", "Read(**/*.pem)", "Read(./.env)"]

[skills]
# ~/.claude/skills, ~/.claude/plugins, and <project>/.claude/skills are
# scanned automatically; extra_dirs points at any other folder of skills
extra_dirs = ["~/team-skills"]
hide = ["vue"]   # leave these out of Rocinante (Claude Code still uses them)
```

## Workspace layout

| Crate | Role |
|---|---|
| `rocinante-core` | Agent loop, tools, permissions, sessions, context, skills — a pure library over event channels |
| `rocinante-providers` | `Provider` trait + Ollama/OpenAI/Anthropic/Gemini/Bedrock implementations |
| `rocinante-llama` | The embedded llama.cpp provider: GGUF models in-process (C++ shim over llama.cpp's `common`), plus whisper.cpp built on the same ggml |
| `rocinante-voice` | `/talk`: microphone capture, voice-activity detection, model downloads, the listening loop, and replies read aloud with Phonon |
| `rocinante-tui` | ratatui terminal UI |
| `rocinante-cli` | The `rocinante` binary (TUI by default, `--no-tui` for the plain REPL) |

The core emits `AgentEvent`s on a broadcast channel and receives replies on an
mpsc — every frontend (REPL, TUI, and an eventual HTTP server) is a thin
client over that pair.

## Documentation

- [Documentation site](https://djynnius.github.io/rocinante/) — the user guide as a searchable website
- [User guide](docs/GUIDE.md) — every command, full configuration reference, troubleshooting
- [Changelog](CHANGELOG.md)
- [Contributing](CONTRIBUTING.md) — build, architecture, conventions
- [Install hosting](docs/INSTALL_HOSTING.md) — release pipeline and custom-domain setup

## A note on the name (homage & disclaimer)

Rocinante was started by people who are huge fans of *The Expanse*, and the
project wears that on its sleeve: the ship's name and the crew — `holden`,
`naomi`, `amos`, `alex`, `bobbie`, `miller`, `avasarala`, and `camina` — are
an affectionate homage to the books by James S.A. Corey and the show they
inspired.

Rocinante is an independent, non-commercial open-source project. It is **not
affiliated with, endorsed by, or associated with** *The Expanse*, its authors,
its publishers, or any rights holders. All referenced names and marks belong
to their respective owners; they are used here as a tribute, not a claim.

## License

MIT — see [LICENSE](LICENSE).
