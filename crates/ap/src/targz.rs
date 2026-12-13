//! Streams a single named regular file out of a `.tar.gz` archive.
//!
//! `ap` only unpacks one executable from a release archive into an EROFS
//! image, without touching the host filesystem, and `miniz_oxide` is already
//! in `ap`'s dependency tree. Keeping this reader here avoids pulling
//! `flate2`, `crc32fast`, `tar`, `filetime`, and `xattr` into `ap`.

use std::io::{self, Read};

/// IEEE 802.3 CRC-32 table (reversed polynomial `0xedb8_8320`) used by gzip.
const GZIP_CRC_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

fn gzip_crc32(mut crc: u32, bytes: &[u8]) -> u32 {
    for &byte in bytes {
        crc = GZIP_CRC_TABLE[((crc ^ u32::from(byte)) & 0xff) as usize] ^ (crc >> 8);
    }
    crc
}

/// Streams a single RFC 1952 gzip member through `miniz_oxide`, verifying
/// the header (including optional `FHCRC`), CRC-32, and ISIZE trailer.
pub struct GzipReader<R> {
    inner: R,
    state: Box<miniz_oxide::inflate::stream::InflateState>,
    input: Vec<u8>,
    pos: usize,
    len: usize,
    crc: u32,
    isize: u32,
    done: bool,
}

impl<R: Read> GzipReader<R> {
    /// Reads and validates the RFC 1952 header from `inner`.
    pub fn new(mut inner: R) -> io::Result<Self> {
        let invalid = |message: &str| io::Error::new(io::ErrorKind::InvalidData, message);
        let mut header = [0u8; 10];
        inner
            .read_exact(&mut header)
            .map_err(|_| invalid("truncated gzip header"))?;
        if header[0] != 0x1f || header[1] != 0x8b {
            return Err(invalid("not a gzip stream"));
        }
        if header[2] != 8 {
            return Err(invalid("unsupported gzip compression method"));
        }
        let flags = header[3];
        if flags & 0xe0 != 0 {
            return Err(invalid("unknown gzip header flags"));
        }
        let mut header_crc = gzip_crc32(!0, &header);
        if flags & 0x04 != 0 {
            let mut len = [0u8; 2];
            inner
                .read_exact(&mut len)
                .map_err(|_| invalid("truncated gzip extra field"))?;
            header_crc = gzip_crc32(header_crc, &len);
            let mut left = usize::from(u16::from_le_bytes(len));
            let mut chunk = [0u8; 256];
            while left > 0 {
                let take = left.min(chunk.len());
                inner
                    .read_exact(&mut chunk[..take])
                    .map_err(|_| invalid("truncated gzip extra field"))?;
                header_crc = gzip_crc32(header_crc, &chunk[..take]);
                left -= take;
            }
        }
        for flag in [0x08u8, 0x10] {
            if flags & flag != 0 {
                let mut byte = [0u8; 1];
                loop {
                    inner
                        .read_exact(&mut byte)
                        .map_err(|_| invalid("truncated gzip header string"))?;
                    header_crc = gzip_crc32(header_crc, &byte);
                    if byte[0] == 0 {
                        break;
                    }
                }
            }
        }
        if flags & 0x02 != 0 {
            let mut crc16 = [0u8; 2];
            inner
                .read_exact(&mut crc16)
                .map_err(|_| invalid("truncated gzip header CRC"))?;
            let expected = (!header_crc & 0xffff) as u16;
            if u16::from_le_bytes(crc16) != expected {
                return Err(invalid("gzip header CRC-16 mismatch"));
            }
        }
        Ok(Self {
            inner,
            state: miniz_oxide::inflate::stream::InflateState::new_boxed(
                miniz_oxide::DataFormat::Raw,
            ),
            input: vec![0; 64 * 1024],
            pos: 0,
            len: 0,
            crc: !0,
            isize: 0,
            done: false,
        })
    }

    fn verify_trailer(&mut self) -> io::Result<()> {
        let invalid = |message: &str| io::Error::new(io::ErrorKind::InvalidData, message);
        let mut trailer = [0u8; 8];
        let buffered = (self.len - self.pos).min(8);
        trailer[..buffered].copy_from_slice(&self.input[self.pos..self.pos + buffered]);
        self.pos += buffered;
        if buffered < 8 {
            self.inner
                .read_exact(&mut trailer[buffered..])
                .map_err(|_| invalid("truncated gzip trailer"))?;
        }
        let expected_crc = u32::from_le_bytes(trailer[0..4].try_into().unwrap());
        let expected_isize = u32::from_le_bytes(trailer[4..8].try_into().unwrap());
        if !self.crc != expected_crc {
            return Err(invalid("gzip CRC-32 mismatch"));
        }
        if self.isize != expected_isize {
            return Err(invalid("gzip length mismatch"));
        }
        let mut extra = [0u8; 1];
        if self.pos < self.len || self.inner.read(&mut extra)? != 0 {
            return Err(invalid("trailing bytes after gzip stream"));
        }
        self.done = true;
        Ok(())
    }
}

