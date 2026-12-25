# Warmstart VCS

`GitBackend` and `JjBackend` implement `VcsBackend` for Git and colocated Jujutsu 0.46+.
`WorktreePool` creates detached `wsN` slots, prepares task branches, and parks slots.
The daemon owns leases and supplies the base selected by the task's finish policy.
It must serialize pool reconciliation, hold the slot exclusively during mutation,
and park a previous branch holder before reassigning the branch.

Git parking commits attached edits to the task branch with a rescue trailer and stashes
detached edits. Jujutsu snapshots keep edits with the bookmark or detached change.
The pool refuses the project checkout. A Git operation in progress or a failed rescue
returns an error so the caller can keep the slot out of circulation.

`landed_ref` prefers the remote-tracking ref for the target when present.
`commits_only_on` excludes history on both local and remote-tracking targets, plus
any other supplied carriers. Zero means the branch carries no work of its own.

Pass the effective destination to the application's repository trust service through
`guard_origin` or `push_to_target`. Unknown and external destinations require an
operator confirmation for that action and URL. A push reports whether the remote ref moved.

Run the temporary-repository tests with `cargo test -p warmstart-vcs`.
The colocated Jujutsu integration test runs when the native `jj` CLI is installed.
