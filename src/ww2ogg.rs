//! Wwise RIFF (format tag 0xFFFF, "Wwise Vorbis") -> Ogg Vorbis conversion.
//!
//! Port of ww2ogg (`wwriff.cpp`, `codebook.cpp`, `Bit_stream.h`) by hcs, as used by EsoExtractData.
//! Wwise strips the Vorbis setup header (codebooks are replaced by ids into a shared library, floors /
//! residues / mappings / modes are stored without their usual padding fields) and optionally the
//! packet type / window flags of every audio packet.  This module rebuilds a normal Ogg Vorbis stream.
//!
//! Differences from the C++:
//! * Works on in-memory slices instead of `ifstream`s; the codebook library can be embedded
//!   ([`DEFAULT_CODEBOOKS`]) or loaded from a file ([`load_codebooks`]).
//! * The chunk check `-1 == fmt && -1 == data` was an `&&`; here a missing fmt *or* data chunk is an error.
//! * Zero-length audio packets are skipped instead of consuming a stray byte of the next packet.
//! * When the file has no granule positions (2 byte packet headers) the C++ wrote granule 0 on every
//!   page, which is why ww2ogg output normally goes through `revorb`.  Here the granule positions are
//!   computed from the block sizes while writing, so the result is a valid, seekable stream with a
//!   correct duration and `revorb` is not needed.  The final page is clamped to the `vorb` sample count.

use crate::eso_error;
use crate::error::Result;

/// `packed_codebooks_aoTuV_603.bin` (the library EsoExtractData looks for next to the executable).
pub static DEFAULT_CODEBOOKS: &[u8] = include_bytes!("../data/packed_codebooks_aoTuV_603.bin");

/// Returns the codebook library from `path` when that file exists, otherwise the embedded one.
pub fn load_codebooks(path: &str) -> std::borrow::Cow<'static, [u8]> {
    match std::fs::read(path) {
        Ok(v) if v.len() > 4 => std::borrow::Cow::Owned(v),
        _ => std::borrow::Cow::Borrowed(DEFAULT_CODEBOOKS),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ForcePacketFormat {
    #[default]
    NoForce,
    ForceModPackets,
    ForceNoModPackets,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Ww2OggOptions {
    /// `--inline-codebooks`: codebooks are stored in the file instead of the external library.
    pub inline_codebooks: bool,
    /// `--full-setup`: the setup packet is a (nearly) normal Vorbis setup packet.
    pub full_setup: bool,
    pub force_packet_format: ForcePacketFormat,
}

/// Converts a Wwise RIFF/RIFX Vorbis file to Ogg Vorbis. `codebooks` is the contents of
/// `packed_codebooks_aoTuV_603.bin` (or `packed_codebooks.bin`).
pub fn riff_to_ogg(data: &[u8], codebooks: &[u8], opts: &Ww2OggOptions) -> Result<Vec<u8>> {
    let w = WwiseRiffVorbis::parse(data, opts)?;
    w.generate_ogg(codebooks)
}

// =============================================================================================
// Bit I/O (Bit_stream.h).  Both directions are LSB first, like Vorbis.
// =============================================================================================

fn ilog(mut v: u32) -> u32 {
    let mut r = 0;
    while v != 0 {
        r += 1;
        v >>= 1;
    }
    r
}

struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    buf: u8,
    left: u8,
    total_bits: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0, buf: 0, left: 0, total_bits: 0 }
    }

    fn bit(&mut self) -> Result<bool> {
        if self.left == 0 {
            let Some(&b) = self.data.get(self.pos) else {
                return Err(eso_error!("ww2ogg: ran out of data while reading bits"));
            };
            self.pos += 1;
            self.buf = b;
            self.left = 8;
        }
        self.total_bits += 1;
        let r = self.buf & 1 != 0;
        self.buf >>= 1;
        self.left -= 1;
        Ok(r)
    }

    fn read(&mut self, n: u32) -> Result<u32> {
        let mut v = 0u32;
        for i in 0..n {
            if self.bit()? {
                v |= 1 << i;
            }
        }
        Ok(v)
    }
}

const SEGMENT_SIZE: usize = 255;
const MAX_SEGMENTS: usize = 255;
const MAX_PAYLOAD: usize = SEGMENT_SIZE * MAX_SEGMENTS;

fn ogg_crc_table() -> &'static [u32; 256] {
    use std::sync::OnceLock;
    static T: OnceLock<[u32; 256]> = OnceLock::new();
    T.get_or_init(|| {
        let mut t = [0u32; 256];
        for (i, e) in t.iter_mut().enumerate() {
            let mut r = (i as u32) << 24;
            for _ in 0..8 {
                r = if r & 0x8000_0000 != 0 { (r << 1) ^ 0x04C1_1DB7 } else { r << 1 };
            }
            *e = r;
        }
        t
    })
}

fn ogg_crc(data: &[u8]) -> u32 {
    let t = ogg_crc_table();
    let mut crc = 0u32;
    for &b in data {
        crc = (crc << 8) ^ t[(((crc >> 24) as u8) ^ b) as usize];
    }
    crc
}

/// `Bit_oggstream`: collects bits into packets and emits one Ogg page per `flush_page`.
struct BitOggWriter {
    out: Vec<u8>,
    payload: Vec<u8>,
    bit_buf: u8,
    bits_stored: u8,
    granule: u32,
    seqno: u32,
    first: bool,
    continued: bool,
}

impl BitOggWriter {
    fn new() -> Self {
        Self { out: Vec::new(), payload: Vec::new(), bit_buf: 0, bits_stored: 0, granule: 0, seqno: 0, first: true, continued: false }
    }

    fn put_bit(&mut self, bit: bool) -> Result<()> {
        if bit {
            self.bit_buf |= 1 << self.bits_stored;
        }
        self.bits_stored += 1;
        if self.bits_stored == 8 {
            self.flush_bits()?;
        }
        Ok(())
    }

