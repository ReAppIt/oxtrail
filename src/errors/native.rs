//! Oxtrail's native symbol index: a binary's functions, files and lines by address, built once
//! from its debug file. Little endian: a header, address ranges sorted by start, locations,
//! functions and strings. Read with positioned reads, so a lookup touches a few pages.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::os::unix::fs::FileExt;
use std::path::Path;

const MAGIC: &[u8; 8] = b"OXNATIX1";
const HEADER: u64 = 48;
const RANGE: u64 = 8;
const LOCATION: u64 = 16;
const FUNCTION: u64 = 8;
/// Ranges per block of the in-memory index of block starts.
const BLOCK: u64 = 256;
const NONE: u32 = u32::MAX;
/// Inline levels kept for one address.
pub const MAX_DEPTH: usize = 64;
/// Bytes of one name or path kept.
const MAX_STRING: usize = 4_096;
/// The largest index (D12 of the errors contract).
pub const MAX_INDEX_BYTES: u64 = 256 * 1024 * 1024;
/// Ranges and locations one build may collect, which bounds its memory.
const MAX_RANGES: usize = 16 * 1024 * 1024;
const MAX_LOCATIONS: usize = 4 * 1024 * 1024;

/// One level of where an address leads; a lookup returns them innermost first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Symbol {
    pub name: String,
    pub mangled: Option<String>,
    pub path: Option<String>,
    pub line: u32,
}

/// Collects ranges and their locations, then writes the index.
#[derive(Default)]
pub struct Builder {
    strings: Vec<u8>,
    string_ids: HashMap<Box<[u8]>, u32>,
    functions: Vec<[u32; 2]>,
    function_ids: HashMap<[u32; 2], u32>,
    locations: Vec<[u32; 4]>,
    location_ids: HashMap<[u32; 4], u32>,
    ranges: Vec<(u32, u32, u32)>,
    fallback: Vec<(u32, u32, u32)>,
}

/// A location: its function, file, line and the location it was inlined into.
pub type Location = u32;

impl Builder {
    fn string(&mut self, text: &str) -> Result<u32, String> {
        let mut end = text.len().min(MAX_STRING);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let bytes = &text.as_bytes()[..end];
        if let Some(id) = self.string_ids.get(bytes) {
            return Ok(*id);
        }
        let id = u32::try_from(self.strings.len())
            .ok()
            .filter(|id| u64::from(*id) + 4 + bytes.len() as u64 <= MAX_INDEX_BYTES)
            .ok_or_else(too_large)?;
        self.strings
            .extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        self.strings.extend_from_slice(bytes);
        self.string_ids.insert(bytes.into(), id);
        Ok(id)
    }

    /// A function by its display name and its linkage (mangled) name.
    pub fn function(&mut self, name: &str, mangled: Option<&str>) -> Result<u32, String> {
        let key = [
            self.string(name)?,
            mangled.map_or(Ok(NONE), |mangled| self.string(mangled))?,
        ];
        if let Some(id) = self.function_ids.get(&key) {
            return Ok(*id);
        }
        let id = self.functions.len() as u32;
        self.functions.push(key);
        self.function_ids.insert(key, id);
        Ok(id)
    }

    /// A location in `function` at `path:line`, inlined into `parent`.
    pub fn location(
        &mut self,
        function: u32,
        path: Option<&str>,
        line: u32,
        parent: Option<Location>,
    ) -> Result<Location, String> {
        let key = [
            function,
            path.map_or(Ok(NONE), |path| self.string(path))?,
            line,
            parent.unwrap_or(NONE),
        ];
        if let Some(id) = self.location_ids.get(&key) {
            return Ok(*id);
        }
        if self.locations.len() >= MAX_LOCATIONS {
            return Err(too_large());
        }
        let id = self.locations.len() as u32;
        self.locations.push(key);
        self.location_ids.insert(key, id);
        Ok(id)
    }

    /// Addresses `start..end`, relative to the image, lead to `location`; of two that overlap, the
    /// one starting first wins.
    pub fn range(&mut self, start: u64, end: u64, location: Location) -> Result<(), String> {
        let range = checked(
            start,
            end,
            location,
            self.ranges.len() + self.fallback.len(),
        )?;
        self.ranges.extend(range);
        Ok(())
    }

