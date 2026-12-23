//! `sitebox` — the agent-facing CLI.
//!
//! Every command answers JSON with `--json`, and exit codes are stable:
//!   0  ok
//!   1  operational failure (missing site, build failed, deploy mismatch)
//!   2  checks ran and failed (the work is not done)
//!   64 bad usage

use anyhow::Result;
use clap::{Parser, Subcommand};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sitebox_rs::checks;
use sitebox_rs::dashboard::{self, DashState};
use sitebox_rs::manifest::Manifest;
use sitebox_rs::serve::{self, ServeState};
use sitebox_rs::supervisor::{self, Supervisor};
use sitebox_rs::tool_registry::{self, CoreOp};

#[derive(Parser, Debug)]
#[command(name = "sitebox", version, about = "Agent-native engine for SiteBox")]
struct Cli {
    /// SiteBox root (defaults to $SITEBOX_ROOT or ~/sitebox)
    #[arg(long, global = true, env = "SITEBOX_ROOT")]
    root: Option<PathBuf>,
    /// Machine-readable output
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Import the Node registry into manifests, without touching the source.
    Import {
        #[arg(long)]
        source: PathBuf,
        #[arg(long)]
        work: PathBuf,
    },
    /// Snapshot hashes and sizes for the site set (P0 golden fixtures).
    Golden {
        #[arg(long)]
        source: PathBuf,
        #[arg(long)]
        out: PathBuf,
        /// Comma-separated ids (default: every registered site)
        #[arg(long)]
        ids: Option<String>,
    },
    /// Print the JSON Schema of sitebox.toml.
    Schema,
    /// List sites with manifest/running status.
    List,
    /// Print one manifest.
    Get {
        id: String,
    },
    /// Run the static check catalog.
    Check {
        id: String,
        /// Also run HTTP checks against the site's port.
        #[arg(long)]
        http: bool,
    },
    /// Run HTTP checks, starting the site for the duration if needed.
    Verify {
        id: String,
        #[arg(long, default_value_t = true)]
        auto_start: bool,
        /// Check this base URL instead of the manifest port (e.g. a test listener)
        #[arg(long)]
        url: Option<String>,
    },
    /// Show the pipeline and which steps would run.
    Plan {
        id: String,
    },
    /// Run the pipeline.
    Build {
        id: String,
        #[arg(long)]
        step: Option<String>,
        #[arg(long)]
        force: bool,
    },
    /// Serve one site's public folder.
    Serve {
        id: String,
        #[arg(long)]
        port: Option<u16>,
    },
    /// Start / stop / restart through the in-process supervisor.
    Up {
        id: String,
    },
    Down {
        id: String,
    },
    Restart {
        id: String,
    },
    /// Read the last log lines.
    Logs {
        id: String,
        #[arg(short = 'n', long, default_value_t = 50)]
        lines: usize,
    },
    /// Mirror a site's public folder and verify hashes.
    Deploy {
        id: String,
        #[arg(long)]
        to: String,
        #[arg(long)]
        dry_run: bool,
    },
    /// Registry ↔ folders ↔ manifests ↔ ports, plus per-site health issues.
    Doctor,
    /// Per-site health, crash/restart reasons and doctor issues.
    Health {
        /// Site id (omit for all sites)
        id: Option<String>,
    },
    /// Scaffold and register a new static site.
    New {
        id: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        port: u16,
        #[arg(long, default_value = "")]
        description: String,
    },
    /// Port availability.
    Ports {
        #[command(subcommand)]
        cmd: PortsCmd,
    },
    /// Run the negative controls that prove each check can fail.
    SelfTest,
    /// Run the Rust dashboard API + the existing UI.
    Dashboard {
        #[arg(long)]
        port: Option<u16>,
        #[arg(long)]
        ui: Option<PathBuf>,
    },
}

#[derive(Subcommand, Debug)]
enum PortsCmd {
    Check { port: u16 },
}

fn home_root() -> PathBuf {
    std::env::var("HOME")
        .map(|h| PathBuf::from(h).join("sitebox"))
        .unwrap_or_else(|_| PathBuf::from("/home/l2s/sitebox"))
}

fn main() {
    let cli = Cli::parse();
    let root = cli.root.clone().unwrap_or_else(home_root);
    let rt = match tokio::runtime::Runtime::new() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
    };
    let code = match rt.block_on(run(cli, root)) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {e:#}");
            1
        }
    };
    std::process::exit(code);
}

