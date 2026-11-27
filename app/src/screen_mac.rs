//! Sharing a macOS screen, through ScreenCaptureKit (macOS 13 and later):
//! the main display (the one with the menu bar), at its full resolution
//! in pixels — a Retina display's backing pixels, not its points — with
//! the pointer drawn in by the system.
//!
//! ScreenCaptureKit sends pictures as they change, on a dispatch queue of
//! its own, rather than giving one when asked: each is turned into RGB
//! there and kept as the newest, and `grab` hands that one over. A
//! screen that stands still sends nothing, so the newest stays as it is.
//!
//! The system asks the user once whether swarm may record the screen
//! (System Settings → Privacy & Security → Screen & System Audio
//! Recording); until it's allowed, and swarm restarted, sharing fails
//! here saying so. Run from a terminal, it's the terminal that's asked
//! about.

use super::{Grabber, ScreenInfo};
use anyhow::{anyhow, bail, Result};
use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchRetained};
use objc2::rc::Retained;
use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{define_class, msg_send, AllocAnyThread, DefinedClass};
use objc2_core_graphics::{CGDirectDisplayID, CGDisplayCopyDisplayMode, CGDisplayMode, CGMainDisplayID, CGPreflightScreenCaptureAccess, CGRequestScreenCaptureAccess};
use objc2_core_media::{CMSampleBuffer, CMTime};
use objc2_core_video::{
    kCVPixelFormatType_32BGRA, kCVReturnSuccess, CVPixelBuffer, CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow, CVPixelBufferGetHeight, CVPixelBufferGetPixelFormatType, CVPixelBufferGetWidth,
    CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
};
use objc2_foundation::{NSArray, NSError};
use objc2_screen_capture_kit::{SCContentFilter, SCDisplay, SCShareableContent, SCStream, SCStreamConfiguration, SCStreamDelegate, SCStreamOutput, SCStreamOutputType};
use std::sync::mpsc::sync_channel;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use swarm_core::lock::Locked;
use swarm_core::video::Picture;

/// How long the system may take to answer: the displays there are, the
/// stream started, the first picture.
const ANSWER_WITHIN: Duration = Duration::from_secs(10);

/// What the stream's queue hands over to the screen's thread.
#[derive(Default)]
struct Shared {
    latest: Mutex<Option<Picture>>,
    /// Why the stream stopped, once it has (the display went away, or
    /// the permission to record it was taken back).
    failed: Mutex<Option<String>>,
}

define_class!(
    /// The stream's output and delegate: told of each picture and of the
    /// stream stopping, on the stream's queue.
    #[unsafe(super(NSObject))]
    #[name = "SwarmScreenOutput"]
    #[ivars = Arc<Shared>]
    struct Output;

    unsafe impl NSObjectProtocol for Output {}

    unsafe impl SCStreamOutput for Output {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn picture(&self, _stream: &SCStream, sample: &CMSampleBuffer, kind: SCStreamOutputType) {
            if kind != SCStreamOutputType::Screen {
                return;
            }
            // SAFETY: `sample` is a valid sample buffer for the length of
            // this call; the image buffer comes back retained.
            // A picture that hasn't changed comes with no image at all.
            let Some(pixels) = (unsafe { sample.image_buffer() }) else { return };
            if let Some(picture) = rgb(&pixels) {
                *self.ivars().latest.locked() = Some(picture);
            }
        }
    }

    unsafe impl SCStreamDelegate for Output {
        #[unsafe(method(stream:didStopWithError:))]
        fn stopped(&self, _stream: &SCStream, error: &NSError) {
            *self.ivars().failed.locked() = Some(error.localizedDescription().to_string());
        }
    }
);

impl Output {
    fn new(shared: Arc<Shared>) -> Retained<Output> {
        let this = Output::alloc().set_ivars(shared);
        // SAFETY: NSObject's `init`, on an object just allocated.
        unsafe { msg_send![super(this), init] }
    }
}

/// The main display, through ScreenCaptureKit.
pub struct MacGrabber {
    stream: Retained<SCStream>,
    output: Retained<Output>,
    queue: DispatchRetained<DispatchQueue>,
    info: ScreenInfo,
}

