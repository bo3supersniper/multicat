//! Connects `crate::camera` to the CameraState global on the main window.

use std::rc::Rc;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use slint::{ComponentHandle, Image, ModelRc, SharedString, VecModel};

use super::{CamControl, CameraState, MainWindow};
use crate::camera::{Camera, Control, ControlInfo, PreviewEvent, Snapshot};

const PREVIEW_OFF: i32 = 0;
const PREVIEW_STARTING: i32 = 1;
const PREVIEW_LIVE: i32 = 2;
const PREVIEW_NAPPING: i32 = 3;

type Picture = slint::SharedPixelBuffer<slint::Rgba8Pixel>;
/// The newest picture, waiting for the window to be drawn anyway.
static WAITING: Mutex<Option<Picture>> = Mutex::new(None);

/// Shows the newest camera picture together with the meters, so both cost one redraw.
pub(super) fn show_waiting(window: &MainWindow, frame_free: &AtomicBool) {
    let waiting = WAITING.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(picture) = waiting {
        let cs = window.global::<CameraState>();
        cs.set_frame(Image::from_rgba8(picture));
        if cs.get_preview_on() {
            cs.set_preview_state(PREVIEW_LIVE);
        }
        frame_free.store(true, Ordering::Release);
    }
}

pub(super) fn wire(window: &MainWindow) -> Arc<AtomicBool> {
    let cs = window.global::<CameraState>();
    publish(window, &Snapshot::default());

    let frame_free = Arc::new(AtomicBool::new(true));

    let weak = window.as_weak();
    let on_snapshot = move |snap: Snapshot| {
        let weak = weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(win) = weak.upgrade() {
                publish(&win, &snap);
            }
        });
    };

    let weak = window.as_weak();
    let free = frame_free.clone();
    let on_preview = move |event: PreviewEvent| {
        let event = match event {
            PreviewEvent::Frame(picture) => {
                *WAITING.lock().unwrap_or_else(|e| e.into_inner()) = Some(picture);
                return;
            }
            event => event,
        };
        // A picture from before the change no longer counts.
        WAITING.lock().unwrap_or_else(|e| e.into_inner()).take();
        free.store(true, Ordering::Release);
        let weak = weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(win) = weak.upgrade() else { return };
            let cs = win.global::<CameraState>();
            match event {
                PreviewEvent::Off => cs.set_preview_state(PREVIEW_OFF),
                PreviewEvent::Starting => cs.set_preview_state(PREVIEW_STARTING),
                PreviewEvent::Napping => cs.set_preview_state(PREVIEW_NAPPING),
                PreviewEvent::Frame(_) => {}
            }
        });
    };

    let camera = Rc::new(Camera::start(on_snapshot, on_preview, frame_free.clone()));
    camera.set_preview(cs.get_preview_on());

    let cam = camera.clone();
    cs.on_set_value(move |index, norm| {
        if let Some(control) = Control::from_index(index) {
            cam.set_value(control, norm);
        }
    });
    let cam = camera.clone();
    cs.on_set_auto(move |index, auto| {
        if let Some(control) = Control::from_index(index) {
            cam.set_auto(control, auto);
        }
    });
    let cam = camera.clone();
    cs.on_set_preview(move |on| cam.set_preview(on));
    cs.on_reset(move || camera.reset());
    frame_free
}

fn publish(window: &MainWindow, snap: &Snapshot) {
    let cs = window.global::<CameraState>();
    cs.set_found(snap.name.is_some());
    if let Some(name) = &snap.name {
        cs.set_device_name(SharedString::from(name.as_str()));
    }
    let rows: Vec<CamControl> = Control::ALL
        .iter()
        .zip(snap.controls.iter())
        .map(|(&control, info)| CamControl {
            supported: info.supported,
            has_auto: info.has_auto,
            has_manual: info.has_manual,
            auto: info.auto,
            value: info.norm(),
            label: SharedString::from(label(control, info)),
        })
        .collect();
    let visible: Vec<i32> =
        (0..rows.len()).filter(|&i| rows[i].supported).map(|i| i as i32).collect();
    cs.set_controls(ModelRc::new(VecModel::from(rows)));
    cs.set_visible(ModelRc::new(VecModel::from(visible)));
}

fn percent(info: &ControlInfo) -> String {
    format!("{}%", (info.norm() * 100.0).round() as i32)
}

pub(crate) fn label(control: Control, info: &ControlInfo) -> String {
    if !info.supported {
        return String::new();
    }
    let v = info.value;
    match control {
        // DirectShow exposure is log2(seconds): -7 means 1/128 s.
        Control::Exposure if info.min < 0 || info.max <= 10 => {
            if v < 0 {
                format!("1/{} s", 1u32 << (-v).min(16))
            } else {
                format!("{} s", 1u32 << v.min(16))
            }
        }
        // Some drivers report absolute exposure in 100 µs units instead.
        Control::Exposure => format!("{:.1} ms", v as f32 / 10.0),
        Control::WhiteBalance if info.min >= 1000 => format!("{v} K"),
        Control::Zoom if info.min > 0 => format!("{:.1}×", v as f32 / info.min as f32),
        _ => percent(info),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(min: i32, max: i32, value: i32) -> ControlInfo {
        ControlInfo {
            supported: true,
            min,
            max,
            step: 1,
            value,
            ..Default::default()
        }
    }

    #[test]
    fn labels_use_camera_units() {
        assert_eq!(label(Control::Exposure, &info(-11, -1, -7)), "1/128 s");
        assert_eq!(label(Control::Exposure, &info(3, 2047, 156)), "15.6 ms");
        assert_eq!(label(Control::WhiteBalance, &info(2800, 7500, 5000)), "5000 K");
        assert_eq!(label(Control::Zoom, &info(100, 400, 200)), "2.0×");
        assert_eq!(label(Control::Brightness, &info(0, 255, 255)), "100%");
    }
}
