//! Global runtime state: `~/.rocinante/state.toml`: the last model chosen, so
//! the next launch starts on it without re-prompting, the models used before
//! it (so `/model` offers them again), and whether Ollama Cloud ever rejected
//! a request for concurrency. Never stores secrets.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

const FILE_NAME: &str = "state.toml";

/// How many models [`State::recent_models`] keeps.
pub const RECENT_MODELS: usize = 10;

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct State {
    /// Model name (alias, `provider/model`, or bare tag) last selected — the
    /// default for the next launch. `None` until the user picks one.
    #[serde(default)]
    pub last_model: Option<String>,
    /// The models chosen before, newest first (at most [`RECENT_MODELS`]).
    /// `/model` offers those that are neither an alias nor an Ollama model:
    /// an NVIDIA model picked at the first launch, a `provider/model` typed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_models: Vec<String>,
    /// Ollama Cloud rejected a request for concurrency (HTTP 429) in some
    /// session: the startup notice then suggests raising `cloud_concurrency`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cloud_429_seen: bool,
}

impl State {
    /// The last model, then the ones before it, each once.
    pub fn used_models(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for m in self.last_model.iter().chain(&self.recent_models) {
            if !m.trim().is_empty() && !out.contains(m) {
                out.push(m.clone());
            }
        }
        out
    }
}

/// `~/.rocinante/state.toml`, or `None` if the home directory is unknown.
fn path() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(".rocinante").join(FILE_NAME))
}

/// Load global state. A missing or corrupt file yields the default
/// (`last_model: None`); this never errors, so a bad file can't block startup.
pub fn load() -> State {
    match path() {
        Some(p) => load_from(&p),
        None => State::default(),
    }
}

/// Load from a specific path (test seam; also used by [`load`]).
pub fn load_from(path: &Path) -> State {
    use figment::{
        Figment,
        providers::{Format, Toml},
    };
    // A missing file parses as empty (→ default); a corrupt file errors → default.
    Figment::new()
        .merge(Toml::file(path))
        .extract()
        .unwrap_or_default()
}

/// Persist the last-selected model. Best-effort: creates `~/.rocinante` if
/// needed, writes atomically (tmp + rename), logs on failure, never panics.
pub fn save_last_model(name: &str) {
    let Some(path) = path() else {
        tracing::warn!("cannot persist last model: home directory unknown");
        return;
    };
    if let Err(e) = save_to(&path, name) {
        tracing::warn!(error = %e, "failed to persist last model to state.toml");
    }
}

/// Save to a specific path (test seam; also used by [`save_last_model`]).
/// Other fields already in the file are preserved; the model goes to the
/// front of the recent ones (a state file from before they were kept starts
/// them with its last model).
pub fn save_to(path: &Path, name: &str) -> std::io::Result<()> {
    let mut state = load_from(path);
    let mut recent = state.used_models();
    recent.retain(|m| m != name);
    recent.insert(0, name.to_string());
    recent.truncate(RECENT_MODELS);
    state.last_model = Some(name.to_string());
    state.recent_models = recent;
    write_state(path, &state)
}

/// Remember that Ollama Cloud returned 429 (best-effort, once per file).
pub fn note_cloud_429() {
    let Some(path) = path() else {
        return;
    };
    let mut state = load_from(&path);
    if state.cloud_429_seen {
        return;
    }
    state.cloud_429_seen = true;
    if let Err(e) = write_state(&path, &state) {
        tracing::warn!(error = %e, "failed to persist cloud 429 flag to state.toml");
    }
}

fn write_state(path: &Path, state: &State) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut content = String::new();
    if let Some(model) = &state.last_model {
        content.push_str(&format!("last_model = {}\n", toml_string(model)));
    }
    if !state.recent_models.is_empty() {
        let list: Vec<String> = state.recent_models.iter().map(|m| toml_string(m)).collect();
        content.push_str(&format!("recent_models = [{}]\n", list.join(", ")));
    }
    if state.cloud_429_seen {
        content.push_str("cloud_429_seen = true\n");
    }
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, content)?;
    std::fs::rename(&tmp, path)
}

/// Minimal TOML basic-string encoding (quote + escape) for one value. Model
/// names never contain control characters in practice, but escape anyway so a
/// stray character can't corrupt the file.
fn toml_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_file_is_default() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("state.toml");
        assert!(load_from(&p).last_model.is_none());
    }

    #[test]
    fn corrupt_file_is_default() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("state.toml");
        std::fs::write(&p, "this = = not valid toml").unwrap();
        assert!(load_from(&p).last_model.is_none());
    }

    #[test]
    fn save_then_load_roundtrips() {
        let dir = tempfile::tempdir().unwrap();
        // Also exercises parent-directory creation.
        let p = dir.path().join("nested").join("state.toml");
        save_to(&p, "glm-5.2:cloud").unwrap();
        assert_eq!(load_from(&p).last_model.as_deref(), Some("glm-5.2:cloud"));
        assert!(!p.with_extension("toml.tmp").exists());
    }

    #[test]
    fn saving_the_model_keeps_the_429_flag() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("state.toml");
        write_state(
            &p,
            &State {
                last_model: None,
                recent_models: Vec::new(),
                cloud_429_seen: true,
            },
        )
        .unwrap();
        save_to(&p, "kimi-k3:cloud").unwrap();
        let state = load_from(&p);
        assert!(state.cloud_429_seen);
        assert_eq!(state.last_model.as_deref(), Some("kimi-k3:cloud"));
    }

    #[test]
    fn the_models_used_before_are_kept_newest_first() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("state.toml");
        // A state file from before recent models were kept.
        std::fs::write(
            &p,
            "last_model = \"nvidia/nvidia/nemotron-3.5-super-vl-120b-a12b\"\n",
        )
        .unwrap();
        save_to(&p, "qwen").unwrap();
        save_to(&p, "anthropic/claude-opus-4-8").unwrap();
        save_to(&p, "qwen").unwrap();
        let state = load_from(&p);
        assert_eq!(state.last_model.as_deref(), Some("qwen"));
        assert_eq!(
            state.used_models(),
            [
                "qwen",
                "anthropic/claude-opus-4-8",
                "nvidia/nvidia/nemotron-3.5-super-vl-120b-a12b"
            ]
        );
        for i in 0..20 {
            save_to(&p, &format!("m{i}")).unwrap();
        }
        let state = load_from(&p);
        assert_eq!(state.recent_models.len(), RECENT_MODELS);
        assert_eq!(state.recent_models[0], "m19");
    }

    #[test]
    fn save_overwrites_and_escapes() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("state.toml");
        save_to(&p, "anthropic/claude-opus-4-8").unwrap();
        save_to(&p, "provider/\"weird\"").unwrap();
        assert_eq!(
            load_from(&p).last_model.as_deref(),
            Some("provider/\"weird\"")
        );
    }
}
