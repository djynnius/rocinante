//! Memory profiles: how much of this machine's memory a local model may
//! take (`[defaults] ram_profile`). Rocinante does not hand memory out — a
//! model takes what its weights and context need — so a profile is a limit
//! checked before a local model loads. Too big a model opens the profile
//! slider instead of loading and failing (or crowding out everything else).
//!
//! The first launch picks the profile from the machine: the largest one
//! that fits in three-quarters of its memory (or in a dedicated NVIDIA
//! GPU's memory, when that is larger), and saves it.
//!
//! What a model needs is an estimate: its weights (the file size, or the
//! size Ollama reports) plus the context's key/value cache, worked out from
//! the model's GGUF metadata for the context size it runs with, plus a
//! little for llama.cpp's working buffers.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

use rocinante_providers::ollama::{OllamaProvider, is_cloud_tag};

use crate::config::{Config, ProviderConfig};

pub const GIB: u64 = 1024 * 1024 * 1024;
const MIB: u64 = 1024 * 1024;

/// How much memory a local model may take.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RamProfile {
    Low,
    Medium,
    High,
    Xhigh,
    Ultra,
}

impl RamProfile {
    pub const ALL: [RamProfile; 5] = [
        RamProfile::Low,
        RamProfile::Medium,
        RamProfile::High,
        RamProfile::Xhigh,
        RamProfile::Ultra,
    ];

    /// What people read: `Low`, `Medium`, `High`, `xHigh`, `Ultra`.
    pub fn name(self) -> &'static str {
        match self {
            RamProfile::Low => "Low",
            RamProfile::Medium => "Medium",
            RamProfile::High => "High",
            RamProfile::Xhigh => "xHigh",
            RamProfile::Ultra => "Ultra",
        }
    }

    /// What the config file and `/ram <profile>` take.
    pub fn key(self) -> &'static str {
        match self {
            RamProfile::Low => "low",
            RamProfile::Medium => "medium",
            RamProfile::High => "high",
            RamProfile::Xhigh => "xhigh",
            RamProfile::Ultra => "ultra",
        }
    }

    pub fn parse(s: &str) -> Option<RamProfile> {
        let s = s.trim().to_ascii_lowercase();
        let s = s.trim_end_matches(" profile");
        RamProfile::ALL
            .into_iter()
            .find(|p| p.key() == s || (s == "x-high" && *p == RamProfile::Xhigh))
    }

    /// The profile's nominal size in GiB (Ultra: at least this).
    pub fn gib(self) -> u64 {
        match self {
            RamProfile::Low => 2,
            RamProfile::Medium => 6,
            RamProfile::High => 12,
            RamProfile::Xhigh => 20,
            RamProfile::Ultra => 32,
        }
    }

    /// The most a local model may take, in bytes. Ultra is 32 GB or the
    /// machine's usable memory, whichever is more.
    pub fn limit(self, machine: &Machine) -> u64 {
        match self {
            RamProfile::Ultra => (self.gib() * GIB).max(machine.usable()),
            p => p.gib() * GIB,
        }
    }

    /// What fits, in a few words.
    pub fn blurb(self) -> &'static str {
        match self {
            RamProfile::Low => "cloud models, and only the smallest local ones",
            RamProfile::Medium => "small local models (Phi-3, TinyLlama, ~3B)",
            RamProfile::High => "7–8B local models",
            RamProfile::Xhigh => "13–20B local models, or long contexts",
            RamProfile::Ultra => "27–32B local models and up",
        }
    }

    /// `High (up to 12 GB)`.
    pub fn describe(self, machine: &Machine) -> String {
        format!("{} (up to {})", self.name(), gb(self.limit(machine)))
    }

    /// The smallest profile whose limit is at least `need`.
    pub fn smallest_for(need: u64, machine: &Machine) -> Option<RamProfile> {
        RamProfile::ALL
            .into_iter()
            .find(|p| p.limit(machine) >= need)
    }
}

/// `12 GB`, `5.4 GB`, `600 MB` (binary units, as the profiles count).
pub fn gb(bytes: u64) -> String {
    if bytes >= GIB && bytes.is_multiple_of(GIB) {
        format!("{} GB", bytes / GIB)
    } else if bytes >= GIB {
        format!("{:.1} GB", bytes as f64 / GIB as f64)
    } else {
        format!("{} MB", (bytes / MIB).max(1))
    }
}

// ------------------------------------------------------------ the machine

/// This machine's memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Machine {
    /// Installed memory, rounded up to an even number of GB (what the box
    /// says; the system reports a little less). 0 when it could not be read.
    pub ram: u64,
    /// Total memory of the NVIDIA GPUs, when there are any.
    pub gpu: Option<u64>,
}

impl Machine {
    /// What a model can use without starving the rest of the machine:
    /// three-quarters of the memory, or the dedicated GPU's memory when
    /// that is larger (a model there does not take the computer's RAM).
    pub fn usable(&self) -> u64 {
        (self.ram / 4 * 3).max(self.gpu.unwrap_or(0))
    }

    /// The most any model can take here, whatever the profile, when the
    /// system sets a limit: on a Mac the GPU may use only about two-thirds
    /// of the memory (three-quarters above 36 GB), and llama.cpp runs out
    /// of GPU memory past that.
    pub fn ceiling(&self) -> Option<u64> {
        if !cfg!(target_os = "macos") || self.ram == 0 {
            return None;
        }
        Some(gpu_working_set(self.ram))
    }

    /// The profile a new install starts on: the largest that fits.
    pub fn pick(&self) -> RamProfile {
        let usable = self.usable();
        if self.ram == 0 && self.gpu.is_none() {
            return RamProfile::Medium;
        }
        RamProfile::ALL
            .into_iter()
            .rev()
            .find(|p| p.gib() * GIB <= usable)
            .unwrap_or(RamProfile::Low)
    }

    /// `16 GB of memory` / `16 GB of memory and a 24 GB NVIDIA GPU`.
    pub fn describe(&self) -> String {
        let ram = if self.ram == 0 {
            "memory Rocinante could not measure".to_string()
        } else {
            format!("{} of memory", gb(self.ram))
        };
        match self.gpu {
            Some(g) => format!("{ram} and {} of NVIDIA GPU memory", gb(g)),
            None => ram,
        }
    }
}

/// macOS's default GPU working set for a Mac with `ram` of memory.
fn gpu_working_set(ram: u64) -> u64 {
    if ram <= 36 * GIB {
        ram / 3 * 2
    } else {
        ram / 4 * 3
    }
}

