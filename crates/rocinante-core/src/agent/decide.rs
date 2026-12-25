//! The `decide` tool: sends questions of any mix of types (multiple choice,
//! pick several, true/false, yes/no, a number, a short answer) to `fred`,
//! the crew's decider, as numbered payloads of at most `[decisions]
//! batch_size` questions (16 by default), and checks every answer against
//! the form its question asked for. An answer that doesn't fit is asked
//! again once; one that still doesn't comes back as "no decision", so a
//! small decision model can never slip an invented option into the result.
//!
//! The model is `fred`'s: `[decisions] model` when set, else the session's.
//! A call's `model` (the user named one) overrides it; the `/submodel` pin
//! beats both, as it does for every subagent.
//!
//! A decision model (a local decision GGUF, run in-process, or a System One
//! API such as hosted jev) is asked directly, in TypeSafe's System One
//! form: each question becomes a choice, score or yes/no question, and the
//! answer comes back with how sure the model was. See [`crate::systemone`].

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Map, Value, json};

use super::subagent::{NO_REPORT, TaskTool};
use crate::config::{Config, FRED};
use crate::provider_factory;
use crate::systemone::{AskError, Backend, WireKind, WireQuestion};
use crate::tools::{Tool, ToolCtx, ToolKind, ToolOutput};

/// Questions per payload unless `[decisions] batch_size` says otherwise:
/// the sweet spot where small decision models still answer every line.
pub const DEFAULT_BATCH: usize = 16;

/// The form an answer must take.
#[derive(Debug, Clone, PartialEq)]
pub enum Kind {
    /// Exactly one of the options.
    Choice(Vec<String>),
    /// One or more of the options.
    Multi(Vec<String>),
    /// One level of a scale: the options, lowest first.
    Score(Vec<String>),
    TrueFalse,
    YesNo,
    /// A number, within the bounds when given.
    Number {
        min: Option<f64>,
        max: Option<f64>,
    },
    /// A short free answer.
    Text,
}

impl Kind {
    /// What the payload's Answer line asks for, and what a report says was
    /// expected.
    fn expects(&self) -> String {
        match self {
            Kind::Choice(o) => format!("exactly one of: {}", o.join(" | ")),
            Kind::Multi(o) => format!(
                "one or more of: {} (separate them with commas)",
                o.join(" | ")
            ),
            Kind::Score(l) => format!("exactly one of: {} (lowest to highest)", l.join(" | ")),
            Kind::TrueFalse => "true or false".into(),
            Kind::YesNo => "yes or no".into(),
            Kind::Number { min, max } => match (min, max) {
                (Some(lo), Some(hi)) => format!("a number from {lo} to {hi}"),
                (Some(lo), None) => format!("a number, at least {lo}"),
                (None, Some(hi)) => format!("a number, at most {hi}"),
                (None, None) => "a number".into(),
            },
            Kind::Text => "a short answer, in a few words".into(),
        }
    }
}

/// A question and the form of its answer.
#[derive(Debug, Clone, PartialEq)]
pub struct Question {
    pub text: String,
    pub kind: Kind,
}

/// What came back for one question.
#[derive(Debug, Clone, PartialEq)]
pub enum Answer {
    /// An answer of the right form (options as the question spelled them),
    /// with the reason given, if any.
    Decided { value: String, why: Option<String> },
    /// A line for this question whose answer doesn't fit.
    Invalid { said: String },
    /// No line for this question.
    Missing,
}

pub struct DecideTool {
    task: Arc<TaskTool>,
    config: Arc<Config>,
}

impl DecideTool {
    pub fn new(task: Arc<TaskTool>, config: Arc<Config>) -> Self {
        Self { task, config }
    }

    /// Questions per payload for a run on `on`: the configured size for the
    /// configured decision model, the default for any other.
    fn batch_size(&self, on: &str, call_model: Option<&str>) -> usize {
        let d = &self.config.decisions;
        let configured = match d.model.as_deref().map(str::trim) {
            Some(model) if !model.is_empty() => on == model,
            _ => call_model.is_none(),
        };
        let size = if configured { d.batch_size } else { None };
        size.filter(|n| *n > 0).unwrap_or(DEFAULT_BATCH)
    }

    /// fred, on a chat model, answers every question: payloads of `size`,
    /// and what didn't fit asked again once. Also what each question's first
    /// answer that didn't fit said. Err when fred failed outright.
    async fn ask_fred(
        &self,
        on: &str,
        size: usize,
        questions: &[Question],
        context: Option<&str>,
        model: Option<&str>,
        ctx: &ToolCtx,
    ) -> Result<(Vec<Answer>, Vec<Option<String>>), String> {
        let mut answers = vec![Answer::Missing; questions.len()];
        let mut first_said: Vec<Option<String>> = vec![None; questions.len()];
        let mut open: Vec<usize> = (0..questions.len()).collect();
        for retry in [false, true] {
            let mut still_open = Vec::new();
            for chunk in open.chunks(size) {
                let batch: Vec<&Question> = chunk.iter().map(|&i| &questions[i]).collect();
                let mut call = json!({
                    "agent": FRED,
                    "prompt": batch_prompt(context, &batch, retry),
                });
                if let Some(m) = model {
                    call["model"] = json!(m);
                }
                let mut out = self.task.run(call, ctx).await;
                // Saying nothing answers nothing: those are asked again.
                if out.is_error && out.content == NO_REPORT {
                    out = ToolOutput::ok("");
                }
                if out.is_error {
                    return Err(format!("fred could not decide on `{on}`: {}", out.content));
                }
                for (&i, answer) in chunk.iter().zip(read_answers(&out.content, &batch)) {
                    if let Answer::Invalid { said } = &answer
                        && first_said[i].is_none()
                    {
                        first_said[i] = Some(said.clone());
                    }
                    if !matches!(answer, Answer::Decided { .. }) {
                        still_open.push(i);
                    }
                    answers[i] = answer;
                }
            }
            open = still_open;
            if open.is_empty() {
                break;
            }
        }
        Ok((answers, first_said))
    }

    /// fred's pick for each question, on the configured decision model (or
    /// the session's), as data: None where fred gave no answer of the right
    /// form. Err when fred can't decide at all (not aboard, the model is
    /// missing or failed).
    pub async fn picks(
        &self,
        questions: &[Question],
        context: Option<&str>,
        ctx: &ToolCtx,
    ) -> Result<Vec<Option<Pick>>, String> {
        if !self.config.agents.contains_key(FRED) {
            return Err("fred is not aboard (the built-in crew is off)".into());
        }
        let on = self.task.planned_model(FRED, None);
        let size = self.batch_size(&on, None);
        match Backend::find(&self.config, &on).await {
            Ok(Some(backend)) => {
                let (verdicts, _) = verdicts_with(&backend, size, questions, context)
                    .await
                    .map_err(|e| format!("{} could not decide: {e}", backend.label()))?;
                return Ok(verdicts
                    .into_iter()
                    .map(|v| match v {
                        Verdict::Decided {
                            value,
                            detail,
                            unsure,
                        } => Some(Pick {
                            value,
                            note: (!detail.is_empty()).then_some(detail),
                            unsure,
                        }),
                        Verdict::Undecided(_) => None,
                    })
                    .collect());
            }
            Ok(None) => {}
            Err(e) => return Err(format!("model `{on}` is not available for decisions: {e}")),
        }
        let (answers, _) = self
            .ask_fred(&on, size, questions, context, None, ctx)
            .await?;
        Ok(answers
            .into_iter()
            .map(|a| match a {
                Answer::Decided { value, why } => Some(Pick {
                    value,
                    note: why,
                    unsure: false,
                }),
                _ => None,
            })
            .collect())
    }
}

/// fred's answer to one question, as data (see [`DecideTool::picks`]).
#[derive(Debug, Clone, PartialEq)]
pub struct Pick {
    /// The answer, spelled as the question's options spell it.
    pub value: String,
    /// fred's reason, or how sure a decision model was.
    pub note: Option<String>,
    /// A decision model was unsure.
    pub unsure: bool,
}

