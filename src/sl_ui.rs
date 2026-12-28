use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::{Duration, Instant};

use raw_window_handle::HasWindowHandle;
use slint::{
    CloseRequestResponse, Color, ComponentHandle, Image, Model, ModelRc, SharedString, Timer,
    TimerMode, VecModel,
};

use crate::app_icons::AppIconCache;
use crate::driver_mix::{self, Bus};
use crate::edit_virtual_channel;
use crate::level::Level;
use crate::plugins::RackCommand;
use crate::wave3::Field;
use crate::{
    DeviceChange, DeviceDialog, Mixer, apply_channel_level, apply_speech, audio, config,
    deck_profile, preset, sound_check, tray, wave3, wave3_firmware,
};

slint::include_modules!();

pub(crate) mod effects;
mod library;

#[path = "vdev/ui.rs"]
mod virtual_ui;

#[path = "camera_ui.rs"]
mod camera_ui;

/// multicat: About sheet data (credits OpenWave and shows its MIT license).
fn wire_about(window: &MainWindow) {
    let about = window.global::<AboutState>();
    about.set_version(env!("CARGO_PKG_VERSION").into());
    about.set_upstream_version("0.1.1".into());
    about.set_license_text(include_str!("../LICENSE").trim().into());
    about.on_open_url(|url| {
        if url.starts_with("https://") {
            let _ = crate::updater::open_url(&url);
        }
    });
}

use audio::BUFFER_OPTIONS as BUFFER_OPTIONS_MS;

fn channel_tint(raw_name: &str) -> (u8, u8, u8) {
    match raw_name {
        "Mic In" => (0x25, 0x63, 0xeb),
        "System" => (0x38, 0xbd, 0xf8), // multicat: sky instead of slate, so it isn't grey
        "Game" => (0xef, 0x44, 0x44),
        "Voice Chat" => (0xea, 0xb3, 0x08),
        "Music" => (0xec, 0x48, 0x99),
        "Browser" => (0x8b, 0x5c, 0xf6),
        "SFX" => (0xf9, 0x73, 0x16),
        "Aux 1" => (0x22, 0xc5, 0x5e),
        _ => (0x06, 0xb6, 0xd4),
    }
}

fn channel_icon(icons: &Icons<'_>, raw_name: &str) -> Image {
    match raw_name {
        "Mic In" => icons.get_mic(),
        "System" => icons.get_monitor(),
        "Game" => icons.get_gamepad_2(),
        "Voice Chat" => icons.get_messages_square(),
        "Music" => icons.get_music(),
        "Browser" => icons.get_globe(),
        "SFX" => icons.get_sparkles(),
        "Aux 1" => icons.get_radio(),
        _ => icons.get_tv(),
    }
}

#[inline]
fn linear_to_meter(peak: f32) -> f32 {
    if peak <= 1e-6 {
        return 0.0;
    }
    let db = 20.0 * peak.log10();
    ((db + 60.0) / 60.0).clamp(0.0, 1.0)
}

const METER_ATTACK_SECS: f32 = 0.018;
const METER_RELEASE_SECS: f32 = 0.260;
const PEAK_RELEASE_SECS: f32 = 0.420;
const FULL_SYNC_INTERVAL_MS: u64 = 80;
const APPS_REFRESH_MS: u64 = 1_500;

struct DeviceMenu<T, const N: usize = 1> {
    items: Option<Arc<[T]>>,
    labels: [Rc<VecModel<SharedString>>; N],
}

impl<T, const N: usize> DeviceMenu<T, N> {
    fn new(defaults: [&str; N]) -> Self {
        Self {
            items: None,
            labels: defaults.map(|s| Rc::new(VecModel::from(vec![SharedString::from(s)]))),
        }
    }

    fn sync(&mut self, current: Option<&Arc<[T]>>, label: impl Fn(&T) -> &str) {
        match (&self.items, current) {
            (None, None) => return,
            (Some(old), Some(new)) if Arc::ptr_eq(old, new) => return,
            _ => self.items = current.cloned(),
        }
        let items = self.items.as_deref().unwrap_or_default();
        for (i, item) in items.iter().enumerate() {
            let name = label(item);
            if self.labels[0].row_data(i + 1).is_some_and(|s| s == name) {
                continue;
            }
            let text = SharedString::from(name);
            for model in &self.labels {
                if model.row_count() > i + 1 {
                    model.set_row_data(i + 1, text.clone());
                } else {
                    model.push(text.clone());
                }
            }
        }
        for model in &self.labels {
            for i in (items.len() + 1..model.row_count()).rev() {
                model.remove(i);
            }
        }
    }

    fn get(&self, index: i32) -> Option<&T> {
        self.items.as_ref()?.get((index as usize).checked_sub(1)?)
    }

    fn index(&self, matches: impl Fn(&T) -> bool) -> i32 {
        self.items
            .as_deref()
            .unwrap_or_default()
            .iter()
            .position(matches)
            .map_or(0, |i| (i + 1) as i32)
    }
}

#[test]
fn device_menus_reuse_labels_and_follow_displayed_ids() {
    let mut menu = DeviceMenu::new(["Windows default", "Off"]);
    let devices: Arc<[_]> = [(1, "Speakers"), (2, "Headset")].into();
    menu.sync(Some(&devices), |d| d.1);
    menu.sync(Some(&devices.clone()), |_| panic!("unchanged list rebuilt"));
    assert_eq!(menu.index(|d| d.0 == 2), 2);
    assert_eq!(menu.index(|d| d.0 == 1), 1);
    assert_eq!(menu.labels[0].row_data(0).unwrap(), "Windows default");
    assert_eq!(menu.labels[1].row_data(0).unwrap(), "Off");
    let replacement: Arc<[_]> = [(3, "Speakers"), (1, "Renamed")].into();
    assert_eq!(menu.get(1).unwrap().0, 1);
    menu.sync(Some(&replacement), |d| d.1);
    assert_eq!(menu.get(1).unwrap().0, 3);
    assert_eq!(menu.index(|d| d.0 == 1), 2);
    assert_eq!(menu.index(|d| d.0 == 2), 0);
    for model in &menu.labels {
        assert_eq!(model.row_data(2).unwrap(), "Renamed");
    }
    menu.sync(None, |_| unreachable!());
    assert!(menu.labels.iter().all(|model| model.row_count() == 1));
    assert!(menu.get(0).is_none() && menu.get(1).is_none());
}

struct UiModels {
    channels: Rc<VecModel<ChannelRow>>,
    channel_apps: [ChannelApps; driver_mix::CHANNELS.len()],
    virtual_channels: HashMap<String, VirtualChannelUi>,
    outputs: DeviceMenu<audio::AudioEndpoint, 2>,
    captures: DeviceMenu<audio::AudioEndpoint>,
    devices: DeviceMenu<wave3::DeviceSummary>,
    custom_mixes: Rc<VecModel<VirtualDeviceRow>>,
    custom_levels: Rc<VecModel<MatrixLevel>>,
    custom_output_indices: Rc<VecModel<i32>>,
    profile_revision: u64,
    vsts: Rc<VecModel<VstRow>>,
    app_columns: Rc<VecModel<AppColumnRow>>,
    apps: Rc<VecModel<AppSessionRow>>,
    order: Rc<VecModel<i32>>,
    all_order: Rc<VecModel<i32>>,
    app_counts: Rc<VecModel<i32>>,
    sc_waveform: Rc<VecModel<f32>>,
    sc_state: sound_check::State,
    sc_bars: [f32; sound_check::WAVEFORM_BARS],
    displayed_apps: Option<Rc<crate::app_routing::State>>,
    apps_dirty: bool,
    displayed_latency: Option<audio::Latency>,
    last_banner_err: Option<String>,
    toast_until: Option<Instant>,
    ch_meters: [StereoMeter; driver_mix::CHANNELS.len()],
    mix_meters: [[f32; 2]; 2],
    last_full_sync: Option<Instant>,
    last_meter_tick: Option<Instant>,
    last_apps_refresh: Option<Instant>,
    last_page: Option<Page>,
    last_perch_look: Option<Instant>,
}

#[derive(Default)]
struct VirtualChannelUi {
    index: usize,
    apps: ChannelApps,
    meter: StereoMeter,
}

#[derive(Default)]
struct ChannelApps {
    source: Weak<crate::app_routing::State>,
    rows: Rc<VecModel<AppIconItem>>,
    extra: i32,
}

#[derive(Clone, Copy, Default)]
struct StereoMeter {
    levels: [f32; 2],
    peaks: [f32; 2],
    published: [f32; 4],
    hold: [Option<Instant>; 2],
}

impl UiModels {
    fn displayed_app(&self, index: usize) -> Option<&crate::app_routing::Application> {
        self.displayed_apps.as_ref()?.applications.get(index)
    }

    fn new(window: &MainWindow) -> Self {
        let channels = Rc::new(VecModel::<ChannelRow>::default());
        let channel_apps = Default::default();
        let outputs = DeviceMenu::new(["Windows default", "Off"]);
        let captures = DeviceMenu::new(["None"]);
        let devices = DeviceMenu::new(["Auto"]);
        let vsts = Rc::new(VecModel::<VstRow>::default());
        let app_columns = Rc::new(VecModel::<AppColumnRow>::default());
        let apps = Rc::new(VecModel::<AppSessionRow>::default());
        let sc_waveform = Rc::new(VecModel::from(vec![0.0_f32; sound_check::WAVEFORM_BARS]));

        let ms = window.global::<MixerState>();
        let custom_mixes = Rc::new(VecModel::default());
        let custom_levels = Rc::new(VecModel::default());
        let custom_output_indices = Rc::new(VecModel::default());
        ms.set_custom_mixes(ModelRc::from(custom_mixes.clone()));
        ms.set_custom_levels(ModelRc::from(custom_levels.clone()));
        ms.set_custom_output_indices(ModelRc::from(custom_output_indices.clone()));
        ms.set_channels(ModelRc::from(channels.clone()));
        let order = Rc::new(VecModel::default());
        let all_order = Rc::new(VecModel::default());
        let app_counts = Rc::new(VecModel::default());
        ms.set_order(ModelRc::from(order.clone()));
        ms.set_all_order(ModelRc::from(all_order.clone()));
        window.global::<AppsState>().set_counts(ModelRc::from(app_counts.clone()));
        ms.set_output_options(ModelRc::from(outputs.labels[0].clone()));
        ms.set_stream_output_options(ModelRc::from(outputs.labels[1].clone()));
        ms.set_capture_options(ModelRc::from(captures.labels[0].clone()));
        let ss = window.global::<SettingsState>();
        ss.set_device_options(ModelRc::from(devices.labels[0].clone()));
        ss.set_app_version(SharedString::from(format!("v{}", env!("CARGO_PKG_VERSION"))));
        window.global::<EffectsState>().set_vsts(ModelRc::from(vsts.clone()));
        let apps_state = window.global::<AppsState>();
        apps_state.set_columns(ModelRc::from(app_columns.clone()));
        apps_state.set_apps(ModelRc::from(apps.clone()));
        window.global::<MicState>().set_sc_waveform(ModelRc::from(sc_waveform.clone()));

        Self {
            channels,
            channel_apps,
            virtual_channels: HashMap::new(),
            outputs,
            captures,
            devices,
            custom_mixes,
            custom_levels,
            custom_output_indices,
            profile_revision: 0,
            vsts,
            app_columns,
            apps,
            order,
            all_order,
            app_counts,
            sc_waveform,
            sc_state: sound_check::State::Empty,
            sc_bars: [0.0; sound_check::WAVEFORM_BARS],
            displayed_apps: None,
            apps_dirty: true,
            displayed_latency: None,
            last_banner_err: None,
            toast_until: None,
            ch_meters: [StereoMeter::default(); driver_mix::CHANNELS.len()],
            mix_meters: [[0.0; 2]; 2],
            last_full_sync: None,
            last_meter_tick: None,
            last_apps_refresh: None,
            last_page: None,
            last_perch_look: None,
        }
    }
}

struct MeterTick {
    now: Instant,
    attack: f32,
    release: f32,
    peak_decay: f32,
}

impl MeterTick {
    fn new(last: &mut Option<Instant>) -> Self {
        let now = Instant::now();
        let dt = last
            .replace(now)
            .map_or(1.0 / 60.0, |prev| now.duration_since(prev).as_secs_f32())
            .clamp(0.001, 0.1);
        Self {
            now,
            attack: 1.0 - (-dt / METER_ATTACK_SECS).exp(),
            release: 1.0 - (-dt / METER_RELEASE_SECS).exp(),
            peak_decay: (-dt / PEAK_RELEASE_SECS).exp(),
        }
    }

    fn smooth(&self, current: &mut [f32; 2], raw: [f32; 2]) {
        for (level, sample) in current.iter_mut().zip(raw) {
            let target = linear_to_meter(sample);
            let alpha = if target >= *level { self.attack } else { self.release };
            *level += (target - *level) * alpha;
            if *level < 0.001 && target < 0.001 {
                *level = 0.0;
            }
        }
    }

    fn update_mix(&self, models: &mut UiModels, levels: &audio::Levels) {
        for (meter, raw) in models.mix_meters.iter_mut().zip(levels.mix_peak) {
            self.smooth(meter, raw);
        }
    }
}

impl StereoMeter {
    fn values(&self) -> [f32; 4] {
        [self.levels[0], self.levels[1], self.peaks[0], self.peaks[1]]
    }

    fn changed(&self, threshold: f32) -> bool {
        self.values()
            .into_iter()
            .zip(self.published)
            .any(|(new, old)| (new >= 1.0) != (old >= 1.0) || (new - old).abs() > threshold)
    }

    fn publish(&mut self, rows: &VecModel<ChannelRow>, index: usize, threshold: f32) {
        if self.changed(threshold)
            && let Some(mut row) = rows.row_data(index)
        {
            self.published = self.values();
            [row.level_l, row.level_r, row.peak_l, row.peak_r] = self.published;
            rows.set_row_data(index, row);
        }
    }

    fn sync_row(&mut self, rows: &VecModel<ChannelRow>, mut row: ChannelRow, threshold: f32) {
        let index = row.index as usize;
        let old = rows.row_data(index);
        if !self.changed(threshold) {
            [row.level_l, row.level_r, row.peak_l, row.peak_r] = self.published;
            if old.as_ref() == Some(&row) {
                return;
            }
        }
        self.published = self.values();
        [row.level_l, row.level_r, row.peak_l, row.peak_r] = self.published;
        if old.is_some() {
            rows.set_row_data(index, row);
        } else {
            rows.push(row);
        }
    }

    fn update(&mut self, tick: &MeterTick, raw: [f32; 2]) {
        if raw == [0.0; 2] && self.levels == [0.0; 2] && self.peaks == [0.0; 2] {
            return;
        }
        tick.smooth(&mut self.levels, raw);
        for (side, peak) in self.peaks.iter_mut().enumerate() {
            let level = linear_to_meter(raw[side]);
            if level >= *peak {
                *peak = level;
                self.hold[side] = Some(tick.now + Duration::from_millis(1200));
            } else if self.hold[side].is_none_or(|until| tick.now >= until) {
                *peak *= tick.peak_decay;
                if *peak < 0.001 {
                    *peak = 0.0;
                }
            }
        }
    }

    fn update_reading(&mut self, tick: &MeterTick, reading: Option<&audio::Reading>) {
        let raw = reading.map_or([0.0; 2], |reading| {
            if reading.stereo_peak[0] > 0.0 || reading.stereo_peak[1] > 0.0 {
                reading.stereo_peak
            } else {
                [reading.peak; 2]
            }
        });
        self.update(tick, raw);
    }
}

#[cfg(test)]
mod meter_tests {
    use super::*;

    #[test]
    fn sound_check_playhead_crosses_each_bar_at_its_midpoint() {
        let count = sound_check::WAVEFORM_BARS as i32;
        for i in 0..count {
            let midpoint = (i as f32 + 0.5) / count as f32;
            assert_eq!(played_bars(midpoint - 0.0001), i);
            assert_eq!(played_bars(midpoint), i + 1);
        }
        assert_eq!(played_bars(1.0), count);
        assert_eq!(played_bars(0.0), 0);
    }

    #[test]
    fn wheel_steps_accumulate_before_the_next_meter_tick() {
        let rows = ModelRc::from(Rc::new(VecModel::from(vec![ChannelRow {
            level_l: 0.75,
            ..Default::default()
        }])));
        let mut config = config::MixerConfig::default();
        for _ in 0..10 {
            config.strips[0].monitor.gain = rows.row_data(0).unwrap().monitor + 0.02;
            publish_channel(&rows, 0, "", &config);
        }
        let row = rows.row_data(0).unwrap();
        assert!((row.monitor - 0.2).abs() < 1e-6);
        assert_eq!(row.level_l, 0.75);
    }

    #[test]
    fn linked_virtual_changes_only_reach_the_matching_row() {
        let rows = ModelRc::from(Rc::new(VecModel::from(vec![ChannelRow {
            virtual_id: "music".into(),
            ..Default::default()
        }])));
        let mut config = config::MixerConfig::default();
        let mix = config.virtual_channel_mix.entry("music".into()).or_default();
        mix.linked = true;
        mix.edit_level(Bus::Monitor, |level| level.gain = 0.25);
        mix.edit_level(Bus::Stream, |level| level.muted = true);
        publish_channel(&rows, 0, "", &config);
        assert_eq!(rows.row_data(0).unwrap().monitor, 0.0);
        publish_channel(&rows, 0, "music", &config);
        let row = rows.row_data(0).unwrap();
        assert_eq!((row.monitor, row.stream), (0.25, 0.25));
        assert!(row.linked && row.monitor_muted && row.stream_muted);
    }

