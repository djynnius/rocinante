//! The wake word: `/talk` sends nothing until it hears it ("Roci, …"), and
//! saying it while a reply is read aloud interrupts the reply.
//!
//! There is no separate keyword model: whisper already transcribes what
//! the microphone hears, so the wake word is matched in the transcript.
//! Whisper spells an unusual word in several ways ("Roci" comes out as
//! "Rocky", "Roxy", "Rosie"…), so a wake word carries a list of forms: the
//! word itself, the known spellings of the default one, and the ones learnt
//! from the user saying it (`/talk wake <word>`).

/// The default wake word.
pub const DEFAULT_WORD: &str = "Roci";

/// How whisper writes "Roci". Real names and words among them only count at
/// the start of what was said, so "I asked Rocky" deep in a sentence does
/// not wake anything.
const ROCI_FORMS: &[&str] = &[
    "roci", "rocie", "rocey", "rocci", "rocky", "rocki", "roky", "roki", "rokey", "roxy", "roxie",
    "roxi", "rosie", "rosy", "rossi", "rosey", "rocy", "rothi", "roji", "roshi", "roshy", "ro see",
    "row see", "ro c",
];

/// Words that may come before the wake word ("hey Roci").
const LEAD_INS: &[&str] = &[
    "hey", "hi", "hello", "ok", "okay", "oh", "um", "uh", "so", "yo", "and", "a",
];

/// What, said after the wake word during a reply, means only "stop".
const STOPS: &[&str] = &[
    "stop",
    "stop it",
    "stop talking",
    "stop there",
    "please stop",
    "quiet",
    "be quiet",
    "shush",
    "hush",
    "shut up",
    "enough",
    "thats enough",
    "wait",
    "hold on",
    "hang on",
    "pause",
    "cancel",
    "never mind",
    "nevermind",
    "ok stop",
    "okay stop",
    "thanks",
    "thank you",
];

/// Questions about a turn that is still running ("are you done?"): answered
/// at once instead of being queued as the next message. Normalized
/// (lowercase, no punctuation, no apostrophes); matched whole, after
/// leading fillers and the wake word and before trailing ones, so "are you
/// done with the tests" is still a message.
const STATUS_QUESTIONS: &[&str] = &[
    "are you done",
    "you done",
    "done yet",
    "is it done",
    "are we done",
    "are you finished",
    "you finished",
    "finished yet",
    "is it finished",
    "have you finished",
    "are you there",
    "you there",
    "are you still there",
    "still there",
    "are you still working",
    "still working",
    "are you working",
    "are you still on it",
    "still on it",
    "are you thinking",
    "are you still thinking",
    "still thinking",
    "hows it going",
    "how is it going",
    "how are you getting on",
    "how are we doing",
    "any update",
    "any updates",
    "any news",
    "any progress",
    "whats taking so long",
    "what is taking so long",
    "why is it taking so long",
    "how long",
    "how much longer",
    "how long will it take",
    "how long will this take",
    "how long is this going to take",
    "whats the status",
    "what is the status",
    "status",
    "status update",
    "what are you doing",
    "what are you doing now",
    "where are you at",
    "where are you",
    "are we there yet",
    "hello",
    "hello are you there",
];

/// Words around a status question that don't change it.
const STATUS_FILLERS: &[&str] = &[
    "hey",
    "hi",
    "ok",
    "okay",
    "oh",
    "um",
    "uh",
    "so",
    "well",
    "and",
    "yo",
    "rocinante",
    "roci",
    "yet",
    "now",
    "please",
    "then",
    "there",
];

/// Whether `text` only asks how a running turn is going ("Roci, are you
/// done yet?").
pub fn is_status_question(text: &str) -> bool {
    let norm = normalize(text);
    let mut words: Vec<&str> = norm.split(' ').filter(|w| !w.is_empty()).collect();
    // Whisper's spellings of the wake word count as fillers too.
    let filler = |w: &str| STATUS_FILLERS.contains(&w) || ROCI_FORMS.contains(&w);
    while words.first().is_some_and(|w| filler(w)) {
        words.remove(0);
    }
    // Trailing fillers, but keep a lone "there" ("are you there").
    while words.len() > 1 && words.last().is_some_and(|w| filler(w)) {
        let candidate = words.join(" ");
        if STATUS_QUESTIONS.contains(&candidate.as_str()) {
            return true;
        }
        words.pop();
    }
    !words.is_empty() && STATUS_QUESTIONS.contains(&words.join(" ").as_str())
}

