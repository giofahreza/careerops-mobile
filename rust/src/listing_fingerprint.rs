use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const KEY_PREFIX: &str = "listing_v1_";
static PROVIDER_SLUG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z][a-z0-9_-]*$").expect("valid provider slug regex"));

/// Compute the v1 key only from the provider's complete authoritative identity.
/// URL and display fields intentionally do not participate in this function.
pub(crate) fn listing_key_from_value(identity: &Value) -> Option<String> {
    let fields = identity.as_object()?;
    if fields.len() != 3 {
        return None;
    }
    let provider = valid_field(fields.get("ats_provider")?.as_str()?)?;
    if !PROVIDER_SLUG.is_match(provider) {
        return None;
    }
    let board = valid_field(fields.get("board_slug")?.as_str()?)?;
    let posting = valid_field(fields.get("posting_id")?.as_str()?)?;
    let payload =
        serde_json::to_vec(&json!(["listing-fingerprint", 1, provider, board, posting])).ok()?;
    let digest = Sha256::digest(payload);
    Some(format!("{KEY_PREFIX}{digest:x}"))
}

pub(crate) fn is_valid_listing_key(key: &str) -> bool {
    let Some(hex) = key.strip_prefix(KEY_PREFIX) else {
        return false;
    };
    hex.len() == 64
        && hex
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn valid_field(value: &str) -> Option<&str> {
    (!value.trim().is_empty()
        && value.trim() == value
        && !value.bytes().any(|byte| byte.is_ascii_control()))
    .then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ac_389_listing_key_matches_versioned_json_sha256_contract() {
        assert_eq!(
            listing_key_from_value(&json!({
                "ats_provider": "greenhouse",
                "board_slug": "example",
                "posting_id": "12345",
            })),
            Some(
                "listing_v1_a8b20889013d5069bc5173d8f948309aef3a2bf1946e7190f628ea053271ecc6"
                    .into()
            )
        );
        let strong = json!({
            "ats_provider": "greenhouse",
            "board_slug": "example",
            "posting_id": "12345",
        });
        for different in [
            json!({"ats_provider": "lever", "board_slug": "example", "posting_id": "12345"}),
            json!({"ats_provider": "greenhouse", "board_slug": "other", "posting_id": "12345"}),
            json!({"ats_provider": "greenhouse", "board_slug": "example", "posting_id": "12346"}),
        ] {
            assert_ne!(
                listing_key_from_value(&strong),
                listing_key_from_value(&different)
            );
        }
        for invalid in [
            json!({"ats_provider": "greenhouse", "board_slug": "example"}),
            json!({"ats_provider": "greenhouse", "board_slug": "example", "posting_id": "12345", "url": "https://example.test/12345"}),
            json!({"ats_provider": "Greenhouse", "board_slug": "example", "posting_id": "12345"}),
            json!({"ats_provider": "greenhouse", "board_slug": " example", "posting_id": "12345"}),
            json!({"ats_provider": "greenhouse", "board_slug": "example", "posting_id": "  "}),
            json!({"ats_provider": "greenhouse", "board_slug": "example", "posting_id": "123\n45"}),
            json!({"ats_provider": "greenhouse", "board_slug": "example", "posting_id": 12345}),
        ] {
            assert_eq!(listing_key_from_value(&invalid), None, "{invalid}");
        }
        assert!(is_valid_listing_key(
            "listing_v1_a8b20889013d5069bc5173d8f948309aef3a2bf1946e7190f628ea053271ecc6"
        ));
        assert!(!is_valid_listing_key("listing_v2_a8b20889013d5069"));
        assert!(!is_valid_listing_key("listing_v1_ABC"));
    }
}
