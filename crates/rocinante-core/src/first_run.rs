//! The first launch: which model to start on when none was passed with
//! `--model`, remembered from an earlier session, or set in config.
//!
//! When Ollama answers, the choice is its models (plus config aliases and
//! the API providers whose key is set). When it doesn't — or it has no
//! models yet — the choice is what `/localmodel` offers: GGUF files on this
//! machine, run by the embedded llama.cpp. Either picker can take a folder
//! or a model file typed by hand, and both warn before quitting with nothing
//! chosen.
//!
//! Without Ollama but with `NVIDIA_API_KEY` set, the first launch asks
//! first for one of NVIDIA's hosted models (Nemotron by default, free to try
//! at build.nvidia.com), checks that it answers, and asks again if it
//! doesn't. The model files stay one key away. Enter alone takes the
//! built-in `nemotron` alias, which a release moves when NVIDIA retires its
//! model.
//!
//! A remembered model NVIDIA no longer has counts as no choice: the picker
//! asks again and says why ([`gone_model`]).

use std::path::{Path, PathBuf};
use std::time::Duration;

use futures::StreamExt;
use rocinante_providers::{ChatDelta, ChatRequest, Effort, GenParams, Message, ProviderError};

use crate::config::{Config, ProviderConfig};
use crate::local_models as lm;
use crate::provider_factory::{self, ModelEntry};

/// NVIDIA's OpenAI-compatible API (build.nvidia.com's hosted models).
pub const NVIDIA_BASE_URL: &str = "https://integrate.api.nvidia.com/v1";

/// The NVIDIA model the first launch suggests: Enter alone takes it.
pub const NVIDIA_DEFAULT_MODEL: &str = "nvidia/nemotron-3.5-super-vl-120b-a12b";

/// The built-in alias for [`NVIDIA_DEFAULT_MODEL`] while NVIDIA's provider
/// is on. It lives in the program, not the config file, so a release can
/// point it at a new model when NVIDIA retires this one; a `[models]` entry
/// of the same name wins.
pub const NVIDIA_ALIAS: &str = "nemotron";

/// How long the startup check waits for NVIDIA's model list, and then for
/// its answer to a model missing from it.
const GONE_LIST_TIMEOUT: Duration = Duration::from_secs(3);
const GONE_PROBE_TIMEOUT: Duration = Duration::from_secs(15);

/// NVIDIA model IDs are `publisher/model`; a bare name is NVIDIA's own.
const NVIDIA_PUBLISHER: &str = "nvidia";

/// How long the first launch waits for an NVIDIA model to answer. A large
/// model on the free tier can take a while to start.
pub const NVIDIA_CHECK_TIMEOUT: Duration = Duration::from_secs(60);

/// Whether this build can run GGUF files itself.
pub const EMBEDDED_LLAMA: bool = cfg!(feature = "llama");

/// How long the first launch waits for Ollama to list its models.
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(5);

/// Shown once when the picker is left with nothing chosen; leaving again
/// quits.
pub const QUIT_WARNING: &str = "No model chosen. Rocinante can't run without one and will quit: \
     press Esc again to quit, or pick a model.";

/// The same warning where the entry line asks for a folder or a model file
/// (there, an empty Enter leaves too).
pub const QUIT_WARNING_PATH: &str = "No model given. Rocinante can't run without one and will \
     quit: press Enter again to quit, or type a folder or a .gguf file.";

/// The error Rocinante quits with when no model was chosen.
pub const NO_MODEL: &str = "no model chosen — run `rocinante` again to pick one, or pass --model \
     <name> (an Ollama tag, provider/model, or local/<path to a .gguf file>)";

/// Where the first launch's choices came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// Ollama answered with at least one model (or config names some).
    Ollama,
    /// Ollama answered but has no models and config names none.
    OllamaEmpty,
    /// Ollama didn't answer.
    OllamaDown,
}

/// What the first-launch picker offers.
#[derive(Debug, Clone)]
pub struct Choices {
    pub source: Source,
    /// Selectable rows: Ollama tags and aliases, or (Ollama unusable) GGUF
    /// files and aliases that don't need Ollama.
    pub models: Vec<ModelEntry>,
    /// API providers whose key is set, for `provider/…` hints.
    pub providers: Vec<String>,
    /// The model folder the GGUF rows came from.
    pub local_dir: Option<PathBuf>,
    /// The Ollama address that was asked, for the banner.
    pub ollama_url: Option<String>,
    /// Ollama unusable and NVIDIA's provider is on (its key is set): the
    /// provider's name. The picker asks for an NVIDIA model first.
    pub nvidia: Option<String>,
    /// Why the picker is asked although a model was remembered (it is gone),
    /// shown first.
    pub note: Option<String>,
}

