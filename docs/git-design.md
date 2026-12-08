# Design: git and PR commands for programs (draft)

Goal: a GUI (through a gateway on the same machine) shows each repo of a project with its
status, branches, diffs, commit graph and PRs, and can switch, pull and push. kex gives it all
of that as cli-events/1 JSON. The GUI never runs git itself.

Principles (BLUEPRINT §6–§8): kex runs the real `git` and `gh` CLIs with **fixed argument
lists** and machine output (`--porcelain=v2 -z`, `--format` with NUL separators, `--json`).
No git library, no credentials of kex's own (the user's SSH keys, credential helpers, hooks
and signing keep working), and no argument from a caller reaches git unless kex checked it.

## 1. Commands

All take `--repo <name>` (a repo name of the project, pattern `^[a-z0-9][a-z0-9-]*$`) and run
from any repo of the project, like the other commands. A repo with several clones is picked
as today (saved preference, else the `clones.pick` prompt); `--checkout <path>` picks one
directly and must equal one of the known checkouts' paths.

| command | git / gh it runs | writes? |
|---|---|---|
| `kex git status [--repo]` (all repos without it) | `git status --porcelain=v2 --branch -z --untracked-files=all`, `git stash list` count, state files (merge, rebase, …) | no |
| `kex git branches --repo [--fetch]` | `git for-each-ref --format=… refs/heads refs/remotes`; `--fetch`: `git fetch --prune <shared remote>` first | remote-tracking refs only |
| `kex git switch --repo --branch <b> [--stash]` | `git switch`, or `git stash push --include-untracked` then `git switch` | yes |
| `kex git diff --repo [--staged \| --base <b>] [--file <path>] [--stat]` | `git diff --no-color --no-ext-diff --no-textconv -M --numstat -z` + `--patch` | no |
| `kex git log --repo [--all] [--max N] [--skip N]` | `git log --topo-order -z --format=%H%x00%P%x00%an%x00%aI%x00%s%x00%D` | no |
| `kex pull --repos <names>` | existing `kex pull`, new `--repos` filter (fetch + `--ff-only`) | yes |
| `kex push --repos <names>` | existing, unchanged | yes |
| `kex pr list [--repo] [--state open\|closed\|merged\|all] [--limit N]` | `gh pr list --state … --limit … --json …` | no |
| `kex pr view --repo --number N` | `gh pr view N --json …` | no |
| `kex pr diff --repo --number N [--stat]` | `gh pr diff N --color=never` (parsed like `git diff`) | no |
| `kex pr checks --repo --number N` | `gh pr checks N --json name,state,bucket,link,workflow,startedAt,completedAt` | no |

`kex status` (one line per repo) and `kex pr check` (the interactive review) stay as they are.

Details:

- **switch**: `<b>` must be in the `branches` output: a local branch, or a remote-tracking
  `origin/feat` (then kex runs `git switch --create feat --track origin/feat`; refused when a
  local `feat` exists: switch to that instead). With uncommitted changes to tracked files kex
  refuses (`git.dirty`, listing the files) unless `--stash`; then it stashes with the message
  `kex: before switching from <old> to <b>` and reports the stash. kex never pops or drops a
  stash. Refused during a merge, rebase, cherry-pick or bisect (`git.busy`). No detached
  checkouts of commits in v1.
- **diff**: default is the working tree against the index; `--staged` the index against
  HEAD; `--base <b>` the branch against the merge base with `<b>` (`<b>...HEAD`, like a PR).
  `--stat` sends files without hunks, `--file` one file's hunks: a GUI lists first, then loads
  a file when it is opened. Untracked files are in `git status`, not here.
