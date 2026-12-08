//! `kex git status|branches|fetch|switch|diff|log`: one repo's git state for programs
//! (a GUI through a gateway), as cli-events/1 lines (docs/git-design.md).
//!
//! Every git call is a literal argument list here. Values from the caller reach git only
//! after they were checked against what kex just read (a branch must be in the branch list,
//! a file in the diff), and they follow `--end-of-options` or `--`.

use std::ops::Range;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde_json::{Value, json};

use crate::diff;
use crate::exec::{self, Fail, Out};
use crate::project::{self, Project, Repo};
use crate::{ui, util, view};

/// Default and largest `--max-bytes` of a diff's patch text.
pub const MAX_DIFF_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_DIFF_BYTES_LIMIT: u64 = 16 * 1024 * 1024;
/// Largest `--max` of a log page.
pub const MAX_LOG: u64 = 2000;
/// Largest `--skip` of a log page.
pub const MAX_SKIP: u64 = 100_000_000;
/// Output of a read kept at most (status, branches, log).
const READ_CAP: usize = 32 * 1024 * 1024;
/// A subject or path longer than this is cut (a line stays under 1 MiB).
const MAX_TEXT: usize = 2000;

// ── shared ───────────────────────────────────────────────────────────────────────────────

/// The project around the current folder. Read commands don't save kex's registry, so a
/// GUI may refresh them freely (`read_only` in the manifest).
pub fn open(save: bool) -> Result<Project> {
    exec::check_git()?;
    project::resolve_with(&std::env::current_dir()?, save)
}

/// `--repo` (and `--checkout`) → one checkout of the project.
pub fn target<'p>(p: &'p Project, name: &str, checkout: Option<&Path>) -> Result<&'p Repo> {
    let cs = p.checkouts(name);
    if cs.is_empty() {
        return Err(Fail::new("repo.unknown", json!({ "repo": name }), 2).into());
    }
    if let Some(c) = checkout {
        let c = util::canon(c);
        return cs.into_iter().find(|r| r.path == c).ok_or_else(|| {
            Fail::new(
                "repo.unknown_checkout",
                json!({ "repo": name, "path": c.display().to_string() }),
                2,
            )
            .into()
        });
    }
    p.pick(name)
}

