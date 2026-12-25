# SQLite WAL store and Gate 0 Spike C

## Baseline

The schema is pinned to Warmstart v0.3.18 (commit `c430017a8979f6c1240630691852b296142ad03d`).
On 2026-12-25, Node 22.19.0 with SQLite 3.50.4 ran all 101 migrations from that release's
`src/daemon/db.ts` against an empty database. The result was `user_version = 101`, 40 user tables,
40 explicit indexes, and no seed rows. Executing [baseline.sql](src/baseline.sql) on another empty
database produced the same `sqlite_schema` catalog after normalizing SQL whitespace. The table DDL
also recreates SQLite's implicit indexes for primary keys and unique constraints.

The store creates the baseline and sets its version in one transaction. Versions 1–100 require
an upgrade through Warmstart v0.3.18. An unversioned file with schema objects and a version newer
than the supported migration list both fail before switching journal mode. Add future migrations
to `MIGRATIONS` starting at 102. Each migration commits with its version bump.

The caller supplies the current and legacy data directories to `repoint_isolation_roots` after
adopting a legacy directory. An explicit data-directory override uses an empty list of legacy
roots. Quota snapshots use the existing `quota_samples` rows keyed by worker, window and timestamp.
The baseline has no column for a window's duration, so reading stored windows yields no duration.

## Concurrency measurement

Run `cargo test --locked -p warmstart-db --test spike_c -- --nocapture`. Each trial opens a fresh
file. The writer begins an immediate transaction and changes a committed setting from 1 to 2.
After the writer signals that the update is uncommitted, eight threads each open a read-only
connection and execute 100 selects. The threads keep their connections checked out until all
eight report, forcing concurrent checkouts past the four-connection idle cache. Every select
must see 1 before the writer is released. A separate read must see 2 after commit. The test gives
all readers a shared two-second deadline, shorter than SQLite's five-second busy timeout.

Five consecutive trials at 21:40 UTC on 2026-12-25, on Windows build 26300 with NTFS, Rust 1.99.1
debug builds, `rusqlite` 0.32.1, and bundled SQLite 3.46.0. Timings are in milliseconds.

| Trial | Slowest first read including connection open | Slowest 100-query batch including open | Writer held through all reports |
| --- | ---: | ---: | ---: |
| 1 | 17.6573 | 17.8733 | 18.3266 |
| 2 | 18.8471 | 19.3427 | 19.6014 |
| 3 | 19.8507 | 20.1242 | 20.3037 |
| 4 | 20.6518 | 21.2130 | 21.5112 |
| 5 | 19.6488 | 20.0079 | 20.3340 |

All 4,000 selects completed while the write was uncommitted. Temporarily making reads acquire the
writer mutex caused the test to fail at the two-second deadline. The measurements cover cold
reader checkout and simple point queries on a local database. They measure independence from the
writer lock under this workload.
