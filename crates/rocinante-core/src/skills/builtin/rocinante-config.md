---
name: rocinante-config
description: "Create or update Rocinante's own config file (~/.rocinante/config.toml, TOML): add or change model aliases and num_ctx, local GGUF models (local_model_dir, the embedded llama.cpp), define providers (ollama, openai, anthropic, gemini, bedrock, xai/Grok, nvidia, systemone decision APIs such as TypeSafe jev, OpenJev, Ollama and NVIDIA), subagent profiles, permission allow/deny rules, skill directories, MCP servers, LSP servers, brainbox settings, context hygiene (summary model, tool-result pruning), scrutiny (critic model, answer review), concurrency (cloud_concurrency, num_parallel), the crew, the decision model ([decisions]: a decision GGUF, a System One model or a chat model, and questions per payload), the toolbox, and /talk voice ([voice]: speech model, pause length, replies read aloud, reply voice, ElevenLabs voices, wake word). Use when asked to change Rocinante configuration, add a model alias, set a context window, tune temperature, or wire up a provider, MCP server, or LSP server."
---

# Rocinante configuration

Rocinante layers config: built-in defaults → user file → project file → `ROCINANTE_*` env vars. Later wins.
The task prompt gives you the EXACT absolute path to the user config file. Use that path verbatim in every tool call. Never write `~` — the file tools do not expand it. The path is pre-computed for your operating system, so it is already correct on Windows, macOS, and Linux.

Work in this exact order:

1. **Read the file first.** Use the `read` tool with the absolute path from the task. If the file does not exist, you will create it in step 2 — do not treat a missing file as an error.
2. **Make the change.**
   - File exists: use the `edit` tool. Copy the exact existing text into old_string. To add a new section, append it — put old_string as the last existing line and new_string as that line plus the new section.
   - File does not exist: use the `write` tool with the full new content. If write fails because the directory is missing, create it with the `bash` tool (`mkdir -p` the parent directory), then write again.
3. **Copy the matching snippet below** and replace every FILL_IN. Do not invent keys that are not in the snippets.
4. **Re-read the file** with the `read` tool and check the TOML shape: section headers like `[models]` or `[mcp.name]`, strings in double quotes, numbers bare.
5. **Report** exactly what changed. Tell the user: new model aliases appear in `/model` immediately; every other section applies on the next launch.

## Snippets

**Model alias** (the most common request — alias shows in `/model` instead of the raw tag):

```toml
[models]
FILL_IN_ALIAS = { provider = "ollama", model = "FILL_IN_MODEL_TAG", num_ctx = FILL_IN_NUMBER }
# optional extras per alias: temperature = 0.7, top_p = 0.9, top_k = 40
```

Several aliases stack in one `[models]` section, one per line. If a `[models]` section already exists, add the line inside it — never create a second `[models]` header.

**Local GGUF model alias** (the embedded llama.cpp — the provider is the built-in `local`; `model` is the absolute path of the `.gguf` file):

```toml
[models]
FILL_IN_ALIAS = { provider = "local", model = "FILL_IN_ABSOLUTE_PATH.gguf", num_ctx = 16384 }
```

**Defaults**:

```toml
[defaults]
model = "FILL_IN_ALIAS_OR_TAG"   # model to start on when none is remembered; a /model pick wins
mode = "normal"                  # normal | auto | plan
num_ctx = 32768                  # context window for models without their own
keep_alive = "10m"
think = false
effort = "high"                  # low | medium | high
mouse = true                     # TUI: wheel scrolls what's under the pointer
local_model_dir = "FILL_IN_ABSOLUTE_PATH"   # folder of GGUF models for /localmodel ("local_model_dir" requests)
```

**Provider — local Ollama** (only needed when the server is not at localhost:11434):

```toml
[providers.ollama]
type = "ollama"
base_url = "http://FILL_IN_HOST:11434"
```

**Provider — embedded llama.cpp tuning** (built in as `local`; only add this to change threads or GPU offload):

```toml
[providers.local]
type = "llamacpp"
threads = 0                    # CPU threads; 0 = all physical cores
# gpu_layers = 99              # Apple Silicon (Metal) only
```

**Provider — cloud** (anthropic | openai | gemini):

```toml
[providers.FILL_IN_NAME]
type = "FILL_IN_TYPE"                  # "anthropic" | "openai" | "gemini"
api_key_env = "FILL_IN_ENV_VAR_NAME"   # the NAME of an environment variable, e.g. "ANTHROPIC_API_KEY"
# openai type also takes: base_url = "https://FILL_IN/v1"
```

**Provider — xAI Grok** (only needed to change it: setting `XAI_API_KEY` adds it by itself):

```toml
[providers.xai]
type = "openai"
base_url = "https://api.x.ai/v1"
api_key_env = "XAI_API_KEY"
```

**Provider — NVIDIA** (hosted models from build.nvidia.com; only needed to change it: setting `NVIDIA_API_KEY` adds it by itself). Model names are `nvidia/<publisher>/<model>`, e.g. `nvidia/nvidia/nemotron-3.5-super-vl-120b-a12b`:

```toml
[providers.nvidia]
type = "openai"
base_url = "https://integrate.api.nvidia.com/v1"
api_key_env = "NVIDIA_API_KEY"

[models]
qwen4 = { provider = "nvidia", model = "qwen/qwen4-35b-a3b" }
```

`nemotron` is a built-in alias: with `NVIDIA_API_KEY` set it is there by itself, and each release points it at NVIDIA's current Nemotron. Do NOT add `[models.nemotron]` to the file: it would replace the built-in one and never be updated. Add it only when the user asks for a different model under that name.

**Provider — Amazon Bedrock** (added by itself when AWS credentials exist; add this section only to set the region or the profile):

```toml
[providers.bedrock]
type = "bedrock"
region = "FILL_IN_REGION"      # e.g. "us-east-1"
# profile = "FILL_IN_PROFILE"  # optional: keys from this ~/.aws/credentials profile
```

Bedrock models are Bedrock model IDs: `model = "us.anthropic.FILL_IN"` or `model = "amazon.nova-pro-v1:0"`, with `provider = "bedrock"`. NEVER write AWS keys into this file.

**Subagent profile**:

```toml
[agents.FILL_IN_NAME]
description = "FILL_IN what this agent is for"
model = "FILL_IN_ALIAS"          # leave this line out to run on the main model
tools = ["read", "grep", "glob"]
max_turns = 15
```

**Another model for one built-in crew member** (naomi, miller, alex, bobbie, amos, holden, camina, avasarala, monica, ashford, fred). Write ONLY the lines below. Do NOT add `description`: with it, the profile replaces the built-in one and loses its tools and instructions.

```toml
[agents.holden]
model = "FILL_IN_ALIAS"
```

**Permissions**:

```toml
[permissions]
allow = ["Bash(cargo test:*)", "Bash(git status)"]
deny  = ["Bash(rm -rf:*)", "Read(**/*.pem)", "Read(./.env)"]
```

**Skill directories, and skills to leave out** (`hide` takes skill names, e.g. a Claude Code skill the user wants Rocinante to ignore; Claude Code itself still uses it):

```toml
[skills]
extra_dirs = ["FILL_IN_ABSOLUTE_PATH"]
hide = ["FILL_IN_SKILL_NAME"]
```

**MCP server** (set exactly one of `command` or `url`, never both):

```toml
[mcp.FILL_IN_NAME]
command = "npx"                        # stdio server: spawn a child process
args = ["-y", "FILL_IN_PACKAGE"]
# env_from = { CHILD_VAR = "HOST_ENV_VAR" }
# url = "https://FILL_IN/mcp"          # OR an HTTP server instead of command
```

**LSP server**:

```toml
[lsp.FILL_IN_LANG]
command = "FILL_IN_SERVER_BINARY"
filetypes = ["FILL_IN_EXT"]
root_markers = ["FILL_IN_MANIFEST"]
```

**Brainbox** (session memory):

```toml
[brainbox]
enabled = true
update_every_turns = 5
# model = "FILL_IN_ALIAS"    # optional cheaper model for updates
```

**Context hygiene** (compaction summaries and tool-result pruning):

```toml
[context]
# model = "FILL_IN_ALIAS"    # optional cheaper model for compaction summaries
keep_tool_turns = 3          # stub tool results older than this many turns; 0 = off
```

**Learning** (global learned rules/preferences in `~/.rocinante/LESSONS.md`):

```toml
[learning]
enabled = true
update_every_turns = 0       # 0 = capture only at session end (default)
# model = "FILL_IN_ALIAS"    # optional cheaper model for the capture pass
```

**Scrutiny** (a critic reviews answers and finished work before the user sees them). If the file already has a `[verification]` section, edit that one instead (it is the old name of the same table; `auto` there means `work`) — never have both:

```toml
[scrutiny]
# enabled = true             # start every session with critical thinking on (default: off; /thinking toggles it)
answers = "substantial"      # off | substantial | all
work = true                  # review completed edits/commands
# model = "FILL_IN_ALIAS"    # critic model; unset = the main model reviews itself
show = "badge"               # hidden | badge | findings
max_revisions = 1
max_iterations = 3           # corrective fix passes for work (0 = report only)
# check_command = "FILL_IN"  # trusted test/build cmd (e.g. cargo test); runs in the project dir
timeout_secs = 60
```

**Concurrency** ("set cloud_concurrency 10" means this; Ollama Cloud allows 3 at once on pay-as-you-go and Pro, 10 on Max and Team). Keys go in the provider's own section; if `[providers.ollama]` does not exist yet, create it with `type = "ollama"`:

```toml
[providers.ollama]
type = "ollama"
cloud_concurrency = FILL_IN_NUMBER   # concurrent :cloud requests
# num_parallel = "auto"              # or a number: requests one local model serves at once
# max_loaded_models = "auto"         # or a number: local models resident at once
```

