//! git, through its plumbing (CodeLore's `gitio.py`). The three commit modes
//! live here.
//!
//! `shared-tree` is for a working tree several sessions edit at once: the
//! change is applied to each file's blob at the branch's tip, never to the live
//! file, the tree is built in a private index, and the branch moves only if
//! nobody moved it in between.
use crate::{LoreError, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub struct Output {
    pub code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl Output {
    pub fn ok(&self) -> bool {
        self.code == 0
    }
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).trim().to_owned()
    }
}

thread_local! {
    /// Every git command's first argument, for tests that count processes.
    static CALLS: std::cell::RefCell<Option<Vec<String>>> = const { std::cell::RefCell::new(None) };
}

fn note_call(name: &str) {
    CALLS.with(|calls| {
        if let Some(calls) = calls.borrow_mut().as_mut() {
            calls.push(name.to_owned());
        }
    });
}

fn command(root: &Path, args: &[&str], env: &[(&str, &str)]) -> Command {
    let mut command = Command::new("git");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    command.arg("-C").arg(root).args(args).envs(env.iter().copied());
    command
}

/// Runs git in `root`. With `check`, a failure is a refusal naming the command.
pub fn git(root: &Path, args: &[&str], input: Option<&[u8]>, env: &[(&str, &str)], check: bool) -> Result<Output> {
    note_call(args.first().copied().unwrap_or_default());
    let mut command = command(root, args, env);
    command.stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|error| LoreError::new(format!("git {} failed: {error}", args.iter().take(3).copied().collect::<Vec<_>>().join(" "))))?;
    if let Some(input) = input {
        let mut stdin = child.stdin.take().expect("piped stdin");
        let data = input.to_vec();
        // A writer thread, so a large input never deadlocks against git's output.
        let writer = std::thread::spawn(move || {
            let _ = stdin.write_all(&data);
        });
        let output = child.wait_with_output().map_err(|error| LoreError::new(format!("git failed: {error}")))?;
        let _ = writer.join();
        return finish(args, output, check);
    }
    let output = child.wait_with_output().map_err(|error| LoreError::new(format!("git failed: {error}")))?;
    finish(args, output, check)
}

fn finish(args: &[&str], output: std::process::Output, check: bool) -> Result<Output> {
    let result = Output { code: output.status.code().unwrap_or(-1), stdout: output.stdout, stderr: output.stderr };
    if check && !result.ok() {
        let stderr = String::from_utf8_lossy(&result.stderr).trim().to_owned();
        let message = if stderr.is_empty() { String::from_utf8_lossy(&result.stdout).trim().to_owned() } else { stderr };
        return Err(LoreError::new(format!("git {} failed: {message}", args.iter().take(3).copied().collect::<Vec<_>>().join(" "))));
    }
    Ok(result)
}

/// The repository's git folder that every worktree shares, absolute.
pub fn common_dir(root: &Path) -> Option<PathBuf> {
    let output = git(root, &["rev-parse", "--path-format=absolute", "--git-common-dir"], None, &[], false).ok().filter(Output::ok)?;
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!text.is_empty()).then(|| PathBuf::from(text))
}

