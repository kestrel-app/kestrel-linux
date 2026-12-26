//! One Baichuan connection per device, shared by every tile showing it.
//!
//! Reolink's own app opens a single connection to an NVR and asks it for each
//! channel's video over that one session. Opening a session per tile instead
//! costs a login per tile and leans on however many sessions the device is
//! willing to hold — on a real NVR at an address some tiles' sessions failed and
//! went to RTSP. Measured on an RLN16-410: three Previews on one session, each
//! with its own `handle`, stream side by side, and every video message carries the
//! message number of the Preview it answers. That number is what routes it here.
//!
//! A [`Subscription`] is one tile's stream. The hub's thread owns the session:
//! it sends each Preview, routes the video to the right subscriber, and sends
//! `VIDEO_STOP` when a subscriber goes. The last subscriber to go takes the
//! connection with it. If the connection fails, every subscriber's stream ends,
//! and the next subscription opens a fresh one.
//!
//! A [`Fetch`] — downloading or replaying a recording — rides the same connection.
//! It used to open one of its own, and an NVR at an address that was already
//! streaming the wall never answered that second login.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, SystemTime};

use log::{info, warn};

use super::link::Reach;
use super::media::{AudioCodec, VideoCodec, VideoStream};
use super::session::Session;
use super::video::preview_body;
use super::wire::Message;
use super::{cmd, login};
use crate::api::error::{Error, Result};
use crate::api::models::StreamType;

/// One tile's stream from a shared connection.
pub struct Subscription {
    /// Elementary-stream chunks, in order. Ends when the stream or connection does.
    pub bytes: Receiver<Vec<u8>>,
    /// The codec, sent once, when the first keyframe has arrived.
    pub codec: Receiver<VideoCodec>,
    /// Audio frames, in order, from the first keyframe on.
    pub audio: Receiver<(AudioCodec, Vec<u8>)>,
    /// Raise to give the stream up; the hub stops it on the device.
    pub closed: Arc<AtomicBool>,
    /// Holds the connection open while this stream is wanted.
    pub hub: Arc<Hub>,
}

struct Start {
    channel: u32,
    stream: StreamType,
    bytes: Sender<Vec<u8>>,
    codec: SyncSender<VideoCodec>,
    audio: Sender<(AudioCodec, Vec<u8>)>,
    closed: Arc<AtomicBool>,
}

/// What a fetch hears back: footage, or a bodiless status (a download's closing
/// `300`, or a refusal).
pub enum FetchEvent {
    Data(Vec<u8>),
    Status(u16),
    /// The command's own answer, with its XML: a still says how big it is
    /// here before it sends the picture.
    Reply(u16, String),
}

/// A recording being fetched over the shared connection.
pub struct Fetch {
    pub events: Receiver<FetchEvent>,
    closed: Arc<AtomicBool>,
    /// Holds the connection open while the fetch runs.
    _hub: Arc<Hub>,
}

impl Drop for Fetch {
    /// Gone before the device finished: the hub sends the stop.
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Relaxed);
    }
}

struct FetchStart {
    msg_id: u32,
    stop_id: u32,
    channel: u32,
    body: String,
    events: Sender<FetchEvent>,
    closed: Arc<AtomicBool>,
}

/// A command sent over the shared connection, and where its reply goes.
struct CallStart {
    msg_id: u32,
    /// The NVR channel the command is about, sent as an `Extension` before the body.
    channel: Option<u32>,
    body: String,
    reply: Sender<Message>,
}

enum Order {
    Live(Start),
    Fetch(FetchStart),
    Call(CallStart),
}

/// Pushes the hub keeps the latest of, for whoever asks: the device sends them
/// unasked, every few seconds, each a whole picture.
const PUSHES_KEPT: [u32; 2] = [cmd::MOTION, cmd::FLOODLIGHT_STATUS];

/// Each channel's sleep, as the device last said: asleep or not, and since
/// when this connection has known it so.
type Sleep = Arc<Mutex<HashMap<u32, (bool, SystemTime)>>>;