/// A wake word and the ways it may be written.
#[derive(Debug, Clone, PartialEq)]
pub struct WakeWord {
    word: String,
    /// Each form as its normalized words, longest first.
    forms: Vec<Vec<String>>,
    /// Near misses count too (a custom word: "Roci" has measured spellings
    /// instead).
    fuzzy: bool,
}

impl WakeWord {
    /// `word` with the extra spellings in `aliases`; `None` when `word` is
    /// empty (no wake word: everything heard is sent).
    pub fn new(word: &str, aliases: &[String]) -> Option<Self> {
        let norm = normalize(word);
        if norm.is_empty() {
            return None;
        }
        let mut forms: Vec<String> = vec![norm.clone()];
        let fuzzy = norm != normalize(DEFAULT_WORD);
        if fuzzy {
            forms.extend(nasal_forms(&norm));
        } else {
            forms.extend(ROCI_FORMS.iter().map(|f| f.to_string()));
        }
        forms.extend(aliases.iter().map(|a| normalize(a)));
        let mut forms: Vec<Vec<String>> = forms
            .into_iter()
            .filter(|f| !f.is_empty())
            .map(|f| f.split(' ').map(str::to_string).collect())
            .collect();
        forms.sort_by_key(|f| std::cmp::Reverse(f.len()));
        forms.dedup();
        Some(Self {
            word: word.trim().to_string(),
            forms,
            fuzzy,
        })
    }

    /// The word as configured ("Roci").
    pub fn word(&self) -> &str {
        &self.word
    }

    /// When `text` opens with the wake word (after at most a couple of
    /// lead-ins like "hey"), what follows it, trimmed — possibly empty.
    /// "Rocinante" counts as the default word here.
    pub fn strip(&self, text: &str) -> Option<String> {
        let words = Words::of(text);
        let mut start = 0;
        while start < words.norm.len().min(2) && LEAD_INS.contains(&words.norm[start].as_str()) {
            start += 1;
        }
        for at in 0..=start {
            if let Some(len) = self.form_at(&words.norm, at, None) {
                return Some(words.rest_after(at + len));
            }
            if self.is_default() && words.norm.get(at).is_some_and(|w| w == "rocinante") {
                return Some(words.rest_after(at + 1));
            }
        }
        None
    }

    /// When `text` holds the wake word anywhere, what follows it. Used
    /// while a reply plays, where the transcript may start with the reply's
    /// own echo. Only the word's exact form and learnt spellings count, and
    /// "Rocinante" does not (replies say it).
    pub fn find_anywhere(&self, text: &str) -> Option<String> {
        let words = Words::of(text);
        (0..words.norm.len()).find_map(|at| {
            self.form_at(&words.norm, at, None)
                .map(|len| words.rest_after(at + len))
        })
    }

    /// [`find_anywhere`](Self::find_anywhere) for words heard while `reply`
    /// is read aloud. Words the reply itself says are its echo; any other
    /// word may be the person, half drowned by it, so a custom word's forms
    /// of four letters or more are allowed one more letter of difference
    /// there ("Nkoyo" heard as "Kyoyo", or its "Koyo" as "Joyo").
    pub fn find_over_reply(&self, text: &str, reply: &str) -> Option<String> {
        if let Some(rest) = self.find_anywhere(text) {
            return Some(rest);
        }
        if !self.fuzzy {
            return None;
        }
        let said: std::collections::HashSet<String> = Words::of(reply).norm.into_iter().collect();
        let words = Words::of(text);
        (0..words.norm.len()).find_map(|at| {
            self.form_at(&words.norm, at, Some(&said))
                .map(|len| words.rest_after(at + len))
        })
    }

    fn is_default(&self) -> bool {
        normalize(&self.word) == normalize(DEFAULT_WORD)
    }

