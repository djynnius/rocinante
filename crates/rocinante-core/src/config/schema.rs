use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub defaults: Defaults,
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderConfig>,
    #[serde(default)]
    pub models: BTreeMap<String, ModelConfig>,
    #[serde(default)]
    pub agents: BTreeMap<String, AgentProfileConfig>,
    #[serde(default)]
    pub permissions: PermissionsConfig,
    #[serde(default)]
    pub skills: SkillsConfig,
    #[serde(default)]
    pub brainbox: BrainboxConfig,
    /// Context hygiene: `[context]` — summarization model, pruning window.
    #[serde(default)]
    pub context: ContextConfig,
    /// `[learning]`: global learned rules/preferences.
    #[serde(default)]
    pub learning: LearningConfig,
    /// `[checks]`: the project check Rocinante runs itself at the end of a
    /// turn that edited files (`cargo check`, `go build`, `tsc`, a Python
    /// syntax check, or your own `command`), handing errors back to the
    /// model to fix.
    #[serde(default)]
    pub checks: ChecksConfig,
    /// `[[hooks]]`: your own commands, run before a tool call, after an
    /// edit, or when a turn ends. Your config's hooks and a trusted
    /// project's both run.
    #[serde(default)]
    pub hooks: Vec<HookConfig>,
    /// `[scrutiny]` (formerly `[verification]`): a critic reviews answers
    /// and completed work before the user sees them.
    #[serde(default, alias = "verification")]
    pub scrutiny: ScrutinyConfig,
    /// `[crew]`: persistent subagents for `task` and `@name` messages.
    #[serde(default)]
    pub crew: CrewConfig,
    /// `[decisions]`: the model `fred` and the `decide` tool use.
    #[serde(default)]
    pub decisions: DecisionsConfig,
    /// `[toolbox]`: external CLIs (ferraus, pixelox, …) Rocinante installs
    /// on demand.
    #[serde(default)]
    pub toolbox: ToolboxConfig,
    /// `[voice]`: `/talk` hands-free speech input.
    #[serde(default)]
    pub voice: VoiceConfig,
    /// `[browser]`: the `browser` tool (this project's pages in Chrome).
    #[serde(default)]
    pub browser: BrowserConfig,
    /// MCP servers: `[mcp.<name>]` sections.
    #[serde(default)]
    pub mcp: BTreeMap<String, McpServerConfig>,
    /// LSP servers: `[lsp.<name>]` sections, merged over builtin defaults
    /// (rust, typescript, python, go) by key.
    #[serde(default)]
    pub lsp: BTreeMap<String, LspServerConfig>,
    /// Security-relevant keys dropped from an untrusted project config (see
    /// `config::trust`). Not persisted; set at load time so the frontend can
    /// tell the user what was ignored and suggest `/trust`.
    #[serde(skip)]
    pub untrusted_stripped: Vec<String>,
    /// Whether this project is trusted (`/trust`). Not persisted; set at
    /// load time. The end-of-turn check runs the project's own build
    /// scripts, so outside auto and turbo it needs trust or an allow rule.
    #[serde(skip)]
    pub project_trusted: bool,
    /// API providers switched off at load because their credentials are
    /// missing: provider name -> why (e.g. "`NVIDIA_API_KEY` is not set").
    /// Their models are left out of model lists and fail to resolve with a
    /// clear error.
    #[serde(skip)]
    pub keyless_providers: BTreeMap<String, String>,
    /// Built-in API providers (`nvidia`, `openai`, …) Rocinante would add by
    /// itself had their key been set. They are in `keyless_providers`, so a
    /// remembered `nvidia/…` model names the missing key instead of passing
    /// for an Ollama tag, but they warn at startup only when an alias of
    /// the user's is on one.
    #[serde(skip)]
    pub quiet_keyless: BTreeSet<String>,
    /// Aliases Rocinante adds by itself (`nemotron`), not the user's.
    #[serde(skip)]
    pub builtin_models: BTreeSet<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Defaults {
    /// The model to start on when none was passed with `--model` and none
    /// is remembered from an earlier session: an alias, `provider/model`, or
    /// an Ollama tag. Unset = ask on first launch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub mode: Mode,
    pub num_ctx: u32,
    pub keep_alive: String,
    /// Extended thinking on by default (toggle in-session with /think).
    #[serde(default)]
    pub think: bool,
    /// Reasoning-effort tier (low | medium | high); switch in-session with
    /// /effort. High by default.
    #[serde(default)]
    pub effort: rocinante_providers::Effort,
    /// Inject the built-in crew agents (naomi, miller, …) into `[agents]`.
    #[serde(default = "default_true")]
    pub builtin_agents: bool,
    /// Merge the embedded skills (deep-research, code-review, …) into discovery.
    #[serde(default = "default_true")]
    pub builtin_skills: bool,
    /// TUI mouse capture: the wheel scrolls the transcript or pane under the
    /// pointer. Selecting text then needs Shift+drag (Option+drag on macOS);
    /// `/mouse` toggles it in-session.
    #[serde(default = "default_true")]
    pub mouse: bool,
    /// Folder of GGUF models for `/localmodel` (the embedded llama.cpp).
    /// Asked for the first time `/localmodel` runs; `~` is expanded.
    #[serde(default)]
    pub local_model_dir: Option<String>,
    /// How much memory a local model may take (low | medium | high | xhigh
    /// | ultra): a bigger one opens the profile slider instead of loading.
    /// Picked from this machine on first launch and saved; `/ram` changes
    /// it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ram_profile: Option<crate::ram::RamProfile>,
    /// Instruction files a project keeps for coding agents, read from the
    /// project root into the system prompt when the project is trusted.
    /// Plain file names only; `[]` reads none.
    #[serde(default = "default_instruction_files")]
    pub instruction_files: Vec<String>,
}

