//! Pipeline planning and execution.
//!
//! The order is load-bearing: a step that reads an earlier step's output must
//! run after it. The engine enforces that by refusing to run a step whose
//! declared inputs do not exist (unless the step produces them), and by
//! fingerprinting inputs so a stale output is visible instead of silently
//! reused.

use anyhow::{bail, Result};
use serde::Serialize;
use std::path::{Path, PathBuf};

use crate::assets::{self, AssetRules};
use crate::manifest::{Manifest, PipelineStep};
use crate::util;

#[derive(Debug, Clone, Serialize)]
pub struct StepPlan {
    pub name: String,
    pub kind: String,
    pub command: Option<String>,
    pub inputs: Vec<String>,
    pub outputs: Vec<String>,
    pub inputs_ready: bool,
    pub missing_inputs: Vec<String>,
    pub fingerprint: String,
    pub changed: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct StepResult {
    pub name: String,
    pub status: String,
    pub ms: u128,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<String>,
}

fn fingerprint(site_dir: &Path, step: &PipelineStep) -> String {
    let mut parts: Vec<String> = Vec::new();
    for i in &step.inputs {
        let p = site_dir.join(i);
        if p.is_file() {
            if let Ok(h) = util::sha256_file(&p) {
                parts.push(format!("{i}:{h}"));
            }
        } else if p.is_dir() {
            let mut acc = Vec::new();
            for e in walkdir::WalkDir::new(&p).max_depth(4).sort_by_file_name() {
                let Ok(e) = e else { continue };
                if e.file_type().is_file() {
                    let rel = e.path().strip_prefix(site_dir).unwrap_or(e.path());
                    if let Ok(h) = util::sha256_file(e.path()) {
                        acc.push(format!("{}:{}", rel.display(), h));
                    }
                }
            }
            parts.push(format!(
                "{i}[{h}]",
                h = util::sha256_bytes(acc.join(",").as_bytes())
            ));
        }
    }
    if let Some(r) = &step.rules {
        parts.push(format!("rules:{r}"));
    }
    // The command itself is part of the contract: editing a generator must
    // invalidate the step even when its declared inputs did not change.
    if let Some(run) = &step.run {
        parts.push(format!("run:{run}"));
    }
    if let Some(kind) = &step.kind {
        parts.push(format!("kind:{kind}"));
    }
    util::sha256_bytes(parts.join("|").as_bytes())
}

pub fn plan(m: &Manifest, root: &Path) -> Result<Vec<StepPlan>> {
    let site_dir = m.site_dir(root);
    let fp_path = site_dir.join(".sitebox/fingerprints.json");
    let stored: std::collections::BTreeMap<String, String> = if fp_path.is_file() {
        serde_json::from_str(&std::fs::read_to_string(&fp_path)?).unwrap_or_default()
    } else {
        Default::default()
    };

    let mut out = Vec::new();
    let mut produced: Vec<String> = Vec::new();
    for step in &m.pipeline {
        let mut missing = Vec::new();
        for i in &step.inputs {
            if !site_dir.join(i).exists() && !produced.iter().any(|p| p == i) {
                missing.push(i.clone());
            }
        }
        let fp = fingerprint(&site_dir, step);
        let changed = stored.get(&step.name) != Some(&fp);
        out.push(StepPlan {
            name: step.name.clone(),
            kind: step.kind.clone().unwrap_or_else(|| "run".into()),
            command: step.run.clone(),
            inputs: step.inputs.clone(),
            outputs: step.outputs.clone(),
            inputs_ready: missing.is_empty(),
            missing_inputs: missing,
            fingerprint: fp,
            changed,
        });
        produced.extend(step.outputs.iter().cloned());
    }
    Ok(out)
}

pub fn apply(
    m: &Manifest,
    root: &Path,
    force: bool,
    only: Option<&str>,
) -> Result<Vec<StepResult>> {
    let site_dir = m.site_dir(root);
    let plans = plan(m, root)?;
    let fp_path = site_dir.join(".sitebox/fingerprints.json");
    let mut stored: std::collections::BTreeMap<String, String> = if fp_path.is_file() {
        serde_json::from_str(&std::fs::read_to_string(&fp_path)?).unwrap_or_default()
    } else {
        Default::default()
    };
    let mut results = Vec::new();

    for (step, p) in m.pipeline.iter().zip(plans.iter()) {
        if let Some(want) = only {
            if step.name != want {
                continue;
            }
        }
        if !p.inputs_ready {
            results.push(StepResult {
                name: step.name.clone(),
                status: "blocked".into(),
                ms: 0,
                detail: Some(format!("missing inputs: {}", p.missing_inputs.join(", "))),
                findings: vec![],
            });
            continue;
        }
        if !force && !p.changed && p.outputs.iter().all(|o| site_dir.join(o).exists()) {
            results.push(StepResult {
                name: step.name.clone(),
                status: "skip".into(),
                ms: 0,
                detail: Some("inputs unchanged".into()),
                findings: vec![],
            });
            continue;
        }

        let started = std::time::Instant::now();
        let outcome: Result<Option<String>> = match step.kind.as_deref() {
            Some("images") => run_images(step, &site_dir, root, m, force),
            Some(other) => Err(anyhow::anyhow!("unknown built-in stage `{other}`")),
            None => match &step.run {
                Some(cmd) => {
                    let (code, text) = util::run_shell(&site_dir, cmd)?;
                    if code != 0 {
                        Err(anyhow::anyhow!("exit {code}: {}", tail(&text, 12)))
                    } else {
                        Ok(Some(tail(&text, 6)))
                    }
                }
                None => Err(anyhow::anyhow!("step has neither kind nor run")),
            },
        };

        match outcome {
            Ok(detail) => {
                stored.insert(step.name.clone(), p.fingerprint.clone());
                results.push(StepResult {
                    name: step.name.clone(),
                    status: "ok".into(),
                    ms: started.elapsed().as_millis(),
                    detail,
                    findings: vec![],
                });
            }
            Err(e) => results.push(StepResult {
                name: step.name.clone(),
                status: "fail".into(),
                ms: started.elapsed().as_millis(),
                detail: Some(format!("{e:#}")),
                findings: vec![],
            }),
        }
    }

    if let Some(parent) = fp_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(fp_path, serde_json::to_string_pretty(&stored)?)?;
    Ok(results)
}

fn run_images(
    step: &PipelineStep,
    site_dir: &Path,
    root: &Path,
    m: &Manifest,
    force: bool,
) -> Result<Option<String>> {
    let input = step
        .inputs
        .first()
        .map(|s| site_dir.join(s))
        .unwrap_or_else(|| site_dir.join("assets-raw"));
    let out_rel = step
        .outputs
        .first()
        .cloned()
        .unwrap_or_else(|| format!("{}/img", m.site.public_dir));
    let out_rel = out_rel
        .strip_prefix(&format!("{}/", m.site.public_dir))
        .unwrap_or(&out_rel)
        .to_string();

    let mut rules = AssetRules {
        force,
        ..Default::default()
    };
    if let Some(toml::Value::Table(t)) = &step.rules {
        if let Some(v) = t.get("max_edge").and_then(|v| v.as_integer()) {
            rules.max_edge = v.max(1) as u32;
        }
        if let Some(v) = t.get("quality").and_then(|v| v.as_float()) {
            rules.quality = v as f32;
        }
        if let Some(v) = t.get("square_avatars").and_then(|v| v.as_bool()) {
            rules.square_avatars = v;
        }
    }
    let dims = site_dir.join("synd/dims.json");
    let rep = assets::build_assets(&input, &m.public_dir(root), &out_rel, &dims, &rules)?;
    Ok(Some(format!(
        "{} files → {} written, {} skipped, {} failed, {} → {}",
        rep.inputs,
        rep.written,
        rep.skipped,
        rep.failed,
        util::human_bytes(rep.bytes_in),
        util::human_bytes(rep.bytes_out)
    )))
}

fn tail(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

/// Build the ordered steps for a brand-new static site using the default
/// structured design (CLI/MCP callers that do not use Studio's design memory).
pub fn scaffold(
    root: &Path,
    id: &str,
    name: &str,
    port: u16,
    description: &str,
) -> Result<PathBuf> {
    scaffold_with_design(
        root,
        id,
        name,
        port,
        description,
        &crate::studio::design::default_choice(),
    )
}

/// Build a richer starter scaffold from a recorded structured design choice.
/// The generated page carries the chosen design tokens and structural markers,
/// so the design gate (`SB040`) can verify the site still respects them.
pub fn scaffold_with_design(
    root: &Path,
    id: &str,
    name: &str,
    port: u16,
    description: &str,
    design: &crate::studio::design::DesignChoice,
) -> Result<PathBuf> {
    crate::registry::validate_id(id)?;
    design.validate()?;
    let dir = root.join("sites").join(id);
    if dir.exists() {
        bail!("site folder already exists: {}", dir.display());
    }
    std::fs::create_dir_all(dir.join("public"))?;
    let m = Manifest {
        schema: crate::manifest::SCHEMA_VERSION,
        site: crate::manifest::SiteMeta {
            id: id.into(),
            name: name.into(),
            description: description.into(),
            port,
            category: "tools".into(),
            icon: "globe".into(),
            icon_color: "#4E5C6E".into(),
            path: format!("sites/{id}"),
            public_dir: "public".into(),
            serve: "static".into(),
            api_upstream: None,
            created: util::today(),
        },
        pipeline: vec![],
        checks: vec![],
    };
    m.save(&dir)?;
    std::fs::write(
        dir.join("public/index.html"),
        render_starter(design, name, description)?,
    )?;
    std::fs::write(dir.join("public/favicon.svg"), render_favicon(design))?;

    // Register it in sites.json so the dashboard sees it immediately.
    let mut cfg = crate::registry::SiteConfig::read(root).unwrap_or_default();
    if cfg.sites.iter().any(|s| s.id == id) {
        bail!("id {id} is already registered");
    }
    if cfg.sites.iter().any(|s| s.port == port) {
        bail!("port {port} is already assigned");
    }
    cfg.sites.push(crate::registry::Site {
        id: id.into(),
        name: name.into(),
        description: description.into(),
        icon: "globe".into(),
        icon_color: "#4E5C6E".into(),
        port,
        category: "tools".into(),
        url: format!("http://localhost:{port}"),
        path: format!("sites/{id}"),
        created: util::today(),
        _auto: None,
    });
    cfg.write(root)?;
    Ok(dir)
}

fn esc_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn render_favicon(design: &crate::studio::design::DesignChoice) -> String {
    let pal = crate::studio::design::palette(&design.palette)
        .unwrap_or(&crate::studio::design::PALETTES[0]);
    let mark = match design.archetype.as_str() {
        "dense-feed" => r##"<rect x="7" y="7" width="8" height="8" rx="1.5" fill="{accent}"/><rect x="17" y="7" width="8" height="8" rx="1.5" fill="{ink}"/><rect x="7" y="17" width="8" height="8" rx="1.5" fill="{ink}"/><rect x="17" y="17" width="8" height="8" rx="1.5" fill="{accent}"/>"##,
        "institutional-archive" => r##"<rect x="7" y="8" width="18" height="3" fill="{accent}"/><rect x="7" y="14" width="18" height="2" fill="{ink}"/><rect x="7" y="19" width="12" height="2" fill="{ink}"/>"##,
        "docs-shell" => r##"<rect x="7" y="7" width="6" height="18" rx="1.5" fill="{accent}"/><rect x="16" y="7" width="9" height="2.5" fill="{ink}"/><rect x="16" y="13" width="9" height="2.5" fill="{ink}"/><rect x="16" y="19" width="6" height="2.5" fill="{ink}"/>"##,
        "product-studio" => r##"<path d="M16 6l9 10-9 10-9-10z" fill="{accent}"/><circle cx="16" cy="16" r="3.5" fill="{bg}"/>"##,
        _ => r##"<rect x="8" y="7" width="16" height="4" rx="1" fill="{accent}"/><rect x="8" y="14" width="16" height="2" fill="{ink}"/><rect x="8" y="19" width="10" height="2" fill="{ink}"/>"##,
    }
    .replace("{accent}", pal.accent)
    .replace("{ink}", pal.ink)
    .replace("{bg}", pal.bg);
    format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 32 32\"><rect width=\"32\" height=\"32\" rx=\"7\" fill=\"{}\"/>{}</svg>\n",
        pal.bg, mark
    )
}

const COMMON_CSS: &str = r##"*{box-sizing:border-box}
html{color-scheme:light}
body{margin:0;background:var(--bg);color:var(--ink);font-family:var(--font-body);font-size:16px;line-height:1.6}
a{color:var(--accent);text-decoration-thickness:1px;text-underline-offset:2px}
h1,h2,h3{font-family:var(--font-display);line-height:1.15;margin:0 0 var(--space-1)}
h1{font-size:clamp(2rem,5vw,3.4rem);letter-spacing:-.01em}
h2{font-size:clamp(1.35rem,2.5vw,1.8rem)}
h3{font-size:1.15rem}
p{margin:0 0 var(--space-2);max-width:var(--measure)}
.shell{width:min(100% - 2rem,var(--container));margin-inline:auto;padding-block:var(--space-3) var(--space-4)}
.site-head{width:min(100% - 2rem,var(--container));margin-inline:auto;display:flex;flex-wrap:wrap;align-items:center;gap:var(--space-2);justify-content:space-between;padding-block:var(--space-2);border-bottom:1px solid var(--border)}
.brand{font-family:var(--font-display);font-weight:700;font-size:1.25rem;color:var(--ink);text-decoration:none}
.site-head nav{display:flex;gap:var(--space-2);font-size:.9rem}
.eyebrow{font-size:.78rem;letter-spacing:.08em;text-transform:uppercase;color:var(--muted);margin-bottom:var(--space-1)}
.lede{font-size:1.08rem;color:var(--muted);max-width:var(--measure)}
.card{background:var(--surface);border:1px solid var(--border);border-radius:12px;padding:var(--space-3)}
.muted{color:var(--muted)}
.site-foot{width:min(100% - 2rem,var(--container));margin-inline:auto;padding-block:var(--space-3);border-top:1px solid var(--border);color:var(--muted);font-size:.86rem}
@media (max-width:720px){.shell{padding-block:var(--space-2) var(--space-3)}}
"##;

fn layout_css(id: &str) -> &'static str {
    match id {
        "centered-column" => r##".shell{max-width:min(100% - 2rem,72ch);display:block}
.docs{display:block}
.docs .toc,.docs .meta{position:static;margin-bottom:var(--space-2)}
"##,
        "sticky-rail" => r##".shell{--container:76rem}
.rail,.toc,.side{position:sticky;top:var(--space-2)}
@media (max-width:760px){.rail,.toc,.side{position:static}}
"##,
        "banded-stack" => r##".shell{padding-block:var(--space-4)}
.hero,.intro,.list,.records,.features{border-block:1px solid var(--border);padding-block:var(--space-3)}
"##,
        "catalogue-grid" => r##".shell{--container:74rem}
.split,.cards,.features{grid-template-columns:repeat(auto-fit,minmax(13rem,1fr))}
"##,
        _ => r##".hero{display:grid;grid-template-columns:1.4fr .8fr;gap:var(--space-3);align-items:end;padding-bottom:var(--space-3);border-bottom:1px solid var(--border);margin-bottom:var(--space-3)}
.split{display:grid;grid-template-columns:minmax(0,1.6fr) minmax(14rem,.8fr);gap:var(--space-3);align-items:start}
@media (max-width:760px){.hero,.split{grid-template-columns:1fr}}
"##,
    }
}

