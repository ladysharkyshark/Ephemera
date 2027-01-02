//! Bounded streaming EBML reader, Matroska element encoder, and header-only verifier.

use std::io::{self, Read, Seek, SeekFrom};

use crate::recording::Result;

/// Matroska / EBML element IDs (RFC 8794 / RFC 9559), including VINT marker bits.
pub mod id {
    pub const EBML: u32 = 0x1A45_DFA3;
    pub const DOC_TYPE: u32 = 0x4282;

    pub const SEGMENT: u32 = 0x1853_8067;
    pub const VOID: u32 = 0xEC;
    pub const CRC32: u32 = 0xBF;

    pub const SEEKHEAD: u32 = 0x114D_9B74;
    pub const SEEK: u32 = 0x4DBB;
    pub const SEEK_ID: u32 = 0x53AB;
    pub const SEEK_POSITION: u32 = 0x53AC;

    pub const INFO: u32 = 0x1549_A966;
    pub const SEGMENT_UID: u32 = 0x73A4;
    pub const TIMESTAMP_SCALE: u32 = 0x2A_D7B1;
    pub const DURATION: u32 = 0x4489;
    pub const TITLE: u32 = 0x7BA9;
    pub const MUXING_APP: u32 = 0x4D80;
    pub const WRITING_APP: u32 = 0x5741;

    pub const TRACKS: u32 = 0x1654_AE6B;
    pub const TRACK_ENTRY: u32 = 0xAE;
    pub const TRACK_NUMBER: u32 = 0xD7;
    pub const TRACK_UID: u32 = 0x73C5;
    pub const TRACK_TYPE: u32 = 0x83;
    pub const FLAG_ENABLED: u32 = 0xB9;
    pub const FLAG_DEFAULT: u32 = 0x88;
    pub const FLAG_FORCED: u32 = 0x55AA;
    pub const FLAG_HEARING_IMPAIRED: u32 = 0x55AB;
    pub const FLAG_VISUAL_IMPAIRED: u32 = 0x55AC;
    pub const FLAG_TEXT_DESCRIPTIONS: u32 = 0x55AD;
    pub const FLAG_ORIGINAL: u32 = 0x55AE;
    pub const FLAG_COMMENTARY: u32 = 0x55AF;
    pub const FLAG_LACING: u32 = 0x9C;
    pub const DEFAULT_DURATION: u32 = 0x23_E383;
    pub const NAME: u32 = 0x536E;
    pub const LANGUAGE: u32 = 0x22_B59C;
    pub const LANGUAGE_BCP47: u32 = 0x22_B59D;
    pub const CODEC_ID: u32 = 0x86;
    pub const CODEC_PRIVATE: u32 = 0x63A2;
    pub const CODEC_DELAY: u32 = 0x56AA;
    pub const SEEK_PRE_ROLL: u32 = 0x56BB;

    pub const VIDEO: u32 = 0xE0;
    pub const PIXEL_WIDTH: u32 = 0xB0;
    pub const PIXEL_HEIGHT: u32 = 0xBA;
    pub const DISPLAY_WIDTH: u32 = 0x54B0;
    pub const DISPLAY_HEIGHT: u32 = 0x54BA;
    pub const DISPLAY_UNIT: u32 = 0x54B2;
    pub const FLAG_INTERLACED: u32 = 0x9A;
    pub const COLOUR: u32 = 0x55B0;

    pub const AUDIO: u32 = 0xE1;
    pub const SAMPLING_FREQUENCY: u32 = 0xB5;
    pub const OUTPUT_SAMPLING_FREQUENCY: u32 = 0x78B5;
    pub const CHANNELS: u32 = 0x9F;
    pub const BIT_DEPTH: u32 = 0x6264;

