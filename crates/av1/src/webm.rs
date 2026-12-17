//! Writes the temporal units [`Encoder`] makes into a WebM file, as one
//! `V_AV1` video track. `webm-muxer` writes the container: each keyframe
//! starts a cluster and gets a cue, and [`WebmWriter::finish`] adds a frame
//! that closes the video, the Cues, the Duration, and every size. A file
//! whose writer stops before `finish` still plays up to its last whole frame.

use std::io::{Seek, Write};

use webm_muxer::{FrameOptions, Muxer, Options, TrackId, VideoCodec, VideoTrack};

pub use webm_muxer::Error as WebmError;

use crate::encoder::{Config, Encoder};
use crate::obu::{
    OBU_SEQUENCE_HEADER, OBU_TEMPORAL_DELIMITER, seq_level_idx, write_sequence_header,
};

/// The Temporal Delimiter OBU that starts each temporal unit [`Encoder`]
/// makes. The `V_AV1` mapping leaves it out of blocks.
const TEMPORAL_DELIMITER: [u8; 2] = [(OBU_TEMPORAL_DELIMITER << 3) | 0b10, 0];
const NS_PER_MS: u64 = 1_000_000;
/// The most bytes a keyframe's cue takes: the headers of a cue point and its
/// fields, a time in milliseconds, and a place in a file of up to 4 GiB.
const CUE: u64 = 32;
/// The most bytes that the closing frame takes past its own: the headers of a
/// cluster and its time, and of a block group, its block, and their fields.
const CLOSING: u64 = 64;

/// A WebM file holding one [`Encoder`]'s frames, at variable frame rate.
pub struct WebmWriter<W: Write + Seek> {
    muxer: Muxer<W>,
    track: TrackId,
    /// The frame that closes the video, which shows the last one again.
    closing: Vec<u8>,
    last_ms: Option<u64>,
    keyframes: u64,
}

impl<W: Write + Seek> WebmWriter<W> {
    /// Starts a WebM file at `writer`'s position for frames of `encoder`'s
    /// size. Nothing is written until the first frame.
    pub fn new(writer: W, encoder: &Encoder) -> Result<Self, WebmError> {
        let Config { width, height, .. } = encoder.config();
        let mut muxer = Muxer::new_seekable(writer, Options::new())?;
        let track = muxer.add_video_track(
            VideoTrack::new(VideoCodec::Av1, width, height).with_codec_private(av1c(width, height)),
        )?;
        Ok(Self {
            muxer,
            track,
            closing: encoder.repeat_frame(),
            last_ms: None,
            keyframes: 0,
        })
    }

    /// Writes one temporal unit from the encoder, `timestamp_ms` after the
    /// recording started. A unit that starts with a Sequence Header, as only
    /// the encoder's keyframes do, is marked as a keyframe. A frame whose time
    /// isn't after the previous frame's is written 1 ms after it, because a
    /// WebM track holds at most one frame per millisecond.
    pub fn write_frame(
        &mut self,
        temporal_unit: &[u8],
        timestamp_ms: u64,
    ) -> Result<(), WebmError> {
        let obus = without_delimiter(temporal_unit);
        let keyframe = obus
            .first()
            .is_some_and(|header| (header >> 3) & 0x0F == OBU_SEQUENCE_HEADER);
        let (ms, ns) = self.time(timestamp_ms)?;
        self.muxer.write_frame(self.track, obus, ns, keyframe)?;
        self.last_ms = Some(ms);
        self.keyframes += u64::from(keyframe);
        Ok(())
    }

    /// The time of a frame at `timestamp_ms`, in milliseconds and in
    /// nanoseconds: at least 1 ms after the previous frame's.
    fn time(&self, timestamp_ms: u64) -> Result<(u64, u64), WebmError> {
        let ms = match self.last_ms {
            Some(last) => timestamp_ms.max(last.saturating_add(1)),
            None => timestamp_ms,
        };
        let ns = ms
            .checked_mul(NS_PER_MS)
            .ok_or(WebmError::TimestampOutOfRange)?;
        Ok((ms, ns))
    }

    /// The bytes written so far. [`Self::finish`] adds more after them.
    pub fn bytes_written(&self) -> u64 {
        self.muxer.bytes_written()
    }

    /// The most bytes the file holds once [`Self::finish`] adds the closing
    /// frame and the Cues to the frames so far. The Cues' own header takes up
    /// to 12 bytes.
    pub fn finished_bytes(&self) -> u64 {
        let closing = self.closing.len() as u64 + CLOSING;
        self.bytes_written() + closing + 12 + self.keyframes * CUE
    }

    /// Ends the video `end_ms` after the recording started, and returns the
    /// writer at the end of the file. The last frame is shown once more, in
    /// the millisecond before the end, because a WebM file lasts until its
    /// last frame does. A file with no frame gets none. Then this writes the
    /// Cues, and fills in the Duration, the SeekHead, and every size.
    pub fn finish(mut self, end_ms: u64) -> Result<W, WebmError> {
        if self.last_ms.is_some() {
            let (_, ns) = self.time(end_ms.saturating_sub(1))?;
            self.muxer.write_frame_with(
                self.track,
                without_delimiter(&self.closing),
                ns,
                FrameOptions::new(false).with_duration(NS_PER_MS),
            )?;
        }
        self.muxer.finish()
    }
}

