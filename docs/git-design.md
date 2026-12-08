# Git and PR commands for programs

A GUI (through a gateway on the same machine) shows each repo of a project with its status,
branches, diffs, commit graph and PRs, and can switch, fetch, pull and push. kex gives it all
of that as cli-events/1 JSON (`--json`). The GUI never runs git itself. `hello.features`
has `"git"` when a kex has these commands. They need **git 2.35** or newer (`git.too_old`,
exit 3, otherwise); `kex doctor` shows the installed version.

Principles (BLUEPRINT §6–§8): kex runs the real `git` and `gh` CLIs with **fixed argument
lists** and machine output (`--porcelain=v2 -z`, `--format` with NUL separators, `--json`).
No git library, no credentials of kex's own (the user's SSH keys, credential helpers, hooks
and signing keep working), and no argument from a caller reaches git unless kex checked it.

## 1. Commands

They run from any repo of the project, like the other commands. `--repo <name>` is a repo
name of the project; a repo with several clones is picked as today (saved preference, else
the `clones.pick` prompt), or directly with `--checkout <path>`, which must be one of the
known checkouts.

| command | git / gh it runs | writes? |
|---|---|---|
| `kex git status [--repo]` (every repo without it) | `git status --porcelain=v2 --branch --show-stash -z --untracked-files=all`; the state files in the git folder (merge, rebase, …) | no |
| `kex git branches --repo` | `git for-each-ref --format=… refs/heads refs/remotes` | no |
| `kex git fetch --repo` | `git fetch --prune --quiet --end-of-options <upstream or origin>` | remote-tracking refs only |
| `kex git switch --repo --branch <b> [--stash]` | `git switch`, after `git stash push --include-untracked` with `--stash` | yes |
| `kex git diff --repo [--staged \| --base <b>] [--file <path>] [--stat] [--max-bytes N]` | `git diff -M --no-color --no-ext-diff --no-textconv` with `--name-status -z`, `--numstat -z`, `--patch` | no |
| `kex git log --repo [--all] [--max N] [--skip N]` | `git log --topo-order -z --decorate=full --format=%H%x00%P%x00%an%x00%aI%x00%s%x00%D` | no |
| `kex pull --repos <names>` | the existing `kex pull`, only these repos (fetch + `--ff-only`) | yes |
| `kex push --repos <names>` | the existing `kex push` | yes |
| `kex pr list [--repo] [--state open\|closed\|merged\|all] [--limit N]` | `gh pr list --state … --limit … --json …` | no |
| `kex pr view --repo --number N` | `gh pr view N --json …` | no |
| `kex pr diff --repo --number N [--file] [--stat] [--max-bytes]` | `gh pr view N --json files`, `gh pr diff N --color=never` (read like `git diff`) | no |
| `kex pr checks --repo --number N` | `gh pr checks N --json name,state,bucket,link,workflow,startedAt,completedAt,description` | no |

`kex status` (one line per repo) and `kex pr check` (the interactive review) stay as they are.
Every read command is `read_only` in the manifest and doesn't save kex's registry.

- **switch**: `<b>` must be in the `branches` list: a local branch, or a remote-tracking
  `origin/feat` (then `git switch --track --create=feat --end-of-options
  refs/remotes/origin/feat`; refused with `git.local_exists` when a local `feat` exists).
  Everything git would refuse is checked **before** anything is stashed: the branch list, a
  merge, rebase, cherry-pick, revert or bisect in progress (`git.busy`, also a stopped
  cherry-pick sequence), the branch checked out in another worktree
  (`git.checked_out_elsewhere`). Then uncommitted changes to tracked files → `git.dirty`
  (with the files), unless `--stash`: kex stashes them, untracked files too, with the
  message `kex: before switching from <old> to <b>`, and reports the stash only when
  `refs/stash` changed (a push that saved nothing reports none). Changes only inside a
  submodule don't count: stash doesn't save them and switch keeps them. If the switch still
  fails, the error carries `stash` and its `detail` says where the changes are. kex never pops
  or drops a stash. No detached checkouts.
- **diff**: default is the working tree against the index; `--staged` the index against
  HEAD; `--base <b>` HEAD against its merge base with `<b>` (like a PR). `--stat` sends files
  without hunks, `--file` one file's hunks (both paths of a rename): list first, then load a
  file when it is opened. Untracked files are in `git status`, not here.