#[async_trait]
impl Tool for DecideTool {
    fn name(&self) -> &'static str {
        "decide"
    }
    fn description(&self) -> &'static str {
        "Have fred, the crew's decider, make decisions: send EVERY open question in ONE call, of any mix of types. The tool splits them into payloads the decision model can handle and checks each answer; a native decision model also says how sure it was. fred cannot see this conversation: put the facts he needs in `context`."
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "questions": {
                    "type": "array",
                    "description": "Every decision to make.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "question": { "type": "string" },
                            "type": {
                                "type": "string",
                                "enum": ["choice", "multi", "score", "true_false", "yes_no", "number", "text"],
                                "description": "choice = one option, multi = one or more options, score = one level of a scale (options = the levels, lowest first); options needed for all three. Default: choice when options are given."
                            },
                            "options": { "type": "array", "items": { "type": "string" } },
                            "min": { "type": "number", "description": "number only" },
                            "max": { "type": "number", "description": "number only" }
                        },
                        "required": ["question"]
                    }
                },
                "context": { "type": "string", "description": "Facts fred needs to decide well." },
                "model": { "type": "string", "description": "ONLY when the user names a model for these decisions. Leave it out otherwise: the configured decision model is used." }
            },
            "required": ["questions"]
        })
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Spawn
    }
    fn describe_call(&self, args: &Value) -> String {
        let count = args
            .get("questions")
            .and_then(|q| parse_questions(q).ok())
            .map_or(0, |q| q.len());
        let what = match count {
            1 => "1 question".to_string(),
            n => format!("{n} questions"),
        };
        match model_arg(args) {
            Some(model) => format!("decide[{FRED} @ {model}]: {what}"),
            None => format!("decide[{FRED}]: {what}"),
        }
    }

    async fn run(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let questions = match args.get("questions").map(parse_questions) {
            Some(Ok(q)) => q,
            Some(Err(e)) => return ToolOutput::error(e),
            None => {
                return ToolOutput::error(
                    "missing `questions`: pass a list like [{\"question\": \"Deploy now?\", \"type\": \"yes_no\"}]",
                );
            }
        };
        let context = args
            .get("context")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|c| !c.is_empty());
        let model = model_arg(&args);
        if !self.config.agents.contains_key(FRED) {
            return ToolOutput::error(
                "fred is not aboard (the built-in crew is off), so there is no decider: decide yourself and say so",
            );
        }
        let on = self.task.planned_model(FRED, model);
        let size = self.batch_size(&on, model);
        // A decision model answers directly; a chat model runs fred.
        match Backend::find(&self.config, &on).await {
            Ok(Some(backend)) => {
                return decide_with(&backend, size, &questions, context)
                    .await
                    .unwrap_or_else(|e| {
                        ToolOutput::error(format!(
                            "{} could not decide: {e}{}",
                            backend.label(),
                            config_hint(&self.config, model)
                        ))
                    });
            }
            Ok(None) => {}
            Err(e) => {
                return ToolOutput::error(format!(
                    "model `{on}` is not available for decisions: {e}{}",
                    config_hint(&self.config, model)
                ));
            }
        }
        // A model the user named must exist: falling back to the configured
        // one would answer with a model they didn't ask for.
        if let Some(m) = model
            && let Err(e) = provider_factory::resolve(&self.config, m)
        {
            return ToolOutput::error(format!("model `{m}` is not available for decisions: {e}"));
        }

        let (answers, first_said) = match self
            .ask_fred(&on, size, &questions, context, model, ctx)
            .await
        {
            Ok(got) => got,
            Err(e) => {
                return ToolOutput::error(format!("{e}{}", config_hint(&self.config, model)));
            }
        };
        let head = match questions.len().div_ceil(size) {
            1 => format!("fred decided on {on}:"),
            n => format!(
                "fred decided on {on} ({} questions in {n} payloads of at most {size}):",
                questions.len()
            ),
        };
        ToolOutput::ok(report(&head, &questions, &answers, &first_said))
    }
}

// ------------------------------------------------- decision models

/// Below this a decision model's confidence is reported as low (choice and
/// score: TypeSafe's confidence; yes/no: |2p − 1|).
const UNSURE: f64 = 0.3;

const TEXT_WHY: &str = "a decision model answers choice, multi, score, true_false and yes_no \
     questions, not free text: ask a chat model (name one in `model`)";
const NUMBER_WHY: &str = "a decision model cannot give any number: give whole-number `min` and \
     `max` at most 9 apart (it then picks one), or ask a chat model (name one in `model`)";

/// How a question is asked of a decision model: the System One questions
/// it becomes (several for a multi: one yes/no per option).
fn wire_kinds(q: &Question) -> Result<Vec<(String, WireKind)>, &'static str> {
    let one = |kind| Ok(vec![(q.text.clone(), kind)]);
    match &q.kind {
        Kind::Choice(options) => one(WireKind::Choice(options.clone())),
        Kind::Score(levels) => one(WireKind::Score(levels.clone())),
        Kind::TrueFalse | Kind::YesNo => one(WireKind::Noul(None)),
        // System One has no pick-several: one yes/no per option, each saying
        // what true and false mean for that option.
        Kind::Multi(options) => Ok(options
            .iter()
            .map(|o| {
                (
                    format!("{}\nDoes this option apply: {o}", q.text),
                    WireKind::Noul(Some((
                        format!("{o} applies"),
                        format!("{o} does not apply"),
                    ))),
                )
            })
            .collect()),
        Kind::Number { .. } => match number_levels(&q.kind) {
            Some(levels) => one(WireKind::Score(levels)),
            None => Err(NUMBER_WHY),
        },
        Kind::Text => Err(TEXT_WHY),
    }
}

/// A whole-number range of 2 to 10 values as the levels of a scale.
fn number_levels(kind: &Kind) -> Option<Vec<String>> {
    let Kind::Number {
        min: Some(lo),
        max: Some(hi),
    } = kind
    else {
        return None;
    };
    let whole = |x: f64| x.fract() == 0.0 && x.abs() < 1e9;
    if !whole(*lo) || !whole(*hi) || !(1.0..=9.0).contains(&(hi - lo)) {
        return None;
    }
    Some(
        ((*lo as i64)..=(*hi as i64))
            .map(|n| n.to_string())
            .collect(),
    )
}

/// What a decision model said about one question.
#[derive(Debug, Clone, PartialEq)]
enum Verdict {
    Decided {
        value: String,
        /// How sure: "confidence 0.82", "P(yes) 0.91", per-option odds.
        detail: String,
        unsure: bool,
    },
    Undecided(String),
}

/// Ask `backend` every question, `size` System One questions per payload.
/// Err when no payload got an answer.
async fn decide_with(
    backend: &Backend,
    size: usize,
    questions: &[Question],
    context: Option<&str>,
) -> Result<ToolOutput, String> {
    let (verdicts, wire_len) = verdicts_with(backend, size, questions, context).await?;
    let payloads = wire_len.div_ceil(size);
    let head = match payloads {
        0 | 1 => format!("{} decided:", backend.label()),
        n => format!(
            "{} decided ({wire_len} questions in {n} payloads of at most {size}):",
            backend.label(),
        ),
    };
    Ok(ToolOutput::ok(model_report(&head, questions, &verdicts)))
}

/// What `backend` said about each question, and how many System One
/// questions they became. Err when no payload got an answer.
async fn verdicts_with(
    backend: &Backend,
    size: usize,
    questions: &[Question],
    context: Option<&str>,
) -> Result<(Vec<Verdict>, usize), String> {
    let mut wire: Vec<WireQuestion> = Vec::new();
    let mut plans: Vec<Result<std::ops::Range<usize>, &'static str>> = Vec::new();
    for q in questions {
        match wire_kinds(q) {
            Ok(kinds) => {
                let start = wire.len();
                for (instructions, kind) in kinds {
                    wire.push(WireQuestion {
                        id: format!("q{:03}", wire.len() + 1),
                        kind,
                        instructions,
                    });
                }
                plans.push(Ok(start..wire.len()));
            }
            Err(why) => plans.push(Err(why)),
        }
    }
    let state = context.unwrap_or("");
    let mut got: Vec<Result<Value, String>> = Vec::with_capacity(wire.len());
    let mut failed = 0;
    let mut first_error: Option<AskError> = None;
    for chunk in wire.chunks(size) {
        match backend.ask(state, chunk).await {
            Ok(response) => {
                for q in chunk {
                    got.push(
                        response
                            .get("answers")
                            .and_then(|a| a.get(&q.id))
                            .cloned()
                            .ok_or_else(|| "no answer came back for it".to_string()),
                    );
                }
            }
            Err(e) => {
                let why = match &e {
                    AskError::Rejected(m) => format!("the model refused it: {m}"),
                    AskError::Failed(m) => format!("the model failed: {m}"),
                };
                got.extend(chunk.iter().map(|_| Err(why.clone())));
                failed += 1;
                first_error.get_or_insert(e);
            }
        }
    }
    let payloads = wire.len().div_ceil(size);
    if payloads > 0 && failed == payloads {
        return Err(first_error.map(|e| e.to_string()).unwrap_or_default());
    }
    let verdicts: Vec<Verdict> = questions
        .iter()
        .zip(&plans)
        .map(|(q, plan)| match plan {
            Ok(range) => verdict(&q.kind, &got[range.clone()]),
            Err(why) => Verdict::Undecided((*why).to_string()),
        })
        .collect();
    Ok((verdicts, wire.len()))
}

