//! Minimal, streaming, variable-frame-rate WebM (EBML/Matroska) muxer for AV1
//! (`V_AV1` + `av1C`).
//!
//! Frames are written sequentially as `SimpleBlock`s inside unknown-size
//! `Cluster`s within an unknown-size `Segment`, with `Void` placeholders for
//! `SeekHead` and `Duration`. If a recording is truncated or abruptly stopped
//! before [`WebmMuxer::finish`], the stream remains a valid WebM file up to the
//! last completed frame. When finalized on a seekable writer (`Write + Seek`),
//! [`WebmMuxer::finish`] appends `Cues` and patches exact `Segment`/`Cluster`
//! sizes, `SeekHead`, and `Duration` in place.

use std::fmt;
use std::io::{self, Seek, SeekFrom, Write};

use crate::encoder::Config;
use crate::obu::{OBU_TEMPORAL_DELIMITER, seq_level_idx, write_sequence_header};

/// Default Matroska/WebM timestamp scale: 1,000,000 ns = 1 ms per tick.
const TIMESTAMP_SCALE_NS: u64 = 1_000_000;
const VIDEO_TRACK_NUMBER: u64 = 1;
const VIDEO_TRACK_UID: u64 = 1;
const TRACK_TYPE_VIDEO: u64 = 1;

/// EBML unknown-length 8-byte VINT (all 56 data bits set to 1).
const VINT_UNKNOWN_SIZE: [u8; 8] = [0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF];
/// Maximum data size representable in an 8-byte EBML VINT (`2^56 - 2`).
const MAX_VINT_SIZE: u64 = (1u64 << 56) - 2;

/// Reserved space at the start of `Segment` for `SeekHead` + trailing `Void`.
/// Three `Seek` entries (`Info`, `Tracks`, `Cues`) take at most 68 bytes even
/// with 8-byte offsets, leaving at least 12 bytes (`>= 2`) for the filler `Void`.
const SEEK_HEAD_SLOT_LEN: usize = 80;
/// Exact encoded length of `Duration` (`0x4489` + `0x88` + 8-byte `f64`).
const DURATION_ELEMENT_LEN: usize = 11;

// EBML / Matroska / WebM element IDs (pre-encoded VINTs).
const ID_EBML: &[u8] = &[0x1A, 0x45, 0xDF, 0xA3];
const ID_EBML_VERSION: &[u8] = &[0x42, 0x86];
const ID_EBML_READ_VERSION: &[u8] = &[0x42, 0xF7];
const ID_EBML_MAX_ID_LENGTH: &[u8] = &[0x42, 0xF2];
const ID_EBML_MAX_SIZE_LENGTH: &[u8] = &[0x42, 0xF3];
const ID_DOC_TYPE: &[u8] = &[0x42, 0x82];
const ID_DOC_TYPE_VERSION: &[u8] = &[0x42, 0x87];
const ID_DOC_TYPE_READ_VERSION: &[u8] = &[0x42, 0x85];
const ID_VOID: u8 = 0xEC;

const ID_SEGMENT: &[u8] = &[0x18, 0x53, 0x80, 0x67];
const ID_SEEK_HEAD: &[u8] = &[0x11, 0x4D, 0x9B, 0x74];
const ID_SEEK: &[u8] = &[0x4D, 0xBB];
const ID_SEEK_ID: &[u8] = &[0x53, 0xAB];
const ID_SEEK_POSITION: &[u8] = &[0x53, 0xAC];

const ID_INFO: &[u8] = &[0x15, 0x49, 0xA9, 0x66];
const ID_TIMESTAMP_SCALE: &[u8] = &[0x2A, 0xD7, 0xB1];
const ID_MUXING_APP: &[u8] = &[0x4D, 0x80];
const ID_WRITING_APP: &[u8] = &[0x57, 0x41];
const ID_DURATION: &[u8] = &[0x44, 0x89];

const ID_TRACKS: &[u8] = &[0x16, 0x54, 0xAE, 0x6B];
const ID_TRACK_ENTRY: &[u8] = &[0xAE];
const ID_TRACK_NUMBER: &[u8] = &[0xD7];
const ID_TRACK_UID: &[u8] = &[0x73, 0xC5];
const ID_TRACK_TYPE: &[u8] = &[0x83];
const ID_FLAG_LACING: &[u8] = &[0x9C];
const ID_CODEC_ID: &[u8] = &[0x86];
const ID_CODEC_PRIVATE: &[u8] = &[0x63, 0xA2];
const ID_VIDEO: &[u8] = &[0xE0];
const ID_PIXEL_WIDTH: &[u8] = &[0xB0];
const ID_PIXEL_HEIGHT: &[u8] = &[0xBA];
const ID_COLOUR: &[u8] = &[0x55, 0xB0];
const ID_MATRIX_COEFFICIENTS: &[u8] = &[0x55, 0xB1];
const ID_BITS_PER_CHANNEL: &[u8] = &[0x55, 0xB2];
const ID_CHROMA_SUBSAMPLING_HORZ: &[u8] = &[0x55, 0xB3];
const ID_CHROMA_SUBSAMPLING_VERT: &[u8] = &[0x55, 0xB4];
const ID_RANGE: &[u8] = &[0x55, 0xB9];
const ID_TRANSFER_CHARACTERISTICS: &[u8] = &[0x55, 0xBA];
const ID_PRIMARIES: &[u8] = &[0x55, 0xBB];

