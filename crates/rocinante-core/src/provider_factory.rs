//! Construct providers from config. Shared by the CLI frontends and the
//! task tool (which builds providers for subagent profiles at call time).

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use rocinante_providers::{GenParams, Provider, ollama::OllamaProvider};

use crate::config::{Config, ModelConfig, ProviderConfig};

#[derive(Debug, thiserror::Error)]
pub enum FactoryError {
    #[error("unknown model alias `{0}`")]
    UnknownModel(String),
    #[error("model references undefined provider `{0}`")]
    UnknownProvider(String),
    #[error("environment variable `{0}` is not set")]
    MissingKey(String),
    #[error("{why}, so the `{provider}` provider is off; set it up and restart Rocinante")]
    KeylessProvider { provider: String, why: String },
    #[error("{0}")]
    Setup(String),
    #[error("{0}")]
    LocalModel(String),
    #[error(
        "this build of Rocinante has no embedded llama.cpp (built without the `llama` feature)"
    )]
    NoEmbeddedLlama,
}

pub struct ResolvedModel {
    pub provider: Arc<dyn Provider>,
    pub model: ModelConfig,
    pub is_local: bool,
}

pub fn resolve(config: &Config, alias: &str) -> Result<ResolvedModel, FactoryError> {
    let mut model = config
        .resolve_model(alias)
        .ok_or_else(|| FactoryError::UnknownModel(alias.into()))?;
    let provider_config = config.providers.get(&model.provider).ok_or_else(|| {
        match config.keyless_providers.get(&model.provider) {
            Some(why) => FactoryError::KeylessProvider {
                provider: model.provider.clone(),
                why: why.clone(),
            },
            None => FactoryError::UnknownProvider(model.provider.clone()),
        }
    })?;

    let key = |var: &str| std::env::var(var).map_err(|_| FactoryError::MissingKey(var.to_string()));

    let (provider, is_local): (Arc<dyn Provider>, bool) = match provider_config {
        ProviderConfig::Ollama { base_url, .. } => (
            Arc::new(OllamaProvider::new(
                model.provider.clone(),
                base_url.clone(),
            )),
            true,
        ),
        ProviderConfig::Openai {
            base_url,
            api_key_env,
            ..
        } => (
            Arc::new(
                rocinante_providers::openai_compat::OpenAiCompatProvider::new(
                    model.provider.clone(),
                    base_url.clone(),
                    key(api_key_env)?,
                ),
            ),
            false,
        ),
        ProviderConfig::Anthropic {
            base_url,
            api_key_env,
            ..
        } => (
            Arc::new(rocinante_providers::anthropic::AnthropicProvider::new(
                model.provider.clone(),
                base_url.clone(),
                key(api_key_env)?,
            )),
            false,
        ),
        ProviderConfig::Gemini { .. } if crate::systemone::is_gemini_decision(&model.model) => {
            return Err(FactoryError::Setup(format!(
                "`{}` is a decision model (Gemini Decisions API): it answers decisions, not \
                 chat. Use it for decisions (`[decisions] model = \"{alias}\"`), and pick a chat \
                 model here",
                model.model
            )));
        }
        ProviderConfig::Gemini {
            base_url,
            api_key_env,
            ..
        } => (
            Arc::new(rocinante_providers::gemini::GeminiProvider::new(
                model.provider.clone(),
                base_url.clone(),
                key(api_key_env)?,
            )),
            false,
        ),
        ProviderConfig::Bedrock {
            region,
            profile,
            api_key_env,
            base_url,
            ..
        } => (
            Arc::new(
                rocinante_providers::bedrock::BedrockProvider::new(
                    model.provider.clone(),
                    base_url.as_deref(),
                    region.as_deref(),
                    api_key_env,
                    profile.as_deref(),
                )
                .map_err(FactoryError::Setup)?,
            ),
            false,
        ),
        ProviderConfig::Systemone { .. } => {
            return Err(FactoryError::Setup(format!(
                "`{}` is a decision API (System One): it answers decisions, not chat. Use it \
                 for decisions (`[decisions] model = \"{alias}\"`), and pick a chat model here",
                model.provider
            )));
        }
        // `is_local` means "an Ollama runner" to the scheduler; the embedded
        // llama.cpp has its own single-request lane instead.
        ProviderConfig::Llamacpp {
            threads,
            gpu_layers,
        } => {
            let file = crate::local_models::resolve(
                &model.model,
                crate::local_models::model_dir(config).as_deref(),
            )
            .map_err(FactoryError::LocalModel)?;
            model.model = file.display().to_string();
            (
                llama_provider(&model.provider, *threads, *gpu_layers)?,
                false,
            )
        }
    };
    Ok(ResolvedModel {
        provider,
        model,
        is_local,
    })
}