/// A live connection to one device. Dropped with its last subscriber.
pub struct Hub {
    starts: Mutex<Sender<Order>>,
    /// The latest of each kept push ([`PUSHES_KEPT`]), by message id.
    pushed: Arc<Mutex<HashMap<u32, Message>>>,
    /// Which battery cameras are asleep, from the `ChannelInfoList` the device
    /// sends after login and again, pushed, as they wake and sleep. reolink_aio
    /// keeps the same, and does nothing that would wake a camera it says is
    /// asleep.
    sleep: Sleep,
    /// Motion and AI events have been asked for on this connection.
    motion_asked: AtomicBool,
    /// The link is too slow to carry live video and playback at once.
    constrained: bool,
    /// Raised by the hub's thread when the connection has failed.
    dead: Arc<AtomicBool>,
    /// Raised when the hub is dropped, telling its thread to close the connection.
    quit: Arc<AtomicBool>,
}

impl Drop for Hub {
    fn drop(&mut self) {
        self.quit.store(true, Ordering::Relaxed);
    }
}

/// Live hubs by device, each behind its own lock so one device's login does not
/// hold up another's.
fn registry() -> &'static Mutex<HashMap<String, Arc<Mutex<Weak<Hub>>>>> {
    static HUBS: OnceLock<Mutex<HashMap<String, Arc<Mutex<Weak<Hub>>>>>> = OnceLock::new();
    HUBS.get_or_init(Default::default)
}

/// The device's shared connection: the open one, or a fresh one logged in.
fn hub_for(reach: &Reach, username: &str, password: &str, timeout: Duration) -> Result<Arc<Hub>> {
    let key = format!("{}|{username}", reach.describe());
    let slot = Arc::clone(registry().lock().unwrap().entry(key).or_default());
    // Held across the connect, so tiles of one device arriving together wait for
    // the one login rather than each starting their own.
    let mut current = slot.lock().unwrap();
    if let Some(hub) = current.upgrade().filter(|h| !h.dead.load(Ordering::Relaxed)) {
        return Ok(hub);
    }
    let hub = Hub::connect(reach, username, password, timeout)?;
    *current = Arc::downgrade(&hub);
    Ok(hub)
}

/// Live video of a device paused for playback, by device: how many are holding it
/// paused.
fn paused() -> &'static Mutex<HashMap<String, usize>> {
    static PAUSED: OnceLock<Mutex<HashMap<String, usize>>> = OnceLock::new();
    PAUSED.get_or_init(Default::default)
}

/// Holds a device's live video paused while it lives. See [`pause_live`].
pub struct LivePause {
    key: String,
}

impl Drop for LivePause {
    fn drop(&mut self) {
        let mut paused = paused().lock().unwrap();
        if let Some(count) = paused.get_mut(&self.key) {
            *count -= 1;
            if *count == 0 {
                paused.remove(&self.key);
            }
        }
    }
}

/// Pause the device's live video while the returned handle lives, so playback has
/// the link to itself: over P2P to the NVR behind satellite (~35 KB/s) a search,
/// and footage, queue behind every tile's stream. The tiles give their streams up
/// — the hub stops them on the device — and wait, showing their last picture,
/// until the handle goes. The connection itself stays open.
pub fn pause_live(reach: &Reach, username: &str) -> LivePause {
    let key = format!("{}|{username}", reach.describe());
    *paused().lock().unwrap().entry(key.clone()).or_default() += 1;
    LivePause { key }
}

/// Whether the device's live video is paused for playback.
pub fn live_paused(reach: &Reach, username: &str) -> bool {
    paused().lock().unwrap().contains_key(&format!("{}|{username}", reach.describe()))
}

/// Keep the device's shared connection open while the returned handle lives —
/// for something that asks a run of requests (a player seeking, a fetch falling
/// back from download to replay), so the connection does not close between one
/// request ending and the next starting. A device that accepts a single
/// connection may not answer the login a fresh one needs.
pub fn hold(reach: &Reach, username: &str, password: &str, timeout: Duration) -> Result<Arc<Hub>> {
    hub_for(reach, username, password, timeout)
}