fn cut(s: &str) -> String {
    if s.len() <= MAX_TEXT {
        return s.to_string();
    }
    let mut end = MAX_TEXT;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

/// Run git in the repo; `Err` only when git couldn't start.
fn run(
    r: &Repo,
    read: bool,
    args: &[&str],
    timeout: std::time::Duration,
    cap: usize,
) -> Result<Out> {
    let mut c = exec::git(&r.path, read);
    c.args(args);
    exec::run(&mut c, timeout, cap).map_err(|e| exec::spawn_fail("git", &e).into())
}

/// Run git; a failure is a `git.failed` / `git.locked` error named after `what`.
fn run_ok(r: &Repo, read: bool, args: &[&str], what: &str) -> Result<Out> {
    let out = run(r, read, args, exec::LOCAL, READ_CAP)?;
    if !out.ok {
        return Err(exec::git_fail(&r.name, what, &out).into());
    }
    Ok(out)
}

fn split0(b: &[u8]) -> Vec<String> {
    let mut v: Vec<String> = b
        .split(|c| *c == 0)
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect();
    if v.last().is_some_and(String::is_empty) {
        v.pop();
    }
    v
}

/// Lines of one list, cut to cli-events' limits (1,000 rows and 1 MiB a line): the ranges
/// of `items` that go in one line each. Always at least one (maybe empty) range.
fn ranges(items: &[Value], rows: &[Value]) -> Vec<Range<usize>> {
    const ROWS: usize = 500;
    const BYTES: usize = 600 * 1024;
    let mut out = Vec::new();
    let (mut start, mut bytes) = (0, 0);
    for (i, item) in items.iter().enumerate() {
        let size = item.to_string().len() + rows.get(i).map_or(0, |r| r.to_string().len());
        if i > start && (i - start >= ROWS || bytes + size > BYTES) {
            out.push(start..i);
            start = i;
            bytes = 0;
        }
        bytes += size;
    }
    out.push(start..items.len());
    out
}

/// Send a list result as one or more lines with the same `key`: every line has `base`'s
/// fields, its slice of the list under `list`, `part` and `parts`; the first carries the
/// whole view (`head` plus its rows), the others add their rows with `mode: "append"`.
pub fn emit_parts(
    kind: &str,
    key: &str,
    base: Value,
    list: &str,
    items: Vec<Value>,
    head: Value,
    rows: Vec<Value>,
) {
    let rs = ranges(&items, &rows);
    let parts = rs.len();
    for (i, r) in rs.into_iter().enumerate() {
        let mut line = base.clone();
        line[list] = Value::Array(items[r.clone()].to_vec());
        line["part"] = json!(i);
        line["parts"] = json!(parts);
        line["key"] = json!(key);
        let slice = rows.get(r).map(<[Value]>::to_vec).unwrap_or_default();
        line["view"] = if i == 0 {
            let mut v = head.clone();
            v["rows"] = Value::Array(slice);
            v
        } else {
            json!({ "kind": head["kind"], "mode": "append", "rows": slice })
        };
        ui::event(kind, line);
    }
}

// ── status ───────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Default)]
pub struct FileSt {
    pub path: String,
    pub old_path: Option<String>,
    pub index: char,
    pub worktree: char,
    pub kind: &'static str,
    /// Only the content of a submodule changed (modified or untracked files inside it, not
    /// its commit): `git stash` doesn't save that, and `git switch` keeps it.
    pub submodule_content: bool,
}

#[derive(Debug, Default)]
pub struct St {
    pub branch: Option<String>,
    pub head: Option<String>,
    pub upstream: Option<String>,
    pub ahead: u32,
    pub behind: u32,
    pub stashes: u32,
    pub files: Vec<FileSt>,
    pub state: Option<&'static str>,
}

impl St {
    /// Files with uncommitted changes to tracked files: what a switch would carry along or
    /// trip over, and what `git stash` saves. Untracked files and changes inside a submodule
    /// don't count.
    pub fn dirty(&self) -> Vec<&FileSt> {
        self.files
            .iter()
            .filter(|f| f.kind != "untracked" && !f.submodule_content)
            .collect()
    }
}

/// `git status --porcelain=v2 --branch --show-stash -z`.
pub fn parse_status(out: &[u8]) -> St {
    let mut st = St::default();
    let toks = split0(out);
    let mut i = 0;
    let xy = |s: &str| {
        let mut c = s.chars();
        (c.next().unwrap_or('.'), c.next().unwrap_or('.'))
    };
    let content_only = |sub: &str, index: char| {
        sub.starts_with('S') && sub.chars().nth(1) == Some('.') && index == '.'
    };
    while i < toks.len() {
        let t = &toks[i];
        i += 1;
        if let Some(h) = t.strip_prefix("# ") {
            let (k, v) = h.split_once(' ').unwrap_or((h, ""));
            match k {
                "branch.oid" => st.head = (v != "(initial)").then(|| v.to_string()),
                "branch.head" => st.branch = (v != "(detached)").then(|| v.to_string()),
                "branch.upstream" => st.upstream = Some(v.to_string()),
                "branch.ab" => {
                    for n in v.split_whitespace() {
                        if let Some(a) = n.strip_prefix('+') {
                            st.ahead = a.parse().unwrap_or(0);
                        } else if let Some(b) = n.strip_prefix('-') {
                            st.behind = b.parse().unwrap_or(0);
                        }
                    }
                }
                "stash" => st.stashes = v.parse().unwrap_or(0),
                _ => {}
            }
            continue;
        }
        let kind = t.chars().next().unwrap_or(' ');
        match kind {
            '1' => {
                let f: Vec<&str> = t.splitn(9, ' ').collect();
                if f.len() == 9 {
                    let (x, y) = xy(f[1]);
                    st.files.push(FileSt {
                        path: f[8].into(),
                        old_path: None,
                        index: x,
                        worktree: y,
                        kind: "changed",
                        submodule_content: content_only(f[2], x),
                    });
                }
            }
            '2' => {
                let f: Vec<&str> = t.splitn(10, ' ').collect();
                let old = toks.get(i).cloned();
                i += 1;
                if f.len() == 10 {
                    let (x, y) = xy(f[1]);
                    st.files.push(FileSt {
                        path: f[9].into(),
                        old_path: old,
                        index: x,
                        worktree: y,
                        kind: "renamed",
                        submodule_content: false,
                    });
                }
            }
            'u' => {
                let f: Vec<&str> = t.splitn(11, ' ').collect();
                if f.len() == 11 {
                    let (x, y) = xy(f[1]);
                    st.files.push(FileSt {
                        path: f[10].into(),
                        old_path: None,
                        index: x,
                        worktree: y,
                        kind: "unmerged",
                        submodule_content: false,
                    });
                }
            }
            '?' => st.files.push(FileSt {
                path: t[2.min(t.len())..].into(),
                old_path: None,
                index: '?',
                worktree: '?',
                kind: "untracked",
                submodule_content: false,
            }),
            _ => {}
        }
    }
    st
}

/// A merge, rebase, … in progress, from the files git keeps in its folder.
fn repo_state(r: &Repo) -> Option<&'static str> {
    let out = run(
        r,
        true,
        &["rev-parse", "--absolute-git-dir"],
        exec::LOCAL,
        64 * 1024,
    )
    .ok()?;
    let dir = PathBuf::from(out.text().trim());
    [
        ("rebase-merge", "rebase"),
        ("rebase-apply", "rebase"),
        ("MERGE_HEAD", "merge"),
        ("CHERRY_PICK_HEAD", "cherry_pick"),
        ("REVERT_HEAD", "revert"),
        ("BISECT_LOG", "bisect"),
    ]
    .into_iter()
    .find(|(f, _)| dir.join(f).exists())
    .map(|(_, s)| s)
    .or_else(|| {
        // A cherry-pick or revert of several commits, stopped between two of them.
        let todo = std::fs::read_to_string(dir.join("sequencer/todo")).ok()?;
        let first = todo.split_whitespace().next().unwrap_or("pick");
        Some(if first.starts_with("revert") {
            "revert"
        } else {
            "cherry_pick"
        })
    })
}

pub fn read_status(r: &Repo) -> Result<St> {
    let out = run_ok(
        r,
        true,
        &[
            "status",
            "--porcelain=v2",
            "--branch",
            "--show-stash",
            "-z",
            "--untracked-files=all",
        ],
        "status",
    )?;
    let mut st = parse_status(&out.stdout);
    st.state = repo_state(r);
    Ok(st)
}

