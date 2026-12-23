//! Canonical command and tool registry.
//!
//! The CLI is the reference surface for engine operations. MCP tools and
//! Studio tools are projected from this single table so a capability cannot be
//! added to one surface and silently forgotten on another. Long-running CLI
//! commands (`serve`, `dashboard`) are marked CLI-only with a reason; everything
//! else answers with a structured value through [`invoke_core`].

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;

use crate::checks::{self, CheckReport};
use crate::deploy;
use crate::manifest::Manifest;
use crate::observability::{self, Issue};
use crate::pipeline;
use crate::registry::{SiteConfig, REGISTRY_REL};
use crate::supervisor::{self, Supervisor};
use crate::util;

pub const ROOT_NOTE: &str = "SiteBox root (defaults to SITEBOX_ROOT or ~/sitebox)";

/// Engine operations shared by the CLI and MCP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoreOp {
    Import,
    Golden,
    Schema,
    List,
    Get,
    Check,
    Verify,
    Plan,
    Build,
    Serve,
    Up,
    Down,
    Restart,
    Logs,
    Deploy,
    Doctor,
    Health,
    New,
    PortsCheck,
    SelfTest,
    Dashboard,
}

/// Which implementation owns a registry entry. Core operations are executed
/// by [`invoke_core`]; Studio-only tools are dispatched by `studio::tools`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Handler {
    Core(CoreOp),
    Studio,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Surface {
    Cli,
    Mcp,
    Studio,
}

/// One argument in a tool's input schema, with per-surface visibility.
#[derive(Clone)]
pub struct Arg {
    pub name: &'static str,
    pub schema: Value,
    pub required: bool,
    pub cli: bool,
    pub mcp: bool,
    pub studio: bool,
}

impl Arg {
    fn new(name: &'static str, schema: Value) -> Self {
        Self {
            name,
            schema,
            required: false,
            cli: true,
            mcp: true,
            studio: true,
        }
    }
    pub fn required(mut self) -> Self {
        self.required = true;
        self
    }
    /// Present on CLI + MCP, implicit in a Studio conversation (the bound site).
    fn cli_mcp(mut self) -> Self {
        self.studio = false;
        self
    }
    /// Only present when an MCP tool takes the site id explicitly.
    fn mcp_only(mut self) -> Self {
        self.cli = false;
        self.studio = false;
        self
    }
}

fn a_str(name: &'static str, desc: &'static str) -> Arg {
    Arg::new(name, json!({"type": "string", "description": desc}))
}
fn a_int(name: &'static str, desc: &'static str) -> Arg {
    Arg::new(name, json!({"type": "integer", "description": desc}))
}
fn a_bool(name: &'static str, desc: &'static str) -> Arg {
    Arg::new(name, json!({"type": "boolean", "description": desc}))
}
fn a_arr_str(name: &'static str, desc: &'static str) -> Arg {
    Arg::new(
        name,
        json!({"type": "array", "items": {"type": "string"}, "description": desc}),
    )
}
fn a_arr_int(name: &'static str, desc: &'static str) -> Arg {
    Arg::new(
        name,
        json!({"type": "array", "items": {"type": "integer"}, "description": desc}),
    )
}
fn a_default(mut self_arg: Arg, v: Value) -> Arg {
    if let Some(o) = self_arg.schema.as_object_mut() {
        o.insert("default".into(), v);
    }
    self_arg
}

/// A canonical tool entry. `cli`, `mcp` and `studio` are the surface names; a
/// missing surface is intentional and, for core commands, carries a reason.
#[derive(Clone)]
pub struct ToolSpec {
    pub id: &'static str,
    pub description: &'static str,
    pub args: Vec<Arg>,
    pub handler: Handler,
    pub cli: Option<&'static str>,
    pub mcp: Option<&'static str>,
    pub studio: Option<&'static str>,
    /// Why a CLI command has no MCP tool (e.g. it blocks forever).
    pub cli_only: Option<&'static str>,
    /// Studio read-only seam (safe for bees).
    pub read_only: bool,
    /// Studio tool needs a bound site (MCP supplies `id`).
    pub studio_needs_site: bool,
}

impl ToolSpec {
    fn new(
        id: &'static str,
        description: &'static str,
        args: Vec<Arg>,
        handler: Handler,
    ) -> Self {
        Self {
            id,
            description,
            args,
            handler,
            cli: None,
            mcp: None,
            studio: None,
            cli_only: None,
            read_only: false,
            studio_needs_site: false,
        }
    }
    fn cli(mut self, name: &'static str) -> Self {
        self.cli = Some(name);
        self
    }
    fn mcp(mut self, name: &'static str) -> Self {
        self.mcp = Some(name);
        self
    }
    fn studio(mut self, name: &'static str) -> Self {
        self.studio = Some(name);
        self
    }
    fn cli_only(mut self, reason: &'static str) -> Self {
        self.cli_only = Some(reason);
        self
    }
    fn read_only(mut self) -> Self {
        self.read_only = true;
        self
    }
    fn needs_site(mut self) -> Self {
        self.studio_needs_site = true;
        self
    }

    pub fn params(&self, surface: Surface) -> Value {
        let mut props = serde_json::Map::new();
        let mut required = Vec::new();
        for arg in &self.args {
            let visible = match surface {
                Surface::Cli => arg.cli,
                Surface::Mcp => arg.mcp,
                Surface::Studio => arg.studio,
            };
            if !visible {
                continue;
            }
            props.insert(arg.name.to_string(), arg.schema.clone());
            if arg.required {
                required.push(Value::String(arg.name.to_string()));
            }
        }
        let mut out = serde_json::Map::new();
        out.insert("type".into(), json!("object"));
        out.insert("properties".into(), Value::Object(props));
        if surface == Surface::Mcp {
            out.insert("required".into(), Value::Array(required));
            out.insert("additionalProperties".into(), json!(false));
        } else if !required.is_empty() {
            out.insert("required".into(), Value::Array(required));
        }
        Value::Object(out)
    }
}

fn core(
    id: &'static str,
    description: &'static str,
    op: CoreOp,
    args: Vec<Arg>,
) -> ToolSpec {
    ToolSpec::new(id, description, args, Handler::Core(op))
}

fn studio(
    id: &'static str,
    description: &'static str,
    args: Vec<Arg>,
) -> ToolSpec {
    ToolSpec::new(id, description, args, Handler::Studio)
}

