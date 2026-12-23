//! Studio — an editing agent that lives in the dashboard.
//!
//! Three invariants hold this module together:
//!
//! 1. **The model cannot write a file.** It has one mutating verb,
//!    `studio_propose_patch`, and that only queues a patch for a human to apply.
//! 2. **Every apply is reversible.** A snapshot is taken before the first byte
//!    is written, and a failing check restores it automatically.
//! 3. **Every path is resolved against exactly one site folder.** There is no
//!    tool that accepts a root-relative or absolute path.

pub mod agent;
pub mod b64;
pub mod turn;
pub mod vision;
pub mod apply;
pub mod bee;
pub mod config;
pub mod design;
pub mod lang;
pub mod llm;
pub mod outline;
pub mod patch;
pub mod shot;
pub mod skills;
pub mod snapshot;
pub mod stage;
pub mod store;
pub mod tools;

use anyhow::{bail, Context, Result};
use futures_util::FutureExt;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::{broadcast, Mutex};

use crate::manifest::Manifest;
use crate::supervisor::Supervisor;
use crate::util;

static SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Clone)]
pub struct StudioState {
    pub root: PathBuf,
    pub data: PathBuf,
    pub sup: Arc<Supervisor>,
    pub client: reqwest::Client,
    /// HTTP checks need a client that does not decompress on our behalf: with
    /// gzip enabled, reqwest strips `Content-Encoding` and SB104 fails on a
    /// correctly compressed response.
    pub check_client: reqwest::Client,
    /// Per-process session id: the cookie the dashboard hands its own browser.
    pub sid: String,
    /// Optional fixed token for non-browser clients (`STUDIO_TOKEN`).
    pub token: Option<String>,
    /// One turn per site. Two concurrent edits on one folder is how work is lost.
    pub busy: Arc<Mutex<HashSet<String>>>,
    pub turns: Arc<Mutex<HashMap<String, tokio::task::JoinHandle<()>>>>,
    /// Turn start times per site, for the hourly rate limit.
    pub turn_log: Arc<Mutex<HashMap<String, Vec<std::time::Instant>>>>,
    /// Recently seen client nonces, so a double submit cannot open two turns.
    pub nonces: Arc<Mutex<HashMap<String, std::time::Instant>>>,
    /// "thread:path" → reads this turn. A model that re-reads one 60 KB file a
    /// dozen times burns the budget without learning anything new.
    pub reads: Arc<Mutex<HashMap<String, u32>>>,
    /// "thread" → notes the bees of one turn left for each other. Cleared when
    /// the turn starts: the board is a scratchpad for one job, not memory.
    pub board: Arc<Mutex<HashMap<String, Vec<bee::Note>>>>,
    pub events: broadcast::Sender<Value>,
}

impl StudioState {
    pub fn new(root: PathBuf, sup: Arc<Supervisor>, client: reqwest::Client) -> Self {
        let data = dir(&root);
        let _ = ensure_dir(&data);
        for sub in ["threads", "patches", "snapshots/blobs", "shots", "stage"] {
            let _ = ensure_dir(&data.join(sub));
        }
        let seed = format!(
            "{}:{}:{}",
            util::now_iso(),
            std::process::id(),
            SEQ.fetch_add(1, Ordering::SeqCst)
        );
        // The session id outlives the process: the cookie is what lets the
        // launcher on a site page reach the dashboard, and regenerating it on
        // every restart quietly logged the operator out of both.
        let sid_file = data.join("sid");
        let sid = match std::fs::read_to_string(&sid_file) {
            Ok(v) if v.trim().len() >= 16 => v.trim().to_string(),
            _ => {
                let fresh = util::sha256_bytes(seed.as_bytes())[..32].to_string();
                let _ = ensure_dir(&data);
                let _ = atomic_write(&sid_file, fresh.as_bytes());
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ =
                        std::fs::set_permissions(&sid_file, std::fs::Permissions::from_mode(0o600));
                }
                fresh
            }
        };
        let token = std::env::var("STUDIO_TOKEN")
            .ok()
            .filter(|t| !t.trim().is_empty());
        let (events, _) = broadcast::channel(1024);
        let check_client = reqwest::Client::builder()
            .no_gzip()
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            root,
            data,
            sup,
            client,
            check_client,
            sid,
            token,
            busy: Default::default(),
            turns: Default::default(),
            turn_log: Default::default(),
            reads: Default::default(),
            board: Default::default(),
            nonces: Default::default(),
            events,
        }
    }
}