async fn run(cli: Cli, root: PathBuf) -> Result<i32> {
    let json_out = cli.json;
    let sup = Arc::new(Supervisor::new(root.clone()));
    let call = |op: CoreOp, args: Value| {
        let root = root.clone();
        let sup = sup.clone();
        async move { tool_registry::invoke_core(&root, &sup, op, &args).await }
    };
    match cli.cmd {
        Cmd::Import { source, work } => {
            let v = call(
                CoreOp::Import,
                json!({
                    "source": source.to_string_lossy(),
                    "work": work.to_string_lossy(),
                }),
            )
            .await?;
            print_value(&v, json_out);
            Ok(0)
        }
        Cmd::Golden { source, out, ids } => {
            let v = call(
                CoreOp::Golden,
                json!({
                    "source": source.to_string_lossy(),
                    "out": out.to_string_lossy(),
                    "ids": ids,
                }),
            )
            .await?;
            print_value(&v, json_out);
            Ok(0)
        }
        Cmd::Schema => {
            let s = call(CoreOp::Schema, json!({})).await?;
            println!("{}", serde_json::to_string_pretty(&s)?);
            Ok(0)
        }
        Cmd::List => {
            let v = call(CoreOp::List, json!({})).await?;
            print_sites(&v, json_out)?;
            Ok(0)
        }
        Cmd::Get { id } => {
            let v = call(CoreOp::Get, json!({"id": id})).await?;
            print_value(&v, json_out);
            Ok(0)
        }
        Cmd::Check { id, http } => {
            let m = load(&root, &id)?;
            let rep = tool_registry::run_check(&root, &m, http).await?;
            print_report(&rep, json_out)?;
            Ok(if rep.ok() { 0 } else { 2 })
        }
        Cmd::Verify {
            id,
            auto_start,
            url,
        } => {
            let m = load(&root, &id)?;
            let rep = tool_registry::run_verify(
                &root,
                sup.as_ref(),
                &m,
                auto_start,
                url.as_deref(),
            )
            .await?;
            print_report(&rep, json_out)?;
            Ok(if rep.ok() { 0 } else { 2 })
        }
        Cmd::Plan { id } => {
            let v = call(CoreOp::Plan, json!({"id": id})).await?;
            print_value(&v, json_out);
            Ok(0)
        }
        Cmd::Build { id, step, force } => {
            let v = call(
                CoreOp::Build,
                json!({"id": id, "step": step, "force": force}),
            )
            .await?;
            let failed = v
                .as_array()
                .map(|a| {
                    a.iter()
                        .any(|r| r["status"] == "fail" || r["status"] == "blocked")
                })
                .unwrap_or(false);
            print_value(&v, json_out);
            Ok(if failed { 1 } else { 0 })
        }
        Cmd::Serve { id, port } => {
            let m = load(&root, &id)?;
            let state = ServeState {
                root: m.public_dir(&root),
                site_id: m.site.id.clone(),
                api_upstream: m.site.api_upstream.clone(),
                client: reqwest::Client::new(),
                // `sitebox serve` is a standalone site process with no
                // dashboard to call home, so no launcher is injected.
                sols: None,
            };
            let port = port.unwrap_or(m.site.port);
            serve::serve(port, state).await?;
            Ok(0)
        }
        Cmd::Up { id } => {
            let r = call(CoreOp::Up, json!({"id": id})).await?;
            print_value(&r, json_out);
            Ok(if r["ok"].as_bool().unwrap_or(false) {
                0
            } else {
                1
            })
        }
        Cmd::Down { id } => {
            let _ = call(CoreOp::Down, json!({"id": id})).await?;
            println!(
                "{id}: stopped (note: a cold CLI start cannot stop a process owned by siteboxd)"
            );
            Ok(0)
        }
        Cmd::Restart { id } => {
            let r = call(CoreOp::Restart, json!({"id": id})).await?;
            print_value(&r, json_out);
            Ok(if r["ok"].as_bool().unwrap_or(false) {
                0
            } else {
                1
            })
        }
        Cmd::Logs { id, lines } => cmd_logs(&root, &id, lines, json_out),
        Cmd::Deploy { id, to, dry_run } => {
            let v = call(
                CoreOp::Deploy,
                json!({"id": id, "to": to, "dry_run": dry_run}),
            )
            .await?;
            print_value(&v, json_out);
            Ok(0)
        }
        Cmd::Doctor => {
            let v = call(CoreOp::Doctor, json!({})).await?;
            print_value(&v, json_out);
            Ok(if v["ok"].as_bool().unwrap_or(false) {
                0
            } else {
                2
            })
        }
        Cmd::Health { id } => {
            let v = call(CoreOp::Health, json!({ "id": id })).await?;
            let unhealthy = if v.get("sites").is_some() {
                v["sites"]
                    .as_array()
                    .map(|sites| sites.iter().any(|s| s["healthy"] == json!(false)))
                    .unwrap_or(false)
            } else {
                v["healthy"] == json!(false)
            };
            if json_out {
                println!("{}", serde_json::to_string_pretty(&v)?);
            } else if let Some(sites) = v["sites"].as_array() {
                for h in sites {
                    print_health(h);
                }
                println!(
                    "\n{} site(s) under {}",
                    v["count"],
                    v.get("root").and_then(|r| r.as_str()).unwrap_or("")
                );
            } else {
                print_health(&v);
            }
            Ok(if unhealthy { 2 } else { 0 })
        }
        Cmd::New {
            id,
            name,
            port,
            description,
        } => {
            let v = call(
                CoreOp::New,
                json!({"id": id, "name": name, "port": port, "description": description}),
            )
            .await?;
            print_value(&v, json_out);
            Ok(0)
        }
        Cmd::Ports {
            cmd: PortsCmd::Check { port },
        } => {
            let v = call(CoreOp::PortsCheck, json!({"port": port})).await?;
            print_value(&v, json_out);
            Ok(0)
        }
        Cmd::SelfTest => {
            let r = call(CoreOp::SelfTest, json!({})).await?;
            let failed = r
                .as_array()
                .map(|a| a.iter().filter(|f| f["status"] == "fail").count())
                .unwrap_or(0);
            print_value(&r, json_out);
            Ok(if failed == 0 { 0 } else { 2 })
        }
        Cmd::Dashboard { port, ui } => {
            let port = port.unwrap_or(4445);
            let ui = ui.unwrap_or_else(|| root.join("dashboard/public"));
            let client = reqwest::Client::new();
            let studio =
                sitebox_rs::studio::StudioState::new(root.clone(), sup.clone(), client.clone());
            let state = DashState {
                root: root.clone(),
                ui,
                sup,
                client,
                registry_error: Default::default(),
                studio,
            };
            dashboard::serve(port, state).await?;
            Ok(0)
        }
    }
}

