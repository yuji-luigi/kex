//! Running `git` and `gh` for the program-facing commands (`kex git …`, `kex pr list/view/
//! diff/checks`): fixed argument lists, no prompts, no colour, no pager, a time limit, and a
//! cap on how much output is read (docs/git-design.md §4).

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// Local reads and writes.
pub const LOCAL: Duration = Duration::from_secs(30);
/// Anything that talks to a remote: fetch, gh.
pub const NETWORK: Duration = Duration::from_secs(120);

/// What git or gh wrote, and how it ended.
pub struct Out {
    pub ok: bool,
    pub stdout: Vec<u8>,
    pub stderr: String,
    /// stdout was longer than the cap; only the first `cap` bytes are here.
    pub capped: bool,
    pub timed_out: bool,
}

impl Out {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }
    /// The first lines of stderr, for an error's `detail`.
    pub fn detail(&self) -> String {
        if self.timed_out {
            return "timed out".into();
        }
        if self.capped {
            return "too much output".into();
        }
        let s = crate::ui::strip_ansi(self.stderr.trim());
        let lines: Vec<&str> = s.lines().take(20).collect();
        lines.join("\n")
    }
}

/// `git` in `dir`, set up so it never asks or pages. `read`: the command only reads, so
/// it doesn't take optional locks (the index the user's editor is using stays theirs).
pub fn git(dir: &Path, read: bool) -> Command {
    let mut c = Command::new("git");
    c.current_dir(dir)
        .args([
            "--no-pager",
            "-c",
            "color.ui=false",
            "-c",
            "core.quotepath=off",
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "never")
        .env("GIT_PAGER", "cat")
        .env("LC_ALL", "C");
    if read {
        c.env("GIT_OPTIONAL_LOCKS", "0");
    }
    c
}

/// `gh` in `dir`, set up so it never asks, pages or colours.
pub fn gh(dir: &Path) -> Command {
    let mut c = Command::new("gh");
    c.current_dir(dir)
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_PAGER", "cat")
        .env("GH_NO_UPDATE_NOTIFIER", "1")
        .env("NO_COLOR", "1")
        .env("CLICOLOR", "0");
    c
}

fn reader(
    mut r: impl Read + Send + 'static,
    cap: usize,
    hit: Arc<AtomicBool>,
) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 64 * 1024];
        loop {
            match r.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let room = cap.saturating_sub(buf.len());
                    buf.extend_from_slice(&chunk[..n.min(room)]);
                    if n > room {
                        hit.store(true, Ordering::SeqCst);
                        break; // dropping the pipe ends the writer
                    }
                }
            }
        }
        buf
    })
}

/// Run `cmd` (args already set), reading at most `cap` bytes of stdout; stop it after
/// `timeout`. Ctrl-C stops it too (it is tracked like every child of kex).
pub fn run(cmd: &mut Command, timeout: Duration, cap: usize) -> std::io::Result<Out> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    crate::cancel::track(&child);
    let hit = Arc::new(AtomicBool::new(false));
    let out = reader(child.stdout.take().expect("piped"), cap, hit.clone());
    let err = reader(
        child.stderr.take().expect("piped"),
        64 * 1024,
        Arc::new(AtomicBool::new(false)),
    );
    let start = Instant::now();
    let mut timed_out = false;
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break Some(s);
        }
        if hit.load(Ordering::SeqCst) {
            let _ = child.kill();
            break child.wait().ok();
        }
        if start.elapsed() > timeout {
            timed_out = true;
            let _ = child.kill();
            break child.wait().ok();
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    crate::cancel::untrack(&child);
    let stdout = out.join().unwrap_or_default();
    let stderr = String::from_utf8_lossy(&err.join().unwrap_or_default()).into_owned();
    let capped = hit.load(Ordering::SeqCst);
    Ok(Out {
        ok: !timed_out && !capped && status.is_some_and(|s| s.success()),
        stdout,
        stderr,
        capped,
        timed_out,
    })
}

/// A failure with a stable message id (cli-events/1 `msg`): kex sends it as a fatal `error`
/// with `params`, `detail` (git's or gh's own words) and any `extra` fields, then exits with
/// `code`.
#[derive(Debug)]
pub struct Fail {
    pub id: &'static str,
    pub params: Value,
    pub detail: Option<String>,
    pub code: u8,
    pub extra: Value,
}

