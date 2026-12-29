//! Emergency kill-switch (`sky-crash stop` sentinel file + `SIGINT`/`SIGUSR1` handlers
//! + instant Linux evdev physical mouse-move abort).

use crate::actuation::ydotool::ActuationError;
use anyhow::Result;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

pub fn default_sentinel_path() -> PathBuf {
    let dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".to_string());
    PathBuf::from(dir).join("skycrash.stop")
}

pub struct KillSwitch {
    triggered: AtomicBool,
    mouse_busy: AtomicBool,
    sentinel_path: PathBuf,
    notify: Notify,
    reason: Mutex<Option<String>>,
}

impl KillSwitch {
    pub fn new() -> Self {
        Self::with_sentinel_path(default_sentinel_path())
    }

    pub fn with_sentinel_path(sentinel_path: PathBuf) -> Self {
        Self {
            triggered: AtomicBool::new(false),
            mouse_busy: AtomicBool::new(false),
            sentinel_path,
            notify: Notify::new(),
            reason: Mutex::new(None),
        }
    }

    /// Mark whether Sky Crash is actively moving/clicking the mouse right now.
    /// Physical mouse-move abort only triggers while this is `true`.
    pub fn set_mouse_busy(&self, busy: bool) {
        self.mouse_busy.store(busy, Ordering::SeqCst);
    }

    pub fn is_mouse_busy(&self) -> bool {
        self.mouse_busy.load(Ordering::SeqCst)
    }

    pub fn trigger(&self) {
        self.triggered.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    pub fn trigger_with_reason(&self, reason: impl Into<String>) {
        if let Ok(mut guard) = self.reason.lock() {
            if guard.is_none() {
                *guard = Some(reason.into());
            }
        }
        self.triggered.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    pub fn reason(&self) -> Option<String> {
        self.reason.lock().ok().and_then(|g| g.clone())
    }

    pub fn is_triggered(&self) -> bool {
        if self.triggered.load(Ordering::SeqCst) {
            return true;
        }
        if self.sentinel_path.exists() {
            self.triggered.store(true, Ordering::SeqCst);
            self.notify.notify_waiters();
            return true;
        }
        false
    }

    /// Wait until this kill-switch is triggered (via `trigger`, `trigger_with_reason`,
    /// mouse movement, or the stop sentinel file). Zero lost wakeups.
    pub async fn notified(&self) {
        let fut = self.notify.notified();
        if self.is_triggered() {
            return;
        }
        fut.await;
    }

    pub fn check(&self) -> Result<(), ActuationError> {
        if self.is_triggered() {
            Err(ActuationError::AbortedByUser)
        } else {
            Ok(())
        }
    }

    pub fn install_signal_handlers(self: &Arc<Self>) {
        let ks1 = Arc::clone(self);
        tokio::spawn(async move {
            let _ = tokio::signal::ctrl_c().await;
            ks1.trigger();
        });
        #[cfg(unix)]
        {
            let ks2 = Arc::clone(self);
            tokio::spawn(async move {
                if let Ok(mut sig) =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::user_defined1())
                {
                    let _ = sig.recv().await;
                    ks2.trigger();
                }
            });
        }
    }

    pub fn trigger_stop_sentinel(path: Option<PathBuf>) -> Result<PathBuf> {
        let p = path.unwrap_or_else(default_sentinel_path);
        std::fs::write(&p, b"STOP\n")?;
        Ok(p)
    }

    pub fn clear_stop_sentinel(path: Option<PathBuf>) -> Result<()> {
        let p = path.unwrap_or_else(default_sentinel_path);
        if p.exists() {
            std::fs::remove_file(&p)?;
        }
        Ok(())
    }
}

impl Default for KillSwitch {
    fn default() -> Self {
        Self::new()
    }
}

/// Stops the evdev physical mouse-move watcher thread when dropped.
pub struct MouseWatcherGuard {
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for MouseWatcherGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Returns `false` for virtual devices such as `ydotoold` so programmatic cursor moves
/// never self-abort a running task.
pub fn is_physical_pointer_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    !(lower.contains("ydotool")
        || lower.contains("virtual")
        || lower.contains("uinput")
        || lower.contains("sky-crash"))
}

/// Parses a Linux sysfs input capability hex bitmask (e.g. `capabilities/rel`) and
/// checks whether bit 0 (`*_X`) or bit 1 (`*_Y`) is set.
pub fn capabilities_has_xy(raw: &str) -> bool {
    let Some(last) = raw.split_whitespace().last() else {
        return false;
    };
    u64::from_str_radix(last, 16)
        .map(|bits| (bits & 0x3) != 0)
        .unwrap_or(false)
}

fn name_looks_like_pointer(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("touchpad")
        || lower.contains("trackpad")
        || lower.contains("mouse")
        || lower.contains("pointer")
        || lower.contains("trackpoint")
        || lower.contains("glidepoint")
}

/// Stateful detector that triggers on real physical mouse/touchpad movement while
/// ignoring tiny single-tick desk jitter and slow drift.
#[derive(Debug)]
pub struct MovementDetector {
    rel_threshold: u64,
    abs_threshold: u64,
    decay_window: Duration,
    rel_accum: u64,
    abs_accum: u64,
    last_rel_at: Option<Instant>,
    last_abs_at: Option<Instant>,
    last_abs: HashMap<(usize, u16), i32>,
}

impl Default for MovementDetector {
    fn default() -> Self {
        Self::new(14, 24, Duration::from_millis(250))
    }
}

impl MovementDetector {
    pub fn new(rel_threshold: u64, abs_threshold: u64, decay_window: Duration) -> Self {
        Self {
            rel_threshold,
            abs_threshold,
            decay_window,
            rel_accum: 0,
            abs_accum: 0,
            last_rel_at: None,
            last_abs_at: None,
            last_abs: HashMap::new(),
        }
    }

