//! Mac cameras, through AVFoundation — the macOS half of `camera`. A
//! thread of its own finds the camera, opens it in the mode nearest the
//! size `camera` wants (`camera::choose_mode`, as on Linux), and has
//! AVFoundation deliver NV12 (converting from the camera's own format
//! where it isn't that already). Pictures arrive on a dispatch queue of
//! their own, are copied out as I420, and only the newest is kept, as
//! everywhere else. As on Linux and Windows, smooth video matters more
//! than light: the camera's held to a steady rate (up to `WANT_FPS`),
//! rather than slowing down in the dark.
//!
//! The built-in camera, cameras plugged in, and an iPhone used as a
//! webcam (Continuity Camera) are found. `SWARM_CAMERA` picks one by its
//! number in the list (`0`, `1`...) or by part of its name; otherwise the
//! first one that starts is used.
//!
//! macOS asks the person once whether Swarm (or the terminal it runs in)
//! may use the camera; refused, opening it says where to change that.

use super::{choose_mode, Frame, Mode, Plane, Size, WANT_FPS};
use anyhow::{anyhow, bail, Result};
use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::rc::{autoreleasepool, Retained};
use objc2::runtime::{Bool, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{define_class, msg_send, AnyThread, DefinedClass};
use objc2_av_foundation::{
    AVAuthorizationStatus, AVCaptureConnection, AVCaptureDevice, AVCaptureDeviceDiscoverySession, AVCaptureDeviceFormat, AVCaptureDeviceInput,
    AVCaptureDevicePosition, AVCaptureDeviceType, AVCaptureOutput, AVCaptureSession, AVCaptureVideoDataOutput, AVCaptureVideoDataOutputSampleBufferDelegate,
    AVMediaType, AVMediaTypeVideo,
};
use objc2_core_media::{CMSampleBuffer, CMTime, CMVideoFormatDescriptionGetDimensions};
use objc2_core_video::{
    kCVPixelBufferPixelFormatTypeKey, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, kCVReturnSuccess, CVPixelBuffer, CVPixelBufferGetBaseAddressOfPlane,
    CVPixelBufferGetBytesPerRowOfPlane, CVPixelBufferGetHeight, CVPixelBufferGetHeightOfPlane, CVPixelBufferGetPixelFormatType, CVPixelBufferGetPlaneCount,
    CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
};
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSString};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use swarm_core::video::Recycled;
use tokio::sync::watch;

/// What the capture thread reports once the camera is (or isn't) running.
pub struct Started {
    pub name: String,
    pub device: String,
    pub width: u32,
    pub height: u32,
    pub format: String,
}

/// The kinds of camera looked for, those this macOS knows of: the
/// built-in one, those plugged in (`External` from macOS 14, before it
/// `ExternalUnknown`) and an iPhone (macOS 14 on). Looked up by name as
/// the program runs, so a Mac older than a kind still runs Swarm.
fn device_types() -> Vec<&'static AVCaptureDeviceType> {
    let named = |symbol: &std::ffi::CStr| -> Option<&'static AVCaptureDeviceType> {
        // SAFETY: AVFoundation is linked (this module uses its classes), so
        // `dlsym` finds its exported constants; each of these is an
        // `NSString *const`, set once when AVFoundation loads and never
        // freed, so the pointer it holds is valid for the whole run.
        unsafe {
            let at = libc::dlsym(libc::RTLD_DEFAULT, symbol.as_ptr()) as *const *const AVCaptureDeviceType;
            at.as_ref().and_then(|string| string.as_ref())
        }
    };
    let external = named(c"AVCaptureDeviceTypeExternal").or_else(|| named(c"AVCaptureDeviceTypeExternalUnknown"));
    [named(c"AVCaptureDeviceTypeBuiltInWideAngleCamera"), external, named(c"AVCaptureDeviceTypeContinuityCamera")].into_iter().flatten().collect()
}

/// AVFoundation's name for video.
fn video_type() -> Result<&'static AVMediaType> {
    // SAFETY: an `NSString *const` AVFoundation sets when it loads and
    // never changes.
    unsafe { AVMediaTypeVideo }.ok_or_else(|| anyhow!("AVFoundation has no video media type"))
}

/// The cameras there are, in the order they're tried.
fn devices() -> Vec<Retained<AVCaptureDevice>> {
    let types = NSArray::from_slice(&device_types());
    let Ok(video) = video_type() else { return Vec::new() };
    // SAFETY: a list of device types and the video media type are what
    // the discovery session takes; it starts no camera.
    let session = unsafe { AVCaptureDeviceDiscoverySession::discoverySessionWithDeviceTypes_mediaType_position(&types, Some(video), AVCaptureDevicePosition::Unspecified) };
    // SAFETY: reading the list it found.
    unsafe { session.devices() }.to_vec()
}