/// The one table every surface is derived from.
pub fn specs() -> Vec<ToolSpec> {
    let design_ids = crate::studio::design::axis_ids_json();
    vec![
        // ── core engine commands (CLI is canonical) ──────────────────────────
        core(
            "import",
            "Import the Node registry into manifests, without touching the source.",
            CoreOp::Import,
            vec![
                a_str("source", "Path to the source SiteBox root (with dashboard/data/sites.json)").required().cli_mcp(),
                a_str("work", "Working folder to write manifests and the registry into").required().cli_mcp(),
            ],
        )
        .cli("import")
        .mcp("sitebox_import"),
        core(
            "golden",
            "Snapshot hashes and sizes for the site set (P0 golden fixtures).",
            CoreOp::Golden,
            vec![
                a_str("source", "Path to the source SiteBox root").required().cli_mcp(),
                a_str("out", "Folder to write golden.json into").required().cli_mcp(),
                a_str("ids", "Comma-separated ids (default: every registered site)").cli_mcp(),
            ],
        )
        .cli("golden")
        .mcp("sitebox_golden"),
        core(
            "schema",
            "Print the JSON Schema of sitebox.toml.",
            CoreOp::Schema,
            vec![],
        )
        .cli("schema")
        .mcp("sitebox_schema")
        .studio("sitebox_schema"),
        core(
            "list",
            "List every registered site with its manifest status.",
            CoreOp::List,
            vec![],
        )
        .cli("list")
        .mcp("sitebox_list"),
        core(
            "get",
            "Read one site manifest as JSON.",
            CoreOp::Get,
            vec![a_str("id", "site id").required().cli_mcp()],
        )
        .cli("get")
        .mcp("sitebox_get"),
        core(
            "check",
            "Run the static check catalog (SB0xx) against one site.",
            CoreOp::Check,
            vec![
                a_str("id", "site id").required().cli_mcp(),
                a_bool("http", "Also run HTTP checks against the site's port.").cli_mcp(),
            ],
        )
        .cli("check")
        .mcp("sitebox_check")
        .studio("sitebox_check")
        .read_only(),
        core(
            "verify",
            "Run HTTP checks (SB1xx) against a running site, starting it if needed.",
            CoreOp::Verify,
            vec![
                a_str("id", "site id").required().cli_mcp(),
                a_default(a_bool("auto_start", "Start the site for the duration if needed."), json!(true)).cli_mcp(),
                a_str("url", "Check this base URL instead of the manifest port (e.g. a test listener)").cli_mcp(),
            ],
        )
        .cli("verify")
        .mcp("sitebox_verify")
        .studio("sitebox_verify")
        .read_only(),
        core(
            "plan",
            "Show the pipeline and which steps would run.",
            CoreOp::Plan,
            vec![a_str("id", "site id").required().cli_mcp()],
        )
        .cli("plan")
        .mcp("sitebox_plan"),
        core(
            "build",
            "Run the declared pipeline (fetch → build → assets → splice).",
            CoreOp::Build,
            vec![
                a_str("id", "site id").required().cli_mcp(),
                a_str("step", "Run only this pipeline step"),
                a_bool("force", "Rerun steps whose inputs look unchanged"),
            ],
        )
        .cli("build")
        .mcp("sitebox_build")
        .studio("sitebox_build")
        .needs_site(),
        core(
            "serve",
            "Serve one site's public folder.",
            CoreOp::Serve,
            vec![
                a_str("id", "site id").required(),
                a_int("port", "Port to listen on (default: the manifest port)"),
            ],
        )
        .cli("serve")
        .cli_only("blocking dev server; the CLI owns the process lifecycle"),
        core(
            "up",
            "Start a site (static served in-process; node spawned).",
            CoreOp::Up,
            vec![a_str("id", "site id").required().cli_mcp()],
        )
        .cli("up")
        .mcp("sitebox_up"),
        core(
            "down",
            "Stop a site.",
            CoreOp::Down,
            vec![a_str("id", "site id").required().cli_mcp()],
        )
        .cli("down")
        .mcp("sitebox_down"),
        core(
            "restart",
            "Restart a site.",
            CoreOp::Restart,
            vec![a_str("id", "site id").required().cli_mcp()],
        )
        .cli("restart")
        .mcp("sitebox_restart"),
        core(
            "logs",
            "Read the last N log lines of a site.",
            CoreOp::Logs,
            vec![
                a_str("id", "site id").required().cli_mcp(),
                a_default(a_int("lines", "Number of lines to return"), json!(50)).cli_mcp(),
            ],
        )
        .cli("logs")
        .mcp("sitebox_logs"),
        core(
            "deploy",
            "Mirror a site's public folder and verify hashes.",
            CoreOp::Deploy,
            vec![
                a_str("id", "site id").required().cli_mcp(),
                a_str("to", "Local folder or user@host:/path").required(),
                a_bool("dry_run", "Show changes without writing them"),
            ],
        )
        .cli("deploy")
        .mcp("sitebox_deploy")
        .studio("sitebox_deploy")
        .needs_site(),
        core(
            "doctor",
            "Report drift: registry ↔ folders ↔ manifests ↔ ports.",
            CoreOp::Doctor,
            vec![],
        )
        .cli("doctor")
        .mcp("sitebox_doctor")
        .studio("sitebox_doctor"),
        core(
            "health",
            "Per-site health snapshot: state, crash/restart reasons, last error, port, issues. Omit id for all sites.",
            CoreOp::Health,
            vec![a_str("id", "Site id (omit for all sites)")],
        )
        .cli("health")
        .mcp("sitebox_health"),
        core(
            "new",
            "Scaffold a new static site with a manifest and register it.",
            CoreOp::New,
            vec![
                a_str("id", "site id (kebab-case slug)").required().cli_mcp(),
                a_str("name", "display name (default: the id)").cli_mcp(),
                a_int("port", "port to assign (>= 1024)").required().cli_mcp(),
                a_default(a_str("description", "one-line description"), json!("")).cli_mcp(),
            ],
        )
        .cli("new")
        .mcp("sitebox_new"),
        core(
            "ports_check",
            "Check whether a port is free.",
            CoreOp::PortsCheck,
            vec![a_int("port", "port to check").required()],
        )
        .cli("ports check")
        .mcp("sitebox_ports_check")
        .studio("sitebox_ports_check"),
        core(
            "self_test",
            "Run the negative controls that prove the checks can fail.",
            CoreOp::SelfTest,
            vec![],
        )
        .cli("self-test")
        .mcp("sitebox_self_test"),
        core(
            "dashboard",
            "Run the Rust dashboard API + the existing UI.",
            CoreOp::Dashboard,
            vec![
                a_int("port", "dashboard port (default 4445)"),
                a_str("ui", "UI folder (default <root>/dashboard/public)"),
            ],
        )
        .cli("dashboard")
        .cli_only("long-running server; the CLI owns the process lifecycle"),

        // ── Studio tools (also projected into MCP where stateless) ───────────
        studio(
            "studio_grep",
            "Find a literal string across the site's source files in one call. Use this to answer 'where does this text live' or 'how many pages have it' instead of reading files one by one.",
            vec![
                a_str("id", "site id").required().mcp_only(),
                a_str("query", "literal text to find (at least 3 characters)").required(),
                a_str("glob", "optional file pattern, e.g. public/*.html"),
                a_bool("ignore_case", "case-insensitive search"),
                a_int("max", "max matches, default 40"),
            ],
        )
        .studio("sitebox_grep")
        .mcp("sitebox_grep")
        .read_only()
        .needs_site(),
        studio(
            "studio_create_site",
            "Create a new SiteBox site (folder, manifest, archetype starter scaffold, registry entry, a free port), start it, and bind this conversation to it. Requires a recorded design for this site id from sols_design; refuses a five-axis combination already used by another site unless the design record has repeat_reason. Only available before a site is bound.",
            vec![
                a_str("id", "slug: lowercase letters, digits and dashes").required(),
                a_str("name", "display name").required(),
                a_str("description", "one-line description"),
                a_int("port", "optional; a free port in 4500-4899 is chosen otherwise"),
            ],
        )
        .studio("sols_create_site"),
        studio(
            "studio_rename_site",
            "Rename the site everywhere SiteBox shows it: the dashboard card (registry) and the site manifest. Use whenever the operator asks to change the app or site name — editing only the page <title> is not a rename.",
            vec![
                a_str("name", "New display name").required(),
                a_str("description", "Optional new one-line description"),
            ],
        )
        .studio("sols_rename_site")
        .needs_site(),
        studio(
            "studio_youtube",
            "Read a real YouTube channel: title, avatar, subscriber count and the most recent videos (id, title, thumbnail, views, published). Use it before building any page about a channel, then download the thumbnails with sols_asset.",
            vec![
                a_str("channel", "handle or URL, e.g. 9arm, @9arm, https://www.youtube.com/@9arm").required(),
                a_int("limit", "videos to return, 1-12, default 8"),
            ],
        )
        .studio("sols_youtube")
        .mcp("sitebox_youtube"),
        studio(
            "studio_steam",
            "Read the real Steam store front (Thai region): top sellers, new releases and current specials, with game id, name, original/final price in baht, discount percent and header image URL. Use it instead of scraping the store pages, then download the images with sols_asset.",
            vec![a_int("limit", "items per category, 4-10, default 8")],
        )
        .studio("sols_steam")
        .mcp("sitebox_steam"),
        studio(
            "studio_search",
            "Search the web through the configured SearXNG instance. Use for facts outside the site (companies, places, people, prices, domains, news). Returns titles, URLs and snippets.",
            vec![
                a_str("query", "search query").required(),
                a_int("count", "1-10, default 5"),
                a_str("language", "ISO code such as th or en; omit for auto"),
            ],
        )
        .studio("sols_search")
        .mcp("sitebox_search"),
        studio(
            "studio_fetch",
            "Fetch one public http(s) page and return its readable text. Refuses private/local addresses. Use after a search when the snippet is not enough.",
            vec![
                a_str("url", "public http(s) URL").required(),
                a_int("max_chars", "500-20000, default 6000"),
                a_bool("render", "run the page in headless Chromium first (for JS apps)"),
            ],
        )
        .studio("sols_fetch")
        .mcp("sitebox_fetch"),
        studio(
            "studio_import",
            "Copy a file the operator dropped into `<root>/imports/` into this site (images, data, logos). Use `sitebox_ls` after to confirm. Cannot read anywhere else on the machine.",
            vec![
                a_str("from", "path under imports/, e.g. field-notes/photo.jpg").required(),
                a_str("to", "site-relative destination; default assets-raw/<file name>"),
            ],
        )
        .studio("sols_import")
        .needs_site(),
        studio(
            "studio_asset",
            "Download public photos (jpeg/png/webp/gif) into public/assets and return paths and pixel sizes. Pass one `url`, or `items` for a batch (up to 12). Only adds new files, never overwrites.",
            vec![
                a_str("url", "public image URL"),
                a_str("name", "file name without extension, e.g. feed-01"),
                Arg::new(
                    "items",
                    json!({
                        "type": "array",
                        "description": "batch form: [{url, name}]",
                        "items": {
                            "type": "object",
                            "properties": {
                                "url": {"type": "string"},
                                "name": {"type": "string"}
                            }
                        }
                    }),
                ),
            ],
        )
        .studio("sols_asset")
        .needs_site(),
        studio(
            "studio_probe",
            "Render pages at one or more widths and report layout numbers: elements wider than the viewport, clipped scroll containers, and text below 12px. Pass every route you changed in `routes` and desktop+mobile in `widths` (e.g. [375, 500, 1440]) — one call instead of one per page or width.",
            vec![
                a_str("id", "site id").required().mcp_only(),
                a_str("route", "one path on the site, default /"),
                a_arr_str("routes", "up to 6 paths, probed in parallel, e.g. [\"/\", \"/registry/\", \"/cases/a.html\"]"),
                a_int("width", "single width, default 375 (the headless browser minimum is 500), max 1440; kept for backward compatibility"),
                a_arr_int("widths", "up to 4 widths in one call, e.g. [375, 500, 1440]; overrides `width`"),
                a_int("height", "default 900"),
            ],
        )
        .studio("sitebox_probe")
        .mcp("sitebox_probe")
        .read_only()
        .needs_site(),
        studio(
            "studio_skills",
            "List the SiteBox skills bundled with you and the one-line rule for when each applies.",
            vec![],
        )
        .studio("sols_skills")
        .mcp("sitebox_skills"),
        studio(
            "studio_skill",
            "Read a bundled SiteBox skill before acting. The skill is the doctrine for that kind of work (design, data, create, verify, config, engine). Read it instead of guessing a workflow.",
            vec![
                a_str("name", "skill name, e.g. sitebox-design").required(),
                a_str("file", "optional markdown file inside the skill; default SKILL.md"),
            ],
        )
        .studio("sols_skill")
        .mcp("sitebox_skill"),
        studio(
            "studio_plan",
            "Show or update the operator-visible plan. Call it before the first action with 2-5 steps, then call it again as steps move between pending, doing and done.",
            vec![Arg::new(
                "steps",
                json!({
                    "type": "array",
                    "description": "2-5 plan steps; status is pending, doing or done",
                    "items": {
                        "type": "object",
                        "properties": {
                            "text": {"type": "string"},
                            "status": {"type": "string", "enum": ["pending", "doing", "done"]}
                        },
                        "required": ["text"]
                    }
                }),
            )
            .required()],
        )
        .studio("sols_plan"),
        studio(
            "studio_site_kind",
            "Report how this site is produced (hand-authored, generated by a pipeline/build script, or node-backed) and which files are safe to edit.",
            vec![a_str("id", "site id").required().mcp_only()],
        )
        .studio("sitebox_site_kind")
        .mcp("sitebox_site_kind")
        .needs_site(),
        studio(
            "studio_outline",
            "Map a site's files. With no path: list source files and the outline of the main HTML page. With a path: sections, style/script blocks, functions, CSS rules, data keys with line ranges.",
            vec![
                a_str("id", "site id").required().mcp_only(),
                a_str("path", "site-relative file path, e.g. public/index.html"),
            ],
        )
        .studio("sitebox_outline")
        .mcp("sitebox_outline")
        .read_only()
        .needs_site(),
        studio(
            "studio_read",
            "Read a line range of a site file. Returns numbered lines. Read the exact region before proposing a patch.",
            vec![
                a_str("id", "site id").required().mcp_only(),
                a_str("path", "site-relative file path").required(),
                a_int("from", "1-based first line (default 1)"),
                a_int("to", "last line, inclusive (default from+199, max 400 lines)"),
            ],
        )
        .studio("sitebox_read")
        .mcp("sitebox_read")
        .read_only()
        .needs_site(),
        studio(
            "studio_site_start",
            "Start the site this conversation is attached to. Use it when the site is stopped and you need a live page, HTTP checks or a screenshot, or when the user asks.",
            vec![],
        )
        .studio("sitebox_site_start")
        .needs_site(),
        studio(
            "studio_site_stop",
            "Stop the site this conversation is attached to. Only do this when the user asks: stopping a site takes it off the air until someone starts it again.",
            vec![],
        )
        .studio("sitebox_site_stop")
        .needs_site(),
        studio(
            "studio_site_restart",
            "Restart the site this conversation is attached to, picking up a change to server.js or a manifest.",
            vec![],
        )
        .studio("sitebox_site_restart")
        .needs_site(),
        studio(
            "studio_http",
            "Call a route on this site (localhost only) and return the status and body. Use it to test /api/ endpoints you just wrote — a 200 with the wrong JSON is still a bug.",
            vec![
                a_str("id", "site id").required().mcp_only(),
                a_str("method", "GET or POST, default GET"),
                a_str("path", "path on the site, e.g. /api/chat").required(),
                Arg::new("body", json!({"type": "object", "description": "JSON body for POST"})),
            ],
        )
        .studio("sitebox_http")
        .mcp("sitebox_http")
        .read_only()
        .needs_site(),
        studio(
            "studio_ls",
            "List files in the site (text and binary) with sizes. `sitebox_outline` only knows source files, so use this to see images under public/assets or anything else you or a tool wrote.",
            vec![
                a_str("id", "site id").required().mcp_only(),
                a_str("dir", "site-relative folder, default the whole site"),
                a_int("max", "default 200"),
            ],
        )
        .studio("sitebox_ls")
        .mcp("sitebox_ls")
        .read_only()
        .needs_site(),
        studio(
            "studio_shot",
            "Screenshot the running site with headless Chromium, if a browser is installed. When the configured model supports vision the PNG is attached to the result so you can look at it; otherwise the result carries a URL the operator can open and a note that vision is unavailable. Call desktop (1440) and mobile (500) in one round to critique a page.",
            vec![
                a_str("id", "site id").required().mcp_only(),
                a_int("width", "default 1440"),
                a_int("height", "default 900"),
                a_str("route", "path on the site, default /"),
            ],
        )
        .studio("sitebox_shot")
        .mcp("sitebox_shot")
        .read_only()
        .needs_site(),
        studio(
            "studio_new_page",
            "Create a new HTML page by copying the shell (head, design tokens, body markers, header/nav, footer) of an existing page in the same site, then filling it with the sections you supply. Use this instead of writing a whole page in one patch: the call carries only the content, and the page already matches the site's recorded design. Afterwards patch the details (classes, imagery).",
            vec![
                a_str("path", "new file path, e.g. public/cases/ubong-2531.html").required(),
                a_str("title", "page title and h1").required(),
                a_str("description", "meta description, one sentence"),
                a_str("template", "existing page to copy the shell from; default: index.html in the same folder, else public/index.html"),
                Arg::new("back", json!({
                    "type": "object",
                    "description": "optional link before the footer, e.g. {href: '../index.html', text: '← กลับสารบัญ'}",
                    "properties": {"href": {"type": "string"}, "text": {"type": "string"}}
                })),
                Arg::new("sections", json!({
                    "type": "array",
                    "description": "page content in order; each becomes a section with an h2",
                    "items": {
                        "type": "object",
                        "properties": {
                            "heading": {"type": "string"},
                            "body": {"type": "string", "description": "one paragraph of real copy"},
                            "items": {"type": "array", "items": {"type": "string"}, "description": "optional bullet list"}
                        },
                        "required": ["heading", "body"]
                    }
                }))
                .required(),
            ],
        )
        .studio("sitebox_new_page")
        .needs_site(),
        studio(
            "studio_propose_patch",
            "Propose exact-substring edits. Each `old` must occur exactly `count` times in its file or the server refuses. Pass `path/old/new` for one, or `patches` for up to 12 in one call. The server stages each patch in a copy, runs the static checks, and queues it for the operator (or applies it during site creation).",
            vec![
                a_str("path", "site-relative file path"),
                a_str("old", "exact existing text to replace, including indentation"),
                a_str("new", "replacement text"),
                a_int("count", "exact number of occurrences of `old` (default 1)"),
                a_str("reason", "one sentence: what this changes and why"),
                a_bool("create", "write a new file (send the whole content in `new`; no `old`)"),
                Arg::new("patches", json!({
                    "type": "array",
                    "description": "batch form: [{path, old, new, count?, reason}]",
                    "items": {
                        "type": "object",
                        "properties": {
                            "path": {"type": "string"},
                            "old": {"type": "string"},
                            "new": {"type": "string"},
                            "count": {"type": "integer"},
                            "reason": {"type": "string"},
                            "create": {"type": "boolean"}
                        },
                        "required": ["path", "new", "reason"]
                    }
                })),
            ],
        )
        .studio("sitebox_propose_patch")
        .needs_site(),
        studio(
            "studio_design_index",
            "Show the structured design catalog (one id per axis: archetype, palette, type_pair, layout, signature, with concrete tokens) and the combinations recent sites used. Call this before choosing a look. Pick one id per axis that no other site used together.",
            vec![],
        )
        .studio("sols_design_index")
        .mcp("sitebox_design_index"),
        studio(
            "studio_design",
            "Record the five structured design axes for a site in design.json. Required before sols_create_site. Values must be catalog ids (not free text); the same five-axis combination as another site is rejected unless repeat_reason is given because the operator's brief explicitly asks for a repeat. The recorded design is a gate: the site must keep its tokens and markers (SB040).",
            vec![
                a_str("site", "site id this design belongs to (use the id you will pass to sols_create_site)").required(),
                Arg::new("archetype", json!({"type": "string", "enum": design_ids["archetype"].clone(), "description": "archetype id from sols_design_index"})).required(),
                Arg::new("palette", json!({"type": "string", "enum": design_ids["palette"].clone(), "description": "palette id from sols_design_index"})).required(),
                Arg::new("type_pair", json!({"type": "string", "enum": design_ids["type_pair"].clone(), "description": "type_pair id from sols_design_index"})).required(),
                Arg::new("layout", json!({"type": "string", "enum": design_ids["layout"].clone(), "description": "layout id from sols_design_index"})).required(),
                Arg::new("signature", json!({"type": "string", "enum": design_ids["signature"].clone(), "description": "signature id from sols_design_index"})).required(),
                a_str("repeat_reason", "only when the operator's brief explicitly asks to repeat another site's look; explain the brief request"),
            ],
        )
        .studio("sols_design")
        .mcp("sitebox_design"),
        studio(
            "studio_bee",
            "Send worker bees (1-4) to do independent work in parallel, then get their reports. A bee reads, greps, searches and fetches; it cannot edit files, apply patches or restart the site, and it does not see this conversation. Use for big jobs: research across several sources, a multi-page build, a clone that needs structure plus copy plus facts. Before a site exists it can still research the web and the skills (no site files). After the reports come back, make the edits yourself.",
            vec![Arg::new(
                "tasks",
                json!({
                    "type": "array",
                    "description": "One self-contained assignment per bee. Max 4.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "title": {"type": "string", "description": "3-6 words, shown in the UI"},
                            "brief": {"type": "string", "description": "The full assignment: what to find or write, the shape of the answer, the language, and what counts as done. The bee cannot see this chat."},
                            "effort": {"type": "string", "enum": ["quick", "deep"], "description": "quick = 4 rounds / 8 calls for a mechanical sweep or a narrow audit; deep (default) = 8 rounds / 14 calls for research or design."}
                        },
                        "required": ["title", "brief"]
                    }
                }),
            )
            .required()],
        )
        .studio("sols_bee"),
        studio(
            "studio_board",
            "Read the scratchpad the bees wrote during this turn. Use it when a report is thin or when you want their raw findings without another swarm.",
            vec![],
        )
        .studio("sols_board"),
    ]
}