/// This machine, measured once.
pub fn machine() -> Machine {
    static MACHINE: OnceLock<Machine> = OnceLock::new();
    *MACHINE.get_or_init(|| Machine {
        ram: round_up_even_gib(total_ram().unwrap_or(0)),
        gpu: nvidia_gpu_memory(),
    })
}

/// 15.6 GB reported → 16 GB installed. Systems keep a little for
/// themselves (and integrated graphics), and memory comes in even sizes.
fn round_up_even_gib(bytes: u64) -> u64 {
    if bytes == 0 {
        return 0;
    }
    let gib = bytes.div_ceil(GIB);
    gib.next_multiple_of(2) * GIB
}

#[cfg(target_os = "macos")]
fn total_ram() -> Option<u64> {
    let mut size: u64 = 0;
    let mut len = std::mem::size_of::<u64>();
    // SAFETY: a NUL-terminated name, and a buffer of the size the call is told.
    let rc = unsafe {
        libc::sysctlbyname(
            c"hw.memsize".as_ptr(),
            (&mut size as *mut u64).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0 && size > 0).then_some(size)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn total_ram() -> Option<u64> {
    let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
    meminfo_total(&meminfo)
}

#[cfg(windows)]
fn total_ram() -> Option<u64> {
    #[repr(C)]
    struct MemoryStatusEx {
        length: u32,
        memory_load: u32,
        total_phys: u64,
        avail_phys: u64,
        total_page_file: u64,
        avail_page_file: u64,
        total_virtual: u64,
        avail_virtual: u64,
        avail_extended_virtual: u64,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalMemoryStatusEx(buffer: *mut MemoryStatusEx) -> i32;
    }
    let mut status = MemoryStatusEx {
        length: std::mem::size_of::<MemoryStatusEx>() as u32,
        memory_load: 0,
        total_phys: 0,
        avail_phys: 0,
        total_page_file: 0,
        avail_page_file: 0,
        total_virtual: 0,
        avail_virtual: 0,
        avail_extended_virtual: 0,
    };
    // SAFETY: a correctly sized MEMORYSTATUSEX with its length set.
    let ok = unsafe { GlobalMemoryStatusEx(&mut status) };
    (ok != 0 && status.total_phys > 0).then_some(status.total_phys)
}

#[cfg(not(any(unix, windows)))]
fn total_ram() -> Option<u64> {
    None
}

/// `MemTotal:  16314356 kB` → bytes.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn meminfo_total(meminfo: &str) -> Option<u64> {
    let line = meminfo.lines().find(|l| l.starts_with("MemTotal:"))?;
    let kb: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kb * 1024)
}

/// Total memory of the NVIDIA GPUs, from `nvidia-smi` (MiB per GPU).
/// Macs have no separate GPU memory; other GPUs are not measured.
fn nvidia_gpu_memory() -> Option<u64> {
    if cfg!(target_os = "macos") {
        return None;
    }
    let out = std::process::Command::new("nvidia-smi")
        .args(["--query-gpu=memory.total", "--format=csv,noheader,nounits"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let mib: u64 = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.trim().parse::<u64>().ok())
        .sum();
    (mib > 0).then_some(mib * MIB)
}

/// The profile in force: the configured one, else what this machine picks.
pub fn profile(config: &Config) -> RamProfile {
    config
        .defaults
        .ram_profile
        .unwrap_or_else(|| machine().pick())
}

/// First launch (no `ram_profile` in the config): pick the profile from
/// this machine, save it, and return the line that says so. None when a
/// profile is already set.
pub fn first_pick(config: &Config) -> Option<String> {
    if config.defaults.ram_profile.is_some() {
        return None;
    }
    let m = machine();
    let p = m.pick();
    Some(match crate::local_models::save_ram_profile(p) {
        Ok(_) => format!(
            "memory profile: {}, picked for this machine's {} — a bigger local model asks first; /ram changes it",
            p.describe(&m),
            m.describe()
        ),
        Err(e) => format!(
            "memory profile: {} for this session (not saved: {e}) — /ram changes it",
            p.describe(&m)
        ),
    })
}

/// Save `profile` as `[defaults] ram_profile` and return what to tell the
/// user.
pub fn save(profile: RamProfile) -> String {
    let m = machine();
    match crate::local_models::save_ram_profile(profile) {
        Ok(path) => format!(
            "memory profile: {} — saved to {}",
            profile.describe(&m),
            path.display()
        ),
        Err(e) => format!(
            "memory profile: {} for this session (not saved: {e})",
            profile.describe(&m)
        ),
    }
}

/// The `/ram` listing for frontends without the slider: every profile,
/// the current one marked.
pub fn listing(current: RamProfile) -> String {
    let m = machine();
    let mut out = format!("memory profiles (this machine: {}):\n", m.describe());
    for p in RamProfile::ALL {
        let mark = if p == current { "▸" } else { " " };
        out.push_str(&format!(
            "{mark} {:<6} up to {:<6} {}\n",
            p.name(),
            gb(p.limit(&m)),
            p.blurb()
        ));
    }
    out.push_str("/ram <low|medium|high|xhigh|ultra> picks one");
    out
}

// ------------------------------------------------------------ the estimate

/// What a local model needs, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Need {
    pub weights: u64,
    /// The key/value cache for the context size it runs with.
    pub context: u64,
    /// The context size counted.
    pub n_ctx: u32,
}

impl Need {
    /// Weights, context, and llama.cpp's working buffers.
    pub fn total(&self) -> u64 {
        self.weights + self.context + 512 * MIB + self.weights / 50
    }
}

/// One GGUF metadata value, as far as the estimate needs it.
#[derive(Debug, Clone, PartialEq)]
pub enum Meta {
    Int(i64),
    Float(f64),
    Str(String),
    /// A numeric array (per-layer head counts).
    Ints(Vec<i64>),
    Other,
}

pub type MetaMap = HashMap<String, Meta>;

