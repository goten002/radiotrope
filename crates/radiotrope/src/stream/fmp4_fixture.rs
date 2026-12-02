//! Fragmented MP4 (fMP4, CMAF) made for tests: an init segment and media
//! segments, as HLS stations with `#EXT-X-MAP` send them
//!
//! The layout is that of a station's packager (RadioMv's): `ftyp` and
//! `moov` in the init segment; `styp`, an optional `emsg`, `moof` and `mdat`
//! in each media segment, with a size for every frame in the `trun`.

/// A box: its size, its type and `body`
pub(crate) fn mp4_box(box_type: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut out = ((body.len() + 8) as u32).to_be_bytes().to_vec();
    out.extend_from_slice(box_type);
    out.extend_from_slice(body);
    out
}

/// A box that starts with a version and flags
fn full_box(box_type: &[u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
    let head = (u32::from(version) << 24) | flags;
    mp4_box(box_type, &[&head.to_be_bytes()[..], body].concat())
}

/// An MPEG-4 descriptor: its tag, its length and `body`
fn descriptor(tag: u8, body: &[u8]) -> Vec<u8> {
    assert!(body.len() < 128);
    [&[tag, body.len() as u8][..], body].concat()
}

/// What the track of an init segment holds
pub(crate) enum Track<'a> {
    /// AAC (`mp4a` with an `esds`), with this AudioSpecificConfig.
    /// `sl_config`: whether the `esds` has the SLConfigDescriptor that the
    /// standard asks for; stations' packagers leave it out.
    Aac { config: &'a [u8], sl_config: bool },
    /// AC-3, which nothing here decodes
    Ac3,
}

/// The audio sample entry `name`: `channels` at `rate`, then `inner` boxes
fn sample_entry(name: &[u8; 4], rate: u32, channels: u16, inner: &[u8]) -> Vec<u8> {
    let mut body = vec![0; 6];
    body.extend_from_slice(&1u16.to_be_bytes()); // data reference
    body.extend_from_slice(&[0; 8]);
    body.extend_from_slice(&channels.to_be_bytes());
    body.extend_from_slice(&16u16.to_be_bytes()); // bits per sample
    body.extend_from_slice(&[0; 4]);
    body.extend_from_slice(&(rate << 16).to_be_bytes());
    body.extend_from_slice(inner);
    mp4_box(name, &body)
}

/// The `esds` box of an AAC track
fn esds(config: &[u8], sl_config: bool) -> Vec<u8> {
    let mut decoder_config = vec![0x40, 0x15, 0, 0, 0]; // AAC, an audio stream
    decoder_config.extend_from_slice(&[0, 0, 0x01, 0xF4, 0, 0, 0x01, 0xF4]); // bitrates
    decoder_config.extend(descriptor(0x05, config));
    let mut es = vec![0, 1, 0]; // id, flags
    es.extend(descriptor(0x04, &decoder_config));
    if sl_config {
        es.extend(descriptor(0x06, &[0x02]));
    }
    full_box(b"esds", 0, 0, &descriptor(0x03, &es))
}

/// An init segment: one audio track at `rate`, whose frames are
/// `frame_duration` samples long
pub(crate) fn init_segment(track: Track, rate: u32, channels: u16, frame_duration: u32) -> Vec<u8> {
    let entry = match track {
        Track::Aac { config, sl_config } => {
            sample_entry(b"mp4a", rate, channels, &esds(config, sl_config))
        }
        Track::Ac3 => sample_entry(b"ac-3", rate, channels, &mp4_box(b"dac3", &[0x10, 0x3D, 0])),
    };
    let matrix: Vec<u8> = [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000]
        .iter()
        .flat_map(|n| n.to_be_bytes())
        .collect();

    let mut mvhd = vec![0; 8]; // times
    mvhd.extend_from_slice(&rate.to_be_bytes());
    mvhd.extend_from_slice(&[0; 4]); // duration
    mvhd.extend_from_slice(&[0, 1, 0, 0, 1, 0]); // rate, volume
    mvhd.extend_from_slice(&[0; 10]);
    mvhd.extend_from_slice(&matrix);
    mvhd.extend_from_slice(&[0; 24]);
    mvhd.extend_from_slice(&2u32.to_be_bytes()); // next track

    let mut tkhd = vec![0; 8];
    tkhd.extend_from_slice(&1u32.to_be_bytes()); // track
    tkhd.extend_from_slice(&[0; 16]);
    tkhd.extend_from_slice(&[0, 0, 0, 1, 1, 0, 0, 0]); // group, volume
    tkhd.extend_from_slice(&matrix);
    tkhd.extend_from_slice(&[0; 8]);

    let mut mdhd = vec![0; 8];
    mdhd.extend_from_slice(&rate.to_be_bytes());
    mdhd.extend_from_slice(&[0, 0, 0, 0, 0x55, 0xC4, 0, 0]); // duration, language

    let mut hdlr = vec![0; 4];
    hdlr.extend_from_slice(b"soun");
    hdlr.extend_from_slice(&[0; 12]);
    hdlr.extend_from_slice(b"SoundHandler\0");

    let dref = full_box(
        b"dref",
        0,
        0,
        &[&1u32.to_be_bytes()[..], &full_box(b"url ", 0, 1, &[])].concat(),
    );
    let stbl = [
        full_box(b"stsd", 0, 0, &[&1u32.to_be_bytes()[..], &entry].concat()),
        full_box(b"stts", 0, 0, &[0; 4]),
        full_box(b"stsc", 0, 0, &[0; 4]),
        full_box(b"stsz", 0, 0, &[0; 8]),
        full_box(b"stco", 0, 0, &[0; 4]),
    ]
    .concat();
    let minf = [
        full_box(b"smhd", 0, 0, &[0; 4]),
        mp4_box(b"dinf", &dref),
        mp4_box(b"stbl", &stbl),
    ]
    .concat();
    let mdia = [
        full_box(b"mdhd", 0, 0, &mdhd),
        full_box(b"hdlr", 0, 0, &hdlr),
        mp4_box(b"minf", &minf),
    ]
    .concat();
    let trak = [full_box(b"tkhd", 0, 3, &tkhd), mp4_box(b"mdia", &mdia)].concat();

    let mut trex = 1u32.to_be_bytes().to_vec(); // track
    trex.extend_from_slice(&1u32.to_be_bytes()); // sample description
    trex.extend_from_slice(&frame_duration.to_be_bytes());
    trex.extend_from_slice(&[0; 8]); // size, flags

    let moov = [
        full_box(b"mvhd", 0, 0, &mvhd),
        mp4_box(b"trak", &trak),
        mp4_box(b"mvex", &full_box(b"trex", 0, 0, &trex)),
    ]
    .concat();
    [
        mp4_box(b"ftyp", b"iso6\0\0\0\0iso6mp41cmfc"),
        mp4_box(b"moov", &moov),
    ]
    .concat()
}

/// A media segment: `frames`, the first of them at `start` (in samples),
/// after the boxes in `events` (`emsg`, as stations send song info)
pub(crate) fn media_segment(sequence: u32, start: u64, frames: &[&[u8]], events: &[u8]) -> Vec<u8> {
    let moof = |data_offset: u32| {
        let mut trun = (frames.len() as u32).to_be_bytes().to_vec();
        trun.extend_from_slice(&data_offset.to_be_bytes());
        for frame in frames {
            trun.extend_from_slice(&(frame.len() as u32).to_be_bytes());
        }
        let traf = [
            // The track; offsets count from the `moof`
            full_box(b"tfhd", 0, 0x02_0000, &1u32.to_be_bytes()),
            full_box(b"tfdt", 1, 0, &start.to_be_bytes()),
            // With a data offset and the size of every frame
            full_box(b"trun", 0, 0x00_0201, &trun),
        ]
        .concat();
        mp4_box(
            b"moof",
            &[
                full_box(b"mfhd", 0, 0, &sequence.to_be_bytes()),
                mp4_box(b"traf", &traf),
            ]
            .concat(),
        )
    };
    // The frames start after the `moof` and the header of the `mdat`
    let moof = moof(moof(0).len() as u32 + 8);
    [
        mp4_box(b"styp", b"msdh\0\0\0\0msdhmsixcmfc"),
        events.to_vec(),
        moof,
        mp4_box(b"mdat", &frames.concat()),
    ]
    .concat()
}

/// The frames of an ADTS stream, without their headers: what an MP4 track
/// holds. Only the AAC+ tests use it, and those don't run on Windows ARM64
#[cfg(not(all(windows, target_arch = "aarch64")))]
pub(crate) fn adts_frames(stream: &[u8]) -> Vec<&[u8]> {
    let mut frames = Vec::new();
    let mut at = 0;
    while at + 7 <= stream.len() {
        let header = &stream[at..at + 7];
        let len = ((header[3] as usize & 0x03) << 11)
            | ((header[4] as usize) << 3)
            | (header[5] as usize >> 5);
        // 9 bytes of header with a CRC
        let header_len = if header[1] & 0x01 == 0 { 9 } else { 7 };
        frames.push(&stream[at + header_len..at + len]);
        at += len;
    }
    frames
}
