//! What a sign-in link may look like before an app gets it.

use super::table;

/// The parameters of a query: each named once, in the characters an address
/// may hold. None for any other query.
fn parameters(query: &str) -> Option<std::collections::HashMap<&str, &str>> {
    let mut parameters = std::collections::HashMap::new();
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=')?;
        let named = !key.is_empty()
            && key.bytes().all(|byte| {
                byte.is_ascii_alphanumeric()
                    || table::AUTH_BROWSER_KEY_PUNCTUATION.as_bytes().contains(&byte)
            });
        if !named || !valid_value(value) || parameters.insert(key, value).is_some() {
            return None;
        }
    }
    Some(parameters)
}

fn valid_value(value: &str) -> bool {
    let mut bytes = value.bytes();
    while let Some(byte) = bytes.next() {
        match byte {
            b'%' => {
                let decoded = bytes
                    .next()
                    .and_then(|byte| char::from(byte).to_digit(16))
                    .zip(bytes.next().and_then(|byte| char::from(byte).to_digit(16)))
                    .map(|(high, low)| high * 16 + low);
                if !decoded.is_some_and(|byte| {
                    (32..127).contains(&byte)
                        && !table::AUTH_BROWSER_REFUSED_ESCAPED.as_bytes().contains(&(byte as u8))
                }) {
                    return false;
                }
            }
            byte if byte.is_ascii_alphanumeric()
                || table::AUTH_BROWSER_VALUE_PUNCTUATION.as_bytes().contains(&byte) => {}
            _ => return false,
        }
    }
    true
}

/// Printable ASCII without the characters no address may hold.
fn plain(value: &str, limit: usize) -> bool {
    value.len() <= limit
        && value.bytes().all(|byte| {
            byte.is_ascii_graphic() && !table::AUTH_BROWSER_REFUSED.as_bytes().contains(&byte)
        })
}

/// Whether the redirect is one of `allowed`; its escapes may be in either case.
fn redirects_to(parameters: &std::collections::HashMap<&str, &str>, allowed: &[&str]) -> bool {
    parameters.get("redirect_uri").is_some_and(|value| {
        let value = value.replace("%3a", "%3A").replace("%2f", "%2F");
        allowed.contains(&value.as_str())
    })
}

/// The address of Codex's browser sign-in, which ends on this host.
pub(super) fn browser_url(value: &str) -> bool {
    plain(value, table::AUTH_BROWSER_MAX_LENGTH)
        && value
            .strip_prefix(table::AUTH_BROWSER_PREFIX)
            .and_then(parameters)
            .is_some_and(|found| redirects_to(&found, table::AUTH_BROWSER_REDIRECTS))
}

/// The link of Claude's sign-in with a code, which works on any device: the
/// short form, or the long one that ends on the provider's code page.
pub(super) fn code_url(value: &str) -> bool {
    let query = table::AUTH_CODE_PREFIXES
        .iter()
        .find_map(|prefix| value.strip_prefix(prefix));
    let Some(query) = query.filter(|_| plain(value, table::AUTH_CODE_URL_MAX_LENGTH)) else {
        return false;
    };
    if let Some(token) = query.strip_prefix(table::AUTH_CODE_SHORT_QUERY) {
        return !token.is_empty()
            && token
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte));
    }
    parameters(query).is_some_and(|found| redirects_to(&found, table::AUTH_CODE_REDIRECT_URIS))
}

#[cfg(test)]
mod tests {
    use super::code_url;

    #[test]
    fn only_the_official_code_links_are_taken() {
        let long = "https://claude.com/cai/oauth/authorize?code=true&redirect_uri=https%3A%2F%2Fplatform.claude.com%2Foauth%2Fcode%2Fcallback&state=a_b";
        for good in ["https://claude.ai/oauth/authorize?z-Ab_9-x", long] {
            assert!(code_url(good), "{good}");
        }
        let local = long.replace("https%3A%2F%2Fplatform.claude.com", "http%3A%2F%2Flocalhost");
        for bad in [
            local.as_str(),
            "https://claude.ai/oauth/authorize?z-",
            "https://claude.ai/oauth/authorize?z-a&redirect_uri=x",
            "https://claude.ai.example/oauth/authorize?z-a",
            "http://claude.ai/oauth/authorize?z-a",
            "https://claude.ai/oauth/authorize?state=a&state=b",
        ] {
            assert!(!code_url(bad), "{bad}");
        }
    }
}
