//! Rocinante's embedded llama.cpp: GGUF models run in-process, no server and
//! nothing to install.
//!
//! One worker thread owns llama.cpp. It keeps one model and one context
//! loaded, runs requests in order, and streams deltas back over a channel.
//! The context's KV cache survives between requests, so an agent loop that
//! resends the whole conversation only decodes the new tail. Chat templating,
//! tool-call parsing and sampling are llama.cpp's own (see
//! `shim/rcn_llama.cpp`).

mod ffi;
pub mod whisper;

use std::ffi::{CString, c_char, c_void};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, mpsc};

use async_trait::async_trait;
use rocinante_providers::tokens::{self, TokenCalibrator};
use rocinante_providers::{
    Capabilities, ChatDelta, ChatRequest, ChatStream, Message, Provider, ProviderError, Role,
    StopReason, ToolCall, ToolSchema, Usage,
};
use serde::Deserialize;
use serde_json::{Value, json};

// Link llama.cpp (llama, ggml, common) into the final binary.
use llama_cpp_sys_2 as _;

/// Context window when neither the request nor the model config sets one.
pub const DEFAULT_NUM_CTX: u32 = 16_384;

/// How the embedded runtime runs a model.
#[derive(Debug, Clone, Default)]
pub struct LlamaSettings {
    /// CPU threads; 0 = llama.cpp's choice (the physical cores).
    pub threads: u32,
    /// Layers to offload to the GPU (Metal on Apple Silicon); `None` = all
    /// of them where offload exists, none elsewhere.
    pub gpu_layers: Option<i32>,
}

/// A model the worker currently holds, for status displays.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedInfo {
    pub path: PathBuf,
    /// llama.cpp's one-line description ("qwen2 7B Q4_K - Medium").
    pub desc: String,
    pub n_ctx: u32,
}

static LOADED: Mutex<Option<LoadedInfo>> = Mutex::new(None);

/// Token counts of the most recent turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TurnStats {
    /// The whole templated prompt.
    pub prompt: u64,
    /// How much of it came from the KV cache (not re-processed).
    pub cached: u64,
    pub generated: u64,
}

static LAST_TURN: Mutex<Option<TurnStats>> = Mutex::new(None);

/// Token counts of the last finished turn, if any.
pub fn last_turn() -> Option<TurnStats> {
    *LAST_TURN.lock().unwrap()
}

/// What the worker has loaded right now, if anything.
pub fn loaded() -> Option<LoadedInfo> {
    LOADED.lock().unwrap().clone()
}

/// "CPU" or "CPU + GPU offload": what this build can run models on.
pub fn backend_summary() -> &'static str {
    // ggml's CPU backend is compiled for AVX2: never initialise it on a CPU
    // that would fault on its first instruction.
    if missing_cpu_features().is_some() {
        return "unsupported CPU";
    }
    ensure_init();
    // SAFETY: plain query after backend init.
    if unsafe { ffi::rcn_gpu_offload_supported() } {
        "CPU + GPU offload"
    } else {
        "CPU"
    }
}

/// A llama.cpp provider. `req.model` is the absolute path of a GGUF file;
/// Rocinante's config layer resolves aliases and bare names to paths before a
/// request gets here.
pub struct LlamaProvider {
    id: String,
    settings: LlamaSettings,
    calibrator: Arc<TokenCalibrator>,
}

impl LlamaProvider {
    pub fn new(id: impl Into<String>, settings: LlamaSettings) -> Self {
        Self {
            id: id.into(),
            settings,
            calibrator: Arc::new(TokenCalibrator::default()),
        }
    }
}