pub fn dir(root: &Path) -> PathBuf {
    root.join("dashboard/data/studio")
}

pub fn ensure_dir(p: &Path) -> Result<()> {
    std::fs::create_dir_all(p).with_context(|| format!("create {}", p.display()))
}

/// Write through a temp file + rename so a crash cannot leave half a patch on disk.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        ensure_dir(parent)?;
    }
    let tmp = path.with_extension(format!(
        "{}.tmp.{}",
        path.extension().and_then(|e| e.to_str()).unwrap_or(""),
        std::process::id()
    ));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

pub fn new_id(prefix: &str) -> String {
    let seed = format!(
        "{}:{}:{}",
        util::now_iso(),
        std::process::id(),
        SEQ.fetch_add(1, Ordering::SeqCst)
    );
    format!("{prefix}-{}", &util::sha256_bytes(seed.as_bytes())[..12])
}

pub fn emit(tx: &broadcast::Sender<Value>, thread: &str, mut ev: Value) {
    if let Some(o) = ev.as_object_mut() {
        o.insert("thread".into(), json!(thread));
        o.insert("ts".into(), json!(util::now_iso()));
    }
    let _ = tx.send(ev);
}

// ── sites ────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct SiteRef {
    pub id: String,
    pub dir: PathBuf,
    pub manifest: Manifest,
    /// `hand-authored` | `generated` | `node`
    pub kind: String,
    pub kind_reason: String,
}

/// Load a site and classify how its files are produced. The classification is a
/// hard guard, not a hint: patching `public/` of a generated site is how an edit
/// silently disappears on the next build.
pub fn site_ref(root: &Path, id: &str) -> Result<SiteRef> {
    let manifest =
        crate::supervisor::load_manifest(root, id).with_context(|| format!("load site {id}"))?;
    let dir = manifest.site_dir(root);
    if !dir.is_dir() {
        bail!("site folder missing: {}", dir.display());
    }
    let has_pipeline = !manifest.pipeline.is_empty();
    let has_build = dir.join("tools/build.js").is_file();
    let node_api = std::fs::read_to_string(dir.join("server.js"))
        .map(|t| t.contains("/api/"))
        .unwrap_or(false);
    let (kind, kind_reason) = if has_pipeline {
        ("generated", "sitebox.toml declares a pipeline".to_string())
    } else if has_build {
        ("generated", "tools/build.js generates the site".to_string())
    } else if node_api || manifest.site.serve == "node" {
        ("node", "server.js owns /api".to_string())
    } else {
        (
            "hand-authored",
            "public/ is the source of truth".to_string(),
        )
    };
    Ok(SiteRef {
        id: id.to_string(),
        dir,
        manifest,
        kind: kind.into(),
        kind_reason,
    })
}

/// Resolve `rel` under `site_dir`, refusing anything that escapes it.
///
/// The check is on the resolved path, not the string: `a/../../etc/passwd`,
/// percent-encoded dots, and symlinked directories all have to fail here.
pub fn site_path(site_dir: &Path, rel: &str) -> Result<PathBuf> {
    let rel = rel.trim();
    if rel.is_empty() {
        bail!("path is required");
    }
    if rel.starts_with('/') || rel.starts_with('\\') {
        bail!("absolute paths are not allowed");
    }
    if rel.contains('\0') {
        bail!("invalid path");
    }
    let candidate = Path::new(rel);
    for c in candidate.components() {
        match c {
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("path may not escape the site: {rel}")
            }
            _ => {}
        }
    }
    let joined = site_dir.join(candidate);
    let site_canon = site_dir
        .canonicalize()
        .unwrap_or_else(|_| site_dir.to_path_buf());
    let check = if joined.exists() {
        joined.canonicalize().unwrap_or_else(|_| joined.clone())
    } else {
        joined
            .parent()
            .and_then(|p| p.canonicalize().ok())
            .unwrap_or_else(|| site_canon.clone())
    };
    if !check.starts_with(&site_canon) {
        bail!("path escapes the site: {rel}");
    }
    Ok(joined)
}