const ID_CLUSTER: &[u8] = &[0x1F, 0x43, 0xB6, 0x75];
const ID_CLUSTER_TIMESTAMP: &[u8] = &[0xE7];
const ID_SIMPLE_BLOCK: &[u8] = &[0xA3];

const ID_CUES: &[u8] = &[0x1C, 0x53, 0xBB, 0x6B];
const ID_CUE_POINT: &[u8] = &[0xBB];
const ID_CUE_TIME: &[u8] = &[0xB3];
const ID_CUE_TRACK_POSITIONS: &[u8] = &[0xB7];
const ID_CUE_TRACK: &[u8] = &[0xF7];
const ID_CUE_CLUSTER_POSITION: &[u8] = &[0xF1];

/// Errors returned by [`WebmMuxer`].
#[derive(Debug)]
pub enum WebmError {
    /// Video dimensions are invalid for AV1 Main Profile single-tile coding.
    InvalidDimensions { width: u32, height: u32 },
    /// Frame payload was empty (or contained only Temporal Delimiter OBUs).
    EmptyFrame,
    /// Frame timestamp went backwards relative to the previous frame.
    NonMonotonicTimestamp { previous_ms: u64, current_ms: u64 },
    /// Final duration was earlier than the last written frame's timestamp.
    InvalidDuration {
        last_frame_ms: u64,
        duration_ms: u64,
    },
    /// Underlying writer I/O error.
    Io(io::Error),
}

impl fmt::Display for WebmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidDimensions { width, height } => {
                write!(f, "invalid WebM AV1 video dimensions {width}x{height}")
            }
            Self::EmptyFrame => write!(f, "AV1 frame payload is empty"),
            Self::NonMonotonicTimestamp {
                previous_ms,
                current_ms,
            } => write!(
                f,
                "non-monotonic frame timestamp {current_ms} ms after {previous_ms} ms"
            ),
            Self::InvalidDuration {
                last_frame_ms,
                duration_ms,
            } => write!(
                f,
                "WebM duration {duration_ms} ms precedes last frame timestamp {last_frame_ms} ms"
            ),
            Self::Io(err) => err.fmt(f),
        }
    }
}

impl std::error::Error for WebmError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for WebmError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

#[derive(Debug, Clone, Copy)]
struct ClusterSpan {
    /// Stream offset of the 8-byte unknown-size VINT after `ID_CLUSTER`.
    size_pos: u64,
    /// Stream offset of the first byte of `Cluster` payload (`size_pos + 8`).
    data_start: u64,
    /// Finalized payload byte length (filled when the cluster closes).
    payload_len: u64,
    /// Cluster base timestamp in milliseconds.
    timestamp_ms: u64,
}

#[derive(Debug, Clone, Copy)]
struct CueEntry {
    timestamp_ms: u64,
    /// Byte offset of the keyframe's `Cluster` element relative to `segment_data_start`.
    cluster_offset: u64,
}

/// Streaming, variable-frame-rate WebM muxer for AV1 (`V_AV1` + `av1C`).
#[derive(Debug)]
pub struct WebmMuxer<W> {
    writer: W,
    bytes_written: u64,
    segment_size_pos: u64,
    segment_data_start: u64,
    seek_head_pos: u64,
    info_offset: u64,
    duration_slot_pos: u64,
    tracks_offset: u64,
    current_cluster: Option<ClusterSpan>,
    clusters: Vec<ClusterSpan>,
    cues: Vec<CueEntry>,
    last_timestamp_ms: Option<u64>,
    frame_count: u64,
    scratch: Vec<u8>,
}

impl<W> WebmMuxer<W> {
    /// Exact number of bytes written to the underlying writer so far.
    pub fn bytes_written(&self) -> u64 {
        self.bytes_written
    }

    /// Number of video frames written so far.
    pub fn frame_count(&self) -> u64 {
        self.frame_count
    }

    /// Timestamp (in milliseconds) of the most recently written frame, if any.
    pub fn last_timestamp_ms(&self) -> Option<u64> {
        self.last_timestamp_ms
    }

    /// Borrow the underlying writer.
    pub fn writer(&self) -> &W {
        &self.writer
    }

    /// Mutably borrow the underlying writer (for example, to call `flush`).
    pub fn writer_mut(&mut self) -> &mut W {
        &mut self.writer
    }

    /// Unwrap the underlying writer without finalizing `Cues` or patching headers.
    ///
    /// The bytes already written remain a valid streaming WebM file up to the
    /// last completed frame.
    pub fn into_inner(self) -> W {
        self.writer
    }

    /// Exact byte length of the `Cues` element that [`Self::finish`] or
    /// [`Self::finish_streaming`] will append given the keyframes written so far.
    pub fn cues_bytes(&self) -> usize {
        cues_element_len(&self.cues, None)
    }