#[async_trait]
impl Provider for LlamaProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn caps(&self) -> Capabilities {
        Capabilities {
            native_tools: true,
            structured_output: false,
            is_local: true,
        }
    }

    async fn chat(&self, req: ChatRequest) -> Result<ChatStream, ProviderError> {
        if let Some(missing) = missing_cpu_features() {
            return Err(ProviderError::Api {
                status: 501,
                message: format!(
                    "this CPU lacks {missing}, which Rocinante's embedded llama.cpp needs \
                     (x86-64 from 2013 on) — use a model served by Ollama instead"
                ),
            });
        }
        let path = PathBuf::from(&req.model);
        if !path.is_file() {
            return Err(ProviderError::Api {
                status: 404,
                message: format!("local model file not found: {}", path.display()),
            });
        }
        if is_decision_model(&path) {
            return Err(ProviderError::Api {
                status: 400,
                message: format!(
                    "{} is a decision model: it answers decisions (choice, score and yes/no \
                     questions), not chat. Set it as `[decisions] model` and pick a chat model here",
                    path.display()
                ),
            });
        }
        let estimate = tokens::estimate_messages(&req.messages, &req.tools);
        let cstring = |s: String| {
            CString::new(s).map_err(|_| ProviderError::Wire("message contains a NUL byte".into()))
        };
        let messages_json = cstring(openai_messages(&req.messages).to_string())?;
        let tools_json = cstring(openai_tools(&req.tools).to_string())?;
        let p = &req.params;
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let job = Job {
            path,
            n_ctx: p.num_ctx.unwrap_or(DEFAULT_NUM_CTX),
            threads: self.settings.threads,
            gpu_layers: self.settings.gpu_layers,
            messages_json,
            tools_json,
            // Local thinking stays explicit (`/think on`), as with Ollama.
            think: p.think == Some(true),
            temperature: p.temperature.unwrap_or(0.6),
            top_p: p.top_p.unwrap_or(0.95),
            top_k: p.top_k.map(|k| k as i32).unwrap_or(40),
            max_tokens: p.max_tokens.map(|m| m as i32).unwrap_or(0),
            tx,
            estimate,
            calibrator: Arc::clone(&self.calibrator),
        };
        worker()
            .send(Msg::Turn(job))
            .map_err(|_| ProviderError::Wire("the llama.cpp worker has stopped".into()))?;
        Ok(Box::pin(futures::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        })))
    }

    fn count_tokens(&self, messages: &[Message], tools: &[ToolSchema]) -> usize {
        self.calibrator
            .correct(tokens::estimate_messages(messages, tools))
    }

    /// Multimodal projectors aren't loaded: text only.
    async fn sees_images(&self, _model: &str) -> bool {
        false
    }
}

/// The conversation as an OpenAI chat-completions `messages` array — the
/// shape llama.cpp's template layer parses.
fn openai_messages(messages: &[Message]) -> Value {
    // Tool results carry the tool's name for templates that print it.
    let mut call_names: std::collections::HashMap<&str, &str> = Default::default();
    let mut out = Vec::with_capacity(messages.len());
    for m in messages {
        match m.role {
            Role::System => out.push(json!({"role": "system", "content": m.content})),
            Role::User => out.push(json!({"role": "user", "content": m.content})),
            Role::Assistant => {
                if m.tool_calls.is_empty() {
                    out.push(json!({"role": "assistant", "content": m.content}));
                } else {
                    let calls: Vec<Value> = m
                        .tool_calls
                        .iter()
                        .map(|c| {
                            call_names.insert(c.id.as_str(), c.name.as_str());
                            json!({
                                "id": c.id,
                                "type": "function",
                                "function": {"name": c.name, "arguments": c.arguments.to_string()},
                            })
                        })
                        .collect();
                    out.push(
                        json!({"role": "assistant", "content": m.content, "tool_calls": calls}),
                    );
                }
            }
            Role::Tool => {
                let id = m.tool_call_id.as_deref().unwrap_or_default();
                let mut msg = json!({"role": "tool", "tool_call_id": id, "content": m.content});
                if let Some(name) = call_names.get(id) {
                    msg["name"] = json!(name);
                }
                out.push(msg);
            }
        }
    }
    Value::Array(out)
}

fn openai_tools(tools: &[ToolSchema]) -> Value {
    Value::Array(
        tools
            .iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "function": {
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.parameters,
                    },
                })
            })
            .collect(),
    )
}

