//! A dSYM upload read into a native index (see [`super::native`]): its container, ZIP, Mach-O,
//! DWARF and symbol table, each size read from the file checked against a bound.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gimli::{AttributeValue, EndianSlice, RunTimeEndian, UnitOffset};
use object::{Object, ObjectSection, ObjectSegment, ObjectSymbol};

use super::container;
use super::native::{Builder, Location, MAX_DEPTH};

/// What one build may read and how long it may take.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// The set's payload once decompressed (cymbal: 512 MiB).
    pub decompressed: u64,
    /// The extracted debug file (cymbal: 1.5 GiB).
    pub extracted: u64,
    pub time: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            decompressed: 512 * 1024 * 1024,
            extracted: 1536 * 1024 * 1024,
            time: Duration::from_secs(600),
        }
    }
}

/// ZIP entries read before the `dwarf` one.
const MAX_ENTRIES: usize = 10_000;
/// Address ranges one debugging entry may list.
const MAX_DIE_RANGES: usize = 100_000;
/// Hops along `DW_AT_specification` and `DW_AT_abstract_origin`.
const MAX_HOPS: usize = 8;

/// Builds the index of the dSYM set at `set` (debug id `reference`) into `index`; returns its bytes.
pub fn build(
    set: &Path,
    index: &Path,
    uploaded_at_ms: i64,
    reference: &str,
    limits: Limits,
) -> Result<u64, String> {
    let deadline = Instant::now() + limits.time;
    let dwarf = sibling(index, "dwarf");
    let written = sibling(index, "building");
    let result = (|| {
        let mut out = File::create(&dwarf)
            .map_err(|error| format!("the dSYM can't be extracted: {error}"))?;
        extract(set, &mut out, limits)?;
        drop(out);
        let file =
            File::open(&dwarf).map_err(|error| format!("the dSYM can't be read: {error}"))?;
        // SAFETY: the file is this build's own, which nothing else writes while it is mapped.
        let map = unsafe { memmap2::Mmap::map(&file) }
            .map_err(|error| format!("the dSYM can't be read: {error}"))?;
        let builder = parse(&map, reference, deadline)?;
        let bytes = builder.write(&written, uploaded_at_ms)?;
        std::fs::rename(&written, index)
            .map_err(|error| format!("the index can't be written: {error}"))?;
        Ok(bytes)
    })();
    let _ = std::fs::remove_file(&dwarf);
    let _ = std::fs::remove_file(&written);
    result
}

fn sibling(index: &Path, suffix: &str) -> PathBuf {
    let mut name = index.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{suffix}"));
    index.with_file_name(name)
}

/// The decompressed payload, refusing to read past `limit` bytes.
struct Bounded<R> {
    inner: R,
    read: u64,
    limit: u64,
}

impl<R: Read> Read for Bounded<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let read = self.inner.read(buffer)?;
        self.read += read as u64;
        if self.read > self.limit {
            return Err(std::io::Error::other(format!(
                "decompressed data is larger than {} bytes",
                self.limit
            )));
        }
        Ok(read)
    }
}