#[cfg(feature = "llama")]
fn llama_provider(
    id: &str,
    threads: u32,
    gpu_layers: Option<i32>,
) -> Result<Arc<dyn Provider>, FactoryError> {
    Ok(Arc::new(rocinante_llama::LlamaProvider::new(
        id,
        rocinante_llama::LlamaSettings {
            threads,
            gpu_layers,
        },
    )))
}

#[cfg(not(feature = "llama"))]
fn llama_provider(
    _id: &str,
    _threads: u32,
    _gpu_layers: Option<i32>,
) -> Result<Arc<dyn Provider>, FactoryError> {
    Err(FactoryError::NoEmbeddedLlama)
}

/// Free the embedded llama.cpp model, if one is loaded, before the process
/// exits: on macOS llama.cpp's Metal backend aborts at exit while a model
/// is still on the GPU. False when a turn in progress would not stop in
/// time; then the caller should skip exit handlers (`exit_now`).
pub fn release_local_model() -> bool {
    #[cfg(feature = "llama")]
    {
        rocinante_llama::release(std::time::Duration::from_secs(3))
    }
    #[cfg(not(feature = "llama"))]
    {
        true
    }
}

/// End the process at once with `code`, after flushing stdout and stderr,
/// without running C and C++ exit handlers (where a model still loaded
/// makes llama.cpp's Metal backend abort). Frees the local model first
/// when it can, so the normal exit path runs.
pub fn exit_now(code: i32) -> ! {
    use std::io::Write as _;
    if release_local_model() {
        std::process::exit(code);
    }
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    unsafe extern "C" {
        fn _exit(code: i32) -> !;
    }
    // SAFETY: ends the process; nothing runs after it.
    unsafe { _exit(code) }
}

/// Whether `provider` names an embedded-llama.cpp provider.
pub fn is_llama_provider(config: &Config, provider: &str) -> bool {
    matches!(
        config.providers.get(provider),
        Some(ProviderConfig::Llamacpp { .. })
    )
}

/// What the work interface shows for a model picked as `name`: the alias
/// key for a `[models]` alias, `local/<file stem>` for a local GGUF (not
/// its absolute path), else the resolved tag.
pub fn display_name(config: &Config, name: &str, model: &ModelConfig) -> String {
    if config.models.contains_key(name) {
        name.to_string()
    } else if is_llama_provider(config, &model.provider) {
        format!(
            "{}/{}",
            model.provider,
            crate::local_models::display_name(std::path::Path::new(&model.model))
        )
    } else {
        model.model.clone()
    }
}

/// Everything a `/model` switch needs, resolvable from a user-typed name
/// (alias, `provider/model`, or bare Ollama tag).
pub struct SwitchTarget {
    pub provider: Arc<dyn Provider>,
    pub model: String,
    /// What the work interface shows: the alias key when `name` was a
    /// `[models]` alias, else the resolved model tag.
    pub display: String,
    pub params: GenParams,
    /// A name that resolves back to this model: see [`canonical_name`].
    pub name: String,
    /// The context it asks for before fitting (`ram::size_context`).
    pub requested_ctx: u32,
}

pub fn resolve_switch(config: &Config, name: &str) -> Result<SwitchTarget, FactoryError> {
    let resolved = resolve(config, name)?;
    let params = gen_params(config, &resolved.model, resolved.is_local);
    let display = display_name(config, name, &resolved.model);
    Ok(SwitchTarget {
        provider: resolved.provider,
        requested_ctx: requested_ctx(config, &resolved.model),
        name: canonical_name(config, name, &resolved.model),
        model: resolved.model.model,
        display,
        params,
    })
}

/// The name agents that follow the main model resolve it by: the alias
/// key for a `[models]` alias (keeping its settings), else
/// `provider/model`, which resolves without help from the session's state —
/// a local model by its absolute path, not by the model folder.
pub fn canonical_name(config: &Config, name: &str, model: &ModelConfig) -> String {
    if config.models.contains_key(name) {
        name.to_string()
    } else {
        format!("{}/{}", model.provider, model.model)
    }
}

/// The switchable-model list shown by `/model`: config aliases first, then
/// every tag each Ollama provider reports (local *and* signed-in cloud
/// tags), then the models used before that are neither (an NVIDIA model
/// picked at the first launch, a `provider/model` typed). Discovery failure
/// degrades to aliases and used models.
pub struct ModelCatalog {
    pub entries: Vec<String>,
    /// Inventory metadata parallel to `entries` (aliases + local tags).
    pub info: Vec<ModelInfo>,
    /// Whether any Ollama provider answered the model listing.
    pub ollama_reachable: bool,
}