// ------------------------------------------------------------------ worker

type DeltaTx = tokio::sync::mpsc::UnboundedSender<Result<ChatDelta, ProviderError>>;

struct Job {
    path: PathBuf,
    n_ctx: u32,
    threads: u32,
    gpu_layers: Option<i32>,
    messages_json: CString,
    tools_json: CString,
    think: bool,
    temperature: f32,
    top_p: f32,
    top_k: i32,
    max_tokens: i32,
    tx: DeltaTx,
    estimate: usize,
    calibrator: Arc<TokenCalibrator>,
}

fn ensure_init() {
    static INIT: OnceLock<()> = OnceLock::new();
    INIT.get_or_init(|| {
        // SAFETY: called once, before any other shim call.
        unsafe { ffi::rcn_init(Some(log_cb)) };
    });
}

/// What the worker thread is asked to do.
enum Msg {
    Turn(Job),
    /// Answer a System One request with a native decision model.
    Decide(DecideJob),
    /// Free the loaded models, then acknowledge.
    Release(mpsc::Sender<()>),
}

static WORKER: OnceLock<mpsc::Sender<Msg>> = OnceLock::new();

fn worker() -> &'static mpsc::Sender<Msg> {
    WORKER.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<Msg>();
        std::thread::Builder::new()
            .name("llama".into())
            .spawn(move || run_worker(rx))
            .expect("spawn the llama.cpp worker thread");
        tx
    })
}

pub(crate) extern "C" fn log_cb(level: i32, text: *const c_char) {
    if text.is_null() {
        return;
    }
    // SAFETY: llama.cpp hands a NUL-terminated string valid for this call.
    let text = unsafe { std::ffi::CStr::from_ptr(text) }.to_string_lossy();
    let text = text.trim_end();
    if text.is_empty() {
        return;
    }
    // ggml_log_level: 2 = info, 3 = warn, 4 = error.
    match level {
        4 => tracing::warn!(target: "llama", "{text}"),
        _ => tracing::debug!(target: "llama", "{text}"),
    }
}

/// The model and context the worker holds. Raw pointers: only the worker
/// thread ever touches them.
struct Held {
    path: PathBuf,
    gpu_layers: i32,
    model: *mut ffi::RcnModel,
    n_ctx_train: u32,
    session: *mut ffi::RcnSession,
    /// The n_ctx / threads the session was built with.
    session_key: (u32, i32),
}

impl Drop for Held {
    fn drop(&mut self) {
        // SAFETY: both pointers came from the shim and are freed once, the
        // session (which borrows the model) first.
        unsafe {
            if !self.session.is_null() {
                ffi::rcn_session_free(self.session);
            }
            ffi::rcn_model_free(self.model);
        }
        *LOADED.lock().unwrap() = None;
    }
}

/// Free the loaded model before the process exits, waiting up to
/// `timeout` for a turn in progress to stop. On macOS, llama.cpp's Metal
/// backend aborts at exit ("GGML_ASSERT([rsets->data count] == 0)") if a
/// model is still on the GPU, and the worker thread never ends on its own.
/// Returns false when the model could not be freed in time.
pub fn release(timeout: std::time::Duration) -> bool {
    let Some(worker) = WORKER.get() else {
        return true; // no local model was ever used
    };
    let (ack_tx, ack_rx) = mpsc::channel();
    if worker.send(Msg::Release(ack_tx)).is_err() {
        return true; // the worker is gone, and its model with it
    }
    ack_rx.recv_timeout(timeout).is_ok()
}

fn run_worker(rx: mpsc::Receiver<Msg>) {
    ensure_init();
    let mut held: Option<Held> = None;
    let mut decider: Option<HeldDecider> = None;
    while let Ok(msg) = rx.recv() {
        let job = match msg {
            Msg::Turn(job) => job,
            Msg::Decide(job) => {
                run_decide(&mut decider, job);
                continue;
            }
            Msg::Release(ack) => {
                held = None;
                decider = None;
                let _ = ack.send(());
                continue;
            }
        };
        if job.tx.is_closed() {
            continue; // cancelled while queued
        }
        if let Err(message) = prepare(&mut held, &job) {
            let _ = job.tx.send(Err(ProviderError::Api {
                status: 500,
                message,
            }));
            continue;
        }
        let h = held.as_mut().expect("prepared");
        run_turn(h, &job);
    }
}

