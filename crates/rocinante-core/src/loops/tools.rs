//! What ashford can do about loops. Talking with the user, he starts, lists
//! and stops them; keeping a loop, he can only end his own.

use std::sync::{Arc, Weak};

use async_trait::async_trait;
use serde_json::{Value, json};

use super::request::{self, Request, Source};
use super::{LoopManager, Trigger};
use crate::config::ASHFORD;
use crate::tools::{Tool, ToolCtx, ToolKind, ToolOutput};

const GONE: &str = "the session is ending";

pub(super) fn for_keeper(loops: &Weak<LoopManager>) -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(ListLoops(Weak::clone(loops))),
        Arc::new(StartLoop(Weak::clone(loops))),
        Arc::new(StartListener(Weak::clone(loops))),
        Arc::new(StopLoop(Weak::clone(loops))),
    ]
}

pub(super) fn for_loop(loops: &Weak<LoopManager>, id: u32) -> Vec<Arc<dyn Tool>> {
    vec![Arc::new(EndLoop(Weak::clone(loops), id))]
}

fn text(args: &Value, key: &str) -> String {
    args.get(key)
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string()
}

struct ListLoops(Weak<LoopManager>);

#[async_trait]
impl Tool for ListLoops {
    fn name(&self) -> &'static str {
        "list_loops"
    }
    fn description(&self) -> &'static str {
        "List the active loops: number, when each runs, what it does, how its last run went."
    }
    fn schema(&self) -> Value {
        json!({ "type": "object", "properties": {} })
    }
    fn kind(&self) -> ToolKind {
        ToolKind::ReadOnly
    }
    fn describe_call(&self, _args: &Value) -> String {
        "list_loops".into()
    }
    async fn run(&self, _args: Value, _ctx: &ToolCtx) -> ToolOutput {
        match self.0.upgrade() {
            Some(loops) => ToolOutput::ok(loops.list()),
            None => ToolOutput::error(GONE),
        }
    }
}

/// Starting a loop does nothing by itself: every command and edit it makes
/// later goes through the permission mode. So it is a read-only call, unlike
/// [`StartListener`], which runs a command.
struct StartLoop(Weak<LoopManager>);

#[async_trait]
impl Tool for StartLoop {
    fn name(&self) -> &'static str {
        "start_loop"
    }
    fn description(&self) -> &'static str {
        "Start a loop in the background. Give `task`, and either `every` (repeat it) or `port` (do it for each message arriving on that local port)."
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "task": { "type": "string", "description": "What to do each time, complete: the loop can't see this conversation" },
                "every": { "type": "string", "description": "Interval such as 30s, 5m, 1h" },
                "port": { "type": "integer", "description": "Local port to listen on, instead of `every`" }
            },
            "required": ["task"]
        })
    }
    fn kind(&self) -> ToolKind {
        ToolKind::ReadOnly
    }
    fn describe_call(&self, args: &Value) -> String {
        let when = match args.get("port").and_then(Value::as_u64) {
            Some(port) => format!("port {port}"),
            None => format!("every {}", text(args, "every")),
        };
        format!("start_loop: {when} — {}", text(args, "task"))
    }
    async fn run(&self, args: Value, _ctx: &ToolCtx) -> ToolOutput {
        let Some(loops) = self.0.upgrade() else {
            return ToolOutput::error(GONE);
        };
        let task = text(&args, "task");
        // A model may write the port as text.
        let port = args.get("port").and_then(|p| {
            p.as_u64()
                .map(|n| n.to_string())
                .or_else(|| p.as_str().map(|s| s.trim().to_string()))
                .filter(|p| !p.is_empty() && p != "0")
        });
        let every = text(&args, "every");
        // Read like the user's own words, limits included.
        let asked = match (&port, every.is_empty()) {
            (Some(port), _) => format!("listen on port {port}"),
            (None, false) => format!("every {} {task}", every.trim_start_matches("every ")),
            (None, true) => {
                return ToolOutput::error("give `every` (such as \"5m\") or `port`");
            }
        };
        let trigger = match request::read(&asked, &loops.around()) {
            Request::Every { every, .. } => Trigger::Every(every),
            Request::Listen { source, .. } => Trigger::Listen(source),
            Request::Say(why) => return ToolOutput::error(why),
            _ => return ToolOutput::error("`every` must be an interval such as 30s, 5m or 1h"),
        };
        started(&loops, loops.start(trigger, &task, loops.keeper_read()))
    }
}