fn default_instruction_files() -> Vec<String> {
    vec!["AGENTS.md".into(), "CLAUDE.md".into()]
}

impl Default for Defaults {
    fn default() -> Self {
        Self {
            model: None,
            mode: Mode::Normal,
            num_ctx: 131_072,
            keep_alive: "10m".into(),
            think: false,
            effort: rocinante_providers::Effort::High,
            builtin_agents: true,
            builtin_skills: true,
            mouse: true,
            local_model_dir: None,
            ram_profile: None,
            instruction_files: default_instruction_files(),
        }
    }
}

/// The warning shown for as long as turbo is on; each frontend adds how to
/// leave it.
pub const TURBO_WARNING: &str = "⚠ TURBO: no restrictions. Every command, edit and crew action runs \
     without asking, even after web or MCP content. Only your deny rules still apply.";

/// [`TURBO_WARNING`] shorter and shorter, for narrower screens.
pub const TURBO_WARNING_SHORT: &str = "⚠ TURBO: no restrictions. Everything runs without asking (deny rules still apply). /turbo leaves it.";
pub const TURBO_WARNING_MEDIUM: &str =
    "⚠ TURBO: no restrictions, nothing asks first · /turbo leaves it";
pub const TURBO_WARNING_TINY: &str = "⚠ TURBO: no restrictions · /turbo leaves";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Normal,
    Auto,
    Plan,
    /// No permission checks: every tool call runs without asking, for the
    /// whole agent tree, even after outside content; only the user's deny
    /// rules still apply. Entered on purpose (`/turbo`, `/mode turbo`,
    /// `--mode turbo`, or the user's own config), never by Shift+Tab, and
    /// never from an untrusted project's config.
    Turbo,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