/// Streams the `dwarf` member of a dSYM set's ZIP into `out`; returns its bytes.
fn extract(set: &Path, out: &mut impl Write, limits: Limits) -> Result<u64, String> {
    let file =
        File::open(set).map_err(|error| format!("the symbol set's file can't be read: {error}"))?;
    let (kind, payload) = container::payload(BufReader::new(file))?;
    if kind != container::APPLE_DSYM {
        return Err(format!("Invalid data type: {kind} expected AppleDsym"));
    }
    let mut zip = BufReader::new(Bounded {
        inner: payload,
        read: 0,
        limit: limits.decompressed,
    });
    let invalid = |why: &str| format!("the ZIP archive is invalid: {why}");
    let io = |error: std::io::Error| match error.kind() {
        std::io::ErrorKind::UnexpectedEof => invalid("it ends early"),
        _ => format!("the ZIP archive can't be read: {error}"),
    };
    for _ in 0..MAX_ENTRIES {
        let mut head = [0u8; 30];
        zip.read_exact(&mut head).map_err(io)?;
        if head[..4] != *b"PK\x03\x04" {
            return Err("the dSYM has no dwarf file".to_owned());
        }
        let short = |at: usize| u16::from_le_bytes([head[at], head[at + 1]]);
        let word = |at: usize| u32::from_le_bytes(head[at..at + 4].try_into().expect("4 bytes"));
        let (flags, method, crc, compressed, size) =
            (short(6), short(8), word(14), word(18), word(22));
        let mut name = vec![0u8; usize::from(short(26))];
        zip.read_exact(&mut name).map_err(io)?;
        std::io::copy(
            &mut (&mut zip).take(u64::from(short(28))),
            &mut std::io::sink(),
        )
        .map_err(io)?;
        if flags & 1 != 0 {
            return Err(invalid("an entry is encrypted"));
        }
        let described = flags & 8 != 0;
        if compressed == u32::MAX || size == u32::MAX {
            return Err(invalid("ZIP64 entries aren't supported"));
        }
        let data = (&mut zip).take(if described {
            u64::MAX
        } else {
            u64::from(compressed)
        });
        if name != b"dwarf" {
            match (method, described) {
                (8, _) => std::io::copy(
                    &mut flate2::bufread::DeflateDecoder::new(data),
                    &mut std::io::sink(),
                ),
                (0, false) => std::io::copy(&mut { data }, &mut std::io::sink()),
                _ => return Err(invalid("an entry before the dwarf file can't be skipped")),
            }
            .map_err(io)?;
            if described {
                let mut descriptor = [0u8; 16];
                zip.read_exact(&mut descriptor[..12]).map_err(io)?;
                if descriptor[..4] == *b"PK\x07\x08" {
                    zip.read_exact(&mut descriptor[12..]).map_err(io)?;
                }
            }
            continue;
        }
        let mut hasher = flate2::Crc::new();
        let mut copied = 0u64;
        let mut reader: Box<dyn Read> = match method {
            8 => Box::new(flate2::bufread::DeflateDecoder::new(data)),
            0 if !described => Box::new(data),
            _ => {
                return Err(invalid(&format!(
                    "compression method {method} isn't supported"
                )));
            }
        };
        let mut buffer = vec![0u8; 256 * 1024];
        loop {
            let read = reader.read(&mut buffer).map_err(io)?;
            if read == 0 {
                break;
            }
            copied += read as u64;
            if copied > limits.extracted {
                return Err(format!(
                    "the dwarf file is larger than {} bytes",
                    limits.extracted
                ));
            }
            hasher.update(&buffer[..read]);
            out.write_all(&buffer[..read])
                .map_err(|error| format!("the dSYM can't be extracted: {error}"))?;
        }
        if !described && (copied != u64::from(size) || hasher.sum() != crc) {
            return Err(invalid("the dwarf file doesn't match its size or checksum"));
        }
        return Ok(copied);
    }
    Err(invalid("too many entries"))
}

/// The Mach-O slice of `data` whose UUID is `reference`, else the arm64 one, else the first.
fn slice<'a>(data: &'a [u8], reference: &str) -> Result<&'a [u8], String> {
    let invalid = |error: object::Error| format!("{error}");
    let arches: Vec<&[u8]> = match object::FileKind::parse(data).map_err(invalid)? {
        object::FileKind::MachOFat32 => object::read::macho::MachOFatFile32::parse(data)
            .map_err(invalid)?
            .arches()
            .iter()
            .map(|arch| object::read::macho::FatArch::data(arch, data))
            .collect::<Result<_, _>>()
            .map_err(invalid)?,
        object::FileKind::MachOFat64 => object::read::macho::MachOFatFile64::parse(data)
            .map_err(invalid)?
            .arches()
            .iter()
            .map(|arch| object::read::macho::FatArch::data(arch, data))
            .collect::<Result<_, _>>()
            .map_err(invalid)?,
        object::FileKind::MachO32 | object::FileKind::MachO64 => return Ok(data),
        other => return Err(format!("{other:?} isn't Mach-O")),
    };
    let wanted = uuid::Uuid::parse_str(reference).ok();
    fn parsed<'a>(arch: &&'a [u8]) -> Option<object::File<'a>> {
        object::File::parse(*arch).ok()
    }
    arches
        .iter()
        .find(|arch| {
            parsed(arch).and_then(|file| file.mach_uuid().ok().flatten())
                == wanted.map(|wanted| *wanted.as_bytes())
        })
        .or_else(|| {
            arches.iter().find(|arch| {
                parsed(arch)
                    .is_some_and(|file| file.architecture() == object::Architecture::Aarch64)
            })
        })
        .or(arches.first())
        .copied()
        .ok_or_else(|| "a fat file without slices".to_owned())
}

type Reader<'a> = EndianSlice<'a, RunTimeEndian>;