// --------------------------------------------------------------- decisions

/// Whether the GGUF at `path` is a native decision model (its metadata has
/// `<arch>.decision.type`), which cannot chat. Read once per file.
pub fn is_decision_model(path: &Path) -> bool {
    static SEEN: Mutex<Option<std::collections::HashMap<PathBuf, bool>>> = Mutex::new(None);
    if let Some(&known) = SEEN.lock().unwrap().get_or_insert_default().get(path) {
        return known;
    }
    let Ok(c) = CString::new(path.to_string_lossy().as_bytes()) else {
        return false;
    };
    // SAFETY: valid C string; reads the file's metadata only.
    let ty = unsafe { ffi::rcn_decision_type_of(c.as_ptr()) };
    let decision = (1..=6).contains(&ty);
    SEEN.lock()
        .unwrap()
        .get_or_insert_default()
        .insert(path.to_path_buf(), decision);
    decision
}

/// Why a native decision failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecideError {
    /// The request does not fit the model (bad questions, too many options,
    /// a state longer than its context): asking again the same way fails too.
    BadRequest(String),
    /// The model could not be loaded or run.
    Failed(String),
}

impl std::fmt::Display for DecideError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DecideError::BadRequest(m) | DecideError::Failed(m) => f.write_str(m),
        }
    }
}

/// A System One response from a native decision model.
#[derive(Debug, Clone)]
pub struct Decision {
    /// The model's decision family (`laya`, `kev`, `openjev`, …).
    pub family: String,
    /// `{"answers": {...}, "usage": {...}}`, as `POST /v1/systemone` returns.
    pub response: Value,
}

struct DecideJob {
    path: PathBuf,
    threads: u32,
    gpu_layers: Option<i32>,
    request: CString,
    reply: tokio::sync::oneshot::Sender<Result<Decision, DecideError>>,
}

/// The decision model the worker holds, beside any chat model: decision
/// models are small, and a decision in the middle of a turn should not
/// unload the model the turn runs on.
struct HeldDecider {
    key: (PathBuf, i32, i32),
    ptr: *mut ffi::RcnDecider,
    family: String,
}

impl Drop for HeldDecider {
    fn drop(&mut self) {
        // SAFETY: came from rcn_decider_load, freed once.
        unsafe { ffi::rcn_decider_free(self.ptr) };
    }
}

/// Answer a System One request (JSON text: `{"state": ..., "questions":
/// {...}}`) with the native decision model at `path` (a GGUF whose metadata
/// has `<arch>.decision.type`), in-process: no server. Text, not a `Value`:
/// the model reads questions and options in the order the text has them,
/// and the order changes its answers. The model stays loaded for the next
/// call.
pub async fn decide(
    path: &Path,
    settings: &LlamaSettings,
    request: &str,
) -> Result<Decision, DecideError> {
    if let Some(missing) = missing_cpu_features() {
        return Err(DecideError::Failed(format!(
            "this CPU lacks {missing}, which Rocinante's embedded llama.cpp needs"
        )));
    }
    if !path.is_file() {
        return Err(DecideError::Failed(format!(
            "decision model file not found: {}",
            path.display()
        )));
    }
    let request = CString::new(request)
        .map_err(|_| DecideError::BadRequest("the request contains a NUL byte".into()))?;
    let (reply, rx) = tokio::sync::oneshot::channel();
    worker()
        .send(Msg::Decide(DecideJob {
            path: path.to_path_buf(),
            threads: settings.threads,
            gpu_layers: settings.gpu_layers,
            request,
            reply,
        }))
        .map_err(|_| DecideError::Failed("the llama.cpp worker has stopped".into()))?;
    rx.await
        .map_err(|_| DecideError::Failed("the llama.cpp worker dropped the decision".into()))?
}

