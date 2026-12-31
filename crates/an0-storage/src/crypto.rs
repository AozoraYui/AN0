use std::sync::LazyLock;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rand::RngCore;
use regex::Regex;
use scrypt::{Params, scrypt};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

pub const INVITE_CODE_ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
pub const DUMMY_SALT: &[u8] = b"ai-plugin-mobile-account-dummy-salt";

static USERNAME_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^[a-z0-9_.-]{3,32}$").unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static QQ_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\d{5,12}$").unwrap_or_else(|e| unreachable!("valid regex: {e}")));

static SECRET_43_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[A-Za-z0-9_-]{43}$").unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static BEARER_43_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^Bearer [A-Za-z0-9_-]{43}$").unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static HEX_64_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[a-f0-9]{64}$").unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasswordKdf {
    ScryptV1,
    ScryptV2,
}

impl PasswordKdf {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "scrypt-v1" => Some(Self::ScryptV1),
            "scrypt-v2" => Some(Self::ScryptV2),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ScryptV1 => "scrypt-v1",
            Self::ScryptV2 => "scrypt-v2",
        }
    }

    pub fn params(self) -> Params {
        let p = match self {
            Self::ScryptV1 => 1,
            Self::ScryptV2 => 5,
        };
        Params::new(14, 8, p, 64).unwrap_or_else(|e| unreachable!("valid scrypt params: {e}"))
    }
}

pub fn validate_username(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if USERNAME_RE.is_match(trimmed) {
        Some(trimmed.to_ascii_lowercase())
    } else {
        None
    }
}

pub fn validate_password(raw: &str) -> bool {
    let char_len = raw.chars().count();
    (10..=128).contains(&char_len) && raw.len() <= 512
}

pub fn validate_qq(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if QQ_RE.is_match(trimmed) {
        Some(trimmed.to_string())
    } else {
        None
    }
}

pub fn is_mobile_secret(raw: &str) -> bool {
    SECRET_43_RE.is_match(raw)
}

/// Raw unsalted SHA-256 hex digest matching `mobile_ws_security.js:digestMobileSecret`.
pub fn digest_mobile_secret(value: &str) -> String {
    hex::encode(Sha256::digest(value.as_bytes()))
}

/// Strict constant-time comparison for `Authorization: Bearer <43-char>`.
pub fn matches_mobile_access_key(auth_header: &str, expected_token_hash_hex: &str) -> bool {
    if !BEARER_43_RE.is_match(auth_header) || !HEX_64_RE.is_match(expected_token_hash_hex) {
        return false;
    }
    let Ok(expected) = hex::decode(expected_token_hash_hex) else {
        return false;
    };
    let actual = Sha256::digest(&auth_header.as_bytes()[7..]);
    actual.len() == expected.len() && bool::from(actual.as_slice().ct_eq(&expected))
}

pub fn constant_time_hex_eq(a_hex: &str, b_hex: &str) -> bool {
    let (Ok(a), Ok(b)) = (hex::decode(a_hex), hex::decode(b_hex)) else {
        return false;
    };
    a.len() == b.len() && bool::from(a.ct_eq(&b))
}

pub fn generate_base64url_secret(num_bytes: usize) -> String {
    let mut buf = vec![0u8; num_bytes];
    rand::rng().fill_bytes(&mut buf);
    URL_SAFE_NO_PAD.encode(&buf)
}

pub fn generate_hex_bytes(num_bytes: usize) -> String {
    let mut buf = vec![0u8; num_bytes];
    rand::rng().fill_bytes(&mut buf);
    hex::encode(&buf)
}

pub fn generate_invite_code() -> String {
    let mut bytes = [0u8; 12];
    rand::rng().fill_bytes(&mut bytes);
    let chars: String = bytes
        .iter()
        .map(|b| INVITE_CODE_ALPHABET[(b & 31) as usize] as char)
        .collect();
    format!("AN0-{}-{}-{}", &chars[0..4], &chars[4..8], &chars[8..12])
}

pub fn normalize_invite_code(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .trim()
        .to_ascii_uppercase()
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .collect();
    let body = if cleaned.len() == 15 && cleaned.starts_with("AN0") {
        &cleaned[3..]
    } else if cleaned.len() == 12 {
        cleaned.as_str()
    } else {
        return None;
    };
    if !body.bytes().all(|b| INVITE_CODE_ALPHABET.contains(&b)) {
        return None;
    }
    Some(format!("AN0-{}-{}-{}", &body[0..4], &body[4..8], &body[8..12]))
}

pub fn invite_code_hint(code: &str) -> String {
    if code.len() >= 8 {
        format!("{}-****-****", &code[..8])
    } else {
        "AN0-****-****-****".to_string()
    }
}