impl<R: Read> Read for GzipReader<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        use miniz_oxide::inflate::stream::inflate;
        use miniz_oxide::{MZError, MZFlush, MZStatus};
        if self.done || out.is_empty() {
            return Ok(0);
        }
        loop {
            if self.pos == self.len {
                self.len = self.inner.read(&mut self.input)?;
                self.pos = 0;
            }
            let result = inflate(
                &mut self.state,
                &self.input[self.pos..self.len],
                out,
                MZFlush::None,
            );
            self.pos += result.bytes_consumed;
            if result.bytes_written > 0 {
                self.crc = gzip_crc32(self.crc, &out[..result.bytes_written]);
                self.isize = self.isize.wrapping_add(result.bytes_written as u32);
            }
            match result.status {
                Ok(MZStatus::StreamEnd) => {
                    self.verify_trailer()?;
                    return Ok(result.bytes_written);
                }
                Ok(_) | Err(MZError::Buf) => {
                    if result.bytes_written > 0 {
                        return Ok(result.bytes_written);
                    }
                    if result.bytes_consumed == 0 {
                        let message = if self.pos == self.len {
                            "truncated gzip stream"
                        } else {
                            "corrupt gzip stream"
                        };
                        return Err(io::Error::new(io::ErrorKind::InvalidData, message));
                    }
                }
                Err(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "corrupt gzip stream",
                    ));
                }
            }
        }
    }
}

/// Scans a POSIX/GNU tar stream to EOF (so a wrapping gzip stream's trailer
/// is verified) and returns `(data_offset, size)` of the single regular file
/// named `wanted` (ignoring leading `./`).
pub fn find_tar_member(mut reader: impl Read, wanted: &str) -> io::Result<(u64, u64)> {
    const MAX_META: u64 = 64 * 1024;
    let invalid = |message: String| io::Error::new(io::ErrorKind::InvalidData, message);
    let mut block = [0u8; 512];
    let mut offset = 0u64;
    let mut found: Option<(u64, u64)> = None;
    let mut next_name: Option<String> = None;
    let mut next_size: Option<u64> = None;
    while read_tar_block(&mut reader, &mut block)? {
        offset = offset
            .checked_add(512)
            .ok_or_else(|| invalid("tar archive is too large".to_string()))?;
        if block.iter().all(|&b| b == 0) {
            break;
        }
        verify_tar_checksum(&block)?;
        let header_size = parse_tar_number(&block[124..136])?;
        let typeflag = block[156];
        if typeflag == b'L' || typeflag == b'x' {
            if header_size > MAX_META {
                return Err(invalid("tar metadata entry is too large".to_string()));
            }
            let padded = header_size
                .checked_next_multiple_of(512)
                .ok_or_else(|| invalid("tar entry size overflow".to_string()))?;
            let mut meta = vec![0u8; header_size as usize];
            reader
                .read_exact(&mut meta)
                .map_err(|_| invalid("truncated tar metadata entry".to_string()))?;
            let pad = padded - header_size;
            if io::copy(&mut reader.by_ref().take(pad), &mut io::sink())? != pad {
                return Err(invalid("truncated tar metadata padding".to_string()));
            }
            offset = offset
                .checked_add(padded)
                .ok_or_else(|| invalid("tar archive is too large".to_string()))?;
            if typeflag == b'L' {
                let end = meta.iter().position(|&b| b == 0).unwrap_or(meta.len());
                let name = String::from_utf8(meta[..end].to_vec())
                    .map_err(|_| invalid("non-UTF-8 tar long name".to_string()))?;
                next_name = Some(name);
            } else {
                parse_pax_header(&meta, &mut next_name, &mut next_size)?;
            }
            continue;
        }
        let size = next_size.take().unwrap_or(header_size);
        let padded = size
            .checked_next_multiple_of(512)
            .ok_or_else(|| invalid("tar entry size overflow".to_string()))?;
        let name = match next_name.take() {
            Some(name) => name,
            None => tar_entry_name(&block)?,
        };
        let mut normalized = name.as_str();
        while let Some(rest) = normalized.strip_prefix("./") {
            normalized = rest;
        }
        if normalized == wanted {
            if typeflag != b'0' && typeflag != 0 {
                return Err(invalid(format!(
                    "tar entry `{wanted}` isn't a regular file"
                )));
            }
            if found.is_some() {
                return Err(invalid(format!(
                    "tar archive contains more than one `{wanted}`"
                )));
            }
            found = Some((offset, size));
        }
        if io::copy(&mut reader.by_ref().take(padded), &mut io::sink())? != padded {
            return Err(invalid("truncated tar entry".to_string()));
        }
        offset = offset
            .checked_add(padded)
            .ok_or_else(|| invalid("tar archive is too large".to_string()))?;
    }
    io::copy(&mut reader, &mut io::sink())?;
    found.ok_or_else(|| invalid(format!("tar archive doesn't contain `{wanted}`")))
}

