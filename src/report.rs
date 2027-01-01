//! Table, JSON, and CSV formatters for classification, diff, and graft output.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Write;
use std::path::Path;

use csv::Terminator;
use serde::Serialize;

use crate::detect::{FileReport, FileReportJson, ORIENTATION_MISMATCH};
use crate::graft::{GraftResult, GraftResultJson};
use crate::pairing::Diff;

const CHECK_HEADERS: &[&str] = &["STATE", "PATH", "SIZE", "RULES", "ERROR"];
const DIFF_HEADERS: &[&str] = &["VERDICT", "PAIR", "STATE"];

#[derive(Serialize)]
struct CheckJson<'a> {
    files: Vec<FileReportJson<'a>>,
}

#[derive(Serialize)]
struct DiffPairJson<'a> {
    stem: &'a str,
    verdict: &'a str,
    match_method: &'a str,
    source: Option<FileReportJson<'a>>,
    export: Option<FileReportJson<'a>>,
    extra_exports: Vec<FileReportJson<'a>>,
    extra_sources: Vec<FileReportJson<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dhash_distance: Option<u32>,
}

#[derive(Serialize)]
struct DiffJson<'a> {
    pairs: Vec<DiffPairJson<'a>>,
}

#[derive(Serialize)]
struct GraftJson<'a> {
    graft: GraftResultJson<'a>,
}

pub fn write_check_table(reports: &[FileReport], out: &mut dyn Write) -> std::io::Result<()> {
    let mut rows = Vec::with_capacity(reports.len());
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut order: Vec<String> = Vec::new();
    for r in reports {
        if !counts.contains_key(&r.state) {
            order.push(r.state.clone());
        }
        *counts.entry(r.state.clone()).or_default() += 1;
        let mut rules = r.rules_fired.clone();
        if r.orientation_mismatch.is_some() {
            rules.push(ORIENTATION_MISMATCH.into());
        }
        rows.push(vec![
            r.state.to_uppercase(),
            r.path.display().to_string(),
            if r.error.is_some() {
                String::new()
            } else {
                r.size.to_string()
            },
            if rules.is_empty() {
                "-".into()
            } else {
                rules.join(",")
            },
            r.error.clone().unwrap_or_default(),
        ]);
    }
    write_table(out, CHECK_HEADERS, &rows)?;
    writeln!(
        out,
        "{}",
        summary_line(reports.len(), "file", &counts, &order)
    )
}

pub fn write_diff_table(diffs: &[Diff], out: &mut dyn Write) -> std::io::Result<()> {
    let mut rows = Vec::with_capacity(diffs.len());
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut order: Vec<String> = Vec::new();
    for d in diffs {
        if !counts.contains_key(&d.verdict) {
            order.push(d.verdict.clone());
        }
        *counts.entry(d.verdict.clone()).or_default() += 1;
        rows.push(vec![
            d.verdict.to_uppercase(),
            diff_pair_label(d),
            diff_state_label(d),
        ]);
    }
    write_table(out, DIFF_HEADERS, &rows)?;
    writeln!(
        out,
        "{}",
        summary_line(diffs.len(), "pair", &counts, &order)
    )
}

fn diff_pair_label(d: &Diff) -> String {
    let mut src = d
        .source
        .as_ref()
        .and_then(|s| s.path.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| format!("(no source for {})", d.stem));
    let mut dst = d
        .export
        .as_ref()
        .and_then(|s| s.path.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| format!("(no export for {})", d.stem));
    if !d.extra_sources.is_empty() {
        src.push_str(&format!(" (+{} more)", d.extra_sources.len()));
    }
    if !d.extra_exports.is_empty() {
        dst.push_str(&format!(" (+{} more)", d.extra_exports.len()));
    }
    format!("{src} -> {dst}")
}

fn diff_state_label(d: &Diff) -> String {
    let src = d.source.as_ref().map_or("-", |s| s.state.as_str());
    let dst = d.export.as_ref().map_or("-", |s| s.state.as_str());
    format!("{src} -> {dst}")
}

fn write_table(out: &mut dyn Write, headers: &[&str], rows: &[Vec<String>]) -> std::io::Result<()> {
    let mut widths: Vec<usize> = headers.iter().map(|h| h.len()).collect();
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(cell.chars().count());
        }
    }
    let fmt_line = |cells: &[&str]| -> String {
        let joined: Vec<String> = cells
            .iter()
            .zip(&widths)
            .map(|(c, &w)| format!("{c:<w$}"))
            .collect();
        joined.join("  ").trim_end().to_string()
    };
    writeln!(out, "{}", fmt_line(headers))?;
    for row in rows {
        let refs: Vec<&str> = row.iter().map(String::as_str).collect();
        writeln!(out, "{}", fmt_line(&refs))?;
    }
    Ok(())
}

fn summary_line(
    total: usize,
    noun: &str,
    counts: &BTreeMap<String, usize>,
    order: &[String],
) -> String {
    let mut items: Vec<(&str, usize)> = order.iter().map(|k| (k.as_str(), counts[k])).collect();
    // Match Python's stable sort descending by count (ties keep first-seen order).
    items.sort_by_key(|a| std::cmp::Reverse(a.1));
    let plural = if total == 1 {
        noun.to_string()
    } else {
        format!("{noun}s")
    };
    if items.is_empty() {
        return format!("0 {plural}");
    }
    let parts: Vec<String> = items.iter().map(|(s, n)| format!("{n} {s}")).collect();
    format!("{total} {plural}: {}", parts.join(", "))
}

