//! Which files the code map holds, and each one's content key: git's blob id.
//! Tracked files take the id git already has; a file changed in the working
//! tree, or untracked and not ignored, is hashed the way git would.
use super::lang::{detect, Lang};
use crate::config::Config;
use crate::LoreError;
use sha1::{Digest, Sha1};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, Metadata};
use std::io::{self, Read};
use std::path::Path;
use std::process::Command;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub path: String,
    pub blob: String,
    pub lang: Lang,
}

fn git(root: &Path, args: &[&str]) -> Result<Vec<u8>, LoreError> {
    git_scoped(root, args, None)
}

fn git_scoped(root: &Path, args: &[&str], pathspec: Option<&str>) -> Result<Vec<u8>, LoreError> {
    let mut command = Command::new("git");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let output = command
        .arg("-C")
        .arg(root)
        // A read must never take `index.lock`: `git status` refreshing the
        // index made a commit running beside it fail.
        .arg("--no-optional-locks")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(["--literal-pathspecs", "-c", "core.quotepath=off"])
        .args(args)
        .args(pathspec.into_iter().flat_map(|prefix| ["--", prefix]))
        .output()
        .map_err(|error| LoreError::new(format!("atlas: git could not run: {error}")))?;
    if !output.status.success() {
        return Err(LoreError::new(format!("atlas: git {} failed: {}", args.join(" "), String::from_utf8_lossy(&output.stderr).trim())));
    }
    Ok(output.stdout)
}

/// Git's view always starts at the worktree. A scoped snapshot publishes
/// paths relative to its workspace while applying rules to Git paths.
struct GitScope<'a> {
    checkout: &'a Path,
    prefix: Option<String>,
}

impl<'a> GitScope<'a> {
    fn new(config: &'a Config) -> Result<Self, LoreError> {
        let Some(checkout) = config.atlas.checkout.as_deref() else {
            return Ok(Self { checkout: &config.root, prefix: None });
        };
        let path = config.root.strip_prefix(checkout).ok().and_then(Path::to_str)
            .filter(|path| !path.is_empty())
            .ok_or_else(|| LoreError::new("atlas: workspace is outside its Git checkout"))?;
        let path = if cfg!(windows) { path.replace('\\', "/") } else { path.to_owned() };
        Ok(Self { checkout, prefix: Some(format!("{path}/")) })
    }

    fn git(&self, args: &[&str]) -> Result<Vec<u8>, LoreError> {
        git_scoped(self.checkout, args, self.prefix.as_deref())
    }

    fn local_path<'b>(&self, path: &'b str) -> Option<&'b str> {
        self.prefix.as_deref().map_or(Some(path), |prefix| path.strip_prefix(prefix))
    }

    fn repo_path<'b>(&self, path: &'b str) -> Cow<'b, str> {
        self.prefix.as_deref().map_or(Cow::Borrowed(path), |prefix| Cow::Owned(format!("{prefix}{path}")))
    }
}

fn split_z(bytes: &[u8]) -> impl Iterator<Item = String> + '_ {
    bytes.split(|b| *b == 0).filter(|part| !part.is_empty()).map(|part| String::from_utf8_lossy(part).into_owned())
}

/// How the working tree differs from git's index.
#[derive(Debug, Default, PartialEq)]
pub struct Changes {
    /// Tracked, gone from the working tree.
    pub deleted: BTreeSet<String>,
    /// Tracked, its working copy differs from the index (or unmerged).
    pub modified: BTreeSet<String>,
    /// Not tracked and not ignored, file by file.
    pub untracked: Vec<String>,
}

/// One `git status` instead of `ls-files -d`, `-m` and `-o`: each of those
/// walks the whole working tree on its own (0.9, 1.4 and 0.35 s on a
/// 6 000-file checkout - most of every `lore atlas` call), status walks it once
/// and refreshes the index's stat cache as it goes.
///
/// Git LFS is left out: status starts it (ten processes, 0.5 s) to compare
/// assets, which the map does not hold. A source file under LFS whose time
/// changed then counts as modified and is read, which finds it as it was.
const STATUS_ARGS: &[&str] = &["-c", "filter.lfs.process=", "-c", "filter.lfs.clean=", "-c", "filter.lfs.required=false", "status", "--porcelain=v2", "-z", "--branch", "--untracked-files=all", "--ignore-submodules=all", "--no-renames"];

/// `git status` with the branch header (HEAD's commit), raw and parsed.
pub fn status(root: &Path) -> Result<(Vec<u8>, Changes), LoreError> {
    let raw = git(root, STATUS_ARGS)?;
    let changes = parse_status(&raw);
    Ok((raw, changes))
}