// ── turn ─────────────────────────────────────────────────────────────────────

/// Run one assistant turn: model → tools → model, until it stops calling tools.
pub async fn run_turn(st: StudioState, thread_id: String, user_msg: String, images: Vec<String>) {
    let thread = match store::get(&st, &thread_id) {
        Ok(t) => t,
        Err(e) => {
            emit(
                &st.events,
                &thread_id,
                json!({"type":"error","message":format!("{e:#}")}),
            );
            return;
        }
    };
    let key = lock_key(&thread);
    // A panic inside a turn (a bad byte slice was one) used to kill this task
    // before the cleanup below: the busy key and the turn handle stayed set, so
    // the panel showed a running turn with a Stop button that could never
    // finish. Catch it, say so, and clean up anyway.
    let outcome = std::panic::AssertUnwindSafe(run_turn_inner(&st, &thread_id, &user_msg, images.clone()))
        .catch_unwind()
        .await;
    match outcome {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            // A model/gateway error used to end the turn with only a toast:
            // the transcript stopped on a tool card and a reload showed no
            // reason. Persist it so the operator can see what happened.
            let text = format!("เทิร์นหยุดกลางทาง: {}", clip(&format!("{e:#}"), 400));
            let _ = store::append_msg(&st, &thread_id, &store::Message::new("assistant", &text));
            emit(&st.events, &thread_id, json!({"type":"text_delta","text":text}));
            emit(
                &st.events,
                &thread_id,
                json!({"type":"error","message":format!("{e:#}")}),
            );
        }
        Err(_) => {
            let text = "เทิร์นนี้หยุดกลางทางเพราะข้อผิดพลาดภายใน — งานหลังจากจุดนั้นยังไม่ได้ทำ ส่งคำขออีกครั้งได้เลย";
            let _ = store::append_msg(&st, &thread_id, &store::Message::new("assistant", text));
            emit(&st.events, &thread_id, json!({"type":"text_delta","text":text}));
            emit(
                &st.events,
                &thread_id,
                json!({"type":"error","message":"the turn stopped on an internal error; nothing after this point ran. Send the request again."}),
            )
        }
    }
    st.busy.lock().await.remove(&key);
    st.turns.lock().await.remove(&thread_id);
}

/// One turn per site. A conversation without a site (it is creating one) locks
/// on its own thread id, so it cannot block a site conversation and vice versa.
pub fn lock_key(thread: &store::Thread) -> String {
    if thread.site_id.trim().is_empty() {
        format!("thread:{}", thread.id)
    } else {
        thread.site_id.clone()
    }
}

/// The site a conversation is bound to right now. It can change mid-turn:
/// `sols_create_site` rebinds the thread, and the tools after it must see the
/// new site rather than the one that existed when the turn started.
fn current_site(st: &StudioState, thread_id: &str) -> Result<Option<SiteRef>> {
    let t = store::get(st, thread_id)?;
    if t.site_id.trim().is_empty() {
        return Ok(None);
    }
    Ok(Some(site_ref(&st.root, &t.site_id)?))
}

/// A Sols turn as the shared loop sees it: a dispatcher, two persistence hooks
/// and the turn policy. Everything that used to be inline in the round loop is
/// now either here (side effects) or in `turn` (decisions).
struct SolsHost<'a> {
    st: &'a StudioState,
    thread_id: &'a str,
    user_msg: &'a str,
    auto_apply: bool,
    turn_no: u64,
    req: turn::Request,
    state: turn::State,
    queued: Option<turn::Nudge>,
    round: usize,
    tool_ms: u128,
    per_tool: std::collections::BTreeMap<String, u128>,
    patches_proposed: usize,
    finished: bool,
}