pub enum ProviderConfig {
    Ollama {
        #[serde(default = "default_ollama_url")]
        base_url: String,
        /// Concurrent requests one loaded local model serves ("auto" probes
        /// `OLLAMA_NUM_PARALLEL`, then `/api/ps`; Ollama's default is 1).
        #[serde(default)]
        num_parallel: Slots,
        /// Ollama Cloud plan concurrency shared by every `:cloud` tag:
        /// 3 on pay-as-you-go and Pro, 10 on Max and Team.
        #[serde(default = "default_cloud_concurrency")]
        cloud_concurrency: u32,
        /// Local models that may be resident at once ("auto" learns it per
        /// session, starting at 1: different-model subagents serialize).
        #[serde(default)]
        max_loaded_models: Slots,
    },
    /// Any OpenAI-compatible endpoint (OpenAI, OpenRouter, Groq, vLLM...).
    Openai {
        base_url: String,
        api_key_env: String,
        /// Concurrent requests Rocinante sends this provider.
        #[serde(default = "default_concurrency")]
        concurrency: u32,
    },
    Anthropic {
        #[serde(default = "default_anthropic_url")]
        base_url: String,
        api_key_env: String,
        #[serde(default = "default_concurrency")]
        concurrency: u32,
    },
    Gemini {
        #[serde(default = "default_gemini_url")]
        base_url: String,
        api_key_env: String,
        #[serde(default = "default_concurrency")]
        concurrency: u32,
    },
    /// Amazon Bedrock's Converse API. Signs in with a Bedrock API key (the
    /// variable `api_key_env` names) or IAM access keys (environment, or
    /// `~/.aws/credentials`). Models are Bedrock model IDs or inference
    /// profiles, e.g. `bedrock/us.anthropic.claude-…`.
    Bedrock {
        /// AWS region; unset = AWS_REGION, AWS_DEFAULT_REGION, or the
        /// profile's region in `~/.aws/config`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        region: Option<String>,
        /// Profile for keys in `~/.aws/credentials`; unset = AWS_PROFILE,
        /// else `default`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile: Option<String>,
        #[serde(default = "default_bedrock_key_env")]
        api_key_env: String,
        /// Endpoint override (a VPC endpoint, a proxy); unset = the
        /// region's `bedrock-runtime` endpoint.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_url: Option<String>,
        #[serde(default = "default_concurrency")]
        concurrency: u32,
    },
    /// A decision API (TypeSafe's System One, `POST /v1/systemone`): hosted
    /// jev at TypeSafe, a self-hosted OpenJev, or any llama-server running a
    /// decision model. It answers typed questions, not chat: use it as
    /// `[decisions] model = "<provider>/<model>"`.
    Systemone {
        #[serde(default = "default_systemone_url")]
        base_url: String,
        /// The variable holding the API key; unset = no key (a local
        /// OpenJev or llama-server).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        api_key_env: Option<String>,
        #[serde(default = "default_concurrency")]
        concurrency: u32,
    },
    /// The embedded llama.cpp: GGUF files run inside Rocinante, nothing to
    /// install. Built in as `[providers.local]`; models are `local/<name>`
    /// (see `/localmodel`).
    Llamacpp {
        /// CPU threads; 0 = the physical cores.
        #[serde(default)]
        threads: u32,
        /// Layers offloaded to the GPU where this build has one (Metal on
        /// Apple Silicon); unset = all of them.
        #[serde(default)]
        gpu_layers: Option<i32>,
    },
}

impl ProviderConfig {
    /// A zero-config Ollama provider at `base_url` with default lane sizing.
    pub fn ollama(base_url: impl Into<String>) -> Self {
        ProviderConfig::Ollama {
            base_url: base_url.into(),
            num_parallel: Slots::Auto,
            cloud_concurrency: default_cloud_concurrency(),
            max_loaded_models: Slots::Auto,
        }
    }
}

/// A slot count that is either fixed or learned at runtime: TOML `"auto"`
/// or a positive integer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Slots {
    #[default]
    Auto,
    Fixed(u32),
}

impl Serialize for Slots {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Slots::Auto => s.serialize_str("auto"),
            Slots::Fixed(n) => s.serialize_u32(*n),
        }
    }
}

impl<'de> Deserialize<'de> for Slots {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl serde::de::Visitor<'_> for V {
            type Value = Slots;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("\"auto\" or a positive integer")
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Slots, E> {
                if v.eq_ignore_ascii_case("auto") {
                    return Ok(Slots::Auto);
                }
                v.trim()
                    .parse::<u64>()
                    .map_err(|_| E::invalid_value(serde::de::Unexpected::Str(v), &self))
                    .and_then(|n| self.visit_u64(n))
            }
            fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Slots, E> {
                match u32::try_from(v) {
                    Ok(n) if n >= 1 => Ok(Slots::Fixed(n)),
                    _ => Err(E::invalid_value(serde::de::Unexpected::Unsigned(v), &self)),
                }
            }
            fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Slots, E> {
                match u64::try_from(v) {
                    Ok(n) => self.visit_u64(n),
                    Err(_) => Err(E::invalid_value(serde::de::Unexpected::Signed(v), &self)),
                }
            }
        }
        d.deserialize_any(V)
    }
}

fn default_cloud_concurrency() -> u32 {
    3
}
fn default_bedrock_key_env() -> String {
    rocinante_providers::bedrock::DEFAULT_KEY_ENV.to_string()
}

fn default_concurrency() -> u32 {
    4
}

fn default_ollama_url() -> String {
    "http://localhost:11434".into()
}
/// TypeSafe's hosted System One API (jev models).
pub const TYPESAFE_URL: &str = "https://api.typesafe.ai";

fn default_systemone_url() -> String {
    TYPESAFE_URL.into()
}

fn default_anthropic_url() -> String {
    "https://api.anthropic.com".into()
}
fn default_gemini_url() -> String {
    "https://generativelanguage.googleapis.com".into()
}