fn read_tar_block(reader: &mut impl Read, block: &mut [u8; 512]) -> io::Result<bool> {
    let mut filled = 0;
    while filled < 512 {
        match reader.read(&mut block[filled..])? {
            0 if filled == 0 => return Ok(false),
            0 => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "truncated tar block",
                ));
            }
            n => filled += n,
        }
    }
    Ok(true)
}

fn verify_tar_checksum(block: &[u8; 512]) -> io::Result<()> {
    let expected = parse_tar_number(&block[148..156])?;
    let mut sum = 0u64;
    for (index, &byte) in block.iter().enumerate() {
        sum += u64::from(if (148..156).contains(&index) {
            b' '
        } else {
            byte
        });
    }
    if sum != expected {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "tar header checksum mismatch",
        ));
    }
    Ok(())
}

fn parse_tar_number(field: &[u8]) -> io::Result<u64> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid tar header number");
    if field.first().is_some_and(|&b| b & 0x80 != 0) {
        if field[0] & 0x40 != 0 {
            return Err(invalid());
        }
        let mut value = u64::from(field[0] & 0x7f);
        for &byte in &field[1..] {
            value = value
                .checked_mul(256)
                .ok_or_else(invalid)?
                .checked_add(u64::from(byte))
                .ok_or_else(invalid)?;
        }
        return Ok(value);
    }
    let text = std::str::from_utf8(field).map_err(|_| invalid())?;
    let trimmed = text.trim_matches(|c: char| c == '\0' || c == ' ');
    if trimmed.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(trimmed, 8).map_err(|_| invalid())
}

fn tar_entry_name(block: &[u8; 512]) -> io::Result<String> {
    fn cstr(slice: &[u8]) -> io::Result<&str> {
        let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
        std::str::from_utf8(&slice[..end])
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-UTF-8 tar entry name"))
    }
    let name = cstr(&block[0..100])?;
    // Only POSIX ustar (`ustar\0`) stores a path prefix at 345..500; oldgnu
    // (`ustar `) uses those bytes for atime/ctime/sparse metadata.
    if &block[257..263] == b"ustar\0" {
        let prefix = cstr(&block[345..500])?;
        if !prefix.is_empty() {
            return Ok(format!("{prefix}/{name}"));
        }
    }
    Ok(name.to_owned())
}

