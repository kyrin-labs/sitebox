//! One supervisor for every site.
//!
//! Static sites are served in-process (one listener task, no child Node), so a
//! host that used to run 17 Node processes runs one. Sites that still need
//! their own `server.js` are spawned with a restart policy, and every line of
//! their output is kept both in a 500-line ring and in `logs/<id>.jsonl` so a
//! dashboard restart no longer loses the reason a site died.
//!
//! Lifecycle successes/failures are also written as structured events to
//! `logs/<id>.events.jsonl`; `observability.rs` aggregates those with stderr,
//! live port state and check results into one per-site health snapshot.

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

use crate::manifest::Manifest;
use crate::observability::{self, HealthEvent};
use crate::serve::{self, ServeState};
use crate::util;

pub const LOG_LIMIT: usize = 500;
/// The desired running set, replayed by `siteboxd` on startup. Runtime state:
/// lives under the mounted data dir but is never committed.
pub const RUNNING_STATE_REL: &str = "dashboard/data/running.json";
const RUNNING_STATE_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct RunningState {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    sites: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReconcileOutcome {
    pub id: String,
    pub ok: bool,
    /// `started`, `already-running`, or `failed`.
    pub action: &'static str,
    pub message: String,
    pub port: u16,
}

#[derive(Debug, Clone, Serialize)]
pub struct LogLine {
    pub t: String,
    pub stream: String,
    pub text: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct StartResult {
    pub ok: bool,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    pub port: u16,
    pub verified: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub logs: Vec<LogLine>,
}

enum Kind {
    Task(JoinHandle<()>),
    #[allow(dead_code)] // kept for legacy sites spawned as a bare child
    Child(tokio::process::Child),
    /// A node site: the process on a private port, the proxy on the public one.
    Node {
        child: Arc<Mutex<tokio::process::Child>>,
        proxy: JoinHandle<()>,
    },
}

struct Running {
    run_id: u64,
    kind: Kind,
}

pub struct Supervisor {
    pub root: PathBuf,
    inner: Arc<Mutex<HashMap<String, Running>>>,
    logs: Arc<Mutex<HashMap<String, VecDeque<LogLine>>>>,
    state_lock: Mutex<()>,
    client: reqwest::Client,
    run_seq: AtomicU64,
}

impl Supervisor {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            inner: Arc::new(Mutex::new(HashMap::new())),
            logs: Arc::new(Mutex::new(HashMap::new())),
            state_lock: Mutex::new(()),
            client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(3))
                .build()
                .unwrap_or_default(),
            run_seq: AtomicU64::new(1),
        }
    }

    /// Ids the operator left running, in stable order.
    pub fn desired_running_ids(&self) -> Vec<String> {
        load_running_state(&self.root).sites
    }

    async fn remember_running(&self, id: &str) {
        let _guard = self.state_lock.lock().await;
        let mut state = load_running_state(&self.root);
        if state.sites.iter().any(|s| s == id) {
            return;
        }
        state.version = RUNNING_STATE_VERSION;
        state.sites.push(id.to_string());
        state.sites.sort();
        state.sites.dedup();
        if let Err(e) = save_running_state(&self.root, &state) {
            eprintln!("persist running state: {e:#}");
        }
    }

    async fn forget_running(&self, id: &str) {
        let _guard = self.state_lock.lock().await;
        let mut state = load_running_state(&self.root);
        let before = state.sites.len();
        state.sites.retain(|s| s != id);
        if state.sites.len() == before {
            return;
        }
        state.version = RUNNING_STATE_VERSION;
        if let Err(e) = save_running_state(&self.root, &state) {
            eprintln!("persist running state: {e:#}");
        }
    }

    fn next_run_id(&self) -> u64 {
        self.run_seq.fetch_add(1, Ordering::Relaxed)
    }

    fn kind_running(kind: &Kind) -> bool {
        match kind {
            Kind::Task(h) => !h.is_finished(),
            Kind::Child(c) => c.id().is_some(),
            // child exit and proxy exit are reaped before this check
            Kind::Node { proxy, .. } => !proxy.is_finished(),
        }
    }

    /// Detect processes the OS already ended, record the reason once, and
    /// remove them from the live map. Called before any status read so a dead
    /// child is reported as crashed instead of "running".
    async fn reap(&self, id: &str) {
        enum Check {
            None,
            TaskFinished(u64),
            ChildExited(u64, Option<std::process::ExitStatus>),
            NodeCheck {
                run_id: u64,
                child: Arc<Mutex<tokio::process::Child>>,
                proxy_finished: bool,
            },
        }

        let check = {
            let mut map = self.inner.lock().await;
            match map.get_mut(id) {
                None => Check::None,
                Some(r) => match &mut r.kind {
                    Kind::Task(h) => {
                        if h.is_finished() {
                            Check::TaskFinished(r.run_id)
                        } else {
                            Check::None
                        }
                    }
                    Kind::Child(c) => match c.try_wait() {
                        Ok(Some(st)) => Check::ChildExited(r.run_id, Some(st)),
                        Err(_) => Check::ChildExited(r.run_id, None),
                        Ok(None) => Check::None,
                    },
                    Kind::Node { child, proxy } => Check::NodeCheck {
                        run_id: r.run_id,
                        child: child.clone(),
                        proxy_finished: proxy.is_finished(),
                    },
                },
            }
        };

        match check {
            Check::None => {}
            Check::TaskFinished(run_id) => {
                let removed = {
                    let mut map = self.inner.lock().await;
                    if map.get(id).map(|r| r.run_id) == Some(run_id) {
                        map.remove(id)
                    } else {
                        None
                    }
                };
                if let Some(r) = removed {
                    if let Kind::Task(h) = r.kind {
                        h.abort();
                        let _ = h.await;
                    }
                    let events = observability::load_events(&self.root, id);
                    let already = events
                        .last()
                        .map(|e| matches!(e.kind.as_str(), "serve_failed" | "crash"))
                        .unwrap_or(false);
                    if !already {
                        let msg = "listener exited unexpectedly".to_string();
                        self.append_log(id, "sys", &msg).await;
                        observability::record_event(
                            &self.root,
                            id,
                            &HealthEvent {
                                t: util::now_iso(),
                                kind: "crash".into(),
                                message: Some(msg),
                                hint: Some(format!("read `sitebox logs {id}`")),
                                ..Default::default()
                            },
                        );
                    }
                }
            }
            Check::ChildExited(run_id, status) => {
                let removed = {
                    let mut map = self.inner.lock().await;
                    if map.get(id).map(|r| r.run_id) == Some(run_id) {
                        map.remove(id)
                    } else {
                        None
                    }
                };
                if removed.is_some() {
                    let (code, signal) = status
                        .as_ref()
                        .map(exit_parts)
                        .unwrap_or((None, None));
                    let label = exit_text(code, signal);
                    self.append_log(
                        id,
                        "sys",
                        &format!("child process exited unexpectedly ({label})"),
                    )
                    .await;
                    observability::record_event(
                        &self.root,
                        id,
                        &HealthEvent {
                            t: util::now_iso(),
                            kind: "crash".into(),
                            message: Some("child process exited unexpectedly".into()),
                            exit_code: code,
                            signal,
                            hint: Some(format!("read `sitebox logs {id}`")),
                            ..Default::default()
                        },
                    );
                }
            }
            Check::NodeCheck {
                run_id,
                child,
                proxy_finished,
            } => {
                let status = {
                    let mut c = child.lock().await;
                    match c.try_wait() {
                        Ok(Some(st)) => Some(st),
                        _ => None,
                    }
                };
                if status.is_none() && !proxy_finished {
                    return;
                }
                let removed = {
                    let mut map = self.inner.lock().await;
                    if map.get(id).map(|r| r.run_id) == Some(run_id) {
                        map.remove(id)
                    } else {
                        None
                    }
                };
                let Some(r) = removed else {
                    return;
                };
                let child_handle = match r.kind {
                    Kind::Node { child, proxy } => {
                        proxy.abort();
                        let _ = proxy.await;
                        child
                    }
                    _ => return,
                };
                if let Some(st) = status {
                    let (code, signal) = exit_parts(&st);
                    let reason = "node process exited unexpectedly".to_string();
                    let label = exit_text(code, signal);
                    self.append_log(id, "sys", &format!("{reason} ({label})"))
                        .await;
                    let tail = self.logs(id, 20).await;
                    let hint = Some(crash_hint(&tail));
                    observability::record_event(
                        &self.root,
                        id,
                        &HealthEvent {
                            t: util::now_iso(),
                            kind: "crash".into(),
                            message: Some(reason),
                            exit_code: code,
                            signal,
                            hint,
                            ..Default::default()
                        },
                    );
                } else {
                    // The public proxy died while node still runs; stop node
                    // so it cannot leak behind a dead port.
                    {
                        let mut c = child_handle.lock().await;
                        if let Some(pid) = c.id() {
                            unsafe { libc::kill(pid as i32, libc::SIGTERM) };
                        }
                        let deadline =
                            std::time::Instant::now() + std::time::Duration::from_millis(1500);
                        loop {
                            match c.try_wait() {
                                Ok(Some(_)) => break,
                                _ if std::time::Instant::now() >= deadline => {
                                    let _ = c.start_kill();
                                    break;
                                }
                                _ => {
                                    tokio::time::sleep(std::time::Duration::from_millis(80)).await
                                }
                            }
                        }
                    }
                    let events = observability::load_events(&self.root, id);
                    let already = events
                        .last()
                        .map(|e| matches!(e.kind.as_str(), "proxy_exited" | "crash"))
                        .unwrap_or(false);
                    if !already {
                        let msg = "public proxy exited unexpectedly".to_string();
                        self.append_log(id, "sys", &msg).await;
                        observability::record_event(
                            &self.root,
                            id,
                            &HealthEvent {
                                t: util::now_iso(),
                                kind: "crash".into(),
                                message: Some(msg),
                                hint: Some(format!("read `sitebox logs {id}`")),
                                ..Default::default()
                            },
                        );
                    }
                }
            }
        }
    }

    pub async fn is_running(&self, id: &str) -> bool {
        self.reap(id).await;
        let map = self.inner.lock().await;
        map.get(id).map(|r| Self::kind_running(&r.kind)).unwrap_or(false)
    }

    pub async fn running_ids(&self) -> Vec<String> {
        let ids: Vec<String> = self.inner.lock().await.keys().cloned().collect();
        for id in &ids {
            self.reap(id).await;
        }
        let map = self.inner.lock().await;
        map.iter()
            .filter(|(_, r)| Self::kind_running(&r.kind))
            .map(|(k, _)| k.clone())
            .collect()
    }

    pub async fn append_log(&self, id: &str, stream: &str, text: &str) {
        let line = LogLine {
            t: util::now_iso(),
            stream: stream.into(),
            text: text.into(),
        };
        push_log_line(&self.root, &self.logs, id, line).await;
    }

    pub async fn logs(&self, id: &str, limit: usize) -> Vec<LogLine> {
        let logs = self.logs.lock().await;
        logs.get(id)
            .map(|r| r.iter().rev().take(limit).rev().cloned().collect())
            .unwrap_or_default()
    }

    pub async fn log_count(&self, id: &str) -> usize {
        self.logs.lock().await.get(id).map(|r| r.len()).unwrap_or(0)
    }

    pub async fn clear_logs(&self, id: &str) {
        self.logs.lock().await.remove(id);
        let _ = std::fs::remove_file(self.root.join("logs").join(format!("{id}.jsonl")));
    }

    async fn fail_start(
        &self,
        id: &str,
        port: u16,
        pid: Option<u32>,
        message: String,
        hint: Option<String>,
        logs: Vec<LogLine>,
    ) -> StartResult {
        self.append_log(id, "sys", &format!("start failed: {message}"))
            .await;
        observability::record_event(
            &self.root,
            id,
            &HealthEvent {
                t: util::now_iso(),
                kind: "start_failed".into(),
                message: Some(message.clone()),
                hint: hint.clone(),
                port: Some(port),
                pid,
                ..Default::default()
            },
        );
        StartResult {
            ok: false,
            message,
            pid,
            port,
            verified: false,
            hint,
            logs,
        }
    }

    async fn mark_started(&self, id: &str, port: u16, serve: &str, pid: Option<u32>) {
        observability::record_event(
            &self.root,
            id,
            &HealthEvent {
                t: util::now_iso(),
                kind: "started".into(),
                port: Some(port),
                serve: Some(serve.into()),
                pid,
                ..Default::default()
            },
        );
    }

    pub async fn start(&self, m: &Manifest) -> Result<StartResult> {
        let id = &m.site.id;
        if self.is_running(id).await {
            self.remember_running(id).await;
            return Ok(StartResult {
                ok: true,
                message: "already running".into(),
                pid: None,
                port: m.site.port,
                verified: true,
                hint: None,
                logs: vec![],
            });
        }
        observability::record_event(
            &self.root,
            id,
            &HealthEvent {
                t: util::now_iso(),
                kind: "start".into(),
                port: Some(m.site.port),
                serve: Some(m.site.serve.clone()),
                ..Default::default()
            },
        );
        let site_dir = m.site_dir(&self.root);
        if !site_dir.is_dir() {
            let msg = format!("site folder missing: {}", site_dir.display());
            return Ok(self
                .fail_start(
                    id,
                    m.site.port,
                    None,
                    msg,
                    Some("fix site.path in sitebox.toml".into()),
                    vec![],
                )
                .await);
        }
        if util::port_bound(m.site.port) {
            let msg = format!(
                "port {} is already in use before starting",
                m.site.port
            );
            return Ok(self
                .fail_start(
                    id,
                    m.site.port,
                    None,
                    msg,
                    Some("stop the stale process or change the port".into()),
                    vec![],
                )
                .await);
        }

        self.append_log(
            id,
            "sys",
            &format!("--- start on port {} ({}) ---", m.site.port, m.site.serve),
        )
        .await;

        match m.site.serve.as_str() {
            "static" | "proxy" => {
                let public = m.public_dir(&self.root);
                if !public.is_dir() {
                    let msg = format!("public dir missing: {}", public.display());
                    return Ok(self
                        .fail_start(
                            id,
                            m.site.port,
                            None,
                            msg,
                            Some("create the public folder or fix public_dir".into()),
                            vec![],
                        )
                        .await);
                }
                let state = ServeState {
                    root: public,
                    site_id: id.clone(),
                    api_upstream: if m.site.serve == "proxy" {
                        m.site.api_upstream.clone()
                    } else {
                        None
                    },
                    client: self.client.clone(),
                    sols: serve::sols_config(),
                };
                let port = m.site.port;
                let sup_logs = self.logs.clone();
                let sup_root = self.root.clone();
                let sid = id.clone();
                let handle = tokio::spawn(async move {
                    if let Err(e) = serve::serve(port, state).await {
                        let msg = format!("serve failed: {e:#}");
                        push_log_line(
                            &sup_root,
                            &sup_logs,
                            &sid,
                            LogLine {
                                t: util::now_iso(),
                                stream: "err".into(),
                                text: msg.clone(),
                            },
                        )
                        .await;
                        observability::record_event(
                            &sup_root,
                            &sid,
                            &HealthEvent {
                                t: util::now_iso(),
                                kind: "serve_failed".into(),
                                message: Some(msg),
                                port: Some(port),
                                ..Default::default()
                            },
                        );
                    }
                });
                self.inner.lock().await.insert(
                    id.clone(),
                    Running {
                        run_id: self.next_run_id(),
                        kind: Kind::Task(handle),
                    },
                );

                match self.wait_ready(m.site.port, 4_000).await {
                    Ok(()) => {
                        self.remember_running(id).await;
                        let pid = Some(std::process::id());
                        self.mark_started(id, m.site.port, &m.site.serve, pid)
                            .await;
                        Ok(StartResult {
                            ok: true,
                            message: "started and verified".into(),
                            pid,
                            port: m.site.port,
                            verified: true,
                            hint: None,
                            logs: vec![],
                        })
                    }
                    Err(e) => {
                        let msg = format!("listener never came up: {e}");
                        let _ = self.stop_impl(id, false).await;
                        let tail = self.logs(id, 20).await;
                        Ok(self
                            .fail_start(
                                id,
                                m.site.port,
                                None,
                                msg,
                                Some("check logs".into()),
                                tail,
                            )
                            .await)
                    }
                }
            }
            "node" => {
                let server = site_dir.join("server.js");
                if !server.is_file() {
                    let msg = format!("server.js not found at {}", server.display());
                    return Ok(self
                        .fail_start(
                            id,
                            m.site.port,
                            None,
                            msg,
                            Some("site is declared serve=node but has no server.js".into()),
                            vec![],
                        )
                        .await);
                }
                // Node listens on a private port; the public port belongs to
                // the proxy, which is the only place the launcher can be added.
                let internal = (4900u16..5900)
                    .find(|p| *p != m.site.port && !crate::util::port_bound(*p))
                    .unwrap_or(m.site.port);
                let mut cmd = tokio::process::Command::new("node");
                cmd.arg(&server)
                    .current_dir(&site_dir)
                    .env("PORT", internal.to_string())
                    .env("HOST", "127.0.0.1");
                // The gateway lives in the engine's .env, not in the dashboard
                // process environment. Pass it to node sites explicitly so a
                // server.js can call the provider without a key in public/.
                for key in ["AI_BASE_URL", "AI_MODEL", "AI_API_KEY", "SEARXNG_URL"] {
                    if let Some(v) = crate::studio::config::env_or_file(&self.root, key) {
                        cmd.env(key, v);
                    }
                }
                // Some gateways need request headers (a user-agent, a session
                // id). They live in settings.json, so hand them over as JSON.
                let headers = crate::studio::config::Settings::load(&self.root).extra_headers;
                if !headers.is_empty() {
                    if let Ok(v) = serde_json::to_string(&headers) {
                        cmd.env("AI_HEADERS", v);
                    }
                }
                cmd.stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped());
                let mut child = match cmd.spawn() {
                    Ok(c) => c,
                    Err(e) => {
                        let msg = format!("spawn node failed: {e:#}");
                        return Ok(self
                            .fail_start(
                                id,
                                m.site.port,
                                None,
                                msg,
                                Some(
                                    "ensure `node` is installed and server.js is runnable"
                                        .into(),
                                ),
                                vec![],
                            )
                            .await);
                    }
                };
                let pid = child.id();
                if let Some(out) = child.stdout.take() {
                    self.pump(id, "out", out).await;
                }
                if let Some(err) = child.stderr.take() {
                    self.pump(id, "err", err).await;
                }
                let child = Arc::new(Mutex::new(child));
                let proxy_id = id.clone();
                let proxy_root = self.root.clone();
                let proxy_logs = self.logs.clone();
                let public_port = m.site.port;
                let proxy = tokio::spawn(async move {
                    let upstream = format!("http://127.0.0.1:{internal}");
                    if let Err(e) = serve::serve_proxy(
                        public_port,
                        upstream,
                        proxy_id.clone(),
                        serve::sols_config(),
                    )
                    .await
                    {
                        let msg = format!("public proxy failed: {e:#}");
                        push_log_line(
                            &proxy_root,
                            &proxy_logs,
                            &proxy_id,
                            LogLine {
                                t: util::now_iso(),
                                stream: "err".into(),
                                text: msg.clone(),
                            },
                        )
                        .await;
                        observability::record_event(
                            &proxy_root,
                            &proxy_id,
                            &HealthEvent {
                                t: util::now_iso(),
                                kind: "proxy_exited".into(),
                                message: Some(msg),
                                port: Some(public_port),
                                ..Default::default()
                            },
                        );
                    }
                });
                self.inner.lock().await.insert(
                    id.clone(),
                    Running {
                        run_id: self.next_run_id(),
                        kind: Kind::Node {
                            child: child.clone(),
                            proxy,
                        },
                    },
                );
                // The public port is bound by our proxy, so waiting only on it
                // would report success even when the node child never listened.
                // Require the private listener first, then the public proxy.
                let ready = match self.wait_ready_node(&child, internal, 6_000).await {
                    Ok(()) => self.wait_ready_node(&child, m.site.port, 1_000).await,
                    Err(e) => Err(e),
                };
                match ready {
                    Ok(()) => {
                        self.remember_running(id).await;
                        self.mark_started(id, m.site.port, &m.site.serve, pid)
                            .await;
                        Ok(StartResult {
                            ok: true,
                            message: "started and verified".into(),
                            pid,
                            port: m.site.port,
                            verified: true,
                            hint: None,
                            logs: vec![],
                        })
                    }
                    Err(WaitFailure::Exited { code, signal }) => {
                        let _ = self.stop_impl(id, false).await;
                        let tail = self.logs(id, 20).await;
                        let msg = format!(
                            "process exited before it started listening ({})",
                            exit_text(code, signal)
                        );
                        let hint = Some(crash_hint(&tail));
                        Ok(self
                            .fail_start(id, m.site.port, pid, msg, hint, tail)
                            .await)
                    }
                    Err(WaitFailure::Timeout { ms }) => {
                        let _ = self.stop_impl(id, false).await;
                        let tail = self.logs(id, 20).await;
                        let msg = format!("process did not listen: timed out after {ms}ms");
                        let hint = Some(crash_hint(&tail));
                        Ok(self
                            .fail_start(id, m.site.port, pid, msg, hint, tail)
                            .await)
                    }
                }
            }
            other => {
                let msg = format!("unknown serve mode `{other}`");
                self.append_log(id, "sys", &format!("start failed: {msg}")).await;
                observability::record_event(
                    &self.root,
                    id,
                    &HealthEvent {
                        t: util::now_iso(),
                        kind: "start_failed".into(),
                        message: Some(msg.clone()),
                        port: Some(m.site.port),
                        ..Default::default()
                    },
                );
                bail!("{msg}")
            }
        }
    }

    async fn pump<R>(&self, id: &str, stream: &str, reader: R)
    where
        R: tokio::io::AsyncRead + Unpin + Send + 'static,
    {
        let id = id.to_string();
        let stream = stream.to_string();
        let root = self.root.clone();
        let logs = self.logs.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(reader).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let l = LogLine {
                    t: util::now_iso(),
                    stream: stream.clone(),
                    text: line,
                };
                push_log_line(&root, &logs, &id, l).await;
            }
        });
    }

    async fn wait_ready(&self, port: u16, timeout_ms: u64) -> Result<()> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
        while std::time::Instant::now() < deadline {
            if util::port_bound(port) {
                tokio::time::sleep(std::time::Duration::from_millis(120)).await;
                if util::port_bound(port) {
                    return Ok(());
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        }
        bail!("timed out after {timeout_ms}ms")
    }

    async fn wait_ready_node(
        &self,
        child: &Arc<Mutex<tokio::process::Child>>,
        port: u16,
        timeout_ms: u64,
    ) -> std::result::Result<(), WaitFailure> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
        while std::time::Instant::now() < deadline {
            {
                let mut c = child.lock().await;
                if let Ok(Some(st)) = c.try_wait() {
                    let (code, signal) = exit_parts(&st);
                    return Err(WaitFailure::Exited { code, signal });
                }
            }
            if util::port_bound(port) {
                tokio::time::sleep(std::time::Duration::from_millis(120)).await;
                if util::port_bound(port) {
                    return Ok(());
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        }
        Err(WaitFailure::Timeout { ms: timeout_ms })
    }

    async fn stop_impl(&self, id: &str, operator: bool) -> Result<bool> {
        if operator {
            self.forget_running(id).await;
        }
        let running = self.inner.lock().await.remove(id);
        let Some(r) = running else {
            return Ok(false);
        };
        match r.kind {
            Kind::Task(h) => {
                h.abort();
                let _ = h.await;
                if operator {
                    self.append_log(id, "sys", "stopped (static listener)")
                        .await;
                }
            }
            Kind::Node { child, proxy } => {
                proxy.abort();
                let _ = proxy.await;
                let mut c = child.lock().await;
                if let Some(pid) = c.id() {
                    unsafe { libc::kill(pid as i32, libc::SIGTERM) };
                }
                let deadline =
                    std::time::Instant::now() + std::time::Duration::from_millis(2500);
                loop {
                    match c.try_wait() {
                        Ok(Some(_)) => break,
                        _ if std::time::Instant::now() >= deadline => {
                            let _ = c.start_kill();
                            break;
                        }
                        _ => tokio::time::sleep(std::time::Duration::from_millis(80)).await,
                    }
                }
                drop(c);
                if operator {
                    self.append_log(id, "sys", "stopped (node + proxy)").await;
                }
            }
            Kind::Child(mut c) => {
                if let Some(pid) = c.id() {
                    unsafe { libc::kill(pid as i32, libc::SIGTERM) };
                }
                let deadline =
                    std::time::Instant::now() + std::time::Duration::from_millis(2500);
                loop {
                    match c.try_wait() {
                        Ok(Some(_)) => break,
                        _ if std::time::Instant::now() >= deadline => {
                            let _ = c.start_kill();
                            break;
                        }
                        _ => tokio::time::sleep(std::time::Duration::from_millis(80)).await,
                    }
                }
                if operator {
                    self.append_log(id, "sys", "stopped").await;
                }
            }
        }
        if operator {
            observability::record_event(
                &self.root,
                id,
                &HealthEvent {
                    t: util::now_iso(),
                    kind: "stop".into(),
                    ..Default::default()
                },
            );
        }
        Ok(true)
    }

    pub async fn stop(&self, id: &str) -> Result<()> {
        self.stop_impl(id, true).await?;
        Ok(())
    }

    /// Bring back the persisted running set, idempotently. Called once when
    /// the dashboard starts; sites already up are left alone, and a missing
    /// state file (fresh install) starts nothing.
    pub async fn reconcile(&self) -> Vec<ReconcileOutcome> {
        let mut out = Vec::new();
        for id in self.desired_running_ids() {
            if self.is_running(&id).await {
                let port = load_manifest(&self.root, &id)
                    .map(|m| m.site.port)
                    .unwrap_or(0);
                out.push(ReconcileOutcome {
                    id,
                    ok: true,
                    action: "already-running",
                    message: "already running".into(),
                    port,
                });
                continue;
            }
            match load_manifest(&self.root, &id) {
                Ok(m) => {
                    let port = m.site.port;
                    match self.start(&m).await {
                        Ok(r) => out.push(ReconcileOutcome {
                            id,
                            ok: r.ok,
                            action: if r.ok { "started" } else { "failed" },
                            message: r.message,
                            port,
                        }),
                        Err(e) => out.push(ReconcileOutcome {
                            id,
                            ok: false,
                            action: "failed",
                            message: format!("{e:#}"),
                            port,
                        }),
                    }
                }
                Err(e) => out.push(ReconcileOutcome {
                    id,
                    ok: false,
                    action: "failed",
                    message: format!("cannot load manifest: {e:#}"),
                    port: 0,
                }),
            }
        }
        out
    }

    pub async fn restart(&self, m: &Manifest) -> Result<StartResult> {
        observability::record_event(
            &self.root,
            &m.site.id,
            &HealthEvent {
                t: util::now_iso(),
                kind: "restart".into(),
                port: Some(m.site.port),
                serve: Some(m.site.serve.clone()),
                ..Default::default()
            },
        );
        self.stop(&m.site.id).await?;
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        self.start(m).await
    }

    pub async fn health(&self, url: &str) -> serde_json::Value {
        match self.client.get(url).send().await {
            Ok(r) => {
                serde_json::json!({ "online": r.status().as_u16() < 500, "status": r.status().as_u16() })
            }
            Err(_) => serde_json::json!({ "online": false, "status": 0 }),
        }
    }
}

async fn push_log_line(
    root: &Path,
    logs: &Arc<Mutex<HashMap<String, VecDeque<LogLine>>>>,
    id: &str,
    line: LogLine,
) {
    {
        let mut map = logs.lock().await;
        let ring = map.entry(id.to_string()).or_default();
        ring.push_back(line.clone());
        while ring.len() > LOG_LIMIT {
            ring.pop_front();
        }
    }
    let dir = root.join("logs");
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(body) = serde_json::to_string(&line) {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join(format!("{id}.jsonl")))
        {
            let _ = writeln!(f, "{body}");
        }
    }
}

