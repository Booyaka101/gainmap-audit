//! `gmaudit` CLI: read-only HDR gain map detection, diffing, and lossless ISO 21496-1 grafting.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use clap::{Args, CommandFactory, Parser, Subcommand, ValueEnum};

use crate::detect::{self, FileReport};
use crate::pairing::{build_pairs, diff_pair, iter_image_files, DEFAULT_DHASH_THRESHOLD};
use crate::{graft, report};

pub const EXIT_OK: i32 = 0;
pub const EXIT_FINDINGS: i32 = 1;
pub const EXIT_USAGE: i32 = 2;

const DEFAULT_FAIL_ON: &str = "stripped,orphaned";
const ALL_VERDICTS: &[&str] = &[
    "stripped",
    "orphaned",
    "degraded",
    "added",
    "sdr-both",
    "unpaired-source",
    "unpaired-export",
    "ambiguous",
    "error",
    detect::ORIENTATION_MISMATCH,
];

const NO_GAINMAP: &str = "does not contain gainmap image";
const NO_PROBE: &str = "unsupported option -P";

#[derive(Parser, Debug)]
#[command(
    name = "gmaudit",
    version,
    about = "Find photos whose HDR gain map was lost in an editing round trip."
)]
struct Cli {
    #[command(flatten)]
    global: GlobalOpts,
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Args, Debug, Clone)]
struct GlobalOpts {
    #[arg(long, global = true, help = "emit JSON instead of a table")]
    json: bool,
    #[arg(
        long,
        global = true,
        value_name = "PATH",
        help = "also write results as CSV to PATH"
    )]
    csv: Option<PathBuf>,
    #[arg(
        long,
        global = true,
        default_value = DEFAULT_FAIL_ON,
        help = "comma-separated states/verdicts that cause exit 1"
    )]
    fail_on: String,
    #[arg(
        long,
        global = true,
        num_args = 0..=1,
        default_missing_value = "ultrahdr_app",
        value_name = "PATH",
        help = "cross-check JPEG verdicts with libultrahdr's ultrahdr_app"
    )]
    verify_with_ultrahdr: Option<String>,
}

#[derive(Copy, Clone, Debug, ValueEnum)]
enum MatchMode {
    Stem,
    Relpath,
    Dhash,
    Auto,
}

impl MatchMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Stem => "stem",
            Self::Relpath => "relpath",
            Self::Dhash => "dhash",
            Self::Auto => "auto",
        }
    }
}

#[derive(Subcommand, Debug)]
enum Commands {
    #[command(about = "classify individual files")]
    Check {
        #[arg(required = true, help = "image files to classify")]
        files: Vec<PathBuf>,
    },
    #[command(about = "classify every image under a directory")]
    Scan {
        #[arg(help = "directory to scan")]
        directory: PathBuf,
        #[arg(short, long, help = "recurse into subdirectories")]
        recursive: bool,
    },
    #[command(about = "compare a source tree against its exports")]
    Diff {
        #[arg(help = "directory of originals")]
        source_dir: PathBuf,
        #[arg(help = "directory of exported/edited copies")]
        export_dir: PathBuf,
        #[arg(short, long, help = "recurse into subdirectories")]
        recursive: bool,
        #[arg(
            long,
            value_enum,
            default_value_t = MatchMode::Stem,
            help = "pairing mode: stem (default), relpath, dhash, or auto"
        )]
        r#match: MatchMode,
        #[arg(
            long,
            default_value_t = DEFAULT_DHASH_THRESHOLD,
            value_name = "N",
            help = "maximum 64-bit dHash Hamming distance for perceptual pairing"
        )]
        dhash_threshold: u32,
    },
    #[command(about = "losslessly graft Apple/Ultra HDR gain-map metadata to ISO 21496-1")]
    Graft {
        #[arg(help = "source JPEG, HEIC, or AVIF image")]
        input: PathBuf,
        #[arg(
            short,
            long,
            required = true,
            help = "destination path for the new ISO 21496-1 file"
        )]
        output: PathBuf,
        #[arg(short = 'f', long, help = "replace --output if it already exists")]
        overwrite: bool,
    },
}