fn status_lines(r: &Repo, st: &St) {
    let key = format!("git_status:{}", r.path.display());
    let items: Vec<Value> = st
        .files
        .iter()
        .map(|f| {
            json!({
                "path": f.path, "old_path": f.old_path,
                "index": f.index.to_string(), "worktree": f.worktree.to_string(), "kind": f.kind,
            })
        })
        .collect();
    let rows: Vec<Value> = st
        .files
        .iter()
        .map(|f| {
            let mut row = json!({
                "key": f.path,
                "cells": {
                    "file": f.path,
                    "index": f.index.to_string(), "worktree": f.worktree.to_string(),
                },
            });
            match f.kind {
                "untracked" => row["badges"] = json!([view::badge("untracked", "muted")]),
                "unmerged" => {
                    row["badges"] = json!([view::badge("conflict", "danger")]);
                    row["tone"] = json!("danger");
                }
                _ => {}
            }
            if let Some(o) = &f.old_path {
                row["detail"] = json!(format!("← {o}"));
            }
            row
        })
        .collect();
    let mut badges = Vec::new();
    if let Some(s) = st.state {
        badges.push(view::badge_p("busy", json!({ "state": s }), "warn"));
    }
    if st.ahead > 0 {
        badges.push(view::badge_p("ahead", json!({ "n": st.ahead }), "info"));
    }
    if st.behind > 0 {
        badges.push(view::badge_p("behind", json!({ "n": st.behind }), "warn"));
    }
    let head = json!({
        "kind": "table",
        "title": r.name,
        "subtitle": st.branch.clone().unwrap_or_else(|| "(detached)".into()),
        "badges": badges,
        "columns": [view::col("file", "path"), view::col("index", "text"), view::col("worktree", "text")],
        "empty": view::m("git.clean"),
    });
    let base = json!({
        "repo": r.name, "path": r.path, "branch": st.branch, "head": st.head,
        "upstream": st.upstream, "ahead": st.ahead, "behind": st.behind,
        "state": st.state, "stashes": st.stashes,
    });
    emit_parts("git_status", &key, base, "files", items, head, rows);
    let branch = st.branch.as_deref().unwrap_or("(detached)");
    let mut line = format!("{} ({branch})", util::bold(format!("== {}", r.name)));
    if st.upstream.is_some() {
        line.push_str(&format!(" ↑{} ↓{}", st.ahead, st.behind));
    }
    if let Some(s) = st.state {
        line.push_str(&util::yellow(format!("  {s} in progress")));
    }
    ui::say_about(&key, "info", &line);
    for f in &st.files {
        let rename = f
            .old_path
            .as_ref()
            .map(|o| format!(" ← {o}"))
            .unwrap_or_default();
        ui::say_about(
            &key,
            "info",
            &format!("  {}{} {}{rename}", f.index, f.worktree, f.path),
        );
    }
}

pub fn status(repo: Option<String>, checkout: Option<PathBuf>) -> Result<u8> {
    let p = open(false)?;
    let repos: Vec<&Repo> = match &repo {
        Some(name) => vec![target(&p, name, checkout.as_deref())?],
        None => p.repos.iter().collect(),
    };
    p.print_header();
    let results = util::parallel(&repos, |r| read_status(r));
    let mut code = 0;
    for (r, res) in repos.iter().zip(results) {
        match res {
            Ok(st) => status_lines(r, &st),
            Err(e) if repo.is_some() => return Err(e),
            Err(e) => {
                warn!("{} {}: {e}", util::yellow("⚠"), r.name);
                code = 1;
            }
        }
    }
    Ok(code)
}

// ── branches ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct Br {
    pub name: String,
    /// The remote of a remote-tracking branch; `None` for a local one.
    pub remote: Option<String>,
    pub upstream: Option<String>,
    pub ahead: u32,
    pub behind: u32,
    pub gone: bool,
    pub current: bool,
    pub sha: String,
    pub subject: String,
    pub author: String,
    /// Author and committer dates of the last commit (RFC 3339).
    pub authored_at: String,
    pub committed_at: String,
}

impl Br {
    fn refname(&self) -> String {
        match self.remote {
            Some(_) => format!("refs/remotes/{}", self.name),
            None => format!("refs/heads/{}", self.name),
        }
    }
    /// The branch name on its remote (`feat` of `origin/feat`).
    fn short(&self) -> &str {
        match &self.remote {
            Some(rm) => self
                .name
                .strip_prefix(&format!("{rm}/"))
                .unwrap_or(&self.name),
            None => &self.name,
        }
    }
}

fn remotes(r: &Repo) -> Vec<String> {
    run(r, true, &["remote"], exec::LOCAL, 1024 * 1024)
        .map(|o| o.text().lines().map(str::to_string).collect())
        .unwrap_or_default()
}

pub fn read_branches(r: &Repo) -> Result<Vec<Br>> {
    let fmt = "--format=%(refname)%00%(symref)%00%(objectname)%00%(upstream:short)%00%(upstream:track,nobracket)%00%(HEAD)%00%(authorname)%00%(authordate:iso-strict)%00%(committerdate:iso-strict)%00%(subject)";
    let out = run_ok(
        r,
        true,
        &["for-each-ref", fmt, "refs/heads", "refs/remotes"],
        "for-each-ref",
    )?;
    let mut rems = remotes(r);
    rems.sort_by_key(|x| std::cmp::Reverse(x.len()));
    let mut list = Vec::new();
    for line in out.text().lines() {
        let f: Vec<&str> = line.split('\0').collect();
        if f.len() != 10 || !f[1].is_empty() {
            continue; // symbolic refs (origin/HEAD)
        }
        let (name, remote) = if let Some(n) = f[0].strip_prefix("refs/heads/") {
            (n.to_string(), None)
        } else if let Some(n) = f[0].strip_prefix("refs/remotes/") {
            match rems.iter().find(|rm| n.starts_with(&format!("{rm}/"))) {
                Some(rm) => (n.to_string(), Some(rm.clone())),
                None => continue,
            }
        } else {
            continue;
        };
        let (mut ahead, mut behind, mut gone) = (0, 0, false);
        for part in f[4].split(", ") {
            if let Some(n) = part.strip_prefix("ahead ") {
                ahead = n.parse().unwrap_or(0);
            } else if let Some(n) = part.strip_prefix("behind ") {
                behind = n.parse().unwrap_or(0);
            } else if part == "gone" {
                gone = true;
            }
        }
        list.push(Br {
            name,
            remote,
            upstream: (!f[3].is_empty()).then(|| f[3].to_string()),
            ahead,
            behind,
            gone,
            current: f[5] == "*",
            sha: f[2].to_string(),
            subject: cut(f[9]),
            author: f[6].to_string(),
            authored_at: f[7].to_string(),
            committed_at: f[8].to_string(),
        });
    }
    Ok(list)
}

