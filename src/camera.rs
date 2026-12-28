//! Webcam controls and preview for multicat (Elgato Facecam first, any UVC camera as fallback).
//!
//! Two threads, so controls never depend on the preview:
//! - the control thread holds an un-started Media Foundation device source and talks to it
//!   through the standard `IAMCameraControl` / `IAMVideoProcAmp` interfaces. Property access
//!   does not need the stream, so it keeps working while OBS or Discord has the camera.
//! - the preview thread opens its own source + source reader only while preview is on. If the
//!   camera is busy in another app it reports `Napping` and retries quietly.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use windows::Graphics::Imaging::{BitmapBufferAccessMode, BitmapPixelFormat, BitmapSize};
use windows::Media::Capture::Frames::{
    MediaFrameReader, MediaFrameReaderAcquisitionMode, MediaFrameReference, MediaFrameReaderStartStatus,
    MediaFrameSourceGroup, MediaFrameSourceKind,
};
use windows::Media::Capture::{
    MediaCapture, MediaCaptureInitializationSettings, MediaCaptureMemoryPreference,
    MediaCaptureSharingMode, StreamingCaptureMode,
};
use windows::Media::MediaProperties::MediaEncodingSubtypes;
use windows::Win32::Media::DirectShow::{
    CameraControl_Exposure, CameraControl_Flags_Auto, CameraControl_Flags_Manual,
    CameraControl_Focus, CameraControl_Zoom, IAMCameraControl, IAMVideoProcAmp,
    VideoProcAmp_Brightness, VideoProcAmp_WhiteBalance,
};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFAttributes, IMFMediaSource, MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK, MF_VERSION, MFCreateAttributes,
    MFEnumDeviceSources, MFSTARTUP_FULL, MFStartup,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree};
use windows::Win32::System::WinRT::{IBufferByteAccess, IMemoryBufferByteAccess};
use windows::core::{Interface, PWSTR};

/// The five controls on the camera card, in UI order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Control {
    Exposure = 0,
    WhiteBalance = 1,
    Focus = 2,
    Zoom = 3,
    Brightness = 4,
}

impl Control {
    pub const ALL: [Control; 5] = [
        Control::Exposure,
        Control::WhiteBalance,
        Control::Focus,
        Control::Zoom,
        Control::Brightness,
    ];

    pub fn from_index(i: i32) -> Option<Self> {
        Self::ALL.get(usize::try_from(i).ok()?).copied()
    }

    fn property(self) -> Property {
        match self {
            Control::Exposure => Property::Camera(CameraControl_Exposure.0),
            Control::Focus => Property::Camera(CameraControl_Focus.0),
            Control::Zoom => Property::Camera(CameraControl_Zoom.0),
            Control::WhiteBalance => Property::ProcAmp(VideoProcAmp_WhiteBalance.0),
            Control::Brightness => Property::ProcAmp(VideoProcAmp_Brightness.0),
        }
    }
}

enum Property {
    Camera(i32),
    ProcAmp(i32),
}

// CameraControl_Flags_* and VideoProcAmp_Flags_* share values (1 = auto, 2 = manual).
const FLAG_AUTO: i32 = CameraControl_Flags_Auto.0;
const FLAG_MANUAL: i32 = CameraControl_Flags_Manual.0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ControlInfo {
    pub supported: bool,
    pub min: i32,
    pub max: i32,
    pub step: i32,
    pub default: i32,
    pub value: i32,
    pub auto: bool,
    pub has_auto: bool,
    pub has_manual: bool,
}

impl ControlInfo {
    pub fn norm(&self) -> f32 {
        if self.max <= self.min {
            return 0.0;
        }
        ((self.value - self.min) as f32 / (self.max - self.min) as f32).clamp(0.0, 1.0)
    }

