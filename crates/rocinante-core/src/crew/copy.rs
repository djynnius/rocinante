//! A crew member's own copy of the project. A member that changes files
//! works in a clone of the whole project (its `.git` and build output
//! included, so builds and git work as they do in the project), and its
//! changes are brought back with a three-way merge against the files as
//! they were when the copy was made. A clone shares the files' data until
//! one side changes them, so a copy takes seconds and next to no disk.
//! Filesystems that can't clone (most on Windows, ext4 on Linux) get no
//! copies: there the crew takes turns changing the project itself.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::merge::{self, Piece};
use crate::tools::glob::{SKIPPED, project_walk};

/// The most project files a copy is made of: past this, the crew takes
/// turns instead.
pub(crate) const MAX_FILES: usize = 50_000;
/// Files larger than this are kept whole: one side's version stays.
const MAX_MERGE_BYTES: u64 = 4 * 1024 * 1024;

pub(crate) struct ProjectCopy {
    project: PathBuf,
    dir: PathBuf,
    work: PathBuf,
    base: PathBuf,
    /// The project's files (none ignored) when the copy was last made to
    /// match it, relative.
    files: BTreeSet<PathBuf>,
    /// The project's folders that walk went into, relative.
    folders: Arc<BTreeSet<PathBuf>>,
}

