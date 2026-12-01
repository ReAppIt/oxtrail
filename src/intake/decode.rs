//! Turns request bodies into JSON text the way PostHog's capture does (docs/compat/intake.md §1).

use std::io::Read;

use base64::Engine;
use base64::engine::general_purpose::GeneralPurpose;
use base64::engine::{DecodePaddingMode, GeneralPurposeConfig};
use flate2::read::{GzDecoder, ZlibDecoder};

use super::budget::Held;

const BASE64: GeneralPurpose = GeneralPurpose::new(
    &base64::alphabet::STANDARD,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

#[derive(Debug, PartialEq, Eq)]
pub enum DecodeError {
    Empty,
    Invalid(String),
    TooLarge,
    /// Intake's budget of bytes in flight is spent.
    Busy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compression {
    None,
    Gzip,
    LzString,
    Base64,
}

impl Compression {
    pub fn from_hint(hint: &str) -> Self {
        match hint.to_ascii_lowercase().as_str() {
            "gzip" | "gzip-js" => Self::Gzip,
            "lz64" | "lz-string" => Self::LzString,
            "base64" | "b64" => Self::Base64,
            _ => Self::None,
        }
    }
}

/// What a legacy capture request carried, as found in its path, query and headers.
pub struct LegacyInput {
    pub body: axum::body::Bytes,
    /// The `data` query parameter, if present.
    pub query_data: Option<String>,
    /// The `compression` query parameter, if present.
    pub query_compression: Option<String>,
    pub content_type: Option<String>,
    pub content_encoding: Option<String>,
    /// `/e`, `/capture`, `/engage` and `/track` decode base64 once more at the end.
    pub second_base64_pass: bool,
}

/// Decodes a legacy (v0) capture payload into JSON text, at most `limit` bytes once decoded; what it
/// decodes to is held in `held`.
pub fn legacy(input: &LegacyInput, limit: usize, held: &mut Held) -> Result<String, DecodeError> {
    let mut payload: Vec<u8> = match input.query_data.as_deref() {
        Some(data) if !data.is_empty() => data.as_bytes().to_vec(),
        _ => input.body.to_vec(),
    };
    held.take(payload.len()).map_err(|_| DecodeError::Busy)?;
    if payload.is_empty() {
        return Err(DecodeError::Empty);
    }
    if !is_form_like(&payload)
        && is_base64_like(&payload)
        && let Ok(decoded) = BASE64.decode(&payload)
    {
        payload = decoded;
    }

    let mut form_compression = None;
    if input.content_type.as_deref() == Some("application/x-www-form-urlencoded") {
        if !is_form_like(&payload) {
            return Err(DecodeError::Invalid("form body expected".into()));
        }
        let mut data = None;
        for (key, value) in form_urlencoded::parse(&payload) {
            match key.as_ref() {
                "data" => data = Some(value.into_owned()),
                "compression" => form_compression = Some(value.into_owned()),
                _ => {}
            }
        }
        let data = data.ok_or_else(|| DecodeError::Invalid("form has no data field".into()))?;
        // Form decoding turned base64's `+` into spaces.
        payload = if is_base64_like(data.trim().as_bytes()) || data.contains(' ') {
            data.replace(' ', "+").into_bytes()
        } else {
            data.into_bytes()
        };
    }

    let hint = input
        .query_compression
        .as_deref()
        .or(form_compression.as_deref())
        .or(input.content_encoding.as_deref())
        .map(Compression::from_hint)
        .unwrap_or(Compression::None);
    if hint == Compression::Base64 && is_base64_like(&payload) {
        payload = BASE64
            .decode(&payload)
            .map_err(|error| DecodeError::Invalid(format!("base64: {error}")))?;
    }

    let mut text = if hint == Compression::Gzip || is_gzip(&payload) {
        gunzip(&payload, limit, held)?
    } else if hint == Compression::LzString {
        lz_string(&payload, limit, held)?
    } else {
        utf8(payload, limit)?
    };

    if input.second_base64_pass
        && is_base64_like(text.trim().as_bytes())
        && let Ok(decoded) = BASE64.decode(text.trim())
    {
        text = utf8(decoded, limit)?;
    }
    Ok(text)
}

/// Decodes a body that is JSON, possibly gzipped (by header or by its first bytes) or deflated; what
/// it decodes to is held in `held`.
pub fn json_body(
    body: &[u8],
    content_encoding: Option<&str>,
    limit: usize,
    held: &mut Held,
) -> Result<String, DecodeError> {
    match content_encoding.map(str::to_ascii_lowercase).as_deref() {
        Some("gzip") => gunzip(body, limit, held),
        Some("deflate") => inflate(body, limit, held),
        _ if is_gzip(body) => gunzip(body, limit, held),
        _ => {
            held.take(body.len()).map_err(|_| DecodeError::Busy)?;
            utf8(body.to_vec(), limit)
        }
    }
}

/// Decodes base64 with or without padding; spaces count as `+`.
pub fn base64(text: &str) -> Result<Vec<u8>, DecodeError> {
    BASE64
        .decode(text.trim().replace(' ', "+"))
        .map_err(|error| DecodeError::Invalid(format!("base64: {error}")))
}

pub fn is_gzip(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0x1f, 0x8b])
}

