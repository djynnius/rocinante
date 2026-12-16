//! Hear `/talk`'s voice (Phonon) read some text through the speakers:
//!
//!   cargo run --release -p rocinante-voice --example speak -- "Hello, Donald."
//!
//! Downloads the Phonon files into ~/.rocinante/voice on first run. The text
//! goes through the same markdown-to-sentences step as replies do.
//! `VOICE=Maeve` reads it in a catalog voice (see `/talk voices`).

use std::sync::mpsc;
use std::time::{Duration, Instant};

use rocinante_voice::speech_text::Splitter;
use rocinante_voice::{Engine, Speaker, SpeakerEvent};
use rocinante_voice::{models, voices};

#[tokio::main]
async fn main() {
    let text = std::env::args().skip(1).collect::<Vec<_>>().join(" ");
    let text = if text.is_empty() {
        "Hi Donald. I've put the fix in main.rs, and the tests pass. Want me to commit it?".into()
    } else {
        text
    };
    let speakers = rocinante_voice::find_speakers().unwrap_or_else(|e| panic!("no speakers: {e}"));
    let dir = models::dir().expect("home directory");
    for file in models::PHONON {
        models::fetch(&dir, &file, |_, _| {})
            .await
            .expect("download");
    }
    let voice = match std::env::var("VOICE") {
        Ok(name) => {
            let v = voices::find(&name).unwrap_or_else(|| panic!("no voice {name}"));
            let path = models::fetch(&dir, &v.file, |_, _| {})
                .await
                .expect("voice download");
            Some((v.name.to_string(), path))
        }
        Err(_) => None,
    };
    let t0 = Instant::now();
    let (tx, rx) = mpsc::channel();
    let engine = Engine::Phonon {
        model_dir: dir.join(models::PHONON_DIR),
        voice,
    };
    let speaker = Speaker::start(engine, &speakers, None, move |e| {
        let _ = tx.send(e);
    })
    .expect("start");
    println!("{}: voice loaded in {:?}", speakers.name, t0.elapsed());

    let mut splitter = Splitter::new();
    let mut sentences = splitter.push(&text);
    sentences.extend(splitter.finish());
    let t0 = Instant::now();
    for s in sentences {
        println!("  say: {s}");
        speaker.say(s);
    }
    loop {
        match rx.recv_timeout(Duration::from_secs(60)) {
            Ok(SpeakerEvent::Speaking) => println!("{:?}: speaking", t0.elapsed()),
            Ok(SpeakerEvent::Done) => {
                println!("{:?}: done", t0.elapsed());
                break;
            }
            Ok(SpeakerEvent::Failed(why)) => panic!("{why}"),
            Err(_) => panic!("no Done within 60 s"),
        }
    }
}
