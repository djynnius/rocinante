//! The listening loop: microphone → voice activity → utterances → whisper →
//! text. One worker thread runs both models; the microphone feeds it over a
//! channel, so audio keeps buffering while a sentence is transcribed.
//!
//! While a reply is read aloud the listener can watch for the wake word
//! instead ([`Listener::set_interrupting`]): the microphone also hears the
//! reply, so there are no pauses to cut utterances at. It transcribes the
//! last two seconds once a second, whenever there is speech, and reports
//! the text as [`ListenerEvent::HeardOverReply`] for the caller to search.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use rocinante_llama::whisper::{SAMPLE_RATE, Vad, Whisper};

use crate::capture::{self, Capture};
use crate::detect::Mic;
use crate::echo::{self, EchoTap};
use crate::endpoint::{EndpointConfig, Endpointer, Step, WINDOW};
use crate::filter;

pub struct ListenerOptions {
    /// The whisper.cpp model file.
    pub model: PathBuf,
    /// The Silero voice-activity model file.
    pub vad: PathBuf,
    /// Spelling hints for whisper (the speaker's name, "Rocinante").
    pub prompt: String,
    /// Quiet that ends an utterance, in milliseconds.
    pub pause_ms: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ListenerEvent {
    /// Speech started.
    Hearing,
    /// Speech ended; whisper is transcribing it.
    Transcribing,
    /// What was said.
    Heard(String),
    /// Words heard while interrupting (a reply playing): a two-second clip,
    /// usually the reply's own echo; the caller looks for the wake word.
    HeardOverReply(String),
    /// Something speech-like that held no words (a cough, a door).
    Ignored,
    /// Seconds of pure digital silence: the microphone is muted, or (macOS)
    /// the terminal has no microphone permission.
    Muted,
    /// Listening stopped for good.
    Failed(String),
}

/// A running listener. Dropping it stops the microphone and the worker.
pub struct Listener {
    stop: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    interrupting: Arc<AtomicBool>,
    prompt: Arc<Mutex<String>>,
    capture: Option<Capture>,
    echo: EchoTap,
    echo_thread: Option<JoinHandle<()>>,
    worker: Option<JoinHandle<()>>,
}

/// Exactly-zero audio for this long means the input is muted, not quiet:
/// a real microphone always has some noise.
const MUTED_AFTER: usize = SAMPLE_RATE as usize * 3;

/// While interrupting: the clip transcribed, and how often. The clips
/// overlap, so a short word is whole in at least one of them.
const CLIP: usize = SAMPLE_RATE as usize * 2;
const CLIP_EVERY: usize = SAMPLE_RATE as usize;

/// Voice-activity probability that counts as speech in a clip.
const CLIP_SPEECH: f32 = 0.5;

impl Listener {
    /// Load both models and open the microphone. Blocking (the models take
    /// a fraction of a second; the very first run on a Mac also compiles
    /// GPU shaders) — call it from a blocking thread. `events` is called
    /// from the worker thread.
    pub fn start(
        mic: &Mic,
        opts: ListenerOptions,
        events: impl Fn(ListenerEvent) + Send + 'static,
    ) -> Result<Self, String> {
        let (tx, rx) = mpsc::channel::<Vec<f32>>();
        let models = load(&opts)?;
        let capture = capture::start(mic, tx)?;
        Self::run(models, opts, rx, Some(capture), events)
    }

    /// Where the speakers report what they play, so it is taken out of
    /// what the microphone hears (see [`crate::Speaker::start`]).
    pub fn echo_tap(&self) -> EchoTap {
        self.echo.clone()
    }

    /// Listen to `audio` (16 kHz mono chunks) instead of a microphone: for
    /// tests and file input. Ends with `Failed` when the sender is dropped.
    pub fn start_with_audio(
        opts: ListenerOptions,
        audio: mpsc::Receiver<Vec<f32>>,
        events: impl Fn(ListenerEvent) + Send + 'static,
    ) -> Result<Self, String> {
        let models = load(&opts)?;
        Self::run(models, opts, audio, None, events)
    }

