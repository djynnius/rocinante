//! Elm-style core: Model ([`App`]) + [`Msg`] + [`App::update`], no terminal
//! I/O. Side effects are returned as [`Effect`]s for the event loop to run,
//! which keeps every state transition unit-testable.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthChar;
use uuid::Uuid;

use rocinante_core::agent::events::{
    Addr, AgentEvent, AskedQuestion, CrewEvent, MemberStatus, PermissionDecision, QuestionAnswer,
    SLOT_WAIT_TAG, ScrutinyKind,
};
use rocinante_core::config::{AnswerScrutiny, Mode, ScrutinyShow};
use rocinante_core::interval;
use rocinante_core::wake::{self, WakeWord};
use rocinante_providers::Effort;

// The markdown renderer lives in its own file. Declared here (rather than in
// `lib.rs`, which another workstream owns) via `#[path]` so this crate builds
// standalone; the module is only used by the transcript pipeline below.
#[path = "markdown.rs"]
mod markdown;

pub const INPUT_HEIGHT: u16 = 3;
/// Input content rows before the box stops growing and scrolls vertically.
pub const MAX_INPUT_ROWS: usize = 8;
pub const STATUS_HEIGHT: u16 = 1;
/// Status pane (sidebar) width when visible.
pub const SIDEBAR_WIDTH: u16 = 30;
/// Context pane width.
pub const CONTEXT_PANE_WIDTH: u16 = 48;
/// Collaborate pane: at least this wide, else 40% of the frame.
pub const COLLABORATE_MIN_WIDTH: u16 = 44;
/// Blank columns between the transcript and the sidebar (separation by
/// space, not a divider line).
pub const SIDEBAR_GAP: u16 = 2;
/// Outer margin around the chat view so text never hugs the terminal edge.
pub const MARGIN_X: u16 = 2;
pub const MARGIN_Y: u16 = 1;
/// Minimum frame width for the sidebar to appear.
pub const SIDEBAR_MIN_FRAME: u16 = 96;
/// Second Ctrl+C within this window quits.
pub const QUIT_WINDOW: Duration = Duration::from_secs(1);
/// Progress lines shown under a still-running tool card.
const PROGRESS_TAIL: usize = 3;

#[derive(Debug, Clone, PartialEq)]
pub enum Cell {
    User(String),
    Assistant(String),
    /// Streaming model reasoning; rendered dim, never part of history.
    Thinking(String),
    /// A draft answer awaiting review; rendered like thinking and dropped
    /// when the released answer arrives.
    Draft(String),
    /// The critic's findings (`show = findings`), collapsed and dim.
    Findings(String),
    Tool(ToolCell),
    Notice(String),
    /// One line of a crew conversation the user takes part in, with each
    /// member's session colour.
    Crew(CrewLine),
    Error(String),
}

/// The transcript's record of a crew message (`holden → you: …`).
#[derive(Debug, Clone, PartialEq)]
pub struct CrewLine {
    pub from: Addr,
    pub to: Addr,
    /// First line of the message, capped.
    pub text: String,
    /// Colours of `from` / `to` when they are members.
    pub from_color: Option<Color>,
    pub to_color: Option<Color>,
    /// Trailing hint, e.g. where the full reply is.
    pub note: Option<String>,
}

/// Session colours for crew members, handed out in order of first contact:
/// the first member you talk to is blue, the second magenta, and so on.
/// Cyan (you) and red (errors) are left out.
pub const CREW_PALETTE: [Color; 10] = [
    Color::Rgb(0x4F, 0x8C, 0xFF), // blue
    Color::Rgb(0xD9, 0x46, 0xEF), // magenta
    Color::Rgb(0x22, 0xC5, 0x5E), // green
    Color::Rgb(0xF5, 0x9E, 0x0B), // amber
    Color::Rgb(0x8B, 0x5C, 0xF6), // violet
    Color::Rgb(0xF9, 0x73, 0x16), // orange
    Color::Rgb(0x14, 0xB8, 0xA6), // teal
    Color::Rgb(0xEC, 0x48, 0x99), // pink
    Color::Rgb(0x84, 0xCC, 0x16), // lime
    Color::Rgb(0xA8, 0xA2, 0x9E), // stone
];

/// `/localmodel …` requests the event loop resolves against the config.
#[derive(Debug, Clone, PartialEq)]
pub enum LocalModelCmd {
    /// List the model folder in a picker (asks for the folder first time).
    List,
    /// Remember a model folder, then list it.
    SetDir(String),
    /// Switch the main model to a file: a name in the folder, an alias, or
    /// a path.
    Use(String),
    /// Save `[models.<alias>]` for a model in the folder or a path.
    Alias { alias: String, model: String },
}

/// `/talk …` requests the event loop carries out.
#[derive(Debug, Clone, PartialEq)]
pub enum TalkCmd {
    /// Start listening, or (already on) change who is speaking.
    Start(Option<String>),
    Stop,
    /// `/talk aloud` / `/talk quiet`: read replies aloud or not.
    Aloud(bool),
    /// Stop the reply being read out (Esc, or typing a new message).
    Hush,
    /// `/talk voices`: list the voices replies can be read in.
    ListVoices,
    /// `/talk voice <name>`: read replies in this voice from now on (saved
    /// to the config), and say a line in it.
    Voice(String),
    /// The short "I'm listening" chime (the wake word was heard).
    Chime,
    /// Say this line now, apart from the reply ("one moment…").
    Say(String),
    /// `/talk wake <word>` started: favour the word while learning it.
    Learning(String),
    /// Use and save this wake word ("" = none) and its learnt spellings.
    SaveWake {
        word: String,
        aliases: Vec<String>,
    },
}

/// Quiet after a spoken message before "let me think about that".
pub const HINT_AFTER: Duration = Duration::from_millis(2500);
/// Quiet in a long turn (nothing said, nothing playing) before "still
/// working on it", once per turn.
pub const STILL_AFTER: Duration = Duration::from_secs(30);

const THINKING_LINES: &[&str] = &[
    "Hmm, let me think about that for a moment.",
    "Give me a moment to think about that.",
    "Hmm, one moment.",
    "Let me think about that.",
];
const LOOKING_LINES: &[&str] = &[
    "Give me a moment, let me look into that.",
    "Let me look into that for a moment.",
    "One moment, I'm looking into it.",
    "Give me a moment, let me research that.",
];
const STILL_LINES: &[&str] = &[
    "Still working on it.",
    "Still on it, bear with me.",
    "I'm still working on it.",
];

/// One of `lines`, varied from turn to turn.
fn any_line(lines: &[&str]) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    lines[nanos as usize / 1000 % lines.len()].to_string()
}

/// A turn started by speech, for the spoken "one moment" lines.
#[derive(Debug, Clone)]
struct SpokenTurn {
    /// The turn has started (until then it is loading or waiting).
    started: bool,
    sent_at: Instant,
    /// Since when nothing has been said or played.
    quiet_since: Instant,
    /// Reply text has arrived (the speaker has words to say).
    replied: bool,
    hinted: bool,
    stilled: bool,
}

impl SpokenTurn {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            started: false,
            sent_at: now,
            quiet_since: now,
            replied: false,
            hinted: false,
            stilled: false,
        }
    }
}

/// What a tool call is doing, said aloud: "reading app.rs".
fn activity(name: &str, summary: &str) -> String {
    let file = || {
        let arg = summary.split_once(": ").map_or(summary, |(_, a)| a);
        arg.split_whitespace()
            .find(|t| t.contains('/') || t.contains('.'))
            .map(|t| {
                t.trim_matches(|c: char| !c.is_alphanumeric() && c != '.' && c != '_')
                    .rsplit('/')
                    .next()
                    .unwrap_or(t)
                    .to_string()
            })
            .filter(|f| !f.is_empty())
    };
    match name {
        "read" => match file() {
            Some(f) => format!("reading {f}"),
            None => "reading a file".into(),
        },
        "edit" | "write" | "multi_edit" | "apply_patch" => match file() {
            Some(f) => format!("editing {f}"),
            None => "editing a file".into(),
        },
        "grep" | "glob" | "ls" | "lsp" => "searching the code".into(),
        "bash" => "running a command".into(),
        "check" => "checking the project".into(),
        "hook" => "running your hook".into(),
        "browser" => "looking at the page".into(),
        "web_fetch" | "web_search" | "fetch" | "websearch" => "reading up on the web".into(),
        "task" => "waiting on a crew member".into(),
        "decide" => "waiting on fred's decisions".into(),
        _ => format!("using the {} tool", name.replace('_', " ")),
    }
}

/// How many times `/talk wake <word>` asks you to say the word.
pub const WAKE_TAKES: usize = 3;

/// `/talk wake <word>` in progress: what whisper wrote each time.
#[derive(Debug, Clone, PartialEq)]
pub struct Learning {
    pub word: String,
    pub heard: Vec<String>,
}

/// What `/talk` is doing, for the status line.
#[derive(Debug, Clone, PartialEq)]
pub enum VoiceState {
    /// Checking the microphone, downloading or loading models.
    Starting(String),
    Listening,
    Hearing,
    Transcribing,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VoiceView {
    /// Who is speaking (`/talk Donald`).
    pub name: Option<String>,
    pub state: VoiceState,
    /// Replies are read aloud (speakers found and not `/talk quiet`).
    pub aloud: bool,
    /// A reply is being read out right now.
    pub speaking: bool,
    /// The word that opens a conversation (`None`: everything heard is
    /// sent).
    pub wake: Option<WakeWord>,
    /// The wake word was heard and the conversation is open.
    pub awake: bool,
    /// Quiet (no speech, no turn, no reply aloud) that closes it again.
    pub awake_for: Duration,
    /// When something last happened in the conversation.
    pub last_active: Instant,
    /// `/talk wake <word>` in progress.
    pub learning: Option<Learning>,
    /// Say "one moment" lines while a spoken turn is thinking.
    pub fillers: bool,
}

impl VoiceView {
    pub fn new(name: Option<String>, state: VoiceState) -> Self {
        Self {
            name,
            state,
            aloud: false,
            speaking: false,
            wake: None,
            awake: true,
            awake_for: Duration::from_secs(30),
            last_active: Instant::now(),
            learning: None,
            fillers: true,
        }
    }

    /// Waiting for the wake word before anything heard is sent.
    pub fn asleep(&self) -> bool {
        self.wake.is_some() && !self.awake
    }
}

/// Reports from the voice pipeline (the event loop's listener).
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(not(feature = "voice"), allow(dead_code))]
pub enum VoiceMsg {
    /// Setup progress for the status line ("downloading 12/60 MB").
    Progress(String),
    /// A line for the transcript during setup.
    Notice(String),
    /// Listening on this microphone; replies are read aloud through
    /// `speakers` when there are any. `wake` opens a conversation, which
    /// closes after `awake_secs` of quiet.
    Ready {
        mic: String,
        speakers: Option<String>,
        wake: Option<WakeWord>,
        awake_secs: u32,
        /// `[voice] fillers`: "one moment" lines while a turn thinks.
        fillers: bool,
    },
    /// A reply started playing / finished (the mic pauses meanwhile).
    Speaking,
    SpeechDone,
    Hearing,
    Transcribing,
    Heard(String),
    /// Words caught while a reply was read aloud (mostly its own echo):
    /// the wake word among them interrupts the reply.
    HeardOverReply(String),
    /// Speech-like sound with no words in it.
    Ignored,
    /// The microphone sends pure digital silence.
    Muted,
    /// `/talk` cannot start, or stopped for good; the text says why.
    Failed(String),
}

/// Longest name `/talk <name>` takes.
const MAX_TALK_NAME: usize = 40;

/// Lines one mouse-wheel notch scrolls.
pub const WHEEL_LINES: usize = 3;

/// Where a mouse event landed in the chat view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Region {
    Transcript,
    Input,
    Pane,
}

/// Which pane fills the right side of the chat view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RightPane {
    #[default]
    Status,
    Collaborate,
    Context,
}

/// Right-pane width for `kind` in a frame `total` columns wide.
pub fn right_pane_width(kind: RightPane, total: u16) -> u16 {
    match kind {
        RightPane::Status => SIDEBAR_WIDTH,
        RightPane::Collaborate => COLLABORATE_MIN_WIDTH.max(total * 2 / 5),
        RightPane::Context => CONTEXT_PANE_WIDTH,
    }
}

/// Scrutiny settings mirrored for the status line, sidebar and `/scrutiny`.
#[derive(Debug, Clone, PartialEq)]
pub struct ScrutinyView {
    pub answers: AnswerScrutiny,
    pub work: bool,
    pub show: ScrutinyShow,
    /// Pinned critic, when one is in use.
    pub critic: Option<String>,
    /// What `/thinking` turns on when nothing was switched off this
    /// session: the `[scrutiny]` levels.
    pub when_on: (AnswerScrutiny, bool),
}

impl Default for ScrutinyView {
    fn default() -> Self {
        Self {
            answers: AnswerScrutiny::Off,
            work: false,
            show: ScrutinyShow::Badge,
            critic: None,
            when_on: (AnswerScrutiny::Substantial, true),
        }
    }
}

impl ScrutinyView {
    /// Critical thinking (`/thinking`) is on when anything is reviewed.
    pub fn thinking(&self) -> bool {
        self.answers != AnswerScrutiny::Off || self.work
    }

    /// One line for `/thinking` and "are we in thinking mode?".
    pub fn thinking_line(&self) -> String {
        if !self.thinking() {
            return "critical thinking: off — answers and work go straight to you, unreviewed (/thinking turns it on)"
                .to_string();
        }
        let what = match (self.answers, self.work) {
            (AnswerScrutiny::Off, _) => "finished work".to_string(),
            (AnswerScrutiny::All, true) => "every answer and finished work".to_string(),
            (AnswerScrutiny::All, false) => "every answer".to_string(),
            (AnswerScrutiny::Substantial, true) => "substantial answers and finished work".into(),
            (AnswerScrutiny::Substantial, false) => "substantial answers".to_string(),
        };
        format!(
            "critical thinking: on — a critic reviews {what} before you see it; slower but checked (/thinking turns it off)"
        )
    }

    pub fn describe(&self) -> String {
        let mode = match (self.answers != AnswerScrutiny::Off, self.work) {
            (true, true) => "all",
            (true, false) => "answers",
            (false, true) => "work",
            (false, false) => "off",
        };
        let answers = match self.answers {
            AnswerScrutiny::Off => "off",
            AnswerScrutiny::Substantial => "substantial",
            AnswerScrutiny::All => "all",
        };
        let show = match self.show {
            ScrutinyShow::Hidden => "hidden",
            ScrutinyShow::Badge => "badge",
            ScrutinyShow::Findings => "findings",
        };
        format!(
            "scrutiny: {mode} (answers: {answers}, work: {}) · critic: {} · show: {show}",
            if self.work { "on" } else { "off" },
            self.critic
                .as_deref()
                .unwrap_or("main model (self-scrutiny)")
        )
    }
}

/// `/scrutiny …` changes the event loop applies to the agent.
#[derive(Debug, Clone, PartialEq)]
pub enum ScrutinyCmd {
    Mode {
        answers: AnswerScrutiny,
        work: bool,
    },
    Show(ScrutinyShow),
    /// Pin a critic (`Some`) or return to self-scrutiny.
    Critic(Option<String>),
}

/// One crew member as the collaborate pane shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct RosterEntry {
    pub status: MemberStatus,
    pub queued: u32,
    pub model: String,
    pub tokens: u64,
    /// Context dropped (idle or model change); the next message respawns.
    pub dropped: Option<String>,
}

/// One message in the collaborate feed.
#[derive(Debug, Clone, PartialEq)]
pub struct FeedEntry {
    pub from: Addr,
    pub to: Addr,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolCell {
    pub call_id: String,
    pub summary: String,
    /// `task[...]` subagent activity lines, kept in full; the view shows a tail.
    pub progress: Vec<String>,
    /// First preview line + is_error, set by ToolFinished.
    pub result: Option<(String, bool)>,
}

/// Session metadata gathered at setup time by the CLI; feeds the landing
/// screen and the sidebar. Never updated by agent events.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionInfo {
    /// User-defined subagent profile names from `[agents.*]`.
    pub agents: Vec<String>,
    /// Injected built-in agents (the crew); shown in the sidebar only while
    /// running or after acting this turn.
    pub builtin_agents: Vec<String>,
    /// User-created skill names (built-ins are usable but not listed).
    pub skills: Vec<String>,
    /// Count of registered `mcp__` tools.
    pub mcp_tools: usize,
    pub lsp_available: bool,
    /// Context window for the ctx gauge (resolved model's `num_ctx` or the
    /// config default).
    pub num_ctx: u32,
    /// CLI crate version, so the footer tracks the binary.
    pub version: &'static str,
    /// Resumed sessions open straight into the transcript.
    pub resumed: bool,
    /// Standing context-window cost by category, measured at setup — feeds
    /// the `/context` dashboard.
    pub breakdown: ContextBreakdown,
    /// Scrutiny settings at startup.
    pub scrutiny: ScrutinyView,
    /// Crew members addressable with `@name` (empty = crew off).
    pub crew: Vec<String>,
}

/// Token cost (estimated) of each always-on part of the context window,
/// computed once at setup from the assembled system prompt and tool schemas.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ContextBreakdown {
    /// Base system prompt (rules, mode, cwd).
    pub system_base: usize,
    /// The skills index (trimmed one-liner per skill).
    pub skills_preamble: usize,
    /// Per-skill standing cost (its index line), highest first.
    pub per_skill: Vec<(String, usize)>,
    /// Model delegation briefing.
    pub delegation: usize,
    /// PILOT.md project instructions.
    pub pilot: usize,
    /// The project's own agent instructions (AGENTS.md, CLAUDE.md).
    pub instructions: usize,
    /// Which of them were read, for the `/context` row.
    pub instruction_names: String,
    /// BRAINBOX head injected into the prompt (post-lazy).
    pub brainbox: usize,
    /// Global learned rules/preferences (LESSONS.md).
    pub lessons: usize,
    /// Tool JSON schemas.
    pub tools: usize,
    /// Full BRAINBOX text for the dashboard's memory panel (display only).
    pub memory_preview: Option<String>,
    /// LESSONS.md text for the dashboard's rules panel (display only).
    pub lessons_preview: Option<String>,
}

/// One recurring `/loop` prompt; at most one per session.
#[derive(Debug, Clone, PartialEq)]
pub struct LoopSpec {
    pub prompt: String,
    pub every: Duration,
    pub next_due: Instant,
}

/// In-session `/model` picker overlay state.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelPicker {
    pub entries: Vec<rocinante_core::provider_factory::ModelEntry>,
    pub selected: usize,
    /// Index of the current model's row, when it is listed.
    pub current: Option<usize>,
    /// Overlay title (`/model` or `/localmodel`).
    pub title: String,
}

/// `/ram` slider overlay: the memory profiles in a row, ←→ to choose.
#[derive(Debug, Clone, PartialEq)]
pub struct RamSlider {
    /// One row per profile: name, what it allows, what fits.
    pub profiles: Vec<RamChoice>,
    pub selected: usize,
    /// The profile in force.
    pub current: usize,
    /// `16 GB of memory`.
    pub machine: String,
    /// A switch waiting on a bigger profile: it happens after Enter.
    pub pending: Option<PendingSwitch>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RamChoice {
    pub profile: rocinante_core::ram::RamProfile,
    /// `12 GB`.
    pub limit: String,
    /// Whether the pending model fits with this profile.
    pub fits: Option<bool>,
}

/// A model switch held back because the model is bigger than the profile.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingSwitch {
    /// What `/model` takes.
    pub name: String,
    /// The sentence saying what it needs.
    pub why: String,
}

/// `@`-file autocomplete overlay: matches for the token being typed, the
/// highlighted row, and where the `@` sits in the input so Tab/Enter can
/// replace `@token` in place.
#[derive(Debug, Clone, PartialEq)]
pub struct FileCompleter {
    pub matches: Vec<String>,
    pub selected: usize,
    /// Char index of the `@` that opened the completer.
    pub token_start: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PermissionPrompt {
    pub request_id: Uuid,
    pub tool_name: String,
    pub summary: String,
    /// Rich preview (unified diff) rendered in the modal body.
    pub detail: Option<String>,
}

#[derive(Debug)]
pub enum Msg {
    Key(KeyEvent),
    /// Mouse event (only with mouse capture on): the wheel scrolls whatever
    /// is under the pointer.
    Mouse(MouseEvent),
    /// Bracketed-paste payload from the terminal, inserted at the cursor.
    Paste(String),
    Agent(AgentEvent),
    /// From the `/talk` listener.
    Voice(VoiceMsg),
    Resize(u16, u16),
    Tick,
}

/// Where the transcript was last drawn, for the mouse.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct TranscriptView {
    pub area: Rect,
    /// The transcript line shown on the area's first row.
    pub first: usize,
    /// Lines shown.
    pub shown: usize,
    /// The width the lines were wrapped to.
    pub width: usize,
}

/// Text selected with the mouse: from `anchor` (where the drag began) to
/// `head`, each a transcript line and a display column; the head's column
/// is not included.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Selection {
    pub anchor: (usize, usize),
    pub head: (usize, usize),
}

impl Selection {
    /// Start and end, in reading order.
    pub fn ordered(&self) -> ((usize, usize), (usize, usize)) {
        if self.anchor <= self.head {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }

    pub fn is_empty(&self) -> bool {
        self.anchor == self.head
    }
}

/// Clarifying questions on screen (`ask_user`), one at a time.
#[derive(Debug, Clone, PartialEq)]
pub struct QuestionCard {
    pub request_id: Uuid,
    pub questions: Vec<AskedQuestion>,
    /// The question on screen.
    pub at: usize,
    /// The highlighted row: an option, or `options.len()` for the user's
    /// own answer.
    pub selected: usize,
    /// The user's own answer, as typed so far.
    pub draft: String,
    /// Answers to the questions before `at`.
    pub answers: Vec<QuestionAnswer>,
}

impl QuestionCard {
    pub fn new(request_id: Uuid, questions: Vec<AskedQuestion>) -> Self {
        Self {
            request_id,
            questions,
            at: 0,
            selected: 0,
            draft: String::new(),
            answers: Vec::new(),
        }
    }

    pub fn current(&self) -> &AskedQuestion {
        &self.questions[self.at]
    }

    /// The row index of "write your own answer".
    pub fn own_row(&self) -> usize {
        self.current().options.len()
    }
}

#[derive(Debug, PartialEq)]
pub enum Effect {
    Submit(String),
    SetMode(Mode),
    /// `/model` with no argument: show the catalog.
    ListModels,
    /// `/model <arg>`: resolve and hot-switch the main model.
    SwitchModel(String),
    /// `/think on|off`: toggle extended thinking.
    SetThink(bool),
    /// `/mouse`: turn terminal mouse capture on (wheel scrolls the pane
    /// under the pointer) or off (native click-drag text selection).
    SetMouse(bool),
    /// `/localmodel …`: the embedded llama.cpp's model folder and models.
    LocalModel(LocalModelCmd),
    /// `/ram`: open the memory-profile slider.
    OpenRam,
    /// Save a memory profile (`/ram <profile>`, or Enter on the slider),
    /// then make the switch that waited on it.
    SetRam {
        profile: rocinante_core::ram::RamProfile,
        then_switch: Option<String>,
    },
    /// `/talk …`: hands-free speech input.
    Talk(TalkCmd),
    /// `/effort low|medium|high`: set the reasoning-effort tier.
    SetEffort(Effort),
    /// `/submodel <name>`: pin every subagent to one model.
    PinSubmodel(String),
    /// `/submodel clear`: release the pin.
    UnpinSubmodel,
    /// `/compact`: fold old turns into a summary now.
    Compact,
    /// `/clear` (`--all` also wipes BRAINBOX.md): reset the conversation.
    Clear(bool),
    /// `/verify`: quality-check the last task against its ask.
    Verify,
    /// `/update`: check GitHub for a newer release and self-update.
    Update,
    /// `/uninstall`: remove Rocinante. `confirmed` gates the deletion;
    /// `purge` also wipes `~/.rocinante`.
    Uninstall {
        confirmed: bool,
        purge: bool,
    },
    /// `/trust`: mark this project's config as trusted.
    Trust,
    /// `/init` is about to run: warn if the project isn't trusted, since
    /// its PILOT.md then won't be read.
    InitTrustNote,
    /// `/context`: open the context-usage dashboard.
    OpenContextDashboard,
    /// `/scrutiny …`: change review settings.
    Scrutiny(ScrutinyCmd),
    /// `/toolbox …`: status/install/update/remove external CLIs.
    Toolbox(String),
    /// `@name text`: message a crew member.
    CrewSend {
        to: String,
        text: String,
    },
    /// `@name !stop`: interrupt a member and clear its queue.
    CrewStop(String),
    /// `@name report`: the member summarizes for the main agent.
    CrewReport(String),
    Reply {
        request_id: Uuid,
        decision: PermissionDecision,
    },
    /// Put text on the clipboard; `what` names it for the notice ("the
    /// selection", "this response").
    Copy {
        text: String,
        what: &'static str,
    },
    /// Ctrl+click on a link: open it in the browser.
    OpenUrl(String),
    /// The answers to a question card, one per question.
    Answer {
        request_id: Uuid,
        answers: Vec<QuestionAnswer>,
    },
    CancelTurn,
    Quit,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Input {
    chars: Vec<char>,
    cursor: usize,
}

impl Input {
    pub fn text(&self) -> String {
        self.chars.iter().collect()
    }
    pub fn cursor(&self) -> usize {
        self.cursor
    }
    pub fn is_empty(&self) -> bool {
        self.chars.is_empty()
    }
    fn insert(&mut self, c: char) {
        self.chars.insert(self.cursor, c);
        self.cursor += 1;
    }
    /// Insert a run of text (a paste) at the cursor, newlines and all.
    fn insert_str(&mut self, s: &str) {
        for c in s.chars() {
            self.chars.insert(self.cursor, c);
            self.cursor += 1;
        }
    }
    fn backspace(&mut self) {
        if self.cursor > 0 {
            self.cursor -= 1;
            self.chars.remove(self.cursor);
        }
    }
    fn take(&mut self) -> String {
        self.cursor = 0;
        std::mem::take(&mut self.chars).into_iter().collect()
    }
    fn set(&mut self, text: &str) {
        self.chars = text.chars().collect();
        self.cursor = self.chars.len();
    }

    /// The line (between newlines) holding position `p`: its first char and
    /// its end (the newline's index, or the text's length).
    fn line_of(&self, p: usize) -> (usize, usize) {
        let start = self.chars[..p]
            .iter()
            .rposition(|c| *c == '\n')
            .map_or(0, |i| i + 1);
        let end = self.chars[p..]
            .iter()
            .position(|c| *c == '\n')
            .map_or(self.chars.len(), |i| p + i);
        (start, end)
    }

    /// The cursor one row up in a box `width` columns wide, in the same
    /// column where the row is that long; None on the first row.
    fn row_up(&self, width: usize) -> Option<usize> {
        let width = width.max(1);
        let (start, _) = self.line_of(self.cursor);
        let (row, col) = ((self.cursor - start) / width, (self.cursor - start) % width);
        if row > 0 {
            return Some(start + (row - 1) * width + col);
        }
        if start == 0 {
            return None;
        }
        // The row holding the line's end: with the cursor there, a line that
        // fills its rows exactly gets one more, for the cursor.
        let (above, end) = self.line_of(start - 1);
        let last = (end - above) / width;
        Some((above + last * width + col).min(end))
    }

    /// The cursor one row down; None on the last row.
    fn row_down(&self, width: usize) -> Option<usize> {
        let width = width.max(1);
        let (start, end) = self.line_of(self.cursor);
        let (row, col) = ((self.cursor - start) / width, (self.cursor - start) % width);
        if row < (end - start) / width {
            return Some((start + (row + 1) * width + col).min(end));
        }
        if end == self.chars.len() {
            return None;
        }
        let (below, below_end) = self.line_of(end + 1);
        Some((below + col).min(below_end))
    }

