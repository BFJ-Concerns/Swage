#![allow(clippy::unwrap_used)]

use std::{
    env, fs,
    path::PathBuf,
    process::{Command, Output},
    time::{SystemTime, UNIX_EPOCH},
};

struct TestRepository(PathBuf);

impl TestRepository {
    fn new() -> Self {
        let root = env::temp_dir().join(format!(
            "swage-tracker-tags-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        ));
        fs::create_dir(&root).unwrap();
        let repo = Self(root);
        repo.git(&["init", "--quiet"]);
        repo
    }

    fn git(&self, args: &[&str]) {
        let output = Command::new("git")
            .args(args)
            .current_dir(&self.0)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn write(&self, path: &str, contents: &str) {
        fs::write(self.0.join(path), contents).unwrap();
    }

    fn scan(&self) -> Output {
        Command::new(env!("CARGO_BIN_EXE_xtask"))
            .current_dir(&self.0)
            .arg("check-tracker-tags")
            .output()
            .unwrap()
    }
}

impl Drop for TestRepository {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn catches_retired_tracker_ids_in_comments_strings_and_prose() {
    let repo = TestRepository::new();
    repo.write(
        "source.rs",
        &format!(
            "let note = \"covered by [{}]\"; // [{}] [{}]",
            "byi8", "rrak", "8uce"
        ),
    );
    repo.write(
        "notes.md",
        &format!(
            "Related work [{}, {}] and [{}/{}].",
            "0oq4", "8xkg", "xswh", "ivea"
        ),
    );
    repo.git(&["add", "--", "source.rs", "notes.md"]);

    let output = repo.scan();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    for (path, id) in [
        ("source.rs", "byi8"),
        ("source.rs", "rrak"),
        ("source.rs", "8uce"),
        ("notes.md", "0oq4, 8xkg"),
        ("notes.md", "xswh/ivea"),
    ] {
        assert!(stderr.contains(&format!("{path}:1 [{id}]")), "{stderr}");
    }
}

#[test]
fn catches_retired_members_in_padded_and_mixed_groups() {
    let repo = TestRepository::new();
    let groups = [
        format!("[ {} ]", "8uce"),
        format!("[reference / {}]", "rrak"),
        format!("[{}, longer_item]", "byi8"),
        format!("[a / {} / description]", "0oq4"),
    ];
    repo.write("notes.md", &groups.join("\n"));
    repo.git(&["add", "notes.md"]);

    let output = repo.scan();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    for (line, group) in groups.iter().enumerate() {
        assert!(
            stderr.contains(&format!("notes.md:{} {group}", line + 1)),
            "{stderr}"
        );
    }
}

#[test]
fn accepts_ordinary_source_and_prose() {
    let repo = TestRepository::new();
    repo.write(
        "source.rs",
        "let value = entries[kind]; let [item] = items; let bytes = [0xff];",
    );
    repo.write(
        "notes.md",
        "Install [just](https://just.systems/) and read [this][link]. \
         The [utf8] label, [r2d2], and [1234] are ordinary text. \
         So are [ longer / 8uceful ] and [ item, reference ].",
    );
    repo.git(&["add", "--", "source.rs", "notes.md"]);

    let output = repo.scan();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn skips_ignored_untracked_and_deleted_paths() {
    let repo = TestRepository::new();
    repo.write(".gitignore", "/ignored.rs\n");
    let tag = format!("// [{}]\n", "8uce");
    repo.write("ignored.rs", &tag);
    repo.write("untracked.rs", &tag);
    repo.write("deleted.rs", &tag);
    repo.git(&["add", "--", ".gitignore", "deleted.rs"]);
    repo.git(&["add", "--force", "--", "ignored.rs"]);
    fs::remove_file(repo.0.join("deleted.rs")).unwrap();

    let output = repo.scan();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