/// What became of the member's changes.
#[derive(Debug, Default)]
pub(crate) struct Brought {
    /// Changes now in the project.
    pub landed: Vec<(PathBuf, Landed)>,
    /// Files whose lines clash, with the merge to settle.
    pub clashes: Vec<(PathBuf, Vec<Piece>)>,
    /// Files changed on both sides where only one version can stay: the
    /// project's stayed.
    pub kept: Vec<(PathBuf, Kept)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Landed {
    New,
    Changed,
    /// Changed, combined with changes made in the project meanwhile.
    Merged,
    Deleted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Kept {
    /// The member deleted it; the project changed it meanwhile.
    Deleted,
    /// The project deleted it; the member changed it.
    Gone,
    /// Not text, or too big to merge by lines.
    Whole,
}

impl ProjectCopy {
    /// Copy `project` into `dir` (replacing what is there): everything to
    /// `dir/work`, and the files that aren't ignored to `dir/base`, the
    /// state the merge starts from.
    pub fn make(project: &Path, dir: &Path) -> io::Result<Self> {
        if dir.starts_with(project) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the copies would sit inside the project",
            ));
        }
        let (files, folders) = walk_project(project)?;
        if dir.exists() {
            discard_dir(dir);
        }
        fs::create_dir_all(dir)?;
        let work = dir.join("work");
        let base = dir.join("base");
        let made = clone_tree(project, &work).and_then(|()| {
            fs::create_dir_all(&base)?;
            // From the copy, not the project: base and work start equal
            // even if the project changes meanwhile.
            for rel in &files {
                clone_file_into(&work.join(rel), &base.join(rel))?;
            }
            Ok(())
        });
        if let Err(e) = made {
            discard_dir(dir);
            return Err(e);
        }
        Ok(Self {
            project: project.to_path_buf(),
            dir: dir.to_path_buf(),
            work,
            base,
            files,
            folders: Arc::new(folders),
        })
    }

    pub fn work(&self) -> &Path {
        &self.work
    }

    /// Files the member changed, added or deleted in its copy, relative.
    pub fn mine(&self) -> io::Result<Vec<PathBuf>> {
        let mut out = Vec::new();
        for rel in &self.files {
            if !same(&self.base.join(rel), &self.work.join(rel))? {
                out.push(rel.clone());
            }
        }
        for rel in self.work_files() {
            if !self.files.contains(&rel) {
                out.push(rel);
            }
        }
        Ok(out)
    }

    /// The project's files that changed in the project since the copy was
    /// made, relative.
    pub fn others(&self) -> io::Result<Vec<PathBuf>> {
        let mut out = Vec::new();
        for rel in &self.files {
            if !same(&self.base.join(rel), &self.project.join(rel))? {
                out.push(rel.clone());
            }
        }
        Ok(out)
    }

    /// Bring the changes to `mine` into the project: those that don't clash
    /// are written; clashes come back to settle.
    pub fn bring_in(&self, mine: &[PathBuf]) -> io::Result<Brought> {
        let mut brought = Brought::default();
        for rel in mine {
            let base = read_opt(&self.base.join(rel))?;
            let work = read_opt(&self.work.join(rel))?;
            let real = read_opt(&self.project.join(rel))?;
            if work == base || real == work {
                continue;
            }
            let landed = match (&base, &work) {
                (None, _) => Landed::New,
                (_, None) => Landed::Deleted,
                _ => Landed::Changed,
            };
            if real == base {
                self.apply(rel, work.as_deref())?;
                brought.landed.push((rel.clone(), landed));
                continue;
            }
            match (base, real, work) {
                (_, Some(_), None) => brought.kept.push((rel.clone(), Kept::Deleted)),
                (_, None, Some(_)) => brought.kept.push((rel.clone(), Kept::Gone)),
                (base, Some(real), Some(work)) => {
                    let texts = (
                        as_text(base.as_deref().unwrap_or_default()),
                        as_text(&real),
                        as_text(&work),
                    );
                    let (Some(b), Some(r), Some(w)) = texts else {
                        brought.kept.push((rel.clone(), Kept::Whole));
                        continue;
                    };
                    let pieces = merge::merge(b, r, w);
                    if merge::clashes(&pieces).is_empty() {
                        self.write(rel, &merge::text(&pieces, &[]))?;
                        brought.landed.push((rel.clone(), Landed::Merged));
                    } else {
                        brought.clashes.push((rel.clone(), pieces));
                    }
                }
                // Both None is `real == work`, handled above.
                (_, None, None) => {}
            }
        }
        Ok(brought)
    }

    /// Put `text` in the project's `rel`, with the copy's permissions.
    pub fn write(&self, rel: &Path, text: &str) -> io::Result<()> {
        self.apply(rel, Some(text.as_bytes()))
    }

    fn apply(&self, rel: &Path, content: Option<&[u8]>) -> io::Result<()> {
        let target = self.project.join(rel);
        let Some(content) = content else {
            return match fs::remove_file(&target) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            };
        };
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&target, content)?;
        if let Ok(meta) = fs::metadata(self.work.join(rel)) {
            let _ = fs::set_permissions(&target, meta.permissions());
        }
        Ok(())
    }

    /// Make the copy match the project again (its files that aren't
    /// ignored; build output stays), and start the next merge from there.
    pub fn refresh(&mut self) -> io::Result<()> {
        let (files, folders) = walk_project(&self.project)?;
        let stale: Vec<PathBuf> = self
            .files
            .iter()
            .cloned()
            .chain(self.work_files())
            .filter(|rel| !files.contains(rel))
            .collect();
        for rel in stale {
            match fs::remove_file(self.work.join(&rel)) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        }
        for rel in &files {
            let (from, to) = (self.project.join(rel), self.work.join(rel));
            if !same(&from, &to)? {
                match fs::remove_file(&to) {
                    Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                    _ => {}
                }
                clone_file_into(&from, &to)?;
            }
        }
        fs::remove_dir_all(&self.base)?;
        fs::create_dir_all(&self.base)?;
        for rel in &files {
            clone_file_into(&self.work.join(rel), &self.base.join(rel))?;
        }
        self.files = files;
        self.folders = Arc::new(folders);
        Ok(())
    }

    /// Remove the copy (in the background: a copy of a big build folder
    /// takes seconds to delete).
    pub fn discard(self) {
        discard_dir(&self.dir);
    }

    /// The copy's files that aren't ignored, relative: the copy's own
    /// ignore files apply, and folders the project's walk left out (ignored
    /// there, perhaps by a rule above the project) stay out.
    fn work_files(&self) -> Vec<PathBuf> {
        let work = self.work.clone();
        let project = self.project.clone();
        let folders = Arc::clone(&self.folders);
        let walk = ignore::WalkBuilder::new(&self.work)
            .hidden(false)
            .require_git(false)
            .parents(false)
            .filter_entry(move |e| {
                if e.depth() == 0 {
                    return true;
                }
                if SKIPPED.contains(&e.file_name().to_string_lossy().as_ref()) {
                    return false;
                }
                let is_dir = e.file_type().is_some_and(|t| t.is_dir());
                let Ok(rel) = e.path().strip_prefix(&work) else {
                    return false;
                };
                // A folder new in the copy is the member's; one the project
                // has counts only if the project's walk went into it.
                !is_dir || folders.contains(rel) || !project.join(rel).exists()
            })
            .build();
        walk.flatten()
            .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
            .filter_map(|e| {
                e.path()
                    .strip_prefix(&self.work)
                    .ok()
                    .map(Path::to_path_buf)
            })
            .collect()
    }
}

