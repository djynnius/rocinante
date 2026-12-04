//! End to end with real models and synthetic speech (nothing is played):
//! Phonon says the wake word in one voice over a "reply" in another, the
//! mix goes through the listener as the microphone would hear it, and the
//! wake word has to come out of whisper. Also loads every catalog voice.
//!
//! Needs the `/talk` models in ~/.rocinante/voice (run `/talk` once):
//!
//!   cargo test --release -p rocinante-voice --test wake_audio -- --ignored --nocapture

use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use ptts::checkpoint::{Checkpoint, ResolveOptions};
use ptts::preprocess::Lang;
use ptts::synth::{DeviceKind, Quant, SpeechOptions, Synth};
use rocinante_voice::models::{self, SttModel};
use rocinante_voice::{Listener, ListenerEvent, ListenerOptions, prompt_for, voices};

fn dir() -> PathBuf {
    models::dir().expect("home directory")
}

fn synth() -> Synth {
    let checkpoint = Checkpoint::resolve(
        dir().join(models::PHONON_DIR),
        ResolveOptions {
            quant: Quant::Q4k,
            weights: None,
        },
    )
    .expect("Phonon checkpoint (run /talk once)");
    let mut synth = checkpoint
        .builder(Lang::En)
        .device(DeviceKind::Cpu)
        .build()
        .expect("Phonon");
    checkpoint.register_voices(&mut synth);
    synth
}

async fn voice_path(name: &str) -> PathBuf {
    let v = voices::find(name).expect("voice");
    models::fetch(&dir(), &v.file, |_, _| {})
        .await
        .expect("voice download")
}

/// `text` in `voice`, as 16 kHz mono.
fn say(synth: &Synth, voice: &str, text: &str) -> Vec<f32> {
    let opts = SpeechOptions {
        voice: Some(voice.to_string()),
        ..SpeechOptions::default()
    };
    let mut pcm = Vec::new();
    for chunk in synth.stream_with(text, &opts).expect("synthesis") {
        pcm.extend(chunk.expect("synthesis"));
    }
    to_16k(&pcm, synth.sample_rate())
}

/// Linear resampling: good enough for a test.
fn to_16k(pcm: &[f32], rate: u32) -> Vec<f32> {
    let n = pcm.len() as u64 * 16_000 / u64::from(rate);
    (0..n)
        .map(|i| {
            let x = i as f64 * f64::from(rate) / 16_000.0;
            let (j, f) = (x as usize, (x.fract()) as f32);
            let a = pcm.get(j).copied().unwrap_or(0.0);
            let b = pcm.get(j + 1).copied().unwrap_or(a);
            a + (b - a) * f
        })
        .collect()
}

fn listen(audio: Vec<f32>, interrupting: bool) -> Vec<ListenerEvent> {
    let d = dir();
    let opts = ListenerOptions {
        model: d.join(SttModel::Base.file().file),
        vad: d.join(models::VAD.file),
        prompt: prompt_for(None, Some("Roci")),
        pause_ms: 800,
    };
    let (audio_tx, audio_rx) = mpsc::channel();
    let (ev_tx, ev_rx) = mpsc::channel();
    let listener = Listener::start_with_audio(opts, audio_rx, move |e| {
        let _ = ev_tx.send(e);
    })
    .expect("listener");
    listener.set_interrupting(interrupting);
    // Real time-ish: 100 ms chunks, plus trailing silence.
    let mut audio = audio;
    audio.extend(vec![0.0005; 16_000 * 2]);
    for chunk in audio.chunks(1_600) {
        audio_tx.send(chunk.to_vec()).unwrap();
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(1500));
    drop(audio_tx);
    let mut events = Vec::new();
    while let Ok(e) = ev_rx.recv_timeout(Duration::from_secs(5)) {
        if matches!(e, ListenerEvent::Failed(_)) {
            break;
        }
        events.push(e);
    }
    drop(listener);
    events
}