    pub fn feed(&mut self, dev_idx: usize, ev_type: u16, code: u16, value: i32, now: Instant) -> bool {
        const EV_REL: u16 = 0x02;
        const EV_ABS: u16 = 0x03;
        const REL_X: u16 = 0x00;
        const REL_Y: u16 = 0x01;
        const ABS_X: u16 = 0x00;
        const ABS_Y: u16 = 0x01;
        const ABS_MT_POSITION_X: u16 = 0x35;
        const ABS_MT_POSITION_Y: u16 = 0x36;

        match ev_type {
            EV_REL if code == REL_X || code == REL_Y => {
                if let Some(prev_at) = self.last_rel_at {
                    if now.duration_since(prev_at) > self.decay_window {
                        self.rel_accum = 0;
                    }
                }
                self.last_rel_at = Some(now);
                self.rel_accum = self.rel_accum.saturating_add(value.unsigned_abs() as u64);
                self.rel_accum >= self.rel_threshold
            }
            EV_ABS
                if code == ABS_X
                    || code == ABS_Y
                    || code == ABS_MT_POSITION_X
                    || code == ABS_MT_POSITION_Y =>
            {
                if let Some(prev_at) = self.last_abs_at {
                    if now.duration_since(prev_at) > self.decay_window {
                        self.abs_accum = 0;
                        self.last_abs.clear();
                    }
                }
                self.last_abs_at = Some(now);
                let key = (dev_idx, code);
                if let Some(prev) = self.last_abs.insert(key, value) {
                    let delta = (value as i64 - prev as i64).unsigned_abs();
                    self.abs_accum = self.abs_accum.saturating_add(delta);
                    return self.abs_accum >= self.abs_threshold;
                }
                false
            }
            _ => false,
        }
    }
}

#[cfg(unix)]
fn discover_physical_pointer_devices() -> Vec<PathBuf> {
    let mut devices = Vec::new();
    let Ok(entries) = std::fs::read_dir("/sys/class/input") else {
        return devices;
    };
    for entry in entries.flatten() {
        let fname = entry.file_name();
        let fname_str = fname.to_string_lossy();
        if !fname_str.starts_with("event") {
            continue;
        }
        let sys_dev = entry.path().join("device");
        let name = std::fs::read_to_string(sys_dev.join("name"))
            .unwrap_or_default()
            .trim()
            .to_string();
        if !is_physical_pointer_name(&name) {
            continue;
        }
        let has_rel_xy = std::fs::read_to_string(sys_dev.join("capabilities/rel"))
            .map(|s| capabilities_has_xy(&s))
            .unwrap_or(false);
        let has_abs_xy = name_looks_like_pointer(&name)
            && std::fs::read_to_string(sys_dev.join("capabilities/abs"))
                .map(|s| capabilities_has_xy(&s))
                .unwrap_or(false);
        if has_rel_xy || has_abs_xy {
            let dev_path = Path::new("/dev/input").join(fname);
            if dev_path.exists() {
                devices.push(dev_path);
            }
        }
    }
    devices
}

/// Spawns a <1 ms Linux `/dev/input/event*` listener that ignores `ydotoold` virtual devices
/// and immediately triggers `ks` the instant the user moves a physical mouse or touchpad.
///
/// Also checks the stop sentinel every 15 ms so Stop / double-`Esc` wakes `ks.notified()`
/// immediately mid-flight even while an HTTP or OCR call is pending.
///
/// Returns `(guard, num_evdev_devices_opened)`.
#[cfg(unix)]
pub fn spawn_evdev_mouse_watcher(ks: Arc<KillSwitch>) -> (MouseWatcherGuard, usize) {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;

    let mut files: Vec<std::fs::File> = Vec::new();
    for path in discover_physical_pointer_devices() {
        if let Ok(file) = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&path)
        {
            // Drain any stale queued events so opening never false-triggers.
            let mut drain = [0u8; 256];
            loop {
                let n = unsafe {
                    libc::read(
                        file.as_raw_fd(),
                        drain.as_mut_ptr() as *mut libc::c_void,
                        drain.len(),
                    )
                };
                if n <= 0 {
                    break;
                }
            }
            files.push(file);
        }
    }

