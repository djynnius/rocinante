//! What a listening loop hears. A port on this machine is opened (or, when
//! a program already serves it, connected to), and each web request, line
//! or connection that arrives is a message. A command's lines are messages,
//! and a command that ends starts again.

use std::collections::{HashSet, VecDeque};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::Child;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;

use super::request::Source;

/// The longest message kept, in characters.
const MAX_MESSAGE: usize = 8_000;
/// The most read of one web request or unbroken line.
const MAX_BYTES: usize = 256 * 1024;
/// Connections served at once.
const MAX_TALKS: usize = 64;
/// Text without a line end counts as a message after this long.
const IDLE: Duration = Duration::from_secs(1);
/// A command that ends sooner is a snapshot (`ls`), not a listener: only
/// lines it didn't say last time count, and it is run ever less often.
const SNAPSHOT: Duration = Duration::from_secs(1);
const FIRST_PAUSE: Duration = Duration::from_millis(if cfg!(test) { 20 } else { 500 });
const MAX_PAUSE: Duration = Duration::from_secs(60);
/// Fruitless tries in a row before the loop ends and says why.
const MAX_FAILURES: u32 = 5;

pub(crate) enum Heard {
    Message(String),
    /// The command said something and ended. It starts again once this is
    /// answered: what it said has been dealt with by then.
    Ended(oneshot::Sender<()>),
    /// How the listening goes, for the user.
    Note(String),
}

/// Listen until the task is dropped; returns only when it can't go on, with
/// the reason.
pub(crate) async fn listen(source: Source, cwd: PathBuf, tx: mpsc::Sender<Heard>) -> String {
    match source {
        Source::Command(command) => run_command(&command, &cwd, &tx).await,
        Source::Port(port) => on_port(port, &tx).await,
    }
}

async fn message(tx: &mpsc::Sender<Heard>, text: &str) -> bool {
    match message_of(text) {
        Some(text) => tx.send(Heard::Message(text)).await.is_ok(),
        None => false,
    }
}

/// The message in a line, if there is one. signal-cli reports typing,
/// receipts and syncs next to messages, all as JSON: only messages count.
fn message_of(line: &str) -> Option<String> {
    let line: String = line
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\t' | '\n'))
        .take(MAX_MESSAGE)
        .collect();
    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    let envelope = line.starts_with('{').then(|| {
        let json: serde_json::Value = serde_json::from_str(line).ok()?;
        json.get("envelope")
            .or_else(|| json.pointer("/params/envelope"))
            .cloned()
    });
    match envelope.flatten() {
        Some(envelope) => signal_message(&envelope),
        None => Some(line.to_string()),
    }
}

fn signal_message(envelope: &serde_json::Value) -> Option<String> {
    let text = |v: &serde_json::Value, key: &str| {
        v.get(key)
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string)
    };
    let number = text(envelope, "sourceNumber").or_else(|| text(envelope, "source"));
    // A note the user wrote to themself from their phone comes as a sync;
    // what they sent to others isn't a message to them.
    let sent = envelope.pointer("/syncMessage/sentMessage").filter(|sent| {
        let to = text(sent, "destinationNumber").or_else(|| text(sent, "destination"));
        to.is_some() && to == number
    });
    let data = envelope
        .get("dataMessage")
        .filter(|d| !d.is_null())
        .or_else(|| envelope.pointer("/editMessage/dataMessage"))
        .or(sent)?;
    let said = text(data, "message");
    let files = data
        .get("attachments")
        .and_then(|a| a.as_array())
        .map_or(0, Vec::len);
    if said.is_none() && files == 0 {
        return None;
    }
    let who = match (text(envelope, "sourceName"), number) {
        (Some(name), Some(number)) => format!("{name} ({number})"),
        (Some(one), None) | (None, Some(one)) => one,
        (None, None) => "someone".into(),
    };
    let group = data
        .get("groupInfo")
        .and_then(|g| text(g, "groupName").or_else(|| text(g, "groupId")))
        .map(|g| format!(" in the group {g}"))
        .unwrap_or_default();
    let mut out = format!(
        "Signal message from {who}{group}: {}",
        said.unwrap_or_default()
    );
    if files > 0 {
        out.push_str(&format!(" [{files} attachment(s)]"));
    }
    Some(out)
}