/// The cameras there are, by name and by the id macOS keeps for each
/// (the same each time it's plugged in). Starts none of them.
pub fn cameras() -> Vec<(String, String)> {
    autoreleasepool(|_| {
        // SAFETY: plain property reads.
        devices().iter().map(|d| unsafe { (d.localizedName().to_string(), d.uniqueID().to_string()) }).collect()
    })
}

/// Waits for macOS to say whether the camera may be used, asking the
/// person if they haven't been asked yet.
fn allowed() -> Result<()> {
    const REFUSED: &str = "Swarm hasn't been allowed the camera (System Settings, Privacy & Security, Camera: turn on Swarm, or the terminal it runs in)";
    let video = video_type()?;
    // SAFETY: asking about the video media type, as AVFoundation expects.
    match unsafe { AVCaptureDevice::authorizationStatusForMediaType(video) } {
        AVAuthorizationStatus::Authorized => Ok(()),
        AVAuthorizationStatus::Restricted => bail!("the camera's turned off on this Mac (by its administrator or Screen Time)"),
        AVAuthorizationStatus::NotDetermined => {
            let (tx, rx) = std::sync::mpsc::channel();
            let answered = RcBlock::new(move |granted: Bool| {
                let _ = tx.send(granted.as_bool());
            });
            // SAFETY: the video media type, and a block taking the answer
            // (it's copied, so it may run after this returns, on any thread).
            unsafe { AVCaptureDevice::requestAccessForMediaType_completionHandler(video, &answered) };
            if rx.recv().unwrap_or(false) {
                Ok(())
            } else {
                bail!(REFUSED)
            }
        }
        _ => bail!(REFUSED),
    }
}

/// Where each picture goes: what the delegate below holds.
struct Sink {
    latest: watch::Sender<Option<Arc<Frame>>>,
    captured: Arc<super::Captured>,
    /// Memory of pictures let go of, for the next (see `Recycled`). Only
    /// the capture queue uses it, one picture at a time.
    memory: Mutex<Recycled>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and `Delegate`
    // doesn't implement `Drop`.
    #[unsafe(super(NSObject))]
    #[name = "SwarmCameraDelegate"]
    #[ivars = Sink]
    struct Delegate;

    unsafe impl NSObjectProtocol for Delegate {}

    // SAFETY: the method's signature is the protocol's.
    unsafe impl AVCaptureVideoDataOutputSampleBufferDelegate for Delegate {
        #[unsafe(method(captureOutput:didOutputSampleBuffer:fromConnection:))]
        fn picture(&self, _output: &AVCaptureOutput, sample: &CMSampleBuffer, _connection: &AVCaptureConnection) {
            // SAFETY: a video output's sample buffers hold a pixel buffer.
            let Some(pixels) = (unsafe { sample.image_buffer() }) else { return };
            let sink = self.ivars();
            let Ok(mut memory) = sink.memory.lock() else { return };
            if let Some(frame) = nv12_frame(&pixels, memory.bytes()) {
                sink.latest.send_replace(Some(memory.share(frame)));
                sink.captured.add();
            }
        }
    }
);

impl Delegate {
    fn new(sink: Sink) -> Retained<Self> {
        let this = Self::alloc().set_ivars(sink);
        // SAFETY: NSObject's `init`, on an object just allocated, its ivars set.
        unsafe { msg_send![super(this), init] }
    }
}