    /// `text`, with the cursor at the end of its first row: Up keeps
    /// walking back through history from there.
    fn set_on_first_row(&mut self, text: &str, width: usize) {
        self.set(text);
        let (_, end) = self.line_of(0);
        self.cursor = end.min(width.max(1) - 1);
    }
}

/// The input as the box shows it: rows `width` columns wide, broken at
/// newlines too, with the `▌` cursor glyph in place. Also the cursor's row.
pub fn input_layout(chars: &[char], cursor: usize, width: usize) -> (Vec<String>, usize) {
    let width = width.max(1);
    let cursor = cursor.min(chars.len());
    let (mut rows, mut cursor_row, mut start) = (Vec::new(), 0, 0);
    loop {
        let end = chars[start..]
            .iter()
            .position(|c| *c == '\n')
            .map_or(chars.len(), |i| start + i);
        let mut line = chars[start..end].to_vec();
        if (start..=end).contains(&cursor) {
            line.insert(cursor - start, '▌');
            cursor_row = rows.len() + (cursor - start) / width;
        }
        if line.is_empty() {
            rows.push(String::new());
        }
        rows.extend(line.chunks(width).map(|c| c.iter().collect::<String>()));
        if end == chars.len() {
            break;
        }
        start = end + 1;
    }
    (rows, cursor_row)
}

pub struct App {
    pub model_name: String,
    pub mode: Mode,
    pub cells: Vec<Cell>,
    /// Whether the last cell is an assistant cell still receiving deltas.
    live_text: bool,
    pub input: Input,
    /// The input box's text width when last drawn (0: not drawn yet).
    pub input_width: std::cell::Cell<usize>,
    /// Where the view last drew the transcript.
    pub transcript_view: std::cell::Cell<TranscriptView>,
    /// Text selected in the transcript with the mouse; right-click copies.
    pub selection: Option<Selection>,
    /// The left button is down on the transcript: a drag selects.
    selecting: bool,
    pub running: bool,
    pub spinner: usize,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    /// Wrapped lines scrolled up from the bottom; 0 = follow new output.
    pub scroll: usize,
    pub permissions: VecDeque<PermissionPrompt>,
    /// Scroll offset (detail lines from the top) inside the permission modal.
    pub permission_scroll: usize,
    /// Clarifying questions waiting for answers; the front one is on screen
    /// and captures the keyboard.
    pub question_cards: VecDeque<QuestionCard>,
    /// `/model` picker overlay, when open; captures the keyboard.
    pub model_picker: Option<ModelPicker>,
    /// `/ram` slider overlay, when open; captures the keyboard.
    pub ram_slider: Option<RamSlider>,
    /// Submitted prompts, oldest first, recalled with Up/Down.
    pub history: Vec<String>,
    /// Recall position in `history`; `None` = editing a fresh draft.
    history_pos: Option<usize>,
    /// Draft stashed when Up first enters history browsing.
    history_draft: String,
    /// Armed `/loop` recurring prompt, if any.
    pub loop_spec: Option<LoopSpec>,
    /// Extended thinking on (status-line indicator).
    pub think: bool,
    /// Reasoning-effort tier (status/sidebar indicator).
    pub effort: Effort,
    /// `/submodel` pin (sidebar indicator); the shared handle is the truth.
    pub submodel: Option<String>,
    /// Setup-time metadata for the landing screen and sidebar.
    pub session: SessionInfo,
    /// False until the first submit or agent event; the view renders the
    /// landing screen while unset.
    pub interacted: bool,
    /// Subagent profiles seen active (`task[…]` progress) this turn.
    pub active_agents: HashSet<String>,
    /// Live subagent instances: task `call_id` → agent name. Populated on a
    /// task ToolCallStarted, drained on ToolFinished — so per-agent counts
    /// reflect instances running *right now* (parallel fan-out shows ×N).
    pub running_agents: HashMap<String, String>,
    /// `prompt_tokens` of the latest Usage event — a context-fill estimate,
    /// distinct from the cumulative `prompt_tokens` total.
    pub last_prompt_tokens: u64,
    pub last_ctrl_c: Option<Instant>,
    /// Terminal (width, height); kept for scroll math between resizes.
    pub viewport: (u16, u16),
    /// `/context` dashboard open; captures the keyboard when true.
    pub context_open: bool,
    /// Scroll offset inside the `/context` dashboard.
    pub context_scroll: usize,
    /// Prompts typed while a turn was running, awaiting a go-ahead once it
    /// finishes (oldest first).
    pub queued_prompts: VecDeque<String>,
    /// The queued prompt currently offered for a `[y/n]` go-ahead; captures
    /// the keyboard while set.
    pub pending_queue_confirm: Option<String>,
    /// Project files+dirs (relative paths) for `@` autocomplete; built once
    /// at setup, gitignore-aware.
    pub project_files: Vec<String>,
    /// `@`-file autocomplete overlay when open; captures navigation keys.
    pub file_completer: Option<FileCompleter>,
    /// The right side of the chat view.
    pub right_pane: RightPane,
    /// Lines scrolled up from the bottom of the right pane (Shift+PgUp/Dn).
    pub pane_scroll: usize,
    /// Main lane occupancy: (lane, used, budget).
    pub slots: Option<(String, u32, u32)>,
    /// The main agent is waiting for a model slot.
    pub waiting_slot: bool,
    /// Scrutiny settings (status line, sidebar, `/scrutiny`).
    pub scrutiny: ScrutinyView,
    /// What `/thinking off` switched off, restored by the next `/thinking`.
    thinking_restore: Option<(AnswerScrutiny, bool)>,
    /// `/localmodel` asked for the model folder: the next submit answers.
    pub awaiting_local_dir: bool,
    /// An in-process model is loading (`(0, 0)`) or reading its prompt.
    pub prompt_progress: Option<(u64, u64)>,
    /// A critic review is running (status line `⚖ reviewing`).
    pub reviewing: bool,
    /// Crew roster by member name.
    pub roster: std::collections::BTreeMap<String, RosterEntry>,
    /// Crew conversation feed, oldest first.
    pub feed: Vec<FeedEntry>,
    /// Each crew member's colour for this session (see [`CREW_PALETTE`]).
    pub crew_colors: std::collections::BTreeMap<String, Color>,
    /// Mouse capture on: the wheel scrolls the transcript or pane under the
    /// pointer; text selection then needs Shift (Option on macOS) + drag.
    pub mouse: bool,
    /// Scrutiny notes waiting for the released answer they describe.
    pending_after_answer: Vec<Cell>,
    /// `/talk` is on (or starting).
    pub voice: Option<VoiceView>,
    /// Speech heard while a turn ran; sent together once it finishes.
    voice_queue: Vec<String>,
    /// A spoken message's turn, for the "one moment" lines.
    spoken_turn: Option<SpokenTurn>,
    /// The tool the running turn is in, as words ("reading app.rs").
    activity: Option<String>,
    pub dirty: bool,
}

impl App {
    pub fn new(model_name: String, mode: Mode, viewport: (u16, u16), notices: Vec<String>) -> Self {
        Self {
            model_name,
            mode,
            cells: notices.into_iter().map(Cell::Notice).collect(),
            live_text: false,
            input: Input::default(),
            running: false,
            spinner: 0,
            prompt_tokens: 0,
            completion_tokens: 0,
            scroll: 0,
            permissions: VecDeque::new(),
            permission_scroll: 0,
            question_cards: VecDeque::new(),
            model_picker: None,
            ram_slider: None,
            input_width: std::cell::Cell::new(0),
            transcript_view: std::cell::Cell::new(TranscriptView::default()),
            selection: None,
            selecting: false,
            history: Vec::new(),
            history_pos: None,
            history_draft: String::new(),
            loop_spec: None,
            think: false,
            effort: Effort::default(),
            submodel: None,
            session: SessionInfo::default(),
            interacted: false,
            active_agents: HashSet::new(),
            running_agents: HashMap::new(),
            last_prompt_tokens: 0,
            last_ctrl_c: None,
            viewport,
            context_open: false,
            context_scroll: 0,
            queued_prompts: VecDeque::new(),
            pending_queue_confirm: None,
            project_files: Vec::new(),
            file_completer: None,
            right_pane: RightPane::Status,
            pane_scroll: 0,
            slots: None,
            waiting_slot: false,
            scrutiny: ScrutinyView::default(),
            reviewing: false,
            roster: std::collections::BTreeMap::new(),
            feed: Vec::new(),
            crew_colors: std::collections::BTreeMap::new(),
            mouse: false,
            thinking_restore: None,
            awaiting_local_dir: false,
            prompt_progress: None,
            pending_after_answer: Vec::new(),
            voice: None,
            voice_queue: Vec::new(),
            spoken_turn: None,
            activity: None,
            dirty: true,
        }
    }

    /// Attach the project file list used by `@` autocomplete (built at setup).
    pub fn with_files(mut self, files: Vec<String>) -> Self {
        self.project_files = files;
        self
    }

    /// Open the `/context` usage dashboard.
    pub fn open_context_dashboard(&mut self) {
        self.context_open = true;
        self.context_scroll = 0;
        self.dirty = true;
    }

    /// Attach setup-time session metadata (landing footer + sidebar data).
    pub fn with_session(mut self, session: SessionInfo) -> Self {
        self.scrutiny = session.scrutiny.clone();
        self.session = session;
        self
    }

    /// Open the `/model` overlay; preselects the current model when listed.
    /// `/turbo [on|off]` (bare toggles) and `/mode normal|auto|plan|turbo`:
    /// None for any other text.
    fn mode_command(&mut self, text: &str) -> Option<Vec<Effect>> {
        let (cmd, arg) = text
            .split_once(char::is_whitespace)
            .map_or((text, ""), |(c, a)| (c, a.trim()));
        let mode = match (cmd, arg) {
            ("/turbo", "") if self.mode == Mode::Turbo => Mode::Normal,
            ("/turbo", "" | "on") | ("/mode", "turbo") => Mode::Turbo,
            ("/turbo", "off") | ("/mode", "normal") => Mode::Normal,
            ("/mode", "auto") => Mode::Auto,
            ("/mode", "plan") => Mode::Plan,
            ("/mode", "") => {
                self.push_notice(format!(
                    "mode: {}",
                    format!("{:?}", self.mode).to_lowercase()
                ));
                return Some(vec![]);
            }
            ("/turbo" | "/mode", other) => {
                self.push_notice(format!(
                    "unknown mode `{other}` (normal | auto | plan | turbo)"
                ));
                return Some(vec![]);
            }
            _ => return None,
        };
        self.mode = mode;
        self.dirty = true;
        Some(vec![Effect::SetMode(mode)])
    }

    /// Keys on a question card: ↑↓ choose, Enter (or a number) answers,
    /// typing writes an answer of your own, ← goes back a question, Esc
    /// skips this one.
    fn on_question_key(&mut self, k: KeyEvent) -> Vec<Effect> {
        let Some(card) = self.question_cards.front_mut() else {
            return vec![];
        };
        let own = card.own_row();
        let typing = card.selected == own;
        self.dirty = true;
        let answer = match k.code {
            KeyCode::Up => {
                card.selected = card.selected.saturating_sub(1);
                return vec![];
            }
            KeyCode::Down | KeyCode::Tab => {
                card.selected = (card.selected + 1).min(own);
                return vec![];
            }
            KeyCode::Left | KeyCode::BackTab
                if card.at > 0 && (!typing || card.draft.is_empty()) =>
            {
                card.at -= 1;
                card.answers.truncate(card.at);
                card.selected = 0;
                card.draft.clear();
                return vec![];
            }
            KeyCode::Esc => QuestionAnswer::Skipped,
            KeyCode::Enter if typing => {
                let text = card.draft.trim();
                if text.is_empty() {
                    return vec![];
                }
                QuestionAnswer::Wrote(text.to_string())
            }
            KeyCode::Enter => QuestionAnswer::Picked(card.selected),
            KeyCode::Backspace => {
                if typing {
                    card.draft.pop();
                }
                return vec![];
            }
            KeyCode::Char(c) if typing => {
                card.draft.push(c);
                return vec![];
            }
            KeyCode::Char(c)
                if c.to_digit(10)
                    .is_some_and(|d| (1..=own as u32).contains(&d)) =>
            {
                QuestionAnswer::Picked(c.to_digit(10).unwrap() as usize - 1)
            }
            KeyCode::Char(c) if !c.is_control() => {
                // Typing anywhere starts an answer of your own.
                card.selected = own;
                card.draft.push(c);
                return vec![];
            }
            _ => return vec![],
        };
        card.answers.push(answer);
        card.at += 1;
        card.selected = 0;
        card.draft.clear();
        if card.at < card.questions.len() {
            return vec![];
        }
        let card = self.question_cards.pop_front().unwrap();
        for (q, a) in card.questions.iter().zip(&card.answers) {
            let said = match a {
                QuestionAnswer::Picked(i) if *i == 0 && q.recommended => {
                    format!("{} (recommended)", q.options[0])
                }
                QuestionAnswer::Picked(i) => q.options[*i].clone(),
                QuestionAnswer::Wrote(t) => format!("“{t}”"),
                QuestionAnswer::Skipped => "skipped".into(),
            };
            self.push_notice(format!("? {} → {said}", q.question));
        }
        vec![Effect::Answer {
            request_id: card.request_id,
            answers: card.answers,
        }]
    }

    pub fn open_model_picker(
        &mut self,
        entries: Vec<rocinante_core::provider_factory::ModelEntry>,
        current: Option<usize>,
    ) {
        if entries.is_empty() {
            self.push_notice("no models found — configure a provider or use /model provider/name");
            return;
        }
        self.model_picker = Some(ModelPicker {
            selected: current.unwrap_or(0).min(entries.len() - 1),
            entries,
            current,
            title: " /model ".into(),
        });
        self.dirty = true;
    }

    /// Open the picker on the GGUF files of the local model folder.
    pub fn open_local_picker(
        &mut self,
        dir: &std::path::Path,
        entries: Vec<rocinante_core::provider_factory::ModelEntry>,
        current: Option<usize>,
    ) {
        if entries.is_empty() {
            self.push_notice(format!(
                "no GGUF models in {} — put .gguf files there, run `/localmodel dir` to pick another folder, or `/localmodel /path/to/model.gguf`",
                dir.display()
            ));
            return;
        }
        self.model_picker = Some(ModelPicker {
            selected: current.unwrap_or(0).min(entries.len() - 1),
            entries,
            current,
            title: format!(" /localmodel · {} ", dir.display()),
        });
        self.dirty = true;
    }

    /// Open the `/ram` slider on `current`; `pending` is a switch that
    /// waits on a bigger profile (the slider starts on the smallest that
    /// fits it).
    pub fn open_ram_slider(
        &mut self,
        profiles: Vec<RamChoice>,
        current: usize,
        machine: String,
        pending: Option<PendingSwitch>,
    ) {
        if profiles.is_empty() {
            return;
        }
        let selected = profiles
            .iter()
            .position(|c| c.fits == Some(true))
            .filter(|_| pending.is_some())
            .unwrap_or(current)
            .min(profiles.len() - 1);
        self.ram_slider = Some(RamSlider {
            profiles,
            selected,
            current,
            machine,
            pending,
        });
        self.dirty = true;
    }

    /// First `/localmodel` (or `/localmodel dir`): the next line typed is
    /// the model folder.
    pub fn ask_local_dir(&mut self) {
        self.awaiting_local_dir = true;
        self.push_notice(
            "Where are your GGUF models? Type the folder (e.g. ~/Models) and press Enter — Rocinante remembers it as `local_model_dir`. Esc cancels.",
        );
    }

    /// Chat-view input box height (wrapped content rows + borders) for a box
    /// spanning `box_width` columns; never below [`INPUT_HEIGHT`].
    pub fn input_box_height(&self, box_width: u16) -> u16 {
        // Inner text width: 2 border columns + 2 padding columns.
        let inner = box_width.saturating_sub(4).max(1) as usize;
        let rows = input_layout(&self.input.chars, self.input.cursor, inner)
            .0
            .len();
        (rows.clamp(1, MAX_INPUT_ROWS) as u16 + 2).max(INPUT_HEIGHT)
    }

    /// The input box's text width, as last drawn (the start screen's box is
    /// narrower than a session's).
    fn input_text_width(&self) -> usize {
        match self.input_width.get() {
            0 => self.transcript_width().saturating_sub(4).max(1),
            w => w,
        }
    }

    /// Resumed sessions skip the landing and open into the transcript.
    pub fn with_resumed(mut self) -> Self {
        self.interacted = true;
        self
    }

    /// Frontend-local notice (e.g. the /model catalog); not agent-sourced.
    pub fn push_notice(&mut self, text: impl Into<String>) {
        self.live_text = false;
        self.cells.push(Cell::Notice(text.into()));
        self.dirty = true;
    }

    /// Drop the transient reasoning cell once the model moves on to real
    /// output (assistant text, a tool call, or turn end). Thinking streams in
    /// grey while the model reasons, then vanishes — it's never history.
    fn drop_live_thinking(&mut self) {
        while matches!(self.cells.last(), Some(Cell::Thinking(_) | Cell::Draft(_))) {
            self.cells.pop();
        }
    }

    /// Drop every draft cell: the reviewed answer replaces them.
    fn drop_drafts(&mut self) {
        self.cells.retain(|c| !matches!(c, Cell::Draft(_)));
    }

    /// Whether the right pane has room to show.
    pub fn pane_visible(&self) -> bool {
        self.viewport.0 >= SIDEBAR_MIN_FRAME
    }

    /// Current right-pane width (0 when hidden).
    pub fn pane_width(&self) -> u16 {
        if self.pane_visible() {
            right_pane_width(self.right_pane, self.viewport.0)
        } else {
            0
        }
    }

    /// `@name status` from the roster mirror (no model call).
    fn crew_status_line(&self, name: &str) -> String {
        match self.roster.get(name) {
            None => format!("{name}: not started (no context yet)"),
            Some(entry) => {
                let mut line = format!("{name}: {}", member_status_text(entry));
                if entry.queued > 0 {
                    line.push_str(&format!(" · {} queued", entry.queued));
                }
                line
            }
        }
    }

    /// Route `@name …` input to the crew. `None` = not a crew message.
    fn crew_route(&mut self, text: &str) -> Option<Vec<Effect>> {
        let rest = text.strip_prefix('@')?;
        let (name, body) = match rest.split_once(char::is_whitespace) {
            Some((n, b)) => (n, b.trim()),
            None => (rest, ""),
        };
        if !self.session.crew.iter().any(|m| m == name) {
            // `@README.md explain` is a file reference, not a member.
            let looks_like_name = !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
                && !self.project_files.iter().any(|p| p == name);
            if looks_like_name && !self.session.crew.is_empty() {
                self.push_notice(format!(
                    "no crew member `{name}` — members: {}",
                    self.session.crew.join(", ")
                ));
                return Some(vec![]);
            }
            return None;
        }
        let name = name.to_string();
        self.member_color(&name);
        Some(match body {
            "" | "status" | "?" => {
                let line = self.crew_status_line(&name);
                self.push_notice(line);
                vec![]
            }
            "!stop" => vec![Effect::CrewStop(name)],
            "report" | "report to main" => vec![Effect::CrewReport(name)],
            _ => vec![Effect::CrewSend {
                to: name,
                text: body.to_string(),
            }],
        })
    }

    /// How many instances of `agent` are running right now (parallel
    /// fan-out counts each spawn).
    pub fn running_count(&self, agent: &str) -> u32 {
        self.running_agents.values().filter(|a| *a == agent).count() as u32
    }

    pub fn update(&mut self, msg: Msg) -> Vec<Effect> {
        match msg {
            Msg::Agent(event) => {
                self.dirty = true;
                // Any agent activity means a turn is underway; leave the
                // landing screen (seed notices arrive via App::new, not here).
                self.interacted = true;
                self.on_agent(event);
                vec![]
            }
            Msg::Key(k) if matches!(k.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
                self.on_key(k)
            }
            Msg::Key(_) => vec![],
            Msg::Mouse(m) => self.on_mouse(m),
            Msg::Paste(text) => {
                // Paste lands in the chat box, unless an overlay owns the keys.
                if self.permissions.front().is_none()
                    && let Some(card) = self.question_cards.front_mut()
                {
                    // Into the card's own answer, on one line.
                    card.selected = card.own_row();
                    card.draft.push_str(&text.replace(['\r', '\n'], " "));
                    self.dirty = true;
                    return vec![];
                }
                if self.context_open
                    || self.model_picker.is_some()
                    || self.ram_slider.is_some()
                    || self.permissions.front().is_some()
                {
                    return vec![];
                }
                self.interacted = true;
                // Terminals paste line breaks as CR (or CRLF): newlines here.
                self.input
                    .insert_str(&text.replace("\r\n", "\n").replace('\r', "\n"));
                self.refresh_file_completer();
                self.dirty = true;
                vec![]
            }
            Msg::Voice(m) => self.on_voice(m),
            Msg::Resize(w, h) => {
                self.viewport = (w, h);
                self.dirty = true;
                vec![]
            }
            Msg::Tick => {
                if self.running {
                    self.spinner = self.spinner.wrapping_add(1);
                    self.dirty = true;
                }
                self.close_quiet_conversation();
                if let Some(effects) = self.thinking_line() {
                    return effects;
                }
                if let Some(t) = self.last_ctrl_c
                    && t.elapsed() >= QUIT_WINDOW
                {
                    self.last_ctrl_c = None;
                    self.dirty = true;
                }
                // Speech heard during a turn goes out as soon as it ends
                // (and no permission question is waiting).
                if !self.running && self.permissions.is_empty() && !self.voice_queue.is_empty() {
                    let text = std::mem::take(&mut self.voice_queue).join(" ");
                    return self.send_spoken(text);
                }
                // A due loop waits for the running turn to finish, then
                // fires on the next tick.
                if !self.running
                    && let Some(armed) = &mut self.loop_spec
                    && Instant::now() >= armed.next_due
                {
                    armed.next_due = Instant::now() + armed.every;
                    let prompt = armed.prompt.clone();
                    self.live_text = false;
                    self.scroll = 0;
                    self.cells.push(Cell::User(prompt.clone()));
                    self.dirty = true;
                    return vec![Effect::Submit(prompt)];
                }
                vec![]
            }
        }
    }

    /// `/talk` (toggle), `/talk off`, `/talk <name>`, `/talk voices`,
    /// `/talk voice <name>`, `/talk wake [word|off]`.
    fn on_talk_command(&mut self, arg: &str) -> Vec<Effect> {
        let (verb, rest) = arg.split_once(' ').unwrap_or((arg, ""));
        match verb {
            "voices" if rest.is_empty() => return vec![Effect::Talk(TalkCmd::ListVoices)],
            "voice" => {
                let name = rest.trim();
                if name.is_empty() {
                    self.push_notice("`/talk voice <name>` — `/talk voices` lists them");
                    return vec![];
                }
                return vec![Effect::Talk(TalkCmd::Voice(name.to_string()))];
            }
            "wake" => return self.on_wake_command(rest.trim()),
            _ => {}
        }
        match arg {
            "" if self.voice.is_some() => self.stop_talking(),
            "" => self.start_talking(None),
            "off" | "stop" => {
                if self.voice.is_some() {
                    self.stop_talking()
                } else {
                    self.push_notice("/talk is already off");
                    vec![]
                }
            }
            "quiet" | "aloud" => {
                let on = arg == "aloud";
                let Some(voice) = &mut self.voice else {
                    self.push_notice("/talk is off — `/talk` starts it");
                    return vec![];
                };
                voice.aloud = on;
                if !on {
                    voice.speaking = false;
                }
                self.push_notice(if on {
                    "🔊 replies are read aloud — `/talk quiet` stops that"
                } else {
                    "🔇 replies stay on screen — `/talk aloud` reads them out again"
                });
                vec![Effect::Talk(TalkCmd::Aloud(on))]
            }
            name => match talk_name(name) {
                Ok(name) => {
                    if let Some(voice) = &mut self.voice {
                        voice.name = Some(name.clone());
                        self.push_notice(format!("🎙 now talking with {name}"));
                        vec![Effect::Talk(TalkCmd::Start(Some(name)))]
                    } else {
                        self.start_talking(Some(name))
                    }
                }
                Err(e) => {
                    self.cells.push(Cell::Error(e));
                    self.dirty = true;
                    vec![]
                }
            },
        }
    }

    /// `/talk wake` (show), `/talk wake off`, `/talk wake <word>` (learn).
    fn on_wake_command(&mut self, arg: &str) -> Vec<Effect> {
        match arg {
            "" => {
                let text = match &self.voice {
                    Some(v) => match &v.wake {
                        Some(w) => format!(
                            "🎙 the wake word is “{}”: say it to start talking. \
                             `/talk wake <word>` teaches a new one; `/talk wake off` turns it off.",
                            w.word()
                        ),
                        None => "🎙 no wake word: everything heard is sent. \
                                 `/talk wake Roci` turns it on."
                            .into(),
                    },
                    None => "🎙 the wake word applies while /talk is on — start it with `/talk`; \
                             `/talk wake <word>` (with /talk on) teaches a new one."
                        .into(),
                };
                self.push_notice(text);
                vec![]
            }
            "off" => {
                if let Some(v) = &mut self.voice {
                    v.wake = None;
                    v.awake = true;
                    v.learning = None;
                }
                self.push_notice(
                    "🎙 wake word off: everything heard is sent — `/talk wake Roci` turns it back on",
                );
                vec![Effect::Talk(TalkCmd::SaveWake {
                    word: String::new(),
                    aliases: Vec::new(),
                })]
            }
            word => {
                if let Err(e) = wake_word_ok(word) {
                    self.cells.push(Cell::Error(e));
                    self.dirty = true;
                    return vec![];
                }
                let ready = self
                    .voice
                    .as_ref()
                    .is_some_and(|v| !matches!(v.state, VoiceState::Starting(_)));
                if !ready {
                    self.push_notice(
                        "🎙 learning a wake word needs the microphone: start `/talk`, then \
                         `/talk wake <word>`",
                    );
                    return vec![];
                }
                if let Some(v) = &mut self.voice {
                    v.learning = Some(Learning {
                        word: word.to_string(),
                        heard: Vec::new(),
                    });
                }
                self.push_notice(format!(
                    "🎙 say “{word}” {WAKE_TAKES} times, pausing after each one"
                ));
                vec![Effect::Talk(TalkCmd::Learning(word.to_string()))]
            }
        }
    }

    /// Close an open conversation after enough quiet: the wake word is
    /// needed again.
    fn close_quiet_conversation(&mut self) {
        let running = self.running;
        let Some(v) = &mut self.voice else { return };
        if v.wake.is_none() || !v.awake {
            return;
        }
        let busy = running
            || v.speaking
            || v.learning.is_some()
            || !matches!(v.state, VoiceState::Listening);
        if busy {
            v.last_active = Instant::now();
        } else if v.last_active.elapsed() >= v.awake_for {
            v.awake = false;
            self.dirty = true;
        }
    }

    fn start_talking(&mut self, name: Option<String>) -> Vec<Effect> {
        self.voice = Some(VoiceView::new(
            name.clone(),
            VoiceState::Starting("checking the microphone".into()),
        ));
        self.dirty = true;
        vec![Effect::Talk(TalkCmd::Start(name))]
    }

    fn stop_talking(&mut self) -> Vec<Effect> {
        self.voice = None;
        self.voice_queue.clear();
        self.push_notice("🎙 /talk off");
        vec![Effect::Talk(TalkCmd::Stop)]
    }

    fn on_voice(&mut self, msg: VoiceMsg) -> Vec<Effect> {
        // Reports from a listener the user already stopped.
        if self.voice.is_none() {
            return vec![];
        }
        self.dirty = true;
        let set = |app: &mut Self, state: VoiceState| {
            if let Some(v) = &mut app.voice {
                v.state = state;
            }
        };
        match msg {
            VoiceMsg::Progress(text) => set(self, VoiceState::Starting(text)),
            VoiceMsg::Notice(text) => self.push_notice(text),
            VoiceMsg::Ready {
                mic,
                speakers,
                wake,
                awake_secs,
                fillers,
            } => {
                set(self, VoiceState::Listening);
                let with = self
                    .voice
                    .as_ref()
                    .and_then(|v| v.name.as_deref())
                    .map(|n| format!(" for {n}"))
                    .unwrap_or_default();
                let word = wake.as_ref().map(|w| w.word().to_string());
                if let Some(v) = &mut self.voice {
                    v.aloud = speakers.is_some();
                    v.awake = wake.is_none();
                    v.wake = wake;
                    v.awake_for = Duration::from_secs(awake_secs.max(5).into());
                    v.last_active = Instant::now();
                    v.fillers = fillers;
                }
                let replies = match (&speakers, &word) {
                    (Some(out), Some(w)) => format!(
                        "Replies are read aloud on {out}: say “{w}” to interrupt one (or press \
                         Esc); `/talk quiet` stops them."
                    ),
                    (Some(out), None) => format!(
                        "Replies are read aloud on {out} (Esc stops one; `/talk quiet` stops them)."
                    ),
                    (None, _) => "Replies stay on screen.".into(),
                };
                let how = match &word {
                    Some(w) => format!(
                        "say “{w}” to start, then just talk — a short pause sends it, and it keeps \
                         listening until {awake_secs} s of quiet."
                    ),
                    None => "just talk; a short pause sends it.".into(),
                };
                self.push_notice(format!(
                    "🎙 listening{with} on {mic} — {how} {replies} /talk stops."
                ));
            }
            VoiceMsg::Speaking => {
                if let Some(v) = &mut self.voice {
                    v.speaking = true;
                    v.last_active = Instant::now();
                }
            }
            VoiceMsg::SpeechDone => {
                if let Some(v) = &mut self.voice {
                    v.speaking = false;
                    v.last_active = Instant::now();
                }
                if let Some(t) = &mut self.spoken_turn {
                    t.quiet_since = Instant::now();
                }
            }
            VoiceMsg::HeardOverReply(text) => return self.interrupt_on_wake_word(&text),
            VoiceMsg::Hearing => set(self, VoiceState::Hearing),
            VoiceMsg::Transcribing => set(self, VoiceState::Transcribing),
            VoiceMsg::Ignored => set(self, VoiceState::Listening),
            VoiceMsg::Heard(text) => {
                set(self, VoiceState::Listening);
                if let Some(effects) = self.learn_wake_word(&text) {
                    return effects;
                }
                let text = match self.through_wake_word(text) {
                    Gate::Send(text) => text,
                    Gate::Woke => return vec![Effect::Talk(TalkCmd::Chime)],
                    Gate::Drop => return vec![],
                };
                if (self.running || !self.permissions.is_empty()) && wake::is_status_question(&text)
                {
                    return self.answer_status(&text);
                }
                if self.running || !self.permissions.is_empty() {
                    self.voice_queue.push(text.clone());
                    self.push_notice(format!("🎙 heard, sent when this turn finishes: {text}"));
                    return vec![];
                }
                return self.send_spoken(text);
            }
            VoiceMsg::Muted => self.push_notice(
                "🎙 the microphone is sending pure silence — is it muted? On macOS, allow your \
                 terminal app in System Settings → Privacy & Security → Microphone, then /talk again.",
            ),
            VoiceMsg::Failed(why) => {
                self.voice = None;
                self.voice_queue.clear();
                self.cells.push(Cell::Error(why));
                return vec![Effect::Talk(TalkCmd::Stop)];
            }
        }
        vec![]
    }

    /// What to do with words heard, given the wake word.
    fn through_wake_word(&mut self, text: String) -> Gate {
        let Some(v) = &mut self.voice else {
            return Gate::Drop;
        };
        let Some(wake) = &v.wake else {
            return Gate::Send(text);
        };
        match wake.strip(&text) {
            Some(rest) => {
                v.awake = true;
                v.last_active = Instant::now();
                if rest.is_empty() {
                    Gate::Woke
                } else {
                    Gate::Send(rest)
                }
            }
            None if v.awake => {
                v.last_active = Instant::now();
                Gate::Send(text)
            }
            None => Gate::Drop,
        }
    }