fn load(root: &Path, id: &str) -> Result<Manifest> {
    supervisor::load_manifest(root, id)
}

fn print_value(v: &Value, _json_out: bool) {
    println!("{}", serde_json::to_string_pretty(v).unwrap_or_default());
}

fn print_report(rep: &checks::CheckReport, json_out: bool) -> Result<()> {
    if json_out {
        println!("{}", serde_json::to_string_pretty(rep)?);
        return Ok(());
    }
    for f in &rep.findings {
        let mark = match f.status {
            checks::Status::Pass => "PASS",
            checks::Status::Fail => "FAIL",
            checks::Status::Skip => "SKIP",
            checks::Status::Info => "INFO",
        };
        println!("{mark}  {:<6} {}", f.check, f.title);
        if let Some(e) = &f.evidence {
            if f.status != checks::Status::Pass {
                println!("        evidence: {e}");
            }
        }
        if let Some(fix) = &f.fix {
            if f.status == checks::Status::Fail {
                println!("        fix: {fix}");
            }
        }
    }
    println!(
        "\n{}  passed={} failed={} skipped={}",
        rep.site, rep.passed, rep.failed, rep.skipped
    );
    Ok(())
}

fn print_sites(v: &Value, json_out: bool) -> Result<()> {
    if json_out {
        println!("{}", serde_json::to_string_pretty(v)?);
        return Ok(());
    }
    for s in v["sites"].as_array().cloned().unwrap_or_default() {
        if s["manifest"] == false {
            println!(
                "{:<18} {}",
                "INVALID",
                s["error"].as_str().unwrap_or("manifest error")
            );
            continue;
        }
        println!(
            "{:<18} {:<22} :{:<5} {:<7} {:<9} {}",
            s["id"].as_str().unwrap_or("?"),
            s["name"].as_str().unwrap_or(""),
            s["port"],
            s["serve"].as_str().unwrap_or(""),
            s["state"].as_str().unwrap_or(""),
            if s["public_exists"].as_bool().unwrap_or(false) {
                ""
            } else {
                "PUBLIC MISSING"
            }
        );
        if let Some(issues) = s["issues"].as_array() {
            for issue in issues {
                println!(
                    "    {}: {}",
                    issue["code"].as_str().unwrap_or("issue"),
                    issue["message"].as_str().unwrap_or("")
                );
            }
        }
    }
    println!("\n{} site(s) under {}", v["count"], v.get("root").and_then(|r| r.as_str()).unwrap_or(""));
    Ok(())
}

