//! What every supported system has to provide.
//!
//! The client spoke Reolink everywhere. It now goes through this trait, with
//! Reolink as one implementation of a contract each system provides: connect,
//! enumerate cameras, hand back a stream and a still, and release the session.
//! Adding a vendor means writing that module and listing it in [`VENDORS`] —
//! nothing above this seam changes.
//!
//! **Capabilities are reported, not assumed.** PTZ, presets, floodlights,
//! recordings and detections are optional; the default implementations refuse
//! with [`Error::Unsupported`], and each [`Channel`] carries flags the UI reads
//! to decide what to offer. A system without PTZ shows no PTZ pane rather than
//! buttons that would only error.
//!
//! **A camera identifier is whatever the vendor calls it.** Reolink numbers
//! channels, Frigate names them, QNAP and UniFi use GUIDs. [`Channel::index`]
//! stays a position for the UI to key on, while [`Channel::key`] carries the
//! vendor's own identifier and is what URLs are built from.

pub mod frigate;
pub mod onvif;
pub mod qnap;
pub mod baichuan;
pub mod bc_video;
pub mod reolink;
pub mod unifi;
pub mod zoneminder;

use crate::api::error::{Error, Result};
use crate::api::http;
use crate::api::models::{BatteryLevel, Channel, DeviceInfo, Recording, StreamType};
use crate::api::settings::Block;
use crate::config::DeviceConfig;

/// A system Kestrel can talk to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VendorInfo {
    pub id: &'static str,
    pub label: &'static str,
    pub detail: &'static str,
}

/// Every vendor, in the order they are offered.
pub const VENDORS: [VendorInfo; 6] = [
    VendorInfo {
        id: "reolink",
        label: "Reolink",
        detail: "NVR or standalone camera",
    },
    VendorInfo {
        id: "frigate",
        label: "Frigate",
        detail: "NVR with object detection",
    },
    VendorInfo {
        id: "zoneminder",
        label: "ZoneMinder",
        detail: "1.36 or newer",
    },
    VendorInfo {
        id: "qnap",
        label: "QNAP QVR",
        detail: "QVR Pro or QVR Elite",
    },
    VendorInfo {
        id: "unifi",
        label: "UniFi Protect",
        detail: "local account required",
    },
    // Last, and deliberately so. ONVIF is what a camera answers when it answers
    // nothing else, so it is the fallback rather than a peer: a Reolink NVR
    // speaks it too, and identifying one as a generic ONVIF device would trade
    // playback, floodlights and detections for a stream and nothing else.
    VendorInfo {
        id: "onvif",
        label: "ONVIF",
        detail: "most other cameras and NVRs",
    },
];

/// Reolink is the default, so a device saved before vendors existed lands on
/// the one it was actually configured for.
pub const DEFAULT_VENDOR: &str = "reolink";

pub fn label_for(id: &str) -> &'static str {
    VENDORS
        .iter()
        .find(|v| v.id == id)
        .map(|v| v.label)
        .unwrap_or("Reolink")
}

pub fn info_for(id: &str) -> VendorInfo {
    VENDORS
        .iter()
        .find(|v| v.id == id)
        .copied()
        .unwrap_or(VENDORS[0])
}

/// Everything needed to connect to a Reolink device over Baichuan and pull one
/// channel's video — a `StreamSource` that is not a URL. The stream worker opens its
/// own session from this, since BC video rides the control channel rather than RTSP.
#[derive(Debug, Clone)]
pub struct BaichuanVideo {
    /// By UID over P2P, or at an address on the BC port.
    pub reach: baichuan::link::Reach,
    pub username: String,
    pub password: String,
    pub channel: u32,
    pub stream: StreamType,
    pub timeout_secs: u64,
    /// Shared by every tile of a device whose video also has an RTSP URL: set the
    /// first time Baichuan fails, so the rest go straight to RTSP instead of each
    /// waiting out the same failure. `None` for a UID device, which has no RTSP.
    pub rtsp_fallback: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
}