    /// `/talk wake <word>`: keep what was heard; after the last take, use
    /// and save the word. `None` when no word is being learnt.
    fn learn_wake_word(&mut self, text: &str) -> Option<Vec<Effect>> {
        let v = self.voice.as_mut()?;
        let learning = v.learning.as_mut()?;
        learning.heard.push(text.to_string());
        let n = learning.heard.len();
        if n < WAKE_TAKES {
            self.push_notice(format!("🎙 heard “{text}” ({n}/{WAKE_TAKES})"));
            return Some(vec![]);
        }
        let Learning { word, heard } = v.learning.take()?;
        let aliases = wake::learn(&word, &heard);
        v.wake = WakeWord::new(&word, &aliases);
        v.awake = false;
        let heard_as = std::iter::once(wake::normalize(&word))
            .chain(aliases.iter().cloned())
            .map(|a| format!("“{a}”"))
            .collect::<Vec<_>>()
            .join(", ");
        self.push_notice(format!(
            "🎙 heard “{text}” ({n}/{WAKE_TAKES}). The wake word is now “{word}”, recognized as \
             {heard_as} — saved to your config. Say “{word}” to start."
        ));
        Some(vec![Effect::Talk(TalkCmd::SaveWake { word, aliases })])
    }

    /// The wake word, heard while a reply is read aloud, stops the reply
    /// (and a running turn, as Esc does) and opens the conversation.
    fn interrupt_on_wake_word(&mut self, text: &str) -> Vec<Effect> {
        let reply = self.reply_so_far();
        let Some(v) = &mut self.voice else {
            return vec![];
        };
        let heard = v.speaking
            && v.wake
                .as_ref()
                .is_some_and(|w| w.find_over_reply(text, &reply).is_some());
        tracing::debug!(target: "voice", heard, "over the reply: {text:?}");
        if !heard {
            return vec![];
        }
        v.speaking = false;
        v.awake = true;
        v.last_active = Instant::now();
        self.dirty = true;
        let mut effects = vec![Effect::Talk(TalkCmd::Hush)];
        if self.running {
            self.cells
                .push(Cell::Notice("🎙 interrupted — cancelling turn".into()));
            effects.push(Effect::CancelTurn);
        } else {
            self.cells.push(Cell::Notice("🎙 interrupted".into()));
        }
        effects.push(Effect::Talk(TalkCmd::Chime));
        effects
    }

    /// The reply text since the last message sent: what is being read
    /// aloud, so its own echo isn't taken for the wake word.
    fn reply_so_far(&self) -> String {
        let mut parts: Vec<&str> = self
            .cells
            .iter()
            .rev()
            .take_while(|c| !matches!(c, Cell::User(_)))
            .filter_map(|c| match c {
                Cell::Assistant(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        parts.reverse();
        parts.join(" ")
    }

    /// Send a transcript as the user's message, marked as spoken.
    fn send_spoken(&mut self, text: String) -> Vec<Effect> {
        if self.history.last() != Some(&text) {
            self.history.push(text.clone());
        }
        self.interacted = true;
        self.scroll = 0;
        self.live_text = false;
        self.cells.push(Cell::User(format!("🎙 {text}")));
        self.dirty = true;
        self.spoken_turn = Some(SpokenTurn::new());
        vec![Effect::Submit(text)]
    }

    /// "Are you done?" during a turn: answer now (aloud when replies are),
    /// and keep working; nothing is queued.
    fn answer_status(&mut self, asked: &str) -> Vec<Effect> {
        let line = if self.running {
            match &self.activity {
                Some(doing) => {
                    format!("Please give me a moment, I'm still on it. I'm {doing} right now.")
                }
                None => "Please give me a moment, I'm still on it.".to_string(),
            }
        } else {
            "I'm waiting for you to answer the question on screen.".to_string()
        };
        let aloud = self.voice.as_ref().is_some_and(|v| v.aloud);
        self.push_notice(format!("🎙 {asked} — 🔊 {line}"));
        if let Some(t) = &mut self.spoken_turn {
            t.quiet_since = Instant::now();
        }
        if aloud {
            vec![Effect::Talk(TalkCmd::Say(line))]
        } else {
            vec![]
        }
    }

    /// A spoken message that has been quiet a while gets a short line
    /// ("let me think about that"); a long, quiet turn one more ("still
    /// working on it"). Never over a reply being read out.
    fn thinking_line(&mut self) -> Option<Vec<Effect>> {
        let t = self.spoken_turn.as_mut()?;
        let ended = (t.started && !self.running)
            || (!t.started && t.sent_at.elapsed() > Duration::from_secs(20));
        if ended {
            self.spoken_turn = None;
            return None;
        }
        let v = self.voice.as_ref()?;
        if !v.aloud || !v.fillers {
            return None;
        }
        if v.speaking {
            t.quiet_since = Instant::now();
            return None;
        }
        let quiet = t.quiet_since.elapsed();
        let line = if !t.replied && !t.hinted && quiet >= HINT_AFTER {
            t.hinted = true;
            if self.activity.is_some() {
                any_line(LOOKING_LINES)
            } else {
                any_line(THINKING_LINES)
            }
        } else if !t.stilled && quiet >= STILL_AFTER {
            t.stilled = true;
            any_line(STILL_LINES)
        } else {
            return None;
        };
        t.quiet_since = Instant::now();
        self.push_notice(format!("🔊 {line}"));
        Some(vec![Effect::Talk(TalkCmd::Say(line))])
    }

    fn on_agent(&mut self, event: AgentEvent) {
        // Prompt progress shows until the model produces anything else.
        if !matches!(
            event,
            AgentEvent::PromptProgress { .. }
                | AgentEvent::Usage(_)
                | AgentEvent::AuxUsage(_)
                | AgentEvent::SchedulerStats { .. }
        ) {
            self.prompt_progress = None;
        }
        match event {
            AgentEvent::PromptProgress { done, total } => {
                self.prompt_progress = Some((done, total));
            }
            AgentEvent::TurnStarted { .. } => {
                self.running = true;
                self.activity = None;
                if let Some(t) = &mut self.spoken_turn {
                    t.started = true;
                }
                self.reviewing = false;
                self.waiting_slot = false;
                self.active_agents.clear();
                self.running_agents.clear();
            }
            AgentEvent::AssistantText { delta } => {
                if let Some(t) = &mut self.spoken_turn
                    && !delta.trim().is_empty()
                {
                    t.replied = true;
                    t.quiet_since = Instant::now();
                }
                // Thinking is transient: once the answer starts, drop it;
                // a reviewed answer replaces its drafts.
                self.waiting_slot = false;
                self.drop_live_thinking();
                self.drop_drafts();
                if self.live_text
                    && let Some(Cell::Assistant(text)) = self.cells.last_mut()
                {
                    text.push_str(&delta);
                } else {
                    self.cells.push(Cell::Assistant(delta));
                    self.live_text = true;
                }
                // A reviewed answer arrives whole: its badge follows it.
                if !self.pending_after_answer.is_empty() {
                    self.cells.append(&mut self.pending_after_answer);
                    self.live_text = false;
                }
            }
            AgentEvent::Thinking { delta } => {
                self.waiting_slot = false;
                if self.live_text
                    && let Some(Cell::Thinking(text)) = self.cells.last_mut()
                {
                    text.push_str(&delta);
                } else {
                    self.cells.push(Cell::Thinking(delta));
                    self.live_text = true;
                }
            }
            AgentEvent::DraftText { delta } => {
                self.waiting_slot = false;
                if self.live_text
                    && let Some(Cell::Draft(text)) = self.cells.last_mut()
                {
                    text.push_str(&delta);
                } else {
                    while matches!(self.cells.last(), Some(Cell::Thinking(_))) {
                        self.cells.pop();
                    }
                    self.cells.push(Cell::Draft(delta));
                    self.live_text = true;
                }
            }
            AgentEvent::ScrutinyStarted { .. } => {
                self.reviewing = self.scrutiny.show != ScrutinyShow::Hidden;
            }
            AgentEvent::ScrutinyVerdict {
                kind,
                approved,
                revisions,
                findings,
            } => {
                self.reviewing = false;
                if self.scrutiny.show == ScrutinyShow::Hidden {
                    return;
                }
                self.live_text = false;
                match kind {
                    ScrutinyKind::Answer => {
                        if revisions > 0 {
                            let n = if revisions == 1 {
                                "1 revision".to_string()
                            } else {
                                format!("{revisions} revisions")
                            };
                            let tail = if approved {
                                ""
                            } else {
                                " (released with open findings)"
                            };
                            self.pending_after_answer
                                .push(Cell::Notice(format!("⚖ {n}{tail}")));
                        }
                        if self.scrutiny.show == ScrutinyShow::Findings
                            && !findings.trim().is_empty()
                        {
                            self.pending_after_answer.push(Cell::Findings(findings));
                        }
                    }
                    ScrutinyKind::Action if !approved => {
                        let first = findings.lines().next().unwrap_or("").to_string();
                        self.cells
                            .push(Cell::Notice(format!("⚖ action blocked by review: {first}")));
                        if self.scrutiny.show == ScrutinyShow::Findings {
                            self.cells.push(Cell::Findings(findings));
                        }
                    }
                    _ => {}
                }
            }
            AgentEvent::AuxUsage(u) => {
                self.prompt_tokens += u.prompt_tokens;
                self.completion_tokens += u.completion_tokens;
            }
            AgentEvent::SchedulerStats { lane, used, budget } => {
                self.slots = Some((lane, used, budget));
            }
            AgentEvent::Notice { message } => {
                self.live_text = false;
                self.cells.push(Cell::Notice(message));
            }
            AgentEvent::Crew(event) => self.on_crew(event),
            AgentEvent::ToolCallStarted {
                call_id,
                name,
                summary,
            } => {
                self.activity = Some(activity(&name, &summary));
                self.live_text = false;
                self.waiting_slot = false;
                // Thinking that led up to this tool call has served its purpose.
                self.drop_live_thinking();
                // A top-level `task` spawn (or `decide`, which runs fred
                // through it): one running subagent instance.
                if (name == "task" || name == "decide")
                    && let Some(agent) = agent_from_summary(&summary)
                {
                    self.running_agents.insert(call_id.clone(), agent);
                }
                self.cells.push(Cell::Tool(ToolCell {
                    call_id,
                    summary,
                    progress: Vec::new(),
                    result: None,
                }));
            }
            AgentEvent::ToolProgress { call_id, .. } if call_id == SLOT_WAIT_TAG => {
                self.waiting_slot = true;
            }
            AgentEvent::ToolProgress { call_id, chunk } => {
                // Subagent activity lights up the sidebar's agent row.
                if let Some(rest) = call_id.strip_prefix("task[")
                    && let Some(end) = rest.find(']')
                {
                    self.active_agents.insert(rest[..end].to_string());
                }
                // Only subagent activity gets a line on the card; bash output
                // is too chatty (matches the REPL's filter).
                if call_id.starts_with("task[")
                    && let Some(tool) = self.last_running_tool()
                {
                    tool.progress.push(format!("{call_id} {chunk}"));
                }
            }
            AgentEvent::ToolFinished {
                call_id,
                output_preview,
                is_error,
            } => {
                // A finishing task instance stops counting as running (it
                // stays in active_agents as "ran this turn").
                self.running_agents.remove(&call_id);
                self.activity = None;
                let first = output_preview
                    .lines()
                    .next()
                    .unwrap_or("(no output)")
                    .to_string();
                if let Some(tool) = self.tool_mut(&call_id) {
                    tool.result = Some((first, is_error));
                }
            }
            AgentEvent::PermissionRequested {
                request_id,
                summary,
                tool_name,
                detail,
            } => {
                self.permissions.push_back(PermissionPrompt {
                    request_id,
                    tool_name,
                    summary,
                    detail,
                });
            }
            AgentEvent::QuestionsAsked {
                request_id,
                questions,
            } => {
                // `ask_user` never sends an empty list.
                if !questions.is_empty() {
                    self.question_cards
                        .push_back(QuestionCard::new(request_id, questions));
                }
            }
            AgentEvent::QuestionsWithdrawn { request_id } => {
                self.question_cards.retain(|c| c.request_id != request_id);
            }
            AgentEvent::PermissionWithdrawn { request_id } => {
                // Switched to auto while the question was open: it went ahead.
                if let Some(at) = self
                    .permissions
                    .iter()
                    .position(|p| p.request_id == request_id)
                    && let Some(p) = self.permissions.remove(at)
                {
                    self.push_notice(format!("auto mode — approved {}", p.summary));
                    if at == 0 {
                        self.permission_scroll = 0;
                    }
                }
            }
            AgentEvent::ContextCompacted {
                before_tokens,
                after_tokens,
            } => {
                self.live_text = false;
                self.cells.push(Cell::Notice(format!(
                    "context compacted: ~{before_tokens} → ~{after_tokens} tokens"
                )));
            }
            AgentEvent::VerificationAttempt { attempt, max } => {
                self.live_text = false;
                self.cells.push(Cell::Notice(format!(
                    "verification found gaps — fixing (attempt {attempt}/{max})…"
                )));
            }
            AgentEvent::VerificationReport { ok, findings } => {
                self.live_text = false;
                self.reviewing = false;
                if ok && self.scrutiny.show == ScrutinyShow::Hidden {
                    return;
                }
                if ok {
                    self.cells
                        .push(Cell::Notice("✓ verified: matches the ask".into()));
                } else {
                    self.cells.push(Cell::Notice(format!(
                        "⚠ verification: gaps remain after retries:\n{}",
                        findings.trim()
                    )));
                }
            }
            AgentEvent::ModelChanged { display, .. } => {
                self.live_text = false;
                self.model_name = display.clone();
                self.cells.push(Cell::Notice(format!(
                    "model: {display} — context preserved"
                )));
            }
            AgentEvent::Usage(u) => {
                self.prompt_tokens += u.prompt_tokens;
                self.completion_tokens += u.completion_tokens;
                self.last_prompt_tokens = u.prompt_tokens;
            }
            AgentEvent::TurnFinished { .. } => {
                self.running = false;
                self.live_text = false;
                self.reviewing = false;
                self.waiting_slot = false;
                // No orphan thinking if the turn produced no visible output.
                self.drop_live_thinking();
                self.drop_drafts();
                self.cells.append(&mut self.pending_after_answer);
                // A cancelled turn can leave cards open; close them so they
                // stop rendering as in-flight.
                for cell in &mut self.cells {
                    if let Cell::Tool(t) = cell
                        && t.result.is_none()
                    {
                        t.result = Some(("(interrupted)".into(), true));
                    }
                }
                if self.mode == Mode::Plan {
                    self.cells.push(Cell::Notice(
                        "plan ready — Shift+Tab twice to AUTO (hands-off), then say 'proceed'"
                            .into(),
                    ));
                }
                // Turn done: if questions were queued mid-turn, ask whether to
                // run the next one now.
                if self.pending_queue_confirm.is_none()
                    && let Some(next) = self.queued_prompts.front().cloned()
                {
                    self.offer_next_queued(next);
                }
            }
            AgentEvent::Error { message, .. } => {
                self.live_text = false;
                self.cells.push(Cell::Error(message));
            }
        }
    }

    /// The session colour of crew member `name`, handing out the next
    /// palette colour on first contact.
    pub fn member_color(&mut self, name: &str) -> Color {
        if let Some(c) = self.crew_colors.get(name) {
            return *c;
        }
        let c = CREW_PALETTE[self.crew_colors.len() % CREW_PALETTE.len()];
        self.crew_colors.insert(name.to_string(), c);
        c
    }

    fn addr_color(&mut self, addr: &Addr) -> Option<Color> {
        match addr {
            Addr::Member(name) => Some(self.member_color(name)),
            _ => None,
        }
    }

    fn on_crew(&mut self, event: CrewEvent) {
        match event {
            CrewEvent::MemberSpawned { name, model } => {
                self.member_color(&name);
                let entry = self.roster.entry(name).or_insert(RosterEntry {
                    status: MemberStatus::Idle,
                    queued: 0,
                    model: String::new(),
                    tokens: 0,
                    dropped: None,
                });
                entry.model = model;
                entry.dropped = None;
                entry.status = MemberStatus::Idle;
            }
            CrewEvent::Status {
                name,
                status,
                queued,
            } => {
                if let Some(entry) = self.roster.get_mut(&name) {
                    entry.status = status;
                    entry.queued = queued;
                }
            }
            CrewEvent::Tokens { name, total } => {
                if let Some(entry) = self.roster.get_mut(&name) {
                    entry.tokens = total;
                }
            }
            CrewEvent::MemberDropped { name, reason } => {
                if let Some(entry) = self.roster.get_mut(&name) {
                    entry.status = MemberStatus::Idle;
                    entry.queued = 0;
                    entry.dropped = Some(reason);
                }
            }
            CrewEvent::Message { from, to, text, .. } => {
                // The user's side of crew conversations leaves one dim line
                // each way in the transcript, so scrollback stays complete.
                let user_side = matches!(to, Addr::User) || matches!(from, Addr::User);
                if user_side {
                    let first: String = text
                        .lines()
                        .next()
                        .unwrap_or("")
                        .chars()
                        .take(100)
                        .collect();
                    let more = text.lines().count() > 1 || text.chars().count() > 100;
                    let note = (matches!(to, Addr::User)
                        && self.right_pane != RightPane::Collaborate)
                        .then(|| format!("{from} replied in the crew pane — /collaborate"));
                    let line = CrewLine {
                        from_color: self.addr_color(&from),
                        to_color: self.addr_color(&to),
                        from: from.clone(),
                        to: to.clone(),
                        text: format!("{first}{}", if more { "…" } else { "" }),
                        note,
                    };
                    self.live_text = false;
                    self.cells.push(Cell::Crew(line));
                } else {
                    // Delegations still claim their colour, so the roster
                    // and feed stay consistent.
                    self.addr_color(&from);
                    self.addr_color(&to);
                }
                self.feed.push(FeedEntry { from, to, text });
                const FEED_CAP: usize = 500;
                if self.feed.len() > FEED_CAP {
                    self.feed.drain(..self.feed.len() - FEED_CAP);
                }
            }
        }
    }

    /// `/localmodel` — list the folder · `/localmodel <name|path>` — use a
    /// model · `/localmodel dir [path]` — (re)set the folder ·
    /// `/localmodel alias <alias> <name|path>` — save an alias.
    fn on_localmodel_command(&mut self, arg: &str) -> Vec<Effect> {
        let mut words = arg.splitn(2, char::is_whitespace);
        let first = words.next().unwrap_or("");
        let rest = words.next().unwrap_or("").trim();
        match first {
            "" => vec![Effect::LocalModel(LocalModelCmd::List)],
            "dir" | "folder" if rest.is_empty() => {
                self.ask_local_dir();
                vec![]
            }
            "dir" | "folder" => vec![Effect::LocalModel(LocalModelCmd::SetDir(rest.into()))],
            "alias" => match rest.split_once(char::is_whitespace) {
                Some((alias, model)) if !model.trim().is_empty() => {
                    vec![Effect::LocalModel(LocalModelCmd::Alias {
                        alias: alias.to_string(),
                        model: model.trim().to_string(),
                    })]
                }
                _ => {
                    self.push_notice("usage: /localmodel alias <alias> <model name or path>");
                    vec![]
                }
            },
            _ => vec![Effect::LocalModel(LocalModelCmd::Use(arg.to_string()))],
        }
    }

    /// `/thinking [on|off|status]`: critical-thinking mode, i.e. scrutiny of
    /// answers and work as a whole. A bare `/thinking` toggles; turning it
    /// back on restores exactly what `/thinking off` switched off.
    fn on_thinking_command(&mut self, arg: &str) -> Vec<Effect> {
        let on = match arg {
            "" => !self.scrutiny.thinking(),
            "on" => true,
            "off" => false,
            "status" | "?" => {
                let line = self.scrutiny.thinking_line();
                self.push_notice(line);
                return vec![];
            }
            other => {
                self.cells.push(Cell::Error(format!(
                    "unknown /thinking arg `{other}` (on | off | status)"
                )));
                return vec![];
            }
        };
        let (answers, work) = if on {
            if self.scrutiny.thinking() {
                (self.scrutiny.answers, self.scrutiny.work)
            } else {
                self.thinking_restore
                    .take()
                    .unwrap_or(self.scrutiny.when_on)
            }
        } else {
            if self.scrutiny.thinking() {
                self.thinking_restore = Some((self.scrutiny.answers, self.scrutiny.work));
            }
            (AnswerScrutiny::Off, false)
        };
        self.scrutiny.answers = answers;
        self.scrutiny.work = work;
        let line = self.scrutiny.thinking_line();
        self.push_notice(line);
        vec![Effect::Scrutiny(ScrutinyCmd::Mode { answers, work })]
    }

    /// `/scrutiny …`: update the mirror and tell the event loop.
    fn on_scrutiny_command(&mut self, arg: &str) -> Vec<Effect> {
        let mut words = arg.split_whitespace();
        let first = words.next().unwrap_or("");
        let second = words.next();
        let answers_on = |current: AnswerScrutiny| match current {
            AnswerScrutiny::Off => AnswerScrutiny::Substantial,
            other => other,
        };
        let effect = match (first, second) {
            ("", _) => {
                let line = self.scrutiny.describe();
                self.push_notice(line);
                return vec![];
            }
            ("off", None) => ScrutinyCmd::Mode {
                answers: AnswerScrutiny::Off,
                work: false,
            },
            ("answers", level) => {
                let answers = match level {
                    None => answers_on(self.scrutiny.answers),
                    Some("substantial") => AnswerScrutiny::Substantial,
                    Some("all") => AnswerScrutiny::All,
                    Some(other) => {
                        self.cells.push(Cell::Error(format!(
                            "unknown answers level `{other}` (substantial | all)"
                        )));
                        return vec![];
                    }
                };
                ScrutinyCmd::Mode {
                    answers,
                    work: false,
                }
            }
            ("work", None) => ScrutinyCmd::Mode {
                answers: AnswerScrutiny::Off,
                work: true,
            },
            ("all", None) => ScrutinyCmd::Mode {
                answers: answers_on(self.scrutiny.answers),
                work: true,
            },
            ("model", Some("clear")) => ScrutinyCmd::Critic(None),
            ("model", Some(name)) => ScrutinyCmd::Critic(Some(name.to_string())),
            ("show", Some(level)) => match level {
                "hidden" => ScrutinyCmd::Show(ScrutinyShow::Hidden),
                "badge" => ScrutinyCmd::Show(ScrutinyShow::Badge),
                "findings" => ScrutinyCmd::Show(ScrutinyShow::Findings),
                other => {
                    self.cells.push(Cell::Error(format!(
                        "unknown show level `{other}` (hidden | badge | findings)"
                    )));
                    return vec![];
                }
            },
            _ => {
                self.push_notice(
                    "usage: /scrutiny [off|answers|work|all] · /scrutiny model <name>|clear · /scrutiny show hidden|badge|findings",
                );
                return vec![];
            }
        };
        match &effect {
            ScrutinyCmd::Mode { answers, work } => {
                self.scrutiny.answers = *answers;
                self.scrutiny.work = *work;
                let line = self.scrutiny.describe();
                self.push_notice(line);
            }
            ScrutinyCmd::Show(show) => {
                self.scrutiny.show = *show;
                let line = self.scrutiny.describe();
                self.push_notice(line);
            }
            // Resolved by the event loop, which confirms or reports.
            ScrutinyCmd::Critic(_) => {}
        }
        vec![Effect::Scrutiny(effect)]
    }

    /// `/pane …` and `/collaborate …`.
    fn set_pane(&mut self, pane: RightPane) {
        self.right_pane = pane;
        self.pane_scroll = 0;
        if !self.pane_visible() {
            self.push_notice(format!(
                "the terminal is too narrow for the right pane (needs {SIDEBAR_MIN_FRAME} columns)"
            ));
        }
        self.dirty = true;
    }

    fn on_key(&mut self, k: KeyEvent) -> Vec<Effect> {
        if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c') {
            return self.on_ctrl_c();
        }
        // A pending permission prompt captures the keyboard (except Ctrl+C);
        // arrows scroll the modal body, y/a/n decide.
        if let Some(prompt) = self.permissions.front() {
            let decision = match k.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => Some(PermissionDecision::Allow),
                KeyCode::Char('a') | KeyCode::Char('A') => Some(PermissionDecision::AlwaysAllow),
                KeyCode::Char('n') | KeyCode::Char('N') => Some(PermissionDecision::Deny),
                _ => None,
            };
            if let Some(decision) = decision {
                let request_id = prompt.request_id;
                self.permissions.pop_front();
                self.permission_scroll = 0;
                self.dirty = true;
                return vec![Effect::Reply {
                    request_id,
                    decision,
                }];
            }
            match k.code {
                KeyCode::Up => self.permission_scroll = self.permission_scroll.saturating_sub(1),
                KeyCode::Down => self.permission_scroll += 1,
                KeyCode::PageUp => {
                    self.permission_scroll = self.permission_scroll.saturating_sub(10)
                }
                KeyCode::PageDown => self.permission_scroll += 10,
                _ => return vec![],
            }
            self.dirty = true;
            return vec![];
        }
        if !self.question_cards.is_empty() {
            return self.on_question_key(k);
        }
        // A pending "run the next queued question?" prompt captures y/n/Esc.
        if self.pending_queue_confirm.is_some() {
            match k.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    let text = self.pending_queue_confirm.take().unwrap();
                    self.queued_prompts.pop_front();
                    self.interacted = true;
                    self.scroll = 0;
                    self.live_text = false;
                    self.cells.push(Cell::User(text.clone()));
                    self.dirty = true;
                    return vec![Effect::Submit(text)];
                }
                KeyCode::Char('n') | KeyCode::Char('N') => {
                    self.pending_queue_confirm = None;
                    self.queued_prompts.pop_front();
                    self.push_notice("skipped");
                    // Offer the next one, if any.
                    if let Some(next) = self.queued_prompts.front().cloned() {
                        self.offer_next_queued(next);
                    }
                    return vec![];
                }
                KeyCode::Esc => {
                    // Stop asking; leave the rest of the queue intact.
                    self.pending_queue_confirm = None;
                    self.push_notice("queue paused — the remaining questions stay queued");
                    return vec![];
                }
                _ => return vec![],
            }
        }
        // The `@`-file completer intercepts navigation/accept keys while open;
        // other keys fall through so typing still edits the input and refilters.
        if self.file_completer.is_some()
            && matches!(
                k.code,
                KeyCode::Up | KeyCode::Down | KeyCode::Tab | KeyCode::Enter | KeyCode::Esc
            )
        {
            return self.file_completer_key(k.code);
        }
        // The `/context` dashboard captures the keyboard: scroll or dismiss.
        if self.context_open {
            match k.code {
                KeyCode::Up => self.context_scroll = self.context_scroll.saturating_sub(1),
                KeyCode::Down => self.context_scroll += 1,
                KeyCode::PageUp => self.context_scroll = self.context_scroll.saturating_sub(10),
                KeyCode::PageDown => self.context_scroll += 10,
                KeyCode::Esc | KeyCode::Enter => {
                    self.context_open = false;
                    self.context_scroll = 0;
                }
                _ => {}
            }
            self.dirty = true;
            return vec![];
        }
        // The `/ram` slider: ←→ choose, Enter saves, Esc leaves it as it was.
        if let Some(slider) = &mut self.ram_slider {
            let len = slider.profiles.len();
            match k.code {
                KeyCode::Left | KeyCode::Up => {
                    slider.selected = slider.selected.saturating_sub(1);
                }
                KeyCode::Right | KeyCode::Down => {
                    slider.selected = (slider.selected + 1).min(len - 1);
                }
                KeyCode::Enter => {
                    let slider = self.ram_slider.take().expect("open");
                    self.dirty = true;
                    let profile = slider.profiles[slider.selected].profile;
                    let then_switch = slider.pending.map(|p| p.name);
                    if slider.selected == slider.current && then_switch.is_none() {
                        return vec![];
                    }
                    return vec![Effect::SetRam {
                        profile,
                        then_switch,
                    }];
                }
                KeyCode::Esc => {
                    if let Some(p) = self.ram_slider.take().and_then(|s| s.pending) {
                        self.push_notice(format!(
                            "kept `{}` — `{}` was not loaded",
                            self.model_name, p.name
                        ));
                    }
                }
                _ => {}
            }
            self.dirty = true;
            return vec![];
        }
        // The `/model` picker overlay captures the keyboard next.
        if let Some(picker) = &mut self.model_picker {
            let len = picker.entries.len();
            match k.code {
                KeyCode::Up => {
                    picker.selected = (picker.selected + len - 1) % len;
                    self.dirty = true;
                }
                KeyCode::Down => {
                    picker.selected = (picker.selected + 1) % len;
                    self.dirty = true;
                }
                KeyCode::Enter => {
                    let choice = picker.entries[picker.selected].value.clone();
                    let is_current = picker.current == Some(picker.selected);
                    self.model_picker = None;
                    self.dirty = true;
                    if !is_current {
                        return vec![Effect::SwitchModel(choice)];
                    }
                }
                KeyCode::Esc => {
                    self.model_picker = None;
                    self.dirty = true;
                }
                _ => {}
            }
            return vec![];
        }
        match k.code {
            KeyCode::Enter => {
                let text = self.input.text().trim().to_string();
                if text.is_empty() {
                    return vec![];
                }
                // Shell-style recall: remember every submit, skipping
                // immediate repeats, and drop out of history browsing.
                if self.history.last() != Some(&text) {
                    self.history.push(text.clone());
                }
                self.history_pos = None;
                self.history_draft.clear();
                // Any submit — prompt or slash command — leaves the landing.
                self.interacted = true;
                self.input.take();
                self.scroll = 0;
                self.live_text = false;
                self.dirty = true;
                // The answer to /localmodel's "where are your models?" — a
                // folder, even an absolute one, is not a slash command.
                if self.awaiting_local_dir && looks_like_folder(&text) {
                    self.awaiting_local_dir = false;
                    self.cells.push(Cell::User(text.clone()));
                    return vec![Effect::LocalModel(LocalModelCmd::SetDir(text))];
                }
                self.awaiting_local_dir = false;
                // `@name …` talks to a crew member, never the main agent; the
                // crew echoes it as a dim line.
                if let Some(effects) = self.crew_route(&text) {
                    return effects;
                }
                self.cells.push(Cell::User(text.clone()));
                if let Some(rest) = text.strip_prefix("/model")
                    && (rest.is_empty() || rest.starts_with(char::is_whitespace))
                {
                    let arg = rest.trim();
                    return if arg.is_empty() {
                        vec![Effect::ListModels]
                    } else {
                        vec![Effect::SwitchModel(arg.to_string())]
                    };
                }
                if let Some(rest) = text.strip_prefix("/localmodel")
                    && (rest.is_empty() || rest.starts_with(char::is_whitespace))
                {
                    return self.on_localmodel_command(rest.trim());
                }
                if let Some(rest) = text.strip_prefix("/talk")
                    && (rest.is_empty() || rest.starts_with(char::is_whitespace))
                {
                    return self.on_talk_command(rest.trim());
                }
                if let Some(rest) = text.strip_prefix("/loop")
                    && (rest.is_empty() || rest.starts_with(char::is_whitespace))
                {
                    return self.on_loop_command(rest.trim());
                }
                if let Some(rest) = text.strip_prefix("/thinking")
                    && (rest.is_empty() || rest.starts_with(char::is_whitespace))
                {
                    return self.on_thinking_command(rest.trim());
                }
                if let Some(rest) = text.strip_prefix("/ram")
                    && (rest.is_empty() || rest.starts_with(char::is_whitespace))
                {
                    let arg = rest.trim();
                    if arg.is_empty() {
                        return vec![Effect::OpenRam];
                    }
                    return match rocinante_core::ram::RamProfile::parse(arg) {
                        Some(profile) => vec![Effect::SetRam {
                            profile,
                            then_switch: None,
                        }],
                        None => {
                            self.cells.push(Cell::Error(format!(
                                "unknown memory profile `{arg}` (low | medium | high | xhigh | ultra)"
                            )));
                            vec![]
                        }
                    };
                }
                if let Some(rest) = text.strip_prefix("/mouse")
                    && (rest.is_empty() || rest.starts_with(char::is_whitespace))
                {
                    let on = match rest.trim() {
                        "" => !self.mouse,
                        "on" => true,
                        "off" => false,
                        other => {
                            self.cells.push(Cell::Error(format!(
                                "unknown /mouse arg `{other}` (on | off)"
                            )));
                            return vec![];
                        }
                    };
                    self.mouse = on;
                    self.push_notice(if on {
                        "mouse: on — the wheel scrolls what's under the pointer; select text with Shift+drag (Option+drag on macOS)"
                    } else {
                        "mouse: off — click-drag selects text; scroll with PgUp/PgDn and Shift+PgUp/PgDn"
                    });
                    return vec![Effect::SetMouse(on)];
                }
                if let Some(rest) = text.strip_prefix("/think")
                    && (rest.is_empty() || rest.starts_with(char::is_whitespace))
                {
                    match rest.trim() {
                        "on" => self.think = true,
                        "off" => self.think = false,
                        "" => {
                            self.push_notice(format!(
                                "thinking: {}",
                                if self.think { "on" } else { "off" }
                            ));
                            return vec![];
                        }
                        other => {
                            self.cells.push(Cell::Error(format!(
                                "unknown /think arg `{other}` (on | off)"
                            )));
                            return vec![];
                        }
                    }
                    self.push_notice(format!(
                        "thinking: {}",
                        if self.think { "on" } else { "off" }
                    ));
                    return vec![Effect::SetThink(self.think)];
                }
                if let Some(rest) = text.strip_prefix("/submodel")
                    && (rest.is_empty() || rest.starts_with(char::is_whitespace))
                {
                    let arg = rest.trim();
                    return match arg {
                        "" => {
                            self.push_notice(format!(
                                "subagent model: {}",
                                self.submodel.as_deref().unwrap_or("none (profiles decide)")
                            ));
                            vec![]
                        }
                        "clear" | "off" => vec![Effect::UnpinSubmodel],
                        name => vec![Effect::PinSubmodel(name.to_string())],
                    };
                }
                if let Some(rest) = text.strip_prefix("/effort")
                    && (rest.is_empty() || rest.starts_with(char::is_whitespace))
                {
                    let arg = rest.trim();
                    if arg.is_empty() {
                        self.push_notice(format!("effort: {}", self.effort));
                        return vec![];
                    }
                    match arg.parse::<Effort>() {
                        Ok(effort) => {
                            self.effort = effort;
                            if effort == Effort::Low {
                                self.think = false;
                            }
                            self.push_notice(format!("effort: {effort}"));
                            return vec![Effect::SetEffort(effort)];
                        }
                        Err(e) => {
                            self.cells.push(Cell::Error(e));
                            return vec![];
                        }
                    }
                }
                if let Some(rest) = text.strip_prefix("/config")
                    && (rest.is_empty() || rest.starts_with(char::is_whitespace))
                {
                    return vec![Effect::Submit(rocinante_core::prompt::config_prompt(
                        rest.trim(),
                    ))];
                }
                if text == "/init" {
                    return vec![
                        Effect::InitTrustNote,
                        Effect::Submit(rocinante_core::prompt::init_prompt().to_string()),
                    ];
                }
                if text == "/commit" {
                    return vec![Effect::Submit(
                        rocinante_core::prompt::commit_prompt().to_string(),
                    )];
                }
                if text == "/compact" {
                    return vec![Effect::Compact];
                }
                if text == "/clear" {
                    return vec![Effect::Clear(false)];
                }
                if text == "/clear --all" {
                    return vec![Effect::Clear(true)];
                }
                if text == "/update" {
                    return vec![Effect::Update];
                }
                if let Some(rest) = text.strip_prefix("/uninstall")
                    && (rest.is_empty() || rest.starts_with(char::is_whitespace))
                {
                    let confirmed = rest.split_whitespace().any(|t| t == "confirm");
                    let purge = rest.split_whitespace().any(|t| t == "--purge");
                    return vec![Effect::Uninstall { confirmed, purge }];
                }
                if text == "/trust" {
                    return vec![Effect::Trust];
                }
                if let Some(effects) = self.mode_command(&text) {
                    return effects;
                }
                if text == "/context" {
                    return vec![Effect::OpenContextDashboard];
                }
                if let Some(rest) = text.strip_prefix("/pane")
                    && (rest.is_empty() || rest.starts_with(char::is_whitespace))
                {
                    match rest.trim() {
                        "status" => self.set_pane(RightPane::Status),
                        "collaborate" | "crew" => self.set_pane(RightPane::Collaborate),
                        "context" => self.set_pane(RightPane::Context),
                        _ => self.push_notice("usage: /pane status | collaborate | context"),
                    }
                    return vec![];
                }
                if let Some(rest) = text
                    .strip_prefix("/collaborate")
                    .or_else(|| text.strip_prefix("/collaboration"))
                    && (rest.is_empty() || rest.starts_with(char::is_whitespace))
                {
                    match rest.trim() {
                        "off" => self.set_pane(RightPane::Status),
                        // A bare `/collaborate` toggles the pane.
                        "" if self.right_pane == RightPane::Collaborate => {
                            self.set_pane(RightPane::Status)
                        }
                        "" => {
                            if self.session.crew.is_empty() {
                                self.push_notice(
                                    "the crew is off ([crew] persistent = false, or no [agents]) — the pane shows delegations only",
                                );
                            }
                            self.set_pane(RightPane::Collaborate);
                        }
                        _ => self.push_notice("usage: /collaborate | /collaborate off"),
                    }
                    return vec![];
                }
                if let Some(rest) = text.strip_prefix("/scrutiny")
                    && (rest.is_empty() || rest.starts_with(char::is_whitespace))
                {
                    return self.on_scrutiny_command(rest.trim());
                }
                if let Some(rest) = text.strip_prefix("/toolbox")
                    && (rest.is_empty() || rest.starts_with(char::is_whitespace))
                {
                    return vec![Effect::Toolbox(rest.trim().to_string())];
                }
                if text == "/verify" {
                    return vec![Effect::Verify];
                }
                if let Some(rest) = text.strip_prefix("/remember")
                    && (rest.is_empty() || rest.starts_with(char::is_whitespace))
                {
                    let rule = rest.trim();
                    if rule.is_empty() {
                        self.push_notice("usage: /remember <a preference or rule to record>");
                        return vec![];
                    }
                    return vec![Effect::Submit(rocinante_core::prompt::remember_prompt(
                        rule,
                    ))];
                }
                // A plain question typed mid-turn is queued, not run now; the
                // user is asked whether to run it once the turn finishes.
                if self.running {
                    self.queued_prompts.push_back(text.clone());
                    let n = self.queued_prompts.len();
                    self.push_notice(format!("queued (#{n}) — you'll be asked after this turn"));
                    return vec![];
                }
                // Typing over a reply being read out stops it.
                if let Some(v) = &mut self.voice
                    && v.speaking
                {
                    v.speaking = false;
                    return vec![Effect::Talk(TalkCmd::Hush), Effect::Submit(text)];
                }
                vec![Effect::Submit(text)]
            }
            KeyCode::Char('d') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                if self.input.is_empty() {
                    vec![Effect::Quit]
                } else {
                    vec![]
                }
            }
            KeyCode::Char(c)
                if !k
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.input.insert(c);
                self.scroll = 0;
                self.refresh_file_completer();
                self.dirty = true;
                vec![]
            }
            KeyCode::Backspace => {
                self.input.backspace();
                self.scroll = 0;
                self.refresh_file_completer();
                self.dirty = true;
                vec![]
            }
            KeyCode::Left => {
                self.input.cursor = self.input.cursor.saturating_sub(1);
                self.dirty = true;
                vec![]
            }
            KeyCode::Right => {
                self.input.cursor = (self.input.cursor + 1).min(self.input.chars.len());
                self.dirty = true;
                vec![]
            }
            KeyCode::Home => {
                self.input.cursor = 0;
                self.dirty = true;
                vec![]
            }
            KeyCode::End => {
                self.input.cursor = self.input.chars.len();
                self.dirty = true;
                vec![]
            }
            KeyCode::Up => {
                // Up a row in the box; from the first row, back in history.
                if let Some(to) = self.input.row_up(self.input_text_width()) {
                    self.input.cursor = to;
                    self.dirty = true;
                    return vec![];
                }
                if self.history.is_empty() {
                    return vec![];
                }
                let pos = match self.history_pos {
                    None => {
                        self.history_draft = self.input.text();
                        self.history.len() - 1
                    }
                    Some(i) => i.saturating_sub(1),
                };
                self.history_pos = Some(pos);
                let recalled = self.history[pos].clone();
                let width = self.input_text_width();
                self.input.set_on_first_row(&recalled, width);
                self.scroll = 0;
                self.dirty = true;
                vec![]
            }
            KeyCode::Down => {
                // Down a row in the box; from the last row, on in history.
                if let Some(to) = self.input.row_down(self.input_text_width()) {
                    self.input.cursor = to;
                    self.dirty = true;
                    return vec![];
                }
                let Some(i) = self.history_pos else {
                    return vec![];
                };
                if i + 1 < self.history.len() {
                    self.history_pos = Some(i + 1);
                    let recalled = self.history[i + 1].clone();
                    self.input.set(&recalled);
                } else {
                    self.history_pos = None;
                    let draft = std::mem::take(&mut self.history_draft);
                    self.input.set(&draft);
                }
                self.scroll = 0;
                self.dirty = true;
                vec![]
            }
            KeyCode::BackTab => {
                // Turbo is never cycled into, only left.
                self.mode = match self.mode {
                    Mode::Normal => Mode::Auto,
                    Mode::Auto => Mode::Plan,
                    Mode::Plan | Mode::Turbo => Mode::Normal,
                };
                self.dirty = true;
                vec![Effect::SetMode(self.mode)]
            }
            KeyCode::Esc if self.awaiting_local_dir => {
                self.awaiting_local_dir = false;
                self.push_notice(
                    "ok — no model folder set; `/localmodel /path/to/model.gguf` still works",
                );
                vec![]
            }
            KeyCode::Esc if self.voice.as_ref().is_some_and(|v| v.speaking) => {
                // Stop reading the reply out; a running turn is cancelled
                // as usual.
                if let Some(v) = &mut self.voice {
                    v.speaking = false;
                }
                self.dirty = true;
                let mut effects = vec![Effect::Talk(TalkCmd::Hush)];
                if self.running {
                    self.cells.push(Cell::Notice("cancelling turn".into()));
                    effects.push(Effect::CancelTurn);
                }
                effects
            }
            KeyCode::Esc => {
                if self.running {
                    self.cells.push(Cell::Notice("cancelling turn".into()));
                    self.dirty = true;
                    vec![Effect::CancelTurn]
                } else {
                    if self.right_pane != RightPane::Status {
                        self.right_pane = RightPane::Status;
                        self.pane_scroll = 0;
                        self.dirty = true;
                    }
                    vec![]
                }
            }
            // Pane scroll: the feed counts up from its newest line, the
            // context breakdown down from its top.
            KeyCode::PageUp if k.modifiers.contains(KeyModifiers::SHIFT) => {
                if self.right_pane == RightPane::Context {
                    self.pane_scroll = self.pane_scroll.saturating_sub(10);
                } else {
                    self.pane_scroll += 10;
                }
                self.dirty = true;
                vec![]
            }
            KeyCode::PageDown if k.modifiers.contains(KeyModifiers::SHIFT) => {
                if self.right_pane == RightPane::Context {
                    self.pane_scroll += 10;
                } else {
                    self.pane_scroll = self.pane_scroll.saturating_sub(10);
                }
                self.dirty = true;
                vec![]
            }
            KeyCode::PageUp => {
                self.scroll_by(self.transcript_height() as i32);
                vec![]
            }
            KeyCode::PageDown => {
                self.scroll_by(-(self.transcript_height() as i32));
                vec![]
            }
            _ => vec![],
        }
    }

    /// Offer a queued question for a go-ahead: record the pending choice and
    /// prompt the user with `[y/n]`.
    fn offer_next_queued(&mut self, text: String) {
        self.push_notice(format!("run next queued question? [y/n] — {text}"));
        self.pending_queue_confirm = Some(text);
    }

    /// Recompute the `@`-file completer from the token under the cursor. Opens
    /// it when the cursor sits in an `@…` token with matches, closes it
    /// otherwise. Case-insensitive substring match, capped at 20 rows.
    fn refresh_file_completer(&mut self) {
        let cursor = self.input.cursor;
        // Walk back to the `@` that starts the token; stop at whitespace.
        let mut at = None;
        let mut i = cursor;
        while i > 0 {
            i -= 1;
            match self.input.chars[i] {
                '@' => {
                    at = Some(i);
                    break;
                }
                c if c.is_whitespace() => break,
                _ => {}
            }
        }
        let Some(start) = at else {
            self.file_completer = None;
            return;
        };
        let token: String = self.input.chars[start + 1..cursor].iter().collect();
        let needle = token.to_lowercase();
        let matches: Vec<String> = self
            .project_files
            .iter()
            .filter(|p| needle.is_empty() || p.to_lowercase().contains(&needle))
            .take(20)
            .cloned()
            .collect();
        if matches.is_empty() {
            self.file_completer = None;
            return;
        }
        let selected = self
            .file_completer
            .as_ref()
            .map(|f| f.selected.min(matches.len() - 1))
            .unwrap_or(0);
        self.file_completer = Some(FileCompleter {
            matches,
            selected,
            token_start: start,
        });
    }

    /// Handle a navigation/accept key for the open `@`-file completer. Enter
    /// and Tab insert the highlighted path (never submitting); Esc closes it.
    fn file_completer_key(&mut self, code: KeyCode) -> Vec<Effect> {
        let Some(fc) = &mut self.file_completer else {
            return vec![];
        };
        let len = fc.matches.len();
        match code {
            KeyCode::Up => {
                fc.selected = (fc.selected + len - 1) % len;
                self.dirty = true;
            }
            KeyCode::Down => {
                fc.selected = (fc.selected + 1) % len;
                self.dirty = true;
            }
            KeyCode::Tab | KeyCode::Enter => {
                let path = fc.matches[fc.selected].clone();
                let start = fc.token_start;
                self.file_completer = None;
                self.replace_at_token(start, &path);
                self.dirty = true;
            }
            KeyCode::Esc => {
                self.file_completer = None;
                self.dirty = true;
            }
            _ => {}
        }
        vec![]
    }

    /// Replace the `@token` spanning `start..cursor` with `@<path> `.
    fn replace_at_token(&mut self, start: usize, path: &str) {
        let cursor = self.input.cursor;
        self.input.chars.drain(start..cursor);
        self.input.cursor = start;
        self.input.insert_str(&format!("@{path} "));
    }

    /// `/loop` — bare shows status, `stop` disarms, `<interval> <prompt>` arms.
    fn on_loop_command(&mut self, arg: &str) -> Vec<Effect> {
        match arg {
            "" => match &self.loop_spec {
                Some(armed) => {
                    let left = armed.next_due.saturating_duration_since(Instant::now());
                    self.push_notice(format!(
                        "loop: every {} — {} (next in {})",
                        interval::display(armed.every),
                        armed.prompt,
                        interval::display(Duration::from_secs(left.as_secs().max(1)))
                    ));
                }
                None => self.push_notice("no loop armed"),
            },
            "stop" => {
                if self.loop_spec.take().is_some() {
                    self.push_notice("loop stopped");
                } else {
                    self.push_notice("no loop armed");
                }
            }
            _ => {
                let (spec, prompt) = match arg.split_once(char::is_whitespace) {
                    Some((s, p)) => (s, p.trim()),
                    None => (arg, ""),
                };
                if prompt.is_empty() {
                    self.push_notice("usage: /loop <interval> <prompt> | /loop stop | /loop");
                    return vec![];
                }
                match interval::parse(spec) {
                    Ok(every) => {
                        self.loop_spec = Some(LoopSpec {
                            prompt: prompt.to_string(),
                            every,
                            next_due: Instant::now() + every,
                        });
                        self.push_notice(format!(
                            "loop armed: every {} — {prompt}",
                            interval::display(every)
                        ));
                    }
                    Err(e) => {
                        self.live_text = false;
                        self.cells.push(Cell::Error(e));
                        self.dirty = true;
                    }
                }
            }
        }
        vec![]
    }

    fn on_ctrl_c(&mut self) -> Vec<Effect> {
        let now = Instant::now();
        if self
            .last_ctrl_c
            .is_some_and(|t| now.duration_since(t) < QUIT_WINDOW)
        {
            return vec![Effect::Quit];
        }
        self.last_ctrl_c = Some(now);
        self.dirty = true;
        vec![]
    }

    /// Wheel events scroll what is under the pointer: the right pane, the
    /// transcript, or — over the input box — the prompt history, as the
    /// arrow keys do. Overlays keep the wheel as Up/Down.
    fn on_mouse(&mut self, m: MouseEvent) -> Vec<Effect> {
        if matches!(
            m.kind,
            MouseEventKind::Down(_) | MouseEventKind::Drag(_) | MouseEventKind::Up(_)
        ) {
            return self.on_click(m);
        }
        let up = match m.kind {
            MouseEventKind::ScrollUp => true,
            MouseEventKind::ScrollDown => false,
            _ => return vec![],
        };
        let arrow = if up { KeyCode::Up } else { KeyCode::Down };
        if self.overlay_open() || !self.interacted {
            return self.on_key(KeyEvent::new(arrow, KeyModifiers::NONE));
        }
        match self.region_at(m.column, m.row) {
            Region::Pane => {
                if self.right_pane == RightPane::Status {
                    return vec![];
                }
                // The crew feed counts up from its newest line; the
                // context breakdown counts down from its top.
                let older = up != (self.right_pane == RightPane::Context);
                if older {
                    self.pane_scroll += WHEEL_LINES;
                } else {
                    self.pane_scroll = self.pane_scroll.saturating_sub(WHEEL_LINES);
                }
                self.dirty = true;
                vec![]
            }
            Region::Input => self.on_key(KeyEvent::new(arrow, KeyModifiers::NONE)),
            Region::Transcript => {
                self.scroll_by(if up {
                    WHEEL_LINES as i32
                } else {
                    -(WHEEL_LINES as i32)
                });
                vec![]
            }
        }
    }

    /// A popup owns the keys and the mouse.
    fn overlay_open(&self) -> bool {
        self.context_open
            || self.model_picker.is_some()
            || self.ram_slider.is_some()
            || !self.permissions.is_empty()
            || !self.question_cards.is_empty()
            || self.file_completer.is_some()
    }

    /// The transcript line and display column under (`col`, `row`), as last
    /// drawn; None off the transcript or past its last line.
    fn transcript_point(&self, col: u16, row: u16) -> Option<(usize, usize)> {
        let v = self.transcript_view.get();
        let a = v.area;
        let inside = col >= a.x && col < a.x + a.width && row >= a.y && row < a.y + a.height;
        let i = usize::from(row.checked_sub(a.y)?);
        (inside && i < v.shown).then(|| (v.first + i, usize::from(col - a.x)))
    }

    /// Clicks: a drag on the transcript selects text, right-click copies
    /// the selection (or, with none, the message under the pointer), and
    /// Ctrl+click opens the link under it.
    fn on_click(&mut self, m: MouseEvent) -> Vec<Effect> {
        if self.overlay_open() || !self.interacted {
            return vec![];
        }
        match m.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.dirty = true;
                self.selection = None;
                let Some(at) = self.transcript_point(m.column, m.row) else {
                    return vec![];
                };
                if m.modifiers.contains(KeyModifiers::CONTROL) {
                    return self.open_link_at(at);
                }
                self.selection = Some(Selection {
                    anchor: at,
                    head: at,
                });
                self.selecting = true;
                vec![]
            }
            MouseEventKind::Drag(MouseButton::Left) if self.selecting => {
                let v = self.transcript_view.get();
                let a = v.area;
                // Past the top or bottom: scroll, and select up to the edge.
                let head = if m.row < a.y {
                    self.scroll_by(1);
                    (v.first.saturating_sub(1), 0)
                } else if m.row >= a.y + a.height || usize::from(m.row - a.y) >= v.shown {
                    if self.scroll > 0 {
                        self.scroll_by(-1);
                    }
                    (v.first + v.shown, 0)
                } else {
                    let col = m.column.clamp(a.x, a.x + a.width) - a.x;
                    (v.first + usize::from(m.row - a.y), usize::from(col))
                };
                if let Some(sel) = &mut self.selection {
                    sel.head = head;
                }
                self.dirty = true;
                vec![]
            }
            MouseEventKind::Up(MouseButton::Left) if self.selecting => {
                self.selecting = false;
                if self.selection.is_some_and(|s| s.is_empty()) {
                    self.selection = None;
                }
                self.dirty = true;
                vec![]
            }
            // macOS can turn Ctrl+click into a right-click: still a link.
            MouseEventKind::Down(MouseButton::Right)
                if m.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                match self.transcript_point(m.column, m.row) {
                    Some(at) => self.open_link_at(at),
                    None => vec![],
                }
            }
            MouseEventKind::Down(MouseButton::Right) => self.copy_at(m.column, m.row),
            _ => vec![],
        }
    }

    /// The transcript's lines as plain text, wrapped as last drawn, and the
    /// message each came from.
    fn transcript_texts(&self) -> (Vec<String>, Vec<usize>) {
        let width = match self.transcript_view.get().width {
            0 => self.transcript_width(),
            w => w,
        };
        let (lines, owners) = transcript_lines_owned(&self.cells, width);
        (lines.iter().map(line_text).collect(), owners)
    }

    fn copy_at(&mut self, col: u16, row: u16) -> Vec<Effect> {
        if let Some(sel) = self.selection.filter(|s| !s.is_empty()) {
            let (texts, _) = self.transcript_texts();
            let text = selected_text(&texts, sel);
            if !text.trim().is_empty() {
                return vec![Effect::Copy {
                    text,
                    what: "the selection",
                }];
            }
        }
        let Some((line, _)) = self.transcript_point(col, row) else {
            return vec![];
        };
        let (_, owners) = self.transcript_texts();
        let text = owners
            .get(line)
            .and_then(|&i| self.cells.get(i))
            .and_then(cell_text);
        match text {
            Some(text) => vec![Effect::Copy {
                text,
                what: "this message",
            }],
            None => {
                self.push_notice("drag over text to select it, then right-click to copy it");
                vec![]
            }
        }
    }

    fn open_link_at(&mut self, (line, col): (usize, usize)) -> Vec<Effect> {
        let (texts, owners) = self.transcript_texts();
        let width = self.transcript_view.get().width.max(8);
        let url = link_at(&texts, line, col, width).or_else(|| {
            let word = word_at(texts.get(line)?, col)?;
            let raw = owners
                .get(line)
                .and_then(|&i| self.cells.get(i))
                .and_then(cell_text)?;
            markdown_link(&raw, &word)
        });
        match url {
            Some(url) => {
                self.push_notice(format!("opening {url}"));
                vec![Effect::OpenUrl(url)]
            }
            None => {
                self.push_notice("no link there: Ctrl+click a web address or a link");
                vec![]
            }
        }
    }

    /// Which part of the chat view the cell at (`col`, `row`) belongs to;
    /// mirrors the layout `view::view` draws.
    fn region_at(&self, col: u16, row: u16) -> Region {
        let (w, h) = self.viewport;
        let inner_x = MARGIN_X;
        let inner_w = w.saturating_sub(2 * MARGIN_X);
        if self.pane_visible() {
            let pane_x = inner_x + inner_w.saturating_sub(self.pane_width());
            if col >= pane_x {
                return Region::Pane;
            }
        }
        let main_w = if self.pane_visible() {
            inner_w.saturating_sub(self.pane_width() + SIDEBAR_GAP)
        } else {
            inner_w
        };
        let bottom = h.saturating_sub(MARGIN_Y); // one past the last row
        let input_top = bottom
            .saturating_sub(STATUS_HEIGHT)
            .saturating_sub(u16::from(self.mode == Mode::Turbo))
            .saturating_sub(self.input_box_height(main_w));
        if row >= input_top {
            Region::Input
        } else {
            Region::Transcript
        }
    }

    fn scroll_by(&mut self, delta: i32) {
        let target = self.scroll as i64 + delta as i64;
        self.scroll = target.clamp(0, self.max_scroll() as i64) as usize;
        self.dirty = true;
    }

    pub fn transcript_height(&self) -> usize {
        self.viewport
            .1
            .saturating_sub(INPUT_HEIGHT + STATUS_HEIGHT)
            .saturating_sub(u16::from(self.mode == Mode::Turbo))
            .max(1) as usize
    }

    /// Transcript column width; shared with the view so scroll math and
    /// rendering can't disagree about wrapping.
    pub fn transcript_width(&self) -> usize {
        let inner = self.viewport.0.saturating_sub(2 * MARGIN_X);
        if self.pane_visible() {
            inner.saturating_sub(self.pane_width() + SIDEBAR_GAP) as usize
        } else {
            inner as usize
        }
    }

    fn max_scroll(&self) -> usize {
        transcript_lines(&self.cells, self.transcript_width())
            .len()
            .saturating_sub(self.transcript_height())
    }

    fn tool_mut(&mut self, call_id: &str) -> Option<&mut ToolCell> {
        self.cells.iter_mut().rev().find_map(|c| match c {
            Cell::Tool(t) if t.call_id == call_id && t.result.is_none() => Some(t),
            _ => None,
        })
    }

    fn last_running_tool(&mut self) -> Option<&mut ToolCell> {
        self.cells.iter_mut().rev().find_map(|c| match c {
            Cell::Tool(t) if t.result.is_none() => Some(t),
            _ => None,
        })
    }
}

