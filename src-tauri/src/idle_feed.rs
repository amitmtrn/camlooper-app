//! Keeps the CamLooper virtual camera *listed* while the app runs (Linux).
//!
//! The v4l2loopback device is loaded with `exclusive_caps=1`, which browsers and Zoom need
//! before they will list it at all — and with that option the device only says it is a
//! camera (`V4L2_CAP_VIDEO_CAPTURE`) while some process is writing frames into it. Until now
//! that was only the case while a loop played or the phone was live: a Meet tab opened
//! before the loop was started found no "CamLooper Virtual Camera" and picked another
//! camera, or none.
//!
//! So while nothing else writes, this module does: one still frame (a soft slate), written
//! [`IDLE_FPS`] times a second from a thread of its own. The frame is rendered once; a tick
//! is a single `write()` of the same buffer — no ffmpeg, no encoding, no scaling.
//!
//! # One writer at a time
//!
//! v4l2loopback (0.13 and later; checked against 0.15.3) gives the output side of a device to
//! exactly one opener: while this module holds it, ffmpeg's `VIDIOC_S_FMT` on the same device
//! fails with `EBUSY`. So the device cannot simply be kept open here for the whole run.
//! Instead every pipeline that is about to write to the device takes a [`WriterLease`] first:
//!
//! * taking it closes this module's descriptor *before it returns* (synchronously, under the
//!   lock the writer thread writes under), so the pipeline's ffmpeg finds the device free;
//! * it is kept for as long as that ffmpeg lives, and dropping it lets the idle frame come
//!   back — within a few hundred milliseconds, as soon as ffmpeg has let go of the device.
//!
//! In between, for the moment it takes ffmpeg to start (and at its end, to exit), nobody
//! writes. That gap is the same one a loop → phone → loop switch always had, and an
//! application that has the camera open already rides it out: a reader keeps its stream
//! across a change of writer. What changes is only what a *new* reader sees during the gap.
//!
//! The format written is what the pipelines write (`rgb24` at the output resolution, see
//! [`crate::pipeline::build_outputs`]), so a reader that opened the camera on the idle frame
//! sees the same format when the loop takes over. If a reader already pinned another format,
//! the driver answers `VIDIOC_S_FMT` with that one and the idle frame is rendered to match.
//!
//! Windows and macOS need none of this (softcam is listed while it is registered, the Camera
//! Extension has its own placeholder): there [`writer_lease`] returns `None` and nothing runs.
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use once_cell::sync::OnceCell;

use crate::pipeline::CameraSink;

/// How often the idle frame is written. A reader needs frames to keep arriving (Chromium
/// gives up on a camera after ten 1 s polls without one), and a new reader should get its
/// first frame quickly; beyond that there is nothing to show.
pub const IDLE_FPS: u32 = 5;
const IDLE_INTERVAL: Duration = Duration::from_millis(1000 / IDLE_FPS as u64);
/// The device is looked for, and a busy one is tried again, this often…
const RETRY: Duration = Duration::from_secs(2);
/// …but right after a pipeline has let go of it, this often: its ffmpeg is exiting.
const RETRY_AFTER_LEASE: Duration = Duration::from_millis(150);
const AFTER_LEASE_WINDOW: Duration = Duration::from_secs(3);

/// What the device takes, as its driver answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameFormat {
    pub width: u32,
    pub height: u32,
    /// Packed 24-bit RGB (`RGB3`), what the pipelines write. Anything else is a format a
    /// reader pinned; it gets a blank frame of the right size.
    pub rgb24: bool,
    /// Bytes per frame.
    pub size: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub enum OpenError {
    /// No CamLooper loopback device (the module is not loaded): look again later.
    Missing,
    /// Something else writes to it (a pipeline that is still exiting, another program).
    Busy,
    Other(String),
}

/// An open device that takes frames. Dropping it closes the device.
pub trait IdleDevice: Send {
    fn format(&self) -> FrameFormat;
    fn write_frame(&mut self, frame: &[u8]) -> std::io::Result<()>;
}

/// Opens the device for writing at (about) `width`×`height`.
pub trait IdleOpener: Send + 'static {
    fn open(&mut self, width: u32, height: u32) -> Result<Box<dyn IdleDevice>, OpenError>;
}

