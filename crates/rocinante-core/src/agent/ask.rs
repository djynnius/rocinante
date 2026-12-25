//! The `ask_user` tool: clarifying questions for the user, each with a few
//! options to pick from, the recommended one first, and always room for an
//! answer in the user's own words. Plan mode asks its questions with it.
//!
//! fred, the crew's decider, picks the recommended option: on the
//! `[decisions] model` when one is set, else on the session's model. When
//! fred is not aboard or can't decide, the planner's first option is the
//! recommendation.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use uuid::Uuid;

use super::decide::{DecideTool, Kind, Pick, Question, options_of, split_inline};
use super::events::{AgentEvent, AskedQuestion, QuestionAnswer};
use crate::config::FRED;
use crate::tools::{Tool, ToolCtx, ToolKind, ToolOutput};

pub const NAME: &str = "ask_user";
/// Questions asked in one call; more are dropped (and the model told).
pub const MAX_QUESTIONS: usize = 5;
/// Options shown per question, the user's own answer aside.
pub const MAX_OPTIONS: usize = 4;
/// How long fred may take to recommend before the questions go out with
/// the planner's picks.
const FRED_TIMEOUT: Duration = Duration::from_secs(90);

pub struct AskTool {
    decider: Option<Arc<DecideTool>>,
}

impl AskTool {
    /// `decider`: the `decide` tool, so fred recommends; None asks with the
    /// planner's picks.
    pub fn new(decider: Option<Arc<DecideTool>>) -> Self {
        Self { decider }
    }
}

/// A question as the model sent it, options in its order.
#[derive(Debug, Clone, PartialEq)]
struct Draft {
    question: String,
    options: Vec<String>,
}

#[async_trait]
impl Tool for AskTool {
    fn name(&self) -> &'static str {
        NAME
    }
    fn description(&self) -> &'static str {
        "Ask the user clarifying questions and wait for the answers. Send ALL your questions in ONE call: at most 5. Give each question 2 to 4 short options, the option you recommend FIRST. Never add an \"other\" option: the user can always write their own answer. fred then picks the option he recommends: put what you found while investigating in `context`, because fred cannot see this conversation."
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "questions": {
                    "type": "array",
                    "description": "1 to 5 questions.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "question": { "type": "string" },
                            "options": {
                                "type": "array",
                                "items": { "type": "string" },
                                "description": "2 to 4 short answers, the one you recommend first."
                            }
                        },
                        "required": ["question", "options"]
                    }
                },
                "context": {
                    "type": "string",
                    "description": "The user's request and what you found: the facts fred needs to recommend an option."
                }
            },
            "required": ["questions"]
        })
    }
    fn kind(&self) -> ToolKind {
        // Asking changes nothing: plan mode may ask, and nobody is asked
        // for permission to ask.
        ToolKind::ReadOnly
    }
    fn describe_call(&self, args: &Value) -> String {
        let n = args
            .get("questions")
            .and_then(|q| parse(q).ok())
            .map_or(0, |(q, _)| q.len());
        let what = match n {
            1 => "1 question".to_string(),
            n => format!("{n} questions"),
        };
        match &self.decider {
            Some(_) => format!("{NAME}: {what} · {FRED} recommends"),
            None => format!("{NAME}: {what}"),
        }
    }

    async fn run(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let (drafts, dropped) = match args.get("questions").map(parse) {
            Some(Ok(got)) => got,
            Some(Err(e)) => return ToolOutput::error(e),
            None => {
                return ToolOutput::error(
                    "missing `questions`: pass a list like [{\"question\": \"Which database?\", \"options\": [\"SQLite\", \"Postgres\"]}]",
                );
            }
        };
        let context = args
            .get("context")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|c| !c.is_empty());

        let picks = match &self.decider {
            Some(decider) => {
                let fred = recommend(decider, &drafts, context, ctx);
                tokio::select! {
                    got = tokio::time::timeout(FRED_TIMEOUT, fred) => match got {
                        Ok(picks) => picks,
                        Err(_) => Err(format!("no answer in {} s", FRED_TIMEOUT.as_secs())),
                    },
                    () = ctx.cancel.cancelled() => return ToolOutput::error("cancelled"),
                }
            }
            None => Err(String::new()),
        };
        let questions = arrange(&drafts, &picks, self.decider.is_some());

        let request_id = Uuid::new_v4();
        let reply = ctx.router.register_questions(request_id);
        ctx.events.send(AgentEvent::QuestionsAsked {
            request_id,
            questions: questions.clone(),
        });
        let answers = tokio::select! {
            got = reply => got.ok(),
            () = ctx.cancel.cancelled() => {
                ctx.router.forget(request_id);
                ctx.events.send(AgentEvent::QuestionsWithdrawn { request_id });
                return ToolOutput::error("cancelled");
            }
        };
        let Some(answers) = answers else {
            return ToolOutput::error(
                "no answers came back: plan on your stated assumptions and list them",
            );
        };
        ToolOutput::ok(report(&questions, &answers, dropped))
    }
}