fn switch_action(r: &Repo, branch: &str) -> Value {
    json!({
        "label": view::m("git.switch"),
        "effect": "write",
        "confirm": view::msg("git.switch_confirm", json!({ "repo": r.name, "branch": branch })),
        "run": { "command": "git.switch", "options": {
            "repo": r.name, "checkout": r.path.display().to_string(), "branch": branch,
        }},
    })
}

pub fn branches(repo: String, checkout: Option<PathBuf>) -> Result<u8> {
    let p = open(false)?;
    let r = target(&p, &repo, checkout.as_deref())?;
    p.print_header();
    let list = read_branches(r)?;
    let current = list.iter().find(|b| b.current).map(|b| b.name.clone());
    let items: Vec<Value> = list
        .iter()
        .map(|b| {
            json!({
                "name": b.name, "remote": b.remote, "upstream": b.upstream,
                "ahead": b.ahead, "behind": b.behind, "gone": b.gone, "current": b.current,
                "commit": {
                    "sha": b.sha, "subject": b.subject, "author": b.author,
                    "authored_at": b.authored_at, "committed_at": b.committed_at,
                },
            })
        })
        .collect();
    let rows: Vec<Value> = list
        .iter()
        .map(|b| {
            let mut badges = Vec::new();
            if b.current {
                badges.push(view::badge("current", "ok"));
            }
            if b.gone {
                badges.push(view::badge("gone", "warn"));
            }
            if b.remote.is_some() {
                badges.push(view::badge("remote", "muted"));
            }
            let mut row = json!({
                "key": b.refname(),
                "cells": {
                    "branch": b.name,
                    "ahead": view::count(u64::from(b.ahead), "info"),
                    "behind": view::count(u64::from(b.behind), "warn"),
                    "last_commit": b.subject, "author": b.author, "date": b.committed_at,
                },
                "badges": badges,
            });
            if !b.current {
                row["actions"] = json!([switch_action(r, &b.name)]);
            }
            row
        })
        .collect();
    let key = format!("branches:{}", r.path.display());
    let head = json!({
        "kind": "table",
        "title": r.name,
        "subtitle": current.clone().unwrap_or_else(|| "(detached)".into()),
        "columns": [
            view::col("branch", "branch"), view::col("ahead", "count"), view::col("behind", "count"),
            view::col("last_commit", "text"), view::col("author", "text"), view::col("date", "date"),
        ],
        "empty": view::m("branches.empty"),
    });
    let base = json!({ "repo": r.name, "path": r.path, "current": current });
    emit_parts("branches", &key, base, "branches", items, head, rows);
    for b in &list {
        let mark = if b.current { "*" } else { " " };
        let track = match (&b.upstream, b.gone) {
            (Some(u), true) => format!(" [{u}: gone]"),
            (Some(u), false) if b.ahead + b.behind > 0 => {
                format!(" [{u}: ↑{} ↓{}]", b.ahead, b.behind)
            }
            (Some(u), false) => format!(" [{u}]"),
            _ => String::new(),
        };
        let line = format!(
            "{mark} {:<30}{track} {} {}",
            b.name,
            util::dim(&b.sha[..b.sha.len().min(8)]),
            b.subject
        );
        ui::say_about(&key, "info", &line);
    }
    Ok(0)
}

// ── fetch ────────────────────────────────────────────────────────────────────────────────

/// `git fetch --prune <shared remote>`: updates remote-tracking branches only.
pub fn fetch(repo: String, checkout: Option<PathBuf>) -> Result<u8> {
    let p = open(true)?;
    let r = target(&p, &repo, checkout.as_deref())?;
    p.print_header();
    let rems = remotes(r);
    let remote = ["upstream", "origin"]
        .into_iter()
        .find(|n| rems.iter().any(|x| x == n))
        .map(str::to_string)
        .or_else(|| rems.first().cloned())
        .ok_or_else(|| Fail::new("git.no_remote", json!({ "repo": r.name }), 1))?;
    let out = run(
        r,
        false,
        &["fetch", "--prune", "--quiet", "--end-of-options", &remote],
        exec::NETWORK,
        1024 * 1024,
    )?;
    if !out.ok {
        return Err(exec::git_fail(&r.name, "fetch", &out).into());
    }
    let key = format!("fetched:{}", r.path.display());
    let line = view::note(
        "win",
        view::msg("fetch.done", json!({ "remote": remote, "repo": r.name })),
    );
    ui::event(
        "fetched",
        json!({ "repo": r.name, "path": r.path, "remote": remote, "key": key,
                "view": view::view("log", json!({ "lines": [line] })) }),
    );
    ui::say_about(
        &key,
        "win",
        &format!("{} {}: fetched {remote}", util::green("✓"), r.name),
    );
    Ok(0)
}

// ── switch ───────────────────────────────────────────────────────────────────────────────

