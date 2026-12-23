//! Structured design memory + gate.
//!
//! The playbook and the page scaffold make builds fast; speed without a memory
//! converges on one look. Every site records one value from each of five
//! structured axes, and the next site must vary the combination. The recorded
//! design is also a contract: `SB040` checks that the page keeps the chosen
//! palette tokens, typography, spacing scale and layout/signature markers.

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use super::StudioState;

pub const AXES: &[&str] = &["archetype", "palette", "type_pair", "layout", "signature"];

pub struct ArchetypeDef {
    pub id: &'static str,
    pub label: &'static str,
    pub description: &'static str,
}

pub struct PaletteDef {
    pub id: &'static str,
    pub label: &'static str,
    pub description: &'static str,
    pub bg: &'static str,
    pub surface: &'static str,
    pub ink: &'static str,
    pub muted: &'static str,
    pub border: &'static str,
    pub accent: &'static str,
}

pub struct TypePairDef {
    pub id: &'static str,
    pub label: &'static str,
    pub description: &'static str,
    pub display_stack: &'static str,
    pub body_stack: &'static str,
    pub display_marker: &'static str,
    pub body_marker: &'static str,
}

pub struct LayoutDef {
    pub id: &'static str,
    pub label: &'static str,
    pub description: &'static str,
    pub spacing: [(&'static str, &'static str); 4],
}

pub struct SignatureDef {
    pub id: &'static str,
    pub label: &'static str,
    pub description: &'static str,
}

pub const ARCHETYPES: &[ArchetypeDef] = &[
    ArchetypeDef {
        id: "editorial-index",
        label: "Editorial index",
        description: "Masthead, lead story and a numbered reading list with generous margins.",
    },
    ArchetypeDef {
        id: "dense-feed",
        label: "Dense product feed",
        description: "Sticky filter rail beside a tight card grid built for scanning.",
    },
    ArchetypeDef {
        id: "institutional-archive",
        label: "Institutional archive",
        description: "Utility header, catalogue intro and record rows with dates and status.",
    },
    ArchetypeDef {
        id: "docs-shell",
        label: "Docs shell",
        description: "Sidebar navigation, readable article column and a short on-this-page rail.",
    },
    ArchetypeDef {
        id: "product-studio",
        label: "Product studio",
        description: "Split hero with a live-looking preview panel and a compact feature strip.",
    },
];

pub const PALETTES: &[PaletteDef] = &[
    PaletteDef {
        id: "paper-rust",
        label: "Paper + ink + rust",
        description: "Warm paper, near-black ink and an earth-rust accent.",
        bg: "#f6f1e7",
        surface: "#fffdf8",
        ink: "#241f1a",
        muted: "#6b5f52",
        border: "#d9cdbb",
        accent: "#9a3412",
    },
    PaletteDef {
        id: "chalk-forest",
        label: "Chalk + forest",
        description: "Cool chalk background with deep forest green and slate text.",
        bg: "#f4f7f2",
        surface: "#ffffff",
        ink: "#17211b",
        muted: "#536458",
        border: "#cbd8ce",
        accent: "#166534",
    },
    PaletteDef {
        id: "clay-amber",
        label: "Clay + sand + amber",
        description: "Clay and sand neutrals with a dark amber accent.",
        bg: "#f5ede4",
        surface: "#fffaf4",
        ink: "#2a201a",
        muted: "#74604f",
        border: "#dfcdbb",
        accent: "#854d0e",
    },
    PaletteDef {
        id: "slate-ocean",
        label: "Slate + ocean blue",
        description: "Cool slate surfaces with a deep ocean accent.",
        bg: "#eef2f6",
        surface: "#ffffff",
        ink: "#14202b",
        muted: "#4b5c6b",
        border: "#c7d2dc",
        accent: "#1e3a5f",
    },
    PaletteDef {
        id: "olive-cream",
        label: "Olive + cream",
        description: "Cream paper with olive ink and an olive-green accent.",
        bg: "#f6f4ea",
        surface: "#fffef9",
        ink: "#23261a",
        muted: "#62664d",
        border: "#d8d6bf",
        accent: "#4d7c0f",
    },
];