fn run_decide(held: &mut Option<HeldDecider>, job: DecideJob) {
    if job.reply.is_closed() {
        return; // cancelled while queued
    }
    let result = decide_on_worker(held, &job);
    let _ = job.reply.send(result);
}

fn decide_on_worker(
    held: &mut Option<HeldDecider>,
    job: &DecideJob,
) -> Result<Decision, DecideError> {
    // SAFETY: plain query after backend init.
    let offload = unsafe { ffi::rcn_gpu_offload_supported() };
    let gpu_layers = job.gpu_layers.unwrap_or(if offload { 999 } else { 0 });
    let threads = if job.threads == 0 {
        // SAFETY: plain query.
        unsafe { ffi::rcn_default_threads() }.max(1)
    } else {
        job.threads as i32
    };
    let key = (job.path.clone(), gpu_layers, threads);
    if held.as_ref().is_some_and(|h| h.key != key) {
        *held = None;
    }
    if held.is_none() {
        let path = CString::new(job.path.to_string_lossy().as_bytes())
            .map_err(|_| DecideError::Failed("model path contains a NUL byte".into()))?;
        let mut err: *mut c_char = std::ptr::null_mut();
        // SAFETY: valid C string; err receives a shim string on failure.
        let ptr = unsafe { ffi::rcn_decider_load(path.as_ptr(), gpu_layers, threads, &mut err) };
        if ptr.is_null() {
            // SAFETY: err is null or a shim string.
            return Err(DecideError::Failed(
                unsafe { ffi::take_string(err) }
                    .unwrap_or_else(|| format!("could not load {}", job.path.display())),
            ));
        }
        // SAFETY: ptr is live.
        let family = unsafe { ffi::take_string(ffi::rcn_decider_family(ptr)) }.unwrap_or_default();
        *held = Some(HeldDecider { key, ptr, family });
    }
    let h = held.as_ref().expect("loaded above");
    // SAFETY: the decider is live and owned by this thread; the request
    // outlives the call.
    let raw = unsafe { ffi::take_string(ffi::rcn_decider_run(h.ptr, job.request.as_ptr())) }
        .ok_or_else(|| DecideError::Failed("llama.cpp returned nothing".into()))?;
    let response: Value = serde_json::from_str(&raw)
        .map_err(|e| DecideError::Failed(format!("llama.cpp decision result: {e}")))?;
    if let Some(message) = response.get("error").and_then(Value::as_str) {
        let bad = response.get("bad_request").and_then(Value::as_bool) == Some(true);
        return Err(if bad {
            DecideError::BadRequest(message.to_string())
        } else {
            DecideError::Failed(message.to_string())
        });
    }
    Ok(Decision {
        family: h.family.clone(),
        response,
    })
}