pub fn switch(repo: String, checkout: Option<PathBuf>, branch: String, stash: bool) -> Result<u8> {
    let p = open(true)?;
    let r = target(&p, &repo, checkout.as_deref())?;
    p.print_header();
    let list = read_branches(r)?;
    let st = read_status(r)?;
    if let Some(s) = st.state {
        return Err(Fail::new("git.busy", json!({ "repo": r.name, "state": s }), 1).into());
    }
    let unknown = || {
        Fail::new(
            "git.unknown_ref",
            json!({ "ref": branch, "repo": r.name }),
            2,
        )
    };
    let found = list.iter().find(|b| b.name == branch).ok_or_else(unknown)?;
    // A remote-tracking branch becomes a new local branch tracking it.
    let (local, create) = match &found.remote {
        None => (found.name.clone(), false),
        Some(_) => {
            let local = found.short().to_string();
            if list.iter().any(|b| b.remote.is_none() && b.name == local) {
                let params = json!({ "branch": local, "remote_branch": branch });
                return Err(Fail::new("git.local_exists", params, 2).into());
            }
            (local, true)
        }
    };
    let from = st.branch.clone();
    let key = format!("switched:{}", r.path.display());
    if !create && from.as_deref() == Some(local.as_str()) {
        switched_line(r, &key, from.as_deref(), &local, false, None);
        return Ok(0);
    }
    // Everything git would refuse is checked before kex stashes anything.
    if !create {
        let out = run_ok(
            r,
            true,
            &["for-each-ref", "--format=%(worktreepath)", &found.refname()],
            "for-each-ref",
        )?;
        let other = out.text().trim().to_string();
        if !other.is_empty() && util::canon(Path::new(&other)) != r.path {
            let params = json!({ "branch": local, "path": other });
            return Err(Fail::new("git.checked_out_elsewhere", params, 1).into());
        }
    }
    let dirty = st.dirty();
    if !dirty.is_empty() && !stash {
        let files: Vec<&str> = dirty.iter().map(|f| f.path.as_str()).take(100).collect();
        let fail = Fail::new("git.dirty", json!({ "repo": r.name, "n": dirty.len() }), 1)
            .extra(json!({ "files": files }));
        return Err(fail.into());
    }
    let mut stashed = None;
    if !dirty.is_empty() {
        let before = stash_top(r)?;
        let message = format!(
            "kex: before switching from {} to {local}",
            from.as_deref().unwrap_or("(detached)")
        );
        run_ok(
            r,
            false,
            &[
                "stash",
                "push",
                "--include-untracked",
                "--quiet",
                "--message",
                &message,
            ],
            "stash push",
        )?;
        let after = stash_top(r)?;
        // Only a new stash is kex's: `git stash push` may save nothing and exit 0.
        if !after.is_empty() && after != before {
            stashed = Some(json!({ "ref": "stash@{0}", "sha": after, "message": message }));
        }
    }
    let create_arg = format!("--create={local}");
    let refname = found.refname();
    let args: Vec<&str> = if create {
        vec![
            "switch",
            "--quiet",
            "--track",
            &create_arg,
            "--end-of-options",
            &refname,
        ]
    } else {
        vec!["switch", "--quiet", "--end-of-options", &local]
    };
    let out = run(r, false, &args, exec::LOCAL, 1024 * 1024)?;
    if !out.ok {
        let mut fail = exec::git_fail(&r.name, "switch", &out);
        if let Some(s) = &stashed {
            fail.detail = Some(format!(
                "{}\nyour changes are in {} ({})",
                fail.detail.unwrap_or_default(),
                s["ref"].as_str().unwrap_or_default(),
                s["sha"].as_str().unwrap_or_default()
            ));
            fail.extra = json!({ "stash": s });
        }
        return Err(fail.into());
    }
    switched_line(r, &key, from.as_deref(), &local, create, stashed);
    Ok(0)
}

/// The newest stash's sha, or "" when there is none.
fn stash_top(r: &Repo) -> Result<String> {
    let out = run(
        r,
        true,
        &["rev-parse", "--verify", "--quiet", "refs/stash"],
        exec::LOCAL,
        4096,
    )?;
    Ok(if out.ok {
        out.text().trim().to_string()
    } else {
        String::new()
    })
}

fn switched_line(
    r: &Repo,
    key: &str,
    from: Option<&str>,
    to: &str,
    created: bool,
    stash: Option<Value>,
) {
    let mut notes = Vec::new();
    if let Some(s) = &stash {
        let params = json!({ "stash": s["ref"], "message": s["message"] });
        notes.push(view::note("info", view::msg("switched.stashed", params)));
    }
    ui::event(
        "switched",
        json!({
            "repo": r.name, "path": r.path, "from": from, "to": to, "created": created,
            "stash": stash, "key": key,
            "view": view::view("card", json!({
                "title": r.name,
                "summary": view::msg("switched.summary", json!({ "repo": r.name, "branch": to })),
                "tone": "ok",
                "fields": [
                    view::field("from", json!(from.unwrap_or("(detached)")), "branch"),
                    view::field("to", json!(to), "branch"),
                ],
                "notes": notes,
            })),
        }),
    );
    ui::say_about(
        key,
        "win",
        &format!("{} {}: switched to {to}", util::green("✓"), r.name),
    );
    if let Some(s) = &stash {
        ui::say_about(
            key,
            "info",
            &format!(
                "  your changes are in {} ({})",
                s["ref"].as_str().unwrap_or(""),
                s["message"].as_str().unwrap_or("")
            ),
        );
    }
}

// ── diff ─────────────────────────────────────────────────────────────────────────────────

pub struct DiffOpts {
    pub repo: String,
    pub checkout: Option<PathBuf>,
    pub staged: bool,
    pub base: Option<String>,
    pub file: Option<String>,
    pub stat: bool,
    pub max_bytes: usize,
}

/// One file of a diff list: from `--name-status` and `--numstat`.
#[derive(Debug, Clone, Default)]
pub struct DFile {
    pub path: String,
    pub old_path: Option<String>,
    pub status: String,
    pub additions: Option<u32>,
    pub deletions: Option<u32>,
    pub binary: bool,
    pub truncated: bool,
}

