use std::{
    collections::HashSet,
    env, fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

use crate::Result;

const DENYLIST_ENV: &str = "SWAGE_ESTATE_DENYLIST";

pub(crate) fn check_configured_estate_leakage() -> Result<()> {
    match env::var_os(DENYLIST_ENV) {
        Some(path) => check_denylist(Path::new(&path)),
        None => {
            println!("==> Estate-leakage check skipped ({DENYLIST_ENV} is unset)");
            Ok(())
        }
    }
}

pub(crate) fn check_estate_leakage() -> Result<()> {
    let denylist_path = env::var_os(DENYLIST_ENV)
        .ok_or_else(|| format!("set {DENYLIST_ENV} to the path of an external denylist"))?;
    check_denylist(Path::new(&denylist_path))
}

fn check_denylist(path: &Path) -> Result<()> {
    let denylist = fs::read_to_string(path)
        .map_err(|error| format!("cannot read {DENYLIST_ENV} as UTF-8: {error}"))?;
    scan_index(&denylist, Path::new("."))?;
    println!("==> No estate terms found in the Git index");
    Ok(())
}

fn scan_index(denylist: &str, directory: &Path) -> Result<()> {
    let terms: Vec<_> = denylist
        .lines()
        .map(str::trim)
        .filter(|term| !term.is_empty())
        .collect();
    if terms.is_empty() || terms.iter().any(|term| term.contains('\0')) {
        return Err("estate denylist must contain non-empty terms without NUL bytes".into());
    }

    // Git limits both index searches to the current directory. Resolve the
    // root using Git's relative path so the repository name need not be UTF-8.
    let top = Command::new("git")
        .current_dir(directory)
        .args(["rev-parse", "--show-cdup"])
        .stderr(Stdio::null())
        .output()?;
    if !top.status.success() {
        return Err(format!(
            "git rev-parse could not find the repository root ({})",
            top.status
        )
        .into());
    }
    let root = directory.join(std::str::from_utf8(&top.stdout)?.trim_end_matches('\n'));

    // Search the index so the check covers the content that would be published,
    // including staged additions and files marked binary or ignored on disk.
    let mut grep = Command::new("git")
        .current_dir(&root)
        .env("LC_ALL", "C")
        .args([
            "grep",
            "--cached",
            "--full-name",
            "--no-color",
            "--no-textconv",
            "--no-recurse-submodules",
            "--text",
            "--ignore-case",
            "--files-with-matches",
            "--null",
            "--fixed-strings",
            "-f",
            "-",
            "--",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut patterns = grep.stdin.take().ok_or("git grep has no pattern input")?;
    let write_result = patterns.write_all(terms.join("\n").as_bytes());
    drop(patterns);
    let matches = grep.wait_with_output()?;
    if !matches.status.success() && matches.status.code() != Some(1) {
        return Err(format!("git grep could not scan the index ({})", matches.status).into());
    }
    write_result?;

    let paths = Command::new("git")
        .current_dir(&root)
        .args(["ls-files", "--stage", "--full-name", "-z"])
        .output()?;
    if !paths.status.success() {
        return Err(format!("git ls-files could not list the index ({})", paths.status).into());
    }

    let content_matches: HashSet<_> = nul_separated(&matches.stdout).collect();
    let mut withheld_paths = HashSet::new();
    let mut reported_paths = HashSet::new();
    let mut details = Vec::new();
    for entry in nul_separated(&paths.stdout) {
        // --stage writes mode, object ID and stage before the first tab.
        let mut fields = entry.splitn(2, |&byte| byte == b'\t');
        let metadata = fields.next().unwrap_or_default();
        let path = fields.next().ok_or("malformed Git index entry")?;
        if contains_term(path, &terms) {
            withheld_paths.insert(path);
        } else if (content_matches.contains(path)
            || symlink_target_matches(metadata, &root, &terms)?)
            && reported_paths.insert(path)
        {
            details.push(format!("  {:?}", String::from_utf8_lossy(path)));
        }
    }
    if !withheld_paths.is_empty() {
        details.push(format!(
            "  Matching paths withheld ({})",
            withheld_paths.len()
        ));
    }
    if details.is_empty() {
        return Ok(());
    }
    Err(format!(
        "estate terms found in the Git index\n{}",
        details.join("\n")
    )
    .into())
}

fn symlink_target_matches(metadata: &[u8], root: &Path, terms: &[&str]) -> Result<bool> {
    let Some(link_entry) = metadata.strip_prefix(b"120000 ") else {
        return Ok(false);
    };
    let object_id = link_entry
        .split(|&byte| byte == b' ')
        .next()
        .unwrap_or_default();
    // git grep skips symlinks. Read the staged blob directly so neither the
    // working-tree link nor the file it points to can affect the scan.
    let target = Command::new("git")
        .current_dir(root)
        .args(["cat-file", "blob", std::str::from_utf8(object_id)?])
        .stderr(Stdio::null())
        .output()?;
    if !target.status.success() {
        return Err(format!(
            "git cat-file could not read a staged symlink ({})",
            target.status
        )
        .into());
    }
    Ok(contains_term(&target.stdout, terms))
}

fn contains_term(bytes: &[u8], terms: &[&str]) -> bool {
    terms.iter().any(|term| {
        bytes
            .windows(term.len())
            .any(|part| part.eq_ignore_ascii_case(term.as_bytes()))
    })
}

fn nul_separated(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    bytes
        .split(|&byte| byte == 0)
        .filter(|path| !path.is_empty())
}

#[cfg(test)]
mod tests {
    use std::{
        path::{Path, PathBuf},
        time::{SystemTime, UNIX_EPOCH},
    };

    use super::*;

    struct Repository(PathBuf);

    impl Repository {
        fn new() -> Self {
            let id = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("current time")
                .as_nanos();
            let path =
                env::temp_dir().join(format!("swage-estate-check-{}-{id}", std::process::id()));
            fs::create_dir(&path).expect("create test directory");
            let repo = Self(path);
            repo.git(&["init", "--quiet"]);
            repo
        }

        fn git(&self, args: &[&str]) {
            let result = Command::new("git")
                .current_dir(&self.0)
                .args(args)
                .output()
                .expect("git command");
            assert!(result.status.success(), "{:?}", result.stderr);
        }

        fn write(&self, path: &str, contents: impl AsRef<[u8]>) {
            fs::write(self.0.join(path), contents).expect("write fixture");
        }
    }

    impl Drop for Repository {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn checks_staged_content_and_paths_without_printing_terms() {
        let repo = Repository::new();
        repo.write("asset.bin", b"\0service=XtAsK.PrIvAtE+TeSt\0");
        repo.write("xtask.private+test.txt", "ordinary text");
        repo.git(&["add", "--", "asset.bin", "xtask.private+test.txt"]);
        repo.write("asset.bin", "clean unstaged copy");

        let error = scan_index("  xtask.private+test \r\n\r\n", &repo.0)
            .expect_err("staged content and path should be refused")
            .to_string();
        assert!(error.contains("asset.bin"), "{error}");
        assert!(error.contains("Matching paths withheld (1)"), "{error}");
        assert!(!error.to_ascii_lowercase().contains("xtask.private+test"));
    }

    #[test]
    fn accepts_clean_index_and_untracked_matches() {
        let repo = Repository::new();
        repo.write("tracked.txt", "xtaskXprivate+test");
        repo.git(&["add", "--", "tracked.txt"]);
        repo.write("tracked.txt", "xtask.private+test");
        repo.write("untracked.txt", "xtask.private+test");
        scan_index("\nxtask.private+test\n", &repo.0).expect("clean index");
    }

    #[test]
    fn checks_the_whole_index_from_a_subdirectory() {
        let repo = Repository::new();
        let subdirectory = repo.0.join("nested");
        fs::create_dir(&subdirectory).expect("create nested directory");
        repo.write("root.txt", "xtask.private+test");
        repo.git(&["add", "--", "root.txt"]);

        let error = scan_index("xtask.private+test", &subdirectory)
            .expect_err("staged match at repository root should be refused")
            .to_string();
        assert!(error.contains("root.txt"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn checks_staged_symlink_targets_without_following_links() {
        use std::os::unix::fs::symlink;

        let repo = Repository::new();
        let link = repo.0.join("public\tlink");
        symlink("private/XtAsK.PrIvAtE+TeSt", &link).expect("create symlink");
        repo.git(&["add", "--", "public\tlink"]);
        fs::remove_file(&link).expect("remove working-tree link");
        repo.write("ordinary-target", "xtask.private+test");
        symlink("ordinary-target", &link).expect("replace working-tree link");

        let error = scan_index("xtask.private+test", &repo.0)
            .expect_err("staged symlink target should be refused")
            .to_string();
        assert!(error.contains(r"public\tlink"), "{error}");
        assert!(!error.to_ascii_lowercase().contains("xtask.private+test"));

        repo.git(&["add", "--", "public\tlink"]);
        scan_index("xtask.private+test", &repo.0).expect("clean staged target text");
    }

    #[test]
    fn rejects_unusable_lists() {
        for denylist in ["", " \n\t\n", "good\nbad\0term\n"] {
            let error = scan_index(denylist, Path::new("."))
                .expect_err("invalid denylist")
                .to_string();
            assert!(error.contains("without NUL bytes"), "{error}");
        }
    }
}
