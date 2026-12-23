//! Decision models: typed questions (choice, score, yes/no) answered in one
//! forward pass each, in the request shape of TypeSafe's System One API
//! (`POST /v1/systemone`). Two ways to reach one:
//!
//! * over HTTP: hosted jev at TypeSafe, a self-hosted OpenJev, Ollama,
//!   NVIDIA's API, or any llama-server running a decision model — a
//!   `type = "systemone"` provider; or Google's Gemini Decisions API
//!   (`gemini-decision-2`) on the Gemini provider, which asks the same
//!   questions in a request of its own shape;
//! * in-process: a local decision GGUF (Julia-1, kev, …) on the embedded
//!   llama.cpp, nothing to install. A GGUF is a decision model when its
//!   metadata has `<arch>.decision.type`.
//!
//! `decide` builds the requests and reads the answers; this module knows
//! which model is a decision model and where its requests go.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use crate::config::{Config, ProviderConfig};
use crate::local_models;

/// The request shape of a decision API. Both answer the same way
/// (`{"answers": {id: …}}`, each with its odds).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Api {
    /// TypeSafe's System One: `POST …/v1/systemone`, a Bearer key.
    SystemOne,
    /// Google's Gemini Decisions API: `POST …/v1beta/decisions`, the key in
    /// `x-goog-api-key`, the state as `input`, and a yes/no question's
    /// descriptions as `true_description` and `false_description`.
    Gemini,
}

/// Where a decision model's requests go.
#[derive(Debug, Clone, PartialEq)]
pub enum Backend {
    /// A decision API over HTTP.
    Http {
        provider: String,
        api: Api,
        /// The full endpoint URL (`…/v1/systemone`, `…/v1beta/decisions`).
        url: String,
        key_env: Option<String>,
        model: String,
    },
    /// A decision GGUF on the embedded llama.cpp.
    Local {
        path: PathBuf,
        threads: u32,
        gpu_layers: Option<i32>,
        /// `laya`, `kev`, `openjev`, …
        family: String,
    },
}

/// Why a request got no answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AskError {
    /// Refused as it stands (bad questions, a state too long for the model):
    /// sending it again fails the same way.
    Rejected(String),
    /// Anything else: unreachable, a refused key, overloaded past the
    /// retries, a model that would not load.
    Failed(String),
}

impl std::fmt::Display for AskError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AskError::Rejected(m) | AskError::Failed(m) => f.write_str(m),
        }
    }
}

/// One question of a System One request.
#[derive(Debug, Clone, PartialEq)]
pub struct WireQuestion {
    pub id: String,
    pub kind: WireKind,
    pub instructions: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum WireKind {
    /// One of the options (keys of `criteria`).
    Choice(Vec<String>),
    /// A level of the scale, lowest first (`criteria` is the list).
    Score(Vec<String>),
    /// True or false: `noul` is the probability of true. The descriptions
    /// of true and false, when given, say what each means.
    Noul(Option<(String, String)>),
}

/// The request as JSON text, keys in the order given: a decision model
/// reads the options in that order, and the order changes its answers (a
/// JSON map would sort them).
pub fn request_json(
    api: Api,
    model: Option<&str>,
    state: &str,
    questions: &[WireQuestion],
) -> String {
    let s = |v: &str| Value::String(v.to_string()).to_string();
    let gemini = api == Api::Gemini;
    // an option with no description
    let none = if gemini { "\"\"" } else { "null" };
    let mut out = String::from("{");
    if let Some(model) = model {
        out.push_str(&format!("\"model\":{},", s(model)));
    }
    let state_key = if gemini { "input" } else { "state" };
    out.push_str(&format!("\"{state_key}\":{},\"questions\":{{", s(state)));
    for (i, q) in questions.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let (kind, criteria) = match &q.kind {
            WireKind::Choice(options) => (
                "choice",
                format!(
                    ",\"criteria\":{{{}}}",
                    options
                        .iter()
                        .map(|o| format!("{}:{none}", s(o)))
                        .collect::<Vec<_>>()
                        .join(",")
                ),
            ),
            WireKind::Score(levels) => (
                "score",
                format!(
                    ",\"criteria\":[{}]",
                    levels.iter().map(|l| s(l)).collect::<Vec<_>>().join(",")
                ),
            ),
            WireKind::Noul(None) => ("noul", String::new()),
            WireKind::Noul(Some((yes, no))) if gemini => (
                "noul",
                format!(
                    ",\"criteria\":{{\"true_description\":{},\"false_description\":{}}}",
                    s(yes),
                    s(no)
                ),
            ),
            WireKind::Noul(Some((yes, no))) => (
                "noul",
                format!(",\"criteria\":{{\"false\":{},\"true\":{}}}", s(no), s(yes)),
            ),
        };
        out.push_str(&format!(
            "{}:{{\"type\":\"{kind}\",\"instructions\":{}{criteria}}}",
            s(&q.id),
            s(&q.instructions)
        ));
    }
    out.push_str("}}");
    out
}

