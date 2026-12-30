//! What a `/loop` line asks for, read without a model: the plain forms
//! (`5m check the build`, `stop 2`, `listen on port 8082 …`) and the same
//! things said in everyday words. What can't be read here goes to ashford.

use std::path::Path;
use std::time::Duration;

use crate::interval;

/// Something to listen to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// A port on this machine.
    Port(u16),
    /// A command that prints a line when something happens.
    Command(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Which {
    All,
    Ids(Vec<u32>),
    /// "stop": the one there is.
    TheOne,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Request {
    List,
    Stop(Which),
    Every {
        every: Duration,
        task: String,
    },
    Listen {
        source: Source,
        task: String,
    },
    /// Understood, but it can't start as written: what to tell the user.
    Say(String),
    /// Ashford works it out.
    Unclear,
}

/// What the request can be checked against.
pub(crate) struct Around<'a> {
    pub has_program: fn(&str) -> bool,
    pub cwd: &'a Path,
}

/// The longest interval: a month.
const MAX_EVERY: Duration = Duration::from_secs(30 * 24 * 3600);

const LISTEN_HINT: &str = "Listen to what? For example: `/loop listen on localhost port 8082 for new messages`, `/loop listen to signal-cli for new messages`, or a command in backticks: `` /loop listen `tail -F app.log` and tell me about errors ``.";

/// Read a whole `/loop` line (what follows `/loop`).
pub(crate) fn read(text: &str, around: &Around) -> Request {
    let text = text.trim();
    if let Some(known) = read_control(text) {
        return known;
    }
    // `5m check the build`
    let (first, rest) = split_word(text);
    if let Some(every) = compact(&bare(first)) {
        return every_request(every, rest);
    }
    let text = without_lead_in(text);
    if starts_with_listen(text) {
        return read_listen(text, around);
    }
    match find_interval(text) {
        Some(Found::Every { every, task }) => every_request(every, &task),
        Some(Found::ClockTime) | None => Request::Unclear,
    }
}

/// Listing and stopping loops, in any wording: the only things a message to
/// `@ashford` is read for here.
pub(crate) fn read_control(text: &str) -> Option<Request> {
    let spaced = text.replace(',', " ").replace("ashford#", "#");
    let words: Vec<String> = spaced
        .split_whitespace()
        .map(bare)
        .filter(|w| !w.is_empty())
        .collect();
    if words.is_empty() {
        return Some(Request::List);
    }
    if let Some(which) = stop_words(&words) {
        return Some(Request::Stop(which));
    }
    let asks = words.iter().any(|w| LIST.contains(&w.as_str()));
    let only = words
        .iter()
        .all(|w| LIST.contains(&w.as_str()) || FILLER.contains(&w.as_str()));
    (asks && only).then_some(Request::List)
}

const LIST: &[&str] = &[
    "list", "show", "status", "ls", "active", "running", "loops", "what", "which", "?",
];

/// Words that change nothing in "show me all the active loops, please".
const FILLER: &[&str] = &[
    "a",
    "all",
    "an",
    "and",
    "any",
    "are",
    "ashford",
    "at",
    "can",
    "could",
    "current",
    "currently",
    "do",
    "for",
    "get",
    "give",
    "going",
    "got",
    "have",
    "how",
    "i",
    "in",
    "is",
    "it",
    "just",
    "let",
    "loop",
    "many",
    "me",
    "moment",
    "my",
    "now",
    "of",
    "off",
    "on",
    "one",
    "our",
    "please",
    "right",
    "see",
    "still",
    "tell",
    "that",
    "the",
    "them",
    "there",
    "these",
    "this",
    "those",
    "to",
    "turn",
    "up",
    "want",
    "we",
    "with",
    "would",
    "you",
    "your",
];

const STOP: &[&str] = &[
    "stop",
    "cancel",
    "delete",
    "remove",
    "kill",
    "end",
    "quit",
    "terminate",
    "drop",
    "clear",
    "rm",
    "disable",
    "halt",
];

/// "stop", "cancel loop 2", "please delete #1 and #3", "kill 1-3", "remove
/// all loops". None when there is any word that isn't about stopping loops
/// ("stop the server when …" is a task).
fn stop_words(words: &[String]) -> Option<Which> {
    if !words.iter().any(|w| STOP.contains(&w.as_str())) && !is_turn_off(words) {
        return None;
    }
    let mut ids = Vec::new();
    let mut all = false;
    for (i, word) in words.iter().enumerate() {
        let word = word.as_str();
        if let Some(range) = id_range(word) {
            ids.extend(range);
        } else if let Some(n) = number_word(word)
            && (n > 1 || i > 0 && matches!(words[i - 1].as_str(), "loop" | "number"))
        {
            ids.push(n);
        } else if matches!(word, "all" | "every" | "everything" | "both") {
            all = true;
        } else if !STOP.contains(&word)
            && !FILLER.contains(&word)
            && !matches!(
                word,
                "loops" | "number" | "no" | "id" | "active" | "running"
            )
        {
            return None;
        }
    }
    ids.sort_unstable();
    ids.dedup();
    Some(match (ids.is_empty(), all) {
        (false, _) => Which::Ids(ids),
        (true, true) => Which::All,
        (true, false) => Which::TheOne,
    })
}

fn is_turn_off(words: &[String]) -> bool {
    words.iter().any(|w| w == "turn") && words.iter().any(|w| w == "off")
}

/// `2`, `#2`, `1-3`.
fn id_range(word: &str) -> Option<Vec<u32>> {
    let word = word.trim_start_matches('#');
    if let Ok(n) = word.parse::<u32>() {
        return Some(vec![n]);
    }
    let (a, b) = word.split_once('-')?;
    let a: u32 = a.parse().ok()?;
    let b: u32 = b.trim_start_matches('#').parse().ok()?;
    (a <= b && b - a < 1000).then(|| (a..=b).collect())
}

fn number_word(word: &str) -> Option<u32> {
    const WORDS: [&str; 12] = [
        "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten", "eleven",
        "twelve",
    ];
    let small = WORDS.iter().position(|w| *w == word).map(|i| i as u32 + 1);
    small.or(match word {
        "fifteen" => Some(15),
        "twenty" => Some(20),
        "thirty" => Some(30),
        "forty" => Some(40),
        "fortyfive" | "forty-five" => Some(45),
        "sixty" => Some(60),
        "ninety" => Some(90),
        _ => None,
    })
}

fn every_request(every: Duration, task: &str) -> Request {
    let task = tidy_task(task);
    let shown = interval::display(every);
    if every < interval::MIN {
        return Request::Say(format!(
            "{shown} is too short: a loop runs at most every {}.",
            interval::display(interval::MIN)
        ));
    }
    if every > MAX_EVERY {
        return Request::Say("That interval is too long: a loop runs at least every 30 days, and ends with this session.".into());
    }
    if task.is_empty() {
        return Request::Say(format!(
            "Every {shown}, do what? For example: `/loop {shown} check git status`."
        ));
    }
    Request::Every { every, task }
}

// ------------------------------------------------------------- words

fn split_word(text: &str) -> (&str, &str) {
    match text.split_once(char::is_whitespace) {
        Some((first, rest)) => (first, rest.trim()),
        None => (text, ""),
    }
}

/// A word without the punctuation around it, lowercase.
fn bare(word: &str) -> String {
    let word = word.trim_matches(|c: char| matches!(c, ',' | '.' | '!' | ';' | ':' | '"' | '\''));
    let word = if word.chars().count() > 1 {
        word.trim_end_matches('?')
    } else {
        word
    };
    word.to_lowercase()
}

/// `text` after "i want you to", "please", "can you", …: what is asked for.
fn without_lead_in(text: &str) -> &str {
    const LEAD_INS: &[&str] = &[
        "please",
        "hey",
        "hi",
        "ok",
        "okay",
        "ashford",
        "can you",
        "could you",
        "would you",
        "will you",
        "i want you to",
        "i want to",
        "i need you to",
        "i need to",
        "i would like you to",
        "i would like to",
        "i'd like you to",
        "i'd like to",
        "you should",
        "set up a loop to",
        "set up a loop that",
        "start a loop to",
        "start a loop that",
        "create a loop to",
        "create a loop that",
        "make a loop to",
        "make a loop that",
        "run a loop to",
        "run a loop that",
        "a loop to",
        "a loop that",
        "just",
        "to",
        "and",
    ];
    let mut text = text.trim();
    'again: loop {
        for lead in LEAD_INS {
            if let Some(head) = text.get(..lead.len())
                && head.eq_ignore_ascii_case(lead)
            {
                let rest = &text[lead.len()..];
                if rest.starts_with(|c: char| c.is_whitespace() || matches!(c, ',' | ':')) {
                    text = rest
                        .trim_start_matches(|c: char| c.is_whitespace() || matches!(c, ',' | ':'));
                    continue 'again;
                }
            }
        }
        return text;
    }
}

