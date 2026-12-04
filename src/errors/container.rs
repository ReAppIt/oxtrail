//! Adapted from PostHog's posthog-symbol-data (`rust/common/symbol_data`, MIT, Copyright (c) 2023 PostHog).

use std::io::Read;

const MAGIC: &[u8] = b"posthog_error_tracking";
/// Magic, version and type; version 2 adds the compression byte.
const V1_HEADER: usize = MAGIC.len() + 8;
const V2_HEADER: usize = V1_HEADER + 1;
/// The kinds PostHog's CLI uploads: source and map, Hermes map, ProGuard mapping, dSYM, ELF.
const KNOWN_TYPES: std::ops::RangeInclusive<u32> = 2..=6;
pub const SOURCE_AND_MAP: u32 = 2;
/// The type of a dSYM.
pub const APPLE_DSYM: u32 = 5;

/// A minified script and its source map, as PostHog's CLI uploads them.
#[derive(Debug, PartialEq, Eq)]
pub struct SourceAndMap {
    pub minified_source: String,
    pub sourcemap: String,
}

/// Checks the first bytes of a container: its magic, version, a known type and compression.
pub fn check_header(head: &[u8]) -> Result<(), String> {
    let version = version(head)?;
    let kind = kind(head);
    if !KNOWN_TYPES.contains(&kind) {
        return Err(format!("Unknown symbol data type: {kind}"));
    }
    if version == 2 {
        if head.len() < V2_HEADER {
            return Err(too_short(V2_HEADER, head.len()));
        }
        compression(head[V2_HEADER - 1])?;
    }
    Ok(())
}

/// The bytes [`check_header`] needs.
pub const HEADER_BYTES: usize = V2_HEADER;

/// Reads a source-and-map container, refusing one larger than `max_bytes` once decompressed.
pub fn source_and_map(mut data: impl Read, max_bytes: usize) -> Result<SourceAndMap, String> {
    let mut head = [0u8; V1_HEADER];
    data.read_exact(&mut head)
        .map_err(|_| too_short(V1_HEADER, 0))?;
    let version = version(&head)?;
    let kind = kind(&head);
    if kind != SOURCE_AND_MAP {
        return Err(format!("Invalid data type: {kind} expected SourceAndMap"));
    }
    let zstd = if version == 2 {
        let mut byte = [0u8; 1];
        data.read_exact(&mut byte)
            .map_err(|_| too_short(V2_HEADER, V1_HEADER))?;
        compression(byte[0])?
    } else {
        false
    };
    let limit = u64::try_from(max_bytes)
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    let mut payload = Vec::new();
    let read = if zstd {
        let decoder = ruzstd::decoding::StreamingDecoder::new(data)
            .map_err(|error| format!("Compression error: {error}"))?;
        decoder.take(limit).read_to_end(&mut payload)
    } else {
        data.take(limit).read_to_end(&mut payload)
    };
    read.map_err(|error| format!("Compression error: {error}"))?;
    if payload.len() > max_bytes {
        return Err(format!(
            "Decompressed data is larger than {max_bytes} bytes"
        ));
    }
    split(&payload)
}

/// The type the header of a stored container names.
pub fn kind_of(path: &std::path::Path) -> Option<u32> {
    let mut head = [0u8; V1_HEADER];
    std::fs::File::open(path).ok()?.read_exact(&mut head).ok()?;
    version(&head).ok()?;
    Some(kind(&head))
}

/// A container's type and its payload, decompressed as it is read.
pub fn payload<'a>(mut data: impl Read + 'a) -> Result<(u32, Box<dyn Read + 'a>), String> {
    let mut head = [0u8; V1_HEADER];
    data.read_exact(&mut head)
        .map_err(|_| too_short(V1_HEADER, 0))?;
    let version = version(&head)?;
    let kind = kind(&head);
    let mut zstd = false;
    if version == 2 {
        let mut byte = [0u8; 1];
        data.read_exact(&mut byte)
            .map_err(|_| too_short(V2_HEADER, V1_HEADER))?;
        zstd = compression(byte[0])?;
    }
    if !zstd {
        return Ok((kind, Box::new(data)));
    }
    let decoder = ruzstd::decoding::StreamingDecoder::new(data)
        .map_err(|error| format!("Compression error: {error}"))?;
    Ok((kind, Box::new(decoder)))
}