/// Read the System One answers to one question.
fn verdict(kind: &Kind, got: &[Result<Value, String>]) -> Verdict {
    if let Some(Err(why)) = got.iter().find(|g| g.is_err()) {
        return Verdict::Undecided(why.clone());
    }
    let answers: Vec<&Value> = got.iter().filter_map(|g| g.as_ref().ok()).collect();
    let num = |a: &Value, k: &str| a.get(k).and_then(Value::as_f64).filter(|x| x.is_finite());
    let odd = || Verdict::Undecided("the model's answer was not one it may give".into());
    let Some(first) = answers.first() else {
        return odd();
    };
    let confidence = num(first, "confidence");
    let sure = |c: Option<f64>| c.is_some_and(|c| c >= UNSURE);
    let conf_text = |c: Option<f64>| c.map(|c| format!("confidence {c:.2}"));
    match kind {
        Kind::Choice(options) => {
            let Some(choice) = first.get("choice").and_then(Value::as_str) else {
                return odd();
            };
            let Some(option) = options.iter().find(|o| *o == choice) else {
                return odd();
            };
            Verdict::Decided {
                value: option.clone(),
                detail: conf_text(confidence).unwrap_or_default(),
                unsure: !sure(confidence),
            }
        }
        Kind::Score(_) | Kind::Number { .. } => {
            let levels = match kind {
                Kind::Score(l) => l.clone(),
                _ => number_levels(kind).unwrap_or_default(),
            };
            let Some(score) = num(first, "score") else {
                return odd();
            };
            if levels.is_empty() {
                return odd();
            }
            let at = (score.round().max(0.0) as usize).min(levels.len() - 1);
            let mut detail = format!("{score:.1} on a scale of 0–{}", levels.len() - 1);
            if let Some(c) = conf_text(confidence) {
                detail.push_str(&format!(", {c}"));
            }
            Verdict::Decided {
                value: levels[at].clone(),
                detail,
                unsure: !sure(confidence),
            }
        }
        Kind::TrueFalse | Kind::YesNo => {
            let Some(p) = num(first, "noul") else {
                return odd();
            };
            let (yes, no) = if matches!(kind, Kind::YesNo) {
                ("yes", "no")
            } else {
                ("true", "false")
            };
            Verdict::Decided {
                value: if p >= 0.5 { yes } else { no }.to_string(),
                detail: format!("P({yes}) {p:.2}"),
                unsure: (2.0 * p - 1.0).abs() < UNSURE,
            }
        }
        Kind::Multi(options) => {
            let ps: Option<Vec<f64>> = answers.iter().map(|a| num(a, "noul")).collect();
            let Some(ps) = ps.filter(|ps| ps.len() == options.len()) else {
                return odd();
            };
            let mut picked: Vec<&str> = options
                .iter()
                .zip(&ps)
                .filter(|(_, p)| **p >= 0.5)
                .map(|(o, _)| o.as_str())
                .collect();
            // One or more: when none passes, the likeliest, flagged.
            let none_passed = picked.is_empty();
            if none_passed {
                let best = ps
                    .iter()
                    .enumerate()
                    .max_by(|a, b| a.1.total_cmp(b.1))
                    .map_or(0, |(i, _)| i);
                picked.push(&options[best]);
            }
            Verdict::Decided {
                value: picked.join(", "),
                detail: options
                    .iter()
                    .zip(&ps)
                    .map(|(o, p)| format!("{o} {p:.2}"))
                    .collect::<Vec<_>>()
                    .join(", "),
                unsure: none_passed || ps.iter().any(|p| (2.0 * p - 1.0).abs() < UNSURE),
            }
        }
        Kind::Text => Verdict::Undecided(TEXT_WHY.into()),
    }
}

/// The tool result for a decision model: one line per question, with how
/// sure the model was.
fn model_report(head: &str, questions: &[Question], verdicts: &[Verdict]) -> String {
    let mut out = format!("{head}\n");
    let (mut unsure_lines, mut undecided) = (0, 0);
    for (i, (q, v)) in questions.iter().zip(verdicts).enumerate() {
        let line = match v {
            Verdict::Decided {
                value,
                detail,
                unsure,
            } => {
                let mut line = value.clone();
                if !detail.is_empty() {
                    line.push_str(&format!(" ({detail})"));
                }
                if *unsure {
                    unsure_lines += 1;
                    line.push_str(" — LOW CONFIDENCE");
                }
                line
            }
            Verdict::Undecided(why) => {
                undecided += 1;
                format!("NO DECISION: {why}")
            }
        };
        out.push_str(&format!("{}. {} → {line}\n", i + 1, q.text));
    }
    if unsure_lines > 0 {
        out.push_str(
            "\nLOW CONFIDENCE means the model was unsure: tell the user, and give its odds.",
        );
    }
    if undecided > 0 {
        out.push_str(
            "\nTell the user which questions have NO DECISION. Do not decide them yourself.",
        );
    }
    out
}

fn model_arg(args: &Value) -> Option<&str> {
    args.get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|m| !m.is_empty())
}

/// Where to look when the configured decision model fails.
fn config_hint(config: &Config, call_model: Option<&str>) -> &'static str {
    if call_model.is_none() && config.decisions.model.is_some() {
        " (the model comes from `[decisions] model` in the config)"
    } else {
        ""
    }
}

/// Read `questions` leniently: objects with `question`, `type` and
/// `options`, or strings like `Deploy now? [yes | no]`; options as a list
/// or as one string split on `|`, `/` or `,`. A list sent as a JSON string
/// is unpacked.
pub fn parse_questions(value: &Value) -> Result<Vec<Question>, String> {
    if let Some(s) = value.as_str()
        && let Ok(inner) = serde_json::from_str::<Value>(s)
        && inner.is_array()
    {
        return parse_questions(&inner);
    }
    let Some(items) = value.as_array() else {
        return Err(
            "`questions` must be a list of {\"question\", \"type\", \"options\"} objects".into(),
        );
    };
    if items.is_empty() {
        return Err("`questions` is empty: send at least one question".into());
    }
    items
        .iter()
        .enumerate()
        .map(|(i, item)| parse_question(i + 1, item))
        .collect()
}

fn parse_question(n: usize, item: &Value) -> Result<Question, String> {
    let empty = Map::new();
    let (text, options, obj) = match item {
        Value::String(s) => {
            let (text, options) = split_inline(s);
            (text, options, &empty)
        }
        Value::Object(o) => {
            let text = ["question", "text", "q"]
                .iter()
                .find_map(|k| o.get(*k).and_then(Value::as_str))
                .unwrap_or("")
                .trim()
                .to_string();
            let options = ["options", "choices"]
                .iter()
                .find_map(|k| o.get(*k))
                .map(options_of)
                .unwrap_or_default();
            (text, options, o)
        }
        _ => (String::new(), Vec::new(), &empty),
    };
    if text.is_empty() {
        return Err(format!("question {n} has no text"));
    }
    let mut seen = std::collections::HashSet::new();
    let options: Vec<String> = options
        .into_iter()
        .filter(|o| seen.insert(o.to_lowercase()))
        .collect();
    let named = ["type", "kind"]
        .iter()
        .find_map(|k| obj.get(*k).and_then(Value::as_str));
    let kind = match named.map(kind_name) {
        Some(Some(kind)) => kind,
        Some(None) => {
            return Err(format!(
                "question {n} (\"{text}\") has an unknown type `{}`: use choice, multi, score, true_false, yes_no, number or text",
                named.unwrap_or_default()
            ));
        }
        None if !options.is_empty() => "choice",
        None => {
            return Err(format!(
                "question {n} (\"{text}\") needs options or a type (true_false, yes_no, number, text)"
            ));
        }
    };
    let needs_options = |kind: fn(Vec<String>) -> Kind| {
        if options.len() < 2 {
            Err(format!(
                "question {n} (\"{text}\") needs at least two options, e.g. [\"red\", \"blue\"]"
            ))
        } else {
            Ok(kind(options.clone()))
        }
    };
    let kind = match kind {
        "choice" => needs_options(Kind::Choice)?,
        "multi" => needs_options(Kind::Multi)?,
        // A scale given as levels; given as bounds (or not at all), it is a
        // number.
        "score" if !options.is_empty() => needs_options(Kind::Score)?,
        "true_false" => Kind::TrueFalse,
        "yes_no" => Kind::YesNo,
        "number" | "score" => {
            let bound = |k: &str| obj.get(k).and_then(Value::as_f64);
            let (min, max) = (bound("min"), bound("max"));
            if let (Some(lo), Some(hi)) = (min, max)
                && lo > hi
            {
                return Err(format!(
                    "question {n} (\"{text}\") has min {lo} above max {hi}"
                ));
            }
            Kind::Number { min, max }
        }
        _ => Kind::Text,
    };
    Ok(Question { text, kind })
}

/// A type as a model might spell it → its canonical name.
fn kind_name(name: &str) -> Option<&'static str> {
    let key: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_lowercase();
    Some(match key.as_str() {
        "choice" | "multiplechoice" | "mc" | "single" | "singlechoice" | "select" | "pickone" => {
            "choice"
        }
        "multi" | "multiselect" | "multiplechoices" | "multiple" | "checkbox" | "checkboxes"
        | "several" | "pickmany" => "multi",
        "truefalse" | "tf" | "boolean" | "bool" => "true_false",
        "yesno" | "yn" => "yes_no",
        "score" | "scale" | "rating" | "level" | "levels" | "likert" => "score",
        "number" | "numeric" | "integer" | "int" | "float" | "decimal" => "number",
        "text" | "short" | "shortanswer" | "open" | "free" | "freetext" | "string" => "text",
        _ => return None,
    })
}

pub(crate) fn options_of(value: &Value) -> Vec<String> {
    let raw: Vec<String> = match value {
        Value::Array(a) => a
            .iter()
            .filter_map(|v| match v {
                Value::String(s) => Some(s.clone()),
                Value::Number(n) => Some(n.to_string()),
                Value::Bool(b) => Some(b.to_string()),
                _ => None,
            })
            .collect(),
        Value::String(s) => split_options(s),
        _ => Vec::new(),
    };
    raw.into_iter()
        .map(|o| o.trim().to_string())
        .filter(|o| !o.is_empty())
        .collect()
}

fn split_options(s: &str) -> Vec<String> {
    let sep = ['|', '/', ',']
        .into_iter()
        .find(|c| s.contains(*c))
        .unwrap_or('|');
    s.split(sep).map(|o| o.trim().to_string()).collect()
}

/// `Deploy now? [yes | no]` (or `(yes/no)`) → the question and its options.
pub(crate) fn split_inline(s: &str) -> (String, Vec<String>) {
    let s = s.trim();
    for (open, close) in [('[', ']'), ('(', ')')] {
        if s.ends_with(close)
            && let Some(at) = s.rfind(open)
        {
            let options = split_options(&s[at + 1..s.len() - 1]);
            return (s[..at].trim().to_string(), options);
        }
    }
    (s.to_string(), Vec::new())
}