/// The device's shared connection if one is open, without opening one.
pub fn existing(reach: &Reach, username: &str) -> Option<Arc<Hub>> {
    let key = format!("{}|{username}", reach.describe());
    let slot = Arc::clone(registry().lock().unwrap().get(&key)?);
    let hub = slot.lock().unwrap().upgrade();
    hub.filter(|h| !h.is_dead())
}

/// Request/reply commands over a device's shared connection — a search, the
/// calendar — for a device that will not take a second login while the wall is
/// streaming from it.
pub struct Caller {
    hub: Arc<Hub>,
}

impl Caller {
    pub fn open(reach: &Reach, username: &str, password: &str, timeout: Duration) -> Result<Caller> {
        Ok(Caller { hub: hub_for(reach, username, password, timeout)? })
    }
}

impl From<Arc<Hub>> for Caller {
    fn from(hub: Arc<Hub>) -> Caller {
        Caller { hub }
    }
}

impl super::session::Calls for Caller {
    fn call(&mut self, msg_id: u32, xml: String, timeout: Duration) -> Result<Message> {
        self.hub.call(msg_id, xml, timeout)
    }
}

/// Make a session already logged in the device's shared connection — so a client
/// that logged in to learn about the device keeps that one connection, rather
/// than holding a second one idle beside the wall's. If the device already has a
/// live shared connection, that one is kept and `session` is closed.
pub fn adopt(reach: &Reach, username: &str, session: Session) -> Result<Arc<Hub>> {
    let key = format!("{}|{username}", reach.describe());
    let slot = Arc::clone(registry().lock().unwrap().entry(key).or_default());
    let mut current = slot.lock().unwrap();
    if let Some(hub) = current.upgrade().filter(|h| !h.dead.load(Ordering::Relaxed)) {
        return Ok(hub);
    }
    let hub = Hub::run_session(reach, session)?;
    *current = Arc::downgrade(&hub);
    Ok(hub)
}

/// Subscribe to one channel's video, sharing the device's connection if one is
/// open and opening (and logging in) one if not.
pub fn subscribe(
    reach: &Reach,
    username: &str,
    password: &str,
    channel: u32,
    stream: StreamType,
    timeout: Duration,
) -> Result<Subscription> {
    hub_for(reach, username, password, timeout)?.start(channel, stream)
}

/// Send one recording request (`msg_id`, with `body`) over the device's shared
/// connection and hear what answers it. Dropping the [`Fetch`] early sends
/// `stop_id`.
#[allow(clippy::too_many_arguments)]
pub fn fetch(
    reach: &Reach,
    username: &str,
    password: &str,
    msg_id: u32,
    stop_id: u32,
    channel: u32,
    body: String,
    timeout: Duration,
) -> Result<Fetch> {
    let hub = hub_for(reach, username, password, timeout)?;
    let (events_tx, events) = mpsc::channel();
    let closed = Arc::new(AtomicBool::new(false));
    hub.starts
        .lock()
        .unwrap()
        .send(Order::Fetch(FetchStart {
            msg_id,
            stop_id,
            channel,
            body,
            events: events_tx,
            closed: Arc::clone(&closed),
        }))
        .map_err(|_| Error::connection("baichuan connection has closed"))?;
    Ok(Fetch { events, closed, _hub: hub })
}

impl Hub {
    fn connect(reach: &Reach, username: &str, password: &str, timeout: Duration) -> Result<Arc<Hub>> {
        let link = reach.open(timeout)?;
        let mut session = Session::new(link);
        login::login(&mut session, username, password, timeout)?;
        Hub::run_session(reach, session)
    }

    /// Carry `session`, logged in, on the hub's own thread.
    fn run_session(reach: &Reach, mut session: Session) -> Result<Arc<Hub>> {
        info!("baichuan: one connection open to {} for its video", reach.describe());
        let constrained = session.constrained();
        let (starts, incoming) = mpsc::channel();
        let pushed = Arc::new(Mutex::new(HashMap::new()));
        let thread_pushed = Arc::clone(&pushed);
        let sleep: Sleep = Arc::default();
        let thread_sleep = Arc::clone(&sleep);
        let dead = Arc::new(AtomicBool::new(false));
        let quit = Arc::new(AtomicBool::new(false));
        let (thread_dead, thread_quit) = (Arc::clone(&dead), Arc::clone(&quit));
        let name = reach.describe();
        std::thread::Builder::new()
            .name("bc-hub".into())
            .spawn(move || {
                if let Err(err) = run(&mut session, &incoming, &thread_quit, &thread_pushed, &thread_sleep) {
                    warn!("baichuan connection to {name} ended: {err}");
                }
                thread_dead.store(true, Ordering::Relaxed);
            })
            .map_err(|e| Error::connection(format!("baichuan: {e}")))?;
        Ok(Arc::new(Hub {
            starts: Mutex::new(starts),
            pushed,
            sleep,
            motion_asked: AtomicBool::new(false),
            constrained,
            dead,
            quit,
        }))
    }