/// Load the job's model (dropping any other) and a context of the right size.
fn prepare(held: &mut Option<Held>, job: &Job) -> Result<(), String> {
    // SAFETY: plain query after backend init.
    let offload = unsafe { ffi::rcn_gpu_offload_supported() };
    let gpu_layers = job.gpu_layers.unwrap_or(if offload { 999 } else { 0 });
    if held
        .as_ref()
        .is_some_and(|h| h.path != job.path || h.gpu_layers != gpu_layers)
    {
        *held = None; // free the old model before loading the next
    }
    if held.is_none() {
        // Tell the UI the wait is a model load.
        let _ = job.tx.send(Ok(ChatDelta::Progress { done: 0, total: 0 }));
        let path = CString::new(job.path.to_string_lossy().as_bytes())
            .map_err(|_| "model path contains a NUL byte".to_string())?;
        let mut err: *mut c_char = std::ptr::null_mut();
        // SAFETY: valid C string; err receives a shim string on failure.
        let model = unsafe { ffi::rcn_model_load(path.as_ptr(), gpu_layers, &mut err) };
        if model.is_null() {
            // SAFETY: err is null or a shim string.
            return Err(unsafe { ffi::take_string(err) }
                .unwrap_or_else(|| format!("could not load {}", job.path.display())));
        }
        // SAFETY: model is live.
        let n_ctx_train = unsafe { ffi::rcn_model_n_ctx_train(model) }.max(0) as u32;
        *held = Some(Held {
            path: job.path.clone(),
            gpu_layers,
            model,
            n_ctx_train,
            session: std::ptr::null_mut(),
            session_key: (0, 0),
        });
    }
    let h = held.as_mut().expect("loaded above");
    let mut n_ctx = job.n_ctx.max(2048);
    if h.n_ctx_train > 0 {
        n_ctx = n_ctx.min(h.n_ctx_train);
    }
    let threads = if job.threads == 0 {
        // SAFETY: plain query.
        unsafe { ffi::rcn_default_threads() }.max(1)
    } else {
        job.threads as i32
    };
    if h.session.is_null() || h.session_key != (n_ctx, threads) {
        if !h.session.is_null() {
            // SAFETY: freed once, replaced below.
            unsafe { ffi::rcn_session_free(h.session) };
            h.session = std::ptr::null_mut();
        }
        let mut err: *mut c_char = std::ptr::null_mut();
        // SAFETY: model is live; err receives a shim string on failure.
        let session = unsafe { ffi::rcn_session_new(h.model, n_ctx, threads, &mut err) };
        if session.is_null() {
            // Without a context the model is unusable: free its weights too,
            // or they stay in memory with nothing shown as loaded.
            *held = None;
            // SAFETY: err is null or a shim string.
            return Err(unsafe { ffi::take_string(err) }
                .unwrap_or_else(|| "could not create a llama.cpp context".into()));
        }
        h.session = session;
        h.session_key = (n_ctx, threads);
        // SAFETY: model is live.
        let desc = unsafe { ffi::take_string(ffi::rcn_model_desc(h.model)) }.unwrap_or_default();
        *LOADED.lock().unwrap() = Some(LoadedInfo {
            path: h.path.clone(),
            desc,
            // SAFETY: session is live.
            n_ctx: unsafe { ffi::rcn_session_n_ctx(session) },
        });
    }
    Ok(())
}

/// Per-turn state the emit callback sees: the channel, plus bytes of a
/// UTF-8 character split across two tokens, held until it completes.
struct EmitState<'a> {
    tx: &'a DeltaTx,
    pending: [Vec<u8>; 2],
}

extern "C" fn emit_cb(user: *mut c_void, kind: i32, text: *const c_char, len: usize) -> bool {
    // SAFETY: `user` is the &mut EmitState run_turn passed for this call.
    let state = unsafe { &mut *(user as *mut EmitState) };
    if state.tx.is_closed() {
        return false; // the consumer dropped the stream: cancel
    }
    if kind == 2 {
        // SAFETY: the shim passes `len` readable bytes.
        let bytes = unsafe { std::slice::from_raw_parts(text as *const u8, len) };
        let progress = std::str::from_utf8(bytes).ok().and_then(|t| {
            let (done, total) = t.split_once('/')?;
            Some((done.parse().ok()?, total.parse().ok()?))
        });
        if let Some((done, total)) = progress {
            return state
                .tx
                .send(Ok(ChatDelta::Progress { done, total }))
                .is_ok();
        }
        return true;
    }
    let slot = match kind {
        0 | 1 => kind as usize,
        _ => return true,
    };
    // SAFETY: the shim passes `len` readable bytes.
    let bytes = unsafe { std::slice::from_raw_parts(text as *const u8, len) };
    let buf = &mut state.pending[slot];
    buf.extend_from_slice(bytes);
    let valid = match std::str::from_utf8(buf) {
        Ok(s) => s.len(),
        Err(e) if e.error_len().is_none() => e.valid_up_to(), // incomplete tail
        Err(_) => buf.len(),                                  // garbage: pass it on
    };
    if valid == 0 {
        return true;
    }
    let chunk: Vec<u8> = buf.drain(..valid).collect();
    let text = String::from_utf8_lossy(&chunk).into_owned();
    let delta = if slot == 0 {
        ChatDelta::Text(text)
    } else {
        ChatDelta::Thinking(text)
    };
    state.tx.send(Ok(delta)).is_ok()
}