/// Retries of a request the API turned away for load (429, 503, 529).
const RETRIES: u32 = 3;

impl Backend {
    /// The decision model `name` refers to, or `None` when it names a chat
    /// model (which `fred` runs on). `name` is what `[decisions] model` or
    /// a `decide` call holds: `provider/model`, a `[models]` alias, a local
    /// model name or a GGUF path.
    pub fn for_model(config: &Config, name: &str) -> Result<Option<Backend>, String> {
        let name = name.trim();
        let explicit = config.models.contains_key(name)
            || name.split_once('/').is_some_and(|(p, _)| {
                config.providers.contains_key(p) || config.keyless_providers.contains_key(p)
            });
        if explicit {
            let Some(m) = config.resolve_model(name) else {
                return Ok(None);
            };
            if let Some(why) = config.keyless_providers.get(&m.provider) {
                return Err(format!(
                    "{why}, so the `{}` provider is off; set it up and restart Rocinante",
                    m.provider
                ));
            }
            return match config.providers.get(&m.provider) {
                Some(ProviderConfig::Systemone {
                    base_url,
                    api_key_env,
                    ..
                }) => Ok(Some(Backend::Http {
                    provider: m.provider.clone(),
                    api: Api::SystemOne,
                    url: endpoint(base_url),
                    key_env: api_key_env.clone(),
                    model: m.model.clone(),
                })),
                Some(ProviderConfig::Gemini {
                    base_url,
                    api_key_env,
                    ..
                }) if is_gemini_decision(&m.model) => Ok(Some(Backend::Http {
                    provider: m.provider.clone(),
                    api: Api::Gemini,
                    url: gemini_endpoint(base_url),
                    key_env: Some(api_key_env.clone()),
                    model: m.model.clone(),
                })),
                Some(ProviderConfig::Llamacpp {
                    threads,
                    gpu_layers,
                }) => {
                    let file = local_models::resolve(
                        &m.model,
                        local_models::model_dir(config).as_deref(),
                    )?;
                    Ok(local(file, *threads, *gpu_layers))
                }
                _ => Ok(None),
            };
        }
        // `jev`, `jev-latest`, `openjev-latest`: TypeSafe's models, on the
        // System One provider that is set up.
        let lower = name.to_ascii_lowercase();
        if lower.starts_with("jev") || lower.starts_with("openjev") {
            return jev(config, name).map(Some);
        }
        // `gemini-decision-2`: Google's, on the Gemini provider.
        if is_gemini_decision(name) {
            return gemini(config, name).map(Some);
        }
        // A local file or a model in the folder: a decision model if its
        // metadata says so.
        let (threads, gpu_layers) = config
            .providers
            .values()
            .find_map(|p| match p {
                ProviderConfig::Llamacpp {
                    threads,
                    gpu_layers,
                } => Some((*threads, *gpu_layers)),
                _ => None,
            })
            .unwrap_or_default();
        let dir = local_models::model_dir(config);
        match local_models::resolve(name, dir.as_deref()) {
            Ok(file) => Ok(local(file, threads, gpu_layers)),
            // A path that isn't there is a mistake; any other name may be a
            // chat model elsewhere (an Ollama tag).
            Err(e) if is_file_path(name) => Err(e),
            Err(_) => Ok(None),
        }
    }