/// Reads a debug file into a builder: DWARF first, then the symbol table where DWARF has nothing.
fn parse(data: &[u8], reference: &str, deadline: Instant) -> Result<Builder, String> {
    let data = slice(data, reference)?;
    let file = object::File::parse(data).map_err(|error| format!("{error}"))?;
    // A dSYM keeps the `__TEXT` segment's load address, which `relative_address_base` doesn't read for Mach-O.
    let base = file
        .segments()
        .find(|segment| segment.name().ok().flatten() == Some("__TEXT"))
        .map_or_else(|| file.relative_address_base(), |segment| segment.address());
    let endian = if file.is_little_endian() {
        RunTimeEndian::Little
    } else {
        RunTimeEndian::Big
    };
    let dwarf = gimli::Dwarf::load(|id: gimli::SectionId| -> Result<Reader<'_>, String> {
        let bytes = match file.section_by_name(id.name()) {
            Some(section) => section.data().map_err(|error| format!("{error}"))?,
            None => &[],
        };
        Ok(EndianSlice::new(bytes, endian))
    })?;
    let mut builder = Builder::default();
    let mut units = dwarf.units();
    let mut first_error = None;
    loop {
        if Instant::now() >= deadline {
            return Err(TIMED_OUT.to_owned());
        }
        let header = match units.next() {
            Ok(Some(header)) => header,
            Ok(None) => break,
            Err(error) => {
                first_error.get_or_insert(error.to_string());
                break;
            }
        };
        let read = dwarf
            .unit(header)
            .map_err(Failure::from)
            .and_then(|unit| read_unit(&dwarf, &unit, base, &mut builder, deadline));
        match read {
            Ok(()) => {}
            Err(Failure::Unit(error)) => {
                first_error.get_or_insert(error);
            }
            Err(Failure::Stop(error)) => return Err(error),
        }
    }
    symbols(&file, base, &mut builder)?;
    if builder.is_empty() {
        return Err(first_error.unwrap_or_else(|| "no functions".to_owned()));
    }
    Ok(builder)
}

const TIMED_OUT: &str = "reading the dSYM took too long";

/// Why a unit was not read: its DWARF (the next unit is read), or a bound (the build stops).
enum Failure {
    Unit(String),
    Stop(String),
}

impl From<gimli::Error> for Failure {
    fn from(error: gimli::Error) -> Self {
        Self::Unit(error.to_string())
    }
}

impl From<String> for Failure {
    fn from(error: String) -> Self {
        Self::Stop(error)
    }
}

/// A subprogram or inlined subroutine with code: where its name is, its ranges and its call site.
struct Node {
    origin: UnitOffset,
    ranges: Vec<(u64, u64)>,
    call: (Option<u64>, u32),
    parent: Option<usize>,
}

/// What a subprogram entry says of its name.
#[derive(Default)]
struct Info {
    name: Option<String>,
    linkage: Option<String>,
    origin: Option<UnitOffset>,
    params: Vec<String>,
}

