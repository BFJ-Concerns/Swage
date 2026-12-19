//! Changelog entries kept one to a file until a release gathers them.
//!
//! A change that people will notice adds its entry as a file of its own under
//! `changelog.d/<section>/`, so two changes never edit the same lines and land
//! without conflicting. `gather-changelog` moves every entry into
//! `CHANGELOG.md`'s Unreleased section under the section's heading, oldest
//! first, and deletes the files; the release then names that section as it
//! always has. `check-changelog-entries` refuses an entry the gathering would
//! refuse, so a malformed one fails its own change's gate and not a release.

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use crate::Result;

const ENTRIES_DIR: &str = "changelog.d";
const CHANGELOG: &str = "CHANGELOG.md";
const UNRELEASED_HEADING: &str = "## Unreleased";
/// The file in `changelog.d/` that says how to write an entry; never gathered.
const GUIDE: &str = "README.md";

/// The sections an entry can belong to, as (directory, heading), in the order
/// a release lists them.
const SECTIONS: [(&str, &str); 5] = [
    ("before-upgrading", "Before upgrading"),
    ("added", "Added"),
    ("changed", "Changed"),
    ("removed", "Removed"),
    ("fixed", "Fixed"),
];

#[derive(Debug)]
struct Entry {
    path: PathBuf,
    /// Index into [`SECTIONS`].
    section: usize,
    text: String,
}

pub(crate) fn check_changelog_entries() -> Result<()> {
    let entries = read_entries(Path::new(ENTRIES_DIR))?;
    let changelog = fs::read_to_string(CHANGELOG)?;
    fold_into_unreleased(&changelog, &entries)?;
    println!(
        "==> {} changelog {} ready to gather",
        entries.len(),
        if entries.len() == 1 {
            "entry is"
        } else {
            "entries are"
        }
    );
    Ok(())
}

pub(crate) fn gather_changelog() -> Result<()> {
    let mut entries = read_entries(Path::new(ENTRIES_DIR))?;
    if entries.is_empty() {
        println!("==> No changelog entries to gather under {ENTRIES_DIR}/");
        return Ok(());
    }
    order_by_first_commit(&mut entries)?;
    let changelog = fs::read_to_string(CHANGELOG)?;
    let gathered = fold_into_unreleased(&changelog, &entries)?;
    // The changelog is written before any entry is deleted, so a failure
    // part-way leaves every entry either gathered or still in place.
    fs::write(CHANGELOG, gathered)?;
    for entry in &entries {
        fs::remove_file(&entry.path)?;
        println!("    gathered {}", entry.path.display());
    }
    println!(
        "==> Gathered {} changelog entries into {CHANGELOG}'s Unreleased section",
        entries.len()
    );
    Ok(())
}

/// Reads every entry under `root`, sorted by path. Anything there that is not
/// an entry in a known section, or the guide, is refused by name, so a
/// misplaced file is never left behind by a release.
fn read_entries(root: &Path) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();
    let mut refused = Vec::new();
    let listing = match fs::read_dir(root) {
        Ok(listing) => listing,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(entries),
        Err(error) => return Err(format!("cannot read {}: {error}", root.display()).into()),
    };
    for item in listing {
        let item = item?;
        let path = item.path();
        let name = item.file_name();
        let kind = item.file_type()?;
        if kind.is_file() && name == GUIDE {
            continue;
        }
        let section = SECTIONS
            .iter()
            .position(|(directory, _)| name == *directory);
        let Some(section) = section.filter(|_| kind.is_dir()) else {
            refused.push(format!(
                "{}: not a section directory ({})",
                path.display(),
                section_directories()
            ));
            continue;
        };
        for file in fs::read_dir(&path)? {
            let file = file?;
            let path = file.path();
            if !file.file_type()?.is_file() || path.extension().is_none_or(|ext| ext != "md") {
                refused.push(format!("{}: an entry is a `.md` file", path.display()));
                continue;
            }
            match entry_text(&fs::read_to_string(&path)?) {
                Ok(text) => entries.push(Entry {
                    path,
                    section,
                    text,
                }),
                Err(reason) => refused.push(format!("{}: {reason}", path.display())),
            }
        }
    }
    if !refused.is_empty() {
        return Err(format!(
            "changelog entries that cannot be gathered:\n  {}\nSee {ENTRIES_DIR}/{GUIDE}.",
            refused.join("\n  ")
        )
        .into());
    }
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(entries)
}

fn section_directories() -> String {
    SECTIONS
        .iter()
        .map(|(directory, _)| *directory)
        .collect::<Vec<_>>()
        .join(", ")
}