/// What we know about one switchable model, for the delegation briefing.
#[derive(Debug, Clone)]
pub struct ModelInfo {
    pub name: String,
    pub origin: ModelOrigin,
}

#[derive(Debug, Clone)]
pub enum ModelOrigin {
    /// Ollama tag with /api/tags metadata.
    Local {
        size_bytes: u64,
        parameter_size: Option<String>,
    },
    /// `[models]` alias pointing at a provider; `model` is the underlying tag.
    Alias { provider: String, model: String },
    /// A model used before by its own name (`provider/model`): no alias,
    /// not an Ollama tag. `local` is a GGUF file run in-process.
    Used {
        provider: String,
        model: String,
        local: bool,
    },
}

/// One picker row: `value` is what selection resolves (the alias key or raw
/// tag), `label` is what the user sees (`"tag  (alias)"` for aliases).
#[derive(Debug, Clone, PartialEq)]
pub struct ModelEntry {
    pub value: String,
    pub label: String,
}

impl ModelCatalog {
    fn info_of(&self, name: &str) -> Option<&ModelInfo> {
        self.info.iter().find(|i| i.name == name)
    }

    /// Picker/listing label: the real model name first, alias in parens.
    pub fn display_label(&self, name: &str) -> String {
        match self.info_of(name).map(|i| &i.origin) {
            Some(ModelOrigin::Alias { model, .. }) => format!("{model}  ({name})"),
            _ => name.to_string(),
        }
    }

    /// Rows for the pickers: selection value + display label.
    pub fn picker_entries(&self) -> Vec<ModelEntry> {
        self.entries
            .iter()
            .map(|e| ModelEntry {
                value: e.clone(),
                label: self.display_label(e),
            })
            .collect()
    }

    /// Which entry is the current model. Exact name match first (display
    /// names use the alias key), else the first alias or used model whose
    /// underlying tag matches, alone (a resolved wire tag) or after its
    /// provider (`nvidia/nvidia/nemotron-…` for the `nemotron` alias).
    pub fn current_index(&self, current: &str) -> Option<usize> {
        // `info` is parallel to `entries`, so one index serves both.
        if let Some(i) = self.info.iter().position(|i| i.name == current) {
            return Some(i);
        }
        self.info.iter().position(|i| match &i.origin {
            ModelOrigin::Alias { provider, model }
            | ModelOrigin::Used {
                provider, model, ..
            } => {
                model == current
                    || current
                        .strip_prefix(provider.as_str())
                        .and_then(|rest| rest.strip_prefix('/'))
                        == Some(model.as_str())
            }
            ModelOrigin::Local { .. } => false,
        })
    }

    /// Numbered listing with the current model marked.
    pub fn listing(&self, current: &str) -> String {
        let cur = self.current_index(current);
        let mut out = String::from("models (switch with /model <number|name>):\n");
        for (i, entry) in self.entries.iter().enumerate() {
            let marker = if cur == Some(i) { " ← current" } else { "" };
            let label = self.display_label(entry);
            out.push_str(&format!("  {:>2}. {label}{marker}\n", i + 1));
        }
        out.push_str("  (or any provider/model, e.g. anthropic/claude-opus-4-8)");
        out
    }

    /// Look up a `/model` argument: 1-based number or name.
    pub fn pick<'a>(&'a self, arg: &'a str) -> &'a str {
        arg.parse::<usize>()
            .ok()
            .and_then(|n| self.entries.get(n.wrapping_sub(1)))
            .map(String::as_str)
            .unwrap_or(arg)
    }