/// The task as a sentence of its own once the interval is cut out of it.
fn tidy_task(task: &str) -> String {
    let joined = task.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut task = without_lead_in(&joined);
    loop {
        let before = task;
        task = task.trim_matches(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | ':'));
        for tail in [" and", " then"] {
            task = task.strip_suffix(tail).unwrap_or(task);
        }
        if task == before {
            break;
        }
    }
    // Only a full stop or a stray "and" left.
    if task.chars().any(char::is_alphanumeric) && !matches!(task, "and" | "to" | "please") {
        task.to_string()
    } else {
        String::new()
    }
}

// --------------------------------------------------------- intervals

enum Found {
    Every {
        every: Duration,
        task: String,
    },
    /// "every day at 9am": loops keep intervals, not clock times.
    ClockTime,
}

struct Word<'a> {
    start: usize,
    end: usize,
    text: String,
    raw: &'a str,
}

fn words_of(text: &str) -> Vec<Word<'_>> {
    let mut out = Vec::new();
    let mut at = 0;
    for raw in text.split_whitespace() {
        // split_whitespace gives subslices in order.
        let start = at + text[at..].find(raw).unwrap_or(0);
        let end = start + raw.len();
        at = end;
        out.push(Word {
            start,
            end,
            text: bare(raw),
            raw,
        });
    }
    out
}