    /// Writes the low `n` bits of `v`, LSB first.
    fn put(&mut self, v: u32, n: u32) -> Result<()> {
        for i in 0..n {
            self.put_bit(v & (1 << i) != 0)?;
        }
        Ok(())
    }

    fn flush_bits(&mut self) -> Result<()> {
        if self.bits_stored != 0 {
            if self.payload.len() == MAX_PAYLOAD {
                return Err(eso_error!("ww2ogg: ran out of space in an Ogg packet"));
            }
            self.payload.push(self.bit_buf);
            self.bits_stored = 0;
            self.bit_buf = 0;
            if self.payload.len() == MAX_PAYLOAD {
                self.flush_page(true, false)?;
            }
        }
        Ok(())
    }

    fn flush_page(&mut self, next_continued: bool, last: bool) -> Result<()> {
        if self.payload.len() != MAX_PAYLOAD {
            self.flush_bits()?;
        }
        if self.payload.is_empty() {
            return Ok(());
        }
        let n = self.payload.len();
        let mut segments = (n + SEGMENT_SIZE) / SEGMENT_SIZE; // intentionally rounded up
        if segments == MAX_SEGMENTS + 1 {
            segments = MAX_SEGMENTS;
        }

        let mut page = Vec::with_capacity(27 + segments + n);
        page.extend_from_slice(b"OggS");
        page.push(0); // stream structure version
        page.push((self.continued as u8) | ((self.first as u8) << 1) | ((last as u8) << 2));
        page.extend_from_slice(&self.granule.to_le_bytes());
        page.extend_from_slice(&0u32.to_le_bytes()); // upper half of the granule position
        page.extend_from_slice(&1u32.to_le_bytes()); // stream serial number
        page.extend_from_slice(&self.seqno.to_le_bytes());
        page.extend_from_slice(&0u32.to_le_bytes()); // checksum placeholder
        page.push(segments as u8);
        page.extend(std::iter::repeat(0xFFu8).take(segments));
        if n != MAX_PAYLOAD {
            page[27 + segments - 1] = (n % SEGMENT_SIZE) as u8;
        }
        page.extend_from_slice(&self.payload);

        let crc = ogg_crc(&page);
        page[22..26].copy_from_slice(&crc.to_le_bytes());

        self.out.extend_from_slice(&page);
        self.seqno += 1;
        self.first = false;
        self.continued = next_continued;
        self.payload.clear();
        Ok(())
    }
}

// =============================================================================================
// Codebook library (codebook.cpp)
// =============================================================================================

struct CodebookLibrary<'a> {
    data: &'a [u8],
    offsets: Vec<usize>,
}

impl<'a> CodebookLibrary<'a> {
    fn new(file: &'a [u8]) -> Result<Self> {
        if file.len() < 4 {
            return Err(eso_error!("ww2ogg: codebook library is too small"));
        }
        let offset_offset = u32::from_le_bytes(file[file.len() - 4..].try_into().unwrap()) as usize;
        if offset_offset > file.len() - 4 {
            return Err(eso_error!("ww2ogg: invalid codebook library (offset table at {} of {} bytes)", offset_offset, file.len()));
        }
        let count = (file.len() - offset_offset) / 4;
        let mut offsets = Vec::with_capacity(count);
        for i in 0..count {
            let p = offset_offset + i * 4;
            offsets.push(u32::from_le_bytes(file[p..p + 4].try_into().unwrap()) as usize);
        }
        Ok(Self { data: &file[..offset_offset], offsets })
    }

    fn codebook(&self, i: u32) -> Option<&'a [u8]> {
        let i = i as usize;
        if i + 1 >= self.offsets.len() {
            return None;
        }
        self.data.get(self.offsets[i]..self.offsets[i + 1])
    }
}

/// `_book_maptype1_quantvals`
fn book_maptype1_quantvals(entries: u32, dimensions: u32) -> u32 {
    let bits = ilog(entries) as i64;
    let dims = dimensions as i64;
    if dims == 0 {
        return 0;
    }
    let mut vals: i64 = (entries as i64) >> (((bits - 1) * (dims - 1)) / dims).max(0);
    loop {
        let mut acc: i128 = 1;
        let mut acc1: i128 = 1;
        for _ in 0..dims {
            acc *= vals as i128;
            acc1 *= (vals + 1) as i128;
        }
        if acc <= entries as i128 && acc1 > entries as i128 {
            return vals as u32;
        } else if acc > entries as i128 {
            vals -= 1;
        } else {
            vals += 1;
        }
    }
}