    /// Compact "models available for delegation" section for the system
    /// prompt: one line per model with a deterministic strength tier, so the
    /// main agent can hand subtasks to the cheapest adequate model.
    pub fn delegation_briefing(&self, main: &str) -> String {
        const CAP: usize = 12;
        if self.info.is_empty() {
            return String::new();
        }
        let cur = self.current_index(main);
        let mut out =
            String::from("\n\nModels available for delegation (task tool `model` parameter):\n");
        for (i, info) in self.info.iter().take(CAP).enumerate() {
            let current = if cur == Some(i) {
                " (current main)"
            } else {
                ""
            };
            let line = match &info.origin {
                ModelOrigin::Local {
                    size_bytes,
                    parameter_size,
                } => {
                    let tier = match parameter_size.as_deref().and_then(parse_billions) {
                        Some(b) if b < 8.0 => "fast — simple/exploration tasks",
                        Some(b) if b <= 32.0 => "general work",
                        Some(_) => "strong — hard reasoning",
                        None => "local model",
                    };
                    let size = match parameter_size {
                        Some(p) => format!("{p}, {:.1} GB", *size_bytes as f64 / 1e9),
                        None => format!("{:.1} GB", *size_bytes as f64 / 1e9),
                    };
                    format!("- {}{current}: local, {size} — {tier}\n", info.name)
                }
                ModelOrigin::Alias { provider, model } => format!(
                    "- {}{current}: alias for {model} via {provider} — cloud aliases cost money per token; strong reasoning\n",
                    info.name
                ),
                ModelOrigin::Used {
                    provider,
                    local: true,
                    ..
                } => format!(
                    "- {}{current}: a GGUF file via {provider} — local model\n",
                    info.name
                ),
                ModelOrigin::Used { provider, .. } => format!(
                    "- {}{current}: via {provider} — cloud models cost money per token\n",
                    info.name
                ),
            };
            out.push_str(&line);
        }
        if self.info.len() > CAP {
            out.push_str(&format!(
                "  (+{} more — /model lists all)\n",
                self.info.len() - CAP
            ));
        }
        out.push_str(
            "When delegating with the task tool you may set `model` to any name above. \
             Pick the SMALLEST model adequate for the subtask; omit `model` to use the \
             profile default. Local models cost time only; cloud models cost money.",
        );
        out
    }
}

/// Parse "8.0B" / "70B" / "672.9M" into billions of parameters.
fn parse_billions(s: &str) -> Option<f64> {
    let s = s.trim();
    let (num, unit) = s.split_at(s.len().saturating_sub(1));
    let value: f64 = num.trim().parse().ok()?;
    match unit {
        "B" | "b" => Some(value),
        "M" | "m" => Some(value / 1000.0),
        _ => None,
    }
}

pub async fn catalog(config: &Config) -> ModelCatalog {
    catalog_with(config, &crate::state::load().used_models()).await
}

/// [`catalog`] with the models used before given (newest first), not read
/// from `~/.rocinante/state.toml`.
pub async fn catalog_with(config: &Config, used: &[String]) -> ModelCatalog {
    // Aliases on a provider that is off for a missing key aren't offered,
    // nor those on a decision API (they can't chat).
    let usable = || {
        config.models.iter().filter(|(_, m)| {
            !config.keyless_providers.contains_key(&m.provider)
                && !matches!(
                    config.providers.get(&m.provider),
                    Some(ProviderConfig::Systemone { .. })
                )
        })
    };
    let mut entries: Vec<String> = usable().map(|(alias, _)| alias.clone()).collect();
    let mut info: Vec<ModelInfo> = usable()
        .map(|(alias, m)| ModelInfo {
            name: alias.clone(),
            origin: ModelOrigin::Alias {
                provider: m.provider.clone(),
                model: m.model.clone(),
            },
        })
        .collect();
    let mut ollama_reachable = false;
    for (name, provider) in &config.providers {
        let ProviderConfig::Ollama { base_url, .. } = provider else {
            continue;
        };
        // Tags an alias already points at on this provider: show the alias,
        // hide the raw tag so /model isn't bloated with both.
        let covered = alias_covered_tags(&config.models, name);
        match OllamaProvider::new(name.clone(), base_url.clone())
            .list_models()
            .await
        {
            Ok(models) => {
                ollama_reachable = true;
                for m in models {
                    if entries.contains(&m.name) || covered.contains(m.name.as_str()) {
                        continue;
                    }
                    entries.push(m.name.clone());
                    info.push(ModelInfo {
                        name: m.name,
                        origin: ModelOrigin::Local {
                            size_bytes: m.size,
                            parameter_size: m.parameter_size,
                        },
                    });
                }
            }
            Err(e) => {
                tracing::warn!(provider = name, error = %e, "ollama model discovery failed");
            }
        }
    }
    add_used(config, used, &mut entries, &mut info);
    ModelCatalog {
        entries,
        info,
        ollama_reachable,
    }
}