impl agent::Host for SolsHost<'_> {
    fn tools(&self) -> Value {
        tools::definitions()
    }

    async fn dispatch(
        &mut self,
        call_id: &str,
        name: &str,
        args: Value,
    ) -> Result<Value> {
        emit(
            &self.st.events,
            self.thread_id,
            json!({"type":"tool_start","name":name,"args":args,"call_id":call_id}),
        );
        let t = std::time::Instant::now();
        // Only page/content writes count as "the work started". A download is
        // preparation: measuring a turn by it let a build spend twenty rounds
        // fetching assets and never write the page.
        if matches!(
            name,
            "sitebox_propose_patch" | "sols_create_site" | "sitebox_new_page" | "sitebox_build"
        ) {
            self.state.mark_mutated();
        }
        let site = current_site(self.st, self.thread_id)?;
        let result = match site.as_ref() {
            Some(s) => tools::execute(self.st, s, self.thread_id, name, &args, self.auto_apply).await,
            None => tools::execute_unbound(self.st, self.thread_id, name, &args).await,
        };
        let ms = t.elapsed().as_millis();
        self.tool_ms += ms;
        *self.per_tool.entry(name.to_string()).or_insert(0) += ms;
        let _ = store::append_timing(
            self.st,
            self.thread_id,
            &json!({"turn":self.turn_no,"kind":"tool","name":name,"ms":ms}),
        );
        let value = match result {
            Ok(v) => v,
            Err(e) => json!({"ok": false, "error": format!("{e:#}")}),
        };
        let image_paths = vision::image_paths_from_result(&value);
        if name == "sitebox_shot" {
            if !image_paths.is_empty() {
                let w = value.get("width").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
                self.state.mark_look(w);
            } else if value.get("vision").and_then(|v| v.as_bool()) == Some(false)
                || value.get("vision_error").is_some()
            {
                // No vision (or no way to probe it): never demand a look that
                // cannot happen. The turn keeps its numeric probes and checks.
                self.state.critique_unavailable = true;
            }
        }
        tools::touched_paths(&value, &mut self.state.touched);
        if name == "sitebox_propose_patch" {
            self.patches_proposed += value
                .get("patches")
                .and_then(|v| v.as_array())
                .map(|a| a.len())
                .unwrap_or(usize::from(value.get("patch_id").is_some()));
        }
        emit(
            &self.st.events,
            self.thread_id,
            json!({"type":"tool_end","name":name,"call_id":call_id,"ok":value.get("ok").and_then(|v| v.as_bool()).unwrap_or(true),"result":short(&value)}),
        );
        let clip_chars = match name {
            "sols_bee" | "sitebox_probe" => 24_000,
            _ => 6_000,
        };
        store::append_msg(
            self.st,
            self.thread_id,
            &store::Message {
                role: "tool".into(),
                // A swarm returns several reports at once; clipping them to the
                // single-tool budget silently drops the later bees. A
                // multi-width probe has the same problem.
                content: clip(&value.to_string(), clip_chars),
                tool_calls: None,
                tool_call_id: Some(call_id.to_string()),
                name: Some(name.to_string()),
                ts: util::now_iso(),
                images: if image_paths.is_empty() {
                    None
                } else {
                    Some(image_paths)
                },
            },
        )?;
        Ok(value)
    }

    async fn tool_images(&mut self, _call_id: &str, _name: &str, result: &Value) -> Vec<Value> {
        let paths = vision::image_paths_from_result(result);
        if paths.is_empty() {
            return Vec::new();
        }
        vision::image_parts(&self.st.data, &paths)
    }

    async fn on_assistant(&mut self, text: &str, calls: &[Value]) -> Result<()> {
        store::append_msg(
            self.st,
            self.thread_id,
            &store::Message {
                role: "assistant".into(),
                content: text.to_string(),
                tool_calls: if calls.is_empty() {
                    None
                } else {
                    Some(calls.to_vec())
                },
                tool_call_id: None,
                name: None,
                ts: util::now_iso(),
                images: None,
            },
        )
    }

    async fn before_round(&mut self, round: usize, messages: &mut Vec<Value>) -> Result<()> {
        self.round = round;
        // Long turns push the request thousands of tokens back; measured runs
        // ended with "no instruction in this turn" after twenty reads. Restate
        // it at the end of every request, where recency works for us.
        messages.push(json!({
            "role": "system",
            "content": format!(
                "The operator's request for this turn (do not lose it, do not re-ask it):\n{}",
                clip(self.user_msg, 1200)
            )
        }));
        if let Some(n) = self.queued.take() {
            messages.push(json!({"role": "system", "content": n.message()}));
        }
        if let Some(n) = turn::before_round(&mut self.state, &self.req, round) {
            let payload = match &n {
                turn::Nudge::Stuck(_) => json!({"type":"nudge","stuck":true}),
                turn::Nudge::Critique => json!({"type":"nudge","critique":true}),
                _ => json!({"type":"nudge"}),
            };
            emit(&self.st.events, self.thread_id, payload);
            messages.push(json!({"role": "system", "content": n.message()}));
        }
        Ok(())
    }

    fn wants_more(&mut self) -> bool {
        if let Some(n) = turn::after_round(&mut self.state, &self.req, self.round) {
            let payload = match &n {
                turn::Nudge::Missing(list) => json!({"type":"nudge","missing":list.join(", ")}),
                turn::Nudge::Critique => json!({"type":"nudge","critique":true}),
                _ => json!({"type":"nudge"}),
            };
            emit(&self.st.events, self.thread_id, payload);
            self.queued = Some(n);
            return true;
        }
        self.finished = true;
        false
    }
}