    /// The microphone (`heard`) goes through the echo thread, which takes
    /// out what the speakers played, then to the listening worker.
    fn run(
        (vad, whisper): (Vad, Whisper),
        opts: ListenerOptions,
        heard: mpsc::Receiver<Vec<f32>>,
        capture: Option<Capture>,
        events: impl Fn(ListenerEvent) + Send + 'static,
    ) -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let (clean_tx, rx) = mpsc::channel::<Vec<f32>>();
        let (echo, echo_thread) = echo::start(heard, clean_tx, stop.clone())?;
        let paused = Arc::new(AtomicBool::new(false));
        let interrupting = Arc::new(AtomicBool::new(false));
        let prompt = Arc::new(Mutex::new(opts.prompt));
        let worker = {
            let (stop, paused, interrupting, prompt) = (
                stop.clone(),
                paused.clone(),
                interrupting.clone(),
                prompt.clone(),
            );
            let cfg = EndpointConfig::default().with_pause_ms(opts.pause_ms);
            std::thread::Builder::new()
                .name("rocinante-listen".into())
                .spawn(move || {
                    Worker {
                        vad,
                        whisper,
                        endpointer: Endpointer::new(cfg),
                        prompt,
                        events: Box::new(events),
                    }
                    .run(rx, &stop, &paused, &interrupting)
                })
                .map_err(|e| format!("cannot start the listening thread: {e}"))?
        };
        Ok(Self {
            stop,
            paused,
            interrupting,
            prompt,
            capture,
            echo,
            echo_thread: Some(echo_thread),
            worker: Some(worker),
        })
    }

