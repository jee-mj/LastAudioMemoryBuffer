//! Report-only measurements of published percussion WAVs. No daemon state.

use crate::noise_wav::{measure, Metrics};
use serde::Serialize;
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

const PEAK_LIMIT_DBFS: f64 = -95.0;
const RMS_LIMIT_DBFS: f64 = -105.0;
const SCHEMA: u8 = 1;

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    NoiseFloorCandidate,
    DigitalZero,
    NotCandidate,
    Unknown,
}

impl Status {
    fn quiet(self) -> bool {
        matches!(self, Self::NoiseFloorCandidate | Self::DigitalZero)
    }
}

#[derive(Serialize)]
struct FileRecord<'a> {
    version: u8,
    kind: &'static str,
    path: &'a Path,
    status: Status,
    metrics: Option<&'a Metrics>,
    reason: Option<&'a str>,
}

#[derive(Default, Serialize)]
struct Counts {
    files: usize,
    noise_floor_candidates: usize,
    digital_zero: usize,
    not_candidates: usize,
    unknown: usize,
    traversal_errors: usize,
    review_pairs: usize,
    held_pairs: usize,
}

#[derive(Serialize)]
struct Summary {
    version: u8,
    kind: &'static str,
    complete: bool,
    peak_limit_dbfs: f64,
    rms_limit_dbfs: f64,
    #[serde(flatten)]
    counts: Counts,
}

#[derive(Serialize)]
struct PairRecord<'a> {
    version: u8,
    kind: &'static str,
    left: Option<&'a Path>,
    right: Option<&'a Path>,
    status: &'static str,
    reason: Option<&'static str>,
}

#[derive(Serialize)]
struct TraversalError<'a> {
    version: u8,
    kind: &'static str,
    path: &'a str,
    reason: &'a str,
}

struct Part {
    path: PathBuf,
    status: Status,
    geometry: Option<(u16, u32, u64)>,
}

#[derive(Default)]
struct Pair {
    left: Option<Part>,
    right: Option<Part>,
    duplicate: bool,
}

#[derive(Default)]
struct Report {
    counts: Counts,
    pairs: BTreeMap<(PathBuf, String), Pair>,
}

fn line(out: &mut impl Write, record: &impl Serialize) -> io::Result<()> {
    serde_json::to_writer(&mut *out, record)?;
    out.write_all(b"\n")
}

fn digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

fn side(channel: &str) -> Option<bool> {
    match channel {
        "percl" => Some(true),
        "percr" => Some(false),
        _ => None,
    }
}

// The remaining basename carries the session/range/part identity. Prefer a
// conservative match to guessing that two arbitrary custom paths are mates.
fn identify(path: &Path) -> Option<(bool, String)> {
    if !path.extension()?.to_str()?.eq_ignore_ascii_case("wav") {
        return None;
    }
    let stem = path.file_stem()?.to_str()?.to_ascii_lowercase();
    let stem = stem.strip_suffix("_del").unwrap_or(&stem);
    if let Some(left) = side(stem) {
        return Some((left, String::new()));
    }
    if let Some((channel, part)) = stem.split_once("-part") {
        if digits(part) {
            if let Some(left) = side(channel) {
                return Some((left, format!("part{part}")));
            }
        }
    }
    let mut fields = stem.strip_prefix("lamb-")?.split('-');
    let ts = fields.next()?;
    let left = side(fields.next()?)?;
    let hz = fields.next()?.strip_suffix("hz")?;
    let start = fields.next()?;
    let end = fields.next()?;
    let part = fields.next()?.strip_prefix("part")?;
    let compact_ts = ts.replace('t', "");
    if fields.next().is_some()
        || compact_ts.len() != 14
        || !digits(&compact_ts)
        || ![hz, start, end, part].iter().all(|s| digits(s))
    {
        return None;
    }
    Some((left, format!("{ts}-{hz}-{start}-{end}-part{part}")))
}

fn classify(m: &Metrics) -> Status {
    match (m.peak_dbfs, m.rms_dbfs) {
        (None, None) => Status::DigitalZero,
        (Some(peak), Some(rms)) if peak <= PEAK_LIMIT_DBFS && rms <= RMS_LIMIT_DBFS => {
            Status::NoiseFloorCandidate
        }
        _ => Status::NotCandidate,
    }
}

