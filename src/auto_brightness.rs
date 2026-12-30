use crate::FeatherCompositor;
use smithay::reexports::calloop::{
    LoopHandle,
    timer::{TimeoutAction, Timer},
};
use std::time::{Duration, Instant};

use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            Bind, ExportMem, Offscreen,
            damage::OutputDamageTracker,
            gles::GlesTexture,
        },
    },
    utils::{Scale, Transform},
};

pub const SAMPLE_WIDTH: i32 = 32; // 32x32 = 1024 pixels (~4 KB readback)

const ALS_SLEEP_SECS: u64 = 10;

impl FeatherCompositor {
    /// Triggers a non-blocking 32x32 screen luma sample using the same deferred PBO
    /// pattern as `screenshot.rs`.
    fn sample_screen_mapping(&mut self) -> (Option<GlesMapping>, (i32, i32)) {
        if self.lock.active || self.phys_w <= 0 || self.phys_h <= 0 {
            return (None, (0, 0));
        }

        let s = self.scale_factor;
        let pointer = (self.pointer_location.x, self.pointer_location.y);
        let primary_head = self
            .primary_monitor()
            .map(|m| m.info.name.clone())
            .unwrap_or_else(|| "primary".to_string());
        let primary_rect = crate::monitors::Rect {
            x: 0,
            y: 0,
            w: self.shell.screen_w,
            h: self.shell.screen_h,
        };
        let renderer = self.backend.renderer();
        let elements = crate::render::build_scene(
            renderer,
            &self.shell,
            &self.windows,
            s,
            pointer,
            self.rounded_program.as_ref(),
            &self.animations,
            primary_rect,
            &mut Vec::new(),
            &self.drop_shelf,
            self.glass.as_mut().map(|g| (g, primary_head.as_str())),
        );
        // let scale = 1.0;
        let scale = SAMPLE_WIDTH as f64 / self.phys_w as f64;
        let size = ((self.phys_w as f64 * scale) as i32, (self.phys_h as f64 * scale) as i32);
        let read_at = (0, 0);
        let elements: Vec<_> = elements
            .into_iter()
            .map(|e| smithay::backend::renderer::element::utils::RescaleRenderElement::from_element(e, (0, 0).into(), scale))
            .collect();
        let mapping = (|| {
            let mut texture: GlesTexture = renderer.create_buffer(Fourcc::Abgr8888, size.into()).ok()?;
            let mut fb = renderer.bind(&mut texture).ok()?;
            OutputDamageTracker::new(size, 1.0, Transform::Normal)
                .render_output(renderer, &mut fb, 0, &elements, crate::render::CLEAR_COLOR)
                .ok()?;
            // Smithay renders offscreen textures top-down: row 0 is the top of the screen,
            // so the region needs no flip (unlike reading back the window's back buffer).
            let rows = Rectangle::<i32, smithay::utils::Buffer>::new(read_at.into(), size.into());
            renderer.copy_framebuffer(&fb, rows, Fourcc::Abgr8888).ok()
        })();
        (mapping, size)
    }

    pub fn sample_luma_from_dmabuf(&self, renderer: &mut GlesRenderer, mut dmabuf: Dmabuf) -> Option<GlesMapping> {
        if self.lock.active || self.phys_w <= 0 || self.phys_h <= 0 {
            return None;
        }

        let (sw, sh) = (self.phys_w, self.phys_h);
        let scale = SAMPLE_WIDTH as f64 / self.phys_w as f64;
        let size = ((self.phys_w as f64 * scale) as i32, (self.phys_h as f64 * scale) as i32);

        (|| {
            let src_fb = renderer.bind(&mut dmabuf).ok()?;
            let mut dst_tex: GlesTexture = renderer
                .create_buffer(Fourcc::Abgr8888, size.into())
                .ok()?;
            let mut dst_fb = renderer.bind(&mut dst_tex).ok()?;

            let src_rect = Rectangle::<i32, Physical>::from_size((sw, sh).into());
            let dst_rect = Rectangle::<i32, Physical>::from_size(size.into());
            let _ = renderer.blit(&src_fb, &mut dst_fb, src_rect, dst_rect, TextureFilter::Linear).ok()?;

            let read_rect = Rectangle::<i32, smithay::utils::Buffer>::from_size(size.into());
            renderer.copy_framebuffer(&dst_fb, read_rect, Fourcc::Abgr8888).ok()
        })()
    }
}