pub fn write_check_json(reports: &[FileReport], out: &mut dyn Write) -> std::io::Result<()> {
    let payload = CheckJson {
        files: reports.iter().map(FileReport::as_json).collect(),
    };
    write_json(&payload, out)
}

pub fn write_diff_json(diffs: &[Diff], out: &mut dyn Write) -> std::io::Result<()> {
    let payload = DiffJson {
        pairs: diffs
            .iter()
            .map(|d| DiffPairJson {
                stem: &d.stem,
                verdict: &d.verdict,
                match_method: &d.match_method,
                source: d.source.as_ref().map(FileReport::as_json),
                export: d.export.as_ref().map(FileReport::as_json),
                extra_exports: d.extra_exports.iter().map(FileReport::as_json).collect(),
                extra_sources: d.extra_sources.iter().map(FileReport::as_json).collect(),
                dhash_distance: d.dhash_distance,
            })
            .collect(),
    };
    write_json(&payload, out)
}

pub fn write_graft_json(result: &GraftResult, out: &mut dyn Write) -> std::io::Result<()> {
    let payload = GraftJson {
        graft: result.as_json(),
    };
    write_json(&payload, out)
}

pub fn write_graft_summary(result: &GraftResult, out: &mut dyn Write) -> std::io::Result<()> {
    writeln!(
        out,
        "GRAFTED  {} -> {}",
        result.input_path.display(),
        result.output_path.display()
    )?;
    writeln!(
        out,
        "  state:           {} -> {} (rules: {})",
        result.before_state,
        result.after_state,
        result.after_rules_fired.join(",")
    )?;
    writeln!(
        out,
        "  metadata:        {} (headroom: {:.3} stops)",
        result.metadata_source, result.headroom_stops
    )?;
    writeln!(
        out,
        "  primary sha256:  {} (verified)",
        result.primary_sha256
    )?;
    if let Some(ref gm) = result.gainmap_sha256 {
        writeln!(out, "  gainmap sha256:  {gm} (verified)")?;
    }
    if let Some(ref mdat) = result.mdat_sha256 {
        writeln!(out, "  mdat sha256:     {mdat} (verified)")?;
    }
    if let Some(ref warn) = result.orientation_warning {
        writeln!(out, "  warning:         {warn}")?;
    }
    Ok(())
}

fn write_json<T: Serialize>(data: &T, out: &mut dyn Write) -> std::io::Result<()> {
    serde_json::to_writer_pretty(&mut *out, data).map_err(std::io::Error::other)?;
    writeln!(out)
}

pub fn check_csv_rows(reports: &[FileReport]) -> Vec<Vec<String>> {
    let mut rows = vec![vec![
        "path".into(),
        "state".into(),
        "container".into(),
        "size".into(),
        "rules_fired".into(),
        "evidence".into(),
        "error".into(),
        "orientation_mismatch".into(),
        "ultrahdr".into(),
    ]];
    for r in reports {
        let ev: Vec<String> = r
            .evidence
            .iter()
            .map(|e| format!("[{}] {}", e.rule, e.detail))
            .collect();
        rows.push(vec![
            r.path.display().to_string(),
            r.state.clone(),
            r.container.clone(),
            r.size.to_string(),
            r.rules_fired.join(";"),
            ev.join(" | "),
            r.error.clone().unwrap_or_default(),
            r.orientation_mismatch.clone().unwrap_or_default(),
            r.ultrahdr.clone().unwrap_or_default(),
        ]);
    }
    rows
}

pub fn diff_csv_rows(diffs: &[Diff]) -> Vec<Vec<String>> {
    let mut rows = vec![vec![
        "stem".into(),
        "verdict".into(),
        "source".into(),
        "source_state".into(),
        "export".into(),
        "export_state".into(),
        "match_method".into(),
        "dhash_distance".into(),
    ]];
    for d in diffs {
        rows.push(vec![
            d.stem.clone(),
            d.verdict.clone(),
            d.source
                .as_ref()
                .map(|s| s.path.display().to_string())
                .unwrap_or_default(),
            d.source
                .as_ref()
                .map(|s| s.state.clone())
                .unwrap_or_default(),
            d.export
                .as_ref()
                .map(|s| s.path.display().to_string())
                .unwrap_or_default(),
            d.export
                .as_ref()
                .map(|s| s.state.clone())
                .unwrap_or_default(),
            d.match_method.clone(),
            d.dhash_distance.map(|n| n.to_string()).unwrap_or_default(),
        ]);
    }
    rows
}

pub fn write_csv(rows: &[Vec<String>], path: &Path) -> std::io::Result<()> {
    let file = File::create(path)?;
    let mut wtr = csv::WriterBuilder::new()
        .terminator(Terminator::CRLF)
        .from_writer(file);
    for row in rows {
        wtr.write_record(row)?;
    }
    wtr.flush()
}