/// The project's files and folders, none ignored, relative; Err past
/// `MAX_FILES`.
fn walk_project(root: &Path) -> io::Result<(BTreeSet<PathBuf>, BTreeSet<PathBuf>)> {
    let mut files = BTreeSet::new();
    let mut folders = BTreeSet::new();
    for entry in project_walk(root).flatten() {
        let Ok(rel) = entry.path().strip_prefix(root) else {
            continue;
        };
        match entry.file_type() {
            Some(t) if t.is_dir() => {
                folders.insert(rel.to_path_buf());
            }
            Some(t) if t.is_file() => {
                files.insert(rel.to_path_buf());
                if files.len() > MAX_FILES {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        format!("the project has more than {MAX_FILES} files"),
                    ));
                }
            }
            _ => {}
        }
    }
    Ok((files, folders))
}

/// Equal contents (or both missing). Same size and modified time counts as
/// equal: a clone keeps the time, and every change moves it.
fn same(a: &Path, b: &Path) -> io::Result<bool> {
    let (ma, mb) = match (fs::metadata(a), fs::metadata(b)) {
        (Ok(ma), Ok(mb)) => (ma, mb),
        (Err(e), _) | (_, Err(e)) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        (Err(_), Err(_)) => return Ok(true),
        _ => return Ok(false),
    };
    if ma.len() != mb.len() {
        return Ok(false);
    }
    if ma
        .modified()
        .ok()
        .is_some_and(|t| mb.modified().ok() == Some(t))
    {
        return Ok(true);
    }
    Ok(fs::read(a)? == fs::read(b)?)
}

