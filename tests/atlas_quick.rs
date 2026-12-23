//! The check that spares `lore atlas` a scan: what cannot change the map must
//! not cause one, and what can must never be missed.
#![cfg(feature = "atlas")]
use codelore::atlas::store::Atlas;
use codelore::config::{self, Config};
use std::path::{Path, PathBuf};

fn git(root: &Path, args: &[&str]) {
    let output = std::process::Command::new("git").arg("-C").arg(root).args(args).output().expect("git runs");
    assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
}

struct Map {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    config: Config,
    atlas: Atlas,
}

impl Map {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let top = config::simplify(&std::fs::canonicalize(tmp.path()).unwrap());
        let root = top.join("repo");
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        git(&root, &["config", "user.name", "T"]);
        git(&root, &["config", "user.email", "t@example.invalid"]);
        git(&root, &["config", "core.autocrlf", "false"]);
        let put = |path: &str, text: &str| {
            std::fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
            std::fs::write(root.join(path), text).unwrap();
        };
        put("lore.toml", "version = 1\ndir = \"lore\"\nareas = [\"code\"]\n\n[embed]\nprovider = \"none\"\n\n[atlas]\nenabled = true\nexclude = [\"third\"]\n");
        put(".gitignore", "Saved/\n*.tmp\n");
        put("src/lib.rs", "pub fn first() {}\n");
        put("assets/deep/tree.bin", "asset");
        put("third/lib/x.rs", "pub fn vendored() {}\n");
        put("lore/code.jsonl", "");
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-qm", "init"]);
        let config = config::load(&root).unwrap();
        let atlas = Atlas::open_at(&top.join("map.sqlite"), &root).unwrap();
        let mut map = Self { _tmp: tmp, root, config, atlas };
        map.settle();
        map
    }

    /// Whether a refresh had to scan the working tree.
    fn scans(&mut self) -> bool {
        let before = self.atlas.meta("checked");
        self.atlas.refresh(&self.config).unwrap();
        self.atlas.meta("checked") != before
    }

    fn settle(&mut self) {
        let scans = (0..4).take_while(|_| self.scans()).count();
        assert!(scans < 4, "the check never comes to rest");
    }

    fn write(&self, path: &str, text: &str) {
        std::fs::create_dir_all(self.root.join(path).parent().unwrap()).unwrap();
        std::fs::write(self.root.join(path), text).unwrap();
    }

    fn holds(&mut self, path: &str) -> bool {
        self.atlas.refresh(&self.config).unwrap();
        !self.atlas.symbols_of(path).unwrap().is_empty()
    }
}

#[test]
fn what_cannot_change_the_map_does_not_cause_a_scan() {
    let mut map = Map::new();
    map.write("assets/deep/other.bin", "a new asset");
    assert!(!map.scans(), "an untracked asset");
    std::fs::rename(map.root.join("assets/deep/other.bin"), map.root.join("assets/deep/tree.bin")).unwrap();
    assert!(!map.scans(), "an asset saved through a temporary");
    git(&map.root, &["add", "assets"]);
    git(&map.root, &["commit", "-qm", "an asset"]);
    assert!(!map.scans(), "a commit of an asset");
    map.write("lore/code.jsonl", "x\n");
    git(&map.root, &["commit", "-qam", "a record"]);
    assert!(!map.scans(), "a commit of a lore file");
    map.write("third/lib/y.rs", "pub fn also_vendored() {}\n");
    assert!(!map.scans(), "a source file in an excluded folder");
}

#[test]
fn what_changes_the_map_is_never_missed() {
    let mut map = Map::new();
    map.write("assets/deep/tool.rs", "pub fn beside_assets() {}\n");
    assert!(map.holds("assets/deep/tool.rs"), "a source file among assets");
    map.settle();
    map.write("assets/deep/tool.rs", "pub fn beside() {}\npub fn edited() {}\n");
    map.atlas.refresh(&map.config).unwrap();
    assert_eq!(map.atlas.symbols_of("assets/deep/tool.rs").unwrap().len(), 2, "an untracked file edited in place");
    map.write("src/lib.rs", "pub fn first() {}\npub fn second() {}\n");
    map.atlas.refresh(&map.config).unwrap();
    assert_eq!(map.atlas.symbols_of("src/lib.rs").unwrap().len(), 2, "a tracked file edited");
    map.settle();
    git(&map.root, &["rm", "-qf", "src/lib.rs"]);
    assert!(!map.holds("src/lib.rs"), "a file removed");
}

#[test]
fn a_source_file_in_a_folder_git_did_not_list_is_found() {
    let mut map = Map::new();
    std::fs::create_dir_all(map.root.join("new/a/b")).unwrap();
    map.write("made/cache.tmp", "ignored");
    map.settle();
    map.write("new/a/b/late.rs", "pub fn late() {}\n");
    assert!(map.holds("new/a/b/late.rs"), "in a folder that was empty");
    map.settle();
    map.write("made/late.rs", "pub fn later() {}\n");
    assert!(map.holds("made/late.rs"), "in a folder that held only ignored files");
    map.settle();
    map.write(".gitignore", "Saved/\n*.tmp\nmade/\n");
    assert!(!map.holds("made/late.rs"), "ignored from now on");
}