fn is_form_like(payload: &[u8]) -> bool {
    ["data=", "_=", "ip=", "compression="].iter().any(|key| {
        payload.starts_with(key.as_bytes())
            || payload
                .windows(key.len() + 1)
                .any(|window| window[0] == b'&' && &window[1..] == key.as_bytes())
    })
}

fn is_base64_like(payload: &[u8]) -> bool {
    !payload.is_empty()
        && payload.len().is_multiple_of(4)
        && payload
            .iter()
            .take(128)
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'='))
}

fn gunzip(bytes: &[u8], limit: usize, held: &mut Held) -> Result<String, DecodeError> {
    read_limited(GzDecoder::new(bytes), limit, "gzip", held)
}

fn inflate(bytes: &[u8], limit: usize, held: &mut Held) -> Result<String, DecodeError> {
    read_limited(ZlibDecoder::new(bytes), limit, "deflate", held)
}

fn read_limited(
    reader: impl Read,
    limit: usize,
    what: &str,
    held: &mut Held,
) -> Result<String, DecodeError> {
    match read_to_vec(reader, limit, held) {
        Ok(out) => utf8(out, limit),
        Err(ReadError::Io(error)) => Err(DecodeError::Invalid(format!("{what}: {error}"))),
        Err(ReadError::TooLarge) => Err(DecodeError::TooLarge),
        Err(ReadError::Busy) => Err(DecodeError::Busy),
    }
}

/// Why [`read_to_vec`] stopped.
#[derive(Debug)]
pub enum ReadError {
    Io(std::io::Error),
    TooLarge,
    Busy,
}

/// Reads `reader` to its end, refused past `limit` bytes; each growth of the output is held in `held`
/// before it is made.
pub fn read_to_vec(
    mut reader: impl Read,
    limit: usize,
    held: &mut Held,
) -> Result<Vec<u8>, ReadError> {
    let mut out = Vec::new();
    let mut chunk = vec![0; 64 * 1024];
    loop {
        let read = match reader.read(&mut chunk) {
            Ok(0) => return Ok(out),
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(ReadError::Io(error)),
        };
        let needed = out.len() + read;
        if needed > limit {
            return Err(ReadError::TooLarge);
        }
        if needed > out.capacity() {
            let target = needed.max(out.capacity() * 2).min(limit);
            held.take(target - out.capacity())
                .map_err(|_| ReadError::Busy)?;
            out.reserve_exact(target - out.len());
        }
        out.extend_from_slice(&chunk[..read]);
    }
}