    /// Exact finalized WebM file size (including trailing `Cues`) if `av1_frame`
    /// were written next with `timestamp_ms` and `is_keyframe`.
    ///
    /// Useful for enforcing an exact output byte cap before committing a frame.
    pub fn projected_total_bytes(
        &self,
        av1_frame: &[u8],
        timestamp_ms: u64,
        is_keyframe: bool,
    ) -> Result<u64, WebmError> {
        self.validate_timestamp(timestamp_ms)?;
        let payload_len = stripped_obus_len(av1_frame);
        if payload_len == 0 {
            return Err(WebmError::EmptyFrame);
        }
        let need_new_cluster = self.needs_new_cluster(timestamp_ms, is_keyframe);
        let mut frame_bytes = 0usize;
        if need_new_cluster {
            frame_bytes += cluster_header_len(timestamp_ms);
        }
        frame_bytes += simple_block_len(payload_len);

        let extra_cue = if is_keyframe {
            debug_assert!(need_new_cluster);
            Some(CueEntry {
                timestamp_ms,
                cluster_offset: self.bytes_written - self.segment_data_start,
            })
        } else {
            None
        };
        let cues_len = cues_element_len(&self.cues, extra_cue);
        Ok(self.bytes_written + frame_bytes as u64 + cues_len as u64)
    }

    fn validate_timestamp(&self, timestamp_ms: u64) -> Result<(), WebmError> {
        if let Some(previous_ms) = self.last_timestamp_ms
            && timestamp_ms < previous_ms
        {
            return Err(WebmError::NonMonotonicTimestamp {
                previous_ms,
                current_ms: timestamp_ms,
            });
        }
        Ok(())
    }

    fn needs_new_cluster(&self, timestamp_ms: u64, is_keyframe: bool) -> bool {
        match self.current_cluster {
            None => true,
            Some(cluster) => is_keyframe || timestamp_ms - cluster.timestamp_ms > i16::MAX as u64,
        }
    }
}

impl<W: Write> WebmMuxer<W> {
    /// Write the WebM EBML header, `Segment`, `Void` placeholders, `Info`, and
    /// AV1 `Tracks` (`V_AV1` + `av1C`) to `writer`.
    pub fn new(mut writer: W, width: u32, height: u32) -> Result<Self, WebmError> {
        Config {
            width,
            height,
            base_q_idx: 0,
        }
        .validate()
        .map_err(|_| WebmError::InvalidDimensions { width, height })?;

        let mut header = Vec::with_capacity(256);

        // 1. EBML header.
        let mut ebml = Vec::with_capacity(48);
        write_uint_element(&mut ebml, ID_EBML_VERSION, 1);
        write_uint_element(&mut ebml, ID_EBML_READ_VERSION, 1);
        write_uint_element(&mut ebml, ID_EBML_MAX_ID_LENGTH, 4);
        write_uint_element(&mut ebml, ID_EBML_MAX_SIZE_LENGTH, 8);
        write_bytes_element(&mut ebml, ID_DOC_TYPE, b"webm");
        write_uint_element(&mut ebml, ID_DOC_TYPE_VERSION, 4);
        write_uint_element(&mut ebml, ID_DOC_TYPE_READ_VERSION, 2);
        write_master_element(&mut header, ID_EBML, &ebml);

        // 2. Segment (unknown size while streaming).
        header.extend_from_slice(ID_SEGMENT);
        let segment_size_pos = header.len() as u64;
        header.extend_from_slice(&VINT_UNKNOWN_SIZE);
        let segment_data_start = header.len() as u64;

        // 3. Reserved Void slot for SeekHead.
        let seek_head_pos = header.len() as u64;
        write_void(&mut header, SEEK_HEAD_SLOT_LEN);

        // 4. Info (with an 11-byte Void slot reserved for Duration).
        let info_offset = header.len() as u64 - segment_data_start;
        let mut info = Vec::with_capacity(48);
        write_uint_element(&mut info, ID_TIMESTAMP_SCALE, TIMESTAMP_SCALE_NS);
        write_bytes_element(&mut info, ID_MUXING_APP, b"ap");
        write_bytes_element(&mut info, ID_WRITING_APP, b"ap");
        let duration_rel_offset = info.len();
        write_void(&mut info, DURATION_ELEMENT_LEN);
        let info_payload_offset = header.len() + ID_INFO.len() + vint_size_len(info.len() as u64);
        let duration_slot_pos = (info_payload_offset + duration_rel_offset) as u64;
        write_master_element(&mut header, ID_INFO, &info);

        // 5. Tracks (single V_AV1 video track with av1C CodecPrivate and BT.709 full-range Colour).
        let tracks_offset = header.len() as u64 - segment_data_start;
        let tracks = build_tracks_payload(width, height);
        write_master_element(&mut header, ID_TRACKS, &tracks);

        writer.write_all(&header)?;
        let bytes_written = header.len() as u64;

        Ok(Self {
            writer,
            bytes_written,
            segment_size_pos,
            segment_data_start,
            seek_head_pos,
            info_offset,
            duration_slot_pos,
            tracks_offset,
            current_cluster: None,
            clusters: Vec::new(),
            cues: Vec::new(),
            last_timestamp_ms: None,
            frame_count: 0,
            scratch: Vec::with_capacity(16 * 1024),
        })
    }

