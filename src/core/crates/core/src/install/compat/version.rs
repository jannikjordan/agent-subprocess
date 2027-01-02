//! CLI version banners: how they are read, compared with the minimum of a
//! feature and refused.

use super::*;

pub(super) struct CliVersion {
    pub(super) numbers: [u32; 3],
    pub(super) max_component_digits: usize,
    pub(super) has_leading_zero: bool,
    pub(super) suffix: Option<char>,
}

/// Exactly `X.Y.Z`, with the widest component and whether one is zero-padded.
fn release_numbers(core: &str) -> Option<([u32; 3], usize, bool)> {
    let mut parts = core.split('.');
    let mut numbers = [0; 3];
    let mut max_component_digits = 0;
    let mut has_leading_zero = false;
    for number in &mut numbers {
        let part = parts.next()?;
        if !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        *number = part.parse().ok()?;
        max_component_digits = max_component_digits.max(part.len());
        has_leading_zero |= part.len() > 1 && part.starts_with('0');
    }
    parts
        .next()
        .is_none()
        .then_some((numbers, max_component_digits, has_leading_zero))
}

const MAX_RELEASE: usize = 32;

/// Whether `text` is exactly `X.Y.Z`.
pub(crate) fn is_release(text: &str) -> bool {
    // Zero padding would otherwise make a version of any length.
    text.len() <= MAX_RELEASE && release_numbers(text).is_some()
}

/// Whether `available` is a newer release than the installed banner names, or
/// None when either is not a version. A prerelease is older than its release,
/// and build data does not count.
pub(crate) fn is_newer_release(provider: Provider, available: &str, banner: &str) -> Option<bool> {
    let (available, ..) = release_numbers(available)?;
    let installed = parse_cli_version(provider, banner)?;
    Some(
        available > installed.numbers
            || available == installed.numbers && installed.suffix == Some('-'),
    )
}