impl Choices {
    /// Nothing to list: ask for a folder or a model file straight away.
    pub fn ask_path(&self) -> bool {
        self.source != Source::Ollama && self.models.is_empty()
    }

    /// Whether a bare model name typed into the picker can work: Ollama
    /// must be there to serve (or pull) it.
    pub fn takes_ollama_names(&self) -> bool {
        self.source != Source::OllamaDown
    }

    /// Why Ollama can't be used, or None when it can.
    fn ollama_problem(&self) -> Option<String> {
        match self.source {
            Source::Ollama => None,
            Source::OllamaDown => Some(format!(
                "Ollama isn't running{}.",
                self.ollama_url
                    .as_deref()
                    .map(|u| format!(" at {u}"))
                    .unwrap_or_default()
            )),
            Source::OllamaEmpty => {
                Some("Ollama has no models yet (`ollama pull qwen3` adds one).".to_string())
            }
        }
    }

    /// The line above the NVIDIA question, when it is asked.
    pub fn nvidia_banner(&self) -> Option<String> {
        self.nvidia.as_ref()?;
        let why = self.ollama_problem().unwrap_or_default();
        Some(format!(
            "{}{why} Your NVIDIA_API_KEY is set, so Rocinante can run on one of NVIDIA's hosted \
             models instead. Type the NVIDIA model to use, or press Enter for \
             {NVIDIA_DEFAULT_MODEL}.",
            self.note_prefix()
        ))
    }

    /// The note, as the start of a banner.
    fn note_prefix(&self) -> String {
        self.note
            .as_deref()
            .map(|n| format!("{n}. "))
            .unwrap_or_default()
    }

    /// The line above the list saying why it shows what it shows.
    pub fn banner(&self) -> Option<String> {
        let Some(why) = self.ollama_problem() else {
            return self
                .note
                .as_ref()
                .map(|_| format!("{}Pick another:", self.note_prefix()));
        };
        let what = if !EMBEDDED_LLAMA {
            " Start Ollama and run rocinante again, or type provider/model.".to_string()
        } else if let (false, Some(dir)) = (self.models.is_empty(), &self.local_dir) {
            format!(" Models on this machine, from {}:", dir.display())
        } else if self.models.is_empty() {
            " Type the folder that holds your GGUF models, or the path to one model file."
                .to_string()
        } else {
            " Models that don't need it:".to_string()
        };
        Some(format!("{}{why}{what}", self.note_prefix()))
    }
}

/// Work out what the first launch offers.
pub async fn choices(config: &Config) -> Choices {
    let providers = api_providers(config);
    let ollama_url = config.providers.values().find_map(|p| match p {
        ProviderConfig::Ollama { base_url, .. } => Some(base_url.clone()),
        _ => None,
    });
    let catalog = tokio::time::timeout(
        DISCOVERY_TIMEOUT,
        provider_factory::catalog_with(config, &[]),
    )
    .await
    .ok();
    if let Some(catalog) = &catalog
        && catalog.ollama_reachable
        && !catalog.entries.is_empty()
    {
        return Choices {
            source: Source::Ollama,
            models: catalog.picker_entries(),
            providers,
            local_dir: None,
            ollama_url,
            nvidia: None,
            note: None,
        };
    }
    let source = match &catalog {
        Some(c) if c.ollama_reachable => Source::OllamaEmpty,
        _ => Source::OllamaDown,
    };
    // Without Ollama: the GGUF files in the model folder, then aliases
    // whose provider isn't Ollama (a local file, an API model).
    let local_dir = lm::model_dir(config).filter(|d| d.is_dir());
    let mut models: Vec<ModelEntry> = match (&local_dir, EMBEDDED_LLAMA) {
        (Some(dir), true) => local_entries(&absolute(dir), config),
        _ => Vec::new(),
    };
    for (alias, m) in &config.models {
        let needs_ollama = matches!(
            config.providers.get(&m.provider),
            Some(ProviderConfig::Ollama { .. })
        );
        let local = lm::llama_providers(config).contains(&m.provider.as_str());
        let keyless = config.keyless_providers.contains_key(&m.provider);
        if needs_ollama || keyless || (local && !EMBEDDED_LLAMA) {
            continue;
        }
        // GGUF rows already carry their alias.
        if models.iter().any(|e| &e.value == alias) {
            continue;
        }
        models.push(ModelEntry {
            value: alias.clone(),
            label: format!("{}  ({alias})", m.model),
        });
    }
    let local_dir = local_dir.filter(|_| EMBEDDED_LLAMA);
    Choices {
        source,
        models,
        providers,
        local_dir,
        ollama_url,
        nvidia: nvidia_provider(config),
        note: None,
    }
}

