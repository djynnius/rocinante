//! What one agent last saw of each file it read or changed, so a `write`
//! made from an out-of-date copy is refused instead of erasing a change
//! someone else made meanwhile: the user in their editor, another crew
//! member, or a command. `edit` needs no such check: it replaces exact
//! text, and fails safely when that text is gone.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[derive(Default)]
pub struct SeenFiles {
    seen: Mutex<HashMap<PathBuf, u64>>,
}

impl SeenFiles {
    /// The agent read the whole of `content` from `path`.
    pub fn saw(&self, path: &Path, content: &[u8]) {
        self.seen
            .lock()
            .unwrap()
            .insert(key(path), fingerprint(content));
    }

    /// The agent wrote `content` to `path`.
    pub fn wrote(&self, path: &Path, content: &[u8]) {
        self.saw(path, content);
    }

    /// The agent's `edit` turned `before` into `after`. Its copy is up to
    /// date afterwards only if it was before: an edit that landed on a file
    /// someone else had changed leaves the agent's copy out of date.
    pub fn edited(&self, path: &Path, before: &[u8], after: &[u8]) {
        let mut seen = self.seen.lock().unwrap();
        let key = key(path);
        match seen.get(&key) {
            Some(&known) if known != fingerprint(before) => {}
            _ => {
                seen.insert(key, fingerprint(after));
            }
        }
    }

    /// Whether `path` changed since this agent last saw it. A file it never
    /// read, or one that's gone, has nothing of anyone's to lose.
    pub fn changed_since_seen(&self, path: &Path) -> bool {
        let Some(&known) = self.seen.lock().unwrap().get(&key(path)) else {
            return false;
        };
        match std::fs::read(path) {
            Ok(now) => fingerprint(&now) != known,
            Err(_) => false,
        }
    }

    /// What the agent is told when its `write` is refused.
    pub fn refusal(shown: &str) -> String {
        format!(
            "{shown} changed after you last read it, so this write did NOT run: writing your copy \
             would erase those changes (the user, another agent or a command made them).\n\
             Read {shown} again, then make your change with `edit`, or `write` the whole file \
             again with the new changes kept."
        )
    }
}

/// `a/./b.rs` and `a/b.rs` are one file.
fn key(path: &Path) -> PathBuf {
    path.components().collect()
}

fn fingerprint(content: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    content.hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_changed_since_it_was_read_is_caught() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.rs");
        std::fs::write(&path, "one").unwrap();
        let seen = SeenFiles::default();
        assert!(
            !seen.changed_since_seen(&path),
            "never read: nothing to lose"
        );

        seen.saw(&path, b"one");
        assert!(!seen.changed_since_seen(&path));
        std::fs::write(&path, "one, and someone else's line").unwrap();
        assert!(seen.changed_since_seen(&path));
        // Same file, spelled another way.
        let dotted = dir.path().join(".").join("a.rs");
        assert!(seen.changed_since_seen(&dotted));

        seen.saw(&path, b"one, and someone else's line");
        assert!(!seen.changed_since_seen(&path), "read again: up to date");
        std::fs::remove_file(&path).unwrap();
        assert!(!seen.changed_since_seen(&path), "gone: nothing to erase");
    }

    #[test]
    fn an_edit_keeps_the_copy_current_only_if_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.rs");
        let seen = SeenFiles::default();

        // Up to date before the edit: up to date after it.
        seen.saw(&path, b"fn a() {}");
        std::fs::write(&path, "fn a() { 1 }").unwrap();
        seen.edited(&path, b"fn a() {}", b"fn a() { 1 }");
        assert!(!seen.changed_since_seen(&path));

        // Someone else's line came in first: the edit landed, but this
        // agent never saw that line, so a whole-file write is refused.
        std::fs::write(&path, "fn a() { 1 }\nfn b() {}\nfn c() {}").unwrap();
        seen.edited(
            &path,
            b"fn a() { 1 }\nfn b() {}",
            b"fn a() { 1 }\nfn b() {}\nfn c() {}",
        );
        assert!(seen.changed_since_seen(&path));

        // An edit with no read first is still remembered.
        let other = dir.path().join("b.rs");
        std::fs::write(&other, "new").unwrap();
        seen.edited(&other, b"old", b"new");
        assert!(!seen.changed_since_seen(&other));
    }
}