pub(super) fn changes(config: &Config) -> Result<Changes, LoreError> {
    let scope = GitScope::new(config)?;
    let changes = parse_status(&scope.git(STATUS_ARGS)?);
    if scope.prefix.is_none() {
        return Ok(changes);
    }
    let rebase = |path: String| scope.local_path(&path).map(str::to_owned);
    Ok(Changes {
        deleted: changes.deleted.into_iter().filter_map(rebase).collect(),
        modified: changes.modified.into_iter().filter_map(rebase).collect(),
        untracked: changes.untracked.into_iter().filter_map(rebase).collect(),
    })
}

/// The modification time of `path` in nanoseconds and its size, or zeros.
fn stamp(path: &Path) -> String {
    std::fs::metadata(path).map_or_else(
        |_| "-".to_owned(),
        |meta| format!("{}:{}", meta.len(), meta.modified().ok().and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |since| since.as_nanos())),
    )
}

/// The repository's Git directory, including the per-worktree admin directory.
pub(super) fn git_dir(root: &Path) -> std::path::PathBuf {
    let dot_git = root.join(".git");
    if let Ok(text) = std::fs::read_to_string(&dot_git) {
        if let Some(dir) = text.trim().strip_prefix("gitdir:") {
            let dir = Path::new(dir.trim());
            return root.join(dir);
        }
    }
    dot_git
}

/// A folder the quick check looks at.
#[derive(Clone, Debug, PartialEq)]
struct Folder {
    /// Its size and time when `names` was taken; another one lists it again.
    stamp: String,
    /// A hash of the names in it that matter to the map.
    names: String,
    /// Holds a file git lists. The others are folders git says nothing of
    /// (empty, or all ignored): a source file may still appear in one.
    listed: bool,
}

/// What the quick check compares the working tree with, kept in the map.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Seen {
    folders: BTreeMap<String, Folder>,
    /// Untracked files the map holds, or could.
    loose: BTreeSet<String>,
    /// The stamp of git's index file and a hash of the entries that matter.
    index: (String, String),
}

impl Seen {
    pub(super) fn parse(text: &str) -> Self {
        let mut seen = Self::default();
        for line in text.split('\n') {
            match line.split('\t').collect::<Vec<_>>()[..] {
                ["i", stamp, hash] => seen.index = (stamp.to_owned(), hash.to_owned()),
                ["u", path] => {
                    seen.loose.insert(path.to_owned());
                }
                [kind @ ("d" | "e"), stamp, names, path] => {
                    seen.folders.insert(path.to_owned(), Folder { stamp: stamp.to_owned(), names: names.to_owned(), listed: kind == "d" });
                }
                _ => {}
            }
        }
        seen
    }

    pub(super) fn text(&self) -> String {
        let mut out = format!("i\t{}\t{}\n", self.index.0, self.index.1);
        for path in &self.loose {
            out.push_str(&format!("u\t{path}\n"));
        }
        for (path, folder) in &self.folders {
            out.push_str(&format!("{}\t{}\t{}\t{path}\n", if folder.listed { "d" } else { "e" }, folder.stamp, folder.names));
        }
        out
    }

    /// Takes over what a scan found; false when that is not what the last
    /// [`Seen::print`] was taken over, so the print says nothing about it. A
    /// folder new to the scan has no names yet: a listing taken now could
    /// postdate the scan, so the next check takes it and scans once more.
    pub(super) fn follow(&mut self, scan: &Scan) -> bool {
        let known: BTreeSet<&String> = self.folders.iter().filter(|(_, folder)| folder.listed).map(|(path, _)| path).collect();
        let same = known.iter().copied().eq(scan.folders.iter()) && self.loose == scan.loose;
        if !same {
            self.folders.retain(|path, folder| {
                folder.listed = scan.folders.contains(path);
                folder.listed || !path.is_empty()
            });
            for path in &scan.folders {
                self.folders.entry(path.clone()).or_insert_with(|| Folder { stamp: String::new(), names: String::new(), listed: true });
            }
            self.loose = scan.loose.clone();
        }
        same
    }

    /// A cheap print of everything the map is built from, without walking the
    /// working tree: git's index (its entries are read again only when the
    /// file changed), `git diff-files` (tracked files whose working copy
    /// differs) and the known untracked files with their sizes and times, and
    /// the names in every folder, listed again only when the folder's time
    /// changed. Only what the map could hold counts: a saved asset, a commit
    /// of other files or a build output leaves the print as it was. Equal
    /// prints mean a scan would find nothing new.
    pub(super) fn print(&mut self, config: &Config, settings: &str) -> Result<String, LoreError> {
        let root = &config.root;
        let rules = SourceRules::load(config, root)?;
        let mut hasher = Sha1::new();
        hasher.update(settings.as_bytes());
        let index = stamp(&git_dir(root).join("index"));
        if index != self.index.0 || self.index.1.is_empty() {
            let mut entries = Sha1::new();
            for line in split_z(&git(root, &["ls-files", "-s", "-z"])?) {
                if line.split_once('\t').is_some_and(|(_, path)| rules.matters(path)) {
                    entries.update(line.as_bytes());
                    entries.update([0]);
                }
            }
            self.index = (index, format!("{:x}", entries.finalize()));
        }
        hasher.update(self.index.1.as_bytes());
        let changed: Vec<String> = split_z(&git(root, &["diff-files", "--name-only", "-z", "--ignore-submodules=all"])?).filter(|path| rules.matters(path)).collect();
        // An untracked file edited in place changes neither git's index nor its
        // folder's time: its own size and time are taken, file by file.
        for path in changed.iter().chain(&self.loose) {
            hasher.update(path.as_bytes());
            hasher.update(stamp(&root.join(path)).as_bytes());
        }
        self.look(root, &rules);
        for (path, folder) in &self.folders {
            hasher.update(path.as_bytes());
            hasher.update([0]);
            hasher.update(folder.names.as_bytes());
        }
        Ok(format!("{:x}", hasher.finalize()))
    }