/// Bytes of key/value cache the model takes for `n_ctx` tokens (f16
/// cache, llama.cpp's and Ollama's default), and the tokens counted (no
/// more than the model was trained on). Layers with a sliding window keep
/// only the window; recurrent layers keep a small fixed state.
pub fn context_bytes(meta: &MetaMap, n_ctx: u64) -> Option<(u64, u64)> {
    let arch = match meta.get("general.architecture")? {
        Meta::Str(s) => s.clone(),
        _ => return None,
    };
    let key = |k: &str| meta.get(&format!("{arch}.{k}"));
    let int = |k: &str| match key(k) {
        Some(Meta::Int(n)) if *n >= 0 => Some(*n as u64),
        Some(Meta::Float(f)) if *f >= 0.0 => Some(*f as u64),
        _ => None,
    };
    let n_layer = int("block_count")? as usize;
    if n_layer == 0 {
        return None;
    }
    let per_layer = |k: &str| -> Option<Vec<u64>> {
        match key(k)? {
            Meta::Int(n) => Some(vec![(*n).max(0) as u64; n_layer]),
            Meta::Ints(v) if !v.is_empty() => Some(
                (0..n_layer)
                    .map(|i| v.get(i).or(v.last()).copied().unwrap_or(0).max(0) as u64)
                    .collect(),
            ),
            _ => None,
        }
    };
    let heads = per_layer("attention.head_count");
    let heads_kv = per_layer("attention.head_count_kv").or_else(|| heads.clone())?;
    let max_heads = heads
        .as_ref()
        .and_then(|h| h.iter().copied().max())
        .unwrap_or(0);
    let k_len = int("attention.key_length").or_else(|| {
        let embd = int("embedding_length")?;
        (max_heads > 0).then(|| embd / max_heads)
    })?;
    let v_len = int("attention.value_length").unwrap_or(k_len);
    let n_ctx = match int("context_length") {
        Some(train) if train > 0 => n_ctx.min(train),
        _ => n_ctx,
    };
    let window = int("attention.sliding_window").filter(|w| *w > 0);
    let interval = int("full_attention_interval").filter(|n| *n > 0);
    // Which layers attend to the whole context. Hybrid models
    // (`full_attention_interval`) run linear attention between them;
    // sliding-window models keep a window in the others, in a pattern
    // llama.cpp fixes per architecture.
    let full = |i: usize| -> bool {
        if let Some(n) = interval {
            return (i as u64 + 1).is_multiple_of(n);
        }
        if window.is_none() {
            return true;
        }
        match arch.as_str() {
            "gemma3" | "gemma3n" => (i + 1).is_multiple_of(6),
            "cohere2" | "llama4" => (i + 1).is_multiple_of(4),
            _ => i % 2 == 1,
        }
    };
    let mut bytes = 0u64;
    for (i, &kv) in heads_kv.iter().enumerate() {
        let tokens = if full(i) {
            n_ctx
        } else if interval.is_some() {
            0
        } else {
            n_ctx.min(window.unwrap_or(n_ctx))
        };
        bytes += kv * (k_len + v_len) * 2 * tokens;
    }
    Some((bytes, n_ctx))
}

/// The least context a local model is given when memory is short: less
/// and an agent's system prompt and tools don't fit.
pub const MIN_CTX: u32 = 8192;

/// A local model, as far as its memory goes: its weights, its metadata
/// (for the context), and how many copies of the context it keeps (Ollama
/// keeps one per parallel request slot).
#[derive(Debug, Clone)]
pub struct Model {
    pub weights: u64,
    pub meta: MetaMap,
    pub slots: u64,
}

impl Model {
    /// The context it was trained for, when its metadata says.
    pub fn trained(&self) -> Option<u64> {
        trained_ctx(&self.meta)
    }

    /// The context it really runs with when `requested` is asked for:
    /// llama.cpp takes at least 2048 and no more than the model was
    /// trained on.
    pub fn effective(&self, requested: u32) -> u64 {
        let n = u64::from(requested.max(2048));
        match self.trained() {
            Some(t) if t > 0 => n.min(t),
            _ => n,
        }
    }

    /// What it needs with `n_ctx` tokens of context.
    pub fn need(&self, n_ctx: u64) -> Need {
        let (bytes, n) = context_bytes(&self.meta, n_ctx).unwrap_or((0, n_ctx));
        Need {
            weights: self.weights,
            context: bytes * self.slots.max(1),
            n_ctx: n as u32,
        }
    }