/// A temporal unit as a block holds it.
fn without_delimiter(temporal_unit: &[u8]) -> &[u8] {
    temporal_unit
        .strip_prefix(&TEMPORAL_DELIMITER)
        .unwrap_or(temporal_unit)
}

/// The `AV1CodecConfigurationRecord` (`av1C`) that `V_AV1` takes as
/// `CodecPrivate`, matching the Main Profile 8-bit 4:2:0 Sequence Header
/// that [`Encoder`] writes.
fn av1c(width: u32, height: u32) -> Vec<u8> {
    let mut out = vec![
        // marker = 1, version = 1
        0x81,
        // seq_profile = 0 (Main), seq_level_idx_0
        seq_level_idx(width, height) as u8,
        // seq_tier_0, high_bitdepth, twelve_bit, monochrome = 0,
        // chroma_subsampling_x = chroma_subsampling_y = 1,
        // chroma_sample_position = 0
        0x0C,
        // initial_presentation_delay_present = 0
        0x00,
    ];
    write_sequence_header(&mut out, width, height);
    out
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    fn encoder(width: u32, height: u32) -> Encoder {
        Encoder::new(Config {
            width,
            height,
            base_q_idx: 0,
        })
        .unwrap()
    }

    #[test]
    fn av1c_holds_the_level_and_the_sequence_header() {
        let av1c_desktop = av1c(1280, 800);
        assert_eq!(&av1c_desktop[..4], &[0x81, 8, 0x0C, 0x00]);
        let mut sequence_header = Vec::new();
        write_sequence_header(&mut sequence_header, 1280, 800);
        assert_eq!(&av1c_desktop[4..], sequence_header.as_slice());
        assert_eq!(&av1c(3840, 2160)[..4], &[0x81, 12, 0x0C, 0x00]);
    }

    /// Where `part` starts in `file`.
    fn find(file: &[u8], part: &[u8]) -> Option<usize> {
        file.windows(part.len()).position(|w| w == part)
    }

    #[test]
    fn frames_go_into_blocks_without_their_temporal_delimiter() {
        let mut enc = encoder(64, 64);
        let mut webm = WebmWriter::new(Cursor::new(Vec::new()), &enc).unwrap();
        let tu = enc.encode_keyframe_xrgb(&[0x40; 64 * 64 * 4]).unwrap();
        assert!(tu.starts_with(&TEMPORAL_DELIMITER));
        webm.write_frame(&tu, 0).unwrap();
        let file = webm.finish(0).unwrap().into_inner();
        assert!(find(&file, &tu[TEMPORAL_DELIMITER.len()..]).is_some());
        assert!(find(&file, &tu).is_none());
    }

    #[test]
    fn only_a_unit_with_a_sequence_header_is_marked_as_a_keyframe() {
        let mut enc = encoder(64, 64);
        let mut webm = WebmWriter::new(Cursor::new(Vec::new()), &enc).unwrap();
        let key = enc.encode_keyframe_xrgb(&[0x40; 64 * 64 * 4]).unwrap();
        webm.write_frame(&key, 0).unwrap();
        let inter = enc
            .encode_inter_xrgb(&[0x50; 64 * 64 * 4], &[u64::MAX])
            .unwrap();
        webm.write_frame(&inter, 40).unwrap();
        let file = webm.finish(80).unwrap().into_inner();
        // A SimpleBlock's flags byte comes just before its frame, and its
        // top bit marks a keyframe.
        let flags = |tu: &[u8]| file[find(&file, &tu[TEMPORAL_DELIMITER.len()..]).unwrap() - 1];
        assert_eq!(flags(&key), 0x80);
        assert_eq!(flags(&inter), 0x00);
    }

    #[test]
    fn finish_writes_one_cue_point_for_each_keyframe() {
        let mut enc = encoder(64, 64);
        let mut webm = WebmWriter::new(Cursor::new(Vec::new()), &enc).unwrap();
        for (ms, key) in [(0, true), (40, false), (6_000, true), (6_040, false)] {
            let xrgb = [ms as u8; 64 * 64 * 4];
            let tu = if key {
                enc.encode_keyframe_xrgb(&xrgb).unwrap()
            } else {
                enc.encode_inter_xrgb(&xrgb, &[u64::MAX]).unwrap()
            };
            webm.write_frame(&tu, ms).unwrap();
        }
        // The closing frame starts a cluster of its own, with no cue.
        let file = webm.finish(60_000).unwrap().into_inner();

        // An EBML size: the length marker's leading zeros, then the value.
        let size = |at: usize| {
            let len = file[at].leading_zeros() as usize + 1;
            let first = u64::from(file[at] & (0xFF >> len));
            let value = file[at + 1..at + len]
                .iter()
                .fold(first, |v, &b| (v << 8) | u64::from(b));
            (value as usize, len)
        };
        // The Cues end the file.
        const CUES: [u8; 4] = [0x1C, 0x53, 0xBB, 0x6B];
        const CUE_POINT: u8 = 0xBB;
        let cues = file.windows(4).rposition(|w| w == CUES).unwrap() + CUES.len();
        let (len, size_len) = size(cues);
        let mut at = cues + size_len;
        assert_eq!(at + len, file.len());
        let mut points = 0;
        while at < file.len() {
            assert_eq!(file[at], CUE_POINT);
            let (len, size_len) = size(at + 1);
            at += 1 + size_len + len;
            points += 1;
        }
        assert_eq!(points, 2);
    }

    #[test]
    fn a_finished_file_holds_no_more_than_the_bytes_it_was_to() {
        let mut enc = encoder(64, 64);
        let mut webm = WebmWriter::new(Cursor::new(Vec::new()), &enc).unwrap();
        let key = enc.encode_keyframe_xrgb(&[0x40; 64 * 64 * 4]).unwrap();
        // A keyframe each 10 s for 100 days, whose times take as many bytes
        // as any recording's.
        for frame in 0..864_000 {
            webm.write_frame(&key, frame * 10_000).unwrap();
        }
        let (written, most) = (webm.bytes_written(), webm.finished_bytes());
        let file = webm.finish(864_000 * 10_000).unwrap().into_inner();
        assert!(file.len() as u64 <= most, "{} > {most}", file.len());
        // The cues take far more than a few headers would.
        assert!(file.len() as u64 - written > 864_000 * CUE / 2);

        // With one keyframe, the closing frame and its cluster take more
        // than the cues leave.
        let mut webm = WebmWriter::new(Cursor::new(Vec::new()), &enc).unwrap();
        webm.write_frame(&key, 0).unwrap();
        let most = webm.finished_bytes();
        let file = webm.finish(864_000 * 10_000).unwrap().into_inner();
        assert!(file.len() as u64 <= most, "{} > {most}", file.len());
    }

    #[test]
    fn a_frame_at_the_same_millisecond_is_written_a_millisecond_later() {
        let mut enc = encoder(64, 64);
        let mut webm = WebmWriter::new(Cursor::new(Vec::new()), &enc).unwrap();
        let key = enc.encode_keyframe_xrgb(&[0x40; 64 * 64 * 4]).unwrap();
        webm.write_frame(&key, 7).unwrap();
        for _ in 0..2 {
            let inter = enc
                .encode_inter_xrgb(&[0x50; 64 * 64 * 4], &[u64::MAX])
                .unwrap();
            webm.write_frame(&inter, 7).unwrap();
        }
        let inter = enc
            .encode_inter_xrgb(&[0x60; 64 * 64 * 4], &[u64::MAX])
            .unwrap();
        webm.write_frame(&inter, 3).unwrap();
        assert_eq!(webm.last_ms, Some(10));
        webm.finish(7).unwrap();
    }

    /// The Duration in `file`, in milliseconds: an 8-byte float.
    fn duration(file: &[u8]) -> f64 {
        let at = find(file, &[0x44, 0x89, 0x88]).unwrap() + 3;
        f64::from_be_bytes(file[at..at + 8].try_into().unwrap())
    }

    #[test]
    fn the_duration_is_the_time_the_recording_ended() {
        // A frame each at the times in `frames`, and the Duration of the
        // file that ends at `end`.
        for (frames, end, expected) in [
            // One frame, and a recording that ends much later, at once, and
            // in the same millisecond, which leaves the closing frame the
            // millisecond after.
            (&[0][..], 180_000, 180_000.0),
            (&[0], 2, 2.0),
            (&[0], 1, 2.0),
            (&[0], 0, 2.0),
            // A change after a long gap, which the Duration holds once.
            (&[0, 60_000], 60_500, 60_500.0),
            // An end before the last frame, whose time was moved on.
            (&[7, 7, 7], 7, 11.0),
        ] {
            let mut enc = encoder(64, 64);
            let mut webm = WebmWriter::new(Cursor::new(Vec::new()), &enc).unwrap();
            let key = enc.encode_keyframe_xrgb(&[0x40; 64 * 64 * 4]).unwrap();
            for &at in frames {
                webm.write_frame(&key, at).unwrap();
            }
            let file = webm.finish(end).unwrap().into_inner();
            assert_eq!(duration(&file), expected, "{frames:?} to {end}");
        }
    }

    #[test]
    fn a_file_with_no_frame_gets_no_closing_frame() {
        let enc = encoder(64, 64);
        let webm = WebmWriter::new(Cursor::new(Vec::new()), &enc).unwrap();
        let file = webm.finish(1_000).unwrap().into_inner();
        assert_eq!(duration(&file), 0.0);
    }

    #[test]
    fn an_empty_frame_is_refused() {
        let enc = encoder(64, 64);
        let mut webm = WebmWriter::new(Cursor::new(Vec::new()), &enc).unwrap();
        assert!(matches!(
            webm.write_frame(&[], 0),
            Err(WebmError::InvalidFrame)
        ));
        assert!(matches!(
            webm.write_frame(&TEMPORAL_DELIMITER, 0),
            Err(WebmError::InvalidFrame)
        ));
        assert_eq!(webm.last_ms, None);
    }
}