- **log**: one page of `--max` commits (default 300, at most 2000), `--skip` for the next
  page. `--all` = every branch and remote-tracking ref (Git Graph's default), else HEAD only.
  kex sends commits with parents and refs; the GUI computes the lanes.

## 2. JSON

Each command sends `hello`, `project`, its result lines, then `exit`. Every result carries a
`key` and a generic `view` (cli-events/1), plus the fields below for clients that know kex.
Dates are RFC 3339; counts are numbers; paths are repo-relative with `/`.

```ts
interface GitStatus {            // one per repo
  type: "git_status"; repo: string; path: string;
  branch: string | null;         // null: detached
  head: string | null;           // sha; null in an empty repo
  upstream: string | null; ahead: number; behind: number;
  state: null | "merge" | "rebase" | "cherry_pick" | "revert" | "bisect";
  stashes: number;
  files: { path: string; old_path?: string;
           index: string; worktree: string;     // porcelain v2 XY letters, "." = unchanged
           kind: "changed" | "renamed" | "unmerged" | "untracked" }[];
}
interface Branches {
  type: "branches"; repo: string; current: string | null;
  local:  { name: string; upstream: string | null; ahead: number; behind: number;
            gone: boolean; current: boolean; commit: Commit }[];
  remote: { name: string; remote: string; branch: string; commit: Commit }[];
}
interface Commit { sha: string; subject: string; author: string; date: string }
interface Switched { type: "switched"; repo: string; from: string | null; to: string;
                     created: boolean; stash: string | null }   // stash: "stash@{0}" message
interface Diff {
  type: "diff"; repo: string;
  mode: "worktree" | "staged" | "base" | "pr"; base?: string; merge_base?: string; pr?: number;
  files: { path: string; old_path?: string; status: "A" | "M" | "D" | "R" | "C" | "T" | "U";
           additions: number | null; deletions: number | null;   // null: binary
           binary: boolean; truncated: boolean;
           hunks?: { header: string; old_start: number; old_lines: number;
                     new_start: number; new_lines: number;
                     lines: { kind: "context" | "add" | "del" | "no_newline";
                              text: string; old: number | null; new: number | null }[] }[] }[];
  truncated: boolean;            // stopped at the size limit
}
interface Log {
  type: "log_page"; repo: string; head: string | null;
  commits: (Commit & { parents: string[];
            refs: { name: string; kind: "head" | "local" | "remote" | "tag" }[] })[];
  next_skip: number | null;      // null: no more
}
// PRs: the existing `prs` and `pr` events get the extra gh fields (state, url, isDraft,
// reviewDecision, statusCheckRollup summary, additions, deletions); new:
interface Checks { type: "checks"; repo: string; number: number;
                   checks: { name: string; workflow: string | null; state: string;
                             bucket: "pass" | "fail" | "pending" | "skipping" | "cancel";
                             link: string | null; started_at: string | null;
                             completed_at: string | null }[] }
```

Views: `git_status`, `branches`, `log_page`, `checks` are tables (rows keyed by path / ref /
sha / check name); `switched` a card; `diff` a table of files with each file's patch in a
`code` cell (generic clients see a readable diff, kex-aware ones use `hunks`).

Limits: a diff stops at 2 MiB of patch text (`--max-bytes`), a file at 5000 lines; cut files
and the whole diff say `truncated: true`. Lines are sent as text (invalid UTF-8 replaced).

## 3. Errors and exit codes

Fatal `error` lines carry a stable `msg` id, git's or gh's own message in `detail` (trimmed,
no ANSI), then `exit`. Exit codes as today: **1** the git operation failed or was refused
for the repo's state, **2** bad input, **3** `git`/`gh` missing or `gh` not logged in.

| `msg` | when | exit |
|---|---|---|
| `repo.unknown` | `--repo` names no repo of the project | 2 |
| `git.unknown_ref` | `--branch` / `--base` isn't a branch kex listed | 2 |
| `git.dirty` | switch with changes and no `--stash` (params: `files`) | 1 |
| `git.busy` | merge / rebase / … in progress | 1 |
| `git.locked` | `index.lock` held by another git process | 1 |
| `git.failed` | any other git failure (network, hook refused, conflict) | 1 |
| `gh.missing` / `gh.logged_out` / `gh.not_github` | as `pr check` today | 3 |
| `pr.not_found` | no such PR | 1 |

## 4. Safety

- **Fixed argv.** Every git/gh call is a literal list in kex's code. Caller values go in only
  after validation: repo names by pattern, branches must be in the ref list kex just read
  (and pass `git check-ref-format --branch`), numbers parsed as integers, `--file` must be a
  repo-relative path in the diff's file list. Values follow `--end-of-options` or `--`, so
  nothing a caller sends can become a git option.
- **Environment** for every call: `GIT_TERMINAL_PROMPT=0`, `GCM_INTERACTIVE=never`,
  `GIT_PAGER=cat`, `LC_ALL=C`, `-c color.ui=false -c core.quotepath=off`; read commands also
  `GIT_OPTIONAL_LOCKS=0` (they don't touch the index the user's editor is using). gh gets
  `GH_PROMPT_DISABLED=1`, `GH_PAGER=cat`, `NO_COLOR=1`. Never `GIT_ASKPASS` / tokens of our own.
- **What kex never does** (BLUEPRINT §7, unchanged): commit, merge, rebase, reset, force-push,
  delete branches, pop or drop stashes, `git clean`. Pull is fast-forward only and skips dirty
  repos; push never forces and asks a typed confirmation for protected branches (a `prompt`
  with `expect`, which a client must show to the person, never answer itself).
- **Read commands** get `read_only: true` in the manifest (so a GUI may refresh them without a
  confirm) and don't save kex's registry. `switch`, `pull`, `push`, `branches --fetch` are
  writes: `effect: "write"` on their actions, with a `confirm`.
- **Timeouts**: network calls (fetch, pull, push, gh) stop after 120 s (`git.failed`,
  `detail: "timed out"`); local reads after 30 s. SIGINT cancels as today.
- **Output** is data: commit subjects, branch names and file contents are never interpreted;
  no secrets are logged (remote URLs are shown without user:password).

## 5. Tests

Temp repos with a bare "origin" on disk (no network): status of every XY kind, renames,
unmerged, detached, empty repo; branches with upstream gone; switch clean / dirty / `--stash`
/ remote-only / busy; diff modes, binary, truncation, odd file names (spaces, newlines,
non-UTF-8); log paging and merges; pull/push against the bare remote. PRs with a fake `gh` on
`PATH` (a script printing canned JSON and checking its argv is exactly the expected list).
Injection cases: branch `--upload-pack=x`, `-x`, `../x`, file `:(top)`, all refused.