    #[test]
    fn small_changes_accumulate_until_published_and_metadata_stays_current() {
        let rows = VecModel::default();
        let mut meter = StereoMeter::default();
        meter.sync_row(&rows, ChannelRow::default(), 0.002);
        meter.levels = [0.0007, 0.0];
        meter.publish(&rows, 0, 0.001);
        assert_eq!(rows.row_data(0).unwrap().level_l, 0.0);
        meter.levels[0] += 0.0007;
        meter.publish(&rows, 0, 0.001);
        assert_eq!(rows.row_data(0).unwrap().level_l, meter.levels[0]);
        meter.levels[0] += 0.0007;
        let row = ChannelRow { hidden: true, ..Default::default() };
        meter.sync_row(&rows, row, 0.002);
        let row = rows.row_data(0).unwrap();
        assert!(row.hidden);
        assert_eq!(row.level_l, meter.levels[0]);
        assert!(!meter.changed(0.0));
    }

    #[test]
    fn silent_meter_holds_then_releases_peak_and_reacts_to_new_audio() {
        let mut tick = MeterTick::new(&mut None);
        let mut meter = StereoMeter::default();
        meter.update(&tick, [1.0, 0.0]);
        let peak = meter.peaks;
        assert_eq!(peak, [1.0, 0.0]);
        meter.published = meter.values();
        meter.published[2] = 0.9999;
        assert!(meter.changed(0.002));
        tick.now += Duration::from_secs(1);
        meter.update(&tick, [0.0; 2]);
        assert_eq!(meter.peaks, peak);
        tick.now += Duration::from_secs(1);
        for _ in 0..500 {
            meter.update(&tick, [0.0; 2]);
        }
        assert_eq!(meter.values(), [0.0; 4]);
        meter.update(&tick, [0.0, 1.0]);
        assert_eq!(meter.peaks, [0.0, peak[0]]);
    }
}

fn sync_vec_model<T: PartialEq + Clone + 'static>(model: &VecModel<T>, next: &[T]) -> bool {
    let cur_len = model.row_count();
    let new_len = next.len();
    let mut changed = cur_len != new_len;
    let common = cur_len.min(new_len);
    for (i, item) in next.iter().enumerate().take(common) {
        if model.row_data(i).as_ref() != Some(item) {
            changed = true;
            model.set_row_data(i, item.clone());
        }
    }
    if new_len > cur_len {
        for item in &next[cur_len..] {
            model.push(item.clone());
        }
    } else if cur_len > new_len {
        for i in (new_len..cur_len).rev() {
            model.remove(i);
        }
    }
    changed
}

type QuickMixer = RefCell<Option<MiniMixerWindow>>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    Main,
    // On screen, but another window is in use.
    Beside,
    Quick,
    Hidden,
}

impl View {
    fn interval(self, hz: u32) -> Duration {
        let hz = match self {
            // multicat: every picture redraws the whole window, so 30 a second, not the display's rate.
            Self::Main | Self::Quick => hz.min(30),
            Self::Beside => hz.min(10),
            Self::Hidden => return Duration::from_millis(100),
        };
        Duration::from_micros(1_000_000 / u64::from(hz))
    }

    fn configure(self, controls: &audio::Controls, hz: u32) -> Duration {
        let interval = self.interval(hz);
        crate::camera::PICTURE_EVERY_MS
            .store(interval.as_millis() as u32, std::sync::atomic::Ordering::Relaxed);
        controls.set_ui_interval((self != Self::Hidden).then_some(interval), snapshot_ready);
        interval
    }
}

#[test]
fn quick_mixer_caps_polling_and_restores_display_cadence() {
    assert_eq!(View::Main.interval(240), Duration::from_micros(33333));
    assert_eq!(View::Main.interval(24), Duration::from_micros(41666));
    assert_eq!(View::Beside.interval(240), Duration::from_micros(100_000));
    assert_eq!(View::Quick.interval(240), Duration::from_micros(33333));
    assert_eq!(View::Hidden.interval(240), Duration::from_millis(100));
}

fn sync_quick_controls(slot: &QuickMixer, m: &Mixer) {
    if let Some(mini) = slot.borrow().as_ref() {
        let ms = mini.global::<MixerState>();
        publish_master(&ms, Bus::Monitor, &m.config);
        publish_master(&ms, Bus::Stream, &m.config);
        mini.global::<MicState>().set_mic_muted(m.mic_muted());
    }
}

struct ActiveUi {
    window: slint::Weak<MainWindow>,
    quick: std::rc::Weak<QuickMixer>,
    mixer: std::rc::Weak<RefCell<Mixer>>,
}

thread_local! {
    static ACTIVE_UI: RefCell<Option<ActiveUi>> = const { RefCell::new(None) };
}

fn snapshot_ready() {
    let _ = slint::invoke_from_event_loop(|| {
        ACTIVE_UI.with_borrow(|ui| {
            if let Some(ui) = ui
                && let Some(mixer) = ui.mixer.upgrade()
                && mixer.try_borrow().is_ok_and(|m| m.readings.has_pending())
                && let Some(win) = ui.window.upgrade()
            {
                win.global::<WindowActions>().invoke_tick(TrayCommand::None);
            }
        });
    });
}

pub(crate) fn process_deck_input() {
    ACTIVE_UI.with_borrow(|ui| {
        let Some(ui) = ui else { return };
        let Some(mixer) = ui.mixer.upgrade() else { return };
        let Ok(mut m) = mixer.try_borrow_mut() else { return };
        if matches!(m.device_dialog, Some(DeviceDialog::Updating { .. })) {
            return;
        }
        let Some(before) = m.serve_stream_deck() else { return };
        let Some(win) = ui.window.upgrade() else { return };
        let ms = win.global::<MixerState>();
        let rows = ms.get_channels();
        for (index, strip) in m.config.strips.iter().enumerate() {
            if before[index] != [strip.stream, strip.monitor] {
                publish_channel(&rows, index, "", &m.config);
            }
        }
        publish_master(&ms, Bus::Monitor, &m.config);
        publish_master(&ms, Bus::Stream, &m.config);
        ms.set_listen_stream(m.config.audition_stream);
        win.global::<MicState>().set_mic_muted(m.mic_muted());
        if let Some(quick) = ui.quick.upgrade() {
            sync_quick_controls(&quick, &m);
        }
    });
}

fn attach_tray(window: &MainWindow, mixer: &mut Mixer) {
    if mixer.tray.is_none()
        && let Ok(handle) = window.window().window_handle().window_handle()
        && let Some(tray) = tray::Tray::open_raw(handle.as_raw(), window)
    {
        if mixer.hidden_in_tray && tray.has_icon() {
            tray.hide_window();
        }
        mixer.tray = Some(tray);
    }
}

#[cfg(test)]
mod translation_tests;

const LANGUAGES: &[&str] =
    &["", "de", "pl", "fr", "es", "it", "pt", "nl", "sv", "da", "fi", "cs", "tr", "ja", "ko", "zh"];

fn apply_appearance(window: &MainWindow, config: &config::MixerConfig) {
    let theme = window.global::<Theme>();
    let index = theme.get_all().iter().position(|t| t.name.as_str() == config.ui_theme);
    theme.set_index(index.unwrap_or_default() as i32);
    theme.set_reduce_motion(config.ui_reduce_motion);
    let language =
        LANGUAGES.iter().position(|code| *code == config.ui_language).unwrap_or_default();
    window.global::<SettingsState>().set_language(language as i32);
    let _ = slint::select_bundled_translation(LANGUAGES[language]);
}

pub fn run(
    mut mixer: Mixer,
    start_hidden: bool,
    screenshot_dir: Option<PathBuf>,
) -> Result<(), Box<dyn std::error::Error>> {
    let interactive = screenshot_dir.is_none();
    if interactive {
        mixer.apply_config();
        mixer.pending_effects_restore = true;
    }
    let mut prepare = || {
        let driver = crate::elgato_installer::driver_status();
        let first_run = interactive
            && !start_hidden
            && driver != crate::elgato_installer::DriverStatus::Installed
            && config::config_path().is_some_and(|path| !path.is_file());
        let service = interactive && virtual_ui::service_installed();
        mixer.startup = tray::startup_mode().unwrap_or(tray::StartupMode::Off);
        mixer.firmware_images = wave3_firmware::inventory();
        (driver, first_run, service)
    };
    let (window, setup) = std::thread::scope(|scope| {
        let worker =
            std::thread::Builder::new().name("startup".into()).spawn_scoped(scope, &mut prepare);
        (MainWindow::new(), worker.ok().map(|task| task.join()))
    });
    let window = window?;
    let (wave_driver, first_run, service) = match setup {
        Some(result) => result.map_err(|_| "OpenWave startup worker failed")?,
        None => prepare(),
    };
    let mixer = Rc::new(RefCell::new(mixer));
    draw_without_waiting(window.window());
    let mini_window = Rc::new(QuickMixer::default());
    ACTIVE_UI.set(Some(ActiveUi {
        window: window.as_weak(),
        mixer: Rc::downgrade(&mixer),
        quick: Rc::downgrade(&mini_window),
    }));
    let icon_cache = Rc::new(RefCell::new(AppIconCache::default()));
    let models = Rc::new(RefCell::new(UiModels::new(&window)));

    apply_appearance(&window, &mixer.borrow().config);

    {
        let news = crate::updater::features(env!("CARGO_PKG_VERSION"))
            .into_iter()
            .map(|(title, text)| NewsRow { title: title.into(), text: text.into() })
            .collect::<Vec<_>>();
        let state = window.global::<SettingsState>();
        state.set_whats_new(ModelRc::new(VecModel::from(news)));
        let mut m = mixer.borrow_mut();
        if interactive && m.config.seen_version != env!("CARGO_PKG_VERSION") {
            // Someone new to multicat has the welcome screen instead.
            state.set_whats_new_open(!first_run && !start_hidden);
            if !start_hidden {
                m.config.seen_version = env!("CARGO_PKG_VERSION").into();
            }
        }
    }

    {
        let m_drag = mixer.clone();
        let win_weak_drag = window.as_weak();
        let m_close = mixer.clone();
        let actions = window.global::<WindowActions>();
        actions.on_drag_move(move || {
            if let Some(t) = &m_drag.borrow().tray {
                t.begin_drag_move();
            } else if let Some(win) = win_weak_drag.upgrade()
                && let Ok(handle) = win.window().window_handle().window_handle()
            {
                tray::Tray::begin_drag_move_raw(handle.as_raw());
            }
        });
        let win_weak = window.as_weak();
        let previous = std::cell::Cell::new(None);
        actions.on_toggle_compact(move || {
            let Some(win) = win_weak.upgrade() else { return };
            let ui = win.global::<Ui>();
            let window = win.window();
            if let Some(size) = previous.take() {
                ui.set_compact(false);
                window.set_size(size);
            } else {
                previous.set(Some(window.size()));
                window.set_maximized(false);
                ui.set_compact(true);
                window.set_size(slint::LogicalSize::new(360., 460.));
            }
        });
        let win_weak = window.as_weak();
        actions.on_minimize(move || {
            if let Some(win) = win_weak.upgrade() {
                win.window().set_minimized(true);
            }
        });
        let win_weak = window.as_weak();
        actions.on_toggle_maximize(move || {
            if let Some(win) = win_weak.upgrade() {
                let maxed = win.window().is_maximized();
                win.window().set_maximized(!maxed);
            }
        });
        let close = move || {
            let mut m = m_close.borrow_mut();
            m.persist_config();
            if m.config.ui_hide_on_close
                && let Some(tray) = &m.tray
                && tray.has_icon()
            {
                tray.hide_window();
                m.hidden_in_tray = true;
                return CloseRequestResponse::KeepWindowShown;
            }
            let _ = slint::quit_event_loop();
            CloseRequestResponse::HideWindow
        };
        window.window().on_close_requested(close.clone());
        let win_weak = window.as_weak();
        actions.on_close(move || {
            if matches!(close(), CloseRequestResponse::HideWindow)
                && let Some(win) = win_weak.upgrade()
            {
                let _ = win.hide();
            }
        });
        let win = window.as_weak();
        actions.on_shortcut_mute_mic(move || {
            if let Some(win) = win.upgrade() {
                win.global::<MicState>().invoke_toggle_mic_mute();
            }
        });
    }

    wire_mixer_callbacks(&window, &mixer, &models, mini_window.clone());
    wire_mic_callbacks(&window, &mixer, mini_window.clone());
    wire_about(&window);
    let camera_free = if interactive { camera_ui::wire(&window) } else { Default::default() };
    effects::wire_callbacks(&window, &mixer);
    let _library_timer = library::wire(&window, &mixer, interactive);
    wire_apps_callbacks(&window, &mixer, &models);
    wire_settings_callbacks(&window, &mixer, &models, wave_driver.can_install());
    if interactive {
        window.global::<SettingsState>().set_virtual_service_installed(service);
        virtual_ui::wire(&window, &mixer, first_run);
    }

    if !start_hidden || !interactive {
        let mut m = mixer.borrow_mut();
        if !start_hidden && m.routing_update.is_none() {
            m.routing_update = Some(crate::app_routing::update(None));
            models.borrow_mut().last_apps_refresh = Some(Instant::now());
        }
        sync_ui(
            &window,
            Some(window.global::<Ui>().get_page()),
            &mut m,
            &mut icon_cache.borrow_mut(),
            &mut models.borrow_mut(),
        );
    }

    if start_hidden && interactive {
        window.window().set_minimized(true);
    }
    window.show()?;

    if let Some(dir) = screenshot_dir {
        run_screenshot_sequence(&window, &mixer, &icon_cache, &models, &dir)?;
        return Ok(());
    }

    attach_tray(&window, &mut mixer.borrow_mut());
    if start_hidden && mixer.borrow().tray.is_none() {
        let win_weak_hide = window.as_weak();
        let m_hide = mixer.clone();
        Timer::single_shot(Duration::ZERO, move || {
            if let Some(win) = win_weak_hide.upgrade() {
                attach_tray(&win, &mut m_hide.borrow_mut());
            }
        });
    }

    let mut display_hz = mixer
        .borrow()
        .tray
        .as_ref()
        .map_or_else(tray::primary_refresh_hz, tray::Tray::display_refresh_hz);
    let timer = Rc::new(Timer::default());
    let timer_ctrl = Rc::downgrade(&timer);
    let win_weak = window.as_weak();
    let m_tick = mixer.clone();
    let icons_tick = icon_cache.clone();
    let models_tick = models.clone();
    let mut last_save = Instant::now();
    let mut last_hz_check = last_save;
    let mut applied_win_icon = false;
    let mut covered_since: Option<Instant> = None;
    if start_hidden {
        window.global::<CameraState>().invoke_set_preview(false);
    }
    let mut view = if start_hidden { View::Hidden } else { View::Main };
    let initial_interval = view.configure(&mixer.borrow().controls, display_hz);
    let mut last_tick: Option<Instant> = None;
    let tick = Rc::new(RefCell::new(move |cmd: TrayCommand| {
        let Some(win) = win_weak.upgrade() else {
            return;
        };
        // The clock and new sound levels both ask for this. One redraw is enough for both.
        if cmd == TrayCommand::None {
            let pause = view.interval(display_hz) * 7 / 10;
            if last_tick.is_some_and(|t| t.elapsed() < pause) {
                return;
            }
        }
        last_tick = Some(Instant::now());
        let mut m = m_tick.borrow_mut();

        attach_tray(&win, &mut m);
        if !applied_win_icon && let Some(tray) = &m.tray {
            tray.apply_window_icon();
            applied_win_icon = true;
        }

        match cmd {
            TrayCommand::None => {}
            TrayCommand::Restore => {
                if let Some(mini) = mini_window.borrow_mut().take() {
                    let _ = mini.hide();
                }
                if let Some(t) = &m.tray {
                    t.show_window();
                }
                m.hidden_in_tray = false;
            }
            TrayCommand::ToggleMiniMixer => {
                let current = mini_window.borrow_mut().take();
                if let Some(mini) = current {
                    let _ = mini.hide();
                } else if let Ok(mini) = MiniMixerWindow::new() {
                    draw_without_waiting(mini.window());
                    let slot = Rc::downgrade(&mini_window);
                    mini.window().on_close_requested(move || {
                        if let Some(slot) = slot.upgrade() {
                            slot.borrow_mut().take();
                        }
                        CloseRequestResponse::HideWindow
                    });
                    let main = win.as_weak();
                    mini.on_open_main_window(move || {
                        if let Some(win) = main.upgrade() {
                            win.global::<WindowActions>().invoke_tick(TrayCommand::Restore);
                        }
                    });
                    let main = win.as_weak();
                    mini.global::<MicState>().on_toggle_mic_mute(move || {
                        if let Some(win) = main.upgrade() {
                            win.global::<MicState>().invoke_toggle_mic_mute();
                        }
                    });
                    let mini_ms = mini.global::<MixerState>();
                    mini_ms.set_channels(win.global::<MixerState>().get_channels());
                    wire_channel_controls(&mini_ms, &m_tick, false);
                    let main = win.as_weak();
                    mini_ms.on_master_level_changed(move |stream, gain| {
                        if let Some(win) = main.upgrade() {
                            win.global::<MixerState>().invoke_master_level_changed(stream, gain);
                        }
                    });
                    if mini.show().is_ok() {
                        *mini_window.borrow_mut() = Some(mini);
                    }
                }
            }
            TrayCommand::Quit => {
                if let Some(mini) = mini_window.borrow_mut().take() {
                    let _ = mini.hide();
                }
                m.persist_config();
                m.tray = None;
                let _ = win.hide();
                let _ = slint::quit_event_loop();
                return;
            }
        }

        // Nothing is drawn while a game or another window has covered multicat for a moment.
        if !m.tray.as_ref().is_some_and(tray::Tray::is_covered) {
            covered_since = None;
        } else if covered_since.is_none() {
            covered_since = Some(Instant::now());
        }
        let covered = covered_since.is_some_and(|t| t.elapsed() >= Duration::from_secs(2));
        let visible = !covered && m.tray.as_ref().map_or(!m.hidden_in_tray, tray::Tray::is_visible);
        let next = if visible {
            if m.tray.as_ref().is_none_or(tray::Tray::is_front) { View::Main } else { View::Beside }
        } else if mini_window.borrow().is_some() {
            View::Quick
        } else {
            View::Hidden
        };
        let Some(timer_ctrl) = timer_ctrl.upgrade() else { return };
        let switched = view != next;
        if switched {
            // The camera rests while nobody can see its picture.
            let shown = |v: View| matches!(v, View::Main | View::Beside);
            if shown(view) != shown(next) {
                let camera = win.global::<CameraState>();
                camera.invoke_set_preview(shown(next) && camera.get_preview_on());
            }
            view = next;
            timer_ctrl.set_interval(view.configure(&m.controls, display_hz));
            if view == View::Hidden {
                let live = m
                    .routing
                    .as_ref()
                    .and_then(|r| r.as_ref().ok())
                    .map_or(&[][..], |state| state.applications.as_slice());
                icons_tick.borrow_mut().on_hide(live);
            }
        } else if visible && last_hz_check.elapsed() >= Duration::from_secs(2) {
            last_hz_check = Instant::now();
            let hz = m
                .tray
                .as_ref()
                .map_or_else(tray::primary_refresh_hz, tray::Tray::display_refresh_hz);
            if hz != display_hz {
                display_hz = hz;
                timer_ctrl.set_interval(view.configure(&m.controls, hz));
            }
        }

        let was_muted = m.mic_muted();
        let routing_pending = m.routing_update.is_some();
        let received_report = m.tick_backend();

        if visible {
            camera_ui::show_waiting(&win, &camera_free);
        }
        if view != View::Hidden {
            win.global::<SettingsState>().set_update_waiting(m.updater.waiting());
            let muted = m.mic_muted();
            if muted != was_muted {
                win.global::<MicState>().set_mic_muted(muted);
                if let Some(mini) = mini_window.borrow().as_ref() {
                    mini.global::<MicState>().set_mic_muted(muted);
                }
            }
            let mut md = models_tick.borrow_mut();
            let page = visible.then(|| win.global::<Ui>().get_page());
            let entered = md.last_page != page;
            let routes_ready =
                routing_pending && m.routing_update.is_none() && page == Some(Page::Mixer);
            if switched
                || cmd != TrayCommand::None
                || entered
                || routes_ready
                || md
                    .last_full_sync
                    .is_none_or(|t| t.elapsed() >= Duration::from_millis(FULL_SYNC_INTERVAL_MS))
            {
                md.last_full_sync = Some(Instant::now());
                sync_ui(&win, page, &mut m, &mut icons_tick.borrow_mut(), &mut md);
                if page == Some(Page::Mixer)
                    && !win.global::<AppsState>().get_dragging()
                    && m.routing_update.is_none()
                {
                    let interval = Duration::from_millis(APPS_REFRESH_MS);
                    if entered || md.last_apps_refresh.is_none_or(|t| t.elapsed() >= interval) {
                        md.last_apps_refresh = Some(Instant::now());
                        m.routing_update = Some(crate::app_routing::update(None));
                    }
                }
                sync_quick_controls(&mini_window, &m);
                if let Some(mini) = mini_window.borrow().as_ref() {
                    let main_ms = win.global::<MixerState>();
                    let mini_ms = mini.global::<MixerState>();
                    mini_ms.set_device_connected(main_ms.get_device_connected());
                    mini_ms.set_device_label(main_ms.get_device_label());
                    let main_theme = win.global::<Theme>();
                    mini.global::<Theme>().set_index(main_theme.get_index());
                    mini_ms.set_order(main_ms.get_order());
                }
            } else if let Some(page) = page {
                if received_report {
                    sync_hardware(&win.global::<MicState>(), &m, page);
                }
                sync_meters_fast(&win, page, &m, &mut md);
            }
        }

        if let Some(Ok(levels)) = &mut m.snapshot {
            for reading in &mut levels.sources {
                reading.peak = 0.0;
                reading.stereo_peak = [0.0; 2];
            }
            for reading in &mut levels.virtual_readings {
                reading.peak = [0.0; 2];
            }
            levels.mix_peak = [[0.0; 2]; 2];
        }

        if last_save.elapsed() >= Duration::from_secs(10) {
            m.persist_config();
            last_save = Instant::now();
        }
    }));
    let on_command = tick.clone();
    window.global::<WindowActions>().on_tick(move |cmd| on_command.borrow_mut()(cmd));
    timer.start(TimerMode::Repeated, initial_interval, move || {
        tick.borrow_mut()(TrayCommand::None);
    });

    let result = slint::run_event_loop_until_quit();
    timer.stop();

    {
        let mut m = mixer.borrow_mut();
        m.persist_config();
        m.tray = None;
        m.hardware.stop();
        m.finish_autosave();
    }
    result?;
    Ok(())
}

