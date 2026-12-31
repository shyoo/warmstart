# Development

Setup, the build pipeline, packaging, the platform failures that look like something else, and the
commit workflow.

> **Audience:** anyone building, packaging, or debugging a build that fails for a reason that is not
> in the code.
> **Authority for:** the scripts, the platform pitfalls, and what a commit owes the docs.
> Suites are in [`testing.md`](testing.md).

---

## 1. Setup

Build prerequisites are Node 22+, Git, a Rust toolchain, the Tauri CLI (`cargo install tauri-cli --version '^2' --locked`)
and the platform WebView dependencies. Use MSVC build tools and WebView2 on Windows, Xcode command
line tools on macOS, and the GTK/WebKitGTK packages listed in [CI](../.github/workflows/ci.yml)
on Linux. Install a vendor CLI when you want to run agents.

```bash
npm ci
node scripts/link-agent-skills.mjs
npm run dev
```

Use `npm ci` when the locked dependencies change. The build and test entry points also call
`scripts/ensure-deps.mjs`, which resyncs missing or mismatched packages locally and fails fast in CI.
When an installed package is missing its declared TypeScript entry file, the local guard runs
`npm ci` to restore the locked package contents.

### The `.codex` link

`.codex` points at `.claude` so codex finds the same project skills, and it is **made locally and
never committed**. ⛔ git with `core.symlinks=false` — the default wherever the user cannot create
links, which is most Windows checkouts — writes a committed symlink out as a *regular file
containing its target*. That bought codex nothing and cost this fleet every Muse run: Muse Code
opens `<workspace>/.codex/skills` at startup and exits 1 in ~4.5s against a non-directory, which
took out a whole quality-review batch on 2026-09-14 (t436; measured in
[`adapters.md`](adapters.md#muse-reads-workspacecodexskills-before-it-starts-and-dies-on-a-non-directory-t436-2026-09-14)).

`scripts/link-agent-skills.mjs` makes a junction on Windows and a symlink elsewhere, removes the
placeholder file if one is there, and leaves a real `.codex` directory alone. It is idempotent, it
takes an optional directory argument, and `test/tooling/skilllink.test.ts` fails if a placeholder file
ever reappears in this checkout. ⚠️ A pooled worktree gets no `.codex` at all, which is a codex
without the shared skills and a muse that starts — run the script in a slot if you need the skills
there.

## 2. The scripts

```bash
npm run dev          # Vite dev server, debug Rust sidecars and Tauri
npm run build        # typecheck and production bundles in out/renderer and out/mobile
npm start            # launch a debug Tauri build after npm run build
npm run typecheck
npm run lint
npm test             # TypeScript tests
npm run test:all     # frontend, Rust, daemon and desktop smoke
npm run build:rust   # debug daemon, CLI and MCP binaries in target/debug/
npm run pack         # build frontend and release desktop executable with sibling sidecars
npm run dist         # build frontend and installers for this host
```

See [Testing](testing.md) for the prerequisites of individual checks. The native shell lives
in `src-tauri/` and uses the renderer from `out/renderer`. The daemon serves `out/mobile`
for phone access. Development runs Vite on an OS-assigned loopback port. Use
`WARMSTART_DAEMON_BIN`, `WARMSTART_AGENT_BIN` and `WARMSTART_MCP_BIN` to override binary paths.

### Cached platform builds

`scripts/build-win.ps1` and `scripts/build-mac.sh` build the frontend, package the desktop app
and run the unit and smoke checks. Each step records its content fingerprint and checks its outputs
before skipping. `-Fresh` / `--fresh` ignores the step cache, `-Quick` / `--quick` checks and
builds only the frontend, `-SkipTests` / `--skip-tests` skips tests, and `-Installer` /
`--installer` produces the installer. `deploy-local.sh` uses the resulting macOS app bundle.

Keep live app instances out of directories being rebuilt. The wrappers can identify holders by
their path. The daemon can outlive its window, so stop the fleet through Warmstart before replacing
its binary.

## 3. Packaging

`scripts/pack-tauri.mjs` packages the Tauri shell and three native sidecars
(`warmstart-daemon`, `warmstart-agent`, `warmstart-mcp`). It stages the cost model catalog,
benchmarks and mobile UI as bundle resources. `--no-bundle` puts the sidecars beside the executable.
Normal builds write `warmstart-<version>-<os>-<arch>.<ext>` installers to `release/`.
`npm run dist:win`, `npm run dist:mac` and `npm run dist:linux` select the target platform.
`node scripts/icons.mjs` regenerates the committed Windows ICO, macOS ICNS and PNG icons from the
artwork in `resources/`. Regeneration uses ImageMagick and the Tauri CLI.

`scripts/version.mjs` derives the version from the latest git tag and commit, or from
`WARMSTART_VERSION` when building a release. The frontend and Rust build scripts use the same
version. The packager derives a Tauri-compatible version for the bundle and uses NSIS for Windows
prereleases that MSI cannot represent. Keep `package.json` and its lockfile at `0.0.0`.
`npm run version:check` verifies the convention.

### macOS signing

Tauri requests the hardened runtime. Tagged releases require a signing certificate and notarization
credentials. The release workflow maps them into Tauri's Apple environment variables and passes
`--notarize`. Tagged builds verify each app's signature and stapled notarization ticket before
upload. Local builds strip these notarization credentials unless you explicitly
run `npm run dist:mac:release`. Use `codesign --display --verbose=2` and `spctl --assess` on
the actual bundle to verify signing and Gatekeeper acceptance.

### Cutting a release

One turn, no commit. `/release rc` and `/release promote` (`.claude/skills/release/`) drive
[`scripts/release-tag.mjs`](../scripts/release-tag.mjs):

```bash
node scripts/release-tag.mjs plan rc [--bump patch|minor|major]   # 0.2.0 → 0.2.1-rc.1 (patch by default); continues an open series
node scripts/release-tag.mjs plan promote                         # highest open rc → its bare version, on the rc's commit
node scripts/release-tag.mjs cut <version> --notes <file> [--wait] [--dry-run]
```

`cut` makes one **annotated tag** whose message is the release notes (`Warmstart v<version>`, a
blank line, then the body the skill wrote) and pushes it. It refuses — and never tags — when the
base is unsafe ([`scripts/check-release-base.mjs`](../scripts/check-release-base.mjs): the trunk's
`main` ahead of `origin/main`, the branch behind it, or the trunk dirty — ⛔ `v0.1.0-rc.1`,
2026-09-15, was cut while the trunk held 25 unpushed commits and two migrations, so the operator's
own database (v73) refused the release (v71) on first install; pinned by
[`test/tooling/releasebase.test.ts`](../test/tooling/releasebase.test.ts) with real git), when the
commit is not on `origin/main`, when the tag exists, when the version is not above every existing
tag, or when CI on that commit is not green (`--wait` watches an in-progress run). Which version
comes next is decided from the tags that exist, never from a file —
[`test/tooling/releaseplan.test.ts`](../test/tooling/releaseplan.test.ts).

The gate still refuses all three, but the skill no longer hands two of them back to the person
unchanged: when the *only* problem is the trunk being ahead, `/release` step 0.5 runs `/push`
itself and re-plans against the commit that lands, because asking for a release is asking for the
commits you already made to be in it. A dirty trunk or a behind branch still stops and asks — those
edits may not be the agent's, and a stale base is a checkout problem. Claude Code invokes `/push`;
other agents (`codex`, `agy`) read and execute `.claude/skills/push/SKILL.md` directly rather than
refusing or improvising from memory.

`.github/workflows/release.yml` fires on the tag, re-checks the same facts before `npm ci` (a
version-shaped, annotated tag with a non-empty body, on `main`, CI green — so a mistake costs
seconds, not a macOS build), installs the pinned Tauri CLI from upstream GitHub Releases, verifies
its archive against the workflow's SHA-256 for the runner host, and extracts it with the system
`tar` (`%SystemRoot%\System32\tar.exe` on Windows). It builds x64 and ARM64 installers
for Windows and macOS with `WARMSTART_VERSION` set from the tag. It checks all four installers are
present, attests them, checksums them, and creates the GitHub Release with the tag body as the
first part of its notes. A `-` in the version (`0.2.0-rc.1`) publishes as a **pre-release**, and
that decides visibility, not just a badge: GitHub's `/releases/latest` never answers with a
pre-release, so an `-rc` is invisible to installed apps and the bare version is the first thing
they see. `promote` therefore rebuilds: the rc's commit gets a second tag, `v0.2.0`, and the
installers are built again from the same source under the final version — the bytes differ, the
commit and the attestation subject do not. The manual `workflow_dispatch` (with its `platforms`
cost-control input) still exists for exercising the pipeline; its version is `git describe`'s and
it always produces a pre-release, `--draft` by default.

Measured before this flow (2026-09-16, runs 35062655991 → 35066743396): an rc and its promotion
took four agent turns, two "Prepare vX" commits, two CI runs (6–9 min each) and two Release runs
(7.5–8 min each). Now each is one turn and one Release run; the version-only commits and their CI
runs are gone. Notes are edited afterwards on GitHub (`gh release edit --notes-file`), never in git;
`releases/` holds the notes of the three releases cut the old way and takes no new files.

### Verifying the release candidate

Push CI verifies source on Windows and Linux. Dispatch CI on `main` while it points at the
candidate commit for macOS coverage. The CI desktop smoke drives a debug binary with sibling
sidecars. Verify the downloaded release installers as well, since those exercise the installer,
bundled sidecars and resources, platform signing, and the packaged WebView.

- Compare the assets and `SHA256SUMS.txt` with the platforms and architectures promised in the
  download instructions. Keep the architecture-specific `.exe` and `.dmg` names because installed
  versions select an exact match. On macOS, check Gatekeeper on the app from the downloaded DMG.
- On an isolated OS account or VM, install the candidate on a clean profile. Launch it, open a
  project and task thread, and confirm that the daemon and bundled agent tools work.
- On an isolated copy of a profile from the last stable release, use **Stop** to shut down the old
  daemon before upgrading. Verify the existing projects, workers, task history, and attachments.
  Keep the pre-upgrade profile for rollback because the old binary may reject a newer schema.
  For the Electron-to-Tauri upgrade on Windows, uninstall the Electron app after backing up the
  profile. Its uninstaller preserves the profile by default. Install the RC and verify the
  installed-app entry and Start menu shortcut. See
  [desktop pairing](remote.md#remote-desktops) for the steps to reconnect remote computers.
- After promoting the tested commit, check the final asset list and run a previous stable build's
  update check against it. Promotion rebuilds the installers with the final version.

### Release downloads

On a packaged build, Warmstart polls the latest stable release in the Warmstart GitHub repository.
A newer release is downloaded only when it contains the exact builder filename for this OS and
architecture (`warmstart-<version>-<os>-<arch>.<ext>`) and `SHA256SUMS.txt` names a
matching SHA-256. An installed pre-release treats the bare version of its own triple as newer; two
pre-releases are never ordered. The file lands in `<dataDir>/updates/`; the footer exposes it once
verified. ⛔ Warmstart never executes or installs the download. Opening its folder is the
operator's action, because an app that manages credentials and starts agents must not replace
itself unattended.

`release/` is gitignored. An artifact is a build product and is never committed.

## 4. Platform failures that look like something else

### Paths

⛔ **Never compare two paths with `===`.** Windows filesystems are case-insensitive and Windows
*paths* are not, so `c:\Dev\x` and `C:\Dev\x` are one directory and two strings. This install held one
pooled worktree under both spellings in `sessions.cwd`; the source was `policyFor`, which derives an
unconfigured workspace root by concatenating onto `project.root` while a configured one comes back
from `resolve` in the config's own case.

Use `samePath` from `fspath.ts`. It folds case on win32 only, because `/Dev` and `/dev` are genuinely
two directories everywhere else. ⚠️ **Both failures are silent**: a missed match costs a cold start,
and in the workspace pool it hands the task a **different worktree** than the one its conversation
describes.

⛔ **An agent's `%APPDATA%` may not be the user's.** A tool running inside a packaged host — the Claude
desktop app is an MSIX package — has `AppData\Roaming` redirected to that package's
`%LOCALAPPDATA%\Packages\<id>\LocalCache\Roaming\`: reads fall through to the real folder until the
package holds its own copy, writes always land in the copy, and every process the tool spawns inherits
the redirect. Measured 2026-09-10: the same `warmstart.db` path was 425 KB from the user's shortcut
and 37 MB from the agent's shell, and `fsutil file queryfileid` run from inside reported the two as
one file. Every launch by the agent showed the fleet; every launch by the user was empty; the user's
"the file is not there" was correct all day. To see what the user sees, spawn outside the package
(`Invoke-CimMethod -ClassName Win32_Process -MethodName Create`, output to `C:\Users\Public\`) or ask
the user to run the command. `C:\Dev` and `C:\Users\Public` are not redirected.

⛔ **macOS `/var` is a symlink to `/private/var`.** Computing relative paths with `path.relative` breaks
if one path traversed the symlink and the other was canonicalized. Always canonicalize with
`realpathSync` before writing relative worktree `.git` pointers (`worktrees.ts`).

⛔ **Windows 8.3 short paths break Rollup/Vite HTML emission.** When `%TEMP%` uses an 8.3 alias
(e.g., `C:\Users\SUNGHW~1\...` for a profile containing spaces), Vite realpath-resolves the HTML
entry to the long path while `config.root` stays short, producing a `path.relative` containing `..`
that Rollup rejects in `emitFile`. `scripts/run-parallel.mjs`, `vite.config.ts`, and
`vite.mobile.config.ts` canonicalize the working directory via `fs.realpathSync.native`, and
`warmstart-daemon`'s `landing_temp_base()` (`crates/warmstart-daemon/src/runtime/auto_land.rs`)
canonicalizes `std::env::temp_dir()` (stripping `\\?\` via `canonical_path`).

### Spawning

- Resolve commands through [warmstart-os](../crates/warmstart-os/src/which.rs). GUI apps can
  inherit a minimal PATH, and Windows needs explicit command-wrapper handling for `.cmd` and
  `.bat` scripts. Preserve the existing PATH spelling when augmenting a Windows environment.
- The detached host and background helpers use Windows `CREATE_NO_WINDOW` to avoid stealing
  focus. Use the shared Rust spawn and VCS runners.
- Stop an owned Windows pipe session's process tree while its shim still parents the CLI. An
  orphaned vendor process can keep a transcript writer open and block the next resume.
- Stream prompts use pipes. Claude's `--print` reads piped input and exits when started with
  a PTY holding its stdin.

### Git and worktrees

⛔ **A sandboxed worker in a `git worktree` cannot commit unless the trunk's `.git` is writable.**
`<worktree>/.git` is a file, not a directory: the index lives in `<trunk>/.git/worktrees/<slot>` and
the objects and branch ref in the common `<trunk>/.git`, so a sandbox scoped to the workspace forbids
all three. codex is granted them with `--add-dir` (`gitWritableRoots` in
[the Codex adapter](../crates/warmstart-adapters/src/adapters/codex.rs)).

⚠️ Widening a worker's writable set is not free — the common `.git` carries every other task's refs —
so it is granted from the measured requirement and never by reflex, and `--sandbox` itself is never
relaxed to buy the same thing.

⛔ **A file a sandboxed Codex run cannot write is one a sandboxed run wrote.** Measured on t408
and reproduced by hand in `ws1`, 2026-09-13 . Codex puts
an inheritable per-run grant on the workspace root and takes it back when the run ends; inheritance
is *propagated* by the operator's unelevated token, and propagation needs WRITE_DAC on each
descendant. A file the sandbox created or rewrote is owned by `CodexSandboxOffline`, on which the
operator holds Modify and nothing more — so the grant silently skips it (`icacls` reports *Failed
processing 0 files*), it keeps the DACL an earlier run left, and the next run answers *Failed to
write file* on exactly that file. 124 files in `ws1`, 18,780 in `ws2` (a sandboxed `npm ci`), one
branch ref in the trunk's `.git`. **The fix is replacement, not permission:** Modify includes DELETE,
so `sweepAcls` copies each refused path beside itself and renames the copy over it — a new file the
operator owns, with clean inherited permissions, every byte kept. Proven by a real sandboxed
`codex exec` patching `Workers.tsx`, the file t408 was refused on. The sweep runs on prepare over
the workspace, its `.git/worktrees/<slot>` and the common `.git`'s `refs`, `logs` and top-level
files; never the object store. ⚠️ It is asynchronous now (the old call froze the daemon for 5 s
and was killed before it finished): a full pass of a 19.7k-file workspace takes **7.2 s** of the
dispatch, and nothing else waits. ⚠️ `icacls` prints its refusals on **stderr**; the old
`stdio: 'ignore'` dropped them. What it cannot name — a handful of empty directories with
unspellable names that a sandbox leaves at the workspace root — is not re-owned and does not matter.

⛔ **A leaked `GIT_DIR` re-initialises the trunk, and the trunk repairs itself.** Exported into a
WSL-bridged agent's environment, `GIT_DIR`+`GIT_WORK_TREE` make every git the agent starts —
including each `git init` an `npm test` runs in a temporary directory — operate on its worktree, and
`git init` then writes `core.worktree = $GIT_WORK_TREE` (spelled `/mnt/c/…`) into the **common**
config, the trunk's `.git/config`. Every Windows git in the trunk answers `fatal: Invalid path
'/mnt'` from then on, and so does the operator's own shell; t446 and t447 (2026-09-14) both finished
into *the trunk could not be read*. The WSL bridge that exported them is gone (t547, 2026-09-19: Muse runs natively on Windows), and
`repairTrunkConfig` (`worktrees.ts`) drops a `core.worktree` naming anywhere but the trunk before
every base lookup, prepare, park and landing — as text, because `git config --unset` refuses the same
repository. ⚠️ On Windows the pool's pointers are made relative with `git worktree repair
--relative-paths`, which also fixes the admin directory's back-pointer (WSL listed every slot
*prunable* without it) and records `extensions.relativeWorktrees` in the trunk config — a git older
than 2.48 refuses that repository, so it is not done elsewhere. `worktrees.test.ts` reproduces the
`git init` and the `/mnt` spelling with real git.

⛔ **A worktree is where an agent *starts*, not a boundary it is held inside.** For `antigravity-cli`
the workspace must be named with `--add-dir <cwd>` on **every** spawn, resume included — cwd alone let
a task edit and commit in the trunk on 2026-08-28. ⚠️ Ask any new adapter the same question before
trusting it with `--dangerously-skip-permissions`: *what, other than the cwd, tells this CLI where it
may work?* If the answer is nothing, the flag is bounded by nothing.

⚠️ **Kept because the failure is silent:** a task that commits straight onto `main` never moves its
branch, so the finish logs `nothing-to-land` and every gate that runs *before a branch merges* is
skipped. Nothing detects this. If a task finishes `nothing-to-land` and the work plainly happened,
read `git reflog` in the trunk before believing the agent did nothing.

- **Concurrent pool expansion, stale lock handling, broken slots, and Disk track probes.** `git worktree add` on large checkouts holds
  `index.lock` for tens of seconds while creating `.git` early. `ensurePool(project)` is
  serialized per project so concurrent dispatches wait for checkout completion, and `cleanStaleGitLocks`
  clears orphaned `.lock` files before preparing or switching a worktree. `WorktreePool::ensure`
  validates slots via `VcsBackend::is_valid_workspace` (`.git` pointer / `.jj` directory), forgets
  stale registrations via `prune_stale_workspace`, recovers empty unregistered directories, and
  skips non-empty unregistered or corrupted slots (never deleting them) by allocating higher `wsN`
  indices while keeping `resources.members_json`, `project.poolStorage`, and `project.pruneWorktrees`
  aligned with the active registered slots. `project.migrateVcs` (both `git -> jj` and `jj -> git`)
  likewise acquires the per-project pool lock, preserves unregistered non-empty slots with a warning,
  rebuilds pools through `WorktreePool::ensure`, persists the returned slot list, and rolls back on
  `git -> jj` rebuild failure. Reducing pool size is graceful:
  idle extra slots are parked, while occupied slots run to completion. Volume CoW probing (`cow.ts`) avoids
  `fsutil` (Error 5 unprivileged) and `COPYFILE_FICLONE_FORCE` (`ENOSYS` on Windows), using unprivileged
  PowerShell `GetVolumeInformationW` on Windows (`robocopy` for cloning) and `cp -c` / `cp --reflink=always`
  on POSIX, while `depstore.ts` keeps stamps under `<dataDir>/dep-stores/.../stamps/` so slots stay clean.

## 5. Working in a worktree

Agent sessions on this repository run in a pooled git worktree, not the trunk.

- The branch is named after the **task** (`warmstart/t123-…`), never after the slot.
- ⛔ **The git stash stack is shared with the trunk and every other worktree.** Never use bare
  `git stash` / `git stash pop`. Prefer a temporary WIP commit; if you must stash, use
  `git stash push -u -m "<unique-tag>"`, capture the SHA from `git stash list --format='%H %gs'`, and
  restore with `git stash apply <sha>`.
- Run every command from the worktree. Do not `cd` to the trunk.

## 6. CI

The frontend job builds, lints and runs Vitest once. Native jobs run the Rust workspace tests,
daemon/CLI integration and RPC coverage, plus Tauri host tests and desktop smoke checks. Pull
requests run Linux and Windows checks. Packaged smoke runs on pushes and manual runs, with macOS
available on demand. The release workflow produces Tauri installers after the tagged commit
passes CI.

## 7. Committing, and what a commit owes the docs

Private repo, single developer, no PR review. Commit on `main` directly, and **only when asked**.

**`/commit` commits locally; `/push` publishes.** Same pipeline: catch up with `origin/main` → survey
the diff → **update the docs** → run the suites → build and drive the packaged app → commit. `/commit`
stops there; `/push` pushes and watches CI.

⛔ **Both fetch and integrate `origin/main` first.** A commit on a base that moved is a conflict
deferred, not avoided. ⚠️ On a dirty tree they commit and *then* rebase, because `git stash` on the
trunk sweeps up whatever another agent left there.

⛔ **Never improvise `/commit` or `/push` from memory when unasked.** A non-Claude worker dispatched
onto a task in this project (codex, agy) must follow the finishing instruction the task actually
gives it. Measured 2026-09-01: a codex worker read `AGENTS.md`, narrated *"I'm using the project's
/commit workflow,"* and improvised its own version, including editing unrelated lint failures to make
a "required" check suite pass. When explicitly asked to run `/commit`, `/push`, or `/release` (whose
step 0.5 runs `/push` on a trunk-ahead base), any agent reads and follows
`.claude/skills/<name>/SKILL.md` directly.

### The doc step, in full

Every commit that changes behaviour owes an edit to whichever of these it made wrong:

| Change | Owes |
|---|---|
| a measured number, cache/compaction behaviour, a quota level, a landed measurement run | [`cost-model.md`](cost-model.md) — ⛔ with its source and date |
| what a CLI can actually do | [`adapters.md`](adapters.md) — ⛔ never promote to `measured` without watching it be true |
| routing, scoring, gates, the consult | [`routing.md`](routing.md) |
| a migration, a column, a status or a union | [`data-model.md`](data-model.md) |
| an MCP tool or tier | [`mcp.md`](mcp.md) |
| a process, a loop, an invariant, an env var | [`architecture.md`](architecture.md) |
| a suite, a harness helper, a new class of false pass | [`testing.md`](testing.md) |
| a script, a flag, a platform failure | this page |
| a route, a component, a token | [`ui.md`](ui.md) |
| a domain word's meaning, or a new load-bearing one | [`glossary.md`](glossary.md) |
| finishing, landing, rescue, loose ends | [`landing.md`](landing.md) |
| conversation reuse, resume, sharing | [`sessions.md`](sessions.md) |
| user-facing setup, commands, install | `README.md` |
| ⛔ **always** | `HANDOFF.md` — baseline counts you actually ran, and delete every next-step this session finished |

⚠️ **If a page is still correct, say so and skip it.** Do not touch a file to prove you read it.
⚠️ **If you are about to append, ask what you can remove in the same edit.**

Narrative belongs in `transient_docs/changes_history.md` — oldest first, appended at the end — and
nowhere else. ⛔ Never read that file for status.

### The guard

`test/tooling/docs.test.ts` runs in `npm test` and CI. It fails on a page missing from
[`docs/README.md`](README.md), a broken relative link in any tracked markdown, a `src/…` path cited by
a doc that no longer exists, and `AGENTS.md` or `HANDOFF.md` over their line budgets. It catches the
mechanical half of staleness only — a sentence that is simply untrue still needs a reader.