async fn run_turn_inner(
    st: &StudioState,
    thread_id: &str,
    user_msg: &str,
    images: Vec<String>,
) -> Result<()> {
    // A turn that starts with no site is the one that creates it; its patches
    // are applied as they pass the checks. Later turns go through review. The
    // flag is per turn, so a request that arrives mid-cleanup cannot inherit it.
    let thread = store::get(st, thread_id)?;
    // Creation always applies; afterwards the conversation's mode decides.
    let creating = thread.site_id.trim().is_empty();
    let auto_apply = creating || thread.mode == "all";
    {
        let mut r = st.reads.lock().await;
        let prefix = format!("{thread_id}:");
        r.retain(|k, _| !k.starts_with(&prefix));
    }
    st.board.lock().await.remove(thread_id);
    let mut user = store::Message::new("user", user_msg);
    if !images.is_empty() {
        user.images = Some(images.clone());
    }
    store::append_msg(st, thread_id, &user)?;
    if store::get(st, thread_id)?.title.is_empty() {
        store::set_title(st, thread_id, user_msg)?;
    }
    emit(&st.events, thread_id, json!({"type":"turn_start"}));

    let settings = config::Settings::load(&st.root);
    if !settings.configured() {
        bail!("agent is not configured: set base URL and model in Studio settings");
    }
    // Creating a site is a bigger piece of work than one edit (scaffold, read,
    // several patches, checks, probe, desktop+mobile screenshots, critique).
    // The extra rounds keep that loop inside the ceiling instead of stopping
    // just before the look.
    let base = settings.max_rounds.unwrap_or(16);
    let max_rounds = (if auto_apply { base.max(30) } else { base }).clamp(1, 32) as usize;
    // Two extra rounds are the policy's nudge allowance, not model budget.
    let rounds = max_rounds + 2;
    let turn_no = store::messages(st, thread_id)?
        .iter()
        .filter(|m| m.role == "user")
        .count() as u64;

    let site = current_site(st, thread_id)?;
    let messages = build_messages(st, thread_id, site.as_ref())?;
    let mut state = turn::State::default();
    // A look is only useful if a browser can capture and the model can see.
    // An uncached vision answer stays optimistic until the first shot probes
    // it; a failed shot flips it off in dispatch.
    state.critique_unavailable = shot::browser().is_none()
        || vision::cached_support(st, &settings) == Some(false);
    let mut host = SolsHost {
        st,
        thread_id,
        user_msg,
        auto_apply,
        turn_no,
        req: turn::Request::new(user_msg, rounds),
        state,
        queued: None,
        round: 0,
        tool_ms: 0,
        per_tool: Default::default(),
        patches_proposed: 0,
        finished: false,
    };
    let cfg = agent::Config {
        st,
        settings: &settings,
        thread_id,
        strip_cjk: !lang::has_cjk(user_msg),
        temperature: settings.temperature(creating),
        limits: agent::Limits {
            rounds,
            calls: 400,
        },
    };
    let outcome = agent::run(cfg, messages, &mut host).await?;

    let llm_ms: u128 = outcome.round_ms.iter().sum();
    for (i, ms) in outcome.round_ms.iter().enumerate() {
        let _ = store::append_timing(
            st,
            thread_id,
            &json!({"turn":turn_no,"kind":"llm","round":i+1,"ms":ms}),
        );
    }
    dump_timing(st, thread_id, turn_no, llm_ms, host.tool_ms, &host.per_tool);

    if host.finished {
        emit(
            &st.events,
            thread_id,
            json!({"type":"done","rounds":outcome.rounds,"tokens_in":outcome.tokens_in,"tokens_out":outcome.tokens_out}),
        );
        return Ok(());
    }

    // Running out of rounds is a failure the operator has to be able to read.
    // Ending the turn with a stack of tool cards and no sentence looks like a
    // broken panel, not like "I could not decide".
    let patches_proposed = host.patches_proposed;
    let note = if auto_apply && patches_proposed > 0 {
        format!(
            "สร้าง site และลง patch ไป {patches_proposed} จุดแล้ว แต่ยังตรวจ/เก็บงานไม่ครบใน {max_rounds} รอบ — \
             เปิดหน้าเว็บดูได้เลย บอกจุดที่อยากเก็บต่อได้"
        )
    } else if auto_apply {
        format!("สร้าง site แล้วแต่ยังไม่ได้เขียนหน้าใน {max_rounds} รอบ — บอกให้ทำต่อได้เลย")
    } else if patches_proposed > 0 {
        format!(
            "เสนอไปแล้ว {patches_proposed} patch ใน {max_rounds} รอบ — กด Apply ได้เลย \
             แล้วบอก \"ต่อ\" เพื่อทำไฟล์ที่เหลือ (ถ้ามี)"
        )
    } else {
        format!(
            "ยังไม่ได้ข้อสรุปใน {max_rounds} รอบ — อ่านหลายไฟล์แล้วแต่ยังไม่ได้เสนอ patch \
             บอกได้ไหมว่าอยู่หน้าไหน หรืออยากให้แก้ทุกหน้าที่มีข้อความนี้?"
        )
    };
    store::append_msg(st, thread_id, &store::Message::new("assistant", &note))?;
    emit(&st.events, thread_id, json!({"type":"text_delta","text":note}));
    emit(
        &st.events,
        thread_id,
        json!({"type":"done","rounds":max_rounds,"tokens_in":outcome.tokens_in,"tokens_out":outcome.tokens_out,"note":"tool round limit reached","message":note}),
    );
    Ok(())
}

