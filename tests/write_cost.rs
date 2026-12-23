//! What a write costs the writer and everybody waiting behind it: git
//! processes (about 0.1 s each on Windows), the whole tree of a large
//! repository, and a slow push.
use codelore::cli::{self, Env};
use codelore::gitio;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

fn git(root: &Path, args: &[&str]) -> String {
    let out = Command::new("git").current_dir(root).args(args).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn repo(mode: &str, push: bool, format: &str) -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let top = codelore::config::simplify(&std::fs::canonicalize(tmp.path()).unwrap());
    let root = top.join("work");
    std::fs::create_dir_all(root.join("lore/plans")).unwrap();
    let object_format = format!("--object-format={format}");
    git(&top, &["init", "-q", "--bare", &object_format, "-b", "main", "remote.git"]);
    git(&root, &["init", "-q", &object_format, "-b", "main"]);
    git(&root, &["config", "user.email", "t@example.invalid"]);
    git(&root, &["config", "user.name", "Тест T"]);
    git(&root, &["config", "core.autocrlf", "false"]);
    git(&root, &["remote", "add", "origin", "../remote.git"]);
    std::fs::write(root.join("lore.toml"), format!("version = 1\ndir = \"lore\"\nareas = [\"a\"]\n\n[commit]\nmode = \"{mode}\"\nbranch = \"main\"\nremote = \"origin\"\npush = {push}\n\n[embed]\nprovider = \"none\"\n")).unwrap();
    std::fs::create_dir_all(root.join("src/deep")).unwrap();
    std::fs::write(root.join("src/deep/имя.txt"), "kept\n").unwrap();
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-qm", "start"]);
    git(&root, &["push", "-q", "origin", "main"]);
    (tmp, root)
}

fn add(root: &Path, title: &str) -> cli::Output {
    let fault = serde_json::json!({"area": "a", "title": title, "symptom": format!("{title} is seen"), "signals": [format!("error: {title}")],
        "cause": "c", "fix": "f", "check": "k", "status": "live"}).to_string();
    let env = Env { cwd: root.to_path_buf(), stdin: fault.into_bytes(), ..Env::default() };
    cli::run(&["--by", "agent:test", "add", "fault", "--stdin", "--new"], &env)
}

#[test]
fn a_shared_write_costs_few_processes_and_never_reads_the_whole_tree() {
    for format in ["sha1", "sha256"] {
        let (_tmp, root) = repo("shared-tree", false, format);
        assert_eq!(add(&root, "first thing breaks").code, 0);
        let (out, calls) = gitio::count_calls(|| add(&root, "second part melts"));
        assert_eq!(out.code, 0, "{}", out.stderr);
        assert!(!calls.iter().any(|call| call == "read-tree" || call == "write-tree"), "{calls:?}");
        if format == "sha1" {
            assert!(calls.len() <= 8, "{} processes: {calls:?}", calls.len());
        }
        assert_eq!(git(&root, &["show", "--name-only", "--format=%an|%ae|%cn|%s", "HEAD"]), "Тест T|t@example.invalid|Тест T|lore: add fault second-part-melts\n\nlore/a.jsonl");
        assert_eq!(git(&root, &["show", "HEAD:src/deep/имя.txt"]), "kept");
        assert_eq!(git(&root, &["show", "HEAD:lore/a.jsonl"]).lines().count(), 2);
        assert_eq!(git(&root, &["status", "--short"]), "");
        assert_eq!(git(&root, &["for-each-ref", "refs/codelore"]), "", "the pending commit's ref is gone");
        git(&root, &["fsck", "--strict"]);
    }
}

#[test]
fn a_slow_push_does_not_hold_the_next_writer() {
    for mode in ["shared-tree", "plain"] {
        let (_tmp, root) = repo(mode, true, "sha1");
        let hooks = root.join(".git/hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        std::fs::write(hooks.join("pre-push"), "#!/bin/sh\ntouch .git/pushing\nsleep 6\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(hooks.join("pre-push"), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let writer = std::thread::spawn({
            let root = root.clone();
            move || add(&root, "the slow one")
        });
        let started = Instant::now();
        while !root.join(".git/pushing").exists() {
            assert!(started.elapsed() < Duration::from_secs(60), "the push never began");
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(gitio::WriteLock::take(&root).unwrap());
        assert!(!writer.is_finished(), "{mode}: the lock came only after the push");
        let out = writer.join().unwrap();
        assert!(out.stdout.contains("pushed to origin/main"), "{mode}: {} {}", out.stdout, out.stderr);
    }
}

#[test]
fn pushes_at_once_all_arrive() {
    let (_tmp, root) = repo("shared-tree", true, "sha1");
    let titles = ["shader cache misses", "tooltip flickers badly", "login hangs forever", "audio stutters again"];
    let writers: Vec<_> = titles
        .into_iter()
        .map(|title| {
            let root = root.clone();
            std::thread::spawn(move || add(&root, title))
        })
        .collect();
    for writer in writers {
        let out = writer.join().unwrap();
        assert!(out.code == 0 && out.stdout.contains("pushed to origin/main"), "{} {}", out.stdout, out.stderr);
    }
    assert_eq!(git(&root, &["show", "HEAD:lore/a.jsonl"]).lines().count(), 4);
    assert_eq!(git(&root, &["ls-remote", "origin", "refs/heads/main"]).split_whitespace().next().unwrap(), git(&root, &["rev-parse", "HEAD"]));
}

#[test]
fn a_plain_write_commits_a_file_git_did_not_know_yet() {
    let (_tmp, root) = repo("plain", false, "sha1");
    assert_eq!(add(&root, "first thing breaks").code, 0);
    git(&root, &["rm", "-q", "--cached", "lore/a.jsonl"]);
    git(&root, &["commit", "-qm", "forgotten"]);
    let (out, calls) = gitio::count_calls(|| add(&root, "second part melts"));
    assert_eq!(out.code, 0, "{} {calls:?}", out.stderr);
    assert_eq!(git(&root, &["show", "HEAD:lore/a.jsonl"]).lines().count(), 2);
    let (out, calls) = gitio::count_calls(|| add(&root, "third wheel squeaks"));
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(calls.len() <= 6 && !calls.iter().any(|call| call == "add"), "{} processes: {calls:?}", calls.len());
    assert_eq!(git(&root, &["status", "--short"]), "");
}

#[test]
fn a_record_whose_object_is_corrupt_is_refused_with_gits_reason() {
    let (_tmp, root) = repo("shared-tree", false, "sha1");
    assert_eq!(add(&root, "first thing breaks").code, 0);
    let name = git(&root, &["rev-parse", "HEAD:lore/a.jsonl"]);
    let object = root.join(".git/objects").join(&name[..2]).join(&name[2..]);
    std::fs::remove_file(&object).or_else(|_| {
        let mut may = std::fs::metadata(&object).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        may.set_readonly(false);
        std::fs::set_permissions(&object, may)
    }).unwrap();
    std::fs::write(&object, b"not zlib").unwrap();
    std::fs::write(root.join("lore/a.jsonl"), "").unwrap(); // no copy to use instead
    let head = git(&root, &["rev-parse", "HEAD"]);
    let out = add(&root, "second part melts");
    assert_ne!(out.code, 0);
    assert!(out.stderr.contains("git"), "{}", out.stderr);
    assert_eq!(git(&root, &["rev-parse", "HEAD"]), head, "nothing was committed");
}