fn mix_bus(is_stream: bool) -> Bus {
    if is_stream { Bus::Stream } else { Bus::Monitor }
}

fn wire_channel_controls(ms: &MixerState<'_>, mixer: &Rc<RefCell<Mixer>>, follow_links: bool) {
    let rows = ms.get_channels();
    let mixer = mixer.clone();
    let change = move |idx, id: SharedString, stream, gain: Option<f32>| {
        let mut m = mixer.borrow_mut();
        edit_channel_level(&mut m, idx, &id, stream, follow_links, |level| {
            if let Some(gain) = gain {
                level.gain = gain;
            } else {
                level.muted = !level.muted;
            }
        });
        publish_channel(&rows, idx as usize, &id, &m.config);
    };
    let set = change.clone();
    ms.on_channel_level_changed(move |idx, id, stream, gain| set(idx, id, stream, Some(gain)));
    ms.on_channel_mute_toggled(move |idx, id, stream| change(idx, id, stream, None));
}

fn publish_channel(
    rows: &ModelRc<ChannelRow>,
    index: usize,
    id: &str,
    config: &config::MixerConfig,
) {
    let Some(mut row) = rows.row_data(index) else { return };
    if row.virtual_id != id {
        return;
    }
    let (monitor, stream, linked) = if id.is_empty() {
        let Some(strip) = config.strips.get(index) else { return };
        (strip.monitor, strip.stream, strip.link_faders)
    } else {
        let Some(mix) = config.virtual_channel_mix.get(id) else { return };
        let [stream, monitor] = mix.levels;
        (monitor.sanitize(), stream.sanitize(), mix.linked)
    };
    if row.monitor == monitor.gain
        && row.stream == stream.gain
        && row.monitor_muted == monitor.muted
        && row.stream_muted == stream.muted
        && row.linked == linked
    {
        return;
    }
    row.monitor = monitor.gain;
    row.stream = stream.gain;
    row.monitor_muted = monitor.muted;
    row.stream_muted = stream.muted;
    row.linked = linked;
    rows.set_row_data(index, row);
}

fn publish_master(ms: &MixerState<'_>, bus: Bus, config: &config::MixerConfig) {
    let level = config.masters[bus as usize];
    let name = config.mix_names[bus as usize].as_deref().unwrap_or_default();
    if bus == Bus::Stream {
        if ms.get_stream_name() != name {
            ms.set_stream_name(name.into());
        }
        ms.set_stream_level(level.gain);
        ms.set_stream_muted(level.muted);
    } else {
        if ms.get_monitor_name() != name {
            ms.set_monitor_name(name.into());
        }
        ms.set_monitor_level(level.gain);
        ms.set_monitor_muted(level.muted);
    }
}

fn edit_channel_level(
    mixer: &mut Mixer,
    index: i32,
    id: &str,
    stream: bool,
    follow_links: bool,
    edit: impl FnOnce(&mut Level),
) {
    let bus = mix_bus(stream);
    if !id.is_empty() {
        edit_virtual_channel(mixer, id, |mix| mix.edit_level(bus, edit));
        return;
    }
    let index = index as usize;
    let Some(strip) = mixer.config.strips.get_mut(index) else {
        return;
    };
    let (level, other) = if stream {
        (&mut strip.stream, &mut strip.monitor)
    } else {
        (&mut strip.monitor, &mut strip.stream)
    };
    let previous = *level;
    edit(level);
    *level = level.sanitize();
    apply_channel_level(&mixer.controls, &mixer.hardware, bus, index, *level);
    if follow_links && strip.link_faders {
        *other = other.follow(previous, *level);
        apply_channel_level(&mixer.controls, &mixer.hardware, mix_bus(!stream), index, *other);
    }
}

fn wire_mixer_callbacks(
    window: &MainWindow,
    mixer: &Rc<RefCell<Mixer>>,
    models: &Rc<RefCell<UiModels>>,
    quick: Rc<QuickMixer>,
) {
    let ms = window.global::<MixerState>();
    wire_channel_controls(&ms, mixer, true);
    let m = mixer.clone();
    ms.on_rename_mix(move |stream, name| {
        let mut m = m.borrow_mut();
        m.config.rename_mix(mix_bus(stream), &name);
        m.persist_config();
    });
    let m = mixer.clone();
    let weak = window.as_weak();
    ms.on_edit_custom(move |output, input, value| {
        let Some(window) = weak.upgrade() else { return };
        if window.global::<SettingsState>().get_virtual_busy() {
            return;
        }
        let mut m = m.borrow_mut();
        let Some(mut level) = m.config.virtual_mixer.custom_level(&output, &input) else { return };
        if value < 0.0 {
            level.muted = !level.muted;
        } else {
            level.gain = value;
        }
        m.set_custom_level(&output, &input, level);
    });

    let m = mixer.clone();
    let rows = ms.get_channels();
    let win_weak = window.as_weak();
    ms.on_channel_link_toggled(move |idx, id| {
        let idx = idx as usize;
        let mut m = m.borrow_mut();
        if !id.is_empty() {
            edit_virtual_channel(&mut m, id.as_str(), |mix| mix.linked = !mix.linked);
        } else if idx < m.config.strips.len() {
            m.config.strips[idx].link_faders = !m.config.strips[idx].link_faders;
        }
        publish_channel(&rows, idx, &id, &m.config);
        if let Some(win) = win_weak.upgrade()
            && win.global::<Ui>().get_sheet_open()
            && let Some(row) = rows.row_data(idx)
            && row.virtual_id == id
            && win.global::<Ui>().get_sheet_channel() == row.index
            && win.global::<MixerState>().get_sheet_ch().virtual_id == id
        {
            win.global::<MixerState>().set_sheet_ch(row);
        }
    });

    let m = mixer.clone();
    ms.on_channel_rename(move |idx, name| {
        let idx = idx as usize;
        let mut m = m.borrow_mut();
        if idx < m.config.strips.len() {
            let trimmed = name.trim();
            let cleaned: String = trimmed.chars().take(64).collect();
            m.config.strips[idx].alias =
                if cleaned.is_empty() || cleaned == driver_mix::CHANNELS[idx] {
                    None
                } else {
                    Some(cleaned.clone())
                };
            if idx > 0 {
                let target_label =
                    if cleaned.is_empty() { driver_mix::CHANNELS[idx].to_owned() } else { cleaned };
                let _ = m.controls.send(audio::Control::EditEndpoint(
                    idx,
                    crate::wave_endpoints::Edit::Rename(target_label),
                ));
            }
        }
    });

    let m = mixer.clone();
    ms.on_channel_hide_toggled(move |idx, id| {
        let idx = idx as usize;
        let mut m = m.borrow_mut();
        if !id.is_empty() {
            edit_virtual_channel(&mut m, id.as_str(), |mix| mix.hidden = !mix.hidden);
        } else if idx > 0 && idx < m.config.hidden_channels.len() {
            m.config.hidden_channels[idx] = !m.config.hidden_channels[idx];
        }
        m.notify_restored_mixes();
    });

    let m = mixer.clone();
    let md = models.clone();
    ms.on_channel_move(move |index, by| {
        let mut m = m.borrow_mut();
        let rows = md.borrow().channels.iter().collect::<Vec<_>>();
        if let Some(order) = moved_channel(&rows, &m.config, index, by) {
            m.config.channel_order = order;
            m.notify_restored_mixes();
        }
    });

    let m = mixer.clone();
    ms.on_channel_show_all(move || {
        let mut m = m.borrow_mut();
        m.config.hidden_channels = [false; driver_mix::CHANNELS.len()];
        let hidden: Vec<_> = m
            .config
            .virtual_channel_mix
            .iter()
            .filter(|(_, mix)| mix.hidden)
            .map(|(id, _)| id.clone())
            .collect();
        for id in hidden {
            edit_virtual_channel(&mut m, &id, |mix| mix.hidden = false);
        }
    });

    let m = mixer.clone();
    let md = models.clone();
    ms.on_channel_capture_changed(move |idx, opt_idx| {
        let idx = idx as usize;
        let mut m = m.borrow_mut();
        if idx == 0 || idx >= m.config.strips.len() {
            return;
        }
        let chosen = md.borrow().captures.get(opt_idx).map(|ep| ep.id.clone());
        if opt_idx > 0 && chosen.is_none() {
            return;
        }
        m.config.strips[idx].external_input = chosen.clone();
        let _ = m.controls.send(audio::Control::ExternalInput(idx, chosen));
    });

    let m = mixer.clone();
    ms.on_channel_show_windows_toggled(move |idx, visible| {
        let idx = idx as usize;
        let m = m.borrow();
        let _ = m
            .controls
            .send(audio::Control::EditEndpoint(idx, crate::wave_endpoints::Edit::Visible(visible)));
    });

    let m = mixer.clone();
    ms.on_channel_open_effects(move |idx, id| {
        effects::select_channel(&mut m.borrow_mut(), idx, id.as_str());
    });

    let m = mixer.clone();
    let win_weak = window.as_weak();
    ms.on_master_level_changed(move |is_stream, gain| {
        let gain = gain.clamp(0.0, 1.0);
        let mut m = m.borrow_mut();
        let bus = mix_bus(is_stream);
        m.config.masters[bus as usize].gain = gain;
        m.apply_master(bus);
        sync_quick_controls(&quick, &m);
        if let Some(win) = win_weak.upgrade() {
            publish_master(&win.global::<MixerState>(), bus, &m.config);
        }
    });

    let m = mixer.clone();
    let win_weak = window.as_weak();
    ms.on_master_mute_toggled(move |is_stream| {
        let mut m = m.borrow_mut();
        let bus = mix_bus(is_stream);
        m.config.masters[bus as usize].muted = !m.config.masters[bus as usize].muted;
        m.apply_master(bus);
        if let Some(win) = win_weak.upgrade() {
            publish_master(&win.global::<MixerState>(), bus, &m.config);
        }
    });

    let m = mixer.clone();
    let win_weak = window.as_weak();
    ms.on_listen_toggled(move |for_stream| {
        let mut m = m.borrow_mut();
        if m.config.listen && m.config.audition_stream == for_stream {
            m.config.listen = false;
        } else {
            m.config.listen = true;
            m.config.audition_stream = for_stream;
        }
        let _ = m.controls.send(audio::Control::Audition(m.config.audition()));
        m.apply_monitor_request();
        if let Some(win) = win_weak.upgrade() {
            let ms = win.global::<MixerState>();
            ms.set_listen_active(m.config.listen);
            ms.set_listen_stream(m.config.audition_stream);
        }
    });

    let m = mixer.clone();
    let md = models.clone();
    ms.on_output_changed(move |is_stream, opt_idx| {
        let mut m = m.borrow_mut();
        let chosen = md.borrow().outputs.get(opt_idx).map(|ep| ep.id.clone());
        if opt_idx > 0 && chosen.is_none() {
            return;
        }
        if is_stream {
            m.select_stream_output(chosen);
        } else {
            let chosen = chosen.unwrap_or_else(|| audio::WINDOWS_DEFAULT.to_owned());
            m.config.monitor_output = Some(chosen.clone());
            let _ = m.controls.send(audio::Control::Output(chosen));
        }
    });

    let m = mixer.clone();
    let md = models.clone();
    ms.on_custom_output_changed(move |mix_id, opt_idx| {
        let mut m = m.borrow_mut();
        let chosen = md.borrow().outputs.get(opt_idx).map(|ep| ep.id.clone());
        if opt_idx > 0 && chosen.is_none() {
            return;
        }
        m.set_custom_playback(&mix_id, chosen);
    });

    let m = mixer.clone();
    ms.on_monitor_fallback_toggled(move |on| {
        let mut m = m.borrow_mut();
        m.config.monitor_fallback = on;
        let _ = m.controls.send(audio::Control::FallbackOutput(on));
    });

    let m = mixer.clone();
    ms.on_virtual_output_toggled(move |idx| {
        let mut m = m.borrow_mut();
        match idx {
            0..=2 => {
                let bus = Bus::ALL[idx as usize];
                m.virtual_requested[bus as usize] = !m.virtual_requested[bus as usize];
                let _ =
                    m.hardware.send(wave3::Control::Mix(bus, m.virtual_requested[bus as usize]));
            }
            3 => {
                m.config.sfx_send.muted = !m.config.sfx_send.muted;
                if let Some(ch) = driver_mix::channel("SFX") {
                    let _ = m.hardware.send(wave3::Control::MixLevel(
                        Bus::MicrophoneFx,
                        ch,
                        m.config.sfx_send,
                    ));
                }
            }
            _ => {}
        }
    });
}