fn read_unit(
    dwarf: &gimli::Dwarf<Reader<'_>>,
    unit: &gimli::Unit<Reader<'_>>,
    base: u64,
    builder: &mut Builder,
    deadline: Instant,
) -> Result<(), Failure> {
    let text = |value: AttributeValue<Reader<'_>>| {
        dwarf
            .attr_string(unit, value)
            .ok()
            .map(|text| text.to_string_lossy().into_owned())
    };
    let comp_dir = unit
        .comp_dir
        .map(|dir| dir.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut files: HashMap<u64, String> = HashMap::new();
    let mut lines: Vec<(u64, u64, u64, u32)> = Vec::new();
    if let Some(program) = unit.line_program.clone() {
        let header = program.header();
        let first = if header.version() >= 5 { 0 } else { 1 };
        for index in first..first + header.file_names().len() as u64 {
            let Some(entry) = header.file(index) else {
                continue;
            };
            let Some(name) = text(entry.path_name()) else {
                continue;
            };
            let path = if name.starts_with('/') {
                name
            } else {
                let dir = entry.directory(header).and_then(text).unwrap_or_default();
                let dir = if dir.starts_with('/') || comp_dir.is_empty() {
                    dir
                } else if dir.is_empty() {
                    comp_dir.clone()
                } else {
                    format!("{comp_dir}/{dir}")
                };
                if dir.is_empty() {
                    name
                } else {
                    format!("{}/{name}", dir.trim_end_matches('/'))
                }
            };
            files.insert(index, path);
        }
        let mut rows = program.rows();
        let mut previous: Option<(u64, u64, u32)> = None;
        let mut count = 0usize;
        while let Some((_, row)) = rows.next_row()? {
            count += 1;
            if count.is_multiple_of(65_536) && Instant::now() > deadline {
                return Err(Failure::Stop(TIMED_OUT.to_owned()));
            }
            if let Some((start, file, line)) = previous.take()
                && row.address() > start
            {
                lines.push((start, row.address(), file, line));
            }
            if !row.end_sequence() {
                let line = row
                    .line()
                    .map_or(0, |line| u32::try_from(line.get()).unwrap_or(0));
                previous = Some((row.address(), row.file_index(), line));
            }
        }
    }
    lines.sort_by_key(|line| line.0);

    let mut lang = None;
    let mut scopes: Vec<(isize, String)> = Vec::new();
    let mut code: Vec<(isize, usize)> = Vec::new();
    let mut subprograms: Vec<(isize, UnitOffset)> = Vec::new();
    let mut infos: HashMap<UnitOffset, Info> = HashMap::new();
    let mut nodes: Vec<Node> = Vec::new();
    let mut cursor = unit.entries();
    let mut count = 0usize;
    while let Some(entry) = cursor.next_dfs()? {
        count += 1;
        if count.is_multiple_of(65_536) && Instant::now() > deadline {
            return Err(Failure::Stop(TIMED_OUT.to_owned()));
        }
        let depth = entry.depth();
        scopes.retain(|scope| scope.0 < depth);
        code.retain(|node| node.0 < depth);
        subprograms.retain(|subprogram| subprogram.0 < depth);
        let name = entry.attr_value(gimli::DW_AT_name).and_then(text);
        // Only references within the unit are followed (Swift writes `DW_FORM_ref_addr` for them too).
        let reference = |attribute| match entry.attr_value(attribute) {
            Some(AttributeValue::UnitRef(offset)) => Some(offset),
            Some(AttributeValue::DebugInfoRef(offset)) => offset.to_unit_offset(&unit.header),
            _ => None,
        };
        let ranges = |builder_ranges: &mut Vec<(u64, u64)>| -> Result<(), Failure> {
            let mut iter = dwarf.die_ranges(unit, entry)?;
            while let Some(range) = iter.next()? {
                if builder_ranges.len() >= MAX_DIE_RANGES {
                    break;
                }
                if range.begin < range.end && range.begin >= base && (range.begin > 0 || base > 0) {
                    builder_ranges.push((range.begin, range.end));
                }
            }
            Ok(())
        };
        match entry.tag() {
            gimli::DW_TAG_compile_unit | gimli::DW_TAG_partial_unit => {
                if let Some(AttributeValue::Language(language)) =
                    entry.attr_value(gimli::DW_AT_language)
                {
                    lang = Some(language);
                }
            }
            gimli::DW_TAG_structure_type
            | gimli::DW_TAG_class_type
            | gimli::DW_TAG_union_type
            | gimli::DW_TAG_enumeration_type
            | gimli::DW_TAG_interface_type
            | gimli::DW_TAG_namespace => {
                if let Some(name) = name {
                    scopes.push((depth, name));
                }
            }
            gimli::DW_TAG_subprogram => {
                let separator = separator(lang);
                let qualified = name.map(|name| {
                    let mut parts: Vec<&str> =
                        scopes.iter().map(|scope| scope.1.as_str()).collect();
                    parts.push(&name);
                    parts.join(separator)
                });
                let linkage = entry
                    .attr_value(gimli::DW_AT_linkage_name)
                    .or_else(|| entry.attr_value(gimli::DW_AT_MIPS_linkage_name))
                    .and_then(text);
                infos.insert(
                    entry.offset(),
                    Info {
                        name: qualified,
                        linkage,
                        origin: reference(gimli::DW_AT_specification)
                            .or_else(|| reference(gimli::DW_AT_abstract_origin)),
                        params: Vec::new(),
                    },
                );
                subprograms.push((depth, entry.offset()));
                let mut found = Vec::new();
                ranges(&mut found)?;
                if !found.is_empty() {
                    nodes.push(Node {
                        origin: entry.offset(),
                        ranges: found,
                        call: (None, 0),
                        parent: None,
                    });
                    code.push((depth, nodes.len() - 1));
                }
            }
            gimli::DW_TAG_inlined_subroutine => {
                let (Some(origin), Some(&(_, parent))) =
                    (reference(gimli::DW_AT_abstract_origin), code.last())
                else {
                    continue;
                };
                let mut found = Vec::new();
                ranges(&mut found)?;
                if found.is_empty() {
                    continue;
                }
                let number = |attribute| match entry.attr_value(attribute) {
                    Some(AttributeValue::Udata(value)) => Some(value),
                    Some(AttributeValue::Data1(value)) => Some(u64::from(value)),
                    Some(AttributeValue::Data2(value)) => Some(u64::from(value)),
                    Some(AttributeValue::Data4(value)) => Some(u64::from(value)),
                    Some(AttributeValue::Data8(value)) => Some(value),
                    Some(AttributeValue::FileIndex(value)) => Some(value),
                    _ => None,
                };
                let line = number(gimli::DW_AT_call_line)
                    .and_then(|line| u32::try_from(line).ok())
                    .unwrap_or(0);
                nodes.push(Node {
                    origin,
                    ranges: found,
                    call: (number(gimli::DW_AT_call_file), line),
                    parent: Some(parent),
                });
                code.push((depth, nodes.len() - 1));
            }
            gimli::DW_TAG_formal_parameter => {
                let artificial = matches!(
                    entry.attr_value(gimli::DW_AT_artificial),
                    Some(AttributeValue::Flag(true))
                );
                if let (Some(&(at, offset)), Some(name), false) =
                    (subprograms.last(), name, artificial)
                    && at == depth - 1
                    && let Some(info) = infos.get_mut(&offset)
                    && info.params.len() < 64
                {
                    info.params.push(name);
                }
            }
            _ => {}
        }
    }

    let mut tables = Tables {
        infos,
        functions: HashMap::new(),
        outer: vec![None; nodes.len()],
        files,
        swift: lang == Some(gimli::DW_LANG_Swift),
    };
    let depths: Vec<usize> = (0..nodes.len()).map(|node| depth(&nodes, node)).collect();
    let mut pieces: Vec<(u64, u64, usize)> = Vec::new();
    for (index, node) in nodes.iter().enumerate() {
        for &(start, end) in &node.ranges {
            pieces.push((start, end, index));
        }
    }
    pieces.sort_by_key(|piece| (piece.0, depths[piece.2]));
    let mut points: Vec<u64> = Vec::with_capacity(pieces.len() * 2 + lines.len() * 2);
    for piece in &pieces {
        points.extend([piece.0, piece.1]);
    }
    for line in &lines {
        points.extend([line.0, line.1]);
    }
    points.sort_unstable();
    points.dedup();
    // A sweep over every boundary: the deepest node covering a piece, and the line row it is on.
    let mut active: Vec<(u64, usize)> = Vec::new();
    let mut next_piece = 0;
    let mut next_line = 0;
    for (count, pair) in points.windows(2).enumerate() {
        if count % 65_536 == 65_535 && Instant::now() > deadline {
            return Err(Failure::Stop(TIMED_OUT.to_owned()));
        }
        let (start, end) = (pair[0], pair[1]);
        while next_piece < pieces.len() && pieces[next_piece].0 <= start {
            active.push((pieces[next_piece].1, pieces[next_piece].2));
            next_piece += 1;
        }
        active.retain(|piece| piece.0 > start);
        while next_line < lines.len() && lines[next_line].1 <= start {
            next_line += 1;
        }
        let Some(&(_, node)) = active.iter().max_by_key(|piece| depths[piece.1]) else {
            continue;
        };
        let (file, line) = lines
            .get(next_line)
            .filter(|line| line.0 <= start)
            .map_or((None, 0), |line| (Some(line.2), line.3));
        let parent = tables.chain(builder, &nodes, node)?;
        let function = tables.function(builder, nodes[node].origin)?;
        let path = file
            .and_then(|file| tables.files.get(&file))
            .map(String::as_str);
        let location = builder.location(function, path, line, parent)?;
        builder.range(start - base, end - base, location)?;
    }
    Ok(())
}