fn parse_name_status(b: &[u8]) -> Vec<DFile> {
    let t = split0(b);
    let mut out: Vec<DFile> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut i = 0;
    while i + 1 < t.len() {
        let s = &t[i];
        let letter: String = s.chars().take(1).collect();
        if letter == "R" || letter == "C" {
            if i + 2 >= t.len() {
                break;
            }
            out.push(DFile {
                path: t[i + 2].clone(),
                old_path: Some(t[i + 1].clone()),
                status: letter,
                ..Default::default()
            });
            i += 3;
        } else {
            if seen.insert(t[i + 1].clone()) {
                out.push(DFile {
                    path: t[i + 1].clone(),
                    status: letter,
                    ..Default::default()
                });
            }
            i += 2;
        }
    }
    out
}

fn apply_numstat(files: &mut [DFile], b: &[u8]) {
    let at: std::collections::HashMap<String, usize> = files
        .iter()
        .enumerate()
        .map(|(i, f)| (f.path.clone(), i))
        .collect();
    let t = split0(b);
    let mut i = 0;
    while i < t.len() {
        let mut f = t[i].splitn(3, '\t');
        let (a, d, path) = (
            f.next().unwrap_or(""),
            f.next().unwrap_or(""),
            f.next().unwrap_or(""),
        );
        i += 1;
        let path = if path.is_empty() {
            // a rename: old and new path follow
            let new = t.get(i + 1).cloned().unwrap_or_default();
            i += 2;
            new
        } else {
            path.to_string()
        };
        if let Some(x) = at.get(&path).map(|i| &mut files[*i]) {
            x.binary = a == "-";
            x.additions = a.parse().ok();
            x.deletions = d.parse().ok();
        }
    }
}

pub fn file_json(f: &DFile) -> Value {
    json!({
        "path": f.path, "old_path": f.old_path,
        // "": unknown (a PR file past the byte limit)
        "status": (!f.status.is_empty()).then_some(&f.status),
        "additions": f.additions, "deletions": f.deletions, "binary": f.binary,
        "truncated": f.truncated,
    })
}

/// The `diff` line(s) and one `diff_file` per file with hunks (shared with `kex pr diff`).
pub struct DiffOut<'a> {
    pub repo: &'a Repo,
    /// Tells this diff's lines apart from other diffs of the repo: `worktree`, `staged`,
    /// `base:<branch>`, `pr:<number>`.
    pub id: String,
    pub mode: &'static str,
    pub title: Value,
    pub extra: Value,
    pub files: Vec<DFile>,
    pub patches: Vec<diff::FilePatch>,
    pub truncated: bool,
    pub stat: bool,
}

pub fn emit_diff(d: DiffOut) {
    let r = d.repo;
    let key = format!("diff:{}:{}", r.path.display(), d.id);
    let items: Vec<Value> = d.files.iter().map(file_json).collect();
    let rows: Vec<Value> = d
        .files
        .iter()
        .map(|f| {
            let mut badges = Vec::new();
            if f.binary {
                badges.push(view::badge("binary", "muted"));
            }
            if f.truncated {
                badges.push(view::badge("truncated", "warn"));
            }
            let count = |n: Option<u32>, tone| n.map_or(Value::Null, |n| view::count(u64::from(n), tone));
            let mut row = json!({
                "key": f.path,
                "cells": {
                    "file": f.path, "status": (!f.status.is_empty()).then_some(&f.status),
                    "additions": count(f.additions, "ok"), "deletions": count(f.deletions, "danger"),
                },
                "badges": badges,
            });
            if let Some(o) = &f.old_path {
                row["detail"] = json!(format!("← {o}"));
            }
            row
        })
        .collect();
    let mut notes = Vec::new();
    if d.truncated {
        notes.push(view::note("warn", view::m("diff.truncated")));
    }
    let head = json!({
        "kind": "table",
        "title": d.title,
        "subtitle": r.name,
        "columns": [
            view::col("file", "path"), view::col("status", "badge"),
            view::col("additions", "count"), view::col("deletions", "count"),
        ],
        "notes": notes,
        "empty": view::m("diff.empty"),
    });
    let mut base = json!({
        "repo": r.name, "path": r.path, "mode": d.mode, "truncated": d.truncated, "stat": d.stat,
    });
    if let Value::Object(x) = &d.extra {
        for (k, v) in x {
            base[k] = v.clone();
        }
    }
    emit_parts("diff", &key, base, "files", items, head, rows);
    for f in &d.files {
        let mark = match (f.additions, f.deletions) {
            (Some(a), Some(b)) => format!("+{a} -{b}"),
            _ => "binary".into(),
        };
        ui::say_about(
            &key,
            "info",
            &format!("{} {:<12} {}", f.status, mark, f.path),
        );
    }
    if d.stat {
        return;
    }
    let by_path: std::collections::HashMap<&str, &diff::FilePatch> =
        d.patches.iter().map(|p| (p.path.as_str(), p)).collect();
    for f in &d.files {
        let Some(p) = by_path.get(f.path.as_str()) else {
            continue;
        };
        let fkey = format!("diff_file:{}:{}:{}", r.path.display(), d.id, f.path);
        let mut line = json!({
            "repo": r.name, "mode": d.mode, "file": f.path,
            "old_file": f.old_path, "status": f.status,
            "additions": f.additions, "deletions": f.deletions, "binary": f.binary || p.binary,
            "truncated": f.truncated || p.truncated, "hunks": p.hunks_json(), "key": fkey,
            "view": view::view("card", json!({
                "title": f.path,
                "fields": [view::field("patch", json!(p.text), "code")],
            })),
        });
        if let Value::Object(x) = &d.extra {
            for (k, v) in x {
                line[k] = v.clone();
            }
        }
        // Stay far below cli-events' 1 MiB a line, whatever the escaping did.
        if line.to_string().len() > 900 * 1024 {
            line["hunks"] = json!([]);
            line["truncated"] = json!(true);
            line["view"]["fields"] = json!([view::field("patch", json!(""), "code")]);
        }
        ui::event("diff_file", line);
        if !ui::json() {
            println!("{}", util::bold(format!("--- {}", f.path)));
            print!("{}", p.text);
        }
    }
}

