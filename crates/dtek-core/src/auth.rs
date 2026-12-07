use std::collections::{BTreeMap, HashSet};
use std::fmt;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use rand::RngCore;
use serde::de::{self, Deserializer, MapAccess, SeqAccess, Visitor};
use serde::Deserialize;
use sha2::Sha256;
use subtle::ConstantTimeEq;

use crate::error::CoreError;
use crate::time::DOTNET_MAX_UNIX_SECONDS;

type HmacSha256 = Hmac<Sha256>;

const LAUNCH_DOMAIN: &[u8] = b"DTEK.TelegramAddressWebApp.Launch.v1";
const WEB_APP_DATA_DOMAIN: &[u8] = b"WebAppData";
const MAX_SAFE_JS_USER_ID: i64 = 1_i64 << 52;

/// Verified Telegram WebApp launch-token identity (`Shared/TelegramWebAppLaunchToken.cs`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelegramWebAppLaunchIdentity {
    pub user_id: i64,
    pub scope: String,
    pub subscription_id: String,
    pub expires_at_utc: DateTime<Utc>,
    pub launch_id: String,
}

/// Verified Telegram `initData` identity (`TelegramWebAppInitDataValidator.cs`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelegramWebAppIdentity {
    pub user_id: i64,
    pub authenticated_at_utc: DateTime<Utc>,
}

/// Configuration subset required to validate Telegram WebApp `initData`.
#[derive(Clone)]
pub struct InitDataValidationConfig {
    pub init_data_secret: [u8; 32],
    pub max_age_seconds: i64,
    pub future_skew_seconds: i64,
}

impl fmt::Debug for InitDataValidationConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InitDataValidationConfig")
            .field("init_data_secret", &"[REDACTED]")
            .field("max_age_seconds", &self.max_age_seconds)
            .field("future_skew_seconds", &self.future_skew_seconds)
            .finish()
    }
}

/// Compact HMAC-SHA256 capability token (`v1.<b64url>.<sig>`) matching `Shared/TelegramWebAppLaunchToken.cs`.
pub struct TelegramWebAppLaunchToken;

impl TelegramWebAppLaunchToken {
    pub const CATALOG_SCOPE: &'static str = "catalog";
    pub const SUBSCRIPTION_SCOPE: &'static str = "subscription";
    pub const LIFETIME_SECONDS: i64 = 15 * 60;
    pub const MAX_TOKEN_LENGTH: usize = 2048;

    /// Issues a signed launch token for `user_id` and optional `subscription_id`.
    pub fn issue(
        bot_token: &str,
        user_id: i64,
        subscription_id: Option<&str>,
        now_utc: DateTime<Utc>,
        launch_id: Option<&str>,
    ) -> Result<String, CoreError> {
        if bot_token.trim().is_empty() {
            return Err(CoreError::InvalidLaunchTokenArgument(
                "bot_token must not be blank",
            ));
        }
        if user_id <= 0 || user_id >= MAX_SAFE_JS_USER_ID {
            return Err(CoreError::InvalidLaunchTokenArgument(
                "user_id out of valid range",
            ));
        }

        let normalized_id = subscription_id.unwrap_or("");
        if normalized_id.len() > 256
            || normalized_id.chars().any(char::is_control)
            || normalized_id != normalized_id.trim()
        {
            return Err(CoreError::InvalidLaunchTokenArgument(
                "Invalid subscription identifier.",
            ));
        }

        let nonce = match launch_id {
            Some(existing) => existing.to_string(),
            None => Self::new_launch_id(),
        };
        let Some(nonce_bytes) = Self::try_decode(&nonce) else {
            return Err(CoreError::InvalidLaunchTokenArgument(
                "Invalid launch identifier.",
            ));
        };
        if nonce_bytes.len() != 16 {
            return Err(CoreError::InvalidLaunchTokenArgument(
                "Invalid launch identifier.",
            ));
        }

        let issued_at = now_utc.timestamp();
        let expires_at = issued_at
            .checked_add(Self::LIFETIME_SECONDS)
            .ok_or(CoreError::InvalidLaunchTokenArgument("timestamp overflow"))?;

        #[derive(serde::Serialize)]
        struct Payload<'a> {
            u: i64,
            s: &'a str,
            b: &'a str,
            iat: i64,
            exp: i64,
            n: &'a str,
        }