    pub fn from_norm(&self, norm: f32) -> i32 {
        let span = (self.max - self.min) as f32;
        let raw = self.min as f32 + norm.clamp(0.0, 1.0) * span;
        let step = self.step.max(1);
        let snapped = self.min + (((raw - self.min as f32) / step as f32).round() as i32) * step;
        snapped.clamp(self.min, self.max)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Snapshot {
    /// Friendly name of the camera, or `None` when no camera is connected.
    pub name: Option<String>,
    pub controls: [ControlInfo; 5],
}

pub enum PreviewEvent {
    Off,
    Starting,
    /// RGBA8 frame, ready to wrap in a Slint image on the UI thread.
    Frame(slint::SharedPixelBuffer<slint::Rgba8Pixel>),
    /// Another app has the camera (or it stopped streaming). Controls still work.
    Napping,
}

enum Command {
    SetValue(Control, f32),
    SetAuto(Control, bool),
    Reset,
}

struct PreviewGate {
    wanted: Mutex<bool>,
    changed: Condvar,
}

pub struct Camera {
    tx: Sender<Command>,
    gate: Arc<PreviewGate>,
}

impl Camera {
    /// Starts both camera threads. `on_snapshot` fires whenever control state changes;
    /// `on_preview` fires on preview state changes and for each frame. `frame_free` must be set
    /// back to `true` by the UI after it consumes a frame (frames are dropped while it's `false`).
    pub fn start(
        on_snapshot: impl Fn(Snapshot) + Send + 'static,
        on_preview: impl Fn(PreviewEvent) + Send + 'static,
        frame_free: Arc<AtomicBool>,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        let gate = Arc::new(PreviewGate { wanted: Mutex::new(false), changed: Condvar::new() });
        let _ = std::thread::Builder::new()
            .name("camera-controls".into())
            .spawn(move || control_thread(rx, on_snapshot));
        let preview_gate = gate.clone();
        let _ = std::thread::Builder::new()
            .name("camera-preview".into())
            .spawn(move || preview_thread(preview_gate, on_preview, frame_free));
        Self { tx, gate }
    }

    pub fn set_value(&self, control: Control, norm: f32) {
        let _ = self.tx.send(Command::SetValue(control, norm));
    }

    pub fn set_auto(&self, control: Control, auto: bool) {
        let _ = self.tx.send(Command::SetAuto(control, auto));
    }

    pub fn reset(&self) {
        let _ = self.tx.send(Command::Reset);
    }

    pub fn set_preview(&self, on: bool) {
        *self.gate.wanted.lock().unwrap_or_else(|e| e.into_inner()) = on;
        self.gate.changed.notify_all();
    }
}

fn init_media_foundation() -> bool {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        MFStartup(MF_VERSION, MFSTARTUP_FULL).is_ok()
    }
}

// ---------------------------------------------------------------------------------------------
// Device discovery

struct Found {
    activate: IMFActivate,
    name: String,
    link: String,
}

unsafe fn attr_string(attrs: &IMFAttributes, key: &windows::core::GUID) -> Option<String> {
    let mut value = PWSTR::null();
    let mut len = 0u32;
    unsafe {
        attrs.GetAllocatedString(key, &mut value, &mut len).ok()?;
        let text = value.to_string().ok();
        CoTaskMemFree(Some(value.0 as *const _));
        text
    }
}

/// Finds the Elgato Facecam, or the first video capture device if there is no Facecam.
/// With `link`, only that exact device (by symbolic link) is accepted.
fn find_camera(link: Option<&str>) -> Option<Found> {
    unsafe {
        let mut attrs: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut attrs, 1).ok()?;
        let attrs = attrs?;
        attrs
            .SetGUID(
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
            )
            .ok()?;
        let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        MFEnumDeviceSources(&attrs, &mut list, &mut count).ok()?;
        if list.is_null() {
            return None;
        }
        let items = std::slice::from_raw_parts_mut(list, count as usize);
        let mut all = Vec::new();
        for slot in items.iter_mut() {
            if let Some(activate) = slot.take() {
                let name = attr_string(&activate, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME)
                    .unwrap_or_else(|| "Camera".into());
                let dev_link = attr_string(
                    &activate,
                    &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
                )
                .unwrap_or_default();
                all.push(Found { activate, name, link: dev_link });
            }
        }
        CoTaskMemFree(Some(list as *const _));

        if let Some(link) = link {
            return all.into_iter().find(|f| f.link.eq_ignore_ascii_case(link));
        }
        let facecam = all.iter().position(|f| is_facecam(&f.name, &f.link));
        match facecam {
            Some(i) => Some(all.swap_remove(i)),
            None => all.into_iter().next(),
        }
    }
}

fn is_facecam(name: &str, link: &str) -> bool {
    // Original Elgato Facecam is VID 0FD9, PID 0078.
    let link = link.to_ascii_lowercase();
    name.to_ascii_lowercase().contains("facecam")
        || (link.contains("vid_0fd9") && link.contains("pid_0078"))
}

// ---------------------------------------------------------------------------------------------
// Control thread

