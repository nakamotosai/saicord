//! WGC 裁切、反压、H.264 编码和系统声音。
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
    D3D11_BOX, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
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
    gpu: bool,
    timing: CaptureTiming,
    compositor: Option<Composition>,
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

// 全局 DWM 计数只用于诊断，不读取任何窗口标题或画面，不等于本进程引起的掉帧。
struct Composition {
    refresh: u64,
    submitted: u64,
    late: u64,
    missed: u64,
    dropped: u64,
}
impl Composition {
    fn sample() -> Option<Self> {
        use windows::Win32::Graphics::Dwm::{DwmGetCompositionTimingInfo, DWM_TIMING_INFO};
        let mut t = DWM_TIMING_INFO {
            cbSize: std::mem::size_of::<DWM_TIMING_INFO>() as u32,
            ..Default::default()
        };
        unsafe {
            DwmGetCompositionTimingInfo(Default::default(), &mut t).ok()?;
        }
        Some(Self {
            refresh: t.cRefresh,
            submitted: t.cFrameSubmitted,
            late: t.cFramesLate,
            missed: t.cFramesMissed,
            dropped: t.cFramesDropped,
        })
    }
    fn report(&self) -> Option<String> {
        let now = Self::sample()?;
        Some(format!(
            "DWM global refresh={} submitted={} late={} missed={} dropped={}",
            now.refresh.checked_sub(self.refresh)?,
            now.submitted.checked_sub(self.submitted)?,
            now.late.checked_sub(self.late)?,
            now.missed.checked_sub(self.missed)?,
            now.dropped.checked_sub(self.dropped)?
        ))
    }
}