/// An NV12 pixel buffer as I420, in `memory` (see `Recycled`). Each plane's
/// rows may be padded past the picture's width: read `bytes per row` apart.
fn nv12_frame(pixels: &CVPixelBuffer, memory: Vec<u8>) -> Option<Frame> {
    if CVPixelBufferGetPixelFormatType(pixels) != kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange || CVPixelBufferGetPlaneCount(pixels) != 2 {
        return None;
    }
    // SAFETY: locked for reading, the planes' memory stays where it is,
    // unchanged, until it's unlocked below.
    if unsafe { CVPixelBufferLockBaseAddress(pixels, CVPixelBufferLockFlags::ReadOnly) } != kCVReturnSuccess {
        return None;
    }
    let plane = |i| {
        let (at, row, rows) = (CVPixelBufferGetBaseAddressOfPlane(pixels, i), CVPixelBufferGetBytesPerRowOfPlane(pixels, i), CVPixelBufferGetHeightOfPlane(pixels, i));
        // SAFETY: while locked, a plane is `rows` rows of `row` bytes from
        // its base address.
        (!at.is_null()).then(|| (unsafe { std::slice::from_raw_parts(at as *const u8, row * rows) }, row))
    };
    let (width, height) = (CVPixelBufferGetWidth(pixels) & !1, CVPixelBufferGetHeight(pixels) & !1);
    let frame = match (plane(0), plane(1)) {
        (Some((y, y_row)), Some((uv, uv_row))) if uv.len() > 1 => {
            let planes = [Plane { data: y, row: y_row, pixel: 1 }, Plane { data: uv, row: uv_row, pixel: 2 }, Plane { data: &uv[1..], row: uv_row, pixel: 2 }];
            Some(super::yuv420_turned(planes, width, height, 0, memory))
        }
        _ => None,
    };
    // SAFETY: locked above with the same flags; nothing borrowed from the
    // planes outlives this (the frame is a copy).
    unsafe { CVPixelBufferUnlockBaseAddress(pixels, CVPixelBufferLockFlags::ReadOnly) };
    frame
}

/// A camera format's four-character code as `camera::FORMATS` names it,
/// for choosing among them: AVFoundation turns any into NV12, but those
/// that are NV12 already need nothing done. Others (JPEG, and the rarer
/// 10-bit kinds) count as MJPEG: last.
fn as_format(subtype: u32) -> [u8; 4] {
    match &subtype.to_be_bytes() {
        b"420v" | b"420f" => *b"NV12",
        b"2vuy" | b"yuvs" => *b"YUYV",
        _ => *b"MJPG",
    }
}

/// The camera's formats, each as a `Mode`.
fn modes_of(device: &AVCaptureDevice) -> Vec<(Mode, Retained<AVCaptureDeviceFormat>)> {
    // SAFETY: plain property reads; a video device's formats describe video.
    unsafe {
        device
            .formats()
            .iter()
            .map(|format| {
                let description = format.formatDescription();
                let size = CMVideoFormatDescriptionGetDimensions(&description);
                let fps = format.videoSupportedFrameRateRanges().iter().map(|r| r.maxFrameRate()).fold(0.0, f64::max);
                let mode = Mode { fourcc: as_format(description.media_sub_type()), width: size.width as u32, height: size.height as u32, fps: fps.round() as u32 };
                (mode, format)
            })
            .collect()
    }
}

/// How long each picture should take in `format`: 1/`WANT_FPS` where one
/// of its rate ranges allows that, otherwise as fast as it goes below
/// that. `None`: it only goes faster (the camera's own rate is kept).
fn steady_duration(format: &AVCaptureDeviceFormat) -> Option<CMTime> {
    // SAFETY: plain property reads, and making a CMTime.
    unsafe {
        let ranges = format.videoSupportedFrameRateRanges();
        let want = WANT_FPS as f64;
        if ranges.iter().any(|r| r.minFrameRate() <= want && want <= r.maxFrameRate()) {
            return Some(CMTime::new(1, WANT_FPS as i32));
        }
        ranges.iter().filter(|r| r.maxFrameRate() < want).max_by(|a, b| a.maxFrameRate().total_cmp(&b.maxFrameRate())).map(|r| r.minFrameDuration())
    }
}

/// A running camera: dropped, it's stopped and let go of.
struct Running {
    device: Retained<AVCaptureDevice>,
    session: Retained<AVCaptureSession>,
    queue: dispatch2::DispatchRetained<DispatchQueue>,
    _output: Retained<AVCaptureVideoDataOutput>,
    _delegate: Retained<Delegate>,
}

impl Drop for Running {
    fn drop(&mut self) {
        // SAFETY: the session was configured and started on this thread;
        // `stopRunning` blocks until it's stopped. Then the queue is
        // drained, so no picture is still being handled once the delegate
        // is let go of.
        unsafe { self.session.stopRunning() };
        self.queue.exec_sync(|| {});
    }
}