    /// Write one encoded AV1 frame at `timestamp_ms` (milliseconds since the
    /// start of the recording).
    ///
    /// Any `OBU_TEMPORAL_DELIMITER` OBUs present in `av1_frame` (such as those
    /// emitted by [`crate::Encoder`]) are stripped automatically as required by
    /// the Matroska/WebM `V_AV1` specification.
    pub fn write_frame(
        &mut self,
        av1_frame: &[u8],
        timestamp_ms: u64,
        is_keyframe: bool,
    ) -> Result<(), WebmError> {
        self.validate_timestamp(timestamp_ms)?;
        let payload_len = stripped_obus_len(av1_frame);
        if payload_len == 0 {
            return Err(WebmError::EmptyFrame);
        }

        let need_new_cluster = self.needs_new_cluster(timestamp_ms, is_keyframe);
        self.scratch.clear();

        let (next_cluster, cluster_ts, new_cue) = if need_new_cluster {
            let cluster_pos = self.bytes_written;
            let cluster_offset = cluster_pos - self.segment_data_start;
            self.scratch.extend_from_slice(ID_CLUSTER);
            let size_pos = cluster_pos + ID_CLUSTER.len() as u64;
            self.scratch.extend_from_slice(&VINT_UNKNOWN_SIZE);
            let data_start = size_pos + VINT_UNKNOWN_SIZE.len() as u64;
            write_uint_element(&mut self.scratch, ID_CLUSTER_TIMESTAMP, timestamp_ms);

            let span = ClusterSpan {
                size_pos,
                data_start,
                payload_len: 0,
                timestamp_ms,
            };
            let cue = is_keyframe.then_some(CueEntry {
                timestamp_ms,
                cluster_offset,
            });
            (Some(span), timestamp_ms, cue)
        } else {
            let open = self
                .current_cluster
                .expect("existing cluster when !need_new_cluster");
            (None, open.timestamp_ms, None)
        };

        let rel_ts = i16::try_from(timestamp_ms - cluster_ts)
            .expect("cluster boundary ensures relative timestamp fits in i16");
        let block_size = (4 + payload_len) as u64;
        self.scratch.extend_from_slice(ID_SIMPLE_BLOCK);
        write_vint_size(&mut self.scratch, block_size);
        // Track 1 as a 1-byte EBML VINT (`0x80 | 1`).
        self.scratch.push(0x80 | (VIDEO_TRACK_NUMBER as u8));
        self.scratch.extend_from_slice(&rel_ts.to_be_bytes());
        self.scratch.push(if is_keyframe { 0x80 } else { 0x00 });
        let written_payload = write_stripped_obus(av1_frame, &mut self.scratch);
        debug_assert_eq!(written_payload, payload_len);

        self.writer.write_all(&self.scratch)?;

        if let Some(span) = next_cluster {
            if let Some(mut prev) = self.current_cluster.replace(span) {
                prev.payload_len = self.bytes_written - prev.data_start;
                self.clusters.push(prev);
            }
            if let Some(cue) = new_cue {
                self.cues.push(cue);
            }
        }
        self.bytes_written += self.scratch.len() as u64;
        self.last_timestamp_ms = Some(timestamp_ms);
        self.frame_count += 1;
        Ok(())
    }

    /// Finalize a non-seekable stream by appending `Cues` (if any keyframes
    /// were written) and flushing `writer`.
    ///
    /// `Segment` and `Cluster` sizes remain unknown-length, which is valid WebM.
    pub fn finish_streaming(mut self) -> Result<W, WebmError> {
        if !self.cues.is_empty() {
            let cues = encode_cues(&self.cues);
            self.writer.write_all(&cues)?;
            self.bytes_written += cues.len() as u64;
        }
        self.writer.flush()?;
        Ok(self.writer)
    }
}

impl<W: Write + Seek> WebmMuxer<W> {
    /// Finalize the WebM file on a seekable writer: append `Cues`, patch exact
    /// `Segment` and `Cluster` sizes, write `SeekHead`, and write `Duration`
    /// from the last frame's timestamp (when non-zero).
    pub fn finish(self) -> Result<W, WebmError> {
        self.finish_impl(None)
    }

    /// Finalize the WebM file on a seekable writer with an explicit total
    /// `duration_ms` (for example, when the screen stayed settled after the
    /// last written frame).
    pub fn finish_with_duration(self, duration_ms: u64) -> Result<W, WebmError> {
        if let Some(last_frame_ms) = self.last_timestamp_ms
            && duration_ms < last_frame_ms
        {
            return Err(WebmError::InvalidDuration {
                last_frame_ms,
                duration_ms,
            });
        }
        self.finish_impl(Some(duration_ms))
    }