fn roci() -> rocinante_core::wake::WakeWord {
    rocinante_core::wake::WakeWord::new("Roci", &[]).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the /talk models in ~/.rocinante/voice"]
async fn every_catalog_voice_loads_and_speaks() {
    let mut synth = synth();
    let mut lengths = Vec::new();
    for v in voices::VOICES {
        let path = voice_path(v.name).await;
        synth
            .add_voice_file(v.name, &path)
            .unwrap_or_else(|e| panic!("{}: {e}", v.name));
        let pcm = say(&synth, v.name, "Hello there.");
        assert!(pcm.len() > 4_000, "{} said nothing", v.name);
        lengths.push(pcm.len());
    }
    println!("{} voices spoke; lengths {:?}", lengths.len(), lengths);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the /talk models in ~/.rocinante/voice"]
async fn the_wake_word_is_heard_over_a_reply() {
    let mut synth = synth();
    for name in ["Easton", "Zoey"] {
        let path = voice_path(name).await;
        synth.add_voice_file(name, &path).unwrap();
    }
    // Plain: "Roci, what time is it?" on its own, normal listening.
    let plain = say(&synth, "Zoey", "Roci, what time is it?");
    let events = listen(plain, false);
    let heard: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            ListenerEvent::Heard(t) => Some(t.as_str()),
            _ => None,
        })
        .collect();
    println!("plain: {heard:?}");
    assert!(heard.iter().any(|t| roci().strip(t).is_some()), "{heard:?}");

    // Over a reply: the reply (Easton, quieter, as an echo) runs on; the
    // user (Zoey) says "Roci, stop" two seconds in.
    let reply = say(
        &synth,
        "Easton",
        "I looked through the project and found three places where the cache is \
         rebuilt on every request, which explains the slow start. I can move the \
         rebuild into the background and keep serving the old copy meanwhile.",
    );
    let user = say(&synth, "Zoey", "Roci, stop.");
    let mut mix: Vec<f32> = reply.iter().map(|s| s * 0.35).collect();
    let at = 16_000 * 2;
    for (i, s) in user.iter().enumerate() {
        if let Some(m) = mix.get_mut(at + i) {
            *m += s;
        }
    }
    let t0 = Instant::now();
    let events = listen(mix, true);
    let over: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            ListenerEvent::HeardOverReply(t) => Some(t.as_str()),
            _ => None,
        })
        .collect();
    println!("over the reply ({:?}): {over:#?}", t0.elapsed());
    assert!(
        !events.iter().any(|e| matches!(e, ListenerEvent::Heard(_))),
        "interrupting never sends utterances: {events:?}"
    );
    assert!(
        over.iter().any(|t| roci().find_anywhere(t).is_some()),
        "{over:?}"
    );
    // The reply's own words never pass for the wake word.
    let echo: Vec<&&str> = over
        .iter()
        .filter(|t| !t.to_lowercase().contains("stop"))
        .collect();
    assert!(
        echo.iter().all(|t| roci().find_anywhere(t).is_none()),
        "{echo:?}"
    );
}

/// How often whisper's transcript of "Roci, …" passes the wake word, across
/// the voices offered: a guide to the spellings list, not an exact science.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the /talk models in ~/.rocinante/voice"]
async fn the_wake_word_across_voices() {
    use rocinante_llama::whisper::Whisper;
    let mut synth = synth();
    let mut whisper =
        Whisper::load(&dir().join(SttModel::Base.file().file), true).expect("whisper");
    let prompt = prompt_for(None, Some("Roci"));
    let (mut woke, mut total, mut ms) = (0, 0, 0u128);
    for v in voices::VOICES {
        let path = voice_path(v.name).await;
        synth.add_voice_file(v.name, &path).unwrap();
        let audio = say(&synth, v.name, "Roci, run the tests.");
        let t0 = Instant::now();
        let text = whisper.transcribe(&audio, 0, Some(&prompt)).unwrap().text;
        ms += t0.elapsed().as_millis();
        let ok = roci().strip(&text).is_some();
        woke += usize::from(ok);
        total += 1;
        println!("{:28} {} {text}", v.name, if ok { "✓" } else { "✗" });
    }
    println!(
        "woke {woke}/{total}, {} ms per transcript",
        ms / total as u128
    );
    assert!(woke * 10 >= total * 9, "woke only {woke}/{total}");
}

/// What whisper writes for a custom wake word (`WAKE`, default "Nkoyo"),
/// said plainly and over a reply, in every voice: the spellings a custom
/// word has to survive.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the /talk models in ~/.rocinante/voice"]
async fn a_custom_wake_word_as_whisper_hears_it() {
    use rocinante_llama::whisper::Whisper;
    let word = std::env::var("WAKE").unwrap_or_else(|_| "Nkoyo".into());
    let mut synth = synth();
    let mut whisper =
        Whisper::load(&dir().join(SttModel::Base.file().file), true).expect("whisper");
    let prompt = prompt_for(None, Some(&word));
    let reply = {
        let path = voice_path("Easton").await;
        synth.add_voice_file("Easton", &path).unwrap();
        say(
            &synth,
            "Easton",
            "I looked through the project and found three places where the cache is rebuilt.",
        )
    };
    for v in voices::VOICES {
        let path = voice_path(v.name).await;
        synth.add_voice_file(v.name, &path).unwrap();
        let user = say(&synth, v.name, &format!("{word}, stop."));
        let plain = whisper.transcribe(&user, 0, Some(&prompt)).unwrap().text;
        // A two-second clip, as the listener takes it: echo, then the word.
        let mut clip: Vec<f32> = reply[16_000..48_000].iter().map(|s| s * 0.35).collect();
        for (i, s) in user.iter().enumerate() {
            if let Some(m) = clip.get_mut(12_000 + i) {
                *m += s;
            }
        }
        let over = whisper.transcribe(&clip, 0, Some(&prompt)).unwrap().text;
        println!("{:8} plain: {plain:40} over: {over}", v.name);
    }
}
