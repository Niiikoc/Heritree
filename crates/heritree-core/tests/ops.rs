//! Write operations, undo and lineage, run against real repositories.

use std::fs;
use std::path::Path;
use std::process::Command;

use heritree_core::{
    ChangeKind, HostKind, LineKind, LineRef, LineageSource, NewPullRequest, PullRequestOutcome,
    Repository, ResetMode,
};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("git must be installed to run these tests");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// A repository with one commit of `file.txt` (five lines), and an identity
/// in its own config so commits made through the library work anywhere.
fn repo() -> (tempfile::TempDir, Repository) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    git(path, &["init", "-q", "-b", "main"]);
    git(path, &["config", "user.name", "Ada"]);
    git(path, &["config", "user.email", "ada@example.com"]);
    git(path, &["config", "commit.gpgsign", "false"]);
    git(path, &["config", "core.autocrlf", "false"]);
    fs::write(path.join("file.txt"), "one\ntwo\nthree\nfour\nfive\n").unwrap();
    git(path, &["add", "."]);
    git(path, &["commit", "-q", "-m", "first"]);
    let repo = Repository::open(path).unwrap();
    (dir, repo)
}

fn status_of(repo: &Repository, path: &str) -> (Option<ChangeKind>, Option<ChangeKind>) {
    repo.status()
        .unwrap()
        .into_iter()
        .find(|f| f.path == path)
        .map(|f| (f.staged, f.unstaged))
        .unwrap_or((None, None))
}

#[test]
fn stages_single_lines() {
    let (dir, repo) = repo();
    fs::write(dir.path().join("file.txt"), "one\nTWO\nthree\nfour\nFIVE\n").unwrap();

    let diff = repo.file_diff("file.txt", None, false, false).unwrap();
    let hunk = &diff.hunks[0];
    // Pick the "-two" / "+TWO" pair only.
    let picked: Vec<LineRef> = hunk
        .lines
        .iter()
        .enumerate()
        .filter(|(_, l)| l.kind != LineKind::Context && l.text.eq_ignore_ascii_case("two"))
        .map(|(line, _)| LineRef { hunk: 0, line })
        .collect();
    assert_eq!(picked.len(), 2);
    repo.stage_lines("file.txt", &picked, false, None).unwrap();

    let staged = git(dir.path(), &["show", ":file.txt"]);
    assert_eq!(staged, "one\nTWO\nthree\nfour\nfive");
    assert_eq!(
        status_of(&repo, "file.txt"),
        (Some(ChangeKind::Modified), Some(ChangeKind::Modified))
    );

    // And back out again.
    let staged_diff = repo.file_diff("file.txt", None, true, false).unwrap();
    let all: Vec<LineRef> = (0..staged_diff.hunks[0].lines.len())
        .map(|line| LineRef { hunk: 0, line })
        .collect();
    repo.unstage_lines("file.txt", &all, None).unwrap();
    assert_eq!(
        git(dir.path(), &["show", ":file.txt"]),
        "one\ntwo\nthree\nfour\nfive"
    );
}

#[test]
fn stages_part_of_an_untracked_file() {
    let (dir, repo) = repo();
    fs::write(dir.path().join("new.txt"), "keep\nskip\n").unwrap();
    repo.stage_lines("new.txt", &[LineRef { hunk: 0, line: 0 }], true, None)
        .unwrap();
    assert_eq!(git(dir.path(), &["show", ":new.txt"]), "keep");
}

#[test]
fn refuses_to_stage_part_of_a_non_utf8_file() {
    let (dir, repo) = repo();
    // "Καλημέρα" in Windows-1253, as legacy Greek files often are.
    fs::write(
        dir.path().join("greek.txt"),
        b"\xca\xe1\xeb\xe7\xec\xdd\xf1\xe1\nok\n",
    )
    .unwrap();
    let err = repo
        .stage_lines("greek.txt", &[LineRef { hunk: 0, line: 0 }], true, None)
        .unwrap_err();
    assert!(err.to_string().contains("not UTF-8"), "{err}");
    assert_eq!(status_of(&repo, "greek.txt").0, None);
}

