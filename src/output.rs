//! 正式文件只在封装完成并通过轨道校验后才出现。
use std::{
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};
use windows::core::PCWSTR;
use windows::Win32::Storage::FileSystem::MoveFileW;
use windows::{core::HSTRING, Media::MediaProperties::MediaEncodingProfile, Storage::StorageFile};

static SEQ: AtomicU64 = AtomicU64::new(0);

pub fn work_path(final_name: &str) -> String {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let epoch = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    let stem = final_name.strip_suffix(".mp4").unwrap_or(final_name);
    format!("{stem}.{epoch}-{n}.partial.mp4")
}

pub fn destination() -> Result<String, String> {
    let dir = crate::util::desktop_dir().map_err(|e| format!("无法定位桌面：{e}"))?;
    let base = crate::util::now_stamp();
    for i in 0..1000 {
        let suffix = if i == 0 { String::new() } else { format!("_{i}") };
        let p = dir.join(format!("录屏_{base}{suffix}.mp4"));
        if !p.try_exists().map_err(|e| e.to_string())? {
            return p.into_os_string().into_string().map_err(|_| "桌面路径不可用".into());
        }
    }
    Err("录屏文件名冲突".into())
}

fn validate(path: &str, audio: bool) -> Result<(), String> {
    let file = Path::new(path).canonicalize().map_err(|e| e.to_string())?;
    let text = file.to_str().ok_or("路径不可用")?;
    let text = match text.strip_prefix(r"\\?\UNC\") {
        Some(share) => format!(r"\\{share}"),
        None => text.strip_prefix(r"\\?\").unwrap_or(text).to_string(),
    };
    let check = || -> windows::core::Result<_> {
        let source = StorageFile::GetFileFromPathAsync(&HSTRING::from(text.as_str()))?.join()?;
        let profile = MediaEncodingProfile::CreateFromFileAsync(&source)?.join()?;
        let video = profile.Video()?;
        let duration = source.Properties()?.GetVideoPropertiesAsync()?.join()?.Duration()?.Duration;
        Ok((video.Width()?, video.Height()?, duration, !audio || profile.Audio().is_ok()))
    };
    let (w, h, duration, audio_ok) = check().map_err(|e| format!("读取成片失败：{e}"))?;
    if w == 0 || h == 0 || duration <= 0 || !audio_ok {
        return Err("成片缺少有效画面、时长或预期音轨".into());
    }
    Ok(())
}

// MoveFileW 同卷改名，不替换后来出现的同名文件。
fn publish(from: &str, to: &str) -> Result<(), String> {
    let from = crate::util::wide(from);
    let to = crate::util::wide(to);
    unsafe { MoveFileW(PCWSTR(from.as_ptr()), PCWSTR(to.as_ptr())) }.map_err(|e| e.to_string())
}

pub fn complete(
    work: &str,
    out: &str,
    frames: u64,
    audio: bool,
    result: Result<(), String>,
) -> Result<String, String> {
    let verified = result
        .and_then(|_| if frames == 0 { Err("没录到画面".into()) } else { validate(work, audio) })
        .and_then(|_| publish(work, out));
    match verified {
        Ok(()) => Ok(out.to_owned()),
        Err(e) => {
            // work 仅来自成功打开的本次编码器，绝不碰正式文件。
            match std::fs::metadata(work) {
                Ok(m) if m.len() == 0 && std::fs::remove_file(work).is_ok() => Err(e),
                Ok(_) => Err(format!("已保留临时文件：{work}；{e}")),
                Err(_) => Err(format!("未能核实文件：{work}；{e}")),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn failure_keeps_existing_and_recoverable_data() {
        let dir = std::env::temp_dir();
        let work = work_path(dir.join("saicord-test.mp4").to_str().unwrap());
        let out = work_path(dir.join("saicord-existing.mp4").to_str().unwrap());
        std::fs::write(&work, b"partial").unwrap();
        std::fs::write(&out, b"prior").unwrap();
        assert!(complete(&work, &out, 1, false, Err("stop failed".into())).is_err());
        assert!(publish(&work, &out).is_err());
        assert_eq!(std::fs::read(&out).unwrap(), b"prior");
        assert_eq!(std::fs::read(&work).unwrap(), b"partial");
        std::fs::remove_file(&work).unwrap();
        assert!(complete(&work, &out, 1, false, Ok(())).is_err());
        std::fs::write(&work, b"").unwrap();
        assert!(complete(&work, &out, 0, false, Ok(())).is_err());
        assert!(!Path::new(&work).exists());
        assert_eq!(std::fs::read(&out).unwrap(), b"prior");
        std::fs::remove_file(&out).unwrap();
    }
}
