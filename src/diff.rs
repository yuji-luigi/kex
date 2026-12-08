//! Reading a unified diff (`git diff --patch`, `gh pr diff`) into files, hunks and lines
//! for the `diff_file` event (docs/git-design.md §2).

use serde_json::{Value, json};

/// Lines of one file's patch kept at most; more and the file is `truncated`.
pub const MAX_FILE_LINES: usize = 5000;
/// Bytes of one file's patch text kept at most, so its line stays far below 1 MiB.
pub const MAX_FILE_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub struct Line {
    pub kind: &'static str,
    pub text: String,
    pub old: Option<u32>,
    pub new: Option<u32>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Hunk {
    pub header: String,
    pub old_start: u32,
    pub old_lines: u32,
    pub new_start: u32,
    pub new_lines: u32,
    pub lines: Vec<Line>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct FilePatch {
    pub path: String,
    pub old_path: Option<String>,
    /// A, M, D, R, C (T and U come from `git diff --name-status`).
    pub status: char,
    pub binary: bool,
    pub additions: u32,
    pub deletions: u32,
    pub hunks: Vec<Hunk>,
    pub truncated: bool,
    /// The file's patch text as git wrote it (cut like the hunks).
    pub text: String,
    kept_lines: usize,
}

impl FilePatch {
    pub fn hunks_json(&self) -> Value {
        Value::Array(
            self.hunks
                .iter()
                .map(|h| {
                    json!({
                        "header": h.header, "old_start": h.old_start, "old_lines": h.old_lines,
                        "new_start": h.new_start, "new_lines": h.new_lines,
                        "lines": h.lines.iter().map(|l| json!({
                            "kind": l.kind, "text": l.text, "old": l.old, "new": l.new,
                        })).collect::<Vec<_>>(),
                    })
                })
                .collect(),
        )
    }
}

/// Undo git's C-style quoting of a path (`"a/n\tl"`, `"\303\266.txt"`). Not quoted: as is.
pub fn unquote(s: &str) -> String {
    let Some(inner) = s.strip_prefix('"').and_then(|x| x.strip_suffix('"')) else {
        return s.to_string();
    };
    let b = inner.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'\\' || i + 1 == b.len() {
            out.push(b[i]);
            i += 1;
            continue;
        }
        let c = b[i + 1];
        i += 2;
        match c {
            b'n' => out.push(b'\n'),
            b't' => out.push(b'\t'),
            b'r' => out.push(b'\r'),
            b'a' => out.push(7),
            b'b' => out.push(8),
            b'f' => out.push(12),
            b'v' => out.push(11),
            b'0'..=b'7' => {
                let mut v = u32::from(c - b'0');
                let mut n = 1;
                while n < 3 && i < b.len() && (b'0'..=b'7').contains(&b[i]) {
                    v = v * 8 + u32::from(b[i] - b'0');
                    i += 1;
                    n += 1;
                }
                out.push(v as u8);
            }
            other => out.push(other),
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A path from a `---` / `+++` / `rename to` line: unquoted, without the `a/` / `b/` prefix
/// and the tab git adds after names with spaces. `None` for `/dev/null`.
fn header_path(s: &str, prefix: Option<&str>) -> Option<String> {
    let s = s.strip_suffix('\t').unwrap_or(s);
    if s == "/dev/null" {
        return None;
    }
    let p = unquote(s);
    Some(match prefix {
        Some(pre) => p.strip_prefix(pre).map(str::to_string).unwrap_or(p),
        None => p,
    })
}

/// `diff --git a/x b/x`: the path when both sides are the same (the only case where the
/// header alone is needed: binary files and mode changes without `---` lines).
fn git_header_path(rest: &str) -> Option<String> {
    if let Some(q) = rest.strip_prefix('"') {
        // "a/…" "b/…": the second quoted string.
        let end = q.find("\" ")? + 1;
        return header_path(&rest[end + 2..], Some("b/"));
    }
    let n = rest.len();
    if n < 5 || n.is_multiple_of(2) {
        return None;
    }
    let half = (n - 5) / 2;
    let (a, b) = (&rest[..2 + half], &rest[2 + half..]);
    let a = a.strip_prefix("a/")?;
    let b = b.strip_prefix(" b/")?;
    (a == b).then(|| a.to_string())
}

/// `@@ -1,3 +1,4 @@ fn x` (or `@@@ -1 -1 +1,2 @@@` for a combined diff): old start and
/// count, new start and count, and the number of parents (1, or 2+ when combined).
fn hunk_header(line: &str) -> Option<(u32, u32, u32, u32, usize)> {
    let ats = line.chars().take_while(|c| *c == '@').count();
    if ats < 2 {
        return None;
    }
    let body = &line[ats..];
    let end = body.find(&"@".repeat(ats))?;
    let ranges: Vec<&str> = body[..end].split_whitespace().collect();
    let parse = |r: &str| -> Option<(u32, u32)> {
        let r = &r[1..];
        match r.split_once(',') {
            Some((a, b)) => Some((a.parse().ok()?, b.parse().ok()?)),
            None => Some((r.parse().ok()?, 1)),
        }
    };
    let old = ranges.iter().find(|r| r.starts_with('-'))?;
    let new = ranges.iter().find(|r| r.starts_with('+'))?;
    let (os, ol) = parse(old)?;
    let (ns, nl) = parse(new)?;
    Some((os, ol, ns, nl, ats - 1))
}

/// Split a patch into files. Each file keeps at most `max_lines` hunk lines and
/// `max_bytes` of text (then `truncated`); the counts of added and deleted lines are
/// always complete.
pub fn parse(patch: &[u8], max_lines: usize, max_bytes: usize) -> Vec<FilePatch> {
    let mut files: Vec<FilePatch> = Vec::new();
    let mut parents = 1usize;
    let mut in_hunk = false;
    let (mut old_no, mut new_no) = (0u32, 0u32);
    for raw in patch.split(|b| *b == b'\n') {
        let line = String::from_utf8_lossy(raw);
        let line = line.as_ref();
        let starts_file = line.starts_with("diff --git ")
            || line.starts_with("diff --cc ")
            || line.starts_with("diff --combined ");
        if starts_file {
            let mut f = FilePatch {
                status: 'M',
                ..FilePatch::default()
            };
            if let Some(rest) = line.strip_prefix("diff --git ") {
                f.path = git_header_path(rest).unwrap_or_default();
                parents = 1;
            } else {
                let rest = line.split_once(' ').map_or("", |x| x.1);
                let rest = rest.split_once(' ').map_or("", |x| x.1);
                f.path = unquote(rest);
                f.status = 'U';
                parents = 2;
            }
            files.push(f);
            in_hunk = false;
            continue;
        }
        let Some(f) = files.last_mut() else { continue };
        let keep = |f: &mut FilePatch, text: &str| {
            if f.truncated {
                return;
            }
            if f.text.len() + text.len() + 1 > max_bytes || f.kept_lines >= max_lines {
                f.truncated = true;
                return;
            }
            f.text.push_str(text);
            f.text.push('\n');
        };
        if let Some((os, ol, ns, nl, p)) = hunk_header(line) {
            parents = p;
            in_hunk = true;
            old_no = os;
            new_no = ns;
            keep(f, line);
            if !f.truncated {
                f.hunks.push(Hunk {
                    header: line.to_string(),
                    old_start: os,
                    old_lines: ol,
                    new_start: ns,
                    new_lines: nl,
                    lines: Vec::new(),
                });
            }
            continue;
        }
        if !in_hunk {
            if let Some(p) = line.strip_prefix("rename from ") {
                f.old_path = Some(unquote(p));
                f.status = 'R';
            } else if let Some(p) = line.strip_prefix("rename to ") {
                f.path = unquote(p);
            } else if let Some(p) = line.strip_prefix("copy from ") {
                f.old_path = Some(unquote(p));
                f.status = 'C';
            } else if let Some(p) = line.strip_prefix("copy to ") {
                f.path = unquote(p);
            } else if line.starts_with("new file mode") {
                f.status = 'A';
            } else if line.starts_with("deleted file mode") {
                f.status = 'D';
            } else if let Some(p) = line.strip_prefix("--- ") {
                if let Some(p) = header_path(p, Some("a/"))
                    && f.status == 'D'
                {
                    f.path = p;
                }
            } else if let Some(p) = line.strip_prefix("+++ ") {
                if let Some(p) = header_path(p, Some("b/")) {
                    f.path = p;
                }
            } else if line.starts_with("Binary files ") || line == "GIT binary patch" {
                f.binary = true;
            }
            continue;
        }
        // A line of a hunk: one prefix column per parent.
        if line.is_empty() && raw.is_empty() {
            continue; // the end of the patch
        }
        if line.starts_with('\\') {
            keep(f, line);
            if !f.truncated
                && let Some(h) = f.hunks.last_mut()
            {
                h.lines.push(Line {
                    kind: "no_newline",
                    text: line.to_string(),
                    old: None,
                    new: None,
                });
            }
            continue;
        }
        let width = parents.min(line.len());
        let (prefix, text) = line.split_at(width);
        let kind = if prefix.contains('-') {
            "del"
        } else if prefix.contains('+') {
            "add"
        } else if prefix.chars().all(|c| c == ' ') {
            "context"
        } else {
            in_hunk = false; // not a hunk line: the next file's headers
            continue;
        };
        let (old, new) = match kind {
            "del" => {
                f.deletions += 1;
                old_no += 1;
                (Some(old_no - 1), None)
            }
            "add" => {
                f.additions += 1;
                new_no += 1;
                (None, Some(new_no - 1))
            }
            _ => {
                old_no += 1;
                new_no += 1;
                (Some(old_no - 1), Some(new_no - 1))
            }
        };
        keep(f, line);
        if !f.truncated {
            f.kept_lines += 1;
            if let Some(h) = f.hunks.last_mut() {
                h.lines.push(Line {
                    kind,
                    text: text.to_string(),
                    old: if parents > 1 && kind == "del" {
                        None
                    } else {
                        old
                    },
                    new,
                });
            }
        }
    }
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    const PATCH: &str = "diff --git \"a/n\\tl\" \"b/n\\tl\"
index 587be6b..b77b4eb 100644
--- \"a/n\\tl\"
+++ \"b/n\\tl\"
@@ -1 +1,2 @@
 x
+y
diff --git a/sp ace.txt b/sp ace.txt
index 7898192..9ad2ebb 100644
--- a/sp ace.txt\t
+++ b/sp ace.txt\t
@@ -1,2 +1,2 @@ fn x
-a
+a2
 b
\\ No newline at end of file
diff --git a/\u{fc}.txt b/\u{f6}.txt
similarity index 100%
rename from \u{fc}.txt
rename to \u{f6}.txt
diff --git a/new.bin b/new.bin
new file mode 100644
index 0000000..1111111
Binary files /dev/null and b/new.bin differ
diff --git a/gone.txt b/gone.txt
deleted file mode 100644
index 1111111..0000000
--- a/gone.txt
+++ /dev/null
@@ -1 +0,0 @@
-bye
";

    #[test]
    fn reads_files_hunks_and_lines() {
        let f = parse(PATCH.as_bytes(), MAX_FILE_LINES, MAX_FILE_BYTES);
        let paths: Vec<&str> = f.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(
            paths,
            ["n\tl", "sp ace.txt", "ö.txt", "new.bin", "gone.txt"]
        );
        assert_eq!((f[0].additions, f[0].deletions), (1, 0));
        assert_eq!(f[1].hunks[0].header, "@@ -1,2 +1,2 @@ fn x");
        let kinds: Vec<&str> = f[1].hunks[0].lines.iter().map(|l| l.kind).collect();
        assert_eq!(kinds, ["del", "add", "context", "no_newline"]);
        let l = &f[1].hunks[0].lines;
        assert_eq!((l[0].old, l[0].new), (Some(1), None));
        assert_eq!((l[1].old, l[1].new), (None, Some(1)));
        assert_eq!((l[2].old, l[2].new), (Some(2), Some(2)));
        assert_eq!(l[0].text, "a");
        assert_eq!(f[2].status, 'R');
        assert_eq!(f[2].old_path.as_deref(), Some("ü.txt"));
        assert!(f[3].binary && f[3].status == 'A');
        assert_eq!((f[4].status, f[4].deletions), ('D', 1));
    }

    #[test]
    fn cuts_big_files_but_counts_everything() {
        let mut p = String::from("diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -0,0 +1,100 @@\n");
        for i in 0..100 {
            p.push_str(&format!("+line {i}\n"));
        }
        let f = parse(p.as_bytes(), 10, MAX_FILE_BYTES);
        assert!(f[0].truncated);
        assert_eq!(f[0].additions, 100);
        assert_eq!(f[0].hunks[0].lines.len(), 10);
    }

    #[test]
    fn reads_combined_diffs() {
        let p = "diff --cc c.txt\nindex 1,2..3\n--- a/c.txt\n+++ b/c.txt\n@@@ -1,1 -1,1 +1,5 @@@\n++<<<<<<< HEAD\n +ours\n++=======\n+ theirs\n++>>>>>>> b\n";
        let f = parse(p.as_bytes(), MAX_FILE_LINES, MAX_FILE_BYTES);
        assert_eq!(f[0].status, 'U');
        assert_eq!(f[0].path, "c.txt");
        assert_eq!(f[0].hunks[0].lines.len(), 5);
        assert_eq!(f[0].hunks[0].lines[1].text, "ours");
    }

    #[test]
    fn unquotes_octal_and_escapes() {
        assert_eq!(unquote("\"\\303\\266.txt\""), "ö.txt");
        assert_eq!(unquote("\"a\\\"b\""), "a\"b");
        assert_eq!(unquote("plain"), "plain");
    }
}