pub fn mcp_tools() -> Vec<Value> {
    specs()
        .into_iter()
        .filter_map(|spec| {
            let name = spec.mcp?;
            let desc = format!(
                "{} Root: {ROOT_NOTE}.",
                spec.description.trim_end_matches('.')
            );
            Some(json!({
                "name": name,
                "description": desc,
                "inputSchema": spec.params(Surface::Mcp),
            }))
        })
        .collect()
}

pub fn studio_definitions() -> Vec<Value> {
    specs()
        .into_iter()
        .filter_map(|spec| {
            let name = spec.studio?;
            Some(json!({
                "type": "function",
                "function": {
                    "name": name,
                    "description": spec.description,
                    "parameters": spec.params(Surface::Studio),
                }
            }))
        })
        .collect()
}

pub fn find_mcp(name: &str) -> Option<ToolSpec> {
    specs().into_iter().find(|s| s.mcp == Some(name))
}

pub fn find_studio(name: &str) -> Option<ToolSpec> {
    specs().into_iter().find(|s| s.studio == Some(name))
}

pub fn is_studio_read_only(name: &str) -> bool {
    find_studio(name).map(|s| s.read_only).unwrap_or(false)
}

pub fn studio_needs_site(name: &str) -> bool {
    find_studio(name).map(|s| s.studio_needs_site).unwrap_or(false)
}