/// A recording to play as it arrives, over Baichuan: replayed from any point, so
/// the picture starts in a second or two however long the recording is, the way
/// Reolink's own app plays it.
#[derive(Debug, Clone)]
pub struct RecordingStream {
    pub reach: baichuan::link::Reach,
    pub username: String,
    pub password: String,
    pub channel: u32,
    pub stream: StreamType,
    pub start: chrono::NaiveDateTime,
    pub end: chrono::NaiveDateTime,
    pub timeout_secs: u64,
}

/// Where video comes from, and what is needed to fetch it.
///
/// `headers` exists for UniFi, whose streams sit behind the same session as its
/// API. ffmpeg is given them as its `headers` option. `baichuan`, when set, means the
/// video is not a URL at all but a Reolink P2P stream to open directly.
#[derive(Debug, Clone, Default)]
pub struct StreamSource {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub baichuan: Option<BaichuanVideo>,
}

impl StreamSource {
    pub fn new(url: impl Into<String>) -> Self {
        StreamSource {
            url: url.into(),
            headers: Vec::new(),
            baichuan: None,
        }
    }

    /// A source that pulls one channel's video over the Reolink P2P transport.
    pub fn baichuan(video: BaichuanVideo) -> Self {
        StreamSource {
            url: String::new(),
            headers: Vec::new(),
            baichuan: Some(video),
        }
    }

    /// The headers as ffmpeg wants them: CRLF-separated, or nothing at all.
    pub fn header_blob(&self) -> Option<String> {
        if self.headers.is_empty() {
            return None;
        }
        let mut blob = String::new();
        for (name, value) in &self.headers {
            blob.push_str(name);
            blob.push_str(": ");
            blob.push_str(value);
            blob.push_str("\r\n");
        }
        Some(blob)
    }
}

fn unsupported(what: &str, vendor: &str) -> Error {
    Error::Unsupported(format!(
        "{what} is not available on {}",
        label_for(vendor)
    ))
}

/// The operations a device supports.
///
/// Everything below the first group has a default that refuses, so a new vendor
/// starts out honest: it reports what it can do and nothing more.
pub trait Vendor: Send + Sync {
    /// Which vendor this is, for messages and for the refusals above.
    fn vendor_id(&self) -> &'static str;

    /// Log in and enumerate cameras. Called once, before the device is shared.
    fn connect(&mut self) -> Result<DeviceInfo>;

    /// Release the session. Reolink holds a token for its full lease whether or
    /// not the socket closed, so this matters more than it looks.
    fn logout(&self);

    fn channels(&self) -> &[Channel];

    /// Live video for one camera.
    fn stream(&self, channel: &Channel, stream: StreamType) -> Result<StreamSource>;

    /// A full-resolution still, fetched from the device rather than grabbed
    /// from the decoded picture.
    fn snapshot(&self, channel: &Channel) -> Result<Vec<u8>>;

    /// A battery camera's charge. `None` where the device does not say: a
    /// wired camera, or a system that does not report it.
    fn battery(&self, _channel: u32) -> Result<Option<BatteryLevel>> {
        Ok(None)
    }

    /// When a battery camera was last seen to wake, while it is still awake:
    /// asked now, a still costs its battery nothing more. `None` while it is
    /// asleep, or where the system does not say. Asks nothing of the camera.
    fn awake_since(&self, _channel: u32) -> Option<std::time::SystemTime> {
        None
    }

    /// The first picture of a battery camera's newest recording that began
    /// after `after`, read from the system's own storage so the camera is not
    /// woken; `Ok(None)` when nothing newer is recorded. An error of
    /// [`Error::Unsupported`] where the system keeps no recordings it can
    /// read without waking the camera — a battery camera on its own.
    ///
    /// [`Error::Unsupported`]: crate::api::error::Error::Unsupported
    fn recorded_still(&self, _channel: u32, _after: Option<std::time::SystemTime>) -> Result<Option<RecordedStill>> {
        Err(unsupported("Recorded stills", self.vendor_id()))
    }

    // ------------------------------------------------------------ detections