impl Fail {
    pub fn new(id: &'static str, params: Value, code: u8) -> Self {
        Fail {
            id,
            params,
            detail: None,
            code,
            extra: Value::Null,
        }
    }
    pub fn detail(mut self, d: impl Into<String>) -> Self {
        let d = d.into();
        if !d.is_empty() {
            self.detail = Some(d);
        }
        self
    }
    pub fn extra(mut self, e: Value) -> Self {
        self.extra = e;
        self
    }
    pub fn text(&self) -> String {
        crate::view::msg(self.id, self.params.clone())["text"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }
    /// The `error` line's fields.
    pub fn fields(&self) -> Value {
        let m = crate::view::msg(self.id, self.params.clone());
        let mut e = json!({ "message": m["text"], "msg": m["msg"] });
        if let Some(p) = m.get("params") {
            e["params"] = p.clone();
        }
        if let Some(d) = &self.detail {
            e["detail"] = json!(d);
        }
        if let Value::Object(x) = &self.extra {
            for (k, v) in x {
                e[k] = v.clone();
            }
        }
        e
    }
}

impl std::fmt::Display for Fail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text())?;
        if let Some(d) = &self.detail {
            write!(f, "\n  {}", d.replace('\n', "\n  "))?;
        }
        Ok(())
    }
}

impl std::error::Error for Fail {}

/// A git failure as a [`Fail`]: `git.locked` when another git holds the index, else
/// `git.failed` (exit 1), with git's message as the detail.
pub fn git_fail(repo: &str, command: &str, out: &Out) -> Fail {
    let id = if out.stderr.contains("index.lock") {
        "git.locked"
    } else {
        "git.failed"
    };
    let params = if id == "git.locked" {
        json!({ "repo": repo })
    } else {
        json!({ "repo": repo, "command": command })
    };
    Fail::new(id, params, 1).detail(out.detail())
}

/// A program that couldn't even start: git (or gh) is missing, exit 3.
pub fn spawn_fail(tool: &str, e: &std::io::Error) -> Fail {
    Fail::new("tool.missing", json!({ "tool": tool }), 3).detail(e.to_string())
}

/// The oldest git the program-facing commands work with: `status --show-stash` (2.35),
/// `--end-of-options` (2.24), `%(worktreepath)` (2.23).
pub const MIN_GIT: (u32, u32) = (2, 35);

/// `git --version` → ((major, minor), "2.54.0"); `None` when git can't run.
pub fn git_version() -> Option<((u32, u32), String)> {
    let out = Command::new("git").arg("--version").output().ok()?;
    parse_git_version(&String::from_utf8_lossy(&out.stdout))
}

/// "git version 2.54.0 (Apple Git-157)", "git version 2.45.1.windows.1".
pub fn parse_git_version(s: &str) -> Option<((u32, u32), String)> {
    let v = s
        .trim()
        .strip_prefix("git version ")?
        .split_whitespace()
        .next()?;
    let mut it = v.split('.');
    let major = it.next()?.parse().ok()?;
    let minor = it.next()?.parse().ok()?;
    Some(((major, minor), v.to_string()))
}

/// `Err(git.too_old)` (exit 3) when the installed git is older than [`MIN_GIT`].
pub fn check_git() -> anyhow::Result<()> {
    match git_version() {
        Some((v, text)) if v < MIN_GIT => Err(Fail::new(
            "git.too_old",
            json!({ "version": text, "needed": format!("{}.{}", MIN_GIT.0, MIN_GIT.1) }),
            3,
        )
        .into()),
        Some(_) => Ok(()),
        None => Err(Fail::new("tool.missing", json!({ "tool": "git" }), 3).into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_git_versions() {
        assert_eq!(
            parse_git_version("git version 2.54.0 (Apple Git-157)\n")
                .unwrap()
                .0,
            (2, 54)
        );
        assert_eq!(
            parse_git_version("git version 2.45.1.windows.1").unwrap().0,
            (2, 45)
        );
        assert!((2, 34) < MIN_GIT && (2, 35) >= MIN_GIT && (3, 0) > MIN_GIT);
        assert!(parse_git_version("nope").is_none());
    }
}