#[test]
fn partly_unstages_a_new_file() {
    let (dir, repo) = repo();
    fs::write(dir.path().join("new.txt"), "l1\nl2\nl3\n").unwrap();
    repo.stage(&["new.txt".to_owned()]).unwrap();
    // Take only "l2" back out of the index.
    repo.unstage_lines("new.txt", &[LineRef { hunk: 0, line: 1 }], None)
        .unwrap();
    assert_eq!(git(dir.path(), &["show", ":new.txt"]), "l1\nl3");
}

#[test]
fn picked_lines_from_an_older_diff_are_refused() {
    let (dir, repo) = repo();
    let file = dir.path().join("file.txt");
    fs::write(&file, "one\nTWO\nthree\nfour\nfive\n").unwrap();
    let shown = repo.file_diff("file.txt", None, false, false).unwrap();
    // The editor saves again before the user clicks "Stage".
    fs::write(&file, "one\nTWO\nthree\nFOUR\nfive\n").unwrap();
    let picked = [LineRef { hunk: 0, line: 1 }];

    let err = repo
        .stage_lines("file.txt", &picked, false, Some(&shown.fingerprint))
        .unwrap_err();
    assert!(err.to_string().contains("changed since"), "{err}");
    assert_eq!(git(dir.path(), &["diff", "--cached", "--name-only"]), "");

    let fresh = repo.file_diff("file.txt", None, false, false).unwrap();
    assert_ne!(fresh.fingerprint, shown.fingerprint);
    repo.stage_lines("file.txt", &picked, false, Some(&fresh.fingerprint))
        .unwrap();
}

#[test]
fn commit_messages_keep_hash_lines() {
    let (dir, repo) = repo();
    fs::write(dir.path().join("b.txt"), "b").unwrap();
    repo.stage(&["b.txt".to_owned()]).unwrap();
    repo.commit("#123 Fix login\n\n# Steps\n- one", false)
        .unwrap();
    assert_eq!(
        git(dir.path(), &["log", "-1", "--format=%B"]),
        "#123 Fix login\n\n# Steps\n- one"
    );
}

#[test]
fn undo_refuses_when_head_moved_since() {
    let (dir, repo) = repo();
    let path = dir.path();
    fs::write(path.join("b.txt"), "b").unwrap();
    repo.stage(&["b.txt".to_owned()]).unwrap();
    let undo = repo.commit("Add b", false).unwrap();
    // A commit made in a terminal after the one being undone.
    fs::write(path.join("c.txt"), "c").unwrap();
    git(path, &["add", "."]);
    git(path, &["commit", "-qm", "Add c"]);

    assert!(repo.undo(&undo.action).is_err());
    assert_eq!(git(path, &["log", "-1", "--format=%s"]), "Add c");
}

#[test]
fn undo_refuses_on_another_branch() {
    let (dir, repo) = repo();
    let path = dir.path();
    fs::write(path.join("b.txt"), "b").unwrap();
    repo.stage(&["b.txt".to_owned()]).unwrap();
    let undo = repo.commit("Add b", false).unwrap();
    git(path, &["checkout", "-q", "-b", "other"]);
    let other = git(path, &["rev-parse", "other"]);

    assert!(repo.undo(&undo.action).is_err());
    assert_eq!(git(path, &["rev-parse", "other"]), other);
}

#[test]
fn undoing_a_checkout_never_treats_the_branch_as_a_path() {
    let (dir, repo) = repo();
    let path = dir.path();
    fs::create_dir(path.join("docs")).unwrap();
    fs::write(path.join("docs/guide.md"), "orig\n").unwrap();
    git(path, &["add", "."]);
    git(path, &["commit", "-qm", "docs"]);
    git(path, &["branch", "docs"]);
    repo.checkout_branch("docs").unwrap();
    // Undo of this checkout goes back to `docs`…
    let undo = repo.checkout_branch("main").unwrap();
    // …but that branch is deleted elsewhere, and docs/ has unsaved work.
    git(path, &["branch", "-D", "docs"]);
    fs::write(path.join("docs/guide.md"), "unsaved work\n").unwrap();

    assert!(repo.undo(&undo.action).is_err());
    assert_eq!(
        fs::read_to_string(path.join("docs/guide.md")).unwrap(),
        "unsaved work\n"
    );
}

