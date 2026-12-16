//! Echo cancellation: what the speakers play is taken out of what the
//! microphone hears, so the wake word said over a reply isn't drowned by
//! the reply itself (on a laptop the speakers are louder at the microphone
//! than the person speaking).
//!
//! The player reports every sample it hands the speakers, and when it will
//! sound, through an [`EchoTap`]. One thread sits between the microphone
//! and the listener: before each piece of microphone audio it feeds the
//! played audio that has sounded by then to WebRTC's echo canceller (AEC3,
//! ported to Rust as `sonora`), then runs the microphone audio through it
//! and passes the result on. It never waits on whisper, so the two streams
//! stay in step.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rocinante_llama::whisper::SAMPLE_RATE;
use sonora::config::{EchoCanceller, EchoCanceller3Config};
use sonora::{AudioProcessing, Config, StreamConfig};

use crate::resample::Resampler;

/// 10 ms at 16 kHz: the canceller works in frames of this size.
const FRAME: usize = SAMPLE_RATE as usize / 100;

/// From a sample being played to it being heard and processed: the
/// output's and input's buffers. A hint: AEC3 finds the real delay.
const DELAY_HINT_MS: i32 = 40;

/// No played audio for this long (a Linux player between replies writes
/// nothing): feed the canceller silence instead.
const IDLE: Duration = Duration::from_millis(200);

/// Audio handed to the speakers.
struct Played {
    samples: Vec<f32>,
    rate: u32,
    /// When its first sample sounds.
    at: Instant,
}

/// Where the speakers report what they play. Cheap to clone; sends nothing
/// once the listener has stopped.
#[derive(Clone)]
pub struct EchoTap {
    tx: Sender<Played>,
}

impl EchoTap {
    /// `samples` (mono, at `rate`) start sounding at `at`.
    pub fn played(&self, samples: Vec<f32>, rate: u32, at: Instant) {
        let _ = self.tx.send(Played { samples, rate, at });
    }
}

/// Start the echo thread: 16 kHz mono microphone audio from `heard`,
/// cleaned audio to `out`. It ends when `heard` disconnects (and drops
/// `out`, so the listener sees the microphone stop) or `stop` is set.
pub(crate) fn start(
    heard: Receiver<Vec<f32>>,
    out: Sender<Vec<f32>>,
    stop: Arc<AtomicBool>,
) -> Result<(EchoTap, JoinHandle<()>), String> {
    let (tx, played) = mpsc::channel();
    let thread = std::thread::Builder::new()
        .name("rocinante-echo".into())
        .spawn(move || {
            let mut canceller = Canceller::new();
            let mut dump = Dump::from_env();
            loop {
                let chunk = match heard.recv_timeout(Duration::from_millis(200)) {
                    Ok(chunk) => chunk,
                    Err(RecvTimeoutError::Timeout) if !stop.load(Ordering::Relaxed) => continue,
                    Err(_) => return,
                };
                while let Ok(p) = played.try_recv() {
                    canceller.queue_played(p);
                }
                let clean = canceller.process(&chunk, Instant::now());
                if let Some(d) = &mut dump {
                    d.write(&chunk, &clean, &canceller.rendered_audio);
                }
                canceller.rendered_audio.clear();
                if !clean.is_empty() && out.send(clean).is_err() {
                    return;
                }
            }
        })
        .map_err(|e| format!("cannot start the echo thread: {e}"))?;
    Ok((EchoTap { tx }, thread))
}