    /// The length in words of the form that starts at `norm[at]`. A custom
    /// word also matches a near miss: the next one to three words, run
    /// together, within a letter of a form of five to seven letters ("Nkoyo"
    /// heard as "Nkoya" or "N koyo"), or two of a longer one. With `echo`
    /// (the words of a reply being read aloud), a span holding a word the
    /// reply doesn't say gets one more letter, when it is no shorter.
    fn form_at(
        &self,
        norm: &[String],
        at: usize,
        echo: Option<&std::collections::HashSet<String>>,
    ) -> Option<usize> {
        let exact = self
            .forms
            .iter()
            .find(|form| norm.get(at..at + form.len()) == Some(form.as_slice()))
            .map(Vec::len);
        if exact.is_some() || !self.fuzzy {
            return exact;
        }
        (1..=3).find(|&len| {
            let Some(span) = norm.get(at..at + len) else {
                return false;
            };
            let heard = span.concat();
            let extra =
                usize::from(echo.is_some_and(|said| span.iter().any(|w| !said.contains(w))));
            self.forms.iter().any(|form| {
                let form = form.concat();
                let n = form.chars().count();
                // The extra letter is a sound misheard, not one lost: a
                // shorter word ("toyo") doesn't get it.
                let extra = if heard.chars().count() >= n { extra } else { 0 };
                let slack = match n {
                    0..=3 => 0,
                    4 => extra,
                    5..=7 => 1 + extra,
                    _ => 2 + extra,
                };
                slack > 0 && edit_distance(&heard, &form) <= slack
            })
        })
    }
}

/// A word that opens with a nasal before a consonant ("Nkoyo", "Ngozi",
/// "Mbali"): whisper writes the nasal as a word of its own or drops it
/// ("and Koyo", "in Koyo", "Koyo"), more so over a reply.
fn nasal_forms(norm: &str) -> Vec<String> {
    let mut chars = norm.chars();
    let (Some(first), Some(second)) = (chars.next(), chars.next()) else {
        return vec![];
    };
    let rest = &norm[first.len_utf8()..];
    let consonant = second.is_alphabetic() && !"aeiouy".contains(second);
    if !matches!(first, 'n' | 'm') || !consonant || rest.chars().count() < 3 || rest.contains(' ') {
        return vec![];
    }
    std::iter::once(rest.to_string())
        .chain(
            ["and", "an", "in", "en", "un", "um", "em", "im"].map(|lead| format!("{lead} {rest}")),
        )
        .collect()
}

/// Levenshtein distance, in characters.
fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut diag = row[0];
        row[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let next = (diag + usize::from(ca != cb))
                .min(row[j] + 1)
                .min(row[j + 1] + 1);
            diag = row[j + 1];
            row[j + 1] = next;
        }
    }
    row[b.len()]
}

/// Whether `rest` (what followed the wake word) only asks to stop.
pub fn is_stop(rest: &str) -> bool {
    let norm = normalize(rest);
    norm.is_empty() || STOPS.contains(&norm.as_str())
}

/// The spellings to keep for `word` from what whisper wrote while the user
/// said it (`/talk wake`): each distinct transcript of at most three words
/// that is not the word itself.
pub fn learn(word: &str, heard: &[String]) -> Vec<String> {
    let base = normalize(word);
    let mut out: Vec<String> = Vec::new();
    for h in heard {
        let mut norm = normalize(h);
        // "Hey Jarvis" → "jarvis": lead-ins are not part of the word.
        while let Some((first, rest)) = norm.split_once(' ') {
            if LEAD_INS.contains(&first) {
                norm = rest.to_string();
            } else {
                break;
            }
        }
        if !norm.is_empty() && norm != base && norm.split(' ').count() <= 3 && !out.contains(&norm)
        {
            out.push(norm);
        }
    }
    out
}

/// Lowercase letters and digits, words separated by single spaces;
/// apostrophes vanish ("that's" → "thats"), other punctuation splits.
pub fn normalize(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c.is_alphanumeric() {
            out.extend(c.to_lowercase());
        } else if c != '\'' && c != '’' && !out.ends_with(' ') && !out.is_empty() {
            out.push(' ');
        }
    }
    out.trim_end().to_string()
}

/// A transcript as its original words and their normalized forms, so a
/// match on the normalized words can hand back the original text after it.
struct Words<'a> {
    raw: Vec<&'a str>,
    /// One entry per normalized word, with the index of its raw word.
    norm: Vec<String>,
    origin: Vec<usize>,
}