#[test]
fn undoing_a_branch_creation_keeps_new_commits() {
    let (dir, repo) = repo();
    let path = dir.path();
    let undo = repo.create_branch("feature/x", None, true).unwrap();
    fs::write(path.join("x.txt"), "x").unwrap();
    git(path, &["add", "."]);
    git(path, &["commit", "-qm", "work on x"]);

    assert!(repo.undo(&undo.action).is_err());
    assert_eq!(
        git(path, &["log", "-1", "--format=%s", "feature/x"]),
        "work on x"
    );
    // Refused as a whole: still on the branch, not checked out back to main.
    assert_eq!(git(path, &["branch", "--show-current"]), "feature/x");
}

#[test]
fn undoing_a_discard_keeps_later_edits() {
    let (dir, repo) = repo();
    let file = dir.path().join("file.txt");
    fs::write(&file, "changed\n").unwrap();
    let undo = repo.discard(&["file.txt".to_owned()]).unwrap();
    fs::write(&file, "edited after the discard\n").unwrap();

    assert!(repo.undo(&undo.action).is_err());
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        "edited after the discard\n"
    );
}

#[test]
fn lineage_counts_match_git() {
    let (dir, repo) = repo();
    let path = dir.path();
    let commit = |name: &str| {
        fs::write(path.join(format!("{name}.txt")), name).unwrap();
        git(path, &["add", "."]);
        git(path, &["commit", "-qm", name]);
    };
    repo.create_branch("develop", None, true).unwrap();
    commit("d1");
    repo.create_branch("feature/a", None, true).unwrap();
    commit("a1");
    commit("a2");
    git(path, &["checkout", "-q", "develop"]);
    commit("d2");
    git(path, &["merge", "-q", "--no-edit", "feature/a"]);
    commit("d3");
    git(path, &["checkout", "-q", "feature/a"]);
    commit("a3");

    for b in repo.lineage().unwrap() {
        let Some(parent) = &b.parent else { continue };
        let counts = git(
            path,
            &[
                "rev-list",
                "--left-right",
                "--count",
                &format!("{parent}...{}", b.name),
            ],
        );
        assert_eq!(counts, format!("{}\t{}", b.behind, b.ahead), "{}", b.name);
        let base = git(path, &["merge-base", parent, &b.name]);
        assert_eq!(b.fork_point.as_deref(), Some(base.as_str()), "{}", b.name);
    }
}

#[test]
fn undoing_a_stash_pops_only_that_stash() {
    let (dir, repo) = repo();
    let path = dir.path();
    fs::write(path.join("file.txt"), "mine\n").unwrap();
    let undo = repo.stash_push(Some("mine"), false).unwrap();
    fs::write(path.join("file.txt"), "other\n").unwrap();
    git(path, &["stash", "push", "-q", "-m", "other"]);

    assert!(repo.undo(&undo.action).is_err());
    assert_eq!(repo.stashes().unwrap().len(), 2);
}

#[test]
fn discard_can_be_undone() {
    let (dir, repo) = repo();
    let file = dir.path().join("file.txt");
    fs::write(&file, "changed\n").unwrap();
    fs::write(dir.path().join("scratch.txt"), "notes").unwrap();

    let undo = repo
        .discard(&["file.txt".to_owned(), "scratch.txt".to_owned()])
        .unwrap();
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        "one\ntwo\nthree\nfour\nfive\n"
    );
    assert!(!dir.path().join("scratch.txt").exists());

    repo.undo(&undo.action).unwrap();
    assert_eq!(fs::read_to_string(&file).unwrap(), "changed\n");
    assert_eq!(
        fs::read_to_string(dir.path().join("scratch.txt")).unwrap(),
        "notes"
    );
}

#[test]
fn commit_and_undo_keeps_changes_staged() {
    let (dir, repo) = repo();
    fs::write(dir.path().join("b.txt"), "b").unwrap();
    repo.stage(&["b.txt".to_owned()]).unwrap();
    let undo = repo.commit("Add b\n\nWith a body.", false).unwrap();
    assert_eq!(
        git(dir.path(), &["log", "-1", "--format=%B"]),
        "Add b\n\nWith a body."
    );

    repo.undo(&undo.action).unwrap();
    assert_eq!(git(dir.path(), &["log", "-1", "--format=%s"]), "first");
    assert_eq!(status_of(&repo, "b.txt").0, Some(ChangeKind::Added));
}