pub fn cli_commands() -> Vec<&'static str> {
    specs().into_iter().filter_map(|s| s.cli).collect()
}

/// JSON Schema for `sitebox.toml`.
pub fn schema_value() -> Value {
    Manifest::json_schema()
}

pub fn ports_check_value(args: &Value) -> Value {
    let port = args.get("port").and_then(|v| v.as_u64()).unwrap_or(0) as u16;
    let used = util::port_bound(port);
    json!({"port": port, "used": used, "available": !used})
}

/// Shared HTTP client for the check catalog. No gzip on purpose: reqwest
/// strips Content-Encoding when it decompresses, which breaks SB104.
pub fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_gzip()
        .timeout(std::time::Duration::from_secs(4))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

pub async fn run_check(root: &Path, m: &Manifest, http: bool) -> Result<CheckReport> {
    let mut rep = checks::run_static(root, m)?;
    if http {
        let base = format!("http://127.0.0.1:{}", m.site.port);
        let h = checks::run_http(&base, &http_client()).await;
        rep.findings.extend(h.findings);
        rep.passed += h.passed;
        rep.failed += h.failed;
        rep.skipped += h.skipped;
    }
    observability::record_check(
        root,
        &m.site.id,
        if http { "static+http" } else { "static" },
        &rep,
    );
    Ok(rep)
}