struct Device {
    source: IMFMediaSource,
    cam: Option<IAMCameraControl>,
    amp: Option<IAMVideoProcAmp>,
    name: String,
    link: String,
}

impl Device {
    fn open() -> Option<Self> {
        let found = find_camera(None)?;
        let source: IMFMediaSource = unsafe { found.activate.ActivateObject().ok()? };
        let cam = source.cast::<IAMCameraControl>().ok();
        let amp = source.cast::<IAMVideoProcAmp>().ok();
        Some(Self { source, cam, amp, name: found.name, link: found.link })
    }

    fn read(&self, control: Control) -> ControlInfo {
        let (mut min, mut max, mut step, mut default, mut caps) = (0, 0, 0, 0, 0);
        let (mut value, mut flags) = (0, 0);
        let ok = unsafe {
            match control.property() {
                Property::Camera(p) => self.cam.as_ref().is_some_and(|c| {
                    c.GetRange(p, &mut min, &mut max, &mut step, &mut default, &mut caps).is_ok()
                        && c.Get(p, &mut value, &mut flags).is_ok()
                }),
                Property::ProcAmp(p) => self.amp.as_ref().is_some_and(|a| {
                    a.GetRange(p, &mut min, &mut max, &mut step, &mut default, &mut caps).is_ok()
                        && a.Get(p, &mut value, &mut flags).is_ok()
                }),
            }
        };
        if !ok || max < min {
            return ControlInfo::default();
        }
        ControlInfo {
            supported: true,
            min,
            max,
            step: step.max(1),
            default,
            value,
            auto: flags & FLAG_AUTO != 0,
            has_auto: caps & FLAG_AUTO != 0,
            // Some drivers leave the caps flags empty; treat a real range as manually settable.
            has_manual: caps & FLAG_MANUAL != 0 || (caps == 0 && max > min),
        }
    }

    fn write(&self, control: Control, value: i32, auto: bool) -> bool {
        let flags = if auto { FLAG_AUTO } else { FLAG_MANUAL };
        unsafe {
            match control.property() {
                Property::Camera(p) => {
                    self.cam.as_ref().is_some_and(|c| c.Set(p, value, flags).is_ok())
                }
                Property::ProcAmp(p) => {
                    self.amp.as_ref().is_some_and(|a| a.Set(p, value, flags).is_ok())
                }
            }
        }
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            name: Some(self.name.clone()),
            controls: Control::ALL.map(|c| self.read(c)),
        }
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        unsafe {
            let _ = self.source.Shutdown();
        }
    }
}