        let payload_obj = Payload {
            u: user_id,
            s: if normalized_id.is_empty() {
                Self::CATALOG_SCOPE
            } else {
                Self::SUBSCRIPTION_SCOPE
            },
            b: normalized_id,
            iat: issued_at,
            exp: expires_at,
            n: &nonce,
        };

        let payload_bytes = serde_json::to_vec(&payload_obj)
            .map_err(|_| CoreError::Crypto("launch payload serialization failed"))?;
        let encoded_payload = Self::encode(&payload_bytes);
        let signing_key = Self::derive_signing_key(bot_token)?;
        let signing_input = format!("v1.{encoded_payload}");
        let signature = hmac_sha256(&signing_key, signing_input.as_bytes())?;
        Ok(format!("{signing_input}.{}", Self::encode(&signature)))
    }

    /// Derives the 32-byte launch signing key: `HMAC-SHA256(key: "DTEK.TelegramAddressWebApp.Launch.v1", msg: botToken)`.
    pub fn derive_signing_key(bot_token: &str) -> Result<[u8; 32], CoreError> {
        if bot_token.trim().is_empty() {
            return Err(CoreError::InvalidLaunchTokenArgument(
                "bot_token must not be blank",
            ));
        }
        hmac_sha256(LAUNCH_DOMAIN, bot_token.as_bytes())
    }

    /// Derives Telegram's 32-byte `initData` secret: `HMAC-SHA256(key: "WebAppData", msg: botToken)`.
    pub fn derive_init_data_secret(bot_token: &str) -> Result<[u8; 32], CoreError> {
        if bot_token.trim().is_empty() {
            return Err(CoreError::InvalidLaunchTokenArgument(
                "bot_token must not be blank",
            ));
        }
        hmac_sha256(WEB_APP_DATA_DOMAIN, bot_token.as_bytes())
    }

    /// Validates a launch token using the bot token.
    pub fn try_validate(
        token: Option<&str>,
        bot_token: &str,
        now_utc: DateTime<Utc>,
    ) -> Option<TelegramWebAppLaunchIdentity> {
        if bot_token.trim().is_empty() {
            return None;
        }
        let key = Self::derive_signing_key(bot_token).ok()?;
        Self::try_validate_with_key(token, &key, now_utc)
    }

    /// Validates a launch token using a pre-derived 32-byte signing key with constant-time MAC verification.
    pub fn try_validate_with_key(
        token: Option<&str>,
        signing_key: &[u8],
        now_utc: DateTime<Utc>,
    ) -> Option<TelegramWebAppLaunchIdentity> {
        let token = token?;
        if token.is_empty() || token.len() > Self::MAX_TOKEN_LENGTH || signing_key.len() != 32 {
            return None;
        }

        let mut parts = token.split('.');
        let version = parts.next()?;
        let payload_b64 = parts.next()?;
        let sig_b64 = parts.next()?;
        if parts.next().is_some() || version != "v1" {
            return None;
        }

        let payload_bytes = Self::try_decode(payload_b64)?;
        let signature = Self::try_decode(sig_b64)?;
        if signature.len() != 32 {
            return None;
        }

        let signing_input = format!("v1.{payload_b64}");
        let expected_sig = hmac_sha256(signing_key, signing_input.as_bytes()).ok()?;
        if !bool::from(expected_sig.ct_eq(signature.as_slice())) {
            return None;
        }

        let payload = parse_launch_payload_strict(&payload_bytes)?;
        let unix_now = now_utc.timestamp();
        if payload.user_id <= 0
            || payload.user_id >= MAX_SAFE_JS_USER_ID
            || payload.issued_at < 0
            || payload.issued_at > unix_now.saturating_add(30)
            || payload.expires_at <= unix_now
            || payload.expires_at < payload.issued_at
            || payload.expires_at.saturating_sub(payload.issued_at) > Self::LIFETIME_SECONDS
            || payload.expires_at > DOTNET_MAX_UNIX_SECONDS
            || payload.subscription_id.len() > 256
            || payload.subscription_id != payload.subscription_id.trim()
            || payload.subscription_id.chars().any(char::is_control)
        {
            return None;
        }

        let nonce_bytes = Self::try_decode(&payload.nonce)?;
        if nonce_bytes.len() != 16 {
            return None;
        }

        let scope_ok = (payload.scope == Self::CATALOG_SCOPE && payload.subscription_id.is_empty())
            || (payload.scope == Self::SUBSCRIPTION_SCOPE && !payload.subscription_id.is_empty());
        if !scope_ok {
            return None;
        }

        let expires_at_utc = DateTime::<Utc>::from_timestamp(payload.expires_at, 0)?;

        Some(TelegramWebAppLaunchIdentity {
            user_id: payload.user_id,
            scope: payload.scope,
            subscription_id: payload.subscription_id,
            expires_at_utc,
            launch_id: payload.nonce,
        })
    }

    /// Generates a cryptographically random 16-byte base64url launch identifier.
    pub fn new_launch_id() -> String {
        let mut bytes = [0u8; 16];
        rand::rngs::OsRng.fill_bytes(&mut bytes);
        Self::encode(&bytes)
    }

    /// Base64url without padding.
    pub fn encode(value: &[u8]) -> String {
        URL_SAFE_NO_PAD.encode(value)
    }

    /// Strict canonical unpadded base64url decoder rejecting invalid chars, padding,
    /// and non-canonical trailing bits (`encode(decoded) == value`).
    pub fn try_decode(value: &str) -> Option<Vec<u8>> {
        if value.is_empty()
            || value.len() % 4 == 1
            || !value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return None;
        }
        let decoded = URL_SAFE_NO_PAD.decode(value.as_bytes()).ok()?;
        if Self::encode(&decoded) != value {
            return None;
        }
        Some(decoded)
    }
}