/// The name of the provider that reaches NVIDIA's hosted models, when it is
/// on (Rocinante adds `nvidia` by itself when `NVIDIA_API_KEY` is set; a
/// config may name its own).
pub fn nvidia_provider(config: &Config) -> Option<String> {
    let is_nvidia = |p: &ProviderConfig| {
        matches!(p, ProviderConfig::Openai { base_url, .. }
            if base_url.contains("integrate.api.nvidia.com"))
    };
    if config
        .providers
        .get(NVIDIA_PUBLISHER)
        .is_some_and(is_nvidia)
    {
        return Some(NVIDIA_PUBLISHER.to_string());
    }
    let mut names: Vec<&String> = config
        .providers
        .iter()
        .filter(|(_, p)| is_nvidia(p))
        .map(|(name, _)| name)
        .collect();
    names.sort();
    names.first().map(|n| n.to_string())
}

/// The model to start on for what was typed at the NVIDIA question:
/// `provider/publisher/model`. Nothing typed means [`NVIDIA_DEFAULT_MODEL`];
/// a bare name (`nemotron-3.5-super-vl-120b-a12b`) is NVIDIA's own;
/// `meta/llama-…` is another publisher's; a full `nvidia/nvidia/…` is kept.
pub fn nvidia_model_ref(provider: &str, typed: &str) -> String {
    let t = typed.trim().trim_matches('/');
    let t = if t.is_empty() {
        NVIDIA_DEFAULT_MODEL
    } else {
        t
    };
    let id = match t.strip_prefix(&format!("{provider}/")) {
        Some(rest) if rest.contains('/') => rest,
        _ => t,
    };
    if id.contains('/') {
        format!("{provider}/{id}")
    } else {
        format!("{provider}/{NVIDIA_PUBLISHER}/{id}")
    }
}

/// The model to start on for an answer at the NVIDIA question: Enter alone
/// takes the built-in [`NVIDIA_ALIAS`] (remembered by that name, so it
/// follows the model a later release names), else [`nvidia_model_ref`].
pub fn nvidia_choice(config: &Config, provider: &str, typed: &str) -> String {
    let builtin = config
        .models
        .get(NVIDIA_ALIAS)
        .is_some_and(|m| m.provider == provider && m.model == NVIDIA_DEFAULT_MODEL);
    if typed.trim().trim_matches('/').is_empty() && builtin {
        NVIDIA_ALIAS.to_string()
    } else {
        nvidia_model_ref(provider, typed)
    }
}

/// NVIDIA's own ID for a model reference, for "connecting to …".
pub fn nvidia_shown(config: &Config, model: &str) -> String {
    config
        .resolve_model(model)
        .map(|m| m.model)
        .unwrap_or_else(|| model.to_string())
}

/// Send `model` (a `provider/publisher/model` reference) one tiny request,
/// to be sure it answers before Rocinante starts on it. The error says why
/// in words a person can act on.
pub async fn check_nvidia_model(config: &Config, model: &str) -> Result<(), String> {
    let resolved = provider_factory::resolve(config, model).map_err(|e| e.to_string())?;
    let id = resolved.model.model.clone();
    match tokio::time::timeout(NVIDIA_CHECK_TIMEOUT, ask_once(resolved)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(explain_nvidia_error(&e, &id)),
        Err(_) => Err(format!(
            "`{id}` didn't answer within {}s",
            NVIDIA_CHECK_TIMEOUT.as_secs()
        )),
    }
}

/// One tiny request to a model; done at the first sign of an answer.
async fn ask_once(resolved: provider_factory::ResolvedModel) -> Result<(), ProviderError> {
    let id = resolved.model.model.clone();
    let req = ChatRequest {
        model: id.clone(),
        messages: vec![Message::user("Reply with one word: ready")],
        tools: Vec::new(),
        params: GenParams {
            max_tokens: Some(16),
            effort: Effort::Low,
            ..Default::default()
        },
        format: None,
    };
    let mut stream = resolved.provider.chat(req).await?;
    // The first sign of an answer is enough.
    while let Some(delta) = stream.next().await {
        if matches!(
            delta?,
            ChatDelta::Text(_) | ChatDelta::Thinking(_) | ChatDelta::Done(_)
        ) {
            break;
        }
    }
    Ok(())
}