    fn finish_impl(mut self, explicit_duration_ms: Option<u64>) -> Result<W, WebmError> {
        let current_pos = self.writer.stream_position()?;
        let base_offset = current_pos.checked_sub(self.bytes_written).ok_or_else(|| {
            io::Error::other("writer position moved behind WebmMuxer bytes_written")
        })?;

        if let Some(mut open) = self.current_cluster.take() {
            open.payload_len = self.bytes_written - open.data_start;
            self.clusters.push(open);
        }

        let cues_offset = if !self.cues.is_empty() {
            let offset = self.bytes_written - self.segment_data_start;
            let cues = encode_cues(&self.cues);
            self.writer.write_all(&cues)?;
            self.bytes_written += cues.len() as u64;
            Some(offset)
        } else {
            None
        };

        let segment_payload_len = self.bytes_written - self.segment_data_start;

        // 1. Patch Segment size.
        self.writer
            .seek(SeekFrom::Start(base_offset + self.segment_size_pos))?;
        self.writer
            .write_all(&vint_size_fixed8(segment_payload_len))?;

        // 2. Patch SeekHead + trailing Void inside the reserved 80-byte slot.
        let seek_head_block =
            build_seek_head_slot(self.info_offset, self.tracks_offset, cues_offset);
        self.writer
            .seek(SeekFrom::Start(base_offset + self.seek_head_pos))?;
        self.writer.write_all(&seek_head_block)?;

        // 3. Patch Duration inside Info when positive.
        let duration_ms = explicit_duration_ms.or(self.last_timestamp_ms).unwrap_or(0);
        if duration_ms > 0 {
            let mut dur = [0u8; DURATION_ELEMENT_LEN];
            dur[0..2].copy_from_slice(ID_DURATION);
            dur[2] = 0x88; // 8-byte float payload
            dur[3..11].copy_from_slice(&(duration_ms as f64).to_be_bytes());
            self.writer
                .seek(SeekFrom::Start(base_offset + self.duration_slot_pos))?;
            self.writer.write_all(&dur)?;
        }

        // 4. Patch each Cluster's 8-byte VINT size.
        for cluster in &self.clusters {
            self.writer
                .seek(SeekFrom::Start(base_offset + cluster.size_pos))?;
            self.writer
                .write_all(&vint_size_fixed8(cluster.payload_len))?;
        }

        // 5. Restore cursor to the end of the file and flush.
        self.writer
            .seek(SeekFrom::Start(base_offset + self.bytes_written))?;
        self.writer.flush()?;
        Ok(self.writer)
    }
}

/// Build the `av1C` `AV1CodecConfigurationRecord` (`CodecPrivate` for `V_AV1`)
/// matching [`crate::Encoder`]'s Main Profile 8-bit 4:2:0 Sequence Header.
fn build_av1c(width: u32, height: u32) -> Vec<u8> {
    let level = seq_level_idx(width, height) as u8;
    let mut out = Vec::with_capacity(32);
    // marker = 1 | version = 1
    out.push(0x81);
    // seq_profile = 0 (Main) | seq_level_idx_0 (5 bits)
    out.push(level & 0x1F);
    // seq_tier_0 = 0 | high_bitdepth = 0 | twelve_bit = 0 | monochrome = 0 |
    // chroma_subsampling_x = 1 | chroma_subsampling_y = 1 | chroma_sample_position = 0
    out.push(0x0C);
    // reserved (3) = 0 | initial_presentation_delay_present = 0 | reserved (4) = 0
    out.push(0x00);
    // configOBUs: complete Sequence Header OBU with obu_has_size_field = 1.
    write_sequence_header(&mut out, width, height);
    out
}

fn build_tracks_payload(width: u32, height: u32) -> Vec<u8> {
    let mut colour = Vec::with_capacity(32);
    write_uint_element(&mut colour, ID_MATRIX_COEFFICIENTS, 1); // BT.709
    write_uint_element(&mut colour, ID_BITS_PER_CHANNEL, 8);
    write_uint_element(&mut colour, ID_CHROMA_SUBSAMPLING_HORZ, 1); // 4:2:0
    write_uint_element(&mut colour, ID_CHROMA_SUBSAMPLING_VERT, 1); // 4:2:0
    write_uint_element(&mut colour, ID_RANGE, 2); // full range (0..255)
    write_uint_element(&mut colour, ID_TRANSFER_CHARACTERISTICS, 1); // BT.709
    write_uint_element(&mut colour, ID_PRIMARIES, 1); // BT.709

    let mut video = Vec::with_capacity(48);
    write_uint_element(&mut video, ID_PIXEL_WIDTH, u64::from(width));
    write_uint_element(&mut video, ID_PIXEL_HEIGHT, u64::from(height));
    write_master_element(&mut video, ID_COLOUR, &colour);

    let av1c = build_av1c(width, height);
    let mut track = Vec::with_capacity(128);
    write_uint_element(&mut track, ID_TRACK_NUMBER, VIDEO_TRACK_NUMBER);
    write_uint_element(&mut track, ID_TRACK_UID, VIDEO_TRACK_UID);
    write_uint_element(&mut track, ID_TRACK_TYPE, TRACK_TYPE_VIDEO);
    write_uint_element(&mut track, ID_FLAG_LACING, 0);
    write_bytes_element(&mut track, ID_CODEC_ID, b"V_AV1");
    write_bytes_element(&mut track, ID_CODEC_PRIVATE, &av1c);
    write_master_element(&mut track, ID_VIDEO, &video);

    let mut tracks = Vec::with_capacity(track.len() + 8);
    write_master_element(&mut tracks, ID_TRACK_ENTRY, &track);
    tracks
}

