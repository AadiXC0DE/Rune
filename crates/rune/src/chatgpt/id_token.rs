//! Checking who signed in.
//!
//! The ID token is the only part of an answer that says for whom it was made,
//! so nothing is kept before it was checked in full: the signature by a key the
//! issuer publishes, the issuer, the audience, the expiry and the nonce.

use ring::signature::{RSA_PKCS1_2048_8192_SHA256, RsaPublicKeyComponents};
use rune_core::error::{ErrorCode, Result, RuneError};
use serde::Deserialize;
use serde_json::Value;

/// How far this computer's clock may be off.
const LEEWAY_SECONDS: u64 = 5;

/// What a checked token says.
#[derive(Deserialize)]
pub struct Claims {
    iss: String,
    /// The account, which stays the same however often it signs in.
    pub sub: String,
    aud: Value,
    exp: u64,
    nonce: String,
    /// To name the account to the user. Not proof of anything.
    pub email: Option<String>,
}

/// What a token has to agree with.
pub struct Expected<'a> {
    pub issuer: &'a str,
    pub client_id: &'a str,
    pub nonce: &'a str,
    /// Seconds since 1970.
    pub now: u64,
}

/// Checks a token against the issuer's published `keys` and returns what it
/// says. The error names the check that failed and nothing of the token.
pub fn verify(token: &str, keys: &Value, expected: &Expected<'_>) -> Result<Claims> {
    let mut parts = token.split('.');
    let (Some(header), Some(payload), Some(signature), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(refused("it is not a signed token"));
    };
    let head: Value = json(header)?;
    let text = |value: &Value, name: &str| -> Option<String> {
        value.get(name).and_then(Value::as_str).map(str::to_owned)
    };
    // One algorithm, whatever the token asks for.
    if text(&head, "alg").as_deref() != Some("RS256") {
        return Err(refused("it is signed in an unexpected way"));
    }
    let key_id = text(&head, "kid").filter(|id| !id.is_empty());
    let mut named = keys
        .get("keys")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|key| key_id.is_some() && text(key, "kid") == key_id);
    let (Some(key), None) = (named.next(), named.next()) else {
        return Err(refused("it is signed with an unknown key"));
    };
    let fits = |name: &str, wanted: &str, required: bool| {
        text(key, name).map_or(!required, |found| found == wanted)
    };
    if !fits("kty", "RSA", true) || !fits("alg", "RS256", false) || !fits("use", "sig", false) {
        return Err(refused("the key it is signed with is for something else"));
    }
    let part = |name: &str| text(key, name).as_deref().and_then(decode);
    let (Some(n), Some(e), Some(signature)) = (part("n"), part("e"), decode(signature)) else {
        return Err(refused("the key it is signed with cannot be read"));
    };
    let signed = token
        .get(..header.len().saturating_add(1).saturating_add(payload.len()))
        .unwrap_or_default();
    RsaPublicKeyComponents { n, e }
        .verify(&RSA_PKCS1_2048_8192_SHA256, signed.as_bytes(), &signature)
        .map_err(|_| refused("its signature is wrong"))?;

    let claims: Claims = json(payload)?;
    let for_us = match &claims.aud {
        Value::String(one) => one == expected.client_id,
        Value::Array(all) => all.len() == 1 && all.iter().any(|one| one == expected.client_id),
        _ => false,
    };
    if claims.iss != expected.issuer {
        return Err(refused("it comes from someone else"));
    }
    if !for_us {
        return Err(refused("it was made for another program"));
    }
    if claims.nonce != expected.nonce {
        return Err(refused("it belongs to another sign-in"));
    }
    if claims.exp.saturating_add(LEEWAY_SECONDS) <= expected.now {
        return Err(refused("it has expired").with_hint(
            "nothing was stored; check the date and time of this computer and sign in again",
        ));
    }
    if claims.sub.trim().is_empty() {
        return Err(refused("it names nobody"));
    }
    Ok(claims)
}

fn refused(why: &str) -> RuneError {
    RuneError::new(
        ErrorCode::ProtocolViolation,
        format!("OpenAI's proof of who signed in was not accepted: {why}"),
    )
    .with_hint("nothing was stored; run `rune connect chatgpt` to try again")
}

fn json<T: serde::de::DeserializeOwned>(part: &str) -> Result<T> {
    decode(part)
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .ok_or_else(|| refused("it cannot be read"))
}

/// Decodes base64url without padding.
fn decode(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len());
    let (mut held, mut bits) = (0_u32, 0_u32);
    for byte in text.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte.wrapping_sub(b'A'),
            b'a'..=b'z' => byte.wrapping_sub(b'a').wrapping_add(26),
            b'0'..=b'9' => byte.wrapping_sub(b'0').wrapping_add(52),
            b'-' => 62,
            b'_' => 63,
            _ => return None,
        };
        held = (held << 6) | u32::from(value);
        bits = bits.wrapping_add(6);
        if bits >= 8 {
            bits = bits.wrapping_sub(8);
            out.push((held >> bits) as u8);
            held &= (1_u32 << bits).wrapping_sub(1);
        }
    }
    // What is left over is padding, and has to be empty.
    (bits < 6 && held == 0).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64url_is_read_strictly() {
        assert_eq!(decode("").as_deref(), Some(&b""[..]));
        assert_eq!(decode("Zm9v").as_deref(), Some(&b"foo"[..]));
        assert_eq!(decode("Zm8").as_deref(), Some(&b"fo"[..]));
        assert_eq!(decode("-_8").as_deref(), Some(&[0xfb, 0xff][..]));
        for bad in ["Zm9v=", "Zm9+", "Z", "Zm9", "Zm9v Zm8"] {
            assert_eq!(decode(bad), None, "{bad}");
        }
    }
}