#[derive(Deserialize)]
struct TurnResult {
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    tool_calls: Vec<RawCall>,
    #[serde(default)]
    stop: String,
    #[serde(default)]
    prompt_tokens: u64,
    #[serde(default)]
    cached_tokens: u64,
    #[serde(default)]
    completion_tokens: u64,
}

#[derive(Deserialize)]
struct RawCall {
    name: String,
    arguments: String,
    #[serde(default)]
    id: String,
}

fn run_turn(h: &mut Held, job: &Job) {
    let params = ffi::RcnTurnParams {
        messages_json: job.messages_json.as_ptr(),
        tools_json: job.tools_json.as_ptr(),
        enable_thinking: job.think,
        temperature: job.temperature,
        top_p: job.top_p,
        top_k: job.top_k,
        min_p: 0.05,
        max_tokens: job.max_tokens,
        seed: rand_seed(),
    };
    let mut state = EmitState {
        tx: &job.tx,
        pending: [Vec::new(), Vec::new()],
    };
    // SAFETY: session is live and owned by this thread; params' strings
    // outlive the call; state outlives the call.
    let raw = unsafe {
        ffi::take_string(ffi::rcn_session_chat(
            h.session,
            &params,
            emit_cb,
            &mut state as *mut EmitState as *mut c_void,
        ))
    };
    // Flush a dangling partial character, if any.
    for (slot, buf) in state.pending.iter_mut().enumerate() {
        if !buf.is_empty() {
            let text = String::from_utf8_lossy(buf).into_owned();
            let _ = job.tx.send(Ok(if slot == 0 {
                ChatDelta::Text(text)
            } else {
                ChatDelta::Thinking(text)
            }));
        }
    }
    let result: TurnResult = match raw.as_deref().map(serde_json::from_str) {
        Some(Ok(r)) => r,
        Some(Err(e)) => {
            let _ = job
                .tx
                .send(Err(ProviderError::Wire(format!("llama.cpp result: {e}"))));
            return;
        }
        None => {
            let _ = job.tx.send(Err(ProviderError::Wire(
                "llama.cpp returned nothing".into(),
            )));
            return;
        }
    };
    if let Some(message) = result.error {
        // A decode that failed on the GPU (out of memory, most often)
        // leaves llama.cpp's backend in an error state that only a new
        // context recovers from: free this one, and the next turn builds
        // it again. Its memory is released meanwhile.
        if message.starts_with("llama.cpp failed") || message.starts_with("llama.cpp:") {
            // SAFETY: freed once; the session is replaced on the next turn.
            unsafe { ffi::rcn_session_free(h.session) };
            h.session = std::ptr::null_mut();
            h.session_key = (0, 0);
            tracing::warn!(target: "llama", "{message} — the context is rebuilt on the next turn");
        }
        let _ = job.tx.send(Err(ProviderError::Api {
            status: 500,
            message,
        }));
        return;
    }
    tracing::debug!(
        target: "llama",
        prompt = result.prompt_tokens,
        cached = result.cached_tokens,
        generated = result.completion_tokens,
        "turn done"
    );
    *LAST_TURN.lock().unwrap() = Some(TurnStats {
        prompt: result.prompt_tokens,
        cached: result.cached_tokens,
        generated: result.completion_tokens,
    });
    job.calibrator.observe(job.estimate, result.prompt_tokens);
    let has_calls = !result.tool_calls.is_empty();
    for (i, call) in result.tool_calls.into_iter().enumerate() {
        let arguments = serde_json::from_str(&call.arguments)
            .unwrap_or_else(|_| Value::String(call.arguments.clone()));
        let id = if call.id.is_empty() {
            format!("call_{i}")
        } else {
            call.id
        };
        let _ = job.tx.send(Ok(ChatDelta::ToolCall(ToolCall {
            id,
            name: call.name,
            arguments,
        })));
    }
    let _ = job.tx.send(Ok(ChatDelta::Usage(Usage {
        prompt_tokens: result.prompt_tokens,
        completion_tokens: result.completion_tokens,
    })));
    let reason = match result.stop.as_str() {
        "cancelled" => StopReason::Cancelled,
        "length" => StopReason::MaxTokens,
        _ if has_calls => StopReason::ToolUse,
        _ => StopReason::EndTurn,
    };
    let _ = job.tx.send(Ok(ChatDelta::Done(reason)));
}