fn lz_string(payload: &[u8], limit: usize, held: &mut Held) -> Result<String, DecodeError> {
    let text = std::str::from_utf8(payload)
        .map_err(|_| DecodeError::Invalid("lz-string: not text".into()))?;
    let mut budget = |bytes| held.take(bytes).is_ok();
    let units =
        super::lz64::decompress_within(text, limit, &mut budget).map_err(|error| match error {
            super::lz64::Lz64Error::TooLarge => DecodeError::TooLarge,
            super::lz64::Lz64Error::Busy => DecodeError::Busy,
            super::lz64::Lz64Error::Invalid => {
                DecodeError::Invalid("lz-string: cannot decompress".into())
            }
        })?;
    String::from_utf16(&units).map_err(|_| DecodeError::Invalid("lz-string: bad UTF-16".into()))
}

fn utf8(bytes: Vec<u8>, limit: usize) -> Result<String, DecodeError> {
    if bytes.len() > limit {
        return Err(DecodeError::TooLarge);
    }
    String::from_utf8(bytes).map_err(|_| DecodeError::Invalid("body is not UTF-8".into()))
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use flate2::Compression as Level;
    use flate2::write::GzEncoder;

    use super::*;

    fn input(body: &[u8]) -> LegacyInput {
        LegacyInput {
            body: axum::body::Bytes::copy_from_slice(body),
            query_data: None,
            query_compression: None,
            content_type: None,
            content_encoding: None,
            second_base64_pass: true,
        }
    }

    fn gzip(text: &str) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), Level::default());
        encoder.write_all(text.as_bytes()).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn plain_json_passes_through() {
        assert_eq!(
            legacy(&input(b"{\"a\":1}"), 1_000, &mut Held::default()).unwrap(),
            "{\"a\":1}"
        );
    }

    #[test]
    fn gzip_is_found_by_its_magic_bytes() {
        let body = gzip("[{\"event\":\"x\"}]");
        assert_eq!(
            legacy(&input(&body), 1_000, &mut Held::default()).unwrap(),
            "[{\"event\":\"x\"}]"
        );
    }

    #[test]
    fn form_with_base64_data_and_compression_hint() {
        let json = "{\"event\":\"x\",\"properties\":{\"a\":\">>>\"}}";
        let encoded = BASE64.encode(json);
        let body: String = form_urlencoded::Serializer::new(String::new())
            .append_pair("data", &encoded)
            .finish()
            .replace("%2B", "+");
        let mut request = input(body.as_bytes());
        request.content_type = Some("application/x-www-form-urlencoded".into());
        request.query_compression = Some("base64".into());
        assert_eq!(legacy(&request, 1_000, &mut Held::default()).unwrap(), json);
    }

    #[test]
    fn lz_string_form_as_old_posthog_js_sends_it() {
        let json = "{\"event\":\"lz\"}";
        let body: String = form_urlencoded::Serializer::new(String::new())
            .append_pair("data", &lz_str::compress_to_base64(json))
            .append_pair("compression", "lz64")
            .finish();
        let mut request = input(body.as_bytes());
        request.content_type = Some("application/x-www-form-urlencoded".into());
        assert_eq!(legacy(&request, 1_000, &mut Held::default()).unwrap(), json);
    }

    #[test]
    fn lz_string_output_is_limited() {
        let body: String = form_urlencoded::Serializer::new(String::new())
            .append_pair("data", &lz_str::compress_to_base64(&"x ".repeat(2_500)))
            .append_pair("compression", "lz64")
            .finish();
        let mut request = input(body.as_bytes());
        request.content_type = Some("application/x-www-form-urlencoded".into());
        assert_eq!(
            legacy(&request, 1_000, &mut Held::default()),
            Err(DecodeError::TooLarge)
        );
    }

    #[test]
    fn decoded_size_is_limited() {
        let body = gzip(&"x".repeat(5_000));
        assert_eq!(
            legacy(&input(&body), 1_000, &mut Held::default()),
            Err(DecodeError::TooLarge)
        );
    }

    #[test]
    fn empty_payload_is_rejected() {
        assert_eq!(
            legacy(&input(b""), 1_000, &mut Held::default()),
            Err(DecodeError::Empty)
        );
    }
}