/// AEC3's tuning. WebRTC's defaults are made for calls, where a little
/// of the far end left in is worse than clipping the near end; here the
/// near end is the person saying the wake word over the reply, and whisper
/// copes with a little echo. So the suppressor stays transparent where the
/// echo is weak against the speech, and switches to its near-end tuning
/// sooner. On a MacBook's own speakers and microphone (the `tuning` test
/// over a real recording) this kept the spoken word in 10 of 12 cases
/// instead of 8, for 1 dB less echo removed (20 instead of 21).
fn tuning() -> EchoCanceller3Config {
    let mut c = EchoCanceller3Config::default();
    let s = &mut c.suppressor;
    s.normal_tuning = s.nearend_tuning.clone();
    s.dominant_nearend_detection.snr_threshold = 10.0;
    s.dominant_nearend_detection.trigger_threshold = 6;
    s.dominant_nearend_detection.enr_threshold = 0.5;
    for t in [&mut s.normal_tuning, &mut s.nearend_tuning] {
        t.mask_lf.enr_transparent = 2.0;
        t.mask_lf.enr_suppress = 3.0;
        t.mask_hf.enr_transparent = 0.5;
        t.mask_hf.enr_suppress = 1.0;
    }
    c
}

/// The canceller and the audio waiting to go into it.
struct Canceller {
    apm: AudioProcessing,
    /// Played audio not yet sounding.
    waiting: VecDeque<Played>,
    /// Played audio at 16 kHz, not yet a whole frame.
    render: Vec<f32>,
    resampler: Option<(u32, Resampler)>,
    /// Microphone audio, not yet a whole frame.
    capture: Vec<f32>,
    /// When played audio last went in.
    last_played: Option<Instant>,
    /// Played audio (not silence) went in since the last report.
    echoing: bool,
    last_report: Instant,
    /// Played audio given to the canceller since the last call, kept only
    /// for [`Dump`].
    rendered_audio: Vec<f32>,
    keep_rendered: bool,
}

impl Canceller {
    fn new() -> Self {
        Self::with_tuning(tuning())
    }

    fn with_tuning(aec3: EchoCanceller3Config) -> Self {
        let stream = StreamConfig::new(SAMPLE_RATE, 1);
        let config = Config {
            echo_canceller: Some(EchoCanceller::default()),
            ..Default::default()
        };
        Self {
            apm: AudioProcessing::builder()
                .config(config)
                .echo_canceller3_config(aec3)
                .capture_config(stream)
                .render_config(stream)
                .build(),
            waiting: VecDeque::new(),
            render: Vec::new(),
            resampler: None,
            capture: Vec::new(),
            last_played: None,
            echoing: false,
            last_report: Instant::now(),
            rendered_audio: Vec::new(),
            keep_rendered: std::env::var_os(DUMP_ENV).is_some(),
        }
    }

    fn queue_played(&mut self, p: Played) {
        self.waiting.push_back(p);
    }

    /// Feed the played audio that has sounded by `now`, then clean `heard`
    /// (whole frames only; the rest waits for the next call).
    fn process(&mut self, heard: &[f32], now: Instant) -> Vec<f32> {
        while self.waiting.front().is_some_and(|p| p.at <= now) {
            let p = self.waiting.pop_front().expect("front");
            self.echoing |= p.samples.iter().any(|&s| s != 0.0);
            self.add_render(&p.samples, p.rate);
            self.last_played = Some(now);
        }
        while self.render.len() >= FRAME {
            let frame: Vec<f32> = self.render.drain(..FRAME).collect();
            self.render_frame(&frame);
        }
        let idle = self
            .last_played
            .is_none_or(|t| now.duration_since(t) >= IDLE);
        self.capture.extend_from_slice(heard);
        let whole = self.capture.len() / FRAME * FRAME;
        let mut out = Vec::with_capacity(whole);
        let mut frame = vec![0.0; FRAME];
        for input in self
            .capture
            .drain(..whole)
            .collect::<Vec<_>>()
            .chunks(FRAME)
        {
            if idle {
                self.render_frame(&[0.0; FRAME]);
            }
            let _ = self.apm.set_stream_delay_ms(DELAY_HINT_MS);
            if self
                .apm
                .process_capture_f32(&[input], &mut [&mut frame])
                .is_err()
            {
                frame.copy_from_slice(input);
            }
            // Pure digital silence stays silence: the listener reads it as
            // a muted microphone.
            if input.iter().all(|&s| s == 0.0) {
                out.extend_from_slice(input);
            } else {
                out.extend_from_slice(&frame);
            }
        }
        self.report(now);
        out
    }