fn archetype_css(id: &str) -> &'static str {
    match id {
        "dense-feed" => r##".shell{display:grid;grid-template-columns:14rem minmax(0,1fr);gap:var(--space-3);align-items:start}
@media (max-width:760px){.shell{display:block}.rail{margin-bottom:var(--space-3)}}
.feed-head{display:flex;flex-wrap:wrap;justify-content:space-between;gap:var(--space-2);align-items:end;margin-bottom:var(--space-2)}
.cards{display:grid;grid-template-columns:repeat(auto-fill,minmax(13rem,1fr));gap:var(--space-2)}
.cards .card{padding:var(--space-2);display:flex;flex-direction:column;gap:var(--space-1)}
.cards .meta{font-size:.75rem;color:var(--muted);text-transform:uppercase;letter-spacing:.05em}
.rail h2,.toc h2,.meta h2{font-size:.85rem;text-transform:uppercase;letter-spacing:.08em;color:var(--muted)}
.rail label{display:block;padding:var(--space-1) 0;border-bottom:1px solid var(--border);font-size:.9rem}
"##,
        "institutional-archive" => r##".intro{border-bottom:2px solid var(--ink);padding-bottom:var(--space-2);margin-bottom:var(--space-2)}
.records{width:100%;font-variant-numeric:tabular-nums}
.record{display:grid;grid-template-columns:5rem minmax(0,1fr) 5rem 7rem;gap:var(--space-2);padding:var(--space-1) 0;border-bottom:1px solid var(--border);align-items:baseline}
.record.head{font-size:.75rem;text-transform:uppercase;letter-spacing:.08em;color:var(--muted);border-bottom-color:var(--ink)}
.record .status{color:var(--accent);font-size:.8rem}
@media (max-width:640px){.record{grid-template-columns:4rem minmax(0,1fr)}.record .year,.record .status{display:none}}
"##,
        "docs-shell" => r##".docs{display:grid;grid-template-columns:13rem minmax(0,1fr) 12rem;gap:var(--space-3);align-items:start}
.doc h2{margin-top:var(--space-3);padding-top:var(--space-2);border-top:1px solid var(--border)}
.toc a,.meta a{display:block;padding:var(--space-1) 0;color:var(--ink);text-decoration:none;border-bottom:1px solid var(--border);font-size:.9rem}
.meta{font-size:.86rem;color:var(--muted)}
@media (max-width:860px){.docs{grid-template-columns:1fr}.toc,.meta{position:static}}
"##,
        "product-studio" => r##".hero-split{display:grid;grid-template-columns:minmax(0,1.05fr) minmax(16rem,.95fr);gap:var(--space-3);align-items:center}
.actions{display:flex;gap:var(--space-2);margin-top:var(--space-3)}
.btn{display:inline-block;background:var(--accent);color:var(--surface);padding:var(--space-1) var(--space-2);border-radius:8px;text-decoration:none;font-weight:600}
.preview{background:var(--surface);border:1px solid var(--border);border-radius:14px;padding:var(--space-2);box-shadow:0 18px 45px -32px var(--ink)}
.preview-bar{height:10px;border-radius:99px;background:var(--border);margin-bottom:var(--space-2);width:45%}
.preview-canvas{min-height:230px;border-radius:10px;background:linear-gradient(135deg,var(--bg),var(--surface));border:1px solid var(--border);display:grid;place-items:center;color:var(--muted);font-size:.85rem}
.features{display:grid;grid-template-columns:repeat(auto-fit,minmax(13rem,1fr));gap:var(--space-2);margin-top:var(--space-4)}
@media (max-width:760px){.hero-split{grid-template-columns:1fr}}
"##,
        _ => r##".hero .kicker{font-family:var(--font-display);font-size:.9rem;color:var(--accent)}
.hero-grid{display:grid;gap:var(--space-1)}
.split .lead{border-left:3px solid var(--accent)}
.side ol{margin:0;padding-left:1.2rem;display:grid;gap:var(--space-1)}
.list{margin-top:var(--space-4);display:grid;gap:var(--space-2)}
.list .row{display:grid;grid-template-columns:3rem minmax(0,1fr);gap:var(--space-2);padding-top:var(--space-2);border-top:1px solid var(--border)}
.list .num{font-family:var(--font-display);color:var(--accent)}
@media (max-width:760px){.list .row{grid-template-columns:2rem minmax(0,1fr)}}
"##,
    }
}

