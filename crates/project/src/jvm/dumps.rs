use super::{Row, Section};
use anyhow::{Result, anyhow, bail, ensure};
use std::{
    cmp::Reverse,
    collections::BTreeMap,
    fs::File,
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    sync::atomic::{AtomicBool, Ordering},
};

const INVALID_HEAP: &str = "Invalid or truncated HPROF dump";
const UNSUPPORTED_HEAP: &str = "Unsupported HPROF format";
const INVALID_THREADS: &str = "Invalid or truncated HotSpot thread dump";
const MAX_SYMBOL: usize = 192;
const MAX_CLASSES: usize = 65_536;
const MAX_ROWS: usize = 32;
const MAX_LINE: usize = 64 * 1024;

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(!cancel.load(Ordering::Relaxed), "Canceled");
    Ok(())
}

fn heap_io(_: std::io::Error) -> anyhow::Error {
    anyhow!("Cannot read HPROF dump")
}

// HPROF uses big-endian records containing unframed sub-records. Every read,
// including skips over object values, must fit in the current record.
struct Hprof<'a> {
    input: BufReader<File>,
    cancel: &'a AtomicBool,
    position: u64,
    end: u64,
    length: u64,
    id_size: u64,
}

impl<'a> Hprof<'a> {
    fn open(mut file: File, cancel: &'a AtomicBool) -> Result<(Self, &'static str)> {
        check_cancel(cancel)?;
        file.rewind().map_err(heap_io)?;
        let length = file.metadata().map_err(heap_io)?.len();
        let mut reader = Self {
            input: BufReader::with_capacity(64 * 1024, file),
            cancel,
            position: 0,
            end: length,
            length,
            id_size: 0,
        };
        let version = match &reader.read::<19>()? {
            b"JAVA PROFILE 1.0.1\0" => "1.0.1",
            b"JAVA PROFILE 1.0.2\0" => "1.0.2",
            _ => bail!(UNSUPPORTED_HEAP),
        };
        reader.id_size = reader.u4()?;
        ensure!(matches!(reader.id_size, 4 | 8), INVALID_HEAP);
        reader.skip(8)?;
        Ok((reader, version))
    }

    fn remaining(&self) -> u64 {
        self.end - self.position
    }

    fn advance(&mut self, bytes: u64) -> Result<()> {
        check_cancel(self.cancel)?;
        ensure!(bytes <= self.remaining(), INVALID_HEAP);
        self.position += bytes;
        Ok(())
    }

    fn read<const SIZE: usize>(&mut self) -> Result<[u8; SIZE]> {
        self.advance(SIZE as u64)?;
        let mut bytes = [0; SIZE];
        self.input.read_exact(&mut bytes).map_err(heap_io)?;
        Ok(bytes)
    }

    fn skip(&mut self, bytes: u64) -> Result<()> {
        self.advance(bytes)?;
        self.input.seek_relative(bytes as i64).map_err(heap_io)
    }

    fn u1(&mut self) -> Result<u8> {
        Ok(u8::from_be_bytes(self.read()?))
    }

    fn u2(&mut self) -> Result<u16> {
        Ok(u16::from_be_bytes(self.read()?))
    }

    fn u4(&mut self) -> Result<u64> {
        Ok(u32::from_be_bytes(self.read()?) as u64)
    }

    fn id(&mut self) -> Result<u64> {
        if self.id_size == 4 {
            self.u4()
        } else {
            Ok(u64::from_be_bytes(self.read()?))
        }
    }

    fn record(&mut self) -> Result<Option<u8>> {
        ensure!(self.remaining() == 0, INVALID_HEAP);
        if self.position == self.length {
            return Ok(None);
        }

        self.end = self.length;
        let tag = self.u1()?;
        self.skip(4)?;
        let length = self.u4()?;
        ensure!(length <= self.remaining(), INVALID_HEAP);
        self.end = self.position + length;
        Ok(Some(tag))
    }

