//! The server's metric names. `stonefly_agent_*` is the agent binary's prefix (its library in
//! `crates/agent`, its binary in `bins/stonefly-agent`): one Prometheus scrapes both programs,
//! and a server metric under that prefix would read as the agent's, or clash with one of its
//! names that means something else (owner decision, 2026-11-25).

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use std::fs;
use std::path::{Path, PathBuf};

/// Every `.rs` file under `dir`, which may not exist.
fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries {
        let path = entry.unwrap().path();
        if path.is_dir() {
            sources(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

/// Scans the source of every crate and binary but the agent's for a string that starts a
/// metric name with the agent's prefix. Only `src`: a test may name such a metric to say it
/// is absent.
#[test]
fn no_server_metric_takes_the_agent_binarys_prefix() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    // Built in two parts, so this file never matches itself.
    let prefix = format!("\"stonefly_{}", "agent_");
    let mut files = Vec::new();
    for group in ["crates", "bins"] {
        for entry in fs::read_dir(root.join(group)).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name();
            if name == "agent" || name == "stonefly-agent" {
                continue;
            }
            sources(&entry.path().join("src"), &mut files);
        }
    }
    assert!(
        files.len() > 50,
        "found only {} source files under {}",
        files.len(),
        root.display()
    );
    let offenders: Vec<String> = files
        .iter()
        .flat_map(|file| {
            let text = fs::read_to_string(file).unwrap();
            text.lines()
                .enumerate()
                .filter(|(_, line)| line.contains(&prefix))
                .map(|(n, line)| format!("{}:{}: {}", file.display(), n + 1, line.trim()))
                .collect::<Vec<_>>()
        })
        .collect();
    assert!(
        offenders.is_empty(),
        "server code names a metric with the agent binary's prefix stonefly_agent_; use the \
         server's own (stonefly_assignment_, stonefly_state_, stonefly_engine_...):\n{}",
        offenders.join("\n")
    );
}
