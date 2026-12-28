//! Parsing of pasted links, custom headers and cURL commands.

use crate::{error::{ArkError, Result}, http_range::{ArchiveSource, HttpSource}};

pub fn parse_headers(text: &str) -> Result<Vec<(String, String)>> {
    let mut out = Vec::new();
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        let (name, value) = line.split_once(':').ok_or_else(|| ArkError::Message(format!("header must use Name: value — found '{line}'")))?;
        if name.eq_ignore_ascii_case("range") { continue; }
        out.push((name.trim().to_string(), value.trim().to_string()));
    }
    Ok(out)
}

pub fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { TABLE[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[(n & 63) as usize] as char } else { '=' });
    }
    out
}

pub fn curl_option_takes_value(flag: &str) -> bool {
    matches!(
        flag,
        "-X" | "--request"
            | "-d" | "--data" | "--data-raw" | "--data-binary" | "--data-urlencode" | "--data-ascii" | "--json"
            | "-o" | "--output"
            | "-c" | "--cookie-jar"
            | "-m" | "--max-time"
            | "--connect-timeout"
            | "--retry" | "--retry-delay" | "--retry-max-time"
            | "-w" | "--write-out"
            | "-F" | "--form" | "--form-string"
            | "-T" | "--upload-file"
            | "-U" | "--proxy-user"
            | "-E" | "--cert" | "--key" | "--cacert" | "--capath" | "--pass"
            | "--resolve" | "--connect-to" | "--interface" | "--limit-rate"
            | "-r" | "--range"
            | "-D" | "--dump-header"
            | "-K" | "--config"
            | "-C" | "--continue-at"
            | "--max-redirs" | "--proto" | "--proto-redir" | "--oauth2-bearer"
    )
}

pub fn parse_import(input: &str, manual_headers: &str) -> Result<ArchiveSource> {
    let input = input.trim();
    if input.is_empty() { return Err(ArkError::Message("paste an archive URL or a cURL command first".into())); }
    let first_word = input.split_whitespace().next().unwrap_or("");
    if !first_word.eq_ignore_ascii_case("curl") && !first_word.eq_ignore_ascii_case("curl.exe") {
        return Ok(ArchiveSource::Http(HttpSource::new(input.to_string(), parse_headers(manual_headers)?, None)));
    }
    let tokens = shell_words::split(input).map_err(|_| ArkError::Message("could not parse that cURL command; check its quotes".into()))?;
    let mut headers = parse_headers(manual_headers)?;
    let mut url = None;
    let mut proxy = None;
    let mut end_of_options = false;
    let mut i = 1;
    while i < tokens.len() {
        let token = &tokens[i];
        let take = |i: &mut usize| -> Option<String> { *i += 1; tokens.get(*i).cloned() };
        if end_of_options {
            if url.is_none() { url = Some(token.clone()); }
        } else if token == "--" {
            end_of_options = true;
        } else if token == "-H" || token == "--header" {
            let header = take(&mut i).ok_or_else(|| ArkError::Message("cURL -H is missing a value".into()))?;
            headers.extend(parse_headers(&header)?);
        } else if let Some(header) = token.strip_prefix("--header=") {
            headers.extend(parse_headers(header)?);
        } else if token == "-A" || token == "--user-agent" {
            let ua = take(&mut i).ok_or_else(|| ArkError::Message("cURL -A is missing a value".into()))?;
            headers.push(("User-Agent".into(), ua));
        } else if let Some(ua) = token.strip_prefix("--user-agent=") {
            headers.push(("User-Agent".into(), ua.to_string()));
        } else if token == "-b" || token == "--cookie" {
            let cookie = take(&mut i).ok_or_else(|| ArkError::Message("cURL -b is missing a value".into()))?;
            headers.push(("Cookie".into(), cookie));
        } else if let Some(cookie) = token.strip_prefix("--cookie=") {
            headers.push(("Cookie".into(), cookie.to_string()));
        } else if token == "-e" || token == "--referer" {
            let referer = take(&mut i).ok_or_else(|| ArkError::Message("cURL -e is missing a value".into()))?;
            headers.push(("Referer".into(), referer));
        } else if let Some(referer) = token.strip_prefix("--referer=") {
            headers.push(("Referer".into(), referer.to_string()));
        } else if token == "-u" || token == "--user" {
            let user = take(&mut i).ok_or_else(|| ArkError::Message("cURL -u is missing a value".into()))?;
            headers.push(("Authorization".into(), format!("Basic {}", base64_encode(user.as_bytes()))));
        } else if let Some(user) = token.strip_prefix("--user=") {
            headers.push(("Authorization".into(), format!("Basic {}", base64_encode(user.as_bytes()))));
        } else if token == "-x" || token == "--proxy" {
            proxy = take(&mut i);
        } else if let Some(value) = token.strip_prefix("--proxy=") {
            proxy = Some(value.to_string());
        } else if token == "--url" {
            url = take(&mut i);
        } else if let Some(value) = token.strip_prefix("--url=") {
            url = Some(value.to_string());
        } else if curl_option_takes_value(token) {
            let _ = take(&mut i);
        } else if !token.starts_with('-') && url.is_none() {
            url = Some(token.clone());
        }
        i += 1;
    }
    let url = url.ok_or_else(|| ArkError::Message("no URL was found in the cURL command".into()))?;
    Ok(ArchiveSource::Http(HttpSource::new(url, headers, proxy)))
}