#[derive(Default)]
struct CaptureTiming {
    frames: u64,
    total_us: u64,
    peak_us: u64,
    over4: u64,
    over8: u64,
    over16: u64,
}
impl CaptureTiming {
    fn observe(&mut self, start: std::time::Instant) {
        let us = start.elapsed().as_micros() as u64;
        self.frames += 1;
        self.total_us += us;
        self.peak_us = self.peak_us.max(us);
        self.over4 += u64::from(us > 4_000);
        self.over8 += u64::from(us > 8_000);
        self.over16 += u64::from(us > 16_000);
    }
    fn report(&self, gpu: bool) -> String {
        format!(
            "capture GPU={gpu} count={} avg={:.3}ms peak={:.3}ms >4/8/16ms={}/{}/{}",
            self.frames,
            self.total_us as f64 / self.frames.max(1) as f64 / 1000.,
            self.peak_us as f64 / 1000.,
            self.over4,
            self.over8,
            self.over16
        )
    }
}
// WGC 只交给我们一帧。复制到自有 GPU 纹理然后立即归还；避免回调
// 等待 Map、跨总线读回、逐行反转以及再次复制进编码器输入缓冲。
fn crop_gpu(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    src: &ID3D11Texture2D,
    crop: (u32, u32, u32, u32),
) -> Result<ID3D11Texture2D, RecError> {
    let (left, top, right, bottom) = crop;
    let mut d = D3D11_TEXTURE2D_DESC::default();
    unsafe {
        src.GetDesc(&mut d);
    }
    if left >= right
        || top >= bottom
        || right > d.Width
        || bottom > d.Height
        || d.Format != DXGI_FORMAT_B8G8R8A8_UNORM
        || d.SampleDesc.Count != 1
    {
        return Err("源纹理不匹配，重新框选".into());
    }
    let dst_desc = D3D11_TEXTURE2D_DESC {
        Width: right - left,
        Height: bottom - top,
        Format: d.Format,
        MipLevels: 1,
        ArraySize: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
        ..Default::default()
    };
    let mut out = None;
    unsafe {
        device.CreateTexture2D(&dst_desc, None, Some(&mut out))?;
    }
    let out = out.ok_or("无法创建裁切纹理")?;
    let rect = D3D11_BOX {
        left,
        top,
        right,
        bottom,
        front: 0,
        back: 1,
    };
    unsafe {
        context.CopySubresourceRegion(&out, 0, 0, 0, 0, src, 0, Some(&rect));
    }
    Ok(out)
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
        let mut work_file = crate::output::work_path(&ctx.flags.out);
        if ctx.flags.audio.is_some_and(|spec| spec != (48_000, 2)) {
            return Err("音轨格式不匹配".into());
        }
        let open_cpu = |path: &str| {
            VideoEncoder::new(
                w,
                h,
                ctx.flags.fps,
                bitrate,
                ctx.flags.audio.is_some(),
                ctx.flags.hw,
                path,
            )
        };
        let (encoder, gpu) = if ctx.flags.hw {
            match VideoEncoder::new_gpu(
                w,
                h,
                ctx.flags.fps,
                bitrate,
                ctx.flags.audio.is_some(),
                &work_file,
                ctx.device.clone(),
            ) {
                Ok(enc) => (enc, true),
                Err(err @ VideoEncoderError::UnsupportedProfile(_)) => {
                    crate::log(&format!("D3D11 不可用，回退原采集路径：{err}"));
                    work_file = crate::output::work_path(&ctx.flags.out);
                    (open_cpu(&work_file)?, false)
                }
                Err(VideoEncoderError::WindowsError(ref err))
                    if matches!(
                        err.code().0 as u32,
                        0xC00D36B4 | 0xC00D5212 | 0x80004002 | 0x80070057 | 0xC00D6D60 | 0xC00D715F
                    ) =>
                {
                    crate::log(&format!("D3D11 初始化不支持，回退原采集路径：{err}"));
                    work_file = crate::output::work_path(&ctx.flags.out);
                    (open_cpu(&work_file)?, false)
                }
                Err(e) => return Err(e.into()),
            }
        } else {
            (open_cpu(&work_file)?, false)
        };
        crate::log(&format!(
            "encoder init: {:.0}ms",
            t_enc.elapsed().as_secs_f64() * 1000.0
        ));

        Ok(Self {
            encoder: Some(encoder),
            work_file,
            crop: ctx.flags.crop,
            staging: None,
            gpu,
            timing: CaptureTiming::default(),
            compositor: Composition::sample(),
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
        let ready = std::time::Instant::now();
        if self.gpu {
            let texture = crop_gpu(
                frame.device(),
                frame.device_context(),
                frame.as_raw_texture(),
                self.crop,
            )?;
            enc.send_texture(lease, texture, ts)?;
        } else {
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
        }
        self.timing.observe(ready);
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
        crate::log(&rec.timing.report(rec.gpu));
        if let Some(note) = rec.compositor.as_ref().and_then(Composition::report) {
            crate::log(&note);
        }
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

#[cfg(test)]
mod gpu_tests {
    use super::*;
    use std::time::{Duration, Instant};
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ_WRITE, D3D11_SUBRESOURCE_DATA,
    };
    #[test]
    #[ignore = "Synthetic D3D11 texture only; no screen capture, no audio device"]
    fn synthetic_gpu_crop() -> Result<(), RecError> {
        let gpu = std::env::var("SAICORD_TEST_UPLOAD").as_deref() != Ok("cpu");
        let large = std::env::var("SAICORD_TEST_LARGE").as_deref() == Ok("yes");
        let (sw, sh, w, h) = if large {
            (3840, 2160, 2324, 1506)
        } else {
            (960, 540, 640, 360)
        };
        let frames: u32 = if large { 120 } else { 30 };
        let fps = if large { 120 } else { 30 };
        let (device, ctx) = windows_capture::d3d11::create_d3d_device()?;
        let mut source = None;
        let desc = D3D11_TEXTURE2D_DESC {
            Width: sw,
            Height: sh,
            ArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            ..Default::default()
        };
        let mut pixels = vec![0u8; (sw * sh * 4) as usize];
        for (i, px) in pixels.chunks_exact_mut(4).enumerate() {
            let x = i as u32 % sw;
            let y = i as u32 / sw;
            px.copy_from_slice(&[
                (x * 255 / sw) as u8,
                (y * 255 / sh) as u8,
                (((x / 32 + y / 32) % 2) * 120) as u8,
                255,
            ]);
        }
        let data = D3D11_SUBRESOURCE_DATA {
            pSysMem: pixels.as_ptr().cast(),
            SysMemPitch: sw * 4,
            SysMemSlicePitch: 0,
        };
        unsafe {
            device.CreateTexture2D(&desc, Some(&data), Some(&mut source))?;
        }
        drop(pixels);
        let source = source.unwrap();
        let crop = (96, 96, 96 + w, 96 + h);
        let area = D3D11_BOX {
            left: crop.0,
            top: crop.1,
            right: crop.2,
            bottom: crop.3,
            front: 0,
            back: 1,
        };
        let code = D3D11_BOX {
            left: crop.0,
            top: crop.3 - 16,
            right: crop.0 + 256,
            bottom: crop.3,
            front: 0,
            back: 1,
        };
        let work = crate::output::work_path(std::env::temp_dir().join("saicord-dxgi.mp4").to_str().unwrap());
        let audio = std::env::var("SAICORD_TEST_SOUND").as_deref() == Ok("yes");
        let mut enc = if gpu {
            VideoEncoder::new_gpu(w, h, fps, bitrate(w, h, fps), audio, &work, device.clone())?
        } else {
            VideoEncoder::new(w, h, fps, bitrate(w, h, fps), audio, true, &work)?
        };
        let cpu = if gpu {
            None
        } else {
            Some(StagingTexture::new(&device, w, h, desc.Format)?)
        };
        let pool = VideoBufferPool::default();
        let mut timing = CaptureTiming::default();
        let mut pts = Vec::new();
        let mut marker = vec![0u8; 256 * 16 * 4];
        let compositor = Composition::sample();
        let t = Instant::now();
        for n in 0..frames {
            let ts = i64::from(n) * 10_000_000 / i64::from(fps);
            enc.observe(ts);
            for (j, p) in marker.chunks_exact_mut(4).enumerate() {
                p.fill(if (n >> (j % 256 / 16)) & 1 != 0 { 255 } else { 0 });
                p[3] = 255;
            }
            unsafe {
                ctx.UpdateSubresource(&source, 0, Some(&code), marker.as_ptr().cast(), 256 * 4, 0);
            }
            if let Some(mut lease) = pool.try_acquire() {
                let start = Instant::now();
                if let Some(stage) = &cpu {
                    let mut map = D3D11_MAPPED_SUBRESOURCE::default();
                    unsafe {
                        ctx.CopySubresourceRegion(stage.texture(), 0, 0, 0, 0, &source, 0, Some(&area));
                        ctx.Map(stage.texture(), 0, D3D11_MAP_READ_WRITE, 0, Some(&mut map))?;
                        let raw =
                            std::slice::from_raw_parts(map.pData.cast::<u8>(), (map.RowPitch * h) as usize);
                        lease.bytes.resize((w * h * 4) as usize, 0);
                        for y in 0..h {
                            let src = (y * map.RowPitch) as usize;
                            let dst = ((h - y - 1) * w * 4) as usize;
                            lease.bytes[dst..dst + w as usize * 4]
                                .copy_from_slice(&raw[src..src + w as usize * 4]);
                        }
                        ctx.Unmap(stage.texture(), 0);
                    }
                    enc.send_pooled_frame(lease, ts)?;
                } else {
                    let texture = crop_gpu(&device, &ctx, &source, crop)?;
                    enc.send_texture(lease, texture, ts)?;
                }
                timing.observe(start);
                pts.push(n);
            }
            if audio {
                enc.send_audio_buffer(&vec![0; (48000 / fps * 4) as usize])?;
            }
            let target = Duration::from_nanos(u64::from(n + 1) * 1_000_000_000 / u64::from(fps));
            std::thread::sleep(target.saturating_sub(t.elapsed()));
        }
        if let Some(note) = compositor.as_ref().and_then(Composition::report) {
            println!("{note}");
        }
        enc.finish(None)?;
        println!("{} wall={:.3}s", timing.report(gpu), t.elapsed().as_secs_f64());
        println!("input={pts:?}");
        assert!(!pts.is_empty() && std::fs::metadata(&work)?.len() > 0);
        println!("mp4={work}");
        if std::env::var("SAICORD_TEST_KEEP_GPU").as_deref() != Ok("yes") {
            std::fs::remove_file(&work)?;
        }
        Ok(())
    }
}