    fn add_render(&mut self, samples: &[f32], rate: u32) {
        if rate == SAMPLE_RATE {
            self.render.extend_from_slice(samples);
            return;
        }
        if self.resampler.as_ref().is_none_or(|(r, _)| *r != rate) {
            self.resampler = Some((rate, Resampler::new(rate, SAMPLE_RATE)));
        }
        let (_, resampler) = self.resampler.as_mut().expect("set above");
        resampler.process(samples, &mut self.render);
    }

    fn render_frame(&mut self, frame: &[f32]) {
        if self.keep_rendered {
            self.rendered_audio.extend_from_slice(frame);
        }
        let mut sink = [0.0; FRAME];
        let _ = self.apm.process_render_f32(&[frame], &mut [&mut sink]);
    }

    /// While a reply plays, how well the echo comes out (voice=debug).
    fn report(&mut self, now: Instant) {
        if !self.echoing || now.duration_since(self.last_report) < Duration::from_secs(3) {
            return;
        }
        self.echoing = false;
        self.last_report = now;
        let s = self.apm.statistics();
        tracing::debug!(
            target: "voice",
            erle_db = ?s.echo_return_loss_enhancement.map(|v| v.round()),
            delay_ms = ?s.delay_median_ms,
            divergent = ?s.divergent_filter_fraction,
            "echo cancellation"
        );
    }
}

/// `ROCINANTE_ECHO_DUMP=<dir>`: write what the microphone heard, what the
/// canceller made of it, and the played audio it was given, as raw 16 kHz
/// mono f32 files (`heard.f32`, `clean.f32`, `played.f32`), for tuning.
const DUMP_ENV: &str = "ROCINANTE_ECHO_DUMP";

struct Dump {
    heard: std::fs::File,
    clean: std::fs::File,
    played: std::fs::File,
}

impl Dump {
    fn from_env() -> Option<Self> {
        let dir = std::path::PathBuf::from(std::env::var_os(DUMP_ENV)?);
        let open = |name: &str| std::fs::File::create(dir.join(name)).ok();
        Some(Self {
            heard: open("heard.f32")?,
            clean: open("clean.f32")?,
            played: open("played.f32")?,
        })
    }

    fn write(&mut self, heard: &[f32], clean: &[f32], played: &[f32]) {
        use std::io::Write;
        let bytes = |x: &[f32]| x.iter().flat_map(|s| s.to_le_bytes()).collect::<Vec<u8>>();
        let _ = self.heard.write_all(&bytes(heard));
        let _ = self.clean.write_all(&bytes(clean));
        let _ = self.played.write_all(&bytes(played));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rms(x: &[f32]) -> f32 {
        (x.iter().map(|s| s * s).sum::<f32>() / x.len().max(1) as f32).sqrt()
    }

    /// Speech-like test signal: a few tones with a wobbling envelope.
    fn far_end(n: usize, seed: u32) -> Vec<f32> {
        let mut x = seed.wrapping_mul(2_654_435_761) | 1;
        (0..n)
            .map(|i| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                let t = i as f32 / SAMPLE_RATE as f32;
                let noise = (x as f32 / u32::MAX as f32 - 0.5) * 0.2;
                let env = 0.5 + 0.5 * (t * 3.1).sin().abs();
                env * (0.3 * (t * 2.0 * std::f32::consts::PI * 220.0).sin()
                    + 0.2 * (t * 2.0 * std::f32::consts::PI * 570.0).sin()
                    + noise)
            })
            .collect()
    }