fn signature_css(id: &str) -> &'static str {
    match id {
        "numbered-margin" => r##".sig-numbered-margin{display:flex;gap:var(--space-2);font-family:var(--font-display);font-size:.8rem;color:var(--accent)}
.sig-numbered-margin span{padding-left:var(--space-1);border-left:1px solid var(--accent)}
"##,
        "gauge-ladder" => r##".sig-gauge{display:inline-flex;align-items:flex-end;gap:4px;height:26px}
.sig-gauge span{display:block;width:6px;background:var(--accent);border-radius:2px 2px 0 0}
.sig-gauge span:nth-child(1){height:35%}
.sig-gauge span:nth-child(2){height:55%}
.sig-gauge span:nth-child(3){height:75%}
.sig-gauge span:nth-child(4){height:100%}
"##,
        "stamp-header" => r##".sig-stamp{font-family:"Courier New",ui-monospace,monospace;font-size:.72rem;letter-spacing:.12em;color:var(--accent);border:1px solid var(--accent);padding:2px 7px;border-radius:3px;transform:rotate(-1.5deg);margin:0}
"##,
        "diagonal-band" => r##".sig-band{position:fixed;top:0;left:0;width:100%;height:9px;background:repeating-linear-gradient(135deg,var(--accent) 0 10px,var(--border) 10px 20px);z-index:5}
"##,
        _ => r##".sig-rules{height:28px;border-block:1px solid var(--border);background-image:repeating-linear-gradient(90deg,var(--border) 0 1px,transparent 1px 24px)}
"##,
    }
}

