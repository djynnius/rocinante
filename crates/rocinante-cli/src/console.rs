//! The keyboard and the prompt in line mode. The crew and the user's loops
//! work in the background, so they may ask or say something at any moment:
//! while a prompt waits for a line, or in the middle of a turn. One thread
//! reads the keyboard; each line answers the permission question on screen,
//! or goes to whoever is at the prompt.

use std::collections::VecDeque;
use std::io::Write as _;
use std::sync::{Arc, Mutex, MutexGuard};

use tokio::sync::{Notify, mpsc};
use uuid::Uuid;

use rocinante_core::agent::events::{FrontendReply, PermissionDecision};

#[derive(Clone)]
pub struct Console {
    state: Arc<Mutex<State>>,
    changed: Arc<Notify>,
    replies: mpsc::Sender<FrontendReply>,
}

#[derive(Default)]
struct State {
    /// The prompt on screen, waiting for a line.
    prompt: Option<&'static str>,
    /// Lines no one has asked for yet.
    lines: VecDeque<String>,
    /// Permission questions; the first one is on screen.
    questions: VecDeque<Question>,
    /// End of input.
    closed: bool,
}

struct Question {
    id: Uuid,
    /// The change it is about, and the question itself.
    text: String,
}

/// What a typed line says to a permission question; None when it isn't an
/// answer.
fn answer(line: &str) -> Option<PermissionDecision> {
    match line.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" => Some(PermissionDecision::Allow),
        "a" | "always" => Some(PermissionDecision::AlwaysAllow),
        "" | "n" | "no" => Some(PermissionDecision::Deny),
        _ => None,
    }
}

impl Console {
    /// Answers to permission questions go to `replies`.
    pub fn new(replies: mpsc::Sender<FrontendReply>) -> Self {
        Self {
            state: Arc::default(),
            changed: Arc::new(Notify::new()),
            replies,
        }
    }