/// "every 5 minutes", "each hour", "very 5mins" (a typo), "once a day",
/// "3 times an hour", "hourly", or a bare "5m" at the end: the interval,
/// and the text without it.
fn find_interval(text: &str) -> Option<Found> {
    let words = words_of(text);
    let at = |i: usize| words.get(i).map(|w| w.text.as_str());
    for i in 0..words.len() {
        let (every, used) = match words[i].text.as_str() {
            "every" | "each" | "evry" | "evey" | "ever" | "per" | "eveyr" | "evert" => {
                match amount(&words[i + 1..]) {
                    Some((d, n)) => (d, n + 1),
                    None => continue,
                }
            }
            // "very 5mins", but not "a very 5-star site".
            "very" if at(i + 1).is_some_and(|w| w.starts_with(|c: char| c.is_ascii_digit())) => {
                match amount(&words[i + 1..]) {
                    Some((d, n)) => (d, n + 1),
                    None => continue,
                }
            }
            "once" | "twice" if matches!(at(i + 1), Some("a" | "an" | "per" | "every")) => {
                match at(i + 2).and_then(unit) {
                    Some(d) => (if words[i].text == "twice" { d / 2 } else { d }, 3),
                    None => continue,
                }
            }
            "times" | "time"
                if i > 0 && matches!(at(i + 1), Some("a" | "an" | "per" | "every")) =>
            {
                let n = words[i - 1]
                    .text
                    .parse()
                    .ok()
                    .or(number_word(&words[i - 1].text));
                match (n, at(i + 2).and_then(unit)) {
                    (Some(n), Some(d)) if n > 0 => {
                        return Some(cut(text, &words, i - 1, 4, d / n));
                    }
                    _ => continue,
                }
            }
            "hourly" if i == 0 || i + 1 == words.len() => (Duration::from_secs(3600), 1),
            "daily" if i == 0 || i + 1 == words.len() => (Duration::from_secs(86_400), 1),
            // "check the site 5m"
            w if i > 0 && i + 1 == words.len() && w.ends_with(|c: char| c.is_alphabetic()) => {
                match compact(w) {
                    Some(d) => (d, 1),
                    None => continue,
                }
            }
            _ => continue,
        };
        return Some(cut(text, &words, i, used, every));
    }
    None
}