/// Rebuilds one packed (stripped) codebook into a full Vorbis codebook.  `cb_size` of 0 skips the
/// consumption check (used for inline codebooks, whose size is not known).
fn rebuild_codebook(bis: &mut BitReader, cb_size: usize, bos: &mut BitOggWriter) -> Result<()> {
    let dimensions = bis.read(4)?;
    let entries = bis.read(14)?;

    bos.put(0x564342, 24)?;
    bos.put(dimensions, 16)?;
    bos.put(entries, 24)?;

    let ordered = bis.read(1)?;
    bos.put(ordered, 1)?;
    if ordered != 0 {
        let initial_length = bis.read(5)?;
        bos.put(initial_length, 5)?;

        let mut current_entry = 0u32;
        while current_entry < entries {
            let number = bis.read(ilog(entries - current_entry))?;
            bos.put(number, ilog(entries - current_entry))?;
            current_entry += number;
        }
        if current_entry > entries {
            return Err(eso_error!("ww2ogg: current_entry out of range"));
        }
    } else {
        let codeword_length_length = bis.read(3)?;
        let sparse = bis.read(1)?;
        if codeword_length_length == 0 || codeword_length_length > 5 {
            return Err(eso_error!("ww2ogg: nonsense codeword length"));
        }
        bos.put(sparse, 1)?;
        for _ in 0..entries {
            let mut present = true;
            if sparse != 0 {
                let p = bis.read(1)?;
                bos.put(p, 1)?;
                present = p != 0;
            }
            if present {
                let len = bis.read(codeword_length_length)?;
                bos.put(len, 5)?;
            }
        }
    }

    let lookup_type = bis.read(1)?;
    bos.put(lookup_type, 4)?;
    match lookup_type {
        0 => {}
        1 => {
            let min = bis.read(32)?;
            let max = bis.read(32)?;
            bos.put(min, 32)?;
            bos.put(max, 32)?;
            let value_length = bis.read(4)?;
            let sequence_flag = bis.read(1)?;
            bos.put(value_length, 4)?;
            bos.put(sequence_flag, 1)?;
            let quantvals = book_maptype1_quantvals(entries, dimensions);
            for _ in 0..quantvals {
                let v = bis.read(value_length + 1)?;
                bos.put(v, value_length + 1)?;
            }
        }
        2 => return Err(eso_error!("ww2ogg: didn't expect lookup type 2")),
        _ => return Err(eso_error!("ww2ogg: invalid lookup type")),
    }

    // Note: if all bits of the last byte are used there will be one extra 0 byte.
    if cb_size != 0 && bis.total_bits / 8 + 1 != cb_size {
        return Err(eso_error!("ww2ogg: wrong codebook size"));
    }
    Ok(())
}

/// Copies an already complete (inline) Vorbis codebook.
fn copy_codebook(bis: &mut BitReader, bos: &mut BitOggWriter) -> Result<()> {
    let id = bis.read(24)?;
    let dimensions = bis.read(16)?;
    let entries = bis.read(24)?;
    if id != 0x564342 {
        return Err(eso_error!("ww2ogg: invalid codebook identifier"));
    }
    bos.put(id, 24)?;
    bos.put(dimensions, 16)?;
    bos.put(entries, 24)?;

    let ordered = bis.read(1)?;
    bos.put(ordered, 1)?;
    if ordered != 0 {
        let initial_length = bis.read(5)?;
        bos.put(initial_length, 5)?;
        let mut current_entry = 0u32;
        while current_entry < entries {
            let n = ilog(entries - current_entry);
            let number = bis.read(n)?;
            bos.put(number, n)?;
            current_entry += number;
        }
        if current_entry > entries {
            return Err(eso_error!("ww2ogg: current_entry out of range"));
        }
    } else {
        let sparse = bis.read(1)?;
        bos.put(sparse, 1)?;
        for _ in 0..entries {
            let mut present = true;
            if sparse != 0 {
                let p = bis.read(1)?;
                bos.put(p, 1)?;
                present = p != 0;
            }
            if present {
                let len = bis.read(5)?;
                bos.put(len, 5)?;
            }
        }
    }

    let lookup_type = bis.read(4)?;
    bos.put(lookup_type, 4)?;
    match lookup_type {
        0 => {}
        1 => {
            let min = bis.read(32)?;
            let max = bis.read(32)?;
            bos.put(min, 32)?;
            bos.put(max, 32)?;
            let value_length = bis.read(4)?;
            let sequence_flag = bis.read(1)?;
            bos.put(value_length, 4)?;
            bos.put(sequence_flag, 1)?;
            let quantvals = book_maptype1_quantvals(entries, dimensions);
            for _ in 0..quantvals {
                let v = bis.read(value_length + 1)?;
                bos.put(v, value_length + 1)?;
            }
        }
        2 => return Err(eso_error!("ww2ogg: didn't expect lookup type 2")),
        _ => return Err(eso_error!("ww2ogg: invalid lookup type")),
    }
    Ok(())
}

// =============================================================================================
// Wwise RIFF parsing + Ogg generation (wwriff.cpp)
// =============================================================================================

struct Packet {
    header_size: i64,
    size: u32,
    granule: u32,
    payload_offset: i64,
    next_offset: i64,
}

struct WwiseRiffVorbis<'a> {
    d: &'a [u8],
    little_endian: bool,
    data_offset: i64,
    data_size: i64,
    channels: u32,
    sample_rate: u32,
    avg_bytes_per_second: u32,
    loop_count: u32,
    loop_start: u32,
    loop_end: u32,
    sample_count: u32,
    setup_packet_offset: u32,
    first_audio_packet_offset: u32,
    blocksize_0_pow: u8,
    blocksize_1_pow: u8,
    inline_codebooks: bool,
    full_setup: bool,
    header_triad_present: bool,
    old_packet_headers: bool,
    no_granule: bool,
    mod_packets: bool,
}

impl<'a> WwiseRiffVorbis<'a> {
    fn u16_at(d: &[u8], le: bool, off: i64) -> Result<u32> {
        let b: [u8; 2] = usize::try_from(off).ok().and_then(|o| d.get(o..o + 2)).and_then(|s| s.try_into().ok())
            .ok_or_else(|| eso_error!("ww2ogg: read past end of file at 0x{:X}", off))?;
        Ok(if le { u16::from_le_bytes(b) } else { u16::from_be_bytes(b) } as u32)
    }

    fn u32_at(d: &[u8], le: bool, off: i64) -> Result<u32> {
        let b: [u8; 4] = usize::try_from(off).ok().and_then(|o| d.get(o..o + 4)).and_then(|s| s.try_into().ok())
            .ok_or_else(|| eso_error!("ww2ogg: read past end of file at 0x{:X}", off))?;
        Ok(if le { u32::from_le_bytes(b) } else { u32::from_be_bytes(b) })
    }

    fn u8_at(d: &[u8], off: i64) -> Result<u8> {
        usize::try_from(off).ok().and_then(|o| d.get(o)).copied().ok_or_else(|| eso_error!("ww2ogg: read past end of file at 0x{:X}", off))
    }