    /// Lists every folder whose time changed, and the folders found in them
    /// that git does not list.
    fn look(&mut self, root: &Path, rules: &SourceRules) {
        let known: Vec<(&String, &Folder)> = self.folders.iter().collect();
        let stale: Vec<(String, bool, Option<Listing>)> = in_parallel(&known, |(path, folder)| {
            let now = stamp(&folder_path(root, path));
            (now != folder.stamp).then(|| ((*path).clone(), folder.listed, list_folder(root, path, now, rules)))
        }).into_iter().flatten().collect();
        let mut found = Vec::new();
        for (path, listed, listing) in stale {
            match listing {
                Some(listing) => {
                    found.extend(listing.folders);
                    self.folders.insert(path, Folder { stamp: listing.stamp, names: listing.names, listed });
                }
                None if listed => {
                    self.folders.insert(path, Folder { stamp: "-".to_owned(), names: "-".to_owned(), listed });
                }
                None => {
                    self.folders.remove(&path);
                }
            }
        }
        while let Some(path) = found.pop() {
            if self.folders.contains_key(&path) || rules.leaves_out(&path) {
                continue;
            }
            let now = stamp(&folder_path(root, &path));
            let Some(listing) = list_folder(root, &path, now, rules) else { continue };
            // Through folders that hold nothing but folders; not down into a
            // build's output, which git ignores as a whole.
            if !listing.files {
                found.extend(listing.folders);
            }
            self.folders.insert(path, Folder { stamp: listing.stamp, names: listing.names, listed: false });
        }
    }
}

fn folder_path(root: &Path, path: &str) -> std::path::PathBuf {
    if path.is_empty() { root.to_path_buf() } else { root.join(path) }
}

struct Listing {
    stamp: String,
    names: String,
    folders: Vec<String>,
    /// Whether it holds any file at all.
    files: bool,
}

/// The names in a folder that matter: folders, and files the map could hold.
/// `stamp` was taken before, so a file that comes meanwhile is seen next time.
fn list_folder(root: &Path, path: &str, stamp: String, rules: &SourceRules) -> Option<Listing> {
    let mut names = BTreeSet::new();
    let (mut folders, mut files) = (Vec::new(), false);
    for entry in fs::read_dir(folder_path(root, path)).ok()?.flatten() {
        let Ok(name) = entry.file_name().into_string() else { continue };
        let inside = if path.is_empty() { name.clone() } else { format!("{path}/{name}") };
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            if name != ".git" {
                names.insert(format!("{name}/"));
                folders.push(inside);
            }
        } else {
            files = true;
            if rules.matters(&inside) {
                names.insert(name);
            }
        }
    }
    let mut hasher = Sha1::new();
    for name in &names {
        hasher.update(name.as_bytes());
        hasher.update([0]);
    }
    Some(Listing { stamp, names: format!("{:x}", hasher.finalize()), folders, files })
}

/// `work` over `items` in order, on a few threads: asking Windows about a
/// file takes ~0.1 ms, and a large repository has tens of thousands.
fn in_parallel<T: Sync, R: Send>(items: &[T], work: impl Fn(&T) -> R + Sync) -> Vec<R> {
    in_parts(&items.chunks(256).collect::<Vec<_>>(), |part| part.iter().map(&work).collect())
}

/// [`in_parallel`], a part of the items at a time.
fn in_parts<T: Sync, R: Send>(parts: &[&[T]], work: impl Fn(&[T]) -> Vec<R> + Sync) -> Vec<R> {
    let threads = std::thread::available_parallelism().map_or(1, usize::from).min(8);
    if threads == 1 || parts.len() < 2 {
        return parts.iter().flat_map(|part| work(part)).collect();
    }
    std::thread::scope(|scope| {
        let work = &work;
        let running: Vec<_> = parts.chunks(parts.len().div_ceil(threads)).map(|share| scope.spawn(move || share.iter().flat_map(|part| work(part)).collect::<Vec<R>>())).collect();
        running.into_iter().flat_map(|part| part.join().expect("a scan thread")).collect()
    })
}

