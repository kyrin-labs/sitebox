---
name: sitebox-config
description: Manage the SiteBox lifecycle — add, update, start, stop, restart, verify, debug, and remove sites via the dashboard API. Use when registering or deleting a site, choosing or validating a port, starting a site and checking it actually listens, reading a site's logs, investigating a site that won't start or shows a blank or half-styled page, handling stale entries after moving folders, keeping the dashboard and sites alive across a reboot, or when someone asks about editing dashboard/data/sites.json (never commit it). Not for building or designing a site — that is sitebox-create, sitebox-design, sitebox-data and sitebox-verify.
metadata:
  author: sitebox
  version: "4.0.0"
  updated: "2026-11-23"
---

# SiteBox Config & Lifecycle

One API, port 4445. The Rust engine (`siteboxd`) owns serving and supervision; this skill owns the lifecycle contract. This skill owns everything that happens to a site after the files exist. Building the site itself is `sitebox-create`'s job (load it for quality rules and the server template); proving it works is `sitebox-verify`'s; getting the content right is `sitebox-data`'s.

Base URL: `http://localhost:4445` (replace host if remote).

## Keeping it alive — a bare `node` process will die silently

This has already happened once. The dashboard and **all ten sites** were found stopped: no reboot
(`uptime` 15 days), no systemd unit, no container, no tmux — the dashboard was running as a plain
`node` process and had simply exited. Because site processes are its detached children, they went
with it.

So: after a reboot, or after anything unexplained stops, the first question is **how was it started**,
not which site broke.

| Way it is running | Survives a reboot? | Verdict |
|---|---|---|
| `siteboxd --root ~/sitebox` from a terminal, or `nohup … &` | **No** — and it dies quietly, taking every site with it | Do not use |
| `docker compose up -d` | Yes — `restart: unless-stopped` is already in `docker-compose.yml` | **Preferred** |
| A systemd unit | Yes | Fine |

Under Docker the sites come back with the dashboard: `siteboxd` persists the desired running set in
`dashboard/data/running.json` on every start/stop and reconciles it on startup, before `/api/sites`
answers. A fresh install has no state file and starts nothing; a site you stopped stays stopped.

Related: restarting the dashboard does **not** kill orphan site processes it did not record — an orphan
not in the running state is the usual cause of `EADDRINUSE` on a port the API says is free.

## Environment facts that change what you can run where

| Fact | Consequence |
|---|---|
| The home server has **no pip and no sudo** | Anything needing Pillow (image resize, aspect measurement) runs **on the dev machine**, then the files are copied up. `sitebox-data` owns that split |
| **Headless Chromium exists on both machines** | A real-browser layout check is always possible — never claim "a browser is unavailable". Dev: `ms-playwright/chromium-1223` and Chrome; server: `~/.cache/ms-playwright/chromium-1243`. Playwright's npm package is on the server only |
| The repo is `~/sitebox` on the server (`github.com/kyrin-labs/sitebox`, `main`) | Skills are edited there; the dev machine's `skills/` is a working copy |
| Site folders are gitignored except the two examples | A site is not a git artifact. Version it by keeping its `tools/` pipeline reproducible |

## Lifecycle at a glance

```
create files  →  POST /api/sites       (register; validates id, port, name)
              →  POST :id/start        (spawns node, VERIFIES the port listens)
              →  GET  :id/health       (HTTP reachability)
              →  GET  :id/logs         (captured stdout/stderr)
              →  POST :id/stop         (SIGTERM, then SIGKILL after 2.5s)
              →  POST :id/restart      (stop + start)
              →  DELETE :id            (stop, delete the folder, drop the entry)
              →  DELETE :id?keep=1     (drop the entry only; auto-detect adds it back)
```

## Port selection

Never guess a port. Check the API and the range table:

```bash
curl -s "http://localhost:4445/api/ports/check?port=4500"
# { "port": 4500, "used": false, "available": true }

curl -s http://localhost:4445/api/sites
```