/// The interval at words `from..from + used`, and the text around it.
fn cut(text: &str, words: &[Word], from: usize, used: usize, every: Duration) -> Found {
    let last = &words[from + used - 1];
    // "every day at 9am", "every hour from 9 to 5".
    if every >= Duration::from_secs(3600)
        && let [preposition, when, ..] = &words[from + used..]
        && matches!(
            preposition.text.as_str(),
            "at" | "from" | "between" | "around"
        )
        && (when.text.starts_with(|c: char| c.is_ascii_digit())
            || matches!(when.text.as_str(), "noon" | "midnight"))
    {
        return Found::ClockTime;
    }
    // "run it once every 5 minutes", "at least every hour".
    let mut start = words[from].start;
    if from > 0 && matches!(words[from - 1].text.as_str(), "once" | "again") {
        start = words[from - 1].start;
    }
    if from > 1
        && words[from - 2].text == "at"
        && matches!(words[from - 1].text.as_str(), "least" | "most")
    {
        start = words[from - 2].start;
    }
    let keep = last
        .raw
        .rfind(|c: char| c.is_alphanumeric())
        .map_or(last.end, |i| last.start + i + 1);
    Found::Every {
        every,
        task: format!("{} {}", &text[..start], &text[keep..]),
    }
}

/// "5 minutes", "5mins", "an hour", "half an hour", "other day", "1 hour
/// and 30 minutes", "1h30m": how long, and how many words it took.
fn amount(words: &[Word]) -> Option<(Duration, usize)> {
    let (mut total, mut used) = one_amount(words)?;
    loop {
        let mut next = used;
        if words.get(next).is_some_and(|w| w.text == "and") {
            next += 1;
        }
        // Only a number carries on ("every hour and a half" is rare; "every
        // hour and a report" isn't).
        let more = words
            .get(next)
            .filter(|w| w.text.starts_with(|c: char| c.is_ascii_digit()))
            .and_then(|_| one_amount(&words[next..]));
        match more {
            Some((d, n)) if d < total => {
                total += d;
                used = next + n;
            }
            _ => return Some((total, used)),
        }
    }
}

fn one_amount(words: &[Word]) -> Option<(Duration, usize)> {
    let at = |i: usize| words.get(i).map(|w| w.text.as_str());
    let first = at(0)?;
    if let Some(d) = compact(first) {
        return Some((d, 1));
    }
    if let Some(d) = unit(first) {
        return Some((d, 1));
    }
    let of = |i: usize| if at(i) == Some("of") { i + 1 } else { i };
    match first {
        "a" | "an" | "single" => at(1).and_then(unit).map(|d| (d, 2)),
        "other" => at(1).and_then(unit).map(|d| (d * 2, 2)),
        "couple" => {
            let i = of(1);
            at(i).and_then(unit).map(|d| (d * 2, i + 1))
        }
        "half" => {
            let i = if matches!(at(1), Some("a" | "an")) {
                2
            } else {
                1
            };
            at(i).and_then(unit).map(|d| (d / 2, i + 1))
        }
        _ => {
            let n = first
                .parse::<f64>()
                .ok()
                .or(number_word(first).map(f64::from))
                .filter(|n| *n > 0.0 && *n < 1e6)?;
            // "every 5-minute", "every 5 mins"
            at(1).and_then(unit).map(|d| (d.mul_f64(n), 2))
        }
    }
}

fn unit(word: &str) -> Option<Duration> {
    let secs = match word {
        "s" | "sec" | "secs" | "second" | "seconds" => 1,
        "m" | "min" | "mins" | "minute" | "minutes" | "minuet" | "minuets" | "minutes'" => 60,
        "h" | "hr" | "hrs" | "hour" | "hours" => 3600,
        "d" | "day" | "days" => 86_400,
        "week" | "weeks" => 7 * 86_400,
        _ => return None,
    };
    Some(Duration::from_secs(secs))
}

/// `30s`, `5mins`, `1h30m`, `1.5h`, `5-minute`: a number and its unit in one
/// word.
fn compact(word: &str) -> Option<Duration> {
    let mut total = Duration::ZERO;
    let mut rest = word;
    while !rest.is_empty() {
        let digits = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .filter(|n| *n > 0)?;
        let n: f64 = rest[..digits].parse().ok()?;
        rest = rest[digits..].trim_start_matches('-');
        let end = rest
            .find(|c: char| !c.is_alphabetic())
            .unwrap_or(rest.len());
        total += unit(&rest[..end])?.checked_mul(1)?.mul_f64(n.min(1e6));
        rest = &rest[end..];
    }
    (total > Duration::ZERO).then_some(total)
}