/// An entry is one list item, written as it will read in the changelog.
fn entry_text(contents: &str) -> std::result::Result<String, &'static str> {
    let text = contents.trim();
    if text.is_empty() {
        return Err("the entry is empty");
    }
    if !text.starts_with("- ") {
        return Err("an entry is one list item, starting `- `");
    }
    if text.lines().any(|line| line.starts_with('#')) {
        return Err("an entry holds no heading; its directory names its section");
    }
    if text
        .lines()
        .skip(1)
        .any(|line| line.starts_with("- ") || line.starts_with("* "))
    {
        return Err("a file holds one entry; write each in a file of its own");
    }
    Ok(text.to_owned())
}

/// Orders entries by when they first reached the history, oldest first, as
/// they would have been appended by hand; one not yet committed comes last.
/// Ties, and entries made in one commit, keep their path order.
fn order_by_first_commit(entries: &mut [Entry]) -> Result<()> {
    let output = Command::new("git")
        .args([
            "log",
            "--diff-filter=A",
            "--format=%x00%at",
            "--name-only",
            "--no-renames",
            "--",
            ENTRIES_DIR,
        ])
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "git log failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    let added = first_added_times(&String::from_utf8_lossy(&output.stdout));
    entries.sort_by_key(|entry| {
        let time = entry
            .path
            .to_str()
            .and_then(|path| added.get(path))
            .copied()
            .unwrap_or(i64::MAX);
        (time, entry.path.clone())
    });
    Ok(())
}

/// Reads `git log --format=%x00%at --name-only` output, newest first, into
/// the earliest time each path was added.
fn first_added_times(log: &str) -> HashMap<String, i64> {
    let mut added = HashMap::new();
    for commit in log.split('\0').filter(|commit| !commit.trim().is_empty()) {
        let mut lines = commit.lines();
        let Some(time) = lines.next().and_then(|time| time.trim().parse().ok()) else {
            continue;
        };
        for path in lines.map(str::trim).filter(|path| !path.is_empty()) {
            // Older commits come later, so the last time seen is the first.
            added.insert(path.to_owned(), time);
        }
    }
    added
}

/// Returns `changelog` with each entry appended to its section under the
/// Unreleased heading. A section the Unreleased list does not have yet is
/// placed in release order among those it has.
fn fold_into_unreleased(changelog: &str, entries: &[Entry]) -> Result<String> {
    let lines: Vec<&str> = changelog.lines().collect();
    let start = lines
        .iter()
        .position(|line| line.trim_end() == UNRELEASED_HEADING)
        .ok_or_else(|| format!("{CHANGELOG} has no `{UNRELEASED_HEADING}` heading"))?;
    let end = lines[start + 1..]
        .iter()
        .position(|line| line.starts_with("## "))
        .map_or(lines.len(), |offset| start + 1 + offset);

    let mut preamble = Vec::new();
    let mut sections: Vec<(String, Vec<String>)> = Vec::new();
    for line in &lines[start + 1..end] {
        if let Some(heading) = line.strip_prefix("### ") {
            sections.push((heading.trim().to_owned(), Vec::new()));
        } else if let Some((_, body)) = sections.last_mut() {
            body.push((*line).to_owned());
        } else {
            preamble.push((*line).to_owned());
        }
    }

    for (section, (_, heading)) in SECTIONS.iter().enumerate() {
        let texts: Vec<&str> = entries
            .iter()
            .filter(|entry| entry.section == section)
            .map(|entry| entry.text.as_str())
            .collect();
        if texts.is_empty() {
            continue;
        }
        let index = match sections.iter().position(|(name, _)| name == heading) {
            Some(index) => index,
            None => {
                let later = sections
                    .iter()
                    .position(|(name, _)| {
                        SECTIONS
                            .iter()
                            .position(|(_, known)| known == name)
                            .is_some_and(|order| order > section)
                    })
                    .unwrap_or(sections.len());
                sections.insert(later, ((*heading).to_owned(), Vec::new()));
                later
            }
        };
        let body = &mut sections[index].1;
        trim_blank_lines(body);
        for text in texts {
            if !body.is_empty() {
                body.push(String::new());
            }
            body.extend(text.lines().map(str::to_owned));
        }
    }

    let mut out = String::new();
    for line in &lines[..start] {
        out.push_str(line);
        out.push('\n');
    }
    out.push_str(UNRELEASED_HEADING);
    out.push_str("\n\n");
    trim_blank_lines(&mut preamble);
    if !preamble.is_empty() {
        out.push_str(&preamble.join("\n"));
        out.push_str("\n\n");
    }
    for (heading, mut body) in sections {
        trim_blank_lines(&mut body);
        out.push_str("### ");
        out.push_str(&heading);
        out.push_str("\n\n");
        if !body.is_empty() {
            out.push_str(&body.join("\n"));
            out.push_str("\n\n");
        }
    }
    if end < lines.len() {
        for line in &lines[end..] {
            out.push_str(line);
            out.push('\n');
        }
    } else {
        out.truncate(out.trim_end().len());
        out.push('\n');
    }
    Ok(out)
}