/// Why a remembered model can't be started on any more: NVIDIA no longer
/// has it. Only NVIDIA is asked (its catalog changes often, and listing it
/// costs nothing). A model missing from NVIDIA's list is then asked once,
/// and only NVIDIA's "no such model" (404) counts: the list may not hold
/// every model a key can use, and a slow, busy or unreachable NVIDIA is no
/// reason to drop a model. `None`: start on it.
pub async fn gone_model(config: &Config, name: &str) -> Option<String> {
    let m = config.resolve_model(name.trim())?;
    let ProviderConfig::Openai {
        base_url,
        api_key_env,
        ..
    } = config.providers.get(&m.provider)?
    else {
        return None;
    };
    if !base_url.contains("integrate.api.nvidia.com") {
        return None;
    }
    gone_from(config, name, base_url, api_key_env, &m.model).await
}

/// [`gone_model`] for a provider at `base_url` (any address: a test seam).
async fn gone_from(
    config: &Config,
    name: &str,
    base_url: &str,
    key_env: &str,
    id: &str,
) -> Option<String> {
    let listed = list_models(base_url, key_env).await?;
    if listed.iter().any(|l| l.eq_ignore_ascii_case(id)) {
        return None;
    }
    let resolved = provider_factory::resolve(config, name).ok()?;
    match tokio::time::timeout(GONE_PROBE_TIMEOUT, ask_once(resolved)).await {
        Ok(Err(ProviderError::Api { status: 404, .. })) => Some(format!(
            "NVIDIA no longer has `{id}`, the model Rocinante last ran on"
        )),
        _ => None,
    }
}

/// The model IDs an OpenAI-style API lists at `GET {base_url}/models`, or
/// `None` when it doesn't answer with any.
async fn list_models(base_url: &str, key_env: &str) -> Option<Vec<String>> {
    let client = reqwest::Client::builder()
        .timeout(GONE_LIST_TIMEOUT)
        .build()
        .ok()?;
    let mut req = client.get(format!("{}/models", base_url.trim_end_matches('/')));
    if let Ok(key) = std::env::var(key_env) {
        req = req.bearer_auth(key);
    }
    let resp = req.send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body: serde_json::Value = resp.json().await.ok()?;
    let ids: Vec<String> = body["data"]
        .as_array()?
        .iter()
        .filter_map(|m| m["id"].as_str().map(String::from))
        .collect();
    (!ids.is_empty()).then_some(ids)
}

fn explain_nvidia_error(e: &ProviderError, id: &str) -> String {
    match e {
        ProviderError::Api {
            status: 401 | 403, ..
        } => "NVIDIA turned down the key in NVIDIA_API_KEY (a new one is free at \
              build.nvidia.com)"
            .to_string(),
        ProviderError::Api { status: 404, .. } => {
            format!("NVIDIA has no model called `{id}` (build.nvidia.com lists them)")
        }
        ProviderError::Api { status: 429, .. } => {
            "NVIDIA is limiting requests on this key; wait a minute and press Enter again"
                .to_string()
        }
        ProviderError::Api { status, message } => {
            let message = message.trim();
            let short: String = message.chars().take(200).collect();
            format!("NVIDIA answered {status} for `{id}`: {short}")
        }
        ProviderError::Http(err) => format!("couldn't reach NVIDIA ({err})"),
        other => other.to_string(),
    }
}

/// Names of configured API providers (their keys were checked at load), for
/// `provider/…` hints.
fn api_providers(config: &Config) -> Vec<String> {
    let mut providers: Vec<String> = config
        .providers
        .iter()
        .filter(|(_, p)| {
            matches!(
                p,
                ProviderConfig::Anthropic { .. }
                    | ProviderConfig::Gemini { .. }
                    | ProviderConfig::Openai { .. }
                    | ProviderConfig::Bedrock { .. }
            )
        })
        .map(|(name, _)| name.clone())
        .collect();
    providers.sort();
    providers
}

/// Picker rows for the GGUF files in `dir`: the alias when one points at
/// the file, else `local/<absolute path>`, which resolves without the model
/// folder being configured yet.
fn local_entries(dir: &Path, config: &Config) -> Vec<ModelEntry> {
    lm::list(dir, config)
        .into_iter()
        .map(|m| ModelEntry {
            value: m
                .aliases
                .first()
                .cloned()
                .unwrap_or_else(|| format!("{}/{}", lm::PROVIDER, absolute(&m.path).display())),
            label: m.label(),
        })
        .collect()
}

fn absolute(p: &Path) -> PathBuf {
    let p = lm::expand_tilde(&p.to_string_lossy());
    if p.is_relative() {
        std::env::current_dir().map(|d| d.join(&p)).unwrap_or(p)
    } else {
        p
    }
}