pub async fn run_verify(
    root: &Path,
    sup: &Supervisor,
    m: &Manifest,
    auto_start: bool,
    url: Option<&str>,
) -> Result<CheckReport> {
    let started = if url.is_none() && auto_start && !util::port_bound(m.site.port) {
        Some(sup.start(m).await?)
    } else {
        None
    };
    let base = url
        .map(|u| u.to_string())
        .unwrap_or_else(|| format!("http://127.0.0.1:{}", m.site.port));
    let rep = checks::run_http(&base, &http_client()).await;
    observability::record_check(root, &m.site.id, "http", &rep);
    if let Some(s) = &started {
        if s.ok {
            sup.stop(&m.site.id).await.ok();
        }
    }
    Ok(rep)
}

pub fn read_log_file(root: &Path, id: &str) -> Result<Vec<Value>> {
    let path = root.join("logs").join(format!("{id}.jsonl"));
    if !path.is_file() {
        bail!("no logs at {}", path.display());
    }
    let body = std::fs::read_to_string(&path)?;
    Ok(body
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect())
}

pub fn core_import(source: &Path, work: &Path) -> Result<Value> {
    let mut cfg = SiteConfig::read(source).with_context(|| {
        format!("read {}", source.join(REGISTRY_REL).display())
    })?;
    std::fs::create_dir_all(work.join("dashboard/data"))?;
    std::fs::create_dir_all(work.join("sites"))?;

    let mut imported = Vec::new();
    for site in &mut cfg.sites {
        let abs = source.join(&site.path);
        let server = abs.join("server.js");
        let has_api = std::fs::read_to_string(&server)
            .map(|t| t.contains("/api/"))
            .unwrap_or(false);
        let mut m = Manifest::from_site(site);
        m.site.path = abs.to_string_lossy().to_string();
        m.site.serve = if has_api {
            "node".into()
        } else {
            "static".into()
        };
        let dir = work.join("sites").join(&site.id);
        std::fs::create_dir_all(&dir)?;
        m.save(&dir)?;
        imported.push(json!({
            "id": site.id, "serve": m.site.serve,
            "public_exists": m.public_dir(work).is_dir(),
            "has_server_js": server.is_file(),
        }));
        site.path = abs.to_string_lossy().to_string();
    }
    cfg.dashboard.name = cfg.dashboard.name.clone();
    cfg.write(work)?;

    Ok(json!({
        "source": source.display().to_string(),
        "work": work.display().to_string(),
        "sites": imported.len(),
        "static": imported.iter().filter(|s| s["serve"] == "static").count(),
        "node": imported.iter().filter(|s| s["serve"] == "node").count(),
        "details": imported,
    }))
}

pub fn core_golden(source: &Path, out: &Path, ids: Option<&str>) -> Result<Value> {
    let cfg = SiteConfig::read(source)?;
    let wanted: Option<Vec<&str>> = ids.map(|s| s.split(',').map(|x| x.trim()).collect());
    let mut rows = Vec::new();
    for site in &cfg.sites {
        if let Some(w) = &wanted {
            if !w.contains(&site.id.as_str()) {
                continue;
            }
        }
        let dir = source.join(&site.path);
        let public = dir.join("public");
        let mut files = 0usize;
        let mut bytes = 0u64;
        for e in walkdir::WalkDir::new(&public) {
            let Ok(e) = e else { continue };
            if e.file_type().is_file() {
                files += 1;
                bytes += e.metadata().map(|m| m.len()).unwrap_or(0);
            }
        }
        let index = public.join("index.html");
        let dims = dir.join("synd/dims.json");
        let data = dir.join(format!("synd/{}-data.json", site.id));
        rows.push(json!({
            "id": site.id,
            "port": site.port,
            "path": site.path,
            "files": files,
            "bytes": bytes,
            "index_sha256": if index.is_file() { util::sha256_file(&index).ok() } else { None },
            "dims_sha256": if dims.is_file() { util::sha256_file(&dims).ok() } else { None },
            "data_json": data.file_name().map(|n| n.to_string_lossy().to_string()),
            "data_sha256": if data.is_file() { util::sha256_file(&data).ok() } else { None },
        }));
    }
    std::fs::create_dir_all(out)?;
    let payload = json!({
        "captured_at": util::now_iso(),
        "source": source.display().to_string(),
        "sites": rows,
    });
    std::fs::write(
        out.join("golden.json"),
        serde_json::to_string_pretty(&payload)? + "\n",
    )?;
    Ok(payload)
}

pub async fn doctor(root: &Path, sup: &Supervisor) -> Value {
    doctor_with(root, sup, false).await
}

fn push_issue(
    problems: &mut Vec<String>,
    issues: &mut Vec<Issue>,
    per_site: &mut std::collections::HashMap<String, Vec<Issue>>,
    code: &str,
    site: Option<&str>,
    message: String,
    hint: Option<String>,
) {
    problems.push(message.clone());
    let mut issue = Issue::error(code, message);
    issue.hint = hint;
    if let Some(id) = site {
        issue.site = Some(id.to_string());
        per_site.entry(id.to_string()).or_default().push(issue);
    } else {
        issues.push(issue);
    }
}

fn push_unique_issue(issues: &mut Vec<Issue>, issue: Issue) {
    if !issues
        .iter()
        .any(|i| i.code == issue.code && i.site == issue.site && i.message == issue.message)
    {
        issues.push(issue);
    }
}