    pub const CLUSTER: u32 = 0x1F43_B675;
    pub const TIMESTAMP: u32 = 0xE7;
    pub const POSITION: u32 = 0xA7;
    pub const PREV_SIZE: u32 = 0xAB;
    pub const SIMPLE_BLOCK: u32 = 0xA3;
    pub const BLOCK_GROUP: u32 = 0xA0;
    pub const BLOCK: u32 = 0xA1;
    pub const BLOCK_DURATION: u32 = 0x9B;
    pub const REFERENCE_BLOCK: u32 = 0xFB;
    pub const DISCARD_PADDING: u32 = 0x75A2;

    pub const CUES: u32 = 0x1C53_BB6B;
    pub const CUE_POINT: u32 = 0xBB;
    pub const CUE_TIME: u32 = 0xB3;
    pub const CUE_TRACK_POSITIONS: u32 = 0xB7;
    pub const CUE_TRACK: u32 = 0xF7;
    pub const CUE_CLUSTER_POSITION: u32 = 0xF1;
    pub const CUE_RELATIVE_POSITION: u32 = 0xF0;

    pub const CHAPTERS: u32 = 0x1043_A770;

    pub const ATTACHMENTS: u32 = 0x1941_A469;
    pub const ATTACHED_FILE: u32 = 0x61A7;
    pub const FILE_DESCRIPTION: u32 = 0x467E;
    pub const FILE_NAME: u32 = 0x466E;
    pub const FILE_MEDIA_TYPE: u32 = 0x4660;
    pub const FILE_DATA: u32 = 0x465C;
    pub const FILE_UID: u32 = 0x46AE;

    pub const TAGS: u32 = 0x1254_C367;
    pub const TAG: u32 = 0x7373;
    pub const TARGETS: u32 = 0x63C0;
    pub const TARGET_TYPE_VALUE: u32 = 0x68CA;
    pub const SIMPLE_TAG: u32 = 0x67C8;
    pub const TAG_NAME: u32 = 0x45A3;
    pub const TAG_STRING: u32 = 0x4487;

    /// Top-level Segment children that terminate an unknown-size Cluster.
    pub fn is_segment_level(eid: u32) -> bool {
        matches!(
            eid,
            SEEKHEAD | INFO | TRACKS | CLUSTER | CUES | CHAPTERS | ATTACHMENTS | TAGS | SEGMENT
        )
    }
}

pub const UNKNOWN_SEGMENT_HEADER: [u8; 12] = [
    0x18, 0x53, 0x80, 0x67, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
];

fn all_ones(len: usize) -> u64 {
    let bits = (len.min(8) * 7) as u32;
    u64::MAX.checked_shr(64 - bits).unwrap_or(0)
}

pub fn id_bytes(eid: u32) -> Vec<u8> {
    let raw = eid.to_be_bytes();
    let skip = raw.iter().take_while(|&&b| b == 0).count().min(3);
    raw[skip..].to_vec()
}

pub fn size_len(value: u64) -> usize {
    (1..=8).find(|&n| value < all_ones(n)).unwrap_or(8)
}

pub fn push_size(out: &mut Vec<u8>, value: u64, len: usize) -> Result<()> {
    if !(1..=8).contains(&len) || value >= all_ones(len) {
        return Err("EBML element size out of range".into());
    }
    let raw = value.to_be_bytes();
    let start = out.len();
    out.extend_from_slice(&raw[8 - len..]);
    out[start] |= 0x80u8 >> (len - 1);
    Ok(())
}

pub fn push_vint(out: &mut Vec<u8>, value: u64) -> Result<()> {
    let len = size_len(value);
    push_size(out, value, len)
}

pub fn header_bytes(eid: u32, size: u64) -> Result<Vec<u8>> {
    let mut out = id_bytes(eid);
    push_vint(&mut out, size)?;
    Ok(out)
}

pub fn element_bytes(eid: u32, body: &[u8]) -> Result<Vec<u8>> {
    let mut out = header_bytes(eid, body.len() as u64)?;
    out.extend_from_slice(body);
    Ok(out)
}

