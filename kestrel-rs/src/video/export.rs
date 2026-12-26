//! Saving recordings as MP4 files.
//!
//! Two sources end up here. A recording an NVR serves over HTTP is already a
//! container, and is copied into an MP4 as it is. A recording replayed over
//! Baichuan arrives as bare H.264/H.265 frames, which are written to a raw
//! elementary-stream file first and then copied into an MP4 the same way —
//! ffmpeg's raw demuxer works out the codec parameters an MP4 needs, and the
//! frames are given even timestamps at the rate the recording ran at.
//!
//! Neither path re-encodes: the picture is the device's own.

use std::path::Path;

use ffmpeg_next as ffmpeg;

/// What [`to_mp4_while`] fails with when told to stop.
pub const CANCELLED: &str = "cancelled";

/// Copy whatever `input` (a URL or a file path) holds into an MP4 at `out`.
///
/// `fps`, when given, sets the raw demuxer's frame rate and gives every packet a
/// timestamp at that rate — for an elementary stream, which carries none of its
/// own. A container input keeps the timestamps it has.
pub fn to_mp4(input: &str, fps: Option<f64>, out: &Path) -> Result<(), String> {
    mux(&[Source { input, fps }], out, &mut || true)
}

/// As [`to_mp4`], giving up between packets once `keep_going` says no — for a
/// download over the network, which can take a long time.
pub fn to_mp4_while(input: &str, fps: Option<f64>, out: &Path, keep_going: &mut dyn FnMut() -> bool) -> Result<(), String> {
    mux(&[Source { input, fps }], out, keep_going)
}

/// A raw video elementary stream at `fps`, with `audio` beside it when there is
/// any: a file the demuxer can describe by itself, such as ADTS AAC, which
/// carries its own rate and timing. Both start at the same instant.
pub fn elementary_to_mp4(video: &str, fps: f64, audio: Option<&str>, out: &Path) -> Result<(), String> {
    let mut sources = vec![Source { input: video, fps: Some(fps) }];
    if let Some(audio) = audio {
        sources.push(Source { input: audio, fps: None });
    }
    mux(&sources, out, &mut || true)
}

/// One input to [`mux`]; `fps` as in [`to_mp4`].
struct Source<'a> {
    input: &'a str,
    fps: Option<f64>,
}

/// One opened input: its context, where each of its streams goes, and the
/// frame clock for an elementary stream.
struct Opened {
    ictx: ffmpeg::format::context::Input,
    mapping: Vec<Option<usize>>,
    step: Option<f64>,
    written: i64,
}

/// Copy every video and audio stream of `sources` into one MP4, interleaved by
/// time. The first source must give the video.
fn mux(sources: &[Source], out: &Path, keep_going: &mut dyn FnMut() -> bool) -> Result<(), String> {
    ffmpeg::init().map_err(|e| e.to_string())?;
    let mut octx = ffmpeg::format::output_as(&out, "mp4").map_err(|e| format!("{}: {e}", out.display()))?;

    let mut opened = Vec::new();
    for source in sources {
        let mut options = ffmpeg::Dictionary::new();
        if let Some(fps) = source.fps {
            options.set("framerate", &format!("{fps:.3}"));
        }
        let ictx = ffmpeg::format::input_with_dictionary(&source.input, options)
            .map_err(|e| format!("{}: {e}", source.input))?;
        // Video (and audio, when there is some) only, each to a stream of its own.
        let mut mapping: Vec<Option<usize>> = vec![None; ictx.nb_streams() as usize];
        for (index, stream) in ictx.streams().enumerate() {
            let medium = stream.parameters().medium();
            if medium != ffmpeg::media::Type::Video && medium != ffmpeg::media::Type::Audio {
                continue;
            }
            let mut ost = octx
                .add_stream(ffmpeg::encoder::find(ffmpeg::codec::Id::None))
                .map_err(|e| e.to_string())?;
            ost.set_parameters(stream.parameters());
            // Let the MP4 muxer choose the tag; a raw stream's would not suit it.
            unsafe {
                (*ost.parameters().as_mut_ptr()).codec_tag = 0;
            }
            mapping[index] = Some(ost.index());
        }
        opened.push(Opened { ictx, mapping, step: source.fps.map(|fps| 1.0 / fps), written: 0 });
    }
    if opened.first().map_or(true, |o| o.mapping.iter().all(Option::is_none)) {
        return Err("no video in the recording".into());
    }
    octx.write_header().map_err(|e| e.to_string())?;

    // The next packet of each input, timed for the output, so the earliest of
    // them is always the one written: a player reading the file front to back
    // then finds sound and picture side by side.
    let mut next: Vec<Option<(f64, ffmpeg::Packet)>> = Vec::new();
    for o in opened.iter_mut() {
        next.push(read_next(o, &octx)?);
    }
    loop {
        if !keep_going() {
            return Err(CANCELLED.into());
        }
        let earliest = next
            .iter()
            .enumerate()
            .filter_map(|(i, n)| n.as_ref().map(|(at, _)| (i, *at)))
            .min_by(|a, b| a.1.total_cmp(&b.1));
        let Some((i, _)) = earliest else { break };
        let (_, packet) = next[i].take().unwrap();
        packet.write_interleaved(&mut octx).map_err(|e| e.to_string())?;
        next[i] = read_next(&mut opened[i], &octx)?;
    }
    octx.write_trailer().map_err(|e| e.to_string())?;
    Ok(())
}

