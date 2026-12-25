//! The desktop around the terminal: the clipboard (right-click copies a
//! selection) and the web browser (Ctrl+click opens a link).

use std::io::Write;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Put `text` on the clipboard: the system's (pbcopy, wl-copy, xclip,
/// xsel, PowerShell), or, over SSH or when none of those works, the
/// terminal's via OSC 52. Ok says how, for the notice ("" = the system
/// clipboard).
pub fn copy(text: &str) -> Result<&'static str, String> {
    let remote = ["SSH_CONNECTION", "SSH_TTY"]
        .iter()
        .any(|v| std::env::var_os(v).is_some_and(|s| !s.is_empty()));
    if !remote {
        for (program, args) in clipboard_commands() {
            if pipe_to(program, args, text) {
                return Ok("");
            }
        }
    }
    osc52(text).map(|()| " through the terminal")
}

/// The clipboard programs to try, in order, on this system.
fn clipboard_commands() -> Vec<(&'static str, &'static [&'static str])> {
    if cfg!(target_os = "macos") {
        vec![("pbcopy", &[])]
    } else if cfg!(windows) {
        vec![
            (
                "powershell",
                &[
                    "-NoProfile",
                    "-Command",
                    "[Console]::InputEncoding=[Text.Encoding]::UTF8; Set-Clipboard -Value ([Console]::In.ReadToEnd())",
                ],
            ),
            ("clip", &[]),
        ]
    } else {
        let mut cmds: Vec<(&'static str, &'static [&'static str])> = Vec::new();
        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            cmds.push(("wl-copy", &[]));
        }
        cmds.push(("xclip", &["-selection", "clipboard"]));
        cmds.push(("xsel", &["--clipboard", "--input"]));
        cmds
    }
}

/// Run `program` with `text` on its stdin: true when it took it. One that
/// keeps running (xclip and wl-copy stay to serve the clipboard) counts.
fn pipe_to(program: &str, args: &[&str], text: &str) -> bool {
    let Ok(mut child) = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let wrote = child
        .stdin
        .take()
        .is_some_and(|mut stdin| stdin.write_all(text.as_bytes()).is_ok());
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return wrote && status.success(),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            Ok(None) => {
                // Still serving the clipboard: reap it whenever it ends.
                std::thread::spawn(move || child.wait());
                return wrote;
            }
            Err(_) => return false,
        }
    }
}

/// Ask the terminal to set the clipboard (OSC 52). Terminals that don't
/// support it ignore it.
fn osc52(text: &str) -> Result<(), String> {
    let mut out = std::io::stdout();
    write!(out, "\x1b]52;c;{}\x07", base64(text.as_bytes()))
        .and_then(|()| out.flush())
        .map_err(|e| e.to_string())
}

/// Standard base64, with padding.
fn base64(bytes: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk.len();
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let v = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= n {
                out.push(ABC[(v >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Whether `url` may be opened: a web address, nothing that could reach a
/// shell or a local program.
pub fn is_web_address(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    (lower.starts_with("https://") || lower.starts_with("http://"))
        && url.len() > "http://".len() + 1
        && !url
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '"')
}

/// Open a web address in the default browser, without a shell.
pub fn open_url(url: &str) -> Result<(), String> {
    if !is_web_address(url) {
        return Err(format!("not a web address: {url}"));
    }
    let mut cmd = if cfg!(target_os = "macos") {
        let mut c = Command::new("open");
        c.arg(url);
        c
    } else if cfg!(windows) {
        let mut c = Command::new("rundll32");
        c.args(["url.dll,FileProtocolHandler", url]);
        c
    } else {
        let mut c = Command::new("xdg-open");
        c.arg(url);
        c
    };
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("could not start the browser: {e}"))?;
    std::thread::spawn(move || child.wait());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_the_standard() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64("héllo ✓".as_bytes()), "aMOpbGxvIOKckw==");
    }

    #[cfg(unix)]
    #[test]
    fn text_is_piped_to_the_clipboard_program() {
        assert!(
            pipe_to("cat", &[], "copied text"),
            "a program that takes it"
        );
        assert!(!pipe_to("false", &[], "x"), "one that fails");
        assert!(
            !pipe_to("no-such-clipboard-program", &[], "x"),
            "one that isn't there"
        );
    }

    #[test]
    fn only_web_addresses_open() {
        assert!(is_web_address("https://example.com/a?b=1&c=2"));
        assert!(is_web_address("HTTP://example.com"));
        for bad in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "https://",
            "https://a b",
            "ssh://host",
            "https://x\"y",
        ] {
            assert!(!is_web_address(bad), "{bad}");
        }
    }
}