/// Read `questions` leniently: objects with `question` and `options` (a
/// list, or one string split on `|`, `/` or `,`), or strings like
/// `Which database? [SQLite | Postgres]`; a list sent as a JSON string is
/// unpacked. Options the user gets anyway ("other…") are dropped, as are
/// repeats; at most [`MAX_OPTIONS`] stay. Also how many questions past
/// [`MAX_QUESTIONS`] were dropped.
fn parse(value: &Value) -> Result<(Vec<Draft>, usize), String> {
    if let Some(s) = value.as_str()
        && let Ok(inner) = serde_json::from_str::<Value>(s)
        && inner.is_array()
    {
        return parse(&inner);
    }
    let items: Vec<Value> = match value {
        Value::Array(a) => a.clone(),
        Value::Object(_) | Value::String(_) => vec![value.clone()],
        _ => Vec::new(),
    };
    if items.is_empty() {
        return Err("`questions` is empty: send 1 to 5 questions, each with 2 to 4 options".into());
    }
    let mut drafts = Vec::new();
    for (i, item) in items.iter().enumerate() {
        let (question, options) = match item {
            Value::String(s) => split_inline(s),
            Value::Object(o) => (
                ["question", "text", "q"]
                    .iter()
                    .find_map(|k| o.get(*k).and_then(Value::as_str))
                    .unwrap_or("")
                    .trim()
                    .to_string(),
                ["options", "choices", "answers"]
                    .iter()
                    .find_map(|k| o.get(*k))
                    .map(options_of)
                    .unwrap_or_default(),
            ),
            _ => (String::new(), Vec::new()),
        };
        if question.is_empty() {
            return Err(format!("question {} has no text", i + 1));
        }
        let mut seen = std::collections::HashSet::new();
        let options: Vec<String> = options
            .into_iter()
            .filter(|o| !is_other(o) && seen.insert(o.to_lowercase()))
            .take(MAX_OPTIONS)
            .collect();
        drafts.push(Draft { question, options });
    }
    let dropped = drafts.len().saturating_sub(MAX_QUESTIONS);
    drafts.truncate(MAX_QUESTIONS);
    Ok((drafts, dropped))
}

/// An option the user always has anyway: "Other", "Something else (please
/// specify)", "Type your own".
fn is_other(option: &str) -> bool {
    let o = option.trim().to_lowercase();
    let o = o.trim_start_matches(|c: char| !c.is_alphanumeric());
    [
        "other",
        "something else",
        "type your own",
        "write your own",
        "custom",
    ]
    .iter()
    .any(|p| o == *p || o.starts_with(&format!("{p} ")) || o.starts_with(&format!("{p}:")))
        || o.starts_with("other (")
}