    /// Which cameras are detecting, and what. A system without detection
    /// returns an empty list rather than an error: it is not a failure, there
    /// is simply nothing to report.
    fn detections(&self, _channels: &[u32]) -> Result<Vec<(u32, Vec<(String, bool)>)>> {
        Ok(Vec::new())
    }

    // ------------------------------------------------------------------- PTZ

    fn ptz_move(&self, _channel: u32, _direction: &str, _speed: i64) -> Result<()> {
        Err(unsupported("PTZ", self.vendor_id()))
    }
    fn ptz_stop(&self, _channel: u32) -> Result<()> {
        Err(unsupported("PTZ", self.vendor_id()))
    }
    fn ptz_presets(&self, _channel: u32) -> Result<Vec<(i64, String)>> {
        Err(unsupported("Presets", self.vendor_id()))
    }
    fn ptz_goto_preset(&self, _channel: u32, _preset: i64, _speed: i64) -> Result<()> {
        Err(unsupported("Presets", self.vendor_id()))
    }
    fn ptz_go_home(&self, _channel: u32) -> Result<()> {
        Err(unsupported("PTZ", self.vendor_id()))
    }
    fn ptz_calibrate(&self, _channel: u32) -> Result<()> {
        Err(unsupported("Calibration", self.vendor_id()))
    }
    /// Where the camera believes it is pointing: pan and tilt, in its own
    /// units. Good for asking whether it is back where it was; whether it
    /// really *is* pointing there is another matter.
    fn ptz_position(&self, _channel: u32) -> Result<(i64, i64)> {
        Err(unsupported("PTZ position", self.vendor_id()))
    }
    /// Whether a calibration sweep is running. `None` where the device does
    /// not say.
    fn ptz_calibrating(&self, _channel: u32) -> Result<Option<bool>> {
        Ok(None)
    }

    // ------------------------------------------------------------ floodlight

    fn white_led(&self, _channel: u32) -> Result<Block> {
        Err(unsupported("Floodlight control", self.vendor_id()))
    }
    fn set_floodlight(&self, _block: &Block, _field: &str, _value: i64) -> Result<Block> {
        Err(unsupported("Floodlight control", self.vendor_id()))
    }

    // -------------------------------------------------------------- playback

    fn search_recordings(
        &self,
        _channel: u32,
        _start: chrono::NaiveDateTime,
        _end: chrono::NaiveDateTime,
        _stream: StreamType,
    ) -> Result<Vec<Recording>> {
        Err(unsupported("Playback", self.vendor_id()))
    }
    fn recorded_days(
        &self,
        _channel: u32,
        _month_of: chrono::NaiveDate,
        _stream: StreamType,
    ) -> Result<Vec<u32>> {
        Err(unsupported("Playback", self.vendor_id()))
    }
    fn download_url(&self, _recording: &Recording) -> Result<Option<String>> {
        Err(unsupported("Playback", self.vendor_id()))
    }

    /// Save a recording as an MP4 at `out`, for playing and for keeping.
    /// `progress` hears 0.0 to 1.0 as it goes, where the path can tell, and
    /// answers whether to carry on: `false` stops the fetch with
    /// [`Error::Cancelled`].
    ///
    /// By default this copies the recording's download URL into an MP4 — what
    /// any system that serves recordings over HTTP can do. A system that can fetch
    /// some other way (a Reolink device over Baichuan) overrides it.
    fn fetch_recording(
        &self,
        recording: &Recording,
        out: &std::path::Path,
        progress: &mut dyn FnMut(f32) -> bool,
    ) -> Result<()> {
        match self.download_url(recording)? {
            Some(url) => {
                crate::video::export::to_mp4_while(&url, None, out, &mut || progress(0.0)).map_err(|e| {
                    if e == crate::video::export::CANCELLED {
                        Error::Cancelled
                    } else {
                        Error::connection(e)
                    }
                })?;
                progress(1.0);
                Ok(())
            }
            None => Err(unsupported("Fetching this recording", self.vendor_id())),
        }
    }

    /// How to play a recording as it arrives, where the system can replay by time.
    /// `None` plays from the download URL instead.
    fn recording_stream(&self, _recording: &Recording) -> Option<RecordingStream> {
        None
    }