/// `git status --porcelain=v2 -z --no-renames` output: `1 XY ... <path>` for a
/// changed entry (Y is the working tree side), `u ... <path>` unmerged, `? <path>`
/// untracked. Paths are relative to the repository root and carry spaces.
pub fn parse_status(raw: &[u8]) -> Changes {
    let mut changes = Changes::default();
    let mut records = raw.split(|b| *b == 0).filter(|part| !part.is_empty()).map(|part| String::from_utf8_lossy(part).into_owned());
    while let Some(record) = records.next() {
        let path_after = |fields: usize| record.splitn(fields + 1, ' ').nth(fields).map(str::to_owned);
        match record.as_bytes().first() {
            Some(b'1') => {
                // 1 XY sub mH mI mW hH hI path
                let Some(path) = path_after(8) else { continue };
                match record.as_bytes().get(3) {
                    Some(b'D') => {
                        changes.deleted.insert(path);
                    }
                    Some(b'.') | None => {}
                    Some(_) => {
                        changes.modified.insert(path);
                    }
                }
            }
            Some(b'2') => {
                // a rename (only without --no-renames): the original path follows
                if let Some(path) = path_after(9) {
                    changes.modified.insert(path);
                }
                records.next();
            }
            Some(b'u') => {
                // u XY sub m1 m2 m3 mW h1 h2 h3 path
                if let Some(path) = path_after(10) {
                    changes.modified.insert(path);
                }
            }
            Some(b'?') => changes.untracked.push(record[2..].to_owned()),
            _ => {}
        }
    }
    changes
}

/// git's id of a blob with these bytes.
pub fn blob_id(bytes: &[u8]) -> String {
    let mut hasher = Sha1::new();
    hasher.update(format!("blob {}\0", bytes.len()).as_bytes());
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

/// `*` matches within a path part, `**` across parts; a pattern without one is
/// a path prefix.
pub fn excluded(path: &str, patterns: &[String]) -> bool {
    patterns.iter().filter_map(|pattern| Exclusion::parse(pattern)).any(|rule| rule.matches(path, true))
}

enum Exclusion {
    Prefix(String),
    Glob(regex::Regex),
}

impl Exclusion {
    fn parse(pattern: &str) -> Option<Self> {
        let pattern = atlas_rule_path(pattern);
        if pattern.is_empty() {
            return None;
        }
        if pattern.contains('*') {
            return glob(&pattern).map(Self::Glob);
        }
        Some(Self::Prefix(pattern.trim_end_matches('/').to_owned()))
    }

    fn matches(&self, path: &str, file_only: bool) -> bool {
        match self {
            Self::Prefix(prefix) => path == prefix || path.strip_prefix(prefix).is_some_and(|tail| tail.starts_with('/')),
            Self::Glob(regex) => file_only && regex.is_match(path),
        }
    }
}

fn atlas_rule_path(path: &str) -> String {
    path.trim().trim_start_matches("./").replace('\\', "/")
}

/// One line of a gitignore file.
struct Rule {
    regex: regex::Regex,
    negated: bool,
    dir_only: bool,
}

/// The patterns of `[atlas] exclude_file`, in gitignore's syntax: `#`
/// comments, `!` re-includes, a trailing `/` for folders only, a `/` at the
/// start or inside anchors to the file's folder, `*`, `?`, `**`, `[...]`.
/// The last pattern that matches decides; a file in a left-out folder stays
/// out, as in git.
#[derive(Default)]
struct Ignore {
    /// (the file's folder from the root, "" or "a/b/", its rules)
    sets: Vec<(String, Vec<Rule>)>,
}

impl Ignore {
    fn load(root: &Path, files: &[String]) -> Result<Self, LoreError> {
        let mut sets = Vec::new();
        for file in files {
            let relative = atlas_rule_path(file);
            let text = std::fs::read_to_string(root.join(&relative))
                .map_err(|error| LoreError::new(format!("atlas.exclude_file {relative}: {error}")))?;
            let base = relative.rsplit_once('/').map(|(dir, _)| format!("{dir}/")).unwrap_or_default();
            sets.push((base, text.lines().filter_map(rule).collect()));
        }
        Ok(Self { sets })
    }

    fn excludes(&self, path: &str, is_dir: bool) -> bool {
        self.sets.iter().any(|(base, rules)| {
            let Some(inside) = path.strip_prefix(base.as_str()) else { return false };
            // every folder on the way, shallow first: one left out holds its files out
            inside.match_indices('/').any(|(end, _)| decide(rules, &inside[..end], true)) ||
                decide(rules, inside, is_dir)
        })
    }
}

fn decide(rules: &[Rule], path: &str, is_dir: bool) -> bool {
    let mut out = false;
    for rule in rules {
        if (is_dir || !rule.dir_only) && rule.regex.is_match(path) {
            out = !rule.negated;
        }
    }
    out
}

fn rule(line: &str) -> Option<Rule> {
    let line = line.trim_end_matches('\r');
    let line = if line.ends_with("\\ ") { line } else { line.trim_end() };
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let (negated, line) = match line.strip_prefix('!') {
        Some(rest) => (true, rest),
        None => (false, line.strip_prefix("\\").unwrap_or(line)),
    };
    let dir_only = line.ends_with('/');
    let line = line.trim_end_matches('/');
    let anchored = line.contains('/');
    let line = line.trim_start_matches('/');
    if line.is_empty() {
        return None;
    }
    let chars: Vec<char> = line.chars().collect();
    let mut body = String::new();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '*' if chars.get(i + 1) == Some(&'*') => {
                let slash_after = chars.get(i + 2) == Some(&'/');
                let at_start = i == 0 || chars[i - 1] == '/';
                if at_start && slash_after {
                    body.push_str("(?:.*/)?");
                    i += 3;
                    continue;
                }
                body.push_str(".*");
                i += 2;
                continue;
            }
            '*' => body.push_str("[^/]*"),
            '?' => body.push_str("[^/]"),
            '[' => match chars[i..].iter().position(|&ch| ch == ']').filter(|&end| end > 1) {
                Some(end) => {
                    let class: String = chars[i + 1..i + end].iter().collect();
                    let class = class.strip_prefix('!').map(|rest| format!("^{rest}")).unwrap_or(class);
                    body.push('[');
                    body.push_str(&class.replace('\\', "\\\\"));
                    body.push(']');
                    i += end + 1;
                    continue;
                }
                None => body.push_str("\\["),
            },
            '\\' if i + 1 < chars.len() => {
                body.push_str(&regex::escape(&chars[i + 1].to_string()));
                i += 2;
                continue;
            }
            ch => body.push_str(&regex::escape(&ch.to_string())),
        }
        i += 1;
    }
    let pattern = if anchored { format!("^{body}$") } else { format!("^(?:.*/)?{body}$") };
    // a pattern matches a folder's contents through the folder (see `excludes`)
    regex::Regex::new(&pattern).ok().map(|regex| Rule { regex, negated, dir_only })
}