    fn parse(d: &'a [u8], opts: &Ww2OggOptions) -> Result<Self> {
        let file_size = d.len() as i64;
        if d.len() < 12 {
            return Err(eso_error!("ww2ogg: file too small"));
        }

        let little_endian = match &d[0..4] {
            b"RIFF" => true,
            b"RIFX" => false,
            _ => return Err(eso_error!("ww2ogg: missing RIFF")),
        };
        let le = little_endian;
        let r16 = |o: i64| Self::u16_at(d, le, o);
        let r32 = |o: i64| Self::u32_at(d, le, o);

        let riff_size = r32(4)? as i64 + 8;
        if riff_size > file_size {
            return Err(eso_error!("ww2ogg: RIFF truncated"));
        }
        if &d[8..12] != b"WAVE" {
            return Err(eso_error!("ww2ogg: missing WAVE"));
        }

        let (mut fmt_offset, mut cue_offset, mut list_offset, mut smpl_offset, mut vorb_offset, mut data_offset) =
            (-1i64, -1i64, -1i64, -1i64, -1i64, -1i64);
        let (mut fmt_size, mut vorb_size, mut data_size) = (-1i64, -1i64, -1i64);
        let _ = (&mut cue_offset, &mut list_offset);

        let mut chunk_offset = 12i64;
        while chunk_offset < riff_size {
            if chunk_offset + 8 > riff_size {
                return Err(eso_error!("ww2ogg: chunk header truncated"));
            }
            let ty = &d[chunk_offset as usize..chunk_offset as usize + 4];
            let size = r32(chunk_offset + 4)? as i64;
            match ty {
                b"fmt " => { fmt_offset = chunk_offset + 8; fmt_size = size; }
                b"cue " => { cue_offset = chunk_offset + 8; }
                b"LIST" => { list_offset = chunk_offset + 8; }
                b"smpl" => { smpl_offset = chunk_offset + 8; }
                b"vorb" => { vorb_offset = chunk_offset + 8; vorb_size = size; }
                b"data" => { data_offset = chunk_offset + 8; data_size = size; }
                _ => {}
            }
            chunk_offset += 8 + size;
        }
        if chunk_offset > riff_size {
            return Err(eso_error!("ww2ogg: chunk truncated"));
        }
        if fmt_offset == -1 || data_offset == -1 {
            return Err(eso_error!("ww2ogg: expected fmt, data chunks"));
        }
        if data_offset + data_size > file_size {
            return Err(eso_error!("ww2ogg: data chunk truncated"));
        }

        // fmt
        if vorb_offset == -1 && fmt_size != 0x42 {
            return Err(eso_error!("ww2ogg: expected 0x42 fmt if vorb missing"));
        }
        if vorb_offset != -1 && fmt_size != 0x28 && fmt_size != 0x18 && fmt_size != 0x12 {
            return Err(eso_error!("ww2ogg: bad fmt size"));
        }
        if vorb_offset == -1 && fmt_size == 0x42 {
            vorb_offset = fmt_offset + 0x18; // fake it out
        }

        if r16(fmt_offset)? != 0xFFFF {
            return Err(eso_error!("ww2ogg: bad codec id"));
        }
        let channels = r16(fmt_offset + 2)?;
        let sample_rate = r32(fmt_offset + 4)?;
        let avg_bytes_per_second = r32(fmt_offset + 8)?;
        if r16(fmt_offset + 12)? != 0 {
            return Err(eso_error!("ww2ogg: bad block align"));
        }
        if r16(fmt_offset + 14)? != 0 {
            return Err(eso_error!("ww2ogg: expected 0 bps"));
        }
        if (fmt_size - 0x12) != r16(fmt_offset + 16)? as i64 {
            return Err(eso_error!("ww2ogg: bad extra fmt length"));
        }
        // ext_unk (fmt+18) and subtype (fmt+20) are read but unused (channel layout).
        if fmt_size == 0x28 {
            let sig = d.get((fmt_offset + 24) as usize..(fmt_offset + 40) as usize)
                .ok_or_else(|| eso_error!("ww2ogg: fmt truncated"))?;
            if sig != b"\x01\0\0\0\0\0\x10\0\x80\0\0\xAA\0\x38\x9b\x71" {
                return Err(eso_error!("ww2ogg: expected signature in extra fmt?"));
            }
        }

        // smpl (loop points)
        let (mut loop_count, mut loop_start, mut loop_end) = (0u32, 0u32, 0u32);
        if smpl_offset != -1 {
            loop_count = r32(smpl_offset + 0x1C)?;
            if loop_count != 1 {
                return Err(eso_error!("ww2ogg: expected one loop"));
            }
            loop_start = r32(smpl_offset + 0x2C)?;
            loop_end = r32(smpl_offset + 0x30)?;
        }

        // vorb
        match vorb_size {
            -1 | 0x28 | 0x2A | 0x2C | 0x32 | 0x34 => {}
            _ => return Err(eso_error!("ww2ogg: bad vorb size")),
        }
        let sample_count = r32(vorb_offset)?;

        let mut no_granule = false;
        let mut mod_packets = false;
        let pos;
        match vorb_size {
            -1 | 0x2A => {
                no_granule = true;
                let mod_signal = r32(vorb_offset + 4)?;
                // 0xD9 (also 0xCB, 0xBC, 0xB2) when mod_packets should be set; 0x4A 0x4B 0x69 0x70 when not.
                if !matches!(mod_signal, 0x4A | 0x4B | 0x69 | 0x70) {
                    mod_packets = true;
                }
                pos = vorb_offset + 0x10;
            }
            _ => pos = vorb_offset + 0x18,
        }
        match opts.force_packet_format {
            ForcePacketFormat::ForceNoModPackets => mod_packets = false,
            ForcePacketFormat::ForceModPackets => mod_packets = true,
            ForcePacketFormat::NoForce => {}
        }

        let setup_packet_offset = r32(pos)?;
        let first_audio_packet_offset = r32(pos + 4)?;

        let (mut header_triad_present, mut old_packet_headers) = (false, false);
        let (mut blocksize_0_pow, mut blocksize_1_pow) = (0u8, 0u8);
        match vorb_size {
            0x28 | 0x2C => {
                header_triad_present = true;
                old_packet_headers = true;
            }
            -1 | 0x2A | 0x32 | 0x34 => {
                let p = match vorb_size {
                    -1 | 0x2A => vorb_offset + 0x24,
                    _ => vorb_offset + 0x2C,
                };
                // uid (u32) at p is unused
                blocksize_0_pow = Self::u8_at(d, p + 4)?;
                blocksize_1_pow = Self::u8_at(d, p + 5)?;
            }
            _ => unreachable!(),
        }

        if loop_count != 0 {
            if loop_end == 0 {
                loop_end = sample_count;
            } else {
                loop_end += 1;
            }
            if loop_start >= sample_count || loop_end > sample_count || loop_start > loop_end {
                return Err(eso_error!("ww2ogg: loops out of range"));
            }
        }
        let _ = (cue_offset, list_offset);

        Ok(Self {
            d,
            little_endian,
            data_offset,
            data_size,
            channels,
            sample_rate,
            avg_bytes_per_second,
            loop_count,
            loop_start,
            loop_end,
            sample_count,
            setup_packet_offset,
            first_audio_packet_offset,
            blocksize_0_pow,
            blocksize_1_pow,
            inline_codebooks: opts.inline_codebooks,
            full_setup: opts.full_setup,
            header_triad_present,
            old_packet_headers,
            no_granule,
            mod_packets,
        })
    }