pub const TYPE_PAIRS: &[TypePairDef] = &[
    TypePairDef {
        id: "editorial-serif",
        label: "Editorial serif + humanist sans",
        description: "Palatino-style display over a Segoe/Helvetica body.",
        display_stack: "\"Palatino Linotype\", \"Book Antiqua\", Georgia, serif",
        body_stack: "\"Segoe UI\", \"Helvetica Neue\", Arial, sans-serif",
        display_marker: "palatino linotype",
        body_marker: "segoe ui",
    },
    TypePairDef {
        id: "technical-grotesk",
        label: "Grotesk + Verdana",
        description: "Trebuchet headings over a sturdy Verdana body.",
        display_stack: "\"Trebuchet MS\", \"Segoe UI\", sans-serif",
        body_stack: "Verdana, Geneva, sans-serif",
        display_marker: "trebuchet ms",
        body_marker: "verdana",
    },
    TypePairDef {
        id: "humanist-warm",
        label: "Humanist sans + Georgia",
        description: "Candara headings over a Georgia serif body.",
        display_stack: "Candara, \"Gill Sans\", \"Segoe UI\", sans-serif",
        body_stack: "Georgia, \"Times New Roman\", serif",
        display_marker: "candara",
        body_marker: "georgia",
    },
    TypePairDef {
        id: "mono-accent",
        label: "Mono display + Arial body",
        description: "Monospace headings for a technical, catalogue feel.",
        display_stack: "\"Courier New\", ui-monospace, monospace",
        body_stack: "Arial, Helvetica, sans-serif",
        display_marker: "courier new",
        body_marker: "arial",
    },
    TypePairDef {
        id: "geometric-clean",
        label: "Geometric + Tahoma",
        description: "Century Gothic headings over a compact Tahoma body.",
        display_stack: "\"Century Gothic\", \"Avenir Next\", Futura, sans-serif",
        body_stack: "Tahoma, \"Segoe UI\", sans-serif",
        display_marker: "century gothic",
        body_marker: "tahoma",
    },
];

pub const LAYOUTS: &[LayoutDef] = &[
    LayoutDef {
        id: "split-lead",
        label: "Split lead",
        description: "Asymmetric lead column with a side panel and wide section gaps.",
        spacing: [
            ("--space-1", "0.5rem"),
            ("--space-2", "1rem"),
            ("--space-3", "2rem"),
            ("--space-4", "4rem"),
        ],
    },
    LayoutDef {
        id: "centered-column",
        label: "Centered column",
        description: "One readable 68ch column with calm vertical rhythm.",
        spacing: [
            ("--space-1", "0.5rem"),
            ("--space-2", "1rem"),
            ("--space-3", "1.75rem"),
            ("--space-4", "3.5rem"),
        ],
    },
    LayoutDef {
        id: "sticky-rail",
        label: "Sticky rail",
        description: "Compact sticky sidebar beside a dense content area.",
        spacing: [
            ("--space-1", "0.375rem"),
            ("--space-2", "0.75rem"),
            ("--space-3", "1.5rem"),
            ("--space-4", "3rem"),
        ],
    },
    LayoutDef {
        id: "banded-stack",
        label: "Banded stack",
        description: "Full-width horizontal bands with an aligned inner measure.",
        spacing: [
            ("--space-1", "0.75rem"),
            ("--space-2", "1.5rem"),
            ("--space-3", "2.5rem"),
            ("--space-4", "5rem"),
        ],
    },
    LayoutDef {
        id: "catalogue-grid",
        label: "Catalogue grid",
        description: "Multi-column list/grid with tight row spacing for records.",
        spacing: [
            ("--space-1", "0.25rem"),
            ("--space-2", "0.5rem"),
            ("--space-3", "1.25rem"),
            ("--space-4", "2.5rem"),
        ],
    },
];

pub const SIGNATURES: &[SignatureDef] = &[
    SignatureDef {
        id: "numbered-margin",
        label: "Numbered margin rules",
        description: "Section numbers in a narrow margin with hairline rules.",
    },
    SignatureDef {
        id: "gauge-ladder",
        label: "Gauge ladder",
        description: "A stepped level meter that marks progress or capacity.",
    },
    SignatureDef {
        id: "stamp-header",
        label: "Monospace stamp header",
        description: "A compact stamped label in the masthead.",
    },
    SignatureDef {
        id: "diagonal-band",
        label: "Diagonal band",
        description: "A clipped diagonal ribbon that anchors the top edge.",
    },
    SignatureDef {
        id: "rule-grid",
        label: "Rule grid",
        description: "A visible grid of hairline rules behind key content.",
    },
];