/*
https://github.com/LeanBitLab/adaptive-brightness-linux

https://github.com/XPRAMT/Auto-Brightness
https://github.com/XPRAMT/Auto-Brightness/blob/main/brightness.pyw#L1392
https://github.com/XPRAMT/Auto-Brightness/blob/main/brightness.pyw#L2060

https://github.com/shubhampandey45/Auto-Brightness-Windows/blob/main/content_auto_brightness.py#L25
https://github.com/azisdiri/Adaptive-Brightness/blob/master/brightness_logic.py#L121

 */
/// Computes normalized screen luma in [0.0, 100.0] matching wluma's scale
fn compute_perceived_luma(rgba: &[u8]) -> f32 {
    let mut sum = 0.0f64;
    let mut count = 0usize;

    for px in rgba.chunks_exact(4) {
        // sRGB to linear approximation (gamma ~2.2) for perceptual accuracy
        let r = (px[0] as f64 / 255.0).powf(2.2);
        let g = (px[1] as f64 / 255.0).powf(2.2);
        let b = (px[2] as f64 / 255.0).powf(2.2);

        // Rec. 709 luminance coefficients
        let y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
        sum += y.powf(1.0 / 2.2); // Perceived lightness (L*)
        count += 1;
    }

    if count == 0 {
        return 50.0;
    }
    ((sum / count as f64) * 100.0).clamp(0.0, 100.0) as f32
}

pub struct AutoBrightnessScheduler {
    pub enabled: bool,
    pub paused_by_low_brightness: bool,
    pub sample_pending: bool,
    pub animation_running: bool,
    pub last_sample_time: Instant,
    pub last_manual_change: Instant,
    pub current_brightness: f32, // 0.0 ..= 100.0
    pub target_brightness: f32,  // 0.0 ..= 100.0
    pub last_luma: f32,          // 0.0 ..= 100.0
    pub last_als_lux: f32,       // e.g. from iio-sensor-proxy or time curve
    pub predictor: AdaptivePredictor,
}

impl AutoBrightnessScheduler {
    pub fn new() -> Self {
        Self {
            enabled: false,
            paused_by_low_brightness: false,
            sample_pending: false,
            animation_running: false,
            last_sample_time: Instant::now(),
            last_manual_change: Instant::now(),
            current_brightness: 0.0,
            target_brightness: 0.0,
            last_luma: -1.0,
            last_als_lux: 0.0,
            predictor: Default::default(),
        }
    }

    pub fn init(&mut self, brightness: f32) {
        let brightness = brightness.clamp(1.0, 100.0);
        self.current_brightness = brightness;
        self.target_brightness = brightness;
        self.enabled = true;
    }

    pub fn should_sample_now(&self) -> bool {
        if !self.enabled || self.sample_pending {
            return false;
        }

        // Respect manual override cooldown (2 seconds)
        if self.last_manual_change.elapsed() < Duration::from_secs(2) {
            return false;
        }

        if self.last_sample_time.elapsed() < Duration::from_secs(1) {
            return false;
        }

        true
    }

    pub fn on_screen_damaged(&mut self, loop_handle: &LoopHandle<'static, FeatherCompositor>){
        if !self.enabled || self.sample_pending {
            return;
        }
        // Respect manual override cooldown (2 seconds)
        if self.last_manual_change.elapsed() < Duration::from_secs(2) {
            return;
        }

        // Debounce: sample at most once every 500ms during active UI changes
        let min_interval = Duration::from_millis(500);
        let delay = min_interval.saturating_sub(self.last_sample_time.elapsed());
        self.sample_pending = true;

        let _ = loop_handle.insert_source(Timer::from_duration(delay), move |_, _, state| {
            state.auto_brightness.sample_pending = false;
            state.auto_brightness.last_sample_time = Instant::now();

            let (mapping, size) = state.sample_screen_mapping();
            let Some(mapping) = mapping else { return TimeoutAction::Drop };

            // Map the PBO a frame later: by then the GPU has finished, nothing stalls the loop
            let _ = state.loop_handle.insert_source(Timer::from_duration(Duration::from_millis(16)), move |_, _, state| {
                if let Ok(pixels) = state.backend.renderer().map_texture(&mapping) {
                    if !true {
                        use std::time::{SystemTime, UNIX_EPOCH};
                        let ms = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .expect("Time went backwards")
                            .as_millis() % 100;
                        if ms < 5 {
                            if let Some(png) = crate::screenshot::to_image(pixels.to_vec(), size.0 as u32, size.1 as u32, false, 0.0, crate::screenshot::Format::Png) {
                                let _ = std::fs::write(format!("/tmp/luma2{}.png", ms), png);
                            }
                        }
                    }

                    state.auto_brightness.on_image_sampled(pixels, &state.loop_handle);
                }
                TimeoutAction::Drop
            });

            TimeoutAction::Drop
        });
    }