pub fn diff_cmd(o: DiffOpts) -> Result<u8> {
    let p = open(false)?;
    let r = target(&p, &o.repo, o.checkout.as_deref())?;
    p.print_header();
    let mut revs: Vec<String> = Vec::new();
    let mut extra = json!({});
    let (mode, title) = if o.staged {
        revs.push("--cached".into());
        ("staged", view::m("diff.title_staged"))
    } else if let Some(b) = &o.base {
        let list = read_branches(r)?;
        let found = list
            .iter()
            .find(|x| &x.name == b)
            .ok_or_else(|| Fail::new("git.unknown_ref", json!({ "ref": b, "repo": r.name }), 2))?;
        let out = run(
            r,
            true,
            &["merge-base", &found.refname(), "HEAD"],
            exec::LOCAL,
            4096,
        )?;
        if !out.ok {
            if out.stderr.trim().is_empty() {
                return Err(Fail::new(
                    "git.no_merge_base",
                    json!({ "base": b, "repo": r.name }),
                    1,
                )
                .into());
            }
            return Err(exec::git_fail(&r.name, "merge-base", &out).into());
        }
        let mb = out.text().trim().to_string();
        revs.push(mb.clone());
        revs.push("HEAD".into());
        extra = json!({ "base": b, "merge_base": mb });
        ("base", view::msg("diff.title_base", json!({ "base": b })))
    } else {
        ("worktree", view::m("diff.title_worktree"))
    };
    let common = ["diff", "-M", "--no-color", "--no-ext-diff", "--no-textconv"];
    let with = |more: &[&str]| -> Vec<String> {
        let mut v: Vec<String> = common.iter().map(|s| s.to_string()).collect();
        v.extend(revs.iter().cloned());
        v.extend(more.iter().map(|s| s.to_string()));
        v
    };
    let ns = run_ok(r, true, &as_refs(&with(&["--name-status", "-z"])), "diff")?;
    let mut files = parse_name_status(&ns.stdout);
    let num = run_ok(r, true, &as_refs(&with(&["--numstat", "-z"])), "diff")?;
    apply_numstat(&mut files, &num.stdout);
    if let Some(f) = &o.file {
        files.retain(|x| &x.path == f || x.old_path.as_ref() == Some(f));
        if files.is_empty() {
            return Err(Fail::new("git.unknown_file", json!({ "file": f }), 2).into());
        }
    }
    let mut patches = Vec::new();
    let mut truncated = false;
    if !o.stat && !files.is_empty() {
        let mut args = vec!["--literal-pathspecs".to_string()];
        args.extend(with(&["--patch", "--src-prefix=a/", "--dst-prefix=b/"]));
        if o.file.is_some() {
            args.push("--".into());
            for f in &files {
                args.push(f.path.clone());
                if let Some(old) = &f.old_path {
                    args.push(old.clone());
                }
            }
        }
        let out = run(r, true, &as_refs(&args), exec::LOCAL, o.max_bytes)?;
        if !out.ok && !out.capped {
            return Err(exec::git_fail(&r.name, "diff", &out).into());
        }
        truncated = out.capped;
        patches = diff::parse(&out.stdout, diff::MAX_FILE_LINES, diff::MAX_FILE_BYTES);
        if truncated && let Some(last) = patches.last_mut() {
            last.truncated = true;
        }
        let by_path: std::collections::HashMap<&str, &diff::FilePatch> =
            patches.iter().map(|p| (p.path.as_str(), p)).collect();
        for f in files.iter_mut() {
            match by_path.get(f.path.as_str()) {
                Some(p) => f.truncated = p.truncated,
                None => f.truncated = truncated,
            }
        }
    }
    let id = match &o.base {
        Some(b) if !o.staged => format!("base:{b}"),
        _ => mode.to_string(),
    };
    emit_diff(DiffOut {
        repo: r,
        id,
        mode,
        title,
        extra,
        files,
        patches,
        truncated,
        stat: o.stat,
    });
    Ok(0)
}

// ── log ──────────────────────────────────────────────────────────────────────────────────

/// `%D` with `--decorate=full`: `HEAD -> refs/heads/main, refs/remotes/origin/main, tag:
/// refs/tags/v1` → refs with their kind.
fn parse_refs(d: &str) -> Vec<Value> {
    let mut out = Vec::new();
    for part in d.split(", ").filter(|s| !s.is_empty()) {
        let mut push = |name: &str, kind: &str| out.push(json!({ "name": name, "kind": kind }));
        let part = match part.strip_prefix("HEAD -> ") {
            Some(rest) => {
                push("HEAD", "head");
                rest
            }
            None if part == "HEAD" => {
                push("HEAD", "head");
                continue;
            }
            None => part,
        };
        if let Some(t) = part.strip_prefix("tag: ") {
            push(t.strip_prefix("refs/tags/").unwrap_or(t), "tag");
        } else if let Some(n) = part.strip_prefix("refs/heads/") {
            push(n, "local");
        } else if let Some(n) = part.strip_prefix("refs/remotes/")
            && !n.ends_with("/HEAD")
        {
            push(n, "remote");
        }
    }
    out
}

