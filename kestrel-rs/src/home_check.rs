//! Noticing when a PTZ camera's home has drifted.
//!
//! A pan-and-tilt camera counts its way around: it knows where it points by
//! adding up its own movements. Now and then the count goes wrong, and from
//! then on it goes "home" to somewhere else and reports, truthfully as far as
//! it knows, that it is there. Its own calibration sweep puts that right, once
//! somebody notices. This notices.
//!
//! For each camera it is switched on for, and only those: when the camera says
//! it is at the coordinates home was taught at, its picture is compared with
//! pictures of home from about the same time of day ([`crate::video::align`]).
//! A view that has clearly shifted, three looks running, is calibrated, sent
//! home, and looked at again.
//!
//! A sweep takes a camera off what it is watching, so every doubt is settled
//! by doing nothing: a picture that cannot be matched never starts one, there
//! is at most one per camera in [`BETWEEN_SWEEPS`], and one that did not help
//! is not tried again until somebody has shown it home afresh.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::Timelike;
use log::{info, warn};
use serde::{Deserialize, Serialize};

use crate::events::Key;
use crate::manager::DeviceManager;
use crate::video::align;

/// Between looks at a camera with nothing wrong.
const EVERY: Duration = Duration::from_secs(15 * 60);
/// Until the next look when this one was put off, or found something.
const SOON: Duration = Duration::from_secs(2 * 60);
/// Least time between two sweeps of one camera.
const BETWEEN_SWEEPS: Duration = Duration::from_secs(6 * 60 * 60);
/// How far the view may sit from home, as a share of the frame's width. A
/// camera does not stop in quite the same place every time: one measured came
/// back to the same coordinates up to 1.8% apart.
const TOO_FAR: f32 = 0.04;
/// How close looks must be to each other to be saying the same thing.
const AGREEING: f32 = 0.025;
/// Looks that must agree before a sweep.
const LOOKS: u32 = 3;
/// Looks in a row that could not tell before saying so.
const UNSURE_LOOKS: u32 = 4;
/// How far the reported coordinates may be from home's and still be home.
const SAME_PLACE: i64 = 5;
/// Longest a sweep is waited for, and longest going home is.
const SWEEP_LIMIT: Duration = Duration::from_secs(4 * 60);
const HOME_LIMIT: Duration = Duration::from_secs(60);
/// Age at which an hour's picture is replaced by a newer one even though that
/// is known less directly: gardens change.
const STALE: u64 = 14 * 24 * 60 * 60;
/// Pictures of home somebody has vouched for that are kept.
const VOUCHED: usize = 6;
/// Width pictures of home are kept at; twice what they are compared at.
const KEPT_WIDTH: u32 = 640;

// ================================================================== the camera

/// What this needs of the cameras. A trait so all of it can be tested, waits
/// included, without one.
pub trait Cameras: Send + Sync {
    /// The cameras to look after now.
    fn watched(&self) -> Vec<Key>;
    fn name(&self, key: &Key) -> String;
    fn position(&self, key: &Key) -> Result<(i64, i64), String>;
    fn snapshot(&self, key: &Key) -> Result<Vec<u8>, String>;
    /// Whether a sweep is running, where the camera says.
    fn calibrating(&self, key: &Key) -> Option<bool>;
    fn calibrate(&self, key: &Key) -> Result<(), String>;
    fn go_home(&self, key: &Key) -> Result<(), String>;
    /// Whether it is detecting something: not the time to take it away.
    fn detecting(&self, key: &Key) -> bool;
    /// Pass some time. `false` when it is time to stop altogether.
    fn wait(&self, how_long: Duration) -> bool;
}

struct Real {
    manager: DeviceManager,
    detecting: Arc<dyn Fn(&Key) -> bool + Send + Sync>,
    stop: Arc<AtomicBool>,
}

impl Real {
    fn client(&self, key: &Key) -> Result<Arc<dyn crate::api::vendor::Vendor>, String> {
        self.manager.client(&key.0).ok_or_else(|| "not connected".to_string())
    }
}

