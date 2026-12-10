use serde_json::Value;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::AsRawFd;
use std::os::unix::{fs::symlink, net::UnixListener};
use std::path::Path;
use std::process::{Command, Output};
use std::thread;
use std::time::Duration;

fn wav24(path: &Path, channels: u16, samples: &[i32]) {
    assert_eq!(samples.len() % usize::from(channels), 0);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let size = u32::try_from(samples.len() * 3).unwrap();
    let mut wav = Vec::new();
    wav.extend(b"RIFF");
    // Match the native LAMB writer, which does not pad a final odd data chunk.
    wav.extend((36 + size).to_le_bytes());
    wav.extend(b"WAVEfmt ");
    wav.extend(16_u32.to_le_bytes());
    wav.extend(1_u16.to_le_bytes());
    wav.extend(channels.to_le_bytes());
    wav.extend(48_000_u32.to_le_bytes());
    wav.extend((48_000_u32 * u32::from(channels) * 3).to_le_bytes());
    wav.extend((channels * 3).to_le_bytes());
    wav.extend(24_u16.to_le_bytes());
    wav.extend(b"data");
    wav.extend(size.to_le_bytes());
    for sample in samples {
        wav.extend(&sample.to_le_bytes()[..3]);
    }
    fs::write(path, wav).unwrap();
}

fn scan(root: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_lamb"))
        .args(["exports", "scan", "--root"])
        .arg(root)
        .output()
        .unwrap()
}

fn jsonl(buf: &[u8]) -> Vec<Value> {
    std::str::from_utf8(buf)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap_or_else(|e| panic!("{e}: {line}")))
        .collect()
}

fn file<'a>(rows: &'a [Value], suffix: &str) -> &'a Value {
    rows.iter()
        .find(|r| r["kind"] == "file" && r["path"].as_str().unwrap().ends_with(suffix))
        .unwrap_or_else(|| panic!("missing {suffix}: {rows:?}"))
}

fn pair<'a>(rows: &'a [Value], suffix: &str) -> &'a Value {
    rows.iter()
        .find(|r| r["kind"] == "pair" && r["left"].as_str().is_some_and(|p| p.ends_with(suffix)))
        .unwrap_or_else(|| panic!("missing pair for {suffix}: {rows:?}"))
}

#[test]
fn historical_scan_holds_asymmetric_or_missing_pairs_and_never_mutates() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let l = root.join("batch/percL_del.wav");
    wav24(&l, 1, &[8, -8, 60]);
    wav24(&root.join("batch/percR_del.wav"), 1, &[0, 0, 0]);
    let before = fs::read(&l).unwrap();
    // Peak fails independently of full-file RMS, and sits in the final frame.
    let mut sparse = vec![0; 32_769];
    *sparse.last_mut().unwrap() = -200;
    wav24(&root.join("asym/percL-part001.wav"), 1, &[3; 40]);
    wav24(&root.join("asym/percR-part001.wav"), 1, &sparse);
    // RMS fails independently of peak. No right stem for this pair.
    wav24(&root.join("rms/percL.wav"), 1, &[100; 60]);
    // Identical but opposite inputs must not cancel in a stereo downmix.
    wav24(&root.join("stereo/percL.wav"), 2, &[200, -200, 200, -200]);
    wav24(&root.join("different/percL.wav"), 1, &[3; 3]);
    wav24(&root.join("different/percR.wav"), 1, &[3; 4]);
    let flat_l = "lamb-20261210T100000-percL-48000Hz-000000000-000000003-part001.wav";
    let flat_r = "lamb-20261210T100000-percR-48000Hz-000000000-000000003-part001.wav";
    wav24(&root.join(flat_l), 1, &[3; 3]);
    wav24(&root.join(flat_r), 1, &[3; 3]);

    wav24(&root.join(".partial/percL.wav"), 1, &[3; 3]);
    wav24(&root.join("tmp/percL.wav"), 1, &[3; 3]);
    wav24(&root.join("other/mic.wav"), 1, &[0; 10]);
    symlink(&l, root.join("other/percR.wav")).unwrap();

    let result = scan(root);
    assert!(result.status.success(), "{result:?}");
    let rows = jsonl(&result.stdout);
    let noise = file(&rows, "batch/percL_del.wav");
    assert_eq!(noise["status"], "noise_floor_candidate");
    assert_eq!(noise["metrics"]["frames"], 3);
    assert_eq!(noise["metrics"]["sample_rate"], 48_000);
    assert_eq!(noise["metrics"]["bits_per_sample"], 24);
    let zeros = file(&rows, "batch/percR_del.wav");
    assert_eq!(zeros["status"], "digital_zero");
    assert!(zeros["metrics"]["peak_dbfs"].is_null());
    assert_eq!(pair(&rows, "batch/percL_del.wav")["status"], "review");
    let transient = file(&rows, "asym/percR-part001.wav");
    assert_eq!(transient["status"], "not_candidate");
    assert!(transient["metrics"]["rms_dbfs"].as_f64().unwrap() < -105.0);
    assert_eq!(pair(&rows, "asym/percL-part001.wav")["status"], "hold");
    let rms = file(&rows, "rms/percL.wav");
    assert_eq!(rms["status"], "not_candidate");
    assert!(rms["metrics"]["peak_dbfs"].as_f64().unwrap() <= -95.0);
    assert_eq!(pair(&rows, "rms/percL.wav")["status"], "hold");
    let stereo = file(&rows, "stereo/percL.wav");
    assert_eq!(stereo["status"], "not_candidate");
    assert_eq!(stereo["metrics"]["channels"], 2);
    assert_eq!(pair(&rows, flat_l)["status"], "review");
    let different = pair(&rows, "different/percL.wav");
    assert_eq!(different["status"], "hold");
    assert_eq!(different["reason"], "different_audio_geometry");
    assert_eq!(rows.iter().filter(|r| r["kind"] == "file").count(), 10);
    assert!(rows.iter().all(|r| r["version"] == 1));
    assert_eq!(rows.last().unwrap()["kind"], "summary");
    assert_eq!(rows.last().unwrap()["complete"], true);
    assert_eq!(fs::read(&l).unwrap(), before);
    assert!(root.join("other/percR.wav").is_symlink());
}

