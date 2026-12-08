//! `kex pr list|view|diff|checks`: PRs for programs, through the `gh` CLI with fixed
//! arguments and `--json` (docs/git-design.md). `kex pr check` (the interactive review) is
//! in `pr.rs`.

use std::path::PathBuf;

use anyhow::Result;
use serde_json::{Value, json};

use crate::exec::{self, Fail, Out};
use crate::gitcmd::{self, DFile, DiffOut};
use crate::project::Repo;
use crate::{diff, gh, pr, ui, util, view};

const LIST_FIELDS: &str = "number,title,headRefName,baseRefName,author,createdAt,updatedAt,isDraft,state,url,reviewDecision,additions,deletions,statusCheckRollup";
const VIEW_FIELDS: &str = "number,title,body,author,baseRefName,headRefName,url,state,isDraft,createdAt,updatedAt,files,statusCheckRollup,reviewDecision,mergeable,additions,deletions";
const CHECK_FIELDS: &str = "name,state,bucket,link,workflow,startedAt,completedAt,description";
const GH_CAP: usize = 32 * 1024 * 1024;

/// `gh` installed and logged in, else `gh.missing` / `gh.logged_out` (exit 3).
fn ready() -> Result<()> {
    let st = gh::state();
    if st == gh::State::Ready {
        return Ok(());
    }
    let id = if st == gh::State::Missing {
        "gh.missing"
    } else {
        "gh.logged_out"
    };
    Err(Fail::new(id, Value::Null, 3).detail(gh::help(st)).into())
}

fn on_github(r: &Repo) -> Result<()> {
    if gh::provider(r) == gh::Provider::GitHub {
        return Ok(());
    }
    Err(Fail::new("gh.not_github", json!({ "repo": r.name }), 3).into())
}

fn run(r: &Repo, args: &[&str], cap: usize) -> Result<Out> {
    let mut c = exec::gh(&r.path);
    c.args(args);
    exec::run(&mut c, exec::NETWORK, cap).map_err(|e| exec::spawn_fail("gh", &e).into())
}

/// A gh failure: `pr.not_found` when gh says so, else `gh.failed` (exit 1).
fn fail(r: &Repo, what: &str, number: Option<u64>, out: &Out) -> anyhow::Error {
    let e = out.stderr.to_ascii_lowercase();
    if let Some(n) = number
        && (e.contains("no pull requests found")
            || e.contains("could not resolve to a pullrequest"))
    {
        return Fail::new("pr.not_found", json!({ "number": n, "repo": r.name }), 1)
            .detail(out.detail())
            .into();
    }
    Fail::new("gh.failed", json!({ "command": what, "repo": r.name }), 1)
        .detail(out.detail())
        .into()
}

fn json_of(r: &Repo, args: &[&str], what: &str, number: Option<u64>) -> Result<Value> {
    let out = run(r, args, GH_CAP)?;
    if !out.ok {
        return Err(fail(r, what, number, &out));
    }
    serde_json::from_slice(&out.stdout).map_err(|e| {
        Fail::new("gh.failed", json!({ "command": what, "repo": r.name }), 1)
            .detail(format!("unexpected output: {e}"))
            .into()
    })
}

/// `statusCheckRollup` → counts of passing, failing and pending checks.
fn checks_summary(rollup: &Value) -> Value {
    let (mut pass, mut fail, mut pending, mut skipped) = (0, 0, 0, 0);
    for c in rollup.as_array().into_iter().flatten() {
        match pr::state_tone(&pr::rollup_state(c)) {
            "ok" => pass += 1,
            "danger" => fail += 1,
            "muted" => skipped += 1,
            _ => pending += 1,
        }
    }
    json!({ "total": pass + fail + pending + skipped, "pass": pass, "fail": fail,
            "pending": pending, "skipped": skipped })
}

fn str_of<'a>(d: &'a Value, k: &str) -> &'a str {
    d[k].as_str().unwrap_or_default()
}

/// One PR's fields for `prs` items and the `pr` event.
fn item(r: &Repo, d: &Value) -> Value {
    let base = str_of(d, "baseRefName");
    json!({
        "repo": r.name, "number": d["number"], "title": d["title"],
        "head": d["headRefName"], "base": base, "author": d["author"]["login"],
        "created_at": d["createdAt"], "updated_at": d["updatedAt"],
        "draft": d["isDraft"].as_bool().unwrap_or(false),
        "production": r.is_protected(base),
        "state": d["state"], "url": d["url"], "review_decision": d["reviewDecision"],
        "additions": d["additions"], "deletions": d["deletions"],
        "checks": checks_summary(&d["statusCheckRollup"]),
    })
}

fn badges(it: &Value) -> Vec<Value> {
    let mut b = Vec::new();
    if it["production"] == true {
        b.push(view::badge("production", "danger"));
    }
    if it["draft"] == true {
        b.push(view::badge("draft", "muted"));
    }
    if it["checks"]["fail"].as_u64().unwrap_or(0) > 0 {
        b.push(view::badge("checks_failed", "danger"));
    } else if it["checks"]["pending"].as_u64().unwrap_or(0) > 0 {
        b.push(view::badge("checks_pending", "warn"));
    }
    b
}

