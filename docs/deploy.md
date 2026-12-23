# Deploying SiteBox

The contract the scripts enforce, so a future session does not have to reconstruct it
from a conversation.

Work happens in a git worktree and ships through the **deploy clone** (pull-only;
`SITEBOX_ROOT`, default `/home/l2s/sitebox`). The image is built from the deploy clone, so
a build before `git pull` silently ships the previous commit.

```
commit + push (worktree)  →  git pull (deploy clone)  →  scripts/sitebox-deploy.sh --deploy
```

## The phases

Each phase is a gate: a failure stops the run. Half-applied deploys are worse than failed
ones, so nothing "continues on error".

| # | Phase | What it guarantees |
|---|---|---|
| 0 | baseline | Records the live ids to `~/backups/sitebox-baseline/` for audit. On the first deploy after upgrading from the in-memory PID map it also seeds `dashboard/data/running.json`, the one input the supervisor restores from. |
| 1 | pin image | Tags the running image `sitebox:pre-deploy-<stamp>` for rollback. |
| 2 | compose down | Stops the container — which kills every site process. |
| 3 | chown sweep | Container stopped, then `chown -R 1000:1000 sites dashboard/data` via a throwaway container. |
| 4 | up --build | Rebuilds and waits for `/api/sites` to answer 200; `siteboxd` reconciles `running.json` **before** the API answers, so auto-restore is already done. |
| 5 | smoke | Dashboard HTML, `/api/sites`, a 7 MB POST must get 413, and one start/stop round trip on `example-notes` that leaves its running state unchanged. |
| 6 | verify restore | Compares the restored running set with `dashboard/data/running.json` (or the baseline if no state file). It does **not** start sites itself — empty diff or the run fails, proving the supervisor's auto-restore path works. |

## Rollback

`docker tag` redirects the tag compose runs (the service has `build:` and no `image:`), so
rollback needs no rebuild:

```
scripts/sitebox-deploy.sh --rollback
# equivalent, by hand:
sg docker -c 'docker tag sitebox:pre-deploy-<stamp> sitebox-sitebox:latest'
sg docker -c 'cd ~/sitebox && docker compose down && docker compose up -d'
```

Rollback restores **code only**. Data is the backup's job.

## Backup

`scripts/sitebox-backup.sh`, nightly at 20:30 UTC (03:30 Asia/Bangkok), after the Outline
job. Also runnable by hand; the second run of a quiet day costs about a megabyte.

- `sites/` — hardlinked against the previous snapshot (`rsync --link-dest`), so unchanged
  files share inodes. A snapshot is still a plain tree: restore is `cp -a`, not a tar dance.
- `dashboard/data/` — `sites.json`, `running.json` (desired running set) and the whole `studio/` tree (`threads/`,
  `patches/`, `snapshots/`, `shots/`, `stage/`, `uploads/`, `settings.json`,
  `vision.json`, `design.json`, `audit.jsonl`, `sid`).
- Verification is `diff -rq` against the source plus the registry count, not a hash of an
  archive. A file that changed mid-copy is reported, not hidden.
- Retention: 14 daily plus Sundays up to 8 weeks.

`scripts/sitebox-restore-drill.sh` proves a snapshot restores, on a throwaway copy: a
second dashboard on port 4492 reading the snapshot's data dir (with `running.json` removed so
the drill never starts production ports), the registry count, then a site folder deleted
from the copy and copied back from the snapshot. It is runnable by hand; `SITEBOX_BIN` and
`SITEBOX_UI` override the binary and UI paths.

**Known limit, and the hook that fixes it:** source and backups sit on the same filesystem
here. `OFFBOX_TARGET=<rsync destination>` mirrors the whole backup root after each run
(`rsync -a --delete`), and an unset target logs "NOT configured" instead of implying
coverage. The mirror keeps every snapshot as a full tree — rsync does not carry hardlinks —
so budget about 426MB per retained snapshot on the target, and only deltas cross the wire
after the first copy. Pending: a destination (a tailnet peer needs Remote Login enabled, or
an external disk).

## What a gate failure means

| Message | Meaning |
|---|---|
| `API did not come up` | the container is unhealthy — `docker logs sitebox` |
| `a 7 MB POST … expected 413` | the body cap regressed; every site is a child of this process |
| `running set differs` | the supervisor did not restore exactly the persisted desired set; compare `running.json` (or the baseline) and the startup log, do not bulk-start |
| `DRILL FAILED` | the snapshot does not restore — fix it before trusting the next backup |

## Security model

See the README. Short version: there is no login and no per-device permission. The gate is
the network — the dashboard listens on `0.0.0.0:4445` with no bind switch. Site CRUD is
unauthenticated; only `/api/studio/*` is gated, by `x-studio-token` for scripts or the
`studio_sid` cookie the browser receives on load. The only audit trail is
`dashboard/data/studio/audit.jsonl`, written per applied or undone patch.