/// The idle picture: a soft slate, a little lighter at the top. Dark enough not to light up
/// a meeting tile, not black (a black tile reads as "camera broken").
pub fn slate_frame(format: &FrameFormat) -> Vec<u8> {
    if !format.rgb24 {
        return vec![0; format.size];
    }
    let (w, h) = (format.width as usize, format.height as usize);
    let mut frame = vec![0u8; format.size.max(w * h * 3)];
    const TOP: [f32; 3] = [44.0, 52.0, 64.0];
    const BOTTOM: [f32; 3] = [26.0, 31.0, 39.0];
    for y in 0..h {
        let t = if h > 1 { y as f32 / (h - 1) as f32 } else { 0.0 };
        let px = [0, 1, 2].map(|c| (TOP[c] + (BOTTOM[c] - TOP[c]) * t).round() as u8);
        for chunk in frame[y * w * 3..(y + 1) * w * 3].chunks_exact_mut(3) {
            chunk.copy_from_slice(&px);
        }
    }
    frame.truncate(format.size.max(w * h * 3));
    frame
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct IdleStats {
    /// Idle frames written since the start.
    pub frames: u64,
    /// Times the device was opened.
    pub opens: u64,
    /// Pipelines that hold the device right now.
    pub leases: usize,
    /// Whether the idle feed has the device open.
    pub open: bool,
}

struct State {
    leases: usize,
    device: Option<Box<dyn IdleDevice>>,
    /// The resolution `device` was asked for (not necessarily what it answered).
    asked: (u32, u32),
    frame: Vec<u8>,
    next_open: Instant,
    last_lease_end: Option<Instant>,
    frames: u64,
    opens: u64,
    stop: bool,
}

struct Shared {
    state: Mutex<State>,
    wake: Condvar,
}

impl Shared {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The idle feed: a writer thread and the leases that silence it.
#[derive(Clone)]
pub struct IdleFeed {
    shared: Arc<Shared>,
}

impl IdleFeed {
    /// Start the writer thread. `resolution` is asked before every open: what the pipelines
    /// would write right now.
    pub fn spawn(mut opener: Box<dyn IdleOpener>, resolution: impl Fn() -> (u32, u32) + Send + 'static) -> IdleFeed {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                leases: 0,
                device: None,
                asked: (0, 0),
                frame: Vec::new(),
                next_open: Instant::now(),
                last_lease_end: None,
                frames: 0,
                opens: 0,
                stop: false,
            }),
            wake: Condvar::new(),
        });
        let thread_shared = shared.clone();
        let spawned = std::thread::Builder::new().name("camlooper-idle-feed".into()).spawn(move || {
            let shared = thread_shared;
            let mut st = shared.lock();
            while !st.stop {
                if st.leases == 0 {
                    tick(&mut st, opener.as_mut(), resolution());
                }
                st = shared.wake.wait_timeout(st, IDLE_INTERVAL).unwrap_or_else(|e| e.into_inner()).0;
            }
            st.device = None;
        });
        if let Err(e) = spawned {
            eprintln!("idle camera feed: could not start ({e}); the camera is listed only while something plays");
        }
        IdleFeed { shared }
    }

    /// Silence the idle feed for a pipeline that is about to write to the device. When this
    /// returns the idle feed has closed the device.
    pub fn lease(&self) -> WriterLease {
        let mut st = self.shared.lock();
        st.leases += 1;
        if st.device.take().is_some() {
            log::debug!("idle camera feed: yielding the device to a pipeline");
        }
        WriterLease { shared: self.shared.clone() }
    }

    pub fn stats(&self) -> IdleStats {
        let st = self.shared.lock();
        IdleStats { frames: st.frames, opens: st.opens, leases: st.leases, open: st.device.is_some() }
    }

    /// Stop writing and close the device (the app is exiting, or a test is done).
    pub fn stop(&self) {
        let mut st = self.shared.lock();
        st.stop = true;
        st.device = None;
        self.shared.wake.notify_all();
    }
}