fn glob(pattern: &str) -> Option<regex::Regex> {
    let mut regex = String::from("^");
    let chars: Vec<char> = pattern.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '*' if chars.get(i + 1) == Some(&'*') => {
                regex.push_str(".*");
                i += 1;
            }
            '*' => regex.push_str("[^/]*"),
            '?' => regex.push_str("[^/]"),
            ch => regex.push_str(&regex::escape(&ch.to_string())),
        }
        i += 1;
    }
    regex.push('$');
    regex::Regex::new(&regex).ok()
}

pub(super) fn language(path: &str, include: &BTreeSet<String>) -> Option<Lang> {
    detect(path).or_else(|| {
        let ext = path.rsplit('/').next()?.rsplit_once('.')?.1.to_ascii_lowercase();
        include.contains(&ext).then_some(Lang::Text)
    })
}

pub(super) fn default_excluded(path: &str) -> bool {
    path.split('/').any(|part| matches!(part, "node_modules" | "target" | ".git" | "dist" | "build" | "__pycache__" | ".venv" | "vendor"))
}

struct SourceRules {
    lore_dir: String,
    include: BTreeSet<String>,
    exclude: Vec<Exclusion>,
    ignore: Ignore,
}

impl SourceRules {
    fn load(config: &Config, checkout: &Path) -> Result<Self, LoreError> {
        Ok(Self {
            lore_dir: format!("{}/", config.dir.trim_matches('/')),
            include: config.atlas.include.iter().map(|ext| ext.trim_start_matches('.').to_ascii_lowercase()).collect(),
            exclude: config.atlas.exclude.iter().filter_map(|pattern| Exclusion::parse(pattern)).collect(),
            ignore: Ignore::load(checkout, &config.atlas.exclude_files)?,
        })
    }

    fn excludes(&self, path: &str, is_dir: bool) -> bool {
        path.starts_with(&self.lore_dir) || default_excluded(path)
            || self.exclude.iter().any(|rule| rule.matches(path, !is_dir))
            || self.ignore.excludes(path, is_dir)
    }

    fn wanted(&self, path: &str) -> Option<Lang> {
        // the name first: it costs nothing, and most files of a large
        // repository are assets
        let lang = language(path, &self.include)?;
        (!self.excludes(path, false)).then_some(lang)
    }

    /// Whether a change of this file can change the map: a file it holds, or
    /// one that says which files git lists.
    fn matters(&self, path: &str) -> bool {
        path == ".gitignore" || path.ends_with("/.gitignore") || self.wanted(path).is_some()
    }