/// fred's pick for each question with two or more options (None for the
/// rest). Err when fred can't decide at all.
async fn recommend(
    decider: &DecideTool,
    drafts: &[Draft],
    context: Option<&str>,
    ctx: &ToolCtx,
) -> Result<Vec<Option<Pick>>, String> {
    let asked: Vec<usize> = (0..drafts.len())
        .filter(|&i| drafts[i].options.len() >= 2)
        .collect();
    if asked.is_empty() {
        return Ok(vec![None; drafts.len()]);
    }
    let questions: Vec<Question> = asked
        .iter()
        .map(|&i| Question {
            text: drafts[i].question.clone(),
            kind: Kind::Choice(drafts[i].options.clone()),
        })
        .collect();
    let mut background = String::from(
        "A planner is about to ask the user these clarifying questions before it plans. \
         For each one, pick the option you would recommend to the user.",
    );
    if let Some(c) = context {
        background.push_str("\n\n");
        background.push_str(c);
    }
    let got = decider.picks(&questions, Some(&background), ctx).await?;
    let mut picks = vec![None; drafts.len()];
    for (&i, pick) in asked.iter().zip(got) {
        picks[i] = pick;
    }
    Ok(picks)
}

/// The questions as the user sees them: the recommended option first, and
/// who recommended it. fred's pick wins; without one, the planner's first
/// option.
fn arrange(
    drafts: &[Draft],
    picks: &Result<Vec<Option<Pick>>, String>,
    fred_aboard: bool,
) -> Vec<AskedQuestion> {
    drafts
        .iter()
        .enumerate()
        .map(|(i, d)| {
            let mut options = d.options.clone();
            if options.is_empty() {
                return AskedQuestion {
                    question: d.question.clone(),
                    options,
                    recommended: false,
                    note: None,
                };
            }
            let pick = picks
                .as_ref()
                .ok()
                .and_then(|p| p.get(i).cloned().flatten())
                .and_then(|p| Some((options.iter().position(|o| *o == p.value)?, p)));
            let note = match pick {
                Some((at, p)) => {
                    let planner = options[0].clone();
                    let chosen = options.remove(at);
                    options.insert(0, chosen);
                    let mut note = format!("{FRED}'s pick");
                    if let Some(why) = p.note.filter(|w| !w.trim().is_empty()) {
                        note.push_str(&format!(": {}", why.trim()));
                    }
                    if p.unsure {
                        note.push_str(" (low confidence)");
                    }
                    if at != 0 {
                        note.push_str(&format!(" · the planner suggested “{planner}”"));
                    }
                    note
                }
                None if options.len() < 2 => "the planner's suggestion".to_string(),
                None if !fred_aboard => "the planner's pick".to_string(),
                None => format!("the planner's pick ({FRED} couldn't decide)"),
            };
            AskedQuestion {
                question: d.question.clone(),
                options,
                recommended: true,
                note: Some(note),
            }
        })
        .collect()
}

