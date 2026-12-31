//! Read replies aloud with Phonon (Gradium's 31M-parameter on-device TTS,
//! pure Rust): ~10× faster than real time on one CPU core, so speech starts
//! within a few tens of milliseconds of a sentence being ready. Or, opted
//! into, with ElevenLabs ([`Engine::ElevenLabs`]): each sentence is fetched
//! as it is queued (at most [`CLOUD_AHEAD`] at once) and plays as it streams.
//!
//! One thread owns the model and the speakers. Sentences queue up and play
//! in order; [`Speaker::stop`] drops the queue and silences the output at
//! once (a generation counter abandons a sentence mid-synthesis). The voice
//! can be changed while running ([`Speaker::set_voice`]).

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ptts::checkpoint::{Checkpoint, ResolveOptions};
use ptts::preprocess::Lang;
use ptts::synth::{DeviceKind, Quant, SpeechOptions, Synth};

use crate::detect::Speakers;
use crate::elevenlabs::{self, ElevenLabs};
use crate::playback::Player;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpeakerEvent {
    /// Sound started (the microphone should stop listening).
    Speaking,
    /// All queued speech has played, plus a short tail for the room's echo.
    Done,
    /// A sentence couldn't be spoken (ElevenLabs refused or was
    /// unreachable); the rest of that reply is dropped. Said once until
    /// speech works again.
    Failed(String),
}

/// What reads the replies.
pub enum Engine {
    /// On this machine: the Phonon checkpoint in `model_dir`, in `voice` (a
    /// catalog voice's name and file; `None` is the model's own voice).
    Phonon {
        model_dir: PathBuf,
        voice: Option<(String, PathBuf)>,
    },
    /// ElevenLabs, in the voice with this ID.
    ElevenLabs { api: ElevenLabs, voice_id: String },
}

/// A voice to switch to while running ([`Speaker::set_voice`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VoiceChoice {
    Phonon(Option<(String, PathBuf)>),
    /// An ElevenLabs voice ID.
    ElevenLabs(String),
}

/// Sentences fetched from ElevenLabs at once: the one playing and the next
/// (plans cap concurrent requests; the lowest allow two).
pub const CLOUD_AHEAD: usize = 2;

enum Cmd {
    Say {
        generation: u64,
        text: String,
    },
    /// Speak in this voice from now on.
    Voice(VoiceChoice),
    /// A short two-note chime: "I heard the wake word".
    Chime,
}

pub struct Speaker {
    cloud: bool,
    tx: Option<Sender<Cmd>>,
    generation: Arc<AtomicU64>,
    stop_now: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

/// Quiet kept after speech before the microphone listens again, so it does
/// not catch the reply's echo.
const ECHO_TAIL: Duration = Duration::from_millis(350);

impl Speaker {
    /// Load the engine and open the speakers. Blocking (Phonon loads in
    /// well under a second; ElevenLabs needs nothing loaded). What is
    /// played is reported to `echo` ([`crate::Listener::echo_tap`]), so the
    /// listener can take it out of what the microphone hears.
    pub fn start(
        engine: Engine,
        speakers: &Speakers,
        echo: Option<crate::EchoTap>,
        events: impl Fn(SpeakerEvent) + Send + 'static,
    ) -> Result<Self, String> {
        let (voice, rate) = match engine {
            Engine::Phonon { model_dir, voice } => {
                let (synth, voice) = load_phonon(&model_dir, voice)?;
                let rate = synth.sample_rate();
                (Voice::Phonon { synth, voice }, rate)
            }
            Engine::ElevenLabs { api, voice_id } => {
                let rt = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(1)
                    .thread_name("rocinante-speak-net")
                    .enable_all()
                    .build()
                    .map_err(|e| format!("cannot start the network thread: {e}"))?;
                let cloud = Cloud {
                    api,
                    voice_id,
                    rt,
                    jobs: VecDeque::new(),
                    previous: None,
                    failed: false,
                };
                (Voice::Cloud(Box::new(cloud)), elevenlabs::SAMPLE_RATE)
            }
        };
        let cloud = matches!(voice, Voice::Cloud(_));
        let player = Player::start(speakers, rate, echo)?;
        let (tx, rx) = mpsc::channel::<Cmd>();
        let generation = Arc::new(AtomicU64::new(0));
        let stop_now = Arc::new(AtomicBool::new(false));
        let thread = {
            let (generation, stop_now) = (generation.clone(), stop_now.clone());
            std::thread::Builder::new()
                .name("rocinante-speak".into())
                .spawn(move || run(voice, rate, player, rx, &generation, &stop_now, events))
                .map_err(|e| format!("cannot start the speech thread: {e}"))?
        };
        Ok(Self {
            cloud,
            tx: Some(tx),
            generation,
            stop_now,
            thread: Some(thread),
        })
    }

