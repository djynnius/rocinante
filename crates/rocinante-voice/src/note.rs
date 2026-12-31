//! A voice note: text spoken into a sound file instead of the speakers.

use ptts::synth::SpeechOptions;

use crate::speak::{Engine, load_phonon};
use crate::{elevenlabs, speech_text};

/// Speak `text` (markdown is smoothed out, as in replies read aloud): the
/// samples, and their rate in Hz.
pub async fn speak(engine: Engine, text: &str) -> Result<(Vec<f32>, u32), String> {
    let sentences = speech_text::sentences(text);
    if sentences.is_empty() {
        return Err("there is nothing to say in that text; write it as plain sentences".into());
    }
    let (pcm, rate) = match engine {
        Engine::ElevenLabs { api, voice_id } => {
            let mut pcm = Vec::new();
            api.stream(&voice_id, &sentences.join(" "), None, |chunk| {
                pcm.extend(chunk);
                true
            })
            .await?;
            (pcm, elevenlabs::SAMPLE_RATE)
        }
        Engine::Phonon { model_dir, voice } => tokio::task::spawn_blocking(move || {
            let (synth, voice) = load_phonon(&model_dir, voice)?;
            let opts = SpeechOptions {
                voice,
                ..SpeechOptions::default()
            };
            let mut pcm = Vec::new();
            for sentence in sentences {
                let failed = |e| format!("speech synthesis failed: {e}");
                for chunk in synth.stream_with(&sentence, &opts).map_err(failed)? {
                    pcm.extend(chunk.map_err(failed)?);
                }
            }
            Ok::<_, String>((pcm, synth.sample_rate()))
        })
        .await
        .map_err(|e| format!("speech synthesis failed: {e}"))??,
    };
    if pcm.is_empty() {
        return Err("the voice made no sound".into());
    }
    Ok((pcm, rate))
}

/// The samples as a WAV file: 16-bit, one channel.
pub fn wav(pcm: &[f32], rate: u32) -> Vec<u8> {
    let bytes = pcm.len() as u32 * 2;
    let mut out = Vec::with_capacity(44 + bytes as usize);
    out.extend(b"RIFF");
    out.extend((36 + bytes).to_le_bytes());
    out.extend(b"WAVEfmt ");
    out.extend(16u32.to_le_bytes());
    out.extend(1u16.to_le_bytes()); // PCM
    out.extend(1u16.to_le_bytes()); // channels
    out.extend(rate.to_le_bytes());
    out.extend((rate * 2).to_le_bytes()); // bytes a second
    out.extend(2u16.to_le_bytes()); // bytes a sample
    out.extend(16u16.to_le_bytes()); // bits a sample
    out.extend(b"data");
    out.extend(bytes.to_le_bytes());
    for sample in pcm {
        out.extend(((sample.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_says_its_own_size_and_rate() {
        let wav = wav(&[0.0, 1.0, -2.0], 24_000);
        assert_eq!(wav.len(), 44 + 6);
        assert_eq!(&wav[..4], b"RIFF");
        assert_eq!(wav[4..8], (wav.len() as u32 - 8).to_le_bytes());
        assert_eq!(wav[24..28], 24_000u32.to_le_bytes());
        assert_eq!(wav[40..44], 6u32.to_le_bytes());
        // Too loud is cut off, not wrapped around.
        assert_eq!(wav[46..48], 32767i16.to_le_bytes());
        assert_eq!(wav[48..50], (-32767i16).to_le_bytes());
    }

    /// Answers one request with `answer`, and returns what was asked.
    async fn answer_once(answer: Vec<u8>) -> (Engine, tokio::task::JoinHandle<String>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let asked = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = String::new();
            let mut buf = [0u8; 4096];
            while !request.ends_with('}') {
                let n = socket.read(&mut buf).await.unwrap();
                assert!(n > 0, "the request ended early: {request}");
                request.push_str(&String::from_utf8_lossy(&buf[..n]));
            }
            socket.write_all(&answer).await.unwrap();
            request
        });
        let api = elevenlabs::ElevenLabs::new("key", "", &base).unwrap();
        let voice_id = "voice1".to_string();
        (Engine::ElevenLabs { api, voice_id }, asked)
    }

    #[tokio::test]
    async fn elevenlabs_gets_the_whole_text_at_once() {
        let mut answer = b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\n".to_vec();
        answer.extend([0, 0, 0, 64]);
        let (engine, asked) = answer_once(answer).await;
        let (pcm, rate) = speak(engine, "On my **way**. See you!").await.unwrap();
        assert_eq!((pcm, rate), (vec![0.0, 0.5], elevenlabs::SAMPLE_RATE));
        let asked = asked.await.unwrap();
        assert!(asked.contains("/v1/text-to-speech/voice1/stream"));
        assert!(asked.contains("On my way. See you!"), "{asked}");
    }

    #[tokio::test]
    async fn elevenlabs_refusing_is_an_error() {
        let body = r#"{"detail":{"status":"quota_exceeded","message":"no credits left"}}"#;
        let answer = format!(
            "HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let (engine, _) = answer_once(answer.into_bytes()).await;
        let why = speak(engine, "Hi.").await.unwrap_err();
        assert!(why.contains("credits have run out"), "{why}");
    }

    #[tokio::test]
    async fn text_with_nothing_to_say_is_refused() {
        let engine = Engine::Phonon {
            model_dir: "/nonexistent".into(),
            voice: None,
        };
        let refused = speak(engine, "```\nlet x = 1;\n```").await.unwrap_err();
        assert!(refused.contains("nothing to say"), "{refused}");
    }
}