    /// [`Backend::for_model`], and a model on an Ollama provider that
    /// Ollama says is a decision model (`/api/show` capabilities include
    /// `decision`: clef, Nemotron 3.5 Decision, …): Ollama answers those on
    /// its System One API, and refuses them on chat.
    pub async fn find(config: &Config, name: &str) -> Result<Option<Backend>, String> {
        if let Some(found) = Backend::for_model(config, name)? {
            return Ok(Some(found));
        }
        let Some(m) = config.resolve_model(name.trim()) else {
            return Ok(None);
        };
        let Some(ProviderConfig::Ollama { base_url, .. }) = config.providers.get(&m.provider)
        else {
            return Ok(None);
        };
        if !ollama_decides(base_url, &m.model).await {
            return Ok(None);
        }
        Ok(Some(Backend::Http {
            provider: m.provider.clone(),
            api: Api::SystemOne,
            url: endpoint(base_url),
            key_env: None,
            model: m.model.clone(),
        }))
    }

    /// For the report header: the model and how it runs.
    pub fn label(&self) -> String {
        match self {
            Backend::Http {
                api: Api::Gemini,
                model,
                ..
            } => format!("{model} (Gemini Decisions API)"),
            Backend::Http { url, model, .. } => {
                let host = url
                    .split("://")
                    .nth(1)
                    .and_then(|rest| rest.split('/').next())
                    .unwrap_or(url);
                format!("{model} (System One at {host})")
            }
            Backend::Local { path, family, .. } => format!(
                "{} ({family} decision model, in-process)",
                local_models::display_name(path)
            ),
        }
    }

    /// Send one request; the answer is the response body (`{"answers":
    /// {id: ...}, "usage": {...}}`).
    pub async fn ask(&self, state: &str, questions: &[WireQuestion]) -> Result<Value, AskError> {
        match self {
            Backend::Http {
                api,
                url,
                key_env,
                model,
                ..
            } => {
                let key = match key_env {
                    Some(var) => Some(
                        std::env::var(var)
                            .map_err(|_| AskError::Failed(format!("`{var}` is not set")))?,
                    ),
                    None => None,
                };
                let body = request_json(*api, Some(model), state, questions);
                post(*api, url, key.as_deref(), body).await
            }
            Backend::Local {
                path,
                threads,
                gpu_layers,
                ..
            } => {
                let body = request_json(Api::SystemOne, None, state, questions);
                ask_local(path, *threads, *gpu_layers, &body).await
            }
        }
    }
}

/// Google's decision models (`gemini-decision-1`, `gemini-decision-2`):
/// they answer decisions, not chat.
pub fn is_gemini_decision(model: &str) -> bool {
    let m = model.trim().to_ascii_lowercase();
    m.strip_prefix("models/")
        .unwrap_or(&m)
        .starts_with("gemini-decision")
}

/// A bare Gemini decision model name, on the Gemini provider.
fn gemini(config: &Config, name: &str) -> Result<Backend, String> {
    let found: Vec<(&String, &String, &String)> = config
        .providers
        .iter()
        .filter_map(|(n, p)| match p {
            ProviderConfig::Gemini {
                base_url,
                api_key_env,
                ..
            } => Some((n, base_url, api_key_env)),
            _ => None,
        })
        .collect();
    let pick = match found.as_slice() {
        [one] => Some(*one),
        many => many
            .iter()
            .find(|(n, _, _)| n.as_str() == "gemini")
            .copied(),
    };
    match pick {
        Some((provider, base_url, key_env)) => Ok(Backend::Http {
            provider: provider.clone(),
            api: Api::Gemini,
            url: gemini_endpoint(base_url),
            key_env: Some(key_env.clone()),
            model: name.trim().to_string(),
        }),
        None if found.is_empty() => Err(match config.keyless_providers.get("gemini") {
            Some(why) => format!("`{name}` is Google's decision model, and {why}"),
            None => format!(
                "`{name}` is Google's decision model, and no Gemini provider is set up: set \
                 GEMINI_API_KEY"
            ),
        }),
        None => Err(format!(
            "several Gemini providers are set up ({}): name one, e.g. `{}/{name}`",
            found
                .iter()
                .map(|(n, _, _)| n.as_str())
                .collect::<Vec<_>>()
                .join(", "),
            found[0].0
        )),
    }
}