fn build_seek_head_slot(
    info_offset: u64,
    tracks_offset: u64,
    cues_offset: Option<u64>,
) -> [u8; SEEK_HEAD_SLOT_LEN] {
    let mut entries = Vec::with_capacity(64);
    write_seek_entry(&mut entries, ID_INFO, info_offset);
    write_seek_entry(&mut entries, ID_TRACKS, tracks_offset);
    if let Some(offset) = cues_offset {
        write_seek_entry(&mut entries, ID_CUES, offset);
    }

    let mut buf = Vec::with_capacity(SEEK_HEAD_SLOT_LEN);
    write_master_element(&mut buf, ID_SEEK_HEAD, &entries);
    debug_assert!(
        buf.len() + 2 <= SEEK_HEAD_SLOT_LEN,
        "SeekHead ({} bytes) exceeded reserved slot ({SEEK_HEAD_SLOT_LEN} bytes)",
        buf.len()
    );
    let remaining = SEEK_HEAD_SLOT_LEN - buf.len();
    write_void(&mut buf, remaining);
    debug_assert_eq!(buf.len(), SEEK_HEAD_SLOT_LEN);

    let mut slot = [0u8; SEEK_HEAD_SLOT_LEN];
    slot.copy_from_slice(&buf);
    slot
}

fn write_seek_entry(out: &mut Vec<u8>, target_id: &[u8], position: u64) {
    let mut entry = Vec::with_capacity(20);
    write_bytes_element(&mut entry, ID_SEEK_ID, target_id);
    write_uint_element(&mut entry, ID_SEEK_POSITION, position);
    write_master_element(out, ID_SEEK, &entry);
}

fn encode_cues(cues: &[CueEntry]) -> Vec<u8> {
    let mut payload = Vec::with_capacity(cues.len() * 24);
    for cue in cues {
        let mut track_pos = Vec::with_capacity(16);
        write_uint_element(&mut track_pos, ID_CUE_TRACK, VIDEO_TRACK_NUMBER);
        write_uint_element(&mut track_pos, ID_CUE_CLUSTER_POSITION, cue.cluster_offset);

        let mut point = Vec::with_capacity(24);
        write_uint_element(&mut point, ID_CUE_TIME, cue.timestamp_ms);
        write_master_element(&mut point, ID_CUE_TRACK_POSITIONS, &track_pos);
        write_master_element(&mut payload, ID_CUE_POINT, &point);
    }
    let mut out = Vec::with_capacity(payload.len() + 12);
    write_master_element(&mut out, ID_CUES, &payload);
    out
}

fn cue_point_len(cue: CueEntry) -> usize {
    let cue_track_len = ID_CUE_TRACK.len() + 1 + uint_len(VIDEO_TRACK_NUMBER);
    let cue_pos_len = ID_CUE_CLUSTER_POSITION.len() + 1 + uint_len(cue.cluster_offset);
    let track_pos_payload = cue_track_len + cue_pos_len;
    let track_pos_len =
        ID_CUE_TRACK_POSITIONS.len() + vint_size_len(track_pos_payload as u64) + track_pos_payload;

    let cue_time_len = ID_CUE_TIME.len() + 1 + uint_len(cue.timestamp_ms);
    let point_payload = cue_time_len + track_pos_len;
    ID_CUE_POINT.len() + vint_size_len(point_payload as u64) + point_payload
}

fn cues_element_len(cues: &[CueEntry], extra: Option<CueEntry>) -> usize {
    let mut payload = 0usize;
    for &cue in cues {
        payload += cue_point_len(cue);
    }
    if let Some(cue) = extra {
        payload += cue_point_len(cue);
    }
    if payload == 0 {
        return 0;
    }
    ID_CUES.len() + vint_size_len(payload as u64) + payload
}

fn cluster_header_len(timestamp_ms: u64) -> usize {
    ID_CLUSTER.len()
        + VINT_UNKNOWN_SIZE.len()
        + ID_CLUSTER_TIMESTAMP.len()
        + 1
        + uint_len(timestamp_ms)
}

fn simple_block_len(payload_len: usize) -> usize {
    let block_size = 4 + payload_len;
    ID_SIMPLE_BLOCK.len() + vint_size_len(block_size as u64) + block_size
}

/// Iterator over non-Temporal-Delimiter OBU byte slices within an AV1 temporal unit.
struct StrippedObus<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> StrippedObus<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }
}

impl<'a> Iterator for StrippedObus<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<Self::Item> {
        while self.pos < self.data.len() {
            let start = self.pos;
            let header = self.data[start];
            let obu_type = (header >> 3) & 0x0F;
            let has_extension = (header & 0x04) != 0;
            let has_size_field = (header & 0x02) != 0;
            let after_hdr = start + 1 + usize::from(has_extension);
            if after_hdr > self.data.len() {
                self.pos = self.data.len();
                return Some(&self.data[start..]);
            }
            if !has_size_field {
                self.pos = self.data.len();
                if obu_type == OBU_TEMPORAL_DELIMITER {
                    return None;
                }
                return Some(&self.data[start..]);
            }
            let Some((obu_size, leb_len)) = read_leb128(&self.data[after_hdr..]) else {
                self.pos = self.data.len();
                return Some(&self.data[start..]);
            };
            let Some(end) = after_hdr.checked_add(leb_len).and_then(|p| {
                usize::try_from(obu_size)
                    .ok()
                    .and_then(|s| p.checked_add(s))
            }) else {
                self.pos = self.data.len();
                return Some(&self.data[start..]);
            };
            if end > self.data.len() {
                self.pos = self.data.len();
                return Some(&self.data[start..]);
            }
            self.pos = end;
            if obu_type == OBU_TEMPORAL_DELIMITER {
                continue;
            }
            return Some(&self.data[start..end]);
        }
        None
    }
}