fn rand_seed() -> u32 {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() ^ (d.as_secs() as u32))
        .unwrap_or(42);
    nanos.wrapping_mul(2_654_435_761)
}

/// The x86 features ggml's CPU kernels were compiled for (see
/// `.cargo/config.toml`) that this CPU lacks; `None` when it has them all.
/// Loading a model without them would crash on an illegal instruction.
pub fn missing_cpu_features() -> Option<String> {
    #[cfg(target_arch = "x86_64")]
    {
        let missing: Vec<&str> = [
            ("avx", std::arch::is_x86_feature_detected!("avx")),
            ("avx2", std::arch::is_x86_feature_detected!("avx2")),
            ("fma", std::arch::is_x86_feature_detected!("fma")),
            ("f16c", std::arch::is_x86_feature_detected!("f16c")),
            ("bmi2", std::arch::is_x86_feature_detected!("bmi2")),
        ]
        .into_iter()
        .filter(|(_, ok)| !ok)
        .map(|(name, _)| name)
        .collect();
        if !missing.is_empty() {
            return Some(missing.join(", ").to_uppercase());
        }
    }
    None
}

/// Whether `path` looks like a model file this runtime can load.
pub fn is_gguf(path: &Path) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("gguf"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_become_openai_shape_with_tool_names() {
        let mut assistant = Message::assistant("");
        assistant.tool_calls.push(ToolCall {
            id: "c1".into(),
            name: "read".into(),
            arguments: json!({"path": "a.rs"}),
        });
        let msgs = vec![
            Message::system("sys"),
            Message::user("hi"),
            assistant,
            Message::tool_result("c1", "fn main() {}"),
        ];
        let v = openai_messages(&msgs);
        assert_eq!(v[0]["role"], "system");
        assert_eq!(v[2]["tool_calls"][0]["function"]["name"], "read");
        assert_eq!(
            v[2]["tool_calls"][0]["function"]["arguments"], r#"{"path":"a.rs"}"#,
            "arguments travel as a JSON string, OpenAI style"
        );
        assert_eq!(v[3]["role"], "tool");
        assert_eq!(v[3]["tool_call_id"], "c1");
        assert_eq!(v[3]["name"], "read");
    }

    #[test]
    fn tools_become_function_entries() {
        let v = openai_tools(&[ToolSchema {
            name: "grep".into(),
            description: "search".into(),
            parameters: json!({"type": "object"}),
        }]);
        assert_eq!(v[0]["type"], "function");
        assert_eq!(v[0]["function"]["name"], "grep");
    }

    #[test]
    fn missing_model_file_is_a_clean_error() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let p = LlamaProvider::new("local", LlamaSettings::default());
        let req = ChatRequest {
            model: "/definitely/not/here.gguf".into(),
            messages: vec![Message::user("hi")],
            tools: vec![],
            params: Default::default(),
            format: None,
        };
        let err = rt.block_on(p.chat(req)).err().expect("error");
        assert!(err.to_string().contains("not found"), "{err}");
    }

    #[test]
    fn gguf_extension_check() {
        assert!(is_gguf(Path::new("/m/Qwen2.5-7B.Q4_K_M.GGUF")));
        assert!(!is_gguf(Path::new("/m/readme.md")));
    }
}