    /// Send a command over the connection and wait for its reply.
    pub fn call(&self, msg_id: u32, xml: String, timeout: Duration) -> Result<Message> {
        self.send_call(msg_id, None, xml, timeout)
    }

    /// Send a command about one NVR channel and wait for its reply.
    pub fn call_for(&self, channel: u32, msg_id: u32, xml: String, timeout: Duration) -> Result<Message> {
        self.send_call(msg_id, Some(channel), xml, timeout)
    }

    fn send_call(&self, msg_id: u32, channel: Option<u32>, body: String, timeout: Duration) -> Result<Message> {
        let (reply, replies) = mpsc::channel();
        self.starts
            .lock()
            .unwrap()
            .send(Order::Call(CallStart { msg_id, channel, body, reply }))
            .map_err(|_| Error::connection("baichuan connection has closed"))?;
        replies
            .recv_timeout(timeout)
            .map_err(|_| Error::connection(format!("BC cmd {msg_id}: no reply")))
    }

    /// Whether the link is too slow for live video and playback at once — P2P
    /// across the internet rather than on the device's own network.
    pub fn constrained(&self) -> bool {
        self.constrained
    }

    /// Whether the connection has failed; a fresh one is opened for whoever asks next.
    pub fn is_dead(&self) -> bool {
        self.dead.load(Ordering::Relaxed)
    }

    /// Ask for motion and AI events on this connection, once. They then arrive
    /// pushed; [`Hub::pushed`] has the latest. A device that refuses still streams,
    /// so the answer is not checked.
    pub fn watch_motion(&self, timeout: Duration) {
        if !self.motion_asked.swap(true, Ordering::Relaxed) {
            let _ = self.call(cmd::MOTION_REQUEST, String::new(), timeout);
        }
    }

    /// Take in a `ChannelInfoList` read before this hub carried the session —
    /// the one an NVR sends right after login.
    pub fn note_channel_info(&self, xml: &str) {
        note_sleep(&self.sleep, xml, SystemTime::now());
    }

    /// When a channel's camera was last seen to wake, while it is still awake.
    /// `None` while it is asleep, or where the device has not said: nothing
    /// sent to it then may count on finding it awake.
    pub fn awake_since(&self, channel: u32) -> Option<SystemTime> {
        match self.sleep.lock().unwrap().get(&channel) {
            Some(&(false, since)) => Some(since),
            _ => None,
        }
    }

    /// Whether the device has said this channel's camera is asleep.
    pub fn asleep(&self, channel: u32) -> bool {
        matches!(self.sleep.lock().unwrap().get(&channel), Some(&(true, _)))
    }

