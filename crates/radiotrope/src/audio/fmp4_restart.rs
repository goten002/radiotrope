//! Restart points in a fragmented MP4 (fMP4, CMAF) stream that never ends
//!
//! An HLS station with fMP4 segments is one endless MP4 to the demuxer: an
//! init segment (`ftyp`, `moov`), then fragment after fragment (`moof`,
//! `mdat`). Symphonia's MP4 reader keeps the table of every fragment it has
//! read, for seeking, so its memory grows for as long as the station plays
//! (measured: about 2 MB an hour at 6 s a fragment). And it reads one
//! `moov`: a station that changes its encoding mid-stream sends a new init
//! segment, which it skips.
//!
//! [`Fmp4Restarts`] sits between the stream and the demuxer and ends the
//! stream, as far as the demuxer can tell, at such points: every
//! [`FRAGMENTS_PER_DEMUXER`] fragments, and before a new init segment. The
//! decoder then starts a new demuxer ([`Fmp4Restarts::resume`]), which is
//! given the init segment again, and the fragments that follow. No byte of
//! audio is lost or repeated: the stream is cut between two boxes, and the
//! codec's decoder plays on when the track is the same.
//!
//! Anything that is not a fragmented MP4 passes through untouched.

use std::io::{self, Read};
use std::sync::{Arc, Mutex, MutexGuard};

/// Fragments one demuxer reads before the next one takes over. Stations
/// send fragments of 2 to 10 seconds, so a demuxer lives for a minute or
/// less and holds a few kilobytes of tables.
pub(crate) const FRAGMENTS_PER_DEMUXER: u32 = 8;

/// The longest init segment that is kept to be given again. Those of radio
/// stations are under a kilobyte; the `moov` of a whole MP4 file, which
/// lists every frame, can be megabytes, and such a file has no fragments.
const MAX_INIT_BYTES: usize = 64 * 1024;

/// Boxes that start a fragment, or come before its `moof`
const FRAGMENT_START: [&[u8; 4]; 5] = [b"styp", b"sidx", b"emsg", b"prft", b"moof"];

/// A stream with restart points: see the module. Clones read the same
/// stream.
pub(crate) struct Fmp4Restarts<R> {
    state: Arc<Mutex<State<R>>>,
}

impl<R> Clone for Fmp4Restarts<R> {
    fn clone(&self) -> Self {
        Self {
            state: self.state.clone(),
        }
    }
}

struct State<R> {
    reader: R,
    /// Fragments read between restart points
    every: u32,
    /// Not a fragmented MP4, or one that can't be followed: pass through
    plain: bool,
    /// Nothing read yet
    at_start: bool,
    /// The header of a box, while it is being read
    head: Vec<u8>,
    /// Read from the stream (or the init segment, again) and not yet
    /// passed on
    out: Vec<u8>,
    out_at: usize,
    /// What is left of the box being passed on
    body_left: u64,
    /// The box being passed on is part of the init segment
    in_init: bool,
    /// An init segment has started (`ftyp`) and its `moov` is still to come
    init_open: bool,
    /// `init` is whole: it ends with a `moov`
    init_whole: bool,
    /// The init segment in force: its `ftyp` and `moov`. Empty: unknown.
    init: Vec<u8>,
    /// The last box was an `mdat`: a fragment has just ended
    after_mdat: bool,
    /// `moof` boxes since the last restart point
    fragments: u32,
    /// At a restart point: the stream has ended for now
    held: bool,
}

impl<R: Read> Fmp4Restarts<R> {
    /// `reader`, with a restart point every `every` fragments
    pub(crate) fn every(reader: R, every: u32) -> Self {
        Self {
            state: Arc::new(Mutex::new(State {
                reader,
                every: every.max(1),
                plain: false,
                at_start: true,
                head: Vec::with_capacity(16),
                out: Vec::new(),
                out_at: 0,
                body_left: 0,
                in_init: false,
                init_open: false,
                init_whole: false,
                init: Vec::new(),
                after_mdat: false,
                fragments: 0,
                held: false,
            })),
        }
    }