    /// Whether [`Vendor::fetch_recording`] can fetch a recording that has no
    /// download URL — one listed by time only.
    fn fetches_by_time(&self) -> bool {
        false
    }

    /// Whether this system can serve recordings at all, so the Playback tab can
    /// say so rather than presenting an empty calendar.
    fn supports_playback(&self) -> bool {
        false
    }

    /// Pause this device's live video while the returned handle lives, where its
    /// link cannot carry live video and playback at once. `None` where it can.
    fn pause_live_for_playback(&self) -> Option<Box<dyn Send>> {
        None
    }

    /// Whether the device is a battery camera on its own, which stays awake
    /// for as long as anything holds a connection to it. Told so, a client that
    /// would keep one open between requests closes it instead, and opens one
    /// only for as long as something needs it. Most hold nothing open anyway.
    fn let_sleep(&self, _sleep: bool) {}
}

/// A still taken from a recording: the picture, and when the recording began.
#[derive(Debug, Clone)]
pub struct RecordedStill {
    pub jpeg: Vec<u8>,
    pub taken: std::time::SystemTime,
}

/// A device's wall-clock time as this machine's. Recordings are named in the
/// device's local time, which is taken to be this machine's zone.
pub fn local_to_system(at: chrono::NaiveDateTime) -> std::time::SystemTime {
    use chrono::TimeZone;
    chrono::Local
        .from_local_datetime(&at)
        .earliest()
        .map(std::time::SystemTime::from)
        .unwrap_or_else(|| std::time::SystemTime::from(at.and_utc()))
}

/// This machine's time as a device's local wall-clock time.
pub fn system_to_local(at: std::time::SystemTime) -> chrono::NaiveDateTime {
    chrono::DateTime::<chrono::Local>::from(at).naive_local()
}

/// What a probe found at an address.
#[derive(Debug, Clone, PartialEq)]
pub struct Detected {
    pub vendor: &'static str,
    /// What to tell the user, including a version where one was offered.
    pub detail: String,
    /// Where it answered, which is not always where we were told to look.
    pub port: u16,
    pub https: bool,
}

/// The port each system listens on when nobody has changed it.
fn default_port(vendor: &str) -> (u16, bool) {
    match vendor {
        "frigate" => (5000, false),
        "unifi" => (443, true),
        "qnap" => (8080, false),
        // 80 is the common answer and the one the standard implies, but a large
        // minority of cameras - Hikvision's among them - put ONVIF on 8000 and
        // leave the web interface on 80.
        "onvif" => (80, false),
        _ => (80, false),
    }
}

/// The order the probes are tried in, which is not the order the vendors are
/// listed in.
///
/// Most specific first, most general last. The distinction that matters is the
/// final pair: a Reolink NVR with ONVIF switched on answers both probes, and
/// whichever runs first is what the device gets saved as. Identified as ONVIF it
/// would lose playback, floodlight control, presets and detections — every one
/// of which the Reolink module has and the ONVIF one does not.
///
/// So ONVIF is last, always. It is the answer to "nothing else recognised
/// this", never the answer to "this also speaks ONVIF".
const PROBE_ORDER: [&str; 6] = [
    "frigate",
    "unifi",
    "zoneminder",
    "qnap",
    "reolink",
    "onvif",
];

/// Work out what a host is running, so the user does not have to know.
///
/// Each system answers something distinctive *without credentials* — a version
/// string, an XML document root, a particular refusal — so this runs before
/// anything has been typed but an address. The probes are ordered cheapest and
/// most certain first, and each is given a short timeout, because a wrong guess
/// should cost a moment rather than the whole attempt.
///
/// Each vendor is tried at the configured port and, if that differs, at its own
/// default: someone who does not know what the system is will not know which
/// port it listens on either.
///
/// `None` is not a failure. It means nothing answered recognisably, so whatever
/// is already selected stands and the user chooses.
pub fn detect(
    host: &str,
    configured_port: u16,
    https: bool,
    allow_self_signed: bool,
) -> Option<Detected> {
    let agent = http::agent(4, allow_self_signed);

    for vendor in PROBE_ORDER {
        let (port, secure) = default_port(vendor);
        // The configured port first: it is what the user actually typed.
        let mut attempts = vec![(configured_port, https)];
        if port != configured_port {
            attempts.push((port, secure));
        }

        for (port, secure) in attempts {
            let base = http::base_url(host, port, secure);
            if let Some(detail) = probe(&agent, vendor, &base) {
                return Some(Detected {
                    vendor,
                    detail,
                    port,
                    https: secure,
                });
            }
        }
    }
    None
}