    /// Read the keyboard until the program ends. Its own thread, not a
    /// runtime one: a read can't be cancelled, and the runtime would wait
    /// for it on the way out.
    pub fn read_keyboard(&self) {
        let console = self.clone();
        std::thread::spawn(move || {
            loop {
                let mut line = String::new();
                match std::io::stdin().read_line(&mut line) {
                    Ok(0) | Err(_) => break console.close(),
                    Ok(_) => console.typed(line),
                }
            }
        });
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// Show `prompt` and wait for a line; None at end of input.
    pub async fn line(&self, prompt: &'static str) -> Option<String> {
        show(prompt);
        self.state().prompt = Some(prompt);
        loop {
            // Made before looking, so a line typed in between is noticed.
            let changed = self.changed.notified();
            {
                let mut state = self.state();
                let line = state.lines.pop_front();
                if line.is_some() || state.closed {
                    state.prompt = None;
                    return line;
                }
            }
            changed.await;
        }
    }

    /// Ask whether a call may run. The answer goes out whenever it comes;
    /// nothing waits for it here.
    pub fn ask(&self, id: Uuid, text: String) {
        let mut state = self.state();
        state.questions.push_back(Question { id, text });
        if state.questions.len() == 1 {
            self.show_question(&mut state);
        }
    }

    /// Print something that comes from the background, keeping the prompt
    /// on the last line.
    pub fn aside(&self, print: impl FnOnce()) {
        let state = self.state();
        aside(&state, print);
    }

    fn typed(&self, line: String) {
        let mut state = self.state();
        if state.questions.is_empty() {
            state.lines.push_back(line);
            self.changed.notify_waiters();
            return;
        }
        match answer(&line) {
            Some(decision) => self.decide(&mut state, decision),
            // It is the next message, not a "no".
            None => {
                state.lines.push_back(line);
                self.changed.notify_waiters();
                println!("\x1b[90m(this still waits for y, a or n)\x1b[0m");
                show(&state.questions[0].text);
            }
        }
    }

    fn close(&self) {
        let mut state = self.state();
        state.closed = true;
        while !state.questions.is_empty() {
            self.reply(&mut state, PermissionDecision::Deny);
        }
        self.changed.notify_waiters();
    }

    /// Put the first question on screen. With a line typed ahead (a script
    /// on standard input), that is its answer.
    fn show_question(&self, state: &mut State) {
        let text = state.questions[0].text.clone();
        if state.prompt.is_some() {
            print!("\r\x1b[K");
        }
        show(&text);
        if state.closed {
            println!();
            self.decide(state, PermissionDecision::Deny);
        } else if let Some(decision) = state.lines.front().and_then(|l| answer(l)) {
            println!();
            state.lines.pop_front();
            self.decide(state, decision);
        }
    }

    /// Answer the question on screen, and show what comes next.
    fn decide(&self, state: &mut State, decision: PermissionDecision) {
        self.reply(state, decision);
        if !state.questions.is_empty() {
            self.show_question(state);
        } else if let Some(prompt) = state.prompt {
            show(prompt);
        }
    }

    fn reply(&self, state: &mut State, decision: PermissionDecision) {
        if let Some(question) = state.questions.pop_front() {
            // Never full in practice: one reply per question someone waits
            // on.
            let _ = self.replies.try_send(FrontendReply::Permission {
                request_id: question.id,
                decision,
            });
        }
    }
}

fn aside(state: &State, print: impl FnOnce()) {
    let waiting = state
        .questions
        .front()
        .map(|q| q.text.as_str())
        .or(state.prompt);
    if waiting.is_some() {
        print!("\r\x1b[K");
    }
    print();
    if let Some(waiting) = waiting {
        show(waiting);
    }
}

fn show(prompt: &str) {
    print!("{prompt}");
    std::io::stdout().flush().ok();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn console() -> (Console, mpsc::Receiver<FrontendReply>) {
        let (tx, rx) = mpsc::channel(16);
        (Console::new(tx), rx)
    }

    fn decided(rx: &mut mpsc::Receiver<FrontendReply>) -> Option<(Uuid, PermissionDecision)> {
        match rx.try_recv() {
            Ok(FrontendReply::Permission {
                request_id,
                decision,
            }) => Some((request_id, decision)),
            _ => None,
        }
    }

    /// A prompt that is on screen and waiting.
    async fn at_prompt(c: &Console) -> tokio::task::JoinHandle<Option<String>> {
        let console = c.clone();
        let line = tokio::spawn(async move { console.line("> ").await });
        while c.state().prompt.is_none() {
            tokio::task::yield_now().await;
        }
        line
    }

    #[tokio::test]
    async fn a_question_at_the_prompt_takes_the_answer_and_the_prompt_the_rest() {
        let (c, mut rx) = console();
        let line = at_prompt(&c).await;
        let id = Uuid::new_v4();
        c.ask(id, "run ls? ".into());
        c.typed("y\n".into());
        assert_eq!(decided(&mut rx), Some((id, PermissionDecision::Allow)));
        assert!(!line.is_finished(), "the prompt still waits");
        c.typed("hello\n".into());
        assert_eq!(line.await.unwrap().as_deref(), Some("hello\n"));
    }

    #[tokio::test]
    async fn a_message_typed_past_a_question_is_not_lost_nor_a_no() {
        let (c, mut rx) = console();
        let line = at_prompt(&c).await;
        let id = Uuid::new_v4();
        c.ask(id, "run ls? ".into());
        c.typed("what is this loop doing?\n".into());
        assert_eq!(
            line.await.unwrap().as_deref(),
            Some("what is this loop doing?\n")
        );
        assert_eq!(decided(&mut rx), None, "still open");
        c.typed("a\n".into());
        assert_eq!(
            decided(&mut rx),
            Some((id, PermissionDecision::AlwaysAllow))
        );
    }

    #[test]
    fn during_a_turn_questions_are_answered_one_by_one_in_order() {
        let (c, mut rx) = console();
        let (one, two) = (Uuid::new_v4(), Uuid::new_v4());
        c.ask(one, "one? ".into());
        c.ask(two, "two? ".into());
        c.typed("y\n".into());
        assert_eq!(decided(&mut rx), Some((one, PermissionDecision::Allow)));
        assert_eq!(decided(&mut rx), None, "one answer, one question");
        // A message typed ahead waits for the prompt.
        c.typed("and then commit\n".into());
        assert_eq!(decided(&mut rx), None);
        c.typed("\n".into());
        assert_eq!(decided(&mut rx), Some((two, PermissionDecision::Deny)));
        assert_eq!(c.state().lines, ["and then commit\n"]);
    }

    #[test]
    fn a_script_can_answer_ahead_and_end_of_input_is_a_no() {
        let (c, mut rx) = console();
        c.typed("y\n".into());
        let one = Uuid::new_v4();
        c.ask(one, "one? ".into());
        assert_eq!(decided(&mut rx), Some((one, PermissionDecision::Allow)));
        let two = Uuid::new_v4();
        c.ask(two, "two? ".into());
        c.close();
        assert_eq!(decided(&mut rx), Some((two, PermissionDecision::Deny)));
        let three = Uuid::new_v4();
        c.ask(three, "three? ".into());
        assert_eq!(decided(&mut rx), Some((three, PermissionDecision::Deny)));
    }

    #[tokio::test]
    async fn end_of_input_ends_the_prompt_after_the_last_line() {
        let (c, _rx) = console();
        c.typed("last\n".into());
        c.close();
        assert_eq!(c.line("> ").await.as_deref(), Some("last\n"));
        assert_eq!(c.line("> ").await, None);
    }
}
