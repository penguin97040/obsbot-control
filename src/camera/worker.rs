//! CameraWorker: owns the camera on a background thread. The interface posts
//! commands (never blocking) and reads a copied CameraState snapshot.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::{CameraBackend, DeviceInfo, UvcCtl, UvcInfo, POWER_LINE_50HZ, POWER_LINE_60HZ};
use crate::protocol::{self, AiMode, Fov, FrameReply, Model, Receiver, Status, Variant, XuBuffer, XU_LENGTH};
use crate::safety::{self, GimbalMotion};
use crate::{log_error, log_info, log_warn, logx};

const SCAN_INTERVAL: Duration = Duration::from_millis(2000);
const STATUS_INTERVAL: Duration = Duration::from_millis(1000);
const PRESENCE_INTERVAL: Duration = Duration::from_millis(3000);
/// Status polls in a row that may fail before the camera counts as gone.
const MAX_FAILED_POLLS: u32 = 3;
/// How soon after a gimbal stop to read the new position.
const POLL_AFTER_STOP: Duration = Duration::from_millis(300);
const GIMBAL_RESEND: Duration = Duration::from_millis(100);
/// Hold-to-move stops by itself if the interface stops refreshing it for this long.
const GIMBAL_DEAD_MAN: Duration = Duration::from_millis(250);
const REPLY_POLLS: u32 = 8;
const REPLY_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Which protocol codes to use where the sources disagree (see docs/PROTOCOL.md).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VariantSetting {
    Auto = 0,
    Tiny2 = 1,
    Lite = 2,
}

impl VariantSetting {
    pub fn from_index(i: i32) -> VariantSetting {
        match i {
            1 => VariantSetting::Tiny2,
            2 => VariantSetting::Lite,
            _ => VariantSetting::Auto,
        }
    }
}

#[derive(Clone, Debug)]
pub struct CameraState {
    pub connected: bool,
    pub device: DeviceInfo,
    pub available: Vec<DeviceInfo>,
    pub xu: bool,
    pub xu_location: u32,
    pub variant: Variant,
    pub uvc: [UvcInfo; UvcCtl::COUNT],
    pub status: Status,
    pub raw_status: XuBuffer,
    /// The last Developer-tab result.
    pub dev_output: String,
}

impl Default for CameraState {
    fn default() -> Self {
        CameraState {
            connected: false,
            device: DeviceInfo::default(),
            available: Vec::new(),
            xu: false,
            xu_location: 0,
            variant: Variant::Tiny2,
            uvc: [UvcInfo::default(); UvcCtl::COUNT],
            status: Status::default(),
            raw_status: [0; XU_LENGTH],
            dev_output: String::new(),
        }
    }
}

impl CameraState {
    pub fn uvc(&self, c: UvcCtl) -> &UvcInfo {
        &self.uvc[c.index()]
    }
}

type Task = Box<dyn FnOnce(&mut Inner) + Send>;

#[derive(Default)]
struct GimbalWant {
    pitch: f32,
    yaw: f32,
    refreshed: Option<Instant>,
}