    /// A range used only where no [`Builder::range`] is.
    pub fn fallback(&mut self, start: u64, end: u64, location: Location) -> Result<(), String> {
        let range = checked(
            start,
            end,
            location,
            self.ranges.len() + self.fallback.len(),
        )?;
        self.fallback.extend(range);
        Ok(())
    }

    /// Whether no range was added.
    pub fn is_empty(&self) -> bool {
        self.ranges.is_empty() && self.fallback.is_empty()
    }

    /// Writes the index to `path` for the set file finished at `uploaded_at_ms`; returns its bytes.
    pub fn write(self, path: &Path, uploaded_at_ms: i64) -> Result<u64, String> {
        self.write_within(path, uploaded_at_ms, MAX_INDEX_BYTES)
    }

    fn write_within(mut self, path: &Path, uploaded_at_ms: i64, max: u64) -> Result<u64, String> {
        let primary = clip(std::mem::take(&mut self.ranges));
        let fallback = clip(std::mem::take(&mut self.fallback));
        let mut all = gaps(&primary, fallback);
        all.extend(primary);
        all.sort_by_key(|range| range.0);
        let mut flat: Vec<(u32, u32)> = Vec::with_capacity(all.len() + 1);
        let mut covered: Option<u32> = None;
        for (start, end, location) in all {
            if covered.is_some_and(|covered| start > covered) {
                flat.push((covered.unwrap_or_default(), NONE));
            }
            if flat.last().map(|last| last.1) != Some(location) {
                flat.push((start, location));
            }
            covered = Some(end);
        }
        if let Some(covered) = covered {
            flat.push((covered, NONE));
        }
        let bytes = HEADER
            + flat.len() as u64 * RANGE
            + self.locations.len() as u64 * LOCATION
            + self.functions.len() as u64 * FUNCTION
            + self.strings.len() as u64;
        if bytes > max {
            return Err(too_large());
        }
        let file =
            File::create(path).map_err(|error| format!("the index can't be written: {error}"))?;
        let mut out = BufWriter::new(file);
        let mut put = |bytes: &[u8]| -> Result<(), String> {
            out.write_all(bytes)
                .map_err(|error| format!("the index can't be written: {error}"))
        };
        put(MAGIC)?;
        put(&uploaded_at_ms.to_le_bytes())?;
        for count in [
            flat.len(),
            self.locations.len(),
            self.functions.len(),
            self.strings.len(),
        ] {
            put(&(count as u64).to_le_bytes())?;
        }
        for (start, location) in &flat {
            put(&start.to_le_bytes())?;
            put(&location.to_le_bytes())?;
        }
        for location in &self.locations {
            for field in location {
                put(&field.to_le_bytes())?;
            }
        }
        for function in &self.functions {
            for field in function {
                put(&field.to_le_bytes())?;
            }
        }
        put(&self.strings)?;
        let file = out
            .into_inner()
            .map_err(|error| format!("the index can't be written: {error}"))?;
        file.sync_all()
            .map_err(|error| format!("the index can't be written: {error}"))?;
        Ok(bytes)
    }
}

fn checked(
    start: u64,
    end: u64,
    location: Location,
    count: usize,
) -> Result<Option<(u32, u32, u32)>, String> {
    let (Ok(start), Ok(end)) = (u32::try_from(start), u32::try_from(end)) else {
        return Err("addresses past 4 GiB from the image's start aren't supported".to_owned());
    };
    if count >= MAX_RANGES {
        return Err(too_large());
    }
    Ok((start < end).then_some((start, end, location)))
}

/// Sorted by start, each cut to begin where the one before ended (stable: the first added wins a tie).
fn clip(mut ranges: Vec<(u32, u32, u32)>) -> Vec<(u32, u32, u32)> {
    ranges.sort_by_key(|range| range.0);
    let mut out = Vec::with_capacity(ranges.len());
    let mut covered = 0u32;
    for (start, end, location) in ranges {
        let start = start.max(covered);
        if end > start {
            out.push((start, end, location));
            covered = end;
        }
    }
    out
}