fn signature_markup(id: &str) -> &'static str {
    match id {
        "numbered-margin" => r##"<div class="sig-numbered-margin" aria-hidden="true"><span>01</span><span>02</span><span>03</span></div>"##,
        "gauge-ladder" => r##"<div class="sig-gauge" aria-hidden="true"><span></span><span></span><span></span><span></span></div>"##,
        "stamp-header" => r##"<p class="sig-stamp">SITEBOX / EDITION 01</p>"##,
        "diagonal-band" => r##"<div class="sig-band" aria-hidden="true"></div>"##,
        _ => r##"<div class="sig-rules" aria-hidden="true"></div>"##,
    }
}

fn archetype_main(id: &str, name: &str, description: &str, sig: &str) -> String {
    let n = esc_html(name);
    let d = esc_html(description);
    match id {
        "dense-feed" => format!(
            r##"<main class="shell">
  <aside class="rail card">
    <h2>Filters</h2>
    <label><input type="checkbox" checked> All items</label>
    <label><input type="checkbox"> Recent</label>
    <label><input type="checkbox"> Reference</label>
    <p class="muted">Narrow the list from the rail; keep the cards scannable.</p>
  </aside>
  <section class="feed">
    <div class="feed-head"><div><p class="eyebrow">Dense feed</p><h1>{n}</h1><p class="lede">{d}</p></div>{sig}</div>
    <div class="cards">
      <article class="card"><span class="meta">Guide · 01</span><h2>First card</h2><p>One concrete sentence about this entry.</p></article>
      <article class="card"><span class="meta">Guide · 02</span><h2>Second card</h2><p>Keep cards the same density and measure.</p></article>
      <article class="card"><span class="meta">Guide · 03</span><h2>Third card</h2><p>Use real data from the source when it exists.</p></article>
      <article class="card"><span class="meta">Guide · 04</span><h2>Fourth card</h2><p>Name the thing plainly; skip filler copy.</p></article>
      <article class="card"><span class="meta">Guide · 05</span><h2>Fifth card</h2><p>Add a filter that changes what is shown.</p></article>
      <article class="card"><span class="meta">Guide · 06</span><h2>Sixth card</h2><p>Leave room for a real image with dimensions.</p></article>
    </div>
  </section>
</main>"##
        ),
        "institutional-archive" => format!(
            r##"<main class="shell">
  <section class="intro">
    <p class="eyebrow">Catalogue</p>
    <h1>{n}</h1>
    <p class="lede">{d}</p>
    {sig}
  </section>
  <section class="records" id="sections">
    <div class="record head"><span>Ref</span><span>Record</span><span>Year</span><span>Status</span></div>
    <div class="record"><span>001</span><span><strong>First catalogue entry</strong> — one sentence naming the item.</span><span class="year">2024</span><span class="status">Open</span></div>
    <div class="record"><span>002</span><span><strong>Second catalogue entry</strong> — keep dates and names factual.</span><span class="year">2023</span><span class="status">Open</span></div>
    <div class="record"><span>003</span><span><strong>Third catalogue entry</strong> — replace with the real archive rows.</span><span class="year">2022</span><span class="status">Restricted</span></div>
  </section>
</main>"##
        ),
        "docs-shell" => format!(
            r##"<main class="shell docs">
  <nav class="toc" aria-label="Contents" id="sections">
    <h2>Contents</h2>
    <a href="#overview">Overview</a>
    <a href="#details">Details</a>
    <a href="#reference">Reference</a>
    {sig}
  </nav>
  <article class="doc">
    <p class="eyebrow">Documentation</p>
    <h1>{n}</h1>
    <p class="lede">{d}</p>
    <h2 id="overview">Overview</h2>
    <p>Explain the product in the first two sentences, then show the exact steps a reader takes.</p>
    <h2 id="details">Details</h2>
    <p>Put commands, fields and constraints here; keep paragraphs under 70 characters per line.</p>
    <h2 id="reference">Reference</h2>
    <p>Link every section from the sidebar and keep the page self-contained offline.</p>
  </article>
  <aside class="meta">
    <h2>On this page</h2>
    <p>Short notes, version and ownership live in the right rail.</p>
  </aside>
</main>"##
        ),
        "product-studio" => format!(
            r##"<main class="shell">
  <section class="hero-split">
    <div>
      <p class="eyebrow">Product studio</p>
      <h1>{n}</h1>
      <p class="lede">{d}</p>
      <div class="actions"><a class="btn" href="#sections">Open the product</a></div>
    </div>
    <div class="preview" aria-hidden="true">
      <div class="preview-bar"></div>
      <div class="preview-canvas">Live surface preview</div>
    </div>
  </section>
  <section class="features" id="sections">
    {sig}
    <article class="card"><h2>One surface</h2><p>Describe the primary interaction rather than a feature list.</p></article>
    <article class="card"><h2>Real state</h2><p>Show what changes when the operator clicks or submits.</p></article>
    <article class="card"><h2>Clear next step</h2><p>Keep one primary action visible at every width.</p></article>
  </section>
</main>"##
        ),
        _ => format!(
            r##"<main class="shell">
  <section class="hero">
    <div class="hero-grid">
      <p class="kicker">Field notes</p>
      <h1>{n}</h1>
      <p class="lede">{d}</p>
    </div>
    {sig}
  </section>
  <section class="split" id="sections">
    <article class="lead card">
      <p class="eyebrow">Lead story</p>
      <h2>The main subject</h2>
      <p>Write the one story this page exists to tell, with the concrete facts that belong to it.</p>
    </article>
    <aside class="side card">
      <h2>In this issue</h2>
      <ol>
        <li><a href="#sections">First entry</a></li>
        <li><a href="#sections">Second entry</a></li>
        <li><a href="#sections">Third entry</a></li>
      </ol>
    </aside>
  </section>
  <section class="list">
    <article class="row"><span class="num">01</span><div><h3>First entry</h3><p>Keep a clear date, subject and one sentence of summary.</p></div></article>
    <article class="row"><span class="num">02</span><div><h3>Second entry</h3><p>Numbering marks real order, not decoration.</p></div></article>
    <article class="row"><span class="num">03</span><div><h3>Third entry</h3><p>Replace these rows with the operator's real content.</p></div></article>
  </section>
</main>"##
        ),
    }
}