fn dump_timing(
    st: &StudioState,
    thread_id: &str,
    turn: u64,
    llm_ms: u128,
    tool_ms: u128,
    per_tool: &std::collections::BTreeMap<String, u128>,
) {
    let summary = json!({
        "turn": turn,
        "kind": "summary",
        "llm_ms": llm_ms,
        "tool_ms": tool_ms,
        "tools": per_tool,
    });
    let _ = store::append_timing(st, thread_id, &summary);
    emit(&st.events, thread_id, summary);
}

fn short(v: &Value) -> Value {
    // Tool results can carry a whole file outline; the UI only needs a summary.
    let s = v.to_string();
    if s.len() <= 700 {
        v.clone()
    } else {
        json!({"ok": v.get("ok"), "summary": clip(&s, 600)})
    }
}

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max).collect();
        out.push_str("… [truncated]");
        out
    }
}

fn build_messages(st: &StudioState, thread_id: &str, site: Option<&SiteRef>) -> Result<Vec<Value>> {
    let page = store::get(st, thread_id).ok().and_then(|t| t.page);
    let mut out = vec![json!({
        "role": "system",
        "content": tools::system_prompt(site, page.as_deref())
    })];
    let hist = store::messages(st, thread_id)?;
    let start = hist.len().saturating_sub(24);
    let mut pending_tool_images: Vec<String> = Vec::new();
    for m in &hist[start..] {
        if m.role != "tool" && !pending_tool_images.is_empty() {
            if let Some(msg) = vision::tool_image_message(&st.data, &pending_tool_images) {
                out.push(msg);
            }
            pending_tool_images.clear();
        }
        let mut obj = json!({"role": m.role, "content": clip(&m.content, 4000)});
        if m.role == "user" {
            let imgs = m.images.clone().unwrap_or_default();
            let parts = vision::image_parts(&st.data, &imgs);
            if !parts.is_empty() {
                let mut all = vec![json!({"type": "text", "text": clip(&m.content, 4000)})];
                all.extend(parts);
                obj["content"] = json!(all);
            }
        }
        if m.role == "tool" {
            if let Some(imgs) = &m.images {
                pending_tool_images.extend(imgs.iter().cloned());
            }
        }
        if let Some(calls) = &m.tool_calls {
            obj["tool_calls"] = json!(calls);
            if obj["content"].as_str().unwrap_or("").is_empty() {
                obj["content"] = json!("");
            }
        }
        if let Some(id) = &m.tool_call_id {
            obj["tool_call_id"] = json!(id);
        }
        if let Some(n) = &m.name {
            obj["name"] = json!(n);
        }
        out.push(obj);
    }
    if !pending_tool_images.is_empty() {
        if let Some(msg) = vision::tool_image_message(&st.data, &pending_tool_images) {
            out.push(msg);
        }
    }
    Ok(prune_orphan_tool_calls(out))
}