/// A model alias: which provider serves it, the real model name, overrides.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModelConfig {
    pub provider: String,
    pub model: String,
    #[serde(default)]
    pub num_ctx: Option<u32>,
    #[serde(default)]
    pub temperature: Option<f32>,
    #[serde(default)]
    pub top_p: Option<f32>,
    #[serde(default)]
    pub top_k: Option<u32>,
}

/// A subagent profile exposed through the `task` tool.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AgentProfileConfig {
    pub description: String,
    /// The model this agent runs on: an alias, `provider/model`, or an
    /// Ollama tag. Unset = whatever model the session is on (it follows
    /// `/model`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default)]
    pub tools: Vec<String>,
    #[serde(default = "default_max_turns")]
    pub max_turns: u32,
    #[serde(default)]
    pub system_prompt: Option<String>,
}

impl AgentProfileConfig {
    /// The model this profile is pinned to, or None to run on the session's
    /// main model. `main` — the alias older configs pointed every agent at —
    /// means the main model unless the config still defines a `main` alias.
    pub fn pinned_model<'a>(&'a self, config: &Config) -> Option<&'a str> {
        self.model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty() && !config.is_retired_main(m))
    }
}

fn default_max_turns() -> u32 {
    15
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PermissionsConfig {
    /// Rules like "Bash(cargo test:*)", "Read(./.env)".
    #[serde(default)]
    pub allow: Vec<String>,
    #[serde(default)]
    pub deny: Vec<String>,
    /// `[permissions.guards]`: built-in guards, on by default.
    #[serde(default)]
    pub guards: GuardsConfig,
}

/// Two moves a small model makes to get past a failing check instead of
/// fixing it. Each guard can be switched off in your own config.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GuardsConfig {
    /// Block commands that skip the project's git hooks (`--no-verify`,
    /// `core.hooksPath`, `HUSKY=0`), in every mode, turbo included.
    #[serde(default = "default_true")]
    pub git_hooks: bool,
    /// Editing linter or formatter config asks first, in auto mode too
    /// (turbo asks nothing).
    #[serde(default = "default_true")]
    pub lint_config: bool,
}

impl Default for GuardsConfig {
    fn default() -> Self {
        Self {
            git_hooks: true,
            lint_config: true,
        }
    }
}

/// One MCP server. Exactly one of `command` (stdio child process) or `url`
/// (streamable HTTP) must be set — validated at load.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct McpServerConfig {
    /// Stdio transport: executable to spawn.
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    /// Literal (non-secret) env vars for the child process.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Env vars resolved from OUR environment at spawn: child var name →
    /// host env var name. Secrets stay out of config files.
    #[serde(default)]
    pub env_from: BTreeMap<String, String>,
    /// Streamable-HTTP transport: server URL.
    #[serde(default)]
    pub url: Option<String>,
    /// Only expose these tool names (unprefixed); default = all.
    #[serde(default)]
    pub include: Option<Vec<String>>,
}

/// One LSP server: `[lsp.<name>]`. Builtin defaults exist for rust,
/// typescript, python, and go — reuse the key to override fields (unset
/// lists keep the builtin values) or set `disabled = true` to opt out.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LspServerConfig {
    /// Executable to spawn (stdio transport).
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    /// File extensions (without the dot) routed to this server.
    #[serde(default)]
    pub filetypes: Vec<String>,
    /// Files/dirs whose presence, walking upward from the edited file,
    /// marks the workspace root the server is started in.
    #[serde(default)]
    pub root_markers: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub disabled: bool,
}

/// BRAINBOX.md: living session memory (see brainbox module).
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BrainboxConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_update_every_turns")]
    pub update_every_turns: u32,
    /// Model alias for the updater; defaults to the session's main model.
    #[serde(default)]
    pub model: Option<String>,
}

fn default_true() -> bool {
    true
}
fn default_update_every_turns() -> u32 {
    5
}

impl Default for BrainboxConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            update_every_turns: 5,
            model: None,
        }
    }
}

/// Context hygiene: summarization model and tool-result pruning.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ContextConfig {
    /// Model alias for compaction summaries; defaults to the main model.
    #[serde(default)]
    pub model: Option<String>,
    /// Tool results older than this many user turns are stubbed in context
    /// (the full output stays in the session log). 0 disables pruning.
    #[serde(default = "default_keep_tool_turns")]
    pub keep_tool_turns: u32,
}