/// The input's next packet for a stream that is kept, its timestamps set for
/// the output, with when it falls in seconds; `None` once the input is done.
fn read_next(o: &mut Opened, octx: &ffmpeg::format::context::Output) -> Result<Option<(f64, ffmpeg::Packet)>, String> {
    let mut packet = ffmpeg::Packet::empty();
    loop {
        match packet.read(&mut o.ictx) {
            Ok(()) => {}
            Err(ffmpeg::Error::Eof) => return Ok(None),
            // A damaged packet in the middle: skip it, as ffmpeg's packet iterator does.
            Err(_) => continue,
        }
        let index = packet.stream();
        let Some(out_index) = o.mapping.get(index).copied().flatten() else { continue };
        let out_base = octx.stream(out_index).ok_or("output stream vanished")?.time_base();
        match o.step {
            // An elementary stream: time each frame by its place in the stream.
            Some(step) => {
                let at = (o.written as f64 * step / f64::from(out_base)).round() as i64;
                packet.set_pts(Some(at));
                packet.set_dts(Some(at));
                packet.set_duration((step / f64::from(out_base)).round() as i64);
                o.written += 1;
            }
            None => {
                let in_base = o.ictx.stream(index).ok_or("input stream vanished")?.time_base();
                packet.rescale_ts(in_base, out_base);
            }
        }
        packet.set_position(-1);
        packet.set_stream(out_index);
        let at = packet.dts().or(packet.pts()).unwrap_or(0) as f64 * f64::from(out_base);
        return Ok(Some((at, packet)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A raw H.264 stream becomes an MP4 a player can open, at the rate asked for:
    /// its duration is its frame count over that rate.
    #[test]
    fn an_elementary_stream_becomes_an_mp4_at_its_frame_rate() {
        let dir = std::env::temp_dir().join(format!("kestrel-export-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let es = dir.join("clip.h264");
        std::fs::write(&es, include_bytes!("testdata/synthetic_h264.bin")).unwrap();
        let mp4 = dir.join("clip.mp4");

        to_mp4(es.to_str().unwrap(), Some(10.0), &mp4).expect("remux");

        let input = ffmpeg::format::input(&mp4).expect("the MP4 opens");
        let video = input.streams().best(ffmpeg::media::Type::Video).expect("a video stream");
        let frames = video.frames();
        let seconds = input.duration() as f64 / f64::from(ffmpeg::ffi::AV_TIME_BASE);
        assert!(frames > 0, "frames were written");
        assert!(
            (seconds - frames as f64 / 10.0).abs() < 0.25,
            "{frames} frames at 10 fps should last ~{}s, got {seconds}s",
            frames as f64 / 10.0
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Video with a sound file beside it: both tracks in the MP4, starting together.
    #[test]
    fn sound_beside_the_video_becomes_its_audio_track() {
        let dir = std::env::temp_dir().join(format!("kestrel-export-sound-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let es = dir.join("clip.h264");
        std::fs::write(&es, include_bytes!("testdata/synthetic_h264.bin")).unwrap();
        let aac = dir.join("clip.aac");
        std::fs::write(&aac, include_bytes!("testdata/synthetic_aac.adts")).unwrap();
        let mp4 = dir.join("clip.mp4");

        elementary_to_mp4(es.to_str().unwrap(), 10.0, Some(aac.to_str().unwrap()), &mp4).expect("mux");

        let input = ffmpeg::format::input(&mp4).expect("the MP4 opens");
        assert!(input.streams().best(ffmpeg::media::Type::Video).is_some(), "video");
        let audio = input.streams().best(ffmpeg::media::Type::Audio).expect("sound");
        assert_eq!(audio.parameters().id(), ffmpeg::codec::Id::AAC);
        assert!(audio.frames() > 0 || audio.duration() > 0, "sound was written");
        for stream in input.streams() {
            assert!(stream.start_time() <= 0, "{:?} starts late: {}", stream.parameters().medium(), stream.start_time());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
