//! The documented exit codes and `--json` output, checked against a local server.

#[path = "../../arkhive-core/tests/support/range_server.rs"]
mod range_server;

use std::process::Command;

use range_server::{Mode, RangeServer};

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(format!("{}/../arkhive-core/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

fn run(args: &[&str]) -> (i32, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_arkhive-cli")).args(args).output().unwrap();
    (output.status.code().unwrap(), String::from_utf8_lossy(&output.stdout).into_owned())
}

#[test]
fn usage_errors_are_1() {
    for args in [&["bogus"][..], &["list"], &["extract", "x.zip"], &["list", "x", "--nope"], &["verify", "u", "--timeout", "0"]] {
        assert_eq!(run(args).0, 1, "{args:?}");
    }
    assert_eq!(run(&["--help"]).0, 0);
}

#[test]
fn verify_list_index_and_extract() {
    let server = RangeServer::start(fixture("deflate.zip"), Mode::Strict206);
    let url = server.url("deflate.zip");
    assert_eq!(run(&["verify", &url]).0, 0);
    let (code, out) = run(&["list", &url, "--json"]);
    let listed: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!((code, listed.as_array().unwrap().len()), (0, 3));

    let dir = std::env::temp_dir().join(format!("arkhive-cli-{}", std::process::id()));
    let index = dir.with_extension("json");
    assert_eq!(run(&["index", &url, "-o", index.to_str().unwrap()]).0, 0);
    assert!(serde_json::from_slice::<serde_json::Value>(&std::fs::read(&index).unwrap()).unwrap()["entries"].is_array());

    let (code, out) = run(&["extract", &url, "--file", "alpha.txt", "--json", "-o", dir.to_str().unwrap()]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(std::fs::read(dir.join("deflate.zip/alpha.txt")).unwrap(), fixture("content/alpha.txt"));
    let (code, out) = run(&["extract", &url, "--file", "missing", "--json", "-o", dir.to_str().unwrap()]);
    assert_eq!(code, 4);
    assert_eq!(serde_json::from_str::<serde_json::Value>(&out).unwrap()["files"][0]["ok"], false);
    let _ = std::fs::remove_dir_all(dir);
    let _ = std::fs::remove_file(index);
}

#[test]
fn server_and_archive_failures() {
    let no_range = RangeServer::start(fixture("stored.zip"), Mode::IgnoreRange);
    assert_eq!(run(&["verify", &no_range.url("a.zip")]).0, 2);
    assert_eq!(run(&["list", &no_range.url("a.zip")]).0, 2);
    let junk = RangeServer::start(vec![0; 500], Mode::Strict206);
    assert_eq!(run(&["list", &junk.url("a.zip")]).0, 3);
    let gone = RangeServer::start(vec![], Mode::Status(404));
    assert_eq!(run(&["verify", &gone.url("a.zip")]).0, 5);
    assert_eq!(run(&["list", "http://127.0.0.1:1/a.zip", "--timeout", "2"]).0, 5);
    let locked = RangeServer::start(fixture("encrypted-entries.7z"), Mode::Strict206);
    let out = std::env::temp_dir();
    assert_eq!(run(&["extract", &locked.url("a.7z"), "--file", "alpha.txt", "-o", out.to_str().unwrap()]).0, 4);
}