/// Whether Ollama at `base_url` lists `model` as a decision model. No
/// answer (Ollama down, an unknown model) is no: the model is asked as a
/// chat model, which says what is wrong.
async fn ollama_decides(base_url: &str, model: &str) -> bool {
    let base = base_url.trim().trim_end_matches('/');
    let base = base.strip_suffix("/v1").unwrap_or(base);
    let Ok(client) = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
    else {
        return false;
    };
    let Ok(resp) = client
        .post(format!("{base}/api/show"))
        .json(&serde_json::json!({ "model": model }))
        .send()
        .await
    else {
        return false;
    };
    if !resp.status().is_success() {
        return false;
    }
    resp.json::<Value>().await.ok().is_some_and(|v| {
        v["capabilities"]
            .as_array()
            .is_some_and(|c| c.iter().any(|c| c == "decision"))
    })
}

/// A local file as a decision model, or `None` for a chat GGUF.
fn local(file: PathBuf, threads: u32, gpu_layers: Option<i32>) -> Option<Backend> {
    decision_family(&file).map(|family| Backend::Local {
        path: file,
        threads,
        gpu_layers,
        family,
    })
}

fn is_file_path(name: &str) -> bool {
    let n = name.trim();
    n.starts_with('/')
        || n.starts_with('~')
        || n.starts_with("./")
        || n.starts_with("../")
        || Path::new(n).is_absolute()
        || n.to_ascii_lowercase().ends_with(".gguf")
}

/// A bare jev name on the System One provider that is set up.
fn jev(config: &Config, name: &str) -> Result<Backend, String> {
    let providers: Vec<(&String, &String, &Option<String>)> = config
        .providers
        .iter()
        .filter_map(|(n, p)| match p {
            ProviderConfig::Systemone {
                base_url,
                api_key_env,
                ..
            } => Some((n, base_url, api_key_env)),
            _ => None,
        })
        .collect();
    let model = if name.eq_ignore_ascii_case("jev") {
        "jev-latest".to_string()
    } else {
        name.to_string()
    };
    match providers.as_slice() {
        [(provider, base_url, key_env)] => Ok(Backend::Http {
            provider: (*provider).clone(),
            api: Api::SystemOne,
            url: endpoint(base_url),
            key_env: (*key_env).clone(),
            model,
        }),
        [] => Err(format!(
            "`{name}` is one of TypeSafe's decision models, and no System One provider is set \
             up: set TYPESAFE_API_KEY for hosted jev, or add `[providers.openjev]` with \
             `type = \"systemone\"` and `base_url = \"http://127.0.0.1:8000\"` for OpenJev"
        )),
        many => Err(format!(
            "several System One providers are set up ({}): name one, e.g. `{}/{model}`",
            many.iter()
                .map(|(n, _, _)| n.as_str())
                .collect::<Vec<_>>()
                .join(", "),
            many[0].0
        )),
    }
}

/// `https://api.typesafe.ai` (or `…/v1`) → `https://api.typesafe.ai/v1/systemone`.
pub fn endpoint(base_url: &str) -> String {
    let base = base_url.trim().trim_end_matches('/');
    if base.ends_with("/v1/systemone") {
        base.to_string()
    } else if base.ends_with("/v1") {
        format!("{base}/systemone")
    } else {
        format!("{base}/v1/systemone")
    }
}

