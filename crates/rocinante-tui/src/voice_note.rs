//! The `voice_note` tool's voice: the one `/talk` reads replies in.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use rocinante_core::config::VoiceConfig;
use rocinante_core::tools::voice_note::{Narrator, VoiceNote};
use rocinante_voice::{Engine, models, note, voices};

/// Notes are sent soon after they are made; older ones are deleted.
const KEPT: Duration = Duration::from_secs(7 * 24 * 3600);

pub struct Recorder {
    cwd: PathBuf,
    /// `[voice]` when the session began.
    at_start: VoiceConfig,
}

impl Recorder {
    pub fn new(cwd: &Path, voice: &VoiceConfig) -> Self {
        Self {
            cwd: cwd.to_path_buf(),
            at_start: voice.clone(),
        }
    }
}

#[async_trait::async_trait]
impl Narrator for Recorder {
    async fn record(&self, text: &str) -> Result<VoiceNote, String> {
        // `/talk voice` may have changed it since.
        let cfg = rocinante_core::config::load(&self.cwd)
            .map_or_else(|_| self.at_start.clone(), |c| c.voice);
        let dir = models::dir().ok_or("there is no home directory to keep it in")?;
        let mut instead = None;
        if cfg.wants_elevenlabs() {
            match with_elevenlabs(&cfg, text).await {
                Ok((sound, voice)) => return save(&dir, sound, voice, None),
                Err(why) => instead = Some(format!("ElevenLabs couldn't be used ({why})")),
            }
        }
        let chosen = cfg.voice.as_deref().and_then(voices::find);
        let mut file = None;
        for model in models::PHONON {
            models::fetch(&dir, &model, |_, _| {}).await?;
        }
        if let Some(v) = chosen {
            file = Some((
                v.name.to_string(),
                models::fetch(&dir, &v.file, |_, _| {}).await?,
            ));
        }
        let engine = Engine::Phonon {
            model_dir: dir.join(models::PHONON_DIR),
            voice: file,
        };
        let sound = note::speak(engine, text).await?;
        let name = chosen.map_or("the default voice", |v| v.name);
        save(&dir, sound, format!("{name}, by Phonon"), instead)
    }
}

async fn with_elevenlabs(
    cfg: &VoiceConfig,
    text: &str,
) -> Result<((Vec<f32>, u32), String), String> {
    let (api, voice, _) = crate::connect_cloud(cfg).await?;
    let engine = Engine::ElevenLabs {
        api,
        voice_id: voice.id,
    };
    let sound = note::speak(engine, text).await?;
    Ok((sound, format!("{}, by ElevenLabs", voice.name)))
}

fn save(
    dir: &Path,
    (pcm, rate): (Vec<f32>, u32),
    voice: String,
    instead: Option<String>,
) -> Result<VoiceNote, String> {
    let dir = dir.join("notes");
    let path = write(&dir, &note::wav(&pcm, rate))
        .map_err(|e| format!("it can't be saved in {}: {e}", dir.display()))?;
    Ok(VoiceNote {
        path,
        seconds: pcm.len() as f32 / rate as f32,
        voice,
        instead,
    })
}

/// A new file only the user can read, after deleting the old ones.
fn write(dir: &Path, wav: &[u8]) -> std::io::Result<PathBuf> {
    use std::io::Write;
    std::fs::create_dir_all(dir)?;
    let now = SystemTime::now();
    for old in std::fs::read_dir(dir)?.flatten() {
        let ours = old.file_name().to_string_lossy().starts_with(PREFIX);
        let made = old.metadata().and_then(|m| m.modified());
        let age = made.ok().and_then(|made| now.duration_since(made).ok());
        if ours && age.is_some_and(|age| age > KEPT) {
            let _ = std::fs::remove_file(old.path());
        }
    }
    let millis = now
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let path = dir.join(format!("{PREFIX}{millis}.wav"));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(&path)?.write_all(wav)?;
    Ok(path)
}

const PREFIX: &str = "voice-note-";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_notes_go_and_other_files_stay() {
        let dir = tempfile::tempdir().unwrap();
        let notes = dir.path().join("notes");
        std::fs::create_dir(&notes).unwrap();
        let aged = |name: &str, days: u64| {
            let path = notes.join(name);
            let file = std::fs::File::create(&path).unwrap();
            let made = SystemTime::now() - Duration::from_secs(days * 24 * 3600);
            file.set_modified(made).unwrap();
            path
        };
        let old = aged("voice-note-1.wav", 8);
        let recent = aged("voice-note-2.wav", 6);
        let other = aged("mine.wav", 90);
        let new = write(&notes, b"sound").unwrap();
        assert_eq!(std::fs::read(&new).unwrap(), b"sound");
        assert!(!old.exists() && recent.exists() && other.exists());
    }
}