    /// Whether nothing in this folder can be in the map.
    fn leaves_out(&self, folder: &str) -> bool {
        self.lore_dir.trim_end_matches('/') == folder || self.excludes(folder, true)
    }
}

/// In-memory rules for notifications. Git still selects untracked files at
/// scan time. Its tracked paths are kept here so an exclusion cannot mask a
/// tracked file event or a structural change to one of its parent folders.
pub(super) struct WatchRules {
    prefix: String,
    source: SourceRules,
    tracked: BTreeSet<String>,
    inputs: BTreeSet<String>,
}

impl WatchRules {
    pub(super) fn load(config: &Config) -> Result<Self, LoreError> {
        let scope = GitScope::new(config)?;
        let tracked = scope.git(&["ls-files", "-z"])?;
        let tracked = split_z(&tracked).filter_map(|path| scope.local_path(&path).map(watch_key)).collect();
        let mut inputs = BTreeSet::new();
        let mut add = |path: &Path| {
            for path in [std::path::absolute(path).ok(), path.canonicalize().ok()].into_iter().flatten() {
                let path = crate::config::simplify(&path);
                if let Some(path) = path.to_str() {
                    inputs.insert(watch_key(path));
                }
            }
        };
        for file in &config.atlas.exclude_files {
            add(&scope.checkout.join(atlas_rule_path(file)));
        }
        if let Ok(raw) = git(scope.checkout, &["config", "-z", "--path", "--get", "core.excludesFile"]) {
            if let Some(path) = split_z(&raw).next() {
                add(&scope.checkout.join(path));
            }
        }
        Ok(Self {
            source: SourceRules::load(config, scope.checkout)?,
            tracked,
            prefix: scope.prefix.unwrap_or_default(),
            inputs,
        })
    }

    pub(super) fn rule_input(&self, path: &Path, structural: bool) -> bool {
        if self.inputs.is_empty() {
            return false;
        }
        let Some(path) = path.to_str() else { return false };
        let key = watch_key(path);
        self.inputs.contains(&key) || structural && has_descendant(&self.inputs, &key)
    }

    pub(super) fn suppresses(&self, path: &str, file_only: bool, structural: bool) -> bool {
        let path_in_checkout = if self.prefix.is_empty() { Cow::Borrowed(path) } else { Cow::Owned(format!("{}{path}", self.prefix)) };
        let path_in_checkout = path_in_checkout.as_ref();
        // For an event without a file type, only drop it if both a directory
        // and a possible source file at this path would be excluded.
        let excluded_file = self.source.excludes(path_in_checkout, false);
        let excluded = if file_only {
            excluded_file
        } else {
            self.source.excludes(path_in_checkout, true)
                && (excluded_file || language(path_in_checkout, &self.source.include).is_none())
        };
        if !excluded {
            return false;
        }
        let key = watch_key(path);
        !self.tracked.contains(&key) && (!structural || file_only || !has_descendant(&self.tracked, &key))
    }
}

fn watch_key(path: &str) -> String {
    if cfg!(windows) { path.replace('\\', "/").to_lowercase() } else { path.to_owned() }
}

fn has_descendant(paths: &BTreeSet<String>, path: &str) -> bool {
    let prefix = format!("{path}/");
    paths.range(prefix.clone()..).next().is_some_and(|next| next.starts_with(&prefix))
}

// Git normally avoids symbolic links while enumerating files. Check the
// worktree too, including directory junctions and paths changed since Git
// last saw them. Cache directory checks during one scan.
fn real_directory(root: &Path, path: &str, seen: &mut BTreeMap<String, bool>) -> bool {
    if path.is_empty() {
        return true;
    }
    if let Some(&safe) = seen.get(path) {
        return safe;
    }
    let parent = path.rsplit_once('/').map_or("", |(parent, _)| parent);
    let safe = real_directory(root, parent, seen) && fs::symlink_metadata(root.join(path))
        .is_ok_and(|meta| meta.is_dir() && !super::unreal::is_link(&meta));
    seen.insert(path.to_owned(), safe);
    safe
}

fn source_metadata(root: &Path, path: &str, dirs: &mut BTreeMap<String, bool>) -> Option<Metadata> {
    if cfg!(windows) && path.contains('\\') ||
        Path::new(path).components().any(|part| !matches!(part, std::path::Component::Normal(_)))
    {
        return None;
    }
    let parent = path.rsplit_once('/').map_or("", |(parent, _)| parent);
    if !real_directory(root, parent, dirs) {
        return None;
    }
    fs::symlink_metadata(root.join(path)).ok().filter(|meta| meta.is_file() && !super::unreal::is_link(meta))
}

fn bounded_read(root: &Path, path: &str, max_bytes: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    fs::File::open(root.join(path))?.take(max_bytes.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "source grew beyond the Atlas size limit"));
    }
    Ok(bytes)
}