/// One payload for fred: the background, the numbered questions each with
/// its Answer line, and the exact reply form.
pub fn batch_prompt(context: Option<&str>, questions: &[&Question], retry: bool) -> String {
    let mut p = String::new();
    if retry {
        p.push_str(
            "Your last answers to these did not fit their Answer line. Answer again, \
             in exactly the form each Answer line asks for.\n\n",
        );
    } else {
        p.push_str(
            "Decide each question below. Answer each in the form its Answer line asks for.\n\n",
        );
    }
    if let Some(c) = context {
        p.push_str("Background:\n");
        p.push_str(c);
        p.push_str("\n\n");
    }
    for (i, q) in questions.iter().enumerate() {
        p.push_str(&format!(
            "{}. {}\n   Answer: {}\n",
            i + 1,
            q.text,
            q.kind.expects()
        ));
    }
    p.push_str(&format!(
        "\nReply with exactly {} line{}, one per question, in this form, and nothing else:\n",
        questions.len(),
        if questions.len() == 1 { "" } else { "s" }
    ));
    for i in 1..=questions.len().min(2) {
        p.push_str(&format!("{i}: <answer> - <why, in a few words>\n"));
    }
    p
}

/// Match each question to its line in `reply` (`1: yes - because …`,
/// `**2.** No`, `3) af-south`), by number. A lone question also accepts a
/// bare answer.
pub fn read_answers(reply: &str, questions: &[&Question]) -> Vec<Answer> {
    let mut answers = vec![Answer::Missing; questions.len()];
    let mut numbered = false;
    for line in reply.lines() {
        let Some((n, rest)) = numbered_line(line) else {
            continue;
        };
        numbered = true;
        let Some(slot) = n.checked_sub(1).and_then(|i| answers.get_mut(i)) else {
            continue;
        };
        if !matches!(slot, Answer::Missing) {
            continue; // the first line for a number counts
        }
        *slot = judge(rest, &questions[n - 1].kind);
    }
    if !numbered
        && questions.len() == 1
        && let Some(line) = reply.lines().map(str::trim).find(|l| !l.is_empty())
    {
        answers[0] = judge(line, &questions[0].kind);
    }
    answers
}

