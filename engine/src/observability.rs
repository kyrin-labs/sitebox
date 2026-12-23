//! Per-site observability: aggregate health, crash/restart reasons and issues.
//!
//! The supervisor already owns the live process map and the log ring; checks
//! own the pass/fail detail. This module is the read side that joins them into
//! one per-site snapshot (persisted lifecycle events in
//! `logs/<id>.events.jsonl`, stderr from `logs/<id>.jsonl`, live port state and
//! the latest check result) so the CLI, MCP and dashboard all report the same
//! reasons instead of making an operator piece them together.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::checks::{CheckReport, Status};
use crate::util;

const MAX_EVENTS: usize = 500;
const EVENT_TAIL_BYTES: u64 = 512 * 1024;
const LOG_TAIL_BYTES: u64 = 128 * 1024;

/// One structured lifecycle event. Serialized as a line in
/// `logs/<id>.events.jsonl`; unknown fields stay optional so old files parse.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct HealthEvent {
    pub t: String,
    /// start | started | start_failed | stop | restart | crash |
    /// serve_failed | proxy_exited | check
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serve: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<Vec<String>>,
}

impl HealthEvent {
    pub fn new(kind: &str) -> Self {
        Self {
            t: util::now_iso(),
            kind: kind.into(),
            ..Default::default()
        }
    }
}

/// A doctor/health issue. `site` is absent for root-wide issues.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct Issue {
    pub code: String,
    /// "error" or "warning"
    pub severity: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub site: Option<String>,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