/// One vendor's identifying question. `Some(detail)` means it answered as
/// itself.
fn probe(agent: &ureq::Agent, vendor: &str, base: &str) -> Option<String> {
    let get = |path: &str| http::request(agent, "GET", &format!("{base}{path}"), None, &[]).ok();

    match vendor {
        // A bare version string on a path nothing else serves.
        "frigate" => {
            let response = get("/api/version")?;
            let body = response.body.trim();
            if response.ok() && !body.is_empty() && body.len() < 40 && !body.starts_with('<') {
                return Some(format!("Frigate {body}"));
            }
            None
        }
        // The bootstrap exists but refuses without a session. A 401 here is a
        // positive identification, not an error.
        "unifi" => {
            let response = get("/proxy/protect/api/bootstrap")?;
            (response.status == 401 || response.status == 403 || response.ok())
                .then(|| "UniFi Protect".to_string())
        }
        // Version is readable without logging in on a default install.
        "zoneminder" => {
            let response = get("/zm/api/host/getVersion.json")?;
            if !response.ok() {
                return None;
            }
            let parsed = response.json().ok()?;
            let version = parsed.get("version")?.as_str()?;
            Some(format!("ZoneMinder {version}"))
        }
        // authLogin.cgi answers with its XML document root even with no
        // credentials attached.
        "qnap" => {
            let response = get("/cgi-bin/authLogin.cgi")?;
            (response.ok() && response.body.contains("QDocRoot"))
                .then(|| "QNAP QVR".to_string())
        }
        // GetSystemDateAndTime is the one call ONVIF defines as needing no
        // credentials, which makes it the only probe here that asks the device
        // what it is rather than inferring it from a refusal. A device that
        // answers this is an ONVIF device.
        "onvif" => {
            let response = http::request(
                agent,
                "POST",
                &format!("{base}{}", onvif::DEVICE_SERVICE),
                Some(onvif::PROBE_ENVELOPE),
                &[("Content-Type".to_string(), onvif::SOAP_CONTENT_TYPE.to_string())],
            )
            .ok()?;
            response
                .body
                .contains("GetSystemDateAndTimeResponse")
                .then(|| "ONVIF device".to_string())
        }
        // The API rejects a request carrying no token, but it rejects it in
        // JSON with a numeric rspCode, which nothing else here does.
        _ => {
            let response = get("/cgi-bin/api.cgi?cmd=GetDevInfo")?;
            response
                .body
                .contains("rspCode")
                .then(|| "Reolink".to_string())
        }
    }
}

/// Build the client for a configured device. Nothing above this knows which
/// module it got.
/// Build the client for a device and connect it.
///
/// A Reolink device at an address that will not answer HTTP is tried once more
/// over Baichuan alone (TCP to port 9000): battery cameras — the Argus line
/// and their like — have no web server at all, only the port Reolink's app
/// uses. A refused password is not retried; it would be refused there too.
pub fn connect(config: &DeviceConfig) -> Result<(Box<dyn Vendor>, DeviceInfo)> {
    let mut client = build(config);
    let first = match client.connect() {
        Ok(info) => return Ok((client, info)),
        Err(err) => err,
    };
    let reolink_at_address = config.vendor == DEFAULT_VENDOR && config.uid.trim().is_empty() && config.baichuan_video;
    if !reolink_at_address || matches!(first, Error::Auth(_)) {
        return Err(first);
    }
    log::info!("{}: no HTTP ({first}); trying Baichuan alone", config.host);
    let mut native = baichuan::client::BaichuanClient::new(config);
    match native.connect() {
        Ok(info) => Ok((Box::new(native), info)),
        Err(err) => {
            log::debug!("{}: Baichuan alone failed too: {err}", config.host);
            Err(first)
        }
    }
}

