//! Connects `crate::camera` to the CameraState global on the main window.

use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use slint::{ComponentHandle, Image, ModelRc, SharedString, VecModel};

use super::{CamControl, CameraState, MainWindow};
use crate::camera::{Camera, Control, ControlInfo, PreviewEvent, Snapshot};

const PREVIEW_OFF: i32 = 0;
const PREVIEW_STARTING: i32 = 1;
const PREVIEW_LIVE: i32 = 2;
const PREVIEW_NAPPING: i32 = 3;

pub(super) fn wire(window: &MainWindow) {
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
        let weak = weak.clone();
        let free = free.clone();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(win) = weak.upgrade() else {
                free.store(true, Ordering::Release);
                return;
            };
            let cs = win.global::<CameraState>();
            match event {
                PreviewEvent::Off => cs.set_preview_state(PREVIEW_OFF),
                PreviewEvent::Starting => cs.set_preview_state(PREVIEW_STARTING),
                PreviewEvent::Napping => cs.set_preview_state(PREVIEW_NAPPING),
                PreviewEvent::Frame(buffer) => {
                    cs.set_frame(Image::from_rgba8(buffer));
                    cs.set_preview_state(PREVIEW_LIVE);
                    free.store(true, Ordering::Release);
                }
            }
        });
    };

    let camera = Rc::new(Camera::start(on_snapshot, on_preview, frame_free));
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
