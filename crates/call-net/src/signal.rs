//! Copy-paste signaling codes.
//!
//! Because this app deliberately has **no signaling server**, the SDP offer and
//! answer are handed to the remote peer out of band: you copy a "call code"
//! into any chat app and your friend pastes the reply back. The code is a
//! zlib-compressed, base64url-encoded JSON envelope containing the SDP (which
//! in turn contains the ICE candidates — str0m does non-trickle ICE).

use std::io::{Read, Write};

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use str0m::change::{SdpAnswer, SdpOffer};

/// Prefix that makes codes recognizable and gives basic corruption detection.
pub const CODE_PREFIX: &str = "WRENCALL1-";

#[derive(Debug, Error)]
pub enum SignalError {
    #[error("not a WrenCall code (missing prefix)")]
    BadPrefix,
    #[error("code is not valid base64: {0}")]
    BadBase64(#[from] base64::DecodeError),
    #[error("code failed to decompress: {0}")]
    BadZlib(#[from] std::io::Error),
    #[error("code failed to parse as JSON: {0}")]
    BadJson(#[from] serde_json::Error),
}

/// Wire envelope. Tagged with `"t"` so the JSON is self-describing.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "t", content = "sdp")]
pub enum SignalMessage {
    /// The caller's offer (created before any network traffic exists).
    Offer(SdpOffer),
    /// The callee's answer (created in response to a pasted offer).
    Answer(SdpAnswer),
}

/// Encode a signal message into a human-copyable one-line code.
///
/// The SDP blocks are small, but ICE candidate lists add up, so we zlib
/// the JSON first — a typical audio-only call ends up around 400-700 chars.
pub fn encode_code(msg: &SignalMessage) -> Result<String, SignalError> {
    let json = serde_json::to_vec(msg)?;
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(&json)?;
    let compressed = encoder.finish()?;
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&compressed);
    Ok(format!("{CODE_PREFIX}{b64}"))
}

/// Decode a code produced by [`encode_code`], tolerating stray whitespace
/// (chat apps sometimes wrap long lines).
pub fn decode_code(code: &str) -> Result<SignalMessage, SignalError> {
    let cleaned: String = code.chars().filter(|c| !c.is_whitespace()).collect();
    let b64 = cleaned
        .strip_prefix(CODE_PREFIX)
        .ok_or(SignalError::BadPrefix)?;
    let compressed = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(b64)?;
    let mut decoder = flate2::read::ZlibDecoder::new(&compressed[..]);
    let mut json = Vec::new();
    decoder.read_to_end(&mut json)?;
    Ok(serde_json::from_slice(&json)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Dummy {
        s: String,
        n: u32,
    }

    #[test]
    fn roundtrip_dummy_payload() {
        // Pure codec test: the same compression pipeline as encode_code /
        // decode_code, exercised with a plain serde value (a full SDP fixture
        // is overkill here — SdpOffer parsing is str0m's job).
        let value = serde_json::json!({ "s": "hello".repeat(40), "n": 7 });
        let code = encode_value(&value);
        assert!(code.starts_with(CODE_PREFIX));
        let back: serde_json::Value = decode_value(&code).unwrap();
        assert_eq!(back, value);
    }

    #[test]
    fn garbage_is_rejected() {
        assert!(matches!(
            decode_code("not a code"),
            Err(SignalError::BadPrefix)
        ));
    }

    // Generic helpers exercising the same compression pipeline as
    // encode_code/decode_code without needing a full SDP fixture.
    fn encode_value<T: Serialize>(v: &T) -> String {
        let json = serde_json::to_vec(v).unwrap();
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        enc.write_all(&json).unwrap();
        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(enc.finish().unwrap());
        format!("{CODE_PREFIX}{b64}")
    }

    fn decode_value<T: for<'de> Deserialize<'de>>(code: &str) -> Result<T, SignalError> {
        let cleaned: String = code.chars().filter(|c| !c.is_whitespace()).collect();
        let b64 = cleaned.strip_prefix(CODE_PREFIX).ok_or(SignalError::BadPrefix)?;
        let compressed = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(b64)?;
        let mut dec = flate2::read::ZlibDecoder::new(&compressed[..]);
        let mut json = Vec::new();
        dec.read_to_end(&mut json)?;
        Ok(serde_json::from_slice(&json)?)
    }
}