/// One turn of the writer thread with nobody else on the device: open it if need be, write
/// the frame.
fn tick(st: &mut State, opener: &mut dyn IdleOpener, want: (u32, u32)) {
    let now = Instant::now();
    // The output resolution changed (Advanced → Resolution): the next pipeline will write
    // the new size, so the idle frame does too.
    if st.device.is_some() && st.asked != want {
        st.device = None;
        st.next_open = now;
    }
    if st.device.is_none() {
        if now < st.next_open {
            return;
        }
        match opener.open(want.0, want.1) {
            Ok(device) => {
                let format = device.format();
                eprintln!(
                    "idle camera feed: holding the virtual camera open ({}x{}{}, {IDLE_FPS} fps)",
                    format.width,
                    format.height,
                    if format.rgb24 { "" } else { ", a reader's format" }
                );
                st.frame = slate_frame(&format);
                st.device = Some(device);
                st.asked = want;
                st.opens += 1;
            }
            Err(e) => {
                let soon = st.last_lease_end.is_some_and(|t| now.saturating_duration_since(t) < AFTER_LEASE_WINDOW);
                st.next_open = now + if soon { RETRY_AFTER_LEASE } else { RETRY };
                if let OpenError::Other(why) = e {
                    log::debug!("idle camera feed: {why}");
                }
                return;
            }
        }
    }
    let State { device, frame, .. } = st;
    let Some(dev) = device.as_mut() else { return };
    match dev.write_frame(frame) {
        Ok(()) => st.frames += 1,
        Err(e) => {
            // The device went away under us (module unloaded) or refuses the frame: start over.
            log::debug!("idle camera feed: write failed ({e}); reopening");
            st.device = None;
            st.next_open = now + RETRY;
        }
    }
}

/// Held by a pipeline for as long as its ffmpeg may write to the device.
pub struct WriterLease {
    shared: Arc<Shared>,
}

impl Drop for WriterLease {
    fn drop(&mut self) {
        let mut st = self.shared.lock();
        st.leases = st.leases.saturating_sub(1);
        if st.leases == 0 {
            let now = Instant::now();
            st.last_lease_end = Some(now);
            st.next_open = now;
            self.shared.wake.notify_all();
        }
    }
}

static FEED: OnceCell<IdleFeed> = OnceCell::new();

/// Take the device for a pipeline that writes to `sink`. `None` when there is nothing to
/// silence: the sink is not the device, or no idle feed runs (other platforms, the headless
/// tools, tests). Keep the lease next to the ffmpeg child, and drop it after the child.
pub fn writer_lease(sink: &CameraSink) -> Option<WriterLease> {
    match sink {
        CameraSink::V4l2 { .. } => FEED.get().map(IdleFeed::lease),
        _ => None,
    }
}

/// What the app's idle feed is doing, if it runs.
pub fn stats() -> Option<IdleStats> {
    FEED.get().map(IdleFeed::stats)
}

/// Start the app's idle feed on the CamLooper loopback device. Never prompts and never
/// loads the kernel module: until the device exists (the first "Start camera" loads it)
/// this only looks for it every couple of seconds.
///
/// `CAMLOOPER_NO_IDLE_FEED=1` turns it off (a second build running next to the installed
/// app, CI).
#[cfg(target_os = "linux")]
pub fn start() {
    if std::env::var_os("CAMLOOPER_NO_IDLE_FEED").is_some_and(|v| !v.is_empty() && v != "0") {
        eprintln!("idle camera feed: off (CAMLOOPER_NO_IDLE_FEED)");
        return;
    }
    FEED.get_or_init(|| IdleFeed::spawn(Box::new(linux::Loopback), crate::virtual_camera::output_resolution));
}

/// The app is exiting: close the device so it stops being listed at once.
pub fn stop() {
    if let Some(feed) = FEED.get() {
        feed.stop();
    }
}

#[cfg(target_os = "linux")]
pub mod linux {
    //! The real device: the v4l2loopback node that carries the CamLooper card label.
    use super::{FrameFormat, IdleDevice, IdleOpener, OpenError};
    use std::path::{Path, PathBuf};
    use v4l::video::Output;
    use v4l::{Device, Format, FourCC};

    const RGB24: [u8; 4] = *b"RGB3";