/// The tool result: each question and the user's answer.
fn report(questions: &[AskedQuestion], answers: &[QuestionAnswer], dropped: usize) -> String {
    let mut out =
        String::from("The user answered your questions. Each answer is under its question.\n");
    let mut skipped = 0;
    for (i, q) in questions.iter().enumerate() {
        let answer = match answers.get(i).unwrap_or(&QuestionAnswer::Skipped) {
            QuestionAnswer::Picked(at) => match q.options.get(*at) {
                Some(o) if *at == 0 && q.recommended => format!("{o} (the recommended option)"),
                Some(o) => o.clone(),
                None => {
                    skipped += 1;
                    "SKIPPED".into()
                }
            },
            QuestionAnswer::Wrote(text) if !text.trim().is_empty() => {
                format!("in their own words: \"{}\"", text.trim())
            }
            _ => {
                skipped += 1;
                "SKIPPED".into()
            }
        };
        out.push_str(&format!(
            "\nQ{n}: {}\nA{n}: {answer}\n",
            q.question,
            n = i + 1
        ));
    }
    out.push_str("\nPlan with these answers now. Do not ask these questions again.");
    if skipped > 0 {
        out.push_str(
            " For a SKIPPED question, choose yourself and state that assumption in the plan.",
        );
    }
    if dropped > 0 {
        out.push_str(&format!(
            " {dropped} question(s) past the first {MAX_QUESTIONS} were not asked: decide them yourself and say so."
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::decide::tests::{ctx, fred_answering};

    fn draft(q: &str, options: &[&str]) -> Draft {
        Draft {
            question: q.into(),
            options: options.iter().map(|o| o.to_string()).collect(),
        }
    }

    #[test]
    fn questions_are_read_leniently_and_capped() {
        let (d, dropped) = parse(&json!([
            {"question": "Which database?", "options": ["SQLite", "Postgres", "Other (please specify)"]},
            "Scope? [CLI | TUI | both]",
            {"text": "Name?", "choices": "a / b / c / d / e"},
            {"question": "Notes?"},
            {"question": "5?", "options": ["x", "X", "y", "Something else"]},
            {"question": "6?", "options": ["p", "q"]},
        ]))
        .unwrap();
        assert_eq!(dropped, 1);
        assert_eq!(d.len(), MAX_QUESTIONS);
        assert_eq!(d[0], draft("Which database?", &["SQLite", "Postgres"]));
        assert_eq!(d[1], draft("Scope?", &["CLI", "TUI", "both"]));
        assert_eq!(d[2].options.len(), MAX_OPTIONS, "{:?}", d[2]);
        assert_eq!(d[3], draft("Notes?", &[]), "an open question");
        assert_eq!(
            d[4],
            draft("5?", &["x", "y"]),
            "repeats and other-options go"
        );
        let (d, _) = parse(&json!(
            "[{\"question\": \"Q?\", \"options\": [\"a\", \"b\"]}]"
        ))
        .unwrap();
        assert_eq!(d, [draft("Q?", &["a", "b"])], "a list sent as a string");
        assert!(parse(&json!([])).is_err());
        assert!(parse(&json!([{"options": ["a"]}])).is_err());
    }

    #[test]
    fn other_options_are_spotted() {
        for o in [
            "Other",
            "other: say",
            "Something else",
            "- Other (specify)",
            "Custom",
        ] {
            assert!(is_other(o), "{o}");
        }
        for o in ["Otherwise keep it", "Customer table", "None of these"] {
            assert!(!is_other(o), "{o}");
        }
    }

    #[test]
    fn fred_s_pick_goes_first_and_says_so() {
        let drafts = [
            draft("DB?", &["SQLite", "Postgres"]),
            draft("Tests?", &["unit", "e2e"]),
            draft("Name?", &[]),
        ];
        let picks = Ok(vec![
            Some(Pick {
                value: "Postgres".into(),
                note: Some("needs concurrent writers".into()),
                unsure: false,
            }),
            None,
            None,
        ]);
        let q = arrange(&drafts, &picks, true);
        assert_eq!(q[0].options, ["Postgres", "SQLite"]);
        assert!(q[0].recommended);
        assert_eq!(
            q[0].note.as_deref(),
            Some("fred's pick: needs concurrent writers · the planner suggested “SQLite”")
        );
        assert_eq!(
            q[1].options,
            ["unit", "e2e"],
            "no pick: the planner's order"
        );
        assert_eq!(
            q[1].note.as_deref(),
            Some("the planner's pick (fred couldn't decide)")
        );
        assert!(
            !q[2].recommended && q[2].note.is_none(),
            "nothing to recommend"
        );

        let q = arrange(&drafts, &Err(String::new()), false);
        assert_eq!(q[0].options, ["SQLite", "Postgres"]);
        assert_eq!(q[0].note.as_deref(), Some("the planner's pick"));
    }

    #[test]
    fn the_report_gives_every_answer() {
        let q = arrange(
            &[
                draft("DB?", &["SQLite", "Postgres"]),
                draft("Scope?", &["CLI", "TUI"]),
                draft("Name?", &[]),
            ],
            &Err(String::new()),
            false,
        );
        let out = report(
            &q,
            &[
                QuestionAnswer::Picked(0),
                QuestionAnswer::Wrote("only the CLI for now".into()),
                QuestionAnswer::Skipped,
            ],
            0,
        );
        assert!(
            out.contains("Q1: DB?\nA1: SQLite (the recommended option)"),
            "{out}"
        );
        assert!(
            out.contains("Q2: Scope?\nA2: in their own words: \"only the CLI for now\""),
            "{out}"
        );
        assert!(out.contains("Q3: Name?\nA3: SKIPPED"), "{out}");
        assert!(out.contains("state that assumption"), "{out}");
        assert!(out.contains("Do not ask these questions again"), "{out}");
    }

    /// The whole round trip: fred recommends, the questions go to the
    /// frontend recommended-first, and the answers come back to the model.
    #[tokio::test]
    async fn fred_recommends_then_the_user_answers() {
        let (decide, fred, _dir) =
            fred_answering("", &["1: Postgres - many writers\n2: unit - fast"]);
        let tool = AskTool::new(Some(Arc::new(decide)));
        let (tx, mut rx) = tokio::sync::broadcast::channel(64);
        let mut ctx = ctx();
        ctx.events = crate::agent::events::EventSender::new(tx);
        let router = Arc::clone(&ctx.router);
        let frontend = tokio::spawn(async move {
            loop {
                if let Ok(AgentEvent::QuestionsAsked {
                    request_id,
                    questions,
                }) = rx.recv().await
                {
                    router.deliver_answers(
                        request_id,
                        vec![
                            QuestionAnswer::Picked(0),
                            QuestionAnswer::Wrote("both".into()),
                        ],
                    );
                    return questions;
                }
            }
        });
        let out = tool
            .run(
                json!({
                    "questions": [
                        {"question": "DB?", "options": ["SQLite", "Postgres"]},
                        {"question": "Tests?", "options": ["unit", "e2e"]},
                    ],
                    "context": "A cache for a web app with many writers.",
                }),
                &ctx,
            )
            .await;
        assert!(!out.is_error, "{}", out.content);
        let shown = frontend.await.unwrap();
        assert_eq!(shown[0].options, ["Postgres", "SQLite"]);
        assert!(shown[0].note.as_deref().unwrap().contains("many writers"));
        assert_eq!(shown[1].options, ["unit", "e2e"]);
        assert!(
            out.content
                .contains("Q1: DB?\nA1: Postgres (the recommended option)"),
            "{}",
            out.content
        );
        assert!(
            out.content
                .contains("Q2: Tests?\nA2: in their own words: \"both\""),
            "{}",
            out.content
        );
        let asked = fred.payloads.lock().unwrap().join("\n");
        assert!(
            asked.contains("many writers") && asked.contains("recommend"),
            "{asked}"
        );
    }

    #[tokio::test]
    async fn a_cancelled_turn_withdraws_the_questions() {
        let tool = AskTool::new(None);
        let (tx, mut rx) = tokio::sync::broadcast::channel(64);
        let mut ctx = ctx();
        ctx.events = crate::agent::events::EventSender::new(tx);
        let cancel = ctx.cancel.clone();
        let watcher = tokio::spawn(async move {
            let mut asked = None;
            while let Ok(ev) = rx.recv().await {
                match ev {
                    AgentEvent::QuestionsAsked { request_id, .. } => {
                        asked = Some(request_id);
                        cancel.cancel();
                    }
                    AgentEvent::QuestionsWithdrawn { request_id } => {
                        return asked == Some(request_id);
                    }
                    _ => {}
                }
            }
            false
        });
        let out = tool
            .run(json!({"questions": ["Go? [yes | no]"]}), &ctx)
            .await;
        assert!(out.is_error);
        assert!(watcher.await.unwrap(), "the frontend is told to close them");
    }
}