impl Cameras for Real {
    fn watched(&self) -> Vec<Key> {
        let mut out = Vec::new();
        for config in self.manager.configs().iter().filter(|c| c.enabled) {
            let Some(client) = self.manager.client(&config.id) else { continue };
            for ch in client.channels() {
                // A look would wake a battery camera, every time.
                if config.home_check(ch.index) && ch.online && ch.ptz_supported && !config.is_battery(ch.index, ch.battery) {
                    out.push((config.id.clone(), ch.index));
                }
            }
        }
        out
    }
    fn name(&self, key: &Key) -> String {
        self.client(key)
            .ok()
            .and_then(|c| c.channels().iter().find(|c| c.index == key.1).map(|c| self.manager.channel_label(&key.0, c)))
            .unwrap_or_else(|| format!("Channel {}", key.1 + 1))
    }
    fn position(&self, key: &Key) -> Result<(i64, i64), String> {
        self.client(key)?.ptz_position(key.1).map_err(|e| e.to_string())
    }
    fn snapshot(&self, key: &Key) -> Result<Vec<u8>, String> {
        let client = self.client(key)?;
        let channel = client.channels().iter().find(|c| c.index == key.1).cloned().ok_or("no such channel")?;
        client.snapshot(&channel).map_err(|e| e.to_string())
    }
    fn calibrating(&self, key: &Key) -> Option<bool> {
        self.client(key).ok()?.ptz_calibrating(key.1).ok()?
    }
    fn calibrate(&self, key: &Key) -> Result<(), String> {
        self.client(key)?.ptz_calibrate(key.1).map_err(|e| e.to_string())
    }
    fn go_home(&self, key: &Key) -> Result<(), String> {
        self.client(key)?.ptz_go_home(key.1).map_err(|e| e.to_string())
    }
    fn detecting(&self, key: &Key) -> bool {
        (self.detecting)(key)
    }
    fn wait(&self, how_long: Duration) -> bool {
        let until = std::time::Instant::now() + how_long;
        while std::time::Instant::now() < until {
            if self.stop.load(Ordering::Relaxed) {
                return false;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        !self.stop.load(Ordering::Relaxed)
    }
}

// ============================================================= what home is

/// A picture of home, and how far *it* sits from home as first taught.
///
/// Every picture carries that offset so that drift cannot creep in: a view
/// that has slid 1% is good, and is kept, and is known to be 1% out when the
/// next one is measured against it.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Reference {
    file: String,
    dx: f32,
    dy: f32,
    /// How many measurements stand between this and a picture somebody
    /// vouched for. Each adds a little error, so fewer is better.
    steps: u32,
    taken: u64,
    /// Minutes past midnight, local time.
    minute: u32,
}

/// One camera's home, as kept on disk.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Home {
    pan: i64,
    tilt: i64,
    taught: u64,
    /// Shown to it by somebody: the first is where home is.
    vouched: Vec<Reference>,
    /// Its own, from looks that passed, one for each hour of the day.
    #[serde(default)]
    hours: BTreeMap<u32, Reference>,
    #[serde(default)]
    last_sweep: Option<u64>,
    /// A sweep did not put it right: no more until it is taught again.
    #[serde(default)]
    paused: bool,
}

impl Home {
    fn is_here(&self, (pan, tilt): (i64, i64)) -> bool {
        (pan - self.pan).abs() <= SAME_PLACE && (tilt - self.tilt).abs() <= SAME_PLACE
    }

    /// Every picture, nearest in time of day first.
    fn by_time_of_day(&self, minute: u32) -> Vec<&Reference> {
        let apart = |r: &Reference| {
            let d = r.minute.abs_diff(minute);
            d.min(24 * 60 - d.min(24 * 60))
        };
        let mut all: Vec<&Reference> = self.vouched.iter().chain(self.hours.values()).collect();
        all.sort_by_key(|r| (apart(r), r.steps));
        all
    }

    fn may_sweep(&self, now: u64) -> bool {
        // A clock set back reads as "just now", which is the safe way round.
        !self.paused && self.last_sweep.is_none_or(|last| now.saturating_sub(last) >= BETWEEN_SWEEPS.as_secs())
    }
}

/// Where the taught homes are kept: data rather than cache, because clearing
/// it would lose something only a person can give back.
pub fn home_dir() -> PathBuf {
    dirs::data_dir().unwrap_or_else(crate::config::config_dir).join("kestrel").join("home")
}

fn folder_for(dir: &Path, key: &Key) -> PathBuf {
    let device: String = key.0.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
    dir.join(format!("{device}-{}", key.1))
}

fn load(dir: &Path, key: &Key) -> Option<Home> {
    let home: Home = serde_json::from_slice(&std::fs::read(folder_for(dir, key).join("home.json")).ok()?).ok()?;
    (!home.vouched.is_empty()).then_some(home)
}

fn save(dir: &Path, key: &Key, home: &Home) -> Result<(), String> {
    let folder = folder_for(dir, key);
    let text = serde_json::to_vec_pretty(home).map_err(|e| e.to_string())?;
    // Beside it and then over it, so a crash half way leaves the old one.
    let part = folder.join("home.json.part");
    std::fs::create_dir_all(&folder)
        .and_then(|_| std::fs::write(&part, text))
        .and_then(|_| std::fs::rename(&part, folder.join("home.json")))
        .map_err(|e| format!("could not save it: {e}"))
}

fn save_picture(dir: &Path, key: &Key, file: &str, picture: &image::GrayImage) -> Result<(), String> {
    let folder = folder_for(dir, key);
    std::fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
    picture.save(folder.join(file)).map_err(|e| format!("could not save the picture: {e}"))
}

fn grey(jpeg: &[u8]) -> Result<image::GrayImage, String> {
    let picture = image::load_from_memory(jpeg).map_err(|e| format!("not a picture: {e}"))?.to_luma8();
    let height = (picture.height() as u64 * KEPT_WIDTH as u64 / picture.width().max(1) as u64).max(1) as u32;
    Ok(image::imageops::resize(&picture, KEPT_WIDTH, height, image::imageops::FilterType::Triangle))
}