fn read_leb128(buf: &[u8]) -> Option<(u64, usize)> {
    let mut value = 0u64;
    for (i, &byte) in buf.iter().take(8).enumerate() {
        value |= u64::from(byte & 0x7F) << (7 * i);
        if (byte & 0x80) == 0 {
            return Some((value, i + 1));
        }
    }
    None
}

fn stripped_obus_len(av1_frame: &[u8]) -> usize {
    StrippedObus::new(av1_frame).map(<[u8]>::len).sum()
}

fn write_stripped_obus(av1_frame: &[u8], out: &mut Vec<u8>) -> usize {
    let before = out.len();
    for obu in StrippedObus::new(av1_frame) {
        out.extend_from_slice(obu);
    }
    out.len() - before
}

/// Minimal byte length of an EBML unsigned integer (`1..=8`).
fn uint_len(value: u64) -> usize {
    if value == 0 {
        1
    } else {
        let bits = 64 - value.leading_zeros() as usize;
        bits.div_ceil(8)
    }
}

/// Minimal byte length of an EBML element size VINT (`1..=8`).
fn vint_size_len(value: u64) -> usize {
    assert!(
        value <= MAX_VINT_SIZE,
        "EBML element size {value} exceeds 8-byte VINT maximum"
    );
    for len in 1..=8usize {
        let max_for_len = (1u64 << (7 * len)) - 2;
        if value <= max_for_len {
            return len;
        }
    }
    unreachable!("value <= MAX_VINT_SIZE always fits in <= 8 bytes")
}

/// Write a minimal-length EBML element size VINT into `out`.
fn write_vint_size(out: &mut Vec<u8>, value: u64) {
    let len = vint_size_len(value);
    let marker = 1u64 << (7 * len);
    let encoded = (marker | value).to_be_bytes();
    out.extend_from_slice(&encoded[8 - len..]);
}

/// Encode `value` as a fixed 8-byte EBML size VINT (for in-place patching).
fn vint_size_fixed8(value: u64) -> [u8; 8] {
    assert!(
        value <= MAX_VINT_SIZE,
        "EBML element size {value} exceeds 8-byte VINT maximum"
    );
    ((1u64 << 56) | value).to_be_bytes()
}

fn write_master_element(out: &mut Vec<u8>, id: &[u8], payload: &[u8]) {
    out.extend_from_slice(id);
    write_vint_size(out, payload.len() as u64);
    out.extend_from_slice(payload);
}

fn write_bytes_element(out: &mut Vec<u8>, id: &[u8], bytes: &[u8]) {
    write_master_element(out, id, bytes);
}

fn write_uint_element(out: &mut Vec<u8>, id: &[u8], value: u64) {
    let len = uint_len(value);
    let be = value.to_be_bytes();
    out.extend_from_slice(id);
    out.push(0x80 | (len as u8));
    out.extend_from_slice(&be[8 - len..]);
}