    let count = files.len();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);

    let handle = std::thread::Builder::new()
        .name("sky-crash-mouse-abort".to_string())
        .spawn(move || {
            let mut pollfds: Vec<libc::pollfd> = files
                .iter()
                .map(|f| libc::pollfd {
                    fd: f.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                })
                .collect();
            let mut detector = MovementDetector::default();
            let ev_size = std::mem::size_of::<libc::input_event>();
            let mut buf = vec![0u8; ev_size * 16];

            while !stop_bg.load(Ordering::SeqCst) {
                if ks.is_triggered() {
                    break;
                }
                if pollfds.is_empty() {
                    std::thread::sleep(Duration::from_millis(15));
                    continue;
                }
                let rc = unsafe {
                    libc::poll(pollfds.as_mut_ptr(), pollfds.len() as libc::nfds_t, 15)
                };
                if rc <= 0 {
                    continue;
                }
                let now = Instant::now();
                for (idx, pfd) in pollfds.iter_mut().enumerate() {
                    if (pfd.revents & libc::POLLIN) == 0 {
                        pfd.revents = 0;
                        continue;
                    }
                    pfd.revents = 0;
                    loop {
                        let n = unsafe {
                            libc::read(pfd.fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len())
                        };
                        if n < ev_size as isize {
                            break;
                        }
                        let mut offset = 0usize;
                        while offset + ev_size <= n as usize {
                            let ev: libc::input_event = unsafe {
                                std::ptr::read_unaligned(
                                    buf.as_ptr().add(offset) as *const libc::input_event
                                )
                            };
                            offset += ev_size;
                            if detector.feed(idx, ev.type_, ev.code, ev.value, now)
                                && ks.is_mouse_busy()
                            {
                                ks.trigger_with_reason("Stopped: mouse moved");
                                return;
                            }
                        }
                    }
                }
            }
        })
        .ok();

    (MouseWatcherGuard { stop, handle }, count)
}

#[cfg(not(unix))]
pub fn spawn_evdev_mouse_watcher(ks: Arc<KillSwitch>) -> (MouseWatcherGuard, usize) {
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let handle = std::thread::spawn(move || {
        while !stop_bg.load(Ordering::SeqCst) {
            if ks.is_triggered() {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
    });
    (MouseWatcherGuard { stop, handle: Some(handle) }, 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sentinel_triggers_and_clears() {
        let p = PathBuf::from(format!("/tmp/skycrash_test_{}.stop", uuid::Uuid::new_v4()));
        let ks = KillSwitch::with_sentinel_path(p.clone());
        assert!(!ks.is_triggered());
        KillSwitch::trigger_stop_sentinel(Some(p.clone())).unwrap();
        assert!(ks.is_triggered());
        assert!(ks.check().is_err());
        KillSwitch::clear_stop_sentinel(Some(p)).unwrap();
    }

    #[tokio::test]
    async fn trigger_with_reason_wakes_notified_immediately() {
        let p = PathBuf::from(format!("/tmp/skycrash_test_{}.stop", uuid::Uuid::new_v4()));
        let ks = Arc::new(KillSwitch::with_sentinel_path(p));
        let ks_bg = Arc::clone(&ks);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            ks_bg.trigger_with_reason("Stopped: mouse moved");
        });
        tokio::time::timeout(Duration::from_millis(250), ks.notified())
            .await
            .expect("notified should wake promptly");
        assert_eq!(ks.reason().as_deref(), Some("Stopped: mouse moved"));
    }

    #[test]
    fn filters_virtual_devices_and_parses_xy_caps() {
        assert!(!is_physical_pointer_name("ydotoold virtual device"));
        assert!(!is_physical_pointer_name("Wayland Virtual Pointer"));
        assert!(is_physical_pointer_name("Logitech USB Optical Mouse"));
        assert!(is_physical_pointer_name("MSFT0001:01 06CB:CE78 Touchpad"));

        assert!(capabilities_has_xy("143"));
        assert!(capabilities_has_xy("0 0 3"));
        assert!(!capabilities_has_xy("100"));
        assert!(!capabilities_has_xy("0"));
    }

    #[test]
    fn movement_detector_triggers_on_real_nudge_and_decays_jitter() {
        let t0 = Instant::now();
        let mut det = MovementDetector::new(10, 20, Duration::from_millis(200));

        // Tiny desk vibration ignored, then decays after 300ms
        assert!(!det.feed(0, 0x02, 0x00, 4, t0));
        assert!(!det.feed(0, 0x02, 0x00, 4, t0 + Duration::from_millis(300)));
        // Real nudge triggers immediately
        assert!(!det.feed(0, 0x02, 0x00, 5, t0 + Duration::from_millis(320)));
        assert!(det.feed(0, 0x02, 0x01, 5, t0 + Duration::from_millis(330)));

        // Absolute touchpad baseline then real delta
        assert!(!det.feed(1, 0x03, 0x35, 100, t0));
        assert!(!det.feed(1, 0x03, 0x35, 110, t0 + Duration::from_millis(10)));
        assert!(det.feed(1, 0x03, 0x35, 125, t0 + Duration::from_millis(20)));
    }
}