fn seconds(at: SystemTime) -> u64 {
    at.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn minute_of_day(at: SystemTime) -> u32 {
    let local = chrono::DateTime::<chrono::Local>::from(at);
    local.hour() * 60 + local.minute()
}

// =============================================================== one look

/// What one look at a camera found.
#[derive(Debug, Clone, PartialEq)]
enum Look {
    /// Somewhere other than home, as far as it knows.
    Away,
    /// On the move, or watching something.
    Busy,
    /// At home by its own account, and this far from it by its picture.
    At(f32, f32),
    CannotTell,
    Failed(String),
}

impl Look {
    fn is_off(&self) -> bool {
        matches!(self, Look::At(dx, dy) if dx.hypot(*dy) > TOO_FAR)
    }
}

fn percent(dx: f32, dy: f32) -> String {
    format!("{:.0}%", dx.hypot(dy) * 100.0)
}

/// How far a picture sits from home, and by how many measurements that is
/// known. `None` where it matches no picture of home there is.
fn place(dir: &Path, key: &Key, home: &Home, picture: &image::GrayImage, minute: u32) -> Option<(f32, f32, u32)> {
    let folder = folder_for(dir, key);
    home.by_time_of_day(minute).into_iter().find_map(|r| {
        let reference = image::open(folder.join(&r.file)).ok()?.to_luma8();
        let shift = align::shift(&reference, picture)?;
        Some((r.dx + shift.dx, r.dy + shift.dy, r.steps + 1))
    })
}

/// Look at a camera: is it home, and does it look like home? A look that
/// passes may leave its picture behind as that hour's.
fn look(cameras: &dyn Cameras, dir: &Path, key: &Key, home: &mut Home, now: SystemTime) -> Look {
    if cameras.detecting(key) {
        return Look::Busy;
    }
    let taken = cameras.position(key).and_then(|before| {
        if !home.is_here(before) {
            return Ok(None);
        }
        let jpeg = cameras.snapshot(key)?;
        // Read again after: a picture taken on the way somewhere is no use.
        Ok(Some((before, jpeg, cameras.position(key)?)))
    });
    let picture = match taken {
        Err(err) => return Look::Failed(err),
        Ok(None) => return Look::Away,
        Ok(Some((before, _, after))) if before != after => return Look::Busy,
        Ok(Some((_, jpeg, _))) => match grey(&jpeg) {
            Ok(picture) => picture,
            Err(err) => return Look::Failed(err),
        },
    };

    let minute = minute_of_day(now);
    let Some((dx, dy, steps)) = place(dir, key, home, &picture, minute) else { return Look::CannotTell };
    let found = Look::At(dx, dy);
    if !found.is_off() {
        let hour = minute / 60;
        let worth_keeping = home
            .hours
            .get(&hour)
            .is_none_or(|old| steps <= old.steps || seconds(now).saturating_sub(old.taken) > STALE);
        if worth_keeping {
            let file = format!("hour-{hour:02}.png");
            match save_picture(dir, key, &file, &picture) {
                Ok(()) => {
                    home.hours.insert(hour, Reference { file, dx, dy, steps, taken: seconds(now), minute });
                    if let Err(err) = save(dir, key, home) {
                        warn!("home check {}/{}: {err}", key.0, key.1);
                    }
                }
                Err(err) => warn!("home check {}/{}: {err}", key.0, key.1),
            }
        }
    }
    found
}

// =========================================================== what to make of it

/// What several looks add up to.
#[derive(Debug, Default)]
struct Opinion {
    /// Looks in a row that agree it is off, and where the last had it.
    off: Vec<(f32, f32)>,
    unsure: u32,
}

#[derive(Debug, PartialEq)]
enum Verdict {
    Nothing,
    /// Cannot tell, for long enough to mention, once.
    SayUnsure,
    Sweep,
}

impl Opinion {
    /// Take in a look; `may_sweep` is whether a sweep is allowed just now.
    fn hear(&mut self, look: &Look, may_sweep: bool) -> Verdict {
        match look {
            // Says nothing about home either way.
            Look::Busy | Look::Failed(_) => Verdict::Nothing,
            Look::Away => {
                self.off.clear();
                Verdict::Nothing
            }
            Look::CannotTell => {
                self.off.clear();
                self.unsure += 1;
                if self.unsure == UNSURE_LOOKS { Verdict::SayUnsure } else { Verdict::Nothing }
            }
            Look::At(dx, dy) => {
                self.unsure = 0;
                if !look.is_off() {
                    self.off.clear();
                    return Verdict::Nothing;
                }
                if self.off.iter().any(|(x, y)| (x - dx).hypot(y - dy) > AGREEING) {
                    self.off.clear();
                }
                if self.off.len() < LOOKS as usize {
                    self.off.push((*dx, *dy));
                }
                if self.off.len() >= LOOKS as usize && may_sweep { Verdict::Sweep } else { Verdict::Nothing }
            }
        }
    }

    /// How long until the next look.
    fn next(&self, look: &Look, may_sweep: bool) -> Duration {
        let settling = look.is_off() && may_sweep;
        if settling || *look == Look::Busy { SOON } else { EVERY }
    }
}

// ================================================================ the worker

/// Something to tell the person: always on screen, and to the desktop where it
/// was not an answer to something they just did.
#[derive(Debug, Clone, PartialEq)]
pub struct News {
    pub text: String,
    pub alert: bool,
}

/// What the camera's menu shows.
#[derive(Debug, Clone, Default)]
pub struct Status {
    pub taught: bool,
    pub paused: bool,
    /// Something is under way for it now.
    pub working: bool,
    /// What the last look found, and when.
    pub last: Option<(String, SystemTime)>,
}

#[derive(Default)]
struct Shared {
    status: Mutex<HashMap<Key, Status>>,
    news: Mutex<Vec<News>>,
}

enum Ask {
    /// The view now is home: forget what was known before.
    Teach(Key),
    /// The view now is home as well: at night, say.
    AddView(Key),
    CheckNow(Key),
    Forget(String),
}

pub struct HomeCheck {
    shared: Arc<Shared>,
    asks: Sender<Ask>,
    stop: Arc<AtomicBool>,
    dir: PathBuf,
}

impl HomeCheck {
    pub fn start(manager: DeviceManager, detecting: Arc<dyn Fn(&Key) -> bool + Send + Sync>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let cameras = Real { manager, detecting, stop: Arc::clone(&stop) };
        let shared = Arc::new(Shared::default());
        let (asks, asked) = mpsc::channel();
        let dir = home_dir();
        let mut worker = Worker::new(Arc::new(cameras), Arc::clone(&shared), dir.clone());
        std::thread::Builder::new()
            .name("home-check".into())
            .spawn(move || worker.run(asked))
            .expect("failed to spawn the home check");
        HomeCheck { shared, asks, stop, dir }
    }

    pub fn status(&self, key: &Key) -> Status {
        let mut all = self.shared.status.lock().unwrap();
        // First asked about before the worker has got to it.
        all.entry(key.clone()).or_insert_with(|| status_of(load(&self.dir, key).as_ref())).clone()
    }

    pub fn teach(&self, key: Key) {
        self.ask(key, Ask::Teach);
    }
    pub fn add_view(&self, key: Key) {
        self.ask(key, Ask::AddView);
    }
    pub fn check_now(&self, key: Key) {
        self.ask(key, Ask::CheckNow);
    }
    /// A device was removed: its pictures of home go with it.
    pub fn forget_device(&self, device: &str) {
        let _ = self.asks.send(Ask::Forget(device.to_string()));
    }

    fn ask(&self, key: Key, what: impl FnOnce(Key) -> Ask) {
        self.status(&key);
        if let Some(status) = self.shared.status.lock().unwrap().get_mut(&key) {
            status.working = true;
        }
        let _ = self.asks.send(what(key));
    }

    pub fn take_news(&self) -> Vec<News> {
        std::mem::take(&mut *self.shared.news.lock().unwrap())
    }
}

impl Drop for HomeCheck {
    /// Told to stop, not waited for: it may be in the middle of a network
    /// call, and quitting must not hang on a camera.
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn status_of(home: Option<&Home>) -> Status {
    Status { taught: home.is_some(), paused: home.is_some_and(|h| h.paused), ..Status::default() }
}

/// What came of a check: in words, and whether it was news already told.
struct Checked {
    said: String,
    announced: bool,
}

struct Worker {
    cameras: Arc<dyn Cameras>,
    shared: Arc<Shared>,
    dir: PathBuf,
    opinions: HashMap<Key, Opinion>,
    due: HashMap<Key, SystemTime>,
}

impl Worker {
    fn new(cameras: Arc<dyn Cameras>, shared: Arc<Shared>, dir: PathBuf) -> Self {
        Worker { cameras, shared, dir, opinions: HashMap::new(), due: HashMap::new() }
    }

    fn run(&mut self, asked: Receiver<Ask>) {
        loop {
            match asked.recv_timeout(Duration::from_secs(1)) {
                Ok(ask) => self.answer(ask, SystemTime::now()),
                Err(RecvTimeoutError::Timeout) => self.round(SystemTime::now()),
                Err(RecvTimeoutError::Disconnected) => return,
            }
            if !self.cameras.wait(Duration::ZERO) {
                return;
            }
        }
    }

    fn answer(&mut self, ask: Ask, now: SystemTime) {
        match ask {
            Ask::Teach(key) => self.shown(&key, now, true),
            Ask::AddView(key) => self.shown(&key, now, false),
            Ask::CheckNow(key) => {
                let name = self.cameras.name(&key);
                match self.check(&key, now) {
                    // It has said something that matters more than the answer,
                    // which would cover it up.
                    Some(Checked { announced: true, .. }) => {}
                    Some(Checked { said, .. }) => self.say(format!("{name}: {said}"), false),
                    None => self.say(format!("{name}: set home first"), false),
                }
            }
            Ask::Forget(device) => {
                let keys: Vec<Key> = self.shared.status.lock().unwrap().keys().filter(|k| k.0 == device).cloned().collect();
                for key in keys {
                    let _ = std::fs::remove_dir_all(folder_for(&self.dir, &key));
                    self.shared.status.lock().unwrap().remove(&key);
                    self.opinions.remove(&key);
                    self.due.remove(&key);
                }
            }
        }
    }

    /// Look at whichever watched cameras are due.
    fn round(&mut self, now: SystemTime) {
        let watched = self.cameras.watched();
        // Switched off and on again starts from nothing.
        self.opinions.retain(|k, _| watched.contains(k));
        self.due.retain(|k, _| watched.contains(k));
        for key in watched {
            // A clock set back leaves a due time far off: look now instead.
            let waiting = self.due.get(&key).is_some_and(|at| at.duration_since(now).is_ok_and(|left| !left.is_zero() && left <= EVERY));
            if waiting {
                continue;
            }
            if self.check(&key, now).is_none() {
                // Not taught yet: cheap to ask again, and teaching resets this.
                self.due.insert(key, now + SOON);
            }
        }
    }

    /// One look and whatever follows from it, in words. `None`: never taught.
    fn check(&mut self, key: &Key, now: SystemTime) -> Option<Checked> {
        let Some(mut home) = load(&self.dir, key) else {
            self.note(key, None, None, now);
            return None;
        };
        let found = look(&*self.cameras, &self.dir, key, &mut home, now);
        let may_sweep = home.may_sweep(seconds(now)) && self.cameras.watched().contains(key);
        let opinion = self.opinions.entry(key.clone()).or_default();
        let verdict = opinion.hear(&found, may_sweep);
        let next = opinion.next(&found, may_sweep);
        self.due.insert(key.clone(), now + next);
        info!("home check {}/{}: {found:?}", key.0, key.1);

        let mut said = describe(&found, &home, may_sweep);
        let mut announced = false;
        match verdict {
            Verdict::Nothing => {}
            Verdict::SayUnsure => {
                announced = true;
                let name = self.cameras.name(key);
                self.say(
                    format!("{name}: can't tell whether home is right. If it looks right, choose Home check → Add this view of home"),
                    true,
                );
            }
            Verdict::Sweep => {
                self.note(key, Some(&home), Some(said.clone()), now);
                if let Some(status) = self.shared.status.lock().unwrap().get_mut(key) {
                    status.working = true;
                }
                if let Some(outcome) = self.put_right(key, &mut home, now) {
                    let name = self.cameras.name(key);
                    self.say(format!("{name}: {outcome}"), true);
                    said = outcome;
                    announced = true;
                }
                self.opinions.remove(key);
                self.due.insert(key.clone(), now + EVERY);
            }
        }
        self.note(key, Some(&home), Some(said.clone()), now);
        Some(Checked { said, announced })
    }

    /// Calibrate, send home, look again. `None` if it turned out not to be
    /// needed, or this is no longer the time.
    fn put_right(&mut self, key: &Key, home: &mut Home, now: SystemTime) -> Option<String> {
        let cameras = Arc::clone(&self.cameras);
        // Another wall may be watching the same camera and have come to the
        // same conclusion this same minute: whoever waits longer finds it done.
        let spread = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.subsec_nanos() as u64 % 60);
        if !cameras.wait(Duration::from_secs(spread)) || cameras.calibrating(key) == Some(true) {
            return None;
        }
        let Look::At(dx, dy) = look(&*cameras, &self.dir, key, home, now) else { return None };
        if !Look::At(dx, dy).is_off() || !cameras.watched().contains(key) {
            return None;
        }

        // Written down first: whatever happens next, this counts as the one.
        home.last_sweep = Some(seconds(now));
        if let Err(err) = save(&self.dir, key, home) {
            // Unable to remember it, a restart would do it again.
            return Some(format!("home is off by {}, but not calibrated: {err}", percent(dx, dy)));
        }
        let off = percent(dx, dy);
        info!("home check {}/{}: off by {off}, calibrating", key.0, key.1);
        if let Err(err) = cameras.calibrate(key) {
            return Some(format!("home is off by {off}, and calibrating failed: {err}"));
        }
        if !self.settled(key, Duration::from_secs(15), SWEEP_LIMIT) {
            return Some(format!("home was off by {off}; still calibrating after {} minutes", SWEEP_LIMIT.as_secs() / 60));
        }
        if let Err(err) = cameras.go_home(key) {
            return Some(format!("calibrated, but it would not go home: {err}"));
        }
        self.settled(key, Duration::from_secs(5), HOME_LIMIT);

        // Moving sets off its own motion detection, which takes a while to clear.
        let mut after = look(&*cameras, &self.dir, key, home, now);
        for _ in 0..9 {
            if !matches!(after, Look::Busy | Look::Failed(_)) || !cameras.wait(Duration::from_secs(20)) {
                break;
            }
            after = look(&*cameras, &self.dir, key, home, now);
        }
        let outcome = match after {
            Look::At(x, y) if after.is_off() => {
                home.paused = true;
                format!("calibrated, but home is still off by {}. It won't be calibrated again until you set home", percent(x, y))
            }
            Look::At(..) => format!("home was off by {off}, recalibrated"),
            Look::Away => {
                home.paused = true;
                "calibrated, but it no longer goes home to the same position. Set home again".into()
            }
            _ => format!("home was off by {off}, recalibrated. Couldn't confirm it is right now"),
        };
        if let Err(err) = save(&self.dir, key, home) {
            warn!("home check {}/{}: {err}", key.0, key.1);
        }
        Some(outcome)
    }

    /// Wait for a camera to come to rest: no sweep running and three readings
    /// the same. `false` if it had not within `limit`.
    fn settled(&self, key: &Key, first: Duration, limit: Duration) -> bool {
        const STEP: Duration = Duration::from_secs(3);
        if !self.cameras.wait(first) {
            return false;
        }
        let (mut waited, mut last, mut same) = (first, None, 0);
        while waited < limit {
            let at = self.cameras.position(key).ok();
            same = if at.is_some() && at == last { same + 1 } else { 0 };
            last = at;
            if same >= 2 && self.cameras.calibrating(key) != Some(true) {
                return true;
            }
            if !self.cameras.wait(STEP) {
                return false;
            }
            waited += STEP;
        }
        false
    }

    /// Somebody says the view now is home.
    fn shown(&mut self, key: &Key, now: SystemTime, afresh: bool) {
        let name = self.cameras.name(key);
        let done = self.learn(key, now, afresh);
        let (home, text) = match done {
            Ok(home) => (Some(home), if afresh { "home is set" } else { "added this view of home" }.to_string()),
            Err(err) => (load(&self.dir, key), format!("{}: {err}", if afresh { "home not set" } else { "view not added" })),
        };
        self.opinions.remove(key);
        self.due.insert(key.clone(), now + EVERY);
        self.note(key, home.as_ref(), None, now);
        self.say(format!("{name}: {text}"), false);
    }

    fn learn(&self, key: &Key, now: SystemTime, afresh: bool) -> Result<Home, String> {
        let at = self.cameras.position(key)?;
        let picture = grey(&self.cameras.snapshot(key)?)?;
        if self.cameras.position(key)? != at {
            return Err("the camera is moving".into());
        }
        // One that does not match itself has nothing in it to go by.
        if align::shift(&picture, &picture).is_none() {
            return Err("there is too little to see in the picture to recognise it by".into());
        }
        let mut home = match load(&self.dir, key) {
            Some(known) if !afresh => {
                if !known.is_here(at) {
                    return Err("the camera is not at home".into());
                }
                known
            }
            // The limit on sweeps outlives being shown home again.
            known => Home {
                pan: at.0,
                tilt: at.1,
                taught: seconds(now),
                last_sweep: known.and_then(|h| h.last_sweep),
                ..Home::default()
            },
        };
        // A view already known is not taken on anybody's word: adding one that
        // has drifted would make the drift part of home.
        let (dx, dy, steps) = place(&self.dir, key, &home, &picture, minute_of_day(now)).unwrap_or((0.0, 0.0, 0));
        if Look::At(dx, dy).is_off() {
            return Err(format!("it is off by {} from home as it was set", percent(dx, dy)));
        }
        let file = format!("view-{}.png", seconds(now));
        save_picture(&self.dir, key, &file, &picture)?;
        home.vouched.push(Reference { file, dx, dy, steps, taken: seconds(now), minute: minute_of_day(now) });
        if home.vouched.len() > VOUCHED {
            // The first stays: it is what home was set by.
            home.vouched.remove(1);
        }
        save(&self.dir, key, &home)?;
        self.sweep_out(key, &home);
        Ok(home)
    }

    /// Delete pictures nothing refers to any more.
    fn sweep_out(&self, key: &Key, home: &Home) {
        let kept: Vec<&str> = home.vouched.iter().chain(home.hours.values()).map(|r| r.file.as_str()).collect();
        for entry in std::fs::read_dir(folder_for(&self.dir, key)).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".png") && !kept.contains(&name.as_str()) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }

    fn say(&self, text: String, alert: bool) {
        info!("home check: {text}");
        self.shared.news.lock().unwrap().push(News { text, alert });
    }

    fn note(&self, key: &Key, home: Option<&Home>, said: Option<String>, now: SystemTime) {
        self.shared
            .status
            .lock()
            .unwrap()
            .insert(key.clone(), Status { last: said.map(|s| (s, now)), ..status_of(home) });
    }
}

