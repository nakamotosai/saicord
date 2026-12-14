//! 按 WGC 的实帧时间写 MP4，不让转码器为丢帧补出一整串相同画面。
//! 所有 MF 对象只在同一个工作线程使用；队列里的大块像素仍由两个租约限制。
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::Instant;
use windows::core::{Interface, HSTRING};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11Multithread, ID3D11Texture2D, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
use windows_capture::encoder::{VideoBuffer, VideoEncoderError as Error};

const TICKS: i64 = 10_000_000;
const RATE: u32 = 48_000;
const BLOCK: usize = 4;
#[derive(Clone, Copy)]
struct Format {
    w: u32,
    h: u32,
    fps: u32,
    bitrate: u32,
    audio: bool,
    hardware: bool,
}
enum Packet {
    Video(VideoBuffer, Option<ID3D11Texture2D>, i64),
    Audio(Vec<u8>),
    End(i64),
}

pub struct Encoder {
    tx: Option<SyncSender<Packet>>,
    worker: Option<JoinHandle<Result<(), Error>>>,
    first: Option<i64>,
    first_wall: Option<Instant>,
    last_seen: i64,
    frame_ticks: i64,
    frame_size: usize,
}
impl Encoder {
    pub fn new(
        w: u32,
        h: u32,
        fps: u32,
        bitrate: u32,
        audio: bool,
        hardware: bool,
        path: &str,
    ) -> Result<Self, Error> {
        Self::open(w, h, fps, bitrate, audio, hardware, path, None)
    }
    pub fn new_gpu(
        w: u32,
        h: u32,
        fps: u32,
        bitrate: u32,
        audio: bool,
        path: &str,
        device: ID3D11Device,
    ) -> Result<Self, Error> {
        unsafe {
            if device.GetCreationFlags() & D3D11_CREATE_DEVICE_VIDEO_SUPPORT.0 as u32 == 0 {
                return Err(Error::UnsupportedProfile(
                    "采集设备不支持 D3D11 视频".into(),
                ));
            }
            // WGC 回调与媒体处理器共用 immediate context，必须开启 D3D11 的线程保护。
            let lock = device.GetImmediateContext()?.cast::<ID3D11Multithread>()?;
            let _ = lock.SetMultithreadProtected(true);
            if !lock.GetMultithreadProtected().as_bool() {
                return Err(Error::UnsupportedProfile("D3D11 多线程保护未启用".into()));
            }
        }
        Self::open(w, h, fps, bitrate, audio, true, path, Some(device))
    }
    fn open(
        w: u32,
        h: u32,
        fps: u32,
        bitrate: u32,
        audio: bool,
        hardware: bool,
        path: &str,
        device: Option<ID3D11Device>,
    ) -> Result<Self, Error> {
        if w == 0 || h == 0 || fps == 0 || w.checked_mul(h).and_then(|x| x.checked_mul(4)).is_none()
        {
            return Err(Error::UnsupportedProfile("无效的编码尺寸或帧率".into()));
        }
        let format = Format {
            w,
            h,
            fps,
            bitrate,
            audio,
            hardware,
        };
        let path = std::path::absolute(path)?;
        let (ready, status) = mpsc::sync_channel(1);
        let (tx, rx) = mpsc::sync_channel(258);
        let worker = thread::Builder::new()
            .name("saicord-mf".to_string())
            .spawn(move || {
                // 配置失败只清理自己创建的空占位，保留任何有内容的文件。
                let mut created = false;
                let mut build = || -> Result<(Runtime, Writer), Error> {
                    let rt = Runtime::new()?;
                    let wr = unsafe { Writer::open(format, &path, &mut created, device.as_ref()) }?;
                    Ok((rt, wr))
                };
                let (_rt, wr) = match build() {
                    Ok(ok) => ok,
                    Err(e) => {
                        if created && path.metadata().is_ok_and(|m| m.len() == 0) {
                            let _ = std::fs::remove_file(&path);
                        }
                        let _ = ready.send(Err(e));
                        return Ok(());
                    }
                };
                let _ = ready.send(Ok(()));
                let run = wr.run(rx);
                let seal = unsafe { wr.writer.Finalize() };
                drop(wr);
                run?;
                seal?;
                Ok(())
            })?;
        status.recv().map_err(|_| Error::WorkerEnded)??;
        Ok(Self {
            tx: Some(tx),
            worker: Some(worker),
            first: None,
            first_wall: None,
            last_seen: 0,
            frame_ticks: TICKS / i64::from(fps),
            frame_size: w as usize * h as usize * 4,
        })
    }
    pub fn worker_ended(&self) -> bool {
        self.worker.as_ref().is_none_or(JoinHandle::is_finished)
    }
    fn submit(&self, p: Packet) -> Result<(), Error> {
        self.tx
            .as_ref()
            .ok_or(Error::WorkerEnded)?
            .try_send(p)
            .map_err(|e| match e {
                mpsc::TrySendError::Full(_) => Error::QueueFull,
                mpsc::TrySendError::Disconnected(_) => Error::WorkerEnded,
            })
    }
    pub fn observe(&mut self, ts: i64) {
        if let Some(start) = self.first {
            self.last_seen = self.last_seen.max(ts.saturating_sub(start));
        }
    }
    pub fn send_pooled_frame(&mut self, frame: VideoBuffer, ts: i64) -> Result<(), Error> {
        if frame.bytes.len() != self.frame_size {
            return Err(Error::UnsupportedProfile("帧尺寸变化".into()));
        }
        self.first_wall.get_or_insert_with(Instant::now);
        let start = *self.first.get_or_insert(ts);
        self.observe(ts);
        self.submit(Packet::Video(frame, None, ts.saturating_sub(start)))
    }
    pub fn send_texture(
        &mut self,
        slot: VideoBuffer,
        tex: ID3D11Texture2D,
        ts: i64,
    ) -> Result<(), Error> {
        self.first_wall.get_or_insert_with(Instant::now);
        let start = *self.first.get_or_insert(ts);
        self.observe(ts);
        self.submit(Packet::Video(slot, Some(tex), ts.saturating_sub(start)))
    }
    pub fn send_audio_buffer(&self, pcm: &[u8]) -> Result<(), Error> {
        if pcm.is_empty() || pcm.len() % BLOCK != 0 {
            return Err(Error::UnsupportedProfile("PCM 长度异常".into()));
        }
        self.submit(Packet::Audio(pcm.to_vec()))
    }
    // 静止画面可能没有 WGC 回调；按停止时刻补末帧的显示时长，不补像素。
    // 离线合成没有墙钟，完全使用输入的时间戳。
    pub fn end_ticks(&self, stop: Option<Instant>) -> i64 {
        let wall = stop.zip(self.first_wall).map_or(0, |(now, start)| {
            (now.saturating_duration_since(start).as_nanos() / 100) as i64
        });
        wall.max(self.last_seen.saturating_add(self.frame_ticks))
    }
    pub fn finish(mut self, stop: Option<Instant>) -> Result<(), Error> {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Packet::End(self.end_ticks(stop)));
        }
        self.worker
            .take()
            .ok_or(Error::WorkerEnded)?
            .join()
            .map_err(|_| Error::WorkerEnded)?
    }
}
impl Drop for Encoder {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}
struct Runtime;
impl Runtime {
    fn new() -> windows::core::Result<Self> {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            if let Err(e) = MFStartup(MF_VERSION, MFSTARTUP_FULL) {
                CoUninitialize();
                return Err(e);
            }
            Ok(Self)
        }
    }
}
impl Drop for Runtime {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
            CoUninitialize();
        }
    }
}
fn pair(a: u32, b: u32) -> u64 {
    (u64::from(a) << 32) | u64::from(b)
}
fn needs_level_six(w: u32, h: u32, fps: u32) -> bool {
    u64::from(w.div_ceil(16)) * u64::from(h.div_ceil(16)) * u64::from(fps) > 2_073_600
}
unsafe fn video(fmt: Format, raw: bool) -> windows::core::Result<IMFMediaType> {
    let t = MFCreateMediaType()?;
    t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
    t.SetGUID(
        &MF_MT_SUBTYPE,
        if raw {
            &MFVideoFormat_RGB32
        } else {
            &MFVideoFormat_H264
        },
    )?;
    t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
    t.SetUINT64(&MF_MT_FRAME_SIZE, pair(fmt.w, fmt.h))?;
    t.SetUINT64(&MF_MT_FRAME_RATE, pair(fmt.fps, 1))?;
    t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pair(1, 1))?;
    if raw {
        t.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
        t.SetUINT32(&MF_MT_DEFAULT_STRIDE, (-(fmt.w as i32) * 4) as u32)?;
    } else {
        t.SetUINT32(&MF_MT_AVG_BITRATE, fmt.bitrate)?;
        t.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
        // H.264 Level 5.2 每秒最多 2,073,600 个宏块。大选区 120 fps
        // 不能悄悄降至 60；超过时显式要求 Level 6，不支持则报初始化错误。
        if needs_level_six(fmt.w, fmt.h, fmt.fps) {
            t.SetUINT32(&MF_MT_MPEG2_LEVEL, 60)?;
        }
    }
    Ok(t)
}
unsafe fn audio(raw: bool) -> windows::core::Result<IMFMediaType> {
    let t = MFCreateMediaType()?;
    t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
    t.SetGUID(
        &MF_MT_SUBTYPE,
        if raw {
            &MFAudioFormat_PCM
        } else {
            &MFAudioFormat_AAC
        },
    )?;
    t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
    t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, RATE)?;
    t.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
    t.SetUINT32(
        &MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
        if raw { RATE * 4 } else { 16000 },
    )?;
    if raw {
        t.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4)?;
    } else {
        t.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
    }
    Ok(t)
}
unsafe fn make_sample(bytes: &[u8], start: i64) -> windows::core::Result<IMFSample> {
    let size = bytes.len() as u32;
    let buf = MFCreateMemoryBuffer(size)?;
    let mut raw = std::ptr::null_mut();
    // MFCreateMemoryBuffer 至少分配 size 个字节。锁住期间不跨线程，也不调用其他可能失败的操作。
    buf.Lock(&mut raw, None, None)?;
    std::ptr::copy_nonoverlapping(bytes.as_ptr(), raw, bytes.len());
    buf.Unlock()?;
    buf.SetCurrentLength(size)?;
    let sample = MFCreateSample()?;
    sample.AddBuffer(&buf)?;
    sample.SetSampleTime(start)?;
    Ok(sample)
}
unsafe fn gpu_sample(
    tex: &ID3D11Texture2D,
    ts: i64,
    size: u32,
) -> windows::core::Result<IMFSample> {
    // 只把自有裁切纹理交给 MF，绝不延长 WGC 的原始帧租期。
    let buf = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, tex, 0, false)?;
    buf.SetCurrentLength(size)?;
    let sample = MFCreateSample()?;
    sample.AddBuffer(&buf)?;
    sample.SetSampleTime(ts)?;
    Ok(sample)
}