#[test]
fn hard_reset_undo_brings_back_local_changes() {
    let (dir, repo) = repo();
    let first = git(dir.path(), &["rev-parse", "HEAD"]);
    fs::write(dir.path().join("file.txt"), "second\n").unwrap();
    git(dir.path(), &["commit", "-qam", "second"]);
    fs::write(dir.path().join("file.txt"), "work in progress\n").unwrap();

    let undo = repo.reset(&first, ResetMode::Hard).unwrap();
    assert_eq!(git(dir.path(), &["rev-parse", "HEAD"]), first);

    repo.undo(&undo.action).unwrap();
    assert_eq!(git(dir.path(), &["log", "-1", "--format=%s"]), "second");
    assert_eq!(
        fs::read_to_string(dir.path().join("file.txt")).unwrap(),
        "work in progress\n"
    );
}

#[test]
fn branch_create_checkout_delete_round_trip() {
    let (dir, repo) = repo();
    let undo = repo.create_branch("feature/login", None, true).unwrap();
    assert_eq!(
        repo.info().unwrap().head.branch.as_deref(),
        Some("feature/login")
    );
    assert_eq!(
        git(
            dir.path(),
            &["config", "branch.feature/login.heritree-parent"]
        ),
        "main"
    );
    repo.undo(&undo.action).unwrap();
    assert_eq!(repo.info().unwrap().head.branch.as_deref(), Some("main"));
    assert!(
        repo.refs()
            .unwrap()
            .iter()
            .all(|r| r.short_name != "feature/login")
    );

    repo.create_branch("tmp", None, false).unwrap();
    let undo = repo.delete_branch("tmp", false).unwrap();
    repo.undo(&undo.action).unwrap();
    assert!(repo.refs().unwrap().iter().any(|r| r.short_name == "tmp"));
}

#[test]
fn merge_conflict_reports_state_and_aborts() {
    let (dir, repo) = repo();
    repo.create_branch("other", None, true).unwrap();
    fs::write(dir.path().join("file.txt"), "theirs\n").unwrap();
    git(dir.path(), &["commit", "-qam", "theirs"]);
    repo.checkout_branch("main").unwrap();
    fs::write(dir.path().join("file.txt"), "ours\n").unwrap();
    git(dir.path(), &["commit", "-qam", "ours"]);

    assert!(repo.merge("other").is_err());
    assert_eq!(repo.state(), Some(heritree_core::RepoState::Merging));
    assert_eq!(status_of(&repo, "file.txt").0, Some(ChangeKind::Conflicted));
    repo.abort_operation().unwrap();
    assert_eq!(repo.state(), None);
}

#[test]
fn stash_push_and_drop_undo() {
    let (dir, repo) = repo();
    fs::write(dir.path().join("file.txt"), "stashed\n").unwrap();
    repo.stash_push(Some("wip"), false).unwrap();
    let stashes = repo.stashes().unwrap();
    assert_eq!(stashes.len(), 1);
    assert!(stashes[0].message.contains("wip"));

    let undo = repo.stash_drop(0).unwrap();
    assert!(repo.stashes().unwrap().is_empty());
    repo.undo(&undo.action).unwrap();
    assert_eq!(repo.stashes().unwrap().len(), 1);

    repo.stash_apply(0, true).unwrap();
    assert_eq!(
        fs::read_to_string(dir.path().join("file.txt")).unwrap(),
        "stashed\n"
    );
}

#[test]
fn commit_details_list_changed_files() {
    let (dir, repo) = repo();
    git(dir.path(), &["mv", "file.txt", "renamed.txt"]);
    fs::write(dir.path().join("extra.txt"), "x").unwrap();
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "-qm", "Move things\n\nBody text."]);
    let head = git(dir.path(), &["rev-parse", "HEAD"]);

    let details = repo.commit_details(&head).unwrap();
    assert_eq!(details.message, "Move things\n\nBody text.");
    assert_eq!(details.files.len(), 2);
    let renamed = details
        .files
        .iter()
        .find(|f| f.path == "renamed.txt")
        .unwrap();
    assert_eq!(renamed.kind, ChangeKind::Renamed);
    assert_eq!(renamed.original_path.as_deref(), Some("file.txt"));

    let diff = repo.commit_file_diff(&head, "extra.txt", None).unwrap();
    assert_eq!(diff.hunks[0].lines[0].text, "x");
    // The root commit diffs against the empty tree.
    let root = git(dir.path(), &["rev-list", "--max-parents=0", "HEAD"]);
    assert_eq!(repo.commit_details(&root).unwrap().files.len(), 1);
}