/// A turn that died between the assistant's tool_calls and the tool results
/// leaves a call with no answer in the store. The model endpoint rejects the
/// whole transcript for that, so every later turn on the thread would fail.
///
/// Drop unanswered calls and their orphan results. A round can carry several
/// calls at once (parallel tool use): every result of a kept assistant message
/// must survive, not just the first one.
fn prune_orphan_tool_calls(out: Vec<Value>) -> Vec<Value> {
    use std::collections::HashSet;
    let mut clean: Vec<Value> = Vec::with_capacity(out.len());
    // call ids of the assistant message currently being answered
    let mut pending: HashSet<String> = HashSet::new();
    for (i, msg) in out.iter().enumerate() {
        match msg.get("role").and_then(|v| v.as_str()).unwrap_or("") {
            "tool" => {
                let id = msg.get("tool_call_id").and_then(|v| v.as_str()).unwrap_or("");
                // A tool message belongs to the assistant message before it, so
                // only the id still pending from that message can keep it.
                if pending.remove(id) {
                    clean.push(msg.clone());
                }
            }
            "assistant" => {
                pending.clear();
                let ids: Vec<&str> = msg
                    .get("tool_calls")
                    .and_then(|v| v.as_array())
                    .map(|a| a.iter().filter_map(|c| c.get("id").and_then(|v| v.as_str())).collect())
                    .unwrap_or_default();
                if ids.is_empty() {
                    clean.push(msg.clone());
                    continue;
                }
                let answered = ids.iter().all(|id| {
                    out[i + 1..]
                        .iter()
                        .take_while(|m| m.get("role").and_then(|v| v.as_str()) == Some("tool"))
                        .any(|m| m.get("tool_call_id").and_then(|v| v.as_str()) == Some(*id))
                });
                if answered {
                    pending = ids.into_iter().map(str::to_string).collect();
                    clean.push(msg.clone());
                }
            }
            _ => {
                pending.clear();
                clean.push(msg.clone());
            }
        }
    }
    clean
}

#[cfg(test)]
mod tests {
    use super::prune_orphan_tool_calls;
    use serde_json::{json, Value};

    fn call(id: &str) -> Value {
        json!({"id": id, "type": "function", "function": {"name": "read", "arguments": "{}"}})
    }

    fn assistant(ids: &[&str]) -> Value {
        json!({"role": "assistant", "content": "", "tool_calls": ids.iter().map(|i| call(i)).collect::<Vec<_>>()})
    }

    fn tool(id: &str, body: &str) -> Value {
        json!({"role": "tool", "tool_call_id": id, "name": "read", "content": body})
    }

    fn kept_ids(kept: &[Value]) -> Vec<&str> {
        kept.iter()
            .filter_map(|m| m.get("tool_call_id").and_then(|v| v.as_str()))
            .collect()
    }