pub fn palette(id: &str) -> Option<&'static PaletteDef> {
    PALETTES.iter().find(|p| p.id == id)
}
pub fn type_pair(id: &str) -> Option<&'static TypePairDef> {
    TYPE_PAIRS.iter().find(|p| p.id == id)
}
pub fn layout(id: &str) -> Option<&'static LayoutDef> {
    LAYOUTS.iter().find(|p| p.id == id)
}
pub fn signature(id: &str) -> Option<&'static SignatureDef> {
    SIGNATURES.iter().find(|p| p.id == id)
}
pub fn archetype(id: &str) -> Option<&'static ArchetypeDef> {
    ARCHETYPES.iter().find(|p| p.id == id)
}

pub fn axis_ids(axis: &str) -> Vec<&'static str> {
    match axis {
        "archetype" => ARCHETYPES.iter().map(|x| x.id).collect(),
        "palette" => PALETTES.iter().map(|x| x.id).collect(),
        "type_pair" => TYPE_PAIRS.iter().map(|x| x.id).collect(),
        "layout" => LAYOUTS.iter().map(|x| x.id).collect(),
        "signature" => SIGNATURES.iter().map(|x| x.id).collect(),
        _ => Vec::new(),
    }
}

pub fn axis_ids_json() -> Value {
    let mut o = serde_json::Map::new();
    for axis in AXES {
        o.insert((*axis).to_string(), json!(axis_ids(axis)));
    }
    Value::Object(o)
}

