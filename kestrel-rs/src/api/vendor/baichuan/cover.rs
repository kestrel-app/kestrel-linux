//! A battery camera's picture without waking it: its newest recording's first
//! frame, read off the NVR's disk.
//!
//! Asking a sleeping camera for a still wakes it, and a wall that asks every
//! quarter of an hour — times every client watching — is most of what flattens
//! its battery. Reolink's app does not ask: a camera behind an NVR or Home Hub
//! records each time it wakes, the recording lands on the NVR's disk, and the
//! app shows that recording's cover (`CoverPreview`, cmd 298, which reolink_aio
//! calls `snapshot_past`). Searching and reading recordings is the NVR's work;
//! the camera stays asleep.
//!
//! When the NVR will not give the cover, the recording's first two seconds are
//! downloaded instead (`DOWNLOAD_BY_TIME`, confirmed on an RLN16-410) and their
//! first keyframe kept. Either way the picture is a keyframe of H.264 or H.265,
//! turned into a JPEG by [`crate::video::keyframe`].

use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

use chrono::NaiveDateTime;

use super::hub::{self, FetchEvent};
use super::link::Reach;
use super::media::{demux, starts_with_frame, Frame, VideoCodec};
use super::{cmd, playback, replay, xml};
use crate::api::error::{Error, Result};
use crate::api::models::StreamType;

/// How far back to look for a recording when there is no picture yet.
const LOOK_BACK: chrono::Duration = chrono::Duration::hours(24);

/// The first frame of a recording, and when the recording began (device time).
pub struct Cover {
    pub jpeg: Vec<u8>,
    pub began: NaiveDateTime,
}

/// The cover of `channel`'s newest recording that began after `after`, or
/// `None` when nothing has been recorded since. `now` is the device's clock.
pub fn newest(
    reach: &Reach,
    username: &str,
    password: &str,
    channel: u32,
    after: Option<NaiveDateTime>,
    now: NaiveDateTime,
    timeout: Duration,
) -> Result<Option<Cover>> {
    let from = after.map_or(now - LOOK_BACK, |a| a.max(now - LOOK_BACK));
    let mut caller = hub::Caller::open(reach, username, password, timeout)?;
    let clips = playback::search_recordings(&mut caller, channel, from, now, StreamType::Sub, timeout)?;
    let Some(clip) = clips.into_iter().filter(|c| after.is_none_or(|a| c.start > a)).max_by_key(|c| c.start) else {
        return Ok(None);
    };
    // Where playback of the clip begins: the recording file's start, which can
    // be a little before the event's.
    let began = clip.playback_time.unwrap_or(clip.start);
    let frame = match cover_preview(reach, username, password, channel, began, timeout) {
        Ok(frame) => frame,
        Err(err) => {
            log::info!("{}: no cover for channel {channel} ({err}); taking the recording's first frame", reach.describe());
            first_keyframe(reach, username, password, channel, began, timeout)?
        }
    };
    let (codec, data) = frame;
    let jpeg = crate::video::keyframe::to_jpeg(data, codec == VideoCodec::H265).map_err(Error::Protocol)?;
    Ok(Some(Cover { jpeg, began: clip.start }))
}

/// Ask the NVR for a recording's cover.
pub(crate) fn cover_preview(
    reach: &Reach,
    username: &str,
    password: &str,
    channel: u32,
    began: NaiveDateTime,
    timeout: Duration,
) -> Result<(VideoCodec, Vec<u8>)> {
    let body = xml::cover_preview(channel, "sub", began, began + chrono::Duration::seconds(10));
    let fetch = hub::fetch(reach, username, password, cmd::COVER_PREVIEW, 0, channel, body, timeout)?;
    let mut media = Vec::new();
    let deadline = Instant::now() + timeout * 2;
    loop {
        if let Some(frame) = keyframe_in(&media) {
            return Ok(frame);
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        match fetch.events.recv_timeout(left.min(Duration::from_millis(500))) {
            Ok(FetchEvent::Reply(code, _) | FetchEvent::Status(code)) if code >= 400 => {
                return Err(Error::command("CoverPreview", code as i64, "refused by the device"));
            }
            Ok(FetchEvent::Data(chunk)) if chunk.is_empty() => break,
            Ok(FetchEvent::Data(chunk)) => {
                // The keyframe, or the rest of one begun; anything else ahead of
                // it would stop the demuxer for good.
                if !media.is_empty() || starts_with_frame(&chunk) {
                    media.extend_from_slice(&chunk);
                }
            }
            Ok(FetchEvent::Status(_)) if !media.is_empty() => break,
            Ok(_) => {}
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    keyframe_in(&media).ok_or_else(|| Error::Protocol(format!("no keyframe in the cover ({} bytes)", media.len())))
}

/// The first keyframe in a run of BCMedia, if a whole one is there.
fn keyframe_in(media: &[u8]) -> Option<(VideoCodec, Vec<u8>)> {
    demux(media).0.into_iter().find_map(|frame| match frame {
        Frame::Video { codec, keyframe: true, data, .. } => Some((codec, data)),
        _ => None,
    })
}

/// Download the recording's first seconds and keep their first keyframe.
fn first_keyframe(
    reach: &Reach,
    username: &str,
    password: &str,
    channel: u32,
    began: NaiveDateTime,
    timeout: Duration,
) -> Result<(VideoCodec, Vec<u8>)> {
    let end = began + chrono::Duration::seconds(2);
    let footage = replay::fetch(reach, username, password, channel, StreamType::Sub, began, end, timeout, &mut |_| true)?;
    // The footage begins at a keyframe: `collect` keeps nothing before one.
    let (_, data) = footage.frames.into_iter().next().ok_or_else(|| Error::connection("the recording sent no frames"))?;
    Ok((footage.codec, data))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(magic: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut out = magic.to_vec();
        out.extend_from_slice(b"H264");
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // no additional header
        out.extend_from_slice(&0u32.to_le_bytes()); // microseconds
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(data);
        out.resize(out.len() + (8 - data.len() % 8) % 8, 0);
        out
    }

    #[test]
    fn the_cover_is_the_first_keyframe() {
        let mut media = frame(b"01dc", b"p-frame");
        media.extend(frame(b"00dc", b"key"));
        media.extend(frame(b"00dc", b"later key"));
        assert_eq!(keyframe_in(&media), Some((VideoCodec::H264, b"key".to_vec())));
        assert_eq!(keyframe_in(&frame(b"00dc", b"cut short")[..20]), None, "half a frame is not one");
    }
}
