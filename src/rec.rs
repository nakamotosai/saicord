//! WGC 裁切、反压、H.264 编码和系统声音。
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use windows_capture::d3d11::StagingTexture;
use windows_capture::encoder::{VideoBufferPool, VideoEncoderError};
use windows_capture::monitor::Monitor;

use crate::sink::Encoder as VideoEncoder;
use windows_capture::capture::{CaptureControl, Context, GraphicsCaptureApiHandler};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::InternalCaptureControl;
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
    MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
};

pub type RecError = Box<dyn std::error::Error + Send + Sync>;
pub type Control = CaptureControl<Recorder, RecError>;

pub struct Flags {
    /// 相对显示器左上角的裁切矩形 (x0, y0, x1, y1)，物理像素
    pub crop: (u32, u32, u32, u32),
    pub out: String,
    /// Some((采样率, 声道数)) 表示录制系统声
    pub audio: Option<(u32, u16)>,
    pub fps: u32,
    pub started: Arc<AtomicBool>,
    /// 已送达编码器的帧数(诊断用)
    pub frames: Arc<AtomicU64>,
    /// 是否允许 Media Foundation 硬件编码(false = 强制软件编码)
    pub hw: bool,
}

pub struct Recorder {
    pub encoder: Option<VideoEncoder>,
    pub work_file: String,
    crop: (u32, u32, u32, u32),
    staging: Option<StagingTexture>,
    pool: VideoBufferPool,
    started: Arc<AtomicBool>,
    frames: Arc<AtomicU64>,
    cadence: Cadence,
    pub skipped: u64,
    pub backpressure: u64,
}

/// 按绝对时间分槽，不在每帧累积取整误差。即使堵塞也不补发过期帧。
pub(crate) struct Cadence {
    fps: u32,
    epoch: Option<i64>,
    next: i128,
}
impl Cadence {
    pub fn new(fps: u32) -> Self {
        Self { fps: fps.max(1), epoch: None, next: 0 }
    }
    pub fn due(&mut self, ts: i64) -> bool {
        let start = *self.epoch.get_or_insert(ts);
        let delta = i128::from(ts) - i128::from(start);
        // 允许小于 1/10 帧的采集抖动，避免在边界反复少取一帧。
        let now = delta * i128::from(self.fps) + 1_000_000;
        if now < self.next {
            return false;
        }
        self.next = (now / 10_000_000 + 1) * 10_000_000;
        true
    }
}

impl Recorder {
    pub fn push_audio(&mut self, pcm: &[u8]) -> Result<(), String> {
        self.encoder
            .as_mut()
            .ok_or("音频编码器已关闭")?
            .send_audio_buffer(pcm)
            .map_err(|e| e.to_string())
    }
}

// 生产和等码率回归都走同一计算，不能为提高跑分改变档位。
pub fn bitrate(w: u32, h: u32, fps: u32) -> u32 {
    let base = if u64::from(w) * u64::from(h) > 1920 * 1080 {
        16_000_000u64
    } else {
        8_000_000u64
    };
    let scale = match fps {
        0..=30 => 10,
        31..=60 => 15,
        _ => 20,
    };
    (base * scale / 10).min(48_000_000) as u32
}

impl GraphicsCaptureApiHandler for Recorder {
    type Flags = Flags;
    type Error = RecError;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        let (x0, y0, x1, y1) = ctx.flags.crop;
        let w = x1.saturating_sub(x0).max(2);
        let h = y1.saturating_sub(y0).max(2);

        let bitrate = bitrate(w, h, ctx.flags.fps);
        let t_enc = std::time::Instant::now();
        let work_file = crate::output::work_path(&ctx.flags.out);
        if ctx.flags.audio.is_some_and(|spec| spec != (48_000, 2)) {
            return Err("音轨格式不匹配".into());
        }
        let encoder = VideoEncoder::new(
            w,
            h,
            ctx.flags.fps,
            bitrate,
            ctx.flags.audio.is_some(),
            ctx.flags.hw,
            &work_file,
        )?;
        crate::log(&format!(
            "encoder init: {:.0}ms",
            t_enc.elapsed().as_secs_f64() * 1000.0
        ));

