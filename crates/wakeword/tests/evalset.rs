//! The evaluation-set slice re-run through the Rust detector alone.
//!
//! `tools/wakeword-train/evaluate.py slice` renders a slice of the held-out evaluation (negative
//! audio, positive trials, confusables) to WAV files with a manifest and an `expected.json`
//! holding the per-label counts that the Python evaluation obtained. This test runs
//! `wakeword-cli eval --json` on the manifest and requires the same counts, i.e. the offline
//! numbers are reproduced by the device code with no Python in the loop.
//!
//! The audio is not checked in (about 200 MB): the test runs when `$WAKEWORD_DATA/evalset`
//! (default `.target/wakeword-data/evalset`) exists and is skipped (passes with a note) otherwise.

use std::path::PathBuf;
use std::process::Command;

fn field(json: &str, label: &str, name: &str) -> Option<u64> {
    let at = json.find(&format!("\"{label}\""))?;
    let rest = &json[at..];
    let end = rest.find('}')?;
    let obj = &rest[..end];
    let k = obj.find(&format!("\"{name}\""))?;
    let v: String = obj[k + name.len() + 2..]
        .chars()
        .skip_while(|c| !c.is_ascii_digit())
        .take_while(|c| c.is_ascii_digit())
        .collect();
    v.parse().ok()
}

#[test]
fn evaluation_slice_matches_the_python_evaluation() {
    let dir = std::env::var_os("WAKEWORD_DATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.target/wakeword-data")
        })
        .join("evalset");
    if !dir.join("manifest.tsv").is_file() {
        eprintln!(
            "no evaluation set in {}: skipping (see tools/wakeword-train/evaluate.py slice)",
            dir.display()
        );
        return;
    }
    let expected = std::fs::read_to_string(dir.join("expected.json")).expect("expected.json");
    let out = Command::new(env!("CARGO_BIN_EXE_wakeword-cli"))
        .args([
            "eval",
            dir.join("manifest.tsv").to_str().unwrap(),
            "--json",
            "--window",
            "0.6",
        ])
        .output()
        .expect("run wakeword-cli");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let got = String::from_utf8(out.stdout).unwrap();
    let mut labels = 0;
    // Compare every label that appears in the expected summary.
    let exp_labels = &expected[expected.find("\"labels\"").unwrap()
        ..expected.find("\"decision_logic_mismatches\"").unwrap()];
    for part in exp_labels.split("\n  \"").skip(1) {
        let label = &part[..part.find('"').unwrap()];
        for name in ["files", "files_detected", "detections"] {
            let want = field(exp_labels, label, name)
                .unwrap_or_else(|| panic!("{label}.{name} missing in expected.json"));
            let have = field(&got, label, name)
                .unwrap_or_else(|| panic!("{label}.{name} missing in the CLI output"));
            assert_eq!(have, want, "{label}: {name}");
        }
        labels += 1;
    }
    assert!(labels >= 3, "expected summary has too few labels");
    eprintln!("evaluation slice: {labels} labels identical to the Python evaluation");
}