fn print_health(h: &Value) {
    let restarts = h["restart_count"].as_u64().unwrap_or(0);
    let restarts = if restarts > 0 {
        format!(" restarts={restarts}")
    } else {
        String::new()
    };
    println!(
        "{:<18} {:<9} port={} {}healthy={}{}",
        h["id"].as_str().unwrap_or("?"),
        h["state"].as_str().unwrap_or(""),
        h["port"],
        if h["port_listening"].as_bool().unwrap_or(false) {
            "listening "
        } else {
            "down "
        },
        h["healthy"].as_bool().unwrap_or(false),
        restarts
    );
    if let Some(err) = h.get("last_error").filter(|v| !v.is_null()) {
        println!(
            "    last error ({}): {}",
            err["source"].as_str().unwrap_or("error"),
            err["message"].as_str().unwrap_or("")
        );
    }
    if let Some(issues) = h["issues"].as_array() {
        for issue in issues {
            println!(
                "    {}: {}",
                issue["code"].as_str().unwrap_or("issue"),
                issue["message"].as_str().unwrap_or("")
            );
            if let Some(hint) = issue["hint"].as_str() {
                println!("        fix: {hint}");
            }
        }
    }
}

fn cmd_logs(root: &Path, id: &str, lines: usize, json_out: bool) -> Result<i32> {
    let all = tool_registry::read_log_file(root, id)?;
    let take: Vec<Value> = all.iter().rev().take(lines).rev().cloned().collect();
    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({"id": id, "lines": take}))?
        );
    } else {
        for l in &take {
            println!(
                "{} [{}] {}",
                l["t"].as_str().unwrap_or(""),
                l["stream"].as_str().unwrap_or(""),
                l["text"].as_str().unwrap_or("")
            );
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;
    use std::collections::BTreeSet;

    fn leaf_commands(cmd: &clap::Command, prefix: &str, out: &mut BTreeSet<String>) {
        let subs: Vec<&clap::Command> = cmd
            .get_subcommands()
            .filter(|c| c.get_name() != "help")
            .collect();
        if subs.is_empty() {
            if !prefix.is_empty() {
                out.insert(prefix.to_string());
            }
            return;
        }
        for sub in subs {
            let next = if prefix.is_empty() {
                sub.get_name().to_string()
            } else {
                format!("{prefix} {}", sub.get_name())
            };
            leaf_commands(sub, &next, out);
        }
    }

    fn find_leaf<'a>(cmd: &'a clap::Command, path: &str) -> &'a clap::Command {
        let mut cur = cmd;
        for part in path.split(' ') {
            cur = cur
                .get_subcommands()
                .find(|c| c.get_name() == part)
                .unwrap_or_else(|| panic!("missing clap subcommand `{part}` in `{path}`"));
        }
        cur
    }

    #[test]
    fn cli_subcommands_match_canonical_registry() {
        let cmd = Cli::command();
        let mut actual = BTreeSet::new();
        leaf_commands(&cmd, "", &mut actual);
        let expected: BTreeSet<String> = tool_registry::cli_commands()
            .into_iter()
            .map(str::to_string)
            .collect();
        assert_eq!(actual, expected, "CLI subcommands drifted from tool_registry");

        for spec in tool_registry::specs() {
            let Some(path) = spec.cli else { continue };
            let clap_cmd = find_leaf(&cmd, path);
            let actual_args: BTreeSet<String> = clap_cmd
                .get_arguments()
                .filter_map(|a| {
                    let id = a.get_id().as_str();
                    if matches!(id, "help" | "version" | "root" | "json") {
                        None
                    } else {
                        Some(id.to_string())
                    }
                })
                .collect();
            let expected_args: BTreeSet<String> = spec
                .args
                .iter()
                .filter(|a| a.cli)
                .map(|a| a.name.to_string())
                .collect();
            assert_eq!(
                actual_args, expected_args,
                "CLI arguments for `{path}` drifted from tool_registry"
            );
        }
    }
}