thread_local! {
    /// How many write locks this thread holds: a second take inside the first
    /// (an `add` that holds it over its duplicate check, then writes) is free.
    static WRITES_HELD: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How long a write waits for another process's write to the same repository.
const WRITE_WAIT: std::time::Duration = std::time::Duration::from_secs(120);

/// What one write learns and asks for again, kept while the write lock is
/// held: a git process costs about 0.1 s on Windows, parsing a large store more.
#[derive(Default)]
struct Kept {
    root: PathBuf,
    /// The locked file; None once the lock was given back early, or never had.
    lock: Option<std::fs::File>,
    common: Option<PathBuf>,
    index: Option<PathBuf>,
    /// The repository names objects by SHA-1, so lore can hash a blob itself.
    sha1: bool,
    /// The lore files at one revision: `(revision, folder, path -> bytes)`.
    tree: Option<(String, String, Files)>,
    /// Files already parsed: their bytes and records, by path.
    parsed: BTreeMap<String, (std::sync::Arc<Vec<u8>>, Records)>,
    /// `git var -l`: the configuration, then who commits.
    vars: Option<String>,
    /// The branch the write is built on: `(branch, tip, checked out here)`.
    tip: Option<(String, String, bool)>,
}

type Files = std::sync::Arc<BTreeMap<String, std::sync::Arc<Vec<u8>>>>;
/// One lore file's records, shared by every snapshot that holds the file.
pub type Records = std::sync::Arc<Vec<serde_json::Value>>;

thread_local! {
    static KEPT: std::cell::RefCell<Option<Kept>> = const { std::cell::RefCell::new(None) };
}

/// Reads what the write in progress on `root` keeps; None outside one.
fn kept<T>(root: &Path, body: impl FnOnce(&mut Kept) -> Option<T>) -> Option<T> {
    KEPT.with(|kept| kept.borrow_mut().as_mut().filter(|kept| kept.root == root).and_then(body))
}

/// The lore files (`<dir>/*.jsonl`, `<dir>/plans/*.jsonl`) at the full commit
/// hash `rev`, by path; read once per write.
pub(crate) fn lore_files_at(root: &Path, rev: &str, dir: &str) -> Result<Files> {
    if let Some(files) = kept(root, |kept| kept.tree.as_ref().filter(|(at, of, _)| at == rev && of == dir).map(|(_, _, files)| files.clone())) {
        return Ok(files);
    }
    let files: Files = std::sync::Arc::new(read_lore_files(root, rev, dir)?);
    kept(root, |kept| {
        kept.tree = Some((rev.to_owned(), dir.to_owned(), files.clone()));
        Some(())
    });
    Ok(files)
}

/// One `git cat-file --batch` answers for the folders and then for the files
/// they name. A file whose bytes this write has read already (the working
/// tree's copy, the same by its blob name) is not asked for.
fn read_lore_files(root: &Path, rev: &str, dir: &str) -> Result<BTreeMap<String, std::sync::Arc<Vec<u8>>>> {
    let mut batch = Batch::open(root)?;
    let mut wanted: Vec<(String, String)> = Vec::new();
    let mut folders = vec![(dir.to_owned(), format!("{rev}:{dir}"))];
    while let Some((folder, name)) = folders.pop() {
        batch.ask(&name)?;
        let Some((id, kind, listing)) = batch.answer()? else { continue };
        if kind != "tree" {
            continue;
        }
        for (mode, entry, id) in tree_entries(&listing, id.len() / 2) {
            let path = format!("{folder}/{entry}");
            if mode == "40000" && entry == "plans" && folder == dir {
                folders.push((path, id));
            } else if mode.starts_with("10") && crate::store::is_lore_file(&path, dir) {
                wanted.push((path, id));
            }
        }
    }
    let mut files = BTreeMap::new();
    wanted.retain(|(path, id)| {
        let same = kept(root, |kept| {
            let (bytes, _) = kept.parsed.get(path).filter(|_| kept.sha1)?;
            (sha1_name(bytes) == *id).then(|| bytes.clone())
        });
        let ask = same.is_none();
        if let Some(bytes) = same {
            files.insert(path.clone(), bytes);
        }
        ask
    });
    for (path, id) in wanted {
        batch.ask(&id)?;
        let Some((_, _, bytes)) = batch.answer()? else {
            return Err(LoreError::new(format!("{path} is listed at {} but git could not read it", rev.chars().take(10).collect::<String>())));
        };
        files.insert(path, std::sync::Arc::new(bytes));
    }
    Ok(files)
}

/// `(mode, name, object)` of each entry of a tree object, `width` the bytes of
/// an object's hash.
fn tree_entries(data: &[u8], width: usize) -> Vec<(String, String, String)> {
    let mut entries = Vec::new();
    let mut rest = data;
    while let Some(end) = rest.iter().position(|byte| *byte == 0).filter(|end| end + 1 + width <= rest.len()) {
        let head = String::from_utf8_lossy(&rest[..end]).into_owned();
        let id = rest[end + 1..=end + width].iter().map(|byte| format!("{byte:02x}")).collect();
        if let Some((mode, name)) = head.split_once(' ') {
            entries.push((mode.to_owned(), name.to_owned(), id));
        }
        rest = &rest[end + 1 + width..];
    }
    entries
}

/// A `git cat-file --batch` that is asked one object at a time.
struct Batch {
    child: std::process::Child,
    input: std::process::ChildStdin,
    output: std::io::BufReader<std::process::ChildStdout>,
}

impl Batch {
    fn open(root: &Path) -> Result<Self> {
        note_call("cat-file");
        let mut child = command(root, &["cat-file", "--batch"], &[])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| LoreError::new(format!("git cat-file --batch failed: {error}")))?;
        let input = child.stdin.take().expect("piped stdin");
        let output = std::io::BufReader::new(child.stdout.take().expect("piped stdout"));
        Ok(Self { child, input, output })
    }

    fn ask(&mut self, name: &str) -> Result<()> {
        if writeln!(self.input, "{name}").and_then(|()| self.input.flush()).is_err() {
            return Err(self.broken());
        }
        Ok(())
    }

    /// `(object, type, bytes)`, or None when there is no such object.
    fn answer(&mut self) -> Result<Option<(String, String, Vec<u8>)>> {
        use std::io::{BufRead, Read};
        let mut header = String::new();
        if !self.output.read_line(&mut header).is_ok_and(|read| read > 0) {
            return Err(self.broken());
        }
        let header = header.trim_end();
        if header.ends_with(" missing") || header.ends_with(" ambiguous") {
            return Ok(None);
        }
        let [id, kind, size] = header.split(' ').collect::<Vec<_>>()[..] else { return Err(self.broken()) };
        let Ok(size) = size.parse::<usize>() else { return Err(self.broken()) };
        let mut bytes = vec![0; size + 1]; // the content, then its newline
        if self.output.read_exact(&mut bytes).is_err() {
            return Err(self.broken());
        }
        bytes.pop();
        Ok(Some((id.to_owned(), kind.to_owned(), bytes)))
    }

    /// Why git stopped answering (a corrupt object, no repository).
    fn broken(&mut self) -> LoreError {
        use std::io::Read;
        let _ = self.child.kill();
        let mut why = String::new();
        if let Some(stderr) = self.child.stderr.as_mut() {
            let _ = stderr.read_to_string(&mut why);
        }
        LoreError::new(format!("git cat-file --batch failed: {}", why.trim()))
    }
}

impl Drop for Batch {
    fn drop(&mut self) {
        let _ = self.child.kill(); // it only reads
        let _ = self.child.wait();
    }
}

/// Whether [`parsed`] would answer for these bytes without parsing.
pub(crate) fn is_parsed(root: &Path, relative: &str, bytes: &[u8]) -> bool {
    kept(root, |kept| kept.parsed.get(relative).filter(|(known, _)| known.as_slice() == bytes).map(|_| ())).is_some()
}

/// `parse` of one lore file, or the records the write in progress already has
/// for the same bytes: the working tree's file and the branch's are mostly one.
pub(crate) fn parsed(root: &Path, relative: &str, bytes: std::sync::Arc<Vec<u8>>, parse: impl FnOnce(&[u8]) -> Result<Vec<serde_json::Value>>) -> Result<Records> {
    if let Some(records) = kept(root, |kept| kept.parsed.get(relative).filter(|(known, _)| *known == bytes).map(|(_, records)| records.clone())) {
        return Ok(records);
    }
    let records: Records = parse(&bytes)?.into();
    kept(root, |kept| {
        kept.parsed.insert(relative.to_owned(), (bytes, records.clone()));
        Some(())
    });
    Ok(records)
}

/// Waits for an exclusive lock on `file`; false when `WRITE_WAIT` went by.
fn wait_for(file: &std::fs::File) -> bool {
    use fs2::FileExt;
    let started = std::time::Instant::now();
    while file.try_lock_exclusive().is_err() {
        if started.elapsed() >= WRITE_WAIT {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(40));
    }
    true
}

fn open_lock(path: &Path) -> Option<std::fs::File> {
    std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path).ok()
}