pub fn access_token_hint(token: &str) -> String {
    let chars: Vec<char> = token.chars().collect();
    if chars.len() >= 10 {
        let head: String = chars[..6].iter().collect();
        let tail: String = chars[chars.len() - 4..].iter().collect();
        format!("{head}…{tail}")
    } else {
        "****".to_string()
    }
}

pub fn generate_qq_bind_challenge_code() -> String {
    let mut bytes = [0u8; 8];
    rand::rng().fill_bytes(&mut bytes);
    let chars: String = bytes
        .iter()
        .map(|b| INVITE_CODE_ALPHABET[(b & 31) as usize] as char)
        .collect();
    format!("{}-{}", &chars[0..4], &chars[4..8])
}

pub fn normalize_qq_bind_challenge_code(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .trim()
        .to_ascii_uppercase()
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .collect();
    if cleaned.len() != 8 || !cleaned.bytes().all(|b| INVITE_CODE_ALPHABET.contains(&b)) {
        return None;
    }
    Some(format!("{}-{}", &cleaned[0..4], &cleaned[4..8]))
}

/// Derives a 64-byte scrypt hash using raw decoded salt bytes, returning `(salt_hex, hash_hex)`.
pub fn hash_password(password: &str, kdf: PasswordKdf) -> (String, String) {
    let mut salt = [0u8; 16];
    rand::rng().fill_bytes(&mut salt);
    let mut dk = [0u8; 64];
    scrypt(password.as_bytes(), &salt, &kdf.params(), &mut dk)
        .unwrap_or_else(|e| unreachable!("valid scrypt params: {e}"));
    (hex::encode(salt), hex::encode(dk))
}

/// Constant-time password verification compatible with both `scrypt-v1` and `scrypt-v2`.
/// Always executes scrypt even when the account does not exist or password format is invalid.
pub fn verify_password_constant_time(
    stored: Option<(&str, &str, PasswordKdf)>,
    candidate_password: &str,
) -> bool {
    let valid_pw = validate_password(candidate_password);
    let pw_bytes = if valid_pw { candidate_password.as_bytes() } else { b"" };

    let (salt_bytes, expected_bytes, kdf, row_valid) = match stored {
        Some((salt_hex, hash_hex, kdf)) => match (hex::decode(salt_hex), hex::decode(hash_hex)) {
            (Ok(s), Ok(h)) if h.len() == 64 => (s, h, kdf, true),
            _ => (DUMMY_SALT.to_vec(), vec![0u8; 64], PasswordKdf::ScryptV2, false),
        },
        None => (DUMMY_SALT.to_vec(), vec![0u8; 64], PasswordKdf::ScryptV2, false),
    };

    let mut actual = [0u8; 64];
    if scrypt(pw_bytes, &salt_bytes, &kdf.params(), &mut actual).is_err() {
        return false;
    }
    let eq = bool::from(actual.ct_eq(&expected_bytes));
    eq && valid_pw && row_valid
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn hashes_and_verifies_scrypt_v1_and_v2_and_bearer_keys() {
        let (s2, h2) = hash_password("super-secret-password", PasswordKdf::ScryptV2);
        assert_eq!(s2.len(), 32);
        assert_eq!(h2.len(), 128);
        assert!(verify_password_constant_time(
            Some((&s2, &h2, PasswordKdf::ScryptV2)),
            "super-secret-password"
        ));
        assert!(!verify_password_constant_time(
            Some((&s2, &h2, PasswordKdf::ScryptV2)),
            "wrong-password-123"
        ));
        assert!(!verify_password_constant_time(None, "super-secret-password"));

        let (s1, h1) = hash_password("legacy-pass-1234", PasswordKdf::ScryptV1);
        assert!(verify_password_constant_time(
            Some((&s1, &h1, PasswordKdf::ScryptV1)),
            "legacy-pass-1234"
        ));

        let secret = generate_base64url_secret(32);
        assert!(is_mobile_secret(&secret));
        let digest = digest_mobile_secret(&secret);
        assert!(matches_mobile_access_key(&format!("Bearer {secret}"), &digest));
        assert!(!matches_mobile_access_key(&format!("bearer {secret}"), &digest));
        assert!(!matches_mobile_access_key(&secret, &digest));
    }

    #[test]
    fn normalizes_invite_and_bind_challenge_codes() {
        let inv = generate_invite_code();
        let stripped = inv.replace('-', "").to_ascii_lowercase();
        assert_eq!(normalize_invite_code(&stripped).as_deref(), Some(inv.as_str()));
        assert_eq!(normalize_invite_code(&stripped[3..]).as_deref(), Some(inv.as_str()));

        let bind = generate_qq_bind_challenge_code();
        assert_eq!(
            normalize_qq_bind_challenge_code(&bind.replace('-', " ").to_ascii_lowercase()).as_deref(),
            Some(bind.as_str())
        );
    }
}