fn repos_for<'p>(
    p: &'p crate::project::Project,
    repo: Option<&str>,
    checkout: Option<&std::path::Path>,
) -> Result<Vec<&'p Repo>> {
    if let Some(name) = repo {
        let r = gitcmd::target(p, name, checkout)?;
        on_github(r)?;
        return Ok(vec![r]);
    }
    let mut out = Vec::new();
    for name in p.names() {
        let r = p.checkouts(&name)[0];
        if gh::provider(r) == gh::Provider::GitHub {
            out.push(r);
        } else {
            say!(
                "  {} {:<8} {}",
                util::dim("-"),
                r.name,
                util::dim("not on GitHub, PR features off")
            );
        }
    }
    Ok(out)
}

pub fn list(
    repo: Option<String>,
    checkout: Option<PathBuf>,
    state: String,
    limit: u32,
) -> Result<u8> {
    ready()?;
    let p = gitcmd::open(false)?;
    let repos = repos_for(&p, repo.as_deref(), checkout.as_deref())?;
    p.print_header();
    let limit = limit.to_string();
    let lists = util::parallel(&repos, |r| {
        json_of(
            r,
            &[
                "pr",
                "list",
                "--state",
                &state,
                "--limit",
                &limit,
                "--json",
                LIST_FIELDS,
            ],
            "pr list",
            None,
        )
    });
    let mut code = 0;
    let mut items = Vec::new();
    for (r, l) in repos.iter().zip(lists) {
        match l {
            Ok(v) => items.extend(v.as_array().into_iter().flatten().map(|d| item(r, d))),
            Err(e) if repo.is_some() => return Err(e),
            Err(e) => {
                warn!(
                    "{} {}: {}",
                    util::yellow("⚠"),
                    r.name,
                    e.to_string().lines().next().unwrap_or("")
                );
                code = 1;
            }
        }
    }
    let rows: Vec<Value> = items
        .iter()
        .map(|it| {
            let n = it["number"].as_u64().unwrap_or(0);
            let label = format!("#{n} {}", str_of(it, "title"));
            json!({
                "key": format!("{}#{n}", str_of(it, "repo")),
                "cells": {
                    "pr": view::cell(json!(n), None, Some(json!(label))),
                    "repo": it["repo"], "author": it["author"], "base": it["base"],
                    "head": it["head"], "opened": it["created_at"],
                },
                "badges": badges(it),
            })
        })
        .collect();
    let (title, empty) = if state == "open" {
        (view::m("prs.title"), view::m("prs.empty"))
    } else {
        let p = json!({ "state": state });
        (
            view::msg("prs.title_state", p.clone()),
            view::msg("prs.empty_state", p),
        )
    };
    let head = json!({
        "kind": "table",
        "title": title,
        "columns": [
            view::col("pr", "text"), view::col("repo", "text"), view::col("author", "text"),
            view::col("base", "branch"), view::col("head", "branch"), view::col("opened", "date"),
        ],
        "empty": empty,
    });
    for it in &items {
        ui::say_about(
            "prs",
            "info",
            &format!(
                "{:<8} #{:<5} {}  {} → {}  {}",
                str_of(it, "repo"),
                it["number"],
                str_of(it, "title"),
                str_of(it, "head"),
                str_of(it, "base"),
                str_of(it, "author")
            ),
        );
    }
    gitcmd::emit_parts(
        "prs",
        "prs",
        json!({ "state": state }),
        "items",
        items,
        head,
        rows,
    );
    Ok(code)
}

pub fn show(repo: String, checkout: Option<PathBuf>, number: u64) -> Result<u8> {
    ready()?;
    let p = gitcmd::open(false)?;
    let r = gitcmd::target(&p, &repo, checkout.as_deref())?;
    on_github(r)?;
    p.print_header();
    let n = number.to_string();
    let d = json_of(
        r,
        &["pr", "view", &n, "--json", VIEW_FIELDS],
        "pr view",
        Some(number),
    )?;
    let mut ev = item(r, &d);
    let mut body = str_of(&d, "body").to_string();
    if body.len() > 64 * 1024 {
        let mut end = 64 * 1024;
        while !body.is_char_boundary(end) {
            end -= 1;
        }
        body.truncate(end);
    }
    ev["body"] = json!(body);
    ev["mergeable"] = d["mergeable"].clone();
    let files: Vec<Value> = d["files"]
        .as_array()
        .into_iter()
        .flatten()
        .take(1000)
        .map(|f| json!({ "path": f["path"], "additions": f["additions"], "deletions": f["deletions"] }))
        .collect();
    ev["files_truncated"] = json!(d["files"].as_array().map_or(0, Vec::len) > files.len());
    ev["files"] = json!(files);
    let key = format!("pr:{}#{number}", r.name);
    ev["key"] = json!(key);
    ev["view"] = pr::card(
        &r.name,
        number,
        str_of(&d, "title"),
        str_of(&d["author"], "login"),
        str_of(&d, "headRefName"),
        str_of(&d, "baseRefName"),
        badges(&ev),
        &d,
    );
    ui::event("pr", ev);
    ui::say_about(&key, "info", &format!("#{number} {}", str_of(&d, "title")));
    ui::say_about(
        &key,
        "info",
        &format!(
            "{} → {}  {}  {}",
            str_of(&d, "headRefName"),
            str_of(&d, "baseRefName"),
            str_of(&d, "state"),
            str_of(&d, "url")
        ),
    );
    if !body.trim().is_empty() {
        ui::say_about(&key, "info", &body);
    }
    Ok(0)
}