    /// Ignore the microphone (true) or listen again (false).
    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Relaxed);
    }

    /// Watch for the wake word over a reply being read aloud (true), or go
    /// back to cutting utterances at pauses (false). Either way, what was
    /// heard before the switch is dropped (it was the reply's echo).
    pub fn set_interrupting(&self, on: bool) {
        self.interrupting.store(on, Ordering::Relaxed);
    }

    /// Change whisper's spelling hints (e.g. a new speaker name).
    pub fn set_prompt(&self, prompt: String) {
        *self.prompt.lock().unwrap() = prompt;
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Stops the microphone, which ends the echo thread, which
        // disconnects the worker's channel.
        drop(self.capture.take());
        if let Some(echo) = self.echo_thread.take() {
            let _ = echo.join();
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn load(opts: &ListenerOptions) -> Result<(Vad, Whisper), String> {
    Ok((Vad::load(&opts.vad)?, Whisper::load(&opts.model, true)?))
}

struct Worker {
    vad: Vad,
    whisper: Whisper,
    endpointer: Endpointer,
    prompt: Arc<Mutex<String>>,
    events: Box<dyn Fn(ListenerEvent) + Send>,
}

impl Worker {
    fn run(
        mut self,
        rx: mpsc::Receiver<Vec<f32>>,
        stop: &AtomicBool,
        paused: &AtomicBool,
        interrupting: &AtomicBool,
    ) {
        let mut pending: Vec<f32> = Vec::new();
        let mut zeros = 0usize;
        let mut mute_check_done = false;
        let mut clip = Clip::default();
        let mut was_interrupting = false;
        loop {
            let chunk = match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(chunk) => chunk,
                Err(RecvTimeoutError::Timeout) if !stop.load(Ordering::Relaxed) => continue,
                Err(RecvTimeoutError::Timeout) => return,
                Err(RecvTimeoutError::Disconnected) => {
                    if !stop.load(Ordering::Relaxed) {
                        (self.events)(ListenerEvent::Failed(
                            "the microphone stopped sending audio (unplugged, or the recorder \
                             exited)"
                                .into(),
                        ));
                    }
                    return;
                }
            };
            if stop.load(Ordering::Relaxed) {
                return;
            }
            if paused.load(Ordering::Relaxed) {
                pending.clear();
                if self.endpointer.is_speaking() {
                    self.endpointer.reset();
                    self.vad.reset();
                }
                continue;
            }
            // Switching modes drops what was heard so far: the reply's echo.
            let now_interrupting = interrupting.load(Ordering::Relaxed);
            if now_interrupting != was_interrupting {
                was_interrupting = now_interrupting;
                pending.clear();
                clip = Clip::default();
                self.endpointer.reset();
                self.vad.reset();
            }
            if now_interrupting {
                if let Err(e) = self.interrupt_step(&chunk, &rx, &mut clip) {
                    (self.events)(ListenerEvent::Failed(e));
                    return;
                }
                continue;
            }
            if !mute_check_done {
                if chunk.iter().all(|&s| s == 0.0) {
                    zeros += chunk.len();
                    if zeros >= MUTED_AFTER {
                        (self.events)(ListenerEvent::Muted);
                        mute_check_done = true;
                    }
                } else {
                    mute_check_done = true;
                }
            }
            pending.extend_from_slice(&chunk);
            let usable = pending.len() / WINDOW * WINDOW;
            if usable == 0 {
                continue;
            }
            let windows: Vec<f32> = pending.drain(..usable).collect();
            let probs = match self.vad.probs(&windows) {
                Ok(p) => p,
                Err(e) => {
                    (self.events)(ListenerEvent::Failed(e));
                    return;
                }
            };
            for (window, prob) in windows.chunks(WINDOW).zip(probs) {
                match self.endpointer.push(window, prob) {
                    Step::Nothing => {}
                    Step::Started => (self.events)(ListenerEvent::Hearing),
                    Step::Discarded => {
                        self.vad.reset();
                        (self.events)(ListenerEvent::Ignored);
                    }
                    Step::Utterance { samples, .. } => {
                        self.vad.reset();
                        (self.events)(ListenerEvent::Transcribing);
                        let heard = self.transcribe(&samples);
                        (self.events)(heard);
                    }
                }
            }
        }
    }

    /// One chunk while interrupting: keep the last two seconds and, once a
    /// second, transcribe them when they hold speech.
    fn interrupt_step(
        &mut self,
        chunk: &[f32],
        rx: &mpsc::Receiver<Vec<f32>>,
        clip: &mut Clip,
    ) -> Result<(), String> {
        clip.push(chunk);
        let usable = clip.unscored.len() / WINDOW * WINDOW;
        if usable > 0 {
            let windows: Vec<f32> = clip.unscored.drain(..usable).collect();
            let probs = self.vad.probs(&windows)?;
            if probs.iter().any(|&p| p >= CLIP_SPEECH) {
                clip.speech_at = clip.seen;
            }
        }
        if clip.since_check < CLIP_EVERY {
            return Ok(());
        }
        clip.since_check = 0;
        // Speech within the clip's span, else nothing to look at.
        if clip.seen.saturating_sub(clip.speech_at) > CLIP || clip.speech_at == 0 {
            return Ok(());
        }
        // The same hints as when listening: they name the wake word, which
        // whisper spells far better with them ("And Koyo" for "Nkoyo", not
        // "And Coleo"). When it can't make out the audio it may write the
        // hints back ("Hi Rocinante."), which is harmless: "Rocinante"
        // never interrupts a reply.
        let prompt = self.prompt.lock().unwrap().clone();
        let samples: Vec<f32> = clip.recent.iter().copied().collect();
        match self.whisper.transcribe(&samples, 0, Some(&prompt)) {
            Ok(t) => {
                if let Some(text) = filter::clean(&t.text) {
                    (self.events)(ListenerEvent::HeardOverReply(text));
                }
            }
            Err(e) => tracing::warn!(target: "voice", "transcription failed: {e}"),
        }
        // A slow machine falls behind the microphone: skip to the newest
        // audio rather than answer late.
        while let Ok(more) = rx.try_recv() {
            clip.push(&more);
        }
        clip.unscored.clear();
        Ok(())
    }

    fn transcribe(&mut self, samples: &[f32]) -> ListenerEvent {
        let prompt = self.prompt.lock().unwrap().clone();
        match self.whisper.transcribe(samples, 0, Some(&prompt)) {
            Ok(t) => match filter::clean(&t.text) {
                Some(text) => ListenerEvent::Heard(text),
                None => ListenerEvent::Ignored,
            },
            Err(e) => {
                tracing::warn!(target: "voice", "transcription failed: {e}");
                ListenerEvent::Ignored
            }
        }
    }
}

/// The audio kept while interrupting.
#[derive(Default)]
struct Clip {
    /// The last [`CLIP`] samples.
    recent: std::collections::VecDeque<f32>,
    /// Samples not yet scored by the voice-activity model.
    unscored: Vec<f32>,
    /// Samples since the last transcription.
    since_check: usize,
    /// Samples seen in all, and the count when speech was last scored.
    seen: usize,
    speech_at: usize,
}

impl Clip {
    fn push(&mut self, chunk: &[f32]) {
        self.recent.extend(chunk.iter().copied());
        let over = self.recent.len().saturating_sub(CLIP);
        self.recent.drain(..over);
        self.unscored.extend_from_slice(chunk);
        self.since_check += chunk.len();
        self.seen += chunk.len();
    }
}

/// Whisper's spelling hints for a conversation with `name`, listening for
/// the wake word `wake` (when there is one).
pub fn prompt_for(name: Option<&str>, wake: Option<&str>) -> String {
    let wake = wake.map(|w| format!("{w}, ")).unwrap_or_default();
    match name {
        Some(name) => format!("{wake}hi Rocinante, it's {name}."),
        None => format!("{wake}hi Rocinante."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_names_the_speaker_and_the_wake_word() {
        assert_eq!(
            prompt_for(Some("Donald"), None),
            "hi Rocinante, it's Donald."
        );
        assert_eq!(prompt_for(None, None), "hi Rocinante.");
        assert_eq!(prompt_for(None, Some("Roci")), "Roci, hi Rocinante.");
    }

    #[test]
    fn the_clip_keeps_the_last_two_seconds() {
        let mut clip = Clip::default();
        clip.push(&vec![0.1; CLIP]);
        clip.push(&vec![0.2; CLIP_EVERY]);
        assert_eq!(clip.recent.len(), CLIP);
        assert_eq!(clip.recent.front(), Some(&0.1), "half old, half new");
        assert_eq!(clip.recent.back(), Some(&0.2));
        assert_eq!(clip.seen, CLIP + CLIP_EVERY);
    }
}