pub fn catalog_json() -> Value {
    json!({
        "archetype": ARCHETYPES.iter().map(|x| json!({
            "id": x.id, "label": x.label, "description": x.description
        })).collect::<Vec<_>>(),
        "palette": PALETTES.iter().map(|x| json!({
            "id": x.id, "label": x.label, "description": x.description,
            "tokens": {
                "--bg": x.bg, "--surface": x.surface, "--ink": x.ink,
                "--muted": x.muted, "--border": x.border, "--accent": x.accent
            }
        })).collect::<Vec<_>>(),
        "type_pair": TYPE_PAIRS.iter().map(|x| json!({
            "id": x.id, "label": x.label, "description": x.description,
            "display": x.display_stack, "body": x.body_stack
        })).collect::<Vec<_>>(),
        "layout": LAYOUTS.iter().map(|x| json!({
            "id": x.id, "label": x.label, "description": x.description,
            "spacing": x.spacing.iter().map(|(k, v)| json!([k, v])).collect::<Vec<_>>()
        })).collect::<Vec<_>>(),
        "signature": SIGNATURES.iter().map(|x| json!({
            "id": x.id, "label": x.label, "description": x.description
        })).collect::<Vec<_>>(),
    })
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DesignChoice {
    pub archetype: String,
    pub palette: String,
    pub type_pair: String,
    pub layout: String,
    pub signature: String,
}

impl DesignChoice {
    pub fn default_choice() -> Self {
        Self {
            archetype: "editorial-index".into(),
            palette: "paper-rust".into(),
            type_pair: "editorial-serif".into(),
            layout: "split-lead".into(),
            signature: "numbered-margin".into(),
        }
    }

    pub fn from_args(args: &Value) -> Result<Self> {
        let text = |axis: &str| -> Result<String> {
            let v = args
                .get(axis)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if v.is_empty() {
                bail!("`{axis}` is required; pick one id from sols_design_index");
            }
            Ok(v)
        };
        let choice = Self {
            archetype: text("archetype")?,
            palette: text("palette")?,
            type_pair: text("type_pair")?,
            layout: text("layout")?,
            signature: text("signature")?,
        };
        choice.validate()?;
        Ok(choice)
    }

    pub fn from_entry(v: &Value) -> Result<Self> {
        let text = |axis: &str| -> String {
            v.get(axis)
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim()
                .to_string()
        };
        let choice = Self {
            archetype: text("archetype"),
            palette: text("palette"),
            type_pair: text("type_pair"),
            layout: text("layout"),
            signature: text("signature"),
        };
        choice.validate()?;
        Ok(choice)
    }

    pub fn get(&self, axis: &str) -> &str {
        match axis {
            "archetype" => &self.archetype,
            "palette" => &self.palette,
            "type_pair" => &self.type_pair,
            "layout" => &self.layout,
            "signature" => &self.signature,
            _ => "",
        }
    }

    pub fn validate(&self) -> Result<()> {
        for axis in AXES {
            let value = self.get(axis);
            let valid = axis_ids(axis);
            if !valid.contains(&value) {
                bail!(
                    "`{axis}` = `{value}` is not in the structured design catalog; choose one of: {}",
                    valid.join(", ")
                );
            }
        }
        Ok(())
    }

    pub fn to_json(&self) -> Value {
        json!({
            "archetype": self.archetype,
            "palette": self.palette,
            "type_pair": self.type_pair,
            "layout": self.layout,
            "signature": self.signature,
        })
    }

    pub fn combo_key(&self) -> String {
        format!(
            "{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}",
            self.archetype, self.palette, self.type_pair, self.layout, self.signature
        )
    }
}

pub fn default_choice() -> DesignChoice {
    DesignChoice::default_choice()
}

fn path(st: &StudioState) -> PathBuf {
    st.data.join("design.json")
}

pub fn load_at(root: &Path) -> Value {
    let p = super::dir(root).join("design.json");
    std::fs::read_to_string(p)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_else(|| json!({"version": 2, "sites": {}}))
}

pub fn load(st: &StudioState) -> Value {
    std::fs::read_to_string(path(st))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_else(|| json!({"version": 2, "sites": {}}))
}

fn save_at(root: &Path, doc: &Value) -> Result<()> {
    let p = super::dir(root).join("design.json");
    super::atomic_write(&p, serde_json::to_string_pretty(doc)?.as_bytes())
}

pub fn list(st: &StudioState) -> Value {
    list_at(&st.root)
}

pub fn list_at(root: &Path) -> Value {
    let doc = load_at(root);
    let sites = doc.get("sites").cloned().unwrap_or_else(|| json!({}));
    let mut rows: Vec<Value> = sites
        .as_object()
        .map(|m| {
            m.iter()
                .map(|(id, v)| {
                    let mut row = v.clone();
                    if let Some(o) = row.as_object_mut() {
                        o.insert("site".into(), json!(id));
                    }
                    row
                })
                .collect()
        })
        .unwrap_or_default();
    rows.sort_by(|a, b| {
        a.get("updated")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .cmp(b.get("updated").and_then(|v| v.as_str()).unwrap_or(""))
    });
    rows.reverse();
    json!({
        "ok": true,
        "count": rows.len(),
        "recent": rows.iter().take(24).collect::<Vec<_>>(),
        "axes": catalog_json(),
        "note": "Pick one id per axis from `axes` that no recent site used together. Repeating a look needs `repeat_reason` only when the operator's brief explicitly asks for it; otherwise sols_design rejects the combination."
    })
}

fn duplicates(doc: &Value, site: &str, choice: &DesignChoice) -> Vec<String> {
    let mine = choice.combo_key();
    let mut out = Vec::new();
    if let Some(sites) = doc.get("sites").and_then(|v| v.as_object()) {
        for (id, v) in sites {
            if id == site {
                continue;
            }
            if let Ok(other) = DesignChoice::from_entry(v) {
                if other.combo_key() == mine {
                    out.push(id.clone());
                }
            } else {
                // Legacy/free-text rows are compared raw so an old recorded look
                // cannot be accidentally reused as if it were a new choice.
                let raw = combo_from_raw(v);
                let mine_raw = (
                    choice.archetype.as_str(),
                    choice.palette.as_str(),
                    choice.type_pair.as_str(),
                    choice.layout.as_str(),
                );
                if raw == mine_raw {
                    out.push(id.clone());
                }
            }
        }
    }
    out.sort();
    out
}

fn combo_from_raw(v: &Value) -> (&str, &str, &str, &str) {
    (
        v.get("archetype").and_then(|x| x.as_str()).unwrap_or(""),
        v.get("palette").and_then(|x| x.as_str()).unwrap_or(""),
        v.get("type_pair").and_then(|x| x.as_str()).unwrap_or(""),
        v.get("layout").and_then(|x| x.as_str()).unwrap_or(""),
    )
}

pub fn record(st: &StudioState, args: &Value) -> Result<Value> {
    record_at(&st.root, args)
}

pub fn record_at(root: &Path, args: &Value) -> Result<Value> {
    let site = args
        .get("site")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if site.is_empty() {
        bail!("site is required (the site id this design belongs to)");
    }
    let choice = DesignChoice::from_args(args)?;
    let mut repeat_reason = args
        .get("repeat_reason")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();

    let mut doc = load_at(root);
    if doc.get("sites").and_then(|v| v.as_object()).is_none() {
        doc["sites"] = json!({});
    }
    let existing_reason = doc
        .get("sites")
        .and_then(|s| s.get(&site))
        .and_then(|v| v.get("repeat_reason"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let same = duplicates(&doc, &site, &choice);
    if !same.is_empty() && repeat_reason.is_empty() && existing_reason.is_empty() {
        bail!(
            "this five-axis combination is already used by: {}. Vary at least one axis, or pass `repeat_reason` only when the operator's brief explicitly asks to repeat a look.",
            same.join(", ")
        );
    }
    if repeat_reason.is_empty() && !existing_reason.is_empty() {
        repeat_reason = existing_reason;
    }

    let mut entry = match choice.to_json() {
        Value::Object(o) => o,
        _ => serde_json::Map::new(),
    };
    if !repeat_reason.is_empty() {
        entry.insert("repeat_reason".into(), json!(repeat_reason));
    }
    entry.insert("updated".into(), json!(crate::util::now_iso()));
    doc["version"] = json!(2);
    if let Some(sites) = doc
        .as_object_mut()
        .map(|o| o.entry("sites").or_insert_with(|| json!({})))
        .and_then(|v| v.as_object_mut())
    {
        sites.insert(site.clone(), Value::Object(entry.clone()));
    }
    save_at(root, &doc)?;
    let recorded: Value = Value::Object(entry);
    Ok(json!({
        "ok": true,
        "site": site,
        "recorded": recorded,
        "same_combination": same,
        "note": if same.is_empty() {
            "This combination is new among the recorded sites."
        } else {
            "Repeated combination accepted because repeat_reason was given."
        }
    }))
}

/// Gate called by `sols_create_site`: a new site must have a recorded,
/// structured design and must not clone another site's five-axis combination
/// unless the record carries a repeat reason.
pub fn gate_for_creation(root: &Path, site: &str) -> Result<DesignChoice> {
    let doc = load_at(root);
    let entry = doc
        .get("sites")
        .and_then(|s| s.get(site))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "no design recorded for `{site}`. Call `sols_design_index`, pick one id per axis, then call `sols_design` for site `{site}` before creating it."
            )
        })?;
    let choice = DesignChoice::from_entry(entry)
        .with_context(|| format!("design record for `{site}` is not valid"))?;
    let repeat_reason = entry
        .get("repeat_reason")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let same = duplicates(&doc, site, &choice);
    if !same.is_empty() && repeat_reason.is_empty() {
        bail!(
            "refusing to create `{site}`: its five-axis design already belongs to {}. Record a different axis combination with `sols_design` first (or `repeat_reason` only when the brief explicitly asks for a repeat).",
            same.join(", ")
        );
    }
    Ok(choice)
}