    /// Queue a sentence.
    pub fn say(&self, text: String) {
        let generation = self.generation.load(Ordering::SeqCst);
        if let Some(tx) = &self.tx {
            let _ = tx.send(Cmd::Say { generation, text });
        }
    }

    /// Speak in another voice from the next sentence on. A voice for the
    /// other engine is ignored (see [`Speaker::takes`]).
    pub fn set_voice(&self, voice: VoiceChoice) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(Cmd::Voice(voice));
        }
    }

    /// Whether this speaker can switch to `voice` (same engine).
    pub fn takes(&self, voice: &VoiceChoice) -> bool {
        matches!(voice, VoiceChoice::ElevenLabs(_)) == self.cloud
    }

    /// Play a short chime (does not pause the microphone).
    pub fn chime(&self) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(Cmd::Chime);
        }
    }

    /// Drop everything queued and stop talking now.
    pub fn stop(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.stop_now.store(true, Ordering::SeqCst);
    }
}

impl Drop for Speaker {
    fn drop(&mut self) {
        self.stop();
        self.tx.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Two soft rising notes (~0.2 s) at `rate` Hz, faded in and out so they
/// don't click.
fn chime(rate: u32) -> Vec<f32> {
    let rate = rate as f32;
    let mut pcm = Vec::new();
    for (freq, secs) in [(880.0_f32, 0.08_f32), (1318.5, 0.12)] {
        let n = (rate * secs) as usize;
        let fade = (rate * 0.01) as usize;
        for i in 0..n {
            let edge = i.min(n - 1 - i).min(fade) as f32 / fade as f32;
            let t = i as f32 / rate;
            pcm.push(0.2 * edge * (2.0 * std::f32::consts::PI * freq * t).sin());
        }
    }
    pcm
}

/// Phonon, and the name to ask it for `voice` by.
pub(crate) fn load_phonon(
    model_dir: &Path,
    voice: Option<(String, PathBuf)>,
) -> Result<(Synth, Option<String>), String> {
    let mut synth = load(model_dir)?;
    let Some((name, path)) = voice else {
        return Ok((synth, None));
    };
    synth
        .add_voice_file(&name, &path)
        .map_err(|e| format!("cannot load the voice {name}: {e}"))?;
    Ok((synth, Some(name)))
}

fn load(dir: &Path) -> Result<Synth, String> {
    let checkpoint = Checkpoint::resolve(
        dir,
        ResolveOptions {
            quant: Quant::Q4k,
            weights: None,
        },
    )
    .map_err(|e| format!("cannot load the Phonon voice in {}: {e}", dir.display()))?;
    let mut synth = checkpoint
        .builder(Lang::En)
        .device(DeviceKind::Cpu)
        .build()
        .map_err(|e| format!("cannot start the Phonon voice: {e}"))?;
    checkpoint.register_voices(&mut synth);
    Ok(synth)
}

/// The engine as the speech thread holds it.
enum Voice {
    Phonon { synth: Synth, voice: Option<String> },
    Cloud(Box<Cloud>),
}

struct Cloud {
    api: ElevenLabs,
    voice_id: String,
    rt: tokio::runtime::Runtime,
    /// Sentences in order; the first [`CLOUD_AHEAD`] are being fetched.
    jobs: VecDeque<Job>,
    /// The last sentence queued, sent along for continuity.
    previous: Option<(u64, String)>,
    /// A failure was reported; quiet until a sentence plays again.
    failed: bool,
}

struct Job {
    generation: u64,
    text: String,
    previous: Option<String>,
    fetch: Option<Fetch>,
}

struct Fetch {
    rx: mpsc::Receiver<Result<Vec<f32>, String>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Fetch {
    fn drop(&mut self) {
        self.task.abort();
    }
}

enum Pumped {
    Nothing,
    Played,
    Failed(String),
}

impl Cloud {
    fn queue(&mut self, generation: u64, text: String) {
        let previous = match &self.previous {
            Some((g, p)) if *g == generation => Some(p.clone()),
            _ => None,
        };
        self.previous = Some((generation, text.clone()));
        self.jobs.push_back(Job {
            generation,
            text,
            previous,
            fetch: None,
        });
    }

    /// Drop sentences from replies that were stopped.
    fn forget_before(&mut self, generation: u64) {
        self.jobs.retain(|j| j.generation == generation);
    }

    fn busy(&self) -> bool {
        !self.jobs.is_empty()
    }

    /// Start the next fetches, and move arrived audio to the player.
    fn pump(&mut self, player: &Player) -> Pumped {
        for job in self.jobs.iter_mut().take(CLOUD_AHEAD) {
            if job.fetch.is_none() {
                let (tx, rx) = mpsc::channel();
                let api = self.api.clone();
                let voice = self.voice_id.clone();
                let (text, previous) = (job.text.clone(), job.previous.clone());
                let task = self.rt.spawn(async move {
                    let sent = api
                        .stream(&voice, &text, previous.as_deref(), |pcm| {
                            tx.send(Ok(pcm)).is_ok()
                        })
                        .await;
                    if let Err(e) = sent {
                        let _ = tx.send(Err(e));
                    }
                });
                job.fetch = Some(Fetch { rx, task });
            }
        }
        let mut played = false;
        while let Some(job) = self.jobs.front() {
            let Some(fetch) = &job.fetch else { break };
            match fetch.rx.try_recv() {
                Ok(Ok(pcm)) => {
                    player.play(&pcm);
                    played = true;
                }
                Ok(Err(e)) => {
                    // The rest of this reply would fail the same way.
                    let generation = job.generation;
                    self.jobs.retain(|j| j.generation != generation);
                    if self.failed {
                        return Pumped::Nothing;
                    }
                    self.failed = true;
                    return Pumped::Failed(e);
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.jobs.pop_front();
                }
            }
        }
        if played {
            self.failed = false;
            Pumped::Played
        } else {
            Pumped::Nothing
        }
    }
}

fn run(
    mut engine: Voice,
    rate: u32,
    player: Player,
    rx: mpsc::Receiver<Cmd>,
    generation: &AtomicU64,
    stop_now: &AtomicBool,
    events: impl Fn(SpeakerEvent),
) {
    let mut speaking = false;
    let mut idle_since: Option<Instant> = None;
    let started = |speaking: &mut bool, idle_since: &mut Option<Instant>| {
        if !*speaking {
            *speaking = true;
            events(SpeakerEvent::Speaking);
        }
        *idle_since = None;
    };
    loop {
        if stop_now.swap(false, Ordering::SeqCst) {
            player.stop();
        }
        if let Voice::Cloud(cloud) = &mut engine {
            cloud.forget_before(generation.load(Ordering::SeqCst));
        }
        // Waiting on the network: look in often for arrived audio.
        let wait = match &engine {
            Voice::Cloud(c) if c.busy() => Duration::from_millis(10),
            _ => Duration::from_millis(40),
        };
        match rx.recv_timeout(wait) {
            Ok(Cmd::Say {
                generation: g,
                text,
            }) => {
                if g != generation.load(Ordering::SeqCst) {
                    continue;
                }
                match &mut engine {
                    Voice::Cloud(cloud) => cloud.queue(g, text),
                    Voice::Phonon { synth, voice } => {
                        let opts = SpeechOptions {
                            voice: voice.clone(),
                            ..SpeechOptions::default()
                        };
                        let stream = match synth.stream_with(&text, &opts) {
                            Ok(s) => s,
                            Err(e) => {
                                tracing::warn!(target: "voice", "speech synthesis failed: {e}");
                                continue;
                            }
                        };
                        for chunk in stream {
                            if g != generation.load(Ordering::SeqCst) {
                                break;
                            }
                            match chunk {
                                Ok(pcm) if !pcm.is_empty() => {
                                    started(&mut speaking, &mut idle_since);
                                    player.play(&pcm);
                                }
                                Ok(_) => {}
                                Err(e) => {
                                    tracing::warn!(target: "voice", "speech synthesis failed: {e}");
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            Ok(Cmd::Voice(next)) => match (&mut engine, next) {
                (Voice::Phonon { synth, voice }, VoiceChoice::Phonon(next)) => {
                    *voice = match next {
                        Some((name, path)) => match synth.add_voice_file(&name, &path) {
                            Ok(()) => Some(name),
                            Err(e) => {
                                tracing::warn!(target: "voice", "cannot load the voice {name}: {e}");
                                voice.take()
                            }
                        },
                        None => None,
                    };
                }
                (Voice::Cloud(cloud), VoiceChoice::ElevenLabs(id)) => cloud.voice_id = id,
                _ => {}
            },
            Ok(Cmd::Chime) => player.play(&chime(rate)),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                player.stop();
                return;
            }
        }
        let pending = match &mut engine {
            Voice::Cloud(cloud) => {
                match cloud.pump(&player) {
                    Pumped::Played => started(&mut speaking, &mut idle_since),
                    Pumped::Failed(why) => events(SpeakerEvent::Failed(why)),
                    Pumped::Nothing => {}
                }
                cloud.busy()
            }
            Voice::Phonon { .. } => false,
        };
        if speaking && player.is_idle() && !pending {
            let since = *idle_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= ECHO_TAIL {
                speaking = false;
                idle_since = None;
                events(SpeakerEvent::Done);
            }
        }
    }
}