struct Writer {
    writer: IMFSinkWriter,
    video: u32,
    audio: Option<u32>,
    frame_bytes: u32,
    _manager: Option<IMFDXGIDeviceManager>,
}
fn sound_ticks(frames: u64) -> i64 {
    (u128::from(frames) * TICKS as u128 / u128::from(RATE)) as i64
}
fn duration(start: i64, next: i64) -> i64 {
    next.saturating_sub(start).max(1)
}
impl Writer {
    unsafe fn open(
        fmt: Format,
        path: &std::path::Path,
        created: &mut bool,
        device: Option<&ID3D11Device>,
    ) -> Result<Self, Error> {
        let url = HSTRING::from(path.as_os_str());
        let mut attrs = None;
        MFCreateAttributes(&mut attrs, 4)?;
        let attrs = attrs.ok_or_else(|| Error::UnsupportedProfile("MF 属性表为空".into()))?;
        attrs.SetUINT32(
            &MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS,
            fmt.hardware as u32,
        )?;
        attrs.SetUINT32(&MF_LOW_LATENCY, 1)?;
        // 不用 MF 自带的跨轨阻塞：静态屏幕迟迟没有第二帧时，音频可能
        // 堵住唯一的写线程，连停止包都无法消费。下方单独限制 MF 队列。
        attrs.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1)?;
        attrs.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4)?;
        let mut manager = None;
        if let Some(device) = device {
            let mut token = 0;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let dxgi = manager
                .as_ref()
                .ok_or_else(|| Error::UnsupportedProfile("DXGI 设备管理器初始化失败".into()))?;
            dxgi.ResetDevice(device, token)?;
            attrs.SetUnknown(&MF_SINK_WRITER_D3D_MANAGER, dxgi)?;
        }
        let stream = MFCreateFile(
            MF_ACCESSMODE_WRITE,
            MF_OPENMODE_FAIL_IF_EXIST,
            MF_FILEFLAGS_NONE,
            &url,
        )?;
        *created = true;
        let writer = MFCreateSinkWriterFromURL(&url, &stream, &attrs)?;
        let vi = writer
            .AddStream(&video(fmt, false)?)
            .inspect_err(|e| crate::log(&format!("video output: {e}")))?;
        let ai = if fmt.audio {
            Some(writer.AddStream(&audio(false)?)?)
        } else {
            None
        };
        let raw = video(fmt, true)?;
        if device.is_some() {
            raw.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_ARGB32)?;
            raw.SetUINT32(&MF_MT_DEFAULT_STRIDE, fmt.w * 4)?;
        }
        writer
            .SetInputMediaType(vi, &raw, None)
            .inspect_err(|e| crate::log(&format!("video input: {e}")))?;
        if let Some(a) = ai {
            writer.SetInputMediaType(a, &audio(true)?, None)?;
        }

        // 即使输入/输出帧率相同，Windows 的色彩转换器也可能插入重复帧，
        // 把队列跳帧变成更大的工作量；必须在 BeginWriting 前禁用这种转换。
        let ex = writer.cast::<IMFSinkWriterEx>()?;
        let mut frc_disabled = false;
        let mut hardware_seen = false;
        let mut gpu_processor = false;
        let mut gpu_encoder = false;
        for index in 0..8 {
            let mut cat = windows::core::GUID::default();
            let mut transform = None;
            if ex
                .GetTransformForStream(vi, index, Some(&mut cat), &mut transform)
                .is_err()
            {
                break;
            }
            if let Some(t) = transform {
                if cat == MFT_CATEGORY_VIDEO_PROCESSOR {
                    let a = t.GetAttributes()?;
                    a.SetUINT32(&MF_XVP_DISABLE_FRC, 1)?;
                    frc_disabled = true;
                    gpu_processor = a.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or_default() != 0;
                } else if cat == MFT_CATEGORY_VIDEO_ENCODER {
                    gpu_encoder = t
                        .GetAttributes()
                        .is_ok_and(|a| a.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or_default() != 0);
                    hardware_seen = t
                        .GetAttributes()
                        .is_ok_and(|a| a.GetStringLength(&MFT_ENUM_HARDWARE_URL_Attribute).is_ok());
                }
            }
        }
        let backend = if !fmt.hardware {
            "software-only"
        } else if hardware_seen {
            "hardware"
        } else {
            "auto/unconfirmed"
        };
        crate::log(&format!(
            "MF sink: {backend}, target={} fps, bitrate={}, XVP-FRC={}",
            fmt.fps,
            fmt.bitrate,
            if frc_disabled {
                "disabled"
            } else {
                "not-applicable"
            }
        ));
        if device.is_some() {
            crate::log(&format!(
                "D3D11 surface input, XVP-aware={gpu_processor}, MFT-aware={gpu_encoder}"
            ));
            if !hardware_seen || !gpu_encoder || (frc_disabled && !gpu_processor) {
                return Err(Error::UnsupportedProfile(
                    "未确认硬件编码或 GPU 转换支持".into(),
                ));
            }
        }
        writer.BeginWriting()?;
        Ok(Self {
            writer,
            video: vi,
            audio: ai,
            frame_bytes: fmt.w * fmt.h * 4,
            _manager: manager,
        })
    }
    fn write(&self, stream: u32, sample: IMFSample, ticks: i64) -> windows::core::Result<()> {
        unsafe {
            sample.SetSampleDuration(ticks)?;
            self.writer.WriteSample(stream, &sample)
        }
    }
    fn queued(&self, stream: u32) -> windows::core::Result<u32> {
        let mut stats = MF_SINK_WRITER_STATISTICS {
            cb: std::mem::size_of::<MF_SINK_WRITER_STATISTICS>() as u32,
            ..Default::default()
        };
        unsafe {
            self.writer.GetStatistics(stream, &mut stats)?;
        }
        Ok(stats.dwByteCountQueued)
    }
    fn push_video(&self, sample: IMFSample, ticks: i64, peak: &mut u32) -> Result<(), Error> {
        self.write(self.video, sample, ticks)?;
        // 除生产者持有的两块内存外，还要限制写入器内部的原始帧积压。
        // 此处只让编码工作线程等待，不阻塞 WGC，也不生成重复的过期画面。
        let start = Instant::now();
        loop {
            let bytes = self.queued(self.video)?;
            *peak = (*peak).max(bytes);
            if bytes <= self.frame_bytes.saturating_mul(3) {
                return Ok(());
            }
            if start.elapsed().as_secs() >= 3 {
                crate::log(&format!("视频队列未能排空：{bytes} bytes"));
                return Err(Error::QueueFull);
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }
    fn run(&self, rx: Receiver<Packet>) -> Result<(), Error> {
        let mut last: Option<(IMFSample, i64)> = None;
        let mut frames = 0u64;
        let mut end = 0;
        let mut n = 0;
        let mut max_gap = 0;
        let mut peak = 0;
        let mut stills = 0;
        let mut peak_audio = 0;
        let mut drain_audio = false;
        while let Ok(packet) = rx.recv() {
            match packet {
                Packet::Video(buf, tex, ts) => {
                    let ts = last.as_ref().map_or(ts, |(_, prev)| ts.max(prev + 1));
                    let sample = unsafe {
                        match tex {
                            Some(texture) => gpu_sample(&texture, ts, self.frame_bytes),
                            None => make_sample(&buf.bytes, ts),
                        }
                    }?;
                    drop(buf);
                    if let Some((prev, t0)) = last.replace((sample, ts)) {
                        let d = duration(t0, ts);
                        self.push_video(prev, d, &mut peak)?;
                        max_gap = d.max(max_gap);
                    }
                    n += 1;
                }
                Packet::Audio(pcm) => {
                    let a = self.audio.ok_or(Error::AudioDisabled)?;
                    let t0 = sound_ticks(frames);
                    // 有声静止画面：MF 在等视频时会缓存未交错的音频。每隔
                    // 半秒续写静帧，明显积压时临时提至每秒五张。此项不算实帧。
                    if last.as_ref().is_some_and(|(_, ts)| {
                        t0 - *ts >= TICKS / 2 || (drain_audio && t0 - *ts >= TICKS / 5)
                    }) {
                        let (prev, ts) = last.take().unwrap();
                        let next = unsafe {
                            let s = MFCreateSample()?;
                            s.AddBuffer(&prev.GetBufferByIndex(0)?)?;
                            s.SetSampleTime(t0)?;
                            s
                        };
                        self.push_video(prev, duration(ts, t0), &mut peak)?;
                        stills += 1;
                        last = Some((next, t0));
                    }
                    // 统一为至多 10ms 的 PCM 包，避免长包给交错封装增加压力。
                    for piece in pcm.chunks(480 * BLOCK) {
                        let start = sound_ticks(frames);
                        frames += (piece.len() / BLOCK) as u64;
                        let sample = unsafe { make_sample(piece, start) }?;
                        self.write(a, sample, sound_ticks(frames) - start)?;
                    }
                    let bytes = self.queued(a)?;
                    peak_audio = peak_audio.max(bytes);
                    drain_audio = bytes > 400_000 || (drain_audio && bytes > 64_000);
                    // 巨大的跨轨积压意味着封装无法前进，保留临时文件而非无限吃内存。
                    if bytes > 2 * 1024 * 1024 {
                        crate::log(&format!("音频异常积压：{bytes} bytes"));
                        return Err(Error::QueueFull);
                    }
                }
                Packet::End(t) => {
                    end = t;
                    break;
                }
            }
        }
        crate::log(&format!(
            "MF queued bytes peak: video={peak} audio={peak_audio} 静帧续写={stills}"
        ));
        if let Some((sample, ts)) = last {
            end = end.max(sound_ticks(frames));
            let d = duration(ts, end);
            self.write(self.video, sample, d)?;
            crate::log(&format!(
                "实帧={} timeline={:.3}s 最大间隔={:.1}ms",
                n,
                end as f64 / 1e7,
                d.max(max_gap) as f64 / 1e4
            ));
        }
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "Windows MF, synthetic software-only encoder"]
    fn long_static_screen_with_audio() {
        // 快进三分钟静止画面，覆盖声画交错和队列上限，不访问任何设备。
        let tmp = std::env::temp_dir().join("saicord-static-test.mp4");
        let out = crate::output::work_path(tmp.to_str().unwrap());
        let mut enc = Encoder::new(640, 360, 30, 8_000_000, true, false, &out).unwrap();
        let pool = windows_capture::encoder::VideoBufferPool::default();
        let mut video = pool.try_acquire().unwrap();
        video.bytes.resize(640 * 360 * 4, 100);
        enc.send_pooled_frame(video, 0).unwrap();
        let silence = [0u8; RATE as usize * BLOCK / 30];
        for index in 0..180 * 30 {
            enc.observe(index * TICKS / 30);
            enc.send_audio_buffer(&silence).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        enc.finish(None).unwrap();
        assert!(std::fs::metadata(&out).unwrap().len() > 0);
        std::fs::remove_file(out).unwrap();
    }
    #[test]
    fn high_resolution_120_fps_is_not_clamped() {
        assert!(needs_level_six(2550, 1758, 120));
        assert!(needs_level_six(3840, 2160, 120));
        assert!(!needs_level_six(3840, 2160, 60));
        assert!(!needs_level_six(1920, 1080, 120));
    }
    #[test]
    fn discontinuity_changes_duration_not_frame_count() {
        let pts = [0, 83333, 166666, 1000000, 3000000, 4500000, 10000000];
        let ticks = pts
            .windows(2)
            .map(|p| duration(p[0], p[1]))
            .collect::<Vec<_>>();
        assert_eq!(ticks.len(), 6);
        assert_eq!(ticks.iter().sum::<i64>(), TICKS);
        assert_eq!(sound_ticks(48_000 * 60 * 60), 3600 * TICKS);
    }
}
