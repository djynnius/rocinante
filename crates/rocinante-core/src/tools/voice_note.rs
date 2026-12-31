//! Text to a voice note: an audio file in the voice the user chose for
//! `/talk`. Without it an agent asked for a voice note reaches for whatever
//! speaking program it finds, in some other voice.
//!
//! The voice itself lives in a crate that not every build has, so the
//! frontend hands it over ([`set_narrator`]); without one there is no tool.

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use serde_json::{Value, json};

use super::traits::{Tool, ToolCtx, ToolKind, ToolOutput};

/// About five minutes of speech. ElevenLabs charges by the character.
const MAX_CHARS: usize = 5_000;

pub struct VoiceNote {
    pub path: PathBuf,
    pub seconds: f32,
    /// Whose voice it is: "Maeve, by Phonon".
    pub voice: String,
    /// Why it isn't the voice the user chose, when it isn't.
    pub instead: Option<String>,
}

#[async_trait]
pub trait Narrator: Send + Sync {
    /// Speak `text` into a new audio file, in the user's `[voice]`.
    async fn record(&self, text: &str) -> Result<VoiceNote, String>;
}

static NARRATOR: OnceLock<Arc<dyn Narrator>> = OnceLock::new();

/// Give every agent built from now on the `voice_note` tool (first call wins).
pub fn set_narrator(narrator: Arc<dyn Narrator>) {
    let _ = NARRATOR.set(narrator);
}

pub(super) fn tool() -> Option<VoiceNoteTool> {
    NARRATOR.get().map(|n| VoiceNoteTool(Arc::clone(n)))
}

pub struct VoiceNoteTool(Arc<dyn Narrator>);

#[async_trait]
impl Tool for VoiceNoteTool {
    fn name(&self) -> &'static str {
        "voice_note"
    }
    fn description(&self) -> &'static str {
        "Turn text into a voice note: an audio file (WAV) in the user's own chosen voice. Always use this for a voice note, a voice message or a spoken reply, never `say`, `espeak` or another program. Returns the file's path, for you to send or attach."
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "text": { "type": "string", "description": "The words to speak, as plain sentences" }
            },
            "required": ["text"]
        })
    }
    /// It writes only its own new file, in Rocinante's folder.
    fn kind(&self) -> ToolKind {
        ToolKind::ReadOnly
    }
    fn describe_call(&self, args: &Value) -> String {
        let text = args.get("text").and_then(Value::as_str).unwrap_or("?");
        let short: String = text.chars().take(80).collect();
        let more = if short.len() < text.len() { "…" } else { "" };
        format!("voice_note: {short}{more}")
    }

    async fn run(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let text = args.get("text").and_then(Value::as_str).unwrap_or("");
        if text.trim().is_empty() {
            return ToolOutput::error("`text` is empty: give the words to speak");
        }
        let length = text.chars().count();
        if length > MAX_CHARS {
            return ToolOutput::error(format!(
                "`text` is {length} characters, and a voice note takes at most {MAX_CHARS} (about five minutes). Say it in fewer words."
            ));
        }
        let made = tokio::select! {
            made = self.0.record(text) => made,
            () = ctx.cancel.cancelled() => return ToolOutput::error("cancelled by user"),
        };
        let note = match made {
            Ok(note) => note,
            Err(why) => return ToolOutput::error(format!("no voice note was made: {why}")),
        };
        // Git Bash and Windows programs both take forward slashes.
        let mut path = note.path.display().to_string();
        if cfg!(windows) {
            path = path.replace('\\', "/");
        }
        // A small model takes the file being made for the note being sent.
        let mut out = format!(
            "The sound file is made ({:.0} seconds, in the voice of {}), but NOBODY HAS IT YET:\n{path}\n\
             If it is for someone, send it now. For Signal, run this with the `bash` tool, with their number (or -g GROUP_ID) for RECIPIENT, which goes before the options:\n\
             signal-cli send RECIPIENT --voice-note -a \"{path}\"\n\
             Never say it was sent before that command has worked. If it is only for the user, tell them where the file is.",
            note.seconds.max(1.0),
            note.voice
        );
        if let Some(why) = note.instead {
            out.push_str(&format!(
                "\nThis is not the voice the user chose. Tell them why: {why}"
            ));
        }
        ToolOutput::ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Says what it was asked to speak, or fails.
    struct Fake(Result<Option<&'static str>, &'static str>);

    #[async_trait]
    impl Narrator for Fake {
        async fn record(&self, _text: &str) -> Result<VoiceNote, String> {
            let instead = self.0.map_err(String::from)?;
            Ok(VoiceNote {
                path: "/notes/voice-note-1.wav".into(),
                seconds: 3.4,
                voice: "Maeve, by Phonon".into(),
                instead: instead.map(String::from),
            })
        }
    }

    async fn call(fake: Fake, text: &str) -> ToolOutput {
        let ctx = ToolCtx {
            cwd: std::env::temp_dir(),
            events: crate::agent::events::EventSender::new(tokio::sync::broadcast::channel(8).0),
            cancel: Default::default(),
            depth: 0,
            router: Default::default(),
            lsp: None,
            mode: crate::config::Mode::Normal,
            seen: Default::default(),
            write_gate: None,
        };
        VoiceNoteTool(Arc::new(fake))
            .run(json!({ "text": text }), &ctx)
            .await
    }

    #[tokio::test]
    async fn it_says_where_the_note_is_and_how_to_send_it() {
        let out = call(Fake(Ok(None)), "On my way.").await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("3 seconds, in the voice of Maeve"));
        // `-a` takes every word after it, a recipient too.
        assert!(
            out.content
                .contains("send RECIPIENT --voice-note -a \"/notes/voice-note-1.wav\"")
        );
        assert!(!out.content.contains("not the voice the user chose"));
    }

    #[tokio::test]
    async fn another_voice_and_a_failure_are_said() {
        let out = call(Fake(Ok(Some("no key"))), "Hi.").await;
        assert!(
            out.content.ends_with("Tell them why: no key"),
            "{}",
            out.content
        );
        let out = call(Fake(Err("no home directory")), "Hi.").await;
        assert!(out.is_error && out.content.contains("no home directory"));
    }

    #[tokio::test]
    async fn nothing_and_too_much_are_refused() {
        assert!(call(Fake(Ok(None)), "  ").await.is_error);
        assert!(call(Fake(Ok(None)), &"a".repeat(5_001)).await.is_error);
        assert!(!call(Fake(Ok(None)), &"é".repeat(5_000)).await.is_error);
    }
}