fn publish_processing(mic: &MicState<'_>, config: &config::MixerConfig) {
    mic.set_low_cut(if !config.low_cut {
        0
    } else if config.low_cut_80 {
        1
    } else {
        2
    });
    mic.set_gain_lock(config.gain_lock);
    mic.set_voice_focus(config.speech_enabled);
    mic.set_voice_strength(config.speech_strength);
}

fn publish_gain(mic: &MicState<'_>, norm: f32, db: f32) {
    mic.set_gain_norm(norm);
    mic.set_gain_label(slint::format!("{db:.1} dB"));
}

fn publish_headphones(mic: &MicState<'_>, norm: f32, db: f32) {
    mic.set_headphones_norm(norm);
    mic.set_headphones_label(if norm <= 0.001 {
        "−∞ dB".into()
    } else {
        slint::format!("{db:.1} dB")
    });
}

fn wire_mic_callbacks(window: &MainWindow, mixer: &Rc<RefCell<Mixer>>, quick: Rc<QuickMixer>) {
    let mic = window.global::<MicState>();
    let win_weak = window.as_weak();

    let m = mixer.clone();
    let w = win_weak.clone();
    mic.on_toggle_mic_mute(move || {
        let mut m = m.borrow_mut();
        m.toggle_mic_mute();
        sync_quick_controls(&quick, &m);
        if let Some(win) = w.upgrade() {
            win.global::<MicState>().set_mic_muted(m.mic_muted());
            publish_channel(&win.global::<MixerState>().get_channels(), 0, "", &m.config);
        }
    });

    let m = mixer.clone();
    let w = win_weak.clone();
    mic.on_set_gain(move |norm| {
        let norm = norm.clamp(0.0, 1.0);
        let db = norm
            * m.borrow()
                .device
                .as_ref()
                .and_then(|r| r.settings.as_ref().ok())
                .map_or(wave3::MAX_GAIN_DB, |s| s.model().gain_limit());
        if let Some(win) = w.upgrade() {
            publish_gain(&win.global::<MicState>(), norm, db);
        }
        let _ = m.borrow().hardware.send(wave3::Control::Gain(db));
    });

    let m = mixer.clone();
    let w = win_weak.clone();
    mic.on_set_phantom(move |on| {
        let _ = m.borrow().hardware.send(wave3::Control::Phantom(on));
    });
    let m = mixer.clone();
    mic.on_change_fx_low_cut(move |v| {
        let _ = m.borrow().hardware.send(wave3::Control::WaveFx(wave3::DspChange::LowCut(v)));
    });
    let m = mixer.clone();
    mic.on_change_fx_expander(move |v| {
        let _ = m.borrow().hardware.send(wave3::Control::WaveFx(wave3::DspChange::Expander(v)));
    });
    let m = mixer.clone();
    mic.on_change_fx_voice_tune(move |v| {
        let _ = m.borrow().hardware.send(wave3::Control::WaveFx(wave3::DspChange::VoiceTune(v)));
    });
    let m = mixer.clone();
    mic.on_change_fx_compressor(move |v| {
        let _ = m.borrow().hardware.send(wave3::Control::WaveFx(wave3::DspChange::Compressor(v)));
    });
    let m = mixer.clone();
    mic.on_change_fx_strength(move |v| {
        let _ = m.borrow().hardware.send(wave3::Control::WaveFx(wave3::DspChange::Strength(
            (v.clamp(0., 1.) * 100.).round() as u8,
        )));
    });
    let m = mixer.clone();
    mic.on_change_fx_ring(move |v| {
        let _ = m.borrow().hardware.send(wave3::Control::WaveFx(wave3::DspChange::Ring(
            (v.clamp(0., 1.) * 255.).round() as u8,
        )));
    });
    let m = mixer.clone();
    mic.on_change_fx_meter(move |v| {
        let _ = m.borrow().hardware.send(wave3::Control::WaveFx(wave3::DspChange::Meter(
            (v.clamp(0., 1.) * 255.).round() as u8,
        )));
    });
    let m = mixer.clone();
    mic.on_change_fx_color(move |slot, text| {
        let hex = text.trim().trim_start_matches('#');
        if hex.len() == 6
            && hex.bytes().all(|b| b.is_ascii_hexdigit())
            && let Ok(rgb) = u32::from_str_radix(hex, 16)
        {
            let _ = m
                .borrow()
                .hardware
                .send(wave3::Control::WaveFx(wave3::DspChange::Color(slot as usize, rgb)));
        }
    });
    let m = mixer.clone();
    mic.on_set_impedance(move |on| {
        let _ = m.borrow().hardware.send(wave3::Control::LowImpedance(on));
    });
    let m = mixer.clone();
    mic.on_set_brightness(move |v| {
        let _ = m
            .borrow()
            .hardware
            .send(wave3::Control::Brightness((v.clamp(0., 1.) * 255.).round() as u8));
    });
    let m = mixer.clone();
    mic.on_toggle_clipguard(move |on| {
        if m.borrow().hardware.send(wave3::Control::Clipguard(on)).is_ok()
            && let Some(win) = w.upgrade()
        {
            win.global::<MicState>().set_clipguard(on);
        }
    });

    let m = mixer.clone();
    let w = win_weak.clone();
    mic.on_set_headphones(move |norm| {
        let norm = norm.clamp(0.0, 1.0);
        let db = wave3::legacy_headphone_db(f64::from(norm)).unwrap_or(wave3::MIN_HEADPHONE_DB);
        if let Some(win) = w.upgrade() {
            publish_headphones(&win.global::<MicState>(), norm, db);
        }
        let _ = m.borrow().hardware.send(wave3::Control::Headphones(db));
    });

    let m = mixer.clone();
    let w = win_weak.clone();
    mic.on_toggle_hp_mute(move || {
        let Some(win) = w.upgrade() else { return };
        let mic = win.global::<MicState>();
        let m = m.borrow();
        if let Some(report) = &m.device
            && let Some(muted) = m.hardware.toggle_headphones(report, mic.get_hp_muted())
        {
            mic.set_hp_muted(muted);
        }
    });

    let m = mixer.clone();
    let w = win_weak.clone();
    mic.on_set_pc_mix(move |norm| {
        let norm = norm.clamp(0.0, 1.0);
        let hw_pct = ((1.0 - norm) * 100.0).round() as u8;
        if let Some(win) = w.upgrade() {
            win.global::<MicState>().set_pc_mix(norm);
        }
        let _ = m.borrow().hardware.send(wave3::Control::PcMix(hw_pct));
    });

    let m = mixer.clone();
    let w = win_weak.clone();
    mic.on_set_dial(move |idx| {
        if let Some(&dial) = wave3::Dial::ALL.get(idx as usize) {
            if let Some(win) = w.upgrade() {
                win.global::<MicState>().set_dial_index(idx);
            }
            let _ = m.borrow().hardware.send(wave3::Control::Dial(dial));
        }
    });

    let m = mixer.clone();
    let w = win_weak.clone();
    mic.on_set_led_dir(move |idx| {
        if let Some(win) = w.upgrade() {
            win.global::<MicState>().set_led_dir(idx);
        }
        let _ = m.borrow().hardware.send(wave3::Control::LedFlipped(idx == 1));
    });

    let toggle = |edit: fn(&mut Mixer, bool)| {
        let m = mixer.clone();
        let w = win_weak.clone();
        move |on| {
            let mut m = m.borrow_mut();
            edit(&mut m, on);
            if let Some(win) = w.upgrade() {
                publish_processing(&win.global::<MicState>(), &m.config);
            }
        }
    };
    let m = mixer.clone();
    let w = win_weak.clone();
    mic.on_set_low_cut(move |index| {
        let mut m = m.borrow_mut();
        let (on, hz80) = (index != 0, index == 1);
        m.config.low_cut = on;
        m.config.low_cut_80 = hz80;
        let _ = m.hardware.send(wave3::Control::LowCut(on, hz80));
        let _ = m.controls.send(audio::Control::LowCut(on, hz80));
        if let Some(win) = w.upgrade() {
            publish_processing(&win.global::<MicState>(), &m.config);
        }
    });
    mic.on_toggle_gain_lock(toggle(|m, on| {
        m.config.gain_lock = on;
        let _ = m.controls.send(audio::Control::GainLock(on));
    }));
    mic.on_toggle_voice_focus(toggle(|m, on| {
        m.config.speech_enabled = on;
        apply_speech(&m.hardware, &m.config);
    }));

    let m = mixer.clone();
    let w = win_weak.clone();
    mic.on_set_voice_strength(move |v| {
        let mut m = m.borrow_mut();
        m.config.speech_strength = crate::speech::sanitize_strength(v);
        if let Some(win) = w.upgrade() {
            win.global::<MicState>().set_voice_strength(m.config.speech_strength);
        }
        apply_speech(&m.hardware, &m.config);
    });

    let m = mixer.clone();
    mic.on_sc_record_toggle(move || {
        let _ = m.borrow().controls.send(audio::Control::SoundCheck(sound_check::Command::Record));
    });

    let m = mixer.clone();
    mic.on_sc_play_toggle(move || {
        let _ = m.borrow().controls.send(audio::Control::SoundCheck(sound_check::Command::Play));
    });

    let m = mixer.clone();
    let w = win_weak.clone();
    mic.on_sc_ab_changed(move |fx_on| {
        let mut m = m.borrow_mut();
        m.sound_check_builtin_dsp = fx_on;
        m.sound_check_vst = fx_on;
        m.sound_check_low_cut = fx_on && m.config.low_cut;
        m.sound_check_speech = fx_on && m.config.speech_enabled;
        if let Some(win) = w.upgrade() {
            let mic = win.global::<MicState>();
            mic.set_sc_ab_fx(fx_on);
            publish_preview(&mic, &m);
        }
        m.push_sound_check_effects();
    });

    let m = mixer.clone();
    mic.on_sc_preview_changed(move |which, on| {
        let mut m = m.borrow_mut();
        match which {
            0 => m.sound_check_builtin_dsp = on,
            1 => m.sound_check_low_cut = on,
            2 => m.sound_check_speech = on,
            3 => m.sound_check_vst = on,
            _ => {}
        }
        if let Some(win) = win_weak.upgrade() {
            publish_preview(&win.global::<MicState>(), &m);
        }
        m.push_sound_check_effects();
    });
}

fn route_column(columns: &VecModel<AppColumnRow>, index: i32) -> Option<AppColumnRow> {
    columns.iter().find(|row| row.col_index == index && (index == 0 || !row.route.is_empty()))
}

fn wire_apps_callbacks(
    window: &MainWindow,
    mixer: &Rc<RefCell<Mixer>>,
    models: &Rc<RefCell<UiModels>>,
) {
    let apps = window.global::<AppsState>();
    let weak = window.as_weak();

    let m = mixer.clone();
    let md = models.clone();
    apps.on_route_app(move |app_idx, target_col| {
        let mut md = md.borrow_mut();
        let index = app_idx as usize;
        let Some(app) = md.displayed_app(index).cloned() else { return };
        let Some(column) = route_column(&md.app_columns, target_col) else { return };
        let Some(mut row) = md.apps.row_data(index) else { return };
        let dest = (target_col != 0).then(|| column.route.to_string());
        row.column = target_col;
        // Show the move at once, everywhere it matters.
        let mut rows = md.apps.iter().collect::<Vec<_>>();
        rows[index] = row;
        if let Some(window) = weak.upgrade() {
            place_apps(&window, &md, &mut rows);
        }
        sync_vec_model(&md.apps, &rows);
        md.last_apps_refresh = Some(Instant::now());
        let mut m = m.borrow_mut();
        remember_route(&mut m.config, &app.exe_path().to_string_lossy(), dest.as_deref());
        // A pass over the old routes may be under way: stop it, so it can't undo this.
        m.routing_restore = None;
        crate::app_routing::Update::route(&mut m.routing_update, (app, dest));
        m.persist_config();
    });
}