struct LaunchPayload {
    user_id: i64,
    scope: String,
    subscription_id: String,
    issued_at: i64,
    expires_at: i64,
    nonce: String,
}

fn parse_launch_payload_strict(bytes: &[u8]) -> Option<LaunchPayload> {
    struct StrictPayloadVisitor;

    impl<'de> Visitor<'de> for StrictPayloadVisitor {
        type Value = LaunchPayload;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("strict 6-key launch token payload object")
        }

        fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
        where
            A: MapAccess<'de>,
        {
            let mut u: Option<i64> = None;
            let mut s: Option<String> = None;
            let mut b: Option<String> = None;
            let mut iat: Option<i64> = None;
            let mut exp: Option<i64> = None;
            let mut n: Option<String> = None;

            while let Some(key) = map.next_key::<String>()? {
                match key.as_str() {
                    "u" => {
                        if u.is_some() {
                            return Err(de::Error::duplicate_field("u"));
                        }
                        u = Some(map.next_value::<i64>()?);
                    }
                    "s" => {
                        if s.is_some() {
                            return Err(de::Error::duplicate_field("s"));
                        }
                        s = Some(map.next_value::<String>()?);
                    }
                    "b" => {
                        if b.is_some() {
                            return Err(de::Error::duplicate_field("b"));
                        }
                        b = Some(map.next_value::<String>()?);
                    }
                    "iat" => {
                        if iat.is_some() {
                            return Err(de::Error::duplicate_field("iat"));
                        }
                        iat = Some(map.next_value::<i64>()?);
                    }
                    "exp" => {
                        if exp.is_some() {
                            return Err(de::Error::duplicate_field("exp"));
                        }
                        exp = Some(map.next_value::<i64>()?);
                    }
                    "n" => {
                        if n.is_some() {
                            return Err(de::Error::duplicate_field("n"));
                        }
                        n = Some(map.next_value::<String>()?);
                    }
                    _ => {
                        return Err(de::Error::custom("unexpected field"));
                    }
                }
            }

            Ok(LaunchPayload {
                user_id: u.ok_or_else(|| de::Error::missing_field("u"))?,
                scope: s.ok_or_else(|| de::Error::missing_field("s"))?,
                subscription_id: b.ok_or_else(|| de::Error::missing_field("b"))?,
                issued_at: iat.ok_or_else(|| de::Error::missing_field("iat"))?,
                expires_at: exp.ok_or_else(|| de::Error::missing_field("exp"))?,
                nonce: n.ok_or_else(|| de::Error::missing_field("n"))?,
            })
        }
    }

    let mut de = serde_json::Deserializer::from_slice(bytes);
    let payload = de.deserialize_map(StrictPayloadVisitor).ok()?;
    de.end().ok()?;
    Some(payload)
}