struct Shared {
    queue: Mutex<VecDeque<(String, Task)>>,
    queue_cv: Condvar,
    /// Wakes the worker without a queued task (a hold changed). Set with the queue locked.
    wake: AtomicBool,
    state: Mutex<CameraState>,
    generation: AtomicU64,
    running: AtomicBool,
    switching: AtomicBool,
    variant_setting: AtomicI32,
    /// The anti-flicker value to apply on connecting; -1 leaves the camera alone.
    anti_flicker: AtomicI32,
    /// The preferred camera path and a counter bumped on every selection.
    preference: Mutex<(String, u64)>,
    gimbal: Mutex<GimbalWant>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Shared {
    fn new() -> Self {
        Shared {
            queue: Mutex::new(VecDeque::new()),
            queue_cv: Condvar::new(),
            wake: AtomicBool::new(false),
            state: Mutex::new(CameraState::default()),
            generation: AtomicU64::new(1),
            running: AtomicBool::new(false),
            switching: AtomicBool::new(false),
            variant_setting: AtomicI32::new(0),
            anti_flicker: AtomicI32::new(-1),
            preference: Mutex::new((String::new(), 0)),
            gimbal: Mutex::new(GimbalWant::default()),
        }
    }

    fn update_state(&self, f: impl FnOnce(&mut CameraState)) {
        f(&mut lock(&self.state));
        self.generation.fetch_add(1, Ordering::Relaxed);
    }

    fn snapshot(&self) -> CameraState {
        lock(&self.state).clone()
    }

    /// One control's state, without copying the rest.
    fn uvc(&self, c: UvcCtl) -> UvcInfo {
        lock(&self.state).uvc[c.index()]
    }

    /// Applies a change only when `differs` says it would change something, so the
    /// interface isn't redrawn for nothing.
    fn update_state_if(&self, differs: impl FnOnce(&CameraState) -> bool, f: impl FnOnce(&mut CameraState)) {
        let mut state = lock(&self.state);
        if differs(&state) {
            f(&mut state);
            drop(state);
            self.generation.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn clear_gimbal_hold(&self) {
        *lock(&self.gimbal) = GimbalWant::default();
    }

    /// Wakes the worker to look at the hold again. Never call with `gimbal` locked.
    fn wake_worker(&self) {
        {
            // With the queue locked, the worker can't miss this between its check and its wait.
            let _queue = lock(&self.queue);
            self.wake.store(true, Ordering::Relaxed);
        }
        self.queue_cv.notify_one();
    }

    fn running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    fn switching(&self) -> bool {
        self.switching.load(Ordering::Relaxed)
    }
}

pub type BackendFactory = Box<dyn FnOnce() -> Box<dyn CameraBackend> + Send>;

pub struct CameraWorker {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl CameraWorker {
    pub fn new() -> Self {
        CameraWorker { shared: Arc::new(Shared::new()), thread: None }
    }

    /// Starts the thread. The backend is made on that thread, so it may hold
    /// thread-bound handles (COM objects on Windows).
    pub fn start(&mut self, make_backend: BackendFactory) {
        if self.shared.running.swap(true, Ordering::SeqCst) {
            return;
        }
        let shared = self.shared.clone();
        let spawned = std::thread::Builder::new().name("camera".into()).spawn(move || {
            let mut inner = Inner::new(shared, make_backend());
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| inner.run()));
            if result.is_err() {
                inner.recover_from_panic();
            }
        });
        match spawned {
            Ok(handle) => self.thread = Some(handle),
            Err(_) => {
                self.shared.running.store(false, Ordering::SeqCst);
                log_error!("Could not start the camera thread.");
            }
        }
    }

    pub fn stop(&mut self) {
        if !self.shared.running.swap(false, Ordering::SeqCst) {
            return;
        }
        self.shared.queue_cv.notify_all();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }

    pub fn snapshot(&self) -> CameraState {
        self.shared.snapshot()
    }

    /// One control's current state.
    pub fn uvc(&self, c: UvcCtl) -> UvcInfo {
        self.shared.uvc(c)
    }

    /// Changes whenever the snapshot may have.
    pub fn generation(&self) -> u64 {
        self.shared.generation.load(Ordering::Relaxed)
    }

    fn post(&self, key: &str, task: impl FnOnce(&mut Inner) + Send + 'static) {
        {
            let mut queue = lock(&self.shared.queue);
            if !key.is_empty() {
                // A newer value replaces a queued one (e.g. while dragging a slider), and
                // goes to the back so it can't overtake commands issued before it.
                queue.retain(|(k, _)| k != key);
            }
            queue.push_back((key.to_string(), Box::new(task)));
        }
        self.shared.queue_cv.notify_one();
    }

    // ---- Settings that affect behaviour; safe to call any time ---------------------

    pub fn set_variant_setting(&self, v: VariantSetting) {
        self.shared.variant_setting.store(v as i32, Ordering::Relaxed);
        self.post("variant", |w| {
            let variant = w.effective_variant();
            w.shared.update_state(|s| s.variant = variant);
        });
    }

    pub fn set_anti_flicker_on_connect(&self, power_line_value: i32) {
        self.shared.anti_flicker.store(power_line_value, Ordering::Relaxed);
    }

    pub fn select_device(&self, path: &str) {
        {
            let mut pref = lock(&self.shared.preference);
            pref.0 = path.to_string();
            pref.1 += 1;
            self.shared.switching.store(true, Ordering::SeqCst);
        }
        self.shared.clear_gimbal_hold();
        self.post("selection", |_| {});
    }

    // ---- Asynchronous commands -------------------------------------------------------

    pub fn set_uvc(&self, c: UvcCtl, value: i32, is_auto: bool) {
        let info = self.shared.uvc(c);
        if !info.supported {
            return;
        }
        let value = value.clamp(info.min, info.max);
        // Update the snapshot straight away so sliders don't jump back while queued.
        self.shared.update_state(|s| {
            let u = &mut s.uvc[c.index()];
            u.value = value;
            u.is_auto = is_auto;
        });
        let key = format!("uvc:{}", c.index());
        self.post(&key.clone(), move |w| {
            if !w.backend.is_open() {
                return;
            }
            let result = w.backend.set_uvc(c, value, is_auto);
            if let Err(e) = &result {
                log_error!("Setting {} failed: {e}", c.log_name());
            }
            if is_auto || result.is_err() {
                if let Some((v, a)) = w.backend.get_uvc(c) {
                    w.shared.update_state(|s| {
                        s.uvc[c.index()].value = v;
                        s.uvc[c.index()].is_auto = a;
                    });
                }
            } else if !lock(&w.shared.queue).iter().any(|(k, _)| *k == key) {
                // A full refresh may have put the older value back. A newer queued value wins.
                w.shared.update_state_if(
                    |s| s.uvc(c).value != value || s.uvc(c).is_auto,
                    |s| {
                        s.uvc[c.index()].value = value;
                        s.uvc[c.index()].is_auto = false;
                    },
                );
            }
        });
    }

    pub fn reset_image_defaults(&self) {
        self.post("", |w| {
            if !w.backend.is_open() {
                return;
            }
            let (mut tried, mut refused) = (0, 0);
            for c in [
                UvcCtl::Brightness,
                UvcCtl::Contrast,
                UvcCtl::Hue,
                UvcCtl::Saturation,
                UvcCtl::Sharpness,
                UvcCtl::Gamma,
                UvcCtl::Gain,
                UvcCtl::BacklightComp,
                UvcCtl::WhiteBalance,
                UvcCtl::Exposure,
                UvcCtl::Focus,
            ] {
                if let Some(info) = w.backend.query_uvc(c) {
                    tried += 1;
                    if w.backend.set_uvc(c, info.def, info.can_auto).is_err() {
                        refused += 1;
                    }
                }
                w.service_gimbal();
            }
            w.query_all_uvc();
            if refused > 0 {
                log_warn!("Image settings only partly reset: the camera refused {refused} of {tried} controls.");
            } else {
                log_info!("Image settings reset to camera defaults.");
            }
        });
    }

    pub fn set_ai_mode(&self, m: AiMode) {
        self.shared.update_state(|s| s.status.ai_mode = Some(m));
        self.post("ai", move |w| {
            w.send_simple(&format!("AI tracking \u{2192} {}", m.name()), &m.command());
        });
    }

    pub fn set_sport_tracking(&self, sport: bool) {
        self.shared.update_state(|s| s.status.sport_tracking = sport);
        self.post("trackspeed", move |w| {
            let what = if sport { "Tracking speed \u{2192} sport" } else { "Tracking speed \u{2192} standard" };
            w.send_framed(what, Receiver::Ai, protocol::cmd::TRACKING_SPEED, &[if sport { 2 } else { 0 }], true);
        });
    }

    pub fn set_hdr(&self, on: bool) {
        self.shared.update_state(|s| s.status.hdr = on);
        self.post("hdr", move |w| {
            w.send_simple(if on { "HDR on" } else { "HDR off" }, &protocol::hdr_command(on));
        });
    }

    pub fn set_fov(&self, f: Fov) {
        self.post("fov", move |w| {
            let v = w.effective_variant();
            if !w.send_simple(&format!("Field of view \u{2192} {}", f.name()), &f.command(v)) {
                return;
            }
            w.pause(Duration::from_millis(300));
            w.read_status();
            let st = w.shared.snapshot().status;
            if st.valid && Fov::from_status(st.fov_raw, v) != Some(f) {
                log_warn!(
                    "Field of view status reads {}. If the picture didn't change, try the other protocol variant on the Developer tab.",
                    st.fov_raw
                );
            }
        });
    }

    pub fn set_sleep(&self, sleep: bool) {
        self.post("sleep", move |w| {
            let what = if sleep { "Sleep" } else { "Wake" };
            if w.effective_variant() == Variant::Lite {
                w.send_simple(what, &protocol::simple_sleep_command(sleep));
            } else {
                let payload = [sleep as u8, 0, 0, 0];
                let ok = w.send_framed(what, Receiver::Camera, protocol::cmd::SLEEP_WAKE, &payload, true).is_some();
                if !ok && w.shared.running() && !w.shared.switching() && !w.may_be_moving() {
                    log_info!("Trying the alternative {} command...", if sleep { "sleep" } else { "wake" });
                    w.send_simple(what, &protocol::simple_sleep_command(sleep));
                }
            }
            w.pause(Duration::from_millis(500));
            w.read_status();
        });
    }

    pub fn recentre(&self) {
        self.post("recentre", |w| {
            if w.send_framed("Centre gimbal", Receiver::Gimbal, protocol::cmd::RECENTRE, &[0; 6], true).is_none() {
                if !w.shared.running() || w.shared.switching() || w.may_be_moving() {
                    return;
                }
                log_info!("Trying the alternative centre command...");
                w.send_simple("Centre gimbal", &protocol::simple_recentre_command());
            }
        });
    }

    pub fn goto_position(&self, pan: i32, tilt: i32, zoom: i32) {
        self.post("goto", move |w| {
            if !w.backend.is_open() {
                return;
            }
            let a = w.backend.set_uvc(UvcCtl::Pan, pan, false);
            let b = w.backend.set_uvc(UvcCtl::Tilt, tilt, false);
            let has_zoom = w.shared.uvc(UvcCtl::Zoom).supported;
            let c = if has_zoom { w.backend.set_uvc(UvcCtl::Zoom, zoom, false) } else { Ok(()) };
            if a.is_err() || b.is_err() || c.is_err() {
                let word = |r: &Result<(), String>| if r.is_ok() { "ok" } else { "failed" };
                let zoom_word = if has_zoom { word(&c) } else { "not supported" };
                log_warn!("Preset recall partly failed (pan {}, tilt {}, zoom {zoom_word}).", word(&a), word(&b));
            } else if has_zoom {
                log_info!("Moved to preset (pan {pan}, tilt {tilt}, zoom {zoom}).");
            } else {
                log_info!("Moved to preset (pan {pan}, tilt {tilt}, zoom not supported).");
            }
            // Read back the camera's values, including clamping and partial failures.
            w.query_all_uvc();
        });
    }

    pub fn refresh_all(&self) {
        self.post("refresh", |w| {
            if !w.backend.is_open() {
                return;
            }
            w.query_all_uvc();
            w.read_status();
            log_info!("Refreshed camera values.");
        });
    }

    /// Hold-to-move. Call about every frame while a direction is held; movement stops
    /// by itself if the calls stop for longer than the dead-man timeout.
    pub fn hold_gimbal_velocity(&self, pitch_deg_per_sec: f32, yaw_deg_per_sec: f32) {
        if self.shared.switching() {
            return;
        }
        if !pitch_deg_per_sec.is_finite() || !yaw_deg_per_sec.is_finite() {
            self.release_gimbal();
            return;
        }
        let changed = {
            let mut g = lock(&self.shared.gimbal);
            if self.shared.switching() {
                return;
            }
            let (pitch, yaw) = (safety::velocity(pitch_deg_per_sec), safety::velocity(yaw_deg_per_sec));
            let held = g.refreshed.is_some_and(|t| t.elapsed() < GIMBAL_DEAD_MAN);
            let changed = !held || g.pitch != pitch || g.yaw != yaw;
            *g = GimbalWant { pitch, yaw, refreshed: Some(Instant::now()) };
            changed
        };
        // A plain refresh only moves the dead-man on.
        if changed {
            self.shared.wake_worker();
        }
    }

    /// Stops hold-to-move straight away (the button was released).
    pub fn release_gimbal(&self) {
        self.shared.clear_gimbal_hold();
        self.shared.wake_worker();
    }

    // ---- Developer tab -----------------------------------------------------------------

    pub fn dev_set_raw(&self, selector: u8, bytes: Vec<u8>) {
        if bytes.len() > XU_LENGTH {
            log_warn!("Developer SET rejected: at most 60 bytes are allowed.");
            self.shared.update_state(|s| s.dev_output = "SET rejected: at most 60 bytes are allowed.".into());
            return;
        }
        self.post("", move |w| {
            let mut buf = [0u8; XU_LENGTH];
            buf[..bytes.len()].copy_from_slice(&bytes);
            let result = w.backend.xu_set(selector, &buf);
            if selector == protocol::SELECTOR_FRAMED {
                // Any raw frame may be a move, so count it as one.
                if result.is_ok() {
                    w.dev_motion = true;
                } else {
                    w.stop_after_failed_send();
                }
            }
            let out = format!(
                "SET selector {selector}: {}\n{}",
                result.err().unwrap_or_else(|| "OK".into()),
                protocol::to_hex(&buf)
            );
            log_info!("[dev] {out}");
            w.shared.update_state(|s| s.dev_output = out);
        });
    }

    pub fn dev_get_raw(&self, selector: u8) {
        self.post("", move |w| {
            let (text, buf) = match w.backend.xu_get(selector) {
                Ok(buf) => ("OK".to_string(), buf),
                Err(e) => (e, [0u8; XU_LENGTH]),
            };
            let out = format!("GET selector {selector}: {text}\n{}", protocol::to_hex(&buf));
            log_info!("[dev] {out}");
            w.shared.update_state(|s| s.dev_output = out);
        });
    }

    pub fn dev_framed(&self, receiver: Receiver, command: u16, payload: Vec<u8>) {
        if payload.len() > protocol::MAX_PAYLOAD {
            log_warn!("Developer frame rejected: at most 44 payload bytes are allowed.");
            self.shared.update_state(|s| s.dev_output = "Frame rejected: at most 44 payload bytes are allowed.".into());
            return;
        }
        self.post("", move |w| {
            let what = format!("[dev] framed command 0x{command:04X}");
            let out = match w.send_framed(&what, receiver, command, &payload, true) {
                Some(reply) => {
                    format!("{what}: reply flags 0x{:02X}\npayload: {}", reply.flags, protocol::to_hex(&reply.payload))
                }
                None => format!("{what}: no reply"),
            };
            w.shared.update_state(|s| s.dev_output = out);
        });
    }
}

impl Drop for CameraWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The worker thread's side: owns the backend.
struct Inner {
    shared: Arc<Shared>,
    backend: Box<dyn CameraBackend>,
    gimbal: GimbalMotion,
    /// Developer-tab movement may be running. It is meant to continue, so only
    /// stop_gimbal acts on it, never service_gimbal by itself.
    dev_motion: bool,
    last_gimbal_send: Option<Instant>,
    /// When a stop last failed, until one works or a new move starts.
    last_failed_stop: Option<Instant>,
    /// When to read the camera's status next.
    next_status: Instant,
    /// Status polls failed in a row; None until the camera has answered one, so a
    /// camera that can't report anything isn't taken for a dead one.
    failed_polls: Option<u32>,
    seq: u16,
    /// The camera that last failed to open, so retries don't fill the log.
    failed_open: Option<String>,
}

impl Inner {
    fn new(shared: Arc<Shared>, backend: Box<dyn CameraBackend>) -> Self {
        // The camera keeps its last reply between runs, so don't start from the same number.
        let seq = SystemTime::now().duration_since(UNIX_EPOCH).map_or(1, |t| (t.as_millis() as u16).max(1));
        Inner {
            shared,
            backend,
            gimbal: GimbalMotion::default(),
            dev_motion: false,
            last_gimbal_send: None,
            last_failed_stop: None,
            next_status: Instant::now(),
            failed_polls: None,
            seq,
            failed_open: None,
        }
    }

    fn run(&mut self) {
        if let Err(e) = self.backend.thread_start() {
            log_error!("Camera worker startup failed: {e}");
            self.shared.running.store(false, Ordering::SeqCst);
            return;
        }
        log_info!("Camera worker started.");
        let mut last_scan: Option<Instant> = None;
        let mut last_presence = Instant::now();

        while self.shared.running() {
            let tasks: VecDeque<(String, Task)> = {
                let queue = lock(&self.shared.queue);
                // Wake often enough to service hold-to-move smoothly.
                let wait = Duration::from_millis(if self.gimbal.moving { 20 } else { 100 });
                let (mut queue, _) = self
                    .shared
                    .queue_cv
                    .wait_timeout_while(queue, wait, |q| {
                        q.is_empty() && !self.shared.wake.load(Ordering::Relaxed) && self.shared.running()
                    })
                    .unwrap_or_else(|e| e.into_inner());
                self.shared.wake.store(false, Ordering::Relaxed);
                std::mem::take(&mut *queue)
            };
            if !self.shared.running() {
                break;
            }
            let mut tasks = tasks;
            if self.shared.switching() {
                let generation = lock(&self.shared.preference).1;
                // A new choice gets a fresh, fully logged attempt.
                self.failed_open = None;
                if !self.backend.is_open() || self.disconnect("switching camera", true) {
                    self.try_connect();
                    // A newer selection made while connecting must still be serviced.
                    let pref = lock(&self.shared.preference);
                    if pref.1 == generation {
                        self.shared.switching.store(false, Ordering::SeqCst);
                    }
                }
                // Queued commands belong to the previous camera.
                tasks.clear();
            }
            // A stop mustn't wait behind queued work.
            if self.backend.is_open() {
                self.service_gimbal();
            }
            for (_, task) in tasks {
                if !self.shared.running() {
                    break;
                }
                task(self);
                // Keep the hold-to-move dead-man responsive between queued tasks.
                if self.backend.is_open() {
                    self.service_gimbal();
                }
            }
            if !self.shared.running() {
                break;
            }

            let now = Instant::now();
            if !self.backend.is_open() {
                if last_scan.is_none_or(|t| now - t >= SCAN_INTERVAL) {
                    last_scan = Some(now);
                    self.try_connect();
                    last_presence = Instant::now();
                }
                continue;
            }

            self.service_gimbal();

            if now >= self.next_status {
                self.next_status = now + STATUS_INTERVAL;
                self.poll_status();
                if !self.backend.is_open() {
                    continue;
                }
            }
            if now - last_presence >= PRESENCE_INTERVAL {
                last_presence = now;
                let path = self.shared.snapshot().device.path;
                let found = self.backend.enumerate();
                self.store_available(&found);
                let present = found.iter().any(|d| self.backend.same_device(&d.path, &path));
                if !present {
                    self.disconnect("camera unplugged", false);
                }
            }
        }

        self.shared.clear_gimbal_hold();
        if self.backend.is_open() {
            if !self.stop_gimbal_firmly() {
                log_warn!("Could not stop the gimbal before closing the camera.");
            }
            self.backend.close();
        }
        log_info!("Camera worker stopped.");
        self.backend.thread_end();
    }

    /// Stops the gimbal before the camera is closed, with up to three attempts.
    fn stop_gimbal_firmly(&mut self) -> bool {
        for _ in 0..3 {
            if self.stop_gimbal() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    /// After a bug made the thread panic: stop the gimbal if possible, close the
    /// camera and show it as disconnected, so nothing keeps moving unattended.
    fn recover_from_panic(&mut self) {
        log_error!("The camera thread stopped unexpectedly. Restart the app to reconnect.");
        self.shared.clear_gimbal_hold();
        let stopped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut stopped = true;
            if self.backend.is_open() {
                // Without the extension unit nothing could have started a movement.
                self.gimbal.moving |= self.backend.has_xu();
                stopped = self.stop_gimbal_firmly();
                self.backend.close();
            }
            self.backend.thread_end();
            stopped
        }));
        if !matches!(stopped, Ok(true)) {
            log_error!("Could not stop the gimbal after the camera thread failed. Unplug the camera.");
        }
        self.shared.running.store(false, Ordering::SeqCst);
        self.shared.update_state(|s| s.connected = false);
    }

    fn effective_variant(&self) -> Variant {
        match VariantSetting::from_index(self.shared.variant_setting.load(Ordering::Relaxed)) {
            VariantSetting::Tiny2 => Variant::Tiny2,
            VariantSetting::Lite => Variant::Lite,
            VariantSetting::Auto => {
                if self.shared.snapshot().device.model == Model::Tiny2Lite {
                    Variant::Lite
                } else {
                    Variant::Tiny2
                }
            }
        }
    }

    fn store_available(&self, found: &[DeviceInfo]) {
        self.shared.update_state_if(|s| s.available != found, |s| s.available = found.to_vec());
    }

    fn try_connect(&mut self) {
        let found = self.backend.enumerate();
        self.store_available(&found);
        if found.is_empty() {
            self.failed_open = None;
            return;
        }
        let preferred = lock(&self.shared.preference).0.clone();
        let pick = found
            .iter()
            .find(|d| !preferred.is_empty() && self.backend.same_device(&d.path, &preferred))
            .unwrap_or(&found[0])
            .clone();

        // A camera that can't be opened (no permission, say) is retried every scan;
        // log the attempt once, not every 2 seconds, until something changes.
        let repeat = self.failed_open.as_deref() == Some(pick.path.as_str());
        let opened = logx::muted(repeat, || {
            log_info!("Connecting to {} (VID {:04X}, PID {:04X})...", pick.name, pick.vid, pick.pid);
            if pick.model == Model::Unknown {
                log_warn!("This OBSBOT model is untested. Controls may not work.");
            }
            self.backend.open(&pick)
        });
        if !opened {
            if !repeat {
                log_info!("Will keep trying to connect every few seconds.");
            }
            self.failed_open = Some(pick.path.clone());
            return;
        }
        self.failed_open = None;
        if repeat {
            // The attempt that worked was muted: log what a bug report needs.
            log_info!("Connecting to {} (VID {:04X}, PID {:04X})...", pick.name, pick.vid, pick.pid);
            if pick.model == Model::Unknown {
                log_warn!("This OBSBOT model is untested. Controls may not work.");
            }
            if self.backend.has_xu() {
                let place = if cfg!(windows) { "KS node" } else { "UVC unit" };
                log_info!("Found the OBSBOT extension unit on {place} {}.", self.backend.xu_location());
            } else {
                log_warn!("OBSBOT extension unit not found: AI tracking, HDR, FOV and sleep controls are unavailable.");
            }
        }
        self.shared.clear_gimbal_hold();
        self.gimbal.moving = false;
        self.dev_motion = false;
        self.last_failed_stop = None;

        let xu = self.backend.has_xu();
        let xu_location = self.backend.xu_location();
        let device = pick.clone();
        self.shared.update_state(|s| {
            s.connected = true;
            s.device = device;
            s.xu = xu;
            s.xu_location = xu_location;
        });
        let variant = self.effective_variant();
        self.shared.update_state(|s| s.variant = variant);
        self.query_all_uvc();

        let af = self.shared.anti_flicker.load(Ordering::Relaxed);
        if (0..=POWER_LINE_60HZ).contains(&af) {
            let info = self.shared.uvc(UvcCtl::PowerLine);
            if info.supported && info.value != af {
                match self.backend.set_uvc(UvcCtl::PowerLine, af, false) {
                    Ok(()) => {
                        let name = match af {
                            POWER_LINE_50HZ => "50 Hz",
                            POWER_LINE_60HZ => "60 Hz",
                            _ => "off",
                        };
                        log_info!("Applied anti-flicker setting ({name}).");
                        self.shared.update_state(|s| s.uvc[UvcCtl::PowerLine.index()].value = af);
                    }
                    Err(e) => log_warn!("Could not apply anti-flicker setting: {e}"),
                }
            }
        }
        self.failed_polls = (self.read_status() == Some(true)).then_some(0);
        self.next_status = Instant::now() + STATUS_INTERVAL;
        log_info!("Connected.");
    }

    /// Closes the camera. With `require_stop`, only if the gimbal is known to have stopped.
    fn disconnect(&mut self, reason: &str, require_stop: bool) -> bool {
        self.shared.clear_gimbal_hold();
        if require_stop {
            if !self.stop_gimbal() {
                return false;
            }
        } else {
            self.stop_gimbal();
        }
        self.backend.close();
        if self.may_be_moving() {
            log_warn!("Gimbal stop failed; the device is no longer available.");
        }
        log_warn!("Disconnected ({reason}).");
        self.gimbal.moving = false;
        self.dev_motion = false;
        self.shared.update_state(|s| {
            s.connected = false;
            s.xu = false;
            s.uvc = [UvcInfo::default(); UvcCtl::COUNT];
            s.status = Status::default();
            s.raw_status = [0; XU_LENGTH];
        });
        true
    }

    fn query_all_uvc(&mut self) {
        let mut infos = [UvcInfo::default(); UvcCtl::COUNT];
        for c in UvcCtl::ALL {
            if let Some(info) = self.backend.query_uvc(c) {
                infos[c.index()] = info;
            }
            // Each query is a USB transfer or more: don't keep a stop waiting for all of them.
            self.service_gimbal();
        }
        self.shared.update_state(|s| s.uvc = infos);
    }

    /// The regular poll: status, pan, tilt and zoom. Disconnects a camera that has
    /// stopped answering (a quick unplug and replug leaves a dead handle behind).
    fn poll_status(&mut self) {
        let status = self.read_status();
        let mut attempted = status.is_some();
        let mut answered = status == Some(true);
        for c in [UvcCtl::Pan, UvcCtl::Tilt, UvcCtl::Zoom] {
            if !self.shared.uvc(c).supported {
                continue;
            }
            attempted = true;
            if let Some((v, _)) = self.backend.get_uvc(c) {
                answered = true;
                self.shared.update_state_if(|s| s.uvc(c).value != v, |s| s.uvc[c.index()].value = v);
            }
        }
        if answered {
            self.failed_polls = Some(0);
        } else if attempted {
            self.failed_polls = self.failed_polls.map(|n| n + 1);
            if self.failed_polls.is_some_and(|n| n >= MAX_FAILED_POLLS) {
                self.disconnect("camera stopped responding", false);
            }
        }
    }

    /// Reads the status block. Returns whether that worked, or None without an extension unit.
    fn read_status(&mut self) -> Option<bool> {
        if !self.backend.has_xu() {
            return None;
        }
        let Ok(raw) = self.backend.xu_get(protocol::SELECTOR_SIMPLE) else { return Some(false) };
        let status = protocol::parse_status(&raw);
        self.shared.update_state_if(
            |s| s.raw_status != raw || s.status != status,
            |s| {
                s.raw_status = raw;
                s.status = status;
            },
        );
        Some(true)
    }

    /// Waits on the worker thread without starving the gimbal dead-man stop.
    fn pause(&mut self, length: Duration) {
        let until = Instant::now() + length;
        while self.shared.running() && !self.shared.switching() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
            if self.backend.is_open() {
                self.service_gimbal();
            }
        }
    }

