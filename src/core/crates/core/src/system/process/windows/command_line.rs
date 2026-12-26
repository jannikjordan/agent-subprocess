//! The command line and environment block of `CreateProcessW`.

use super::*;

/// Append one argument quoted the way the Microsoft C runtime parses it.
///
/// Works on UTF-16 units, so a path that is not valid Unicode survives.
fn quote_argument(argument: &OsStr, line: &mut Vec<u16>) {
    const QUOTE: u16 = b'"' as u16;
    const BACKSLASH: u16 = b'\\' as u16;
    let units: Vec<u16> = argument.encode_wide().collect();
    let plain = !units.is_empty()
        && !units
            .iter()
            .any(|&unit| matches!(unit, 0x20 | 0x09 | 0x0a | 0x0b | QUOTE));
    if plain {
        line.extend(units);
        return;
    }
    line.push(QUOTE);
    let mut backslashes = 0;
    for unit in units {
        if unit == BACKSLASH {
            backslashes += 1;
            continue;
        }
        let escapes = if unit == QUOTE {
            backslashes * 2 + 1
        } else {
            backslashes
        };
        line.extend(std::iter::repeat_n(BACKSLASH, escapes));
        backslashes = 0;
        line.push(unit);
    }
    line.extend(std::iter::repeat_n(BACKSLASH, backslashes * 2));
    line.push(QUOTE);
}

pub(super) fn command_line(argv: &[OsString]) -> Vec<u16> {
    let mut line = Vec::new();
    for (index, argument) in argv.iter().enumerate() {
        if index == 0 {
            // The program name is parsed without backslash escapes.
            line.push(u16::from(b'"'));
            line.extend(argument.encode_wide());
            line.push(u16::from(b'"'));
        } else {
            line.push(u16::from(b' '));
            quote_argument(argument, &mut line);
        }
    }
    line.push(0);
    line
}

pub(in crate::system::process) fn check_argument_size(spec: &Spec) -> Result<()> {
    // CreateProcessW counts the trailing NUL. The Unicode environment is
    // a separate parameter with a separate encoding.
    const COMMAND_LINE_LIMIT: usize = 32_767;
    if command_line(&spec.argv).len() > COMMAND_LINE_LIMIT {
        return Err(super::argument_size_failure().into());
    }
    Ok(())
}

pub(super) fn environment_block(env: &[(OsString, OsString)]) -> Vec<u16> {
    let mut pairs: Vec<&(OsString, OsString)> = env.iter().collect();
    // CreateProcess wants the names sorted by UTF-16 unit, ignoring case.
    pairs.sort_by_cached_key(|(key, _)| key.encode_wide().map(upcase).collect::<Vec<u16>>());
    let mut block = Vec::new();
    for (key, value) in pairs {
        block.extend(
            key.encode_wide()
                .chain([u16::from(b'=')])
                .chain(value.encode_wide()),
        );
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    block
}

/// One UTF-16 unit in upper case, when that is again one unit, as Windows
/// compares names. A surrogate unit stays as it is.
fn upcase(unit: u16) -> u16 {
    let upper = char::from_u32(u32::from(unit)).map(char::to_uppercase);
    match upper.map(|mut upper| (upper.next(), upper.next())) {
        Some((Some(single), None)) => u16::try_from(u32::from(single)).unwrap_or(unit),
        _ => unit,
    }
}