/// Validates raw Telegram Mini App `initData` matching `TelegramWebAppInitDataValidator.cs`.
pub struct TelegramWebAppInitDataValidator;

impl TelegramWebAppInitDataValidator {
    pub const MAX_INIT_DATA_BYTES: usize = 8192;

    /// Verifies `init_data` against `config` at timestamp `now_utc`.
    pub fn try_validate(
        init_data: Option<&str>,
        config: &InitDataValidationConfig,
        now_utc: DateTime<Utc>,
    ) -> Option<TelegramWebAppIdentity> {
        let init_data = init_data?;
        if !(1..=86400).contains(&config.max_age_seconds)
            || !(0..=300).contains(&config.future_skew_seconds)
            || init_data.is_empty()
            || init_data.len() > Self::MAX_INIT_DATA_BYTES
        {
            return None;
        }

        let mut fields = parse_init_data_fields(init_data)?;
        let received_hash = fields.remove("hash")?;
        if received_hash.len() != 64 || !received_hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let received_bytes = hex::decode(&received_hash).ok()?;
        if received_bytes.len() != 32 {
            return None;
        }

        // BTreeMap iterates in strict ordinal key order.
        let mut check_string = String::new();
        for (idx, (k, v)) in fields.iter().enumerate() {
            if idx > 0 {
                check_string.push('\n');
            }
            check_string.push_str(k);
            check_string.push('=');
            check_string.push_str(v);
        }

        let expected_hash = hmac_sha256(&config.init_data_secret, check_string.as_bytes()).ok()?;
        if !bool::from(expected_hash.ct_eq(received_bytes.as_slice())) {
            return None;
        }

        let date_text = fields.get("auth_date")?;
        if !(1..=12).contains(&date_text.len()) || !date_text.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let unix_time: i64 = date_text.parse().ok()?;
        if unix_time > DOTNET_MAX_UNIX_SECONDS {
            return None;
        }

        let now_secs = now_utc.timestamp();
        let age = now_secs.checked_sub(unix_time)?;
        if age > config.max_age_seconds || age < -config.future_skew_seconds {
            return None;
        }

        let user_json = fields.get("user")?;
        let user_id = parse_init_data_user_id_strict(user_json)?;
        if user_id <= 0 || user_id >= MAX_SAFE_JS_USER_ID {
            return None;
        }

        let authenticated_at_utc = DateTime::<Utc>::from_timestamp(unix_time, 0)?;
        Some(TelegramWebAppIdentity {
            user_id,
            authenticated_at_utc,
        })
    }
}

fn parse_init_data_fields(init_data: &str) -> Option<BTreeMap<String, String>> {
    let mut fields = BTreeMap::new();
    let pairs: Vec<&str> = init_data.split('&').collect();
    if !(3..=32).contains(&pairs.len()) {
        return None;
    }

    for pair in pairs {
        let eq = pair.find('=')?;
        if eq == 0 {
            return None;
        }
        let key = strict_ascii_percent_decode(&pair[..eq])?;
        let value = strict_ascii_percent_decode(&pair[eq + 1..])?;
        if key.is_empty()
            || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            || value.chars().any(|c| (c as u32) < 32 || c == '\x7f')
            || fields.contains_key(&key)
        {
            return None;
        }
        fields.insert(key, value);
    }

    Some(fields)
}