// --------------------------------------------------------- listening

fn is_listen(word: &str) -> bool {
    matches!(
        word,
        "listen" | "listening" | "listens" | "lisen" | "listne" | "lsiten"
    )
}

/// "listen …", "start listening …", "keep listening …".
fn starts_with_listen(text: &str) -> bool {
    let mut words = text.split_whitespace().map(bare);
    match words.next() {
        Some(w) if is_listen(&w) => true,
        Some(w) if matches!(w.as_str(), "start" | "keep" | "begin") => {
            words.next().is_some_and(|w| is_listen(&w))
        }
        _ => false,
    }
}

fn read_listen(text: &str, around: &Around) -> Request {
    // `listen `tail -F app.log` and tell me about errors`
    if let Some((_, rest)) = text.split_once('`')
        && let Some((command, after)) = rest.split_once('`')
        && !command.trim().is_empty()
    {
        let task = tidy_task(after);
        return Request::Listen {
            source: Source::Command(command.trim().to_string()),
            task: if task.is_empty() {
                "tell me what it says".into()
            } else {
                task
            },
        };
    }
    let words = words_of(text);
    if words
        .iter()
        .skip(1)
        .all(|w| FILLER.contains(&w.text.as_str()))
    {
        return Request::Say(LISTEN_HINT.into());
    }
    let has = |word: &str| words.iter().any(|w| w.text == word);
    let task = text.to_string();
    if !has("udp")
        && let Some(port) = port_in(&words)
    {
        return match port {
            Ok(port) => Request::Listen {
                source: Source::Port(port),
                task,
            },
            Err(said) => Request::Say(said),
        };
    }
    if has("signal-cli")
        || has("signal")
            && ["cli", "api", "message", "messages", "app"]
                .iter()
                .any(|w| has(w))
    {
        if !(around.has_program)("signal-cli") {
            return Request::Say("signal-cli isn't installed, or isn't on your PATH. Install it and link your Signal account (https://github.com/AsamK/signal-cli), then run this again.".into());
        }
        let account = words
            .iter()
            .map(|w| w.text.as_str())
            .find(|w| is_phone_number(w));
        return Request::Listen {
            source: Source::Command(signal_command(account)),
            task,
        };
    }
    // `listen to app.log for errors`
    if let Some(file) = words
        .iter()
        .skip(1)
        .map(|w| w.raw.trim_matches(|c| matches!(c, ',' | '"' | '\'')))
        .find(|w| around.cwd.join(w).is_file())
    {
        return Request::Listen {
            source: Source::Command(format!("tail -n 0 -F {}", crate::tools::shell_quote(file))),
            task,
        };
    }
    Request::Unclear
}

/// Returns after each message, so signal-cli lets go of the account while
/// the loop deals with it: a reply (`signal-cli send`) needs it free.
fn signal_command(account: Option<&str>) -> String {
    let account = account.map(|a| format!("-a {a} ")).unwrap_or_default();
    format!("signal-cli {account}-o json receive --timeout 3600 --max-messages 1")
}

fn is_phone_number(word: &str) -> bool {
    word.strip_prefix('+')
        .is_some_and(|d| (7..=15).contains(&d.len()) && d.bytes().all(|b| b.is_ascii_digit()))
}

/// The port named in the request, or what is wrong with it. None when there
/// is none, or it is another machine's.
fn port_in(words: &[Word]) -> Option<Result<u16, String>> {
    let digits = |w: &str| -> Option<String> {
        let w = w.trim_start_matches([':', '#']);
        (!w.is_empty() && w.bytes().all(|b| b.is_ascii_digit())).then(|| w.to_string())
    };
    for (i, word) in words.iter().enumerate() {
        let next = |n: usize| words.get(i + n).map(|w| w.text.as_str());
        let here = word.text.as_str();
        let found = if matches!(here, "port" | "ports") {
            match next(1) {
                Some("number" | "no" | "#") => next(2).and_then(digits),
                w => w.and_then(digits),
            }
        } else if let Some(rest) = here.strip_prefix("port:").or(here.strip_prefix("port=")) {
            digits(rest)
        } else if matches!(here, "localhost" | "127.0.0.1" | "0.0.0.0") {
            next(1).and_then(digits)
        } else {
            let address = here
                .trim_start_matches("http://")
                .trim_start_matches("tcp://");
            let local = ["localhost:", "127.0.0.1:", "0.0.0.0:", "[::1]:", ":"]
                .iter()
                .find_map(|host| address.strip_prefix(host));
            match local {
                Some(rest) => digits(rest.split('/').next().unwrap_or("")),
                // `listen on 8082`
                None if i > 0
                    && here.len() >= 2
                    && (is_listen(&words[i - 1].text)
                        || matches!(words[i - 1].text.as_str(), "on" | "to")
                            && i > 1
                            && is_listen(&words[i - 2].text)) =>
                {
                    digits(here)
                }
                None => None,
            }
        };
        if let Some(found) = found {
            return Some(check_port(&found));
        }
    }
    None
}