/// Underlying model tags already represented by an alias pointing at this
/// Ollama provider — their raw tags should not also appear in `/model`.
/// The models used before (then `[defaults] model`) that the list lacks and
/// that still work: their provider is on, their key is set, their file is
/// there, they chat. An alias stands for its own model, and Ollama lists its
/// own: a tag it no longer lists is gone.
fn add_used(
    config: &Config,
    used: &[String],
    entries: &mut Vec<String>,
    info: &mut Vec<ModelInfo>,
) {
    const MAX_USED: usize = 8;
    let aliased: HashSet<(String, String)> = config
        .models
        .values()
        .map(|m| (m.provider.clone(), m.model.clone()))
        .collect();
    let mut added = 0;
    for name in used.iter().chain(config.defaults.model.as_ref()) {
        let name = name.trim();
        if added == MAX_USED
            || name.is_empty()
            || config.is_retired_main(name)
            || entries.iter().any(|e| e == name)
        {
            continue;
        }
        let Some(m) = config.resolve_model(name) else {
            continue;
        };
        let on_ollama = matches!(
            config.providers.get(&m.provider),
            Some(ProviderConfig::Ollama { .. })
        );
        if on_ollama
            || aliased.contains(&(m.provider.clone(), m.model.clone()))
            || resolve(config, name).is_err()
        {
            continue;
        }
        let local =
            m.provider == crate::local_models::PROVIDER || is_llama_provider(config, &m.provider);
        entries.push(name.to_string());
        info.push(ModelInfo {
            name: name.to_string(),
            origin: ModelOrigin::Used {
                provider: m.provider,
                model: m.model,
                local,
            },
        });
        added += 1;
    }
}

fn alias_covered_tags<'a>(
    models: &'a BTreeMap<String, ModelConfig>,
    provider_name: &str,
) -> HashSet<&'a str> {
    models
        .values()
        .filter(|m| m.provider == provider_name)
        .map(|m| m.model.as_str())
        .collect()
}

/// First tag an Ollama provider reports, for `--model <provider-name>`.
pub async fn first_ollama_model(
    config: &Config,
    provider_name: &str,
) -> Result<String, FactoryError> {
    match config.providers.get(provider_name) {
        Some(ProviderConfig::Ollama { base_url, .. }) => {
            let models = OllamaProvider::new(provider_name.to_string(), base_url.clone())
                .list_models()
                .await
                .map_err(|_| FactoryError::UnknownModel(provider_name.into()))?;
            models
                .first()
                .map(|m| m.name.clone())
                .ok_or_else(|| FactoryError::UnknownModel(provider_name.into()))
        }
        _ => Err(FactoryError::UnknownProvider(provider_name.into())),
    }
}

/// The scheduling identity of a configured model name.
pub fn model_ref(config: &Config, name: &str) -> Option<crate::scheduler::ModelRef> {
    let r = resolve(config, name).ok()?;
    let params = gen_params(config, &r.model, r.is_local);
    Some(crate::scheduler::ModelRef {
        provider: r.model.provider,
        ollama: r.is_local,
        model: r.model.model,
        num_ctx: params.num_ctx,
    })
}

/// The model subagents run by default: the `/submodel` pin, else the model
/// most profiles run on — `main` (the session's model, as a resolvable name)
/// for every profile that pins none.
pub fn default_sub_model(
    config: &Config,
    pin: Option<&str>,
    main: &str,
) -> Option<crate::scheduler::ModelRef> {
    if let Some(pin) = pin {
        return model_ref(config, pin);
    }
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for profile in config.agents.values() {
        *counts
            .entry(profile.pinned_model(config).unwrap_or(main))
            .or_default() += 1;
    }
    let (name, _) = counts.into_iter().max_by_key(|(_, n)| *n)?;
    model_ref(config, name)
}

/// A pinned critic from `[scrutiny] model` or `/scrutiny model`.
pub fn critic_model(
    config: &Config,
    name: &str,
    main_tag: &str,
) -> Result<crate::scrutiny::CriticModel, FactoryError> {
    let r = resolve(config, name)?;
    let mut params = gen_params(config, &r.model, r.is_local);
    // The critic request is capped at ~8k tokens: a smaller window keeps a
    // distinct local critic cheap (never reshape the loaded main model).
    if r.model.model != main_tag
        && r.model.num_ctx.is_none()
        && let Some(c) = params.num_ctx
    {
        params.num_ctx = Some(c.min(16_384));
    }
    Ok(crate::scrutiny::CriticModel {
        provider: r.provider,
        model: r.model.model,
        params,
        display: name.to_string(),
    })
}

/// The conversation budget for a cloud model that sets no `num_ctx` of its
/// own: today's cloud models have at least this window.
pub const CLOUD_NUM_CTX: u32 = 131_072;

/// The context `name` asks for before fitting: its own `num_ctx`, else
/// `[defaults] num_ctx` (what `ram::size_context` takes).
pub fn requested_ctx(config: &Config, model: &ModelConfig) -> u32 {
    model.num_ctx.unwrap_or(config.defaults.num_ctx)
}