    fn field_width(&mut self) -> Result<u64> {
        match self.u1()? {
            2 => Ok(self.id_size),
            tag => Ok(primitive(tag)?.1),
        }
    }

    fn skip_class(&mut self) -> Result<()> {
        self.skip(7 * self.id_size + 8)?;
        // Constant pool entries start with a u2 index, static fields with a
        // name ID. Instance declarations carry types but no field values.
        for prefix in [2, self.id_size] {
            for _ in 0..self.u2()? {
                self.skip(prefix)?;
                let width = self.field_width()?;
                self.skip(width)?;
            }
        }
        for _ in 0..self.u2()? {
            self.skip(self.id_size)?;
            self.field_width()?;
        }
        Ok(())
    }

    fn read_objects(&mut self, heap: &mut Heap) -> Result<()> {
        let id_size = self.id_size;
        while self.remaining() > 0 {
            let tag = self.u1()?;
            let (kind, bytes) = match tag {
                0xff | 1..=8 => {
                    heap.roots += 1;
                    self.skip(match tag {
                        1 => 2 * id_size,
                        2 | 3 | 8 => id_size + 8,
                        4 | 6 => id_size + 4,
                        _ => id_size,
                    })?;
                    continue;
                }
                0x20 => {
                    heap.classes += 1;
                    self.skip_class()?;
                    continue;
                }
                0x21 => {
                    heap.instances += 1;
                    self.skip(id_size + 4)?;
                    (Kind::Class(self.id()?), self.u4()?)
                }
                0x22 => {
                    heap.object_arrays += 1;
                    self.skip(id_size + 4)?;
                    let elements = self.u4()?;
                    (Kind::Class(self.id()?), elements * id_size)
                }
                0x23 => {
                    heap.primitive_arrays += 1;
                    self.skip(id_size + 4)?;
                    let elements = self.u4()?;
                    let (name, width) = primitive(self.u1()?)?;
                    (Kind::Primitive(name), elements * width)
                }
                _ => bail!(UNSUPPORTED_HEAP),
            };
            self.skip(bytes)?;
            heap.payload += bytes;
            let bin = if heap.histogram.len() >= MAX_CLASSES && !heap.histogram.contains_key(&kind)
            {
                &mut heap.other
            } else {
                heap.histogram.entry(kind).or_default()
            };
            bin.objects += 1;
            bin.bytes += bytes;
        }
        Ok(())
    }

    fn scan(&mut self, version: &str) -> Result<Heap> {
        let mut heap = Heap::default();
        let mut segmented = false;
        let id_size = self.id_size;
        self.end = self.position;
        while let Some(tag) = self.record()? {
            let label = match tag {
                0x01 => {
                    ensure!(self.remaining() >= id_size, INVALID_HEAP);
                    self.skip(self.remaining())?;
                    "UTF8"
                }
                0x02 => {
                    self.skip(4)?;
                    let class = self.id()?;
                    self.skip(4)?;
                    let name = self.id()?;
                    if heap.names.len() < MAX_CLASSES {
                        heap.names.insert(class, name);
                    }
                    "LOAD_CLASS"
                }
                0x03 => {
                    self.skip(4)?;
                    "UNLOAD_CLASS"
                }
                0x04 => {
                    self.skip(4 * id_size + 8)?;
                    "FRAME"
                }
                0x05 => {
                    self.skip(8)?;
                    let frames = self.u4()?;
                    self.skip(frames * id_size)?;
                    "TRACE"
                }
                0x06 => {
                    self.skip(30)?;
                    let sites = self.u4()?;
                    self.skip(sites * 25)?;
                    "ALLOC_SITES"
                }
                0x07 => {
                    self.skip(24)?;
                    "HEAP_SUMMARY"
                }
                0x0a => {
                    self.skip(4 * id_size + 8)?;
                    "START_THREAD"
                }
                0x0b => {
                    self.skip(4)?;
                    "END_THREAD"
                }
                0x0c | 0x1c => {
                    ensure!(
                        tag == 0x0c && !segmented || tag == 0x1c && version == "1.0.2",
                        INVALID_HEAP
                    );
                    self.read_objects(&mut heap)?;
                    heap.segments += 1;
                    segmented = tag == 0x1c;
                    if segmented {
                        "HEAP_DUMP_SEGMENT"
                    } else {
                        "HEAP_DUMP"
                    }
                }
                0x0d => {
                    self.skip(4)?;
                    let traces = self.u4()?;
                    self.skip(traces * 8)?;
                    "CPU_SAMPLES"
                }
                0x0e => {
                    self.skip(6)?;
                    "CONTROL_SETTINGS"
                }
                0x2c => {
                    ensure!(segmented, INVALID_HEAP);
                    segmented = false;
                    "HEAP_DUMP_END"
                }
                _ => bail!(UNSUPPORTED_HEAP),
            };
            *heap.records.entry(label).or_default() += 1;
        }
        ensure!(
            !segmented && (heap.classes != 0 || !heap.histogram.is_empty()),
            INVALID_HEAP
        );
        Ok(heap)
    }