fn render_starter(
    design: &crate::studio::design::DesignChoice,
    name: &str,
    description: &str,
) -> Result<String> {
    let pal = crate::studio::design::palette(&design.palette)
        .ok_or_else(|| anyhow::anyhow!("unknown palette {}", design.palette))?;
    let tp = crate::studio::design::type_pair(&design.type_pair)
        .ok_or_else(|| anyhow::anyhow!("unknown type_pair {}", design.type_pair))?;
    let lay = crate::studio::design::layout(&design.layout)
        .ok_or_else(|| anyhow::anyhow!("unknown layout {}", design.layout))?;
    let container = match design.layout.as_str() {
        "centered-column" => "72ch",
        "sticky-rail" => "76rem",
        "banded-stack" => "78rem",
        "catalogue-grid" => "74rem",
        _ => "72rem",
    };
    let tokens = format!(
        r##":root {{
  --bg: {};
  --surface: {};
  --ink: {};
  --muted: {};
  --border: {};
  --accent: {};
  --font-display: {};
  --font-body: {};
  --space-1: {};
  --space-2: {};
  --space-3: {};
  --space-4: {};
  --container: {};
  --measure: 68ch;
}}"##,
        pal.bg,
        pal.surface,
        pal.ink,
        pal.muted,
        pal.border,
        pal.accent,
        tp.display_stack,
        tp.body_stack,
        lay.spacing[0].1,
        lay.spacing[1].1,
        lay.spacing[2].1,
        lay.spacing[3].1,
        container
    );
    let title = esc_html(name);
    let desc_attr = esc_html(description);
    let sig = signature_markup(&design.signature);
    let inline_sig = matches!(design.archetype.as_str(), "dense-feed" | "product-studio");
    let main = archetype_main(
        &design.archetype,
        name,
        description,
        if inline_sig { sig } else { "" },
    );
    let main = if inline_sig {
        main
    } else {
        // Insert the signature just inside <main> for archetypes that keep it in flow.
        match main.find('>') {
            Some(i) => format!("{}\n  {}{}", &main[..=i], sig, &main[i + 1..]),
            None => main,
        }
    };
    Ok(format!(
        r##"<!doctype html>
<html lang="th">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{title}</title>
<meta name="description" content="{desc_attr}">
<link rel="icon" href="favicon.svg">
<style>
{tokens}
{common}
{archetype}
{layout}
{signature}
</style>
</head>
<body class="arch-{arch} layout-{layout_id}" data-archetype="{arch}" data-layout="{layout_id}" data-signature="{signature_id}">
<header class="site-head">
  <a class="brand" href="./">{title}</a>
  <nav aria-label="Main"><a href="#sections">Sections</a><a href="./">Home</a></nav>
</header>
{main}
<footer class="site-foot">{title} · built with SiteBox</footer>
</body>
</html>
"##,
        title = title,
        desc_attr = desc_attr,
        tokens = tokens,
        common = COMMON_CSS,
        layout = layout_css(&design.layout),
        archetype = archetype_css(&design.archetype),
        signature = signature_css(&design.signature),
        arch = design.archetype,
        layout_id = design.layout,
        signature_id = design.signature,
        main = main,
    ))
}