fn default_keep_tool_turns() -> u32 {
    3
}

impl Default for ContextConfig {
    fn default() -> Self {
        Self {
            model: None,
            keep_tool_turns: 3,
        }
    }
}

/// `[learning]`: the global learned-rules store (~/.rocinante/LESSONS.md).
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LearningConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Periodic signal-capture cadence in turns; 0 disables automatic
    /// capture (`/remember` still works).
    #[serde(default = "default_learning_update_every_turns")]
    pub update_every_turns: u32,
    /// Model alias for the capture pass; defaults to the main model.
    #[serde(default)]
    pub model: Option<String>,
}

fn default_learning_update_every_turns() -> u32 {
    10
}

impl Default for LearningConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            update_every_turns: default_learning_update_every_turns(),
            model: None,
        }
    }
}

/// `[checks]`: after a turn that edited files, Rocinante runs the project's
/// One `[[hooks]]` entry.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HookConfig {
    /// When it runs: `before_tool`, `after_edit` or `turn_end`.
    pub on: HookEvent,
    /// Run through the shell in the project folder. `{path}` becomes the
    /// file the call is about, quoted.
    pub command: String,
    /// `after_edit`: only files matching this glob (`*.ts`, `src/**/*.rs`).
    /// `before_tool`: only tools matching it (`bash`, `{edit,write}`,
    /// `mcp__*`). Leave it out to run for all.
    #[serde(default, rename = "match")]
    pub matches: Option<String>,
    #[serde(default = "default_hook_timeout")]
    pub timeout_secs: u64,
    /// Set by the loader: this hook came from the project's config.
    #[serde(skip)]
    pub from_project: bool,
}

fn default_hook_timeout() -> u64 {
    30
}

/// When a hook runs.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HookEvent {
    /// Before a tool call runs; a non-zero exit blocks it.
    BeforeTool,
    /// After `edit` or `write` changed a file.
    AfterEdit,
    /// When your turn ends.
    TurnEnd,
}

impl HookEvent {
    pub fn name(self) -> &'static str {
        match self {
            HookEvent::BeforeTool => "before_tool",
            HookEvent::AfterEdit => "after_edit",
            HookEvent::TurnEnd => "turn_end",
        }
    }
}

/// check itself and hands any errors back to the model, so a weak model
/// can't skip it or claim it passed.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ChecksConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Run this instead of the detected checks (through the shell, in the
    /// project directory). A trusted key: an untrusted project's config
    /// can't set it.
    #[serde(default)]
    pub command: Option<String>,
    /// How many times failing errors go back to the model before Rocinante
    /// stops and tells you. 0 reports the result without a fix pass.
    #[serde(default = "default_check_fix_rounds")]
    pub fix_rounds: u32,
    /// Per check run; a check that runs out of time counts as not run.
    #[serde(default = "default_check_timeout_secs")]
    pub timeout_secs: u64,
}

fn default_check_fix_rounds() -> u32 {
    2
}

fn default_check_timeout_secs() -> u64 {
    300
}

impl Default for ChecksConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            command: None,
            fix_rounds: default_check_fix_rounds(),
            timeout_secs: default_check_timeout_secs(),
        }
    }
}