/// Parse the provider banner and retain the details checked by each caller.
pub(super) fn parse_cli_version(provider: Provider, line: &str) -> Option<CliVersion> {
    let version = match provider {
        Provider::Codex => line.strip_prefix("codex-cli "),
        Provider::Claude => line.strip_suffix(" (Claude Code)"),
    }?;
    let (core, suffix) = version.split_at(version.find(['-', '+']).unwrap_or(version.len()));
    let (numbers, max_component_digits, has_leading_zero) = release_numbers(core)?;
    if let Some(metadata) = suffix.get(1..)
        && metadata.len() > 41
    {
        return None;
    }
    let (release_suffix, build) = suffix
        .split_once('+')
        .map_or((suffix, None), |(release, build)| (release, Some(build)));
    if let Some(build) = build
        && !build.split('.').all(|identifier| {
            !identifier.is_empty()
                && identifier
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
    {
        return None;
    }
    if let Some(prerelease) = release_suffix.strip_prefix('-') {
        let bytes = prerelease.as_bytes();
        if !bytes.first().is_some_and(u8::is_ascii_alphanumeric)
            || !bytes[1..]
                .iter()
                .all(|byte| byte.is_ascii_alphanumeric() || b".-".contains(byte))
        {
            return None;
        }
    }
    Some(CliVersion {
        numbers,
        max_component_digits,
        has_leading_zero,
        suffix: suffix.chars().next(),
    })
}

pub(super) fn inventory_version(provider: Provider, output: &[u8]) -> Option<&str> {
    let line = std::str::from_utf8(output.trim_ascii()).ok()?;
    // Keep the legacy inventory grammar when the ephemeral check accepts a wider number.
    parse_cli_version(provider, line)
        .filter(|version| version.max_component_digits <= 9)
        .map(|_| line)
}

pub(crate) fn meets_ephemeral_minimum(
    provider: Provider,
    output: &[u8],
    minimum: [u32; 3],
) -> bool {
    meets_minimum(provider, output, minimum, BuildMetadata::Reject)
}

#[derive(Clone, Copy)]
pub(super) enum BuildMetadata {
    Reject,
    Allow,
}

fn release_version(
    provider: Provider,
    line: &[u8],
    build_metadata: BuildMetadata,
) -> Option<[u32; 3]> {
    let version = parse_cli_version(provider, std::str::from_utf8(line).ok()?)?;
    let eligible_suffix = match build_metadata {
        BuildMetadata::Reject => version.suffix.is_none(),
        BuildMetadata::Allow => version.suffix != Some('-'),
    };
    (eligible_suffix && !version.has_leading_zero).then_some(version.numbers)
}

pub(super) fn meets_minimum(
    provider: Provider,
    output: &[u8],
    minimum: [u32; 3],
    build_metadata: BuildMetadata,
) -> bool {
    let line = output
        .strip_suffix(b"\r\n")
        .or_else(|| output.strip_suffix(b"\n"))
        .unwrap_or(output);
    release_version(provider, line, build_metadata).is_some_and(|version| version >= minimum)
}

/// The first CLI release verified to support ephemeral interactive sessions.
pub(super) fn minimum_ephemeral_version(provider: Provider) -> [u32; 3] {
    match provider {
        Provider::Claude => [2, 1, 346],
        Provider::Codex => [0, 177, 4],
    }
}

/// The minimum advertised by operation-aware inventory.
pub(crate) fn ephemeral_minimum(provider: Provider) -> String {
    let [a, b, c] = minimum_ephemeral_version(provider);
    format!("{a}.{b}.{c}")
}

/// Report only parsed stable versions; other banners stay private.
pub(crate) fn ephemeral_version_failure(provider: Provider, output: &[u8]) -> Option<Failure> {
    version_failure(
        provider,
        output,
        minimum_ephemeral_version(provider),
        "ephemeral interactive session",
        BuildMetadata::Reject,
    )
}

/// The first Codex release whose configured App Server launch was qualified.
pub(crate) const CLAUDE_CONFIGURED_MINIMUM: [u32; 3] = [2, 1, 348];
pub(crate) const CODEX_CONFIGURED_MINIMUM: [u32; 3] = [0, 178, 0];

/// The oldest Codex release whose isolated thread was measured with live text
/// and compaction.
pub(crate) const CODEX_ISOLATED_MINIMUM: [u32; 3] = [0, 180, 0];

pub(super) fn version_failure(
    provider: Provider,
    output: &[u8],
    minimum: [u32; 3],
    feature: &str,
    build_metadata: BuildMetadata,
) -> Option<Failure> {
    if !meets_minimum(provider, output, minimum, build_metadata) {
        let detected = release_version(provider, output.trim_ascii(), build_metadata);
        return Some(minimum_failure(
            "unsupported_setting",
            provider,
            minimum,
            feature,
            detected,
        ));
    }
    None
}

pub(crate) fn minimum_failure(
    code: &'static str,
    provider: Provider,
    [major, minor, patch]: [u32; 3],
    feature: &str,
    detected: Option<[u32; 3]>,
) -> Failure {
    let label = match provider {
        Provider::Claude => "Claude",
        Provider::Codex => "Codex",
    };
    let version_status = detected
        .map(|[a, b, c]| format!("Detected {a}.{b}.{c}."))
        .unwrap_or_else(|| "The installed version could not be verified.".to_owned());
    Failure::new(
        code,
        format!(
            "{label} {feature} requires {label} CLI {major}.{minor}.{patch} or newer. {version_status} Upgrade the CLI or select a compatible installation with Client(executables=...)."
        ),
    )
}

/// The numbers of exactly `X.Y.Z` without zero padding and with components of
/// at most nine digits, as an inventory states a minimum.
pub(crate) fn release_triplet(text: &str) -> Option<[u32; 3]> {
    release_numbers(text).and_then(|(numbers, digits, zero)| (!zero && digits <= 9).then_some(numbers))
}

/// Whether this is the provider's own version line, as an inventory reports it.
pub(crate) fn is_provider_banner(provider: Provider, banner: &str) -> bool {
    parse_cli_version(provider, banner).is_some()
}

/// The release the provider's own banner names, without prerelease or build data.
pub(crate) fn banner_release(provider: Provider, banner: &str) -> Option<[u32; 3]> {
    release_version(provider, banner.as_bytes(), BuildMetadata::Reject)
}

/// Whether the provider's banner, build data allowed, is older than `minimum`.
pub(crate) fn release_banner_below(provider: Provider, banner: &str, minimum: &str) -> bool {
    let Some((minimum, ..)) = release_numbers(minimum) else {
        return false;
    };
    parse_cli_version(provider, banner).is_some_and(|version| {
        version.suffix != Some('-')
            && !version.has_leading_zero
            && version.max_component_digits <= 9
            && version.numbers < minimum
    })
}
