//! The `expect_argv` check.

use serde_json::Value;

/// Check received arguments against an `expect_argv` object.
pub(crate) fn check_argv(spec: Option<&Value>, args: &[String]) -> Result<(), String> {
    let Some(spec) = spec else {
        return Ok(());
    };
    let strings = |key: &str| -> Vec<&str> {
        spec.get(key)
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default()
    };
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    if spec.get("equals").is_some() {
        let cwd = std::env::current_dir().map_err(|error| format!("current directory: {error}"))?;
        let cwd = cwd.to_string_lossy();
        // As a JSON string, quotes included, the way the core writes TOML keys.
        let cwd_json = Value::String(cwd.to_string()).to_string();
        let placeholders = [("{cwd_json}", cwd_json.as_str()), ("{cwd}", &cwd)];
        let expected: Vec<String> = strings("equals")
            .into_iter()
            .map(|item| expand(item, &placeholders))
            .collect();
        if args != expected {
            return Err(format!("argv {args:?} differs from the expected list"));
        }
    }
    if !args.starts_with(&strings("prefix")) {
        return Err(format!("argv {args:?} lacks the expected prefix"));
    }
    if !args.ends_with(&strings("suffix")) {
        return Err(format!("argv {args:?} lacks the expected suffix"));
    }
    for item in strings("contains") {
        if !args.contains(&item) {
            return Err(format!("argv lacks {item:?}"));
        }
    }
    for item in strings("absent") {
        if args.contains(&item) {
            return Err(format!("argv contains {item:?}"));
        }
    }
    for item in strings("absent_prefix") {
        if args.iter().any(|arg| arg.starts_with(item)) {
            return Err(format!("an argument starts with {item:?}"));
        }
    }
    for item in strings("contains_substring") {
        if !args.iter().any(|arg| arg.contains(item)) {
            return Err(format!("no argument contains {item:?}"));
        }
    }
    for item in strings("absent_substring") {
        if args.iter().any(|arg| arg.contains(item)) {
            return Err(format!("an argument contains {item:?}"));
        }
    }
    if let Some(options) = spec.get("options").and_then(Value::as_object) {
        for (flag, expected) in options {
            let actual = args
                .iter()
                .position(|arg| arg == flag)
                .and_then(|index| args.get(index + 1));
            if actual.copied() != expected.as_str() {
                return Err(format!("option {flag} was {actual:?}, expected {expected}"));
            }
        }
    }
    Ok(())
}

/// Replace each placeholder in one pass over `template`, so text a
/// replacement inserts is never scanned again.
fn expand(template: &str, placeholders: &[(&str, &str)]) -> String {
    let mut output = String::new();
    let mut rest = template;
    while !rest.is_empty() {
        match placeholders.iter().find(|(name, _)| rest.starts_with(name)) {
            Some((name, value)) => {
                output.push_str(value);
                rest = &rest[name.len()..];
            }
            None => {
                let next = rest.chars().next().unwrap_or_default();
                output.push(next);
                rest = &rest[next.len_utf8()..];
            }
        }
    }
    output
}