impl Issue {
    pub fn error(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            severity: "error".into(),
            message: message.into(),
            ..Default::default()
        }
    }

    pub fn warning(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            severity: "warning".into(),
            message: message.into(),
            ..Default::default()
        }
    }

    pub fn site(mut self, id: &str) -> Self {
        self.site = Some(id.into());
        self
    }

    pub fn at(mut self, at: Option<String>) -> Self {
        self.at = at;
        self
    }

    pub fn hint(mut self, hint: Option<String>) -> Self {
        self.hint = hint;
        self
    }
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct LastError {
    pub at: String,
    pub message: String,
    /// stderr | start | crash | serve_failed | proxy_exited | ...
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct CrashInfo {
    pub at: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct CheckSnapshot {
    pub at: String,
    pub ok: bool,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct SiteHealth {
    pub id: String,
    /// running | port_down | crashed | failed | stopped
    pub state: String,
    pub healthy: bool,
    pub running: bool,
    pub port: u16,
    pub port_listening: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    pub restart_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_restart_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_start_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_started_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_stop_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<LastError>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crash: Option<CrashInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_check: Option<CheckSnapshot>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub issues: Vec<Issue>,
    /// Short human-readable list mirroring `issues[].message`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasons: Vec<String>,
}

pub fn events_path(root: &Path, id: &str) -> PathBuf {
    root.join("logs").join(format!("{id}.events.jsonl"))
}

/// Append one structured event without making observability a failing write
/// path for start/stop.
pub fn record_event(root: &Path, id: &str, ev: &HealthEvent) {
    let dir = root.join("logs");
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(mut line) = serde_json::to_string(ev) {
        line.push('\n');
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join(format!("{id}.events.jsonl")))
        {
            let _ = f.write_all(line.as_bytes());
        }
    }
}

pub fn load_events(root: &Path, id: &str) -> Vec<HealthEvent> {
    let mut out: Vec<HealthEvent> = read_tail(&events_path(root, id), EVENT_TAIL_BYTES)
        .map(|body| {
            body.lines()
                .filter_map(|l| serde_json::from_str::<HealthEvent>(l).ok())
                .collect()
        })
        .unwrap_or_default();
    if out.len() > MAX_EVENTS {
        out = out.split_off(out.len() - MAX_EVENTS);
    }
    out
}

/// Persist the outcome of a check/verify run so the dashboard/doctor can show
/// the last failure even when the check was run from the CLI.
pub fn record_check(root: &Path, id: &str, label: &str, report: &CheckReport) {
    let failed: Vec<String> = report
        .findings
        .iter()
        .filter(|f| f.status == Status::Fail)
        .map(|f| match &f.evidence {
            Some(e) => format!("{}: {}", f.check, e),
            None => format!("{}: {}", f.check, f.title),
        })
        .collect();
    let hint = report
        .findings
        .iter()
        .find(|f| f.status == Status::Fail)
        .and_then(|f| f.fix.clone());
    let ok = report.ok();
    let message = if ok {
        format!("{label} checks passed")
    } else {
        format!("{label} checks failed: {}", failed.join("; "))
    };
    record_event(
        root,
        id,
        &HealthEvent {
            t: util::now_iso(),
            kind: "check".into(),
            ok: Some(ok),
            check: Some(label.into()),
            message: Some(message),
            hint,
            failed: if failed.is_empty() {
                None
            } else {
                Some(failed)
            },
            ..Default::default()
        },
    );
}

/// Without the dashboard's live process map (CLI `doctor`/`health`), infer a
/// running site from its last lifecycle event plus the live port: a started
/// site whose port is bound is serving even if another process owns it.
pub fn appears_running(root: &Path, id: &str, port: u16) -> bool {
    if !util::port_bound(port) {
        return false;
    }
    let events = load_events(root, id);
    let last = events.iter().rev().find(|e| {
        matches!(
            e.kind.as_str(),
            "started" | "stop" | "start_failed" | "crash" | "serve_failed" | "proxy_exited"
        )
    });
    matches!(last.map(|e| e.kind.as_str()), Some("started"))
}

/// Evaluate one site from its persisted events, stderr log and live runtime
/// state. `running` comes from the authoritative supervisor map (or from
/// `appears_running` for CLI reads).
pub fn evaluate(
    root: &Path,
    id: &str,
    port: u16,
    running: bool,
    pid: Option<u32>,
    structural: Vec<Issue>,
) -> SiteHealth {
    let events = load_events(root, id);
    let port_listening = util::port_bound(port);
    let mut health = SiteHealth {
        id: id.to_string(),
        port,
        running,
        pid,
        port_listening,
        ..Default::default()
    };

    let mut last_lifecycle: Option<String> = None;
    let mut last_serve: Option<String> = None;
    let mut last_start_failed: Option<(String, String, Option<String>)> = None;
    let mut event_error: Option<LastError> = None;
    let mut check_failure: Option<CheckSnapshot> = None;

    for ev in &events {
        match ev.kind.as_str() {
            "start" => {
                health.last_start_at = Some(ev.t.clone());
                if let Some(s) = &ev.serve {
                    last_serve = Some(s.clone());
                }
                if let Some(p) = ev.pid {
                    health.pid = Some(p);
                }
                last_lifecycle = Some("start".into());
            }
            "started" => {
                health.last_started_at = Some(ev.t.clone());
                if health.last_start_at.is_none() {
                    health.last_start_at = Some(ev.t.clone());
                }
                if let Some(s) = &ev.serve {
                    last_serve = Some(s.clone());
                }
                if let Some(p) = ev.pid {
                    health.pid = Some(p);
                }
                last_lifecycle = Some("started".into());
                last_start_failed = None;
            }
            "restart" => {
                health.restart_count = health.restart_count.saturating_add(1);
                health.last_restart_at = Some(ev.t.clone());
            }
            "stop" => {
                health.last_stop_at = Some(ev.t.clone());
                last_lifecycle = Some("stop".into());
            }
            "start_failed" => {
                let message = ev
                    .message
                    .clone()
                    .unwrap_or_else(|| "start failed".to_string());
                last_lifecycle = Some("start_failed".into());
                last_start_failed = Some((ev.t.clone(), message.clone(), ev.hint.clone()));
                event_error = Some(LastError {
                    at: ev.t.clone(),
                    message,
                    source: Some("start".into()),
                });
            }
            "crash" => {
                let reason = ev
                    .message
                    .clone()
                    .unwrap_or_else(|| "process exited unexpectedly".to_string());
                let label = exit_label(ev.exit_code, ev.signal);
                last_lifecycle = Some("crash".into());
                health.crash = Some(CrashInfo {
                    at: ev.t.clone(),
                    reason: reason.clone(),
                    exit_code: ev.exit_code,
                    signal: ev.signal,
                    hint: ev.hint.clone(),
                });
                event_error = Some(LastError {
                    at: ev.t.clone(),
                    message: format!("{reason} ({label})"),
                    source: Some("crash".into()),
                });
            }
            "serve_failed" | "proxy_exited" => {
                let message = ev.message.clone().unwrap_or_else(|| ev.kind.clone());
                last_lifecycle = Some(ev.kind.clone());
                event_error = Some(LastError {
                    at: ev.t.clone(),
                    message,
                    source: Some(ev.kind.clone()),
                });
            }
            "check" => {
                let failed = ev.failed.clone().unwrap_or_default();
                let ok = ev.ok.unwrap_or(failed.is_empty());
                let snap = CheckSnapshot {
                    at: ev.t.clone(),
                    ok,
                    kind: ev.check.clone().unwrap_or_else(|| "check".into()),
                    message: ev.message.clone(),
                    hint: ev.hint.clone(),
                    failed,
                };
                if ok {
                    check_failure = None;
                } else {
                    check_failure = Some(snap.clone());
                }
                health.last_check = Some(snap);
            }
            _ => {}
        }
    }

    // stderr from spawned processes is the most concrete runtime error; keep
    // whichever of the structured event or log line is newer.
    if let Some(stderr) = last_log_error(root, id) {
        let replace = match &event_error {
            None => true,
            Some(cur) => stderr.at >= cur.at,
        };
        if replace {
            event_error = Some(stderr);
        }
    }
    health.last_error = event_error;

    let mut issues = structural;

    if running && !port_listening {
        issues.push(
            Issue::error(
                "port_not_listening",
                format!("port {port} is not listening although the site is marked running"),
            )
            .site(id)
            .hint(Some(format!(
                "restart the site; if it keeps failing read `sitebox logs {id}`"
            ))),
        );
    }
    if !running && port_listening {
        issues.push(
            Issue::error(
                "port_occupied",
                format!("port {port} is in use while the site is stopped"),
            )
            .site(id)
            .hint(Some(format!(
                "another process or an orphan from a previous dashboard run is bound to port {port}"
            ))),
        );
    }
    if !running && last_lifecycle.as_deref() == Some("crash") {
        if let Some(c) = &health.crash {
            let code = if last_serve.as_deref() == Some("node") {
                "node_crashed"
            } else {
                "process_crashed"
            };
            let message = format!("{} ({})", c.reason, exit_label(c.exit_code, c.signal));
            issues.push(
                Issue::error(code, message)
                    .site(id)
                    .at(Some(c.at.clone()))
                    .hint(c.hint.clone()),
            );
        }
    }
    if !running && last_lifecycle.as_deref() == Some("start_failed") {
        if let Some((at, message, hint)) = last_start_failed {
            issues.push(
                Issue::error("start_failed", message)
                    .site(id)
                    .at(Some(at))
                    .hint(hint),
            );
        }
    }
    if !running
        && matches!(
            last_lifecycle.as_deref(),
            Some("serve_failed") | Some("proxy_exited")
        )
    {
        if let Some(err) = &health.last_error {
            let code = last_lifecycle
                .clone()
                .unwrap_or_else(|| "serve_failed".into());
            issues.push(
                Issue::error(&code, err.message.clone())
                    .site(id)
                    .at(Some(err.at.clone())),
            );
        }
    }
    if let Some(cf) = &check_failure {
        issues.push(
            Issue::error(
                "check_failed",
                cf.message
                    .clone()
                    .unwrap_or_else(|| format!("{} checks failed", cf.kind)),
            )
            .site(id)
            .at(Some(cf.at.clone()))
            .hint(cf.hint.clone()),
        );
    }

    // One issue per (code, message): config and runtime can describe the same
    // missing folder, and the operator only needs to read it once.
    let mut seen = BTreeSet::new();
    issues.retain(|i| seen.insert((i.code.clone(), i.message.clone())));
    health.issues = issues;
    health.reasons = health.issues.iter().map(|i| i.message.clone()).collect();

    health.state = if running {
        if !port_listening {
            "port_down".into()
        } else {
            "running".into()
        }
    } else if last_lifecycle.as_deref() == Some("crash") {
        "crashed".into()
    } else if matches!(
        last_lifecycle.as_deref(),
        Some("start_failed") | Some("serve_failed") | Some("proxy_exited")
    ) {
        "failed".into()
    } else {
        "stopped".into()
    };
    health.healthy =
        health.state == "running" && !health.issues.iter().any(|i| i.severity == "error");
    health
}

fn exit_label(code: Option<i32>, signal: Option<i32>) -> String {
    match (code, signal) {
        (Some(c), _) => format!("exit code {c}"),
        (None, Some(s)) => format!("signal {s}"),
        _ => "unknown exit".into(),
    }
}

fn last_log_error(root: &Path, id: &str) -> Option<LastError> {
    let body = read_tail(
        &root.join("logs").join(format!("{id}.jsonl")),
        LOG_TAIL_BYTES,
    )?;
    let mut out = None;
    for line in body.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if v.get("stream").and_then(|s| s.as_str()) != Some("err") {
            continue;
        }
        let msg = v.get("text").and_then(|t| t.as_str()).unwrap_or("").trim();
        if msg.is_empty() {
            continue;
        }
        out = Some(LastError {
            at: v
                .get("t")
                .and_then(|t| t.as_str())
                .unwrap_or("")
                .to_string(),
            message: msg.to_string(),
            source: Some("stderr".into()),
        });
    }
    out
}

fn read_tail(path: &Path, max: u64) -> Option<String> {
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let start = len.saturating_sub(max);
    if start > 0 {
        f.seek(SeekFrom::Start(start)).ok()?;
    }
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).ok()?;
    let mut text = String::from_utf8_lossy(&buf).into_owned();
    if start > 0 {
        let cut = text.find('\n')?;
        text = text[cut + 1..].to_string();
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checks::Finding;
    use std::net::TcpListener;

    fn temp_root(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "sbx-obs-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    /// A port nothing is listening on (bind then release).
    fn free_port() -> u16 {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let p = l.local_addr().unwrap().port();
        drop(l);
        p
    }

    fn push(root: &Path, id: &str, ev: HealthEvent) {
        record_event(root, id, &ev);
    }

    #[test]
    fn restart_and_node_crash_reasons_aggregate() {
        let root = temp_root("crash");
        let id = "demo";
        let port = free_port();
        let start = || HealthEvent {
            serve: Some("node".into()),
            ..HealthEvent::new("start")
        };
        let started = || HealthEvent {
            serve: Some("node".into()),
            ..HealthEvent::new("started")
        };
        push(&root, id, start());
        push(&root, id, started());
        push(&root, id, HealthEvent::new("restart"));
        push(&root, id, HealthEvent::new("stop"));
        push(&root, id, start());
        push(&root, id, started());
        push(
            &root,
            id,
            HealthEvent {
                t: util::now_iso(),
                kind: "crash".into(),
                message: Some("node process exited unexpectedly".into()),
                exit_code: Some(1),
                hint: Some("read logs".into()),
                ..Default::default()
            },
        );

        let h = evaluate(&root, id, port, false, None, vec![]);
        assert_eq!(h.state, "crashed");
        assert!(!h.healthy);
        assert_eq!(h.restart_count, 1);
        assert!(h.last_restart_at.is_some());
        let crash = h.crash.expect("crash info");
        assert_eq!(crash.exit_code, Some(1));
        assert_eq!(crash.hint.as_deref(), Some("read logs"));
        assert!(h
            .issues
            .iter()
            .any(|i| i.code == "node_crashed" && i.message.contains("exit code 1")));
        assert!(h
            .last_error
            .as_ref()
            .map(|e| e.message.contains("exit code 1"))
            .unwrap_or(false));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn stderr_last_error_and_running_state() {
        let root = temp_root("stderr");
        let id = "demo";
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        push(&root, id, HealthEvent::new("start"));
        push(&root, id, HealthEvent::new("started"));
        let logs = root.join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::write(
            logs.join(format!("{id}.jsonl")),
            format!(
                "{}\n{}\n",
                serde_json::json!({"t":"2026-01-01T00:00:00.000Z","stream":"out","text":"listening"}),
                serde_json::json!({"t":"2026-01-01T00:00:01.000Z","stream":"err","text":"Error: boom"})
            ),
        )
        .unwrap();

        let h = evaluate(&root, id, port, true, Some(123), vec![]);
        assert_eq!(h.state, "running");
        assert!(h.port_listening);
        assert!(h.healthy);
        assert_eq!(h.pid, Some(123));
        let err = h.last_error.expect("last error");
        assert_eq!(err.message, "Error: boom");
        assert_eq!(err.source.as_deref(), Some("stderr"));
        drop(listener);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn running_without_listener_is_port_down() {
        let root = temp_root("portdown");
        let id = "demo";
        let port = free_port();
        push(&root, id, HealthEvent::new("start"));
        push(&root, id, HealthEvent::new("started"));

        let h = evaluate(&root, id, port, true, None, vec![]);
        assert_eq!(h.state, "port_down");
        assert!(!h.healthy);
        assert!(h.issues.iter().any(|i| i.code == "port_not_listening"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn stopped_site_with_bound_port_is_flagged() {
        let root = temp_root("occupied");
        let id = "demo";
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        push(&root, id, HealthEvent::new("start"));
        push(&root, id, HealthEvent::new("started"));
        push(&root, id, HealthEvent::new("stop"));

        let h = evaluate(&root, id, port, false, None, vec![]);
        assert_eq!(h.state, "stopped");
        assert!(h.issues.iter().any(|i| i.code == "port_occupied"));
        drop(listener);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn check_failure_is_aggregated_and_cleared_by_pass() {
        let root = temp_root("check");
        let id = "demo";
        let port = free_port();
        let mut rep = CheckReport::new(id);
        rep.push(Finding {
            check: "SB003".into(),
            status: Status::Fail,
            title: "every <img> has width/height".into(),
            file: Some("public/index.html".into()),
            evidence: Some("1 image missing dimensions".into()),
            fix: Some("add intrinsic width/height".into()),
        });
        record_check(&root, id, "static", &rep);

        let h = evaluate(&root, id, port, false, None, vec![]);
        let snap = h.last_check.clone().expect("last check");
        assert!(!snap.ok);
        assert_eq!(snap.failed, vec!["SB003: 1 image missing dimensions"]);
        assert!(h.issues.iter().any(|i| i.code == "check_failed"));
        assert_eq!(
            h.issues
                .iter()
                .find(|i| i.code == "check_failed")
                .unwrap()
                .hint
                .as_deref(),
            Some("add intrinsic width/height")
        );

        let mut pass = CheckReport::new(id);
        pass.push(Finding {
            check: "SB003".into(),
            status: Status::Pass,
            title: "every <img> has width/height".into(),
            file: None,
            evidence: None,
            fix: None,
        });
        record_check(&root, id, "static", &pass);
        let h2 = evaluate(&root, id, port, false, None, vec![]);
        assert!(h2.last_check.as_ref().unwrap().ok);
        assert!(!h2.issues.iter().any(|i| i.code == "check_failed"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn appears_running_uses_lifecycle_and_port() {
        let root = temp_root("infer");
        let id = "demo";
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(!appears_running(&root, id, port));
        push(&root, id, HealthEvent::new("start"));
        push(&root, id, HealthEvent::new("started"));
        assert!(appears_running(&root, id, port));
        push(&root, id, HealthEvent::new("stop"));
        assert!(!appears_running(&root, id, port));
        drop(listener);
        let _ = std::fs::remove_dir_all(&root);
    }
}
