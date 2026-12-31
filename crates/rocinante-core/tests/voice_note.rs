//! Its own program: a narrator, once set, is there for the whole process.

use std::sync::Arc;

use rocinante_core::tools::ToolRegistry;
use rocinante_core::tools::voice_note::{Narrator, VoiceNote, set_narrator};

struct Silent;

#[async_trait::async_trait]
impl Narrator for Silent {
    async fn record(&self, _text: &str) -> Result<VoiceNote, String> {
        Err("silent".into())
    }
}

#[test]
fn a_narrator_gives_agents_the_tool() {
    let ashford = rocinante_core::config::ashford().tools;
    let has = |names: &[String]| {
        let tools = ToolRegistry::core().subset(names);
        tools.get("voice_note").is_some()
    };
    assert!(!has(&ashford), "no voice in this build, no tool");
    set_narrator(Arc::new(Silent));
    assert!(ToolRegistry::core().get("voice_note").is_some());
    assert!(has(&ashford));
    assert!(!has(&["read".to_string()]), "only profiles that name it");
}
