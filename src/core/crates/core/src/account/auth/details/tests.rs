use super::*;
use serde_json::json;

fn claude(data: Value, include_identity: bool) -> SignInDetails {
    SignInDetails::claude(data.as_object().unwrap(), include_identity)
}

#[test]
fn the_end_converts_to_utc_and_drops_what_is_not_a_time_with_a_zone() {
    for (reported, expected) in [
        (json!("2027-01-18T17:00:54.106Z"), Some("2027-01-18T17:00:54.106000+00:00")),
        (json!("2027-01-18T19:00:54+02:00"), Some("2027-01-18T17:00:54+00:00")),
        (json!("2027-01-18T09:30:00-07:30"), Some("2027-01-18T17:00:00+00:00")),
        // A past end is still what the status said.
        (json!("2001-01-01T00:00:00Z"), Some("2001-01-01T00:00:00+00:00")),
        (json!("2027-01-18T17:00:54"), None),
        (json!("2027-02-30T17:00:54Z"), None),
        (json!("in 20 days"), None),
        (json!(""), None),
        (json!(1_800_000_000), None),
        (json!({}), None),
        (json!(null), None),
    ] {
        let details = claude(json!({"loginExpiresAt": reported}), false);
        assert_eq!(details.ends_at.as_deref(), expected, "{reported}");
    }
    assert!(claude(json!({}), true).ends_at.is_none());
}

#[test]
fn the_address_is_read_only_when_asked_and_only_when_it_is_plain_text() {
    let plain = json!({"email": "person@example.test"});
    assert_eq!(claude(plain.clone(), true).email.as_deref(), Some("person@example.test"));
    assert!(claude(plain.clone(), false).email.is_none());
    assert_eq!(SignInDetails::codex(&plain, true).email.as_deref(), Some("person@example.test"));
    assert!(SignInDetails::codex(&plain, false).email.is_none());
    let longest = format!("{}@example.test", "a".repeat(MAX_ADDRESS_CHARS - 13));
    assert_eq!(claude(json!({"email": longest}), true).email.as_deref(), Some(longest.as_str()));
    for bad in [
        json!(format!("a{longest}")),
        json!(""),
        json!("person@example.test\n"),
        json!("per\u{0}son@example.test"),
        json!("per\u{9b}son@example.test"),
        json!(7),
        json!({}),
        json!(["person@example.test"]),
        json!(null),
    ] {
        assert!(claude(json!({"email": bad}), true).email.is_none(), "{bad}");
    }
    assert!(claude(json!({}), true).email.is_none());
}
