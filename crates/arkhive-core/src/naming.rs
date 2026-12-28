//! Archive display names and safe entry paths.

use std::collections::HashMap;

use crate::index::ArchiveEntry;

pub fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                let b = ((h << 4) | l) as u8;
                if b >= 0x20 && b != 0x7f {
                    out.push(b);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| input.to_string())
}

pub fn url_name(url: &str) -> String {
    let clean = url.split('#').next().unwrap_or(url).split('?').next().unwrap_or(url);
    let last = clean.rsplit('/').next().filter(|s| !s.is_empty()).unwrap_or("remote-archive");
    let decoded = percent_decode(last);
    if decoded.trim().is_empty() { last.to_string() } else { decoded }
}

pub fn strip_archive_ext(name: &str) -> (&str, bool) {
    let lower = name.to_ascii_lowercase();
    for ext in [".tar.gz", ".zip", ".rar", ".7z", ".z01", ".tgz"] {
        if lower.ends_with(ext) && name.len() > ext.len() {
            return (&name[..name.len() - ext.len()], true);
        }
    }
    (name, false)
}

pub fn strip_file_ext(name: &str) -> &str {
    if let Some(dot) = name.rfind('.') {
        if dot > 0 && dot < name.len() - 1 {
            let ext_len = name.len() - dot - 1;
            if ext_len <= 10 && name[dot + 1..].chars().all(|c| c.is_ascii_alphanumeric()) {
                return &name[..dot];
            }
        }
    }
    name
}

pub fn is_garbage_archive_name(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return true;
    }
    let (stem, has_ext) = strip_archive_ext(trimmed);
    let stem = stem.trim();
    if stem.is_empty() {
        return true;
    }
    let lower = stem.to_ascii_lowercase();

    const ALWAYS_GENERIC: &[&str] = &[
        "download", "dl", "file", "get", "blob", "attachment", "remote-archive", "stream", "fetch",
    ];
    if ALWAYS_GENERIC.contains(&lower.as_str()) {
        return true;
    }
    if !has_ext && matches!(lower.as_str(), "archive" | "content" | "data" | "raw" | "index" | "export" | "temp" | "tmp" | "bin") {
        return true;
    }

    // UUID: 8-4-4-4-12 hex
    let parts: Vec<&str> = stem.split('-').collect();
    if parts.len() == 5
        && parts[0].len() == 8 && parts[1].len() == 4 && parts[2].len() == 4
        && parts[3].len() == 4 && parts[4].len() == 12
        && parts.iter().all(|p| p.chars().all(|c| c.is_ascii_hexdigit()))
    {
        return true;
    }

    // Keep non-ASCII filenames as-is.
    if stem.chars().any(|c| !c.is_ascii()) {
        return false;
    }

    let has_sep = stem.chars().any(|c| matches!(c, ' ' | '_' | '-' | '.'));
    let alnum: Vec<char> = stem.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    if alnum.is_empty() {
        return true;
    }
    if has_sep {
        return stem.chars().all(|c| c.is_ascii_digit() || matches!(c, ' ' | '_' | '-' | '.'));
    }

    let len = stem.len();
    let digits = alnum.iter().filter(|c| c.is_ascii_digit()).count();
    let uppers = alnum.iter().filter(|c| c.is_ascii_uppercase()).count();
    let lowers = alnum.iter().filter(|c| c.is_ascii_lowercase()).count();
    let letters = uppers + lowers;

    if letters == 0 {
        return len >= 4 || !has_ext;
    }

    let all_hex = alnum.iter().all(|c| c.is_ascii_hexdigit());
    if all_hex && digits > 0 && ((has_ext && len >= 12) || (!has_ext && len >= 6)) {
        return true;
    }

    let chars: Vec<char> = stem.chars().collect();
    let mut case_transitions = 0usize;
    let mut class_transitions = 0usize;
    let mut cur_upper_run = 0usize;
    let mut has_upper_cluster_before_lower = false;

    for (idx, &c) in chars.iter().enumerate() {
        if c.is_ascii_uppercase() {
            cur_upper_run += 1;
        } else {
            if c.is_ascii_lowercase() && cur_upper_run >= 2 && idx >= cur_upper_run {
                let run_start = idx - cur_upper_run;
                if run_start > 0 {
                    has_upper_cluster_before_lower = true;
                }
            }
            cur_upper_run = 0;
        }
        if idx > 0 {
            let prev = chars[idx - 1];
            if (prev.is_ascii_lowercase() && c.is_ascii_uppercase())
                || (prev.is_ascii_uppercase() && c.is_ascii_lowercase())
            {
                case_transitions += 1;
            }
            if prev.is_ascii_alphabetic() != c.is_ascii_alphabetic() {
                class_transitions += 1;
            }
        }
    }

    // Internal uppercase cluster inside lowercase word, e.g. "iwIGuufwu".
    if has_upper_cluster_before_lower {
        return true;
    }

    // Interleaved letters and digits, e.g. "xK9pQm2R", "dQw4w9WgXcQ", "a1b2c3d4".
    if class_transitions >= 2 && len >= 6 {
        return true;
    }

    // Random mixed-case switching.
    if case_transitions >= 4 && uppers >= 2 && lowers >= 2 {
        return true;
    }

    // Extensionless random base62-like IDs starting lowercase with mixed case or digits.
    if !has_ext && chars[0].is_ascii_lowercase() && case_transitions >= 2 && len >= 6 {
        return true;
    }
    if !has_ext && uppers > 0 && lowers > 0 && digits > 0 && len >= 5 {
        return true;
    }
    if !has_ext && chars[0].is_ascii_lowercase() && uppers >= 2 {
        return true;
    }

    // Vowel ratio check for random consonant strings (skip short all-caps acronyms).
    let vowels = chars
        .iter()
        .filter(|c| matches!(c.to_ascii_lowercase(), 'a' | 'e' | 'i' | 'o' | 'u' | 'y'))
        .count();
    let is_all_upper = lowers == 0;
    if !is_all_upper || len >= 8 {
        if vowels == 0 && letters >= 5 {
            return true;
        }
        if letters >= 9 && (vowels as f64 / letters as f64) < 0.16 {
            return true;
        }
    }

    false
}