/// Opens `device` in the mode nearest `want`, pictures going to `sink`.
fn open_one(device: &Retained<AVCaptureDevice>, want: Size, sink: Sink) -> Result<(Running, u32, u32, String)> {
    let modes = modes_of(device);
    let mode = choose_mode(&modes.iter().map(|(m, _)| *m).collect::<Vec<_>>(), want).ok_or_else(|| anyhow!("it offers no video formats"))?;
    let format = &modes.iter().find(|(m, _)| *m == mode).ok_or_else(|| anyhow!("no format for the mode chosen"))?.1;
    // SAFETY: reading the format's description, as in `modes_of`.
    let native = String::from_utf8_lossy(&unsafe { format.formatDescription().media_sub_type() }.to_be_bytes()).into_owned();

    // SAFETY: each call below is AVFoundation's documented setup, in its
    // order: an input and an output added only once the session says they
    // can be (adding one it can't raises an exception), the device locked
    // before its format and rate are set, and a rate set only within the
    // format's ranges (`steady_duration`).
    unsafe {
        let input = AVCaptureDeviceInput::deviceInputWithDevice_error(device).map_err(|e| anyhow!("opening it: {}", e.localizedDescription()))?;
        let session = AVCaptureSession::new();
        let output = AVCaptureVideoDataOutput::new();
        let key: &NSString = kCVPixelBufferPixelFormatTypeKey.as_ref();
        let nv12 = NSNumber::new_u32(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange);
        output.setVideoSettings(Some(&NSDictionary::from_slices(&[key], &[nv12.as_ref()])));
        output.setAlwaysDiscardsLateVideoFrames(true);
        let delegate = Delegate::new(sink);
        let queue = DispatchQueue::new("swarm.camera", None);
        output.setSampleBufferDelegate_queue(Some(ProtocolObject::from_ref(&*delegate)), Some(&queue));

        session.beginConfiguration();
        let added = session.canAddInput(&input) && {
            session.addInput(&input);
            session.canAddOutput(&output)
        };
        if added {
            session.addOutput(&output);
        }
        session.commitConfiguration();
        if !added {
            bail!("it can't be used now (another app may have it)");
        }

        device.lockForConfiguration().map_err(|e| anyhow!("setting it up: {}", e.localizedDescription()))?;
        device.setActiveFormat(format);
        if let Some(duration) = steady_duration(format) {
            device.setActiveVideoMinFrameDuration(duration);
            device.setActiveVideoMaxFrameDuration(duration);
        }
        // Still locked as it starts, so the session keeps the format set.
        session.startRunning();
        device.unlockForConfiguration();
        let running = Running { device: device.clone(), session, queue, _output: output, _delegate: delegate };
        if !running.session.isRunning() {
            bail!("it wouldn't start");
        }
        let format = if native == "420v" { "NV12".to_string() } else { format!("{native} as NV12") };
        Ok((running, mode.width, mode.height, format))
    }
}

/// Finds the camera `choice` names (its id, its number, or part of its
/// name; `None`, any) and opens the first of them that starts.
fn open(choice: Option<&str>, want: Size, latest: &watch::Sender<Option<Arc<Frame>>>, captured: &Arc<super::Captured>) -> Result<(Running, Started)> {
    let devices = devices();
    if devices.is_empty() {
        bail!("no camera found — SWARM_CAMERA=test shows a test pattern");
    }
    allowed()?;
    // SAFETY: plain property reads.
    let (names, ids): (Vec<String>, Vec<String>) = devices.iter().map(|d| unsafe { (d.localizedName().to_string(), d.uniqueID().to_string()) }).unzip();
    let listed = || names.iter().enumerate().map(|(i, n)| format!("{i}: {n}")).collect::<Vec<_>>().join(", ");
    let order: Vec<usize> = match choice {
        None => (0..devices.len()).collect(),
        Some(c) => match (ids.iter().position(|id| id == c), c.parse::<usize>()) {
            (Some(i), _) => vec![i],
            (None, Ok(n)) if n < devices.len() => vec![n],
            (None, Ok(n)) => bail!("there's no camera {n} — there are {} ({})", devices.len(), listed()),
            (None, Err(_)) => {
                let wanted = c.to_lowercase();
                let found: Vec<usize> = (0..names.len()).filter(|&i| names[i].to_lowercase().contains(&wanted)).collect();
                if found.is_empty() {
                    bail!("no camera called {c} ({})", listed());
                }
                found
            }
        },
    };
    let mut tried = Vec::new();
    for i in order {
        let sink = Sink { latest: latest.clone(), captured: captured.clone(), memory: Mutex::default() };
        match open_one(&devices[i], want, sink) {
            Ok((running, width, height, format)) => return Ok((running, Started { name: names[i].clone(), device: ids[i].clone(), width, height, format })),
            Err(e) => tried.push(format!("{}: {e:#}", names[i])),
        }
    }
    bail!("no camera would start ({})", tried.join("; "))
}