    #[test]
    fn keeps_every_result_of_a_parallel_round() {
        let out = vec![
            json!({"role": "user", "content": "look at two files"}),
            assistant(&["call_a", "call_b"]),
            tool("call_a", "A"),
            tool("call_b", "B"),
            json!({"role": "assistant", "content": "done"}),
        ];
        let kept = prune_orphan_tool_calls(out);
        assert_eq!(kept.len(), 5, "a second tool result was dropped: {kept:?}");
        assert_eq!(kept_ids(&kept), vec!["call_a", "call_b"]);
    }

    #[test]
    fn drops_an_unanswered_assistant_call_and_its_orphans() {
        let out = vec![
            json!({"role": "user", "content": "go"}),
            assistant(&["call_a", "call_b"]),
            tool("call_a", "A"),
            json!({"role": "user", "content": "next"}),
        ];
        let kept = prune_orphan_tool_calls(out);
        assert_eq!(kept.len(), 2, "orphan tool result survived: {kept:?}");
        assert_eq!(kept[1]["role"], "user");
        assert!(kept_ids(&kept).is_empty());
    }

    #[test]
    fn drops_a_stray_tool_result_with_no_call() {
        let out = vec![
            json!({"role": "user", "content": "hi"}),
            tool("call_x", "stray"),
        ];
        let kept = prune_orphan_tool_calls(out);
        assert_eq!(kept.len(), 1);
        assert!(kept_ids(&kept).is_empty());
    }

    #[test]
    fn keeps_two_complete_rounds_apart() {
        let out = vec![
            assistant(&["call_a", "call_b"]),
            tool("call_a", "A"),
            tool("call_b", "B"),
            assistant(&["call_c"]),
            tool("call_c", "C"),
        ];
        let kept = prune_orphan_tool_calls(out);
        assert_eq!(kept.len(), 5, "{kept:?}");
        assert_eq!(kept_ids(&kept), vec!["call_a", "call_b", "call_c"]);
    }

    #[tokio::test]
    async fn build_messages_replays_tool_screenshots_as_image_parts() {
        use super::{build_messages, StudioState};
        use crate::studio::store;
        use crate::supervisor::Supervisor;
        use std::sync::Arc;

        let root = std::env::temp_dir().join(format!("sitebox-replay-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let st = StudioState::new(root.clone(), Arc::new(Supervisor::new(root.clone())), reqwest::Client::new());
        let thread = store::create(&st, "", "replay").unwrap();
        store::append_msg(&st, &thread.id, &store::Message::new("user", "look at the page")).unwrap();
        let calls = vec![json!({"id":"call_shot","type":"function","function":{"name":"sitebox_shot","arguments":"{}"}})];
        store::append_msg(
            &st,
            &thread.id,
            &store::Message {
                role: "assistant".into(),
                content: String::new(),
                tool_calls: Some(calls),
                tool_call_id: None,
                name: None,
                ts: crate::util::now_iso(),
                images: None,
            },
        )
        .unwrap();
        let shot_dir = st.data.join("shots/demo");
        std::fs::create_dir_all(&shot_dir).unwrap();
        std::fs::write(shot_dir.join("s.png"), b"\x89PNG\r\n\x1a\n").unwrap();
        store::append_msg(
            &st,
            &thread.id,
            &store::Message {
                role: "tool".into(),
                content: json!({"ok": true, "images": ["shots/demo/s.png"]}).to_string(),
                tool_calls: None,
                tool_call_id: Some("call_shot".into()),
                name: Some("sitebox_shot".into()),
                ts: crate::util::now_iso(),
                images: Some(vec!["shots/demo/s.png".into()]),
            },
        )
        .unwrap();

        let messages = build_messages(&st, &thread.id, None).unwrap();
        let roles: Vec<&str> = messages
            .iter()
            .filter_map(|m| m["role"].as_str())
            .collect();
        assert_eq!(roles, vec!["system", "user", "assistant", "tool", "user"], "{messages:?}");
        let image_msg = messages.last().unwrap();
        let parts = image_msg["content"].as_array().expect("content parts");
        assert_eq!(parts[0]["text"], super::vision::TOOL_IMAGE_NOTE);
        assert_eq!(parts[1]["type"], "image_url");
        assert!(parts[1]["image_url"]["url"].as_str().unwrap().starts_with("data:image/png;base64,"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