pub(super) fn read_source(root: &Path, path: &str, max_bytes: u64) -> io::Result<Vec<u8>> {
    if source_metadata(root, path, &mut BTreeMap::new()).is_none() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "source is no longer a regular file inside the checkout"));
    }
    bounded_read(root, path, max_bytes)
}

/// The files of the repository the map holds, by path.
pub fn scan(config: &Config) -> Result<BTreeMap<String, Entry>, LoreError> {
    Ok(scan_with(config, &changes(config)?)?.entries)
}

/// What one scan of the working tree found.
pub struct Scan {
    pub entries: BTreeMap<String, Entry>,
    /// Every folder that holds a tracked or untracked file, and their parents,
    /// but for those the rules leave out.
    folders: BTreeSet<String>,
    /// The untracked files the map could hold.
    loose: BTreeSet<String>,
}

/// [`scan`] with the working tree's changes already read.
pub fn scan_with(config: &Config, changes: &Changes) -> Result<Scan, LoreError> {
    let root = &config.root;
    let scope = GitScope::new(config)?;
    let max_bytes = config.atlas.max_kib * 1024;
    let rules = SourceRules::load(config, scope.checkout)?;
    let mut folders = BTreeSet::from([String::new()]);
    // Whether a folder is left out, each asked about once.
    let mut out: std::collections::HashMap<String, bool> = std::collections::HashMap::from([(String::new(), false)]);
    let mut add_folders = |path: &str| {
        let mut new = Vec::new();
        let mut at = path;
        while let Some((parent, _)) = at.rsplit_once('/') {
            if out.contains_key(parent) {
                break;
            }
            new.push(parent);
            at = parent;
        }
        for folder in new.into_iter().rev() {
            let above = folder.rsplit_once('/').map_or("", |(above, _)| above);
            let left_out = out[above] || rules.leaves_out(&scope.repo_path(folder));
            out.insert(folder.to_owned(), left_out);
            if !left_out {
                folders.insert(folder.to_owned());
            }
        }
        out[path.rsplit_once('/').map_or("", |(parent, _)| parent)]
    };
    let (deleted, modified) = (&changes.deleted, &changes.modified);
    let mut tracked = Vec::new();
    for line in split_z(&scope.git(&["ls-files", "-s", "-z"])?) {
        let Some((meta, repo_path)) = line.split_once('\t') else { continue };
        let Some(path) = scope.local_path(repo_path) else { continue };
        let left_out = add_folders(path);
        let mut parts = meta.split_whitespace();
        let (Some(mode), Some(blob)) = (parts.next(), parts.next()) else { continue };
        if left_out || mode == "160000" || mode == "120000" || deleted.contains(path) || modified.contains(path) {
            continue;
        }
        let Some(lang) = rules.wanted(repo_path) else { continue };
        tracked.push(Entry { path: path.to_owned(), blob: blob.to_owned(), lang });
    }
    for path in &changes.untracked {
        add_folders(path);
    }
    // Sorted by path, so each thread asks about a folder of its own part once.
    let parts: Vec<&[Entry]> = tracked.chunks(256).collect();
    let fits: Vec<bool> = in_parts(&parts, |part| {
        let mut safe_dirs = BTreeMap::new();
        part.iter().map(|entry| source_metadata(root, &entry.path, &mut safe_dirs).is_some_and(|meta| meta.len() > 0 && meta.len() <= max_bytes)).collect()
    });
    let mut entries: BTreeMap<String, Entry> = tracked.into_iter().zip(fits).filter(|(_, fits)| *fits).map(|(entry, _)| (entry.path.clone(), entry)).collect();
    let loose = changes.untracked.iter().filter(|path| rules.matters(&scope.repo_path(path))).cloned().collect();
    let mut safe_dirs = BTreeMap::new();
    for path in changes.modified.iter().chain(&changes.untracked).cloned() {
        let Some(lang) = rules.wanted(&scope.repo_path(&path)) else { continue };
        let size = source_metadata(root, &path, &mut safe_dirs).map(|meta| meta.len()).unwrap_or(0);
        if size == 0 || size > max_bytes {
            continue;
        }
        let Ok(bytes) = bounded_read(root, &path, max_bytes) else { continue };
        if bytes.is_empty() {
            continue;
        }
        entries.insert(path.clone(), Entry { blob: blob_id(&bytes), path, lang });
    }
    Ok(Scan { entries, folders, loose })
}

/// A file's text when it is text: NUL in its first 8 KiB means binary. CRLF
/// becomes LF so line numbers and chunks do not depend on checkout settings.
pub fn read_text(root: &Path, path: &str) -> Option<String> {
    let bytes = std::fs::read(root.join(path)).ok()?;
    text_from_bytes(&bytes)
}