    // ---- Extension-unit helpers ------------------------------------------------------

    fn send_simple(&mut self, what: &str, buf: &XuBuffer) -> bool {
        match self.backend.xu_set(protocol::SELECTOR_SIMPLE, buf) {
            Ok(()) => {
                log_info!("{what}: sent.");
                true
            }
            Err(e) => {
                log_error!("{what} failed: {e}");
                false
            }
        }
    }

    /// Sends a framed command. With `wait_for_reply`, first stops any gimbal movement,
    /// then polls the reply mailbox; returns the reply, or None on failure or no reply.
    /// Without it, returns an empty reply once the command was sent.
    fn send_framed(
        &mut self,
        what: &str,
        receiver: Receiver,
        command: u16,
        payload: &[u8],
        wait_for_reply: bool,
    ) -> Option<FrameReply> {
        if payload.len() > protocol::MAX_PAYLOAD {
            log_warn!("{what} rejected: payload is too large.");
            return None;
        }
        if wait_for_reply {
            self.shared.clear_gimbal_hold();
            if !self.shared.running() || !self.stop_gimbal() {
                return None;
            }
        }
        let seq = self.seq;
        self.seq = self.seq.wrapping_add(1);
        if self.seq == 0 {
            self.seq = 1;
        }
        let frame = protocol::build_frame(seq, receiver, command, payload);
        // Hold-to-move never waits for a reply, so a move that does is the Developer tab's.
        let dev_move = wait_for_reply && command == protocol::cmd::GIMBAL_SPEED && payload.iter().any(|&b| b != 0);
        if let Err(e) = self.backend.xu_set(protocol::SELECTOR_FRAMED, &frame) {
            log_error!("{what} failed: {e}");
            if dev_move {
                self.stop_after_failed_send();
            }
            return None;
        }
        self.dev_motion |= dev_move;
        if !wait_for_reply {
            return Some(FrameReply::default());
        }
        for _ in 0..REPLY_POLLS {
            {
                let queue = lock(&self.shared.queue);
                let _ = self.shared.queue_cv.wait_timeout_while(queue, REPLY_POLL_INTERVAL, |_| {
                    self.shared.running() && !self.shared.switching()
                });
            }
            if !self.shared.running() || self.shared.switching() {
                return None;
            }
            let Ok(raw) = self.backend.xu_get(protocol::SELECTOR_FRAMED) else { continue };
            if let Some(reply) = protocol::parse_frame(&raw) {
                if reply.seq == seq && reply.command == command {
                    log_info!("{what}: camera acknowledged.");
                    return Some(reply);
                }
            }
        }
        log_warn!("{what}: no reply from the camera.");
        None
    }

