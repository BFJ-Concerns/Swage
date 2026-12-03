use std::{collections::HashSet, process::Command};

use crate::Result;

// Identifiers removed from the public tree by 2d03cc3a. A new entry
// needs evidence that it refers to the retired tracker.
const RETIRED_TRACKER_IDS: &str = "
064z 0bzx 0je2 0k1z 0oq4 1qwx 1vp7 2rz3 3ans 3c77 3gqi 3iw7 3wjo 4skf 50k7
5cpd 6gak 6qgr 6wzo 6y28 74ms 796p 7p2t 7qwi 7sh7 7uig 81oq 8uce 8xkg 95rd
95z3 97s4 9di0 9i98 9ney a2kp a4p4 acrt bb0o bfuq bm2t bxdp byi8 c79w cg5i
cl9v cqn0 cv6y d90q dc5n dxct dzjr e2er e32t e65s e84f f1jd f6u5 f9b7 faup
fgci fi3q gsos i59a ice8 ivea jd4i jo39 k2zw kfs2 lcwh lync m780 mkqq n509
n548 nnpz ogpt oym1 p7fr q1lq qgiy qwes r93r rqzr rrak sazd seyr sfb5 tddj
ths2 tz3w u3jo u9c0 uicc ut1s uxdk uydk vd37 viuf wme0 wnyz x05a x9nz xeeo
xfkw xswh xya3 ybvv ycn1 yfh2 ymlp yts4 yvld z4ov zo0l
";

pub(crate) fn check_tracker_tags() -> Result<()> {
    let ignored = Command::new("git")
        .args([
            "ls-files",
            "--cached",
            "--ignored",
            "--exclude-per-directory=.gitignore",
            "-z",
        ])
        .output()?;
    if !ignored.status.success() {
        return Err(format!(
            "git ls-files failed: {}",
            String::from_utf8_lossy(&ignored.stderr)
        )
        .into());
    }
    let ignored: HashSet<_> = ignored.stdout.split(|&byte| byte == 0).collect();

    let matches = Command::new("git")
        .env("LC_ALL", "C")
        .args([
            "grep",
            "--full-name",
            "--no-color",
            "--no-column",
            "--no-textconv",
            "-nzoIE",
            "-e",
            r"\[[^][]*\]",
            "--",
        ])
        .output()?;
    if !matches.status.success() && matches.status.code() != Some(1) {
        return Err(format!(
            "git grep failed: {}",
            String::from_utf8_lossy(&matches.stderr)
        )
        .into());
    }

    let ids: HashSet<_> = RETIRED_TRACKER_IDS
        .split_ascii_whitespace()
        .map(str::as_bytes)
        .collect();
    let mut violations = Vec::new();
    // With -z and -o, Git writes one path\0line\0match\n record per match.
    let mut records = matches.stdout.as_slice();
    while !records.is_empty() {
        let path = take_field(&mut records, 0)?;
        let line = take_field(&mut records, 0)?;
        let matched = take_field(&mut records, b'\n')?;

        let mut members = matched[1..matched.len() - 1].split(|&byte| matches!(byte, b',' | b'/'));
        if !ignored.contains(path) && members.any(|member| ids.contains(member.trim_ascii())) {
            violations.push(format!(
                "{}:{} {}",
                String::from_utf8_lossy(path),
                String::from_utf8_lossy(line),
                String::from_utf8_lossy(matched),
            ));
        }
    }

    if violations.is_empty() {
        println!("==> Tracked text files contain no tracker tags");
        Ok(())
    } else {
        Err(format!(
            "tracker tags found in tracked text files:\n  {}\nRemove the bracketed tracker tag and keep any useful explanation as prose.",
            violations.join("\n  ")
        ).into())
    }
}

fn take_field<'a>(records: &mut &'a [u8], separator: u8) -> Result<&'a [u8]> {
    let mut fields = records.splitn(2, |&byte| byte == separator);
    let field = fields.next().unwrap_or_default();
    *records = fields.next().ok_or("incomplete git grep record")?;
    Ok(field)
}