fn load_running_state(root: &Path) -> RunningState {
    let p = root.join(RUNNING_STATE_REL);
    let raw = match std::fs::read_to_string(&p) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return RunningState::default(),
        Err(e) => {
            eprintln!("running state {} unreadable: {e}", p.display());
            return RunningState::default();
        }
    };
    match serde_json::from_str::<RunningState>(&raw) {
        Ok(mut state) => {
            let mut seen = BTreeSet::new();
            state.sites.retain(|id| !id.is_empty() && seen.insert(id.clone()));
            state.sites.sort();
            state
        }
        Err(e) => {
            eprintln!(
                "running state {} is invalid ({e}); ignoring it",
                p.display()
            );
            RunningState::default()
        }
    }
}

fn save_running_state(root: &Path, state: &RunningState) -> Result<()> {
    let p = root.join(RUNNING_STATE_REL);
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = p.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(state)? + "\n")?;
    std::fs::rename(&tmp, &p)?;
    Ok(())
}

enum WaitFailure {
    Exited {
        code: Option<i32>,
        signal: Option<i32>,
    },
    Timeout {
        ms: u64,
    },
}

fn exit_parts(status: &std::process::ExitStatus) -> (Option<i32>, Option<i32>) {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        (status.code(), status.signal())
    }
    #[cfg(not(unix))]
    {
        (status.code(), None)
    }
}

