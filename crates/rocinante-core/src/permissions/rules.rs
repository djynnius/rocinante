//! Permission rules in Claude Code's notation: `Tool(matcher)`.
//!
//! - `Bash(cargo test:*)` — commands whose first token sequence starts with
//!   "cargo test" (the `:*` suffix means "and anything after").
//! - `Bash(git status)` — that exact command only.
//! - `Read(./.env)` / `Read(**/*.pem)` — path glob for file tools.
//! - `Edit` — every call to a tool, no matcher.
//! - `web_fetch(domain:docs.rs)` — pages on docs.rs and its subdomains;
//!   `web_fetch(https://docs.rs/*)` — addresses matching the glob.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rule {
    pub tool: String,
    /// None = matches every call to the tool.
    pub matcher: Option<String>,
}

impl Rule {
    /// Parse "Bash(cargo test:*)" / "Edit" style strings. Returns None on
    /// malformed input (unbalanced parens).
    pub fn parse(s: &str) -> Option<Rule> {
        let s = s.trim();
        match s.split_once('(') {
            None => {
                if s.is_empty() || s.contains(')') {
                    None
                } else {
                    Some(Rule {
                        tool: s.to_string(),
                        matcher: None,
                    })
                }
            }
            Some((tool, rest)) => {
                let matcher = rest.strip_suffix(')')?;
                if tool.is_empty() {
                    return None;
                }
                Some(Rule {
                    tool: tool.to_string(),
                    matcher: Some(matcher.to_string()),
                })
            }
        }
    }

    pub fn matches(&self, tool_name: &str, args: &serde_json::Value) -> bool {
        if !self.tool.eq_ignore_ascii_case(tool_name) {
            return false;
        }
        let Some(matcher) = &self.matcher else {
            return true; // bare tool rule matches all calls
        };
        match tool_name.to_ascii_lowercase().as_str() {
            // A loop's listener is a command too.
            "bash" | "start_listener" => {
                let command = args.get("command").and_then(|v| v.as_str()).unwrap_or("");
                command_matches(matcher, command)
            }
            "web_fetch" => {
                let url = args.get("url").and_then(|v| v.as_str()).unwrap_or("");
                url_matches(matcher, url)
            }
            // File tools: glob match on the path argument.
            _ => {
                let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
                globset::GlobBuilder::new(matcher)
                    .literal_separator(false)
                    .build()
                    .map(|g| g.compile_matcher().is_match(path))
                    .unwrap_or(false)
            }
        }
    }
}

/// `domain:docs.rs` matches pages on docs.rs and its subdomains; anything
/// else is a glob over the whole address.
fn url_matches(matcher: &str, url: &str) -> bool {
    if let Some(domain) = matcher.strip_prefix("domain:") {
        let domain = domain.trim().trim_start_matches('.').to_ascii_lowercase();
        let host = url::Url::parse(url.trim())
            .ok()
            .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
            .unwrap_or_default();
        return !domain.is_empty() && (host == domain || host.ends_with(&format!(".{domain}")));
    }
    globset::GlobBuilder::new(matcher)
        .literal_separator(false)
        .build()
        .map(|g| g.compile_matcher().is_match(url.trim()))
        .unwrap_or(false)
}

/// `cargo test:*` matches "cargo test" and "cargo test --all";
/// `git status` matches exactly "git status".
fn command_matches(matcher: &str, command: &str) -> bool {
    let command = command.trim();
    match matcher.strip_suffix(":*") {
        Some(prefix) => {
            let prefix = prefix.trim();
            command == prefix || command.starts_with(&format!("{prefix} "))
        }
        None => command == matcher.trim(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_bare_and_matcher_forms() {
        assert_eq!(
            Rule::parse("Edit").unwrap(),
            Rule {
                tool: "Edit".into(),
                matcher: None
            }
        );
        assert_eq!(
            Rule::parse("Bash(cargo test:*)").unwrap(),
            Rule {
                tool: "Bash".into(),
                matcher: Some("cargo test:*".into())
            }
        );
        assert!(Rule::parse("Bash(unclosed").is_none());
        assert!(Rule::parse("").is_none());
    }

    #[test]
    fn a_listener_is_matched_by_its_command() {
        let rule = Rule::parse("start_listener(tail:*)").unwrap();
        assert!(rule.matches("start_listener", &json!({"command": "tail -F app.log"})));
        assert!(!rule.matches("start_listener", &json!({"command": "nc -l 9000"})));
    }

    #[test]
    fn bash_prefix_matching() {
        let rule = Rule::parse("Bash(cargo test:*)").unwrap();
        assert!(rule.matches("bash", &json!({"command": "cargo test"})));
        assert!(rule.matches("bash", &json!({"command": "cargo test --all"})));
        assert!(!rule.matches("bash", &json!({"command": "cargo testx"})));
        assert!(!rule.matches("bash", &json!({"command": "cargo build"})));
    }

    #[test]
    fn bash_exact_matching() {
        let rule = Rule::parse("Bash(git status)").unwrap();
        assert!(rule.matches("bash", &json!({"command": "git status"})));
        assert!(!rule.matches("bash", &json!({"command": "git status --short"})));
    }

    #[test]
    fn web_fetch_rules_match_a_site_or_a_glob() {
        let site = Rule::parse("web_fetch(domain:docs.rs)").unwrap();
        assert!(site.matches("web_fetch", &json!({"url": "https://docs.rs/tokio"})));
        assert!(site.matches("web_fetch", &json!({"url": "https://api.docs.rs/x"})));
        assert!(!site.matches("web_fetch", &json!({"url": "https://notdocs.rs/x"})));
        assert!(!site.matches("web_fetch", &json!({"url": "https://evil.test/?docs.rs"})));
        let glob = Rule::parse("web_fetch(https://doc.rust-lang.org/*)").unwrap();
        assert!(glob.matches(
            "web_fetch",
            &json!({"url": "https://doc.rust-lang.org/std/"})
        ));
        assert!(!glob.matches("web_fetch", &json!({"url": "https://example.com/"})));
    }

    #[test]
    fn path_glob_matching() {
        let rule = Rule::parse("Read(**/*.pem)").unwrap();
        assert!(rule.matches("read", &json!({"path": "certs/server.pem"})));
        assert!(!rule.matches("read", &json!({"path": "src/main.rs"})));
    }
}