    pub fn on_screen_mapping(&mut self, mapping: Option<GlesMapping>, size: (i32, i32),
                             loop_handle: &LoopHandle<'static, FeatherCompositor>) {
        let Some(mapping) = mapping else { return };

        self.sample_pending = true;

        // Map the PBO a frame later: by then the GPU has finished, nothing stalls the loop
        let _ = loop_handle.insert_source(Timer::from_duration(Duration::from_millis(16)), move |_, _, state| {
            state.auto_brightness.sample_pending = false;
            state.auto_brightness.last_sample_time = Instant::now();

            if let Ok(pixels) = state.backend.renderer().map_texture(&mapping) {
                if !true {
                    use std::time::{SystemTime, UNIX_EPOCH};
                    let ms = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .expect("Time went backwards")
                        .as_millis() % 100;
                    if ms < 5 {
                        if let Some(png) = crate::screenshot::to_image(pixels.to_vec(), size.0 as u32, size.1 as u32, false, 0.0, crate::screenshot::Format::Png) {
                            let _ = std::fs::write(format!("/tmp/luma1{}.png", ms), png);
                        }
                    }
                }

                state.auto_brightness.on_image_sampled(pixels, &state.loop_handle);
            }

            TimeoutAction::Drop
        });
    }

    /// Called when the user manually changes brightness via hardware keys or Control Center.
    /// If the user drops brightness below 10%, auto-brightness is turned off automatically.
    pub fn on_manual_brightness_changed(&mut self, new_brightness: f32) {
        self.current_brightness = new_brightness;
        self.target_brightness = new_brightness;
        self.last_manual_change = Instant::now();

        if new_brightness < 30.0 {
            if self.enabled {
                self.enabled = false;
                self.paused_by_low_brightness = true;
            }
            self.sample_pending = false;
            self.animation_running = false;
            return;
        }

        if self.paused_by_low_brightness {
            self.enabled = true;
            self.paused_by_low_brightness = false;
        }

        if self.enabled && self.last_luma >= 0.0 {
            self.predictor.learn(self.last_als_lux, self.last_luma, new_brightness);
        }
    }

    /// Called when new 32x32 screen image arrives from the GPU PBO
    fn on_image_sampled(&mut self, pixels: &[u8], loop_handle: &LoopHandle<'static, FeatherCompositor>) {
        let luma = compute_perceived_luma(pixels);
        if self.last_luma < 0.0 {
            self.last_luma = luma;

            if self.predictor.points.is_empty() {
                self.predictor.learn(self.last_als_lux, luma, self.current_brightness);
            }
            
            return;
        }
        
        self.last_luma = luma;
        if !self.enabled || self.last_manual_change.elapsed() < Duration::from_secs(2) {
            return;
        }

        if let Some(predicted) = self.predictor.predict(self.last_als_lux, luma) {
            // Ignore tiny fluctuations (< 1.5%) to prevent backlight flicker
            if (predicted - self.target_brightness).abs() >= 1.5 {
                self.target_brightness = predicted;
                self.start_transition_timer(loop_handle);
            }
        }
    }

    pub fn on_als_updated(&mut self, lux: f32, loop_handle: &LoopHandle<'static, FeatherCompositor>) {
        // self.als_available = true;
        self.last_als_lux = lux;

        if !self.enabled || self.last_luma < 0.0 || self.last_manual_change.elapsed() < Duration::from_secs(2) {
            return;
        }

        if let Some(predicted) = self.predictor.predict(lux, self.last_luma) {
            if (predicted - self.target_brightness).abs() >= 1.5 {
                self.target_brightness = predicted;
                self.start_transition_timer(loop_handle);
            }
        }
    }

    /// Smoothly steps brightness, then drops the timer completely at rest
    fn start_transition_timer(&mut self, loop_handle: &LoopHandle<'static, FeatherCompositor>) {
        if (self.target_brightness - self.current_brightness).abs() < 1.0 {
            return;
        }

        if self.animation_running {
            return;
        }
        self.animation_running = true;

        let _ = loop_handle.insert_source(Timer::from_duration(Duration::from_millis(25)), |_, _, state| {
            let ab = &mut state.auto_brightness;
            if !ab.enabled {
                ab.animation_running = false;
                return TimeoutAction::Drop;
            }

            let diff = ab.target_brightness - ab.current_brightness;
            let step = 1.0;

            if diff.abs() <= step {
                ab.animation_running = false;
                ab.current_brightness = ab.target_brightness;
                let value = ab.current_brightness / 100.0;
                state.apply_brightness(value);
                TimeoutAction::Drop
            } else {
                ab.current_brightness += diff.signum() * step;
                let value = ab.current_brightness / 100.0;
                state.apply_brightness(value);
                TimeoutAction::ToDuration(Duration::from_millis(100))
            }
        });
    }
}

