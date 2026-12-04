//! ElevenLabs text-to-speech: an opt-in alternative to Phonon for reading
//! replies aloud (`[voice] tts = "elevenlabs"`), with the voices in the
//! user's ElevenLabs library (many accents, and voices they cloned).
//!
//! Only the text being read aloud is sent; the microphone never leaves the
//! machine. The key comes from `ELEVENLABS_API_KEY` and is never logged.
//! Audio streams back as 16-bit PCM at 24 kHz and plays as it arrives.

use std::time::Duration;

use futures::StreamExt;
use serde::Deserialize;

/// The environment variable holding the API key.
pub const KEY_ENV: &str = "ELEVENLABS_API_KEY";
/// Low latency (~75 ms), half the credits of the multilingual models.
pub const DEFAULT_MODEL: &str = "eleven_flash_v2_5";
/// The PCM rate asked for (and the player is opened at).
pub const SAMPLE_RATE: u32 = 24_000;
const BASE_URL: &str = "https://api.elevenlabs.io";
/// ElevenLabs' own "George" (warm, British): spoken in when no voice is
/// set and the key may not list voices.
pub const FALLBACK_VOICE: (&str, &str) = ("JBFqnCBsd6RMkjVDRZzb", "George");

/// A voice in the user's ElevenLabs library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudVoice {
    pub id: String,
    pub name: String,
    /// `premade` (ElevenLabs' own), `cloned`, `generated`, `professional`…
    pub category: String,
    pub accent: Option<String>,
    pub gender: Option<String>,
    pub age: Option<String>,
    pub description: Option<String>,
}

impl CloudVoice {
    /// "British · female · young — Warm and clear", for `/talk voices`.
    pub fn summary(&self) -> String {
        let traits: Vec<String> = [&self.accent, &self.gender, &self.age]
            .into_iter()
            .flatten()
            .map(|t| capitalize(&t.replace('_', " ")))
            .collect();
        let mut out = traits.join(" · ");
        if let Some(d) = self.description.as_deref().filter(|d| !d.is_empty()) {
            if !out.is_empty() {
                out.push_str(" — ");
            }
            out.push_str(&first_sentence(d));
        }
        if self.category != "premade" && !self.category.is_empty() {
            out.push_str(&format!(" ({})", self.category));
        }
        out
    }
}

/// The voice `wanted` names (a name in any case, or a voice ID); with none,
/// the first of ElevenLabs' own voices.
pub fn pick<'a>(voices: &'a [CloudVoice], wanted: Option<&str>) -> Result<&'a CloudVoice, String> {
    match wanted.map(str::trim).filter(|w| !w.is_empty()) {
        Some(w) => voices
            .iter()
            .find(|v| v.id == w || v.name.eq_ignore_ascii_case(w))
            .or_else(|| {
                // "Sarah" finds "Sarah - Mature, Reassuring".
                let lw = w.to_lowercase();
                voices.iter().find(|v| {
                    let name = v.name.to_lowercase();
                    name.split([' ', '-', ',']).next() == Some(lw.as_str())
                })
            })
            .ok_or_else(|| {
                format!(
                    "there's no ElevenLabs voice called “{w}” in your library (`/talk voices` \
                     lists them)"
                )
            }),
        None => voices
            .iter()
            .find(|v| v.category == "premade")
            .or(voices.first())
            .ok_or_else(|| "your ElevenLabs library has no voices".to_string()),
    }
}