pub fn run_env() -> i32 {
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    run(std::env::args_os(), &mut stdout, &mut stderr)
}

pub fn run<I, T>(args: I, out: &mut dyn Write, err: &mut dyn Write) -> i32
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let cli = match Cli::try_parse_from(args) {
        Ok(c) => c,
        Err(e) => {
            if e.kind() == clap::error::ErrorKind::DisplayHelp
                || e.kind() == clap::error::ErrorKind::DisplayVersion
            {
                let _ = write!(out, "{e}");
                return EXIT_OK;
            }
            let _ = write!(err, "{e}");
            return EXIT_USAGE;
        }
    };

    let Some(cmd) = cli.command else {
        let mut help = Cli::command();
        let mut buf = Vec::new();
        let _ = help.write_help(&mut buf);
        let _ = err.write_all(&buf);
        let _ = writeln!(err);
        return EXIT_USAGE;
    };

    let fail_on = match parse_fail_on(&cli.global.fail_on) {
        Ok(f) => f,
        Err(msg) => {
            let _ = writeln!(err, "gmaudit: error: {msg}");
            return EXIT_USAGE;
        }
    };

    let res = match cmd {
        Commands::Check { files } => run_check(&files, &cli.global, &fail_on, out, err),
        Commands::Scan {
            directory,
            recursive,
        } => run_scan(&directory, recursive, &cli.global, &fail_on, out, err),
        Commands::Diff {
            source_dir,
            export_dir,
            recursive,
            r#match,
            dhash_threshold,
        } => run_diff(
            &source_dir,
            &export_dir,
            recursive,
            r#match,
            dhash_threshold,
            &cli.global,
            &fail_on,
            out,
            err,
        ),
        Commands::Graft {
            input,
            output,
            overwrite,
        } => run_graft(&input, &output, overwrite, cli.global.json, out, err),
    };

    match res {
        Ok(code) => code,
        Err(CliError::Usage(msg)) => {
            let _ = writeln!(err, "gmaudit: error: {msg}");
            EXIT_USAGE
        }
        Err(CliError::Io(e)) => {
            let _ = writeln!(err, "gmaudit: error: {e}");
            EXIT_FINDINGS
        }
    }
}

enum CliError {
    Usage(String),
    Io(io::Error),
}

impl From<io::Error> for CliError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

fn parse_fail_on(raw: &str) -> Result<HashSet<String>, String> {
    let mut allowed: HashSet<&str> = ALL_VERDICTS.iter().copied().collect();
    allowed.extend(detect::STATES.iter().copied());
    let values: HashSet<String> = raw
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    let mut unknown: Vec<&str> = values
        .iter()
        .map(String::as_str)
        .filter(|v| !allowed.contains(v))
        .collect();
    unknown.sort();
    if !unknown.is_empty() {
        return Err(format!(
            "unknown --fail-on value(s): {}",
            unknown.join(", ")
        ));
    }
    Ok(values)
}

fn report_fails(r: &FileReport, fail_on: &HashSet<String>) -> bool {
    fail_on.contains(&r.state)
        || r.state == detect::ERROR
        || (fail_on.contains(detect::ORIENTATION_MISMATCH) && r.orientation_mismatch.is_some())
}

fn require_dir(path: &Path) -> Result<&Path, CliError> {
    if !path.is_dir() {
        return Err(CliError::Usage(format!(
            "not a directory: {}",
            path.display()
        )));
    }
    Ok(path)
}