// ----------------------------------------------------------- commands

/// The command's whole process group, killed when this is dropped: the
/// loop stopped, or the session ended.
struct Running {
    child: Child,
    /// Its process group (Unix), or its own id.
    group: Option<u32>,
}

/// The groups of every running listener: a closed terminal ends Rocinante
/// without dropping anything, and a listener could then run on for days.
static GROUPS: Mutex<Vec<u32>> = Mutex::new(Vec::new());

impl Running {
    fn new(child: Child) -> Self {
        let group = child.id();
        if let Some(group) = group {
            GROUPS.lock().unwrap().push(group);
            end_with_the_session();
        }
        Self { child, group }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Some(group) = self.group {
            // What the command left running in the background goes too, on
            // Unix even when the command itself has ended. (On Windows its
            // id may be another program's by then.)
            if cfg!(unix) || self.child.id().is_some() {
                kill_group(group);
            }
            GROUPS.lock().unwrap().retain(|g| *g != group);
        }
        let _ = self.child.start_kill();
    }
}

#[cfg(unix)]
fn kill_group(group: u32) {
    // SAFETY: a plain signal to a group made with process_group(0).
    unsafe {
        libc::kill(-(group as i32), libc::SIGKILL);
    }
}

/// The command and everything it started.
#[cfg(not(unix))]
fn kill_group(id: u32) {
    let _ = std::process::Command::new("taskkill")
        .args(["/T", "/F", "/PID", &id.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Kill the listeners when a closed terminal or `kill` ends Rocinante, then
/// let the signal do what it would have done.
#[cfg(unix)]
fn end_with_the_session() {
    use tokio::signal::unix::{SignalKind, signal};
    static WATCHING: std::sync::Once = std::sync::Once::new();
    WATCHING.call_once(|| {
        for (kind, number) in [
            (SignalKind::hangup(), libc::SIGHUP),
            (SignalKind::terminate(), libc::SIGTERM),
        ] {
            // Told to ignore it (`nohup`): so do the listeners.
            // SAFETY: only reads the current handler.
            let ignored = unsafe {
                let mut now: libc::sigaction = std::mem::zeroed();
                libc::sigaction(number, std::ptr::null(), &mut now) == 0
                    && now.sa_sigaction == libc::SIG_IGN
            };
            if ignored {
                continue;
            }
            tokio::spawn(async move {
                let Ok(mut heard) = signal(kind) else {
                    return;
                };
                heard.recv().await;
                for group in GROUPS.lock().unwrap().iter() {
                    kill_group(*group);
                }
                // SAFETY: back to the default handler, which ends us.
                unsafe {
                    libc::signal(number, libc::SIG_DFL);
                    libc::raise(number);
                }
            });
        }
    });
}

#[cfg(not(unix))]
fn end_with_the_session() {}

struct Ran {
    /// Lines it said, and how many of them were new messages.
    lines: Vec<String>,
    messages: usize,
    ok: bool,
    /// The end of its error output.
    errors: String,
}

async fn run_command(command: &str, cwd: &Path, tx: &mpsc::Sender<Heard>) -> String {
    let mut pause = FIRST_PAUSE;
    let mut failures = 0;
    let mut known: HashSet<String> = HashSet::new();
    loop {
        let started = Instant::now();
        let ran = match run_once(command, cwd, tx, &known).await {
            Ok(ran) => ran,
            Err(e) => return format!("`{command}` can't be started: {e}"),
        };
        let snapshot = started.elapsed() < SNAPSHOT;
        let fruitless = ran.lines.is_empty() && (snapshot || !ran.ok);
        failures = if fruitless { failures + 1 } else { 0 };
        if failures >= MAX_FAILURES {
            return if ran.errors.is_empty() {
                format!(
                    "`{command}` ends at once without saying anything, so there is nothing to listen to"
                )
            } else {
                format!("`{command}` keeps failing: {}", ran.errors)
            };
        }
        pause = if snapshot || fruitless {
            (pause * 2).min(MAX_PAUSE)
        } else {
            FIRST_PAUSE
        };
        known = if snapshot {
            ran.lines.into_iter().collect()
        } else {
            HashSet::new()
        };
        if ran.messages > 0 {
            let (done, dealt_with) = oneshot::channel();
            if tx.send(Heard::Ended(done)).await.is_err() {
                return "the loop ended".into();
            }
            let _ = dealt_with.await;
        }
        tokio::time::sleep(pause).await;
    }
}

async fn run_once(
    command: &str,
    cwd: &Path,
    tx: &mpsc::Sender<Heard>,
    known: &HashSet<String>,
) -> std::io::Result<Ran> {
    let mut cmd = crate::tools::shell_command(command);
    cmd.env("PATH", crate::toolbox::path_with_toolbox())
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    let mut running = Running::new(cmd.spawn()?);
    let stdout = running.child.stdout.take().expect("piped");
    let stderr = running.child.stderr.take().expect("piped");

    let listen = async {
        let mut lines = Vec::new();
        let mut messages = 0;
        let mut out = BufReader::new(stdout);
        let mut line = Vec::new();
        loop {
            line.clear();
            // Bytes, not `lines()`: one odd byte must not end the listening.
            match (&mut out)
                .take(MAX_BYTES as u64)
                .read_until(b'\n', &mut line)
                .await
            {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let text = String::from_utf8_lossy(&line).trim_end().to_string();
            if text.is_empty() {
                continue;
            }
            if !known.contains(&text) && message(tx, &text).await {
                messages += 1;
            }
            // Enough to recognize a snapshot by.
            if lines.len() < 1_000 {
                lines.push(text);
            }
        }
        (lines, messages)
    };
    let errors = async {
        let mut last: VecDeque<String> = VecDeque::new();
        let mut err = BufReader::new(stderr);
        let mut line = Vec::new();
        loop {
            line.clear();
            match (&mut err)
                .take(MAX_BYTES as u64)
                .read_until(b'\n', &mut line)
                .await
            {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let text: String = String::from_utf8_lossy(&line)
                .trim()
                .chars()
                .filter(|c| !c.is_control())
                .take(300)
                .collect();
            if !text.is_empty() {
                last.push_back(text);
                if last.len() > 3 {
                    last.pop_front();
                }
            }
        }
        Vec::from(last).join(" · ")
    };
    let ((lines, messages), errors) = tokio::join!(listen, errors);
    let status = running.child.wait().await?;
    Ok(Ran {
        lines,
        messages,
        ok: status.success(),
        errors,
    })
}

// ----------------------------------------------------------- a port

async fn on_port(port: u16, tx: &mpsc::Sender<Heard>) -> String {
    // Asked first, not found out by binding: macOS lets a second program
    // open 127.0.0.1 beside one serving every address, and take what was
    // meant for it.
    if let Some(stream) = connect(port).await {
        let _ = tx
            .send(Heard::Note(format!(
                "a program is already running on port {port}, so this loop connected to it and listens to what it sends"
            )))
            .await;
        return from_program(port, stream, tx).await;
    }
    let v4 = match TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await {
        Ok(listener) => listener,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            return format!("port {port} needs administrator rights; pick one above 1023");
        }
        Err(e) => return format!("port {port} can't be opened: {e}"),
    };
    // `localhost` is ::1 to some programs.
    let v6 = TcpListener::bind((Ipv6Addr::LOCALHOST, port)).await.ok();
    let mut talks = JoinSet::new();
    loop {
        let on_v6 = async {
            match &v6 {
                Some(listener) => listener.accept().await,
                None => std::future::pending().await,
            }
        };
        let accepted = tokio::select! {
            a = v4.accept() => a,
            a = on_v6 => a,
        };
        while talks.try_join_next().is_some() {}
        match accepted {
            Ok((stream, _)) if talks.len() < MAX_TALKS => {
                let tx = tx.clone();
                talks.spawn(async move {
                    if !read_stream(stream, &tx, true).await {
                        let _ = tx
                            .send(Heard::Message("a connection that sent nothing".into()))
                            .await;
                    }
                });
            }
            Ok(_) => {}
            // Out of file descriptors, say: don't spin.
            Err(_) => tokio::time::sleep(Duration::from_millis(200)).await,
        }
    }
}

async fn connect(port: u16) -> Option<TcpStream> {
    let hosts: [IpAddr; 2] = [Ipv4Addr::LOCALHOST.into(), Ipv6Addr::LOCALHOST.into()];
    for host in hosts {
        let dial = TcpStream::connect((host, port));
        if let Ok(Ok(stream)) = tokio::time::timeout(Duration::from_millis(500), dial).await {
            return Some(stream);
        }
    }
    None
}

/// Listen to the program that serves `port`, connecting again when it
/// closes. Its port is never opened here, even while it is down: it wants
/// it back.
async fn from_program(port: u16, first: TcpStream, tx: &mpsc::Sender<Heard>) -> String {
    let mut stream = Some(first);
    let mut pause = FIRST_PAUSE;
    let mut heard = false;
    let mut failures = 0;
    loop {
        let said = match stream.take() {
            Some(stream) => read_stream(stream, tx, false).await,
            None => false,
        };
        if said {
            heard = true;
            failures = 0;
            pause = FIRST_PAUSE;
        } else {
            failures += 1;
            pause = (pause * 2).min(MAX_PAUSE);
        }
        if !heard && failures >= MAX_FAILURES {
            return format!(
                "the program on port {port} never sent anything: it may be a web server, which only answers requests. Pick a free port to receive messages on"
            );
        }
        tokio::time::sleep(pause).await;
        stream = connect(port).await;
    }
}

/// Every message `stream` sends, until it closes. A web request (when
/// `serve`) is one message and gets an answer. False when nothing came.
async fn read_stream(mut stream: TcpStream, tx: &mpsc::Sender<Heard>, serve: bool) -> bool {
    let mut held: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut said = false;
    let mut answered_expect = false;
    loop {
        let read = if held.is_empty() {
            Ok(stream.read(&mut chunk).await)
        } else {
            tokio::time::timeout(IDLE, stream.read(&mut chunk)).await
        };
        let done = match read {
            Ok(Ok(0) | Err(_)) => true,
            Ok(Ok(n)) => {
                held.extend_from_slice(&chunk[..n]);
                false
            }
            Err(_) => {
                // No line end, and no more for a while.
                said |= message(tx, &String::from_utf8_lossy(&held)).await;
                held.clear();
                continue;
            }
        };
        if serve && !said {
            match web_request(&held) {
                Web::Whole(request) => {
                    // Answered before the loop works on it: the sender
                    // isn't kept waiting for a model.
                    let _ = stream
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 3\r\nConnection: close\r\n\r\nok\n")
                        .await;
                    let _ = stream.shutdown().await;
                    return message(tx, &request).await;
                }
                Web::Part { expects } if !done && held.len() < MAX_BYTES => {
                    if expects && !answered_expect {
                        answered_expect = true;
                        let _ = stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").await;
                    }
                    continue;
                }
                Web::Part { .. } | Web::No => {}
            }
        }
        while let Some(end) = held.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = held.drain(..=end).collect();
            said |= message(tx, &String::from_utf8_lossy(&line)).await;
        }
        if done || held.len() >= MAX_BYTES {
            said |= message(tx, &String::from_utf8_lossy(&held)).await;
            held.clear();
        }
        if done {
            return said;
        }
    }
}

enum Web {
    No,
    /// A web request, more of it to come.
    Part {
        /// The sender waits for a go-ahead before the body.
        expects: bool,
    },
    Whole(String),
}

/// `POST /hook` and its body, when `bytes` holds a web request.
fn web_request(bytes: &[u8]) -> Web {
    const METHODS: [&[u8]; 7] = [
        b"GET ",
        b"POST ",
        b"PUT ",
        b"PATCH ",
        b"DELETE ",
        b"HEAD ",
        b"OPTIONS ",
    ];
    if bytes.is_empty()
        || !METHODS
            .iter()
            .any(|m| bytes.starts_with(m) || m.starts_with(bytes))
    {
        return Web::No;
    }
    if let Some(end) = bytes.iter().position(|b| *b == b'\n')
        && !String::from_utf8_lossy(&bytes[..end]).contains(" HTTP/")
    {
        return Web::No;
    }
    let Some(head_end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") else {
        return Web::Part { expects: false };
    };
    let head = String::from_utf8_lossy(&bytes[..head_end]);
    let body = &bytes[head_end + 4..];
    let header = |name: &str| {
        head.lines().skip(1).find_map(|l| {
            let (key, value) = l.split_once(':')?;
            key.trim()
                .eq_ignore_ascii_case(name)
                .then(|| value.trim().to_ascii_lowercase())
        })
    };
    let whole = if header("transfer-encoding").is_some_and(|v| v.contains("chunked")) {
        body.ends_with(b"0\r\n\r\n")
    } else {
        let length: usize = header("content-length")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        body.len() >= length.min(MAX_BYTES / 2)
    };
    if !whole {
        return Web::Part {
            expects: header("expect").is_some_and(|v| v.contains("100-continue")),
        };
    }
    let request = head
        .lines()
        .next()
        .and_then(|l| l.rsplit_once(" HTTP/"))
        .map_or("", |(r, _)| r);
    Web::Whole(format!("{request}\n{}", String::from_utf8_lossy(body)))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn next(rx: &mut mpsc::Receiver<Heard>) -> String {
        loop {
            match tokio::time::timeout(Duration::from_secs(20), rx.recv())
                .await
                .expect("something is heard")
                .expect("still listening")
            {
                Heard::Message(m) => return m,
                Heard::Ended(done) => {
                    let _ = done.send(());
                }
                Heard::Note(_) => {}
            }
        }
    }

    fn start(source: Source) -> (mpsc::Receiver<Heard>, tokio::task::JoinHandle<String>) {
        let (tx, rx) = mpsc::channel(64);
        let listener = tokio::spawn(listen(source, std::env::temp_dir(), tx));
        (rx, listener)
    }

    async fn free_port() -> u16 {
        TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    async fn dial(port: u16) -> TcpStream {
        for _ in 0..200 {
            if let Ok(s) = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await {
                return s;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("nothing listens on {port}");
    }

    #[tokio::test]
    async fn a_port_hears_lines_web_requests_and_bare_connections() {
        let port = free_port().await;
        let (mut rx, listener) = start(Source::Port(port));

        let mut line = dial(port).await;
        line.write_all(b"hello there\nand again").await.unwrap();
        assert_eq!(next(&mut rx).await, "hello there");
        assert_eq!(next(&mut rx).await, "and again", "without a line end too");
        drop(line);

        let mut web = dial(port).await;
        web.write_all(b"POST /hook?x=1 HTTP/1.1\r\nHost: localhost\r\nContent-Length: 13\r\n\r\n")
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        web.write_all(b"{\"ok\": true}\n").await.unwrap();
        let mut answer = String::new();
        web.read_to_string(&mut answer).await.unwrap();
        assert!(answer.starts_with("HTTP/1.1 200 OK"), "{answer}");
        assert_eq!(next(&mut rx).await, "POST /hook?x=1\n{\"ok\": true}");

        drop(dial(port).await);
        assert_eq!(next(&mut rx).await, "a connection that sent nothing");
        listener.abort();
    }

    #[tokio::test]
    async fn a_port_in_use_is_listened_to_not_taken() {
        let program = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = program.local_addr().unwrap().port();
        let (mut rx, listener) = start(Source::Port(port));
        let (mut to_loop, _) = program.accept().await.unwrap();
        to_loop
            .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"receive\",\"params\":{\"envelope\":{\"sourceName\":\"Ann\",\"sourceNumber\":\"+15550001111\",\"dataMessage\":{\"message\":\"hi\"}}}}\n")
            .await
            .unwrap();
        assert!(
            matches!(rx.recv().await, Some(Heard::Note(n)) if n.contains("already running")),
            "the user hears it connected instead"
        );
        assert_eq!(
            next(&mut rx).await,
            "Signal message from Ann (+15550001111): hi"
        );
        listener.abort();
    }

    #[cfg(unix)] // times a shell, which starts slowly on Windows
    #[tokio::test]
    async fn a_command_is_heard_line_by_line_and_started_again() {
        let dir = tempfile::tempdir().unwrap();
        let count = dir
            .path()
            .join("n")
            .display()
            .to_string()
            .replace('\\', "/");
        // Lasts past SNAPSHOT, so it is a listener that ends after each
        // message.
        let (mut rx, listener) = start(Source::Command(format!(
            "echo x >> '{count}'; sleep 1.2; echo \"message $(wc -l < '{count}' | tr -d ' ')\""
        )));
        assert_eq!(next(&mut rx).await, "message 1");
        assert_eq!(next(&mut rx).await, "message 2");
        listener.abort();
    }

    #[cfg(unix)] // times a shell, which starts slowly on Windows
    #[tokio::test]
    async fn a_snapshot_command_counts_only_what_is_new() {
        let dir = tempfile::tempdir().unwrap();
        let list = dir.path().join("list");
        std::fs::write(&list, "one\n").unwrap();
        let shown = list.display().to_string().replace('\\', "/");
        let (mut rx, listener) = start(Source::Command(format!("cat '{shown}'")));
        assert_eq!(next(&mut rx).await, "one");
        std::fs::write(&list, "one\ntwo\n").unwrap();
        assert_eq!(next(&mut rx).await, "two", "not `one` again");
        listener.abort();
    }

    #[cfg(unix)] // times a shell, which starts slowly on Windows
    #[tokio::test]
    async fn a_command_that_only_fails_ends_the_listening_with_its_error() {
        let (_rx, listener) = start(Source::Command("echo no such account >&2; exit 1".into()));
        let why = listener.await.unwrap();
        assert!(
            why.contains("keeps failing") && why.contains("no such account"),
            "{why}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stopping_kills_the_command_and_its_children() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("pid");
        let (mut rx, listener) = start(Source::Command(format!(
            "sleep 300 & echo $! > '{}'; echo up; wait",
            pid_file.display()
        )));
        assert_eq!(next(&mut rx).await, "up");
        let pid: i32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        listener.abort();
        let _ = listener.await;
        for _ in 0..100 {
            // SAFETY: signal 0 only asks whether the process exists.
            if unsafe { libc::kill(pid, 0) } != 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the child {pid} outlived its loop");
    }

    #[test]
    fn signal_reports_only_messages() {
        let line = |envelope: &str| message_of(&format!("{{\"envelope\":{envelope}}}"));
        assert_eq!(
            line(
                r#"{"source":"+1555","sourceName":"Ann","dataMessage":{"message":"lunch?","groupInfo":{"groupName":"Crew"}}}"#
            ),
            Some("Signal message from Ann (+1555) in the group Crew: lunch?".into())
        );
        assert_eq!(
            line(r#"{"source":"+1555","typingMessage":{"action":"STARTED"}}"#),
            None
        );
        assert_eq!(line(r#"{"source":"+1555","receiptMessage":{}}"#), None);
        assert_eq!(
            line(r#"{"source":"+1555","dataMessage":{"message":null,"reaction":{}}}"#),
            None
        );
        // The user's own: a note to themself counts, a message to someone
        // else doesn't.
        assert!(
            line(r#"{"sourceNumber":"+1555","syncMessage":{"sentMessage":{"destinationNumber":"+1555","message":"buy milk"}}}"#)
                .is_some_and(|m| m.ends_with("buy milk"))
        );
        assert_eq!(
            line(
                r#"{"sourceNumber":"+1555","syncMessage":{"sentMessage":{"destinationNumber":"+1777","message":"hi"}}}"#
            ),
            None
        );
        assert_eq!(
            message_of("plain \u{1b}[31mtext"),
            Some("plain [31mtext".into())
        );
        assert_eq!(message_of("{\"other\": 1}"), Some("{\"other\": 1}".into()));
        assert_eq!(message_of("  \n"), None);
    }
}