    /// Modern 2 or 6 byte packet header.
    fn packet(&self, offset: i64, no_granule: bool) -> Result<Packet> {
        let size = Self::u16_at(self.d, self.little_endian, offset)?;
        let granule = if no_granule { 0 } else { Self::u32_at(self.d, self.little_endian, offset + 2)? };
        let header_size = if no_granule { 2 } else { 6 };
        Ok(Packet { header_size, size, granule, payload_offset: offset + header_size, next_offset: offset + header_size + size as i64 })
    }

    /// Old 8 byte packet header.
    fn packet8(&self, offset: i64) -> Result<Packet> {
        let size = Self::u32_at(self.d, self.little_endian, offset)?;
        let granule = Self::u32_at(self.d, self.little_endian, offset + 4)?;
        Ok(Packet { header_size: 8, size, granule, payload_offset: offset + 8, next_offset: offset + 8 + size as i64 })
    }

    fn payload(&self, p: &Packet) -> Result<&'a [u8]> {
        let start = p.payload_offset as usize;
        self.d.get(start..start + p.size as usize).ok_or_else(|| eso_error!("ww2ogg: file truncated"))
    }

    fn put_vorbis_header(os: &mut BitOggWriter, ty: u8) -> Result<()> {
        os.put(ty as u32, 8)?;
        for &c in b"vorbis" {
            os.put(c as u32, 8)?;
        }
        Ok(())
    }

    /// Returns `(mode_blockflag, mode_bits)` when the setup packet was rebuilt field by field.
    fn generate_ogg_header(&self, os: &mut BitOggWriter, codebooks: &[u8]) -> Result<Option<(Vec<bool>, u32)>> {
        // identification packet
        Self::put_vorbis_header(os, 1)?;
        os.put(0, 32)?; // version
        os.put(self.channels, 8)?;
        os.put(self.sample_rate, 32)?;
        os.put(0, 32)?; // bitrate max
        os.put(self.avg_bytes_per_second.wrapping_mul(8), 32)?; // nominal
        os.put(0, 32)?; // bitrate min
        os.put(self.blocksize_0_pow as u32, 4)?;
        os.put(self.blocksize_1_pow as u32, 4)?;
        os.put(1, 1)?; // framing
        os.flush_page(false, false)?;

        // comment packet
        Self::put_vorbis_header(os, 3)?;
        let vendor = b"converted from Audiokinetic Wwise by ww2ogg (eso_common port)";
        os.put(vendor.len() as u32, 32)?;
        for &c in vendor {
            os.put(c as u32, 8)?;
        }
        if self.loop_count == 0 {
            os.put(0, 32)?;
        } else {
            os.put(2, 32)?;
            for s in [format!("LoopStart={}", self.loop_start), format!("LoopEnd={}", self.loop_end)] {
                os.put(s.len() as u32, 32)?;
                for &c in s.as_bytes() {
                    os.put(c as u32, 8)?;
                }
            }
        }
        os.put(1, 1)?; // framing
        os.flush_page(false, false)?;

        // setup packet
        Self::put_vorbis_header(os, 5)?;
        let setup_packet = self.packet(self.data_offset + self.setup_packet_offset as i64, self.no_granule)?;
        if setup_packet.granule != 0 {
            return Err(eso_error!("ww2ogg: setup packet granule != 0"));
        }
        let start = setup_packet.payload_offset as usize;
        let ss = &mut BitReader::new(self.d.get(start..).ok_or_else(|| eso_error!("ww2ogg: file truncated"))?);

        let codebook_count_less1 = ss.read(8)?;
        let codebook_count = codebook_count_less1 + 1;
        os.put(codebook_count_less1, 8)?;

        if self.inline_codebooks {
            for _ in 0..codebook_count {
                if self.full_setup {
                    copy_codebook(ss, os)?;
                } else {
                    rebuild_codebook(ss, 0, os)?;
                }
            }
        } else {
            let lib = CodebookLibrary::new(codebooks)?;
            for _ in 0..codebook_count {
                let id = ss.read(10)?;
                match lib.codebook(id) {
                    Some(cb) => rebuild_codebook(&mut BitReader::new(cb), cb.len(), os)?,
                    None => {
                        if id == 0x342 {
                            let ident = ss.read(14)?;
                            if ident == 0x1590 {
                                // starts with BCV, probably --full-setup
                                return Err(eso_error!("ww2ogg: invalid codebook id 0x342, try full setup"));
                            }
                        }
                        return Err(eso_error!("ww2ogg: invalid codebook id {}", id));
                    }
                }
            }
        }

        // Time domain transforms (placeholder)
        os.put(0, 6)?;
        os.put(0, 16)?;

        let mut modes = None;
        if self.full_setup {
            while ss.total_bits < setup_packet.size as usize * 8 {
                let b = ss.read(1)?;
                os.put(b, 1)?;
            }
        } else {
            modes = Some(Self::rebuild_setup_tail(ss, os, self.channels, codebook_count)?);
        }

        os.flush_page(false, false)?;

        if (ss.total_bits + 7) / 8 != setup_packet.size as usize {
            return Err(eso_error!("ww2ogg: didn't read exactly setup packet"));
        }
        if setup_packet.next_offset != self.data_offset + self.first_audio_packet_offset as i64 {
            return Err(eso_error!("ww2ogg: first audio packet doesn't follow setup packet"));
        }
        Ok(modes)
    }

    /// Floors, residues, mappings and modes of a stripped setup packet.
    fn rebuild_setup_tail(ss: &mut BitReader, os: &mut BitOggWriter, channels: u32, codebook_count: u32) -> Result<(Vec<bool>, u32)> {
        // floors
        let floor_count_less1 = ss.read(6)?;
        let floor_count = floor_count_less1 + 1;
        os.put(floor_count_less1, 6)?;

        for _ in 0..floor_count {
            os.put(1, 16)?; // always floor type 1

            let floor1_partitions = ss.read(5)?;
            os.put(floor1_partitions, 5)?;

            let mut partition_class_list = Vec::with_capacity(floor1_partitions as usize);
            let mut maximum_class = 0;
            for _ in 0..floor1_partitions {
                let c = ss.read(4)?;
                os.put(c, 4)?;
                partition_class_list.push(c);
                maximum_class = maximum_class.max(c);
            }

            let mut class_dimensions_list = vec![0u32; maximum_class as usize + 1];
            for j in 0..=maximum_class as usize {
                let dims_less1 = ss.read(3)?;
                os.put(dims_less1, 3)?;
                class_dimensions_list[j] = dims_less1 + 1;

                let subclasses = ss.read(2)?;
                os.put(subclasses, 2)?;
                if subclasses != 0 {
                    let masterbook = ss.read(8)?;
                    os.put(masterbook, 8)?;
                    if masterbook >= codebook_count {
                        return Err(eso_error!("ww2ogg: invalid floor1 masterbook"));
                    }
                }
                for _ in 0..(1u32 << subclasses) {
                    let subclass_book_plus1 = ss.read(8)?;
                    os.put(subclass_book_plus1, 8)?;
                    let subclass_book = subclass_book_plus1 as i32 - 1;
                    if subclass_book >= 0 && subclass_book as u32 >= codebook_count {
                        return Err(eso_error!("ww2ogg: invalid floor1 subclass book"));
                    }
                }
            }

            let multiplier_less1 = ss.read(2)?;
            os.put(multiplier_less1, 2)?;
            let rangebits = ss.read(4)?;
            os.put(rangebits, 4)?;

            for &class in &partition_class_list {
                for _ in 0..class_dimensions_list[class as usize] {
                    let x = ss.read(rangebits)?;
                    os.put(x, rangebits)?;
                }
            }
        }

        // residues
        let residue_count_less1 = ss.read(6)?;
        let residue_count = residue_count_less1 + 1;
        os.put(residue_count_less1, 6)?;

        for _ in 0..residue_count {
            let residue_type = ss.read(2)?;
            os.put(residue_type, 16)?;
            if residue_type > 2 {
                return Err(eso_error!("ww2ogg: invalid residue type"));
            }

            let begin = ss.read(24)?;
            let end = ss.read(24)?;
            let partition_size_less1 = ss.read(24)?;
            let classifications_less1 = ss.read(6)?;
            let classbook = ss.read(8)?;
            let classifications = classifications_less1 + 1;
            os.put(begin, 24)?;
            os.put(end, 24)?;
            os.put(partition_size_less1, 24)?;
            os.put(classifications_less1, 6)?;
            os.put(classbook, 8)?;
            if classbook >= codebook_count {
                return Err(eso_error!("ww2ogg: invalid residue classbook"));
            }

            let mut cascade = Vec::with_capacity(classifications as usize);
            for _ in 0..classifications {
                let mut high_bits = 0;
                let low_bits = ss.read(3)?;
                os.put(low_bits, 3)?;
                let bitflag = ss.read(1)?;
                os.put(bitflag, 1)?;
                if bitflag != 0 {
                    high_bits = ss.read(5)?;
                    os.put(high_bits, 5)?;
                }
                cascade.push(high_bits * 8 + low_bits);
            }

            for &c in &cascade {
                for k in 0..8 {
                    if c & (1 << k) != 0 {
                        let book = ss.read(8)?;
                        os.put(book, 8)?;
                        if book >= codebook_count {
                            return Err(eso_error!("ww2ogg: invalid residue book"));
                        }
                    }
                }
            }
        }

        // mappings
        let mapping_count_less1 = ss.read(6)?;
        let mapping_count = mapping_count_less1 + 1;
        os.put(mapping_count_less1, 6)?;

        for _ in 0..mapping_count {
            os.put(0, 16)?; // mapping type 0, the only one

            let submaps_flag = ss.read(1)?;
            os.put(submaps_flag, 1)?;
            let mut submaps = 1;
            if submaps_flag != 0 {
                let submaps_less1 = ss.read(4)?;
                submaps = submaps_less1 + 1;
                os.put(submaps_less1, 4)?;
            }

            let square_polar_flag = ss.read(1)?;
            os.put(square_polar_flag, 1)?;
            if square_polar_flag != 0 {
                let coupling_steps_less1 = ss.read(8)?;
                os.put(coupling_steps_less1, 8)?;
                let bits = ilog(channels.wrapping_sub(1));
                for _ in 0..=coupling_steps_less1 {
                    let magnitude = ss.read(bits)?;
                    let angle = ss.read(bits)?;
                    os.put(magnitude, bits)?;
                    os.put(angle, bits)?;
                    if angle == magnitude || magnitude >= channels || angle >= channels {
                        return Err(eso_error!("ww2ogg: invalid coupling"));
                    }
                }
            }

            // a rare reserved field not removed by Ak!
            let reserved = ss.read(2)?;
            os.put(reserved, 2)?;
            if reserved != 0 {
                return Err(eso_error!("ww2ogg: mapping reserved field nonzero"));
            }

            if submaps > 1 {
                for _ in 0..channels {
                    let mux = ss.read(4)?;
                    os.put(mux, 4)?;
                    if mux >= submaps {
                        return Err(eso_error!("ww2ogg: mapping_mux >= submaps"));
                    }
                }
            }

            for _ in 0..submaps {
                let time_config = ss.read(8)?; // unused time domain transform placeholder
                os.put(time_config, 8)?;
                let floor_number = ss.read(8)?;
                os.put(floor_number, 8)?;
                if floor_number >= floor_count {
                    return Err(eso_error!("ww2ogg: invalid floor mapping"));
                }
                let residue_number = ss.read(8)?;
                os.put(residue_number, 8)?;
                if residue_number >= residue_count {
                    return Err(eso_error!("ww2ogg: invalid residue mapping"));
                }
            }
        }

        // modes
        let mode_count_less1 = ss.read(6)?;
        let mode_count = mode_count_less1 + 1;
        os.put(mode_count_less1, 6)?;

        let mode_bits = ilog(mode_count - 1);
        let mut mode_blockflag = Vec::with_capacity(mode_count as usize);
        for _ in 0..mode_count {
            let block_flag = ss.read(1)?;
            os.put(block_flag, 1)?;
            mode_blockflag.push(block_flag != 0);

            os.put(0, 16)?; // windowtype
            os.put(0, 16)?; // transformtype

            let mapping = ss.read(8)?;
            os.put(mapping, 8)?;
            if mapping >= mapping_count {
                return Err(eso_error!("ww2ogg: invalid mode mapping"));
            }
        }
        os.put(1, 1)?; // framing

        Ok((mode_blockflag, mode_bits))
    }

    fn generate_ogg_header_with_triad(&self, os: &mut BitOggWriter) -> Result<()> {
        let mut offset = self.data_offset + self.setup_packet_offset as i64;

        // information (identification) packet
        {
            let p = self.packet8(offset)?;
            if p.granule != 0 {
                return Err(eso_error!("ww2ogg: information packet granule != 0"));
            }
            let pl = self.payload(&p)?;
            if pl.first() != Some(&1) {
                return Err(eso_error!("ww2ogg: wrong type for information packet"));
            }
            for &c in pl {
                os.put(c as u32, 8)?;
            }
            os.flush_page(false, false)?;
            offset = p.next_offset;
        }

        // comment packet
        {
            let p = self.packet8(offset)?;
            if p.granule != 0 {
                return Err(eso_error!("ww2ogg: comment packet granule != 0"));
            }
            let pl = self.payload(&p)?;
            if pl.first() != Some(&3) {
                return Err(eso_error!("ww2ogg: wrong type for comment packet"));
            }
            for &c in pl {
                os.put(c as u32, 8)?;
            }
            os.flush_page(false, false)?;
            offset = p.next_offset;
        }

        // setup packet
        {
            let p = self.packet8(offset)?;
            if p.granule != 0 {
                return Err(eso_error!("ww2ogg: setup packet granule != 0"));
            }
            let start = p.payload_offset as usize;
            let ss = &mut BitReader::new(self.d.get(start..).ok_or_else(|| eso_error!("ww2ogg: file truncated"))?);

            let ty = ss.read(8)?;
            if ty != 5 {
                return Err(eso_error!("ww2ogg: wrong type for setup packet"));
            }
            os.put(ty, 8)?;
            for _ in 0..6 {
                let c = ss.read(8)?; // 'vorbis'
                os.put(c, 8)?;
            }

            let codebook_count_less1 = ss.read(8)?;
            os.put(codebook_count_less1, 8)?;
            for _ in 0..=codebook_count_less1 {
                copy_codebook(ss, os)?;
            }

            while ss.total_bits < p.size as usize * 8 {
                let b = ss.read(1)?;
                os.put(b, 1)?;
            }
            os.flush_page(false, false)?;
            offset = p.next_offset;
        }

        if offset != self.data_offset + self.first_audio_packet_offset as i64 {
            return Err(eso_error!("ww2ogg: first audio packet doesn't follow setup packet"));
        }
        Ok(())
    }

    fn generate_ogg(&self, codebooks: &[u8]) -> Result<Vec<u8>> {
        let mut os = BitOggWriter::new();
        let mut modes: Option<(Vec<bool>, u32)> = None;

        if self.header_triad_present {
            self.generate_ogg_header_with_triad(&mut os)?;
        } else {
            modes = self.generate_ogg_header(&mut os, codebooks)?;
        }

        let data_end = self.data_offset + self.data_size;
        let mut offset = self.data_offset + self.first_audio_packet_offset as i64;
        let mut prev_blockflag = false;

        // granule computation for streams without granule positions (see module docs)
        let compute_granules = self.no_granule && modes.is_some();
        let mut prev_blocksize: Option<u64> = None;
        let mut granule_acc: u64 = 0;

        while offset < data_end {
            let pkt = if self.old_packet_headers { self.packet8(offset)? } else { self.packet(offset, self.no_granule)? };
            if offset + pkt.header_size > data_end {
                return Err(eso_error!("ww2ogg: page header truncated"));
            }
            let size = pkt.size as usize;
            if size == 0 {
                offset = pkt.next_offset;
                continue;
            }
            let payload = self.payload(&pkt)?;
            let next_offset = pkt.next_offset;

            os.granule = if pkt.granule == 0xFFFF_FFFF { 1 } else { pkt.granule };

            // mode number of this packet (needed for rebuilding mod packets and for granules)
            if self.mod_packets {
                let Some((mode_blockflag, mode_bits)) = modes.as_ref() else {
                    return Err(eso_error!("ww2ogg: didn't load mode_blockflag"));
                };
                let mode_bits = *mode_bits;

                // OUT: 1 bit packet type (0 == audio)
                os.put(0, 1)?;

                let mut br = BitReader::new(payload);
                let mode_number = br.read(mode_bits)?;
                os.put(mode_number, mode_bits)?;
                let remainder = br.read(8 - mode_bits)?;

                let this_flag = *mode_blockflag.get(mode_number as usize).ok_or_else(|| eso_error!("ww2ogg: invalid mode number {}", mode_number))?;
                if this_flag {
                    // long window, peek at the next packet
                    let mut next_blockflag = false;
                    if next_offset + pkt.header_size <= data_end {
                        let np = self.packet(next_offset, self.no_granule)?;
                        if np.size > 0 {
                            let npl = self.payload(&np)?;
                            let nm = BitReader::new(npl).read(mode_bits)?;
                            next_blockflag = *mode_blockflag.get(nm as usize).ok_or_else(|| eso_error!("ww2ogg: invalid mode number {}", nm))?;
                        }
                    }
                    os.put(prev_blockflag as u32, 1)?; // previous window type
                    os.put(next_blockflag as u32, 1)?; // next window type
                }
                prev_blockflag = this_flag;
                os.put(remainder, 8 - mode_bits)?;

                if compute_granules {
                    Self::advance_granule(&mut granule_acc, &mut prev_blocksize, this_flag, self.blocksize_0_pow, self.blocksize_1_pow);
                }
            } else {
                os.put(payload[0] as u32, 8)?;

                if compute_granules {
                    let (mode_blockflag, mode_bits) = modes.as_ref().unwrap();
                    // standard packet: 1 type bit, then the mode number
                    let mut br = BitReader::new(payload);
                    br.read(1)?;
                    let mode_number = br.read(*mode_bits)?;
                    let flag = mode_blockflag.get(mode_number as usize).copied().unwrap_or(false);
                    Self::advance_granule(&mut granule_acc, &mut prev_blocksize, flag, self.blocksize_0_pow, self.blocksize_1_pow);
                }
            }

            for &c in &payload[1..] {
                os.put(c as u32, 8)?;
            }

            offset = next_offset;
            let is_last = offset == data_end;

            if compute_granules {
                let mut g = granule_acc;
                if is_last && self.sample_count != 0 {
                    g = g.min(self.sample_count as u64);
                }
                os.granule = g.min(u32::MAX as u64 - 1) as u32;
            }
            os.flush_page(false, is_last)?;
        }
        if offset > data_end {
            return Err(eso_error!("ww2ogg: page truncated"));
        }

        Ok(os.out)
    }

    /// Vorbis: a packet yields (prev_blocksize / 4 + blocksize / 4) samples; the first yields none.
    fn advance_granule(acc: &mut u64, prev: &mut Option<u64>, long_block: bool, b0: u8, b1: u8) {
        let bs = 1u64 << if long_block { b1 } else { b0 };
        if let Some(p) = *prev {
            *acc += p / 4 + bs / 4;
        }
        *prev = Some(bs);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc_matches_reference() {
        // CRC-32 (poly 0x04C11DB7, init 0, no reflection, no xor-out) of "123456789" is 0x89A1897F
        assert_eq!(ogg_crc(b"123456789"), 0x89A1_897F);
    }

    #[test]
    fn bit_roundtrip() {
        let mut w = BitOggWriter::new();
        w.put(0b101, 3).unwrap();
        w.put(0x1234, 16).unwrap();
        w.put(1, 1).unwrap();
        w.flush_page(false, true).unwrap();
        // payload starts after 27 + 1 header bytes
        let payload = &w.out[28..];
        let mut r = BitReader::new(payload);
        assert_eq!(r.read(3).unwrap(), 0b101);
        assert_eq!(r.read(16).unwrap(), 0x1234);
        assert_eq!(r.read(1).unwrap(), 1);
    }

    #[test]
    fn library_parses_and_rebuilds_every_codebook() {
        let lib = CodebookLibrary::new(DEFAULT_CODEBOOKS).unwrap();
        let n = lib.offsets.len() - 1;
        assert!(n > 500);
        for i in 0..n as u32 {
            let cb = lib.codebook(i).unwrap();
            let mut os = BitOggWriter::new();
            rebuild_codebook(&mut BitReader::new(cb), cb.len(), &mut os).unwrap_or_else(|e| panic!("codebook {i}: {e}"));
            os.flush_bits().unwrap();
            // the rebuilt codebook must be a valid full codebook: copy_codebook consumes it exactly
            let full = os.payload.clone();
            let mut os2 = BitOggWriter::new();
            let mut br = BitReader::new(&full);
            copy_codebook(&mut br, &mut os2).unwrap_or_else(|e| panic!("copy of codebook {i}: {e}"));
            os2.flush_bits().unwrap();
            assert_eq!(os2.payload, full, "codebook {i}");
            assert_eq!((br.total_bits + 7) / 8, full.len(), "codebook {i} size");
        }
        assert!(lib.codebook(n as u32).is_none());
    }
}