    // ---- Hold-to-move --------------------------------------------------------------------

    fn service_gimbal(&mut self) {
        let (pitch, yaw, refreshed) = {
            let g = lock(&self.shared.gimbal);
            (g.pitch, g.yaw, g.refreshed)
        };
        let now = Instant::now();
        let fresh = refreshed.is_some_and(|t| now - t < GIMBAL_DEAD_MAN);
        let want = !self.shared.switching() && (pitch != 0.0 || yaw != 0.0) && fresh;
        if want {
            self.last_failed_stop = None;
            // Every send waits out the resend interval, failed ones too, so a camera that
            // refuses the command doesn't fill the log many times a second.
            if self.last_gimbal_send.is_none_or(|t| now - t >= GIMBAL_RESEND) {
                self.last_gimbal_send = Some(now);
                let payload = protocol::gimbal_speed_payload(pitch, yaw);
                let sent = self
                    .send_framed("Gimbal move", Receiver::Ai, protocol::cmd::GIMBAL_SPEED, &payload, false)
                    .is_some();
                if sent && !self.gimbal.moving {
                    log_info!("Gimbal moving (pitch {pitch:.0}\u{00B0}/s, yaw {yaw:.0}\u{00B0}/s).");
                }
                if sent {
                    self.gimbal.moving = true;
                } else {
                    self.stop_after_failed_send();
                }
            }
        } else {
            // A new press sends straight away.
            self.last_gimbal_send = None;
            // The first stop is immediate; failed ones wait out the resend interval.
            if self.gimbal.moving && self.last_failed_stop.is_none_or(|t| now - t >= GIMBAL_RESEND) {
                self.stop_gimbal();
            }
        }
    }