/// One writer at a time per repository: `lore` reads a JSONL file, changes it
/// and commits, and two processes doing that at once lose one's line (the
/// later write replaces the file the earlier one changed) or meet git's
/// `index.lock`. Eight `lore add` at once in `plain` mode committed one record
/// and lost seven. The lock lives in the git folder all worktrees share; a
/// write that cannot have it in two minutes is refused, nothing written.
pub struct WriteLock {
    /// The lock belongs to the thread that took it.
    _thread: std::marker::PhantomData<*const ()>,
}

impl WriteLock {
    pub fn take(root: &Path) -> Result<Self> {
        if WRITES_HELD.with(|held| held.get()) == 0 {
            let mut fresh = Kept { root: root.to_path_buf(), ..Kept::default() };
            // One process for the three; a git without `--show-object-format`
            // answers the first alone.
            let asked = git(root, &["rev-parse", "--path-format=absolute", "--git-common-dir", "--git-path", "index", "--show-object-format"], None, &[], false).ok().filter(Output::ok);
            if let Some(output) = asked {
                let text = String::from_utf8_lossy(&output.stdout).into_owned();
                if let [common, index, format] = text.lines().map(str::trim).collect::<Vec<_>>()[..] {
                    fresh.common = Some(PathBuf::from(common));
                    fresh.index = Some(PathBuf::from(index));
                    fresh.sha1 = format == "sha1";
                }
            }
            if fresh.common.is_none() {
                fresh.common = common_dir(root);
            }
            let path = fresh.common.clone().unwrap_or_else(|| root.join(".git")).join("codelore-write.lock");
            // a git folder this user cannot write: no lock, as before
            if let Some(file) = open_lock(&path) {
                if !wait_for(&file) {
                    return Err(LoreError::new(format!(
                        "another lore write to this repository has held {} for {} s; nothing was written - try again",
                        path.display(),
                        WRITE_WAIT.as_secs()
                    )));
                }
                fresh.lock = Some(file);
            }
            KEPT.with(|kept| *kept.borrow_mut() = Some(fresh));
        }
        // A second take inside the first shares it.
        WRITES_HELD.with(|held| held.set(held.get() + 1));
        Ok(Self { _thread: std::marker::PhantomData })
    }
}

/// Lets the next writer in although this thread's [`WriteLock`] still lives:
/// the commit is made and only the push, which may take seconds, is left.
fn let_next_writer_in() {
    KEPT.with(|kept| {
        if let Some(file) = kept.borrow_mut().as_mut().and_then(|kept| kept.lock.take()) {
            let _ = fs2::FileExt::unlock(&file);
        }
    });
}

impl Drop for WriteLock {
    fn drop(&mut self) {
        let left = WRITES_HELD.with(|held| {
            held.set(held.get().saturating_sub(1));
            held.get()
        });
        if left == 0 {
            let_next_writer_in();
            KEPT.with(|kept| *kept.borrow_mut() = None);
        }
    }
}