fn read_opt(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match fs::metadata(path) {
        Ok(m) if !m.is_file() => Ok(None),
        Ok(_) => fs::read(path).map(Some),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Text that can be merged by lines.
fn as_text(bytes: &[u8]) -> Option<&str> {
    if bytes.len() as u64 > MAX_MERGE_BYTES || bytes.contains(&0) {
        return None;
    }
    std::str::from_utf8(bytes).ok()
}

/// Move `dir` aside and delete it in the background.
fn discard_dir(dir: &Path) {
    let trash = dir.with_file_name(format!(".trash-{}", uuid::Uuid::new_v4()));
    let doomed = if fs::rename(dir, &trash).is_ok() {
        trash
    } else {
        dir.to_path_buf()
    };
    std::thread::spawn(move || {
        let _ = fs::remove_dir_all(doomed);
    });
}

/// Whether making copies failed for good: this filesystem can't clone, or
/// the project can't be copied at all (as opposed to a one-off failure).
pub(crate) fn cannot_clone(e: &io::Error) -> bool {
    if e.kind() == io::ErrorKind::Unsupported || e.kind() == io::ErrorKind::CrossesDevices {
        return true;
    }
    // Filesystems say "can't clone" in different ways; on Linux ENOTSUP
    // and EOPNOTSUPP are one number.
    #[cfg(unix)]
    {
        e.raw_os_error().is_some_and(|code| {
            [
                libc::ENOTSUP,
                libc::EOPNOTSUPP,
                libc::EXDEV,
                libc::EINVAL,
                libc::ENOTTY,
                libc::ENOSYS,
            ]
            .contains(&code)
        })
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// Clone `src` to `dst` (which must not exist), creating `dst`'s folder.
fn clone_file_into(src: &Path, dst: &Path) -> io::Result<()> {
    if !fs::symlink_metadata(src).is_ok_and(|m| m.is_file()) {
        return Ok(()); // gone meanwhile, or not a plain file
    }
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    clone_file(src, dst)
}

/// Clone the folder `src` to `dst`, which must not exist.
fn clone_tree(src: &Path, dst: &Path) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        clone_file(src, dst) // clonefile(2) clones a whole folder at once
    }
    #[cfg(not(target_os = "macos"))]
    {
        clone_tree_by_file(src, dst)
    }
}

#[cfg(not(target_os = "macos"))]
fn clone_tree_by_file(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let to = dst.join(entry.file_name());
        if kind.is_dir() {
            clone_tree_by_file(&entry.path(), &to)?;
        } else if kind.is_file() {
            clone_file(&entry.path(), &to)?;
        } else if kind.is_symlink() {
            copy_link(&entry.path(), &to)?;
        }
    }
    Ok(())
}

/// A link in the project is a link in the copy, pointing where it did.
#[cfg(all(unix, not(target_os = "macos")))]
fn copy_link(src: &Path, dst: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(fs::read_link(src)?, dst)
}

/// No copies get this far where files can't be cloned.
#[cfg(not(unix))]
fn copy_link(_src: &Path, _dst: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(target_os = "macos")]
fn clone_file(src: &Path, dst: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    // A link inside is cloned as a link, not followed.
    const CLONE_NOFOLLOW: u32 = 0x0001;
    let from = CString::new(src.as_os_str().as_bytes())?;
    let to = CString::new(dst.as_os_str().as_bytes())?;
    // SAFETY: both are NUL-terminated paths that live through the call.
    let rc = unsafe { libc::clonefile(from.as_ptr(), to.as_ptr(), CLONE_NOFOLLOW) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(target_os = "linux")]
fn clone_file(src: &Path, dst: &Path) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let from = fs::File::open(src)?;
    let meta = from.metadata()?;
    let to = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dst)?;
    // SAFETY: both descriptors are open files for the whole call.
    let rc = unsafe { libc::ioctl(to.as_raw_fd(), libc::FICLONE, from.as_raw_fd()) };
    if rc != 0 {
        let e = io::Error::last_os_error();
        drop(to);
        let _ = fs::remove_file(dst);
        return Err(e);
    }
    to.set_permissions(meta.permissions())?;
    // The copy's files compare equal to the project's by size and time.
    to.set_modified(meta.modified()?)?;
    Ok(())
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn clone_file(_src: &Path, _dst: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "this system can't clone files",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A project in a temp folder, and a folder for its copy beside it.
    /// None where this filesystem can't clone: those tests have nothing to
    /// check there.
    fn setup(files: &[(&str, &str)]) -> Option<(tempfile::TempDir, PathBuf, PathBuf)> {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project");
        for (rel, text) in files {
            let path = project.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        let dir = tmp.path().join("copies").join("camina");
        match ProjectCopy::make(&project, &dir) {
            Ok(copy) => {
                copy.discard();
                Some((tmp, project, dir))
            }
            // macOS's own filesystem always clones: there the tests run.
            Err(e) if cannot_clone(&e) && !cfg!(target_os = "macos") => None,
            Err(e) => panic!("copy failed: {e}"),
        }
    }

    fn read(path: &Path) -> String {
        fs::read_to_string(path).unwrap()
    }

    #[test]
    fn a_copy_holds_everything_and_merges_only_project_files() {
        let Some((_tmp, project, dir)) = setup(&[
            (".gitignore", "target/\n*.log\n"),
            ("src/a.rs", "fn a() {}\n"),
            ("target/out.bin", "built"),
            ("run.log", "log"),
        ]) else {
            return;
        };
        let copy = ProjectCopy::make(&project, &dir).unwrap();
        let work = copy.work().to_path_buf();
        assert_eq!(
            read(&work.join("target/out.bin")),
            "built",
            "build output is there"
        );
        assert!(copy.mine().unwrap().is_empty());

        fs::write(work.join("src/a.rs"), "fn a() { 1 }\n").unwrap();
        fs::write(work.join("src/new.rs"), "fn new() {}\n").unwrap();
        fs::write(work.join("target/out.bin"), "rebuilt").unwrap();
        fs::write(work.join("run.log"), "more log").unwrap();
        let mut mine = copy.mine().unwrap();
        mine.sort();
        assert_eq!(
            mine,
            vec![PathBuf::from("src/a.rs"), PathBuf::from("src/new.rs")]
        );
        let brought = copy.bring_in(&mine).unwrap();
        assert!(brought.clashes.is_empty() && brought.kept.is_empty());
        assert_eq!(read(&project.join("src/a.rs")), "fn a() { 1 }\n");
        assert_eq!(read(&project.join("src/new.rs")), "fn new() {}\n");
        assert_eq!(read(&project.join("target/out.bin")), "built");
        assert_eq!(read(&project.join("run.log")), "log");
        copy.discard();
    }

    #[test]
    fn changes_made_in_the_project_meanwhile_are_kept() {
        let base = "one\ntwo\nthree\nfour\nfive\n";
        let Some((_tmp, project, dir)) = setup(&[("notes.txt", base), ("other.txt", "x\n")]) else {
            return;
        };
        let copy = ProjectCopy::make(&project, &dir).unwrap();
        let work = copy.work().to_path_buf();
        fs::write(work.join("notes.txt"), "ONE\ntwo\nthree\nfour\nfive\n").unwrap();
        fs::remove_file(work.join("other.txt")).unwrap();
        // Meanwhile, in the project:
        fs::write(project.join("notes.txt"), "one\ntwo\nthree\nfour\nFIVE\n").unwrap();
        assert_eq!(copy.others().unwrap(), vec![PathBuf::from("notes.txt")]);

        let brought = copy.bring_in(&copy.mine().unwrap()).unwrap();
        assert_eq!(
            read(&project.join("notes.txt")),
            "ONE\ntwo\nthree\nfour\nFIVE\n"
        );
        assert!(!project.join("other.txt").exists());
        let mut landed = brought.landed.clone();
        landed.sort();
        assert_eq!(
            landed,
            vec![
                (PathBuf::from("notes.txt"), Landed::Merged),
                (PathBuf::from("other.txt"), Landed::Deleted),
            ]
        );
        copy.discard();
    }

    #[test]
    fn clashes_come_back_and_whole_file_conflicts_keep_the_projects() {
        let Some((_tmp, project, dir)) = setup(&[
            ("a.txt", "a\nb\nc\n"),
            ("gone.txt", "g\n"),
            ("pic.bin", "\0x"),
        ]) else {
            return;
        };
        let copy = ProjectCopy::make(&project, &dir).unwrap();
        let work = copy.work().to_path_buf();
        fs::write(work.join("a.txt"), "a\nMINE\nc\n").unwrap();
        fs::write(work.join("gone.txt"), "g2\n").unwrap();
        fs::write(work.join("pic.bin"), "\0mine").unwrap();
        fs::write(project.join("a.txt"), "a\nTHEIRS\nc\n").unwrap();
        fs::remove_file(project.join("gone.txt")).unwrap();
        fs::write(project.join("pic.bin"), "\0theirs").unwrap();

        let brought = copy.bring_in(&copy.mine().unwrap()).unwrap();
        assert!(brought.landed.is_empty());
        assert_eq!(brought.clashes.len(), 1);
        let (rel, pieces) = &brought.clashes[0];
        assert_eq!(rel, Path::new("a.txt"));
        copy.write(rel, &merge::text(pieces, &[merge::Keep::Theirs]))
            .unwrap();
        assert_eq!(read(&project.join("a.txt")), "a\nMINE\nc\n");
        let mut kept = brought.kept.clone();
        kept.sort();
        assert_eq!(
            kept,
            vec![
                (PathBuf::from("gone.txt"), Kept::Gone),
                (PathBuf::from("pic.bin"), Kept::Whole),
            ]
        );
        assert!(!project.join("gone.txt").exists());
        assert_eq!(read(&project.join("pic.bin")), "\0theirs");
        copy.discard();
    }

    #[test]
    fn a_refreshed_copy_matches_the_project_and_merges_from_there() {
        let Some((_tmp, project, dir)) = setup(&[("a.txt", "a\n"), ("b.txt", "b\n")]) else {
            return;
        };
        let mut copy = ProjectCopy::make(&project, &dir).unwrap();
        let work = copy.work().to_path_buf();
        fs::write(work.join("scratch.txt"), "mine, not brought in\n").unwrap();
        fs::write(project.join("a.txt"), "a2\n").unwrap();
        fs::remove_file(project.join("b.txt")).unwrap();
        fs::write(project.join("c.txt"), "c\n").unwrap();

        copy.refresh().unwrap();
        assert_eq!(read(&work.join("a.txt")), "a2\n");
        assert!(!work.join("b.txt").exists());
        assert_eq!(read(&work.join("c.txt")), "c\n");
        assert!(!work.join("scratch.txt").exists());
        assert!(copy.mine().unwrap().is_empty());
        assert!(copy.others().unwrap().is_empty());
        copy.discard();
    }
}