/// The parts of `fallback` that no range of `primary` covers; both sorted and without overlaps.
fn gaps(primary: &[(u32, u32, u32)], fallback: Vec<(u32, u32, u32)>) -> Vec<(u32, u32, u32)> {
    let mut out = Vec::new();
    let mut first = 0;
    for (mut start, end, location) in fallback {
        while first < primary.len() && primary[first].1 <= start {
            first += 1;
        }
        let mut next = first;
        while start < end {
            match primary.get(next) {
                Some(&(covered_start, covered_end, _)) if covered_start < end => {
                    if covered_start > start {
                        out.push((start, covered_start, location));
                    }
                    start = start.max(covered_end);
                    next += 1;
                }
                _ => {
                    out.push((start, end, location));
                    break;
                }
            }
        }
    }
    out
}

fn too_large() -> String {
    format!("the symbol index would be larger than {MAX_INDEX_BYTES} bytes")
}

/// An index file opened for lookups, with the start of every [`BLOCK`]th range in memory.
pub struct Index {
    file: File,
    pub uploaded_at_ms: i64,
    ranges: u64,
    locations: u64,
    functions: u64,
    strings: u64,
    blocks: Vec<u32>,
}

impl Index {
    /// Opens an index; `None` when it is missing, damaged or for another upload of its set.
    pub fn open(path: &Path, uploaded_at_ms: i64) -> Option<Self> {
        let file = File::open(path).ok()?;
        let length = file.metadata().ok()?.len();
        let mut head = [0u8; HEADER as usize];
        file.read_exact_at(&mut head, 0).ok()?;
        let word = |at: usize| u64::from_le_bytes(head[at..at + 8].try_into().expect("8 bytes"));
        if &head[..8] != MAGIC || word(8) as i64 != uploaded_at_ms {
            return None;
        }
        let (ranges, locations, functions, strings) = (word(16), word(24), word(32), word(40));
        let expected = ranges
            .checked_mul(RANGE)?
            .checked_add(locations.checked_mul(LOCATION)?)?
            .checked_add(functions.checked_mul(FUNCTION)?)?
            .checked_add(strings)?
            .checked_add(HEADER)?;
        if expected != length || length > MAX_INDEX_BYTES {
            return None;
        }
        let mut index = Self {
            file,
            uploaded_at_ms,
            ranges,
            locations,
            functions,
            strings,
            blocks: Vec::new(),
        };
        let mut block = 0;
        while block < ranges {
            index.blocks.push(index.range(block).ok()?.0);
            block += BLOCK;
        }
        Some(index)
    }

    /// Bytes it keeps in memory.
    pub fn weight(&self) -> usize {
        self.blocks.len() * 4 + 256
    }

    fn read(&self, at: u64, buffer: &mut [u8]) -> Result<(), String> {
        self.file
            .read_exact_at(buffer, at)
            .map_err(|error| format!("The symbol index can't be read: {error}"))
    }

    fn range(&self, at: u64) -> Result<(u32, u32), String> {
        let mut bytes = [0u8; RANGE as usize];
        self.read(HEADER + at * RANGE, &mut bytes)?;
        Ok((le(&bytes[..4]), le(&bytes[4..])))
    }

    fn string(&self, id: u32) -> Result<String, String> {
        let at = u64::from(id);
        let base =
            HEADER + self.ranges * RANGE + self.locations * LOCATION + self.functions * FUNCTION;
        let mut length = [0u8; 4];
        if at + 4 > self.strings {
            return Err(damaged());
        }
        self.read(base + at, &mut length)?;
        let length = u64::from(le(&length));
        if length > MAX_STRING as u64 || at + 4 + length > self.strings {
            return Err(damaged());
        }
        let mut text = vec![0u8; length as usize];
        self.read(base + at + 4, &mut text)?;
        Ok(String::from_utf8_lossy(&text).into_owned())
    }