pub fn infer_name_from_entries(entries: &[ArchiveEntry]) -> Option<String> {
    let mut folder_sizes: HashMap<String, u64> = HashMap::new();
    let mut folder_counts: HashMap<String, u64> = HashMap::new();
    let mut top_files: Vec<(String, u64)> = Vec::new();

    for entry in entries {
        if entry.kind != "file" {
            continue;
        }
        let parts: Vec<&str> = entry.path.split('/').filter(|p| !p.is_empty()).collect();
        if parts.is_empty() {
            continue;
        }
        let first = parts[0];
        let lower_first = first.to_ascii_lowercase();
        if matches!(lower_first.as_str(), "__macosx" | ".ds_store" | "thumbs.db" | "desktop.ini") {
            continue;
        }
        if parts.len() > 1 {
            *folder_sizes.entry(first.to_string()).or_insert(0) += entry.size;
            *folder_counts.entry(first.to_string()).or_insert(0) += 1;
        } else {
            top_files.push((first.to_string(), entry.size));
        }
    }

    let best_folder = folder_sizes
        .iter()
        .max_by_key(|(name, size)| {
            let count = folder_counts.get(*name).copied().unwrap_or(0);
            (**size, count)
        })
        .map(|(name, size)| (name.clone(), *size, folder_counts.get(name).copied().unwrap_or(0)));

    let best_file = top_files
        .iter()
        .max_by_key(|(_, size)| *size)
        .map(|(name, size)| (name.clone(), *size));

    let chosen = match (best_folder, best_file) {
        (Some((folder_name, f_size, f_count)), Some((file_name, file_size))) => {
            if f_size >= file_size || (f_size == 0 && file_size == 0 && f_count >= 1) {
                folder_name
            } else {
                strip_file_ext(&file_name).to_string()
            }
        }
        (Some((folder_name, _, _)), None) => folder_name,
        (None, Some((file_name, _))) => strip_file_ext(&file_name).to_string(),
        (None, None) => return None,
    };

    let cleaned = chosen.trim().to_string();
    if cleaned.is_empty() { None } else { Some(cleaned) }
}

