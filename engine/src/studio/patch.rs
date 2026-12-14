//! Patches: an exact substring, an expected occurrence count, and a diff.
//!
//! Line numbers were rejected on purpose. A model counting lines in a 300 KB
//! file is wrong often enough to be useless, and its wrongness is silent. An
//! anchored substring with a count assertion fails loudly instead: either the
//! anchor occurs exactly as many times as the model said, or nothing is written.

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};

pub const MAX_PATCH_BYTES: usize = 200 * 1024;
pub const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PatchSpec {
    pub path: String,
    pub old: String,
    pub new: String,
    #[serde(default = "one")]
    pub count: usize,
    #[serde(default)]
    pub reason: String,
    /// True when `path` does not exist yet and this patch writes it whole.
    #[serde(default)]
    pub create: bool,
}

fn one() -> usize {
    1
}

/// Reject a patch before it reaches the filesystem.
/// U+FFFD is what a decoder writes when bytes were not valid UTF-8. It is
/// never text the operator wants; it is damage that lands in the page and shows
/// as a box. Refuse it at the gate so the model re-sends the phrase.
fn check_replacement_chars(spec: &PatchSpec) -> Result<()> {
    // `old` may legitimately quote existing damage so it can be removed; only
    // the replacement text must be clean.
    let text = &spec.new;
    if let Some(i) = text.find('\u{FFFD}') {
        let from = i.saturating_sub(30);
        let to = (i + 30).min(text.len());
        let around = &text[from..to];
        bail!(
            "`new` contains U+FFFD (encoding damage) near: {around:?}. \
             Re-send that sentence with valid UTF-8; nothing was written."
        );
    }
    Ok(())
}

pub fn validate(spec: &PatchSpec, site_kind: &str) -> Result<()> {
    check_replacement_chars(spec)?;
    if spec.create {
        if !spec.old.is_empty() {
            bail!("a creating patch takes no `old`; send the whole file in `new`");
        }
        if spec.new.trim().is_empty() {
            bail!("`new` is empty; a new file needs content");
        }
        if spec.path.starts_with('.') || spec.path.contains("..") {
            bail!("invalid path: {}", spec.path);
        }
        if spec.new.len() > MAX_PATCH_BYTES {
            bail!(
                "new file is {} bytes; the limit is {MAX_PATCH_BYTES}",
                spec.new.len()
            );
        }
        if site_kind == "generated" && spec.path.starts_with("public/") {
            bail!("this site is generated: new files belong in the source, not build output");
        }
        return Ok(());
    }
    if spec.old.is_empty() {
        bail!("`old` must not be empty — a patch replaces an existing anchor (or pass `create` for a new file)");
    }
    if spec.old == spec.new {
        bail!("patch changes nothing: `old` and `new` are identical");
    }
    if spec.count == 0 {
        bail!("`count` must be at least 1");
    }
    if spec.count > 50 {
        bail!("`count` {c} is too many; split the edit", c = spec.count);
    }
    let size = spec.old.len() + spec.new.len();
    if size > MAX_PATCH_BYTES {
        bail!("patch is {size} bytes; the limit is {MAX_PATCH_BYTES}");
    }
    if site_kind == "generated" && (spec.path == "public" || spec.path.starts_with("public/")) {
        bail!(
            "this site is generated: `{}` is build output and the next build would overwrite it. \
             Patch the source instead (`tools/`, `synd/`, or the data file) unless the file is hand-maintained.",
            spec.path
        );
    }
    Ok(())
}