    // HotSpot writes the symbol table before LOAD_CLASS. Revisit only the
    // names required by the highest-payload bins instead of retaining strings.
    fn resolve_names(&mut self, names: &mut BTreeMap<u64, String>) -> Result<()> {
        let mut unresolved = names.len();
        self.position = self.input.seek(SeekFrom::Start(31)).map_err(heap_io)?;
        self.end = self.position;
        while unresolved != 0
            && let Some(tag) = self.record()?
        {
            if tag == 1
                && let Some(name) = names.get_mut(&self.id()?)
                && name.is_empty()
            {
                if self.remaining() <= MAX_SYMBOL as u64 {
                    let mut buffer = [0; MAX_SYMBOL];
                    let bytes = &mut buffer[..self.remaining() as usize];
                    self.advance(bytes.len() as u64)?;
                    self.input.read_exact(bytes).map_err(heap_io)?;
                    if let Some(symbol) = class_symbol(bytes) {
                        *name = symbol;
                    }
                }
                unresolved -= 1;
            }
            self.skip(self.remaining())?;
        }
        Ok(())
    }
}

fn primitive(tag: u8) -> Result<(&'static str, u64)> {
    Ok(match tag {
        4 => ("boolean[]", 1),
        5 => ("char[]", 2),
        6 => ("float[]", 4),
        7 => ("double[]", 8),
        8 => ("byte[]", 1),
        9 => ("short[]", 2),
        10 => ("int[]", 4),
        11 => ("long[]", 8),
        _ => bail!(INVALID_HEAP),
    })
}

fn identifier(name: &str) -> bool {
    name.starts_with(|character: char| {
        character.is_ascii_alphabetic() || matches!(character, '_' | '$')
    }) && name
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$'))
}