/// Roster wording for a member's state.
pub fn member_status_text(entry: &RosterEntry) -> String {
    if let Some(reason) = &entry.dropped {
        return format!("dropped ({reason})");
    }
    match &entry.status {
        MemberStatus::Idle => "idle".into(),
        MemberStatus::Working { step, .. } => step.clone(),
        MemberStatus::WaitingPermission => "waiting for permission".into(),
        MemberStatus::Queued(n) => format!("{n} queued"),
        MemberStatus::WaitingSlot => "waiting for slot".into(),
        MemberStatus::WaitingWrite { holder } => format!("waits for {holder}"),
    }
}

/// Extract the agent name from a task tool's summary, `task[<agent>]: …`.
fn agent_from_summary(summary: &str) -> Option<String> {
    let rest = summary
        .strip_prefix("task[")
        .or_else(|| summary.strip_prefix("decide["))?;
    let end = rest.find(']')?;
    Some(rest[..end].to_string())
}

/// Cyan used for the user-prompt bar and tool heads.
const CYAN: Color = Color::Rgb(0x00, 0xB4, 0xD8);

/// Flatten cells into wrapped, styled display lines for a given width. Pure, so
/// the scroll math in `update` and the renderer in `view` can't disagree.
/// Assistant and Notice cells run through the markdown renderer; every other
/// cell builds its single-style spans inline (bar/marker + body).
pub fn transcript_lines(cells: &[Cell], width: usize) -> Vec<Line<'static>> {
    transcript_lines_owned(cells, width).0
}