/// `authoritative` is true when the caller owns the live process map (the
/// dashboard); CLI/MCP callers set it false so a site started elsewhere is
/// inferred from its lifecycle log + bound port instead of looking stopped.
pub async fn doctor_with(root: &std::path::Path, sup: &Supervisor, authoritative: bool) -> Value {
    let mut problems: Vec<String> = Vec::new();
    let mut issues: Vec<Issue> = Vec::new();
    let mut per_site: std::collections::HashMap<String, Vec<Issue>> =
        std::collections::HashMap::new();
    let cfg = crate::registry::SiteConfig::read(root);
    let cfg = match cfg {
        Ok(c) => c,
        Err(e) => {
            return json!({"ok": false, "problems": [format!("registry unreadable: {e:#}")],
                          "issues": [Issue::error("registry_unreadable", format!("registry unreadable: {e:#}"))],
                          "running": [], "sites": []});
        }
    };
    let manifests = crate::registry::manifests(root).unwrap_or_default();
    let mut seen = std::collections::HashSet::new();
    for p in &manifests {
        let dir = p.parent().unwrap_or(p);
        match Manifest::load(dir) {
            Ok(m) => {
                seen.insert(m.site.id.clone());
                if !m.public_dir(root).is_dir() {
                    push_issue(
                        &mut problems,
                        &mut issues,
                        &mut per_site,
                        "public_missing",
                        Some(&m.site.id),
                        format!(
                            "{}: public dir missing ({})",
                            m.site.id,
                            m.public_dir(root).display()
                        ),
                        Some("create the public folder or fix public_dir".into()),
                    );
                }
                if let Some(reg) = cfg.find(&m.site.id) {
                    if reg.port != m.site.port {
                        push_issue(
                            &mut problems,
                            &mut issues,
                            &mut per_site,
                            "port_mismatch",
                            Some(&m.site.id),
                            format!(
                                "{}: port {} in manifest vs {} in sites.json",
                                m.site.id, m.site.port, reg.port
                            ),
                            Some("make the manifest and registry port agree".into()),
                        );
                    }
                } else {
                    push_issue(
                        &mut problems,
                        &mut issues,
                        &mut per_site,
                        "unregistered",
                        Some(&m.site.id),
                        format!(
                            "{}: manifest exists but site is not registered",
                            m.site.id
                        ),
                        Some("register the site with POST /api/sites".into()),
                    );
                }
            }
            Err(e) => {
                let site_id = dir
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                let site = if site_id.is_empty() {
                    None
                } else {
                    Some(site_id.as_str())
                };
                push_issue(
                    &mut problems,
                    &mut issues,
                    &mut per_site,
                    "manifest_invalid",
                    site,
                    format!("{}: {e:#}", p.display()),
                    Some("fix or remove sitebox.toml".into()),
                );
            }
        }
    }
    for s in &cfg.sites {
        if !seen.contains(&s.id) {
            // Legacy sites are supported: the registry entry plus server.js is
            // enough to start them. Not a problem, just worth knowing.
            let legacy = root.join(&s.path).join("server.js").is_file();
            if !legacy {
                push_issue(
                    &mut problems,
                    &mut issues,
                    &mut per_site,
                    "manifest_missing",
                    Some(&s.id),
                    format!(
                        "{}: registered but has no sitebox.toml or server.js",
                        s.id
                    ),
                    Some("create a manifest or remove the registry entry".into()),
                );
            }
        }
        if !root.join(&s.path).is_dir() {
            push_issue(
                &mut problems,
                &mut issues,
                &mut per_site,
                "folder_missing",
                Some(&s.id),
                format!("{}: folder missing ({})", s.id, s.path),
                Some("restore the folder or update/delete the entry".into()),
            );
        }
    }

    let mut running_ids: Vec<String> = Vec::new();
    let mut sites_out: Vec<Value> = Vec::new();
    // Registered sites first, in registry order.
    for s in &cfg.sites {
        let port = Manifest::load(&root.join(&s.path))
            .map(|m| m.site.port)
            .unwrap_or(s.port);
        let live = sup.is_running(&s.id).await;
        let running = live || (!authoritative && observability::appears_running(root, &s.id, port));
        let structural = per_site.remove(&s.id).unwrap_or_default();
        let h = observability::evaluate(root, &s.id, port, running, None, structural);
        for issue in &h.issues {
            push_unique_issue(&mut issues, issue.clone());
            if !problems.contains(&issue.message) && issue.site.is_some() {
                problems.push(format!(
                    "{}: {}",
                    issue.site.as_deref().unwrap_or(""),
                    issue.message
                ));
            }
        }
        if running {
            running_ids.push(s.id.clone());
        }
        sites_out.push(serde_json::to_value(&h).unwrap_or_default());
    }
    // Manifest-only sites that are not registered yet.
    let mut unregistered: Vec<(String, u16)> = Vec::new();
    for p in &manifests {
        let dir = p.parent().unwrap_or(p);
        if let Ok(m) = Manifest::load(dir) {
            if cfg.find(&m.site.id).is_none() {
                unregistered.push((m.site.id.clone(), m.site.port));
            }
        }
    }
    for (id, port) in unregistered {
        let live = sup.is_running(&id).await;
        let running = live || (!authoritative && observability::appears_running(root, &id, port));
        let structural = per_site.remove(&id).unwrap_or_default();
        let h = observability::evaluate(root, &id, port, running, None, structural);
        for issue in &h.issues {
            push_unique_issue(&mut issues, issue.clone());
            if !problems.contains(&issue.message) && issue.site.is_some() {
                problems.push(format!(
                    "{}: {}",
                    issue.site.as_deref().unwrap_or(""),
                    issue.message
                ));
            }
        }
        if running {
            running_ids.push(id.clone());
        }
        sites_out.push(serde_json::to_value(&h).unwrap_or_default());
    }
    // Config issues for folders that did not match a registered or loaded
    // manifest (e.g. an unparseable sitebox.toml) still belong in the report.
    for (_, remaining) in per_site {
        for issue in remaining {
            push_unique_issue(&mut issues, issue);
        }
    }
    json!({
        "ok": issues.is_empty(),
        "root": root.display().to_string(),
        "registered": cfg.sites.len(),
        "manifests": manifests.len(),
        "running": running_ids,
        "problems": problems,
        "issues": issues,
        "sites": sites_out,
    })
}

pub async fn health_report(
    root: &Path,
    sup: &Supervisor,
    only: Option<&str>,
) -> Result<Value> {
    let cfg = SiteConfig::read(root).ok();
    let mut wanted: Vec<(String, u16)> = Vec::new();
    if let Some(id) = only {
        let m = supervisor::load_manifest(root, id)?;
        wanted.push((m.site.id, m.site.port));
    } else {
        if let Some(c) = &cfg {
            for s in &c.sites {
                wanted.push((s.id.clone(), s.port));
            }
        }
        for p in crate::registry::manifests(root)? {
            let dir = p.parent().unwrap_or(&p);
            if let Ok(m) = Manifest::load(dir) {
                if !wanted.iter().any(|(id, _)| id == &m.site.id) {
                    wanted.push((m.site.id, m.site.port));
                }
            }
        }
    }

    let mut out = Vec::new();
    for (id, port) in wanted {
        let running = sup.is_running(&id).await
            || observability::appears_running(root, &id, port);
        let mut structural = Vec::new();
        match supervisor::load_manifest(root, &id) {
            Ok(m) => {
                let public = m.public_dir(root);
                if !public.is_dir() {
                    structural.push(
                        Issue::error(
                            "public_missing",
                            format!("{id}: public dir missing ({})", public.display()),
                        )
                        .site(&id)
                        .hint(Some("create the public folder or fix public_dir".into())),
                    );
                }
            }
            Err(_) => {
                if !root.join("sites").join(&id).is_dir() {
                    structural.push(
                        Issue::error("folder_missing", format!("{id}: site folder missing"))
                            .site(&id),
                    );
                }
            }
        }
        out.push(observability::evaluate(root, &id, port, running, None, structural));
    }

    if let Some(id) = only {
        let h = out
            .into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("site {id} not found"))?;
        Ok(serde_json::to_value(h)?)
    } else {
        let sites: Vec<Value> = out
            .iter()
            .map(|h| serde_json::to_value(h).unwrap_or_default())
            .collect();
        Ok(json!({
            "root": root.display().to_string(),
            "count": sites.len(),
            "sites": sites,
        }))
    }
}

