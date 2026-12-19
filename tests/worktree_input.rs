//! A linked worktree on another branch writes in shared-tree mode, and the
//! input of `add`/`update` can come from a file (feedback of 2026-12-16).
use codelore::cli::{self, Env};
use std::path::{Path, PathBuf};

fn git(root: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git").arg("-C").arg(root).args(args).output().expect("git runs");
    assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn run(cwd: &Path, argv: &[&str], stdin: &str) -> (i32, String) {
    let env = Env { cwd: cwd.to_path_buf(), stdin: stdin.as_bytes().to_vec(), lore_by: Some("t".into()), ..Env::default() };
    let output = cli::run(argv, &env);
    (output.code, format!("{}{}", output.stdout, output.stderr))
}

const RECORD: &str = r#"{"id":"lamps-flicker","area":"checks","title":"the lamps flicker on load","symptom":"lamps flicker at level start","signals":["lamps flicker","flicker on load"],"cause":"c","fix":"f","check":"k"}"#;

/// A repository with `main` checked out at `<tmp>/main` and `feature` at `<tmp>/wt`.
fn two_worktrees(tmp: &Path) -> (PathBuf, PathBuf) {
    let base = codelore::config::simplify(&std::fs::canonicalize(tmp).unwrap());
    let main = base.join("main");
    std::fs::create_dir_all(&main).unwrap();
    git(&main, &["init", "-q", "-b", "main"]);
    for (key, value) in [("user.name", "T"), ("user.email", "t@example.invalid"), ("core.autocrlf", "false")] {
        git(&main, &["config", key, value]);
    }
    std::fs::write(main.join("lore.toml"), "version = 1\ndir = \"lore\"\nareas = [\"checks\"]\n\n[commit]\nmode = \"shared-tree\"\nbranch = \"main\"\n\n[embed]\nprovider = \"none\"\n").unwrap();
    std::fs::create_dir_all(main.join("lore")).unwrap();
    std::fs::write(main.join("lore/.keep"), "").unwrap();
    git(&main, &["add", "-A"]);
    git(&main, &["commit", "-qm", "init"]);
    let wt = base.join("wt");
    git(&main, &["worktree", "add", "-q", wt.to_str().unwrap(), "-b", "feature"]);
    (main, wt)
}

#[test]
fn a_worktree_on_another_branch_writes_to_the_branch_and_its_checkout() {
    let tmp = tempfile::tempdir().unwrap();
    let (main, wt) = two_worktrees(tmp.path());
    let (code, said) = run(&wt, &["add", "fault", "--json-in"], RECORD);
    assert_eq!(code, 0, "{said}");
    assert!(said.contains("HEAD is `feature`: the commit went to `main`"), "{said}");
    // The branch has the commit, feature does not, and main's checkout is up to date and clean.
    assert_eq!(git(&main, &["log", "-1", "--format=%s", "main"]), "lore: add fault lamps-flicker");
    assert_eq!(git(&wt, &["log", "-1", "--format=%s"]), "init");
    assert!(std::fs::read_to_string(main.join("lore/checks.jsonl")).unwrap().contains("lamps-flicker"));
    assert_eq!(git(&main, &["status", "--porcelain"]), "");
    // The record is updated from the feature worktree too.
    let (code, said) = run(&wt, &["update", "lamps-flicker", "-s", "status=cured"], "");
    assert_eq!(code, 0, "{said}");
    assert!(std::fs::read_to_string(main.join("lore/checks.jsonl")).unwrap().contains("\"status\":\"cured\""));
    assert_eq!(git(&main, &["status", "--porcelain"]), "");
}

#[test]
fn a_branch_checked_out_nowhere_still_takes_the_commit() {
    let tmp = tempfile::tempdir().unwrap();
    let (main, wt) = two_worktrees(tmp.path());
    git(&main, &["checkout", "-q", "-b", "other"]);
    let (code, said) = run(&wt, &["add", "fault", "--json-in"], RECORD);
    assert_eq!(code, 0, "{said}");
    assert!(said.contains("no working tree has it checked out"), "{said}");
    assert_eq!(git(&main, &["log", "-1", "--format=%s", "main"]), "lore: add fault lamps-flicker");
    assert!(!main.join("lore/checks.jsonl").exists());
}

#[test]
fn a_missing_branch_is_refused_by_name() {
    let tmp = tempfile::tempdir().unwrap();
    let (_main, wt) = two_worktrees(tmp.path());
    let toml = std::fs::read_to_string(wt.join("lore.toml")).unwrap().replace("branch = \"main\"", "branch = \"lore\"");
    std::fs::write(wt.join("lore.toml"), toml).unwrap();
    let (code, said) = run(&wt, &["add", "fault", "--json-in"], RECORD);
    assert_eq!(code, 1);
    assert!(said.contains("there is no branch `lore`"), "{said}");
}

#[test]
fn a_record_on_the_remote_but_not_the_local_branch_says_how_to_bring_it_up() {
    let tmp = tempfile::tempdir().unwrap();
    let (main, wt) = two_worktrees(tmp.path());
    // A record committed by hand on top of main and published as origin/main;
    // local main stays behind, as `git fetch` leaves a branch checked out elsewhere.
    git(&wt, &["checkout", "-q", "-b", "hand", "main"]);
    std::fs::write(wt.join("lore/checks.jsonl"), "{\"area\":\"checks\",\"by\":\"t\",\"cause\":\"c\",\"check\":\"k\",\"created\":\"2026-12-16\",\"fix\":\"f\",\"id\":\"by-hand\",\"kind\":\"fault\",\"status\":\"live\",\"symptom\":\"s\",\"title\":\"made by hand\",\"updated\":\"2026-12-16\",\"v\":3}\n").unwrap();
    git(&wt, &["add", "-A"]);
    git(&wt, &["commit", "-qm", "hand"]);
    git(&wt, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    let (code, said) = run(&wt, &["update", "by-hand", "-s", "status=cured"], "");
    assert_eq!(code, 1);
    assert!(said.contains("is on origin/main but not on the local branch main") && said.contains("merge --ff-only origin/main"), "{said}");
    // Brought up, the update goes through.
    git(&main, &["merge", "-q", "--ff-only", "hand"]);
    let (code, said) = run(&wt, &["update", "by-hand", "-s", "status=cured"], "");
    assert_eq!(code, 0, "{said}");
}

#[test]
fn json_in_and_batch_read_a_named_file() {
    let tmp = tempfile::tempdir().unwrap();
    let (main, _wt) = two_worktrees(tmp.path());
    std::fs::write(main.join("one.json"), RECORD).unwrap();
    let (code, said) = run(&main, &["add", "fault", "--json-in", "one.json"], "");
    assert_eq!(code, 0, "{said}");
    std::fs::write(main.join("patches.jsonl"), "{\"id\":\"lamps-flicker\",\"status\":\"cured\"}\n").unwrap();
    let (code, said) = run(&main, &["update", "--batch=patches.jsonl"], "");
    assert_eq!(code, 0, "{said}");
    assert!(std::fs::read_to_string(main.join("lore/checks.jsonl")).unwrap().contains("\"status\":\"cured\""));
    // `-` is stdin.
    let other = r#"{"id":"fog-pops","area":"checks","title":"the fog pops in late","symptom":"fog appears a second after the camera turns","signals":["fog pops in","late fog"],"cause":"c2","fix":"f2","check":"k2"}"#;
    let (code, said) = run(&main, &["add", "fault", "--json-in", "-"], other);
    assert_eq!(code, 0, "{said}");
    // A file that is not there, and one that is not JSON, are named.
    let (code, said) = run(&main, &["add", "fault", "--json-in", "./absent.json"], "");
    assert_eq!(code, 1);
    assert!(said.contains("./absent.json: cannot read it"), "{said}");
    std::fs::write(main.join("bad.json"), "{nope").unwrap();
    let (_, said) = run(&main, &["add", "fault", "--json-in", "bad.json"], "");
    assert!(said.contains("bad.json is not JSON"), "{said}");
}

#[test]
fn a_bare_word_after_json_in_is_refused_at_once() {
    let argv: Vec<String> = ["add", "fault", "--json-in", "lamps"].iter().map(|word| (*word).to_owned()).collect();
    // The binary does not wait for stdin on such a line.
    assert!(cli::refused_before_input(&argv));
    assert_eq!(cli::input_file(&argv), None);
    let (code, said) = run(Path::new("."), &["add", "fault", "--json-in", "lamps"], "");
    assert_eq!(code, 2);
    assert!(said.contains("unrecognized arguments: lamps") && said.contains("./lamps"), "{said}");
    let argv: Vec<String> = ["--json", "add", "fault", "--json-in", "C:/x/f.json"].iter().map(|word| (*word).to_owned()).collect();
    assert_eq!(cli::input_file(&argv).as_deref(), Some("C:/x/f.json"));
    assert!(!cli::refused_before_input(&argv));
}

#[test]
fn json_in_on_an_empty_stdin_says_how_long_it_waited() {
    let tmp = tempfile::tempdir().unwrap();
    let (main, _wt) = two_worktrees(tmp.path());
    let (code, said) = run(&main, &["add", "fault", "--json-in"], "");
    assert_eq!(code, 1);
    assert!(said.contains("--json-in waits 30 s") && said.contains("--json-in <path>"), "{said}");
}

#[test]
fn mode_takes_its_value_before_the_command() {
    let argv: Vec<String> = ["--mode", "none", "add", "fault", "--json"].iter().map(|word| (*word).to_owned()).collect();
    assert!(codelore::app::implicit_stdin(&argv));
    assert!(codelore::app::wants_stdin(&argv));
}

#[test]
fn add_help_names_the_input_and_the_limits() {
    let (code, said) = run(Path::new("."), &["add", "--help"], "");
    assert_eq!(code, 0);
    assert!(said.contains("--json-in [<file>|-]") && said.contains("only\nmakes the output JSON"), "{said}");
    assert!(said.contains("^[a-z0-9][a-z0-9-]{1,47}$") && said.contains("at most 120 characters"), "{said}");
    assert!(said.contains("fault     symptom* (600)"), "{said}");
    // `add <kind> --help` lists that kind alone.
    let (_, said) = run(Path::new("."), &["add", "decision", "--help"], "");
    assert!(said.contains("decision  question*") && !said.contains("fault     symptom"), "{said}");
}

#[test]
fn version_verbose_names_a_commit_or_says_why_not() {
    let (code, said) = run(Path::new("."), &["--version", "--verbose"], "");
    assert_eq!(code, 0);
    assert!(said.starts_with(&format!("lore {} (", codelore::VERSION)), "{said}");
}