    /// The levels at `address` (relative to the image), innermost first; empty when none.
    pub fn lookup(&self, address: u64) -> Result<Vec<Symbol>, String> {
        let Ok(address) = u32::try_from(address) else {
            return Ok(Vec::new());
        };
        let block = self.blocks.partition_point(|start| *start <= address);
        if block == 0 {
            return Ok(Vec::new());
        }
        let first = (block as u64 - 1) * BLOCK;
        let count = BLOCK.min(self.ranges - first);
        let mut bytes = vec![0u8; (count * RANGE) as usize];
        self.read(HEADER + first * RANGE, &mut bytes)?;
        let starts: Vec<(u32, u32)> = bytes
            .chunks_exact(RANGE as usize)
            .map(|range| (le(&range[..4]), le(&range[4..])))
            .collect();
        let at = starts.partition_point(|range| range.0 <= address);
        let mut location = starts[at - 1].1;
        let mut levels = Vec::new();
        while location != NONE {
            if levels.len() >= MAX_DEPTH || u64::from(location) >= self.locations {
                return Err(damaged());
            }
            let mut fields = [0u8; LOCATION as usize];
            self.read(
                HEADER + self.ranges * RANGE + u64::from(location) * LOCATION,
                &mut fields,
            )?;
            let [function, path, line, parent] = [0, 4, 8, 12].map(|at| le(&fields[at..at + 4]));
            if u64::from(function) >= self.functions {
                return Err(damaged());
            }
            let mut names = [0u8; FUNCTION as usize];
            self.read(
                HEADER
                    + self.ranges * RANGE
                    + self.locations * LOCATION
                    + u64::from(function) * FUNCTION,
                &mut names,
            )?;
            let (name, mangled) = (le(&names[..4]), le(&names[4..]));
            levels.push(Symbol {
                name: self.string(name)?,
                mangled: (mangled != NONE)
                    .then(|| self.string(mangled))
                    .transpose()?,
                path: (path != NONE).then(|| self.string(path)).transpose()?,
                line,
            });
            location = parent;
        }
        Ok(levels)
    }
}

fn le(bytes: &[u8]) -> u32 {
    u32::from_le_bytes(bytes.try_into().expect("4 bytes"))
}