/// [`transcript_lines`], and the index of the cell each line came from.
pub fn transcript_lines_owned(cells: &[Cell], width: usize) -> (Vec<Line<'static>>, Vec<usize>) {
    let width = width.max(8);
    let mut out: Vec<Line<'static>> = Vec::new();
    let mut owners: Vec<usize> = Vec::new();
    for (index, cell) in cells.iter().enumerate() {
        owners.resize(out.len(), index.saturating_sub(1));
        match cell {
            Cell::User(text) => {
                let bar = Style::new().fg(CYAN);
                let body = Style::new().add_modifier(Modifier::BOLD);
                out.extend(wrapped_lines("▌ ", bar, text, body, width));
            }
            Cell::Assistant(text) => {
                if text.is_empty() {
                    continue;
                }
                out.extend(markdown::render(text, width, Style::new()));
            }
            Cell::Thinking(text) => {
                if text.is_empty() {
                    continue;
                }
                let s = Style::new().fg(Color::DarkGray).add_modifier(Modifier::DIM);
                out.extend(wrapped_lines("∴ ", s, text, s, width));
            }
            Cell::Draft(text) => {
                if text.is_empty() {
                    continue;
                }
                let s = Style::new().fg(Color::DarkGray).add_modifier(Modifier::DIM);
                out.extend(wrapped_lines("✎ ", s, text, s, width));
            }
            Cell::Findings(text) => {
                // Collapsed: the head of the critique, dim.
                const SHOWN: usize = 6;
                let s = Style::new().fg(Color::DarkGray);
                let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
                let mut body = lines
                    .iter()
                    .take(SHOWN)
                    .copied()
                    .collect::<Vec<_>>()
                    .join("\n");
                if lines.len() > SHOWN {
                    body.push_str(&format!("\n… (+{} more)", lines.len() - SHOWN));
                }
                out.extend(wrapped_lines("⚖ critic: ", s, "", s, width));
                out.extend(wrapped_lines("  ", s, &body, s, width));
            }
            Cell::Tool(t) => {
                let head = Style::new().fg(Color::Cyan);
                match t.summary.split_once('\n') {
                    // A multi-line shell command: its script as code.
                    Some((first, rest)) if first.starts_with("bash: ") => {
                        out.extend(wrapped_lines("⏺ ", head, first, head, width));
                        let runs: Vec<_> = crate::shell_code::segments(first, rest)
                            .iter()
                            .flat_map(|(lang, code)| crate::highlight::highlight(lang, code))
                            .collect();
                        for line in markdown::code_lines(&runs, width.saturating_sub(2)) {
                            let mut spans = vec![Span::raw("  ")];
                            spans.extend(line.spans);
                            out.push(Line::from(spans));
                        }
                    }
                    _ => out.extend(wrapped_lines("⏺ ", head, &t.summary, head, width)),
                }
                match &t.result {
                    Some((preview, is_error)) => {
                        let (prefix, s) = if *is_error {
                            ("  ✗ ", Style::new().fg(Color::Red))
                        } else {
                            ("  ✓ ", Style::new().fg(Color::Green))
                        };
                        out.extend(wrapped_lines(prefix, s, preview, s, width));
                    }
                    None => {
                        let skip = t.progress.len().saturating_sub(PROGRESS_TAIL);
                        let s = Style::new().fg(Color::DarkGray);
                        for line in &t.progress[skip..] {
                            out.extend(wrapped_lines("    ", s, line, s, width));
                        }
                    }
                }
            }
            Cell::Notice(text) => {
                out.extend(markdown::render(
                    text,
                    width,
                    Style::new().fg(Color::DarkGray),
                ));
            }
            Cell::Crew(c) => out.extend(crew_line(c, width)),
            Cell::Error(text) => {
                let s = Style::new().fg(Color::Red);
                out.extend(wrapped_lines("! ", s, text, s, width));
            }
        }
        out.push(Line::default());
    }
    while out.last().is_some_and(is_blank_line) {
        out.pop();
    }
    owners.resize(out.len(), cells.len().saturating_sub(1));
    (out, owners)
}

/// A rendered line as plain text.
pub fn line_text(line: &Line) -> String {
    line.spans.iter().map(|s| s.content.as_ref()).collect()
}

/// The chars of `line` whose display columns fall in `from..to`.
fn columns(line: &str, from: usize, to: usize) -> String {
    let mut col = 0;
    let mut out = String::new();
    for c in line.chars() {
        if col >= to {
            break;
        }
        if col >= from {
            out.push(c);
        }
        col += c.width().unwrap_or(0);
    }
    out
}

/// The text a selection covers, one transcript line per line, trailing
/// spaces trimmed.
pub fn selected_text(texts: &[String], sel: Selection) -> String {
    let ((l0, c0), (l1, c1)) = sel.ordered();
    let mut out: Vec<String> = Vec::new();
    for (l, text) in texts.iter().enumerate().take(l1 + 1).skip(l0) {
        let from = if l == l0 { c0 } else { 0 };
        let to = if l == l1 { c1 } else { usize::MAX };
        out.push(columns(text, from, to).trim_end().to_string());
    }
    out.join("\n")
}

/// A message's own text, for copying it whole.
fn cell_text(cell: &Cell) -> Option<String> {
    match cell {
        Cell::User(t)
        | Cell::Assistant(t)
        | Cell::Thinking(t)
        | Cell::Draft(t)
        | Cell::Findings(t)
        | Cell::Notice(t)
        | Cell::Error(t) => Some(t.clone()).filter(|t| !t.trim().is_empty()),
        _ => None,
    }
}

/// The char range of the run of non-space chars at display column `col`.
fn token_at(line: &str, col: usize) -> Option<(usize, usize)> {
    let chars: Vec<char> = line.chars().collect();
    let mut at = None;
    let mut c = 0;
    for (i, ch) in chars.iter().enumerate() {
        let w = ch.width().unwrap_or(0).max(1);
        if col >= c && col < c + w {
            at = Some(i);
            break;
        }
        c += w;
    }
    let at = at.filter(|&i| !chars[i].is_whitespace())?;
    let start = chars[..at]
        .iter()
        .rposition(|c| c.is_whitespace())
        .map_or(0, |i| i + 1);
    let end = chars[at..]
        .iter()
        .position(|c| c.is_whitespace())
        .map_or(chars.len(), |i| at + i);
    Some((start, end))
}

/// The word at display column `col`, without punctuation around it.
fn word_at(line: &str, col: usize) -> Option<String> {
    let (a, b) = token_at(line, col)?;
    let word: String = line.chars().skip(a).take(b - a).collect();
    let word = word.trim_matches(|c: char| !c.is_alphanumeric());
    (!word.is_empty()).then(|| word.to_string())
}

/// Whether a line ran up to the wrap width: a word on its edge may go on
/// on the next line.
fn runs_to_edge(line: &str, width: usize) -> bool {
    let used: usize = line
        .trim_end()
        .chars()
        .map(|c| c.width().unwrap_or(0))
        .sum();
    used + 2 >= width
}

/// The web address at display column `col` of transcript line `line`,
/// joined back together when it wrapped across lines.
pub fn link_at(texts: &[String], line: usize, col: usize, width: usize) -> Option<String> {
    let text = texts.get(line)?;
    let (a, b) = token_at(text, col)?;
    let chars = |t: &str, a: usize, b: usize| -> String { t.chars().skip(a).take(b - a).collect() };
    let mut joined = chars(text, a, b);
    // Back: this token opens its line, and the line above ended on its edge.
    let mut l = line;
    let mut first = a;
    while l > 0 && first == text_indent(&texts[l]) && runs_to_edge(&texts[l - 1], width) {
        let above: Vec<char> = texts[l - 1].trim_end().chars().collect();
        let n = above.len();
        let start = above
            .iter()
            .rposition(|c| c.is_whitespace())
            .map_or(0, |i| i + 1);
        let above: String = above.into_iter().collect();
        joined = format!("{}{joined}", chars(&above, start, n));
        l -= 1;
        first = start;
        if line - l > 8 {
            break;
        }
    }
    // On: this token ends its line on the edge, and the next line goes on.
    let mut l = line;
    let mut end = b;
    while texts[l].trim_end().chars().count() == end
        && runs_to_edge(&texts[l], width)
        && l + 1 < texts.len()
    {
        let below = &texts[l + 1];
        let start = text_indent(below);
        let stop = below
            .chars()
            .skip(start)
            .position(char::is_whitespace)
            .map_or(below.chars().count(), |i| start + i);
        if stop == start {
            break;
        }
        joined.push_str(&chars(below, start, stop));
        l += 1;
        end = stop;
        if l - line > 8 {
            break;
        }
    }
    let at = joined.find("https://").or_else(|| joined.find("http://"))?;
    let url = trim_url(&joined[at..]);
    crate::desktop::is_web_address(url).then(|| url.to_string())
}

/// Chars of leading space on a line.
fn text_indent(line: &str) -> usize {
    line.chars().take_while(|c| c.is_whitespace()).count()
}

/// A web address without the punctuation prose puts after it.
fn trim_url(url: &str) -> &str {
    let mut url = url.trim_end_matches(['.', ',', ';', ':', '!', '?', '\'', '"', '`', '>', '*']);
    for (open, close) in [('(', ')'), ('[', ']')] {
        while url.ends_with(close) && url.matches(open).count() < url.matches(close).count() {
            url = &url[..url.len() - 1];
            url = url.trim_end_matches(['.', ',', ';', ':', '!', '?']);
        }
    }
    url
}

/// The target of the markdown link `[label](url)` in `raw` whose label has
/// `word` (the label is what the transcript shows).
fn markdown_link(raw: &str, word: &str) -> Option<String> {
    let word = word.to_lowercase();
    let mut rest = raw;
    while let Some(at) = rest.find("](") {
        let label_start = rest[..at].rfind('[').map_or(0, |i| i + 1);
        let label = &rest[label_start..at];
        let after = &rest[at + 2..];
        let Some(close) = after.find(')') else { break };
        let url = after[..close].trim();
        let url = url.split_whitespace().next().unwrap_or("");
        if label.to_lowercase().contains(&word) && crate::desktop::is_web_address(url) {
            return Some(url.to_string());
        }
        rest = &after[close..];
    }
    None
}

/// Whether a line typed after "where are your models?" is a folder rather
/// than a slash command: anything not starting with `/`, or a `/` path with
/// more than one component (`/home/me/models`), or an existing folder.
/// What becomes of words heard under a wake word.
enum Gate {
    Send(String),
    /// Just the wake word: the conversation opened, nothing to send.
    Woke,
    /// No wake word, and no conversation open.
    Drop,
}

/// A word `/talk wake` can learn: one to three words of letters.
fn wake_word_ok(word: &str) -> Result<(), String> {
    let ok = word.chars().count() <= 30
        && word.split_whitespace().count() <= 3
        && word.chars().any(char::is_alphabetic)
        && word
            .chars()
            .all(|c| c.is_alphabetic() || c == ' ' || c == '-' || c == '\'');
    if ok {
        Ok(())
    } else {
        Err(format!(
            "/talk wake {word}: a wake word is one to three words of letters, e.g. /talk wake Jarvis"
        ))
    }
}

/// The name in `/talk <name>`: who Rocinante is talking to.
fn talk_name(raw: &str) -> Result<String, String> {
    let name = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if name.chars().count() > MAX_TALK_NAME {
        return Err(format!(
            "/talk: a name of at most {MAX_TALK_NAME} characters, please"
        ));
    }
    if !name
        .chars()
        .all(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '\'' | '.'))
    {
        return Err(format!(
            "/talk {name}: names are letters, spaces, hyphens and apostrophes — e.g. /talk Donald"
        ));
    }
    Ok(name)
}

fn looks_like_folder(text: &str) -> bool {
    if !text.starts_with('/') {
        return true;
    }
    let first = text.split_whitespace().next().unwrap_or("");
    first[1..].contains('/') || std::path::Path::new(text).is_dir()
}

/// `holden → you: first line…` with each member's name in their colour and
/// the message dim, wrapped under the header.
fn crew_line(c: &CrewLine, width: usize) -> Vec<Line<'static>> {
    let dim = Style::new().fg(Color::DarkGray);
    let name_style = |color: Option<Color>| match color {
        Some(color) => Style::new().fg(color).add_modifier(Modifier::BOLD),
        None => dim,
    };
    let head = format!("{} → {}: ", c.from, c.to);
    let head_width = head.chars().count();
    let mut body = c.text.clone();
    if let Some(note) = &c.note {
        body.push_str(&format!("  ({note})"));
    }
    let mut out = Vec::new();
    let body_width = width.saturating_sub(head_width).max(8);
    for (i, line) in wrap_text(&body, body_width).into_iter().enumerate() {
        let mut spans = Vec::new();
        if i == 0 {
            spans.push(Span::styled(c.from.to_string(), name_style(c.from_color)));
            spans.push(Span::styled(" → ", dim));
            spans.push(Span::styled(c.to.to_string(), name_style(c.to_color)));
            spans.push(Span::styled(": ", dim));
        } else {
            spans.push(Span::raw(" ".repeat(head_width)));
        }
        spans.push(Span::styled(line, dim));
        out.push(Line::from(spans));
    }
    out
}

/// A display line with no visible content (the inter-cell spacer, or a trailing
/// blank from a rendered cell).
fn is_blank_line(line: &Line) -> bool {
    line.spans.iter().all(|s| s.content.is_empty())
}

/// Wrap `body` to `width` behind a styled `prefix`, keeping continuation lines
/// indented to the prefix width. The prefix (bar/marker) and body carry their
/// own styles so a cyan bar can front bold text.
fn wrapped_lines(
    prefix: &str,
    prefix_style: Style,
    body: &str,
    body_style: Style,
    width: usize,
) -> Vec<Line<'static>> {
    let prefix_width = prefix.chars().count();
    let body_width = width.saturating_sub(prefix_width).max(4);
    let indent = " ".repeat(prefix_width);
    let mut out = Vec::new();
    for (i, line) in wrap_text(body, body_width).into_iter().enumerate() {
        let mut spans = Vec::new();
        if i == 0 {
            if !prefix.is_empty() {
                spans.push(Span::styled(prefix.to_string(), prefix_style));
            }
        } else if prefix_width > 0 {
            spans.push(Span::styled(indent.clone(), body_style));
        }
        spans.push(Span::styled(line, body_style));
        out.push(Line::from(spans));
    }
    out
}