- **pr diff**: the file list is the patch's (gh's `files` stops at 100), with gh's counts
  for a file the byte limit cut through (null counts when gh doesn't list it either); files
  gh names past the limit come with `status: null`, and `changed_files` (gh's
  `changedFiles`) says how many there are. With `--file`, kex reads up to the 16 MiB hard
  limit, so one file past `--max-bytes` still loads; a file past even that, when the list
  is incomplete, is one entry with `truncated: true` and nothing else known (not
  `git.unknown_file`).
- **log**: a page of `--max` commits (default 300, at most 2000), `--skip` for the next one
  (`next_skip`, and the view's `next` action). `--all` = every branch and remote-tracking
  ref (Git Graph's default), else HEAD only. kex sends commits with parents and refs; the GUI
  lays out the lanes.

## 2. JSON

Each command sends `hello`, `project`, its result lines, then `exit`. Every result carries a
`key` and a generic `view` (cli-events/1), plus the fields below for clients that know kex.
Dates are RFC 3339; paths are repo-relative with `/` (as git writes them).

**Long lists come in parts.** cli-events/1 caps a line at 1 MiB and a table at 1,000 rows,
so a list result is sent as `parts` lines (500 items or ~600 KiB each) with the same `key`:
every part has the result's other fields, its slice of the list, `part` (0-based) and
`parts`; the first carries the view, the others add rows with `view.mode: "append"`.
Concatenate the lists of all parts.

```ts
interface Parts { key: string; part: number; parts: number }

interface GitStatus extends Parts {    // one result per repo
  type: "git_status"; repo: string; path: string;
  branch: string | null;               // null: detached
  head: string | null;                 // sha; null in an empty repo
  upstream: string | null; ahead: number; behind: number;
  state: null | "merge" | "rebase" | "cherry_pick" | "revert" | "bisect";
  stashes: number;
  files: { path: string; old_path: string | null;
           index: string; worktree: string;   // porcelain v2 letters, "." unchanged, "?" untracked
           kind: "changed" | "renamed" | "unmerged" | "untracked" }[];
}
interface Branches extends Parts {
  type: "branches"; repo: string; path: string; current: string | null;
  branches: { name: string;            // "main", or "origin/feat"
              remote: string | null;   // the remote of a remote-tracking branch
              upstream: string | null; ahead: number; behind: number; gone: boolean;
              current: boolean; commit: Commit }[];
}
interface Commit { sha: string; subject: string; author: string;   // author's name
                  authored_at: string; committed_at: string }        // RFC 3339
interface Fetched { type: "fetched"; repo: string; path: string; remote: string }
interface Switched { type: "switched"; repo: string; path: string;
                     from: string | null; to: string; created: boolean;
                     stash: { ref: "stash@{0}"; sha: string; message: string } | null }
interface Diff extends Parts {
  type: "diff"; repo: string; path: string;
  mode: "worktree" | "staged" | "base" | "pr";
  base?: string; merge_base?: string; pr?: number; changed_files?: number | null;
  stat: boolean; truncated: boolean;   // truncated: the patch hit --max-bytes
  files: DiffFile[];
}
interface DiffFile { path: string; old_path: string | null;
                     status: "A" | "M" | "D" | "R" | "C" | "T" | "U" | null; // null: unknown
                     additions: number | null; deletions: number | null;  // null: binary
                     binary: boolean; truncated: boolean }
/** One per file with changes, after the `diff` lines (not with --stat). */
interface DiffFileLine {
  type: "diff_file"; repo: string; mode: Diff["mode"]; pr?: number;
  file: string; old_file: string | null; status: string;
  additions: number | null; deletions: number | null; binary: boolean; truncated: boolean;
  hunks: { header: string; old_start: number; old_lines: number;
           new_start: number; new_lines: number;
           lines: { kind: "context" | "add" | "del" | "no_newline";
                    text: string;                         // without the +/-/space
                    old: number | null; new: number | null }[] }[];
}
interface LogPage extends Parts {
  type: "log_page"; repo: string; path: string; head: string | null;
  all: boolean; skip: number;
  next_skip: number | null;            // null: no more
  commits: (Commit & { parents: string[];
            refs: { name: string; kind: "head" | "local" | "remote" | "tag" }[] })[];
}
// PRs: `kex pr list` sends `prs` (in parts, `items`) and `kex pr view` a `pr` event, both
// with kex pr check's fields plus state, url, updated_at, review_decision, additions,
// deletions, checks: { total, pass, fail, pending, skipped }; `pr` also has title, head,
// base, author, draft, created_at, body (cut at 64 KiB with "…"), body_truncated,
// mergeable, files (gh's first 100), changed_files, files_truncated.
interface Checks extends Parts {
  type: "checks"; repo: string; number: number;
  checks: { name: string; workflow: string | null; state: string;
            bucket: "pass" | "fail" | "pending" | "skipping" | "cancel";
            link: string | null; description: string | null;
            started_at: string | null; completed_at: string | null }[];
}
```

Views: `git_status`, `branches`, `diff`, `log_page`, `checks` are tables (rows keyed by
path, full ref name, sha, check); `switched` a card; `fetched` a log; `diff_file` a card
whose `patch` field holds the file's patch as `code`. A `branches` row that isn't the
current branch has a **Switch** action (`git.switch` with `effect: "write"` and a confirm);
a cut `log_page` has a `next` navigation action (`git.log` is `read_only`).

Limits: a diff reads at most 2 MiB of patch (`--max-bytes`, up to 16 MiB); a file keeps at
most 5,000 lines and 256 KiB of patch; cut files and diffs say `truncated: true`, and their
`additions` / `deletions` stay complete. Bytes that aren't UTF-8 are replaced; subjects and
commit subjects over 2,000 bytes are cut with `…`; paths never are (`--file` takes them whole).

## 3. Errors and exit codes

A failure is a fatal `error` with a stable `msg` (and `params`), git's or gh's own words in
`detail`, then `exit`: **1** the git or gh operation failed or the repo's state refused it,
**2** bad input, **3** `git` / `gh` missing, `gh` logged out, or a repo not on GitHub.

| `msg` | when | exit |
|---|---|---|
| `repo.unknown` | `--repo` (or a `--repos` name) is no repo of the project | 2 |
| `repo.unknown_checkout` | `--checkout` is no checkout of that repo | 2 |
| `git.unknown_ref` | `--branch` / `--base` isn't in the branch list | 2 |
| `git.local_exists` | switching to `origin/x` while a local `x` exists | 2 |
| `git.unknown_file` | `--file` isn't in the diff | 2 |
| `git.dirty` | switch with changes and no `--stash` (`params.n`, and `files`: up to 100 paths) | 1 |
| `git.busy` | a merge, rebase, … in progress (`params.state`) | 1 |
| `git.checked_out_elsewhere` | the branch is checked out in another worktree | 1 |
| `git.locked` | another git process holds `index.lock` | 1 |
| `git.failed` | any other git failure (network, hook, conflict, timeout); `stash` when a stash was made first | 1 |
| `git.no_remote` / `git.no_merge_base` | fetch without a remote / a base with no common commit | 1 |
| `pr.not_found` | no such PR | 1 |
| `gh.failed` | any other gh failure | 1 |
| `gh.missing` / `gh.logged_out` / `gh.not_github` / `tool.missing` / `git.too_old` | as named | 3 |

## 4. Safety

- **Fixed argv.** Every git/gh call is a literal list in kex's code. Caller values go in only
  after validation: repo names by pattern, branches must be in the ref list kex just read
  (and are passed as full ref names or after `--end-of-options`), numbers are parsed as
  integers with ranges (`--skip` up to 100,000,000), `--file` must be a path of the diff and is passed after `--` with
  `--literal-pathspecs`. Nothing a caller sends can become a git or gh option.
- **Environment** for every call: `GIT_TERMINAL_PROMPT=0`, `GCM_INTERACTIVE=never`,
  `GIT_PAGER=cat`, `LC_ALL=C`, `--no-pager -c color.ui=false -c core.quotepath=off`; reads also
  `GIT_OPTIONAL_LOCKS=0` (they don't take the index lock the user's editor may need). gh gets
  `GH_PROMPT_DISABLED=1`, `GH_PAGER=cat`, `NO_COLOR=1`. kex sets no credentials of its own.
- **What kex never does** (BLUEPRINT §7, unchanged): commit, merge, rebase, reset, force-push,
  delete branches, pop or drop stashes, `git clean`. Pull is fast-forward only and skips dirty
  repos. Push never forces, and a protected branch always needs a typed confirmation, also
  with `--yes`: in JSON mode a `prompt` (`kind: "text"`, `msg: "push.typed"`, `expect: <branch>`,
  `tone: "danger"`) that the client shows to the person and answers with what they typed; any
  other answer skips the push, and closing stdin cancels (exit 130).
- **Time limits**: local git calls stop after 30 s, network ones (fetch, gh) after 120 s
  (`detail: "timed out"`). Ctrl-C / SIGTERM stop them as for every command.
- **Output is data**: commit subjects, branch names and file contents are never interpreted.

## 5. Tests

`tests/cli.rs`: temp repos with a bare origin on disk (no network): status of every kind,
merge state, long lists in parts; branches and their switch actions; switch clean / dirty /
`--stash` / remote-only / local exists / busy / checked out in another worktree / failing
after the stash (a `reference-transaction` hook) / only submodule changes next to an older
stash; `diff --staged --file` on both paths of a rename; a PR of 120 files (gh lists 100)
and `--file` past the byte limit; `pull --repos` with two names and an unknown one; diff in every mode, renames, binary, odd file
names, the size limit; log pages, merges, refs, an empty repo; fetch and `pull --repos`; push
to a protected branch through the JSON prompt (wrong answer, right answer, stdin closed);
PRs with a fake `gh` on `PATH` that logs its argv, checked to be exactly the expected list;
values that try to be options (`--upload-pack=…`, `-x`, `:(top)`, `--number=--web`), all
refused before git or gh runs. Unit tests read porcelain v2, numstat, decorations and
patches (quoted names, combined diffs, truncation).