/// Inline levels above a node, at most one past [`MAX_DEPTH`].
fn depth(nodes: &[Node], mut node: usize) -> usize {
    let mut depth = 0;
    while let Some(parent) = nodes[node].parent {
        depth += 1;
        node = parent;
        if depth > MAX_DEPTH {
            break;
        }
    }
    depth
}

/// A unit's names, files, and the locations already made for its functions and callers.
struct Tables {
    infos: HashMap<UnitOffset, Info>,
    functions: HashMap<UnitOffset, u32>,
    outer: Vec<Option<Option<Location>>>,
    files: HashMap<u64, String>,
    swift: bool,
}

impl Tables {
    fn function(&mut self, builder: &mut Builder, origin: UnitOffset) -> Result<u32, String> {
        if let Some(id) = self.functions.get(&origin) {
            return Ok(*id);
        }
        let (name, linkage) = display(&self.infos, origin, self.swift);
        let id = builder.function(&name, linkage.as_deref())?;
        self.functions.insert(origin, id);
        Ok(id)
    }

    /// The location of the call sites around `node`, outermost first: what its own level hangs from.
    fn chain(
        &mut self,
        builder: &mut Builder,
        nodes: &[Node],
        node: usize,
    ) -> Result<Option<Location>, String> {
        let mut path = vec![node];
        while let Some(parent) = nodes[*path.last().expect("not empty")].parent {
            if path.len() >= MAX_DEPTH {
                break;
            }
            path.push(parent);
        }
        path.reverse();
        let mut parent: Option<Location> = None;
        for pair in path.windows(2) {
            if let Some(known) = self.outer[pair[1]] {
                parent = known;
                continue;
            }
            let (file, line) = nodes[pair[1]].call;
            let function = self.function(builder, nodes[pair[0]].origin)?;
            let path = file
                .and_then(|file| self.files.get(&file))
                .map(String::as_str);
            parent = Some(builder.location(function, path, line, parent)?);
            self.outer[pair[1]] = Some(parent);
        }
        Ok(parent)
    }
}