/// [`git`] on the worktree's shared index, tried again while another git
/// process holds `index.lock` (a person's `git status`, an editor): up to
/// about ten seconds. A lock lore's own git left behind when it was killed
/// (see [`clear_orphan_lock`]) is removed.
fn git_waiting(root: &Path, args: &[&str], input: Option<&[u8]>, env: &[(&str, &str)]) -> Result<Output> {
    let started = std::time::Instant::now();
    // before this write puts its own mark over the killed one's
    clear_orphan_lock(root);
    loop {
        let output = on_index(root, || git(root, args, input, env, false))?;
        let busy = !output.ok() && String::from_utf8_lossy(&output.stderr).contains("index.lock");
        if !busy || started.elapsed() >= std::time::Duration::from_secs(10) {
            return Ok(output);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// [`index_file`] where the write in progress knows it; no process.
pub(crate) fn index_of_write(root: &Path) -> Option<PathBuf> {
    kept(root, |kept| kept.index.clone())
}

/// The index of the worktree at `root` (`.git/index`, or a linked
/// worktree's own), absolute.
pub fn index_file(root: &Path) -> Option<PathBuf> {
    if let Some(index) = index_of_write(root) {
        return Some(index);
    }
    let output = git(root, &["rev-parse", "--path-format=absolute", "--git-path", "index"], None, &[], false).ok().filter(Output::ok)?;
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!text.is_empty()).then(|| PathBuf::from(text))
}

/// lore's mark beside an index: one of lore's git commands may be writing it.
fn index_mark(index: &Path) -> PathBuf {
    index.with_file_name("codelore-index.mark")
}

/// Runs a git command that may write the shared index with lore's mark
/// beside it. A process killed in the middle (an agent's tool timeout kills
/// the whole tree) leaves the mark, and git's `index.lock` with it.
fn on_index<T>(root: &Path, body: impl FnOnce() -> T) -> T {
    let mark = index_file(root).map(|index| index_mark(&index));
    if let Some(mark) = &mark {
        let _ = std::fs::write(mark, std::process::id().to_string());
    }
    let result = body();
    if let Some(mark) = &mark {
        let _ = std::fs::remove_file(mark);
    }
    result
}

/// How long after lore's mark an `index.lock` counts as made by lore's git.
const ORPHAN_WINDOW: std::time::Duration = std::time::Duration::from_secs(60);

/// How long an `index.lock` must sit untouched before lore takes it for
/// dead: git holds it for a moment while it writes the index.
const ORPHAN_AGE: std::time::Duration = std::time::Duration::from_secs(5);

/// Removes an `index.lock` that lore's own git left when its process was
/// killed: lore's mark is still there (only a write holding [`WriteLock`]
/// makes one, so its maker is gone), the lock was made within a minute of
/// the mark and nobody has touched it for five seconds. A lock any other
/// git holds is left alone. Says whether it removed one.
pub fn clear_orphan_lock(root: &Path) -> bool {
    if WRITES_HELD.with(|held| held.get()) == 0 {
        return false;
    }
    let Some(index) = index_file(root) else { return false };
    let mark = index_mark(&index);
    let lock = index.with_file_name("index.lock");
    let modified = |path: &Path| std::fs::metadata(path).and_then(|meta| meta.modified()).ok();
    let (Some(marked), Some(locked)) = (modified(&mark), modified(&lock)) else { return false };
    let after_mark = locked.duration_since(marked).map_or_else(|early| early.duration() <= std::time::Duration::from_secs(2), |late| late <= ORPHAN_WINDOW);
    let idle = std::time::SystemTime::now().duration_since(locked).is_ok_and(|age| age >= ORPHAN_AGE);
    if !(after_mark && idle) {
        return false;
    }
    let removed = std::fs::remove_file(&lock).is_ok();
    let _ = std::fs::remove_file(&mark);
    if removed {
        eprintln!("lore: removed {}, left by a lore write that was killed", lock.display());
    }
    removed
}

/// The lore files whose entry in the worktree's index differs from HEAD:
/// what the next plain `git commit` would commit with them. `(status, path)`
/// as `git diff --cached --name-status` gives them.
pub fn staged_lore(root: &Path, dir: &Path) -> Vec<(String, String)> {
    let dir = dir.to_string_lossy();
    let Ok(output) = git(root, &["diff", "--cached", "--name-status", "--no-renames", "HEAD", "--", dir.as_ref()], None, &[], false) else { return Vec::new() };
    if !output.ok() {
        return Vec::new();
    }
    String::from_utf8_lossy(&output.stdout).lines().filter_map(|line| line.split_once('\t')).map(|(status, path)| (status.to_owned(), path.to_owned())).collect()
}

/// Where git saw `old` go: the new path of the rename in the commit that took
/// `old` away, when that commit renamed it. Two git processes.
pub fn renamed_to(root: &Path, old: &str) -> Option<String> {
    let out = git(root, &["log", "-1", "--format=%H", "--diff-filter=D", "--", old], None, &[], false).ok().filter(Output::ok)?;
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if sha.is_empty() {
        return None;
    }
    let parent = format!("{sha}^");
    let out = git(root, &["diff", "--name-status", "-M", "-z", &parent, &sha], None, &[], false).ok().filter(Output::ok)?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let fields: Vec<&str> = text.split('\0').collect();
    let mut at = 0;
    while at < fields.len() {
        if fields[at].starts_with('R') || fields[at].starts_with('C') {
            if fields.get(at + 1) == Some(&old) {
                return fields.get(at + 2).map(|new| (*new).to_owned());
            }
            at += 3;
        } else {
            at += 2;
        }
    }
    None
}

/// Counts git processes by their first argument while `body` runs.
pub fn count_calls<T>(body: impl FnOnce() -> T) -> (T, Vec<String>) {
    CALLS.with(|calls| *calls.borrow_mut() = Some(Vec::new()));
    let value = body();
    let calls = CALLS.with(|calls| calls.borrow_mut().take().unwrap_or_default());
    (value, calls)
}

pub fn out(root: &Path, args: &[&str], input: Option<&[u8]>, env: &[(&str, &str)]) -> Result<String> {
    Ok(git(root, args, input, env, true)?.text())
}

pub fn toplevel(start: &Path) -> Option<PathBuf> {
    let output = git(start, &["rev-parse", "--show-toplevel"], None, &[], false).ok()?;
    output.ok().then(|| PathBuf::from(output.text()))
}

pub fn head(root: &Path) -> Option<String> {
    let output = git(root, &["rev-parse", "--verify", "-q", "HEAD^{commit}"], None, &[], false).ok()?;
    Some(output.text()).filter(|text| !text.is_empty())
}

pub fn reference(root: &Path, name: &str) -> Option<String> {
    let spec = format!("{name}^{{commit}}");
    let output = git(root, &["rev-parse", "--verify", "-q", &spec], None, &[], false).ok()?;
    Some(output.text()).filter(|text| !text.is_empty())
}

pub fn blob(root: &Path, rev: Option<&str>, path: &str) -> Option<Vec<u8>> {
    let rev = rev?;
    if let Some(bytes) = kept(root, |kept| kept.tree.as_ref().filter(|(at, _, _)| at == rev).and_then(|(_, _, files)| files.get(path).map(|bytes| bytes.to_vec()))) {
        return Some(bytes);
    }
    let spec = format!("{rev}:{path}");
    let output = git(root, &["cat-file", "blob", &spec], None, &[], false).ok()?;
    output.ok().then_some(output.stdout)
}

/// The bytes of every `paths` at `rev`, by path, in one `git cat-file --batch`:
/// a process per file cost about a second each on a busy Windows tree (105
/// files, a minute). A path `rev` does not have is None - missing, not empty.
pub fn blobs(root: &Path, rev: &str, paths: &[String]) -> Result<BTreeMap<String, Option<Vec<u8>>>> {
    let mut result = BTreeMap::new();
    let asked: Vec<&String> = paths.iter().filter(|path| !path.contains('\n')).collect();
    if asked.is_empty() {
        return Ok(result);
    }
    let input: String = asked.iter().map(|path| format!("{rev}:{path}\n")).collect();
    let output = git(root, &["cat-file", "--batch"], Some(input.as_bytes()), &[], true)?;
    let data = output.stdout;
    let mut at = 0;
    for path in asked {
        let line_end = data[at..].iter().position(|b| *b == b'\n').map(|n| at + n).ok_or_else(|| LoreError::new(format!("git cat-file --batch ended early, at {path}")))?;
        let header = String::from_utf8_lossy(&data[at..line_end]).into_owned();
        at = line_end + 1;
        // `<sha> <type> <size>`, or `<spec> missing` / `<spec> ambiguous`.
        let mut fields = header.rsplitn(3, ' ');
        let (size, kind) = (fields.next().unwrap_or(""), fields.next().unwrap_or(""));
        match size.parse::<usize>() {
            Ok(size) if !header.ends_with(" missing") && !header.ends_with(" ambiguous") => {
                if at + size > data.len() {
                    return Err(LoreError::new(format!("git cat-file --batch: {path} is cut short")));
                }
                let bytes = data[at..at + size].to_vec();
                at += size + 1; // the content, then its newline
                result.insert(path.clone(), (kind == "blob").then_some(bytes));
            }
            _ => {
                result.insert(path.clone(), None);
            }
        }
    }
    Ok(result)
}

/// Each object name (`<sha>^{commit}`, `<rev>:<path>`) to the full hash it
/// names, or None - one `git cat-file` for all of them.
pub fn resolve(root: &Path, specs: &[String]) -> BTreeMap<String, Option<String>> {
    let mut unique: Vec<&String> = Vec::new();
    for spec in specs.iter().filter(|spec| !spec.contains('\n')) {
        if !unique.contains(&spec) {
            unique.push(spec);
        }
    }
    let mut result = BTreeMap::new();
    if unique.is_empty() {
        return result;
    }
    let input: String = unique.iter().map(|spec| format!("{spec}\n")).collect();
    let lines: Vec<String> = match git(root, &["cat-file", "--batch-check=%(objectname)"], Some(input.as_bytes()), &[], false) {
        Ok(output) => String::from_utf8_lossy(&output.stdout).lines().map(str::to_owned).collect(),
        Err(_) => Vec::new(),
    };
    for (index, spec) in unique.iter().enumerate() {
        let found = lines.get(index).map(|line| line.trim().to_owned()).filter(|line| !line.contains(' ') && !line.is_empty());
        result.insert((*spec).clone(), found);
    }
    result
}

pub fn commits_exist(root: &Path, shas: &[String]) -> BTreeMap<String, bool> {
    let specs: Vec<String> = shas.iter().map(|sha| format!("{sha}^{{commit}}")).collect();
    let found = resolve(root, &specs);
    shas.iter().map(|sha| (sha.clone(), found.get(&format!("{sha}^{{commit}}")).is_some_and(Option::is_some))).collect()
}

pub fn files_at(root: &Path, rev: Option<&str>, paths: &[String]) -> BTreeMap<String, bool> {
    let Some(rev) = rev else { return paths.iter().map(|path| (path.clone(), false)).collect() };
    let specs: Vec<String> = paths.iter().map(|path| format!("{rev}:{path}")).collect();
    let found = resolve(root, &specs);
    paths.iter().map(|path| (path.clone(), found.get(&format!("{rev}:{path}")).is_some_and(Option::is_some))).collect()
}

/// The paths each commit changed against its parents (all of them for a root
/// commit), by the hash as given. Commits that do not exist are absent.
pub fn files_touched(root: &Path, shas: &[String]) -> BTreeMap<String, BTreeSet<String>> {
    let specs: Vec<String> = shas.iter().map(|sha| format!("{sha}^{{commit}}")).collect();
    let names = resolve(root, &specs);
    let full: BTreeMap<&String, Option<String>> = shas.iter().map(|sha| (sha, names.get(&format!("{sha}^{{commit}}")).cloned().flatten())).collect();
    let wanted: BTreeSet<String> = full.values().flatten().cloned().collect();
    let mut touched: BTreeMap<String, BTreeSet<String>> = wanted.iter().map(|hash| (hash.clone(), BTreeSet::new())).collect();
    if !wanted.is_empty() {
        let input: String = wanted.iter().map(|hash| format!("{hash}\n")).collect();
        if let Ok(output) = git(root, &["diff-tree", "--stdin", "-r", "-m", "--root", "--name-only", "--no-renames"], Some(input.as_bytes()), &[], false) {
            let mut current: Option<String> = None;
            for line in String::from_utf8_lossy(&output.stdout).lines() {
                if touched.contains_key(line) {
                    current = Some(line.to_owned());
                } else if let (false, Some(current)) = (line.is_empty(), &current) {
                    touched.get_mut(current).map(|set| set.insert(line.to_owned()));
                }
            }
        }
    }
    full.into_iter().filter_map(|(sha, hash)| hash.map(|hash| (sha.clone(), touched.get(&hash).cloned().unwrap_or_default()))).collect()
}

pub fn user_name(root: &Path) -> String {
    // A write asks git who commits anyway, and that answer holds the name.
    if kept(root, |_| Some(())).is_some() {
        if let Some(name) = vars(root).lines().rev().find_map(|line| line.strip_prefix("user.name=")) {
            return name.trim().to_owned();
        }
    }
    git(root, &["config", "user.name"], None, &[], false).map(|output| output.text()).unwrap_or_default()
}

pub fn current_branch(root: &Path) -> Option<String> {
    let output = git(root, &["symbolic-ref", "-q", "HEAD"], None, &[], false).ok()?;
    output.text().strip_prefix("refs/heads/").map(str::to_owned)
}

pub fn touched_since(root: &Path, since: &str, paths: &[String]) -> bool {
    if paths.is_empty() {
        return false;
    }
    let since = format!("--since={since}");
    let mut args = vec!["log", "-1", "--format=%H", since.as_str(), "--"];
    args.extend(paths.iter().map(String::as_str));
    git(root, &args, None, &[], false).is_ok_and(|output| !output.text().is_empty())
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Written {
    pub commit: Option<String>,
    pub notes: Vec<String>,
}

/// The files' old bytes and the revision they were read at (None: the working
/// tree), to the new bytes of every file that changes.
pub type Transform<'a> = dyn FnMut(&BTreeMap<String, Option<Vec<u8>>>, Option<&str>) -> Result<BTreeMap<String, Vec<u8>>> + 'a;

/// The commit's author, when the store is Zerus's own private repository
/// (`private.rs`): the writer by name.
#[derive(Clone, Debug, Default)]
pub struct Identity {
    pub name: String,
    pub email: String,
}

fn identity_env(identity: Option<&Identity>) -> Vec<(&'static str, String)> {
    match identity {
        None => Vec::new(),
        Some(identity) => vec![
            ("GIT_AUTHOR_NAME", identity.name.clone()),
            ("GIT_AUTHOR_EMAIL", identity.email.clone()),
            ("GIT_COMMITTER_NAME", identity.name.clone()),
            ("GIT_COMMITTER_EMAIL", identity.email.clone()),
        ],
    }
}

pub fn message(subject: &str, body: &str, trailers: &[String]) -> Vec<u8> {
    let mut text = format!("{}\n", subject.trim());
    if !body.trim().is_empty() {
        text.push_str(&format!("\n{}\n", body.trim()));
    }
    if !trailers.is_empty() {
        text.push_str(&format!("\n{}\n", trailers.join("\n")));
    }
    text.into_bytes()
}

pub fn write_none(root: &Path, paths: &[String], transform: &mut Transform) -> Result<Written> {
    let old: BTreeMap<String, Option<Vec<u8>>> = paths.iter().map(|path| (path.clone(), read_live(root, path))).collect();
    let new = transform(&old, None)?;
    for (path, data) in &new {
        write_or_refuse(root, path, data)?;
    }
    Ok(Written { commit: None, notes: vec!["written to the working tree; not committed (commit.mode = none)".into()] })
}

pub fn write_plain(root: &Path, paths: &[String], transform: &mut Transform, subject: &str, body: &str, trailers: &[String], identity: Option<&Identity>) -> Result<Written> {
    let old: BTreeMap<String, Option<Vec<u8>>> = paths.iter().map(|path| (path.clone(), read_live(root, path))).collect();
    let new = transform(&old, None)?;
    if new.is_empty() {
        return Ok(Written { commit: None, notes: vec!["nothing changed".into()] });
    }
    for (path, data) in &new {
        write_or_refuse(root, path, data)?;
    }
    let changed: Vec<&str> = new.keys().map(String::as_str).collect();
    let add = || -> Result<()> {
        let mut add = vec!["add", "--"];
        add.extend(&changed);
        let added = git_waiting(root, &add, None, &[])?;
        if !added.ok() {
            return Err(LoreError::new(format!("git add failed; the change is in the working tree: {}", String::from_utf8_lossy(&added.stderr).trim())));
        }
        Ok(())
    };
    let text = message(subject, body, trailers);
    // `commit --only` takes a file git tracks from the working tree itself.
    let tracked = changed.iter().all(|path| old.get(*path).is_some_and(Option::is_some));
    if !tracked {
        add()?;
    }
    // git waits for its own housekeeping on Windows, now and then for half a
    // minute; it is started after the commit instead, and not waited for.
    let mut commit = vec!["-c", "maintenance.auto=false", "commit", "--only", "-q", "-F", "-", "--"];
    commit.extend(&changed);
    let env = identity_env(identity);
    let env: Vec<(&str, &str)> = env.iter().map(|(key, value)| (*key, value.as_str())).collect();
    let mut output = git_waiting(root, &commit, Some(&text), &env)?;
    if !output.ok() && tracked {
        let mut listed = vec!["ls-files", "--error-unmatch", "--"];
        listed.extend(&changed);
        if !git(root, &listed, None, &[], false)?.ok() {
            // the file was there, but git did not know it
            add()?;
            output = git_waiting(root, &commit, Some(&text), &env)?;
        }
    }
    if !output.ok() {
        let err = if output.stderr.is_empty() { &output.stdout } else { &output.stderr };
        return Err(LoreError::new(format!("the commit failed; the change is in the working tree: {}", String::from_utf8_lossy(err).trim())));
    }
    upkeep(root);
    Ok(Written { commit: head(root), notes: Vec::new() })
}

/// The housekeeping `git commit` ends with, unless the user turned it off,
/// left running on its own.
fn upkeep(root: &Path) {
    const RUN: &str = "alias.lore-upkeep=!test \"$(git config --type=bool maintenance.auto)\" = false || git maintenance run --auto --quiet";
    let _ = command(root, &["-c", RUN, "lore-upkeep"], &[]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
}

fn sha1_name(data: &[u8]) -> String {
    use sha1::{Digest, Sha1};
    let mut hash = Sha1::new();
    hash.update(format!("blob {}\0", data.len()));
    hash.update(data);
    hash.finalize().iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The name git gives `data` as a blob, without a process where it can.
fn blob_name(root: &Path, data: &[u8]) -> Result<String> {
    if kept(root, |kept| kept.sha1.then_some(())).is_some() {
        return Ok(sha1_name(data));
    }
    out(root, &["hash-object", "--no-filters", "--stdin"], Some(data), &[])
}

/// Where a commit waits between being built and becoming the branch's tip. A
/// killed write leaves it behind; the next one writes over it.
const PENDING: &str = "refs/codelore/pending";

/// `git var -l`, asked once per write; empty when git refuses.
fn vars(root: &Path) -> String {
    if let Some(text) = kept(root, |kept| kept.vars.clone()) {
        return text;
    }
    let text = git(root, &["var", "-l"], None, &[], false).ok().filter(Output::ok).map(|output| String::from_utf8_lossy(&output.stdout).into_owned()).unwrap_or_default();
    kept(root, |kept| {
        kept.vars = Some(text.clone());
        Some(())
    });
    text
}

/// The author and committer lines git would sign a commit with now.
fn signatures(root: &Path, env: &[(&str, &str)]) -> Result<(String, String)> {
    let text = if env.is_empty() { vars(root) } else { String::new() };
    let ask = |name: &str| -> Result<String> {
        // after the configuration, whose values could hold such a line
        match text.lines().rev().find_map(|line| line.strip_prefix(name)?.strip_prefix('=')) {
            Some(value) if !value.is_empty() => Ok(value.to_owned()),
            _ => out(root, &["var", name], None, env),
        }
    };
    Ok((ask("GIT_AUTHOR_IDENT")?, ask("GIT_COMMITTER_IDENT")?))
}

/// Commits `files` on top of `base` as [`PENDING`], without an index: git
/// reads and writes only the folders on the way to them, so the cost does not
/// grow with the repository (`read-tree` of 100 000 files took 1.6 s).
fn build_commit(root: &Path, base: Option<&str>, files: &BTreeMap<String, Vec<u8>>, text: &[u8], env: &[(&str, &str)]) -> Result<String> {
    let (author, committer) = signatures(root, env)?;
    let mut input = format!("feature done\ncommit {PENDING}\nmark :1\nauthor {author}\ncommitter {committer}\ndata {}\n", text.len()).into_bytes();
    input.extend(text);
    input.push(b'\n');
    if let Some(base) = base {
        input.extend(format!("from {base}\n").bytes());
    }
    for (path, data) in files {
        let path = path.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n");
        input.extend(format!("M 100644 inline \"{path}\"\ndata {}\n", data.len()).bytes());
        input.extend(data);
        input.push(b'\n');
    }
    input.extend(b"get-mark :1\ndone\n");
    // Loose objects as other git commands write, whatever the user's
    // transfer.unpackLimit says: not a pack for every record.
    let commit = out(root, &["-c", "fastimport.unpackLimit=100", "fast-import", "--quiet", "--force"], Some(&input), &[])?;
    if commit.len() < 40 || !commit.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(LoreError::new(format!("git fast-import named no commit: {commit}")));
    }
    Ok(commit)
}

/// The tip of `branch` and whether the working tree at `root` is on it, in
/// one process. None when there is no such branch yet. The answer is left for
/// the write that follows ([`write_shared`] takes it for its first try; a
/// branch that moved since fails the compare-and-swap).
pub fn branch_tip(root: &Path, branch: &str) -> Option<(String, bool)> {
    let text = String::from_utf8_lossy(&git(root, &["for-each-ref", "--format=%(HEAD)%(objectname)", &format!("refs/heads/{branch}")], None, &[], false).ok()?.stdout).into_owned();
    let line = text.lines().next()?;
    let name = line.trim_start_matches(['*', ' ']);
    let found = (!name.is_empty()).then(|| (name.to_owned(), line.starts_with('*')))?;
    kept(root, |kept| {
        kept.tip = Some((branch.to_owned(), found.0.clone(), found.1));
        Some(())
    });
    Some(found)
}

/// The branch's files plus this change as a new commit, moved by
/// compare-and-swap. `before_update` runs once before the first move (tests
/// use it to move the branch underneath).
#[allow(clippy::too_many_arguments)]
pub fn write_shared(
    root: &Path,
    branch: &str,
    paths: &[String],
    transform: &mut Transform,
    subject: &str,
    body: &str,
    trailers: &[String],
    tries: usize,
    mut before_update: Option<&mut dyn FnMut()>,
    identity: Option<&Identity>,
) -> Result<Written> {
    let _lock = WriteLock::take(root)?;
    // Steps 1-4 need only the branch. Step 5 brings up the live file of the
    // working tree that has the branch checked out: this one, another worktree
    // of the repository (a linked worktree on a feature branch writes to
    // `main`, which the main checkout has), or none.
    let known = kept(root, |kept| kept.tip.take().filter(|(of, _, _)| of == branch).map(|(_, name, here)| (name, here)));
    let mut tip = known.or_else(|| branch_tip(root, branch));
    let current = if tip.as_ref().is_some_and(|(_, here)| *here) { Some(branch.to_owned()) } else { current_branch(root) };
    let away = current.as_deref() != Some(branch);
    let live_root = if away { checked_out_at(root, branch) } else { Some(root.to_path_buf()) };
    if away && tip.is_none() {
        let at = current.map_or_else(|| "detached".to_owned(), |name| format!("`{name}`"));
        return Err(LoreError::new(format!(
            "commit.mode is shared-tree on `{branch}`, but there is no branch `{branch}` and HEAD is {at} - create `{branch}`, or set commit.branch in lore.toml to the branch lore writes to"
        )));
    }
    let mut notes = Vec::new();
    let text = message(subject, body, trailers);
    let mut last_err = String::new();
    let env = identity_env(identity);
    let env: Vec<(&str, &str)> = env.iter().map(|(key, value)| (*key, value.as_str())).collect();
    for attempt in 0..tries {
        let base = tip.take().map(|(name, _)| name).or_else(|| reference(root, &format!("refs/heads/{branch}")));
        let old: BTreeMap<String, Option<Vec<u8>>> = paths.iter().map(|path| (path.clone(), blob(root, base.as_deref(), path))).collect();
        let new = transform(&old, base.as_deref())?;
        if new.is_empty() {
            return Ok(Written { commit: None, notes: vec!["nothing changed".into()] });
        }
        let commit = build_commit(root, base.as_deref(), &new, &text, &env)?;
        if let Some(hook) = before_update.take() {
            hook();
        }
        let target = format!("refs/heads/{branch}");
        let old_value = base.clone().unwrap_or_else(|| "0".repeat(commit.len()));
        let moves = format!("update {target} {commit} {old_value}\ndelete {PENDING}\n");
        let update = git(root, &["update-ref", "--stdin"], Some(moves.as_bytes()), &[], false)?;
        if update.ok() {
            if let Some(live_root) = &live_root {
                notes.extend(sync_live(live_root, &old, &new)?);
            }
            if away {
                let at = current.as_deref().map_or_else(|| "detached".to_owned(), |name| format!("`{name}`"));
                let there = match &live_root {
                    Some(dir) => format!("its live files are in {}", dir.display()),
                    None => "no working tree has it checked out".to_owned(),
                };
                notes.push(format!("HEAD is {at}: the commit went to `{branch}` ({there}); this working tree's lore files get it when `{branch}` is merged in"));
            }
            return Ok(Written { commit: Some(commit), notes });
        }
        last_err = String::from_utf8_lossy(&update.stderr).trim().to_owned();
        notes.push(format!("`{branch}` moved while writing (try {}); built again on the new head", attempt + 1));
    }
    let _ = git(root, &["update-ref", "-d", PENDING], None, &[], false);
    Err(LoreError::new(format!("`{branch}` kept moving; nothing was committed after {tries} tries: {last_err}")))
}

/// The working tree of this repository that has `branch` checked out, if any.
pub fn checked_out_at(root: &Path, branch: &str) -> Option<PathBuf> {
    let listed = git(root, &["worktree", "list", "--porcelain"], None, &[], false).ok()?.text();
    let target = format!("branch refs/heads/{branch}");
    listed.split("\n\n").find_map(|block| {
        let mut lines = block.lines();
        let path = lines.next()?.strip_prefix("worktree ")?;
        block.lines().any(|line| line == target).then(|| PathBuf::from(path))
    })
}

/// Bring each live file, and its entry in the shared index, to the new blob -
/// only where they still held the old one, or an older version of the same
/// file (a copy an earlier sync could not replace). Anything else is somebody's
/// edit.
fn sync_live(root: &Path, old: &BTreeMap<String, Option<Vec<u8>>>, new: &BTreeMap<String, Vec<u8>>) -> Result<Vec<String>> {
    let mut notes = Vec::new();
    for (path, data) in new {
        let live = read_live(root, path);
        let before = old.get(path).cloned().flatten();
        let flat = live.as_ref().map(|bytes| crlf_to_lf(bytes));
        let same = (live.is_none() && before.is_none()) || (live.is_some() && before.is_some() && flat == before);
        let lagging = !same && flat.as_ref().is_some_and(|flat| is_past_version(root, path, flat));
        if !(same || lagging) {
            notes.push(format!("{path}: the working tree holds an edit that is not in HEAD; left as it was - the commit has the change, the live file does not"));
            continue;
        }
        if !write_live(root, path, data) {
            notes.push(format!("{path}: another process holds the live file, so it could not be replaced; the commit has the change, and the next write brings the file up to date"));
            continue;
        }
        notes.extend(refresh_index_entry(root, path, before.as_deref(), data, if lagging { flat.as_deref() } else { None })?);
        if lagging {
            notes.push(format!("{path}: the live file was an older version of itself; brought up to date"));
        }
    }
    Ok(notes)
}

fn crlf_to_lf(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\r' && bytes.get(index + 1) == Some(&b'\n') {
            index += 1;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    out
}

/// Whether `data` is what `path` held at one of its last `depth` commits.
fn is_past_version(root: &Path, path: &str, data: &[u8]) -> bool {
    let Ok(sha) = blob_name(root, data) else { return false };
    let Ok(output) = git(root, &["log", "-n500", "--format=", "--raw", "--no-abbrev", "HEAD", "--", path], None, &[], false) else { return false };
    String::from_utf8_lossy(&output.stdout).lines().filter(|line| line.starts_with(':')).any(|line| {
        let parts: Vec<&str> = line.split_whitespace().collect();
        parts.get(2) == Some(&sha.as_str()) || parts.get(3) == Some(&sha.as_str())
    })
}

/// Brings the index entry of `path` to `data` where it held what lore wrote
/// before; a note when the index could not be written.
fn refresh_index_entry(root: &Path, path: &str, before: Option<&[u8]>, data: &[u8], also: Option<&[u8]>) -> Result<Option<String>> {
    let listed = git(root, &["ls-files", "-s", "--", path], None, &[], false)?.text();
    let mut ours: BTreeSet<Option<String>> = BTreeSet::new();
    if before.is_none() {
        ours.insert(None);
    }
    for bytes in [before, also].into_iter().flatten() {
        ours.insert(Some(blob_name(root, bytes)?));
    }
    let staged = listed.split_whitespace().nth(1).map(str::to_owned);
    if !ours.contains(&staged) {
        return Ok(None); // somebody staged something there
    }
    let sha = blob_name(root, data)?;
    let info = format!("100644,{sha},{path}");
    let updated = git_waiting(root, &["update-index", "--add", "--cacheinfo", &info], None, &[])?;
    if !updated.ok() {
        // Left as it is, the index holds the file as it was before this
        // commit (or not at all): a plain `git commit` would undo the record.
        return Ok(Some(format!(
            "{path}: the index could not be updated ({}); it still holds the file as before this commit, so a plain `git commit` would undo it - `git reset -q -- {path}` brings the index to HEAD",
            String::from_utf8_lossy(&updated.stderr).trim()
        )));
    }
    Ok(None)
}

/// Pushes `commit`, made on `branch`, after letting the next writer in: the
/// push talks to a server, and nobody else's write has to wait for it. Pushes
/// themselves go one at a time; the one before may have carried this commit.
pub fn push_commit(root: &Path, remote: &str, branch: &str, commit: &str) -> Option<String> {
    let lock = kept(root, |kept| kept.common.clone()).and_then(|common| open_lock(&common.join("codelore-push.lock")));
    let_next_writer_in();
    if let Some(lock) = &lock {
        if fs2::FileExt::try_lock_exclusive(lock).is_err() {
            wait_for(lock);
            let there = format!("refs/remotes/{remote}/{branch}");
            if git(root, &["merge-base", "--is-ancestor", commit, &there], None, &[], false).is_ok_and(|output| output.ok()) {
                return None;
            }
        }
    }
    // the lock goes with the file, at the end
    push(root, remote, branch)
}

pub fn push(root: &Path, remote: &str, branch: &str) -> Option<String> {
    match git(root, &["push", "-q", remote, branch], None, &[], false) {
        Ok(output) if output.ok() => None,
        Ok(output) => {
            let err = if output.stderr.is_empty() { output.stdout } else { output.stderr };
            Some(String::from_utf8_lossy(&err).trim().to_owned())
        }
        Err(error) => Some(error.to_string()),
    }
}

pub fn read_live(root: &Path, relative: &str) -> Option<Vec<u8>> {
    let path = root.join(relative);
    if path.is_file() { std::fs::read(path).ok() } else { None }
}

/// About four seconds in all.
const REPLACE_TRIES: u32 = 12;

thread_local! {
    /// Tests: every replace of a live file fails as a held file does on
    /// Windows, without the waits (CodeLore's tests mock `os.replace`).
    static HELD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// While `body` runs, every live file counts as held by another process.
pub fn with_held_files<T>(body: impl FnOnce() -> T) -> T {
    HELD.with(|held| held.set(true));
    let value = body();
    HELD.with(|held| held.set(false));
    value
}

/// Writes a live file whole through a temporary beside it. On Windows a file
/// another process has open cannot be replaced; that is retried, and if it
/// never frees, the temporary goes and false says the file was left as it was.
pub fn write_live(root: &Path, relative: &str, data: &[u8]) -> bool {
    let path = root.join(relative);
    if data.is_empty() {
        if path.exists() {
            let _ = std::fs::remove_file(&path);
        }
        return true;
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    let temp = path.with_file_name(format!("{name}.lore-tmp"));
    if std::fs::write(&temp, data).is_err() {
        return false;
    }
    let held = HELD.with(std::cell::Cell::get);
    for attempt in 0..REPLACE_TRIES {
        if !held && std::fs::rename(&temp, &path).is_ok() {
            return true;
        }
        if !held {
            std::thread::sleep(std::time::Duration::from_millis(50 * u64::from(attempt + 1)));
        }
    }
    let _ = std::fs::remove_file(&temp);
    false
}

fn write_or_refuse(root: &Path, relative: &str, data: &[u8]) -> Result<()> {
    if write_live(root, relative, data) {
        Ok(())
    } else {
        Err(LoreError::new(format!("{relative}: another process holds the file, so it could not be replaced; nothing was committed - try again when it is free")))
    }
}