/// The Gemini Decisions endpoint from the Gemini provider's base URL.
pub fn gemini_endpoint(base_url: &str) -> String {
    let base = base_url.trim().trim_end_matches('/');
    if base.ends_with("/v1beta/decisions") {
        base.to_string()
    } else if base.ends_with("/v1beta") {
        format!("{base}/decisions")
    } else {
        format!("{base}/v1beta/decisions")
    }
}

/// The decision family a GGUF's metadata names (`<arch>.decision.type`),
/// `None` for any other model or a file that isn't a readable GGUF.
pub fn decision_family(path: &Path) -> Option<String> {
    use crate::ram::Meta;
    let meta = crate::ram::read_gguf_meta(path).ok()?;
    let Some(Meta::Str(arch)) = meta.get("general.architecture") else {
        return None;
    };
    match meta.get(&format!("{arch}.decision.type")) {
        Some(Meta::Str(family)) if !family.is_empty() => Some(family.clone()),
        _ => None,
    }
}

async fn post(api: Api, url: &str, key: Option<&str>, body: String) -> Result<Value, AskError> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(180))
        .build()
        .map_err(|e| AskError::Failed(format!("HTTP client: {e}")))?;
    let mut delay = Duration::from_secs(1);
    for attempt in 0..=RETRIES {
        let mut req = client
            .post(url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body.clone());
        req = match (key, api) {
            (Some(key), Api::Gemini) => req.header("x-goog-api-key", key),
            (Some(key), Api::SystemOne) => req.bearer_auth(key),
            (None, _) => req,
        };
        let resp = req
            .send()
            .await
            .map_err(|e| AskError::Failed(format!("cannot reach {url}: {e}")))?;
        let status = resp.status().as_u16();
        let wait = resp
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map(|s| Duration::from_secs(s.min(30)));
        let text = resp.text().await.unwrap_or_default();
        if (200..300).contains(&status) {
            return serde_json::from_str(&text).map_err(|e| {
                AskError::Failed(format!(
                    "{url} answered with something other than JSON: {e}"
                ))
            });
        }
        if matches!(status, 429 | 503 | 529) && attempt < RETRIES {
            tokio::time::sleep(wait.unwrap_or(delay)).await;
            delay *= 2;
            continue;
        }
        let message = error_message(&text);
        return Err(match status {
            400 | 413 | 415 | 422 => AskError::Rejected(format!("{status}: {message}")),
            401 | 403 => AskError::Failed(format!("the API key was refused ({status}): {message}")),
            404 if api == Api::Gemini => {
                AskError::Failed(format!("404: {message} — is the model name right?"))
            }
            404 => AskError::Failed(format!(
                "{url} has no System One API (404): {message} — is the provider's base_url right?"
            )),
            _ => AskError::Failed(format!("{status}: {message}")),
        });
    }
    unreachable!("the last attempt returns")
}

/// The message of an error body: `{"error": {"message"}}`, `{"error":
/// "…"}`, `{"message"}`, or the text itself.
fn error_message(text: &str) -> String {
    let parsed: Option<Value> = serde_json::from_str(text).ok();
    let found = parsed.as_ref().and_then(|v| {
        v.pointer("/error/message")
            .or_else(|| v.get("error").filter(|e| e.is_string()))
            .or_else(|| v.get("message"))
            .or_else(|| v.get("detail"))
            .and_then(Value::as_str)
            .map(str::to_string)
    });
    let message = found.unwrap_or_else(|| text.trim().to_string());
    if message.is_empty() {
        "no details".into()
    } else {
        message.chars().take(300).collect()
    }
}

#[cfg(feature = "llama")]
async fn ask_local(
    path: &Path,
    threads: u32,
    gpu_layers: Option<i32>,
    body: &str,
) -> Result<Value, AskError> {
    let settings = rocinante_llama::LlamaSettings {
        threads,
        gpu_layers,
    };
    match rocinante_llama::decide(path, &settings, body).await {
        Ok(d) => Ok(d.response),
        Err(rocinante_llama::DecideError::BadRequest(m)) => Err(AskError::Rejected(m)),
        Err(rocinante_llama::DecideError::Failed(m)) => Err(AskError::Failed(m)),
    }
}