fn trim_blank_lines(lines: &mut Vec<String>) {
    while lines.last().is_some_and(|line| line.trim().is_empty()) {
        lines.pop();
    }
    let leading = lines
        .iter()
        .take_while(|line| line.trim().is_empty())
        .count();
    lines.drain(..leading);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(section: &str, text: &str) -> Entry {
        Entry {
            path: PathBuf::from(format!("{ENTRIES_DIR}/{section}/{text}.md")),
            section: SECTIONS
                .iter()
                .position(|(directory, _)| *directory == section)
                .unwrap(),
            text: text.to_owned(),
        }
    }

    const RELEASED: &str =
        "# Changelog\n\nIntro.\n\n## Unreleased\n\n## 0.0.7\n\n### Added\n\n- Old.\n";

    #[test]
    fn entries_land_under_their_headings_in_release_order_above_the_last_release() {
        let entries = [
            entry("fixed", "- Stop works."),
            entry("added", "- A thing.\n  Wrapped."),
            entry("added", "- Another."),
            entry("before-upgrading", "- Check this."),
        ];
        let folded = fold_into_unreleased(RELEASED, &entries).unwrap();
        assert_eq!(
            folded,
            "# Changelog\n\nIntro.\n\n## Unreleased\n\n### Before upgrading\n\n- Check this.\n\n\
             ### Added\n\n- A thing.\n  Wrapped.\n\n- Another.\n\n### Fixed\n\n- Stop works.\n\n\
             ## 0.0.7\n\n### Added\n\n- Old.\n"
        );
    }

    #[test]
    fn entries_join_a_section_written_by_hand_and_a_new_section_takes_its_place() {
        let changelog =
            "## Unreleased\n\n### Added\n\n- By hand.\n\n### Fixed\n\n- Mended.\n\n## 0.0.7\n";
        let entries = [entry("added", "- Gathered."), entry("changed", "- Moved.")];
        let folded = fold_into_unreleased(changelog, &entries).unwrap();
        assert_eq!(
            folded,
            "## Unreleased\n\n### Added\n\n- By hand.\n\n- Gathered.\n\n### Changed\n\n- Moved.\n\n\
             ### Fixed\n\n- Mended.\n\n## 0.0.7\n"
        );
    }

    #[test]
    fn a_changelog_with_nothing_released_ends_after_the_last_entry() {
        let folded = fold_into_unreleased(
            "# Changelog\n\n## Unreleased\n",
            &[entry("fixed", "- One.")],
        )
        .unwrap();
        assert_eq!(
            folded,
            "# Changelog\n\n## Unreleased\n\n### Fixed\n\n- One.\n"
        );
    }

    #[test]
    fn a_changelog_without_an_unreleased_heading_is_refused() {
        let error = fold_into_unreleased("# Changelog\n\n## 0.0.7\n", &[]).unwrap_err();
        assert!(error.to_string().contains("## Unreleased"), "{error}");
    }

    #[test]
    fn an_entry_is_one_list_item_without_a_heading() {
        assert_eq!(
            entry_text("\n- Fine.\n  Still fine.\n").unwrap(),
            "- Fine.\n  Still fine."
        );
        assert!(entry_text("  \n").is_err());
        assert!(entry_text("Prose without a bullet.").is_err());
        assert!(entry_text("- One.\n### Fixed").is_err());
        assert!(entry_text("- One.\n- Two.").is_err());
    }

    #[test]
    fn the_first_commit_that_added_a_path_gives_its_time() {
        let log = "\x00300\n\nchangelog.d/added/b.md\n\x00200\n\nchangelog.d/added/a.md\n\
                   \x00100\n\nchangelog.d/added/b.md\n";
        let added = first_added_times(log);
        assert_eq!(added["changelog.d/added/a.md"], 200);
        assert_eq!(added["changelog.d/added/b.md"], 100);
    }

    #[test]
    fn a_misplaced_file_is_refused_by_name_and_the_guide_is_skipped() {
        let root = std::env::var_os("SWAGE_TEST_SCRATCH_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join(format!("changelog-entries-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("fixed")).unwrap();
        fs::create_dir_all(root.join("fixes")).unwrap();
        fs::write(root.join(GUIDE), "How to write an entry.").unwrap();
        fs::write(root.join("fixed/stop.md"), "- Stop works.\n").unwrap();
        fs::write(root.join("fixed/notes.txt"), "- Wrong kind.\n").unwrap();

        let error = read_entries(&root).unwrap_err().to_string();
        fs::remove_dir_all(root.join("fixes")).unwrap();
        fs::remove_file(root.join("fixed/notes.txt")).unwrap();
        let entries = read_entries(&root).unwrap();
        fs::remove_dir_all(&root).unwrap();

        assert!(error.contains("fixes: not a section directory"), "{error}");
        assert!(
            error.contains("notes.txt: an entry is a `.md` file"),
            "{error}"
        );
        assert!(!error.contains(&format!("{GUIDE}:")), "{error}");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].text, "- Stop works.");
    }
}