pub fn diff(
    repo: String,
    checkout: Option<PathBuf>,
    number: u64,
    file: Option<String>,
    stat: bool,
    max_bytes: usize,
) -> Result<u8> {
    ready()?;
    let p = gitcmd::open(false)?;
    let r = gitcmd::target(&p, &repo, checkout.as_deref())?;
    on_github(r)?;
    p.print_header();
    let n = number.to_string();
    let d = json_of(
        r,
        &["pr", "view", &n, "--json", "files"],
        "pr view",
        Some(number),
    )?;
    let mut files: Vec<DFile> = d["files"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|f| DFile {
            path: str_of(f, "path").to_string(),
            status: "M".into(),
            additions: f["additions"].as_u64().map(|x| x as u32),
            deletions: f["deletions"].as_u64().map(|x| x as u32),
            ..Default::default()
        })
        .collect();
    if let Some(f) = &file {
        files.retain(|x| &x.path == f);
        if files.is_empty() {
            return Err(Fail::new("git.unknown_file", json!({ "file": f }), 2).into());
        }
    }
    let out = run(r, &["pr", "diff", &n, "--color=never"], max_bytes)?;
    if !out.ok && !out.capped {
        return Err(fail(r, "pr diff", Some(number), &out));
    }
    let truncated = out.capped;
    let mut patches = diff::parse(&out.stdout, diff::MAX_FILE_LINES, diff::MAX_FILE_BYTES);
    if truncated && let Some(last) = patches.last_mut() {
        last.truncated = true;
    }
    for f in files.iter_mut() {
        match patches.iter().find(|p| p.path == f.path) {
            Some(p) => {
                f.status = p.status.to_string();
                f.old_path = p.old_path.clone();
                f.binary = p.binary;
                f.truncated = p.truncated;
            }
            None => f.truncated = truncated,
        }
    }
    gitcmd::emit_diff(DiffOut {
        repo: r,
        id: format!("pr:{number}"),
        mode: "pr",
        title: view::msg("diff.title_pr", json!({ "number": number })),
        extra: json!({ "pr": number }),
        files,
        patches,
        truncated,
        stat,
    });
    Ok(0)
}

pub fn checks(repo: String, checkout: Option<PathBuf>, number: u64) -> Result<u8> {
    ready()?;
    let p = gitcmd::open(false)?;
    let r = gitcmd::target(&p, &repo, checkout.as_deref())?;
    on_github(r)?;
    p.print_header();
    let n = number.to_string();
    let out = run(r, &["pr", "checks", &n, "--json", CHECK_FIELDS], GH_CAP)?;
    // gh exits non-zero while checks are pending or failing; its JSON is still the answer.
    let list: Vec<Value> = match serde_json::from_slice::<Value>(&out.stdout) {
        Ok(Value::Array(a)) if !out.timed_out => a,
        _ if out
            .stderr
            .to_ascii_lowercase()
            .contains("no checks reported") =>
        {
            Vec::new()
        }
        _ => return Err(fail(r, "pr checks", Some(number), &out)),
    };
    let items: Vec<Value> = list
        .iter()
        .map(|c| {
            json!({
                "name": c["name"], "workflow": c["workflow"], "state": c["state"],
                "bucket": c["bucket"], "link": c["link"], "description": c["description"],
                "started_at": c["startedAt"], "completed_at": c["completedAt"],
            })
        })
        .collect();
    let rows: Vec<Value> = items
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let bucket = str_of(c, "bucket");
            let state = str_of(c, "state").to_ascii_lowercase();
            json!({
                "key": format!("{i}:{}", str_of(c, "name")),
                "cells": {
                    "check": c["name"], "workflow": c["workflow"],
                    "state": view::cell(json!(state), Some(pr::state_tone(bucket)), None),
                    "link": c["link"],
                },
            })
        })
        .collect();
    let key = format!("checks:{}#{number}", r.name);
    let head = json!({
        "kind": "table",
        "title": view::msg("checks.title", json!({ "number": number })),
        "subtitle": r.name,
        "columns": [
            view::col("check", "text"), view::col("workflow", "text"),
            view::col("state", "badge"), view::col("link", "url"),
        ],
        "empty": view::m("checks.empty"),
    });
    for c in &items {
        ui::say_about(
            &key,
            "info",
            &format!(
                "{:<10} {}  {}",
                str_of(c, "bucket"),
                str_of(c, "name"),
                str_of(c, "link")
            ),
        );
    }
    gitcmd::emit_parts(
        "checks",
        &key,
        json!({ "repo": r.name, "number": number }),
        "checks",
        items,
        head,
        rows,
    );
    Ok(0)
}