/// `[scrutiny]`: before a turn's answer reaches the user, a critic reads
/// the ask, the draft and what the agent did, and either approves it or
/// sends findings back for a silent revision. `[verification]` and its
/// `auto` key are accepted as the old names of the table and of `work`.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ScrutinyConfig {
    /// `true` starts the session with answer and work review on. Off by
    /// default: `/thinking` turns it on with the levels below, and
    /// `/scrutiny` and `/verify` work either way.
    #[serde(default)]
    pub enabled: bool,
    /// Critic model alias or tag; unset = the active main model (follows
    /// `/model`).
    #[serde(default)]
    pub model: Option<String>,
    /// Which final answers are reviewed.
    #[serde(default)]
    pub answers: AnswerScrutiny,
    /// Review completed edits/commands (the old auto-verification).
    #[serde(default = "default_true", alias = "auto")]
    pub work: bool,
    /// Silent answer rewrites before the answer is released anyway.
    #[serde(default = "default_max_revisions")]
    pub max_revisions: u32,
    /// Corrective fix passes for work before certifying done. A first-pass
    /// success stops immediately (0 modifications).
    #[serde(default = "default_max_verify_iterations")]
    pub max_iterations: u32,
    /// Trusted test/build command run in the project dir (e.g. `cargo test`).
    /// Bypasses the permission engine — never set from an untrusted project.
    #[serde(default)]
    pub check_command: Option<String>,
    #[serde(default = "default_verify_timeout")]
    pub timeout_secs: u64,
    /// How much of the review the user sees.
    #[serde(default)]
    pub show: ScrutinyShow,
    /// Under `answers = "substantial"`, shorter answers skip review unless
    /// the turn did work or produced a plan.
    #[serde(default = "default_min_chars")]
    pub min_chars: usize,
    /// Pre-action review (phase 2): `risky` asks the critic about auto-mode
    /// commands no allow rule matched and large edits before they run.
    #[serde(default)]
    pub actions: ActionScrutiny,
    /// Line count above which an edit/write counts as risky.
    #[serde(default = "default_risky_edit_lines")]
    pub risky_edit_lines: usize,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AnswerScrutiny {
    Off,
    /// Answers of at least `min_chars`, answers of turns that did work, and
    /// plan-mode plans.
    #[default]
    Substantial,
    All,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ScrutinyShow {
    /// Nothing beyond the final answer.
    Hidden,
    /// A status-line indicator and a one-line note after a revision.
    #[default]
    Badge,
    /// The badge plus the critic's findings.
    Findings,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ActionScrutiny {
    #[default]
    Off,
    Risky,
}

fn default_verify_timeout() -> u64 {
    60
}

fn default_max_verify_iterations() -> u32 {
    3
}

fn default_max_revisions() -> u32 {
    1
}

fn default_min_chars() -> usize {
    400
}

fn default_risky_edit_lines() -> usize {
    40
}

impl ScrutinyConfig {
    /// What `/thinking` turns on: the configured answer and work levels, or
    /// both when the config switches both off.
    pub fn thinking_levels(&self) -> (AnswerScrutiny, bool) {
        if self.answers == AnswerScrutiny::Off && !self.work {
            (AnswerScrutiny::Substantial, true)
        } else {
            (self.answers, self.work)
        }
    }
}

impl Default for ScrutinyConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            model: None,
            answers: AnswerScrutiny::Substantial,
            work: true,
            max_revisions: default_max_revisions(),
            max_iterations: default_max_verify_iterations(),
            check_command: None,
            timeout_secs: default_verify_timeout(),
            show: ScrutinyShow::Badge,
            min_chars: default_min_chars(),
            actions: ActionScrutiny::Off,
            risky_edit_lines: default_risky_edit_lines(),
        }
    }
}

/// `[crew]`: subagents as long-lived members with their own context.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CrewConfig {
    /// The main agent's `task` calls go to persistent members that remember
    /// earlier tasks; `false` restores one fresh subagent per call.
    #[serde(default = "default_true")]
    pub persistent: bool,
    /// A member idle this long drops its context (`30m`, `2h`, …).
    #[serde(default = "default_max_idle")]
    pub max_idle: String,
    /// Members and one-off subagents that change files work in their own
    /// copy of the project and their changes are brought in when they
    /// finish, so they work alongside the main agent and each other. Needs a filesystem that
    /// clones files (APFS on macOS, Btrfs or XFS on Linux); elsewhere, or
    /// with `false`, they take turns changing the project itself.
    #[serde(default = "default_true")]
    pub copies: bool,
}

fn default_max_idle() -> String {
    "30m".into()
}

impl Default for CrewConfig {
    fn default() -> Self {
        Self {
            persistent: true,
            max_idle: default_max_idle(),
            copies: true,
        }
    }
}

/// `[decisions]`: which model makes decisions, and how many questions it
/// takes at once.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionsConfig {
    /// Unset, `fred` runs on the session's model like the rest of the crew;
    /// set, every decision goes to this model unless the user names another
    /// for a decision: a decision model (a local decision GGUF such as
    /// `local/Julia-1-BF16`, run in-process, or a System One API model
    /// such as `typesafe/jev-latest`), which answers in one forward pass,
    /// or any chat model, which `fred` runs on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Questions sent to the decision model in one payload (default 16);
    /// more are split across payloads. Applies to the configured decision
    /// model; another model named for a decision gets the default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_size: Option<usize>,
}

/// `[browser]`: the `browser` tool — Rocinante opens this project's pages
/// in its own Chrome window to look at them and use them.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserConfig {
    /// Offer the tool (when a Chrome-family browser is installed).
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Chrome, Chromium, Edge or Brave to run. Unset = found automatically.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Run with no window. Unset = only when there is no display (over SSH,
    /// on a server).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headless: Option<bool>,
}