    /// `/dev/videoN` of the loopback device labelled `label`, read from sysfs: no device is
    /// opened to find it (this runs every few seconds while the module is not loaded), and
    /// only *our* device ever matches — never another program's loopback.
    pub fn find_device_in(sys: &Path, label: &str) -> Option<PathBuf> {
        let mut found: Vec<(u32, PathBuf)> = std::fs::read_dir(sys)
            .ok()?
            .filter_map(|entry| {
                let name = entry.ok()?.file_name().into_string().ok()?;
                let index: u32 = name.strip_prefix("video")?.parse().ok()?;
                let card = std::fs::read_to_string(sys.join(&name).join("name")).ok()?;
                (card.trim() == label).then(|| (index, PathBuf::from(format!("/dev/{name}"))))
            })
            .collect();
        found.sort();
        found.into_iter().next().map(|(_, path)| path)
    }

    pub struct Loopback;

    impl IdleOpener for Loopback {
        fn open(&mut self, width: u32, height: u32) -> Result<Box<dyn IdleDevice>, OpenError> {
            // Only virtual devices: a real camera that happens to carry the name is not it.
            let path = find_device_in(Path::new("/sys/devices/virtual/video4linux"), crate::virtual_camera::CARD_LABEL)
                .ok_or(OpenError::Missing)?;
            let device = Device::with_path(&path).map_err(|e| OpenError::Other(format!("cannot open {}: {e}", path.display())))?;
            let asked = Format::new(width, height, FourCC::new(&RGB24));
            let got = device.set_format(&asked).map_err(|e| match e.raw_os_error() {
                Some(libc::EBUSY) => OpenError::Busy,
                _ => OpenError::Other(format!("{} refused the format: {e}", path.display())),
            })?;
            let rgb24 = got.fourcc.repr == RGB24;
            let size = if rgb24 { got.width as usize * got.height as usize * 3 } else { got.size as usize };
            if size == 0 {
                return Err(OpenError::Other(format!("{} reports an empty frame", path.display())));
            }
            Ok(Box::new(Open { device, format: FrameFormat { width: got.width, height: got.height, rgb24, size } }))
        }
    }

    struct Open {
        device: Device,
        format: FrameFormat,
    }

    impl IdleDevice for Open {
        fn format(&self) -> FrameFormat {
            self.format
        }