/// `  **1.** yes` → (1, "yes"): a line that starts with a question number.
fn numbered_line(line: &str) -> Option<(usize, &str)> {
    let mut s = line.trim_start_matches(|c: char| c.is_whitespace() || "-*#>`".contains(c));
    for word in ["question", "q"] {
        if s.len() >= word.len() && s[..word.len()].eq_ignore_ascii_case(word) {
            s = s[word.len()..].trim_start();
        }
    }
    let digits = s.chars().take_while(char::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    let n: usize = s[..digits].parse().ok()?;
    let rest = s[digits..].trim_start_matches('*');
    let sep = rest.chars().next()?;
    if !":.)=-".contains(sep) {
        return None;
    }
    Some((n, rest[sep.len_utf8()..].trim()))
}

/// Decide whether `said` answers a question of this kind.
fn judge(said: &str, kind: &Kind) -> Answer {
    let invalid = || Answer::Invalid {
        said: said.trim().chars().take(80).collect(),
    };
    let cleaned = strip_open(said);
    let found = match kind {
        Kind::Choice(options) => leading_option(cleaned, options),
        Kind::TrueFalse => leading_option(cleaned, &["true".into(), "false".into()]),
        Kind::YesNo => leading_option(cleaned, &["yes".into(), "no".into()]),
        Kind::Score(levels) => leading_option(cleaned, levels),
        Kind::Multi(options) => {
            let (answer, why) = split_why(cleaned);
            pick_several(answer, options).map(|v| (v, why))
        }
        Kind::Number { min, max } => leading_number(cleaned)
            .filter(|(_, n, _)| min.is_none_or(|lo| *n >= lo) && max.is_none_or(|hi| *n <= hi))
            .map(|(v, _, why)| (v, why)),
        Kind::Text => {
            let (answer, why) = split_why(cleaned);
            let answer = strip_close(answer);
            (!answer.is_empty()).then(|| (answer.chars().take(200).collect(), why))
        }
    };
    match found {
        Some((value, why)) => Answer::Decided {
            value,
            why: why.filter(|w| !w.is_empty()),
        },
        None => invalid(),
    }
}

/// Markdown, quotes and brackets a model puts before an answer.
fn strip_open(s: &str) -> &str {
    s.trim()
        .trim_start_matches(|c: char| c.is_whitespace() || "*`\"'[(<".contains(c))
}

/// … and after it.
fn strip_close(s: &str) -> &str {
    s.trim()
        .trim_end_matches(|c: char| c.is_whitespace() || "*`\"'])>.".contains(c))
}

/// The reason after an answer: leading separators and markdown dropped.
fn reason(s: &str) -> Option<String> {
    let why = s
        .trim_start_matches(|c: char| c.is_whitespace() || "*`\"'])>-—–:,.;".contains(c))
        .trim_end();
    (!why.is_empty()).then(|| why.to_string())
}

/// `a, b - why` → ("a, b", Some("why")): the reason follows a spaced dash.
fn split_why(s: &str) -> (&str, Option<String>) {
    let cut = [" - ", " — ", " – "]
        .iter()
        .filter_map(|sep| s.find(sep).map(|at| (at, sep.len())))
        .min_by_key(|(at, _)| *at);
    match cut {
        Some((at, len)) => (&s[..at], reason(&s[at + len..])),
        None => (s, None),
    }
}

/// The option `s` starts with (the longest, if several do, and only as a
/// whole word), followed by the reason.
fn leading_option(s: &str, options: &[String]) -> Option<(String, Option<String>)> {
    let lower = s.to_lowercase();
    let option = options
        .iter()
        .filter(|o| {
            let o = o.to_lowercase();
            lower.starts_with(&o)
                && lower[o.len()..]
                    .chars()
                    .next()
                    .is_none_or(|c| !c.is_alphanumeric())
        })
        .max_by_key(|o| o.len())?;
    Some((option.clone(), reason(s.get(option.len()..).unwrap_or(""))))
}

/// `lint, test and bench` → "lint, test, bench": every item must be an
/// option (one named "salt and pepper" stays whole).
fn pick_several(answer: &str, options: &[String]) -> Option<String> {
    let option_for = |item: &str| {
        let item = strip_close(strip_open(item));
        options.iter().find(|o| o.eq_ignore_ascii_case(item))
    };
    let mut picked: Vec<&String> = Vec::new();
    for part in answer.split([',', ';', '|', '/', '&']) {
        if strip_close(strip_open(part)).is_empty() {
            continue;
        }
        let found: Vec<&String> = match option_for(part) {
            Some(option) => vec![option],
            None => part
                .split(" and ")
                .filter(|i| !strip_close(strip_open(i)).is_empty())
                .map(option_for)
                .collect::<Option<_>>()?,
        };
        for option in found {
            if !picked.contains(&option) {
                picked.push(option);
            }
        }
    }
    (!picked.is_empty()).then(|| {
        picked
            .iter()
            .map(|o| o.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    })
}

/// `3.5 - why` → ("3.5", 3.5, Some("why")).
fn leading_number(s: &str) -> Option<(String, f64, Option<String>)> {
    let len = s
        .char_indices()
        .take_while(|(i, c)| c.is_ascii_digit() || *c == '.' || (*i == 0 && "+-".contains(*c)))
        .count();
    let token = s[..len].trim_end_matches('.');
    let n: f64 = token.parse().ok()?;
    n.is_finite()
        .then(|| (token.to_string(), n, reason(&s[token.len()..])))
}

/// The tool result: one line per question, the decision or why there is
/// none.
fn report(
    head: &str,
    questions: &[Question],
    answers: &[Answer],
    first_said: &[Option<String>],
) -> String {
    let mut out = format!("{head}\n");
    let mut undecided = 0;
    for (i, (q, a)) in questions.iter().zip(answers).enumerate() {
        let line = match a {
            Answer::Decided { value, why: None } => value.clone(),
            Answer::Decided {
                value,
                why: Some(why),
            } => format!("{value} ({why})"),
            Answer::Invalid { said } => {
                undecided += 1;
                let first = first_said[i].as_deref().unwrap_or(said);
                let answered = if first == said {
                    format!("answered \"{said}\" twice")
                } else {
                    format!("answered \"{first}\", then \"{said}\"")
                };
                format!("NO DECISION: {answered}; expected {}", q.kind.expects())
            }
            Answer::Missing => {
                undecided += 1;
                format!(
                    "NO DECISION: no answer, twice; expected {}",
                    q.kind.expects()
                )
            }
        };
        out.push_str(&format!("{}. {} → {line}\n", i + 1, q.text));
    }
    if undecided > 0 {
        out.push_str(
            "\nTell the user which questions have NO DECISION. Do not decide them yourself.",
        );
    }
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::agent::events::{EventSender, ReplyRouter};
    use crate::permissions::PermissionEngine;
    use async_trait::async_trait;
    use rocinante_providers::{
        Capabilities, ChatDelta, ChatRequest, ChatStream, Message, Provider, ProviderError, Role,
        StopReason, ToolSchema,
    };
    use std::collections::VecDeque;
    use std::sync::Mutex;

    /// Answers with the next scripted reply and keeps each payload it got.
    pub(crate) struct Scripted {
        replies: Mutex<VecDeque<&'static str>>,
        pub(crate) payloads: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl Provider for Scripted {
        fn id(&self) -> &str {
            "mock"
        }
        fn caps(&self) -> Capabilities {
            Capabilities {
                native_tools: true,
                structured_output: false,
                is_local: false,
            }
        }
        async fn chat(&self, req: ChatRequest) -> Result<ChatStream, ProviderError> {
            let payload = req
                .messages
                .iter()
                .rev()
                .find(|m| m.role == Role::User)
                .map(|m| m.content.clone())
                .unwrap_or_default();
            self.payloads.lock().unwrap().push(payload);
            let reply = self.replies.lock().unwrap().pop_front().unwrap_or("");
            Ok(Box::pin(futures::stream::iter(vec![
                Ok(ChatDelta::Text(reply.to_string())),
                Ok(ChatDelta::Done(StopReason::EndTurn)),
            ])))
        }
        fn count_tokens(&self, _m: &[Message], _t: &[ToolSchema]) -> usize {
            1
        }
    }

    /// The `decide` tool on a crew whose fred answers with `replies`, under
    /// this user config.
    pub(crate) fn fred_answering(
        user_config: &str,
        replies: &[&'static str],
    ) -> (DecideTool, Arc<Scripted>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("config.toml");
        std::fs::write(&user, user_config).unwrap();
        let config = Arc::new(
            crate::config::load_from(&user, std::path::Path::new("/nonexistent/p.toml")).unwrap(),
        );
        let provider = Arc::new(Scripted {
            replies: Mutex::new(replies.iter().copied().collect()),
            payloads: Mutex::new(Vec::new()),
        });
        let crew = crate::crew::CrewManager::on_provider(
            Arc::clone(&config),
            Arc::clone(&provider) as Arc<dyn Provider>,
        );
        let task = TaskTool::new(
            Arc::clone(&config),
            Arc::new(PermissionEngine::from_config(&Default::default())),
            None,
            Arc::new(std::sync::Mutex::new("mock".into())),
            Arc::new(std::sync::Mutex::new(None)),
        )
        .with_crew(crew);
        (DecideTool::new(Arc::new(task), config), provider, dir)
    }

    pub(crate) fn ctx() -> ToolCtx {
        let (tx, _) = tokio::sync::broadcast::channel(1024);
        ToolCtx {
            cwd: std::env::temp_dir(),
            events: EventSender::new(tx),
            cancel: tokio_util::sync::CancellationToken::new(),
            depth: 0,
            router: Arc::new(ReplyRouter::default()),
            lsp: None,
            mode: crate::config::Mode::Normal,
            seen: Default::default(),
            write_gate: None,
        }
    }

    #[tokio::test]
    async fn questions_go_out_in_payloads_and_bad_answers_are_asked_again() {
        let (decide, fred, _dir) = fred_answering(
            "[decisions]\nbatch_size = 2\n",
            &[
                "1: yes - tests pass\n2: purple",
                "1: 4 - enough",
                "1: us - closer",
            ],
        );
        let out = decide
            .run(
                json!({
                    "questions": [
                        {"question": "Ship?", "type": "yes_no"},
                        {"question": "Region?", "options": ["eu", "us"]},
                        {"question": "Replicas?", "type": "number", "min": 1, "max": 8},
                    ],
                    "context": "Tests pass; users are in the US."
                }),
                &ctx(),
            )
            .await;
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(
            out.content,
            "fred decided on mock (3 questions in 2 payloads of at most 2):\n\
             1. Ship? → yes (tests pass)\n\
             2. Region? → us (closer)\n\
             3. Replicas? → 4 (enough)\n"
        );
        let payloads = fred.payloads.lock().unwrap().clone();
        assert_eq!(payloads.len(), 3);
        assert!(payloads[0].contains("1. Ship?") && payloads[0].contains("2. Region?"));
        assert!(payloads[0].contains("Background:\nTests pass; users are in the US."));
        assert!(!payloads[0].contains("Replicas"), "two per payload");
        assert!(payloads[1].contains("1. Replicas?\n   Answer: a number from 1 to 8"));
        assert!(
            payloads[2].starts_with("Your last answers")
                || payloads[2].contains("Your last answers")
        );
        assert!(payloads[2].contains("1. Region?") && !payloads[2].contains("Ship?"));
    }

    #[tokio::test]
    async fn sixteen_go_in_one_payload_by_default_and_undecided_ones_are_named() {
        let (decide, fred, _dir) = fred_answering("", &["", ""]);
        let questions: Vec<Value> = (1..=16)
            .map(|i| json!({"question": format!("Q{i}?"), "type": "yes_no"}))
            .collect();
        let out = decide.run(json!({ "questions": questions }), &ctx()).await;
        assert!(!out.is_error, "{}", out.content);
        // fred is nudged once after each empty reply; count the payloads.
        let payloads = fred.payloads.lock().unwrap().clone();
        let sent: Vec<&String> = payloads.iter().filter(|p| p.contains("Answer:")).collect();
        assert_eq!(sent.len(), 2, "one payload, one retry");
        assert!(sent[0].contains("16. Q16?") && sent[1].contains("16. Q16?"));
        assert!(out.content.starts_with("fred decided on mock:\n"));
        assert!(
            out.content
                .contains("16. Q16? → NO DECISION: no answer, twice; expected yes or no")
        );
        assert!(out.content.contains("Do not decide them yourself"));
    }

    #[test]
    fn the_batch_size_is_the_decision_models() {
        let (kev, _, _d1) = fred_answering(
            "[decisions]\nmodel = \"local/kev-4b\"\nbatch_size = 32\n",
            &[],
        );
        assert_eq!(kev.batch_size("local/kev-4b", None), 32);
        assert_eq!(kev.batch_size("local/kev-4b", Some("local/kev-4b")), 32);
        assert_eq!(
            kev.batch_size("julia-1", Some("julia-1")),
            DEFAULT_BATCH,
            "another model"
        );
        assert_eq!(
            kev.batch_size("glm", None),
            DEFAULT_BATCH,
            "a /submodel pin"
        );
        // No decision model: the size is for whatever fred runs on.
        let (main, _, _d2) = fred_answering("[decisions]\nbatch_size = 20\n", &[]);
        assert_eq!(main.batch_size("mock", None), 20);
        assert_eq!(main.batch_size("julia-1", Some("julia-1")), DEFAULT_BATCH);
        let (zero, _, _d3) = fred_answering("[decisions]\nbatch_size = 0\n", &[]);
        assert_eq!(zero.batch_size("mock", None), DEFAULT_BATCH);
        let (plain, _, _d4) = fred_answering("", &[]);
        assert_eq!(plain.batch_size("mock", None), 16);
    }

    #[tokio::test]
    async fn a_model_the_user_names_must_exist() {
        // A third-party decision service whose key isn't set.
        let (decide, fred, _dir) = fred_answering(
            "[providers.jev]\ntype = \"openai\"\nbase_url = \"https://jev.invalid/v1\"\napi_key_env = \"ROCINANTE_TEST_NO_SUCH_KEY\"\n",
            &[],
        );
        let out = decide
            .run(
                json!({"questions": [{"question": "Ship?", "type": "yes_no"}], "model": "jev/decider"}),
                &ctx(),
            )
            .await;
        assert!(out.is_error);
        assert!(
            out.content
                .contains("model `jev/decider` is not available for decisions"),
            "{}",
            out.content
        );
        assert!(fred.payloads.lock().unwrap().is_empty(), "nothing sent");
    }

    #[tokio::test]
    async fn without_the_crew_there_is_no_decider() {
        let (decide, _fred, _dir) = fred_answering("[defaults]\nbuiltin_agents = false\n", &[]);
        let out = decide
            .run(
                json!({"questions": [{"question": "Ship?", "type": "yes_no"}]}),
                &ctx(),
            )
            .await;
        assert!(
            out.is_error && out.content.contains("fred is not aboard"),
            "{}",
            out.content
        );
    }

    fn q(text: &str, kind: Kind) -> Question {
        Question {
            text: text.into(),
            kind,
        }
    }

    fn opts(o: &[&str]) -> Vec<String> {
        o.iter().map(|o| o.to_string()).collect()
    }

    fn decided(value: &str, why: Option<&str>) -> Answer {
        Answer::Decided {
            value: value.into(),
            why: why.map(String::from),
        }
    }

    fn invalid(said: &str) -> Answer {
        Answer::Invalid { said: said.into() }
    }

    #[test]
    fn questions_of_every_type_are_read_leniently() {
        let parsed = parse_questions(&json!([
            {"question": "Deploy now?", "options": ["yes", "no"]},
            {"text": "Which region?", "type": "multiple choice", "choices": "eu-west | us-east"},
            {"question": "Which checks?", "type": "multi_select", "options": ["lint", "test", "bench"]},
            {"question": "The API is backward compatible.", "type": "True/False"},
            {"question": "Ship on Friday?", "type": "yes_no"},
            {"question": "Replicas?", "type": "integer", "min": 1, "max": 10},
            {"question": "Release name?", "type": "short answer"},
            "Retry the job? [yes / no]",
        ]))
        .unwrap();
        assert_eq!(
            parsed,
            vec![
                q("Deploy now?", Kind::Choice(opts(&["yes", "no"]))),
                q("Which region?", Kind::Choice(opts(&["eu-west", "us-east"]))),
                q(
                    "Which checks?",
                    Kind::Multi(opts(&["lint", "test", "bench"]))
                ),
                q("The API is backward compatible.", Kind::TrueFalse),
                q("Ship on Friday?", Kind::YesNo),
                q(
                    "Replicas?",
                    Kind::Number {
                        min: Some(1.0),
                        max: Some(10.0)
                    }
                ),
                q("Release name?", Kind::Text),
                q("Retry the job?", Kind::Choice(opts(&["yes", "no"]))),
            ]
        );
        // A list sent as a JSON string, as small models sometimes do.
        let s = json!("[{\"question\": \"Ship?\", \"type\": \"yes_no\"}]");
        assert_eq!(parse_questions(&s).unwrap(), vec![q("Ship?", Kind::YesNo)]);
    }

    #[test]
    fn a_question_needs_text_and_a_form() {
        let err = |v: Value| parse_questions(&v).unwrap_err();
        assert!(err(json!([{"question": "Ship?", "options": ["yes"]}])).contains("two options"));
        assert!(
            err(json!([{"question": "Ship?", "options": ["Yes", "yes"]}])).contains("two options"),
            "duplicates count once"
        );
        assert!(err(json!([{"question": "Which?", "type": "multi"}])).contains("two options"));
        assert!(err(json!([{"question": "Ship?"}])).contains("needs options or a type"));
        assert!(
            err(json!([{"question": "Ship?", "type": "vibes"}])).contains("unknown type `vibes`")
        );
        assert!(
            err(json!([{"question": "N?", "type": "number", "min": 5, "max": 1}]))
                .contains("min 5 above max 1")
        );
        assert!(err(json!([{"question": " ", "type": "text"}])).contains("no text"));
        assert!(err(json!([])).contains("empty"));
    }

    #[test]
    fn each_question_says_what_form_its_answer_takes() {
        let qs = [
            q("Deploy now?", Kind::YesNo),
            q("Region?", Kind::Choice(opts(&["eu", "us"]))),
            q("Checks?", Kind::Multi(opts(&["lint", "test"]))),
            q("Compatible.", Kind::TrueFalse),
            q(
                "Replicas?",
                Kind::Number {
                    min: Some(1.0),
                    max: Some(10.0),
                },
            ),
            q("Name?", Kind::Text),
        ];
        let refs: Vec<&Question> = qs.iter().collect();
        let p = batch_prompt(Some("Tests pass."), &refs, false);
        assert!(p.contains("Background:\nTests pass."));
        for line in [
            "1. Deploy now?\n   Answer: yes or no\n",
            "2. Region?\n   Answer: exactly one of: eu | us\n",
            "3. Checks?\n   Answer: one or more of: lint | test (separate them with commas)\n",
            "4. Compatible.\n   Answer: true or false\n",
            "5. Replicas?\n   Answer: a number from 1 to 10\n",
            "6. Name?\n   Answer: a short answer, in a few words\n",
            "Reply with exactly 6 lines",
            "1: <answer> - <why, in a few words>",
        ] {
            assert!(p.contains(line), "missing {line:?} in\n{p}");
        }
        let again = batch_prompt(None, &refs[..1], true);
        assert!(again.starts_with("Your last answers"));
        assert!(again.contains("exactly 1 line, one per question"));
        assert!(!again.contains("Background"));
    }

    #[test]
    fn answers_of_every_type_are_checked() {
        let qs = [
            q("Deploy now?", Kind::YesNo),
            q(
                "Region?",
                Kind::Choice(opts(&["us", "us-east", "af-south"])),
            ),
            q("Checks?", Kind::Multi(opts(&["lint", "test", "bench"]))),
            q("Compatible.", Kind::TrueFalse),
            q(
                "Replicas?",
                Kind::Number {
                    min: Some(1.0),
                    max: Some(10.0),
                },
            ),
            q("Name?", Kind::Text),
            q("Retry?", Kind::YesNo),
            q(
                "Budget?",
                Kind::Number {
                    min: None,
                    max: Some(100.0),
                },
            ),
            q("Size?", Kind::Choice(opts(&["small", "large"]))),
        ];
        let refs: Vec<&Question> = qs.iter().collect();
        let reply = "Here you go:\n\
                     1: Yes - tests pass and it is off-peak\n\
                     **2.** us-east — closest to the users\n\
                     3) lint, test and bench - all cheap\n\
                     4: FALSE.\n\
                     5: 3 - enough for the load\n\
                     6: \"Blue Falcon\" - short and memorable\n\
                     7: maybe\n\
                     8: 250\n";
        assert_eq!(
            read_answers(reply, &refs),
            vec![
                decided("yes", Some("tests pass and it is off-peak")),
                decided("us-east", Some("closest to the users")),
                decided("lint, test, bench", Some("all cheap")),
                decided("false", None),
                decided("3", Some("enough for the load")),
                decided("Blue Falcon", Some("short and memorable")),
                invalid("maybe"),
                invalid("250"),
                Answer::Missing,
            ]
        );
    }

    #[test]
    fn an_answer_must_be_whole_options() {
        let ship = [q("Ship?", Kind::Choice(opts(&["no", "yes"])))];
        let refs: Vec<&Question> = ship.iter().collect();
        // "not yet" starts with "no" but not with the whole word.
        assert_eq!(read_answers("1: not yet", &refs), vec![invalid("not yet")]);
        assert_eq!(read_answers("1: \"no\".", &refs), vec![decided("no", None)]);
        assert_eq!(
            read_answers("Question 1: YES", &refs),
            vec![decided("yes", None)]
        );
        let checks = [q("Checks?", Kind::Multi(opts(&["lint", "test"])))];
        let refs: Vec<&Question> = checks.iter().collect();
        assert_eq!(
            read_answers("1: lint, fuzz", &refs),
            vec![invalid("lint, fuzz")]
        );
        assert_eq!(
            read_answers("1: test, Test", &refs),
            vec![decided("test", None)]
        );
        let food = [q(
            "Toppings?",
            Kind::Multi(opts(&["salt and pepper", "lime", "chili"])),
        )];
        let refs: Vec<&Question> = food.iter().collect();
        assert_eq!(
            read_answers("1: salt and pepper and lime", &refs),
            vec![invalid("salt and pepper and lime")],
            "ambiguous without commas"
        );
        assert_eq!(
            read_answers("1: salt and pepper, lime and chili", &refs),
            vec![decided("salt and pepper, lime, chili", None)]
        );
        let n = [q(
            "N?",
            Kind::Number {
                min: None,
                max: None,
            },
        )];
        let refs: Vec<&Question> = n.iter().collect();
        assert_eq!(
            read_answers("1: about five", &refs),
            vec![invalid("about five")]
        );
        assert_eq!(read_answers("1: -2.5.", &refs), vec![decided("-2.5", None)]);
    }

    #[test]
    fn a_lone_question_takes_a_bare_answer_and_the_first_line_counts() {
        let qs = [q("Ship?", Kind::YesNo)];
        let refs: Vec<&Question> = qs.iter().collect();
        assert_eq!(
            read_answers("\nno - too risky\n", &refs),
            vec![decided("no", Some("too risky"))]
        );
        assert_eq!(
            read_answers("1: yes\n1: no", &refs),
            vec![decided("yes", None)]
        );
        // Numbers past the payload are ignored.
        assert_eq!(read_answers("2: yes", &refs), vec![Answer::Missing]);
    }

    #[test]
    fn the_report_names_what_was_not_decided() {
        let qs = [
            q("Ship?", Kind::YesNo),
            q("Region?", Kind::Choice(opts(&["eu", "us"]))),
            q(
                "Replicas?",
                Kind::Number {
                    min: Some(1.0),
                    max: Some(3.0),
                },
            ),
        ];
        let answers = [
            decided("yes", Some("tests pass")),
            invalid("both"),
            Answer::Missing,
        ];
        let first = [None, Some("either".to_string()), None];
        let r = report("fred decided on local/kev-4b:", &qs, &answers, &first);
        assert!(r.starts_with("fred decided on local/kev-4b:\n"));
        assert!(r.contains("1. Ship? → yes (tests pass)\n"));
        assert!(r.contains(
            "2. Region? → NO DECISION: answered \"either\", then \"both\"; expected exactly one of: eu | us"
        ));
        assert!(r.contains(
            "3. Replicas? → NO DECISION: no answer, twice; expected a number from 1 to 3"
        ));
        assert!(r.contains("Do not decide them yourself"));
        let fine = report("h", &qs[..1], &answers[..1], &first[..1]);
        assert!(!fine.contains("NO DECISION"));
    }

    // ------------------------------------------- decision models (System One)

    #[derive(Clone, Copy, PartialEq)]
    enum Mock {
        Answer,
        /// 429 on the first request, then answers.
        BusyOnce,
        /// 401 on every request.
        Refuse,
        /// Google's Gemini Decisions API: answers only `POST
        /// /v1beta/decisions` with its key in `x-goog-api-key`.
        Gemini,
        /// Ollama: `/api/show` says clef is a decision model (any other is
        /// a chat model), and `/v1/systemone` answers.
        Ollama,
    }

    /// A System One server that answers every question the same way and
    /// keeps each request body: choice → the first option by name; score → 1.4 at
    /// confidence 0.2; noul → by the instructions.
    async fn spawn_systemone(mode: Mock) -> (String, Arc<Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let bodies: Arc<Mutex<Vec<String>>> = Arc::default();
        let kept = Arc::clone(&bodies);
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let kept = Arc::clone(&kept);
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 8192];
                    let head_end = loop {
                        let n = sock.read(&mut tmp).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break at + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..head_end]).to_lowercase();
                    let length: usize = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .and_then(|v| v.trim().parse().ok())
                        .unwrap_or(0);
                    while buf.len() - head_end < length {
                        let n = sock.read(&mut tmp).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                    }
                    let body = String::from_utf8_lossy(&buf[head_end..]).to_string();
                    let seen = {
                        let mut kept = kept.lock().unwrap();
                        kept.push(body.clone());
                        kept.len()
                    };
                    let gemini_ok = head.starts_with("post /v1beta/decisions ")
                        && head.contains("\r\nx-goog-api-key: ")
                        && !head.contains("\r\nauthorization:");
                    let (status, extra, reply) = match mode {
                        Mock::Ollama if head.starts_with("post /api/show ") => {
                            let caps = if body.contains("clef") {
                                json!(["decision", "vision"])
                            } else {
                                json!(["completion", "tools"])
                            };
                            ("200 OK", "", json!({"capabilities": caps}))
                        }
                        Mock::Ollama if !head.starts_with("post /v1/systemone ") => (
                            "400 Bad Request",
                            "",
                            json!({"error": "clef is a decision model and only supports /v1/systemone"}),
                        ),
                        Mock::Gemini if !gemini_ok => (
                            "404 Not Found",
                            "",
                            json!({"error": {"code": 404, "message": format!("not the Decisions API: {}", head.lines().next().unwrap_or(""))}}),
                        ),
                        Mock::Refuse => (
                            "401 Unauthorized",
                            "",
                            json!({"error": {"message": "invalid key"}}),
                        ),
                        Mock::BusyOnce if seen == 1 => (
                            "429 Too Many Requests",
                            "retry-after: 0\r\n",
                            json!({"error": "busy"}),
                        ),
                        _ => ("200 OK", "", answer_all(&body)),
                    };
                    let reply = reply.to_string();
                    let out = format!(
                        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\n{extra}content-length: {}\r\nconnection: close\r\n\r\n{reply}",
                        reply.len()
                    );
                    let _ = sock.write_all(out.as_bytes()).await;
                });
            }
        });
        (url, bodies)
    }

    fn answer_all(body: &str) -> Value {
        let req: Value = serde_json::from_str(body).unwrap();
        let mut answers = Map::new();
        for (id, q) in req["questions"].as_object().unwrap() {
            let text = q["instructions"].as_str().unwrap();
            let answer = match q["type"].as_str().unwrap() {
                "choice" => {
                    // The first in key order (the map sorts them): "billing".
                    let first = q["criteria"].as_object().unwrap().keys().next().unwrap();
                    json!({"type": "choice", "choice": first, "confidence": 0.9})
                }
                "score" => json!({"type": "score", "score": 1.4, "confidence": 0.2}),
                _ => {
                    let p = if text.ends_with(": b") {
                        0.2
                    } else if text.ends_with(": a")
                        || text.ends_with(": c")
                        || text.contains("Ship")
                    {
                        0.92
                    } else if text.contains("raining") {
                        0.55
                    } else {
                        0.1
                    };
                    json!({"type": "noul", "noul": p})
                }
            };
            answers.insert(id.clone(), answer);
        }
        json!({"answers": answers, "usage": {"input_tokens": 10, "output_tokens": 0}})
    }

    fn on_systemone(url: &str, extra: &str) -> String {
        format!("[providers.openjev]\ntype = \"systemone\"\nbase_url = \"{url}\"\n\n{extra}")
    }

    /// `ask_user`'s recommendations: fred's picks as data, on a decision
    /// model with how sure it was, and on a chat model with fred's reason.
    #[tokio::test]
    async fn picks_come_back_as_data_on_either_kind_of_model() {
        let (url, _bodies) = spawn_systemone(Mock::Answer).await;
        let (decide, _fred, _dir) = fred_answering(
            &on_systemone(&url, "[decisions]\nmodel = \"openjev/jev-latest\"\n"),
            &[],
        );
        let route = Question {
            text: "Route?".into(),
            kind: Kind::Choice(vec!["shipping".into(), "billing".into()]),
        };
        let picks = decide
            .picks(std::slice::from_ref(&route), Some("the ticket"), &ctx())
            .await
            .unwrap();
        assert_eq!(
            picks,
            [Some(Pick {
                value: "billing".into(),
                note: Some("confidence 0.90".into()),
                unsure: false,
            })]
        );

        let (decide, _fred, _dir) = fred_answering("", &["1: shipping - it is a parcel"]);
        let picks = decide.picks(&[route], None, &ctx()).await.unwrap();
        assert_eq!(
            picks,
            [Some(Pick {
                value: "shipping".into(),
                note: Some("it is a parcel".into()),
                unsure: false,
            })]
        );

        let (decide, _fred, _dir) = fred_answering("[defaults]\nbuiltin_agents = false\n", &[]);
        assert!(
            decide.picks(&[], None, &ctx()).await.is_err(),
            "no fred, no picks"
        );
    }

    #[tokio::test]
    async fn a_decision_model_answers_every_type_with_how_sure_it_was() {
        let (url, bodies) = spawn_systemone(Mock::Answer).await;
        let (decide, fred, _dir) = fred_answering(
            &on_systemone(&url, "[decisions]\nmodel = \"openjev/jev-latest\"\n"),
            &[],
        );
        let out = decide
            .run(
                json!({
                    "questions": [
                        {"question": "Route?", "options": ["shipping", "billing"]},
                        {"question": "Ship now?", "type": "yes_no"},
                        {"question": "Is it raining?", "type": "true_false"},
                        {"question": "Urgency?", "type": "score", "options": ["low", "mid", "high"]},
                        {"question": "Which apply?", "type": "multi", "options": ["a", "b", "c"]},
                        {"question": "Replicas?", "type": "number", "min": 1, "max": 3},
                        {"question": "Name it?", "type": "text"},
                        {"question": "How many users?", "type": "number"}
                    ],
                    "context": "the ticket"
                }),
                &ctx(),
            )
            .await;
        assert!(!out.is_error, "{}", out.content);
        let host = url.trim_start_matches("http://");
        assert_eq!(
            out.content,
            format!(
                "jev-latest (System One at {host}) decided:\n\
                 1. Route? → billing (confidence 0.90)\n\
                 2. Ship now? → yes (P(yes) 0.92)\n\
                 3. Is it raining? → true (P(true) 0.55) — LOW CONFIDENCE\n\
                 4. Urgency? → mid (1.4 on a scale of 0–2, confidence 0.20) — LOW CONFIDENCE\n\
                 5. Which apply? → a, c (a 0.92, b 0.20, c 0.92)\n\
                 6. Replicas? → 2 (1.4 on a scale of 0–2, confidence 0.20) — LOW CONFIDENCE\n\
                 7. Name it? → NO DECISION: {TEXT_WHY}\n\
                 8. How many users? → NO DECISION: {NUMBER_WHY}\n\
                 \nLOW CONFIDENCE means the model was unsure: tell the user, and give its odds.\
                 \nTell the user which questions have NO DECISION. Do not decide them yourself."
            )
        );
        assert!(
            fred.payloads.lock().unwrap().is_empty(),
            "no chat model is asked"
        );
        let bodies = bodies.lock().unwrap();
        assert_eq!(
            bodies.len(),
            1,
            "8 questions, 9 System One questions, one payload"
        );
        let body = &bodies[0];
        assert!(
            body.starts_with(r#"{"model":"jev-latest","state":"the ticket","#),
            "{body}"
        );
        // Options go in the order given (a JSON map would sort them).
        assert!(
            body.contains(r#""criteria":{"shipping":null,"billing":null}"#),
            "{body}"
        );
        assert!(body.contains(r#""criteria":["1","2","3"]"#), "{body}");
        assert!(
            body.contains(
                r#""instructions":"Which apply?\nDoes this option apply: b","criteria":{"false":"b does not apply","true":"b applies"}"#
            ),
            "{body}"
        );
    }

    #[tokio::test]
    async fn decision_payloads_keep_to_the_batch_size_and_a_busy_api_is_asked_again() {
        let (url, bodies) = spawn_systemone(Mock::BusyOnce).await;
        let (decide, _fred, _dir) = fred_answering(
            &on_systemone(
                &url,
                "[decisions]\nmodel = \"openjev/jev-latest\"\nbatch_size = 2\n",
            ),
            &[],
        );
        let out = decide
            .run(
                json!({"questions": [
                    {"question": "Ship A?", "type": "yes_no"},
                    {"question": "Ship B?", "type": "yes_no"},
                    {"question": "Ship C?", "type": "yes_no"},
                    {"question": "Which apply?", "type": "multi", "options": ["a", "b"]}
                ]}),
                &ctx(),
            )
            .await;
        assert!(!out.is_error, "{}", out.content);
        assert!(
            out.content
                .contains("decided (5 questions in 3 payloads of at most 2):"),
            "{}",
            out.content
        );
        assert!(
            out.content.contains("4. Which apply? → a (a 0.92, b 0.20)"),
            "{}",
            out.content
        );
        let bodies = bodies.lock().unwrap();
        assert_eq!(bodies.len(), 4, "the 429 is sent again, then 3 payloads");
        assert_eq!(bodies[0], bodies[1]);
        assert!(bodies.iter().all(|b| b.contains(r#""state":"""#)));
    }

    #[tokio::test]
    async fn a_decision_model_the_user_names_wins_and_a_refused_key_is_an_error() {
        let (url, _bodies) = spawn_systemone(Mock::Refuse).await;
        let (decide, fred, _dir) = fred_answering(&on_systemone(&url, ""), &[]);
        let out = decide
            .run(
                json!({"questions": [{"question": "Ship?", "type": "yes_no"}], "model": "openjev/jev-1.16.0"}),
                &ctx(),
            )
            .await;
        assert!(out.is_error);
        assert!(
            out.content.starts_with("jev-1.16.0 (System One at")
                && out
                    .content
                    .contains("could not decide: the API key was refused (401): invalid key"),
            "{}",
            out.content
        );
        assert!(fred.payloads.lock().unwrap().is_empty());
    }

    #[test]
    fn a_number_is_a_scale_only_for_a_small_whole_range() {
        let n = |min, max| Kind::Number { min, max };
        assert_eq!(
            number_levels(&n(Some(1.0), Some(3.0))),
            Some(vec!["1".into(), "2".into(), "3".into()])
        );
        assert_eq!(
            number_levels(&n(Some(0.0), Some(9.0))).map(|l| l.len()),
            Some(10)
        );
        assert_eq!(number_levels(&n(Some(0.0), Some(10.0))), None, "11 levels");
        assert_eq!(number_levels(&n(Some(1.0), Some(1.0))), None, "one level");
        assert_eq!(number_levels(&n(Some(0.5), Some(3.0))), None);
        assert_eq!(number_levels(&n(None, Some(3.0))), None);
    }

    #[test]
    fn a_score_question_has_levels_and_a_rating_without_them_is_a_number() {
        let qs = parse_questions(&json!([
            {"question": "Severity?", "type": "score", "options": ["low", "high"]},
            {"question": "Stars?", "type": "rating", "min": 1, "max": 5},
        ]))
        .unwrap();
        assert_eq!(qs[0].kind, Kind::Score(vec!["low".into(), "high".into()]));
        assert_eq!(
            qs[1].kind,
            Kind::Number {
                min: Some(1.0),
                max: Some(5.0)
            }
        );
        assert_eq!(
            qs[0].kind.expects(),
            "exactly one of: low | high (lowest to highest)"
        );
        assert_eq!(
            judge("high - it is down", &qs[0].kind),
            decided("high", Some("it is down"))
        );
    }

    /// The whole path on a real decision GGUF, in-process. Runs when
    /// `RCN_TEST_DECISION_GGUF` names one (Julia-1, kev, …).
    #[cfg(feature = "llama")]
    #[tokio::test]
    async fn a_local_decision_gguf_decides_in_process() {
        let Some(gguf) = std::env::var_os("RCN_TEST_DECISION_GGUF").map(std::path::PathBuf::from)
        else {
            return;
        };
        let dir = gguf.parent().unwrap().display().to_string();
        let stem = gguf.file_stem().unwrap().to_string_lossy().to_string();
        let (decide, fred, _dir) = fred_answering(
            &format!(
                "[defaults]\nlocal_model_dir = \"{dir}\"\n\n[decisions]\nmodel = \"local/{stem}\"\n"
            ),
            &[],
        );
        let out = decide
            .run(
                json!({
                    "questions": [
                        {"question": "Which team should handle this?", "options": ["billing", "shipping", "technical"]},
                        {"question": "How urgent is this?", "type": "score", "options": ["can wait", "this week", "today", "right now"]},
                        {"question": "Is the customer asking for money back?", "type": "yes_no"},
                        {"question": "Which apply?", "type": "multi", "options": ["double charge", "late delivery", "broken item"]}
                    ],
                    "context": "I was charged twice for my order last week and nobody has replied. I want a refund."
                }),
                &ctx(),
            )
            .await;
        eprintln!("{}", out.content);
        crate::provider_factory::release_local_model();
        assert!(!out.is_error, "{}", out.content);
        assert!(
            out.content.contains("decision model, in-process) decided:"),
            "{}",
            out.content
        );
        assert!(!out.content.contains("NO DECISION"), "{}", out.content);
        assert!(out.content.contains("1. Which team should handle this? → "));
        assert!(fred.payloads.lock().unwrap().is_empty());
    }

    /// `ollama/clef:cloud` is what a user writes: Ollama says it is a
    /// decision model, so it is asked on Ollama's System One API (Ollama's
    /// chat refuses it), and a chat model there stays a chat model.
    #[tokio::test]
    async fn a_decision_model_on_ollama_is_asked_on_its_system_one_api() {
        let (url, bodies) = spawn_systemone(Mock::Ollama).await;
        let toml = format!(
            "[providers.ollama]\ntype = \"ollama\"\nbase_url = \"{url}\"\n\n\
             [decisions]\nmodel = \"ollama/clef:cloud\"\n"
        );
        let (decide, fred, dir) = fred_answering(&toml, &[]);
        let out = decide
            .run(
                json!({
                    "questions": [{"question": "Route?", "options": ["shipping", "billing"]}],
                    "context": "the ticket"
                }),
                &ctx(),
            )
            .await;
        assert!(!out.is_error, "{}", out.content);
        let host = url.trim_start_matches("http://");
        assert!(
            out.content
                .starts_with(&format!("clef:cloud (System One at {host}) decided")),
            "{}",
            out.content
        );
        assert!(fred.payloads.lock().unwrap().is_empty());
        let asked = bodies.lock().unwrap().clone();
        assert!(asked.iter().any(|b| b.contains("\"state\":\"the ticket\"")));

        let config = crate::config::load_from(
            &dir.path().join("config.toml"),
            &dir.path().join("none.toml"),
        )
        .unwrap();
        for name in ["clef:cloud", "ollama/clef:cloud"] {
            assert!(
                matches!(
                    Backend::find(&config, name).await,
                    Ok(Some(Backend::Http { .. }))
                ),
                "{name}"
            );
        }
        assert_eq!(Backend::find(&config, "ollama/qwen3:8b").await, Ok(None));
    }

    #[tokio::test]
    async fn gemini_decision_2_answers_on_the_gemini_decisions_api() {
        let (url, bodies) = spawn_systemone(Mock::Gemini).await;
        // PATH stands in for the key: a variable every system sets (not HOME:
        // Windows has none)
        let (decide, fred, _dir) = fred_answering(
            &format!(
                "[providers.gemini]\ntype = \"gemini\"\nbase_url = \"{url}\"\n\
                 api_key_env = \"PATH\"\n\n[decisions]\nmodel = \"gemini/gemini-decision-2\"\n"
            ),
            &[],
        );
        let out = decide
            .run(
                json!({
                    "questions": [
                        {"question": "Route?", "options": ["shipping", "billing"]},
                        {"question": "Ship now?", "type": "yes_no"},
                        {"question": "Which apply?", "type": "multi", "options": ["a", "b"]}
                    ],
                    "context": "the ticket"
                }),
                &ctx(),
            )
            .await;
        assert!(!out.is_error, "{}", out.content);
        assert!(
            out.content
                .starts_with("gemini-decision-2 (Gemini Decisions API) decided"),
            "{}",
            out.content
        );
        assert!(out.content.contains("1. Route? → "), "{}", out.content);
        assert!(!out.content.contains("NO DECISION"), "{}", out.content);
        let bodies = bodies.lock().unwrap();
        assert_eq!(bodies.len(), 1);
        let body: Value = serde_json::from_str(&bodies[0]).unwrap();
        assert_eq!(body["model"], json!("gemini-decision-2"));
        assert_eq!(body["input"], json!("the ticket"));
        assert!(body.get("state").is_none());
        assert_eq!(body["questions"]["q001"]["criteria"]["shipping"], json!(""));
        assert_eq!(
            body["questions"]["q003"]["criteria"]["true_description"],
            json!("a applies")
        );
        assert!(fred.payloads.lock().unwrap().is_empty());
    }

    /// A real decision API: `RCN_TEST_DECISION_URL` (Ollama is
    /// `http://localhost:11434`, Gemini `https://generativelanguage.googleapis.com`),
    /// `RCN_TEST_DECISION_MODEL` (`clef:cloud`, `jev-latest`,
    /// `gemini-decision-2`, …), `RCN_TEST_DECISION_KEY_ENV` when it wants a
    /// key, and `RCN_TEST_DECISION_TYPE` for another provider type than
    /// `systemone` (`gemini`, or `ollama` for a decision model on an Ollama
    /// provider). Four questions
    /// at three per payload: two payloads.
    #[tokio::test]
    async fn a_live_decision_api_decides() {
        let (Ok(url), Ok(model)) = (
            std::env::var("RCN_TEST_DECISION_URL"),
            std::env::var("RCN_TEST_DECISION_MODEL"),
        ) else {
            return;
        };
        let kind = std::env::var("RCN_TEST_DECISION_TYPE").unwrap_or("systemone".into());
        let key = std::env::var("RCN_TEST_DECISION_KEY_ENV")
            .map(|k| format!("api_key_env = \"{k}\"\n"))
            .unwrap_or_default();
        let (decide, fred, _dir) = fred_answering(
            &format!(
                "[providers.live]\ntype = \"{kind}\"\nbase_url = \"{url}\"\n{key}\n\
                 [decisions]\nmodel = \"live/{model}\"\nbatch_size = 3\n"
            ),
            &[],
        );
        let out = decide
            .run(
                json!({
                    "questions": [
                        {"question": "Which team should handle this?", "options": ["billing", "shipping", "technical"]},
                        {"question": "How urgent is this?", "type": "score", "options": ["can wait", "this week", "today", "right now"]},
                        {"question": "Is the customer asking for money back?", "type": "yes_no"},
                        {"question": "Which apply?", "type": "multi", "options": ["double charge", "late delivery", "broken item"]}
                    ],
                    "context": "I was charged twice for my order last week and nobody has replied. I want a refund."
                }),
                &ctx(),
            )
            .await;
        eprintln!("{}", out.content);
        assert!(!out.is_error, "{}", out.content);
        let how = if kind == "gemini" {
            "(Gemini Decisions API)"
        } else {
            "(System One at "
        };
        assert!(out.content.contains(how), "{}", out.content);
        assert!(
            out.content.contains("in 2 payloads of at most 3"),
            "{}",
            out.content
        );
        assert!(!out.content.contains("NO DECISION"), "{}", out.content);
        assert!(out.content.contains("1. Which team should handle this? → "));
        assert!(fred.payloads.lock().unwrap().is_empty());
    }
}