fn strict_ascii_percent_decode(encoded: &str) -> Option<String> {
    let raw = encoded.as_bytes();
    let mut bytes = Vec::with_capacity(raw.len());
    let mut i = 0usize;
    while i < raw.len() {
        let b = raw[i];
        if b == b'%' {
            if i + 2 >= raw.len() {
                return None;
            }
            let hi = hex_nibble(raw[i + 1])?;
            let lo = hex_nibble(raw[i + 2])?;
            bytes.push((hi << 4) | lo);
            i += 3;
        } else if b > 127 {
            // Telegram initData must be a URL-encoded ASCII query string.
            return None;
        } else {
            bytes.push(if b == b'+' { b' ' } else { b });
            i += 1;
        }
    }
    String::from_utf8(bytes).ok()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Parses Telegram `user` JSON enforcing:
/// - root is a JSON object
/// - no duplicate top-level keys (matching C# `TelegramWebAppInitDataValidator.cs:80-87`)
/// - nesting depth <= 16
/// - `"id"` is an exact `i64` integer
fn parse_init_data_user_id_strict(user_json: &str) -> Option<i64> {
    struct DepthLimitedIgnored {
        remaining_depth: usize,
    }

    impl<'de> de::DeserializeSeed<'de> for DepthLimitedIgnored {
        type Value = ();

        fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
        where
            D: Deserializer<'de>,
        {
            deserializer.deserialize_any(self)
        }
    }

    impl<'de> Visitor<'de> for DepthLimitedIgnored {
        type Value = ();

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("any JSON value within depth limit")
        }

        fn visit_bool<E>(self, _: bool) -> Result<(), E> {
            Ok(())
        }
        fn visit_i64<E>(self, _: i64) -> Result<(), E> {
            Ok(())
        }
        fn visit_u64<E>(self, _: u64) -> Result<(), E> {
            Ok(())
        }
        fn visit_f64<E>(self, _: f64) -> Result<(), E> {
            Ok(())
        }
        fn visit_str<E>(self, _: &str) -> Result<(), E> {
            Ok(())
        }
        fn visit_unit<E>(self) -> Result<(), E> {
            Ok(())
        }
        fn visit_none<E>(self) -> Result<(), E> {
            Ok(())
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<(), A::Error>
        where
            A: SeqAccess<'de>,
        {
            if self.remaining_depth == 0 {
                return Err(de::Error::custom("max depth exceeded"));
            }
            while seq
                .next_element_seed(DepthLimitedIgnored {
                    remaining_depth: self.remaining_depth - 1,
                })?
                .is_some()
            {}
            Ok(())
        }

        fn visit_map<A>(self, mut map: A) -> Result<(), A::Error>
        where
            A: MapAccess<'de>,
        {
            if self.remaining_depth == 0 {
                return Err(de::Error::custom("max depth exceeded"));
            }
            while map
                .next_entry_seed(
                    std::marker::PhantomData::<String>,
                    DepthLimitedIgnored {
                        remaining_depth: self.remaining_depth - 1,
                    },
                )?
                .is_some()
            {}
            Ok(())
        }
    }

    struct ExactI64(i64);

    impl<'de> Deserialize<'de> for ExactI64 {
        fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
        where
            D: Deserializer<'de>,
        {
            struct V;
            impl<'de> Visitor<'de> for V {
                type Value = ExactI64;
                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("exact 64-bit integer")
                }
                fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
                    Ok(ExactI64(v))
                }
                fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E>
                where
                    E: de::Error,
                {
                    i64::try_from(v)
                        .map(ExactI64)
                        .map_err(|_| de::Error::custom("integer overflow"))
                }
            }
            deserializer.deserialize_any(V)
        }
    }

    struct UserRootVisitor;

    impl<'de> Visitor<'de> for UserRootVisitor {
        type Value = i64;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("Telegram user JSON object")
        }

        fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
        where
            A: MapAccess<'de>,
        {
            let mut seen = HashSet::new();
            let mut user_id: Option<i64> = None;

            while let Some(key) = map.next_key::<String>()? {
                if !seen.insert(key.clone()) {
                    return Err(de::Error::custom("duplicate key"));
                }
                if key == "id" {
                    let parsed = map.next_value::<ExactI64>()?;
                    user_id = Some(parsed.0);
                } else {
                    map.next_value_seed(DepthLimitedIgnored {
                        remaining_depth: 15,
                    })?;
                }
            }

            user_id.ok_or_else(|| de::Error::missing_field("id"))
        }
    }

    let mut de = serde_json::Deserializer::from_str(user_json);
    let id = de.deserialize_map(UserRootVisitor).ok()?;
    de.end().ok()?;
    Some(id)
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Result<[u8; 32], CoreError> {
    let mut mac =
        HmacSha256::new_from_slice(key).map_err(|_| CoreError::Crypto("hmac initialization"))?;
    mac.update(data);
    let result = mac.finalize().into_bytes();
    let mut out = [0u8; 32];
    out.copy_from_slice(&result);
    Ok(out)
}