    /// The latest push with this id since the last asked, waiting up to `wait` for
    /// one if none has come.
    pub fn pushed(&self, msg_id: u32, wait: Duration) -> Option<Message> {
        let deadline = std::time::Instant::now() + wait;
        loop {
            if let Some(msg) = self.pushed.lock().unwrap().remove(&msg_id) {
                return Some(msg);
            }
            if std::time::Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn start(self: Arc<Self>, channel: u32, stream: StreamType) -> Result<Subscription> {
        let (bytes_tx, bytes) = mpsc::channel();
        let (codec_tx, codec) = mpsc::sync_channel(1);
        let (audio_tx, audio) = mpsc::channel();
        let closed = Arc::new(AtomicBool::new(false));
        self.starts
            .lock()
            .unwrap()
            .send(Order::Live(Start {
                channel,
                stream,
                bytes: bytes_tx,
                codec: codec_tx,
                audio: audio_tx,
                closed: Arc::clone(&closed),
            }))
            .map_err(|_| Error::connection("baichuan connection has closed"))?;
        Ok(Subscription { bytes, codec, audio, closed, hub: self })
    }
}

/// One stream being carried for a subscriber.
struct Carried {
    channel: u32,
    stream: StreamType,
    handle: u32,
    demux: VideoStream,
    bytes: Sender<Vec<u8>>,
    codec: Option<SyncSender<VideoCodec>>,
    audio: Sender<(AudioCodec, Vec<u8>)>,
    closed: Arc<AtomicBool>,
}

/// The lowest handle no carried stream is using. Handles are reused rather than
/// counted up: a wall paused for playback and resumed would otherwise ask again
/// with handles the device has never been sent — neolink uses a few fixed values
/// (0 main, 256 sub), and an NVR may keep only so many.
fn free_handle(carried: &HashMap<u16, Carried>) -> u32 {
    (0..).find(|h| !carried.values().any(|c| c.handle == *h)).unwrap_or(0)
}

fn preview(session: &mut Session, num: u16, msg_id: u32, c: &Carried) -> Result<()> {
    let mut msg = Message::modern(msg_id, num, session.encryption(), preview_body(c.channel, c.handle, c.stream));
    msg.channel_id = c.channel as u8;
    msg.stream_type = u8::from(c.stream == StreamType::Sub);
    session.send_oneway(msg)
}

/// The hub's thread: start and stop streams as asked, and route the video.
/// A fetch being carried: where its answers go.
struct Fetching {
    msg_id: u32,
    stop_id: u32,
    channel: u32,
    events: Sender<FetchEvent>,
    closed: Arc<AtomicBool>,
    finished: bool,
}

/// Record what a `ChannelInfoList` says of each channel's sleep. A channel's
/// time changes only when its state does, so a list repeated unchanged does not
/// make a camera look newly woken.
fn note_sleep(sleep: &Mutex<HashMap<u32, (bool, SystemTime)>>, xml: &str, now: SystemTime) {
    let mut sleep = sleep.lock().unwrap();
    for (channel, asleep) in super::xml::sleep_states(xml) {
        match sleep.get(&channel) {
            Some(&(was, _)) if was == asleep => {}
            _ => {
                info!("baichuan: channel {channel} {}", if asleep { "went to sleep" } else { "is awake" });
                sleep.insert(channel, (asleep, now));
            }
        }
    }
}

fn run(
    session: &mut Session,
    incoming: &Receiver<Order>,
    quit: &AtomicBool,
    pushed: &Mutex<HashMap<u32, Message>>,
    sleep: &Mutex<HashMap<u32, (bool, SystemTime)>>,
) -> Result<()> {
    // Keyed by the message number its request went out with, which its answers echo.
    let mut carried: HashMap<u16, Carried> = HashMap::new();
    let mut fetching: HashMap<u16, Fetching> = HashMap::new();
    let mut calls: HashMap<u16, (u32, Sender<Message>)> = HashMap::new();
    while !quit.load(Ordering::Relaxed) {
        // Stops go before new requests. Clicking a second clip drops the first's
        // fetch and asks for the next at once; asked in the other order, the NVR
        // was still replaying the first and the second got nothing. Taken before
        // looking for stops, so any asker gone before its successor asked is seen.
        let orders: Vec<Order> = incoming.try_iter().collect();
        // Stop what nobody is watching any more.
        let gone: Vec<u16> = carried
            .iter()
            .filter(|(_, c)| c.closed.load(Ordering::Relaxed))
            .map(|(num, _)| *num)
            .collect();
        for num in gone {
            if let Some(c) = carried.remove(&num) {
                let stop = session.next_msg_num();
                preview(session, stop, cmd::VIDEO_STOP, &c)?;
            }
        }

        // Fetches the device finished, or whose asker went: stop the latter.
        let done: Vec<u16> = fetching
            .iter()
            .filter(|(_, f)| f.finished || f.closed.load(Ordering::Relaxed))
            .map(|(num, _)| *num)
            .collect();
        for num in done {
            if let Some(f) = fetching.remove(&num) {
                // 0: a fetch with nothing to stop, like a still.
                if !f.finished && f.stop_id != 0 {
                    let mut stop = Message::modern(f.stop_id, session.next_msg_num(), session.encryption(), String::new());
                    stop.channel_id = f.channel as u8;
                    session.send_oneway(stop)?;
                }
            }
        }

        for order in orders {
            let start = match order {
                Order::Live(start) => start,
                Order::Call(c) => {
                    let num = session.next_msg_num();
                    let msg = match c.channel {
                        Some(channel) => Message::for_channel_with(c.msg_id, num, session.encryption(), channel, &c.body),
                        None => Message::modern(c.msg_id, num, session.encryption(), c.body),
                    };
                    session.send_oneway(msg)?;
                    calls.insert(num, (c.msg_id, c.reply));
                    continue;
                }
                Order::Fetch(f) => {
                    let num = session.next_msg_num();
                    let mut msg = Message::modern(f.msg_id, num, session.encryption(), f.body);
                    msg.channel_id = f.channel as u8;
                    session.send_oneway(msg)?;
                    fetching.insert(
                        num,
                        Fetching {
                            msg_id: f.msg_id,
                            stop_id: f.stop_id,
                            channel: f.channel,
                            events: f.events,
                            closed: f.closed,
                            finished: false,
                        },
                    );
                    continue;
                }
            };
            let c = Carried {
                channel: start.channel,
                stream: start.stream,
                handle: free_handle(&carried),
                demux: VideoStream::new(),
                bytes: start.bytes,
                codec: Some(start.codec),
                audio: start.audio,
                closed: start.closed,
            };
            let num = session.next_msg_num();
            preview(session, num, cmd::VIDEO, &c)?;
            carried.insert(num, c);
        }

        session.decode_routed(|header, body, cipher| {
            let (id, num, code) = (header.msg_id, header.msg_num, header.response_code);
            let extension = header.payload_offset.unwrap_or(0) as usize;
            // A command's reply, matched by the number it was sent with.
            if calls.get(&num).is_some_and(|(want, _)| *want == id) {
                let (_, reply) = calls.remove(&num).unwrap();
                let _ = reply.send(Message {
                    msg_id: id,
                    channel_id: header.channel_id,
                    stream_type: 0,
                    msg_num: num,
                    response_code: code,
                    class: header.class,
                    encryption: cipher,
                    body: if body.is_empty() { Vec::new() } else { cipher.decrypt_parts(body, extension) },
                    extension_len: extension,
                });
                return;
            }
            if id == cmd::CHANNEL_INFO_LIST {
                if !body.is_empty() {
                    let xml = cipher.decrypt_parts(body, extension);
                    note_sleep(sleep, &String::from_utf8_lossy(&xml), SystemTime::now());
                }
                return;
            }
            if PUSHES_KEPT.contains(&id) {
                let body = if body.is_empty() { Vec::new() } else { cipher.decrypt_parts(body, extension) };
                let msg = Message {
                    msg_id: id,
                    channel_id: header.channel_id,
                    stream_type: 0,
                    msg_num: num,
                    response_code: code,
                    class: header.class,
                    encryption: cipher,
                    body,
                    extension_len: extension,
                };
                pushed.lock().unwrap().insert(id, msg);
                return;
            }
            if header.class != 0 {
                // A fetch's reply in the command class: its XML up to the payload
                // offset (all of it without one), and any payload after.
                if let Some(f) = fetching.get_mut(&num).filter(|f| f.msg_id == id) {
                    let split = if extension > 0 { extension.min(body.len()) } else { body.len() };
                    let xml = if split == 0 { Vec::new() } else { cipher.decrypt(&body[..split]) };
                    let mut events = vec![FetchEvent::Reply(code, String::from_utf8_lossy(&xml).into_owned())];
                    if split < body.len() {
                        events.push(FetchEvent::Data(super::video::media_of(header, body, cipher)));
                    }
                    for event in events {
                        if f.events.send(event).is_err() {
                            f.closed.store(true, Ordering::Relaxed);
                        }
                    }
                }
                return;
            }
            if id == cmd::VIDEO {
                // A bodiless 400 or worse is the device refusing the Preview. Ending
                // the subscription says so to the tile now, rather than after it has
                // waited out its wait for a first picture.
                if body.is_empty() && code >= 400 {
                    if let Some(c) = carried.remove(&num) {
                        warn!(
                            "baichuan: device refused video for channel {} ({:?}, handle {}): {code}",
                            c.channel, c.stream, c.handle
                        );
                    }
                    return;
                }
                if let Some(c) = carried.get_mut(&num) {
                    c.demux.push(&super::video::media_of(header, body, cipher));
                }
                return;
            }
            let Some(f) = fetching.get_mut(&num).filter(|f| f.msg_id == id) else { return };
            let event = if body.is_empty() {
                // 300 is a download saying it is all sent; 400 and up a refusal.
                if code == 300 || code >= 400 {
                    f.finished = true;
                }
                FetchEvent::Status(code)
            } else {
                FetchEvent::Data(super::video::media_of(header, body, cipher))
            };
            if f.events.send(event).is_err() {
                f.closed.store(true, Ordering::Relaxed);
            }
        })?;
        for c in carried.values_mut() {
            // A subscriber that has no use for sound has dropped its receiver;
            // that is not a reason to end its video.
            for frame in c.demux.take_audio() {
                let _ = c.audio.send(frame);
            }
            let out = c.demux.take();
            if out.is_empty() {
                continue;
            }
            if let Some(codec) = c.demux.codec() {
                if let Some(tx) = c.codec.take() {
                    let _ = tx.send(codec);
                }
            }
            if c.bytes.send(out).is_err() {
                c.closed.store(true, Ordering::Relaxed);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_freed_handle_is_reused() {
        let carried = |handles: &[u32]| -> HashMap<u16, Carried> {
            handles
                .iter()
                .enumerate()
                .map(|(i, &handle)| {
                    let (bytes, _) = mpsc::channel();
                    let (audio, _) = mpsc::channel();
                    let c = Carried {
                        channel: 0,
                        stream: StreamType::Sub,
                        handle,
                        demux: VideoStream::new(),
                        bytes,
                        codec: None,
                        audio,
                        closed: Arc::new(AtomicBool::new(false)),
                    };
                    (i as u16, c)
                })
                .collect()
        };
        assert_eq!(free_handle(&carried(&[])), 0);
        assert_eq!(free_handle(&carried(&[0, 1, 2])), 3);
        assert_eq!(free_handle(&carried(&[0, 2])), 1, "the gap a stopped stream left");
    }

    #[test]
    fn a_camera_counts_as_woken_only_when_it_wakes() {
        let sleep: Sleep = Arc::default();
        let list = |state: &str| {
            format!(
                "<body><ChannelInfoList><ChannelInfo><channelId>15</channelId>\
                 <loginState>{state}</loginState></ChannelInfo></ChannelInfoList></body>"
            )
        };
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        note_sleep(&sleep, &list("standby"), t0);
        assert_eq!(sleep.lock().unwrap()[&15], (true, t0));
        let woke = t0 + Duration::from_secs(60);
        note_sleep(&sleep, &list("online"), woke);
        note_sleep(&sleep, &list("online"), woke + Duration::from_secs(5));
        assert_eq!(sleep.lock().unwrap()[&15], (false, woke), "said again, it is the same wake");
        note_sleep(&sleep, &list("standby"), woke + Duration::from_secs(30));
        assert!(sleep.lock().unwrap()[&15].0);
    }

    #[test]
    fn live_stays_paused_until_every_pause_is_let_go() {
        let reach = Reach::Uid("PAUSETEST0000001".into());
        assert!(!live_paused(&reach, "admin"));
        let first = pause_live(&reach, "admin");
        let second = pause_live(&reach, "admin");
        assert!(live_paused(&reach, "admin"));
        assert!(!live_paused(&reach, "viewer"), "by device and user, as the connection is");
        drop(first);
        assert!(live_paused(&reach, "admin"), "one still holds it");
        drop(second);
        assert!(!live_paused(&reach, "admin"));
    }
}