    /// The microphone hears the speakers 30 ms late, a bit quieter: after a
    /// few seconds to converge, the echo is mostly gone.
    #[test]
    fn played_audio_is_taken_out_of_what_is_heard() {
        let secs = 8;
        let n = SAMPLE_RATE as usize * secs;
        let played = far_end(n, 7);
        let lag = SAMPLE_RATE as usize * 30 / 1000;
        let heard: Vec<f32> = (0..n)
            .map(|i| if i >= lag { played[i - lag] * 0.6 } else { 0.0 })
            .collect();
        let mut c = Canceller::new();
        let t0 = Instant::now();
        let mut out = Vec::new();
        // 10 ms chunks, played audio delivered as it sounds.
        for (k, (p, h)) in played.chunks(FRAME).zip(heard.chunks(FRAME)).enumerate() {
            let at = t0 + Duration::from_millis(10 * k as u64);
            c.queue_played(Played {
                samples: p.to_vec(),
                rate: SAMPLE_RATE,
                at,
            });
            out.extend(c.process(h, at));
        }
        let tail = n - SAMPLE_RATE as usize * 2;
        let before = rms(&heard[tail..]);
        let after = rms(&out[tail..]);
        let erle = 20.0 * (before / after.max(1e-9)).log10();
        // The tuning leaves a little echo in to keep the person's words
        // (about 15 dB here; 20 dB live on a MacBook).
        assert!(erle > 12.0, "echo reduced by only {erle:.1} dB");
    }

    /// With nothing played, speech passes through, and a muted microphone
    /// stays exactly silent.
    #[test]
    fn without_playback_speech_passes_and_silence_stays_silent() {
        let mut c = Canceller::new();
        let t0 = Instant::now();
        let speech = far_end(SAMPLE_RATE as usize * 3, 3);
        let mut out = Vec::new();
        for (k, h) in speech.chunks(FRAME).enumerate() {
            out.extend(c.process(h, t0 + Duration::from_millis(10 * k as u64)));
        }
        let tail = SAMPLE_RATE as usize;
        let kept = rms(&out[tail..]) / rms(&speech[tail..]);
        assert!(kept > 0.7, "speech kept at only {kept:.2}");
        let silent = c.process(&[0.0; FRAME * 5], t0 + Duration::from_secs(4));
        assert!(silent.iter().all(|&s| s == 0.0));
    }

    /// Tuning against a real room: `ROCINANTE_ECHO_DUMP` recordings
    /// (`heard.f32`, `played.f32`) replayed through each tuning. For each
    /// `ECHO_TUNE_AT` second (when a wake word was said over a reply),
    /// whisper transcribes the cleaned clip; the echo left elsewhere is
    /// measured too.
    ///
    ///   ECHO_TUNE_DIR=… ECHO_TUNE_AT=12.5,40.1 cargo test --release -p \
    ///     rocinante-voice --lib tuning -- --ignored --nocapture
    #[test]
    #[ignore = "needs a recording and the /talk models"]
    fn tuning() {
        use rocinante_llama::whisper::Whisper;
        let dir = std::path::PathBuf::from(std::env::var("ECHO_TUNE_DIR").unwrap());
        let load = |name: &str| -> Vec<f32> {
            std::fs::read(dir.join(name))
                .unwrap()
                .chunks_exact(4)
                .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                .collect()
        };
        let (heard, played) = (load("heard.f32"), load("played.f32"));
        let at: Vec<f32> = std::env::var("ECHO_TUNE_AT")
            .unwrap()
            .split(',')
            .map(|t| t.trim().parse().unwrap())
            .collect();
        let models = crate::models::dir().unwrap();
        let mut whisper = Whisper::load(
            &models.join(crate::models::SttModel::Base.file().file),
            true,
        )
        .unwrap();
        let prompt = crate::prompt_for(None, Some("Nkoyo"));
        let wake = rocinante_core::wake::WakeWord::new("Nkoyo", &[]).unwrap();
        let n = heard.len().min(played.len()) / FRAME * FRAME;
        for (name, cfg) in variants() {
            let mut c = Canceller::with_tuning(cfg);
            let t0 = Instant::now();
            let mut out = Vec::with_capacity(n);
            for (h, p) in heard[..n].chunks(FRAME).zip(played[..n].chunks(FRAME)) {
                c.queue_played(Played {
                    samples: p.to_vec(),
                    rate: SAMPLE_RATE,
                    at: t0,
                });
                out.extend(c.process(h, t0));
            }
            // Echo left: where something played, away from the spoken words.
            let near_word = |i: usize| {
                at.iter()
                    .any(|&t| (i as f32 / SAMPLE_RATE as f32 - t).abs() < 3.0)
            };
            let (mut e_in, mut e_out, mut m) = (0.0f64, 0.0f64, 0usize);
            for i in (0..n).step_by(FRAME) {
                let p = rms(&played[i..i + FRAME]);
                if p > 0.01 && !near_word(i) {
                    e_in += f64::from(rms(&heard[i..i + FRAME])).powi(2);
                    e_out += f64::from(rms(&out[i..i + FRAME])).powi(2);
                    m += 1;
                }
            }
            let left = 10.0 * (e_out / e_in.max(1e-12)).log10();
            println!("{name}: echo {left:.1} dB over {m} frames");
            let mut hits = 0;
            for &t in &at {
                let a = ((t - 0.5) * SAMPLE_RATE as f32) as usize;
                let b = (a + 2 * SAMPLE_RATE as usize).min(out.len());
                let clip = &out[a..b];
                let text = whisper.transcribe(clip, 0, Some(&prompt)).unwrap().text;
                let hit = wake.find_over_reply(&text, "").is_some();
                hits += usize::from(hit);
                println!("   {t:7.1}s {} {text}", if hit { "✓" } else { "✗" });
            }
            // False alarms: two-second clips of echo alone, every second, as
            // the listener takes them (the reply's words unknown: worst case).
            let (mut clips, mut texts, mut false_alarms) = (0, 0, Vec::new());
            let step = SAMPLE_RATE as usize;
            let mut i = 0;
            while i + 2 * step <= n {
                let echo_only = !near_word(i)
                    && !near_word(i + 2 * step)
                    && rms(&played[i..i + 2 * step]) > 0.01;
                if echo_only {
                    clips += 1;
                    let text = whisper
                        .transcribe(&out[i..i + 2 * step], 0, Some(&prompt))
                        .unwrap()
                        .text;
                    if let Some(t) = crate::filter::clean(&text) {
                        texts += 1;
                        if wake.find_over_reply(&t, "").is_some() {
                            false_alarms.push(t);
                        }
                    }
                }
                i += step;
            }
            println!(
                "   heard {hits}/{} words; echo alone: {clips} clips, {texts} with words, \
                 false alarms {false_alarms:?}",
                at.len()
            );
        }
    }