/// Whether `s` is a voice ID (20 letters and digits) rather than a name.
pub fn looks_like_id(s: &str) -> bool {
    s.len() == 20 && s.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// The voice to speak in, for `wanted` (a name or ID; `None`: the
/// default). A key may be allowed to speak but not to list voices: then
/// an ID (or the default) still works, with a note saying why names don't.
pub async fn resolve(
    api: &ElevenLabs,
    wanted: Option<&str>,
) -> Result<(CloudVoice, Option<String>), String> {
    let wanted = wanted.map(str::trim).filter(|w| !w.is_empty());
    match api.voices().await {
        Ok(voices) => Ok((pick(&voices, wanted)?.clone(), None)),
        Err(why) => {
            let unlisted = |id: &str, name: &str| CloudVoice {
                id: id.into(),
                name: name.into(),
                category: String::new(),
                accent: None,
                gender: None,
                age: None,
                description: None,
            };
            match wanted {
                Some(w) if looks_like_id(w) => Ok((
                    unlisted(w, w),
                    Some(format!("can't list your voices ({why})")),
                )),
                Some(w) => Err(format!(
                    "{why} — so the voice “{w}” can't be looked up by name; use its voice ID \
                     instead"
                )),
                None => Ok((
                    unlisted(FALLBACK_VOICE.0, FALLBACK_VOICE.1),
                    Some(format!(
                        "can't list your voices ({why}), so replies are read in {}",
                        FALLBACK_VOICE.1
                    )),
                )),
            }
        }
    }
}

/// An ElevenLabs connection. Not `Debug`: it holds the key.
#[derive(Clone)]
pub struct ElevenLabs {
    key: String,
    model: String,
    base: String,
    client: reqwest::Client,
}

impl ElevenLabs {
    /// With the key from [`KEY_ENV`]; `model` empty means [`DEFAULT_MODEL`].
    pub fn from_env(model: &str) -> Result<Self, String> {
        match std::env::var(KEY_ENV) {
            Ok(key) if !key.trim().is_empty() => Self::new(key.trim(), model, BASE_URL),
            _ => Err(format!("`{KEY_ENV}` isn't set")),
        }
    }

    pub fn new(key: &str, model: &str, base: &str) -> Result<Self, String> {
        let client = reqwest::Client::builder()
            .user_agent(concat!("rocinante/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| format!("cannot start an HTTP client: {e}"))?;
        let model = model.trim();
        Ok(Self {
            key: key.to_string(),
            model: if model.is_empty() {
                DEFAULT_MODEL
            } else {
                model
            }
            .to_string(),
            base: base.trim_end_matches('/').to_string(),
            client,
        })
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    /// The voices in the user's library (ElevenLabs' own, and theirs).
    pub async fn voices(&self) -> Result<Vec<CloudVoice>, String> {
        let resp = self
            .client
            .get(format!("{}/v1/voices", self.base))
            .header("xi-api-key", &self.key)
            .timeout(Duration::from_secs(20))
            .send()
            .await
            .map_err(|e| format!("can't reach ElevenLabs: {}", plain(&e)))?;
        let status = resp.status();
        let body = resp
            .text()
            .await
            .map_err(|e| format!("ElevenLabs: {}", plain(&e)))?;
        if !status.is_success() {
            return Err(api_error(status.as_u16(), &body));
        }
        parse_voices(&body)
    }

    /// Speak `text` in `voice_id`: PCM at [`SAMPLE_RATE`] goes to `out` as
    /// it arrives; `out` returning false stops early. `previous` (the
    /// sentence before) keeps the intonation flowing across sentences.
    pub async fn stream(
        &self,
        voice_id: &str,
        text: &str,
        previous: Option<&str>,
        mut out: impl FnMut(Vec<f32>) -> bool,
    ) -> Result<(), String> {
        let mut body = serde_json::json!({ "text": text, "model_id": self.model });
        if let Some(p) = previous {
            body["previous_text"] = serde_json::Value::from(p);
        }
        let resp = self
            .client
            .post(format!(
                "{}/v1/text-to-speech/{voice_id}/stream?output_format=pcm_{SAMPLE_RATE}",
                self.base
            ))
            .header("xi-api-key", &self.key)
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("can't reach ElevenLabs: {}", plain(&e)))?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(api_error(status.as_u16(), &body));
        }
        let mut pcm = Pcm16::default();
        let mut bytes = resp.bytes_stream();
        while let Some(chunk) = bytes.next().await {
            let chunk = chunk.map_err(|e| format!("ElevenLabs: {}", plain(&e)))?;
            let samples = pcm.push(&chunk);
            if !samples.is_empty() && !out(samples) {
                break;
            }
        }
        Ok(())
    }
}

/// 16-bit little-endian PCM to floats, across chunk boundaries that may
/// split a sample.
#[derive(Default)]
struct Pcm16 {
    carry: Option<u8>,
}

impl Pcm16 {
    fn push(&mut self, bytes: &[u8]) -> Vec<f32> {
        let mut data = Vec::with_capacity(bytes.len() + 1);
        data.extend(self.carry.take());
        data.extend_from_slice(bytes);
        if data.len() % 2 == 1 {
            self.carry = data.pop();
        }
        data.chunks_exact(2)
            .map(|b| f32::from(i16::from_le_bytes([b[0], b[1]])) / 32768.0)
            .collect()
    }
}

#[derive(Deserialize)]
struct VoicesBody {
    #[serde(default)]
    voices: Vec<VoiceBody>,
}

#[derive(Deserialize)]
struct VoiceBody {
    voice_id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    category: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    labels: Option<std::collections::HashMap<String, serde_json::Value>>,
}

fn parse_voices(body: &str) -> Result<Vec<CloudVoice>, String> {
    let parsed: VoicesBody = serde_json::from_str(body)
        .map_err(|e| format!("ElevenLabs sent a voice list Rocinante can't read: {e}"))?;
    Ok(parsed
        .voices
        .into_iter()
        .map(|v| {
            let label = |k: &str| {
                v.labels
                    .as_ref()
                    .and_then(|l| l.get(k))
                    .and_then(|x| x.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            };
            let description = v
                .description
                .clone()
                .map(|d| d.trim().to_string())
                .filter(|d| !d.is_empty())
                .or_else(|| label("description"));
            CloudVoice {
                name: v.name.clone().unwrap_or_else(|| v.voice_id.clone()),
                category: v.category.clone().unwrap_or_default(),
                accent: label("accent"),
                gender: label("gender"),
                age: label("age"),
                description,
                id: v.voice_id,
            }
        })
        .collect())
}

/// A readable reason from an error response.
fn api_error(status: u16, body: &str) -> String {
    let json: Option<serde_json::Value> = serde_json::from_str(body).ok();
    let detail = json.as_ref().and_then(|j| j.get("detail"));
    let message = detail
        .and_then(|d| d.get("message").and_then(|m| m.as_str()).or(d.as_str()))
        .map(str::to_string)
        .or_else(|| {
            detail
                .and_then(|d| d.as_array())
                .and_then(|a| a.first())
                .and_then(|e| e.get("msg"))
                .and_then(|m| m.as_str())
                .map(str::to_string)
        });
    let code = detail
        .and_then(|d| d.get("status"))
        .and_then(|s| s.as_str())
        .unwrap_or("");
    // ElevenLabs sends 401 for spent credits and restricted keys too: the
    // code says which.
    let permission = message
        .as_deref()
        .and_then(|m| m.split("permission ").nth(1))
        .and_then(|rest| rest.split_whitespace().next())
        .map(|p| p.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_'))
        .filter(|p| !p.is_empty());
    match (status, code) {
        (_, "quota_exceeded") => "your ElevenLabs credits have run out".into(),
        (_, "missing_permissions") => match permission {
            Some(p) => format!(
                "your ElevenLabs API key doesn't have the `{p}` permission (it can be turned \
                 on in the key's settings on elevenlabs.io)"
            ),
            None => "your ElevenLabs API key isn't allowed to do that".into(),
        },
        (401, _) | (_, "invalid_api_key") => {
            format!("ElevenLabs refused the key in `{KEY_ENV}`")
        }
        _ => match message {
            Some(m) => format!("ElevenLabs: {m}"),
            None => format!("ElevenLabs answered HTTP {status}"),
        },
    }
}

/// A transport error without the URL (it is long, and says nothing new).
fn plain(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        "timed out".into()
    } else if e.is_connect() {
        "no connection".into()
    } else {
        e.to_string()
    }
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

/// Up to the first full stop, and never more than ~100 characters.
fn first_sentence(s: &str) -> String {
    let s = s.trim();
    let end = s.find(". ").map(|i| i + 1).unwrap_or(s.len());
    let cut: String = s[..end].chars().take(100).collect();
    if cut.len() < s[..end].len() {
        format!("{}…", cut.trim_end())
    } else {
        cut
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIST: &str = r#"{"voices":[
        {"voice_id":"abc123","name":"Sarah - Mature, Reassuring","category":"premade",
         "labels":{"accent":"american","gender":"female","age":"young","description":"soft"},
         "description":"Young adult woman with a confident and warm tone. Great for ads."},
        {"voice_id":"def456","name":"George","category":"premade",
         "labels":{"accent":"british","gender":"male","age":"middle_aged"}},
        {"voice_id":"mine789","name":"My Clone","category":"cloned","labels":{}}
    ]}"#;

    #[test]
    fn reads_the_voice_list() {
        let v = parse_voices(LIST).unwrap();
        assert_eq!(v.len(), 3);
        assert_eq!(v[0].accent.as_deref(), Some("american"));
        assert_eq!(
            v[0].summary(),
            "American · Female · Young — Young adult woman with a confident and warm tone."
        );
        assert_eq!(v[1].summary(), "British · Male · Middle aged");
        assert_eq!(v[2].summary(), " (cloned)");
        assert!(parse_voices("not json").is_err());
    }

    #[test]
    fn picks_by_name_id_or_first_name() {
        let v = parse_voices(LIST).unwrap();
        assert_eq!(pick(&v, Some("george")).unwrap().id, "def456");
        assert_eq!(pick(&v, Some("mine789")).unwrap().name, "My Clone");
        assert_eq!(pick(&v, Some("Sarah")).unwrap().id, "abc123");
        assert_eq!(pick(&v, None).unwrap().id, "abc123");
        assert_eq!(pick(&v, Some("  ")).unwrap().id, "abc123");
        assert!(pick(&v, Some("Nobody")).unwrap_err().contains("Nobody"));
        assert!(pick(&[], None).is_err());
    }

    #[test]
    fn pcm_survives_split_samples() {
        let mut p = Pcm16::default();
        // 0x4000 = 16384 → 0.5; -16384 = 0xC000.
        assert_eq!(p.push(&[0x00, 0x40, 0x00]), vec![0.5]);
        assert_eq!(p.push(&[0xC0]), vec![-0.5]);
        assert!(p.push(&[]).is_empty());
    }

    #[test]
    fn errors_read_plainly() {
        assert_eq!(
            api_error(
                401,
                r#"{"detail":{"status":"invalid_api_key","message":"Invalid"}}"#
            ),
            "ElevenLabs refused the key in `ELEVENLABS_API_KEY`"
        );
        assert_eq!(
            api_error(
                401,
                r#"{"detail":{"type":"authentication_error","code":"unauthorized","message":"The API key you used is missing the permission voices_read to execute this operation.","status":"missing_permissions"}}"#
            ),
            "your ElevenLabs API key doesn't have the `voices_read` permission (it can be \
             turned on in the key's settings on elevenlabs.io)"
        );
        assert_eq!(
            api_error(
                401,
                r#"{"detail":{"status":"quota_exceeded","message":"This request exceeds your quota."}}"#
            ),
            "your ElevenLabs credits have run out"
        );
        assert_eq!(
            api_error(
                429,
                r#"{"detail":{"status":"quota_exceeded","message":"x"}}"#
            ),
            "your ElevenLabs credits have run out"
        );
        assert_eq!(
            api_error(
                400,
                r#"{"detail":{"status":"voice_not_found","message":"No voice"}}"#
            ),
            "ElevenLabs: No voice"
        );
        assert_eq!(
            api_error(422, r#"{"detail":[{"msg":"field required"}]}"#),
            "ElevenLabs: field required"
        );
        assert_eq!(api_error(503, "<html>"), "ElevenLabs answered HTTP 503");
    }

    #[test]
    fn the_key_comes_from_the_environment_only() {
        // `new` never needs the network; the model defaults.
        let api = ElevenLabs::new("k", "", "https://example.test/").unwrap();
        assert_eq!(api.model(), DEFAULT_MODEL);
        assert_eq!(api.base, "https://example.test");
    }

    /// A one-shot HTTP server: answers every request with `response`, and
    /// hands back what it was sent.
    async fn serve_once(response: Vec<u8>) -> (String, tokio::task::JoinHandle<String>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let n = sock.read(&mut buf).await.unwrap();
                req.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&req);
                if let Some(head) = text.find("\r\n\r\n") {
                    let len = text[..head]
                        .lines()
                        .find_map(|l| {
                            l.to_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    if req.len() >= head + 4 + len {
                        break;
                    }
                }
                if n == 0 {
                    break;
                }
            }
            sock.write_all(&response).await.unwrap();
            sock.shutdown().await.ok();
            String::from_utf8_lossy(&req).into_owned()
        });
        (addr, task)
    }

    #[tokio::test]
    async fn streams_speech_and_sends_the_sentence() {
        let pcm: Vec<u8> = [0x00u8, 0x40, 0x00, 0xC0, 0x00, 0x00].to_vec();
        let mut resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: audio/pcm\r\nContent-Length: {}\r\n\r\n",
            pcm.len()
        )
        .into_bytes();
        resp.extend(&pcm);
        let (base, server) = serve_once(resp).await;
        let api = ElevenLabs::new("secret", "", &base).unwrap();
        let mut got = Vec::new();
        api.stream("v1", "Hello there.", Some("Hi."), |s| {
            got.extend(s);
            true
        })
        .await
        .unwrap();
        assert_eq!(got, vec![0.5, -0.5, 0.0]);
        let req = server.await.unwrap();
        assert!(req.starts_with("POST /v1/text-to-speech/v1/stream?output_format=pcm_24000"));
        assert!(req.to_lowercase().contains("xi-api-key: secret"));
        assert!(req.contains(r#""text":"Hello there.""#), "{req}");
        assert!(req.contains(r#""previous_text":"Hi.""#), "{req}");
        assert!(req.contains(r#""model_id":"eleven_flash_v2_5""#), "{req}");
    }

    #[tokio::test]
    async fn a_refusal_comes_back_as_a_reason() {
        let body = r#"{"detail":{"status":"quota_exceeded","message":"over"}}"#;
        let resp = format!(
            "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let (base, _server) = serve_once(resp.into_bytes()).await;
        let api = ElevenLabs::new("k", "", &base).unwrap();
        let err = api.stream("v", "x", None, |_| true).await.unwrap_err();
        assert_eq!(err, "your ElevenLabs credits have run out");
    }

    #[test]
    fn ids_and_names() {
        assert!(looks_like_id("JBFqnCBsd6RMkjVDRZzb"));
        assert!(!looks_like_id("George"));
        assert!(!looks_like_id("JBFqnCBsd6RMkjVDRZz!"));
    }

    fn refusal() -> Vec<u8> {
        let body = r#"{"detail":{"message":"The API key you used is missing the permission voices_read to execute this operation.","status":"missing_permissions"}}"#;
        format!(
            "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    #[tokio::test]
    async fn a_key_that_cannot_list_still_speaks() {
        // No voice set: the fallback, with a note.
        let (base, _s) = serve_once(refusal()).await;
        let api = ElevenLabs::new("k", "", &base).unwrap();
        let (v, note) = resolve(&api, None).await.unwrap();
        assert_eq!(v.id, FALLBACK_VOICE.0);
        assert!(note.unwrap().contains("`voices_read`"));
        // An ID: used as is.
        let (base, _s) = serve_once(refusal()).await;
        let api = ElevenLabs::new("k", "", &base).unwrap();
        let (v, _) = resolve(&api, Some("abcdefghij0123456789")).await.unwrap();
        assert_eq!(v.id, "abcdefghij0123456789");
        // A name: can't be looked up.
        let (base, _s) = serve_once(refusal()).await;
        let api = ElevenLabs::new("k", "", &base).unwrap();
        let err = resolve(&api, Some("Sarah")).await.unwrap_err();
        assert!(err.contains("“Sarah”") && err.contains("voice ID"), "{err}");
    }

    #[tokio::test]
    async fn lists_voices_over_http() {
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{LIST}",
            LIST.len()
        );
        let (base, server) = serve_once(resp.into_bytes()).await;
        let api = ElevenLabs::new("k", "", &base).unwrap();
        let voices = api.voices().await.unwrap();
        assert_eq!(voices.len(), 3);
        assert!(server.await.unwrap().starts_with("GET /v1/voices"));
    }
}