pub(super) fn text_from_bytes(bytes: &[u8]) -> Option<String> {
    if bytes.iter().take(8192).any(|b| *b == 0) {
        return None;
    }
    let text = String::from_utf8_lossy(bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    Some(text.replace("\r\n", "\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_says_what_changed_in_the_working_tree() {
        let raw = b"1 .M N... 100644 100644 100644 aaa aaa src/a b.rs\x001 .D N... 100644 100644 000000 bbb bbb src/gone.py\x00\
1 M. N... 100644 100644 100644 ccc ddd src/staged.rs\x00u UU N... 100644 100644 100644 100644 e1 e2 e3 src/merge.rs\x00\
? new dir/x.ts\x00";
        let changes = parse_status(raw);
        assert_eq!(changes.modified, BTreeSet::from(["src/a b.rs".to_owned(), "src/merge.rs".to_owned()]));
        assert_eq!(changes.deleted, BTreeSet::from(["src/gone.py".to_owned()]));
        assert_eq!(changes.untracked, vec!["new dir/x.ts".to_owned()]);
    }

    /// The same answer as the three `ls-files` walks it replaces, on a real repository.
    #[test]
    fn status_agrees_with_ls_files() {
        let dir = std::env::temp_dir().join(format!("lore-atlas-status-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let run = |args: &[&str]| assert!(Command::new("git").arg("-C").arg(&dir).args(args).output().unwrap().status.success(), "{args:?}");
        run(&["init", "-q"]);
        run(&["config", "user.email", "t@example.invalid"]);
        run(&["config", "user.name", "t"]);
        for name in ["a.rs", "b c.rs", "gone.rs", "staged.rs"] {
            std::fs::write(dir.join("src").join(name), "fn x() {}\n").unwrap();
        }
        run(&["add", "-A"]);
        run(&["commit", "-qm", "one"]);
        std::fs::write(dir.join("src/b c.rs"), "fn y() {}\n").unwrap();
        std::fs::remove_file(dir.join("src/gone.rs")).unwrap();
        std::fs::write(dir.join("src/staged.rs"), "fn z() {}\n").unwrap();
        run(&["add", "src/staged.rs"]);
        std::fs::write(dir.join("src/new.rs"), "fn n() {}\n").unwrap();
        let (_, changes) = status(&dir).unwrap();
        let listed = |args: &[&str]| -> BTreeSet<String> { split_z(&git(&dir, args).unwrap()).collect() };
        let deleted = listed(&["ls-files", "-d", "-z"]);
        assert_eq!(changes.deleted, deleted);
        assert_eq!(changes.modified, listed(&["ls-files", "-m", "-z"]).difference(&deleted).cloned().collect());
        assert_eq!(changes.untracked.iter().cloned().collect::<BTreeSet<_>>(), listed(&["ls-files", "-o", "--exclude-standard", "-z"]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn blob_ids_are_gits() {
        use std::io::Write;
        let mut child = Command::new("git").args(["hash-object", "--stdin"]).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn().unwrap();
        child.stdin.take().unwrap().write_all(b"hello\n").unwrap();
        let output = child.wait_with_output().unwrap();
        assert_eq!(blob_id(b"hello\n"), String::from_utf8_lossy(&output.stdout).trim());
    }

    #[test]
    fn exclusions_are_prefixes_or_globs() {
        let patterns = vec!["third_party".to_owned(), "**/*.generated.cs".to_owned(), "src/*.min.js".to_owned()];
        assert!(excluded("third_party/zlib/zlib.h", &patterns));
        assert!(!excluded("third_party_tools/a.rs", &patterns));
        assert!(excluded("a/b/c.generated.cs", &patterns));
        assert!(excluded("src/app.min.js", &patterns));
        assert!(!excluded("src/sub/app.min.js", &patterns));
    }

    #[test]
    fn an_exclude_file_reads_as_gitignore() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("Game")).unwrap();
        std::fs::write(
            tmp.path().join("Game/.socraticodeignore"),
            "# vendor code\nPlugins/*\n!Plugins/Own*/\n*.generated.h\n/Intermediate/\nBinaries/\nSource/**/Tests/\n\\#hash.txt\n",
        )
        .unwrap();
        let ignore = Ignore::load(tmp.path(), &["Game/.socraticodeignore".to_owned()]).unwrap();
        for (path, out) in [
            ("Game/Plugins/Vendor/Source/a.cpp", true),
            ("Game/Plugins/OwnCore/Source/a.cpp", false),
            ("Game/Source/x.generated.h", true),
            ("Game/Source/x.h", false),
            ("Game/Intermediate/a.cpp", true),
            ("Game/Source/Intermediate/a.cpp", false),
            ("Game/Source/Binaries/a.dll", true),
            ("Game/Source/Mod/Deep/Tests/t.cpp", true),
            ("Game/#hash.txt", true),
            ("Other/Plugins/Vendor/a.cpp", false),
        ] {
            assert_eq!(ignore.excludes(path, false), out, "{path}");
        }
        assert!(Ignore::load(tmp.path(), &["missing.ignore".to_owned()]).is_err());
    }
}