    /// Whether the gimbal may be moving because of us (hold-to-move or the Developer tab).
    fn may_be_moving(&self) -> bool {
        self.gimbal.moving || self.dev_motion
    }

    fn stop_gimbal(&mut self) -> bool {
        let mut motion = GimbalMotion { moving: self.may_be_moving() };
        if !motion.moving {
            return true;
        }
        // Log only the first failure in a row.
        let repeat = self.last_failed_stop.is_some();
        if !logx::muted(repeat, || motion.stop(|| self.send_gimbal_stop())) {
            self.last_failed_stop = Some(Instant::now());
            return false;
        }
        self.gimbal.moving = false;
        self.dev_motion = false;
        self.last_failed_stop = None;
        // Presets are saved from the snapshot, so read the new position soon.
        self.next_status = Instant::now() + POLL_AFTER_STOP;
        log_info!("Gimbal stopped.");
        true
    }

    /// A move that reported an error may still have reached the camera, so send one stop
    /// to be safe. It isn't tracked as moving: a camera that refuses everything would
    /// then never count as stopped.
    fn stop_after_failed_send(&mut self) {
        if !self.may_be_moving() {
            logx::muted(true, || self.send_gimbal_stop());
        }
    }

    fn send_gimbal_stop(&mut self) -> bool {
        self.send_framed("Gimbal stop", Receiver::Ai, protocol::cmd::GIMBAL_SPEED, &[0u8; 12], false).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::camera::demo::DemoCamera;
    use crate::protocol::cmd::GIMBAL_SPEED;

    /// What a FakeCamera was asked to do, and how it should behave.
    #[derive(Default)]
    struct FakeState {
        fail_start: AtomicBool,
        fail_sends: AtomicBool,
        fail_reads: AtomicBool,
        /// Gimbal speed commands received, failed ones too: true for a move, false for a stop.
        speeds: Mutex<Vec<bool>>,
    }

    impl FakeState {
        fn take_speeds(&self) -> Vec<bool> {
            std::mem::take(&mut *lock(&self.speeds))
        }
    }

    /// The demo camera with failures on request.
    struct FakeCamera {
        demo: DemoCamera,
        state: Arc<FakeState>,
    }

    impl CameraBackend for FakeCamera {
        fn thread_start(&mut self) -> Result<(), String> {
            if self.state.fail_start.load(Ordering::Relaxed) {
                return Err("refused".into());
            }
            Ok(())
        }
        fn enumerate(&mut self) -> Vec<DeviceInfo> {
            self.demo.enumerate()
        }
        fn open(&mut self, info: &DeviceInfo) -> bool {
            self.demo.open(info)
        }
        fn close(&mut self) {
            self.demo.close();
        }
        fn is_open(&self) -> bool {
            self.demo.is_open()
        }
        fn has_xu(&self) -> bool {
            self.demo.has_xu()
        }
        fn xu_location(&self) -> u32 {
            self.demo.xu_location()
        }
        fn query_uvc(&mut self, control: UvcCtl) -> Option<UvcInfo> {
            self.demo.query_uvc(control)
        }
        fn get_uvc(&mut self, control: UvcCtl) -> Option<(i32, bool)> {
            if self.state.fail_reads.load(Ordering::Relaxed) {
                return None;
            }
            self.demo.get_uvc(control)
        }
        fn set_uvc(&mut self, control: UvcCtl, value: i32, auto: bool) -> Result<(), String> {
            self.demo.set_uvc(control, value, auto)
        }
        fn xu_set(&mut self, selector: u8, data: &XuBuffer) -> Result<(), String> {
            if let Some(frame) = protocol::parse_frame(data).filter(|f| f.command == GIMBAL_SPEED) {
                lock(&self.state.speeds).push(frame.payload.iter().any(|&b| b != 0));
            }
            if self.state.fail_sends.load(Ordering::Relaxed) {
                return Err("refused".into());
            }
            self.demo.xu_set(selector, data)
        }
        fn xu_get(&mut self, selector: u8) -> Result<XuBuffer, String> {
            if self.state.fail_reads.load(Ordering::Relaxed) {
                return Err("no answer".into());
            }
            self.demo.xu_get(selector)
        }
    }

    /// A worker without its thread, connected to a FakeCamera, so tests can step through it.
    fn connected_fake() -> (CameraWorker, Inner, Arc<FakeState>) {
        let worker = CameraWorker::new();
        let state = Arc::new(FakeState::default());
        let fake = FakeCamera { demo: DemoCamera::new(), state: state.clone() };
        let mut inner = Inner::new(worker.shared.clone(), Box::new(fake));
        inner.try_connect();
        assert!(worker.snapshot().connected);
        // As if started, so waited commands don't give up.
        worker.shared.running.store(true, Ordering::SeqCst);
        (worker, inner, state)
    }

    fn run_queued(inner: &mut Inner) {
        let tasks = std::mem::take(&mut *lock(&inner.shared.queue));
        for (_, task) in tasks {
            task(inner);
        }
    }

    fn wait_until(worker: &CameraWorker, mut done: impl FnMut(&CameraState) -> bool) -> CameraState {
        let start = Instant::now();
        loop {
            let s = worker.snapshot();
            if done(&s) || start.elapsed() > Duration::from_secs(5) {
                return s;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn connects_to_the_demo_camera_and_applies_commands() {
        let mut worker = CameraWorker::new();
        worker.set_anti_flicker_on_connect(POWER_LINE_60HZ);
        worker.start(Box::new(|| Box::new(DemoCamera::new())));
        let s = wait_until(&worker, |s| s.connected && s.status.valid);
        assert!(s.connected && s.xu);
        assert_eq!(s.variant, Variant::Lite);
        assert_eq!(s.uvc(UvcCtl::PowerLine).value, POWER_LINE_60HZ);

        worker.set_ai_mode(AiMode::Group);
        worker.set_hdr(true);
        worker.set_uvc(UvcCtl::Brightness, 500, false);
        worker.refresh_all();
        let s = wait_until(&worker, |s| s.status.hdr && s.status.ai_mode == Some(AiMode::Group));
        assert_eq!(s.status.ai_mode, Some(AiMode::Group));
        assert_eq!(s.uvc(UvcCtl::Brightness).value, 100, "clamped to the range");

        worker.set_sleep(true);
        let s = wait_until(&worker, |s| s.status.asleep);
        assert!(s.status.asleep);
        worker.stop();
    }

    #[test]
    fn framed_commands_wait_for_the_reply() {
        let mut worker = CameraWorker::new();
        worker.start(Box::new(|| Box::new(DemoCamera::new())));
        wait_until(&worker, |s| s.connected);
        worker.dev_framed(Receiver::Ai, protocol::cmd::TRACKING_SPEED, vec![2]);
        let s = wait_until(&worker, |s| !s.dev_output.is_empty());
        assert!(s.dev_output.contains("reply flags"), "{}", s.dev_output);
        worker.stop();
    }

    #[test]
    fn a_replaced_command_goes_to_the_back_of_the_queue() {
        let worker = CameraWorker::new();
        for key in ["pan", "goto", "", "pan", ""] {
            worker.post(key, |_| {});
        }
        let keys: Vec<String> = lock(&worker.shared.queue).iter().map(|(k, _)| k.clone()).collect();
        assert_eq!(keys, ["goto", "", "pan", ""]);
    }

    #[test]
    fn only_a_changed_hold_wakes_the_worker() {
        let worker = CameraWorker::new();
        let woken = || worker.shared.wake.swap(false, Ordering::Relaxed);
        worker.hold_gimbal_velocity(0.0, 30.0);
        assert!(woken());
        worker.hold_gimbal_velocity(0.0, 30.0);
        assert!(!woken(), "a plain refresh");
        worker.hold_gimbal_velocity(30.0, 0.0);
        assert!(woken());
        worker.release_gimbal();
        assert!(woken());
        worker.hold_gimbal_velocity(30.0, 0.0);
        assert!(woken(), "a new hold at the same speed");
    }

    #[test]
    fn failed_stops_are_spaced_out() {
        let (worker, mut inner, state) = connected_fake();
        worker.hold_gimbal_velocity(0.0, 30.0);
        inner.service_gimbal();
        assert!(inner.gimbal.moving);
        assert_eq!(state.take_speeds(), [true]);

        state.fail_sends.store(true, Ordering::Relaxed);
        worker.release_gimbal();
        inner.service_gimbal();
        assert_eq!(state.take_speeds(), [false, false], "the first stop is immediate");
        // Far enough ahead that a slow test machine can't reach the retry.
        inner.last_failed_stop = Some(Instant::now() + Duration::from_secs(60));
        inner.service_gimbal();
        assert!(state.take_speeds().is_empty());
        assert!(inner.gimbal.moving);

        state.fail_sends.store(false, Ordering::Relaxed);
        inner.last_failed_stop = Some(Instant::now());
        std::thread::sleep(GIMBAL_RESEND);
        inner.service_gimbal();
        assert_eq!(state.take_speeds(), [false, false]);
        assert!(!inner.gimbal.moving && inner.last_failed_stop.is_none());
        assert!(inner.next_status <= Instant::now() + POLL_AFTER_STOP, "reads the position soon");
    }

    #[test]
    fn a_failed_move_is_followed_by_one_stop() {
        let (worker, mut inner, state) = connected_fake();
        state.fail_sends.store(true, Ordering::Relaxed);
        worker.hold_gimbal_velocity(0.0, 30.0);
        inner.service_gimbal();
        assert_eq!(state.take_speeds(), [true, false]);
        assert!(!inner.may_be_moving());
    }

    #[test]
    fn developer_movement_continues_until_a_stop_is_needed() {
        let (worker, mut inner, state) = connected_fake();
        worker.dev_framed(Receiver::Ai, GIMBAL_SPEED, protocol::gimbal_speed_payload(0.0, 10.0).to_vec());
        run_queued(&mut inner);
        inner.service_gimbal();
        assert_eq!(state.take_speeds(), [true]);
        assert!(inner.dev_motion);
        // The next waited command stops it first.
        worker.set_sport_tracking(true);
        run_queued(&mut inner);
        assert_eq!(state.take_speeds(), [false, false]);
        assert!(!inner.dev_motion);

        worker.dev_set_raw(protocol::SELECTOR_FRAMED, protocol::gimbal_speed_frame(1, 0.0, 10.0).to_vec());
        run_queued(&mut inner);
        assert!(inner.dev_motion);
        assert!(inner.disconnect("test", true));
        assert_eq!(state.take_speeds(), [true, false, false]);
    }

    #[test]
    fn a_camera_that_stops_answering_is_disconnected() {
        let (worker, mut inner, state) = connected_fake();
        // One that never answered isn't taken for a dead one.
        inner.failed_polls = None;
        state.fail_reads.store(true, Ordering::Relaxed);
        for _ in 0..5 {
            inner.poll_status();
        }
        assert!(worker.snapshot().connected);

        for failures in [2, 3] {
            state.fail_reads.store(false, Ordering::Relaxed);
            inner.poll_status();
            state.fail_reads.store(true, Ordering::Relaxed);
            for _ in 0..failures {
                inner.poll_status();
            }
            assert_eq!(worker.snapshot().connected, failures < 3);
        }
    }

    #[test]
    fn a_set_value_survives_a_late_refresh() {
        let (worker, mut inner, _) = connected_fake();
        let late_refresh = || worker.shared.update_state(|s| s.uvc[UvcCtl::Brightness.index()].value = 10);
        worker.set_uvc(UvcCtl::Brightness, 70, false);
        late_refresh();
        run_queued(&mut inner);
        assert_eq!(worker.uvc(UvcCtl::Brightness).value, 70);

        // An older command doesn't undo a newer one that is still queued.
        worker.set_uvc(UvcCtl::Brightness, 40, false);
        let older = std::mem::take(&mut *lock(&worker.shared.queue));
        worker.set_uvc(UvcCtl::Brightness, 60, false);
        for (_, task) in older {
            task(&mut inner);
        }
        assert_eq!(worker.uvc(UvcCtl::Brightness).value, 60);
    }

    #[test]
    fn a_failed_start_leaves_the_worker_stopped() {
        let (worker, mut inner, state) = connected_fake();
        state.fail_start.store(true, Ordering::Relaxed);
        inner.run();
        assert!(!worker.shared.running());
    }
}