#[test]
fn lineage_uses_recorded_reflog_and_naming_signals() {
    let (dir, repo) = repo();
    let path = dir.path();
    // Recorded: created through the library.
    repo.create_branch("release/2.4", None, true).unwrap();
    fs::write(path.join("r.txt"), "r").unwrap();
    git(path, &["add", "."]);
    git(path, &["commit", "-qm", "release work"]);
    // Reflog: created with plain git from a named branch.
    git(path, &["branch", "hotfix/2.4.1", "release/2.4"]);
    // Convention: created from HEAD, so the reflog says nothing useful.
    git(path, &["checkout", "-q", "main"]);
    git(path, &["checkout", "-q", "-b", "feature/x"]);

    let lineage = repo.lineage().unwrap();
    let find = |name: &str| lineage.iter().find(|b| b.name == name).unwrap();
    assert_eq!(find("main").parent, None);
    let release = find("release/2.4");
    assert_eq!(release.parent.as_deref(), Some("main"));
    assert_eq!(release.source, Some(LineageSource::Recorded));
    assert_eq!(release.ahead, 1);
    let hotfix = find("hotfix/2.4.1");
    assert_eq!(hotfix.parent.as_deref(), Some("release/2.4"));
    assert_eq!(hotfix.source, Some(LineageSource::Reflog));
    let feature = find("feature/x");
    assert_eq!(feature.parent.as_deref(), Some("main"));
    assert_eq!(feature.source, Some(LineageSource::Convention));
}

#[test]
fn file_history_and_blame() {
    let (dir, repo) = repo();
    fs::write(dir.path().join("file.txt"), "one\nTWO\nthree\nfour\nfive\n").unwrap();
    git(dir.path(), &["commit", "-qam", "Shout two"]);
    let history = repo.file_history("file.txt", 10).unwrap();
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].summary, "Shout two");
    let blame = repo.blame("file.txt").unwrap();
    assert_eq!(blame.len(), 5);
    assert_eq!(blame[1].summary, "Shout two");
    assert_eq!(blame[0].summary, "first");
}

#[test]
fn every_write_lands_in_the_command_log() {
    let (dir, repo) = repo();
    fs::write(dir.path().join("logged.txt"), "x").unwrap();
    repo.stage(&["logged.txt".to_owned()]).unwrap();
    let log = heritree_core::command_log();
    assert!(
        log.iter()
            .any(|r| r.command == "git add -A -- logged.txt" && r.ok)
    );
}

#[test]
fn reads_file_versions_and_ignores() {
    use heritree_core::FileVersion;
    let (dir, repo) = repo();
    fs::write(dir.path().join(".gitignore"), "*.log\n").unwrap();
    fs::write(dir.path().join("file.txt"), "on disk\n").unwrap();

    let read = |v: FileVersion| {
        repo.file_version(&v)
            .unwrap()
            .map(|b| String::from_utf8(b).unwrap())
    };
    assert_eq!(
        read(FileVersion::Worktree {
            path: "file.txt".into()
        })
        .as_deref(),
        Some("on disk\n")
    );
    assert_eq!(
        read(FileVersion::Commit {
            rev: "HEAD".into(),
            path: "file.txt".into()
        })
        .as_deref(),
        Some("one\ntwo\nthree\nfour\nfive\n")
    );
    assert_eq!(
        read(FileVersion::Commit {
            rev: "HEAD^".into(),
            path: "file.txt".into()
        }),
        None
    );
    assert_eq!(
        read(FileVersion::Index {
            path: "missing.txt".into()
        }),
        None
    );

    let ignored = repo
        .ignored(&["build.log".into(), "file.txt".into()])
        .unwrap();
    assert_eq!(ignored, ["build.log"]);
    assert!(repo.ignored(&["file.txt".into()]).unwrap().is_empty());
}

#[test]
fn finds_repositories_below_a_folder() {
    let root = tempfile::tempdir().unwrap();
    for name in ["a", "group/b"] {
        let path = root.path().join(name);
        fs::create_dir_all(&path).unwrap();
        git(&path, &["init", "-q"]);
    }
    fs::create_dir_all(root.path().join("node_modules/c/.git")).unwrap();
    let found = heritree_core::find_repositories(root.path(), 3);
    assert_eq!(found.len(), 2, "{found:?}");
}