// use serde::{Deserialize, Serialize};

// #[derive(Clone, Debug, Serialize, Deserialize)]
#[derive(Clone, Debug)]
pub struct CalibrationPoint {
    pub als_lux: f32,    // Ambient light in lux (0.0 if no ALS sensor)
    pub luma: f32,       // Screen perceived luma in [0.0, 100.0]
    pub brightness: f32, // Target backlight percentage in [1.0, 100.0]
}

// #[derive(Default, Debug, Serialize, Deserialize)]
#[derive(Default, Debug)]
pub struct AdaptivePredictor {
    pub points: Vec<CalibrationPoint>,
}

impl AdaptivePredictor {
    /// Normalize ALS using log1p because human light perception is logarithmic
    fn norm_als(lux: f32) -> f32 {
        (lux.max(0.0) + 1.0).ln() / 10.0_f32.ln() // ~0.0 at 0 lux, ~3.0 at 1000 lux
    }

    /// Distance metric in (ambient_light, screen_luma) feature space
    fn distance(als_a: f32, luma_a: f32, als_b: f32, luma_b: f32) -> f32 {
        let d_als = (Self::norm_als(als_a) - Self::norm_als(als_b)) * 40.0;
        let d_luma = luma_a - luma_b;
        (d_als * d_als + d_luma * d_luma).sqrt()
    }

    /// Record a user's manual brightness adjustment, merging/replacing nearby stale points
    fn learn(&mut self, als_lux: f32, luma: f32, brightness: f32) {
        let brightness = brightness.clamp(1.0, 100.0);

        // Remove conflicting points that are very close to the current (als, luma) state
        // so the user's latest preference wins immediately
        self.points.retain(|p| Self::distance(p.als_lux, p.luma, als_lux, luma) > 8.0);

        // Cap stored history to keep prediction O(1) and bounded
        if self.points.len() >= 64 {
            self.points.remove(0);
        }

        self.points.push(CalibrationPoint {
            als_lux,
            luma,
            brightness,
        });
    }

    /// Predict target brightness using Inverse-Distance Weighting + physical trend adjustment
    fn predict(&self, als_lux: f32, luma: f32) -> Option<f32> {
        if self.points.is_empty() {
            return None; // Like wluma: stay passive until the user teaches it
        }

        let mut weighted_sum = 0.0f32;
        let mut weight_total = 0.0f32;

        for p in &self.points {
            let dist = Self::distance(p.als_lux, p.luma, als_lux, luma);
            if dist < 0.5 {
                return Some(p.brightness);
            }

            // Apply physical trend slope for extrapolation when the user only has 1-2 points:
            // - Higher screen luma reduces needed backlight (~ -0.25% per luma unit)
            // - Higher ambient lux increases needed backlight (~ +12% per decade of lux)
            let luma_delta = luma - p.luma;
            let als_delta = Self::norm_als(als_lux) - Self::norm_als(p.als_lux);
            let extrapolated = p.brightness - (0.25 * luma_delta) + (12.0 * als_delta);

            let weight = 1.0 / (dist * dist);
            weighted_sum += extrapolated.clamp(1.0, 100.0) * weight;
            weight_total += weight;
        }

        Some((weighted_sum / weight_total).clamp(1.0, 100.0))
    }
}

use smithay::reexports::calloop::channel;
use std::{
    fs,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};
use smithay::backend::allocator::dmabuf::Dmabuf;
use smithay::backend::renderer::{Blit, TextureFilter};
use smithay::backend::renderer::gles::{GlesMapping, GlesRenderer};
use smithay::utils::{Physical, Rectangle};

#[derive(Debug, Clone, Copy)]
pub enum AlsEvent {
    /// Ambient light reading in lux
    Lux(f32),
    /// Sensor became unavailable (falls back to screen-luma-only mode)
    Unavailable,
}

pub struct AlsWorker {
    stop: Arc<AtomicBool>,
}