/// `.` between Swift's scopes, `::` between C++'s and Rust's.
fn separator(lang: Option<gimli::DwLang>) -> &'static str {
    match lang {
        Some(gimli::DW_LANG_Swift) => ".",
        _ => "::",
    }
}

/// The qualified name and linkage name of a function, through its specification and origin; a
/// Swift function's parameter names follow it as Swift writes labels (`checkOut()`, `pay(amount:)`).
fn display(
    infos: &HashMap<UnitOffset, Info>,
    origin: UnitOffset,
    swift: bool,
) -> (String, Option<String>) {
    let mut name: Option<&str> = None;
    let mut linkage: Option<&str> = None;
    let mut params: Option<&[String]> = None;
    let mut at = Some(origin);
    for _ in 0..MAX_HOPS {
        let Some(info) = at.and_then(|offset| infos.get(&offset)) else {
            break;
        };
        name = info.name.as_deref().or(name);
        linkage = linkage.or(info.linkage.as_deref());
        if params.is_none() && !info.params.is_empty() {
            params = Some(&info.params);
        }
        at = info.origin;
    }
    let mangled_swift = linkage.is_some_and(|linkage| {
        ["$s", "_$s", "$S", "_$S", "_T0"]
            .iter()
            .any(|prefix| linkage.starts_with(prefix))
    });
    let name = match (name, swift && mangled_swift) {
        (Some(name), true) => {
            let params = params.unwrap_or_default();
            let base = name.rsplit_once('.').map_or(name, |(_, base)| base);
            let labels = swift_labels(linkage.unwrap_or_default(), base, params.len())
                .unwrap_or_else(|| params.to_vec());
            let labels: String = labels.iter().map(|label| format!("{label}:")).collect();
            format!("{name}({labels})")
        }
        (Some(name), false) => name.to_owned(),
        (None, _) => linkage.unwrap_or("?").to_owned(),
    };
    (name, linkage.map(str::to_owned))
}

/// The argument labels of a Swift function with `count` parameters, from the label list after `name` in
/// its mangled name (`y` when none has one); `None` when that list uses word substitutions.
fn swift_labels(linkage: &str, name: &str, count: usize) -> Option<Vec<String>> {
    if count == 0 {
        return Some(Vec::new());
    }
    let needle = format!("{}{name}", name.len());
    let at = linkage
        .match_indices(&needle)
        .map(|(at, _)| at)
        .find(|&at| !linkage[..at].ends_with(|c: char| c.is_ascii_digit()))?;
    let mut rest = &linkage.as_bytes()[at + needle.len()..];
    if rest.first() == Some(&b'y') {
        return Some(vec!["_".to_owned(); count]);
    }
    let mut labels = Vec::with_capacity(count);
    for _ in 0..count {
        if let Some(after) = rest.strip_prefix(b"_") {
            labels.push("_".to_owned());
            rest = after;
            continue;
        }
        let digits = rest.iter().take_while(|byte| byte.is_ascii_digit()).count();
        if digits == 0 || rest[0] == b'0' {
            return None;
        }
        let length: usize = std::str::from_utf8(&rest[..digits]).ok()?.parse().ok()?;
        let label = rest.get(digits..digits.checked_add(length)?)?;
        labels.push(String::from_utf8(label.to_vec()).ok()?);
        rest = &rest[digits + length..];
    }
    Some(labels)
}