#[test]
fn drafts_and_opens_pull_requests() {
    let (dir, repo) = repo();
    let path = dir.path();
    let remote = tempfile::tempdir().unwrap();
    git(remote.path(), &["init", "-q", "--bare", "-b", "main"]);
    // Fetch and push go to the local bare repository; the web side is github.com.
    git(
        path,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/nick/demo.git",
        ],
    );
    git(
        path,
        &[
            "config",
            "remote.origin.pushurl",
            remote.path().to_str().unwrap(),
        ],
    );
    // No stored credentials, and the API is a local stand-in that knows of
    // one open pull request from feature/dark-mode into release/1.0.
    git(path, &["config", "credential.helper", ""]);
    let api = fake_api(
        r#"[{"number":9,"title":"Old","html_url":"https://github.com/nick/demo/pull/9","draft":false,
             "head":{"ref":"feature/dark-mode","repo":{"full_name":"nick/demo"}},"base":{"ref":"release/1.0"}}]"#,
    );
    git(path, &["config", "heritree.apiUrl", &api]);
    git(path, &["branch", "release/1.0"]);
    git(path, &["push", "-q", "-u", "origin", "main", "release/1.0"]);

    repo.create_branch("feature/dark-mode", Some("main"), true)
        .unwrap();
    for (name, msg) in [("a.txt", "Add tokens"), ("b.txt", "Use tokens")] {
        fs::write(path.join(name), "x\n").unwrap();
        git(path, &["add", name]);
        git(path, &["commit", "-q", "-m", msg]);
    }

    let draft = repo.pull_request_draft(None).unwrap();
    assert_eq!(draft.branch, "feature/dark-mode");
    assert_eq!(draft.host, HostKind::GitHub);
    assert_eq!(draft.web_url, "https://github.com/nick/demo");
    // release/1.0 already has a pull request from this branch, so it is not offered.
    assert_eq!(draft.bases, ["main"]);
    assert_eq!(draft.open.len(), 1);
    assert_eq!(draft.open[0].base, "release/1.0");
    assert_eq!(draft.base.as_deref(), Some("main"));
    assert_eq!(draft.title, "Dark mode");
    assert_eq!(draft.body, "- Add tokens\n- Use tokens");
    assert_eq!(
        (draft.on_remote, draft.unpushed, draft.via_api),
        (false, 2, true)
    );

    // Without credentials Heritree pushes the branch and hands over the browser page.
    let pr = repo
        .create_pull_request(&NewPullRequest {
            branch: draft.branch.clone(),
            base: "main".into(),
            title: draft.title.clone(),
            body: draft.body.clone(),
            draft: false,
        })
        .unwrap();
    assert_eq!(pr.outcome, PullRequestOutcome::OpenInBrowser);
    let open = repo.open_pull_requests().unwrap();
    assert_eq!((open.len(), open[0].number), (1, 9));
    assert!(
        pr.url
            .starts_with("https://github.com/nick/demo/compare/main...feature/dark-mode?expand=1&title=Dark%20mode"),
        "{}",
        pr.url
    );
    assert_eq!(
        git(remote.path(), &["rev-parse", "feature/dark-mode"]),
        git(path, &["rev-parse", "feature/dark-mode"])
    );
    assert_eq!(
        git(
            path,
            &["rev-parse", "--abbrev-ref", "feature/dark-mode@{upstream}"]
        ),
        "origin/feature/dark-mode"
    );

    // A single commit becomes the title and description.
    git(path, &["checkout", "-q", "-b", "fix/login", "main"]);
    fs::write(path.join("c.txt"), "x\n").unwrap();
    git(path, &["add", "c.txt"]);
    git(
        path,
        &[
            "commit",
            "-q",
            "-m",
            "Fix login on Safari",
            "-m",
            "Cookies were blocked.",
        ],
    );
    let draft = repo.pull_request_draft(None).unwrap();
    assert_eq!(
        (draft.title.as_str(), draft.body.as_str()),
        ("Fix login on Safari", "Cookies were blocked.")
    );
}

/// An HTTP server on localhost that answers every request with `body`.
fn fake_api(body: &'static str) -> String {
    use std::io::{BufRead, BufReader, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap() > 2 {
                line.clear();
            }
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    url
}