fn control_thread(rx: Receiver<Command>, on_snapshot: impl Fn(Snapshot)) {
    if !init_media_foundation() {
        on_snapshot(Snapshot::default());
        return;
    }
    let mut device: Option<Device> = None;
    let mut last: Option<Snapshot> = None;
    let mut publish = |device: &Option<Device>| {
        let snap = device.as_ref().map(Device::snapshot).unwrap_or_default();
        if last.as_ref() != Some(&snap) {
            on_snapshot(snap.clone());
            last = Some(snap);
        }
    };

    loop {
        if device.is_none() {
            device = Device::open();
            if let Some(d) = &device {
                eprintln!("[camera] controls attached to {} ({})", d.name, d.link);
            }
        }
        publish(&device);

        // Wait for commands; refresh every 2 s so changes made elsewhere (Camera Hub, hot-plug)
        // show up and a disconnected camera gets re-detected.
        let first = match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(cmd) => cmd,
            Err(RecvTimeoutError::Timeout) => {
                if let Some(d) = &device
                    && d.snapshot().controls.iter().all(|c| !c.supported)
                {
                    device = None; // unplugged
                }
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => return,
        };
        // Coalesce a burst of slider moves: keep only the latest value per control.
        let mut values: [Option<f32>; 5] = [None; 5];
        let mut autos: [Option<bool>; 5] = [None; 5];
        let mut reset = false;
        let mut take = |cmd: Command| match cmd {
            Command::SetValue(c, v) => values[c as usize] = Some(v),
            Command::SetAuto(c, a) => autos[c as usize] = Some(a),
            Command::Reset => reset = true,
        };
        take(first);
        while let Ok(cmd) = rx.try_recv() {
            take(cmd);
        }
        let Some(d) = &device else { continue };
        let mut failed = false;
        if reset {
            for c in Control::ALL {
                let info = d.read(c);
                if info.supported {
                    failed |= !d.write(c, info.default, info.has_auto);
                }
            }
        }
        for c in Control::ALL {
            let info = d.read(c);
            if !info.supported {
                continue;
            }
            if let Some(norm) = values[c as usize] {
                // Moving a slider takes the control out of auto.
                failed |= !d.write(c, info.from_norm(norm), false);
            }
            if let Some(auto) = autos[c as usize] {
                let current = d.read(c);
                failed |= !d.write(c, current.value, auto && current.has_auto);
            }
        }
        if failed {
            eprintln!("[camera] a control write failed; reopening device");
            device = None;
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Preview thread

const PREVIEW_TARGET_WIDTH: u32 = 640;

/// How long the preview waits between pictures. Longer while another window is in use.
pub static PICTURE_EVERY_MS: AtomicU32 = AtomicU32::new(33);

/// Set once a camera's own pictures turn out to be unreadable, so Windows converts them instead.
static CONVERT: AtomicBool = AtomicBool::new(false);

/// Preview through WinRT `MediaCapture` in `SharedReadOnly` mode. multicat only *watches* the
/// camera stream and never takes control of it, so OBS / Discord can always open the camera,
/// whichever app started first. (An exclusive Media Foundation reader would lock them out.)
struct Preview {
    capture: MediaCapture,
    reader: MediaFrameReader,
    /// Pictures arrive the way the camera sends them. Having Windows convert all 60 a second cost
    /// half a processor core; making the few that are shown small here costs almost nothing.
    raw: bool,
}

fn fail(message: &str) -> windows::core::Error {
    windows::core::Error::new(windows::Win32::Foundation::E_FAIL, message)
}

impl Preview {
    fn open() -> windows::core::Result<Self> {
        // Pick the Facecam's source group (or the first camera with a color stream).
        let groups = MediaFrameSourceGroup::FindAllAsync()?.join()?;
        let mut chosen = None;
        for i in 0..groups.Size()? {
            let group = groups.GetAt(i)?;
            let infos = group.SourceInfos()?;
            let mut has_color = false;
            for j in 0..infos.Size()? {
                has_color |= infos.GetAt(j)?.SourceKind()? == MediaFrameSourceKind::Color;
            }
            if !has_color {
                continue;
            }
            let facecam = is_facecam(&group.DisplayName()?.to_string(), &group.Id()?.to_string());
            if facecam || chosen.is_none() {
                chosen = Some(group);
                if facecam {
                    break;
                }
            }
        }
        let group = chosen.ok_or_else(|| fail("no camera"))?;

        let settings = MediaCaptureInitializationSettings::new()?;
        settings.SetSourceGroup(&group)?;
        settings.SetSharingMode(MediaCaptureSharingMode::SharedReadOnly)?;
        settings.SetStreamingCaptureMode(StreamingCaptureMode::Video)?;
        settings.SetMemoryPreference(MediaCaptureMemoryPreference::Cpu)?;
        let capture = MediaCapture::new()?;
        capture.InitializeWithSettingsAsync(&settings)?.join()?;

        let mut color = None;
        let sources = capture.FrameSources()?;
        let it = sources.First()?;
        while it.HasCurrent()? {
            let source = it.Current()?.Value()?;
            if source.Info()?.SourceKind()? == MediaFrameSourceKind::Color {
                color = Some(source);
                break;
            }
            it.MoveNext()?;
        }
        let source = color.ok_or_else(|| fail("no color stream"))?;

        let known = source
            .CurrentFormat()
            .and_then(|f| f.Subtype())
            .is_ok_and(|kind| Packing::of(&kind.to_string()).is_some());
        if known && !CONVERT.load(Ordering::Relaxed) {
            let reader = capture.CreateFrameReaderAsync(&source)?.join()?;
            return Self::begin(capture, reader, true);
        }

        // Ask the reader for small BGRA pictures: sharp enough for the card, cheap to copy.
        let (w, h) = source
            .CurrentFormat()
            .and_then(|f| {
                let v = f.VideoFormat()?;
                Ok((v.Width()?, v.Height()?))
            })
            .unwrap_or((1920, 1080));
        let out_w = PREVIEW_TARGET_WIDTH.min(w.max(2));
        let out_h = ((u64::from(h) * u64::from(out_w) / u64::from(w.max(1))) as u32 & !1).max(2);
        let reader = capture
            .CreateFrameReaderWithSubtypeAndSizeAsync(
                &source,
                &MediaEncodingSubtypes::Bgra8()?,
                BitmapSize { Width: out_w, Height: out_h },
            )?
            .join()?;
        Self::begin(capture, reader, false)
    }

    fn begin(
        capture: MediaCapture,
        reader: MediaFrameReader,
        raw: bool,
    ) -> windows::core::Result<Self> {
        reader.SetAcquisitionMode(MediaFrameReaderAcquisitionMode::Realtime)?;
        let status = reader.StartAsync()?.join()?;
        if status != MediaFrameReaderStartStatus::Success {
            return Err(fail(&format!("frame reader start status {}", status.0)));
        }
        Ok(Self { capture, reader, raw })
    }

    /// The newest frame, if a new one has arrived.
    fn latest(&self) -> Option<slint::SharedPixelBuffer<slint::Rgba8Pixel>> {
        let frame = self.reader.TryAcquireLatestFrame().ok()?;
        if self.raw {
            let picture = raw_picture(&frame).ok().flatten();
            let _ = frame.Close();
            if picture.is_none() {
                CONVERT.store(true, Ordering::Relaxed);
            }
            return picture;
        }
        let result = (|| -> windows::core::Result<Option<_>> {
            let bitmap = frame.VideoMediaFrame()?.SoftwareBitmap()?;
            if bitmap.BitmapPixelFormat()? != BitmapPixelFormat::Bgra8 {
                return Ok(None);
            }
            let (w, h) = (bitmap.PixelWidth()? as u32, bitmap.PixelHeight()? as u32);
            let buffer = bitmap.LockBuffer(BitmapBufferAccessMode::Read)?;
            let plane = buffer.GetPlaneDescription(0)?;
            let reference = buffer.CreateReference()?;
            let access: IMemoryBufferByteAccess = reference.cast()?;
            let mut data = std::ptr::null_mut();
            let mut len = 0u32;
            let out = unsafe {
                access.GetBuffer(&mut data, &mut len)?;
                let bytes = std::slice::from_raw_parts(data, len as usize);
                bgra_to_rgba(
                    bytes.get(plane.StartIndex as usize..).unwrap_or(&[]),
                    w,
                    h,
                    plane.Stride,
                )
            };
            let _ = reference.Close();
            let _ = buffer.Close();
            Ok(out)
        })();
        let _ = frame.Close();
        result.ok().flatten()
    }
}

impl Drop for Preview {
    fn drop(&mut self) {
        if let Ok(stop) = self.reader.StopAsync() {
            let _ = stop.join();
        }
        let _ = self.reader.Close();
        let _ = self.capture.Close();
    }
}

/// How a camera lays out brightness and color.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Packing {
    Uyvy,
    Yuy2,
    Nv12,
}

impl Packing {
    fn of(kind: &str) -> Option<Self> {
        // Windows names some formats, and gives the id of others.
        match kind.trim_matches(['{', '}']).to_ascii_uppercase().as_str() {
            "UYVY" | "59565955-0000-0010-8000-00AA00389B71" => Some(Self::Uyvy),
            "YUY2" | "32595559-0000-0010-8000-00AA00389B71" => Some(Self::Yuy2),
            "NV12" | "3231564E-0000-0010-8000-00AA00389B71" => Some(Self::Nv12),
            _ => None,
        }
    }
}

fn raw_picture(
    frame: &MediaFrameReference,
) -> windows::core::Result<Option<slint::SharedPixelBuffer<slint::Rgba8Pixel>>> {
    let format = frame.Format()?;
    let Some(packing) = Packing::of(&format.Subtype()?.to_string()) else { return Ok(None) };
    if let Ok(bitmap) = frame.VideoMediaFrame().and_then(|f| f.SoftwareBitmap()) {
        let (w, h) = (bitmap.PixelWidth()? as usize, bitmap.PixelHeight()? as usize);
        let buffer = bitmap.LockBuffer(BitmapBufferAccessMode::Read)?;
        let plane = buffer.GetPlaneDescription(0)?;
        let color = if packing == Packing::Nv12 { buffer.GetPlaneDescription(1)? } else { plane };
        let reference = buffer.CreateReference()?;
        let access: IMemoryBufferByteAccess = reference.cast()?;
        let mut data = std::ptr::null_mut();
        let mut len = 0u32;
        let out = unsafe {
            access.GetBuffer(&mut data, &mut len)?;
            let bytes = std::slice::from_raw_parts(data, len as usize);
            if plane.StartIndex < 0 || plane.Stride <= 0 || color.StartIndex < 0 {
                None
            } else {
                shrink(
                    bytes.get(plane.StartIndex as usize..).unwrap_or(&[]),
                    bytes.get(color.StartIndex as usize..).unwrap_or(&[]),
                    packing,
                    (w, h),
                    plane.Stride as usize,
                )
            }
        };
        let _ = reference.Close();
        let _ = buffer.Close();
        return Ok(out);
    }
    let video = format.VideoFormat()?;
    let (w, h) = (video.Width()? as usize, video.Height()? as usize);
    // The memory belongs to this frame, so it has to outlive the reading.
    let holder = frame.BufferMediaFrame()?;
    let buffer = holder.Buffer()?;
    let access: IBufferByteAccess = buffer.cast()?;
    let (start, length) = (unsafe { access.Buffer()? }, buffer.Length()? as usize);
    let bytes = unsafe { std::slice::from_raw_parts(start, length) };
    let pitch = if packing == Packing::Nv12 { w } else { w * 2 };
    let color = if packing == Packing::Nv12 { bytes.get(pitch * h..).unwrap_or(&[]) } else { bytes };
    let out = shrink(bytes, color, packing, (w, h), pitch);
    drop(holder);
    Ok(out)
}

/// Makes a camera's picture small, about `PREVIEW_TARGET_WIDTH` wide, and turns it into RGBA.
fn shrink(
    luma: &[u8],
    color: &[u8],
    packing: Packing,
    (w, h): (usize, usize),
    pitch: usize,
) -> Option<slint::SharedPixelBuffer<slint::Rgba8Pixel>> {
    let step = (w / PREVIEW_TARGET_WIDTH as usize).max(1);
    let (out_w, out_h) = (w / step, h / step);
    let nv12 = packing == Packing::Nv12;
    let color_rows = if nv12 { h / 2 } else { h };
    if out_w == 0
        || out_h == 0
        || pitch < if nv12 { w } else { w * 2 }
        || luma.len() < pitch * h
        || color.len() < pitch * color_rows
    {
        return None;
    }
    // Where brightness starts and how far apart it is, then blue and red within two pixels.
    let (first, wide, blue, red) = match packing {
        Packing::Uyvy => (1, 2, 0, 2),
        Packing::Yuy2 => (0, 2, 1, 3),
        Packing::Nv12 => (0, 1, 0, 1),
    };
    // HD cameras use one set of color weights, smaller pictures the older one.
    let (rv, gu, gv, bu) = if h >= 720 { (459, 55, 136, 541) } else { (409, 100, 208, 516) };
    let mut out = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(out_w as u32, out_h as u32);
    let next = usize::from(step > 1);
    for (y, line) in out.make_mut_slice().chunks_exact_mut(out_w).enumerate() {
        let top = y * step;
        let a = &luma[top * pitch..][..pitch];
        let b = &luma[(top + next) * pitch..][..pitch];
        let c = &color[if nv12 { (top / 2).min(color_rows - 1) } else { top } * pitch..][..pitch];
        for (x, pixel) in line.iter_mut().enumerate() {
            let left = x * step;
            let (p, q) = (left * wide + first, (left + next) * wide + first);
            // Four neighbours together, so fine detail doesn't shimmer.
            let light = i32::from(a[p]) + i32::from(a[q]) + i32::from(b[p]) + i32::from(b[q]);
            let pair = (left & !1) * wide;
            let (Some(&u), Some(&v)) = (c.get(pair + blue), c.get(pair + red)) else { continue };
            let (u, v) = (i32::from(u) - 128, i32::from(v) - 128);
            let light = (light - 64) * 298 / 4 + 128;
            let byte = |value: i32| (value >> 8).clamp(0, 255) as u8;
            *pixel = slint::Rgba8Pixel {
                r: byte(light + rv * v),
                g: byte(light - gu * u - gv * v),
                b: byte(light + bu * u),
                a: 255,
            };
        }
    }
    Some(out)
}

fn bgra_to_rgba(
    bytes: &[u8],
    width: u32,
    height: u32,
    stride: i32,
) -> Option<slint::SharedPixelBuffer<slint::Rgba8Pixel>> {
    let (w, h) = (width as usize, height as usize);
    let pitch = stride.unsigned_abs() as usize;
    if w == 0 || h == 0 || pitch < w * 4 || bytes.len() < pitch * h {
        return None;
    }
    let mut out = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(width, height);
    let pixels = out.make_mut_slice();
    for y in 0..h {
        // Negative stride = bottom-up image.
        let src_row = if stride < 0 { h - 1 - y } else { y };
        let row = &bytes[src_row * pitch..src_row * pitch + w * 4];
        for (dst, src) in pixels[y * w..(y + 1) * w].iter_mut().zip(row.chunks_exact(4)) {
            *dst = slint::Rgba8Pixel { r: src[2], g: src[1], b: src[0], a: 255 };
        }
    }
    Some(out)
}

fn preview_thread(
    gate: Arc<PreviewGate>,
    on_preview: impl Fn(PreviewEvent),
    frame_free: Arc<AtomicBool>,
) {
    if !init_media_foundation() {
        return;
    }
    let wanted = || *gate.wanted.lock().unwrap_or_else(|e| e.into_inner());
    // Sleep until the preview is toggled, or `timeout` passes. Returns the current wish.
    let wait = |timeout: Option<Duration>| {
        let guard = gate.wanted.lock().unwrap_or_else(|e| e.into_inner());
        let start = *guard;
        let guard = match timeout {
            Some(t) => {
                gate.changed
                    .wait_timeout_while(guard, t, |w| *w == start)
                    .unwrap_or_else(|e| e.into_inner())
                    .0
            }
            None => gate.changed.wait_while(guard, |w| !*w).unwrap_or_else(|e| e.into_inner()),
        };
        *guard
    };

    loop {
        if !wanted() {
            on_preview(PreviewEvent::Off);
            wait(None);
            continue;
        }
        on_preview(PreviewEvent::Starting);
        let preview = match Preview::open() {
            Ok(p) => p,
            Err(err) => {
                eprintln!("[camera] preview open failed: {err}");
                on_preview(PreviewEvent::Napping);
                wait(Some(Duration::from_secs(3)));
                continue;
            }
        };
        let mut last_frame = Instant::now();
        let mut napping = false;
        while wanted() {
            if let Some(frame) = preview.latest() {
                last_frame = Instant::now();
                napping = false;
                if frame_free.swap(false, Ordering::AcqRel) {
                    on_preview(PreviewEvent::Frame(frame));
                }
                let pause = PICTURE_EVERY_MS.load(Ordering::Relaxed).saturating_sub(4);
                std::thread::sleep(Duration::from_millis(pause.into()));
            } else if preview.raw && CONVERT.load(Ordering::Relaxed) {
                break;
            } else {
                let quiet = last_frame.elapsed();
                if quiet > Duration::from_secs(3) && !napping {
                    // No frames: the camera is held by an app that isn't streaming, or is gone.
                    on_preview(PreviewEvent::Napping);
                    napping = true;
                }
                if quiet > Duration::from_secs(12) {
                    break; // reopen, in case the device was reset or replugged
                }
                std::thread::sleep(Duration::from_millis(15));
            }
        }
        drop(preview);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn norm_round_trips_and_snaps_to_step() {
        let info = ControlInfo {
            supported: true,
            min: 2800,
            max: 7500,
            step: 10,
            value: 5000,
            ..Default::default()
        };
        let n = info.norm();
        assert_eq!(info.from_norm(n), 5000);
        assert_eq!(info.from_norm(0.0), 2800);
        assert_eq!(info.from_norm(1.0), 7500);
        assert_eq!(info.from_norm(0.50123) % 10, 0);
    }

    #[test]
    fn bottom_up_frames_are_flipped() {
        // 1x2 image, bottom-up: first row in memory is the bottom pixel.
        let bytes = [1, 2, 3, 0, 4, 5, 6, 0];
        let frame = bgra_to_rgba(&bytes, 1, 2, -4).unwrap();
        let px = frame.as_slice();
        assert_eq!((px[0].r, px[0].g, px[0].b), (6, 5, 4));
        assert_eq!((px[1].r, px[1].g, px[1].b), (3, 2, 1));
    }

    /// Needs a real camera. Run while another app (Camera, OBS, Discord) is streaming from it:
    /// `cargo test --bin multicat camera_hardware -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn camera_hardware_controls_apply_while_busy() {
        assert!(init_media_foundation());
        let device = Device::open().expect("no camera found");
        println!("device: {} ({})", device.name, device.link);
        for c in Control::ALL {
            println!("{c:?}: {:?}", device.read(c));
        }

        // Preview should fail to stream if another app holds the camera.
        // Shared preview should still see frames while another app streams.
        let preview_result = Preview::open().map(|p| {
            let start = Instant::now();
            while start.elapsed() < Duration::from_secs(4) {
                if let Some(frame) = p.latest() {
                    return Some((frame.width(), frame.height()));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            None
        });
        println!("shared preview while busy: {preview_result:?}");

        // Controls must still apply.
        let before = device.read(Control::Brightness);
        assert!(before.supported, "brightness not supported");
        let target = if before.value > before.min {
            before.min + (before.max - before.min) / 4
        } else {
            before.max / 2
        };
        assert!(device.write(Control::Brightness, target, false), "write failed");
        let after = device.read(Control::Brightness);
        println!("brightness {} -> {} (wanted {target})", before.value, after.value);
        assert_eq!(after.value, target);
        assert!(device.write(Control::Brightness, before.value, before.auto));
    }

    #[test]
    fn shrinks_every_camera_layout_to_the_same_colors() {
        // Mid red at 1280x720: brightness 63, blue 102, red 240.
        let (w, h) = (1280usize, 720usize);
        let packed = |four: [u8; 4]| four.repeat(w / 2 * h);
        let uyvy = packed([102, 63, 240, 63]);
        let yuy2 = packed([63, 102, 63, 240]);
        let light = vec![63u8; w * h];
        let color = [102u8, 240].repeat(w / 2 * h / 2);
        let pictures = [
            shrink(&uyvy, &uyvy, Packing::Uyvy, (w, h), w * 2),
            shrink(&yuy2, &yuy2, Packing::Yuy2, (w, h), w * 2),
            shrink(&light, &color, Packing::Nv12, (w, h), w),
        ]
        .map(Option::unwrap);
        for picture in &pictures {
            assert_eq!((picture.width(), picture.height()), (640, 360));
            assert_eq!(picture.as_slice(), pictures[0].as_slice());
        }
        let red = pictures[0].as_slice()[1000];
        assert!(red.r > 245 && red.g < 10 && red.b < 10, "{red:?}");
        assert!(shrink(&uyvy[..100], &uyvy, Packing::Uyvy, (w, h), w * 2).is_none());
        assert_eq!(Packing::of("{59565955-0000-0010-8000-00AA00389B71}"), Some(Packing::Uyvy));
        assert_eq!(Packing::of("MJPG"), None);
    }

    /// Needs a real camera. Counts pictures and processor time; nothing is kept or shown.
    #[test]
    #[ignore]
    fn camera_hardware_preview_cost() {
        use windows::Win32::Foundation::FILETIME;
        use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
        let cpu = || {
            let [mut a, mut b, mut kernel, mut user] = [FILETIME::default(); 4];
            unsafe { GetProcessTimes(GetCurrentProcess(), &mut a, &mut b, &mut kernel, &mut user) }
                .unwrap();
            [kernel, user]
                .map(|t| (u64::from(t.dwHighDateTime) << 32) + u64::from(t.dwLowDateTime))
                .iter()
                .sum::<u64>() as f64
                / 1e7
        };
        assert!(init_media_foundation());
        for convert in [true, false] {
            CONVERT.store(convert, Ordering::Relaxed);
            let preview = Preview::open().expect("no camera");
            std::thread::sleep(Duration::from_secs(1));
            let (start, used, mut shown) = (Instant::now(), cpu(), 0);
            while start.elapsed() < Duration::from_secs(5) {
                shown += usize::from(preview.latest().is_some());
                std::thread::sleep(Duration::from_millis(29));
            }
            let cores = (cpu() - used) / start.elapsed().as_secs_f64();
            println!("converted by Windows: {convert}, {shown} pictures, {cores:.3} cores");
            assert_eq!(CONVERT.load(Ordering::Relaxed), convert, "raw pictures were unreadable");
            assert!(shown > 50);
        }
    }

    #[test]
    fn facecam_is_matched_by_name_or_usb_id() {
        assert!(is_facecam("Elgato Facecam", ""));
        assert!(is_facecam("USB Video", r"\\?\usb#vid_0fd9&pid_0078&mi_00#..."));
        assert!(!is_facecam("Integrated Camera", r"\\?\usb#vid_04f2&pid_b6d0"));
    }
}
