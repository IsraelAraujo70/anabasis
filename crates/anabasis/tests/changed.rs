//! `check --changed`: only the entities whose slice differs from the one at
//! the merge base are checked, and the others are listed as unchanged. Each
//! test makes a git repository holding a copy of `fixtures/two-entities`.

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

use common::{BIN, TempDir, UNGUARDED_SEND, copy_fixture, edit, entities, names, verdict};
use serde_json::Value;

struct Repo {
    dir: TempDir,
    /// Where the project is in the repository.
    at: &'static str,
}

impl Repo {
    /// A repository whose first commit holds the fixture in `app/`.
    fn new(name: &str) -> Repo {
        Repo::new_at(name, "app")
    }

    fn new_at(name: &str, at: &'static str) -> Repo {
        let repo = Repo::empty_at(name, at);
        copy_fixture("two-entities", &repo.project());
        repo.commit("the project");
        repo
    }

    fn empty(name: &str) -> Repo {
        Repo::empty_at(name, "app")
    }

    fn empty_at(name: &str, at: &'static str) -> Repo {
        let repo = Repo {
            dir: TempDir::new(&format!("changed-{name}")),
            at,
        };
        repo.git(&["init", "--quiet", "--initial-branch=main"]);
        repo
    }

    fn project(&self) -> PathBuf {
        self.dir.0.join(self.at)
    }

    fn file(&self, rel: &str) -> PathBuf {
        self.project().join(rel)
    }

    fn git(&self, args: &[&str]) {
        let out = Command::new("git")
            .current_dir(&self.dir.0)
            .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
            .args(args)
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn commit(&self, message: &str) {
        self.git(&["add", "--all"]);
        self.git(&["commit", "--quiet", "--allow-empty", "-m", message]);
    }

    /// `anabasis check --changed <rev> --format json`: the exit code and the report.
    fn check_changed(&self, rev: &str) -> (i32, Value) {
        let out = self.run(rev, "json");
        let report = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "not JSON ({e}): {}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
        });
        (out.status.code().expect("an exit code"), report)
    }

    fn run(&self, rev: &str, format: &str) -> std::process::Output {
        Command::new(BIN)
            .args(["check", "--changed", rev, "--format", format])
            .arg(self.project())
            .output()
            .expect("the binary runs")
    }
}

fn plant(file: &Path, (_, from, to): (&str, &str, &str)) {
    edit(file, from, to);
}

#[test]
fn a_clean_tree_checks_nothing() {
    common::require_everystate();
    let repo = Repo::new("clean");
    let (code, report) = repo.check_changed("HEAD");
    assert_eq!(code, 0, "{report}");
    assert_eq!(entities(&report), Vec::<String>::new());
    assert_eq!(names(&report["unchanged"]), ["Order", "Invoice"]);
    assert!(report["since"].is_string(), "{report}");
}

#[test]
fn an_uncommitted_change_checks_only_the_entity_it_touches() {
    common::require_everystate();
    let repo = Repo::new("uncommitted");
    plant(&repo.file(UNGUARDED_SEND.0), UNGUARDED_SEND);
    let (code, report) = repo.check_changed("HEAD");
    assert_eq!(code, 1, "{report}");
    assert_eq!(entities(&report), ["Invoice"]);
    assert_eq!(verdict(&report, "Invoice", "terminal-is-final"), "violated");
    assert_eq!(names(&report["unchanged"]), ["Order"]);
}

/// A branch is compared with the commit it left `main` at, so what `main`
/// changed since is not the branch's change.
#[test]
fn a_branch_is_compared_with_where_it_left_the_base() {
    common::require_everystate();
    let repo = Repo::new("branch");
    repo.git(&["checkout", "--quiet", "-b", "feature"]);
    plant(&repo.file(UNGUARDED_SEND.0), UNGUARDED_SEND);
    repo.commit("drop the guard of send");
    repo.git(&["checkout", "--quiet", "main"]);
    edit(
        &repo.file("src/orders.controller.ts"),
        "where: { id, status: 'OPEN' },\n      data: { status: 'PAID' },",
        "where: { id },\n      data: { status: 'PAID' },",
    );
    repo.commit("main moves on, in Order");
    repo.git(&["checkout", "--quiet", "feature"]);

    let (code, report) = repo.check_changed("main");
    assert_eq!(code, 1, "{report}");
    assert_eq!(entities(&report), ["Invoice"]);
    assert_eq!(names(&report["unchanged"]), ["Order"]);
}

/// When the base has no project to compare with (or one that cannot be
/// read), nothing is assumed unchanged.
#[test]
fn a_base_without_the_project_checks_everything() {
    common::require_everystate();
    let repo = Repo::empty("no-base");
    repo.commit("nothing yet");
    copy_fixture("two-entities", &repo.project());
    repo.commit("the project");

    let (code, report) = repo.check_changed("HEAD~1");
    assert_eq!(code, 0, "{report}");
    assert_eq!(entities(&report), ["Order", "Invoice"]);
    assert_eq!(names(&report["unchanged"]), Vec::<String>::new());
    let notes = names(&report["notes"]);
    assert!(
        notes.len() == 1 && notes[0].contains("every entity is checked"),
        "{notes:?}"
    );
}

/// A submodule is copied as an empty directory, so the base cannot show
/// what code it held: removing it must not look like no change.
#[test]
fn a_base_with_a_submodule_checks_everything() {
    common::require_everystate();
    let repo = Repo::new("submodule");
    repo.git(&[
        "update-index",
        "--add",
        "--cacheinfo",
        "160000,0123456789abcdef0123456789abcdef01234567,app/src/vendor",
    ]);
    repo.git(&["commit", "--quiet", "-m", "a submodule in the project"]);
    repo.git(&["rm", "--quiet", "--cached", "app/src/vendor"]);
    repo.git(&["commit", "--quiet", "-m", "the submodule is gone"]);

    let (code, report) = repo.check_changed("HEAD~1");
    assert_eq!(code, 0, "{report}");
    assert_eq!(entities(&report), ["Order", "Invoice"]);
    let notes = names(&report["notes"]);
    assert!(
        notes.len() == 1 && notes[0].contains("app/src/vendor is a git submodule"),
        "{notes:?}"
    );
}

#[test]
fn the_text_report_names_what_it_did_not_check() {
    common::require_everystate();
    let repo = Repo::new("text");
    let out = repo.run("HEAD", "text");
    let text = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{text}");
    assert!(text.contains("not checked: Order, Invoice"), "{text}");
}

/// The project's directory is matched as a path: `app*` is not also
/// `app2`, whose submodule has nothing to do with the project.
#[test]
fn the_project_path_is_not_a_pattern() {
    common::require_everystate();
    let repo = Repo::new_at("literal", "app*");
    repo.git(&[
        "update-index",
        "--add",
        "--cacheinfo",
        "160000,0123456789abcdef0123456789abcdef01234567,app2/vendor",
    ]);
    repo.git(&["commit", "--quiet", "-m", "a submodule next to the project"]);

    let (code, report) = repo.check_changed("HEAD");
    assert_eq!(code, 0, "{report}");
    assert_eq!(entities(&report), Vec::<String>::new());
    assert_eq!(names(&report["notes"]), Vec::<String>::new());
}

/// `--changed` needs a commit to compare with; it never guesses one.
#[test]
fn changed_needs_a_ref() {
    let repo = Repo::new("needs-ref");
    let out = Command::new(BIN)
        .arg("check")
        .arg(repo.project())
        .arg("--changed")
        .output()
        .expect("the binary runs");
    assert_eq!(out.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("a value is required for '--changed <REF>'"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