impl Default for BrowserConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            path: None,
            headless: None,
        }
    }
}

/// `[voice]`: `/talk` speech input (whisper.cpp, in-process).
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct VoiceConfig {
    /// Speech model: `tiny.en` (fastest; older machines), `base.en` (the
    /// default) or `small.en` (most accurate, ~3× slower than base).
    #[serde(default = "default_stt_model")]
    pub stt_model: String,
    /// Milliseconds of quiet that end what you said. Raise it if `/talk`
    /// sends your sentence while you are still thinking.
    #[serde(default = "default_pause_ms")]
    pub pause_ms: u32,
    /// Read replies aloud when the machine has speakers.
    #[serde(default = "default_speak")]
    pub speak: bool,
    /// What reads replies aloud: `phonon` (on this machine, the default) or
    /// `elevenlabs` (ElevenLabs, with `ELEVENLABS_API_KEY`; the reply text
    /// is sent to them and uses your credits).
    #[serde(default = "default_tts")]
    pub tts: String,
    /// With `tts = "elevenlabs"`: the voice, a name (or voice ID) from your
    /// ElevenLabs library (`/talk voices` lists it). Unset: the first of
    /// ElevenLabs' own voices.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elevenlabs_voice: Option<String>,
    /// With `tts = "elevenlabs"`: the model (`eleven_flash_v2_5`, the
    /// fastest and cheapest, by default).
    #[serde(default = "default_elevenlabs_model")]
    pub elevenlabs_model: String,
    /// The voice replies are read in: a name from `/talk voices` (Zoey,
    /// Easton, Maeve or Alfie). Unset: Phonon's own voice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice: Option<String>,
    /// Nothing is sent until this word is heard ("Roci, run the tests"); it
    /// also interrupts a reply being read aloud. "" turns it off: everything
    /// heard is sent, as before.
    #[serde(default = "default_wake_word")]
    pub wake_word: String,
    /// Other ways whisper writes the wake word, learnt by `/talk wake`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wake_aliases: Vec<String>,
    /// Seconds of quiet after which the wake word is needed again.
    #[serde(default = "default_awake_secs")]
    pub awake_secs: u32,
    /// Saying the wake word while a reply is read aloud stops it.
    #[serde(default = "default_interrupt")]
    pub interrupt: bool,
    /// Short spoken lines while a spoken message's turn is quiet ("Hmm,
    /// let me think about that"), and one in a long turn ("Still working
    /// on it"). "Are you done?" is answered either way.
    #[serde(default = "default_fillers")]
    pub fillers: bool,
}

fn default_fillers() -> bool {
    true
}

fn default_tts() -> String {
    "phonon".into()
}

fn default_elevenlabs_model() -> String {
    "eleven_flash_v2_5".into()
}

impl VoiceConfig {
    /// `tts = "elevenlabs"` (any case).
    pub fn wants_elevenlabs(&self) -> bool {
        self.tts.trim().eq_ignore_ascii_case("elevenlabs")
    }
}

fn default_wake_word() -> String {
    "Roci".into()
}

fn default_awake_secs() -> u32 {
    30
}

fn default_interrupt() -> bool {
    true
}

fn default_speak() -> bool {
    true
}

fn default_stt_model() -> String {
    "base.en".into()
}

fn default_pause_ms() -> u32 {
    800
}

impl Default for VoiceConfig {
    fn default() -> Self {
        Self {
            stt_model: default_stt_model(),
            pause_ms: default_pause_ms(),
            speak: default_speak(),
            tts: default_tts(),
            elevenlabs_voice: None,
            elevenlabs_model: default_elevenlabs_model(),
            voice: None,
            wake_word: default_wake_word(),
            wake_aliases: Vec::new(),
            awake_secs: default_awake_secs(),
            interrupt: default_interrupt(),
            fillers: default_fillers(),
        }
    }
}

/// `[toolbox]`: CLIs installed from their GitHub releases on first use.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ToolboxConfig {
    /// Install target; prepended to PATH for `bash` and tool commands.
    #[serde(default = "default_toolbox_dir")]
    pub dir: String,
    /// `ask`: confirm every install (also in auto mode). `never`: refuse.
    /// `always`: install without asking, honoured in auto mode only.
    #[serde(default)]
    pub auto_install: AutoInstall,
    /// Overrides for the built-in tools and user additions:
    /// `[toolbox.tools.<name>]`.
    #[serde(default)]
    pub tools: BTreeMap<String, ToolboxToolConfig>,
}