fn parse_pax_header(
    data: &[u8],
    name: &mut Option<String>,
    size: &mut Option<u64>,
) -> io::Result<()> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid PAX extended header");
    let mut rest = data;
    while !rest.is_empty() {
        let space = rest.iter().position(|&b| b == b' ').ok_or_else(invalid)?;
        let len: usize = std::str::from_utf8(&rest[..space])
            .map_err(|_| invalid())?
            .parse()
            .map_err(|_| invalid())?;
        if len <= space + 1 || len > rest.len() || rest[len - 1] != b'\n' {
            return Err(invalid());
        }
        let record = &rest[space + 1..len - 1];
        if let Some(eq) = record.iter().position(|&b| b == b'=') {
            let key = &record[..eq];
            let raw = &record[eq + 1..];
            if key == b"path" {
                let value = std::str::from_utf8(raw).map_err(|_| invalid())?;
                *name = Some(value.to_owned());
            } else if key == b"size" {
                let value = std::str::from_utf8(raw).map_err(|_| invalid())?;
                *size = Some(value.parse::<u64>().map_err(|_| invalid())?);
            }
        }
        rest = &rest[len..];
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tar_header(
        name: &[u8],
        size: u64,
        typeflag: u8,
        magic: &[u8; 6],
        prefix: &[u8],
    ) -> [u8; 512] {
        let mut block = [0u8; 512];
        block[..name.len()].copy_from_slice(name);
        let size_text = format!("{size:011o}\0");
        block[124..136].copy_from_slice(size_text.as_bytes());
        block[156] = typeflag;
        block[257..263].copy_from_slice(magic);
        block[345..345 + prefix.len()].copy_from_slice(prefix);
        finish_checksum(&mut block);
        block
    }

    fn finish_checksum(block: &mut [u8; 512]) {
        block[148..156].fill(b' ');
        let sum: u64 = block.iter().map(|&b| u64::from(b)).sum();
        let text = format!("{sum:06o}\0 ");
        block[148..156].copy_from_slice(text.as_bytes());
    }

    fn append_entry(tar: &mut Vec<u8>, header: [u8; 512], data: &[u8]) {
        tar.extend_from_slice(&header);
        tar.extend_from_slice(data);
        let rem = data.len() % 512;
        if rem != 0 {
            tar.resize(tar.len() + (512 - rem), 0);
        }
    }

    fn pax_record(key: &[u8], value: &[u8]) -> Vec<u8> {
        let body_len = key.len() + 1 + value.len() + 1;
        let mut total = body_len + 2;
        loop {
            let prefix = format!("{total} ");
            if prefix.len() + body_len == total {
                let mut out = prefix.into_bytes();
                out.extend_from_slice(key);
                out.push(b'=');
                out.extend_from_slice(value);
                out.push(b'\n');
                return out;
            }
            total = prefix.len() + body_len;
        }
    }

    fn make_gzip(
        payload: &[u8],
        extra: Option<&[u8]>,
        fname: Option<&[u8]>,
        fcomment: Option<&[u8]>,
        with_fhcrc: bool,
    ) -> Vec<u8> {
        let mut flags = 0u8;
        if extra.is_some() {
            flags |= 0x04;
        }
        if fname.is_some() {
            flags |= 0x08;
        }
        if fcomment.is_some() {
            flags |= 0x10;
        }
        if with_fhcrc {
            flags |= 0x02;
        }
        let mut out = vec![0x1f, 0x8b, 8, flags, 0, 0, 0, 0, 0, 255];
        if let Some(extra) = extra {
            out.extend_from_slice(&(extra.len() as u16).to_le_bytes());
            out.extend_from_slice(extra);
        }
        if let Some(fname) = fname {
            out.extend_from_slice(fname);
            out.push(0);
        }
        if let Some(fcomment) = fcomment {
            out.extend_from_slice(fcomment);
            out.push(0);
        }
        if with_fhcrc {
            let crc16 = (!gzip_crc32(!0, &out) & 0xffff) as u16;
            out.extend_from_slice(&crc16.to_le_bytes());
        }
        let compressed = miniz_oxide::deflate::compress_to_vec(payload, 6);
        out.extend_from_slice(&compressed);
        let crc = !gzip_crc32(!0, payload);
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out
    }

    #[test]
    fn pax_header_ignores_non_utf8_xattr_keys_and_reads_path_and_size() {
        let mut pax = pax_record(
            b"LIBARCHIVE.xattr.com.apple.provenance",
            &[0xff, 0xfe, 0x01],
        );
        pax.extend_from_slice(&pax_record(b"path", b"antigravity"));
        pax.extend_from_slice(&pax_record(b"size", b"5"));

        let mut tar = Vec::new();
        append_entry(
            &mut tar,
            tar_header(b"PaxHeader", pax.len() as u64, b'x', b"ustar\0", b""),
            &pax,
        );
        append_entry(
            &mut tar,
            tar_header(b"ignored", 0, b'0', b"ustar\0", b""),
            b"hello",
        );
        tar.resize(tar.len() + 1024, 0);

        let (offset, size) = find_tar_member(&tar[..], "antigravity").unwrap();
        assert_eq!(size, 5);
        assert_eq!(
            &tar[offset as usize..offset as usize + size as usize],
            b"hello"
        );
    }

    #[test]
    fn gnu_longname_and_ustar_prefix_resolve_member_while_oldgnu_ignores_prefix_area() {
        // GNU 'L' longname entry.
        let mut tar = Vec::new();
        let long_name = b"antigravity\0";
        append_entry(
            &mut tar,
            tar_header(
                b"././@LongLink",
                long_name.len() as u64,
                b'L',
                b"ustar ",
                b"",
            ),
            long_name,
        );
        append_entry(
            &mut tar,
            tar_header(b"short", 4, b'0', b"ustar ", b""),
            b"long",
        );
        tar.resize(tar.len() + 1024, 0);
        let (offset, size) = find_tar_member(&tar[..], "antigravity").unwrap();
        assert_eq!(
            &tar[offset as usize..offset as usize + size as usize],
            b"long"
        );

        // POSIX ustar combines prefix + name.
        let mut tar = Vec::new();
        append_entry(
            &mut tar,
            tar_header(b"agy", 3, b'0', b"ustar\0", b"bin"),
            b"pos",
        );
        tar.resize(tar.len() + 1024, 0);
        let (offset, size) = find_tar_member(&tar[..], "bin/agy").unwrap();
        assert_eq!(
            &tar[offset as usize..offset as usize + size as usize],
            b"pos"
        );

        // oldgnu (`ustar `) must NOT read bytes 345..500 as a prefix (they hold atime/ctime).
        let mut tar = Vec::new();
        append_entry(
            &mut tar,
            tar_header(b"antigravity", 3, b'0', b"ustar ", b"14200000000"),
            b"gnu",
        );
        tar.resize(tar.len() + 1024, 0);
        let (offset, size) = find_tar_member(&tar[..], "antigravity").unwrap();
        assert_eq!(
            &tar[offset as usize..offset as usize + size as usize],
            b"gnu"
        );
    }

    #[test]
    fn parse_tar_number_validates_base256_overflow_and_sign() {
        // Valid base-256 fitting in u64.
        let mut max_ok = [0u8; 12];
        max_ok[0] = 0x80;
        max_ok[4..12].copy_from_slice(&u64::MAX.to_be_bytes());
        assert_eq!(parse_tar_number(&max_ok).unwrap(), u64::MAX);

        // Overflow (> u64::MAX) must fail instead of silently shifting bits off.
        let mut overflow = [0u8; 12];
        overflow[0] = 0x80;
        overflow[3] = 1;
        assert!(parse_tar_number(&overflow).is_err());

        // Negative GNU base-256 (0x40 sign bit set, e.g. 0xff prefix) must fail.
        let negative = [0xffu8; 12];
        assert!(parse_tar_number(&negative).is_err());
    }

    #[test]
    fn gzip_reader_handles_optional_headers_fhcrc_and_multichunk_payload() {
        let payload: Vec<u8> = (0..150_000).map(|i| (i * 31 % 251) as u8).collect();
        let gz = make_gzip(
            &payload,
            Some(b"extra-meta"),
            Some(b"archive.tar"),
            Some(b"comment text"),
            true,
        );
        let mut out = Vec::new();
        GzipReader::new(&gz[..])
            .unwrap()
            .read_to_end(&mut out)
            .unwrap();
        assert_eq!(out, payload);

        // Bad FHCRC is rejected.
        let mut bad_fhcrc = make_gzip(b"abc", None, Some(b"a"), None, true);
        // Header is 10 bytes + "a\0" (2 bytes) + CRC16 (2 bytes at 12..14).
        bad_fhcrc[12] ^= 0xff;
        let error = GzipReader::new(&bad_fhcrc[..]).err().unwrap();
        assert!(error.to_string().contains("CRC-16"), "{error}");

        // Trailing bytes after gzip stream are rejected.
        let mut trailing = make_gzip(b"abc", None, None, None, false);
        trailing.push(0);
        let mut out = Vec::new();
        let error = GzipReader::new(&trailing[..])
            .unwrap()
            .read_to_end(&mut out)
            .unwrap_err();
        assert!(error.to_string().contains("trailing"), "{error}");
    }

    #[test]
    fn tar_rejects_bad_checksum_non_regular_and_duplicate_members() {
        // Bad checksum.
        let mut tar = Vec::new();
        let mut header = tar_header(b"antigravity", 3, b'0', b"ustar\0", b"");
        header[148] ^= 1;
        append_entry(&mut tar, header, b"abc");
        tar.resize(tar.len() + 1024, 0);
        assert!(find_tar_member(&tar[..], "antigravity").is_err());

        // Non-regular entry (symlink '2').
        let mut tar = Vec::new();
        append_entry(
            &mut tar,
            tar_header(b"antigravity", 0, b'2', b"ustar\0", b""),
            b"",
        );
        tar.resize(tar.len() + 1024, 0);
        let error = find_tar_member(&tar[..], "antigravity").unwrap_err();
        assert!(error.to_string().contains("regular file"), "{error}");

        // Duplicate entry.
        let mut tar = Vec::new();
        append_entry(
            &mut tar,
            tar_header(b"antigravity", 1, b'0', b"ustar\0", b""),
            b"a",
        );
        append_entry(
            &mut tar,
            tar_header(b"./antigravity", 1, b'0', b"ustar\0", b""),
            b"b",
        );
        tar.resize(tar.len() + 1024, 0);
        let error = find_tar_member(&tar[..], "antigravity").unwrap_err();
        assert!(error.to_string().contains("more than one"), "{error}");
    }
}