#[cfg(not(feature = "llama"))]
async fn ask_local(
    _path: &Path,
    _threads: u32,
    _gpu_layers: Option<i32>,
    _body: &str,
) -> Result<Value, AskError> {
    Err(AskError::Failed(
        "this build of Rocinante has no embedded llama.cpp (built without the `llama` feature)"
            .into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ModelConfig;

    #[test]
    fn the_endpoint_is_found_from_any_base_url() {
        for base in [
            "https://api.typesafe.ai",
            "https://api.typesafe.ai/",
            "https://api.typesafe.ai/v1",
            "https://api.typesafe.ai/v1/systemone",
        ] {
            assert_eq!(
                endpoint(base),
                "https://api.typesafe.ai/v1/systemone",
                "{base}"
            );
        }
        assert_eq!(
            endpoint("http://127.0.0.1:8000"),
            "http://127.0.0.1:8000/v1/systemone"
        );
    }

    #[test]
    fn a_request_keeps_the_order_of_questions_and_options() {
        let q = |id: &str, kind| WireQuestion {
            id: id.into(),
            kind,
            instructions: format!("say \"{id}\""),
        };
        let text = request_json(
            Api::SystemOne,
            Some("jev-latest"),
            "the state",
            &[
                q("q2", WireKind::Choice(vec!["zebra".into(), "apple".into()])),
                q("q1", WireKind::Score(vec!["low".into(), "high".into()])),
                q("q3", WireKind::Noul(None)),
                q(
                    "q4",
                    WireKind::Noul(Some(("it applies".into(), "it does not".into()))),
                ),
            ],
        );
        assert_eq!(
            text,
            r#"{"model":"jev-latest","state":"the state","questions":{"q2":{"type":"choice","instructions":"say \"q2\"","criteria":{"zebra":null,"apple":null}},"q1":{"type":"score","instructions":"say \"q1\"","criteria":["low","high"]},"q3":{"type":"noul","instructions":"say \"q3\""},"q4":{"type":"noul","instructions":"say \"q4\"","criteria":{"false":"it does not","true":"it applies"}}}}"#
        );
        assert!(serde_json::from_str::<Value>(&text).is_ok());
        assert!(!request_json(Api::SystemOne, None, "", &[]).contains("model"));
    }

    #[test]
    fn a_gemini_request_has_the_state_as_input() {
        let q = |id: &str, kind| WireQuestion {
            id: id.into(),
            kind,
            instructions: id.into(),
        };
        let text = request_json(
            Api::Gemini,
            Some("gemini-decision-2"),
            "the state",
            &[
                q("q1", WireKind::Choice(vec!["zebra".into(), "apple".into()])),
                q("q2", WireKind::Score(vec!["low".into(), "high".into()])),
                q("q3", WireKind::Noul(None)),
                q(
                    "q4",
                    WireKind::Noul(Some(("it applies".into(), "it does not".into()))),
                ),
            ],
        );
        assert_eq!(
            text,
            r#"{"model":"gemini-decision-2","input":"the state","questions":{"q1":{"type":"choice","instructions":"q1","criteria":{"zebra":"","apple":""}},"q2":{"type":"score","instructions":"q2","criteria":["low","high"]},"q3":{"type":"noul","instructions":"q3"},"q4":{"type":"noul","instructions":"q4","criteria":{"true_description":"it applies","false_description":"it does not"}}}}"#
        );
        assert!(serde_json::from_str::<Value>(&text).is_ok());
    }

    #[test]
    fn the_gemini_endpoint_is_found_from_any_base_url() {
        for base in [
            "https://generativelanguage.googleapis.com",
            "https://generativelanguage.googleapis.com/",
            "https://generativelanguage.googleapis.com/v1beta",
            "https://generativelanguage.googleapis.com/v1beta/decisions",
        ] {
            assert_eq!(
                gemini_endpoint(base),
                "https://generativelanguage.googleapis.com/v1beta/decisions",
                "{base}"
            );
        }
    }

    #[test]
    fn error_bodies_of_every_shape_give_their_message() {
        assert_eq!(
            error_message(r#"{"error":{"message":"bad criteria"}}"#),
            "bad criteria"
        );
        assert_eq!(error_message(r#"{"error":"no state"}"#), "no state");
        assert_eq!(
            error_message(r#"{"detail":"Unauthorized"}"#),
            "Unauthorized"
        );
        assert_eq!(error_message("upstream down"), "upstream down");
        assert_eq!(error_message(""), "no details");
    }

    /// The built-in config, without any System One provider the
    /// environment switched on.
    fn base() -> Config {
        let none = Path::new("/nonexistent/rcn.toml");
        let mut config = crate::config::load_from(none, none).unwrap();
        config.providers.retain(|_, p| {
            !matches!(
                p,
                ProviderConfig::Systemone { .. } | ProviderConfig::Gemini { .. }
            )
        });
        config.keyless_providers.clear();
        config.models.clear();
        config.defaults.local_model_dir = None;
        config
    }

    fn systemone(key: Option<&str>) -> ProviderConfig {
        ProviderConfig::Systemone {
            base_url: "http://127.0.0.1:8000".into(),
            api_key_env: key.map(str::to_string),
            concurrency: 4,
        }
    }

    fn gemini_provider() -> ProviderConfig {
        ProviderConfig::Gemini {
            base_url: "https://generativelanguage.googleapis.com".into(),
            api_key_env: "GEMINI_API_KEY".into(),
            concurrency: 4,
        }
    }

    #[test]
    fn a_gemini_decision_model_goes_to_the_gemini_decisions_api() {
        let mut config = base();
        config.providers.insert("gemini".into(), gemini_provider());
        let want = Backend::Http {
            provider: "gemini".into(),
            api: Api::Gemini,
            url: "https://generativelanguage.googleapis.com/v1beta/decisions".into(),
            key_env: Some("GEMINI_API_KEY".into()),
            model: "gemini-decision-2".into(),
        };
        for name in ["gemini/gemini-decision-2", "gemini-decision-2"] {
            assert_eq!(
                Backend::for_model(&config, name),
                Ok(Some(want.clone())),
                "{name}"
            );
        }
        assert_eq!(want.label(), "gemini-decision-2 (Gemini Decisions API)");
        // Gemini's chat models are chat models
        assert_eq!(
            Backend::for_model(&config, "gemini/gemini-3.1-flash-lite"),
            Ok(None)
        );
    }

    #[test]
    fn gemini_decision_without_a_gemini_provider_says_how_to_get_one() {
        let err = Backend::for_model(&base(), "gemini-decision-2").unwrap_err();
        assert!(err.contains("GEMINI_API_KEY"), "{err}");
    }

    #[test]
    fn a_system_one_provider_model_is_a_decision_model() {
        let mut config = base();
        config
            .providers
            .insert("openjev".into(), systemone(Some("OPENJEV_API_KEY")));
        config.models.insert(
            "decider".into(),
            ModelConfig {
                provider: "openjev".into(),
                model: "jev-latest".into(),
                num_ctx: None,
                temperature: None,
                top_p: None,
                top_k: None,
            },
        );
        let want = Backend::Http {
            provider: "openjev".into(),
            api: Api::SystemOne,
            url: "http://127.0.0.1:8000/v1/systemone".into(),
            key_env: Some("OPENJEV_API_KEY".into()),
            model: "jev-latest".into(),
        };
        assert_eq!(
            Backend::for_model(&config, "openjev/jev-latest"),
            Ok(Some(want.clone()))
        );
        assert_eq!(
            Backend::for_model(&config, "decider"),
            Ok(Some(want.clone()))
        );
        // A bare jev name finds the one System One provider.
        assert_eq!(Backend::for_model(&config, "jev"), Ok(Some(want)));
        assert!(
            Backend::for_model(&config, "openjev/jev-latest")
                .unwrap()
                .unwrap()
                .label()
                .contains("System One at 127.0.0.1:8000")
        );
    }

    #[test]
    fn jev_without_a_system_one_provider_says_how_to_get_one() {
        let config = base();
        let err = Backend::for_model(&config, "jev-latest").unwrap_err();
        assert!(err.contains("TYPESAFE_API_KEY"), "{err}");
        let mut config = base();
        config.providers.insert("a".into(), systemone(None));
        config.providers.insert("b".into(), systemone(None));
        let err = Backend::for_model(&config, "jev").unwrap_err();
        assert!(err.contains("name one"), "{err}");
    }

    #[test]
    fn a_provider_off_for_its_key_is_named() {
        let mut config = base();
        config
            .keyless_providers
            .insert("typesafe".into(), "`TYPESAFE_API_KEY` is not set".into());
        let err = Backend::for_model(&config, "typesafe/jev-latest").unwrap_err();
        assert!(
            err.contains("TYPESAFE_API_KEY") && err.contains("typesafe"),
            "{err}"
        );
    }

    #[test]
    fn chat_models_are_not_decision_models() {
        let config = base();
        assert_eq!(Backend::for_model(&config, "qwen3:8b"), Ok(None));
        assert_eq!(Backend::for_model(&config, "ollama/qwen3:8b"), Ok(None));
        // A GGUF path that isn't there is an error, not an Ollama tag.
        assert!(Backend::for_model(&config, "/nonexistent/kev-4b.gguf").is_err());
    }

    #[test]
    fn a_gguf_is_a_decision_model_when_its_metadata_says_so() {
        let dir = std::env::temp_dir().join(format!("rcn-systemone-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let decider = dir.join("tiny-laya.gguf");
        let chat = dir.join("tiny-chat.gguf");
        write_gguf(
            &decider,
            &[
                ("general.architecture", "modern-bert"),
                ("modern-bert.decision.type", "laya"),
            ],
        );
        write_gguf(&chat, &[("general.architecture", "qwen3")]);
        assert_eq!(decision_family(&decider).as_deref(), Some("laya"));
        assert_eq!(decision_family(&chat), None);

        let mut config = base();
        config.defaults.local_model_dir = Some(dir.display().to_string());
        config
            .providers
            .retain(|_, p| !matches!(p, ProviderConfig::Llamacpp { .. }));
        config.providers.insert(
            "local".into(),
            ProviderConfig::Llamacpp {
                threads: 2,
                gpu_layers: Some(0),
            },
        );
        let want = Backend::Local {
            path: decider.clone(),
            threads: 2,
            gpu_layers: Some(0),
            family: "laya".into(),
        };
        assert_eq!(
            Backend::for_model(&config, "local/tiny-laya"),
            Ok(Some(want.clone()))
        );
        assert_eq!(
            Backend::for_model(&config, "tiny-laya"),
            Ok(Some(want.clone()))
        );
        assert_eq!(
            Backend::for_model(&config, &decider.display().to_string()),
            Ok(Some(want))
        );
        assert_eq!(Backend::for_model(&config, "local/tiny-chat"), Ok(None));
        assert_eq!(Backend::for_model(&config, "tiny-chat"), Ok(None));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A GGUF header with string metadata only (no tensors).
    fn write_gguf(path: &Path, kv: &[(&str, &str)]) {
        let mut b: Vec<u8> = b"GGUF".to_vec();
        b.extend(3u32.to_le_bytes());
        b.extend(0u64.to_le_bytes());
        b.extend((kv.len() as u64).to_le_bytes());
        let string = |b: &mut Vec<u8>, s: &str| {
            b.extend((s.len() as u64).to_le_bytes());
            b.extend(s.as_bytes());
        };
        for (k, v) in kv {
            string(&mut b, k);
            b.extend(8u32.to_le_bytes());
            string(&mut b, v);
        }
        std::fs::write(path, b).unwrap();
    }
}