fn damaged() -> String {
    "The symbol index is damaged".to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("oxtrail-index-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn built(build: impl FnOnce(&mut Builder)) -> (std::path::PathBuf, Index) {
        let dir = scratch();
        let path = dir.join("set.index");
        let mut builder = Builder::default();
        build(&mut builder);
        builder.write(&path, 7).unwrap();
        let index = Index::open(&path, 7).unwrap();
        (dir, index)
    }

    #[test]
    fn finds_every_level_innermost_first_and_nothing_in_gaps() {
        let (_dir, index) = built(|builder| {
            let outer = builder
                .function("Shop.checkOut()", Some("$s4Shop8checkOutyyFZ"))
                .unwrap();
            let inner = builder.function("total", None).unwrap();
            let caller = builder
                .location(outer, Some("/src/Shop.swift"), 97, None)
                .unwrap();
            let inlined = builder
                .location(inner, Some("/src/Cart.swift"), 12, Some(caller))
                .unwrap();
            let plain = builder
                .location(outer, Some("/src/Shop.swift"), 98, None)
                .unwrap();
            builder.range(0x100, 0x110, caller).unwrap();
            builder.range(0x110, 0x120, inlined).unwrap();
            builder.range(0x120, 0x130, plain).unwrap();
            builder.range(0x200, 0x210, plain).unwrap();
        });
        assert!(index.lookup(0xff).unwrap().is_empty());
        assert_eq!(index.lookup(0x100).unwrap()[0].line, 97);
        let levels = index.lookup(0x115).unwrap();
        assert_eq!(levels.len(), 2);
        assert_eq!(levels[0].name, "total");
        assert_eq!(levels[0].mangled, None);
        assert_eq!(levels[1].name, "Shop.checkOut()");
        assert_eq!(levels[1].mangled.as_deref(), Some("$s4Shop8checkOutyyFZ"));
        assert_eq!(levels[1].line, 97);
        assert_eq!(index.lookup(0x12f).unwrap()[0].line, 98);
        assert!(
            index.lookup(0x130).unwrap().is_empty(),
            "the gap after a range"
        );
        assert_eq!(index.lookup(0x205).unwrap()[0].line, 98);
        assert!(
            index.lookup(0x210).unwrap().is_empty(),
            "past the last range"
        );
        assert!(index.lookup(u64::MAX).unwrap().is_empty());
    }

    #[test]
    fn dwarf_wins_and_the_symbol_table_fills_its_gaps() {
        let (_dir, index) = built(|builder| {
            let dwarf = builder.function("fromDwarf", None).unwrap();
            let symbol = builder.function("fromSymbolTable", None).unwrap();
            let dwarf = builder.location(dwarf, None, 1, None).unwrap();
            let symbol = builder.location(symbol, None, 0, None).unwrap();
            builder.range(0x100, 0x200, dwarf).unwrap();
            builder.fallback(0x80, 0x300, symbol).unwrap();
            builder.range(0x400, 0x500, dwarf).unwrap();
            builder.range(0x450, 0x480, symbol).unwrap();
        });
        assert_eq!(index.lookup(0x90).unwrap()[0].name, "fromSymbolTable");
        assert_eq!(index.lookup(0x150).unwrap()[0].name, "fromDwarf");
        assert_eq!(index.lookup(0x250).unwrap()[0].name, "fromSymbolTable");
        assert!(index.lookup(0x300).unwrap().is_empty());
        assert_eq!(
            index.lookup(0x460).unwrap()[0].name,
            "fromDwarf",
            "the range starting first"
        );
    }

    #[test]
    fn an_index_is_written_up_to_its_bound_and_not_one_byte_past() {
        let dir = scratch();
        let path = dir.join("set.index");
        let builder = || {
            let mut builder = Builder::default();
            let function = builder.function("f", None).unwrap();
            let location = builder.location(function, None, 1, None).unwrap();
            builder.range(0x100, 0x200, location).unwrap();
            builder
        };
        let bytes = builder().write_within(&path, 7, u64::MAX).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), bytes);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(builder().write_within(&path, 7, bytes), Ok(bytes));
        std::fs::remove_file(&path).unwrap();
        assert_eq!(
            builder().write_within(&path, 7, bytes - 1),
            Err(too_large())
        );
        assert!(!path.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn lookups_cross_blocks() {
        let (_dir, index) = built(|builder| {
            for i in 0..1_000u64 {
                let function = builder.function(&format!("f{i}"), None).unwrap();
                let location = builder.location(function, None, i as u32, None).unwrap();
                builder.range(i * 16, i * 16 + 8, location).unwrap();
            }
        });
        for i in [0u64, 255, 256, 257, 511, 999] {
            assert_eq!(index.lookup(i * 16 + 3).unwrap()[0].name, format!("f{i}"));
            assert!(index.lookup(i * 16 + 8).unwrap().is_empty());
        }
    }

    #[test]
    fn a_stale_truncated_or_damaged_index_is_not_used() {
        let path = scratch().join("set.index");
        let mut builder = Builder::default();
        let function = builder.function("f", None).unwrap();
        let location = builder.location(function, Some("a.c"), 3, None).unwrap();
        builder.range(0x10, 0x20, location).unwrap();
        let bytes = builder.write(&path, 7).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), bytes);
        assert!(Index::open(&path, 8).is_none(), "another upload of the set");
        let good = std::fs::read(&path).unwrap();
        std::fs::write(&path, &good[..good.len() - 1]).unwrap();
        assert!(Index::open(&path, 7).is_none(), "truncated");
        let mut parent = good.clone();
        let location_at = (HEADER + 2 * RANGE) as usize;
        parent[location_at + 12..location_at + 16].copy_from_slice(&0u32.to_le_bytes());
        std::fs::write(&path, &parent).unwrap();
        let index = Index::open(&path, 7).unwrap();
        assert_eq!(
            index.lookup(0x10).unwrap_err(),
            damaged(),
            "a cycle of parents"
        );
        let mut string = good.clone();
        let strings_at = good.len() - 4 - 1 - 4 - 3;
        string[strings_at..strings_at + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        std::fs::write(&path, &string).unwrap();
        let index = Index::open(&path, 7).unwrap();
        assert_eq!(
            index.lookup(0x10).unwrap_err(),
            damaged(),
            "a string past the end"
        );
    }

    #[test]
    fn addresses_past_four_gib_are_refused() {
        let mut builder = Builder::default();
        assert!(builder.range(1 << 32, (1 << 32) + 1, 0).is_err());
        assert!(builder.range(0, 1 << 32, 0).is_err());
    }
}