#[test]
fn historical_scan_distinguishes_truncation_from_silence() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    wav24(&root.join("batch/percL.wav"), 1, &[8; 64]);
    let truncated = root.join("batch/percR.wav");
    wav24(&truncated, 1, &[0; 64]);
    let mut bytes = fs::read(&truncated).unwrap();
    bytes.pop();
    fs::write(&truncated, bytes).unwrap();
    let result = scan(root);
    assert!(!result.status.success());
    let rows = jsonl(&result.stdout);
    let row = file(&rows, "batch/percR.wav");
    assert_eq!(row["status"], "unknown");
    assert!(row["metrics"].is_null());
    assert!(row["reason"]
        .as_str()
        .is_some_and(|reason| !reason.is_empty()));
    assert_eq!(pair(&rows, "batch/percL.wav")["status"], "hold");
    assert_eq!(rows.last().unwrap()["complete"], false);
}

fn run_against_socket(root: &Path, subcommand: &str, opt_in: bool, reply: String) -> Output {
    let socket = root.join("lamb.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let expected = subcommand.to_owned();
    let server = thread::spawn(move || {
        let mut ready = libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(unsafe { libc::poll(&mut ready, 1, 5000) }, 1);
        let (stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(stream);
        let mut req = String::new();
        reader.read_line(&mut req).unwrap();
        let json: Value = serde_json::from_str(&req).unwrap();
        assert_eq!(json["command"], expected);
        writeln!(reader.get_mut(), "{reply}").unwrap();
    });
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_lamb"));
    cmd.args([subcommand, "--socket"]).arg(&socket);
    if opt_in {
        cmd.arg("--scan-noise-floor");
    }
    let result = cmd.output().unwrap();
    server.join().unwrap();
    fs::remove_file(socket).unwrap();
    result
}

fn written_reply(root: &Path) -> String {
    let path = |s: &str| serde_json::to_string(&root.join(s)).unwrap();
    // The existing streamed wire format publishes response scalars before files.
    format!(
        r#"{{"ok":true,"message":"written","status":null,"persistence_outcome":{{"kind":"written","start_frame":0,"end_frame":64,"frames":64,"export_start_frame":0,"export_frames":64,"duration_seconds":0.001333,"lost_frames":0,"retention_lost_frames":0,"cleared_frames":0,"capture_dropped_frames":0,"output_directory":{},"files":[{},{}]}}}}"#,
        path("batch"),
        path("batch/percL.wav"),
        path("batch/percR.wav")
    )
}

#[test]
fn export_opt_in_only_reads_the_written_paths_and_preserves_success() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    wav24(&root.join("batch/percL.wav"), 1, &[5; 64]);
    wav24(&root.join("batch/percR.wav"), 1, &[6; 64]);
    // This other valid published-looking path is not in the committed outcome.
    wav24(&root.join("another/percL.wav"), 1, &[5; 64]);
    for subcommand in ["dump", "recall"] {
        let baseline = run_against_socket(root, subcommand, false, written_reply(root));
        let opted = run_against_socket(root, subcommand, true, written_reply(root));
        assert!(baseline.status.success());
        assert!(baseline.stderr.is_empty());
        assert!(opted.status.success());
        assert_eq!(opted.stdout, baseline.stdout);
        let rows = jsonl(&opted.stderr);
        assert_eq!(rows.iter().filter(|r| r["kind"] == "file").count(), 2);
        assert_eq!(pair(&rows, "batch/percL.wav")["status"], "review");
    }
    // Checking a corrupt written file must not retrospectively fail publication.
    fs::write(root.join("batch/percL.wav"), b"invalid WAV").unwrap();
    let incomplete = run_against_socket(root, "dump", true, written_reply(root));
    assert!(incomplete.status.success());
    assert!(std::str::from_utf8(&incomplete.stderr)
        .unwrap()
        .contains("unknown"));
}

#[test]
fn export_opt_in_never_scans_a_failed_or_nonwritten_response() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let response = |ok: bool, outcome: &str| {
        format!(
            r#"{{"ok":{ok},"message":"fixture","status":null,"persistence_outcome":{outcome}}}"#
        )
    };
    let no_new = r#"{"kind":"no_new_audio","lost_frames":0,"retention_lost_frames":0,"cleared_frames":0,"capture_dropped_frames":0}"#;
    let skipped = run_against_socket(root, "dump", true, response(true, no_new));
    assert!(skipped.status.success(), "{skipped:?}");
    assert!(skipped.stderr.is_empty());
    let rejected = run_against_socket(root, "recall", true, response(false, no_new));
    assert!(!rejected.status.success());
    assert!(!std::str::from_utf8(&rejected.stderr)
        .unwrap()
        .contains("\"kind\""));
    // A nominally successful response with trailing junk is still invalid.
    let malformed = run_against_socket(root, "dump", true, written_reply(root) + " trailing");
    assert!(!malformed.status.success());
    assert!(!std::str::from_utf8(&malformed.stderr)
        .unwrap()
        .contains("\"kind\""));
}