/// Generation params for a resolved model, applying config defaults.
/// `keep_alive` only matters for local models.
pub fn gen_params(config: &Config, model: &ModelConfig, is_local: bool) -> GenParams {
    // Ollama and the embedded llama.cpp allocate their context from
    // num_ctx: it is the most asked for, and `ram::size_context` (run on
    // every switch and delegation) may have fitted it to memory or to the
    // model's window. Other providers take no num_ctx on the wire; for them
    // it is the conversation's budget (when to compact): the model's own
    // `num_ctx`, else at most CLOUD_NUM_CTX, since a window past the
    // model's own fails before compaction starts.
    let sized = is_local || is_llama_provider(config, &model.provider);
    let num_ctx = if sized {
        let requested = model.num_ctx.unwrap_or(config.defaults.num_ctx);
        crate::ram::sized_ctx(config, &model.provider, &model.model, requested).unwrap_or(requested)
    } else {
        model
            .num_ctx
            .unwrap_or_else(|| config.defaults.num_ctx.min(CLOUD_NUM_CTX))
    };
    GenParams {
        temperature: model.temperature,
        top_p: model.top_p,
        top_k: model.top_k,
        max_tokens: None,
        num_ctx: Some(num_ctx),
        keep_alive: is_local.then(|| config.defaults.keep_alive.clone()),
        think: config.defaults.think.then_some(true),
        effort: config.defaults.effort,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_parameter_sizes() {
        assert_eq!(parse_billions("8.0B"), Some(8.0));
        assert_eq!(parse_billions("70B"), Some(70.0));
        let m = parse_billions("672.9M").unwrap();
        assert!((m - 0.6729).abs() < 1e-9, "got {m}");
        assert_eq!(parse_billions("unknown"), None);
    }

    #[test]
    fn delegation_briefing_tiers_and_caps() {
        let mut info: Vec<ModelInfo> = vec![
            ModelInfo {
                name: "tiny:3b".into(),
                origin: ModelOrigin::Local {
                    size_bytes: 2_000_000_000,
                    parameter_size: Some("3.0B".into()),
                },
            },
            ModelInfo {
                name: "mid:14b".into(),
                origin: ModelOrigin::Local {
                    size_bytes: 9_000_000_000,
                    parameter_size: Some("14B".into()),
                },
            },
            ModelInfo {
                name: "oracle".into(),
                origin: ModelOrigin::Alias {
                    provider: "anthropic".into(),
                    model: "claude-opus-4-8".into(),
                },
            },
        ];
        for i in 0..12 {
            info.push(ModelInfo {
                name: format!("extra{i}"),
                origin: ModelOrigin::Alias {
                    provider: "ollama".into(),
                    model: format!("extra{i}:tag"),
                },
            });
        }
        let catalog = ModelCatalog {
            entries: vec![],
            info,
            ollama_reachable: true,
        };
        let brief = catalog.delegation_briefing("mid:14b");
        assert!(brief.contains("tiny:3b: local, 3.0B, 2.0 GB — fast"));
        assert!(brief.contains("mid:14b (current main)"));
        assert!(brief.contains("general work"));
        assert!(brief.contains("oracle: alias for claude-opus-4-8 via anthropic"));
        assert!(brief.contains("(+3 more"), "cap at 12: {brief}");
        assert!(brief.contains("Pick the SMALLEST model"));
    }

    #[test]
    fn empty_inventory_adds_nothing() {
        let catalog = ModelCatalog {
            entries: vec![],
            info: vec![],
            ollama_reachable: true,
        };
        assert_eq!(catalog.delegation_briefing("x"), "");
    }

    #[test]
    fn alias_covered_tags_scopes_by_provider() {
        let model = |provider: &str, tag: &str| ModelConfig {
            provider: provider.into(),
            model: tag.into(),
            num_ctx: None,
            temperature: None,
            top_p: None,
            top_k: None,
        };
        let models = BTreeMap::from([
            ("kimiko".to_string(), model("ollama", "kimi:cloud")),
            ("oracle".to_string(), model("anthropic", "claude")),
        ]);

        let ollama = alias_covered_tags(&models, "ollama");
        assert!(ollama.contains("kimi:cloud"));
        assert!(
            !ollama.contains("claude"),
            "cloud alias must not hide ollama tags"
        );

        let anthropic = alias_covered_tags(&models, "anthropic");
        assert!(anthropic.contains("claude"));
        assert!(!anthropic.contains("kimi:cloud"));
    }

    /// The /model hot-reload path depends on this: with Ollama unreachable
    /// (or timing out), catalog() must still return the config aliases so a
    /// freshly-added alias appears even offline.
    #[tokio::test]
    async fn catalog_degrades_without_ollama() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("config.toml");
        std::fs::write(
            &project,
            r#"
[providers.ollama]
type = "ollama"
base_url = "http://127.0.0.1:1"

[models]
myalias = { provider = "ollama", model = "some:tag", num_ctx = 4096 }
"#,
        )
        .unwrap();
        let config =
            crate::config::load_from(&dir.path().join("nonexistent.toml"), &project).unwrap();
        let cat = catalog_with(&config, &[]).await;
        assert!(
            cat.entries.contains(&"myalias".to_string()),
            "{:?}",
            cat.entries
        );
        assert!(cat.info.iter().any(|i| i.name == "myalias"
            && matches!(&i.origin, ModelOrigin::Alias { model, .. } if model == "some:tag")));
    }

    /// Windows with NVIDIA's key and no Ollama: the Nemotron model picked at
    /// the first launch is no alias, and `/config` added Qwen as one. Both
    /// are offered; models that no longer work are not.
    #[tokio::test]
    async fn the_models_used_before_are_offered_with_the_aliases() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("config.toml");
        std::fs::write(
            &project,
            r#"
[defaults]
model = "nv/meta/llama-x"

[providers.ollama]
type = "ollama"
base_url = "http://127.0.0.1:1"

[providers.nv]
type = "openai"
base_url = "http://127.0.0.1:1/v1"
api_key_env = "PATH"

[providers.gone]
type = "openai"
base_url = "http://127.0.0.1:1/v1"
api_key_env = "RCN_TEST_NO_SUCH_KEY"

[providers.sys]
type = "systemone"
base_url = "http://127.0.0.1:1"

[models]
qwen = { provider = "nv", model = "qwen/qwen4" }
"#,
        )
        .unwrap();
        let mut config =
            crate::config::load_from(&dir.path().join("nonexistent.toml"), &project).unwrap();
        // Only the aliases set here, not NVIDIA's built-in one (there when
        // this environment has NVIDIA's key).
        config.models.retain(|name, _| name == "qwen");
        let used: Vec<String> = [
            "nv/nvidia/nemotron-x",
            "qwen",
            "nv/qwen/qwen4",   // the qwen alias's own model
            "ollama/gone:tag", // Ollama lists its own
            "gone/some-model", // its key isn't set
            "sys/jev",         // a decision API
            "nowhere/model",   // no such provider
            "nv/nvidia/nemotron-x",
        ]
        .map(String::from)
        .to_vec();
        let cat = catalog_with(&config, &used).await;
        assert_eq!(
            cat.entries,
            ["qwen", "nv/nvidia/nemotron-x", "nv/meta/llama-x"]
        );
        assert_eq!(cat.current_index("nv/nvidia/nemotron-x"), Some(1));
        // The wire tag, as the line mode names the current model.
        assert_eq!(cat.current_index("nvidia/nemotron-x"), Some(1));
        // An alias by its provider and model, as the first launch names it.
        assert_eq!(cat.current_index("nv/qwen/qwen4"), Some(0));
        assert!(
            cat.listing("nv/nvidia/nemotron-x")
                .contains("nv/nvidia/nemotron-x ← current")
        );
        assert_eq!(cat.pick("2"), "nv/nvidia/nemotron-x");
        assert!(
            cat.delegation_briefing("qwen")
                .contains("- nv/nvidia/nemotron-x: via nv — cloud models cost money per token")
        );
    }

    fn alias_catalog() -> ModelCatalog {
        ModelCatalog {
            entries: vec!["kimiko".into(), "qwen3:8b".into()],
            info: vec![
                ModelInfo {
                    name: "kimiko".into(),
                    origin: ModelOrigin::Alias {
                        provider: "ollama".into(),
                        model: "kimi-k3:cloud".into(),
                    },
                },
                ModelInfo {
                    name: "qwen3:8b".into(),
                    origin: ModelOrigin::Local {
                        size_bytes: 5_000_000_000,
                        parameter_size: Some("8.0B".into()),
                    },
                },
            ],
            ollama_reachable: true,
        }
    }

    #[test]
    fn subagents_without_a_model_default_to_the_main_model() {
        let missing = std::path::Path::new("/nonexistent/a.toml");
        let config = crate::config::load_from(missing, missing).unwrap();
        // The built-in crew pins no model: they all run on the main one.
        let sub = default_sub_model(&config, None, "ollama/qwen3:8b").unwrap();
        assert_eq!(sub.model, "qwen3:8b");
        assert_eq!(sub.provider, "ollama");
        // A pin still wins.
        let sub = default_sub_model(&config, Some("gemma4:4b"), "ollama/qwen3:8b").unwrap();
        assert_eq!(sub.model, "gemma4:4b");
    }

    #[test]
    fn cloud_models_get_a_real_budget_and_local_ones_their_fitted_size() {
        let missing = std::path::Path::new("/nonexistent/a.toml");
        let mut config = crate::config::load_from(missing, missing).unwrap();
        let m = |provider: &str, num_ctx| ModelConfig {
            provider: provider.into(),
            model: "m".into(),
            num_ctx,
            temperature: None,
            top_p: None,
            top_k: None,
        };
        // Not the hidden 32k any more: the model's own, else at most 128k.
        assert_eq!(
            gen_params(&config, &m("nvidia", Some(300_000)), false).num_ctx,
            Some(300_000)
        );
        assert_eq!(
            gen_params(&config, &m("nvidia", None), false).num_ctx,
            Some(CLOUD_NUM_CTX)
        );
        config.defaults.num_ctx = 1_000_000;
        assert_eq!(
            gen_params(&config, &m("nvidia", None), false).num_ctx,
            Some(CLOUD_NUM_CTX)
        );
        config.defaults.num_ctx = 16_384;
        assert_eq!(
            gen_params(&config, &m("nvidia", None), false).num_ctx,
            Some(16_384)
        );
        // Local: what was asked for until sized, then the fitted size.
        config.defaults.num_ctx = 1_000_000;
        let local = ModelConfig {
            model: "never-sized-in-another-test".into(),
            ..m("ollama", None)
        };
        assert_eq!(gen_params(&config, &local, true).num_ctx, Some(1_000_000));
        assert_eq!(requested_ctx(&config, &local), 1_000_000);
    }

    #[test]
    fn canonical_names_resolve_without_the_session() {
        let missing = std::path::Path::new("/nonexistent/a.toml");
        let mut config = crate::config::load_from(missing, missing).unwrap();
        config.models.insert(
            "fast".into(),
            ModelConfig {
                provider: "ollama".into(),
                model: "qwen3:8b".into(),
                num_ctx: Some(4096),
                temperature: None,
                top_p: None,
                top_k: None,
            },
        );
        let target = resolve_switch(&config, "fast").unwrap();
        assert_eq!(target.name, "fast", "aliases keep their settings");
        let target = resolve_switch(&config, "gemma4:4b").unwrap();
        assert_eq!(target.name, "ollama/gemma4:4b");
        let again = resolve(&config, &target.name).unwrap();
        assert_eq!(again.model.model, "gemma4:4b");
    }

    #[test]
    fn display_label_puts_model_first_alias_in_parens() {
        let cat = alias_catalog();
        assert_eq!(cat.display_label("kimiko"), "kimi-k3:cloud  (kimiko)");
        assert_eq!(cat.display_label("qwen3:8b"), "qwen3:8b");
        assert_eq!(cat.display_label("unknown"), "unknown");
    }

    #[test]
    fn picker_entries_pair_values_with_labels() {
        let cat = alias_catalog();
        let entries = cat.picker_entries();
        assert_eq!(entries[0].value, "kimiko");
        assert_eq!(entries[0].label, "kimi-k3:cloud  (kimiko)");
        assert_eq!(entries[1].value, "qwen3:8b");
        assert_eq!(entries[1].label, "qwen3:8b");
    }

    #[test]
    fn current_index_matches_name_then_alias_tag() {
        let cat = alias_catalog();
        // Exact name (display uses the alias key).
        assert_eq!(cat.current_index("kimiko"), Some(0));
        assert_eq!(cat.current_index("qwen3:8b"), Some(1));
        // Wire-tag fallback finds the covering alias.
        assert_eq!(cat.current_index("kimi-k3:cloud"), Some(0));
        assert_eq!(cat.current_index("missing"), None);
    }

    #[test]
    fn listing_shows_labels_and_marks_current_by_tag() {
        let cat = alias_catalog();
        // `current` is the resolved wire tag, as agent.model() reports.
        let out = cat.listing("kimi-k3:cloud");
        assert!(out.contains("kimi-k3:cloud  (kimiko) ← current"), "{out}");
        assert!(out.contains("qwen3:8b"), "{out}");
    }

    #[test]
    fn resolve_switch_display_is_alias_key_or_tag() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("config.toml");
        std::fs::write(
            &project,
            r#"
[providers.ollama]
type = "ollama"
base_url = "http://127.0.0.1:1"

[models]
myalias = { provider = "ollama", model = "some:tag", num_ctx = 4096 }
"#,
        )
        .unwrap();
        let config =
            crate::config::load_from(&dir.path().join("nonexistent.toml"), &project).unwrap();
        let t = resolve_switch(&config, "myalias").unwrap();
        assert_eq!(t.display, "myalias");
        assert_eq!(t.model, "some:tag");
        let t = resolve_switch(&config, "ollama/other:tag").unwrap();
        assert_eq!(t.display, "other:tag");
        assert_eq!(t.model, "other:tag");
    }
}