impl<'a> Words<'a> {
    fn of(text: &'a str) -> Self {
        let raw: Vec<&str> = text.split_whitespace().collect();
        let mut norm = Vec::new();
        let mut origin = Vec::new();
        for (i, w) in raw.iter().enumerate() {
            for piece in normalize(w).split(' ').filter(|p| !p.is_empty()) {
                norm.push(piece.to_string());
                origin.push(i);
            }
        }
        Self { raw, norm, origin }
    }

    /// The original text after normalized word `end` (exclusive), with
    /// leading punctuation dropped and the first letter capitalized.
    fn rest_after(&self, end: usize) -> String {
        let Some(&from) = self.origin.get(end) else {
            return String::new();
        };
        // A raw word split into several normalized ones ("Roci,what") is
        // cut at the matched part only when it starts a new raw word.
        let from = if end > 0 && self.origin[end - 1] == from {
            from + 1
        } else {
            from
        };
        let rest = self.raw.get(from..).unwrap_or_default().join(" ");
        let rest = rest.trim_start_matches(|c: char| !c.is_alphanumeric() && c != '"' && c != '\'');
        let mut chars = rest.chars();
        match chars.next() {
            Some(first) => first.to_uppercase().chain(chars).collect(),
            None => String::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roci() -> WakeWord {
        WakeWord::new("Roci", &[]).unwrap()
    }

    #[test]
    fn normalizes_words() {
        assert_eq!(normalize("  Hey, Roci! What's up?"), "hey roci whats up");
        assert_eq!(normalize("main.rs"), "main rs");
        assert_eq!(normalize("..."), "");
    }

    #[test]
    fn wakes_on_the_word_and_its_spellings() {
        let w = roci();
        assert_eq!(
            w.strip("Roci, what's in main.rs?").as_deref(),
            Some("What's in main.rs?")
        );
        assert_eq!(
            w.strip("Hey Rocky. Run the tests.").as_deref(),
            Some("Run the tests.")
        );
        assert_eq!(
            w.strip("Okay, Roxy, list the files").as_deref(),
            Some("List the files")
        );
        assert_eq!(w.strip("Rocinante, hello").as_deref(), Some("Hello"));
        assert_eq!(w.strip("Ro see, open it").as_deref(), Some("Open it"));
        // Just the word: awake, nothing to send yet.
        assert_eq!(w.strip("Roci.").as_deref(), Some(""));
        assert_eq!(w.strip("Hey Roci").as_deref(), Some(""));
    }

    #[test]
    fn ignores_speech_without_the_word_up_front() {
        let w = roci();
        assert_eq!(w.strip("run the tests"), None);
        assert_eq!(w.strip("I asked Rocky about it"), None);
        assert_eq!(w.strip("Rocinantes"), None);
        assert_eq!(w.strip(""), None);
    }

    #[test]
    fn interrupts_anywhere_but_not_on_rocinante() {
        let w = roci();
        assert_eq!(
            w.find_anywhere("and that is the plan Roci stop").as_deref(),
            Some("Stop")
        );
        assert_eq!(
            w.find_anywhere("I'm Rocinante, your assistant"),
            None,
            "replies say Rocinante"
        );
        assert!(is_stop("stop"));
        assert!(is_stop("Stop talking."));
        assert!(is_stop(""));
        assert!(!is_stop("make it blue instead"));
    }

    #[test]
    fn a_custom_word_with_learnt_spellings() {
        let w = WakeWord::new("Jarvis", &["travis".into(), "jar vis".into()]).unwrap();
        assert_eq!(w.word(), "Jarvis");
        assert_eq!(w.strip("Jarvis, status").as_deref(), Some("Status"));
        assert_eq!(w.strip("Travis status").as_deref(), Some("Status"));
        assert_eq!(w.strip("hey jar vis, status").as_deref(), Some("Status"));
        // Roci's spellings belong to Roci only.
        assert_eq!(w.strip("Rocky, status"), None);
        assert_eq!(w.strip("Rocinante, status"), None);
    }

    #[test]
    fn a_custom_word_survives_whispers_near_misses() {
        let w = WakeWord::new("Nkoyo", &[]).unwrap();
        // What whisper wrote for "Nkoyo, stop" over a reply.
        for heard in [
            "Nkoyo, stop.",
            "And Koyo, stop.",
            "And Kyo, stop.",
            "And Koya, stop.",
            "In Koyo, stop.",
            "Koyo stop",
            "N'Koyo, stop.",
            "N koyo stop",
            "Nkoya, stop.",
            "the cache is rebuilt and Kyo stop",
        ] {
            let rest = w.find_anywhere(heard);
            assert!(rest.as_deref().is_some_and(is_stop), "{heard}: {rest:?}");
        }
        assert_eq!(
            w.strip("And Koyo, run the tests").as_deref(),
            Some("Run the tests")
        );
        // Nothing near it.
        for heard in [
            "I looked through the project",
            "and the cache is rebuilt",
            "Tokyo",
            "and you know",
        ] {
            assert_eq!(w.find_anywhere(heard), None, "{heard}");
        }
    }

    #[test]
    fn over_a_reply_words_it_doesnt_say_get_one_more_letter() {
        let w = WakeWord::new("Nkoyo", &[]).unwrap();
        let reply = "He didn't fish for sport or for greed, but for the quietude.";
        // Heard live over a reply on a MacBook: "Kyoyo" is two letters off.
        let heard = "But for the quietude, the owner of Kyoyo.";
        assert_eq!(w.find_anywhere(heard), None);
        assert_eq!(w.find_over_reply(heard, reply), Some(String::new()));
        assert_eq!(
            w.find_over_reply("Kyoyo, stop the reply", reply),
            Some("Stop the reply".into())
        );
        // The reply's own words never pass for it, however close.
        assert_eq!(
            w.find_over_reply("We sailed to Tokyo.", "We sailed to Tokyo."),
            None
        );
        assert_eq!(w.find_over_reply("He sat by the hearth.", reply), None);
        // A four-letter form ("koyo") gets the letter too ("Joyo", heard
        // live), unless the reply says it; a shorter heard word doesn't.
        assert_eq!(w.find_over_reply("Joyo.", reply), Some(String::new()));
        assert_eq!(w.find_over_reply("Toyo is here", "Toyo is here"), None);
        assert_eq!(w.find_over_reply("oyo", ""), None);
        // The default word keeps its measured spellings, no near misses.
        let roci = WakeWord::new("Roci", &[]).unwrap();
        assert_eq!(roci.find_over_reply("Rokko, stop", ""), None);
    }

    #[test]
    fn short_custom_words_stay_exact() {
        let w = WakeWord::new("Nova", &[]).unwrap();
        assert_eq!(w.find_anywhere("now a stop"), None);
        assert_eq!(w.find_anywhere("over there"), None);
        assert_eq!(w.find_anywhere("Nova, stop").as_deref(), Some("Stop"));
        // Roci keeps its measured spellings and no more.
        assert_eq!(roci().find_anywhere("Rocko stop"), None);
    }

    #[test]
    fn edit_distances() {
        assert_eq!(edit_distance("nkoyo", "nkoyo"), 0);
        assert_eq!(edit_distance("andkyo", "andkoyo"), 1);
        assert_eq!(edit_distance("kyo", "nkoyo"), 2);
        assert_eq!(edit_distance("", "abc"), 3);
    }

    #[test]
    fn no_word_means_no_wake_word() {
        assert_eq!(WakeWord::new("  ", &[]), None);
    }

    #[test]
    fn learns_what_whisper_wrote() {
        let heard = vec![
            "Jarvis.".to_string(),
            "Travis!".to_string(),
            "Hey, Jar Vis".to_string(),
            "travis".to_string(),
            "I think it was Jarvis or something".to_string(),
        ];
        assert_eq!(learn("Jarvis", &heard), vec!["travis", "jar vis"]);
    }

    #[test]
    fn status_questions_are_recognized() {
        for q in [
            "Are you done?",
            "Roci, are you done?",
            "Roci are you done yet",
            "Rosie, are you finished?",
            "Hey, are you still there?",
            "Are you there?",
            "How's it going?",
            "Any update?",
            "What's taking so long?",
            "How much longer?",
            "Still working?",
            "Um, are you still thinking?",
            "Done yet?",
            "HOW LONG WILL THIS TAKE",
            "Hello?",
            "Okay, status update please.",
        ] {
            assert!(is_status_question(q), "{q}");
        }
        for not in [
            "Are you done with the tests? Then commit.",
            "Run the tests.",
            "How long is the file?",
            "What are you doing to the config file",
            "Roci",
            "",
            "stop",
            "Done. Now add docs.",
            "Done.",
        ] {
            assert!(!is_status_question(not), "{not}");
        }
    }
}