fn wire_settings_callbacks(
    window: &MainWindow,
    mixer: &Rc<RefCell<Mixer>>,
    models: &Rc<RefCell<UiModels>>,
    elgato_install_available: bool,
) {
    use crate::elgato_installer::{self, DriverStatus, InstallOutcome};

    let ss = window.global::<SettingsState>();
    ss.set_elgato_install_available(elgato_install_available);
    let installer_window = window.as_weak();
    ss.on_install_elgato_driver(move || {
        let Some(window) = installer_window.upgrade() else { return };
        let settings = window.global::<SettingsState>();
        if settings.get_elgato_install_busy() || settings.get_virtual_busy() {
            return;
        }
        settings.set_elgato_install_busy(true);
        settings.set_elgato_install_status("Preparing Elgato setup…".into());
        let window = installer_window.clone();
        let started =
            std::thread::Builder::new().name("openwave-elgato-installer".into()).spawn(move || {
                let result = elgato_installer::install();
                let driver = elgato_installer::driver_status();
                let _ = window.upgrade_in_event_loop(move |window| {
                    let settings = window.global::<SettingsState>();
                    let ui = window.global::<Ui>();
                    settings.set_elgato_install_busy(false);
                    settings.set_elgato_install_available(
                        driver.can_install()
                            && !matches!(&result, Ok(InstallOutcome::RestartRequired)),
                    );
                    let status = match result {
                        Ok(InstallOutcome::Installed) if driver == DriverStatus::Installed => {
                            settings.invoke_refresh_devices();
                            if ui.get_page() == Page::Welcome {
                                ui.set_page(Page::Mixer);
                            }
                            String::new()
                        }
                        Ok(InstallOutcome::Installed) => {
                            "Restart OpenWave to check the Elgato driver.".into()
                        }
                        Ok(InstallOutcome::RestartRequired) => {
                            let message = "Restart Windows to finish Elgato setup.";
                            if ui.get_page() == Page::Welcome {
                                ui.set_banner_text(message.into());
                                ui.set_page(Page::Mixer);
                            }
                            message.into()
                        }
                        Err(error) => error,
                    };
                    settings.set_elgato_install_status(status.into());
                    settings.invoke_sync_virtual_devices();
                });
            });
        if let Err(error) = started {
            settings.set_elgato_install_busy(false);
            settings.set_elgato_install_status(error.to_string().into());
        }
    });
    let win_weak = window.as_weak();

    let m = mixer.clone();
    ss.on_set_startup_mode(move |idx| {
        let mode = match idx {
            1 => tray::StartupMode::Tray,
            2 => tray::StartupMode::MixOnly,
            _ => tray::StartupMode::Off,
        };
        let mut m = m.borrow_mut();
        match tray::set_startup_mode(
            mode,
            m.experimental_stream_deck && m.config.stream_deck_enabled,
        ) {
            Ok(()) => {
                m.startup = mode;
                m.startup_error = None;
            }
            Err(e) => m.startup_error = Some(e),
        }
    });

    let m = mixer.clone();
    ss.on_toggle_hide_on_close(move |on| {
        m.borrow_mut().config.ui_hide_on_close = on;
    });

    let m = mixer.clone();
    ss.on_toggle_keep_mix_on_quit(move |on| {
        let mut m = m.borrow_mut();
        m.config.keep_kernel_mix_on_quit = on;
        let _ = m.hardware.send(wave3::Control::KeepMixOnQuit(on));
    });

    let m = mixer.clone();
    let w = win_weak.clone();
    ss.on_appearance_changed(move || {
        if let Some(win) = w.upgrade() {
            let theme = win.global::<Theme>();
            let mut m = m.borrow_mut();
            m.config.ui_theme = theme.get_base().name.into();
            m.config.ui_light = theme.get_base().light;
            m.config.ui_reduce_motion = theme.get_reduce_motion();
            let index = win.global::<SettingsState>().get_language() as usize;
            if let Some(code) = LANGUAGES.get(index) {
                let _ = slint::select_bundled_translation(code);
                m.config.ui_language = (*code).into();
            }
            m.persist_config();
        }
    });

    let m = mixer.clone();
    ss.on_toggle_vst_auto_scale(move |on| m.borrow_mut().config.vst_auto_scale = on);
    let m = mixer.clone();
    ss.on_toggle_vst_sandbox(move |on| {
        let mut m = m.borrow_mut();
        m.config.vst_sandbox = on;
        crate::plugins::set_sandbox_enabled(on);
        m.persist_config();
    });

    let m = mixer.clone();
    let md = models.clone();
    ss.on_select_device(move |idx| {
        let mut m = m.borrow_mut();
        let selected = md.borrow().devices.get(idx).map(|d| d.instance_id.clone());
        if idx > 0 && selected.is_none() {
            return;
        }
        if m.config.selected_device_id != selected {
            m.config.selected_device_id = selected;
            m.persist_config();
            m.recover_hardware();
            m.refresh_devices();
        }
    });

    let m = mixer.clone();
    ss.on_set_capture_buf(move |idx| {
        if let Some(&ms) = BUFFER_OPTIONS_MS.get(idx as usize) {
            let mut m = m.borrow_mut();
            m.config.buffers.input = ms;
            m.refresh_devices();
        }
    });

    let m = mixer.clone();
    ss.on_set_playback_buf(move |idx| {
        if let Some(&ms) = BUFFER_OPTIONS_MS.get(idx as usize) {
            let mut m = m.borrow_mut();
            m.config.buffers.output = ms;
            m.refresh_devices();
        }
    });

    let m = mixer.clone();
    ss.on_toggle_exclusive_monitor(move |on| {
        let mut m = m.borrow_mut();
        m.config.monitor_exclusive = on;
        let _ = m.controls.send(audio::Control::ExclusiveMonitor(on));
    });

    let m = mixer.clone();
    ss.on_toggle_ultra_low_latency(move |on| {
        let mut m = m.borrow_mut();
        m.config.ultra_low_latency = on;
        crate::asio::set_ultra_low_latency(on);
        openwave::realtime::configure_process_for_audio(on);
        let _ = m.controls.send(audio::Control::UltraLowLatency(on));
    });

    let m = mixer.clone();
    ss.on_refresh_devices(move || {
        let mut m = m.borrow_mut();
        m.refresh_devices();
        m.recover_hardware();
    });

    let m = mixer.clone();
    ss.on_set_sample_rate(move |idx| {
        let rate = if idx == 1 { 96_000 } else { 48_000 };
        let mut m = m.borrow_mut();
        if let Some(instance_id) =
            m.device.as_ref().and_then(|r| r.settings.as_ref().ok()).map(|s| s.instance_id.clone())
        {
            m.device_dialog =
                Some(DeviceDialog::Confirm { change: DeviceChange::SampleRate(rate), instance_id });
        }
    });

    let m = mixer.clone();
    ss.on_update_firmware(move |custom| {
        let (instance_id, model, current) = {
            let m = m.borrow();
            let Some(s) = m.device.as_ref().and_then(|r| r.settings.as_ref().ok()) else { return };
            let Some(current) = s.firmware else { return };
            (s.instance_id.clone(), s.model(), wave3_firmware::Version(current))
        };
        let image = if custom {
            match preset::dialog(false, preset::FileKind::Firmware) {
                Ok(Some(path)) => wave3_firmware::read(&path, model).map(Arc::new),
                Ok(None) => return,
                Err(reason) => Err(reason),
            }
        } else {
            m.borrow()
                .firmware_images
                .iter()
                .find(|image| image.model == model)
                .cloned()
                .ok_or("Firmware image unavailable".to_owned())
        };
        let mut m = m.borrow_mut();
        match image {
            Ok(image) if image.version > current => {
                m.device_dialog = Some(DeviceDialog::Confirm {
                    change: DeviceChange::Firmware(image),
                    instance_id,
                })
            }
            Ok(_) => m.backup_status = Some(Err(format!("Select firmware newer than {current}"))),
            Err(reason) => m.backup_status = Some(Err(format!("Firmware check failed. {reason}"))),
        }
    });

    let m = mixer.clone();
    ss.on_toggle_perch_link(move |on| {
        let mut m = m.borrow_mut();
        m.set_stream_deck_enabled(on);
        m.persist_config();
    });
    let m = mixer.clone();
    ss.on_toggle_perch_control(move |on| {
        let mut m = m.borrow_mut();
        m.config.perch_control = on;
        crate::stream_deck::set_read_only(!on);
        m.notify_restored_mixes();
        m.persist_config();
    });
    ss.on_get_perch(move || {
        let _ = crate::updater::open_url(crate::updater::PERCH_URL);
    });
    let m = mixer.clone();
    ss.on_toggle_auto_check(move |on| {
        let mut m = m.borrow_mut();
        m.config.check_updates = on;
        m.persist_config();
    });

    let m = mixer.clone();
    ss.on_toggle_stream_deck(move |on| {
        m.borrow_mut().set_stream_deck_enabled(on);
    });

    let m = mixer.clone();
    ss.on_install_plugin(move || {
        m.borrow_mut().install_stream_deck_plugin();
    });

    let m = mixer.clone();
    ss.on_send_deck_profile(move || {
        m.borrow_mut().send_deck_profile(deck_profile::MODELS[0]);
    });

    let m = mixer.clone();
    let w = window.as_weak();
    ss.on_import_wave_link(move || {
        let path = config::installed_file();
        m.borrow_mut().import(path);
        if let Some(window) = w.upgrade() {
            window.global::<SettingsState>().invoke_sync_virtual_devices();
        }
    });

    let m = mixer.clone();
    ss.on_refresh_profiles(move || m.borrow_mut().refresh_profiles());
    let m = mixer.clone();
    ss.on_daily_backup_changed(move |enabled| m.borrow_mut().config.daily_backups = enabled);
    let m = mixer.clone();
    let w = window.as_weak();
    ss.on_manage_profile(move |name, save, delete| {
        m.borrow_mut().profile(name.as_str(), save, delete);
        if !save
            && !delete
            && let Some(window) = w.upgrade()
        {
            apply_appearance(&window, &m.borrow().config);
            window.global::<SettingsState>().invoke_sync_virtual_devices();
        }
    });

    let m = mixer.clone();
    ss.on_save_backup(move || {
        m.borrow_mut().backup_dialog(true);
    });

    let m = mixer.clone();
    let w = window.as_weak();
    ss.on_restore_backup(move || {
        m.borrow_mut().backup_dialog(false);
        if let Some(window) = w.upgrade() {
            apply_appearance(&window, &m.borrow().config);
            window.global::<SettingsState>().invoke_sync_virtual_devices();
        }
    });

    let m = mixer.clone();
    ss.on_forget_effects(move || {
        let mut m = m.borrow_mut();
        m.config.virtual_racks.clear();
        for id in m.virtual_hosts.keys().cloned().collect::<Vec<_>>() {
            let _ = m.virtual_rack(&id, RackCommand::Clear);
        }
        for ch in 0..driver_mix::CHANNELS.len() {
            m.config.strips[ch].rack.clear();
            let _ = m.hardware.send(wave3::Control::Rack(ch, RackCommand::Clear));
        }
    });

    let m = mixer.clone();
    let win_weak_upd = window.as_weak();
    ss.on_update_action(move || {
        let mut m = m.borrow_mut();
        match m.updater.phase {
            crate::updater::Phase::Unchecked
            | crate::updater::Phase::UpToDate
            | crate::updater::Phase::Failed(_) => m.updater.check(),
            crate::updater::Phase::Available => m.updater.download(),
            crate::updater::Phase::Ready { .. } => {
                m.persist_config();
                match m.updater.launch_installer() {
                    Ok(true) => {
                        m.tray = None;
                        if let Some(win) = win_weak_upd.upgrade() {
                            let _ = win.hide();
                        }
                        let _ = slint::quit_event_loop();
                    }
                    Ok(false) => {}
                    Err(err) => {
                        m.updater.phase = crate::updater::Phase::Failed(err);
                    }
                }
            }
            crate::updater::Phase::Checking | crate::updater::Phase::Downloading { .. } => {}
        }
    });

    let m = mixer.clone();
    ss.on_open_release_notes(move || {
        let m = m.borrow();
        let url = m.updater.release_url().unwrap_or_else(|| crate::updater::REPO_URL.to_owned());
        let _ = crate::updater::open_url(&url);
    });

    ss.on_open_github(move || {
        let _ = crate::updater::open_url(crate::updater::REPO_URL);
    });

    let m = mixer.clone();
    ss.on_modal_confirm(move || {
        let mut m = m.borrow_mut();
        if let Some(DeviceDialog::Confirm { change, instance_id }) = m.device_dialog.take() {
            m.begin_device_change(change, instance_id);
        }
    });

    let m = mixer.clone();
    ss.on_modal_close(move || {
        let mut m = m.borrow_mut();
        if !matches!(m.device_dialog, Some(DeviceDialog::Updating { .. })) {
            m.device_dialog = None;
        }
    });
}

fn played_bars(progress: f32) -> i32 {
    (progress * sound_check::WAVEFORM_BARS as f32).round() as i32
}

fn sync_sound_check(mic: &MicState<'_>, levels: &audio::Levels, models: &mut UiModels) {
    use sound_check::State;
    let state = levels.sound_check;
    if models.sc_state != state {
        models.sc_state = state;
        mic.set_sc_recording(state == State::Recording);
        mic.set_sc_playing(state == State::Playing);
        mic.set_sc_has_take(state != State::Empty);
        let label = match state {
            State::Recording => "Recording",
            State::Playing => "Playing",
            State::Preparing => "Preparing",
            State::Ready => "Ready",
            State::Empty => "0:00",
        };
        mic.set_sc_time(label.into());
    }
    if state == State::Playing {
        let played = played_bars(levels.sound_check_progress);
        if mic.get_sc_played_bars() != played {
            mic.set_sc_played_bars(played);
        }
    }
    for (i, prev) in models.sc_bars.iter_mut().enumerate() {
        let bar = levels.sound_check_waveform[i];
        if (*prev - bar).abs() > 0.005 {
            *prev = bar;
            models.sc_waveform.set_row_data(i, bar);
        }
    }
}

fn publish_mix_meters(ms: &MixerState<'_>, models: &UiModels) {
    let [mon_l, mon_r] = models.mix_meters[Bus::Monitor as usize];
    let [str_l, str_r] = models.mix_meters[Bus::Stream as usize];
    ms.set_monitor_l(mon_l);
    ms.set_monitor_r(mon_r);
    ms.set_stream_l(str_l);
    ms.set_stream_r(str_r);
}

fn virtual_reading<'a>(
    levels: Option<&'a audio::Levels>,
    id: &str,
) -> Option<&'a audio::VirtualReading> {
    levels?.virtual_readings.iter().find(|reading| reading.id.as_ref() == id)
}

impl ChannelApps {
    fn sync(
        &mut self,
        route: &str,
        source: &Weak<crate::app_routing::State>,
        icons_changed: bool,
        cache: &mut AppIconCache,
    ) -> (ModelRc<AppIconItem>, i32) {
        if icons_changed || !self.source.ptr_eq(source) {
            self.source = source.clone();
            let state = source.upgrade();
            let mut apps = state
                .iter()
                .flat_map(|s| &s.applications)
                .filter(|app| app.route.as_deref() == Some(route));
            let icons: Vec<_> = apps
                .by_ref()
                .take(3)
                .map(|app| {
                    let image = cache.get_or_queue(app.exe_path());
                    AppIconItem {
                        name: app.name.as_str().into(),
                        has_icon: image.is_some(),
                        icon: image.unwrap_or_default(),
                        live: true,
                    }
                })
                .collect();
            self.extra = apps.count() as i32;
            sync_vec_model(&self.rows, &icons);
        }
        (ModelRc::from(self.rows.clone()), self.extra)
    }
}

#[test]
fn channel_badges_track_snapshot_icon_and_channel_changes() {
    use crate::app_routing::{Application, State};
    let applications = (1..=6)
        .map(|id| {
            let mut app = Application::new(id, format!("app{id}.exe"));
            app.route = Some(if id == 2 { "virtual" } else { "Music" }.into());
            app
        })
        .collect();
    let snapshot = Rc::new(State { applications, targets: Vec::new() });
    let source = Rc::downgrade(&snapshot);
    let mut cache = AppIconCache::default();
    let mut channel = ChannelApps::default();
    let (rows, extra) = channel.sync("Music", &source, false, &mut cache);
    assert_eq!((rows.row_count(), extra), (3, 2));
    assert_eq!(rows.row_data(1).unwrap().name, "app3");
    let mut virtual_channel = ChannelApps::default();
    let (other, extra) = virtual_channel.sync("virtual", &source, false, &mut cache);
    assert_eq!((other.row_count(), extra), (1, 0));
    assert_eq!(other.row_data(0).unwrap().name, "app2");

    channel.rows.remove(0);
    channel.sync("Music", &source, false, &mut cache);
    assert_eq!(rows.row_count(), 2);
    cache.on_hide(&[]);
    channel.sync("Music", &source, cache.poll(), &mut cache);
    assert_eq!(rows.row_count(), 3);
    drop(snapshot);
    assert!(source.upgrade().is_none());
    let (_, extra) = channel.sync("Music", &Weak::new(), false, &mut cache);
    assert_eq!((rows.row_count(), extra), (0, 0));
}

fn channel_readings(
    levels: Option<&audio::Levels>,
) -> [Option<&audio::Reading>; driver_mix::CHANNELS.len()] {
    let mut readings = [None; driver_mix::CHANNELS.len()];
    if let Some(levels) = levels {
        for reading in &levels.sources {
            if let Some(index) = reading.channel {
                readings[index].get_or_insert(reading);
            }
        }
    }
    readings
}

fn sync_meters_fast(window: &MainWindow, page: Page, m: &Mixer, models: &mut UiModels) {
    let Some(Ok(levels)) = m.snapshot.as_ref() else {
        return;
    };
    let tick = MeterTick::new(&mut models.last_meter_tick);
    for (idx, reading) in channel_readings(Some(levels)).into_iter().enumerate() {
        let meter = &mut models.ch_meters[idx];
        meter.update_reading(&tick, reading);
        if page == Page::Mixer {
            meter.publish(&models.channels, idx, 0.001);
        }
    }
    if matches!(page, Page::Mixer | Page::Effects) {
        for (id, channel) in &mut models.virtual_channels {
            let raw = virtual_reading(Some(levels), id).map_or([0.0; 2], |reading| reading.peak);
            channel.meter.update(&tick, raw);
            channel.meter.publish(&models.channels, channel.index, 0.0);
        }
    }
    tick.update_mix(models, levels);
    match page {
        // multicat: the home screen shows the mixes and the mic card together.
        Page::Mixer => {
            publish_mix_meters(&window.global::<MixerState>(), models);
            let mic = window.global::<MicState>();
            mic.set_level_l(models.ch_meters[0].levels[0]);
            mic.set_level_r(models.ch_meters[0].levels[1]);
        }
        Page::Microphone => {
            let mic = window.global::<MicState>();
            mic.set_level_l(models.ch_meters[0].levels[0]);
            mic.set_level_r(models.ch_meters[0].levels[1]);
            sync_sound_check(&mic, levels, models);
        }
        Page::Effects => {
            let ch = m.rack_target.min(driver_mix::CHANNELS.len() - 1);
            let fx = window.global::<EffectsState>();
            let [left, right] = m
                .rack_virtual_target
                .as_ref()
                .and_then(|id| models.virtual_channels.get(id))
                .map_or(models.ch_meters[ch].levels, |channel| channel.meter.levels);
            fx.set_gate_input_l(left);
            fx.set_gate_input_r(right);
        }
        _ => {}
    }
}