| Range | Category |
|-------|----------|
| 4444 | Reserved |
| 4445 | Dashboard itself |
| 4450–4499 | Examples / tests |
| 4500–4599 | Tools |
| 4600–4699 | Publishing |
| 4700–4799 | Widgets |
| 4800–4899 | Experimental / auto-detected |

The API rejects duplicate ports assigned to other sites with HTTP 409, and rejects ports outside 1024–65535. `ports/check` answers "is something listening there right now" — useful but not sufficient: a port can be free now and taken after boot, so keep the config unique too.

## Register / update

```bash
curl -X POST http://localhost:4445/api/sites \
  -H 'Content-Type: application/json' \
  -d '{
    "id": "my-site",
    "name": "My Site",
    "description": "What it actually does",
    "icon": "globe",
    "iconColor": "#8B5E3C",
    "port": 4500,
    "category": "tools",
    "url": "http://localhost:4500",
    "path": "sites/my-site"
  }'
```

- `id` must be kebab-case: `^[a-z0-9]+(-[a-z0-9]+)*$`. This is validated (400).
- `name` and a valid `port` are required. `path` defaults to `sites/<id>`; `url` defaults to `http://localhost:<port>`.
- Updates are partial: POST the same `id` with only the fields to change. `created` is set automatically on first registration.
- Changing `port` or `path` on a running site requires a restart to take effect (`POST :id/restart`).

## Start = spawn + verify

```bash
curl -X POST http://localhost:4445/api/sites/my-site/start
```

The response is a contract, not a fire-and-forget:

```jsonc
{ "ok": true,  "message": "started and verified", "pid": 12345, "port": 4500, "verified": true }
{ "ok": false, "message": "process exited before it started listening (code=1)",
  "hint": "Port is already in use...", "logs": [{ "t": "...", "stream": "err", "text": "..." }] }
```

`ok:true` means the port was confirmed listening (checked by a real bind test, then a short settle). Failure modes, all with `hint` and recent `logs`:

- **site folder or manifest missing** — folder moved/deleted or `path` wrong (`_stale` on GET /api/sites).
- **port already in use before starting** — an orphan process from a previous dashboard run, or another app.
- **process exited (EADDRINUSE)** — same, but discovered during startup.
- **alive but port never listened within 6s** — the process ignored `PORT` or bound a different port than the manifest declares.

Always follow a start with:

```bash
curl -s http://localhost:4445/api/sites/my-site/health
# { "online": true, "status": 200 }
curl -s "http://localhost:4445/api/sites/my-site/logs?lines=50"
```

Never report "site is up" from `ok:true` alone — confirm `health.online` and that `curl http://localhost:4500/` returns 200.

A 200 only proves the file was served. If the page loads but looks broken, that is a content problem, not a lifecycle one: partially unstyled output almost always means an unclosed `}` in the site's `<style>` (every rule after it is discarded), and broken images usually mean a hotlinked third-party URL. Hand both to `sitebox-create` / `sitebox-design`; see `references/troubleshooting.md`.

## Logs

```bash
curl -s "http://localhost:4445/api/sites/my-site/logs?lines=200"
# { "id": "my-site", "running": true, "count": 42,
#   "lines": [ { "t": "2026-09-22T...", "stream": "out", "text": "Running at ..." } ] }

curl -X DELETE http://localhost:4445/api/sites/my-site/logs
```

Notes:

- Logs are captured only for processes **started via the dashboard API** — a site started by hand from a terminal has no captured output.
- Ring buffer: last 500 lines per site, cleared on `DELETE …/logs`, kept after the process exits (so you can read why it died).
- Interpret errors: the last `[err]` line is the cause; `EADDRINUSE` → port, `Cannot find module` → missing file, `SyntaxError` → code.

## Observability — health, crashes, restarts and doctor issues

`GET /api/sites` attaches a `_health` object to every site; `sitebox health [id]`
prints the same snapshot (exit `2` when any returned site is unhealthy):