fn describe(found: &Look, home: &Home, may_sweep: bool) -> String {
    match found {
        Look::Away => "not at home, so not checked".into(),
        Look::Busy => "busy, so not checked".into(),
        Look::CannotTell => "can't tell from this picture".into(),
        Look::Failed(err) => format!("could not check: {err}"),
        Look::At(dx, dy) if found.is_off() => {
            let off = percent(*dx, *dy);
            if home.paused {
                format!("home is off by {off}; set home to resume calibrating")
            } else if may_sweep {
                format!("home looks off by {off}; making sure")
            } else {
                format!("home is off by {off}")
            }
        }
        Look::At(..) => "home is right".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    /// A camera that counts its movements, and can lose count.
    struct Fake {
        /// Where it says it is, and how far its aim is from that, in pixels.
        says: Mutex<(i64, i64)>,
        slipped: Mutex<i32>,
        /// What `slipped` becomes when it is calibrated.
        after_sweep: i32,
        scene: Mutex<u64>,
        on: AtomicBool,
        detecting: AtomicBool,
        moving: AtomicBool,
        sweeps: AtomicUsize,
        homes: AtomicUsize,
    }

    impl Cameras for Fake {
        fn watched(&self) -> Vec<Key> {
            if self.on.load(Ordering::Relaxed) { vec![key()] } else { Vec::new() }
        }
        fn name(&self, _: &Key) -> String {
            "Yard".into()
        }
        fn position(&self, _: &Key) -> Result<(i64, i64), String> {
            let mut at = self.says.lock().unwrap();
            if self.moving.load(Ordering::Relaxed) {
                at.0 += 1;
            }
            Ok(*at)
        }
        fn snapshot(&self, _: &Key) -> Result<Vec<u8>, String> {
            Ok(scene(*self.scene.lock().unwrap(), *self.slipped.lock().unwrap()))
        }
        fn calibrating(&self, _: &Key) -> Option<bool> {
            Some(false)
        }
        fn calibrate(&self, _: &Key) -> Result<(), String> {
            self.sweeps.fetch_add(1, Ordering::Relaxed);
            *self.slipped.lock().unwrap() = self.after_sweep;
            Ok(())
        }
        fn go_home(&self, _: &Key) -> Result<(), String> {
            self.homes.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
        fn detecting(&self, _: &Key) -> bool {
            self.detecting.load(Ordering::Relaxed)
        }
        fn wait(&self, _: Duration) -> bool {
            true
        }
    }

    fn key() -> Key {
        ("nvr".into(), 2)
    }

    /// A made-up yard seen `slipped` pixels (of 640) to the right of home;
    /// scene 0 is fog.
    fn scene(seed: u64, slipped: i32) -> Vec<u8> {
        let mut frame = image::GrayImage::from_pixel(640, 360, image::Luma([110]));
        let mut s = seed;
        let mut dice = |n: i32| {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            ((s >> 32) as u32 % n as u32) as i32
        };
        for _ in 0..if seed == 0 { 0 } else { 260 } {
            let (w, h, u, v) = (8 + dice(90), 8 + dice(70), dice(1400) - 400 - slipped, dice(900) - 270);
            let shade = image::Luma([30 + dice(190) as u8]);
            for y in v.max(0)..(v + h).min(360) {
                for x in u.max(0)..(u + w).min(640) {
                    frame.put_pixel(x as u32, y as u32, shade);
                }
            }
        }
        let mut out = std::io::Cursor::new(Vec::new());
        frame.write_to(&mut out, image::ImageFormat::Jpeg).unwrap();
        out.into_inner()
    }

    struct Bench {
        camera: Arc<Fake>,
        worker: Worker,
        now: SystemTime,
    }

    impl Bench {
        fn new(after_sweep: i32) -> Bench {
            let camera = Arc::new(Fake {
                says: Mutex::new((1552, 325)),
                slipped: Mutex::new(0),
                after_sweep,
                scene: Mutex::new(7),
                on: AtomicBool::new(true),
                detecting: AtomicBool::new(false),
                moving: AtomicBool::new(false),
                sweeps: AtomicUsize::new(0),
                homes: AtomicUsize::new(0),
            });
            let dir = std::env::temp_dir().join(format!(
                "kestrel-home-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let worker = Worker::new(camera.clone(), Arc::new(Shared::default()), dir);
            Bench { camera, worker, now: UNIX_EPOCH + Duration::from_secs(1_800_000_000) }
        }
        fn taught(after_sweep: i32) -> Bench {
            let mut b = Bench::new(after_sweep);
            b.worker.answer(Ask::Teach(key()), b.now);
            assert_eq!(b.news(), ["Yard: home is set"]);
            b
        }
        fn slip(&self, by: i32) {
            *self.camera.slipped.lock().unwrap() = by;
        }
        /// Let this much time pass, a minute at a time.
        fn pass(&mut self, minutes: u64) {
            for _ in 0..minutes {
                self.now += Duration::from_secs(60);
                self.worker.round(self.now);
            }
        }
        fn sweeps(&self) -> usize {
            self.camera.sweeps.load(Ordering::Relaxed)
        }
        fn news(&self) -> Vec<String> {
            std::mem::take(&mut *self.worker.shared.news.lock().unwrap()).into_iter().map(|n| n.text).collect()
        }
        fn home(&self) -> Home {
            load(&self.worker.dir, &key()).expect("a home")
        }
    }

    impl Drop for Bench {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.worker.dir);
        }
    }

    #[test]
    fn a_home_that_drifted_is_calibrated_once_and_said() {
        let mut b = Bench::taught(0);
        b.pass(20);
        assert_eq!(b.sweeps(), 0, "nothing wrong yet");
        b.slip(51);
        b.pass(25);
        assert_eq!((b.sweeps(), b.camera.homes.load(Ordering::Relaxed)), (1, 1));
        assert_eq!(b.news(), ["Yard: home was off by 8%, recalibrated"]);
        b.pass(120);
        assert_eq!(b.sweeps(), 1);
        assert!(!b.home().paused);
    }

    #[test]
    fn stopping_a_little_differently_each_time_is_not_drift() {
        let mut b = Bench::taught(0);
        for by in [12, -12, 6, -10, 11] {
            b.slip(by);
            b.pass(30);
        }
        assert_eq!(b.sweeps(), 0);
        assert!(b.news().is_empty());
    }

    /// Off by a little more every hour: each step is small beside the last
    /// picture kept, and must still add up.
    #[test]
    fn slow_drift_is_not_learnt_as_home() {
        let mut b = Bench::taught(0);
        for step in 1..=8 {
            b.slip(step * 6);
            b.pass(60);
        }
        assert_eq!(b.sweeps(), 1);
    }

    #[test]
    fn one_or_two_bad_looks_are_not_enough() {
        let mut b = Bench::taught(0);
        b.slip(51);
        b.pass(16);
        b.slip(0);
        b.pass(60);
        assert_eq!(b.sweeps(), 0);
    }

    #[test]
    fn a_sweep_that_did_not_help_is_not_repeated() {
        let mut b = Bench::taught(60);
        b.slip(60);
        b.pass(8 * 60);
        assert_eq!(b.sweeps(), 1);
        assert!(b.home().paused);
        assert_eq!(b.news().len(), 1, "said once");
        // Shown home afresh, it is on duty again.
        b.worker.answer(Ask::Teach(key()), b.now);
        assert!(!b.home().paused);
        b.pass(60);
        assert_eq!(b.sweeps(), 1, "where it points now is home");
    }

    #[test]
    fn never_twice_within_six_hours() {
        let mut b = Bench::taught(0);
        b.slip(51);
        b.pass(25);
        assert_eq!(b.sweeps(), 1);
        b.slip(51);
        b.pass(5 * 60);
        assert_eq!(b.sweeps(), 1);
        b.pass(90);
        assert_eq!(b.sweeps(), 2);
    }

    #[test]
    fn not_at_home_moving_or_detecting_is_left_alone() {
        let mut b = Bench::taught(0);
        b.slip(51);
        b.camera.detecting.store(true, Ordering::Relaxed);
        b.pass(60);
        b.camera.detecting.store(false, Ordering::Relaxed);
        *b.camera.says.lock().unwrap() = (900, 100);
        b.pass(60);
        *b.camera.says.lock().unwrap() = (1552, 325);
        b.camera.moving.store(true, Ordering::Relaxed);
        b.pass(1);
        assert_eq!(b.sweeps(), 0);
        assert!(b.news().is_empty());
    }

    #[test]
    fn not_being_able_to_tell_never_sweeps_and_is_said_once() {
        for view in [0, 4242] {
            let mut b = Bench::taught(0);
            *b.camera.scene.lock().unwrap() = view;
            b.pass(5 * 60);
            assert_eq!(b.sweeps(), 0);
            let news = b.news();
            assert_eq!(news.len(), 1, "{news:?}");
            assert!(news[0].contains("Add this view of home"));
        }
    }

    #[test]
    fn an_answer_does_not_cover_up_news() {
        let mut b = Bench::taught(0);
        *b.camera.scene.lock().unwrap() = 4242;
        for _ in 0..4 {
            b.worker.answer(Ask::CheckNow(key()), b.now);
        }
        let news = b.news();
        assert_eq!(news.len(), 4, "one each, {news:?}");
        assert!(news[3].contains("Add this view of home"));
    }

    /// Night looks nothing like day: shown once, it is known from then on,
    /// and drift is caught in either.
    #[test]
    fn a_second_view_of_home_can_be_added() {
        let mut b = Bench::taught(0);
        *b.camera.scene.lock().unwrap() = 99;
        b.worker.answer(Ask::AddView(key()), b.now);
        assert_eq!(b.news(), ["Yard: added this view of home"]);
        b.pass(120);
        assert!(b.news().is_empty());
        b.slip(51);
        b.pass(25);
        assert_eq!(b.sweeps(), 1);
        *b.camera.says.lock().unwrap() = (900, 100);
        b.worker.answer(Ask::AddView(key()), b.now);
        assert!(b.news().last().unwrap().contains("not at home"));
    }

    /// Added by a slip of the hand while the camera is off, a view must not
    /// turn the drift into home.
    #[test]
    fn a_drifted_view_cannot_be_added_as_home() {
        let mut b = Bench::taught(0);
        b.slip(51);
        b.worker.answer(Ask::AddView(key()), b.now);
        assert_eq!(b.news(), ["Yard: view not added: it is off by 8% from home as it was set"]);
        assert_eq!(b.home().vouched.len(), 1);
        b.slip(12);
        b.worker.answer(Ask::AddView(key()), b.now + Duration::from_secs(1));
        let added = b.home().vouched[1].clone();
        assert!((added.dx + 12.0 / 640.0).abs() < 0.005, "kept with how far out it is: {added:?}");
        b.slip(51);
        b.pass(25);
        assert_eq!(b.sweeps(), 1);
    }

    #[test]
    fn nothing_is_done_for_a_camera_switched_off_or_never_taught() {
        let mut b = Bench::new(0);
        b.slip(51);
        b.pass(60);
        assert_eq!((b.sweeps(), b.news().len()), (0, 0), "on, and waiting to be shown home");

        let mut b = Bench::taught(0);
        b.camera.on.store(false, Ordering::Relaxed);
        b.slip(51);
        b.pass(120);
        // Asked by hand it will say, and still not act.
        for _ in 0..4 {
            b.worker.answer(Ask::CheckNow(key()), b.now);
        }
        assert_eq!(b.sweeps(), 0);
        assert_eq!(b.news().last().unwrap(), "Yard: home is off by 8%");
    }

    #[test]
    fn a_picture_with_nothing_in_it_cannot_be_home() {
        let mut b = Bench::new(0);
        *b.camera.scene.lock().unwrap() = 0;
        b.worker.answer(Ask::Teach(key()), b.now);
        assert!(b.news()[0].contains("too little to see"));
        assert!(load(&b.worker.dir, &key()).is_none());
    }

    #[test]
    fn a_removed_device_takes_its_pictures_with_it() {
        let mut b = Bench::taught(0);
        let folder = folder_for(&b.worker.dir, &key());
        assert!(folder.exists());
        b.worker.answer(Ask::Forget("nvr".into()), b.now);
        assert!(!folder.exists());
    }
}