impl AlsWorker {
    /// Spawns the background ALS worker and returns the handle + calloop receiver
    pub fn spawn() -> (Self, channel::Channel<AlsEvent>) {
        let (tx, rx) = channel::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = stop.clone();

        let _ = thread::Builder::new()
            .name("feather-als".into())
            .spawn(move || {
                // 1. Prefer event-driven iio-sensor-proxy via System D-Bus
                if run_dbus_iio_proxy(&tx, &stop_flag).is_ok() {
                    return;
                }
                // 2. Fallback: direct sysfs IIO device polling (if hardware exists)
                if let Some(sensor) = discover_sysfs_als() {
                    run_sysfs_poller(sensor, &tx, &stop_flag);
                    return;
                }
                // 3. No ALS hardware present: notify once and exit thread immediately (0% idle CPU)
                let _ = tx.send(AlsEvent::Unavailable);
            });

        (Self { stop }, rx)
    }
}

impl Drop for AlsWorker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn run_dbus_iio_proxy(
    tx: &channel::Sender<AlsEvent>,
    stop: &AtomicBool,
) -> Result<(), Box<dyn std::error::Error>> {
    let conn = zbus::blocking::Connection::system()?;
    // conn.set_timeout(Some(Duration::from_secs(2)));

    let proxy = zbus::blocking::Proxy::new(
        &conn,
        "net.hadess.SensorProxy",
        "/net/hadess/SensorProxy",
        "net.hadess.SensorProxy",
    )?;

    let has_als: bool = proxy.get_property("HasAmbientLight")?;
    if !has_als {
        return Err("No ambient light sensor exposed by iio-sensor-proxy".into());
    }

    // Claim the sensor so iio-sensor-proxy begins reading hardware
    proxy.call::<_, _, ()>("ClaimLight", &())?;

    // Send initial reading immediately
    if let Ok(lux) = proxy.get_property::<f64>("LightLevel") {
        let _ = tx.send(AlsEvent::Lux(lux.max(0.0) as f32));
    }

    // Subscribe to PropertiesChanged signals (blocks until kernel IIO event fires)
    let mut changes = proxy.receive_property_changed::<f64>("LightLevel");
    while !stop.load(Ordering::Relaxed) {
        let Some(prop) = changes.next() else {
            break;
        };
        if let Ok(lux) = prop.get() {
            if tx.send(AlsEvent::Lux(lux.max(0.0) as f32)).is_err() {
                break;
            }
        }
        thread::sleep(Duration::from_secs(ALS_SLEEP_SECS));
    }

    let _ = proxy.call::<_, _, ()>("ReleaseLight", &());
    Ok(())
}

struct SysfsAls {
    raw_path: PathBuf,
    scale_path: Option<PathBuf>,
    is_processed_input: bool,
}

fn discover_sysfs_als() -> Option<SysfsAls> {
    let entries = fs::read_dir("/sys/bus/iio/devices").ok()?;
    for entry in entries.flatten() {
        let dir = entry.path();
        let input = dir.join("in_illuminance_input");
        if input.exists() {
            return Some(SysfsAls {
                raw_path: input,
                scale_path: None,
                is_processed_input: true,
            });
        }
        let raw = dir.join("in_illuminance_raw");
        if raw.exists() {
            let scale = dir.join("in_illuminance_scale");
            return Some(SysfsAls {
                raw_path: raw,
                scale_path: scale.exists().then_some(scale),
                is_processed_input: false,
            });
        }
    }
    None
}

fn read_sysfs_lux(sensor: &SysfsAls) -> Option<f32> {
    let val: f32 = fs::read_to_string(&sensor.raw_path).ok()?.trim().parse().ok()?;
    if sensor.is_processed_input {
        return Some(val.max(0.0));
    }
    let scale: f32 = sensor
        .scale_path
        .as_ref()
        .and_then(|p| fs::read_to_string(p).ok())
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(1.0);
    Some((val * scale).max(0.0))
}

fn run_sysfs_poller(
    sensor: SysfsAls,
    tx: &channel::Sender<AlsEvent>,
    stop: &AtomicBool,
) {
    let mut last_sent: Option<f32> = None;

    while !stop.load(Ordering::Relaxed) {
        if let Some(lux) = read_sysfs_lux(&sensor) {
            let changed = match last_sent {
                None => true,
                Some(prev) => (lux - prev).abs() > (prev * 0.05).max(1.5),
            };
            if changed {
                last_sent = Some(lux);
                if tx.send(AlsEvent::Lux(lux)).is_err() {
                    break;
                }
            }
        }
        thread::sleep(Duration::from_secs(ALS_SLEEP_SECS));
    }
}