```jsonc
{
  "state": "crashed",            // running | port_down | crashed | failed | stopped
  "healthy": false,
  "running": false,
  "port": 4601, "port_listening": false,
  "restart_count": 1, "last_restart_at": "2026-09-22T...",
  "last_error": { "at": "...", "message": "...", "source": "crash|stderr|start" },
  "crash": { "at": "...", "reason": "node process exited unexpectedly",
             "exit_code": 1, "signal": null, "hint": "..." },
  "last_check": { "at": "...", "ok": false, "kind": "static",
                  "failed": ["SB003: 1 image tag(s) missing width or height"] },
  "issues": [ { "code": "node_crashed", "severity": "error",
                "site": "my-site", "message": "...", "hint": "..." } ]
}
```

- Lifecycle events (`start`, `started`, `start_failed`, `stop`, `restart`,
  `crash`, `serve_failed`, `proxy_exited`, `check`) persist in
  `logs/<id>.events.jsonl`; `logs/<id>.jsonl` supplies the last stderr line.
- `node_crashed` carries the child exit code/signal; `port_not_listening` means
  the site is marked running but the port is closed; `port_occupied` means a
  stopped site's port is still bound (usually an orphan from an old dashboard
  run); `check_failed` carries the failed check ids and evidence.
- `GET /api/doctor` returns structured `issues` plus a `sites` health array;
  `GET /api/issues` is the flat issue list. `sitebox doctor` and the dashboard
  Doctor panel surface the same data. Restarting a site increments
  `restart_count`; `sitebox check`/`verify` record `last_check` for both CLI and
  dashboard readers.

## Stop / restart

```bash
curl -X POST http://localhost:4445/api/sites/my-site/stop
curl -X POST http://localhost:4445/api/sites/my-site/restart
```

Stop sends SIGTERM and escalates to SIGKILL if the process hasn't exited after ~2.5s. Restart waits briefly for the port to free before starting, so it's the right tool after config or code changes.

## Delete means delete

```bash
# Stop the site, delete sites/my-site/ and drop the entry — the whole site is gone
curl -X DELETE http://localhost:4445/api/sites/my-site

# Drop the entry but keep the files (auto-detect adds the site back, new port)
curl -X DELETE "http://localhost:4445/api/sites/my-site?keep=1"
```

- One `DELETE` is the real delete, and it is what the dashboard's trash button calls. A config-only
  delete is never the default: auto-detect scans `sites/` for manifests (and legacy `server.js` folders), so the site
  would return on the next request under a fresh port and the delete would look broken.
- The folder is removed only when the resolved path is inside `sites/`; anything else is refused with
  `400` and the entry stays. The process is stopped before the folder goes.
- `?purge=1` still purges (backwards compatible) and `?purge=0` behaves like `?keep=1`.

## Stale entries

`GET /api/sites` marks each entry:

- `_running` — a live process tracked by the dashboard.
- `_stale: true` — the folder or its `public/` is missing at `path`. The site can't start.
- `_logLines` — captured log lines available.

Stale usually means a folder was moved/renamed outside the dashboard. Fix the `path` (POST), or delete the entry — an ordinary `DELETE` also removes the folder, which is the cleanup you want when the files are truly gone. The dashboard shows a "stale" badge and disables Start/Open.

Auto-detect never removes entries — it only adds missing folders. The file is only rewritten when something is added; just browsing the dashboard does not modify it.

## Icons

The dashboard prefers a site's **real favicon** over its configured Lucide icon. Detection is
filesystem-based, so it works while the site is stopped, and it is runtime-only — it never rewrites
`sites.json`. It looks in the site's `public/`, in order:

1. the `<link rel="icon">` declared in `public/index.html` — local (relative or root-relative)
   href only; a query string is stripped, and `http(s):` or `data:` hrefs are ignored;
2. the conventional filenames `favicon.svg`, `favicon.png`, `favicon.ico`, `favicon.webp`,
   `icon.svg`, `icon.png`, `apple-touch-icon.png`.

When one is found, `GET /api/sites` adds `_favicon` (the URL to fetch it) and `_faviconSource`
(the file path, for display); the card shows the image and the edit form locks its icon and color
fields. Remove the favicon and the Lucide icon returns — the stored icon and iconColor values are
never touched. `GET /api/sites/:id/icon` serves the file (with ETag revalidation) and returns HTTP 404
when there is none.