struct StartListener(Weak<LoopManager>);

#[async_trait]
impl Tool for StartListener {
    fn name(&self) -> &'static str {
        "start_listener"
    }
    fn description(&self) -> &'static str {
        "Start a loop that runs `command` in the background and does `task` for each line it prints. The command prints a line when something happens; if it ends, it is started again."
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": { "type": "string", "description": "Shell command, e.g. tail -n 0 -F app.log" },
                "task": { "type": "string", "description": "What to do with what it prints, complete: the loop can't see this conversation" }
            },
            "required": ["command", "task"]
        })
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Execute
    }
    fn describe_call(&self, args: &Value) -> String {
        format!(
            "start_listener: {} — {}",
            text(args, "command"),
            text(args, "task")
        )
    }
    async fn run(&self, args: Value, _ctx: &ToolCtx) -> ToolOutput {
        let Some(loops) = self.0.upgrade() else {
            return ToolOutput::error(GONE);
        };
        let command = text(&args, "command");
        if command.is_empty() {
            return ToolOutput::error("`command` is empty");
        }
        if let Some(program) = super::missing_program(&command) {
            return ToolOutput::error(format!(
                "`{program}` isn't installed on this machine. Use another command, or tell the user to install it."
            ));
        }
        started(
            &loops,
            loops.start(
                Trigger::Listen(Source::Command(command)),
                &text(&args, "task"),
                loops.keeper_read(),
            ),
        )
    }
}

fn started(loops: &LoopManager, id: Result<u32, String>) -> ToolOutput {
    match id {
        Ok(id) => ToolOutput::ok(format!(
            "Loop {id} runs in the background now: {}. Tell the user its number and what it does, in one line.",
            loops.line(id).unwrap_or_default()
        )),
        Err(why) => ToolOutput::error(why),
    }
}

struct StopLoop(Weak<LoopManager>);

#[async_trait]
impl Tool for StopLoop {
    fn name(&self) -> &'static str {
        "stop_loop"
    }
    fn description(&self) -> &'static str {
        "Stop loops for good, by number: \"2\", \"1, 3\", or \"all\"."
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "loops": { "type": "string", "description": "\"2\", \"1, 3\", or \"all\"" }
            },
            "required": ["loops"]
        })
    }
    fn kind(&self) -> ToolKind {
        ToolKind::ReadOnly
    }
    fn describe_call(&self, args: &Value) -> String {
        format!("stop_loop: {}", which(args))
    }
    async fn run(&self, args: Value, _ctx: &ToolCtx) -> ToolOutput {
        let Some(loops) = self.0.upgrade() else {
            return ToolOutput::error(GONE);
        };
        match request::read_control(&format!("stop {}", which(&args))) {
            Some(Request::Stop(which)) => ToolOutput::ok(loops.stop(&which)),
            _ => ToolOutput::error("`loops` must be numbers such as \"2\" or \"1, 3\", or \"all\""),
        }
    }
}

/// `loops` as text, a number, or a list of numbers.
fn which(args: &Value) -> String {
    match args.get("loops") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(ids)) => ids
            .iter()
            .map(|v| v.to_string().replace('"', ""))
            .collect::<Vec<_>>()
            .join(" "),
        Some(v) => v.to_string(),
        None => String::new(),
    }
}

/// A loop ending itself: "until the build passes".
struct EndLoop(Weak<LoopManager>, u32);

#[async_trait]
impl Tool for EndLoop {
    fn name(&self) -> &'static str {
        "end_loop"
    }
    fn description(&self) -> &'static str {
        "End this loop for good. Only when the user said when it should stop, and that has happened."
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "reason": { "type": "string", "description": "What happened, in a few words" }
            },
            "required": ["reason"]
        })
    }
    fn kind(&self) -> ToolKind {
        ToolKind::ReadOnly
    }
    fn describe_call(&self, args: &Value) -> String {
        format!("end_loop: {}", text(args, "reason"))
    }
    async fn run(&self, args: Value, _ctx: &ToolCtx) -> ToolOutput {
        let Some(loops) = self.0.upgrade() else {
            return ToolOutput::error(GONE);
        };
        loops.finish(self.1, &text(&args, "reason"));
        ToolOutput::ok(format!(
            "{ASHFORD}: this loop ends after this run. Now give your last report."
        ))
    }
}