/// Replace exactly `expect` non-overlapping occurrences of `old`.
pub fn apply_text(text: &str, old: &str, new: &str, expect: usize) -> Result<String> {
    if old.is_empty() {
        // Creating a file: there is nothing to anchor on.
        return Ok(new.to_string());
    }
    let found = text.matches(old).count();
    if found != expect {
        let mut msg = format!(
            "anchor occurs {found} time(s), patch says {expect}. Nothing was written — \
             read the region again and re-issue the patch."
        );
        // A model that quotes from memory misses by one attribute; the closest
        // real lines let it correct in one round instead of re-reading the file.
        if found == 0 {
            let near = nearest_lines(text, old, 3);
            if !near.is_empty() {
                msg.push_str("\nNearest real lines:\n");
                for line in near {
                    msg.push_str(&line);
                    msg.push('\n');
                }
            }
        }
        bail!("{msg}");
    }
    Ok(text.replace(old, new))
}

#[derive(Debug, Clone, Serialize)]
pub struct Stat {
    pub added: usize,
    pub removed: usize,
}

/// A bounded hunk: three lines of context around the changed block.
///
/// A full LCS diff of two 90k-line files costs more than the edit is worth; the
/// operator needs to recognise the change, not to apply it with `patch(1)`.
pub fn diff_hunk(before: &str, after: &str) -> (String, Stat) {
    let a: Vec<&str> = before.lines().collect();
    let b: Vec<&str> = after.lines().collect();

    let mut prefix = 0;
    while prefix < a.len() && prefix < b.len() && a[prefix] == b[prefix] {
        prefix += 1;
    }
    let mut suffix = 0;
    while suffix < a.len().saturating_sub(prefix)
        && suffix < b.len().saturating_sub(prefix)
        && a[a.len() - 1 - suffix] == b[b.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let a_end = a.len() - suffix;
    let b_end = b.len() - suffix;
    let removed = a_end.saturating_sub(prefix);
    let added = b_end.saturating_sub(prefix);

    let ctx = 3usize;
    let start = prefix.saturating_sub(ctx);
    let a_stop = (a_end + ctx).min(a.len());
    let b_stop = (b_end + ctx).min(b.len());

    let mut out = String::new();
    out.push_str(&format!(
        "@@ -{},{} +{},{} @@\n",
        start + 1,
        a_stop.saturating_sub(start),
        start + 1,
        b_stop.saturating_sub(start)
    ));

    for line in &a[start..prefix] {
        out.push_str(&format!(" {line}\n"));
    }
    let mut capped = 0usize;
    for line in &a[prefix..a_end] {
        if capped < 80 {
            out.push_str(&format!("-{line}\n"));
        }
        capped += 1;
    }
    if capped > 80 {
        out.push_str(&format!("-… {} more removed line(s)\n", capped - 80));
    }
    capped = 0;
    for line in &b[prefix..b_end] {
        if capped < 80 {
            out.push_str(&format!("+{line}\n"));
        }
        capped += 1;
    }
    if capped > 80 {
        out.push_str(&format!("+… {} more added line(s)\n", capped - 80));
    }
    for line in &a[a_end..a_stop] {
        out.push_str(&format!(" {line}\n"));
    }
    if out.len() > 24_000 {
        // Byte 24_000 can land inside a Thai character. Truncating there used
        // to panic, which killed the turn task and left the panel "running"
        // forever with no message to explain it.
        let mut cut = 24_000;
        while cut > 0 && !out.is_char_boundary(cut) {
            cut -= 1;
        }
        out.truncate(cut);
        out.push_str("\n… diff truncated\n");
    }
    (out, Stat { added, removed })
}

/// Lines closest to a missing anchor. Character trigrams beat whole-word
/// matching here: a model that misquotes one attribute still shares almost
/// every trigram with the real line, while lines that merely share a tag name
/// (`div`, `section`, `class`) do not. Returns a contiguous window containing
/// the best line, with each line capped so a minified file cannot flood the
/// context.
pub fn nearest_lines(haystack: &str, needle: &str, n: usize) -> Vec<String> {
    if n == 0 {
        return Vec::new();
    }
    let grams = trigrams(&needle.to_lowercase());
    if grams.is_empty() {
        return Vec::new();
    }
    let lines: Vec<&str> = haystack.lines().collect();
    let mut best: Option<(usize, usize)> = None;
    for (i, line) in lines.iter().enumerate() {
        let line_grams = trigrams(&line.to_lowercase());
        let hits = grams.intersection(&line_grams).count();
        // Jaccard-like ratio (integer, per mille): a long line that merely
        // shares `<div class="` must not outscore a short near-exact match.
        let union = grams.len() + line_grams.len() - hits;
        let score = if hits > 0 && union > 0 {
            hits * 1000 / union
        } else {
            0
        };
        if score > 0 && best.map(|(b, _)| score > b).unwrap_or(true) {
            best = Some((score, i));
        }
    }
    let Some((_, idx)) = best else {
        return Vec::new();
    };
    let want = n.max(1);
    let start = idx.saturating_sub(want / 2);
    let end = (start + want).min(lines.len());
    let start = if end - start < want {
        end.saturating_sub(want)
    } else {
        start
    };
    lines[start..end]
        .iter()
        .enumerate()
        .map(|(off, line)| format!("{}: {}", start + off + 1, clip_line(line.trim(), 300)))
        .collect()
}

fn trigrams(s: &str) -> std::collections::HashSet<[char; 3]> {
    let chars: Vec<char> = s.chars().collect();
    let mut out = std::collections::HashSet::new();
    for w in chars.windows(3) {
        out.insert([w[0], w[1], w[2]]);
    }
    out
}

fn clip_line(line: &str, max: usize) -> String {
    if line.chars().count() <= max {
        line.to_string()
    } else {
        let mut s: String = line.chars().take(max).collect();
        s.push('…');
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn count_mismatch_writes_nothing() {
        let err = apply_text("<p>a</p><p>a</p>", "<p>a</p>", "<p>b</p>", 1).unwrap_err();
        assert!(err.to_string().contains("occurs 2 time(s)"));
    }

    #[test]
    fn missing_anchor_shows_the_closest_real_lines() {
        let page = "<header><nav>menu</nav></header>\n\
                    <main>\n\
                      <div class=\"hero\">\n\
                        <img src=\"/a.jpg\" alt=\"cover\">\n\
                      </div>\n\
                    </main>\n";
        // One attribute off, the way a model quotes a file from memory.
        let old = "<div class=\"herooo\">";
        let err = apply_text(page, old, "<div class=\"hero\">", 1).unwrap_err().to_string();
        assert!(err.contains("occurs 0 time(s)"), "{err}");
        assert!(err.contains("Nearest real lines"), "{err}");
        assert!(err.contains("hero"), "{err}");
    }

    #[test]
    fn a_missing_anchor_with_nothing_in_common_stays_plain() {
        let err = apply_text("<p>a</p>\n", "zzz qqq", "x", 1).unwrap_err().to_string();
        assert!(err.contains("occurs 0 time(s)"), "{err}");
        assert!(!err.contains("Nearest real lines"), "{err}");
    }

    #[test]
    fn a_typo_picks_the_real_line_not_the_first_lookalike() {
        let page = "<section class=\"first\">one</section>\n\
                    <section class=\"second\">two</section>\n\
                    <section class=\"pricing\">three</section>\n";
        // One character off in the attribute value. Whole-word scoring ties all
        // three sections; the trigram score must land on the real one.
        let near = nearest_lines(page, "<section class=\"priceing\">", 1);
        assert_eq!(near.len(), 1, "{near:?}");
        assert!(near[0].starts_with("3:"), "{near:?}");
        assert!(near[0].contains("pricing"), "{near:?}");
    }

    #[test]
    fn nearest_lines_returns_one_contiguous_window() {
        let page = "alpha\nbravo\ncharlie\ndelta\necho\nfoxtrot\n";
        let near = nearest_lines(page, "charlie", 3);
        assert_eq!(near, vec!["2: bravo", "3: charlie", "4: delta"]);
    }

    #[test]
    fn a_minified_line_is_clipped() {
        let long = format!("<div class=\"x\">{}</div>", "a".repeat(2000));
        let near = nearest_lines(&long, "<div class=\"x\">", 3);
        assert_eq!(near.len(), 1);
        assert!(near[0].chars().count() < 340, "{}", near[0].chars().count());
        assert!(near[0].ends_with('…'), "{}", near[0]);
    }

    #[test]
    fn a_long_thai_diff_truncates_on_a_char_boundary() {
        // Lines long enough that the 80-line cap still exceeds 24 KB, and Thai
        // throughout so byte 24_000 almost certainly lands mid-character.
        let line = "บรรทัดที่ยาวมากสำหรับทดสอบการตัดข้อความภาษาไทย ".repeat(20);
        let old: String = (0..40).map(|_| format!("{line}\n")).collect();
        let new: String = (0..40).map(|_| format!("{line}แก้\n")).collect();
        let (diff, _) = diff_hunk(&old, &new);
        assert!(diff.len() < 24_100, "diff was {} bytes", diff.len());
        assert!(diff.ends_with("… diff truncated\n"));
    }

    #[test]
    fn replacement_char_in_new_is_refused() {
        let spec = PatchSpec {
            create: false,
            path: "public/index.html".into(),
            old: "<p>a</p>".into(),
            new: "<p>a\u{FFFD}b</p>".into(),
            count: 1,
            reason: "test".into(),
        };
        let err = validate(&spec, "hand-authored").unwrap_err();
        assert!(err.to_string().contains("U+FFFD"), "{err}");
    }

    #[test]
    fn replacement_char_in_old_is_allowed() {
        // Quoting existing damage is how the model removes it.
        let spec = PatchSpec {
            create: false,
            path: "public/index.html".into(),
            old: "<p>a\u{FFFD}b</p>".into(),
            new: "<p>ab</p>".into(),
            count: 1,
            reason: "test".into(),
        };
        assert!(validate(&spec, "hand-authored").is_ok());
    }

    #[test]
    fn exact_count_replaces_every_occurrence() {
        let out = apply_text("a a a", "a", "b", 3).unwrap();
        assert_eq!(out, "b b b");
    }

    #[test]
    fn generated_site_refuses_public() {
        let spec = PatchSpec {
            create: false,
            path: "public/index.html".into(),
            old: "x".into(),
            new: "y".into(),
            count: 1,
            reason: String::new(),
        };
        assert!(validate(&spec, "generated").is_err());
        assert!(validate(&spec, "hand-authored").is_ok());
    }

    #[test]
    fn diff_reports_only_the_change() {
        let before = "a\nb\nc\nd\ne\nf\n";
        let after = "a\nb\nC\nd\ne\nf\n";
        let (hunk, stat) = diff_hunk(before, after);
        assert!(hunk.contains("-c"));
        assert!(hunk.contains("+C"));
        assert_eq!((stat.added, stat.removed), (1, 1));
    }
}

/// A patch that duplicates document-level closing tags produces a page that
/// still renders, so nothing complains — but the next edit anchors on the first
/// `</body>` and the file keeps growing. Refuse it at propose time instead.
pub fn html_sanity(path: &str, text: &str) -> Result<()> {
    if !(path.ends_with(".html") || path.ends_with(".htm")) {
        return Ok(());
    }
    for (open, close) in [("<html", "</html>"), ("<body", "</body>")] {
        for tag in [open, close] {
            let n = text.matches(tag).count();
            if n > 1 {
                bail!(
                    "the patch would leave {n} `{tag}` tags in {path}; \
                     anchor `old` on the whole document or on a block inside it, \
                     so the closing tags are not duplicated"
                );
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod sanity_tests {
    use super::html_sanity;

    #[test]
    fn refuses_duplicate_closers() {
        assert!(html_sanity("a.html", "<html><body>x</body></html>").is_ok());
        assert!(html_sanity("a.html", "<html><body>x</body></html></body></html>").is_err());
        assert!(html_sanity("a.css", "</html></html>").is_ok());
    }
}