    /// Tunings to compare in [`tuning`].
    fn variants() -> Vec<(&'static str, EchoCanceller3Config)> {
        let default = EchoCanceller3Config::default();
        let mut a = EchoCanceller3Config::default();
        a.suppressor.normal_tuning = a.suppressor.nearend_tuning.clone();
        let mut b = a.clone();
        b.suppressor.dominant_nearend_detection.snr_threshold = 10.0;
        b.suppressor.dominant_nearend_detection.trigger_threshold = 6;
        b.suppressor.dominant_nearend_detection.enr_threshold = 0.5;
        let mut c = b.clone();
        for t in [
            &mut c.suppressor.normal_tuning,
            &mut c.suppressor.nearend_tuning,
        ] {
            t.mask_lf.enr_transparent = 2.0;
            t.mask_lf.enr_suppress = 3.0;
            t.mask_hf.enr_transparent = 0.5;
            t.mask_hf.enr_suppress = 1.0;
        }
        vec![
            ("webrtc default", default),
            ("normal=nearend", a),
            ("+ eager nearend", b),
            ("+ transparent (in use)", c),
        ]
    }

    /// Played audio waits until it sounds, and other rates are resampled.
    #[test]
    fn played_audio_goes_in_when_it_sounds() {
        let mut c = Canceller::new();
        let t0 = Instant::now();
        c.queue_played(Played {
            samples: vec![0.1; 4_800], // 100 ms at 48 kHz
            rate: 48_000,
            at: t0 + Duration::from_millis(50),
        });
        c.process(&[0.0; FRAME], t0);
        assert_eq!(c.waiting.len(), 1, "not yet");
        c.process(&[0.0; FRAME], t0 + Duration::from_millis(60));
        assert!(c.waiting.is_empty());
        assert!(c.last_played.is_some());
    }
}