pub fn clean_entry_path(path: &str) -> String {
    path.replace('\\', "/").trim_start_matches('/').split('/').filter(|part| !part.is_empty() && *part != "." && *part != "..")
        .collect::<Vec<_>>().join("/")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_file(path: &str, size: u64) -> ArchiveEntry {
        ArchiveEntry {
            path: path.into(),
            kind: "file".into(),
            size,
            packed_size: size,
            method: "Stored".into(),
            method_code: 0,
            header_offset: 0,
            header_size: 0,
            data_offset: 0,
            encrypted: false,
            crc32: None,
            ..Default::default()
        }
    }

    #[test]
    fn detects_garbage_names() {
        for bad in [
            "iwIGuufwu",
            "iwIGuufwu.zip",
            "xK9pQm2R",
            "xK9pQm2R.zip",
            "dQw4w9WgXcQ",
            "AbCdEfGh",
            "uTbKxWzQp.zip",
            "a1b2c3d4",
            "kjsdhf83k",
            "qwrtypzxc",
            "f7c2a1b4-3d9e-4f1a-8b2c-1d3e5f7a9b0c",
            "f7c2a1b4-3d9e-4f1a-8b2c-1d3e5f7a9b0c.zip",
            "5f8b3c2a1d9e4b7c",
            "5f8b3c2a1d9e4b7c.zip",
            "d4e5f6a7",
            "123456789",
            "download",
            "download.zip",
            "file",
            "dl",
            "raw",
            "remote-archive",
            "aBcDeF",
            "kX9fG",
        ] {
            assert!(is_garbage_archive_name(bad), "expected garbage: {bad}");
        }
    }

    #[test]
    fn preserves_meaningful_names() {
        for good in [
            "Blender-4.2-Windows.zip",
            "Photos_2025.zip",
            "GameAssets.zip",
            "MyGame.zip",
            "myProject.zip",
            "PDFReader.zip",
            "Photos2025.zip",
            "Windows11.zip",
            "GTA5.zip",
            "ubuntu-24.04-desktop.zip",
            "Season 1 Complete.zip",
            "Minecraft.zip",
            "ARKHIVE.zip",
            "SDK.zip",
            "iPhone15.zip",
            "notes.zip",
            "日本語アーカイブ.zip",
        ] {
            assert!(!is_garbage_archive_name(good), "expected meaningful: {good}");
        }
    }

    #[test]
    fn infers_name_from_single_folder() {
        let entries = vec![
            fake_file("Cool Game/bin/game.exe", 50_000_000),
            fake_file("Cool Game/data/pack.bin", 120_000_000),
            fake_file("Cool Game/README.txt", 1_000),
        ];
        assert_eq!(infer_name_from_entries(&entries).as_deref(), Some("Cool Game"));
    }

    #[test]
    fn infers_name_from_biggest_folder_ignoring_small_root_files() {
        let entries = vec![
            fake_file("README.txt", 1_500),
            fake_file("SmallDocs/guide.pdf", 200_000),
            fake_file("MainAssets/tex1.png", 40_000_000),
            fake_file("MainAssets/tex2.png", 50_000_000),
            fake_file("__MACOSX/._README.txt", 999_999_999),
        ];
        assert_eq!(infer_name_from_entries(&entries).as_deref(), Some("MainAssets"));
    }

    #[test]
    fn infers_name_from_biggest_file_when_larger_than_folders() {
        let entries = vec![
            fake_file("Movie.2025.1080p.mkv", 4_000_000_000),
            fake_file("Subs/english.srt", 50_000),
        ];
        assert_eq!(infer_name_from_entries(&entries).as_deref(), Some("Movie.2025.1080p"));
    }

    #[test]
    fn infers_name_from_largest_top_file() {
        let entries = vec![
            fake_file("tiny.txt", 100),
            fake_file("SetupInstaller.exe", 120_000_000),
        ];
        assert_eq!(infer_name_from_entries(&entries).as_deref(), Some("SetupInstaller"));
    }

    #[test]
    fn parses_url_name_with_percent_decoding() {
        assert_eq!(url_name("https://example.com/files/My%20Game.zip?token=abc#top"), "My Game.zip");
        assert_eq!(url_name("https://pixeldrain.com/api/file/iwIGuufwu"), "iwIGuufwu");
    }
}