fn run_check(
    files: &[PathBuf],
    global: &GlobalOpts,
    fail_on: &HashSet<String>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<i32, CliError> {
    let mut reports: Vec<FileReport> = files.iter().map(|f| detect::classify(f)).collect();
    attach_ultrahdr(&mut reports, global.verify_with_ultrahdr.as_deref(), err);
    if global.json {
        report::write_check_json(&reports, out)?;
    } else {
        report::write_check_table(&reports, out)?;
    }
    if let Some(ref csv_path) = global.csv {
        report::write_csv(&report::check_csv_rows(&reports), csv_path)?;
    }
    Ok(if reports.iter().any(|r| report_fails(r, fail_on)) {
        EXIT_FINDINGS
    } else {
        EXIT_OK
    })
}

fn run_scan(
    directory: &Path,
    recursive: bool,
    global: &GlobalOpts,
    fail_on: &HashSet<String>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<i32, CliError> {
    let dir = require_dir(directory)?;
    let mut files = iter_image_files(dir, recursive);
    files.sort();
    if files.is_empty() {
        let _ = writeln!(err, "gmaudit: no image files found under {}", dir.display());
    }
    run_check(&files, global, fail_on, out, err)
}

#[allow(clippy::too_many_arguments)]
fn run_diff(
    source_dir: &Path,
    export_dir: &Path,
    recursive: bool,
    mode: MatchMode,
    dhash_threshold: u32,
    global: &GlobalOpts,
    fail_on: &HashSet<String>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<i32, CliError> {
    if dhash_threshold > 64 {
        return Err(CliError::Usage(
            "--dhash-threshold must be between 0 and 64".into(),
        ));
    }
    let src_root = require_dir(source_dir)?;
    let exp_root = require_dir(export_dir)?;
    let sources = iter_image_files(src_root, recursive);
    let exports = iter_image_files(exp_root, recursive);
    let pairs = build_pairs(
        &sources,
        &exports,
        src_root,
        exp_root,
        mode.as_str(),
        dhash_threshold,
    );

    let mut all_paths: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    for pair in &pairs {
        for p in pair.sources.iter().chain(pair.exports.iter()) {
            if seen.insert(p.clone()) {
                all_paths.push(p.clone());
            }
        }
    }
    let mut list_reports: Vec<FileReport> = all_paths.iter().map(|p| detect::classify(p)).collect();
    attach_ultrahdr(
        &mut list_reports,
        global.verify_with_ultrahdr.as_deref(),
        err,
    );
    let reports: HashMap<PathBuf, FileReport> = all_paths.into_iter().zip(list_reports).collect();

    let diffs: Vec<_> = pairs
        .iter()
        .flat_map(|pair| diff_pair(pair, &reports))
        .collect();
    if global.json {
        report::write_diff_json(&diffs, out)?;
    } else {
        report::write_diff_table(&diffs, out)?;
    }
    if let Some(ref csv_path) = global.csv {
        report::write_csv(&report::diff_csv_rows(&diffs), csv_path)?;
    }
    let check_orient = fail_on.contains(detect::ORIENTATION_MISMATCH);
    let failed = diffs.iter().any(|d| {
        fail_on.contains(&d.verdict)
            || d.verdict == crate::pairing::ERROR
            || (check_orient && diff_has_orientation_mismatch(d))
    });
    Ok(if failed { EXIT_FINDINGS } else { EXIT_OK })
}

fn diff_has_orientation_mismatch(d: &crate::pairing::Diff) -> bool {
    d.source
        .iter()
        .chain(d.export.iter())
        .chain(&d.extra_sources)
        .chain(&d.extra_exports)
        .any(|r| r.orientation_mismatch.is_some())
}

fn run_graft(
    input: &Path,
    output: &Path,
    overwrite: bool,
    json: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<i32, CliError> {
    if !input.is_file() {
        return Err(CliError::Usage(format!(
            "input file not found: {}",
            input.display()
        )));
    }
    if graft::is_same_file(input, output) {
        return Err(CliError::Usage(
            "refusing to overwrite source in place; choose a distinct --output path".into(),
        ));
    }
    let parent = graft::parent_dir_or_dot(output);
    if !parent.is_dir() {
        return Err(CliError::Usage(format!(
            "output directory does not exist: {}",
            parent.display()
        )));
    }
    if output.exists() && !overwrite {
        return Err(CliError::Usage(format!(
            "output already exists (use --overwrite to replace): {}",
            output.display()
        )));
    }
    let result = match graft::graft(input, output, overwrite) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "gmaudit: graft failed: {e}");
            return Ok(EXIT_FINDINGS);
        }
    };
    if json {
        report::write_graft_json(&result, out)?;
    } else {
        report::write_graft_summary(&result, out)?;
    }
    Ok(EXIT_OK)
}

fn find_on_path(tool: &str) -> Option<PathBuf> {
    let direct = PathBuf::from(tool);
    if direct.components().count() > 1 {
        return direct.is_file().then_some(direct);
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let cand = dir.join(tool);
        if cand.is_file() {
            return Some(cand);
        }
        #[cfg(windows)]
        {
            for ext in ["exe", "cmd", "bat"] {
                let with_ext = dir.join(format!("{tool}.{ext}"));
                if with_ext.is_file() {
                    return Some(with_ext);
                }
            }
        }
    }
    direct.is_file().then_some(direct)
}

fn attach_ultrahdr(reports: &mut [FileReport], tool: Option<&str>, err: &mut dyn Write) {
    let Some(tool) = tool else { return };
    let Some(binary) = find_on_path(tool) else {
        let _ = writeln!(
            err,
            "gmaudit: warning: '{tool}' not found, skipping verification"
        );
        return;
    };
    let has_target = reports
        .iter()
        .any(|r| r.container == "jpeg" && r.state != detect::ERROR);
    if !has_target {
        return;
    }
    let scratch = match tempfile::Builder::new().prefix("gmaudit-").tempdir() {
        Ok(dir) => dir,
        Err(e) => {
            let _ = writeln!(
                err,
                "gmaudit: warning: failed to create temp directory for '{tool}': {e}, skipping verification"
            );
            return;
        }
    };
    for r in reports.iter_mut() {
        if r.container == "jpeg" && r.state != detect::ERROR {
            r.ultrahdr = Some(run_ultrahdr(&binary, r, scratch.path(), err));
        }
    }
}

fn invoke_ultrahdr(
    binary: &Path,
    abs_file: &Path,
    probe: bool,
    scratch: &Path,
) -> Result<std::process::Output, io::Error> {
    let mut cmd = if cfg!(windows)
        && binary
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"))
    {
        let mut c = Command::new("cmd");
        c.arg("/C").arg(binary);
        c
    } else {
        Command::new(binary)
    };
    cmd.arg("-m").arg("1").arg("-j").arg(abs_file);
    if probe {
        cmd.arg("-P");
    }
    cmd.current_dir(scratch).output()
}

fn run_ultrahdr(binary: &Path, r: &FileReport, scratch: &Path, err: &mut dyn Write) -> String {
    let name = binary
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| binary.display().to_string());
    let abs = std::path::absolute(&r.path).unwrap_or_else(|_| r.path.clone());
    let mut proc = match invoke_ultrahdr(binary, &abs, true, scratch) {
        Ok(o) => o,
        Err(e) => return format!("error: could not run {name} ({e})"),
    };
    let stdout = String::from_utf8_lossy(&proc.stdout);
    let stderr = String::from_utf8_lossy(&proc.stderr);
    if stderr.contains(NO_PROBE) || stdout.contains(NO_PROBE) {
        proc = match invoke_ultrahdr(binary, &abs, false, scratch) {
            Ok(o) => o,
            Err(e) => return format!("error: could not run {name} ({e})"),
        };
    }
    let stdout = String::from_utf8_lossy(&proc.stdout);
    let stderr = String::from_utf8_lossy(&proc.stderr);
    let detail_src = if !stderr.trim().is_empty() {
        stderr.trim()
    } else {
        stdout.trim()
    };
    let detail = detail_src.lines().last().map(str::trim).unwrap_or("");
    let theirs = if proc.status.success() {
        "decoded"
    } else if detail.contains(NO_GAINMAP) {
        "no-gainmap"
    } else {
        let code = proc.status.code().unwrap_or(-1);
        let msg = if detail.is_empty() {
            format!("exit {code}")
        } else {
            detail.to_string()
        };
        return format!("undecodable: {msg}");
    };
    if (theirs == "decoded") != r.has_gain_map() {
        let _ = writeln!(
            err,
            "!! disagreement: {} -- gmaudit says {}, {} says {}",
            r.path.display(),
            r.state,
            name,
            theirs
        );
    }
    theirs.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_fail_on_validates_tokens_and_rejects_unknown() {
        let parsed = parse_fail_on("stripped, , orientation-mismatch").unwrap();
        assert!(parsed.contains("stripped"));
        assert!(parsed.contains(detect::ORIENTATION_MISMATCH));
        assert_eq!(parsed.len(), 2);
        assert!(parse_fail_on("stripped,bogus").is_err());
    }

    #[test]
    fn report_fails_checks_error_and_orientation_mismatch() {
        let mut fail_on = HashSet::new();
        fail_on.insert("stripped".to_string());
        let mut r = FileReport {
            path: PathBuf::from("a.jpg"),
            state: detect::NONE.into(),
            container: "jpeg".into(),
            size: 10,
            evidence: Vec::new(),
            gain_map: None,
            error: None,
            rules_fired: Vec::new(),
            ultrahdr: None,
            orientation_mismatch: Some("rotated".into()),
            headroom_stops: None,
            gain_map_metadata: None,
        };
        assert!(!report_fails(&r, &fail_on));
        fail_on.insert(detect::ORIENTATION_MISMATCH.into());
        assert!(report_fails(&r, &fail_on));
        fail_on.clear();
        r.state = detect::ERROR.into();
        assert!(report_fails(&r, &fail_on));
    }

    #[test]
    fn attach_ultrahdr_warns_when_tool_is_missing() {
        let mut reports = vec![FileReport {
            path: PathBuf::from("a.jpg"),
            state: detect::NONE.into(),
            container: "jpeg".into(),
            size: 10,
            evidence: Vec::new(),
            gain_map: None,
            error: None,
            rules_fired: Vec::new(),
            ultrahdr: None,
            orientation_mismatch: None,
            headroom_stops: None,
            gain_map_metadata: None,
        }];
        let mut err = Vec::new();
        attach_ultrahdr(&mut reports, Some("definitely-missing-uhdr-tool"), &mut err);
        let msg = String::from_utf8(err).unwrap();
        assert!(msg.contains("warning"));
        assert!(msg.contains("skipping verification"));
    }

    #[test]
    fn diff_has_orientation_mismatch_checks_extra_sources_and_exports() {
        let base_report = |mismatch: Option<&str>| FileReport {
            path: PathBuf::from("a.jpg"),
            state: detect::ISO_JPEG.into(),
            container: "jpeg".into(),
            size: 10,
            evidence: Vec::new(),
            gain_map: None,
            error: None,
            rules_fired: Vec::new(),
            ultrahdr: None,
            orientation_mismatch: mismatch.map(Into::into),
            headroom_stops: None,
            gain_map_metadata: None,
        };
        let mut d = crate::pairing::Diff {
            stem: "a".into(),
            verdict: "ambiguous".into(),
            source: Some(base_report(None)),
            export: Some(base_report(None)),
            extra_sources: Vec::new(),
            extra_exports: Vec::new(),
            match_method: "stem".into(),
            dhash_distance: None,
        };
        assert!(!diff_has_orientation_mismatch(&d));
        d.extra_sources.push(base_report(Some("rotated")));
        assert!(diff_has_orientation_mismatch(&d));
        d.extra_sources.clear();
        d.extra_exports.push(base_report(Some("transposed")));
        assert!(diff_has_orientation_mismatch(&d));
    }
}