fn sync_ui(
    window: &MainWindow,
    page: Option<Page>,
    m: &mut Mixer,
    icon_cache: &mut AppIconCache,
    models: &mut UiModels,
) {
    let icons = window.global::<Icons>();
    let ms = window.global::<MixerState>();
    let mic = window.global::<MicState>();
    let ss = window.global::<SettingsState>();
    let ui = window.global::<Ui>();
    let tick = page.map(|_| MeterTick::new(&mut models.last_meter_tick));

    let levels = m.snapshot.as_ref().and_then(|sample| sample.as_ref().ok());
    let universal = levels.is_some_and(|l| l.universal_mode);
    let dev_settings = m.device.as_ref().and_then(|r| r.settings.as_ref().ok());
    let rate_khz = m.sample_rate / 1000;

    let dev_name = if let Some(s) = dev_settings {
        s.model().display_name()
    } else if universal {
        "Universal Mixer"
    } else {
        "Elgato Wave:3"
    };
    ms.set_device_label(SharedString::from(format!("{dev_name}, {rate_khz} kHz")));
    ms.set_universal_mode(universal);
    ms.set_device_connected(dev_settings.is_some());
    ms.set_audio_ready(levels.is_some());
    ms.set_audio_error(match m.snapshot.as_ref() {
        Some(Err(e)) => SharedString::from(e.as_str()),
        _ => SharedString::default(),
    });

    let icons_changed = page.is_some() && icon_cache.poll();
    models.apps_dirty |= icons_changed;
    let routes = m.routing.as_ref().and_then(|r| r.as_ref().ok());
    let source = routes.map(Rc::downgrade).unwrap_or_default();
    let routing_apps = routes.map(|s| s.applications.as_slice()).unwrap_or(&[]);
    // Before the first routing scan, assume channels are routable rather than flicker them out.
    let routable = |key: &str| routes.is_none_or(|s| s.targets.iter().any(|t| t == key));

    if page.is_some() {
        models.captures.sync(levels.map(|l| &l.external_inputs), |ep| &ep.label);
    }

    let mut hidden_count = 0i32;
    let readings = channel_readings(levels);
    for (idx, &raw_name) in driver_mix::CHANNELS.iter().enumerate() {
        let strip = &m.config.strips[idx];
        let display_name = strip
            .alias
            .as_deref()
            .or_else(|| readings[idx].map(|reading| reading.title.as_ref()))
            .unwrap_or(raw_name);
        let (r, g, b) = channel_tint(raw_name);
        let reading = readings[idx];
        let meter = &mut models.ch_meters[idx];
        if let Some(tick) = &tick {
            meter.update_reading(tick, reading);
        }

        let builtin_on = strip.builtin_dsp.is_active();
        let vst_on = m.device.as_ref().is_some_and(|rep| rep.racks[idx].iter().any(|e| e.enabled));

        let (apps, extra_apps) =
            models.channel_apps[idx].sync(raw_name, &source, icons_changed, icon_cache);

        let hidden = idx > 0 && m.config.hidden_channels[idx];
        if hidden {
            hidden_count += 1;
        }
        let show_in_win = levels
            .and_then(|l| l.wave_endpoints.get(idx))
            .and_then(Option::as_ref)
            .is_none_or(|ep| ep.visible);
        let cap_idx =
            strip.external_input.as_deref().map_or(0, |id| models.captures.index(|ep| ep.id == id));

        let row = ChannelRow {
            index: idx as i32,
            virtual_id: SharedString::default(),
            name: SharedString::from(display_name),
            raw_name: SharedString::from(raw_name),
            icon: channel_icon(&icons, raw_name),
            tint: Color::from_rgb_u8(r, g, b),
            monitor: strip.monitor.gain,
            stream: strip.stream.gain,
            monitor_muted: strip.monitor.muted,
            stream_muted: strip.stream.muted,
            linked: strip.link_faders,
            fx_on: builtin_on || vst_on || (idx == 0 && m.config.speech_enabled),
            hero: idx == 0,
            routable: routable(raw_name),
            hidden,
            show_in_windows: show_in_win,
            capture_index: cap_idx,
            stream_available: dev_settings.is_some() || universal,
            available: reading.is_none_or(|rd| rd.error.is_none()),
            error_text: reading
                .and_then(|rd| rd.error.as_deref())
                .map(SharedString::from)
                .unwrap_or_default(),
            apps,
            extra_apps,
            ..Default::default()
        };
        meter.sync_row(&models.channels, row, 0.002);
    }
    let mut row_count = driver_mix::CHANNELS.len();
    let virtual_inputs = m
        .config
        .virtual_mixer
        .devices
        .iter()
        .filter(|device| device.spec.direction == openwave::vdev::VirtualDirection::Input);
    models
        .virtual_channels
        .retain(|id, _| virtual_inputs.clone().any(|device| &device.spec.id == id));
    for device in virtual_inputs {
        let id = &device.spec.id;
        let channel = models.virtual_channels.entry(id.clone()).or_default();
        let (apps, extra_apps) = channel.apps.sync(id, &source, icons_changed, icon_cache);
        let fallback = crate::vdev_mixer::ChannelMix::default();
        let mix = m.config.virtual_channel_mix.get(id).unwrap_or(&fallback);
        let [stream, monitor] = mix.levels;
        hidden_count += i32::from(mix.hidden);
        let row = ChannelRow {
            index: row_count as i32,
            virtual_id: id.as_str().into(),
            raw_name: id.as_str().into(),
            name: device.spec.name.as_str().into(),
            // multicat: virtual channels named like the classic ones get the same icon and colour.
            icon: if driver_mix::channel(device.spec.name.as_str()).is_some() {
                channel_icon(&icons, device.spec.name.as_str())
            } else {
                icons.get_speaker()
            },
            tint: {
                let (r, g, b) = channel_tint(device.spec.name.as_str());
                Color::from_rgb_u8(r, g, b)
            },
            monitor: monitor.sanitize().gain,
            stream: stream.sanitize().gain,
            monitor_muted: monitor.muted,
            stream_muted: stream.muted,
            linked: mix.linked,
            fx_on: mix.dsp.is_active()
                || mix.voice_enabled
                || m.virtual_hosts.get(id).is_some_and(|host| host.info.iter().any(|e| e.enabled)),
            hidden: mix.hidden,
            available: m
                .virtual_graph
                .as_ref()
                .is_some_and(|graph| graph.pcm.iter().any(|(active, _)| active == id)),
            show_in_windows: true,
            routable: routable(id),
            stream_available: true,
            apps,
            extra_apps,
            ..Default::default()
        };
        channel.index = row_count;
        if let Some(tick) = &tick {
            let raw = virtual_reading(levels, id).map_or([0.0; 2], |reading| reading.peak);
            channel.meter.update(tick, raw);
        }
        channel.meter.sync_row(&models.channels, row, 0.0);
        row_count += 1;
    }
    while models.channels.row_count() > row_count {
        models.channels.remove(models.channels.row_count() - 1);
    }
    let (all, shown) = channel_orders(&models.channels.iter().collect::<Vec<_>>(), &m.config);
    sync_vec_model(&models.all_order, &all);
    sync_vec_model(&models.order, &shown);
    let (Some(page), Some(tick)) = (page, tick) else {
        models.last_page = None;
        return;
    };
    ms.set_hidden_count(hidden_count);
    models.outputs.sync(levels.map(|l| &l.outputs), |ep| &ep.label);
    let output_index = |id: Option<&str>| id.map_or(0, |id| models.outputs.index(|ep| ep.id == id));
    if page == Page::Mixer && ms.get_matrix() {
        let config = &m.config.virtual_mixer;
        let mixes = config
            .custom_outputs()
            .map(|d| VirtualDeviceRow {
                id: d.spec.id.as_str().into(),
                name: d.spec.name.as_str().into(),
                output: true,
            })
            .collect::<Vec<_>>();
        let output_indices = config
            .custom_outputs()
            .map(|d| output_index(d.playback.as_deref()))
            .collect::<Vec<_>>();
        let mut cells = Vec::with_capacity((row_count + 1) * mixes.len());
        for input in std::iter::once(SharedString::default())
            .chain(models.channels.iter().map(|ch| ch.raw_name))
        {
            for mix in &mixes {
                let level = config.custom_level(&mix.id, &input).unwrap();
                cells.push(MatrixLevel { gain: level.gain, muted: level.muted });
            }
        }
        sync_vec_model(&models.custom_levels, &cells);
        sync_vec_model(&models.custom_output_indices, &output_indices);
        sync_vec_model(&models.custom_mixes, &mixes);
    }
    if ui.get_sheet_open() {
        let cur = ms.get_sheet_ch();
        let selected = if cur.virtual_id.is_empty() {
            models.channels.row_data(cur.index.max(0) as usize)
        } else {
            models
                .channels
                .iter()
                .skip(driver_mix::CHANNELS.len())
                .find(|row| row.virtual_id == cur.virtual_id)
        };
        if let Some(row) = selected {
            ui.set_sheet_channel(row.index);
            if cur.index != row.index
                || cur.name != row.name
                || cur.hero != row.hero
                || cur.capture_index != row.capture_index
                || cur.linked != row.linked
                || cur.show_in_windows != row.show_in_windows
            {
                ms.set_sheet_ch(row);
            }
        } else {
            ui.set_sheet_open(false);
        }
    }
    ms.set_monitor_output_index(output_index(m.config.monitor_output.as_deref()));
    ms.set_stream_output_index(output_index(m.config.stream_output.as_deref()));
    publish_master(&ms, Bus::Monitor, &m.config);
    publish_master(&ms, Bus::Stream, &m.config);
    ms.set_listen_active(m.config.listen);
    ms.set_listen_stream(m.config.audition_stream);
    ms.set_monitor_fallback(m.config.monitor_fallback);
    if let Some(l) = levels {
        tick.update_mix(models, l);
        publish_mix_meters(&ms, models);
    }

    ms.set_virtual_stream(m.virtual_requested[Bus::Stream as usize]);
    ms.set_virtual_monitor(m.virtual_requested[Bus::Monitor as usize]);
    ms.set_virtual_micfx(m.virtual_requested[Bus::MicrophoneFx as usize]);
    mic.set_mic_muted(m.mic_muted());
    sync_hardware(&mic, m, page);
    publish_processing(&mic, &m.config);

    let ch = m.rack_target.min(driver_mix::CHANNELS.len() - 1);
    if let Some(id) = &m.rack_virtual_target {
        if let Some(channel) = models.virtual_channels.get(id) {
            ui.set_effects_channel(channel.index as i32);
        } else {
            m.rack_virtual_target = None;
            ui.set_effects_channel(ch as i32);
        }
    }
    match page {
        Page::Mixer => {
            sync_microphone(&mic, m, models, dev_name);
            sync_apps(window, m, models, routing_apps, icon_cache);
        }
        Page::Microphone => sync_microphone(&mic, m, models, dev_name),
        Page::Effects => effects::sync(window, m, models, ch),
        Page::Settings => sync_settings(&ss, m, models, dev_name),
        _ => {}
    }
    icon_cache.load_queued(routing_apps);
    models.last_page = Some(page);

    if let Some(dialog) = &m.device_dialog {
        ss.set_modal_open(true);
        match dialog {
            DeviceDialog::Confirm { change, .. } => {
                ss.set_modal_title(SharedString::from(change.heading()));
                ss.set_modal_busy(false);
                match change {
                    DeviceChange::Firmware(image) => {
                        ss.set_modal_body(SharedString::from(format!(
                            "Install {} firmware {}? Mixing will pause. Keep the device connected until it restarts.",image.model.display_name(),image.version
                        )));
                        ss.set_modal_confirm_label(SharedString::from("Install"));
                    }
                    DeviceChange::SampleRate(rate) => {
                        ss.set_modal_body(SharedString::from(format!(
                            "Switch to {} kHz? Audio pauses briefly during the switch.",
                            rate / 1000
                        )));
                        ss.set_modal_confirm_label(SharedString::from("Switch"));
                    }
                }
            }
            DeviceDialog::Updating { change, message, .. } => {
                ss.set_modal_title(SharedString::from(change.heading()));
                ss.set_modal_body(SharedString::from(message.as_str()));
                ss.set_modal_busy(true);
                ss.set_modal_confirm_label(SharedString::default());
            }
            DeviceDialog::Finished(change, res) => {
                ss.set_modal_title(SharedString::from(change.heading()));
                ss.set_modal_busy(false);
                ss.set_modal_confirm_label(SharedString::default());
                ss.set_modal_body(SharedString::from(match res {
                    Ok(msg) => msg.as_str(),
                    Err(err) => err.as_str(),
                }));
            }
        }
    } else {
        ss.set_modal_open(false);
    }

    let double_monitoring = m.device.as_ref().is_some_and(|report| {
        let Some(bus @ (Bus::Monitor | Bus::Stream)) = report.direct_headphones else {
            return false;
        };
        let Ok(settings) = &report.settings else { return false };
        let mic = &m.config.strips[0];
        let send = if bus == Bus::Stream { mic.stream } else { mic.monitor };
        m.config.listen
            && settings.supports_wave3_uac_controls()
            && !settings.muted
            && !settings.headphones_muted
            && (1..100).contains(&settings.pc_mix)
            && send.effective() > 0.0
            && m.config.masters[bus as usize].effective() > 0.0
    });
    ui.set_double_monitoring(double_monitoring);

    let banner_err: Option<String> = m
        .deck_error
        .clone()
        .or_else(|| m.startup_error.clone())
        .or_else(|| m.routing.as_ref().and_then(|r| r.as_ref().err().cloned()))
        .or_else(|| {
            m.device.as_ref().and_then(|rep| rep.rack_errors.iter().flatten().next().cloned())
        })
        .or_else(|| m.device.as_ref().and_then(|rep| rep.processing_error.clone()))
        .or_else(|| levels.and_then(|l| l.sound_check_error.clone()))
        .or_else(|| levels.and_then(|l| l.endpoint_error.as_ref()).map(|(_, err)| err.clone()))
        .or_else(|| m.config.import_effect_issues.first().cloned());
    if banner_err != models.last_banner_err {
        models.last_banner_err = banner_err.clone();
        ui.set_banner_text(banner_err.map(SharedString::from).unwrap_or_default());
    }

    if let Some(msg) = m.take_toast_message() {
        let lower = msg.to_ascii_lowercase();
        let is_err = lower.contains("failed")
            || lower.contains("could not")
            || lower.contains("error")
            || lower.contains("not found")
            || lower.contains("blocked");
        ui.set_toast_text(SharedString::from(msg));
        ui.set_toast_is_error(is_err);
        ui.set_toast_visible(true);
        models.toast_until = Some(Instant::now() + Duration::from_secs(4));
    } else if models.toast_until.is_some_and(|deadline| Instant::now() >= deadline) {
        models.toast_until = None;
        ui.set_toast_visible(false);
    }
}

fn sync_hardware(mic: &MicState<'_>, m: &Mixer, page: Page) {
    if !matches!(page, Page::Mixer | Page::Microphone) {
        return;
    }
    let Some((report, s)) = m.device.as_ref().and_then(|r| Some((r, r.settings.as_ref().ok()?)))
    else {
        mic.set_gain_label("Mic".into());
        return;
    };
    if m.hardware.confirmed(report, Field::Gain) {
        publish_gain(mic, (s.gain_db / s.model().gain_limit()).clamp(0.0, 1.0), s.gain_db);
    }
    // multicat: headphones and monitor balance live on the home (Mixer) screen too.
    if m.hardware.confirmed(report, Field::Phantom) {
        mic.set_phantom(s.phantom.unwrap_or_default());
    }
    if m.hardware.confirmed(report, Field::LowImpedance) {
        mic.set_low_impedance(s.low_impedance.unwrap_or_default());
    }
    if let Some(fx) = &s.wave_fx
        && m.hardware.confirmed(report, Field::WaveFx)
    {
        mic.set_fx_low_cut(fx.low_cut);
        mic.set_fx_expander(fx.expander);
        mic.set_fx_voice_tune(fx.voice_tune);
        mic.set_fx_compressor(fx.compressor);
        mic.set_fx_strength(f32::from(fx.strength) / 100.);
        if let Some(lights) = &fx.lights {
            mic.set_fx_ring(f32::from(lights.ring) / 255.);
            mic.set_fx_meter(f32::from(lights.meter) / 255.);
            mic.set_fx_gain_color(lights.colors[0].as_str().into());
            mic.set_fx_hp_color(lights.colors[1].as_str().into());
            mic.set_fx_mix_color(lights.colors[2].as_str().into());
        }
    }
    if m.hardware.confirmed(report, Field::Brightness) {
        mic.set_brightness(f32::from(s.brightness.unwrap_or_default()) / 255.);
    }
    if m.hardware.confirmed(report, Field::Clipguard) {
        mic.set_clipguard(s.clipguard);
    }
    if m.hardware.confirmed(report, Field::Headphones) {
        let raw_hp = (s.headphone_db * 256.0).round().clamp(f32::from(i16::MIN), 0.0) as i16;
        publish_headphones(mic, wave3::legacy_headphone_volume(raw_hp) as f32, s.headphone_db);
    }
    if m.hardware.confirmed(report, Field::HeadphoneMute) {
        mic.set_hp_muted(s.headphones_muted);
    }
    if m.hardware.confirmed(report, Field::PcMix) {
        let pc_pct = 100u8.saturating_sub(s.pc_mix);
        mic.set_pc_mix(f32::from(pc_pct) / 100.0);
    }
    if m.hardware.confirmed(report, Field::Dial) {
        mic.set_dial_index(
            s.dial.and_then(|d| wave3::Dial::ALL.iter().position(|&x| x == d)).unwrap_or(0) as i32,
        );
    }
    mic.set_led_dir_available(s.led_flipped.is_some());
    if m.hardware.confirmed(report, Field::LedFlipped) {
        mic.set_led_dir(i32::from(s.led_flipped == Some(true)));
    }
}

fn sync_microphone(mic: &MicState<'_>, m: &Mixer, models: &mut UiModels, dev_name: &str) {
    let dev_settings = m.device.as_ref().and_then(|r| r.settings.as_ref().ok());
    let rate_khz = m.sample_rate / 1000;
    let levels = m.audio_levels();
    mic.set_device_name(SharedString::from(dev_name));
    mic.set_hardware_available(dev_settings.is_some_and(|s| {
        s.supports_wave3_uac_controls()
            || s.model().control_bytes().is_some()
            || s.wave_fx.is_some()
    }));
    mic.set_wave3_controls(dev_settings.is_some_and(|s| s.supports_wave3_uac_controls()));
    mic.set_wave_fx(dev_settings.is_some_and(|s| s.wave_fx.is_some()));
    mic.set_wave_pro(dev_settings.is_some_and(|s| s.model() == wave3::DeviceModel::WaveXlrPro));
    mic.set_fx_lights(
        dev_settings.is_some_and(|s| s.wave_fx.as_ref().is_some_and(|fx| fx.lights.is_some())),
    );
    mic.set_xlr_controls(dev_settings.is_some_and(|s| s.phantom.is_some()));
    mic.set_has_impedance(dev_settings.is_some_and(|s| s.low_impedance.is_some()));
    mic.set_has_brightness(dev_settings.is_some_and(|s| s.brightness.is_some()));
    if let Some(s) = dev_settings {
        let fw = s
            .firmware
            .map(|[a, b, c]| format!("Firmware {a}.{b}.{c}, {rate_khz} kHz"))
            .unwrap_or_else(|| format!("{rate_khz} kHz"));
        mic.set_subtitle(SharedString::from(fw));
    } else {
        mic.set_subtitle(SharedString::from(format!("Windows capture device, {rate_khz} kHz")));
        mic.set_led_dir_available(false);
    }
    mic.set_level_l(models.ch_meters[0].levels[0]);
    mic.set_level_r(models.ch_meters[0].levels[1]);
    if let Some(l) = levels {
        sync_sound_check(mic, l, models);
    }
    publish_preview(mic, m);
}