fn str_arg<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    args.get(key)
        .and_then(|v| v.as_str())
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("`{key}` is required"))
}

fn need_manifest(root: &Path, args: &Value) -> Result<Manifest> {
    let id = str_arg(args, "id")?;
    supervisor::load_manifest(root, id)
}

/// Execute a core command from its canonical arguments. Both `sitebox-mcp` and
/// the CLI route through these same handlers.
pub async fn invoke_core(
    root: &Path,
    sup: &Arc<Supervisor>,
    op: CoreOp,
    args: &Value,
) -> Result<Value> {
    match op {
        CoreOp::Import => {
            let source = str_arg(args, "source")?;
            let work = str_arg(args, "work")?;
            core_import(Path::new(source), Path::new(work))
        }
        CoreOp::Golden => {
            let source = str_arg(args, "source")?;
            let out = str_arg(args, "out")?;
            let ids = args.get("ids").and_then(|v| v.as_str());
            core_golden(Path::new(source), Path::new(out), ids)
        }
        CoreOp::Schema => Ok(schema_value()),
        CoreOp::List => {
            let mut out = Vec::new();
            for p in crate::registry::manifests(root)? {
                let site_dir = p.parent().unwrap_or(&p);
                match Manifest::load(site_dir) {
                    Ok(m) => {
                        let running = sup.is_running(&m.site.id).await
                            || observability::appears_running(root, &m.site.id, m.site.port);
                        let health = observability::evaluate(
                            root,
                            &m.site.id,
                            m.site.port,
                            running,
                            None,
                            vec![],
                        );
                        out.push(json!({
                            "id": m.site.id,
                            "name": m.site.name,
                            "port": m.site.port,
                            "serve": m.site.serve,
                            "path": m.site.path,
                            "public": m.public_dir(root).display().to_string(),
                            "public_exists": m.public_dir(root).is_dir(),
                            "manifest": true,
                            "running": running,
                            "pipeline_steps": m.pipeline.len(),
                            "state": health.state,
                            "healthy": health.healthy,
                            "issues": health.issues,
                            "health": health,
                        }));
                    }
                    Err(e) => out.push(json!({
                        "manifest": false,
                        "file": p.display().to_string(),
                        "error": format!("{e:#}"),
                    })),
                }
            }
            Ok(json!({
                "root": root.display().to_string(),
                "sites": out,
                "count": out.len(),
            }))
        }
        CoreOp::Get => Ok(serde_json::to_value(need_manifest(root, args)?)?),
        CoreOp::Check => {
            let m = need_manifest(root, args)?;
            let http = args.get("http").and_then(|v| v.as_bool()).unwrap_or(false);
            Ok(serde_json::to_value(run_check(root, &m, http).await?)?)
        }
        CoreOp::Verify => {
            let m = need_manifest(root, args)?;
            let auto = args
                .get("auto_start")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let url = args.get("url").and_then(|v| v.as_str());
            Ok(serde_json::to_value(run_verify(root, sup, &m, auto, url).await?)?)
        }
        CoreOp::Plan => {
            let m = need_manifest(root, args)?;
            Ok(serde_json::to_value(pipeline::plan(&m, root)?)?)
        }
        CoreOp::Build => {
            let m = need_manifest(root, args)?;
            let force = args.get("force").and_then(|v| v.as_bool()).unwrap_or(false);
            let step = args.get("step").and_then(|v| v.as_str());
            Ok(serde_json::to_value(pipeline::apply(
                &m, root, force, step,
            )?)?)
        }
        CoreOp::Serve => bail!("`serve` is a long-running CLI command and is not available as a tool"),
        CoreOp::Up => {
            let m = need_manifest(root, args)?;
            Ok(serde_json::to_value(sup.start(&m).await?)?)
        }
        CoreOp::Down => {
            let id = str_arg(args, "id")?;
            sup.stop(id).await?;
            Ok(json!({"ok": true, "id": id, "message": "stopped"}))
        }
        CoreOp::Restart => {
            let m = need_manifest(root, args)?;
            Ok(serde_json::to_value(sup.restart(&m).await?)?)
        }
        CoreOp::Logs => {
            let id = str_arg(args, "id")?;
            let n = args.get("lines").and_then(|v| v.as_u64()).unwrap_or(50) as usize;
            let n = n.min(500);
            let all: Vec<Value> = match read_log_file(root, id) {
                Ok(v) => v,
                Err(_) => serde_json::to_value(sup.logs(id, n).await)?
                    .as_array()
                    .cloned()
                    .unwrap_or_default(),
            };
            let take: Vec<Value> = all.iter().rev().take(n).rev().cloned().collect();
            Ok(json!({ "id": id, "lines": take }))
        }
        CoreOp::Deploy => {
            let m = need_manifest(root, args)?;
            let to = str_arg(args, "to")?;
            let dry = args.get("dry_run").and_then(|v| v.as_bool()).unwrap_or(false);
            let src = m.public_dir(root);
            let rep = if to.contains(':') {
                deploy::deploy_ssh(&src, to, dry)?
            } else {
                deploy::deploy_local(&src, Path::new(to), dry)?
            };
            Ok(serde_json::to_value(rep)?)
        }
        CoreOp::Doctor => Ok(doctor_with(root, sup, false).await),
        CoreOp::Health => {
            let id = args
                .get("id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|v| !v.is_empty());
            health_report(root, sup, id).await
        }
        CoreOp::New => {
            let id = str_arg(args, "id")?;
            let name = args
                .get("name")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(id);
            let port = args.get("port").and_then(|v| v.as_u64()).unwrap_or(0) as u16;
            let desc = args.get("description").and_then(|v| v.as_str()).unwrap_or("");
            let dir = pipeline::scaffold(root, id, name, port, desc)?;
            Ok(json!({"ok": true, "id": id, "dir": dir.display().to_string()}))
        }
        CoreOp::PortsCheck => Ok(ports_check_value(args)),
        CoreOp::SelfTest => Ok(serde_json::to_value(checks::self_test())?),
        CoreOp::Dashboard => bail!("`dashboard` is a long-running CLI command and is not available as a tool"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn registry_names_are_unique_per_surface() {
        for (label, field) in [
            ("cli", (|s: &ToolSpec| s.cli) as fn(&ToolSpec) -> Option<&'static str>),
            ("mcp", (|s: &ToolSpec| s.mcp) as fn(&ToolSpec) -> Option<&'static str>),
            ("studio", (|s: &ToolSpec| s.studio) as fn(&ToolSpec) -> Option<&'static str>),
        ] {
            let mut seen = BTreeSet::new();
            for spec in specs() {
                if let Some(name) = field(&spec) {
                    assert!(seen.insert(name), "duplicate {label} name `{name}` in registry");
                }
            }
        }
    }

    #[test]
    fn cli_commands_are_explicitly_mapped_or_cli_only() {
        for spec in specs().into_iter().filter(|s| s.cli.is_some()) {
            assert!(
                spec.mcp.is_some() || spec.cli_only.is_some(),
                "CLI command `{}` has no MCP mapping and no CLI-only reason",
                spec.id
            );
        }
    }

    #[test]
    fn mcp_tools_derive_from_registry_and_close_core_gaps() {
        let tools = mcp_tools();
        let names: BTreeSet<String> = tools
            .iter()
            .filter_map(|t| t["name"].as_str().map(str::to_string))
            .collect();
        let expected: BTreeSet<String> = specs()
            .into_iter()
            .filter_map(|s| s.mcp.map(str::to_string))
            .collect();
        assert_eq!(names, expected);
        for required in [
            "sitebox_import",
            "sitebox_golden",
            "sitebox_schema",
            "sitebox_health",
            "sitebox_outline",
            "sitebox_read",
            "sitebox_grep",
            "sitebox_ls",
            "sitebox_http",
            "sitebox_probe",
            "sitebox_shot",
            "sitebox_design_index",
            "sitebox_design",
            "sitebox_skills",
            "sitebox_skill",
            "sitebox_search",
            "sitebox_fetch",
        ] {
            assert!(names.contains(required), "MCP surface is missing `{required}`");
        }
        // Schema properties/required mirror the canonical args for the surface.
        for tool in &tools {
            let name = tool["name"].as_str().unwrap();
            let spec = find_mcp(name).unwrap();
            assert_eq!(tool["inputSchema"], spec.params(Surface::Mcp), "schema drift for {name}");
        }
    }

    #[test]
    fn studio_definitions_derive_from_registry_and_include_engine_capabilities() {
        let defs = studio_definitions();
        let names: BTreeSet<String> = defs
            .iter()
            .filter_map(|t| t["function"]["name"].as_str().map(str::to_string))
            .collect();
        let expected: BTreeSet<String> = specs()
            .into_iter()
            .filter_map(|s| s.studio.map(str::to_string))
            .collect();
        assert_eq!(names, expected);
        for required in [
            "sitebox_deploy",
            "sitebox_doctor",
            "sitebox_ports_check",
            "sitebox_schema",
            "sitebox_probe",
            "sitebox_shot",
            "sols_design",
        ] {
            assert!(names.contains(required), "Studio surface is missing `{required}`");
        }
        for def in &defs {
            let name = def["function"]["name"].as_str().unwrap();
            let spec = find_studio(name).unwrap();
            assert_eq!(
                def["function"]["parameters"],
                spec.params(Surface::Studio),
                "schema drift for {name}"
            );
        }
    }

    #[test]
    fn core_specs_have_executable_handlers() {
        let mut ops = BTreeSet::new();
        for spec in specs() {
            if let Handler::Core(op) = spec.handler {
                assert!(ops.insert(format!("{op:?}")), "duplicate core op {op:?}");
            } else {
                assert!(spec.studio.is_some(), "Studio handler `{}` has no studio name", spec.id);
            }
        }
        let expected_cli_ops = [
            CoreOp::Import,
            CoreOp::Golden,
            CoreOp::Schema,
            CoreOp::List,
            CoreOp::Get,
            CoreOp::Check,
            CoreOp::Verify,
            CoreOp::Plan,
            CoreOp::Build,
            CoreOp::Serve,
            CoreOp::Up,
            CoreOp::Down,
            CoreOp::Restart,
            CoreOp::Logs,
            CoreOp::Deploy,
            CoreOp::Doctor,
            CoreOp::Health,
            CoreOp::New,
            CoreOp::PortsCheck,
            CoreOp::SelfTest,
            CoreOp::Dashboard,
        ];
        for op in expected_cli_ops {
            assert!(ops.contains(&format!("{op:?}")), "missing core op {op:?}");
        }
    }

    #[test]
    fn studio_read_only_seam_is_preserved() {
        let read_only: BTreeSet<&str> = specs()
            .into_iter()
            .filter(|s| s.read_only)
            .filter_map(|s| s.studio)
            .collect();
        assert_eq!(
            read_only,
            BTreeSet::from([
                "sitebox_read",
                "sitebox_grep",
                "sitebox_ls",
                "sitebox_outline",
                "sitebox_check",
                "sitebox_verify",
                "sitebox_http",
                "sitebox_probe",
                "sitebox_shot",
            ])
        );
        assert!(is_studio_read_only("sitebox_check"));
        assert!(!is_studio_read_only("sitebox_deploy"));
    }

    #[test]
    fn schema_and_ports_helpers_work_without_a_root() {
        let schema = schema_value();
        assert_eq!(schema["title"], "sitebox.toml");
        let port = 1u16; // port 1 is almost certainly free, but either way the shape matters
        let out = ports_check_value(&json!({"port": port}));
        assert_eq!(out["port"], port);
        assert_eq!(out["used"], out["available"] == json!(false));
    }

    #[tokio::test]
    async fn doctor_reports_unreadable_registry() {
        let root = std::env::temp_dir().join(format!("sbx-tool-registry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let sup = Arc::new(Supervisor::new(root.clone()));
        let v = doctor(&root, &sup).await;
        assert_eq!(v["ok"], false);
        assert!(v["problems"][0].as_str().unwrap().contains("registry unreadable"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn studio_engine_capabilities_dispatch() {
        let root = std::env::temp_dir().join(format!("sbx-studio-caps-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let site_dir = root.join("sites/demo");
        std::fs::create_dir_all(site_dir.join("public")).unwrap();
        std::fs::create_dir_all(root.join("dashboard/data")).unwrap();
        std::fs::write(
            root.join("dashboard/data/sites.json"),
            r#"{"dashboard":{"name":"test"},"sites":[{"id":"demo","name":"Demo","port":4598,"path":"sites/demo","url":"http://localhost:4598"}]}"#,
        )
        .unwrap();
        std::fs::write(
            site_dir.join("sitebox.toml"),
            r#"schema = 1

[site]
id = "demo"
name = "Demo"
port = 4598
path = "sites/demo"
"#,
        )
        .unwrap();
        std::fs::write(site_dir.join("public/index.html"), "<h1>Demo</h1>").unwrap();

        let sup = Arc::new(Supervisor::new(root.clone()));
        let st = crate::studio::StudioState::new(root.clone(), sup.clone(), reqwest::Client::new());
        let site = crate::studio::site_ref(&root, "demo").unwrap();

        let schema = crate::studio::tools::shared_tool(&st, "t", None, "sitebox_schema", &json!({}))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(schema["ok"], true);
        assert_eq!(schema["schema"]["title"], "sitebox.toml");

        let ports = crate::studio::tools::shared_tool(
            &st,
            "t",
            None,
            "sitebox_ports_check",
            &json!({"port": 4598}),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(ports["port"], 4598);
        assert_eq!(ports["available"], ports["used"] == json!(false));

        let doc = crate::studio::tools::shared_tool(&st, "t", None, "sitebox_doctor", &json!({}))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(doc["registered"], 1);

        let dst = root.join("deploy-out");
        let dep = crate::studio::tools::execute(
            &st,
            &site,
            "t",
            "sitebox_deploy",
            &json!({"to": dst, "dry_run": true}),
            false,
        )
        .await
        .unwrap();
        assert_eq!(dep["dry_run"], true);
        assert!(dep["files"].as_u64().unwrap() >= 1);

        let outline = crate::studio::tools::execute_stateless(
            &st,
            "sitebox_outline",
            &json!({"id": "demo"}),
        )
        .await
        .unwrap();
        assert_eq!(outline["ok"], true);

        let skills =
            crate::studio::tools::execute_stateless(&st, "sols_skills", &json!({})).await.unwrap();
        assert_eq!(skills["ok"], true);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cli_only_commands_have_reasons() {
        let mut cli_only = BTreeSet::new();
        for spec in specs() {
            if spec.cli.is_some() && spec.mcp.is_none() {
                assert!(spec.cli_only.is_some(), "missing reason for {}", spec.id);
                cli_only.insert(spec.cli.unwrap());
            }
        }
        assert_eq!(cli_only, BTreeSet::from(["dashboard", "serve"]));
    }
}