impl MacGrabber {
    pub fn open() -> Result<MacGrabber> {
        if !CGPreflightScreenCaptureAccess() {
            // Shows the system's dialog the first time; after that, only
            // says whether it's allowed. Allowing it takes a restart.
            if !CGRequestScreenCaptureAccess() {
                bail!(
                    "swarm isn't allowed to record the screen: allow it in System Settings → Privacy & Security → Screen & System Audio Recording, then start swarm again"
                );
            }
        }
        let display = main_display()?;
        // SAFETY: plain getters on a display ScreenCaptureKit gave. Its
        // width and height are in points: only used if the display's mode
        // (its size in pixels) can't be had.
        let (id, points) = unsafe { (display.displayID(), (display.width() as u32, display.height() as u32)) };
        let (width, height) = pixels(id).unwrap_or(points);

        let shared = Arc::new(Shared::default());
        let output = Output::new(shared.clone());
        let queue = DispatchQueue::new("swarm.screen", None);
        // SAFETY: each object is made with its own initialiser and set up
        // before the stream's started; the output is kept (and the queue,
        // which is serial) for as long as the stream (see `Drop`).
        let stream = unsafe {
            let filter = SCContentFilter::initWithDisplay_excludingWindows(SCContentFilter::alloc(), &display, &NSArray::new());
            let config = SCStreamConfiguration::new();
            config.setWidth(width as usize);
            config.setHeight(height as usize);
            config.setPixelFormat(kCVPixelFormatType_32BGRA);
            config.setShowsCursor(true);
            config.setMinimumFrameInterval(CMTime::new(1, super::MAX_FPS as i32));
            config.setColorSpaceName(objc2_core_graphics::kCGColorSpaceSRGB);
            let stream = SCStream::initWithFilter_configuration_delegate(SCStream::alloc(), &filter, &config, Some(ProtocolObject::from_ref(&*output)));
            stream
                .addStreamOutput_type_sampleHandlerQueue_error(ProtocolObject::from_ref(&*output), SCStreamOutputType::Screen, Some(&queue))
                .map_err(|e| anyhow!("couldn't read the screen: {}", e.localizedDescription()))?;
            stream
        };
        let (tx, rx) = sync_channel(1);
        let started = RcBlock::new(move |error: *mut NSError| {
            // SAFETY: the error, when there's one, is valid for this call.
            let _ = tx.send(unsafe { error.as_ref() }.map(|e| e.localizedDescription().to_string()));
        });
        // SAFETY: the stream is set up; the block's kept by the system
        // until it's called.
        unsafe { stream.startCaptureWithCompletionHandler(Some(&started)) };
        if let Some(why) = rx.recv_timeout(ANSWER_WITHIN).map_err(|_| anyhow!("the screen's stream didn't start"))? {
            bail!("the screen's stream didn't start: {why}");
        }

        let grabber = MacGrabber { stream, output, queue, info: ScreenInfo { name: format!("screen {width}×{height}"), width, height } };
        let since = Instant::now();
        while shared.latest.locked().is_none() {
            if let Some(why) = shared.failed.locked().clone() {
                bail!("the screen's stream failed: {why}");
            }
            if since.elapsed() > ANSWER_WITHIN {
                bail!("the screen's stream gave no picture");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(grabber)
    }
}

impl Grabber for MacGrabber {
    fn info(&self) -> ScreenInfo {
        self.info.clone()
    }

    fn grab(&mut self) -> Result<Picture> {
        if let Some(why) = self.ended() {
            bail!("the screen's stream ended: {why}");
        }
        self.output.ivars().latest.locked().clone().ok_or_else(|| anyhow!("no picture yet"))
    }

    fn ended(&self) -> Option<String> {
        self.output.ivars().failed.locked().clone()
    }
}

impl Drop for MacGrabber {
    fn drop(&mut self) {
        let (tx, rx) = sync_channel(1);
        let stopped = RcBlock::new(move |_: *mut NSError| {
            let _ = tx.send(());
        });
        // SAFETY: stopping a stream that was started (or has stopped
        // itself, which only makes this fail).
        unsafe { self.stream.stopCaptureWithCompletionHandler(Some(&stopped)) };
        let _ = rx.recv_timeout(ANSWER_WITHIN);
        // Waits out a picture being handed over, if one is, before the
        // output's let go: the queue's serial.
        self.queue.exec_sync(|| {});
    }
}

/// The main display as ScreenCaptureKit knows it (or, without one, the
/// first it has).
fn main_display() -> Result<Retained<SCDisplay>> {
    let (tx, rx) = sync_channel(1);
    let answered = RcBlock::new(move |content: *mut SCShareableContent, error: *mut NSError| {
        // SAFETY: each pointer is valid, or null, for this call; the
        // content is retained before it's sent on. It's sent to another
        // thread: what's shareable is a snapshot, not changed after.
        let content = unsafe { Retained::retain(content) };
        let _ = tx.send(content.ok_or_else(|| unsafe { error.as_ref() }.map(|e| e.localizedDescription().to_string()).unwrap_or_default()));
    });
    // SAFETY: the block's kept by the system until it's called.
    unsafe { SCShareableContent::getShareableContentWithCompletionHandler(&answered) };
    let content = rx.recv_timeout(ANSWER_WITHIN).map_err(|_| anyhow!("the system didn't say which displays there are"))?.map_err(|why| anyhow!("couldn't list the displays: {why}"))?;
    // SAFETY: plain getters on the content just had.
    let displays = unsafe { content.displays() };
    let main = CGMainDisplayID();
    let display = displays.iter().find(|d| unsafe { d.displayID() } == main).or_else(|| displays.firstObject());
    display.ok_or_else(|| anyhow!("no display to share"))
}

/// Display `id`'s size in pixels (twice its size in points on most
/// Retina displays), where it's known.
fn pixels(id: CGDirectDisplayID) -> Option<(u32, u32)> {
    let mode = CGDisplayCopyDisplayMode(id)?;
    let (width, height) = (CGDisplayMode::pixel_width(Some(&mode)), CGDisplayMode::pixel_height(Some(&mode)));
    (width > 0 && height > 0).then_some((width as u32, height as u32))
}

/// Where on the desktop what's shared is (the main display, whose top
/// left is the desktop's origin), in pixels.
pub fn shared_area() -> Option<(i32, i32, u32, u32)> {
    let (width, height) = pixels(CGMainDisplayID())?;
    Some((0, 0, width, height))
}

/// A picture of 32-bit BGRA pixels (the format asked for) as RGB.
fn rgb(pixels: &CVPixelBuffer) -> Option<Picture> {
    if CVPixelBufferGetPixelFormatType(pixels) != kCVPixelFormatType_32BGRA {
        return None;
    }
    // SAFETY: locked for reading, and unlocked below, before `pixels`
    // can be let go.
    if unsafe { CVPixelBufferLockBaseAddress(pixels, CVPixelBufferLockFlags::ReadOnly) } != kCVReturnSuccess {
        return None;
    }
    let (width, height, stride) = (CVPixelBufferGetWidth(pixels), CVPixelBufferGetHeight(pixels), CVPixelBufferGetBytesPerRow(pixels));
    let base = CVPixelBufferGetBaseAddress(pixels) as *const u8;
    let picture = (!base.is_null() && stride >= width * 4).then(|| {
        // SAFETY: while it's locked, the base address is the start of
        // `height` rows of `stride` bytes each.
        let bytes = unsafe { std::slice::from_raw_parts(base, stride * height) };
        let mut rgb = Vec::with_capacity(width * height * 3);
        for row in bytes.chunks_exact(stride) {
            for px in row[..width * 4].as_chunks::<4>().0 {
                rgb.extend_from_slice(&[px[2], px[1], px[0]]);
            }
        }
        Picture::rgb(width, height, rgb)
    });
    // SAFETY: unlocks the lock taken above.
    unsafe { CVPixelBufferUnlockBaseAddress(pixels, CVPixelBufferLockFlags::ReadOnly) };
    picture
}