/// `u64 LE length, source, u64 LE length, map`, exactly.
fn split(data: &[u8]) -> Result<SourceAndMap, String> {
    let length = |at: usize| -> Result<usize, String> {
        let bytes = data
            .get(at..at + 8)
            .ok_or_else(|| too_short(at + 8, data.len()))?;
        usize::try_from(u64::from_le_bytes(bytes.try_into().expect("8 bytes")))
            .map_err(|_| "Data too long".to_owned())
    };
    let source_len = length(0)?;
    let source_end = 8usize.checked_add(source_len).ok_or("Data too long")?;
    let source = data
        .get(8..source_end)
        .ok_or_else(|| too_short(source_end, data.len()))?;
    let map_len = length(source_end)?;
    let map_end = (source_end + 8)
        .checked_add(map_len)
        .ok_or("Data too long")?;
    let map = data
        .get(source_end + 8..map_end)
        .ok_or_else(|| too_short(map_end, data.len()))?;
    if map_end != data.len() {
        return Err(format!(
            "Data too long, expected {map_end}, got {}",
            data.len()
        ));
    }
    let text = |bytes: &[u8]| {
        String::from_utf8(bytes.to_vec())
            .map_err(|error| format!("Invalid utf8, got error: {error}"))
    };
    Ok(SourceAndMap {
        minified_source: text(source)?,
        sourcemap: text(map)?,
    })
}

fn version(head: &[u8]) -> Result<u32, String> {
    if head.len() < V1_HEADER {
        return Err(too_short(V1_HEADER, head.len()));
    }
    if &head[..MAGIC.len()] != MAGIC {
        return Err("Invalid magic".to_owned());
    }
    let version = u32::from_le_bytes(
        head[MAGIC.len()..MAGIC.len() + 4]
            .try_into()
            .expect("4 bytes"),
    );
    match version {
        1 | 2 => Ok(version),
        other => Err(format!("Wrong version: {other}, expected 2")),
    }
}

fn kind(head: &[u8]) -> u32 {
    u32::from_le_bytes(
        head[MAGIC.len() + 4..V1_HEADER]
            .try_into()
            .expect("4 bytes"),
    )
}

/// Whether the payload is zstd.
fn compression(byte: u8) -> Result<bool, String> {
    match byte {
        0 => Ok(false),
        1 => Ok(true),
        other => Err(format!("Unknown compression type: {other}")),
    }
}

fn too_short(expected: usize, got: usize) -> String {
    format!("Data too short, expected {expected}, got {got}")
}

#[cfg(test)]
mod tests {
    use posthog_symbol_data::{
        SourceAndMap as Theirs, write_symbol_data, write_symbol_data_uncompressed,
    };

    use super::*;

    fn theirs() -> Theirs {
        Theirs {
            minified_source: "function e(){throw Error(`x`)}".to_owned(),
            sourcemap: "{\"version\":3,\"sources\":[],\"names\":[],\"mappings\":\"\"}".to_owned(),
        }
    }

    #[test]
    fn reads_what_posthogs_writer_writes() {
        for bytes in [
            write_symbol_data(theirs()).unwrap(),
            write_symbol_data_uncompressed(theirs()).unwrap(),
        ] {
            check_header(&bytes[..HEADER_BYTES]).unwrap();
            let read = source_and_map(bytes.as_slice(), 1 << 20).unwrap();
            assert_eq!(read.minified_source, theirs().minified_source);
            assert_eq!(read.sourcemap, theirs().sourcemap);
        }
    }

    #[test]
    fn refuses_what_isnt_one() {
        let good = write_symbol_data_uncompressed(theirs()).unwrap();
        let mut v1 = good.clone();
        v1[MAGIC.len()] = 1;
        v1.remove(V2_HEADER - 1);
        assert!(
            source_and_map(v1.as_slice(), 1 << 20).is_ok(),
            "version 1 still reads"
        );

        let mut magic = good.clone();
        magic[0] = b'x';
        assert_eq!(check_header(&magic).unwrap_err(), "Invalid magic");
        let mut hermes = good.clone();
        hermes[MAGIC.len() + 4] = 3;
        check_header(&hermes).unwrap();
        assert!(
            source_and_map(hermes.as_slice(), 1 << 20)
                .unwrap_err()
                .contains("Invalid data type")
        );
        let mut trailing = good.clone();
        trailing.push(0);
        assert!(
            source_and_map(trailing.as_slice(), 1 << 20)
                .unwrap_err()
                .contains("too long")
        );
        let compressed = write_symbol_data(theirs()).unwrap();
        assert!(
            source_and_map(compressed.as_slice(), 16)
                .unwrap_err()
                .contains("larger than 16")
        );
        assert!(check_header(&good[..10]).is_err());
    }
}