/// Greedy word wrap on char count (v1: no grapheme/display-width handling).
pub fn wrap_text(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut out = Vec::new();
    for raw in text.split('\n') {
        let chars: Vec<char> = raw.chars().collect();
        if chars.len() <= width {
            out.push(raw.to_string());
            continue;
        }
        let mut start = 0;
        while start < chars.len() {
            let end = (start + width).min(chars.len());
            let brk = if end < chars.len() {
                chars[start..end]
                    .iter()
                    .rposition(|c| *c == ' ')
                    .map(|p| start + p + 1)
                    .unwrap_or(end)
            } else {
                end
            };
            out.push(
                chars[start..brk]
                    .iter()
                    .collect::<String>()
                    .trim_end()
                    .to_string(),
            );
            start = brk;
            while start < chars.len() && chars[start] == ' ' {
                start += 1;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use rocinante_providers::Usage;

    fn app() -> App {
        App::new("test-model".into(), Mode::Normal, (80, 24), vec![])
    }

    fn key(code: KeyCode) -> Msg {
        Msg::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn ctrl(c: char) -> Msg {
        Msg::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL))
    }

    fn agent(event: AgentEvent) -> Msg {
        Msg::Agent(event)
    }

    fn type_str(app: &mut App, s: &str) {
        for c in s.chars() {
            app.update(key(KeyCode::Char(c)));
        }
    }

    fn started(app: &mut App) {
        app.update(agent(AgentEvent::TurnStarted {
            turn_id: Uuid::new_v4(),
        }));
    }

    fn tool_started(app: &mut App, call_id: &str, summary: &str) {
        app.update(agent(AgentEvent::ToolCallStarted {
            call_id: call_id.into(),
            name: "bash".into(),
            summary: summary.into(),
        }));
    }

    #[test]
    fn input_layout_counts_the_cursor_and_breaks_at_newlines() {
        let rows = |t: &str, cursor: usize, w: usize| {
            let chars: Vec<char> = t.chars().collect();
            input_layout(&chars, cursor, w)
        };
        assert_eq!(rows("", 0, 10), (vec!["▌".to_string()], 0)); // just the cursor
        assert_eq!(rows("abcdefghi", 9, 10).0.len(), 1); // 9 chars + cursor
        assert_eq!(rows("abcdefghij", 10, 10).0, ["abcdefghij", "▌"]); // the cursor wraps
        assert_eq!(
            rows("ab\n\ncd", 6, 10),
            (vec!["ab".into(), "".into(), "cd▌".into()], 2)
        );
        assert_eq!(
            rows("abcdef\ngh", 1, 4),
            (vec!["a▌bc".into(), "def".into(), "gh".into()], 0)
        );
        assert_eq!(rows("abcde", 5, 0).0.len(), 6); // degenerate width clamps to 1 col
    }

    /// Up and Down move a row within the box (wrapped rows and newlines
    /// alike), keeping the column; only from the first row does Up go back
    /// in history, and only from the last row does Down go forward.
    #[test]
    fn up_and_down_walk_the_box_rows_before_history() {
        let mut a = app();
        a.input_width.set(4);
        a.history = vec!["one".into(), "older\nentry".into()];
        a.input.set("abcdefgh\nij"); // rows: abcd | efgh | (cursor) | ij
        a.input.cursor = 10; // after "i"
        a.update(key(KeyCode::Up));
        assert_eq!(
            a.input.cursor, 8,
            "the line above's end, on the row it gets"
        );
        assert_eq!(
            input_layout(&a.input.chars, a.input.cursor, 4).0,
            ["abcd", "efgh", "▌", "ij"]
        );
        a.update(key(KeyCode::Up));
        assert_eq!(a.input.cursor, 4, "same column one row up");
        a.update(key(KeyCode::Up));
        assert_eq!(a.input.cursor, 0);
        a.update(key(KeyCode::Down));
        a.update(key(KeyCode::Down));
        assert_eq!(a.input.cursor, 8);
        a.update(key(KeyCode::Down));
        assert_eq!(a.input.cursor, 9, "into the next line, same column");
        a.input.cursor = 10;
        a.update(key(KeyCode::Down));
        assert_eq!(
            a.input.text(),
            "abcdefgh\nij",
            "the last row, no history after: nothing happens"
        );
        a.input.set("abcdefghi\njk"); // rows: abcd | efgh | i | jk
        a.input.cursor = 11; // after "j"
        a.update(key(KeyCode::Up));
        assert_eq!(a.input.cursor, 9, "clamped to the shorter row's end");
        a.update(key(KeyCode::Up));
        assert_eq!(a.input.cursor, 5);
        a.input.set("abcdefgh\nij");
        a.input.cursor = 2;
        a.update(key(KeyCode::Up));
        assert_eq!(
            a.input.text(),
            "older\nentry",
            "the first row: back in history"
        );
        assert_eq!(a.input.cursor, 3, "on its first row");
        a.update(key(KeyCode::Up));
        assert_eq!(a.input.text(), "one", "so Up keeps going back");
        a.update(key(KeyCode::Down));
        assert_eq!(a.input.text(), "older\nentry");
        assert_eq!(a.input.cursor, 11, "at its end: on its last row");
        a.update(key(KeyCode::Down));
        assert_eq!(
            a.input.text(),
            "abcdefgh\nij",
            "past the newest: the draft is back"
        );
    }

    #[test]
    fn input_box_height_grows_with_text() {
        let mut a = app();
        // Box width 24 → 20 inner columns after borders + padding.
        assert_eq!(a.input_box_height(24), INPUT_HEIGHT);
        type_str(&mut a, &"x".repeat(45)); // 46 display chars → 3 rows
        assert_eq!(a.input_box_height(24), 5);
        type_str(&mut a, &"x".repeat(400));
        assert_eq!(a.input_box_height(24), MAX_INPUT_ROWS as u16 + 2);
    }

    #[test]
    fn history_recall_up_down() {
        let mut a = app();
        type_str(&mut a, "first prompt");
        a.update(key(KeyCode::Enter));
        type_str(&mut a, "second prompt");
        a.update(key(KeyCode::Enter));
        // Draft in progress, then browse history.
        type_str(&mut a, "dra");
        a.update(key(KeyCode::Up));
        assert_eq!(a.input.text(), "second prompt");
        a.update(key(KeyCode::Up));
        assert_eq!(a.input.text(), "first prompt");
        a.update(key(KeyCode::Up)); // floor at oldest
        assert_eq!(a.input.text(), "first prompt");
        a.update(key(KeyCode::Down));
        assert_eq!(a.input.text(), "second prompt");
        a.update(key(KeyCode::Down)); // past newest: restore the draft
        assert_eq!(a.input.text(), "dra");
    }

    #[test]
    fn history_skips_consecutive_duplicates() {
        let mut a = app();
        type_str(&mut a, "same");
        a.update(key(KeyCode::Enter));
        type_str(&mut a, "same");
        a.update(key(KeyCode::Enter));
        assert_eq!(a.history, vec!["same".to_string()]);
    }

    fn model_entries(names: &[&str]) -> Vec<rocinante_core::provider_factory::ModelEntry> {
        names
            .iter()
            .map(|n| rocinante_core::provider_factory::ModelEntry {
                value: n.to_string(),
                label: n.to_string(),
            })
            .collect()
    }

    #[test]
    fn model_picker_captures_keys_and_switches() {
        let mut a = app();
        a.open_model_picker(model_entries(&["alpha", "beta", "gamma"]), Some(1));
        // Preselected on the current model.
        assert_eq!(a.model_picker.as_ref().unwrap().selected, 1);
        // Typing must not reach the input while open.
        type_str(&mut a, "xyz");
        assert!(a.input.is_empty());
        a.update(key(KeyCode::Down));
        let effects = a.update(key(KeyCode::Enter));
        assert_eq!(effects, vec![Effect::SwitchModel("gamma".into())]);
        assert!(a.model_picker.is_none());
    }

    #[test]
    fn model_picker_wraps_and_esc_closes_without_switch() {
        let mut a = app();
        a.open_model_picker(model_entries(&["alpha", "beta"]), Some(0));
        a.update(key(KeyCode::Up)); // wraps 0 -> 1
        assert_eq!(a.model_picker.as_ref().unwrap().selected, 1);
        let effects = a.update(key(KeyCode::Esc));
        assert_eq!(effects, vec![]);
        assert!(a.model_picker.is_none());
        // Enter on the current model closes without switching.
        a.open_model_picker(model_entries(&["alpha"]), Some(0));
        let effects = a.update(key(KeyCode::Enter));
        assert_eq!(effects, vec![]);
    }

    fn ram_choices(fits: [Option<bool>; 5]) -> Vec<RamChoice> {
        rocinante_core::ram::RamProfile::ALL
            .into_iter()
            .zip(fits)
            .map(|(profile, fits)| RamChoice {
                profile,
                limit: format!("{} GB", profile.gib()),
                fits,
            })
            .collect()
    }

    #[test]
    fn ram_slider_moves_with_arrows_and_saves_on_enter() {
        use rocinante_core::ram::RamProfile;
        let mut a = app();
        assert_eq!(submit(&mut a, "/ram"), vec![Effect::OpenRam]);
        assert_eq!(
            submit(&mut a, "/ram xHigh"),
            vec![Effect::SetRam {
                profile: RamProfile::Xhigh,
                then_switch: None
            }]
        );
        assert_eq!(submit(&mut a, "/ram huge"), vec![]);
        a.open_ram_slider(ram_choices([None; 5]), 2, "16 GB of memory".into(), None);
        type_str(&mut a, "abc");
        assert!(a.input.is_empty(), "the slider owns the keys");
        a.update(key(KeyCode::Right));
        a.update(key(KeyCode::Right));
        a.update(key(KeyCode::Right)); // stops at Ultra
        assert_eq!(a.ram_slider.as_ref().unwrap().selected, 4);
        a.update(key(KeyCode::Left));
        let effects = a.update(key(KeyCode::Enter));
        assert_eq!(
            effects,
            vec![Effect::SetRam {
                profile: RamProfile::Xhigh,
                then_switch: None
            }]
        );
        assert!(a.ram_slider.is_none());
        // Enter on the current profile with nothing waiting changes nothing.
        a.open_ram_slider(ram_choices([None; 5]), 2, String::new(), None);
        assert_eq!(a.update(key(KeyCode::Enter)), vec![]);
    }

    #[test]
    fn a_switch_waiting_on_the_slider_starts_where_the_model_fits() {
        use rocinante_core::ram::RamProfile;
        let mut a = app();
        let pending = PendingSwitch {
            name: "local/Phi-4".into(),
            why: "Phi-4 needs about 18.9 GB".into(),
        };
        let fits = [
            Some(false),
            Some(false),
            Some(false),
            Some(true),
            Some(true),
        ];
        a.open_ram_slider(ram_choices(fits), 2, String::new(), Some(pending.clone()));
        assert_eq!(a.ram_slider.as_ref().unwrap().selected, 3);
        assert_eq!(
            a.update(key(KeyCode::Enter)),
            vec![Effect::SetRam {
                profile: RamProfile::Xhigh,
                then_switch: Some("local/Phi-4".into())
            }]
        );
        // Esc keeps the model and the profile, and says so.
        a.open_ram_slider(ram_choices(fits), 2, String::new(), Some(pending));
        assert_eq!(a.update(key(KeyCode::Esc)), vec![]);
        assert!(a.ram_slider.is_none());
        assert!(matches!(a.cells.last(), Some(Cell::Notice(n)) if n.contains("was not loaded")));
    }

    #[test]
    fn permission_prompt_scrolls_with_arrows() {
        let mut a = app();
        a.update(agent(AgentEvent::PermissionRequested {
            request_id: Uuid::new_v4(),
            tool_name: "write".into(),
            summary: "write: big.rs".into(),
            detail: Some("+line\n".repeat(200)),
        }));
        a.update(key(KeyCode::Down));
        a.update(key(KeyCode::PageDown));
        assert_eq!(a.permission_scroll, 11);
        a.update(key(KeyCode::Up));
        assert_eq!(a.permission_scroll, 10);
        // Deciding resets the scroll.
        let effects = a.update(key(KeyCode::Char('y')));
        assert_eq!(effects.len(), 1);
        assert_eq!(a.permission_scroll, 0);
    }

    #[test]
    fn effort_command_sets_tier_and_low_clears_think() {
        let mut a = app();
        // Bare shows current (default high), no effect.
        type_str(&mut a, "/effort");
        assert_eq!(a.update(key(KeyCode::Enter)), vec![]);
        assert!(matches!(a.cells.last(), Some(Cell::Notice(n)) if n.contains("high")));
        // Set low: effect emitted, think indicator cleared.
        a.think = true;
        type_str(&mut a, "/effort low");
        let effects = a.update(key(KeyCode::Enter));
        assert_eq!(effects, vec![Effect::SetEffort(Effort::Low)]);
        assert_eq!(a.effort, Effort::Low);
        assert!(!a.think);
        // Bad arg errors without an effect.
        type_str(&mut a, "/effort extreme");
        assert_eq!(a.update(key(KeyCode::Enter)), vec![]);
        assert!(matches!(a.cells.last(), Some(Cell::Error(_))));
    }

    #[test]
    fn submodel_command_pins_and_clears() {
        let mut a = app();
        // Bare shows current pin state.
        type_str(&mut a, "/submodel");
        assert_eq!(a.update(key(KeyCode::Enter)), vec![]);
        assert!(matches!(a.cells.last(), Some(Cell::Notice(n)) if n.contains("none")));
        // Name emits the pin effect (validation happens in the event loop).
        type_str(&mut a, "/submodel glm-5.2:cloud");
        assert_eq!(
            a.update(key(KeyCode::Enter)),
            vec![Effect::PinSubmodel("glm-5.2:cloud".into())]
        );
        // Clear emits the unpin effect.
        type_str(&mut a, "/submodel clear");
        assert_eq!(a.update(key(KeyCode::Enter)), vec![Effect::UnpinSubmodel]);
    }

    #[test]
    fn model_command_bare_lists() {
        let mut a = app();
        type_str(&mut a, "/model");
        let effects = a.update(key(KeyCode::Enter));
        assert_eq!(effects, vec![Effect::ListModels]);
    }

    #[test]
    fn model_command_with_arg_switches() {
        let mut a = app();
        type_str(&mut a, "/model glm-5.2:cloud");
        let effects = a.update(key(KeyCode::Enter));
        assert_eq!(effects, vec![Effect::SwitchModel("glm-5.2:cloud".into())]);
    }

    #[test]
    fn model_changed_updates_status_and_notices() {
        let mut a = app();
        a.update(agent(AgentEvent::ModelChanged {
            model: "kimi-k2.5:cloud".into(),
            display: "kimiko".into(),
        }));
        assert_eq!(a.model_name, "kimiko", "interface shows the alias");
        assert!(matches!(a.cells.last(), Some(Cell::Notice(n)) if n.contains("kimiko")));
    }

    #[test]
    fn plan_mode_turn_finish_offers_execution() {
        let mut a = app();
        a.mode = Mode::Plan;
        a.update(agent(AgentEvent::TurnFinished {
            turn_id: Uuid::new_v4(),
        }));
        assert!(matches!(a.cells.last(), Some(Cell::Notice(n)) if n.contains("plan ready")));

        let mut b = app();
        b.update(agent(AgentEvent::TurnFinished {
            turn_id: Uuid::new_v4(),
        }));
        assert!(b.cells.is_empty(), "no offer outside plan mode");
    }

    #[test]
    fn compact_command_emits_effect() {
        let mut a = app();
        type_str(&mut a, "/compact");
        assert_eq!(a.update(key(KeyCode::Enter)), vec![Effect::Compact]);
    }

    #[test]
    fn streaming_deltas_accumulate_in_one_cell() {
        let mut a = app();
        started(&mut a);
        a.update(agent(AgentEvent::AssistantText {
            delta: "Hel".into(),
        }));
        a.update(agent(AgentEvent::AssistantText { delta: "lo".into() }));
        assert_eq!(a.cells, vec![Cell::Assistant("Hello".into())]);
        assert!(a.running);
    }

    #[test]
    fn thinking_dropped_when_answer_starts() {
        let mut a = app();
        started(&mut a);
        a.update(agent(AgentEvent::Thinking {
            delta: "let me reason".into(),
        }));
        assert_eq!(a.cells, vec![Cell::Thinking("let me reason".into())]);
        a.update(agent(AgentEvent::AssistantText {
            delta: "the answer".into(),
        }));
        // Thinking is gone; only the answer remains.
        assert_eq!(a.cells, vec![Cell::Assistant("the answer".into())]);
    }

    #[test]
    fn thinking_dropped_on_tool_call() {
        let mut a = app();
        started(&mut a);
        a.update(agent(AgentEvent::Thinking {
            delta: "i should list files".into(),
        }));
        tool_started(&mut a, "c1", "bash: ls");
        assert!(
            !a.cells.iter().any(|c| matches!(c, Cell::Thinking(_))),
            "thinking must be cleared before a tool call: {:?}",
            a.cells
        );
    }

    #[test]
    fn text_after_tool_call_starts_new_cell() {
        let mut a = app();
        started(&mut a);
        a.update(agent(AgentEvent::AssistantText {
            delta: "before".into(),
        }));
        tool_started(&mut a, "c1", "bash: ls");
        a.update(agent(AgentEvent::AssistantText {
            delta: "after".into(),
        }));
        assert_eq!(a.cells.len(), 3);
        assert_eq!(a.cells[0], Cell::Assistant("before".into()));
        assert_eq!(a.cells[2], Cell::Assistant("after".into()));
    }

    #[test]
    fn text_after_turn_finished_starts_new_cell() {
        let mut a = app();
        started(&mut a);
        a.update(agent(AgentEvent::AssistantText {
            delta: "one".into(),
        }));
        a.update(agent(AgentEvent::TurnFinished {
            turn_id: Uuid::new_v4(),
        }));
        assert!(!a.running);
        started(&mut a);
        a.update(agent(AgentEvent::AssistantText {
            delta: "two".into(),
        }));
        assert_eq!(a.cells.len(), 2);
    }

    #[test]
    fn tool_finished_sets_result_on_matching_card() {
        let mut a = app();
        tool_started(&mut a, "c1", "bash: cargo test");
        a.update(agent(AgentEvent::ToolFinished {
            call_id: "c1".into(),
            output_preview: "ok\nmore".into(),
            is_error: false,
        }));
        let Cell::Tool(t) = &a.cells[0] else {
            panic!("expected tool cell")
        };
        assert_eq!(t.result, Some(("ok".into(), false)));
    }

    #[test]
    fn tool_finished_empty_preview_shows_placeholder() {
        let mut a = app();
        tool_started(&mut a, "c1", "bash: true");
        a.update(agent(AgentEvent::ToolFinished {
            call_id: "c1".into(),
            output_preview: String::new(),
            is_error: true,
        }));
        let Cell::Tool(t) = &a.cells[0] else {
            panic!("expected tool cell")
        };
        assert_eq!(t.result, Some(("(no output)".into(), true)));
    }

    #[test]
    fn task_progress_attaches_to_running_tool() {
        let mut a = app();
        tool_started(&mut a, "c1", "task[explore]: look around");
        a.update(agent(AgentEvent::ToolProgress {
            call_id: "task[explore]".into(),
            chunk: "reading files".into(),
        }));
        a.update(agent(AgentEvent::ToolProgress {
            call_id: "bash:ls".into(),
            chunk: "noise".into(),
        }));
        let Cell::Tool(t) = &a.cells[0] else {
            panic!("expected tool cell")
        };
        assert_eq!(t.progress, vec!["task[explore] reading files".to_string()]);
    }

    #[test]
    fn turn_finished_closes_interrupted_tool_cards() {
        let mut a = app();
        started(&mut a);
        tool_started(&mut a, "c1", "bash: sleep 100");
        a.update(agent(AgentEvent::TurnFinished {
            turn_id: Uuid::new_v4(),
        }));
        let Cell::Tool(t) = &a.cells[0] else {
            panic!("expected tool cell")
        };
        assert_eq!(t.result, Some(("(interrupted)".into(), true)));
    }

    #[test]
    fn usage_events_sum_into_totals() {
        let mut a = app();
        a.update(agent(AgentEvent::Usage(Usage {
            prompt_tokens: 100,
            completion_tokens: 7,
        })));
        a.update(agent(AgentEvent::Usage(Usage {
            prompt_tokens: 50,
            completion_tokens: 3,
        })));
        assert_eq!((a.prompt_tokens, a.completion_tokens), (150, 10));
    }

    #[test]
    fn compaction_and_error_cells() {
        let mut a = app();
        a.update(agent(AgentEvent::ContextCompacted {
            before_tokens: 900,
            after_tokens: 300,
        }));
        a.update(agent(AgentEvent::Error {
            message: "boom".into(),
            fatal: false,
        }));
        assert_eq!(
            a.cells[0],
            Cell::Notice("context compacted: ~900 → ~300 tokens".into())
        );
        assert_eq!(a.cells[1], Cell::Error("boom".into()));
    }

    #[test]
    fn permission_modal_answers_and_blocks_input() {
        let mut a = app();
        let id = Uuid::new_v4();
        a.update(agent(AgentEvent::PermissionRequested {
            request_id: id,
            summary: "run `rm -rf /tmp/x`".into(),
            tool_name: "bash".into(),
            detail: None,
        }));
        assert_eq!(a.permissions.len(), 1);
        // Typing does not reach the input while the modal is open.
        let effects = a.update(key(KeyCode::Char('x')));
        assert!(effects.is_empty());
        assert!(a.input.is_empty());
        let effects = a.update(key(KeyCode::Char('y')));
        assert_eq!(
            effects,
            vec![Effect::Reply {
                request_id: id,
                decision: PermissionDecision::Allow
            }]
        );
        assert!(a.permissions.is_empty());
    }

    #[test]
    fn permission_always_and_deny() {
        for (c, decision) in [
            ('a', PermissionDecision::AlwaysAllow),
            ('n', PermissionDecision::Deny),
        ] {
            let mut a = app();
            let id = Uuid::new_v4();
            a.update(agent(AgentEvent::PermissionRequested {
                request_id: id,
                summary: "s".into(),
                tool_name: "bash".into(),
                detail: None,
            }));
            let effects = a.update(key(KeyCode::Char(c)));
            assert_eq!(
                effects,
                vec![Effect::Reply {
                    request_id: id,
                    decision
                }]
            );
        }
    }

    #[test]
    fn queued_permission_prompts_answer_in_order() {
        let mut a = app();
        let (id1, id2) = (Uuid::new_v4(), Uuid::new_v4());
        for id in [id1, id2] {
            a.update(agent(AgentEvent::PermissionRequested {
                request_id: id,
                summary: "s".into(),
                tool_name: "bash".into(),
                detail: None,
            }));
        }
        let effects = a.update(key(KeyCode::Char('n')));
        assert_eq!(
            effects,
            vec![Effect::Reply {
                request_id: id1,
                decision: PermissionDecision::Deny
            }]
        );
        assert_eq!(a.permissions.front().map(|p| p.request_id), Some(id2));
    }

    /// Draw `a` on a test screen (recording where the transcript went), and
    /// the screen's rows as text.
    fn drawn(a: &App) -> Vec<String> {
        let (w, h) = a.viewport;
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
        term.draw(|f| crate::view::view(a, f)).unwrap();
        let buf = term.backend().buffer();
        (0..h)
            .map(|y| (0..w).map(|x| buf[(x, y)].symbol().to_string()).collect())
            .collect()
    }

    /// The screen cell where `needle` starts.
    fn find(screen: &[String], needle: &str) -> (u16, u16) {
        for (y, row) in screen.iter().enumerate() {
            if let Some(at) = row.find(needle) {
                let x = row[..at].chars().count();
                return (x as u16, y as u16);
            }
        }
        panic!("{needle:?} not on screen:\n{}", screen.join("\n"));
    }

    fn mouse(kind: MouseEventKind, (x, y): (u16, u16), modifiers: KeyModifiers) -> Msg {
        Msg::Mouse(MouseEvent {
            kind,
            column: x,
            row: y,
            modifiers,
        })
    }

    /// Drag over text to select it; right-click copies just that. With
    /// nothing selected, right-click copies the whole message.
    #[test]
    fn drag_selects_and_right_click_copies() {
        let mut a = app();
        a.interacted = true;
        a.cells.push(Cell::User("hello there".into()));
        a.cells.push(Cell::Assistant(
            "The quick brown fox\n\njumps over the dog".into(),
        ));
        let screen = drawn(&a);
        let (x, y) = find(&screen, "quick");
        let none = KeyModifiers::NONE;
        a.update(mouse(MouseEventKind::Down(MouseButton::Left), (x, y), none));
        let (x2, y2) = find(&screen, "the dog");
        a.update(mouse(
            MouseEventKind::Drag(MouseButton::Left),
            (x2 + 3, y2),
            none,
        ));
        a.update(mouse(
            MouseEventKind::Up(MouseButton::Left),
            (x2 + 3, y2),
            none,
        ));
        assert!(a.selection.is_some());
        let screen = drawn(&a);
        let effects = a.update(mouse(
            MouseEventKind::Down(MouseButton::Right),
            (x, y),
            none,
        ));
        assert_eq!(
            effects,
            vec![Effect::Copy {
                text: "quick brown fox\n\njumps over the".into(),
                what: "the selection",
            }]
        );
        // A plain click clears it; then right-click takes the message.
        a.update(mouse(MouseEventKind::Down(MouseButton::Left), (x, y), none));
        a.update(mouse(MouseEventKind::Up(MouseButton::Left), (x, y), none));
        assert_eq!(a.selection, None, "a click without a drag selects nothing");
        let effects = a.update(mouse(
            MouseEventKind::Down(MouseButton::Right),
            find(&screen, "jumps"),
            none,
        ));
        assert_eq!(
            effects,
            vec![Effect::Copy {
                text: "The quick brown fox\n\njumps over the dog".into(),
                what: "this message",
            }]
        );
    }

    /// Ctrl+click opens a web address, one that wrapped across lines, or a
    /// markdown link by its label.
    #[test]
    fn ctrl_click_opens_the_link_under_the_pointer() {
        let mut a = App::new("m".into(), Mode::Normal, (50, 24), vec![]);
        a.interacted = true;
        let long = "https://example.com/a/very/long/path/that/wraps/across/lines?q=1";
        a.cells.push(Cell::Assistant(format!(
            "See https://example.com/docs. Or {long}, or [the guide](https://example.org/guide)."
        )));
        let screen = drawn(&a);
        let ctrl = KeyModifiers::CONTROL;
        let (x, y) = find(&screen, "example.com/docs");
        let effects = a.update(mouse(
            MouseEventKind::Down(MouseButton::Left),
            (x + 3, y),
            ctrl,
        ));
        assert_eq!(
            effects,
            vec![Effect::OpenUrl("https://example.com/docs".into())]
        );
        let (x, y) = find(&screen, "lines?q=1");
        let effects = a.update(mouse(MouseEventKind::Down(MouseButton::Left), (x, y), ctrl));
        assert_eq!(
            effects,
            vec![Effect::OpenUrl(long.into())],
            "{}",
            screen.join("\n")
        );
        let effects = a.update(mouse(
            MouseEventKind::Down(MouseButton::Left),
            find(&screen, "guide"),
            ctrl,
        ));
        assert_eq!(
            effects,
            vec![Effect::OpenUrl("https://example.org/guide".into())]
        );
        let effects = a.update(mouse(
            MouseEventKind::Down(MouseButton::Right),
            find(&screen, "guide"),
            ctrl,
        ));
        assert_eq!(
            effects,
            vec![Effect::OpenUrl("https://example.org/guide".into())],
            "Ctrl+click that arrives as a right-click"
        );
        let effects = a.update(mouse(
            MouseEventKind::Down(MouseButton::Left),
            find(&screen, "See"),
            ctrl,
        ));
        assert_eq!(effects, vec![], "no link there");
    }

    #[test]
    fn web_addresses_lose_the_punctuation_around_them() {
        let t = |s: &str| link_at(&[s.to_string()], 0, 6, 80);
        assert_eq!(t("go to https://a.io/x."), Some("https://a.io/x".into()));
        assert_eq!(t("(see https://a.io/x)"), Some("https://a.io/x".into()));
        assert_eq!(
            t("wiki: https://w.org/A_(b))."),
            Some("https://w.org/A_(b)".into()),
            "balanced parentheses stay"
        );
        assert_eq!(t("no link here at all"), None);
        assert_eq!(t("go to file:///etc/passwd"), None);
    }

    fn asked(question: &str, options: &[&str], recommended: bool) -> AskedQuestion {
        AskedQuestion {
            question: question.into(),
            options: options.iter().map(|o| o.to_string()).collect(),
            recommended,
            note: recommended.then(|| "fred's pick: fewer moving parts".into()),
        }
    }

    /// The card takes the keys: Enter takes the highlighted option (the
    /// recommended one first), a number picks, typing writes your own,
    /// ← goes back, Esc skips; the last answer sends them all.
    #[test]
    fn a_question_card_collects_every_kind_of_answer() {
        let mut a = app();
        let id = Uuid::new_v4();
        a.update(agent(AgentEvent::QuestionsAsked {
            request_id: id,
            questions: vec![
                asked("DB?", &["SQLite", "Postgres"], true),
                asked("Scope?", &["CLI", "TUI", "both"], true),
                asked("Name?", &[], false),
                asked("Tests?", &["unit", "e2e"], true),
            ],
        }));
        assert_eq!(a.question_cards.len(), 1);
        assert_eq!(
            a.update(key(KeyCode::Enter)),
            vec![],
            "DB → the recommended"
        );
        // Scope: change your mind about DB first.
        a.update(key(KeyCode::Left));
        assert_eq!(a.question_cards[0].at, 0, "← goes back");
        a.update(key(KeyCode::Down));
        a.update(key(KeyCode::Enter));
        assert_eq!(a.question_cards[0].answers, [QuestionAnswer::Picked(1)]);
        // Scope: typing writes your own answer.
        type_str(&mut a, "CLIx");
        a.update(key(KeyCode::Backspace));
        type_str(&mut a, " only");
        a.update(key(KeyCode::Enter));
        // Name: open question; Enter with nothing typed does nothing.
        assert_eq!(a.question_cards[0].selected, 0);
        assert_eq!(a.question_cards[0].own_row(), 0);
        a.update(key(KeyCode::Enter));
        assert_eq!(a.question_cards[0].at, 2, "nothing typed, nothing sent");
        a.update(key(KeyCode::Esc));
        // Tests: a number picks.
        let effects = a.update(key(KeyCode::Char('2')));
        assert_eq!(
            effects,
            vec![Effect::Answer {
                request_id: id,
                answers: vec![
                    QuestionAnswer::Picked(1),
                    QuestionAnswer::Wrote("CLI only".into()),
                    QuestionAnswer::Skipped,
                    QuestionAnswer::Picked(1),
                ],
            }]
        );
        assert!(a.question_cards.is_empty());
        let shown: Vec<String> = a
            .cells
            .iter()
            .filter_map(|c| match c {
                Cell::Notice(t) => Some(t.clone()),
                _ => None,
            })
            .collect();
        assert!(shown.contains(&"? DB? → Postgres".to_string()), "{shown:?}");
        assert!(
            shown.contains(&"? Scope? → “CLI only”".to_string()),
            "{shown:?}"
        );
        assert!(
            shown.contains(&"? Name? → skipped".to_string()),
            "{shown:?}"
        );
    }

    #[test]
    fn a_question_card_takes_paste_and_goes_when_withdrawn() {
        let mut a = app();
        let id = Uuid::new_v4();
        a.update(agent(AgentEvent::QuestionsAsked {
            request_id: id,
            questions: vec![asked("DB?", &["SQLite", "Postgres"], true)],
        }));
        a.update(Msg::Paste("a shared\nfile".into()));
        assert_eq!(a.question_cards[0].draft, "a shared file");
        assert!(a.input.text().is_empty(), "not into the chat box");
        a.update(agent(AgentEvent::QuestionsWithdrawn { request_id: id }));
        assert!(a.question_cards.is_empty());
    }

    /// Turbo comes on only on purpose (`/turbo`, `/mode turbo`); Shift+Tab
    /// leaves it but never cycles into it.
    #[test]
    fn turbo_is_entered_by_command_and_left_by_shift_tab() {
        let mut a = app();
        for _ in 0..6 {
            a.update(key(KeyCode::BackTab));
            assert_ne!(a.mode, Mode::Turbo, "Shift+Tab never lands on turbo");
        }
        a.mode = Mode::Normal;
        type_str(&mut a, "/turbo");
        assert_eq!(
            a.update(key(KeyCode::Enter)),
            vec![Effect::SetMode(Mode::Turbo)]
        );
        assert_eq!(a.mode, Mode::Turbo);
        assert_eq!(
            a.update(key(KeyCode::BackTab)),
            vec![Effect::SetMode(Mode::Normal)]
        );

        type_str(&mut a, "/mode turbo");
        assert_eq!(
            a.update(key(KeyCode::Enter)),
            vec![Effect::SetMode(Mode::Turbo)]
        );
        type_str(&mut a, "/turbo"); // bare toggles off again
        assert_eq!(
            a.update(key(KeyCode::Enter)),
            vec![Effect::SetMode(Mode::Normal)]
        );
        type_str(&mut a, "/turbo on");
        assert_eq!(
            a.update(key(KeyCode::Enter)),
            vec![Effect::SetMode(Mode::Turbo)]
        );
        type_str(&mut a, "/turbo off");
        assert_eq!(
            a.update(key(KeyCode::Enter)),
            vec![Effect::SetMode(Mode::Normal)]
        );
        type_str(&mut a, "/mode auto");
        assert_eq!(
            a.update(key(KeyCode::Enter)),
            vec![Effect::SetMode(Mode::Auto)]
        );
        type_str(&mut a, "/mode fast");
        assert_eq!(a.update(key(KeyCode::Enter)), vec![]);
        assert_eq!(a.mode, Mode::Auto, "an unknown mode changes nothing");
    }

    #[test]
    fn shift_tab_cycles_mode() {
        let mut a = app();
        assert_eq!(
            a.update(key(KeyCode::BackTab)),
            vec![Effect::SetMode(Mode::Auto)]
        );
        assert_eq!(
            a.update(key(KeyCode::BackTab)),
            vec![Effect::SetMode(Mode::Plan)]
        );
        assert_eq!(
            a.update(key(KeyCode::BackTab)),
            vec![Effect::SetMode(Mode::Normal)]
        );
        assert_eq!(a.mode, Mode::Normal);
    }

    #[test]
    fn input_editing_cursor_movement() {
        let mut a = app();
        type_str(&mut a, "hxello");
        a.update(key(KeyCode::Home));
        a.update(key(KeyCode::Right));
        a.update(key(KeyCode::Right));
        a.update(key(KeyCode::Backspace));
        assert_eq!(a.input.text(), "hello");
        a.update(key(KeyCode::End));
        type_str(&mut a, "!");
        assert_eq!(a.input.text(), "hello!");
        a.update(key(KeyCode::Left));
        type_str(&mut a, "o");
        assert_eq!(a.input.text(), "helloo!");
    }

    #[test]
    fn enter_submits_and_clears_input() {
        let mut a = app();
        type_str(&mut a, "  do the thing  ");
        let effects = a.update(key(KeyCode::Enter));
        assert_eq!(effects, vec![Effect::Submit("do the thing".into())]);
        assert!(a.input.is_empty());
        assert_eq!(a.cells, vec![Cell::User("do the thing".into())]);
    }

    #[test]
    fn enter_on_blank_input_does_nothing() {
        let mut a = app();
        type_str(&mut a, "   ");
        assert!(a.update(key(KeyCode::Enter)).is_empty());
        assert!(a.cells.is_empty());
    }

    #[test]
    fn ctrl_c_twice_within_window_quits() {
        let mut a = app();
        assert!(a.update(ctrl('c')).is_empty());
        assert_eq!(a.update(ctrl('c')), vec![Effect::Quit]);
    }

    #[test]
    fn stale_ctrl_c_does_not_quit() {
        let mut a = app();
        a.last_ctrl_c = Instant::now().checked_sub(Duration::from_secs(2));
        assert!(a.last_ctrl_c.is_some(), "clock too young to backdate");
        assert!(a.update(ctrl('c')).is_empty());
    }

    #[test]
    fn ctrl_d_quits_only_on_empty_input() {
        let mut a = app();
        type_str(&mut a, "x");
        assert!(a.update(ctrl('d')).is_empty());
        a.update(key(KeyCode::Backspace));
        assert_eq!(a.update(ctrl('d')), vec![Effect::Quit]);
    }

    #[test]
    fn esc_cancels_only_while_running() {
        let mut a = app();
        assert!(a.update(key(KeyCode::Esc)).is_empty());
        started(&mut a);
        assert_eq!(a.update(key(KeyCode::Esc)), vec![Effect::CancelTurn]);
    }

    #[test]
    fn typing_while_scrolled_snaps_to_bottom() {
        let mut a = app();
        for i in 0..100 {
            a.update(agent(AgentEvent::Error {
                message: format!("line {i}"),
                fatal: false,
            }));
        }
        a.update(key(KeyCode::PageUp));
        assert!(a.scroll > 0);
        a.update(key(KeyCode::Char('x')));
        assert_eq!(a.scroll, 0);
    }

    #[test]
    fn scroll_clamps_to_content() {
        let mut a = app();
        a.scroll_by(50);
        assert_eq!(a.scroll, 0, "empty transcript cannot scroll");
        for i in 0..100 {
            a.update(agent(AgentEvent::Error {
                message: format!("line {i}"),
                fatal: false,
            }));
        }
        a.scroll_by(100_000);
        let max = a.max_scroll();
        assert_eq!(a.scroll, max);
        a.scroll_by(-3);
        assert_eq!(a.scroll, max - 3);
    }

    /// A LoopSpec that is already due; tests can't sleep, and backdating
    /// Instant::now() can panic on some platforms, so the fire condition's
    /// `>=` lets `next_due = now` count as due.
    fn due_loop(prompt: &str, every_secs: u64) -> LoopSpec {
        LoopSpec {
            prompt: prompt.into(),
            every: Duration::from_secs(every_secs),
            next_due: Instant::now(),
        }
    }

    #[test]
    fn slash_update_emits_update_effect() {
        let mut a = app();
        type_str(&mut a, "/update");
        assert_eq!(a.update(key(KeyCode::Enter)), vec![Effect::Update]);
    }

    #[test]
    fn slash_trust_emits_trust_effect() {
        let mut a = app();
        type_str(&mut a, "/trust");
        assert_eq!(a.update(key(KeyCode::Enter)), vec![Effect::Trust]);
    }

    #[test]
    fn slash_init_checks_trust_before_it_runs() {
        let mut a = app();
        type_str(&mut a, "/init");
        assert_eq!(
            a.update(key(KeyCode::Enter)),
            vec![
                Effect::InitTrustNote,
                Effect::Submit(rocinante_core::prompt::init_prompt().to_string())
            ]
        );
    }

    #[test]
    fn paste_inserts_into_input_preserving_newlines() {
        let mut a = app();
        type_str(&mut a, "cmd: ");
        a.update(Msg::Paste("line1\nline2".into()));
        assert_eq!(a.input.text(), "cmd: line1\nline2");
        // Terminals send line breaks as CR or CRLF.
        a.update(Msg::Paste("\rline3\r\nline4".into()));
        assert_eq!(a.input.text(), "cmd: line1\nline2\nline3\nline4");
        // A multi-line paste does NOT submit on its own.
        assert!(!a.interacted || a.cells.is_empty());
    }

    #[test]
    fn paste_ignored_while_overlay_open() {
        let mut a = app();
        a.open_context_dashboard();
        a.update(Msg::Paste("stuff".into()));
        assert_eq!(
            a.input.text(),
            "",
            "paste must not leak into a captured input"
        );
    }

    #[test]
    fn slash_uninstall_variants() {
        let cases = [
            ("/uninstall", (false, false)),
            ("/uninstall --purge", (false, true)),
            ("/uninstall confirm", (true, false)),
            ("/uninstall confirm --purge", (true, true)),
            ("/uninstall --purge confirm", (true, true)),
        ];
        for (text, (confirmed, purge)) in cases {
            let mut a = app();
            type_str(&mut a, text);
            assert_eq!(
                a.update(key(KeyCode::Enter)),
                vec![Effect::Uninstall { confirmed, purge }],
                "for `{text}`"
            );
        }
    }

    #[test]
    fn slash_verify_and_remember() {
        let mut a = app();
        type_str(&mut a, "/verify");
        assert_eq!(a.update(key(KeyCode::Enter)), vec![Effect::Verify]);

        type_str(&mut a, "/remember always run cargo fmt");
        let effects = a.update(key(KeyCode::Enter));
        assert_eq!(effects.len(), 1);
        let Effect::Submit(p) = &effects[0] else {
            panic!("expected Submit, got {effects:?}");
        };
        assert!(p.contains("always run cargo fmt"));
        assert!(p.contains("LESSONS.md"));

        // Bare /remember shows usage, no Submit.
        type_str(&mut a, "/remember");
        assert!(a.update(key(KeyCode::Enter)).is_empty());
    }

    #[test]
    fn slash_clear_variants() {
        let mut a = app();
        type_str(&mut a, "/clear");
        assert_eq!(a.update(key(KeyCode::Enter)), vec![Effect::Clear(false)]);
        type_str(&mut a, "/clear --all");
        assert_eq!(a.update(key(KeyCode::Enter)), vec![Effect::Clear(true)]);
    }

    #[test]
    fn slash_context_opens_and_esc_closes_dashboard() {
        let mut a = app();
        type_str(&mut a, "/context");
        assert_eq!(
            a.update(key(KeyCode::Enter)),
            vec![Effect::OpenContextDashboard]
        );
        a.open_context_dashboard();
        assert!(a.context_open);
        // Scroll then dismiss.
        a.update(key(KeyCode::Down));
        assert_eq!(a.context_scroll, 1);
        a.update(key(KeyCode::Esc));
        assert!(!a.context_open);
    }

    #[test]
    fn slash_config_submits_canned_prompt() {
        let mut a = app();
        type_str(&mut a, "/config add alias kimiko with num_ctx 256000");
        let effects = a.update(key(KeyCode::Enter));
        assert_eq!(effects.len(), 1);
        let Effect::Submit(prompt) = &effects[0] else {
            panic!("expected Submit, got {effects:?}");
        };
        assert!(prompt.contains("config.toml"));
        assert!(prompt.contains("add alias kimiko with num_ctx 256000"));
        assert!(prompt.contains("rocinante-config"));
    }

    #[test]
    fn slash_config_bare_submits_summary_prompt() {
        let mut a = app();
        type_str(&mut a, "/config");
        let effects = a.update(key(KeyCode::Enter));
        assert_eq!(effects.len(), 1);
        let Effect::Submit(prompt) = &effects[0] else {
            panic!("expected Submit, got {effects:?}");
        };
        assert!(prompt.contains("summarize"));
        assert!(prompt.contains("Do not edit"));
    }

    #[test]
    fn loop_command_arms_and_notices() {
        let mut a = app();
        type_str(&mut a, "/loop 5m check git status");
        let effects = a.update(key(KeyCode::Enter));
        assert!(effects.is_empty(), "arming submits nothing");
        let armed = a.loop_spec.as_ref().expect("loop armed");
        assert_eq!(armed.prompt, "check git status");
        assert_eq!(armed.every, Duration::from_secs(300));
        assert!(armed.next_due > Instant::now() + Duration::from_secs(290));
        assert!(
            matches!(a.cells.last(), Some(Cell::Notice(n)) if n == "loop armed: every 5m — check git status")
        );
    }

    #[test]
    fn loop_bare_shows_status_or_none() {
        let mut a = app();
        type_str(&mut a, "/loop");
        a.update(key(KeyCode::Enter));
        assert!(matches!(a.cells.last(), Some(Cell::Notice(n)) if n == "no loop armed"));
        type_str(&mut a, "/loop 1h poll ci");
        a.update(key(KeyCode::Enter));
        type_str(&mut a, "/loop");
        a.update(key(KeyCode::Enter));
        assert!(
            matches!(a.cells.last(), Some(Cell::Notice(n)) if n.contains("every 1h — poll ci") && n.contains("next in"))
        );
    }

    #[test]
    fn loop_stop_disarms() {
        let mut a = app();
        type_str(&mut a, "/loop 30s ping");
        a.update(key(KeyCode::Enter));
        assert!(a.loop_spec.is_some());
        type_str(&mut a, "/loop stop");
        let effects = a.update(key(KeyCode::Enter));
        assert!(effects.is_empty());
        assert!(a.loop_spec.is_none());
        assert!(matches!(a.cells.last(), Some(Cell::Notice(n)) if n == "loop stopped"));
        type_str(&mut a, "/loop stop");
        a.update(key(KeyCode::Enter));
        assert!(matches!(a.cells.last(), Some(Cell::Notice(n)) if n == "no loop armed"));
    }

    #[test]
    fn loop_bad_interval_shows_error() {
        let mut a = app();
        type_str(&mut a, "/loop 5x do things");
        let effects = a.update(key(KeyCode::Enter));
        assert!(effects.is_empty());
        assert!(a.loop_spec.is_none());
        assert!(matches!(a.cells.last(), Some(Cell::Error(_))));
    }

    #[test]
    fn loop_missing_prompt_shows_usage() {
        let mut a = app();
        type_str(&mut a, "/loop 5m");
        assert!(a.update(key(KeyCode::Enter)).is_empty());
        assert!(a.loop_spec.is_none());
        assert!(matches!(a.cells.last(), Some(Cell::Notice(n)) if n.starts_with("usage:")));
    }

    #[test]
    fn loop_prefix_word_is_not_intercepted() {
        let mut a = app();
        type_str(&mut a, "/loopy stuff");
        let effects = a.update(key(KeyCode::Enter));
        assert_eq!(effects, vec![Effect::Submit("/loopy stuff".into())]);
        assert!(a.loop_spec.is_none());
    }

    #[test]
    fn tick_fires_due_loop_when_idle() {
        let mut a = app();
        a.loop_spec = Some(due_loop("check things", 300));
        let effects = a.update(Msg::Tick);
        assert_eq!(effects, vec![Effect::Submit("check things".into())]);
        assert!(matches!(a.cells.last(), Some(Cell::User(t)) if t == "check things"));
    }

    #[test]
    fn tick_advances_next_due_after_fire() {
        let mut a = app();
        a.loop_spec = Some(due_loop("p", 300));
        a.update(Msg::Tick);
        let next = a.loop_spec.as_ref().unwrap().next_due;
        assert!(next > Instant::now() + Duration::from_secs(290));
        // No longer due: the next tick must not fire again.
        assert!(a.update(Msg::Tick).is_empty());
    }

    #[test]
    fn tick_does_not_fire_while_running() {
        let mut a = app();
        started(&mut a);
        a.loop_spec = Some(due_loop("p", 300));
        let before = a.loop_spec.as_ref().unwrap().next_due;
        assert!(a.update(Msg::Tick).is_empty());
        assert_eq!(a.loop_spec.as_ref().unwrap().next_due, before);
        // Turn ends; the still-due loop fires on the next tick.
        a.update(agent(AgentEvent::TurnFinished {
            turn_id: Uuid::new_v4(),
        }));
        assert_eq!(a.update(Msg::Tick), vec![Effect::Submit("p".into())]);
    }

    #[test]
    fn tick_does_not_fire_before_due() {
        let mut a = app();
        a.loop_spec = Some(LoopSpec {
            prompt: "p".into(),
            every: Duration::from_secs(300),
            next_due: Instant::now() + Duration::from_secs(300),
        });
        assert!(a.update(Msg::Tick).is_empty());
        assert!(a.cells.is_empty());
    }

    #[test]
    fn landing_transitions_to_chat_on_enter() {
        let mut a = app();
        assert!(!a.interacted, "fresh session starts on the landing");
        type_str(&mut a, "hello");
        assert!(!a.interacted, "typing alone stays on the landing");
        let effects = a.update(key(KeyCode::Enter));
        assert_eq!(effects, vec![Effect::Submit("hello".into())]);
        assert!(a.interacted, "submit enters the chat view");
    }

    #[test]
    fn slash_command_leaves_landing() {
        let mut a = app();
        type_str(&mut a, "/model");
        a.update(key(KeyCode::Enter));
        assert!(a.interacted);
    }

    #[test]
    fn blank_enter_stays_on_landing() {
        let mut a = app();
        assert!(a.update(key(KeyCode::Enter)).is_empty());
        assert!(!a.interacted);
    }

    #[test]
    fn agent_event_leaves_landing() {
        let mut a = app();
        a.update(agent(AgentEvent::Usage(Usage {
            prompt_tokens: 1,
            completion_tokens: 1,
        })));
        assert!(a.interacted);
    }

    #[test]
    fn resumed_session_skips_landing() {
        let a = app().with_resumed();
        assert!(a.interacted);
        let b = app().with_session(SessionInfo {
            resumed: true,
            ..SessionInfo::default()
        });
        // with_session only stores metadata; the caller applies resumed.
        assert!(b.session.resumed);
    }

    #[test]
    fn active_agents_fill_from_task_progress_and_clear_on_turn_start() {
        let mut a = app();
        started(&mut a);
        tool_started(&mut a, "c1", "task[scout]: look around");
        a.update(agent(AgentEvent::ToolProgress {
            call_id: "task[scout]".into(),
            chunk: "reading".into(),
        }));
        a.update(agent(AgentEvent::ToolProgress {
            call_id: "bash:ls".into(),
            chunk: "noise".into(),
        }));
        assert_eq!(a.active_agents.len(), 1);
        assert!(a.active_agents.contains("scout"));
        started(&mut a);
        assert!(a.active_agents.is_empty(), "new turn clears active agents");
    }

    fn task_started(a: &mut App, call_id: &str, agent_name: &str) {
        a.update(agent(AgentEvent::ToolCallStarted {
            call_id: call_id.into(),
            name: "task".into(),
            summary: format!("task[{agent_name}]: work"),
        }));
    }

    fn task_finished(a: &mut App, call_id: &str) {
        a.update(agent(AgentEvent::ToolFinished {
            call_id: call_id.into(),
            output_preview: "done".into(),
            is_error: false,
        }));
    }

    #[test]
    fn running_agents_count_parallel_instances() {
        let mut a = app();
        started(&mut a);
        task_started(&mut a, "c1", "miller");
        task_started(&mut a, "c2", "miller");
        task_started(&mut a, "c3", "miller");
        task_started(&mut a, "c4", "naomi");
        assert_eq!(a.running_count("miller"), 3);
        assert_eq!(a.running_count("naomi"), 1);

        task_finished(&mut a, "c2");
        assert_eq!(a.running_count("miller"), 2);

        task_finished(&mut a, "c1");
        task_finished(&mut a, "c3");
        assert_eq!(a.running_count("miller"), 0);
    }

    #[test]
    fn turn_start_clears_running_agents() {
        let mut a = app();
        started(&mut a);
        task_started(&mut a, "c1", "miller");
        assert_eq!(a.running_count("miller"), 1);
        started(&mut a);
        assert_eq!(a.running_count("miller"), 0);
    }

    #[test]
    fn finished_without_start_is_a_noop() {
        let mut a = app();
        started(&mut a);
        task_finished(&mut a, "never-started");
        assert_eq!(a.running_count("miller"), 0);
    }

    #[test]
    fn last_prompt_tokens_tracks_latest_usage() {
        let mut a = app();
        for (p, c) in [(100, 7), (150, 3)] {
            a.update(agent(AgentEvent::Usage(Usage {
                prompt_tokens: p,
                completion_tokens: c,
            })));
        }
        assert_eq!(a.last_prompt_tokens, 150, "latest, not cumulative");
        assert_eq!((a.prompt_tokens, a.completion_tokens), (250, 10));
    }

    #[test]
    fn sidebar_geometry_thresholds() {
        let mut a = app();
        a.viewport = (95, 30);
        assert!(!a.pane_visible());
        assert_eq!(a.transcript_width(), 95 - 2 * MARGIN_X as usize);
        a.viewport = (96, 30);
        assert!(a.pane_visible());
        assert_eq!(
            a.transcript_width(),
            96 - 2 * MARGIN_X as usize - SIDEBAR_WIDTH as usize - SIDEBAR_GAP as usize
        );
    }

    #[test]
    fn wrap_text_breaks_at_spaces_and_hard_breaks() {
        assert_eq!(wrap_text("hello world", 20), vec!["hello world"]);
        assert_eq!(wrap_text("hello world", 8), vec!["hello", "world"]);
        assert_eq!(wrap_text("abcdefghij", 4), vec!["abcd", "efgh", "ij"]);
        assert_eq!(wrap_text("a\n\nb", 10), vec!["a", "", "b"]);
    }

    /// Concatenate a line's span contents into its display text.
    fn line_text(line: &Line) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    /// Foreground color of a line's first non-empty (visible) span.
    fn line_fg(line: &Line) -> Option<Color> {
        line.spans
            .iter()
            .find(|s| !s.content.is_empty())
            .and_then(|s| s.style.fg)
    }

    #[test]
    fn transcript_collapses_finished_tool_to_two_lines() {
        let mut a = app();
        tool_started(&mut a, "c1", "task[explore]: scan");
        a.update(agent(AgentEvent::ToolProgress {
            call_id: "task[explore]".into(),
            chunk: "working".into(),
        }));
        let lines = transcript_lines(&a.cells, 80);
        assert_eq!(lines.len(), 2, "tool head + one progress line");
        assert_eq!(line_fg(&lines[0]), Some(Color::Cyan), "tool head cyan");
        assert_eq!(line_fg(&lines[1]), Some(Color::DarkGray), "progress dim");
        a.update(agent(AgentEvent::ToolFinished {
            call_id: "c1".into(),
            output_preview: "done".into(),
            is_error: false,
        }));
        let lines = transcript_lines(&a.cells, 80);
        assert_eq!(lines.len(), 2, "tool head + result line");
        assert_eq!(line_fg(&lines[0]), Some(Color::Cyan), "tool head cyan");
        assert_eq!(line_fg(&lines[1]), Some(Color::Green), "ok result green");
        assert_eq!(line_text(&lines[1]), "  ✓ done");
    }

    #[test]
    fn user_cell_renders_cyan_bar_then_bold_text() {
        let mut a = app();
        a.cells.push(Cell::User("hello".into()));
        let lines = transcript_lines(&a.cells, 80);
        assert_eq!(lines.len(), 1);
        let spans = &lines[0].spans;
        assert_eq!(spans[0].content.as_ref(), "▌ ");
        assert_eq!(spans[0].style.fg, Some(CYAN));
        assert_eq!(spans[1].content.as_ref(), "hello");
        assert!(spans[1].style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn a_multi_line_shell_command_shows_its_script_as_code() {
        let cell = Cell::Tool(ToolCell {
            call_id: "1".into(),
            summary: "bash: Rscript -e \"\nlibrary(dplyr)\nmodel <- glm(y ~ x)\n\"".into(),
            progress: vec![],
            result: Some(("done".into(), false)),
        });
        let lines = transcript_lines(&[cell], 60);
        let text: Vec<String> = lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert_eq!(text[0], "⏺ bash: Rscript -e \"");
        assert!(
            text[1].starts_with("   1 │ library(dplyr)"),
            "{:?}",
            text[1]
        );
        assert!(text[2].starts_with("   2 │ model <- glm(y ~ x)"));
        assert!(text[3].starts_with("   3 │ \""));
        assert!(text[4].contains("✓ done"));
        // Painted as code, in more than one colour.
        assert!(
            lines[1]
                .spans
                .iter()
                .skip(1)
                .all(|s| s.style.bg == Some(crate::highlight::BACKGROUND))
        );
        let colours: std::collections::HashSet<_> = lines[2]
            .spans
            .iter()
            .skip(2)
            .filter_map(|s| s.style.fg)
            .collect();
        assert!(colours.len() > 1, "{colours:?}");
        // A one-line command stays one cyan line.
        let cell = Cell::Tool(ToolCell {
            call_id: "2".into(),
            summary: "bash: cargo test".into(),
            progress: vec![],
            result: None,
        });
        let lines = transcript_lines(&[cell], 60);
        assert_eq!(lines.len(), 1);
        assert_eq!(line_fg(&lines[0]), Some(Color::Cyan));
    }

    #[test]
    fn assistant_cell_is_markdown_rendered() {
        let mut a = app();
        a.cells.push(Cell::Assistant("**bold** text".into()));
        let lines = transcript_lines(&a.cells, 80);
        let bold = lines[0]
            .spans
            .iter()
            .find(|s| s.content.as_ref() == "bold")
            .expect("bold span");
        assert!(bold.style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(bold.style.fg, Some(Color::Rgb(0xFF, 0x59, 0x64)));
    }

    fn finished(app: &mut App) {
        app.update(agent(AgentEvent::TurnFinished {
            turn_id: Uuid::new_v4(),
        }));
    }

    #[test]
    fn prompt_typed_while_running_queues_then_confirms() {
        let mut a = app();
        started(&mut a); // running = true
        type_str(&mut a, "second question");
        let effects = a.update(key(KeyCode::Enter));
        assert!(effects.is_empty(), "a mid-turn prompt must not submit now");
        assert_eq!(a.queued_prompts.len(), 1);
        assert!(a.pending_queue_confirm.is_none());

        finished(&mut a);
        assert_eq!(
            a.pending_queue_confirm.as_deref(),
            Some("second question"),
            "turn end offers the queued prompt"
        );

        let effects = a.update(key(KeyCode::Char('y')));
        assert_eq!(effects, vec![Effect::Submit("second question".into())]);
        assert!(a.queued_prompts.is_empty());
        assert!(a.pending_queue_confirm.is_none());
    }

    #[test]
    fn declining_a_queued_prompt_advances_to_the_next() {
        let mut a = app();
        started(&mut a);
        type_str(&mut a, "q1");
        a.update(key(KeyCode::Enter));
        type_str(&mut a, "q2");
        a.update(key(KeyCode::Enter));
        assert_eq!(a.queued_prompts.len(), 2);

        finished(&mut a);
        assert_eq!(a.pending_queue_confirm.as_deref(), Some("q1"));
        // Decline the first → the second is offered.
        let effects = a.update(key(KeyCode::Char('n')));
        assert!(effects.is_empty());
        assert_eq!(a.pending_queue_confirm.as_deref(), Some("q2"));
        // Decline the second → queue drained, nothing pending.
        a.update(key(KeyCode::Char('n')));
        assert!(a.pending_queue_confirm.is_none());
        assert!(a.queued_prompts.is_empty());
    }

    #[test]
    fn esc_pauses_queue_but_keeps_it() {
        let mut a = app();
        started(&mut a);
        type_str(&mut a, "later");
        a.update(key(KeyCode::Enter));
        finished(&mut a);
        assert!(a.pending_queue_confirm.is_some());
        a.update(key(KeyCode::Esc));
        assert!(a.pending_queue_confirm.is_none(), "Esc stops asking");
        assert_eq!(a.queued_prompts.len(), 1, "but the queue is kept");
    }

    #[test]
    fn at_completer_filters_navigates_and_inserts() {
        let mut a = app();
        // Sorted, as list_project_paths produces.
        a.project_files = vec![
            "README.md".into(),
            "src/lib.rs".into(),
            "src/main.rs".into(),
        ];
        type_str(&mut a, "look at @s");
        let fc = a.file_completer.as_ref().expect("completer open on @s");
        assert_eq!(fc.matches, vec!["src/lib.rs", "src/main.rs"]);
        assert_eq!(fc.selected, 0);

        // Down moves the highlight, Enter inserts the token in place.
        a.update(key(KeyCode::Down));
        a.update(key(KeyCode::Enter));
        assert!(a.file_completer.is_none(), "insert closes the completer");
        assert_eq!(a.input.text(), "look at @src/main.rs ");
    }

    #[test]
    fn at_completer_closes_on_esc_and_whitespace() {
        let mut a = app();
        a.project_files = vec!["src/main.rs".into()];
        type_str(&mut a, "@ma");
        assert!(a.file_completer.is_some());
        a.update(key(KeyCode::Esc));
        assert!(a.file_completer.is_none(), "Esc closes it");
        // Re-open, then a space ends the token and closes it.
        type_str(&mut a, "@ma");
        assert!(a.file_completer.is_some());
        a.update(key(KeyCode::Char(' ')));
        assert!(a.file_completer.is_none(), "whitespace ends the token");
    }

    // ------------------------------------------------ right pane + crew

    fn crew_app() -> App {
        let mut a =
            App::new("m".into(), Mode::Normal, (120, 40), vec![]).with_session(SessionInfo {
                crew: vec!["naomi".into(), "miller".into()],
                ..Default::default()
            });
        a.project_files = vec!["README.md".into(), "src".into()];
        a
    }

    fn submit(a: &mut App, text: &str) -> Vec<Effect> {
        type_str(a, text);
        a.update(key(KeyCode::Enter))
    }

    #[test]
    fn pane_widths_per_kind_and_frame() {
        assert_eq!(right_pane_width(RightPane::Status, 120), SIDEBAR_WIDTH);
        assert_eq!(
            right_pane_width(RightPane::Context, 120),
            CONTEXT_PANE_WIDTH
        );
        assert_eq!(right_pane_width(RightPane::Collaborate, 100), 44, "minimum");
        assert_eq!(right_pane_width(RightPane::Collaborate, 200), 80, "40%");
        let mut a = crew_app();
        a.right_pane = RightPane::Collaborate;
        assert_eq!(a.pane_width(), 48);
        assert_eq!(
            a.transcript_width(),
            120 - 2 * MARGIN_X as usize - 48 - SIDEBAR_GAP as usize
        );
        a.viewport = (80, 40);
        assert!(!a.pane_visible());
        assert_eq!(a.pane_width(), 0);
        assert_eq!(a.transcript_width(), 80 - 2 * MARGIN_X as usize);
    }

    #[test]
    fn pane_commands_switch_and_esc_returns_to_status() {
        let mut a = crew_app();
        assert_eq!(submit(&mut a, "/collaborate"), vec![]);
        assert_eq!(a.right_pane, RightPane::Collaborate);
        submit(&mut a, "/collaborate");
        assert_eq!(a.right_pane, RightPane::Status, "bare /collaborate toggles");
        submit(&mut a, "/collaborate");
        submit(&mut a, "/pane context");
        assert_eq!(a.right_pane, RightPane::Context);
        submit(&mut a, "/collaborate off");
        assert_eq!(a.right_pane, RightPane::Status);
        submit(&mut a, "/collaboration");
        assert_eq!(a.right_pane, RightPane::Collaborate, "the other name");
        submit(&mut a, "/collaboration off");
        assert_eq!(a.right_pane, RightPane::Status);
        submit(&mut a, "/pane collaborate");
        // Esc cancels a running turn first and leaves the pane alone.
        started(&mut a);
        assert_eq!(a.update(key(KeyCode::Esc)), vec![Effect::CancelTurn]);
        assert_eq!(a.right_pane, RightPane::Collaborate);
        a.update(agent(AgentEvent::TurnFinished {
            turn_id: Uuid::new_v4(),
        }));
        assert_eq!(a.update(key(KeyCode::Esc)), vec![]);
        assert_eq!(a.right_pane, RightPane::Status);
    }

    #[test]
    fn shift_page_keys_scroll_the_pane_not_the_transcript() {
        let mut a = crew_app();
        a.right_pane = RightPane::Collaborate;
        a.update(Msg::Key(KeyEvent::new(
            KeyCode::PageUp,
            KeyModifiers::SHIFT,
        )));
        assert_eq!(a.pane_scroll, 10, "back through the feed");
        assert_eq!(a.scroll, 0);
        a.update(Msg::Key(KeyEvent::new(
            KeyCode::PageDown,
            KeyModifiers::SHIFT,
        )));
        assert_eq!(a.pane_scroll, 0);
        // The context breakdown reads top-down.
        a.right_pane = RightPane::Context;
        a.update(Msg::Key(KeyEvent::new(
            KeyCode::PageDown,
            KeyModifiers::SHIFT,
        )));
        assert_eq!(a.pane_scroll, 10);
    }

    #[test]
    fn at_name_routes_to_the_crew() {
        let mut a = crew_app();
        assert_eq!(
            submit(&mut a, "@naomi what are you working on?"),
            vec![Effect::CrewSend {
                to: "naomi".into(),
                text: "what are you working on?".into()
            }]
        );
        assert!(
            !a.cells.iter().any(|c| matches!(c, Cell::User(_))),
            "crew messages never reach the main transcript as a prompt"
        );
        assert_eq!(
            submit(&mut a, "@naomi !stop"),
            vec![Effect::CrewStop("naomi".into())]
        );
        assert_eq!(
            submit(&mut a, "@miller report"),
            vec![Effect::CrewReport("miller".into())]
        );
    }

    #[test]
    fn at_status_is_answered_locally() {
        let mut a = crew_app();
        assert_eq!(submit(&mut a, "@naomi status"), vec![]);
        assert!(
            matches!(a.cells.last(), Some(Cell::Notice(n)) if n.contains("naomi: not started"))
        );
        a.update(agent(AgentEvent::Crew(CrewEvent::MemberSpawned {
            name: "naomi".into(),
            model: "glm".into(),
        })));
        a.update(agent(AgentEvent::Crew(CrewEvent::Status {
            name: "naomi".into(),
            status: MemberStatus::WaitingSlot,
            queued: 2,
        })));
        assert_eq!(submit(&mut a, "@naomi ?"), vec![]);
        assert!(matches!(a.cells.last(), Some(Cell::Notice(n))
            if n.contains("waiting for slot") && n.contains("2 queued")));
    }

    #[test]
    fn unknown_names_get_a_notice_but_files_pass_through() {
        let mut a = crew_app();
        assert_eq!(submit(&mut a, "@julie hi"), vec![]);
        assert!(matches!(a.cells.last(), Some(Cell::Notice(n)) if n.contains("naomi, miller")));
        assert_eq!(
            submit(&mut a, "@README.md explain this"),
            vec![Effect::Submit("@README.md explain this".into())]
        );
        assert_eq!(
            submit(&mut a, "@src look here"),
            vec![Effect::Submit("@src look here".into())],
            "a project dir is a file reference"
        );
    }

    #[test]
    fn crew_replies_feed_the_pane_and_leave_one_dim_line() {
        let mut a = crew_app();
        a.update(agent(AgentEvent::Crew(CrewEvent::Message {
            from: Addr::User,
            to: Addr::Member("naomi".into()),
            text: "find the parser".into(),
            thread: Uuid::new_v4(),
        })));
        a.update(agent(AgentEvent::Crew(CrewEvent::Message {
            from: Addr::Member("naomi".into()),
            to: Addr::User,
            text: "src/parser.rs:12\nmore detail".into(),
            thread: Uuid::new_v4(),
        })));
        a.update(agent(AgentEvent::Crew(CrewEvent::Message {
            from: Addr::Main,
            to: Addr::Member("naomi".into()),
            text: "delegated".into(),
            thread: Uuid::new_v4(),
        })));
        assert_eq!(a.feed.len(), 3);
        let lines: Vec<&CrewLine> = a
            .cells
            .iter()
            .filter_map(|c| match c {
                Cell::Crew(l) => Some(l),
                _ => None,
            })
            .collect();
        assert_eq!(lines.len(), 2, "one line each way, none for main↔member");
        assert_eq!(lines[1].from, Addr::Member("naomi".into()));
        assert_eq!(lines[1].text, "src/parser.rs:12…");
        assert!(
            lines[1]
                .note
                .as_deref()
                .is_some_and(|n| n.contains("/collaborate")),
            "points at the pane when closed"
        );
        let rendered: Vec<String> = transcript_lines(&a.cells, 80)
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert!(
            rendered
                .iter()
                .any(|l| l.starts_with("naomi → you: src/parser.rs:12…")),
            "{rendered:?}"
        );
    }

    #[test]
    fn crew_members_get_distinct_colours_in_order_of_contact() {
        let mut a = crew_app();
        submit(&mut a, "@miller what changed?");
        submit(&mut a, "@naomi find the parser");
        submit(&mut a, "@miller and the tests?");
        assert_eq!(
            a.crew_colors["miller"], CREW_PALETTE[0],
            "first contact: blue"
        );
        assert_eq!(a.crew_colors["naomi"], CREW_PALETTE[1], "second: magenta");
        a.update(agent(AgentEvent::Crew(CrewEvent::Message {
            from: Addr::Member("naomi".into()),
            to: Addr::User,
            text: "src/parser.rs".into(),
            thread: Uuid::new_v4(),
        })));
        let line = a
            .cells
            .iter()
            .find_map(|c| match c {
                Cell::Crew(l) => Some(l.clone()),
                _ => None,
            })
            .unwrap();
        assert_eq!(line.from_color, Some(CREW_PALETTE[1]));
        let styled = crew_line(&line, 80);
        assert_eq!(styled[0].spans[0].style.fg, Some(CREW_PALETTE[1]));
    }

    // ------------------------------------------------ mouse

    fn wheel(up: bool, column: u16, row: u16) -> Msg {
        Msg::Mouse(MouseEvent {
            kind: if up {
                MouseEventKind::ScrollUp
            } else {
                MouseEventKind::ScrollDown
            },
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })
    }

    #[test]
    fn wheel_scrolls_what_is_under_the_pointer() {
        let mut a = crew_app();
        a.viewport = (120, 40);
        a.interacted = true;
        for i in 0..80 {
            a.cells.push(Cell::Assistant(format!("line {i}")));
        }
        a.history.push("earlier prompt".into());
        // Over the transcript: scroll back.
        a.update(wheel(true, 10, 5));
        assert_eq!(a.scroll, WHEEL_LINES);
        a.update(wheel(false, 10, 5));
        assert_eq!(a.scroll, 0);
        // Over the input box: recall history, transcript untouched.
        a.update(wheel(true, 10, 36));
        assert_eq!(a.input.text(), "earlier prompt");
        assert_eq!(a.scroll, 0);
        // Over the crew pane: the feed scrolls, not the transcript.
        a.right_pane = RightPane::Collaborate;
        a.update(wheel(true, 115, 10));
        assert_eq!(a.pane_scroll, WHEEL_LINES);
        assert_eq!(a.scroll, 0);
    }

    #[test]
    fn mouse_command_toggles_capture() {
        let mut a = app();
        a.mouse = true;
        assert_eq!(submit(&mut a, "/mouse"), vec![Effect::SetMouse(false)]);
        assert!(!a.mouse);
        assert_eq!(submit(&mut a, "/mouse on"), vec![Effect::SetMouse(true)]);
    }

    // ------------------------------------------------ /thinking

    #[test]
    fn thinking_toggles_review_and_restores_the_previous_level() {
        let mut a = app();
        a.scrutiny.answers = AnswerScrutiny::All;
        a.scrutiny.work = false;
        assert_eq!(
            submit(&mut a, "/thinking"),
            vec![Effect::Scrutiny(ScrutinyCmd::Mode {
                answers: AnswerScrutiny::Off,
                work: false
            })]
        );
        assert!(!a.scrutiny.thinking());
        assert!(
            matches!(a.cells.last(), Some(Cell::Notice(n)) if n.contains("critical thinking: off"))
        );
        assert_eq!(
            submit(&mut a, "/thinking"),
            vec![Effect::Scrutiny(ScrutinyCmd::Mode {
                answers: AnswerScrutiny::All,
                work: false
            })],
            "back to exactly what was on"
        );
        assert_eq!(submit(&mut a, "/thinking status"), vec![]);
        assert!(
            matches!(a.cells.last(), Some(Cell::Notice(n)) if n.contains("critical thinking: on"))
        );
        // `/think` (model reasoning) is a different command.
        assert_eq!(submit(&mut a, "/think on"), vec![Effect::SetThink(true)]);
    }

    #[test]
    fn thinking_starts_off_and_turns_on_the_configured_levels() {
        let mut a = app();
        assert!(
            !a.scrutiny.thinking(),
            "critical thinking is off by default"
        );
        a.scrutiny.when_on = (AnswerScrutiny::All, false);
        assert_eq!(
            submit(&mut a, "/thinking"),
            vec![Effect::Scrutiny(ScrutinyCmd::Mode {
                answers: AnswerScrutiny::All,
                work: false
            })]
        );
        assert!(a.scrutiny.thinking());
    }

    #[test]
    fn shift_tab_switches_mode_and_a_withdrawn_question_closes() {
        let mut a = app();
        started(&mut a);
        // Mid-turn: the effect goes out right away (the event loop sets the
        // agent's live mode with it).
        assert_eq!(
            a.update(key(KeyCode::BackTab)),
            vec![Effect::SetMode(Mode::Auto)]
        );
        let id = Uuid::new_v4();
        a.update(agent(AgentEvent::PermissionRequested {
            request_id: id,
            tool_name: "bash".into(),
            summary: "bash: cargo test".into(),
            detail: None,
        }));
        assert_eq!(a.permissions.len(), 1);
        a.update(agent(AgentEvent::PermissionWithdrawn { request_id: id }));
        assert!(a.permissions.is_empty(), "the modal closes");
        assert!(
            matches!(a.cells.last(), Some(Cell::Notice(n)) if n.contains("auto mode — approved bash: cargo test"))
        );
    }

    #[test]
    fn prompt_progress_shows_until_output_arrives() {
        let mut a = app();
        started(&mut a);
        a.update(agent(AgentEvent::PromptProgress { done: 0, total: 0 }));
        assert_eq!(a.prompt_progress, Some((0, 0)), "loading");
        a.update(agent(AgentEvent::PromptProgress {
            done: 512,
            total: 3344,
        }));
        a.update(agent(AgentEvent::Usage(Usage::default())));
        assert_eq!(
            a.prompt_progress,
            Some((512, 3344)),
            "usage does not clear it"
        );
        a.update(agent(AgentEvent::AssistantText {
            delta: "pong".into(),
        }));
        assert_eq!(a.prompt_progress, None);
    }

    // ------------------------------------------------ /localmodel

    #[test]
    fn localmodel_commands_route_to_the_event_loop() {
        let mut a = app();
        assert_eq!(
            submit(&mut a, "/localmodel"),
            vec![Effect::LocalModel(LocalModelCmd::List)]
        );
        assert_eq!(
            submit(&mut a, "/localmodel ~/Models/q.gguf"),
            vec![Effect::LocalModel(LocalModelCmd::Use(
                "~/Models/q.gguf".into()
            ))]
        );
        assert_eq!(
            submit(&mut a, "/localmodel alias qwen Qwen3.5-4B-Q4_0"),
            vec![Effect::LocalModel(LocalModelCmd::Alias {
                alias: "qwen".into(),
                model: "Qwen3.5-4B-Q4_0".into()
            })]
        );
        assert_eq!(
            submit(&mut a, "/localmodel dir ~/Models"),
            vec![Effect::LocalModel(LocalModelCmd::SetDir("~/Models".into()))]
        );
    }

    #[test]
    fn first_localmodel_asks_for_the_folder_and_takes_the_next_line() {
        let mut a = app();
        a.ask_local_dir();
        assert!(a.awaiting_local_dir);
        assert_eq!(
            submit(&mut a, "~/Models"),
            vec![Effect::LocalModel(LocalModelCmd::SetDir("~/Models".into()))],
            "the answer is a folder, not a prompt"
        );
        assert!(!a.awaiting_local_dir);
        a.ask_local_dir();
        assert_eq!(
            submit(&mut a, "/home/me/Models"),
            vec![Effect::LocalModel(LocalModelCmd::SetDir(
                "/home/me/Models".into()
            ))],
            "an absolute path is a folder, not a command"
        );
        a.ask_local_dir();
        assert_eq!(
            submit(&mut a, "/localmodel"),
            vec![Effect::LocalModel(LocalModelCmd::List)],
            "a slash command still runs"
        );
        // Esc backs out.
        a.ask_local_dir();
        a.update(key(KeyCode::Esc));
        assert!(!a.awaiting_local_dir);
        assert_eq!(
            submit(&mut a, "hello"),
            vec![Effect::Submit("hello".into())]
        );
    }

    // ------------------------------------------------ scrutiny

    #[test]
    fn drafts_are_transient_and_the_badge_follows_the_answer() {
        let mut a = app();
        started(&mut a);
        a.update(agent(AgentEvent::DraftText {
            delta: "draft ".into(),
        }));
        a.update(agent(AgentEvent::DraftText {
            delta: "answer".into(),
        }));
        assert_eq!(a.cells.last(), Some(&Cell::Draft("draft answer".into())));
        a.update(agent(AgentEvent::ScrutinyStarted {
            kind: ScrutinyKind::Answer,
        }));
        assert!(a.reviewing);
        a.update(agent(AgentEvent::ScrutinyVerdict {
            kind: ScrutinyKind::Answer,
            approved: true,
            revisions: 1,
            findings: "- wrong path".into(),
        }));
        assert!(!a.reviewing);
        a.update(agent(AgentEvent::AssistantText {
            delta: "fixed answer".into(),
        }));
        assert!(
            !a.cells.iter().any(|c| matches!(c, Cell::Draft(_))),
            "drafts dropped"
        );
        let n = a.cells.len();
        assert_eq!(a.cells[n - 2], Cell::Assistant("fixed answer".into()));
        assert_eq!(a.cells[n - 1], Cell::Notice("⚖ 1 revision".into()));
    }

    #[test]
    fn findings_level_adds_the_critique_and_hidden_adds_nothing() {
        let verdict = || {
            agent(AgentEvent::ScrutinyVerdict {
                kind: ScrutinyKind::Answer,
                approved: true,
                revisions: 1,
                findings: "- wrong path".into(),
            })
        };
        let mut a = app();
        a.scrutiny.show = ScrutinyShow::Findings;
        a.update(verdict());
        a.update(agent(AgentEvent::AssistantText { delta: "ok".into() }));
        assert_eq!(a.cells.last(), Some(&Cell::Findings("- wrong path".into())));

        let mut a = app();
        a.scrutiny.show = ScrutinyShow::Hidden;
        a.update(agent(AgentEvent::ScrutinyStarted {
            kind: ScrutinyKind::Answer,
        }));
        assert!(!a.reviewing, "hidden: status line unchanged");
        a.update(verdict());
        a.update(agent(AgentEvent::AssistantText { delta: "ok".into() }));
        assert_eq!(a.cells, vec![Cell::Assistant("ok".into())]);
        a.update(agent(AgentEvent::VerificationReport {
            ok: true,
            findings: String::new(),
        }));
        assert_eq!(a.cells.len(), 1, "no ✓ verified line when hidden");
    }

    #[test]
    fn scrutiny_command_parses_modes_models_and_levels() {
        let mut a = app();
        assert_eq!(submit(&mut a, "/scrutiny"), vec![]);
        assert!(matches!(a.cells.last(), Some(Cell::Notice(n)) if n.starts_with("scrutiny: off")));
        assert_eq!(
            submit(&mut a, "/scrutiny work"),
            vec![Effect::Scrutiny(ScrutinyCmd::Mode {
                answers: AnswerScrutiny::Off,
                work: true
            })]
        );
        assert_eq!(
            submit(&mut a, "/scrutiny answers all"),
            vec![Effect::Scrutiny(ScrutinyCmd::Mode {
                answers: AnswerScrutiny::All,
                work: false
            })]
        );
        assert_eq!(
            submit(&mut a, "/scrutiny model kimi-k3.1-pro:cloud"),
            vec![Effect::Scrutiny(ScrutinyCmd::Critic(Some(
                "kimi-k3.1-pro:cloud".into()
            )))]
        );
        assert_eq!(
            submit(&mut a, "/scrutiny model clear"),
            vec![Effect::Scrutiny(ScrutinyCmd::Critic(None))]
        );
        assert_eq!(
            submit(&mut a, "/scrutiny show findings"),
            vec![Effect::Scrutiny(ScrutinyCmd::Show(ScrutinyShow::Findings))]
        );
        assert_eq!(a.scrutiny.show, ScrutinyShow::Findings);
        assert_eq!(submit(&mut a, "/scrutiny show loud"), vec![]);
        assert!(matches!(a.cells.last(), Some(Cell::Error(_))));
        assert_eq!(
            submit(&mut a, "/toolbox install ferraus"),
            vec![Effect::Toolbox("install ferraus".into())]
        );
    }

    #[test]
    fn slot_waits_and_aux_usage() {
        let mut a = app();
        started(&mut a);
        a.update(agent(AgentEvent::ToolProgress {
            call_id: SLOT_WAIT_TAG.into(),
            chunk: "⏳".into(),
        }));
        assert!(a.waiting_slot);
        a.update(agent(AgentEvent::AssistantText { delta: "x".into() }));
        assert!(!a.waiting_slot);
        a.update(agent(AgentEvent::AuxUsage(Usage {
            prompt_tokens: 100,
            completion_tokens: 5,
        })));
        assert_eq!(a.prompt_tokens, 100);
        assert_eq!(
            a.last_prompt_tokens, 0,
            "critic tokens never move the ctx gauge"
        );
        a.update(agent(AgentEvent::SchedulerStats {
            lane: "cloud".into(),
            used: 2,
            budget: 3,
        }));
        assert_eq!(a.slots, Some(("cloud".into(), 2, 3)));
    }

    // ------------------------------------------------------------ /talk

    fn talk(a: &mut App, text: &str) -> Vec<Effect> {
        type_str(a, text);
        a.update(key(KeyCode::Enter))
    }

    fn voice(a: &mut App, msg: VoiceMsg) -> Vec<Effect> {
        a.update(Msg::Voice(msg))
    }

    fn last_cell(a: &App) -> &Cell {
        a.cells.last().unwrap()
    }

    /// `/talk Donald`, then the listener reports ready.
    fn talking(name: Option<&str>) -> App {
        let mut a = app();
        let cmd = match name {
            Some(n) => format!("/talk {n}"),
            None => "/talk".into(),
        };
        talk(&mut a, &cmd);
        voice(
            &mut a,
            VoiceMsg::Ready {
                mic: "Test Mic".into(),
                speakers: Some("Test Speakers".into()),
                wake: None,
                awake_secs: 30,
                fillers: true,
            },
        );
        a
    }

    /// `/talk` with the wake word "Roci", ready and asleep.
    fn talking_with_wake() -> App {
        let mut a = app();
        talk(&mut a, "/talk");
        voice(
            &mut a,
            VoiceMsg::Ready {
                mic: "Test Mic".into(),
                speakers: Some("Test Speakers".into()),
                wake: WakeWord::new("Roci", &[]),
                awake_secs: 30,
                fillers: true,
            },
        );
        a
    }

    fn submitted(effects: &[Effect]) -> Option<&str> {
        effects.iter().find_map(|e| match e {
            Effect::Submit(text) => Some(text.as_str()),
            _ => None,
        })
    }

    #[test]
    fn nothing_is_sent_until_the_wake_word() {
        let mut a = talking_with_wake();
        assert!(a.voice.as_ref().unwrap().asleep());
        assert!(voice(&mut a, VoiceMsg::Heard("run the tests".into())).is_empty());
        assert!(a.voice.as_ref().unwrap().asleep(), "still waiting for Roci");
        // The wake word with a request: the request goes out, without it.
        let effects = voice(&mut a, VoiceMsg::Heard("Hey Roci, run the tests.".into()));
        assert_eq!(submitted(&effects), Some("Run the tests."));
        // The conversation is open: no wake word needed now.
        let effects = voice(&mut a, VoiceMsg::Heard("and lint too".into()));
        assert_eq!(submitted(&effects), Some("and lint too"));
    }

    #[test]
    fn the_wake_word_alone_chimes_and_listens() {
        let mut a = talking_with_wake();
        assert_eq!(
            voice(&mut a, VoiceMsg::Heard("Roci.".into())),
            vec![Effect::Talk(TalkCmd::Chime)]
        );
        assert!(!a.voice.as_ref().unwrap().asleep());
        let effects = voice(&mut a, VoiceMsg::Heard("what time is it".into()));
        assert_eq!(submitted(&effects), Some("what time is it"));
    }

    #[test]
    fn quiet_closes_the_conversation() {
        let mut a = talking_with_wake();
        voice(&mut a, VoiceMsg::Heard("Roci".into()));
        let v = a.voice.as_mut().unwrap();
        v.awake_for = Duration::from_millis(0);
        v.last_active = Instant::now() - Duration::from_secs(1);
        a.update(Msg::Tick);
        assert!(a.voice.as_ref().unwrap().asleep());
        assert!(voice(&mut a, VoiceMsg::Heard("hello?".into())).is_empty());
    }

    #[test]
    fn a_running_turn_keeps_the_conversation_open() {
        let mut a = talking_with_wake();
        voice(&mut a, VoiceMsg::Heard("Roci".into()));
        a.running = true;
        let v = a.voice.as_mut().unwrap();
        v.awake_for = Duration::from_millis(0);
        v.last_active = Instant::now() - Duration::from_secs(1);
        a.update(Msg::Tick);
        assert!(!a.voice.as_ref().unwrap().asleep());
    }

    #[test]
    fn the_wake_word_interrupts_a_reply() {
        let mut a = talking_with_wake();
        voice(&mut a, VoiceMsg::Speaking);
        // The reply's own echo does nothing.
        assert!(
            voice(
                &mut a,
                VoiceMsg::HeardOverReply("the build is green and".into())
            )
            .is_empty()
        );
        a.running = true;
        let effects = voice(
            &mut a,
            VoiceMsg::HeardOverReply("green and Roci stop".into()),
        );
        assert_eq!(
            effects,
            vec![
                Effect::Talk(TalkCmd::Hush),
                Effect::CancelTurn,
                Effect::Talk(TalkCmd::Chime)
            ]
        );
        let v = a.voice.as_ref().unwrap();
        assert!(!v.speaking && !v.asleep());
        // A late clip after the reply stopped is ignored.
        assert!(voice(&mut a, VoiceMsg::HeardOverReply("Roci".into())).is_empty());
    }

    #[test]
    fn a_near_miss_the_reply_doesnt_say_interrupts_it() {
        let mut a = talking_with_wake();
        a.voice.as_mut().unwrap().wake = WakeWord::new("Nkoyo", &[]);
        a.cells.push(Cell::User("tell me a story".into()));
        a.cells.push(Cell::Assistant(
            "He didn't fish for sport or for greed, but for the quietude.".into(),
        ));
        voice(&mut a, VoiceMsg::Speaking);
        // The reply's words, misheard or not, do nothing.
        assert!(voice(&mut a, VoiceMsg::HeardOverReply("for the quietude".into())).is_empty());
        // "Nkoyo" two letters off, in words the reply doesn't say: stops it.
        let effects = voice(
            &mut a,
            VoiceMsg::HeardOverReply("But for the quietude, the owner of Kyoyo.".into()),
        );
        assert_eq!(effects.first(), Some(&Effect::Talk(TalkCmd::Hush)));
    }

    #[test]
    fn talk_wake_learns_a_new_word() {
        let mut a = talking_with_wake();
        assert_eq!(
            talk(&mut a, "/talk wake Jarvis"),
            vec![Effect::Talk(TalkCmd::Learning("Jarvis".into()))]
        );
        // The takes are kept, not sent.
        assert!(voice(&mut a, VoiceMsg::Heard("Jarvis.".into())).is_empty());
        assert!(voice(&mut a, VoiceMsg::Heard("Travis".into())).is_empty());
        let effects = voice(&mut a, VoiceMsg::Heard("Jarvis".into()));
        assert_eq!(
            effects,
            vec![Effect::Talk(TalkCmd::SaveWake {
                word: "Jarvis".into(),
                aliases: vec!["travis".into()],
            })]
        );
        let v = a.voice.as_ref().unwrap();
        assert!(v.asleep(), "waits for the new word");
        // Roci no longer wakes it; Travis (as whisper heard it) does.
        assert!(voice(&mut a, VoiceMsg::Heard("Roci, hello".into())).is_empty());
        let effects = voice(&mut a, VoiceMsg::Heard("Travis, hello".into()));
        assert_eq!(submitted(&effects), Some("Hello"));
    }

    #[test]
    fn talk_wake_off_and_checks() {
        let mut a = app();
        // Learning needs the microphone.
        assert!(talk(&mut a, "/talk wake Jarvis").is_empty());
        assert_eq!(talk(&mut a, "/talk wake <x>"), vec![]);
        assert!(matches!(last_cell(&a), Cell::Error(_)));
        let mut a = talking_with_wake();
        assert_eq!(
            talk(&mut a, "/talk wake off"),
            vec![Effect::Talk(TalkCmd::SaveWake {
                word: String::new(),
                aliases: vec![]
            })]
        );
        let effects = voice(&mut a, VoiceMsg::Heard("anything at all".into()));
        assert_eq!(submitted(&effects), Some("anything at all"));
    }

    /// Back-date the spoken turn's quiet, as if `by` had passed.
    fn quiet_for(a: &mut App, by: Duration) {
        let t = a.spoken_turn.as_mut().expect("a spoken turn");
        t.quiet_since = Instant::now().checked_sub(by).unwrap();
    }

    fn said(effects: &[Effect]) -> Option<&str> {
        effects.iter().find_map(|e| match e {
            Effect::Talk(TalkCmd::Say(line)) => Some(line.as_str()),
            _ => None,
        })
    }

    /// Talking, a spoken message sent and its turn running.
    fn spoken_turn_running() -> App {
        let mut a = talking(None);
        let effects = voice(&mut a, VoiceMsg::Heard("why is the build slow".into()));
        assert!(matches!(effects.as_slice(), [Effect::Submit(_)]));
        started(&mut a);
        a
    }

    #[test]
    fn a_quiet_spoken_turn_gets_a_thinking_line_once() {
        let mut a = spoken_turn_running();
        assert!(said(&a.update(Msg::Tick)).is_none(), "not straight away");
        quiet_for(&mut a, HINT_AFTER);
        let effects = a.update(Msg::Tick);
        let line = said(&effects).expect("a thinking line").to_string();
        assert!(THINKING_LINES.contains(&line.as_str()), "{line}");
        assert!(matches!(last_cell(&a), Cell::Notice(n) if n.contains(&line)));
        quiet_for(&mut a, HINT_AFTER);
        assert!(said(&a.update(Msg::Tick)).is_none(), "once per turn");
    }

    #[test]
    fn a_tool_call_makes_it_a_looking_line() {
        let mut a = spoken_turn_running();
        a.update(agent(AgentEvent::ToolCallStarted {
            call_id: "c1".into(),
            name: "grep".into(),
            summary: "grep: build".into(),
        }));
        quiet_for(&mut a, HINT_AFTER);
        let line = said(&a.update(Msg::Tick)).unwrap().to_string();
        assert!(LOOKING_LINES.contains(&line.as_str()), "{line}");
    }

    #[test]
    fn a_reply_that_starts_first_cancels_the_line() {
        let mut a = spoken_turn_running();
        a.update(agent(AgentEvent::AssistantText {
            delta: "It's the linker.".into(),
        }));
        quiet_for(&mut a, HINT_AFTER);
        assert!(said(&a.update(Msg::Tick)).is_none());
    }

    #[test]
    fn never_over_a_reply_being_read() {
        let mut a = spoken_turn_running();
        voice(&mut a, VoiceMsg::Speaking);
        quiet_for(&mut a, STILL_AFTER);
        assert!(said(&a.update(Msg::Tick)).is_none());
    }

    #[test]
    fn a_long_quiet_turn_says_still_working_once() {
        let mut a = spoken_turn_running();
        a.update(agent(AgentEvent::AssistantText {
            delta: "Let me check.".into(),
        }));
        quiet_for(&mut a, HINT_AFTER);
        assert!(said(&a.update(Msg::Tick)).is_none(), "it already spoke");
        quiet_for(&mut a, STILL_AFTER);
        let line = said(&a.update(Msg::Tick)).unwrap().to_string();
        assert!(STILL_LINES.contains(&line.as_str()), "{line}");
        quiet_for(&mut a, STILL_AFTER);
        assert!(said(&a.update(Msg::Tick)).is_none(), "once per turn");
    }

    #[test]
    fn no_lines_when_off_quiet_or_typed() {
        // `[voice] fillers = false`.
        let mut a = app();
        talk(&mut a, "/talk");
        voice(
            &mut a,
            VoiceMsg::Ready {
                mic: "Test Mic".into(),
                speakers: Some("Test Speakers".into()),
                wake: None,
                awake_secs: 30,
                fillers: false,
            },
        );
        voice(&mut a, VoiceMsg::Heard("hello".into()));
        started(&mut a);
        quiet_for(&mut a, STILL_AFTER);
        assert!(said(&a.update(Msg::Tick)).is_none());
        // A typed message: no spoken turn at all.
        let mut b = talking(None);
        type_str(&mut b, "hello");
        b.update(key(KeyCode::Enter));
        started(&mut b);
        assert!(b.spoken_turn.is_none());
    }

    #[test]
    fn the_line_ends_with_the_turn() {
        let mut a = spoken_turn_running();
        a.update(agent(AgentEvent::TurnFinished {
            turn_id: Uuid::new_v4(),
        }));
        a.update(Msg::Tick);
        assert!(a.spoken_turn.is_none());
    }

    #[test]
    fn are_you_done_is_answered_not_queued() {
        let mut a = spoken_turn_running();
        a.update(agent(AgentEvent::ToolCallStarted {
            call_id: "c1".into(),
            name: "read".into(),
            summary: "read: crates/rocinante-tui/src/app.rs".into(),
        }));
        let effects = voice(&mut a, VoiceMsg::Heard("Are you done yet?".into()));
        assert_eq!(
            said(&effects),
            Some("Please give me a moment, I'm still on it. I'm reading app.rs right now.")
        );
        assert!(a.voice_queue.is_empty(), "not queued");
        assert!(a.running, "the turn keeps going");
        // Anything else still waits for the turn.
        assert!(voice(&mut a, VoiceMsg::Heard("then commit it".into())).is_empty());
        assert_eq!(a.voice_queue, ["then commit it"]);
    }

    #[test]
    fn are_you_done_through_the_wake_word() {
        let mut a = talking_with_wake();
        voice(&mut a, VoiceMsg::Heard("Roci, run the tests".into()));
        started(&mut a);
        // Asleep again: only the wake word gets through.
        a.voice.as_mut().unwrap().awake = false;
        assert!(voice(&mut a, VoiceMsg::Heard("are you done".into())).is_empty());
        let effects = voice(&mut a, VoiceMsg::Heard("Roci, are you done?".into()));
        assert_eq!(
            said(&effects),
            Some("Please give me a moment, I'm still on it.")
        );
        assert!(a.voice_queue.is_empty());
    }

    #[test]
    fn are_you_done_when_quiet_is_answered_on_screen() {
        let mut a = spoken_turn_running();
        talk(&mut a, "/talk quiet");
        let effects = voice(&mut a, VoiceMsg::Heard("still working?".into()));
        assert!(said(&effects).is_none());
        assert!(matches!(last_cell(&a), Cell::Notice(n) if n.contains("still on it")));
        assert!(a.voice_queue.is_empty());
    }

    #[test]
    fn tool_activity_in_words() {
        assert_eq!(activity("read", "read: src/lib.rs"), "reading lib.rs");
        assert_eq!(
            activity("edit", "edit: /a/b/Cargo.toml"),
            "editing Cargo.toml"
        );
        assert_eq!(activity("bash", "bash: cargo test"), "running a command");
        assert_eq!(activity("grep", "grep: foo"), "searching the code");
        assert_eq!(activity("read", "read: ?"), "reading a file");
        assert_eq!(activity("mcp_thing", "x"), "using the mcp thing tool");
    }

    #[test]
    fn talk_voices_and_voice() {
        let mut a = app();
        assert_eq!(
            talk(&mut a, "/talk voices"),
            vec![Effect::Talk(TalkCmd::ListVoices)]
        );
        assert_eq!(
            talk(&mut a, "/talk voice Maeve"),
            vec![Effect::Talk(TalkCmd::Voice("Maeve".into()))]
        );
        assert!(talk(&mut a, "/talk voice").is_empty());
        assert!(a.voice.is_none(), "neither starts listening");
    }

    #[test]
    fn talk_toggles_and_takes_a_name() {
        let mut a = app();
        assert_eq!(
            talk(&mut a, "/talk"),
            vec![Effect::Talk(TalkCmd::Start(None))]
        );
        assert!(matches!(
            a.voice.as_ref().unwrap().state,
            VoiceState::Starting(_)
        ));
        // A bare /talk again turns it off.
        assert_eq!(talk(&mut a, "/talk"), vec![Effect::Talk(TalkCmd::Stop)]);
        assert!(a.voice.is_none());
        assert_eq!(
            talk(&mut a, "/talk  Donald   Duck "),
            vec![Effect::Talk(TalkCmd::Start(Some("Donald Duck".into())))]
        );
        assert_eq!(
            a.voice.as_ref().unwrap().name.as_deref(),
            Some("Donald Duck")
        );
        assert_eq!(talk(&mut a, "/talk off"), vec![Effect::Talk(TalkCmd::Stop)]);
        // Off when already off: just a notice.
        assert_eq!(talk(&mut a, "/talk stop"), vec![]);
        assert!(matches!(last_cell(&a), Cell::Notice(n) if n.contains("already off")));
        // `/talking` is not `/talk`.
        assert!(!matches!(
            talk(&mut a, "/talking").as_slice(),
            [Effect::Talk(_)]
        ));
    }

    #[test]
    fn talk_renames_while_on() {
        let mut a = talking(Some("Donald"));
        assert_eq!(
            talk(&mut a, "/talk Daisy"),
            vec![Effect::Talk(TalkCmd::Start(Some("Daisy".into())))]
        );
        let v = a.voice.as_ref().unwrap();
        assert_eq!(v.name.as_deref(), Some("Daisy"));
        assert_eq!(v.state, VoiceState::Listening, "still listening");
        assert!(matches!(last_cell(&a), Cell::Notice(n) if n.contains("now talking with Daisy")));
    }

    #[test]
    fn talk_rejects_odd_names() {
        let mut a = app();
        assert_eq!(talk(&mut a, "/talk <script>"), vec![]);
        assert!(matches!(last_cell(&a), Cell::Error(e) if e.contains("letters")));
        let long = format!("/talk {}", "a".repeat(MAX_TALK_NAME + 1));
        assert_eq!(talk(&mut a, &long), vec![]);
        assert!(a.voice.is_none());
        assert_eq!(
            talk_name("O'Brien-Smith Jr."),
            Ok("O'Brien-Smith Jr.".into())
        );
        assert_eq!(talk_name("Zoë"), Ok("Zoë".into()));
    }

    #[test]
    fn ready_names_the_mic_and_the_speaker() {
        let a = talking(Some("Donald"));
        assert_eq!(a.voice.as_ref().unwrap().state, VoiceState::Listening);
        assert!(matches!(
            last_cell(&a),
            Cell::Notice(n) if n.contains("listening for Donald on Test Mic")
        ));
    }

    #[test]
    fn speech_states_drive_the_status() {
        let mut a = talking(None);
        voice(&mut a, VoiceMsg::Hearing);
        assert_eq!(a.voice.as_ref().unwrap().state, VoiceState::Hearing);
        voice(&mut a, VoiceMsg::Transcribing);
        assert_eq!(a.voice.as_ref().unwrap().state, VoiceState::Transcribing);
        let cells = a.cells.len();
        assert_eq!(voice(&mut a, VoiceMsg::Ignored), vec![]);
        assert_eq!(a.voice.as_ref().unwrap().state, VoiceState::Listening);
        assert_eq!(a.cells.len(), cells, "noise leaves no trace");
        voice(
            &mut a,
            VoiceMsg::Progress("downloading speech models 40%".into()),
        );
        assert_eq!(
            a.voice.as_ref().unwrap().state,
            VoiceState::Starting("downloading speech models 40%".into())
        );
    }

    #[test]
    fn heard_speech_is_sent_marked_as_spoken() {
        let mut a = talking(Some("Donald"));
        let effects = voice(&mut a, VoiceMsg::Heard("run the tests".into()));
        assert_eq!(effects, vec![Effect::Submit("run the tests".into())]);
        assert_eq!(last_cell(&a), &Cell::User("🎙 run the tests".into()));
        // Up recalls it for editing (a misheard word).
        assert_eq!(a.history.last().map(String::as_str), Some("run the tests"));
    }

    #[test]
    fn speech_during_a_turn_waits_for_it_then_goes_together() {
        let mut a = talking(None);
        a.update(agent(AgentEvent::TurnStarted {
            turn_id: Uuid::new_v4(),
        }));
        assert_eq!(
            voice(&mut a, VoiceMsg::Heard("also add docs".into())),
            vec![]
        );
        assert_eq!(voice(&mut a, VoiceMsg::Heard("and a test".into())), vec![]);
        assert!(
            matches!(last_cell(&a), Cell::Notice(n) if n.contains("sent when this turn finishes"))
        );
        // Nothing goes out while the turn runs.
        assert_eq!(a.update(Msg::Tick), vec![]);
        a.update(agent(AgentEvent::TurnFinished {
            turn_id: Uuid::new_v4(),
        }));
        assert_eq!(
            a.update(Msg::Tick),
            vec![Effect::Submit("also add docs and a test".into())]
        );
        assert_eq!(a.update(Msg::Tick), vec![], "sent once");
    }

    #[test]
    fn speech_waits_while_a_permission_question_is_open() {
        let mut a = talking(None);
        a.update(agent(AgentEvent::PermissionRequested {
            request_id: Uuid::new_v4(),
            summary: "bash: rm -rf build".into(),
            tool_name: "bash".into(),
            detail: None,
        }));
        assert_eq!(voice(&mut a, VoiceMsg::Heard("yes".into())), vec![]);
        assert_eq!(a.update(Msg::Tick), vec![]);
    }

    #[test]
    fn failure_turns_talk_off_and_says_why() {
        let mut a = talking(None);
        let effects = voice(&mut a, VoiceMsg::Failed("/talk stopped: unplugged".into()));
        assert_eq!(effects, vec![Effect::Talk(TalkCmd::Stop)]);
        assert!(a.voice.is_none());
        assert_eq!(
            last_cell(&a),
            &Cell::Error("/talk stopped: unplugged".into())
        );
    }

    #[test]
    fn reports_after_talk_off_are_ignored() {
        let mut a = talking(None);
        talk(&mut a, "/talk off");
        let cells = a.cells.len();
        assert_eq!(voice(&mut a, VoiceMsg::Heard("late words".into())), vec![]);
        assert_eq!(voice(&mut a, VoiceMsg::Failed("late".into())), vec![]);
        assert_eq!(a.cells.len(), cells);
        assert!(a.voice.is_none());
    }

    #[test]
    fn talk_off_drops_queued_speech() {
        let mut a = talking(None);
        a.update(agent(AgentEvent::TurnStarted {
            turn_id: Uuid::new_v4(),
        }));
        voice(&mut a, VoiceMsg::Heard("queued".into()));
        talk(&mut a, "/talk off");
        a.update(agent(AgentEvent::TurnFinished {
            turn_id: Uuid::new_v4(),
        }));
        assert_eq!(a.update(Msg::Tick), vec![]);
    }

    #[test]
    fn muted_mic_points_at_the_permission() {
        let mut a = talking(None);
        voice(&mut a, VoiceMsg::Muted);
        assert!(matches!(last_cell(&a), Cell::Notice(n) if n.contains("Privacy & Security")));
        assert!(a.voice.is_some(), "still on: unmuting fixes it");
    }

    #[test]
    fn ready_says_whether_replies_are_read_aloud() {
        let a = talking(None);
        assert!(a.voice.as_ref().unwrap().aloud);
        assert!(
            matches!(last_cell(&a), Cell::Notice(n) if n.contains("read aloud on Test Speakers"))
        );
        let mut b = app();
        talk(&mut b, "/talk");
        voice(
            &mut b,
            VoiceMsg::Ready {
                mic: "Test Mic".into(),
                speakers: None,
                wake: None,
                awake_secs: 30,
                fillers: true,
            },
        );
        assert!(!b.voice.as_ref().unwrap().aloud);
        assert!(matches!(last_cell(&b), Cell::Notice(n) if n.contains("Replies stay on screen")));
    }

    #[test]
    fn esc_stops_a_reply_being_read_out() {
        let mut a = talking(None);
        voice(&mut a, VoiceMsg::Speaking);
        assert!(a.voice.as_ref().unwrap().speaking);
        assert_eq!(
            a.update(key(KeyCode::Esc)),
            vec![Effect::Talk(TalkCmd::Hush)]
        );
        assert!(!a.voice.as_ref().unwrap().speaking);
        // Not speaking: Esc is back to its usual job.
        assert_eq!(a.update(key(KeyCode::Esc)), vec![]);
    }

    #[test]
    fn esc_while_working_and_speaking_does_both() {
        let mut a = talking(None);
        a.update(agent(AgentEvent::TurnStarted {
            turn_id: Uuid::new_v4(),
        }));
        voice(&mut a, VoiceMsg::Speaking);
        assert_eq!(
            a.update(key(KeyCode::Esc)),
            vec![Effect::Talk(TalkCmd::Hush), Effect::CancelTurn]
        );
    }

    #[test]
    fn typing_over_a_spoken_reply_stops_it() {
        let mut a = talking(None);
        voice(&mut a, VoiceMsg::Speaking);
        assert_eq!(
            talk(&mut a, "never mind"),
            vec![
                Effect::Talk(TalkCmd::Hush),
                Effect::Submit("never mind".into())
            ]
        );
        voice(&mut a, VoiceMsg::SpeechDone);
        assert_eq!(talk(&mut a, "next"), vec![Effect::Submit("next".into())]);
    }

    #[test]
    fn talk_quiet_and_aloud() {
        let mut a = talking(None);
        voice(&mut a, VoiceMsg::Speaking);
        assert_eq!(
            talk(&mut a, "/talk quiet"),
            vec![Effect::Talk(TalkCmd::Aloud(false))]
        );
        let v = a.voice.as_ref().unwrap();
        assert!(!v.aloud && !v.speaking);
        assert_eq!(
            talk(&mut a, "/talk aloud"),
            vec![Effect::Talk(TalkCmd::Aloud(true))]
        );
        assert!(a.voice.as_ref().unwrap().aloud);
        // Off: nothing to change.
        talk(&mut a, "/talk off");
        assert_eq!(talk(&mut a, "/talk quiet"), vec![]);
        assert!(matches!(last_cell(&a), Cell::Notice(n) if n.contains("/talk is off")));
    }
}
