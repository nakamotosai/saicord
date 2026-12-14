//! 系统声音采集：WASAPI loopback（渲染端点的环回）。
//!
//! 不混音、不碰麦克风——录的就是扬声器里正在放的东西。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use windows::core::GUID;
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_LOOPBACK,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, WAVEFORMATEX,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED,
};

use crate::rec::Recorder;

/// MMDeviceEnumerator 的 CLSID
const CLSID_MMDEVICE_ENUMERATOR: GUID = GUID::from_u128(0xBCDE0395_E52F_467C_8E3D_C4579291692E);

#[derive(Clone, Copy, Debug)]
pub struct AudioInfo {
    pub sample_rate: u32,
    pub channels: u16,
}

struct Endpoint {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    id: String,
}

unsafe fn current_device() -> Result<(windows::Win32::Media::Audio::IMMDevice, String), String> {
    let enumerator: IMMDeviceEnumerator = CoCreateInstance(&CLSID_MMDEVICE_ENUMERATOR, None, CLSCTX_ALL)
        .map_err(|e| format!("CoCreateInstance: {e}"))?;
    let device = enumerator
        .GetDefaultAudioEndpoint(eRender, eConsole)
        .map_err(|e| format!("GetDefaultAudioEndpoint: {e}"))?;
    let ptr = device.GetId().map_err(|e| e.to_string())?;
    let id = ptr.to_string().map_err(|e| e.to_string());
    windows::Win32::System::Com::CoTaskMemFree(Some(ptr.0.cast()));
    Ok((device, id?))
}

unsafe fn open_endpoint() -> Result<Endpoint, String> {
    let (device, id) = current_device()?;
    let client: IAudioClient = device.Activate(CLSCTX_ALL, None).map_err(|e| format!("Activate: {e}"))?;
    // 让共享模式音频引擎转换采样率、声道和位深，编码器始终收到
    // 48 kHz 双声道 PCM16，切换过设备也不再按上一次的格式计时。
    let fmt = WAVEFORMATEX {
        wFormatTag: 1,
        nChannels: 2,
        nSamplesPerSec: RATE,
        nAvgBytesPerSec: RATE * 4,
        nBlockAlign: 4,
        wBitsPerSample: 16,
        cbSize: 0,
    };
    client
        .Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_LOOPBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            10_000_000,
            0,
            &fmt,
            None,
        )
        .map_err(|e| format!("初始化系统声音：{e}"))?;

    let capture: IAudioCaptureClient = client.GetService().map_err(|e| format!("GetService: {e}"))?;
    Ok(Endpoint { client, capture, id })
}

const RATE: u32 = 48_000;
const ALIGN: usize = 4;

struct ComGuard;
impl Drop for ComGuard {
    fn drop(&mut self) {
        unsafe {
            CoUninitialize();
        }
    }
}
fn com_guard() -> Result<ComGuard, String> {
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok().map_err(|e| e.to_string())?;
    }
    Ok(ComGuard)
}

pub fn probe() -> Option<AudioInfo> {
    let _guard = com_guard().ok()?;
    match unsafe { open_endpoint() } {
        Ok(_) => Some(AudioInfo { sample_rate: RATE, channels: 2 }),
        Err(e) => {
            crate::log(&format!("系统声不可用：{e}"));
            None
        }
    }
}

pub type Worker = std::thread::JoinHandle<Result<(), String>>;

// 环回静音期间可能根本不发包。落后 40ms 后按单调时钟补静音，防止
// 下次有声音时接到几秒前的时间戳。限制单批长度以便及时响应停止。
fn silence_frames(elapsed: Duration, sent: u64, draining: bool) -> usize {
    let target = (elapsed.as_micros() * u128::from(RATE) / 1_000_000) as u64;
    let gap = target.saturating_sub(sent);
    if draining || gap > u64::from(RATE) / 25 {
        gap.min(u64::from(RATE) / 50) as usize
    } else {
        0
    }
}

pub fn spawn(
    info: AudioInfo,
    cb: Arc<Mutex<Recorder>>,
    started: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
) -> Worker {
    std::thread::spawn(move || unsafe {
        let _guard = com_guard()?;
        if (info.sample_rate, info.channels) != (RATE, 2) {
            return Err("音轨格式不匹配".into());
        }
        let mut ep = open_endpoint()?;
        while !started.load(Ordering::Acquire) {
            if stop.load(Ordering::Acquire) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let origin = Instant::now();
        ep.client.Start().map_err(|e| e.to_string())?;
        let mut check_device = origin;
        let mut sent = 0;
        let mut buf = Vec::with_capacity(8192);
        loop {
            let end = stop.load(Ordering::Acquire);
            // 已切走的耳机仍可能保持有效，此时只查旧端点会一直录到静音。
            if !end && check_device.elapsed() >= Duration::from_millis(750) {
                check_device = Instant::now();
                if current_device()?.1 != ep.id {
                    let next = open_endpoint()?;
                    next.client.Start().map_err(|e| e.to_string())?;
                    let _ = ep.client.Stop();
                    ep = next;
                    crate::log("系统声端点变更，已续接");
                }
            }
            if !end && ep.capture.GetNextPacketSize().map_err(|e| e.to_string())? > 0 {
                let mut data = std::ptr::null_mut();
                let mut frames = 0;
                let mut flags = 0;
                ep.capture
                    .GetBuffer(&mut data, &mut frames, &mut flags, None, None)
                    .map_err(|e| e.to_string())?;
                let size = frames as usize * ALIGN;
                if size > 0 {
                    buf.resize(size, 0);
                    if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
                        buf.fill(0);
                    } else if data.is_null() {
                        let _ = ep.capture.ReleaseBuffer(frames);
                        return Err("系统声数据为空".into());
                    } else {
                        buf.copy_from_slice(std::slice::from_raw_parts(data, size));
                    }
                }
                ep.capture.ReleaseBuffer(frames).map_err(|e| e.to_string())?;
                if size > 0 {
                    cb.lock().push_audio(&buf)?;
                    sent += u64::from(frames);
                    continue;
                }
            }
            let gap = silence_frames(origin.elapsed(), sent, end);
            if gap > 0 {
                buf.resize(gap * ALIGN, 0);
                buf.fill(0);
                cb.lock().push_audio(&buf)?;
                sent += gap as u64;
            }
            if end {
                break;
            }
            std::thread::sleep(Duration::from_millis(8));
        }
        ep.client.Stop().map_err(|e| e.to_string())?;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn silence_clock_keeps_position() {
        let second = Duration::from_secs(1);
        assert_eq!(silence_frames(second, 48_000, false), 0);
        assert_eq!(silence_frames(second, 47_999, true), 1);
        assert_eq!(silence_frames(second, 0, false), 960);
        assert_eq!(silence_frames(second, 49_000, true), 0);
    }
}