fn check_port(digits: &str) -> Result<u16, String> {
    match digits.parse::<u16>() {
        Ok(port) if port > 0 => Ok(port),
        _ => {
            let guess = digits
                .get(..4)
                .filter(|_| digits.len() > 4 && !digits.starts_with('0'))
                .map(|g| format!(" Did you mean {g}?"))
                .unwrap_or_default();
            Err(format!(
                "There is no port {digits}: ports go from 1 to 65535.{guess} Nothing is listening yet; run it again with the right port."
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(text: &str) -> Request {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("app.log"), "").unwrap();
        read(
            text,
            &Around {
                has_program: |p| p == "signal-cli",
                cwd: dir.path(),
            },
        )
    }

    fn every(secs: u64, task: &str) -> Request {
        Request::Every {
            every: Duration::from_secs(secs),
            task: task.into(),
        }
    }

    #[test]
    fn the_plain_form_still_reads() {
        assert_eq!(ask("5m check git status"), every(300, "check git status"));
        assert_eq!(ask("1h30m poll ci"), every(5400, "poll ci"));
        assert_eq!(ask("30s ping"), every(30, "ping"));
    }

    #[test]
    fn intervals_read_from_everyday_words() {
        for (said, secs, task) in [
            (
                "i want you to check the wensite very 5mins",
                300,
                "check the wensite",
            ),
            (
                "I want you to check https://example.com every 5 minutes.",
                300,
                "check https://example.com .",
            ),
            ("every 10 minutes, run the tests", 600, "run the tests"),
            (
                "check the build every minute and tell me when it fails",
                60,
                "check the build and tell me when it fails",
            ),
            (
                "please look at the queue each hour",
                3600,
                "look at the queue",
            ),
            (
                "can you ping the api every half an hour",
                1800,
                "ping the api",
            ),
            (
                "summarize new commits once a day",
                86_400,
                "summarize new commits",
            ),
            ("check mail twice an hour", 1800, "check mail"),
            ("check mail 4 times an hour", 900, "check mail"),
            ("run the linter hourly", 3600, "run the linter"),
            ("check the site 5m", 300, "check the site"),
            (
                "every other hour water the plants",
                7200,
                "water the plants",
            ),
            ("poll it every 1 hour and 30 minutes", 5400, "poll it"),
            ("poll it every two hours", 7200, "poll it"),
            ("read every file every 10 min", 600, "read every file"),
        ] {
            let got = ask(said);
            let Request::Every { every, task: t } = &got else {
                panic!("{said}: {got:?}");
            };
            assert_eq!(every.as_secs(), secs, "{said}");
            assert_eq!(
                t.trim_end_matches([' ', '.']),
                task.trim_end_matches([' ', '.']),
                "{said}"
            );
        }
    }

    #[test]
    fn what_has_no_interval_or_needs_a_clock_goes_to_ashford() {
        for said in [
            "check the website",
            "whenever a file changes run the tests",
            "send the report every day at 9am",
            "look at every file",
            "watch the log for errors",
            "5x do things",
        ] {
            assert_eq!(ask(said), Request::Unclear, "{said}");
        }
    }

    #[test]
    fn an_interval_alone_or_too_short_is_answered() {
        assert!(matches!(ask("5m"), Request::Say(s) if s.starts_with("Every 5m, do what?")));
        assert!(matches!(ask("2s ping"), Request::Say(s) if s.contains("at most every 5s")));
        assert!(matches!(ask("ping it every second"), Request::Say(_)));
        assert!(matches!(ask("ping it every 90 days"), Request::Say(_)));
    }

    #[test]
    fn listing_reads_in_any_wording() {
        for said in [
            "",
            "list",
            "status",
            "show active loops",
            "show me all the active loops please",
            "which loops are running?",
            "what loops do i have",
        ] {
            assert_eq!(read_control(said), Some(Request::List), "{said}");
        }
        for said in ["why did it fail?", "show me the log", "what is on port 80"] {
            assert_eq!(read_control(said), None, "{said}");
        }
    }

    #[test]
    fn stopping_reads_in_any_wording() {
        for (said, which) in [
            ("stop", Which::TheOne),
            ("cancel the loop", Which::TheOne),
            ("stop 2", Which::Ids(vec![2])),
            ("cancel loop 2", Which::Ids(vec![2])),
            ("please delete loop #3", Which::Ids(vec![3])),
            ("remove loops 1, 2 and 4", Which::Ids(vec![1, 2, 4])),
            ("kill 1-3", Which::Ids(vec![1, 2, 3])),
            ("stop loop two", Which::Ids(vec![2])),
            ("stop loop one", Which::Ids(vec![1])),
            ("turn off loop 5", Which::Ids(vec![5])),
            ("stop ashford#2", Which::Ids(vec![2])),
            ("cancel all loops", Which::All),
            ("remove everything", Which::All),
        ] {
            assert_eq!(read_control(said), Some(Request::Stop(which)), "{said}");
        }
        // A task that starts with "stop" is a task.
        assert_eq!(
            ask("stop the dev server if it hangs, every 5m"),
            every(300, "stop the dev server if it hangs")
        );
        assert_eq!(read_control("stop the dev server"), None);
    }

    #[test]
    fn a_local_port_reads_however_it_is_written() {
        for said in [
            "listen on localhost port 8082 for any new message",
            "listen on port 8082",
            "listen to localhost:8082 for webhooks",
            "listen on http://127.0.0.1:8082/hook",
            "listen on 8082",
            "i want you to listen on port number 8082 and tell me what arrives",
            "start listening on :8082",
        ] {
            assert!(
                matches!(
                    ask(said),
                    Request::Listen {
                        source: Source::Port(8082),
                        ..
                    }
                ),
                "{said}: {:?}",
                ask(said)
            );
        }
        assert_eq!(
            ask("listen on example.com:8082"),
            Request::Unclear,
            "another machine's port isn't ours to open"
        );
    }

    #[test]
    fn a_port_that_cannot_exist_is_named() {
        let Request::Say(said) = ask("listen on localhost port 80821 for any new message") else {
            panic!("80821 is no port");
        };
        assert!(
            said.contains("no port 80821") && said.contains("Did you mean 8082?"),
            "{said}"
        );
        assert!(matches!(ask("listen on port 0"), Request::Say(_)));
    }

    #[test]
    fn signal_a_file_and_a_command_can_be_listened_to() {
        let command = |said: &str| match ask(said) {
            Request::Listen {
                source: Source::Command(c),
                task,
            } => (c, task),
            other => panic!("{said}: {other:?}"),
        };
        let (c, task) = command("listen to signal cli for new messages");
        assert_eq!(
            c,
            "signal-cli -o json receive --timeout 3600 --max-messages 1"
        );
        assert_eq!(task, "listen to signal cli for new messages");
        let (c, _) = command("listen to signal messages for +15551234567");
        assert!(c.starts_with("signal-cli -a +15551234567 -o json"), "{c}");
        let (c, _) = command("listen to app.log for errors");
        assert_eq!(c, "tail -n 0 -F 'app.log'");
        let (c, task) = command("listen `tail -F app.log` and tell me about errors");
        assert_eq!(c, "tail -F app.log");
        assert_eq!(task, "tell me about errors");
        let (_, task) = command("listen to `nc -l 9000`");
        assert_eq!(task, "tell me what it says");

        assert!(matches!(ask("listen"), Request::Say(s) if s.starts_with("Listen to what?")));
        assert_eq!(ask("listen to the telegram bot"), Request::Unclear);
        let missing = read(
            "listen to signal-cli for new messages",
            &Around {
                has_program: |_| false,
                cwd: Path::new("/nonexistent"),
            },
        );
        assert!(matches!(missing, Request::Say(s) if s.contains("isn't installed")));
    }
}