/// Starts capturing on a thread of its own; returns once the camera is
/// running (or failed to start), with the thread. The thread ends when
/// `stop` is set, or of its own accord when the camera's unplugged or
/// stops.
pub fn start(
    choice: Option<String>,
    want: Size,
    latest: watch::Sender<Option<Arc<Frame>>>,
    captured: Arc<super::Captured>,
    stop: Arc<AtomicBool>,
) -> Result<(Started, std::thread::JoinHandle<()>)> {
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<Started>>();
    let thread = std::thread::spawn(move || {
        autoreleasepool(|_| {
            let running = match open(choice.as_deref(), want, &latest, &captured) {
                Ok((running, started)) => {
                    let _ = ready_tx.send(Ok(started));
                    running
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                    return;
                }
            };
            // SAFETY: plain property reads.
            while !stop.load(Ordering::Relaxed) && unsafe { running.session.isRunning() && running.device.isConnected() } {
                std::thread::sleep(Duration::from_millis(50));
            }
            drop(running);
        })
    });
    match ready_rx.recv() {
        Ok(Ok(started)) => Ok((started, thread)),
        Ok(Err(e)) => {
            let _ = thread.join();
            Err(e)
        }
        Err(_) => {
            let _ = thread.join();
            Err(anyhow!("the camera thread ended before the camera started"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2_core_video::CVPixelBufferCreate;

    /// The built-in and plugged-in kinds are there on every macOS Swarm
    /// runs on (an iPhone's from macOS 14).
    #[test]
    fn camera_kinds_are_found_by_name() {
        assert!(device_types().len() >= 2, "{}", device_types().len());
    }

    /// The delegate class registers, and an output takes it (no camera
    /// needed).
    #[test]
    fn an_output_takes_the_delegate() {
        let sink = Sink { latest: watch::Sender::new(None), captured: Arc::default(), memory: Mutex::default() };
        let delegate = Delegate::new(sink);
        let queue = DispatchQueue::new("swarm.camera.test", None);
        // SAFETY: as in `open_one`.
        unsafe {
            let output = AVCaptureVideoDataOutput::new();
            output.setSampleBufferDelegate_queue(Some(ProtocolObject::from_ref(&*delegate)), Some(&queue));
            assert!(output.sampleBufferDelegate().is_some());
        }
    }

    /// An NV12 pixel buffer, its rows padded as Core Video pads them,
    /// copied out as I420 with nothing from the padding.
    #[test]
    fn nv12_pixel_buffers_are_copied_row_by_row() {
        let (width, height) = (6, 4);
        let mut made: *mut CVPixelBuffer = std::ptr::null_mut();
        // SAFETY: no attributes, and somewhere to put the buffer made.
        let status = unsafe { CVPixelBufferCreate(None, width, height, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, None, std::ptr::NonNull::from(&mut made)) };
        assert_eq!(status, kCVReturnSuccess);
        // SAFETY: made just above, and never released: a test's leak.
        let pixels = unsafe { &*made };
        // SAFETY: locked for writing, each plane is `rows` rows of `row`
        // bytes from its base address, until it's unlocked.
        unsafe {
            assert_eq!(CVPixelBufferLockBaseAddress(pixels, CVPixelBufferLockFlags::empty()), kCVReturnSuccess);
            let fills: [fn(usize, usize) -> u8; 2] = [|x, y| (y * 16 + x) as u8, |x, y| (100 + y * 16 + x) as u8];
            for (i, fill) in fills.into_iter().enumerate() {
                let row = CVPixelBufferGetBytesPerRowOfPlane(pixels, i);
                assert!(row > width, "rows unpadded ({row}): the test shows nothing");
                let plane = std::slice::from_raw_parts_mut(CVPixelBufferGetBaseAddressOfPlane(pixels, i) as *mut u8, row * CVPixelBufferGetHeightOfPlane(pixels, i));
                for (y, line) in plane.chunks_exact_mut(row).enumerate() {
                    line.iter_mut().enumerate().for_each(|(x, b)| *b = if x < width { fill(x, y) } else { 255 });
                }
            }
            CVPixelBufferUnlockBaseAddress(pixels, CVPixelBufferLockFlags::empty());
        }
        let frame = nv12_frame(pixels, Vec::new()).expect("a frame");
        let (y, u, v) = frame.planes();
        assert_eq!((frame.width, frame.height), (6, 4));
        assert_eq!(y, [0, 1, 2, 3, 4, 5, 16, 17, 18, 19, 20, 21, 32, 33, 34, 35, 36, 37, 48, 49, 50, 51, 52, 53]);
        assert_eq!(u, [100, 102, 104, 116, 118, 120]);
        assert_eq!(v, [101, 103, 105, 117, 119, 121]);
    }
}