fn class_symbol(bytes: &[u8]) -> Option<String> {
    let symbol = std::str::from_utf8(bytes).ok()?;
    let element = symbol.trim_start_matches('[');
    let dimensions = symbol.len() - element.len();
    let class = if dimensions == 0 {
        element
    } else {
        match element {
            "Z" => "boolean",
            "C" => "char",
            "F" => "float",
            "D" => "double",
            "B" => "byte",
            "S" => "short",
            "I" => "int",
            "J" => "long",
            _ => element.strip_prefix('L')?.strip_suffix(';')?,
        }
    };
    if dimensions > 32 || !class.split('/').all(identifier) {
        return None;
    }
    Some(class.replace('/', ".") + &"[]".repeat(dimensions))
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Class(u64),
    Primitive(&'static str),
}

#[derive(Default)]
struct Bin {
    objects: u64,
    bytes: u64,
}

#[derive(Default)]
struct Heap {
    records: BTreeMap<&'static str, u64>,
    names: BTreeMap<u64, u64>,
    histogram: BTreeMap<Kind, Bin>,
    other: Bin,
    segments: u64,
    roots: u64,
    classes: u64,
    instances: u64,
    object_arrays: u64,
    primitive_arrays: u64,
    payload: u64,
}

fn count(label: &str, value: u64) -> Row {
    Row::new(label, value.to_string())
}

pub(super) fn heap(file: File, cancel: &AtomicBool) -> Result<Vec<Section>> {
    let (mut reader, version) = Hprof::open(file, cancel)?;
    let heap = reader.scan(version)?;
    let overview = vec![
        Row::new("HPROF", version),
        count("ID size (bytes)", reader.id_size),
        count("Records", heap.records.values().sum()),
        count("Heap segments", heap.segments),
        count("GC roots", heap.roots),
        count("Class dumps", heap.classes),
        count("Instances", heap.instances),
        count("Object arrays", heap.object_arrays),
        count("Primitive arrays", heap.primitive_arrays),
        count("Object payload (bytes)", heap.payload),
    ];
    let records = heap
        .records
        .into_iter()
        .map(|(tag, total)| count(tag, total))
        .collect();
    let mut bins: Vec<_> = heap.histogram.into_iter().collect();
    bins.sort_unstable_by_key(|(kind, bin)| (Reverse(bin.bytes), Reverse(bin.objects), *kind));
    let mut symbols = BTreeMap::new();
    for (kind, _) in bins.iter().take(MAX_ROWS) {
        if let Kind::Class(id) = kind
            && let Some(name) = heap.names.get(id)
        {
            symbols.insert(*name, String::new());
        }
    }
    reader.resolve_names(&mut symbols)?;
    ensure!(
        reader.input.get_ref().metadata().map_err(heap_io)?.len() == reader.length,
        INVALID_HEAP
    );

    let mut histogram = vec![Row::new("Class", "Count / payload (bytes)")];
    let mut other = heap.other;
    for (index, (kind, bin)) in bins.into_iter().enumerate() {
        let symbol = match kind {
            Kind::Class(id) => heap
                .names
                .get(&id)
                .and_then(|id| symbols.get(id))
                .map(String::as_str),
            Kind::Primitive(name) => Some(name),
        };
        if index < MAX_ROWS
            && let Some(name) = symbol.filter(|name| !name.is_empty())
        {
            histogram.push(Row::new(name, format!("{} / {}", bin.objects, bin.bytes)));
        } else {
            other.objects += bin.objects;
            other.bytes += bin.bytes;
        }
    }
    if other.objects != 0 {
        histogram.push(Row::new(
            "Other",
            format!("{} / {}", other.objects, other.bytes),
        ));
    }
    check_cancel(cancel)?;
    Ok(vec![
        Section::new("Heap dump", overview),
        Section::new("Heap records", records),
        Section::new("Heap histogram", histogram),
    ])
}

fn method_symbol(frame: &str) -> Option<&str> {
    let method = match frame.split_once('/') {
        Some((module, method)) => {
            if module.is_empty()
                || !module
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_$@.-+".contains(&byte))
            {
                return None;
            }
            method.strip_prefix('/').unwrap_or(method)
        }
        None => frame,
    };
    let (class, name) = method.rsplit_once('.')?;
    (method.len() <= MAX_SYMBOL
        && class.split('.').all(identifier)
        && (identifier(name) || matches!(name, "<init>" | "<clinit>")))
    .then_some(method)
}

#[derive(Default, PartialEq, Eq)]
enum Entry {
    #[default]
    None,
    Native,
    AwaitingState,
    FirstFrame,
    Stack,
}

#[derive(Default)]
struct Threads {
    entry: Entry,
    states: BTreeMap<&'static str, u64>,
    top: BTreeMap<String, u64>,
    other: u64,
    frames: u64,
    monitors: u64,
    parking: u64,
    deadlocks: u64,
    pending_deadlocks: u64,
    full: bool,
    footer: bool,
}

impl Threads {
    fn line(&mut self, line: &str) -> Result<()> {
        if line == "Found one Java-level deadlock:" {
            ensure!(self.entry != Entry::AwaitingState, INVALID_THREADS);
            self.pending_deadlocks += 1;
            self.entry = Entry::None;
            return Ok(());
        }
        if let Some(total) = line.strip_prefix("Found ")
            && let Some(total) = total
                .strip_suffix(" deadlock.")
                .or_else(|| total.strip_suffix(" deadlocks."))
        {
            ensure!(
                self.pending_deadlocks != 0
                    && total.parse::<u64>().ok() == Some(self.pending_deadlocks),
                INVALID_THREADS
            );
            self.deadlocks += self.pending_deadlocks;
            self.pending_deadlocks = 0;
            return Ok(());
        }
        // The VM repeats the participating thread headers and stack frames
        // after the JNI footer. They must not count as additional threads.
        if self.pending_deadlocks != 0 {
            return Ok(());
        }
        if line.starts_with("Full thread dump ") {
            ensure!(!self.full && self.states.is_empty(), INVALID_THREADS);
            self.full = true;
            return Ok(());
        }
        if let Some(refs) = line
            .strip_prefix("JNI global refs:")
            .or_else(|| line.strip_prefix("JNI global references:"))
        {
            ensure!(
                !self.footer && self.entry != Entry::AwaitingState,
                INVALID_THREADS
            );
            let global = if let Some((global, weak)) = refs.split_once(", weak refs:") {
                ensure!(weak.trim().parse::<u64>().is_ok(), INVALID_THREADS);
                global
            } else {
                refs
            };
            ensure!(global.trim().parse::<u64>().is_ok(), INVALID_THREADS);
            self.footer = true;
            self.entry = Entry::None;
            return Ok(());
        }
        if let Some(header) = line.strip_prefix('"') {
            ensure!(
                !self.footer && self.entry != Entry::AwaitingState,
                INVALID_THREADS
            );
            let (_, attributes) = header
                .rsplit_once('"')
                .ok_or_else(|| anyhow!(INVALID_THREADS))?;
            self.entry = if attributes.trim().is_empty() || attributes.trim_start().starts_with('#')
            {
                Entry::AwaitingState
            } else {
                Entry::Native
            };
            return Ok(());
        }
        if let Some(state) = line.strip_prefix("java.lang.Thread.State:") {
            ensure!(
                matches!(self.entry, Entry::Native | Entry::AwaitingState),
                INVALID_THREADS
            );
            let state = state.trim();
            let state = match state.split_once(' ') {
                Some((state, detail)) => {
                    ensure!(
                        detail.starts_with('(') && detail.ends_with(')'),
                        INVALID_THREADS
                    );
                    state
                }
                None => state,
            };
            let state = [
                "NEW",
                "RUNNABLE",
                "BLOCKED",
                "WAITING",
                "TIMED_WAITING",
                "TERMINATED",
            ]
            .into_iter()
            .find(|candidate| *candidate == state)
            .ok_or_else(|| anyhow!(INVALID_THREADS))?;
            *self.states.entry(state).or_default() += 1;
            self.entry = Entry::FirstFrame;
        } else if matches!(self.entry, Entry::FirstFrame | Entry::Stack) {
            if let Some(frame) = line.strip_prefix("at ") {
                let (method, location) = frame
                    .split_once('(')
                    .ok_or_else(|| anyhow!(INVALID_THREADS))?;
                ensure!(
                    !method.is_empty() && location.ends_with(')'),
                    INVALID_THREADS
                );
                self.frames += 1;
                if self.entry == Entry::FirstFrame {
                    let symbol = method_symbol(method).unwrap_or("Unknown");
                    if let Some(total) = self.top.get_mut(symbol) {
                        *total += 1;
                    } else if self.top.len() < 4096 {
                        self.top.insert(symbol.to_owned(), 1);
                    } else {
                        self.other += 1;
                    }
                    self.entry = Entry::Stack;
                }
            } else if line.starts_with("- waiting to lock ")
                || line.starts_with("- waiting on ")
                || line.starts_with("- waiting to re-lock ")
            {
                self.monitors += 1;
            } else if line.starts_with("- parking to wait for ") {
                self.parking += 1;
            }
        }
        Ok(())
    }

    fn sections(self) -> Result<Vec<Section>> {
        ensure!(
            !self.states.is_empty()
                && self.pending_deadlocks == 0
                && self.entry != Entry::AwaitingState
                && (!self.full || self.footer),
            INVALID_THREADS
        );
        let overview = vec![
            count("Java threads", self.states.values().sum()),
            count("Stack frames", self.frames),
            count("Reported deadlocks", self.deadlocks),
            count("Monitor waits", self.monitors),
            count("Parking waits", self.parking),
        ];
        let states = self
            .states
            .into_iter()
            .map(|(name, total)| count(name, total))
            .collect();
        let mut sections = vec![
            Section::new("Thread dump", overview),
            Section::new("Thread states", states),
        ];
        let mut top: Vec<_> = self.top.into_iter().collect();
        top.sort_by_key(|(_, total)| Reverse(*total));
        let other = self.other
            + top
                .iter()
                .skip(MAX_ROWS)
                .map(|(_, total)| total)
                .sum::<u64>();
        let mut rows: Vec<_> = top
            .into_iter()
            .take(MAX_ROWS)
            .map(|(symbol, total)| count(&symbol, total))
            .collect();
        if other != 0 {
            rows.push(count("Other", other));
        }
        if !rows.is_empty() {
            sections.push(Section::new("Top frames", rows));
        }
        Ok(sections)
    }
}

pub(super) fn threads(mut file: File, cancel: &AtomicBool) -> Result<Vec<Section>> {
    check_cancel(cancel)?;
    let read_error = |_| anyhow!("Cannot read thread dump");
    file.rewind().map_err(read_error)?;
    // An actively appended log must not extend this inspection indefinitely.
    let length = file.metadata().map_err(read_error)?.len();
    let mut reader = BufReader::new(file.take(length));
    let mut summary = Threads::default();
    let mut bytes = Vec::new();
    loop {
        check_cancel(cancel)?;
        bytes.clear();
        let length = reader
            .by_ref()
            .take(MAX_LINE as u64 + 1)
            .read_until(b'\n', &mut bytes)
            .map_err(read_error)?;
        if length == 0 {
            break;
        }
        ensure!(length <= MAX_LINE, "Thread dump line too long");
        ensure!(!bytes.contains(&0), INVALID_THREADS);
        let line = std::str::from_utf8(&bytes).map_err(|_| anyhow!(INVALID_THREADS))?;
        summary.line(line.trim())?;
    }
    ensure!(reader.get_ref().limit() == 0, INVALID_THREADS);
    summary.sections()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn input(bytes: &[u8]) -> Result<File> {
        let mut file = tempfile::tempfile()?;
        file.write_all(bytes)?;
        Ok(file)
    }

    fn value<'a>(sections: &'a [Section], label: &str) -> Option<&'a str> {
        sections
            .iter()
            .flat_map(|section| &section.rows)
            .find(|row| row.label == label)
            .map(|row| row.value.as_str())
    }

    fn check_redaction(sections: &[Section]) {
        for row in sections.iter().flat_map(|section| &section.rows) {
            assert!(row.line.is_none());
            for text in [&row.label, &row.value] {
                assert!(!text.contains("sensitive"));
                assert!(!text.contains("0x"));
            }
        }
    }

    fn record(data: &mut Vec<u8>, tag: u8, bytes: &[u8]) {
        data.push(tag);
        data.extend([0; 4]);
        data.extend((bytes.len() as u32).to_be_bytes());
        data.extend(bytes);
    }

    fn segmented(name: &[u8]) -> Vec<u8> {
        let mut data = b"JAVA PROFILE 1.0.2\0".to_vec();
        data.extend(4u32.to_be_bytes());
        data.extend([0; 8]);
        record(&mut data, 1, b"\0\0\0\x01sensitive");
        record(&mut data, 1, &[&2u32.to_be_bytes()[..], name].concat());
        record(&mut data, 1, b"\0\0\0\x03[Ldemo/Example;");
        for id in [2u32, 3] {
            let load: Vec<_> = [id, id, 0, id]
                .into_iter()
                .flat_map(u32::to_be_bytes)
                .collect();
            record(&mut data, 2, &load);
        }

        let mut classes = vec![0xff, 0, 0, 0, 2, 0x20];
        classes.extend(2u32.to_be_bytes());
        classes.extend([0; 32]);
        classes.extend([0, 1, 0, 1, 8, 0]);
        classes.extend([0, 1, 0, 0, 0, 1, 2, 0, 0, 0, 0]);
        classes.extend([0, 1, 0, 0, 0, 1, 11]);
        record(&mut data, 0x1c, &classes);
        let mut objects = vec![0x21];
        objects.extend([4u32, 0, 2, 8].into_iter().flat_map(u32::to_be_bytes));
        objects.extend(b"hidden!!");
        objects.push(0x22);
        objects.extend([5u32, 0, 2, 3, 4, 4].into_iter().flat_map(u32::to_be_bytes));
        objects.push(0x23);
        objects.extend([6u32, 0, 2].into_iter().flat_map(u32::to_be_bytes));
        objects.push(11);
        objects.extend(b"sensitive-object");
        record(&mut data, 0x1c, &objects);
        record(&mut data, 0x2c, &[]);
        data
    }

    #[test]
    fn heap_counts_payload_without_values_or_unrelated_symbols() -> Result<()> {
        let cancel = AtomicBool::new(false);
        let result = heap(input(&segmented(b"demo/Example"))?, &cancel)?;
        assert_eq!(value(&result, "Heap segments"), Some("2"));
        assert_eq!(value(&result, "Class dumps"), Some("1"));
        assert_eq!(value(&result, "GC roots"), Some("1"));
        assert_eq!(value(&result, "Object payload (bytes)"), Some("32"));
        assert_eq!(value(&result, "demo.Example"), Some("1 / 8"));
        assert_eq!(value(&result, "demo.Example[]"), Some("1 / 8"));
        assert_eq!(value(&result, "long[]"), Some("1 / 16"));
        check_redaction(&result);

        let result = heap(input(&segmented(b"/sensitive/path"))?, &cancel)?;
        assert_eq!(value(&result, "Other"), Some("1 / 8"));
        check_redaction(&result);
        Ok(())
    }

    #[test]
    fn heap_validates_lengths_and_primitive_widths_for_eight_byte_ids() -> Result<()> {
        let mut header = b"JAVA PROFILE 1.0.1\0".to_vec();
        header.extend(8u32.to_be_bytes());
        header.extend([0; 8]);
        for (length, tag, valid) in [(2u32, 5, true), (u32::MAX, 11, false), (1, 2, false)] {
            let mut body = vec![0x23];
            body.extend(1u64.to_be_bytes());
            body.extend([0; 4]);
            body.extend(length.to_be_bytes());
            body.push(tag);
            body.extend([0; 4]);
            let mut data = header.clone();
            record(&mut data, 0x0c, &body);
            let result = heap(input(&data)?, &AtomicBool::new(false));
            if valid {
                assert_eq!(value(&result?, "char[]"), Some("1 / 4"));
            } else {
                assert!(result.is_err());
            }
        }
        Ok(())
    }

    #[test]
    fn heap_rejects_every_truncation_and_does_not_read_across_records() -> Result<()> {
        let data = segmented(b"sample/Example");
        for length in 0..data.len() {
            assert!(
                heap(input(&data[..length])?, &AtomicBool::new(false)).is_err(),
                "{length}"
            );
        }
        let mut corrupt = data;
        record(&mut corrupt, 0x1c, &[0x21]);
        record(&mut corrupt, 0x2c, &[0; 32]);
        assert!(heap(input(&corrupt)?, &AtomicBool::new(false)).is_err());
        Ok(())
    }

    #[test]
    fn thread_counts_exclude_native_threads_and_duplicate_deadlock_stacks() -> Result<()> {
        let data = br#"Full thread dump OpenJDK
"sensitive" #1
   java.lang.Thread.State: BLOCKED (on object monitor)
    at app//demo.Worker.run(/sensitive/path:4)
    - waiting to lock <0x012345>
    at demo.Other.run(Other.java:1)
"sensitive" #2
   java.lang.Thread.State: WAITING (parking)
    at java.base@25/java.util.concurrent.LockSupport.park(Native Method)
    - parking to wait for <0x123456>
"VM" os_prio=0
JNI global refs: 41, weak refs: 5
Found one Java-level deadlock:
"sensitive":
    at demo.Worker.run(Worker.java:4)
Found 1 deadlock.
"#;
        let result = threads(input(data)?, &AtomicBool::new(false))?;
        assert_eq!(value(&result, "Java threads"), Some("2"));
        assert_eq!(value(&result, "Stack frames"), Some("3"));
        assert_eq!(value(&result, "Reported deadlocks"), Some("1"));
        assert_eq!(value(&result, "Monitor waits"), Some("1"));
        assert_eq!(value(&result, "Parking waits"), Some("1"));
        assert_eq!(value(&result, "demo.Worker.run"), Some("1"));
        assert_eq!(
            value(&result, "java.util.concurrent.LockSupport.park"),
            Some("1")
        );
        check_redaction(&result);
        Ok(())
    }

    #[test]
    fn thread_dump_rejects_corruption_and_unfinished_sections() -> Result<()> {
        let thread = "\"sensitive\" #1\r\njava.lang.Thread.State: RUNNABLE\r\n";
        for data in [
            "java.lang.Thread.State: RUNNABLE".to_owned(),
            "\"sensitive\"\njava.lang.Thread.State: BAD".to_owned(),
            format!("{thread}java.lang.Thread.State: RUNNABLE"),
            format!("{thread}at demo.Broken.run("),
            format!("{thread}\"unfinished\" #2\n"),
            format!("Full thread dump OpenJDK\n{thread}"),
            format!("Full thread dump OpenJDK\n{thread}JNI global refs: "),
            format!("{thread}Found one Java-level deadlock:\n"),
            format!("{thread}\"unfinished\" #2\nFound one Java-level deadlock:\nFound 1 deadlock."),
            format!("{thread}Found one Java-level deadlock:\nFound 2 deadlocks."),
            format!("{thread}{}", "a".repeat(MAX_LINE + 1)),
        ] {
            let result = threads(input(data.as_bytes())?, &AtomicBool::new(false));
            assert!(
                result.is_err(),
                "accepted incomplete input of length {}",
                data.len()
            );
        }
        Ok(())
    }

    #[test]
    fn thread_stack_groups_are_bounded_and_invalid_symbols_are_hidden() -> Result<()> {
        let mut data =
            "\"sensitive\"\njava.lang.Thread.State: NEW\nat /sensitive/path.run(:1)\n".to_owned();
        for index in 0..MAX_ROWS + 5 {
            data.push_str(&format!("\"sensitive\" #{index}\njava.lang.Thread.State: RUNNABLE\nat demo.Worker.run{index}(sensitive)\n"));
        }
        let result = threads(input(data.as_bytes())?, &AtomicBool::new(false))?;
        assert_eq!(value(&result, "Other"), Some("6"));
        assert_eq!(value(&result, "Unknown"), Some("1"));
        check_redaction(&result);
        Ok(())
    }

    #[test]
    fn cancelled_dumps_never_publish_partial_results() -> Result<()> {
        let cancel = AtomicBool::new(false);
        let (mut reader, version) = Hprof::open(input(&segmented(b"demo/Example"))?, &cancel)?;
        cancel.store(true, Ordering::Relaxed);
        assert!(reader.scan(version).is_err());
        for result in [heap(input(&[])?, &cancel), threads(input(&[])?, &cancel)] {
            assert!(matches!(result, Err(error) if error.to_string() == "Canceled"));
        }
        Ok(())
    }
}