fn default_toolbox_dir() -> String {
    "~/.rocinante/bin".into()
}

impl Default for ToolboxConfig {
    fn default() -> Self {
        Self {
            dir: default_toolbox_dir(),
            auto_install: AutoInstall::Ask,
            tools: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AutoInstall {
    #[default]
    Ask,
    Never,
    Always,
}

/// One toolbox entry. Built-ins (ferraus, pixelox) need no fields; a user
/// addition needs `repo` (a cargo-dist GitHub release).
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ToolboxToolConfig {
    /// `owner/name` on GitHub.
    #[serde(default)]
    pub repo: Option<String>,
    /// Command (argv) printing the version; default `<name> --version`.
    #[serde(default)]
    pub version_cmd: Option<Vec<String>>,
    /// Health check run after install, e.g. `["ferraus", "doctor", "--json"]`.
    #[serde(default)]
    pub doctor_cmd: Option<Vec<String>>,
    /// Register the tool's MCP server when installed (pixelox: 8 tools).
    #[serde(default)]
    pub mcp: bool,
    /// Arguments that start its MCP server; `{cwd}` is the project dir.
    #[serde(default)]
    pub mcp_args: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SkillsConfig {
    /// Extra skill directories beyond ~/.rocinante/skills and .rocinante/skills
    /// (e.g. ~/.claude/skills for compatibility).
    #[serde(default)]
    pub extra_dirs: Vec<String>,
    /// Names of skills found on disk to leave out of Rocinante (e.g. a Claude
    /// Code skill written for a frontier model). Claude Code itself still
    /// sees them. Built-ins are unaffected.
    #[serde(default)]
    pub hide: Vec<String>,
}

impl Config {
    /// `main` named without a `[models.main]` alias. Rocinante used to ship
    /// that alias built in; configs, agent profiles and remembered state
    /// from then still say `main`, which now means "no model chosen".
    pub fn is_retired_main(&self, name: &str) -> bool {
        name.trim() == "main" && !self.models.contains_key("main")
    }

    /// `(provider, why)` when `name` is a model on a provider that is off
    /// because its credentials are missing.
    pub fn missing_key(&self, name: &str) -> Option<(String, String)> {
        let provider = self.resolve_model(name)?.provider;
        let why = self.keyless_providers.get(&provider)?.clone();
        Some((provider, why))
    }

    /// One startup warning per provider switched off for a missing key: a
    /// built-in one only when an alias of the user's is on it.
    pub fn keyless_notices(&self) -> Vec<String> {
        self.keyless_providers
            .iter()
            .filter_map(|(provider, why)| {
                let models: Vec<&str> = self
                    .models
                    .iter()
                    .filter(|(alias, m)| {
                        &m.provider == provider && !self.builtin_models.contains(*alias)
                    })
                    .map(|(alias, _)| alias.as_str())
                    .collect();
                if models.is_empty() && self.quiet_keyless.contains(provider) {
                    return None;
                }
                let models = if models.is_empty() {
                    String::new()
                } else {
                    let models: Vec<String> = models.iter().map(|m| format!("`{m}`")).collect();
                    format!(" (models: {})", models.join(", "))
                };
                // Code quotes keep the underscores when the TUI renders
                // the notice as Markdown.
                Some(format!(
                    "{why}, so the `{provider}` provider is off{models}. \
                     Set it up and restart Rocinante to use it."
                ))
            })
            .collect()
    }

    /// Resolve a model alias to its config, falling back to treating the
    /// name as "provider/model" or a bare Ollama model name.
    pub fn resolve_model(&self, alias: &str) -> Option<ModelConfig> {
        if let Some(m) = self.models.get(alias) {
            return Some(m.clone());
        }
        if let Some((provider, model)) = alias.split_once('/')
            && (self.providers.contains_key(provider)
                || self.keyless_providers.contains_key(provider))
        {
            return Some(ModelConfig {
                provider: provider.into(),
                model: model.into(),
                num_ctx: None,
                temperature: None,
                top_p: None,
                top_k: None,
            });
        }
        // Bare name: assume the first (usually only) Ollama provider.
        self.providers
            .iter()
            .find(|(_, p)| matches!(p, ProviderConfig::Ollama { .. }))
            .map(|(name, _)| ModelConfig {
                provider: name.clone(),
                model: alias.into(),
                num_ctx: None,
                temperature: None,
                top_p: None,
                top_k: None,
            })
    }
}
