use std::{io::Write, path::PathBuf};

use arkhive_core::{
    build_index,
    extract::{ExtractOptions, Extractor},
    import::parse_import,
    ArchiveSession, ArchiveSource, ArkError, NetOptions,
};
use serde_json::json;

const USAGE_ERROR: i32 = 1;
const NO_RANGE: i32 = 2;
const INDEX_FAILED: i32 = 3;
const EXTRACT_FAILED: i32 = 4;
const NETWORK: i32 = 5;

#[derive(Default)]
struct Args {
    url: String,
    json: bool,
    files: Vec<String>,
    output: Option<PathBuf>,
    headers: Vec<String>,
    net: NetOptions,
}

fn parse(command: &str, args: &[String]) -> Result<Args, String> {
    let mut out = Args::default();
    let mut args = args.iter();
    let mut url = None;
    while let Some(arg) = args.next() {
        let mut value = || args.next().cloned().ok_or_else(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--json" if matches!(command, "verify" | "list" | "index" | "extract") => out.json = true,
            "--file" if command == "extract" => out.files.push(value()?),
            "-o" if matches!(command, "index" | "extract") => out.output = Some(value()?.into()),
            "--output-dir" if matches!(command, "index" | "extract") => out.output = Some(value()?.into()),
            "--header" => out.headers.push(value()?),
            "--user-agent" => out.net.user_agent = value()?,
            "--timeout" => out.net.timeout_secs = value()?.parse().ok().filter(|n| *n > 0).ok_or("--timeout needs a positive number of seconds")?,
            other if other.starts_with('-') => return Err(format!("unknown option '{other}'")),
            _ if url.is_none() => url = Some(arg.clone()),
            other => return Err(format!("unexpected argument '{other}'")),
        }
    }
    out.url = url.ok_or("an archive URL is required")?;
    if command == "extract" && out.files.is_empty() { return Err("extract needs at least one --file <entry>".into()); }
    Ok(out)
}

fn source(args: &Args) -> Result<ArchiveSource, ArkError> {
    let path = PathBuf::from(&args.url);
    let source = if path.is_file() {
        ArchiveSource::Local(path)
    } else {
        parse_import(&args.url, &args.headers.join("\n"))?
    };
    Ok(source.with_options(args.net.clone()))
}

/// `stage` is the exit code for failures that are neither network nor Range problems.
fn exit_code(error: &ArkError, stage: i32) -> i32 {
    if error.is_range() { NO_RANGE } else if error.is_network() { NETWORK } else { stage }
}

fn fail(json: bool, error: &ArkError, stage: i32, entry: Option<&str>) -> i32 {
    let code = exit_code(error, stage);
    if json {
        say(&json!({ "ok": false, "exitCode": code, "entry": entry, "error": error.to_string() }).to_string());
    } else {
        match entry {
            Some(entry) => eprintln!("error: {entry}: {error}"),
            None => eprintln!("error: {error}"),
        }
    }
    code
}

/// Like `println!`, but a closed pipe (`arkhive-cli list ... | head`) is not a crash.
fn say(line: &str) {
    let _ = writeln!(std::io::stdout(), "{line}");
}

pub async fn run(args: &[String], usage: &str) -> i32 {
    let command = match args.first().map(String::as_str) {
        Some("--help" | "-h") | None => { say(usage); return 0; }
        Some(command @ ("verify" | "list" | "index" | "extract")) => command,
        Some(other) => { eprintln!("unknown subcommand '{other}'\n\n{usage}"); return USAGE_ERROR; }
    };
    let args = match parse(command, &args[1..]) {
        Ok(args) => args,
        Err(message) => { eprintln!("{message}\n\n{usage}"); return USAGE_ERROR; }
    };
    let source = match source(&args) {
        Ok(source) => source,
        Err(error) => { eprintln!("error: {error}"); return USAGE_ERROR; }
    };
    if command == "verify" {
        return match source.probe(None).await {
            Ok(probe) => {
                if args.json {
                    say(&json!({ "ok": true, "size": probe.size, "etag": probe.etag, "lastModified": probe.last_modified }).to_string());
                } else {
                    say(&format!("Range supported: {} ({} bytes)", probe.label, probe.size));
                }
                0
            }
            Err(error) => fail(args.json, &error, NO_RANGE, None),
        };
    }
    let session = match build_index(&source, None).await {
        Ok(session) => session,
        Err(error) => return fail(args.json, &error, INDEX_FAILED, None),
    };
    match command {
        "list" => list(&args, &session),
        "index" => index(&args, &session),
        _ => extract(&args, &session).await,
    }
}

fn list(args: &Args, session: &ArchiveSession) -> i32 {
    if args.json {
        say(&json!(session.info.entries).to_string());
    } else {
        for entry in session.info.entries.iter().filter(|e| e.kind == "file") {
            say(&format!("{:>14}  {:<10}  {}", entry.size, entry.method, entry.path));
        }
    }
    if let Some(warning) = &session.info.warning { eprintln!("warning: {warning}"); }
    0
}

fn index(args: &Args, session: &ArchiveSession) -> i32 {
    let info = &session.info;
    let text = if args.json || args.output.is_some() {
        json!(info).to_string()
    } else {
        format!("{} ({}, {} entries, {} bytes)", info.name, info.version, info.entries.len(), info.total_size)
    };
    match &args.output {
        Some(path) => {
            if let Err(error) = std::fs::write(path, text) {
                return fail(args.json, &error.into(), INDEX_FAILED, None);
            }
        }
        None => say(&text),
    }
    0
}

async fn extract(args: &Args, session: &ArchiveSession) -> i32 {
    let options = ExtractOptions::new(args.output.clone().unwrap_or_else(|| ".".into()));
    let mut extractor = Extractor::default();
    let mut results = Vec::new();
    let mut code = 0;
    for name in &args.files {
        let result = match session.info.entries.iter().find(|e| e.kind == "file" && e.path == *name) {
            Some(entry) => {
                let fetch = extractor.pending_fetch(session, entry);
                if entry.block_size > 0 && fetch > 0 {
                    eprintln!("{name}: entry sits in a shared {}-byte compressed block; fetching {fetch} bytes", entry.block_size);
                }
                extractor.extract(session, &session.source, entry, &options, None, |_| {}).await
            }
            None => Err(ArkError::msg("no file with this name in the archive")),
        };
        match result {
            Ok(path) => {
                if !args.json { say(&path.display().to_string()); }
                results.push(json!({ "entry": name, "ok": true, "path": path }));
            }
            Err(error) => {
                code = exit_code(&error, EXTRACT_FAILED);
                if !args.json { eprintln!("error: {name}: {error}"); }
                results.push(json!({ "entry": name, "ok": false, "error": error.to_string() }));
            }
        }
    }
    if args.json { say(&json!({ "ok": code == 0, "exitCode": code, "files": results }).to_string()); }
    code
}