pub fn uint_bytes(value: u64) -> Vec<u8> {
    if value == 0 {
        return vec![0];
    }
    let raw = value.to_be_bytes();
    let skip = raw.iter().take_while(|&&b| b == 0).count();
    raw[skip..].to_vec()
}

pub fn uint_element(eid: u32, value: u64) -> Result<Vec<u8>> {
    element_bytes(eid, &uint_bytes(value))
}

/// Fixed 8-byte unsigned integer element (keeps SeekHead and CueClusterPosition
/// sizes invariant across value updates and compatible with Lewdex tagpatch).
pub fn uint8_element(eid: u32, value: u64) -> Vec<u8> {
    let mut out = id_bytes(eid);
    out.push(0x88);
    out.extend_from_slice(&value.to_be_bytes());
    out
}

pub fn float64_element(eid: u32, value: f64) -> Vec<u8> {
    let mut out = id_bytes(eid);
    out.push(0x88);
    out.extend_from_slice(&value.to_be_bytes());
    out
}

/// Construct a `Void` element whose total encoded size (header + payload) is `total`.
pub fn void_element(total: u64) -> Result<Vec<u8>> {
    let (sl, body) = (1..=8)
        .find_map(|sl| {
            let body = total.checked_sub(1 + sl as u64)?;
            (body < all_ones(sl)).then_some((sl, body))
        })
        .ok_or("cannot encode Void element of requested size")?;
    let total_usize = usize::try_from(total)?;
    let mut out = vec![0u8; total_usize];
    let mut head = id_bytes(id::VOID);
    push_size(&mut head, body, sl)?;
    out[..head.len()].copy_from_slice(&head);
    Ok(out)
}

pub fn segment_header_known(size: u64) -> Result<[u8; 12]> {
    let mut out = Vec::with_capacity(12);
    out.extend_from_slice(&id_bytes(id::SEGMENT));
    push_size(&mut out, size, 8)?;
    out.try_into()
        .map_err(|_| "invalid known-size Segment header".into())
}

pub fn read_uint(bytes: &[u8]) -> Result<u64> {
    if bytes.len() > 8 {
        return Err("EBML unsigned integer exceeds 8 bytes".into());
    }
    Ok(bytes.iter().fold(0u64, |acc, &b| (acc << 8) | u64::from(b)))
}

pub fn read_sint(bytes: &[u8]) -> Result<i64> {
    if bytes.is_empty() {
        return Ok(0);
    }
    if bytes.len() > 8 {
        return Err("EBML signed integer exceeds 8 bytes".into());
    }
    let sign = if bytes[0] & 0x80 != 0 { -1i64 } else { 0i64 };
    Ok(bytes.iter().fold(sign, |acc, &b| (acc << 8) | i64::from(b)))
}

pub fn read_float(bytes: &[u8]) -> Result<f64> {
    match bytes.len() {
        0 => Ok(0.0),
        4 => Ok(f64::from(f32::from_be_bytes(bytes.try_into()?))),
        8 => Ok(f64::from_be_bytes(bytes.try_into()?)),
        _ => Err("invalid EBML float length".into()),
    }
}

pub fn read_utf8(bytes: &[u8]) -> Result<String> {
    let trimmed = bytes.split(|&b| b == 0).next().unwrap_or(bytes);
    Ok(std::str::from_utf8(trimmed)?.to_owned())
}