pub fn choice_for_site(root: &Path, site: &str) -> Result<Option<DesignChoice>> {
    let doc = load_at(root);
    let Some(entry) = doc.get("sites").and_then(|s| s.get(site)) else {
        return Ok(None);
    };
    let choice = DesignChoice::from_entry(entry)
        .with_context(|| format!("design.json entry for `{site}` is invalid"))?;
    Ok(Some(choice))
}

/* ── output validation ─────────────────────────────────────────────────── */

fn normalize(v: &str) -> String {
    v.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn strip_css_comments(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find("/*") {
        out.push_str(&rest[..i]);
        if let Some(j) = rest[i + 2..].find("*/") {
            rest = &rest[i + 2 + j + 2..];
        } else {
            return out;
        }
    }
    out.push_str(rest);
    out
}

fn style_blocks(html: &str) -> Vec<String> {
    let lower = html.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut out = Vec::new();
    let mut pos = 0;
    while let Some(i) = lower[pos..].find("<style") {
        let start = pos + i;
        let after = start + "<style".len();
        let Some(gt_rel) = lower[after..].find('>') else { break };
        let body_start = after + gt_rel + 1;
        let Some(end_rel) = lower[body_start..].find("</style") else { break };
        out.push(html[body_start..body_start + end_rel].to_string());
        pos = body_start + end_rel + "</style".len();
        if pos > bytes.len() || pos >= html.len() {
            break;
        }
    }
    out
}

fn css_declarations(css: &str) -> Vec<(String, String)> {
    let clean = strip_css_comments(css);
    let bytes = clean.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i + 2 < bytes.len() {
        if bytes[i] == b'-'
            && bytes[i + 1] == b'-'
            && (bytes[i + 2].is_ascii_alphabetic() || bytes[i + 2] == b'-')
        {
            let start = i;
            i += 2;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-' || bytes[i] == b'_')
            {
                i += 1;
            }
            let name = clean[start..i].to_string();
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && bytes[i] == b':' {
                i += 1;
                let vstart = i;
                while i < bytes.len() && bytes[i] != b';' && bytes[i] != b'}' && bytes[i] != b'<' {
                    i += 1;
                }
                let value = clean[vstart..i].trim().to_string();
                out.push((name, value));
                if i < bytes.len() {
                    i += 1;
                }
            }
        } else {
            i += 1;
        }
    }
    out
}

fn attr_has(html: &str, attr: &str, expected: &str) -> bool {
    let lower = html.to_ascii_lowercase();
    let attr_lower = attr.to_ascii_lowercase();
    let expected_lower = expected.to_ascii_lowercase();
    let mut from = 0;
    while let Some(rel) = lower[from..].find(&attr_lower) {
        let pos = from + rel;
        let boundary_ok = pos == 0
            || matches!(lower.as_bytes()[pos - 1], b' ' | b'\t' | b'\n' | b'\r' | b'<' | b'/');
        let after = pos + attr_lower.len();
        if boundary_ok {
            let rest = html[after..].trim_start();
            if let Some(r) = rest.strip_prefix('=') {
                let r = r.trim_start();
                let quote = r.chars().next();
                if matches!(quote, Some('"') | Some('\'')) {
                    let q = quote.unwrap();
                    let val = &r[1..];
                    if let Some(end) = val.find(q) {
                        if val[..end].to_ascii_lowercase() == expected_lower {
                            return true;
                        }
                    }
                }
            }
        }
        from = after;
    }
    false
}

fn collect_public_files(dir: &Path, out: &mut Vec<(PathBuf, String, bool)>) {
    for e in walkdir::WalkDir::new(dir)
        .max_depth(6)
        .sort_by_file_name()
        .into_iter()
        .flatten()
    {
        if !e.file_type().is_file() {
            continue;
        }
        let p = e.path().to_path_buf();
        let is_html = p
            .extension()
            .and_then(|x| x.to_str())
            .map(|x| x.eq_ignore_ascii_case("html") || x.eq_ignore_ascii_case("htm"))
            .unwrap_or(false);
        let is_css = p
            .extension()
            .and_then(|x| x.to_str())
            .map(|x| x.eq_ignore_ascii_case("css"))
            .unwrap_or(false);
        if !is_html && !is_css {
            continue;
        }
        if let Ok(text) = std::fs::read_to_string(&p) {
            out.push((p, text, is_html));
        }
    }
}

/// Check the site's public output against the recorded design choice. Returns
/// human-readable violations; empty means the design is respected.
pub fn validate_output(choice: &DesignChoice, public_dir: &Path) -> Vec<String> {
    if let Err(e) = choice.validate() {
        return vec![format!("{e:#}")];
    }
    let pal = palette(&choice.palette).expect("validated palette");
    let tp = type_pair(&choice.type_pair).expect("validated type pair");
    let lay = layout(&choice.layout).expect("validated layout");

    let mut files = Vec::new();
    collect_public_files(public_dir, &mut files);
    let htmls: Vec<&(PathBuf, String, bool)> = files.iter().filter(|f| f.2).collect();
    if htmls.is_empty() {
        return vec![format!(
            "no HTML page found under {}",
            public_dir.display()
        )];
    }

    let mut decls: Vec<(String, String)> = Vec::new();
    for (_, text, is_html) in &files {
        if *is_html {
            for block in style_blocks(text) {
                decls.extend(css_declarations(&block));
            }
        } else {
            decls.extend(css_declarations(text));
        }
    }

    let mut errors = Vec::new();

    let mut check_token = |token: &str, expected: &str, exact: bool| {
        let values: Vec<&str> = decls
            .iter()
            .filter(|(k, _)| k == token)
            .map(|(_, v)| v.as_str())
            .collect();
        if values.is_empty() {
            errors.push(format!(
                "missing CSS token `{token}: {expected}` from design.json"
            ));
            return;
        }
        for v in values {
            let ok = if exact {
                normalize(v) == normalize(expected)
            } else {
                normalize(v).contains(&normalize(expected))
            };
            if !ok {
                errors.push(format!(
                    "`{token}` is `{}` but design.json requires `{expected}`",
                    v.trim()
                ));
                break;
            }
        }
    };

    for (token, expected) in [
        ("--bg", pal.bg),
        ("--surface", pal.surface),
        ("--ink", pal.ink),
        ("--muted", pal.muted),
        ("--border", pal.border),
        ("--accent", pal.accent),
    ] {
        check_token(token, expected, true);
    }
    check_token("--font-display", tp.display_marker, false);
    check_token("--font-body", tp.body_marker, false);
    for (token, expected) in lay.spacing {
        check_token(token, expected, true);
    }

    for (path, text, _) in &htmls {
        let rel = path
            .strip_prefix(public_dir)
            .unwrap_or(path)
            .display()
            .to_string();
        for (attr, expected) in [
            ("data-archetype", choice.archetype.as_str()),
            ("data-layout", choice.layout.as_str()),
            ("data-signature", choice.signature.as_str()),
        ] {
            if !attr_has(text, attr, expected) {
                errors.push(format!(
                    "{rel} is missing `{attr}=\"{expected}\"` from design.json"
                ));
            }
        }
    }

    errors.sort();
    errors.dedup();
    errors
}

/// Small helper for tests and diagnostics: axis ids in a stable comma list.
pub fn valid_axis_set(axis: &str) -> BTreeSet<&'static str> {
    axis_ids(axis).into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_root(name: &str) -> PathBuf {
        let n = TEST_SEQ.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "sitebox-design-{}-{}-{}",
            std::process::id(),
            name,
            n
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn design_args(site: &str, ar: &str, pal: &str, tp: &str, lay: &str, sig: &str) -> Value {
        json!({
            "site": site,
            "archetype": ar,
            "palette": pal,
            "type_pair": tp,
            "layout": lay,
            "signature": sig
        })
    }

    #[test]
    fn catalog_ids_are_unique_and_resolvable() {
        for axis in AXES {
            let ids = axis_ids(axis);
            let set: BTreeSet<&str> = ids.iter().copied().collect();
            assert!(ids.len() >= 4, "{axis} needs choices");
            assert_eq!(set.len(), ids.len(), "{axis} has duplicate ids");
            for id in ids {
                let ok = match axis {
                    &"archetype" => archetype(id).is_some(),
                    &"palette" => palette(id).is_some(),
                    &"type_pair" => type_pair(id).is_some(),
                    &"layout" => layout(id).is_some(),
                    &"signature" => signature(id).is_some(),
                    _ => false,
                };
                assert!(ok, "{axis}={id} does not resolve");
            }
        }
        let d = default_choice();
        assert!(d.validate().is_ok());
    }

    #[test]
    fn record_requires_structured_axes_and_persists_design_json() {
        let root = temp_root("record");
        let bad = design_args("alpha", "editorial index", "paper-rust", "editorial-serif", "split-lead", "numbered-margin");
        let err = record_at(&root, &bad).unwrap_err().to_string();
        assert!(err.contains("not in the structured design catalog"), "{err}");

        let ok = design_args("alpha", "editorial-index", "paper-rust", "editorial-serif", "split-lead", "numbered-margin");
        let out = record_at(&root, &ok).unwrap();
        assert_eq!(out["ok"], true);
        let doc = load_at(&root);
        assert_eq!(doc["version"], 2);
        assert_eq!(doc["sites"]["alpha"]["palette"], "paper-rust");
        assert_eq!(doc["sites"]["alpha"]["type_pair"], "editorial-serif");
        assert!(crate::studio::dir(&root).join("design.json").is_file());

        // Same five axes on another site is rejected unless the brief asks for a repeat.
        let dup = design_args("beta", "editorial-index", "paper-rust", "editorial-serif", "split-lead", "numbered-margin");
        let err = record_at(&root, &dup).unwrap_err().to_string();
        assert!(err.contains("already used by: alpha"), "{err}");

        // Varying one axis passes.
        let varied = design_args("beta", "editorial-index", "chalk-forest", "editorial-serif", "split-lead", "numbered-margin");
        assert!(record_at(&root, &varied).is_ok());

        // Explicit repeat is allowed and recorded.
        let mut repeat = design_args("gamma", "editorial-index", "paper-rust", "editorial-serif", "split-lead", "numbered-margin");
        repeat["repeat_reason"] = json!("brief asks to match alpha exactly");
        assert!(record_at(&root, &repeat).is_ok());
        let doc = load_at(&root);
        assert_eq!(doc["sites"]["gamma"]["repeat_reason"], "brief asks to match alpha exactly");

        // Catalog is visible through index.
        let list = list_at(&root);
        assert_eq!(list["count"], 3);
        assert!(list["axes"]["palette"].as_array().unwrap().len() >= 4);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn creation_gate_rejects_missing_invalid_and_duplicate_designs() {
        let root = temp_root("gate");
        let err = gate_for_creation(&root, "alpha").unwrap_err().to_string();
        assert!(err.contains("no design recorded"), "{err}");

        let ok = design_args("alpha", "editorial-index", "paper-rust", "editorial-serif", "split-lead", "numbered-margin");
        record_at(&root, &ok).unwrap();
        let choice = gate_for_creation(&root, "alpha").unwrap();
        assert_eq!(choice.palette, "paper-rust");

        // Simulate a legacy/copied duplicate entry in design.json with no repeat reason.
        let mut doc = load_at(&root);
        let mut copy = doc["sites"]["alpha"].clone();
        copy.as_object_mut().unwrap().remove("repeat_reason");
        doc["sites"]["copy"] = copy;
        save_at(&root, &doc).unwrap();
        let err = gate_for_creation(&root, "copy").unwrap_err().to_string();
        assert!(err.contains("already belongs to alpha"), "{err}");

        // Unknown/free-text legacy value is rejected as invalid.
        let mut bad = load_at(&root);
        bad["sites"]["legacy"] = json!({
            "archetype": "something free text",
            "palette": "paper-rust",
            "type_pair": "editorial-serif",
            "layout": "split-lead",
            "signature": "numbered-margin"
        });
        save_at(&root, &bad).unwrap();
        let err = format!("{:#}", gate_for_creation(&root, "legacy").unwrap_err());
        assert!(err.contains("not in the structured design catalog"), "{err}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn output_gate_accepts_scaffold_and_rejects_drift() {
        let root = temp_root("output");
        let choice = DesignChoice {
            archetype: "editorial-index".into(),
            palette: "paper-rust".into(),
            type_pair: "editorial-serif".into(),
            layout: "split-lead".into(),
            signature: "numbered-margin".into(),
        };
        let dir = crate::pipeline::scaffold_with_design(
            &root,
            "fresh",
            "Fresh Site",
            4611,
            "A test site",
            &choice,
        )
        .unwrap();
        let public = dir.join("public");
        let errs = validate_output(&choice, &public);
        assert!(errs.is_empty(), "starter should satisfy design gate: {errs:?}");

        let index = public.join("index.html");
        let original = std::fs::read_to_string(&index).unwrap();

        // Palette drift (a different accent) is caught.
        let changed = original.replace("#9a3412", "#7c3aed");
        std::fs::write(&index, &changed).unwrap();
        let errs = validate_output(&choice, &public);
        assert!(errs.iter().any(|e| e.contains("--accent")), "{errs:?}");

        // Typography drift is caught.
        let changed = original.replace("Palatino Linotype", "Comic Sans MS");
        std::fs::write(&index, &changed).unwrap();
        let errs = validate_output(&choice, &public);
        assert!(errs.iter().any(|e| e.contains("--font-display")), "{errs:?}");

        // Spacing drift is caught.
        let changed = original.replace("--space-3: 2rem", "--space-3: 1.25rem");
        std::fs::write(&index, &changed).unwrap();
        let errs = validate_output(&choice, &public);
        assert!(errs.iter().any(|e| e.contains("--space-3")), "{errs:?}");

        // Missing structural marker is caught.
        let changed = original.replace("data-signature=\"numbered-margin\"", "");
        std::fs::write(&index, &changed).unwrap();
        let errs = validate_output(&choice, &public);
        assert!(errs.iter().any(|e| e.contains("data-signature")), "{errs:?}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn css_declaration_parser_handles_comments_and_blocks() {
        let css = "/* --accent: #fff; */ :root { --accent : #9A3412 ; --font-display: \"Palatino Linotype\", Georgia, serif; }";
        let d = css_declarations(css);
        assert!(d.iter().any(|(k, v)| k == "--accent" && v == "#9A3412"), "{d:?}");
        assert!(d.iter().any(|(k, v)| k == "--font-display" && v.contains("Palatino")), "{d:?}");
    }
}