pub fn build(config: &DeviceConfig) -> Box<dyn Vendor> {
    match config.vendor.as_str() {
        "frigate" => Box::new(frigate::Frigate::new(config)),
        "zoneminder" => Box::new(zoneminder::ZoneMinder::new(config)),
        "qnap" => Box::new(qnap::Qnap::new(config)),
        "unifi" => Box::new(unifi::Unifi::new(config)),
        "onvif" => Box::new(onvif::Onvif::new(config)),
        // A Reolink device given a UID instead of an address is reached over the
        // proprietary P2P transport rather than HTTP/RTSP.
        _ if !config.uid.trim().is_empty() => Box::new(baichuan::client::BaichuanClient::new(config)),
        // At an address: HTTP for everything, with live video over Baichuan unless
        // the device has been switched back to RTSP only.
        _ if config.baichuan_video => Box::new(bc_video::WithBcVideo::new(
            Box::new(reolink::client_for(config)),
            config,
        )),
        _ => Box::new(reolink::client_for(config)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_vendor_has_a_distinct_id_and_a_label() {
        for (i, vendor) in VENDORS.iter().enumerate() {
            assert!(!vendor.id.is_empty() && !vendor.label.is_empty());
            for other in &VENDORS[i + 1..] {
                assert_ne!(vendor.id, other.id, "duplicate vendor id");
            }
        }
    }

    /// A config written before vendors existed has no vendor field, and must
    /// land on Reolink rather than on whatever happens to be first.
    #[test]
    fn an_unknown_vendor_falls_back_to_reolink() {
        assert_eq!(label_for(""), "Reolink");
        assert_eq!(label_for("nonsense"), "Reolink");
        assert_eq!(info_for("").id, DEFAULT_VENDOR);
    }

    /// The ordering is load-bearing and is only an array literal, so it is
    /// pinned here. See [`PROBE_ORDER`].
    #[test]
    fn onvif_is_probed_last_so_it_never_shadows_a_richer_vendor() {
        assert_eq!(
            PROBE_ORDER.last(),
            Some(&"onvif"),
            "a Reolink NVR answers the ONVIF probe too; whichever runs first wins"
        );
        assert!(
            PROBE_ORDER.iter().position(|v| *v == "reolink")
                < PROBE_ORDER.iter().position(|v| *v == "onvif"),
            "Reolink must be tried before the generic fallback"
        );
    }

    /// Every vendor that can be configured must also be reachable by the probe,
    /// or adding one leaves a system that can be picked by hand and never
    /// detected.
    #[test]
    fn every_vendor_is_probed_for() {
        for vendor in VENDORS {
            assert!(
                PROBE_ORDER.contains(&vendor.id),
                "{} is offered in the picker but never probed for",
                vendor.id
            );
        }
        assert_eq!(PROBE_ORDER.len(), VENDORS.len());
    }

    /// Against a real device. Ignored by default; run with the address:
    ///   KESTREL_TEST_HOST=192.0.2.242 cargo test -- --ignored identifies_a_real
    #[test]
    #[ignore]
    fn identifies_a_real_system() {
        let Ok(host) = std::env::var("KESTREL_TEST_HOST") else {
            eprintln!("KESTREL_TEST_HOST not set");
            return;
        };
        let found = detect(&host, 80, false, true);
        println!("{host} -> {found:?}");
        let found = found.expect("something should have answered");
        assert!(!found.detail.is_empty());
    }

    #[test]
    fn headers_are_formatted_for_ffmpeg() {
        let mut source = StreamSource::new("rtsps://host/x");
        assert_eq!(source.header_blob(), None, "no headers means no option");

        source.headers.push(("Cookie".into(), "TOKEN=abc".into()));
        source.headers.push(("X-CSRF-Token".into(), "xyz".into()));
        assert_eq!(
            source.header_blob().unwrap(),
            "Cookie: TOKEN=abc\r\nX-CSRF-Token: xyz\r\n"
        );
    }
}