pub fn log(repo: String, checkout: Option<PathBuf>, all: bool, max: u64, skip: u64) -> Result<u8> {
    let p = open(false)?;
    let r = target(&p, &repo, checkout.as_deref())?;
    p.print_header();
    let head = run(
        r,
        true,
        &["rev-parse", "--verify", "--quiet", "HEAD"],
        exec::LOCAL,
        4096,
    )?;
    let head = head.ok.then(|| head.text().trim().to_string());
    let mut commits = Vec::new();
    if head.is_some() || all {
        let count = format!("--max-count={}", max + 1);
        let skip_arg = format!("--skip={skip}");
        let mut args = vec![
            "log",
            "--topo-order",
            "-z",
            "--decorate=full",
            "--format=%H%x00%P%x00%an%x00%aI%x00%cI%x00%s%x00%D",
            &count,
            &skip_arg,
        ];
        args.push(if all { "--all" } else { "HEAD" });
        args.push("--");
        let out = run_ok(r, true, &args, "log")?;
        let t = split0(&out.stdout);
        for c in t.chunks(7).filter(|c| c.len() == 7) {
            commits.push(json!({
                "sha": c[0].trim_start_matches('\n'),
                "parents": c[1].split_whitespace().collect::<Vec<_>>(),
                "author": c[2], "authored_at": c[3], "committed_at": c[4],
                "subject": cut(&c[5]), "refs": parse_refs(&c[6]),
            }));
        }
    }
    let more = commits.len() as u64 > max;
    commits.truncate(max as usize);
    let next_skip = more.then_some(skip + max);
    let rows: Vec<Value> = commits
        .iter()
        .map(|c| {
            let sha = c["sha"].as_str().unwrap_or_default();
            let badges: Vec<Value> = c["refs"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|x| {
                    let tone = match x["kind"].as_str() {
                        Some("head") => "ok",
                        Some("local") => "info",
                        Some("tag") => "warn",
                        _ => "muted",
                    };
                    json!({ "text": x["name"], "tone": tone })
                })
                .collect();
            json!({
                "key": sha,
                "cells": {
                    "commit": &sha[..sha.len().min(8)], "subject": c["subject"],
                    "author": c["author"], "date": c["authored_at"],
                },
                "badges": badges,
            })
        })
        .collect();
    let key = format!(
        "log:{}:{}:{skip}",
        r.path.display(),
        if all { "all" } else { "head" }
    );
    let mut vhead = json!({
        "kind": "table",
        "title": r.name,
        "columns": [
            view::col("commit", "code"), view::col("subject", "text"),
            view::col("author", "text"), view::col("date", "date"),
        ],
        "empty": view::m("log.empty"),
    });
    if let Some(n) = next_skip {
        vhead["next"] = json!({
            "label": view::m("log.next"),
            "run": { "command": "git.log", "options": {
                "repo": r.name, "checkout": r.path.display().to_string(),
                "all": all, "max": max, "skip": n,
            }},
        });
    }
    let base = json!({
        "repo": r.name, "path": r.path, "head": head, "all": all, "skip": skip,
        "next_skip": next_skip,
    });
    for c in &commits {
        let sha = c["sha"].as_str().unwrap_or_default();
        let refs: Vec<&str> = c["refs"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|x| x["name"].as_str())
            .collect();
        let refs = if refs.is_empty() {
            String::new()
        } else {
            format!(" ({})", refs.join(", "))
        };
        ui::say_about(
            &key,
            "info",
            &format!(
                "{}{refs} {}",
                util::dim(&sha[..sha.len().min(8)]),
                c["subject"].as_str().unwrap_or("")
            ),
        );
    }
    emit_parts("log_page", &key, base, "commits", commits, vhead, rows);
    Ok(0)
}

fn as_refs(v: &[String]) -> Vec<&str> {
    v.iter().map(String::as_str).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_porcelain_v2() {
        let raw = "# branch.oid abc\0# branch.head main\0# branch.upstream origin/main\0# branch.ab +2 -1\0# stash 3\x001 .M N... 100644 100644 100644 a b src/a b.rs\x002 R. N... 100644 100644 100644 a b R100 new.rs\0old.rs\0u UU N... 100644 100644 100644 100644 a b c conflict.rs\0? new file.txt\0";
        let st = parse_status(raw.as_bytes());
        assert_eq!(st.branch.as_deref(), Some("main"));
        assert_eq!((st.ahead, st.behind, st.stashes), (2, 1, 3));
        let paths: Vec<&str> = st.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(
            paths,
            ["src/a b.rs", "new.rs", "conflict.rs", "new file.txt"]
        );
        assert_eq!(st.files[1].old_path.as_deref(), Some("old.rs"));
        assert_eq!((st.files[0].index, st.files[0].worktree), ('.', 'M'));
        assert_eq!(st.files[2].kind, "unmerged");
        assert_eq!(st.dirty().len(), 3);
        let st = parse_status(b"# branch.oid (initial)\0# branch.head (detached)\0");
        assert_eq!((st.head, st.branch), (None, None));
    }

    #[test]
    fn reads_name_status_and_numstat() {
        let mut f = parse_name_status(b"M\0a.rs\0R100\0old.rs\0new.rs\0A\0img.png\0");
        apply_numstat(
            &mut f,
            b"1\t2\ta.rs\x000\t0\t\0old.rs\0new.rs\0-\t-\timg.png\0",
        );
        assert_eq!((f[0].additions, f[0].deletions), (Some(1), Some(2)));
        assert_eq!(f[1].old_path.as_deref(), Some("old.rs"));
        assert_eq!(f[1].additions, Some(0));
        assert!(f[2].binary && f[2].additions.is_none());
    }

    #[test]
    fn reads_decorations() {
        let refs = parse_refs(
            "HEAD -> refs/heads/main, refs/remotes/origin/main, refs/remotes/origin/HEAD, tag: refs/tags/v1",
        );
        let names: Vec<&str> = refs.iter().map(|r| r["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["HEAD", "main", "origin/main", "v1"]);
    }

    #[test]
    fn long_lists_are_cut_into_parts() {
        let items: Vec<Value> = (0..1200).map(|i| json!(i)).collect();
        let r = ranges(&items, &[]);
        assert_eq!(r, [0..500, 500..1000, 1000..1200]);
        assert_eq!(ranges(&[], &[]), vec![std::ops::Range { start: 0, end: 0 }]);
    }
}