    /// The largest context from `floor` to `want` (a multiple of 1024, or
    /// `floor` itself) that fits in `limit`; None when even `floor` doesn't.
    pub fn largest_fitting(&self, floor: u64, want: u64, limit: u64) -> Option<u64> {
        if self.need(floor).total() > limit {
            return None;
        }
        if self.need(want).total() <= limit {
            return Some(want);
        }
        // The need grows with the context: binary search in steps of 1024.
        let (mut lo, mut hi) = (floor / 1024, want / 1024);
        while lo < hi {
            let mid = (lo + hi).div_ceil(2);
            if self.need(mid * 1024).total() <= limit {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        Some((lo * 1024).max(floor))
    }
}

/// `<arch>.context_length`, or any `….context_length` (Ollama's cloud
/// models may report an empty architecture).
pub fn trained_ctx(meta: &MetaMap) -> Option<u64> {
    let arch = match meta.get("general.architecture") {
        Some(Meta::Str(s)) => s.clone(),
        _ => String::new(),
    };
    let value = meta.get(&format!("{arch}.context_length")).or_else(|| {
        meta.iter()
            .find(|(k, _)| k.ends_with(".context_length"))
            .map(|(_, v)| v)
    })?;
    match value {
        Meta::Int(n) if *n > 0 => Some(*n as u64),
        Meta::Float(f) if *f > 0.0 => Some(*f as u64),
        _ => None,
    }
}

/// A GGUF file as a [`Model`].
pub fn load_gguf(path: &Path) -> Result<Model, String> {
    Ok(Model {
        weights: gguf_weights(path)?,
        meta: read_gguf_meta(path)?,
        slots: 1,
    })
}

/// What a GGUF file needs for `num_ctx` tokens of context.
pub fn need_for_gguf(path: &Path, num_ctx: Option<u32>) -> Result<Need, String> {
    let model = load_gguf(path)?;
    Ok(model.need(model.effective(num_ctx.unwrap_or(32_768))))
}

/// The file's size, every part of a split model counted
/// (`name-00001-of-00003.gguf`).
fn gguf_weights(path: &Path) -> Result<u64, String> {
    let size = std::fs::metadata(path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?
        .len();
    let Some((prefix, parts)) = split_parts(path) else {
        return Ok(size);
    };
    let dir = path.parent().unwrap_or(Path::new("."));
    let mut total = 0;
    for n in 1..=parts {
        let part: PathBuf = dir.join(format!("{prefix}-{n:05}-of-{parts:05}.gguf"));
        total += std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
    }
    Ok(total.max(size))
}

/// `name-00001-of-00003.gguf` → (`name`, 3).
fn split_parts(path: &Path) -> Option<(String, u32)> {
    let stem = path.file_name()?.to_str()?.strip_suffix(".gguf")?;
    let (rest, of) = stem.rsplit_once("-of-")?;
    let (prefix, _part) = rest.rsplit_once('-')?;
    let parts: u32 = of.parse().ok()?;
    (parts > 1).then(|| (prefix.to_string(), parts))
}

/// The metadata at the head of a GGUF file (format versions 2 and 3).
/// Numeric arrays are kept when short (per-layer values); strings arrays
/// (the vocabulary) are skipped.
pub fn read_gguf_meta(path: &Path) -> Result<MetaMap, String> {
    let file =
        std::fs::File::open(path).map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    parse_gguf_meta(&mut BufReader::with_capacity(1 << 16, file))
        .map_err(|e| format!("{} is not a readable GGUF file: {e}", path.display()))
}

fn parse_gguf_meta(r: &mut impl BufRead) -> Result<MetaMap, String> {
    let mut magic = [0u8; 4];
    read_exact(r, &mut magic)?;
    if &magic != b"GGUF" {
        return Err("no GGUF header".into());
    }
    let version = read_u32(r)?;
    if !(2..=3).contains(&version) {
        return Err(format!("GGUF version {version} is not supported"));
    }
    let _tensors = read_u64(r)?;
    let count = read_u64(r)?;
    if count > 100_000 {
        return Err("implausible metadata count".into());
    }
    let mut meta = MetaMap::new();
    for _ in 0..count {
        let key = read_string(r)?;
        let ty = read_u32(r)?;
        let value = read_value(r, ty)?;
        meta.insert(key, value);
    }
    Ok(meta)
}

fn read_value(r: &mut impl BufRead, ty: u32) -> Result<Meta, String> {
    Ok(match ty {
        0 => Meta::Int(read_n::<1>(r)?[0] as i64),
        1 => Meta::Int(read_n::<1>(r)?[0] as i8 as i64),
        2 => Meta::Int(u16::from_le_bytes(read_n(r)?) as i64),
        3 => Meta::Int(i16::from_le_bytes(read_n(r)?) as i64),
        4 => Meta::Int(read_u32(r)? as i64),
        5 => Meta::Int(i32::from_le_bytes(read_n(r)?) as i64),
        6 => Meta::Float(f32::from_le_bytes(read_n(r)?) as f64),
        7 => Meta::Int(read_n::<1>(r)?[0] as i64),
        8 => Meta::Str(read_string(r)?),
        9 => {
            let elem = read_u32(r)?;
            let len = read_u64(r)?;
            if elem == 9 {
                return Err("nested arrays".into());
            }
            let numeric = matches!(elem, 0..=7 | 10..=12);
            if numeric && len <= 4096 {
                let mut out = Vec::with_capacity(len as usize);
                for _ in 0..len {
                    out.push(match read_value(r, elem)? {
                        Meta::Int(n) => n,
                        Meta::Float(f) => f as i64,
                        _ => 0,
                    });
                }
                Meta::Ints(out)
            } else {
                for _ in 0..len {
                    skip_value(r, elem)?;
                }
                Meta::Other
            }
        }
        10 => Meta::Int(read_u64(r)? as i64),
        11 => Meta::Int(i64::from_le_bytes(read_n(r)?)),
        12 => Meta::Float(f64::from_le_bytes(read_n(r)?)),
        other => return Err(format!("unknown metadata type {other}")),
    })
}

fn skip_value(r: &mut impl BufRead, ty: u32) -> Result<(), String> {
    let width = match ty {
        0 | 1 | 7 => 1,
        2 | 3 => 2,
        4..=6 => 4,
        10..=12 => 8,
        8 => {
            let len = read_u64(r)?;
            return skip(r, len);
        }
        _ => {
            read_value(r, ty)?;
            return Ok(());
        }
    };
    skip(r, width)
}

fn skip(r: &mut impl BufRead, mut n: u64) -> Result<(), String> {
    while n > 0 {
        let buf = r.fill_buf().map_err(|e| e.to_string())?;
        if buf.is_empty() {
            return Err("file ends early".into());
        }
        let take = (buf.len() as u64).min(n) as usize;
        r.consume(take);
        n -= take as u64;
    }
    Ok(())
}

fn read_exact(r: &mut impl Read, buf: &mut [u8]) -> Result<(), String> {
    r.read_exact(buf).map_err(|_| "file ends early".to_string())
}

fn read_n<const N: usize>(r: &mut impl Read) -> Result<[u8; N], String> {
    let mut b = [0u8; N];
    read_exact(r, &mut b)?;
    Ok(b)
}

fn read_u32(r: &mut impl Read) -> Result<u32, String> {
    Ok(u32::from_le_bytes(read_n(r)?))
}

fn read_u64(r: &mut impl Read) -> Result<u64, String> {
    Ok(u64::from_le_bytes(read_n(r)?))
}

fn read_string(r: &mut impl Read) -> Result<String, String> {
    let len = read_u64(r)?;
    if len > 1 << 20 {
        return Err("implausible string length".into());
    }
    let mut buf = vec![0u8; len as usize];
    read_exact(r, &mut buf)?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Ollama's `model_info` (JSON) as metadata.
pub fn meta_from_json(info: &serde_json::Map<String, serde_json::Value>) -> MetaMap {
    use serde_json::Value;
    info.iter()
        .map(|(k, v)| {
            let m = match v {
                Value::Number(n) => match n.as_i64() {
                    Some(i) => Meta::Int(i),
                    None => Meta::Float(n.as_f64().unwrap_or(0.0)),
                },
                Value::Bool(b) => Meta::Int(*b as i64),
                Value::String(s) => Meta::Str(s.clone()),
                Value::Array(a) if a.iter().all(Value::is_number) => {
                    Meta::Ints(a.iter().map(|x| x.as_f64().unwrap_or(0.0) as i64).collect())
                }
                _ => Meta::Other,
            };
            (k.clone(), m)
        })
        .collect()
}

/// An Ollama model as a [`Model`]: the size the server lists it at and its
/// metadata, with `slots` copies of the context.
async fn load_ollama(ollama: &OllamaProvider, model: &str, slots: u64) -> Result<Model, String> {
    let models = ollama.list_models().await.map_err(|e| e.to_string())?;
    let tagged = with_tag(model);
    let weights = models
        .iter()
        .find(|m| m.name == model || m.name == tagged)
        .map(|m| m.size)
        .ok_or_else(|| format!("Ollama does not list {model}"))?;
    let meta = match ollama.model_info(model).await {
        Ok(info) => meta_from_json(&info),
        Err(_) => MetaMap::new(),
    };
    Ok(Model {
        weights,
        meta,
        slots,
    })
}

/// `qwen3` → `qwen3:latest`, as Ollama lists it.
fn with_tag(model: &str) -> String {
    if model.contains(':') {
        model.to_string()
    } else {
        format!("{model}:latest")
    }
}

/// How many copies of the context an Ollama server keeps for a model: its
/// `num_parallel` from the config, else `OLLAMA_NUM_PARALLEL`, else 1.
fn ollama_slots(slots: crate::config::Slots) -> u64 {
    match slots {
        crate::config::Slots::Fixed(n) if n >= 1 => u64::from(n),
        _ => std::env::var("OLLAMA_NUM_PARALLEL")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|n| *n >= 1)
            .unwrap_or(1),
    }
}

// ------------------------------------------------------------ the check

/// Whether a model fits the memory profile.
#[derive(Debug, Clone, PartialEq)]
pub enum Fit {
    /// Runs elsewhere (a cloud provider, a `:cloud` tag, an Ollama server
    /// on another machine): this machine's memory is not involved.
    NotLocal,
    /// Fits, with the context it runs with (perhaps less than asked).
    Fits(Need),
    /// Too big even with [`MIN_CTX`] tokens of context; `need` is that.
    TooBig {
        need: Need,
        profile: RamProfile,
        /// What the profile allows, or the machine's ceiling when that is
        /// lower.
        limit: u64,
        /// The smallest profile it would fit, when any does.
        enough: Option<RamProfile>,
        /// The machine's ceiling is what stops it, not the profile.
        machine_limit: bool,
    },
    /// Local, but its size could not be worked out (the file is missing,
    /// Ollama did not answer): let it load and report its own error.
    Unknown(String),
}

impl Fit {
    /// The sentence a person reads for a model that is too big, else None.
    pub fn too_big_message(&self, model: &str) -> Option<String> {
        let Fit::TooBig {
            need,
            profile,
            limit,
            enough,
            machine_limit,
        } = self
        else {
            return None;
        };
        let what = format!(
            "`{model}` needs about {} even with {} tokens of context ({} of weights + {} of context)",
            gb(need.total()),
            need.n_ctx,
            gb(need.weights),
            gb(need.context),
        );
        Some(if *machine_limit {
            format!(
                "{what}; this machine lets a model use about {} — a smaller model would fit",
                gb(*limit)
            )
        } else {
            let raise = match enough {
                Some(p) => format!("the {} profile or higher would fit it", p.name()),
                None => "a smaller model would fit".into(),
            };
            format!(
                "{what}; the {} memory profile allows {} — {raise}",
                profile.name(),
                gb(*limit)
            )
        })
    }

    /// Whether the model would fit with `profile` instead: None when it is
    /// not too big now.
    pub fn fits_with(&self, profile: RamProfile) -> Option<bool> {
        match self {
            Fit::TooBig { enough, .. } => Some(enough.is_some_and(|e| profile >= e)),
            _ => None,
        }
    }
}

/// A model sized for this machine: the context it runs with, whether it
/// fits, and a line to show when it got less context than asked.
#[derive(Debug, Clone, PartialEq)]
pub struct Sized {
    pub num_ctx: u32,
    pub fit: Fit,
    pub note: Option<String>,
}

/// Contexts worked out by [`size_context`]: (provider, model, asked,
/// profile) → the context it runs with. [`sized_ctx`] reads it, so every
/// request for the model (main agent, helpers, the critic, the context
/// gauge) uses the same size — and Ollama never reloads for a mismatch.
type SizeKey = (String, String, u32, RamProfile);

fn sizes() -> &'static std::sync::Mutex<HashMap<SizeKey, Sized>> {
    static SIZES: OnceLock<std::sync::Mutex<HashMap<SizeKey, Sized>>> = OnceLock::new();
    SIZES.get_or_init(Default::default)
}

fn size_key(config: &Config, provider: &str, model: &str, requested: u32) -> SizeKey {
    (
        provider.to_string(),
        model.to_string(),
        requested,
        profile(config),
    )
}

/// The context [`size_context`] chose for this model, if it has run.
pub fn sized_ctx(config: &Config, provider: &str, model: &str, requested: u32) -> Option<u32> {
    let key = size_key(config, provider, model, requested);
    sizes().lock().unwrap().get(&key).map(|s| s.num_ctx)
}

/// Keep a result (its note is shown once, so it is not kept).
fn remember(config: &Config, provider: &str, model: &str, requested: u32, sized: &Sized) {
    let key = size_key(config, provider, model, requested);
    let kept = Sized {
        note: None,
        ..sized.clone()
    };
    sizes().lock().unwrap().insert(key, kept);
}

/// Size `model` on `provider` (a provider name from the config) for
/// `requested` tokens of context (its `num_ctx`). A local model gets the
/// largest context up to that which fits the memory profile and the GPU,
/// and is [`Fit::TooBig`] only when even [`MIN_CTX`] doesn't fit. An Ollama
/// model elsewhere (`:cloud`, another machine) gets no more than the window
/// the server reports. The result is remembered for [`sized_ctx`].
pub async fn size_context(config: &Config, provider: &str, model: &str, requested: u32) -> Sized {
    let key = size_key(config, provider, model, requested);
    if let Some(known) = sizes().lock().unwrap().get(&key) {
        return known.clone();
    }
    let not_local = |num_ctx| Sized {
        num_ctx,
        fit: Fit::NotLocal,
        note: None,
    };
    // The GPU ceiling binds llama.cpp on the GPU only: Ollama moves layers
    // to the CPU when the GPU is full.
    let (loaded, on_gpu) = match config.providers.get(provider) {
        Some(ProviderConfig::Llamacpp { gpu_layers, .. }) => {
            let path = crate::local_models::expand_tilde(model);
            let loaded = match tokio::task::spawn_blocking(move || load_gguf(&path)).await {
                Ok(r) => r,
                Err(e) => Err(e.to_string()),
            };
            (loaded, *gpu_layers != Some(0))
        }
        Some(ProviderConfig::Ollama {
            base_url,
            num_parallel,
            ..
        }) => {
            let ollama = OllamaProvider::new(provider.to_string(), base_url.clone());
            if is_cloud_tag(model) || !ollama.is_on_this_machine() {
                // Not our memory; but no budget past the model's window.
                let window = match ollama.model_info(model).await {
                    Ok(info) => trained_ctx(&meta_from_json(&info)),
                    Err(_) => None,
                };
                let num_ctx = window
                    .map(|w| u64::from(requested).min(w) as u32)
                    .unwrap_or(requested);
                let sized = not_local(num_ctx);
                remember(config, provider, model, requested, &sized);
                return sized;
            }
            (
                load_ollama(&ollama, model, ollama_slots(*num_parallel)).await,
                false,
            )
        }
        _ => return not_local(requested),
    };
    let loaded = match loaded {
        Ok(m) => m,
        Err(e) => {
            return Sized {
                num_ctx: requested,
                fit: Fit::Unknown(e),
                note: None,
            };
        }
    };
    let shown = if on_gpu
        || matches!(
            config.providers.get(provider),
            Some(ProviderConfig::Llamacpp { .. })
        ) {
        format!(
            "{provider}/{}",
            crate::local_models::display_name(Path::new(model))
        )
    } else {
        model.to_string()
    };
    let sized = judge(
        &loaded,
        requested,
        profile(config),
        &machine(),
        on_gpu,
        &shown,
    );
    if !matches!(sized.fit, Fit::TooBig { .. }) {
        remember(config, provider, model, requested, &sized);
    }
    sized
}

fn judge(
    model: &Model,
    requested: u32,
    profile: RamProfile,
    machine: &Machine,
    on_gpu: bool,
    name: &str,
) -> Sized {
    let allowed = profile.limit(machine);
    let ceiling = machine.ceiling().filter(|_| on_gpu).unwrap_or(u64::MAX);
    let limit = allowed.min(ceiling);
    let want = model.effective(requested);
    let floor = want.min(u64::from(MIN_CTX));
    if let Some(n_ctx) = model.largest_fitting(floor, want, limit) {
        let need = model.need(n_ctx);
        let note = (n_ctx < want).then(|| {
            let wanted = model.need(want);
            // Name the limit that binds: the lower of the two.
            let why = if ceiling < allowed {
                format!("the {} this machine lets a model use", gb(ceiling))
            } else {
                format!("the {} memory profile's {}", profile.name(), gb(allowed))
            };
            format!(
                "`{name}` runs with {} tokens of context: {} would need {}, more than {why}",
                need.n_ctx,
                wanted.n_ctx,
                gb(wanted.total()),
            )
        });
        return Sized {
            num_ctx: need.n_ctx,
            fit: Fit::Fits(need),
            note,
        };
    }
    let need = model.need(floor);
    let total = need.total();
    let room = ceiling.min(machine.ram.max(machine.gpu.unwrap_or(0)).max(1));
    // A profile is offered only when the model would then really fit.
    let enough = RamProfile::smallest_for(total, machine).filter(|_| total <= room);
    let machine_limit = total <= allowed;
    Sized {
        num_ctx: need.n_ctx,
        fit: Fit::TooBig {
            need,
            profile,
            limit: if machine_limit { ceiling } else { allowed },
            enough: enough.filter(|_| !machine_limit),
            machine_limit,
        },
        note: None,
    }
}

/// After the main model changed from `previous` (a name as `/model` takes
/// it) to `next`: free the previous one's memory now instead of when its
/// keep-alive runs out. An Ollama model on this machine is unloaded; a GGUF
/// on the embedded llama.cpp is freed when the next model is not one.
/// Best effort, never fails.
pub async fn free_previous(config: &Config, previous: &str, next_provider: &str, next_model: &str) {
    let Ok(old) = crate::provider_factory::resolve(config, previous) else {
        return;
    };
    if old.model.provider == next_provider && old.model.model == next_model {
        return;
    }
    match config.providers.get(&old.model.provider) {
        Some(ProviderConfig::Ollama { base_url, .. }) => {
            let ollama = OllamaProvider::new(old.model.provider.clone(), base_url.clone());
            if is_cloud_tag(&old.model.model) || !ollama.is_on_this_machine() {
                return;
            }
            // Asking for an unloaded model loads it first: only unload what
            // is loaded.
            let tagged = with_tag(&old.model.model);
            let loaded = ollama.ps().await.is_ok_and(|ps| {
                ps.iter()
                    .any(|m| m.name == old.model.model || m.name == tagged)
            });
            if !loaded {
                return;
            }
            match ollama.unload(&old.model.model).await {
                Ok(()) => tracing::info!(model = old.model.model, "unloaded the previous model"),
                Err(e) => tracing::debug!(error = %e, "unloading the previous model failed"),
            }
        }
        Some(ProviderConfig::Llamacpp { .. }) => {
            let next_is_llama = crate::provider_factory::is_llama_provider(config, next_provider);
            if !next_is_llama {
                let _ =
                    tokio::task::spawn_blocking(crate::provider_factory::release_local_model).await;
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn machine_gib(ram: u64, gpu: Option<u64>) -> Machine {
        Machine {
            ram: ram * GIB,
            gpu: gpu.map(|g| g * GIB),
        }
    }

    #[test]
    fn the_first_launch_picks_the_largest_profile_in_three_quarters_of_memory() {
        let pick = |ram, gpu| machine_gib(ram, gpu).pick();
        assert_eq!(pick(4, None), RamProfile::Low);
        assert_eq!(pick(8, None), RamProfile::Medium);
        assert_eq!(pick(16, None), RamProfile::High);
        assert_eq!(pick(24, None), RamProfile::High);
        assert_eq!(pick(32, None), RamProfile::Xhigh);
        assert_eq!(pick(48, None), RamProfile::Ultra);
        assert_eq!(pick(128, None), RamProfile::Ultra);
        // A 24 GB graphics card holds the model, not the 16 GB of RAM.
        assert_eq!(pick(16, Some(24)), RamProfile::Xhigh);
        // Unmeasured: a middle profile, not the smallest.
        assert_eq!(Machine { ram: 0, gpu: None }.pick(), RamProfile::Medium);
    }

    #[test]
    fn reported_memory_rounds_up_to_what_is_installed() {
        assert_eq!(round_up_even_gib(15_600 * MIB), 16 * GIB);
        assert_eq!(round_up_even_gib(15 * GIB), 16 * GIB);
        assert_eq!(round_up_even_gib(8 * GIB), 8 * GIB);
        assert_eq!(round_up_even_gib(0), 0);
        assert_eq!(
            meminfo_total("MemTotal:       16314356 kB\nMemFree: 1 kB\n"),
            Some(16314356 * 1024)
        );
    }

    #[test]
    fn ultra_grows_with_the_machine_and_profiles_parse() {
        assert_eq!(RamProfile::Ultra.limit(&machine_gib(16, None)), 32 * GIB);
        assert_eq!(RamProfile::Ultra.limit(&machine_gib(128, None)), 96 * GIB);
        assert_eq!(RamProfile::High.limit(&machine_gib(128, None)), 12 * GIB);
        assert_eq!(RamProfile::parse("xHigh"), Some(RamProfile::Xhigh));
        assert_eq!(RamProfile::parse(" ULTRA "), Some(RamProfile::Ultra));
        assert_eq!(RamProfile::parse("huge"), None);
        let toml = toml::to_string(&std::collections::BTreeMap::from([(
            "p",
            RamProfile::Xhigh,
        )]))
        .unwrap();
        assert_eq!(toml.trim(), "p = \"xhigh\"");
    }

    fn llama_like() -> MetaMap {
        MetaMap::from([
            ("general.architecture".into(), Meta::Str("llama".into())),
            ("llama.block_count".into(), Meta::Int(32)),
            ("llama.context_length".into(), Meta::Int(131_072)),
            ("llama.embedding_length".into(), Meta::Int(4096)),
            ("llama.attention.head_count".into(), Meta::Int(32)),
            ("llama.attention.head_count_kv".into(), Meta::Int(8)),
        ])
    }

    #[test]
    fn context_memory_matches_llama_cpp_for_a_llama_3_8b() {
        // llama.cpp: 32 layers × 8 KV heads × 128 × 2 (K and V) × 2 bytes
        // = 128 KiB a token → 4 GiB for 32k tokens.
        assert_eq!(
            context_bytes(&llama_like(), 32_768),
            Some((4 * GIB, 32_768))
        );
        // Capped at what the model was trained on.
        let mut short = llama_like();
        short.insert("llama.context_length".into(), Meta::Int(8192));
        assert_eq!(context_bytes(&short, 32_768), Some((GIB, 8192)));
    }

    #[test]
    fn sliding_window_and_hybrid_layers_keep_less() {
        let gemma = MetaMap::from([
            ("general.architecture".into(), Meta::Str("gemma3".into())),
            ("gemma3.block_count".into(), Meta::Int(12)),
            ("gemma3.attention.head_count".into(), Meta::Int(8)),
            ("gemma3.attention.head_count_kv".into(), Meta::Int(4)),
            ("gemma3.attention.key_length".into(), Meta::Int(256)),
            ("gemma3.attention.value_length".into(), Meta::Int(256)),
            ("gemma3.attention.sliding_window".into(), Meta::Int(1024)),
        ]);
        let per_token = 4 * 512 * 2;
        // 2 of 12 layers see 32k tokens, 10 keep a 1024-token window.
        assert_eq!(
            context_bytes(&gemma, 32_768).map(|c| c.0),
            Some(per_token * (2 * 32_768 + 10 * 1024))
        );
        let hybrid = MetaMap::from([
            ("general.architecture".into(), Meta::Str("qwen3next".into())),
            ("qwen3next.block_count".into(), Meta::Int(8)),
            ("qwen3next.attention.head_count".into(), Meta::Int(16)),
            ("qwen3next.attention.head_count_kv".into(), Meta::Int(2)),
            ("qwen3next.attention.key_length".into(), Meta::Int(256)),
            ("qwen3next.full_attention_interval".into(), Meta::Int(4)),
        ]);
        // Layers 4 and 8 attend to everything; the rest are linear.
        assert_eq!(
            context_bytes(&hybrid, 1000).map(|c| c.0),
            Some(2 * 2 * 512 * 2 * 1000)
        );
        // Per-layer KV heads, zero for recurrent layers.
        let mut per_layer = llama_like();
        per_layer.insert(
            "llama.attention.head_count_kv".into(),
            Meta::Ints(vec![8, 0, 8, 0]),
        );
        per_layer.insert("llama.block_count".into(), Meta::Int(4));
        assert_eq!(
            context_bytes(&per_layer, 1024).map(|c| c.0),
            Some(2 * 8 * 256 * 2 * 1024)
        );
    }

    fn gguf_bytes(entries: &[(&str, u32, Vec<u8>)]) -> Vec<u8> {
        let mut b = b"GGUF".to_vec();
        b.extend(3u32.to_le_bytes());
        b.extend(0u64.to_le_bytes());
        b.extend((entries.len() as u64).to_le_bytes());
        for (k, ty, v) in entries {
            b.extend((k.len() as u64).to_le_bytes());
            b.extend(k.as_bytes());
            b.extend(ty.to_le_bytes());
            b.extend(v);
        }
        b
    }

    fn gguf_str(s: &str) -> Vec<u8> {
        let mut v = (s.len() as u64).to_le_bytes().to_vec();
        v.extend(s.as_bytes());
        v
    }

    #[test]
    fn gguf_metadata_is_read_and_the_vocabulary_skipped() {
        let mut vocab = 8u32.to_le_bytes().to_vec(); // array of strings
        vocab.extend(3u64.to_le_bytes());
        for t in ["a", "bb", "ccc"] {
            vocab.extend(gguf_str(t));
        }
        let mut kv = 5u32.to_le_bytes().to_vec(); // array of i32
        kv.extend(2u64.to_le_bytes());
        kv.extend(8i32.to_le_bytes());
        kv.extend(0i32.to_le_bytes());
        let bytes = gguf_bytes(&[
            ("general.architecture", 8, gguf_str("llama")),
            ("tokenizer.ggml.tokens", 9, vocab),
            ("llama.block_count", 4, 32u32.to_le_bytes().to_vec()),
            ("llama.rope.freq_base", 6, 10000f32.to_le_bytes().to_vec()),
            ("llama.attention.head_count_kv", 9, kv),
            ("general.size", 10, 7u64.to_le_bytes().to_vec()),
        ]);
        let meta = parse_gguf_meta(&mut &bytes[..]).unwrap();
        assert_eq!(meta["general.architecture"], Meta::Str("llama".into()));
        assert_eq!(meta["tokenizer.ggml.tokens"], Meta::Other);
        assert_eq!(meta["llama.block_count"], Meta::Int(32));
        assert_eq!(meta["llama.rope.freq_base"], Meta::Float(10000.0));
        assert_eq!(
            meta["llama.attention.head_count_kv"],
            Meta::Ints(vec![8, 0])
        );
        assert_eq!(meta["general.size"], Meta::Int(7));
        assert!(parse_gguf_meta(&mut &b"GGML...."[..]).is_err());
        assert!(parse_gguf_meta(&mut &bytes[..bytes.len() - 3]).is_err());
    }

    #[test]
    fn a_gguf_file_is_estimated_with_its_split_parts() {
        let dir = tempfile::tempdir().unwrap();
        let mut first = gguf_bytes(&[
            ("general.architecture", 8, gguf_str("llama")),
            ("llama.block_count", 4, 32u32.to_le_bytes().to_vec()),
            ("llama.embedding_length", 4, 4096u32.to_le_bytes().to_vec()),
            (
                "llama.attention.head_count",
                4,
                32u32.to_le_bytes().to_vec(),
            ),
            (
                "llama.attention.head_count_kv",
                4,
                8u32.to_le_bytes().to_vec(),
            ),
        ]);
        first.resize(1000, 0);
        let p1 = dir.path().join("m-00001-of-00002.gguf");
        std::fs::write(&p1, &first).unwrap();
        std::fs::write(dir.path().join("m-00002-of-00002.gguf"), vec![0u8; 500]).unwrap();
        let need = need_for_gguf(&p1, Some(8192)).unwrap();
        assert_eq!(need.weights, 1500);
        assert_eq!(need.context, GIB);
        assert_eq!(need.n_ctx, 8192);
        // Below llama.cpp's minimum, the minimum is counted.
        assert_eq!(need_for_gguf(&p1, Some(512)).unwrap().n_ctx, 2048);
        assert!(need_for_gguf(&dir.path().join("none.gguf"), None).is_err());
    }

    fn llama_model(weights: u64, slots: u64) -> Model {
        Model {
            weights,
            meta: llama_like(), // 128 KiB a token, trained for 131072
            slots,
        }
    }

    #[test]
    fn a_local_model_gets_the_largest_context_that_fits() {
        let m = machine_gib(32, None);
        let model = llama_model(4 * GIB, 1);
        let sized = judge(
            &model,
            1_000_000,
            RamProfile::High,
            &m,
            false,
            "local/llama",
        );
        let Fit::Fits(need) = &sized.fit else {
            panic!("{sized:?}")
        };
        let limit = 12 * GIB;
        assert!(need.total() <= limit);
        assert!(model.need(u64::from(sized.num_ctx) + 1024).total() > limit);
        assert_eq!(sized.num_ctx % 1024, 0);
        assert!(
            (50_000..131_072).contains(&sized.num_ctx),
            "{}",
            sized.num_ctx
        );
        let note = sized.note.unwrap();
        assert!(
            note.contains(&format!("runs with {} tokens", sized.num_ctx)),
            "{note}"
        );
        assert!(note.contains("131072 would need"), "{note}");
        assert!(note.contains("High memory profile's 12 GB"), "{note}");
        // What it asks for, when that fits, with nothing to say.
        let sized = judge(&model, 8192, RamProfile::High, &m, false, "local/llama");
        assert_eq!(sized.num_ctx, 8192);
        assert_eq!(sized.note, None);
        assert!(matches!(sized.fit, Fit::Fits(_)));
        // Ollama's parallel slots each keep a context: less fits.
        let four = judge(
            &llama_model(4 * GIB, 4),
            1_000_000,
            RamProfile::High,
            &m,
            false,
            "q",
        );
        assert!(
            four.num_ctx * 3 < judge(&model, 1_000_000, RamProfile::High, &m, false, "q").num_ctx
        );
    }

    #[test]
    fn too_big_even_with_a_small_context_says_which_profile_fits() {
        let m = machine_gib(32, None);
        let sized = judge(
            &llama_model(13 * GIB, 1),
            32_768,
            RamProfile::High,
            &m,
            false,
            "q14",
        );
        let Fit::TooBig { enough, need, .. } = &sized.fit else {
            panic!("{sized:?}")
        };
        assert_eq!(need.n_ctx, MIN_CTX);
        assert_eq!(*enough, Some(RamProfile::Xhigh));
        let msg = sized.fit.too_big_message("qwen3:14b").unwrap();
        assert!(msg.contains("even with 8192 tokens of context"), "{msg}");
        assert!(msg.contains("allows 12 GB"), "{msg}");
        assert!(msg.contains("xHigh profile or higher"), "{msg}");
        assert!(matches!(
            judge(
                &llama_model(13 * GIB, 1),
                32_768,
                RamProfile::Xhigh,
                &m,
                false,
                "q"
            )
            .fit,
            Fit::Fits(_)
        ));
        // More than an 8 GB machine has: no profile is offered.
        let sized = judge(
            &llama_model(13 * GIB, 1),
            8192,
            RamProfile::Medium,
            &machine_gib(8, None),
            false,
            "q",
        );
        assert!(
            matches!(sized.fit, Fit::TooBig { enough: None, .. }),
            "{sized:?}"
        );
    }

    #[test]
    fn a_macs_gpu_limit_shrinks_the_context_for_llama_cpp() {
        // On a 16 GB Mac llama.cpp on the GPU gets ~10.7 GB, under High's 12.
        let m = machine_gib(16, None);
        let model = llama_model(2_600 * MIB, 1);
        let on_gpu = judge(&model, 1_000_000, RamProfile::High, &m, true, "local/q");
        let off_gpu = judge(&model, 1_000_000, RamProfile::High, &m, false, "q");
        if cfg!(target_os = "macos") {
            assert!(on_gpu.num_ctx < off_gpu.num_ctx);
            let note = on_gpu.note.unwrap();
            assert!(
                note.contains("10.7 GB this machine lets a model use"),
                "{note}"
            );
            assert!(model.need(u64::from(on_gpu.num_ctx)).total() <= gpu_working_set(16 * GIB));
        } else {
            assert_eq!(on_gpu.num_ctx, off_gpu.num_ctx);
        }
        assert_eq!(gpu_working_set(64 * GIB), 48 * GIB);
    }

    #[test]
    fn the_trained_window_is_found_without_an_architecture() {
        let meta = meta_from_json(
            &serde_json::json!({".context_length": 1_048_576, "general.parameter_count": 1})
                .as_object()
                .unwrap()
                .clone(),
        );
        assert_eq!(trained_ctx(&meta), Some(1_048_576));
        assert_eq!(trained_ctx(&llama_like()), Some(131_072));
        assert_eq!(trained_ctx(&MetaMap::new()), None);
        assert_eq!(ollama_slots(crate::config::Slots::Fixed(3)), 3);
    }

    /// `ROCINANTE_GGUF=/a.gguf:/b.gguf cargo test -p rocinante-core real_gguf -- --ignored --nocapture`
    /// prints the estimate for real files.
    #[test]
    #[ignore]
    fn real_gguf() {
        let m = machine();
        let p = m.pick();
        println!("machine: {} → {}", m.describe(), p.describe(&m));
        for path in std::env::var("ROCINANTE_GGUF")
            .unwrap_or_default()
            .split(':')
        {
            let model = match load_gguf(Path::new(path)) {
                Ok(model) => model,
                Err(e) => {
                    println!("{path}: {e}");
                    continue;
                }
            };
            let sized = judge(&model, 1_000_000, p, &m, true, path);
            match (&sized.fit, &sized.note) {
                (Fit::TooBig { .. }, _) => println!("{}", sized.fit.too_big_message(path).unwrap()),
                (_, Some(note)) => println!("{note}"),
                _ => println!("{path}: full context, {} tokens", sized.num_ctx),
            }
        }
    }
}