fn exit_text(code: Option<i32>, signal: Option<i32>) -> String {
    match (code, signal) {
        (Some(c), _) => format!("exit code {c}"),
        (None, Some(s)) => format!("signal {s}"),
        _ => "unknown exit".into(),
    }
}

fn crash_hint(lines: &[LogLine]) -> String {
    let text = lines
        .iter()
        .map(|l| l.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    if text.contains("EADDRINUSE") {
        "Port is already in use. Check `sitebox ports check`, then change the port.".into()
    } else if text.contains("Cannot find module") || text.contains("MODULE_NOT_FOUND") {
        "A required file or module is missing — check the site folder.".into()
    } else if text.contains("SyntaxError") {
        "server.js (or a required file) has a syntax error.".into()
    } else {
        "Read more with `sitebox logs <id>`.".into()
    }
}

/// Load the manifest for `id` under `root`.
///
/// A folder with no `sitebox.toml` is still a legitimate site: it was created
/// before the engine, and it must keep starting after the upgrade. The fallback
/// derives the contract from the registry plus the folder's `server.js`, and
/// never writes a manifest into a site the operator did not ask to migrate.
pub fn load_manifest(root: &Path, id: &str) -> Result<Manifest> {
    let dir = root.join("sites").join(id);
    if !dir.is_dir() {
        bail!("no site folder at {}", dir.display());
    }
    if dir.join(crate::manifest::MANIFEST_FILE).is_file() {
        return Manifest::load(&dir);
    }
    let cfg = crate::registry::SiteConfig::read(root)?;
    let site = cfg
        .find(id)
        .ok_or_else(|| anyhow::anyhow!("site {id} has no manifest and is not registered"))?;
    let has_api = std::fs::read_to_string(dir.join("server.js"))
        .map(|t| t.contains("/api/"))
        .unwrap_or(false);
    let mut m = Manifest::from_site(site);
    m.site.path = site.path.clone();
    m.site.serve = if has_api {
        "node".into()
    } else {
        "static".into()
    };
    Ok(m)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_site_without_manifest_still_starts() {
        let root = std::env::temp_dir().join(format!("sbx-legacy-{}", std::process::id()));
        let site = root.join("sites/legacy");
        std::fs::create_dir_all(site.join("public")).unwrap();
        std::fs::write(site.join("server.js"), "// has /api/ routes\n").unwrap();
        std::fs::create_dir_all(root.join("dashboard/data")).unwrap();
        std::fs::write(
            root.join("dashboard/data/sites.json"),
            r##"{"dashboard":{"name":"SiteBox","port":4445},"sites":[
                {"id":"legacy","name":"Legacy","port":4601,"path":"sites/legacy",
                 "icon":"globe","iconColor":"#000","category":"tools","url":"http://localhost:4601"}]}"##,
        )
        .unwrap();

        let m = load_manifest(&root, "legacy").unwrap();
        assert_eq!(m.site.id, "legacy");
        assert_eq!(m.site.port, 4601);
        assert_eq!(m.site.serve, "node");
        assert!(m.public_dir(&root).is_dir());

        let _ = std::fs::remove_dir_all(&root);
    }

    fn temp_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("sbx-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("dashboard/data")).unwrap();
        root
    }

    fn free_port() -> u16 {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.local_addr().unwrap().port()
    }

    fn write_site(root: &Path, id: &str, port: u16, serve: &str) {
        let dir = root.join("sites").join(id);
        std::fs::create_dir_all(dir.join("public")).unwrap();
        std::fs::write(dir.join("public/index.html"), "<h1>hello from static</h1>").unwrap();
        if serve == "node" {
            std::fs::write(
                dir.join("server.js"),
                r#"const http = require("http");
const port = Number(process.env.PORT);
const host = process.env.HOST || "127.0.0.1";
http.createServer((req, res) => {
  res.writeHead(200, {"content-type": "text/plain"});
  res.end("restored:" + req.url);
}).listen(port, host);
"#,
            )
            .unwrap();
        }
        std::fs::write(
            dir.join("sitebox.toml"),
            format!(
                r#"schema = 1
[site]
id = "{id}"
name = "Demo"
port = {port}
path = "sites/{id}"
serve = "{serve}"
"#
            ),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn reconcile_on_fresh_install_starts_nothing() {
        let root = temp_root("fresh-reconcile");
        let sup = Supervisor::new(root.clone());
        assert!(sup.reconcile().await.is_empty());
        assert!(sup.running_ids().await.is_empty());
        assert!(!root.join(RUNNING_STATE_REL).exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn reconcile_restores_static_site_and_is_idempotent() {
        let root = temp_root("static-reconcile");
        let port = free_port();
        write_site(&root, "demo", port, "static");
        let m = load_manifest(&root, "demo").unwrap();
        let sup = Supervisor::new(root.clone());
        let started = sup.start(&m).await.unwrap();
        assert!(started.ok, "{}", started.message);
        assert_eq!(sup.desired_running_ids(), vec!["demo".to_string()]);

        let persisted = std::fs::read_to_string(root.join(RUNNING_STATE_REL)).unwrap();
        sup.stop("demo").await.unwrap();
        assert!(sup.desired_running_ids().is_empty());
        if let Ok(after_stop) = std::fs::read_to_string(root.join(RUNNING_STATE_REL)) {
            assert!(!after_stop.contains("\"demo\""), "{after_stop}");
        }

        // A container restart kills the listener but leaves the mounted state.
        std::fs::write(root.join(RUNNING_STATE_REL), persisted).unwrap();
        let sup2 = Supervisor::new(root.clone());
        let out = sup2.reconcile().await;
        assert_eq!(out.len(), 1);
        assert!(out[0].ok, "{}", out[0].message);
        assert_eq!(out[0].action, "started");
        assert_eq!(sup2.running_ids().await, vec!["demo".to_string()]);
        let body = sup2
            .client
            .get(format!("http://127.0.0.1:{port}/"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(body.contains("hello from static"), "{body}");

        let again = sup2.reconcile().await;
        assert_eq!(again.len(), 1);
        assert!(again[0].ok);
        assert_eq!(again[0].action, "already-running");
        sup2.stop("demo").await.unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn reconcile_restores_node_site_and_keeps_logs() {
        let root = temp_root("node-reconcile");
        let port = free_port();
        write_site(&root, "api", port, "node");
        let m = load_manifest(&root, "api").unwrap();
        let sup = Supervisor::new(root.clone());
        let started = sup.start(&m).await.unwrap();
        assert!(started.ok, "{}", started.message);
        assert_eq!(sup.desired_running_ids(), vec!["api".to_string()]);

        let state_path = root.join(RUNNING_STATE_REL);
        let persisted = std::fs::read_to_string(&state_path).unwrap();
        sup.stop("api").await.unwrap();
        // Simulate a container restart: processes die, mounted state survives.
        std::fs::write(&state_path, persisted).unwrap();

        let sup2 = Supervisor::new(root.clone());
        let out = sup2.reconcile().await;
        assert_eq!(out.len(), 1);
        assert!(out[0].ok, "{}", out[0].message);
        assert_eq!(out[0].action, "started");
        assert!(sup2.is_running("api").await);
        let resp = sup2
            .client
            .get(format!("http://127.0.0.1:{port}/api/notes"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.text().await.unwrap(), "restored:/api/notes");

        let log_file = root.join("logs/api.jsonl");
        let before = std::fs::read_to_string(&log_file).unwrap();
        let starts_before = before.matches("--- start on port").count();
        assert_eq!(starts_before, 2, "start lines should append across restart");

        let again = sup2.reconcile().await;
        assert_eq!(again.len(), 1);
        assert!(again[0].ok);
        assert_eq!(again[0].action, "already-running");
        let after = std::fs::read_to_string(&log_file).unwrap();
        assert_eq!(after.matches("--- start on port").count(), starts_before);

        sup2.stop("api").await.unwrap();
        assert!(sup2.desired_running_ids().is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }
}