/// Read an EBML VINT value (e.g. Block track number) from the front of a slice.
pub fn parse_vint_slice(src: &[u8]) -> Result<(u64, usize)> {
    let first = *src.first().ok_or("truncated EBML VINT")?;
    if first == 0 {
        return Err("invalid EBML VINT".into());
    }
    let extra = first.leading_zeros() as usize;
    let len = extra + 1;
    if src.len() < len {
        return Err("truncated EBML VINT".into());
    }
    let mut val = u64::from(first & (0x7Fu8 >> extra));
    for &b in &src[1..len] {
        val = (val << 8) | u64::from(b);
    }
    Ok((val, len))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ElementHeader {
    pub id: u32,
    pub header_len: u64,
    pub size: Option<u64>,
}

fn read_byte<R: Read + ?Sized>(r: &mut R) -> io::Result<Option<u8>> {
    let mut byte = [0u8; 1];
    loop {
        match r.read(&mut byte) {
            Ok(0) => return Ok(None),
            Ok(_) => return Ok(Some(byte[0])),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

pub fn read_header<R: Read + ?Sized>(r: &mut R) -> Result<Option<ElementHeader>> {
    let Some(first) = read_byte(r)? else {
        return Ok(None);
    };
    let id_extra = first.leading_zeros();
    if id_extra > 3 {
        return Err("invalid EBML element ID".into());
    }
    let mut eid = u32::from(first);
    for _ in 0..id_extra {
        let b = read_byte(r)?.ok_or("truncated EBML element ID")?;
        eid = (eid << 8) | u32::from(b);
    }
    let first = read_byte(r)?.ok_or("truncated EBML element size")?;
    if first == 0 {
        return Err("invalid EBML element size".into());
    }
    let size_extra = first.leading_zeros();
    let mut val = u64::from(first & (0x7Fu8 >> size_extra));
    for _ in 0..size_extra {
        let b = read_byte(r)?.ok_or("truncated EBML element size")?;
        val = (val << 8) | u64::from(b);
    }
    let size_len = size_extra as usize + 1;
    let header_len = u64::from(id_extra) + 1 + size_len as u64;
    let size = (val != all_ones(size_len)).then_some(val);
    Ok(Some(ElementHeader {
        id: eid,
        header_len,
        size,
    }))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SliceElem {
    pub id: u32,
    pub start: usize,
    pub body_start: usize,
    pub end: usize,
}

impl SliceElem {
    pub fn body<'a>(&self, src: &'a [u8]) -> &'a [u8] {
        &src[self.body_start..self.end]
    }

    pub fn whole<'a>(&self, src: &'a [u8]) -> &'a [u8] {
        &src[self.start..self.end]
    }
}

pub fn scan_slice(src: &[u8]) -> Result<Vec<SliceElem>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < src.len() {
        let mut cur = &src[pos..];
        let header = read_header(&mut cur)?.ok_or("unexpected end of EBML slice")?;
        let size = header
            .size
            .ok_or("unexpected unknown-size element inside finite EBML master")?;
        let body_start = pos
            .checked_add(usize::try_from(header.header_len)?)
            .ok_or("EBML offset overflow")?;
        let end = body_start
            .checked_add(usize::try_from(size)?)
            .ok_or("EBML element size overflow")?;
        if end > src.len() {
            return Err("EBML element overruns parent slice".into());
        }
        out.push(SliceElem {
            id: header.id,
            start: pos,
            body_start,
            end,
        });
        pos = end;
    }
    Ok(out)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SegmentElement {
    Info,
    Tracks,
    Cluster,
    Skipped(u32),
}

/// Streams EBML Segment children from a pipe (e.g. FFmpeg stdout) with strict
/// per-element memory bounds and support for both finite and unknown-size Clusters.
pub struct EbmlStreamReader<R> {
    reader: R,
    pending: Option<ElementHeader>,
    segment_remaining: Option<u64>,
    max_header_bytes: usize,
    max_cluster_bytes: usize,
}

impl<R: Read> EbmlStreamReader<R> {
    pub fn new(reader: R, max_header_bytes: usize, max_cluster_bytes: usize) -> Self {
        Self {
            reader,
            pending: None,
            segment_remaining: None,
            max_header_bytes,
            max_cluster_bytes,
        }
    }

    /// Consume the EBML header and Segment header, returning the raw encoded EBML header.
    pub fn read_ebml_and_segment(&mut self) -> Result<Vec<u8>> {
        let header = read_header(&mut self.reader)?.ok_or("empty Matroska stream")?;
        if header.id != id::EBML {
            return Err("stream does not start with an EBML header".into());
        }
        let ebml_size = header.size.ok_or("EBML header cannot have unknown size")?;
        if ebml_size > self.max_header_bytes as u64 {
            return Err("EBML header exceeds configured size limit".into());
        }
        let mut ebml_body = vec![0u8; usize::try_from(ebml_size)?];
        self.reader.read_exact(&mut ebml_body)?;
        let mut doc_type_ok = false;
        for child in scan_slice(&ebml_body)? {
            if child.id == id::DOC_TYPE {
                let dt = read_utf8(child.body(&ebml_body))?;
                doc_type_ok = matches!(dt.as_str(), "matroska" | "webm");
            }
        }
        if !doc_type_ok {
            return Err("EBML DocType is neither matroska nor webm".into());
        }
        let raw_ebml = element_bytes(id::EBML, &ebml_body)?;

        loop {
            let next = read_header(&mut self.reader)?.ok_or("missing Matroska Segment")?;
            if next.id == id::SEGMENT {
                self.segment_remaining = next.size;
                return Ok(raw_ebml);
            }
            if next.id == id::VOID {
                let skip = next.size.ok_or("unknown-size Void before Segment")?;
                if skip > self.max_header_bytes as u64 {
                    return Err("leading Void exceeds header limit".into());
                }
                io::copy(&mut self.reader.by_ref().take(skip), &mut io::sink())?;
                continue;
            }
            return Err("unexpected top-level element before Segment".into());
        }
    }

    fn consume_segment_bytes(&mut self, n: u64) -> Result<()> {
        if let Some(rem) = &mut self.segment_remaining {
            *rem = rem
                .checked_sub(n)
                .ok_or("element overruns known Segment size")?;
        }
        Ok(())
    }

    fn next_header_in_segment(&mut self) -> Result<Option<ElementHeader>> {
        if let Some(pending) = self.pending.take() {
            return Ok(Some(pending));
        }
        if self.segment_remaining == Some(0) {
            return Ok(None);
        }
        let Some(header) = read_header(&mut self.reader)? else {
            if self.segment_remaining.is_some_and(|r| r > 0) {
                return Err("truncated Matroska Segment".into());
            }
            return Ok(None);
        };
        self.consume_segment_bytes(header.header_len)?;
        Ok(Some(header))
    }

    fn read_bounded_body(
        &mut self,
        size: u64,
        limit: usize,
        is_cluster: bool,
        buf: &mut Vec<u8>,
    ) -> Result<()> {
        if size > limit as u64 {
            let msg = format!("EBML element body ({size} bytes) exceeds {limit}-byte limit");
            if is_cluster {
                return Err(Box::new(super::ArchiveError::ClusterTooLarge(msg)));
            }
            return Err(msg.into());
        }
        self.consume_segment_bytes(size)?;
        let len = usize::try_from(size)?;
        buf.clear();
        buf.resize(len, 0);
        self.reader.read_exact(buf)?;
        Ok(())
    }

    /// Stream an unknown-size Cluster child-by-child into `buf` until the next
    /// Segment-level element (saved in `self.pending`) or EOF.
    fn read_unknown_cluster(&mut self, buf: &mut Vec<u8>) -> Result<()> {
        buf.clear();
        loop {
            if self.segment_remaining == Some(0) {
                break;
            }
            let Some(child) = read_header(&mut self.reader)? else {
                break;
            };
            self.consume_segment_bytes(child.header_len)?;
            if id::is_segment_level(child.id) {
                self.pending = Some(child);
                break;
            }
            let size = child
                .size
                .ok_or("unknown-size element nested inside Cluster")?;
            let encoded_head = header_bytes(child.id, size)?;
            let needed = buf
                .len()
                .checked_add(encoded_head.len())
                .and_then(|n| n.checked_add(usize::try_from(size).ok()?))
                .ok_or("Cluster size overflow")?;
            if needed > self.max_cluster_bytes {
                return Err(Box::new(super::ArchiveError::ClusterTooLarge(format!(
                    "Cluster exceeds configured {}-byte limit",
                    self.max_cluster_bytes
                ))));
            }
            self.consume_segment_bytes(size)?;
            buf.extend_from_slice(&encoded_head);
            let start = buf.len();
            buf.resize(needed, 0);
            self.reader.read_exact(&mut buf[start..])?;
        }
        Ok(())
    }

    /// Read the next Segment child, reusing `buf` for `Info`, `Tracks`, or `Cluster`.
    pub fn next_segment_child(&mut self, buf: &mut Vec<u8>) -> Result<Option<SegmentElement>> {
        let Some(header) = self.next_header_in_segment()? else {
            return Ok(None);
        };
        if header.id == id::SEGMENT {
            return Err("unexpected second Segment in input stream".into());
        }
        match header.id {
            id::INFO => {
                let size = header.size.ok_or("unknown-size Info element")?;
                self.read_bounded_body(size, self.max_header_bytes, false, buf)?;
                Ok(Some(SegmentElement::Info))
            }
            id::TRACKS => {
                let size = header.size.ok_or("unknown-size Tracks element")?;
                self.read_bounded_body(size, self.max_header_bytes, false, buf)?;
                Ok(Some(SegmentElement::Tracks))
            }
            id::CLUSTER => {
                match header.size {
                    Some(size) => {
                        self.read_bounded_body(size, self.max_cluster_bytes, true, buf)?
                    }
                    None => self.read_unknown_cluster(buf)?,
                }
                Ok(Some(SegmentElement::Cluster))
            }
            other => {
                let size = header
                    .size
                    .ok_or("unsupported unknown-size non-Cluster element")?;
                self.consume_segment_bytes(size)?;
                let copied = io::copy(&mut self.reader.by_ref().take(size), &mut io::sink())?;
                if copied != size {
                    return Err("truncated element while skipping".into());
                }
                Ok(Some(SegmentElement::Skipped(other)))
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileElem {
    pub id: u32,
    pub start: u64,
    pub header_len: u64,
    pub size: u64,
    pub unknown_size: bool,
}

impl FileElem {
    pub fn body_start(&self) -> u64 {
        self.start + self.header_len
    }

    pub fn end(&self) -> u64 {
        self.start + self.header_len + self.size
    }

    pub fn segment_rel(&self, data_start: u64) -> u64 {
        self.start.saturating_sub(data_start)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MkvLayout {
    pub segment_start: u64,
    pub segment_data_offset: u64,
    pub segment_known_size: Option<u64>,
    pub file_len: u64,
    pub children: Vec<FileElem>,
}

/// Header-only Matroska file scanner (skips Cluster payloads by seeking).
pub fn scan_mkv_file<R: Read + Seek>(r: &mut R) -> Result<MkvLayout> {
    let file_len = r.seek(SeekFrom::End(0))?;
    r.seek(SeekFrom::Start(0))?;
    let first = read_header(r)?.ok_or("empty file")?;
    if first.id != id::EBML {
        return Err("missing EBML header".into());
    }
    let ebml_size = first.size.ok_or("unknown-size EBML header")?;
    let mut pos = first.header_len + ebml_size;
    if pos > file_len {
        return Err("truncated EBML header".into());
    }
    r.seek(SeekFrom::Start(pos))?;

    let (segment_start, segment_data_offset, segment_known_size) = loop {
        let h = read_header(r)?.ok_or("missing Segment")?;
        if h.id == id::SEGMENT {
            break (pos, pos + h.header_len, h.size);
        }
        let size = h.size.ok_or("unknown-size element before Segment")?;
        pos += h.header_len + size;
        if pos > file_len {
            return Err("truncated element before Segment".into());
        }
        r.seek(SeekFrom::Start(pos))?;
    };

    let data_end = match segment_known_size {
        Some(size) => {
            let end = segment_data_offset
                .checked_add(size)
                .ok_or("Segment size overflow")?;
            if end > file_len {
                return Err("truncated Matroska Segment".into());
            }
            end
        }
        None => file_len,
    };

    let mut children = Vec::new();
    let mut cursor = segment_data_offset;
    r.seek(SeekFrom::Start(cursor))?;
    while cursor < data_end {
        let Some(h) = read_header(r)? else {
            break;
        };
        let size = h
            .size
            .ok_or("unknown-size Segment child in written archive")?;
        let elem = FileElem {
            id: h.id,
            start: cursor,
            header_len: h.header_len,
            size,
            unknown_size: false,
        };
        if elem.end() > data_end {
            return Err("Segment child overruns Segment end".into());
        }
        children.push(elem);
        cursor = elem.end();
        r.seek(SeekFrom::Start(cursor))?;
    }
    if cursor != data_end {
        return Err("trailing unparsed bytes inside Segment".into());
    }
    Ok(MkvLayout {
        segment_start,
        segment_data_offset,
        segment_known_size,
        file_len,
        children,
    })
}

#[derive(Clone, Debug, PartialEq)]
pub struct MkvVerification {
    pub layout: MkvLayout,
    pub seekhead_entries: Vec<(u32, u64)>,
    pub duration_ticks: Option<f64>,
    pub timestamp_scale_ns: u64,
    pub cluster_offsets: Vec<u64>,
    pub cue_count: usize,
    pub fixed_width_cue_positions: bool,
    pub attachment_names: Vec<String>,
    pub tag_count: usize,
}

fn read_elem_body<R: Read + Seek>(r: &mut R, elem: &FileElem, limit: u64) -> Result<Vec<u8>> {
    if elem.size > limit {
        return Err("element exceeds verification read limit".into());
    }
    r.seek(SeekFrom::Start(elem.body_start()))?;
    let mut buf = vec![0u8; usize::try_from(elem.size)?];
    r.read_exact(&mut buf)?;
    Ok(buf)
}

/// Validate top-level SeekHead pointers, Info, fixed-width CueClusterPositions,
/// Attachments, and Tags without reading Cluster payloads.
pub fn verify_mkv_file<R: Read + Seek>(r: &mut R) -> Result<MkvVerification> {
    let layout = scan_mkv_file(r)?;
    let data_start = layout.segment_data_offset;
    let mut seekhead_entries = Vec::new();
    let mut duration_ticks = None;
    let mut timestamp_scale_ns = 1_000_000u64;
    let mut cluster_offsets = Vec::new();
    let mut cue_count = 0usize;
    let mut fixed_width_cue_positions = true;
    let mut attachment_names = Vec::new();
    let mut tag_count = 0usize;

    for elem in &layout.children {
        if elem.id == id::CLUSTER {
            cluster_offsets.push(elem.start);
        }
    }

    for elem in &layout.children {
        match elem.id {
            id::SEEKHEAD => {
                let body = read_elem_body(r, elem, 1 << 20)?;
                for seek in scan_slice(&body)? {
                    if seek.id != id::SEEK {
                        continue;
                    }
                    let mut target_id = None;
                    let mut target_pos = None;
                    for field in scan_slice(seek.body(&body))? {
                        let fbody = field.body(seek.body(&body));
                        match field.id {
                            id::SEEK_ID => {
                                target_id = Some(u32::try_from(read_uint(fbody)?)?);
                            }
                            id::SEEK_POSITION => {
                                target_pos = Some(read_uint(fbody)?);
                            }
                            _ => {}
                        }
                    }
                    let (tid, tpos) = (
                        target_id.ok_or("Seek missing SeekID")?,
                        target_pos.ok_or("Seek missing SeekPosition")?,
                    );
                    let matched = layout
                        .children
                        .iter()
                        .any(|c| c.id == tid && c.segment_rel(data_start) == tpos);
                    if !matched {
                        return Err(format!(
                            "SeekHead entry 0x{tid:X} at +{tpos} does not match any Segment child"
                        )
                        .into());
                    }
                    seekhead_entries.push((tid, tpos));
                }
            }
            id::INFO => {
                let body = read_elem_body(r, elem, 1 << 20)?;
                for field in scan_slice(&body)? {
                    let fbody = field.body(&body);
                    match field.id {
                        id::TIMESTAMP_SCALE => timestamp_scale_ns = read_uint(fbody)?,
                        id::DURATION => duration_ticks = Some(read_float(fbody)?),
                        _ => {}
                    }
                }
            }
            id::CUES => {
                let body = read_elem_body(r, elem, 16 << 20)?;
                for point in scan_slice(&body)? {
                    if point.id != id::CUE_POINT {
                        continue;
                    }
                    cue_count += 1;
                    let pbody = point.body(&body);
                    for child in scan_slice(pbody)? {
                        if child.id != id::CUE_TRACK_POSITIONS {
                            continue;
                        }
                        let tpos_body = child.body(pbody);
                        let mut cluster_pos = None;
                        let mut rel_pos = None;
                        for field in scan_slice(tpos_body)? {
                            let fbody = field.body(tpos_body);
                            match field.id {
                                id::CUE_CLUSTER_POSITION => {
                                    if fbody.len() != 8 {
                                        fixed_width_cue_positions = false;
                                    }
                                    cluster_pos = Some(read_uint(fbody)?);
                                }
                                id::CUE_RELATIVE_POSITION => {
                                    rel_pos = Some(read_uint(fbody)?);
                                }
                                _ => {}
                            }
                        }
                        let cpos = cluster_pos.ok_or("CueTrackPositions missing cluster offset")?;
                        let index = layout
                            .children
                            .binary_search_by_key(&cpos, |c| c.segment_rel(data_start))
                            .map_err(|_| "CueClusterPosition does not point to a Segment child")?;
                        let cluster = &layout.children[index];
                        if cluster.id != id::CLUSTER {
                            return Err("CueClusterPosition does not point to a Cluster".into());
                        }
                        if let Some(rel) = rel_pos {
                            if rel >= cluster.size {
                                return Err("CueRelativePosition outside Cluster".into());
                            }
                            let block_off = cluster.body_start() + rel;
                            r.seek(SeekFrom::Start(block_off))?;
                            let bh = read_header(r)?.ok_or("truncated cued block")?;
                            if !matches!(bh.id, id::SIMPLE_BLOCK | id::BLOCK_GROUP)
                                || bh.size.is_none_or(|size| {
                                    bh.header_len + size > cluster.end() - block_off
                                })
                            {
                                return Err("CueRelativePosition does not point to a block".into());
                            }
                        }
                    }
                }
            }
            id::ATTACHMENTS => {
                let body = read_elem_body(r, elem, 32 << 20)?;
                for att in scan_slice(&body)? {
                    if att.id != id::ATTACHED_FILE {
                        continue;
                    }
                    let abody = att.body(&body);
                    for field in scan_slice(abody)? {
                        if field.id == id::FILE_NAME {
                            attachment_names.push(read_utf8(field.body(abody))?);
                        }
                    }
                }
            }
            id::TAGS => {
                let body = read_elem_body(r, elem, 4 << 20)?;
                for tag in scan_slice(&body)? {
                    if tag.id != id::TAG {
                        continue;
                    }
                    let tbody = tag.body(&body);
                    for child in scan_slice(tbody)? {
                        if child.id == id::SIMPLE_TAG {
                            tag_count += 1;
                        }
                    }
                }
            }
            _ => {}
        }
    }

    Ok(MkvVerification {
        layout,
        seekhead_entries,
        duration_ticks,
        timestamp_scale_ns,
        cluster_offsets,
        cue_count,
        fixed_width_cue_positions,
        attachment_names,
        tag_count,
    })
}