/// Write an EBML `Void` element occupying exactly `total_bytes` (`2..=16_385`).
fn write_void(out: &mut Vec<u8>, total_bytes: usize) {
    assert!(
        (2..=16_385).contains(&total_bytes),
        "EBML Void total_bytes {total_bytes} out of supported range"
    );
    out.push(ID_VOID);
    if total_bytes <= 128 {
        let payload_len = total_bytes - 2;
        out.push(0x80 | (payload_len as u8));
        out.resize(out.len() + payload_len, 0);
    } else {
        let payload_len = total_bytes - 3;
        let encoded = (0x4000u16 | (payload_len as u16)).to_be_bytes();
        out.extend_from_slice(&encoded);
        out.resize(out.len() + payload_len, 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn vint_size_respects_reserved_unknown_values() {
        let encode = |v: u64| {
            let mut b = Vec::new();
            write_vint_size(&mut b, v);
            b
        };
        assert_eq!(encode(0), [0x80]);
        assert_eq!(encode(126), [0xFE]);
        // 127 = 0x7F is reserved in 1-byte VINT (unknown size), so it must use 2 bytes.
        assert_eq!(encode(127), [0x40, 0x7F]);
        assert_eq!(encode(16_382), [0x7F, 0xFE]);
        // 16_383 = 0x3FFF is reserved in 2-byte VINT, so it must use 3 bytes.
        assert_eq!(encode(16_383), [0x20, 0x3F, 0xFF]);
        assert_eq!(vint_size_fixed8(0), [0x01, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(
            vint_size_fixed8(0x0123_4567_89AB),
            [0x01, 0x00, 0x01, 0x23, 0x45, 0x67, 0x89, 0xAB]
        );
    }

    #[test]
    fn void_element_fills_exact_byte_counts() {
        for len in [2usize, 11, 12, 80, 128, 129, 256] {
            let mut out = Vec::new();
            write_void(&mut out, len);
            assert_eq!(out.len(), len);
            assert_eq!(out[0], ID_VOID);
        }
    }

    #[test]
    fn av1c_matches_main_profile_420_sequence_header() {
        let av1c = build_av1c(1280, 800);
        assert_eq!(&av1c[0..4], &[0x81, 8, 0x0C, 0x00]);
        // Byte 4 starts the Sequence Header OBU (`obu_type = 1`, `has_size = 1` -> 0x0A).
        assert_eq!(av1c[4], 0x0A);
        let mut expected_seq = Vec::new();
        write_sequence_header(&mut expected_seq, 1280, 800);
        assert_eq!(&av1c[4..], expected_seq.as_slice());

        // 3840x2160 uses Level 5.0 (seq_level_idx = 12).
        let av1c_4k = build_av1c(3840, 2160);
        assert_eq!(&av1c_4k[0..4], &[0x81, 12, 0x0C, 0x00]);
    }

    #[test]
    fn strips_temporal_delimiters_and_handles_truncated_obus_without_panic() {
        // Leading TD [0x12, 0x00] + dummy OBU_FRAME [0x32, 0x02, 0xAA, 0xBB].
        let tu = [0x12, 0x00, 0x32, 0x02, 0xAA, 0xBB];
        let mut out = Vec::new();
        assert_eq!(write_stripped_obus(&tu, &mut out), 4);
        assert_eq!(out, [0x32, 0x02, 0xAA, 0xBB]);
        assert_eq!(stripped_obus_len(&tu), 4);

        // Only a Temporal Delimiter -> empty after stripping.
        assert_eq!(stripped_obus_len(&[0x12, 0x00]), 0);

        // Malformed / truncated OBU never panics and is preserved verbatim.
        let malformed = [0x32, 0x80, 0x80];
        let mut out2 = Vec::new();
        assert_eq!(write_stripped_obus(&malformed, &mut out2), malformed.len());
        assert_eq!(out2, malformed);
    }

    #[test]
    fn muxer_rejects_invalid_inputs_and_matches_projected_size() {
        assert!(matches!(
            WebmMuxer::new(Cursor::new(Vec::new()), 0, 800),
            Err(WebmError::InvalidDimensions {
                width: 0,
                height: 800
            })
        ));

        let mut muxer = WebmMuxer::new(Cursor::new(Vec::new()), 64, 64).unwrap();
        // Empty or TD-only frame is rejected.
        assert!(matches!(
            muxer.write_frame(&[], 0, true),
            Err(WebmError::EmptyFrame)
        ));
        assert!(matches!(
            muxer.write_frame(&[0x12, 0x00], 0, true),
            Err(WebmError::EmptyFrame)
        ));

        let dummy_kf = [0x12, 0x00, 0x32, 0x02, 0xDE, 0xAD];
        let dummy_inter = [0x12, 0x00, 0x32, 0x01, 0x42];

        let p0 = muxer.projected_total_bytes(&dummy_kf, 0, true).unwrap();
        muxer.write_frame(&dummy_kf, 0, true).unwrap();
        assert_eq!(
            muxer.bytes_written() + muxer.cues_bytes() as u64,
            p0,
            "projected size must equal bytes_written + cues_bytes after keyframe"
        );

        // Non-monotonic timestamp is rejected.
        let p1 = muxer
            .projected_total_bytes(&dummy_inter, 500, false)
            .unwrap();
        muxer.write_frame(&dummy_inter, 500, false).unwrap();
        assert_eq!(muxer.bytes_written() + muxer.cues_bytes() as u64, p1);
        assert!(matches!(
            muxer.write_frame(&dummy_inter, 499, false),
            Err(WebmError::NonMonotonicTimestamp {
                previous_ms: 500,
                current_ms: 499
            })
        ));

        // Large gap (> i16::MAX ms) opens a new cluster; projected size stays exact.
        let p2 = muxer
            .projected_total_bytes(&dummy_inter, 60_000, false)
            .unwrap();
        muxer.write_frame(&dummy_inter, 60_000, false).unwrap();
        assert_eq!(muxer.bytes_written() + muxer.cues_bytes() as u64, p2);

        // Second keyframe adds a second CuePoint; projected size stays exact.
        let p3 = muxer
            .projected_total_bytes(&dummy_kf, 90_000, true)
            .unwrap();
        muxer.write_frame(&dummy_kf, 90_000, true).unwrap();
        assert_eq!(muxer.bytes_written() + muxer.cues_bytes() as u64, p3);

        // Invalid explicit duration (< last_timestamp_ms) is rejected.
        let mut bad_dur = WebmMuxer::new(Cursor::new(Vec::new()), 64, 64).unwrap();
        bad_dur.write_frame(&dummy_kf, 1000, true).unwrap();
        assert!(matches!(
            bad_dur.finish_with_duration(999),
            Err(WebmError::InvalidDuration {
                last_frame_ms: 1000,
                duration_ms: 999
            })
        ));

        let cursor = muxer.finish().unwrap();
        assert_eq!(
            cursor.get_ref().len() as u64,
            p3,
            "finalized WebM byte length must match projected_total_bytes exactly"
        );
    }

    #[test]
    fn cues_element_len_matches_encode_cues_across_scales() {
        let cues = vec![
            CueEntry {
                timestamp_ms: 0,
                cluster_offset: 120,
            },
            CueEntry {
                timestamp_ms: 300,
                cluster_offset: 1_000,
            },
            CueEntry {
                timestamp_ms: 40_000,
                cluster_offset: 200_000,
            },
            CueEntry {
                timestamp_ms: 86_400_000,
                cluster_offset: 256 * 1024 * 1024,
            },
        ];
        assert_eq!(cues_element_len(&cues, None), encode_cues(&cues).len());
        assert_eq!(
            cues_element_len(&cues[..3], Some(cues[3])),
            encode_cues(&cues).len()
        );
    }
}