For a cloud provider (openai, anthropic, gemini, bedrock) the key is `concurrency = FILL_IN_NUMBER` inside its `[providers.NAME]` section.

**Crew** (persistent subagents):

```toml
[crew]
persistent = true            # false = a fresh subagent per task call
max_idle = "30m"             # forms like 30m, 2h
copies = true                # false = agents that change files take turns in the project
```

**Decisions** (the model that makes decisions, and how many questions it gets at once):

```toml
[decisions]
model = "FILL_IN_MODEL"      # a decision GGUF (local/FILE_NAME_WITHOUT_.gguf, runs inside Rocinante), a System One model (typesafe/jev-latest), Google's gemini/gemini-decision-2, or any chat model
batch_size = 16              # questions per payload; raise only if the user says their model handles more
```

A decision model behind a System One API (OpenJev, Ollama, NVIDIA's API, or llama-server running a decision model). Hosted jev needs only `TYPESAFE_API_KEY` set: the `typesafe` provider switches on by itself. Google's Gemini Decision 2 needs no provider block either: with `GEMINI_API_KEY` set, use `model = "gemini/gemini-decision-2"`. Neither does a decision model on Ollama: `model = "ollama/clef:cloud"` works on the usual Ollama provider (Rocinante asks Ollama which models decide).

```toml
[providers.FILL_IN_NAME]
type = "systemone"
base_url = "FILL_IN_URL"     # OpenJev: http://127.0.0.1:8000, llama-server: http://127.0.0.1:8080, NVIDIA: https://integrate.api.nvidia.com
# api_key_env = "FILL_IN_VAR" # only when the server wants a key (NVIDIA: NVIDIA_API_KEY)

[decisions]
model = "FILL_IN_NAME/jev-latest"
```

**Toolbox** (external CLIs such as ferraus and pixelox installed on first use):

```toml
[toolbox]
auto_install = "ask"         # ask | never | always (always only in auto mode)
# dir = "FILL_IN_ABSOLUTE_PATH"   # default ~/.rocinante/bin

[toolbox.tools.pixelox]
mcp = true                   # also register pixelox's MCP server once installed
```

**Voice** (`/talk` speech input; applies the next time `/talk` starts):

```toml
[voice]
stt_model = "base.en"        # tiny.en (fastest, older machines) | base.en | small.en (most accurate)
pause_ms = 800               # quiet (ms) that ends what the user said; 1200 if /talk cuts them off
speak = true                 # false = never read replies aloud
# voice = "FILL_IN_VOICE_NAME"   # reply voice: "Zoey", "Easton", "Maeve" or "Alfie"; unset = default
tts = "phonon"               # phonon (default, on this machine) | elevenlabs (sends reply text to ElevenLabs)
# elevenlabs_voice = "FILL_IN_NAME_OR_VOICE_ID"   # only with tts = "elevenlabs"
# elevenlabs_model = "eleven_flash_v2_5"
wake_word = "Roci"           # "" = no wake word (everything heard is sent)
awake_secs = 30              # quiet (s) before the wake word is needed again
interrupt = true             # saying the wake word stops a reply being read aloud
fillers = true               # false = no "let me think about that" lines while a spoken turn is quiet
```

To change the voice or teach a wake word, tell the user to type `/talk voice <name>` or `/talk wake <word>`: those commands download the voice or record the word and write `[voice]` themselves. NEVER write `wake_aliases` by hand. For `tts = "elevenlabs"`, the key goes in the `ELEVENLABS_API_KEY` environment variable — NEVER in this file; check it with the `bash` tool (`echo ${ELEVENLABS_API_KEY:+set}`) and tell the user if it is missing.

**Browser** (the `browser` tool; applies to the next session):

```toml
[browser]
enabled = true               # false = no browser tool
# path = "FILL_IN_ABSOLUTE_PATH"   # Chrome, Chromium, Edge or Brave; unset = found automatically
# headless = true            # hide the window; unset = hidden only with no display
```

## Rules

- Use the exact absolute path from the task prompt in every tool call. Never `~`.
- NEVER write an API key into the file. `api_key_env` takes the NAME of an environment variable, nothing else. If the user pastes a raw key (starts with `sk-`, `AIza`, or similar), refuse to store it and tell them to `export` it in their shell instead.
- Only add a cloud provider whose environment variable is actually set (check with the `bash` tool: `echo ${FILL_IN_ENV_VAR:+set}`). Rocinante refuses to load a config that names an unset key variable, which would break the whole file.
- Read the file before editing it. Never delete, rewrite, or reformat sections unrelated to the request.
- Re-read the file after every edit to verify it.
- Edit the user-wide file from the task prompt unless the user explicitly says "for this project" — then use `.rocinante/config.toml` inside the project directory instead.
- An MCP server sets exactly one of `command` or `url`.
- After any change, tell the user: model aliases show in `/model` immediately; other sections apply on the next launch.