impl Report {
    fn file(&mut self, path: &Path, label: &Path, out: &mut impl Write) -> io::Result<()> {
        let Some((left, key)) = identify(path) else {
            return Ok(());
        };
        if label.to_str().is_none() {
            return self.error(
                label,
                &io::Error::new(io::ErrorKind::InvalidData, "non-UTF-8 export path"),
                out,
            );
        }
        let result = measure(path);
        let (status, metrics, reason) = match &result {
            Ok(metrics) => (classify(metrics), Some(metrics), None),
            Err(err) => (Status::Unknown, None, Some(err.to_string())),
        };
        self.counts.files += 1;
        match status {
            Status::NoiseFloorCandidate => self.counts.noise_floor_candidates += 1,
            Status::DigitalZero => self.counts.digital_zero += 1,
            Status::NotCandidate => self.counts.not_candidates += 1,
            Status::Unknown => self.counts.unknown += 1,
        }
        line(
            out,
            &FileRecord {
                version: SCHEMA,
                kind: "file",
                path: label,
                status,
                metrics,
                reason: reason.as_deref(),
            },
        )?;
        let group = self
            .pairs
            .entry((label.parent().unwrap_or(Path::new("")).to_path_buf(), key))
            .or_default();
        let slot = if left {
            &mut group.left
        } else {
            &mut group.right
        };
        if slot.is_some() {
            group.duplicate = true;
        } else {
            *slot = Some(Part {
                path: label.to_owned(),
                status,
                geometry: metrics.map(|m| (m.channels, m.sample_rate, m.frames)),
            });
        }
        Ok(())
    }

    fn error(&mut self, path: &Path, err: &io::Error, out: &mut impl Write) -> io::Result<()> {
        self.counts.traversal_errors += 1;
        line(
            out,
            &TraversalError {
                version: SCHEMA,
                kind: "scan_error",
                path: &path.to_string_lossy(),
                reason: &err.to_string(),
            },
        )
    }

    fn finish(mut self, out: &mut impl Write) -> io::Result<bool> {
        for pair in self.pairs.values() {
            let reason = match (&pair.left, &pair.right) {
                _ if pair.duplicate => Some("ambiguous_duplicate"),
                (Some(left), Some(right)) if !left.status.quiet() || !right.status.quiet() => {
                    Some("nonquiet_or_unknown_member")
                }
                (Some(left), Some(right)) if left.geometry != right.geometry => {
                    Some("different_audio_geometry")
                }
                (Some(_), Some(_)) => None,
                _ => Some("missing_mate"),
            };
            if reason.is_none() {
                self.counts.review_pairs += 1;
            } else {
                self.counts.held_pairs += 1;
            }
            line(
                out,
                &PairRecord {
                    version: SCHEMA,
                    kind: "pair",
                    left: pair.left.as_ref().map(|p| p.path.as_path()),
                    right: pair.right.as_ref().map(|p| p.path.as_path()),
                    status: if reason.is_none() { "review" } else { "hold" },
                    reason,
                },
            )?;
        }
        let complete = self.counts.unknown == 0 && self.counts.traversal_errors == 0;
        line(
            out,
            &Summary {
                version: SCHEMA,
                kind: "summary",
                complete,
                peak_limit_dbfs: PEAK_LIMIT_DBFS,
                rms_limit_dbfs: RMS_LIMIT_DBFS,
                counts: self.counts,
            },
        )?;
        Ok(complete)
    }
}

/// Scan the committed path list only, never nearby exports or staging.
pub fn scan_paths(paths: &[PathBuf], out: &mut impl Write) -> io::Result<bool> {
    let mut report = Report::default();
    for path in paths {
        report.file(path, path, out)?;
    }
    report.finish(out)
}

/// Recursively scan an explicitly supplied, quiescent export archive.
pub fn scan_root(root: &Path, out: &mut impl Write) -> io::Result<bool> {
    let mut report = Report::default();
    match fs::symlink_metadata(root) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => {
            report.error(
                root,
                &io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "expected an archive directory, not a symlink",
                ),
                out,
            )?;
            return report.finish(out);
        }
        Err(err) => {
            report.error(root, &err, out)?;
            return report.finish(out);
        }
    }
    let mut pending = vec![root.to_owned()];
    while let Some(dir) = pending.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(err) => {
                report.error(relative(root, &dir), &err, out)?;
                continue;
            }
        };
        let mut children = Vec::new();
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) => {
                    report.error(relative(root, &dir), &err, out)?;
                    continue;
                }
            };
            let name = entry.file_name();
            if name.as_encoded_bytes().starts_with(b".") || name == "tmp" {
                continue;
            }
            let path = entry.path();
            let label = relative(root, &path);
            match entry.file_type() {
                Ok(t) if t.is_dir() => children.push(path),
                Ok(t) if t.is_file() => report.file(&path, label, out)?,
                Ok(_) => {}
                Err(err) => report.error(label, &err, out)?,
            }
        }
        pending.extend(children);
    }
    report.finish(out)
}

fn relative<'a>(root: &Path, path: &'a Path) -> &'a Path {
    path.strip_prefix(root).unwrap_or(path)
}
