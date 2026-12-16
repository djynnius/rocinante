//! The ElevenLabs speaker against a stand-in server that answers with
//! silence (no credits, nothing audible): sentences play in order, at most
//! two are fetched at once, each carries the one before, Done follows, and
//! a refusal is reported once for the whole reply.
//!
//! Needs speakers (it plays the silence):
//!
//!   cargo test -p rocinante-voice --test cloud_speaker -- --ignored --nocapture

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use rocinante_voice::elevenlabs::ElevenLabs;
use rocinante_voice::{Engine, Speaker, SpeakerEvent};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Default)]
struct Seen {
    bodies: Mutex<Vec<String>>,
    open: AtomicUsize,
    most_open: AtomicUsize,
}

/// Serves every request: 0.3 s of silence after a short delay, or a 401
/// refusal when `refuse`.
async fn server(refuse: bool) -> (String, Arc<Seen>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Seen::default());
    let s = seen.clone();
    tokio::spawn(async move {
        loop {
            let (mut sock, _) = listener.accept().await.unwrap();
            let s = s.clone();
            tokio::spawn(async move {
                let now = s.open.fetch_add(1, Ordering::SeqCst) + 1;
                s.most_open.fetch_max(now, Ordering::SeqCst);
                let mut req = Vec::new();
                let mut buf = [0u8; 4096];
                let body = loop {
                    let n = sock.read(&mut buf).await.unwrap();
                    req.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&req).into_owned();
                    if let Some(head) = text.find("\r\n\r\n") {
                        let len: usize = text[..head]
                            .lines()
                            .find_map(|l| {
                                l.to_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().parse().unwrap())
                            })
                            .unwrap_or(0);
                        if req.len() >= head + 4 + len {
                            break text[head + 4..].to_string();
                        }
                    }
                    if n == 0 {
                        break String::new();
                    }
                };
                s.bodies.lock().unwrap().push(body);
                tokio::time::sleep(Duration::from_millis(150)).await;
                let resp = if refuse {
                    let b = r#"{"detail":{"status":"quota_exceeded","message":"over"}}"#;
                    format!(
                        "HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\n\r\n{b}",
                        b.len()
                    )
                    .into_bytes()
                } else {
                    let pcm = vec![0u8; 24_000 * 2 * 3 / 10];
                    let mut r = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: audio/pcm\r\nContent-Length: {}\r\n\r\n",
                        pcm.len()
                    )
                    .into_bytes();
                    r.extend(pcm);
                    r
                };
                let _ = sock.write_all(&resp).await;
                let _ = sock.shutdown().await;
                s.open.fetch_sub(1, Ordering::SeqCst);
            });
        }
    });
    (base, seen)
}

fn speak(base: &str, sentences: &[&str]) -> Vec<SpeakerEvent> {
    let speakers = rocinante_voice::find_speakers().expect("speakers");
    let api = ElevenLabs::new("test-key", "", base).unwrap();
    let (tx, rx) = mpsc::channel();
    let speaker = Speaker::start(
        Engine::ElevenLabs {
            api,
            voice_id: "voice1".into(),
        },
        &speakers,
        None,
        move |e| {
            let _ = tx.send(e);
        },
    )
    .expect("speaker");
    for s in sentences {
        speaker.say(s.to_string());
    }
    let mut events = Vec::new();
    while let Ok(e) = rx.recv_timeout(Duration::from_secs(4)) {
        let done = matches!(e, SpeakerEvent::Done);
        events.push(e);
        if done {
            break;
        }
    }
    events
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "plays (silent) audio through the speakers"]
async fn sentences_play_in_order_two_at_a_time() {
    let (base, seen) = server(false).await;
    let events =
        tokio::task::spawn_blocking(move || speak(&base, &["One.", "Two.", "Three.", "Four."]))
            .await
            .unwrap();
    println!("{events:?}");
    assert_eq!(events, [SpeakerEvent::Speaking, SpeakerEvent::Done]);
    let bodies = seen.bodies.lock().unwrap().clone();
    println!("{bodies:#?}");
    assert_eq!(bodies.len(), 4);
    let texts: Vec<serde_json::Value> = bodies
        .iter()
        .map(|b| serde_json::from_str(b).unwrap())
        .collect();
    for want in ["One.", "Two.", "Three.", "Four."] {
        assert!(texts.iter().any(|t| t["text"] == *want), "{want} not sent");
    }
    let three = texts.iter().find(|t| t["text"] == "Three.").unwrap();
    assert_eq!(three["previous_text"], "Two.");
    let one = texts.iter().find(|t| t["text"] == "One.").unwrap();
    assert!(one.get("previous_text").is_none());
    assert!(
        seen.most_open.load(Ordering::SeqCst) <= 2,
        "more than two at once"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "plays (silent) audio through the speakers"]
async fn a_refusal_is_reported_once() {
    let (base, seen) = server(true).await;
    let events = tokio::task::spawn_blocking(move || speak(&base, &["One.", "Two.", "Three."]))
        .await
        .unwrap();
    println!("{events:?}");
    assert_eq!(
        events,
        [SpeakerEvent::Failed(
            "your ElevenLabs credits have run out".into()
        )]
    );
    // The rest of the reply was dropped, not tried one by one.
    assert!(seen.bodies.lock().unwrap().len() <= 2);
}