/// Whether typed text means a place on disk (a folder or a model file)
/// rather than a model name — `anthropic/claude-…` has a slash too.
pub fn is_fs_path(text: &str) -> bool {
    let t = text.trim();
    if t.is_empty() {
        return false;
    }
    t.starts_with('/')
        || t.starts_with('~')
        || t.starts_with('.')
        || t.starts_with('\\')
        || Path::new(t).is_absolute()
        || t.to_ascii_lowercase().ends_with(".gguf")
        || absolute(Path::new(t)).exists()
}

/// What a typed folder or file path gives.
#[derive(Debug)]
pub enum PathAnswer {
    /// A model file: start on it.
    Model(String),
    /// A folder of GGUF models: list these. The folder was saved as
    /// `[defaults] local_model_dir` (so `/localmodel` knows it), or `saved`
    /// says why not.
    Folder {
        dir: PathBuf,
        models: Vec<ModelEntry>,
        saved: Result<PathBuf, String>,
    },
    /// Nothing usable there: say why and ask again.
    Retry(String),
}

/// Interpret a folder or model file typed into the first-launch picker.
pub fn answer_path(text: &str, config: &Config) -> PathAnswer {
    answer_path_with(text, config, lm::save_model_dir)
}

fn answer_path_with(
    text: &str,
    config: &Config,
    save: impl FnOnce(&Path) -> Result<PathBuf, String>,
) -> PathAnswer {
    if !EMBEDDED_LLAMA {
        return PathAnswer::Retry(
            "this build of Rocinante can't run model files (no embedded llama.cpp) — start Ollama instead"
                .into(),
        );
    }
    let path = absolute(Path::new(text.trim()));
    if path.is_file() {
        let is_gguf = path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("gguf"));
        return if is_gguf {
            PathAnswer::Model(format!("{}/{}", lm::PROVIDER, path.display()))
        } else {
            PathAnswer::Retry(format!("{} is not a GGUF model file", path.display()))
        };
    }
    if path.is_dir() {
        let models = local_entries(&path, config);
        if models.is_empty() {
            return PathAnswer::Retry(format!(
                "no GGUF models in {} — try another folder, or the path to a .gguf file",
                path.display()
            ));
        }
        let saved = save(&path);
        return PathAnswer::Folder {
            dir: path,
            models,
            saved,
        };
    }
    PathAnswer::Retry(format!("nothing at {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> Config {
        let missing = Path::new("/nonexistent/a.toml");
        crate::config::load_from(missing, missing).unwrap()
    }

    fn folder_with_models() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("qwen3-8b-q4.gguf"), b"GGUF").unwrap();
        std::fs::create_dir(dir.path().join("lmstudio")).unwrap();
        std::fs::write(dir.path().join("lmstudio/gemma-4b.GGUF"), b"GGUF").unwrap();
        std::fs::write(dir.path().join("notes.txt"), b"hi").unwrap();
        dir
    }

    #[test]
    fn paths_are_told_apart_from_model_names() {
        let dir = folder_with_models();
        for path in [
            "/models",
            "~/models",
            "./models",
            "../models",
            "qwen.gguf",
            "sub/qwen.GGUF",
        ] {
            assert!(is_fs_path(path), "{path}");
        }
        assert!(is_fs_path(&dir.path().display().to_string()));
        for name in ["", "qwen3:8b", "anthropic/claude-opus-4-8", "hf.co/x/y:Q4"] {
            assert!(!is_fs_path(name), "{name}");
        }
    }

    #[test]
    #[cfg_attr(not(feature = "llama"), ignore = "needs the embedded llama.cpp")]
    fn a_model_file_starts_on_it() {
        let dir = folder_with_models();
        let file = dir.path().join("qwen3-8b-q4.gguf");
        let answer = answer_path_with(&file.display().to_string(), &config(), |_| {
            panic!("a file is not saved as the folder")
        });
        match answer {
            PathAnswer::Model(m) => assert_eq!(m, format!("local/{}", file.display())),
            other => panic!("{other:?}"),
        }
        let txt = dir.path().join("notes.txt");
        assert!(matches!(
            answer_path_with(&txt.display().to_string(), &config(), |_| unreachable!()),
            PathAnswer::Retry(m) if m.contains("not a GGUF")
        ));
    }

    #[test]
    #[cfg_attr(not(feature = "llama"), ignore = "needs the embedded llama.cpp")]
    fn a_folder_lists_its_models_and_is_saved() {
        let dir = folder_with_models();
        let mut saved_as = None;
        let answer = answer_path_with(&dir.path().display().to_string(), &config(), |d| {
            saved_as = Some(d.to_path_buf());
            Ok(PathBuf::from("/home/me/.rocinante/config.toml"))
        });
        let PathAnswer::Folder {
            dir: got,
            models,
            saved,
        } = answer
        else {
            panic!("expected a folder");
        };
        assert_eq!(got, dir.path());
        assert_eq!(saved_as.as_deref(), Some(dir.path()));
        assert!(saved.is_ok());
        let values: Vec<&str> = models.iter().map(|m| m.value.as_str()).collect();
        assert_eq!(values.len(), 2, "{values:?}");
        // `local/<absolute path>` (`local//tmp/…`, or `local/C:\…` on Windows).
        assert!(
            values.iter().all(|v| v
                .strip_prefix("local/")
                .is_some_and(|p| Path::new(p).is_absolute())),
            "{values:?}"
        );
        assert!(models[0].label.starts_with("gemma-4b"), "{:?}", models[0]);
        // Each row resolves on its own: no model folder configured.
        let cfg = config();
        for v in values {
            let r = provider_factory::resolve(&cfg, v).unwrap();
            assert!(r.model.model.to_lowercase().ends_with(".gguf"));
        }
    }

    #[test]
    #[cfg_attr(not(feature = "llama"), ignore = "needs the embedded llama.cpp")]
    fn empty_or_missing_places_ask_again() {
        let empty = tempfile::tempdir().unwrap();
        assert!(matches!(
            answer_path_with(&empty.path().display().to_string(), &config(), |_| unreachable!()),
            PathAnswer::Retry(m) if m.contains("no GGUF models")
        ));
        assert!(matches!(
            answer_path_with("/no/such/place", &config(), |_| unreachable!()),
            PathAnswer::Retry(m) if m.contains("nothing at")
        ));
    }

    #[test]
    fn typed_nvidia_names_become_model_references() {
        let r = |typed: &str| nvidia_model_ref("nvidia", typed);
        let default = "nvidia/nvidia/nemotron-3.5-super-vl-120b-a12b";
        assert_eq!(r(""), default);
        assert_eq!(r("   "), default);
        assert_eq!(r("nemotron-3.5-super-vl-120b-a12b"), default);
        assert_eq!(r("nvidia/nemotron-3.5-super-vl-120b-a12b"), default);
        assert_eq!(r("nvidia/nvidia/nemotron-3.5-super-vl-120b-a12b"), default);
        assert_eq!(
            r(" nemotron-3.5-lightning-30b-a3b \n"),
            "nvidia/nvidia/nemotron-3.5-lightning-30b-a3b"
        );
        assert_eq!(
            r("meta/llama-3.3-70b-instruct"),
            "nvidia/meta/llama-3.3-70b-instruct"
        );
        // A provider the config named differently.
        assert_eq!(
            nvidia_model_ref("nim", "nemotron-x"),
            "nim/nvidia/nemotron-x"
        );
        assert_eq!(nvidia_model_ref("nim", "nim/meta/llama"), "nim/meta/llama");
    }

    #[test]
    fn the_nvidia_provider_is_found_by_its_address() {
        let mut cfg = config();
        cfg.providers.retain(|_, p| {
            !matches!(p, ProviderConfig::Openai { base_url, .. }
                if base_url.contains("integrate.api.nvidia.com"))
        });
        assert_eq!(nvidia_provider(&cfg), None);
        let nvidia = || ProviderConfig::Openai {
            base_url: NVIDIA_BASE_URL.into(),
            api_key_env: "NVIDIA_API_KEY".into(),
            concurrency: 4,
        };
        cfg.providers.insert("nim".into(), nvidia());
        assert_eq!(nvidia_provider(&cfg).as_deref(), Some("nim"));
        cfg.providers.insert("nvidia".into(), nvidia());
        assert_eq!(nvidia_provider(&cfg).as_deref(), Some("nvidia"));
        // Some other OpenAI-compatible service is not NVIDIA.
        let mut other = config();
        other.providers.clear();
        other.providers.insert(
            "nvidia".into(),
            ProviderConfig::Openai {
                base_url: "https://openrouter.ai/api/v1".into(),
                api_key_env: "OPENROUTER_API_KEY".into(),
                concurrency: 4,
            },
        );
        assert_eq!(nvidia_provider(&other), None);
    }

    #[tokio::test]
    async fn without_ollama_an_nvidia_key_asks_for_an_nvidia_model() {
        let mut cfg = config();
        cfg.providers.insert(
            "ollama".into(),
            ProviderConfig::ollama("http://127.0.0.1:9"),
        );
        cfg.providers.insert(
            "nvidia".into(),
            ProviderConfig::Openai {
                base_url: NVIDIA_BASE_URL.into(),
                api_key_env: "NVIDIA_API_KEY".into(),
                concurrency: 4,
            },
        );
        let c = choices(&cfg).await;
        assert_eq!(c.source, Source::OllamaDown);
        assert_eq!(c.nvidia.as_deref(), Some("nvidia"));
        let banner = c.nvidia_banner().unwrap();
        assert!(banner.contains("Ollama isn't running"), "{banner}");
        assert!(banner.contains("NVIDIA_API_KEY"), "{banner}");
        assert!(banner.contains(NVIDIA_DEFAULT_MODEL), "{banner}");

        // No NVIDIA provider (the real environment may add one): nothing to
        // ask.
        cfg.providers
            .retain(|_, p| !matches!(p, ProviderConfig::Openai { .. }));
        let c = choices(&cfg).await;
        assert_eq!(c.nvidia, None);
        assert_eq!(c.nvidia_banner(), None);
    }

    /// Talks to NVIDIA with the real `NVIDIA_API_KEY`:
    /// `cargo test -p rocinante-core live_nvidia -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore = "needs NVIDIA_API_KEY and the network"]
    async fn live_nvidia_default_answers_and_a_typo_is_explained() {
        let cfg = config();
        let provider = nvidia_provider(&cfg).expect("NVIDIA_API_KEY is not set");
        let good = nvidia_model_ref(&provider, "");
        let started = std::time::Instant::now();
        let ok = check_nvidia_model(&cfg, &good).await;
        println!("{good}: {ok:?} in {:.1}s", started.elapsed().as_secs_f32());
        assert!(ok.is_ok(), "{ok:?}");
        let bad = nvidia_model_ref(&provider, "nemotron-no-such-model-xyz");
        let why = check_nvidia_model(&cfg, &bad).await.unwrap_err();
        println!("{bad}: {why}");
        assert!(why.contains("nemotron-no-such-model-xyz"), "{why}");
    }

    /// A stand-in for NVIDIA: `GET /v1/models` lists `listed-model` (or
    /// fails, with `list_fails`); chat says 404 for `old-model`, 429 for
    /// `busy-model`, and answers for any other model. Returns the base URL.
    async fn fake_nvidia(list_fails: bool) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 8192];
                    let head_end = loop {
                        let n = sock.read(&mut tmp).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break at + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..head_end]).to_lowercase();
                    let length: usize = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .and_then(|v| v.trim().parse().ok())
                        .unwrap_or(0);
                    while buf.len() - head_end < length {
                        let n = sock.read(&mut tmp).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                    }
                    let body = String::from_utf8_lossy(&buf[head_end..]).to_string();
                    let json = "application/json";
                    let (status, kind, reply) = if head.starts_with("get /v1/models ") {
                        if list_fails {
                            ("503 Service Unavailable", json, "{}".to_string())
                        } else {
                            let list = r#"{"object":"list","data":[{"id":"nvidia/listed-model","object":"model"}]}"#;
                            ("200 OK", json, list.to_string())
                        }
                    } else if body.contains("nvidia/old-model") {
                        let gone =
                            r#"{"status":404,"title":"Not Found","detail":"Function not found"}"#;
                        ("404 Not Found", json, gone.to_string())
                    } else if body.contains("nvidia/busy-model") {
                        (
                            "429 Too Many Requests",
                            json,
                            r#"{"detail":"slow down"}"#.to_string(),
                        )
                    } else {
                        let chunk = r#"{"id":"x","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"content":"ready"},"finish_reason":null}]}"#;
                        (
                            "200 OK",
                            "text/event-stream",
                            format!("data: {chunk}\n\ndata: [DONE]\n\n"),
                        )
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\ncontent-type: {kind}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
                        reply.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        base
    }

    /// Only NVIDIA saying "no such model" makes a remembered model gone:
    /// not a model missing from its list that still answers, a busy
    /// NVIDIA, or a list that doesn't load.
    #[tokio::test]
    async fn a_remembered_model_is_gone_only_when_nvidia_says_so() {
        for list_fails in [false, true] {
            let base = fake_nvidia(list_fails).await;
            let mut cfg = config();
            cfg.providers.insert(
                "nv".into(),
                ProviderConfig::Openai {
                    base_url: base.clone(),
                    api_key_env: "PATH".into(),
                    concurrency: 4,
                },
            );
            let gone = |model: &'static str| {
                let (cfg, base) = (cfg.clone(), base.clone());
                async move {
                    let name = format!("nv/{model}");
                    gone_from(&cfg, &name, &base, "PATH", model).await
                }
            };
            assert_eq!(gone("nvidia/listed-model").await, None);
            assert_eq!(gone("nvidia/unlisted-model").await, None);
            assert_eq!(gone("nvidia/busy-model").await, None);
            let why = gone("nvidia/old-model").await;
            if list_fails {
                assert_eq!(why, None, "no list: start on it");
            } else {
                let why = why.unwrap();
                assert!(
                    why.contains("NVIDIA no longer has `nvidia/old-model`"),
                    "{why}"
                );
            }
        }
    }

    #[tokio::test]
    async fn only_nvidia_s_models_are_checked() {
        let base = fake_nvidia(false).await;
        let mut cfg = config();
        cfg.providers.insert(
            "nv".into(),
            ProviderConfig::Openai {
                base_url: base,
                api_key_env: "PATH".into(),
                concurrency: 4,
            },
        );
        // Not at NVIDIA's address: never asked, though it would say 404.
        assert_eq!(gone_model(&cfg, "nv/nvidia/old-model").await, None);
        assert_eq!(gone_model(&cfg, "no-such-provider/model").await, None);
    }

    #[test]
    fn the_picker_says_why_a_remembered_model_was_passed_over() {
        let mut c = Choices {
            source: Source::Ollama,
            models: vec![],
            providers: vec![],
            local_dir: None,
            ollama_url: None,
            nvidia: None,
            note: None,
        };
        assert_eq!(c.banner(), None);
        c.note =
            Some("NVIDIA no longer has `nvidia/old-model`, the model Rocinante last ran on".into());
        assert_eq!(
            c.banner().as_deref(),
            Some(
                "NVIDIA no longer has `nvidia/old-model`, the model Rocinante last ran on. Pick another:"
            )
        );
        c.source = Source::OllamaDown;
        c.nvidia = Some("nvidia".into());
        let banner = c.nvidia_banner().unwrap();
        assert!(
            banner.starts_with("NVIDIA no longer has `nvidia/old-model`, the model Rocinante last ran on. Ollama isn't running."),
            "{banner}"
        );
    }

    #[test]
    fn nvidia_errors_say_what_to_do() {
        let id = "nvidia/nemotron-x";
        let api = |status: u16| ProviderError::Api {
            status,
            message: "{\"detail\":\"nope\"}".into(),
        };
        assert!(explain_nvidia_error(&api(401), id).contains("NVIDIA_API_KEY"));
        assert!(explain_nvidia_error(&api(403), id).contains("NVIDIA_API_KEY"));
        assert!(
            explain_nvidia_error(&api(404), id).contains("no model called `nvidia/nemotron-x`")
        );
        assert!(explain_nvidia_error(&api(429), id).contains("wait a minute"));
        let other = explain_nvidia_error(&api(500), id);
        assert!(other.contains("500") && other.contains("nope"), "{other}");
    }

    #[tokio::test]
    #[cfg_attr(not(feature = "llama"), ignore = "needs the embedded llama.cpp")]
    async fn without_ollama_the_model_folder_is_offered() {
        let dir = folder_with_models();
        let mut cfg = config();
        // Nothing listens here: Ollama is "down".
        cfg.providers.insert(
            "ollama".into(),
            ProviderConfig::ollama("http://127.0.0.1:9"),
        );
        cfg.defaults.local_model_dir = Some(dir.path().display().to_string());
        // Only the aliases set here: not those the environment brings
        // (NVIDIA's `nemotron` when its key is set).
        cfg.models.clear();
        cfg.models.insert(
            "cloudy".into(),
            crate::config::ModelConfig {
                provider: "ollama".into(),
                model: "glm-5.3:cloud".into(),
                num_ctx: None,
                temperature: None,
                top_p: None,
                top_k: None,
            },
        );
        let c = choices(&cfg).await;
        assert_eq!(c.source, Source::OllamaDown);
        assert!(!c.takes_ollama_names());
        assert_eq!(
            c.models.len(),
            2,
            "GGUFs only, no Ollama alias: {:?}",
            c.models
        );
        assert!(!c.ask_path());
        let banner = c.banner().unwrap();
        assert!(
            banner.contains("Ollama isn't running at http://127.0.0.1:9"),
            "{banner}"
        );
        assert!(
            banner.contains(&dir.path().display().to_string()),
            "{banner}"
        );

        // No folder configured: ask for one.
        cfg.defaults.local_model_dir = None;
        let c = choices(&cfg).await;
        assert!(c.models.is_empty());
        assert!(c.ask_path());
        assert!(c.banner().unwrap().contains("Type the folder"));
    }
}