/// Functions of the symbol table, each up to the next symbol or its section's end, where DWARF has none.
fn symbols(file: &object::File<'_>, base: u64, builder: &mut Builder) -> Result<(), String> {
    let mut found: Vec<(u64, u64, &str)> = Vec::new();
    for symbol in file.symbols() {
        if symbol.kind() != object::SymbolKind::Text || !symbol.is_definition() {
            continue;
        }
        let (Ok(name), Some(index)) = (symbol.name(), symbol.section_index()) else {
            continue;
        };
        let Ok(section) = file.section_by_index(index) else {
            continue;
        };
        let end = section.address().saturating_add(section.size());
        if symbol.address() < base.max(section.address())
            || symbol.address() >= end
            || name.is_empty()
        {
            continue;
        }
        found.push((symbol.address(), end, name));
    }
    found.sort_by_key(|symbol| symbol.0);
    found.dedup_by_key(|symbol| symbol.0);
    for (at, symbol) in found.iter().enumerate() {
        let end = found
            .get(at + 1)
            .map_or(symbol.1, |next| next.0.min(symbol.1));
        let name = symbol.2.strip_prefix('_').unwrap_or(symbol.2);
        let function = builder.function(name, Some(name))?;
        let location = builder.location(function, None, 0, None)?;
        builder.fallback(symbol.0 - base, end - base, location)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::*;
    use crate::errors::native::{Index, Symbol};

    /// `tests/fixtures/dsym`: `Shop.swift` at -Onone -g, `fee.c` at -O1 -g, `legacy.c` without -g; see the report.
    const DWARF: &[u8] = include_bytes!("../../tests/fixtures/dsym/shop.dwarf");
    const UUID: &str = "CC0BB073-860F-37F7-8D88-5CA66DD237DA";

    /// A ZIP entry as PostHog's CLI writes one: deflated, sizes and checksum in its header.
    fn entry(name: &str, data: &[u8]) -> Vec<u8> {
        let mut encoder =
            flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(data).unwrap();
        let deflated = encoder.finish().unwrap();
        let mut crc = flate2::Crc::new();
        crc.update(data);
        let mut out = b"PK\x03\x04".to_vec();
        for half in [20u16, 0, 8, 0, 0] {
            out.extend(half.to_le_bytes());
        }
        for word in [crc.sum(), deflated.len() as u32, data.len() as u32] {
            out.extend(word.to_le_bytes());
        }
        out.extend((name.len() as u16).to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out.extend(name.as_bytes());
        out.extend(deflated);
        out
    }

    fn container(zip: Vec<u8>) -> Vec<u8> {
        posthog_symbol_data::write_symbol_data(posthog_symbol_data::AppleDsym { data: zip })
            .unwrap()
    }

    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn scratch() -> Scratch {
        let dir = std::env::temp_dir().join(format!("oxtrail-dsym-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }

    /// Builds `bytes` as a stored set; returns the outcome and the index when one was written.
    fn try_build(
        dir: &Scratch,
        bytes: &[u8],
        limits: Limits,
    ) -> (Result<u64, String>, Option<Index>) {
        let set = dir.0.join("set");
        let index = dir.0.join("set.index");
        std::fs::write(&set, bytes).unwrap();
        let _ = std::fs::remove_file(&index);
        let built = build(&set, &index, 7, UUID, limits);
        let leftovers: Vec<_> = std::fs::read_dir(&dir.0)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name != "set" && name != "set.index")
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        (built, Index::open(&index, 7))
    }

    fn names(levels: &[Symbol]) -> Vec<(&str, Option<&str>, u32)> {
        levels
            .iter()
            .map(|level| (level.name.as_str(), level.path.as_deref(), level.line))
            .collect()
    }

    #[test]
    fn a_cli_dsym_resolves_swift_inlined_c_and_symbol_table_functions() {
        let dir = scratch();
        let (built, index) = try_build(&dir, &container(entry("dwarf", DWARF)), Limits::default());
        let bytes = built.unwrap();
        let index = index.unwrap();
        assert_eq!(
            bytes,
            std::fs::metadata(dir.0.join("set.index")).unwrap().len()
        );
        let at = |address: u64| index.lookup(address).unwrap();
        assert_eq!(
            names(&at(0x908)),
            [("Shop.checkOut(_:)", Some("/fixture/Shop.swift"), 4)]
        );
        assert_eq!(
            at(0x908)[0].mangled.as_deref(),
            Some("$s11ShopFixture0A0O8checkOutyS2iFZ")
        );
        assert_eq!(
            names(&at(0xa0c)),
            [("Shop.pay(amount:for:)", Some("/fixture/Shop.swift"), 9)]
        );
        assert_eq!(names(&at(0x720))[0].0, "main");
        assert_eq!(
            names(&at(0xa44)),
            [
                ("surcharge", Some("/fixture/fee.c"), 2),
                ("fee", Some("/fixture/fee.c"), 7),
            ]
        );
        assert_eq!(names(&at(0xa4c)), [("fee", Some("/fixture/fee.c"), 7)]);
        assert_eq!(names(&at(0xa58)), [("legacyFee", None, 0)]);
        assert_eq!(at(0xa58)[0].mangled.as_deref(), Some("legacyFee"));
        assert!(at(0x10).is_empty());
        assert!(at(0x1_0000_0000).is_empty());
    }

    #[test]
    fn swift_labels_come_from_the_mangled_name() {
        let labels = |linkage, name, count| swift_labels(linkage, name, count);
        assert_eq!(
            labels("$s11ShopFixture0A0O8checkOutyyFZ", "checkOut", 0),
            Some(vec![])
        );
        assert_eq!(
            labels("$s11ShopFixture0A0O8checkOutyS2iFZ", "checkOut", 1),
            Some(vec!["_".to_owned()])
        );
        assert_eq!(
            labels("$s11ShopFixture0A0O3pay6amount3forS2i_SitFZ", "pay", 2),
            Some(vec!["amount".to_owned(), "for".to_owned()])
        );
        assert_eq!(
            labels("$s4main3pay_3forySi_SitF", "pay", 2),
            Some(vec!["_".to_owned(), "for".to_owned()])
        );
        assert_eq!(
            labels("$s4main13pay3forySiF", "pay", 1),
            None,
            "13pay is not 3pay"
        );
        assert_eq!(
            labels("$s4main3pay0a3ForySiF", "pay", 1),
            None,
            "word substitutions"
        );
        assert_eq!(labels("$s4main3pay9", "pay", 1), None, "cut short");
    }

    #[test]
    fn truncated_corrupted_or_oversized_uploads_fail_with_a_reason() {
        let dir = scratch();
        let good = container(entry("dwarf", DWARF));
        let fails = |bytes: &[u8], limits: Limits| {
            let (built, index) = try_build(&dir, bytes, limits);
            assert!(index.is_none(), "{built:?}");
            built.unwrap_err()
        };
        for cut in [10, 40, good.len() / 2, good.len() - 5] {
            assert!(
                !fails(&good[..cut], Limits::default()).is_empty(),
                "cut at {cut}"
            );
        }
        let mut flipped = entry("dwarf", DWARF);
        let at = flipped.len() / 2;
        flipped[at] ^= 0xff;
        let reason = fails(&container(flipped), Limits::default());
        assert!(reason.contains("ZIP"), "{reason}");
        let mut header = DWARF.to_vec();
        header[..4].copy_from_slice(b"\0\0\0\0");
        let reason = fails(&container(entry("dwarf", &header)), Limits::default());
        assert_eq!(reason, "Unknown file magic");
        let other = posthog_symbol_data::write_symbol_data(posthog_symbol_data::HermesMap {
            sourcemap: "{}".to_owned(),
        })
        .unwrap();
        assert!(fails(&other, Limits::default()).contains("expected AppleDsym"));
        let mut plist = entry("Info.plist", b"x");
        plist.extend(b"PK\x01\x02");
        plist.extend([0u8; 26]);
        assert_eq!(
            fails(&container(plist), Limits::default()),
            "the dSYM has no dwarf file"
        );

        let size = DWARF.len() as u64;
        let at_limit = Limits {
            extracted: size,
            ..Limits::default()
        };
        assert!(try_build(&dir, &good, at_limit).0.is_ok());
        let past = Limits {
            extracted: size - 1,
            ..Limits::default()
        };
        assert_eq!(
            fails(&good, past),
            format!("the dwarf file is larger than {} bytes", size - 1)
        );
        let zip = entry("dwarf", DWARF).len() as u64;
        let at_limit = Limits {
            decompressed: zip,
            ..Limits::default()
        };
        assert!(try_build(&dir, &good, at_limit).0.is_ok());
        let past = Limits {
            decompressed: zip - 1,
            ..Limits::default()
        };
        assert!(fails(&good, past).contains(&format!("larger than {} bytes", zip - 1)));
        let none = Limits {
            time: Duration::ZERO,
            ..Limits::default()
        };
        assert_eq!(fails(&good, none), TIMED_OUT);
    }

    /// A deterministic sweep in place of fuzzing: every 512th window of the file overwritten, built and looked up.
    #[test]
    fn damaged_debug_files_build_or_fail_without_panicking() {
        let dir = scratch();
        let mut outcomes = [0, 0];
        for start in (0..DWARF.len()).step_by(512) {
            for fill in [0x00, 0xff, 0xa5] {
                let mut damaged = DWARF.to_vec();
                let end = (start + 256).min(damaged.len());
                damaged[start..end].fill(fill);
                let (built, index) = try_build(
                    &dir,
                    &container(entry("dwarf", &damaged)),
                    Limits::default(),
                );
                outcomes[usize::from(built.is_ok())] += 1;
                if let Some(index) = index {
                    for address in (0..0x1000).step_by(4) {
                        let _ = index.lookup(address);
                    }
                }
            }
        }
        assert!(outcomes[0] > 0 && outcomes[1] > 0, "{outcomes:?}");
    }

    #[test]
    fn entries_before_the_dwarf_file_are_skipped_and_bounded() {
        let dir = scratch();
        let mut zip = entry("Info.plist", b"<plist/>");
        zip.extend(entry("dwarf", DWARF));
        assert!(
            try_build(&dir, &container(zip), Limits::default())
                .0
                .is_ok()
        );
        let mut many = Vec::new();
        for _ in 0..MAX_ENTRIES {
            many.extend(entry("x", b""));
        }
        many.extend(entry("dwarf", DWARF));
        assert!(
            try_build(&dir, &container(many), Limits::default())
                .0
                .unwrap_err()
                .contains("too many entries")
        );
    }
}