fn publish_preview(mic: &MicState<'_>, m: &Mixer) {
    mic.set_sc_preview_dsp(m.sound_check_builtin_dsp);
    mic.set_sc_preview_low_cut(m.sound_check_low_cut);
    mic.set_sc_preview_speech(m.sound_check_speech);
    mic.set_sc_preview_vst(m.sound_check_vst);
}

fn sync_apps(
    window: &MainWindow,
    m: &Mixer,
    models: &mut UiModels,
    routing_apps: &[crate::app_routing::Application],
    icon_cache: &mut AppIconCache,
) {
    let icons = window.global::<Icons>();
    if window.global::<AppsState>().get_dragging() {
        return;
    }
    let mut col_rows = app_columns(&models.channels, icons.get_monitor());
    col_rows[1..].sort_by_key(|row| m.config.channel_place(&row.route));
    models.apps_dirty |= sync_vec_model(&models.app_columns, &col_rows);

    if m.routing_update.is_none() || models.last_page != Some(Page::Mixer) {
        let current = m.routing.as_ref().and_then(|r| r.as_ref().ok());
        if !models.apps_dirty
            && models.last_page == Some(Page::Mixer)
            && current.zip(models.displayed_apps.as_ref()).is_some_and(|(a, b)| Rc::ptr_eq(a, b))
        {
            return;
        }
        models.apps_dirty = false;
        models.displayed_apps = current.cloned();
        let rows = routing_apps.iter().enumerate().map(|(i, app)| {
            let column = app
                .route
                .as_deref()
                .and_then(|id| col_rows.iter().find(|row| row.route == id))
                .map_or(0, |row| row.col_index);
            let img = icon_cache.get_or_queue(app.exe_path());
            AppSessionRow {
                index: i as i32,
                name: SharedString::from(app.name.as_str()),
                hint: match app.exe_path().file_stem().unwrap_or_default().to_string_lossy().to_ascii_lowercase().as_str() {
                    "discord" | "discordptb" | "discordcanary" => "Discord: choose the same output in Voice & Video. Set your microphone input separately.",
                    "obs64" | "obs32" => "OBS: select the mix as an audio input source. Check the monitoring device separately.",
                    "teams" | "ms-teams" | "zoom" | "zoomworkplace" | "skype" => "Calls may use a separate speaker. Choose the same playback channel in the app's audio settings.",
                    "chrome" | "msedge" | "firefox" | "brave" => "A meeting tab can override the browser route. Check the speaker selected in the meeting.",
                    _ => "",
                }.into(),
                has_icon: img.is_some(),
                icon: img.unwrap_or_default(),
                column,
                slot: 0,
            }
        });
        let mut rows = rows.collect::<Vec<_>>();
        place_apps(window, models, &mut rows);
        sync_vec_model(&models.apps, &rows);
    }
}

/// Numbers the apps on each channel, so the screen knows where to draw their icons.
fn place_apps(window: &MainWindow, models: &UiModels, rows: &mut [AppSessionRow]) {
    let counts = number_apps(rows, models.channels.row_count());
    window.global::<AppsState>().set_loose(counts[0]);
    sync_vec_model(&models.app_counts, &counts);
}

fn number_apps(rows: &mut [AppSessionRow], channels: usize) -> Vec<i32> {
    let mut counts = vec![0; channels.max(1)];
    for row in rows {
        if let Some(count) = counts.get_mut(row.column.max(0) as usize) {
            row.slot = *count;
            *count += 1;
        }
    }
    counts
}

#[test]
fn apps_are_numbered_within_their_channel() {
    let mut rows = [2, 0, 2, 1, 2].map(|column| AppSessionRow { column, ..Default::default() });
    assert_eq!(number_apps(&mut rows, 4), [1, 1, 3, 0]);
    assert_eq!(rows.map(|row| row.slot), [0, 0, 1, 0, 2]);
}

/// Remembers where an app belongs, so it goes back there every time it opens.
fn remember_route(config: &mut config::MixerConfig, exe: &str, channel: Option<&str>) {
    let same = |r: &crate::app_routing::SavedRoute| r.executable.eq_ignore_ascii_case(exe);
    config.auto_app_routes.retain(|r| !same(r));
    config.pending_app_routes.retain(|r| !same(r));
    if let Some(channel) = channel {
        config.auto_app_routes.push(crate::app_routing::SavedRoute {
            executable: exe.to_owned(),
            channel: channel.to_owned(),
        });
    }
}

#[test]
fn routes_are_remembered_once_and_forgotten_on_windows_default() {
    let mut config = config::MixerConfig::default();
    remember_route(&mut config, r"C:\Apps\Song.exe", Some("Music"));
    remember_route(&mut config, r"c:\apps\song.exe", Some("Game"));
    assert_eq!(config.auto_app_routes.len(), 1);
    assert_eq!(config.auto_app_routes[0].channel, "Game");
    remember_route(&mut config, r"C:\Apps\Song.exe", None);
    assert!(config.auto_app_routes.is_empty());
}

/// Channels in the user's order: every one that can be shown, and the ones that are.
fn channel_orders(rows: &[ChannelRow], config: &config::MixerConfig) -> (Vec<i32>, Vec<i32>) {
    let mut all: Vec<_> = rows
        .iter()
        .filter(|row| row.hero || row.routable || (!row.virtual_id.is_empty() && row.available))
        .collect();
    all.sort_by_key(|row| config.channel_place(&row.raw_name));
    let shown = all.iter().filter(|row| !row.hidden).map(|row| row.index).collect();
    (all.iter().map(|row| row.index).collect(), shown)
}

/// Swaps a channel with the next one shown in that direction, and returns every id in order.
fn moved_channel(
    rows: &[ChannelRow],
    config: &config::MixerConfig,
    index: i32,
    by: i32,
) -> Option<Vec<String>> {
    let (mut all, shown) = channel_orders(rows, config);
    let at = shown.iter().position(|&i| i == index)?;
    let other = *shown.get(at.checked_add_signed(by.signum() as isize)?)?;
    let from = all.iter().position(|&i| i == index)?;
    let to = all.iter().position(|&i| i == other)?;
    let moved = all.remove(from);
    all.insert(to, moved);
    let key = |i: i32| rows.iter().find(|r| r.index == i).map(|r| r.raw_name.to_string());
    Some(all.into_iter().filter_map(key).collect())
}

#[test]
fn channels_move_past_hidden_ones_and_stop_at_the_ends() {
    let row = |index, name: &str, hidden| ChannelRow {
        index,
        raw_name: name.into(),
        hidden,
        hero: index == 0,
        routable: index != 4,
        ..Default::default()
    };
    let rows = [
        row(0, "Mic In", false),
        row(1, "System", false),
        row(2, "Music", true),
        row(3, "Game", false),
        row(4, "Aux 1", false),
    ];
    let mut config = config::MixerConfig::default();
    assert_eq!(channel_orders(&rows, &config), (vec![0, 1, 2, 3], vec![0, 1, 3]));
    config.channel_order = moved_channel(&rows, &config, 1, 1).unwrap();
    assert_eq!(channel_orders(&rows, &config).1, [0, 3, 1]);
    assert!(moved_channel(&rows, &config, 1, 1).is_none());
    assert!(moved_channel(&rows, &config, 0, -1).is_none());
    config.channel_order = moved_channel(&rows, &config, 1, -1).unwrap();
    assert_eq!(channel_orders(&rows, &config).1, [0, 1, 3]);
}

fn app_columns(channels: &VecModel<ChannelRow>, monitor: Image) -> Vec<AppColumnRow> {
    let mut col_rows = Vec::with_capacity(channels.row_count());
    col_rows.push(AppColumnRow {
        col_index: 0,
        route: SharedString::default(),
        name: SharedString::from("System default"),
        icon: monitor.clone(),
    });
    for row in channels.iter().skip(1).filter(|row| !row.hidden && row.routable) {
        col_rows.push(AppColumnRow {
            col_index: row.index,
            route: row.raw_name,
            name: row.name,
            icon: if row.virtual_id.is_empty() { row.icon } else { monitor.clone() },
        });
    }
    col_rows
}

#[test]
fn routing_columns_keep_original_indices_and_ids_after_hiding_channels() {
    let channels = VecModel::from(vec![
        ChannelRow::default(),
        ChannelRow { index: 1, hidden: true, ..Default::default() },
        ChannelRow {
            index: 2,
            raw_name: "Music".into(),
            name: "Songs".into(),
            routable: true,
            ..Default::default()
        },
        // No Windows device behind it: routing would fail, so it gets no column.
        ChannelRow { index: 3, raw_name: "Game".into(), ..Default::default() },
        ChannelRow {
            index: 9,
            raw_name: "abc".into(),
            virtual_id: "abc".into(),
            routable: true,
            ..Default::default()
        },
    ]);
    let columns = app_columns(&channels, Image::default());
    assert_eq!(columns.len(), 3);
    assert!(columns[0].route.is_empty());
    assert_eq!(columns[1].name, "Songs");
    assert_eq!((columns[1].col_index, columns[1].route.as_str()), (2, "Music"));
    assert_eq!((columns[2].col_index, columns[2].route.as_str()), (9, "abc"));
    let model = VecModel::default();
    assert!(sync_vec_model(&model, &columns));
    assert!(!sync_vec_model(&model, &columns));
    let mut renamed = columns.clone();
    renamed[1].name = "New name".into();
    assert!(sync_vec_model(&model, &renamed));
    assert!(sync_vec_model(&model, &renamed[..2]));
    assert!(sync_vec_model(&model, &columns));
    let columns = model;
    assert!(route_column(&columns, 0).unwrap().route.is_empty());
    assert!(route_column(&columns, 1).is_none());
    assert_eq!(route_column(&columns, 2).unwrap().route, "Music");
    assert_eq!(route_column(&columns, 9).unwrap().route, "abc");
    columns.push(AppColumnRow { col_index: 10, ..Default::default() });
    assert!(route_column(&columns, 10).is_none());
}

fn sync_settings(ss: &SettingsState<'_>, m: &Mixer, models: &mut UiModels, dev_name: &str) {
    let dev_settings = m.device.as_ref().and_then(|r| r.settings.as_ref().ok());
    ss.set_startup_mode(match m.startup {
        tray::StartupMode::Tray => 1,
        tray::StartupMode::MixOnly => 2,
        tray::StartupMode::Off => 0,
    });
    ss.set_hide_on_close(m.config.ui_hide_on_close);
    ss.set_keep_mix_on_quit(m.config.keep_kernel_mix_on_quit);
    let buffers = audio::Buffers::from_millis(m.config.buffers.input, m.config.buffers.output);
    let buffer_index = |ms| {
        BUFFER_OPTIONS_MS
            .iter()
            .position(|&option| option == ms)
            .expect("validated buffer duration") as i32
    };
    ss.set_capture_buf_idx(buffer_index(buffers.input));
    ss.set_playback_buf_idx(buffer_index(buffers.output));
    ss.set_exclusive_monitor(m.config.monitor_exclusive);
    ss.set_ultra_low_latency(m.config.ultra_low_latency);
    if let Some(Ok(levels)) = &m.snapshot
        && models.displayed_latency != Some(levels.latency)
    {
        models.displayed_latency = Some(levels.latency);
        ss.set_latency_summary(slint::format!("{}", levels.latency));
    }
    ss.set_daily_backups(m.config.daily_backups);
    if models.profile_revision != m.profiles.revision {
        models.profile_revision = m.profiles.revision;
        let names = m.profiles.names.iter().map(SharedString::from).collect::<Vec<_>>();
        ss.set_profiles(ModelRc::new(VecModel::from(names)));
    }
    ss.set_vst_auto_scale(m.config.vst_auto_scale);
    ss.set_vst_sandbox(m.config.vst_sandbox);
    models.devices.sync(m.device.as_ref().map(|r| &r.available_devices), |d| &d.name);
    let dev_idx = m
        .config
        .selected_device_id
        .as_deref()
        .map_or(0, |id| models.devices.index(|d| id.eq_ignore_ascii_case(&d.instance_id)));
    ss.set_device_index(dev_idx);
    ss.set_device_name(SharedString::from(dev_name));
    ss.set_sample_rate_idx(if m.sample_rate >= 96_000 { 1 } else { 0 });
    ss.set_stream_deck_available(m.experimental_stream_deck);
    ss.set_stream_deck_enabled(m.config.stream_deck_enabled);

    if let Some(s) = dev_settings {
        let fw_str = s
            .firmware
            .map(|[a, b, c]| format!("Firmware {a}.{b}.{c}"))
            .unwrap_or_else(|| "Unknown".into());
        ss.set_firmware_version(SharedString::from(fw_str));
        let version = m
            .firmware_images
            .iter()
            .find(|image| image.model == s.model())
            .map(|image| image.version);
        ss.set_can_pick_firmware(s.model().supports_firmware() && s.firmware.is_some());
        let can_update = match (s.firmware, version) {
            (Some(cur), Some(img)) => img > wave3_firmware::Version(cur),
            _ => false,
        };
        ss.set_firmware_update_available(can_update);
        ss.set_firmware_button_label(SharedString::from(
            if version.is_none() || s.firmware.is_none() {
                "Unavailable"
            } else if can_update {
                "Update firmware"
            } else {
                "Up to date"
            },
        ));
    } else {
        ss.set_firmware_version(SharedString::from("Not connected"));
        ss.set_can_pick_firmware(false);
        ss.set_firmware_update_available(false);
        ss.set_firmware_button_label(SharedString::from("Unavailable"));
    }

    ss.set_update_card(build_update_card(&m.updater));
    ss.set_auto_check(m.config.check_updates);
    ss.set_perch_linked(m.config.perch_link);
    ss.set_perch_control(m.config.perch_control);
    if models.last_perch_look.is_none_or(|t| t.elapsed() >= Duration::from_secs(2)) {
        models.last_perch_look = Some(Instant::now());
        ss.set_perch_running(crate::perch::running());
    }
    ss.set_perch_connected(m.deck.as_ref().is_some_and(crate::stream_deck::Bridge::linked));
    ss.set_perch_error(m.deck_error.as_deref().unwrap_or_default().into());
}

/// Fills the window with an example setup: made-up levels, a mic, and a few apps.
/// `MULTICAT_APPS` can name them, as `Name|path to exe|channel` separated by `;`.
fn pretend_setup(m: &mut Mixer) {
    use crate::app_routing::{Application, State, pretend};
    pretend();
    m.config.check_updates = false;
    let listed = std::env::var("MULTICAT_APPS").unwrap_or_else(|_| {
        "Song Player||Music;Web Browser||Browser;Voice Call||Voice Chat;Racing Game||Game;Notes||"
            .into()
    });
    let applications = listed
        .split(';')
        .enumerate()
        .map(|(i, app)| {
            let mut parts = app.split('|');
            let name = parts.next().unwrap_or_default().to_owned();
            let path = parts.next().filter(|p| !p.is_empty()).map_or(name.clone(), str::to_owned);
            let mut app = Application::new(i as u32 + 1, path);
            app.name = name;
            app.route = parts.next().filter(|r| !r.is_empty()).map(str::to_owned);
            app
        })
        .collect();
    let targets = ["System", "Game", "Voice Chat", "Music", "Browser"].map(str::to_owned).to_vec();
    m.config.channel_order =
        ["Mic In", "System", "Game", "Voice Chat", "Music", "Browser"].map(str::to_owned).to_vec();
    m.routing_update = None;
    m.routing = Some(Ok(Rc::new(State { applications, targets })));
    for (index, you, stream) in
        [(1, 0.8, 0.6), (2, 0.55, 0.3), (3, 0.6, 0.0), (4, 0.9, 0.9), (6, 0.75, 0.85)]
    {
        m.config.strips[index].monitor.gain = you;
        m.config.strips[index].stream.gain = stream;
    }
    m.config.strips[3].stream.muted = true;
}