With no favicon, the configured icon is used. Available Lucide-style icons in the dashboard: `globe` `book` `clock` `code` `camera` `gamepad` `music` `settings` `notebook` `notebook-pen` `database` `star`. Unknown names fall back to `globe` silently, so check the list. Source of truth: `dashboard/public/js/main.js` (`ICONS`).

## Site object fields

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `id` | string | yes | Unique kebab-case identifier |
| `name` | string | yes | Display name |
| `description` | string | no | One real line (no filler) |
| `icon` | string | no | Icon name (default `globe`) |
| `iconColor` | string | no | Hex color (default `#8b949e`) |
| `port` | number | yes | Unique, 1024–65535, within range table |
| `category` | string | no | Used for dashboard filtering |
| `url` | string | no | Full URL; defaults to `http://localhost:<port>` |
| `path` | string | no | Relative to SiteBox root; defaults to `sites/<id>` |
| `created` | string | no | ISO date, auto-set |

`GET /api/sites` also adds read-only `_running`, `_stale`, `_logLines`, and the favicon fields
`_favicon` / `_faviconSource` (see [Icons](#icons)); they are computed per request and are not
accepted by `POST /api/sites`.

## Never do this: commit `dashboard/data/sites.json`

- The file is **runtime state**. The dashboard rewrites it on add/edit/delete and auto-detect.
- The git copy must contain **only** `example-notes` and `example-clock`. Compare: `git show HEAD:dashboard/data/sites.json`.
- On a deployed server the file will differ from git — that is expected. Never commit those differences. A pre-commit hook (`.githooks/pre-commit`) blocks it; enable with `git config core.hooksPath .githooks`.
- To change sites, use the API, not hand edits to the committed file.

## API reference

| Method | Endpoint | Description |
|--------|----------|-------------|
| `GET` | `/api/sites` | List sites with `_running`, `_stale`, `_logLines`, `_health` |
| `POST` | `/api/sites` | Add or partially update a site (validated) |
| `DELETE` | `/api/sites/:id` | Delete a site: stop, delete the folder, drop the entry (`?keep=1` = entry only) |
| `POST` | `/api/sites/:id/start` | Start + verify port |
| `POST` | `/api/sites/:id/stop` | Stop process |
| `POST` | `/api/sites/:id/restart` | Stop + start |
| `GET` | `/api/sites/:id/health` | HTTP reachability plus aggregated health/state/issues |
| `GET` | `/api/sites/:id/icon` | Auto-detected favicon (404 when none) |
| `GET` | `/api/sites/:id/logs` | Captured output (`?lines=1..500`) |
| `DELETE` | `/api/sites/:id/logs` | Clear captured output |
| `GET` | `/api/ports/check` | Port availability (`?port=N`) |
| `GET` | `/api/doctor` | Config drift, per-site health and structured issues |
| `GET` | `/api/issues` | Flat current doctor/health issue list |

## Notes

- New folders in `sites/` with a `sitebox.toml` are auto-detected on the next API request and keep the port declared in the manifest. Legacy folders with only a `server.js` are also detected and get a port from 4800 upward.
- The `url` field stores `localhost`; the dashboard replaces the host for "Open" links.
- `siteboxd` restores the desired running set from `dashboard/data/running.json` on startup (every `start` adds, every `stop` removes; fresh installs start nothing). The dashboard itself restarts with `restart: unless-stopped` in `docker-compose.yml` — see [Keeping it alive](#keeping-it-alive--a-bare-node-process-will-die-silently).
- A site can be `online: true` and still be wrong. Health proves a file was served, not that it is the right file — a partial deploy serves 200 for the page and 404 for every image on it.
- Full failure playbook: `references/troubleshooting.md`.
- Build quality rules: `sitebox-create` (+ its performance reference) and `sitebox-design`.
- Proof that it works: `sitebox-verify`. Real content: `sitebox-data`.
