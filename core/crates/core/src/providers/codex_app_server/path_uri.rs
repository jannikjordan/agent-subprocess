//! The `env://<environment>/<path>` references Codex adds to file changes.
//! https://github.com/openai/codex/blob/rust-v0.181.0-alpha.12/codex-rs/utils/path-uri/src/environment_path_uri.rs

/// Whether the reference names exactly this absolute path in the local environment.
/// The spelling decides between POSIX and Windows, never the host.
pub(super) fn names_local_path(uri: &str, path: &str) -> bool {
    native_path(uri).is_some_and(|(native, anchor)| {
        // Codex may fold the case of a drive letter or UNC server, never of a file name.
        path.get(..anchor)
            .is_some_and(|start| start.eq_ignore_ascii_case(&native[..anchor]))
            && path[anchor..] == native[anchor..]
    })
}

/// The native spelling of a local reference, and the length of its drive or server.
fn native_path(uri: &str) -> Option<(String, usize)> {
    let encoded = uri.strip_prefix("env://local/")?;
    // Codex always escapes these. A raw one could end or rewrite the path of a URL.
    if !encoded
        .bytes()
        .all(|byte| byte.is_ascii_graphic() && !matches!(byte, b'?' | b'#' | b'\\'))
    {
        return None;
    }
    // A second leading slash introduces a UNC server.
    let (server, encoded) = match encoded.strip_prefix('/') {
        Some(unc) => {
            let (server, path) = unc.split_once('/').filter(|(server, _)| !server.is_empty())?;
            (Some(server), path)
        }
        None => (None, encoded),
    };
    let names = encoded.split('/').map(decode).collect::<Option<Vec<_>>>()?;
    let drive = matches!(names[0].as_bytes(), [letter, b':'] if letter.is_ascii_alphabetic());
    let windows = server.is_some() || drive;
    // An escaped separator would move a component boundary.
    let ambiguous = |name: &String| {
        matches!(name.as_str(), "" | "." | "..")
            || name.contains(['/', '\0'])
            || (windows && name.contains('\\'))
    };
    if names.iter().any(ambiguous) {
        return None;
    }
    Some(match server {
        Some(server) => (format!(r"\\{server}\{}", names.join(r"\")), 2 + server.len()),
        None if drive => (names.join(r"\"), 1),
        None => (format!("/{}", names.join("/")), 0),
    })
}

/// Decode percent escapes once. Codex cannot show a name that is not UTF-8 as a path.
fn decode(name: &str) -> Option<String> {
    let mut bytes = name.bytes();
    let mut decoded = Vec::with_capacity(name.len());
    while let Some(byte) = bytes.next() {
        decoded.push(if byte == b'%' {
            let mut digit = || char::from(bytes.next()?).to_digit(16);
            u8::try_from(digit()? * 16 + digit()?).ok()?
        } else {
            byte
        });
    }
    String::from_utf8(decoded).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_references_name_the_displayed_path_on_every_platform() {
        for (uri, path) in [
            ("env://local/work/notes.txt", "/work/notes.txt"),
            ("env://local/work/a%23%25", "/work/a#%"),
            ("env://local/work/a%20b%3F", "/work/a b?"),
            ("env://local/work/100%2525", "/work/100%25"),
            ("env://local/work/back%5Cslash", r"/work/back\slash"),
            ("env://local/work/log:notes", "/work/log:notes"),
            ("env://local/C%7C/work", "/C|/work"),
            ("env://local/work/%C3%A9%F0%9F%A6%80", "/work/é🦀"),
            ("env://local/work/%c3%a9", "/work/é"),
            ("env://local/D:/repo/a%20b.txt", r"D:\repo\a b.txt"),
            ("env://local/D:/repo/new.txt", r"d:\repo\new.txt"),
            ("env://local/D%3A/repo/new.txt", r"D:\repo\new.txt"),
            ("env://local//server/share/new.txt", r"\\server\share\new.txt"),
            ("env://local//server/share/%C3%A9", r"\\SERVER\share\é"),
        ] {
            assert!(names_local_path(uri, path), "{uri} {path}");
        }
    }

    #[test]
    fn other_owners_paths_and_spellings_do_not_match() {
        for (uri, path) in [
            ("env://build/work/a", "/work/a"),
            ("env://locally/work/a", "/work/a"),
            ("env://env1/work/a", "/work/a"),
            ("file:///work/a", "/work/a"),
            ("/work/a", "/work/a"),
            ("", ""),
            ("env://local", ""),
            ("env://local/", "/"),
            ("env://local/work/b", "/work/a"),
            ("env://local/work/A", "/work/a"),
            ("env://local/work/a", "work/a"),
            ("env://local/work/a/", "/work/a/"),
            ("env://local/work/../a", "/work/../a"),
            ("env://local/work/%2E%2E/a", "/work/../a"),
            ("env://local/work/a%2Fb", "/work/a/b"),
            ("env://local/work/a%00", "/work/a\0"),
            ("env://local/work/a%zz", "/work/a%zz"),
            ("env://local/work/a%2", "/work/a%2"),
            ("env://local/work/%FF", "/work/\u{fffd}"),
            ("env://local/work/a?b", "/work/a?b"),
            ("env://local/work/a#b", "/work/a#b"),
            ("env://local/work/a b", "/work/a b"),
            ("env://local/work/é", "/work/é"),
            // A drive or server never stands for a POSIX path.
            ("env://local/C:/work/a", "/C:/work/a"),
            ("env://local//server/share/a", "/server/share/a"),
            ("env://local//server/share/a", "//server/share/a"),
            ("env://local/server/share/a", r"\\server\share\a"),
            ("env://local/D:/repo/a", r"C:\repo\a"),
            ("env://local/D:/repo/A", r"D:\repo\a"),
            ("env://local/D:/repo%5Ca", r"D:\repo\a"),
            ("env://local//other/share/a", r"\\server\share\a"),
            ("env://local///share/a", r"\\\share\a"),
            // The anchor may fall inside a character.
            ("env://local/D:/a", "é:\\a"),
        ] {
            assert!(!names_local_path(uri, path), "{uri} {path}");
        }
    }
}