        fn write_frame(&mut self, frame: &[u8]) -> std::io::Result<()> {
            // One write is one frame: the driver takes the buffer whole.
            // SAFETY: `frame` is a live slice for the length given; the descriptor is owned
            // by `self.device` and open for as long as `self` is.
            let n = unsafe { libc::write(self.device.handle().fd(), frame.as_ptr().cast(), frame.len()) };
            if n < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn the_device_is_found_by_its_card_label_without_opening_anything() {
            let dir = tempfile::tempdir().unwrap();
            let node = |name: &str, card: &str| {
                std::fs::create_dir_all(dir.path().join(name)).unwrap();
                std::fs::write(dir.path().join(name).join("name"), format!("{card}\n")).unwrap();
            };
            node("video7", "OBS Virtual Camera");
            assert_eq!(find_device_in(dir.path(), "CamLooper Virtual Camera"), None, "another program's loopback is never ours");
            node("video12", "CamLooper Virtual Camera");
            node("video3", "CamLooper Virtual Camera");
            node("v4l-subdev0", "CamLooper Virtual Camera");
            assert_eq!(find_device_in(dir.path(), "CamLooper Virtual Camera"), Some(PathBuf::from("/dev/video3")));
            assert_eq!(find_device_in(&dir.path().join("missing"), "CamLooper Virtual Camera"), None);
        }

        /// Read-only: the installed device is found, and nothing is opened or written.
        #[test]
        fn the_installed_device_is_found_when_the_module_is_loaded() {
            let sys = Path::new("/sys/devices/virtual/video4linux");
            if !Path::new("/sys/module/v4l2loopback").exists() {
                return;
            }
            if let Some(path) = find_device_in(sys, crate::virtual_camera::CARD_LABEL) {
                assert!(path.starts_with("/dev/"), "{path:?}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

    /// A device that only counts: what was opened, written and closed.
    #[derive(Default)]
    struct Probe {
        opens: AtomicUsize,
        closes: AtomicUsize,
        writes: AtomicU64,
        bytes: AtomicU64,
        /// A pipeline's ffmpeg holds the device: opening it is `EBUSY`.
        busy: AtomicBool,
        missing: AtomicBool,
        last_size: Mutex<(u32, u32)>,
    }

    struct FakeOpener(Arc<Probe>);
    struct FakeDevice(Arc<Probe>, FrameFormat);

    impl IdleOpener for FakeOpener {
        fn open(&mut self, width: u32, height: u32) -> Result<Box<dyn IdleDevice>, OpenError> {
            if self.0.missing.load(Ordering::SeqCst) {
                return Err(OpenError::Missing);
            }
            if self.0.busy.load(Ordering::SeqCst) {
                return Err(OpenError::Busy);
            }
            self.0.opens.fetch_add(1, Ordering::SeqCst);
            *self.0.last_size.lock().unwrap() = (width, height);
            let size = (width * height * 3) as usize;
            Ok(Box::new(FakeDevice(self.0.clone(), FrameFormat { width, height, rgb24: true, size })))
        }
    }

    impl IdleDevice for FakeDevice {
        fn format(&self) -> FrameFormat {
            self.1
        }
        fn write_frame(&mut self, frame: &[u8]) -> std::io::Result<()> {
            assert!(!self.0.busy.load(Ordering::SeqCst), "the idle feed wrote while a pipeline held the device");
            self.0.writes.fetch_add(1, Ordering::SeqCst);
            self.0.bytes.fetch_add(frame.len() as u64, Ordering::SeqCst);
            Ok(())
        }
    }

    impl Drop for FakeDevice {
        fn drop(&mut self) {
            self.0.closes.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn feed(probe: &Arc<Probe>) -> IdleFeed {
        IdleFeed::spawn(Box::new(FakeOpener(probe.clone())), || (64, 36))
    }

    fn wait_for(what: &str, cond: impl Fn() -> bool) {
        let until = Instant::now() + Duration::from_secs(5);
        while !cond() {
            assert!(Instant::now() < until, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn the_slate_is_a_soft_gradient_of_exactly_one_frame() {
        let f = FrameFormat { width: 1280, height: 720, rgb24: true, size: 1280 * 720 * 3 };
        let frame = slate_frame(&f);
        assert_eq!(frame.len(), 1280 * 720 * 3);
        let px = |x: usize, y: usize| -> [u8; 3] { frame[(y * 1280 + x) * 3..][..3].try_into().unwrap() };
        // Uniform along a row, darker towards the bottom, never black, never bright.
        assert_eq!(px(0, 100), px(1279, 100));
        assert!(px(0, 0)[0] > px(0, 719)[0]);
        assert!(frame.iter().all(|b| (20..=70).contains(b)), "a muted slate");
        // A format a reader pinned: a blank frame of the driver's size, not a crash.
        let other = FrameFormat { width: 640, height: 480, rgb24: false, size: 460_800 };
        assert_eq!(slate_frame(&other), vec![0u8; 460_800]);
    }

    #[test]
    fn it_writes_the_same_frame_a_few_times_a_second_and_no_faster() {
        let probe = Arc::new(Probe::default());
        let feed = feed(&probe);
        wait_for("the first frames", || probe.writes.load(Ordering::SeqCst) >= 2);
        let (t, n) = (Instant::now(), probe.writes.load(Ordering::SeqCst));
        std::thread::sleep(Duration::from_millis(1000));
        let rate = (probe.writes.load(Ordering::SeqCst) - n) as f64 / t.elapsed().as_secs_f64();
        assert!((2.0..=IDLE_FPS as f64 + 1.0).contains(&rate), "{rate} fps");
        // One open for all of them, every write a whole frame.
        assert_eq!(probe.opens.load(Ordering::SeqCst), 1);
        assert_eq!(probe.bytes.load(Ordering::SeqCst), probe.writes.load(Ordering::SeqCst) * 64 * 36 * 3);
        assert_eq!(*probe.last_size.lock().unwrap(), (64, 36));
        feed.stop();
        wait_for("the device to be closed", || probe.closes.load(Ordering::SeqCst) == 1);
    }

    #[test]
    fn a_lease_closes_the_device_before_it_returns_and_dropping_it_brings_the_idle_frame_back() {
        let probe = Arc::new(Probe::default());
        let feed = feed(&probe);
        wait_for("the idle feed to open the device", || feed.stats().open);

        // A loop starts: by the time the lease is in hand the device is closed, so ffmpeg's
        // S_FMT cannot find it busy.
        let lease = feed.lease();
        assert_eq!(probe.closes.load(Ordering::SeqCst), 1);
        assert_eq!(feed.stats(), IdleStats { leases: 1, open: false, ..feed.stats() });
        // From here on the pipeline's ffmpeg owns the device: a write would trip the probe.
        probe.busy.store(true, Ordering::SeqCst);
        let written = probe.writes.load(Ordering::SeqCst);
        // The phone takes over from the loop: a second pipeline, overlapping the first.
        let second = feed.lease();
        drop(lease);
        std::thread::sleep(Duration::from_millis(3 * IDLE_INTERVAL.as_millis() as u64));
        assert_eq!(probe.writes.load(Ordering::SeqCst), written, "nothing is written while a pipeline holds the device");
        assert_eq!(probe.opens.load(Ordering::SeqCst), 1, "and it is not even opened");

        // The last pipeline is gone, but its ffmpeg has not let go yet: busy, tried again.
        drop(second);
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!(probe.opens.load(Ordering::SeqCst), 1);
        probe.busy.store(false, Ordering::SeqCst);
        let t = Instant::now();
        wait_for("the idle frame to come back", || probe.writes.load(Ordering::SeqCst) > written);
        assert!(t.elapsed() < Duration::from_millis(600), "back within a moment: {:?}", t.elapsed());
        assert_eq!(probe.opens.load(Ordering::SeqCst), 2);
        feed.stop();
    }

    #[test]
    fn a_missing_device_is_looked_for_again_and_a_new_resolution_reopens() {
        let probe = Arc::new(Probe::default());
        probe.missing.store(true, Ordering::SeqCst);
        let size = Arc::new(Mutex::new((64u32, 36u32)));
        let asked = size.clone();
        let feed = IdleFeed::spawn(Box::new(FakeOpener(probe.clone())), move || *asked.lock().unwrap());
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(feed.stats(), IdleStats::default());
        // The module is loaded (the first "Start camera"): found on the next look.
        probe.missing.store(false, Ordering::SeqCst);
        wait_for("the device to be found", || feed.stats().open);
        // Advanced → Resolution: the idle frame follows what the pipelines will write.
        *size.lock().unwrap() = (128, 72);
        wait_for("the reopen", || *probe.last_size.lock().unwrap() == (128, 72));
        assert_eq!((probe.opens.load(Ordering::SeqCst), probe.closes.load(Ordering::SeqCst)), (2, 1));
        feed.stop();
    }

    #[test]
    fn only_the_loopback_device_is_leased() {
        // No idle feed runs in tests (it is started by the app only), and sinks that are
        // not the device never need one.
        for sink in [CameraSink::Null, CameraSink::None, CameraSink::RawBgr24Stdout] {
            assert!(writer_lease(&sink).is_none());
        }
        assert!(writer_lease(&CameraSink::V4l2 { device: "/dev/video0".into() }).is_none(), "no feed was started here");
    }

    /// What a tick costs: the frame is copied once per write and nothing else happens. A
    /// tmpfs-backed file stands in for the device's buffer (`pwrite` at offset 0 is the same
    /// copy the driver makes). `cargo test --lib idle_feed::tests::cost -- --ignored --nocapture`
    #[test]
    #[ignore = "a measurement, not a check"]
    #[cfg(unix)]
    fn cost_of_writing_a_720p_frame() {
        use std::os::unix::fs::FileExt;
        let format = FrameFormat { width: 1280, height: 720, rgb24: true, size: 1280 * 720 * 3 };
        let t = Instant::now();
        let frame = slate_frame(&format);
        let render = t.elapsed();
        let file = tempfile::tempfile_in("/dev/shm").unwrap_or_else(|_| tempfile::tempfile().unwrap());
        let n = 200;
        let t = Instant::now();
        for _ in 0..n {
            file.write_all_at(&frame, 0).unwrap();
        }
        let per = t.elapsed() / n;
        println!(
            "slate rendered once in {render:?}; one 720p write {per:?}; at {IDLE_FPS} fps that is {:.3} % of one core",
            per.as_secs_f64() * IDLE_FPS as f64 * 100.0
        );
    }
}
