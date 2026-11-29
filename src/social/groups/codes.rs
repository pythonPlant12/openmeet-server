//! Group codes: the 22-character Base62 code a new group gets from its ID, and the lookup form of a code
//! someone typed, which also accepts the older word codes.

use uuid::Uuid;

/// The group's code: the exact Base62 value of its UUID, left-padded to 22 characters.
pub(super) fn group_code_from_uuid(uuid: Uuid) -> String {
    const ALPHABET: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    const LENGTH: usize = 22;
    let mut remaining = *uuid.as_bytes();
    let mut code = [b'0'; LENGTH];

    for character in code.iter_mut().rev() {
        let mut remainder = 0u16;
        for byte in &mut remaining {
            let value = remainder * 256 + u16::from(*byte);
            *byte = (value / 62) as u8;
            remainder = value % 62;
        }
        *character = ALPHABET[remainder as usize];
    }

    String::from_utf8(code.to_vec()).expect("Base62 alphabet is valid UTF-8")
}

/// The code to look up, or `None` when it can be neither a current nor a legacy group code.
pub(super) fn normalize_group_code(code: &str) -> Option<String> {
    let code = code.trim();
    if code.len() == 22 && code.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        return Some(code.to_string());
    }

    let legacy_code = code.to_ascii_lowercase();
    (legacy_code.len() <= 80
        && legacy_code
            .split('-')
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_alphanumeric())))
    .then_some(legacy_code)
}

#[cfg(test)]
mod tests {
    use super::{group_code_from_uuid, normalize_group_code};
    use uuid::Uuid;

    #[test]
    fn generates_22_character_base62_group_ids() {
        let code = group_code_from_uuid(Uuid::new_v4());

        assert_eq!(code.len(), 22);
        assert!(code.bytes().all(|byte| byte.is_ascii_alphanumeric()));
    }

    #[test]
    fn encodes_every_uuid_bit_into_the_group_id() {
        let first = Uuid::parse_str("20000000-0000-4000-8000-000000000001").unwrap();
        let second = Uuid::parse_str("20000000-0000-4000-8000-000000000002").unwrap();

        assert_ne!(group_code_from_uuid(first), group_code_from_uuid(second));
    }

    #[test]
    fn group_ids_are_the_exact_base62_value_of_the_uuid() {
        // Exact 128-bit arithmetic is the reference the database function must also match.
        const ALPHABET: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
        for uuid in [
            Uuid::nil(),
            Uuid::max(),
            Uuid::parse_str("418874e5-a2f5-4b14-a177-2353e0e9061d").unwrap(),
        ] {
            let mut value = uuid.as_u128();
            let mut expected = [b'0'; 22];
            for character in expected.iter_mut().rev() {
                *character = ALPHABET[(value % 62) as usize];
                value /= 62;
            }
            assert_eq!(group_code_from_uuid(uuid).as_bytes(), expected);
        }
        assert_eq!(
            group_code_from_uuid(Uuid::parse_str("418874e5-a2f5-4b14-a177-2353e0e9061d").unwrap()),
            "1zerRwRYnyht7gsK8shFaX"
        );
    }

    #[test]
    fn normalizes_group_codes_for_lookup() {
        assert_eq!(
            normalize_group_code("  2aIFX0J6L4w7Y9KzQp8VrN  "),
            Some("2aIFX0J6L4w7Y9KzQp8VrN".to_string())
        );
        assert_eq!(
            normalize_group_code("  Calm-Harbor-123ABC  "),
            Some("calm-harbor-123abc".to_string())
        );
        assert_eq!(normalize_group_code("  "), None);
        assert_eq!(normalize_group_code(&"a".repeat(81)), None);
        assert_eq!(normalize_group_code("2aIFX0J6L4w7Y9KzQp8Vr-"), None);
    }
}