/// What a Wave mic and a camera would report.
fn pretend_devices(win: &MainWindow) {
    let ms = win.global::<MixerState>();
    ms.set_audio_ready(true);
    ms.set_device_connected(true);
    ms.set_device_label("Wave XLR, 48 kHz".into());
    ms.set_monitor_l(0.62);
    ms.set_monitor_r(0.58);
    let rows = ms.get_channels();
    for (index, level) in [(0, 0.45), (2, 0.6), (4, 0.3), (6, 0.7)] {
        if let Some(mut row) = rows.row_data(index) {
            (row.level_l, row.level_r, row.peak_l) = (level, level * 0.93, level + 0.08);
            rows.set_row_data(index, row);
        }
    }
    let mic = win.global::<MicState>();
    mic.set_device_name("Elgato Wave XLR".into());
    mic.set_hardware_available(true);
    mic.set_gain_label("38 dB".into());
    mic.set_gain_norm(0.52);
    mic.set_level_l(0.45);
    mic.set_level_r(0.42);
    mic.set_headphones_label("−12 dB".into());
    mic.set_headphones_norm(0.7);
    let cam = win.global::<CameraState>();
    cam.set_found(true);
    cam.set_preview_on(true);
    cam.set_preview_state(2);
    cam.set_device_name("Elgato Facecam".into());
    let (w, h) = (640u32, 360u32);
    let mut picture = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(w, h);
    for (i, px) in picture.make_mut_slice().iter_mut().enumerate() {
        let (x, y) = (i as u32 % w, i as u32 / w);
        let shade = |low: u32, high: u32| (low + (high - low) * (x + y) / (w + h)) as u8;
        *px = slint::Rgba8Pixel {
            r: shade(58, 176),
            g: shade(84, 128),
            b: shade(96, 104),
            a: 255,
        };
    }
    cam.set_frame(Image::from_rgba8(picture));
    let control = |auto, value, label: &str| CamControl {
        supported: true,
        has_auto: true,
        has_manual: true,
        auto,
        value,
        label: label.into(),
    };
    cam.set_controls(ModelRc::new(VecModel::from(vec![
        control(false, 0.6, "1/128 s"),
        control(true, 0.5, "5000 K"),
        CamControl::default(),
        CamControl { has_auto: false, ..control(false, 0.2, "1.2×") },
        CamControl { has_auto: false, ..control(false, 0.55, "55%") },
    ])));
    cam.set_visible(ModelRc::new(VecModel::from(vec![0, 1, 3, 4])));
}

/// Draws the window with an example setup, uses it the way a mouse would, and saves pictures.
/// By default every redraw waits for the display's next refresh, and some graphics drivers keep the
/// processor busy for all of that wait. multicat already limits how often it redraws, and Windows
/// puts finished pictures on screen whole, so there is nothing to wait for.
fn draw_without_waiting(window: &slint::Window) {
    let _ = window.set_rendering_notifier(|state, api| {
        let slint::RenderingState::RenderingSetup = state else { return };
        let slint::GraphicsAPI::NativeOpenGL { get_proc_address } = api else { return };
        let set = get_proc_address(c"wglSwapIntervalEXT");
        // Windows answers small numbers instead of null for some missing functions.
        if (set as isize) > 3 {
            let set: unsafe extern "system" fn(i32) -> i32 = unsafe { std::mem::transmute(set) };
            unsafe { set(0) };
        }
    });
}

fn run_screenshot_sequence(
    window: &MainWindow,
    mixer: &Rc<RefCell<Mixer>>,
    icon_cache: &Rc<RefCell<AppIconCache>>,
    models: &Rc<RefCell<UiModels>>,
    dir: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    use slint::platform::{PointerEventButton, WindowEvent};
    type Step = Box<dyn Fn(&MainWindow, &RefCell<Mixer>)>;
    pretend_setup(&mut mixer.borrow_mut());
    window.global::<Theme>().set_reduce_motion(true);

    let at = slint::LogicalPosition::new;
    let press = move |x, y| WindowEvent::PointerPressed {
        position: at(x, y),
        button: PointerEventButton::Left,
    };
    let release = move |x, y| WindowEvent::PointerReleased {
        position: at(x, y),
        button: PointerEventButton::Left,
    };
    let show = |page: Page, settings: i32| -> Step {
        Box::new(move |win, _| {
            let ui = win.global::<Ui>();
            ui.set_page(page);
            ui.set_settings_page(settings);
            win.global::<AppsState>().set_menu(0);
        })
    };
    let menu = |kind, x: f32, y: f32| -> Step {
        Box::new(move |win, _| {
            win.global::<Ui>().set_page(Page::Mixer);
            let apps = win.global::<AppsState>();
            apps.set_menu_app(0);
            apps.set_menu_channel(4);
            apps.set_menu_x(x);
            apps.set_menu_y(y);
            apps.set_menu(kind);
        })
    };
    let theme = |index| -> Step {
        Box::new(move |win, _| {
            win.global::<Ui>().set_page(Page::Mixer);
            win.global::<AppsState>().set_menu(0);
            win.global::<Theme>().set_index(index);
        })
    };
    let mut steps: Vec<(&str, Step)> = vec![("", show(Page::Mixer, 0)), ("", show(Page::Mixer, 0))];
    steps.push(("main", show(Page::Mixer, 0)));
    // Where to press and let go, to try a real drag: `MULTICAT_FROM=x,y` and `MULTICAT_TO=x,y`.
    let spot = |name: &str| {
        std::env::var(name).ok().and_then(|v| {
            let (x, y) = v.split_once(',')?;
            Some((x.parse::<f32>().ok()?, y.parse::<f32>().ok()?))
        })
    };
    if let (Some((x, y)), Some((tx, ty))) = (spot("MULTICAT_FROM"), spot("MULTICAT_TO")) {
        let columns = |win: &MainWindow| {
            win.global::<AppsState>().get_apps().iter().map(|a| a.column).collect::<Vec<_>>()
        };
        steps.push((
            "drag",
            Box::new(move |win, _| {
                println!("Channels before the drag: {:?}", columns(win));
                win.window().dispatch_event(press(x, y));
                win.window()
                    .dispatch_event(WindowEvent::PointerMoved { position: at(x + 20., y + 20.) });
                win.window().dispatch_event(WindowEvent::PointerMoved { position: at(tx, ty) });
            }),
        ));
        steps.push((
            "dropped",
            Box::new(move |win, _| {
                win.window().dispatch_event(release(tx, ty));
            }),
        ));
        steps.push((
            "",
            Box::new(move |win, m| {
                println!("Channels after the drag: {:?}", columns(win));
                println!("Remembered: {}", m.borrow().config.auto_app_routes.len());
                win.window().dispatch_event(press(tx, ty));
                win.window().dispatch_event(release(tx, ty));
                println!("Menu after a click there: {}", win.global::<AppsState>().get_menu());
            }),
        ));
    }
    steps.extend([
        ("menu-app", menu(1, 560., 300.)),
        ("menu-channel", menu(2, 700., 330.)),
        ("menu-options", menu(3, 700., 230.)),
        ("menu-channels", menu(4, 700., 110.)),
        ("theme-paper", theme(1)),
        ("theme-ink", theme(2)),
        ("theme-plum", theme(3)),
        ("theme-tide", theme(4)),
        ("theme-glass", theme(5)),
        ("settings-glass", show(Page::Settings, 9)),
        ("", theme(0)),
        ("settings", show(Page::Settings, 0)),
        ("settings-theme", show(Page::Settings, 1)),
        ("settings-audio", show(Page::Settings, 2)),
        ("settings-perch", show(Page::Settings, 9)),
        ("settings-devices", show(Page::Settings, 7)),
        ("settings-backups", show(Page::Settings, 5)),
        ("settings-about", show(Page::Settings, 6)),
        (
            "settings-update",
            Box::new(|_, m| {
                let mut m = m.borrow_mut();
                m.updater.release = Some(crate::updater::Release {
                    app: "multicat".into(),
                    version: "0.3.0".into(),
                    file: "multicat-windows-x64.zip".into(),
                    sha256: String::new(),
                    size: 13_421_772,
                    notes: "Example of a new feature\nAnother one".into(),
                    published: "2027-01-15".into(),
                });
                m.updater.phase = crate::updater::Phase::Available;
            }),
        ),
        (
            "whats-new",
            Box::new(|win, _| {
                win.global::<Ui>().set_page(Page::Mixer);
                win.global::<SettingsState>().set_whats_new_open(true);
            }),
        ),
        (
            "about",
            Box::new(|win, _| {
                win.global::<SettingsState>().set_whats_new_open(false);
                win.global::<Ui>().set_about_open(true);
            }),
        ),
        (
            "microphone",
            Box::new(|win, _| {
                win.global::<Ui>().set_about_open(false);
                win.global::<Ui>().set_page(Page::Microphone);
            }),
        ),
        ("effects", show(Page::Effects, 0)),
        (
            "compact",
            Box::new(|win, _| {
                win.global::<Ui>().set_page(Page::Mixer);
                win.global::<WindowActions>().invoke_toggle_compact();
            }),
        ),
        // Last, because it takes the channels away.
        (
            "setup",
            Box::new(|win, m| {
                win.global::<Ui>().set_page(Page::Mixer);
                win.global::<Ui>().set_about_open(false);
                win.global::<WindowActions>().invoke_toggle_compact();
                let mut m = m.borrow_mut();
                m.routing = Some(Ok(Rc::new(crate::app_routing::State {
                    applications: Vec::new(),
                    targets: Vec::new(),
                })));
            }),
        ),
    ]);

    // Lets another program try the link against this example instead of a real mixer. The example
    // changes on its own meanwhile, the way someone using multicat would change it.
    if std::env::var_os("MULTICAT_LINK").is_some() {
        steps = vec![("", show(Page::Mixer, 0))];
        mixer.borrow_mut().deck = Some(crate::stream_deck::Bridge::open()?);
        for i in 0..130 {
            steps.push((
                "",
                Box::new(move |win, m| match i {
                    30 => win.global::<MixerState>().invoke_channel_move(4, -1),
                    45 => win.global::<MixerState>().invoke_channel_hide_toggled(3, "".into()),
                    60 => win.global::<SettingsState>().invoke_toggle_perch_control(false),
                    90 => win.global::<SettingsState>().invoke_toggle_perch_control(true),
                    129 => {
                        let m = m.borrow();
                        println!("Game ends at {:?}", m.config.strips[6].monitor);
                    }
                    _ => {}
                }),
            ));
        }
    }

    // How much processor time drawing costs: `MULTICAT_PACE` is redraws a second.
    if let Some(pace) =
        std::env::var("MULTICAT_PACE").ok().and_then(|p| p.parse::<f64>().ok()).filter(|p| *p > 0.)
    {
        let timer = Timer::default();
        let (weak, mut count) = (window.as_weak(), 0u32);
        pretend_devices(window);
        timer.start(TimerMode::Repeated, Duration::from_secs_f64(1. / pace), move || {
            let Some(win) = weak.upgrade() else { return };
            count += 1;
            let level = (count % 20) as f32 / 20.;
            let ms = win.global::<MixerState>();
            ms.set_monitor_l(level);
            if std::env::var_os("MULTICAT_PICTURES").is_some() {
                pretend_devices(&win);
            }
            let rows = ms.get_channels();
            for index in 0..rows.row_count() {
                if let Some(mut row) = rows.row_data(index) {
                    row.level_l = level;
                    rows.set_row_data(index, row);
                }
            }
            if f64::from(count) >= pace * 8. {
                let _ = slint::quit_event_loop();
            }
        });
        slint::run_event_loop_until_quit()?;
        return Ok(());
    }

    let dir = dir.to_path_buf();
    let win_weak = window.as_weak();
    let m_ref = mixer.clone();
    let icons_ref = icon_cache.clone();
    let models_ref = models.clone();
    let mut stage = 0usize;
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_millis(150), move || {
        let Some(win) = win_weak.upgrade() else {
            return;
        };
        if let Some((name, _)) = stage.checked_sub(1).and_then(|i| steps.get(i))
            && !name.is_empty()
            && let Ok(shot) = win.window().take_snapshot()
        {
            let path = dir.join(format!("{name}.png"));
            if crate::write_rgba_png(&path, shot.width(), shot.height(), shot.as_bytes()).is_ok() {
                println!("Saved {name}");
            }
        }
        let Some((_, step)) = steps.get(stage) else {
            let _ = win.hide();
            let _ = slint::quit_event_loop();
            return;
        };
        step(&win, &m_ref);
        let _ = m_ref.borrow_mut().serve_stream_deck();
        m_ref.borrow_mut().notify_stream_deck();
        let page = win.global::<Ui>().get_page();
        sync_ui(
            &win,
            Some(page),
            &mut m_ref.borrow_mut(),
            &mut icons_ref.borrow_mut(),
            &mut models_ref.borrow_mut(),
        );
        pretend_devices(&win);
        stage += 1;
    });
    slint::run_event_loop()?;
    Ok(())
}

fn build_update_card(updater: &crate::updater::Updater) -> UpdateCardData {
    use crate::updater::{Phase, format_bytes};

    let running = format!("You have {}", updater.running);
    let bullets_vec: Vec<SharedString> = match updater.phase {
        Phase::Available | Phase::Downloading { .. } | Phase::Ready { .. } => {
            updater.release_notes_bullets().into_iter().map(SharedString::from).collect()
        }
        _ => Vec::new(),
    };
    let bullets = ModelRc::from(Rc::new(VecModel::from(bullets_vec)));
    let has_notes_link =
        matches!(updater.phase, Phase::Available | Phase::Downloading { .. } | Phase::Ready { .. })
            && updater.release_url().is_some();

    match &updater.phase {
        Phase::Unchecked => UpdateCardData {
            look: SharedString::default(),
            icon_kind: 0,
            title: SharedString::from("Updates"),
            sub: SharedString::from(running),
            bar: 0,
            fraction: 0.0,
            status: SharedString::default(),
            bullets,
            action_label: SharedString::from("Check for updates"),
            action_primary: false,
            action_enabled: true,
            has_notes_link: false,
        },
        Phase::Checking => UpdateCardData {
            look: SharedString::default(),
            icon_kind: 0,
            title: SharedString::from("Checking for updates"),
            sub: SharedString::from(running),
            bar: 0,
            fraction: 0.0,
            status: SharedString::default(),
            bullets,
            action_label: SharedString::from("Checking…"),
            action_primary: false,
            action_enabled: false,
            has_notes_link: false,
        },
        Phase::UpToDate => UpdateCardData {
            look: SharedString::from("ok"),
            icon_kind: 1,
            title: SharedString::from("Up to date"),
            sub: SharedString::from(running),
            bar: 0,
            fraction: 0.0,
            status: SharedString::default(),
            bullets,
            action_label: SharedString::from("Check again"),
            action_primary: false,
            action_enabled: true,
            has_notes_link: false,
        },
        Phase::Available => {
            let (title, sub, has_asset) = if let Some(rel) = &updater.release {
                let mut meta = Vec::new();
                if !rel.published.is_empty() {
                    meta.push(format!("Released {}", rel.published));
                }
                if rel.size > 0 {
                    meta.push(format_bytes(rel.size));
                }
                let sub = if meta.is_empty() { String::new() } else { meta.join(", ") };
                (format!("multicat {}", rel.version), sub, true)
            } else {
                ("Update available".to_owned(), running, false)
            };
            UpdateCardData {
                look: SharedString::from("new"),
                icon_kind: 2,
                title: SharedString::from(title),
                sub: SharedString::from(sub),
                bar: 0,
                fraction: 0.0,
                status: SharedString::default(),
                bullets,
                action_label: SharedString::from(if has_asset {
                    "Download"
                } else {
                    "Open release"
                }),
                action_primary: true,
                action_enabled: true,
                has_notes_link,
            }
        }
        Phase::Downloading { done, total } => {
            let version = updater
                .release
                .as_ref()
                .map(|r| format!("Downloading v{}", r.version))
                .unwrap_or_else(|| "Downloading update".to_owned());
            let (fraction, status) = if *total > 0 {
                let frac = (*done as f32 / *total as f32).clamp(0.0, 1.0);
                let pct = (frac * 100.0).round() as u32;
                (frac, format!("{pct}%, {} / {}", format_bytes(*done), format_bytes(*total)))
            } else {
                (0.0, format!("{} downloaded", format_bytes(*done)))
            };
            UpdateCardData {
                look: SharedString::from("new"),
                icon_kind: 2,
                title: SharedString::from(version),
                sub: SharedString::from(running),
                bar: 1,
                fraction,
                status: SharedString::from(status),
                bullets,
                action_label: SharedString::from("Downloading…"),
                action_primary: false,
                action_enabled: false,
                has_notes_link,
            }
        }
        Phase::Ready { .. } => {
            let title = updater
                .release
                .as_ref()
                .map(|r| format!("multicat {}", r.version))
                .unwrap_or_else(|| "Update ready".to_owned());
            UpdateCardData {
                look: SharedString::from("ok"),
                icon_kind: 4,
                title: SharedString::from(title),
                sub: SharedString::from(running),
                bar: 2,
                fraction: 1.0,
                status: SharedString::from("Ready. Windows will ask for permission once."),
                bullets,
                action_label: SharedString::from("Install and reopen"),
                action_primary: true,
                action_enabled: true,
                has_notes_link,
            }
        }
        Phase::Failed(err) => UpdateCardData {
            look: SharedString::from("danger"),
            icon_kind: 3,
            title: SharedString::from("Update check failed"),
            sub: SharedString::from(running),
            bar: 0,
            fraction: 0.0,
            status: SharedString::from(err.as_str()),
            bullets,
            action_label: SharedString::from("Try again"),
            action_primary: false,
            action_enabled: true,
            has_notes_link: false,
        },
    }
}