#[cfg(test)]
mod scaffold_tests {
    use super::*;
    use crate::studio::design::{self, DesignChoice};
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_root(name: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "sitebox-scaffold-{}-{}-{}",
            std::process::id(),
            name,
            n
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn every_archetype_scaffolds_rich_distinct_pages_that_pass_checks() {
        let mut seen = BTreeSet::new();
        let mut accented = BTreeSet::new();
        for (i, arch) in design::ARCHETYPES.iter().enumerate() {
            let pal = &design::PALETTES[i % design::PALETTES.len()];
            let tp = &design::TYPE_PAIRS[(i + 1) % design::TYPE_PAIRS.len()];
            let lay = &design::LAYOUTS[(i + 2) % design::LAYOUTS.len()];
            let sig = &design::SIGNATURES[(i + 3) % design::SIGNATURES.len()];
            let choice = DesignChoice {
                archetype: arch.id.into(),
                palette: pal.id.into(),
                type_pair: tp.id.into(),
                layout: lay.id.into(),
                signature: sig.id.into(),
            };
            let root = temp_root(arch.id);
            let port = 4700 + i as u16;
            let dir = scaffold_with_design(
                &root,
                arch.id,
                "Fresh Site",
                port,
                "A test site",
                &choice,
            )
            .unwrap();
            let html = std::fs::read_to_string(dir.join("public/index.html")).unwrap();
            assert!(html.contains("<h1>Fresh Site</h1>"), "{html}");
            assert!(html.contains(&format!("data-archetype=\"{}\"", arch.id)), "{html}");
            assert!(html.contains(&format!("data-layout=\"{}\"", lay.id)), "{html}");
            assert!(html.contains(&format!("data-signature=\"{}\"", sig.id)), "{html}");
            assert!(html.contains(&format!("--accent: {}", pal.accent)), "{html}");
            assert!(html.contains("--font-display:"), "{html}");
            assert!(html.contains(&format!("--space-4: {}", lay.spacing[3].1)), "{html}");
            assert_eq!(html.matches('{').count(), html.matches('}').count(), "CSS braces balanced for {}", arch.id);
            let gate = design::validate_output(&choice, &dir.join("public"));
            assert!(gate.is_empty(), "{} gate failed: {gate:?}", arch.id);
            let report = crate::checks::run_static(&root, &crate::manifest::Manifest::load(&dir).unwrap()).unwrap();
            assert!(report.ok(), "{} checks failed: {:?}", arch.id, report.findings);
            assert!(seen.insert(html.clone()), "archetype {} produced identical HTML", arch.id);
            let fav = std::fs::read_to_string(dir.join("public/favicon.svg")).unwrap();
            assert!(fav.contains(pal.accent), "{fav}");
            accented.insert(fav);
            let _ = std::fs::remove_dir_all(&root);
        }
        assert_eq!(seen.len(), design::ARCHETYPES.len());
        assert!(design::ARCHETYPES.len() >= 5);
    }
}