        Ok(Self {
            encoder: Some(encoder),
            work_file,
            crop: ctx.flags.crop,
            staging: None,
            pool: VideoBufferPool::default(),
            skipped: 0,
            backpressure: 0,
            started: ctx.flags.started,
            frames: ctx.flags.frames,
            cadence: Cadence::new(ctx.flags.fps),
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        _control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        let ts = frame.timestamp()?.Duration;
        let enc = self.encoder.as_mut().ok_or("编码器已关闭")?;
        if enc.worker_ended() {
            return Err("编码器提前退出".into());
        }
        enc.observe(ts);
        if !self.cadence.due(ts) {
            self.skipped += 1;
            return Ok(());
        }
        // 先拿名额再回读。慢编码器只跳帧，不阻塞桌面合成线程、不补录旧帧。
        let Some(mut lease) = self.pool.try_acquire() else {
            self.backpressure += 1;
            return Ok(());
        };
        let (x0, y0, x1, y1) = self.crop;
        let mut fb = frame.buffer_crop_cached(x0, y0, x1, y1, Some(&mut self.staging))?;
        let w = fb.width() as usize;
        let h = fb.height() as usize;
        let pitch = fb.row_pitch() as usize;
        let raw = fb.as_raw_buffer();

        let need = w * h * 4;
        if lease.bytes.len() != need {
            lease.bytes.resize(need, 0);
        }
        // Media Foundation 的 buffer 路径要 bottom-up：顺便在这里翻转。
        for y in 0..h {
            let src = y * pitch;
            let dst = (h - 1 - y) * w * 4;
            lease.bytes[dst..dst + w * 4].copy_from_slice(&raw[src..src + w * 4]);
        }

        drop(fb);
        enc.send_pooled_frame(lease, ts)?;
        self.frames.fetch_add(1, Ordering::Relaxed);
        self.started.store(true, Ordering::Release);
        Ok(())
    }
}

// 仅对编码拓扑初始化失败重试，磁盘、显示器和 WGC 错误原样返回。
fn retry_software(err: &RecError) -> bool {
    use windows_capture::capture::GraphicsCaptureApiError;
    let Some(GraphicsCaptureApiError::NewHandlerError(handler)) =
        err.downcast_ref::<GraphicsCaptureApiError<RecError>>()
    else {
        return false;
    };
    match handler.downcast_ref::<VideoEncoderError>() {
        Some(VideoEncoderError::UnsupportedProfile(_)) => true,
        Some(VideoEncoderError::WindowsError(e)) => {
            matches!(e.code().0 as u32, 0xC00D6D60 | 0xC00D715F | 0xC00D5212 | 0xC00D36B4)
        }
        _ => false,
    }
}

/// `--no-hw`:进程级强制软件编码。
static SOFTWARE_ONLY: AtomicBool = AtomicBool::new(false);

pub fn set_software_only(on: bool) {
    SOFTWARE_ONLY.store(on, Ordering::Relaxed);
}

pub fn software_only() -> bool {
    SOFTWARE_ONLY.load(Ordering::Relaxed)
}

/// 优先允许硬件加速，仅对不支持的编码拓扑改用软件编码。
pub fn start(
    monitor: Monitor,
    crop: (u32, u32, u32, u32),
    out: String,
    audio: Option<(u32, u16)>,
    fps: u32,
    started: Arc<AtomicBool>,
    frames: Arc<AtomicU64>,
) -> Result<(Control, bool), RecError> {
    if !SOFTWARE_ONLY.load(Ordering::Relaxed) {
        match start_with(monitor, crop, out.clone(), audio, fps, started.clone(), frames.clone(), true) {
            Ok(c) => return Ok((c, true)),
            Err(e) if retry_software(&e) => crate::log(&format!("硬件编码初始化失败：{e}；重试软件编码")),
            Err(e) => return Err(e),
        }
    }
    start_with(monitor, crop, out, audio, fps, started, frames, false).map(|c| (c, false))
}

fn start_with(
    monitor: Monitor,
    crop: (u32, u32, u32, u32),
    out: String,
    audio: Option<(u32, u16)>,
    fps: u32,
    started: Arc<AtomicBool>,
    frames: Arc<AtomicU64>,
    hw: bool,
) -> Result<Control, RecError> {
    // 可设置的系统上保留高帧率；旧版 Windows 不传未支持的自定义选项。
    let min_interval =
        if windows_capture::graphics_capture_api::GraphicsCaptureApi::is_minimum_update_interval_supported()
            .unwrap_or(false)
        {
            MinimumUpdateIntervalSettings::Custom(std::time::Duration::ZERO)
        } else {
            MinimumUpdateIntervalSettings::Default
        };
    let settings = Settings::new(
        monitor,
        CursorCaptureSettings::WithCursor,
        DrawBorderSettings::WithoutBorder,
        SecondaryWindowSettings::Default,
        min_interval,
        DirtyRegionSettings::Default,
        ColorFormat::Bgra8,
        Flags { crop, out, audio, fps, started, frames, hw },
    );
    let t1 = std::time::Instant::now();
    let ctl = Recorder::start_free_threaded(settings)?;
    crate::log(&format!("rec::start: hw={hw} fps={fps} thread={:.0}ms", t1.elapsed().as_secs_f64() * 1000.0));
    Ok(ctl)
}
/// 只在后台线程调用。即使采集已失败也必须让编码器收尾，保留可恢复的数据。
pub fn finish(
    ctl: Control,
    audio: Option<crate::audio::Worker>,
    frames: Arc<AtomicU64>,
    out: String,
    interrupted: Option<&'static str>,
) -> Result<(String, Option<String>), String> {
    let stopped = std::time::Instant::now();
    let has_audio = audio.is_some();
    let sound = match audio {
        Some(t) => t.join().unwrap_or_else(|_| Err("系统声音线程异常".into())),
        None => Ok(()),
    };
    let cb = ctl.callback();
    let ended = ctl.is_finished();
    let stop = ctl.stop().map_err(|e| e.to_string());
    let (work, encoder, dropped, target) = {
        let mut rec = cb.lock();
        crate::log(&format!(
            "送帧={} 节流={} 反压={}",
            frames.load(Ordering::Relaxed),
            rec.skipped,
            rec.backpressure
        ));
        (
            rec.work_file.clone(),
            rec.encoder.take(),
            rec.backpressure,
            rec.cadence.fps,
        )
    };
    let sent = frames.load(Ordering::Relaxed);
    let warning = encoder
        .as_ref()
        .and_then(|e| pressure_warning(sent, dropped, target, e.end_ticks(Some(stopped))));
    let mux = encoder
        .ok_or_else(|| "找不到编码器".to_owned())
        .and_then(|e| e.finish(Some(stopped)).map_err(|e| e.to_string()));
    let state = if let Some(reason) = interrupted {
        Err(reason.into())
    } else if ended {
        Err("采集已提前结束".into())
    } else {
        Ok(())
    };
    let status = mux.and(stop).and(sound).and(state);
    crate::output::complete(&work, &out, sent, has_audio, status).map(|path| (path, warning))
}

// 只在编码反压明显时提示。不要把静态桌面、低刷新率屏幕误报为丢帧。
fn pressure_warning(sent: u64, dropped: u64, target: u32, ticks: i64) -> Option<String> {
    if ticks < 10_000_000 || dropped < 5 || dropped.saturating_mul(10) < sent.saturating_add(dropped) {
        return None;
    }
    let fps = sent as f64 * 10_000_000.0 / ticks as f64;
    Some(format!("编码繁忙，实帧 {fps:.1}/{target} fps，跳过 {dropped} 帧"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn warn_only_on_actual_encoder_pressure() {
        assert_eq!(bitrate(2550, 1758, 120), 32_000_000);
        assert!(pressure_warning(40, 1083, 120, 123_750_000)
            .unwrap()
            .contains("3.2/120"));
        assert!(pressure_warning(4, 0, 120, 20_000_000).is_none());
        assert!(pressure_warning(235, 5, 120, 20_000_000).is_none());
    }
    #[test]
    fn cadence_preserves_time_and_user_settings() {
        for (source, target) in [(60, 30), (144, 60), (144, 120), (60, 120), (120, 60)] {
            let mut c = Cadence::new(target);
            let n = (0..source * 60).filter(|i| c.due(i * 10_000_000 / source)).count();
            assert_eq!(n, (source.min(target as i64) * 60) as usize);
            assert!(!c.due(0));
            assert!(c.due(86400 * 10_000_000));
            assert!(!c.due(86400 * 10_000_000 + 1));
        }
    }
    #[test]
    fn leases_bound_even_a_stalled_consumer() {
        let p = VideoBufferPool::default();
        let mut a = p.try_acquire().unwrap();
        a.bytes.resize(1234, 1);
        let _b = p.try_acquire().unwrap();
        assert!(p.try_acquire().is_none());
        let addr = a.bytes.as_ptr();
        drop(a);
        assert_eq!(p.try_acquire().unwrap().bytes.as_ptr(), addr);
    }
    #[test]
    fn never_retry_io_as_hardware() {
        use windows_capture::capture::GraphicsCaptureApiError::NewHandlerError;
        let err: RecError = Box::new(NewHandlerError::<RecError>(
            VideoEncoderError::IoError(std::io::Error::other("disk full")).into(),
        ));
        assert!(!retry_software(&err));
        let unsupported: RecError = Box::new(NewHandlerError::<RecError>(
            VideoEncoderError::UnsupportedProfile("profile".into()).into(),
        ));
        assert!(retry_software(&unsupported));
    }
}

// 虚拟时钟，不创建大队列：旧版只统计帧数；新版实际使用同一套生产帧池。
// 复现：cargo test --release slow_encoder -- --nocapture
#[cfg(test)]
mod performance {
    use super::*;
    use std::collections::VecDeque;
    use std::time::Instant;

    #[test]
    fn slow_encoder() {
        const INPUT: i64 = 144;
        const SECS: i64 = 60;
        for (w, h, consumer) in [(1920, 1080, 40), (3840, 2160, 24)] {
            for fps in [60, 120] {
                let start = Instant::now();
                let mut old_queued = 0i64;
                let mut old_last = -1;
                let mut old_accepted = 0;
                let mut old_peak = 0;
                let mut c = Cadence::new(fps);
                let pool = VideoBufferPool::default();
                let mut q = VecDeque::new();
                let (mut sent, mut peak, mut skipped, mut full) = (0, 0, 0, 0);
                for i in 0..INPUT * SECS {
                    let ts = i * 10_000_000 / INPUT;
                    if i * consumer / INPUT > (i - 1) * consumer / INPUT {
                        q.pop_front();
                        old_queued = (old_queued - 1).max(0);
                    }
                    if old_last < 0 || ts - old_last >= 10_000_000 / (fps as i64) * 45 / 100 {
                        old_last = ts;
                        old_queued += 1;
                        old_accepted += 1;
                        old_peak = old_peak.max(old_queued);
                    }
                    if !c.due(ts) {
                        skipped += 1;
                        continue;
                    }
                    if let Some(lease) = pool.try_acquire() {
                        q.push_back(lease);
                        peak = peak.max(q.len());
                        sent += 1;
                    } else {
                        full += 1;
                    }
                }
                let payload = w * h * 4;
                assert_eq!(sent + skipped + full, INPUT * SECS);
                assert!(peak <= 2 && old_peak > 100);
                assert_eq!(sent - q.len() as i64, SECS * consumer - 1);
                println!("{w}x{h} target={fps} consumer={consumer} virtual={SECS}s old_sent={old_accepted} old_peak={old_peak} new_sent={sent} new_peak={peak} cadence_skip={skipped} pressure_drop={full} payload_bytes={payload} simulation_us={}",start.elapsed().as_micros());
            }
        }
    }
}