    fn state(&self) -> MutexGuard<'_, State<R>> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Go on after a restart point. False when the stream is not at one:
    /// it has ended.
    pub(crate) fn resume(&self) -> bool {
        std::mem::take(&mut self.state().held)
    }
}

impl<R: Read> Read for Fmp4Restarts<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.state().read(buf)
    }
}

impl<R: Read> State<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if self.held {
                return Ok(0);
            }
            if self.out_at < self.out.len() {
                let n = buf.len().min(self.out.len() - self.out_at);
                buf[..n].copy_from_slice(&self.out[self.out_at..self.out_at + n]);
                self.out_at += n;
                return Ok(n);
            }
            if self.plain {
                return self.reader.read(buf);
            }
            if self.body_left > 0 {
                let most = buf
                    .len()
                    .min(self.body_left.min(usize::MAX as u64) as usize);
                let n = self.reader.read(&mut buf[..most])?;
                self.body_left -= n as u64;
                if self.in_init {
                    self.init.extend_from_slice(&buf[..n]);
                }
                return Ok(n);
            }
            self.next_box()?;
        }
    }

    /// Read `len` bytes of a box header into `head`. False when the stream
    /// ends first.
    fn fill_head(&mut self, len: usize) -> io::Result<bool> {
        let mut bytes = [0u8; 16];
        while self.head.len() < len {
            let n = self.reader.read(&mut bytes[..len - self.head.len()])?;
            if n == 0 {
                return Ok(false);
            }
            self.head.extend_from_slice(&bytes[..n]);
        }
        Ok(true)
    }

    /// Pass on what was read of a header, and everything after it, as it is
    fn pass_through(&mut self) {
        self.plain = true;
        self.init = Vec::new();
        self.out = std::mem::take(&mut self.head);
        self.out_at = 0;
    }

    /// Read the header of the next box at the top level, and decide whether
    /// the stream stops before it
    fn next_box(&mut self) -> io::Result<()> {
        if !self.fill_head(8)? {
            self.pass_through();
            return Ok(());
        }
        let size32 = u32::from_be_bytes([self.head[0], self.head[1], self.head[2], self.head[3]]);
        let box_type = [self.head[4], self.head[5], self.head[6], self.head[7]];
        let at_start = std::mem::take(&mut self.at_start);
        if at_start && &box_type != b"ftyp" {
            // Not an MP4 that can be streamed
            self.pass_through();
            return Ok(());
        }
        let size = match size32 {
            // To the end of the stream: no box follows
            0 => None,
            1 => {
                if !self.fill_head(16)? {
                    self.pass_through();
                    return Ok(());
                }
                let mut large = [0u8; 8];
                large.copy_from_slice(&self.head[8..16]);
                Some(u64::from_be_bytes(large))
            }
            n => Some(u64::from(n)),
        };
        let header_len = self.head.len() as u64;
        let Some(size) = size.filter(|size| *size >= header_len) else {
            self.pass_through();
            return Ok(());
        };

        // A new init segment in mid-stream: the demuxer has to start over
        // to read it. Otherwise, between two fragments once there have
        // been enough of them, if the init segment is known.
        let new_init = &box_type == b"ftyp" && !at_start;
        let enough = self.after_mdat
            && self.fragments >= self.every
            && self.init_whole
            && FRAGMENT_START.contains(&&box_type);
        if new_init {
            self.init.clear();
            self.init_whole = false;
        }
        self.out.clear();
        self.out_at = 0;
        if new_init || enough {
            self.held = true;
            self.fragments = 0;
            if enough {
                self.out.extend_from_slice(&self.init);
            }
        }

        // The init segment is kept as it goes by
        // The init segment is kept as it goes by: from its `ftyp` to its
        // `moov`, with what is between them (a `free` box, on some stations)
        if &box_type == b"ftyp" && (at_start || new_init) {
            self.init_open = true;
        } else if matches!(&box_type, b"moof" | b"mdat") {
            self.init_open = false;
        }
        self.in_init = self.init_open;
        if self.in_init {
            if self.init.len() as u64 + size > MAX_INIT_BYTES as u64 {
                self.in_init = false;
                self.init_open = false;
            } else {
                self.init.extend_from_slice(&self.head);
                if &box_type == b"moov" {
                    self.init_open = false;
                    self.init_whole = true;
                }
            }
        }
        if !self.init_open && !self.init_whole {
            self.init = Vec::new();
        }
        if &box_type == b"moof" {
            self.fragments += 1;
        }
        self.after_mdat = &box_type == b"mdat";
        self.out.append(&mut self.head);
        self.body_left = size - header_len;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream::fmp4_fixture::{init_segment, media_segment, mp4_box, Track};
    use std::io::Cursor;

    fn init(config: &[u8]) -> Vec<u8> {
        let track = Track::Aac {
            config,
            sl_config: false,
        };
        init_segment(track, 48_000, 2, 1024)
    }

    fn segment(n: u32) -> Vec<u8> {
        let frame = vec![n as u8; 100 + n as usize];
        media_segment(
            n,
            u64::from(n) * 1024,
            &[&frame],
            &mp4_box(b"emsg", &[9; 20]),
        )
    }

    /// Read to the end of the stream as the demuxer sees it, in reads of
    /// `step` bytes
    fn read_part<R: Read>(reader: &mut Fmp4Restarts<R>, step: usize) -> Vec<u8> {
        let mut part = Vec::new();
        let mut buf = vec![0; step];
        loop {
            match reader.read(&mut buf).unwrap() {
                0 => return part,
                n => part.extend_from_slice(&buf[..n]),
            }
        }
    }

    /// The parts between restart points, to the end of the stream
    fn parts(stream: &[u8], every: u32, step: usize) -> Vec<Vec<u8>> {
        let mut reader = Fmp4Restarts::every(Cursor::new(stream.to_vec()), every);
        let mut parts = vec![read_part(&mut reader, step)];
        while reader.resume() {
            parts.push(read_part(&mut reader, step));
        }
        parts
    }

    #[test]
    fn a_stream_restarts_between_fragments_with_its_init_segment() {
        let init = init(&[0x11, 0x90]);
        let segments: Vec<Vec<u8>> = (1..=7).map(segment).collect();
        let stream = [init.clone(), segments.concat()].concat();
        // However the reads fall, also in the middle of a box header
        for step in [1, 3, 7, 64, 4096] {
            let parts = parts(&stream, 3, step);
            assert_eq!(parts.len(), 3, "step {step}");
            assert_eq!(parts[0], [init.clone(), segments[..3].concat()].concat());
            assert_eq!(parts[1], [init.clone(), segments[3..6].concat()].concat());
            assert_eq!(parts[2], [init.clone(), segments[6..].concat()].concat());
        }
        // Every fragment on its own
        let parts = parts(&stream, 1, 512);
        assert_eq!(parts.len(), 7);
        assert_eq!(parts[6], [init, segments[6].clone()].concat());
    }

    #[test]
    fn an_init_segment_is_kept_with_the_boxes_between_its_ftyp_and_moov() {
        // SomaFM's has a `free` box there
        let plain = init(&[0x11, 0x90]);
        let ftyp_len = u32::from_be_bytes([plain[0], plain[1], plain[2], plain[3]]) as usize;
        let init = [
            &plain[..ftyp_len],
            &mp4_box(b"free", &[0; 39]),
            &plain[ftyp_len..],
        ]
        .concat();
        let stream = [init.clone(), segment(1), segment(2), segment(3)].concat();
        assert_eq!(
            parts(&stream, 2, 100),
            [
                [init.clone(), segment(1), segment(2)].concat(),
                [init, segment(3)].concat()
            ]
        );

        // Without a `moov` there is nothing to start a demuxer with
        let stream = [&plain[..ftyp_len], &segment(1), &segment(2), &segment(3)].concat();
        assert_eq!(parts(&stream, 1, 100).concat(), stream);
    }

    #[test]
    fn a_new_init_segment_is_a_restart_point() {
        let (first, second) = (init(&[0x11, 0x90]), init(&[0x12, 0x10]));
        assert_ne!(first, second);
        let stream = [
            first.clone(),
            segment(1),
            segment(2),
            second.clone(),
            segment(3),
            segment(4),
            segment(5),
        ]
        .concat();
        let parts = parts(&stream, 2, 100);
        assert_eq!(
            parts,
            [
                [first, segment(1), segment(2)].concat(),
                [second.clone(), segment(3), segment(4)].concat(),
                // From here on the new init segment is the one given again
                [second, segment(5)].concat(),
            ]
        );
    }

    #[test]
    fn the_end_of_the_stream_is_not_a_restart_point() {
        let stream = [init(&[0x11, 0x90]), segment(1), segment(2)].concat();
        let mut reader = Fmp4Restarts::every(Cursor::new(stream.clone()), 2);
        assert_eq!(read_part(&mut reader, 50), stream);
        assert!(!reader.resume());
        assert_eq!(read_part(&mut reader, 50), b"");

        // Cut short in a box, and in a box header: all of it is passed on
        for len in [stream.len() - 10, init(&[0x11, 0x90]).len() + 5] {
            let cut = &stream[..len];
            assert!(parts(cut, u32::MAX, 50).concat() == cut, "{len} bytes");
            let restarted = parts(cut, 1, 50).concat();
            assert!(restarted.ends_with(&cut[len - 5..]), "{len} bytes");
        }
    }

    #[test]
    fn what_is_not_fragmented_mp4_passes_through() {
        let whole_file = [
            mp4_box(b"ftyp", b"M4A \0\0\0\0"),
            mp4_box(b"moov", &[1; 300]),
            mp4_box(b"mdat", &[2; 500]),
            mp4_box(b"free", &[0; 8]),
            mp4_box(b"mdat", &[3; 500]),
        ]
        .concat();
        // An `mdat` that runs to the end of the file, and a box whose size
        // can't be
        let mut open_ended = mp4_box(b"ftyp", b"M4A \0\0\0\0");
        open_ended.extend_from_slice(&[0, 0, 0, 0]);
        open_ended.extend_from_slice(b"mdat");
        open_ended.extend_from_slice(&[4; 300]);
        let mut broken = mp4_box(b"ftyp", b"M4A \0\0\0\0");
        broken.extend_from_slice(&[0, 0, 0, 5]);
        broken.extend_from_slice(b"moof");
        broken.extend_from_slice(&[5; 300]);
        let adts = [&[0xFF, 0xF1, 0x4C, 0x80, 0x0B, 0x9F, 0xFC][..], &[6; 400]].concat();
        for stream in [whole_file, open_ended, broken, adts, vec![1, 2, 3], vec![]] {
            for step in [1, 5, 1000] {
                assert_eq!(parts(&stream, 1, step).concat(), stream, "step {step}");
            }
        }
    }

    #[test]
    fn a_large_size_box_is_followed() {
        let mut large = 1u32.to_be_bytes().to_vec();
        large.extend_from_slice(b"mdat");
        large.extend_from_slice(&(16u64 + 40).to_be_bytes());
        large.extend_from_slice(&[7; 40]);
        let init = init(&[0x11, 0x90]);
        let moof = mp4_box(b"moof", &[0; 30]);
        let fragment = [moof, large].concat();
        let stream = [init.clone(), fragment.clone(), fragment.clone()].concat();
        assert_eq!(
            parts(&stream, 1, 9),
            [
                [init.clone(), fragment.clone()].concat(),
                [init, fragment].concat()
            ]
        );
    }

    #[test]
    fn an_init_segment_too_long_to_keep_means_no_restarts() {
        let init = [
            mp4_box(b"ftyp", b"iso6\0\0\0\0"),
            mp4_box(b"moov", &vec![1; MAX_INIT_BYTES]),
        ]
        .concat();
        let stream = [init, segment(1), segment(2), segment(3)].concat();
        assert_eq!(parts(&stream, 1, 4096), std::slice::from_ref(&stream));
    }
}
