# Studio (Sols) — the editing agent that actually ships

This path used to hold a design-only proposal for a separate **pi RPC**
subprocess. That design was never implemented; it is archived under
[`../archive/native-agent/`](../archive/native-agent/) for history only.

The real editing agent is **Sols**, built into the Rust engine as
`engine/src/studio/` and served in-process by `siteboxd` on port 4445. For the
current architecture and operator docs, read:

- [`../ARCHITECTURE.md`](../ARCHITECTURE.md#studio-sols) — Studio module map and turn lifecycle
- [`../../README.md`](../../README.md#sols--the-editing-agent) — tools, limits, API and safety model
- [`../../README.th.md`](../../README.th.md#sols-เอเจนต์ที่แก้เว็บให้) — Thai version
- [`../../engine/src/studio/`](../../engine/src/studio/) — source of truth

## What differs from the archived design

| Archived proposal | Current implementation |
|---|---|
| `dashboard/server.js` handled HTTP and spawned `pi --mode rpc` | `engine/src/dashboard.rs` (axum) owns HTTP; `engine/src/studio/` is Rust code inside the same process — no child agent process |
| `dashboard/data/agent.json` + `dashboard/data/pi-agent/` | `dashboard/data/studio/settings.json` (0600; API key write-only) plus `threads/`, `patches/`, `snapshots/`, `shots/`, `stage/`, `uploads/`, `design.json`, `vision.json`, `audit.jsonl` and `sid` |
| `/api/agent/*` settings/chat/events/sessions routes | `/api/studio/*`: `status`, `config`, `threads`, `chat`, `abort`, `events`, `uploads`, `outline`, `history`, `undo`, `patches/:id/apply`, `shots` (see the README table) |
| `node:22-bookworm-slim` + pinned pi binary | `node:22-alpine` runtime (Node only for sites declaring `serve = "node"`); the agent is compiled into the engine binary |
| Model edits through pi's bash/read/write tools | The model has no shell or filesystem tools. It proposes anchored patches; the engine stages them, runs checks, snapshots before apply and rolls back introduced failures |

The model endpoint/model/key are configured in Studio settings or through
`AI_BASE_URL`, `AI_MODEL`, `AI_API_KEY` (see `.env.example`). Skills under
`skills/` are embedded at build time and read by Sols on demand.
